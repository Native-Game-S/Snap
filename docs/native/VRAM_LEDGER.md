# 显存账本（GTA6_VRAM_LEDGER）6 次真卡测量报告（2026-12-11）

本步只做测量：不改任何显存分配行为、不改堆类型/资源大小/游戏设置。账本默认关，开关只在进程内读一次。

## 1. 改动清单

| 文件 | 改了什么 | 类别 |
|---|---|---|
| `runtime/native/src/vram_ledger.rs`（新） | 开关 `enabled()`、输出目录、22 个类别、活表 + 原子计数、手写 IUnknown 跟踪小对象（私有 GUID + `SetPrivateDataInterface`）、`track_resource/track_heap/track_desc_heap/track_pso`、500 ms 采样线程、7 个快照点、自检、`flush_now()` | 诊断 |
| `runtime/native/src/lib.rs` | 加 `mod vram_ledger;` | 诊断 |
| `runtime/native/src/big0.rs` | 2 处登记（`big0_buf`、`big0_heap`） | 诊断 |
| `runtime/native/src/buffer.rs` | 加 `create_d3d_buffer_cat` / `create_d3d_buffer_with_heap_cat`（默认 `buf_ded`，DEFAULT slab 传 `buf_slab`），1 处登记 | 诊断 |
| `runtime/native/src/descriptors.rs` | 3 处资源登记 + 3 处描述符堆登记 | 诊断 |
| `runtime/native/src/diag_ar.rs` | 1 处登记（`diag`），另加 `flush_now()` 调用点 | 诊断 |
| `runtime/native/src/dxr.rs` | 1 处登记（`dxr_rtas`） | 诊断 |
| `runtime/native/src/image.rs` | 4 个汇合点登记（覆盖 9 处创建）+ 1 处描述符堆登记 | 诊断 |
| `runtime/native/src/mem_support.rs` | 1 处资源 + 1 处描述符堆 + 2 处 PSO 登记 | 诊断 |
| `runtime/native/src/pipeline.rs` | 6 处 PSO 登记（3 条缓存加载 + 3 处现编）+ 2 处描述符堆 + 1 处资源登记 | 诊断 |
| `runtime/native/src/present.rs` | 2 处描述符堆 + 1 处 PSO + 换链 3 个缓冲登记 + 退出时 `flush_now()` | 诊断 |
| `runtime/native/src/profile.rs` | 1 处登记（`diag`）+ 退出时 `flush_now()` | 诊断 |
| `runtime/native/src/tex_cooked.rs` | 4 处资源登记（`tex_upload`、`tex_committed`）+ 2 处堆登记 | 诊断 |
| `runtime/native/src/adapter.rs` | 1 处描述符堆登记（探测堆） | 诊断 |
| `tools/bench/run_teleport_run.ps1` | 加 `-VramLedger`（默认 `"0"`） | 诊断 |
| `tools/bench/run_warp_75s_gate.ps1` | 加 `[switch]$VramLedger` | 诊断 |
| `tools/bench/analyze_vram_ledger.py`（新） | 表 A/B/C + 多运行汇总；出生点复用 `tally_ar_ab.spawn_of` | 诊断 |
| `tools/bench/README.md` | 补 `-VramLedger` 与 `analyze_vram_ledger.py` 用法 | 诊断 |

- tag：`pre-vram-ledger`（打在 `e01a9b0`）
- 第一次提交：`1a1e3dd` 诊断: 显存账本开关 GTA6_VRAM_LEDGER（默认关）+ 脚本
- 第二次提交：诊断: 显存账本 6 次真卡测量结果（本文件）

## 2. 覆盖表（改完后那条 grep 的 57 行）

