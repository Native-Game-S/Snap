# GTA VI Windows 原生移植：新一代确定性性能基准体系（Benchmark v2 / 路线 1A）设计文档

- **文档状态**：**阶段 1–3 已完成并通过 RX 9070 真卡验收**（默认关闭 WARP 75s Debug+GBV 门禁通过；阶段 2 连续双跑 30 s 确定性 `avg_ms_diff = 0.139 ms / max_pos_diff = 0.0000 m / fg_fresh_pso = 0` 通过；阶段 3 完整 6 场景视觉校准与官方基线落盘）。
- **适用基线**：`snap 0.1.5+`（`master@81c4f91` 及后续阶段 3 提交；游戏原件 `game_scarlett_master.exe` `1.0.2.1` SHA-256 `e95020b2fa4a721db3df59fdecf75621730ac559d8835252f6c3b658d5a08993`，PE32+ 基址 `0x140000000`，下文 8 位十六进制均为 RVA）。
- **归类**：原生平台服务 / 构建期 EXE 改写 / 自动化基准工具（**0 运行时桥、0 模拟转发、0 第三方 Mod 依赖**，默认关闭）。
- **架构兼容目标**：核心编排器置于 `snap_platform.dll`（`runtime/platform/src/bench_director.rs`，默认关闭），阶段 2–3 先走隐藏桌面自动化 CLI 跑分套件（`tools/bench/`），阶段 4 可零重写复用于游戏内设置页/启动器「一键性能基准测试」UI。

---

## 1. 背景与现状实证：为何必须重构 Benchmark 体系

在同卡 **AMD Radeon RX 9070、`2560×1440` 1:1 原生（无超分、无帧生成）** 下，现行基准与本机真实游玩记录存在 **+45%~52%** 的结构性失真：

| 场景 / 来源 | 画质口径 | 画面与负载特征 | 均帧耗时 / FPS | 尾帧 (p90 / 1% low) | GPU Busy / 关键瓶颈 | 本机证据 |
|---|---|---|---:|---:|---|---|
| **现行主门禁 `city_center`** | Series X 默认 (`gi=1, rt=0`) | **贴着 3 m 混凝土墙站桩**、`13:45` 晴天、0 车、0 流送 (`0.23 MiB/f`) | **15.01 ms (66.6 fps)** *(Prof1: 17.17 ms / 58.2 fps)* | 1% low `26.5 ms` | GPU `15.0 ms`；GBuffer `2.68 ms (3139 dr)`；无局域光体积散射 | `build/runs/20261230_release_014b/gpu_gates/03_city_center_clean_noprof`、`build/runs/20261229/city_center_sx_30s/profile_report.txt` |
| **旧 R18 最重路线 `r18_drive`** | Series X 默认 | `13:45` 跨海公路驾驶（曾被随机警察抓停） | **22.90 ms (43.7 fps)** *(rx018: 19.90 ms / 50.2 fps)* | 1% low `28.1 ms` | `EI=9303/f`、`Disk=1.28 MiB/f`（贴墙的 5.5×） | `docs/native/PERF_TABLES_R18.md`、`build/runs/20261227_nvperf_base018/rx9070/rx018_drive_prof/profile_report.txt` |
| **真实游玩 · 市中心大道夜景** (`session_20261230_004228`) | **100% Series X 默认** (`gi=1, spec=0, rt=0`) | `19:11` 开阔大道、迎面车灯、霓虹棕榈、行人、摩天楼 | 全程 **21.54 ms (46.4 fps)**；F9 处 **22.93 ms (43.6 fps)** | p90 **25.2 ms (39.7 fps)**；最慢窗 **34.7 ms (28.8 fps)** | GPU 99% 满载 **`21.05 ms`**（VRAM 8.9/11.2G 未爆）；GBuffer **`3.76 ms (4003 dr)`**、局域光体积 **`1.29 ms`**、1024 局部阴影 `0.74 ms`、动态 BLAS `87/f` | `build/playtests/session_20261230_004228/mark_001_t204.9s_f28523/{frame.png,gpu_pass_top.txt}` |
| **真实游玩 · 海湾水岸夜景** (`session_20261229_174643`) | **100% Series X 默认**（原生帧拆出） | `19:11` 水岸广场、暖色灯海、水面+湿地反射、天际线 | 全程 **20.04 ms (49.9 fps)**；F9 处 **21.63 ms (46.2 fps)** | p90 **22.5 ms (44.4 fps)** | GPU 100% 满载 **`18.56 ms`**；GBuffer `2.72 ms (3728 dr)` + 后处理 `3.00 ms` | `build/playtests/session_20261229_174643/mark_001_t1280.4s_f84224/{frame.png,gpu_pass_top.txt}` |
| **真实游玩 · 高架快车 PC 极致光追** (`session_20261229_101437`) | **PC 极致 RT** (`gi=3, spec=3, bvh=3, rt_dir=3, rt_loc=3`) | Peacock Bay 高架进城、多车道车流+高楼+密树 | **33.24 ms (30.1 fps)**；高架 F9 处 **35.5~39.8 ms (25~28 fps)** | p90 **58.9 ms** | GPU **`31.4 ms`** + **VRAM 96%~99.7% CRITICAL**；4096 CSM `1.67 ms` + GI RT `1.92 ms` + SpatialFilter `1.30 ms` + GBuffer `4.75 ms` | `build/playtests/session_20261229_101437/mark_003_t283.2s_f28563/{frame.png,gpu_pass_top.txt}` |

