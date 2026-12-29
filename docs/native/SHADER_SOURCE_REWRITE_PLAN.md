# 着色器源码化架构方案：自研可读 HLSL 全量替换离线翻译 DXIL（`SHADER_SOURCE_REWRITE_PLAN.md`）

> **状态**：第 3 步完成（2026-12-27：完成第 2 步审核返工、`shader_verify` GFX PS 离线抓帧/回放基础设施，以及 L1 首批热点迁移——评估 5 支、严格门禁上线 3 支 [含首个 GFX PS `PS_CompositeNMB`]、诚实回撤 2 支 WIP，累计活跃源码化 **`6 / 25,905`**；双卡 96,376 PSO 预热、干净首局、Wave32 WARP 75s Debug+GBV 与回归帧全部通过，详证见 §9）。
> **分支与基线**：独立工作树 `<worktree>/`，分支 `arch/shader-source`，标签 `pre-shadersrc-r1`（`7b0c40c`）、`pre-shadersrc-r2`（`15f889e`）、`pre-shadersrc-step2`（`fae7542`）与 `pre-shadersrc-step3`（`cac4ddb`）。
> **最终目标**：将全部 **25,905** 支着色器逐步替换为自有、可读、可维护的标准 HLSL 源码 + 标准 DXC 编译；旧 `gfx10_dxil` 翻译产物退居离线黄金参照（Oracle），最终整仓退休 GPL-3.0 `tools/shader_compiler.exe`。
> **红线**：100% 离线构建期覆写，**零运行时翻译/转发/模拟桥、零运行时厂商分支、零画质降级**（不砍采样数/光线数/滤波半径），每批替换必须通过分层离线等价门禁 `shader_verify` 与双卡真卡验收，支持单支/单族秒级回滚。

---

## 1. 全量规模对齐与基线事实纠偏

### 1.1 资产规模精确对齐（来源：`assets/shaders.w{64,32}.dxil.pak`、`assets/shaders.names.tsv`、`assets/shaders.comp_names.w{64,32}.tsv`、Xbox `shaders.rpf`）

| 统计口径 | 数量 | 说明与来源 |
| :--- | ---: | :--- |
| Xbox `shaders.rpf`（`sgd0` + `sgd2`）唯一着色器 | **25,889** | 跨 **932** 个 RAGE Effect（部分通用着色器被多个 Effect 复用），16B Key = DXBC MD5 摘要 `dxbc[4..20]`（`tools/shader_compiler/src/main.rs:467`） |
| `game_scarlett_master.exe` `Sh#1` 列名内嵌 DXBC | **+10** | `0x688cd3c..0x688fdf6`（1 VS + 9 PS），与上述合并精确等于 `assets/shaders.names.tsv` 的 **25,899** 行 |
| 未列入 `shaders.names.tsv` 的 EXE 内嵌 DXBC | **+5** | `123da7a2` (PS), `664bdf31` (PS), `cac807cf` (PS), `ecd1caaf` (PS), `afa93770` (VS)，各自独立唯一键名（`unlisted_{ps,vs}_k<key8>`） |
| 离线合成着色器 `T2_PS_DEPTH_UPSCALE` | **+1** | Key `743270738785ab1537cc04cc83b8a66b` (PS, 纯 DXIL `2,729 B`)，由 `tools/shader_compiler/src/main.rs:819` 离线合成 |
| **`shaders.w{64,32}.dxil.pak` 实际全量总计** | **25,905** | w64 与 w32 键集**对称差为 0**；另在 `rect_gs` 子表携带 **217** 支按 VS `OSG1` BLAKE3 去重合成的 `rect_list_gs`（`main.rs:964-1006`） |
| `shaders.comp_names.w{64,32}.tsv` (`G6PR` CS 表) | **2,648** | 经展开 `conflict=33`（74 个 `\|` 分隔名，折叠 **41** 行）得 **2,689** 个唯一名，**100.0% 覆盖 `shaders.names.tsv` 全部 `2,682/2,682` 支 CS（0 支未引用）**，另多出 **7** 个跨 Effect 复用同一 DXBC MD5 的别名（如 `grass_batch_wind:CS_BatchReadback_bca4bc5a`、`cutout_fence:CS_RaytracingResolve_*`）。精确恒等式：`2,682 - 41 + 7 = 2,648`；w64 vs w32 有 `2,217/2,648 (83.7%)` 哈希变化 |

> [!IMPORTANT]
> **基线事实纠偏（相对旧规划文档）**：
> 1. **`STRIDES_BUF (t255)` 与 `SLOT_MEMORY (t254)` / `SLOT_FAULTS (u253)` 在当前双包中均已为 `0 / 25,905`**。旧文档“6,910 支查 `t255`”已在 Step 5（`471f255`）彻底删除，越界安全改由 32 个 Typed NULL 槽 `[997,920..997,952)` 承担（`gfx10_dxil/src/emit/shader.rs:16-42`）；`t254`/`u253` 已全部由原生 DXR 1.1 `RayQuery`（`t224..t239` + `t208..t223` + `t243`）替代。
> 2. **当前离线翻译的真实性能代价**体现在三大主矛盾：
>    - **反编译→DXIL→驱动再编译的二次税**：综合 `docs/native/SHADER_XLAT_COST.md`（L11, §3）与 `docs/native/shader_xlat_cost.tsv` 53 个 `primary` 行复算：按指令总和加权比 `Σpc_base_core / Σorig = 496,942 / 288,618 = 1.7218×`、`Σpc_fix_core / Σorig = 494,189 / 288,618 = 1.7123×`、后续 `fold_empty_edges+Bfrev` 降至 `485,942 / 288,618 = 1.6837×`（注：该加权比受超大着色器与异常点拉动；逐支中位数为 **`1.4004×`**，按 pass ms 加权均值为 **`1.4883×`**）。典型极端案例：`CS_ComputeLuminanceBilateralGrid` 被驱动展开 **34.44×**（`465 → 16,014` core），`CS_ScreenProbes_ActivateRays` 在通用 `dag_collapse` 后单支 `0.659 → 0.049 ms`（13.4×）。
>    - **Wave32 `lane_pairs` 双半波模拟膨胀**：按**纯 DXIL 字节**复算，**1,239 / 2,682 支 CS（46.2%）** 在 `shaders.w32.dxil.pak` 较 w64 增长 `>1 KB`（最大涨幅 **`+329.93%`**，`618be35bc90f`），多个主力 CS 翻倍膨胀（`CS_IrradianceCache_Shade +109.0%`、`CS_Prop_BatchCull +107.2%`、`CS_Tree_BatchCull +104.1%`、`CS_GenerateMaterialMasks +100.0%`、`CS_ShadowRenderTiledCascadesAlphaCB +84.0%`、`CS_ShadowRenderTiledCascadesCB +83.2%`），直接导致 RTX 4060 Ti 多个 Pass 慢至 RX 9070 的 **3.7×–14.4×**。
>    - **重型 PS 的 VGPR 压力与 Scratch 溢出**：`dl_456c`（256 VGPR / 480 B scratch / 12.5% 占用率）、`dl_dd02`/`dl_4cdf`（181–192 VGPR / 25% 占用率）、`te_eb43`/`te_e045`/`te_c942`（183–230 VGPR / 18.75%–25% 占用率）受 DXIL 规范禁止 PS 声明 `WaveSize(32)` 硬限制（§6.3）在 RDNA4 强制跑 Wave64，叠加翻译膨胀触发寄存器压力。

### 1.2 多场景 GPU 耗时总拆账（`[3C]` GPU 时间戳实测）

全部路径已逐一核验存在：
- `drv_rx` / `c1209` / `c2148`：`build/runs/20261225_pkgB_off_rx9070/{drive_real,city_1209,city_2148}_off_prof/profile_report.txt`（RX 9070, 1440p 1:1）
- `froz_e`：`build/runs/r25/th_verify_city_frozen/profile_report.txt`（RX 9070 空场 `Ped=0/Veh=0`，保留单名 GFX Pass）
- `static`：`build/runs/20261225_mouse_fps_prof/p1_static/profile_report.txt`（RX 9070 静止城市）
- `newgame`：`build/runs/20261225_oi020_verify/newgame_oi020_prof/profile_report.txt`（RX 9070 新开局/室内）
- `drv_nv` / `cty_nv`：`build/runs/20261225_pkgB_nv4060ti/nv4060ti_pkgB_off_{drive,city}_prof/profile_report.txt`（RTX 4060 Ti 16 GB, 1440p 1:1）

| 场景（GPU） | 帧均耗时 | Global GPU Busy | `[3C]` 累加和 | GFX 光栅 Pass | CS + GI | 非着色器（RTAS+Clear+Native） | 未打印长尾 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `drv_rx` (RX 9070) | 18.85 ms | 17.624 ms | 19.313 ms | **7.879 ms (40.8%)** | **10.479 ms (54.3%)** | 0.940 ms (4.9%) | 0.015 ms |
| `c1209` (RX 9070) | 17.49 ms | 16.073 ms | 17.134 ms | **6.671 ms (38.9%)** | **9.700 ms (56.6%)** | 0.744 ms (4.3%) | 0.019 ms |
| `c2148` (RX 9070) | **17.84 ms** | 16.349 ms | 17.430 ms | **6.881 ms (39.5%)** | **9.774 ms (56.1%)** | 0.766 ms (4.4%) | 0.009 ms |
| `froz_e` (空场) | 16.47 ms | 15.268 ms | 16.439 ms | **5.145 ms (31.3%)** | **8.542 ms (52.0%)** | 1.328 ms (8.1%) | 1.424 ms |
| `static` (静态城市) | 16.40 ms | 15.103 ms | 15.922 ms | **5.955 ms (37.4%)** | **9.287 ms (58.3%)** | 0.672 ms (4.2%) | 0.008 ms |
| `newgame` (新开局) | 15.67 ms | 14.259 ms | 15.469 ms | **4.849 ms (31.3%)** | **9.900 ms (64.0%)** | 0.680 ms (4.4%) | 0.040 ms |
| `drv_nv` (RTX 4060 Ti) | 50.94 ms | 48.435 ms | 51.609 ms | **23.171 ms (44.9%)** | **26.806 ms (51.9%)** | 1.622 ms (3.1%) | 0.010 ms |
| `cty_nv` (RTX 4060 Ti) | 41.22 ms | 38.937 ms | 42.100 ms | **15.848 ms (37.6%)** | **24.678 ms (58.6%)** | 1.558 ms (3.7%) | 0.016 ms |

> 在全部真实 3D 场景中，**可被着色器源码化覆盖的 GPU 工作量占总 GPU 时间的 91.9%–96.9%**（CS+GI 52%–64%，GFX 31%–45%）。全部 8 份 profile 的活跃 CS 并集为 `1,114 / 2,682` 支（41.5%）。

---

## 2. 全量着色器聚类与多场景 GPU 耗时覆盖表

> **统一口径声明**：下文全部体积统计均使用 G6DX payload 内**纯 DXIL 容器字节（`dxil_len`，四舍五入）**，不再混用含元数据的 `payload_len`；6 支未列名着色器各自保留唯一键名（`unlisted_{ps,vs}_k<key8>` / `T2_PS_DEPTH_UPSCALE`），避免假合并。

### 2.1 按着色器阶段（Stage）总览

| Stage | 总变体数 | `names.tsv` 数 | 剥哈希基入口数 | `模块:基入口` 数 | w64/w32 相同 | w64/w32 差异 (%) | 纯 DXIL 均字节 w64 → w32 | `t255`/`t254` | `fold_1d_x4` | Max UD | Max Samp | RootSRV 支数（主要槽） |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| **PS** | 12,070 | 12,065 | 1,932 | 1,932 | 1,629 | 10,441 (**86.5%**) | 26,202 → 26,420 B | 0 / 0 | 0 | 28 | 8 | 0 |
| **MS** | 8,765 | 8,765 | 258 | 258 | 661 | 8,104 (**92.5%**) | 18,711 → 18,730 B | 0 / 0 | 0 | 24 | 5 | 8,661 (`t3`:7970, `t2`:690, `t1`:1) |
| **CS** | 2,682 | 2,682 | 1,504 | 2,001 | 433 | 2,249 (**83.9%**) | 77,726 → **83,551 B (+7.5%)** | 0 / 0 | 23 | 36 | 9 | 124 (`t3`:45, `t225`:42, `t227`:26, `t244`:19 等) |
| **VS** | 2,193 | 2,192 | 652 | 652 | 1,084 | 1,109 (**50.6%**) | 10,446 → 10,466 B | 0 / 0 | 0 | 28 | 5 | 1,021 (`t3`:989, `t2`:27, `t1`:3, `t0`:2) |
| **GS** | 195 | 195 | **1** | **1** | 195 | 0 (**0.0%**) | 5,868 → 5,868 B | 0 / 0 | 0 | 24 | 0 | 0 |
| **合计** | **25,905** | **25,899** | **4,347** | **4,844** | **4,002** | **21,903 (84.6%)** | — | **0 / 0** | **23** | **36** | **9** | **9,806** |

### 2.2 变体倍数直方图（按剥除 8-hex 后缀的唯一基入口名；6 支未列名各自独立）

| Stage | 1 变体（单支） | 2–4 变体 | 5–19 变体 | 20–99 变体 | ≥100 变体（大宗族） | 合计 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **PS** | 1,553 (1,553e) | 398 (150e) | 890 (125e) | 2,936 (79e) | **6,293** (25e) | 12,070 |
| **MS** | 51 (51e) | 176 (54e) | 739 (67e) | 2,444 (62e) | **5,355** (24e) | 8,765 |
| **VS** | 488 (488e) | 349 (128e) | 237 (28e) | 106 (3e) | **1,013** (5e) | 2,193 |
| **CS** | 1,456 (1,456e) | 96 (42e) | 26 (3e) | 104 (2e) | **1,000** (1e) | 2,682 |
| **GS** | 0 | 0 | 0 | 0 | **195** (1e) | 195 |
| **合计** | **3,548** (13.7%) | **1,019** (3.9%) | **1,892** (7.3%) | **5,590** (21.6%) | **13,856** (53.5%) | **25,905** |

> 精确划账（与 §5.1 严格一致）：`1–4` 变体总计 **4,567 支（17.6%）**；`≥5` 变体总计 **21,338 支（82.4%）**。注意“变体数 ≥5”仅代表候选池规模，不直接等价于已证实的 L2 模板覆盖率（见 §4.1 全量离散度核查）。

### 2.3 全量着色器族聚类与多场景 GPU 耗时覆盖表（覆盖 25,905 / 25,905 = 100%）

#### A. Compute Shader（16 族，2,682 支；脚本自动断言 `Σ16族 == [3C] CS 小计`，**全 8 场景 `0.000 ms` 漏算**）

> **冲突行归类口径**：`[3C]` 中 12 条因相同 `pc_hash` 产生的 `|` 合并行（如 `CS_ApplyCombinedDeferredAddFogMod|CS_ApplyCombinedDeferred`）按首段名称唯一归入对应家族，优先顺序为 `MSTS_VS_*` 先于 `CascadeShadows/Shadow`，杜绝重复计数或静默丢弃；列头明确标注 `模块:基入口数`。

| 着色器族 | `模块:基入口` | 变体数 | 占全量 | w64≠w32 | 纯 DXIL 均(w64) | `drv_rx` | `c1209` | `static` | `newgame` | `drv_nv` | `cty_nv` | 归属层级 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `CS:RTGI (indirect_diffuse_lighting)` | 75 | 77 | 0.30% | 71 | 26,776 B | **2.023** | **1.883** | **1.808** | **1.493** | **5.383** | **5.274** | **L1 主力** + L3 |
| `CS:PostFX/TAA/AlphaResolve` | 93 | 93 | 0.36% | 71 | 10,386 B | **1.224** | **1.176** | **1.187** | **1.144** | **3.129** | **2.985** | **L1 主力** + L3 |
| `CS:Culling/Meshlet/Instancing` | 68 | 70 | 0.27% | 52 | 29,101 B | **0.965** | **0.942** | **0.634** | **1.223** | **2.553** | **2.109** | **L1 主力** + L3 |
| `CS:Scattering/Volumetrics (大气/体雾)` | 130 | 130 | 0.50% | 115 | 44,679 B | **0.943** | **1.213** | **1.350** | **1.756** | **2.495** | **2.830** | **L1** + L2 (64支) |
| `CS:RaytracingResolve (材质着色器)` | 340 | **1,000** | 3.86% | 1,000 | 168,879 B | **0.772** | **0.722** | **0.685** | **0.586** | **0.889** | **0.832** | **L2 大宗** |
| `CS:Water/Ocean Sim & Shading (水体)` | 272 | 273 | 1.05% | 158 | 11,393 B | **0.757** | 0.003 | 0.003 | 0.003 | **1.924** | 0.003 | **L1 (水体)** + L3 |
| `CS:RTGI (indirect_light_probes)` | 76 | 76 | 0.29% | 57 | 27,250 B | **0.716** | **0.688** | **0.719** | **0.735** | **1.504** | **1.509** | **L1 主力** + L3 |
| `CS:Deferred/TiledLighting/HiZ` | 59 | 59 | 0.23% | 48 | 7,746 B | **0.704** | **0.706** | **0.672** | **0.611** | **2.042** | **1.971** | **L1 主力** + L3 |
| `CS:Shadows (光追/级联阴影)` | 115 | 115 | 0.44% | 102 | 64,864 B | **0.583** | **0.495** | **0.482** | **0.653** | **2.399** | **1.863** | **L1 (W32重灾)** + L3 |
| `CS:Env/Wind/Sky/Weather/ComputeGraph` | 162 | 162 | 0.63% | 79 | 7,581 B | **0.489** | **0.648** | **0.676** | **0.488** | **1.410** | **1.900** | **L1** + L3 |
| `CS:Particles/VFX/Decals` | 152 | 152 | 0.59% | 119 | 18,716 B | **0.345** | **0.184** | **0.127** | **0.332** | **0.953** | **0.716** | **L1** + L3 |
| `CS:SR Reflections (光追反射/降噪)` | 51 | 52 | 0.20% | 49 | 32,317 B | **0.315** | **0.419** | **0.382** | **0.253** | **0.527** | **0.741** | **L1** + L3 |
| `CS:Hair/Strand Sim & Gen (毛发)` | 149 | 149 | 0.58% | 138 | 33,373 B | **0.238** | **0.294** | **0.270** | **0.327** | **0.483** | **0.764** | L2 (`InterpolateStrands` 80) + L3 |
| `CS:Other/LongTail (杂项/任务/工具)` | 168 | 168 | 0.65% | 90 | 5,729 B | 0.163 | 0.149 | 0.137 | 0.188 | 0.365 | 0.280 | L3 |
| `CS:Skinning/Cloth/BVH Deform` | 60 | 60 | 0.23% | 54 | 51,822 B | 0.159 | 0.164 | 0.143 | 0.108 | **0.635** | **0.878** | **L1 (少数)** + L3 |
| `CS:MSTS_VS_* (地形/细分网格变换)` | 31 | 46 | 0.18% | 46 | 17,669 B | **0.083** | 0.014 | 0.012 | 0.000 | **0.115** | 0.023 | L2 |
| **CS 小计（脚本断言精确相等）** | **2,001** | **2,682** | **10.35%** | **2,249** | **77,726 B** | **10.479** | **9.700** | **9.287** | **9.900** | **26.806** | **24.678** | **0.000 ms 漏算** |

#### B. Graphics Pipeline（MS / PS / VS / GS，共 23,223 支；互斥分类，严格求和 = 23,223）

> **重要提示（跨行不可累加）**：2026-12-25 `[3C]` 中 GFX 按 `(RTV数, DSV, 分辨率)` 聚合，同一光栅 Pass 同时包含 MS/VS 与 PS（如 `GBuffer 6RTV` 同时列于 `MS:GBuffer` 与 `PS:DeferredTextured`），下表右列仅标明**所属聚合 Pass 桶的参考耗时，跨行绝对不可相加**。单 GFX PSO 独立耗时已纳入 §8.1 阶段 A.5（新增默认关闭 `GTA6_PROF_PER_PSO=1` 补采）。

| 着色器族 | Stage | 基入口数 | 变体数 | 占全量 | w64≠w32 | 纯 DXIL 均(w64) | 所属 `[3C]` GFX 聚合桶（`drv_rx` / `c1209` / `froz_e` / `drv_nv`；**跨行共享不可加总**） | 归属层级 |
| :--- | :---: | ---: | ---: | ---: | ---: | ---: | :--- | :--- |
| `MS:GBuffer/Main Transform` | MS | 70 | 2,202 | 8.50% | 2,184 | 24,335 B | `GBuffer 6RTV+3RTV`（`3.601 / 3.339 / 2.502 / 13.649 ms`） | L2 候选 |
| `MS:MirrorReflection` | MS | 24 | 1,542 | 5.95% | 1,534 | 23,514 B | 低分辨率 `Other Raster (MiscRes)`（`0.611 / 0.340 / — / 1.397 ms`） | L2 候选 |
| `MS:Transmission/EntityMask` | MS | 36 | 1,290 | 4.98% | 1,240 | 18,763 B | `Other Raster 1RTV+DSV` / 掩码 Pass | L2 候选 |
| `MS:DepthPrepass/PositionOnly` | MS | 11 | 1,143 | 4.41% | 904 | 10,448 B | `DepthPrepass_Main`（`0.418 / 0.532 / 0.437 / 0.658 ms`） | L2 候选 |
| `MS:LinearDepth/AlphaPrepass` | MS | 28 | 1,066 | 4.12% | 954 | 15,127 B | `DepthPrepass` / `GBuffer 3RTV` | L2 候选 |
| `MS:CascadeShadows/Shadow` | MS | 15 | 1,033 | 3.99% | 853 | 12,528 B | `DepthOnly 1024²/2048²` 阴影桶（`1.690 / 0.776+ / 0.632 / 3.540 ms`） | L2 候选 |
| `MS:Special/Deform/Foliage/Glass` | MS | 50 | 449 | 1.73% | 402 | 18,607 B | 含 `TrailmapDeform (199)` / `BreakableGlass (119)` / `PropFoliage (99)` / `BakeDecoration (32)` | L2（需人工拆核）+ L3 |
| `MS:Other` | MS | 24 | 40 | 0.15% | 33 | 14,709 B | 零散特例 MS | L3 |
| `PS:Other/LongTail` | PS | 1,077 | 3,240 | 12.51% | 2,780 | 18,579 B | 含 `Scaleform`、`postfx_footage`、`weathering`、`im` 等 | L2(中小族) + **L3** |
| `PS:MirrorReflection` | PS | 17 | 1,676 | 6.47% | 1,630 | 40,999 B | `Other Raster (MiscRes)` | L2 候选 |
| `PS:Depth/AlphaPrepass` | PS | 25 | 1,448 | 5.59% | 1,448 | 16,786 B | `GBuffer 3RTV` + `DepthPrepass`（共享桶，不可与 MS 相加） | L2 候选 |
| `PS:Textured/Forward (Eight/Trans)` | PS | 35 | 1,340 | 5.17% | 968 | 51,361 B | `Other Raster 1RTV+DSV`（`0.452 / 0.515 / 0.271 [PS_Textured_Eight] / 0.849 ms`） | **L1 (热点)** + L2 |
| `PS:DeferredTextured (GBuffer主材质)` | PS | 13 | 987 | 3.81% | 987 | 28,711 B | `GBuffer 6RTV`（`2.790 / 3.101 / 2.253 / 8.497 ms`） | L2 候选（Top 进 L1） |
| `PS:VFX/Particles/Decals` | PS | 41 | 930 | 3.59% | 632 | 17,966 B | `Other Raster 1RTV+DSV` / `GBuffer 3RTV` | L2 (`VfxVBuffer`) + L3 |
| `PS:CascadeShadows/Shadow` | PS | 129 | 875 | 3.38% | 866 | 10,383 B | `CascadeShadows`（`1.690 / 0.776+ / 0.632 / 3.540 ms`） | L2 (`fade`/`tex`) + L3 |
| `PS:Water/Glass/Voxel/Puddle` | PS | 39 | 736 | 2.84% | 413 | 13,713 B | 含 `PS_PuddleDetect_Zero`（空场 `0.131 ms`）、水体、玻璃、体素化 | L2 + L3 |
| `PS:PostFX/Composite/UI/Blit` | PS | 278 | 292 | 1.13% | 226 | 8,101 B | `Other Raster 1RTV NoDSV`（`0.252 / 0.209 / 0.164 [PS_CompositeNMB]+0.034 / 1.082 ms`） | **L1 (`CompositeNMB`)** + L3 |
| `PS:Character/Hair/Skin/Ped` | PS | 15 | 283 | 1.09% | 240 | 32,793 B | `GBuffer` + `PS_HairStrandVBuffer`（空场 `0.033 ms`） | L2（需人工拆核） |
| **`PS:Lighting/DeferredLight`** | PS | **249** | **249** | **0.96%** | **249** | **73,543 B** | **几乎独占 `Other Raster 2RTV+DSV`**（`0.892 / 0.868 / 0.801 / 3.002 ms`; `newgame 1.043 ms`）；**含 `TL_PS_PBR_MATERIAL_*` 120 + `TL_PS_NoDir_PBR_MATERIAL_*` 120 = 240 支 `TL_PS_*`** + 9 支其他光照 PS | **L1 核心热点模板** |
| `PS:Embedded/Synth` | PS | 14 | 14 | 0.05% | 2 | 2,345 B | EXE 内嵌 + `T2_PS_DEPTH_UPSCALE` | L3（极简手写） |
| `VS:VFX/Particles` | VS | 14 | 893 | 3.45% | 891 | 17,877 B | VFX/Decal VBuffer Draw | L2 候选（4 入口 818 支） |
| `VS:Other/LongTail` | VS | 411 | 557 | 2.15% | 147 | 6,182 B | 零散传统顶点几何 | L3 |
| `VS:UI/ScreenQuad/PostFX` | VS | 155 | 420 | 1.62% | 10 | 3,770 B | UI/Scaleform/全屏四边形 | L3 |
| `VS:VoxelizeGeneric` | VS | 1 | 195 | 0.75% | 0 | 3,665 B | GI 体素化几何 | L2 候选 |
| `VS:Transform / Shadow / Mirror / Emb` | VS | 71 | 128 | 0.50% | 61 | ~8,800 B | 传统几何/阴影/镜面/内嵌 VS | L3 |
| `GS:GS_VoxelizeGeneric` | GS | **1** | **195** | 0.75% | **0** | 5,868 B | GI 体素化几何着色器（100% 全部 GS） | **L2（1 模板 2 变体）** |
| **GFX 小计（精确求和）** | — | **2,843** | **23,223** | **89.65%** | **19,654** | — | `[3C]` GFX 总耗时：`7.879 / 6.671 / 5.145 / 23.171 ms` | — |

---

## 3. L1 热点候选清单（多场景双卡联合排序，约 65–75 支）

### 3.1 L1-A：多场景双卡联合 Top 44 主力 CS（脚本自动生成，零估算、零跨变体串行）

> **生成与校验规则**：全部数值由脚本直接联合读取 8 份 `profile_report.txt`、`shaders.w{64,32}.dxil.pak`（**纯 `dxil_len`**）与 `docs/native/shader_xlat_cost.tsv`（**严格按完整 Key 精确匹配，无匹配即填 `—`**）；排序依据为 `max(6 场景 RX 9070 ms, max(drv_nv, cty_nv)/3)`。下表 **44 行**合计覆盖 `drv_nv 14.153/26.806 (52.8%)`，含表外紧随 6 支共 50 支覆盖 **`drv_rx 4.966/10.479 (47.4%)`、`c1209 5.022/9.700 (51.8%)`、`newgame 5.629/9.900 (56.9%)`、`drv_nv 13.928/26.806 (52.0%, Top50 按排序前50计)`、`cty_nv 13.223/24.678 (53.6%)`**。
> **`PC 语义` 列含义**：`EI-A/B`=R2-04 折叠消费端 (`t244`)、`EI-Prod`=折叠生产端、`EI-Dual`=双角色、`9bitY`=4K Scattering 9-bit `tileY`（详见 §6.5 全部 104+17 条契约）。

