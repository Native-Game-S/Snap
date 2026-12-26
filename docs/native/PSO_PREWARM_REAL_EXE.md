# 真 `doomsday.exe --prewarm-pso` 进程内 PSO 预热与冒充宿主移除

> **回滚点**：annotated tag `pre-real-exe-prewarm`（指向 `0ee3171`）；后续 N 卡诊断/自检分支回滚 tag `pre-nv-pso-diag`（指向 `ee69146`）
> **代码提交**：`75eced2`（原生后端 / 诊断 / 测试）、`031afec`（平台服务 / 测试）；独立分支 `fix/nv-pso` 后续提交 `787f302`（原生后端 / 诊断 / 测试，待主窗口合入）
> **状态**：WARP 门禁与 AMD RX 9070 真卡全链实测已通过；**2026-12-23 `Feedback-20261223-014548.zip`（RTX 4070）已证伪“真 exe 预热可暖热 N 卡驱动缓存”假设，候选 A/B 根因尚未定性（待 4070 玩家按 §7.4 清单及 `fix/nv-pso` 自检数据判定）**。

---

## 1. 背景与事实边界

2026-12-22 晚，测试者在 `NVIDIA GeForce RTX 4070 SUPER`（`0x10de:0x2783`, Driver `32.0.16.2147`, Wave=32, 31.72 GiB RAM）运行 `doomsday-fe9eb24` 并导出 `Feedback-20261222-221752.zip`：

- 旧版 Step 8 通过独立工具 `tools\pso_prewarm.exe` 将自身复制为 `build\pso_prewarm_host\doomsday.exe` 后 `--no-reexec` 重执行，全程成功完成 `96,374` 条 PSO 预热（`PREWARM v6 DONE in 823.7s -> build\pso_cache_w32_v6.bin (708.56 MiB): CS hit=0/new=2566 GM hit=0/new=93808 failed=0`），但包内 `pso_prewarm.log` 为 `0 B`（旧实现仅失败时写该文件）。
- 紧接着首次启动正式 `assets\doomsday.exe` 时，加载阶段未能复用该缓存，6 条 `nvgpucomp64.dll` 线程现场重编前 `777` 个 PSO，触发 `15s` 加载看门狗（`blackbox_exit-20261222-221731-5800.txt`: `Reason : hard_watchdog:no_new_present_loading stalled=15007ms`）。
- 未删除任何文件再次启动正式 `assets\doomsday.exe` 后，第二次直接复用第一趟真 `doomsday.exe` 自己编译的缓存并顺利进入 3D。

**结论边界**：目前确定的是"独立冒充宿主生成的缓存未在正式 `doomsday.exe` 加载阶段复用，而同一真 exe 第二趟可复用"。本轮不臆测驱动内部键控机理，**不添加任何 GPU 厂商分支**，而是直接移除 `pso_prewarm_host` 冒充宿主路径，让 AMD / NVIDIA / Intel 统一由真正的 `assets\doomsday.exe --prewarm-pso` 完成 Step 8 预热，并补齐管线库打开/命中/未命中/冷编译与错误码观测。

---

## 2. 移植来源（`nv/wave32-hang`）与取舍

参考 `nv/wave32-hang` 历史提交 `e4716ee`（2026-12-17，原 `gta6pc.exe --prewarm-pso`）及后续 `fa6c752`/`5b70907`/`6b06ae6`，按当前 `master` 架构重新适配，未盲目 cherry-pick：

| 维度 | `nv/wave32-hang` (`e4716ee`) | 当前 `master` 实现（`75eced2` / `031afec`） | 取舍理由 |
|---|---|---|---|
| 可执行体与 DLL | `assets\gta6pc.exe` + 系统 `D3D12Core.dll` | `assets\doomsday.exe` + 随包 Agility SDK 1.621（`assets\d3d12\D3D12Core.dll`） | 与当前改名及 `604f3be` 随包 Agility SDK 完全对齐 |
| 着色器与缓存格式 | 旧 v5 / 散落 DXIL | `G6PR` `assets\shaders.rpf` + `pso_cache_w{wave}_v6.bin` + 复用 `g6pr`/`mesh_pso_stream`/`pso_stream_key`/`cityhash`/`zlib-rs` | 0 新增 Cargo 依赖，与正式渲染路径共享同一套键哈希与描述符流 |
| Wave32 着色器修复 | 分支内 `e875c3c` | 已在 `master` `ff93564` 合入 | 不重复引入 |
| 命中可观测性 | `GTA6_PSO_EVENTS` + `pso_events_*.tsv` 全量逐 PSO 落盘 + `align_pso_events.py` | 常开零额外磁盘 I/O 汇总 `PSO_CACHE_AUDIT[WORLD_ANCHOR/退出/硬看门狗]` + 已加载库未命中日志 `PSO_PLIB_LOAD_MISS`（前 32 条 + 全部非 `E_INVALIDARG` 错误） | 避免每次运行写数 MB TSV，同时可在下一份反馈包中毫秒级直接判定加载阶段复用率与未命中 `HRESULT` |
| 厂商分支与回退 | 无 | **严格零厂商分支**，彻底删除 `pso_prewarm_host` 且不保留 fallback | 遵守 `AGENTS.md` §1/§2 原生语义原则 |

---

## 3. 架构与实现要点

### 3.1 真 `doomsday.exe --prewarm-pso`（`75eced2`，原生后端 / 诊断 / 测试）

- **进程入口隔离**：[`runtime/native/src/lib.rs`](../../runtime/native/src/lib.rs) 在 `gta6_native_early_init()` 最顶端调用 `prewarm::maybe_run_and_exit()`——早于 `gta6_pc_early_init()` 与 RAGE CRT/`WinMain`，因此 `--prewarm-pso` 模式不初始化 `doomsday_platform.dll`，不建窗口，不碰存档/偏好/OSD/F9/反馈包/网络，也不打开或截断正式游戏的 `doomsday_native.log` / `doomsday.log`。
- **完整 v6 `G6PR` 预热与日志双写**：[`runtime/native/src/prewarm.rs`](../../runtime/native/src/prewarm.rs) 复用 `device::gpu()` 与主链完全一致的 `ID3D12Device` / Agility SDK 上下文、波宽与深度边界探测，将 `PREWARM_INIT`、`PREWARM_PLIB_OPEN`、编译里程碑、失败详情、`PREWARM_PLIB_SAVE` 与 `PREWARM v6 DONE ...` 同时写入 `stdout`（由启动器记入 `launcher.log`）、`pso_prewarm.log` 及 `doomsday_native_prewarm.log`，彻底消除 `pso_prewarm.log` 为空问题；失败时打日志并以非零码退出。
- **专用预热看门狗与日志隔离**：[`runtime/native/src/safety.rs`](../../runtime/native/src/safety.rs) 新增 `early_init_prewarm()`、`touch_prewarm_heartbeat()` 与 `spawn_prewarm_watchdog()`（默认进度停滞 `300s`、总墙钟 `7200s`、`DeviceRemoved` 与紧急 RAM 熔断，绝不套用 15s 加载看门狗或 3s Present 看门狗），并将 `log_line`、`log_fatal_and_sync` 与 `attach_job_object` 的 `OOM_LOG_RAW_HANDLE` 全部经 `native_log_file_name()` 隔离至 `doomsday_native_prewarm.log`；[`runtime/native/src/blackbox.rs`](../../runtime/native/src/blackbox.rs) 在预热模式输出 `Mode : prewarm (--prewarm-pso)`、`D3D12Core` 路径与独立 `env_snapshot_prewarm-{ts}-{pid}.txt`。
- **管线库打开与 `Load*Pipeline` 命中/失败审计**：[`runtime/native/src/pipeline.rs`](../../runtime/native/src/pipeline.rs) 在 `pso_disk_lib()` 明确记录 `OPEN_OK` / `INVALIDATED_EMPTY` / `EMPTY` 与 `read_ms` / `open_ms` / `hr`；将全部 6 处 `Load*Pipeline` 调用（OnDemand / Eager / BG 的 Gfx/Mesh 与 Compute）从 `.ok()` 改为显式 `match`，按 `HRESULT` 统计未命中并输出 `PSO_PLIB_LOAD_MISS`，绝不静默吞错；在 `WORLD_ANCHOR`、正常退出与硬看门狗触发点均输出 `PSO_CACHE_AUDIT[...]`（采用无死锁 `try_lock`）。