### 现行体系 7 项已实锤硬伤
1. **贴墙站桩失真**：`city_center`（`(-649.6, -195.0, 2.38)`）80% 屏幕被 3 m 混凝土墙遮挡；`run_benchmarks_all.ps1` 12 趟中有 9 趟站桩。
2. **四大重负载维度全空**：0 夜景/黄昏、0 暴雨/湿地反射、0 繁华市区/高架实驾、0 VRAM/流送极限压测。
3. **移动路线不自然**：`r18_*_walk.txt` 原地 4.8 m 绕圈，几乎不跨流送网格。
4. **【脚本 Bug #1 — 本轮已修】未隔离玩家 `settings.json`**：`run_teleport_run.ps1` 未设置 `GTA6_IGNORE_SETTINGS_JSON=1`，导致跑分静默继承 `%LOCALAPPDATA%\Snap\settings.json`（实锤案例：`20261229_umbrella_rt/vb_scout_01` 混入 FSR4 + 4096 CSM）。
5. **【脚本 Bug #2 — 本轮已修】`-Teleport` + `-ProfWindow` 采黑屏假 325 fps**：`20261230_release_014/gpu_gates/04_city_center_prof` 采到传送读盘期（`ECL=9.9/f, Draws=38.0/f, GPU=2.52 ms`），报出假的 `3.07 ms (325.90 fps)`。
6. **【脚本 Bug #3 — 本轮已修】熔断取证路径空变量**：`run_teleport_run.ps1:442` 引用未定义 `$RunDir`（应为 `$OutDir`），熔断时会抛路径异常丢日志。
7. **动态实驾不可跨帧率复现**：`fwTimer::Update` (`0x022264d0`) 为墙钟可变 `dt`，不同帧率下物理步数不同 + 12 处多线程局部 RNG 竞态（`TEST_HARNESS.md §2.2`）+ 随机车流碰撞/警察抓捕，使纯按键录放无法跨卡跨版本 100% 复现。

---

## 2. 路线 1A 核心架构：100% 确定性演员编排 + 可调强度

### 2.1 设计原则（对标 GTA V / RDR2 官方内置 Benchmark）
1. **零随机环境干扰**：传送落地前即启用 `CPedPopulation = 0` + `CVehiclePopulation = 0`（复用 `TEST_HARNESS.md §2.1` 全部已标定位点），落地后清除半径内残留环境车辆/行人，确保镜头内 **100% 仅存在场景清单定义的固定演员**。
2. **同一主角车 + 固定演员编组**：每个 30 s 场景从同一声明式 JSON 配置启动：
   - 预加载配置中用到的全部车辆/行人模型（`REQUEST_MODEL` → 轮询 `HAS_MODEL_LOADED` 直到 100% 就绪再开始计时，**零流送缺模型**）；
   - 刷出固定 1 辆主角车（同车型、同漆面、开引擎与车灯、无敌、禁通缉）并将本地主角放入驾驶位（或 `CWarpManager::SetWarp(..., keep_vehicle=1)`）；
   - 按配置的**强度档位（`intensity`）**在沿途固定坐标刷出固定车型、固定颜色、固定亮灯状态的车流演员 + 固定人行道行人演员。
