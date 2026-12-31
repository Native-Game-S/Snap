# tools/bench — 固定机位传送 / 帧耗时基准脚本

本目录是跑测脚本的仓库内位置。所有脚本都从自身位置推导路径：仓库根目录 = 本目录（`tools/bench`）往上两级，
脚本之间互相调用一律用 `$PSScriptRoot` / `os.path.dirname(os.path.abspath(__file__))`，不含任何写死的绝对仓库路径。
`target/release/gpu_healthcheck.exe`、`build/saves`、`build/temp`、`assets/`、`build/` 都按仓库根目录拼出来。

真卡运行一律经排队脚本包起来（见下）。`run_teleport_run.ps1` 自带运行前 / 运行后 `gpu_healthcheck 100`，
运行期间删掉 `build/WARP_ONLY`、结束后写回 `1`，存档只用 `build/saves/xgamesave` 的临时副本。

## 1. 每个脚本干什么（一句话）

| 脚本 | 作用 |
|---|---|
| `run_benchmark_v2.ps1` | **新一代 Benchmark v2（路线 1A）主入口**：在隐藏桌面跑 6 景（或 `-QuickGate` 2 景）100% 确定性 30 s 驾驶基准，强制 `GTA6_IGNORE_SETTINGS_JSON=1`、`GTA6_NO_MODS=1` 与 PRE/POST 体检，支持 `-GfxPreset` (`series_x|pc_high|pc_ultra_rt`) 与 `-Intensity` (`low|normal|heavy|extreme`)。 |
| `aggregate_bench_v2.py` | 汇总 `run_benchmark_v2.ps1` 输出为 `benchmark_v2_summary.{md,json}` + `benchmark_v2_report.html`（含黑屏/低负载硬门禁），并提供 `--compare-determinism <runA> <runB>` 校验跨趟位置与帧耗时确定性。 |
| `run_teleport_run.ps1` | 跑一次固定机位传送：体检 → 复制存档副本 → 按 `-Teleport` 机位传送 → 按需定时截图 / 开分析器 / 定时退出 → 收回日志与逐帧耗时 → 复检。 |
| `run_benchmarks_all.ps1` | 串跑 12 轮四段基准（客厅 ×3、STOP 街口 ×3、市中心站定 ×3、市中心移动 ×3），固定 `PROF_AFTER_SETTLE=2.0:30.0`、`EXIT_AFTER_SETTLE=34.2`、`MaxSeconds=200`。 |
| `run_teleport_acceptance_12x.ps1` | 四机位各连续 3 次启动传送验收（共 12 轮，每轮 `CapAfterSettle=1.0`、`ExitAfterSettle=2.2`）。 |
| `run_warp_75s_gate.ps1` | 编译 `gta6_native` + `gta6_platform`（`-RelinkExe` / `-PeOnly` 可选别的目标），把 dll/pdb 复制到 `assets/` 与 `build/`，然后在 WARP 上跑 75 秒 Debug Layer + GBV 菜单门禁。 |
| `analyze_frame_times.py` | 按时间窗口统计 `frame_times_3d.tsv` 的帧耗时分布（mean / fps / min / p50 / p90 / p99 / 1% low / 0.1% low / 各阈值帧数）。 |
| `analyze_ar_trace.py` | 统计 `ar_trace.tsv`（AR 计时诊断输出）的行数、AR 本身与尾巴耗时的中位数/平均/p99/最大、派发组合行数。 |
| `run_ar_prio_ab.ps1` | 跑一批「显存优先级」对照：5 对（基线 + 优先级）共 10 次客厅运行，参数与基准相同。 |
| `tally_ar_ab.py` | 扫描一批 A/B 运行目录，每次运行一行（出生点、是否有效、是否变慢、AR 中位数、平均帧耗时、显存），并给每组汇总。 |
| `analyze_vram_ledger.py` | 读显存账本的输出，给出关键时刻对比表、进 3D 后 0→12 秒各类别增长、最大资源组，以及多次运行的汇总表。 |
| `analyze_rtas_ledger.py` | 读 `rtas_ledger.tsv`，回答光追加速结构（`dxr_rtas`）里装了什么：500 MB 池用量、池外按用途分类、紧缩比例，并跑两项自检。 |
| `verify_teleport_3x.py` | 把同一机位的 3 张连续启动截图拼成对比图，并对静止区 ROI 算两两像素差 `MAD` / `RMSE`（由 `run_build_tp_sheets.py` 调用）。 |
| `run_build_tp_sheets.py` | 扫一个运行根目录下的 `acc_<机位>_r{1,2,3}` 12 轮结果，生成 4 张机位拼图和 `teleport_acceptance_summary.json`。 |
| `build_segment_sheet.py` | 把某次运行 `captures/` 里的定时截图拼成分段接触表（标注帧号、`t_anc`、相机世界坐标、窗口内/外）。 |

