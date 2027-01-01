# GTA VI Windows 原生移植 · 方案 A + 方案 B 磁盘大幅减容与流送解压提速设计（`DISK_FOOTPRINT_AB_DESIGN.md`）

> **实验分支 / Worktree**：`exp/disk-footprint-ab`（基于 `master @ 78791f80`）/ `<workspace-root>`  
> **实验数据盘**：`<test-volume>-disk-ab`（`Predator SSD GM7 2TB` NVMe，`903.93 GiB` 空闲；主开发盘 `D:` 仅剩 `6.65 GiB`，`CARGO_TARGET_DIR` 与所有实验产物/跑测结果全部置于 `F:`，绝不写满 `D:`）  
> **只读原版源盘**：`<local-assets>`（`208.730 GiB`，`111` 文件，含 `inputs.csv` `88` 项必需输入；全程严格 `GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING`，实测前后核验 SHA-256 零变化）

---

## 0. 最高红线与架构不变量

1. **零运行时桥、零运行时翻译、纯 Windows 原生（`AGENTS.md §1`）**：
   - 严禁运行时解 BCPack、纹理反平铺、解码 Xbox `fmt16/fmt53`、加载 `Bink2Scarlett.dll`、hook/trampoline/VEH 或伪造结果；
   - `python tools/arch_guard/bridge_guard.py --report --check-inventory` 始终保持 **桥特征标记 = 0、R2 剩余数 = 0**，新增原生导出同步登记 `docs/native/bridge_inventory_items.md`。
2. **HC-1 完整性校验 100% 保留**：
   - 所有改写 PC RPF9 顶层与子包 TOC 仍走 `pc_rpf9_signatures.tsv` FIPS 180-4 SHA-256 校验；所有未改原版 RPF9 与未改子 RPF9 仍走游戏原版未改动 `0x028ce530` RSA-2048 校验，不得放宽或绕过。
3. **原版 Xbox 1.0.2.1 目录 100% 只读零损害**：
   - 绝不向原版目录写入、修改、删改、建硬链接/联接/临时文件；所有只读打开硬编码 `GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING` 并经 `GetFinalPathNameByHandleW` 校验防重解析点逃逸。
4. **最小磁盘占用 + 最快运行期解压与流送性能 + 零画质回退**：
   - 不以牺牲磁盘体积或运行期解压吞吐换取离线压缩速度；
   - 每个 Phase 均在 AMD RX 9070 真卡（2560×1440 Series X 默认档，隔离隐藏桌面 `WinSta0\gta6-bench`，走 `D:\gpu-queue\queue.ps1` + 前后 `gpu_healthcheck 100`）执行同盘（`F:` NVMe）A/B 稳态帧耗时（平均帧耗时、1% low、`>33.3 ms` 帧数、`[DS_STREAM]` 流送解压指标）与固定回归画面（`NewGame` 室外 49.5–52 s “是为了我妈才偷的”）对比。
5. **100% 向后兼容老用户（零强制重转）**：
   - 运行时同时原生兼容读取旧格式（`.g6rg v1`、`.ttpf v2 zlib`、完整独立 RPF9、旧 `movies_pc` H.264）与新格式（`.g6rg v2`、`.ttpf v2 Zstd`、`.pc_ovl` 区间映射、优化 `movies_pc`）。

---

## 1. 基线数据与前期真实样本摸底

### 1.1 磁盘占用基线（`master @ 78791f80`）

| 资产分类 | 独立模式（GiB） | 现有 14-RPF9 只读复用（GiB） | 目标（本设计 Phase 1–3） |
|---|---:|---:|---|
| 14 个未改原版 RPF9 (`audio`/`movies`/`core_bvh4`/`navmeshes`/`packs`/`anim` 等) | `57.50` | `0.00`（直读原版） | 保持直读原版（0 字节本地） |
| 7 个转译 RPF9 (`levels` 82.29 + `story000` 18.72 + 其他 5 包 2.90) | `103.91` | `103.91` | Phase 2 B-1 外层 `.pc_ovl` 省 **`~39.8 GiB`**；Phase 3 高压 Deflate 再省 **`~10–11 GiB`** → 复用模式约 **`~53–54 GiB`** |
| 57 个 PC Native v2 `.ttpf` (`0x52`, 当前 `zlib L1`) | `72.73` | `72.73` | Phase 3 原生 Zstd L15 → **`~57.3 GiB`**（省 **`~15.4 GiB`**，小于原版 Xbox 57.94G，解压 **+65% 提速**） |
| 7 个 `pc_rt_geom/*.g6rg` (当前 `v1` + 冗余 `IB_swap` + `zlib L1`) | `44.95` | `44.95` | Phase 1 `.g6rg v2` 去 `IB_swap` + Zstd → **`~20.5–21.0 GiB`**（省 **`~24.0–24.5 GiB`**） |
| `movies_pc/`（视频 `11.07` + AAC 音轨 `0.44`） | `11.51` | `11.51` | Phase 1 质量码控优化 → **`~4.5–6.0 GiB`**（省 **`~5.5–7.0 GiB`**，AAC 音轨不变） |
| `shaders.rpf` + EXE/DLL/PSO/元数据 | `~1.10` | `~1.10` | 保持不变 |
| **合计** | **`~291.7 GiB`** | **`~234.2 GiB`** | **独立模式 `~235 GiB`（`-57 GiB`）；复用+Overlay 模式 `~137 GiB`（较独立省 `~155 GiB / -53%`，较复用省 `~97 GiB / -41%`）** |

### 1.2 真实样本压缩率 / 解压吞吐拐点实测（开工前摸底）

#### (A) `levels.g6rg`（2,000 均匀采样网格，已剥离冗余 `IB_SWAPPED_R16`）

| 编码配置 | 样本压缩体积 (MiB) | 相对去 Swap 未压比 | 投影全 7 `.g6rg` (GiB) | 较基线 `44.95 GiB` 节省 | 编码吞吐 (MB/s) | 单核解压吞吐 (MB/s) |
|---|---:|---:|---:|---:|---:|---:|
| 基线 v1 (`zlib L1` 含 `IB_SWAP`) | `19.99` | — | `44.95` | `0.00` | `156.6` | `510.7`（需多解 35% 数据） |
| 去 Swap + `zlib L1` | `14.50` | `71.8%` | `32.76` | `-12.20` | `156.6` | `510.7` |
| 去 Swap + `zlib L6` | `11.50` | `57.0%` | `26.02` | `-18.93` | `48.5` | `415.3` |
| 去 Swap + `zlib L9` | `10.09` | `50.0%` | `22.86` | `-22.10` | `36.1` | `349.4` |
| 去 Swap + `zstd L12` | `11.30` | `56.0%` | `25.58` | `-19.37` | `31.4` | `567.9` |
| 去 Swap + `zstd L15` | `9.91` | `49.1%` | `22.44` | `-22.52` | `16.1` | `385.9` |
| **去 Swap + `zstd L15 + 112 KiB 字典`** | **`~9.03`** | **`~44.7%`** | **`20.46`** | **`-24.49`** | **`~16`** | **`343.9`**（C/Rust 更优） |
| **去 Swap + `zstd L19`（无字典）** | **`9.25`** | **`45.8%`** | **`20.96`** | **`-23.99`** | **`6.4`** | **`345.8`** |
| 去 Swap + `zstd L19 + 112 KiB 字典` | `~8.80` | `~43.6%` | `19.95` | `-25.00` | `~6` | `275.8` |

> 注：以上为 Python `zstandard` 绑定吞吐；原生 Rust `zstd-safe` 复用 `DCtx` 无 GIL/对象开销，后续 Phase 1 实测 Rust 原生微秒延迟后确定最终默认档（优先 `zstd L19` 无字典或 `zstd L15 + 嵌入字典`，两者皆可压到 `~20.0–21.0 GiB`，且格式同时支持 `dict_len == 0` 与 `dict_len > 0`）。

#### (B) 57 个 PC Native v2 `.ttpf`（12 个分层代表包、300 块加权实测）

