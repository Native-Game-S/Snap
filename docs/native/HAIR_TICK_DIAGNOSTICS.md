# 第 55 轮：毛发 30 Hz 诊断链补齐与超过 30 FPS 实测验证（`HAIR_TICK_DIAGNOSTICS.md`）

> **边界与范围声明**：本轮为**纯只读诊断补缺轮**（承接第 54 轮 [`TICK_AUDIT.md`](TICK_AUDIT.md)，基线 `HEAD = 2005c8b`）。**本轮没有修复毛发，也没有修改任何游戏时间基准、`fwTimer`、主循环、30 Hz 累加器算法、`n_steps` 调度逻辑、毛发 solver 参数/DXIL、显示平滑/外推/根部钉扎、帽体/身体碰撞、显存、纹理、RTAS、流送、画质、帧率目标或 TAA2。** 所有新增诊断均由环境变量显式开启、默认关闭，开启时仅执行只读观测与有界缓冲落盘，不插入额外同步、不改变任何提交或渲染状态。
> **后续进展**：基于本轮补齐的 `G6CN1` 与 `diag_hair_tick.rs` 诊断链，第 56 轮已完成 `StrandMeshHair` 逐渲染帧变长 `dt` 改造并在 RX 9070 上复测证实 `normal_3d n_steps=0 == 0`、`hold_ratio = 0.00000`，详见 [`HAIR_TIME_BASED.md`](HAIR_TIME_BASED.md)（本报告保持第 55 轮改造前原始实证不动）。

---

## 1. 当前基线、改动文件、构建产物与离线映射校验

### 1.1 仓库与提交范围
- **唯一主仓**：`<repo>`（分支 `master`）
- **开工基线 `HEAD`**：`2005c8be59fdfece8da432ebd4f3a6958c2a0665`（第 54 轮 `TICK_AUDIT.md`）
- **本轮改动文件清单**（全部归类为 **`诊断`**，零行为/时间/求解器改动）：
  1. `tools/rpf9_cooker/src/rpf9.rs`：新增无密钥 PC 未加密 RPF9 TOC 解析辅助 `parse_unencrypted_toc`（供离线导出计算着色器哈希表，无需触碰原始游戏盘或 EXE 密钥）。
  2. `tools/rpf9_cooker/src/cook_shaders.rs` & `tools/rpf9_cooker/src/main.rs`：新增离线导出命令 `rpf9_cooker export-comp-names --rpf <cooked_shaders.rpf> --out <tsv>` 与构建期函数 `build_comp_name_tsv_from_records` / `export_comp_names_from_rpf`，产出 `G6CN1` 映射表；新增离线单测 `comp_name_export::build_tsv_marks_unique_and_conflict_and_rejects_missing`。
  3. `runtime/native/src/g6pr.rs`：新增只读索引读取 `G6prView::comp_entry(idx)`。
  4. `runtime/native/src/diag_hair_tick.rs`（新建）：默认关闭（`GTA6_DIAG_TIMING_DISPATCH=1` 或 `GTA6_DIAG_HAIR_TICK=1`）只读毛发/计算派发诊断模块——包含严格 `G6CN1` 解析与 `u64` 查表、Direct `Dispatch` 与 `ExecuteIndirect` 统一规范化、`smh_sim_*` 严格分类、7 阶段线程局部标记、`TELEPORT_SETTLED`（`timeout=false`）可解释稳态窗口与 fail-closed 状态机（含看门狗中止非阻塞 `try_lock` 落盘）、有界 5 份 TSV 输出及 8 项确定性离线单测。
  5. `runtime/native/src/{lib.rs, descriptors.rs, cmdlist.rs, present.rs, smh_hair.rs, safety.rs}`：仅接入默认关闭（单原子 `enabled()` 门控）的只读观测探针与退出/看门狗落盘入口；零修改任何 30 Hz 累加器、`n_steps`、`fwTimer`、barrier 或 `.def` 导出。
  6. `.gitignore`：新增忽略构建期本地生成产物 `assets/shaders.comp_names.*.tsv`。
  7. `docs/native/bridge_inventory_items.md`：仅同步 `cmdlist.rs` / `descriptors.rs` 中 20 处既有导出项偏移行号（零新增/删除导出，`4B=318` / `5B=1294` 均未变）。
  8. `docs/native/HAIR_TICK_DIAGNOSTICS.md`（本报告）、`docs/native/PROGRESS.md`、`docs/native/archive/progress/PROGRESS_2026-12-20.md`。

### 1.2 锁定最终构建与资产 SHA-256（原始台账见 `build/runs/r55_hair_diag/20261220_r55/00_baseline_and_build_hashes.txt`）

| 产物 | 路径 | 大小 (Bytes) | SHA-256 | 说明 |
|---|---|---|---|---|
| EXE（未改） | `assets/gta6pc.exe` == `build/gta6pc.exe` | `120,241,664` | `668B2C362B468D302D31E0A10D27B504B531FB10B01AED5E7FB579447FDA4CA7` | 与 R54 逐字节一致 |
| Platform DLL（未改） | `assets/gta6_platform.dll` == `build/gta6_platform.dll` | `1,132,032` | `0345F345F24C9A948AC85D9134848143B7F015262D5FD78413EA92883BD1A9E5` | 与 R54 逐字节一致 |
| **Native DLL（最终 v2 锁定构建）** | `assets/gta6_native.dll` == `build/gta6_native.dll` == `build/assets_warp_w32/gta6_native.dll` | `3,966,976` | **`3C5055014F2F71351EE85FF7648D3220CE65CE2B11F619F4DCE9B369A60087E7`** | 全部 4 趟锁定 v2 RX 9070 实测与 v2 WARP 门禁共用同一二进制；部署前均先 `Remove-Item` 断开历史硬链接 |
| Wave64 着色器包（未改） | `assets/shaders.rpf` | `679,148,576` | `9F3C230A666B4CC414C7FD5467DD6D4D59904F390288AFC35EAECEB33A5CFFAB` | 与 R54 逐字节一致 |
| Wave32 着色器包（未改） | `assets/shaders.w32.rpf` == `build/assets_warp_w32/shaders.rpf` | `693,824,544` | `15B204874C64BAD8460707114B8A866F979E37415F893ECBD3A2714466FD2C77` | WARP Wave32 门禁专用 |
| **构建期计算名表 (w64)** | `assets/shaders.comp_names.w64.tsv`（副本存 `shader_keymap/`） | `233,306` | `50FF7FCA...`（全串见 `00_baseline_and_build_hashes.txt`） | `G6CN1 wave=64 g6pr_comp=2648 unique=2615 conflict=33 missing=0` |
| **构建期计算名表 (w32)** | `assets/shaders.comp_names.w32.tsv`（副本存 `build/assets_warp_w32/` & `shader_keymap/`） | `233,306` | `508B93EE...`（全串见 `00_baseline_and_build_hashes.txt`） | `G6CN1 wave=32 g6pr_comp=2648 unique=2615 conflict=33 missing=0` |

