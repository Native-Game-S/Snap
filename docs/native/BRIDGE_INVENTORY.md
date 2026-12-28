# 桥逐项台账（当前状态）

> 2026-12-18 精简：逐项明细（PE 导出 4B / EXE 补丁 5B 全表）拆到 [`bridge_inventory_items.md`](bridge_inventory_items.md)，`tools/arch_guard/bridge_guard.py --check-inventory` 改读该文件；第 8 轮原文里已过时的统计表、§2 OI/BD 核对、§3 调用者清单、§4A/§5A 说明、§6 候选差集归档在 [`archive/bridge_inventory/BRIDGE_INVENTORY_2026-12-12_history.md`](archive/bridge_inventory/BRIDGE_INVENTORY_2026-12-12_history.md)。本页只留统计口径与 R2 表（`--report` 读 §1 统计 R2 剩余数）。新证据追加到明细文件对应行或历史归档，不把整表写回本页。

## 0. 统计口径

按运行时输入语义判定：桥、伪造结果、离线禁用都不算原生；导出与改调补丁可能是同一机制，不把行数相加当机制数。频率是使用阶段；位置列为实测 PE 和当前源码，RVA 指原件；`callers` 是重链接清单中显式引用该符号的补丁数，不是动态频次。判定规则与第 8 轮原文见 `archive/bridge_inventory/BRIDGE_INVENTORY_2026-12-12_history.md` §0。

### 当前快照（2026-12-28，P1 #1 `G-01 / R2-09` 全量切换 PC Native v2 默认并整删 `tex_layout.rs` 后 `python -B -X utf8 tools/arch_guard/bridge_guard.py --report --check-inventory` 复核；`R2-09` 转 **原生**，`R2 剩余 2 -> 1`）

| 指标 | 数值 |
|---|---|
| `runtime/` 总行数 | 172,663（minidump.rs=183，native=121,417，platform=51,063；较切换前 `174,653` 净降 **`-1,990` 行**：整删 `tex_layout.rs` `-1,110` 行、删 `tex_cooked.rs` 旧 `0x50` 重打包 `-778` 行、精简 `image.rs` `-116` 行，0 新增桥特征） |
| 桥特征标记总数 | 5（`DepthUavBlitter`=5，仅 T1 深度面按方案 B 留账） |
| 虚拟盘符桥（scripts/tools 中 subst） | 0 |
| Xbox 风格导出项 | 0 |
| EXE 补丁 | **1,502**（main.rs=993，cpu_compat_patches.rs=32，gi3_fullres_sr_patches.rs=7，r2_03_patches.rs=67，r2_04_patches.rs=21，r2_08_patches.rs=332，**r2_09_pc_v2_patches.rs=1（默认开启）**，r2_10_patches.rs=22，test_harness_patches.rs=27；改调导出 548，返回常量 148，RawBytes/EmitStub 806） |
| 离线禁用（计入返回常量，不计原生） | 40（hc_*=38，xgr_net_p_*=2；0x800704CF=37，NULL=1，InlineRet=2） |
| R2 剩余（§1 非原生项） | **1** → R2-07(桥（仅 T1）) |
| 明细行数（`bridge_inventory_items.md`） | 4B 410 行 / 5B 1,502 行（`R2-09` 关联 2 导出 + 2 补丁均转 **原生**，`pc_storage.rs` 9 处行号与 `r2_09_pc_v2_patches.rs:28` 已同步，`--check-inventory` 退出码 `0`） |

- `--check-inventory` 第 44 轮将 `tools/pe_relinker/src/r2_03_patches.rs` 全部 67 条补丁纳入 `tools/arch_guard/bridge_guard.py` 扫描、删除旧 `main.rs` 的 `cl_gfxps_pm4_topo_0x3258a` 桥补丁，并同步更新 `docs/native/bridge_inventory_items.md`，`python -B -X utf8 tools/arch_guard/bridge_guard.py --check-inventory` **退出码 `0`**（`4B 318` / `5B 1,294`）。
- `hc_*` 实数 38（非 33）：35 条 `0x800704CF`、1 条 `NULL`、2 条 `InlineRet`；逐条 `.pdata`/引用见 `docs/native/r7_constants.tsv` 与 `http_audit.py`。网络服务（hc_*/XNetworking/Live/telemetry）按用户决定暂不改，仍计离线禁用。
- 第 7 轮输入服务删项、AMD/宿主 wave 假设等细节已随历史归档。

