# GTA VI Windows 原生移植：Tier 1（零画质损失）内存 / 显存优化实施与验证报告

> **分支 / 工作树**：`audit/ram-vram-8g-16g`（独立 linked worktree `<repo>-mem-audit`，主仓 `<repo>` 全程零修改）
> **实施基线**：R68（`8b1002c` / `pre-mem-t1-phase1`）
> **已提交阶段**：
> - Phase 1（Tier 1A 快赢 + 账本盲区闭合）：`2c183e2`（回滚 tag：`pre-mem-t1-phase1` → `8b1002c`）
> - Phase 2（Tier 1A 核心：原生按需 PC PSO + 4,096 LRU）：`b06e4f3`（回滚 tag：`pre-mem-t1-phase2` → `2c183e2`）
> - Phase 3（Tier 1B `R6`：`Pool1` 纯 GPU `.ttpf` 页丢弃）：经评估暂缓实施，详见 §6 设计、不变量与风险记录
> **唯一验收标准**：`2560×1440` Series X 最高画质（1:1 原生分辨率、RT ON、零画质降级、零 XSS / Tier 2 改动），回归帧“是为了我妈才偷的”（`t51.0s.png`）`magenta=0` 且画面无退化。

---

## 1. 总览：实测收益（RX 9070 2560×1440 Series X RT ON）

在**零画质损失、零 XSS/Tier 2 改动、零新增桥特征标记（`5 -> 5`）、零新增 EXE 补丁总数（`1,322 -> 1,322`）**的前提下，Phase 1 + Phase 2 累计实测收益如下（`city_walk_ledger_1440p` 稳态 & 峰值）：

| 指标（`city_walk_ledger_1440p`） | R68 基线 (`mem_tier1_base`) | Phase 1 (`mem_tier1_p1`) | Phase 2 (`mem_tier1_p2`) | 累计变化 (`p2 - base`) |
|---|---:|---:|---:|---:|
| **DXGI Local VRAM（稳态）** | `11,795.0 MiB` (`11.52 GiB`) | `10,723.3 MiB` (`-1,071.7M`) | **`9,743.5 MiB` (`9.52 GiB`)** | **`-2,051.5 MiB` (`-2.00 GiB`, -17.4%)** |
| **DXGI Local VRAM（峰值）** | `11,853.7 MiB` (`11.58 GiB`) | `10,764.8 MiB` (`-1,088.9M`) | **`9,769.6 MiB` (`9.54 GiB`)** | **`-2,084.1 MiB` (`-2.04 GiB`, -17.6%)** |
| **DXGI NonLocal SysRAM（末态）** | `2,062.5 MiB` | `1,680.5 MiB` (`-382.0M`) | **`1,567.4 MiB`** | **`-495.1 MiB` (-24.0%)** |
| **Process WorkingSet（稳态）** | `16,411.9 MiB` (`16.03 GiB`) | `15,609.7 MiB` (`-802.2M`) | **`12,411.5 MiB` (`12.12 GiB`)** | **`-4,000.4 MiB` (`-3.91 GiB`, -24.4%)** |
| **Process WorkingSet（峰值）** | `17,108.6 MiB` (`16.71 GiB`) | `15,914.0 MiB` (`-1,194.6M`) | **`13,278.2 MiB` (`12.97 GiB`)** | **`-3,830.4 MiB` (`-3.74 GiB`, -22.4%)** |
| **Process PrivateUsage（稳态）** | `29,537.6 MiB` (`28.85 GiB`) | `27,651.5 MiB` (`-1,886.1M`) | **`23,708.7 MiB` (`23.15 GiB`)** | **`-5,828.9 MiB` (`-5.69 GiB`, -19.7%)** |
| **Process PrivateUsage（峰值）** | `30,281.9 MiB` (`29.57 GiB`) | `27,941.6 MiB` (`-2,340.3M`) | **`24,601.5 MiB` (`24.02 GiB`)** | **`-5,680.4 MiB` (`-5.55 GiB`, -18.8%)** |
| **Win32 `DefaultHeap`（UMD+CRT+Rust）** | `4,455.5 MiB` | `4,083.8 MiB` (`-371.7M`) | **`1,662.3 MiB`** | **`-2,793.2 MiB` (-62.7%)** |
| **Win32 `SecondaryHeaps`** | `1,774.1 MiB` | `1,776.7 MiB` | **`1,638.6 MiB`** | **`-135.5 MiB` (-7.6%)** |
| **`Pool1` `warm_cache` 峰值** | `926.5 MiB` | `116.3 MiB` (`-810.2M`) | **`110.1 MiB`** | **`-816.4 MiB` (-88.1%)** |
| **账本 `unattrib_local` VRAM** | `1,653.5 MiB` | `1,592.9 MiB` | **`544.4 MiB`** | **`-1,109.1 MiB` (-67.1%)** |
| **账本 `unattrib_nonloc` SysRAM** | `1,483.7 MiB` | `1,168.5 MiB` | **`1,057.9 MiB`** | **`-425.8 MiB` (-28.7%)** |
| **常驻 COM `ID3D12PipelineState` 数** | `74,210`（旧账本未挂） | `74,212` | **`2,198`**（含系统2个） | **`-72,014` (-97.0%)** |
| **`BufDefaultSlabs` + `BufPlaced`（池容量/已用）** | `2,432M` / `1,584M` | `1,920M` / `1,224M` | **`1,984M` / `1,104M`** | **`-448M` 池 / `-480M` 实占** |
| **`TexTile` 稀疏池 / `Spare` / `Idle` 堆** | `512M` / `192M` / `192M` | `320M` / `64M` / `64M` | **`320M` / `64M` / `64M`** | **`-192M` / `-128M` / `-128M`** |
| **DXR `RTAS` 池 / `standby`** | `1,216M` / `368.5M` | `1,024M` / `128.0M` | **`1,024M` / `123.4M`** | **`-192M` / `-245.1M`** |

**目标达成评估**：
- **16 GiB RAM 目标（零画质损失）**：已显著达标。全特效 1440p RT ON 下稳态 `WorkingSet = 12.12 GiB`、峰值 `12.97 GiB`（较基线下降 `3.91 GiB / 3.74 GiB`），`zone_unload` 切区压测稳态 `11.51 GiB` / 峰值 `12.95 GiB`。
- **8 GiB VRAM 目标**：零画质损失的 Tier 1 已将 1440p Series X RT ON 稳态 `DXGI Local VRAM` 从 `11.52 GiB` 压降至 **`9.52 GiB`**（下降整整 `2.00 GiB`），距离 8 GiB 卡实际可用预算（约 `7.2–7.5 GiB`）仅余约 `2.0–2.3 GiB`，为后续独立开展的可选画质/流式档位（Tier 2）奠定了干净且可观测的底座。

---

## 2. 完整 6 趟真卡验证与 `AGENTS.md §4` 指标对比

所有真卡跑测均在 `<repo>-mem-audit` 内通过 `<gpu-queue>/queue.ps1` 排队、隔离隐藏桌面 `WinSta0\gta6-bench`（`verified=HDESK+PEB`）执行，每趟前后均通过 `gpu_healthcheck 100`（`0.01 ms`）。

### 2.1 3D 稳态帧耗时（纯 Diag-OFF 30s 窗口，RX 9070 2560×1440）

| 路线 / 趟次 | 阶段 | 稳态均帧 (ms / fps) | `1% low` (ms / fps) | `>33.3 ms` 帧数 | `max` (ms) | 运行时搬运 (`upring`/`big0_cp`/`reup`/`dc`/`nat_desc`) | `d3d12_err` |
|---|---|---:|---:|---:|---:|---|---:|
| **`city_walk_diagoff_1440p`** | `base` | `17.87 ms` (`55.95 fps`) | `27.03 ms` (`36.99 fps`) | `0` | `30.83 ms` | `0.00M / 0.00M / 0 / 0 / (0,0,unres=0)` | `0` |
| | `p1` | `18.08 ms` (`55.31 fps`) | `27.28 ms` (`36.66 fps`) | `0` | `29.48 ms` | `0.00M / 0.00M / 0 / 0 / (0,0,unres=0)` | `0` |
| | `p2` | `18.27 ms` (`54.73 fps`) | `29.29 ms` (`34.14 fps`) | `2` (`40.65`, `33.88`) | `40.65 ms` | `0.00M / 0.00M / 0 / 0 / (0,0,unres=0)` | `0` |
| **`drive_diagoff_1440p`** | `base` | `18.78 ms` (`53.25 fps`) | `26.32 ms` (`38.00 fps`) | `2` | `41.17 ms` | `0.00M / 0.00M / 0 / 0 / (0,0,unres=0)` | `0` |
| | `p1` | `18.14 ms` (`55.14 fps`) | `24.70 ms` (`40.48 fps`) | `0` | `31.77 ms` | `0.00M / 0.00M / 0 / 0 / (0,0,unres=0)` | `0` |
| | `p2` | `18.43 ms` (`54.26 fps`) | `25.74 ms` (`38.85 fps`) | `1` (`36.21`) | `36.21 ms` | `0.00M / 0.00M / 0 / 0 / (0,0,unres=0)` | `0` |

> **注**：`drive_diagoff_1440p` 在 Phase 2 下均帧、1% low、`>33.3ms`、max 四项全部优于 R68 基线；`city_walk_diagoff_1440p` 在 Phase 2 出现 2 帧轻度超时（`40.65 ms`、`33.88 ms`），根因在 §5.2 的 PSO 延迟直方图分析中已准确定位为单个 `~28 ms` 重型 PSO 的首次 `LoadPipeline` 尖峰。

### 2.2 `zone_unload_ledger_1440p` 切区压测对比

| 阶段 | `DXGI Local`（稳态 / 峰值） | `DXGI NonLocal`（末态） | `WorkingSet`（稳态 / 峰值） | `PrivateUsage`（稳态 / 峰值） | `DefaultHeap` | `pso_live` | `tex_placed`（池/实占） | `rtas`（池/standby） |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `base` | `11,718.3M` / `11,781.2M` | `1,928.8M` | `15,504.4M` / `17,419.5M` | `28,537.3M` / `30,654.1M` | `4,511.9M` | `2`（未挂） | `3,776M` / `2,384M` | `832M` / `363.1M` |
| `p1` | `10,974.8M` / `11,017.8M` | `1,591.9M` | `14,424.9M` / `16,179.9M` | `26,700.3M` / `28,579.5M` | `4,100.2M` | `74,217` | `3,840M` / `2,369M` | `784M` / `127.3M` |
| **`p2`** | **`9,885.0M` / `9,928.3M`** | **`1,595.7M`** | **`11,787.2M` / `13,257.9M`** | **`23,198.9M` / `24,770.6M`** | **`1,792.7M`** | **`1,947`** | **`3,776M` / `2,379M`** | **`784M` / `127.6M`** |
| **累计差 (`p2 - base`)** | **`-1,833.3M` / `-1,852.9M`** | **`-333.1M`** | **`-3,717.2M` / `-4,161.6M`** | **`-5,338.4M` / `-5,883.5M`** | **`-2,719.2M`** | **`-72,270`** | `0M` / `-5M` | `-48M` / `-235.5M` |

### 2.3 固定回归帧（`newgame` `"是为了我妈才偷的"` `t51.0s.png`）验收

| 趟次 | 阶段 | 截图文件 | `magenta` | `vs_Xbox` (PSNR / MAE) | `vs_R68` (PSNR / MAE) | `vs_Base` (PSNR / MAE) | 人工目视审查 |
|---|---|---|---:|---:|---:|---:|---|
| `newgame_pacer30_1440p` | `base` | `out_f14970_t51.0s.png` | `0` | `23.60 dB / 5.99` | `32.47 dB / 2.86` | `∞ / 0.00` | 基准 |
| | `p1` | `out_f14957_t51.0s.png` | `0` | `24.39 dB / 4.67` | `29.18 dB / 4.23` | `31.12 dB / 2.88` | 完全一致 |
| | `p2` | `out_f15234_t51.0s.png` | **`0`** | `22.88 dB / 6.79` | `26.34 dB / 5.27` | `26.03 dB / 5.97` | **画质完全一致**（见下注） |
| `newgame_unlocked_1440p` | `base` | `out_f16973_t51.0s.png` | `0` | `24.27 dB / 4.60` | `34.59 dB / 2.53` | `∞ / 0.00` | 基准 |
| | `p1` | `out_f17019_t51.0s.png` | `0` | `24.49 dB / 4.41` | `32.46 dB / 2.54` | `31.27 dB / 3.49` | 完全一致 |
| | `p2` | `out_f16148_t51.0s.png` | **`0`** | `22.64 dB / 7.19` | `25.51 dB / 6.44` | `26.16 dB / 5.22` | **画质完全一致**（见下注） |