> 注：早期 v1 构建（`B24689E81CE0A342...`，`3,964,416 B`）上的初探跑次目录全部保留在同批次下不删除、不覆写，详见 §3.4 异常与重试全纪录。

---

## 2. Shader Key 真实语义、修复路径与离线测试结果

### 2.1 `comp_prog_hash: u64` 真实语义与 R41 失配根因（已证实）
经反汇编部署 EXE（`0x0247f590..0x0247f980`）并交叉核对 `tools/rpf9_cooker/src/cook_shaders.rs:943,1169`、`runtime/native/src/pipeline.rs:1597` 与 `runtime/native/src/cmdlist.rs:1663,1684,2613,2732` 证实：
1. **构建期来源**：`rpf9_cooker cook-shaders`（`cook_shaders.rs:943,1169`）对每个计算着色器计算 64 位 **`CityHash64(deflated_pc_dxil, meta_0x90, extra)`**（按 wave64 / wave32 分别烘焙，因此同一着色器在 `w64` 与 `w32` 下 `u64` 值不同），写入 cooked `SGD0`/`SGD2` 的 `inline_hash` 字段并索引入 `G6PR` 的 `comp_entries`。
2. **运行时传播链**：游戏加载 `SGD0`/`SGD2` 时在 `0x0247f602..0x0247f8fa` 将该 `u64` 写入 `grcComputeProgram + 0x18`；绑定计算管线时经 `gta6_native_link_program` / `cmdlist.rs:1684` 存入 `ClState.comp_prog_hash: u64`；**Direct `Dispatch`（`cmdlist.rs:2653`）与计算 `ExecuteIndirect`（`cmdlist.rs:2760`）读取的是完全同一个 `st.comp_prog_hash: u64`**。
3. **R41 后 `win=0 shaders` 根因**：第 41 轮（`60de563`）删除 `NativePso`/DXIL pak 桥后，`cmdlist.rs` 用占位函数 `prog_hash_key16(st.comp_prog_hash)` 将 8 字节 `CityHash64` 末尾补 8 字节 `0` 拼成 `[u8; 16]`，传入 `present::diag_note_sim_dispatch` 去查 `assets/shaders.names.tsv` 的 **16 字节 Xbox DXBC MD5** → 两个完全不同的哈希空间，必然 100% miss，导致 R54 产出空表头 `timing_dispatch_summary.tsv`。

### 2.2 构建期修复路径（零运行时补零、零猜测、冲突显式暴露）
- **离线导出（`rpf9_cooker export-comp-names`）**：直接从 cooked `shaders.rpf` / `shaders.w32.rpf` 解析 `G6PR` 全部 `2,648` 个计算程序条目与 `SGD0`/`SGD2` `tables[5]` 名称，输出带版本头 `G6CN1` 与源包 `rpf_sha256`、`wave` 校验的 TSV：
  - `assets/shaders.rpf`（`wave=64`）：`G6PR` 计算条目 `2,648`，`SGD` 覆盖 **`2,648 / 2,648`（100.0%，`0` 缺失）**，其中 **`2,615` 项严格 1:1 `unique`**，**`33` 项为多名称共用完全相同 PC DXIL + `meta_0x90` + `extra` 的 `conflict`**（原样标为 `conflict` 与 `alias1|alias2`，绝不静默折叠）。
  - `assets/shaders.w32.rpf`（`wave=32`）：同样 **`2,648 / 2,648`（100.0%，`0` 缺失）**，`2,615 unique + 33 conflict`。
  - **全部 `smh_sim_*` 计算着色器在 w64 与 w32 下均 100% `unique`（`0` 冲突）**；而 `smh_pose_0:CS_PreSkinSimGuides_99f493c4_Wrapped|smh_pose_1:CS_PreSkinSimGuides_99f493c4_Wrapped`（`0x3e0e361c05c5b907`）属于这 33 项 `conflict` 之一，运行时按 `CONFLICT_KEY` 单独列账，绝不冒充单一名或混入 `smh_sim_*`。
- **运行时严格路径（`diag_hair_tick.rs`）**：仅当 `GTA6_DIAG_TIMING_DISPATCH=1` 或 `GTA6_DIAG_HAIR_TICK=1` 开启时惰性加载对应 wave 的 `G6CN1` 名表；Direct `Dispatch` 与计算 `ExecuteIndirect` 共用 `normalize_comp_prog_hash(u64)`，查表显式区分 `Unique` / `Conflict` / `Missing` / `InvalidZeroHash` / `InvalidFormat` / `WaveMismatch`，绝不使用 `prog_hash_key16`。

### 2.3 离线单元测试结果（12/12 PASS，原始日志见 `shader_keymap/02_offline_tests_v2.log`）

| 测试套 | 命令 | 退出码 | 通过数 | 覆盖要点 |
|---|---|---|---|---|
| `rpf9_cooker` 导出测试 | `cargo test --release --offline --locked -p rpf9_cooker comp_name_export` | `0` | `1 / 1` | 唯一键导出、多别名 `conflict` 标记（绝不静默折叠）、缺失 `G6PR` 哈希显式报错 |
| `gta6_native` `diag_hair_tick` 单测 | `cargo test --release --offline --locked -p gta6_native --lib diag_hair_tick` | `0` | `8 / 8` | 代表性 `smh_sim_*` 全部 5 核心阶段识别；非 SMH（`smh_pose_*`/`hair_resolve`/`WindNew`/`GpuParticleUpdate`）永不归入 solver；Direct 与 `ExecuteIndirect` 键规范化等价；缺失/冲突/损坏/全零/wave 失配键显式报错；空表/未 settle/传送超时/窗口不足/看门狗中止 fail-closed 状态机；7 阶段与 `n_steps` 直方图格式化；现场校验真实 `assets/shaders.comp_names.w64.tsv` 中全部 `smh_sim_*` 100% 唯一无冲突 |
| `gta6_native` `smh_hair` 单测 | `cargo test --release --offline --locked -p gta6_native --lib smh_hair` | `0` | `3 / 3` | 原有 30 Hz 累加器边界单测未受任何影响 |

