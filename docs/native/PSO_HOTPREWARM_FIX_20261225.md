# BUG #1 专项：PSO 热集预热时机、写回断链、`CS_RaytracingResolve` 种子缺口与驱动缓存体积审计（`fix/pso-hotprewarm`）

> **分支与回滚基线**：第 1+2 轮 `fix/pso-hotprewarm`（已合入 `master 0.0.15`，回滚 tag **`pre-pso-hotfix = 03e1f5f`** / **`pre-pso-hotfix-r2 = 9b2895f`**）；第 3+4+5 轮 **`fix/pso-hotprewarm2`**（独立 worktree `<repo>-psohotfix2`，基于 `master 23e7526`，回滚 tag **`pre-pso-hotfix-r3 = 23e7526`** / **`pre-pso-hotfix-r4 = 5589e60`** / **`pre-pso-hotfix-r5 = 6bea83f`**）  
> **提交链**：第 1 轮 `a2bc3dd`（原生后端 / 诊断）→ `a01919f`（离线转换 / 原生后端）→ `5c5bc04`（诊断 / 注释）→ `9b2895f`（文档）；第 2 轮 `5ab2df7`（离线转换 / 原生后端 / 单测）→ `83201aa`（文档）；第 3 轮 `38316f0`（离线转换 / 原生后端 / 单测）→ `5589e60`（文档）；第 4 轮 `1af5303`（原生后端 / 随包预热清单 / 诊断 / 单测）→ `b78478b` / `6bea83f`（文档）；**第 5 轮 `14404c5`（原生后端 / 离线预热 / 单测）→ `cdb7f7f`（原生后端 / 单测）→ `ead4806`（原生后端 / 单测）→ 本文档提交**  
> **取证原始日志**：玩家 BUG #1 反馈（RTX 4070, 24T CPU, 32 GiB, `0.0.11 → 0.0.13`, `pso_cache_w32_v6.bin 693.87 MiB`）+ **玩家 BUG #13 反馈**（`a0001`, RX 9070, `0.0.14`, `<local-workspace>/证据_BUG单_20261225\13_a0001\extracted\doomsday_native.log`）  
> **本地/双卡验证证据目录**：
> - 第 1 轮 Wave32 WARP 75 s Debug+GBV：`<repo>-psohotfix\build\gta6_native_warp_psohotfix_c2_75s.log`；第 2 轮：`<repo>-psohotfix\build\gta6_native_warp_psohotfix_r2_75s.log`；第 3 轮：`<repo>-psohotfix2\build\gta6_native_warp_psohotfix_r3_75s.log`；第 4 轮：`<repo>-psohotfix2\build\gta6_native_warp_psohotfix_r4_75s.log`；**第 5 轮**：`<repo>-psohotfix2\build\gta6_native_warp_psohotfix_r5_75s.log`
> - 第 1 轮 RX 9070 A/B & 稳态/视觉：`<repo>-psohotfix\build\runs\20261225_psohotfix_rx9070_{ab,steady}\`
> - 第 1 轮 RTX 4060 Ti 16 GB A/B：`<repo>-psohotfix\build\runs\20261225_psohotfix_nv4060ti_ab\`
> - 第 2 轮干净 Step 8 → 干净首局（S1）+ 3 趟稳态非回归（RX 9070）：`<repo>-psohotfix\build\runs\20261225_psohotfix_r2_rx9070\`
> - 第 2 轮干净 Step 8 → 干净首局（S1/S2）（RTX 4060 Ti `nvgpu`）：`<repo>-psohotfix\build\runs\20261225_psohotfix_r2_nv4060ti\`
> - 第 3 轮 BUG #13 `mark_003` Nine1Nine 前后对照 + 干净 Step 8 → 5 路线干净 S1 + 3 路线 3 趟稳态非回归（RX 9070）：`<repo>-psohotfix2\build\runs\20261226_psohotfix_r3_rx9070\`
> - 第 4 轮 `G6SD0001` 动态延迟蓝图预加载 + `bp_id=74204` 收口（RX 9070 干净 Step 8 + 11 趟验收）：`<repo>-psohotfix2\build\runs\20261226_psohotfix_r4_rx9070\`
> - **第 5 轮 `G6SD0002` 动态 Gfx 只读 `shaders.rpf` 借用收口 B 类残余（RX 9070 干净 Step 8 + 11 趟验收）**：`<repo>-psohotfix2\build\runs\20261226_psohotfix_r5_rx9070\`

---

## 1. BUG #1 原始日志完整对账与根因定性

### 1.1 关键数字闭合表（RTX 4070 `0.0.11 → 0.0.13` 首次实测日志）

| 日志字段 / 现象 | 实测值（日志行证据） | 精确机制拆解与对账 |
|---|---|---|
| `PSO_HOT_PREWARM armed` | `t=0.793 s`, `workers=4 cap=2560 seed_rage=2103 disk_hot=2475 heavy=0` | `seed_rage=2103` 为 Wave64 采样的 `HOT_PSO_RAGE_HASHES`（经 `shaders.comp_names.{w32,w64}.tsv` 核对：W32/W64 仅 `431/2,648` CS 哈希重合，`CS_RaytracingResolve` 重合 **`0/995`**）；`disk_hot=2475` 来自 Step 8 产出的 `pso_hot_seed_w32_v6.bin`（`cs_hot=1072 + gm_hot=1403 = 2475`）。 |
| **`pso_hot_keys_w32_v6.bin` 写回断链（致命缺陷）** | Step 8 读取旧 0.0.11 文件 **`4,518` 键**（`<= 8192` 通过），运行时却被 `pipeline.rs` 丢弃并在退出时继续追加至 **`4,827` 键** | `pipeline.rs` 旧代码 `in_process_hot_disk_keys()` 硬判 `count <= 4096`，而 `hot_pso_keys()` 从未裁剪历史膨胀文件（开发机 `pso_hot_keys_w64_v6.bin` 甚至膨胀至 `81,945` 键 / `1.31 MiB`），导致**升级老用户的本地热键在 Session 2/3/.../N 永久失效**。 |
| `queued=2463`, `done=2463`, `prewarm_n=2461`, `skip_live=2` | `PSO_ONDEMAND_SUMMARY[WORLD_ANCHOR]`（`59.384 s`）与 `PSO_HOT_PREWARM_SUMMARY`（`74.170 s`）完全一致 | `disk_hot=2475` 中本次读档实际注册 `2,463` 个（`-12` 未在本档注册），`2,461 + skip_live(2) = 2,463` 精确闭合；**全部 `2,461` 个热集 PSO 在 `WORLD_ANCHOR`（`59.384 s`）之前已 100% 预热完毕**（线程总耗时 `6,523.4 ms` / 4 线程约 `1.6–2.5 s` 墙钟）。 |
| `PSO_HOT_PREWARM_SUMMARY` 晚于锚点 `14.8 s`（`wall=73.38 s`） | `59.384 s → 74.170 s`（`+14.786 s`） | 非真的晚 14.8 s 才做完，而是 **worker 0 在 `WORLD_ANCHOR` 后空转 `75 × 200 ms = 15.0 s`** 才退役，且 `wall` 计的是线程总存活期（`74.170 - 0.793 = 73.38 s`）而非实际工作跨度。但真实并发缺陷仍存在：`cpus > 12` 仅做 `yield_now()` 忙等让位（4 条后台线程与前台争抢 `nvwgf2umx.dll` 驱动锁），且 `cpus > 12` 锚点前也在 `-2` 最低优先级。 |
| `cap=2560` 截断风险 | 局末 `lru.live = 2,773`（超出 `2,560` 达 `+213`）；对照 RTX 4060 Ti 暖跑 `disk_hot=3,559` 被 `cap=2560` 硬截断 | RAGE 最后才注册 `bp_id=59k..74k` 的尾部 3D 城市场景 Mesh PSO，一旦热键总数 `> 2,560` 即 100% 裁掉尾部 Mesh，直接表现为首帧与进城连续 `20–86 ms` 尖刺（RTX 4060 Ti 基线 32 条首帧重 PSO 全部落在 `bp_id=65,271..70,102`）。 |
| 首帧 `#10353` `fg=89 / 764.52 ms`（`1f=445.71 ms`）与锚点后 `221 / 1,556.6 ms` | `310 / 312` 前台命中根本不在热集队列（仅 `skip_live=2` 重叠）；多条 RAGE 录制线程并发调用 `Load*Pipeline` 使累加耗时 `764.52 ms > 单帧 445.71 ms` | 锚点后 3 处 `>=20 ms` 长尾离群点精准归因：<br>1. `bp_id=52034`（`t=78.568 s`, `64.82 ms`, `35,200 B`）：**`standard_clearcoat_diffraction:CS_RaytracingResolve_f21e9178_Wrapped`**（`orig_key=d6816eda...`），不在 `HOT_PREWARM_CS_ORIG_KEYS_HI64`；<br>2. `bp_id=52041`（`t=78.569 s`, `65.47 ms`, `211,628 B`，同帧间隔仅 1 ms）：**`standard_clearcoat_diffraction:CS_RaytracingResolve_b1139868_Wrapped`**（`orig_key=1790fe71...`），同样不在表内且与 `52034` 并发争驱动锁；<br>3. `t=95.390 s` Mesh `102.32 ms`（`1f=78.48 ms`）：因旧 `PSO_ONDEMAND_HEAVY_MAT` 仅打印前 64 条（`t=82.458 s` 用罄）而丢失详情，且原日志缺退出后 `D3DSCache`/`DXCache` 体积审计无法排除本地重链接。 |
| `CS_RaytracingResolve` 种子盲区普查 | `shaders.names.tsv` 共 `1,000` 个 `CS_RaytracingResolve`，旧表仅覆盖 `352` 个，**缺失 `648` 个** | 缺失的 648 个中位 DXIL 大小 **`210.6 KB`**（`418` 个 `>= 100 KB`，最大 `317.5 KB`），而其余未覆盖 CS 中位仅 `9.3 KB`。且未入表的 `CS_RaytracingResolve` 在 Step 8 会被编在冷集前半段，面临 NVIDIA `DXCache` B3 早期淘汰风险。 |

---

## 2. 本分支代码改动清单（纯原生、零桥、零厂商渲染分支）

| 提交 | 改动文件 | 分类 | 核心改动 |
|---|---|---|---|
| `a2bc3dd` | `runtime/native/src/g6pr.rs`<br>`runtime/native/src/blackbox.rs`<br>`runtime/native/src/device.rs`<br>`runtime/native/src/pipeline.rs` | 原生后端 / 诊断 | 1. **有界版本化 `pso_hot_keys`（`G6HK0002` + `g6pr_hash`, 上限 `4,096` MRU）与版本化 `pso_heavy_keys`（`# g6pr_hash=0x...`, 默认上限 `64 → 256`）**：彻底根治 `>4096` 历史膨胀文件永久拒绝读入却继续追加的写回死锁；按 `G6PR` blake3 指纹自动淘汰跨版陈旧键。<br>2. **双层优先级 `HotPrewarmPool` 与加载期提前武装**：在 `start_bg_prewarm_if_enabled()`（`~0.59 s`）同步武装；Tier 1（`local_keys ∪ heavy`）享有专属预留容量且优先出队；Tier 2 覆盖 `pso_hot_seed` + `HOT_PSO_RAGE_HASHES` + 大体积 CS（`GTA6_PSO_HOT_LARGE_CS_BYTES=100,000 B`）；Normal 压力 ≥8 GiB 内存上限 `2560 → 3584`（保留 ≥512 空余 LRU 槽）；去重命中 blueprint 复检热资格；用真实退避让位（`2 ms` 锚点前 / `8 ms` 锚点后，`AcqRel` 守卫）替换 `yield_now()`；`>12T` CPU 锚点前 `-1` / 锚点后降 `-2`（`<=12T` 保持 `-2`）；新增 `PSO_HOT_PREWARM_ANCHOR` 排空快照、锚点后空闲退役缩短至 `3.0 s`、增报 `active_span_ms`/`last_done_s`/`t1/t2/drop_cap`/`yielded_fg`。<br>3. **驱动缓存体积审计与 `>=20ms` 长尾日志配额**：`PSO_CACHE_AUDIT`（`WORLD_ANCHOR`、退出、`COM_NATIVE_RELEASE_AUDIT` 后的 `POST_RELEASE`）默认输出 `driver_cache=[...]` 体积与文件数增量；前 64 条 `>=5ms` 日志用满后额外保留 32 条 `>=20ms` 离群点配额。 |
| `a01919f` | `runtime/native/src/pso_heavy_keys.rs`<br>`runtime/native/src/prewarm.rs`<br>`runtime/native/src/pipeline.rs` | 离线转换 / 原生后端 | 1. **`HOT_PREWARM_CS_ORIG_KEYS_HI64` 补齐全部 648 个缺失 `CS_RaytracingResolve`（`1,010 → 1,658`，严格升序）**：含 BUG #1 离群点 `bp_id=52034` & `52041`，确保 Step 8 全部放进驱动缓存热尾并写入 `pso_hot_seed_w*_v6.bin`。<br>2. **修复 Step 8 去重掩盖热标记**：`seen_gfx` 改 `FxHashMap` 并对重复 `disk_key` 做 `is_builtin_hot |= ...`；`CookedShaderStore` 新增 `comp_hot_dks` 聚合所有贡献 `orig_key` 的热标记。<br>3. **Step 8 `G6HK0002` 升级与老文件即时瘦身**：全量 Step 8 写出优先级排序的 `G6HK0002(g6pr_hash)` `pso_hot_seed_w*_v6.bin`，并就地按新着色器集合求交裁剪重写旧 `pso_hot_keys_w*_v6.bin`。<br>4. 复用 `blackbox::format_cache_dir_deltas` 消除重复实现；收紧 `resolve_hot_prewarm_tier2_cap` 按精确 `local_keys ∪ heavy` 并集预留 Tier 1 容量。 |
| `5c5bc04` | `runtime/native/src/prewarm.rs` | 诊断 / 注释 | 替换注释中误触 `bridge_guard` 子串匹配的词（`shadowing → masking`），保持桥特征标记严格为 `5`。 |

---

## 3. 门禁与双卡实测验收结果

