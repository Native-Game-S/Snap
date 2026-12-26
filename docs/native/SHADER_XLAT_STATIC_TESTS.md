# 着色器离线转换：静态测试基线、效率指标与实验记录（不跑实机）

- **指标行：帧耗时本轮未测（静态任务）。** 本轮不跑实机、不跑 WARP、不碰游戏运行、不做 PSO/像素对比；真卡验证全部交给反重力。
- 工作树：`<repo>-shaderxlat`，分支 `perf/shader-translation`。
- 起点：`2c5aa75`（转换器源码未改）；本文件所述基线在测试工具提交 `a10928d` 上采集。
- 本轮只改离线转换器与测试工具；未改运行时、未改 pack 格式、未加按哈希特判。

## 1. 测试怎么写、怎么跑

### 1.1 固定 shader 集合

固定集合文件：`tools/bench/xlat_static_keys.txt`（486 个 key），选择规则（排序去重）：

1. `docs/native/SHADER_ISA_EFFICIENCY_GAP.md` 第 0 节的 12 个热点 key；
2. `build/all_scope_keys.txt` 的 73 个范围 primary/companion key；
3. `tools/shader_compiler/src/main.rs` 的 7 个 `BUILTIN_FOLD_1D_X4_KEYS`；
4. 25,899 个可转换 key 按升序每 64 个取 1 个（405 个）。

覆盖 36 VS、193 PS、86 CS、169 MS、2 GS；共 486 个（占全量 1.88%）。全量 25,899 个仍用于最终静态计数/耗时/产物大小验证。

### 1.2 测试记录与判定

`tools/shader_compiler` 新增 `--manifest-out <tsv>`，每个 shader 输出一行：

- `dxil_len`、`payload_len`：最终 DXIL 容器字节数与序列化 host-shader payload 字节数；
- `dxil_blake3`、`payload_blake3`：最终 DXIL 与完整 payload 的 BLAKE3（任何位变化都会改变）；
- 现有 `emit::bitcode::census` 的 26 列静态计数：`total`（DXIL/IR 指令总数）、`arith`、`math_call`、`bitcast`、`cast`、`select`、`guard_select`、`phi`、`extract`、load/store、`atomic`、`handle`、`annotate`、`barrier`、`wave_op`、`gep`、`clamp`、`loop_counter`、`blocks` 等。

测试脚本：`tools/bench/run_xlat_static_test.ps1`。它调用离线转换器只编固定集合，生成实际 manifest，与 `tools/bench/xlat_static_baseline_w64.tsv` 逐字节比较；任何哈希/长度/计数变化即失败并打印首个差异。

```powershell
cd <repo>-shaderxlat
powershell -NoProfile -ExecutionPolicy Bypass -File tools/bench/run_xlat_static_test.ps1 -NoBuild
```

有意优化后，先人工核对差异，再用 `-Generate` 更新 golden baseline：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools/bench/run_xlat_static_test.ps1 -Generate -NoBuild
```

当前保留优化后，golden baseline 对应 486 shader、`1,419,416` 条 DXIL/IR 指令，manifest SHA-256 `0f4eadf6a8ef549fc21567ef57f70d01161db68ed45dd1afdf3dac591910d857`。

### 1.3 全量 manifest、耗时、产物大小与 12 热点 RGA

全量命令（`--threads 8`，`--host-max-wave 64`，带 `dxil.dll` 校验）：

```powershell
target/release/shader_compiler.exe `
  --shaders-rpf <xbox-1.0.2.1-original-dir>/shaders.rpf `
  --exe <xbox-1.0.2.1-original-dir>/game_scarlett_master.exe `
  --out build/xlat_full_w64.pak --host-max-wave 64 --threads 8 `
  --dxil-dll 'C:/Program Files (x86)/Windows Kits/10/bin/10.0.26100.0/x64/dxil.dll' `
  --manifest-out build/xlat_full_w64.tsv
```

- 耗时取同一构建、同一机器 2 次运行的编译阶段耗时与进程 wall 时间；不做跑测矩阵。
- 12 热点 RGA 用 `build/prep_gap_rga.py` 同款流程从对应 pak 抽 12 个 DXIL，经 `tools/bench/hidden_desktop.ps1` 在 `WinSta0\gta6-bench` 用 RGA 2.15 `gfx1201` 编译；每次先跑 `gpu_healthcheck.exe 100`。全量编包与 RGA 均经 `<gpu-queue>/queue.ps1`，owner=`shaderxlat-static`，单次 <30 分钟。

