# 第 56 轮：`StrandMeshHair` 改为逐渲染帧真实变长 `dt`（时间驱动）设计与实测验收（`HAIR_TIME_BASED.md`）

> **结论摘要**：本轮（基线 tag `pre-hair-time-based` = `57303ef` → 主轮次提交 `84cd1e4` / `387df85` / `33f323c` → 文档提交 `b1a3677` → 第 56.1 轮热修锁定提交 `18ecbe1`）拆除 R17 遗留的 30 Hz 固定步长累加器、保持帧（`n_steps = 0`）与 `2× g_sim_buf` 显存翻倍（回收 `12.02 MiB` VRAM），改为**离线通用 DXIL SSA 重参数化（6 条物理公式，双 Wave64/Wave32 全覆盖、`0/25,875` 非 SMH 着色器变更） + 构建期 CPU 指数阻尼替换（`0x04ed93fa`） + 逐渲染帧真实 `dt_game` 步进**（`>= 28 fps` 单步直解，`< 28 fps` 帧内 `k = ceil(dt/(1/30)).clamp(2, 4)` 等分；主轮次 `387df85`/`33f323c` 含 `Phase B4`，第 56.1 轮热修 `18ecbe1` 已移除损坏的 `Phase B4` 并恢复原生 `1× g_sim_buf` 阶段序）。**无固定步长累加器、无保持帧、无显示侧外推/插值/平滑、无运行时着色器翻译**。
> **构建口径说明**：本文 §4.1、§4.2、§4.3、§5 记载的是**热修前主轮次构建（`84cd1e4` / `387df85` / `33f323c`，`gta6_native.dll` `99257A67...`）**的实测数据；**最终锁定构建（第 56.1 轮热修 `18ecbe1`，`gta6_native.dll` `A4CBC01E...`）**的产物哈希、实测数据、第 57 轮收口复跑/定位结果与 WARP 证据统一见 §6。

---

## 1. 基线、范围与锁定构建

- **唯一主仓 / 分支**：`<repo>`（`master`）
- **改造前基线 tag**：`pre-hair-time-based` = `57303efe785d8b793d865ec07be511b850d0bad1`（R55）
- **本轮代码提交**：
  1. `84cd1e4`（**离线着色器**）：`tools/shader_compiler/gfx10_dxil/src/emit/{smh_time_reparam.rs,mod.rs,shader.rs}` + 双 wave 重编重烘与 `pc_rpf9_signatures.tsv` / `shaders.comp_names.w{64,32}.tsv` 同步
  2. `387df85`（**EXE 改写 / 原生后端 / 删除桥代码**）：`tools/pe_relinker/src/main.rs`（删 3 处 `2× g_sim_buf`/shutdown 补丁 + 增 1 处 `0x04ed93fa` 指数阻尼，净 `-2` 补丁 `1,294 -> 1,292`）、`runtime/native/src/smh_hair.rs`、`diag_hair_tick.rs`、`lib.rs`、`gta6_native.def`、`docs/native/bridge_inventory_items.md`
  3. `33f323c`（**原生后端**）：`runtime/native/src/smh_hair.rs` 单步迟滞上限调为 `1/28 s`（`35.714 ms`），消除 30.00 fps `PresentPacer` 抖动（`±0.5 ms`）导致的 50.2% 冗余 `k=2` 拆分
  4. `b1a3677`（**文档台账**）：初版 `HAIR_TIME_BASED.md` 及 `PROGRESS.md` / `TICK_AUDIT.md` / `HAIR_TICK_DIAGNOSTICS.md` 同步
  5. `18ecbe1`（**第 56.1 轮热修，当前最终锁定构建，类别：原生后端 / 文档台账**）：仅修改 `runtime/native/src/smh_hair.rs`（净 `-36` 行，恢复原生 `1× g_sim_buf` 阶段序、删 `Phase B4`、修复暂停帧序与 `resolve_dt_frame`），`gta6pc.exe` 与双 wave `shaders*.rpf` 逐字节不变
- **热修前主轮次产物 SHA-256**（`33f323c`，对应 §4/§5 数据；[`06_after_shader_hashes.txt`](../../build/runs/r56_hair_time_based/06_after_shader_hashes.txt)、[`06b_after_bin_hashes.txt`](../../build/runs/r56_hair_time_based/06b_after_bin_hashes.txt)；最终锁定构建 `18ecbe1` 完整产物哈希见 §6.2）：
  - `assets/gta6pc.exe`（`120,241,664 B`）：`F2B735904F65C030D84213E316082F11D91F04B143A21E2AF1BCEEA6595B3BD4`
  - `assets/gta6_native.dll`（`3,928,064 B`）：`99257A67D4878A34556FCE9C7738DF07EE0E55368780FE8EFC8DFFE8C9FB20A2`（同版同步部署至 `build/` 与 `build/assets_warp_w32/`）
  - `assets/shaders.rpf`（w64，`679,144,496 B`）：`7B2BFEA080E7F2C668E9F23359A6C8B31BFC973B8ED8E564F5CA9B916C133F8B`
  - `assets/shaders.w32.rpf`（w32，`693,824,560 B`）：`DD6CC81E0A21BE2E6E059B1326669C9C8349151F68432B469F60EA438E9C0C5D`
  - `assets/shaders.comp_names.w64.tsv`：`4821FC00E4068F03A987B1D77C1BAC9FA2E4FFE8BC5E46279974C8B05AA9EFDB`
- **明确排除范围**：不改 `fwTimer` 与主循环、不改其他系统（`GpuParticleUpdate`、`WindNew` 等）、不改显存/纹理/RTAS/流送/画质/TAA2/帧率目标、不跑 7 路线全量性能表。

---

## 2. 全部 30 个 `smh_sim_*` 着色器普查与 6+1 条重参数化公式

离线 SSA 模式匹配器 [`tools/shader_compiler/gfx10_dxil/src/emit/smh_time_reparam.rs`](../../tools/shader_compiler/gfx10_dxil/src/emit/smh_time_reparam.rs) 在 `Module::optimise` 之后、`dxil.dll` 校验签名之前运行，**零着色器哈希硬编码**，全部规则锚定于 `dt_c = FMax(1/360, dt)`（`0x3b360b61`）及具体物理表达式结构（含 Wave32 `v_max_f32`/`v_min_f32` 带符号零 `select` 解包）。

### 2.1 六条 GPU 公式 + 一条 CPU 公式（严格锚定 `dt_0 = 1/30 s`）

| 编号 | 位置与影响着色器 | 原 30 Hz 硬编码公式 | R56 连续变长 `dt` 公式 | `dt = 1/30` 锚点值 | 物理作用 |
|---|---|---|---|---|---|
| **Rule 1** | `CS_SolvePerSplineConstraint_{0..3}`、`CS_WavePerSplineConstraint_32_{0..3}`（8 个） | `f1a = Saturate(FMad(dt_c, -9.9, 1.165))`, `d = f1a * s0`, `1 - f1a * s0` | `d_ftl = (0.835*s0 > 1e-6) ? Saturate(exp2(log2(max(0.835*s0, 1e-6)) * (30*dt_c))) : 0`, 及 `1 - d_ftl` | `0.835 * s0`（完全一致） | 消除 60 fps 以上 `Saturate` 拐点，使每秒 FTL 速度反馈阻尼满足半群不变性 `d(dt1)*d(dt2)=d(dt1+dt2)` |
| **Rule 2** | 同上 8 个 Spline 约束着色器 | `Saturate(900.0 * (1 / inv_dt²))`（即 `Saturate((30*dt)²)`） | `Saturate(30.0 * dt_c)` | `1.0`（完全一致） | 与 `(1 - d_ftl) ~ O(30*dt)` 配合，保持 PBD 正确 `O(dt²)` 尺度而非 `O(dt³)` 高帧过度衰减 |
| **Rule 3** | `CS_SolvePerSplineConstraint_{1,3}`、`CS_WavePerSplineConstraint_32_{1,3}`（4 个） | `0.001 * Saturate((1/360) * inv_dt)` | 常量 `0.001 / 12.0` (`8.333333e-5`, `0x3F15D867C0000000`) | `8.333333e-5`（完全一致） | 消除弯曲 XPBD 柔度下限随 `1/dt³` 发散（回归正确 `1/dt²`） |
| **Rule 4** | 同上 4 个弯曲约束着色器 | `Saturate((120.0 * dt_c)²)` | 常量 `1.0` | `1.0`（完全一致） | 消除 >120 fps 人工柔化悬崖 |
| **Rule 5** | `CS_SolvePerVertConstraint_{1,3,5,7}`（4 个） | `FMad(15*(FMin(2, u*0.6/255+1.2) - FMax(0, -u*0.6/255+0.8)), dt_c, lo)` | 常量 `1.0` | `0.5*(lo+hi) = 1.0`（全 `u∈[0,255]` 恒等） | 消除静止姿态 XPBD 弹簧刚度随 `dt` 线性漂移（避免 120 fps 下固有频率漂移 +25–58%） |
| **Rule 6** | `CS_EstimateStartPosition_{1,3}`（2 个） | `FMad(0.05, inv_dt, 10.0 + uitofp(iters))` | `1.5 + (10.0 + uitofp(iters))` | `0.05*30 + 10 + iters`（完全一致） | 使一次性 CutInit 静态平衡柔度与切镜单帧 `dt` 解耦 |
| **Rule 7 (CPU)** | EXE `0x04ed93fa..0x04ed946b`（`gta6_native_smh_exp_damping`） | `clamp(1 - k * dt, 1e-6, 1)`（写 `[smh_inst+0xa6]`/`[+0xc4]`） | `clamp(clamp(1 - k/30, 1e-6, 1)^(30 * dt), 1e-6, 1)` | `clamp(1 - k/30, 1e-6, 1)`（完全一致） | 替代 CPU 线性阻尼，实现 15–3000 fps 连续半群指数阻尼 |