## 2. 跑一次传送基准（经排队脚本）

完整的一条命令（在本机任意目录执行；`-Command` 里的脚本路径用绝对路径）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -What "living_room 传送基准 1 轮" -Minutes 12 -Command "& '<workspace-root>\tools\bench\run_teleport_run.ps1' -RunName lr_handoff_check -Teleport living_room -PrintPos 1 -ProfileOn 0 -ProfAfterSettle '2.0:30.0' -ExitAfterSettle '34.2' -MaxSeconds 200"
```

`run_teleport_run.ps1` 的参数：

| 参数 | 默认 | 含义 |
|---|---|---|
| `-RunName` | 必填 | 运行名，同时是输出子目录名：`<OutRoot>/<RunName>/`。 |
| `-Teleport` | `""` | 机位名，对应 `tools/routes/teleport_presets.tsv` 里的 `name`（`living_room` / `bathroom_mirror` / `keys_stop_corner` / `city_center`）；空 = 不传送，按原出生点跑。 |
| `-PrintPos` | `0` | `1` = 每秒把引擎里真实的相机坐标 / `t_anc` 打进平台日志（`PRINT_POS` 行）。 |
| `-CapAfterSettle` | `""` | 逗号分隔的秒数，落地稳定后第 N 秒各截一张 PNG，如 `"1.0,2.5,7.5,12.5,17.5,22.5,27.5,31.5,33.0"`；空 = 不截图。 |
| `-OutdoorCapSec` | `""` | 室外定时截图秒数（逗号分隔），空 = 关闭。 |
| `-ExitAfterSettle` | `""` | 落地稳定后第 N 秒自动退出，如 `"34.2"`；空 = 不自动退出。 |
| `-AnchorExitSec` | `""` | 以锚点后第 N 秒退出（配合分析器自动退出）。 |
| `-ProfAfterSettle` | `""` | 分析器统计窗口（相对落地稳定时刻的 `start:end` 秒），如 `"2.0:30.0"`；空 = 不开窗口。 |
| `-ProfileOn` | `0` | `1` = 开分析器，写 `<OutRoot>/<RunName>/profile_report.txt` 并自动退出。 |
| `-AutoScript` | `""` | 追加的输入脚本：`.txt` / `.route` 文件路径（如 `tools/routes/city_center_move.txt`，按行读、`#` 后为注释）或内联按键串；前面会自动拼上菜单启动按键，空 = 只按菜单启动键。 |
| `-MaxSeconds` | `180` | 宿主侧最长等待秒数（游戏自身 `GTA6_MAX_SECONDS` 也设成这个值），超时由宿主结束进程。 |
| `-OutRoot` | `build/runs/<当天 yyyyMMdd>` | 输出根目录；每次运行的输出放在 `<OutRoot>/<RunName>/`。相对路径按仓库根目录解析，绝对路径原样使用。 |
| `-DiagAr` | `0` | `1` = 打开 AR 计时诊断（`GTA6_DIAG_AR=1`），并把 `GTA6_DIAG_AR_OUT` 指到本次运行的输出目录，产出 `ar_trace.tsv`。默认关。 |
| `-DiagArPrio` | `0` | `1` = 打开显存优先级对照实验（`GTA6_DIAG_AR_PRIO=1`）：把显存里 GPU 要写的资源在创建时设成"优先留在显存"。默认关。 |
| `-VramLedger` | `0` | `1` = 打开显存账本（`GTA6_VRAM_LEDGER=1`），并把 `GTA6_VRAM_LEDGER_OUT` 指到本次运行的输出目录，产出 `vram_ledger.tsv`、`vram_top_items.tsv`、`vram_top_groups.tsv`。默认关。 |
| `-DiagArTriggerMs` | 空 | 非空时设 `GTA6_DIAG_AR_TRIGGER_MS`（AR 慢触发门槛，程序内置默认 5.0 ms）。 |
| `-DiagArSlowFrameMs` | 空 | 非空时设 `GTA6_DIAG_AR_SLOW_FRAME_MS`（帧慢触发门槛，程序内置默认 40.0 ms）。 |