| 编码配置 | 样本压缩体积 (MiB) | 压缩率 | 投影全 57 `.ttpf` (GiB) | 较基线 `72.73 GiB` 节省 | 编码吞吐 (MB/s) | 单核解压吞吐 (MB/s) |
|---|---:|---:|---:|---:|---:|---:|
| 基线 `zlib L1` | `19.37` | `62.3%` | `72.73` | `0.00` | `203.0` | `678.6` |
| `zlib L6` | `16.08` | `51.8%` | `60.39` | `-12.34` | `58.1` | `609.9` |
| `zlib L9` | `15.97` | `51.4%` | `59.96` | `-12.77` | `25.8` | `557.5` |
| `zstd L9` | `15.76` | `50.7%` | `59.18` | `-13.55` | `54.3` | `876.3` |
| `zstd L12` | `15.67` | `50.4%` | `58.85` | `-13.88` | `24.9` | `1215.9` |
| **`zstd L15`（拐点甜点）** | **`15.26`** | **`49.1%`** | **`57.31`** | **`-15.42`** | **`16.4`** | **`1121.9` (`+65%`)** |
| `zstd L17` | `15.24` | `49.0%` | `57.22` | `-15.51` | `13.5` | `1075.5` |
| `zstd L19` | `15.23` | `49.0%` | `57.19` | `-15.54` | `7.0` | `1029.4` |

> **关键拐点结论**：`.ttpf v2` 上 **`zstd L15`** 几乎达到压缩率极限（与 `L19` 仅差 `0.12 GiB`），比原版 Xbox BCPack (`57.94 GiB`) 还要更小 **`0.63 GiB`**，且单核解压速度达 **`1122 MB/s`**（相对基线 `zlib L1` 提速 **+65%**，相对 `zlib L9` 提速 **+101%**）！

#### (C) 7 个转译 RPF9 外层未改子包精确扫描

| RPF9 归档 | 当前体积 (GiB) | 外层未改子 RPF9 (个 / GiB) | 外层非 RPF9 (GiB) | 改动子 RPF9 (个 / GiB) | B-1 `.pc_ovl` 理论本地占用 |
|---|---:|---:|---:|---:|---:|
| `levels.rpf` | `82.289` | `1,205` / `19.711` | `0.003` | `845` / `62.570` | `~62.58 GiB`（省 `19.71 GiB`） |
| `pack/story000/story000.rpf` | `18.720` | `422` / `14.902` | `3.101` | `19` / `0.715` | **`~0.72 GiB`（省 `18.00 GiB`）** |
| `pack/core_restofworld/core_restofworld.rpf` | `1.212` | `7` / `0.021` | `1.156` | `3` / `0.034` | **`~0.04 GiB`（省 `1.18 GiB`）** |
| `pack/shared_minigame000/shared_minigame000.rpf` | `0.821` | `40` / `0.420` | `0.000` | `9` / `0.401` | `~0.40 GiB`（省 `0.42 GiB`） |
| `data.rpf` | `0.476` | `34` / `0.305` | `0.027`* | `7` / `0.131` | `~0.16 GiB`（省 `~0.32 GiB`） |
| `pack/story000_restofworld/story000_restofworld.rpf` | `0.185` | `17` / `0.073` | `0.112` | `1` / `0.000` | `~0.001 GiB`（省 `0.18 GiB`） |
| `textures.rpf` | `0.209` | `0` / `0.000` | `0.001` | `20` / `0.208` | 保留本地（`0.21 GiB`） |
| **合计** | **`103.912`** | **`1,725` / `35.432`** | **`4.400`** | **`904` / `64.059`** | **`~64.11 GiB`（净省 `~39.80 GiB`）** |

*注：`data.rpf` 内含改写过的 `input_icons.gfx` 及 PC UI prefabs，B-1 构造器逐条目比对原版内容，仅当字节 100% 相同才生成指向原版的 Base Extent，确保零误映射。

---

## 2. 分阶段详细架构设计

### Phase 1（方案 A-1 + A-2）：`.g6rg v2` + `movies_pc/` 视频瘦身

#### 2.1 `.g6rg v2` 二进制格式规范（100% 兼容 `v1`）

- **去冗余 `IB_SWAPPED_R16`**：
  - 磁盘仅存纯 PC `DXGI_FORMAT_R32G32B32_FLOAT` (`VB_FLOAT3`) 与纯 PC `DXGI_FORMAT_R16_UINT` (`IB_NORM`)，**不再落盘 `IB_SWAPPED_R16`**（消除 `15.59 GiB` 未压缩冗余）。
  - 在 `runtime/native/src/dxr_geom_sidecar.rs` 的 `compute_packed_layout` / `pack_decoded_into` 阶段：
    - 当记录带 `GEOM_FLAG_HAS_IB_R16` 且未落盘 `GEOM_FLAG_HAS_IB_SWAPPED_R16`（v2 记录，或设置了 `GEOM_FLAG_DERIVE_SWAPPED_IB = 0x0020`）时，在 CPU 打包至 GPU 上传暂存缓冲的瞬间，对已解码的纯 PC `R16_UINT` 索引按每三角形 6 字节 `(b0,b1, b2,b3, b4,b5) -> (b4,b5, b2,b3, b0,b1)` 生成 `ib_swap` 切片。
    - 输入输出均为标准 PC `DXGI_FORMAT_R16_UINT`，**零 Xbox `IndexFormat=53` 解码**；`dxr.rs` 的 `swap_delta`、`compact_geom`、`StaticBlasLru` 键值语义 100% 保持不变，保证 DXR 光追结果与 v1 **逐比特一致**！
- **Zstd 高压缩块（+ 可选内置 Zstd 字典）**：
  - 新增记录标志位：
    - `GEOM_FLAG_PAYLOAD_ZLIB = 0x0008`（保留，兼容 v1 与混合记录）
    - `GEOM_FLAG_PAYLOAD_ZSTD = 0x0010`（新增：标准 Zstd 单帧压缩载荷）
    - `GEOM_FLAG_DERIVE_SWAPPED_IB = 0x0020`（新增：从纯 PC `IB_NORM` 运行期合成 `IB_SWAP`）
  - Header（保持 `64 B` 对齐，兼容解析）：
    - `version = 1`：沿用原 `G6RG v1` 64 字节头，仅支持 `raw / zlib`。
    - `version = 2`：`64 B` 头（布局与 v1 完全兼容）后紧跟可选 `16 B` 扩展（或在 `block_hashes` 之后、由扩展 header 指向；为保持与 v1 `G6RG_HEADER_LEN = 64` 偏移计算一致，v2 使用 `G6RG_HEADER_LEN_V2 = 80`，新增 `dict_offset: u64` [64..72] 与 `dict_len: u32` [72..76] + `header_flags: u32` [76..80]，当 `dict_len == 0` 时为无字典标准 Zstd）。
  - 运行时解码器：`SidecarDecodeScratch` 增加线程局部复用的 `zstd_safe::DCtx`（零每记录堆分配），若文件内含字典则启动加载一次共享只读 `ZstdDDict` (`Send + Sync`)；**自动同时支持 `.g6rg v1` 与 `.g6rg v2` 混合加载**。
- **签名与校验**：
  - `rpf9_cooker` 更新 `verify-geom-sidecar` 与 `build-geom-signature-manifest` 支持 v1/v2；新增 **`recompress-g6rg`** 子命令（直接把老用户已有的 `.g6rg v1` 无损原地重压为 `.g6rg v2`，无需原版 Xbox 文件，供 Phase 4 复用）。

#### 2.2 `movies_pc/` 视频瘦身（方案 A-2）