| 文件:行 | 结论 |
|---|---|
| adapter.rs:179 | 已登记(desc_heap) |
| big0.rs:113 | 已登记(big0_buf) |
| big0.rs:226 | 已登记(big0_heap) |
| big0.rs:247 | 不登记(已放置/保留资源) |
| buffer.rs:588 | 已登记(buf_slab / buf_ded) |
| buffer.rs:2140 | 不登记(查询堆，小) |
| descriptors.rs:758 | 已登记(desc_null_backing) |
| descriptors.rs:831 | 已登记(desc_null_backing) |
| descriptors.rs:879 | 已登记(desc_null_backing) |
| descriptors.rs:1432 | 已登记(desc_heap) |
| descriptors.rs:1437 | 已登记(desc_heap) |
| descriptors.rs:1473 | 已登记(desc_heap) |
| diag_ar.rs:158 | 不登记(查询堆，小) |
| diag_ar.rs:182 | 已登记(diag) |
| dxr.rs:144 | 已登记(dxr_rtas) |
| image.rs:614 | 已登记(desc_heap) |
| image.rs:794 / 807 / 821 / 844 / 857 | 已登记(img_rt_ds_uav / img_default)（5 处汇到同一个 `res_opt`，在 `let res = res_opt?` 之后登记一次） |
| image.rs:1116 / 1137 | 已登记(img_companion)（2 处汇到同一个 `r`，登记一次） |
| image.rs:1325 | 已登记(img_init) |
| image.rs:1450 | 不登记(已放置/保留资源) |
| image.rs:1468 | 不登记(已放置/保留资源) |
| image.rs:3169 | 已登记(img_readback) |
| mem_support.rs:49 | 已登记(memsup_buf) |
| mem_support.rs:363 | 已登记(desc_heap) |
| mem_support.rs:475 | 已登记(pso) |
| mem_support.rs:796 | 已登记(pso) |
| pipeline.rs:1281 | 已登记(pso) |
| pipeline.rs:1307 | 已登记(pso) |
| pipeline.rs:1446 | 已登记(pso) |
| pipeline.rs:1474 | 已登记(pso) |
| pipeline.rs:1612 | 已登记(pso) |
| pipeline.rs:1640 | 已登记(pso) |
| pipeline.rs:1866 | 已登记(desc_heap) |
| pipeline.rs:1869 | 已登记(desc_heap) |
| pipeline.rs:1915 | 已登记(warp_prewarm) |
| present.rs:666 | 已登记(desc_heap) |
| present.rs:688 | 已登记(desc_heap) |
| present.rs:799 | 已登记(pso) |
| present.rs:1015 | 已登记(swapchain)（随后对 3 个 `GetBuffer(i)` 各登记一次） |
| present.rs:1017 | 同一处创建后面的 WARN 字符串，不单独算（随 1015） |
| profile.rs:949 | 不登记(查询堆，小) |
| profile.rs:973 | 已登记(diag) |
| tex_cooked.rs:134 | 已登记(tex_upload) |
| tex_cooked.rs:452 | 已登记(tex_placed_heap) |
| tex_cooked.rs:1534 | 已登记(tex_tile_heap) |
| tex_cooked.rs:1976 | 不登记(已放置/保留资源) |
| tex_cooked.rs:1989 | 不登记(已放置/保留资源) |
| tex_cooked.rs:2191 | 不登记(已放置/保留资源) |
| tex_cooked.rs:2205 | 不登记(已放置/保留资源) |
| tex_cooked.rs:2231 | 已登记(tex_committed)（2 处汇到同一个 `dst_res_opt`，登记一次） |
| tex_cooked.rs:2247 | 已登记(tex_committed) |
| vram_ledger.rs:394 | 已登记(diag)（自检用的 64 KiB 缓冲） |

合计：**登记 46 处 / 不登记 10 处**（查询堆 3 处：`buffer.rs:2140`、`diag_ar.rs:158`、`profile.rs:949`；已放置或保留资源 7 处：`big0.rs:247`、`image.rs:1450`、`image.rs:1468`、`tex_cooked.rs:1976`、`1989`、`2191`、`2205`）+ 1 行是警告字符串。
另有 `CreatePlacedResource` / `CreateReservedResource` 共 7 处不处理，理由同上（显存属于所在的堆，登记会重复计算）。

## 3. 关闭时零开销的证据