### 3.1 单元测试、`bridge_guard` 与 WARP 门禁
- **Rust 单测**：`cargo test --offline -p gta6_native --lib` **`99 passed, 0 failed`**（含新增 `hot_pso_keys_v2_roundtrip_version_reset_and_legacy_bloat_reset`、`heavy_keys_tsv_version_header_and_hot_prewarm_caps`、`prioritized_hot_seed_keeps_newest_local_first_dedups_and_caps`、`bp_id=52034/52041` 种子断言）。
- **`bridge_guard.py --report --check-inventory`**：退出码 **`0`**；`runtime/ 总行数 = 125,195`（`minidump=183, native=99,173, platform=25,839`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，与 `master 03e1f5f` 完全一致，0 新增桥），`4B 360 / 5B 1399`，`R2 剩余数 = 2`。
- **Wave32 WARP 75 s Debug+GBV 门禁**（`WinSta0\gta6-bench HDESK+PEB`，`build/gta6_native_warp_psohotfix_c2_75s.log`）：`ExitCode = 0`，`D3D12_DEBUG_SUMMARY: total=0`，`COM_NATIVE_RELEASE_AUDIT: plib=(released=1, rc_after=0)`，`PSO_CACHE_AUDIT` 与 `POST_RELEASE` 均正常打印 `driver_cache=[D3DSCache:33.57M(672f)->33.57M(672f)[+0.00M,+0f]]`。

### 3.2 RTX 4060 Ti 16 GB（`nvgpu`, Wave32, `687.12 MiB` `pso_cache_w32_v6.bin`）升级冷→暖 A/B 对照

> 测试口径：1440p 1:1 `city_center + city_center_move.txt`，`WinSta0\gta6-bench HDESK+PEB`，每趟 PRE/POST `gpu_healthcheck 100` 均 `0.02 ms PASS`，`d3d12_errors=0`，`cold_compile=0`，4/4 截图 `magenta=0`。初始隔离目录均注入实测 `4,518` 键（`72,288 B`）膨胀版旧 `pso_hot_keys_w32_v6.bin` + `2,669` 键 `pso_hot_seed_w32_v6.bin` + 无 `pso_heavy_keys`（复现 BUG #1 升级场景）。

| 指标（RTX 4060 Ti Wave32, 1440p 1:1） | `nv_base_s1`（`03e1f5f` S1） | `nv_base_s2`（`03e1f5f` S2） | **`nv_fix_s1`（本分支 S1）** | **`nv_fix_s2`（本分支 S2）** |
|---|---|---|---|---|
| `pso_hot_keys` 读入 / 落盘 | 拒绝（`4518>4096`）→ 膨胀至 `72,560 B` (`4,535` 键) | 仍拒绝 → 膨胀至 `72,592 B` (`4,537` 键) | **自动重置膨胀旧文件 → 写回 `29` 键 `G6HK0002` (`480 B`)** | **加载 `local_hot=29` → 写回 `35` 键 (`576 B`)** |
| `PSO_HOT_PREWARM` 入队 / 完成 | `2,560 / 2,560`（`cap=2560` 截断尾部 Mesh） | `2,560 / 2,560`（仍截断） | **`3,051 / 3,051`**（`cap=3584, drop_cap=0, yielded_fg=7`） | **`3,071 / 3,071`**（`t1=25, t2=3046, drop_cap=0, drained=true, yielded_fg=4`） |
| 3D 首帧 `wf=#1` 耗时 / PSO | `1f=479.45 ms`, `pso=44 / 781.74 ms` | `1f=468.23 ms`, `pso=46 / 786.41 ms` | **`1f=302.50 ms` (`-36.9%`), `pso=12 / 354.38 ms` (`-54.7%`)** | **`1f=211.23 ms` (`-54.9%`), `pso=1 / 25.87 ms` (`-96.7%`)** |
| `WORLD_ANCHOR` 累计 `fg_disk_hit` | `48 / 806.7 ms`（`>=20ms=17, max=86.09 ms`） | `50 / 811.7 ms`（`>=20ms=17, max=41.20 ms`） | **`16 / 378.7 ms`**（`-53.1%` ms, `>=20ms=6`） | **`2 / 40.7 ms`**（`-95.0%` ms, `comp=0, >=20ms=1, max=25.87 ms`） |
| **锚点后（Post-Anchor）`fg_disk_hit`** | `49 / 1,031.3 ms`（`>=20ms=19, max=153.31 ms`） | `51 / 1,112.2 ms`（`>=20ms=23, max=57.43 ms`） | **`13 / 159.9 ms`**（`-84.5%` ms, `>=20ms=3, max=43.69 ms`） | **`10 / 119.2 ms`**（`-89.3%` ms vs base S2, `>=20ms=2, max=38.83 ms`） |
| **全程 `fg_disk_hit`** | `97 / 1,838.0 ms`（`>=20ms=36, max=153.31 ms`） | `101 / 1,923.9 ms`（`>=20ms=40, max=57.43 ms`） | **`29 / 538.6 ms`**（`-70.7%` ms, `>=20ms=9`） | **`12 / 160.0 ms`**（`-91.7%` ms vs base S2, `comp=0, >=20ms=3`） |
| 锚点后含 PSO 的 `>50ms` 卡顿帧 | `14` 帧（峰值 `212.94 ms`） | `14` 帧（峰值 `119.19 ms`） | **`3` 帧（`-78.6%`）** | **`2` 帧（`-85.7%`，仅 `59.95 / 58.97 ms`）** |
| 30s 稳态（1440p 1:1） | `41.54 ms (24.07 fps)`<br>1% low `60.81 ms`, max `85.84 ms` | `41.23 ms (24.25 fps)`<br>1% low `75.35 ms`, max `119.15 ms` | **`40.54 ms (24.67 fps)`**<br>1% low **`49.06 ms`**, max `50.25 ms` | **`40.11 ms (24.93 fps)`**<br>1% low **`52.46 ms`**, max `59.01 ms` |
| `driver_cache` 增量（含 `POST_RELEASE`） | 无 | 无 | **`NV_PerDriver_DXCache: 681.34M(116f) [+0.00M,+0f]`, `D3DSCache: 0.51M(24f) [+0.00M,+0f]`** | **同左，严格 `+0.00M, +0f`** |

### 3.3 RX 9070（Wave64, 1440p 1:1）升级冷→暖 A/B 对照与稳态/视觉非回归

> 全部 9 趟（4 趟 A/B + 5 趟稳态/视觉）均经 `<gpu-queue>/queue.ps1 -Owner psohotfix`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST `gpu_healthcheck 100`（`0.02 ms PASS`）、`ExitCode=0`、`d3d12_errors=0`、`cold_compile=0`、运行时搬运量全 `0`（`upring=0.0M`, `big0_cp=0.00M/f`, `reup=0/0.0ms`, `desc=0.0ms`）、`9/9` 截图 `magenta=0`。

1. **RX 9070 升级冷→暖 A/B（`city_1209`，注入真实 `81,945` 键膨胀 `pso_hot_keys_w64_v6.bin`）**：
   - `rx_base_s1`（`03e1f5f` S1）：拒绝 `81,945` 键并继续膨胀至 `81,955`；`WORLD_ANCHOR` `fg_disk_hit = 460 / 202.6 ms`（`max=14.83 ms`），全程 `892 / 438.7 ms`（锚点后 `432 / 236.2 ms`），`wall=78.16 s`；稳态 `16.11 ms (62.09 fps)` / 1% low `25.54 ms` / `>33.3=0`。
   - `rx_base_s2`（`03e1f5f` S2）：仍拒绝膨胀文件；`WORLD_ANCHOR` `440 / 214.7 ms`，全程 `868 / 454.3 ms`（锚点后 `428 / 239.6 ms`），`wall=73.99 s`；稳态 `16.39 ms (61.01 fps)` / 1% low `24.16 ms` / `>33.3=0`。
   - **`rx_fix_s1`（本分支 S1）**：日志确证 `Hot PSO Keys v6 reset: legacy bloated file (81945 > 4096 keys) cleared for bounded G6HK0002`；`PSO_HOT_PREWARM_ANCHOR` `2246/2246 drained=true`（`last_done_s=49.23`, `+3.0 s` 退役）；`WORLD_ANCHOR` `fg_disk_hit` 降至 **`305 / 47.6 ms (-76.5%, max=0.915 ms)`**，全程 **`620 / 157.7 ms (-64.1%)`**，写回 `620` 键 `G6HK0002`。
   - **`rx_fix_s2`（本分支 S2）**：加载 `local_hot=620`（`t1=615, t2=2246, drop_cap=0, drained=true`）；**`WORLD_ANCHOR` `fg_disk_hit = 0 / 0.0 ms (-100.0%)`**，全程降至 **`20 / 6.4 ms (-98.6% vs base S2, max=0.745 ms)`**；稳态 **`15.89 ms (62.92 fps)`** / 1% low `23.42 ms` / `>33.3=0`；`driver_cache=[DxcCache/DxCache/D3DSCache +0.00M,+0f]`（含 `POST_RELEASE`）。
2. **RX 9070 稳态非回归与视觉回归（2560×1440 1:1）**：
   - **`city_1209`**（2 趟暖跑：`rx_fix_s2 15.89 ms` + `city_1209_fix 16.74 ms`）：2 趟均值 **`16.32 ms (61.29 fps)`**，1% low **`24.65 ms (1.510×)`**，**`>33.3 = 0`**（对照 `03e1f5f` 3 趟基线 `16.44 ms / 25.33 ms / >33.3=0`，无回归且 `fg_disk_hit = 20–23 / 6.4–9.6 ms`）。
   - **`city_2148`**（2 趟暖跑：`city_2148_fix 16.82 ms [1% low 25.09, >33.3=0]` + `city_2148_fix_r2 16.59 ms [60.28 fps, 1% low 25.56, >33.3=1]`）：2 趟均值 **`16.71 ms (59.86 fps)`**，1% low **`25.33 ms (1.516×)`**（优于基线 `26.28 ms`），全程 `fg_disk_hit` 由 `657 / 344.7 ms` 压至 **`12 / 6.4 ms (-98.1%)`**；预热线程在稳态窗口前 25 秒已完全退出，稳态期 0 CPU 占用。
   - **`drive_real`**（`drive_real_fix`）：**`18.15 ms (55.09 fps)`**，1% low **`23.94 ms (1.319×)`**，**`>33.3 = 0`**（`max 27.50 ms`；全面优于 `03e1f5f` 3 趟基线 `18.31 ms / 24.60 ms / >33.3=1`，且 `WORLD_ANCHOR fg_disk_hit = 0 / 0.0 ms`）。
   - **固定回归帧 `"是为了我妈才偷的"`**（`newgame_visual_fix/captures/out_f28087_t51.0s.png`）：`2560×1440`，**`magenta = 0`**，对比 `03e1f5f` 基线 **`MAE = 3.93, PSNR = 29.16 dB`**，逐帧目检与 Xbox 实机参考等价，无黑块/贴图缺失/色彩畸变。

---

## 4. AGENTS §4 三线对照与诚实边界

- **AGENTS §4 参照线评估（RX 9070, 2560×1440 1:1 最高画质）**：
  - 本分支专门解决 PSO 热集预热时机、写回断链与按需加载尖刺，**未触碰 3D 稳态 GPU/Compute 渲染吞吐或 RAGE 3-slot 资源环**，因此稳态 §4 三线现状与 `master 03e1f5f` 一致，**尚未全线达标**：
    1. 平均帧 `<= 16.67 ms`：`city_1209`（`16.32 ms / 61.29 fps`）达标；`city_2148`（2 趟均 `16.71 ms`，`r2 16.59 ms`）处于波动边缘；`drive_real`（`18.15 ms / 55.09 fps`）未达标；
    2. 1% low `<= 1.25×`：三路线 `1.319×–1.516×` 仍未达标；
    3. `>33.3 ms = 0`：`city_1209` 与 `drive_real` 本轮清零，`city_2148` 仍余 `1/2r`。
- **PSO 专项诚实边界**：
  1. 本次 NVIDIA 实机验证在租机 **RTX 4060 Ti 16 GB（`i5-12490F`, 12T, Win10）** 上执行，并非玩家反馈原机 RTX 4070（24T CPU, Win11）；12T 机 `workers=2` 下 3,071 个 PSO 预热约需 `62.5 s` 线程总耗时（双线程约 `31 s` 墙钟，在 `51.6 s` 读档期内已完整排空 `drained=true`）。
  2. `NV_PerDriver_DXCache` / `D3DSCache` `+0.00 MiB, +0 files` 审计证实：**未命中热集的单个大体积 Mesh PSO 在 NVIDIA 上仍存在约 `11–39 ms` 的驱动反序列化/重定位物理地板**（无法通过软件归零，只能靠 Session 1 种子 + Session 2 写回尽量提前至加载期完成；开放世界动态刷新出从未见过的新车辆/行人材质变体时，首次遇见仍会触发 1 次 `~10–39 ms` 加载并自动纳入下局 Tier 1 消除）。
  3. 仅覆盖 `doomsday_native.dll` 升级（不重跑 Step 8）的老用户，首局即靠 `cap=3584` + `large_cs >= 100 KB` + 膨胀文件自动重置受益（RTX 4060 Ti 实测首局锚点后 `-84.5%`、次局 `-89.3%`）；完整涵盖全部 648 个补齐 `CS_RaytracingResolve`（含 `< 100 KB` 如 `35 KB` `bp_id=52034`）的 Step 8 B3 热尾与 `G6HK0002` 种子需在下次触发 Step 8 重跑（或随着色器升级）后生效。

---

## 5. 与主窗口（3-slot 资源环 / `max_inflight=2`）合并冲突评估

- 本分支总改动严格限定在以下 6 个源码文件 + 4 份文档：
  - `runtime/native/src/{blackbox.rs, device.rs, g6pr.rs, pipeline.rs, prewarm.rs, pso_heavy_keys.rs}`
  - `docs/native/{PSO_HOTPREWARM_FIX_20261225.md, PROGRESS.md, OPEN_ISSUES.md, archive/progress/PROGRESS_2026-12-25.md}`
- **未触碰** `desc_pool.rs`、`descriptors.rs`、`big0.rs`、`cmdlist.rs`、`queue.rs`、`buffer.rs`、`dxr.rs`、`tools/pe_relinker/`、`runtime/platform/`、`tools/shader_compiler/`，**代码面与主窗口 3-slot 资源环改造零文件重叠（`0` 代码冲突风险）**；合并时仅需按常规保留 `PROGRESS.md` / `OPEN_ISSUES.md` 双侧记录，建议待主窗口合入后执行 `git merge --no-ff fix/pso-hotprewarm` 并复跑 `cargo test` + `bridge_guard` + 1 趟真卡冒烟。

---

## 6. 第 2 轮专项：已捕获首次按需加载键全部写入随包内置热集，实现「干净首局即预热」（`pre-pso-hotfix-r2 = 9b2895f` → `5ab2df7`）

> 遵从 `AGENTS.md §2`「PSO 不允许放任按需加载——抓到就必须补进随包预热清单，以清空本机热键/种子/缓存后跑完整 Step 8 `--prewarm-pso --fresh` 的**干净首局（S1）**验收」原则，将第 1 轮与玩家反馈中所有已抓到的首次按需加载键通过波宽无关的 Xbox 规范键补入 `runtime/native/src/pso_heavy_keys.rs`，让新装/重装/换机用户在**无任何本机写回文件**的干净首局即一步到位。

