# `shader_verify` 批量验证、失败隔离与热点等价验证接口说明

- **工具版本**：`shader_verify/0.3.0-verify`
- **报告 Schema 版本**：`schema_version = 3`
- **分支与基线**：独立工作树 `<workspace>` 分支 `perf/hlsl-verify`，基于 `a7628c1`（`shader_verify/0.2.0-batch`）增量演进；100% 向后兼容 `0.2.0-batch` 既有单发与批量 CLI，旧 `0.2.0-batch` 汇总在 `--rerun-failed-from` 时会自动触发 `stale_tool_version` / `stale_schema_version` 失效重跑。
- **核心设计原则**：
  - 严守 §7.4 全部精度门禁，**绝不放宽比较标准**；
  - 严格区分三类证据：**① 离线静态/契约检查**、**② 严格行为等价比对**（仅完整重放且全靶点达标时为 `PASS`）、**③ 实机整帧 A/B**（工具覆盖唯一数不等同于 FPS 提升）；
  - **绝不把未执行、缺输入（含 `b690`/`ee48` 缺 `pool0`、缺 `dsv`/`so_input`/meshlet 池）、未支持阶段/能力或无设备延后项标为 `PASS`**；
  - 同批内逐项完全隔离：任何单项缺失、DXBC 损坏、签名错配或运行时错误只记录该项状态，不中断同批其余项，已通过项报告不丢失；
  - 全量输入 BLAKE3 指纹（含 `uav_cross_perm`、`dsv_post`、`dsv_write`、`so_*`）守卫 `--rerun-failed-from`。

---

## 1. 适用范围、能力探测与解锁口径

消费方（含并行 03 / 04 / 05 与上层编排器）可通过只读纯 CPU 命令探测工具版本、支持阶段、离线比对器与退出码表（永不初始化 D3D12/WARP）：

```powershell
shader_verify.exe --print-tool-info
```

输出（单行 JSON，退出码 `0`）：

```json
{"tool_version":"shader_verify/0.3.0-verify","schema_version":3,"supported_replay_stages":["CS","PS(>=1 RTV)","PS(0 RTV: DSV-only/UAV-only)","VS(Stream-Out)","GS(Stream-Out)"],"offline_contract_and_fixture_verifiers":["cross_uav_indirect_perm","selective_pool0_receiver","stream_out_readback","mesh_shader_contract_and_fixture","ms_replay_plan_boundary"],"unsupported_replay_stages":["MS(live DispatchMesh)","HS","DS","AS"],"exit_codes":{"all_pass":0,"fail":1,"missing_input":2,"unsupported":3,"pending_compare":4}}
```

### 1.1 分阶段能力矩阵（`0.3.0-verify`）