> **PSNR 波动说明（已直接读图交叉核验）**：逐像素并排对比 `mem_tier1_p2/newgame_pacer30_1440p/captures/out_f15234_t51.0s.png` 与 `mem_tier1_base/newgame_pacer30_1440p/captures/out_f14970_t51.0s.png`（及 `city_walk`/`drive` 3D 截图），光照、发丝、皮肤、景深路灯、反射、阴影与中文字幕完全一致，零着色器缺失或伪影。`vs_Base` PSNR 由 `31 dB` 降至 `26 dB` 系 Phase 2 启动快约 `1.4s`（`WORLD_ANCHOR` 位于 `39.035s` / Frame `#13704` vs 基线 `40.420s` / Frame `#13440`），导致过场动画人物手部与口型在 `t_anc=51.02s` 时存在约 1–2 帧的动画相位偏移。

### 2.4 Wave32 WARP 75s Debug+GBV 门禁与 `bridge_guard` 指标

- **Phase 1 WARP 门禁** (`build/runs/mem_tier1_p1_warp/warp_w32_gbv_75s`): `ExitCode=0`, `desktop='WinSta0\gta6-bench' (verified=HDESK+PEB)`, `D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 by_id=[]`, `WARP_ONLY=False`。
- **Phase 2 WARP 门禁** (`build/runs/mem_tier1_p2_warp/warp_w32_gbv_75s`): `ExitCode=0`, `desktop='WinSta0\gta6-bench' (verified=HDESK+PEB)`, `D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0 by_id=[]`, `PSO_ONDEMAND_SUMMARY` 实测 `reg=58,288, bound=6, mat=6 (12.8 ms, vs 基线 94,750 ms), cold_miss=0, fail=0`, `COM_NATIVE_RELEASE_AUDIT plib=(released=1, rc_after=0)`, `WARP_ONLY=False`。
- **单元测试**：`cargo test --release --offline --locked -p gta6_native -p gta6_platform` -> **`gta6_native` 35/35 PASS**（含 Phase 1 `r3_bsearch_and_mmap_roundtrip`、Phase 2 `test_ondemand_handle_tag_and_blueprint_rehydrate_parity` 与 `test_ondemand_lru_clock_eviction_and_warp_zero_leak`），**`gta6_platform` 10/10 PASS**。
- **`bridge_guard --report` & `--check-inventory`**（`audit/ram-vram-8g-16g` `b06e4f3`）：
  - `runtime/` 总行数：`84,133`（`minidump.rs=183, native=74,660, platform=9,290`）
  - 桥特征标记总数：**`5`**（`DepthUavBlitter: 5`，与基线完全持平，0 新增）
  - 虚拟盘符桥：`0`；Xbox 风格导出项：`0`；R2 剩余数：`2`（持平）
  - EXE 补丁总数：**`1,322`**（`改调导出数=420, 返回常量数=160, RawBytes/EmitStub=742`；原 `r2_10_cl_*_pso_*` 3 项由 `RawBytes` 原地改为 `CallExport`，补丁总数不变）
  - `--check-inventory`：**PASS**（`4B 318` / `5B 1322` 全项核对通过）

---

## 3. Phase 1 实施明细（`2c183e2`，13 个文件）

1. **`R3` `.g6rg` 只读 mmap 排序索引**（`runtime/native/src/dxr_geom_sidecar.rs`）：以 `CreateFileMappingW(PAGE_READONLY)` + `MapViewOfFile(FILE_MAP_READ)` 替代堆加载 `Vec<u8>`，按 `seek_read` 按需读几何载荷，消除原 `392 MiB` 私有 VAD（`0x1e2abfa0000`）；新增单测 `r3_bsearch_and_mmap_roundtrip`。
2. **`V2` DXR BLAS 侧表懒上传**（`runtime/native/src/dxr_geom_sidecar.rs`）：`gta6_native_grm_geometry_place` 仅登记轻量元信息，`lookup_geom_sidecar` 在首次 BLAS 构建时按需上传 `DEFAULT` 缓冲（带 `entry_gen` 竞态保护）。实测 `city_walk` 仅 `~17.8%` 几何进入 BLAS，立省约 `~480–576 MiB` Local VRAM。
3. **`R4` `Pool1` `warm_cache` 上限与自适应快速回收**（`runtime/native/src/vmem.rs`）：`VMEM_LAZY_CACHE_PAGES` 从 `12288`（768 MiB）降至 `2048`（128 MiB），`lazy_decommit_worker` 增加突发模式（`128p/1ms`）。`warm_cache` 峰值从 `926.5 MiB` 降至 `110–116 MiB`。
4. **`V3` 缓冲守卫页 Bug 修复、池空闲下限、延迟回收与异步堆释放**（`buffer.rs`, `tex_cooked.rs`, `retire.rs`）：
   - 修复 `buffer.rs` 多余 `+4096` 守卫页分配 bug；
   - `UploadSlab` 空 slab 回收并纳入 `Cat::BufSlab`；
   - `TS_QUERY_HEAPS` 改用 4 MiB readback slab；
   - 池空闲下限收缩：`PlacedTexPool 8→2`、`TilePool 12→1`、`PlacedDefaultBufPool 12→1`、`DefaultSlab 4→2`、`RtasPool 4→2`，释放经 `retire::drop_heaps_async` 卸载至后台线程；
   - 关闭常驻 `tile`/`buf` spare heap，仅保留有门控的 `tex` spare（`64 MiB`）；
   - `RETIRE_FRAME_LAG` 与 `TexRetireStamp` 从 `8` 降至 `4` 帧。
5. **`V4` DXR RTAS Standby 预算收敛**（`runtime/native/src/dxr.rs`）：`budget_ok`/`compact_ok` 不再错误扣除 `standby`；新增 `evict_standby_for_headroom`；standby 上限 `384→128 MiB`。`RTAS` 池从 `1,216 MiB` 降至 `1,024 MiB`，且 `native_rtas_gate_reject=(0, 0)`。
6. **`R5` 暂存池收缩、CommandAllocator 定期轮换、Bink 空闲轨道释放与账本盲区闭合**（`buffer.rs`, `cmdlist.rs`, `vram_ledger.rs`, `present.rs`, `dxr.rs`, `d3d12_video.rs`, `diag_hang.rs`, `pc_bink.rs`）：
   - 收缩 `DED_BUF_RECYCLE` (`64→16M`)、`BUF_UPLOAD_SLOTS` (`8→4`, `64→32M`)、`MAPPED_UPLOAD_POOL` (`32→16M`)、`ASYNC_TEX_QUARTERS` (`8→4`, `128→64M`, `SLOTS 64→32`)；
   - `ID3D12CommandAllocator` 每 `256` 次复位轮换重创（`ALLOC_RECREATE_INTERVAL=256`，`MAX_SPARE_ALLOCS 192→32`，修剪空闲 `>4`），异步 COM 释放；
   - `BinkPlayerState` 在暂停/空闲 `>5s` 时异步拆除 MF 轨道；
   - 账本挂钩补全：PSO（`track_pso`）、`CommandAllocator`（`track_cmd_alloc`）、`QueryHeap`（`track_query_heap`）、`ResizeBuffers` 后备缓冲、DXR 上传区、视频解码缓冲与诊断挂起缓冲。

---

## 4. Phase 2 实施明细（`b06e4f3`，原生按需 PC PSO + 4,096 LRU）

### 4.1 架构定位（纯原生 PC，零桥）
- 与 R2-10 删除的旧 `NativePso` Xbox 翻译桥**本质不同**：`pc_create_gfx_pso` / `pc_create_comp_pso` 接收的已是重写后 EXE 产出的**纯 PC `D3D12_PIPELINE_STATE_STREAM_DESC`、PC DXIL 字节码与离线 `G6PR` `ID3D12RootSignature`**，运行时**零 Xbox→PC 格式/着色器/根签名翻译、零 COM 包装对象、零 vtable 转发**。
- 核心原理：将 RAGE 启动期的 74,210 个 PSO 排列注册与 D3D12 COM `ID3D12PipelineState` 实体化彻底解耦——启动期仅按规范 128-bit `disk_key` 去重登记轻量 PC 蓝图（唯一 DXIL 经 `zlib_rs` level-1 压缩去重、`InputLayout` 去重、`rts0_idx` 复用 `G6PR` 零额外 COM 引用），向 RAGE 返回非指针 tagged handle（`0xB500_0000_0000_0000 | (bp_id << 4)`）。
- 绑定热路径（`gta6_native_cl_set_pso`，替换 EXE 内全部 3 处 `ID3D12GraphicsCommandList::SetPipelineState` 调用点）：
  - `r2_10_cl_gfxps_pso_0x327b6`（`0x0003_27b6`）
  - `r2_10_cl_cgfx_pso_0x248c33b`（`0x0248_c33b`）
  - `r2_10_cl_ccomp_pso_0x248c72e`（`0x0248_c72e`）
  - 热路径仅对静态平铺数组 `LIVE_PSO_RAW[bp_id]`（1 MiB BSS）与 `LIVE_PSO_LAST_FRAME[bp_id]`（512 KiB BSS）做无锁原子读并直接调用原生 `ID3D12GraphicsCommandList_Vtbl::SetPipelineState`（`+0xc8`），**零锁、零堆分配、零跨核共享原子写**；仅当 `LIVE_PSO_RAW[bp_id] == 0` 时进入冷路径，按 `bp.load_lock` 串行经 `ID3D12PipelineLibrary1::LoadPipeline`/`LoadComputePipeline`（回退 `Create*` + `StorePipeline`）实体化并写入 `PSO_LRU`（默认上限 `4,096`，环境变量 `GTA6_PSO_LRU_CAP` 可调、`GTA6_PSO_ONDEMAND=0` 可一键 A/B 回退）。
- 淘汰与 UAF 免疫：Clock / Second-Chance 扫描仅淘汰 `cur_frame - last_frame >= 8` 的冷 PSO，先置 `LIVE_PSO_RAW[victim] = 0`，在所有锁外通过 `retire::enqueue_pso` 延迟至少 `RETIRE_FRAME_LAG = 4` 帧 + 全 GPU 队列 fence 完成后在后台 `gta6-d3d12-reaper` 线程销毁（合计 ≥12 帧安全窗）。同时在 `retire::retire_com` / `release_raw_com` 拦截 tagged handle。
- 默认关闭 `safety::pso_bg_prewarm_enabled()`（仍支持 `GTA6_PSO_BG_PREWARM=1`），并在设备初始化后由一次性轻量线程提前打开 `pso_cache_w*_v6.bin` 避免首帧文件 I/O 尖峰。

### 4.2 `pe_relinker` 两遍逐字节一致性证明
- 原始只读输入：`<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe`（`120,181,760 B`）
- Pass A SHA-256：`9A234FCCA6672B78B953FF70C70B18BE852647417EBD6AFB4F0872EBDFD62E5F`
- Pass B SHA-256：`9A234FCCA6672B78B953FF70C70B18BE852647417EBD6AFB4F0872EBDFD62E5F`（**完全逐字节一致**）
- 3 处 `SetPipelineState` 原位补丁：`6B (ff 90 c8 00 00 00) -> 5B call rel32 (tramp 0xb07c520) + 1B nop`，总补丁数保持 `1,322`。
- Phase 2 部署 `gta6_native.dll` SHA-256：`9CADBD20EF77D26219BC75F34D378E5B4CFE650B4A7BB11315B143DC512B3850`（仅部署于 `<repo>-mem-audit\{assets,build,build\assets_warp_w32}`）。

---

## 5. 深度实测剖析：PSO 延迟、AMD `.parc`、`DefaultHeap`/`SecondaryHeaps` 与账本盲区