### 3.2 删除冒充宿主与启动器 Step 8 迁移（`031afec`，平台服务 / 测试）

- **彻底删除冒充宿主**：[`tools/pso_prewarm/src/main.rs`](../../tools/pso_prewarm/src/main.rs) 删除 `pso_prewarm_host\doomsday.exe` 复制重执行、`sync_agility_dll_for_host_alias` 与 `--no-reexec` 参数；仅保留 `--audit-manifest` / `--diff-keys` / `--replay-capture` / `--check` 离线子命令（且不再生成 `build\pso_prewarm_host\`）。保留 `tools/pso_prewarm.exe` 在发版包清单内以兼容存量 `fe9eb24` 启动器自更新校验，但 Step 8 永远不再调用它。
- **启动器 Step 8 切至真 exe**：[`tools/installer/Program.cs`](../../tools/installer/Program.cs) 的 `RunStep8PrewarmPso` / `RunInGamePrewarm` 直接启动 `assets\doomsday.exe --prewarm-pso`（`WorkingDirectory = _assetsDir`、同目录 `assets\d3d12\D3D12Core.dll`），通过抽出的共享方法 `ApplyGameDiagEnvStatic` 与正式游戏保持同一 D3D12 / 诊断环境（预热模式显式关闭 `GTA6_USER_MARK=0`、`GTA6_STUTTER_LOG=0`、`GTA6_RECORD_PSO_MANIFEST=0`）；启动前自动清理遗留 `build\pso_prewarm_host\` 目录；Step 8 checkpoint 升级为 `v4-ingame:s8:{adapterId}:{driverHex}:w{wave}:{cookedShadersSha}:{emb0Sha}:{emb1Sha}:{manifestSha}:{d3d12CoreSha}`（自动作废旧冒充宿主 `v3:s8:` 缓存，同时 `IsReadyToPlayWithAutoPso` 保留 `v3:ever:` 兼容，老用户升级仅重跑 Step 8 无需重做 Steps 1–7）；反馈包导出新增收集 `doomsday_native_prewarm.log`。
- **回归测试**：[`tools/installer/tests/LauncherRegressionTests.cs`](../../tools/installer/tests/LauncherRegressionTests.cs) 新增 15 项（覆盖真 exe Step 8 参数、`ApplyGameDiagEnvStatic` 同口径与隔离、`v4-ingame` token + `D3D12Core` 哈希绑定、预热日志打包），全套 `233/233 PASS`。

---

## 4. WARP 行为与门禁验证

- **WARP 下 `--prewarm-pso` 设计说明**：在 `build\assets_warp_w32`（`Microsoft Basic Render Driver`，`WaveLaneCountMax=4`）运行真实 `doomsday.exe --prewarm-pso` 时，显式声明 `[WaveSize(32)]` 的 Compute Shader 会收到 D3D12 `E_INVALIDARG (0x80070057)`。`prewarm.rs` 在 WARP 适配器下将其单列为 `WARP_WAVE_SKIP` / `warp_wave_skip` 跳过（不伪造命中，也不放松真卡硬件失败判定），其余 PSO 正常编译存库并以退出码 `0` 结束。
- **WARP 实测结果**（`build/runs/r_real_exe_prewarm/warp_prewarm_out/`、`warp_iso_check/`、`build/doomsday_native_warp_real_exe_prewarm_75s.log`，均经 `queue.ps1` 与 `WinSta0\gta6-bench HDESK+PEB`）：
  - `--max-cs 16 --max-gm 32 --fresh`：`ExitCode=0`，`CS hit=0/new=6 GM hit=0/new=32 store=(ok=38,dup=0,err=0) load_err=0 failed=0 warp_wave_skip=10`，`pso_prewarm.log` 非空；`--check --skip-cs --max-gm 32`：`ExitCode=0`，`GM=32/32 (miss=0)`。
  - 日志隔离复验（`warp_iso_check`）：仅产出 `doomsday_native_prewarm.log`、`env_snapshot_prewarm-*.txt`、`pso_cache_warp_w32_v6.bin`、`pso_prewarm.log`，**零生成 `doomsday_native.log`、`doomsday.log` 或 `pso_prewarm_host`**。
  - 75s Debug+GBV 菜单门禁：`ExitCode=0`，`NativePipeline Disk Cache v6: OPEN_OK`，`PSO_CACHE_AUDIT[WATCHDOG_MAX_SECONDS]: load_hit=(fg=6[gfx=3,mesh=0,comp=3,15.4ms]), load_miss=0, cold_compile=0`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`。

---

## 5. AMD RX 9070 真卡实测数据

> 所有真卡跑测均经 `<gpu-queue>/queue.ps1` 排队、隔离桌面 `WinSta0\gta6-bench`（`verified=HDESK+PEB`）、`WARP_ONLY=False`；跑前/跑后 `tools/gpu_healthcheck 100` 均为 `0.02–0.03 ms PASS`。原始证据位于 `build/runs/r_real_exe_prewarm/`。

### 5.1 真 `assets\doomsday.exe --prewarm-pso` 全量预热与校验