| 阶段 / 类型 | `0.1.3b` 对应唯一数 | 离线静态/契约检查（纯 CPU） | D3D12 重放接线状态 | 独立离线夹具验证器 | 未支持/缺输入分类 |
|---|---:|---|---|---|---|
| `CS`（波无关 & 跨 UAV 间接置换 `b690`/`ee48`） | 含 `b690`/`ee48` 等 L1 CS | 支持（DXBC/PSV0/SFI0/快照边界 + `require_pool0` 门禁） | WARP & HW 均已接线（`b690`/`ee48` `Wave64` 需 HW + 补采 `pool0`） | `--verify-cross-uav` (`G6CROSSUAV1`) | 缺 `pool0` → `MISSING_INPUT` (`missing_pool0_bindless_atlas`)；错绑/越界/重复/悬空 → `FAIL` |
| `CS`（`PSV0 WaveSize > 4`） | — | 支持 | HW 支持；WARP 仅在候选波无关 + `--oracle-live-post` 时支持 | — | `UNSUPPORTED_CAPABILITY` (`warp_wavesize_unsupported`, `needs_hw=true`) |
| `CS`（`SFI0 Raytracing_Tier_1_1`） | — | 支持 | 暂不支持离线 TLAS 重放 | — | `UNSUPPORTED_CAPABILITY` (`rayquery_tlas_replay_unsupported`, `needs_hw=true`) |
| `PS`（`>=1 SV_Target`） | 既有覆盖 | 支持（含紧打包 `ISG1`/`OSG1` + `VS/GS.OSG1 -> PS.ISG1` + `isg1_layout` 导出） | WARP & HW 均已接线 | — | 缺快照 → `MISSING_INPUT`；签名漂移 → `FAIL` |
| `PS`（`0 SV_Target`：`DSV-only` / `UAV-only` / `DSV+UAV`） | **`312` 唯一**（`108` `SV_Depth*` + `204` `UAV`/固定深度，`1,601` 原始；含 `PS_copyDepth`、`PS_CascadeShadows_fade`、`PS_VoxelizeVisiblity`） | **已支持**（`ps_output_mode`、`dsv_depth_eval_format`、`resolve_zero_rtv_ps_mode`） | **代码已接线**（`replay_graphics` 0-RTV + `DSV_OUTPUT_KEY` 平面 0 + GFX UAV 回读；待 WARP/真卡实跑验证） | — | 缺快照/缺 DSV/缺输出 → `MISSING_INPUT`（`needs_hw=false`）；无设备 → `PENDING_COMPARE` |
| `VS`（独立验证，共享 Stream-Out） | **`1,209` 唯一**（`2,236` 原始，100% `Wave=0`） | **已支持**（`StreamOutContract::from_osg1` + 非连续掩码拆分 + `so_layout` 导出） | **代码已接线**（`replay_stream_out` `SOSetTargets` + `D3D12_SO_NO_RASTERIZED_STREAM` + `SO_OUTPUT_KEY`；待 WARP 实跑验证） | `--verify-stream-out` (`G6STREAMOUT1`) | 缺快照 → `MISSING_INPUT`（`needs_hw=false`）；`OSG1` 漂移/整数或浮点超差/尾部篡改 → `FAIL` |
| `GS`（共享 Stream-Out，含 `GS_VoxelizeGeneric`） | **`8` 唯一**（`200` 原始，含 `3` 唯一 `GS_VoxelizeGeneric` / `195` 键，100% `Wave=0`） | **已支持**（`OSG1` 契约 + `PSV0` `GsStaticInfo` 拓扑/最大顶点数 + `VS.OSG1 -> GS.ISG1` 联结） | **代码已接线**（与 `VS` 共用 `replay_stream_out`；待 WARP 实跑验证） | `--verify-stream-out` (`G6STREAMOUT1`) | 缺快照/缺上游 VS → `MISSING_INPUT`（`needs_hw=false`）；`PSV0`/`OSG1`/`VS->GS` 漂移 → `FAIL` |
| `MS`（Mesh Shader，含植被 `GBuffer 3RTV`） | **`4,747` 唯一**（`9,282` 原始；100% `payload=0` 无 AS、`Wave=0`、`topo=triangle`） | **已支持**（`PSVRuntimeInfo2` + `OSG1` + `PSG1` + `--ps-dxil` `MS->PS` 联结 + `ms_info` JSON 导出 + 能力分流） | **实机/WARP `DispatchMesh` 重放待后续接入**（诚实标 `UNSUPPORTED_STAGE`，绝不标 `PASS`） | `--verify-mesh-fixture` (`G6MESHFIX1` / `G6MS`，含植被叶卡夹具) | 契约/`MS->PS` 漂移 → `FAIL`；AS payload → `ms_as_payload_replay_unsupported`；无 AS 独立 MS → `ms_dispatch_mesh_unsupported` (`contract_ready=true`, `needs_hw=false`)；缺 meshlet 池 → `MISSING_INPUT` |
| `HS` / `DS` / `AS` | — | 支持基础 DXBC 解析 | 未接入 | — | `UNSUPPORTED_STAGE` (`stage_replay_unsupported`, `needs_hw=false`) |

> **诚实说明**：`0-RTV PS` 与 `VS`/`GS` Stream-Out 的 `replay.rs` D3D12 代码已完成编译接线且纯 CPU 契约/回读单测全部通过，但受本轮“零 GPU / 零 WARP”硬纪律约束尚未实际调用 D3D12 设备运行（`UNRUN_PENDING_DEVICE`）；需在后续 WARP 验证单通过 `d3d12_errors = 0` 后再投入生产候选等价验收。