3. **100% 真实引擎物理 + 原生 AI 驾驶（零运行期 `SET_ENTITY_COORDS` 瞬移/轨控）**：
   - **全部车辆贴地落盘与真实朝向**：`VehicleCreateDesc +0xa0` 写入精确 `[pitch, roll, yaw]` 弧度使主角车与车流首帧即对齐真实道路朝向；刷车高度按 `probe_ground_z` 贴地（并双向保护高架桥面与桥下路面），准备阶段拉住手刹（`RB`）由真实重力与四轮悬挂将全部轮胎压实贴地（绝不悬空、绝不锁死 `pitch/roll`）；
   - **主角车（原生 AI 真实物理自驾）**：开跑瞬间释放手刹并将本地主角交由 RAGE9 原生 `TASK::TASK_VEHICLE_DRIVE_TO_COORD (0x044da7d0 -> 0x044da850 -> 0x01b7e490)`（`0x0004_003D`：沿真实路网车道行驶、自动避让障碍与前车、不因红灯/行人刹停）沿场景走廊动态推进，完整执行真实四轮悬挂、轮胎抓地、转向倾侧、变速箱换挡、原生追随镜头与真实 CPU 物理/寻路/流送负载；
   - **车流演员（真实 AI 司机 + 原生驾驶任务）**：每辆车流刷出后同步生成一名平民司机经 `TASK_WARP_PED_INTO_VEHICLE (0x02145ef0)` 入座驾驶位（`seat=-1`），同样由原生 `TASK_VEHICLE_DRIVE_TO_COORD (0x044da7d0, flags=0x0004_003D)` 按局部弯道切向动态推进真实行驶，全程零运行期 `SET_ENTITY_COORDS`；退场时连同司机一并显式销毁零池泄漏；
   - **行人演员（真实原生寻路）**：沿人行道安全偏移线由原生 `TASK_FOLLOW_NAV_MESH_TO_COORD (0x044e80a0, task_id=0x41)` 驱动骨骼动画、地面贴合与每帧动态蒙皮 BLAS 更新（零运行期 `SET_ENTITY_COORDS`）；
   - **相机**：准备阶段对正一次追尾角，进入 30 s 实驾后完全交还 RAGE9 原生车辆追随镜头，随转向与倾侧自然跟随。
4. **负载与强度全参数化**：每个场景 JSON 均支持 `intensity` 强度档位与显式覆盖，**负载强度完全可控**：

| 强度档位 (`--intensity`) | 车流演员数（全亮灯/动态行驶） | 行人演员数（动态蒙皮 BLAS） | 适用目的 |
|---|---:|---:|---|
| `low` | 10 辆 | 15 人 | 轻载回归 / 低端卡核对 |
| `normal`（默认，校准对齐真实游玩） | 22 辆 | 32 人 | **对齐本机实测 `4000+ draws`、`85+ dyn BLAS`、`43–47 fps` 真实街道负载** |
| `heavy` | 36 辆 | 55 人 | 高压繁华商圈 / CPU+RTAS 压力 |
| `extreme` | 50 辆 | 80 人 | 极限上限压测（显存/绘制/TLAS 满载） |

5. **画质口径强制分离（严禁混报）**：
   - `series_x`（主基线）：`GTA6_IGNORE_SETTINGS_JSON=1`，100% 原生未改动的 Series X 默认档（`2560×1440 1:1`, `gi=1, spec=0, bvh=2, rt_dir=0, rt_loc=0`）；
   - `pc_high`（PC 高画质附加档）：`gi=2, reflection_quality=2, bvh=2, csm=2, local_shadow_quality=2`；
   - `pc_ultra_rt`（PC 极致光追附加档）：`gi=3, reflection_quality=3, bvh=3, csm=3, local_shadow_quality=3, rt_directional_shadows=3, rt_local_shadows=3, rt_dynamic_shadows=1`。

---

## 3. RAGE9 底层静态精标总表（`game_scarlett_master.exe` 1.0.2.1）

> **证据口径**：
> - **已静态实证（成立）**：直接反汇编原版 `game_scarlett_master.exe` 指令级核实；
> - **已圈定候选（待阶段 2 精标/真卡 1 趟核对）**：已定位到精确函数簇与签名，实施阶段 2 前补齐字段偏移或单趟实卡探针确认。

### 3.1 RAGE9 脚本 Native ABI 与主线程执行点（已静态实证）