---

## 3. 门禁与受控实测结果（同一锁定 v2 构建 `3C505501...`）

### 3.1 实验配置与安全门禁总览
- **固定变量**：同一部署 EXE（`668B2C36...`）、同一 `gta6_platform.dll`（`0345F345...`）、同一 `gta6_native.dll`（v2 锁定 **`3C505501...`**）、同一存档（`build/saves/xgamesave`，每趟复制到独立临时目录）、同一传送点（`@raw:r54_tick:-649.600:-195.000:2.380:178.00:1.00:1:13_45:58:178.00`，13:45、天气 58）、同一画质、同一退出参数（`-ExitAfterSettle 35`，完整覆盖默认稳态窗 `t_settle = 2.00..32.00 s`）。
- **排队与安全核验**：全部运行经 `<gpu-queue>/queue.ps1 -Run -Owner native-port` 排队，全部窗口进程经 `tools/bench/hidden_desktop.ps1` 在 `WinSta0\gta6-bench`（`verified=HDESK+PEB`）执行，真卡每趟均执行 PRE/POST `tools/gpu_healthcheck 100`。

| 跑次 | 适配器 / 条件 | 目录（`build/runs/r55_hair_diag/20261220_r55/` 下） | 退出码 | PRE / POST 体检 | 隐藏桌面核验 | 窗口状态 / 实测 FPS |
|---|---|---|---|---|---|---|
| **WARP v2 门禁** | WARP w32 Debug+GBV 45s (`Diag-ON`) | `r55_warp_gate_w32_v2/` | **`0`** | N/A (WARP) | `WinSta0\gta6-bench HDESK+PEB` | `D3D12_DEBUG: total=0` (`id622=1242`); 实证 fail-closed `status=INVALID_NO_SETTLE` |
| **Diag-OFF 基线** | RX 9070 `2560×1440` 不锁帧 (`Diag-OFF`, `-CapAfterSettle 33`) | `r55_v2_B_off_1440p/` | **`0`** | `0.01 / 0.01 ms PASS` | `WinSta0\gta6-bench HDESK+PEB` (3/3) | 零 keymap 加载、零 TSV；30s 稳态 **`21.86 ms/f (45.75 fps)`**，1% low `49.33 ms`，截图 `magenta=0` |
| **Condition A** | RX 9070 `2560×1440` 主机等价 30 FPS (`Console30=1, Pacer=30, Diag-ON`) | `r55_v2_A_console30/` | **`0`** | `0.01 / 0.02 ms PASS` | `WinSta0\gta6-bench HDESK+PEB` (3/3) | **`status=OK`**；`t_settle=2.03..32.00s` (`29.97s`, `900 f`), **`33.333 ms/f (30.000 fps)`** |
| **Condition B** | RX 9070 `2560×1440` 不锁帧 (`Diag-ON`, `-CapAfterSettle 33`) | `r55_v2_B_1440p_unlocked/` | **`0`** | `0.01 / 0.02 ms PASS` | `WinSta0\gta6-bench HDESK+PEB` (3/3) | **`status=OK`**；`t_settle=2.03..31.98s` (`29.95s`, `1,386 f`), **`21.631 ms/f (46.229 fps)`** (`>30 FPS` 有效)，1% low `50.55 ms`，截图 `magenta=0` |
| **Condition C（仅放大帧率，不入性能表）** | RX 9070 `1280×720` 不锁帧 (`Diag-ON`) | `r55_v2_C_720p_unlocked/` | **`0`** | `0.01 / 0.01 ms PASS` | `WinSta0\gta6-bench HDESK+PEB` (3/3) | **`status=OK`**；`t_settle=2.01..31.99s` (`29.98s`, `1,441 f`), **`20.815 ms/f (48.043 fps)`** (`>30 FPS` 有效) |

### 3.2 同一构建 Diag-OFF vs Diag-ON 对照（验收项 7 / §六.1）
- **帧耗时与退出状态**：`r55_v2_B_off_1440p`（`21.86 ms/f / 45.75 fps`, med `20.56 ms`, p99 `42.06 ms`, 1% low `49.33 ms`, `>33.3ms = 70`, `ExitCode=0`, `d3d12_errors=0`）vs `r55_v2_B_1440p_unlocked`（`21.63 ms/f / 46.23 fps`, med `20.46 ms`, p99 `41.85 ms`, 1% low `50.55 ms`, `>33.3ms = 53`, `ExitCode=0`, `d3d12_errors=0`）。两者处于同一稳态运行波动区间（差值 `-0.23 ms/f`），开启诊断未造成可观测的帧耗时恶化或退出状态变化。
- **运行时搬运量（末帧 `FRAME_PERF` / `Frame #`）**：两趟均完全一致为 `upring=0.0M (w=0/wt=0)`、`big0_cp=(0.00M/f, 0fl)`、`reup=(0/0.0ms)`、`nat_desc=(0,0,unres=0)`、`desc=0.0ms (dc=0/0.0ms)`、`fg_fresh_pso=(0/0/0)`、`d3d12_errors=0`。
- **画面核验（`t_settle = 33.11s` 稳态窗外截图，零干扰 2..32s 计时）**：`r55_v2_B_off_1440p/captures/out_f15530_t58.5s.png` vs `r55_v2_B_1440p_unlocked/captures/out_f14862_t57.9s.png`（均 `2560×1440`，`magenta=0 / 0`，人工目检室内人物、墙面、光影、字幕“我明白。没问题。”完全一致；全图 `PSNR=20.27 dB / MAE=12.26` 的差异仅来自窗外随机刷新车辆由白车变为红车及 `t_anc=58.5s vs 57.9s` 时间位相）。
- **关闭零残留证实**：`r55_v2_B_off_1440p` 日志中 `DIAG_HAIR_KEYMAP` / `DIAG_TIMING_DISPATCH` 匹配数为 **`0`**，目录下零 `hair_*.tsv` / `timing_dispatch_summary.tsv`。

