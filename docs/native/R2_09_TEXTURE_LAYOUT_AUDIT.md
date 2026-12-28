# R2-09 纹理布局桥拆除：全量实测审计、独立 PC 原生 v2 规范、分页流送验证与整套原子切换方案

> **最后更新**：2026-12-20（**第 53 轮运行时 PC v2 读端接入前置、R52 断点原子发布补齐与 `lut[29]` 可选 EXE 补丁**，`6b93911`；承接 R45–R48 规范统一与 R52 主仓离线接入）
> **状态**：
> - **[R45 / R47 历史参照]** 全量 57 包实机 D3D12 审计与 11 类隔离 v2 样本双适配器（WARP Debug+GBV / RX 9070 Debug）GPU 按级读盘回读验证（`build/runs/r45_r209/`、`build/runs/r47_r209/20261220_0048_r47/`，详见 §1–§6）。
> - **[R52 主仓离线接入已完成（复审通过）]** 将唯一纯规范 [`pc_v2_layout.rs`](tools/rpf9_cooker/src/pc_v2_layout.rs) 抽为共用模块并在 [`cook_ttpf_v2.rs`](tools/rpf9_cooker/src/cook_ttpf_v2.rs) / [`main.rs`](tools/rpf9_cooker/src/main.rs#L73-L102) 实现显式非默认 `cook-ttpf-v2` / `verify-ttpf-v2`（`5e4503a`，详见 §7）。
> - **[R53 运行时读端前置已完成，待复审]** 解耦 [`pc_v2_layout.rs`](tools/rpf9_cooker/src/pc_v2_layout.rs) 至纯 POD 零 `addrlib` 供 `rpf9_cooker` / `r209_audit` / `gta6_platform` / `gta6_native` 四端共享；补齐 R52 登记的 `cook-ttpf-v2` 成品+断点一致原子发布与回滚（`fail_atomicity=5/5`）；落地 `runtime/platform`（[`pc_storage.rs`](runtime/platform/src/pc_storage.rs)）PC v2 强校验与 `GetFinalPathNameByHandleW` 路径核验、[`runtime/native/src/pc_v2_tex.rs`](runtime/native/src/pc_v2_tex.rs) + [`image.rs`](runtime/native/src/image.rs) + [`tex_cooked.rs`](runtime/native/src/tex_cooked.rs) 纯 PC v2 布局与直拷（0 逐行重打包、0 `tex_layout` 调用）、全量 `tex_layout.rs` 调用点清查（诚实保留给未切换旧 `0x50` 与 15 处 VRAM 池调用点）及 [`tools/pe_relinker/src/r2_09_pc_v2_patches.rs`](tools/pe_relinker/src/r2_09_pc_v2_patches.rs) `--pc-ttpf-v2` 可选 `0x06535364 lut[29]=57344` 补丁（默认关闭、未部署）（`6b93911`，详见 §8）。
> - **当前桥状态**：`R2-09` 保持 **`桥`**（`R2 剩余 = 2`，`bridge_guard` 桥特征标记 = `5`）；第 53 轮未启动游戏、未跑 3D/性能/GPU/WARP/预热/全量 57 包转换/打包部署或切换版本，默认 `0x50` 路径、`assets/`、原盘、硬链接与 R52 证据目录零触碰。

---

## 0. 两项硬阻塞（决定现阶段不执行全量 57 包转换或部署）

| # | 阻塞类别 | 实测事实与证据（R47 复核 `2026-12-20 00:53:52 +08:00`） | 必须获得的批准/协调 |
|---:|---|---|---|
| 1 | **全量转换批准与空间/硬链接核算** | `D:\` 清理后实测剩余 **`134.89 GiB`**（`144,837,103,616 B`，R45 曾为 `51.03 GiB`）；`C:\ 45.00 GiB`、`E:\ 644.29 GiB`、`F:\ 763.21 GiB`（不假定 `E:\`/`F:\` 写入许可）。现有 `assets/` 共 `956` 文件逻辑总计 `287.578 GiB`：57 `.ttpf` `66.382 GiB`（**57/57 `NumberOfLinks >= 2`**，与 `gta6-pc-vodkabench/assets/` 共享，单删旧目录释放 `0 B`）、EXE/DLL/PDB `0.365 GiB`（运行三件套 `0.117 GiB`）、shaders/签名 `3.390 GiB`（运行必需 `1.279 GiB`）、其余 883 个非 `.ttpf` 只读资产 `217.441 GiB`（其中 `577` 文件 / `213.671 GiB` `links >= 2`）。**同卷 `D:\` 独立版本目录物理新增预算**（对 883 个未改非 `.ttpf` 只读资产走同卷只读硬链接 = `0 B` 物理新增）：57 新 v2 `.ttpf` `66.5–68.6 GiB` + 新 EXE/DLL/shaders/清单 `1.40–3.76 GiB` + 单包 `.pc_tmp` 峰值 `3.00 GiB`（最大磁盘包 `ttdb_terrain_7_7.ttpf` `2.788 GiB`，若极端不可压缩单包回退 raw 最坏 `6.2 GiB`）+ 安全余量 `5.0–10.0 GiB` = **`78.0–83.0 GiB`**（最坏 `~86.2 GiB`），`D:\` 现有 `134.89 GiB` 余量充足；但**跨卷完全独立复制需 `~295.4–302.8 GiB`**。**空间足够不代表获准转换或部署**。 | 用户明确批准是否进入全量转换与部署，并审定目标发布卷及 §5 整套版本切换方案。 |
| 2 | **文件归属协调硬阻塞** | `tools/rpf9_cooker/src/cook_ttpf.rs` 归属启动器窗口管理范围，在获得启动器窗口的文件级修改协调确认前，不得直接改写 `tools/rpf9_cooker/`。独立审计与样本工具实现于 [`tools/r209_audit/`](tools/r209_audit/src/main.rs)（只读复用 `addrlib.rs`/`bcpack.rs`，`tools/rpf9_cooker/` 零改动）。 | 启动器窗口确认对 `tools/rpf9_cooker/src/cook_ttpf.rs` 的修改协调，及启动器/安装器同步校验 `ETPF[7] == 0x52`（`'R'`）+ `G6T2 v2` + `release_manifest`。 |

---

## 1. A.1 完整 57 包清单（含 Junction 展开）、硬链接与容量核算 `[R45 实测]`

完整逐包台账见 [`build/runs/r45_r209/_meta/ttpf_57_inventory.tsv`](build/runs/r45_r209/_meta/ttpf_57_inventory.tsv)、[`inventory_summary.txt`](build/runs/r45_r209/_meta/inventory_summary.txt)、[`audit_packs_rx9070.tsv`](build/runs/r45_r209/_meta/audit_packs_rx9070.tsv)。

### 1.1 目录与 Junction 展开
- `<repo>/build\assets_warp_w32\{data,pack}` → Junction 指向 `<repo>/assets\{data,pack}`。
- 原始只读源：`<root>/GTA6.Xbox.v1.0.2.1-CYBERLEEK\{data\ttdb,pack}`（`xbox_clean_1021_view\{data,pack}` 同指该处）。
- 精确包数：**57**（`data/ttdb = 46`，`pack = 11`），源盘与 `assets/` 1:1 完整对应。

### 1.2 容量、硬链接与解压/重烘焙空间核算表

| 项目 | 包数 | 磁盘占用 | 未压缩总字节 | 最大单包 | 硬链接与标记实测 |
|---|---:|---:|---:|---|---|
| 原始 Xbox `.ttpf`（只读） | 57 | `57.944 GiB` (`62,217,061,888 B`) | `141.180 GiB` (`151,591,378,944 B`) | `6.107 GiB` 未压缩 (`ttdb_vehicles_loose_1_1.ttpf`) | 57/57 `NumberOfLinks=1`；标记 `0x00`/无 `trailer16` |
| 现部署 `assets/` 遗留 `0x50` `.ttpf` | 57 | `66.382 GiB` (`71,277,616,384 B`) | `141.180 GiB` (`151,591,378,944 B`) | `2.788 GiB` 磁盘 (`ttdb_terrain_7_7.ttpf`) | **57/57 `NumberOfLinks=2`**（与 `<worktree>/assets\` 共享，`same_id_as_src=0`）；标记 `0x50` |
| **PC 原生 v2 独立版本目录物理新增预算（同卷 `D:\`）** | 57 新 `.ttpf` + 新二进制/shaders + 883 非 `.ttpf` 同卷只读硬链接 | **57 包 `66.5–68.6 GiB` + 二进制/shaders `1.40–3.76 GiB` + `.pc_tmp` 峰值 `3.00 GiB` + 安全余量 `5.0–10.0 GiB` = `78.0–83.0 GiB`**（跨卷完全独立复制需 `~295.4–302.8 GiB`） | **`145.929 GiB`** (`156,689,825,792 B`，较 Xbox **`+4.748 GiB` / `+3.36%`**) | **`6.144 GiB` 未压缩** (`ttdb_vehicles_loose_1_1.ttpf`，`< 8.000 GiB` ETPF 21-bit 上限) | 新 `.ttpf` 为独立文件（`NumberOfLinks=1`），标记 **`0x52` (`'R'`) + `G6T2` v2** |
| **本机磁盘可用空间（R47 复测 `2026-12-20 00:53:52 +08:00`）** | — | `C:\ 45.00 GiB` / **`D:\ 134.89 GiB`** (`144,837,103,616 B`) / `E:\ 644.29 GiB` / `F:\ 763.21 GiB` | — | — | `D:\` 同卷方案余量 **`+48.7–56.9 GiB`**（不假定 `E:\`/`F:\` 许可；**空间够不代表获准转换**） |

> 注：经 `r209_audit` 对全部 57 包完整解压 chunk 0 `ETPF` 头复核（R45），全量精确纹理总数为 **`357,115`**（`357,112` 2D + `3` 3D，`0` 1D）。

---

## 2. A.2 全量消费者、反汇编与调用方审计 `[R45 实测]`

原始扫仓与反汇编留盘：[`callers_scan.txt`](build/runs/r45_r209/_meta/callers_scan.txt)、[`r209_disasm.txt`](build/runs/r45_r209/_meta/r209_disasm.txt)、[`r209_disasm_extra.txt`](build/runs/r45_r209/_meta/r209_disasm_extra.txt)。

### 2.1 `runtime/` 全部 `tex_layout` 消费点归类（准确区分桥与已原生路径）

| 位置 | 当前行为 | 归类 | R2-09 拆除后处置 |
|---|---|---|---|
| `runtime/native/src/tex_layout.rs` (512 行) | 嵌入式 Xbox RDNA2 `addrlib`（`SW_4KB_S` / `SW_64KB_D` 块表、mip offset、tail 布局） | **桥（目标整删）** | 仅抽离纯 DXGI 格式元数据表（`block_dim`, `elem_bytes`），**整删 `tex_layout.rs`** |
| `runtime/native/src/image.rs:3210` (`gta6_native_query_sparse_tiling`, 4B #37 / 5B #102) | 替 `0x003441f0`，调用 `tex_layout` 填充 32B `SparseTilingInfo` | **桥** | 改由纯 PC 规范 `pc_v2_layout`（0 `addrlib`、0 实时 GPU 反写）直接填写 32B `SparseTilingInfo` |
| `runtime/native/src/image.rs:3548` (`gta6_native_tex_stream_alloc_info`, 4B #43 / 5B #236) | 替 `0x051fbd80`：`.rpf9` (`flags_0c & 0x80`) 已走原生 `pc_d3d12_total_bytes`，但 `.ttpf` (`flags_0c & 0x40`) 及其他调用方仍调 `tex_layout` | **桥** | 按 2.3 节 17 处调用方分流：`.ttpf` 4 KiB 与运行时解码器（`0x051fb90e`, `0x0274c561`）走原生 `GetCopyableFootprints`，15 处 VRAM 池走原生 `GetResourceAllocationInfo` |
| `runtime/native/src/tex_cooked.rs` (`build_layout_desc`, `resident_slice0_bytes`, `stage_pc_linear_subresources`, `upload_sparse_cooked_texture_timed`, `shifted_4kb_array_layout`) | 读取遗留 `0x50` `.ttpf` 时调用 `tex_layout` 计算源 mip 偏移，并对窄 mip（`< 256 B/行`）逐行重打包 | **桥** | 切至 PC 原生 v2 布局后，全部子资源直接单次连续 `memcpy` 入 `UPLOAD` 暂存（**0 逐行重打包、0 `build_layout_desc`**），VRAM 稀疏映射继续用实时适配器 `ID3D12Device::GetResourceTiling` |
| `runtime/native/src/descriptors.rs:1573` & `image.rs:3356` (`tex_mapper_init`) | 仅调用 `tex_layout::format(fmt)` 查 DXGI 格式字节数 `bpe` | **已原生（仅格式查表）** | 随纯 DXGI 格式查表保留，非布局桥 |
| `.rpf9` `grcTexture` (`LAYOUT_PC_D3D12_FOOTPRINT=0x200`), `sga::TextureMapper` (4B #38-#41), `fill_tex_copy_loc` (4B #42), `Image::Map` / `ReadbackItem` / `upload_tex2d_plane` (4B #33-#36, #44), RenderGraph RT/DSV | 已直接基于 `GetCopyableFootprints` / `GetResourceAllocationInfo` 原生运行 | **已原生（不重复计入）** | 保持不变 |
| `runtime/platform/src/pc_storage.rs` | 当前打开 `.ttpf` 时**未校验** `ETPF[7]` 版本标记与真实加载路径 | **缺失守卫（须补）** | 切换 v2 时于 `pc_ds::open_file`（及启动自检）对 `.ttpf` 强制校验 `RDS5` + `ETPF[7] == 0x52` + `G6T2 v2`，记录 `GetFinalPathNameByHandleW` 规范路径，**显式拒绝 `0x50` / `0x00` / 损坏包（零回退）** |

### 2.2 `0x003441f0` 与 `0x051fb890..0x051fbd7e`（ETPF 页表构建）硬边界反汇编实证
- **`0x003441f0` 唯一直接调用点**：`0x051fbbae`（位于 ETPF 64 KiB 稀疏分支 `0x051fbba9..0x051fbc51`）。
- **32 字节 `SparseTilingInfo` 硬上限（R46 已在 `pc_v2_layout.rs` 全部设为显式拒绝，零静默钳位）**：
  - `0x003442af`: `slots_needed = canon_num_std + (canon_num_packed > 0) < 7`（**`>= 7` 返回 0，调用方 `0x051fbbb5 -> 0x051fbd71` 触发 `int3` 崩溃**）。
  - `0x003442e8..0x00344305`: `slot[i] = (h_tiles: u8 << 24) | (w_tiles: u8 << 16) | (start_tile: u16)`，`packed_tiles` 存 `+2`（`u8 <= 255`）。
  - `0x051fbbdc..0x051fbbe9`: `[r11+0x16] = total_tiles (u16 <= 65535)`, `[r11+0x2c] = total_tiles << 16`（字节数）。
  - `0x051fbbf7..0x051fbbfe`: **`[r11+0x2a] = (tiles_per_slice << 4) as u16`**（单位 4 KiB 页 → 硬上限 **`tiles_per_slice <= 4095`**）。
  - `0x051fbc35`/`0x051fbc3f`: **`[r11+rcx*2+0x18] = (start_tile << 4) as u16`**，**`[r11+rcx*2+0x20] = (tile_count << 4) as u16`**（硬上限 **`start_tile <= 4095`**, **`tile_count <= 4095`**）。
  - `0x051fbbd4..0x051fbcdb`: 当 `ETPF m1 < canon_num_std` 时将最粗标准 mip 与尾块向上合并；**`m1 > canon_num_std` 显式拒绝**。
- **`0x051fb993..0x051fba7e`（`bit59=1` 4 KiB 多级打包立方体贴图）**：从 `hi` bits `21..40`（4 个 5-bit 索引）查 `.rdata` `0x065352f0` 32 项 LUT（原用 `0..28`，**槽 `29, 30, 31` 为未使用零槽**）。

### 2.3 `0x051fbd80`（`tex_stream_alloc_info`）全部 17 处直接调用点逐一分类

| # | 调用 RVA | 所属系统 / 函数 | 真实用途语义 | 原生 PC D3D12 目标 API |
|---:|---|---|---|---|
| 1 | `0x051fb90e` | `.ttpf` ETPF 4 KiB 小纹理构建 (`usage=8`, `flags_0c & 0x40`) | `.ttpf` 磁盘/流送线性缓冲字节大小（4 KiB 对齐） | **`GetCopyableFootprints`**（非 VRAM！） |
| 2 | `0x0274c561` | `0x0274c250` 运行时 `"DDS "` / JPEG / PNG 解码器（`usage=8`，配对 `0x00979820` + `TextureMapper`） | CPU 可写线性暂存解码缓冲字节大小 | **`GetCopyableFootprints`**（非 VRAM！） |
| 3 | `0x00164de9` | RenderGraph 纹理内存预算估算 | GPU 显存占用估算 | **`GetResourceAllocationInfo`** |
| 4 | `0x01a0db19` | RenderGraph 瞬态堆别名峰值计算 | GPU 显存占用估算 | **`GetResourceAllocationInfo`** |
| 5 | `0x025c9915` | 2-RT 池显存块分配 | 放置式 VRAM 池大小/对齐 | **`GetResourceAllocationInfo`** |
| 6–10 | `0x025dd45c/4ed/57d/614/6b6` | 5 纹理放置式显存块分配 | 放置式 VRAM 池大小/对齐 | **`GetResourceAllocationInfo`** |
| 11–16 | `0x02608b27`, `0x0260c799`, `0x0290d01c`, `0x05719d62`, `0x05b67de2`, `0x05cb56fe` | RT / UAV 放置式 VRAM 池分配 | 放置式 VRAM 池大小/对齐 | **`GetResourceAllocationInfo`** |
| 17 | `0x0327d170`（经 `0x0327d160` 供 6 处调用） | `"shadowZCM"` T6 级联阴影 VRAM 池分配 | 放置式 VRAM 池大小/对齐 | **`GetResourceAllocationInfo`** |

---

## 3. A.3 全 57 包真实 D3D12 审计 `[R45 实测]` 与 100% 独立于显卡的 PC 原生 v2 磁盘规范 `[R46 静态修订]`

R45 真实设备证据：[`audit_summary_rx9070.txt`](build/runs/r45_r209/_meta/audit_summary_rx9070.txt)、[`audit_summary_warp.txt`](build/runs/r45_r209/_meta/audit_summary_warp.txt)、[`audit_shapes_rx9070.tsv`](build/runs/r45_r209/_meta/audit_shapes_rx9070.tsv)、[`audit_shapes_warp.tsv`](build/runs/r45_r209/_meta/audit_shapes_warp.tsv)、[`hc_pre_rx9070.txt`](build/runs/r45_r209/_meta/hc_pre_rx9070.txt) / [`hc_post_rx9070.txt`](build/runs/r45_r209/_meta/hc_post_rx9070.txt)（PRE/POST `0.01/0.01 ms PASS`，均在 `WinSta0\gta6-bench`）。

### 3.1 全 57 包实测全量统计 `[R45 实测]`（`357,115` 纹理 / `792` 去重形态 / `0` D3D12 Debug 错误）
- **纹理分类**：`64KB_sparse = 39,283`（其中 2D 数组 `127`，单片 `39,156`）、`4KB_bit59_0 = 317,265`、`4KB_bit59_1 = 567`（全部 `arr=6` 多级立方体贴图）、`total_arrays = 694`。
- **维度分布**：`2D = 357,112`，`3D = 3`（`32×32×32 f10`、`32×64×32 f10`、`256×32×8 f54`，均为 4 KiB），`1D = 0`。
- **DXGI 格式（20 种）**：`BC1(71/72)=256,851`, `BC7(98/99)=77,838`, `BC3(77/78)=6,925`, `BC5(83)=6,904`, `BC4(80)=4,656`, `R8G8B8A8(28/29)=1,776`, `BC6H(95/96)=1,025`, `R16F(54)=947`, `A8(65)=121`, `B8G8R8A8(87/91)=54`, `R8(61)=8`, `RGBA16F(10/11)=8`, `BC2(74)=2`。
- **窄 mip 与非对齐**：**`298,103` 张纹理（`1,314,974` 个子资源）含窄 mip（`< 256 B/行`）**；非 4px 对齐 BC 纹理 = **`0`**；`max_w = 4096, max_h = 4096, max_arr = 64, max_mips = 12`。

### 3.2 AMD RX 9070 vs WARP 逐形态实测对比 `[R45 实测]`（含 `22` 种 / `2,102` 张 `live_std < canon_std` 差异实证）

| 对比维度（全 `792` 去重形态） | R45 实测结果 | 根因与架构结论 |
|---|---|---|
| `GetCopyableFootprints` (`total_bytes`, `RowPitch`, `Offset`) | RX 9070 vs WARP **`0 / 792`** 差异 | 100% 确定性 Microsoft D3D12 线性规范（256B 行距、512B 子资源放置对齐，末行不含行尾 padding）。 |
| `GetResourceTiling` 标准瓦片尺寸 `tile_shape (W,H,D)` | RX 9070 vs WARP **`0 / 792`** 差异 | 100% 确定性 Microsoft D3D12 标准 64 KiB 瓦片表（BC1/BC4 `512×256`、BC2/3/5/6H/7 `256×256`、8bpp `256×256`、16bpp `256×128`、32bpp `128×128`、64bpp `128×64`、128bpp `64×64`）。 |
| **D3D12 Tier 2/3 数组硬限制（`id=597`）** | 影响 `16` 形态 / `126` 纹理 | PC D3D12 规范禁止对 `ArraySize > 1` 且含子瓦片 mip 的纹理创建 `CreateReservedResource`；数组 VRAM 走 `Placed`/`Committed`（与 `tex_cooked.rs:3744` 一致），查询单片几何时固定传 `DepthOrArraySize = 1`。 |
| **RX 9070 `live_std < canon_std` 差异** | **`22` 形态 / `2,102` 纹理**（**`2,094` 单片 + `8` 数组**） | RDNA4 硬件打包尾块按单边 `mw >= tile_w` 切分，使诸如 **`2048×2048 m=10 BC1 (71/72)`**（`734+900=1,634` 张，mip 3 `256×256` 宽 `< 512` 但高 `== 256`）与 **`512×512×2/3 m=8 BC1 (71)`**（`7` 张）、**`256×256×64 m=9 BC1 (71)`**（`1` 张）在 RX 9070 上 `live_std = canon_std - 1`（硬件尾块比磁盘尾块多含 1 级）。R46 已将其纳入真实差异验证样本（见 §4.2）。 |
| **WARP `live_std > canon_std` 差异** | `77` 形态（WARP `num_packed_mips = 0`） | WARP 不打包尾块（`28,048` 张纹理若按 WARP 写磁盘将触发 `slots >= 7` `int3` 崩溃并膨胀 `+13.5 GiB`）。 |
| **`GetResourceAllocationInfo`** | `93 / 792` 形态差异 | 驱动私有 VRAM 布局对齐；仅用于 15 处 VRAM 池分配预算，绝不写入 `.ttpf`。 |

### 3.3 R46 缺口 2 修复：PC 原生 v2 磁盘布局 100% 独立于当前显卡（单一真源 [`pc_v2_layout.rs`](tools/r209_audit/src/pc_v2_layout.rs)）

R45 代码审计发现三处耦合/静默处理缺陷，已在 R46 彻底清除：
1. **清除 `main.rs:771-783` `ref_packed_tiles` GPU 反写缺陷**：R45 在 `info.num_std_mips == info.canon_num_std` 时读取了实时显卡 `info.packed_tiles` 参与 `pc_packed_pages_64k = ref_packed_tiles.max(packed_pages_need)`，导致若某款显卡返回 `packed_tiles > 1` 会静默改变磁盘尾块页数！R46 删除该逻辑，磁盘尾块页数**纯粹**由 `pc_packed_linear_bytes.div_ceil(65536)` 决定。
2. **清除 `main.rs:717-719` 依赖实时 `GetResourceTiling` `tile_shape` 算磁盘布局**：R46 在 `pc_v2_layout::d3d12_standard_tile_shape` 固化 Microsoft D3D12 标准 64 KiB 瓦片表；审计与运行时仅将实时显卡 `tshape` 及 `GetCopyableFootprints` 与该纯规范交叉核对，**任何失配立即 fail-closed 显式拒绝**（`LiveTileShapeMismatch` / `LiveFootprintMismatch`）。
3. **清除 `main.rs:753-759` 与 `v2_sample.rs:454` 的静默钳位**：R46 删除 `canon_std > 5` 静默钳位和 `entry_count.min().max(1)` 钳位；任何 `slots_needed >= 7`、`w/h_tiles > 255`、`packed_pages > 255`、`start_tile / mip_pages / slice_tiles > 4095`、`total_tiles > 65535`、`m1 > canon_num_std`、磁盘条目重叠或空洞、不支持的格式/维度（含多平面深度模板、1D 稀疏、3D BC 稀疏）、`bit59` LUT 失配或遗留 `0x50`/`0x00` 均**显式返回错误拒绝，零钳位、零补零、零回退**。

**PC 原生 v2 磁盘布局逐项输入来源总表（`audit-all`、样本写入器、样本读取器三方共用同一份 [`pc_v2_layout.rs`](tools/r209_audit/src/pc_v2_layout.rs)）**：

| 磁盘布局字段 | 精确输入来源（0 实时 GPU 输入） | 计算规则 / 约束 | 越界或不匹配处置 |
|---|---|---|---|
| **行距 `RowPitch` / 有效行长 `RowSize` / `NumRows`** | 纯 `(dim, w, h, d, mip, DXGI_FORMAT)` → `dxgi_format_spec`（`block_dim`, `elem_bytes`） | `elems_w = ceil(mw/block)`, `RowSize = elems_w * elem_bytes`, `RowPitch = align_up(RowSize, 256)`, `NumRows = ceil(mh/block)` | 不支持/深度模板/零维度 → `UnsupportedFormat` / `InvalidExtent`；实时 `GetCopyableFootprints` 失配 → `LiveFootprintMismatch` |
| **子资源线性偏移 `Offset` 与总字节数** | 纯 D3D12 规范（`512 B` 放置对齐） | `sub_exact = (NumRows * Depth - 1) * RowPitch + RowSize`；子资源间 `align_up(512)`，末子资源无尾对齐 | 与实时 `GetCopyableFootprints` 逐子资源比对，任一字段不等 → `LiveFootprintMismatch` |
| **标准 64 KiB 瓦片尺寸 `(tile_w, tile_h, tile_d)`** | 纯 Microsoft D3D12 Standard 64 KiB 规范表（`d3d12_standard_tile_shape(dim, fmt)`） | BC1/4 `512×256×1`；BC2/3/5/6H/7 `256×256×1`；2D 1/2/4/8/16B 对应 `256×256`..`64×64`；3D 非 BC 对应 `64×32×32`..`16×16×16` | `Tex1d` 稀疏或 `3D BC` 稀疏 → 拒绝；实时 `GetResourceTiling::tshape` 不等 → `LiveTileShapeMismatch` |
| **标准槽与尾块划分 `canon_num_std` / `canon_num_packed` / `slots_needed`** | 纯 `(base_w, base_h, base_d, mips)` + 规范 `tile_shape` | 自 mip `0` 起满足 `mw >= tile_w \|\| mh >= tile_h \|\| md >= tile_d` 为标准槽，余下进磁盘尾块；`slots_needed = canon_num_std + (canon_num_packed > 0)` | **`slots_needed >= 7` 直接拒绝 `TooManySlots`**（绝不静默钳位） |
| **磁盘尾块页数 `pc_packed_pages_64k` 与尾块内 mip 偏移** | 纯 `canon_num_std..mips` 的 `sub_exact` 线性字节 | 尾块内按 `512 B` 对齐顺序排布 `canon_num_std..mips`，`pc_packed_pages_64k = align512(tail_cursor).div_ceil(65536)`（无尾块为 `0`）；**永不读取显卡 `packed_tiles`** | `pc_packed_pages_64k > 255` → `PackedPagesOverflow` |
| **磁盘标准 mip 页数 `pc_std_mip_pages_64k[m]` 与片内偏移 `mip_off_in_slice`** | 纯规范瓦片网格 `(wt, ht, dt)` + 纯线性 `sub_exact` | `pages = max(wt * ht * dt, sub_exact.div_ceil(65536))`；片内尾块置偏移 `0`，标准槽自粗到细（`canon_num_std-1 ..= 0`）按 `64 KiB` 对齐向上排布 | `eff_w/ht > 255`、`start_tile/mip_pages/slice_pages > 4095`、`total_pages > 65535` → 对应硬错误拒绝 |
| **多片 64 KiB 数组 `disk_entries` 与切片顺序** | 纯 `canon_slots` + ETPF `(m0, m1)`（RAGE `0x051fbbd4..0x051fbcdb`） | `m1 < canon_num_std` 时自 `canon_num_std` 向上合并至 `m1`；磁盘按 `level-entry-major` 排布：`disk_rel_off = off_in_slice * slices`，片 `s` 位于 `disk_rel_off + s * part` | **`m1 > canon_num_std`** → `M1ExceedsCanonStd`；`validate_disjoint_full_coverage` 任一重叠/空洞 → `OverlappingOrGappedDiskEntries` |
| **4 KiB 非稀疏（`bit59=0`）与多级立方体（`bit59=1`）** | 纯 `compute_pc_copyable_footprints` + `G6T2::pc_lut32` | `align_pc_v2_4kb_span(total_bytes)`（4 KiB 对齐，`>= 0x18001` 升 64 KiB）；`bit59=1` 每移位级须严格 `pc_lut32[idx] == required_bytes && > 0` | `bit59` 查表为 0 或与纯 PC footprint 不相等 → `Bit59LutMismatch` |
| **容器强守卫与纹理区间校验** | `RDS5`（仅 `codec4 ∈ {0, 8}`）+ `ETPF[7] == 0x52` + `G6T2 v2` | 开包校验块单调完整、禁止 `BCPack`、校验每张纹理 `[u_off .. u_off + span] ⊆ [c0_end .. uncomp_total]` 且两两不重叠 | 遗留 `0x50` / 原盘 `0x00` / 截断短读 / 越界 / 重叠 → 显式 `V2RejectReason` 拒绝（零回退） |
| **设备实时 `GetResourceTiling`（`live_std`, `live_packed`, `live_packed_tiles`）** | 运行时当前显卡 `ID3D12Device::GetResourceTiling` | **仅用于显存驻留**：确定 `CreateReservedResource` 瓦片堆大小与 `UpdateTileMappings` 坐标/瓦片数（2D 数组走 `Committed`/`Placed` 规避 `id=597`）；**经 `&PcV2SparseDiskLayout` 不可变引用交叉核验，编译期与运行期均绝不可反写磁盘布局** | `reserved_ok == false` / `tile_shape` 不符 / 公共标准 mip 网格不符 → 显式拒绝 |

### 3.4 全 57 包硬边界与溢出清零核验表 `[R45 实测，RX 9070 与 WARP 双证一致；R46 移除静默钳位后待放行复跑]`

| 硬边界检查项 | 限制来源 | R45 全 57 包实测最大值 | R45 越界/截断数 |
|---|---|---:|---:|
| `slots_needed < 7` | `0x003442af` / `0x051fbd71` (`int3`) | **`6`** | **`0`** |
| `w_tiles <= 255` / `h_tiles <= 255` | 32B `SparseTilingInfo` `u8` 字段 | **`16` / `16`** | **`0` / `0`** |
| `packed_tiles <= 255` | 32B `SparseTilingInfo` `+2 u8` | **`1`** | **`0`** |
| `start_tile <= 4095` / `mip_tiles <= 4095` | `0x051fbc35`/`3f` `u16 << 4` (4 KiB) | **`86` / `<= 256`** | **`0` / `0`** |
| `slice_tiles <= 4095` | `0x051fbbfb` `u16 << 4` (4 KiB) | **`342`** | **`0`** |
| `total_tiles <= 65535` | `0x051fbbdc` `u16` | **`342`** | **`0`** |
| `ETPF m1 <= canon_num_std` | `0x051fbbd4` 合并循环 | 全部 `m1 <= canon_num_std` | **`0`** |
| `ETPF 21-bit 4 KiB 偏移 <= 0x1FFFFF` (`< 8.000 GiB`) | `ETPF hi & 0x1FFFFF` | **`6.144 GiB`** (`ttdb_vehicles_loose_1_1.ttpf`) | **`0 / 57`** |

### 3.5 证据边界严格区分（真实设备证据 vs 模拟输入单测 vs 未测显卡）
- **真实设备证据（R45 历史参照 + R47 正式复验）**：仅覆盖 **AMD RX 9070** 与 **Microsoft WARP**（R47 批次 `build/runs/r47_r209/20261220_0048_r47/`，全 57 包审计逐形态 0 差异 + 同份 `sample_pc_v2.ttpf` 11 类样本按级磁盘分页读取与 GPU 回读，含真实单片 `[10]` 与数组 `[11]` `live_std < canon_std`）。
- **模拟输入与回归单元测试（R46 + R47 位于 [`pc_v2_layout.rs`](tools/r209_audit/src/pc_v2_layout.rs#L2043-L2952)，R47 已实测 `8/8 PASS`，全 crate `28 passed; 0 failed; 2 ignored`）**：
  - `disk_layout_and_payload_invariant_across_simulated_gpus`：对 `2048×2048 m=10 BC1`、`2048×2048 m=10 BC7`、`512×512×3 m=8 BC1` 注入 5 组模拟设备 `LiveGpuTiling`（含 `live_std = canon_std - 1 / canon_std / mips` 与 **`packed_tiles = 1 / 2 / 4 / 0`**），验证磁盘页表、偏移、尾块页数（恒为 `1`）及磁盘载荷逐字节一致；
  - `simulated_incremental_paged_streaming_divergent_tail_no_premature_read`：对 `2048×2048 m=10 BC1`（模拟 `live_std=3 < canon_std=4`）验证加载磁盘尾块时绝不提前读 mip `3` 字节范围或 RDS5 块、逐级晋升、驱逐释放 CPU、再从磁盘包重读、全驱逐重装尾块仍不提前读 mip `3`；
  - `simulated_array_slice_order_and_paged_streaming`：对 `512×512×3 m=8 BC1`（模拟 `live_std=1 < canon_std=2`）以三片互异纹素图案验证 `level-entry-major` 切片顺序、按级读取、驱逐释放 CPU 与磁盘重读；
  - `reject_out_of_bounds_and_unsupported_layouts` 与 `reject_overlapping_short_read_lut_mismatch_and_legacy_packs`：验证 `slots>=7`（不钳位）、`slice_tiles>4095`、`total_tiles>65535`、`m1>canon_std`、不支持格式/维度、实时 `tile_shape`/`GetCopyableFootprints` 失配、重叠区间、短读/截断/坏 zlib、LUT 归零或偏小、`0x50` 遗留包、`0x00` 原盘、未知标记与非法 `BCPack` 编码器全部显式拒绝；
  - R47 新增回归单测：`sha256_matches_nist_vectors`、`reuse_cooked_missing_file_fails_without_creating_file`（缺文件非零退出且不生成文件）、`reuse_cooked_corrupt_or_mismatched_file_rejected_without_modifying`（损坏/描述不匹配/LUT 不匹配/长度不匹配全部拒绝且原文件长度与 SHA-256 零变动）。
  - **严格界定**：上述单测仅构成**确定性算法与模拟输入契约验证**，不等同于真实显卡硬件实测。
- **未测显卡明确声明**：**NVIDIA 与 Intel GPU 均尚未实机测试，绝不宣称已在 NVIDIA/Intel 上验证**；磁盘格式虽仅依赖跨厂商 D3D12 规范并在加载时强制交叉核验 `tile_shape` 与 `GetCopyableFootprints`，后续仍须在真实 NVIDIA/Intel 硬件上执行 `r209_audit audit-all` 与 `sample-v2` 实测。

---

## 4. A.4 隔离样本 PC 原生 v2 端到端验证

### 4.1 R45 9 类样本真实 D3D12 GPU 验证记录 `[R45 实测]`

R45 证据：[`build/runs/r45_r209/sample_v2/sample_pc_v2.ttpf`](build/runs/r45_r209/sample_v2/sample_pc_v2.ttpf)（`5,714,176 B` 磁盘 / `35,893,248 B` 未压缩 / `142` 块 / `blake3 = 2d36a4155ca7fc38`）、[`sample_v2_verify_warp_dbg_gbv.txt`](build/runs/r45_r209/sample_v2/sample_v2_verify_warp_dbg_gbv.txt)、[`sample_v2_verify_rx9070_dbg.txt`](build/runs/r45_r209/sample_v2/sample_v2_verify_rx9070_dbg.txt)。

| # | 样本类别 | 来源真实纹理 | 规格 | WARP (Debug+GBV) `[R45]` | RX 9070 (Debug, 复用同文件) `[R45]` |
|---:|---|---|---|---|---|
| 1 | 4 KiB 小纹理（窄 mip） | `ttdb_graphics.ttpf#15` | `64×64×1 m=7 BC1` | **PASS** (7 subs) | **PASS** (7 subs) |
| 2 | `bit59=1` 4 KiB 多级立方体 | `ttdb_graphics.ttpf#86` | `64×64×6 m=7 BC7` | **PASS** (全 2 级) | **PASS** (全 2 级) |
| 3 | 64 KiB 单片稀疏 | `ttdb_interiors_0_3.ttpf#2828` | `2048×2048×1 m=10 BC7_SRGB` | **PASS** (`live_std=10/91t`) | **PASS** (`live_std=4==canon_std=4`) |
| 4 | 64 KiB 多片数组 | `ttdb_graphics.ttpf#78` | `256×256×32 m=9 BC5` | **PASS** (288 subs) | **PASS** (288 subs, `live_std=1==canon_std=1`) |
| 5 | 非正方形窄 mip 稀疏 | `ttdb_interiors_1_3.ttpf#407` | `2048×512×1 m=8 BC7_SRGB` | **PASS** (`live_std=8/27t`) | **PASS** (`live_std=4==canon_std=4`) |
| 6 | 打包尾块密集稀疏 | `lighting.ttpf#25` | `1024×1024×1 m=11 BC6H` | **PASS** (`live_std=11/29t`) | **PASS** (`live_std=3==canon_std=3`) |
| 7 | 最大维度边界稀疏 | `ttdb_vehicles_loose_1_1.ttpf#399` | `4096×4096×1 m=11 BC7` | **PASS** (`live_std=11/347t`) | **PASS** (`live_std=5==canon_std=5`) |
| 8 | 未压缩窄 2D | `ttdb_graphics.ttpf#39` | `4×4×1 m=3 BGRA8` | **PASS** (3 subs) | **PASS** (3 subs) |
| 9 | 3D 体积纹理 | `ttdb_graphics.ttpf#200` | `32×64×32 m=1 RGBA16F` | **PASS** (1 sub) | **PASS** (1 sub) |
| **R45 汇总** | **9/9 + 8/8 拒绝** | — | — | **`672` subs / `77.06 MB` / `0` Debug+GBV 错** | **`608` subs / `77.03 MB` / `0` Debug 错** |

> **R45 局限（已于 R46 在代码中补齐，待放行实测）**：① R45 真卡 5 个稀疏渐进样本在 RX 9070 上全为 `live_std == canon_std`，未覆盖 `audit_shapes_rx9070.tsv` 中 `22` 种 / `2,102` 张 `live_std < canon_std` 形态；② R45 `v2_sample.rs:1218,1356,1466` 一次性将整张纹理读入 `mem_bytes` 后从 RAM 重传，未验证真正的按级磁盘分页读取、CPU 释放与驱逐后从 `.ttpf` 包重读。

### 4.2 R46 + R47 缺口 1 补齐与防假通过加固 `[R47 已在 WARP 与 RX 9070 实测通过，证据见 §6]`

已在 [`tools/r209_audit/src/v2_sample.rs`](tools/r209_audit/src/v2_sample.rs)、[`tools/r209_audit/src/main.rs`](tools/r209_audit/src/main.rs) 与 [`tools/r209_audit/src/pc_v2_layout.rs`](tools/r209_audit/src/pc_v2_layout.rs) 落实以下改造与防假通过加固：
1. **保留原 9 类样本，新增 2 类真实差异样本（共 `11` 类）**：
   - **`[10] sparse_64kb_divergent_2k_bc1`**：实选 `data/ttdb/interiors/ttdb_interiors_0_3.ttpf#3570`（`2048×2048×1 m=10 BC1 fmt=71`，`canon_std=4`，RX 9070 实测 `live_std=3`，硬件尾块多含 mip `3`）。
   - **`[11] sparse_64kb_divergent_array_bc1`**：实选 `data/ttdb/peds/ttdb_peds_1_3.ttpf#1011`（`512×512×2 m=8 BC1 fmt=71`，`canon_std=2`，RX 9070 实测 `live_std=1`，`m1=1` 含 2 个 `level-entry-major` 磁盘条目），同步覆盖多片切片顺序与按级读取。
   - **严禁硬编码设备结果**：运行时动态调用 `ID3D12Device::GetResourceTiling` 并通过 `validate_live_gpu_compat` 实时记录 `canon_std`、`live_std`、`relation` 与 `extra_hw_tail_mips`。
2. **级别对齐 RDS5 分块 + 真正按级磁盘分页流送 + 编译期真值隔离（R47 加固）**：
   - 写入 `sample_pc_v2.ttpf` 时严格按每个磁盘流送级边界切分 RDS5 块；写入完成后**显式 `drop` 全部烘焙期 RAM 载荷与块切片**，`--reuse-cooked` 模式更是根本不构造任何烘焙载荷且缺文件直接非零退出不创建文件、损坏或元数据不匹配直接拒绝且不改写原文件。
   - 参考真值由 `mod oracle_isolation` 中的 `SampleOracle`/`LevelOracle` 私有封装（仅暴露 `verify_sub` 供 GPU 回读后比对，编译期禁止上传路径读取 `tight_bytes`）；坏包构造严格后置于全部 11 纹理读测完成之后；流式 SHA-256 完整性校验独立分步执行，在读取前、后核验 `sample_pc_v2.ttpf` 字节长度与 SHA-256 零变动。
   - 读取端**彻底移除**旧 `v2_sample.rs:1218,1356,1466` 整张预读，改由 [`PagedDiskStreamTracker`](tools/r209_audit/src/pc_v2_layout.rs#L1501-L1705) + `read_v2_range_traced` 逐级读盘、晋升、降级/驱逐释放 CPU、磁盘重读并回读有效纹素/BC 块（排除 padding），输出包含应用级 `file_read_ranges` 与 `file_bytes_read` 的 `sample_v2_stream_trace_<tag>.tsv`（**明确声明：证据覆盖的是应用发起的 `File::open+seek+read_exact` 文件读取，不宣称绕过操作系统页缓存**）。
3. **Debug Layer / GBV / `ID3D12InfoQueue` 真实启用硬核实（R47 加固）**：
   - 请求 `--d3d12-debug` 时强制校验 `D3D12GetDebugInterface` + `ID3D12DebugDevice` + `ID3D12InfoQueue` 主动 `AddApplicationMessage(D3D12_MESSAGE_SEVERITY_ERROR)` 回环自检通过且 `discarded=0`、`allowed==total`；请求 `--gbv` 时强制经 `ID3D12DebugDevice1::GetDebugParameter(GPU_BASED_VALIDATION_SETTINGS)` 与 `ID3D12DebugCommandList1::GetDebugParameter(GPU_BASED_VALIDATION_SETTINGS)` 双端核实 `ShaderPatchMode != NONE`（WARP 实测均为 `2`，`MaxMessagesPerCommandList=1024`），任一不可用直接非零报错。

---

## 5. R46 缺口 3 修订：整套独立版本目录原子切换、回滚、防混装与真实加载路径核实方案（本轮不执行切换）

> **废除旧方案声明**：**正式删除第 45 轮本文档原第 168 行“逐包 unlink 旧硬链接 → 原子 move 新 v2 文件”的做法。** 原因：逐包 `unlink + move` 跨越 57 次独立文件系统操作，**不是原子切换**——任意一次中途中断、断电、磁盘满或文件占用都会在 `assets/` 内留下半 `0x52` / 半 `0x50` 的损坏混合资产，且 EXE/DLL 与 57 包不同步切换会直接引发二进制与资产格式错配。

### 5.1 独立版本目录整套交付架构（EXE + DLL + 57 包 + 版本清单作为不可分割的一套）

将每一个完整可运行版本封装为**不可变的独立版本目录**（现有遗留 `0x50` 目录 `<repo>/assets\` 与 `<worktree>/assets\` 全程零修改、零解链）：

```text
<ApprovedVolume>\GTA6_Releases\
├── v1_legacy_0x50\                    # 旧版完整不动（或直接保留既有 <repo>/assets\ 只读不变）
│   ├── gta6pc.exe / gta6_native.dll / gta6_platform.dll   (pre-r209-cutover)
│   ├── data\ttdb\*.ttpf (46) + pack\*.ttpf (11)           (0x50 遗留，NumberOfLinks=2 不触碰)
│   └── release_manifest.json          (format="pc_v1_0x50")
├── r209_v2_<YYYYMMDD_gitsha>.staging\ # 离线烘焙与校验期临时目录；绝不对外可见
└── r209_v2_<YYYYMMDD_gitsha>\         # 100% 校验通过后由 .staging 重命名为不可变发布目录
    ├── gta6pc.exe                     # 含 R2-09 补丁 + pe_relinker 0x065352f0 lut[29]=57344
    ├── gta6_native.dll                # 整删 tex_layout.rs，纯 pc_v2_layout + 零重打包上传
    ├── gta6_platform.dll              # 强制 ETPF[7]==0x52 + G6T2 v2 守卫 + GetFinalPathNameByHandleW 日志
    ├── data\ttdb\*.ttpf (46)          # 新建独立文件 (NumberOfLinks=1, ETPF[7]=0x52, G6T2 v2)
    ├── pack\*.ttpf (11)               # 新建独立文件 (NumberOfLinks=1, ETPF[7]=0x52, G6T2 v2)
    ├── shaders.rpf / shaders.w32.rpf / pc_rpf9_signatures.tsv / 其余非 ttpf 只读游戏资产
    └── release_manifest.json          # 整套清单（状态 COMMITTED，仅在全部校验通过后最后一步原子落盘）
```

- **`release_manifest.json` 必须包含**：`bundle_id`、`format_version = "pc_v2_0x52"`、`git_commit`、`state = "COMMITTED"`，以及 **EXE、两份 DLL、全部 57 个 `.ttpf`、着色器包与签名表** 的相对路径、精确字节数、SHA-256 哈希，外加每份 `.ttpf` 的 `etpf_marker = "0x52"`、`g6t2_ver = 2`、`tex_count`、`pc_lut32` 摘要。
- **单一入口原子选择整套版本**：
  - 仅在 `r209_v2_<id>\` 内全部文件通过完整校验、写出 `release_manifest.json`（`COMMITTED`），**且隔离候选通过 WARP 75s Debug+GBV（`total=0`）+ RX 9070 全 3D 路线与 `t51.0s` 回归帧验收后**，才通过**唯一切换入口**切换激活版本：
    - **方式 A（推荐，同卷单目录指针）**：在目标发布根维护单一版本指针文件 `active_release.json`（通过同目录 `active_release.json.tmp` 写盘 + `FlushFileBuffers` + `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` 单次原子替换），所有手玩与自动化入口均读取该单一指针定位完整的 `ReleaseDir`（统一推导出 `EXE`、`DLL`、工作目录与 `GTA6_ASSETS_DIR`）；
    - **方式 B（同卷单目录 Junction 切换）**：在单次停机窗口将单一顶层目录 Junction（如 `active_assets`）指向 `r209_v2_<id>`，同样一次切换整套 `EXE + DLL + 57 包 + 清单`。
  - **绝不允许**单独替换 `gta6pc.exe`/`gta6_native.dll` 而保留旧 `0x50` 包，也绝不允许逐个替换 `.ttpf`。

### 5.2 跨卷暂存（例如 `E:\` → `D:\`）与同卷发布的本质区别（不假定已有其他盘写入许可）

> **许可前提**：现阶段**未获得**写入 `E:\` 或 `F:\` 的授权；下述分析仅用于供用户决策，未经明确批准不向 `E:\`/`F:\` 写任何字节。

| 维度 | 跨卷暂存（如在获批的 `E:\` 烘焙后搬回 `D:\`） | 同卷发布（烘焙目录与激活指针位于同一 NTFS 卷） |
|---|---|---|
| **目录移动/重命名原子性** | **不原子！** Windows 跨卷 `MoveFile`/`Move-Item` 实际执行「逐文件拷贝 + 删除」，耗时长且中途断电即半成品 | **`O(1)` 原子元数据切换**：同卷 `staging -> r209_v2_<id>` 重命名与 `active_release.json` 替换均为单次 NTFS 元数据操作 |
| **目标卷空间需求** | 跨卷完全独立复制全部 956 文件（含 883 个非 `.ttpf` 资产 `217.441 GiB`，NTFS 硬链接不可跨卷）+ 57 新 v2 `.ttpf` `68.6 GiB` + `.pc_tmp` `3.0 GiB` + 安全余量 `5.0–10.0 GiB` ≈ **`295.4–302.8 GiB`**；若搬回 `D:\` 保留旧目录，仍须满足同卷空间 | 同卷 `D:\` 对 883 个未改非 `.ttpf` 只读资产（`217.441 GiB`）建只读 NTFS 硬链接（`0 B` 物理新增），新增物理占用为 **57 新 v2 `.ttpf` `66.5–68.6 GiB` + 新 EXE/DLL/shaders/清单 `1.40–3.76 GiB` + `.pc_tmp` 峰值 `3.00 GiB` + 安全余量 `5.0–10.0 GiB` = `78.0–83.0 GiB`**（最坏 raw 临时包 `~86.2 GiB`）；`D:\` 于 `2026-12-20 00:53:52 +08:00` 实测剩余 **`134.89 GiB`**（余量 `+48.7–56.9 GiB`，**不代表获准转换**） |
| **防混装能力** | 跨卷复制必须落入目标卷的 `.staging\` 目录，**严禁**直接往现役 `assets\` 覆写；复制完毕后仍须在目标卷重做全套 SHA-256 校验再走同卷单一入口切换 | 天然在同一卷内完成「`.staging\` 烘焙 → 全套校验 → 重命名不可变目录 → 单一入口切换」，零半套窗口 |

### 5.3 五类故障场景防混装与回滚保障矩阵

| 故障场景 | 隔离与防混装机制 | 旧版本状态与恢复动作 |
|---|---|---|
| **1. 烘焙中途中断（Ctrl-C / 崩溃 / 断电）** | 离线工具仅写入 `r209_v2_<id>.staging\`（单包先写 `.pc_tmp` 再同目录重命名），`release_manifest.json` 尚未写出 `COMMITTED`，激活入口未改动 | 旧版本 100% 未触碰；删除或清理 `.staging\` 即可重试，绝不会出现半 `0x50`/半 `0x52` 目录 |
| **2. 磁盘空间不足** | 烘焙启动前调用 `GetDiskFreeSpaceExW` 硬检查可用空间 `>= 76.6 GiB`（不足直接拒绝启动，0 字节写入）；若运行中因外部写入突发空间耗尽，仅 `.staging\` 写盘失败并清理 `.pc_tmp`，绝不触发切指针 | 旧版本 100% 未触碰；激活入口仍指向旧版 |
| **3. 完整性 / 哈希 / 格式校验失败** | 独立校验阶段逐一核查：57/57 `.ttpf` 完整存在（无缺无多）、全量 `open_and_validate_pc_v2_ttpf` 通过（`RDS5`+`0x52`+`G6T2 v2`+无重叠+LUT 全匹配）、EXE/DLL/57 包 SHA-256 与清单 100% 一致；任一失败禁止写 `COMMITTED` 且禁止切换 | 旧版本 100% 未触碰；不切换激活入口 |
| **4. 切换后启动失败或运行期混装风险** | **双层运行期硬守卫（零回退）**：① `gta6_platform.dll`（`pc_storage.rs`）启动时读取当前目录 `release_manifest.json` 校验 `bundle_id`/`format_version == "pc_v2_0x52"` 并核对 EXE/DLL 同源；② `pc_ds::open_file` 打开任意 `.ttpf` 强制校验 `ETPF[7] == 0x52` + `G6T2 v2`，遇 `0x50` / `0x00` / 损坏包立即记录致命日志并退出，**绝不静默降级或混用旧包** | 立即切回旧版本指针（见场景 5），留存完整崩溃/拒绝日志定位 |
| **5. 主动或异常回滚至旧版本** | 切换前先打 git tag `pre-r209-cutover`，且旧版目录（`assets/` 遗留 `0x50` 与 `gta6-pc-vodkabench/assets/` 全部 57 条硬链接）在新版正式稳态验收完成前**原封不动保留**；回滚只需将单一入口（`active_release.json` 或顶层 Junction）原子切回旧版目录 | 单次 `O(1)` 原子切回即同时恢复旧 EXE + 旧 DLL + 旧 57 包，零重拷、零重连硬链接、零二进制/资产混装 |

### 5.4 实际加载路径硬核实协议（防止跑测脚本静默重设 `assets/`）

**静态核查发现的真实风险点**（[`tools/bench/run_teleport_run.ps1`](tools/bench/run_teleport_run.ps1#L288-L350)）：
- 第 `288–289` 行硬编码 `$AssetsDir = Join-Path $RepoRoot "assets"` 并设 `$env:GTA6_ASSETS_DIR = $AssetsDir`；
- 第 `303` 行默认 `$exeFile = Join-Path $AssetsDir "gta6pc.exe"`；
- 第 `321 & 323` 行执行 `Set-Location $AssetsDir` 与 `-WorkingDirectory $AssetsDir`——即使调用方试图经 `-ExtraEnv @{ GTA6_ASSETS_DIR = ... }` 覆盖环境变量，默认 EXE 路径、Windows DLL 搜索顺序（EXE 目录优先）及当前工作目录仍指向 `<repo>/assets\`！
- 第 `315 & 349` 行还会读写仓库根 `build\WARP_ONLY`。

**解阻实施全量候选验收前必须补齐的路径核实闭环（R46 不修改正式脚本/runtime，此处定稿规范）**：
1. **脚本单源入参**：在隔离验收脚本（或解阻后为 `run_teleport_run.ps1` 增加显式 `-ReleaseDir` 参数）中，要求 `$AssetsDir`、`$env:GTA6_ASSETS_DIR`、`$exeFile`、`-WorkingDirectory` **全部**从同一个 `-ReleaseDir` 派生，并启动前硬断言 `$exeFile` 的规范路径位于 `$ReleaseDir` 内（否则拒绝启动，绝不回落至仓库默认 `assets/`）。
2. **运行时 OS 级真实路径落盘（`GetFinalPathNameByHandleW`）**：在 `gta6_platform.dll`（`pc_storage.rs`）与 `gta6_native.dll` 初始化及 `pc_ds::open_file` 打开每个 `.ttpf` 时，对打开后的 Win32 文件句柄/模块路径调用 `GetFinalPathNameByHandleW`（展开一切 NTFS Junction / symlink！），写入日志：
   - `[BUNDLE_PATH] exe=<final_path> native_dll=<final_path> platform_dll=<final_path> assets_root=<final_path> manifest_bundle_id=<id>`；
   - `[TTPF_OPEN] rel=<name> final_path=<final_path> marker=0x52 g6t2_ver=2`（若 `final_path` 不以预期 `assets_root` 规范前缀开头，或 `marker != 0x52`，直接 fail-closed 报错中止！）。
3. **跑后自动断言**：验收脚本解析 `gta6pc.log` / `gta6_native.log`，强制确认：
   - `exe` / `gta6_native.dll` / `gta6_platform.dll` / `assets_root` / 全部已打开 `.ttpf` 的 `final_path` 100% 落于目标候选 `r209_v2_<id>\` 下；
   - 指向旧 `<repo>/assets\` 或 `<worktree>/assets\` 的打开次数严格等于 **`0`**。

---

## 6. 第 47 轮隔离实测结果、真实命令、原始证据与后续协调清单

### 6.1 第 47 轮实测批次与真实命令（`B = <repo>/build\runs\r47_r209\20261220_0048_r47`）

- **只读输入路径**：`SRC = <workspace>/ref\xbox_clean_1021_view`（57 源包），`OLD = <repo>/assets`（仅用于 `[R1]` 旧 `0x50` 拒绝验证，零修改）。
- **排队与隐藏桌面**：全部步骤经 `<gpu-queue>/queue.ps1 -Run -Owner native-port` 排队；全部 D3D12 与体检子进程（共 9 次进程启动）均经 `tools/bench/hidden_desktop.ps1` 运行于 `WinSta0\gta6-bench`（完整留盘 [`hidden_desktop.log`](build/runs/r47_r209/20261220_0048_r47/hidden_desktop.log)，9/9 条均核验 `desktop='WinSta0\gta6-bench' input_desktop='Default' verified=HDESK+PEB`）。
- **构建与单测（零警告，全通过）**：
  - `cargo build --release --offline --locked -p r209_audit --target-dir <repo>/build\runs\r47_r209\20261220_0048_r47\target` → `BUILD_EXIT=0`（[`01_cargo_build.log`](build/runs/r47_r209/20261220_0048_r47/01_cargo_build.log)）
  - `cargo test --release --offline --locked -p r209_audit --target-dir <repo>/build\runs\r47_r209\20261220_0048_r47\target -- --nocapture` → `TEST_EXIT=0`，**`28 passed; 0 failed; 2 ignored`**（含 `pc_v2_layout::tests` **8/8 PASS**，[`02_cargo_test.log`](build/runs/r47_r209/20261220_0048_r47/02_cargo_test.log)）
  - **唯一被测发布程序**：`<repo>/build\runs\r47_r209\20261220_0048_r47\target\release\r209_audit.exe`（`1,397,248 B`，SHA-256 **`1d90b727acdb11c9666a70dca1f375e81d35b7a0afedb8f4d22a2ade23c46f2c`**）
  - **CLI `--reuse-cooked` 缺文件回归**：对不存在目录 `cli_reuse_missing_test` 执行 `sample-v2 ... --reuse-cooked` → **`CLI_REUSE_MISSING_EXIT=1`**、`FILE_EXISTS=False`、`DIR_EXISTS=False`（[`02b_cli_reuse_missing.log`](build/runs/r47_r209/20261220_0048_r47/02b_cli_reuse_missing.log)）。
- **WARP 先行（Debug + GBV，均 `ExitCode=0`）**：
  - `r209_audit.exe audit-all --src-root <workspace>/ref\xbox_clean_1021_view --out-dir ...\20261220_0048_r47\_meta --tag warp --warp --d3d12-debug` → `ExitCode=0`，`Microsoft Basic Render Driver (ven=0x1414 dev=0x008c software=true)`，`debug_active=true iq_verified=true iq_stored=0 iq_discarded=0 debug_errors=0`，`57` 包 / `357,115` 纹理 / `792` 形态，`0` 边界溢出（[`03_warp_audit_all.log`](build/runs/r47_r209/20261220_0048_r47/03_warp_audit_all.log)、[`audit_summary_warp.txt`](build/runs/r47_r209/20261220_0048_r47/_meta/audit_summary_warp.txt)）。
  - `r209_audit.exe sample-v2 --src-root <workspace>/ref\xbox_clean_1021_view --legacy-assets-root <repo>/assets --out-dir ...\20261220_0048_r47\sample_v2 --tag warp_dbg_gbv --warp --d3d12-debug --gbv` → `ExitCode=0`，**`debug_active=true gbv_active=true gbv_dev_patch_mode=2 gbv_dev_max_msgs_per_cl=1024 gbv_cl_patch_mode=2 info_queue_verified=true iq_stored=0 iq_discarded=0 d3d12_debug_errors=0`**，**`samples=11/11 PASS`**（`1,658` subs / `105,609,668` valid B / `56` paged stages）、**`reject_cases=11/11 PASS`**、**`extra_reuse_checks=2/2 PASS`**（[`04_warp_sample_v2.log`](build/runs/r47_r209/20261220_0048_r47/04_warp_sample_v2.log)、[`sample_v2_verify_warp_dbg_gbv.txt`](build/runs/r47_r209/20261220_0048_r47/sample_v2/sample_v2_verify_warp_dbg_gbv.txt)、[`sample_v2_stream_trace_warp_dbg_gbv.tsv`](build/runs/r47_r209/20261220_0048_r47/sample_v2/sample_v2_stream_trace_warp_dbg_gbv.tsv)）。
- **RX 9070 真卡两趟独立实测（每趟独立 PRE/POST `gpu_healthcheck 100`，均 `ExitCode=0`）**：
  - **第 1 趟（`audit-all`）**：PRE [`hc_pre_rx9070_audit.txt`](build/runs/r47_r209/20261220_0048_r47/_meta/hc_pre_rx9070_audit.txt) `0.01 ms PASS` → `r209_audit.exe audit-all --src-root <workspace>/ref\xbox_clean_1021_view --out-dir ...\20261220_0048_r47\_meta --tag rx9070 --d3d12-debug` `ExitCode=0`（`AMD Radeon RX 9070 ven=0x1002 dev=0x7550 software=false`, `debug_active=true iq_verified=true iq_stored=0 iq_discarded=0 debug_errors=0`, `57` 包 / `357,115` 纹理 / `792` 形态, `live_std < canon_std: 22 shapes / 2,102 tex [single=2,094, array=8]`）→ POST [`hc_post_rx9070_audit.txt`](build/runs/r47_r209/20261220_0048_r47/_meta/hc_post_rx9070_audit.txt) `0.01 ms PASS`（[`05_rx9070_audit_all.log`](build/runs/r47_r209/20261220_0048_r47/05_rx9070_audit_all.log)、[`audit_summary_rx9070.txt`](build/runs/r47_r209/20261220_0048_r47/_meta/audit_summary_rx9070.txt)）。
  - **第 2 趟（`sample-v2 --reuse-cooked` 复用 WARP 同份样本）**：PRE [`hc_pre_rx9070_sample.txt`](build/runs/r47_r209/20261220_0048_r47/sample_v2/hc_pre_rx9070_sample.txt) `0.01 ms PASS` → `r209_audit.exe sample-v2 --src-root <workspace>/ref\xbox_clean_1021_view --legacy-assets-root <repo>/assets --out-dir ...\20261220_0048_r47\sample_v2 --tag rx9070_dbg --d3d12-debug --reuse-cooked` `ExitCode=0`（`debug_active=true iq_verified=true iq_stored=0 iq_discarded=0 d3d12_debug_errors=0`，**`samples=11/11 PASS`**，**`divergent_live_lt_canon_verified=2 (single=1, array=1)`**，`1,671` subs / `105,664,276` valid B / `58` paged stages，**`reject_cases=11/11 PASS`**，**`extra_reuse_checks=2/2 PASS`**）→ POST [`hc_post_rx9070_sample.txt`](build/runs/r47_r209/20261220_0048_r47/sample_v2/hc_post_rx9070_sample.txt) `0.01 ms PASS`（[`06_rx9070_sample_v2.log`](build/runs/r47_r209/20261220_0048_r47/06_rx9070_sample_v2.log)、[`sample_v2_verify_rx9070_dbg.txt`](build/runs/r47_r209/20261220_0048_r47/sample_v2/sample_v2_verify_rx9070_dbg.txt)、[`sample_v2_stream_trace_rx9070_dbg.tsv`](build/runs/r47_r209/20261220_0048_r47/sample_v2/sample_v2_stream_trace_rx9070_dbg.tsv)）。
- **同份样本文件五点路径/长度/SHA-256 全一致证据**：
  - 路径：`<repo>/build\runs\r47_r209\20261220_0048_r47\sample_v2\sample_pc_v2.ttpf`
  - 长度：**`8,212,224 B`**，SHA-256：**`82aebbce8e47f5c35af14cb57badcacdd27481b844288bb14dbfb3b7d097eadd`**（WARP 烘焙后工具内校验 + PowerShell 独立校验 + RX 9070 复用前 PowerShell 与工具内校验 + RX 9070 复用后工具内与 PowerShell 校验均逐字一致，`unchanged=true`）。
- **两端全形态交叉比对证据（[`shapes_diff_rx9070_vs_warp.txt`](build/runs/r47_r209/20261220_0048_r47/_meta/shapes_diff_rx9070_vs_warp.txt)、[`shapes_live_tiling_diffs.tsv`](build/runs/r47_r209/20261220_0048_r47/_meta/shapes_live_tiling_diffs.tsv)）**：
  - `rx9070_rows=792 (dups=0, tex=357,115)` vs `warp_rows=792 (dups=0, tex=357,115)`，`missing=0 / 0`，`audit_packs_tsv_byte_identical=True`；
  - 全部纯 PC v2 磁盘列（`count`, `copyable_bytes`, `tile_w/h/d`, `canon_std`, `canon_packed`, `pc_packed_bytes`, `pc_packed_t`, `pc_slice_t`, `pc_total_t`, `slots_needed`, `max_wt`, `max_ht`, `max_start_t`）**`0 / 792` 差异**；
  - 仅设备实时列单列存在预期硬件差异：`raw_d3d_{tiles,std,packed,packed_t}` `77 / 792`（WARP `packed=0`）、`alloc_size` `93 / 792`（驱动私有 VRAM 对齐）。
- **真卡差异样本按级读盘与防提前访问关键实证（[`sample_v2_stream_trace_rx9070_dbg.tsv`](build/runs/r47_r209/20261220_0048_r47/sample_v2/sample_v2_stream_trace_rx9070_dbg.tsv#L46-L65)）**：
  - **`[10]` `2048×2048×1 m=10 BC1 fmt=71`（RX 9070 `live_std=3 < canon_std=4`，`extra_hw_tail=3..4`）**：
    - `step 0 LOAD_DISK_TAIL (lv=4)`: 仅读 `req=[35893248..35958784)`、块 `148`（文件 `5711872..5720576`, `8,704 B`），`cpu_res=65,536 B`，`resident_mips=[4..9]`，回读 `6 subs / 10,920 valid B PASS`（**块 `149`/mip `3` 零访问**）；
    - `step 1 PROMOTE_EXTRA_HW_TAIL_MIP (lv=3)`: 才读 `req=[35958784..36024320)`、块 `149`（文件 `5720576..5746944`, `26,368 B`），`cpu_res=131,072 B`，回读 `7 subs / 43,688 valid B PASS`；
    - `steps 5–6 DEMOTE_EVICT (lv=0,1)` 释放 CPU `2,883,584 -> 786,432 -> 262,144 B`（`file_bytes=0`），`steps 7–8 RELOAD_FROM_DISK (lv=1,0)` 重新读盘块 `151..160` 复原 `10 subs / 2,796,200 valid B PASS`；
    - `steps 9–13 FULL_EVICT_ALL` 全部显存解绑且 CPU 归 `0 B` → `step 14 RELOAD_TAIL_ONLY_AFTER_FULL_EVICT (lv=4)` 仅读块 `148`（`8,704 B`）回读 `6 subs / 10,920 valid B PASS`（**再次证实块 `149`/mip `3` 零提前访问**）→ `step 15 RELOAD_EXTRA_HW_TAIL_MIP (lv=3)` 再读块 `149`（`26,368 B`）回读 `7 subs / 43,688 valid B PASS`。
  - **`[11]` `512×512×2 m=8 BC1 fmt=71` 数组（RX 9070 `live_std=1 < canon_std=2`，`entries=2`）**：
    - `step 0 ARRAY_LOAD_COARSE (entry=1)`: 仅读块 `161`（文件 `8082944..8120832`, `37,888 B`），`cpu_res=262,144 B`，回读 `14 subs / 87,376 valid B PASS`；
    - `step 1 ARRAY_PROMOTE_ENTRY (entry=0)`: 读块 `162`（文件 `8120832..8212224`, `91,392 B`），`cpu_res=524,288 B`，回读 `16 subs / 349,520 valid B PASS`；
    - `step 2 ARRAY_EVICT_FINE (entry=0)` CPU 降至 `262,144 B` → `step 3 ARRAY_RELOAD_FINE_FROM_DISK (entry=0)` 重读块 `162` 上传至全新 `Committed` 资源回读 `16 subs / 349,520 valid B PASS`。

### 6.2 后续真正进入全量 57 包转换前的空间预算与 `cook_ttpf.rs` 协调事项（现阶段不执行）
1. **容量实测预算（`2026-12-20 00:53:52 +08:00`，空间够不代表获准转换）**：
   - `D:\` 现剩余 **`134.89 GiB`**（`144,837,103,616 B`），`C:\ 45.00 GiB`、`E:\ 644.29 GiB`、`F:\ 763.21 GiB`（不假定 `E:\`/`F:\` 许可）；
   - 同卷 `D:\` 独立版本目录（883 个未改非 `.ttpf` 资产 `217.441 GiB` 走同卷只读硬链接 = `0 B` 新增）：57 新 v2 `.ttpf` `66.5–68.6 GiB` + 新 EXE/DLL/shaders/清单 `1.40–3.76 GiB` + 单包 `.pc_tmp` 峰值 `3.00 GiB` + 安全余量 `5.0–10.0 GiB` = **`78.0–83.0 GiB`**（最坏 raw 临时包 `~86.2 GiB`）；跨卷完全独立复制需 **`~295.4–302.8 GiB`**；
   - 旧 57 包 `0x50`（`66.382 GiB`）因 57/57 为 `NumberOfLinks >= 2`（与 `gta6-pc-vodkabench/assets/` 共享），单删一处释放 `0 B`，仅双处均下线后方可回收。
2. **`tools/rpf9_cooker/src/cook_ttpf.rs` 文件归属与接入前置（R47 历史记录 + R48 统一更新）**：
   - *R47 历史记录*：原归属分离的启动器窗口，需跨窗口文件级协调确认后再合入。
   - **R48 更新（`5c54097` / `f067e91`）**：`tools/rpf9_cooker/src/cook_ttpf.rs`（含 `perf` 流水线加速 + `master` `ab6bf14` `bit59` 完整保留、`0x50` 未切）与 `tools/installer/Program.cs` 已统一归属单仓 `master` 维护，不再依赖分离启动器窗口协调；**现已具备在 `master` 接入 PC v2 离线烘焙与校验代码的前置条件**，但全量 57 包转换、版本部署与旧盘替换仍须另获明确批准（且 NVIDIA/Intel 实机仍未验证）。
   - 接入范围（获批后执行）：将 `pc_v2_layout` 纯规范抽为共享模块/接入 `cook_ttpf.rs` 产出 `ETPF[7]=0x52` + `G6T2 v2` + `pc_lut32` + 级别对齐 RDS5 块 + `release_manifest.json`（只读原盘、写新文件不覆盖硬链接）；
   - 启动器/安装器同步：同步升级 `master` `tools/installer/Program.cs` 对 `ETPF[7]==0x52` + `G6T2 v2` + 单一版本入口 `active_release.json` 的识别与完整性校验；
   - 并行协同项：获批解阻后再同步 `tools/pe_relinker`（1 条 4B `.rdata` 补丁 `0x065352f0 lut[29]=57344`）、`runtime/platform/src/pc_storage.rs`（强校验 `0x52` + `GetFinalPathNameByHandleW` 路径核验）与 `runtime/native`（切至纯 PC v2 并整删 `tex_layout.rs` `-512` 行）。

---

## 7. 第 52 轮：主仓转换器共享规范接入与显式非默认 PC v2 离线小样实证（`5e4503a`，`build/runs/r52_r209_offline/20261220_r52`）

1. **单一布局真源共享**：将原 `tools/r209_audit/src/pc_v2_layout.rs` 迁至 [`tools/rpf9_cooker/src/pc_v2_layout.rs`](tools/rpf9_cooker/src/pc_v2_layout.rs)，由 `tools/rpf9_cooker` 与 `tools/r209_audit`（经 `#[path]`）共用同一份零 GPU 依赖纯计算与校验代码，补充共享 `alloc_pc_v2_lut_slot`、`sparse_level_chunk_spans`、`write_pc_v2_ttpf_archive_with_level` 以及 `open_and_validate_pc_v2_ttpf` 的精确尾长与 `trailer16` 一致性检查。
2. **主仓显式非默认离线入口（[`cook_ttpf_v2.rs`](tools/rpf9_cooker/src/cook_ttpf_v2.rs)、[`main.rs:73-102,475-529`](tools/rpf9_cooker/src/main.rs#L73-L102)）**：
   - `rpf9_cooker cook-ttpf-v2 <SRC> <DST> [--level 1] [--threads 6] [--checkpoint-file <PATH>] [--checkpoint-token <TOKEN>]`：仅接收未改动原始 Xbox `0x00` 源，先写 `<DST>.v2_tmp` 并经独立读端校验通过后原子发布与写独立断点；失败清理 `.v2_tmp`、不发布/不覆写目标、不写断点；默认 `cook-ttpf` / `cook-all-ttpf` 与 `0x50` 校验/续转保持原样。
   - `rpf9_cooker verify-ttpf-v2 <COOKED_V2> [--orig <ORIG_XBOX_TTPF>] [--report-out <PATH>]`：独立重开文件校验结构、`ETPF[7]==0x52`、`G6T2 v2`、`pc_lut32`、按流送级对齐的 RDS5 块、偏移/页数/对齐/区间覆盖与零填充，并在提供 `--orig` 时逐级/片/行核对全部有效载荷。
3. **同批次离线实测结果（`build/runs/r52_r209_offline/20261220_r52/`，全经 `<gpu-queue>/queue.ps1`，0 GPU / 0 触碰原盘与 `assets/`）**：
   - 离线锁定构建（[`01_cargo_build.log`](build/runs/r52_r209_offline/20261220_r52/01_cargo_build.log)）：`rpf9_cooker` + `r209_audit` **0 警告 0 错**（`rpf9_cooker.exe` SHA-256 `e68a18e58fb93f14...`，`r209_audit.exe` SHA-256 `0c44d195fe4ea591...`）。
   - 单测与真实 CLI 端到端（[`02_r209_audit_tests.log`](build/runs/r52_r209_offline/20261220_r52/02_r209_audit_tests.log)、[`03_rpf9_cooker_unit_tests.log`](build/runs/r52_r209_offline/20261220_r52/03_rpf9_cooker_unit_tests.log)、[`04_r52_cli_e2e.log`](build/runs/r52_r209_offline/20261220_r52/04_r52_cli_e2e.log)、[`05_standalone_cli_and_hashes.log`](build/runs/r52_r209_offline/20261220_r52/05_standalone_cli_and_hashes.log)）：`r209_audit` 28/28 PASS、`rpf9_cooker` lib 32/32 + bin 34/34 + `r52_pc_v2_e2e` 1/1 PASS；7 张非空合成纹理（`1,430,272 B` 原始夹具 → `1,205,760 B` PC v2，SHA-256 `0c53045354507b05edde41aa9521b0762ef1b55e03aecc73655ea354ff674d87`）在 `--threads 1/4/2` 三趟转换中逐字节一致；独立读端对照预平铺真值及 `--orig` 验证 **7 纹理 / 16 级 / 188 子资源 / `2,845,084` 有效字节 + `149,860` 零填充字节全过**（含 `bit59` `slot29=57344`）；18/18 拒绝（含 1-bit 载荷篡改）、3/3 失败原子性及默认 `0x50` 产出/续转/防 `0x52` 误认回归全过。
   - **未测项**：3D、性能、GPU、WARP 与全量 57 包转换本轮均未测（R47 设备数据仅作历史参照）；`R2-09` 保持 **`桥`**（`R2 剩余 = 2`）。

---

## 9. 主窗口第 17 轮（2026-12-28）：全量 57 包切换 PC Native v2 默认、彻底删除 `tex_layout.rs` 与双卡 + WARP 门禁验收（`ddc0b10..0ac698a`，回滚 tag `pre-r209-v2-default = 3e1adbf`，`R2-09` 翻转为 **`原生`**，`R2 剩余 2 → 1`）

1. **全量 57 包离线烘焙、校验与体积明细（[`build/runs/20261228_r17_r209/ttpf_v2_vs_0x50.tsv`](build/runs/20261228_r17_r209/ttpf_v2_vs_0x50.tsv)）**：
   - 新增有界内存流式 `cook-all-ttpf-v2` 与并发 `verify-all-ttpf-v2`（`ddc0b10` / `da7f7bf`），完成全部 **57/57** `.ttpf` 离线转换并独立回读校验 PASS（`37.9 s`）：**`357,115` 纹理、`1,030,666` 级、`2,411,468` 子资源、`valid_bytes=149,510,160,728`、`pad_zero_bytes=1,750,541,644`、`total_bytes=78,093,566,720 (72.730 GiB)`、`lut29_packs=57`**（较 `0x50` `66.382 GiB` 增 `+6.348 GiB / +9.56%`，原盘 Xbox `57.944 GiB`）；
   - `ttdb_graphics.ttpf`（`A6FA797E...24B8`）、`ttdb_vfx.ttpf`（`B91305ED...D4AC`）、`ttdb_interiors_0_3.ttpf`（`71C896E9...733A`）三包均实证 `assets == t1 == t8` 逐字节 SHA-256 一致。
2. **默认 fail-closed、彻底删除 `tex_layout.rs` 与安装器 `T-01` 升级（`20b0593` / `e30b282`）**：
   - 整删 `runtime/native/src/tex_layout.rs`（`-1,110` 行）及 `tex_cooked.rs` 内全部旧 `0x50` 偏移反推与运行时窄 mip 逐行重打包路径（`-778` 行）；`runtime/platform/src/pc_storage.rs` 默认切换为 `TtpfOpenMode::StrictPcV2Only`（零静默回退 `0x50` / `0x00`）；`tools/pe_relinker` 默认 `--pc-ttpf-v2 = true`；
   - 安装器 `T-01`（[`tools/installer/Program.cs`](tools/installer/Program.cs)）Step 3 切换 `cook-all-ttpf-v2` 并校准 `PcNativeV2Rpf9CookerSha256 = 520ED37C...EC2B`，`0.1.0 (0x50) → v2` 自动原地增量升级 Step 3 并跳过 Steps 2/4/5（`LauncherRegressionTests 263/263` + `HIDDEN_DESKTOP_VERIFIED=2/2` PASS）。
3. **联调期捕获的 4 项真机/反汇编根因与纯原生闭环（零运行时桥/零回退）**：
   - **Discovery #1（`1a0e5d6`）**：保留块 0 原始 `etpf_hdr[12..16]` 与 RAGE 哈希/字符串元数据，将 144 B `G6T2 v2` 放至块 0 末尾零填充区 `[c0_uncomp_len - 144 .. c0_uncomp_len)`；
   - **Discovery #2（`25e7cd4`）**：`127` 张 64 KiB 多片数组（`spA`）在 `sparse_level_chunk_spans` 改为逐 `(disk_entry, slice)` 切分 RDS5 块，匹配 `0x043c4af2..0x043c4b56` 逐片读盘契约；
   - **Discovery #3（`25e7cd4`）**：`267,300` 张 Cat D（`bit59=0 has_lut=1`）4 KiB 纹理与 `49,965` 张 Cat C 统一采用纯 PC `(m0, m1)` 无关最粗优先布局 `PcV2FourKbCoarsestLayout`（`stage_pc_v2_4kb_coarsest_direct`，`row_repack_calls == 0`），并定义全包唯一 **`PC_V2_GLOBAL_LUT32`**（`lut[29..31] = [36864, 61440, 126976]`，`tools/pe_relinker/src/r2_09_pc_v2_patches.rs` 静态补丁 `.rdata 0x06535364..0x06535370`，彻底取代第 53 轮仅单槽 `lut[29]=57344` 方案并消除跨包 LUT 漂移）；
   - **Discovery #4（`0ac698a`）**：反汇编 `0x051fb8c0` / `0x00122e6e` / `0x00122f57` / `0x043c49df` / `0x043c4e4d` / `0x0221ba07` 实锤 Cat D 的 `hi[53..57]`（`[entry+0x30]` Pool1 4 KiB 尾部对齐偏移）与 `lo[56..59]`（小池最大流送级数，`0x18001` 阈值）须随 PC 总字节重算；在共享 [`pc_v2_layout.rs`](tools/rpf9_cooker/src/pc_v2_layout.rs) 实现 `compute_pc_v2_4kb_pool1_meta`（修正 `116,285` 项 `hi[53..57]` 与 `129` 项 `lo[56..59]`）并在 `compute_pc_v2_4kb_streaming_levels` 中对全部 `357,115` 张纹理可达 Pool1 `commit`/`decommit` 页迁移强制 fail-closed 验证（0 违例）。
4. **架构守卫与全套 GPU / WARP 门禁闭环（[`build/runs/20261228_r17_r209_gates/summary.txt`](build/runs/20261228_r17_r209_gates/summary.txt)）**：
   - `bridge_guard.py --report --check-inventory`：**`EXIT 0`**，`runtime/ = 172,963` 行（较 `pre-r209-v2-default` `174,653` 净删 **`-1,690` 行**），桥标记 **`5`**（`DepthUavBlitter: 5`），**`R2-09` 翻转为 `原生`**（`R2 剩余 2 → 1`，仅余 `R2-07(仅 T1)`）；
   - Wave32 WARP 75 s Debug+GBV：`rc=0 / v2_opens=46 / rej=0 / D3D12_DEBUG_SUMMARY total=0 / d3d12_errors=0`；
   - RX 9070（1440p 1:1，PRE/POST HC `0.02 ms PASS`）：Clean Step 8 `PASS_FAST (60/60) / remaining_device_refs=0`；Clean S1 `city_1209` **`15.50 ms/f (64.50 fps)`**（`1% low 25.12 ms`, 较 `0.1.0` **`-0.29 ms`**，`v2_opens=57 / rej=0 / fg_fresh_pso=0 / load_miss(fg)=0 / fg_disk_hit=0`）；Profiler 搬运全 `0`（`upring=0 / big0_cp=0 / reup=0 / dyncbv=0`, `cooked_tex=4.61/f [0.079 ms/f]`）；`newgame` `"是为了我妈才偷的。"` `magenta=0`；`gi=3 city_1209` **`22.49 ms/f (44.46 fps)`**（`>33.3=0, >50=0`, 较 `0.1.0` **`-0.45 ms`**）；
   - RTX 4060 Ti 16 GB（`nvgpu` Wave32，1440p 1:1，PRE/POST HC `0`）：`city_1209` **`37.23 ms/f (26.86 fps)`**（`1% low 47.20 ms`, 较 `0.1.0` **`-0.69 ms`**, `v2_opens=57 / rej=0 / d3d12_errors=0`）；全部 4 组截图对照 `0.1.0` 目检 PASS。

---

## 8. 第 53 轮：运行时 PC v2 读端接入前置、R52 断点一致性补齐与 `lut[29]` 可选补丁（`6b93911`，`build/runs/r53_r209_runtime/20261220_r53`）

1. **解决 R52 复审登记的 `cook-ttpf-v2` 断点一致发布边界（[`cook_ttpf_v2.rs`](tools/rpf9_cooker/src/cook_ttpf_v2.rs)、[`main.rs:475-496`](tools/rpf9_cooker/src/main.rs#L475-L496)、[`r52_pc_v2_e2e.rs`](tools/rpf9_cooker/tests/r52_pc_v2_e2e.rs)）**：
   - 将断点发布整合入 `cook_ttpf_v2_file_with_checkpoint` / `cook_ttpf_v2_file_with_hooks`：在转换前校验非空 token、目标路径与断点路径均非目录；在触碰 `<dst>` 前完成 `<dst>.v2_tmp` 落盘+`sync_all()`+独立回读校验**以及** `<cp>.done.tmp` 写入+`sync_all()`+回读校验；若 `<dst>` 已存在则先同目录备份至 `<dst>.v2_bak`，`<dst>` 替换后若断点发布失败则立即回滚（删除新建 `<dst>` 或恢复 `<dst>.v2_bak -> <dst>`）并清理全部临时文件（0 残留、命令失败绝不留下无断点成品）。
   - 单元测试补充目录占用、父路径阻塞与注入发布后失败回滚（新建与既有 `<dst>` 双路径），真实 CLI E2E 新增 `F04`/`F05`（`fail_atomicity=5/5`、`rejects=18/18` 全过）。
2. **四端共享唯一纯布局与强校验真源（[`tools/rpf9_cooker/src/pc_v2_layout.rs`](tools/rpf9_cooker/src/pc_v2_layout.rs)）**：
   - 彻底移除 `crate::addrlib` 依赖，改为纯 POD `PcTexDim` / `PcTexDesc`，由 `rpf9_cooker`、`r209_audit`、`gta6_platform`、`gta6_native` 四 crate 通过同一份源码共享（0 重复布局公式、0 GPU 依赖）；
   - 新增句柄级无 TOCTOU 校验 `probe_ttpf_marker_from_handle` / `open_and_validate_pc_v2_ttpf_handle` / `validate_v2_rds5_all_chunks_handle` / `read_v2_range_from_handle`（增补 `uncomp_total % 4096 == 0`、`c0.file_off == align256(idx_area_bytes)`、全区间连续覆盖 `UncoveredOrGappedTextureRanges`、`pc_lut32[0..29]` 精确比对与 `[29..32]` 4 KiB 对齐）以及纯 CPU 32B `encode_pc_v2_sparse_tiling_info_32b`（精确对应 RAGE `0x003441f0`）。
3. **`runtime/platform` PC v2 强校验与默认 `0x50` 保留（[`runtime/platform/src/lib.rs`](runtime/platform/src/lib.rs)、[`runtime/platform/src/pc_storage.rs`](runtime/platform/src/pc_storage.rs)）**：
   - 新增 `canonical_path_for_file`（Win32 `GetFinalPathNameByHandleW` 展开 Junction/symlink）、`TtpfOpenMode::{LegacyDefaultWithV2Guard, StrictPcV2Only}`、`DsTtpfFormat::{NotTtpf, LegacyV1_0x50, PcNativeV2}`、`open_ds_file_with_mode`、`open_pc_v2_ttpf_strict`、`validate_v2_all_chunks`、`read_v2_uncomp_range` 与 `validate_ds_request_on_v2`。
   - 默认模式（`GTA6_TTPF_V2_STRICT` 默认关闭）保留遗留 `0x50` `.ttpf` 打开与 `execute_request` 行为完全不变，同时凡检测到 `ETPF[7]==0x52` 或 `G6T2` 标记即强制执行全套 PC v2 强校验并 fail-closed（零静默回退）；显式开启 `GTA6_TTPF_V2_STRICT=1` 时拒收 `0x50` / `0x00` / 未知版本。已验证 `PcNativeV2` 句柄在 `execute_request` 中校验块/偏移/长度/codec 边界并仅允许标准 RFC 1950 zlib（零 raw-deflate 兜底）。
4. **`runtime/native` 纯 PC v2 布局与直拷上传前置（[`runtime/native/src/pc_v2_tex.rs`](runtime/native/src/pc_v2_tex.rs)、[`image.rs`](runtime/native/src/image.rs)、[`tex_cooked.rs`](runtime/native/src/tex_cooked.rs)）**：
   - 新建 `pc_v2_tex.rs`（**0 处非注释 `tex_layout`/`addrlib` 引用**）：定义显式内部标志 `LAYOUT_PC_V2_LINEAR = 0x202` 与 `LAYOUT_PC_V2_SPARSE = 0x203`，复用 `pc_v2_layout` 提供纯 32B `SparseTilingInfo`（`build_sparse_tiling_info_pc_v2` / `query_sparse_tiling_pc_v2_raw`）、`stream_alloc_info_pc_v2`、设备实时 `GetResourceTiling` 只读相容性核验（`validate_live_gpu_compat`，绝不将 GPU 返回值反写磁盘布局）以及每纹理/子资源单次连续 `memcpy` 的 `stage_pc_v2_linear_direct` / `stage_pc_v2_sparse_slice_major_direct`（`row_repack_calls == 0`、实时 footprint 失配直接 fail-closed）。
   - 在 `image.rs` 增设 `query_sparse_tiling_pc_v2` / `tex_stream_alloc_info_pc_v2`，在 `tex_cooked.rs` 的 `create_for_image_with_owner` 与 `update_sparse_mips_with_owner` 接入 `LAYOUT_PC_V2_LINEAR` / `LAYOUT_PC_V2_SPARSE`（零 `build_layout_desc` / 零 `tex_layout` 调用），同时保持默认 `0x50` 与 `.rpf9` `0x200` 路径原样未动。
5. **`runtime/native/src/tex_layout.rs` 全量调用链清查与诚实保留结论（[`07_tex_layout_census.txt`](build/runs/r53_r209_runtime/20261220_r53/07_tex_layout_census.txt)）**：
   - 核实 `runtime/` 全部非注释引用：`lib.rs:41` 模块声明；`descriptors.rs:68,1573` 与 `image.rs:3367` 仅调 `tex_layout::format(...)` 纯 DXGI 格式字节表；`image.rs:3172,3222,3230`（`query_sparse_tiling` `0x003441f0`）服务未切换的默认 `0x50` 稀疏 `.ttpf`；`image.rs:3596`（`tex_stream_alloc_info` `0x051fbd80`）同时服务未切换的默认 `0x50` `.ttpf` + 15 处原生 VRAM 池调用点 + 1 处运行时 DDS/JPG/PNG 解码器（`0x0274c561`，其切换至实时 `GetResourceAllocationInfo`/`GetCopyableFootprints` 须 GPU 实机验证，本轮禁跑）；`tex_cooked.rs` 20 处引用服务未切换的默认 `0x50` `.ttpf` 偏移与窄 mip 逐行重打包。
   - **处置**：**诚实保留 `tex_layout.rs` 原位不动**（不做改名/挪目录伪删除），待全量 57 包切换并完成 GPU/3D 验收后一并整删；PC v2 三份新/共享模块（`pc_v2_layout.rs`、`pc_storage.rs`、`pc_v2_tex.rs`）已实证 **0 处非注释 `tex_layout`/`addrlib` 代码引用**。
6. **`tools/pe_relinker` `.rdata 0x065352f0 lut[29] = 57344` 反汇编核证与显式可选补丁（[`r2_09_pc_v2_patches.rs`](tools/pe_relinker/src/r2_09_pc_v2_patches.rs)、[`tools/pe_relinker/src/main.rs`](tools/pe_relinker/src/main.rs)、[`08_exe_lut29_disasm_verify.txt`](build/runs/r53_r209_runtime/20261220_r53/08_exe_lut29_disasm_verify.txt)）**：
   - 只读核验原盘 `game_scarlett_master.exe`：`.rdata 0x065352f0`（`file_off=0x65340f0`）前 29 项与 `TTPF_4KB_LEVEL_SIZE_LUT` 逐项一致，`lut[29]`（RVA **`0x06535364`**, `file_off=0x6534164`）原值为 `0x00000000`；全 `.text` 唯一 RIP 相对引用为 `0x051fb9b5: 48 8d 0d 34 99 33 01`（`lea rcx, [rip + 0x1339934]`，位于 `0x051fb993..0x051fba7e`）；结合 R45 57 包实测 `567` 张 `bit59=1` 立方体共 **`448` 级需 `57,344 B`（`0x0000E000`）**，确证该 4 字节 `.rdata` 补丁为 PC v2 刚性必需。
   - 补丁 `r2_09_ttpf_bit59_lut29_57344` 仅在显式传 `--pc-ttpf-v2` 时激活（默认 `false`，`assets/gta6pc.exe` 未重链接未部署，默认 `FN_PATCH_TABLE` 保持 `1,294` 条不变）。
7. **离线构建、定向测试、静态守卫与未触碰证据（`build/runs/r53_r209_runtime/20261220_r53/`，全经 `<gpu-queue>/queue.ps1`，0 GPU / 0 进游戏 / 0 触碰 `assets/`、原盘与 R52 目录）**：
   - 5 crate `--release --offline --locked` 构建（[`01_cargo_build_release.log`](build/runs/r53_r209_runtime/20261220_r53/01_cargo_build_release.log)、[`06a_build_pe_relinker_final.log`](build/runs/r53_r209_runtime/20261220_r53/06a_build_pe_relinker_final.log)）：`EXIT_CODE=0`（0 新增警告）；
   - `rpf9_cooker`（[`02_test_rpf9_cooker.log`](build/runs/r53_r209_runtime/20261220_r53/02_test_rpf9_cooker.log)）：lib `32 passed; 0 failed; 2 ignored` + bin `34 passed; 0 failed; 2 ignored` + `r52_pc_v2_e2e` `1 passed; 0 failed`（`rejects=18/18 fail_atomicity=5/5 default_0x50_regression=PASS`）；
   - `r209_audit pc_v2_layout::tests`（[`03_test_r209_audit.log`](build/runs/r53_r209_runtime/20261220_r53/03_test_r209_audit.log)）：`8 passed; 0 failed`；
   - `gta6_platform --lib`（[`04_test_gta6_platform.log`](build/runs/r53_r209_runtime/20261220_r53/04_test_gta6_platform.log)）：`10 passed; 0 failed`（含有效 v2 读端、`execute_request`、遗留 `0x50` 回归及 18+ 项 fail-closed 拒绝含默认模式下篡改 `0x52` 零回退）；
   - `gta6_native --lib pc_v2`（[`05_test_gta6_native_pc_v2.log`](build/runs/r53_r209_runtime/20261220_r53/05_test_gta6_native_pc_v2.log)）：`11 passed; 0 failed`（含 7 纹理 `165` 子资源直拷逐字节校验 `row_repack_calls=0`、32B `SparseTilingInfo` 与 `TooManySlots`/`MipPagesOverflow`/`SliceTilesOverflow` 边界拒绝、`live_std < canon_std` 不变性与 `0x50` 回归）；
   - `pe_relinker`（[`06_test_pe_relinker.log`](build/runs/r53_r209_runtime/20261220_r53/06_test_pe_relinker.log)）：`5 passed; 0 failed`（含 `r53_pe_relinker_lut29_patch_spec_and_opt_in_gating`）；
   - 未触碰证明（[`10_untouched_paths_proof.txt`](build/runs/r53_r209_runtime/20261220_r53/10_untouched_paths_proof.txt)）：`assets/{gta6pc.exe,gta6_native.dll,gta6_platform.dll}`、`assets/**/*.ttpf`（57 包 `links_range=[2..2]`）、原盘与 R52 证据目录（`04_r52_cli_e2e.log` / `05_standalone_cli_and_hashes.log`）均保持原 mtime 与 SHA-256。
   - **未测项**：3D 世界、帧耗时/fps、运行时搬运量、WARP、真卡 GPU、显卡体检、PSO 预热、启动器运行、全量 57 包转换、打包发版与 NVIDIA/Intel 实机硬件本轮均未测；`R2-09` 保持 **`桥`**（`R2 剩余 = 2`）。