固定设置（不随参数变化）：`2560x1440` 输出、`GTA6_ADAPTER=gpu`、`GTA6_WARP=0`、Debug Layer / GBV / DRED 全关、
`GTA6_CRASH_LOG=1`、显存看门狗 `3000 ms`、Present 看门狗 `3000 ms`、加载看门狗 `15000 ms`。

`run_benchmarks_all.ps1` 与 `run_teleport_acceptance_12x.ps1` 只多一个同名参数 `-OutRoot`，
调用时原样透传给 `run_teleport_run.ps1`（不给就用后者自己的默认值）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -What "四段基准 12 轮" -Minutes 300 -Command "& '<workspace-root>\tools\bench\run_benchmarks_all.ps1' -OutRoot 'build/runs/20261211'"
```

WARP 门禁（不带参数时同时编译 `gta6_native` 和 `gta6_platform`）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -What "WARP 75s 门禁" -Minutes 25 -Command "& '<workspace-root>\tools\bench\run_warp_75s_gate.ps1' -Tag handoff"
```

验收拼图（不碰真卡，纯后处理）：

```powershell
python tools\bench\run_build_tp_sheets.py --base-runs build\runs\20261211 --rep-dir build\report_20261211_teleport_and_outdoor
```

## 3. 四个机位在哪里

坐标来自 `tools/routes/teleport_presets.tsv`（列 `x y z heading pitch fov time weather snap ped_heading`）；
括号里的 `ped.z` 是角色脚底高度（`z + 1.027 m`），与验收报告里记录的 `ped=(...)` 一致。四个机位的游戏内时钟统一固定在
`13:45:00`（`CClock` 暂停），天气 `keep`（沿用当前天气，每次运行记录 `59->58, interp≈0.29~0.30`）。

| 机位名 | `WarpDesc.pos` (x, y, z) | heading / pitch | 角色脚底 z | 位置 |
|---|---|---|---|---|
| `living_room` | `(-2352.750, -5526.450, 5.983)` | `-82.0°` / `-3.0°` | `7.01 m` | 兰托礁岛（Lanto Keys）安全屋客厅，朝电视方向的固定视角，与原始 `TV` 出生点取景一致；`snap=0` 用室内精确地板高度。 |
| `bathroom_mirror` | `(-2347.539, -5533.996, 5.983)` | `-22.96°` / `-4.80°` | `7.01 m` | 同一安全屋的浴室镜前，与原始 `BATHROOM` 出生点取景一致；`snap=0`。 |
| `keys_stop_corner` | `(-2329.000, -5547.500, 1.937)` | `-125.0°` / `-1.5°` | `2.96 m` | 兰托礁岛街口 `STOP` 路牌处，站在路口朝街道纵深看；`snap=1` 室外地面吸附 + 场景渲染门限。 |
| `city_center` | `(-649.600, -195.000, 2.380)` | `178.0°` / `1.0°` | `3.40 m` | 罪恶都市市中心（Vice City Downtown，`common.rpf/e178` 的 `West Royale Ave / Route 97` 六车道走廊），站在街上朝南看；`snap=1`。 |

