# R39 审核结论（2026-12-19）

## 1. 审核范围

- 审核提交范围：`52bfe21..HEAD`
- 实现提交：`88acf2b`
- 文档与台账提交：`05c5f78`
- 当前分支：`master`
- 审核方式：静态代码检查、已有真卡运行日志复核、验收命令复现。
- 本次审核未修改代码、未提交新提交、未启动新的真卡跑测。

## 2. 验收口径

本次目标是验证开放世界动态游戏中的功能正确性、运行稳定性和明显视觉结果，不要求动态场景逐像素一致。

因此，T3 镜面路径按以下标准判断：

1. 不再依赖 DSV/UAV 伴生桥或运行时深度回写。
2. 动态镜面场景能够正常渲染，无崩溃、设备移除或明显花屏。
3. 关键镜面反射结果可见，`magenta=0`。
4. 不把“缺少严格像素 A/B”作为否决理由。

## 3. 审核结果

| 项目 | 结论 | 证据与说明 |
|---|---|---|
| PSO 同键加载竞态 | **通过** | `pipeline.rs` 的前台、后台和 WARP 预热路径均使用 `load_lock`；`city_center_dbg67` 与 `bathroom_mirror_dbg67` 传送流均正常退出，未复现原崩溃。 |
| T3 镜面路径 | **通过** | T3 已改为原生 DSV 清除路径，跳过 Xbox UAV 预剔除；`bathroom_mirror_dbg67` 动态镜面反射可见，截图无明显异常且 `magenta=0`。见 [PROGRESS.md](<repo>/docs/native/PROGRESS.md:17) 和 [PROGRESS_2026-12-19.md](<repo>/docs/native/archive/progress/PROGRESS_2026-12-19.md:104)。 |
| T2 DXIL 核对 | **基本通过** | 原 CS 与新 PS 的单输出、坐标、采样器和 `FMax` 逻辑已有逐项核对；当前证据更适合作为审计核对记录，不是独立可重放测试。 |
| Debug 按 ID 全量统计 | **通过** | 三趟日志均有无截断汇总：`t2_scale67_dbg=15122`、`city_center_dbg67=4985`、`bathroom_mirror_dbg67=3076`。 |
| Debug 按对象命名归因 | **未通过** | [present.rs:1149](<repo>/runtime/native/src/present.rs:1149) 只匹配 `Name: '...'`，而实际消息使用 `pResource = ...:'Img_...'`。三份日志中的 `D3D12_DEBUG_BY_OBJ` 全部为 `<unnamed>`，例如 [city_center 日志:1557](<repo>/build/runs/r39_closeout/city_center_dbg67/gta6_native.log:1557)。因此对象级 T2/T3/T4/T5/T1 归因没有被证明。 |
| Inventory checker | **未通过** | 实际执行 `python -B -X utf8 tools/arch_guard/bridge_guard.py --check-inventory` 返回 `RC=1`，报告 `4B missing 191 / stale 189`，并在 [bridge_guard.py:394](<repo>/tools/arch_guard/bridge_guard.py:394) 抛出 `ValueError`。本轮只修复了格式解析，未完成条目和源码行号同步。 |

## 4. 结论

**核心游戏目标基本达成，R39 整体收尾为“部分通过”，不能标记为全部完成。**

通过部分：

- PSO 加载竞态修复在目标传送流中未再复现原崩溃。
- T3 在动态镜面场景中能够正常工作；严格像素对齐不是本次验收门槛。
- Debug 按 ID 的全量统计已经能暴露真实存量错误，而不是错误地报告全零。

未完成部分：

- Debug 按对象命名归因没有实际生效，相关对象级结论只能暂记为未证实。
- `--check-inventory` 仍然失败，台账不能视为已通过机器核对。

因此，本轮可以认可为**核心运行结果通过、诊断与台账收尾未完成**。