- **预热运行**（`rx9070_prewarm/`，`--fresh --threads 8`）：
  - `ExitCode = 0`，输出 `<repo>\build\pso_cache_w64_v6.bin`（`14,264,076 B` = `13.60 MiB`），`build\pso_prewarm_host` 存在=`False`。
  - 时长拆分：加载 `shaders.rpf` `2.49s` + 解析 manifest `7.34s` + **核心编译与存库 `2.5s`**（序列化 `16.7ms` + 落盘 `5.9ms`），全墙钟 `14.36s`（对比改动前热 AMD 驱动缓存 `pso_prewarm.exe` 核心 `1.8s`，同量级无退化）。
  - 计数与日志：`CS hit=0/new=2565 GM hit=0/new=93808 store=(ok=96373,dup=0,err=0) load_err=0 failed=0`；`pso_prewarm.log` 大小 `2,897 B`（完整记录初始化/进度/落盘/汇总）；`env_snapshot_prewarm-20261222-235058-50032.txt` 与正式游戏 `env_snapshot-20261222-235132-42628.txt` 的 `ExePath`、`ExeSize=120245248`、`PE TimeDateStamp=0x6af783d4`、`D3D12Core (1.621.0.0.20261130.2, sdk=621, bundled)` 100% 一致。
- **全量校验**（`--check`）：
  - `ExitCode = 0`，`CHECK v6 <repo>\build\pso_cache_w64_v6.bin: CS=2565/2565 (miss=0) GM=93808/93808 (miss=0) miss_hr=[] elapsed=7.35s`。

### 5.2 紧接正式游戏进 3D 命中与 2560×1440 稳态指标（AGENTS §4）

测试路线：`r18_city_walk`（`rx9070_steady_1440p_post_prewarm/`，`2560×1440` 1:1 最高画质，不开升采样/不锁帧/不开垂直同步，`RENDER_1TO1_VERIFY output=2560x1440 3d_render=2560x1440`）：

- **管线库加载与加载阶段命中**：
  - `NativePipeline Disk Cache v6: OPEN_OK ... loaded=13.60 MiB (14264076 B) read_ms=2.4 open_ms=45.1 hr=0x00000000`
  - **`PSO_CACHE_AUDIT[WORLD_ANCHOR]`**：**`load_hit=(fg=1251[gfx=344,mesh=140,comp=767,422.7ms], bg=0)`**、**`load_miss=0`**、**`cold_compile=0`**（加载至首 3D 帧 100.00% 毫秒级命中，`p50=272 us`）。
  - **`PSO_CACHE_AUDIT[SETTLE_AUTO_EXIT]`**：`load_hit=(fg=2124[gfx=455,mesh=637,comp=1032,874.0ms])`、`load_miss=(fg=2[gfx=2], sum_ms=2.0, non_einvarg=0, by_hr=[0x80070057:2])`、`cold_compile=(total=2[gfx=2], sum_ms=0.5)`、`store_plib=(ok=2,dup=0,err=0)`（2 条未入离线清单的动态 3D gfx PSO 由 `PSO_PLIB_LOAD_MISS` 如实记下并回存）。
- **30 秒 3D 稳态帧耗时（`t_settle=2.0..32.0s`, `N=1,425` 帧）**：
  - 平均帧耗时：**`21.04 ms/f (47.52 fps)`**（`med=20.52 ms`, `p99=34.02 ms`）
  - 1% low：**`37.05 ms (26.99 fps)`**
  - `>33.3 ms` 帧数：`19 (1.3%)`，`>50 ms` 帧数：`0`
  - 稳态 PSO 开销：`pso=(0/0.0ms)`（对比 R69 `city_walk` `20.08 ms/f` 与 R56–57 `21.06–21.99 ms/f` 属开放世界动态交通正常波动，无退化；距 AGENTS §4 `<= 16.67 ms` 终态目标仍有常规图形性能距离）
- **运行时搬运量与稳定性**：`upring=0.0M (w=0/wt=0)`、`big0_cp=(0.00M/f, 0fl)`、`reup=(0/0.0ms)`、`nat_desc=(0,0,unres=0)`、`dc=(0/0.0ms)`、`d3d12_errors=0`。

---

## 6. N 卡（RTX 4070 SUPER）待验证清单

> 本机无 NVIDIA 显卡，以下需在包含 `75eced2` + `031afec` 的新包部署到 RTX 4070 SUPER 后由实机复测确认，未通过前**不得宣称 N 卡已闭环**：

1. **清旧环境 / 全新安装**：覆盖更新至新包（或手动删掉旧 `build\pso_cache_w32_v6.bin` 与旧 `build\pso_prewarm_host\`，注意新启动器 `v4-ingame` token 会自动作废旧 Step 8 并清理 `build\pso_prewarm_host`）。
2. **完整跑完 Step 8**：点击“开始”，确认启动器调用 `assets\doomsday.exe --prewarm-pso` 直至 Step 8 完成退出（中途不强杀），确认目录中**不再出现 `build\pso_prewarm_host\`**。
3. **首次正式进 3D 验证**：Step 8 完成后自动/首次启动正式游戏，观察能否**一次性通过加载画面直接进入 3D**（不再触发 15s `no_new_present_loading` 看门狗），进入 3D 后步行与开车 1–2 分钟。
4. **退出并导出反馈包核对**：
   - `pso_prewarm.log` 与 `launcher.log`：均包含完整 `PREWARM_INIT mode=real_exe`、`PREWARM_PLIB_OPEN`、`PREWARM v6 DONE ... failed=0` 与耗时，**`pso_prewarm.log` 不再为空**；
   - `doomsday_native_prewarm.log` + `env_snapshot_prewarm-*.txt`：与 `env_snapshot-*.txt` 的 `ExePath` / `PE TimeDateStamp` / `D3D12Core (sdk=621, bundled)` 一致；
   - `doomsday_native.log`：检查 `NativePipeline Disk Cache v6: OPEN_OK` 与 **`PSO_CACHE_AUDIT[WORLD_ANCHOR]`** 中的 `load_hit`、`load_miss`、`cold_compile` 与总耗时，直接判定真 exe 预热后加载阶段是否已毫秒级复用（若仍有未命中，直接看 `PSO_PLIB_LOAD_MISS` 的 `HRESULT` 与耗时定位）。

---

## 7. N 卡证伪结论（`Feedback-20261223-014548.zip`）与 `fix/nv-pso` 可观测性/自检后续

### 7.1 `Feedback-20261223-014548.zip` 实测证伪事实（RTX 4070, `bf4b935`）

2026-12-23 玩家在 `i5-13600KF + NVIDIA GeForce RTX 4070`（`0x10de:0x2786`, 12 GB, Driver `32.0.16.2124`, Wave=32, 31.76 GiB RAM, 目录 `E:\gta6plus`）实跑 `doomsday-bf4b935` 并导出 `Feedback-20261223-014548.zip`（包内 3 份历史崩溃均属 `ab6962c` Wave32 修复前残留；`bf4b935` 上 `0x887A0006`/`0xDEAD6900` 消失，5.5 分钟 3D `d3d12_errors=0`）。直接核对包内日志推翻了“迁入真 `doomsday.exe --prewarm-pso` 就能暖热 N 卡驱动缓存”的假设：

1. **Step 8 真 exe 预热（PID 21844）完全成功且环境 100% 一致**：
   - `PREWARM v6 DONE in 689.4s -> E:\gta6plus\build\pso_cache_w32_v6.bin (708.57 MiB): CS hit=0/new=2566 GM hit=0/new=93808 store=(ok=96374,dup=0,err=0) failed=0`；
   - `env_snapshot_prewarm` 与正式游戏 `env_snapshot-20261223-014008-31268.txt` 的 `ExePath`、`ExeSize=120245760`、`PE TimeDateStamp=0x6af783d4`、`D3D12Core 1.621.0.0.20261130.2 (sdk=621, bundled)`、驱动版本逐项一致；
   - `launcher.log`：`[PROFILE] step=8 wall=724.66s read=3886.7MB write=4900.5MB`——扣除 `708.57 MiB` `pso_cache_w32_v6.bin`，驱动/运行时另写约 **`4.16 GB`** 磁盘。
2. **7 秒后首开正式游戏（PID 31116）仍撞 15 秒加载看门狗**：
   - `blackbox_exit-20261223-013948-31116.txt`：`Reason: hard_watchdog:no_new_present_loading stalled=15034ms`，`ExitCode: 0xdead6903`，`LastPresentFrame: #4326`，8 条队列 `stall=0ms`，`0` 条 TDR；`[ActiveWorkerThreads]` 显示 `tid=18476 op=LoadComputePipeline detail="LoadComputePipeline(OnDemand)"`；10 条 `D3D12Core.dll+0x1f6040 -> nvwgf2umx.dll+0xc107e6 -> nvgpucomp64.dll` 线程合计消耗 **`106.54 CPU-秒`**，证实驱动在 `Load*Pipeline` 内部同步重编 SASS，而非死锁。