- `grep -n "vram_ledger::" runtime/native/src/*.rs` 共 **90 行，分布在 12 个文件**（adapter 2、big0 4、buffer 7、descriptors 14、diag_ar 2、dxr 2、image 13、mem_support 9、pipeline 15、present 11、profile 3、tex_cooked 8）。
- 这 90 行里：36 行是 `if crate::vram_ledger::enabled()` 判断本身；50 行在判断里面（`track_*` 调用以及它们传的 `Cat::*` 参数）；2 行是退出路径的 `flush_now()`；另有 2 行是 `buffer.rs` 里把 `Cat::BufDed` 传给包装函数的参数（只有枚举值，不分配、不建文件）。
- 三个需要单独说明的地方：
  - `present.rs:256`、`profile.rs:3225` 是 `crate::vram_ledger::flush_now();`，`flush_now()` 第一句就是 `if !enabled() { return; }`；
  - `image.rs:900` 在 `if crate::vram_ledger::enabled() {` 里，只是中间隔了一个 `let cat = if ... { ... } else { ... };`。
- 关闭时：不起线程、不建文件、不调 D3D12/DXGI、不分配内存；WARP 关着那次的 `build/` 下没有 `vram_ledger*.tsv`，日志里 `VRAM_LEDGER` 一行都没有。
- `vl_city_off`（两个开关都关）目录里只有 `gta6pc.log` 和 `gta6_native.log`，没有 `vram_ledger.tsv`。

## 4. 汇总表（`analyze_vram_ledger.py`）

```
运行              目的地       出生点     AR变慢  anc0-12本地max  budget  ledger_local  unattributed  set30_pso
vl_lr_1           living_room  TV        否           13267.1  11968.6      11926.2       1340.9         -
vl_lr_2           living_room  BATHROOM  是           13606.6  12039.1      12244.8       1361.8         -
vl_city_1         city_center  BATHROOM  是           13606.6  12018.8      12244.7       1361.9      2515
vl_city_2         city_center  BATHROOM  是           13980.1  12032.8      12625.1       1355.0      2541
vl_city_3         city_center  BATHROOM  否           13350.4  12049.5      11989.1       1361.3      2533
```

## 5. 细表

### 5.1 客厅本地显存最高的一次：`vl_lr_2`（13606.6 MB）

表 A：

```
时刻	实际t	dxgi_local	budget	ledger_local	unattributed	buf_slab	buf_ded	dxr_rtas	img_rt_ds_uav	img_default	img_companion	tex_placed_heap	tex_tile_heap	pso_live
anc0	0.32	12246.7	12064.5	11068.2	1178.5	1280.0	1193.6	884.1	4085.6	73.1	314.5	1920.0	1216.0	1633
anc6	5.81	12933.1	11999.1	11728.1	1205.0	1344.0	1193.2	948.1	4087.6	73.1	314.5	2048.0	1600.0	1790
anc12	11.81	13606.6	12039.1	12244.8	1361.8	1408.0	1193.2	1396.1	4087.6	73.1	314.5	2048.0	1600.0	2061
set10	10.08	13609.7	12048.2	12246.0	1363.7	1408.0	1193.2	1396.1	4087.6	73.1	314.5	2048.0	1600.0	2112
set30	11.59	13610.4	11996.1	12246.2	1364.2	1408.0	1193.4	1396.1	4087.6	73.2	314.5	2048.0	1600.0	2112
```

（客厅在第 12 秒就退出了，没有真正到 `t_settle=30`，`set30` 行是"最接近的一行"。）

表 B（t_anc 0→12）：

```
dxr_rtas           +   512.0 MB
tex_tile_heap      +   384.0 MB
buf_slab           +   128.0 MB
tex_placed_heap    +   128.0 MB
memsup_buf         +    23.0 MB
img_rt_ds_uav      +     2.0 MB
合计                 +  1177.0 MB
ledger_local 11068.2 → 12244.8 MB；dxgi_local 12246.7 → 13606.6 MB
```

表 C（exit 快照前 20 组）：