### 3.3 Condition A / B / C 窗口、FPS、`n_steps` 分布与阶段汇总（原始对照见 `r55_v2_abc_matrix.txt`）

| 指标 | **A：主机等价 30 FPS**（`r55_v2_A_console30`） | **B：1440p 不锁帧**（`r55_v2_B_1440p_unlocked`） | **C：720p 不锁帧（不入性能表）**（`r55_v2_C_720p_unlocked`） |
|---|---|---|---|
| 窗口评估状态 (`status`) | **`OK`**（`timeout=false`） | **`OK`**（`timeout=false`） | **`OK`**（`timeout=false`） |
| `t_anc` / `t_settle` 实际窗口 | `27.31..57.27s` / `2.03..32.00s` (`29.97s`) | `26.92..56.87s` / `2.03..31.98s` (`29.95s`) | `27.03..57.01s` / `2.01..31.99s` (`29.98s`) |
| 排除帧（pre-settle / warmup / post） | `745 / 60 / 91` | `1,073 / 91 / 144` | `986 / 89 / 124` |
| 窗口总渲染帧数 (`window_frames`) | `900` | `1,386` | `1,441` |
| 实际平均帧耗时 / **实际平均 FPS** | `33.333 ms/f` / **`30.000 fps`** | `21.631 ms/f` / **`46.229 fps`**（`>30` 有效） | `20.815 ms/f` / **`48.043 fps`**（`>30` 有效） |
| 窗口匹配唯一着色器数 (`win_unique_shaders_matched`) | **`72`**（不再为 0！） | **`72`**（不再为 0！） | **`66`**（不再为 0！） |
| 正常 3D 模拟实例帧总数 (`normal_3d_inst_frames`) | `20,516` | `31,371` | `32,576` |
| **`n_steps = 0`（保持帧 / Hold）** | **`462`（`2.252%`）** | **`10,527`（`33.556%`）** | **`11,802`（`36.229%`）** |
| **`n_steps = 1`（单步推进）** | **`19,640`（`95.730%`）** | **`20,809`（`66.332%`）** | **`20,759`（`63.725%`）** |
| **`n_steps = 2`（双步追赶，无 `>=3`）** | `414`（`2.018%`） | `35`（`0.112%`） | `15`（`0.046%`） |
| 完整 `n_steps` 直方图 (`n_steps_exact_hist`) | `0:462,1:19640,2:414` | `0:10527,1:20809,2:35` | `0:11802,1:20759,2:15` |
| 正常 3D 权威步进总步数 (`1*s1 + 2*s2`) | **`20,468`（`683.0 steps/s`）** | **`20,879`（`697.1 steps/s`）** | **`20,789`（`693.4 steps/s`）** |
| 非正常稳态阶段计数（`paused` / `cut_init` / `preroll` / `lod_blend` / `other`） | `0 / 147 / 111 / 583 / 0` | `0 / 142 / 109 / 572 / 0` | `0 / 139 / 109 / 589 / 0` |
| `resolve_dt_f` 来源（`dt_game` vs 回退 `dt_inst_raw`） | `19,596 (95.5%)` / `920 (4.5%)` | `25,578 (81.5%)` / `5,793 (18.5%)` | `28,157 (86.4%)` / `4,419 (13.6%)` |
| `sum(dt_f) / sum(dt_game)`（仅观测未修改） | `1.00143` | `1.02899`（`+2.90%`） | `1.02193`（`+2.19%`） |
| `smh_sim_*` 总派发（Direct / Indirect / 合计） | **`84,817 / 0 / 84,817`** | **`95,994 / 0 / 95,994`** | **`97,022 / 0 / 97,022`** |
| 未分类 `smh_sim_*` / `missing_key` / `zero_hash` | **`0 / 0 / 0`** | **`0 / 0 / 0`** | **`0 / 0 / 0`** |
| 非 SMH 求解器 `conflict_key` 派发（显式隔离） | `62,041` | `94,590` | `98,263` |
| **`slot 22` 碰撞输入绑定（bound / null / unknown）** | **`84,817 / 0 / 0`**（100%） | **`95,994 / 0 / 0`**（100%） | **`97,022 / 0 / 0`**（100%） |
| `collision_hit_count` / `constraint_hit_count` | **`not_available` / `not_available`** | **`not_available` / `not_available`** | **`not_available` / `not_available`** |
| 落盘行数（`hair_frames` / `hair_instances` / `dropped`） | `900 / 20,663 / 0` | `1,386 / 31,513 / 0` | `1,441 / 32,715 / 0` |

### 3.4 五大核心毛发阶段逐项统计（Direct vs Indirect、`/s`、`gx`、`iters`、`dt_sub` 与 `slot 22`）

> 所有 `smh_sim_*` 阶段实测均为 **`Direct Dispatch`（`indirect_count = 0`）**；同窗口 `ExecuteIndirect` 路径亦被真实活跃验证（例如 `hair_resolve:CS_ResolveToGBufferTiled_0..7` 为 `direct=0, indirect=873/1308/1441`，`GpuParticleUpdate:CS_UpdateParticles` 为 `direct=0, indirect=12775/19515/20663`）。