### 2.2 双 Wave 25,905 着色器全量差异审计（[`05_shader_pack_diff_audit.txt`](../../build/runs/r56_hair_time_based/05_shader_pack_diff_audit.txt)）

- **全量编译**：`shader_compiler.exe` Wave64 **`25,905 / 25,905`（0 错）**、Wave32 **`25,905 / 25,905`（0 错）**，全部通过 `dxil.dll` 校验签名；`rpf9_cooker cook-shaders` + `verify-shaders` 0 `PRIV`、0 跨绑定碰撞、`G6PR rts0=557, gfx_progs=15944, comp_progs=2648`。
- **精确命中集合（Wave64 与 Wave32 完全一致）**：
  - **14 个变更 `smh_sim_*` 着色器**（`bad=[]`，`dxc -dumpbin` 确认旧 30 Hz 常量 0 残留）：
    - `CS_SolvePerSplineConstraint`（`smh_sim_{0,1,2,3}`：4 个）
    - `CS_WavePerSplineConstraint_32`（`smh_sim_{0,1,2,3}`：4 个）
    - `CS_SolvePerVertConstraint`（`smh_sim_{1,3,5,7}`：4 个）
    - `CS_EstimateStartPosition`（`smh_sim_{1,3}`：2 个）
  - **16 个不含 30 Hz `dt` 项的 `smh_sim_*` 着色器**：逐字节未变（`CS_CachePrevPosition`×2、`CS_CachePrevVelocity`×2、`CS_RestoreSimVelocity`×1、`CS_LodBlend`×1、`CS_InitSimBuffer`×4、`CS_SolvePerVertConstraint_{0,2,4,6}`×4、`CS_EstimateStartPosition_{0,2}`×2）。
  - **全部 `25,875` 个非 SMH 着色器**：**`0 / 25,875` 变更（100% 逐字节相同）**，`rect_gs_eq=True`，内嵌 `Sh#1`/`Sh#2` 逐字节相同。

### 2.3 F16 `dt` 精度与运行时步进架构（[`runtime/native/src/smh_hair.rs`](../../runtime/native/src/smh_hair.rs)）

- **IEEE-754 binary16 精度**：`g_inst_buf[+0x3c]` 在 `[1/3000, 1/15] s` 全区间均为规格化 F16，最大相对误差 **`< 0.0488%`**（`smh_hair::tests::f32_to_f16_roundtrip_sub_005pct_across_15_to_3000_fps` 覆盖 15–3000 fps 全过）。
- **逐渲染帧步进策略（零跨帧累加器、零保持帧）**：
  - **`dt <= 1/28 s`（`>= 28 fps`，含 30.00 fps `±1.5 ms` pacer 抖动）**：`k = 1`，直接用槽 0（`inst_idx`）按真实 `dt` 步进 1 次。
  - **`dt > 1/28 s`（真 `< 28 fps` 掉帧）**：帧内等分 `k = ceil(dt / (1/30)).clamp(2, 4)`，`dt_step = dt / k`（严格守恒 `k * dt_step == dt`）、`M_frame` 做等分 SE(3) 插值（单测精度 `< 1e-9`）、原生 `1× g_sim_buf`（`Step 0: prev -> cur` 用 `orig_key`，`Steps 1..k-1: cur -> cur` 原地用 `orig_key & 3`），步后补 1 次 `CS_CachePrevPosition(orig_key, slot 0)` 恢复 `cur.prev_pos = prev_frame.pos`，保证 TAA2 运动矢量覆盖完整渲染帧。
  - **暂停帧（`pass_mask & 0x40`）**：直走 RAGE 原生 `CS_CachePrevPosition -> CS_CachePrevVelocity -> CS_RestoreSimVelocity`（原生 `1× g_sim_buf` 零速度丢失、零运动矢量）。
  - **离屏切镜 Preroll（`flags_e8 & 1`）**：保留主机 `dt_0 = 1/30` 与 `fps_ratio = 1.0`，确保切镜稳定时长跨帧率一致。
- **EXE 补丁与显存**：删除 `smh_simbuf_alloc_2x_0x5701e98`、`smh_simbuf_budget_div2_0x5499e2f`、`smh_on_shutdown_0x2bd3ef2` 3 条补丁（恢复原生 `1× g_sim_buf`，**节省 `12.02 MiB` VRAM**），新增 `smh_exp_damping_0x4ed93fa` 1 条补丁（净 **`-2` 补丁，`1,294 -> 1,292`**；DLL 导出净 `-1`）。（注：第 56.1 轮 `18ecbe1` 已删去上述 `k >= 2` 尾部 `Phase B4` `CS_CachePrevPosition(slot 0)`，见 §6.1。）

### 2.4 与任务书口径的偏离及记录项（第 57 轮收口核实，不改代码）