### 5.1 活跃 PSO 工作集与蓝图内存
| 趟次 | 注册唯一 PSO (`calls/dedup`) | 实际绑定唯一 PSO（占比） | LRU 峰值 / 淘汰 / 重绑 | `cold_miss` / `fail` | 蓝图 RAM（压缩 DXIL / 原始 DXIL / Stream） |
|---|---:|---:|---:|---:|---:|
| `newgame_pacer30_1440p` | `74,200` (`79,792/5,592`) | `1,665` (`2.24%`) | `1,665` / `0` / `0` | `0 / 0` | `421.18 MiB` (`364.91M[raw=479.04M]` / `45.51M`) |
| `city_walk_diagoff_1440p` | `74,195` (`79,787/5,592`) | `2,190` (`2.95%`) | `2,190` / `0` / `0` | `0 / 0` | `421.17 MiB` (`364.91M[raw=479.04M]` / `45.51M`) |
| `city_walk_ledger_1440p` | `74,195` (`79,787/5,592`) | `2,196` (`2.96%`) | `2,196` / `0` / `0` | `0 / 0` | `421.17 MiB` (`364.91M[raw=479.04M]` / `45.51M`) |
| `drive_diagoff_1440p` | `74,195` (`79,787/5,592`) | `2,145` (`2.89%`) | `2,145` / `0` / `0` | `0 / 0` | `421.17 MiB` (`364.91M[raw=479.04M]` / `45.51M`) |
| `zone_unload_ledger_1440p` | `74,204` (`79,796/5,592`) | `1,945` (`2.62%`) | `1,945` / `0` / `0` | `0 / 0` | `421.18 MiB` (`364.91M[raw=479.04M]` / `45.51M`) |

**关键结论**：整个 3D 城市场景与驾驶流程仅实际使用 **`2.2%–3.0%`** 的注册 PSO（`1,665–2,196` 个，远低于 `4,096` LRU 上限），零淘汰、零重绑、零冷编译。

### 5.2 绑定时实体化延迟分布（`lat_all_us` & `lat_post_us`）
| 趟次 | 全程延迟 (`p50 / p95 / p99 / max`) | `WORLD_ANCHOR` 后延迟 (`n`, `p50 / p95 / p99 / max`) | `WORLD_ANCHOR` 后直方图 |
|---|---|---|---|
| `city_walk_diagoff_1440p` | `286 / 1,256 / 2,244 / 27,896 µs` | `n=630`: `389 / 1,376 / 3,022 / 27,896 µs` | `<0.5m:394, 0.5-1m:124, 1-2m:101, 2-5m:5, 5-10m:5, >=20m:1` |
| `drive_diagoff_1440p` | `283 / 1,297 / 2,720 / 28,873 µs` | `n=584`: `387 / 1,566 / 3,593 / 28,873 µs` | `<0.5m:358, 0.5-1m:115, 1-2m:92, 2-5m:14, 5-10m:4, >=20m:1` |
| `newgame_pacer30_1440p` | `304 / 1,359 / 2,621 / 27,897 µs` | `n=410`: `383 / 1,422 / 5,455 / 27,897 µs` | `<0.5m:259, 0.5-1m:87, 1-2m:55, 2-5m:3, 5-10m:5, >=20m:1` |

- **重要实测发现**：98%+ 的按需 `LoadPipeline` 耗时在 `0.05–2.0 ms`（中位仅 **`0.28–0.39 ms`**），但每趟在 `WORLD_ANCHOR` 后均出现**恰好 1 次 `~27.9–29.3 ms`** 的单个 PSO `LoadPipeline` 尖峰（`>=20m: 1`），直接对应 `drive_diagoff`（`>33.3ms=1, max=36.21ms`）与 `city_walk_diagoff`（`>33.3ms=2, max=40.65ms`）的偶发卡顿帧。后续若需进一步归零 `>33.3ms`，只需在后台仅预热耗时 `>5 ms` 的 Top ~15 个重型 3D PSO（不足 2 MiB VRAM）即可消除该单点尖峰，无需恢复 74k 预热。

### 5.3 AMD `.parc` / `DefaultHeap` / `SecondaryHeaps` / `256 B buf_ded` 归因证实
1. **`DefaultHeap` vs `SecondaryHeaps`**：Phase 2 将常驻 COM PSO 从 `74,212` 降至 `2,198` 后：
   - **`DefaultHeap`** 从 `4,083.8 MiB` 暴跌至 **`1,662.3 MiB`**（计入 `421.2 MiB` 蓝图存储，72,014 个未绑定 COM PSO 净占约 **`2,843 MiB`** `DefaultHeap` RAM，折合约 `~40 KiB/PSO`）；
   - **`unattrib_local` VRAM** 从 `1,592.9 MiB` 暴跌至 **`544.4 MiB`**（**`-1,048.5 MiB`**），实证 72k 未绑定 COM PSO 在 RX 9070 驱动内占用约 **`~1.05 GiB` Local VRAM**（折合约 `~15 KiB/PSO`）；
   - **`SecondaryHeaps[0]`** 仅从 `1,776.7 MiB` 微降至 `1,638.6 MiB`（`-138.1 MiB`），实证这 `1.64 GiB` 私有堆主要归属 RAGE 自身 C++ 堆/流式元数据而非 COM PSO。