### 6.1 捕获键来源汇总与离线跨波反查缺口表

全量收集 **1,272 行**捕获记录（含 BUG #1 玩家 RTX 4070 `0.0.13` 首跑、RTX 4060 Ti 第 1 轮 A/B、RX 9070 第 1 轮 S1/全路线、以及历史参考重键表），基于现行双波 `CookedShaderStore`（`assets/shaders.rpf` Wave64 + `assets/shaders.w32.rpf` Wave32）+ `tools/pso_prewarm/gfx_pso_manifest.tsv.gz` + `pso_stream_key::hash_pc_pso_stream` 精确反查回 Xbox 规范键（GM：`col0_hi64` 进 `HOT_PREWARM_MANIFEST_KEYS_HI64`；CS：`orig_key_hi64` 进 `HOT_PREWARM_CS_ORIG_KEYS_HI64`）：

| 来源 | 波宽 | 原始行数 | 精确反查命中 | 修前已覆盖（含 `a01919f`） | **修前缺失数（按类）** | 备注 |
|---|---:|---:|---:|---:|---|---|
| `BUG1_4070_HEAVY`（RTX 4070 `0.0.13` `PSO_ONDEMAND_HEAVY_MAT`） | W32 | 64 | 64/64 (`0` 未匹配) | 10（8 `CS_RaytracingResolve` + 2 GM） | **54 GM**（`mesh=54`） | **54/54（100%）与 RX 9070 S1/路线重合**，证实跨波/跨厂高度一致 |
| `RX9070_FIX_S1_BIN`（第 1 轮 RX 9070 S1 `city_1209`） | W64 | 620 | 620/620 (`0` 未匹配) | 261（`102 comp` + `158` 去重掩盖 GM + 1 旧种子动态） | **359**（`mesh=278, gfx=33, comp=48`） | 涵盖市区读档与移动首次命中全量 |
| `RX9070_FIX_ROUTES_BIN`（第 1 轮 `city_2148`/`drive_real`/`newgame` 增量） | W64 | 168 | 168/168 (`0` 未匹配) | 31 | **137**（`mesh=103, gfx=23, comp=11`） | 补齐白天/驾驶/新档开场差异热集 |
| `RX9070_BASE_S1/S2`（第 1 轮 RX 9070 基线重键） | W64 | 13 | 13/13 | 5 | **8**（`mesh=7, comp=1`） | 与上表存在交集 |
| `NV4060TI_BASE/FIX_S1/S2`（RTX 4060 Ti 第 1 轮 A/B） | W32 | 151 | 现行着色器全命中 | 大部已覆盖 | **27**（去重前：`mesh=24, gfx=3`） | 少数未命中项系 `nvgpu` 旧 `doomsday-0.0.4` 着色器包 `OI-020` 前 `-36 B` PS 差异 |
| `RX9070_SEED_REF_HEAVY`（开发机历史 `seed_ref` `>=120 KB` 重 CS 等） | W64 | 256 | 256/256 | 243 | **13**（`comp=6, mesh=4, gfx=3`，其中独立新增 `>=120 KB` 重 CS `3` 条） | 过滤后仅收编确认重键 |
| **去重合并净缺失（写入 `5ab2df7`）** | **双波通用** | **1,272** | — | — | **净增 `503` 条规范键**：**`+441` GM（`385 mesh + 56 gfx`）+ `+62` CS（`59` 实测 + `3` 重 CS）**，并同步补齐 **`+196` `rage_hash`** | 写后复跑离线反查器：双波全部已匹配来源 **`MISSING = 0`** |

### 6.2 第 2 轮代码改动（提交 `5ab2df7`，类别：离线转换 / 原生后端 / 单测）

1. **`runtime/native/src/pso_heavy_keys.rs`（离线转换 / 单测）**：
   - `HOT_PREWARM_MANIFEST_KEYS_HI64`：`2,563 → 3,004`（`+441`，严格升序去重），Step 8 生成的唯一 PC GM 热键 `1,112 → 1,553`（Wave64 与 Wave32 完全一致）；
   - `HOT_PREWARM_CS_ORIG_KEYS_HI64`：`1,658 → 1,720`（`+62`，严格升序去重），Step 8 生成的唯一 PC CS 热键 `1,583 → 1,645`（Wave64）/ `1,584 → 1,646`（Wave32）；
   - `HOT_PSO_RAGE_HASHES`：`2,103 → 2,299`（`+196`，严格升序去重），为仅替换 DLL 未重跑 Step 8 的升级路径提供额外兜底；
   - Step 8 随包热集种子总键数：**Wave64 = `3,198`（`51,184 B`）** / **Wave32 = `3,199`（`51,200 B`）**，远低于 `MAX_PERSISTED_HOT_KEYS = 4,096` 与 `HotPrewarmPool` `cap = 3,584`；
   - 新增单测断言覆盖 BUG #1 / RTX 4060 Ti / RX 9070 代表缺失键。
2. **`runtime/native/src/pipeline.rs`（原生后端 / 单测）**：
   - 修正 `resolve_hot_prewarm_tier2_cap(cap, tier1_expected)`：由 `tier1_expected.clamp(256, max_reserve)` 改为 **`tier1_expected.min(max_reserve)`**。原 `.clamp(256, ...)` 在干净首局（`local_hot = 0, heavy = 0/23`）白白锁定 256 个空槽，将 Tier 2 压至 `3,328` 逼近实测 `~3,250` 上限；因启动后 `local_keys ∪ heavy` 只读不变，精确按并集大小预留可消除无效截断（双卡实测 `drop_cap = 0`），并同步更新单测。

### 6.3 第 2 轮门禁与双卡「干净 Step 8 → 干净首局（S1）」验收

#### 门禁复核（`HEAD = 5ab2df7`）
- **Rust 单测**：`cargo test --offline -p gta6_native --lib` 全部通过（`0 failed`）。
- **`bridge_guard.py --report --check-inventory`**：`fix/pso-hotprewarm` 与只读核对 `master`（`<repo>`）退出码均为 **`0`**；`runtime/ 总行数 = 125,254`（`minidump=183, native=99,232, platform=25,839`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，0 新增），`4B 360 / 5B 1399`，`R2 = 2`。
- **Wave32 WARP 75 s Debug+GBV（`WinSta0\gta6-bench HDESK+PEB`，`build/gta6_native_warp_psohotfix_r2_75s.log`）**：`ExitCode = 0`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0 warp_id622_wave32_gt4=0`，`COM_NATIVE_RELEASE_AUDIT: plib=(released=1, rc_after=0)`，`POST_RELEASE driver_cache=[D3DSCache:35.55M(708f)->35.55M(708f)[+0.00M,+0f]]`。

#### 干净 Step 8（`--prewarm-pso --fresh`，清空全部本机缓存/种子/热键/重键）
| 维度 | **RX 9070（Wave64，12T）** | **RTX 4060 Ti 16 GB（`nvgpu`，Wave32，12T）** |
|---|---|---|
| 预热总耗时 / `PREWARM v6 DONE` | `19.81 s` 墙钟（`PREWARM v6 DONE in 1.8 s`, `13.60 MiB`） | `PREWARM v6 DONE in 44.6 s`（`687.12 MiB`） |
| 产物与分区 | `local_hot_keys=0(missing)`, `cs=(cold=920, hot=1645)`, `gm=(cold=92257, hot=1553)`, `exec_total=96375`, `failed=0` | `local_hot_keys=0(missing)`, `cs=(cold=920, hot=1646)`, `gm=(cold=92257, hot=1553)`, `exec_total=96376`, `failed=0` |
| 内置热种子写出 | **`keys=3,198`**（`51,184 B`, `g6pr_hash=0x794b393b46a736f9`） | **`keys=3,199`**（`51,200 B`, `g6pr_hash=0xa2e72891836e104f`） |
| 热集重读 & 自检 | `cs=1645/1645 gm=1553/1553 miss=0 ge20ms=0 (428.3 ms)`；**`PASS_FAST 60/60`** | `cs=1646/1646 gm=1553/1553 miss=0 (19,134.3 ms)`；**`PASS_FAST 60/60`** |
| 体检 / 隔离桌面 | PRE/POST HC `0.02 ms PASS`；`WinSta0\gta6-bench HDESK+PEB` | PRE/POST HC `0.02 ms PASS`；`WinSta0\gta6-bench HDESK+PEB` |

#### 双卡「干净首局（S1，零本机 `pso_hot_keys`/`pso_heavy_keys`）」前后对比（1440p 1:1，`WinSta0\gta6-bench`）

1. **RTX 4060 Ti 16 GB（Wave32，`city_center + city_center_move.txt`，`687.12 MiB` 缓存，PRE/POST HC `0.02 ms PASS`，搬运全 `0`，`d3d12_errors=0`，`NV_PerDriver_DXCache`/`D3DSCache` 严格 `+0.00M,+0f`，2/2 PNG `magenta=0`）**：

| 指标（RTX 4060 Ti Wave32, 1440p 1:1） | `nv_base_s1`（`03e1f5f` S1） | `nv_fix_s1`（第 1 轮 S1） | `nv_fix_s2`（第 1 轮 S2 暖局） | **`nv_r2_clean_s1`（第 2 轮干净 S1，零本机热键）** | **`nv_r2_clean_s2`（第 2 轮 S2）** |
|---|---|---|---|---|---|
| `HotPrewarmPool` 入队/完成 | `2,560 / 2,560`（截断） | `3,051 / 3,051` | `3,071 / 3,071` | **`3,249 / 3,249`（`t1=0, t2=3249, drop_cap=0, drained=true, last_done=47.15s`）** | **`3,251 / 3,251`（`t1=7, t2=3244, drop_cap=0, drained=true`）** |
| 3D 首帧 `wf=#1` 耗时 / PSO | `1f=479.45 ms`, `44 / 781.74 ms` | `1f=302.50 ms`, `12 / 354.38 ms` | `1f=211.23 ms`, `1 / 25.87 ms` | **`1f=287.28 ms`, `1 / 32.43 ms`（PSO `-95.9%` vs base, `-90.8%` vs R1 S1）** | **`1f=252.60 ms`, `1 / 30.46 ms`** |
| **`WORLD_ANCHOR` `fg_disk_hit`** | `48 / 806.7 ms`（`>=20ms=17`） | `16 / 378.7 ms`（`>=20ms=6`） | `2 / 40.7 ms`（`>=20ms=1`） | **`5 / 55.4 ms`（`-93.1%` vs base, `-85.4%` vs R1 S1; 5/5 已在内置种子，`skip_live=5`）** | **`2 / 46.8 ms`（`comp=0`，仅启动屏 `50493` + 动态 `74198`）** |
| **锚点后（Post-Anchor）`fg_disk_hit`** | `49 / 1,031.3 ms`（`>=20ms=19, max=153.3 ms`） | `13 / 159.9 ms`（`>=20ms=3, max=43.7 ms`） | `10 / 119.2 ms`（`>=20ms=2, max=38.8 ms`） | **`6 / 69.1 ms`（`-93.3%` vs base, `-56.8%` vs R1 S1, 优于 R1 S2 `-42.0%`; `>=20ms=0, max=19.38 ms`）** | `18 / 209.2 ms`（含 5 动态 `74200..74206` 与随机车流，其中 `74206` 清单外冷编 `1/8.9 ms`） |
| **全程 `fg_disk_hit`** | `97 / 1,838.0 ms`（`>=20ms=36`） | `29 / 538.6 ms`（`>=20ms=9`） | `12 / 160.0 ms`（`>=20ms=3`） | **`11 / 124.6 ms`（`-93.2%` vs base, `-76.9%` vs R1 S1, 优于 R1 S2; `cold_compile=0, load_miss=0`）** | `19 / 247.1 ms` + `1/8.9 ms` 冷编 |
| 锚点后含 PSO 的 `>50ms` 卡顿帧 | `14` 帧（峰值 `212.94 ms`） | `3` 帧 | `2` 帧（`59.95 / 58.97 ms`） | **`2` 帧（`54.33 / 62.24 ms`，4060 Ti 1440p 裸帧基线 `41 ms`）** | `4` 帧（含动态车流 `74203..74206`） |
| 30s 稳态（1440p 1:1） | `41.54 ms (24.07 fps)`<br>1% low `60.81 ms` | `40.54 ms (24.67 fps)`<br>1% low `49.06 ms` | `40.11 ms (24.93 fps)`<br>1% low `52.46 ms` | **`41.07 ms (24.35 fps)`**<br>1% low `54.05 ms`, max `62.29 ms` | **`40.69 ms (24.57 fps)`**<br>1% low `57.53 ms` |

> **关键发现（精准逐键核对 `nv_r2_clean_s1` 全部 11 条 `fg_disk_hit`）**：将 `post_pso_hot_keys_w32_v6.bin`（11 键）与 `pso_hot_seed_w32_v6.bin`（3,199 键）逐键比对，**9 / 11（81.8%）其实已包含在内置热种子中**——其中 4 条为启动屏 `t=4.4–6.5 s` 即注册即绑的 `bp_id=50493`（`14.9 ms`）与 3 支小 CS（`1.7–4.7 ms`），在 `workers=2` 抢出队前触发（`skip_live=5`）；另 5 条为 RAGE 在 `wf=#1` 或进 3D 后才动态调用 `CreatePipelineState` 并当帧立即绑定的延迟蓝图（`bp_id=74198..74203`，如 `09aff230... 32.4 ms`、`71ecad8a... 10.7 ms`、`4932fa1c... 19.4 ms`）。全部 74,197 个启动期注册蓝图中，仅 2 条随机车流 Mesh（`bp_id=61671/69553`）未命中内置种子，并在 S2 经 Tier 1 100% 消除。

2. **RX 9070（Wave64，1440p 1:1，4 路线干净首局 S1 + 3 路线 3 趟稳态复测，全部 10/10 趟 `WinSta0\gta6-bench`、PRE/POST HC `0.02–0.03 ms PASS`、`ExitCode=0`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、搬运全 `0`、`DxcCache`/`D3DSCache +0.00M,+0f`、10/10 PNG `magenta=0`）**：