```
tex_placed_heap	0	67108864	1	1	1	0	68	32	2048.0
tex_tile_heap	0	67108864	1	1	1	0	68	25	1600.0
buf_slab	1	67108864	1	1	1	0	0	22	1408.0
dxr_rtas	1	67108864	1	1	1	0	4	14	896.0
dxr_rtas	1	524288000	1	1	1	0	4	1	500.0
img_rt_ds_uav	3	2560	1440	1	1	28	5	17	255.0
big0_heap	0	250085376	1	1	1	0	192	1	238.5
buf_ded	1	65536	1	1	1	0	0	2859	178.7
img_rt_ds_uav	3	2048	2048	1	12	28	5	8	171.0
img_rt_ds_uav	3	2560	1440	1	1	10	4	5	143.8
img_rt_ds_uav	3	2560	1440	1	1	42	5	9	135.0
buf_ded	1	67108864	1	1	1	0	0	2	128.0
img_rt_ds_uav	3	3840	2160	1	1	87	1	4	127.5
img_rt_ds_uav	3	2560	1440	1	1	3	5	2	115.0
img_rt_ds_uav	3	2560	1440	1	1	10	5	4	115.0
img_rt_ds_uav	3	2560	1440	1	1	19	2	6	114.0
buf_ded	1	256	1	1	1	0	0	1655	103.4
buf_ded	1	94437376	1	1	1	0	4	1	90.1
img_rt_ds_uav	3	2560	1440	1	1	26	1	6	90.0
img_rt_ds_uav	3	3840	2160	1	1	19	2	2	83.0
```

### 5.2 市中心本地显存最高的一次：`vl_city_2`（13980.1 MB）

表 A：

```
时刻	实际t	dxgi_local	budget	ledger_local	unattributed	buf_slab	buf_ded	dxr_rtas	img_rt_ds_uav	img_default	img_companion	tex_placed_heap	tex_tile_heap	pso_live
anc0	0.07	12114.4	11992.6	10939.0	1175.4	1280.0	1193.2	756.1	4085.6	73.1	314.5	1920.0	1216.0	1621
anc6	6.07	13316.8	12015.6	12112.1	1204.7	1344.0	1193.2	948.1	4087.6	73.1	314.5	2112.0	1920.0	1799
anc12	12.06	13735.8	11990.6	12372.8	1363.0	1408.0	1193.8	1396.1	4087.6	73.4	314.5	2112.0	1664.0	2058
set10	10.07	13531.7	11999.4	12136.5	1395.1	1600.0	1201.7	1204.1	4088.1	81.1	314.5	2176.0	1344.0	2455
set30	30.07	13745.4	11990.6	12337.3	1408.1	1664.0	1204.2	1268.1	4091.8	83.7	314.5	2240.0	1344.0	2541
```

表 B（t_anc 0→12）：

```
dxr_rtas           +   640.0 MB
tex_tile_heap      +   448.0 MB
tex_placed_heap    +   192.0 MB
buf_slab           +   128.0 MB
memsup_buf         +    23.1 MB
img_rt_ds_uav      +     2.0 MB
buf_ded            +     0.5 MB
img_default        +     0.2 MB
合计                 +  1433.9 MB
ledger_local 10939.0 → 12372.8 MB；dxgi_local 12114.4 → 13735.8 MB
```

表 C（set30 前 20 组）：

```
tex_placed_heap	0	67108864	1	1	1	0	68	35	2240.0
buf_slab	1	67108864	1	1	1	0	0	26	1664.0
tex_tile_heap	0	67108864	1	1	1	0	68	21	1344.0
dxr_rtas	1	67108864	1	1	1	0	4	12	768.0
dxr_rtas	1	524288000	1	1	1	0	4	1	500.0
img_rt_ds_uav	3	2560	1440	1	1	28	5	17	255.0
big0_heap	0	250085376	1	1	1	0	192	1	238.5
buf_ded	1	65536	1	1	1	0	0	3014	188.4
img_rt_ds_uav	3	2048	2048	1	12	28	5	8	171.0
img_rt_ds_uav	3	2560	1440	1	1	10	4	5	143.8
img_rt_ds_uav	3	2560	1440	1	1	42	5	9	135.0
buf_ded	1	67108864	1	1	1	0	0	2	128.0
img_rt_ds_uav	3	3840	2160	1	1	87	1	4	127.5
img_rt_ds_uav	3	2560	1440	1	1	3	5	2	115.0
img_rt_ds_uav	3	2560	1440	1	1	10	5	4	115.0
img_rt_ds_uav	3	2560	1440	1	1	19	2	6	114.0
buf_ded	1	256	1	1	1	0	0	1594	99.6
buf_ded	1	94437376	1	1	1	0	4	1	90.1
img_rt_ds_uav	3	2560	1440	1	1	26	1	6	90.0
img_rt_ds_uav	3	3840	2160	1	1	19	2	2	83.0
```