| 阶段 (`stage`) | 归属 (`phase`) | **A（30.00 fps）** total (`/s`) | **B（46.23 fps）** total (`/s`) | **C（48.04 fps）** total (`/s`) | `avg_gx` (A/B/C) | `iters_avg (min..max)` | `dt_sub_avg` (`nz_cnt`) | `slot22` bound/null/unk |
|---|---|---|---|---|---|---|---|---|
| **`CS_CachePrevPosition`** | `normal_3d_solver` | `20,491` (`683.8 /s`) | `20,891` (`697.5 /s`) | `20,807` (`694.0 /s`) | `31.9 / 32.0 / 32.2` | `0.000 (0..0)` | `0.000000 (0)` | 100% bound / 0 / 0 |
| **`CS_CachePrevPosition`** | **`hold_n_steps_0`** | **`462` (`15.4 /s`)** | **`10,539` (`351.9 /s`)** | **`11,808` (`393.9 /s`)** | `31.6 / 31.4 / 31.5` | `0.000 (0..0)` | `0.000000 (0)` | 100% bound / 0 / 0 |
| **`CS_CachePrevPosition`** | `preroll` | `7,362` (`245.7 /s`) | `7,337` (`245.0 /s`) | `7,337` (`244.7 /s`) | `36.0 / 36.1 / 36.1` | `70.18..70.39 (13..97)` | `0.000000 (0)` | 100% bound / 0 / 0 |
| **`CS_CachePrevPosition`** | `cut_init` | `22` (`0.7 /s`) | `19` (`0.6 /s`) | `18` (`0.6 /s`) | `19.1 / 18.7 / 19.4` | `0.000 (0..0)` | `0.000000 (0)` | 100% bound / 0 / 0 |
| **`CS_SolvePerVertConstraint`** | **`normal_3d_solver`** | **`20,491` (`683.8 /s`)** | **`20,891` (`697.5 /s`)** | **`20,807` (`694.0 /s`)** | `31.9 / 32.0 / 32.2` | **`0.000 (0..0)`** | **`0.000000 (0)`**\* | 100% bound / 0 / 0 |
| **`CS_SolvePerVertConstraint`** | `preroll` | `7,362` (`245.7 /s`) | `7,337` (`245.0 /s`) | `7,337` (`244.7 /s`) | `36.0 / 36.1 / 36.1` | **`70.18..70.39 (13..97)`** | **`0.046731..0.046734`** (100% nz) | 100% bound / 0 / 0 |
| **`CS_SolvePerVertConstraint`** | `cut_init` | `22` (`0.7 /s`) | `19` (`0.6 /s`) | `18` (`0.6 /s`) | `19.1 / 18.7 / 19.4` | `0.000 (0..0)` | `0.000000 (0)` | 100% bound / 0 / 0 |
| **`CS_SolvePerSplineConstraint`** | `normal_3d_solver` | `2,546` (`85.0 /s`) | `2,617` (`87.4 /s`) | `2,675` (`89.2 /s`) | `11.2 / 11.3 / 11.2` | `0.000 (0..0)` | `0.000000 (0)`\* | 100% bound / 0 / 0 |
| **`CS_SolvePerSplineConstraint`** | `preroll` | `933` (`31.1 /s`) | `934` (`31.2 /s`) | `934` (`31.2 /s`) | `11.6 / 11.6 / 11.6` | `63.78..63.85 (42..76)` | `0.046747` (100% nz) | 100% bound / 0 / 0 |
| **`CS_WavePerSplineConstraint_32`** | `normal_3d_solver` | `17,945` (`598.8 /s`) | `18,274` (`610.1 /s`) | `18,132` (`604.8 /s`) | `113.2 / 113.2 / 114.3` | `0.000 (0..0)` | `0.000000 (0)`\* | 100% bound / 0 / 0 |
| **`CS_WavePerSplineConstraint_32`** | `preroll` | `6,429` (`214.5 /s`) | `6,403` (`213.8 /s`) | `6,403` (`213.6 /s`) | `127.9 / 128.2 / 128.2` | `71.10..71.34 (13..97)` | `0.046729..0.046732` (100% nz) | 100% bound / 0 / 0 |
| **`CS_LodBlend`** | `lod_blend` | `583` (`19.5 /s`) | `572` (`19.1 /s`) | `589` (`19.6 /s`) | `14.7 / 14.2 / 14.6` | `0.000 (0..0)` | `0.000000 (0)` | 100% bound / 0 / 0 |
| *辅助* `CS_InitSimBuffer` / `CS_EstimateStartPosition` | `cut_init` | `31 / 116` | `22 / 120` | `19 / 120` | `18.1 / 4.3` 等 | `0..13` / `61.14..63.24` | `0.000000 (0)` | 100% bound / 0 / 0 |
| *对照（渲染帧率）* `smh_pose_0+1:PreSkinSimNodes` | `smh_pose` | `20,686` (`690.3 /s`) | `31,537` (`1,052.9 /s`, `1.53×`) | `32,739` (`1,092.0 /s`, `1.58×`) | `30.0 / 33.5` | N/A | N/A | 100% bound / 0 / 0 |
| *对照（渲染帧率）* `smh_pose_0+1:UpdatePosePosition` | `smh_pose` | `29,073` (`970.2 /s`) | `43,965` (`1,467.8 /s`, `1.51×`) | `46,023` (`1,535.1 /s`, `1.58×`) | `74.6 / 34.4` | N/A | N/A | 100% bound / 0 / 0 |

> \* **`normal_3d_solver` `cb1[0]=0` 与 `iters=0` 的精确机制解释**：对照部署 EXE `0x055b5d70` 反汇编（`cb1[0] = (dt_sub * 4095.0) & 0xfff`, `cb1[2] = preroll_iters`）与 R54 `smh_sim_3` DXIL（`L178/L224/L232: %165 = select i1 %85, float %90, float %157`）证实：在常规 3D 步进（`preroll_iters == 0`）下，RAGE 传入 `cb1[0]=0`、`cb1[2]=0`，shader 直接选择 `%157 = LegacyF16ToF32(g_inst_buf[+0x3c])`（由 `smh_hair.rs:558` 固定为 `F16_ONE_THIRTIETH = 0.033325 s`）；仅在 `preroll` 阶段（`preroll_iters = 13..97`）才在 `cb1[0]` 携带非零 `dt_sub ≈ 0.04673 s` 且在 A/B/C 三条件下 `iters_avg = 70.18..70.39 (max=97)` 完全恒定（动态实证 `0x04ed93f6` `fps_ratio = 1.0` 生效，未出现 pre-R17 的 180+ 翻倍）。