---

## 2. CLI 参数总览（`0.2.0-batch` 全兼容 + `0.3.0-verify` 新增）

### 2.1 既有单发与批量参数（100% 保持原语义）

`--snapshot`、`--oracle-pak`、`--oracle-dxil`、`--src-pak`、`--candidate-dxil`、`--vs-dxil`、`--key`、`--backend warp|hw|none`、`--preflight-only`、`--allow-no-device-defer`、`--batch`、`--batch-out`、`--report-dir`、`--rerun-failed-from`、`--adapter-substr`、`--adapter-device-id`、`--oracle-live-post`、`--out-dir`、`--json-out`、`--d3d12-debug`、`--unordered-u32`、`--uav-unordered`、`--uav-format`、`--dump-top-diffs`、`--bench-iters`、`--gfx-depth-func`、`--self-test-barriers`、`--print-tool-info`。

### 2.2 `0.3.0-verify` 新增参数

| 参数 | 说明 |
|---|---|
| `--uav-cross-perm <SPEC>` | 声明跨 UAV 间接索引置换联合比对规则（可重复传参，同步支持批量 TSV 列 `uav_cross_perm`）。语法：`[name=<N>,]idx=uav<I>\|slot:<S>,id_base=<B>,cnt=uav<C>+<off>\|slot:<S>+<off>\|none[,sentinel=<U>],payload=<uav\|slot>:<atlas2d:WxH\|stride:B[:off=O][:fmt=F]>,...[,require_pool0=1][,pool0_profile=shadowmask_b690][,require_pool0_slots=<S1[:tex2d\|:tex2darray]>+...][,strict_pool0=1][,require_slot=<S>[:dim]][,check_tail=0\|1]` |
| `--verify-cross-uav <MANIFEST>` | 独立纯 CPU 跨 UAV 间接索引置换比对入口（`G6CROSSUAV1` 清单），支持 `--json-out` 与 `--dump-top-diffs`，退出码 `0=PASS / 1=FAIL / 2=MISSING_INPUT` |
| `--verify-stream-out <MANIFEST>` | 独立纯 CPU `VS`/`GS` Stream-Out 回读比对入口（`G6STREAMOUT1` 清单），直接从 `oracle_dxil` + `candidate_dxil` `OSG1` 推导契约并比对 `oracle_so_bin` / `candidate_so_bin`，退出码 `0/1/2` |
| `--verify-mesh-fixture <MANIFEST>` | 独立纯 CPU Mesh Shader meshlet 输出比对入口（`G6MESHFIX1` 清单 + `G6MS` 二进制线格式），支持从 `oracle_dxil` + `candidate_dxil`（+ 可选 `ps_dxil`）推导契约或声明纯洁净室 `vattr=`/`pattr=`，退出码 `0/1/2` |
| `--plan-ms-replay <MANIFEST>` | 独立纯 CPU `MS + PS`（无 AS）重放输入边界校验与 D3D12 `MeshPsoStream`/`DispatchMesh` 命令规划器（`G6MSPLAN1`，复用现有 `G6CAP1` 原语字段，不臆造生产 MS 捕获格式）；错例返回 `1=FAIL / 2=MISSING_INPUT`，合法离线边界诚实返回 `3=UNSUPPORTED_STAGE (ms_dispatch_mesh_unexecuted, overall_pass=false)`，绝不标 `PASS` |
| `--ps-dxil <DXIL>` | 可选下游 Pixel Shader DXIL（单发 CLI 与批量 TSV 列 `ps_dxil` 均支持），在 `MS` 离线预检期校验 `MS.OSG1/PSG1 -> PS.ISG1` 紧打包联结 |

---

## 3. 快照清单元数据增量（`G6CAP1` 向后兼容扩展）

### 3.1 `0-RTV PS` DSV 扩展（8 列原格式 100% 兼容）

```text
# 原 8 列（默认按 PS OSG1 是否声明 SV_Depth* 自动判断是否为写靶点）：
dsv=<view_fmt>,<res_fmt>,<w>,<h>,<flags>,<row_pitch>,<mip_levels>,<pre_file>

# 扩展 9~10 列（可选追加 dsv_post 与显式 dsv_write=0|1，固定管线深度如 PS_CascadeShadows_fade 置 1）：
dsv=39,40,1920,1080,0,7680,1,dsv_pre.bin,dsv_post.bin,1
# 或顶层键：
dsv_write=1
```