### 5.3 另一次 AR 变慢：`vl_city_1`（表 A / 表 B）

```
时刻	实际t	dxgi_local	budget	ledger_local	unattributed	pso_live
anc0	0.45	12310.9	12043.9	11132.1	1178.8	1633
anc6	5.94	12932.5	12052.5	11727.6	1204.9	1791
anc12	11.94	13606.6	12018.8	12244.7	1361.9	2063
set10	10.05	13593.9	12030.2	12198.4	1395.5	2429
set30	30.04	13730.1	11999.8	12332.2	1398.0	2515

dxr_rtas  +512.0 MB；tex_tile_heap +256.0 MB；tex_placed_heap +192.0 MB；buf_slab +128.0 MB；
memsup_buf +22.9 MB；img_rt_ds_uav +2.0 MB；合计 +1112.9 MB
```

## 6. 四个问题

**Q1：本地显存最高时，账本能说清楚多少、说不清多少？**
最高的一次是 `vl_city_2`：本地 13980.1 MB，账本 12625.1 MB，**说不清 1355.0 MB**（预算 12032.8 MB，超出 1947.3 MB）。
客厅最高是 `vl_lr_2`：本地 13606.6 MB，账本 12244.8 MB，**说不清 1361.8 MB**。五次运行"说不清"的部分都在 1341～1414 MB，比较稳定。

**Q2：进 3D 后 0→12 秒增长最多的 3 个类别？**
`vl_city_2`：`dxr_rtas` +640.0 MB、`tex_tile_heap` +448.0 MB、`tex_placed_heap` +192.0 MB（合计 +1433.9 MB）。
`vl_lr_2`：`dxr_rtas` +512.0 MB、`tex_tile_heap` +384.0 MB、`buf_slab` +128.0 MB（合计 +1177.0 MB）。
`vl_city_1`：`dxr_rtas` +512.0 MB、`tex_tile_heap` +256.0 MB、`tex_placed_heap` +192.0 MB（合计 +1112.9 MB）。

**Q3：最大的 5 组资源？**（`vl_city_2` set30 快照）
1. `tex_placed_heap`，堆，64 MiB/个，35 个，合计 2240.0 MB
2. `buf_slab`，缓冲，64 MiB/个，26 个，合计 1664.0 MB
3. `tex_tile_heap`，堆，64 MiB/个，21 个，合计 1344.0 MB
4. `dxr_rtas`，缓冲，64 MiB/个，12 个，合计 768.0 MB
5. `dxr_rtas`，缓冲，500 MB/个，1 个，合计 500.0 MB

**Q4：旧计数和账本对不上的地方**

| 运行 | old_img_counter | 账本 img_rt_ds_uav+img_default+img_companion+img_init | 差 |
|---|---|---|---|
| vl_lr_1 | 4508.1 | 4508.1 | 0.0 |
| vl_lr_2 | 4475.3 | 4475.3 | 0.0 |
| vl_city_1 | 4487.7 | 4487.9 | −0.2 |
| vl_city_2 | 4491.3 | 4491.2 | +0.0 |
| vl_city_3 | 4491.7 | 4491.7 | 0.0 |

| 运行 | tex_placed_live | tex_placed_heap | 差（堆里空着的部分） |
|---|---|---|---|
| vl_lr_1 | 2000.8 | 2112.0 | −111.2 |
| vl_lr_2 | 1987.4 | 2048.0 | −60.6 |
| vl_city_1 | 2205.3 | 2240.0 | −34.7 |
| vl_city_2 | 2220.6 | 2240.0 | −19.4 |
| vl_city_3 | 2217.7 | 2240.0 | −22.3 |

