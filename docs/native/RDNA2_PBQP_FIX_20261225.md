# AMD RDNA2（RX 6000 系列，`32.0.21045` 驱动分支）第 8 步 PSO 预热 `amdxc64.dll` SC PBQP 崩溃离线修复与预热黑匣子报告（2026-12-25）

- **工作区 / 分支**：`<worktree-repo>`，分支 `fix/rdna2-pbqp`（基于 `master` `87df76d`，只在本分支提交，未碰 `master` 与其他 worktree）。
- **代码提交**：
  - `347d0ce`（类别：离线着色器 / 测试）：[opt.rs](../../tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs)
  - `5987b25`（类别：离线转换）：[pc_rpf9_signatures.tsv](../../assets/pc_rpf9_signatures.tsv)
  - `fee704c`（类别：诊断 / 测试）：[safety.rs](../../runtime/native/src/safety.rs)、[adapter.rs](../../runtime/native/src/adapter.rs)
- **同类历史参考**：[OPEN_ISSUES.md](OPEN_ISSUES.md) `OI-005`（`ad62c1d`）、`OI-006`（`60cac4d`）、`OI-008`（`b3f6274`）。
- **架构约束遵守**：纯离线 `gfx10_dxil` 通用 IR 变换，**零 per-hash 特判、零运行时跳过/黑名单/替换 PSO 桥、零厂商渲染分支、零画质降级**；`bridge_guard.py --report --check-inventory` 桥标记维持 **`5`**（`0` 新增）。

---

## 1. 玩家反馈背景与本机 RDNA2 1:1 复现证据

- **用户反馈来源**：`Feedback-20261224-235339.zip`（`doomsday 0.0.11`，Win10 19045，i5-13400F，**AMD Radeon RX 6750 GRE 10GB**，`Vendor=0x1002, Device=0x73ff`，RDNA2 / Navi23，Wave64，驱动 **`32.0.21045.35002`**）。第 1–7 步全部通过（离线编译 `25,905/25,905` 全过 `dxil.dll`），但第 8 步 `doomsday.exe --prewarm-pso --wave 64 --threads 12 --fresh` 连续 3/3 次在 Phase 1 冷计算着色器编译刚开始（4–8 s，尚未输出首条 `[CS] compiled 250/2565`）时以 `0xC0000005` 崩溃，WER 3/3 均指向 `amdxc64.dll + 0xD5AE70`。
- **本机 RDNA2 同源复现环境**：
  - 适配器：`Adapter[1] = AMD Radeon(TM) Graphics`（`Vendor=0x1002, Device=0x13c0`，RDNA2 核显，Wave64）；
  - 驱动与编译器：`32.0.21045.29003`（`U0206089.INF`，同一 INF 覆盖 `DEV_73FF` RX 6750 GRE，`C:\WINDOWS\System32\DriverStore\FileRepository\u0206089.inf_amd64_5593d468e2fdf941\B026794\amdxc64.dll`，82.4 MB），与本机独显 RX 9070（`0x7550`，RDNA4 驱动分支 `32.0.32029.2010`，`U0206168.INF`，143.6 MB）分属不同驱动/SC 编译器分支。
- **反汇编确认同一崩溃函数**：
  - 本机 `+0xD5AAB0` 与玩家 `+0xD5AE70`（同分支小版本差 `+0x3C0`）均位于函数 `0xd59290..0xd5d613`（调用链 `0xa9ddb0 → 0xa862e0`，含字符串 `from_spill` / `pbqp_pre_color`），即 AMD SC 后端 PBQP 寄存器分配/溢出着色函数（与 `OI-006` 在 RDNA4 `u0206168 +0xe8f875` 为同一模块）。
  - 崩溃现场寄存器高度一致：`0xd59410..0xd59428` 条件分支将 `[rbp+8]` / `R12` 保留为 `NULL (0x0)`；随后 `0xd5aa7d: call 0xd61ba0` 返回哨兵 `RDI = 0xFFFFFFFF`、`R14D = [rbp+0x48] = 0xFFFFFFFF`（非零绕过 `0xd5aa8f: test r14d, r14d; je 0xd5ae7c`）；`0xd5aa98..0xd5aab0` 加载 `RCX = [rbp+8] = 0`，计算 `RDX = 0 + (0xFFFFFFFF >> 5) * 4 = 0x1FFFFFFC`，执行 `or dword ptr [rdx+0x10], 0x80000000` → 写非法地址 **`0x2000000C`** 触发 **`0xC0000005`**。
