# 车漆/前挡风遮阳伞光追反射闪烁：复现条件、诚实核查与原生修复收口（2026-12-29）

> **关联证据**：玩家反馈包 `Feedback-20261229-003607.zip`、录屏 `屏幕录制 2026-12-29 002013.mp4`、玩家红框定格截图。  
> **状态**：**已原生修复 4 项实锤代码缺陷（A1–A4）与同批次 3 项 GI3 水面/双释放/4K 缺陷（B1–B3）**，仅本地提交，**未发版、未推 GitHub**；玩家实录中的特定遮阳伞扇区穿透闪烁在本机 RX 9070 未能复现（如实留档），交付下述精确复现步骤与单行传送预设供玩家/跨卡复测。

---

## 1. 精确复现点位与单行传送预设（`teleport.txt` / `GTA6_TELEPORT`）

### 单行预设（可直接写入 `teleport.txt` 或赋给环境变量 `GTA6_TELEPORT`）

```text
@raw:vb_newview_car:1974.4:655.1:3.0:135.0:-32.0:1:11_00:58:135.0
```

- **位置**：Vice Beach 海滨 **NEW VIEW HOTEL（Ocean View 酒店）** 门口外侧停车带 **2 号车位**（超跑中心坐标约 `(1971.5, 655.6)`）。
- **为何预设出生在 `(1974.4, 655.1, 3.0)` 而非直接落在 `(1971.5, 655.6)`**：
  - 实测直接把主角传送进车位中心会把 RAGE 停车位刷出的超跑顶掉/驱逐（导致无车可看）；
  - 落在车位东南侧约 `2.9 m` 处的 `(1974.4, 655.1, 3.0)`（朝向 `135°`、俯角 `-32°`、时间 `11:00`、天气 `58`）可稳定保留 1 号/2 号两个车位上的停放超跑（如 Tempesta），再向前缓步靠近至驾驶侧引擎盖/A 柱旁（自动化脚本：`^0.8:LSU:1000,^2.2:RX=-0.12:500`）即可获得与玩家录屏一致的俯拍构图。

### 完整复现依赖条件

| 维度 | 复现所需条件 | 之前几条对照点为何不闪 |
|---|---|---|
| **场景与车辆** | NEW VIEW HOTEL 门口 2 号车位停放超跑（带高光清漆引擎盖 + 大倾角前挡风玻璃） | 玩家上传的 2 个 F9 标记位于 Keys（无该酒店/巨型伞）；早期直落车位点把车顶没了 |
| **头顶遮挡物** | 酒店露台边缘 8 骨巨型枣红户外遮阳伞（`levels.g6rg` 几何体 `g2_2212130`，覆盖车位上方 `z = 2.67..3.39 m`）+ 后方 4 棵摇曳棕榈树 | 非伞下车位或远处街道无伞布几何体落入主反射镜面角 |
| **镜头角度与距离** | 站立于车头左侧 ~`1.5–2.5 m`，俯角 `-32°` 至 `-38°` 向下看引擎盖与前挡风玻璃，使镜面反射射线正好仰射穿过头顶伞布指向后方绿棕榈叶与亮空 | 平视或仰拍时镜面反射射向街面/楼体，不穿过头顶伞布 |
| **天气与时段** | 晴天/薄云（weather `58`），白天强光 `11:00` / `13:45` / `16:30`（伞下暗影与伞后蓝天白云/棕榈叶形成强对比） | 阴暗或夜间时反射反差过低，穿透不易肉眼察觉 |
| **画质与帧生成档位** | Ultra 光追全开（`0x4a8_gi=2`, `0x4c4_refl=3`, `0x4bc_mirror=3`, `0x4f4_alphaTr=3`, `0x4f8_bvh=3`, `0x588_rtDir=1`, `0x58c_rtLoc=1`, `0x591_rtDyn=1`, `0x5dc_vehHd=4`），玩家侧开启 `FSR4 100% + FG4 x2` | 默认 Series X 档反射与 `alpha_transmission` 精度不同；且默认不开 `FG4 x2` |

### 玩家手测验证步骤

1. 在启动目录写入上述单行至 `teleport.txt`（或启动前执行 `$env:GTA6_TELEPORT = '@raw:vb_newview_car:1974.4:655.1:3.0:135.0:-32.0:1:11_00:58:135.0'`）。
2. 按原画质设置（Ultra 光追、`reflection_quality=3`、`alpha_transmission=3`、`bvh_quality=3`，分别测 `FG4 OFF` 与 `FG4 x2`）进游戏落位。
3. 走到 2 号车位超跑左前翼子板/车门旁，向下俯视引擎盖与前挡风玻璃（确认能看到头顶枣红遮阳伞与棕榈叶倒影），静止观察 10–15 秒并缓慢左右微调镜头。
4. **预期画面**：车头引擎盖金属漆（`VEH_FLAKES_ON`）高光与前挡风玻璃倒影中的遮阳伞伞布保持连续实心，不出现伞骨间扇区突然穿透露白/露绿、不出现闪块或车漆边缘噪点。若仍能复现，按 `F9` 直接保存含录像+无损帧+遥测的反馈包回传。