| 运行 | buf_slab_used | buf_slab | 差 |
|---|---|---|---|
| vl_lr_1 | 1258.5 | 1344.0 | −85.5 |
| vl_lr_2 | 1288.5 | 1408.0 | −119.5 |
| vl_city_1 | 1600.2 | 1664.0 | −63.8 |
| vl_city_2 | 1662.5 | 1728.0 | −65.5 |
| vl_city_3 | 1642.1 | 1664.0 | −21.9 |

## 7. 帧耗时（`analyze_frame_times.py --settle`）

| 运行 | 窗口 | mean | fps | 1% low | max |
|---|---|---|---|---|---|
| vl_lr_1 | t_settle 2.0–12.0（n=437） | 22.92 ms | 43.64 | 42.55 ms | 72.74 ms |
| vl_lr_2 | t_settle 2.0–12.0（n=209） | 47.83 ms | 20.91 | 62.36 ms | 63.93 ms |
| vl_city_1 | t_settle 2.0–32.0（n=511） | 58.77 ms | 17.02 | 133.83 ms | 153.59 ms |
| vl_city_2 | t_settle 2.0–32.0（n=519） | 57.79 ms | 17.31 | 124.13 ms | 135.00 ms |
| vl_city_3 | t_settle 2.0–32.0（n=1106） | 27.10 ms | 36.90 | 74.37 ms | 135.07 ms |
| vl_city_off（诊断全关） | 未产出 | 无 `frame_times_3d.tsv`：传送在 `t_anc=16.52s` 发出后一直没有 `TELEPORT_SETTLED`，跑到 `GTA6_MAX_SECONDS=200` 被看门狗干净结束 | — | — | 日志最后一次 15 帧窗口 20.2 ms/f（49.6 fps） |

## 8. 指标

```
runtime/ 总行数: 47461（按 crate: native=41465, platform=5996）
桥特征标记总数: 6
  split_compute_cl_for_wait: 2
  run_cs211_guard: 4
Xbox 风格导出项（.def 中含 Xbox/X 后缀 API）: 0
```

- 真卡次数：**6**（vl_lr_1、vl_lr_2、vl_city_1、vl_city_2、vl_city_3、vl_city_off）。
- WARP 门禁共 4 次：不带开关 1 次（通过）；带开关 1 次（门禁通过、自检 ok、tsv 有行，但账本数字下溢），修好后重跑两次（不带开关 `vram_off2`、带开关 `vram_on2`），两次都通过。修的原因见第 10 节。
- 熔断：**0**（6 次运行日志里 `DeviceRemoved|0x887A000|WATCHDOG TRIPPED` 命中 0；前后体检全部 PASS）。
- 6 次运行的上传环 `upring=0.0M(w=0)`、BIG0 `big0_cp=(0.00M/f,0fl)`、纹理重传 `reup=(0/0.0ms)`、动态 CBV `dc=0` 全部为 0。
- `build/WARP_ONLY` 已恢复为 `1`，队列锁已释放。

## 9. 建议（只是建议，没有动手）

1. **`dxr_rtas`（0→12 秒涨 512～640 MB，最大一组 500 MB 单缓冲）**：它是唯一在每次运行里都稳定增长、而且单块最大的类别，最值得先看清楚那块 500 MB 的用途。
2. **`tex_tile_heap` + `tex_placed_heap` 两个池子（合计 2.0～3.6 GB，且都比实际用量大 19～111 MB / 22～120 MB）**：池子的"空着"部分也是占着显存的，压预算时从池子水位入手比从单个资源入手更直接。

## 10. 过程中修过的问题

- WARP 门禁第一次带开关跑：`vram_ledger.tsv` 里 `ledger_local_mb` 出现 5.3e13 MB 这种数字。原因是首版类别计数器只在 `on_destroy` 里减、登记时没有加，全部下溢。改成"登记时先把字节数和个数加上，再挂跟踪对象；挂失败时连计数一起撤回"。修完后重跑两次 WARP 都过（`vram_off2`、`vram_on2`），真卡数据都来自修好后的二进制。