- **基线全量 CS 普查（修复前 `<repo>\assets\shaders.rpf`，`ADE0A597...B030`）**：
  - 在 `WinSta0\gta6-bench` 隐藏桌面 + 前后 `gpu_healthcheck 100`（`0.02 ms PASS`）下，单线程扫描至 `idx=1553 / 2648` 即捕获 **`288` 次崩溃**（600 s 批次上限中止）：
    - **`288 / 288`（100.00%）** 全部为 `0xC0000005 (WRITE addr=0x000000002000000C)` 于 **`amdxc64.dll + 0xD5AAB0`**；
    - 覆盖 `CS_RaytracingResolve_*`（286 个，包括 `#53 billboard_nobump:CS_RaytracingResolve_a56bfb9c_Wrapped`、`#54`、`#146 cloth_default:CS_RaytracingResolve_b1139868_Wrapped` 及 `OI-005` 历史样本 `#791 ped_standard_lod_skin:CS_RaytracingResolve_ae7b7f3c_Wrapped`）与 `shader_binning_utils:CS_DummyResolve_*`（2 个：`#1218`、`#1219`）；
    - 对照证伪：2026-12-13 旧包 `shaders.dxil.pak` 的 `#53` 在 RDNA2 上同样崩于 `+0xD5AAB0`（非 `0.0.11` 回归）；同一批着色器在 RX 9070 上 100% PASS。

---

## 2. IR 级二分定位与根因分析

对 `#146`（`62247a89b621224537ecd1ddb547947f`，22,450 行 DXIL，崩）和 `#53`（`51510edbb4b08df44afdbd27bece235f`，25,792 行 DXIL，崩）执行系统化 IR 消融与单指令二分（对照同族通过样本 `#55` 与 `#147`）：

| 变体 | `#146`（RDNA2） | `#53`（RDNA2） | 说明 |
|---|---|---|---|
| `BASELINE`（未改） | CRASH `+0xD5AAB0` | CRASH `+0xD5AAB0` | 复现基线 |
| `VICTORY_SHADER_OPT=0/1/3/7/15` / `--host-max-wave 32` | CRASH | CRASH | 排除普通 opt 开关与波宽 |
| `wf_nonloop_id`（仅消非循环 `waveReadLaneFirst`） | CRASH | CRASH | 排除非循环标量化 |
| `skip_localize`（跳过 `localize_heap_handles`） | **PASS** | **PASS** | 锁定 `opt.rs::localize_heap_handles()` |
| `nu_gdim_false`（仅 `getDimensions` 改 `nonUniformIndex=false`） | **PASS** | **PASS** | 锁定 `getDimensions` 的 `nonUniformIndex` 标志 |
| `wf_loop_id` → 二分单指令 `wf_idx:20:21` | **PASS** | **PASS** | 在 `#146` 22,450 行 DXIL 中精确锁定 **1 条指令**：`L22241` `<label>:20929` |

**精确定位的崩溃 IR 片段（`#146` `<label>:20929`，与 `#53` `<label>:24150`、`#54` `<label>:25600`、`#791` `<label>:32306`、`#1218` `<label>:18982`、`#1219` `<label>:21403` 完全同构）**：

```llvm
; <label>:20929                                   ; preds = %20929, %20918
  %20930 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %20928)
  %20931 = icmp eq i32 %20930, %20928
  %20932 = lshr i32 %20930, 5
  %20933 = sub i32 %20932, 1
  %20934 = icmp uge i32 %20933, 997919
  %20935 = select i1 %20934, i32 997921, i32 %20932
  %20936 = call %dx.types.Handle @dx.op.createHandleFromHeap(i32 218, i32 %20935, i1 false, i1 true) ; <-- 根因
  %20937 = call %dx.types.Handle @dx.op.annotateHandle(i32 216, %dx.types.Handle %20936, %dx.types.ResourceProperties { i32 1, i32 1033 }) ; Texture1D<4xF32>
  %20938 = call %dx.types.Dimensions @dx.op.getDimensions(i32 72, %dx.types.Handle %20937, i32 0)
  ...
  br i1 %20931, label %20947, label %20929
```

