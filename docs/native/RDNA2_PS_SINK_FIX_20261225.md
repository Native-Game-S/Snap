# AMD RDNA2（`32.0.21045.35002`）第 8 步 PSO 预热像素着色器 `amdxc64.dll+0xcdef1c` 空指针崩溃离线根治（`OI-020`）

> 日期：2026-12-25
> 类别：离线着色器 / 离线转换 / 测试 / 文档（零运行时跳过/黑名单/替换桥、零 per-hash 特判、零厂商运行时渲染分支、零新增桥特征标记、零画质/分辨率/RT 降级）

---

## 1. 玩家反馈与本机 1:1 复现

- **玩家反馈包**：`Feedback-20261225-114448.zip`（`doomsday 0.0.12`，Win10 19045，i5-13400F，32 GB RAM，**AMD Radeon RX 6750 GRE 10GB** `0x1002:0x73ff`，RDNA2 驱动 **`32.0.21045.35002`**）。
  - `OI-019` 修复后全部 `2,565 / 2,565` 计算着色器已 100% 通过，但进入 `[GM]` 阶段后连续 **5/5 次**在 `[GM] compiled 66000/93810...` 附近触发 `0xC0000005`（退出码 `0xC0000005`），SEH 黑匣子锁定 **`amdxc64.dll+0xcdef1c`**（`READ 0x0`，`RCX=0`，`R12=R15=0x24`）。
- **本机 1:1 精确同驱动复现**：
  - 本机 RDNA2 核显 `AMD Radeon(TM) Graphics`（`DEV_13C0`）已升至与玩家完全一致的 **`32.0.21045.35002`**（`B026884\amdxc64.dll`，`82,429,312 B`，`+0xcdef1c` 处机器码逐字节一致：`48 63 01 83 f8 33 77 14 48 ba 00 00 00 00 78 90`）。
  - 在 `build/temp/rdna2_glass_97.tsv.gz`（含全部 28 支 `BreakableGlass_AlphaPrepass_026ff189` 着色器、79 条 PSO）上经 `GTA6_DIAG_ADAPTER_DEVICE_ID=13c0` 运行 `doomsday.exe --prewarm-pso`，1:1 复现同一崩溃 `amdxc64.dll+0xcdef1c`（`blackbox_exit-20261225-123252-14648.txt`，调用栈 `#00..#09` 完全一致）。
  - 独立 SEH 探针（每进程单条 PSO，Agility SDK 621）逐一测试全部 16 支 `PS_BreakableGlass_AlphaPrepass*_026ff189_Wrapped` 像素着色器：**15/16 PASS**，**仅 1 支崩溃**：
    - **`c9813e5153d20758e25abdbeff4da54f`**（`PS_BreakableGlass_AlphaPrepass_026ff189_Wrapped`，原 `21,329 B`，2,173 行 DXIL）。
  - 反汇编 `B026884\amdxc64.dll` 确认 Mesh（`0x577c30`）与 Gfx（`0x5151c8`）管线均经 `0x52cdb0 → 0x52d08d` 编译像素着色器，解释了同 PS 配对 `VS_` / `MS_VS_` / `MSNC_VS_` 均在同一处崩溃的现象。

---

## 2. 驱动版本二进制对比与精确 IR 根因