### 3.2 `VS` / `GS` 共享 Stream-Out 快照格式

```text
# G6CAP1
key=<32hex>
name=GS_VoxelizeGeneric
wave=64
dispatch_kind=gs_so         # vs_so（独立 VS）或 gs_so（GS + 上游 VS）
vs_key=<32hex>              # gs_so 时必填（或 CLI 传 --vs-dxil）
so_vertex_count=3           # 输入顶点数（>0）
so_topology=4               # D3D_PRIMITIVE_TOPOLOGY（4=TRIANGLELIST 等）
so_input_vb_file=vb.bin     # 可选 IA 顶点缓冲（若使用 IA 顶点属性输入）
so_input_stride=32          # 提供 so_input_vb_file 时必填（>0）
so_max_output_bytes=65536   # SO 输出缓冲上限（>=16 B）
so_stream=0                 # 目标 Stream-Out 流号（默认 0）
so_post_file=so_post.bin    # 可选，仅 --oracle-live-post 时使用
root_words=...
root_srv_slots=...
```

---

## 4. 下游并行轨道最小接入命令（03 / 04 / 05）

### 4.1 并行 03（热点 CS：`b690`/`ee48` 跨 UAV 间接索引置换）

```powershell
# 1) 真实/候选 b690 快照预检或真卡重放（缺 pool0 必拦 MISSING_INPUT exit 2，绝不 PASS）
shader_verify.exe --snapshot <snap_dir> --oracle-pak <oracle.pak> --src-pak <cand.pak> `
  --key b690dcdb564a9e2589e317b5f33c6962 --backend hw --adapter-device-id 7550 `
  --uav-unordered "uav1=u32x3@cnt:uav0+16" --uav-unordered "uav2=u32x2@cnt:uav0+20" `
  --uav-cross-perm "name=b690,idx=uav5,id_base=256,cnt=uav0+0,payload=uav3:atlas2d:4x8,payload=uav4:atlas2d:4x8,require_pool0=1" `
  --json-out out/b690_report.json --dump-top-diffs 8

# 2) 独立离线跨 UAV 夹具验证（纯 CPU，零 GPU）
shader_verify.exe --verify-cross-uav <cross_uav_manifest.txt> --json-out out/cross_uav.json --dump-top-diffs 8
```

### 4.2 并行 04（`0-RTV PS` + `VS`/`GS` Stream-Out）

```powershell
# 1) 0-RTV PS 离线预检（查看 ps_output_mode 与 DSV/UAV 靶点解析）
shader_verify.exe --oracle-pak <oracle.pak> --key <32hex> --candidate-dxil <cand_ps.dxil> `
  --snapshot <gfx_0rtv_snap> --backend warp --preflight-only --json-out out/ps0_pre.json

# 2) VS / GS 共享 Stream-Out 离线预检（自动推导 preflight.so_layout 并校验 OSG1 / GS PSV0 / VS->GS 联结）
shader_verify.exe --oracle-pak <oracle.pak> --key <gs_32hex> --candidate-dxil <cand_gs.dxil> `
  --vs-dxil <upstream_vs.dxil> --snapshot <gs_so_snap> --backend warp --preflight-only --json-out out/gs_pre.json

# 3) 独立离线 Stream-Out 回读比对（纯 CPU，零 GPU）
shader_verify.exe --verify-stream-out <stream_out_manifest.txt> --json-out out/so_eval.json --dump-top-diffs 8
```

### 4.3 并行 05（Mesh Shader `MS` 契约、`MS->PS` 联结与植被 meshlet 夹具）

```powershell
# 1) MS 静态契约 + 下游植被 GBuffer PS 联结离线预检（自动导出 preflight.ms_info）
shader_verify.exe --oracle-pak <oracle.pak> --key <ms_32hex> --candidate-dxil <cand_ms.dxil> `
  --ps-dxil <foliage_gbuffer_ps.dxil> --backend none --preflight-only --json-out out/ms_pre.json