3. **19 秒后第二次启动（PID 31268）进 3D 玩 5.5 分钟，`99.92%` 管线库命中却卡掉 `56.65 s`**：
   - `NativePipeline Disk Cache v6: OPEN_OK loaded=708.57 MiB read_ms=203.9 open_ms=2129.6`；
   - `PSO_CACHE_AUDIT[WINDOW_CLOSED]`：`load_hit=(fg=2486[gfx=615,mesh=774,comp=1097,56648.1ms])`，`load_miss=2 (0x80070057)`，`cold_compile=2 (1.1ms)`；
   - `PSO_ONDEMAND_SUMMARY[WINDOW_CLOSED]`：锚点前 `1,192` 条（大半已被被强杀的 PID 31116 编过）耗时 `11,160.8 ms`，首 3D 帧 `#4381`（`mark_001`）仍卡 **`6,847.76 ms`**；锚点后 `1,296` 条（PID 31116 未碰过、仅 20 分钟前被 `--prewarm-pso` 编过）共耗时 **`45,747.1 ms`**（均 `35.3 ms/PSO`, `p50=8.74 ms`, `p95=132.1 ms`, `p99=471.9 ms`, `max=1,027.0 ms`, `>=20ms` 占 **`26.7%` [346/1296]**）；`mark_003`（Frame `#22340/#22342`）连续冻结 **`4,703.17 ms + 2,396.99 ms`**（对应 `fg_disk_hit +7,135.6 ms / +50 条 = 142.7 ms/PSO`）。
4. **关键对照**：同一真 `doomsday.exe` 下，`PID 21844 --prewarm-pso` 未暖热 `PID 31116 / 31268`，而被强杀的 `PID 31116` 却暖热了 `PID 31268`。反观 AMD RX 9070：`pso_cache_w64_v6.bin` 仅 `13.60 MiB`，进 3D 命中 `p50=0.27 ms`。

### 7.2 两条尚未证实的候选根因与判定矩阵（先实验后动架构）

在拿到实机判定数据前，**不凭猜修改预热架构或缓存格式**，也不加厂商渲染分支。两条候选根因及判定判据如下：

- **候选 A（容量自淘汰）**：NVIDIA 驱动默认着色器缓存上限为 4 GB（LRU）；Step 8 写入约 `4.16 GB` 驱动缓存导致前序条目被自身挤出，而 PID 31116 仅编了几百条远小于 4 GB 得以留给 PID 31268。
- **候选 B（写入/读取路径结构差异）**：`--prewarm-pso --fresh` 仅调用 `CreatePipelineState + StorePipeline + Serialize`（不走 `LoadPipeline`），且无窗口/SwapChain/多计算队列；PID 31268 锚点前 `63/63` 条重编译长尾全部为 Compute（16）与 Mesh（47，含 Step 8 后半程才编的 Mesh 仍达 `107–298 ms`），VS+PS Gfx 为 `0` 条。

| 观测维度 | 指向候选 A（4 GB LRU 自淘汰） | 指向候选 B（写入/读取路径或键结构不复用） |
|---|---|---|
| 4070 玩家将 NVIDIA 面板**着色器缓存大小**改为“无限制 / 100 GB”后重跑 `bf4b935` | 首次正式进 3D 不再超时且 `fg_disk_hit` 长尾显著消失 | 仍触发加载超时或锚点后 `>=20ms` 仍高 |
| `PREWARM_SELFCHECK_SPLIT`（同进程落盘后重开 `CreatePipelineLibrary` 抽样 `early` vs `late`） | `early`（前 10 条）慢而 `late`（后 10 条，尤其是后编的 Mesh）快，且 `PREWARM_IO_AND_CACHE_DELTA` 中 `DXCache` 撞上限 | 同进程内 `early` 与 `late` **均慢**（特别是 CS / Mesh `>=20ms` 比例高），即便缓存远未触顶 |
| `mode=in_process` vs `mode=standalone`（`--prewarm-selfcheck` 独立新进程） | 二者行为一致（均仅 `early` 慢或均随上限变化） | 同进程快但跨进程慢 → 跨进程键/环境差异 |

### 7.3 `fix/nv-pso` 分支改动清单（回滚 tag `pre-nv-pso-diag` = `ee69146`，代码提交 `787f302`）

本轮仅修 3 处可观测性/卫生缺陷并落地上述可判定实验，**零厂商渲染分支、零运行时桥、零新增 Cargo 依赖**：