1. **驱动回归点定位（`.29003` 通过 96,375/96,375 vs `.35002` 崩溃）**：
   - 对比本机旧版 `32.0.21045.29003`（`B026794\amdxc64.dll`, `82,423,096 B`）与新版 `32.0.21045.35002`（`B026884\amdxc64.dll`, `82,429,312 B`）PDATA 函数表，锁定唯一变更的 PS 专属 IL 优化 Pass：**`0xa0e110`（`.29003`）→ `0xa0e320`（`.35002`）**，在 `#04 0x5cf5c4` 处受 `stage == PS`（`0x5cf594: cmp edx, 1; jne`）门控，紧邻 IL→SC 降级（`0x5cf7fa → 0xd00050 → 0xd0033f → 0xcdcd76 → 0xcdd3b0 → 0xcdef1c`）之前执行。
   - 在 `0xa0e320`（入口块下沉 Pass：`0xa0e4e2` 检查 `block->id == 0`，`0xa0e5c0` 跳过 `LCA(uses) == BB 0`）中，AMD 于 **`0xa0e59c`** 将 `jne` 翻转为 `je`（受 `SCOption` 位 `0x4000000000` 门控），开启了将入口块 `BB 0` 内的 `IL_OP_MOV(INTERP)`（对应 `dx.op.loadInput.f32`）下沉至其非入口块使用点 LCA 的优化。
2. **现场内存 AMD-IL 节点转储与单指令消融实证**：
   - 在 `c9813e5153d2` 中：入口块 `BB 0` 定义 `%40 = dx.op.loadInput.f32(1, 0, 3)`（`TEXCOORD0.w`），在 `BB 0` 内 **0 次使用**；全部使用位于 `<label>:218`（`fsub`）和 `<label>:265`（`fmul` 与 `%392 = dx.op.sample.f32(%282, %391, float %368, float %40, ...)`），其 LCA 为 `<label>:176 != BB 0`。
   - 崩溃现场 `DUMP_IL=1` 打印 `RDI` 指向的 `CRASH_INST`：
     - `CRASH_INST`: `il_op=0x024`（`IL_OP_MOV` → `SC_OP_MOV_32 = 0x47c`），`wm='DwDD'`（组装紧随其后的 `NEXT1 il_op=0x053 SAMPLE` 的 `.y` 坐标，紧接写入 `.x` 的 `PREV1` / `PREV2 0x0aa select %368`）；
     - `CRASH_INST.slot[1]` → `SRC_HOP1`（`il_op=0x024, wm='wDDD'`，**`slot[0].def = 0x0` 尚未降级为 SC-IR**）→ `SRC_HOP2`（`il_op=0x12d INTERP TEXCOORD0.w, wm='DDDw'`）。
     - 因 `0xa0e320` 将 `SRC_HOP1` 下沉到遍历顺序晚于 `CRASH_INST` 的位置，`0xcdd3b0` 降级 `CRASH_INST` 时 `operand[0] = NULL`，随后在 `0xcdef1c` 执行 `movsxd rax, dword ptr [rcx]`（`RCX = 0`）触发 `0xC0000005`。
   - 20 余项消融实验矩阵进一步证实：
     - **仍崩溃 `+0xcdef1c`**：`VICTORY_SHADER_OPT=0`、`wave32`、`--simple-rt`、关闭 `localize`/`hlp`/`qrl`/`rfl`/`f16`/`a64`/`a32`/`discard`/`bufstore`、修改句柄索引/采样器、`coord0=0`、`exp12_dup_loadinput`（重复 `loadInput` 会被 `amdxc64` 前端 CSE 提回 `BB 0`）。
     - **全部通过 `hr=0x00000000`**：显式 LOD（`sampleLevel`）、`%281 nonUniformIndex=true`（关闭 WQM 隐式导数提升）、替换 `coord1`、以及严格 IEEE-754 恒等变换 **`fadd float %40, -0.0`**。

---

## 3. 通用离线修复与全包差异审计

