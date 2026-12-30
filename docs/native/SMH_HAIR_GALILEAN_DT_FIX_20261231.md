# `StrandMeshHair` 高速骑行伽利略步长失配与 `g_pose_buf` 子步坐标系撕裂纯原生修复（`Feedback-20261231-021543` / 2026-12-31）

## 1. 现象与反馈现场

- **反馈包**：`Feedback-20261231-021543.zip`（版本 `0.1.5a`，`i5-13400F` + `AMD Radeon RX 6750 GRE 12GB`，`Wave=64`，`1920x1080` FSR 4.1.2 `75%` + `QuickPreset = 2` 中档画质）。
- **复现传送串**：
  - `mark_004`：`@raw:mark_004:-706.445:169.951:2.866:-86.18:-4.93:1:18_56:69:-86.66`
  - `mark_005`：`@raw:mark_005:-697.109:168.434:3.078:-71.54:-3.12:1:18_59:69:-66.57`
- **视觉异常**：露西亚（Lucia）高速骑行踏板摩托/自行车且帧耗时发生波动（`mark_005` 中 `frame_ms` 在 `1.72..77.93 ms` 摆动，最大相邻正负摆幅 `+47.45 / -68.64 ms`，`20.5%` 帧 `> 35.714 ms`、`6.2%` 帧 `> 50.0 ms`）时，后脑与两侧长发不再顺着相对风向后飘，而是**向前翻盖至头顶（露出后脑深色头皮基底）并向左右/上方呈放射状炸开（“狮鬃状”）**；下车静止或室内步行（`mark_001`、`mark_002`）时立即恢复正常。

---

## 2. 反汇编与 GPU DXIL 根因证明

### 2.1 GPU 发丝约束求解器的伽利略速度抵消条件
从 `SolvePerVertConstraint`（DXIL `L807..869`）与 `SolvePerSplineConstraint`（DXIL `L760..823`）核实：
- `Phase B` 正常 3D 模拟中 `pack_smh_cb0(..., dt_sub = 0.0)` 令 `cb0[0] == 0`，两个计算着色器均从 `smh_inst[+0x3c]` 读取 IEEE-754 binary16 步长 $dt_{\text{GPU}}$，从 `smh_inst[+0x00..+0x2f]` 读取局部刚体帧间变换 $M_{\text{frame}} = M_{\text{curr}}^{-1} M_{\text{prev}} = [R \mid t]$（当角色头部以世界速度 $V_{\text{eff}}$ 运动时，$t_n = -R_n^T V_{\text{eff}} \, dt_{\text{CPU}, n}$）。
- 第 $n-1$ 帧末 `SolvePerSplineConstraint` 写回的速度（稳态随头部静止时 $x_{\text{solved}} = x_{\text{prev}}$）为：
  $$v_{n-1} = \frac{x_{\text{solved}, n-1} - (R_{n-1} x_{\text{prev}, n-1} + t_{n-1})}{dt_{\text{GPU}, n-1}} = -\frac{t_{n-1}}{dt_{\text{GPU}, n-1}}$$
- 第 $n$ 帧 `SolvePerVertConstraint` 计算局部预测位置（`+t` 与 `-t` 精确相消后）：
  $$x_{\text{pred}, n} = R_n x_{\text{prev}, n} + \operatorname{clamp}\!\left(d_1 \left(R_n v_{n-1} + \frac{t_n}{dt_{\text{GPU}, n}} + \frac{1}{2} a \, dt_{\text{GPU}, n}\right), -v_{\max}, +v_{\max}\right) dt_{\text{GPU}, n}$$
- **伽利略刚体匀速不变性充要条件**：当角色以恒定高速 $V_{\text{eff}}$ 骑行（无真实加速度）时，欲使惯性项 $R_n v_{n-1} + \frac{t_n}{dt_{\text{GPU}, n}} \equiv 0$，**必须保证每一帧 $dt_{\text{GPU}, n} \equiv dt_{\text{CPU}, n}$（即喂给 GPU 的步长与构造 $M_{\text{frame}}.t$ 所用的步长严格一致）**。

### 2.2 三处失配叠加导致的整流前冲力与旋转过冲