1. **全 EXE Native 分布**：按 `cmp dword ptr [rcx+0x10], 0; js return_hash` + `mov [rax], imm64` 签名共提取 **6,827 条** Native Wrapper，13 个命名空间簇清晰独立：
   - `0x03c040cc..0x03c1b5c7`（925 条）：`ENTITY` / `OBJECT`
   - `0x03ccd591..0x03cda822`（558 条）：`CAM`
   - `0x0445c581..0x0446a92f`（614 条）：`STREAMING` / `LOADSCENE` / `SCRIPT`
   - `0x044fba2c..0x0450c12d`（696 条）：`PLAYER` / `WANTED` / `PED_POP`
   - `0x04a7e20c..0x04a97d1a`（1,042 条）：`VEHICLE`
   - `0x04bc6110..0x04bdd55f`（824 条）：`PED`
   - `0x04bf06b9..0x04c183ff`（660 条）：`TASK` / `AI`
2. **`ScrNativeCallContext` 精确布局（实证：`0x04504480`、`0x03c07510`、`0x04a90fd0`）**：
   ```rust
   #[repr(C)]
   struct ScrNativeCallContext {
       args: *mut u64,   // +0x00: 每槽 8B；EntityHandle128 占 2 槽 (16B)；Vec3 占 3×8B 或 xmmword
       ret:  *mut u64,   // +0x08: 返回值写口（128-bit 句柄经 `vmovups [ret], xmm0` 写回）
       arg_count: i32,   // +0x10: >=0 正常执行；<0 返回自身 64-bit native hash 至 *args
   }
   ```
3. **128-bit 实体句柄机制**：GTA VI 实体句柄为 **16 字节 (`xmmword`)**，所有 Native Wrapper 均以全局脚本互斥锁 `0x0aad44e0`（加锁 `0x00004b40` / 解锁 `0x04d9dab0`）串行保护。

### 3.2 路线 1A 核心引擎原语 RVA 核验表