- **离线编译器修复（[opt.rs](../../tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs#L453-L618)）**：
  - 在 `Module::optimise()` 末尾（全部 CSE / 常量折叠 / 死码消除之后）新增通用 Pass **`Module::guard_sunk_input_sample_coords()`**：
    - 仅作用于像素着色器（`self.pixel == true`）；
    - 识别定义在入口块 `BB 0` 且在 `BB 0` 内 **0 次使用** 的 `dx.op.loadInput.f32`（`opcode 4`）；
    - 对任意非入口块（`b != 0`）中资源句柄为一致（非 `nonUniformIndex`）的隐式导数纹理操作（`sample.f32` [60]、`sampleBias.f32` [61]、`sampleCmp.f32` [64]、`calculateLOD.f32` [81]），若其任一坐标参数直接引用上述 `BB 0` `loadInput.f32`，则在该指令前插入按 `(block, coord_id)` 去重的严格 IEEE-754 `BinStrict(Bin::Add, coord, f32(-0.0))`（`fadd float %coord, -0.000000e+00`，无任何 fast-math 标志）并替换为新 SSA 值。
  - **数值与性能特性**：`x + (-0.0)` 在 IEEE-754 下对全部有限浮点数、`+0.0`、`-0.0`、`±Inf`、`qNaN` 均**逐比特恒等**；无需 `nonUniformIndex = true`（零 waterfall 循环开销），且仅在满足上述精确结构的 PS 采样坐标上插入少量 1 周期 VALU 指令（以 `c9813e5153d2` 为例：2,173 行 DXIL 仅增 5 条指令、`+36 B`）。
  - 新增单元测试 [`guard_sunk_input_sample_coords_decouples_non_entry_only_ps_inputs`](../../tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs#L7702)。
- **双波全量离线重编、`dxil.dll` 校验与差异审计**：
  - **Wave64**：`25,905 / 25,905 (100.00%)`，`TranslateErr = 0, ValidateErr = 0`（`96.63 s`）；相对修复前 `0.0.12` 包仅 **`3,359 / 25,905 (12.97%)`** 变更且 **100% 为 `PS`**（`VS = 0, MS = 0, CS = 0, GS = 0`），字节增量 `min=+4 B, p50=+24 B, p95=+152 B, max=+248 B, sum=+134,004 B (+130.9 KiB)`，`c9813e5153d2` `+36 B`。
  - **Wave32**：`25,905 / 25,905 (100.00%)`，`TranslateErr = 0, ValidateErr = 0`（`100.36 s`）；变更 **`3,359 / 25,905 (12.97%)`**，100% 为 `PS`（`sum=+133,324 B`），`c9813e5153d2` `+36 B`；`--audit-wave32` `CS audited: 2,682 (errors: 0)`。
  - **烘焙、签名与重链接**：
    - `assets/shaders.rpf`（Wave64，`654.12 MiB`，SHA-256 `20442A6D...8C1F`，TOC 签名 `781d3f6c...4d67`）：`VerifyShaders OK`；
    - `assets/shaders.w32.rpf`（Wave32，`666.04 MiB`，SHA-256 `2B9201E2...D039`，TOC 签名 `bb3cfc7e...7c8f`）：`VerifyShaders OK`；
    - `assets/pc_rpf9_signatures.tsv` 仅更新 `shaders.rpf` / `shaders.w32.rpf` 2 条；`pe_relinker` 2-pass 逐字节一致（`A8B35A97...DC57`，内嵌 `Sh#1 22548B` & `Sh#2 9386B`）；
    - `tools/shader_compiler/NOTICE` 依 GPL-3.0 §5(a) 补记本显著修改。

---

## 4. 全量门禁验证结果（均经 `<gpu-queue>/queue.ps1 -Owner main`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST `gpu_healthcheck 100` `0.02 ms PASS`）

1. **定点 A/B 验证（`test_glass_ps.exe`，`c9813e5153d2`）**：
   - RDNA2 `0x13C0`（`32.0.21045.35002`）：修复前 `CRASH 0xc0000005 amdxc64.dll+0xcdef1c` → 修复后 **`PASS hr=0x00000000`**；
   - RX 9070 `0x7550`（`32.0.32031.5009`）：修复后 **`PASS hr=0x00000000`**。
2. **本机 RDNA2（`0x13C0`，同款驱动 `32.0.21045.35002`）真实 Step 8 全量 PSO 预热**：
   - `doomsday.exe --prewarm-pso --fresh --wave 64 --threads 12`（完整 `gfx_pso_manifest.tsv.gz`）：
   - **`PREWARM v6 DONE in 177.5s`（`ExitCode = 0`）**：**`CS = 2,565 / 2,565`、`GM = 93,810 / 93,810`（`mesh = 23,458, gfx = 70,352`），合计 `96,375 / 96,375 (100.00%)`，`store_ok = 96,375`，`load_err = 0`，`failed = 0`，`crashes = 0`**；
   - 驱动缓存实编增量 `DxcCache +1,025.50 MiB`，热重读 `cs=985/985, gm=1112/1112, miss=0, ge20ms=0 (204.4 ms)`，自检 **`PREWARM_SELFCHECK_VERDICT = PASS_FAST`（`60/60 hits, 0 miss, 0 >=20ms, 3.6 ms`）**，`remaining_device_refs = 0`。
3. **RX 9070（`0x7550`，`32.0.32031.5009`）增量预热与 1440p 1:1 3D 验收**：
   - 增量 `--prewarm-pso --wave 64 --threads 12`（`build/pso_cache_w64_v6.bin`, `15.99 MiB`）：`74.9 s`，**`CS hit=2565/new=0, GM hit=77833/new=15977 (mesh=9075, gfx=6902)`，`failed = 0`，`PASS_FAST (60/60)`**，`remaining_device_refs = 0`；
   - 1440p 1:1 3D `newgame`（`build/runs/20261225_oi020_verify/newgame_oi020_prof/`，`PROF=1`，`t_anc = 6.0..36.0 s` 30 s 稳态窗口 `1,914` 帧）：均值 **`15.67 ms/f (63.82 fps)`**（`1% low = 27.50 ms`），运行时搬运全 `0`（`upring = 0.0 B/f`、`CopyBufferRegion = 0.0 B/f`、`reup = 0.00/f`、`dyncbv = 0.00/f`、`New Descriptors = 4,742.28/f [persistent=50.13, big0_transient=4,692.15]`），`cold_compile = 0`，`load_miss = 0`，`d3d12_errors = 0`；
   - 固定回归帧 `"是为了我妈才偷的"`（`out_f28365_t51.0s.png`, `2560x1440`）：**`magenta = 0`**，对比修复前 `s4` 基线 **`MAE = 1.14/255, PSNR = 41.54 dB`**，目检无任何画质异常。
4. **Wave32 WARP 75s Debug Layer + GBV 门禁**：
   - 挂载重编 `shaders.w32.rpf`（`shaders=shaders.rpf(G6PR,w32)`），`ExitCode = 0`，推进至 `Frame #5640`（`draws=48,678, dispatches=5,238`），**`D3D12_DEBUG_SUMMARY: total=0, distinct_ids=0, warp_id622_wave32_gt4=0`**，**`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`**。
5. **单元测试与架构守卫**：
   - `gfx10_dxil`：`emit::bitcode 46/46 PASS` + `wave32_equiv 5/5 PASS`（合计 **`51/51 PASS`**）；
   - `bridge_guard.py --report --check-inventory`：`exit 0`，`runtime/ = 123,514` 行（`minidump=183, native=98,373, platform=24,958`），桥特征标记 **`5`**（`DepthUavBlitter: 5`，0 新增），`4B=360 / 5B=1399`，`R2=2`。

---

## 5. 诚实边界

- 本轮本机验证所用硬件为同源 RDNA2 核显 `DEV_13C0`，运行与玩家 `RX 6750 GRE 10GB`（`DEV_73FF`）**完全同版本逐字节一致的 `32.0.21045.35002`（`B026884\amdxc64.dll`）** 驱动并跑通全部 `96,375 / 96,375` PSO；因玩家 `rdna2` 机器 Tailscale `sshd` 未开启监听未能直连实卡，最终 `RX 6750 GRE` 实卡闭环待下一版本发布后由玩家复验确认。