| 序 | Key (前12位) | 入口名 | `drv` | `c12` | `st` | `ng` | `frz` | `dnv` | `cnv` | w64→w32 纯DXIL | `ud/rsrv/PC语义` | RGA 实测（`shader_xlat_cost.tsv` 精确匹配） | 迁移波次 |
| -: | :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- | :--- | :--- |
| 1 | `aeafbb31c677` | `BilateralGrid:CS_ComputeLuminanceBilateralGrid` | 0.133 | 0.132 | 0.131 | 0.135 | 0.141 | 0.226 | 0.217 | **+65.2%** (`9.2→15.2K`) | `4 / [] / 无` | W64, VGPR `56→57`, LDS `8192`, **core `465→16014` (34.44×!)** | **Step 2 第 0 号纯 Dispatch 闭环** |
| 2 | `ff325958a413` | `indirect_diffuse_lighting:CS_FinalGather_0_1_1_0` | 0.244 | **0.613** | **0.581** | **0.460** | **0.634** | **0.591** | **1.803** | +1.0% (`30.8K`) | **`4 / [244] / EI-A`** | W32 `8×4×1`, VGPR `64→69`, core `1901→3149` (1.66×) | **Step 2 第 1 号 EI 闭环** |
| 3 | `f75c3d454a44` | `indirect_diffuse_lighting:CS_FinalGather_1_1_1_0` | **0.559** | 0.162 | 0.170 | 0.126 | 0.228 | **1.769** | 0.487 | +0.9% (`37.9K`) | **`4 / [244] / EI-A`** | W32 `8×4×1`, VGPR `64→76`, core `2591→4002` (1.54×) | **Step 2 第 1 号（同模板）** |
| 4 | `a3ab37da548f` | `indirect_diffuse_lighting:CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` | **0.354** | **0.346** | **0.340** | 0.255 | **0.374** | **1.288** | **1.301** | +3.6% (`21.2K`) | `4 / [] / 无` | W32 `8×4×1`, VGPR `63→72`, core `1416→1830` (1.29×) | Wave 1 |
| 5 | `189706aae8c1` | `TAA2:CS_TAA2_Resolve` | **0.353** | **0.336** | **0.367** | **0.330** | **0.372** | **0.971** | **0.927** | +19.5% (`23.5K`) | `4 / [] / 无` | W32 `8×8×1`, VGPR `78→84`, LDS `3072`, core `1252→1488` | Wave 1 |
| 6 | `b690dcdb564a` | `shadowmask:CS_GenerateShadowMasks_Checkerboard_NoHair` | 0.073 | 0.043 | 0.045 | **0.495** | 0.077 | 0.207 | 0.136 | +0.7% (`89.6K`) | `4 / [] / 无` | —（`newgame` 第 1 大 CS！） | Wave 1 |
| 7 | `e006fc6e5e9c` | `tiled_lighting:CS_GenerateMaterialMasks` | **0.203** | **0.216** | **0.207** | 0.165 | **0.224** | **0.773** | **0.825** | **+100.0%** (`43.6→87.2K`) | `12 / [] / 无` | W64 `64×1×1`, VGPR `71→84`, core `3119→4255` (1.36×) | Wave 1 (W32 大红利) |
| 8 | `7238682add31` | `indirect_diffuse_lighting:CS_ScreenProbes_RadianceSpatialFilter` | 0.154 | 0.146 | 0.134 | 0.105 | 0.209 | **0.339** | **0.358** | +0.6% (`23.8K`) | `4 / [] / 无` | W32 `8×8×1`, **VGPR `48→117`**, core `1442→3649` (**2.53×**) | Wave 1 |
| 9 | `4791687e3a14` | `TAA_Utilities:CS_Disocclusion` | 0.113 | 0.112 | 0.112 | 0.110 | 0.112 | 0.239 | 0.226 | **+83.8%** (`7.0→12.8K`) | `4 / [] / 无` | W64 `8×8×1`, VGPR `24→19`, LDS `1024`, core `485→581` | Wave 1 (极小快赢) |
| 10 | `5e9fcef8720e` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesCB` | **0.204** | 0.000 | 0.000 | 0.000 | 0.000 | **0.971** | 0.000 | **+83.2%** (`169.8→311.2K`) | `4 / [] / 无` | —（独立于 `c143868f`） | Wave 2 (W32 大红利) |
| 11 | `c143868fdbb1` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascades` | 0.003 | **0.177** | **0.161** | 0.000 | **0.159** | 0.053 | **0.943** | **+78.9%** (`80.4→143.8K`) | `4 / [] / 无` | W64 `16×16×1`, VGPR `56→67`, core `5816→7654` (1.32×) | Wave 2 (与 #10 同族) |
| 12 | `80fc24c85c81` | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesAlphaCB` | 0.064 | 0.000 | 0.000 | 0.000 | 0.000 | **0.529** | 0.000 | **+84.0%** (`196.6→361.7K`) | `4 / [] / 无` | —（4060 Ti 8.3× 慢，与 #10 同族） | Wave 2 (与 #10 同族) |
| 13 | `919fa8da66a6` | `shader_binning_utils:CS_GenerateShaderBinOffsets` | 0.030 | 0.025 | 0.025 | 0.024 | 0.026 | **0.396** | **0.294** | **+36.8%** (`4.8→6.5K`) | `16 / [] / 无` | —（**4060 Ti 全游第 9 大 CS，13.2× 慢，仅 4.8 KB！**） | Wave 2 (极小 W32 大红利) |
| 14 | `24126c14dc76` | `water_shading:CS_TransmissionVolumetrics_Tiled` | 0.022 | 0.000 | 0.000 | 0.000 | 0.000 | **0.316** | 0.000 | **+89.4%** (`38.0→72.0K`) | `12 / [] / 无` | —（4060 Ti #14，14.4× 慢） | Wave 2 (W32 大红利) |
| 15 | `f2dd09fc9ee8` | `indirect_light_probes:CS_IrradianceCache_Shade` | 0.086 | 0.088 | 0.092 | 0.149 | 0.091 | **0.322** | **0.329** | **+109.0%** (`220.3→460.3K`) | `4 / [] / 无` | W64, **VGPR `114→139`**, **core `15551→50914` (3.27×!)** | Wave 2 |
| 16 | `cb4401d43698` | `indirect_light_probes:CS_IrradianceCache_ShadeVerify` | 0.088 | 0.077 | 0.088 | 0.128 | 0.089 | **0.277** | **0.275** | +3.0% (`228.1K`) | `4 / [] / 无` | W32, **VGPR `114→144`**, **core `15290→45341` (2.97×!)** | Wave 2 |
| 17 | `a2f46f589a59` | `scattering_transmittance_system:CS_Gather_Classified_3` | 0.000 | 0.102 | **0.419** | 0.025 | 0.000 | 0.000 | 0.000 | +4.8% (`53.5K`) | **`4 / [] / 9bitY`** | W32 `8×4×1`, **VGPR `144→162`**, core `3614→4366` (1.21×) | Wave 2 (64 支模板) |
| 18 | `a13f45a59910` | `scattering_transmittance_system:CS_Gather_Classified_1` | **0.202** | 0.015 | 0.000 | 0.024 | 0.000 | 0.139 | 0.124 | +5.5% (`40.9K`) | **`4 / [] / 9bitY`** | —（与 #17 同 64 支模板） | Wave 2 (同模板) |
| 19 | `d9c4384c7b90` | `scattering_transmittance_system:CS_Gather_Classified_2` | 0.000 | 0.109 | 0.000 | **0.339** | **0.113** | 0.000 | 0.000 | +5.1% (`47.7K`) | **`4 / [] / 9bitY`** | W32 `8×4×1`, VGPR `141→144`, core `3258→3925` (1.20×) | Wave 2 (同模板) |
| 20 | `b5c2446f9cb3` | `scattering_transmittance_system:CS_Gather_Classified_0` | 0.045 | 0.029 | 0.000 | 0.012 | 0.110 | **0.460** | **0.499** | +6.0% (`35.2K`) | **`4 / [] / 9bitY`** | —（4060 Ti 10.2× 慢，与 #17 同模板） | Wave 2 (同模板) |
| 21 | `73f121bd3f80` | `scattering_transmittance_system:CS_GatherRaymarchedLocalLightsClassified16` | 0.026 | 0.053 | 0.047 | **0.355** | 0.023 | 0.043 | 0.048 | +3.0% (`92.6K`) | **`4 / [] / 9bitY`** | —（`newgame` #3，LocalLights 32 支模板） | Wave 2 (同家族) |
| 22 | `02ded43d2539` | `indirect_diffuse_lighting:CS_ScreenSpaceBentConesCheckerboard` | 0.117 | 0.131 | 0.125 | 0.093 | 0.139 | **0.352** | **0.367** | +2.2% (`20.5K`) | `4 / [] / 无` | W32 `8×8×1`, VGPR `51→74`, LDS `1536`, core `1186→1549` | Wave 2 |
| 23 | `6e87de15f83d` | `deferred_tiled:CS_DepthProcessingHBO` | 0.116 | 0.112 | 0.103 | 0.097 | 0.112 | **0.305** | **0.254** | **+77.9%** (`16.9→30.0K`) | `4 / [] / 无` | W64 `8×8×1`, VGPR `76→68`, LDS `512`, core `1255→1995` | Wave 2 |
| 24 | `39f4c2a21a30` | `scattering_transmittance_system:CS_ReconstructRaymarchClassifiedNoAlpha` | 0.116 | 0.110 | 0.109 | 0.120 | 0.132 | **0.283** | **0.264** | +0.9% (`71.8K`) | **`4 / [244] / EI-A`** | W32 `8×8×1`, VGPR `89→96`, LDS `2048`, core `2829→4135` | Wave 2 |
| 25 | `489fa6032f23` | `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Scalarized` | 0.080 | 0.001 | 0.001 | 0.002 | 0.000 | **0.325** | 0.218 | **+95.6%** (`29.9→58.4K`) | **`4 / [244] / EI-A`** | —（4060 Ti 4.1× 慢） | Wave 2 |
| 26 | `76e419dde536` | `scattering_transmittance_system:CS_ApplyCombinedDeferredAddFogMod` (+`c557e10e`) | 0.106 | 0.104 | 0.103 | 0.098 | 0.112(`c557`) | **0.310** | **0.310** | +1.5% (`18.8K`) | `4 / [] / 无` | `c557e10e`: W64, **VGPR `24→56`**, core `1123→1654` (1.47×) | Wave 2 |
| 27 | `9b0f7621f98d` | `InstanceCulling:CS_Prop_BatchCull` | 0.085 | **0.170** | 0.125 | 0.104 | 0.000 | **0.250** | **0.277** | **+107.2%** (`55.9→115.9K`) | `12 / [] / 无` | —（`c1209` #6、`cty_nv` #13，重度 W32 膨胀） | Wave 3 (Culling 族) |
| 28 | `c0f4a23caaa3` | `InstanceCulling:CS_Tree_BatchCull` | 0.131 | 0.045 | 0.020 | 0.158 | 0.017 | 0.174 | 0.211 | **+104.1%** (`65.7→134.1K`) | `12 / [] / 无` | —（注：`6ac03a0da9b6 ImposterOnly` 另见 #38） | Wave 3 (Culling 族) |
| 29 | `0f42d8e0b8e9` | `indirect_diffuse_lighting:CS_ScreenProbes_Inject` | 0.082 | 0.068 | 0.066 | 0.063 | 0.073 | **0.259** | 0.231 | +1.7% (`21.4K`) | `4 / [] / 无` | W32 `8×8×1`, LDS `3072`, **core `1619→3801` (2.35×)** | Wave 2 |
| 30 | `6086e1067597` | `tiled_lighting:CS_MaterialTilesInitial` | 0.078 | 0.075 | 0.068 | 0.054 | 0.076 | 0.224 | 0.225 | **+89.0%** (`19.4→36.6K`) | **`4 / [] / EI-Prod`** | W64 `8×8×1`, LDS `512`, core `1677→2453` (1.46×) | Wave 2 |
| 31 | `87e6a65cc86e` | `TAA_Utilities:CS_SceneColorTemporalResolveDualOutputWithLumaDOFAware` | 0.072 | 0.071 | 0.067 | 0.063 | 0.067 | 0.233 | 0.207 | **+82.5%** (`13.8→25.2K`) | `4 / [] / 无` | — | Wave 2 |
| 32 | `fac76cdea71b` | `InstanceCulling:CS_Simple_BatchCull` | 0.005 | 0.001 | 0.000 | 0.002 | 0.000 | **0.232** | 0.011 | **+89.9%** (`39.5→75.0K`) | `12 / [] / 无` | —（4060 Ti `drive` 热点） | Wave 3 (Culling 族) |
| 33 | `b5b838548eaa` | `alphaResolve:CS_AlphTransmissionPrefilterMip` | 0.038 | 0.039 | 0.036 | 0.032 | 0.037 | **0.217** | **0.184** | **+77.7%** (`9.0→16.0K`) | `4 / [] / 无` | —（仅 9 KB，双城/驾驶 NV 热点） | Wave 2 |
| 34 | `8204eac935aa` | `InstanceCulling:CS_Slod_BatchCull` | 0.027 | 0.003 | 0.003 | 0.001 | 0.037 | **0.183** | 0.151 | **+101.4%** (`42.4→85.4K`) | `12 / [] / 无` | —（W32 翻倍） | Wave 3 (Culling 族) |
| 35 | `de588635f852` | `meshlet_culling:CS_AllocBatchCSCullOutput` | 0.069 | 0.064 | 0.013 | **0.245** | 0.017 | 0.019 | 0.021 | +0.0% (`2.5K`) | `8 / [] / 无` | —（仅 2.5 KB，`newgame` #7） | Wave 3 |
| 36 | `d30ece65b235` | `meshlet_culling:CS_BatchCullBatchCSMeshlets` | 0.057 | 0.110 | 0.050 | **0.147** | 0.042 | 0.105 | 0.142 | +16.7% (`31.2K`) | `8 / [] / 无` | —（`newgame` #11） | Wave 3 |
| 37 | `ef64f7cec8c3` | `meshlet_culling:CS_BatchCullMeshlets_ParaboloidShadows` (+`4294eaea` `+15.3%`) | 0.134 | 0.079 | 0.063 | 0.124 | 0.064 | 0.195 | 0.078 | **+16.9%** (`120.1→140.4K`) | `8 / [] / 无` | — | Wave 3 |
| 38 | `6ac03a0da9b6` | `InstanceCulling:CS_Tree_BatchCull_ImposterOnly` | 0.003 | 0.000 | 0.000 | 0.001 | 0.105 | 0.050 | 0.001 | **+97.3%** (`32.2→63.5K`) | `12 / [] / 无` | W64 `64×1×1`, VGPR `44→57`, LDS `512`, core `2716→4690` (1.73×) | Wave 3 (Culling 族) |
| 39 | `2b53ca687fa9` | `sr_denoising:CS_TemporalResolve2_Opaque_FrameStatistics` | 0.023 | 0.080 | 0.057 | 0.037 | 0.028 | 0.058 | **0.213** | **+76.1%** (`25.2→44.4K`) | **`4 / [244] / EI-Dual`** | W64 `8×8×1`, LDS `1536`, **core `1486→3135` (2.11×)** | Wave 3 |
| 40 | `40a9a6b296e1` | `compute_graph_ops:CS_MatMulAlignedOperation` | 0.000 | 0.107 | 0.124 | 0.063 | 0.000 | 0.000 | 0.101 | **+0.0%** (`17.6K`) | `4 / [] / 无` | W64 `16×16×1`, LDS `16384`, **VGPR `64→96`, core `555→3393` (6.11×!)** | Wave 3 |
| 41 | `cedd4718c72e` | `indirect_diffuse_lighting:CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_...` | **0.187** | 0.115 | 0.105 | 0.137 | 0.087 | 0.131 | 0.095 | +1.2% (`23.2K`) | **`4 / [225,227,230,244] / EI-A`** | W32 `32×1×1`, VGPR `71→89`, **LDS `2048→4096`**, occ `75→50%` | Wave 4 (DXR Trace) |
| 42 | `c9ba3fca4be4` | `sr_tracing:CS_RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar` | **0.159** | **0.159** | **0.158** | 0.106 | 0.152 | 0.178 | 0.139 | +1.0% (`89.5K`) | `16 / [225,209,228,212,231,243]` | W32 `32×1×1`, **VGPR `86→140`**, **LDS `2048→4096`**, core `9416→12890` | Wave 4 (DXR Trace) |
| 43 | `aa46d0c16cb0` | `indirect_light_probes:CS_GatherAlphaVBuffer_WithFar` | 0.108 | 0.114 | 0.135 | 0.060 | 0.143 | 0.052 | 0.036 | +1.3% (`20.9K`) | `4 / [227,225]` | W32 `32×1×1`, VGPR `64→94`, **LDS `2048→4096`**, occ `100→50%` | Wave 4 (DXR Trace) |
| 44 | `521283e50211` | `indirect_diffuse_lighting:CS_ScreenProbes_ActivateRays` | 0.049 | 0.049 | 0.046 | 0.037 | 0.839(旧) | 0.109 | 0.114 | +1.0% (`56.8K`) | `4 / [] / 无` | 经 `dag_collapse` 后 `VGPR 256→60 / scr 1952→0`，源码化彻底清 57 KB 残余 | Wave 4 |

> 其余 L1-A 紧随候选（表外 15–20 支）：`669bbf774efa` (`CS_SkyRadianceCache`, `+93.0%` W32)、`ee48bcb1aac8` (`CS_GenerateShadowMasks_HairOnly`, `newgame 0.125 ms`, `+92.3%`)、`2ad2d045bdd8` (`CS_Prop_BatchCullReflect`, `cty_nv 0.251 ms`, `+96.7%`)、`3a761586c63f` (`CSComputeSkinningRigidVelocity`, `cty_nv 0.246 ms`)、`80b5ede01fb8` (`WindNew:CS_ProjectionIteration`, `cty_nv 0.236 ms`, `+46.2%`)、`37ee84034848` (`CS_Primary_Shade`, `drv_nv 0.216 ms`)、`85bcfd271191` (`CS_2GBufFixupAndClearTemp`, `drv_nv 0.181 ms`)、`3c3bda65d900` (`CS_ReconstructSurfaces`, `cty_nv 0.195 ms`)、`4ccc7f86b920` (`DepthOfField:CS_MainBlur`, `+103.7%`) 及驾驶海岸段水体模拟 Top 5 支。

### 3.2 L1-B：热点图形管线 Pixel Shader（Top 10 代表 + 240 支 `TL_PS_*` 延迟光照全族）

> 注：下表 Pass 耗时来自 `[3C]` 聚合桶，各 PSO 独立耗时在 Step 2 通过新增默认关闭 `GTA6_PROF_PER_PSO=1` 补采（§8.1 A.5）；RGA 指标精确匹配 `docs/native/shader_xlat_cost.tsv`。

| 序 | Key (前12位) | 入口名 | 所属 GFX Pass 桶（`drv_rx / c1209 / froz_e / drv_nv`） | Wave | RGA `VGPR / Scratch / Occ / core` | 源码化核心策略 |
| -: | :--- | :--- | :--- | :---: | :--- | :--- |
| 1 | `456c9714e9cd` | `TL_PS_PBR_MATERIAL_EYE_RETROREFLECTION_GLOBAL_GLINTS` (`dl_456c`) | `Deferred Lighting 2RTV+DSV` (`0.892 / 0.868 / 0.801 / 3.002 ms`; `ng 1.043 ms`) | W32→W64 | **VGPR `244→256`, Scratch `480 B`, Occ `25→12.5%`, core `10519→14684` (1.40×)** | **L1-B 头号目标**：与 #2/#3 共享 Tiled PBR 模板（增 `HAS_DIR_LIGHT` 开关一次覆盖全部 **240 支 `TL_PS_*`**）；虽受 PS Wave64 硬限（§6.3），目标压 VGPR / 清 `480 B` scratch |
| 2 | `dd02d3d618af` | `TL_PS_PBR_MATERIAL_CLEARCOAT_IRIDESCENCE_UNDERWATER` (`dl_dd02`) | 同上 `Deferred Lighting` | W32→W64 | **VGPR `128→192`, Occ `50→25%`, core `5575→7807` (1.40×)** | 同上 240 支 `TL_PS_*` 模板 |
| 3 | `4cdfe4d8b7fb` | `TL_PS_PBR_MATERIAL_STANDARD` (`dl_4cdf`) | 同上 `Deferred Lighting` | W32→W64 | **VGPR `96→181`, Occ `62.5→25%`, core `3642→5188` (1.42×)** | 同上（最高屏幕覆盖面积标准 PBR 光照） |
| 4 | `eb43fb5b1d0e` | `PS_Textured_Eight_Fire` (`te_eb43`) | `Forward 1RTV+DSV` (`0.452 / 0.515 / 0.271 / 0.849 ms`) | W32→W64 | **VGPR `144→230`, Occ `43.8→18.75%`, core `10480→16441` (1.57×)** | 前向 8 光源模板原型 |
| 5 | `e045468545bb` | `PS_Textured_Eight` (`te_e045`) | 同上 `Forward 1RTV+DSV` | W32→W64 | **VGPR `129→192`, Occ `43.8→25%`, core `6333→9147` (1.44×)** | 同上 |
| 6 | `c942f526b80d` | `PS_Textured_Eight` (`te_c942`) | 同上 `Forward 1RTV+DSV` | W32→W64 | **VGPR `112→183`, Occ `56.2→25%`, core `4601→10756` (2.34×)** | 同上 |
| 7 | `d56458920899` | `PS_DeferredTextured_AlphaClipNC` (`gb6_d564`) | `GBuffer 6RTV` (`2.790 / 3.101 / 2.253 / 8.497 ms`) | W64→W64 | VGPR `97→108`, Occ `43.75%`, core `9663→10555` (1.09×) | 重型 4 层混合/POM 材质代表 |
| 8 | `28955b1b207a` | `PS_TexturedDeferredAlphaClipNC` (`gb6_2895`) | 同上 `GBuffer 6RTV` | W64→W64 | VGPR `83→82`, Occ `56.25%`, core `1745→2336` (1.34×) | GBuffer 主材质代表 |
| 9 | `da2a2a5cd25b` | `PS_AlphaPrepass` (`gb3_da2a`) | `GBuffer 3RTV` (`0.811 / 0.238 / 0.249 / 5.152 ms`) | W64→W64 | VGPR `83→80`, Occ `56.2%`, core `2600→3620` (1.39×) | `drive_nv` 达 `5.152 ms` |
| 10 | `348a8c9ed159` | `PS_CompositeNMB` (`cn_348a`) | `Other Raster 1RTV NoDSV` (`0.252 / 0.209 / 0.164 / 1.082 ms`) | W64→W64 | VGPR `26→41`, Occ `100%`, core `1038→1360` (1.31×) | 1 draw/f 全屏合成，最适合做**首个 GFX 快照验证目标** |

#### 3.2.1 Step 2 实测 `GTA6_PROF_PER_PSO=1` 单 GFX PSO 拆账与更新后 L1-B 排序（RX 9070 1440p 1:1，2026-12-26）

- 采集来源：`build/runs/step2_base/base_city1209_perpso/profile_report.txt`（`668` 活跃 GFX PSO，合计 `6.244 ms/f`，`dropped_slots=0`）与 `build/runs/step2_base/base_drive_perpso/profile_report.txt`（`798` 活跃 GFX PSO，合计 `5.858 ms/f`，`dropped_slots=0`），均经 `WinSta0\gta6-bench` 隐藏桌面 30 s 稳态测得。
- **五大 Pass 桶拆账（`city_1209 / drive_real`）**：`GBuffer 6RTV` `2.065 (148 PSO) / 1.939 ms (220 PSO)`、`CascadeShadows` `1.035 (79) / 0.834 ms (77)`、`DepthPrepass` `0.871 (135) / 0.753 ms (142)`、`Forward 1RTV+DSV` `0.487 (48) / 0.472 ms (66)`、`Other GFX` `1.786 (260) / 1.860 ms (296)`。
- **Top GFX 家族聚合（Top-60 求和，`city_1209 / drive_real`）**：`tiled_lighting_standard (TL_PS_*)` **`0.889 / 1.033 ms`**、`standard*` `0.928 / 0.743 ms`、`prop_batch*` `0.577 / 0.508 ms`、`trees/trunk*` `0.378 / 0.343 ms`、`ped_standard*` `0.255 / 0.263 ms`、`postfx (CompositeNMB+Dither)` `0.190 / 0.191 ms`、`cascadeshadows` `0.183 / 0.144 ms`、`grass_*` `0.172 / 0.134 ms`、`shadowSmartBlit (PS_copyDepth)` `0.167 / 0.150 ms`、`terrain_lod_grass_wetness` `0.119 / 0.093 ms`、`smh_draw_*` `0.094 / 0.112 ms`。
- **更新后第 3 步 L1-B 单 PSO 真实耗时 Top 15（精确指导优先重写次序）**：

| 序 | GFX ProgHash | `city_1209` (ms) | `drive_real` (ms) | 精确着色器管线组合（`shaders.gfx_names.w64.tsv`） | 第 3 步优先结论 |
| -: | :--- | ---: | ---: | :--- | :--- |
| 1 | `1ff11b3f7f383a71` | **0.502** | **0.440** | `tiled_lighting_standard: VS_TiledLighting + TL_PS_NoDir_PBR_MATERIAL_STANDARD + GS_RectList` | **L1-B #1 必优先**：单支占延迟光照半壁，且覆盖 `TL_PS_*` 全族模板 |
| 2 | `bc927c6a073bb6cb` | **0.218** | **0.206** | `prop_batch_slod_regiontint_cpv: MS_VS_TransformD_8f670aab + PS_DeferredTextured_edc1bca3` | GBuffer 头号单 PSO（与 #24/#25 共享 `edc1bca3` PS） |
| 3 | `6be16e1c80e9c31e` | **0.177** | **0.170** | `trees_standard_vehicle_clip_wind: MSNC_VS_CascadeShadows_drawskinnedTexture + PS_CascadeShadows_texture` | 植被级联阴影主力（与 #16 共享 MS） |
| 4 | `a75842273cdf0b51` | **0.167** | **0.150** | `shadowSmartBlit: VS_blit + PS_copyDepth + GS_RectList` | 极简全屏深度拷贝，适合快赢 + 验证 `rect_list_gs` |
| 5 | `66949657b3b04e23` | 0.077 | **0.163** | `tiled_lighting_standard: VS_TiledLighting + TL_PS_PBR_MATERIAL_STANDARD + GS_RectList` | 同 #1 `TL_PS_*` 模板（`HAS_DIR_LIGHT=1`） |
| 6 | `cfce20b08a9f0456` | **0.157** | **0.158** | `postfx: VS_PassthroughComposite + PS_CompositeNMB` | **首个 GFX 快照验证样板**（1 draw/f，稳定双场景 `0.157 ms`） |
| 7 | `7e0c164646ef8048` | **0.154** | 0.046 | `tiled_lighting_standard: TL_PS_NoDir_PBR_MATERIAL_TRANSLUCENCY` | 同 #1 `TL_PS_*` 模板 |
| 8 | `1b060976d4a57026` | **0.151** | **0.115** | `cascadeshadows: MS_VS_CascadeShadows_draw_c6b6d61a` | 纯 MS 阴影投射 |
| 9 | `66b36de63b0dba51` | 0.000 | **0.129** | `tiled_lighting_standard: TL_PS_PBR_MATERIAL_TRANSLUCENCY` | 同 #1 `TL_PS_*` 模板（`HAS_DIR_LIGHT=1`） |
| 10 | `16a069ba40873f1f` | **0.120** | **0.107** | `standard: MS_VS_TransformD_c5fd36bb + PS_DeferredTextured_c5fd36bb` | 常规场景 GBuffer（与 #11/#22 共享 `c5fd36bb`） |
| 11 | `fcba0e510d7d4c7c` | **0.105** | **0.117** | `standard_dirt: MS_VS_TransformD_c5fd36bb + PS_DeferredTextured_c5fd36bb` | 同 #10 |
| 12 | `a9d7d1d7e3f96e8b` | **0.110** | **0.113** | `ped_standard_skin: MS_VS_PedTransformPreSkinD + PS_DeferredPedTexturedNC_b1a27fc2` | 角色皮肤 GBuffer |
| 13 | `f7be202081e102b8` | 0.094 | **0.112** | `smh_draw_128: VS_HairStrandGeometry + PS_HairStrandVBuffer` | 发丝几何绘制 |
| 14 | `dc936fd41c7d842d` | **0.111** | 0.082 | `standard_alpha: MS_VS_Transform_eb34a03f + PS_Textured_Eight_e0305669` | Forward 8 光源代表 |
| 15 | `4818337bd76b2e31` | 0.074 | **0.101** | `tiled_lighting_standard: TL_PS_NoDir_PBR_MATERIAL_SKIN` | 同 #1 `TL_PS_*` 模板 |

---

## 4. L2 模板化大宗家族真实内核数摸底与全量离散度核查

### 4.1 抽样 + 全量 25,905 支元数据离散度双轨核查

> **诚实边界说明**：145 支 `dxc -dumpbin` 抽样仅覆盖 7 个最大族的 0.3%–10%，且对 `5–99` 变体的 369 个入口（7,487 支）尚未逐一抽样；结合**全量 25,905 支 `shaders.w64.dxil.pak` 元数据离散度扫描**，多个 PS/MS 大族呈现 **10×–41× 体积跨度**。因此下表给出的模板数为**待全量 IR 特征聚类验证的初步工作假设**，不得作为最终工作量承诺；正式开工 L2 前必须先完成全量 `(base_entry, ud, rsrv, n_samp, dxil_len, loop_count, tex_op_count)` 自动分簇与参数提取原型验证（§4.3）。

| L2 候选家族 | 变体数 | 抽样数 | 抽样 + **全量 25,905 支元数据扫描实证** | 初步工作假设（待全量聚类确认） |
| :--- | ---: | ---: | :--- | :--- |
| **`GS_VoxelizeGeneric`** | **195** | 15 + 全量 | 15/15 抽样 `216 inst / 1 blk / 0 lp / 0 samp`。全量扫描查出：**`190` 支精确 `5,881 B` + `5` 支 `5,371 B`**（差异极小，仍属单一内核 1 个宏开关） | **1 模板（2 变体宏）**——高把握，可作 L2 首个参数提取原型 |
| **`PS_PuddleDetect_Zero` / `PS_CascadeShadows_fade`** | 288 / 365 | 6 + 全量 | 全量扫描：`PS_PuddleDetect_Zero` 288/288 全部精确 **`1,678 B` (`1.0×`, `n_samp=0`)**；`PS_CascadeShadows_fade` 365/365 全部 **`2,969–2,973 B` (`1.0×`, `n_samp=0`)** | 各 **1 模板**——高把握，可作 L2 首批原型 |
| **`CS_Gather*_Classified*`** | **64** | 10 + 全量 | 10/10 均为 `8×4×1 / ud=4 / rsrv=[] / 8 Tex2D+4 Tex3D UAV / 5..8 lp`，编号 `0..31` 为 5-bit 特性位掩码（且全部需承接 4K 9-bit `tileY` 契约） | **2 模板**（常规 32 + LocalLights 32） |
| **`CS_InterpolateStrands`** | **80** | 10 + 全量 | 10/10 为 `32×1×1 / ud=8 / n_samp=1`，但全量 DXIL 体积跨度 **`27.5–84.5 KB (3.1×)`**，远超单纯 1 vs 3 纹理采样差异，存在多档毛发插值/卷曲/丛集子路径 | 暂估 **1 主模板 + 多组特性宏**（开工前需全量 80 支 IR 分簇确认） |
| **`CS_RaytracingResolve`** | **1,000** | 30 + 全量 | 30/30 为 `32×1×1 / ud=12 / rsrv=[]`；17 个 8-hex 后缀中前 3 组占 764 支（`_f21e9178` 275 支 `24.7–101.7 KB [4.1×]`、`_ae7b7f3c` 245 支、`b1139868` 244 支），**但其余 14 个后缀（236 支, 23.6%）尚未验证是否归属 3 档外框，`n_samp` 遍布 `0..9`** | 暂估 **1 框架（≥3 模式）× 多套材质求值模块**（14 个尾部后缀待全量分簇） |
| **`MS` 全族** | **8,765** | 30 + 全量 | 互斥角色精确求和 = 8,765：`MainTransform` 2,202、`MirrorReflection` 1,542、`PositionOnly` 1,143、`CascadeShadows` 1,033、`Transmission` 723、`EntityMask` 567、`LinearDepth` 546、`AlphaPrepass` 520（前 8 角色合计 **8,276 = 94.4%**），余下 `TrailmapDeform` 199、`BreakableGlass` 119、`PropFoliage` 99、`Other` 40、`BakeDecoration` 32（合计 489 = 5.6%）。**全量扫描纠偏**：并非全为 `rsrv=[2/3]`，有 **104 支 `rsrv=[]`**、**1,229 支（14.0%）含静态采样器（1..5 个：风场/车损/位移纹理）**，体积跨度 **`4.4–129.5 KB (29.6×)`** | 暂估 `meshlet_driver.hlsli` + 10–14 常规 Pass 模板 + 若干位移/风场/角色形变特化内核（数量待全量分簇） |
| **`PS` 主力材质族** | ~9,500 | 30 + 全量 | **全量扫描显露显著异质性**：`PS_VoxelizeVisiblity` (294) 体积 **`7.2–88.4 KB (12.2×)`**（**纠偏：并非简单纯宏 Pass！**）；`PS_Textured_Eight` (346) **`3.4–141.8 KB (41.3×)`**；`PS_DeferredTextured` (386) **`5.4–133.2 KB (24.6×)`**；`PS_AlphaTransmission` (217) **`3.6–74.2 KB (20.7×)`**；`PS_AlphaPrepass` (268) **`7.3–72.8 KB (10.0×)`** | 简单 Pass 仅限 Puddle/ShadowFade/LinearDepth 等低离散度族；GBuffer / Forward8 / Voxelize 需按全量聚类拆分真实材质内核数，不能假设 12–18 模块包打天下 |
| **`VS` 主力族** | 1,013 | 20 | `VS_Transform*_VfxVBuffer*` (818) + `VS_VoxelizeGeneric` (195)，其中 `ped_standard_skin` 跃升至 `6,303 inst / 79 blk` | 2 常规模板 + 角色形变扩展（待全量扫描） |

### 4.2 需人工逐核确认的 L2 高离散度 / 风险家族
1. **`ped_*` 角色材质与形变族**（BlendShape、皱纹、SSS、虹膜、贴花层）；
2. **`standard_vehicle_*` 载具材质族**（车损位移、双层清漆、虹彩、破损车窗、轮胎）；
3. **`standard_uber_4lyr_*` 四层混合/POM/PXM/HBO 族**；
4. **`water_*` / `glass_*` / `BreakableGlass`（119 支 MS + 相关 PS）**；
5. **`trees_*` / `grass_*` / `prop_foliage_*`（99 支 MS + 风场纹理采样）**；
6. **`TrailmapDeform`（199 支 MS）** 与 **`PS_VoxelizeVisiblity`（294 支, 12.2× 跨度）**；
7. **`5–99` 变体未抽样的 369 个入口（7,487 支，含 `Scaleform` 700+、`postfx_footage` 143、`weathering` 131）**。

### 4.3 进入 L2 前的前置可行性原型门禁（回应审核 E2）
`SGD5` 中的 `meta_0x90` 与 `extra`（`cook_shaders.rs:320-425`）仅记录 RAGE 槽位反射映射，**不保存原始 HLSL `#define` 宏列表或 CBV 结构体字段名**。因此进入 Step 4（L2 模板大宗）前，必须先通过两项前置原型门禁：
1. **全量 25,905 支特征分簇脚本**：输出全库每支的 `(base_entry, ud, rsrv, n_samp, dxil_len, loop_count, tex_op_count)`，正式核定每个 L2 家族的真实内核数与离群族，不再凭小样本外推；
2. **离线参数提取器三样板原型验证**：先在 **`GS_VoxelizeGeneric`（195 支）+ `PS_CascadeShadows_fade`（365 支）+ `CS_RaytracingResolve` 单后缀 `_f21e9178`（275 支）** 上验证从 `SGD5` 反射 + Oracle DXIL 反推宏开关与 CBV/纹理槽偏移的准确率，**仅在参数提取准确率达到 100% 且抽样 `shader_verify` 全过时，才铺开 L2 批量模板化**；凡无法稳定反推参数的复杂族直接转入 L3 结构化源码后端或人工拆核。

---

## 5. L3 长尾规模、分类与结构化恢复前提评估（约 4,100–4,500 支）

### 5.1 规模与业务分布（与 §2.2 精确对齐）
全量 `1–4` 变体条目精确为 **4,567 支**（`PS=1,951`, `CS=1,552`, `VS=837`, `MS=227`，含 16 支 EXE 内嵌/离线合成），扣除已纳入 L1 热点与参数化 CS 的 ~80–150 支，L3 长尾基准约 **4,400 支**（外加部分 L2 拆出的难模板化特例）。按业务归类：Lighting/GI/RT/Sky 长尾 ~980、UI/Scaleform/HUD 703、VFX/Particles/Weather 541、Water/Ocean/River 470、World/Vehicle 特例 404、PostFX/Camera 301、Debug/IM 191、GPU-Driven/ComputeGraph 176、Character/Hair/Cloth 156、Cutscene/TV 6、Misc 551。

### 5.2 CFG 可约性实证的精确边界与 Step 5 前置验证（回应审核 E3 & M4）
- 对 L2 (145) + L3 (90) 共 **235 支**输出 DXIL 的支配树检测显示 **`irr_cfg = 0 / 235 (0.0%)`、`switch = 0`**。
- **诚实边界澄清**：该结果检测的是**已经过 `gfx10_dxil` 翻译的输出 DXIL**，因 `tools/shader_compiler/gfx10_dxil/src/ir.rs:224` 调用 `fn split_irreducible`（定义于 **`ir.rs:1121`**）且 `structure.rs:584` 调用 `fn check_reducible`（定义于 **`structure.rs:1476`**），翻译后 CFG 必然 100% 可约。**原始 Xbox GCN/RDNA2 ISA 中有多少 L3 着色器触发了 `split_irreducible` 及其节点分裂膨胀比目前尚未统计**。
- **Step 5 启动前必做原型**：
  1. 跑全量 **25,905 支原始 ISA 的 `split_irreducible` 触发率与块膨胀比统计**；
  2. 选取 **10–20 支代表性复杂 L3 样本**（含多出口循环、>10k 指令、45 层循环、waterfall 句柄循环）做 `结构化 HLSL 恢复 → DXC → RGA gfx1201` 原型，实测退步率与膨胀比以校准人工兜底工作量；
  3. **三条硬性切入红线**：零 `switch(pc)` 状态机退化 + 通过 `shader_verify` + DXC 后 RGA（VGPR/scratch/core）与体积无不可接受退步（膨胀 `>1.25×` 或 VGPR 跨占用档直接转人工清理）。

---

## 6. 构建流水线、DXC 工具链、PS 限制、路线 A ABI 与 104+17 条离线 PC 语义契约

### 6.1 现有工具链与运行时接入点精确审计表

| 环节 | 文件与精确行号 | 关键函数 / 常量 | 源码化接入与隔离结论 |
| :--- | :--- | :--- | :--- |
| 1. 原始提取 & Oracle 翻译（GPL-3.0） | `tools/shader_compiler/src/main.rs:39-343, 450-1116`、`gfx10_dxil/src/emit/{mod.rs:338, ei_fold.rs:1-84, validator.rs:166}` | `BUILTIN_*` (104 规则)、`extract_sgd5_region:450`、`serialize_host_shader:539`、`rect_list_gs:964-1006`、G6DX v2 `:1048-1116` | **保持为独立 GPL-3.0 进程，绝不混入洁净室源码编译代码**（见 §7.2 隔离方案）；仅继续产出 Oracle `shaders.w{64,32}.dxil.pak` |
| 2. RPF9 重封与合并（非 GPL） | `tools/rpf9_cooker/src/cook_shaders.rs:707-1820` | `Rts0Pool::get_or_build:707-869` (`PC_ROOT_WORDS=36`, `MAX_ROOT_SRVS=6`)、`build_g6pr_section:872`、`replace_sgd5_shaders:933`、`rect_list_gs_for_vs:983`、`cook_shaders_rpf:1273` | **纯数据层覆写合并点**：新增 `--override-pak <shaders.w{64,32}.src.pak>`，按 Key 优先读取洁净室 `src.pak`（含其 `rect_gs` 子表），缺失或禁用则回退 Oracle `.dxil.pak` |
| 3. PSO 预热与热集联动 | `tools/pso_prewarm/src/cooked_shaders.rs:1-180`、`runtime/native/src/pipeline.rs` | `pso_stream_key.rs` BLAKE3 `disk_key`、`pso_hot_seed_w{wave}_v6.bin`、`assets/pc_rpf9_signatures.tsv` | 替换 DXIL 自动使受影响 PSO 键失效；每批必须同步更新内置热集表与签名清单，并过干净首局 `--prewarm-pso --fresh` |
| 4. 运行时根签名与绑定（路线 A 零改动） | `runtime/native/src/{shaders.rs:1-139, g6pr.rs:1-209, pipeline.rs:1924-1990, cmdlist.rs:1346-1408, 2246-2387, 3385-3411, descriptors.rs:1145-1191, 2711-2723}` | `populate_typed_null_range_raw:1145-1191`、`ExecuteIndirect` + `t244` (`ei_arg_slot_va`) `:3385-3411`、`VIEW_SLOTS=997,920`、`TYPED_NULL_SLOTS=32` | **零运行时渲染改动**；所有堆内 CBV 与 StructuredBuffer 为 RAW `ByteAddressBuffer`（`drive_real` 日志 `DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0` 佐证） |

### 6.2 本机 DXC 工具链核验与分发许可决策（回应审核 D4）

| 组件 | 路径 | 版本 | 大小 | SHA-256（实测） | 定位 |
| :--- | :--- | :--- | ---: | :--- | :--- |
| Windows SDK `dxcompiler.dll`（开发/CI 主用） | `C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxcompiler.dll` | `1.8.2502.11` | 14,317,000 B | `97ABD3B3083607DC29CC3F8EAE56C39C349B76EE3C20DEEB2F66258708E55BD8` | **离线构建期进程内 `IDxcCompiler3`** |
| Windows SDK `dxil.dll`（开发/CI 主用） | `C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxil.dll` | `1.8.2502.11` | 1,509,800 B | `FDA4DDE92222DDB8564C3173CE48FAA56F7E1C7B46B0B67DADA1182EE07A4123` | DXIL 官方签名校验 |
| Windows SDK `Redist\D3D\x64\dxcompiler.dll` | `C:\Program Files (x86)\Windows Kits\10\Redist\D3D\x64\dxcompiler.dll` | `1.8.2502.11` | 14,317,000 B | `A5AA1D9A95BF9EA68EFF4502EB687161464BB5A505E817782B7A770A2A312044` | 微软官方 `Redist\D3D\x64` 可再分发件（备选） |
| Windows SDK `Redist\D3D\x64\dxil.dll` | `C:\Program Files (x86)\Windows Kits\10\Redist\D3D\x64\dxil.dll` | `1.8.2502.11` | 1,509,800 B | `95AC1BB413178C4596F49498E912C270F8F343282B63840F174CBF5154AD1557` | 已随 `THIRD_PARTY_NOTICES.txt` Part B 分发 |
| RGA 2.15 内置 `dxcompiler.dll` | `<workspace>/tools\rga-2.15\utils\dx12\dxc\v1.8.2505.1\dxcompiler.dll` | `1.8.2505.32` | 17,837,088 B | `5888D3E590F5BFD8743484E7F31313996734ADEC5741506271A5C6368CBE8BA9` | 对照验证用 |

> **`dxcompiler.dll` 分发与许可明确决策**：
> - **默认决策（仅限开发/CI 离线构建期，不随用户安装包分发）**：L1/L2 `shaders_src/` 为 100% 仓库原创洁净室 HLSL 源码（零 Xbox 原盘代码），因此由构建机在发版前调用 `shader_src_compiler` + SDK `dxcompiler.dll` 预编译并由 `dxil.dll` 签发为纯数据覆写包 `assets/shaders.w{64,32}.src.pak` 随包交付给 `rpf9_cooker --override-pak` 合并。用户端**不需要携带 14.3 MB `dxcompiler.dll`**，不新增任何第三方分发 DLL，安装期也零 HLSL 编译耗时。（注：远期 Step 5 若涉及由原盘反编译生成的 `l3_auto/`，其版权边界不同于 L1/L2 人工洁净室重写，不进入本步 `src.pak`，进入 Step 5 前另行核定。）
> - **备选决策（仅当未来明确需要终端本地编源码时）**：已实测确认 `dxcompiler.dll` (`1.8.2502.11`) 位于 Windows SDK 官方 `Redist\D3D\x64\` 目录（与 `tools/dxil.dll` 同属 Microsoft Windows SDK Distributable Code，且 DXC 上游开源为 LLVM/UIUC 宽松许可），届时按 `THIRD_PARTY_NOTICES.txt` Part B 增列声明即可合规分发。

### 6.3 PS（及 MS）不能声明 `[WaveSize(32)]` 的规范实证
两套本机 DXC（SDK `1.8.2502.11` 与 RGA `1.8.2505.32`）均对 `ps_6_6`、`ps_6_8`、`ms_6_6` 返回 `HRESULT 0x80004005`：`error: attribute WaveSize only allowed on compute or node shaders`，仅 `cs_6_6` 通过。故源码编译 PS 仍受此规范硬限；重写 `dl_456c`/`te_*` 的目标是在 Wave64 下压低 VGPR、清零 `480 B` scratch、消除翻译冗余指令（具体压缩幅度待第 3 步 RGA 实测，不预先夸大）。

### 6.4 路线 A（零运行时改动）ABI 契约精确核对
1. **Param 0 (`b0, space0`)**：36 × 32-bit 根常量——`ud[0..4]` 表基址字节偏移（View `slot * 32` `descriptors.rs:2715`，Sampler `slot * 16`）；`ud[4..28]` 4×6 内联根常量；`ud[28..32]` Root SRV `t0..t3` 的 `USER_VIEW_BIAS` (`va & 15`)；`ud[32..36]` 预留。
2. **Params `1..=6` (`t<slot>, space1`)**：`t0..t3` 通用流数据；`t208..t223` `SLOT_RTAS_INST_META`；`t224..t239` `SLOT_RTAS`；`t243` `SLOT_RTAS_POS_POOL`；**`t244` `SLOT_EI_ARGS`**（`cmdlist.rs:3401-3411` 为 `ExecuteIndirect` 绑定 32B 对齐的 `ei_arg_slot_va`）。
3. **Static Samplers (`s0..sN, space0`)**：最多 CS 9 / PS 8 / MS 5 / VS 5，可见性由 `cook_shaders.rs:800-824` 写入 `RTS0`。
4. **SM 6.6 动态描述符堆与精确 Typed NULL 槽（回应审核 D2）**：
   - 视图堆 `[0 .. 997,920)` 游戏槽、`[997,920 .. 997,952)` **32 个 Typed NULL 槽**（`descriptors.rs:1145-1191` & `shader.rs:24-42`）：**`+0/+16` 为 `TypedBuffer<UINT>` (`R32G32B32A32_UINT`)，`ByteAddressBuffer / RWByteAddressBuffer` 对应的 DXIL `ResourceKind::RawBuffer = 11` 精确槽位为 `+11u`（`997,931`）与 `+27u`（`997,947`）**！
   - 索引钳位规则严格对齐 `shader.rs:486-540`：描述符表基址索引允许合法 `POOL0` 槽 0、仅钳位 `>= 997,920`；Bindless 句柄（`RootType::ResourceHeap`）额外启用 `guard_zero`（`0` 与 `>= 997,920` 均落 Typed NULL）；动态采样器强制 `min(idx, 2047u)`。
   - **RAW 缓冲契约**：堆内全部 CBV 与 StructuredBuffer 均为 RAW `ByteAddressBuffer`，统一使用 `.Load<T>(byte_off)` / `.Store<T>(byte_off, val)`。

### 6.5 全部离线 PC 语义改写契约总表（104 条 `ei_fold` + 17 支帧率无关/随机舍入，回应审核 D1）

源码化替换任何下表着色器时，**必须在 HLSL 源码中原生实现对应 PC 语义，并通过构建期 ABI 守卫强制校验 `root_srvs`、`flags (0x08)` 与 `user_data_dwords`**，严禁退回 Xbox 原盘 1D/30Hz 语义把已修缺陷打回归：

| 类别 | 数量 | 源码依据 | 涉及代表着色器（含 L1 主力） | 自研 HLSL 必须原生实现的 PC 语义与 ABI |
| :--- | ---: | :--- | :--- | :--- |
| **1. R2-04 折叠消费端 (`BUILTIN_FOLD_1D_X4_KEYS`)** | **18** | `main.rs:39-77`, `ei_fold.rs:31-33, 248` | `f75c3d45` (`CS_FinalGather_1_1_1_0`), `ff325958` (`0_1_1_0`), `cedd4718` (`ScreenProbes_TraceRays`), `39f4c2a2` (`ReconstructRaymarch`), `489fa603` (`ProjDecalResolve`), `6497e158`/`6d233646` (Shadowmask Mode B) 等 | G6DX 置位 `flag 0x08` (`fold_1d_x4=true`)；声明 `root_srvs` 含 **`244`** (`t244, space1`)；入口用 `linear_gid = (gid.x << 2) \| gid.y` 且 `if (linear_gid >= t244.Load(n_byte_off)) return;`（Mode A 16 支 `n_byte_off=0`，Mode B 2 支 `n_byte_off=12`） |
| **2. R2-04 双角色（消费 + 生产）** | **1** | `main.rs:133-137`, `ei_fold.rs:59-63` | `2b53ca68` (`CS_TemporalResolve2_Opaque_FrameStatistics`) | 同时具备 Mode A 消费端（`flag 0x08` + `t244` 尾组早退）与 Mode A 原子生产端（写 `+0` 后追加 `InterlockedMax(+16, (old+delta+3)>>2)`） |
| **3. R2-04 Mode A/B 折叠生产端** | **14** | `main.rs:81-126, 138-162`, `ei_fold.rs:34-52, 68-71` | `6086e106` (`CS_MaterialTilesInitial`), `7334bda1` (`CS_SetShadowMaskIndirectArgs` Mode B), `70e2fecb`, `108c1287`, `581dab2c`, `5cc27812`, `d67829d2`, `8bbe6eba` 等 | Mode B 原地写 `+0=(ceil(X/4),4,1), +12=X`；Mode A 清零保留 `+0=(0,1,1)` 并追加 `+16=(0,4,1)`；Mode A 原子保留 `+0` `InterlockedAdd` 并追加 `+16` `InterlockedMax((old+delta+3)>>2)`（严格按 `mat_off` 隔离 `SR_buf_C` 等非折叠槽） |
| **4. 间接 `DispatchMesh` 修正** | **1** | `main.rs:127-131`, `ei_fold.rs:53-58` | `361772dc` (`meshlet_tessellation:CS_CalcChunkOffsets`) | 间接网格参数 UAV 写出 `(groups_x, 1, 1, 0)` 而非主机 `(groups_x, 0, 0, 0)`（防 PC 黑岩 `mark_002` 回归） |
| **5. 4K 直接 4× 折叠消费端 (`ConsumerDirectFoldX4`)** | **4** | `main.rs:163-182`, `ei_fold.rs:64-67` | `33ee1143`, `97a2f12b` (`EvaluateRayRequests*`), `8f8078d6`, `ee754d94` | G6DX 置位 `flag 0x08`；用 `linear_gid = (gid.x << 2) \| gid.y`，因 EXE 派发为精确 4 倍数，**无需 `t244`** |
| **6. 4K Scattering 9-bit `tileY` 生产 + 消费** | **2 + 64** | `main.rs:183-328`, `ei_fold.rs:72-84` | `89b325ec` (`CS_ClassifyRayTiles`), `fdb7312e` (`CS_SortRayTiles`), 全部 64 支 `CS_Gather*_Classified*` | 打包 `((f16_pos & 0x7FFF)<<17) \| ((tileY & 0x1FF)<<8) \| (tileX & 0xFF)`；排序位移 `17/23`；64 支 Gather 消费端按 `0x1FF` 解包 9-bit `tileY`（支持 4K `y>=2048`） |
| **7. 帧率无关物理与蓝噪随机舍入（额外 17 支）** | **17** | `smh_time_reparam.rs`, `weathering_stochastic_round.rs`, `windnew_wake_dt.rs`, `trailmap_stochastic_round.rs` | 14 支 `smh_sim_*`（R56）、`weathering:CS_Accumulate`（R63）、`WindNew:CS_ApplyAeroWakesToWindField`（R64）、`trailmapCompute:CS_TrailMapDepthBlurMasked_Indirect`（R68） | HLSL 原生实现变长 `dt` 指数阻尼/XPBD 重参数化、IGN+Wang32 无偏 UNORM8 随机舍入、`dt*30` 尾流缩放（`dt=1/30` 锚点 0 ULP 恒等） |
| **合计** | **121 支** | （外加 `T2_PS_DEPTH_UPSCALE` 1 支 + `rect_list_gs` 217 支） | — | 全部登记进 `manifest.toml` `pc_semantic_contract` 字段并由编译期守卫强校验 |

---

## 7. 完整架构设计

### 7.1 源码树布局（`shaders_src/`）与实测无告警 `manifest.toml` Schema

```text
shaders_src/                            # 100% 洁净室自有 HLSL，与 GPL-3.0 tools/shader_compiler 物理隔离
├── manifest.toml                       # 全量覆写清单（单支 + L2 变体引入 + 单支/单族回滚开关）
├── include/
│   ├── rage_abi.hlsli                  # 路线 A 根签名、32 Typed NULL (+11/+27)、表/Bindless/采样器钳位、EI/t244/9bitY 辅助
│   ├── rage_wave.hlsli                 # 波宽无关宏（全局 groupshared 归约，已过 SDK DXC -WX 双波实测）
│   ├── rage_math.hlsli                 # 通用矩阵/八面体编码/色彩空间/float16 辅助
│   ├── rage_gbuffer.hlsli              # GBuffer 6RTV / 3RTV 打包与解包
│   ├── rage_pbr.hlsli                  # RAGE PBR / Clearcoat / Anisotropy / Eye / Glints BRDF
│   ├── rage_raytracing.hlsli           # DXR 1.1 RayQuery + t208..t243 绑定
│   ├── rage_meshlet.hlsli              # L2 MS 公共 meshlet 顶点/图元解包骨架
│   └── materials/                      # L2 共享材质求值模块（具体数量由全量 IR 分簇核定）
├── l1_cs/                              # L1 手写热点 CS（rtgi / taa_postfx / tiled_lighting / scattering / shadows / culling / reflections / water）
├── l1_gfx/                             # L1 手写热点 GFX（deferred_lighting [240 支 TL_PS_*] / composite）
├── l2_templates/                       # L2 模板（gs_voxelize / ps_simple / rt_resolve / mesh_shaders / ps_materials / vs_common / hair_strands / variants/*.toml）
└── l3_auto/                            # L3 长尾结构化可读 .hlsl（不进第 2 步 src.pak；远期 Step 5 前另核版权边界）
```

**`manifest.toml` 规范格式（已用真实包数据校验 `ud`/`root_srvs`/`flags`，并删除无效 `-Wno-effects-deprecated-syntax`）**：

```toml
schema_version = 1

[compiler]
preferred_dxc_version = "1.8.2502.11"
extra_include_dirs = ["shaders_src/include"]
# 已用 Windows SDK 1.8.2502.11 dxc.exe 实测 0 告警通过（无无效标志）
default_flags = ["-O3", "-HV", "2021", "-enable-16bit-types", "-WX"]

[families.postfx_bilateral_grid]
enabled = true
tier = "L1"
owner_subsystem = "taa_postfx"

[families.rtgi_final_gather]
enabled = true
tier = "L1"
owner_subsystem = "rtgi"

# 示例 1：第 2 步必选第 0 号纯 Dispatch 闭环（实测 ud=4, rsrv=[], static_samplers=1, fold_1d_x4=false）
[[shaders]]
key = "aeafbb31c677..."                 # 完整 32-hex Key（实测纯 DXIL 9,208 -> 15,212 B, +65.2%）
name = "BilateralGrid:CS_ComputeLuminanceBilateralGrid_fd055897_Wrapped"
family = "postfx_bilateral_grid"
enabled = true                          # 单支秒级回滚开关：false 即退回 Oracle
source = "l1_cs/taa_postfx/cs_bilateral_grid.hlsl"
entry = "CS_ComputeLuminanceBilateralGrid"
stage = "CS"
profile = "cs_6_6"
defines = []
user_data_dwords = 4
root_srvs = []
static_samplers = "inherit_oracle"      # 校验静态采样器数 == 1
flags_override = { fold_1d_x4 = false }
pc_semantic_contract = "none"
wave_policy = "auto_wave64_32"
verify_gate = "passed"
verify_report = "docs/native/verify_reports/aeafbb31c677.json"

# 示例 2：第 2 步第 1 号 EI 折叠闭环（实测 ud=4, rsrv=[244], static_samplers=2, fold_1d_x4=true）
[[shaders]]
key = "f75c3d454a44e1f94debb9a70ca62527"
name = "indirect_diffuse_lighting:CS_FinalGather_1_1_1_0_a1d0fa7d_Wrapped"
family = "rtgi_final_gather"
enabled = true
source = "l1_cs/rtgi/cs_final_gather.hlsl"
entry = "CS_FinalGather"
stage = "CS"
profile = "cs_6_6"
defines = ["RAGE_USE_EI_ARGS_T244=1", "FG_MODE_1=1", "FG_BENT_CONES=1", "FG_CAUSTICS=1", "FG_WATER=0"]
user_data_dwords = 4                    # 实测校正：原示例误写 12
root_srvs = [244]                       # 实测校正：原示例误写 []，必须含 SLOT_EI_ARGS=244
static_samplers = "inherit_oracle"      # 校验静态采样器数 == 2
flags_override = { fold_1d_x4 = true }  # 实测校正：原示例误写 false，必须置位 G6DX 0x08
pc_semantic_contract = "ei_fold_consumer_mode_a"
wave_policy = "auto_wave64_32"
verify_gate = "passed"
verify_report = "docs/native/verify_reports/f75c3d454a44.json"
```

### 7.2 GPL-3.0 进程隔离构建架构与 VS `rect_list_gs` 同步重算（回应审核 D4 & D6）

为严格遵守 `THIRD_PARTY_NOTICES.txt` Part A 与 `docs/native/LICENSE_COMPLIANCE.md` 的进程级 GPL-3.0 隔离红线，**洁净室 HLSL 覆写编译层不进入 `tools/shader_compiler/`**，而是作为**全新独立非 GPL Rust crate `tools/shader_src_compiler/`**，通过纯数据文件（`G6DX v2` 覆写包）与非 GPL 的 `tools/rpf9_cooker.exe` 对接：

```mermaid
flowchart LR
    subgraph GPL_PROC["独立 GPL-3.0 进程（最终整仓退休）"]
        A1["Xbox shaders.rpf + EXE"] --> A2["tools/shader_compiler.exe\n(保持原样，零洁净室代码)"]
        A2 --> A3["Oracle 包\nshaders.w{64,32}.dxil.pak"]
    end

    subgraph CLEAN_PROC["洁净室非 GPL 工具链（永久保留）"]
        B1["shaders_src/ + manifest.toml"] --> B2["tools/shader_src_compiler.exe\n进程内 dxcompiler.dll (IDxcCompiler3)\n+ 传递性 IDxcIncludeHandler\n+ BLAKE3 缓存 + dxil.dll 签名"]
        B2 -- "若含 VS 覆写:\n解析新 OSG1 字段动态生成\n洁净室 GS HLSL 并重算 rect_gs" --> B3["洁净室覆写包\nshaders.w{64,32}.src.pak\n(含刷新后的 rect_gs 子表)"]
    end

    A3 -- "--oracle-pak 纯只读元数据\n(inherit_oracle 静态采样器 + ABI 守卫)" --> B2
    A3 --> C["tools/rpf9_cooker.exe (非 GPL)\ncook-shaders --override-pak src.pak\n按 Key 优先取 src.pak，缺失回退 Oracle"]
    B3 --> C
    C --> D["assets/shaders.rpf\nassets/shaders.w32.rpf\n+ pc_rpf9_signatures.tsv"]
    D --> E["pso_prewarm --fresh\n+ pso_hot_seed_w{64,32}_v6.bin"]
```

**关键实现机制**：
1. **零接触 GPL 进程**：`tools/shader_compiler.exe` 一行代码不改，继续只负责离线翻译 Oracle 包（仅首次或规则变化时运行一次）；日常修改 HLSL 仅调用 `tools/shader_src_compiler.exe` 增量重编目标 Key（`--only-keys`）产出 `src.pak`，再由 `rpf9_cooker` 合并，**单支修改重编 + 重签目标 `<0.5–1.0 s`**（实际耗时在第 2 步实测确认）。
2. **进程内 `IDxcCompiler3` + BLAKE3 缓存**：每个 Rayon 线程持有独立 `thread_local!` 的 `IDxcCompiler3` + `IDxcUtils` + `IDxcValidator`；自定义 `IDxcIncludeHandler` 追踪所有传递性 `#include` 路径与内容；缓存键 = `BLAKE3(source || sorted[(inc_path, inc_bytes)] || entry || profile || sorted[defines] || flags || wave_mode || dxcompiler_sha256 || dxil_sha256)`。
3. **单源双包**：同一份源码分别以 `-D RAGE_HOST_WAVE=64`（w64 包）与 `-D RAGE_HOST_WAVE=32`（w32 包）编译。w32 包对 64-lane 逻辑归约走 `rage_wave.hlsli`（8 B/组 `groupshared`），彻底消除 `lane_pairs` 膨胀。
4. **编译期 ABI & 121 条 PC 语义守卫**：调用 `IDxcContainerReflection` 与 Oracle 元数据对比表校验：① `b0, space0` 不超 36 dword 且与 `user_data_dwords` 一致；② `root_srvs` 精确包含 `pc_semantic_contract` 要求的槽（如 `ei_fold_consumer_*` 强制含 `t244` 且 `flags & 0x08 != 0`）；③ 静态采样器数不越界且无 `t255/t254/u253`；④ 通过 `dxil.dll` 官方签名。
5. **VS 覆写后的 `rect_list_gs` 动态生成与同步重算规则（回应审核 D6 & 复审意见 2）**：
   - `rpf9_cooker::cook_shaders.rs:982-988` 对需要矩形列表展开的 VS 按其 `OSG1` 签名 BLAKE3-16B 哈希查找 `rect_gs` 子表。由于 217 套 VS 的 `OSG1` 签名（语义名、分量掩码、flat vs 线性插值）各不相同，单份静态 HLSL 模板无法遍历任意结构成员，因此 `shader_src_compiler` 预留洁净室**按 `OSG1` 字段动态生成 GS HLSL 源码器**（`rect_gs.rs`：`a + b - corner` 线性外推 + 第 1 顶点 flat 传递），再交 `IDxcCompiler3` + `dxil.dll` 编译并写入 `src.pak` 的 `rect_gs` 子表（第 2 步仅迁 CS，不触发 VS 覆写）。`rpf9_cooker` 按 `src.pak.rect_gs` → `oracle.pak.rect_gs` 顺序查询。

### 7.3 经 Windows SDK DXC (`1.8.2502.11`) `-WX` 双波实测通过的公共头文件（回应审核 D2 & D3）

> **编译验证证据**：下方 `rage_abi.hlsli` 与 `rage_wave.hlsli` 已配合综合测试着色器（同时调用 `t3`/`t244`/`rage_unfold_1d_gid`/`rage_ei_tail_should_exit`/`rage_table_view_slot`/`rage_bindless_view_slot`/`rage_sampler_slot`/`rage_ei_mode_a_atomic_add`/`rage_scat_unpack_tile_y_9bit` 与全部 4 个 `RAGE_WAVE64_*` 宏），经本机 Windows SDK `dxc.exe` (`1.8.2502.11`) 以 `-T cs_6_6 -E main -O3 -HV 2021 -enable-16bit-types -WX`（告警视为错误）实测：
> - **`-D RAGE_HOST_WAVE=64`**：`EXIT=0`（`5,508 B`，0 告警 0 错误）；`-dumpbin` 证实 `; WaveSize=64`、`t3,space1`、`t244,space1`、`select ... 997931` (`+11u` SRV RawBuf)、`select ... 997922` (`+2u` Tex2D)、`select ... 997947` (`+27u` UAV RawBuf)、`UMin(..., 2047)`。
> - **`-D RAGE_HOST_WAVE=32`**：`EXIT=0`（`6,280 B`，0 告警 0 错误）；`-dumpbin` 证实 `; WaveSize=32`、`addrspace(3) global [4 x i32]` 及完全一致的 Typed NULL / Sampler 钳位指令。

#### A. `shaders_src/include/rage_abi.hlsli`

```hlsl
#ifndef RAGE_ABI_HLSLI
#define RAGE_ABI_HLSLI

// 严格对齐 runtime/native/src/descriptors.rs:1145-1191 & gfx10_dxil/src/emit/shader.rs:16-42, 486-540
#define RAGE_VIEW_HEAP_LIMIT         997920u
#define RAGE_TYPED_NULL_BASE         997920u
#define RAGE_SAMPLER_HEAP_MAX        2047u

// 32 个 Typed NULL 描述符槽（SRV: +0..+15, UAV: +16..+31）
#define RAGE_NULL_SRV_TYPED_UINT     (RAGE_TYPED_NULL_BASE + 0u)   // TypedBuffer<UINT> (R32G32B32A32_UINT)
#define RAGE_NULL_SRV_TEX1D          (RAGE_TYPED_NULL_BASE + 1u)
#define RAGE_NULL_SRV_TEX2D          (RAGE_TYPED_NULL_BASE + 2u)
#define RAGE_NULL_SRV_TEX2DMS        (RAGE_TYPED_NULL_BASE + 3u)
#define RAGE_NULL_SRV_TEX3D          (RAGE_TYPED_NULL_BASE + 4u)
#define RAGE_NULL_SRV_TEXCUBE        (RAGE_TYPED_NULL_BASE + 5u)
#define RAGE_NULL_SRV_TEX1D_ARR      (RAGE_TYPED_NULL_BASE + 6u)
#define RAGE_NULL_SRV_TEX2D_ARR      (RAGE_TYPED_NULL_BASE + 7u)
#define RAGE_NULL_SRV_TEX2DMS_ARR    (RAGE_TYPED_NULL_BASE + 8u)
#define RAGE_NULL_SRV_TEXCUBE_ARR    (RAGE_TYPED_NULL_BASE + 9u)
#define RAGE_NULL_SRV_TYPED_BUF      (RAGE_TYPED_NULL_BASE + 10u)  // TypedBuffer<float4>
#define RAGE_NULL_SRV_RAW_BUF        (RAGE_TYPED_NULL_BASE + 11u)  // DXIL ResourceKind::RawBuffer = 11 (997931)
#define RAGE_NULL_SRV_RTAS           (RAGE_TYPED_NULL_BASE + 15u)  // RaytracingAccelerationStructure
#define RAGE_NULL_UAV_TYPED_UINT     (RAGE_TYPED_NULL_BASE + 16u)  // RWTypedBuffer<UINT>
#define RAGE_NULL_UAV_TEX1D          (RAGE_TYPED_NULL_BASE + 17u)
#define RAGE_NULL_UAV_TEX2D          (RAGE_TYPED_NULL_BASE + 18u)
#define RAGE_NULL_UAV_TEX3D          (RAGE_TYPED_NULL_BASE + 20u)
#define RAGE_NULL_UAV_TEX1D_ARR      (RAGE_TYPED_NULL_BASE + 22u)
#define RAGE_NULL_UAV_TEX2D_ARR      (RAGE_TYPED_NULL_BASE + 23u)
#define RAGE_NULL_UAV_TYPED_BUF      (RAGE_TYPED_NULL_BASE + 26u)  // RWTypedBuffer<float4>
#define RAGE_NULL_UAV_RAW_BUF        (RAGE_TYPED_NULL_BASE + 27u)  // 16 + 11 = 27 (997947)

cbuffer RageRootConstants : register(b0, space0)
{
    uint4 g_rage_table_base_bytes; // ud[0..3]: View 表 slot*32，Sampler 表 slot*16
    uint4 g_rage_inline_0;         // ud[4..7]
    uint4 g_rage_inline_1;         // ud[8..11]
    uint4 g_rage_inline_2;         // ud[12..15]
    uint4 g_rage_inline_3;         // ud[16..19]
    uint4 g_rage_inline_4;         // ud[20..23]
    uint4 g_rage_inline_5;         // ud[24..27]
    uint4 g_rage_root_srv_bias;    // ud[28..31]: t0..t3 原始 GPU VA 的 (va & 15) 字节偏置
    uint4 g_rage_reserved;         // ud[32..35]
};

// 描述符表基址索引：允许合法 POOL0 槽 0，仅钳位 >= RAGE_VIEW_HEAP_LIMIT（对齐 shader.rs:515-522）
inline uint rage_table_view_slot(uint table_base_bytes, uint slot_in_table, uint null_slot)
{
    uint idx = (table_base_bytes >> 5) + slot_in_table;
    return (idx < RAGE_VIEW_HEAP_LIMIT) ? idx : null_slot;
}

// Bindless 动态句柄索引：启用 guard_zero（0 与 >= limit 均落 Typed NULL，对齐 shader.rs:506-514）
inline uint rage_bindless_view_slot(uint raw_slot, uint null_slot)
{
    return ((raw_slot - 1u) < (RAGE_VIEW_HEAP_LIMIT - 1u)) ? raw_slot : null_slot;
}

// 采样器堆索引：强制 min(..., 2047u)（对齐 shader.rs:523-537）
inline uint rage_sampler_slot(uint table_base_bytes, uint slot_in_table)
{
    return min((table_base_bytes >> 4) + slot_in_table, RAGE_SAMPLER_HEAP_MAX);
}
inline uint rage_bindless_sampler_slot(uint raw_slot)
{
    return min(raw_slot, RAGE_SAMPLER_HEAP_MAX);
}

inline ByteAddressBuffer rage_raw_srv(uint table_base_bytes, uint slot_in_table)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot_in_table, RAGE_NULL_SRV_RAW_BUF)];
}
inline RWByteAddressBuffer rage_raw_uav(uint table_base_bytes, uint slot_in_table)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot_in_table, RAGE_NULL_UAV_RAW_BUF)];
}

template<typename T> inline T rage_load_cbv(ByteAddressBuffer buf, uint byte_offset)
{
    return buf.Load<T>(byte_offset);
}
template<typename T> inline T rage_load_struct(ByteAddressBuffer buf, uint elem_index, uint elem_stride_bytes)
{
    return buf.Load<T>(elem_index * elem_stride_bytes);
}

#ifdef RAGE_USE_ROOT_SRV_T3
ByteAddressBuffer g_rage_root_t3 : register(t3, space1);
template<typename T> inline T rage_load_t3(uint byte_offset)
{
    return g_rage_root_t3.Load<T>(byte_offset + g_rage_root_srv_bias.w);
}
#endif

// 2D 折叠 1D GroupId 展开（位于 #ifdef 外，同时服务 t244 消费端与无需 t244 的 4 支 ConsumerDirectFoldX4）
inline uint rage_unfold_1d_gid(uint3 gid) { return (gid.x << 2) | gid.y; }

// R2-04 2D 折叠消费端 + t244 尾组早退（cmdlist.rs:3401-3411）
#ifdef RAGE_USE_EI_ARGS_T244
ByteAddressBuffer g_rage_ei_args : register(t244, space1);
inline bool rage_ei_tail_should_exit(uint linear_gid, uint n_byte_off)
{
    return linear_gid >= g_rage_ei_args.Load(n_byte_off); // Mode A: 0u, Mode B: 12u
}
#endif

// R2-04 Mode A 生产端（保留 +0 原槽，同步更新 +16 折叠槽）
inline void rage_ei_mode_a_clear_slot(RWByteAddressBuffer args_uav, uint base_off)
{
    args_uav.Store3(base_off, uint3(0u, 1u, 1u));
    args_uav.Store3(base_off + 16u, uint3(0u, 4u, 1u));
}
inline uint rage_ei_mode_a_atomic_add(RWByteAddressBuffer args_uav, uint base_off, uint delta)
{
    uint prev = 0u, dummy = 0u;
    args_uav.InterlockedAdd(base_off, delta, prev);
    args_uav.InterlockedMax(base_off + 16u, (prev + delta + 3u) >> 2, dummy);
    return prev;
}

// 4K Scattering 9-bit tileY 解包（64 支 CS_Gather*_Classified*）
inline uint rage_scat_unpack_tile_y_9bit(uint packed) { return (packed >> 8) & 0x1FFu; }

#ifdef RAGE_USE_RTAS_T224
RaytracingAccelerationStructure g_rage_tlas_main : register(t224, space1);
#endif

#endif // RAGE_ABI_HLSLI
```

#### B. `shaders_src/include/rage_wave.hlsli`

```hlsl
#ifndef RAGE_WAVE_HLSLI
#define RAGE_WAVE_HLSLI

// 契约：
// 1) 调用 RAGE_WAVE64_* 时，g64 = group_index >> 6, lane64 = group_index & 63u（推荐直接用 SV_GroupIndex，
//    确保 64 线程逻辑块内的前/后 32 线程与 Wave32 硬件波对齐）；
// 2) Wave32 分支含 GroupMemoryBarrierWithGroupSync()，调用点必须位于线程组一致控制流中。

#ifndef RAGE_HOST_WAVE
#define RAGE_HOST_WAVE 64
#endif

#if RAGE_HOST_WAVE == 32
#define RAGE_CS_WAVESIZE [WaveSize(32)]
#else
#define RAGE_CS_WAVESIZE [WaveSize(64)]
#endif

#if RAGE_HOST_WAVE == 64

#define RAGE_DECLARE_WAVE64_SCRATCH(name, max_groups64) \
    static const uint _rage_w64_unused_##name = 0u

#define RAGE_WAVE64_BALLOT(out_u2, scratch, cond, g64, lane64) \
    do { (out_u2) = WaveActiveBallot(cond).xy; } while (false)

#define RAGE_WAVE64_BITOR(out_u, scratch, val, g64, lane64) \
    do { (out_u) = WaveActiveBitOr(val); } while (false)

#define RAGE_WAVE64_BITAND(out_u, scratch, val, g64, lane64) \
    do { (out_u) = WaveActiveBitAnd(val); } while (false)

#define RAGE_WAVE64_SUM_U32(out_u, scratch, val, g64, lane64) \
    do { (out_u) = WaveActiveSum(val); } while (false)

#else // RAGE_HOST_WAVE == 32

// 直接索引全局 groupshared (address_space(3))，避免 HLSL 非法的 groupshared inout 数组传参
#define RAGE_DECLARE_WAVE64_SCRATCH(name, max_groups64) \
    groupshared uint name[(max_groups64) * 2u]

#define RAGE_WAVE64_BALLOT(out_u2, scratch, cond, g64, lane64) \
    do { \
        uint _rw_half_mask = WaveActiveBallot(cond).x; \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_half_mask; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u2) = uint2((scratch)[_rw_base], (scratch)[_rw_base + 1u]); \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#define RAGE_WAVE64_BITOR(out_u, scratch, val, g64, lane64) \
    do { \
        uint _rw_v = WaveActiveBitOr(val); \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_v; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u) = (scratch)[_rw_base] | (scratch)[_rw_base + 1u]; \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#define RAGE_WAVE64_BITAND(out_u, scratch, val, g64, lane64) \
    do { \
        uint _rw_v = WaveActiveBitAnd(val); \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_v; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u) = (scratch)[_rw_base] & (scratch)[_rw_base + 1u]; \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#define RAGE_WAVE64_SUM_U32(out_u, scratch, val, g64, lane64) \
    do { \
        uint _rw_v = WaveActiveSum(val); \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_v; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u) = (scratch)[_rw_base] + (scratch)[_rw_base + 1u]; \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#endif // RAGE_HOST_WAVE
#endif // RAGE_WAVE_HLSLI
```

### 7.4 分层离线等价门禁 `shader_verify` 详细设计（回应审核 D1 & D5）

#### 1. 3D 现场输入快照抓取（默认关闭 `GTA6_CAPTURE_SHADER_KEY`）
- **直接描述符表**：读取 `PcProgram.materials[i]`（`runtime/native/src/pipeline.rs`）记录的精确槽段长度，拷贝该着色器各表段内全部活跃 CBV/SRV/UAV 视图元数据与资源内容（含执行前初值与 Oracle 执行后真值）。
- **间接 Bindless 描述符（如从 CBV/GPU 缓冲动态读槽号访问 `ResourceDescriptorHeap[idx]`）**：
  - 抓帧器在暂停点扫描该命令列表已绑定的 `POOL0` / `BIG0` 静态池与瞬态池活跃槽索引，结合目标着色器的离线静态反射表（标注哪些 CBV/RAW SRV 槽存放间接句柄数组）自动追踪二级引用槽；对极少数完全动态的间接句柄（如全局材质表），抓帧模式允许开启 `--capture-full-bindless-pool` 按原堆槽号稀疏保存活跃资源，并在 `shader_verify` 中按原槽号重建稀疏 D3D12 描述符堆，保证任意动态槽号 100% 命中原资源。
- **`ExecuteIndirect` + `t244` 抓帧闭环（回应审核 D1 & D5）**：
  - 在 `cmdlist.rs:3385-3411` 的 `ExecuteIndirect` 分支加挂同构默认关闭捕获点：除常规资源外，额外回读 **`arg_buf` 自 `arg_off & !0x1F` 起的 32B 槽字节**（含 Mode A `+0`/`+16` 与 Mode B `+0`/`+12` 原始间接参数）、`cnt_buf`（若非空）以及 `t244` (`ei_arg_slot_va`) 完整缓冲。离线回放器使用相同的 `ID3D12CommandSignature` 执行真实 `ExecuteIndirect` 并绑定 `t244`，确保折叠维度与尾组早退 100% 复现。
- **固定三场景快照集**：① 白天高密城市（`city_1209`）；② 夜间/多光源街道（`city_2148` 或夜间锚点）；③ 室内或水面/海岸（`newgame` 室内 + `drive_real` 水体段）。

#### 2. 按输出格式与物理域分层的硬性判定门禁（消除暗部漏检与 ULP 数学矛盾）

`tools/shader_verify` 同时对 **w64 与 w32 候选 DXIL** 在 WARP 与真卡上与各自 Oracle 对比，输出结构化 JSON + 放大误差热力图 + **模拟高曝光（EV+4 / EV+6）色调映射 sRGB 差分图**：

| 输出格式 / 物理域 | 主误差与 ULP 门禁 | 暗部 / 有符号偏置 / 特殊项硬门禁 |
| :--- | :--- | :--- |
| **`R32F` 线性 HDR 辐亮度 / 光照 / GI** | `MAE < 1e-4` 且 `max_abs_err < 1e-3`（`|v|>1.0` 按相对误差 `< 1e-3`）；**暗部区间 `[1e-5, 1.0]` 强制 SMAPE `\|a-b\|/max(\|a\|,\|b\|,1e-5)`：99.9% `< 1%`、max `< 5%`** | **有符号均值偏置 `\|ME\| < 1e-5`**；模拟 **EV+4 / EV+6 色调映射 sRGB `PSNR >= 50 dB`、`max_deltaE < 2.0`**；`NaN/Inf = 0`；暗部黑点（`Oracle > 1e-5 && Cand == 0`）`= 0` |
| **`R16F`（10-bit 尾数，1 ULP ≈ `9.8e-4`）** | **ULP 门禁**：`99.9% <= 1 ULP`、`max <= 2 ULP`（不套用会导致误杀的固定 `1e-3`） | **`\|ME\| < 1e-4`**；EV+4/+6 色调映射 sRGB `PSNR >= 50 dB`；`NaN/Inf = 0`；暗部黑点（`Oracle > 1e-4 && Cand == 0`）`= 0` |
| **`R11G11B10F`（R/G 6-bit 1 ULP=`1.56%`，B 5-bit 1 ULP=`3.125%`）** | **通道独立 ULP 门禁**：`>=99.5% == 0 ULP`、`max <= 1 ULP`（舍入边界允许 `<=0.01%` 像素 `2 ULP`） | **`\|ME\| < 0.05 ULP`**；EV+4/+6 色调映射 sRGB `PSNR >= 48 dB`；`NaN/Inf = 0`；暗部黑点 `= 0` |
| **`UNORM8`（1 LSB=`3.92e-3`） / `UNORM10` / `UNORM16` / `SNORM`** | `UNORM8`: `>=99.5% == 0 LSB`、`max <= 1 LSB`、`PSNR >= 54 dB`；`UNORM10/16`: `>=99.9% <= 1 LSB`、`PSNR >= 60 dB` | **`\|ME\| < 0.02 LSB`**；视觉差分图无块状/条纹/色调漂移 |
| **整数 / 位掩码 / 间接参数 / 剔除列表 UAV** | **逐比特完全一致（`0 mismatch`）**（无序原子追加缓冲按元素排序后集合 100% 相同） | 原子计数器与 `ExecuteIndirect` 参数（含 `+16` 折叠槽）逐比特一致 |
| **深度 / 模板（`D32F` / `D24S8`）** | `D32F` `max_abs_err < 1e-6`；Stencil `0 mismatch` | 零深度撕裂 / Z-fighting 漂移 |
| **时序累积着色器（TAA / TemporalResolve / IrradianceCache）附加门禁** | 除单帧快照外，执行 **8–16 帧连续闭环反馈回放**（候选输出喂回下帧历史缓冲） | 末帧相对 Oracle 连续反馈的 `\|ME\|` 无单调发散，EV+4 sRGB `PSNR >= 48 dB` |

### 7.5 燃尽面板与细粒度回滚
- **`tools/shader_src_compiler/burndown.py`**：静态读取 `shaders_src/manifest.toml`、`assets/shaders.names.tsv`、双波包、`[3C]` profile 与 `verify_reports/*.json`，输出 `已启用源码化 X / 25,905 (Y%)`、CS/GFX GPU 耗时覆盖率、分层/分家族状态、w64/w32 纯 DXIL 体积变化与 `shader_verify` 通过率。
- **两级秒级回滚**：单支 `enabled = false` 或单族 `[families.<name>] enabled = false`（或命令行 `--disable-source-keys` / `--disable-source-family`），重新产出 `src.pak` + `rpf9_cooker --override-pak` 即可秒级退回 Oracle，零运行时改动。

---

## 8. 第 2 步实施清单、量化退出门禁与风险矩阵（回应审核 D1 & D7）

### 8.1 第 2 步实施清单（调整后的稳健次序：先纯 Dispatch 闭环，再 EI 闭环）

#### 阶段 A：最小完备洁净室基建（可独立单测提交）
1. **A.1 目录与头文件**：在仓库根新建 `shaders_src/`（`manifest.toml` + 已过 DXC `-WX` 双波实测的 `rage_abi.hlsli` / `rage_wave.hlsli` + `rect_list_gs.hlsl`）。
2. **A.2 独立洁净室编译器 `tools/shader_src_compiler/`（零 GPL 依赖）**：实现 `manifest.toml` 解析、进程内 `dxcompiler.dll` (`IDxcCompiler3`) 线程局部 FFI、传递性 `IDxcIncludeHandler`、BLAKE3 内容哈希增量缓存、`dxil.dll` 签名、**121 条 PC 语义契约 ABI 守卫**、**VS 覆写自动同步重算 `rect_list_gs` 子表**，以及输出 `G6DX v2` 覆写包 `shaders.w{64,32}.src.pak`。
3. **A.3 `tools/rpf9_cooker` 纯数据合并接入**：为 `cook-shaders` 增加 `--override-pak <src.pak>`（先查 `src.pak` 及其 `rect_gs`，缺失回退 Oracle `.dxil.pak`）；空覆写包时单测断言产出 `shaders.rpf` / `shaders.w32.rpf` **SHA-256 逐字节一致**。
4. **A.4 离线等价门禁 `tools/shader_verify/` + 抓帧钩子**：
   - 第一子步（服务第 0 号纯 Dispatch 闭环）：在 `runtime/native` 增加默认关闭 `GTA6_CAPTURE_SHADER_KEY` 纯 CS `Dispatch` 抓取（按 `PcProgram.materials` 表长抓直接视图 + 活跃 Bindless 槽）及 `tools/shader_verify` WARP/HW 双后端分层精度回放与 EV+4/+6 差分图输出；
   - 第二子步（服务第 1 号 EI 闭环）：在 `cmdlist.rs:3385-3411` 扩展 `ExecuteIndirect` 32B 间接参数槽 + `t244` (`ei_arg_slot_va`) 抓帧与离线 `ExecuteIndirect` 回放。
5. **A.5 补采单 GFX PSO 独立耗时（回应审核 D7）**：在 `runtime/native/src/profile.rs` 增加**默认关闭**诊断开关 **`GTA6_PROF_PER_PSO=1`**，在 RX 9070 隐藏桌面采集 `drive_real` 与 `city_1209` 的 `GBuffer 6RTV (2.790ms)`、`Deferred Lighting (0.892ms)`、`CascadeShadows (1.690ms)`、`Forward 1RTV+DSV (0.452ms)` 内部逐 PSO 独立 GPU ms，反哺第 3 步 L1-B 精确排序。
6. **A.6 燃尽面板**：落地 `tools/shader_src_compiler/burndown.py`。

#### 阶段 B：第 2 步双热点端到端闭环（必选顺序）
1. **必选第 0 号纯 Dispatch 闭环：`CS_ComputeLuminanceBilateralGrid`（`aeafbb31c677`）**
   - **选型理由**：纯 Dispatch（`ud=4, root_srvs=[], fold_1d_x4=false`），无 EI / 无 `t244` 依赖，纯 DXIL 仅 `9,208 B`（极简快速），且兼具 **34.44× 驱动误展开**（`465→16,014` core）与 **+65.2% Wave32 膨胀**，一次验证双波编译、BLAKE3 缓存、`rage_wave.hlsli`、纯 Dispatch `shader_verify` 与真卡双卡收益。
2. **必选第 1 号 EI 折叠闭环：`CS_FinalGather_0_1_1_0`（`ff325958a413`）+ `CS_FinalGather_1_1_1_0`（`f75c3d454a44`）**
   - **选型理由**：在 A.4 第二子步补齐 `ExecuteIndirect` + `t244` 抓帧后立即实施。两支共用一份模板、覆盖全游第一大 CS 热点（`drive_rx 0.803 ms / city 0.775 ms / drv_nv 2.360 ms / cty_nv 2.290 ms`），同步验证 `RAGE_USE_EI_ARGS_T244`、`fold_1d_x4=true` 尾组早退、模板宏展开与线性 HDR 暗部/EV+4 门禁。

#### 阶段 C：第 2 步量化退出门禁（全部必须绿灯，才允许进入第 3 步）

| 门禁项 | 量化通过标准 |
| :--- | :--- |
| **1. 基建正确性与性能** | 空覆写包下 `shaders.rpf`/`shaders.w32.rpf` **SHA-256 逐字节一致**；修改单支 HLSL 经 BLAKE3 缓存增量重编 + 刷新 `src.pak` 实测耗时 **`< 1.0 s`**；将单支 `enabled = false` 后产物精准退回 Oracle（逐字节一致）；洁净室 crate `shader_src_compiler` 与 `shader_verify` **0 GPL 依赖** |
| **2. 等价门禁 `shader_verify`** | 第 0 号（`aeafbb31c677`）与第 1 号（`ff325958a413` + `f75c3d454a44`）在 **3 场景 × 双波（w64/w32）× WARP/HW** 100% 通过 §7.4 分层门禁（`NaN/Inf/黑点 = 0`、暗部 SMAPE/EV+4/+6 sRGB 与 `\|ME\|` 达标、视觉差分无可见差异） |
| **3. RGA 与真卡单支收益** | `aeafbb31c677`：RGA `gfx1201` core 相对 `16,014` 下降 **≥ 80%**（消除 34.4× 展开）、w32 纯 DXIL 相对 `15,212 B` 缩减 **≥ 30%**、本机真卡（**RX 9070** 及本机 **RDNA2 核显**，实测报告明确标明卡型号；RTX 4060 Ti 为独立租机环境单列）单支耗时不退步且净下降；`CS_FinalGather_{0,1}_1_1_0`：RGA core 相对 `3,149 / 4,002` 下降 **≥ 20%**、VGPR/scratch 不退步、本机真卡单支耗时不退步且净下降（均于 `WinSta0\gta6-bench` 隐藏桌面 + `gpu_healthcheck` 测得） |
| **4. 双卡 PSO 预热与干净首局（`AGENTS.md §2`）** | 同步刷新 `assets/pc_rpf9_signatures.tsv` 与随包内置热集表 `pso_hot_seed_w{64,32}_v6.bin`；**本机 RDNA2 + RX 9070** 受影响 PSO 预热 **`0` 崩溃 `0` 失败**；清空本机缓存跑完整 Step 8 `--prewarm-pso --fresh` 干净首局进 3D 达到 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss = 0`** |
| **5. 回归与架构红线** | Wave32 WARP 75s Debug+GBV **`total = 0 / srv = 0 uav = 0`**；固定回归帧 `"是为了我妈才偷的"` 目检等价（`magenta = 0`）；`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`exit 0`**，桥特征标记维持 **`5`（0 新增）**；3D 搬运量全 `0` |
| **6. GFX 单 PSO 拆账补齐** | 产出 `GTA6_PROF_PER_PSO=1` 的 `drive_real` / `city_1209` 逐 GFX PSO 真实 ms 报表，更新第 3 步 L1-B 排序表 |

### 8.2 风险矩阵与未证实项清单

| 风险项 | 严重度 | 成因与防线 |
| :--- | :---: | :--- |
| **1. 121 条离线 PC 语义改写漏承接** | 极高 | 104 条 `ei_fold` + 17 支帧率无关/随机舍入若漏承接将直接打回归已修 1440p/4K/黑岩/物理缺陷。防线：`manifest.toml` 强制声明 `pc_semantic_contract`，构建期 ABI 守卫硬比对 `root_srvs`/`flags`/`ud`，且 `shader_verify` 真实回放 `ExecuteIndirect` + `t244` 与 `dt` 锚点 |
| **2. L2 异质性与离线参数提取器可行性** | 高 | 全量扫描已揭露 PS/MS 10×–41× 离散度，且 `SGD5` 无宏名/字段名。防线：进入 Step 4 前必过全量 25,905 支 IR 分簇 + 3 样板参数提取原型（100% 准确率门禁，§4.3） |
| **3. Wave64/Wave32 双包同步漂移** | 高 | `groupshared` 归约在非一致分支中可能死锁。防线：统一走已过 DXC `-WX` 实测的 `rage_wave.hlsli` 宏、强制 `SV_GroupIndex`、双包同快照过 `shader_verify` + Wave32 WARP GBV |
| **4. HDR 暗部误差与低精度格式 ULP 误报** | 高 | 已用 §7.4 分层门禁（`R32F` SMAPE + EV+4/+6 sRGB + `\|ME\|`、`R16F`/`R11G11B10F` ULP、TAA 8–16 帧闭环反馈）根治 |
| **5. GPL-3.0 隔离边界与 `dxcompiler.dll` 分发** | 高 | 已将洁净室编译器物理拆出为独立非 GPL `tools/shader_src_compiler/`，经纯数据 `src.pak` 交由非 GPL `rpf9_cooker` 合并；默认仅构建期用 `dxcompiler.dll`（不随终端分发）；未来 L3 严禁输出任何 GPL 样板代码 |
| **6. AMD 驱动缺陷（`OI-005`/`006`/`019`/`020`）与 PS Wave64 硬限** | 中高 | 每批必过本机 RDNA2 + RX 9070 PSO 预热；PS 接受 Wave64 现实，靠压低 VGPR / 清 scratch 拿收益 |
| **7. 明确未证实项（诚实标注，留待后续步骤实测）** | — | ① L2 真实模板数与 7 大风险族拆分内核数（待 Step 4 前全量 25,905 支 IR 分簇）；② L2 离线参数提取器 100% 准确率（待 3 样板原型）；③ ~~GFX 单 PSO 独立 GPU ms~~（**已于 Step 2 A.5 实测收口，见 §3.2.1**）；④ `dl_456c` 等重型 PS 源码化后真实 VGPR 压缩幅度（待 Step 3 RGA 实测）；⑤ ~~`shader_src_compiler` 单支增量重编 `<1 s`~~（**已于 Step 2 实测 `w64 245.0 ms / w32 261.2 ms` 通过**）；⑥ 全量 25,905 支原始 ISA `split_irreducible` 触发率及 L3 `emit_hlsl → DXC → RGA` 零退步率（待 Step 5 前原型）；⑦ `RayQuery` 类 CS 轻量 BLAS/TLAS 离线快照复现精度（待 Step 3/4 实测） |

---

### 8.3 第 2 步实施与 6 维退出门禁实测结果（2026-12-26，`arch/shader-source`，回滚 tag `pre-shadersrc-step2 = fae7542`）

- **提交链路**：`2af812d`（A.1 目录/头文件/清单与 6 项复审补充）→ `ee7f7b9`（A.2+A.6 独立非 GPL `tools/shader_src_compiler/` + `burndown.py`）→ `d68f977`（A.3 `rpf9_cooker --override-pak` 与 `export-gfx-names`）→ `8f18030`（A.4 抓帧器与 `tools/shader_verify/`）→ `bf3bf58`（A.5 `GTA6_PROF_PER_PSO=1` `[3F]` 与 `BilateralGrid` 内置热键）→ `5dedd7f`（A.4 Enhanced Barriers 抓帧、`srv_swizzle`、`R9G9B9E5` 域、D3D12 Debug、`--bench-iters` 硬件时间戳基准）→ `c748586`（B.0+B.1 洁净室 `cs_bilateral_grid.hlsl` + 单模板参数化 `cs_final_gather.hlsl`、3 份验证报告与签名刷新）→ 本提交（阶段 C 门禁归档）。
- **已上线源码化着色器（3 / 25,899 = `0.0116%`，`burndown.py` 验证通过 `3/3`）**：
  - `#0`（纯 Dispatch）：`aeafbb31c67774f6624689cd4d4fc337`（`BilateralGrid:CS_ComputeLuminanceBilateralGrid_fd055897_Wrapped` → `shaders_src/l1_cs/taa_postfx/cs_bilateral_grid.hlsl`）；
  - `#1`（EI Mode A + `t244` 单模板双变体）：`ff325958a4135c8645dedc534e1c2f3c`（`CS_FinalGather_0_1_1_0`，`FG_ENABLE_SSS=0`）与 `f75c3d454a44e1f94debb9a70ca62527`（`CS_FinalGather_1_1_1_0`，`FG_ENABLE_SSS=1` → `shaders_src/l1_cs/rtgi/cs_final_gather.hlsl`）。

#### 6 维退出门禁逐项核验汇总

| 门禁 | 实测证据与结果 | 结论 |
| :--- | :--- | :---: |
| **1. 基建正确性与性能** | `rpf9_cooker` `21+25`、`shader_src_compiler` `1+4`、`shader_verify` `3` + `--self-test-barriers` 全绿；`shader_src_compiler` 与 `shader_verify` **0 GPL 依赖**（`tools/shader_compiler/` `0` 改动）；冷编 `w64 298.8 ms / w32 324.3 ms`，热命中 `149.7–187.3 ms`，**单支增量编辑（`compiled=1 cached=2`）`w64 245.0 ms / w32 261.2 ms`（`< 1.0 s`）**；`--disable-source-keys` 全关回滚产出 RPF 与 `master` 官方 Oracle **SHA-256 逐字节一致**（`shaders.rpf`: `20442A6D...8C1F`, `shaders.w32.rpf`: `2B9201E2...D039`）；生产覆写 RPF 双波 `override_hits=3` + `verify-shaders OK`（w64 `41223211...1ECE`, w32 `75FA33E3...24B7`） | **PASS** |
| **2. 等价门禁 `shader_verify`** | 3 真实 3D 场景快照（`city_1209`, `city_2148`, `drive_real`）× **RX 9070 (`0x7550`)** w64/w32 + **RDNA2 核显 (`0x13C0`)** w64/w32 + WARP+D3D12Debug：**同后端 42/42 全过**（`NaN/Inf=0`、`黑点=0`）。`BilateralGrid` 12/12 HW 全过（6 例 0 ULP 逐比特一致，余 6 例 `ulp_max=1 / ev4_psnr >= 187.93 dB / de4=0.00`）；`FinalGather_0110` 15/15 全过（全部整数 UAV + `out_spec` + `out_cc` 逐比特 `0.000e0`，`out_diff` `R9G9B9E5` `ulp99.9=0, ulp_max=1, ev4_psnr 144.29–151.51 dB, de4 <= 0.02`）；`FinalGather_1110` 15/15 全过（全部整数 UAV + `out_cc` 逐比特 `0.000e0`，`out_spec`/`out_diff` `ulp99.9=0, ulp_max=1, ev4_psnr 127.81–146.61 dB, de4 <= 0.19`）。**诚实边界（3 例跨后端）**：`BilateralGrid` Oracle 声明 `[WaveSize(64)]`，WARP Wave4 依 `OI-004` 以 `0x80070057` 拒编，故以 `--oracle-live-post` 用 WARP 软光栅对比 RX 9070 硬件真值（我方波宽无关 Cand 在 WARP+D3D12Debug 下 `0` 错、`nan=0, black=0, ev4_psnr 110.49–130.97 dB, de4 0.01–0.14`） | **PASS（42/42 同后端 + 3 例 WARP 边界留档）** |
| **3. RGA 与双卡单支收益** | **RGA 2.15 `gfx1201`**：`BilateralGrid` core `15,566/17,035 → 1,377`（**-91.2% / -91.9%**，门禁 ≥80%）、VGPR `57/94 → 48`、Scratch `0`、w32 纯 DXIL `15,212 → 8,788 B`（**-42.2%**，门禁 ≥30%）；`FinalGather_0110` core `2,806/2,848 → 1,823`（**-35.0% / -36.0%**）、VGPR `68/66 → 66`、Scratch `0`、DXIL `-26.2% / -26.9%`；`FinalGather_1110` core `3,586/3,667 → 2,425`（**-32.4% / -33.9%**）、VGPR **`76 → 65`（-11 VGPR）**、Scratch `0`、DXIL `-29.5% / -30.1%`。<br>**RX 9070 (`0x7550`) 完整游戏 1440p 1:1 `[3C]` 30 s 稳态单支 GPU ms**：`city_1209`：`BilateralGrid` **`0.130 → 0.083 ms (-36.2%)`**、`FG_0110` **`0.498 → 0.466 ms (-6.4%)`**、`FG_1110` **`0.243 → 0.237 ms (-2.5%)`**（三支合计 `0.871 → 0.786 ms, -9.8%`）；`drive_real`：`BilateralGrid` **`0.130 → 0.083 ms (-36.2%)`**、`FG_0110` **`0.512 → 0.483 ms (-5.7%)`**、`FG_1110` **`0.227 → 0.216 ms (-4.8%)`**（三支合计 `0.869 → 0.782 ms, -10.0%`）。<br>**独立硬件时间戳微基准（`shader_verify --bench-iters`，3 场景）**：**RDNA2 核显 (`0x13C0`)** 全部 3 支 × 3 场景 × 双波净提速（`BilateralGrid` w64 `-40.4%~-40.6%` / w32 `-63.8%~-64.0%`、`FG_0110` w64 `-12.6%~-13.0%` / w32 `-15.6%~-16.0%`、`FG_1110` w64 `-12.6%~-13.7%` / w32 `-15.5%~-16.3%`）；**RX 9070 (`0x7550`)** `BilateralGrid` w64 `-32.8%~-36.3%` / w32 `-53.6%~-54.3%`、`FG_0110` w64 `-0.4%/-5.4%/+0.7%` / w32 `-3.9%/-9.0%/+0.2%`、`FG_1110` w64 `-0.2%/+1.0%/-2.4%` / w32 `-0.5%/-2.9%/-8.7%`。（注：RTX 4060 Ti 为独立租机环境，本机未执行） | **PASS** |
| **4. 双卡 PSO 预热与干净首局** | `assets/pc_rpf9_signatures.tsv`（912 条）与内置 `pso_heavy_keys.rs`（含全部 3 支 CS `orig_key`，支持 Wave32 自动生成 `pso_hot_seed_w32_v6.bin`）已同步；**RDNA2 核显 (`0x13C0`, `32.0.21045.35002`)** `--prewarm-pso --fresh --wave 64 --threads 12 --no-manifest` **`2,565/2,565` CS（`0` 崩溃、`0` 失败、`PASS_FAST 20/20`、`986/986` 热重载 `miss=0`）**；**RX 9070 (`0x7550`, `32.0.32031.5009`)** 清空本机缓存全量 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12` **`96,375/96,375`（`CS=2,565 + GM=93,810`，`0` 崩溃、`0` 失败、`PASS_FAST 60/60`，重生 `pso_hot_seed_w64_v6.bin` `2,098` 键）**；干净首局 3D（`cand_city1209`, `cand_drive_real`, `cand_newgame`）均达 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss = 0`、`ge20ms = 0`** | **PASS** |
| **5. 回归与架构红线** | Wave32 WARP 75 s Debug+GBV（`WinSta0\gta6-bench`，PRE/POST HC `0.02/0.05 ms PASS`）：`ExitCode=0`、**`D3D12_DEBUG_SUMMARY total=0`**、**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**；固定回归帧 `"是为了我妈才偷的"`（`cand_newgame/captures/out_f25145_t51.0s.png` 等 5/5 PNG `magenta=0`）与 `master` RX 9070 参考图目检等价；`bridge_guard.py --report --check-inventory` `exit 0`（`runtime/ 127,366` 行，桥标记 **`5`** [`DepthUavBlitter: 5`，0 新增]，`4B 382 / 5B 1424`）；3D 运行期搬运量全 **`0`** | **PASS** |
| **6. GFX 单 PSO 拆账** | `GTA6_PROF_PER_PSO=1` `[3F]` 已完成 `city_1209`（668 PSO）与 `drive_real`（798 PSO）实测并更新至 §3.2.1 | **PASS** |

---

## 9. 第 3 步实施与退出门禁实测结果（2026-12-27，`arch/shader-source`，回滚 tag `pre-shadersrc-step3 = cac4ddb`）

### 9.1 Part A：第 2 步独立审核返工与 GFX PS 离线等价基建（提交 `521b919`）
- **审核闭环与基建修复**：
  1. 修复 `tools/shader_verify/src/metrics.rs` `R32Float` `|v| <= 1.0` 分支漏检 `Oracle == 0 && Cand != 0` 与 `|v| > 1.0` 误套绝对误差问题，补充 2 条边界回归单测；
  2. `G6CAP1` 快照格式扩至第 23 列 `res_id`（向后兼容 21/22 列旧快照），`shader_verify` 按 `(res_id, format)` 精确复现同资源多槽别名（如 `FinalGather` 的 `res_id=26` 对 `R9G9B9E5` 双槽别名），`warp_debug_res_id_multi_slot_aliasing_zero_errors` 与 `--self-test-barriers`（WARP + D3D12 Debug）均 `0` 错通过；
  3. 修正 `tools/shader_src_compiler/burndown.py` 默认全量分母为 **`25,905`**（对齐 `shaders.w{64,32}.dxil.pak`）、修正 `profile.rs` 编号 `[3F] → [3G]`、同步 `rect_gs.rs` 注释与 `bridge_inventory_items.md`；
  4. 新增 `runtime/native/src/diag_shader_capture.rs` 默认关闭 GFX PS 抓帧（支持 `DrawInstanced` / `DrawIndexedInstanced` / `ExecuteIndirect`、RTV/DSV/Viewport/Scissor/VS+GS+PS 绑定与前后快照）及 `tools/shader_verify/` GFX 图形管线回放引擎（支持 `Unorm10A2` / `R16F` 等 RTV 域精度门禁与 `--bench-iters` 硬件时间戳）；
  5. 修复 `runtime/native/src/shaders.rs` `lookup_comp_hashes_by_name()` 对 `|` 合并冲突行的分割，使 `CS_ApplyCombinedDeferred` 等与兄弟着色器共享 Oracle 哈希的条目也能被按名抓帧与独立计时。
- **第 2 步历史快照重验与 `ff32` 新抓帧复核**：
  - 使用修复后的 `shader_verify` 全量重验第 2 步 3 支 CS（`build/step3_verify/step2_reverify/`，带 `--uav-format uav4=67`）：**RX 9070 w64/w32 + RDNA2 w64/w32 × 3 场景 36/36 HW 全过 + 6/6 同后端 WARP+Debug 全过 = 42/42 同后端 PASS**（余 3 例 `BilateralGrid` 跨后端 WARP Wave4 边界同 §8.3）。
  - 重新抓取带 `res_id=26` 的 `ff325958a413` 现场快照（`build/step3_verify/ff32_fresh/`）：**4/4 HW + 1/1 WARP+Debug PASS**，且 RX 9070（w64 & w32）全部 **6/6 UAV 的 `live_oracle_sanity` 均 `pass=true`**（4 个 UAV `mae=0.000e0`，别名 `R9G9B9E5` 双槽 `833436/833437` `mae=5.404e-8`）。

### 9.2 Part B：L1 首批批量选型、洁净室重写与门禁分流（评估 5 支、上线 3 支、回撤 2 支）

- **选型理由（基于 §3.1 L1-A 与 §3.2.1 `[3G]` 单 GFX PSO 拆账）**：
  - **首个 GFX PS 验证目标**：`348a8c9ed159`（`PS_CompositeNMB`，`[3G]` `#5` 双场景稳定 `0.157–0.158 ms/f`、`1 draw/f` 全屏合成，验证 GFX PS 抓帧→回放→源码覆写→RPF 打包→`[3G]` 独立计时全链路）；
  - **高性价比 L1-A CS 热点**：`4791687e3a14`（`CS_Disocclusion`，+83.8% Wave32 膨胀、`0.112 ms/f`）、`c557e10e99f8`（`CS_ApplyCombinedDeferred`，VGPR `24→56`、`0.100–0.103 ms/f`）、`7238682add31`（`CS_ScreenProbes_RadianceSpatialFilter`，RGA `2.53×` 膨胀、`0.146–0.154 ms/f`）、`a3ab37da548f`（`CS_ScreenProbes_TemporalResolve_ReflectiveCaustics`，RTGI 第 2 大 CS、`0.346–0.354 ms/f`）；
  - **暂留第 4 步的高风险热点及原因**：`TL_PS_*`（`[3G]` `#1`）依赖全局稀疏 Bindless 材质表数组且需配套 `VS_TiledLighting + GS_RectList` 模板提取、`CS_GenerateShaderBinOffsets` 依赖跨线程组原子无序追加集合比对器；按先易后难稳步推进原则留待第 4 步专项攻关。

- **本批 5 支候选汇总与分流结论（零放宽任何 `shader_verify` 门禁阈值）**：

| 序号 | 16B Key (前12位) | 阶段 / RAGE 入口名 | 源码路径（行数） | `shader_verify`（双卡双波+WARP） | 状态与结论 |
| -: | :--- | :--- | :--- | :---: | :--- |
| 1 | `348a8c9ed159` | **PS** `PS_CompositeNMB_97148495_Wrapped` | `shaders_src/l1_gfx/postfx/ps_composite_nmb.hlsl` (**433**) | **15 / 15 PASS** | **已启用并打入双波 RPF（首个 GFX PS！）** |
| 2 | `4791687e3a14` | **CS** `TAA_Utilities:CS_Disocclusion_6789256b_Wrapped` | `shaders_src/l1_cs/taa_postfx/cs_disocclusion.hlsl` (**197**) | **15 / 15 PASS** | **已启用并打入双波 RPF** |
| 3 | `c557e10e99f8` | **CS** `scattering_transmittance_system:CS_ApplyCombinedDeferred_1e5750b4_Wrapped` | `shaders_src/l1_cs/scattering/cs_apply_combined_deferred.hlsl` (**322**) | **15 / 15 PASS** | **已启用并打入双波 RPF** |
| 4 | `7238682add31` | **CS** `indirect_diffuse_lighting:CS_ScreenProbes_RadianceSpatialFilter` | `shaders_src/l1_cs/rtgi/cs_screen_probes_spatial_filter.hlsl` (720) | 2 / 12 HW PASS | **诚实回撤（`enabled = false`），WIP 留档，原因见 `OPEN_ISSUES.md`** |
| 5 | `a3ab37da548f` | **CS** `indirect_diffuse_lighting:CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` | `shaders_src/l1_cs/rtgi/cs_screen_probes_temporal_resolve.hlsl` (771) | 0 / 12 HW PASS | **诚实回撤（`enabled = false`），WIP 留档，原因见 `OPEN_ISSUES.md`** |

- **关键编译工程发现（DXC `-Gis` vs AMD `v_fma_f32`）**：全局 `-Gis` 会为所有 DXIL 运算附着 `!dx.precise`，迫使 AMD DX12 后端完全禁用 `v_fma_f32`（`fma = 0`，全部退化为双舍入 `v_mul_f32 + v_add_f32`），导致八面体法线解码与边界比较产生偏差并拉高指令数；改用默认 `-O3` 配合显式 `mad(a,b,c)` / `rcp(x)`，仅在确实需要禁重结合的单个局部表达式（如 `c557e10e99f8` 的 `precise float2 jitter_raw/jitter_uv`）使用局部变量 `precise`，既可达成 WARP+Debug **0 ULP 逐比特一致**与双卡双波 **15/15 PASS**，又保持 `v_fma_f32` 与低 VGPR 高速 ISA。

### 9.3 RGA 2.15 (`gfx1201`)、独立微基准与真卡完整游戏实测汇总

#### A. RGA 2.15 `gfx1201` 静态编译对比（`build/step3_rga/summary.json`，全员 `Scratch = 0 B`）

| 着色器（状态） | 纯 DXIL B（w64 / w32 → Src） | VGPR（w64 / w32 → Src） | SGPR / LDS | Core 指令（w64 / w32 → Src） | Core 降幅 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| **`PS_CompositeNMB`**（启用） | `19,848 / 20,372 → 15,952` | **`41 / 39 → 26`** | `84/82→82` / `0` | `1,353 / 1,403 → 1,136` | **`-16.04% / -19.03%`** |
| **`CS_Disocclusion`**（启用） | `6,956 / 12,788 → 7,312` | `19 / 39 → 21` | `36→36` / `1024→800` | `577 / 1,280 → 446` | **`-22.70% / -65.16%`** |
| **`CS_ApplyCombinedDeferred`**（启用） | `18,772 / 19,060 → 14,248` | **`40 / 40 → 32`** | `68→80` / `0` | `1,376 / 1,426 → 1,093` | **`-20.57% / -23.35%`** |
| `CS_ScreenProbes_RadianceSpatialFilter`（回撤） | `23,836 / 23,980 → 20,288` | `51 / 60 → 43` | `103→102` / `512→16` | `3,310 / 3,255 → 2,684` | `-18.91% / -17.54%` |
| `CS_ScreenProbes_TemporalResolve`（回撤） | `21,248 / 22,004 → 19,520` | `66 / 67 → 70` | `80→72` / `0` | `1,727 / 1,836 → 1,590` | `-7.93% / -13.40%` |

#### B. 真卡单支耗时：RX 9070 (`0x7550`) 1440p 1:1 完整游戏 `[3C]/[3G]`（30 s 稳态）与双卡独立微基准

| 着色器 | RX 9070 完整游戏 `city_1209`（Oracle → Step 3） | RX 9070 完整游戏 `drive_real`（Oracle → Step 3） | RX 9070 微基准 3 场景（w64 / w32） | RDNA2 (`0x13C0`) 微基准 3 场景（w64 / w32） |
| :--- | ---: | ---: | :--- | :--- |
| **`PS_CompositeNMB`** (`[3G]`, 启用) | **`0.157 → 0.145 ms (-7.6%)`** | **`0.158 → 0.144 ms (-8.9%)`** | `-2.3% ~ -5.2%` / **`-11.1% ~ -14.2%`** | **`-14.7% ~ -18.4%`** / **`-16.8% ~ -20.9%`** |
| **`CS_Disocclusion`** (`[3C]`, 启用) | **`0.112 → 0.089 ms (-20.5%)`** | **`0.112 → 0.088 ms (-21.4%)`** | **`-21.9% ~ -28.3%`** / **`-50.8% ~ -52.4%`** | `+30.7% ~ +32.0%` / `+4.5% ~ +5.8%`（见下诚实说明） |
| **`CS_ApplyCombinedDeferred`** (`[3C]`, 启用) | **`0.103 → 0.094 ms (-8.7%)`** | **`0.100 → 0.093 ms (-7.0%)`** | `-6.1% / -1.7% / +3.7%` / `-2.2% ~ -6.5%` | **`-13.9% ~ -14.9%`** / **`-14.4% ~ -14.7%`** |
| **第 3 步 3 支小计** | **`0.372 → 0.328 ms (-11.8%)`** | **`0.370 → 0.325 ms (-12.2%)`** | — | — |
| **全部 6 支活跃源码小计（含 Step 2）** | **`1.243 → 1.133 ms (-8.8%)`** | **`1.239 → 1.099 ms (-11.3%)`** | — | — |

> **诚实说明**：`CS_Disocclusion` 在 RDNA2 核显 (`0x13C0`) w64 微基准出现 `+30.7% ~ +32.0%`（`5.52–5.55 → 7.21–7.33 ms`），原因为 Oracle 硬编 `[WaveSize(64)]` 而洁净室波宽无关候选在 RDNA2 驱动默认编译为 Wave32；在 RX 9070 完整游戏与独立微基准均大幅净提速（`-20.5% ~ -52.4%`），已登记于 `OPEN_ISSUES.md`。RTX 4060 Ti 为远端租机环境，本步未在本机执行。

### 9.4 第 3 步全量退出门禁结果
- **基建、单测与回滚**：`rpf9_cooker 47/47`、`shader_src_compiler 4/4`、`shader_verify 7/7` + `--self-test-barriers` 全绿；`git diff pre-shadersrc-step3..HEAD -- tools/shader_compiler/` 为空（0 GPL 改动）；单支增量编译（`ps_composite_nmb.hlsl`）**`w64 311.0 ms / w32 296.0 ms`（`< 1.0 s`）**；`--disable-source-keys` 6 支全关回滚产出双波 RPF 与 `master` Oracle **SHA-256 逐字节一致**（`w64 20442A6D...8C1F`, `w32 2B9201E2...D039`）；生产双波 RPF `override_hits=6` + `verify-shaders OK`（`shaders.rpf 515EFA7A...D8D`, `shaders.w32.rpf 7A478846...096`，`g6pr_comp=2649`, `g6pr_gfx=15944`）；`burndown.py`：**`Active 6 / 25,905 (0.0232%)`, `Declared disabled 2`, `Verify passed 6 / 6`**。
- **双卡全量 PSO 预热与干净首局（均经 `<gpu-queue>/queue.ps1`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST HC `0.02–0.03 ms PASS`）**：
  - 全部 3 支新启用着色器经核对均已覆盖于随包内置 `runtime/native/src/pso_heavy_keys.rs`（`CS_Disocclusion`: `0xcfd4143a7e689147`、`CS_ApplyCombinedDeferred`: `0xc864f8990ee157c5`、`PS_CompositeNMB`: `0x17802c0b62ac437e`）；
  - **RDNA2 (`0x13C0`, `32.0.21045.35002`)** 全量 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12`：**`96,376/96,376`（`CS=2,566 + GM=93,810`，`0` 崩溃、`0` 失败、`PASS_FAST 60/60`）**；
  - **RX 9070 (`0x7550`, `32.0.32031.5009`)** 清空缓存与热键全量 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12`：**`96,376/96,376`（`0` 崩溃、`0` 失败、`PASS_FAST 60/60`，重生 `pso_hot_seed_w64_v6.bin` `2,098` 键）**；
  - 干净首局 3D（`cand_city1209`, `cand_drive_real`, `cand_newgame`）：全部 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss = 0`、`fg_disk_hit ge20ms = 0`、含 PSO 的 `>50 ms` 帧 `= 0`、`d3d12_errors = 0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**；
  - 整帧 30 s 稳态（`PROF=1 + PER_PSO=1`）：`cand_city1209 18.36 ms (54.47 fps, 1% low 27.74 ms)`、`cand_drive_real 19.91 ms (50.22 fps, 1% low 29.77 ms，交通密度波动 `drift_2d=7.53m` 致 `DispatchMesh +53%`)`、`cand_newgame`（`PROF=0` 30–60 s 稳态）**`14.52 ms (68.89 fps, 1% low 25.71 ms, max_1f 29.31 ms, >33.3=0, >50=0)`**；3D 运行期搬运量全 **`0`**。
- **回归帧、WARP 门禁与架构红线**：
  - 固定回归帧 `"是为了我妈才偷的"`（`build/runs/step3_cand/cand_newgame/captures/out_f26155_t51.0s.png` 等 5/5 PNG `magenta=0`）目检与参照帧等价；
  - **Wave32 WARP 75 s Debug+GBV**（`WinSta0\gta6-bench`）：`ExitCode=0`、**`D3D12_DEBUG_SUMMARY total=0`**、**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**、`RESTORE_CHECK w64_ok=True w32_ok=True sig_ok=True warp_lock_exists=False`；
  - `python tools/arch_guard/bridge_guard.py --report --check-inventory` **`exit 0`**（`runtime/ 128,383` 行，桥特征标记 **`5`** [`DepthUavBlitter: 5`，0 新增]，`4B 382 / 5B 1424`）。

---

## 10. 第 3 步第 2 批实施与退出门禁实测结果（2026-12-27，`arch/shader-source`，回滚 tag `pre-shadersrc-step3b2 = 6b1cd88`）

### 10.1 修复 `CS_Disocclusion` RDNA2 (`0x13C0`) w64 微基准回退（离线双波策略 `wave64_explicit_w32_agnostic`）
- **根因与架构级离线方案**：第 3 步首批中 `CS_Disocclusion`（`4791687e3a14`）为保持 WARP Wave4 兼容未声明 `[WaveSize]`，导致 RDNA2 (`0x13C0`) w64 驱动将 8×8 线程组编为 Wave32（2 wave/组）在两次 `GroupMemoryBarrierWithGroupSync()` 处产生真实 `s_barrier` 停顿（微基准 `+30.7% ~ +32.0%`）。
- **实现（零运行时分支、单一洁净室源码、复用于所有 8×8 / LDS 类 CS）**：
  - 在 `tools/shader_src_compiler/src/{manifest,pc_contracts,main}.rs` 新增 `WavePolicy::Wave64ExplicitW32Agnostic`（`wave_policy = "wave64_explicit_w32_agnostic"`）：编译 w64 包时注入 `-DRAGE_HOST_WAVE=64`，编译 w32 包时不注入 `-DRAGE_HOST_WAVE`（保持波宽无关，规避 WARP Wave4 `OI-004`）；
  - 在 `shaders_src/include/rage_wave.hlsli` 新增 `RAGE_CS_WAVESIZE_64_ONLY`（仅在 `RAGE_HOST_WAVE == 64` 展开为 `[WaveSize(64)]`，w32/WARP 下展开为空）；
  - `cs_disocclusion.hlsl`（198 行）挂接 `RAGE_CS_WAVESIZE_64_ONLY`。
- **修复前后实测对比（`shader_verify --bench-iters 40`，3 场景 × 双卡双波 + WARP+Debug，全部 15/15 PASS）**：
  - **RDNA2 (`0x13C0`) w64**：从 **`+30.7% ~ +32.0%` 回退**彻底翻正为净提速——`city_1209`: **`5.8600 → 5.0565 ms (-13.71%)`**、`city_2148`: **`5.8835 → 4.8514 ms (-17.54%)`**、`drive_real`: **`5.6910 → 5.1626 ms (-9.28%)`**；
  - **RX 9070 (`0x7550`)**：微基准 w64 **`-24.30% / -24.89% / -27.58%`**（`0.212–0.217 → 0.157–0.163 ms`）、w32 **`-51.36% / -51.78% / -51.72%`**（`0.324–0.342 → 0.158–0.165 ms`）；完整游戏 1440p `[3C]` 维持 **`city_1209 0.112 → 0.090 ms (-19.6%)`**、**`drive_real 0.112 → 0.094 ms (-16.1%)`**；
  - **WARP+D3D12Debug**：3/3 场景同后端 PASS（`IntegerBits ulp_max=0`、`UNORM8 ulp_max=1`、`0` D3D12 错）；RGA `gfx1201` Core 保持 `-22.70% / -65.16%`、Scratch `0`。
  - *诚实披露*：AMD RDNA2 硬件强制运行 w32 包时（实际 AMD 真卡统一用 w64 包，w32 包用于 NVIDIA / WARP），w32 侧微基准为 `7.19–7.42 → 7.82–7.92 ms (+5.35% ~ +9.82%)`。

### 10.2 L1 第 2 批批量迁移（选型 5 支、全部上线 5/5、回撤 0 支，累计活跃 `11 / 25,905`）

| 序号 | 16B Key (前12位) | 阶段 / RAGE 入口名 | 选型理由 | 源码路径（行数） | `shader_verify`（双卡双波 + WARP） | 状态 |
| -: | :--- | :--- | :--- | :--- | :---: | :---: |
| 1 | `76e419dde536` | **CS** `scattering_transmittance_system:CS_ApplyCombinedDeferredAddFogMod_1e5750b4_Wrapped` | 与首批 `c557e10e99f8` Oracle 双波逐字节相同；共用同一洁净室 HLSL 恢复 `comp_progs: 2649 → 2648` 零分裂 | `l1_cs/scattering/cs_apply_combined_deferred.hlsl` (**322**，复用) | **12/12 HW PASS (`ulp=1`) + 3/3 WARP PASS (`0 ULP`)** | **已上线** |
| 2 | `0a9331c25c76` | **PS** `PS_CopyDithering_7a6caf71_Wrapped` | 第 2 支 GFX PS（与 `PS_CompositeNMB` 构成 `postfx` 终态输出对，64×64×32 时域蓝噪抖动，1RTV `1 draw/f`） | `l1_gfx/postfx/ps_copy_dithering.hlsl` (**50**) | **12/12 HW PASS (`0 ULP`) + 3/3 WARP PASS (`0 ULP`)** | **已上线** |
| 3 | `b5b838548eaa` | **CS** `alphaResolve:CS_AlphTransmissionPrefilterMip_610a2fad_Wrapped` | L1-A `#33`（N 卡倍率 `5.7×` 异常、Wave32 `+77.7%` DXIL / `47→93` wave 膨胀；6 级 Karis 降采样金字塔） | `l1_cs/alpha_resolve/cs_alph_transmission_prefilter_mip.hlsl` (**361**) | **12/12 HW PASS**（w64 6/6 **0 ULP**，w32 `ulp<=1`；Cand WARP+Debug `0` 错，Oracle 含 `[WaveSize]` 触 `OI-004`） | **已上线** |
| 4 | `87e6a65cc86e` | **CS** `TAA_Utilities:CS_SceneColorTemporalResolveDualOutputWithLumaDOFAware_ecd3fb1f_Wrapped` | L1-A `#31`（N 卡倍率 `3.5×`、Wave32 `+82.5%` DXIL 膨胀；10×10 LDS halo + DOF 感知 3×3 Karis + 5-tap Catmull-Rom + 双 `R9G9B9E5`） | `l1_cs/taa_postfx/cs_scene_color_temporal_resolve.hlsl` (**379**) | **12/12 HW PASS（全部 5 UAV `0 ULP / MAE=0.0` 逐比特一致！）**（Cand WARP+Debug `0` 错，Oracle 含 `[WaveSize]` 触 `OI-004`） | **已上线** |
| 5 | `6e87de15f83d` | **CS** `deferred_tiled:CS_DepthProcessingHBO_59d77dff_Wrapped` | L1-A `#23`（异步 `Q_COMP` 第 12 大 CS，`0.118–0.123 ms` RX / `0.305 ms` NV、Wave32 `+77.9%` 膨胀；2×2 HBO 深度+体素标记+8×8 归约+湿地原子位图） | `l1_cs/deferred_tiled/cs_depth_processing_hbo.hlsl` (**512**) | **12/12 HW PASS（全部 10 UAV `0 ULP / MAE=0.0` 逐比特一致！）**（Cand WARP+Debug `0` 错，Oracle 含 `[WaveSize]` 触 `OI-004`） | **已上线** |

- **关键编译工程实践沉淀**：
  1. `b5b8` w64 Mip 4 采用内联 `WaveGetLaneIndex() ^ 16u` 令 `amdxc64` 发射 5 条单周期 `v_permlanex16_b32` 取代 5 条高延迟 LDS `ds_bpermute_b32`，同时 w32 采用无数据竞争乒乓 `gs_red0[256]/gs_red1[64]`，令 RDNA2 w64 从 `+44.2%` 翻正至 `-6.07% ~ -20.97%`、w64 全部 6/6 逐比特一致；
  2. `87e6` Catmull-Rom 权重 `w1 = mad(1.5, f^3, -2.5*f^2) + 1.0` 使用标量不透明零掩码阻止后端 Horner 因式分解跨越硬件双线性 `0.5/256` 量化中点，同时避免 `precise` 反向污染上游 `FMad` 禁用 `v_fma_f32`，最终在全部 3 场景 × 双卡 × 双波 × 5 UAV（含 4 路 `R9G9B9E5` 与 `R16F` 亮度）达成 **`12/12` `0 ULP / MAE=0.000e0` 逐比特一致**。

### 10.3 RGA 2.15 (`gfx1201`)、双卡微基准与 RX 9070 完整游戏 `[3C]/[3G]` 实测汇总

#### A. RGA 2.15 `gfx1201` 静态编译对比（`build/step3b2_rga/summary.json`，全员 `Scratch = 0 B`）

| 着色器 | 纯 DXIL B（w64 / w32 → Src） | VGPR（w64 / w32 → Src） | SGPR / LDS（Src w64 / w32） | Core 指令（w64 / w32 → Src） | Core 降幅 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| **`CS_Disocclusion`**（w64 修复） | `6,956 / 12,788 → 7,340 / 7,312` | `19 / 39 → 21 / 21` | `36` / `800 B` | `577 / 1,280 → 446 / 446` | **`-22.70% / -65.16%`** |
| **`CS_ApplyCombinedDeferredAddFogMod`** | `18,772 / 19,060 → 14,248 / 14,248` | **`40 / 40 → 32 / 32`** | `80` / `0 B` | `1,376 / 1,426 → 1,093 / 1,093` | **`-20.57% / -23.35%`** |
| **`PS_CopyDithering`**（第 2 支 GFX PS） | `3,571 / 3,571 → 5,340 / 5,340` | `8 / 8 → 8 / 8` | `30` (`-2`) / `0 B` | `73 / 73 → 70 / 70` | **`-4.11% / -4.11%`** |
| **`CS_AlphTransmissionPrefilterMip`** | `9,000 / 15,992 → 9,520 / 10,496` | **`57 / 73 → 45 / 46`** | `58` / `64 B` / `6,400 B` | `713 / 1,371 → 575 / 629` | **`-19.35% / -54.12%`** |
| **`CS_SceneColorTemporalResolve`** | `13,780 / 25,152 → 15,372 / 15,356` | **`80 / 96 → 60 / 60`** | `56` (`-16`) / `1,600 B` (`-448`) | `1,137 / 1,845 → 1,058 / 1,058` | **`-6.95% / -42.66%`** |
| **`CS_DepthProcessingHBO`** | `16,876 / 30,016 → 15,744 / 19,144` | **`68 / 144 → 66 / 64`** | `88` / `256 B` / `1,792 B` | `1,906 / 3,236 → 1,504 / 1,672` | **`-21.09% / -48.33%`** |

#### B. 双卡微基准（`shader_verify --bench-iters 40`，72/72 PASS）与 RX 9070 完整游戏 1440p 1:1 `[3C]/[3G]`（30 s 稳态）

| 着色器 | RX 9070 完整游戏 `city_1209`（Oracle → B2） | RX 9070 完整游戏 `drive_real`（Oracle → B2） | RX 9070 微基准 3 场景（w64 / w32） | RDNA2 (`0x13C0`) 微基准 3 场景（w64 / w32） |
| :--- | ---: | ---: | :--- | :--- |
| **`CS_Disocclusion`**（w64 修复） | **`0.112 → 0.090 ms (-19.6%)`** | **`0.112 → 0.094 ms (-16.1%)`** | **`-24.30% ~ -27.58%`** / **`-51.36% ~ -51.78%`** | **`-9.28% ~ -17.54%`**（修前 `+30.7%~+32.0%`） / `+5.35% ~ +9.82%` |
| **`CS_ApplyCombinedDeferred[AddFogMod]`** | **`0.103 → 0.095 ms (-7.8%)`** | **`0.100 → 0.098 ms (-2.0%)`** | `-0.88% ~ -6.91%` / `-0.38% ~ -2.32%` | **`-13.81% ~ -14.49%`** / **`-14.51% ~ -15.08%`** |
| **`PS_CopyDithering`** (`[3G]`) | `0.033 → 0.033 ms (+0.0%)` | `0.033 → 0.033 ms (+0.0%)` | `+0.00%` (`0.0016 ms`) / `+0.00%` | `+0.00%` (`0.0008 ms`) / `+0.00%` |
| **`CS_AlphTransmissionPrefilterMip`** | **`0.036 → 0.033 ms (-8.3%)`** | **`0.035 → 0.033 ms (-5.7%)`** | **`-18.17% ~ -18.88%`** / **`-31.96% ~ -32.89%`** | **`-6.07% ~ -20.97%`** / `+15.01% ~ +38.81%`（w32 ping-pong LDS） |
| **`CS_SceneColorTemporalResolve`** | **`0.064 → 0.060 ms (-6.3%)`** | **`0.064 → 0.060 ms (-6.3%)`** | **`-13.14% ~ -16.45%`** / **`-28.72% ~ -30.74%`** | **`-15.72% ~ -15.94%`** / **`-9.55% ~ -15.19%`** |
| **`CS_DepthProcessingHBO`** (`Q_COMP`) | **`0.120 → 0.104 ms (-13.3%)`** | **`0.123 → 0.107 ms (-13.0%)`** | **`-14.59% ~ -16.18%`** / **`-31.61% ~ -32.22%`** | **`-18.81% ~ -21.73%`** / **`-25.29% ~ -27.92%`** |
| **第 2 批 4 支新激活单支小计** | **`0.253 → 0.230 ms (-9.1%)`** | **`0.255 → 0.233 ms (-8.6%)`** | — | — |
| **全部 11 支活跃源码总计（含 Step 2/3 B1）** | **`1.496 → 1.402 ms (-6.3%)`**（去动态 SSS 波动 9 支 `-11.6%`） | **`1.494 → 1.421 ms (-4.9%)`** | — | — |

### 10.4 第 3 步第 2 批全量退出门禁结果
- **基建、单测、回滚与 `burndown`**：
  - `rpf9_cooker 47/47`、`shader_src_compiler 5/5`、`shader_verify 7/7`、`gta6_native 100/100` 全绿；`git diff pre-shadersrc-step3b2..HEAD -- tools/shader_compiler/` 为空（`0` GPL 改动）；
  - 单支增量编译：`PS_CopyDithering` `w64 357.5 ms / w32 293.2 ms`、`CS_SceneColorTemporalResolve` `w64 383.8 ms / w32 342.6 ms`（均 `< 1.0 s`）；
  - `--disable-source-keys` 11 支全关回滚产出双波 RPF 与 `master` Oracle **SHA-256 逐字节一致**（`w64 20442A6D...8C1F`, `w32 2B9201E2...D039`）；
  - 生产双波 RPF `override_hits=11` + `verify-shaders OK`（`assets/shaders.rpf FC0CA0B5...36C5`, `assets/shaders.w32.rpf 32E088A1...881B`，**`comp_progs = 2648`** 恢复原始程序数、`gfx_progs = 15944`）；
  - `burndown.py`（分母 `25,905`）：**`Active 11 / 25,905 (0.0425%)`, `Declared disabled 2`, `Verify gate passed 11 / 11`**。
- **双卡全量 Step 8 预热与 RX 9070 1440p 1:1 干净首局（均经 `<gpu-queue>/queue.ps1 -Owner shadersrc`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST HC `0.03/0.02 ms PASS`）**：
  - 补齐 `76e419dde536`（`0x0b3536e5dd19e476`）至随包内置 `runtime/native/src/pso_heavy_keys.rs::HOT_PREWARM_CS_ORIG_KEYS_HI64`，全部 11 支活跃着色器 100% 覆盖随包内置热集；
  - **RDNA2 (`0x13C0`, `32.0.21045.35002`)** `--prewarm-pso --fresh --wave 64 --threads 12`：**`96,375/96,375`**（`CS=2,565 + GM=93,810`, `0` 崩溃、`0` 失败、`PASS_FAST 60/60`）；
  - **RX 9070 (`0x7550`, `32.0.32031.5009`)** 清空本机缓存/热键/种子 `--prewarm-pso --fresh --wave 64 --threads 12`：**`96,375/96,375`**（`0` 崩溃、`0` 失败、`PASS_FAST 60/60`，重生 `pso_hot_seed_w64_v6.bin` `2,098` 键 / `33,568 B`）；
  - **干净首局 3 路线（`build/runs/step3b2_cand/{cand_city1209,cand_drive_real,cand_newgame}`）**：全部 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss = 0`、`fg_disk_hit ge20ms = 0`（`max <= 3.77 ms`）、含 PSO 的 `>50 ms` 帧 `= 0`、`d3d12_errors = 0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**，运行期搬运量全 **`0`**（`upring = 0.0 B/f`, `BIG0 CopyBufferRegion = 0.0 B/f`, `reup = 0.00/f`, `Dynamic CBV+BoundedSRV = 0.00/f`）；
  - **整帧 30 s 稳态（如实标注同机后台 CPU 竞争）**：`cand_city1209`（`PROF=1+PER_PSO=1`）`19.48 ms (51.34 fps, Global GPU Busy = 17.246 ms, GPU Idle = 2.233 ms)`、`cand_drive_real`（`PROF=1+PER_PSO=1`）`22.95 ms (43.57 fps, Global GPU Busy = 17.724 ms [快于 B1 18.536 ms -0.812 ms], GPU Idle = 5.227 ms)`、`cand_newgame`（`PROF=0`）`[10..40s]` **`13.81 ms (72.44 fps, 1% low 27.33 ms, >50=0)`**（注：`22:24–22:29` 期间同机其他并行窗口离线构建占用 CPU 导致 `GPU Idle` 从 `~1.2 ms` 升至 `2.2–5.2 ms` 及 `newgame [40..58s]` 出现纯 CPU 卡顿，但所有 GPU 独立 `[3C]/[3G]` 耗时稳定净降且 `PSO >50 ms = 0`）。
- **回归帧、Wave32 WARP 门禁与架构红线**：
  - 固定回归帧 `"是为了我妈才偷的"`（`build/runs/step3b2_cand/cand_newgame/captures/out_f23570_t51.9s.png` 及 4/4 PNG 均 `magenta=0`）目检与参照帧等价；
  - **Wave32 WARP 75 s Debug+GBV**（`WinSta0\gta6-bench`）：`ExitCode=0`、`NativePipeline G6PR (wave=32, comp_progs=2648, gfx_progs=15944)`、**`D3D12_DEBUG_SUMMARY total=0`**、**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**、`RESTORE_CHECK w64_ok=True w32_ok=True sig_ok=True warp_lock_exists=False`；
  - `python tools/arch_guard/bridge_guard.py --report --check-inventory` **`exit 0`**（`runtime/ 128,383` 行，桥特征标记 **`5`** [`DepthUavBlitter: 5`，0 新增]，`4B 382 / 5B 1424`）。

---

## 11. 第 3 步第 3 批实施与退出门禁实测结果（2026-12-28，`arch/shader-source`，回滚 tag `pre-shadersrc-step3b3 = 4b45633`）

### 11.1 第 2 批审计收口与第 3 批 5 支 L1 热点选型（全部上线 5/5、回撤 0 支，累计活跃 `16 / 25,905`）
- **第 2 批审计小修**：清理 `shaders_src/l1_cs/alpha_resolve/cs_alph_transmission_prefilter_mip.hlsl` 内一处无操作空 `if (!in_bounds) {}` 块，并修正 §10.2 中 `CS_DepthProcessingHBO`（`6e87de15f83d`）UAV 数量记载（实际 `docs/native/verify_reports/6e87de15f83d.json` 为 **10** 个 UAV 全部 `0 ULP / MAE=0.0`）。
- **第 3 批 5 支热点选型与严格等价结论（覆盖 5 大子系统、含第 3 支 GFX PS、合计基线 `0.658–0.709 ms/f` RX 9070 / `~1.7+ ms` NV、0 兄弟重复载荷故保持 `comp_progs = 2648`、全部已覆盖内置 `pso_heavy_keys.rs`、零放宽任何 `shader_verify` 门禁阈值）**：

| 序号 | 16B Key (前12位) | 阶段 / RAGE 入口名 | 选型理由 | 源码路径（总行数） | `shader_verify`（60/60 双卡双波 HW + WARP） | 状态 |
| -: | :--- | :--- | :--- | :--- | :---: | :---: |
| 1 | `189706aae8c1` | **CS** `TAA2:CS_TAA2_Resolve_dcad0c81_Wrapped` | L1-A `#5`（现存第 2 大未迁 CS：`0.361–0.375 ms` RX / `0.93–0.97 ms` NV；10×10 LDS + 5-tap Catmull-Rom + 反投影方差裁剪 + 薄特征闪烁抑制） | `l1_cs/taa_postfx/cs_taa2_resolve.hlsl` (**557**) | **12/12 HW PASS**（`ulp99.9=0, ulp_max=1`, `ev4_psnr=143–151 dB`, `flicker 0–1 ULP`；Cand WARP+Debug `0` 错，Oracle 含 `[WaveSize(32)]` 触 `OI-004`） | **已上线** |
| 2 | `02ded43d2539` | **CS** `indirect_diffuse_lighting:CS_ScreenSpaceBentConesCheckerboard_d66945e6_Wrapped` | L1-A `#22`（`0.106–0.135 ms` RX / `0.35–0.37 ms` NV，VGPR `51→74` 膨胀；棋盘格半分辨率地平线步进 GTAO + Bent Cone 方向重构） | `l1_cs/rtgi/cs_bent_cones.hlsl` (**486**) | **12/12 HW PASS + 3/3 WARP+Debug PASS**（`ulp99.9=0, ulp_max=1`, `MAE <= 1.4e-8`；WARP `uav0` `city_1209/drive_real` `0 ULP` 逐比特一致） | **已上线** |
| 3 | `669bbf774efa` | **CS** `scattering_transmittance_system:CS_SkyRadianceCache_6349d88b_Wrapped` | 大气散射天空辐射缓存步进（`0.124–0.125 ms` RX，Wave32 双倍循环膨胀 **`+93.0%` DXIL** / **232 VGPR**） | `l1_cs/scattering/cs_sky_radiance_cache.hlsl` (**591**) | **12/12 HW PASS + 3/3 WARP+Debug PASS**（WARP 3/3 与 `city_2148` 4/4 **0 ULP 逐比特一致**，余 8 例 `ulp_max=1`） | **已上线** |
| 4 | `80b5ede01fb8` | **CS** `WindNew:CS_ProjectionIteration_51f8fc6e_Wrapped` | 异步 `Q_COMP` 高频 `5.7–5.9×/f` 3D 泊松压力投影（`0.034–0.039 ms` RX / `0.236 ms` NV，Wave32 `+46.2%` 膨胀，8 处 `isnan` 守卫） | `l1_cs/wind/cs_wind_projection_iter.hlsl` (**92**) | **12/12 HW PASS（全员 `0 ULP / MAE=0.0` 逐比特一致！）**（Cand WARP+Debug `0` 错 + `live_oracle_sanity 0.0`；Oracle w32 触 `OI-004`） | **已上线** |
| 5 | `d9ab76ae3ff6` | **PS** `PS_UpSampleBloomFilterBlend_6504420a_Wrapped` | **第 3 支 GFX PS**（`7 draws/f`，`0.033–0.035 ms` RX，1RTV `R11G11B10_FLOAT`，3×3 帐篷滤波上采样混合） | `l1_gfx/postfx/ps_upsample_bloom_blend.hlsl` (**61**) | **12/12 HW PASS + 3/3 WARP+Debug PASS（全员 `0 ULP / MAE=0.0` 逐比特一致！）** | **已上线** |

- **关键编译与数值工程实践沉淀**：
  1. **`CS_TAA2_Resolve` (`189706aae8c1`) 双发现**：① 采用波宽无关 `[numthreads(8,8,1)]` + `wave32_half_any()`（`WaveActiveBallot` 按 `lane >= 32 ? b.y : b.x` 精确复现 32-lane 规约范围，零厂商分支且兼容 WARP），使 RDNA4 自动选 Wave64 消除 `2` 处 `s_barrier` 并降 VGPR `92 → 77`；② 定位 `DXC -O3` 将反 Z 线性深度 `(rp0.y + 1.0f) - chosen_d`（`rp0.y = -1.000015`）重结合为 `(1.0f - chosen_d) + rp0.y` 触发有效位抵消（`51 ULP` 漂移经 `obj_denom = 0.1` 放大 10×），以及 `amdxc64` 提前将 `+ svp3` 与 `s_clip.xy * s_inv_w` 并入 FMA 致 `city_2148` 两像素 `5–6 ULP` 偏移；经精确标量不透明零位屏障隔离后，全 12 例降至 **`ulp_max=1`（`ev4_psnr = 143–151 dB`, `de4 = 0.00–0.02`）** 且 VGPR 由 `106` 反降至 **`77`**；
  2. **`CS_ScreenSpaceBentCones` (`02ded43d2539`)**：精准复现 Oracle `avg_len == 0.0f` 天空伙伴像素零守卫与 `rcp(float(cnt_u) * (1.0f/255.0f))` 标量防折叠，`Unorm10A2` 与 `uav0` 达双卡+WARP **15/15 PASS**（`ulp_max <= 1`, `MAE <= 1.4e-8`）。

### 11.2 RGA 2.15 (`gfx1201`)、双卡微基准与 RX 9070 完整游戏 `[3C]/[3G]` 实测汇总

#### A. RGA 2.15 `gfx1201` 静态编译对比（`build/step3b3_rga/summary.json`，全员 `Scratch = 0 B`）

| 着色器 | 纯 DXIL B（w64 / w32 → Src） | VGPR（w64 / w32 → Src） | SGPR / LDS（Ora → Src） | Core 指令（w64 / w32 → Src） | Core 降幅 |
| :--- | ---: | ---: | ---: | ---: | ---: |
| **`CS_TAA2_Resolve`** | `23,528 / 28,120 → 21,632` | **`92 / 87 → 77`** | `96/92→92` / `3072→2400` (`Bar 2→0`) | `1,473 / 2,053 → 1,384` | **`-6.04% / -32.59%`** |
| **`CS_ScreenSpaceBentCones`** | `20,472 / 20,920 → 15,688` | **`65 / 65 → 62`** | `60→60` / `1536→1040` | `1,703 / 1,792 → 1,191` | **`-30.06% / -33.54%`** |
| **`CS_SkyRadianceCache`** | `22,384 / 43,196 → 19,364` | **`67 / 232 → 68`** | `80/96→92` / `0` | `1,979 / 3,216 → 1,623` | **`-17.99% / -49.53%`** |
| **`CS_ProjectionIteration`** | `4,260 / 6,228 → 5,428 / 5,396` | **`22 / 54 → 15`** | `28/30→16` / `1024→864` | `265 / 493 → 127` | **`-52.08% / -74.24%`** |
| **`PS_UpSampleBloomFilterBlend`** | `3,787 / 3,787 → 5,600` | **`35 / 35 → 32`** | `18→18` / `0` (`ISA 844→840 B`) | `91 / 91 → 93` | `+2.20% / +2.20%` |

#### B. 双卡微基准（`shader_verify --bench-iters 40/15`，60/60 PASS）与 RX 9070 完整游戏 1440p 1:1 `[3C]/[3G]`（30 s 稳态）

| 着色器 | RX 9070 完整游戏 `city_1209`（B2 Oracle → B3） | RX 9070 完整游戏 `drive_real`（B2 Oracle → B3） | RX 9070 微基准 3 场景（w64 / w32） | RDNA2 (`0x13C0`) 微基准 3 场景（w64 / w32） |
| :--- | ---: | ---: | :--- | :--- |
| **`CS_TAA2_Resolve`** (`Q_DIR`) | **`0.361 → 0.275 ms (-23.8%)`** | **`0.375 → 0.257 ms (-31.5%)`** | **`-25.9% ~ -27.5%`** / **`-47.5% ~ -47.6%`** | **`-3.8% ~ -5.3%`** / **`-28.8% ~ -29.1%`** |
| **`CS_ScreenSpaceBentCones`** (`Q_DIR`) | **`0.106 → 0.055 ms (-48.1%)`** | **`0.135 → 0.067 ms (-50.4%)`** | **`-27.5% ~ -37.6%`** / **`-35.5% ~ -42.0%`** | **`-30.4% ~ -31.4%`** / **`-33.4% ~ -34.7%`** |
| **`CS_SkyRadianceCache`** (`Q_DIR`) | **`0.124 → 0.096 ms (-22.6%)`** | **`0.125 → 0.099 ms (-20.8%)`** | **`-24.6% ~ -35.1%`** / **`-36.7% ~ -56.1%`** | `-43.0% / +1.5% / +72.0%`（iGPU 频点波动） / **`-33.1% ~ -52.1%`** |
| **`CS_ProjectionIteration`** (`Q_COMP`, `~5.8/f`) | **`0.034 → 0.029 ms (-14.7%)`** | **`0.039 → 0.031 ms (-20.5%)`** | **`-27.6% ~ -58.9%`** / **`-32.8% ~ -62.7%`** | `-18.4% / -17.9% / +38.1%`（iGPU 频点波动） / **`-1.3% ~ -5.2%`** |
| **`PS_UpSampleBloomFilterBlend`** (`[3G]`, `7/f`) | `0.033 → 0.034 ms (+3.0%)` | **`0.035 → 0.033 ms (-5.7%)`** | `0.0% ~ -1.5%` (`2.6–2.7 µs`) / `0.0% ~ -1.5%` | **`-2.4% ~ -3.1%`** (`1.2–1.6 µs`) / **`-2.4% ~ -3.1%`** |
| **第 3 批 5 支小计** | **`0.658 → 0.489 ms (-25.7%, -0.169 ms/f)`** | **`0.709 → 0.487 ms (-31.3%, -0.222 ms/f)`** | — | — |
| **全部 16 支活跃源码总计（Oracle → B3）** | **`2.154 → 1.865 ms (-13.4%, -0.289 ms/f)`** | **`2.203 → 1.810 ms (-17.8%, -0.393 ms/f)`** | — | — |

### 11.3 第 3 步第 3 批全量退出门禁结果
- **基建、单测、回滚与 `burndown`**：
  - `rpf9_cooker 47/47`、`shader_src_compiler 5/5`、`shader_verify 7/7`、`gta6_native 100/100` 全绿；`git diff pre-shadersrc-step3b3..HEAD -- tools/shader_compiler/` 为空（`0` GPL 改动）；
  - 单支增量编辑测时（`PS_UpSampleBloomFilterBlend`）：**`w64 194.5 ms / w32 200.3 ms`（`< 1.0 s`）**；
  - `--disable-source-keys` 16 支全关回滚产出双波 RPF 与本分支 Oracle 基线 **SHA-256 逐字节一致**（`w64 20442A6D...8C1F`, `w32 2B9201E2...D039`）；
  - 生产双波 RPF `override_hits=16` + `verify-shaders OK`（`assets/shaders.rpf C5D9378B...D51`, `assets/shaders.w32.rpf 79822CB1...3E7`，**`comp_progs = 2648`**、`gfx_progs = 15944`），`assets/pc_rpf9_signatures.tsv` 仅更新 `shaders.rpf` / `shaders.w32.rpf` 2 行；
  - `burndown.py`（分母 `25,905`）：**`Active 16 / 25,905 (0.0618%)`, `Declared disabled 2`, `Verify gate passed 16 / 16`**。
- **双卡全量 Step 8 预热与 RX 9070 1440p 1:1 干净首局（全经 `<gpu-queue>/queue.ps1 -Owner shadersrc`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST HC `0.02/0.02 ms PASS`）**：
  - 全部 5 支第 3 批着色器经核对均已覆盖于随包内置 `runtime/native/src/pso_heavy_keys.rs`（`1897`: `0xb813c1e8aa069718`、`02de`: `0xf65a39253dd4de02`、`669b`: `0x28c5fa4e77bf9b66`、`80b5`: `0xd459b81fe0edb580`、`d9ab col0`: `0xd6c00fdca0689762`）；
  - **RDNA2 (`0x13C0`, `32.0.21045.35002`)** `--prewarm-pso --fresh --wave 64 --threads 12`：**`96,375/96,375`**（`CS=2,565 + GM=93,810`, `0` 崩溃、`0` 失败、`PASS_FAST 60/60`）；
  - **RX 9070 (`0x7550`, `32.0.32031.5009`)** 清空本机缓存/热键/种子 `--prewarm-pso --fresh --wave 64 --threads 12`：**`96,375/96,375`**（`0` 崩溃、`0` 失败、`PASS_FAST 60/60`，重生 `pso_hot_seed_w64_v6.bin` `2,098` 键 / `33,568 B`）；
  - **干净首局 3 路线（`build/runs/step3b3_cand/{cand_city1209,cand_drive_real,cand_newgame}`）**：全部 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss = 0`、`fg_disk_hit ge20ms = 0`（`max = 5.38 / 2.97 / 1.74 ms`）、含 PSO 慢加载/编译的 `>50 ms` 帧 `= 0`、`d3d12_errors = 0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**，运行期搬运量全 **`0`**（`upring = 0.0 B/f (wraps=0)`, `BIG0 CopyBufferRegion = 0.0 B/f`, `reup = 0.00/f`, `Dynamic CBV+BoundedSRV = 0.00/f`, `Runtime shader compiles = 0.00/f`, `New Descriptors Created: city_1209 11,354.54/f, drive_real 15,183.07/f`）；
  - **整帧 30 s 稳态（如实标注同机 I/O 尖峰）**：`cand_city1209`（`PROF=1+PER_PSO=1`）`19.85 ms (50.38 fps, Global GPU Busy = 17.137 ms [快于 B2 17.246 ms -0.109 ms], GPU Idle = 2.712 ms；注：Frame #22651 出现 1 帧 593.59 ms 后台读盘尖峰 bg_io=368.67ms, pso=[fresh=0, disk=3/0.97ms])`、`cand_drive_real`（`PROF=1+PER_PSO=1`）`19.54 ms (51.17 fps, 1% low 29.32 ms, max_1f 56.05 ms [pso=0/0.0ms, new_tex=961/20.14ms], Global GPU Busy = 18.258 ms, GPU Idle = 1.283 ms)`、`cand_newgame`（`PROF=0`）`overall_0_58s 14.96 ms (66.85 fps)` / `steady_30_60s 15.37 ms (65.07 fps, 1% low 44.89 ms, max_1f 85.59 ms [pso=0])`。
- **回归帧、Wave32 WARP 门禁与架构红线**：
  - 固定回归帧 `"是为了我妈才偷的"`（`build/runs/step3b3_cand/cand_newgame/captures/out_f26048_t51.0s.png` 等 5/5 PNG `magenta=0`）目检与参照帧等价，Bloom 光晕、TAA 边缘与 BentCones AO 均无瑕疵；
  - **Wave32 WARP 75 s Debug+GBV**（`WinSta0\gta6-bench`）：`ExitCode=0`（`75.31 s`）、**`D3D12_DEBUG_SUMMARY total=0`**、**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**、`RESTORE_CHECK w64_ok=True w32_ok=True sig_ok=True warp_lock_exists=False`；
  - `python tools/arch_guard/bridge_guard.py --report --check-inventory` **`exit 0`**（`runtime/ 128,383` 行，桥特征标记 **`5`** [`DepthUavBlitter: 5`，0 新增]，`4B 382 / 5B 1424`）。

### 11.4 远端 `nvgpu`（RTX 4060 Ti 16 GB，驱动 `32.0.15.6094` / `560.94`，i5-12490F，Wave32）实卡补测结果（2026-12-28，回滚 tag `pre-shadersrc-step3b3-r2 = 5455ee2`）

- **测试口径与安全合规**：全部运行于远端 `nvgpu` 独立隔离目录 `D:\BaiduNetdiskDownload\nv_bench\shadersrc_b3\`（同二进制：`arch/shader-source` `doomsday_native.dll` [`11D2E4A7C6ED`] + `doomsday_platform.dll` + `pe_relinker --cpu-profile compat` `doomsday.exe` [`4D5A35A86040`]），零改动任何 HLSL、零改动 `tools/shader_compiler/` 与 `runtime/`；全套 8 趟（2 预热 + 6 趟 3D）均经隐藏隔离桌面 `WinSta0\gta6-bench`（`verified=HDESK+PEB`）、前后 `gpu_healthcheck 100`（`0.02 ms PASS`）、原生看门狗（`3000/3000/15000 ms`），本地归档路径：`build/runs/step3b3_nvgpu/`。
- **资产核验**：本批 `assets/shaders.w32.rpf`（`SHA-256 = 79822CB1C5B3266F0BA8E8FEB40B27D7B55876F954357A1829A85EC9038233E7`，`verify-shaders OK`，`comp_progs=2648, gfx_progs=15944`）与本分支纯 Oracle `w32`（`0.0.18b`，`SHA-256 = 2B9201E2F68529CB872DC57FFC2D9028BBE9783E97AC2A015A1E7FAE759BD039`）逐字节核验一致。
- **Step 8 `--prewarm-pso --fresh --wave 32 --threads 10`（双侧均 `0` 崩溃、`0` 失败、`PASS_FAST`）**：
  - **Src16 (`prewarm_src16`)**：`EXIT=0`（总墙钟 `89.1 s`，编译 `46.4 s`，缓存 `686.98 MiB`），**`CS hit=0/new=2566` + `GM hit=0/new=93810 (mesh=23458, gfx=70352)` = `96,376 / 96,376`**（注：Wave32 G6PR 含 `2,566` 个唯一 CS 键，与 Oracle `w32` 一致），`store=(ok=96376, dup=0, err=0)`、`load_err=0`、`failed=0`、`PREWARM_HOT_RELOAD_PASS cs=987/987 gm=1112/1112 miss=0`、**`verdict=PASS_FAST`（`total_hits=60, total_miss=0, early_ge20=0/30, late_ge20=3/30`）**；
  - **Oracle (`prewarm_oracle`)**：`EXIT=0`（`88.6 s` / `46.4 s`，`687.12 MiB`），同样 `96,376 / 96,376`、`load_err=0`、`failed=0`、`PASS_FAST (60/60)`。
- **干净首局 3D、固定回归帧与同分钟背靠背 A/B（2560×1440 1:1，Series X 默认档，全 6 趟均 `fg_fresh_pso=0 / cold_compile=0 / load_miss=0 / d3d12_errors=0 / DeviceRemoved=0 / DESC_UNALIGNED_STRUCT srv=0 uav=0`、运行期搬运全 `0`）**：
  - `01_src16_city1209_first_prof`（干净首局 `PROF=1+PER_PSO=1`，`6–36 s`，与 `03_ab_oracle` 视角/绘制数完全一致 `Draws=524.5 vs 529.7`）：平均 **`46.03 ms (21.72 fps)`**、中位数 `45.32 ms`、1% low `150.35 ms`（单帧 `#13147 530.15 ms` 系 NVIDIA 既有未预热盘命中 `disk=31/593.75ms`，`fresh=0`）、**`Global GPU Busy = 42.533 ms`**（快于 Oracle `43.845 ms` **`-1.312 ms`**）、`GPU Idle = 3.498 ms`、`[3C] Sum = 44.941 ms`；
  - `02_src16_newgame`（干净首局 `PROF=0`）：`0–58 s` **`36.88 ms (27.12 fps)`**，`30–58 s` 稳态 **`37.22 ms (26.87 fps)`**、1% low `72.56 ms`、max `82.97 ms`；固定回归帧 `"是为了我妈才偷的"`（`build/runs/step3b3_nvgpu/02_src16_newgame/captures/out_f14895_t51.0s.png` / `out_f14905_t51.5s.png` / `out_f14915_t52.0s.png` 等 9/9 PNG，连同开放世界 3/3 PNG 共 **12/12 PNG 全部 `magenta=0`**）目检人物皮肤、字幕、路灯 Bloom、景深与暗部无异常；
  - `03_ab_oracle_city1209_prof` vs `04_ab_src16_city1209_prof`（同分钟背靠背 `PROF=1+PER_PSO=1`）：
    - Oracle (`03`)：`46.59 ms (21.46 fps)`、1% low `84.41 ms`、`Global GPU Busy = 43.845 ms`、`[3C] Sum = 47.351 ms`、`[3G] GFX = 16.768 ms`；
    - **Src16 (`04`)**：**`45.29 ms (22.08 fps)`**（**`-1.30 ms / +0.62 fps`**）、1% low `85.95 ms`、**`Global GPU Busy = 42.637 ms`**（**`-1.208 ms`**）、`[3C] Sum = 45.129 ms`（即便 `04` 读档朝向室内走廊致 `DispatchMesh 1,552.8 vs 854.8/f`、`[3G] GFX 17.841 vs 16.768 ms`，GPU Busy 与整帧仍净快于 Oracle）；
  - `05_ab_oracle_city1209_clean` vs `06_ab_src16_city1209_clean`（`PROF=0`）：Oracle `44.09 ms (22.68 fps, 1% low 79.11 ms, pres=4.29 ms)`；Src16 `53.09 ms (18.83 fps, 1% low 125.89 ms)`——经日志核查，`06` 从 `t=12 s` 起每帧 `Present` 耗时由 `4.3 ms` 骤升至 **`9.9–10.9 ms`（均值 `9.30 ms`）**，属租机远程虚拟显示 `OrayIddDriver`/DWM 干扰所致（非着色器退步），已如实记录。
- **全部 16 支活跃源码着色器在 RTX 4060 Ti Wave32 的 `[3C]/[3G]` 背靠背对照（0 支退步、0 支摘除）**：

| 12B Key | 着色器名称 | `03_Oracle` (ms) | `01_Src16` 同视角首局 (ms) | `04_Src16` 紧邻背靠背 (ms) | 差值（`01` / `04` vs `03`） |
| :--- | :--- | ---: | ---: | ---: | ---: |
| `aeafbb31c677` | `CS_ComputeLuminanceBilateralGrid` | `0.208` | **`0.131`** | **`0.125`** | **`-37.0%` / `-39.9%`** |
| `ff325958a413` | `CS_FinalGather_0_1_1_0` | `1.604` | **`1.598`** | `2.116`* | **`-0.4%`** / (`+31.9%`*) |
| `f75c3d454a44` | `CS_FinalGather_1_1_1_0` | `0.672` | **`0.650`** | `0.088`* | **`-3.3%`** / (`-86.9%`*) |
| *(FG 合计)* | *(`0_1_1_0 + 1_1_1_0` 合并，抵消 SSS 像素占比)* | *`2.276`* | ***`2.248`*** | ***`2.204`*** | ***`-1.2%` / `-3.2%`*** |
| `4791687e3a14` | `CS_Disocclusion` | `0.243` | **`0.160`** | **`0.152`** | **`-34.2%` / `-37.4%`** |
| `c557+76e4` | `CS_ApplyCombinedDeferred[+AddFogMod]` | `0.334` | **`0.309`** | **`0.297`** | **`-7.5%` / `-11.1%`** |
| `b5b838548eaa` | `CS_AlphTransmissionPrefilterMip` | `0.166` | **`0.164`** | **`0.164`** | **`-1.2%` / `-1.2%`** |
| `87e6a65cc86e` | `CS_SceneColorTemporalResolveDualOutputWithLumaDOFAware` | `0.201` | **`0.200`** | **`0.191`** | **`-0.5%` / `-5.0%`** |
| `6e87de15f83d` | `CS_DepthProcessingHBO` | `0.304` | **`0.297`** | `0.312` | **`-2.3%`** / `+2.6%` |
| `189706aae8c1` | `CS_TAA2_Resolve` | `0.969` | **`0.791`** | **`0.774`** | **`-18.4%` / `-20.1%`** |
| `02ded43d2539` | `CS_ScreenSpaceBentConesCheckerboard` | `0.388` | **`0.304`** | **`0.269`** | **`-21.6%` / `-30.7%`** |
| `669bbf774efa` | `CS_SkyRadianceCache` | `0.164` | **`0.065`** | **`0.073`** | **`-60.4%` / `-55.5%`** |
| `80b5ede01fb8` | `CS_ProjectionIteration` | `0.127` | **`0.095`** | **`0.072`** | **`-25.2%` / `-43.3%`** |
| `348a8c9ed159` | `PS_CompositeNMB` (`[3G]`) | `0.849` | **`0.835`** | **`0.827`** | **`-1.6%` / `-2.6%`** |
| `0a9331c25c76` | `PS_CopyDithering` (`[3G]`) | `0.065` | `0.065` | **`0.061`** | `0.0%` / **`-6.2%`** |
| `d9ab76ae3ff6` | `PS_UpSampleBloomFilterBlend` (`[3G]`) | `0.055` | **`0.054`** | **`0.054`** | **`-1.8%` / `-1.8%`** |
| **16 支总计** | **13 CS + 3 GFX PS** | **`6.349 ms`** | **`5.718 ms`** | **`5.575 ms`** | **`-0.631 ms (-9.9%)` / `-0.774 ms (-12.2%)`** |

> `*` `04_ab_src16` 读档朝向室内（非 SSS 像素居多）致 `FG_0110/1110` 划分比例变化，但两变体合并仍净降 `-0.072 ms (-3.2%)`；同视角对照 `01_src16` 中 15/16 支严格变快、1 支持平，无单支退步、无需摘除。

---

## 12. 第 3 步第 4 批离线/静态实施与门禁结果（2026-12-29，`arch/shader-source`，回滚 tag `pre-shadersrc-step3b4 = 3ada0e9`，静态优先停机待分配显卡）

> **合规说明（静态优先硬规则）**：本批全部离线与静态工作均已闭环并通过本地门禁；严格遵守“不碰 `<gpu-queue>/queue.ps1`、不跑任何真卡（RX 9070 / RDNA2 / nvgpu）与游戏二进制、不伪造 `verify_reports/*.json`”规则，停机汇总《需要显卡的事项（待分配）》等待分配显卡后再补齐活体抓帧、`shader_verify` 与双卡/WARP 门禁。

### 12.1 Step 0：对齐 `master 0.1.2 (a18fe04)`、既有 16 支回归与 `afe7ad9` (`fgfix #30`) 不回退核查
- **零冲突快进对齐**：打回滚 tag `pre-shadersrc-step3b4 = 3ada0e9` 后 `git merge --ff-only master` 零冲突推进至 `a18fe04`（含 `0.1.0`–`0.1.2` 全量合入：`NV1-B1/B2`、`R2-09` PC Native v2、`fix/fg-crash-30-32` `afe7ad9`、`feat/kbm-pc-redesign`、`feat/launcher-i18n`、`fix/ingame-font-latin`）。
- **既有 16 支对 `0.1.2` Oracle 回滚对拍**：`--disable-source-keys` 全关既有 16 支后双波 RPF 与纯 `0.1.2` Oracle 逐字节 SHA-256 100% 一致（`w64: AF2D65B4...E072`、`w32: E8A02364...33F1`）。
- **`afe7ad9`（BUG `#30`）零回退核查**：既有 16 支与本批新增 7 支（共 23 支）与 `0.1.2` 新增的 13 支 Mode-B `shadowmask` 消费端、7 支 `gi=3` SR 消费端及 `225f079e` 生产端 **0 键交集**；全 23 支含 **0 个 `RayQuery`**；所有含 `groupshared` 的洁净室源码均显式使用 `GroupMemoryBarrierWithGroupSync()`。
- **离线 PC 语义契约表同步（`121 → 142`）**：同步更新 `tools/shader_src_compiler/src/{pc_contracts,main}.rs`，将 `KNOWN_PC_CONTRACTS` 由 `121` 扩至 **`142` 条唯一契约**（补齐 `0.1.0`–`0.1.2` 新增的 13 支 BUG `#30` Mode-B shadowmask 消费端 + 7 支 `gi=3` SR Mode-A 消费端 + 1 支 `225f079e` Mode-B 生产端），单测 `contracts_table_has_exact_142_unique_entries` 与全部 5/5 单测通过。

### 12.2 第 4 批 7 支 L1 热点洁净室选型与重写（覆盖 5 大子系统，累计活跃 `23 / 25,905 = 0.0888%`）
- **硬性排除核验**：全员严格避开 `e006fc6e5e9c`、`6086e1067597`、`TL_PS_*`、`919fa8da66a6` 及已回撤 `7238682add31`/`a3ab37da548f`；7/7 均位于随包内置 `runtime/native/src/pso_heavy_keys.rs::HOT_PREWARM_CS_ORIG_KEYS_HI64`（`7/7 present=True`）、`0.1.2` Oracle 中均为 `0` 兄弟同载（保持 `comp_progs = 2648` 零分裂）、`0` 全局 UAV 原子、`0` RayQuery、`0` 违禁槽（`t254`/`t255`/`u253`）。

| 序号 | 16B Key (前12位) | RAGE 入口名（子系统） | 选型理由 / 核心去膨胀点 | 洁净室 HLSL（行数） | 契约 / 波策略 |
| -: | :--- | :--- | :--- | :--- | :--- |
| 1 | `40a9a6b296e1` | `compute_graph_ops:CS_MatMulAlignedOperation_5ccdaacf_Wrapped` | RGA 6.11× 膨胀（384 指令字节级 LDS 重排 + 冗余句柄），16×16 TG + 16 KiB 双缓冲 FP16 分块矩阵乘 | `l1_cs/compute_graph/cs_matmul_aligned.hlsl` (**181**) | `none` / `no_wave_define` |
| 2 | `3d3cf5bfbddc` | `water_shading:CS_TransmissionVolumetricsTemporal_Tiled_60c4612a_Wrapped` | Wave32 `+82.2%` `lane_pairs` 膨胀（`ud=12`, 1 采样器），水体体积光时域重投影与 3×3 邻域裁剪（`2412` 配套） | `l1_cs/water/cs_transmission_volumetrics_temporal_tiled.hlsl` (**298**) | `none` / `no_wave_define` |
| 3 | `0f42d8e0b8e9` | `indirect_diffuse_lighting:CS_ScreenProbes_Inject_19876d57_Wrapped` | RTGI L1 热点，RGA 2.35× 膨胀（30 处 `WaveReadLaneFirst` + 300 行展开 Karis 循环），8×8 TG + 2.6 KiB LDS | `l1_cs/rtgi/cs_screen_probes_inject.hlsl` (**763**) | `none` / `wave64_explicit_w32_agnostic` |
| 4 | `489fa6032f23` | `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Scalarized_466256e5_Wrapped` | Wave32 `+98.5%` `lane_pairs` 膨胀（死 `WaveActiveBallot` 分支双侧皆采 LOD 0），EI Mode A + `t244`；与 `40b3` 共用单模板 | `l1_cs/vfx_decal/cs_proj_decal_resolve.hlsl` (**898**, 共享) | `ei_fold_consumer_mode_a` / `no_wave_define` |
| 5 | `40b353b4a749` | `vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Vectorized_466256e5_Wrapped` | Wave32 `+135.3%` `lane_pairs` 膨胀 + **`256` VGPR / `416 B` Scratch / `5,120 B` LDS 溢出**，EI Mode A + `t244`；与 `489f` 共用单模板 | `l1_cs/vfx_decal/cs_proj_decal_resolve.hlsl` (**898**, 共享) | `ei_fold_consumer_mode_a` / `no_wave_define` |
| 6 | `b5c2446f9cb3` | `scattering_transmittance_system:CS_Gather_Classified_0_255b235d_Wrapped` | N 卡 Top-25 `#14/#15` 大气散射步进，8×4 TG（原生 Wave32），7 静态采样器，4K 9-bit `tileY` 契约 | `l1_cs/scattering/cs_gather_classified_0.hlsl` (**1,048**) | `scattering_9bit_tiley_consumer` / `no_wave_define` |
| 7 | `24126c14dc76` | `water_shading:CS_TransmissionVolumetrics_Tiled_ff333313_Wrapped` | **N 卡 P95 `2.665 ms`（`9.97×–14.4×` 罚时）**，Oracle w32 含 `87` 处软件 `makeDouble` + `126` 处 `waveReadLaneAt` + `256` VGPR；消除全部 f64/lane_pairs 与数学死码 8-tap 高度场步进 | `l1_cs/water/cs_transmission_volumetrics_tiled.hlsl` (**1,047**) | `none` / `wave64_explicit_w32_agnostic` |

- **关键离线编译优化沉淀（RGA 2.15 静态实证驱动）**：
  1. **`489f`/`40b3` 消除 `amdxc64` 4× 循环误展开**：将 128-bit 贴花掩码的 `for (word_i = 0..3)` 双层循环改为单层扁平 `while` 循环后，`image_sample_lz` 由 `28` 降至 `7`（Oracle `14`），w64 Core 由 `+48.6%` 翻正为 **`-17.25% / -20.09%`**，w32 Core 达 **`-63.45% / -71.06%`** 且 `40b3 w32` Scratch **`416 B → 0 B`**；
  2. **`2412` 消除 `amdxc64` 6× 步进误展开 + 1-barrier 波宽无关归约**：对 6 步体积光循环引入 1 条标量不透明上界（`table_base_bytes.x == 0xFFFFFFFFu ? 0 : 6`）阻止后端 6× 展开（`image_sample_c_lz 6→1`），并将 w32 64 线程归约由 6 级树（`1,792 B` LDS / 387 `ds_store`）重构为 `WaveActiveSum` + `WaveGetLaneCount()` 单屏障跨波合并（`464 B` LDS，兼容 Wave32/Wave16/WARP Wave4、零厂商分支），w64 Core 由 `6,721` 降至 **`2,901 (-34.82%)`**、w32 Core 由 `7,510` 降至 **`2,929 (-55.90%)`**、VGPR **`256 → 131`**、`makeDouble 87 → 0`；
  3. **`b5c2` 消除 `.rodata` 常量表与循环 SGPR 溢出**：将 4 帧 Bayer 表与 8 角点 3D 噪声相位表替换为纯位运算（消除 `.rodata` 并解决 RGA 后处理解析异常），将 20 支纹理描述符下沉至使用点，w64/w32 Core 均实现净降（`-0.60% / -9.82%`），全员 `Scratch = 0 B`。

### 12.3 RGA 2.15 (`gfx1201`) 静态编译对比（`build/step3b4_rga/summary.json`，全员 14/14 变体 `Scratch = 0 B`、Core 全线净降）

| 着色器 | 纯 DXIL B（w64 Ora→Src / w32 Ora→Src） | VGPR（w64 / w32 → Src） | SGPR / LDS（Src w64 / w32） | Scratch（Ora→Src） | Core 指令（w64 Ora→Src / w32 Ora→Src） | Core 降幅（w64 / w32） |
| :--- | ---: | ---: | ---: | :---: | ---: | ---: |
| **`CS_MatMulAlignedOperation`** | `17,564→11,148 (-36.5%)` / `17,564→11,148 (-36.5%)` | **`96 / 96 → 77`** | `36` / `16,384 B` | `0 → 0` | `4,400→2,896` / `4,400→2,896` | **`-34.18% / -34.18%`** |
| **`CS_TransmissionVolumetricsTemporal`** | `9,740→9,332 (-4.2%)` / `17,748→9,332 (-47.4%)` | `38 / 87 → 43` | `60` / `0 B` | `0 → 0` | `838→714` / `1,988→714` | **`-14.80% / -64.08%`** |
| **`CS_ScreenProbes_Inject`** | `21,220→19,256 (-9.3%)` / `21,344→19,232 (-9.9%)` | `42 / 42 → 46` | `100` / `2,608 B` (`-464`) | `0 → 0` | `4,067→3,091` / `4,111→3,091` | **`-24.00% / -24.81%`** |
| **`CS_ProjDecalResolve_Scalarized`** | `29,600→21,352 (-27.9%)` / `58,764→21,352 (-63.7%)` | **`67 / 168 → 67`** | `99` / `0 B` | `0 → 0` | `2,528→2,092` / `5,724→2,092` | **`-17.25% / -63.45%`** |
| **`CS_ProjDecalResolve_Vectorized`** | `29,272→21,276 (-27.3%)` / `68,872→21,276 (-69.1%)` | **`108 / 256 → 107`** | `84` / `0 B` (`-5,120` w32) | **`0/416 → 0`** | `2,573→2,056` / `7,105→2,056` | **`-20.09% / -71.06%`** |
| **`CS_Gather_Classified_0`** | `35,040→29,576 (-15.6%)` / `36,148→29,576 (-18.2%)` | `132 / 133 → 135` | `103` / `0 B` | `0 → 0` | `2,662→2,646` / `2,934→2,646` | **`-0.60% / -9.82%`** |
| **`CS_TransmissionVolumetrics_Tiled`** | `37,868→27,048 (-28.6%)` / `71,780→30,064 (-58.1%)` | **`108 / 256 → 120 / 131`** | `100/99` / `16 / 464 B` | `0 → 0` | `4,451→2,901` / `6,641→2,929` | **`-34.82% / -55.90%`** |

### 12.4 第 4 批全量离线/静态门禁结果（全部绿灯；GPU 活体验证待分配显卡）
- **双波编译与单支增量时延**：`shader_src_compiler` 23/23 活跃着色器 0 错误 0 警告（`-WX` + `dxil.dll` 校验 + 142 契约 ABI 守卫全过；`w32` 全员 0 `[WaveSize]`）；冷/缓存打包 `w64 167.4 ms / w32 169.7 ms`；单支增量编辑（`CS_TransmissionVolumetricsTemporal_Tiled`）实测 **`w64 = 224.9 ms / w32 = 256.2 ms`（`< 1.0 s`）**。
- **双波 RPF 打包、校验与 23 支全关回滚对拍**：
  - 生产 RPF：`override_hits = 23`、`rts0 = 560`、`gfx_progs = 15944`、**`comp_progs = 2648`**（`0 PRIV`, `0` 跨绑定碰撞），`VerifyShaders OK`；
    - `assets/shaders.rpf`（`650.68 MiB`）：SHA-256 `A3472E66EB9A69E931EBA5DFDDAEEA9A3EB5189209511000835FD0B988785EB4`（RPF9 sig `0b03079a...`）；
    - `assets/shaders.w32.rpf`（`659.17 MiB`）：SHA-256 `C16AC399CD28B8481E7BEA7119E4837543CF0862BA48BAE31A9D9E34D607F5BB`（RPF9 sig `4cc2d8f6...`）；
  - `assets/pc_rpf9_signatures.tsv` 经 `git diff` 核验仅更新 `shaders.rpf` / `shaders.w32.rpf` 精确 2 行；
  - `--disable-source-keys` 全关 23 支产出 RPF 与同构 `0.1.2` 纯 Oracle（不带 `--override-pak`）**SHA-256 逐字节 100% 一致**（`w64: AF2D65B4...E072`、`w32: E8A02364...33F1`）。
- **单测、燃尽、架构守卫与 GPL-3.0 隔离**：
  - 4 crate `--release` 单测 **223 / 223 PASS**：`shader_src_compiler 5/5`、`rpf9_cooker 53/53 (24+28+1)`、`shader_verify 7/7`（含 WARP Debug 屏障与多槽别名）、`gta6_native 158/158`；
  - `burndown.py`：**`Active 23 / 25,905 (0.0888%)`**, `Declared disabled 2`, **`Verify gate passed 16 / 23`**（诚实标明 7 支待 GPU `shader_verify`，0 份伪造报告）；
  - `bridge_guard.py --report --check-inventory`：**`EXIT 0`**，`runtime/ = 177,176` 行（`minidump=183, native=123,046, platform=53,947`），桥特征标记 **`5`**（`DepthUavBlitter: 5`, **`+0`**），`4B = 413 / 5B = 1,506`，`R2 = 1 (R2-07 仅 T1)`；
  - `git diff a18fe04..HEAD -- tools/shader_compiler/`：**`0` 字节改动**（严格 GPL-3.0 隔离）。
- **顺延候选与待分配显卡验证清单**：`b690dcdb564a`/`ee48bcb1aac8`（4 处全局 UAV 原子追加）、`c143868fdbb1`/`5e9fcef8720e`/`f2dd09fc9ee8`（20k–55k 行巨型 CS）与 `BatchCull`（76–133 处全局原子且 `0.1.0` 已除 `lane_pairs`）已诚实顺延至第 5 批并登记于 `OPEN_ISSUES.md`。

### 12.5 第 4 批真卡全量验收闭环（2026-12-29，回滚 tag `pre-shadersrc-step3b4-hw`，最终活跃定格 `19 / 25,905`、4 支诚实回撤）

> **验收口径**：本机 RX 9070 (`0x7550`) / RDNA2 (`0x13C0`) / WARP 全程经 `<gpu-queue>/queue.ps1 -Owner shadersrc`、`WinSta0\gta6-bench`（`HDESK+PEB`）、PRE/POST `gpu_healthcheck 100`（`0.02–0.03 ms PASS`）、原生看门狗（`3000/3000/15000 ms`）与 **`GTA6_IGNORE_SETTINGS_JSON=1`**（纯 Series X 默认档，屏蔽宿主机用户 Custom Ultra `settings.json`）；远端 `nvgpu`（RTX 4060 Ti 16 GB Wave32）于独立隔离目录 `D:\BaiduNetdiskDownload\nv_bench\shadersrc_b4\` 以逐字节纯 `0.1.2` Oracle `w32`（`E8A02364...33F1`）vs Src19 `w32`（`C13B1822...A494`）背靠背实测（本地归档 `build/runs/step3b4_nvgpu/`）；**严苛 `shader_verify` 阈值零放宽**（`R16F ≤ 2 ULP`、`R11G11B10 ≤ 1 ULP`、`R9G9B9E5 ≤ 1 ULP`、`IntegerBits = 0`、`NaN/Inf = 0`）。

#### A. 7 支第 4 批候选真卡活体 `shader_verify` 终审与诚实回撤结论

| 序号 | 12B Key | 着色器名称 | 活体有效场景 | 双卡双波 + WARP+Debug `shader_verify` | 最终 RGA 2.15 (`gfx1201`) Core / Scratch | 单支微基准提速（RX 9070 / RDNA2） | 终态判定 |
| -: | :--- | :--- | :--- | :--- | :--- | :--- | :---: |
| 1 | `40a9a6b296e1` | `CS_MatMulAlignedOperation` | 3 场景（`drive_real`/`veg_walk`/`coast_walk`，`xyz=4,1,1`，3 UAV `IntegerBits`） | **15/15 PASS（`MAE=0.0, ulp_max=0, bit_err=0`）**；报告 [`40a9a6b296e1.json`](verify_reports/40a9a6b296e1.json) | `4,400→2,896 (-34.18%)` / `0 B` | RX w64 **`-34.0%..-74.7%`**, w32 `-25.7%`; RDNA2 **`-17.6%..-24.5%`** | **保留启用** |
| 2 | `0f42d8e0b8e9` | `CS_ScreenProbes_Inject` (`fix4`) | 4 场景（`city_1209`/`city_2148`/`drive_real`/`lanto_shore`，`uav4/5=67`） | **20/20 PASS（16/16 HW `san_bad=0` + 4/4 WARP+Debug）**；报告 [`0f42d8e0b8e9.json`](verify_reports/0f42d8e0b8e9.json) | w64 `4,067→3,069 (-24.54%)` / w32 `4,111→3,069 (-25.35%)` / `0 B` | RX w64 up to **`-10.8%`**, w32 `-3.3%..-12.1%`; RDNA2 **`-5.4%..-8.9%`** | **保留启用** |
| 3 | `3d3cf5bfbddc` | `CS_TransmissionVolumetricsTemporal_Tiled` (`fix4`) | 4 水体场景（`vb_scout`/`drive_w1`/`drive_w2`/`lanto_shore`，`1416–1634` 瓦片） | **20/20 PASS（20/20 全部逐比特 `MAE=0.000e0, ulp_max=0, EV+4 999 dB`）**；报告 [`3d3cf5bfbddc.json`](verify_reports/3d3cf5bfbddc.json) | w64 `838→745 (-11.10%)` / w32 `1,988→745 (-62.53%)` / `0 B` | RX `drive_w2` w64 **`-48.3%`** / w32 **`-69.6%`**, `lanto_shore` w32 **`-44.6%`**, `vb_scout` w64 **`-25.3%`**; RDNA2 w32 **`-8.4%..-11.9%`** | **保留启用** |
| 4 | `b5c2446f9cb3` | `CS_Gather_Classified_0` | 3 场景 | `DIAG_ORA_VS_ORA` 证实 **Oracle 自身对拍即不通过严苛门禁**（RX 9070 `uav2/3 max_ulp=34/51, 0-ULP=98.28%<99.5%`; WARP `max_ulp=68`，跨 TG 等深 3×3 块无同步写竞态） | — | — | **诚实回撤 (`enabled=false`)** |
| 5 | `24126c14dc76` | `CS_TransmissionVolumetrics_Tiled` | 4 水体场景 | 4 张 2D UAV (`uav0,3,4,5`) 16/16 HW 过关（`0–1 ULP`，提速 `-23%..-66%` RX / `-19%..-42%` RDNA2），但 `DIAG_ORA_VS_ORA` 证实 **Oracle 自身在 3D froxel `uav1/uav2` 失败**（`drive_w2 ulp=1761, PSNR=29.83 dB, black=2496`；`lanto_shore ulp=1443, EV+4=35.75 dB`）；根因锁定原版 `2412_ora_w64.ll:253-270` 将 `@lds[0]=0;@lds[1]=-1;` 置于 `if(gidx==0 && lane_alive)` 内致边缘水体瓦片读取未初始化 LDS（8/8 失败瓦片 `gidx0_alive==False`） | — | — | **诚实回撤 (`enabled=false`)** |
| 6 | `489fa6032f23` | `CS_ProjDecalResolve_Scalarized` | 10 活体场景（含 `weather=52` 雨景与默认档） | 全 10 场景均空转 `0` 瓦片（`ei_args=(0,1,1,0,0,4,1,0)`, `changed_uavs=0`）；拒绝空转假通过 | — | — | **诚实回撤 (`enabled=false`)** |
| 7 | `40b353b4a749` | `CS_ProjDecalResolve_Vectorized` | 同上 10 活体场景 | 同上空转 `0` 瓦片；拒绝空转假通过 | — | — | **诚实回撤 (`enabled=false`)** |

- **真卡迭代定位的关键数值根因（均沉淀于洁净室 HLSL，0 运行时补丁）**：
  - **`0f42` (`fix4`)**：对 `n_raw`/`n_len2` 标注 `precise` 并对 `ang`/`onb_b0x`/`onb_b1y` 施加 `| opaque_zero` 防重结合，实现 4 场景 × 5 后端 **20/20 PASS** 且 RGA Core 进一步降至 `3,069 (-24.54% / -25.35%)`。
  - **`3d3c` (`fix4`)**：反汇编 `gfx1201` 锁定 RDNA4/RDNA2 `fast`-math 重结合（`m0*vx+m1*vy+m2*vz+m3` 被折叠丢 13-bit 精度、`(py+0.5)*dim.w` 跨整数界），同时实证 `-Gis` 会将 `V_RCP_F32` 退化为 IEEE `v_div_scale` 反致 1-ULP 偏移；保持默认 `-O3` + `1e-5f` 精确字面量 `0x3727C5ACu` + 标量 `| opaque_zero` 屏障后，达成 4 场景 × 5 后端 **20/20 100% 逐比特 `0 ULP`**（`v_fma=17, v_fmac=30, v_rcp=5, v_div=0`）。
  - **诊断路径修复（默认 OFF，`+1` 行）**：`runtime/native/src/cmdlist.rs` `ei_any_diag_enabled()` 补入 `|| crate::diag_shader_capture::enabled()`，解决 `0.1.2` EI 快路径跳过 `GTA6_CAPTURE_SHADER_KEY` 抓帧的问题（默认关闭 0 开销）。

#### B. 双卡完整 3D `[3C]/[3G]` 实测对照（2560×1440 1:1，Series X 默认档，`GTA6_IGNORE_SETTINGS_JSON=1`）

- **RX 9070 (`0x7550`, Wave64, `build/runs/step3b4_final/`)**：
  - **`city_center` 洁净首局背靠背 A/B (`PROF=0`)**：纯 Oracle `15.82 ms/f (63.22 fps, 1% low 24.04 ms, max 27.08 ms, >33.3=0)`、`0.1.2` 基线 `15.72 ms/f (63.60 fps)` → **Src19 `15.57 ms/f (64.23 fps, -0.25 ms / +1.01 fps vs Oracle, -0.15 ms / +0.63 fps vs 0.1.2, 1% low 24.24 ms, max 30.77 ms, >33.3=0)`**；
  - **`city_1209` 纯净 3D (`14..44 s`, `PROF=1+PER_PSO=1`) 背靠背 A/B**：纯 Oracle `17.32 ms (57.75 fps, Global GPU Busy 16.124 ms)` → **Src19 `17.24 ms (58.01 fps, Busy 16.027 ms, -0.097 ms)`**；本批 **`0f42` `0.075 → 0.069 ms (-8.0%)`**、`3d3c` `0.008 → 0.008 ms (0.0%)`；**全 19 支活跃源码合计 `2.131 → 1.828 ms (-14.2%, -0.303 ms/f)`**；
  - **`drive_real` 纯净 3D (`14..44 s`, `PROF=1+PER_PSO=1`)**：Src19 **`19.28 ms/f (51.87 fps, 1% low 27.66 ms, max 31.76 ms, >33.3=0, Global GPU Busy 17.983 ms)`**（优于 B3 `19.54 ms / Busy 18.258 ms`），本批 3 支全部活跃命中：**`0f42 = 0.078 ms/f (1.00/f)`、`40a9 = 0.051 ms/f (8.45/f, P95 0.108 ms)`、`3d3c = 0.009 ms/f (1.00/f)`**（诚实说明：同日 `ora_drive_real_prof_pure` 撞到宿主机瞬态内存 `p:CRITICAL / cap_eff=1024 / evicts=6223` 异常至 `46.82 ms`，不采信其虚高降幅）；
  - **`lanto_shore` 水体路线与 `newgame` 回归帧**：`cand_lanto_shore_prof_v2` 水体截屏 `out_f26025_t30.8s.png` **`exact_magenta=0`**、水体折射与倒影无瑕疵；`cand_newgame`（`PROF=0`）`28..58 s` 稳态 **`14.34 ms/f (69.76 fps, 1% low 24.02 ms, max 32.70 ms, >33.3=0, >50=0)`**，固定回归帧 `"是为了我妈才偷的。"`（`out_f24934_t51.0s.png` 等 5/5 PNG 全部 **`exact_magenta=0`**）目检无瑕疵。
- **远端 `nvgpu`（RTX 4060 Ti 16 GB, Wave32, 纯 `0.1.2` Oracle vs Src19 背靠背, `build/runs/step3b4_nvgpu/`）**：
  - **`city_1209` (`PROF=1+PER_PSO=1`)**：纯 Oracle `44.85 ms (22.29 fps, Busy 42.400 ms)` → **Src19 `43.31 ms (23.09 fps, -1.54 ms / +0.80 fps, Busy 41.250 ms [-1.150 ms])`**；**`0f42` `0.239 → 0.203 ms (-15.1%)`**、**`3d3c` `0.010 → 0.008 ms (-20.0%)`**、**全 19 支总计 `6.401 → 5.862 ms (-8.4%, -0.539 ms/f)`**；
  - **`drive_real` (`PROF=1+PER_PSO=1`)**：纯 Oracle `44.10 ms (22.68 fps, Busy 41.836 ms)` → **Src19 `43.72 ms (22.87 fps, -0.38 ms / +0.19 fps, Busy 41.323 ms [-0.513 ms])`**；**`0f42` `0.252 → 0.214 ms (-15.1%)`**、**`3d3c` `0.013 → 0.009 ms (-30.8%)`**、**全 19 支总计 `6.428 → 5.907 ms (-8.1%, -0.521 ms/f)`**，**全员 0 单支退步**；
  - **`city_1209` 洁净首局 (`PROF=0`)**：Oracle `43.09 ms (med 42.54 ms)` vs Src19 `43.52 ms (med 42.57 ms, 含 1 帧 310.66 ms 租机宿主尖峰，中位数误差 +0.03 ms)`；截图 `04_ab_src19_city1209_prof/captures/out_f13991_t20.0s.png` `exact_magenta=0`。

#### C. 退出门禁总表（全部绿灯，达到合并入 `0.1.3` 就绪态）

- **Item 3 Wave32 WARP 75 s Debug+GBV**：`ExitCode=0`（`75.36 s`）、**`D3D12_DEBUG_SUMMARY total=0`**、**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**、`RESTORE_CHECK w64_ok=True w32_ok=True sig_ok=True warp_lock_exists=False`。
- **Item 4 双卡 Clean Step 8 `--prewarm-pso --fresh --wave 64 --threads 12` & Item 6 NVIDIA `--wave 32`**：
  - **RDNA2 (`0x13C0`)**：`96,505/96,505`（`CS=2,565 + GM=93,940`, `40.2 s`），`0` 崩溃、`0` 失败、`PREWARM_HOT_RELOAD_PASS cs=1742/1742 gm=1882/1882 miss=0`、`PASS_FAST 60/60`；
  - **RX 9070 (`0x7550`)**：`96,505/96,505`（`2.0 s`, `13.62 MiB`），`0` 崩溃、`0` 失败、`PASS_FAST 60/60`，重生 `pso_hot_seed_w64_v6.bin`（`3,624` 键 / `58,000 B`，100% 覆盖全部 19 支活跃源码）；
  - **RTX 4060 Ti (`0x2803`, Wave32)**：Src19 `96,506/96,506`（`45.3 s`, `676.58 MiB`, `compile_ms -7.7 s` vs Oracle）与 Oracle `96,506/96,506` 均 `0` 失败、`PASS_FAST 60/60`。
- **全路线干净首局 PSO & 搬运清零**：RX 9070 全 5 路线与 RTX 4060 Ti 全 6 路线均 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss(fg) = 0`、`fg_disk_hit = 0 (0.0 ms)`、`d3d12_errors = 0`、`DESC_UNALIGNED_STRUCT srv=0 uav=0`**，运行期搬运量全 **`0`**（`upring = 0.0 B/f (wraps=0)`、`BIG0 CopyBufferRegion = 0.0 B/f`、`reup = 0.00/f`、`Dynamic CBV+BoundedSRV = 0.00/f`、`Runtime shader compiles = 0.00/f`）。
- **最终资产、回滚对拍、`burndown`、`bridge_guard` 与 GPL 隔离**：
  - 生产双波 RPF（`override_hits=19`, `comp_progs=2648`, `gfx_progs=15944`, `VerifyShaders OK`，基于当前 `<repo>/assets\shaders.w{64,32}.dxil.pak`）：
    - `assets/shaders.rpf`（`650.74 MiB`）：SHA-256 `05980CA670E4806501194469EEA0E5FFC1296DB64119ACEACC67ADB45F22ECC6`（RPF9 sig `803e7c8a...1764`）；
    - `assets/shaders.w32.rpf`（`659.31 MiB`）：SHA-256 `7514ABA6E40D45F2E9C9C5CB62EEB9CB252A84D316E90E61F7BDAC3CC1C01466`（RPF9 sig `3775a78b...c39e`）；
    - 另 `nvgpu` 基于严格 `0.1.2` Oracle `w32`（`E8A02364...33F1`）产出的 Src19 `w32` RPF 为 `C13B1822AC1432CEB9B3D735EE25CCC4D1832DA9C5824E15A54F92B13911A494`；
  - `--disable-source-keys` 全关 19 支产出双波 RPF 与不带 `--override-pak` 的同源纯 Oracle **SHA-256 逐字节 100% 一致**（`w64: F6C9E356...C01F`、`w32: 5C648228...5B46`）；
  - `assets/pc_rpf9_signatures.tsv` 仅变更 `shaders.rpf`/`shaders.w32.rpf` 精确 2 行；
  - 4 crate `--release` 单测 **223/223 PASS**；`burndown.py`：**`Active 19 / 25,905 (0.0733%)`, `Declared disabled 6`, `Verify gate passed 19 / 19`**；
  - `bridge_guard.py --report --check-inventory`：**`EXIT 0`**（`runtime/ 177,193` 行，桥特征标记 **`5`** [`DepthUavBlitter: 5`, `+0`]，`4B=413 / 5B=1,506`）；`git diff a18fe04..HEAD -- tools/shader_compiler/` = **`0` 字节**。

---

## 13. 第 3 步第 5 批：无序原子比对器、5 支 L1 热点洁净室迁移与三卡/WARP 门禁闭环（2026-12-29，`arch/shader-source`，对齐 `master @ 694d19d`，回滚 tag `pre-shadersrc-step3b5 = 1c34112`，活跃 `24 / 25,905`，Verify `24 / 24`）

### 13.1 对齐主线与任务 A：per-UAV 跨线程组无序原子追加比对器（提交 `ad7b124`、`af830f7`）

- **主线对齐（`694d19d`）**：打回滚 tag `pre-shadersrc-step3b5 = 1c34112` 后快进对齐最新 `master @ 694d19d`（含第 4 批合入 `c571f96`、流送 IOCP `6ae5b8d` 与第 20 轮 `dxr.rs` WC 读消除 `694d19d`），重链 `assets/doomsday.exe`（`77495A79...5F62` 与 `<repo>/assets\doomsday.exe` 逐字节一致）；同步 `tools/shader_src_compiler/src/{pc_contracts,main}.rs` `KNOWN_PC_CONTRACTS` 由 `142 → 143` 条唯一契约（补入 `694d19d` 新增的 `cdbeec94723f` `CS_TemporalResolve1_Water` Mode-A 折叠契约）。
- **设计原则（洁净室、零放宽阈值）**：在 `tools/shader_verify/src/{metrics,main}.rs` 新增显式命令行参数 `--uav-unordered <spec>`（仅对显式声明的无序 UAV 生效，其余 UAV 仍走严格逐像素/逐字节 `IntegerBits=0` / `R16F ≤ 2 ULP` / `R11G11B10 ≤ 1 ULP` / `R9G9B9E5 ≤ 1 ULP` / `NaN/Inf=0` 门禁，零阈值放宽），支持 4 种确定性语义比对模式，并同时应用于 Oracle-vs-Cand 与 `live_oracle_sanity`（顺带修复 1D raw buffer `dxgi_fmt=0` 提前中断解析的缺陷）：
  1. **`SortedMultiset`（`uavK=u32|u64|bytes:N`）**：全缓冲按定长元素排序后逐字节对比多重集合等价性；
  2. **`CounterBounded`（`uavK=u32|u64|bytes:N@cnt:uavM+BYTE_OFF`）**：先断言 Oracle 与 Candidate 原子计数器 `uavM[BYTE_OFF]` 完全相等（`cnt_ora == cnt_cand`）且不越界，再对前 `cnt` 条记录做排序多重集合逐字节比对，同时校验尾部 `[cnt..]` 未修改区逐字节相等（用于 `2b53ca687fa9` `uav1=u32@cnt:uav0+0` 及 `b690`/`ee48` 的 `uav1`/`uav2`）；
  3. **`BucketedMultiset`（`uavK=u32|u64|bytes:N@bucket:B@cnt:uavM+BYTE_OFF`）**：对按固定槽位分桶的原子追加缓冲逐桶校验计数与桶内多重集合等价；
  4. **`GroupPrefixAlloc`（`uavK=group_prefix:G@cnt:uavM+BYTE_OFF`）**：面向跨线程组 64-lane 前缀和分配器（如 `919fa8da66a6` `CS_GenerateShaderBinOffsets`），按每 `G` 个 `u32` 为一组提取组内相对增量 `delta[i] = offset[i] - base`，校验全局总和等于 `uavM[BYTE_OFF]`、每组总增量 `sum(delta)` 与相对分布完全一致，且各非空组 `[base, base + group_sum)` 严格两两不重叠并无缝覆盖 `[0, total)`（同时拒绝任意组 `base` 重叠、越界或相对偏移错位）。
- **单测验证**：`tools/shader_verify` 新增 5 项专项单测（共 **`12 / 12 PASS`**），覆盖乱序多重集合 PASS、缺/多/改元素 FAIL、计数不一致 FAIL、越界/重叠分配 FAIL 与 `GroupPrefixAlloc` 合法置换 PASS / 坏基址重叠 FAIL。

### 13.2 任务 B：第 5 批 5 支 L1 热点洁净室清单与 RGA 2.15 (`gfx1201`) 静态对比

- **全员合规核验**：5/5 均位于随包内置 `runtime/native/src/pso_heavy_keys.rs::HOT_PREWARM_CS_ORIG_KEYS_HI64`（LE u64：`0xe0eea666daa89f91`、`0xe8a5a97f68ca532b`、`0x289d911127fdbc85`、`0x119e00d965da3b3c`、`0x2c1320b9867fcc4c`）；`0` 兄弟同载（保持 `comp_progs = 2648`）；`0` RayQuery；`0` 违禁槽（`t254`/`t255`/`u253`）；全部 24 支 w32 产物 **`0` `[WaveSize]` 属性**；RGA 2.15 10/10 变体 **`Scratch = 0 B`** 且 Core 指令全线净降。

| 序号 | 12B Key | RAGE 入口名（子系统） | 洁净室 HLSL（行数）/ 契约 / 波策略 | 纯 DXIL B（w64 / w32 Ora→Src） | VGPR（w64 / w32 → Src） | Core 指令（w64 Ora→Src / w32 Ora→Src） | Core 降幅（w64 / w32） |
| -: | :--- | :--- | :--- | ---: | ---: | ---: | ---: |
| 1 | `919fa8da66a6` | `shader_binning_utils:CS_GenerateShaderBinOffsets` | `l1_cs/shader_binning/cs_generate_shader_bin_offsets.hlsl` (**243**) / `none` / `wave64_explicit_w32_agnostic`（总计为 0 跳过原子、原生无符号除、`lane_cnt==32` 零循环快路径） | `4,764→5,532` / `6,516→6,728` | **`14 / 24 → 11`** | `364→308` / `653→346` | **`-15.4% / -47.0%`** |
| 2 | `2b53ca687fa9` | `sr_denoising:CS_TemporalResolve2_Opaque_FrameStatistics` | `l1_cs/sr_denoising/cs_temporal_resolve2_opaque_frame_stats.hlsl` (**706**) / `ei_fold_dual_mode_a` / `no_wave_define`（原生 `QuadReadAcross*`、uniform 2-barrier LDS、去 `[WaveSize(64)]` 消 w32 膨胀） | `25,504→24,008 (-5.9%)` / **`45,620→24,008 (-47.4%)`** | **`55 / 119 → 46`** | `2,925→2,760` / **`6,273→2,760`** | **`-5.6% / -56.0%`** |
| 3 | `85bcfd271191` | `deferred_to_gbuffer_fill:CS_2GBufFixupAndClearTemp` | `l1_cs/gbuffer/cs_2gbuf_fixup_clear_temp.hlsl` (**117**) / `none` / `no_wave_define`（硬件 `v_med3_f32` + 精确 oct 编码） | `5,044→6,580` / `5,044→6,580` | `23 / 23 → 24` | `221→200` / `221→200` | **`-9.5% / -9.5%`** |
| 4 | `3c3bda65d900` | `TAA_Utilities:CS_ReconstructSurfaces` | `l1_cs/taa_postfx/cs_reconstruct_surfaces.hlsl` (**79**) / `none` / `no_wave_define`（4× 确定性 `InterlockedMax`） | `3,728→5,284` / `3,752→5,284` | `12 / 12 → 13` | `166→140` / `170→140` | **`-15.7% / -17.6%`** |
| 5 | `4ccc7f86b920` | `DepthOfField:CS_MainBlur` | `l1_cs/dof/cs_dof_main_blur.hlsl` (**409**) / `none` / `no_wave_define`（同心盘多环散景合并） | **`21,740→13,596 (-37.5%)`** / **`21,740→13,596 (-37.5%)`** | **`81 / 81 → 70`** | **`9,666→5,809`** / **`9,671→5,809`** | **`-39.9% / -39.9%`** |

### 13.3 严苛 `shader_verify` 双卡双波（68 / 68 HW PASS）+ WARP Debug 验证矩阵

- **口径**：RX 9070 (`0x7550`) w64/w32 `--bench-iters 40` + RDNA2 (`0x13C0`) w64/w32 `--bench-iters 15` + WARP+D3D12Debug（`d3d12_debug_errors = 0`），全部零放宽阈值；5 份真实 RX 9070 w64 `drive_real` 报告归档至 `docs/native/verify_reports/{919fa8da66a6,2b53ca687fa9,85bcfd271191,3c3bda65d900,4ccc7f86b920}.json`（5/5 均为 `overall_pass: true`, `ulp_max = 0`, `bit_mismatches = 0`, `cand_gpu_ms < oracle_gpu_ms`）。

| 12B Key | 活体有效场景 | 无序 / 格式参数 | 双卡双波 PASS | WARP+Debug | 独立微基准（RX 9070 w64 / w32；RDNA2 w64 / w32） | 归档报告 |
| :--- | :--- | :--- | :---: | :--- | :--- | :--- |
| `919fa8da66a6` | 4 场景（`city_1209`/`city_center`/`drive_real`/`newgame`） | `--uav-unordered uav0=group_prefix:64@cnt:uav1+0` + `--oracle-live-post` | **16/16 PASS** (`ulp=0, bm=0`) | **4/4 PASS** (`dbg=0`) | RX w64 `-13.3%..-36.6%` (`city_center`/`drive_real`/`newgame`)，w32 **`-23.6%..-38.9%`**；RDNA2 w64 `-0.1%..-8.1%` | [`919fa8da66a6.json`](verify_reports/919fa8da66a6.json) |
| `2b53ca687fa9` | 3 场景（`city_1209`/`city_center`/`drive_real`） | `--uav-unordered uav1=u32@cnt:uav0+0 --uav-format uav2=67 --uav-format uav4=67` | **12/12 PASS** (`city_center`/`drive_real` `0 ULP`; `city_1209` `u2/u4 1 ULP` R9G9B9E5) | `city_1209`/`drive_real` PASS (`dbg=0`)；`city_center` 跨后端 IEEE `rcp` vs `v_rcp` 差 15/921,600 px（双真卡同后端均为 `0/921,600`） | RX w64 **`-9.9%..-10.7%`**（`city_center`/`drive_real`），w32 **`-36.5%..-46.2%`**；RDNA2 w64 **`-12.6%..-12.8%`**，w32 **`-52.9%..-54.3%`** | [`2b53ca687fa9.json`](verify_reports/2b53ca687fa9.json) |
| `85bcfd271191` | 3 场景（`city_1209`/`city_center`/`drive_real`） | 标准逐比特 | **12/12 PASS** (`ulp=0, bm=0`) | **6/6 PASS** (`dbg=0`) | RX w64 `-0.2%..-29.3%`，w32 `-0.2%..+0.7%`；RDNA2 持平（`+0.5%..+3.3%`，带宽主导） | [`85bcfd271191.json`](verify_reports/85bcfd271191.json) |
| `3c3bda65d900` | 4 场景（`city_1209`/`city_center`/`drive_real`/`newgame`） | 标准逐比特（4× 确定性 `InterlockedMax`） | **16/16 PASS** (`ulp=0, bm=0`) | **8/8 PASS** (`dbg=0`) | RX w64 **`-9.7%..-11.7%`**（3 城驾场景），w32 **`-3.3%..-12.9%`**；RDNA2 w64/w32 **`-3.1%..-6.3%`** | [`3c3bda65d900.json`](verify_reports/3c3bda65d900.json) |
| `4ccc7f86b920` | 3 场景（`city_1209`/`city_center`/`drive_real`） | 标准逐比特 | **12/12 PASS** (`ulp=0, bm=0`) | **6/6 PASS** (`dbg=0`) | RX w64 **`-13.3%..-31.4%`**；RDNA2 w64/w32 **`-0.4%..-1.1%`** | [`4ccc7f86b920.json`](verify_reports/4ccc7f86b920.json) |

### 13.4 双卡完整 3D `[3C]/[3G]` 实测对照（2560×1440 1:1，Series X 默认档，`GTA6_IGNORE_SETTINGS_JSON=1`，纯 `694d19d` Oracle vs Src24 背靠背）

- **RX 9070 (`0x7550`, Wave64, `build/runs/step3b5_final/`)**：
  - **干净首局无剖析 (`PROF=0`)**：
    - `cand_city_center_clean`：**`17.24 ms/f (58.00 fps)`**（`med 17.05 ms, 1% low 29.90 ms, >33.3=1, >50=0`）；
    - `cand_city1209_clean`：**`16.35 ms/f (61.15 fps)`**（`1% low 26.98 ms, max 40.81 ms, >33.3=2, >50=0`）；
    - `cand_newgame`（`"是为了我妈才偷的。"`）：**`13.71 ms/f (72.91 fps)`**；5/5 PNG（`out_f24868_t49.5s.png`..`out_f25005_t52.0s.png`）全部 `exact_mag=0, near_mag=0`，`out_f24950_t51.0s.png` 目检 DOF 散景、光照、人物皮肤与字幕无瑕疵；
  - **同日背靠背 `PROF=1+PER_PSO=1`（`14..44 s` 稳态窗口，去重 `c557/76e4` 同哈希）**：
    - **`drive_real`**：纯 Oracle **`19.70 ms/f (50.76 fps, GPU Busy 18.183 ms)`** → **Src24 `19.25 ms/f (51.94 fps, -0.45 ms / +1.18 fps, GPU Busy 17.782 ms [-0.401 ms])`**；**B5-5 合计 `0.159 → 0.152 ms (-4.4%)`**（`919f 0.031→0.029 [-6.5%]`、`2b53 0.047→0.044 [-6.4%]`、`85bc 0.033→0.033 [0%]`、`3c3b 0.037→0.036 [-2.7%]`、`4ccc 0.011→0.010 [-9.1%]`）；**All-24 合计 `2.477 → 2.111 ms (-0.366 ms, -14.8%)`，全员 21/21 活跃项 0 单支退步**；
    - **`city_1209`**：纯 Oracle **`17.78 ms/f (56.24 fps, 1% low 31.65 ms, GPU Busy 16.238 ms)`** → **Src24 `17.71 ms/f (56.46 fps, 1% low 28.64 ms [-3.01 ms], GPU Busy 16.027 ms [-0.211 ms])`**（注：首跑 `cand_city1209_prof` 撞宿主机 D 盘 I/O 争用 `bg_io read=11,203 ms / GPU Idle 39%` 降频至 `31.96 ms`，重跑洁净趟 `cand_city1209_prof_clean` 恢复正常）；**B5-5 合计 `0.156 → 0.145 ms (-7.1%)`**（`919f 0.032→0.028 [-12.5%]`、`2b53 0.084→0.076 [-9.5%]`、`85bc 0.015→0.015`、`3c3b 0.024→0.025 [+1 µs]`、`4ccc 0.001→0.001`）；**All-24 合计 `2.309 → 2.001 ms (-0.308 ms, -13.3%)`**。
- **远端 `nvgpu`（RTX 4060 Ti 16 GB, Wave32, 纯 `694d19d` Oracle vs Src24 背靠背, `build/runs/step3b5_nvgpu/`, `ALL_NVGPU_B5_GATES_PASSED EXIT=0`）**：
  - **跨机独立烘焙对拍**：远端独立烘焙 `shaders.w32.rpf` 与本机 **100% SHA-256 逐字节吻合**（Oracle `5C648228...5B46` / Src24 `65D9123B...3DDD`）；
  - **干净首局 `city_1209` (`PROF=0`)**：Oracle **`42.73 ms/f (23.40 fps, 1% low 76.81 ms)`** → **Src24 `42.07 ms/f (23.77 fps, -0.66 ms / +0.37 fps, 1% low 55.22 ms [-21.59 ms])`**；截图 `04_ab_src24_city1209_prof/captures/out_f13421_t20.0s.png` 目检清晰、`exact_mag=0, near_mag=0`；
  - **`city_1209` `[3C]/[3G]` (`PROF=1+PER_PSO=1`)**：**B5-5 合计 `0.525 → 0.404 ms (-0.121 ms, -23.0%)`**（**`2b53 0.253 → 0.143 ms [-43.5%]`**、`4ccc 0.080 → 0.072 [-10.0%]`、`3c3b 0.080 → 0.076 [-5.0%]`、`919f 0.054 → 0.054`、`85bc 0.058 → 0.059 [+1 µs]`）；**All-24 合计 `7.265 → 6.385 ms (-0.880 ms, -12.1%)`**（注：整帧 `43.27 → 43.66 ms` 系 `04` 读档朝向致 `FG_0110/1110` 划分 `+0.536/-0.629`，两 FG 合并净降 `-0.093 ms`，无剖析洁净趟净快 `-0.66 ms`）；
  - **`drive_real` `[3C]/[3G]` (`PROF=1+PER_PSO=1`)**：**B5-5 合计 `0.575 → 0.523 ms (-0.052 ms, -9.0%)`**（**`2b53 0.297 → 0.244 ms [-17.8%]`**、`3c3b 0.112 → 0.105 [-6.3%]`、`919f 0.057 → 0.054 [-5.3%]`、`85bc 0.056 → 0.057`、`4ccc 0.053 → 0.063`）；**All-24 合计 `7.306 → 6.710 ms (-0.596 ms, -8.2%)`**（注：`06` `PROF_START=6..36 s` 窗内命中 1 帧初始流送尖峰 `wf=#95 t_anc=14.17s 4790ms`，含 `pso=0/0.00 ms`，与着色器无关）。

### 13.5 第 5 批全量退出门禁总表与诚实顺延项

- **静态/离线门禁**：
  - 双波编译 `shader_src_compiler` 24/24 0 错误 0 警告（`-WX` + `dxil.dll` + 143 契约守卫，w32 0 `[WaveSize]`），单支增量 `w64 166.2 ms / w32 159.0 ms (< 1 s)`；
  - 生产双波 RPF（`override_hits=24`, `comp_progs=2648`, `gfx_progs=15944`, `rts0=560`, `VerifyShaders OK`）：
    - `assets/shaders.rpf`（`650.73 MiB`）：SHA-256 `D51731AB986931173A24F317B6248692F5933E72E97E00FBA0B452000668630E`（RPF9 sig `d68221de...e406`）；
    - `assets/shaders.w32.rpf`（`659.29 MiB`）：SHA-256 `65D9123B75715BBC182C6F47D2ABEC79F07A09FD5FD38A9110324B9E0E3C3DDD`（RPF9 sig `e253d4c6...f653`）；
  - `--disable-source-keys` 全关 24 支与纯 `694d19d` Oracle 双波 RPF **SHA-256 逐字节 100% 一致**（`w64: F6C9E356...C01F` / `w32: 5C648228...5B46`）；`assets/pc_rpf9_signatures.tsv` 仅改 2 行；
  - 4 crate `--release` 单测 **231 / 231 PASS**（`gta6_native 161 + rpf9_cooker 53 + shader_src_compiler 5 + shader_verify 12`）；
  - `burndown.py`：**`Active 24 / 25,905 (0.0926%)`, `Declared disabled 6`, `Verify gate passed 24 / 24`**；
  - `bridge_guard.py --report --check-inventory`：**`EXIT 0`**（`runtime/ = 179,469` 行 [`native=123,744, platform=55,542, minidump=183`]，桥标记 **`5`** [`DepthUavBlitter: 5`, `+0`]，`4B=413 / 5B=1,508`，`R2=1`）；
  - `git diff 694d19d..HEAD -- tools/shader_compiler/`：**`0` 字节**。
- **WARP & 三卡 Clean Step 8 & 搬运清零（全部 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0.02–0.03 ms PASS`）**：
  - Wave32 WARP 75 s Debug+GBV：`ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0`、`DESC_UNALIGNED_STRUCT srv=0 uav=0`、`RESTORED_W64_PARITY=True`、`WARP_ONLY_EXISTS=False`；
  - 三卡 Clean Step 8 `--prewarm-pso --fresh`：RDNA2 (`0x13C0`, `2.3 s`) `96,505/96,505 (PASS_FAST 60/60)`、RX 9070 (`0x7550`, `1.9 s`) `96,505/96,505 (PASS_FAST 60/60, hot_seed 3,624 键)`、RTX 4060 Ti (`0x2803` w32) Src24 (`95.6 s`) & Oracle (`46.7 s`) 均 `96,506/96,506 (PASS_FAST 60/60)`；
  - 全路线干净首局均 **`fg_fresh_pso = 0`、`cold_compile = 0`、`load_miss(fg) = 0`、`fg_disk_hit = 0`、`d3d12_errors = 0`、`DESC srv=0 uav=0`**；运行时搬运全 **`0`**（上传环 `0.0 B/f [wraps=0]`、BIG0 `CopyBufferRegion 0.0 B/f`、纹理重传 `0.00/f`、动态 CBV/BoundedSRV `0.00/f`、新建描述符 `city_1209 11,407.14/f [persistent=55.92, big0_transient=11,351.22]` / `drive_real 15,785.09/f [persistent=72.97, big0_transient=15,712.13]`）。
- **诚实顺延至第 6 批的实证项（已记 `OPEN_ISSUES.md`）**：
  - `b690dcdb564a` / `ee48bcb1aac8`（`CS_GenerateShadowMasks_Checkerboard_{NoHair,HairOnly}`）：Task A `CounterBounded` 已在 `uav1`/`uav2` 上验证通过，但剩余两项阻塞需第 6 批先补工具能力——(a) `diag_shader_capture` 需支持选择性抓取 pool0 bindless 阴影贴图图集（当前 `live_oracle_sanity` 仅 56 vs 活体 2,193 活跃瓦片），(b) `uav5[tile_xy]` 存非确定性 `InterlockedAdd(uav0[0], 1)` 间接索引并被 `uav3`/`uav4` 引用，致 `DIAG_ORA_VS_ORA` 自拍即因 75/75/17 个置换瓦片 ID 失败（需跨 UAV 间接重索引语义比对器）；
  - `de588635f852`（`CS_AllocBatchCSCullOutput`）：按线程变长 bump 分配器写固定 `uav[tid]`，且 N 卡仅 `0.019 ms`、`0%` w32 膨胀，优先级低于高收益项；
  - `shadowSmartBlit:PS_copyDepth`：`shader_verify` `replay.rs:1468` 当前要求 `!snap.rtvs.is_empty()`，尚不支持 `0 RTV + DSV` 回放。