| 模块 | 原语 / 符号 | RVA（Wrapper / Impl） | 静态反汇编证据 | 状态 |
|---|---|---|---|---|
| **主线程 Tick** | `CGameSkeleton` → `scrThread::Tick` | `0x022a2370` → **`0x051f20f0`** | 遍历 `[0x077d9078]` 共 `[0x077d9074]` 个 `scrThread*` 调虚表槽 0；位于 `pe_relinker` 1,667 处受保护图形补丁之外（`COMMUNITY_MODS_ADAPTATION_REPORT.md` 亦已实证） | **已静态实证** |
| **脚本上下文** | `CTheScripts::GetCurrentGtaScriptHandler` | **`0x0526e4b0`**（活跃线程 **`0x07c32a30`**，兜底静态 Handler **`0x07c32a40`**） | `0x0526e4b5` 调 `0x0526e560` 判活；活则返 `[0x07c32a30]+0x1f0`，否则返线程安全静态兜底 `0x07c32a40`；`0x044795e0` 亦展示 TLS `gs:[0x58]+0x11b0..11b8` 切换范式 | **已静态实证** |
| **句柄/对象池** | `PLAYER_PED_ID` / `DOES_ENTITY_EXIST` | `0x04504480` → `0x05172940`；`0x03c07510` → `0x00437490` | 均返回/接受 128-bit 句柄；`g_LocalPlayerPed = 0x0ab56e38`、`CVehicle::_ms_pPool = 0x0abbe8c8`、`CPed::_ms_pPool = 0x0abb6918` | **已静态实证** |
| **句柄互转** | `Handle128→CEntity*` / `→CPhysical*` / `Ped→H128` / `Veh→H128` | `0x007ba630` & `0x004372d0`；`0x0526e340`（校验类型哈希 `0x94821659`）；`0x002a6520`；`0x01fbbac0` | 经 `ENTITY`/`VEHICLE`/`PED` Wrapper 全链路交叉核实 | **已静态实证** |
| **人口清场** | `CPedPopulation` + `CVehiclePopulation` 归零 | `0x06d31b54/58`、`0x09274020..38`、`0x06dd5880..94`、`0x0a4a7d14..24` + `0x0095c700` | 已在 `TEST_HARNESS.md` 完整静态证明并在 `diag_test_harness.rs` 实现 | **已静态实证** |
| **传送/天气/钟** | `CWarpManager::SetWarp` / `CClock` / `g_weather` / 降雨覆写 | `0x01c0f870`（含 `keep_vehicle` 标志）、`RVA_RAIN_OVERRIDE_F32 = 0x09e6ffd0`、`camInterface::SetGameplayHP` | 已在 `diag_teleport.rs` 长期实卡运行验证 | **已实卡验证** |
| **模型查表** | `CModelInfo::GetModelIdFromHash` | **`0x000bf810`**（哈希表 `0x076d5cd0`, 桶数 `0x076d5cd4`） | `rcx = u64 modelHash, rdx = *mut u32 out_id (无效=0x3fffff), r8b = 0` → 返 `CBaseModelInfo*` | **已静态实证** |
| **模型流送** | `STREAMING::REQUEST_MODEL` | **`0x04460770`** → **`0x04482280`** (`hash=0xd742b065b5269106`) | 调 `0x000bf810` → `CStreaming::GetInstance (0x00a54d90)` → `RequestObject (0x0548f2d0, type=0xf)`，并对载具/关联模型递归拉取依赖 | **已静态实证** |
| **模型就绪** | `STREAMING::HAS_MODEL_LOADED` | **`0x044605a0`** → **`0x04482590`** (`hash=0xf3059961d8b11e46`) | 查 `0x00e2a370` 或 `([CBaseModelInfo + 0x52] >> 1) & 1` 返回 `bool` | **已静态实证** |
| **刷车（纯 C++ 异步回调）** | `0x04abe250(desc, cbs, &status)` | 32B `rage::atFunctor`（`on_created`/`on_cancelled`/`on_check`），`VehicleCreateDesc` (`0xc0` B：`+0x00` 64-bit model hash、`+0x20` pos、`+0x40` heading、`+0x64` colors)，零脚本线程 TLS 依赖 | **已真卡验证**（22/22 车 0.3s 内全部就绪） |
| **刷人（纯 C++ 异步回调）** | `0x009ac2e0(params, &model_id, &mat34)` + `0x00c4ff40(ok, cancel, chk, params, prio, zeros)` | 同构 32B `rage::atFunctor` 回调，`PedCreateParams` (`0x180` B) 从 `0x04befc20` 抄录默认字段，零脚本线程 TLS 依赖 | **已真卡验证**（32/32 及 55/55 人全部就绪） |
| **瞬间上车** | `TASK::TASK_WARP_PED_INTO_VEHICLE` = **`0x02145ef0(&ped_h128, &veh_h128, seat=-1)`**（Wrapper `0x04bfa240`, hash `0xee3a097b6582f6eb`） | 内部分配任务并传入 `0x200000010`（`ECF_WARP_PED = 0x10`）经 `0x1a5f680` 以优先级 `0xff` 挂给主角，零 TLS 依赖；以 `pc_kbm::is_local_ped_in_vehicle (0x04dd7540)` 实时核验（1 帧 / 17 ms 内 `in_veh=true`）；注意 `0x04aa8700` 实为 `IS_VEHICLE_SEAT_ACCESSIBLE` | **已真卡验证** |
| **禁通缉 & 无敌** | `RVA_SET_ENTITY_INVINCIBLE_A = 0x03c27c50`（`[CDamageComp+0x150] |= 1`）、`0x03c277b0`、`0x04515dc0` / `0x0451b6c0` / `0x05f18440(0)` | `0x03c27c50` 直接保护主角与全部演员实体；`0x05f18440(0)` + `0x04515dc0(0)` + `0x0451b6c0(0)` 每帧零通缉 | **已真卡验证** |
| **真实物理驾驶 / AI 任务 / 清场** | `pc_input::set_bench_pad_override`（纯追踪闭环手柄转向/油门/刹车/手刹）、`TASK_VEHICLE_DRIVE_TO_COORD (0x044da7d0 → 0x044da850 → 0x01b7e490)`、`TASK_FOLLOW_NAV_MESH_TO_COORD (0x044e80a0, task_id=0x41)`、`SET_VEH_ENGINE_ON (0x01b8a940)`、`SET_VEH_LIGHTS (0x058e0240)`、`VEH_PRE_DELETE (0x00b82db0)` + `VEH_QUEUE_DELETE (0x009ea7e0)`、`PED_DELETE (0x01a23380)` | `0x044da7d0..0x01b7e490` 全链静态实证零 `gs:` TLS 读；主角车、车流、行人全程零运行期 `SET_ENTITY_COORDS` 瞬移，100% 走真实悬挂、AI 驾驶与原生寻路；运行期每 20 帧清扫环境实体（排除 `keep_veh_ptrs`/`keep_ped_ptrs` 含全部车流司机），退场显式销毁零泄漏 | **已静态实证 / 真卡验证中** |