`snap=0` = 室内精确地板高度；`snap=1` = 室外地面吸附（探地）+ 场景渲染门限。

## 4. 用 `analyze_frame_times.py` 算 30 秒窗口

窗口是用 **`t_settle_sec`** 这一列选的，取 **2.0 → 32.0 秒**（落地稳定后 2 秒起，连续 30 秒稳态），
所以要加 `--settle`；不加 `--settle` 时按 `t_anc_sec` 列选，行为和以前一样。

```powershell
python tools\bench\analyze_frame_times.py build\runs\20261211\lr_handoff_check\frame_times_3d.tsv 2.0 32.0 lr_handoff_check --settle
```

- 位置参数：`<frame_times_3d.tsv>` `<窗口起点秒>` `<窗口终点秒>` `[标签]`。
- `--settle`：改按 `t_settle_sec` 列选窗口；该列为空的行跳过。不加时按 `t_anc_sec` 选。
- 输出里 `mean` 就是窗口平均帧耗时（ms），括号里是对应 fps；另有 `p50 / p90 / p99 / 1% low / 0.1% low / max` 和各阈值帧数。

`frame_times_3d.tsv` 的列：`frame`、`wf_idx`、`t_anc_sec`、`t_settle_sec`、`frame_ms`。
`t_settle_sec` 在落地稳定（`TELEPORT_SETTLED`）之前是负值，稳定之后从 0 开始计。

## 5. 用 `analyze_ar_trace.py` 看 AR 计时诊断

只在上一步那次运行加了 `-DiagAr 1` 时才有输入文件：`<OutRoot>/<RunName>/ar_trace.tsv`
（AR = `CS_ScreenProbes_ActivateRays`，每帧直接队列派发 1 次）。

```powershell
python tools\bench\analyze_ar_trace.py build\runs\20261211\lr_ar_r1\ar_trace.tsv --settle 2 32
```

- 位置参数：`<ar_trace.tsv>`。
- `--settle T0 T1`：只统计 `t_settle` 落在 `[T0, T1]` 的行；`t_settle` 为空（落地稳定之前）的行丢掉。
- 输出：总行数 / 有效行数 / 无效行数；`ar_gpu_ms`（AR 本身）、`ar_tail_ms`（AR 之后到下一条绘制或派发之前）
  以及两者之和各自的中位数、平均、p99、最大值；每种 `(kind, gx, gy, gz, ei_max)` 组合的行数；两者之和大于 5 ms 的行数。

`ar_trace.tsv` 的列：`seq`、`frame`、`t_settle`、`cpu_interval_ms`、`ar_gpu_ms`、`ar_tail_ms`、`kind`（`D` = Dispatch，
`EI` = ExecuteIndirect）、`gx`、`gy`、`gz`（Dispatch 的扁平化后线程组数，`EI` 行留空）、`ei_max`（`EI` 的
`safe_max_cnt`，`D` 行留空）、`queue`（`DIR` / `COMP`）、`local_usage_mb`、`local_budget_mb`、`nonlocal_usage_mb`
（每 0.5 秒最多采一次，其余行留空）。行是在 AR 第 `seq` 次出现时读出第 `seq-8` 次的结果，所以窗口起点对应
的帧号比帧耗时表晚几帧。

触发会在 `gta6_native.log` 里写 `DIAG_AR_TRIGGER type=AR|SLOW ...`（每种触发只写一次，要连续 30 行回到门槛以下
才会重新计数），进程退出时写一行 `DIAG_AR_SUMMARY rows=... valid=... invalid=... skipped_kind3=... trig_ar=... trig_slow=...`。

