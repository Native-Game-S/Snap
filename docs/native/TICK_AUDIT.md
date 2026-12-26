# 第 54 轮调查报告：游戏 / 渲染 / 动画 / 物理 / 碰撞 / 毛发 Tick 与时间基准审计（`TICK_AUDIT.md`）

> **轮次性质**：纯只读调查轮（第 54 轮，2026-12-20）。**不对毛发做修复，不恢复插值/外推/发根贴合/刚性带动，不改显存/纹理/RTAS/流送/画质/帧率目标/TAA2，不修改 `runtime/` 或 `tools/` 任何代码。**
> **后续进展**：本报告所指出的 `StrandMeshHair` 30 Hz 固定步长与 DXIL 30 Hz 硬编码问题，已于第 56 轮改为逐渲染帧真实变长 `dt` 时间驱动并完成实测验收，详见 [`HAIR_TIME_BASED.md`](HAIR_TIME_BASED.md)（本报告保持第 54 轮原始调查结论不动）。
> **原始证据目录**：`<repo>\build\runs\r54_tick_audit\`（含 `static_evidence/`、`abc_timing_summary.txt` 及 A/B/C 三条件实测目录）。

---

## 0. 基线核对与部署产物哈希

开工前在唯一主仓 `<repo>`（分支 `master`）核对基线，原始记录见 `build/runs/r54_tick_audit/static_evidence/01_baseline_and_hashes.txt`：

| 项目 | 路径 / 值 |
|---|---|
| `git rev-parse HEAD` | `2934dab9b94a0c1d6d6a92c8f6e33284a4245e5c`（`2934dab`，第 53 轮 `6b93911`/`7d6329a` 后 1 笔离线着色器提交） |
| `git branch --show-current` | `master` |
| 开工 `git status --short` | 空（洁净工作树） |
| 原始 Xbox EXE（只读） | `<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe` — `120,181,760 B`，SHA-256 `E95020B2FA4A721DB3DF59FDECF75621730AC559D8835252F6C3B658D5A08993` |
| 当前部署 `gta6pc.exe`（`build/` == `assets/`） | `120,241,664 B`，SHA-256 `668B2C362B468D302D31E0A10D27B504B531FB10B01AED5E7FB579447FDA4CA7` |
| 当前部署 `gta6_native.dll`（`build/` == `assets/`） | `3,765,760 B`，SHA-256 `A5B943F87F611964E49B6646AD16989BFD89D3BDF28149612A173851E1B422BF` |
| 当前部署 `gta6_platform.dll`（`build/` == `assets/`） | `1,132,032 B`，SHA-256 `0345F345F24C9A948AC85D9134848143B7F015262D5FD78413EA92883BD1A9E5` |
| 当前部署 `assets/shaders.rpf` | `679,148,576 B`，SHA-256 `9F3C230A666B4CC414C7FD5467DD6D4D59904F390288AFC35EAECEB33A5CFFAB` |

---

## 1. 静态反汇编与源码调用链

以下所有地址均在原始 Xbox EXE 与当前部署 `build/gta6pc.exe` 上逐字节核对（完整反汇编与补丁对照见 `static_evidence/02_exe_patch_diff.txt` 与 `06_key_rva_disasm.txt`）。

### 1.1 帧间隔与主循环

1. **主机 Frame Interval 设置位置（`0x0247ab10`）**：
   - `0x0247ab10` 调用 `0x02481ca0` 查询显示刷新率并写入 `[0x0760e660]`（`is_120hz: u8`）与 `[0x0a9438d4]`（`(hz_num, hz_den)`）。
   - 根据模式索引查 `.rdata` 表 `0x061ece60`（60 Hz 档：`[16667, 16667, 33333, 50000, 66667]` µs；120 Hz 档：`[8333, 8333, 16667, 25000, 33333]` µs）。
   - 原版在 `0x0247abc4` 通过设备 vtable 调用 `SetFrameIntervalX (+0x270)` 与 `ScheduleFrameEventX (+0x278)`，随后在 `0x0247ac09` 将 8 字节配置写入 `[0x075e0e90]`。
2. **PC 路径全部跳过主机帧间隔与等待（已实锤字节比对）**：
   - `0x02481ca0` → 跳转 `gta6_native_query_refresh_rage`（`runtime/native/src/queue.rs:619`；默认返回桌面刷新率，仅当 `GTA6_DIAG_CONSOLE30_TIMING=1` 强制 `60/1 Hz, high_refresh=0`）。
   - `0x0247abc4`：`mov rcx, [rip+0x62df135]` 改写为 `eb 40 90...`（`jmp 0x0247ac06`，跳过 `SetFrameIntervalX`/`ScheduleFrameEventX`）。
   - `0x02478dc7`（`jmp 0x02478e22`）、`0x02484609`（`jmp 0x0248464f`）、`0x024842a0`（`jmp 0x02484319`）、`0x0248239f`（`jmp 0x024824a6`）全部跳过 Xbox 帧原点事件注册、等待与 `PresentX` 同步。
   - `0x024824ab` 改调 `gta6_native_present`（`runtime/native/src/present.rs:4462`），调用原生 DXGI `Present(0, DXGI_PRESENT_ALLOW_TEARING)`；软件限帧函数 `0x00120530` 由 `[0x07453ec9]` 门控（默认 `0`）。
   - **结论**：渲染循环**不受**主机 frame interval 限制，默认完全不锁帧（仅当诊断开关 `GTA6_DIAG_PRESENT_PACER` 打开时在 Present 前插入 waitable timer）。
3. **主循环与渲染/Present 严格 1:1 锁步（`0x053ebfe0 -> 0x00812620`）**：
   - `0x0081267b`: `call 0x02246930`（`StartFrame`；当 `[0x07453cc0] == 1` 时跳过旧位点计时器更新）。
   - `0x00812696`: `call 0x021b6ca0`（`CGame::Update`：Phase 1 `0x0589f120`、Phase 2 `0x0589f200` 及 `0x006c5340`/`0x02622120`/`0x00b3e560`/`0x02e7d530`）。
   - `0x0081269b`: `call 0x023cb230`（DrawList 提交同步）。
   - `0x008126a2`: `call 0x023cf6a0(1)`（主线程与 RenderThread 交换缓冲同步，受 Present 线程 `0x02481e90` 固定 in-flight 深度背压）。
   - `0x008126bd`: `cmp byte ptr [0x07453cc0], 1` → 若为 1 则 `call 0x022264d0`（`fwTimer::Update`）。
   - **结论**：游戏逻辑更新、渲染提交、Present 与 `fwTimer::Update` 构成**严格的每渲染帧 1:1 锁步循环**，没有任何固定 30 Hz 主循环累加器。

### 1.2 通用计时器（`fwTimer`）

1. **4 个控制全局变量的完整读写者**：
   - **`[0x07446258]`**（`sysParam "updateTimersInOldLocation"` 值指针，默认 `NULL`）：在 `fwTimer::Init`（`0x02226130`）中决定 `[0x07453cc0]`。实测 A/B/C 均为 `0x0000000000000000`。
   - **`[0x07453cc0]`**（计时器更新位置模式位，`u8`）：在 `0x022261a2` 初始化为 **`1`**（表示在主循环尾部 `0x008126bd` 调用 `fwTimer::Update`，`StartFrame` 跳过）。实测 A/B/C 均为 `1`。
   - **`[0x06847660]`**（绝对最小 `dt` 常量，`f32`）：在 `fwTimer::Init` `0x02226190` 写入 `0x39aec33e`（`1/3000 s = 0.00033333 s`）。
   - **`[0x06849844]`**（按目标刷新率计算的 `dt` 下限，`f32`）：
     - 写入者 1：`0x0222619a`（经 `0x02241fd0` 读 `[rax+0x210]` 或刷新率全局 `[0x0a9438d4]`）；
     - 写入者 2：`0x022435ea`（在 `0x022434a0` 中由 `vdivss xmm0, xmm1, xmm0` 计算 `1.0 / settings_fps` 写回 `[0x06849844]`）。
     - 实测：Condition A（`Console30Timing=1`，`60/1 Hz, high_refresh=0`）为 **`0.03333334`（`1/30 s`）**；Condition B/C（默认 PC 高刷 `high_refresh=1`）为 **`0.01666667`（`1/60 s`）**。
     - **关键 PC 补丁验证（全 `.text` RIP 扫描）**：原版 EXE 在 `0x0222605a`（`0x02226040` `ClampMinDt`）和 `0x02226854`（`0x022264d0` 暂停态分支）读取 `[0x06849844]`；当前部署 `build/gta6pc.exe` 两处均已改写为读取 **`[0x06847660]`（`1/3000 s`）**：
       - `0x0222605a`：ORIG `vmovss xmm4, [rip+0x46237e2]`（`0x06849844`）→ PC `vmovss xmm4, [rip+0x46215fe]`（`0x06847660`）；
       - `0x02226854`：ORIG `vmovss xmm1, [rip+0x4622fe8]`（`0x06849844`）→ PC `vmovss xmm1, [rip+0x4620e04]`（`0x06847660`）。
       - 全 `.text` 扫描确认：当前部署 `build/gta6pc.exe` 中 **`[0x06849844]` 的读取者数量为 `0`**（仅保留 2 处写入，已彻底不参与任何 `dt` 夹取）。

2. **9 个计时域完整台账（结构体步长 `0x1C`：`+0x00 ms_u32`, `+0x04 seq_u32`, `+0x08 prev_ms`, `+0x0c dt_sec_f32`, `+0x10 dt_ms_u32`, `+0x14 inv_dt`, `+0x18 rem`）**：
   全部 9 个域均在 `fwTimer::Update`（`0x022264d0..0x02226985`）内每渲染帧更新 1 次；原始时间差来自 `QPC`（`[0x06793550]`）× `[0x09e4f5c0]`，无任何固定步长。时间缩放系数来自 `[0x06df5b80]`（`xmm8`），上界夹取常量 `[0x06159ec0] = 1/15 s (66.667 ms)`，下界夹取在 PC 上已统一为 `[0x06847660] = 1/3000 s (0.333 ms)`：

| 域基址 | `0x00591f80` 索引 | 暂停行为 | 时间缩放 | 夹取范围（PC 现态） | 固定/实时 | 全 `.text` 引用概览与主要读取者 |
|---|---|---|---|---|---|---|
| `0x0ab5d010` | case 1 | 始终运行 | 缩放 | `[1/3000, 1/15] s` | 实时 dt | 99 处引用（UI/相机/常驻缩放逻辑） |
| `0x0abbef40` | case 0 | 暂停冻结 | 缩放 | `[1/3000, 1/15] s` | 实时 dt | **主游戏计时器**（9,431 处引用；`+0x0c` `dt_game` 被 992 函数读 1,297 次：物理 `0x0390dfc3`、动画 `0x00de2503`、SMH `smh_hair.rs:37`、脚本/AI/载具/粒子） |
| `0x074fa558` | case 4 | 暂停冻结 | 缩放 | **不夹取** | 实时 dt | 1 处读（未夹取缩放时间） |
| `0x0a943768` | case 5 | 暂停冻结 | 不缩放 | `[1/3000, 1/15] s` | 实时 dt | 533 处引用（镜像写入 `[0x0abce2d8]`，不受慢动作缩放影响的游戏系统） |
| `0x0856c6b4` | case 3 | 暂停冻结 | 缩放 | `[1/3000, 1/15] s` | 实时 dt | 2 处读（辅助缩放游戏计时） |
| `0x0a943788` | case 2 | 始终运行 | 不缩放 | **不夹取** | 实时 dt | **系统实时计时器**（224 处引用；`+0x04` 镜像写入渲染帧号 `[0x0abce29c]`） |
| `0x0a958358` | case 6 | 暂停仅更新 `dt`，不增 `ms/seq` | 不缩放 | `[1/3000, 1/15] s` | 实时 dt | 262 处引用（暂停态夹取位点 `0x02226854` 已改 `[0x06847660]`） |
| `0x0a958380` | case 7 | 始终运行 | 不缩放 | `[1/3000, 1/15] s` | 实时 dt | 32 处引用（常驻未缩放系统） |
| `0x0ab73138` | 不在表内 | 始终运行 | 不缩放 | `[1/3000, 1/15] s` | 实时 dt | 98 处引用（扩展常驻未缩放系统） |

### 1.3 物理、世界碰撞与动画调用链

1. **物理与世界碰撞（同一 `phSimulator::StepCore`，每渲染帧 1 次、实时变长 `dt_game`，无固定步长/无子步）**：
   - 调用链：`CGame::Update` (`0x021b6ca0`) → Phase 2 (`0x0589f200`, `0x0589f261`) → `0x021c1d50` → `0x02671d70` → `CPhysics::DoUpdate` (`0x0390df70`)。
   - `0x0390dfc3`: `vmovss xmm6, [0x0abbef4c]`（读 `dt_game`）→ `0x0390dfd1`: 写入 `CPhysics::ms_fTimeStep`（`[0x092e3308]`，18 个读取者）→ `0x00ac6a10`（读 `phSimulator*` `[0x090905c0]`）→ `phSimulator::Update`（`0x00ac6a20`，累加 `[sim+0x20c2c] += dt_game`）→ `phSimulator::StepCore`（`0x006cb9d0(sim, dt_game)`）。
   - **世界碰撞在同一 `0x006cb9d0` 内执行**：宽相与预碰撞 `0x006cbeb0 -> 0x006cc110`；窄相与接触求解 `0x006cbc70`（对活跃接触最多重试 10 次 `0x006cccd0 -> 0x0444e0e0`，其中 `0x0444e191..0x0444e1b5` 直接以实时 `dt_game` 计算 `inv_dt = 1.0 / dt_game` 并派发并行碰撞任务 `0x04441240`/`0x044413c0`）；位姿/速度提交 `0x006cc8b0 -> 0x006cc540`。
2. **动画系统（每渲染帧 1 次、实时 `dt_game` 按比例推进 30 Hz 资产剪辑）**：
   - 调用链：`0x02670f60 -> 0x021c7200`（`0x021c86f4` 注册更新任务 `0x00de2440`）→ `0x00de2460`：
     - `0x00de2490` 在 `0x00de2503` 读 `dt_game * 1000.0`（`[0x0abbef4c]`），平滑写入 `[0x09e482a0]+0xc8`（单帧变动夹取在 `[0.8×, 1.5×]`）。
     - `0x00de2780 -> 0x004b07d0` 读 `[0x0abbef44]`（`MainGame.seq`）并与 `34.4828 ms`（29 FPS 预算阈值）比较，高于 29 FPS 全速率调度最多 7 路并行动画作业进入 `fwAnimDirector`（`0x050297e0`, `0x04deb740`, `0x04debb00`）。
     - 30 Hz 制作的动画剪辑（`0x01c6e7e0`, `0x02fdedf0`）按 `(1/30)/clip_dur` 做相位归一化后乘以实时 `dt_game`，保持 `1.000×` 墙钟播放速度（已在第 16 轮过场动态实测 `r_dyn = 0.976..0.989`）。

### 1.4 毛发路径（SMH）与 TAA2 Motion Vector

1. **入口与每渲染帧 vs 30 Hz 分裂（`0x03295c10`，每渲染帧由 `0x00c02540`/`0x00cef7f0` 调用 1 次）**：
   - `0x03295cac -> 0x02bd5340`（`smh_pose_*:CS_PreSkinSimNodes` / `CS_PreSkinSimGuides`）：**每渲染帧无条件派发（全渲染帧率）**，将本帧最新骨骼蒙皮写入 `g_pose_buf`（slot 36 UAV / slot 15 SRV）。
   - CPU 实例准备 `0x04ed8b80`：原版在 `0x04ed8d15` 调用 `0x04ed92d0`（计算 `dt`/`fps_ratio`/`iters`/阻尼）+ `0x04ed9070`（槽位分配）并拷贝到 `g_inst_buf`。当前 PC 部署 EXE 在 `0x04ed8d15` 替换为 `gta6_native_smh_prep_instance`（`runtime/native/src/smh_hair.rs:525`）：
     - 先读取实体传入的原始 `dt_inst_raw`（`smh_inst[+0x3c]`，由 `0x02bd3820` 经 `0x0556eb50` 写入）和帧间局部变换 `M_frame = inv(M_curr) * M_prev`（`smh_inst[+0x00..+0x30]`，由 `0x02bd39a9..0x02bd3b58` 计算）；
     - 强制把 `smh_inst[+0x3c]` 覆写为半精度 `F16_ONE_THIRTIETH = 0x2844`（`1/30 s`），再调用原 `0x04ed92d0` + `0x04ed9070`；
     - 用 `resolve_dt_f(dt_inst_raw, dt_game)`（在 ±25% 容差内优先取主计时器 `dt_game = [0x0abbef4c]`）推进有符号余数 **30.0 Hz 累加器**（`DT_FIXED = 1/30`, `TICK_SNAP_EPS = 2.5 ms`），决定本帧对该实例执行 `n_steps ∈ {0, 1, 2, ...}` 步权威解算。
   - GPU 解算派发 `0x03295cb4 -> 0x02bd6520`：PC 在 `0x02bd65c4` 跳转 `gta6_native_smh_dispatch_sim`（`smh_hair.rs:1013`），并将原独立第二次解算调用 `0x03295cbc -> 0x02bd7a90` NOP（合并至 `dispatch_sim` Phase C）。
2. **`0x04ed92d0` 与 `0x055b5d70`（ORIG vs PC 部署 EXE 实锤）**：
   - ORIG `0x04ed93e5..0x04ed93f6`：`vmovss xmm2, [1/30]`; `vmaxss xmm1, xmm6(dt_inst), xmm7(dt_game)`; **`vdivss xmm7, xmm2, xmm1`** → `fps_ratio = (1/30) / max(dt_inst, dt_game)`。
   - ORIG `0x04ed9610` 与 `0x04ed974b..0x04ed9779`：将基础迭代/预热数 `[rsi+0xe5]` 乘以 `fps_ratio`（次分支封顶 `min(fps_ratio, 2.0)`）；`0x04ed9403` / `0x04ed9454` 使用线性阻尼 `clamp(1.0 - k * dt_inst, 1e-6, 1.0)`；`0x055b5d70` 打包 `cb0[1].y = clamp(0.5 + 0.1 * (iters - 2), 0.5, 1.0)`。
   - **PC 部署 EXE（`2934dab`）**：`0x04ed93f6` 字节 `f9 -> fa`（`vdivss xmm7, xmm2, xmm2`，**`fps_ratio ≡ 1.0`**），叠加 `prep_instance` 强制 `dt_inst = 1/30`，因此当前版本 **`fps_ratio` 不再放大迭代数**，每次 30 Hz 步进的迭代数与阻尼与主机 30 FPS 一致。
3. **烹饪后 DXIL 着色器内 30 Hz 硬编码铁证（直接反汇编 `assets/shaders.w64.dxil.pak`，见 `static_evidence/03_smh_dxil_excerpts.txt`）**：
   - `smh_sim_3:CS_WavePerSplineConstraint_32`：
     - `L239`: `dt_c = FMax(0x3F66C16C20000000 [= 1/360 s], dt)`；
     - **`L246-L247`: `Saturate(FMad(dt_c, -9.90000057, 1.16499996))`** → 在 30 Hz 为 `0.835`，在 60 Hz 饱和至 `1.0`；
     - **`L250-L253`: `Saturate(900.0 * dt_c²)`** → 即 `Saturate((30 * dt_c)²)`，在 30 Hz 为 **`1.0`**，在 60 Hz 骤降至 **`0.25`**，在 90 Hz 骤降至 `0.111`！
   - `smh_sim_3:CS_SolvePerSplineConstraint`：
     - `L322-L327`: `Saturate((120.0 * dt)²)`；
     - **`L342-L344`: `Saturate(900.0 * dt²)`**；
     - **`L347-L348`: `Saturate(-9.9 * dt + 1.165)`**。
   - `smh_sim_3:CS_SolvePerVertConstraint`：
     - **`L1008-L1009`: `15.0 * dt`** 融合权重（30 Hz 为 `0.5`，60 Hz 为 `0.25`）；
     - 同时读取 `slot 15`（`g_pose_buf`）、`slot 21`（`g_inst_buf` 含 `M_frame`）、`slot 22`（身体/帽体碰撞胶囊缓冲），写入 `slot 33`（`g_sim_buf`，36 B 步长：`+0..12 pos`, `+12..24 prev_pos`, `+24..32 vel`, `+32..36 flags` 含 bit31 碰撞命中标志）。
4. **毛发碰撞/约束 Tick 与姿态/碰撞体脱节**：
   - 毛发碰撞/约束（`CS_SolvePerVertConstraint` + `CS_WavePerSplineConstraint_32`/`CS_SolvePerSplineConstraint`）位于 `smh_hair.rs` 的 Phase B2/B3 内，**与毛发 Solver 严格同一 30 Hz 权威步进 Tick**。
   - **但**其输入骨骼姿态 `g_pose_buf`（`0x02bd5340`）与角色蒙皮/碰撞体胶囊（`slot 22`）仍按 **渲染帧率（60+ Hz）** 刷新；且 `smh_hair.rs` 仅对刚体矩阵 `M_frame` 做 SE(3) 插值，不对蒙皮 `g_pose_buf`/碰撞体做子步插值。在 hold 帧（`n_steps == 0`），毛发局部顶点冻结在上一 30 Hz 权威状态，而角色骨骼/帽子已推进 1 个渲染帧。
5. **Post-Sim 与 TAA2 前后状态（当前 `2934dab`，自 R19 `6a43eac` 起已移除 `smh_display_smooth.hlsl`）**：
   - 当前 `g_sim_buf` 为 **2× 容量**（仅 `Auth_0`/`Auth_1`，不再有 R17 的 `Disp_0`/`Disp_1` 和显示外推）。
   - **步进帧（`n_steps >= 1`）**：Phase B 推进权威解算后更新 `auth_cur`，`auth_cur.prev_pos` 经 `smh_sim_0:CS_CachePrevPosition` 保存上一步 `auth_prev.pos`（33.33 ms 前的毛发局部位置）。
   - **保持帧（`n_steps == 0`）**：Phase D 调用 `CS_CachePrevPosition(slot 0)`（`cur == prev == auth_cur`），把 `auth_cur.pos` 拷入 `auth_cur.prev_pos`，使毛发局部速度矢量归零（仅叠加头部/相机刚体运动）。
   - 随后 `0x02bd80f0`（`CS_UpdatePosePosition`）→ `0x02bd82c0`（`CS_InterpolateStrands`）→ `VS_HairStrandGeometry` / `hair_resolve` 按渲染帧率输出至 G-Buffer 与 TAA2 速度缓冲：因此 **TAA2 运动矢量在几何上与每渲染帧实际绘制的毛发位姿一致（无误报拉丝），但毛发本身的动态更新呈离散 30 Hz 阶跃（步进帧跳变 33.3 ms、保持帧局部静止）**，与 60+ Hz 相机/动画并存时呈现明显“30 Hz 阶跃感”。

---

## 2. 两张核心证据表

### 表 1：各系统目标频率 vs 当前实际频率与时间基准（`HEAD = 2934dab`）

| 系统 | 目标频率 | 当前实际频率 | dt 来源 | 固定步长/实时 dt | 入口 | 证据 |
|---|---:|---:|---|---|---|---|
| 游戏逻辑 | 主机 30 Hz（120 Hz 档可 40/60） | **1× 渲染帧率**（实测 A `29.91` / B `43.33` / C `45.57 Hz`，3D 峰值 `>90 Hz`） | `QPC` → `fwTimer` `0x0abbef40+0x0c`（`dt_game`，夹取 `[1/3000, 1/15] s`） | 实时变长 `dt`（无固定步长） | `0x053ebfe0 -> 0x00812620 -> 0x021b6ca0`（`CGame::Update`）→ `0x022264d0`（`fwTimer::Update`） | 静态 `0x0081267b..0x008126bd`、`0x0222605a/6854` 补丁；动态 A/B/C 全部 9 域 `seq/f = 1.000`、`d_ms/wall = 0.9975..1.0000` |
| 渲染 | 主机 30 Hz（`SetFrameIntervalX`） | **不锁帧自由渲染率**（A 仅因诊断 pacer 限 30；B `43.80` / C `45.90 fps`） | `DXGI Present(0, ALLOW_TEARING)` 驱动主循环 | 实时（按 GPU/CPU 完成节拍） | `0x0247ab10`（跳过） / `0x024824ab -> gta6_native_present`（`present.rs:4462`） | `02_exe_patch_diff.txt` 7 处帧间隔跳过补丁；A/B/C `frame_times_3d.tsv` & `RENDER_1TO1_VERIFY` |
| 动画 | 资产 30 Hz 剪辑、每帧按 `dt` 采样 | **1× 渲染帧率**（高于 29 FPS 全速并行更新） | `0x0abbef40+0x0c`（`dt_game * 1000` 平滑至 `[0x09e482a0]+0xc8`）+ `+0x04` seq | 实时 `dt` 按 `(1/30)/clip_dur` 归一化推进 | `0x02670f60 -> 0x021c7200 -> 0x00de2440 -> 0x00de2460 -> 0x004b07d0` → `fwAnimDirector` | 静态 `0x00de2503`、`0x004b07d0`（29 FPS = `34.4828 ms` 阈值）、`0x01c6e7e0`/`0x02fdedf0`；R16 过场动态 `r_dyn=0.976..0.989` |
| 物理 | 与游戏主帧同步（主机 30 Hz） | **1× 渲染帧率** | `0x0abbef40+0x0c` → `[0x092e3308]`（`CPhysics::ms_fTimeStep`） | 实时变长 `dt`（无固定步长、无子步） | `0x0589f261 -> 0x021c1d50 -> 0x02671d70 -> 0x0390df70` → `0x00ac6a20 -> 0x006cb9d0` | 静态 `0x0390dfc3`/`0x0390dfd1`、`0x00ac6a20`（`+0x20c2c` 累加）、`0x006cb9d0`；动态 `0x0abbef40` `seq/f = 1.000` |
| 碰撞 | 与物理主步同一 Tick（主机 30 Hz） | **1× 渲染帧率**（随 `phSimulator::StepCore` 每次执行） | 同 `dt_game`（`0x0444e191..b5` 计算 `inv_dt = 1/dt_game`） | 实时变长 `dt`（活跃接触最多 10 次收敛重试） | `0x006cb9d0` 内 `0x006cbeb0/0x006cc110`（宽相）与 `0x006cbc70/0x006cccd0/0x0444e0e0`（窄相/求解） | 静态 `0x006cb9d0` 完整反汇编及 `0x04441240`/`0x044413c0` 并行碰撞作业 |
| 毛发解算 | **30 Hz**（已知；已于当前 EXE/DXIL/源码重新核实） | **当前 PC 权威步进 30.0 Hz**（由 `smh_hair.rs` 累加器门控）；但入口 `0x03295c10` 与 `PreSkinSimNodes`/`UpdatePosePosition` 仍按 **1× 渲染帧率** 调度 | 累加器步进驱动取 `resolve_dt_f(dt_inst_raw, dt_game)`；喂给 `0x04ed92d0` 与 GPU shader 恒为固定 `1/30 s`（`F16_ONE_THIRTIETH`） | **固定步长 30.0 Hz**（`DT_FIXED=1/30`, `TICK_SNAP_EPS=2.5ms`）；原版 EXE 为每渲染帧实时 `dt` | 渲染入口 `0x03295c10 -> 0x02bd6520 -> gta6_native_smh_dispatch_sim`；CPU 准备 `0x04ed8d15 -> gta6_native_smh_prep_instance` | 静态 `02_exe_patch_diff.txt`（10 处 SMH 补丁）、`03_smh_dxil_excerpts.txt`（`900*dt²`、`-9.9*dt+1.165`、`15*dt`）、`smh_hair.rs:525,766-852,1013`；当前 `2934dab` 动态证实 `g_sim_buf 2x` 与 `smh_inst_avg=48.6..57.4`（注：R41 后 `DIAG_TIMING_DISPATCH` 按着色器计数为 0，见 §3.3）；历史 R17 v4 同累加器实测 `3183 == 3183` 跨 51/85 fps 恒定 |
| 毛发碰撞/约束 | 与毛发解算同一 30 Hz Tick | **解算碰撞随权威步进 30.0 Hz**；但输入蒙皮 `g_pose_buf` 与碰撞体胶囊（`slot 22`）按 **1× 渲染帧率** 刷新 | 同毛发解算（固定 `1/30 s`）；输入骨骼姿态来自当帧动画（实时 `dt_game`） | 碰撞求解固定 30 Hz，输入姿态/碰撞体实时渲染帧率（存在步间相位错位） | 约束/碰撞：`smh_hair.rs` Phase B2/B3（`CS_SolvePerVertConstraint` + `CS_WavePerSplineConstraint_32`/`CS_SolvePerSplineConstraint`）；预蒙皮：`0x03295cac -> 0x02bd5340` | 静态 `03_smh_dxil_excerpts.txt`（`SolvePerVertConstraint` 读 `slot 15/21/22` 写 `slot 33`）、`0x03295cac` 未门控；历史 R17 v4 `CS_PreSkinSimNodes` 随帧率线性增长（`289 -> 492 -> 884 /s`）而 `CS_SolvePerVertConstraint` 锁在 `255 /s` |
| TAA2 前后状态 | 每渲染帧输出 cur/prev 速度缓冲 | **1× 渲染帧率**；但毛发 `prev_pos -> pos` 仅在 30 Hz 步进帧变化，保持帧由 `Phase D` 置零局部运动 | 渲染帧域（步进帧为 `Auth_prev -> Auth_cur` 33.3 ms 跃变；保持帧 `prev_pos = pos`，仅含头部/相机刚体位移） | 渲染帧输出、毛发内容呈 30 Hz 阶跃（无显示外推） | `smh_hair.rs` Phase D（`CS_CachePrevPosition`）→ `0x02bd80f0` → `0x02bd82c0` → `VS_HairStrandGeometry` / `hair_resolve` → TAA2 | 静态 `smh_hair.rs`（`2x Auth_0/1`，已删 `smh_display_smooth.hlsl`）、`03_smh_dxil_excerpts.txt` `CS_CachePrevPosition`；历史 R19 `6a43eac` 确认无穿帽 |

> **附注（其他按渲染帧率调度的 GPU 模拟）**：在历史 R16/R17 dispatch 日志中，`GpuParticleUpdate:CS_InitFrameCompute`（严格 `1.00 /f`：`30.0 -> 51.3 -> 85.1 /s`）和 `WindNew:CS_AdvectStep`（严格 `0.50 /f`：`15.3 -> 26.1 -> 42.9 /s`）同样按渲染帧调度；其中 `WindNew` 与粒子是否内置 `dt` 缩放不在本轮重点（R16 已测平静风场景植被速率 `1.000×`）。

---

### 表 2：6 个候选根因的静态 / 动态证据与结论

> **关键区分**：必须区分 **（甲）原始 Xbox / 历史 pre-R17 路径中“为何 >30 FPS 会加速”** 与 **（乙）当前 `HEAD = 2934dab` 实际状态**。

| 候选根因 | 静态证据 | 动态证据 | 结论 |
|---|---|---|---|
| **1. 同一个 30 Hz `dt` 被重复执行** | **当前 `2934dab`**：`smh_hair.rs:537-542` 虽将 `smh_inst[+0x3c]` 强制为 `1/30 s`，但 `smh_hair.rs:766-852` 由 30.0 Hz 累加器严格门控，保持帧 `n_steps == 0` 跳过全部 Phase B 解算；`fwTimer` 9 域均为实时 QPC `dt`，不复用 `1/30`。**若直接把 30 Hz 毛发解算按 60 Hz 无累加器调用两遍，确实会构成 2× 重复执行**；另外在未打 R16 补丁且 60 Hz 屏（`[0x06849844]=1/30 s`）跑 60 FPS 时，7 个夹取计时域也会被反复钳成 `1/30 s`（归入候选 3）。 | **当前 `2934dab` A/B/C**：9 域 `dt_avg` 随帧率反比下降（`33.33 -> 23.02 -> 21.91 ms`），`sum_dt/wall = 0.997..1.000`，3D 出现 190/193 帧 `<16.67 ms`；毛发当前 `2934dab` 按着色器派发次数因 R41 后 `DIAG_TIMING_DISPATCH` 缺陷缺失（见 §3.3），仅由历史 R17 v4 同累加器逻辑实测 51/85 fps 均恒定 `3183` 次辅助佐证。 | **已证实（当前 `2934dab` 计时器不存在此问题；毛发 30 Hz 累加器逻辑已阻断重复执行，但在 `2934dab` 缺少按着色器动态派发计数直接复测；若取消累加器直接 60 Hz 调 30 Hz solver 则必然触发）** |
| **2. `dt` 按渲染帧传入** | **主循环与全引擎**：`0x00812620` 1:1 锁步调用 `CGame::Update` 与 `fwTimer::Update`，物理（`0x0390dfc3`）、碰撞（`0x0444e191`）、动画（`0x00de2503`）及原版毛发（`0x02bd3820`→`0x04ed92d0`）均按**渲染帧**传入实时 `dt`（每渲染帧调用 1 次，无固定 30 Hz 外壳）。 | **当前 `2934dab` A/B/C 实测**：全部 9 个计时域在 A（`29.91 fps`）、B（`43.33 fps`）、C（`45.57 fps`）下严格满足 **`seq/f = 1.000`、`seq/s = render_fps`**，而 `d_ms/wall ≈ 1.000`。历史 R16/R17 亦证实 `PreSkinSimNodes`/`GpuParticleUpdate` 均 `seq/f = 1.000`。 | **已证实**（引擎整体本就是按渲染帧传实时 `dt`；物理/动画/逻辑对此时间一致，但原版毛发 solver 不能承受变长高帧率 `dt`，见候选 4/5） |
| **3. 计时器下限造成速度膨胀** | **原版 EXE / `62a60e2`（pre-R16）**：`0x0222605a` 与 `0x02226854` 读 `[0x06849844]`（60 Hz 屏为 `1/30 s = 33.33 ms`，120+ Hz 屏为 `1/60 s = 16.67 ms`），任何超过 30 FPS（60 Hz 屏）或 60 FPS（120+ Hz 屏）的帧都会把 7 个夹取域的 `dt` 向上钳制导致全局加速。<br>**当前 `2934dab`**：两处均已补丁为读 `[0x06847660] = 1/3000 s (0.333 ms)`；全 `.text` 扫描 `[0x06849844]` 读取者 = **`0`**。 | **当前 `2934dab` A/B/C 实测**：A `[0x06849844]=0.03333334`、B/C `[0x06849844]=0.01666667`、`[0x06847660]=0.00033333`；B/C 在 3D 内分别有 **`190`/`193` 帧 `dt < 16.667 ms`**（最低 `10.709 ms` / `12.142 ms`），全程最低 `dt = 0.333 ms`（精确等于 `1/3000 s`），且全部 9 域 `d_ms/wall = 0.9975..1.0000`、零膨胀。 | **已证实（历史上是 `62a60e2` 之前全游戏超频加速的真根因；在当前 `2934dab` 已完全消除，不再造成任何速度膨胀）** |
| **4. 毛发 solver 内部 30 Hz 硬编码** | **当前部署 `assets/shaders.w64.dxil.pak` 直接 DXIL 反汇编（`03_smh_dxil_excerpts.txt`）**：<br>① `smh_sim_3:CS_WavePerSplineConstraint_32` `L252` & `CS_SolvePerSplineConstraint` `L343`：**`Saturate(900.0 * dt²)`**（即 `(30*dt)²`，60 Hz 掉至 `0.25`）；<br>② `L246` & `L347`：**`Saturate(-9.9 * dt + 1.165)`**（30 Hz = `0.835`，60 Hz 饱和至 `1.0`）；<br>③ `CS_SolvePerVertConstraint` `L1008-1009`：**`15.0 * dt`**；<br>④ `0x04ed9403`/`0x04ed9454` 线性逐帧阻尼 `1 - k*dt`（非 `exp(-k*dt)`）。<br>这些公式把物理刚度、松弛和阻尼硬绑定在 `dt = 1/30 s`，直接喂 60 Hz 实时 `dt` 会导致物理响应严重畸变/加速失真。 | 当前 `2934dab` 上因 `smh_hair.rs` 强制 `F16_ONE_THIRTIETH` + 30 Hz 累加器，该路径处于被绕过/定频状态；历史 pre-R17（`0412cb4`）在 49/66/79 FPS 传入 `dt_sub ≈ 0.021..0.024 s` 实测引发毛发过快/狂抖，与 DXIL 数学完全吻合。 | **已证实**（这是“不能直接 60 Hz 调用毛发 solver”的根本底层原因） |
| **5. 迭代数随帧率放大** | **原版 EXE / `0412cb4`（pre-R17）**：`0x04ed93f6` 计算 `fps_ratio = (1/30)/max(dt_inst, dt_game)`，`0x04ed9610`/`0x04ed974b`/`0x04ed9779` 将 `iters` 乘以 `fps_ratio`（上限 2×），与每渲染帧派发相乘使每秒总约束迭代呈二次方暴涨（`~4×..5×`）。<br>**当前 `2934dab`**：`0x04ed93f6` 已补丁为 `vdivss xmm7, xmm2, xmm2`（`fps_ratio ≡ 1.0`）+ `prep_instance` 强制 `dt = 1/30`。 | **历史 pre-R17（`r17_01/03/04`, `t2_14/15`）**：30→49→79 FPS 时 `CS_SolvePerVertConstraint` 派发 `217.5 -> 385.1 -> 535.9 /s` 且 `iters_avg` 从 `26.5`（max `90`）暴涨至 `58.8`/`48.4`（max `189`），总迭代量 **`3.93×..4.50×`**；R17 v4 加补丁后 `iters_avg = 37.84`（max `94`）跨 30/51/85 FPS 恒定。<br>**当前 `2934dab`**：因 R41 后 `DIAG_TIMING_DISPATCH` 缺陷，`2934dab` 未直接采到 `iters_avg` 动态列（仅采到 `r54_A_console30_35s` `smh_max_sub_max=82` 处于 Console-30 区间，未翻倍至 `180+`）。 | **已证实（历史上是 `0412cb4` 时代 60 FPS 毛发失控的主要叠加放大器；当前 `2934dab` 静态补丁已完全锁死 `fps_ratio = 1.0`，`2934dab` 动态 `iters` 计数因 `DIAG_TIMING_DISPATCH` 缺陷未直接复采）** |
| **6. 只是显示/TAA 阶跃** | **当前 `2934dab`**：自 R19（`6a43eac`）删除 `smh_display_smooth.hlsl` 后，`g_sim_buf` 仅 2× `Auth_0/1`；权威解算锁 30 Hz，而 `PreSkinSimNodes`、`UpdatePosePosition`、骨骼动画与相机跑在渲染帧率（43–100+ Hz）；保持帧 `Phase D` 令 `prev_pos == pos`（毛发局部静止），步进帧一次跳变 33.3 ms。 | **静态代码完全确定 + 历史 R17/R19 实测行为佐证**：当前 `2934dab` 在高帧率下“游戏时间本身并未加速（A/B/C 实测 `1.000×`）”，毛发之所以肉眼仍显 30 Hz 顿挫/与 60+ Hz 头部动作存在步间台阶，正是 **30 Hz 权威解算直接显示 + 保持帧零局部运动** 的结构性阶跃；且该阶跃不是加速，而是解算频率低于渲染帧率。 | **基本确定**（当前 `2934dab` 无全局加速；残留毛发观感问题为 30 Hz 权威解算对 60+ Hz 渲染的离散阶跃，而非“只是 TAA bug”——TAA2 仅忠实消费 `Auth_prev/Auth_cur`；因本轮未采集当前 `2934dab` 逐帧视频/逐帧 `n_steps` 计数，谨慎定级为“基本确定”） |

### 总结：60 FPS 下“部分系统加速”的确切时间路径

综合表 1 与表 2，历史上观测到的“>30 FPS 加速”由**两条完全不同的时间路径**造成，且在当前 `2934dab` 状态截然不同：

1. **路径 A（全游戏计时器膨胀，仅存在于 `62a60e2` 及更早版本）**：
   `0x0247ab10` 跳过主机 30 FPS 帧间隔 → 帧时间降到 `< [0x06849844]`（60 Hz 屏为 `33.33 ms`，120+ Hz 屏为 `16.67 ms`）→ `0x0222605a` & `0x02226854` 把 7 个夹取计时域的 `dt` 向上钳制 → 全局加速。
   **当前 `2934dab` 状态**：**已通过改读 `[0x06847660] = 1/3000 s` 彻底闭合**（A/B/C 全部 9 域实测 `d_ms/wall ≈ 1.000`）。
2. **路径 B（毛发子系统非线性加速/狂抖，存在于 `0412cb4` 及任何“无 30 Hz 累加器直接 60 Hz 调 SMH”的路径）**：
   `0x00812620` 渲染驱动 → 每渲染帧调用 `0x03295c10` → ① 派发频率乘以 `FPS/30`；② `0x04ed93f6` 把 `iters` 再乘以 `fps_ratio = (1/30)/dt`（最高 `2×`，总约束迭代 `4×..5×`）；③ `0x04ed9403`/`0x04ed9454` 线性阻尼 `1 - k*dt` 非帧率无关；④ 烹饪后 DXIL `smh_sim_3` 硬编码 `900*dt²`、`-9.9*dt+1.165`、`15*dt` 在 `dt = 1/60` 下约束权重失真 `4×` 并饱和。
   **当前 `2934dab` 状态**：**已由 `0x04ed93f6` 补丁 + `smh_hair.rs` 30 Hz 累加器止住加速，但代价是毛发权威解算与碰撞停留在 30 Hz，相对 60+ Hz 动画/渲染产生离散 30 Hz 阶跃，且 `PreSkinSimNodes`/碰撞体仍在渲染帧率更新**。

---

## 3. 最小受控实测结果（当前部署 `HEAD = 2934dab`）

### 3.1 实验设计与安全门禁证据

在完全不修改 `gta6pc.exe` / `gta6_native.dll` / `gta6_platform.dll` 的前提下，使用同一存档（`build\saves\xgamesave`）、同一传送点（`@raw:r54_tick:-649.600:-195.000:2.380:178.00:1.00:1:13_45:58:178.00`，时间 `13:45`、天气 `58`）、同一稳态退出参数（`-ExitAfterSettle 35`，即 `TELEPORT_SETTLED` 后持续采集 35.0 s，完整覆盖 30.0 s 稳态窗口 `t_settle = 2.0..32.0s`），全部经 `<gpu-queue>/queue.ps1 -Run -Owner native-port` 排队、前后 `tools/gpu_healthcheck 100` 体检与 `WinSta0\gta6-bench` 隐藏桌面隔离执行（另保留首趟 `-AnchorExitSec 58` 的 `r54_A_console30` 原始日志作交叉参照）：

| 条件 | 运行目录 | 退出码 | PRE / POST 显卡体检 | 隐藏桌面核验 | 窗口（`t_settle`） |
|---|---|---|---|---|---|
| **A（主机等价 30 FPS）** | `build/runs/r54_tick_audit/r54_A_console30_35s/` | `0` | `0.02 ms PASS` / `0.01 ms PASS` | `WinSta0\gta6-bench verified=HDESK+PEB`（3/3 进程） | `2.0..32.0s`（30.0 s，`898 f`）/ 9 域 `2.03..35.03s`（`33.00s`） |
| **B（1440p 不锁帧）** | `build/runs/r54_tick_audit/r54_B_1440p_unlocked/` | `0` | `0.01 ms PASS` / `0.02 ms PASS` | `WinSta0\gta6-bench verified=HDESK+PEB`（3/3 进程） | `2.0..32.0s`（30.0 s，`1314 f`）/ 9 域 `2.01..35.02s`（`33.00s`） |
| **C（1280×720 不锁帧，仅放大帧率差异，不入性能表）** | `build/runs/r54_tick_audit/r54_C_720p_unlocked/` | `0` | `0.02 ms PASS` / `0.04 ms PASS` | `WinSta0\gta6-bench verified=HDESK+PEB`（3/3 进程） | `2.0..32.0s`（30.0 s，`1377 f`）/ 9 域 `2.01..35.01s`（`33.00s`） |
| *A-初探（`-AnchorExitSec 58`）* | `build/runs/r54_tick_audit/r54_A_console30/` | `0` | `0.03 ms PASS` / `0.02 ms PASS` | `WinSta0\gta6-bench verified=HDESK+PEB`（3/3 进程） | `t_anc 20.02..58.02s`（38.0 s），`t_settle 0..24.23s` |

### 3.2 A / B / C 计时器全局量、9 域与 3D 稳态对比（完整数据见 `abc_timing_summary.txt`）

| 指标 | **A：主机等价 30 FPS**（`r54_A_console30_35s`） | **B：1440p 不锁帧**（`r54_B_1440p_unlocked`） | **C：720p 不锁帧（不入性能表）**（`r54_C_720p_unlocked`） |
|---|---|---|---|
| 3D 稳态帧耗时（`TELEPORT_STEADY_SUMMARY` 30s） | `33.40 ms/f`（`29.94 fps`），1% low `41.12 ms`（`24.32 fps`），max `55.48 ms` | **`22.83 ms/f`（`43.80 fps`）**，1% low `54.67 ms`（`18.29 fps`），`>33.3ms = 53`（4.0%），max `91.59 ms` | `21.79 ms/f`（`45.90 fps`），1% low `52.08 ms`（`19.20 fps`），`>33.3ms = 43`（3.1%），max `92.34 ms` |
| 运行时搬运量（末帧 `FRAME_PERF`） | `upring=0.0M`, `big0_cp=0.00M/f`, `reup=0`, `nat_desc=(0,0,unres=0)`, `desc=0.0ms(dc=0)`, `d3d12_errors=0` | `upring=0.0M`, `big0_cp=0.00M/f`, `reup=0`, `nat_desc=(0,0,unres=0)`, `desc=0.0ms(dc=0)`, `d3d12_errors=0` | `upring=0.0M`, `big0_cp=0.00M/f`, `reup=0`, `nat_desc=(0,0,unres=0)`, `desc=0.0ms(dc=0)`, `d3d12_errors=0` |
| `[0x06849844]`（原下限，已 0 读取者） | **`0.03333334`**（`1/30 s`） | **`0.01666667`**（`1/60 s`） | **`0.01666667`**（`1/60 s`） |
| `[0x06847660]`（PC 生效下限） | `0.00033333`（`1/3000 s`） | `0.00033333`（`1/3000 s`） | `0.00033333`（`1/3000 s`） |
| `[0x07453cc0]` / `[0x07446258]` | `1` / `0x0` | `1` / `0x0` | `1` / `0x0` |
| 7 个夹取域 `d_ms/wall` \| `sum_dt/wall`（33s 稳态） | `0.9978` \| `0.9968` | `0.9975` \| `0.9972` | `0.9987` \| `0.9987` |
| 2 个不夹取域（`0x074fa558`/`0x0a943788`）`d_ms/wall` | `1.0000` | `0.9997` | `0.9999` |
| **全部 9 域 `seq/f` \| `seq/s`** | **`1.000`** \| `29.91 Hz` | **`1.000`** \| `43.33 Hz` | **`1.000`** \| `45.57 Hz` |
| 主域 `dt_avg` / `dt_min` / `dt_max`（33s 稳态） | `33.325` / `19.588` / `66.667 ms` | `23.016` / **`15.054`** / `66.667 ms` | `21.914` / **`14.694`** / `66.667 ms` |
| 3D 全程 `dt_main < 16.667 ms` 帧数（最低 `dt`） | `16 / 1821`（min `14.227 ms`） | **`190 / 2945`**（min **`10.709 ms`** ≈ 93.4 fps） | **`193 / 2683`**（min **`12.142 ms`** ≈ 82.4 fps） |
| 全进程最低 `dt_main`（含加载/菜单） | `1.629 ms` | **`0.333 ms`**（精确触底 `[0x06847660]=1/3000 s`） | **`0.333 ms`**（精确触底 `[0x06847660]=1/3000 s`） |
| `smh_hair: g_sim_buf` 启动分配日志 | `cap=350000 -> 2x=700000 (24.03 MiB)` | `cap=350000 -> 2x=700000 (24.03 MiB)` | `cap=350000 -> 2x=700000 (24.03 MiB)` |
| `[0x07c17744]` `smh_inst_avg` / `[0x07c178db]` `smh_max_sub` | `57.44` / `avg=0.219, max=82` | `49.61` / `avg=0.000, max=0` | `48.64` / `avg=0.000, max=0` |

> **说明**：在该传送点（`-649.6, -195.0`），720p 不锁帧仍主要受 CPU 限制（稳态 `45.90 fps` vs 1440p `43.80 fps`），但在 3D 全程（尤其传送前 `t_anc 2..16s` 片段）已产出 `190`/`193` 帧高于 60 FPS 的真实 3D 样本（最低 `10.709 ms` = 93.4 fps），足以直接证伪 `[0x06849844] = 16.667 ms` 夹取生效。

### 3.3 实测发现的既有诊断缺陷（如实登记缺失动态证据）

在 `2934dab` 上开启 `GTA6_DIAG_TIMING_DISPATCH=1` 后，A/B/C 三趟均产出 `timing_dispatch_summary.tsv` 头部（`win_frames`、`smh_inst_avg`、`smh_max_sub_*` 有效），但 **`wrote win=0 shaders`（按着色器逐项计数为 0 行）**。静态查明根因：
- 第 41 轮（`R2-10`）重构管线后，`runtime/native/src/cmdlist.rs:1052,2613,2642` 向 `present::diag_note_sim_dispatch(&cs_key, cb1, x)` 传入的是 **`prog_hash_key16(st.comp_prog_hash)`**（8 字节 `u64` 补零至 16 字节）；
- 而 `runtime/native/src/present.rs:417` 调用 `shaders::lookup_name(cs_key)`（`runtime/native/src/shaders.rs:57`），查表键为 `assets/shaders.names.tsv` 的 **16 字节 DXBC MD5** → 必然全部 miss。
- 按本轮“零行为改动、不改 `runtime/`”边界，本轮不顺手修此诊断工具；因此在当前 `2934dab` 上**缺少按着色器粒度的毛发动态派发次数与 `iters_avg` 实测值**（如实计入未测项；表 2 与 §4 中引用的 R16/R17 历史 `timing_dispatch_summary.tsv` 均明确标注为历史 pre-R41 归档数据，绝不冒充 `2934dab` 实测）。

---

## 4. 四锚点有限二分审计

对 4 个指定 Git 锚点通过只读 `git show` / `git ls-tree` 完成全量源码与 `pe_relinker` 补丁对照（原始输出见 `static_evidence/04_four_anchors_git_audit.txt` 与 `05_historical_r16_r17_dispatch_ref.txt`）。**旧锚点（`62a60e2`、`0412cb4`、`3300bb7`）本轮未重建也未在当前环境启动运行（运行时状态标记为“未重测 / 不可直接运行对比”），不宣称已完成运行时二分**；仅并列其当时留存的历史归档日志供溯源参考。

| 锚点 | 时间路径（`fwTimer`） | 毛发入口与缓冲 | `fps_ratio`（`0x04ed93f6`） | 迭代数 | 30 Hz 累加器 | 显示平滑路径 | 动态实测状态 |
|---|---|---|---|---|---|---|---|
| **1. `pre-perf-r16` (`62a60e2`, 2026-12-14)** | 跳过 Xbox 帧间隔；**无** `fwtimer_min_dt` 补丁（`[0x06849844]` 生效 → 超 30/60 FPS 计时器膨胀） | 无 `smh_hair.rs`，无 SMH 补丁；每渲染帧直接执行原版 `0x03295c10` | **未补丁**（`vdivss xmm7, xmm2, xmm1`） | 随 `fps_ratio` 放大（最高 2×/帧） | **无** | **无** | **本轮未重建/未运行**（静态审计） |
| **2. `pre-hair-r17` (`0412cb4`, 2026-12-14)** | 已有 `fwtimer_min_dt_floor_1_3000`（`0x0222605a` & `0x02226854` → `[0x06847660]`，9 域恢复 `1.000×`） | 仍**无** `smh_hair.rs`，**无** SMH 补丁；每渲染帧直接派发原版 SMH | **未补丁**（`fps_ratio > 1`） | 历史 R17 pre 日志 `r17_01/03/04`：30→49→79 fps 时 `CS_SolvePerVertConstraint` 派发 `217.5→385.1→535.9 /s`，`iters_avg` `26.5→58.8/48.4`（max `90→189`，总迭代 `3.93×..4.50×`） | **无** | **无** | **本轮未重建/未运行**（仅引用历史 R17 pre 归档 `r17_01/03/04`） |
| **3. `pre-r19` (`3300bb7`, 2026-12-15)** | 保持 `fwtimer_min_dt_floor_1_3000`（`1.000×`） | 已接入 `smh_hair.rs` v4（`9f085c7`）：`g_sim_buf` **4×**（`Disp_0/1 + Auth_0/1`），`g_inst_buf` 5×，合并 `0x02bd7a90` | **已补丁为 `1.0`**（`0x04ed93f6` `f9->fa`）+ `F16_ONE_THIRTIETH` | 历史 R17 v4 日志 `r17_23/25/24`：30/51/85 fps 均恒定 `iters_avg=37.72..37.84`（max `94`） | **有**（30.0 Hz 有符号余数累加器，`TICK_SNAP_EPS=2.5ms`，`dt_game` 优先；历史 51/85 fps 恒定 `3183` 次） | **有**（`smh_display_smooth.hlsl` C1 外推平滑；已在 R19 证实在 ~104 fps 破坏帽体碰撞） | **本轮未重建/未运行**（仅引用历史 R17 v4 归档 `r17_23..25`） |
| **4. 当前 `HEAD` (`2934dab`, 2026-12-20)** | 保持 `fwtimer_min_dt_floor_1_3000`（`[0x06849844]` 0 读取者） | `smh_hair.rs`（自 R19 `6a43eac` 起未变）：`g_sim_buf` **2×**（仅 `Auth_0/1`），`g_inst_buf` 5×，合并 `0x02bd7a90` | **已补丁为 `1.0`** + `F16_ONE_THIRTIETH` | 静态与 `3300bb7` 完全一致（Console-30 迭代数）；动态因 R41 后 `DIAG_TIMING_DISPATCH` 缺陷缺失 | **有**（同 R17 v4 30.0 Hz 累加器） | **无**（R19 `6a43eac` 已整删 `smh_display_smooth.hlsl`；保持帧 Phase D `CS_CachePrevPosition` 置零局部运动） | **本轮实测 A/B/C（9 域、`[0x06849844]`、`smh_inst_avg`）；按着色器派发计数未测** |

---

## 5. 架构结论：是否存在不改变游戏时间语义、不破坏碰撞的独立毛发 Tick？（回答验收第 4 问）

**结论：存在。且未来修复绝对不应修改主循环，不应修改 `fwTimer` 计时器，也不应恢复无碰撞的显示插值/外推；唯一干净的改动面位于“毛发 Solver 参数化 + 毛发碰撞/姿态调度”。**

逐层论证如下：

1. **不能改主循环（`0x00812620`）**：
   主循环与渲染/Present 1:1 锁步，且游戏逻辑、动画、物理、世界碰撞均原生支持按渲染帧实时 `dt_game` 正确以 `1.000×` 运行。若强行把主循环拆回 30 Hz，会把动画、相机、输入响应与世界物理全部拉回 30 Hz，背离 60+ fps 原生 PC 目标。
2. **不能改通用计时器（`fwTimer` / 9 域）**：
   当前 `2934dab` 经 A/B/C 实测证实，全部 9 个计时域在 30 / 43 / 46 / 93+ fps 下均已严格以 `1.000×` 墙钟推进、无任何下限膨胀。改动 `fwTimer` 会破坏全局游戏时间语义。
3. **不能恢复无碰撞的显示插值/外推（`smh_display_smooth.hlsl`）**：
   R17/R19 已证明在 `g_sim_buf` 上做无碰撞外推或刚性发根带动会在高帧率或快速转头时穿入帽体/身体（因为绕过了 `CS_SolvePerVertConstraint` 对 `slot 22` 碰撞胶囊的投影）。
4. **两条不改游戏时间、不破坏碰撞的独立毛发路径（均位于毛发 Solver 与毛发碰撞调度层）**：
   - **路线 1（推荐终态：离线重参数化毛发 Solver + 碰撞同频调度至渲染帧率）**：
     - **改哪里**：**毛发 Solver**（离线改写 `assets/shaders.rpf` 中 `smh_sim_*` DXIL 的 30 Hz 硬编码公式：`900*dt²`、`saturate(-9.9*dt + 1.165)`、`15*dt` 与 Gauss-Seidel/XPBD 合规度，并将 `0x04ed92d0` 线性阻尼 `1 - k*dt` 改为帧率无关的指数阻尼 `exp(-k*dt)`）+ **碰撞/迭代调度**（保持 `CS_SolvePerVertConstraint` 碰撞与 `CS_WavePerSplineConstraint_32`/`CS_SolvePerSplineConstraint` 约束在同一渲染帧率 Tick 中同步消费本帧 `g_pose_buf` 与 `slot 22` 碰撞体，同时校准每帧迭代/子步预算而不使用原版失控的 `fps_ratio` 放大）。
     - **优点**：游戏时间语义 `0` 改动；毛发解算、毛发碰撞、骨骼蒙皮 `g_pose_buf`、帽体/身体碰撞体与 TAA2 `prev/cur` 全部同频运行于 60+ Hz，彻底消除 30 Hz 阶跃且天然每帧执行完整胶囊碰撞投影；同时可移除 `smh_hair.rs` 的 30 Hz 累加器与 2× 缓冲分槽负担。
   - **路线 2（保守备选：维持 30 Hz 独立毛发 Tick，修正碰撞/姿态调度对齐）**：
     - **改哪里**：**毛发碰撞与姿态调度**（保留当前 `smh_hair.rs` 30 Hz 权威解算与碰撞，不外推显示；若在高速动作中仍发现保持帧因骨骼继续推进导致的贴合/穿模，改为在 30 Hz 步进边界对 `g_pose_buf` 与碰撞体做时间对齐，或在保持帧只执行“无外推、仅碰撞投影”的轻量后投影，而非自由外推）。
     - **权衡**：能守住 0 加速与碰撞不穿模，但毛发运动本身仍停留在 30 Hz 阶跃，无法达到真正 60+ Hz 丝滑动态。
   - **附带前置诊断项（下轮若要量化验证路线 1/2）**：需先单点修复 R41 遗留的 `DIAG_TIMING_DISPATCH` `prog_hash_key16` 键名不匹配问题（或在 `smh_hair.rs` 补默认关闭只读计数器），以便在真卡上直接实测按着色器的毛发派发次数、迭代数与 `dt_sub`。

---

## 6. 未测项与诚实边界声明

1. **当前 `2934dab` 按着色器粒度的毛发动态派发次数与 `iters_avg`**：因 R41 后 `cmdlist.rs:2613` 传入 `prog_hash_key16(st.comp_prog_hash)` 导致 `DIAG_TIMING_DISPATCH` 匹配 `0` 个着色器，本轮未直接测得 `2934dab` 逐着色器计数（仅直接测得 `smh_inst_avg`、`smh_max_sub` 与 9 个计时域）。
2. **旧历史锚点（`62a60e2`、`0412cb4`、`3300bb7`）动态运行时二分**：本轮仅做只读 Git 静态源码/补丁审计，未回退、未重建、未在当前环境启动旧锚点；文档所引历史派发数字均明确标明来自 R16/R17 归档目录。
3. **7 路线性能全表与回归画面对比**：本轮为纯 Tick 调查轮，未跑 7 路线全表，未跑 Xbox 回归帧像素对比，也未测试 NVIDIA / Intel 显卡。
4. **Condition C（1280×720）定位**：仅用于放大按帧驱动差异并产生 `>60 FPS` 3D 帧样本，不纳入 1440p 性能表。