1. **`CPedHair::Update`（`0x0429d220`）的 Xbox 30 Hz 33 帧慢速 `dt` EMA 与 `50 ms` 硬截断 + `resolve_dt_frame` 强行喂 `dt_game`**：
   - `0x0429d505..0x0429d5a5` 对 `[rdi + 0x1ec]` 施加自适应慢速 EMA（$\alpha = \exp(3.5 \min(1, \Delta) - 3.5) \ge e^{-3.5} \approx 0.0302$，滞后约 33 帧），并在 `0x0429d5a6: vminss xmm0, xmm1, [0x06159fa0]` 硬截断到 `0.05f`（`50 ms`）。
   - `0x053d94f0`（头部帧间矩阵构造器，由 `0x0429e890` 调用）在全部三条分支（`0x053d97f4..0x053d9820`、`0x053d9b71..0x053d9bf3`、`0x053d9f20..0x053d9fc1`）均将位移从 `dt_raw` 重缩放到 `[rbx + 0x1ec]`（`dt_inst_raw`），再由 `0x051ee350` 将 `M_frame` 与 `vcvtps2ph(dt_inst_raw, 3)` 一并写入 `parent_158`（Path A）。
   - `smh_hair.rs::resolve_dt_frame` 此前丢弃 `smh_inst[+0x3c]` 而强行写入真实帧耗时 `dt_game`，导致匀速骑行下出现虚假惯性速度：
     $$u_{\text{fict}, n} = V_{\text{eff}} \left(\frac{dt_{\text{EMA}, n-1}}{dt_{\text{game}, n-1}} - \frac{dt_{\text{EMA}, n}}{dt_{\text{game}, n}}\right)$$
     在“短帧 `8.87 ms` $\to$ 长帧 `58.23 ms`”跳变时，$u_{\text{fict}, n} \approx +3.04 \, V_{\text{eff}}$（在 `12 m/s` 车速下达 `+36.5 m/s` **朝向车头前方 `+V`**）并乘以长帧 `58.23 ms`；反向跳变（长帧 $\to$ 短帧）不仅被 `[-v_max, +v_max]` 限幅，且只乘以短帧 `8.87 ms`（Jensen 凸性非对称 + `50 ms` 截断整流），产生持续净向前的虚假推力，将后脑发束猛推撞向后脑/颈部碰撞胶囊体，沿球面法线向上翻过头顶、向两侧放射炸开。
2. **`smh_build_inst`（`0x02bd3820`）Path B 原始渲染骨骼回退未同步更新 `smh_inst[+0x3c]`**：
   - 当本渲染帧前 `parent_158` 未刷新（`0x02bd3966: mov r12b, [r15+0xc0]` bit 7 为 `0`）时，Path B（`0x02bd39a9..0x02bd3b60`）用渲染骨骼矩阵 `[rdi + 0x70..0xe0]`（跨度为 `dt_game = [0x0abbef4c]`）重算 `M_frame` 并经 `call 0x0509ead0` 覆盖 `smh_inst[+0x00..0x2f]`，却保留了 `0x02bd3998` 从 `parent_158[+0x8c]` 拷入的陈旧 `smh_inst[+0x3c]`。
3. **`< 28 fps` 时 `k >= 2` 帧内 `M_step` 拆分与单份 `t = 1.0` `g_pose_buf` 坐标系撕裂**：
   - `CS_UpdatePosePosition`（`0x02bd5348`）每渲染帧仅在步循环前生成一份帧末 `t = 1.0` 的 `g_pose_buf`（发根锚点、姿态弹簧目标与颈肩蒙皮胶囊体）。将 `M_frame` 拆为 `t = 0.5` 半步旋转 `R_half` 时，Substep 0 将发束旋至 `t = 0.5` 却与 `t = 1.0` 的 `g_pose_buf` 做弹簧约束和碰撞并在 `SolvePerSplineConstraint` 注入虚假角速度，Substep 1 再次乘以 `R_half` 造成转向帧旋转过冲。

---

## 3. 纯原生零桥修复设计（0 运行时转发 / 0 钩子 / 0 桥标记）