# 2) 独立离线 meshlet 输出（G6MS）等价比对（纯 CPU，零 GPU）
shader_verify.exe --verify-mesh-fixture <mesh_fixture_manifest.txt> --json-out out/ms_fixture.json --dump-top-diffs 8

# 3) 默认关闭的 opt-in 水体边缘分区双参考比对（仅限 24126c14dc7619b082ef571296038890，纯 CPU，零 GPU）
shader_verify.exe --verify-water-edge-partition <water_edge_manifest.txt> --json-out out/water_edge.json --dump-top-diffs 8
```

---

## 5. 批量 TSV 列与状态 / 原因码 / 退出码契约

### 5.1 全部受支持批量 TSV 列名

`item_id`（必填且唯一）、`unique_id`、`family`、`key`、`snapshot`、`oracle_pak`、`oracle_dxil`、`src_pak`、`candidate_dxil`、`vs_dxil`、`ps_dxil`、`uav_unordered`（`;` 分隔）、`uav_cross_perm`（`;` 分隔）、`uav_formats`（`;` 分隔）、`oracle_live_post`、`unordered_u32`、`gfx_depth_func`、`out_dir`。

### 5.2 6 种互斥状态（`status`）与确定性退出码

- `0` (`EXIT_ALL_PASS`)：`total > 0` 且 `passed == total`（每项 `overall_pass == true`）
- `1` (`EXIT_FAIL`)：空批，或任意项为 `FAIL`（真实数值/结构/签名/契约/调试层/运行失败）
- `2` (`EXIT_MISSING_INPUT`)：无 `FAIL`，但存在 `MISSING_INPUT`（缺快照、缺 `pool0`、缺 DSV/输出、缺 `so_input_vb`/上游 VS、缺 meshlet 池、0 字节边界等）
- `3` (`EXIT_UNSUPPORTED`)：无 `FAIL`/`MISSING_INPUT`，但存在 `UNSUPPORTED_STAGE`（`needs_hw=false`）或 `UNSUPPORTED_CAPABILITY`（`needs_hw=true`）
- `4` (`EXIT_PENDING_COMPARE`)：仅余 `PENDING_COMPARE`（预检通过但未运行设备比对）

### 5.3 全部 `reason_code` 速查（含 `0.3.0-verify` 新增）

- **PASS**：`ok`、`reused_valid_pass`
- **FAIL**：
  - 通用/CS/PS：`metric_mismatch`、`zero_targets_evaluated`、`stage_mismatch`、`ps_isg1_packing_mismatch`、`ps_osg1_mismatch`、`ps_vs_linkage_mismatch`、`invalid_oracle_dxbc`、`invalid_candidate_dxbc`、`invalid_vs_dxbc`、`invalid_ps_dxbc`、`d3d12_debug_error`、`runtime_replay_error`、`fingerprint_error`
  - 跨 UAV 置换（Item 1）：`counter_mismatch`、`tile_allocation_mismatch`、`inline_value_mismatch`、`oob_indirect_index`、`duplicate_indirect_id`、`dangling_indirect_id`、`linked_payload_mismatch`、`untouched_tail_mismatch`、`cross_uav_perm_mismatch`
  - Stream-Out（Item 3）：`so_osg1_contract_invalid`、`so_osg1_contract_mismatch`、`gs_psv0_contract_mismatch`、`gs_vs_linkage_mismatch`、`so_filled_size_mismatch`、`so_empty_output`、`so_stride_misaligned`、`so_integer_mismatch`、`so_attribute_mismatch`、`so_untouched_tail_mismatch`
  - Mesh Shader（Item 4）：`ms_contract_mismatch`、`ms_ps_linkage_mismatch`、`meshlet_header_invalid`、`meshlet_output_count_overflow`、`meshlet_buffer_truncated`、`meshlet_empty_output`、`meshlet_output_count_mismatch`、`meshlet_oob_prim_index`、`meshlet_cull_mask_mismatch`、`meshlet_topology_mismatch`、`meshlet_vertex_int_mismatch`、`meshlet_vertex_attr_mismatch`、`meshlet_prim_attr_mismatch`
  - 水体边缘分区比对（`--verify-water-edge-partition`，默认关闭、仅 `24126c14dc7619b082ef571296038890`）：`water_edge_partition_wrong_shader_key`、`candidate_as_reference_forbidden`、`water_reverse_misclassification_detected`、`water_reverse_misclassification_or_det_ref_interior_mismatch`、`water_tile_overlap_detected`、`water_non_aligned_froxel_straddle`、`water_abnormal_input_numeric`、`water_oob_froxel_tile`、`water_interior_mismatch`、`water_undispatched_modified`、`water_edge_det_ref_mismatch`、`water_unknown_region_unverified`
- **MISSING_INPUT / BLOCKED**（退出码 `2`，`overall_pass=false`）：
  - 通用：`invalid_format_spec`、`invalid_unordered_spec`、`invalid_cross_perm_spec`、`missing_snapshot`、`missing_snapshot_dir`、`missing_manifest`、`invalid_manifest`、`snapshot_stage_mismatch`、`missing_oracle_source`、`missing_oracle_pak`、`missing_oracle_dxil`、`missing_key`、`key_not_found_in_oracle`、`missing_candidate_source`、`missing_src_pak`、`missing_candidate_dxil`、`key_not_found_in_candidate`、`missing_vs_dxil`、`missing_vs_key`、`missing_vs_source`、`missing_vs_in_oracle`、`missing_ps_dxil`、`missing_rect_gs`、`missing_pre_file`、`missing_post_file`、`missing_ei_arg_file`、`missing_root_srv_file`、`invalid_snapshot_boundary`
  - 跨 UAV（Item 1）：`missing_pool0_bindless_atlas`、`missing_required_capture_slot`、`missing_cross_uav_target`、`missing_cross_uav_file`
  - 0-RTV PS（Item 2）：`snapshot_rtv_mismatch_for_zero_rtv_ps`、`missing_dsv_for_depth_ps`、`missing_zero_rtv_outputs`、`missing_dsv_post_file`
  - Stream-Out（Item 3）：`missing_vs_for_gs_so`、`missing_so_input_vb`、`missing_so_post_file`、`missing_shader_dxil`、`missing_so_readback_bin`
  - Mesh Fixture（Item 4）：`missing_mesh_contract`、`missing_meshlet_capture_input`、`missing_mesh_output_bin`
  - 水体边缘分区比对（`--verify-water-edge-partition`，`status=BLOCKED`）：`missing_water_classifier_input`、`missing_water_output_input`、`missing_independent_deterministic_ref`、`water_incomplete_partition_mask`
- **UNSUPPORTED_STAGE**（`needs_hw=false`）：`ms_dispatch_mesh_unsupported`（`contract_ready=true`）、`ms_as_payload_replay_unsupported`、`stage_replay_unsupported`
- **UNSUPPORTED_CAPABILITY**（`needs_hw=true`）：`warp_wavesize_unsupported`、`rayquery_tlas_replay_unsupported`
- **PENDING_COMPARE**：`preflight_only_no_exec`、`no_matching_hw_adapter`

---

## 6. 纯 CPU 回归验证与回滚方法

### 6.1 纯 CPU 单测（零 GPU / 零 WARP）

```powershell
cargo test --release --offline --locked -p shader_verify -- --skip warp_debug_
```

- 结果：**`26 passed; 0 failed; 2 filtered out`**（0 Rust 代码警告；新增 `24126c14dc7619b082ef571296038890` 默认关闭水体边缘分区双参考正向与全部 8 类负向/边界单测）；
- 2 项被过滤项为 `replay.rs` 原有 WARP Enhanced Barriers 单测（严守零 WARP 纪律未执行）。

### 6.2 回滚方法

本轮所有改动严格隔离在分支 `perf/hlsl-verify` 的 `tools/shader_verify/` 目录内（基线 `a7628c1`）：

```powershell
# 方式 A：按提交逆序 revert（推荐，保留完整历史）
git revert <commit_sha>

# 方式 B：恢复 tools/shader_verify 至 0.2.0-batch 基线 a7628c1
git checkout a7628c1 -- tools/shader_verify
```