---

## 2. 本机 RX 9070 诚实核查结果与 `g2_2212130` 几何实证

1. **逐批特写与帧间差分核查（诚实结论：本机 RX 9070 未复现玩家视频中的扇区穿透闪烁）**：
   - `build/runs/20261229_umbrella_rt/vb_repro_11_car_closeup`（11 帧俯拍特写）：挡风玻璃/引擎盖区域 `0` 扇区穿透闪烁；退场 `t=76.84 s` 撞到既有 `pc_bink.rs:297` 退出竞态（已由本次 Fix A4 修复）。
   - `build/runs/20261229_umbrella_rt/vb_repro_14_exact_match`（17 帧，严格对齐玩家红框机位与 8 项 Ultra 覆写）：风挡核心区域 `box=(1780,265,2240,440)` `max_diff=18, p999=5.0, mean=0.88`（仅正常动态光影与棕榈微动，**无**玩家视频中沿伞骨边界跳亮 `+19..+33 RGB` 的扇区消失）。
   - `build/runs/20261229_umbrella_rt/vb_repro_15_exact_flicker`（38 帧）、`vb_repro_16_walkup`（30 帧，`16:30` 走近）、`vb_repro_17_fg4_morning`（28 帧，`11:00` + `GTA6_FG_MODE=fsr3_fg` + `GTA6_FG_CAP_INTERP=1` 含真实插帧抓拍）：均未复现伞布扇区穿透闪烁。
   - **修复后对照** `build/runs/20261229/carpaint_newview_after`（3 帧，`reflection_quality=3, bvh_quality=3`）：停放的两辆超跑（蓝紫超跑 + 紫红 Tempesta）引擎盖金属漆与前挡风玻璃倒影干净锐利，`exact_magenta = 0`，`d3d12_errors = 0`，日志实测 `dyn_upd=92,994` → **`dyn_upd_meta=(upd=41,937 same=51,057)`**（45.1% 动态更新实际更换了 VB/IB 并即时刷新了 `t243`），`StaticBlasLru rebind=82` 全部走修复后的 `compact_geom_ib_and_stride`。
2. **为何严禁通过 `CULL_DISABLE` 强改遮阳伞光追反面剔除**：
   - 离线解析 `assets/pc_rt_geom/levels.g6rg` 证实巨型遮阳伞伞布 RT 网格 `g2_2212130`（`verts=1,402, tris=1,508`）由 **完全共面的正反双层三角形**构成：`nz > 0` 共 `754` 面（面积 `30.318`）、`nz < 0` 共 `754` 面（面积 `30.318`），`min_dxy_max = 0.00000`、`dz = [0.00000..0.00000]`（LOD0 `g2212127` 同为 `1,576 + 1,576` 零间距共面）。
   - A/B 验证 `vb_ab_01_cull_disable` 实测强行关闭反面剔除会使共面双层三角在光线求交时发生 Z-fighting，边缘像素帧间最大跳变由 `max_diff = 118 (p999 = 59.0)` 恶化至 `max_diff = 160 (p999 = 89.4)`；相关临时诊断变量 `GTA6_DIAG_DXR_BOX` / `GTA6_DIAG_FORCE_CULL_DISABLE` 已彻底删除，绝不合入伪修复。

---

## 3. 本轮已原生修复并验证的 7 项缺陷（Part A + Part B）