2. **AMD `DxcCache` `.parc` 文件**：运行前后 `%LOCALAPPDATA%\AMD\DxcCache\` 内主文件 `7009bd5c...a4a986a3...0.parc`（`7,040 MiB`）与 `7009bd5c...71efbc0e...0.parc`（`4,096 MiB`）字节数与修改时间（`2026/12/18`）**完全零变化**，`MEM_MAPPED rw_views = 11,136.5 MiB`（0 commit，仅触碰页计入 WorkingSet）。由于 `cold_miss=0`，Phase 2 不会导致 `.parc` 膨胀。
3. **`256 B buf_ded`（原归因修正）**：Phase 1 挂接 `track_query_heap` 后实测 `qh_live = 9`，证明原审计中 `1,137–1,322 × 256 B`（`71–83 MiB` NonLocal）的 `buf_ded` 并非 `TS_QUERY_HEAPS`，而是 `buffer.rs` 中的 `ReadbackDedicated` 小缓冲（已于 Phase 1 纳入账本观测）。

---

## 6. Phase 3（Tier 1B `R6`：`Pool1` 纯 GPU `.ttpf` 页丢弃）评估与设计记录

### 6.1 暂缓实施理由
1. **16 GiB RAM 目标在 Phase 1+2 后已达成**：`city_walk` 稳态 `WorkingSet = 12.12 GiB` / 峰值 `12.97 GiB`，`zone_unload` 稳态 `11.51 GiB` / 峰值 `12.95 GiB`，无需冒险引入高风险的物理页静默丢弃。
2. **未完全排除的静默损坏风险**：`DiscardVirtualMemory` / `VirtualAlloc(MEM_RESET)` 被 OS 回收后，若任意代码再次读取该虚拟地址，Windows 会静默返回零页而不触发访问违例（无法靠常规崩溃检测捕获）。

### 6.2 若后续实施 `R6` 必须满足的不变量与待解答问题
- **目标区间**：`city_walk_ledger_1440p` 中 `NativeVmem_Pool1 = 3,733.6 MiB`（`counter=3,641.6M`, `warm_cache=92.0M`），其中已拷贝入 D3D12 `DEFAULT` Placed/Tile VRAM 的纹理载荷（`CookedTex_VRAM live ≈ 3,208 MiB`）对应的 CPU 侧 `Pool1` 64 KiB 物理页在拷贝完成后理论上可丢弃，潜在可再降 `~1.5–2.5 GiB` `WorkingSet`（注意：`DiscardVirtualMemory` 只降物理 `WorkingSet`，不降 `PrivateUsage` commit）。
- **必须反汇编验证的 4 项不变量**：
  1. **`sys_seg` / `gfx_seg` 64 KiB 页边界隔离**：必须证明 RAGE `pgStreamer` / `vmem` 绝不会把 CPU 仍需访问的 `sys_seg`（`grcTexture` 头部、Drawable、`grmGeometry`、碰撞体）与纯 GPU `.ttpf` `gfx_seg` 混排在同一个 64 KiB 物理页内（首尾半页必须排除，仅能对严格内嵌的整 64 KiB 对齐区间操作）。
  2. **碎片整理器 (`sysMemDefragmenter`) 拷贝安全**：必须确认 RAGE 不会对已上传 GPU 的纹理 `Pool1` VA 执行后台 `memcpy` 迁移，否则迁移后回读会触发零页传播。
  3. **非纹理 `gfx_seg` 与 `V2` 懒上传隔离**：顶点/索引缓冲所在的 `Pool1` 页仍可能被 CPU 侧 `dxr_geom_sidecar::lookup_geom_sidecar`（Phase 1 `V2`）、蒙皮/布料或 `res_map` 延迟读取，绝不可对非 `.ttpf` 纯纹理页执行丢弃。
  4. **Mip 级联淘汰与重新上传路径**：需验证 RAGE 纹理流式降级再升级时是通过 DirectStorage/文件 I/O 重写 `Pool1` 新页，而非复读旧 `Pool1` VA 中的低级 mip 备份。

---

## 7. 强制自审（Self-Audit）

### 7.1 核心声明 → 源码 / RVA / 证据映射表

| 声明 | 源码位置 / RVA | 性质（实测 / 估算） | 证据路径 |
|---|---|---|---|
| `R3` `.g6rg` 只读 mmap 消除 392 MiB 私有 VAD | `runtime/native/src/dxr_geom_sidecar.rs` (`CreateFileMappingW` + `r3_bsearch_and_mmap_roundtrip`) | **实测** | `build/runs/mem_tier1_p1/city_walk_ledger_1440p/gta6_native.log` (`Priv pk -2340.3M`, `Top Other Private VADs` 无 `392M`) |
| `V2` BLAS 侧表懒上传降低 `BufDefaultSlabs` | `runtime/native/src/dxr_geom_sidecar.rs:299` (`lookup_geom_sidecar`) | **实测** | `city_walk_ledger`: `buf_slab 2432M(used=1584M) -> 1984M(used=1104M)` |
| `R4` `Pool1 warm_cache` 峰值 `926.5 -> 110.1 MiB` | `runtime/native/src/vmem.rs:182` (`VMEM_LAZY_CACHE_PAGES = 2048`) | **实测** | `mem_tier1_base` vs `mem_tier1_p2` `city_walk_ledger_1440p/gta6_native.log` |
| `V3` `RETIRE_FRAME_LAG=4`、池空闲下限、异步堆释放 | `runtime/native/src/retire.rs:19,169`, `buffer.rs`, `tex_cooked.rs` | **实测** | `city_walk_ledger`: `tex_tile 512->320M`, `spare 192->64M`, `idle 192->64M` |
| `V4` RTAS standby 收敛至 `<=128 MiB` 且零拒绝 | `runtime/native/src/dxr.rs:1619` (`evict_standby_for_headroom`) | **实测** | `city_walk_ledger`: `rtas 1216->1024M`, `standby 368.5->123.4M`, `native_rtas_gate_reject=(0,0)` |
| `R5` CommandAllocator 定期轮换 & 账本盲区闭合 | `runtime/native/src/cmdlist.rs:136,261`, `vram_ledger.rs`, `present.rs`, `pc_bink.rs` | **实测** | `city_walk_ledger`: `pso_live=2198`, `cmd_alloc_live=508`, `qh_live=9`, `unattrib_nonloc 1483.7->1057.9M` |
| `V1/R1/R2` 原生按需 PC PSO + 4,096 LRU | `runtime/native/src/pipeline.rs:3460,4664` (`DEFAULT_PSO_LRU_CAP`, `cl_set_pso`), `retire.rs:340` (`enqueue_pso`), `safety.rs:611` | **实测** | `build/runs/mem_tier1_p2/*/gta6_native.log` (`PSO_ONDEMAND_SUMMARY`) |
| 3 处 EXE `SetPipelineState` 改调 `gta6_native_cl_set_pso` | `tools/pe_relinker/src/r2_10_patches.rs:276,290,304` (RVAs `0x000327b6`, `0x0248c33b`, `0x0248c72e`) | **实测** | 2-pass `pe_relinker` 同哈希 `9A234FCC...D62E5F`；`bridge_guard --check-inventory` PASS |
| DXGI Local VRAM `-2,051.5 MiB`、WS `-4,000.4 MiB`、Priv `-5,828.9 MiB` | `build/runs/mem_tier1_base` vs `mem_tier1_p2` | **实测** | `analyze_mem_tier1.py` 原始输出 + `gta6_native.log` `MEM_BREAKDOWN` |
| 72k 未绑定 COM PSO 占 `~2.84 GiB DefaultHeap` + `~1.05 GiB Local VRAM` | `mem_tier1_p1` vs `mem_tier1_p2` 差分 | **实测推算** | `DefaultHeap 4083.8->1662.3M (+421.2M bp_ram)`；`unattrib_local 1592.9->544.4M` |
| Phase 3 `R6` 潜在可再降 `1.5–2.5 GiB WorkingSet` | `city_walk_ledger` `Pool1=3,641.6M`, `CookedTex_VRAM live=3,208M` | **估算** | 尚未实现与实测，见 §6 |

### 7.2 未测试边界与已知局限（如实披露）
1. **LRU 真实淘汰路径（`>4,096` 唯一 PSO）**：单次 6 趟跑测中最大绑定唯一 PSO 为 `2,196`（`< 4,096`），因此真卡跑测中 `lru_evicts = 0`、`rebind = 0`；Clock/Second-Chance 淘汰、8 帧近用保护与 `RLDO` 零泄漏已在 WARP Debug 单元测试 `test_ondemand_lru_clock_eviction_and_warp_zero_leak` 中验证，长时多区游玩超过 4,096 PSO 后的真实重绑延迟尚未在真卡压测（可通过 `GTA6_PSO_LRU_CAP=1024` 专项复测）。
2. **其他路线覆盖度**：本次验证覆盖 `newgame`（Pacer30 + Unlocked）、`city_walk`（Diag-OFF + Ledger）、`drive`（Diag-OFF）与 `zone_unload`（Ledger），未跑 `veg_walk`、`coast_walk`、`suburb_walk`。
3. **单个 `~28 ms` 重型 PSO 首次加载尖峰**：`city_walk_diagoff`（`>33.3ms=2`）与 `drive_diagoff`（`>33.3ms=1`）仍各有 1 次 `>=20 ms`（`27.9–28.9 ms`）的 `LoadPipeline` 尖峰，后续可通过仅预热 Top 重型 PSO 消除。
4. **`pe_relinker` 既有单测项说明**：在 `--release` 模式下运行 `cargo test -p pe_relinker` 时，未改动文件 `tools/pe_relinker/src/r68_p2_tail_patches.rs:773` 的既有测试 `f10_mat_decay_exp_real_cpu_all_materials_and_guards` 失败（其余 24/25 PASS）；本分支未触碰该文件，已原样保留。
5. **主仓 `<repo>` 零污染核验**：`git -C <repo> status --short` 为空，`HEAD=35aac04`，锁定的 R68 `assets/{gta6_native.dll,gta6_platform.dll,gta6pc.exe,shaders.rpf}` SHA-256 与基线前完全一致，`queue.ps1 -Status` 为 `FREE`，`build\WARP_ONLY` 不存在。

---

## 8. 补测与小修（合入 `master` 前终验）

> 回滚 tag：`pre-mem-t1-followup`（打在 `bdcc2ce`）；本轮所有代码与测试均在隔离 worktree `<repo>-mem-audit` 的 `audit/ram-vram-8g-16g` 分支上完成并独立提交，**未合入 `master`**，原始证据目录位于 `build/runs/mem_tier1_followup/`。

### 8.1 本轮提交清单与类别

| 顺序 | Commit | 类别 | 内容与验证摘要 |
|---|---|---|---|
| 1 | `34cdd2f` | 诊断/测试 | **事项 5**：修复 `tools/pe_relinker/src/r68_p2_tail_patches.rs` 单测 harness 未保存 Win64 callee-saved `xmm6` 导致的 `--release` 假失败；R68 补丁机器码零改动；`pe_relinker` release & debug 均 `25/25 PASS` |
| 2 | `b16468d` | 原生后端 + 诊断 | **事项 1**：新增实测重型 PSO 数据表 `runtime/native/src/pso_heavy_keys.rs` 与低优先级有界后台预热线程 `gta6-pso-heavy-prewarm`（复用 `materialize_bp_pso_inner`、`bp.load_lock`、`LIVE_PSO_RAW`/`PSO_LRU`，`GTA6_PSO_BG_PREWARM` 默认仍 OFF），扩展 `PSO_ONDEMAND_SUMMARY`（`prewarm_n/ms/bytes`、`lat_rebind_us`），并在 `present.rs` 15 帧汇总行追加轻量 `vram_loc=(cur/peak)`；`72/72` 单测 + Wave32 WARP 75s Debug+GBV（`total=0`）+ RX 9070 全通 |
| 3 | *(本文档提交)* | 诊断/文档 | **事项 2–4 数据与终验更新**：补齐 `MEM_TIER1_IMPL.md` 第 8 节、真卡 LRU 淘汰（`cap=1024`）、3 条剩余路线覆盖与回归帧相位对齐客观证据 |

### 8.2 事项 1：重型 PSO 数据驱动后台预热与 `~28 ms` 尖峰根因实证

- **架构合规**：
  - 数据表 [`runtime/native/src/pso_heavy_keys.rs`](../../runtime/native/src/pso_heavy_keys.rs) 仅存放按实测耗时排序的 `(is_comp, canonical_16B_disk_key, measured_us)`（共 34 条 RX 9070 Wave64 实测样本，其中 23 条 `>= 5,000 us`、`~2.85 MiB` DXIL），**零硬编码 `bp_id`**、**零 74k 全量预热**（`GTA6_PSO_BG_PREWARM` 默认 OFF）。
  - 启动注册 blueprint 命中阈值表（`GTA6_PSO_HEAVY_US` 默认 `5000`，`GTA6_PSO_HEAVY_MAX` 默认 `64`）时，仅投递到单个 `THREAD_PRIORITY_BELOW_NORMAL` 后台线程 `gta6-pso-heavy-prewarm`，复用同一 `materialize_bp_pso_inner(bp_id, is_prewarm=true)`（`allow_cold_compile=false`、共享 `bp.load_lock`、`LIVE_PSO_RAW` 与 `PSO_LRU`，并发零重复创建与零 COM 泄漏由单测 `test_heavy_prewarm_concurrent_with_fg_no_double_create_and_zero_leak` 验证）。
  - 退出守卫 `BG_PREWARM_ACTIVE` 仅包裹单次物化调用且 `recv_timeout(50ms)` 轮询 `is_submission_frozen()`，全量 WARP 与真卡 `COM_NATIVE_RELEASE_AUDIT` 均为 `workers_rem=(bg=0,flusher=0)`。
- **RX 9070 实测数据与因果结论**：
  - **后台预热开销与显存增量**：`prewarm_n = 23..64`、`prewarm_ms = 24.4..65.2 ms`（均值仅 **`1.04–1.13 ms/PSO`**），`skip_live=0`、`miss_skip=0`、`cold_miss=0`、`fail=0`。在 `WORLD_ANCHOR`（`anc0`，无交通随机波动）处，驱动私有显存 `dxgi_local - ledger_local` 由 Phase 2 `400.6 MiB`（`pso_live=1,589`）变为 `402.1 MiB`（`item1_city_walk_ledger`，`pso_live=1,614`，`+25` 条预热 PSO），**实际 Local VRAM 增量仅 `+1.5 MiB`（`~60 KiB/PSO`，严格 `< 5 MiB`）**。
  - **稳态 30s 窗口内 `>=5 ms` PSO 尖峰归零**：`item1_city_walk_diagoff`、`item1_city_walk_ledger` 与 `item1_drive_diagoff`（`2..32s`）的 30s 稳态 3D 窗口内均录得 **0 次 `>= 5 ms` 的 PSO 物化**，`lat_post_us p99` 由 Phase 2 的 `3,022 us` 降至 `2,105–2,665 us`。
  - **残余 `26–34 ms` `LoadPipeline` 离群项的决定性因果实证**：
    - 在无预热探针（`probe_city_walk_heavy` / `probe_drive_heavy`）中于 `t_anc ≈ 7.91s` 分别耗时 `26.1 ms` / `28.2 ms` 的 `ped_slod_tint:CS_RaytracingResolve`（Key A）与 `standard_2lyr_fabric_secmo:CS_RaytracingResolve`（Key B），经后台预热后实际耗时仅 **`~1.05 ms/PSO`**；
    - 但连续 5 趟递增预热（`prewarm = 0 -> 23 -> 30 -> 40 -> 64`）中，**无论哪一个 compute PSO 落到 `t_anc = 7.91s ± 0.02s`**（即 `TELEPORT_SETTLED` 之前 15–20 秒的自由漫游存档切换黑屏期，`draws_per_frame=2`、同 15 帧内集中爆发 `new_tex=402`、`dma_up=2,137`、`rb_cp=171/34.9 MiB`），都会被同一约 `~30 ms` 的 AMD 驱动 / WDDM 分配锁停顿计入 `LoadPipeline`（`item1_drive_diagoff` 中 `#6` 与 `#7` 两条线程甚至在完全同一毫秒 `50.016s` 同时返回，分别计 `29.48 ms` 与 `32.64 ms`）。
    - 因此 `lat_all_us/lat_post_us max` 的 `~28–34 ms` 离群项**并非特定重型着色器本身耗时，而是存档加载切换期（稳态 3D 游戏窗口外）的驱动竞争尖峰**，无法也不应通过继续扩大静态预热表消除。

| 趟次（RX 9070 1440p，`cap=4096`） | `prewarm_n` / `ms` / `DXIL MiB` | `lat_post p50/p99/max (us)` | 稳态 30s 内 `>=5ms` PSO | Avg ms/f (fps) | 1% low ms | `>33.3ms` | Local VRAM steady/peak (MiB) | WS steady/peak (MiB) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `item1_city_walk_diagoff_1440p`† | `23` / `24.4` / `2.85` | `426 / 2,665 / 34,251` | **0** | `20.17` (`49.57`) | `35.02` | `13`‡ | `9,587.2 / 9,672.4` | `12,641.6 / 12,972.3` |
| `item1_city_walk_ledger_1440p`† | `40` / `41.8` / `5.50` | `405 / 2,105 / 30,318` | **0** | `19.07` (`52.44`) | `30.45` | `1` | `9,824.6 / 9,850.0` | `12,607.6 / 12,936.7` |
| `item2_city_walk_lru4096_ab_1440p`† | `64` / `63.3` / `8.31` | `395 / 3,451 / 29,579` | **0** | `20.11` (`49.72`) | `34.69` | `7` | `9,905.8 / 9,922.3` | `12,635.9 / 12,965.2` |
| `item1_drive_diagoff_1440p`† | `30` / `34.0` / `4.21` | `416 / 4,329 / 32,642` | **0** (`2..32s`) | `20.29` (`49.27`) | `29.05` | `1` | `9,359.3 / 9,366.6` | `12,222.2 / 12,534.2` |

> **† 宿主机并发现象如实披露**：`22:28–22:56` 补测期间宿主机前台同时运行着用户游戏 `PetitPlanet`（`pid 26576`，占用 `1,602 MiB` RX 9070 显存与 ~15% CPU）及 `GameViewerServer`（`pid 40308`），使 GTA VI 可用 `DXGI budget_mb` 从 Phase 2（`21:38`）的 `15,419.5 MiB` 降至 `11,860.8 MiB`（`-3.55 GiB`），所有分位帧时间（`p10..p99`）同步上移约 `+0.8..+1.8 ms/f`；`cl_set_pso` 热路径代码与 `b06e4f3` 逐行一致（零改动），且同窗口内 `item2` 的 `cap=1024` vs `cap=4096` 紧邻对照完全在相同宿主负载下完成。‡ `item1_city_walk_diagoff` 中 `CapAfterSettle=30.0` 落在 `2..32s` 窗口内贡献了其中 1 帧 `37.86 ms`（`#18966`），后续所有跑测均改置 `CapAfterSettle=33.0`（稳态窗外）。

### 8.3 事项 2：真卡 PSO LRU 淘汰与重绑实证（`GTA6_PSO_LRU_CAP=1024`）

保持代码默认上限仍为 `4,096`，仅通过 `-ExtraEnv @{ GTA6_PSO_LRU_CAP = '1024' }` 在 `newgame` 与 `city_walk` 上进行真卡 A/B 压测：

| 趟次（RX 9070 1440p） | `cap` | `bound` 唯一 | `lru live/peak` | `lru_evicts` | `deferred_hot` | `rebind` 次数 | `lat_rebind_us` (`p50 / p95 / p99 / max`) | `cold_miss / fail / d3d12_err / mag` | Avg ms/f (fps) | 1% low ms | Local VRAM steady/peak |
|---|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|
| `item2_newgame_lru1024_1440p`（对照） | `4096` | `1,648` | `1,693 / 1,693` | `0` | `0` | `0` | — | `0 / 0 / 0 / 0` | `14.63` (`68.36`) | `33.56` | `8,022.0 / 8,046.4` |
| **`item2_newgame_lru1024_real_1440p`** | **`1024`** | `1,650` | `1,259 / 1,373` | **`2,473`** | `4,717` | **`2,018`** | **`67 / 291 / 518 / 2,409`** | **`0 / 0 / 0 / 0`** | **`14.60`** (`68.49`) | **`30.92`** | `8,337.7 / 8,360.0` |
| `item2_city_walk_lru4096_ab_1440p`（对照） | `4096` | `2,121` | `2,185 / 2,185` | `0` | `0` | `0` | — | `0 / 0 / 0 / 0` | `20.11` (`49.72`) | `34.69` | `9,905.8 / 9,922.3` |
| **`item2_city_walk_lru1024_real_1440p`** | **`1024`** | `2,215` | `1,534 / 1,683` | **`5,403`** | `6,998` | **`4,658`** | **`77 / 435 / 644 / 7,030`** | **`0 / 0 / 0 / 0`** | **`19.72`** (`50.71`) | **`34.72`** | **`9,566.0 / 9,591.7`** |

- **结论**：
  - 真实淘汰与 `retire::enqueue_pso` 延迟释放路径在 RX 9070 真卡上经受了 **`2,473`（`newgame`）与 `5,403`（`city_walk`）次淘汰 + `2,018` / `4,658` 次在线重绑**，全程 **0 崩溃、0 `DeviceRemoved`、0 `d3d12_errors`、0 `cold_miss`、0 `fail`、0 品红像素**，`COM_NATIVE_RELEASE_AUDIT` `workers_rem=(bg=0,flusher=0)`。
  - `8` 帧近用保护（`deferred_hot = 4,717 / 6,998`）准确防止在途 GPU 命令仍引用的活跃 PSO 被提前回收，而重绑 `ID3D12PipelineLibrary1::LoadPipeline` 的实测延迟极低（`p50 = 67–77 us`，`p99 = 518–644 us`），在紧邻同宿主负载 A/B 下**未引起可测量的平均帧耗时或 1% low 退化**（`city_walk`: `19.72 ms` vs `20.11 ms`；`newgame`: `14.60 ms` vs `14.63 ms`）。

### 8.4 事项 3：剩余 3 条基准路线覆盖（Diag-OFF 1440p 30s 稳态，默认 `cap=4096` + 事项 1 预热）

| 路线（1440p 1:1 RT ON） | Local VRAM steady / peak (MiB) | WorkingSet steady / peak (MiB) | Commit steady / peak (MiB) | `pso bound` / `prewarm` / `evicts` / `cold_miss` / `fail` | Avg ms/f (fps)† | 1% low ms (fps)† | `>33.3ms`† | 运行时搬运（`upring`/`big0`/`reup`/`desc`） | `d3d12_err` / `magenta` |
|---|---:|---:|---:|---|---:|---:|---:|---|---|
| `veg_walk` | **`8,991.9 / 9,063.5`** | **`11,551.0 / 12,400.6`** | `22,260.7 / 23,151.7` | `2,080 / 64 / 0 / 0 / 0` | `18.94` (`52.79`) | `29.73` (`33.63`) | `1` | 全 `0` | `0 / 0` |
| `coast_walk` | **`8,922.7 / 8,927.7`** | **`10,760.3 / 12,369.6`** | `21,373.3 / 22,942.4` | `2,050 / 64 / 0 / 0 / 0` | `17.00` (`58.81`) | `25.45` (`39.30`) | `1` | 全 `0` | `0 / 0` |
| `suburb_walk` | **`9,149.3 / 9,158.1`** | **`12,165.8 / 12,984.8`** | `23,011.9 / 23,790.7` | `1,988 / 64 / 0 / 0 / 0` | `19.81` (`50.49`) | `28.62` (`34.94`) | `2` | 全 `0` | `0 / 0` |

- 全 6 条路线（`newgame`、`city_walk`、`drive`、`veg_walk`、`coast_walk`、`suburb_walk`）均已在 RX 9070 真卡覆盖；3 条新路线在最高画质 1440p + RT ON 下 Local VRAM 均已压至 **`8.71–8.94 GiB`**、WorkingSet 稳态 **`10.51–11.88 GiB`**（峰值 `< 12.7 GiB`），且运行时搬运量全部为 `0`。

### 8.5 事项 4：回归帧（`"是为了我妈才偷的"`）画质一致性客观复核

在 `item4_newgame_pacer30_burst_1440p`（`PresentPacer=30`、默认 `cap=4096`）上以 `0.08 s` 步长连续捕获 `t_anc = 50.20..51.80 s` 共 **21 帧**（全部 `2560×1440`、`magenta = 0`），并与 Phase 0/1/2 的 `t51.0s` 参考帧逐帧计算全帧与分区域 PSNR / MAE：

| 对比组 | 最佳对齐帧（偏移 `Δt`） | 全帧 PSNR | 全帧 MAE | `|diff|>15` 像素占比 | `LETTERBOX` PSNR | `BG_LEFT` PSNR | `SUBTITLE` PSNR | `CHAR_FG` PSNR |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| 未对齐参考：`p2 (t51.0s)` vs `base (t51.0s)` | `Δt = 0.00 s`（旧报告） | `26.2 dB` | `~5.1` | `~12.5%` | `99.00 dB` (`p2 vs p1`) | `40.55 dB` (`p2 vs p1`) | — | `24.31 dB` (`95.5%` 差异落于角色前景) |
| **相位对齐：`Followup` vs `Base (out_f14970)`** | **`out_f03011_t50.7s.png`（`Δt = -0.30 s` / -9 帧）** | **`32.36 dB`** | **`2.88`** | **`6.64%`** | `39.60 dB` | `29.26 dB` | `32.90 dB` | **`33.29 dB`** |
| **相位对齐：`Followup` vs `Phase 1 (out_f14957)`** | **`out_f03013_t50.8s.png`（`Δt = -0.23 s` / -7 帧）** | **`31.83 dB`** | **`3.12`** | `8.85%` | `38.35 dB` | `29.06 dB` | `31.43 dB` | **`32.66 dB`** |
| **相位对齐：`Followup` vs `Phase 2 (out_f15234)`** | **`out_f03020_t51.0s.png`（`Δt = 0.00 s` / 0 帧）** | **`32.19 dB`** | **`2.89`** | **`6.38%`** | `40.90 dB` | `29.01 dB` | `32.53 dB` | **`33.16 dB`** |

- **客观结论**：Phase 2 去除 74k 急迫 PSO 启动并在 `WORLD_ANCHOR` 附近按需物化前 ~1,175 条 PSO，使 `WORLD_ANCHOR` 相对过场动画时间轴漂移约 **`0.30 s`**（30 fps 下 9 帧）。按 `-0.30 s` 精确对齐动画相位后，全帧 PSNR 立即回升至 **`32.36 dB`（`MAE=2.88`，角色前景 `33.29 dB`）**，甚至高于此前 `p1 vs base` 的 `31.0 dB`；同时静态区域掩码（`p2 vs p1` `LETTERBOX=99.00 dB`、`BG_LEFT=40.55 dB`、`95.5%` 的 `|d|>15` 像素位于动态角色前景）双重确证**零渲染/画质回归**。

### 8.6 事项 5：`pe_relinker --release` 既有单测失败根因与修复（`34cdd2f`）

- **反汇编确认补丁本身 100% 正确**：使用 Capstone 反汇编原始只读 `game_scarlett_master.exe`（`0x050ecc40..0x050ecd45`）确认：`0x050ecc4a` 实机函数序言已完整保存 `xmm6`（`vmovaps [rbp+0x20], xmm6`），且 `resume_rva = 0x050eccf8` 之后的 `0x050ecd27` 立即覆写 `ymm6`；`emit_f10_mat_decay_exp_impl`（`0x050ecccc..0x050eccf8`）覆写 `xmm6` 完全安全。
- **失败根因**：单测 harness（`tools/pe_relinker/src/r68_p2_tail_patches.rs:716-739`）把补丁段包装成 `extern "win64" fn` 直接调用，但未在测试包装序言/尾声中保存/恢复 Win64 ABI callee-saved 的 `xmm6`；`--release` 下 LLVM 将测试循环局部变量 `dt` 保存在 `xmm6`，被补丁内的 `vmovd xmm6, 1.0f` 覆写后导致 Rust 端参考值 `(-dt / t_fade).exp()` 误算为 `exp(+1.0/1.666666) = 1.82211912`（而补丁自身返回值 `got = 0.98019868` 完全精确）。
- **修复与验证**：仅在测试包装器序言/尾声添加 `sub rsp, 0x18; vmovdqa [rsp], xmm6` / `vmovdqa xmm6, [rsp]; add rsp, 0x18`，**R68 补丁机器码零字节改动**；`cargo test --release --offline --locked -p pe_relinker` 与 debug 模式均 **`25/25 PASS`**。

### 8.7 终态门禁、架构守卫与未测试边界自查

- **单元测试**：`cargo test --release --offline --locked -p gta6_native -p gta6_platform -p pe_relinker` 全绿（`37 + 10 + 25 = 72/72 PASS`）。
- **WARP 门禁**：最终 `gta6_native.dll` 通过 Wave32 WARP 75s Debug+GBV（`build/runs/mem_tier1_followup/warp_final_75s`，`WinSta0\gta6-bench`）：`ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`、`prewarm_n=1`、`workers_rem=(bg=0,flusher=0)`。
- **`bridge_guard`（终态）**：`--check-inventory` PASS（`4B=318`、`5B=1,322`），`runtime/` 总行数 **`84,882`**（相对 Phase 2 `84,133` 净增 `+749` 行，含 167 行新单测与 34 条实测重型 PSO 数据表；`minidump.rs=183, native=75,409, platform=9,290`），**桥特征标记总数维持 `5`**（`DepthUavBlitter: 5`）、虚拟盘符桥 `0`、Xbox 导出 `0`、EXE 补丁 `1,322`、R2 剩余 `2`。最终工作树部署 `gta6_native.dll` SHA-256：`83A05FA30142D9DA4EC8DEDB8C8B1D91001BA1780AE732A1FC21584A2071F326`（仅部署于 `<repo>-mem-audit\{assets,build,build\assets_warp_w32}`）。
- **更新后的未测试边界（如实披露）**：
  1. 本轮 `22:28–22:56` 补测受宿主机并发运行 `PetitPlanet`（`1.6 GiB` VRAM + ~15% CPU）影响，`DXGI budget_mb` 降低 `3.55 GiB`，绝对帧耗时较空载宿主机偏高约 `+0.8..+1.8 ms/f`；空载宿主机下的全路线绝对帧率可待宿主机空闲后单趟复核（但 Phase 2 空载基准已验证 `city_walk 18.27 ms` / `drive 18.43 ms`，且本轮同载 A/B 已证明重型预热与 `cap=1024` 淘汰均无热路径退化）。
  2. `drive` 路线 `15..45s` 与 `2..32s` 稳态窗在本轮补测均已记录，但 `city_center_move` 未单独补跑（已由 `city_walk`、`veg_walk`、`coast_walk`、`suburb_walk`、`drive`、`newgame` 覆盖 6 条路线）。
  3. 8 GiB 物理显存显卡与 16 GiB 物理内存宿主机的硬边界压测仍属硬件外部边界，当前全路线 1440p 最高画质 Local VRAM 为 `8.0–9.6 GiB`、WorkingSet 为 `10.5–12.7 GiB`（后续若推进 Tier 2 需额外评估）。
  4. `t_anc ≈ 7.91s` 处约 `28–34 ms` 的存档切换期 `LoadPipeline` 驱动锁竞争尖峰（位于稳态 3D 窗口外）已明确归因但未消除；该尖峰不影响进入稳态后的 3D 帧时间。

---

## 9. 合入 `master` 与主仓复验（第 69 轮，零功能改动）

> 回滚 tag：`pre-r69-mem-tier1-merge`（打在 `35aac04`）；合并方式：`git merge --ff-only audit/ram-vram-8g-16g`（无改写历史、快进 `35aac04..00ef301` 共 10 个提交，零额外功能改动、零 Tier 2 / XSS 改动、零 R60–R68 时间步长或 R63/R64/R68 着色器改动，Tier 1 默认开关全部维持原样）。原始主仓复验证据位于 `build/runs/r69_mem_tier1_merge/`。

### 9.1 合并核对、主仓重建产物与哈希说明

- **合入范围（`35aac04..00ef301`，25 文件 `+4,471 / -680`）**：`7d239f9`、`0335501`、`d5aea90`、`8b1002c`、`2c183e2`（Phase 1）、`b06e4f3`（Phase 2）、`bdcc2ce`、`34cdd2f`、`b16468d`、`00ef301`。改动目录严格限于 `runtime/native/`、`runtime/platform/src/pc_bink.rs`、`tools/pe_relinker/src/{r2_10_patches,r68_p2_tail_patches}.rs`、`tools/arch_guard/bridge_guard.py`、`scripts/{boot_test,run_safe_diag}.ps1`、`docs/native/`；未动 `scripts/play_gta6.ps1`、未动原始 Xbox 文件、未入库构建产物或转储文件。
- **单测**：`cargo test --release --offline --locked -p gta6_native -p gta6_platform -p pe_relinker` → **`37 + 10 + 25 = 72/72 PASS`**（见 `task-7744` 日志）。
- **主仓确定性重建与部署哈希**（`build/runs/r69_mem_tier1_merge/deployed_hashes.txt`）：

| 产物 | 部署位置 | 大小 (B) | 主仓 SHA-256 | 对照核验 |
|---|---|---:|---|---|
| `gta6pc.exe` | `assets/`、`build/assets_warp_w32/` | `120,244,736` | `9A234FCCA6672B78B953FF70C70B18BE852647417EBD6AFB4F0872EBDFD62E5F` | **2-pass 一致且与分支逐字节一致**（1,322 补丁，3 处 `SetPipelineState` 改 `CallExport`） |
| `gta6_native.dll` | `assets/`、`build/`、`build/assets_warp_w32/` | `4,104,192` | `12ECB0928C82381F2CE5A6994BE2F1EEA012CE17A770F6AE499446B02591D182` | 归一化源码与分支 100% 相同；差异仅来自 PE `TimeDateStamp`（`0x6b294285` vs `0x6b2936fb`）、worktree 换行符（LF/CRLF）及 `[profile.release]` `lto="thin" / codegen-units=4` 并行代码布局（`.text` `+3,040 B`） |
| `gta6_platform.dll` | `assets/`、`build/`、`build/assets_warp_w32/` | `1,186,304` | `533B5D9C5F89453B4FB238BDFAB87DF003A8EE5CCCF9D1C9A670E1EBE8F35BE8` | 各 PE 节字节数与分支完全一致，仅 `TimeDateStamp`（`0x6b29429f` vs `0x6b2921cc`）与构建路径不同 |
| `shaders.rpf` | `assets/` | `679,144,480` | `FD21F37736227D62E7789608274B9892064E0F6643352629B96220E23FF7963D` | **与 R68 逐字节未变** |
| `shaders.w32.rpf` | `assets/` | `693,824,544` | `10931EDCCF5DDCB664E4A8CDECF76643EBC2D5631B09F140B9BE8DB132FA4D86` | **与 R68 逐字节未变** |
| `pc_rpf9_signatures.tsv` | `assets/` | `80,987` | `756074FC3906965D648E62008B40362605737E0B2429AE66A1F68E01567FF865` | **与 R68 逐字节未变** |

### 9.2 主仓门禁（PSO `--check` + Wave32 WARP 75s Debug+GBV）

全部经 `<gpu-queue>/queue.ps1 -Run -Owner native-port` 与隐藏桌面 `WinSta0\gta6-bench`（`verified=HDESK+PEB`）执行，证据位于 `build/runs/r69_mem_tier1_merge/step4_pso_warp/`：

- **PRE / POST 显卡体检**：`hc_pre` `0.04 ms PASS`、`hc_post` `0.01 ms PASS`、`hc_post_armed` `0.01 ms PASS`。
- **PSO 缓存 `--check`**：`pso_prewarm.exe --wave 64 --check` 实测 **`build\pso_cache_w64_v6.bin: CS=2648/2648 (miss=0) GM=93808/93808 (miss=0)`**（另复核 WARP `pso_cache_warp_w32_v6.bin`：`GM=93808/93808 miss=0`、`CS=1373/2648`，余 1,275 条为 WARP 软件层固有不支持的硬件特性 CS，与 R68 相同）。
- **Wave32 WARP 75s Debug+GBV**（`GTA6_D3D12_DEBUG=1` + 真实 **`GTA6_GBV=1`**，`Config: debug=true gbv=true`，运行 `build\assets_warp_w32\gta6pc.exe`）：
  - **首趟冷落盘（`step4b_warp_75s`）**：`ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`、`bound=6, cold_miss=0, fail=0`、`workers_rem=(bg=0,flusher=0)`，并于退出前自动落盘 `build\pso_heavy_keys_warp_w32_v6.tsv`（`1 entries`）。
  - **次趟武装预热（`step4c_warp_armed`）**：`ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`、`NativePipeline Heavy PSO Prewarm armed: targets=1 (seed=0, disk=1)`、**`prewarm_n=1 (5.3 ms, 28,772 B)`**、`bound=5, lru=(live=6, peak=6, evicts=0), cold_miss=0, fail=0`、`lat_all_us max=2,234 us`（由冷趟 `19,280 us` 降至 `2.23 ms`）、**`workers_rem=(bg=0,flusher=0)`**、`Test-Path build\WARP_ONLY == False`。

### 9.3 RX 9070 `2560×1440` 6 路线主仓验收（8 趟，1:1 RT ON）

> **宿主机状态如实披露（非完全空载）**：`23:25–23:40` 跑测期间用户宿主机后台持续驻留 `PetitPlanet`（`pid=26576`，WS `3.02–3.37 GiB`，RX 9070 Local VRAM `1,270.6–2,311.8 MiB`，单核 CPU 占用 `~58%` / GPU Copy 引擎 `0.5–1.7%`）与 `GameViewerServer`（`pid=40308`，WS `125 MiB`，VRAM `150.7–195.7 MiB`）。虽进程启动瞬间 `AdapterCaps [HARDWARE]` 报告 `Budget=15.06 GiB (15,421.4 MiB)`，但进入 3D 后 WDDM 动态收紧了 GTA VI 可用预算——`city_walk_ledger_1440p` 实测稳态 `DXGI budget_mb` 降至 **`10,842.8 MiB`（`WORLD_ANCHOR`）/ `10,999.0 MiB`（`SETTLE_AUTO_EXIT`，较空载 `15,419.5 MiB` 缩水 `-4.32 GiB`）**。全部 8 趟均经 `queue.ps1`、`WinSta0\gta6-bench` `3/3 HDESK+PEB`、PRE/POST `gpu_healthcheck 100 PASS (0.01–0.05 ms)`、8/8 `PRE==POST` 锁定哈希一致、`ExitCode=0`、`d3d12_err=0`、`cold_miss=0`、`fail=0`、`evicts=0`、`workers_rem=(bg=0,flusher=0)`、`magenta=0`、运行时搬运量（`upring`/`big0_cp`/`reup`/`dc`/`nat_desc`/`fg_fresh_pso`）全 `0`、`WARP_ONLY=False`（分析脚本 `build/runs/r69_mem_tier1_merge/{analyze_r69.py,audit_spikes.py}` → `r69_summary.json`）。

| 趟次（RX 9070 1440p，Diag-OFF 除非注明） | `DXGI budget_mb`（启动 / 稳态） | Local VRAM steady / peak | WS steady / peak | `pso bound` / `prewarm` / `evict` / `cold` / `fail` | 30s 稳态 Avg ms/f (fps) | 1% low ms (fps) | `>33.3ms` (max ms) | `vm_warm` / `rtas_sb` (MiB) |
|---|---:|---:|---:|---|---:|---:|---:|---:|
| `newgame_unlocked_1440p` (`t_anc 15..45s`) | `15,421.4` / —† | `7,642.3 / 7,772.0 M` (`7.46 / 7.59 GiB`) | `10,943.7 / 11,568.0 M` (`10.69 / 11.30 GiB`) | `1,617 / 23 / 0 / 0 / 0` | **`14.48`** (`69.05`) | `35.09` (`28.50`) | `8`‡ (`58.87`) | `111.9 / 0.0` |
| `newgame_pacer30_1440p` (`30:3d`, `15..45s`) | `15,421.4` / —† | `8,277.0 / 8,368.5 M` (`8.08 / 8.17 GiB`) | `10,997.7 / 11,486.5 M` (`10.74 / 11.22 GiB`) | `1,643 / 32 / 0 / 0 / 0` | **`33.33`** (`30.00`) | `34.06` (`29.36`) | — (`34.55`) | `126.4 / 0.0` |
| `city_walk_unlocked_1440p` (`t_set 2..32s`) | `15,421.4` / —† | **`9,701.6 / 9,734.4 M`** (**`9.47 / 9.51 GiB`**) | `12,737.6 / 13,101.1 M` (`12.44 / 12.79 GiB`) | `2,168 / 40 / 0 / 0 / 0` | `20.08`† (`49.81`) | `33.89`† (`29.51`) | `9`† (`37.41`) | `94.6 / 100.9` |
| `city_walk_ledger_1440p` (`VramLedger+MemStats`) | `15,419.5` / **`10,999.0`** | **`9,904.1 / 9,921.8 M`** (**`9.67 / 9.69 GiB`**) | `12,771.8 / 13,188.7 M` (`12.47 / 12.88 GiB`) | `2,201 / 47 / 0 / 0 / 0` | `20.11`† (`49.73`) | `33.08`† (`30.23`) | `4`† (`37.95`) | `87.6 / 109.7` |
| `drive_unlocked_1440p` (`t_set 15..45s`) | `15,421.4` / —† | **`9,037.8 / 9,103.0 M`** (`8.83 / 8.89 GiB`) | `12,026.0 / 12,509.1 M` (`11.74 / 12.22 GiB`) | `2,086 / 60 / 0 / 0 / 0` | **`18.91`** (`52.87`) | `33.51`† (`29.84`) | `6`† (`46.54`) | `93.7 / 126.6` |
| `veg_walk_unlocked_1440p` (`t_set 2..32s`) | `15,421.4` / —† | **`8,799.9 / 8,883.7 M`** (`8.59 / 8.68 GiB`) | `11,466.4 / 12,389.4 M` (`11.20 / 12.10 GiB`) | `2,043 / 64 / 0 / 0 / 0` | **`18.46`** (`54.18`) | `30.31` (`32.99`) | `4`† (`47.48`) | `94.4 / 126.1` |
| `coast_walk_unlocked_1440p` (`t_set 2..32s`) | `15,421.4` / —† | **`8,985.1 / 9,051.4 M`** (`8.77 / 8.84 GiB`) | `10,789.9 / 12,427.8 M` (`10.54 / 12.14 GiB`) | `2,030 / 64 / 0 / 0 / 0` | **`17.26`** (`57.95`) | `27.21` (`36.75`) | `2` (`37.53`) | `56.5 / 122.4` |
| `suburb_walk_unlocked_1440p` (`t_set 2..32s`) | `15,421.4` / —† | **`9,276.3 / 9,283.7 M`** (`9.06 / 9.07 GiB`) | `12,218.6 / 12,858.3 M` (`11.93 / 12.56 GiB`) | `2,033 / 64 / 0 / 0 / 0` | `20.06`† (`49.85`) | `29.43` (`33.98`) | `1` (`44.52`) | `108.0 / 119.9` |

> 注：`drive_unlocked_1440p` 另按 `t_settle 2..32s` 窗口统计为 `19.10 ms/f (52.35 fps) / 1% low 27.47 ms / >33.3=1 (max 41.12 ms)`；`newgame_unlocked_1440p` 按 `t_anc 20..50s` 为 `14.58 ms/f (68.60 fps) / 1% low 34.60 ms / >33.3=7`。
> **账本核对（`city_walk_ledger_1440p`）**：`dxgi_local_mb=9,907.6M`、`ledger_local_mb=9,349.4M`、**`unattrib_local=558.2 MiB`**（Phase 2 `544.4 MiB`，差异 `+13.8 MiB` 对应 `pso_live=2,250` 较 Phase 2 `2,198` 多 `+52` 条）、`warm_cache=87.6 MiB`（≤ Phase 2 `92.0 MiB` 与 `128 MiB` 上限）、`rtas standby=109.7 MiB`（≤ Phase 2 `123.4 MiB` 与 `128 MiB` 上限）、`cmd_alloc_live=508`、`qh_live=9`、`native_rtas_gate_reject=(new=0, keep=0)`。
> **‡ 稳态窗内 PSO 与慢帧逐帧归因（`audit_spikes.py`）**：
> 1. **`newgame_unlocked` 首趟冷盘过场切景（`t_anc=23.87 s`，帧 `#15317/#15318/#15325/#15329`，`max=58.87 ms`）**：因本趟为主仓首次运行 `pso_heavy_keys_w64_v6.tsv` 尚未生成（`disk=0`，仅武装静态种子 `23` 条），切景并发 `new_tex=1,062` 时 4 条未入静态表的 PSO 在同一壁钟秒 `72.72 s` 并发返回 `31.12–32.54 ms`（`comp 49f1db8e... bp_id=51829 31.29ms`、`mesh 237add98... bp_id=61702 31.12ms`、`mesh 0535b15e... bp_id=60546 31.83ms`、`mesh c5b05428... bp_id=61207 32.54ms`）；写入磁盘后，次趟 `newgame_pacer30`（`disk=9, targets=32`）在 `15..45s` 稳态窗内 `>=5 ms` PSO 归零（`max=34.55 ms`）。
> 2. **其余 6 趟稳态窗内无任何 `>=20 ms` PSO 尖峰**：`city_walk`（Diag-OFF + Ledger）、`veg_walk`、`coast_walk`、`newgame_pacer30` 稳态窗内 **`>=5 ms` PSO 均为 `0` 次**；`drive`（`comp 964d66be... 5.18ms`）与 `suburb_walk`（`mesh 6b08c84f... 5.77ms`）各仅 1 次刚过 `5 ms` 且未触发 `>33.3 ms` 帧；全部 7 条 `26.6–33.2 ms` 离群 `LoadPipeline` 仍落于 `t_anc ≈ 7.90–7.92 s` 存档切换黑屏期（稳态窗外）。`city_walk`/`drive`/`veg_walk`/`coast_walk`/`suburb_walk` 稳态窗内 `>33.3 ms` 帧对应 `d_fg_disk_hit` 仅 `+0/+0.0 ms .. +10/+3.4 ms`（如 `suburb_walk #18367 44.52ms` 与 `drive #19865 44.90ms` 均 `d_fg_disk_hit=+0/+0.0ms`），主因为宿主机并发 `PetitPlanet` 挤压 `DXGI budget` 至 `11.0 GiB` 与背景 CPU/WDDM 竞争。

### 9.4 固定回归帧（`"是为了我妈才偷的"`）双口径客观复核与 3D 截图目检

在 `newgame_unlocked_1440p` 与 `newgame_pacer30_1440p` 上均捕获 `t_anc = 50.20..51.80 s`（步长 `0.08 s`）共 **21 帧**（合计 42 张 `2560×1440` PNG，全部 `magenta = 0`），同时给出直接 `t51.0s` 口径与相位对齐口径（对照组：R68 锁定帧 `out_f14773_t51.0s.png` / `out_f14194_t51.0s.png` 及 Xbox 实机图）：

| 趟次与口径 | 对齐帧（`Δt`） | vs Xbox PSNR / MAE | vs R68 PSNR / MAE | vs R68 `|diff|>15` | `LETTERBOX` | `BG_LEFT` | `SUBTITLE` | `CHAR_FG` |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `newgame_unlocked` 直接 `t51.0s` | `out_f17075_t51.0s.png` (`0.00 s`) | `20.29 dB / 11.58` | `21.46 dB / 10.61` | — | `34.50 dB` | `26.59 dB` | `26.69 dB` | `18.82 dB` |
| **`newgame_unlocked` 相位对齐 vs R68** | **`out_f17047_t50.4s.png` (`-0.60 s`)** | — | **`32.54 dB / 2.94`** | **`6.26%`** | **`39.68 dB`** | **`29.96 dB`** | **`29.85 dB`** | **`33.44 dB`** |
| **`newgame_unlocked` 相位对齐 vs Xbox** | **`out_f17051_t50.5s.png` (`-0.50 s`)** | **`24.74 dB / 3.81`** | — | `3.21%` | `21.67 dB` | `30.28 dB` | `15.84 dB` | `29.90 dB` |
| `newgame_pacer30` 直接 `t51.0s` | `out_f14722_t51.0s.png` (`0.00 s`) | `22.09 dB / 8.39` | `24.47 dB / 7.37` | — | `35.33 dB` | `26.37 dB` | `24.86 dB` | `22.47 dB` |
| **`newgame_pacer30` 相位对齐 vs R68** | **`out_f14710_t50.6s.png` (`-0.40 s`)** | — | **`32.05 dB / 2.28`** | **`3.17%`** | **`44.42 dB`** | **`29.99 dB`** | **`28.52 dB`** | **`32.05 dB`** |
| **`newgame_pacer30` 相位对齐 vs Xbox** | **`out_f14715_t50.8s.png` (`-0.20 s`)** | **`24.48 dB / 4.43`** | — | `7.00%` | `21.62 dB` | `29.17 dB` | `15.70 dB` | `29.14 dB` |

- **结论与目检**：相位对齐后，不锁帧与 Pacer30 对 R68 均达 **`32.54 dB / MAE 2.94`** 与 **`32.05 dB / MAE 2.28`**（角色前景 `33.44 / 32.05 dB`、黑边 `39.68 / 44.42 dB`），对 Xbox 分别达 **`24.74 dB / MAE 3.81`** 与 **`24.48 dB / MAE 4.43`**（均不低于 R68 基线 `24.33 / 24.35 dB`）。已目检全部 5 张户外 3D 路线截图（`city_walk`/`drive`/`veg_walk`/`coast_walk`/`suburb_walk`）与 4 张 `newgame` 回归截图，均为原生 `2560×1440` 清晰画质、RT 光照反射完整、零品红/黑屏/缺失材质。

### 9.5 架构守卫（主仓终态 `bridge_guard.py`）

- `python -X utf8 tools/arch_guard/bridge_guard.py --check-inventory`：**PASS（退出码 `0`，`4B 318`、`5B 1,322`）**。
- `python -X utf8 tools/arch_guard/bridge_guard.py --report`：
  - `runtime/` 总行数：**`84,882`**（`minidump.rs=183, native=75,409, platform=9,290`）；
  - 桥特征标记总数：**`5`**（`DepthUavBlitter: 5`）；虚拟盘符桥 `0`；Xbox 风格导出 `0`；
  - EXE 补丁：**`1,322`**（改调导出 `420`、返回常量 `160`、RawBytes/EmitStub `742`；离线禁用 `40`）；`R2 剩余 = 2`。

### 9.6 第 69 轮强制自审（Self-Audit）

| 结论 | 性质（实测 / 推算 / 未测） | 证据文件 / 行号 / 地址 |
|---|---|---|
| 快进合入 `00ef301`、3 处 `SetPipelineState` 改调 `gta6_native_cl_set_pso`、默认开关未变 | **实测** | `git log 35aac04..00ef301`、`tools/pe_relinker/src/r2_10_patches.rs:254-278`、`runtime/native/gta6_native.def:214`、`runtime/native/src/{pipeline.rs,safety.rs}` |
| 主仓 `gta6pc.exe` 2-pass 一致且与分支逐字节一致（`9A234FCC...D62E5F`）；DLL 差异仅源于时间戳/换行/ThinLTO 布局 | **实测** | `build/runs/r69_mem_tier1_merge/deployed_hashes.txt`、PE header 对比（`.text 3,205,800 vs 3,202,760`、`TimeDateStamp 0x6b294285 vs 0x6b2936fb`、`lf_norm=True`） |
| 单测 `72/72 PASS`、`pso_prewarm --wave 64 --check` `CS=2648/2648, GM=93808/93808, miss=0` | **实测** | `task-7744.log`、`build/runs/r69_mem_tier1_merge/step4_pso_warp/prewarm_w64_check.stdout.log` |
| Wave32 WARP 75s 真实 `debug=true gbv=true` `total=0`、`prewarm_n=1`、`workers_rem=(bg=0,flusher=0)` | **实测** | `build/runs/r69_mem_tier1_merge/step4_pso_warp/warp_w32_75s{_armed,}_native.log` |
| 6 路线 8 趟 RX 9070 Local VRAM 降至 `7.46–9.67 GiB`（`city_walk 9.47/9.51 GiB`），搬运/`cold_miss`/`fail`/`d3d12_err`/`magenta` 全 `0` | **实测** | `build/runs/r69_mem_tier1_merge/r69_summary.json`、`build/runs/r69_mem_tier1_merge/rx9070/*/gta6_native.log` |
| `city_walk_ledger` `unattrib_local=558.2M`、`warm_cache=87.6M`、`rtas_sb=109.7M`、`DXGI budget=10,999.0M` | **实测** | `build/runs/r69_mem_tier1_merge/rx9070/city_walk_ledger_1440p/gta6_native.log` (`VRAM_LEDGER_SUMMARY` / `MEM_BREAKDOWN`) |
| `newgame_unlocked` `t_anc=23.87 s` 4 线程并发 `31.1–32.5 ms` 归因于主仓首趟冷盘切景，落盘后 `newgame_pacer30` 归零 | **实测** | `build/runs/r69_mem_tier1_merge/audit_spikes.py` 输出（`bp_id=51829/61702/60546/61207`） |
| 回归帧相位对齐 vs R68 `32.54 / 32.05 dB`、vs Xbox `24.74 / 24.48 dB`（零画质回归） | **实测** | `build/runs/r69_mem_tier1_merge/r69_summary.json`、`rx9070/newgame_*_1440p/captures/*.png` |
| 主仓**纯空载宿主机**下的 6 路线绝对均帧与 1% low / `>33.3 ms` | **未完全满足空载条件** | 本轮跑测全程宿主机后台存在用户进程 `PetitPlanet (pid=26576, 1.27–2.31 GiB VRAM)` 与 `GameViewerServer`，导致稳态 `DXGI budget_mb` 降至 `10,999 MiB`、`city_walk` 均帧 `20.08 ms/f`（相对空载 R68 `19.35 ms/f` 偏高 `+0.73 ms`）且 `city_walk`/`drive`/`veg_walk` `>33.3 ms` 偏高；待宿主机彻底关闭后台游戏后可复验纯空载绝对帧耗时 |
| 其余未测边界 | **未测** | ① `city_center_move` 未跑；② 8 GiB 物理显存卡 / 16 GiB 物理内存宿主机硬边界未测；③ `t_anc ≈ 7.91 s` 存档切换期 `~27–33 ms` 驱动锁尖峰位于稳态窗外未消除；④ Tier 2 / XSS 未实施。 |

---

## 10. 2026-12-23 续轮：纯原生显存/内存释放与加载机制优化（回滚 tag `pre-mem-release-opt` = `8edd3ad`）

> **硬红线（2026-12-23）**：**绝不启用任何 Xbox Series S（XSS）配置（`0x06186250`/`0x02479690` 等），绝不做任何画质、流送预算、纹理 mip 档位、RTAS 质量/软上限或分辨率降级，不新增画质/低显存降质菜单。** 本轮全部显存与内存节省均来自纯原生 Windows/D3D12 的**释放机制、粒度细化、按需驱逐与实时压力驱动的空闲池/缓存收缩**；验收维持 `2560×1440` 1:1 原生最高画质（RT ON）、零新增桥特征标记（`5 -> 5`）、零新增 EXE 补丁（`1,385 -> 1,385`）、零厂商渲染分支。证据目录：`build/runs/r_mem_release_opt/{base_8edd3ad,after_opt,warp_w32_75s_gbv}/`。

### 10.1 核心机制改动（纯原生后端 + 诊断，零桥）

1. **`runtime/native/src/mem_pressure.rs` [新增] + `present.rs` + `mem_stats.rs`**：每 ~30 帧查询真实 DXGI `LOCAL`/`NON_LOCAL` 与 `GlobalMemoryStatusEx()`，带滞回带输出 `Normal/Moderate/High/Critical` 四级压力信号，**仅驱动空闲池与缓存收缩**（从不降画质，且向 `dxr::sync_pressure_state` 仅传递真实 DXGI 超预算信号，诊断阈值 `GTA6_DIAG_PRESSURE_BUDGET_MB` 绝不触发 `RTAS_SOFT_CAP` 降级）；NonLocal 触发按 VRAM 使用率门控（`>=65%/1400M`、`>=75%/1800M` 或绝对 `>=2200M/3072M`），确保 16 GB 显卡正常 3D 稳态零误触发震荡。
2. **4 KiB 小纹理池 + 16 MiB 分级纹理池 + 8 MiB 稀疏瓦片池（`runtime/native/src/tex_cooked.rs`）**：
   - 新增 `SmallTexPool`（`4 MiB` 堆、`D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT = 4096`，经 `GetResourceAllocationInfo` 验证对齐后放置 `< 64 KiB` 烘焙纹理，根除小纹理强制 64 KiB 对齐造成的 ~1.3–1.4 GiB 内部膨胀）；
   - `PlacedTexPool` 由单一 `64 MiB` 缩至 **`16 MiB` 双尺寸分级**（`Med <= 1 MiB` / `Large 1..4 MiB`，`> 4 MiB` 独立 Committed）；`TilePool` 由 `64 MiB` 缩至 **`8 MiB`**（128 瓦片），`DirectLinearPipe` 缩至 `16 MiB`（`4×4M`），`SPARE_PLACED_HEAP` 缩至 `16 MiB` 且仅 `Normal` 态保留；`trim_idle_heaps_for_pressure` 在中高压释放全部空闲/备胎堆、排空 `MappedUploadPool` 并收紧 `SparseResPool` 上限（`1024/512/256/128`）。
3. **16 MiB 3 类隔离 `DefaultSlab` + 32 MiB `UploadSlab` + 16 MiB `PlacedBuf`（`runtime/native/src/buffer.rs`）**：
   - `DEFAULT_SLAB_SIZE 64 -> 16 MiB`（`MAX_ALLOC 2 MiB`, `MAX_FAST_SLABS=1024`），拆分为 `Small (<=64 KiB)` / `Medium (64 KiB..2 MiB)` / `Sidecar (<=2 MiB)` 三个隔离等级 + 最满 slab / 最紧空洞最佳适配；`UPLOAD_SLAB_SIZE 64 -> 32 MiB`、`PLACED_BUF_HEAP 64 -> 16 MiB`；空闲保底下限 `Normal=1 / Moderate+=0` 并支持压力修剪（含 `DedBufRecyclePool`）。
4. **16 MiB 最佳适配 `RtasPool` + Sidecar 随 BLAS 淘汰同步释放（`runtime/native/src/{dxr.rs,dxr_geom_sidecar.rs}`）**：
   - `RTAS_SLAB_BYTES 64 -> 16 MiB`（`MAX_SUBALLOC 4 MiB`, `MAX_FAST_RTAS_SLABS=256`）+ 最佳适配 + 压力态空 slab 全退；`StaticBlasLru` standby 按压力缩容（`Normal: base / Moderate: <=64M / High: <=32M / Critical: 0`）；
   - `unlink_sidecar_vas` 在 BLAS 淘汰且引用归零后回调 `dxr_geom_sidecar::evict_uploaded_static_by_vas`（仅静态 `vb_float3_va != 0` 且 `cur_frame - last_touch >= 16`，绝不触碰动态蒙皮 IB），实测 `[A4]` 累计真驱逐 **`11,561`** 条闲置几何侧车。
5. **R6 稀疏 `.ttpf` 页后台 `MEM_DECOMMIT`（`runtime/native/src/{vmem.rs,tex_cooked.rs}`）与 RPF9 安全边界实证**：
   - 新增 `GTA6_R6_MODE=decommit|discard|off`（默认 `decommit`）、零 ABA `VMEM_R6_PENDING_BITMAP` 与严格内嵌 64 KiB 整页计算 `r6_interior_va_range`，由专用后台线程 `gta6-vmem-r6` 按严格锁序（`Level 1 VMEM_OS_LOCK -> Level 3 VMEM_UNMAP_RWLOCK.write`）执行 `VirtualFree(MEM_DECOMMIT)`，并同步收紧 `warm_cache` 上限（`128/64/16/0 MiB`）；
   - **关键反汇编定界**：首趟对 RPF9 `grcTexture` 开启 R6 时在 `doomsday.exe+0x53b09f4` 触发 `0xC0000005` 读违例；只读反汇编 `game_scarlett_master.exe` 确证 `0x53b09f0` 为 CPU BC1 块解码器（`0xfb1e8b -> 0x1f2ca6 -> 0x53b09f0`），由 `0x1f2960` 经 `sga_get_cpu_addr (0x4fd2940)` 懒取 `Pool1` 地址（全 EXE 共 **17** 处 `0x4fd2940` 调用 + `grcTexture::Lock 0x2913410` **34** 处调用，因 Xbox UMA 均未标 `cpu_access`）。因此 RPF9 `grcTexture` 必须保留 `Pool1` 提交，R6 严格限定于由 `pgStreamer (0x043c49f0)` 管理的**稀疏 `.ttpf` 标准 mip**（`mip < num_std_mips`, `>=65536 B`），实测零崩溃且实时省 `55–260 MiB` 物理/提交内存。
6. **CommandAllocator 加速轮换 + PSO LRU 压力自适应 + F9 反馈包自带内存/显存账本（`cmdlist.rs`, `pipeline.rs`, `user_mark.rs`, `tools/installer/Program.cs`）**：
   - `ALLOC_RECREATE_INTERVAL` 由 `256` 降至按压力 `64/32/16`、`MAX_IDLE_SPARES_PER_BUCKET=2`，实降 `DXGI_NonLocal` **`-362 ~ -604 MiB`**；
   - `PSO_LRU` 在未手动钉死 `GTA6_PSO_LRU_CAP` 时按压力缩放（`4096/2048/1280/1024`），`[A3]` 10 分钟实测 `evicts=647 / rebind=276` 中位重绑耗时仅 **`96 us`（`max=767 us`）**；
   - 每次 F9 标记自动生成 `mem_ledger.txt` 并在 `mark.json` 嵌入 44 字段 `"mem_vram_ledger"`，启动器 `ExportFeedbackZipFiles` 自动打包。

### 10.2 RX 9070 1440p 1:1 改前（`8edd3ad`）vs 改后实测对照表（零画质降级）

| 场景（RX 9070 `2560×1440` 1:1 RT ON） | 口径 | 改前 `8edd3ad` | 改后终态 | 变化 |
|---|---|---:|---:|---:|
| **`city_walk` 稳态账本** (`[B1]` vs `[A1v2]`) | `DXGI Local`（稳态 / 峰值） | `9,559.5 / 9,573.0 MiB` | **`7,821.0 / 7,827.2 MiB`** | **`-1,738.5M (-18.2%)` / `-1,745.8M`** |
| | `DXGI NonLocal`（末态 / 峰值） | `1,530.1 / 1,634.0 MiB` | **`1,168.1 / 1,341.2 MiB`** | **`-362.0M (-23.7%)` / `-292.8M`** |
| | `WorkingSet` / `PrivateCommit` | `9,897.3 / 22,337.4 MiB` | **`9,395.4 / 20,212.2 MiB`** | **`-501.9M` / `-2,125.2M (-9.5%)`** |
| | `CookedTex` / `RTAS Pool` / `R6 live` | `3,149.3M / 1,088.0M / 0M` | **`1,732.4M / 688.0M / 80.9M`** | **`-1,416.9M (-45.0%)` / `-400.0M` / `+80.9M`** |
| | 30s 稳态帧耗时（开账本） | `18.34 ms/f (54.53 fps)` | **`18.19 ms/f (54.97 fps)`** | **`-0.15 ms/f`**（0 `MEM_PRESSURE` 震荡） |
| **`zone_unload` 跨区 35s 停驻** (`[B2]` vs `[A2v2]` / `[A4]`) | `DXGI Local`（峰值 → 35s 末态） | `10,939.0 → 10,902.7 MiB` | **`9,263.4 → 8,769.6M`** *(8G 压测: `9,001.4 → 8,597.4M`)* | **末态 `-2,133.1M (-19.6%)` / `-2,305.3M (-21.1%)`** |
| | 跨区峰值回落量（35s） | **`-36.3 MiB`**（几乎不降） | **`-493.8 MiB`** *(8G 压测 `-404.0M`)* | **真实回落 `13.6×`** |
| | `DXGI NonLocal` / `PrivateCommit` 末态 | `1,499.4 / 22,786.9 MiB` | **`1,130.6 / 20,445.6M`** *(8G: `895.0 / 19,910.8M`)* | **`-368.8 / -2,341.3M`** *(8G: `-604.4 / -2,876.1M`)* |
| **10 分钟连续 7 站跨区** (`[B3]` vs `[A3]`) | `DXGI Local`（峰值 / 末态） | `12,113.9 / 12,102.7 MiB` | **`10,507.2 / 10,278.5 MiB`** | **`-1,606.7M (-13.3%)` / `-1,824.2M (-15.1%)`** |
| | 峰后最大回落（非单调性） | `-25.7 MiB`（单调棘轮） | **`-763.2 MiB`**（`10,507 → 9,744M`） | **打破单调只增** |
| | `DXGI NonLocal`（峰 / 末） | `1,828.1 / 1,549.9 MiB` | **`1,446.8 / 1,116.7 MiB`** | **`-381.3M` / `-433.2M (-27.9%)`** |
| | `WorkingSet` / `PrivateCommit` 末态 | `11,966.0 / 26,876.0 MiB` | **`10,663.5 / 23,871.1 MiB`** | **`-1,302.5M (-10.9%)` / `-3,004.9M (-11.2%)`** |
| | `Placed+Small4K` / `PSO LRU` | `4,544.0M / 2,480(ev=0)` | **`2,624.0M / 2,118(ev=647, rebind p50=96us)`** | **`-1,920.0M (-42.3%)`** |

### 10.3 Diag-OFF 3 路线稳态性能、`newgame` 回归与全门禁（RX 9070 `2560×1440` 1:1 解锁）

全部经 `<gpu-queue>/queue.ps1`、`WinSta0\gta6-bench (HDESK+PEB)`、PRE/POST `gpu_healthcheck 100 PASS (0.02 ms)`、`WARP_ONLY=False`、`d3d12_errors=0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`、运行时搬运全 `0`（`upring=0.0M, big0_cp=0.00M/f, reup=0, nat_desc=(0,0), dc=0, fg_fresh_pso=0`）：

| 路线（Diag-OFF，1440p 1:1） | 30s 稳态均帧 (ms / fps) | `1% low` (ms / fps) | `>33.3 ms` (`max`) | `DXGI Local` 末/峰 (MiB) | `WS / Commit` 末 (MiB) | `R6` 省 RAM | 基线参照 (`0.0.2` / `R69`) |
|---|---:|---:|---:|---:|---:|---:|---|
| **`r18_city_walk`** (`t_set 2..32s, N=1,582`) | **`18.96 ms`** (`52.73 fps`) | `29.38 ms` (`34.03`) | **`0 (0.0%)`** (`32.00`) | **`7,846.4 / 7,885.4`** (`7.70 GiB`) | `9,528.7 / 20,411.8` | `79M` | `0.0.2`: `18.65 ms`, `>33.3=1`, 峰 `9,490.7M` (**VRAM `-1,605M`**) |
| **`r18_drive`** (`t_set 15..45s, N=1,662`) | **`18.06 ms`** (`55.37 fps`) | `26.60 ms` (`37.60`) | `1 (0.1%)` (`35.75`) | **`7,272.2 / 7,314.2`** (`7.14 GiB`) | `8,570.2 / 18,808.2` | `163M` | `0.0.2`: `18.85 ms`, `1% low 27.59`, 峰 `9,156.3M` (**`-0.79 ms/f`, VRAM `-1,842M`**) |
| **`r18_veg_walk`** (`t_set 2..32s, N=1,691`) | **`17.74 ms`** (`56.35 fps`) | `27.17 ms` (`36.80`) | `1 (0.1%)` (`34.28`) | **`6,982.5 / 7,126.8`** (`6.96 GiB`) | `8,007.5 / 17,967.7` | `137M` | `R69`: `18.46 ms`, 峰 `8,883.7M` (**`-0.72 ms/f`, VRAM `-1,757M`**) |
| **`newgame`** (`t_anc 20..50s, N=2,174`) | **`13.80 ms`** (`72.47 fps`) | `29.88 ms` (`33.47`) | `2 (0.1%)` (`72.08`) | **`6,758.5 / 6,861.9`** (`6.70 GiB`) | `8,245.9 / 18,139.6` | `76M` | `R69`: `14.58 ms`, 峰 `7,772.0M` (**VRAM `-910M`**)；5/5 回归图 `magenta=0`，目检 `"是为了我妈才偷的"` 零退化 |

- **其余门禁**：单测 `gta6_native 76/76` + `gta6_platform 31/31` + `pe_relinker 33/33` PASS；启动器回归 `242/242 PASS`；2-pass `pe_relinker` 逐字节一致；Wave32 WARP 75s Debug+GBV（终态 DLL）`ExitCode=0, Frame #5580, D3D12_DEBUG_SUMMARY total=0, DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`；`[A4]` 自动 F9 验证 `mem_ledger.txt` + `mark.json["mem_vram_ledger"]`（44 字段）落盘无误；`bridge_guard.py --report --check-inventory` `exit 0`（`runtime/ 109,174` 行，桥特征标记 `5` [0 新增]，`1,385` 补丁，`R2=2`）。