- 现状：`789` 主 `.mp4`（`11.054 GiB`）+ `54` `.alpha.mp4`（`0.012 GiB`）+ `audio/` AAC `.m4a`（`0.44 GiB`）。当前 `bink_cooker` 默认 `vbr bitrate_scale=0.90` 几乎照搬老旧 Bink2 码率，大量静态/低复杂度视频（菜单背景、电视节目、HUD 动画）严重码率溢出。
- 实测方案对比（在真实抽样集上用 `bink_cooker compare-quality` 补齐 **Y-PSNR、UV-PSNR、Y-SSIM 与人工对比 PNG 截图**）：
  1. **H.264 Quality 质量码控（`EAVENC_RC_QUALITY` / D3D12 CQP）**：默认高兼容模式（全 Windows 10/11 原生 `msmpeg2vdec.dll` + DXVA 硬件解码零依赖），测试 `quality = 68 / 72 / 75 / 78` 与 `vbr 0.45x / 0.50x`；
  2. **可选 HEVC (H.265) 质量/VBR 模式**：已探测本机 Windows 11 具备 WMF `MFVideoFormat_HEVC` 解码器与 3 个硬件编码器 MFT；测试 HEVC 在同等画质（`Y-PSNR >= 40 dB`, `Y-SSIM >= 0.97`）下的体积与 `IMFSourceReader` 硬件解码帧耗时。
- 兼容性：`pc_bink.rs` 原生 `IMFSourceReader` 无需修改即可解码 H.264 与（本机有 MFT 时的）HEVC `.mp4`；在 `bink_cooker` 增加 `--codec h264|hevc` 与 `--rc-mode quality|cqp|vbr` 以及 `probe-hevc` 检测，并输出 SSIM + PSNR + 关键帧对比图。

---

### Phase 2（方案 B-1）：外层子 RPF9 只读区间映射（`.pc_ovl`）

#### 2.3 核心原理：虚拟偏移等价（Virtual-Offset Equivalence）

- 关键性质：RPF9 中所有未改外层子 RPF9（`enc=0x09`）与未改非 RPF 文件在原版 Xbox 归档中**未加密包装且逐字节连续**。
- `.pc_ovl` 虚拟地址空间 `[0 .. virtual_size)` 与完整转译 PC RPF9 **逐字节 bit-for-bit 等价**：
  - `[0 .. top_toc_len)` → 指向本地 `.pc_ovl`（改写后的顶层 TOC，SHA-256 与现有 `pc_rpf9_signatures.tsv` **100% 相同**）；
  - 每个未改外层条目 `[virt_off .. virt_off + len)` → 指向原版只读 RPF9 `[orig_off .. orig_off + len)`（走原版 `0x028ce530` RSA-2048 校验）；
  - 每个改写外层条目 `[virt_off .. virt_off + len)` → 指向本地 `.pc_ovl` `[delta_off .. delta_off + len)`（走 `pc_rpf9_signatures.tsv` SHA-256 校验）；
  - 对齐填充零洞 `[pad_start .. pad_end)` → `Source::Zero`（零盘占用，读即填 0）。
- **收益**：
  - 逻辑字节视图与完整 PC RPF9 完全一致 → **`pc_rpf9_signatures.tsv` 与 `pc_rt_geom/*.g6rg` 的全部 `archive@offset` 键零变更**！
  - 老用户已有完整 `levels.rpf` / `story000.rpf` 可原地抽取改写子包为 `.pc_ovl`（Phase 4 秒省 `39.8 GiB`、零重转）！

#### 2.4 `.pc_ovl` 二进制格式规范（`G6OV` v1）

```text
Header (128 bytes, little-endian):
  [0x00..0x04] magic = "G6OV"
  [0x04..0x08] version = 1u32
  [0x08..0x0C] flags = 0u32
  [0x0C..0x10] extent_count: u32
  [0x10..0x18] virtual_size: u64          // 逻辑 RPF9 字节总长
  [0x18..0x20] base_expected_size: u64    // 原版 Xbox RPF9 精确字节长
  [0x20..0x40] base_sha256: [u8; 32]      // 原版 Xbox RPF9 全文件 SHA-256（来自 inputs.csv）
  [0x40..0x60] rel_path_utf8 (padded) / 或紧跟变长 rel_path + extent_table
  ...
  更清晰布局：
  [0x00..0x04] magic = "G6OV"
  [0x04..0x08] version = 1u32
  [0x08..0x0C] extent_count: u32
  [0x0C..0x10] rel_path_len: u32          // 规范相对路径长度（如 "pack/story000/story000.rpf"）
  [0x10..0x18] virtual_size: u64
  [0x18..0x20] base_expected_size: u64
  [0x20..0x40] base_sha256: [u8; 32]      // 绑定原版 1.0.2.1 SHA-256
  [0x40..0x48] extent_table_off: u64      // 4096B 对齐前的小元数据区
  [0x48..0x50] delta_data_off: u64        // 4096B 对齐的 Delta 载荷起始偏移
  [0x50..0x58] delta_file_size: u64       // 整个 .pc_ovl 文件精确字节长（防截断）
  [0x58..0x78] metadata_sha256: [u8; 32]  // SHA-256(header[0..0x58] || rel_path || extent_table)
  [0x78..0x80] reserved = 0u64

ExtentRecord (32 bytes each, 按 virt_off 严格递增、无缝覆盖 [0..virtual_size)):
  [0x00..0x08] virt_off: u64
  [0x08..0x10] len: u64
  [0x10..0x18] phys_off: u64              // source=Zero 时为 0
  [0x18..0x1C] source: u32                // 0=Zero, 1=Base(原版只读), 2=Delta(本 .pc_ovl)
  [0x1C..0x20] reserved: u32
```

- **存储层接入（零 hook、构建期链接、0 修改 `fiPackfile`）**：
  1. **注册清单**：扩展 `build\ro_reuse_manifest.tsv` 支持 `schema=ro_reuse_v2`（同时完全兼容旧 `ro_reuse_v1`），新增 `backing=extent_overlay` 列指向对应 `.pc_ovl`（或直接探测 `assets/<rel>.pc_ovl` 且必须经 manifest 显式 opt-in 授权，未授权 fail-closed）。
  2. **跨盘盘型检测提示**：启动 `pc_ro_reuse::early_init` 时使用 `DeviceIoControl(IOCTL_STORAGE_QUERY_PROPERTY, StorageDeviceSeekPenaltyProperty)` 分别探测 `assets` 卷与 `source_ro` 卷是否为 SSD/NVMe（`IncursSeekPenalty == false`）或机械盘 HDD，记入日志（如原版在 HDD 时输出清晰性能警示）。
  3. **异步流送层（`runtime/platform/src/pc_storage.rs`）**：
     - `DsFile` 持有 `DsBacking::Single(OverlappedHandle)` 或 `DsBacking::Overlay(Arc<OverlayBacking>)`（包含只读 `base: OverlappedHandle`、`delta: OverlappedHandle` 与排序 `extents: Box<[ExtentRecord]>`）；
     - Stage 1 IOCP 调度器按虚拟偏移二分查找 `extents`（`levels.rpf` 约 2,100 项，仅 ~11 次比较 `< 20 ns`）：
       - 单区间命中（99.99%+ 情况）：直接向对应 `base.raw()` 或 `delta.raw()` 提交单个 IOCP `ReadFile`，并仅允许同物理句柄、物理偏移连续的请求合并（coalesce）；
       - 跨区间或 `Zero` 区间：自动走精确分片读取（`read_overlay_exact_overlapped`），对上层完全透明。
  4. **同步 Win32 文件 API 层（`runtime/platform/src/pc_ro_reuse.rs` + `tools/pe_relinker`）**：
     - 审计 `game_scarlett_master.exe.bak` 导入表确认：全游戏仅导入 `CreateFileW`, `GetFileAttributesW/A/ExW`, `FindFirstFileW`, `GetFileSizeEx`, `GetFileTime`, `SetFilePointerEx`, `ReadFile`, `CloseHandle`（无 `CreateFileMappingW` / `ReadFileScatter` / 32-bit `SetFilePointer`）。
     - 在 `pe_relinker` 的构建期 `FI_DEVICE_RO_FILE_REWIRE` 增加 `ReadFile`, `SetFilePointerEx`, `GetFileSizeEx`, `GetFileTime`, `CloseHandle`（以及 `api-ms-win-core-handle-l1-1-0.dll`）重连到 `snap_platform.dll!gta6_pc_ro_*`。
     - **零开销普通句柄快路径**：Overlay 伪句柄采用不可与内核句柄冲突的标记编码 `0x4F56_4C00_0000_0001 | (slot << 2)`；所有普通 Win32 句柄仅做 1 条掩码比较（`~0.3 ns`，0 锁）直接透传 `kernel32.dll`！
     - 打开 `.pc_ovl` 对应 RPF9 逻辑路径（如 `assets\levels.rpf`）时，`gta6_pc_ro_create_file_w` 返回只读伪句柄，`GetFileSizeEx` 返回 `virtual_size`，`GetFileAttributesExW`/`FindFirstFileW` 填充 `virtual_size` 与只读属性，`ReadFile`（含同步与带 `OVERLAPPED` 偏移读）透明按 Extent 表分派至 `base`（严格 `GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING`）或 `delta`！任何写/删请求一律 `ERROR_ACCESS_DENIED`。