## 6. 显存优先级对照（A/B）

目的：验证"这一步变慢，是不是因为显存超预算后 Windows 把它的资源挪到了系统内存"。做法是给显存里 GPU 要写的
资源在创建时设"D3D12 优先留在显存"（`D3D12_RESIDENCY_PRIORITY_HIGH`），再和基线对比。只在打开开关时做，
默认关；不碰游戏设置。

一批 10 次（5 对：基线 + 优先级，第 2、4 对先跑优先级）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -What "AR 优先级对照 第 1 批" -Minutes 40 -Command "& '<workspace-root>\tools\bench\run_ar_prio_ab.ps1' -Block 1"
```

`run_ar_prio_ab.ps1` 的参数：`-Block <数字>`（写进运行名）、`-OutRoot`（默认和 `run_teleport_run.ps1` 一样）。
运行名是 `ab<Block>_<对号>_base` 与 `ab<Block><对号>_prio`，例如 `ab1_3_base` / `ab13_prio`。
每一次都带 `-DiagAr 1`，优先级那一次再加 `-DiagArPrio 1`；任一次失败就整批停止（退出码 1）。

跑完统计：

```powershell
python tools\bench\tally_ar_ab.py build\runs\20261211
```

输出每次运行一行：运行名、组别、出生点（`SPAWN_DETECT` 的 ped x 小于 `-2350` 记 TV，否则 BATHROOM）、
是否有效（有 `TELEPORT_SETTLED` 且 `timeout=false`）、是否变慢（有 `DIAG_AR_TRIGGER type=AR`，并给出第一条的
`frame` 与 `t_settle`）、`t_settle` 2～32 的 AR 中位数与平均帧耗时、本地显存最大值及对应预算、非本地显存最大值、
优先级组的 `DIAG_AR_PRIO_SUMMARY`（applied/failed/applied_mb）。最后每组一行汇总。

WARP 上验开关是否生效（菜单里就会创建贴图，所以会看到 `DIAG_AR_PRIO first_ok`）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -What "WARP 75s 门禁 prio" -Minutes 25 -Command "& '<workspace-root>\tools\bench\run_warp_75s_gate.ps1' -Tag ar_prio_on -DiagArPrio"
```

## 7. 显存账本（只测量）