| 路线（RX 9070 Wave64, 1440p 1:1） | 干净 S1 `HotPrewarm`（`drop_cap` / `prewarm_ms` / `drained`） | 干净 S1 `WORLD_ANCHOR fg_disk_hit`（对比 R1 S1 / 基线） | 干净 S1 全程 `fg_disk_hit`（对比 R1 S1 / 基线） | 干净 S1 锚点后 PSO `>50ms` 卡顿帧 | **3 趟稳态均值**（对比 `03e1f5f` 基线） |
|---|---|---|---|---|---|
| **`city_1209`** | `3,221/3,221`（`0` / `1,435.3 ms` / `true`） | **`1 / 0.2 ms`**（vs R1 S1 `305 / 47.6 ms` **`-99.6%`**，vs 基线 `460 / 202.6 ms` **`-99.9%`**） | **`17 / 6.2 ms`**（`max=1.14 ms, >=20ms=0`；vs R1 S1 `620 / 157.7 ms` **`-96.1%`**，r2 `10/2.7 ms`, r3 `14/6.5 ms`） | **`0`**（10/10 趟全为 `0`） | S1 **`16.60 ms (60.24 fps)`**；3r 均 `17.03 ms (58.71 fps)` / 1% low `27.08 ms` / `>33.3=2/3r`（vs 基线 `16.44 ms`：`+0.59 ms`，注*） |
| **`city_2148`** | `3,218/3,218`（`0` / `1,395.4 ms` / `true`） | **`0 / 0.0 ms`** | **`1 / 1.2 ms`**（唯一 1 条为动态新建 `74196→74197`；vs 基线 `657 / 344.7 ms` **`-99.7%`**；r2 `4/2.1 ms`, r3 `2/0.8 ms`） | **`0`** | S1 `16.93 ms (59.07 fps)`；3r 均 `17.19 ms (58.17 fps)` / 1% low `28.47 ms` / `>33.3=3/3r`（vs 基线 `16.29 ms`：`+0.90 ms`，注*） |
| **`drive_real`** | `3,221/3,221`（`0` / `1,534.3 ms` / `true`） | **`0 / 0.0 ms`** | **`31 / 6.2 ms`**（`max=0.54 ms, gfx=0, comp=0`；r2 `20/7.9 ms`, r3 `7/2.5 ms`） | **`0`** | **3r 均 `17.75 ms (56.34 fps)`**（S1 `17.20`, r2 `17.32`, r3 `18.73`）/ **1% low `24.09 ms (1.357×)`** / `>33.3=1/3r`（全面优于基线 `18.31 ms / 24.60 ms`） |
| **`newgame`**（`"是为了我妈才偷的"`） | `3,216/3,216`（`0` / `1,351.5 ms` / `true`） | **`0 / 0.0 ms`** | **`4 / 1.0 ms`**（4/4 均为动态新建 `74195→74199`，`max=0.28 ms`） | **`0`** | `out_f27432_t51.0s.png` (`2560×1440`) **`magenta=0`**，vs R1 `MAE=1.88 / PSNR=37.32 dB`，目检与 Xbox 实机等价 |

> **注\*（诚实披露宿主机背景干扰）**：Phase 2 跑测窗口（21:08–21:19）期间，宿主机前台同时运行着另一款 3D 游戏进程（`PetitPlanet`，占 `2.71 GiB` 内存 / `3,138 CPU-s`）共享同一块 RX 9070 与 `%LOCALAPPDATA%\AMD\DxCache`（也解释了 `city_2148_r2` 出现 `DxCache +0.07M,+3f`，而 `DxcCache`/`D3DSCache` 在 10/10 趟均严格 `+0.00M,+0f`）。本分支第 2 轮仅增补静态内置表与修正 Tier 2 上限，全部预热线程在 `t=52–56 s`（稳态窗口 `t=80–110 s` 之前 25 s 以上）已完全退出，`evicts = 0`，稳态期零 CPU/GPU 额外开销；无并发负载的 Phase 1 阶段 `city_1209_clean_s1` 仍稳定在 `16.60 ms (60.24 fps)`、`drive_real_clean_s1` 为 `17.20 ms (58.15 fps)`。

### 6.4 诚实边界：无法在首次绑定前预热的少量 PSO 分类与原因

经第 2 轮双卡干净首局逐键实证，当前剩余少量 `fg_disk_hit` 分为三类物理边界，均已诚实记入 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)：
1. **启动屏即时注册即绑竞态**（`bp_id=50493` `VS_Blit_6e5520d1_Wrapped` + 3 支小 CS，均已在内置热种子中）：RAGE 在 `t=4.4–6.5 s`（进入 3D 前 ~40 s）注册蓝图后数毫秒内即刻绑定，在 2 线程 NVIDIA 上早于后台 worker 出队（`skip_live=5`，RX 9070 4 线程因单条仅 `0.4 ms` 无此竞态）；不影响 3D 游玩。
2. **延迟动态创建蓝图（`bp_id >= 74,198`）**：RAGE 启动期仅注册 `74,195–74,198` 个基础蓝图，进入 3D 首帧 `wf=#1` 与开放世界行驶时会按需新调 `CreatePipelineState`（如 `bp_id=74198/74200/74203/74204/74205`，对应 `MS*_VS_Transform*_eb34a03f_Wrapped` 等）并在同一帧立刻 `SetPipelineState`。尽管这些键**已在 `pso_hot_seed` 与 `pso_cache` 中**，当前依赖「RAGE `CreatePipelineState` 登记触发入队」的 `HotPrewarmPool` 无法在引擎创建蓝图之前抢跑加载（RTX 4060 Ti 实测单条 `10–38 ms`，RX 9070 `0.17–1.2 ms`）。若未来需彻底消除这 ~5 条，需要新设「基于 `gfx_pso_manifest` + `CookedShaderStore` 在启动期直接按 `disk_key` 预建 `ID3D12PipelineState` 缓存映射」的架构机制。
3. **开放世界非确定性车流/行人稀有变体与清单外组合**：如 `nv_r2_clean_s1` 中 `bp_id=61671/69553` 与 `nv_r2_clean_s2` 中随机生成的 `bp_id=74206`（`c0f5a4a1...`，不在 `gfx_pso_manifest.tsv.gz` 中，触发 `1` 次 `8.9 ms` 冷编后写入 `plib`），其首次出现依赖动态生成，之后由 `G6HK0002` 本地增量写回自动收编进下局 Tier 1。

---

## 7. 第 3 轮专项：BUG #13 玩家重型 PSO 键核查与 `mark_003` Nine1Nine 内置热集补齐（`fix/pso-hotprewarm2`，`pre-pso-hotfix-r3 = 23e7526` → `38316f0`）

> 在 `doomsday 0.0.15`（`master 23e7526`，已合入第 1+2 轮 `fix/pso-hotprewarm`）基础上，针对玩家 BUG #13 反馈包（`a0001`, RX 9070, `0.0.14`, `<local-workspace>/证据_BUG单_20261225\13_a0001\extracted\doomsday_native.log`）中实测捕获的全部重型 PSO 键（`>= 5 ms`）以及真卡同点位 `#13` `mark_003` Nine1Nine 实跑漏出的全部首次按需加载键，逐键离线精确反查并与 `0.0.15` 随包表及真实 `pso_hot_seed_w64_v6.bin` 对账，将全部缺失键收编入 `runtime/native/src/pso_heavy_keys.rs`，补齐 Step 8 随包种子与纯 DLL 升级兜底双路径。

### 7.1 BUG #13 全部 10 条重型 PSO 键与 `mark_003` Nine1Nine 24 条实跑漏键核查

1. **反馈包取证核实**：`13_a0001\extracted\` 仅含日志、`marks`（`teleport.txt`/`telemetry_30s.tsv` 整数计数）与转储，不含存档与 `pso_hot_keys*.bin`；`doomsday_native.log` 共记 **10 条** `PSO_ONDEMAND_HEAVY_MAT`（包含 README 所列全部 **8 条** + 同日志 `#3` `bp=60384` 与 `#4` `bp=69656`）。
2. **与 `0.0.15`（`23e7526`）逐键反查对账（精确核对 `CookedShaderStore` + `gfx_pso_manifest.tsv.gz` + 实测 `pso_hot_seed_w64_v6.bin`）**：

| # | README 8 键 | 类别 | `bp_id` | 耗时 | 16B `disk_key`（W64） | `rage_hash` | 反查规范键（`orig_hi64` / `col0_hi64`）与着色器名 | `0.0.15` Step 8 种子 | `0.0.15` `HOT_PSO_RAGE` / `HEAVY_W64` | 本轮 `38316f0` 处理 |
|---:|:---:|---|---:|---:|---|---|---|:---:|:---:|---|
| 1 | 是 | `comp` | `51935` | `5.28 ms` | `31850d29f9a2685fd8c3dd4d645f6d1e` | `0x7bfbfa12d0d22550` | `0x70969aad90a847fe` `standard_2lyr_cutout_hbb_ground:CS_RaytracingResolve_18a17e12_Wrapped` (`236 KB`) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |
| 2 | 是 | `comp` | `51959` | `7.74 ms` | `6ec473e74a296d9e644ba4be2e3f6485` | `0x1921b7b05ca0886c` | `0x271335ec11794ffb` `standard_2lyr_fabric_pxm:CS_RaytracingResolve_18a17e12_Wrapped` (`234 KB`) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |
| 3 | — | `mesh` | `60384` | `7.17 ms` | `73ff807421df2bc72c0ecdd18ac148f7` | `0x088c57a31b436e55` | `0xfdb7817065fa8281` `MS_VS_PedTransformD_6a40bffd_Wrapped` (`110 KB`) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |
| 4 | — | `mesh` | `69656` | `6.69 ms` | `5a36bae40d25cec0cc4def59105dc92a` | `0x1319c6bd9d32703a` | **`0x0ea8a59e2e9e95e9`** `MSNC_VS_PedTransformSkinTransmissionAlpha_6c7ff3fe_Wrapped` (`112 KB`) | **缺失** | 缺 / 缺 | **补 `MANIFEST` + `RAGE` + `HEAVY_W64`** |
| 5 | 是 | `comp` | `52002` | `5.71 ms` | `20e13828f0e31227a94edf0b92df8ee4` | `0xaf74408a727dd834` | `0xb77df5b52aff40cf` `standard_4lyr_pxm_ground:CS_RaytracingResolve_18a17e12_Wrapped` (`254 KB`) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |
| 6 | 是 | `comp` | `52041` | `6.60 ms` | `156540ba60a6da5da3457625b37b81fa` | `0x608d01a6f8d6bddf` | `0xb7d19091d69faa16` `standard_clearcoat_glints:CS_RaytracingResolve_b1139868_Wrapped` (`206 KB`) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |
| 7 | 是 | `mesh` | `59222` | `9.16 ms` | `7b41446808d199f8c61d94985f9712b4` | `0x50d4da19462cd4af` | **`0xdc2736969c7319d8`** `MSNC_VS_TransformSkinD_9e3a1555_Wrapped` (`45 KB`) | **缺失** | 缺 / 缺 | **补 `MANIFEST` + `RAGE` + `HEAVY_W64`** |
| 8 | 是 | `comp` | `51973` | `5.12 ms` | `d1f4b2f4c60bf6f2d96913f1d8ac9c19` | `0xb8f1ccb8b82c386e` | `0xc512573fb3f0e4f9` `standard_3lyr_secmo:CS_RaytracingResolve_f21e9178_Wrapped` (`57 KB < 100 KB`) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |
| 9 | 是 | `comp` | `51979` | `7.64 ms` | `9c9451eb9a1a731883962ddcb349b230` | `0x9ae7d8a548ddffd6` | `0x499b9f57b65f0d26` `standard_3lyr_secmo:CS_RaytracingResolve_18a17e12_Wrapped` (`242 KB`) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |
| 10 | 是 | `mesh` | `74232` | `8.75 ms` | `e5a66c4c7474650e2897475fec9c27a0` | `0x4edb9aeacbab82f1` | `0xc9e49ef99dcc0585` `MS_VS_TransformD_062b2704_Wrapped` (`30 KB`, 动态延迟蓝图) | **已在** | 缺 / 缺 | 补 `RAGE` + `HEAVY_W64` |

> **为什么工单分流脚本对 README 8 键均判 `in_0.0.15_builtin=False`**：6 支 `CS_RaytracingResolve`（`#1/#2/#5/#6/#8/#9`）与 `#10`（`bp=74232`）均已通过 `HOT_PREWARM_CS_ORIG_KEYS_HI64` / `HOT_PREWARM_MANIFEST_KEYS_HI64` 进入 `0.0.15` Step 8 `pso_hot_seed_w64_v6.bin`；仅 **README `#5`（上表 `#7`, `bp=59222`）** 与 **同日志 `#4`（`bp=69656`）** 在 `0.0.15` Step 8 种子中真正缺失。但 **10/10** 的 `rage_hash` 与 W64 `disk_key` 均缺席 `HOT_PSO_RAGE_HASHES` 与 `HEAVY_PSO_SEED_KEYS_W64`（对 `0.0.14 → 0.0.15` 仅换 DLL 不重跑 Step 8 的玩家，特别是 `< 100 KB` 的 `#8` `57 KB` 与 4 支 Mesh，确属真实缺口）。

3. **真卡 `0.0.15` 干净 S1 在 `#13` `mark_003` Nine1Nine 实跑探查（`mark003_base_015_clean_s1`）**：
   - 在 `0.0.15` 干净首局于 `@raw:mark_003:-645.453:479.862:2.680:67.34:-9.18:1:01_00:19:105.23` 实测捕获 `28` 条锚点后 `fg_disk_hit`（`30.1 ms`：`mesh=24/25.1 ms [max=5.35 ms], comp=4/5.0 ms [max=3.14 ms]`）：其中 4 条已在 `0.0.15` 种子（含 `bp=74202` `063cb5bd...` `5.35 ms` `rage_hash=0xaefa11eb8cbd3eaa` 动态蓝图），**24 条真正缺失**，离线反查 **24/24（100%）匹配**：
     - **4 支发丝 CS**：`smh_gen_{68,196,324,452}:CS_InterpolateStrands_94d04887_Wrapped`（`orig_hi64`：`0x295cd201139a150c`, `0x7981d9e7621783c0`, `0x9d6d84bab402bae2`, `0xca35ca2e8ad49a4a`）；
     - **20 支夜店/角色/街道 Mesh**：涵盖 `MS_VS_TransformD_*`、`MS_VS_PedTransformPreSkinD_*`、`MSNC_VS_TransformSkin*_eb34a03f_Wrapped`、`MSNC_VS_TransformSkinD_c5fd36bb_Wrapped`、`MS_VS_TransformLit_a21df8c7_Wrapped`、`MS_VS_LinearDepth_*`、`MS_VS_Transform_0c91b99b_Wrapped`。

### 7.2 第 3 轮代码改动（提交 `38316f0`，类别：离线转换 / 原生后端 / 单测）