1. **缺陷 1 修复（原生后端 / 测试）**：`device.rs`（`device::gpu()`）与 `pipeline.rs`（`should_open_runtime_disk_lib`、`start_bg_prewarm_if_enabled()`、`pso_disk_lib()`）双向门控 `is_prewarm_mode()`，彻底阻止 `--prewarm-pso` 启动时误读旧 `pso_cache_*_v6.bin`、报 `0x887E0002` 或拉起 `gta6-native-pso-flusher`。
2. **缺陷 2 修复（原生后端 / 诊断 / 测试）**：`pipeline.rs` 将全部 4 处前台 `LoadPipeline`/`LoadComputePipeline` 命中分支（OnDemand 仅 `is_fg = allow_cold_compile`、Eager 全前台，后台 `heavy_prewarm` 不污染前台计数）接入 `PsoCompileGuard`、`safety::note_pso_fg_compile(us)` 与 `stutter::note_fg_pso(true, us)`，使 `WATCHDOG-SLOW-LOAD`（`pso_busy`, `pso_fg`）与 `STUTTER_FRAME`（`pso=(disk=...)`, `unaccounted_engine_cpu`）如实归因；新增无死锁分类型（`gfx`/`mesh`/`comp`）`FgDiskHitKindStats`，输出 `PSO_FG_DISK_HIT_DIST`（均值/`p50`/`p95`/`p99`/`max`/`>=20ms` 占比/10 桶直方图）。
3. **缺陷 3 修复（诊断 / 测试）**：`blackbox.rs` 在 `execute_dump_request` Stage 1 与 Stage 2 均附写零 COM 调用、无阻塞锁的 `[PsoCacheAudit]`（含 `PSO_CACHE_AUDIT`、`PSO_FG_DISK_HIT_DIST`、`pso_busy`、`since_pres_pso_fg`）；`write_env_snapshot` 新增 `[DriverShaderCacheDirs]`（NVIDIA `DXCache`/`GLCache`/`D3DSCache`、AMD `DxcCache`/`DxCache`/`D3DSCache` 及经无重入 `pipeline::pso_cache_path_for()` 解析的 `app_pso_cache`）与 `[DriverShaderCacheLimit (Read-Only)]`（仅 NVIDIA 硬件适配器只读查 NVAPI DRS `PS_SHADERDISKCACHE_MAX_SIZE` 等，失败静默记录；AMD 只读查注册表）。
4. **可判定实验（诊断 / 测试）**：`prewarm.rs` 在 `Serialize`+落盘并释放原 `PipelineLibrary` 后自动执行同进程重开自检，并支持独立 `--prewarm-selfcheck` / `--no-selfcheck` / `--selfcheck-samples <N>`（默认每类 20 条：`10 early + 10 late`，覆盖 CS / Mesh / Gfx），输出 `PREWARM_SELFCHECK`、`PREWARM_SELFCHECK_SPLIT` 与最慢/未命中样本；同时基于 `GetProcessIoCounters` 与驱动缓存目录前后扫描输出 `PREWARM_IO_AND_CACHE_DELTA`（进程总读/写、plib 写、非 plib 写与各缓存目录前后体积/文件数增量），并在 `PREWARM v6 DONE` 中拆分 `cs`/`mesh`/`gfx` 编译耗时。
5. **本机验证汇总（均经 `queue.ps1 -Owner nvps` 与 `WinSta0\gta6-bench HDESK+PEB`；本机无 N 卡）**：
   - Rust 单测：`gta6_native 64/64`、`gta6_platform 23/23`、`pe_relinker 27/27` PASS；`bridge_guard.py --report` 桥标记维持 `5`（0 新增）；
   - WARP：`--prewarm-pso --fresh`（植入 16 B 坏旧缓存）0 误读旧缓存、0 flusher、同进程 `26/26 (4.0ms)` & 独立 `--prewarm-selfcheck` `20/20 (1.7ms)` `ExitCode=0`；`GTA6_DIAG_TEST_PANIC=native` 验证黑匣子 `[PsoCacheAudit]`；75s Debug+GBV `ExitCode=0, D3D12_DEBUG_SUMMARY total=0`；
   - AMD RX 9070（PRE/POST `gpu_healthcheck 100` 均为 `0.02 ms PASS`）：`--prewarm-pso --fresh` 全量 `96,373/96,373 failed=0`（核心 `1.8s`, 0 误读旧缓存, `proc_write=13.62M / plib_write=13.60M / non_plib_write=0.02M`），同进程自检 `60/60 (3.3ms, ge20ms=0.0%)`、独立自检 `60/60 (4.2ms, ge20ms=0.0%)`；`2560×1440` 1:1 `r18_drive` 30 s 稳态（`t_settle=15..45s`, `N=1,591`）**`18.86 ms/f (53.02 fps)`**（`med=17.50 ms`, `1% low=57.74 ms`, 稳态 `fg_disk_hit +172/+41.6ms`, 搬运全 `0`, `d3d12_errors=0`）；`GTA6_STUTTER_LOG=1` 实证首 3D 帧 `605.18ms` 如实归因 `pso=(fresh=0/0.00ms disk=1260/494.72ms)`。

### 7.4 给 RTX 4070 / N 卡玩家的排查清单（可直接转发）

> **上一份 4070 反馈包（`Feedback-20261223-014548.zip`，`bf4b935`）查清的现象**：
> - 好消息：之前的 N 卡 GPU 挂死（`0x887A0006` / `0xDEAD6900`）在新版 `bf4b935` 上**已经消失**，进 3D 游玩 5.5 分钟全程零 D3D12 错误（包里那 3 份旧崩溃都是旧版 `ab6962c` 残留）。
> - 异常现象：Step 8 预热耗时约 11.5 分钟、全部 `96,374` 条着色器都成功编完，期间磁盘一共写入了约 `4.9 GB`（游戏自身管线库 `708.6 MB` + NVIDIA 驱动缓存约 `4.16 GB`）。但紧接着**第一次**启动游戏时，NVIDIA 驱动没有直接复用刚预热的结果，10 个 CPU 线程现场重编着色器超过 15 秒触发了加载超时退出；**第二次**再开游戏就能正常进入 3D，不过之前没经过的新区域仍出现 2~7 秒不等的编译卡顿（总计 `56.65 秒`）。
> - 目前最大怀疑是 **NVIDIA 默认 4 GB 着色器缓存上限被 Step 8 自己写满挤出（候选 A）**，或者预热写入与正式加载存在驱动缓存路径差异（候选 B）。下面两步排查可以直接帮我们一锤定音：
>
> **排查步骤（请按顺序操作，全程不要手动删 `build/` 目录里的缓存文件）**：
> 1. **检查并调大 NVIDIA 着色器缓存大小（直接判定候选 A）**：
>    - 右键桌面打开 **NVIDIA 控制面板** → 左侧 **管理 3D 设置** → **全局设置** → 向下找到 **着色器缓存大小（Shader Cache Size）**；
>    - 先记下它**当前原来的值**（例如“驱动程序默认 / 4 GB / 10 GB / 无限制”）；
>    - 把它改成 **无限制**（如果界面最高只有 **100 GB**，就选 **100 GB**），点右下角 **应用**；
>    - 随后**删掉一次**游戏输出目录下的 `build\pso_cache_w32_v6.bin`（让启动器干净重跑一次 Step 8 预热），用 `doomsday-bf4b935`（或后续含自检的新包）点“开始”等 Step 8 完整跑完并进入**首次**正式启动：
>      - 记录：① 原来的“着色器缓存大小”是多少；② 改完后**第一次**启动能不能直接进 3D（还是依然 15 秒超时退出）；③ 进 3D 后步行/开车 1~2 分钟有没有几秒钟的大卡顿；
>      - 退出后点启动器 **导出反馈包**（标记为“第 1 趟”）。
> 2. **不删任何文件，紧接着再开第二次**：
>    - 不要删任何文件、不要改设置，直接再点“开始”进游戏到同一区域步行/开车 1~2 分钟（可按 `F10` 看右上角帧率/帧耗时）；
>    - 退出后再次 **导出反馈包**（标记为“第 2 趟”），并把两份反馈包 + 原来的“着色器缓存大小”值 + 两次进 3D 的体感帧率/卡顿情况一起发回即可。