1. **`DT_SINGLE_STEP_MAX = 1/28 s` 对任务书「`dt > 1/30` 才拆」的偏离与可达 `k` 值**：
   - **偏离与实测依据**：任务书口径为 `dt > 1/30 s` 触发拆分；主轮次 `33f323c` 将单步上限放宽至 `DT_SINGLE_STEP_MAX = 1/28 s`（`35.714 ms`，比 `1/30 s = 33.333 ms` 多 `+7.14%`）。依据是 30.00 fps `PresentPacer` 存在 `±0.5–1.5 ms` 抖动，在 `1/30 s` 严格阈值下初版 `POST_A30` 有 `50.2%` 正常 30 fps 帧被拆为冗余 `k = 2`；放宽至 `1/28 s` 后 `POST_A30` 降至 `5.9%`（`1,208 / 20,499`）`k = 2`，`POST_B1440` 为 `0.08%`（`30 / 37,126`），`r56_fix_B_1440p_unlocked` 为 `2.16%`（`664 / 30,799`）。所有 6+1 条物理公式均为 `dt` 的连续函数，单步 `35.714 ms` 下仍在稳定区。
   - **`k = ceil(dt / (1/30)).clamp(2, 4)` 实际可达值（源码 + 反汇编事实）**：RAGE `fwTimer::Update`（`0x022264d0`，见 [`TICK_AUDIT.md`](TICK_AUDIT.md)）将 `dt_game` 夹在 `[0x06847660] = 1/3000 s` 至 `[0x06159ec0] = 1/15 s`（`66.667 ms`），且 [`smh_hair.rs:190,199`](../../runtime/native/src/smh_hair.rs#L190-L208) 在 `resolve_dt_frame` 与 `plan_time_steps` 均执行 `clamp(1.0 / 3000.0, 1.0 / 15.0)`。因此在整个合法区间内：
     - `dt ∈ [1/3000, 1/28] s`（`0.333..35.714 ms`，`>= 28.00 fps`）：**`k = 1`**，`dt_step = dt`；
     - `dt ∈ (1/28, 1/15] s`（`35.714..66.667 ms`，`15.00..28.00 fps`）：`dt / (1/30) ∈ (1.07143, 2.0]`（在 IEEE-754 `f64` 中 `(1.0/15.0)/(1.0/30.0) == 2.0` 精确成立），故 `ceil` 恒等于 **`k = 2`**，`dt_step = dt / 2 ∈ (17.857, 33.333] ms`；
     - **`k = 3` 与 `k = 4` 在当前 `1/15 s` 上界下数学不可达**（`k = 3` 需 `dt ∈ (1/15, 1/10] s`，`k = 4` 需 `dt > 1/10 s`；`MAX_SUBSTEPS = 4` 仅为 5 槽实例缓冲 `step_slots[4]` 的防御性预留）。
2. **Rule 1 饱和边界（`s0 > 1.1976`）静态 DXIL 核验**：
   - 原式 `Saturate(FMad(dt_c, -9.9, 1.165)) * s0` 与新式 `Saturate(exp2(log2(max(0.835 * s0, 1e-6)) * (30 * dt_c)))` 仅在 `0.835 * s0 > 1.0`（即 `s0 > 1.1976`）时可能存在饱和差异。
   - 逐一静态回溯全部 **8/8** 个命中 Rule 1 的 Spline 约束着色器（Wave64 与 Wave32 双份反汇编：`smh_sim_{0..3}:CS_SolvePerSplineConstraint` 与 `smh_sim_{0..3}:CS_WavePerSplineConstraint_32`）确认：**全部 8 个着色器中 `s0` 的唯一生成链完全一致**——从打包整型字段取出低 8 位 `and i32 %val, 255`（无符号整数 `0..=255`）→ `uitofp i32 to float` → `fmul float 0x3F70101020000000 (= 1.0 / 255.0 = 0.00392156886)`（例如 w64 `smh_sim_0:CS_SolvePerSplineConstraint` `L495..L500`、`smh_sim_1:CS_SolvePerSplineConstraint` `L466..L468`、`smh_sim_2` `L448..L450`、`smh_sim_3` `L476..L478` 及对应 `WavePerSplineConstraint_32`）。
   - 结论：**`s0 ∈ [0.0, 1.0]` 严格有界，故 `0.835 * s0 ∈ [0.0, 0.835] < 1.0` 恒成立，`s0 > 1.1976` 数学不可达**，该饱和边界差异不会在任何 `u8` 输入上触发。
3. **`dt_inst` 逐实体时间缩放覆盖在正常路径不再生效（已登记 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)）**：
   - 热修前主轮次 `33f323c` 在 `|dt_inst_raw - dt_game| > 25%` 时使用 `dt_inst_raw`（`POST_B1440` 中有 `4,888 / 37,126` 实例帧走 `dt_inst`）；第 56.1 轮 `18ecbe1` 将 `resolve_dt_frame`（`smh_hair.rs:182`）改为 `dt_game > 1e-4` 恒用 `dt_game`（`r56_fix_B_1440p_unlocked` 实测 `dt_f_used_dt_game_cnt = 30,799`、`dt_f_used_dt_inst_cnt = 0`、`dt_f_over_dt_game_ratio = 1.00000`）。
   - 依据：实测 RAGE 的 `smh_inst[+0x3c]`（`dt_inst_raw`）为跨帧 EMA 滞后平滑值，帧耗时抖动时与本帧真实位移 `M_frame` 的真实帧间隔 `dt_game` 偏差达 `±35%`，既破坏等分时间守恒又注入虚假惯性冲量；若未来需要恢复逐实体时间缩放（如局部慢动作），需另行接入未平滑的真实每实体缩放系数，本轮不改代码。
4. **固定回归帧「是为了我妈才偷的」独立复算包**：
   - 已将 Xbox 参考图、3 张 PC 实测输入图（`57303ef` / R56 主轮 / 锁定 `18ecbe1`）、独立复算脚本与校验报告统一归档至 [`build/runs/r56_closeout/regression_frame/`](../../build/runs/r56_closeout/regression_frame/)（见 §6.2 路径与 SHA-256）。

---

## 3. 离线单测、PSO 预热与 Wave32 WARP Debug+GBV 门禁

1. **离线单测**：
   - `cargo test --release --offline --locked -p gfx10_dxil smh_time_reparam`：**3/3 PASS**
   - `cargo test --release --offline --locked -p gfx10_dxil emit::bitcode::opt::tests`：**33/33 PASS**
   - `cargo test --release --offline --locked -p gta6_native smh_hair`：**4/4 PASS**（SE(3) 拆分、F16 15–3000 fps 精度、指数阻尼 30Hz 锚点与半群不变性、零保持帧步进与时间守恒）
   - `cargo test --release --offline --locked -p gta6_native diag_hair_tick`：**8/8 PASS**（含真实重烘 `assets/shaders.comp_names.w64.tsv` 全量校验）
2. **PSO 预热与 `--check`（`queue.ps1`、`WinSta0\gta6-bench`）**：
   - RX 9070 Wave64（PRE/POST HC `0.01/0.01 ms PASS`）：增量 `CS hit=2551/new=14 GM hit=93807/new=1 failed=0`（7.3s）→ **`CHECK v6 build\pso_cache_w64_v6.bin: CS=2648/2648 (miss=0) GM=93808/93808 (miss=0)`**（`EXIT=0`）。
   - WARP Wave32：全部 10 个非 Wave32 强制修改 SMH 着色器编译通过（仅既有的 1,243 个 Wave32>4 着色器报 WARP 限制 `iq_id=622`）。
3. **Wave32 WARP Debug+GBV 门禁（`WinSta0\gta6-bench verified=HDESK+PEB`）**：
   - `r56_warp_w32_debug_gbv`（180s，`387df85`）：`ExitCode=0`，`PC manifest SHA-256 OK`，`G6CN1 wave=32`，**`D3D12_DEBUG_SUMMARY: total=0`**。
   - `r56_warp_w32_3d_gbv`（300s，`387df85`）：`ExitCode=0`，`D3D12_DEBUG_SUMMARY: total=0`，`COM_REFCOUNT_AUDIT pso mismatch_objs=0`。
   - `r56_warp_w32_fix_gbv`（75s，`33f323c` 最终锁定 DLL）：`ExitCode=0`，**`D3D12_DEBUG_SUMMARY: total=0`**（`warp_id622_wave32_gt4=1242`），`COM_REFCOUNT_AUDIT pso mismatch_objs=0`。
   - 注：额外尝试的无 GBV WARP `r56_warp_w32_3d_dbg` 在切入 3D 瞬间触发既有的 WARP `iq_id=622` 空 PSO 解引用（`0x0248c33b SetPipelineState(NULL)`，`D3D12SDKLayers.dll+0xae2fd`），与 `smh_hair` 无关（该限制导致 WARP 门禁照例在启动/加载阶段验证）。

---

## 4. RX 9070 真卡改造前后完整实测对比（热修前主轮次 `84cd1e4` / `387df85` / `33f323c`）

> **所属构建声明**：本节（§4.1、§4.2、§4.3）中全部「AFTER (R56)」与 `r56_post_*` 数据均属于**第 56 轮热修前主轮次构建**（`84cd1e4` / `387df85` / `33f323c`，`gta6_native.dll` SHA-256 `99257A67...`）；**当前最终锁定构建（第 56.1 轮热修 `18ecbe1`，`gta6_native.dll` SHA-256 `A4CBC01E...`）**的 1440p Diag-OFF、GPU 分析器、遥测、监狱对照与固定回归帧数据统一见 §6.2。
> 全部真卡运行均经 `<gpu-queue>/queue.ps1 -Run -Owner native-port` 排队，每趟前后均通过 `gpu_healthcheck 100 PASS (0.01–0.02 ms)`，并全部在隔离隐藏桌面 `WinSta0\gta6-bench (verified=HDESK+PEB)` 执行。原始证据目录：`build/runs/r56_hair_time_based/{before_57303ef,after_r56,video}/`。

### 4.1 开放世界 A / B / C 保持帧、求解器派发率与 `fwTimer` 9 域对比（`r54_tick`，`t_settle=2..32s`）