**为什么触发 RDNA2 SC PBQP 返回 `0xFFFFFFFF`**：
1. 原盘 Xbox GFX10.3 ISA 在读取 `Texture1D` 描述符宽度（`descriptor_data()`）处发射了显式 waterfall 自循环（`v_readfirstlane_b32` + `v_cmp_eq` + `s_load_dwordx8` + `s_cbranch_execnz`）。
2. `lower.rs` 忠实保留了该显式 waterfall 循环，且因 `%20935` 源自循环内的 `%20930 = waveReadLaneFirst.i32(%20928)`（在当前迭代的全部活跃 lane 上严格一致），正确发射了 `nonUniformIndex = false`。
3. 但随后 `opt.rs::localize_heap_handles()` 对所有非入口块（`b != 0`）的 `dx.op.getDimensions` 无条件覆盖 `heap_args[3] = true`（`nonUniformIndex = true`），向 AMD RDNA2 SC 后端给出自相矛盾的 IR：在**已经由 `waveReadLaneFirst` 标量化的显式 waterfall 循环**内，用 SGPR 标量索引构造了一个标记为 `nonUniformIndex = true` 的句柄。RDNA2 SC（`32.0.21045`）尝试为其生成嵌套非均匀描述符/溢出着色时，在大型高寄存器压力着色器（`CS_RaytracingResolve_*` / `CS_DummyResolve_*`）中触发 PBQP `from_spill` / `pbqp_pre_color`（`0xd59290..0xd5d613`）找不到合法着色返回哨兵 `0xFFFFFFFF`，进而写入空位图指针 `[rbp+8]+0x2000000C`。

---

## 3. 通用离线修复原理与差异审计

- **离线编译器修复（提交 `347d0ce`，[opt.rs](../../tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs)）**：
  - 在 `localize_heap_handles()` 新增 `collect_waterfall_first_lanes()` 与 `value_uses_any()`：识别控制循环回边（`CondBr` 跳回 `waveReadLaneFirst.i32` 定义块且条件比较 `wf ==/!= lane_val`）的显式 waterfall `waveReadLaneFirst.i32`。
  - 当非入口块（`b != 0`）的 `dx.op.getDimensions` 句柄原本为 `nonUniformIndex = false` 且其索引表达式源自上述 waterfall `waveReadLaneFirst.i32` 时，**保留 `nonUniformIndex = false`**（同时仍保持独立局部 `createHandleFromHeap` + `annotateHandle`，不跨块、不与其他 op 共享句柄）。
  - 全部非 waterfall 路径（含 `OI-005` `buffer_get_dims_handle`、`OI-006`、`OI-008`、非 waterfall `Texture3D` `getDimensions`）**逐比特不变**。
  - 新增单元测试 `emit::bitcode::opt::tests::localize_heap_handles_preserves_uniform_get_dimensions_inside_waterfall_loop`。
- **双波全量重编、`dxil.dll` 校验与差异审计**：
  - **Wave64**：`25,905 / 25,905`（100.00%），`TranslateErr = 0, ValidateErr = 0`，耗时 `128.69 s`；相对 `0.0.11` 基线（`shaders_manifest_w64_r2.tsv`）仅 **`1,018 / 25,905`（3.93%）** 变更（`CS = 1,015, VS = 3, PS = 0, MS = 0, GS = 0`），`changed_without_getDimensions = 0`、`changed_without_wave_op = 0`，**DXIL 字节增量 `min=0, max=0, sum=0`，IR 指令增量 `min=0, max=0, sum=0`**（纯 1-bit `i1 true → false` 翻转）。
  - **Wave32**：`25,905 / 25,905`（100.00%），`TranslateErr = 0, ValidateErr = 0`，耗时 `133.89 s`；相对 `0.0.11` 基线（`shaders_manifest_w32_r2.tsv`）仅 **`1,016 / 25,905`（3.92%）** 变更（`CS = 1,013, VS = 3, PS = 0, MS = 0, GS = 0`），`changed_without_getDimensions = 0`、`changed_without_wave_op = 0`，字节与指令增量均为 `0`。
  - **Wave32 静态安全审计（`--audit-wave32`）**：`CS audited: 2,682 (errors: 0)`，与基线一致无新增风险项。
  - **烘焙与校验（`rpf9_cooker cook-shaders` + `verify-shaders`）**：
    - `shaders.rpf`（Wave64，654.06 MiB，文件 SHA-256 `F7FC5D7A...17D5A`，TOC 签名 `a6747087...cb29dd`）：`VERIFY SGD0 (24,808) / SGD2 (1,700) / G6PR (wave=64, rts0=558, gfx=15944, comp=2648)` 全 PASS。
    - `shaders.w32.rpf`（Wave32，665.98 MiB，文件 SHA-256 `D9BB14FE...E4A1`，TOC 签名 `ae6e4ab6...c46012e`）：`VerifyShaders OK`。