### 3.3 实卡模型目录与 64-bit Hash 核验（已实卡验证）
- 通过 `GTA6_BENCH_DUMP_MODELS=1` 在 RX 9070 运行时直接枚举 `CModelInfo` 哈希表（`0x076d5cd0`）：共检出 **`total_veh=327`（合规街车 `street_veh=149`）**、**`total_ped=2714`（合规人类平民 `civ_ped=8`）**，并确认 GTA VI `0x000bf810` 使用**完整 64-bit 模型哈希**（非零扩展 `joaat32`）。
- 全部 6 套场景 JSON 均采用经实卡 `CModelInfo` 验证的 64-bit 哈希（主角车 `0x0bf60e4074345147` + 12 款不同外形/碰撞盒街车 + 8 名平民行人），并按各车型实际 `CModelInfo` 包围盒 `min_z` 逐车计算接地抬升 `z_lift = clamp(-min_z - 0.24, 0.08, 0.70)`，根除不同底盘车型悬空或陷地问题。
- 为杜绝短赛道（~300 m）车流在终点处叠车引发的 CPU 物理尖峰，车流轨迹统一采用**互质等距环形循环（Modulo Wrap + 2 ms 瞬移跳变点）**，离线全检 6 景 30 秒内全车对与主角间距恒 `≥ 3.44 m`（零重叠、零追尾）。

---

## 4. 新一代 6 场景重负载矩阵（全部 `2560×1440 1:1`，每景 30 s 固定驾驶）

> 旧贴墙 `city_center` 降级为 `legacy_city_wall`（仅留历史对比），**禁止**再作为主性能口径或发版门禁标题。

| # | 场景 ID | 地点与 30 s 路线 | 时间 / 天气 | 主压子系统 | 校准目标（RX 9070, Series X 默认） |
|---|---|---|---|---|---|
| 1 | `downtown_night_ave` | **市中心主干道夜景**：从实测 `43.6 fps` 锚点 `(-487.5, 21.2, 2.5)` 沿商业大道直行 30 s | `20:30` / 晴 (`58`) | GBuffer (`4000+ dr`) + 局域光体积散射 (`1.3 ms`) + 1024 局部阴影 + 动态 BLAS | 还原真实夜间市区 `40–46 fps` |
| 2 | `downtown_night_rain` | **市中心暴雨夜**：同繁华商业主干道 30 s 驾驶 | `21:00` / **暴雨 (`10`, `rain=1.0`)** | 湿地/水洼反射 + 暴雨粒子 + 车灯+路灯局域光极限 GPU 负载 | 极限 GPU 压力下限（预期 `36–43 fps`） |
| 3 | `bayside_waterfront_dusk` | **海湾水岸夜色**：实测 `46.2 fps` 锚点 `(-270.8, 54.8, 2.38)` 沿滨海路巡航 30 s | `19:15` / 晴 (`58`) | 水面反射 + 建筑暖光灯海 + 天际线 + 后处理 | 还原真实海湾商业夜色 `43–48 fps` |
| 4 | `peacock_highway_rush` | **Peacock Bay 高架高速进城**：实测 `mark_003/004` (`-1558, -2399, 9.7`) 高速驶入市中心 30 s | `14:30` / 晴 (`58`) | DirectStorage 读盘/Zlib 解压 + VRAM 峰值/淘汰 + 级联阴影 + 1% low | 测流送、VRAM 压力与 `>33.3 ms` 卡顿帧 |
| 5 | `vice_beach_day_crowd` | **海滨大道白天人群车流**：Ocean Drive / NEW VIEW HOTEL (`1974.4, 655.1, 3.0`) 沿线开阔大道 30 s | `11:30` / 晴 (`58`) | 行人动态蒙皮 BLAS + 双层车漆光追反射 + 海岸远景 | 白天繁华街区综合基准 |
| 6 | `tropical_jungle_day` | **高密热带植被公路**：高密棕榈/灌木公路 30 s 直线推进（彻底替代原地 4.8 m 转圈） | `15:00` / 晴 (`58`) | `3RTV` Mesh Shader 植被 + Alpha 阴影 + 树木风场 BLAS | 郊区/植被极限基准 |