| 组别 | 实际帧率 | `status` | `normal_3d` 实例帧 | `n_steps=0`（保持帧） | `hold_ratio` | `n_steps` 分布 | `SolvePerVert`（`/f` / `/s`） | `CachePrev(hold)` `/s` | `slot 22` 绑定（`null/unk`） | 9 个 `fwTimer` `d_ms/wall` |
|---|---:|---|---:|---:|---:|---|---|---|---|---|
| **BEFORE A30** (`r55_v2`) | 30.000 fps | `OK` | 20,516 | 462 | 2.25% | `0:462, 1:19640, 2:414` | `22.77/f` / `683.8/s` | `15.4/s` | `84,817` (`0/0`) | `1.0000` |
| **AFTER A30** (`r56_post`) | **30.000 fps** | `OK` | 20,499 | **`0`** | **`0.00000`** | `1:19291 (94.1%), 2:1208` | `24.20/f` / `726.7/s` | **`0.0/s`** | `89,272` (`0/0`) | **`1.0000`** |
| **BEFORE B1440** (`r55_v2`) | 46.229 fps | `OK` | 31,371 | 10,527 | 33.56% | `0:10527, 1:20809, 2:35` | `15.07/f` / `697.5/s` | `351.9/s` | `95,994` (`0/0`) | `0.9995..1.0000` |
| **AFTER B1440** (`r56_post`) | **54.442 fps** | `OK` | 37,126 | **`0`** | **`0.00000`** | **`1:37096 (99.92%)`**, `2:30` | **`22.77/f` / `1,240.1/s` (`1.81×`)** | **`0.0/s`** | `134,794` (`0/0`) | **`0.9998..0.9999`** |
| **BEFORE C720** (`r55_v2`) | 48.043 fps | `OK` | 32,576 | 11,802 | 36.23% | `0:11802, 1:20759, 2:15` | `14.44/f` / `694.0/s` | `393.9/s` | `97,022` (`0/0`) | `0.9998` |
| **AFTER C720** (`r56_post`) | **55.642 fps** | `OK` | 38,273 | **`0`** | **`0.00000`** | **`1:38213 (99.84%)`**, `2:60` | **`22.98/f` / `1,279.4/s` (`1.87×`)** | **`0.0/s`** | `138,352` (`0/0`) | **`0.9999`** |

> **关键核验**：
> 1. **保持帧彻底归零**：全部三组 `normal_3d` `n_steps = 0` 均为 **`0`**（`hold_ratio = 0.00000`，此前 B/C 分别为 33.56%/36.23%）。
> 2. **求解频率严格跟随渲染帧率**：`CS_SolvePerVertConstraint` 速率由恒定 ~`684–697/s` 变为随渲染帧率线性扩展（`B1440`: `1,240.1/s`, `1.81×` 对齐 `54.44/30.0 = 1.815×`；`C720`: `1,279.4/s`, `1.87×` 对齐 `55.64/30.0 = 1.855×`）。
> 3. **异常与 `AGENTS.md §6.4` 闭环记录**：初跑 `r56_post_C_720p_unlocked`（`387df85`）在 `t_settle=3.76s` 触发既有的 R18 `1280×720` GFX/ACE `DeviceRemoved (0x887a0006)` 熔断（`Q_COPY_0`/`Q_TEX_COPY` `stall=0ms`，详见 [`PERF_TABLES_R18.md`](PERF_TABLES_R18.md) §7.3）；同期在初版 `POST_A30` 中发现 30.00 fps pacer 抖动引发 50.2% 冗余 `k=2` 拆分。严格按 `AGENTS.md §6.4` 修复 `smh_hair.rs`（`DT_SINGLE_STEP_MAX = 1/28 s`，提交 `33f323c`）并在 `C_720p` 加入低开销 `GTA6_DIAG_SYNC_RING=1` 诊断 → 重过 WARP 75s Debug+GBV（`total=0`）→ 体检 `0.01 ms PASS` 后复跑 `A30` 与 `C_720p` 均 `ExitCode=0` 一次通过。

### 4.2 纯 Diag-OFF 稳态帧耗时（`AGENTS.md §4`）与 `[3C]` SMH GPU Pass 开销（热修前主轮次 `387df85` / `33f323c`；锁定构建 `18ecbe1` 见 §6.2）

| 测试项（2560×1440 1.0x） | BEFORE (`57303ef`) | AFTER (R56 主轮 `33f323c`) | 变化 |
|---|---:|---:|---:|
| **纯 Diag-OFF 开放世界稳态** (`r54_tick`, `t_settle=2..32s`) | `21.860 ms/f` (`45.75 fps`), 1% low `49.33 ms`, `>33.3=70` | **`18.464 ms/f` (`54.16 fps`)**, 1% low `38.25 ms`, `>33.3=18` | 无劣化（`-3.40 ms/f`） |
| **过场 GPU 分析器整帧** (`newgame`, `t_anc=6..36s`) | `17.77 ms/f` (`56.26 fps`) | **`17.62 ms/f` (`56.75 fps`)** | `-0.15 ms/f` |
| **过场 `[3C]` SMH GPU 合计** | `0.060 ms/f` (`SolvePerVert 0.041` + `Wave32 0.019`) | **`0.089 ms/f`** (`SolvePerVert 0.064 [4.13/f]` + `Wave32 0.025 [4.13/f]`) | **`+0.029 ms/f`**（整帧 0.16%） |
| **开放世界 GPU 分析器整帧** (`r54_tick`, `t_anc=6..36s`) | `20.61 ms/f` (`48.52 fps`) | **`20.71 ms/f` (`48.28 fps`)** | `+0.10 ms/f` |
| **开放世界 `[3C]` SMH GPU 合计** | `0.072 ms/f` (`Vert 0.040` + `Spline 0.016` + `Cache 0.016`) | **`0.116 ms/f`** (`Vert 0.056 [24.0/f]` + `Spline 0.023 [1.74/f]` + `Wave32 0.021 [22.3/f]` + `Cache 0.016 [26.0/f]`) | **`+0.044 ms/f`**（整帧 0.21%） |
| **运行时搬运与零目标桥指标**（`B_off` + 两趟 `profile_report`） | `upring=0, big0_cp=0, reup=0, dyncbv=0, fresh_pso=0, VA=0` | **`upring=0.0M, big0_cp=0.00M/f, reup=0, nat_desc=(0,0), dyncbv=0, fresh_pso=0, VA=0, d3d12_errors=0`** | 全零保持 |

> 注：上表「AFTER (R56 主轮 `33f323c`)」为 12:47–12:49 时段（`DXGI LOCAL VRAM Budget = 12,930..15,420 MiB`，`over_budget=false`）的热修前数据；锁定构建 `18ecbe1` 的实测与第 57 轮复跑/有界定位（含宿主机 `DXGI LOCAL VRAM Budget` 收缩至 `11,456..11,530 MiB` 及 `[3C]` SMH 仅增 `+0.019 ms/f` 的证据）见 §6.2。

### 4.3 过场发丝动力学、15 Hz 闪动频谱、原生高帧流畅度与并排视频对比

全部过场动态指标基于 `.pts.tsv` 实测时间戳并按 **`Cut2` 切镜精确对齐（误差 `< 16 ms`）**（数据见 [`07_hair_roi_dynamics.json`](../../build/runs/r56_hair_time_based/07_hair_roi_dynamics.json)）：

1. **同构建跨帧率一致性（30.00 fps vs ~51 fps 不锁帧 1440p，Shot 2 & Shot 3 纯发丝 ROI vs 刚体基准 ROI）**：
   - `POST_R56_30_vs_1440`（0% 保持帧、纯变长 `dt`）：
     - `Lucia_Hair_R`：`r_dyn = 0.9630 / dyn = 3.24`（优于原版未修 `STOCK_OLD` `0.9469 / 3.75`）
     - `Lucia_Hair_Top`：`r_dyn = 0.9603 / dyn = 1.47`
     - `Jason_Hair`（帽下后发）：**`r_dyn = 0.9692 / dyn = 1.75`**（与 `PRE_FIX30` `0.9699` 持平，显著优于原版 `0.9285 / 2.27`）
     - `Lucia_Ponytail`（Shot 3 马尾）：**`r_dyn = 0.9523 / dyn = 2.59`**（`dyn` 与同帧刚体面部基准 `ProfileFace_ref 0.9688 / 2.59` 完全持平）
     - 同帧刚体基准：`Lucia_Face_ref = 0.9808 / 2.15`、`Lucia_Hand_ref = 0.9908 / 2.70`。
   - 注：`Lucia_Hair_L` 框（`42..86, 48..152`）左缘含背景夜间闪烁红灯，故三组（含 `PRE_FIX30`）该框 `r_dyn` 均为 `0.66–0.68`。