---

### Phase 3（方案 A-3）：`.ttpf v2` 原生 PC Zstd 高压块 + 转译 RPF9 高压标准 Deflate

#### 2.5 `.ttpf v2` (`0x52`) 新增原生 PC Zstd 块编码（100% 兼容旧 `zlib` 块）

- 核实结论：`cook_ttpf_v2.rs` 中 Chunk 0（`ETPF` 头 + `G6T2` 元数据）始终为未压缩 `codec4 = 0`；全部压缩贴图数据都在 Chunk 1..N（`codec4 = 8`），100% 经 `runtime/platform/src/pc_storage.rs` 解压。
- 零 EXE 修改的确定性编码设计：
  - `G6T2 v2` 头部 `flags` 字段扩展：
    - `G6T2_FLAGS_PC_V2 = 0x1`（旧版：全部 `codec4=8` 块严格为 RFC1950 `zlib`）；
    - `G6T2_FLAGS_PC_V2_ZSTD = 0x2`（新版：`flags = 0x1 | 0x2 = 0x3`，`codec4=8` 块允许为标准 Zstd 帧或 RFC1950 `zlib` 帧，每块取最小）。
  - **数学无歧义区分**：Zstd 标准帧魔数为 `28 B5 2F FD`；RFC1950 zlib 头部要求 `(CMF * 256 + FLG) % 31 == 0`，而 `(0x28 * 256 + 0xB5) % 31 == 5 != 0`，**两者在数学上永远不可能冲突**。
  - 运行时 `pc_storage.rs`：
    - `WorkerScratch` 新增线程局部复用 `zstd_safe::DCtx`（零每请求堆分配）；
    - `validate_ds_request_on_v2` 对 `G6T2_FLAGS_PC_V2_ZSTD` 放行 `codec4 == 8`；
    - Stage 2 解压热路径：当 `pack.allows_zstd && src_slice.starts_with(&[0x28, 0xB5, 0x2F, 0xFD])` 时走 `dctx.decompress(dst_slice, src_slice)`，校验精确输出长度 `== dst_len`（fail-closed，零回退）；旧版 `flags == 1` 包仍严格走 `zlib-rs` RFC1950，100% 向后兼容。
    - `[DS_STREAM]` 日志细分统计 `zstd` 与 `zlib` 解压次数及耗时，方便直接做真卡 A/B 对比。
  - 默认压缩档位：**`zstd L15`**（实测投影全 57 包 `72.73 GiB → 57.31 GiB`，省 `15.42 GiB`，比原版 Xbox 还小 `0.63 GiB`，解压提速 `+65%`）。
  - 新增 `rpf9_cooker recompress-ttpf-v2` 支持老用户原地无损把旧 `zlib` `.ttpf v2` 重压为 `Zstd L15`，无需原版 Xbox 包！

#### 2.6 转译 RPF9 剩余纹理块高压标准 Deflate（`libdeflate L12` vs `zlib L9`）

- 改写 RPF9 内的贴图 RSC 由 RAGE 引擎原生 Deflate/Zlib 解压器读取，因此压缩流必须 100% 保持标准 RFC1950 Zlib 格式。
- 引入 `libdeflater`（C `libdeflate` 静态链接，最高 `L12` 最佳解析器）对比 `zlib-rs L6 / L9` 在真实改写贴图 RSC 样本上的压缩率与 `zlib-rs` 运行期解压吞吐：
  - 预期在 46 GiB 改写贴图 RSC 上额外再省 **`~10–11.5 GiB`**（`~46.0 → ~34.5–35.9 GiB`），且 100% 兼容现有游戏 EXE 与 `pc_rpf9_signatures.tsv` 校验流程。

---

### Phase 4：评估方案 B-2 + 启动器老用户无痛瘦身路径

1. **方案 B-2 实测评估**（`levels.rpf` 845 改写子包内 ~16–18 GiB 未改 RSC 区间映射）：
   - 测量在 B-1 + A-3（`levels.rpf` 已压到 `~51 GiB`）之上，若进一步把 845 改写子包内 ~16–18 GiB 未改非贴图 RSC 指回原版：
     - 区间表膨胀规模（约 ~2,100 项 → ~25 万项，约 8 MiB mmap）
     - NVMe 并发流送碎片度与 `[DS_STREAM]` 平均/尾延迟影响
     - 净节省空间与复杂度权衡 → 以真实数据决定是否落地或记入文档结论。
2. **老用户零重转原地无损瘦身工具链与启动器路径**：
   - **一键切只读复用（秒省 57.5 GiB）**：校验原版目录 `14` 个未改 RPF9 的大小/SHA-256，生成 `build\ro_reuse_manifest.tsv` 并安全清理本地冗余副本（可随时一键回退独立模式）；
   - **原地无损瘦身（无需重解 Xbox 资产）**：
     - `rpf9_cooker recompress-g6rg`：`.g6rg v1 -> v2`（去 `IB_SWAP` + Zstd，立省 ~24 GiB，不需原版）；
     - `rpf9_cooker recompress-ttpf-v2`：`.ttpf v2 zlib -> Zstd L15`（立省 ~15.4 GiB + 解压提速 +65%，不需原版）；
     - `rpf9_cooker shrink-rpf9-overlay`：将已有完整 cooked RPF9 原地剥离未改外层子包为 `.pc_ovl`（立省 ~39.8 GiB，零改 `pc_rpf9_signatures.tsv` 与 `.g6rg`）。

---

## 3. 验收与实测方案

- **公平 A/B 环境**：在 `<test-volume>-disk-ab`（NVMe）建立与原版目录物理隔离的同盘 A/B 测试环境；所有真卡测试固定 2560×1440 Series X 默认档，经 `D:\gpu-queue\queue.ps1` 排队、前后 `gpu_healthcheck 100`、隐藏桌面 `WinSta0\gta6-bench`。
- **核心验证场景**：
  1. `city_center_move`（30 s 稳态 3D 移动 + `GTA6_DIAG_DS_STREAM=1` 流送解压耗时统计）；
  2. `NewGame` 开场 3D 室外固定回归帧（`49.5, 50.5, 51, 51.5, 52 s`，“是为了我妈才偷的”，同时校验视频播放与 DXR 光追画质零回退）；
  3. 跑测前后验证原版目录 `<local-assets>` SHA-256 100% 零变化、验证 `bridge_guard.py --report --check-inventory` 桥标记=0 / R2=0。


---

## 4. 阶段实测验收记录

### Phase 1 实测结果（`.g6rg v2` Zstd L19 去 `IB_SWAP` + `movies_pc` H.264 D3D12 CABAC CQP 30/32）