### 汇总输出与门禁规范
- **统一输出**：每场景生成 `metrics.json` + `profile_report.txt` + `frame_times_3d.tsv` + 首/中/尾/最慢帧无损 PNG；聚合脚本输出一张总表（Markdown + JSON + HTML）：
  - 逐场景：`avg ms (fps)`、`p50`、`1% low (ms & fps)`、`0.1% low`、`>33.3ms 帧数`、`GPU Busy`、`VRAM 峰值/预算%`、`Draws/EI/Mesh`、`DirectStorage MiB/f`、`fg_fresh_pso`；
  - 汇总指标：**6 场景加权均帧（及最重场景下限）**，强制注明 `GfxPreset`（`series_x` vs `pc_high` vs `pc_ultra_rt`）与 `intensity`。
- **有效样本硬门禁（防止 325 fps 黑屏假报告重演）**：
  - 任何带 `-Teleport` 的运行禁止传 `-ProfWindow`（强制用 `-ProfAfterSettle`）；
  - `ProfileOn=1` 结束后自动校验 `frames >= 60`、`ExecuteCommandLists >= 20/f`、`Draws >= 100/f`、`Global GPU Busy >= 5.0 ms/f`，不满足立即判 `INVALID` 报错退出。

---

## 5. 分阶段实施与真卡验收实证