2. **15 Hz 空间频谱能量（Shot 2 `0.30..3.30s @ 30 Hz`，目标 `≤ 8.0%`）**：
   - `POST_R56_A30`：`Lucia_Hair_L 0.19% (p95 0.58%)`、`Lucia_Hair_R 0.18%`、`Lucia_Hair_Top 0.15%`、`Jason_Hair 0.26%`（低于 `PRE_FIX30_A30` 的 `0.44%/0.30%/0.17%/0.26%`）。
   - `POST_R56_1440`：`Lucia_Hair_L 0.19% (p95 0.54%)`、`Lucia_Hair_R 0.20%`、`Lucia_Hair_Top 0.16%`、`Jason_Hair 0.27%` —— **零 15 Hz 闪动**。
3. **原生高帧率发丝帧间流畅度（~51 fps 不锁帧 1440p，验证消除 30 Hz 保持帧交替卡顿拍频）**：
   - `Lucia_Hair_L`（`PRE_FIX30_1440` → `POST_R56_1440`）：帧间速度 lag-1 连续性 **`+0.459 -> +0.582`（`+26.8%`）**，高频 Nyquist 交替拍频能量（`35–50% fps`） **`19.4% -> 12.3%`（`-36.6%`）**，帧间速度抖动比 `0.327 -> 0.290`（`-11.3%`）。
   - `Lucia_Hair_R`：`r_lag1 +0.646 -> +0.686`，`e_nyq 11.9% -> 9.9%`（`-16.8%`），`jit 0.303 -> 0.290`。
   - `Jason_Hair`：`e_nyq 2.7% -> 2.2%`，`jit 0.273 -> 0.265`。
4. **固定回归帧与戴帽碰撞目检**：
   - 固定回归帧 `"是为了我妈才偷的"`（`t_anc=51.0s`，`out_f03020_t51.0s.png`）：vs BEFORE（`out_f03154_t51.0s.png`）`PSNR = 32.43 dB / MAE = 3.26`；vs Xbox 实机参考图 **`PSNR = 24.29 dB / MAE = 4.85`**（BEFORE vs Xbox 为 `24.29 dB / MAE = 5.19`）；目检 Lucia 披肩发与 Jason 棒球帽下长发自然无穿模、无爆飞。
   - 开放世界戴帽近景（`drive_20261212_170604` 5 张连拍，`t_settle=2.15..8.14s`）：拼图 [`hat_before_after.png`](../../build/runs/r56_hair_time_based/hat_before_after.png) 全部 5 组对比目检零穿模。
5. **按 `Cut2` 精确对齐的 5 份带标签并排 MP4 对比视频**（`build/runs/r56_hair_time_based/video/`）：
   - `sbs_30fps_full.mp4` / `sbs_30fps_crop.mp4`（R17 固定 30 Hz vs R56 变长 `dt`，Console-30）
   - `sbs_1440p_unlocked_full.mp4` / `sbs_1440p_unlocked_crop.mp4`（R17 固定 30 Hz 34% 保持帧 vs R56 逐帧变长 `dt` 0% 保持帧，1440p 不锁帧）
   - `sbs_post_30fps_vs_1440p_crop.mp4`（R56 同构建 30 fps vs ~56 fps 不锁帧直比）

---

## 5. 架构守卫与诚实未测项

> **所属构建说明**：以下 `runtime/ 81,620` 为热修前主轮次（`33f323c` / `b1a3677`）守卫输出；最终锁定构建 `18ecbe1` 为 `runtime/ 81,584`（净 `-36` 行，见 §6.2）。未测项适用于包含第 56.1 轮与第 57 轮收口在内的当前锁定构建。

- **`bridge_guard.py --report`（热修前主轮次 `33f323c`）**：`runtime/` 总行数 **`81,620`**（较 R55 `81,694` 净 **`-74` 行**）、桥特征标记 **`5`**（`DepthUavBlitter: 5`）、EXE 补丁 **`1,292`**（较 R55 `1,294` 净 **`-2`**）、`R2 剩余 = 2`；`--check-inventory` 退出码 **`0`**。
- **诚实未测项（不作未经实测之宣称）**：
  1. **120–240 FPS 极高帧实机目检**：本机 RX 9070 在 1440p/720p `r54_tick` 场景受 CPU/固定 GPU 开销制约实测为 `54.4–55.6 fps`（局部过场达 `86.6 fps`）；120–3000 fps 仅通过离线数学推导、DXIL IR 核验与 Rust 单元精度测试覆盖，尚未在 >120 fps 真卡实机画面上目检。
  2. **开放世界长发角色（Lucia）佩戴帽子的手玩碰撞组合**：本次实测覆盖过场中 Jason 棒球帽 + 后脑长发与 Lucia 披肩发、以及开放世界 `drive` 存档中 Jason 反戴棒球帽 5 连拍；开放世界换装长发 + 戴帽剧烈甩头组合尚未手工跑测。
  3. **持续 `< 28 fps`（如人为锁 20 fps）长时间视觉录屏**：`k = 2` 路径已在热修前 `POST_A30`（`1,208` 次）、`POST_B1440`（`30` 次）、`POST_C720`（`60` 次）及锁定构建 `r56_fix_B_1440p_unlocked`（`664` 次，已删损坏 `Phase B4`）上经真卡实运行且零错误，但未单独录制 20 fps 过场并排视频。
  4. **NVIDIA / Intel 真实硬件（Wave32 路径真机执行）**：Wave32 重编与 14/14 差异审计、WARP Wave32 Debug+GBV 门禁已通过（排查期间的 3 次 WARP Wave64 错配 panic 已逐条溯源，见 §6.3），但尚未在 NVIDIA / Intel 独立显卡上实机运行 3D。
  5. **7 路线全量性能表与干净显存预算下 Diag-OFF 复核**：本轮按任务范围未跑全 7 路线基准；锁定构建第 57 轮复跑期间宿主机 `DXGI LOCAL VRAM Budget` 处于 `11.46–11.53 GiB`（超预算 `+518.5 MiB`），详见 §6.2 与 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)。

---

## 6. 第 56.1 轮热修（F9 手玩旋转镜头毛发周期性炸飞根因定位与修复）

### 6.1 问题现象与根因实锤（100% 静态反汇编 + X 射线实证）

- **手玩反馈**：用户手玩 R56（`b1a3677`）转动镜头时，头发在运动过程中周期性炸飞。
- **根因定位（`1× g_sim_buf` 阶段序 RAW/WAR 冒险，R56 `387df85` 引入）**：
  - 原版 `0x04ed8dc0` 每帧通过跨工作线程 `lock xadd [0x07c17598], ecx` 从 `0` 递增分配 `cur_slot`（`task+0x8c`），导致本帧 `cur` 与上帧 `prev` 槽位在原生 `1× g_sim_buf` 上常态重叠（`GTA6_DIAG_SMH_DUMP` X 射线实测：当转镜头导致其他 NPC 入镜/出生/切 LOD 时，对 Lucia `18,480` 顶点的 `prev` 槽单帧重叠高达 **`5,819`** 顶点）。
  - 原版 Xbox RAGE（`0x02bd65c4..0x02bd6fbd`）依赖严格的 4 阶段 `1× g_sim_buf` 无冲突调度：**① `CS_CachePrevPosition`**（读 `prev[+0..+11]` 写 `cur[+12..+23]`）→ UAV 屏障 → **② `CS_SolvePerVertConstraint`**（读 `cur[+12..+23]` 与 `prev[+24..+29]`，写 `cur[+0..+11]` 与 `cur[+30..+35]`，保留 `cur[+24..+29]`）→ UAV 屏障（此后上帧 `prev` 100% 死亡）→ **③ `CS_InitSimBuffer` / `CS_EstimateStartPosition`**（覆写全部 36B `cur`）与 `CS_SolvePerSplineConstraint` / `CS_WavePerSplineConstraint_32`（仅互不重叠 `cur`）→ UAV 屏障 → **④ `CS_LodBlend`** → UAV 屏障。
  - R17（`57303ef`）因使用 `2× g_sim_buf` 将 `Phase A`（`InitSimBuffer` + `EstimateStartPosition`）放在 `B1/B2` 之前无害；**R56（`387df85`）撤回 `2× g_sim_buf` 恢复原生 `1× g_sim_buf` 时未同步将 `Phase A` 移回 Step 0 `B2` 之后**，导致任何背景 NPC 入镜/出生/切 LOD 触发 `pass_mask & 0x06` 时，`Phase A` 先于 `B1/B2` 覆写 Lucia 正在被读取的 `prev.pos`/`prev.vel`，在锁 30.00 fps 静止站立及旋转镜头下均引发 30 cm 级爆发式炸毛。