- **代码改动类别**：原生后端（`runtime/native/src/dxr_geom_sidecar.rs`）、离线工具（`tools/rpf9_cooker`、`tools/bink_cooker`）、台账行号同步（`docs/native/bridge_inventory_items.md`）。
- **`bridge_guard.py --report --check-inventory`**：`runtime/` 总行数 `217,948`，**桥特征标记 = 0**，虚拟盘符桥 = `0`，Xbox 导出 = `0`，**R2 剩余数 = 0**，4B `441` / 5B `1536` 全匹配。
- **原版 Xbox 1.0.2.1 事前 SHA-256 基线**：`88/88` 文件（`208.29 GiB`）全部 `SHA256 OK`（`1141.3 MB/s`，记录于 `<test-volume>-disk-ab\orig_xbox_sha256_pre.tsv`）。

#### (1) 全量磁盘体积对比（`F:` NVMe 实测）

| 资产项 | 基线 (A) | Phase 1 (B) | 净节省 | 离线耗时 | 校验结果 |
|---|---:|---:|---:|---:|---|
| 7 个 `pc_rt_geom/*.g6rg`（`levels.g6rg` `42.724 → 19.792 GiB`） | `44.954 GiB` | **`20.942 GiB`** | **`-24.012 GiB` (`-53.4%`)** | `580.9 s`（12T） | 7/7 SHA-256 + 抽样逐字节一致；原生 Rust 解码+绕序 `546.8 MB/s`（`avg 18.46 µs` vs v1 `511.7 MB/s` / `19.73 µs`） |
| `movies_pc/`（789 主 MP4 + 54 alpha + 0.434G AAC 音轨不变） | `11.500 GiB` | **`5.524 GiB`** | **`-5.976 GiB` (`-52.0%`)** | `1276.5 s`（3W D3D12） | 8 样本 Y-SSIM `0.9795`（基线 `0.9764`），最差片段 `0.9675`（基线 `0.9491`），解码 `0.95 ms/f`，PNG 人工目检无退化 |
| **Phase 1 合计净节省** | `56.454 GiB` | **`26.466 GiB`** | **`-29.988 GiB` (`-53.1%`)** | — | 独立模式 `291.7 → 261.7 GiB`；RO 复用模式 `234.2 → 204.2 GiB` |

#### (2) RX 9070 真卡同盘（`F:` NVMe）2560×1440 Series X 默认档 A/B 对比（隐藏桌面 `WinSta0\gta6-bench`）

| 跑测场景 / 版本 | 帧数 `n` | 平均帧耗时 / fps | p50 / p99 (ms) | 1% low (ms / fps) | Max (ms) | `>33.3 ms` | `[DS_STREAM]` 盘读 / 解压 |
|---|---:|---:|---:|---:|---:|---:|---|
| `base_city` (A, `t_settle 2..32s`) | `1836` | `16.34 ms` / `61.21 fps` | `16.29 / 22.84` | `24.53 ms` / `40.76 fps` | `32.63` | **`0`** | `7216.2 MB (102.1s)` / `15044.6 MB (35.9s, 418.7 MB/s)` |
| **`p1_city` (B, `.g6rg v2` + 新 `movies_pc`)** | `1854` | **`16.18 ms` / `61.81 fps`** | **`16.17 / 21.68`** | **`23.39 ms` / `42.76 fps`** | **`31.77`** | **`0`** | `7406.1 MB (92.8s)` / `15579.4 MB (37.4s, 416.3 MB/s)` |
| `base_newgame` (A, `t_anc 10..55s`) | `3318` | `13.56 ms` / `73.74 fps` | `15.32 / 20.36` | `22.92 ms` / `43.63 fps` | `33.21` | **`0`** | `4516.5 MB (49.8s)` / `8875.5 MB (19.6s, 452.6 MB/s)` |
| **`p1_newgame` (B, `.g6rg v2` + 新 `movies_pc`)** | `3321` | **`13.55 ms` / `73.80 fps`** | **`15.18 / 20.69`** | **`22.87 ms` / `43.73 fps`** | **`30.35`** | **`0`** | `4517.9 MB (48.0s)` / `8877.3 MB (18.8s, 473.5 MB/s)` |
| **`p1_compat_v1` (新 DLL 读老 `.g6rg v1` + 老视频)** | `3298` | `13.64 ms` / `73.29 fps` | `15.34 / 20.67` | `23.21 ms` / `43.09 fps` | `31.42` | **`0`** | `4561.6 MB (44.9s)` / `8958.4 MB (17.9s, 501.8 MB/s)` |