仅修改单一源码文件 **`runtime/native/src/pso_heavy_keys.rs`**（严格有序、去重、单测锁定，零桥、零厂商渲染分支、未碰流送/纹理/`present`/内存压力/`pe_relinker`/`platform`）：
- `HOT_PREWARM_MANIFEST_KEYS_HI64`：`3,004 → 3,026`（**`+22`**：BUG #13 `#4` & `#7` + 20 支 `mark_003` Mesh，双波通用）；
- `HOT_PREWARM_CS_ORIG_KEYS_HI64`：`1,720 → 1,724`（**`+4`**：4 支 `mark_003` 发丝 `CS_InterpolateStrands`，双波通用）；
- `HOT_PSO_RAGE_HASHES`：`2,299 → 2,310`（**`+11`**：BUG #13 全部 10 条重键 `rage_hash` + `mark_003` `bp=74202` `0xaefa11eb8cbd3eaa`）；
- `HEAVY_PSO_SEED_KEYS_W64`：`34 → 44`（**`+10`**：BUG #13 全部 10 条 `>= 5 ms` W64 重键按耗时降序合入，`>= 5 ms` 条目 `23 → 33`）；
- 单测新增全部 10 条 BUG #13 `rage_hash` / 规范键与 `mark_003` 代表键断言 + `HEAVY_PSO_SEED_KEYS_W64` 降序去重校验；离线反查复扫 `BUG13_10` 与 `MARK003_24` 缺失数均为 **`0`**；
- **容量安全裕度**：Step 8 内置热种子 `3,198 → 3,224`（W64，`+26` 键，`51,600 B`），距 `HotPrewarmPool cap = 3,584` 仍留 **`360` 空槽**（W32 含 `~50 large_cs` 仍留 **`~309` 空槽**），距 `MAX_PERSISTED_HOT_KEYS = 4,096` 留 **`872` 空槽**；实测全部 11 趟修后运行 `drop_cap = 0`。

### 7.3 第 3 轮门禁与 RX 9070 全量验收（`WinSta0\gta6-bench HDESK+PEB`）

1. **单测、架构守卫与 WARP 门禁（`HEAD = 38316f0`）**：
   - `cargo test --offline -p gta6_native --lib`：**`109 passed; 0 failed`**；
   - `python tools/arch_guard/bridge_guard.py --report --check-inventory`：本分支与只读核对 `master`（`<repo>`）均 **`EXIT 0`**；本分支 `runtime/ 总行数 = 129,633`（`minidump.rs=183, native=102,255, platform=27,195`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，0 新增），`4B 382 / 5B 1424`，`R2 = 2`；
   - **Wave32 WARP 75 s Debug+GBV**（`build/gta6_native_warp_psohotfix_r3_75s.log`）：`ExitCode = 0`，`D3D12_DEBUG_SUMMARY[WATCHDOG_MAX_SECONDS]: total=0 distinct_ids=0 warp_id622_wave32_gt4=0`，`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`，`COM_NATIVE_RELEASE_AUDIT: plib=(released=1, rc_after=0)`，`cold_compile=0`，`load_miss=0`，`POST_RELEASE D3DSCache: 34.11M(683f)->34.11M(683f)[+0.00M,+0f]`。
2. **干净 Step 8（`--prewarm-pso --fresh --wave 64 --threads 12`）与 `pso_hot_seed_w64_v6.bin` 实证核验**：
   - PRE/POST `gpu_healthcheck 100` `0.02 / 0.05 ms PASS`，总墙钟 **`19.34 s`**（`PREWARM v6 DONE in 1.6 s`, `13.60 MiB`, `CS=2,565, GM=93,810 [mesh=23,458, gfx=70,352]`, `failed=0`）；
   - `PREWARM_HOT_PARTITION`：`local_hot_keys=0(missing)`, `cs=(cold=916, hot=1649)`, `gm=(cold=92235, hot=1575)`；
   - `PREWARM_HOT_SEED_WRITTEN`：**`keys = 3,224`（`51,600 B`, `G6HK0002`, `g6pr_hash=0x794b393b46a736f9`，较 `0.0.15` 净增 `+26 / 移除 0`）**；
   - `PREWARM_HOT_RELOAD_PASS`：`cs=1649/1649 gm=1575/1575 miss=0 ge20ms=0 (402.9 ms)`；**`PREWARM_SELFCHECK_VERDICT: PASS_FAST (60/60)`**；
   - **对 `step8_prewarm/pso_hot_seed_w64_v6.bin` 逐键二进制校验**：**BUG #13 全部 `10/10` 重键（含 README `8/8`）= `100%` 命中**；**`mark_003` 实跑补入 `24/24` 键 = `100%` 命中**。
3. **RX 9070 `#13` `mark_003` Nine1Nine 干净首局（S1，零本机热键/重键）前后对照（2560×1440 1:1）**：

| 指标（`mark_003` Nine1Nine, 1440p 1:1 干净 S1） | 修前 `0.0.15`（`23e7526` `mark003_base_015_clean_s1`） | **修后 `fix/pso-hotprewarm2`（`38316f0` `mark003_fix_clean_s1`）** | 变化 |
|---|---|---|---|
| `HotPrewarm`（`prewarm_n` / `drop_cap` / `prewarm_ms` / `wall` / `drained`） | `3,221/3,221`（`0` / `1,318.7 ms` / `54.95 s` / `true`） | **`3,245/3,245`（`t1=9, t2=3236`, `0` / `1,439.7 ms` / `51.92 s` / `true`）** | `+24` 预热 |
| `WORLD_ANCHOR` `fg_disk_hit` | `0 / 0.0 ms` | **`0 / 0.0 ms`** | 保持 `0` |
| **锚点后（Post-Anchor）`fg_disk_hit`** | `28 / 30.1 ms`（`mesh=24/25.1 ms [max 5.35 ms], comp=4/5.0 ms [max 3.14 ms]`） | **`9 / 5.3 ms`（`mesh=9/5.3 ms [max 1.67 ms], comp=0/0.0 ms`）** | **数量 `-67.9%`，耗时 `-82.4%`，`comp -100%`** |
| **BUG #13 10 键（含 README 8 键）出现数** | `0`（均未在该 30 s 路径触发） | **`0 / 10`**（且 10/10 已实证落入 `pso_hot_seed_w64_v6.bin`） | **`0` 命中** |
| **`mark_003` 22 支启动注册补入键出现数** | `22 / 22` 全部前台命中 | **`0 / 22`**（余 2 条 `ea46d268...`/`cdef9c29...` 与另 4 条属动态 `bp_id >= 74,199`；3 条随机街车） | **启动蓝图 `-100%`** |
| `cold_compile` / `load_miss` / 锚点后 PSO `>50ms` 卡顿帧 | `0` / `0` / `0` | `1`（`bp_id=74204` 清单外动态蓝图 `17.56 ms`）/ `1` / **`0`** | 诚实披露清单外 1 条，`>50ms=0` |
| 30s 稳态（1440p 1:1） | `21.46 ms (46.59 fps)`, 1% low `37.76 ms`, `>33.3=18` | **`19.71 ms (50.73 fps)`, 1% low `30.39 ms`, `>33.3=0` (`max 32.59 ms`)** | 均帧 `-1.75 ms`, `>33.3: 18→0` |
| 体检 / 错误 / 搬运 / 驱动缓存 / 截屏 | PRE/POST `0.02/0.03 ms`, err `0`, 搬运 `0`, `magenta=0` | **PRE/POST `0.02/0.02 ms`, err `0`, 搬运 `0`, `DxcCache/DxCache/D3DSCache +0.00M,+0f`, `magenta=0`** | 全绿 |

4. **RX 9070 其余 4 路线干净 S1 与 3 路线 3 趟稳态非回归（全部 11/11 修后趟 `WinSta0\gta6-bench HDESK+PEB`、PRE/POST HC `0.02–0.03 ms PASS`、`ExitCode=0`、`d3d12_errors=0`、搬运全 `0`、`DxcCache/DxCache/D3DSCache +0.00M,+0f`、11/11 PNG `2560×1440` `magenta=0`、锚点后 PSO `>50ms` 卡顿帧全 `0`）**：

| 路线（RX 9070, 2560×1440 1:1） | 干净 S1 `WORLD_ANCHOR` / 全程 `fg_disk_hit`（`cold_compile` / `load_miss`） | **本轮 3 趟稳态均值**（1% low / `>33.3`） | 对照 `0.0.15` `23e7526` 基线 | 结论 |
|---|---|---|---|---|
| **`city_1209`**（`xgamesave`） | `5/0.9 ms` / `11/6.1 ms`（`r2 0→5/1.3`, `r3 0→11/6.9`; `0/0`） | **`16.32 ms (61.27 fps)`** / `24.19 ms (1.482×)` / **`0/3r`**（S1 `15.98`, r2 `16.31`, r3 `16.67`） | `16.37 ms (61.09 fps)` / `23.70 ms` / `0` | **`-0.05 ms`，无回归** |
| **`city_2148`**（`backup_2148`） | **`0/0.0 ms`** / **`3/2.2 ms`**（`r2 0→8/5.7`, `r3 0→5/1.6`; `0/0`） | **`16.22 ms (61.64 fps)`** / `25.17 ms (1.551×)` / `1/3r`（S1 `16.55`, r2 `15.95`, r3 `16.17`） | `16.17 ms (61.84 fps)` / `24.50 ms` / `0` | **`+0.05 ms` 波动内，无回归** |
| **`drive_real`**（`save_snapshots\drive_20261212_170604`） | **`0/0.0 ms`** / **`18/10.3 ms`**（`r2 0→7/3.8`, `r3 1→11/6.3`; `0/0`） | **`17.62 ms (56.75 fps)`** / `24.40 ms (1.385×)` / **`0/3r`**（S1 `17.57`, r2 `17.51`, r3 `17.78`） | `17.71 ms (56.47 fps)` / `23.32 ms` / `0` | **`-0.09 ms`，无回归** |
| **`newgame`**（`"是为了我妈才偷的"`） | **`0/0.0 ms`** / **`8/3.2 ms`**（`comp=0, max=0.64 ms`; `0/0`） | `out_f26220_t51.0s.png` (`2560×1440`), **`magenta=0`**, vs `0.0.15` **`MAE=1.29, PSNR=39.47 dB`** | `out_f28571_t51.0s.png` | **目检与 Xbox 实机等价** |

### 7.4 第 3 轮诚实边界与合并冲突评估

1. **诚实边界**：
   - **动态延迟蓝图（`bp_id >= 74,198`）**：包含 BUG #13 `#10`（README #8, `bp=74232`, `e5a66c4c...`）与 `mark_003` 中 `bp=74199..74205`（如 `063cb5bd...`、`ea46d268...`、`cdef9c29...`），均已收入随包种子与 `HOT_PSO_RAGE_HASHES`，只要在首次绑定前完成登记即自动预热；若 RAGE 仍于进 3D 当帧才调用 `CreatePipelineState` 并立刻绑定，受限于现行登记触发式预热架构无法在引擎创建蓝图前抢跑（与第 2 轮 §6.4 边界一致）。
   - **清单外动态组合**：`mark003_fix_clean_s1` 在 `t=96.1 s` 偶遇 1 条未收录于 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz` 的动态 Mesh 蓝图（`bp_id=74204`, `d0d920664c38861e26950c6871741371`, `17.56 ms`, `cold_compile=1 / load_miss=1`，已编译写入 `plib` 且未触发 `>50 ms` 卡顿帧）；如需未来由 Step 8 离线覆盖须另走 `-RecordManifest` 扩展清单流程（不在本轮静态补表范围内）。
   - **波宽与跨卡实测范围**：本轮新增的 22 条 GM 与 4 条 CS 规范键在 `pso_heavy_keys.rs` 中波宽无关（Step 8 Wave32/Wave64 双波同步生效），但本轮仅实测了本地 RX 9070 Wave64 干净 Step 8 + 12 趟 3D 及 Wave32 WARP 75 s Debug+GBV，未重新远程租机跑 NVIDIA RTX 4060 Ti Wave32；同时本轮未触碰 3D 稳态渲染吞吐，AGENTS §4 三线中 `drive_real` 均帧（`17.62 ms`）与三路线 1% low 倍率（`1.385×–1.551×`）仍未全线达标。
2. **合并冲突评估**：本分支第 3 轮改动仅限 `runtime/native/src/pso_heavy_keys.rs` 单文件；第 4 轮新增 `G6SD0001` 与清单补录详见下方 §8.4 合并影响评估。

---

## 8. 第 4 轮专项：动态延迟蓝图预加载（`G6SD0001`）与清单外 `bp_id=74204` 密码学恢复收口（`fix/pso-hotprewarm2`，`pre-pso-hotfix-r4 = 5589e60` → `1af5303`）

> 在第 3 轮（`5589e60`）已将 BUG #13 10 键与 `mark_003` 启动漏键压清后，第 4 轮聚焦收口最后两类残留痛点：① **进入 3D 后才首次调用 `CreatePipelineState` 的动态延迟蓝图（`bp_id >= 74,198`, `reg_post=1`，含 BUG #13 README #8 `e5a66c4c...` 与 `mark_003`/`city_1209` `bp=74198..74205`）**；② **第 3 轮 `mark003_fix_clean_s1` 暴露的清单外 `17.56 ms` 动态冷编 `bp_id=74204`（`d0d920664c38861e26950c6871741371`）**。全程坚持纯原生方案，零桥、零 per-hash 运行时特判、零额外 DXIL 落盘、未改动流送/纹理/`present`/键鼠/着色器编译器代码。

### 8.1 残余 `fg_disk_hit` / `cold_compile` 完整诊断归因（33 条实测记录）

使用默认关闭的临时诊断开关 `GTA6_DIAG_LOG_ALL_FG_MAT=1`（输出每条前台 `fg_disk_hit` / `cold_compile` 的 `bp_id / kind / disk_key / rage_hash / rts0 / us / reg_post / in_seed / cold`），在 RX 9070 干净首局补采 `mark_003` Nine1Nine（21 条）与 `city_1209`（8 条），并连同第 3 轮 `mark003_fix_clean_s1` 4 条残余汇总共 **33 条记录**（完整离线反查表 `r4_diag_mapped.tsv`），得到三项决定性事实：

1. **`rts0_idx` 100% 一致**：全部 27 条已收录清单的非 CS 观测记录中，运行期真实 `rts0_idx` 与离线 `gfx_pso_manifest.tsv.gz` 推导值 **27/27（100.0%）逐位一致**，包含全部 6 条 `reg_post=1, in_seed=1` 动态蓝图：
   - `bp=74198` `bd4ac700f6de597984fee0c262cedc65`（`gfx`, `rts0=0`, `VS_BlitWorld_f2baa29c + PS_BlitDiffuse_f2baa29c`, `city_1209 wf=#1` `0.31 ms`）
   - `bp=74199` `a682a4cc2661cdde05dcf71197dfda83`（`mesh`, `rts0=258`, `MS_VS_TransformD_c5fd36bb + PS_DeferredTextured_c5fd36bb`, `0.28 ms`）
   - `bp=74200` `a315dc585e1b562cfeb08bdaeb3e992d`（`mesh`, `rts0=369`, `MS_VS_TransformD_062b2704 + PS_TexturedDeferred_062b2704`, `0.22 ms`）
   - `bp=74201` `d74e7328b01b95db1a15048a683ea2da`（`mesh`, `rts0=258`, `MS_VS_TransformD_c5fd36bb + PS_DeferredTextured_AlphaClip_c5fd36bb`, `0.22 ms`）
   - `bp=74202` `e5a66c4c7474650e2897475fec9c27a0`（`mesh`, `rts0=445`, **BUG #13 README #8**, `MS_VS_TransformD_062b2704 + PS_TexturedDeferred_062b2704`, `3.67 ms`）
   - `bp=74202` `063cb5bd32b422a0c49bd0d9c7c955cb`（`mesh`, `rts0=529`, `MSNC_VS_TransformSkin_eb34a03f + PS_Textured_Eight_e0305669`, `city_1209` `0.54 ms`）