---

## 8. `0.0.4`（`0ef0aa5`）：候选 A 证伪后的候选 B 自动独立自检、B1/B2/B3 修复、进程内并行热集预热与看门狗配套

> 回滚 tag：`pre-nv-pso-004`（`4b23196`，已入仓 [`FEEDBACK_002_NV_4070S_ANALYSIS.md`](FEEDBACK_002_NV_4070S_ANALYSIS.md)）；代码提交：`0ef0aa5`（类别：原生后端 / 平台服务 / 离线转换 / 诊断 / 测试；零运行时桥、零厂商渲染分支、零画质/RTAS/PSO 跳过降级）。

### 8.1 候选 A 证伪与问题定性
- `Feedback-20261223-185522.zip`（RTX 4070 SUPER, `0.0.1 -> 0.0.2`）证实 NVIDIA 控制面板已为 `Unlimited`（`DXCache 18.3 GiB + D3DSCache 49.0 GiB`），且同进程 `in_process` 自检 `60/60` 全快，但正式进 3D 仍重编（Run #1 `load_hit=738 / 60,319.9 ms`、`mesh` 均 `227.55 ms`、`56% >=20ms`）并撞 `0xDEAD6903` 15 秒加载看门狗；而跑完并落盘 `D3DSCache +26.76 MiB` 后，Run #2 `mesh` 立刻快 `16.7×`（`227.55 → 13.37 ms`）。
- **结论**：候选 A（4 GB LRU 自淘汰）已证伪，锁定**候选 B（预热进程写出的驱动缓存未被正式游戏进程复用）**的三条子假说（B1 跨进程不复用/退出截断刷盘、B2 游戏独有设备初始化致编译键不同、B3 单应用缓存 96k 条内部覆写）。**看门狗不是“误杀”，不可把放宽看门狗当修复**。

### 8.2 P0-1：独立新进程自动自检（`--prewarm-selfcheck`，`mode=standalone`）
- **机制**：启动器 Step 8 完成后自动拉起独立子进程 `assets\doomsday.exe --prewarm-selfcheck --selfcheck-samples 40 ...`（玩家零感知，不建 SwapChain/DXR/视频编码器，日志独立写入 `build\pso_selfcheck_standalone.log`、`build\doomsday_native_selfcheck.log` 与 `env_snapshot_selfcheck-*.txt`，关键摘要并入 `pso_prewarm.log` 与 `launcher.log`，反馈包自动收录）。
- **输出格式与自动判定规则（`early 20 + late 20` × CS/Mesh/Gfx = `120` 样本）**：
  - `PREWARM_ENV_ALIGNMENT mode=standalone minimal_device=1 queues=0 desc_heaps=none dxr_probe=no(nvrtum64=...) swapchain=no video_enc=no`
  - `PREWARM_SELFCHECK mode=standalone cache='...' bytes=... plib_reopen_ms=... | cs=(hit=40/40 ...) | mesh=(hit=40/40 ...) | gfx=(hit=40/40 ...) | total=(hit=120/120 miss=0 sum=... ge20ms=... miss_hr=[...])`
  - `PREWARM_SELFCHECK_SPLIT mode=standalone: cs=(early=[n=20 ...] late=[n=20 ...]) | mesh=(...) | gfx=(...)`
  - `PREWARM_SELFCHECK_CACHE_DELTA mode=standalone: driver_cache=[...]`
  - `PREWARM_SELFCHECK_VERDICT mode=standalone verdict=<PASS_FAST|B1_CROSS_PROCESS_SLOW|B3_EARLY_EVICTED|MISS_DETECTED> early_ge20=... late_ge20=... total_hits=... total_miss=...`
    - `MISS_DETECTED`：`total_miss > 0`；
    - `B3_EARLY_EVICTED`：`early_ge20 >= 6` 且 `early_ge20 >= late_ge20 * 3`（指向 B3 内部覆写）；
    - `B1_CROSS_PROCESS_SLOW`：其余 `ge20 >= 6`（指向 B1 跨进程未复用）；
    - `PASS_FAST`：若独立自检快而正式游戏仍慢，则直接锁定 B2（游戏独有初始化差异）。
- **RX 9070 实测（`build/runs/r_nv_pso_004/final_gates/gate2_prewarm/selfcheck_standalone.log`）**：墙钟 `10.20 s`（`plib_reopen_ms=43.4 ms`），`120/120` 命中共 **`9.6 ms`**（`cs=3.2ms p50=51us, mesh=3.2ms p50=48us, gfx=3.2ms p50=57us, ge20ms=0 [0.0%]`），`verdict=PASS_FAST`，`PREWARM_CLEAN_TEARDOWN remaining_device_refs=0 dev_drop_ms=60.0`。

### 8.3 P0-2：B1 / B2 / B3 覆盖修法与全量 vs `--hot-only` 对比
1. **B1（预热干净释放 + 落盘后热集 `Load*Pipeline` 重载）**：
   - 将预热设备从全局永久 `OnceLock` 改为局部作用域 `PrewarmGpuContext`，退出前执行 `teardown_cleanly()`：停止预热看门狗、显式释放所有队列/堆/管线库后同步释放 `ID3D12Device` 并以 `PREWARM_CLEAN_TEARDOWN remaining_device_refs=0 dev_drop_ms=...` 核验驱动后台线程排空与缓存落盘（RX 9070 实测 `dev_drop_ms=45.5–285.8 ms`，清掉 `D3DSCache` 4 个临时文件，证实原 `process::exit` 确实跳过了 `CDevice::~CDevice()`）。
   - `Serialize` 写盘后在同进程以 4 线程对 2,097 条热集跑一轮 `Load*Pipeline`/`LoadComputePipeline`（`PREWARM_HOT_RELOAD_PASS`，RX 9070 `2,097/2,097 miss=0 ge20ms=0 elapsed_ms=246.4`），补齐“只 `Create+Store` 不 `Load`”差异。
2. **B2（预热环境对齐清单，`PREWARM_ENV_ALIGNMENT`）**：
   - **已对齐**：① 相同 `assets\doomsday.exe` + 随包 Agility SDK `1.621.0`；② 与游戏一致的 **8 条命令队列**（`2 Direct + 4 Compute + 2 Copy`）；③ **1,000,000 视图描述符堆 + 2,048 采样器堆**；④ 只读 `ID3D12Device5::GetRaytracingAccelerationStructurePrebuildInfo` 探针（在 NVIDIA 驱动上触发 `nvrtum64.dll` 加载并如实打印 `nvrtum64=true/false`）。
   - **明确留存差异（日志透明打印）**：`swapchain=no(headless_step8)`（无窗口/SwapChain）、`video_enc=no(f9_only)`（无 H.264 硬件编码器）。