- **画质回归**：`p1_newgame` 5 张室外回归帧（`49.5–52.0 s` “是为了我妈才偷的”）经人工目检与 `base_newgame` 完全一致（[out_f25577_t51.0s.png](file:///<test-volume>-disk-ab/runs/p1_newgame/captures/out_f25577_t51.0s.png)），`p1_city` 日志确认 `aid=6 entry=2` 由 v1 `uncomp=95616` 精确减半为 v2 `uncomp=47808` 且 100% 兼容老版 `.g6rg v1`。

---

### Phase 2 实测结果（方案 B-1：外层未改子 RPF9 只读区间覆盖 `.pc_ovl`）

- **代码改动类别**：原生平台服务（`runtime/platform/src/pc_ro_reuse.rs`、`runtime/platform/src/pc_storage.rs`、`runtime/platform/gta6_platform.def`）、构建期 EXE 改写（`tools/pe_relinker/src/main.rs` 改接 10 个 Win32 文件/句柄 API 共 44 处调用点，`SizeOfImage=0xb06d000` 零新增节）、离线工具（`tools/rpf9_cooker/src/pc_ovl_format.rs`、`pc_ovl_builder.rs`）、台账同步（`docs/native/bridge_inventory_items.md` §4B）。
- **`bridge_guard.py --report --check-inventory`**：`runtime/` 总行数 `219,179`，**桥特征标记 = 0**，虚拟盘符桥 = `0`，Xbox 导出 = `0`，**R2 剩余数 = 0**，4B `446` / 5B `1536` 全匹配。
- **单元测试**：`pc_ovl_format` 1/1 PASS、`pc_ro_reuse` 4/4 PASS（含 Win32 + DStorage 逐字节等价与原版目录零写入验证）、`pe_relinker` 49/49 PASS。

#### (1) 6 个可覆盖转译 RPF9 磁盘减容实测（离线耗时 `100.1 s` 含 1000+ 抽样逐字节校验）

| 归档路径 | 原转译 RPF9 | `.pc_ovl` Delta | 净节省 | 未改基盘占比 / 区间数 |
|---|---:|---:|---:|---|
| `pack/story000/story000.rpf` | `18.720 GiB` | **`0.716 GiB`** | **`-18.005 GiB` (`-96.2%`)** | `744/763` 子项命中原盘，`1,525` extents，校验 `2,234` 切片 OK |
| `levels.rpf` | `82.289 GiB` | **`62.570 GiB`** | **`-19.718 GiB` (`-24.0%`)** | `1,233/2,078` 子项命中原盘，`4,153` extents，校验 `1,260` 切片 OK |
| `pack/core_restofworld/core_restofworld.rpf` | `1.212 GiB` | **`0.034 GiB`** | **`-1.178 GiB` (`-97.2%`)** | `36/39` 子项命中原盘，`79` extents，校验 `101` 切片 OK |
| `pack/shared_minigame000/shared_minigame000.rpf` | `0.821 GiB` | **`0.401 GiB`** | **`-0.420 GiB` (`-51.1%`)** | `59/68` 子项命中原盘，`137` extents，校验 `184` 切片 OK |
| `data.rpf` | `0.476 GiB` | **`0.131 GiB`** | **`-0.345 GiB` (`-72.4%`)** | `692/699` 子项命中原盘，`1,396` extents，校验 `1,694` 切片 OK |
| `pack/story000_restofworld/story000_restofworld.rpf` | `0.185 GiB` | **`0.000 GiB`** | **`-0.185 GiB` (`-100.0%`)** | `38/39` 子项命中原盘，`78` extents，校验 `104` 切片 OK |
| **Phase 2 合计净节省** | `103.703 GiB` | **`63.853 GiB`** | **`-39.850 GiB` (`-38.4%`)** | **`assets_p2` 本地总大小降至 `164.287 GiB`**（较基线 RO-reuse v1 `233.69 GiB` 累计 `-69.40 GiB`，较独立版 `291.7 GiB` 累计 `-127.4 GiB`） |

#### (2) RX 9070 真卡 2560×1440 Series X 默认档 A/B 对比（隐藏桌面 `WinSta0\gta6-bench`，PRE/POST 体检 0.02–0.03 ms）

| 跑测场景 / 版本 | 帧数 `n` | 平均帧耗时 / fps | p50 / p99 (ms) | 1% low (ms / fps) | Max (ms) | `>33.3 ms` | `[DS_STREAM]` 盘读 / 解压 |
|---|---:|---:|---:|---:|---:|---:|---|
| `base_city` (A, `t_settle 2..32s`) | `1836` | `16.34 ms` / `61.21 fps` | `16.29 / 22.84` | `24.53 ms` / `40.76 fps` | `32.63` | **`0`** | `7216.2 MB (102.1s)` / `15044.6 MB (35.9s, 418.7 MB/s)` |
| `p1_city` (Phase 1) | `1854` | `16.18 ms` / `61.81 fps` | `16.17 / 21.68` | `23.39 ms` / `42.76 fps` | `31.77` | **`0`** | `7406.1 MB (92.8s)` / `15579.4 MB (37.4s, 416.3 MB/s)` |
| **`p2_city_r2` (Phase 2 稳态复测，6 `.pc_ovl`)** | `1818` | **`16.50 ms` / `60.62 fps`** | **`16.48 / 21.67`** | **`22.87 ms` / `43.72 fps`** | **`25.06`** | **`0`** | `7669.0 MB (83.3s)` / `15946.7 MB (38.5s, 413.7 MB/s)` |
| `base_newgame` (A, `t_anc 10..55s`) | `3318` | `13.56 ms` / `73.74 fps` | `15.32 / 20.36` | `22.92 ms` / `43.63 fps` | `33.21` | **`0`** | `4516.5 MB (49.8s)` / `8875.5 MB (19.6s, 452.6 MB/s)` |
| **`p2_newgame` (Phase 2, 6 `.pc_ovl`)** | `3288` | **`13.69 ms` / `73.05 fps`** | **`15.32 / 20.72`** | **`22.84 ms` / `43.79 fps`** | **`30.57`** | **`0`** | `4550.8 MB (45.7s)` / `8931.4 MB (18.3s, 487.0 MB/s)` |
| **`p2_compat_v1` (新 EXE/DLL 读老 `ro_reuse_v1` 完整包)** | `3310` | **`13.59 ms` / `73.58 fps`** | **`15.17 / 20.62`** | `23.12 ms` / `43.25 fps` | **`30.30`** | **`0`** | `4493.5 MB (43.0s)` / `8834.3 MB (18.4s, 481.4 MB/s)` |

- **关键验证证据**：
  - 6 个 `.pc_ovl` 全部经 `[RO_REUSE_DS_OVL]` + `[RO_REUSE_WIN32_OVL]` 正常挂载，`assets_ssd=Some(true) source_ssd=Some(true)`，`src_write_del_req=0 blocked_wr=0 fail_closed=0`。
  - HC-1 校验零松动：`NativeRpf9Verify: PC manifest SHA-256 OK = 24`、`original RSA-2048 (0x028ce530) OK = 22`、`FAIL/WARN = 0`。
  - 稳态复测 `p2_city_r2` 盘读总耗时降至 `83.3 s`（较 `base_city` `102.1 s` 降低 `18.4%`），`1% low` 达 `22.87 ms / 43.72 fps`、`max = 25.06 ms`、`>33.3 ms = 0`（注：首趟 `p2_city` 紧接 63.85 GiB `.pc_ovl` 写盘后 25s 启动，出现 2 帧 Present 抖动；SSD 写后稳态复测完全消除）。
  - 回归帧 [out_f24913_t51.0s.png](file:///<test-volume>-disk-ab/runs/p2_newgame/captures/out_f24913_t51.0s.png) 与基线视觉一致（PSNR `40.52 dB`），运行期 `big0_cp=0.00M/f`、`reup=0`、`fg_fresh_pso=0`、`cold_compile=0`。

---

### Phase 3 实测结果（方案 A-3a `.ttpf v2` 原生 Zstd L15 + A-3b `libdeflater L12` RPF9 保持顶层偏移重压）

- **代码改动类别**：原生平台服务（`runtime/platform/src/pc_storage.rs`）、离线工具（`tools/rpf9_cooker/src/{pc_v2_layout.rs,cook_ttpf_v2.rs,rpf9.rs,repack_deflate.rs,main.rs}`）、安装器校验（`tools/installer/Program.cs` 放行 `G6T2.flags == 3`）、台账行号同步（`docs/native/bridge_inventory_items.md` §4B）。
- **`bridge_guard.py --report --check-inventory`**：`runtime/` 总行数 `219,417`，**桥特征标记 = 0**，虚拟盘符桥 = `0`，Xbox 导出 = `0`，**R2 剩余数 = 0**，4B `446` / 5B `1536` 全匹配。
- **单元测试与门禁**：`pc_v2_layout` Zstd `flags=3` 往返与 `flags=1` fail-closed 1/1 PASS、`pc_storage` DirectStorage Zstd 解压 2/2 PASS、全 57 包 `verify-all-ttpf-v2` 57/57 PASS（`21.3 s` / `149.51 GB` ≈ `7.0 GB/s`）、全 7 包 L12 逐块解压与 `assets_base` 100% 逐字节一致、WARP Wave32 75s Debug 门禁 `ExitCode=0`（0 错误、0 `missing sidecar`）。
- **关键工程教训与修复（保偏移零洞机制）**：
  - 初次 L12 紧凑重排导致 `levels.rpf` 顶层子 RPF 偏移整体左移，引发 `.g6rg` 的 `levels.rpf@0x<off>` 键大量失配（`missing sidecar = 7,539` → RX 9070 3D 第 2 帧 `0x887A0006` 熔断）。
  - 实测确认全 7 个 `.g6rg` 共 `1,440` 个归档键均为 100% 顶层深度（`d2=0`）；修复方案在 `repack_deflate.rs` 默认启用 `--preserve-top-offsets` 并新增 `realign-ovl-virt-offsets`：将所有顶层子包固定在原始虚拟偏移，尾部收缩释放的空间在 `.pc_ovl` 中映射为 **`EXTENT_SRC_ZERO`（磁盘 0 字节占用）**，同时严格限制 RSC 重压仅允许 `cver=2|4` 并显式跳过 `TBL_ENC`、`build-signature-manifest --orig-root` 直接对 `.pc_ovl` 生成 `912` 条 HC-1 SHA-256 签名。修复后 6 个覆盖归档偏移与基线 **100.00% 一致**，`missing_sidecar` 从 `7,539` 彻底归零为 `0`。

#### (1) 全量磁盘减容与单核同口径解压吞吐实测

| 资产项 | 改动前 | Phase 3 实测 | 净节省 | 离线耗时 / 校验 |
|---|---:|---:|---:|---|
| 57 个 PC Native v2 `.ttpf` (`zlib L1` → `Zstd L15`) | `72.730 GiB` | **`56.302 GiB`** | **`-16.429 GiB` (`-22.6%`)** | `894.4 s`（12T，比原版 Xbox BCPack `57.94 GiB` 还小 `1.64 GiB`）；`57/57` 全量校验通过 |
| 7 个改写 RPF9 (`zlib L1` → `libdeflater L12`，保顶层偏移) | `103.912 GiB` | `92.245 GiB`（独立） / **`52.219 GiB`**（6 `.pc_ovl` Delta + `textures.rpf` `0.180 GiB`） | **`-11.667 GiB`**（叠 B-1 净减） | `levels.rpf` `62.570 → 51.105 GiB`（`zero_gaps=11.470 GiB` 占 0 B），重对齐 `78.7 s`，`912` 条 HC-1 签名全通 |
| **Phase 3 累计本地总占用 (`assets_p3`)** | `164.287 GiB` (`p2`) / `233.69 GiB` (`base`) / `291.7 GiB` (独立) | **`136.196 GiB`** | **较 P2 `-28.09 GiB`；较 RO 基线 `-97.5 GiB` (`-41.7%`)；较独立版 `-155.5 GiB` (`-53.3%`)** | — |

- **同口径 1T CPU 解压微基准（`ttdb_maps_0_7.ttpf` 同一批 `11,946` 块、`1008.9 MiB` 未压、盘体 `-29.0%`）**：
  - `zlib-rs`：`969.3 MB/s` vs **`zstd_safe::DCtx`：`1,343.8 MB/s` (`1.39×`)** / oneshot **`1,488.7 MB/s` (`1.54×`)**；
  - 分档：`<=8 KiB` `981.7 → 982.5 MB/s (1.00×)`、`8–32 KiB` `944.8 → 1,134.8 MB/s (1.20×)`、`32–128 KiB` `958.8 → 1,271.5 MB/s (1.33×)`、`>128 KiB` `977.8 → 1,433.8 MB/s (1.47×)`。

#### (2) RX 9070 真卡 2560×1440 Series X 默认档 A/B 对比（隐藏桌面 `WinSta0\gta6-bench`，PRE/POST 体检 `0.02 ms`）

| 跑测场景 / 版本 | 帧数 `n` | 平均帧耗时 / fps | p50 / p99 (ms) | 1% low (ms / fps) | Max (ms) | `>33.3 ms` | `[DS_STREAM]` 盘读 / 解压 |
|---|---:|---:|---:|---:|---:|---:|---|
| `base_city` (A, `t_settle 2..32s`) | `1836` | `16.34 ms` / `61.21 fps` | `16.29 / 22.84` | `24.53 ms` / `40.76 fps` | `32.63` | **`0`** | `7216.2 MB (102.1s)` / `15044.6 MB (35.9s, 418.7 MB/s)` |
| `p2_city_r2` (Phase 2, `164.3 GiB`) | `1818` | `16.50 ms` / `60.62 fps` | `16.48 / 21.67` | `22.87 ms` / `43.72 fps` | `25.06` | **`0`** | `7669.0 MB (83.3s)` / `15946.7 MB (38.5s, 413.7 MB/s)` |
| **`p3_city` (Phase 1+2+3, `136.2 GiB`)** | `1818` | **`16.49 ms` / `60.63 fps`** | **`16.36 / 22.99`** | **`24.50 ms` / `40.82 fps`** | **`27.61`** | **`0`** | **`6423.0 MB (-16.2% vs P2)`** / `15560.0 MB (ZSTD 98,913次 + RFC 123,441次, rawfb=0)` |
| `base_newgame` (A, `t_anc 10..55s`) | `3318` | `13.56 ms` / `73.74 fps` | `15.32 / 20.36` | `22.92 ms` / `43.63 fps` | `33.21` | **`0`** | `4516.5 MB (49.8s)` / `8875.5 MB (19.6s, 452.6 MB/s)` |
| **`p3_newgame` (Phase 1+2+3, `136.2 GiB`)** | `3259` | **`13.81 ms` / `72.42 fps`** | **`15.49 / 21.03`** | `23.56 ms` / `42.45 fps` | `33.08` | **`0`** | **`4005.5 MB (-11.3%, 44.0s -11.7%)`** / `8917.4 MB (ZSTD 469.7 MB/s, RFC 457.4 MB/s)` |
| **`p3_compat_zlib` (新 DLL 读老 `zlib` `.ttpf` + 完整包)** | `3270` | **`13.76 ms` / `72.67 fps`** | **`15.43 / 20.61`** | **`22.52 ms` / `44.40 fps`** | **`29.93`** | **`0`** | `4518.1 MB` / `8875.1 MB (ZSTD=0, RFC=130,863, rawfb=0)` |

- **关键验证证据**：
  - `p3_city`: `missing_sidecar = 0`、`PC manifest SHA-256 OK = 24`、`original RSA-2048 OK = 22`、`OVL_DS = 6`、`src_write_del_req = 0`、`fail_closed = 0`、`rawfb = 0`、`big0_cp = 0.00M/f`、`reup = 0`、`fg_fresh_pso = 0`、`cold_compile = 0`。
  - 回归帧 [out_f25544_t51.0s.png](file:///<test-volume>-disk-ab/runs/p3_newgame/captures/out_f25544_t51.0s.png) 人工目检清晰无失真，PSNR `41.66 dB`（`MAE = 1.173`）。

---

### Phase 4 实测结果（方案 B-2 实测评估与决策 + 老用户零重转原地无损瘦身与一键还原）

- **代码改动类别**：离线工具（`tools/rpf9_cooker/src/{pc_ovl_builder.rs,repack_deflate.rs,main.rs}` 新增 `expand-pc-ovl`、`probe-b2-inner-rsc`、`upgrade-ovl-b2-inner-rsc`）、运维/玩家脚本（`scripts/shrink_existing_install.ps1`）、设计/验收文档。**0 运行时代码改动**。
- **`bridge_guard.py --report --check-inventory`**：`runtime/` 总行数 `219,417`，**桥特征标记 = 0**，虚拟盘符桥 = `0`，Xbox 导出 = `0`，**R2 剩余数 = 0**，4B `446` / 5B `1536` 全匹配。

#### (1) 方案 B-2（`levels.rpf` 845 改写子包内未改 RSC 区间映射）全量实测评估与结论

- **精确扫描（`probe-b2-inner-rsc`，`92.81 s` 全扫 845 子包 / `238,200` 个内部 RSC）**：
  - 未改内部 RSC：`125,995` 项（`52.9%`），Phase 2 与 Phase 3 L12 后均为 **`17.549 GiB`**（L12 仅压缩了改写贴图 RSC `44.514 → 33.050 GiB`，未改内部 RSC 100% 保持原版逐字节一致）；
  - 实测生成 B-2 `levels.rpf.pc_ovl`（`upgrade-ovl-b2-inner-rsc`，耗时 `100.67 s`，`2,830` 切片逐字节校验 100% 等价，**0 运行时/签名/`.g6rg` 改动**）：
    - `levels.rpf.pc_ovl` Delta：`51.105 GiB → 33.112 GiB`（**净再省 `-17.993 GiB / -35.2%`**，含 `17.550 GiB` 内部 RSC + `0.457 GiB` 子包内 4 KiB 零洞）；
    - 全量本地占用 **`assets_p4_b2 = 118.203 GiB`**（较 `291.7 GiB` 独立版累计省 **`-173.5 GiB / -59.5%`**）；
    - 区间表膨胀：`4,156` 项（`0.13 MiB`）→ **`479,412` 项（`14.63 MiB` 内存，115×）**。
- **RX 9070 真卡稳态 A/B（2560×1440 Series X 默认档，隐藏桌面 `WinSta0\gta6-bench`，PRE/POST 体检 `0.02 ms`）**：

| 跑测场景 / 版本 | 本地总占用 | 帧数 `n` | 平均帧耗时 / fps | p99 / 1% low (ms) | Max (ms) | `>33.3 ms` | `[DS_STREAM]` 盘读 / 解压 / 合并率 |
|---|---:|---:|---:|---:|---:|---:|---|
| `p3_city`（B-1 推荐默认） | `136.196 GiB` | `1818` | `16.49 ms` / `60.63 fps` | `22.99 / 24.50` | **`27.61`** | **`0`** | `6423.0 MB (105.4s)` / `15560.0 MB`, `eff_coal=1.48x`, `sync=0` |
| `p4_b2_city`（写盘后冷态） | `118.203 GiB` | `1779` | `16.85 ms` / `59.35 fps` | `24.85 / 26.01` | `31.66` | `0` | `6277.1 MB (129.0s)` / `15253.6 MB`, `eff_coal=1.48x`, `sync=0` |
| **`p4_b2_city_r2`（稳态复测）** | **`118.203 GiB`** | `1822` | **`16.46 ms` / `60.75 fps`** | **`22.69 / 24.05`** | `31.20` | **`0`** | `6677.0 MB (104.3s)` / `16222.0 MB`, `missing_sidecar=0`, `HC-1 24/22 OK` |
| `p3_newgame`（B-1 推荐默认） | `136.196 GiB` | `3259` | `13.81 ms` / `72.42 fps` | `21.03 / 23.56` | `33.08` | **`0`** | `4005.5 MB (44.0s)` / `8917.4 MB (ZSTD 469.7 MB/s)` |
| `p4_b2_newgame`（写盘后） | `118.203 GiB` | `3254` | `13.83 ms` / `72.30 fps` | `20.89 / 24.34` | `41.01` | `2` | `4059.9 MB (46.8s)` / `9039.8 MB`；回归帧 PSNR **`43.99 dB`** |
| **`p4_b2_newgame_r2`（稳态复测）** | **`118.203 GiB`** | `3263` | **`13.79 ms` / `72.51 fps`** | **`20.50 / 23.21`** | `37.95` | **`2`** | `4107.4 MB (46.4s)` / `9119.0 MB` |

- **工程定论（数据驱动取舍）**：
  - **推荐生产默认档 = Phase 1 + Phase 2 (B-1) + Phase 3 (A-3)（`136.196 GiB`，较独立版省 `155.5 GiB / -53.3%`）**：`city_center_move` 与 `newgame` 全程 **`>33.3 ms = 0`**，仅 `4,156` 区间（`0.13 MiB`），满足 `AGENTS.md §4` 严苛无卡顿红线。
  - **方案 B-2（`118.203 GiB`，累计省 `173.5 GiB / -59.5%`）不作为默认开启**：虽然稳态城市场景 `p4_b2_city_r2` 达到 `16.46 ms (60.75 fps)`、`>33.3 ms = 0`，但 `479,412` 细粒度区间在 `newgame` 连续两趟（含零写盘稳态复测）均复现 `2` 帧 `33.3–41.0 ms` 尾抖动（不满足 `>33.3 ms = 0`）。故保留 `upgrade-ovl-b2-inner-rsc` 及 `shrink_existing_install.ps1 -InnerRscB2` 作为显式 **opt-in 极限省盘开关**，不默认启用。

#### (2) 老用户零重转无损瘦身与一键还原路径验证（`scripts/shrink_existing_install.ps1`）

- 端到端在独立克隆目录实测覆盖全部路径（`p4_verify_shrink_e2e.ps1` 全通）：
  1. **`-DryRun`**：精确扫描现有 v1 `.g6rg`、zlib `.ttpf`、完整 RPF9 体积与预计省盘，写入 0 字节；
  2. **`-EnableRoReuse`**：严格只读校验原版 14 个 RPF9 大小与 SHA-256，先原子写 `ro_reuse_manifest.tsv` 再清理本地副本，秒省 **`57.5 GiB`**；
  3. **`-ShrinkG6rg` / `-ShrinkTtpf`**：无需原版 Xbox 目录，原子原地 `.tmp → 校验 → 替换`，分别省 **`24.0 GiB`** 与 **`16.4 GiB`**（`+39%` 单核解压提速），二次运行 100% 幂等 `[SKIP]`；
  4. **`-ShrinkOverlays`（及可选 `-HighDeflateL12` / `-InnerRscB2`）**：原地剥离未改外层子包为 `.pc_ovl`（省 **`39.85 GiB`**；加 L12 省 **`51.5 GiB`** 且保持顶层偏移 + 自动重建 HC-1 清单）；
  5. **`-RevertRoReuse` / `expand-pc-ovl`**：事前校验剩余空间（含 4 GiB 余量），将 `.pc_ovl` 还原为独立 `.rpf` 并拷回 14 个原版包；实测 `data.rpf`、`story000_restofworld.rpf`、`core_restofworld.rpf` 经 `shrink → expand` 还原后 **SHA-256 与瘦身前 100% 逐字节一致**。

#### (3) 原版 Xbox 1.0.2.1 只读零损害最终核验

- 全部 4 个 Phase 离线转译、瘦身、还原与 RX 9070 真卡实测结束后，执行全量 `rpf9_cooker verify-inputs scripts/portable/inputs.csv <local-assets>`：
  - **`88/88` 文件（`208.29 GiB`，`163.52 s` / `1304.4 MB/s`）全部 `SHA256 OK`**；
  - 事后清单 `orig_xbox_sha256_post.tsv` 与开工前基线 `orig_xbox_sha256_pre.tsv` 排序比对 **100% 完全一致（零字节变化）**。

#### (4) 启动器零命令行一键无损瘦身 GUI 接入（`SnapLauncher.exe` Direction H）

- **代码改动类别**：平台安装器/启动器前端与逻辑（`tools/installer/Program.cs`、`tools/installer/LauncherDirectionH.cs`、`tools/installer/LauncherStrings.cs`）、回归测试（`tools/installer/tests/LauncherRegressionTests.cs`）、运维脚本字段修正（`scripts/shrink_existing_install.ps1` 将回退写入修正为 `local_pc_copy`）。**0 运行时代码改动**。
- **零命令行玩家交互**：
  - 首页底部操作栏（紧邻「存档管理」，仅当检测到已有 PC 安装时显示）新增 **「释放空间」** 按钮，设置页存储区新增 **「释放硬盘空间（无损瘦身）」** 按钮（紧邻「恢复独立副本」）；
  - 点击打开 Direction H 磨砂弹窗，实时只读扫描当前安装体积、目标盘剩余空间及各项预计释放量，提供 3 个中英双语开关（无需输入任何命令或 PowerShell）：
    1. **无损重压几何与贴图包**（默认勾选，无需原版目录：内置调用 `rpf9_cooker.exe` 原地原子重压 `.g6rg v1→v2` 与 `.ttpf zlib→Zstd`）；
    2. **只读复用原版 Xbox 目录**（内置目录浏览选择、HDD/USB 慢盘提示、严格只读校验与隔离防呆、先写 `ro_reuse_manifest.tsv` `ro_reuse_v2` 再清理本地副本，并生成 `.pc_ovl` 差分包）；
    3. **深度压缩贴图 RPF9（可选 L12）**（默认关闭，挂机可选）。
  - 弹窗顶部固定绿色安全承诺条，支持执行中逐文件进度条与「安全停止」（断点续跑），且 **「恢复独立副本」** 升级为支持同时补齐 14 个原版 RPF9 与通过 `rpf9_cooker expand-pc-ovl` 还原全部 `.pc_ovl` 差分包；`PreflightValidateRoReuseBeforeLaunchStatic` 同步支持校验 `ro_reuse_v1` 与 `ro_reuse_v2` (`extent_overlay`)。
- **全量回归与门禁验证（`run_launcher_tests.ps1 -BatchDir <test-volume>-disk-ab\launcher_test_batch_disk_ab_20270102`）**：
  - `cargo build/test --release --offline --locked -p rpf9_cooker -p bink_cooker`：**`71 passed, 0 failed`**；
  - `csc.exe /warnaserror+` 编译 `SnapLauncher.exe` 与 `LauncherRegressionTests.exe`：**0 错误、0 警告、0 机器路径泄露**；
  - `LauncherRegressionTests.exe`：**`555 passed, 0 failed`**（含新增 12 项 `DISK-AB GUI SHRINK` 端到端测试：实时扫描、`ro_reuse_v2` 往返与预检、真 `rpf9_cooker expand-pc-ovl` 逐字节还原、低空间/重叠源 fail-closed 拦截、原版目录零写入审计，以及 `"shrink_modal"` 英文零 CJK / 零禁词审计）；
  - 隐藏隔离桌面冒烟（`WinSta0\gta6-bench`，`verified=HDESK+PEB`）：**`4/4 PASS`**；
  - `python tools/arch_guard/bridge_guard.py --report --check-inventory`：`runtime/` 总行数 `219,417`，**桥特征标记 = 0、R2 剩余数 = 0**（4B `446` / 5B `1536`）。