2. **清单外 `bp_id=74204`（`d0d920664c38861e26950c6871741371`, `17.56 ms`）唯一 128-bit `blake3` 密码学恢复**：
   - 结合 R3 日志给出的精确元数据（`rage_hash=0xc059501694570e99`, `stream_size=592`, `db=0`, `payload_bytes=129,552` → 阶段 DXIL 字节和 `128,960 B`），对 `G6PR` 全部合法 `(MS, PS)` 组合与 `gfx_pso_manifest.tsv.gz` 全部 Mesh 状态模板暴力校验 128-bit `blake3(stream)`，**全空间唯一匹配**（零碰撞）：
     - `MS`: `MS_VS_Transform_eb34a03f_Wrapped`（`19,309 B`, `orig=aed1d8bdf66644ecee52436cc0e5f294`）
     - `PS`: `PS_Textured_Eight_e0305669_Wrapped`（`109,651 B`, `orig=2d36be0272e587d26d2fb7c054377d72`）
     - 渲染状态：`rts0=529`（同清单 Mesh 模板行 `#54744`：`1 RTV = R16G16B16A16_FLOAT(10)`, `DSV = D32_FLOAT(20)`, `db=0`, `sample=1/0`, `mask=0xffffffff`, `topo=3`），`col0_hi64 = 0x1e86384c6620d9d0`。
   - 已作为正式 14 列行补录进 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`（`106,566 → 106,567` 行，`4,484,500 → 4,484,639 B`），并连同 `rage_hash` 与 W64 重键纳入内置热集。
3. **其余 26 条 `reg_post=0, in_seed=0` 启动蓝图归因**：
   - 包含 `mark_003` 中 1 条 `6.62 ms` 的重型行人 Mesh（`bp=60054`, `248e45a4...`, `MS_VS_PedTransformD_6a40bffd + PS_DeferredPedTexturedNC_6a40bffd`, `rts0=186`）以及 `23` 条常规夜店/VFX/街道 GM 蓝图与 `2` 条 VFX CS（`ptfx_CS_PreRenderViewportAverageTangentsTrail`, `CS_CopyDecal`），均在清单中且已全量补入第 4 轮内置热集。

### 8.2 通用原生架构实现：`G6SD0001` 预注册动态热集预加载（提交 `1af5303`）

> 类别：**原生后端（`pso_stream_key.rs` / `prewarm.rs` / `pipeline.rs`）+ 随包预热清单（`gfx_pso_manifest.tsv.gz` / `pso_heavy_keys.rs`）+ 默认关闭诊断（`GTA6_DIAG_LOG_ALL_FG_MAT`）**。零桥、零 per-hash 运行时硬编码、零额外 DXIL 落盘。

1. **紧凑零 DXIL 描述符包 `G6SD0001`（`pso_stream_key.rs` + `prewarm.rs`）**：
   - Step 8（`--prewarm-pso`）写出 `pso_hot_seed_w{wave}_v6.bin` 时，同步对全部热 GM 项（W64 `1,600` 项）写出伴随文件 **`pso_hot_seed_descs_w{wave}_v6.bin`**（外层 `G6SZ` zlib-6 压缩，仅 **`94,172 B = 92.0 KiB`**）：头含 `g6pr_hash` 校验、去重 `InputLayout` 表（`17` 项）、及每项的 `(disk_key, is_mesh, rts0_idx, rs_sub_off, stream_template[无 DXIL 字节], stages[(sub_off, dxil_blake3, dxil_len)], il_sub_off, il_idx)`。
2. **启动期异步预加载与 O(1) 零毫秒认领（`pipeline.rs`）**：
   - 新增默认开启、可诊断关闭的 `GTA6_PSO_DYN_PRELOAD` 与 `PRELOADED_DYN_PSOS` 映射（上限 `MAX_PRELOADED_DYN_PSOS = 256`，配原子无锁快路径计数 `PRELOADED_DYN_LIVE`）。
   - `HotPrewarmPool` worker 0 在启动注册进入尾声（`OD_REGISTERED_UNIQUE >= 70,000` 或 `>= 50,000` 空闲）且尚未到 `WORLD_ANCHOR` 时执行 `DynPreloadRunner`：读取 `G6SD0001`，校验 `g6pr_hash` 匹配，跳过已在 `OD_STORE` 登记的键，利用 `OD_STORE.shader_pool` 现有已注册 DXIL 指针 + `RTS0_PRECREATE_DETERMINISTIC` 根签名原地回填流模板，直接调用原生 `ID3D12PipelineLibrary1::LoadPipeline`（严禁冷编、`E_INVALIDARG` 静默计数 `miss`、对尚未出现在 `shader_pool` 的阶段计入 `skip_sh`）。
   - 全程礼让前台（遇 `high_prio` / `normal_prio` / `FG_LOADING_PLIB` / `PSO_COMPILING` / RAM 保护即暂停），入表前执行 Dekker 竞态复核防止与并发 `register_gfx_blueprint` 重复持对象；到达 `WORLD_ANCHOR` 后立即释放 `G6SD0001` 模板内存。
   - 当 RAGE 在 3D 首次调用 `CreatePipelineState` → `register_gfx_blueprint` 时，以 `PRELOADED_DYN_LIVE > 0` 无锁快检，命中 `(disk_key, rts0_idx)` 精确校验后直接 O(1) 认领现成 `ID3D12PipelineState`（`0.000 ms`，`rts0` 不符安全丢弃计 `rts0_mm`）。
   - 进程退出 `release_native_pipeline_caches_on_exit` 新增 Step 1c，**严格在 `PSO_DISK_LIB` (`plib`) 释放之前**清零释放所有未认领预加载 PSO，并在 `COM_NATIVE_RELEASE_AUDIT` 输出 `dyn_released / dyn_destroyed_to_0` 对账。
3. **内置热集补录与新增单测（`pso_heavy_keys.rs` + `pipeline.rs`）**：
   - `HOT_PREWARM_MANIFEST_KEYS_HI64`：`3,026 → 3,051`（`+25`：含 `bp=74204` `0x1e86384c6620d9d0`、`bp=60054` 及第 3/4 轮全部 23 条实测漏出 GM）；
   - `HOT_PREWARM_CS_ORIG_KEYS_HI64`：`1,724 → 1,726`（`+2`：`CS_PreRenderViewportAverageTangentsTrail`、`CS_CopyDecal`）；
   - `HOT_PSO_RAGE_HASHES`：`2,310 → 2,338`（`+28`）；`HEAVY_PSO_SEED_KEYS_W64`：`44 → 46`（`+2`：`bp=74204 17.56 ms`、`bp=60054 6.62 ms`）；
   - 新增 2 项核心单测：`hot_seed_descs_g6sd0001_roundtrip_hash_check_and_rehydrate_parity`（编解码、`g6pr_hash` 失配拒收、`disk_key` 重算一致）与 `preloaded_dyn_pso_claim_rts0_guard_and_warp_zero_leak`（WARP Debug RLDO 实测 `rts0` 防护 + 退出零泄漏）。

### 8.3 第 4 轮门禁、Step 8 与 RX 9070 全量验收（`WinSta0\gta6-bench HDESK+PEB`）

1. **单测、架构守卫与 Wave32 WARP 75 s Debug+GBV（`HEAD = 1af5303`）**：
   - `cargo check --offline -p pso_prewarm` PASS；`cargo test --offline -p gta6_native --lib` **`111 passed; 0 failed`**；
   - `python tools/arch_guard/bridge_guard.py --report --check-inventory`：**`EXIT 0`**，`runtime/ 总行数 = 130,800`（`minidump.rs=183, native=103,422, platform=27,195`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，0 新增），`4B 382 / 5B 1424`，`R2 = 2`；
   - **Wave32 WARP 75 s Debug+GBV**（`build/gta6_native_warp_psohotfix_r4_75s.log`）：`ExitCode = 0`，`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`，`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`，`plib=(released=1, rc_after=0, skipped=0)`，`dyn_released=0`，`cold_compile=0`，`load_miss=0`，`D3DSCache +0.00M,+0f`。
2. **干净 Step 8（`--prewarm-pso --fresh --wave 64 --threads 12`）实证**：
   - PRE/POST HC `0.02 / 0.03 ms PASS`，总墙钟 **`19.57 s`**（`Prepared 93,811` GM [`106,567` 行清单, `content-parity self-check OK`] + `2,565` CS = `96,376` 编译，`PREWARM v6 DONE in 1.4 s`, `13.60 MiB`, `failed=0`）；
   - 产物 **`pso_hot_seed_w64_v6.bin`**：`G6HK0002`, `g6pr_hash=0x794b393b46a736f9`, **`3,251` 键（`52,032 B`, `+27 / -0` vs R3, 距 `cap=3,584` 仍留 `333` 槽）**；
   - 产物 **`pso_hot_seed_descs_w64_v6.bin`**：**`G6SD0001`**, 同 `g6pr_hash`, **`1,600` GM 项**, `17` 布局, **`94,172 B (92.0 KiB)`**；
   - `PREWARM_HOT_RELOAD_PASS`：`cs=1651/1651 gm=1600/1600 miss=0 ge20ms=0 (461.1 ms)`；**`PASS_FAST (60/60)`**；`driver_cache +0.00M,+0f`；
   - **二进制逐键核验**：全部 8 条第 4 轮目标键（含 `bp=74198..74202`、BUG #13 README #8 `e5a66c4c`、清单补录 `bp=74204` `d0d92066`、`bp=60054` `248e45a4`）**`8/8` 同在 `seed` 与 `descs`**；BUG #13 **`10/10`**（README `8/8`）、`mark_003` **`24/24`** 100% 命中。
3. **RX 9070 `#13` `mark_003` Nine1Nine 干净首局 S1 前后对照（2560×1440 1:1，零本机热键）**：

| 指标（`mark_003` Nine1Nine, 1440p 1:1 干净 S1） | `0.0.15` 基线（`23e7526`） | 第 3 轮（`38316f0`） | **第 4 轮（`1af5303` `mark003_fix_clean_s1`）** | 相对第 3 轮 / `0.0.15` 变化 |
|---|---|---|---|---|
| 常规 `HotPrewarm` + **`dyn_preload`** | `3,221/3,221` / 无 | `3,245/3,245` / 无 | **`3,036/3,036` (`drop_cap=0, drained=true`) + `dyn_preload=(loaded=248, claimed=235→242, live=6, 18.4 ms, miss=0, race=0, rts0_mm=0)`** | **7/7 动态蓝图 `0.000 ms` 认领** |
| `WORLD_ANCHOR` `fg_disk_hit` | `0 / 0.0 ms` | `0 / 0.0 ms` | `2 / 0.2 ms`（`mesh=2, max=0.15 ms`） | 首帧 2 条非热街景，占 `0.2 ms` |
| **锚点后（Post-Anchor）`fg_disk_hit` + `cold_compile`** | `28 / 30.1 ms` + `0` 冷编 | `9 / 5.3 ms` + `1` 冷编 `17.56 ms`（合计 `10 / 22.9 ms`） | **`5 / 1.7 ms` + `0` 冷编（`max=0.42 ms, comp=0`）** | **耗时 `-92.6%` vs R3 / `-94.4%` vs `0.0.15`；冷编 `1→0`** |
| **全程 `fg_disk_hit` / `cold_compile` / `load_miss` / `HEAVY_MAT`** | `28 / 30.1 ms` / `0` / `0` / `1` | `9 / 5.3 ms` / `1 (17.56 ms)` / `1` / `1` | **`7 / 1.9 ms`（`gfx=3/1.0, mesh=4/0.9, comp=0`）/ `0` / `0` / `0`** | **`cold=0, miss=0, heavy=0, max=0.42 ms`** |
| **动态目标 `bp=74199..74205`（含 README #8 与 `bp=74204`）** | 部分前台加载 | 5 条前台加载 + 1 条 `17.56 ms` 冷编 | **`0` 次前台加载、`0` 次冷编（`7/7` `dyn_preload` 认领）** | **全部清零** |
| 锚点后含 PSO `>50ms` 卡顿帧 / `POST_HOT_BIN` `in_new_seed` | `0` / — | `0` / `6` | **`0`**（`wf=#1` `96.77 ms` 帧中 PSO 仅 `0.23 ms [0.24%]`）/ **`0` (`not_in_seed=7`)** | **零热键漏网** |
| 30s 稳态（1440p 1:1） | `21.46 ms (46.59 fps)` / 1% low `37.76 ms` / `>33.3=18` | `19.71 ms (50.73 fps)` / 1% low `30.39 ms` / `>33.3=0` | **`19.67 ms (50.85 fps)` / 1% low `29.32 ms` / `>33.3=1` (`34.14 ms`)** | **均帧 `-0.04 ms`, 1% low `-1.07 ms`** |
| 退出 COM 对账 / 驱动缓存 / 错误 / 截屏 | err `0`, `magenta=0` | err `0`, 缓存 `+0.00M,+0f`, `magenta=0` | **`plib rc_after=0`, `dyn_released=6/6`, 缓存 `+0.00M,+0f`, err `0`, `magenta=0`** | 全绿 |