### 3.5 单实例连续交替实测样本（主角色 `5,152` 顶点发丝）
从 `hair_instances.tsv` 提取全窗口持续存活的主发丝实例（`sim_vert_count = 5152`）：
- **A（`r55_v2_A_console30`, `inst_uid=153`）**：`895` 正常 3D 帧 / `29.97 s` → **`893` 步（`29.80 Hz`）**，`n_steps = {0: 33 (3.7%), 1: 831 (92.8%), 2: 31 (3.5%)}`。
- **B（`r55_v2_B_1440p_unlocked`, `inst_uid=154`）**：`1,382` 正常 3D 帧 / `29.95 s` → **`896` 步（`29.91 Hz`）**，`n_steps = {0: 486 (35.2%), 1: 896 (64.8%), 2: 0}`；在连续帧中清晰呈现每 2–3 帧穿插 1 个 `n_steps=0`（仅执行 `D_HoldCachePrev`，跳过 `B2_SolveVert` 与 `B3b_Wave32`）的交替节律。
- **C（`r55_v2_C_720p_unlocked`, `inst_uid=160`）**：`1,436` 正常 3D 帧 / `29.95 s` → **`946` 步（`31.58 Hz`）**，`n_steps = {0: 490 (34.1%), 1: 946 (65.9%), 2: 0}`（轻微高于 30.00 Hz 的 `+1.58 Hz` 与 `avg_dt_f = 21.99ms vs avg_dt_g = 20.82ms` 精确对应，源于 `resolve_dt_f` 在帧时间瞬变 `>25%` 时回退到平滑 `dt_inst_raw`；同场景另一 `4,500` 顶点实例 `uid=219` 为 `29.29 Hz`、`38.7%` hold）。

### 3.6 本批次全部异常/重试跑次诚实登记（未删未改）
1. `r55_warp_gate_45s/`（v1）：`0.422s` 退出 `0xC0000409` —— 因 `assets/shaders.rpf` 为 Wave64 而 WARP 需 Wave32（`pipeline.rs:1475` 预期断言）；改用既有隔离目录 `build/assets_warp_w32/`（Wave32 `shaders.rpf` + `shaders.comp_names.w32.tsv`）后 `r55_warp_gate_w32/` 与 `r55_warp_gate_w32_v2/` 均 `ExitCode=0`、`D3D12_DEBUG: total=0`。
2. `r55_A_console30/`（v1）：`15.048s` 退出 `0xDEAD6903`（`[NO_CAP_COUNT]` `boot_before_frame1`，不计熔断）—— PRE/POST HC 均 `0.02 ms PASS`，黑盒栈显示 `tid=35388` 卡在 `amdxc64.dll` 首次更换 DLL 后的 `D3D12CreateDevice` 冷初始化，零行本轮诊断代码执行。
3. `r55_C_720p_unlocked/`（v1）：`76.854s`（`t_settle ≈ 7.24s`）触发 `0xDEAD6900`（`gpu_fence_stall:Q_DIRECT_0 stalled=3008ms`，`dev_removed=0x00000000`，系统事件日志零 TDR，POST HC `0.01 ms PASS`，计为 1 次熔断）。黑盒栈查明零线程位于 `diag_hair_tick`，属于跨队列围栏停滞（`Q_DIRECT_0` 与 `Q_UPLOAD`/`Q_COMPUTE_0..3` 同步停滞，23ms 后 `tex_cooked.rs:2457` 因冻结提交触发次生 panic）。严格遵循 `AGENTS.md §6.4` 未原样重跑：补齐 `safety.rs` 看门狗中止非阻塞 fail-closed 落盘（`INVALID_WATCHDOG_ABORT`）与 `dt_f` 来源统计 → 重编 v2（`3C505501...`）→ 12/12 单测 → `r55_warp_gate_w32_v2` PASS → 体检 PASS → 全套 4 趟锁定 v2 真卡跑次全部 `ExitCode=0`。
4. v1 成功跑次（`r55_B_off_1440p/` `45.33 fps`、`r55_B_1440p_unlocked/` `47.07 fps`、`r55_A_console30_v2/` `30.00 fps`）：数据与 v2 完全一致，保留原始目录作为独立复现佐证。

---

## 4. 原始证据文件索引（`<repo>\build\runs\r55_hair_diag\20261220_r55\`）

- **构建、哈希、单测与守卫台账**：
  - `00_baseline_and_build_hashes.txt`、`01_build.log`、`03_four_anchors_shader_key_audit.txt`、`04_bridge_guard.txt`
  - `shader_keymap/export_comp_names.log`、`shader_keymap/02_offline_tests.log`、`shader_keymap/02_offline_tests_v2.log`、`shader_keymap/shaders.comp_names.w{64,32}.tsv`
  - `r55_v2_summary_tables.txt`、`r55_v2_abc_matrix.txt`
- **锁定 v2 跑次原始 TSV 与日志**（每个诊断开启目录均含完整 5 份 TSV + `timing_frames.tsv` + `gta6_native.log` + `gta6pc.log` + `healthcheck_{pre,post}.txt` + `hidden_desktop.log` + `env_snapshot*.txt`）：
  - WARP v2 门禁：`r55_warp_gate_w32_v2/{hair_window_summary,timing_dispatch_summary,hair_stage_summary,hair_frames,hair_instances,timing_frames}.tsv`, `gta6_native.log`, `desktop.log`, `run_meta.txt`
  - Diag-OFF 基线：`r55_v2_B_off_1440p/{gta6_native.log,gta6pc.log,frame_times_3d.tsv,healthcheck_pre.txt,healthcheck_post.txt,hidden_desktop.log,captures/out_f15530_t58.5s.png}`
  - Condition A：`r55_v2_A_console30/{hair_window_summary,timing_dispatch_summary,hair_stage_summary,hair_frames,hair_instances,timing_frames}.tsv`
  - Condition B：`r55_v2_B_1440p_unlocked/{hair_window_summary,timing_dispatch_summary,hair_stage_summary,hair_frames,hair_instances,timing_frames}.tsv`, `captures/out_f14862_t57.9s.png`
  - Condition C：`r55_v2_C_720p_unlocked/{hair_window_summary,timing_dispatch_summary,hair_stage_summary,hair_frames,hair_instances,timing_frames}.tsv`

---

## 5. 碰撞输入绑定（`slot 22`）与 Hit / Constraint 计数说明