| 编号 | 类别 | 文件 | 修复内容与验证证据 |
|---|---|---|---|
| **A1** | 原生后端 | `runtime/native/src/dxr.rs` | `gta6_native_cl_build_rtas` 在动态 BLAS `PERFORM_UPDATE`（`Flags & 0x20 != 0`）同步刷新 `t243` `BlasGeomMeta`（含 `blas_meta_block_matches` 零分配不变快路径 + 16 帧宽限回收 `retire_blas_meta_block` + `dyn_upd_meta=(upd=... same=...)` 计数 + 单测）。真卡实证 `33.0%–45.1%` 动态更新实际发生地址变更（`gi3_water_after`: `61,493/186,409`；`carpaint_newview_after`: `41,937/92,994`）。 |
| **A2** | 原生后端 | `runtime/native/src/dxr.rs` | 新增共享 `compact_geom_ib_and_stride(cg, b0)` 同步修复 `write_blas_geom_meta_from_compact` 与 `compute_static_blas_key_from_compact`：`b0 & 4` 绕序翻转时正确叠加 `swap_delta = *(cg + 0x04)` 到 `ib_va` 并保持干净 `stride = *(cg + 0x1a) & 0x7fff`（移除陈旧 bit-15 `0x8000` 污染），附单测。 |
| **A3** | 离线着色器编译器 | `tools/shader_compiler/gfx10_dxil/src/{structure.rs, emit/lower.rs, emit/wave32_audit.rs}` | 新增 `Atom::Helper`（跟踪 `entry_exec` / `no_helpers` / `saw_wqm`），修复 WQM 后 `s_andn2(a, entry_exec)` / `s_andn1(entry_exec, c)` 被折为常量 `0` 的缺陷，PS 正确发射 SM 6.6 `dx.op.isHelperLane.i1`（opcode `221`），附 `wqm_andn2_entry_exec_yields_helper_atom` 单测。Wave64/Wave32 双波 `25,905/25,905`（`ValidateErr=0`），`1,123` 支 PS（含 `VEH_FLAKES_ON` `0062cd15e7be88bd41d59ea0cccdd2a9`）恢复发射 `isHelperLane.i1`。 |
| **A4** | 平台服务 / 原生后端 | `runtime/native/src/image.rs`, `runtime/platform/src/{pc_platform.rs, pc_bink.rs}` | 区分进程停机提交冻结（`status == 2`）与运行期真正上传失败（`status == 0`），彻底闭环既有 `pc_bink.rs:297` 退场竞态 panic，同时保留运行期真错 `assert_eq!(status, 1)`。本轮 7/7 RX 9070 + WARP 75 s 均 `ExitCode=0`。 |
| **B1+B3** | EXE 改写 + 离线着色器 | `tools/pe_relinker/src/gi3_fullres_sr_patches.rs`, `tools/shader_compiler/src/main.rs` | 构建期桩 `WaterTemporalResolveFullRes`（`0x004d_75e5`）在 `!is_sr_half_res()` 时将 Layer 2（Water）分流至 RAGE 原生 1:1 `eax=0x0f`（`CS_TemporalResolve1_Water`, `cdbeec94`，已具 LDS 12×12 且在随包热集），`gi=0..2` 位级不变且不动全局 `0x06b4df58`；同步将 `cdbeec94` 加入 `BUILTIN_FOLD_1D_X4_KEYS`（38→39）配对 `0x004d_78cf` Mode A 折叠，一并兜底 4K `gi=3` 水面 `>65,535` 越界。`gi3_water_before` → `gi3_water_after` 实拍证实全分辨率水面倒影完全恢复。 |
| **B2** | EXE 改写 | `tools/pe_relinker/src/gi3_fullres_sr_patches.rs` | 构建期桩 `SrDestroyAliasGuard`（`0x0358_d4a6`）拦截 `0x0358_D170` 销毁中 `gi=3` 共享槽（`0x0876e660==0x0876e6a0` / `0x0876e640==0x0876e680`）双释放。RX 9070 `gi3_destroy_clean_4x` 连续 4 次 `gi=3↔2` `RequestDeviceReset -> ApplyPendingSettings` 全部 `synced cleanly, ExitCode=0`。 |
| **B4（观察）** | 实机抽查 | `build/runs/20261229/gi3_mirror_spot/captures/out_f24771_t22.8s.png` | `bathroom_mirror` 在 `gi=3` 下实拍左侧入画镜面反射自然干净、**未见发粉/发蓝**（注：该机位仅左侧约 1/3 镜面入画，后续可补正对全镜特写），暂不动 `ULTRA_ROW + 0xF0`。 |

---

## 4. 待分配真卡/远端复验清单（本次不占用远端，列清等待排期）

1. **远端 NVIDIA RTX 4060 Ti (`nvgpu`, Wave32)**：
   - `lanto_shore` 在 `gi=3` 下修前/修后水面反射截图对照（验证 Wave32 `cdbeec94` 折叠 + `WaterTemporalResolveFullRes`）；
   - `city_1209` / `city_center` 30 s 稳态（默认 Series X 与 `gi=3`）及 Clean Wave32 Step 8 预热检查；
   - `gi3_destroy_clean_4x` 跨厂 `0x0358_D170` 重置冒烟。
2. **远端 AMD RDNA2**：
   - `lanto_shore` `gi=3` 水面反射截图对照 + `city_1209` 30 s 不回归（Wave64 / Wave32）；
   - NEW VIEW HOTEL 上述单行预设 Ultra 光追实拍（核查 RDNA2 硬件 BVH 求交是否与玩家 RX 9070 XT 差异表现）。
3. **本机 RX 9070 后续可选补测**：
   - **4K（3840×2160）`lanto_shore` `gi=3` 满屏水体**：实测 `cdbeec94` `BUILTIN_FOLD_1D_X4_KEYS` 2D 折叠在 4K 满屏水下零越界、零 D3D12 错；
   - **无桌面争用 `city_center` / `city_1209` `gi=3` 30 s 稳态**：本次 `city_center_gi3_30s` 遭遇宿主机 DXGI 预算 4 次 `15.4 → 11.5 GiB` 波动；
   - **室内镜面正对全镜特写（`gi=3`）**：正对整面浴室镜/试衣镜复核 `ULTRA_ROW + 0xF0` 探针图集是否存在发粉/发蓝；
   - **玩家反馈包原机复测**：待后续发版后由回报玩家按第 1 节预设在 RX 9070 XT + Ultra + FG4 x2 下确认遮阳伞倒影是否消除。