3. **B3（热集放尾编 + `--hot-only` 对比评估）**：
   - 基于 RX 9070 5 路线（`living_room` / `city_night` / `city_walk` / `drive` / `newgame`）实测并集 `2,097` 条唯一热 PSO（`557 Gfx + 555 Mesh + 985 CS`，100% 离线映射为波宽无关 `u64` 键表入 `runtime/native/src/pso_heavy_keys.rs`），全量预热改为**冷集先行、热集最后编**（`PREWARM_HOT_PARTITION cs=(cold=1580,hot=985) gm=(cold=92698,hot=1112)`），防止 96k 条写满时把首帧热集挤出。
   - **RX 9070 全量（`96,375` 条）vs `--hot-only`（`2,097` 条）实测对比**（`build/runs/r_nv_pso_004/final_gates/gate2_prewarm/`）：

| 指标 | 全量 `--prewarm-pso --fresh` (`96,375` 条) | 仅热集 `--hot-only --fresh` (`2,097` 条) | 比值 |
|---|---:|---:|---:|
| 总墙钟（含读 RPF+清单解析 ~9.4s） | `12.82 s` | `10.52 s` | `1.22×` |
| 核心编译墙钟 / 累计编译 CPU | `1.5 s` / `11,132.3 ms` | `0.1 s` / `984.3 ms` | `15×` / `11.3×` |
| 序列化耗时 / `.bin` 大小 | `11.3 ms` / `13.60 MiB` (`14,264,372 B`) | `0.2 ms` / `0.30 MiB` (`311,228 B`) | `56.5×` / `45.8×` |
| 进程写盘 / 热集重载 / 设备释放 | `13.62 MiB` / `246.4 ms` / `272.7 ms` | `0.30 MiB` / `164.9 ms` / `79.5 ms` | `45.4×` |

> 默认仍执行全量预热（含热集尾编），保证未覆写区间的全覆盖；`--hot-only` 留作诊断与后续若 B3 在 N 卡实锤时的快速切换评估。

### 8.4 P0-3：进程内并行热集预热（`pipeline.rs` + `pso_heavy_keys.rs`）
- **实现**：真卡默认开启、WARP 默认关闭（`GTA6_PSO_HOT_PREWARM=1/0` 可覆写）。在 RAGE 注册 PSO 蓝图的同时，按可用物理内存自适应开启 `0..=4` 条后台工作线程（`<3G->0, <6G->2, <10G->3, >=10G->4`），并行从 `pso_cache_w{wave}_v6.bin` 预加载匹配 `HOT_PSO_RAGE_HASHES`（2,103 条）+ 本地 `pso_hot_keys.txt` + `HEAVY_PSO_KEYS` 的热集（上限 `min(2560, effective_pso_lru_cap()*3/4)`）；当 `AvailPhys < 1.5 GiB` 或 `mem_pressure >= High` 时自动暂停（防重演 0.0.1 的 RAM 熔断），前台加载时礼让，`WORLD_ANCHOR` 后自动收敛多余线程，退出记录 `PSO_HOT_PREWARM_SUMMARY`。
- **RX 9070 `2560×1440` 1:1 自由漫游 A/B 实测（Diag-OFF，`build/runs/r_nv_pso_004/final_gates_freeroam/`）**：

| 路线 / 模式 | `WORLD_ANCHOR` 时刻 | 锚点前前台 `fg_disk_hit` | 全程前台 `fg_disk_hit` | 30 s 稳态 `avg` (`fps`) | `1% low` / `>33.3ms` | 峰值 `VRAM` / `WS` |
|---|---:|---:|---:|---:|---:|---:|
| `r18_city_walk` (`hot=OFF`) | `39.746 s` | `1,436` / `419.9 ms` | `2,128` / `718.0 ms` (`ge20=2`) | `18.61 ms/f` (`53.75`) | `28.34 ms` / `0` | `7,728.0M` / `9,399.1M` |
| `r18_city_walk` (`hot=ON`, 默认) | `39.013 s` | **`127` / `34.2 ms` (`-91.2%`)** | **`336` / `111.1 ms` (`-84.2%`, `ge20=0`)** | `18.97 ms/f` (`52.70`) | `32.68 ms` / `5` | `7,879.6M` / `9,637.7M` |
| `r18_drive` (`hot=ON`, 默认) | `39.701 s` | **`133` / `36.7 ms` (`-91.2%` vs 0.0.3)** | **`388` / `145.2 ms` (`-81.7%`, `ge20=0`)** | `19.82 ms/f` (`50.45`) | `27.81 ms` / `1` | `7,367.2M` / `8,903.7M` |
| `living_room` (`hot=ON`, 默认) | `40.765 s` | **`0` / `0.0 ms` (`-100%`)** | **`2` / `0.7 ms` (`load_miss=0`, `cold=0`)** | — (`12s` 退出) | — | — |

- 额外说明：P0-3 在 RX 9070 上 `ram_pauses=0`、`evicts=0`，仅增加约 `131 MiB` 预加载 PSO 对象（峰值 VRAM 仍比 `0.0.3` 低 `5.8 MiB`，稳态帧耗时零退化）；在 N 卡若跨进程缓存仍未复用，加载期将由游戏自身设备并行编完热集并随正常退出落盘，供下次启动直接复用（实际 N 卡并行加速比与驱动锁争用表现待 `0.0.4` 反馈包实测）。

### 8.5 看门狗配套与 5 项 P1 工程缺陷（非修复主体，配套让首次编译跑完落盘）
- **看门狗配套（`safety.rs` / `present.rs`）**：仅在 `in_present=false`、GPU 队列零停滞、`pso_busy>0` 且 `PSO_FG_CALLS_SINCE_PRESENT` 持续推进时，以最后一次前台 PSO 完成时间刷新加载窗口，保留总上限 `180 s`（`GTA6_LOADING_PSO_MAX_MS`）；3 s GPU fence 停滞、`DeviceRemoved`、3 s Present 硬规则一字未改；加载期非阻塞更新窗口标题 `"doomsday — 正在编译着色器 (X 条)"` 与日志 `INFO [WATCHDOG-PSO-COMPILE]`。单测覆盖有进度续期、无进度 15 s 必杀、达 180 s 总上限必杀及退场恢复标题。
- **5 项 P1 工程缺陷**：① 统一 RAM 熔断竞态（`pc_platform.rs` 滞后 1.5 s + `gta6_native_blackbox_capture` 冻结提交、释放 128 MiB 压舱石并低内存刷盘，分页 `>=4 GiB` 时 `128 MiB/4 s`，`<4 GiB` 时 `256 MiB/2 s`，2 GiB 提交底线不变）；② `--prewarm-pso` 与启动器 Step 8 按可用物理内存自动收紧线程数（`<6G→2, <10G→4, <14G→6, >=14G→原上限`）；③ `pipeline.rs` 4 处前台 `Load*Pipeline` 先完成 `pso_disk_lib()` 再起 `t0`；④ 退场有界刷盘跳过 `>=100 MiB && dirty<16 && compile<500ms` 的全量重写并清理遗留 `.bin.tmp`，并加固退出顺序先清 `PSO_SLOTS/LRU` 再释放 `plib`；⑤ 补录 2 条缺失 `db=1` Gfx PSO（`9a2fa73cbee41e96acf8726319894274` / `0xaafbdd01f095c7f4` 与 `973d3089ff208d9b7d8fefa38291865d` / `0x77e68bbcb8cb53d6`）入 `gfx_pso_manifest.tsv.gz`（`106,566` 行，双波 `audit-manifest` 100% 通过，`living_room` `load_miss=0, cold_compile=0`）。