1. **已证实的数据源（`slot 22` 碰撞体 SRV 绑定状态）**：
   - **DXIL 依据**：`smh_sim_3:CS_SolvePerVertConstraint`（`L1061`）在计算根表组 `word == 0` 中按字节偏移 `+704`（`704 / 32 = slot 22`）加载碰撞体/胶囊缓冲 SRV（同组 `slot 15` = `g_pose_buf`、`slot 21` = `g_inst_buf`、`slot 33` = `g_sim_buf` UAV）。
   - **采样点与方式**：`descriptors.rs::diag_inspect_group_slot`（在 `cmdlist.rs` 计算 `record_roots(word == 0)` 中仅当诊断开启时只读检查瞬态 `pc_slots(material)` 槽 22 `view != null` 或全局块诊断位图 `DIAG_GLOBAL_SLOT_BOUND`），再由 `cmdlist.rs` 随 `Dispatch`/`ExecuteIndirect` 传入 `diag_hair_tick`。
   - **实测结果**：A/B/C 三条件全部 `smh_sim_*` 派发（`84,817` / `95,994` / `97,022` 次，含全部 `CS_SolvePerVertConstraint`）均测得 **`slot22_bound_calls = 100%`（`null = 0`, `unknown = 0`）**；而确实不绑定 `slot 22` 的非 SMH 着色器（如 `GpuParticleUpdate:CS_InitFrameCompute`、`hair_resolve:CS_GenBlurArgs`）正确记为 `unknown`，验证检测逻辑未出现“恒返回 bound”假阳性。
   - **严格区分**：**`slot 22` 100% 绑定仅证明 CPU 侧在每次求解派发时均向槽 22 提供了非空描述符视图，绝不等价于 GPU 内部碰撞体有效、碰撞实际命中或未穿模。**
2. **明确标为 `not_available` 的字段（绝不伪造 0）**：
   - **`collision_hit_count = not_available`**、**`constraint_hit_count = not_available`**。
   - **原因与所需只读数据源**：每顶点碰撞命中标志位于 GPU UAV `g_sim_buf`（`slot 33`，步长 36B，偏移 `+0x20` bit 31），而约束迭代收敛/违约数位于 shader 寄存器内且未落盘。在不改 DXIL、不插入额外 GPU-CPU 同步/回读屏障（readback）的纯只读零开销约束下，当前无法取得真实 GPU 命中数；后续若需该指标，需单独批准离线或诊断专用的 `READBACK` 拷贝通道或在测试专用着色器变体中增加只写统计缓冲。

---

## 6. 四锚点静态有限对照（含 Shader Key 路径与毛发路径，证据存 `03_four_anchors_shader_key_audit.txt`）

| 锚点 | Shader Key 路径（`DIAG_TIMING_DISPATCH`） | 毛发入口与缓冲 | `fps_ratio`（`0x04ed93f6`） | 迭代数与 30 Hz 累加器 | 显示平滑路径 | 动态实测状态 |
|---|---|---|---|---|---|---|
| **1. `pre-perf-r16` (`62a60e2`)** | `cmdlist.rs:1627` 用 16B `dxbc_keys`（匹配 `shaders.names.tsv`）；`DIAG_TIMING_DISPATCH` 尚未引入 | 原版 EXE SMH（无 `smh_hair.rs`） | 原版 `(1/30)/max(dt_inst,dt_game)` | 无 30 Hz 累加器，每渲染帧执行 | 原版单缓冲 | **不可测试**（静态核对，未重建/未在当前资产启动） |
| **2. `pre-hair-r17` (`0412cb4`)** | 已引入 `DIAG_TIMING_DISPATCH`（`dda0efa`），Direct (`1768`) 与 EI (`1929`) 传真实 16B `cs_key` 查 `shaders.names.tsv` | 原版 EXE SMH（无 `smh_hair.rs`） | 原版 `fps_ratio` 放大（≤2×） | 无 30 Hz 累加器（历史 R17 记录迭代暴涨 `3.93×..4.50×`） | 原版单缓冲 | **不可测试**（静态核对，未重建/未运行） |
| **3. `pre-r19` (`3300bb7`)** | 同 `0412cb4`，仍传真实 16B `cs_key` 查 `shaders.names.tsv`（窗口硬编码 `t_anc=42.5..55.0s`） | 已接入 `smh_hair.rs`（`g_sim_buf` 4× `Disp+Auth`） | 已补丁为 `1.0` + `F16_ONE_THIRTIETH` | 有 30.0 Hz 有符号余数累加器 | 有 `smh_display_smooth.hlsl` C1 外推 | **不可测试**（静态核对，未重建/未运行） |
| *(故障引入点 `60de563`, R41)* | 删除 `NativePso` 切 `G6PR` `comp_prog_hash: u64`，引入 `prog_hash_key16` 补零查 16B MD5 → **100% miss** | `smh_hair.rs` 2× `Auth_0/1`（已在 `6a43eac` 删平滑） | `1.0` + `F16_ONE_THIRTIETH` | 30.0 Hz 累加器 | 无显示外推，保持帧 `Phase D` 置零局部运动 | 静态确认（故障源提交） |
| **4. R54 (`2005c8b`) → 本轮 R55** | R54 仍为 `prog_hash_key16`（`win=0`）；**本轮 R55 切为构建期 `G6CN1` 真实 `u64` 查表 + `t_settle=2..32s` 稳态窗** | **与 R54 完全一致，零改动** | **与 R54 完全一致（本轮动态实证 `preroll iters max=97` 无翻倍）** | **与 R54 完全一致（本轮动态实证 `hold_ratio` 2.25%→33.56%→36.23%）** | **与 R54 完全一致，零改动** | **本轮锁定 v2 已实测 A/B/C + Diag-OFF + WARP** |

> 声明：3 个历史旧锚点（`62a60e2`/`0412cb4`/`3300bb7`）仅做只读静态代码核对，因未用当前资产与同一场景实际重建启动，统一记为**不可测试**，不宣称完成跨提交动态二分。

---

## 7. 结论分级（严格按“已证实 / 基本确定 / 查不清 / 测试无效”）