- **同期发现并一并修复的 3 项关联缺陷（仅改 [`runtime/native/src/smh_hair.rs`](../../runtime/native/src/smh_hair.rs)，净 `-36` 行，0 着色器改动、0 EXE 补丁改动、保留 `1× g_sim_buf` 与 `-12.02 MiB` 省显存）**：
  1. **恢复原生 `1× g_sim_buf` 阶段序**：将 `Phase A`（`InitSimBuffer` / `EstimateStartPosition`）严格移至 Step 0 `B1/B2` UAV 屏障之后（`prev` 读完失效后执行）。
  2. **删除 `1× g_sim_buf` 上损坏的 `Phase B4`**：原 `k >= 2`（`< 28 fps`）尾部的 `CS_CachePrevPosition(slot 0)` 在 `B2`/`Phase A` 已覆写 `prev.pos` 后再次读取 `prev.pos`，向 `cur.prev_pos` 注入错乱/其他 NPC 顶点污染 TAA2 运动矢量，现已移除。
  3. **修复暂停帧 `E1/E2/E3` 序与 `Phase D` 尾部 UAV 屏障**：将暂停实例 `E1 (CachePrevPosition)` 并入 Step 0 `B1`、`E2 (CachePrevVelocity)` 并入 Step 0 `B2`（在 `prev` 被覆写前执行），`E3 (RestoreSimVelocity)` 移至 Step 0 `B2` 后，并为 `Phase D (CS_LodBlend)` 补齐尾部 `rage_cl_barrier_uav`。
  4. **修复 `resolve_dt_frame` 过期 EMA 回退**：去除原 `|dt_inst_raw - dt_game| > 25%` 拒绝分支（该分支在开放世界不锁帧下于 `13.2%–22.3%` 帧中误抛真实 `dt_game`、注入滞后 EMA `dt_inst_raw` 导致 `+37%/-35%` 惯性冲量误差），改为 `dt_game > 1e-4` 恒用权威 `fwTimer::sm_fTimeStep`，仅 `dt_game <= 1e-4` 时回退 `dt_inst_raw`。

### 6.2 锁定构建（`18ecbe1`）与全量验证证据（`build/runs/r56_f9_fix/` & `build/runs/r56_closeout/`）

- **最终锁定产物 SHA-256（提交 `18ecbe1`）**：
  - `gta6_native.dll`（`3,927,552 B`）：`A4CBC01EB0F98AC4735E475975635C6763ECB7F58370D09228C8F0F8AAB4EDBB`（unlink-before-copy 同步部署至 `assets/`、`build/`、`build/assets_warp_w32/`，三处逐字节一致）
  - `assets/gta6pc.exe`（`120,241,664 B`）：`F2B735904F65C030D84213E316082F11D91F04B143A21E2AF1BCEEA6595B3BD4`（与主轮次一致，未变动）
  - `assets/shaders.rpf`（w64，`679,144,496 B`）：`7B2BFEA080E7F2C668E9F23359A6C8B31BFC973B8ED8E564F5CA9B916C133F8B`（与主轮次一致，未变动）
  - `assets/shaders.w32.rpf`（w32，`693,824,560 B`）：`DD6CC81E0A21BE2E6E059B1326669C9C8349151F68432B469F60EA438E9C0C5D`（与主轮次一致，未变动）
- **离线单测与热修后 Wave32 WARP 75s Debug+GBV 门禁归档**：
  - 离线单测：`smh_hair` **4/4 PASS**、`diag_hair_tick` **8/8 PASS**、`gfx10_dxil::smh_time_reparam` **3/3 PASS**。
  - Wave32 WARP 75s Debug+GBV 门禁（2026-12-20 `17:52:36..17:53:52`，`pid=43748`，运行于 `build/assets_warp_w32/gta6pc.exe` + 锁定 DLL `A4CBC01E...`，`WinSta0\gta6-bench verified=HDESK+PEB`）：已完整归档至 [`build/runs/r56_f9_fix/warp_gate/`](../../build/runs/r56_f9_fix/warp_gate/)（含 [`gta6_native_warp_w32_smh_diag.log`](../../build/runs/r56_f9_fix/warp_gate/gta6_native_warp_w32_smh_diag.log)、[`gta6_native_warp_w32_smh_diag.desktop.log`](../../build/runs/r56_f9_fix/warp_gate/gta6_native_warp_w32_smh_diag.desktop.log)、[`env_snapshot-20261220-175237-43748.txt`](../../build/runs/r56_f9_fix/warp_gate/env_snapshot-20261220-175237-43748.txt)，同时保留 `build/` 根目录原件），**`ExitCode = 0`**、`75.107 s` 正常退出、**`D3D12_DEBUG_SUMMARY[WATCHDOG_MAX_SECONDS]: total=0 distinct_ids=0 warp_id622_wave32_gt4=1242 by_id=[]`**、`COM_REFCOUNT_AUDIT pso mismatch_objs=0`。
- **RX 9070 真卡改造前后监狱旋转镜头与站立对照（4 趟全部 `ExitCode=0`，PRE/POST HC `0.01–0.05 ms PASS`，`WinSta0\gta6-bench`）**：
  - `cell_v6_unlocked_fix`（3 圈 360° 转镜头不锁帧）：改前 `strip_v6_unlocked_176.png`（`#194..#198`、`#205..#207` 全脸爆飞）→ 改后 [`strip_v6_unlocked_fix_t39.png`](../../build/runs/r56_f9_fix/visual_compare/strip_v6_unlocked_fix_t39.png) 与全段 60 格密采样 [`grid_v6_unlocked_fix_all.png`](../../build/runs/r56_f9_fix/visual_compare/grid_v6_unlocked_fix_all.png)（覆盖 711 帧 / 3 圈完整旋转）**0 次炸毛**。
  - `cell_v6_30fps_fix`（3 圈 360° 锁 30 fps）：改前 `strip_v6_30fps_124.png`（`#149..#155` 连续 7 帧炸毛）→ 改后 [`strip_v6_30fps_fix_t39.png`](../../build/runs/r56_f9_fix/visual_compare/strip_v6_30fps_fix_t39.png) **0 次炸毛**。
  - `cell_v5_30fps_fix` / `cell_v5_unlocked_fix`（窗边站立，头颈发丝 ROI `(180,120,760,960)` 帧间跳变 `p99_max`）：锁 30 fps **`145.0 -> 41.0`（`-71.7%`）**（`p99_med 39.0 -> 18.0`，[`grid_v5_30fps_fix_all.png`](../../build/runs/r56_f9_fix/visual_compare/grid_v5_30fps_fix_all.png) 43/43 格稳定）；不锁帧 **`125.0 -> 34.0`（`-72.8%`）**（`p99_med 28.0 -> 14.0`，[`grid_v5_unlocked_fix_all.png`](../../build/runs/r56_f9_fix/visual_compare/grid_v5_unlocked_fix_all.png) 49/49 格稳定）。
- **RX 9070 真卡 1440p 开放世界与过场回归 + 第 57 轮收口 1 复跑与有界定位（`build/runs/r56_f9_fix/` & `build/runs/r56_closeout/`，全部 `ExitCode=0`、PRE/POST HC `0.01–0.03 ms PASS`、`WinSta0\gta6-bench verified=HDESK+PEB`）**：
  - **纯 Diag-OFF 开放世界 `r54_tick`（`t_settle=2..32 s`）历次对照（独立复算见 [`B_off_rerun_summary.txt`](../../build/runs/r56_closeout/B_off_rerun_summary.txt)）**：