### 8.6 `0.0.4` N 卡（RTX 4070 SUPER / 4070）自动验证清单（玩家零手动命令/环境变量）
> **诚实声明**：开发机无 NVIDIA 真卡，本轮为“代码已改 + 静态/WARP/AMD 侧验证”，**严禁宣称 N 卡已修好**；N 卡是否吃上跨进程缓存、首次进 3D 是否可用，待 `0.0.4` 的 4070S/4070 反馈包自动判定：
1. 升级 `0.0.4` 后启动器因 `gfx_pso_manifest.tsv.gz` 指纹变化自动跳过 Steps 1–7、仅重跑一次 Step 8（含 B1/B2/B3 与 3–10 s 独立 `--prewarm-selfcheck`）；
2. 首次进游戏若窗口标题显示“正在编译着色器（x 条）”，**耐心等待进入 3D 不要关闭**，正常退出后二次启动；
3. 导出反馈包后直接查：① `pso_selfcheck_standalone.log` 的 `PREWARM_SELFCHECK_VERDICT`（一键区分 `PASS_FAST` / `B1_CROSS_PROCESS_SLOW` / `B3_EARLY_EVICTED` / `MISS_DETECTED`）；② `pso_prewarm.log` 的 `PREWARM_ENV_ALIGNMENT`（确认 `nvrtum64=true`）与 `PREWARM_CLEAN_TEARDOWN`；③ 首次/二次 `doomsday_native.log` 的 `PSO_HOT_PREWARM_SUMMARY` 与 `PSO_CACHE_AUDIT[WORLD_ANCHOR]`。

---

## 9. 租机 RTX 4060 Ti 16 GB 真机实锤与最终根治（2026-12-24，`pre-nv-4060ti-fix` 之后）

> 硬件环境：租机 `nvgpu`（i5-12490F + **NVIDIA GeForce RTX 4060 Ti 16 GB** `0x10de:0x2803`, Driver `560.94 / 32.0.15.6094`, Wave=32, Win10 Pro 22H2）；完整证据归档于 `<local-workspace>/证据_租机4060ti_20261224\ANALYSIS_4060TI.md`。

### 9.1 实锤根因（三项叠加）
1. **跨进程 `RTS0` 根签名创建顺序不一致（核心根因）**：`--prewarm-pso` 与正式游戏此前按首次命中顺序懒创建 `558` 个 `G6PR RTS0` 根签名，且正式游戏在 `RTS0` 前插入 Present/OSD/T2 根签名；NVIDIA 驱动按静态采样器槽序做跨进程缓存校验，导致 `Load*Pipeline` 虽返回 `S_OK` 却在驱动内重编 SASS（`0.0.5` 基线冷启锚点 `fg_disk_hit=1,109 / 55,241 ms`，启动 `84.7 s`）。
2. **Wave32 首启缺少热集种子**：`HOT_PSO_RAGE_HASHES` 仅含 Wave64 哈希，NVIDIA 首次启动尚无 `pso_hot_keys_w32_v6.bin` 时无法并行热加载。
3. **干净退出 `TerminateProcess` 跳刷 `NV_PerDriver_DXCache\*.toc`**：正式游戏正常退出（`SETTLE_AUTO_EXIT` / `ANCHOR_AUTO_EXIT` / `WINDOW_CLOSED`）调用 `TerminateProcess` 绕过 `nvwgf2umx.dll` `DLL_PROCESS_DETACH`，且 `pipeline.rs` 释放活跃 PSO 漏判 `"WINDOW_CLOSED"`。

### 9.2 落地修复（纯原生，零厂商渲染分支）
- `device.rs` / `pipeline.rs` / `prewarm.rs` / `shaders.rs`：`D3D12CreateDevice` 后立即按升序 `0..num_rts0` 确定性预创建全部 `558/558` 个 `G6PR RTS0` 根签名（`RTS0_PRECREATE_DETERMINISTIC`）；预热结束写出波宽匹配种子 `build/pso_hot_seed_w{wave}_v6.bin`（`2,098` 条）；正式游戏首启自动合并读取 `pso_hot_keys` + `pso_hot_seed`；`prewarm.rs` 新增 `--selfcheck-keys` / `--selfcheck-align-game` 与热尾分区自检。
- `present.rs` / `pipeline.rs`：干净退出改用 `ExitProcess(0)`（跳过 RAGE CRT `atexit` 同时正常执行驱动 `DLL_PROCESS_DETACH` 落盘 `.toc`），并补齐 `"WINDOW_CLOSED"` 释放活跃 on-demand PSO。
- `blackbox.rs` / `adapter.rs`：新增 `NV_PerDriver_DXCache` 目录监控与 `CreateDXGIFactory2(DEBUG)` 回退。
- `tools/installer/Program.cs`：Step 8 token 升级为 `v5-ingame:s8:`。

### 9.3 RTX 4060 Ti 受控冷/热缓存与 RX 9070 无退化实测
- **RTX 4060 Ti 受控冷→热验证**（全清活动 `DXCache` + `plib` + `hot_keys` 后重跑）：
  - **全量 Step 8（`--prewarm-pso --fresh`）**：`96,376/96,376 failed=0`（`864.3 s`），`RTS0 558/558`，`pso_cache_w32_v6.bin = 699.58 MiB`，`pso_hot_seed_w32_v6.bin = 2,098 keys`，`NV_PerDriver_DXCache: 0 -> 326.17 MiB (20f)`；
  - **独立 `--prewarm-selfcheck --selfcheck-samples 40`**：`120/120` HIT（`miss=0`, `sum=536.0 ms`, `verdict=PASS_FAST`, `NV_PerDriver_DXCache +0.00 MiB [+0f]`）；
  - **冷启 Run #1（无 `pso_hot_keys`）**：`WORLD_ANCHOR` `fg_disk_hit = 5 / 41.8 ms`（对比基线 `1,109 / 55,241 ms` **降幅 `-99.92%`**，`ge20ms=0%`，`cold_compile=0`，`prewarm_n=2,082`），启动 `84.7 s → 44.9 s`（`-47.0%`），全程 `DXCache +0.00 MiB`；
  - **热启 Run #2**：启动 **`39.7 s`**（`-53.1%`），全程 `fg_disk_hit = 9 / 241.2 ms`（锚点后 `5 / 207.7 ms`），`cold_compile=0`，`DXCache +0.00 MiB`。
- **AMD RX 9070 无退化验证**：全量 Wave64 `--prewarm-pso --fresh` `96,375/96,375`（`RTS0 558/558 34.4 ms`）、独立自检 `120/120`（`14.2 ms, ge20ms=0%, verdict=PASS_FAST`），1440p `city_center_move` 稳态 `19.46 ms/f (51.38 fps, >50ms=0, cold_compile=0)`。