## 2. 基线数字（提交 `a10928d`，转换器源码与 `2c5aa75` 相同）

### 2.1 全量 25,899

| 指标 | 第 1 次 | 第 2 次 | 采用/说明 |
|---|---:|---:|---|
| 编译阶段 | 107.25 s | 100.13 s | 平均 103.69 s；单 shader 平均 4.00 ms |
| 进程 wall | 108.842 s | 101.580 s | 两次 |
| 编译产出 | 25,899/25,899 Compiled+Validated，0 TranslateErr，0 ValidateErr | 同左 | 两次一致 |
| DXIL/IR 指令总数（census total） | 73,083,712 | 73,083,712 | 确定性一致 |
| 最终 DXIL 字节数 | 728,117,143 | 728,117,143 | 确定性一致 |
| payload 字节数 | 729,619,547 | 729,619,547 | 确定性一致 |
| pak 大小 | 733,071,529 | 733,071,529 | 699.1 MB；SHA-256 `8BC55ED1...03B1D2` |
| manifest SHA-256 | `562ccca8...6ad77d` | `562ccca8...6ad77d` | 两次逐字节一致 |

关键 census 基线：`bitcast=9,422,475`、`phi=3,623,219`、`select=6,475,255`、`guard_select=634,193`。

### 2.2 固定 486 集合

| 指标 | 基线（`a10928d`） |
|---|---:|
| shader 数 | 486 |
| DXIL/IR 指令总数 | 1,470,212 |
| 最终 DXIL 字节数 | 14,503,064 |
| payload 字节数 | 14,531,932 |
| manifest SHA-256 | `86b28f6d...67b198` |
| 编译阶段 | 5.42 s（生成基线那次；验证运行 6.788 s） |

### 2.3 12 热点 RGA 基线（`SHADER_ISA_EFFICIENCY_GAP.md` 第 0 节）

12 个合计：`core=120,076`、`total=138,699`、`VGPR=1,069`、`SGPR=947`、`occupancy=981.25`（12 个百分比之和）、`scratch 指令=2,450`。

| id | VGPR | occ% | core | scratch |
|---|---:|---:|---:|---:|
| cs_521283e5 | 256 | 31.25 | 85,397 | 2,450 |
| cs_ff325958 | 69 | 100.00 | 2,921 | 0 |
| cs_a2f46f58 | 161 | 56.25 | 4,328 | 0 |
| cs_189706aa | 89 | 100.00 | 1,514 | 0 |
| cs_e006fc6e | 84 | 56.25 | 4,233 | 0 |
| cs_a3ab37da | 72 | 100.00 | 1,839 | 0 |
| cs_ba0115a0 | 81 | 100.00 | 2,585 | 0 |
| cs_f75c3d45 | 76 | 100.00 | 3,754 | 0 |
| ps_348a8c9e | 41 | 100.00 | 1,394 | 0 |
| ps_4379a229 | 12 | 100.00 | 109 | 0 |
| ps_0a9331c2 | 8 | 100.00 | 73 | 0 |
| ps_ae97ca4d | 120 | 37.50 | 11,929 | 0 |

RGA 统计口径同 `SHADER_ISA_EFFICIENCY_GAP.md`：`s_code_end` 截断，core = total - `s_delay_alu` - `s_wait_alu`；occupancy 按 RDNA4 W32 gran=24/total=1536、W64 gran=12/total=768，CS 再取 workgroup/LDS 限制。

## 3. 实验表