| 跑次（2560×1440 1.0x 纯 Diag-OFF） | 时段 | 构建 | `n` | 均值 / fps | 1% low（最慢 `ceil(1%)`） | `>33.3 ms` | 中位 / p90 / p99 / max (ms) | `SystemRAM avail` | 搬运量 / 错误 |
|---|---|---|---:|---:|---:|---:|---|---:|---|
| `r55_v2_B_off_1440p` | 10:30 | R55 (`57303ef`) | 1,372 | `21.860 ms / 45.75 fps` | `49.330 ms (20.27 fps)` | `70` | `20.56 / 29.15 / 42.06 / 58.12` | `23.01 GiB` | 全 0 |
| `r56_post_B_off_1440p` | 12:47 | R56 主轮 (`33f323c`) | 1,624 | `18.464 ms / 54.16 fps` | `38.250 ms (26.14 fps)` | `18` | `17.80 / 22.70 / 34.26 / 47.25` | `24.27 GiB` | 全 0 |
| `r56_fix_B_off_1440p` | 18:03 | 锁定 (`18ecbe1`) | 1,424 | `21.062 ms / 47.48 fps` | `57.084 ms (17.52 fps)` | `41` | `19.99 / 26.64 / 43.07 / 116.82` | `22.37 GiB` | 全 0 |
| **`B_off_rerun1`**（收口 1 第 1 趟） | 20:11 | 锁定 (`18ecbe1`) | 1,372 | **`21.866 ms / 45.73 fps`** | **`61.981 ms (16.13 fps)`** | **`54`** | `20.51 / 28.12 / 44.98 / 98.78` | `21.00 GiB` | 全 0 |
| **`B_off_rerun2`**（收口 1 第 2 趟） | 20:14 | 锁定 (`18ecbe1`) | 1,365 | **`21.988 ms / 45.48 fps`** | **`59.629 ms (16.77 fps)`** | **`52`** | `20.96 / 28.32 / 44.83 / 92.94` | `22.04 GiB` | 全 0 |

  - **收口 1 判定与有界定位（`B_off_rerun1` / `B_off_rerun2` 均 `>= 20.5 ms` → 执行唯一 1 趟 GPU 分析器 `B_prof_1440p` + 静态逐条审查，详表见 [`localization_prof_smh_diff.txt`](../../build/runs/r56_closeout/localization_prof_smh_diff.txt)）**：
    1. **GPU 分析器对照（`B_prof_1440p` [`profile_report.txt`](../../build/runs/r56_closeout/B_prof_1440p/profile_report.txt) vs §4.2 `r56_post_ow_prof_1440p`，均 `t_anc=6.0..36.0s`）**：
       - **SMH 并非根因**：`[3C]` `smh_sim_*` GPU 合计仅 **`0.116 -> 0.135 ms/f`（`+0.019 ms/f`）**——`CS_SolvePerVertConstraint` `0.056 (24.01/f) -> 0.068 (26.02/f)`、`CS_SolvePerSplineConstraint` `0.023 (1.74/f) -> 0.027 (2.04/f)`、`CS_WavePerSplineConstraint_32` `0.021 (22.28/f) -> 0.023 (23.98/f)`、`CS_CachePrevPosition` `0.016 (26.01/f) -> 0.017 (26.02/f)`（删除 `B4` 后精确 `CachePrev == SolvePerVert == 26.02/f`，与 `r56_fix_B_1440p_unlocked` `31,463 == 31,463` 一致）；`[4]` Top-30 CPU 热点中 `smh_hair` 出现 **`0` 次**；`[5]` 原生 D3D12 桥开销 **`0.00 ms/f`**。
       - **真实慢化来源实证（`[2D]` 宿主机 `DXGI LOCAL VRAM Budget` 收缩触发 WDDM 超预算换页）**：`B_prof_1440p`（20:17，整帧 `27.45 ms/f` vs 12:49 `20.71 ms/f`，`+6.74 ms/f`）中游戏自身 `DXGI LOCAL VRAM Usage` 反而比 12:49 **低 `-37.3 MiB`**（`max 11,978.4` vs `12,015.7 MiB`），但宿主机分配给游戏的 **`DXGI LOCAL VRAM Budget` 由 `12,929.9..15,419.5 MiB`（`over_budget=false, 0/1,449` 帧）骤降至 `11,455.8..11,530.2 MiB`（`over_budget=true, 585/1,094` 帧 = `53.5%`, `max_delta=+518.5 MiB`）**。由此引发的 WDDM 显存降级令全部无关渲染/RTAS/计算 pass 普涨（`[3C]` 总 GPU 和 `18.145 -> 21.781 ms/f [+3.636 ms]`，`Global GPU Busy Union 16.834 -> 20.491 ms/f [+3.657 ms]`：`BilateralGrid +0.275`、`ScreenProbes_ActivateRays +0.188`、`RTAS BLAS +0.341`、`shader_binning_utils +0.133`、`Other Raster 2RTV+DSV +0.109`、`SkyView +0.094`、`DepthPrepass +0.072`、`SwapChain Blit 0.039 -> 0.072 ms`），并伴随 `GPU Idle` `3.878 -> 6.961 ms/f (+3.083 ms)` 与 DirectStorage 解压 CPU `12.303 -> 19.752 ms/f`。
    2. **静态逐条审查 `git show 18ecbe1 -- runtime/native/src/smh_hair.rs`（全部 6 处改动对每帧开销影响）**：
       - **将 `Phase A` 移至 Step 0 `B2` 屏障后**：**不会增加**（原 `Phase A` 末尾有独立 UAV 屏障，移后无 `has_cut_step0_solve` 时与 `B3` 共用尾屏障，反减少 1 次 UAV 屏障，且派发次数不变）。
       - **`total_steps` 扩展含 `has_cut_init_or_est || has_paused`**：**不会增加正常帧开销**（正常 3D 帧 `max_steps >= 1`，`max_steps.max(1) == max_steps` 无多跑步；仅全 CutInit/Paused 帧原已执行独立块，且各阶段有 `did_cache`/`did_solve_or_pvel`/`did_post_b2` 守卫不发空屏障）。
       - **删除 `Phase B4`（`k >= 2` 尾 `CS_CachePrevPosition` + 屏障）**：**减少开销**（每次 `k >= 2` 帧少 1 轮派发 + 1 次 UAV 屏障）。
       - **合并暂停帧 `E1/E2/E3` 至 Step 0**：**减少开销**（混合帧少至多 3 次 UAV 屏障，正常 3D 帧 `paused_inst_frames = 0` 零触发）。
       - **`Phase D (CS_LodBlend)` 补齐尾部 UAV 屏障**：**极微量增加（微秒级，非 ms 级）**（仅在 `has_lod_blend` 帧约 `0.70/f` 处增加 1 次单缓冲 UAV 屏障，实测 `[3C]` SMH 整体仅 `+0.019 ms/f`，不可能造成 `+2.6 ms/f`）。
       - **`resolve_dt_frame` 恒用 `dt_game`**：**不会直接增加单帧固定渲染开销**（减少 2 次浮点比较与分支；仅当外部帧耗时跌破 28 fps 时真实反映 `dt_game > 1/28 s` 走 `k = 2`，而不会因滞后 EMA 漏拆，其 GPU 增量已计入上述 `[3C]` `+0.019 ms/f`）。
    3. **诚实记账边界**：因纯 Diag-OFF 跑次不采集 `DXGI LOCAL VRAM Budget`，虽 `B_prof_1440p` + 静态审查已实证 `smh_hair.rs` 仅占 `+0.019 ms/f` 且 20:17 时段存在宿主机显存预算收缩（`+518.5 MiB` 超预算），但尚未在干净显存预算（`Budget >= 13 GiB`）下复测纯 Diag-OFF 回到 `~18.5 ms`，故按收口 1 规则记入 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)（本轮不改代码）。
  - `r56_fix_B_1440p_unlocked`（Diag-ON 遥测，`1,332` 帧，`22.53 ms/f / 44.38 fps`）：`status=OK`, `normal_3d=30,799`, **`n_steps=0 == 0`（`hold_ratio=0.00000`）**, **`dt_f_used_dt_game_cnt=30,799`, `dt_f_used_dt_inst_cnt=0`, `dt_f_over_dt_game_ratio=1.00000`**, `slot22_bound=117,455 (null=0)`, `CS_CachePrevPosition == CS_SolvePerVertConstraint == 31,463`（0 次多余 B4 派发）。
  - `r56_fix_cutscene_1440p`（餐馆过场 `out_f14538_t51.0s.png`）：`magenta=0`，服务员卷发与 Lucia 盘发无炸毛。
  - `r56_fix_newgame_1440p`（`t_anc=10..50s` 40s 稳态 **`15.950 ms/f (62.69 fps)`**, 1% low `30.46 ms`, `>33.3ms=7`；固定回归帧“是为了我妈才偷的” [`out_f16518_t51.0s.png`](../../build/runs/r56_f9_fix/r56_fix_newgame_1440p/captures/out_f16518_t51.0s.png)）：`magenta=0`，vs Xbox **`PSNR = 24.80 dB / MAE = 4.02`**（优于 R56 主轮 `24.29 dB / MAE 4.85`），vs R56 主轮 **`33.85 dB / MAE = 2.22`**，运行时搬运量全 `0`。
  - **固定回归帧独立复算归档（收口 4.4）**：[`build/runs/r56_closeout/regression_frame/`](../../build/runs/r56_closeout/regression_frame/) 包含 4 张原始输入图（含 Xbox 参考图 `xbox_ref_media_1796508874381_6a257d61.jpg` SHA-256 `C689AC8A...`、`01_before_57303ef_A30_out_f03154_t51.0s.png` `8BCA3C41...`、`02_after_r56_main_A30_out_f03020_t51.0s.png` `15FB1465...`、`03_after_r56_1_18ecbe1_1440p_out_f16518_t51.0s.png` `A8A15EEF...`）、复算脚本 [`verify_regression_frame.py`](../../build/runs/r56_closeout/regression_frame/verify_regression_frame.py) 与完整输出 [`psnr_mae_report.txt`](../../build/runs/r56_closeout/regression_frame/psnr_mae_report.txt)（6 组两两 PSNR/MAE 全数复现一致，全部 `magenta=0`）。