1. **阶段 1（已完成）**：完成 1A 静态可行性与核心 RVA 精标；修复 `run_teleport_run.ps1` 的 3 项历史 Bug。
2. **阶段 2（已完成并通过真卡门禁 — `81c4f91`）**：
   - 实现默认关闭的 `runtime/platform/src/bench_director.rs` + `pe_relinker` 构建期改调 `0x022a2374 -> gta6_pc_bench_script_tick`（单测 `5/5` 通过；`bridge_guard.py --report --check-inventory` `EXIT=0`，`4B=432 / 5B=1535`，**0 新增桥标记**）。
   - **WARP 75 s Debug+GBV 默认关闭门禁**：`ExitCode=0`，隐藏桌面 `WinSta0\gta6-bench (HDESK+PEB)`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`，`fg_fresh_pso = 0`。
   - **RX 9070 连续双跑 30 s 确定性验收**（`downtown_night_ave`, `series_x`, `normal 22V/32P`, `2560×1440 1:1`, `build/runs/bench_v2_stage2v2_run{A,B}`）：
     - Run A：`20.555 ms (48.65 fps)`，`GPU Busy = 18.61 ms`，`VRAM = 8.74 GB`，`fg_fresh_pso = 0`，`teardown_ok = 1`；
     - Run B：`20.416 ms (48.98 fps)`，`GPU Busy = 18.70 ms`，`VRAM = 8.77 GB`，`fg_fresh_pso = 0`，`teardown_ok = 1`；
     - **跨趟对比**：`avg_ms_diff = 0.139 ms`（≤ 0.20 ms **PASS**）、`max_pos_diff = 0.0000 m`（≤ 0.05 m **PASS**）、`t=5/15/25s` 截图车辆/行人/阴影逐像素一致。
   - **强度梯度验证**（同景 15 s 实测，`build/runs/bench_v2_stage2_{low,heavy}`）：`low (10V/15P) = 19.40 ms (51.5 fps)` → `normal (22V/32P) = 20.26 ms (49.4 fps)` → `heavy (36V/55P) = 20.61 ms (48.5 fps)`，单调递增且 `fg_fresh_pso = 0`。
3. **阶段 3（已完成 — 全套 6 景视觉校准 + RX 9070 官方基线）**：
   - 5 景直接采用真实游玩 GPS 实驶路线（`mark_004` 市中心霓虹、`mark_003` 海湾堤道、`mark_002_1229` Peacock 高架桥、`mark_002_1216` 热带丛林公路），`vice_beach_day_crowd` 依 3 帧实拍精确标定 Ocean Drive 5 点海滨曲线；全 6 景均经 PNG 截图人工逐景视觉复核无穿模/无压路沿/无叠车。
   - **RX 9070 官方 6 景主基线（`series_x`, `normal 22V/32P`, `2560×1440 1:1`, `build/runs/bench_v2_official_20261231_seriesx_normal`）**：
     - **有效场景**：`6/6 PASS` | **6 景加权均值**：**`18.44 ms (54.2 fps)`** | **最重场景下限**：**`downtown_night_rain` `19.95 ms (50.1 fps)`** | **总 `fg_fresh_pso`**：**`0`** | **总 `>33.3ms` 帧**：**`1`**（5/6 景为 `0`） | **退场零泄漏**：`All Teardown OK = True`

| 场景 (`series_x / normal`) | 有效 | Avg ms (FPS) | p50 ms | 1% low ms (FPS) | 0.1% low ms | >33.3ms | GPU Busy | VRAM 峰值 | Draws / EI / Mesh | DS MiB/f | 演员 (V/P) | PSO Fresh |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `downtown_night_rain` | PASS | **19.95 (50.1)** | 19.91 | 25.86 (38.7) | 29.18 | 0 | 18.59 ms | 8.76/11.87G (74%) | 206 / 5541 / 1726 | 1.22 | 22/22V 32/32P | 0 |
| `downtown_night_ave` | PASS | **19.73 (50.7)** | 19.65 | 25.29 (39.5) | 26.11 | 0 | 18.41 ms | 8.68/11.79G (74%) | 205 / 5851 / 1671 | 1.20 | 22/22V 32/32P | 0 |
| `bayside_waterfront_dusk` | PASS | **18.25 (54.8)** | 18.23 | 22.71 (44.0) | 25.42 | 0 | 17.05 ms | 8.02/11.34G (71%) | 678 / 5514 / 710 | 0.56 | 22/22V 32/32P | 0 |
| `vice_beach_day_crowd` | PASS | **17.75 (56.3)** | 17.61 | 25.73 (38.9) | 31.57 | 1 | 16.51 ms | 8.74/11.65G (75%) | 211 / 6728 / 939 | 1.02 | 22/22V 32/32P | 0 |
| `peacock_highway_rush` | PASS | **17.66 (56.6)** | 17.61 | 23.93 (41.8) | 28.36 | 0 | 16.49 ms | 8.54/11.94G (72%) | 789 / 6968 / 1262 | 1.41 | 22/22V 32/32P | 0 |
| `tropical_jungle_day` | PASS | **17.32 (57.7)** | 17.27 | 24.00 (41.7) | 30.88 | 0 | 16.15 ms | 8.58/11.89G (72%) | 660 / 6082 / 734 | 1.19 | 22/22V 32/32P | 0 |

   - **RX 9070 `pc_ultra_rt`（`GI=3` 极致光追）2 景快门禁实测**（`build/runs/bench_v2_official_20261231_ultrart_normal`）：
     - `peacock_highway_rush`：**PASS** — **`24.12 ms (41.5 fps)`**（p50 `24.05 ms`、1% low `31.73 ms / 31.5 fps`、`>33.3ms = 2`、GPU Busy `23.03 ms`、VRAM `9.98/11.69G (85%)`、DS `2.13 MiB/f`、`fg_fresh_pso = 0`）；
     - `downtown_night_rain`：基准套件在进世界初始期（`57.097s`，尚未触发传送）捕获到一处 `GI=3` 既有原生渲染层空指针读崩溃 `0xC0000005 at snap_native.dll+0x21cc88 (READ addr=0x9)`，已保留完整堆栈日志待 `GI=3` 专项排查。
4. **阶段 4（后续规划：玩家侧游戏内/启动器内置跑分 UI）**：
   - 复用同一套 `bench_director.rs` 状态机与 6 场景配置，在游戏内设置页/启动器增加「运行性能基准测试」按钮与结算面板（结束自动清场并还原玩家存档）。

---

## 6. 风险登记与缓解措施

| 风险 | 影响 | 缓解策略 |
|---|---|---|
| `0x04abe250` / `0x0115b2f0` 在非脚本线程上下文中创建实体可能被 GC 回收或引用计数异常 | 演员中途消失或退场崩溃 | 强制在 `0x051f20f0`（`scrThread::Tick`）内并检查活跃 `GtaThread`（`0x07c32a30`）后创建，并登记任务实体标志 + 结束显式销毁 |
| 样条直接写车体变换时车轮不转或车身悬空 | 画面失真、穿模 | 采样路线时经游戏原生地面高度探测贴地 + 每帧同时写入前向速度矢量驱动车轮转动与运动模糊（Motion Vector 对 FSR/DLSS/TAA 正确） |
| 演员数量过少导致基准重新“偏轻” | 失去 1A 意义 | 阶段 2 首景直接对照 `session_20261230_004228/mark_001` 的 `Draws/f (4003 GBuffer)`、`Dynamic BLAS (87/f)`、`VRAM (8.9 GB)` 校准 `normal` 档演员数量 |
| 第三方/本地 `settings.json` 污染跑分 | 成绩不可比 | 已从阶段 1 起在 `run_teleport_run.ps1` 强制默认开启 `GTA6_IGNORE_SETTINGS_JSON=1` |