## 1. R2 复核

当前判定和候选差异分别标明。规范只限制资源或命令的合法形态，不构成保留运行时转换的理由。

| 编号 | 位置 | 频率 | 定性 | 证据 | 处理与计划 |
|---|---|---|---|---|---|
| R2-01 | cmdlist.rs，0x0674e3b4 | 每次绘制 | **原生** | 0x00fe4ee5 等已有 UAV_NULL，PC 增强屏障直发 | `dd05f1f`、`2169cee` 删全局补发 |
| R2-02 | descriptors.rs、cmdlist.rs、离线 DXIL、EXE | 每次绘制 | **原生** | `a17b947` 固定各阶段 b0 和 DXR 根寄存器；`3c955fc` 于材质/程序创建时确定 PC 槽与根位置，内联写入时创建视图，TLAS VA 存对象。 | 录制时仅按组复制现成 CPU 描述符至新的可见范围，保护在飞命令；根值直接提交，不解码旧布局、不懒建、不按阶段重排。 |
| R2-03 | `r2_03_patches.rs`（67 条，含 `0x00032570`/`0x0003272a`/`0x000bfaae`/`0x00126238`）、`cook_shaders.rs`（`SGD2 im` pass 97/154） | 每次绘制 | **原生** | 第 44 轮拆桥第 6 座（`tag: pre-r44-r203` → `0b42e49`/`3b42790`/`e63eac1`；历史 PSO `topology==19` 运行期判定已于 R41 `R2-10` 拆除）：完整清查 `gfx_ctx+0x1237d`/`+0x123fd` 及 `grcPsoDesc+0x16`/`grcPipelineState+0x1e` 全双入口（`0x00b5a490`/`0x00b5a5d0` + `0x01ae32a0` 2-hop 160 函数闭包）读写点；删除 `0x0003257e`/`0x00032583`/`0x0003258a`（`cl_gfxps_pm4_topo_0x3258a` + PM4 `0xc000b600`），`0x00032570` 改纯 PC 直通 `IASetPrimitiveTopology (+0xa0)`；全部 39 处静态+1 处动态 `0x11` IA 写点与全部 13 处预构建 PSO `[desc+0x16]=0x11`（含 `0x05cd4a4f` DepthOfField 与 `0x05cd4fed` `im::CS_BLIT_COLOUR`）+ 2 处批量归一点改原生 `4`（`TRIANGLELIST`）并配离线 `GS_RectList`；2 处 `6`（TriFan）与 2 处 `0x13`（QuadList）生产端改 `4` 并经 `.gta6pc` 复用 `g_TriFanStaticIB`/`g_QuadListStaticIB` 调原生 `DrawIndexedInstanced`；离线拆分 `SGD2 im` pass 97（无 GS，普通三角形）与 pass 154 / tech 117 `default_pos_cpv_tex_rect`（带 `GS_RectList`，唯一矩形调用点 `0x00126238` 切 `0x75`），修复 `pass[0x10..0x12]` `pe_vals` 相对偏移；WARP 真实 D3D12 像素回读反例测试（3/3 PASS）、`pso_prewarm --check --d3d12-debug`（`miss=0, live=0`）、WARP 75s Debug+GBV（`total=0`）与 RX 9070 三路线累计 6,351 万次绘制实测 `illegal=(v6=0, v17=0, v19=0, pso_ia_mismatch=0)`。 | 已原生化（R2 剩余 `3 -> 2`；仅剩 `R2-07(仅 T1)` 与 `R2-09`）。 |
| R2-04 | cmdlist.rs 0x94445/248cbba/248cd09、离线 DXIL、r2_04_patches.rs | 每次绘制 | **原生** | 第 36 轮拆桥（`tag: pre-r36-r204`）：离线改写 9 个生产者 CS（Shadowmask `7334bda1` 模式 B 原地 `+0=(ceil(X/4),4,1), +12=X`；GI/SR+Water/ProjDecal 8 生产者模式 A `+16` 双槽 `AtomicUMax`，隔离 `SR_buf_C`）+ 11 个消费者 CS（2D 折叠 + 原生 Root SRV `t244` 尾组早退）；`r2_04_patches.rs` 10 条 EXE 补丁（8 条 `arg_offset += 16` + 2 条 `state 0x06` Enhanced Barrier `0x800->0x880`/`0x200->0x280`）；整删 `run_cs211_guard`、`CS_GUARD_EI`、`fold_1d_4x`、`over_65k_content`、`diag_safe_indirect` 与 R35 `diag_r204_audit`（14 符号 grep=0，`bridge_guard` `4 -> 0`）。 | 已原生化（`OI-011` 闭环；R2 剩余 `5 -> 4`；WARP 75s Debug+GBV 与 RX 9070 4 路线全通过）。 |
| R2-05 | descriptors.rs，0x164ee0/16475f0 | 每次创建 | **原生** | R23 Step2 拆桥：全部 10 处 BIG0 瞬态 CBV/SRV/UAV、启动 NULL CBV 和 3 处持久 StructuredBuffer 在 `.gta6pc` 创建端直出最终 PC 视图并直调 `ID3D12Device`；删 5 处桥导出与 `HEAP_SLOTS`；`POOL0` 327,680 槽改为单次创建+`CopyDescriptorsSimple` 发布，全局块直写 `HEAP0_GPU`；Stencil 伴生迁回 `image.rs`。 | 已原生化（`descriptors.rs` 3441->3041 行，-400 行；`create_big0_srv`/`create_cbv_res`/`track_slot_resource` 退出 CPU 热点）。 |
| R2-06 | queue.rs，0x02482217/0031a6fc | 每帧 | **原生** | 跨队列拆段改由 RAGE 提交链 Signal/Wait；独立 CPU 上传进度伪零另记 §5B/§6 | `c1f07aa` 删除 VB/IB 重放；候选 `33990be` 单独处理上传进度 |
| R2-07 | mem_support.rs（`DepthUavBlitter: 5`）、`0x035d9a03`/`0x035da54f` | 每帧 | **桥（仅 T1）** | 第 38 轮（`2b1ea14`+`d5b16d2`）按 D4 裁决执行方案 B，第 39 轮修复 T3 5-RT 清除（恢复 `0x025e6af0`，改 `0x01ebcbcf=0.0f` + `0x0329c0c4` 跳过 UAV 预剔除）并完成 T2 DXIL 单输出核对，第 40 轮修复 `D3D12_DEBUG_BY_OBJ` 解析并在 RX 9070 `city_center_dbg67`（3,539 条全量 100% 按对象归因、0 `<unnamed>`）实证：T2 `PS_DepthUpscale`/T4/T5/T1 独立 `R8_UINT` 模板/T1 `DepthCompanion` 均为 0 报错，`T1_Depth_1715x964_f45` 仅首帧 1 次 `id=1422`（0 `id=1334`），T3 户外 0 报错且 R39 `bathroom_mirror_dbg67` 镜面反射正常；仅 T1 深度面保留 2 次/帧全屏 `SV_Depth` 拷贝（`0.045–0.048 ms/f`）诚实留账 | **部分原生（OI-009 方案 B 定稿）**：`DepthUavBlitter` 保持 5 处、R2 剩余留 1 项，直至后续 TiledLighting 消费端改为 Compute Shader 按 tile-list 派发；详见 `OI-009` 与 `BRIDGE_DEBT.md` |
| R2-08 | r2_08_patches.rs:1 | 每次创建 | **原生** | 328 条构建期格式改写 | `2169cee` 去死补丁，保留静态改写 |
| R2-09 | `pc_v2_tex.rs`、`image.rs` (`0x3441f0`/`0x51fbd80`)、`tex_cooked.rs`、`pc_storage.rs`、`r2_09_pc_v2_patches.rs` | 每次创建 | **原生** | 第 17 轮（`tag: pre-r209-v2-default`）全量切换 PC Native v2 默认并拆桥：`rpf9_cooker cook-all-ttpf-v2` / `verify-all-ttpf-v2` 离线将全部 57 个 `.ttpf`（357,115 贴图）转为 `ETPF[7]=0x52` + `G6T2 v2` + `pc_lut32[29]=57344` + 256B/512B 对齐纯 PC D3D12 布局；`pc_storage.rs` 默认启用 `StrictPcV2Only`（旧 `0x50` / `0x00` 强校验拒绝，0 回落）；`pe_relinker` 默认开启 `r2_09_ttpf_bit59_lut29_57344`（`.rdata 0x06535364 = 57344`）；**整删 `runtime/native/src/tex_layout.rs`（-1,110 行）**及 `tex_cooked.rs` 旧 `0x50` 窄 Mip 逐行重打包路径（`stage_pc_linear_subresources`/`build_layout_desc`/`upload_sparse_cooked_texture_timed`/`resident_slice0_bytes`，-778 行），并补齐 `bit59=1` cubemap `mip_shift>0` 单次直拷；`image.rs` `query_sparse_tiling` 改纯 `pc_v2_tex::query_sparse_tiling_pc_v2_raw`，`tex_stream_alloc_info` 按 `.rpf9` / `.ttpf` v2 / `GetCopyableFootprints` / `ID3D12Device::GetResourceAllocationInfo` 纯原生实现。 | 已原生化（R2 剩余 **`2 -> 1`**，仅余 `R2-07(桥（仅 T1）)`；`runtime/` 净降 `-1,990` 行，0 `tex_layout` 引用）。 |
| R2-10 | pipeline.rs（直通 `ID3D12PipelineState*` / `G6PR`）、`r2_10_patches.rs`、`cook_shaders.rs` | 每次创建 | **原生** | 第 41 轮拆桥（`tag: pre-r41-r210` → `2215548`）+ 第 42 轮返工（`9fa11e2`/`0aa1210`）+ 第 43 轮复审返工（`tag: pre-r43-r210-audit` → `f64cc5b`）：离线烘焙双 wave `shaders.w{64,32}.rpf`（`G6PR` `RTS0=557` + `root_srv_slots[6]` + `T2_PS_DEPTH_UPSCALE` + 94 独占 RectList GS）与内嵌 `Sh#1/#2`；整删 `NativePso` 壳、运行时根签名合成/反查（R43 删净 `RS_RAW_TO_IDX`，经 `GraphicsProgram+0x7c` / `ComputeProgram+0xe4` 与 `r2_10_pc_{gfx,comp}_pso` 直传离线 `rts0_idx`）、`dxil.pak` 查表与 `RectList 19` 判定；规范 `(is_comp, disk_key)` 同键互斥与有界 2 线程 Tier-3 后台活跃集预热（R43 零旧蓝图重采后 `city_walk` 实测 `bg_disk_hit=31,554`, `fg_claimed=31,549`, `parity_fail=0`）；R43 实测 3D 绘制期 DepthBounds 命中与提交（`city_walk` `21,884`/`21,868`、`drive` `23,490`/`23,490`）及同版 `f64cc5b` WARP 75s Debug+GBV + RX 9070 空目录隔离 Debug 冷编译（`D3D12_DEBUG_SUMMARY: total=0`, `store_plib ok=58,287/err=0`）；COM 引用按 COM 对象去重核算 `unexplained_diff=0` 且 `gta6_native` 退出前释放归零。 | 运行时机制已原生化（R2 剩余 `4 -> 3`；**`OI-014` 暂不关闭待审核**：全游戏进程 RAGE 侧析构释放未实证，标为“游戏进程零泄漏未证实”；原残余 `b8cf136b` 共享 `im` pass 97 已于第 44 轮 `R2-03` 离线拆 pass 闭环）。 |
| R2-11 | queue.rs，创建命令签名 | 启动一次 | **原生** | 直接用 CreateCommandSignature 和真实频率 | `dd05f1f` 去 stride=0 和假频率 |