---

## 4. 全量验证结果（均经 `queue.ps1 -Owner rdna2`、`WinSta0\gta6-bench` 隐藏桌面、前后 `gpu_healthcheck 100` `0.02–0.03 ms PASS`）

1. **双卡 6 样本定点验证（`#53`, `#54`, `#146`, `#791 [OI-005]`, `#1218`, `#1219`）**：
   - RDNA2 (`0x13C0`, `32.0.21045.29003`)：**6/6 PASS**（`hr=0x00000000`）；
   - RX 9070 (`0x7550`, `32.0.32029.2010`)：**6/6 PASS**（`OI-005` 零回归）。
2. **本机 RDNA2（`0x13C0`, `32.0.21045.29003`）单线程全量计算着色器扫描**：
   - `[0..1200)`：`1,200 / 1,200` PASS（`274.2 s`，`err=0, crashes=0`）；
   - `[1200..2648)`：`1,448 / 1,448` PASS（`346.4 s`，`err=0, crashes=0`）；
   - **合计：`2,648 / 2,648 (100.00%)`，`0` 崩溃、`0` 失败**（对比未修复基线前 1,553 个即崩 288 次）。
3. **本机 RDNA2（`0x13C0`, `32.0.21045.29003`）真实 Step 8 `doomsday.exe --prewarm-pso --fresh --wave 64 --threads 12` 全量跑通**：
   - 经默认关闭诊断开关 `GTA6_DIAG_ADAPTER_DEVICE_ID=13c0` 定向选卡至 RDNA2；
   - 顺利推进 `[CS] compiled 250/2565` → `2500/2565` → `[GM] compiled 2000/93810` → `92000/93810` → **`PREWARM v6 DONE in 426.3s`**；
   - **`CS = 2,565 / 2,565`（含全部 2,648 G6PR comp_progs）、`GM = 93,810 / 93,810`（`mesh = 23,458, gfx = 70,352`），总计 `96,375 / 96,375`，`store_ok = 96,375, load_err = 0, failed = 0, crashes = 0`**；
   - 落盘 `pso_cache_rdna2_w64.bin`（`13.60 MiB`），热重读 `cs=985/985, gm=1112/1112, miss=0, ge20ms=0 (225.4 ms)`，内置自检 **`PREWARM_SELFCHECK_VERDICT = PASS_FAST`（`60/60 hits, 0 miss, 0 >=20ms, 4.7 ms`）**，`remaining_device_refs = 0`，`ExitCode = 0`。
4. **RX 9070（`0x7550`, `32.0.32029.2010`）全量预热与 1440p 3D 画面回归**：
   - 真实 `--prewarm-pso --fresh --wave 64 --threads 12`：**`96,375 / 96,375`（`248.1 s`），`CS=2565, GM=93810 (mesh=23458, gfx=70352)`，`failed=0`，`PASS_FAST (60/60 hits, 0 miss)`，`ExitCode=0`**；
   - 1440p 1:1 3D `newgame`（锚点后 `t=10..55 s`，45 s 窗口 `n=3,048` 帧）：均值 **`14.77 ms/f (67.72 fps)`**（1% low `29.01 ms`, `>33.3=4/3048`），运行时搬运全 `0`（`upring=0.0M`, `big0_cp=0.00M/f`, `reup=0`, `dc=0`, `nat_desc=(0,0)`），`fg_cold_ok=(0,0,0)`, `fg_fail=(0,0)`, `d3d12_errors=0`；固定回归帧 `"是为了我妈才偷的"`（`out_f27132_t51.0s.png` 等 4/4 张 1440p PNG）全部 **`magenta = 0`**，目检与 Xbox 基线等价。
5. **Wave32 WARP 75s Debug Layer + GBV 门禁**：
   - 挂载重编 `shaders.w32.rpf` + 新版 `doomsday_native.dll`，`ExitCode = 0`，推进至 `Frame #5100`（`draws=80,009, dispatches=4,692`），**`D3D12_DEBUG_SUMMARY: total=0, distinct_ids=0, by_id=[]`**，`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`。
6. **单元测试与架构守卫**：
   - `gfx10_dxil`：`emit::bitcode` `42/42 PASS`（含新增 waterfall `getDimensions` 单测）；
   - `gta6_native`：**`92/92 PASS`**（含隔离子进程 SEH 黑匣子+minidump 端到端单测）；
   - `bridge_guard.py --report --check-inventory`：`exit 0`，`runtime/ 120,661` 行（`minidump=183, native=95,536, platform=24,942`），桥特征标记 **`5`**（`DepthUavBlitter: 5`，0 新增），`4B=358 / 5B=1399`，`R2=2`。