打开后每 500 毫秒往 `vram_ledger.tsv` 写一行：DXGI 本地用量/预算/非本地用量、账本自己算出的本地/非本地合计、
差额（`unattributed_local_mb` = DXGI 本地 − 账本本地，可能是负数）、22 个类别的本地占用、活着的 PSO 个数、
以及四列"对账"用的旧计数（贴图放置池、稀疏 tile 池、默认 slab 已用、旧图像计数）和创建/释放总数。
同时在进入 3D 后第 0/6/12/30 秒、落地稳定后第 0/10/30 秒各写一次快照 `vram_top_items.tsv`（最大的 40 项）和
`vram_top_groups.tsv`（按类别+尺寸+格式分组的前 30 组）；退出时再写一次（`snap=exit`）并往日志写
`VRAM_LEDGER_SUMMARY`。释放是靠 D3D12 私有数据接口挂的小对象被 Release 时回调，所以不需要在释放路径里改任何东西。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -What "显存账本 客厅 1" -Minutes 8 -Command "& '<workspace-root>\tools\bench\run_teleport_run.ps1' -RunName vl_lr_1 -Teleport living_room -PrintPos 1 -DiagAr 1 -VramLedger 1 -ExitAfterSettle '12' -MaxSeconds 200 -OutRoot 'build/runs/vram_ledger'"
```

统计（一个或多个运行目录都可以）：

```powershell
python tools\bench\analyze_vram_ledger.py build\runs\vram_ledger\vl_lr_1 build\runs\vram_ledger\vl_lr_2
```

每个运行输出三张表：表 A 是 `t_anc` = 0/6/12 与 `t_settle` = 10/30 时最接近的一行（含 DXGI 本地/预算、账本本地、
差额、占用最大值 ≥ 50 MB 的类别、PSO 个数）；表 B 是 `t_anc` 0→12 秒每个类别的增长量（降序）；表 C 是 `set30`
快照（没有就用 `exit`）的前 20 组。给多个运行目录时再加一张汇总表，一次运行一行。缺文件时打印"缺 vram_ledger.tsv"
并继续处理下一个。

## 8. 光追加速结构构成（`rtas_ledger.tsv`，同样由 `-VramLedger 1` 打开）

同一个后台线程每 500 ms 还会写一行 `rtas_ledger.tsv`（和 `vram_ledger.tsv` 同目录）：游戏自己那块光追池的配置大小
（运行时只读全局 `0x084207E0`）与对象指针（`0x08420808`）、池内构建/scratch/复制次数与最大偏移、池外按用途
（带紧缩标志的 BLAS / 不带 / TLAS / 紧缩复制目标 / 克隆复制目标 / 只当 scratch / 从没用过）各占多少 MB、
slab 空着与等待回收多少 MB、构建与复制次数、游戏分配失败计数，以及归不到任何一块的目标地址计数。
运行时不改任何分配行为，只在诊断打开时记录。

```powershell
python tools\bench\analyze_rtas_ledger.py build\runs\rtas_ledger\rl_city_1
```

每个运行输出 Q1（池）、Q2（池外分类）、Q3（紧缩）三张表，外加两项自检：池+slab+单独建 与 `vram_ledger.tsv` 里的
`dxr_rtas_local_mb` 相差不超过 1 MB；每个构建/复制目标地址都能归类。缺文件时打印"缺 rtas_ledger.tsv"并继续。

## 9. 新一代确定性驾驶基准套件（Benchmark v2 / 路线 1A）

详见设计文档 [BENCHMARK_V2_1A_DESIGN.md](../../docs/native/BENCHMARK_V2_1A_DESIGN.md)。所有 6 景声明式路线位于 `tools/routes/bench_v2/*.json`（`downtown_night_ave`、`downtown_night_rain`、`bayside_waterfront_dusk`、`peacock_highway_rush`、`vice_beach_day_crowd`、`tropical_jungle_day`），由 `snap_platform.dll` 默认关闭的 `bench_director.rs` 按墙钟时间轨驱动。

完整 6 景主基线（`series_x` 默认画质、`normal` 22 车 / 32 人、`2560×1440 1:1`，经 GPU 队列）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -Command "powershell -NoProfile -ExecutionPolicy Bypass -File '<workspace-root>\tools\bench\run_benchmark_v2.ps1' -GfxPreset series_x -Intensity normal"
```

日常发版 2 景快门禁（`downtown_night_rain` + `peacock_highway_rush`）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -Command "powershell -NoProfile -ExecutionPolicy Bypass -File '<workspace-root>\tools\bench\run_benchmark_v2.ps1' -QuickGate -GfxPreset series_x -Intensity normal"
```

单景自定义负载（如 `heavy` 36 车 / 55 人，或显式覆盖 `-TrafficN 40 -PedN 60`）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:/gpu-queue/queue.ps1 -Run -Owner native-port -Command "powershell -NoProfile -ExecutionPolicy Bypass -File '<workspace-root>\tools\bench\run_benchmark_v2.ps1' -Scenes downtown_night_ave -GfxPreset series_x -Intensity heavy"
```

跨趟确定性核验（验证 `max_pos_diff <= 0.05 m`、`avg_ms_diff <= 0.20 ms`、`fg_fresh_pso = 0`、`teardown_ok = 1`）：

```powershell
python tools\bench\aggregate_bench_v2.py --compare-determinism build\runs\runA\downtown_night_ave build\runs\runB\downtown_night_ave
```