| 实验 | 改动位置 | 语义不变依据 | 改前 -> 改后 | 提升 | 结论 |
|---|---|---|---|---|---|
| N1 复核 | 不实现 | 修正 .ll 解析：DXC -dumpbin 的块标签是 ; <label>:N，旧扫描把整个函数当 entry 块才得到 1,825 条同块重复；正确解析后 12 热点同块纯标量重复=0、同块 dx.op 重复=0。现有 REUSE 已按 Key 做支配树内纯指令 CSE。 | - | 0 | 前提证伪 |
| E1 空边块折叠后重跑合并 | opt.rs::optimise 外层循环至 fold_empty_edges 不再改变 CFG（上限 8 轮） | 重复原有无副作用 pass，不新增变换 | 486：1,470,212 -> 1,470,120（-92，-0.0063%）；11 shader 变化、0 增加；未跑全量/RGA | <0.1% | 撤回 |
| E2 纯表达式提升到最近公共支配块 | opt.rs 新增 hoist_pure：同 Key 纯表达式在兄弟块重复且操作数支配 LCA 时上提到 LCA；排除除/模/变量移位/可能 poison 转换/call/load | 同一纯指令、同一 SSA 操作数；不重结合、不改 fast-math/NaN/舍入/位宽、不跨副作用 | 486：1,470,212 -> 1,454,506（-15,706，-1.068%）；全量：73,083,712 -> 72,380,339（-703,373，-0.9624%），pak 733,071,529 -> 729,730,913；12 热点 RGA core 120,076 -> 128,195（+8,119，+6.762%），cs_521283e5 +8,484、ps_ae97ca4d VGPR 120->144 / occ 37.5->31.25 | 静态降但 RGA 回退 | 撤回 |
| E3/E3final 浮点穿过 phi/select 去掉成对 bitcast | opt.rs 新增 float_join_candidate / float_input / materialize_float_input / float_through_phi_select，在 REUSE 时执行；仅处理未打 tag 的 i32 phi/select，要求所有输入均为 bitcast float->i32（或同 bit 的 32 位常量/undef），且所有使用均为 bitcast i32->float | bitcast 是逐位双射；phi/select 整值选取；不改任何算术、NaN payload、+/-0、舍入；不跨内存副作用；保留 Tag::Guard 的 select 不动；有非 bitcast 使用即拒绝。新增 3 个单测；随机程序语义测试通过 | 486：1,470,212 -> 1,419,416（-50,796，-3.455%）；全量：73,083,712 -> 70,463,934（-2,619,778，-3.5846%），DXIL 字节 728,117,143 -> 716,593,951（-11,523,192，-1.5826%），pak 733,071,529 -> 721,550,021（-11,521,508，-1.5717%）；21,095 shader 减少、0 增加；guard_select 合计 634,193 不变；全量 25,899/25,899 校验通过；12 热点 RGA core 120,076 -> 119,923（-153，-0.127%），VGPR/SGPR/occ 不变，scratch 2,450->2,414（-36） | 保留 | 保留 |

### 3.1 E3 全量确定性、耗时与产物

- 两次全量运行输出逐字节一致：manifest SHA-256 e34c63df...48693ec，pak SHA-256 DC17FA768B50002FD24EC5AD24008DC7F00240C2870C715D2C2E504DB981B959。
- 全量 2 次编译阶段：113.60 s / 112.98 s（wall 115.072 s / 114.524 s），单 shader 平均约 4.37 ms；基线同口径 107.25 / 100.13 s（平均 4.00 ms）。转换器耗时本轮未取得提升（全量约 +9%，机器波动明显；固定 486 集合本次验证 4.80 s，反而低于基线验证 6.79 s）。本轮保留依据是确定性静态输出与 RGA 指标，不宣称转换器耗时提升。
- 全量 census 只有 bitcast 变化：9,422,475 -> 6,802,697（-2,619,778）；phi、select、guard_select 计数不变，说明只是类型/位转换消除，没有改动 phi/select/守卫数量。

### 3.2 E3 12 热点 RGA 明细（基线 -> 保留后）

| id | VGPR | occ% | core 基线 -> 保留后 | core delta | scratch 基线->保留后 |
|---|---:|---:|---:|---:|---|
| cs_521283e5 | 256->256 | 31.25->31.25 | 85,397 -> 85,243 | -154 | 2,450->2,414 |
| cs_ff325958 | 69->69 | 100.0->100.0 | 2,921 -> 2,921 | 0 | 0->0 |
| cs_a2f46f58 | 161->161 | 56.25->56.25 | 4,328 -> 4,328 | 0 | 0->0 |
| cs_189706aa | 89->89 | 100.0->100.0 | 1,514 -> 1,514 | 0 | 0->0 |
| cs_e006fc6e | 84->84 | 56.25->56.25 | 4,233 -> 4,233 | 0 | 0->0 |
| cs_a3ab37da | 72->72 | 100.0->100.0 | 1,839 -> 1,839 | 0 | 0->0 |
| cs_ba0115a0 | 81->81 | 100.0->100.0 | 2,585 -> 2,586 | +1 | 0->0 |
| cs_f75c3d45 | 76->76 | 100.0->100.0 | 3,754 -> 3,754 | 0 | 0->0 |
| ps_348a8c9e | 41->41 | 100.0->100.0 | 1,394 -> 1,394 | 0 | 0->0 |
| ps_4379a229 | 12->12 | 100.0->100.0 | 109 -> 109 | 0 | 0->0 |
| ps_0a9331c2 | 8->8 | 100.0->100.0 | 73 -> 73 | 0 | 0->0 |
| ps_ae97ca4d | 120->120 | 37.5->37.5 | 11,929 -> 11,929 | 0 | 0->0 |
| 合计 | 1,069->1,069 | 981.25->981.25 | 120,076 -> 119,923 | -153（-0.127%） | 2,450->2,414 |