- **架构守卫与诊断异常闭环**：
  - `bridge_guard.py --report`：`runtime/ 81,584`（较 R56 主轮 `81,620` 净 **`-36` 行**）、桥标记 `5`（`DepthUavBlitter: 5`）、EXE 补丁 `1,292`、`R2 剩余 = 2`，`--check-inventory` 退出码 **`0`**。
  - 诊断期间单次隔离实验 `cell_v6_sync_noalias`（启用 `DiagSerializeCompute=1`）触发单队列等待死锁看门狗（`0xDEAD6900`, `dev_removed=0`, POST HC `0.01 ms PASS`）；严格按 `AGENTS.md §6.4` 分析日志、停用该组合、经 Wave32 WARP 75s Debug+GBV（`total=0`）与体检通过后恢复真卡验证。

### 6.3 排查期间的 3 次 WARP `rust_panic_gta6_native` 逐条说明（收口 2，与 `iq_id=622` SEH 无关）

> 以下 3 次 panic 均发生在第 56.1 轮热修排查期间（2026-12-20 `16:44..17:33`），黑匣子与 minidump 留存于 `build/` 根目录；它们均发生在启动后 `0.56–0.76 s`、`LastPresentFrame #0`（任何 PSO 编译与 3D 帧之前），**与 12:39 `r56_warp_w32_3d_dbg` 的 SEH `0xC0000005`（`iq_id=622` 空 PSO 解引用）以及 `smh_hair` 均无关系**。

| 序号 | 时间 / PID / 证据文件 | 当时尝试的开关组合与 `ExePath` | 位置与 panic 报文 | 成因与解决方式 |
|---|---|---|---|---|
| **1** | `16:44:01` / `46020` / `build/blackbox_panic-20261220-164401-46020.txt`、`crash-panic-20261220-164401-46020.dmp`、`env_snapshot-20261220-164401-46020.txt` | 临时脚本 `run_cell_clean.ps1` 意图跑 RX 9070 `cell_r56_unlocked`（`GTA6_ADAPTER=gpu`, `GTA6_ASSETS_DIR=<repo>\assets` [Wave64]），但未删除盘面残留的 `build\WARP_ONLY`，被运行时强制切换为 `adapter=WARP(forced) debug=true gbv=false Wave=32`；`ExePath=<repo>\assets\gta6pc.exe`，`ElapsedSec=0.646 s`，`LastPresentFrame=#0`，进程退出码 `-1073740791 (0xC0000409)`（黑匣子记 `0xe0000001`） | 独立 `gta6_native.log` 已被后续运行覆盖，**未留存原始 panic 文本行**；黑匣子调用栈精确指向 `gta6pc.exe+0x1d65b83`（`gta6_native_init_prog_rs_gfx` → `get_g6pr()`）→ `gta6_native.dll+0x72de6` → `VCRUNTIME140` → `panicking.rs:225:5`（不可跨 `extern "C"` 展开的二次 panic），与第 3 次完全一致 | 并非 `iq_id=622`；系未删 `build\WARP_ONLY` 导致 WARP Wave32 读入 Wave64 `assets\shaders.rpf` 触发 `pipeline.rs:1475` 严格 wave 断言。解决：改经 `run_teleport_run.ps1` 自动清除 `build\WARP_ONLY` 后真卡正常运行 |
| **2** | `16:44:06` / `44952` / `build/blackbox_panic-20261220-164406-44952.txt`、`crash-panic-20261220-164406-44952.dmp`、`env_snapshot-20261220-164405-44952.txt` | 同次脚本第二趟 `cell_r56_30fps`（`Pacer=30`），同因残留 `build\WARP_ONLY` 被强制 `adapter=WARP(forced) debug=true gbv=false Wave=32` 配 `assets\gta6pc.exe`（Wave64）；`ElapsedSec=0.563 s`，`LastPresentFrame=#0`，退出码 `-1073740791 (0xC0000409)`（黑匣子 `0xe0000001`） | 同第 1 次：**独立 `gta6_native.log` 未留存原始 panic 文本行**，黑匣子调用栈与第 1、3 次完全一致（`gta6pc.exe+0x1d65b83` → `gta6_native.dll+0x72de6` → `panicking.rs:225:5`） | 同第 1 次；改经 `run_teleport_run.ps1` 清除 `build\WARP_ONLY` 后解决 |
| **3** | `17:33:57` / `2420` / `build/blackbox_panic-20261220-173357-2420.txt`、`crash-panic-20261220-173357-2420.dmp`、`env_snapshot-20261220-173356-2420.txt`、`build/gta6_native_warp_smh_diag_check_75s.desktop.log` | 为诊断 DLL 执行 `tools/bench/run_warp_75s_gate.ps1`（该脚本硬编码 `GTA6_ASSETS_DIR=<repo>\assets` [Wave64] + `adapter=WARP(forced) debug=true gbv=true Wave=32`）；`ExePath=<repo>\assets\gta6pc.exe`，`ElapsedSec=0.764 s`，`LastPresentFrame=#0`，退出码 `-1073740791 (0xC0000409)`（黑匣子 `0xe0000001`） | **原话留存**（会话日志 `transcript_full.jsonl` L2176 抓取自当时 `build/gta6_native.log`）：`FATAL [RUST_PANIC] [gta6_native] tid=45304 location=runtime\native\src\pipeline.rs:1475:9 payload="assertion \`left == right\` failed: G6PR wave mismatch in <repo>\assets\shaders.rpf: got wave=64, adapter requires wave=32 (left: 64, right: 32)"`，随后跨 `extern "C"` 触发 `panicking.rs:225:5` `payload="panic in a function that cannot unwind"` | 并非 `iq_id=622` 或诊断代码引起；系 `run_warp_75s_gate.ps1` 指向 Wave64 `assets/` 而非 Wave32 `build/assets_warp_w32/`。解决：改从 `build/assets_warp_w32/` 运行 Wave32 WARP 75s Debug+GBV 门禁，17:34（`pid=44488` 诊断版）与 17:52（`pid=43748` 锁定版，见 §6.2 归档）均 `ExitCode=0, D3D12_DEBUG_SUMMARY: total=0` 通过 |