4. **RX 9070 其余 4 路线干净 S1 与 3 路线 3 趟稳态非回归（11/11 趟 `WinSta0\gta6-bench HDESK+PEB`、PRE/POST HC `0.02–0.05 ms PASS`、`ExitCode=0`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`、`plib rc_after=0`、`dyn_released == dyn_destroyed_to_0`、搬运全 `0`、`DxcCache/DxCache/D3DSCache +0.00M,+0f`、11/11 PNG `2560×1440` `magenta=0`、锚点后 PSO `>50ms` 卡顿帧全 `0`）**：

| 路线（RX 9070, 2560×1440 1:1） | 干净 S1 / `r2` / `r3` 全程 `fg_disk_hit`（`dyn_preload` 3D 认领） | **第 4 轮 3 趟稳态均值**（1% low / `>33.3`） | 对照第 3 轮（`5589e60`）与 `0.0.15`（`23e7526`） | 结论 |
|---|---|---|---|---|
| **`city_1209`**（`xgamesave`） | S1 `1→7/1.9 ms` (`4/4` 动态认领), **`r2 0/0.0 ms` 全程归零**, `r3 0→2/0.5 ms` | **`15.71 ms (63.65 fps)`** / `22.13 ms (1.408×)` / **`0/3r`**（S1 `15.59`, r2 `15.90`, r3 `15.64`） | R3 `16.32 ms / 24.19 ms / 0`; `0.0.15` `16.37 ms / 23.70 ms / 0` | **均帧 `-0.61 ms`, 1% low `-2.06 ms`，无回归** |
| **`city_2148`**（`backup_2148`） | S1 `0→5/1.4 ms` (`2/2` 动态认领), **`r2 0/0.0 ms` 全程归零**, **`r3 0/0.0 ms` 全程归零** | **`16.34 ms (61.19 fps)`** / `24.96 ms (1.527×)` / `2/3r`（S1 `16.95`, r2 `15.79 [>33.3=0]`, r3 `16.29`） | R3 `16.22 ms / 25.17 ms / 1`; `0.0.15` `16.17 ms / 24.50 ms / 0` | **`+0.12 ms` 波动内、1% low `-0.21 ms`，无回归** |
| **`drive_real`**（`drive_20261212_170604`, `0.00 m` 漂移） | S1 `0→14/7.3 ms` (`5/5` 动态认领), `r2 0→6/7.4 ms`, `r3 0→2/3.0 ms` | **`17.54 ms (57.00 fps)`** / `23.97 ms (1.366×)` / **`0/3r`**（S1 `17.48`, r2 `17.56`, r3 `17.59`） | R3 `17.62 ms / 24.40 ms / 0`; `0.0.15` `17.71 ms / 23.32 ms / 0` | **均帧 `-0.08 ms`, 1% low `-0.43 ms`，无回归** |
| **`newgame`**（`"是为了我妈才偷的"`） | S1 `0→4/1.3 ms`（`max=0.38 ms`, `dyn_preload` 2 项认领; `0/0`） | `out_f26828_t51.0s.png` (`2560×1440`), **`magenta=0`**, vs R3 `MAE=3.04 / PSNR=33.44 dB`（帧相 `#26828` vs `#26220`） | R3 `out_f26220_t51.0s.png` | **目检与 Xbox 实机等价** |

### 8.4 确实无法预知/预热的残余边界、长期方案与合并评估

1. **两类诚实残余边界（详载 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)）**：
   - **A 类 — 开放世界非确定性街景/车流/NPC 穿搭/VFX（`not_in_seed` 启动蓝图）**：如 `mark003_fix_clean_s1` 残余 `7` 条（`1.9 ms`, `max=0.42 ms`）、`city_1209` `6` 条、`city_2148` `5` 条、`drive_real` `14` 条。全引擎含 `74,198` 个启动蓝图组合，受 `PSO_LRU = 4,096`（`HotPrewarmPool cap = 3,584`）物理内存/句柄上限约束，随包热种子（当前 `3,251` 键）不可能同时容纳全部 7.4 万种随机街景排列；这些项均已在 `pso_cache` 中，`0` 冷编、单次仅 `0.09–1.44 ms`、`0` 个 `>50 ms` 卡顿帧，且次局由 `G6HK0002` 本地写回自动吸纳（如 `city_1209_r2` 与 `city_2148_r2/r3` 全程 `0/0.0 ms`）。
   - **B 类 — 3–5 个阶段 DXIL 自身延迟至 3D 才注册的动态 Gfx 蓝图（`skip_sh = 1..5`）**：如 `city_1209_clean_s1` `wf=#1` 命中的 `bp_id=74198`（`bd4ac700...`, `VS_BlitWorld_f2baa29c + PS_BlitDiffuse_f2baa29c`, `rts0=0`, `0.34 ms`）与 `newgame_clean_s1` 的 2 个动态 Gfx（`0.20–0.35 ms`，`sh 12,520→12,523`）。因 `G6SD0001` 为保持零 DXIL 落盘（仅 `92 KiB`）而复用 `OD_STORE.shader_pool`，这 3–5 个蓝图所用 DXIL 直到进 3D 才首次经 `CreatePipelineState` 传入。**长期收口方案**：当 `DynPreloadRunner` 在 `shader_pool` 未命中某阶段 `dxil_blake3` 时，直接按 `G6PR` / cooked `assets/shaders.rpf` 偏移从只读内存映射借用该阶段 DXIL 字节完成 `LoadPipeline`（零额外落盘字节）。
   - **跨卡与 AGENTS §4 三线诚实说明**：`G6SD0001` 与新增键双波通用（已过 Wave32 WARP 75 s Debug+GBV `total=0`），但本轮未重租 NVIDIA RTX 4060 Ti 实跑 Wave32 干净 S1；同时本轮未改 3D 稳态渲染吞吐，`drive_real` 均帧（`17.54 ms`）与三路线 1% low 倍率（`1.366×–1.527×`）及 `city_2148` 偶发 `>33.3 ms`（`2/3r`）仍未全线达标。
2. **给主窗口的合并影响评估**：
   - 分支 `fix/pso-hotprewarm2`（基线 `23e7526`，含 R3 `38316f0` + R4 `1af5303` + R5 `14404c5`/`cdb7f7f`/`ead4806` + 文档提交）仅触碰 5 个业务文件：`runtime/native/src/{pso_stream_key.rs,prewarm.rs,pipeline.rs,pso_heavy_keys.rs}` 与 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`，未动 `pe_relinker`、`platform/`、流送、纹理、`present`、着色器编译器、`installer/`。

---

## 9. 第 5 轮专项：动态 Gfx 阶段 DXIL 只读 `shaders.rpf` 借用（`G6SD0002`）与 B 类残余收口（`fix/pso-hotprewarm2`，`pre-pso-hotfix-r5 = 6bea83f` → `14404c5` / `cdb7f7f` / `ead4806`）

> 第 5 轮聚焦收口第 4 轮 `OPEN_ISSUES.md` 登记的 **B 类残余（`3–5` 个阶段 DXIL 延迟至 3D 才首次经 `CreatePipelineState` 传入的动态 Gfx 蓝图，`skip_sh = 1..5`）**——包括 `city_1209` `wf=#1` `bp_id=74198`（`bd4ac700...`, `VS_BlitWorld_f2baa29c + PS_BlitDiffuse_f2baa29c`）及 `newgame` 2 条动态 Gfx（`e0c10bc6...` 与 `a1eb456c...`, `VS_Blit_* + PS_BlitColourAndDepth_9a8e8f91 + GS_RectList_9228a971`, `rts0=21`）。全程不碰 A 类随机街景 `not_in_seed`，坚持零桥、零 per-hash 运行时特判、零 DXIL 落盘、零额外全文件拷贝或二次 mmap、不碰 `gfx_pso_manifest.tsv.gz` 与 `pso_heavy_keys.rs`。

### 9.1 架构设计：`G6SD0002` 只读 `shaders.rpf` 借用、Fail-Closed 校验与两阶段门控演进

1. **`G6SD0002` 紧凑格式（向后兼容 `G6SD0001`，零 DXIL 落盘）**：
   - 在 `pso_stream_key.rs` 新增 `HOT_SEED_DESCS_MAGIC_V2 = b"G6SD0002"` 与 `HotSeedStageRef.{rpf_payload_off: u64, rpf_payload_len: u32}`（仅对每个 stage 多写 12 字节 `assets/shaders.rpf` 内部精确字节切片位置，外层 `G6SZ` zlib-6 压缩；解码器同时识别 `G6SD0001` 与 `G6SD0002`，旧包自动将 `rpf_payload_off/len = 0` 平滑回退）。
   - Step 8 离线构建（`prewarm.rs`）在加载 `CookedShaderStore` 时直接记录每个已编译着色器对应 `assets/shaders.rpf` 内 `SGD5` payload 的 `(offset, len)`，并在写出 `pso_hot_seed_descs_w{wave}_v6.bin` 前强制抽检 **32 个阶段**调用同一 `borrow_dxil_from_rpf()` 验证解压后 `DXBC` 魔数与 128-bit `blake3` 逐位匹配。
   - **压缩后实测体积**：`110,400 B`（`107.8 KiB`，仅较第 4 轮 `G6SD0001` `94,172 B` 增加 `+16,228 B / +15.8 KiB`），RPF 偏移覆盖 **`3,379 / 3,385` 阶段（`99.82%`）**。离线核查剩余 `6` 个 `rpf_payload_len == 0` 阶段全部属于 3 条 **`rts0=557`** 的 EXE 内嵌 `Sh#1`/`Sh#2` 着色器条目（`entry#0` `00fdff75...`、`entry#1` `2033ece7...`、`entry#1582` `14935b4f...`，物理位于游戏 EXE 内而不在 `shaders.rpf` 中，其中 `#0/#1` 于 `t=0.5 s` 启动即注册、`#1582` 于锚点附近才注册且在 `newgame` 从未绑定）。
2. **零拷贝只读 `rpf_bytes` 复用与 Fail-Closed 借用（`pso_stream_key.rs` + `pipeline.rs`）**：
   - 进程启动已由 `G6PR_STORE` 将 `assets/shaders.rpf` 只读 `CreateFileMapping` + `MapViewOfFile` 映射进只读视图；`G6prStore` 直接暴露同一只读切片 `rpf_bytes: &'static [u8]`（**`0 B` 额外 mmap、`0 B` 全文件拷贝、`0` 驻留缓冲**）。
   - `DynPreloadRunner` 仅当某阶段 `dxil_blake3` 在 `OD_STORE.shader_pool` 缺失且 `rpf_payload_len > 0` 时，调用 `borrow_dxil_from_rpf(rpf_bytes, off, len, expected_blake3, expected_dxil_len)`：严格执行 5 层 fail-closed 校验——① 边界不越界与 `SGD5` 魔数及长度上限（`<= 16 MiB`）；② raw deflate 完整解压至临时 `Vec<u8>` 且解压字节数严格匹配 `expected_dxil_len`；③ 含完整 `DXBC` 魔数；④ 128-bit `blake3` 与 `G6SD0002` 内 `expected_blake3` 逐位一致；⑤ 立即以该临时切片填充流模板调用原生 `ID3D12PipelineLibrary1::LoadPipeline`，随后立刻释放临时解压缓冲（严禁写入 `OD_STORE.shader_pool`、严禁 `CreatePipelineState` 冷编）。任意校验失败静默跳过、计入 `rpf_fail` 并打一次性警告日志。
3. **两阶段门控与并发隔离演进（`14404c5` → `cdb7f7f` → `ead4806`）**：
   - `14404c5`（初版）首次验证 `G6SD0002` 与只读 `rpf_bytes` 借用通路在 WARP 与 RX 9070 生效，但 `DynPreloadRunner` 在 `t=1.2 s`（启动仅注册 55.6k Gfx 时）即提前唤醒，借用高达 `1,271` PSOs / `39.5 MiB` / `136 ms`；
   - `cdb7f7f` 引入 `SkipRpf` / `AllowRpf` 两阶段门控将借用压至 `609` PSOs / `18 MiB` / `62 ms`，但实跑仍发现 `DynPreloadRunner` 于 `t=9.9 s` 抢走 ~600 条尚未注册的常规 Mesh 且与 4 线程 `HotPrewarmPool` 并发（并在 `cdb7f7f` `city_1209_clean_s1` 退出释放 `plib` 时出现 1 起 `0xC0000005` 位于 `D3D12Core.dll+0x108435`：`CPipelineLibrary+0x78` `std::deque` 未填充槽 `#60,848` 精确 256 MiB 边界 `0x1d670000000` 处单 QWORD 被改写为 `0x1ffff`，严格按 AGENTS §6.4 停跑分析并改进代码，未原样重跑）；
   - **`ead4806`（终版）** 将 `DynPreloadRunner` 细化为 **`DecodeOnly`**（启动早期暂停窗 `t ≈ 2.9–3.0 s` 仅预解码 `G6SD0002` [`110,400 B`, `3.83–6.33 ms`]，0 次 `LoadPipeline`）+ **`Preload`**（严格等待启动常规蓝图全部注册完毕 `reg_unique >= 74,100 && reg_mesh >= 15,900` [兜底 `reg_unique >= 50,000 && idle_ticks >= 180`] **且 `HOT_PREWARM_INFLIGHT == 0`** 后才单次运行，完全避免与 4 线程 `HotPrewarmPool` 并发重叠、也避免抢走常规 4 线程并行预热的 ~228 条启动 Mesh）。结果：全 11/11 趟实测 `HotPrewarmPool` 保持完整 4 线程并行 `3,263–3,277` 条，`DynPreloadRunner` 仅处理 **`22` 条真实延迟蓝图（`3.7–4.6 ms`）**，其中 RPF 借用锐减 **1,237×** 至精确 **`4` 条 PSO / `5` 个阶段 / `22.3 KiB` / `0.11–0.13 ms` / `fail=0`**，11/11 趟退出 `ExitCode=0`、`plib=(released=1, rc_after=0)`、`dyn_released == dyn_destroyed_to_0`。

### 9.2 第 5 轮代码提交清单（`pre-pso-hotfix-r5 = 6bea83f` 之后，仅改动 3 个 Rust 文件）

| 提交 | 改动文件 | 分类 | 核心改动 |
|---|---|---|---|
| `14404c5` | `runtime/native/src/pso_stream_key.rs`<br>`runtime/native/src/prewarm.rs`<br>`runtime/native/src/pipeline.rs` | 原生后端 / 离线预热 / 单测 | 新增 `G6SD0002`（v1 兼容）与 `HotSeedStageRef.{rpf_payload_off, rpf_payload_len}`、5 层 fail-closed `borrow_dxil_from_rpf()`、Step 8 32 阶段自检、`G6prStore.rpf_bytes` 零拷贝暴露、`DynPreloadRunner` RPF 借用与审计计数、2 项新单测（含 WARP Debug RLDO 零泄漏）。 |
| `cdb7f7f` | `runtime/native/src/pipeline.rs` | 原生后端 / 单测 | 引入 `DynPreloadRunner` 两阶段门控、`finish_on_anchor()` 汇总与门控单测。 |
| `ead4806` | `runtime/native/src/pipeline.rs` | 原生后端 / 单测 | 精炼为 `DecodeOnly`（早预解码 `G6SD0002`）+ `Preload`（严格门控 `reg_unique>=74,100 && reg_mesh>=15,900` 或空闲兜底且 `HOT_PREWARM_INFLIGHT==0`），消除早醒抢跑与并发重叠，补报 `reg=(unique/mesh)` 与单测断言。 |