驱动已经把 10/12 热点的 bitcast 折叠成无指令；只有 cs_521283e5 在寄存器分配/scratch 上有小幅可量化变化。因此真实帧时收益预计很小，必须以真卡 A/B 为准。

## 4. 单元测试与静态验证

- cargo test -p gfx10_dxil --lib emit::bitcode -- --skip divergent_get_dimensions_promotes_heap_handle_to_nonuniform_and_compiles_pso：24 passed，0 failed，1 ignored（忽略项为 bench_write benchmark；跳过的 1 项是既有的会编译 PSO 的用例）。
- 新增单测：
  - floats_travel_through_joins_without_bitcasts：phi 两侧 bitcast float->i32、结果只再 bitcast->float，优化后 phi 变 float、只剩最终 float->bits 一次 bitcast；
  - float_join_keeps_its_integer_form_when_an_integer_use_remains：phi 仍有整数使用时保持 i32 且不删浮点 bitcast；
  - floats_travel_through_selects_without_bitcasts：select 同样成立。
- 既有 every_pass_leaves_what_random_programs_store（随机结构化程序解释器对比 ALL 与无 pass 的存储轨迹）通过。
- 全量离线转换 25,899/25,899 Compiled+Validated（dxil.dll 10.0.26100.0），0 TranslateErr、0 ValidateErr。

## 5. 交给反重力真卡验证的候选清单

本轮只有一个保留候选：E3final 浮点穿过 phi/select 去掉成对 bitcast。

- 改了什么：tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs 新增 float_through_phi_select，在 REUSE pass 末尾运行；把只作为浮点位模式通过的 i32 phi/select 直接改成 float 类型，去掉输入/输出两端的 bitcast。不涉及算术、FMA、快速数学、NaN 规则、资源绑定、descriptor、守卫 select（Tag::Guard 已显式跳过）。
- 静态指标变化：全量 DXIL/IR 指令 -2,619,778（-3.5846%），DXIL 字节 -11,523,192（-1.5826%），pak -11,521,508 B（-1.5717%）；12 热点 RGA core -153（-0.127%），scratch -36，VGPR/SGPR/occupancy 全部不变。10/12 热点 RGA core 不变（驱动已折叠 bitcast）。
- 建议真卡重点看哪个 pass（均为同 EXE 只换 pak、冻结场景/固定权重口径；先看已测 RGA 变化的热点，再看低噪声 pass）：
  1. CS [indirect_diffuse_lighting]: CS_ScreenProbes_ActivateRays：12 热点中唯一 RGA core 变化（85,397->85,243，scratch 2,450->2,414）；该 pass 既有同包波动约 0.004-0.007 ms，预期收益小，主看是否无回退。
  2. CS [cascadeshadows_rendering]: CS_ShadowRenderTiledCascades：全量静态 bitcast -258，pass 权重 0.1648 ms，既有同包波动约 0.001 ms，信噪比最好。
  3. CS [scattering_transmittance_system]: CS_Gather_Classified_3：全量静态 bitcast -224，pass 权重 0.4070 ms。
  4. CS [TAA2]: CS_TAA2_Resolve：静态 -57，pass 权重 0.3723 ms，同包波动约 0.001 ms。
- 真卡判定口径：同 EXE 只换基线包与 E3 包，同一冻结场景重复；若上述 pass 均在同包波动内，则收益记为 0（与驱动已折叠 bitcast 的静态观察一致），不改语义、不回退即可保留静态产物体积收益。