1. **EXE 静态改写（`tools/pe_relinker`，构建期写入 `.text` / `.gta6pc`）**：
   - `cped_hair_dt_direct_0x429d505`（`0x0429d505..0x0429d51a`，21B `RawBytes`）：跳过 `CPedHair::Update` 的 33 帧慢速 `dt` EMA，并将 `0.05f` 上限提升为 `1.0f / 15.0f`（`0x3d888889`，与 `fwTimer` 及 `smh_hair.rs` 上限严格一致），直接跳转 `0x0429d5ae` 写入 `[rdi + 0x1ec] = min(dt_raw, 1/15)`。由此在 `>= 15 fps` 全程满足 `[rbx + 0x1ec] - dt_raw == 0.0f`，完整保留 `0x053d94f0` 相对风惯性限幅（`[rbx + 0x1dc]`）与头部速度滤波（`[rbx + 0x1b4]`）。
   - `cped_hair_f16_rne_0x51ee352`（`0x051ee352..0x051ee358`，6B `RawBytes`）：将 `parent_158[+0x8c]` 打包指令 `vcvtps2ph xmm0, xmm1, 3`（向零截断）对齐为 `imm8 = 0`（IEEE-754 最近偶数舍入），消除系统性负偏置并与 `f32_to_f16` 逐位一致。
   - `smh_path_b_dt_sync_0x2bd3b5b`（`0x02bd3b5b..0x02bd3b62`，7B $\to$ `.gta6pc` 31B 原生叶桩 `PcSmhPathBDtSync`）：在 Path B 调用 `0x0509ead0` 写完 48B `M_frame` 后，立即加载 `[0x0abbef4c]`（`dt_game`），经 `vcvtps2ph xmm0, xmm0, 0` 写入 `word ptr [rsi + 0x3c]` 后跳回 `0x02bd3bae`，使 Path A 与 Path B 的 `(M_frame, smh_inst[+0x3c])` 恒定同步。
   - `smh_begin_frame_1x_0xc1e9c5`：撤回不再需要的 2 处 `5x` `g_inst_buf` SRV 扩容补丁（`0x050cefb1`、`0x00472471`），恢复原版 `1x` `g_inst_buf` 大小。
2. **原生图形后端（`runtime/native/src/smh_hair.rs`）**：
   - `resolve_dt_frame_with_f16`：以已和 `M_frame` 严格同步的 `smh_inst[+0x3c]` 为权威时间跨度——当其与 `f32_to_f16(dt_game.clamp(1/3000, 1/15))` 相差 $\le 1$ 个 `f16` ULP（同帧更新）时恢复完整 `f32` `dt_game` 精度；当远景/降频 NPC 跨多帧更新（`dt_ped != dt_game`）或首帧覆写 `[rdi + 0x1f0]` 时直接保留 `dt_inst_raw`，保证所有角色恒满足 $t_n / dt_{\text{GPU}, n} = -R_n^T V_{\text{eff}}$。
   - `plan_time_steps` 在 `[1/3000, 1/15] s` 全区间统一采用 `k = 1` 单步（配合 R56 连续时间指数阻尼半群与 XPBD 位置投影无条件稳定），消除 `< 28 fps` 半步 `M_step` 与 `t = 1.0` `g_pose_buf` 的坐标系错位。
3. **随包内置 PSO 热集补齐（`runtime/native/src/pso_heavy_keys.rs`，`AGENTS.md §2`）**：
   - 将反馈日志 `snap_native.log` 捕获的全部 64 个未收录动态/中档画质 PSO `rage_hash`（`PSO_CREATE_BG_POST_ANCHOR_DYN_KEYS[WINDOW_CLOSED]` 62 项 + `QuickPreset=2` 切换 `#1000`/`#2000` 2 项）及本轮真卡验证 `01_mark005_feedback_30s`（1 项）+ `02_city_drive_30s`（11 项）捕获的 12 个锚点后动态网格 PSO `rage_hash` 一并并入 `HOT_PSO_RAGE_HASHES`（`4,800 -> 4,876`，共新增 `+76` 项）。

---

## 4. 验证证据（离线单测 + 反汇编 + 隐藏桌面真卡 3D 稳态 + `arch_guard`）