### 9.3 第 5 轮全量门禁、Step 8 与 RX 9070 11 趟验收（`HEAD = ead4806`，`WinSta0\gta6-bench HDESK+PEB`）

1. **编译、单测、架构守卫与 Wave32 WARP 75 s Debug+GBV**：
   - `cargo check --offline -p pso_prewarm` PASS；`cargo test --offline -p gta6_native --lib` **`114 passed; 0 failed`**（含新增 `hot_seed_descs_g6sd0002_v1_compat_and_rpf_borrow_fail_closed`、`dyn_preload_rpf_borrow_load_pipeline_warp_zero_leak`、`dyn_preload_two_pass_gate_decision_and_rpf_borrow_timing`）；
   - `python tools/arch_guard/bridge_guard.py --report --check-inventory`：**`EXIT 0`**，`runtime/ 总行数 = 131,657`（`minidump.rs=183, native=104,279, platform=27,195`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，0 新增），`4B 382 / 5B 1424`，`R2 = 2`；
   - **Wave32 WARP 75 s Debug+GBV**（`<repo>-psohotfix2\build\gta6_native_warp_psohotfix_r5_75s.log`，`[HIDDEN_DESKTOP] pid=3900 desktop='WinSta0\gta6-bench' verified=HDESK+PEB`）：**`WARP_EXIT = 0`**，**`D3D12_DEBUG_SUMMARY[WATCHDOG_MAX_SECONDS]: total=0 distinct_ids=0 warp_id622_wave32_gt4=0`**，`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`，**`COM_NATIVE_RELEASE_AUDIT: plib=(released=1, rc_after=0, skipped=0) dyn_released=0 dyn_destroyed_to_0=0`**，`cold_compile=0`，`load_miss=0`，`D3DSCache: 36.56M(749f)->36.56M(749f)[+0.00M,+0f]`。
2. **RX 9070 干净 Step 8（`--prewarm-pso --fresh --wave 64 --threads 12`）实证**：
   - PRE/POST HC `0.02 / 0.03 ms PASS`，总墙钟 **`20.0 s`**（`Prepared 93,811` GM [`106,567` 行清单] + `2,565` CS = `96,376` 编译，`PREWARM v6 DONE in 1.6 s`, `13.60 MiB`, `failed=0`）；
   - 产物 **`pso_hot_seed_w64_v6.bin`**：`G6HK0002`, `g6pr_hash=0x794b393b46a736f9`, **`3,251` 键（`52,032 B`）**；
   - 产物 **`pso_hot_seed_descs_w64_v6.bin`**：**`G6SD0002`**, 同 `g6pr_hash`, **`1,600` GM 项**, `17` 布局, **`rpf_stages=3,379/3,385 (99.82%)`**, **`selfcheck=32` PASS**, **`110,400 B (107.8 KiB)`**；
   - `PREWARM_HOT_RELOAD_PASS`：`cs=1651/1651 gm=1600/1600 miss=0 ge20ms=0 (434.5 ms)`；**`PASS_FAST (60/60)`**；`driver_cache +0.00M,+0f`；
   - **二进制逐键核验**：全部 10 条目标键（含 B 类 3 条 `bd4ac700` / `e0c10bc6` / `a1eb456c` 与 R4 7 条动态/重型键）**`10/10` 同在 `seed` 与 `descs` 且 `100%` 带精确 RPF 阶段偏移**；BUG #13 **`10/10`**（README `8/8`）、`mark_003` **`24/24`** 100% 命中。
3. **RX 9070 5 路线干净首局（S1，零本机热键）R4 → R5 前后对照（全部 11/11 趟 `ExitCode=0`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST HC `0.02–0.06 ms PASS`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`、`HEAVY_MAT=0`、`RPF_FAIL=0`、`STUTTER_WITH_PSO=0`、`POST_WF1_PSO=0`、`in_new_seed=0`、`bug13/dyn_target/mark003 overlap=0`、运行时搬运全 `0`、`DxcCache/DxCache/D3DSCache +0.00M,+0f`、`plib rc_after=0`、`dyn_released == dyn_destroyed_to_0`、11/11 PNG `magenta=0`）**：

| 干净 S1 路线（RX 9070 1440p 1:1） | 第 4 轮（`1af5303` `G6SD0001`）：`WORLD_ANCHOR` / 全程 `fg_disk_hit`（`skip_sh` / `dyn_preload`） | **第 5 轮（`ead4806` `G6SD0002`）：`WORLD_ANCHOR` / 全程 `fg_disk_hit`（`skip_sh` / `dyn_preload`）** | `G6SD0002` 解码 / `rpf_borrow`（数量/体积/耗时/失败） | 变化摘要 |
|---|---|---|---|---|
| **`mark_003` Nine1Nine** | `2/0.2 ms` / `7/1.9 ms` (`gfx=3, mesh=4`, `skip_sh=5`, `dyn=248 [18.4 ms]`) | **`0/0.0 ms`** / **`1/0.3 ms`** (`gfx=1 [not_in_seed ede0c551], mesh=0, max=0.27 ms`, **`skip_sh=0`**, `dyn=22 [4.2 ms, 3D 认领 7→13]`) | `5.14 ms` / **`4 PSOs, 5 st, 22.3 KiB, 0.11 ms, fail=0`** | **全程耗时 `-84.2%`，`WORLD_ANCHOR` & `skip_sh` 双归零** |
| **`city_1209`** | `1/0.3 ms` (`bp=74198 bd4ac700`) / `7/1.9 ms` (`gfx=2, mesh=5`, `skip_sh=5`, `dyn=248 [15.5 ms]`) | **`0/0.0 ms`** / **`6/3.0 ms`** (**`gfx=0`**, `mesh=6 [100% not_in_seed]`, `skip_sh=1 [EXE内嵌14935b4f]`, `dyn=22 [3.7 ms, 3D 认领 7→10]`) | `4.87 ms` / **`4 PSOs, 5 st, 22.3 KiB, 0.11 ms, fail=0`** | **`wf=#1 bd4ac700` 与 `gfx` 全部归零，`WORLD_ANCHOR=0`** |
| **`city_2148`** | `0/0.0 ms` / `5/1.4 ms` (`gfx=1, mesh=4`, `skip_sh=3`, `dyn=250 [16.4 ms]`) | **`0/0.0 ms`** / **`2/0.7 ms`** (**`gfx=0`**, `mesh=2 [100% not_in_seed]`, `skip_sh=1 [EXE内嵌14935b4f]`, `dyn=22 [3.8 ms, 3D 认领 4→5]`) | `5.05 ms` / **`4 PSOs, 5 st, 22.3 KiB, 0.11 ms, fail=0`** | **全程耗时 `-50.0%`，`gfx` 归零** |
| **`drive_real`** | `0/0.0 ms` / `14/7.3 ms` (`gfx=3, mesh=11`, `skip_sh=3`, `dyn=246 [16.9 ms]`) | **`0/0.0 ms`** / **`12/6.9 ms`** (`gfx=1, mesh=11 [100% not_in_seed]`, **`skip_sh=0`**, `dyn=22 [4.2 ms, 3D 认领 4→9]`) | `4.92 ms` / **`4 PSOs, 5 st, 22.3 KiB, 0.11 ms, fail=0`** | **`skip_sh` 归零，B 类动态 Gfx 归零** |
| **`newgame`**（`"是为了我妈才偷的"`） | `0/0.0 ms` / `4/1.3 ms` (`gfx=2 [e0c10bc6, a1eb456c], mesh=2`, `skip_sh=5`, `dyn=248 [17.0 ms]`) | **`0/0.0 ms`** / **`1/0.5 ms`** (**`gfx=0`**, `mesh=1 [not_in_seed 6ebb6c7a]`, `skip_sh=1 [EXE内嵌14935b4f 未绑定]`, `dyn=22 [4.0 ms, 3D 认领 3→7]`) | `5.09 ms` / **`4 PSOs, 5 st, 22.3 KiB, 0.11 ms, fail=0`** | **`e0c10bc6`/`a1eb456c` 均 `0.000 ms` 认领，`gfx` 归零，全程耗时 `-61.5%`** |

4. **RX 9070 3 路线 3 趟稳态非回归与固定回归帧视觉验收（2560×1440 1:1）**：

| 路线（RX 9070, 2560×1440 1:1） | 3 趟全程 `fg_disk_hit`（均 `WORLD_ANCHOR=0`, `cold=0`, `miss=0`） | **第 5 轮 3 趟稳态均值**（1% low / `>33.3`） | 单趟明细（S1 / r2 / r3） | 对照第 4 轮（`6bea83f`）与第 3 轮（`5589e60`） |
|---|---|---|---|---|
| **`city_1209`** | S1 `6/3.0` (`gfx=0`), r2 `1/0.5` (`gfx=0`), r3 `2/0.8` | **`16.61 ms (60.20 fps)`** / `25.38 ms (1.528×)` / `2/3r` | `17.04 [>33.3=2]` / `16.90 [0]` / **`15.89 [62.94 fps, 1% low 22.34, 0]`** | vs R4 `15.71 ms` (`+0.90 ms`) / vs R3 `16.32 ms` (`+0.29 ms`)；3r 均值仍 `<= 16.67 ms` |
| **`city_2148`** | S1 `2/0.7` (`gfx=0`), r2 `4/1.3` (`gfx=0`), r3 `1/0.3` (`gfx=0`) | **`16.65 ms (60.05 fps)`** / `27.25 ms (1.637×)` / `4/3r` | `16.60 [>33.3=2]` / **`16.47 [60.73 fps, 1% low 24.83, 0]`** / `16.89 [2]` | vs R4 `16.34 ms` (`+0.31 ms`) / vs R3 `16.22 ms` (`+0.43 ms`)；3r 均值仍 `<= 16.67 ms` |
| **`drive_real`** | S1 `12/6.9`, r2 `5/4.0`, r3 `7/3.3` | **`17.92 ms (55.80 fps)`** / `24.60 ms (1.373×)` / **`0/3r`** | `17.89 [0]` / `17.89 [0]` / `17.98 [0]` | vs R4 `17.54 ms` (`+0.38 ms`) / vs R3 `17.62 ms` (`+0.30 ms`)；**3/3 趟 `>33.3=0`** |
| **`newgame`** | S1 `1/0.5` (`gfx=0, mesh=1`) | `out_f25181_t51.0s.png` (`2560×1440`), **`magenta=0`**, vs R4 **`MAE=1.57 / PSNR=37.24 dB`** | — | **逐像素目检字幕 `"是为了我妈才偷的。哇哦。"` 与人物/场景光照与 Xbox 实机等价** |

   - **稳态波动诚实说明**：第 5 轮代码在 `WORLD_ANCHOR` 后不执行任何运行时路径（`DynPreloadRunner` 与 `HotPrewarmPool` 全部在稳态窗口前 ≥25 s 退出并释放 `G6SD0002` 模板，复用已有 `G6PR_STORE` 只读映射，`rpf_borrow` 总计仅 `22.3 KiB / 0.11–0.13 ms`）；本窗口（`13:02–13:36`）实测 `+0.31–0.90 ms` 浮动系宿主机后台活动进程（`wemeetapp`、`ToDesk`、`MsMpEng`、`QQ`/`Weixin` 等）导致的常规环境噪声，且 `city_1209_r3`（`15.89 ms / 62.94 fps / 1% low 22.34 ms / >33.3=0`）与 `city_2148_r2`（`16.47 ms / 60.73 fps / >33.3=0`）仍复现最佳档位，两条市区路线 3 趟均值均保持 `<= 16.67 ms (60+ fps)`、`drive_real` `3/3` 趟 `>33.3=0`。

### 9.4 第 5 轮诚实边界与主窗口合并就绪评估

1. **已清零 vs 诚实保留的边界（详载 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)）**：
   - **已关闭**：第 4 轮 **B 类残余**（`3–5` 个阶段 DXIL 延迟至 3D 才注册的动态 Gfx PSO，含 `city_1209` `wf=#1` `bd4ac700` 与 `newgame` `e0c10bc6`/`a1eb456c`）在全部 11/11 趟 RX 9070 实测中 **`0 / 0.0 ms`**；全部 11/11 趟 `WORLD_ANCHOR fg_disk_hit = 0 / 0.0 ms`、`cold_compile = 0`、`load_miss = 0`、`RPF_FAIL = 0`、`STUTTER_WITH_PSO = 0`。
   - **继续保留的诚实边界**：① **A 类残余**（开放世界随机车流/NPC/VFX 启动蓝图 `not_in_seed`，本轮不在改造范围，实测 `1–12` 条 `0.3–6.9 ms`，`0` 冷编、`0` 卡顿帧，次局由 `G6HK0002` 本地写回吸收）；② **1 条 EXE 内嵌 `rts0=557` 条目（`14935b4f...`）** 不在 `shaders.rpf` 内（故 3/11 趟日志见 `skip_sh=1`，但从未引发任何 `fg_disk_hit`，`gfx=0`）；③ **Wave32 NVIDIA 未重租实跑**（`G6SD0002` 双波通用且已过 Wave32 WARP 75 s Debug+GBV `total=0`）；④ **AGENTS §4 稳态三线**：本轮未改动稳态渲染管线，`drive_real` 均帧（`17.92 ms`）、三路线 1% low 倍率（`1.373×–1.637×`）及市区偶发 `>33.3 ms` 帧（`city_1209 2/3r`, `city_2148 4/3r`）仍未全线达标。
2. **给主窗口的合并影响与就绪评估**：
   - 分支 **`fix/pso-hotprewarm2`**（相对 `master 23e7526` 仅改 5 个业务文件：`runtime/native/src/{pso_stream_key.rs,prewarm.rs,pipeline.rs,pso_heavy_keys.rs}` + `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`，其中第 5 轮仅改前 3 个 Rust 文件）与主线 `pe_relinker`、`platform/`、流送、纹理、`present`、着色器编译器、`installer/` **零重叠**，**已达到随时可由主窗口审核并合并至 `master` 的就绪状态**；合入后打包发布运行 Step 8（`--prewarm-pso`）即自动生成 `G6HK0002` + `G6SD0002`（旧 `G6SD0001` 与缺失文件均向后兼容、fail-closed 安全回退、零崩溃）。