| 结论项 | 分级 | 证据与边界 |
|---|---|---|
| 1. `comp_prog_hash` 为构建期按 wave 计算的 `CityHash64`，`G6CN1` 离线表实现 `2,648/2,648` 100% 覆盖且 `smh_sim_*` 100% 无冲突；修复后 `timing_dispatch_summary.tsv` 在 A/B/C 有效 3D 稳态窗口输出 `72/72/66` 个着色器（含全部 `smh_sim_*` 阶段），`0` 未分类、`0` 缺失键、`0` 零哈希 | **已证实** | `cook_shaders.rs:943,1169`、12/12 离线单测、`r55_v2_{A,B,C}/timing_dispatch_summary.tsv`、`r55_warp_gate_w32_v2` 实证 fail-closed `INVALID_NO_SETTLE` |
| 2. 在当前未修改毛发的构建上，A（`30.00 fps`）下 `n_steps=1` 占 `95.73%`（`hold=2.25%`）；在真实 `>30 FPS` 的 B（`46.23 fps`）与 C（`48.04 fps`）下，`n_steps=0` 保持帧比例跃升至 **`33.56%`** 与 **`36.23%`**，`CS_CachePrevPosition (hold_n_steps_0)` 从 `15.4 /s` 升至 `351.9 /s` 与 `393.9 /s`，而 `normal_3d_solver` 实际求解速率恒定在 **`683.8..697.5 /s`**（单实例 `~29.3..31.6 Hz`），同时 `smh_pose` 与 `hair_resolve` 随渲染帧率线性增至 `1.51×..1.58×` | **已证实** | `r55_v2_{A,B,C}/hair_window_summary.tsv`、`hair_stage_summary.tsv`、`hair_frames.tsv`、`hair_instances.tsv` |
| 3. `0x04ed93f6` (`fps_ratio = 1.0`) 在当前部署版本动态生效：`preroll` 迭代数跨 A/B/C 严格恒定 `70.18..70.39 (max=97)`，`normal_3d_solver` 全程单步消费 `g_inst_buf[+0x3c] = 1/30 s`（`cb1[0]=0`, `iters=0`），无 pre-R17 迭代倍增 | **已证实** | `r55_v2_{A,B,C}/hair_stage_summary.tsv`、`0x055b5d70` 与 `smh_sim_3` DXIL |
| 4. `smh_hair.rs::resolve_dt_f` 在 B/C 下有 `18.5% / 13.6%` 帧因 `|dt_inst_raw - dt_game| > 0.25 * dt_game` 回退至平滑 `dt_inst_raw`，导致局部实例出现 `+2.19%..+2.90%` 的 `dt_f / dt_game` 轻微偏移（如 C 主发丝 `31.58 Hz` vs 另一发丝 `29.29 Hz`） | **已证实** | `r55_v2_{A,B,C}/hair_window_summary.tsv` `dt_f_*` 列与 `r55_v2_summary_tables.txt` §3 |
| 5. `slot 22` 碰撞体输入在 A/B/C 全部 `smh_sim_*` 派发中 `100%` 绑定非空视图（`0` null / `0` unknown），且 Diag-OFF / Diag-ON 对照确认开启诊断未改变 `frame_ms`、画面（`magenta=0`）与退出状态 | **已证实** | `r55_v2_{A,B,C}/hair_stage_summary.tsv`、`r55_v2_B_off_1440p` vs `r55_v2_B_1440p_unlocked` |
| 6. 实测证实存在 33–36% 的 30 Hz 保持帧与 46–48 Hz 姿态/渲染的频率错位，这是当前 `>30 FPS` 下毛发呈现 30 Hz 阶跃观感的直接机制表现；但**仅凭本轮诊断计数本身不能单独证明“这是用户全部毛发观感/穿模问题的唯一根因”，更不代表毛发已修复** | **基本确定（且严禁夸大）** | 按本轮要求未修改毛发、未做逐帧慢放对比、未测 GPU 内部碰撞命中数 |
| 7. GPU 内部实际碰撞命中率（`collision_hit_count`）与约束收敛/违约次数（`constraint_hit_count`）以及 60+ FPS 长稳态窗口下的碰撞体穿模频率 | **查不清（`not_available`）** | 受纯只读零同步约束，无法读取 `g_sim_buf` UAV 内部标志位；本传送点不锁帧实测约 `46–48 FPS` |
| 8. 初探失败跑次 `r55_warp_gate_45s`、`r55_A_console30`（v1 `0xDEAD6903`）、`r55_C_720p_unlocked`（v1 `0xDEAD6900`）及 3 个历史旧锚点动态运行 | **测试无效 / 不可测试** | 原始异常日志与黑盒均原样留档，不混入有效汇总；旧锚点仅静态核对 |

---

## 8. 明确声明、未测项与下一步所需证据

- **明确声明**：**本轮没有修复毛发，也没有改变任何游戏时间语义、`fwTimer`、主循环、30 Hz 累加器、求解器 DXIL、碰撞逻辑、显示平滑/外推、显存或画质。**
- **未测项**：
  1. 真实 GPU 内部 `collision_hit_count` / `constraint_hit_count`（当前诚实标 `not_available`）；
  2. 更高帧率（如 `60–120 FPS` 轻载户外场景）及玩家自由移动/高速甩头/戴帽场景下的 `n_steps` 与碰撞行为（本轮锁定与 R54 一致的单传送点室内过场存档，以确保跨轮可比性）；
  3. 3 个历史旧锚点（`62a60e2`/`0412cb4`/`3300bb7`）的动态重建对照；
  4. 7 路线完整性能表、Xbox 回归帧像素对比、NVIDIA / Intel 显卡实机验证。
- **下一步若进入毛发修复前所需证据与决策**（待用户审核本报告后另行放行）：
  1. 在玩家可控且头部快速转动/戴帽的 3D 场景采集同套 `GTA6_DIAG_TIMING_DISPATCH=1` 数据，并与 30 FPS vs `>30 FPS` 同场景视频逐帧比对，区分“30 Hz 保持帧阶跃”与“碰撞穿透”；
  2. 若确需验证碰撞穿透，单独设计受控诊断专用 `g_sim_buf` bit 31 回读采样；
  3. 依据本轮 `dt_f` 与 `smh_sim_*` 实证，在明确方案后再决定走“离线重参数化 DXIL 30 Hz 硬编码以支持渲染帧率同步求解”还是“修复 `resolve_dt_f` + 碰撞对齐”。