1. **离线单测与产物反汇编核验**：
   - `cargo test --offline -p pe_relinker`：**49 passed, 0 failed**（含 `smh_hair_patches::tests::stub_encoding_and_rip_targets_are_exact`）。
   - `cargo test --offline --lib -p gta6_native smh_hair` & `pso_heavy_keys`：**6 passed, 0 failed**（含 `galilean_velocity_cancellation_eliminates_high_speed_jitter_kick`：代入 `mark_005` 真实帧抖动序列 `8.87..77.93 ms` 与 `V = 12.0 m/s`，最大虚假惯性跳变 `< 0.015 m/s`、累积位移漂移 `< 1 mm`）。
   - 产物 `snap.exe` 反汇编校验：`0x0429d505`（直通 `vminss xmm0, xmm1, [1/15] -> jmp 0x0429d5ae`）、`0x051ee352`（`vcvtps2ph xmm0, xmm1, 0`）、`0x02bd3b5b`（`jmp 0x055deca0` $\to$ `call 0x0509ead0; vmovss xmm0, [0x0abbef4c]; vcvtps2ph xmm0, xmm0, 0; vpextrw [rsi+0x3c], xmm0, 0; jmp 0x02bd3bae`）逐字节精确匹配。
2. **隐藏桌面（`WinSta0\gta6-bench`）真卡（AMD Radeon RX 9070，`2560x1440` Series X 默认最高档 1:1）3D 稳态验证**：
   - 前置/后置 `gpu_healthcheck` 均通过（`submit_wait = 0.02..0.03 ms < 100 ms`），`verified=HDESK+PEB`，`d3d12_errors = 0`，`fg_fresh_pso = 0`，`fg_disk_hit = 0`，`cold_compile = 0`，`load_miss = 0`。
   - **`01_mark005_feedback_30s`**（反馈复现点 `@raw:mark_005:...`，稳态窗口 `t_settle = 2.0..32.0 s`，`1,699` 帧）：
     - 帧耗时：`avg = 17.66 ms/f (56.64 fps)`，`p50 = 17.51 ms`，`1% low = 28.28 ms (35.37 fps)`，`>33.3 ms = 1`，`>50 ms = 0`。
     - `GTA6_DIAG_HAIR_TICK`：`normal_3d_inst_frames = 14,590`，`n_steps_1_total = 14,590 (100.000%)`，`n_steps_0 = 0`，`n_steps_2_plus = 0`，`max |dt_inst_raw - dt_step| = 0.000008 s`（`8 us`，$< 1$ 个 `f16` ULP），`slot22_bound_calls = 45,008 / 45,008 (100%)`。
   - **`02_city_drive_30s`**（闹市载具全油门加减速转向 `city_drive`，稳态窗口 `t_settle = 7.0..37.0 s`，`1,644` 帧）：
     - 帧耗时：`avg = 18.25 ms/f (54.80 fps)`，`p50 = 17.86 ms`，`1% low = 32.70 ms (30.58 fps)`，`>33.3 ms = 3`，`>50 ms = 1`（无 PSO 编译卡顿）。
     - `GTA6_DIAG_HAIR_TICK`：`normal_3d_inst_frames = 58,081`，`n_steps_1_total = 58,081 (100.000%)`，`n_steps_0 = 0`，`n_steps_2_plus = 0`，`dt_f_used_dt_game_cnt = 58,076`、`dt_f_used_dt_inst_cnt = 5`（跨多帧更新 NPC 实例步长原样保留），`max |dt_inst_raw - dt_step| = 0.000013 s`（`13 us`），`slot22_bound_calls = 180,717 / 180,717 (100%)`；车旁长卷发女 NPC 与主角头发自然垂落，无前翻露头皮或放射炸毛。
   - **运行时搬运量**：`upring = 0.0 M (w=0/wt=0)`，`big0_cp = 0.00 M/f (0 fl)`，`reup = 0 / 0.0 ms`，`nat_desc = (0, 0, unres=0)`，`dc = 0 / 0.0 ms`。
3. **`arch_guard` 架构门禁**：
   - `python tools/arch_guard/bridge_guard.py --report --check-inventory`：`桥特征标记总数: 0`，`R2 剩余数: 0`，`4B = 430`，`5B = 1534`，`RC = 0`。