---

## 5. `early_init_prewarm()` 诊断盲区补齐验证

- **根因**：`--prewarm-pso` 在 `gta6_native_early_init()` 入口直接调用 `prewarm::maybe_run_and_exit() → safety::early_init_prewarm()` 后退出，绕过了 `doomsday_platform.dll!gta6_pc_early_init()` 的 `SetUnhandledExceptionFilter(diagnostic_crash_handler)`。此前 `prewarm.rs` 虽然已在全部 CS/Gfx/Mesh 编译处包裹 `ScopedThreadOp::enter(OP_CREATE_*, name)` 并启动黑匣子转储线程，但缺少顶层未处理 SEH 过滤函数。
- **修复（提交 `fee704c`）**：在 `safety::early_init_prewarm()` 注册 `SetUnhandledExceptionFilter(Some(prewarm_unhandled_exception_filter))`（默认开启，遵循 `GTA6_CRASH_LOG=0` 退出），忽略与 `pc_platform.rs` 相同的 7 个良性异常码后调用 `handle_platform_blackbox_capture(1, code, info)`（复用 `87df76d` 的 `WATCHDOG_EXITING`/`SUBMISSION_FROZEN` 守卫，无合并冲突），禁用黑匣子时回退 `minidump::capture`，最后返回 `0`（`EXCEPTION_CONTINUE_SEARCH`，纯诊断零恢复）。
- **验证**：
  - `cargo test --release -p gta6_native` 新增隔离子进程端到端单测 `safety::tests::prewarm_seh_filter_ignores_benign_and_captures_blackbox_with_shader_op`（活跃 `ScopedThreadOp::enter(OP_CREATE_CS, "billboard_nobump:CS_PrewarmSEH_UnitTest", 1)` + 合成 `0xC0000005 WRITE target=0x000000002000000c`）：确认落盘 `blackbox_exit-*-{pid}.txt` 含 `unhandled_seh_exception`、`0xc0000005`、`WRITE target=0x000000002000000c`、`CreateComputePipelineState`、`billboard_nobump:CS_PrewarmSEH_UnitTest` 与 Stage-2 `COMPLETE`，同时落盘非空 `crash-*-{pid}.dmp`；
  - RDNA2 真实 `--prewarm-pso` 日志首两行实证：`crash_log=ON (unhandled-only)`、`seh_blackbox=true`。

---

## 6. 诚实边界与合并建议

- **诚实边界**：
  1. 本机验证硬件为 RDNA2 核显 `DEV_13C0`（驱动 `32.0.21045.29003`，`U0206089.INF` 同时覆盖 `DEV_73FF` RX 6750 GRE），与用户 `32.0.21045.35002` 同源同函数但非真实独立 RX 6750 GRE 10GB 实卡；最终 RX 6750 GRE 实卡体验（含 3D 进图帧率）需随下一版本由玩家更新后复验。
  2. 本轮未做 RDNA2 核显（仅 0.47 GiB 专用显存）3D 进图帧耗时测试，3D 稳态帧耗时与画面回归仅在 RX 9070（`1440p newgame`）验证；RX 9070 全 7 路线 60 fps / 1% low 指标非本分支范围。
  3. 仅重编并验证了本分支工作区 `build/shaders.rpf` 与 `build/shaders.w32.rpf`；发版时如 `master` 同时存在其他着色器提交，需合并后统一重编双波着色器包并刷新 `assets/pc_rpf9_signatures.tsv` 及开源 `tools/shader_compiler/`（GPL-3.0 同步）。
- **合并建议**：
  - 建议监督审查后将 `347d0ce`（`opt.rs`）与 `fee704c`（`safety.rs` + `adapter.rs`）合并/cherry-pick 到 `master`（与 `87df76d` 零冲突，且 `safety.rs` 不在 `bridge_inventory_items.md` 行号清单内）；
  - `5987b25`（`assets/pc_rpf9_signatures.tsv`）仅在 `master` 无其他着色器改动时直接合入，若 `master` 亦有着色器改动则合入后重编重算签名即可；
  - 发版时需同步更新 `tools/shader_compiler/` 至公开仓（GPL-3.0），并将启动器 Step 6/8 缓存失效令牌随新 `shader_compiler.exe` 哈希自然刷新，确保 RX 6000 用户升级后自动重编 `shaders.rpf` 并重跑第 8 步预热。
