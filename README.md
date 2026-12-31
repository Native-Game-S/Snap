# Snap — Windows 原生 D3D12 移植公开仓库

**简体中文** | [English](README.en.md)

> **项目定位**：`Snap` 是一个正在进行的 **Windows 原生 D3D12 移植**。我们不使用运行时兼容层/翻译器，也不 hook 引擎函数——在**构建期**把游戏 EXE 重链接为原生程序、用原生 D3D12 平台层整体替换主机图形平台层，并用自研**离线着色器编译器**把 Xbox GFX10 着色器翻译为 SM 6.6 DXIL（Wave64 + Wave32 双目标）。运行时不转发、不翻译、不模拟。
>
> **当前状态（`0.1.6a`）**：**热更新：启动器新增「GPU 崩溃诊断模式（闪退排障）」开关（默认关闭、零开销；`0.1.6` 老用户跳过约 290 GB 第 1–6 步与第 8 步预热，仅约 2 秒更新第 7 步）** —— 在启动器「配置与硬件」页一键开启 GPU 指令面包屑（`GTA6_DIAG_HANG=1`）、跨队列围栏记录环（`GTA6_DIAG_SYNC_RING=1`）、`DRED`（`GTA6_DRED=1`）与 12 秒 TDR 落地等待（`GTA6_TDR_WAIT_MS=12000`），仅对正式游戏生效、严格隔离第 8 步 PSO 预热，便于玩家在遇到 `0xDEAD6900` / 显卡挂死闪退时复现并直接「导出日志」定位具体指令与着色器；完整保留 `0.1.6` 全部内容（三厂全系超分/帧生成/低延迟、119 支洁净室 HLSL、蓝棚闪烁/未开 ReBAR/头发翻转 5 大根治与 VISE 原生托管）；复用 GPL-3.0 着色器编译器源码标签 [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)。
>
> **前版基线（`0.1.6`）**：**三厂全系原生超分/帧生成/低延迟 + 119 支洁净室 HLSL & 离线编译器大提速 + 5 大画面/硬件/稳定性根治（`0.1.1–0.1.5a` 老用户跳过约 290 GB 第 1–5 步，仅更新第 6–8 步）** —— ① **全系显卡原生超分、帧生成与低延迟**：随包集成官方签名 **Intel XeSS 3.0.2**（跨 A/N/I 通用超分 + XeSS-FG 帧生成 + XeLL 低延迟）、**AMD FidelityFX SDK v2.4.0**（FSR 4.1.2 / FG 4.0.2）+ **AMD Radeon Anti-Lag 2.0** 及 **NVIDIA Streamline v2.14.16**（DLSS / DLSS-G / Reflex），全量 `WinVerifyTrust` 校验并并入原生画质设置页；② **GPU/CPU 原生深度优化**：原生 D3D12 `CreateConstantBufferView` + `cbufferLoadLegacy`、洁净室源码着色器增至 **119 支**（新增 12 支阴影/材质/级联/辐照度计算着色器 + 低 VGPR 植被/草地/树干 Mesh Shader）、离线编译器落地 BoolOp DAG / Mesh 输出前置 / 菱形空边折叠 / FTZ `-0.0` 消除 / `lane_pairs` 内存合批，CPU 启用 `x86-64-v3` + 原生 `WaitOnAddress` `sysDependency`；③ **5 大疑难根治与生态扩展**：根治 AMD Wave64 显卡下 146 支主机 Wave32 PS（蓝棚等表面）`y % 8` 4 帧条纹闪烁（`v_mbcnt_lo(-1, b)` 保留全波通道号）；根治未开启 Resizable BAR 显卡 `StagedDefault` 跨队列 `0x887A0007` 竞态与跨队列 GPU 死锁（RX 9070 `GTA6_TEST_NO_REBAR=1` 实测 `67.62 fps / 0 错`）；根治男性主角低帧与高速骑车 `StrandMeshHair` 头发消失/翻转；新增原生托管 VISE 生命周期接口与长按 `R` 原生载具撬锁/钥匙复制；④ **全门禁与干净首局实测**：单测全通（`pe_relinker 49/49`、`gta6_platform 147/147`、`gta6_native 213/213`、`gfx10_dxil 288/288`、启动器 `443/443`），双波 25,906 支着色器 0 错，`bridge_guard` 桥特征标记 `= 0`；WARP 75s Debug+GBV（含 `NoReBAR`）0 错；RX 9070 干净 Step 8（`96,581/96,581 failed=0, PASS_FAST`）后干净首局 1440p 1:1 最高画质重负载暴雨 `downtown_night_rain` **`18.86 ms / 53.03 fps`**（`1% low 23.32 ms / 42.89 fps`，`>33.3 ms = 0`）、商业夜街 `downtown_night_ave` **`19.83 ms / 50.43 fps`**、`mark_002` **`14.84 ms / 67.37 fps`**，全程 `cold_compile = 0 / load_miss = 0 / fg_disk_hit = 0`；新 GPL-3.0 着色器编译器源码标签 [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)。
>
> **开源声明（GNU GPL v3.0）**：本项目的**核心原生运行库源码（`runtime/native/`、`runtime/platform/`）与离线转译工具链源码（`tools/pe_relinker/`、`tools/rpf9_cooker/`、`tools/bink_cooker/`、`tools/pso_prewarm/`、`tools/shader_compiler/`、`tools/arch_guard/` 等）现已全面以 GNU GPL v3.0 开源**，欢迎任何人审阅源码、运行 `bridge_guard.py` 并自行从源码构建，独立验证“零运行时转发、零翻译、纯原生 D3D12”。
> - GitHub 仓库：https://github.com/Native-Game-S/Snap
> - GTA HUB 镜像：https://git.gtahub.st/doomsday-native/Snap
> - **不含任何游戏资产**：本仓库仅含自研源码与文档，不包含任何原版游戏二进制、版权资产、密钥或转译产物。
>
> **声明**：本项目与 Rockstar Games / Take-Two Interactive 无任何关联，**不包含任何游戏原始文件、受版权保护的游戏资产或密钥**；使用者必须自备合法拥有的 Xbox Series 原版文件（版本 `1.0.2.1`）。本仓库仅用于互操作性研究与自制移植开发。



本仓库是 `Snap`（Xbox Series 版原生 Windows / D3D12 移植项目）的完整开源仓库，包含四部分内容：

1. **原生运行库完整源码**（[`runtime/native/`](runtime/native/)、[`runtime/platform/`](runtime/platform/)，**GNU GPL v3.0**）：原生 D3D12 后端（`snap_native.dll`）与 Windows 平台服务（`snap_platform.dll`：音频/XMA2/Opus、原生键鼠 Raw Input、DirectStorage、存档、视频等）。
2. **完整离线转译与审计工具链**（[`tools/`](tools/)，**GNU GPL v3.0**）：构建期 PE 重链接器 `pe_relinker`、资产/纹理/签名烘焙器 `rpf9_cooker`、D3D12 硬件视频编码器 `bink_cooker`、离线着色器编译器 `shader_compiler`（`gfx10_dxil`）、PSO 预热器 `pso_prewarm`、架构守卫 `arch_guard/bridge_guard.py` 与显卡体检 `gpu_healthcheck`。
3. **启动器 UI 壳**（[`tools/installer/`](tools/installer/)，**MIT 许可**）：WPF 单文件安装与启动器界面、硬件/磁盘检测、转译调度、自动更新与独立回归测试。
4. **原生架构设计文档与审计清单**（[`docs/`](docs/)，**GNU GPL v3.0**）：`ABI_BOUNDARY.md`、`BRIDGE_INVENTORY.md`、`OPEN_SOURCE_AUDIT.md` 及各专项技术报告。

> **许可边界说明**：核心运行库、离线工具链、文档与脚本统一采用 **GNU GPL v3.0**（见 [`COPYING`](COPYING) 与 [`LICENSE`](LICENSE)）；启动器 UI 壳（`tools/installer/`）保留 **MIT 许可**；第三方宽松许可组件与微软可再分发二进制（仅随 Release 二进制包附带，不入源码库）见 [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt)。
>
> **免责与资产边界声明**：本仓库与 GitHub Releases 发布包均**不包含任何游戏原始文件、受版权保护的游戏资产、密钥或已转译资产**；使用者须自备合法的 Xbox Series 原版文件（版本 `1.0.2.1`）。

---

## 画质展示（PC 原生，高于主机档位）

- 实机截图为本机 **AMD RX 9070 16 GB、2560×1440**、画质设置页逐项调整后的 **PC 原生画面**（含主机档没有的 PC 专属选项：远景高度图阴影 `0–100`、各向异性过滤 `16×`、光追局部阴影、光追太阳阴影 `8 RPP`、AMD FSR 4 超分/帧生成等）；画面上方 OSD 为游戏内性能监控。
- 游戏内「画质设置」页共 **87 项**逐项可调；标注「需重启游戏」的条目修改一次、重启后即生效。
- 以下截图仅用于展示 PC 原生渲染与设置页效果，本仓库仍**不包含任何游戏原始文件、版权资产或密钥**。

### 实机画面（2560×1440，0.0.18）

![实机画面 — 木栈道与人物（2560×1440，OSD 48 fps、GPU 99%）](docs/media/showcase/ingame_1440p_deck.webp)

![实机画面 — 水边建筑与棕榈（2560×1440，OSD 43 fps）](docs/media/showcase/ingame_1440p_waterfront.webp)

![实机画面 — 碎石地面与皮卡（2560×1440，OSD 58 fps）](docs/media/showcase/ingame_1440p_gravel.webp)

### 游戏内「画质设置」页（87 项逐项可调，0.0.18）

![画质设置页 — 超分辨率（已识别 AMD FSR 4 4.1.2）/ 渲染比例 / 帧生成 / 抗锯齿质量](docs/media/showcase/settings_upscale_framegen.webp)

![画质设置页 — 光追太阳阴影（高 8 RPP）/ 光追局部阴影（高）/ 光追几何细节](docs/media/showcase/settings_rt_local_shadows.webp)

![画质设置页 — 远景高度图阴影 100 / 屏幕空间接触阴影 / 草地阴影 / 半透明阴影](docs/media/showcase/settings_far_height_shadows.webp)

---

## 更新公告（`0.1.6a`）

### Snap 0.1.6a 热更新（启动器新增「GPU 崩溃诊断模式」开关，一键开启 `0xDEAD6900` / 显卡挂死取证；`0.1.6` 老用户跳过第 1–6 步与第 8 步预热，仅约 2 秒更新第 7 步）

- **启动器「配置与硬件」页新增「GPU 崩溃诊断模式（闪退排障）」开关**（默认关闭、零开销；持久化至 `launcher_prefs.txt` `crash_diag_mode=0|1`，支持 `--crash-diag` 启动参数与中/英实时切换）：
  - 开启后仅在正式启动游戏时启用 GPU `WriteBufferImmediate` 面包屑（`GTA6_DIAG_HANG=1`）、跨队列围栏记录环（`GTA6_DIAG_SYNC_RING=1`）、`DRED`（`GTA6_DRED=1`）与 12 秒 TDR 等待（`GTA6_TDR_WAIT_MS=12000`），同时保持 `GTA6_D3D12_DEBUG=0`；
  - 第 8 步 `--prewarm-pso` 与独立自检始终强制隔离关闭，不影响 PSO 预热与驱动缓存；
  - 玩家遇到 `0xDEAD6900` 或显卡挂死闪退时，临时打开开关复现一次并直接点击 **「导出日志」** 即可打包完整取证信息，排查完毕关闭即可恢复零开销。
- **增量升级与 GPL-3.0 声明**：
  - `106/112` 包成员与 `0.1.6` 逐字节一致（`rpf9_cooker.exe`、`bink_cooker.exe`、`shader_compiler.exe`、`snap_native.dll`、`shaders_src/*`、`gfx_pso_manifest.tsv.gz` 均未变）；`0.1.6` 老用户点击「检查更新」自动跳过第 1–6 步与第 8 步，仅约 2 秒重链接第 7 步；
  - 复用 GPL-3.0 着色器编译器源码标签：**[`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)**。

### 历史版本摘要（`0.1.6`）

### Snap 0.1.6 大版本更新（三厂全系超分/帧生成/低延迟 + 119 支洁净室 HLSL & 离线编译器大提速 + 蓝棚闪烁/未开 ReBAR/头发翻转 5 大根治；`0.1.1–0.1.5a` 老用户跳过约 290 GB 第 1–5 步）

- **全系显卡原生超分辨率、帧生成与低延迟集成（AMD / NVIDIA / Intel 三厂全支持）**：
  - 随包新增官方签名 **Intel XeSS 3 SDK v3.0.2**（`libxess.dll`、`libxess_fg.dll`、`libxell.dll`），支持 A/N/I 全系显卡原生开启 XeSS 超分、XeSS-FG 帧生成与 XeLL 低延迟；
  - 同步升级 **AMD FidelityFX SDK v2.4.0**（FSR 4.1.2 / FSR 3.1 + FG 4.0.2）并新增 **AMD Radeon Anti-Lag 2.0**（按需直连 `amdxc64.dll`，零额外 DLL），保留 **NVIDIA Streamline v2.14.16**（DLSS / DLSS-G / Reflex，致谢 **ENiGMiST4X**）；
  - 全部第三方闭源库启动期经 `WinVerifyTrust` Authenticode 验签按需加载，并完整接入原生「画质设置」页与实时 OSD 状态显示。
- **GPU & CPU 原生深度优化（洁净室 HLSL 增至 119 支 + 离线编译器新架构）**：
  - **原生 D3D12 CBV 路径**：落地 `CreateConstantBufferView` + DXIL `cbufferLoadLegacy`；
  - **洁净室 HLSL 增至 119 支**：新增 12 支 `nv_cs`（材质遮罩 `CS_GenerateMaterialMasks`、接触/立方阴影 `CS_GenerateShadowMasks`、8 支级联阴影 `CS_ShadowRenderTiledCascades`、辐照度拷贝 `CS_IrradianceCache_ShadeCopy`），重构低 VGPR 植被/草地/树干/阴影 Mesh Shader，优化 RTGI/TAA2/体积云；
  - **离线 GFX10 → DXIL 编译器重大优化**（新 GPL-3.0 源码标签 [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)）：新增通用 BoolOp DAG 消除（全包净减 191 万条指令）、Mesh 输出前置与活跃区间压缩、菱形空边折叠、FTZ `-0.0` 消除、`lane_pairs` 内存合批与 Wave32 UNORM/SNORM 优化；
  - **CPU 原生优化**：启用 `x86-64-v3` 代码生成、原生 `WaitOnAddress` `sysDependency` 同步后端、根签名状态去重、Job1 分块预取、音频池融合与 `<=12` 线程 CPU Core 0 回收。
- **5 大画面、硬件兼容性与稳定性根治**：
  - **根治 AMD 显卡（Wave64）蓝棚等表面 `y % 8` 4 帧条纹闪烁**：修复离线编译器对 146 支主机 Wave32 像素着色器（`PS_*_Eight*`）独立 `v_mbcnt_lo_u32_b32(-1, b)` 误夹紧 `UMin(lane, 32)` 的根因，改为保留完整宿主机波通道号；RX 9070 高/中画质逐帧实测条纹与闪烁彻底归零；
  - **根治未开启 Resizable BAR（`ReBAR = OFF`）显卡崩溃与跨队列 GPU 死锁**：重构 `StagedDefault` 非 ReBAR 显存缓冲同步，仅对已关闭 Present 纪元与着色器读取队列施加反向 GPU Wait，消除 `0x887A0007` 竞态与 3 队列硬件死锁环；WARP Debug+GBV 与 RX 9070 `GTA6_TEST_NO_REBAR=1` 均通过（`67.62 fps`，`0` D3D12 错误）；
  - **根治男性主角 `StrandMeshHair` 头发消失/穿头翻转**：同步修复低帧率（`<28 fps`）单帧消失与高速骑行伽利略时间步长翻转（3 处 EXE 补丁 + `k=1` 步进）；
  - **键鼠操控、画质设置与 Mod 生态增强**：载具撬锁条与钥匙复制升级为长按 `R` 键原生实现、`F` 键砸窗与打火分离；对齐 16 项 Series X 默认画质回退并修复 Expert SLOD2/3/4 UI 夹紧；新增原生 VISE 核心生命周期托管接口（`vise_core_bootstrap`/`shutdown` + SEH 隔离）；
  - **冷 PSO 欠债清零与新重负载开放世界基准**：合并全部实机捕获冷 PSO（暴雨 +22、NoReBAR +32、头发 +60、`mark_002` +19，`gfx_pso_manifest` 达 `106,739` 条，内置热集 `HOT_PSO_RAGE_HASHES = 4,913` / `HOT_PREWARM_MANIFEST_KEYS_HI64 = 3,824`）；旧版贴墙 `city_center` 基准替换为 4 个真实重负载开放世界场景。
- **全量验证与实机基准（1440p 1:1 无升采样，Series X 最高画质）**：
  - 单测：`pe_relinker 49/49`、`gta6_platform 147/147`、`gta6_native 213/213`、`gfx10_dxil 288/288`、启动器回归 `443/443` + 隐藏桌面 `4/4` PASS；双波 25,906 支着色器 `dxil.dll` 校验 0 错，`bridge_guard` 桥特征标记 `= 0`（`runtime/` `200,197` 行）；
  - WARP 75s Debug+GBV（含 `GTA6_TEST_NO_REBAR=1`）：`0` D3D12 错误/警告；
  - RX 9070 干净 Step 8（清空本地缓存与热键，`96,581/96,581 failed=0`，`PASS_FAST 60/60`）后干净首局实测：
    - 重负载夜间暴雨 `downtown_night_rain`（32s 稳态）：**`18.86 ms/f (53.03 fps)`**，`1% low = 23.32 ms (42.89 fps)`，`>33.3 ms = 0`，`cold_compile = 0 / load_miss = 0 / fg_disk_hit = 0`；
    - 重负载商业夜街 `downtown_night_ave`（32s 稳态）：**`19.83 ms/f (50.43 fps)`**，`1% low = 27.86 ms (35.89 fps)`，`>33.3 ms = 0`；
    - `mark_002` 高画质：**`14.84 ms/f (67.37 fps)`**（`NoReBAR=1` 实测 `14.79 ms / 67.62 fps`），`cold_compile = 0 / load_miss = 0 / fg_disk_hit = 0`。
- **增量升级与 GPL-3.0 声明**：
  - **`0.1.1–0.1.5a` 老用户**：登记 `0.1.6` `x86-64-v3` 版 `rpf9_cooker.exe`/`bink_cooker.exe` 规范哈希，升级后**自动跳过约 290 GB 第 1–5 步**，仅自动运行第 6 步着色器、第 7 步主程序重链接与第 8 步 PSO 预热；`0.1.5`/`0.1.5a` 用户可直接在启动器内点击「检查更新」一键升级；
  - 包内独立 GPL-3.0 `tools/shader_compiler.exe`（`4,691,456 B`，`SHA-256 = C69DF0C380B8529AF6E128549BD2D6C6B9C5A9EAEA9AD5870CD00DA5C9BA519B`）对应完整源码标签：**[`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973)**。

### 历史版本摘要（`0.1.5a`）

### Snap 0.1.5a 热修更新（独立存档保险箱 Save Vault + 老用户配置/目录无感继承 + 根治换版丢存档；`0.1.5` 全跳过第 1–8 步）

- **全新独立「存档保险箱（Save Vault）」（卸载、重装或重建 `build\` 均不丢档）**：
  - 所有备份原子存放于 Windows 独立目录 `%UserProfile%\Saved Games\Snap\SaveVault\`，与游戏转译目录（`build\` / `assets\`）和启动器目录完全隔离；
  - 配置页右栏新增 **「04 // 存档保险箱」** 卡片（`[备份存档]`、`[恢复存档]`、`[打开目录]` + `退出游戏后自动备份存档` 开关，默认开启）：
    - **手动备份**永久保留，带 `manifest.json` 逐文件 SHA-256 校验（自动跳过运行期 `.tmp_*` 临时文件）；
    - **退出自动备份**按内容指纹去重（未变化不重复打包），滚动保留最近 10 份；
    - **事务性恢复弹窗**：恢复前先全量校验 ZIP 并拦截损坏与 Zip-Slip 路径穿越 → 强制对当前 `build\saves\` 自动留底 `auto_prerestore_*` → 同卷临时目录解压二次校验 → 原子目录互换并带故障回滚与启动自愈；
    - 支持直接导入外部备份 `.zip` 或老版本任意层级目录（`<旧输出>` / `build` / `saves` / `xgamesave`）。
- **根治 3 类导致存档丢失或误重建 `build\` 的问题，全面无感继承老用户（`0.1.0–0.1.4c`）**：
  - **清理旧目录前强制保护存档**：当触发重复转译目录弹窗点【是】清理旧目录时，先自动把旧目录 `build\saves\` 备份到保险箱并迁移至空的新目录，保护失败立即中止清理；
  - **老用户配置与路径无感继承**：启动器（上次转译目录、原件目录、偏好与语言）及 Rust 运行时（`settings.json`、`kbm_config.json`、`mods_state.json`）首次启动自动从 `0.1.0–0.1.4c` 旧 `%LocalAppData%` 目录**只读一次性静默迁移**到 `Snap\`（不修改旧目录、不覆盖已有配置）；
  - **旧目录识别增强与主舞台静默恢复提示**：自动探测深度增至 `<= 3`、预算 `1200ms`，同时识别旧版产物与启动器包；当当前目录无存档但保险箱有快照时，主舞台自动提示一键恢复。
- **验证与零重译说明**：
  - Rust 运行时单测 `gta6_native` `193/193` + `gta6_platform` `141/141` PASS；启动器回归测试 `441/441 PASS`（零警告、零泄露、隐藏桌面 `4/4 PASS`）；`bridge_guard` 桥特征标记 `= 0`；
  - **`0.1.5` 老用户**：可直接在启动器内点击「检查更新」一键升级，**自动跳过全部第 1–8 步**，进游戏自动同步新版运行库；
  - **`0.1.0–0.1.4c` 老用户**：下载解压 `snap-0.1.5a.zip` 后自动继承原转译目录与配置，自动跳过约 290 GB 第 1–5 步；
  - 包内 `tools/shader_compiler.exe`（`4,435,968 B`，`SHA-256 = 553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6`）逐字节复用 GPL-3.0 标签 [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888)。

### 历史版本摘要（`0.1.5`）

### Snap 0.1.5 大版本更新（正式更名 Snap + 无限手套主界面与破碎粒子特效 + 73 支洁净室 HLSL 全量 0-RED 性能优化）

- **项目全面更名 Snap（零旧名残留）**：
  - GitHub 仓库正式更名为 [`Native-Game-S/Snap`](https://github.com/Native-Game-S/Snap)，GTA HUB 镜像同步更名为 [`Snap`](https://git.gtahub.st/doomsday-native/Snap)；
  - 启动器、游戏主程序、原生运行库、Mod SDK 与设置目录全线统一为 `SnapLauncher.exe`、`snap.exe`、`snap_native.dll`、`snap_platform.dll` 与 `mods_sdk/snap_mod_api.h`；
  - **老用户升级说明**：由于主程序与核心 DLL 全面更名，已完成 `0.1.1` ~ `0.1.4c` 转译的老用户请直接下载解压 `snap-0.1.5.zip`（勿用旧版启动器在线更新），打开 `SnapLauncher.exe` 后选择原有转译目录即可**自动跳过约 290 GB 第 1–5 步大文件/纹理/视频**，仅自动执行第 6 步着色器、第 7 步主程序重链接与第 8 步增量 PSO 刷新。
- **全新无限手套启动器界面、5.2 秒呼吸待机光效与 60fps 破碎粒子特效**：
  - 全新设计统一静态无限手套图标（`snap.ico` / `snap_icon_128.png` / `snap_hand.png`），主界面正中央放置 `196×196` 圆形 `SNAP` 主按钮并直接使用同款手套，全界面采用 Obsidian × 钛金 × 宇宙紫配色；
  - 待机状态新增 5 层同步 5.2 秒柔和呼吸光效（外冠、精细内环、左右双色氛围光、中心圆章呼吸光晕与指尖金光脉冲，切后台或转译期间自动暂停保持 0% 空闲 CPU）；
  - 点击中央主按钮开始转译时触发 60fps 硬件合成 **340 粒子破碎消散特效**（7 条能量裂纹 + 双重冲击波 + 宇宙星尘漂散，`SnapDisintegrationFx.cs`）；启动器回归测试 `394/394 PASS` + 隐藏桌面冒烟 `4/4 PASS`。
- **全部 73 支洁净室 HLSL 源码着色器 0-RED 性能封顶优化**：
  - 优化 14 支 `rtdirectionalshadows` 着色器达成 RDNA4 `14/14` 满占用并修复时域降噪半径缩放；
  - 针对 6 份 HLSL 源码清零全部 `13/146` 项 RGA `gfx1201` RED 瓶颈（最终 `0 RED / 0 Scratch / 0 .rodata / 0 Errors`），并将全部 73 支活跃着色器的优化状态写入 `shaders_src/manifest.toml` 与 [`docs/native/HLSL_73_OPTIMIZATION_LEDGER.md`](docs/native/HLSL_73_OPTIMIZATION_LEDGER.md)（`69` 支 `ceiling_sealed`、`4` 支 GI `minor_headroom`）；
  - **实测验证**：RX 9070 1440p 1:1 `city_center` 30 秒同点 A/B 实测覆盖 Pass 合计由 `3.597 ms/f` 降至 `3.162 ms/f`（**`-0.435 ms/f`，提速 `-12.1%`**）；Wave32 WARP 75s Debug+GBV `0` 错误；RX 9070 干净 Step 8（`96,507/96,507 failed=0`）后干净首局 `city_center` 30s 实测 `16.29 ms / 61.39 fps`（`1% low 26.05 ms`、`fg_fresh_pso = 0`、`cold_compile = 0`、`fg_disk_hit = 0`、`d3d12_errors = 0`），`bridge_guard` 统计 `runtime/` `189,154` 行、`0` 桥特征标记。
- **GPL-3.0 复用与致谢**：
  - 包内 `tools/shader_compiler.exe`（`4,435,968 B`，`SHA-256 = 553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6`）与 `0.1.4b`/`0.1.4c` 逐字节一致，继续复用 GPL-3.0 源码标签 [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888)；
  - 原生 NVIDIA DLSS / DLAA / DLSS-G / Reflex 集成持续致谢贡献者 **ENiGMiST4X**（PR `#7`）。

### 历史版本摘要（`0.1.4c`）

### Snap 0.1.4c 小版本更新（洁净室 HLSL 重写 14 支光追太阳阴影着色器，根治路牌杆/铁丝网/护栏阴影缺失；活跃源码着色器增至 73 支，老用户跳过第 1–5 步与第 7 步）

- **洁净室 HLSL 重写全部 14 支非纯不透明 `rtdirectionalshadows` 计算着色器（零补丁、零运行时桥）**：
  - 根因：原版 Xbox `shaders.rpf` 中 14 支非纯不透明光追太阳阴影着色器在 `RayQuery::Proceed()` 候选三角形循环内仅评估平面树卡（`w1 & 0x20`）与植被（`(w0 & 7) == 3`），直接丢弃全部 `w0 & 0x100` (`cls=0`) 的 meshlet alpha-cutout 候选材质（实测覆盖 3,509 / 3,514 个在线 cutout 材质，包括打孔 U 型钢路牌杆、铁丝网、护栏），导致开启 `rt_directional_shadows >= 1` 时路牌板有阴影而金属杆完全无阴影；
  - 根治方案：新增洁净室源码 `shaders_src/l1_cs/rtdirectionalshadows/{rtdir_common.hlsli, cs_rt_shadow_trace_hq.hlsl, cs_rt_distant_shadow_trace.hlsl}`（近/中距 `_Tiled` 与 `_0c84` 10 支 + 远距/`LeakPlug`/`TemporalUpsample4X` 4 支，总活跃洁净室源码着色器由 **59 支增至 73 支**），通过 `NonUniformResourceIndex` 无绑定 meshlet 索引与 `R32G32F`/`SNORM16x2` 顶点 UV 重心插值采样漫反射纹理 alpha 裁切，双波（W64/W32）离线编译 0 错 0 警，`dxil.dll` 与 ABI 门禁通过；
  - 实测验证：Wave32 WARP 75s Debug+GBV（`rt_dir=1`）`ExitCode = 0`、`D3D12_DEBUG = 0`；RX 9070 1440p `rt_dir=1` 与 `pc_ultra_rt (rt_dir=3)` 实测路牌杆完整投射清晰连续阴影（带自然距离半影，无自阴影或植被/人物伪影），RT Shadow Trace 合计 `0.828 ms/f`（vs 原版基线 `0.746 ms/f`，`+0.082 ms/f`），`city_center` 30s Series X 默认稳态 `15.44 ms / 64.78 fps`，固定回归帧「是为了我妈才偷的」无画质退化。
- **随包内置 PSO 热集补齐（干净首局零冷编）**：
  - 将全部 14 支 `rtdirectionalshadows` 的 `orig_key_hi64`（`+10 -> 1,829`）与新 `comp_prog_hash`（`+14 -> 4,730`）写入 `runtime/native/src/pso_heavy_keys.rs`；
  - 清空本机缓存/热键/种子重跑 Step 8（`96,507/96,507 failed=0`，`hot_cs_dks = 1,752`，`PASS_FAST 60/60`）后干净首局 `rt_dir=1` 与 `city_center` 实测均为 `fg_fresh_pso = 0`、`cold_compile = 0`、`fg load_miss = 0`、`fg_disk_hit = 0`、含 PSO 的 `>50 ms` 卡顿帧 `= 0`。
- **增量升级与 GPL 复用**：
  - 包内 `tools/shader_compiler.exe`、`tools/rpf9_cooker.exe`、`tools/bink_cooker.exe`、`tools/pe_relinker.exe` 与 `0.1.4b` 逐字节一致（复用 GPL-3.0 源码标签 [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888)）；已完成 `0.1.1` ~ `0.1.4b` 转译的老用户升级自动跳过约 290 GB 第 1–5 步与第 7 步，仅执行第 6 步着色器与第 8 步增量重编这 14 支 PSO。

### 历史版本摘要（`0.1.4b`）

### Snap 0.1.4b 热修（离线修复 NVIDIA RTX 50 系 Blackwell 驱动第 8 步 `weatherParticle` 误报 `0x8007000E` 阻断；老用户跳过第 1–5 步，第 8 步仅增量重编 1 支 PSO）

- **离线着色器编译器修复 RTX 50 系 Blackwell 第 8 步 `E_OUTOFMEMORY (0x8007000E)`（GH #6-B，新 GPL-3.0 源码标签 [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888)）**：
  - 根因：NVIDIA Blackwell（RTX 5070 桌面/笔记本，驱动 `617.42–621.40`）Windows D3D12 驱动编译器对 LDS（`addrspace(3)`）上的 `atomicrmw sub` 及带运行时取负操作数的 `atomicrmw add`（`0 - x`、`x * -1`、`~x + 1`）确定性返回假 `E_OUTOFMEMORY (0x8007000E)`，全包 25,906 支着色器中仅 `weatherParticle:CS_BeginUpdate_f7374ac1_Wrapped`（`c0c9e96653b0afb17ad779731d444bf3`）命中；
  - 修复：在 `tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs` 与 `shader.rs` 新增纯 IR 模式通用改写（无着色器哈希白名单、无厂商分支），将此类 LDS 原子减/负加统一改写为无锁 `cmpxchg` 循环（常量原子减零开销转为 `atomicrmw add -k`），同步修复 `lower.rs` 中 `ds_min_f32`/`ds_max_f32` 循环计数整数谓词 `pred::IUGE`；
  - 实测与范围核验：全量 25,906 支 W64/W32 着色器逐项比对证实**仅该 1 支着色器变化、其余 25,905 支逐字节不变**（`dxil.dll` 0 校验错误）；已通过 64 线程跨波并发测试（WARP + RX 9070 `3/3 PASS`）、Wave32 WARP 75s Debug+GBV（`D3D12_DEBUG = 0`）与 RX 9070 干净首局 Step 8（`96,507/96,507 failed=0`）及市中心 30s 1440p 1:1 稳态（`15.01 ms / 66.63 fps`，`fg_fresh_pso = 0`、`d3d12_errors = 0`）。
  - **【RTX 50 系实测征集】**：开发机本地无 Blackwell 实卡，诚邀 RTX 5070 / 5080 / 5090 玩家升级后验证第 8 步是否 100% 通过并反馈结果。
- **极速增量升级**：
  - 已完成 `0.1.1` ~ `0.1.4a` 转译的老用户升级自动跳过约 290 GB 第 1–5 步，仅执行第 6 步着色器与第 8 步增量重编该 1 支变化的 PSO。

### 历史版本摘要（`0.1.4a`）

### Snap 0.1.4a 强制更新（修复 `0.1.4` 启动器转译/升级跨线程崩溃 + 完整保留 `0.1.4` 全部纯原生大版本特性）

- **紧急热修（`0.1.4a` 强制升级，原 `0.1.4` 已全面下架）**：
  - 修复 `0.1.4` 启动器点击「开始转译 / 开始更新」后，后台转译线程直接访问 WPF 界面文本框触发 `Dispatcher.VerifyAccess` 跨线程异常导致全卡 100% 立即报错闪退的问题；所有已下载 `0.1.4` 的用户请立即在启动器点击「检查更新」升级至 `0.1.4a`，或重新下载 `0.1.4a` 压缩包覆盖。

- **纯原生架构里程碑（R2-07 彻底拆除，桥特征标记 `5 -> 0`、R2 剩余 `1 -> 0`）**：
  - 彻底移除最后一个运行时桥 `DepthUavBlitter` / `DepthCompanion` / `InternalDsvHeap`，改为构建期离线剥离 `T1_DEPTH_UAV` 写入 + 原生 SM 6.6 `PS_T1MaterialDepth` 直接写入纯原生 DSV，并启用全量 `assert_no_dsv_uav` 门禁。
- **洁净室 HLSL 源码着色器扩容至 59 支（Wave64 + Wave32 双波启用）**：
  - 新增 25 支 GBuffer 材质 PS（`nv_gbuf_clean25`，RX 9070 实测 `-0.56 ms/f`）与 9 支延迟光照 `TL_PS_*`（`nv_lighting`，RX 9070 实测 `-0.33 ~ -0.34 ms/f`），总活跃洁净室源码着色器升至 **59 支**；
  - 2560×1440 1:1 默认最高画质（无升采样、帧生成关）RX 9070 市中心 30 秒稳态实测：**`15.16 ms / 65.98 fps`**（中位 `14.99 ms`、1% low `24.57 ms`、`>33.3 ms = 0`、`fg_fresh_pso = 0`、`cold_compile = 0`、`d3d12_errors = 0`）；
  - Wave32 已通过 WARP 75s Debug+GBV（`D3D12_DEBUG = 0`、`DESC_UNALIGNED = 0`）与单着色器校验，NVIDIA 全游戏 A/B 仍在补充验证中，欢迎 N 卡玩家实测反馈。
- **玩家磁盘空间减容与可选 NTFS 原件只读复用（新装省 ~57.50 GiB）**：
  - 启动器新增低峰值安全安装模式与零写盘双方案空间预算预览；
  - 新增「可选 NTFS 原件只读复用」开关（默认关闭，仅全新安装可选，支持同盘/跨盘 NTFS，建议原件位于 SSD）：通过构建期静态 IAT 重连（22 处只读调用点、0 运行时 hook）直接只读挂载 14 个未改动原版 RPF9，PC 净新增从 ~291.19 GiB 降至 ~233.69 GiB；原件目录永久原位只读、零写入/零修改/零链接，随时可在设置页一键确认恢复为独立副本。
- **显示、画质、键鼠与首局 PSO 修复**：
  - 修复非 16:9 显示器（16:10 / 21:9 带鱼屏）游戏内分辨率枚举与宽高比失配；
  - 新增屏幕空间几何高光抗锯齿（SpecularAA）与远景静态细线稳定，显著改善远景与车身高光闪烁；
  - 修复键鼠右键瞄准误触发掩体（归回 `Q` 键并自动无损迁移旧配置）及强闯/破门 `R` 键无响应；
  - 补齐实驾 `S04` 2 条动态网格冷 PSO 进随包离线清单（`106,698` 条）与内置热集，RTX 4060 Ti 干净首局实驾冷编归零、前台等待峰值由 `44.41 ms` 降至 `8.76 ms`。
- **增量升级（跳过约 290 GB 第 1–5 步）**：
  - 已完成 `0.1.1` ~ `0.1.3b` 转译的老用户升级后自动跳过大文件、57 个 `.ttpf` 纹理包与 789 条视频（Steps 1–5），仅自动运行第 6 步着色器、第 7 步主程序更新与第 8 步 PSO 预热即可开玩。

### 历史版本摘要（`0.1.3b`）

### Snap 0.1.3b 热修（取消自动更新、保留手动「检查更新 / 重启更新」+ 转译旧文件清理与防重复转译，0.1.3/0.1.3a 零重译升级）

- **取消自动更新，恢复手动「检查更新 / 重启更新」**：
  - 启动器不再于启动时自动联网检查或后台下载更新，隐藏「自动更新」开关并忽略旧配置中的 `auto_update=1`；
  - 恢复顶栏「检查更新」胶囊与配置页「检查更新 / ↻ 重启更新」按钮及 SHA-256 校验、两阶段原地替换与回滚备份；想升级时手动点一下「检查更新」即可直接更新启动器。
- **完整保留防重复转译两份 ~290 GB 占满硬盘与旧文件清理机制（来自 `0.1.3a`）**：
  - 自动扫描并沿用同级目录或本地固定磁盘上已有的完整或中断转译目录；若指向空目录且本机已有旧转译，转译前主动弹窗支持**一键清理旧转译（严格保留 `build\saves\` 存档与 `build\playtests\` 录像）**或直接切换沿用；
  - 选目录、转译前及结束/取消时自动清理残留 `*.pc_tmp / *.v2_tmp / *.v2_bak / *.copy_tmp / *.tmp`、`build\tools_tmp` 与旧版过期二进制/旧 PSO 缓存，重烘前先删旧目标避免 2× 峰值硬盘占用。
- **极速零重译升级**：
  - 已完成 `0.1.3` / `0.1.3a` 转译的用户仅更新启动器，自动跳过全部第 1–8 步，直接点击「开始游戏」即可。

### 历史版本摘要（`0.1.3a`）

### Snap 0.1.3a 紧急热修（取消启动器自动更新 + 转译旧文件清理与防重复转译，0.1.3 零重译升级）

- **取消启动器在线自动更新**：
  - 移除启动时联网检查与交互式在线更新入口，隐藏自动更新开关、顶栏更新胶囊与检查/重启更新按钮，启动时自动清理历史 `update\` 残留缓存；后续版本请直接前往 Releases 手动下载最新压缩包解压使用。
- **根治重复转译两份 ~290 GB 导致硬盘不足**：
  - 扩充已有转译目录识别（同时识别完整产物与中断半成品），启动器自动扫描并优先沿用同级目录或本地固定磁盘上已有的转译目录；
  - 若目标目录为空但本机另有一处旧转译，点击「开始转译」前主动弹窗，支持**一键清理旧转译目录并继续**（**严格保留 `build\saves\` 存档与 `build\playtests\` 录像**）或**直接改用已有目录**。
- **转译前/中/后自动清理旧文件与临时文件**：
  - 选目录、启动转译前与结束/取消时自动清理残留 `*.pc_tmp / *.v2_tmp / *.v2_bak / *.copy_tmp / *.tmp`、`build\tools_tmp`、过期旧二进制与旧 PSO 缓存；
  - Steps 2 / 3 / 4 / 6 / 7 / 8 在重新烘焙前先删除旧目标文件，避免更新或重译时出现 2× 峰值硬盘占用。
- **极速零重译升级**：
  - 已完成 `0.1.3` 转译的用户仅更新启动器，自动跳过全部第 1–8 步，直接点击「开始游戏」即可。

### 历史版本摘要（`0.1.3`）

### Snap 0.1.3 更新（原生 NVIDIA DLSS/DLAA/DLSS-G/Reflex + 远景树消失与显存掉帧根治 + 车漆/`GI=3` 修复 + 24 支洁净室着色器 + 流送优化）

- **原生 NVIDIA DLSS / DLAA / DLSS-G 帧生成与 Reflex 低延迟（核心贡献者：[@ENiGMiST4X](https://github.com/ENiGMiST4X)，PR [#7](https://github.com/Native-Game-S/Snap/pull/7)）**：
  - 特别感谢 [@ENiGMiST4X](https://github.com/ENiGMiST4X) 贡献的 NVIDIA DLSS / DLAA / DLSS-G / Reflex 原生集成工作（`Co-authored-by: ENiGMiST4X <365728740+ENiGMiST4X@users.noreply.github.com>`），我们在其基础上完成了部分架构适配与设置页整合；
  - 随包内置官方 NVIDIA Streamline v2.14.16 运行库（8 枚 DLL 与 4 份原版许可，自动同步至 `assets/streamline/`），游戏内「画质」设置页同页集成 NVIDIA DLSS/DLAA、DLSS 预设、DLSS 帧生成（含倍率）与 Reflex 低延迟，并修复实时关闭 DLSS 时在途帧竞态；
  - AMD / Intel 显卡自动隐藏 NVIDIA 专属项，保持干净的 AMD FSR 4 / FSR 3.1 与帧生成体验。
- **远景树木消失与高负载掉帧根治**：
  - 原生同步 `tree_quality=2/3` 远景 3D 树裁剪与流送外距（9 处 EXE 补丁），消除 Imposter → 3D 切换空窗导致的远景树突然消失；
  - 解耦显存压力与主机内存压力并修复页面文件判定，消除 `CRITICAL` 显存压力下误清主机内存缓存与 PSO LRU 引发的剧烈掉帧；同步修复切换画质预设主线程崩溃与设置页双副本回滚。
- **车漆闪烁与 `GI=3` 水面修复（征集玩家验证反馈）**：
  - 离线着色器编译器修复 DXR 与 helper-lane 引发的车漆贴图闪烁（新 GPL-3.0 源码标签 `shader-compiler-249288f`），同步修复 `GI=3` 全分辨率水面反射与资源双释放；
  - **【`GI=3` 特别提示】**：全局光照极高（`GI=3`）超出原版主机运行档位，目前仍有部分场景、画质组合与硬件配置未经全量实测，可能存在未暴露的画面或稳定性问题，欢迎玩家在实机测试后反馈（可按 `F9` 一键留档）。
- **第 4–5 批洁净室源码着色器（累计 24 支活跃）与流送 I/O 并发优化**：
  - 新增 8 支活跃 L1 热点洁净室 HLSL 计算着色器（累计 **24 / 25,905**），配合 `pc_storage` 原生 Win32 IOCP 异步预取/合并与 `dxr_geom_sidecar` 并发读取，2560×1440 1:1 默认最高画质 RX 9070 市中心 30 秒稳态达 **`14.11 ms / 70.87 fps`**（`>33.3 ms = 0`、`d3d12_errors=0`、`fg_fresh_pso=0`）。
- **增量升级说明**：
  - 已完成 `0.1.1` / `0.1.2` 转译的老用户升级后自动跳过约 250 GB 大文件、全部 789 条视频与 `.ttpf` 纹理包（第 1–5 步），仅自动重跑第 6 步着色器、第 7 步主程序更新与第 8 步 PSO 预热即可开玩。
- **已知问题（诚实说明）**：
  - **`GI=3` 未全量覆盖**：仍有部分场景与配置组合尚未完全实测，需社区玩家反馈协助定位；
  - 2560×1440 1:1 部分路线 **1% low 倍率**与长跑显存堆碎片仍在持续优化中；**8 GB 显存**低于 12 GB 最低配置；带「存档快照 + 15 秒输入复现」的新版 F9 反馈包仍在排期。

### 历史版本摘要（`0.1.2`）

### Snap 0.1.2 更新（启动器完整英文界面 + 非中文 Windows 游戏内字体热修，极速免重译升级）

- **启动器新增完整英文界面与即时语言切换**：
  - 单文件启动器内置完整双语词表（534 条中英键值），默认跟随系统 UI 语言（中文系统显示简体中文，英文及其他语言系统自动显示英文）；
  - 标题栏新增 `EN` / `ZH` 即时切换按钮，配置与硬件页新增语言下拉（跟随系统 / 简体中文 / English），点击即时生效无需重启并持久化至 `launcher_prefs.txt`（亦支持 `--lang` 与 `GTA6_LAUNCHER_LANG` 覆盖）；同步本地化硬件检测文案。
- **修复英文及其他非简体中文 Windows 上游戏内文字变方块（tofu）**：
  - 新增统一语言与 Scaleform 字库安全门禁（`pc_i18n.rs`）：在非 `chinese_simplified` 字库（`efigs` / 繁中 / 日 / 韩等）下，游戏内所有 PC 注入设置页（Display / Graphics / Controls / Mods）自动切换为 100% 纯 ASCII 英文，彻底消除设置页豆腐块；
  - 右侧无框情景按键提示 HUD 与着色器编译窗口标题同步双语化，并加入 `Segoe UI` + `GetGlyphIndicesW` 逐字覆盖校验与无 CJK 字体自动回退英文兜底；简体中文 Windows 保持原中文界面零回归。
- **极速免重译升级**：
  - 已完成 `0.1.1` 转译的老用户升级后仅更新启动器与两枚运行库（`snap_native.dll` / `snap_platform.dll`），自动跳过全部第 1–8 步（不重跑 250 GB 大文件、不重烘 `.ttpf` 纹理包、不重编着色器与 PSO 预热），直接点击开始游戏即可。
- **已知问题（诚实说明）**：
  - **第三方中文 Mod 标题**：第三方中文 Mod 自身元数据提供的中文名称/描述在英文模式（`efigs` 字库）下仍可能因原版字库不含汉字而缺字（内置设置页、Mod 管理页固定文案与按键提示 HUD 已全部 100% 纯 ASCII 英文化、0 方块）；
  - 带「存档快照 + 15 秒原始输入复现」的新版 F9 反馈包将在后续 **`0.1.3`** 起提供；
  - 2560×1440 1:1 部分路线 **1% low 倍率**与长跑显存堆碎片仍在持续优化中；**8 GB 显存**低于 12 GB 最低配置；其它 NVIDIA 型号与少量任务中期点位仍在持续跟进。

### 历史版本摘要（`0.1.1`）

### Snap 0.1.1 更新（帧生成/超分画质与崩溃修复 + 长跑显存压力掉帧修复 + 键鼠头像高亮 + PC Native v2 纹理包）

- **帧生成与超分画质/稳定性修复**：
  - **修复 FSR3/4 + 帧生成头发与阴影边缘 8×8 暗/灰块及黑斑（BUG `#30`）**：离线着色器完成 `ProducerRTShadowsModeB` 折叠、`RayQuery` `tmin_spec` 与单波组 LDS 屏障修复，EXE 切换至 RAGE 原生经典逐像素线性 RT 局部阴影管线并补录 4 支经典 RT shadowmask CS 热键；
  - **修复 `TAA2 <100%` + 帧生成专注/凝神模式整屏荧光绿与接缝（BUG `#32②`）**：修正缩放凝神路径下 `EntityMask` 错配绑定与 `CS_TAA2_Upscale` 驱动；
  - **根治帧生成空指针闪退（`P0 #33`）**：修复 `amd_fidelityfx_framegeneration_dx12.dll+0x2995` 在开启/切窗/窗口缩放/切镜时的生命周期与同步竞态，RX 9070（`FSR4 4.0.2`）与 RTX 4060 Ti（`FSR3 3.1.6`）实机开启帧生成均零错稳定运行。
- **修复原生 1440p 长跑显存压力误触发掉帧（BUG `#34`）**：
  - 为 `HIGH` 压力档及退出滞回补齐与 `MODERATE` 一致的显存绝对余量门控（`<1.5 GiB` / 滞回 `<1.75 GiB`）与主机内存余量门控，消除 16 GB 显卡仍在 ~2.5 GiB 余量时误触发 `HIGH` 导致误驱逐、掉至十几/几十帧的问题，并将 Mip 保留期改为渐进降档杜绝单帧雪崩。
- **键鼠伴侣/切角色菜单原生头像高亮与第 2 章切镜修复**：
  - 按住左 `Alt` 呼出伴侣/切角色菜单并移动鼠标选人时，选中头像现已原生显示高亮边框（直接绑定 `UiHudDataProvider._characterSwitchData`，零自绘叠层）；同步修复第 2 章双主角双向切镜（Jason ↔ Lucia）及手持 3D 手机道具误拦按键。
- **PC Native v2 纹理包（`R2-09`）与增量升级说明**：
  - 全部 57 个 `.ttpf` 纹理包切换为纯 PC Native v2 格式并彻底删除运行时纹理布局重打包桥（`tex_layout.rs` `-1,110` 行）；2560×1440 1:1 默认最高画质双卡实测：RX 9070 市中心 **`15.57 ms / 64.22 fps`**（`1% low 24.33 ms`, `>33.3 ms = 0`）、`gi=3` **`22.49 ms / 44.46 fps`**；RTX 4060 Ti 16 GB（非 ReBAR）市中心 **`37.26 ms / 26.84 fps`**；
  - **老用户增量升级**：已完成 `0.1.0` 转译的用户升级后自动跳过约 250 GB 大文件与全部 789 条视频（Steps 2/4/5），仅自动执行第 3 步纹理包 v2 升级、第 6 步着色器、第 7 步主程序更新与第 8 步 PSO 缓存预热。
- **已知问题（诚实说明）**：
  - 带「存档快照 + 15 秒原始输入复现」的新版 F9 反馈包将在后续 **`0.1.3`** 起提供（当前 F9 已支持 15 秒回放视频 + 当帧截图 + 30 秒遥测）；
  - 2560×1440 1:1 部分路线 **1% low 倍率**与长跑显存堆碎片（`Placed16M` / `RtasSlab16M`）仍在持续优化中；
  - **8 GB 显存**低于 12 GB 最低配置；其它 NVIDIA 显卡型号、部分任务中期点位及极少数非清单动态图形 PSO（后台 0.1–2 ms、0 卡顿）仍在持续跟进。

### 历史版本摘要（`0.1.0`）

### Snap 0.1.0 里程碑版本（`gi=3` 全分辨率光追反射 + PSO 架构重构 + 首批 16 支源码化着色器 + NVIDIA 性能优化第 1 轮 + 键鼠 PC 重设计第 1 批）

- **画质与 PSO 架构升级**：
  - **全局光照新增「极高（全分辨率 RT，`gi=3`）」可选档**：修复原版主机未完成的 `gi=3` 全分辨率光追镜面反射，默认 Series X 预设保持 `gi=1` 不变（在游戏内「画质设置」→「全局光照」切换后重启游戏生效）；
  - **PSO 加载架构重构第 3 步**：默认启用创建期预热架构（`GTA6_PSO_EAGER=1`），删除旧后台热集池净删 `-2,214` 行，并补录 5 条实测冷编 PSO 热键；AMD RX 9070 与 NVIDIA RTX 4060 Ti 16 GB 干净首局均实证 `fg_fresh_pso=0 / load_miss(fg)=0 / fg_disk_hit=0`。
- **首批 16 支洁净室 HLSL 源码化着色器与 NVIDIA 通用性能优化第 1 轮**：
  - 正式上线首批 **16 支洁净室自研 HLSL 源码着色器**（[`shaders_src/`](shaders_src/)，含 `BilateralGrid`、`FinalGather`、`TAA2_Resolve`、`Disocclusion`、`DepthProcessingHBO`、`CompositeNMB` 等主力 Pass），由 [`tools/shader_src_compiler/`](tools/shader_src_compiler/) + Windows SDK `dxcompiler.dll` 离线编译并在 Step 6 覆写，零运行时桥；
  - 合入 **NVIDIA 通用性能优化第 1 轮**（离线 `lane_pairs`/DXIL 编译器优化 + 非 ReBAR 机器 `StagedDefault` 显存化）；
  - **2560×1440 1:1 默认最高画质（无升采样、帧生成关）双卡实测**：
    - **AMD RX 9070 16 GB**：市中心稳态 **`15.79 ms / 63.31 fps`**（`1% low 25.28 ms`，`>33.3 ms = 0`，较上基线 `17.13 ms` 提速 `-1.34 ms`）；`gi=3` 全分辨率 RT 达 **`22.94 ms / 43.60 fps`**（`>50 ms = 0`）；
    - **NVIDIA RTX 4060 Ti 16 GB（Win10 22H2，非 ReBAR）**：市中心稳态 **`37.92 ms / 26.37 fps`**（`1% low 47.62 ms / 21.00 fps [1.256×]`，较前基线 `41.22 ms` 提速 `-3.30 ms`），`Q_COPY_0` 非 ReBAR 显存 DMA 正常工作、`d3d12_errors=0 / DeviceRemoved=0`。
- **键鼠 PC 重设计第 1 批与键鼠修复**（完整保留 `0.0.19` 大地图鼠标与右侧无框情景按键提示 HUD）：
  - **伴侣/切角色菜单 PC 重设计**：改为按住左 `Alt` + 鼠标左右选人 + 松开确认（菜单打开期间锁定 3D 视角，右 `Alt` 默认零反应）；离线键帽升级为 101 枚 v2 独立 `LALT`/`RALT` 图标，配置文件自动从 v1 迁移至 v2；
  - 修复载具氮气加速 `E` 键与 `[E]` 图标错位（#29）、钥匙克隆器 2D 方向操控与防左键误踢车（#23）、剪叉升降梯 `Shift`/`Ctrl` 操控（#27）、地铁持枪威胁左键施压（#24），并核查 `F` 键上下车路径无键鼠缺陷（#32F）。
- **音频与显存压力修复**：
  - **修复手机通话电流音（#22）**：修复卷积重采样 DSP 分区边界导致的 `46.875 Hz` 听筒电流音，实机通话谐波毛刺归零；
  - **修复低密度街区/显存预算波动误触发显存压力掉帧（#26）**：增加绝对余量滞回门控并解耦 F9 抓拍与重型 CPU 剖析。
- **增量升级说明**：已完成 `0.0.18` ~ `0.0.19` 转译的用户升级后自动跳过约 250 GB 大文件与全部 789 条视频（Steps 1–5），仅自动执行第 6 步最新着色器与 16 支源码化覆写编译、第 7 步主程序更新与约 1 秒 `data.rpf` 输入图标 v2 原位升级、以及第 8 步最新 PSO 缓存预热。
- **诚实已知问题**：
  - 8 GB 显存显卡仍低于 12 GB 最低配置（1440p 默认最高画质市区需约 7.1–7.7 GiB 本地显存）；
  - NVIDIA 其它显卡型号与部分主线中期点位仍待实机复测；
  - 帧生成（FG）开启时的专项崩溃问题仍在独立分支修复中，未并入 `0.1.0`（默认帧生成关闭不受影响）；
  - 2560×1440 1:1 最高画质下部分路线 1% low 倍率仍在持续优化中；原版 `1.0.2.1` 蝴蝶门超跑维修后受阻瞬移回退（#33）确认属原版逻辑。

### 历史版本摘要（`0.0.19`）

- **PC 原生设置页重做 + 右侧无框情景按键提示 HUD + 大地图完整鼠标操作 + 菜单滚轮/右键返回**：拆出独立顶级「画质」页签，离线重制设置页 RBF0 布局模板（居中 `< 选项 >`、去除主机 `1 / 4` 计数）；按键绑定改为左对齐动作名 + 右对齐矢量键帽图标；新增 PUBG 风格右侧无框透明情景按键 HUD（`F1` 开关）；大地图支持光标精准定位、短按左键打标、左/中键 1:1 拖拽平移、滚轮围绕光标缩放、右键返回；暂停与设置菜单支持滚轮翻页与右键返回。

### 历史版本摘要（`0.0.18d`）

### Snap 0.0.18d 超分与帧生成版本自动识别更新（基于 0.0.18c，零重译免预热）

- **AMD FSR 超分与帧生成运行时版本自动识别（取消写死文案）**：
  - **背景**：随包内置的官方签名 AMD FidelityFX SDK 2.0 运行库（`upscaler 4.1.2.4555` + `framegeneration 4.0.2.4555`）在支持 FP8 WMMA 的 RDNA4 显卡（如 RX 9070）上实际已由 FFX SDK 自动创建 **FSR 4 (`4.1.2`)** 与 **ML 帧生成 (`4.0.2`)**，但此前游戏内设置页、OSD 与日志文案写死了 `AMD FSR 3.1+` / `FSR3` / `FG x2`。
  - **改动**：改为在运行时直调官方 `ffxQuery(FFX_API_QUERY_DESC_TYPE_GETVERSIONS)` 针对当前真卡 `ID3D12Device*` 查询最高优先级提供者版本，并经跨 DLL C-ABI（`PC_SETTINGS_CABI_VER=3`）实时透传至「画质设置」页、性能监视器 (OSD) 与运行日志：
    - **AMD RX 9000（RDNA4）**：选项与说明栏显示 **`AMD FSR 4 (4.1.2)`** / **`AMD FSR 4 帧生成 (4.0.2)`**，OSD 显示 **`FSR4`** / **`[FG4 x2]`**；
    - **AMD RX 6000/7000 与 NVIDIA RTX**：诚实识别并显示 **`AMD FSR 3.1 (3.1.6)`** / **`AMD FSR 3 帧生成 (3.1.6)`**，OSD 显示 **`FSR3`** / **`[FG3 x2]`**；
    - 保持 `settings.json` Schema v2 向后兼容，默认 TAA2 1:1 + 帧生成关闭时维持零 FFX DLL 加载。
- **极速免重译升级**：已完成 `0.0.18` ~ `0.0.18c` 转译的用户升级后自动跳过全部第 1–8 步（零重译、零重跑视频/着色器/PSO 预热），直接点击开始游戏即可。

### 历史版本摘要（`0.0.18c`）

- **修复游戏中动态关闭 AMD FSR 3 帧生成或切换超分模式触发 GPU 挂死 `0xDEADD312`（`0x887A0006 DXGI_ERROR_DEVICE_HUNG`）的 P0 闪退**：
  - **根因**：UI 线程调用 `framegen::set_live_mode(Off)` 时未排空图形直连队列（`Q_DIRECT_0`）即同步执行 `ffxDestroyContext`，销毁了仍在 GPU 执行中的 FFX 内部堆/资源；同样在交换链尺寸变化与 `gta6_native_fsr_destroy` 时缺少直连队列同步排空。
  - **修复**：将 FFX 帧生成销毁延迟至 `+2` 帧 Present 边界并在 `FG_RUNTIME` 锁外排空 `Q_DIRECT_0`，同时在 `dims_changed`、`resize_swap_chain_buffers` 与 `gta6_native_fsr_destroy` 前同步等待在途 GPU 命令完成。
- **修复在 3D 中切画质预设（如低画质 <-> 默认高画质）或开关 FSR/FG 后触发 `0xC0000005`（`snap.exe+0x7b5799` 空指针读）的 P0 闪退**：
  - **根因**：`pc_settings.rs` 原先在 Present 线程直接硬调 `ApplyPendingSettings (0x022429d0)`，既与渲染工作线程并发竞态，又绕过了引擎 `ExecuteDeviceReset (0x02473560)` 的全部 48 个子系统重建回调（含 `cb#11 0x03292f80 -> 0x00cc38a0` 分配/释放 CSM 透明与粒子阴影 RT `[0x084dcc18]`）；此外 `NeedsReset (0x022448c0)` 漏检了 `0x59c / 0x5a0 / 0x5a9` 三个字段。
  - **修复**：改为对齐引擎原生 `RequestDeviceReset (0x02473670)` 流程，在下一安全帧边界由主循环暂停工作线程、等待 GPU 空闲并按序执行全部 48 个重置回调，同时补齐 CSM 透明/粒子阴影 RT 变更检测（RX 9070 实机 3D 4 轮连续切换验证 `ExitCode=0` 零崩溃）。
- **优化「控制」设置页「输入设备」选择**：将原先两行独立单选合并为单一原生互斥切换器（`<键盘鼠标>` / `<手柄>`），操作更清晰直观。
- **极速免重译升级**：已完成 `0.0.18` / `0.0.18a` / `0.0.18b` 转译的用户升级后自动跳过全部第 1–8 步（零重译、零重跑视频/着色器/PSO 预热），直接点击开始游戏即可。

### 历史版本摘要（`0.0.18b`）

- **修复「显示设置 / 画质设置」无法切换子页且无法保存应用（导致 AMD FSR 3.1+ 超分与 AMD FSR 3 帧生成不可见）的 P0 冲突**：
  - **根因**：`0.0.18` 合并 Mod 管理页时，`pc_settings_ui.rs` 的 `RADIO_GRP_MOD_QUICK` / `RADIO_GRP_MOD_ITEM`（`10 / 11`）与 `pc_gfx_settings_ui.rs` 的 `RADIO_GRP_GFX_SUBPAGE` / `RADIO_GRP_GFX_ACTION`（`10 / 11`）发生 ID 撞号，点击「画质设置」或「应用并保存更改」均被误路由至 Mod 刷新逻辑。
  - **修复**：将显示/画质 `RADIO_GRP` 独立迁移至 `20 / 21` 并在 `gta6_pc_settings_on_radio_pressed` 提升为顶层显式 `match` 分支（编译期拦截重复常量）；同步修复切至「Mod 管理 / 控制」时的 GFX 资源清理顺序，收紧 KBM `CText` 命名空间上界至 `0x7F09_FFFF`，并新增 `test_settings_ui_namespaces_and_radio_groups_strictly_disjoint` 单元测试锁死全部 `RADIO_GRP` / 分类 / `CText` 命名空间互不重叠。
- **极速免重译升级**：已完成 `0.0.18` / `0.0.18a` 转译的用户升级后自动跳过全部第 1–8 步（零重译、零重跑视频/着色器/PSO 预热），仅更新启动器与 `snap_platform.dll` 即可直接开始游戏。

### 历史版本摘要（`0.0.18a`）

- **修复 16 GB 内存电脑启动约 5–6 秒必现 `0xDEAD0001` 闪退（P0）**：
  - **根因**：`safety.rs` 与 `pc_platform.rs` 原安全熔断器在 `GlobalMemoryStatusEx().ullAvailPageFile < 2 GiB` 时无宽限立即强杀进程（`streak=0`，且 `platform` 未给 `native` 留提前量）；16 GB 内存电脑启动分配约 11 GiB 提交额度（空闲物理内存仍有 >5 GiB）时，剩余页面文件提交额度恰好回落至 ~1.4 GiB，在 Windows 自动扩展系统托管页面文件之前即被误杀。
  - **修复**：改为两档持续提交耗尽熔断（`< 512 MiB` 持续 `4.0 s` 或 `< 256 MiB` 持续 `1.5 s`，且 `platform` 端对提交与物理内存统一预留 `+1.5 s` 提前量给原生后端释放 128 MiB 压舱石与黑匣子落盘）；同时为 `mem_pressure.rs` 内存压力分级与启动期 `PSO_HOT_PREWARM` 接入 `AvailPageFile` 提交余量感知（`< 2.0 / 1.5 / 1.0 GiB` 自动分级释放空闲池与无损暂停预热，页面文件扩展后自动恢复）。
  - **启动器排查引导**：若真因固定小页面文件或系统盘满导致持续提交耗尽退出 `0xDEAD0001`，启动器现在会给出清晰的 Windows 虚拟内存（页面文件）自动管理排查指引。
- **极速免重译升级**：已完成 `0.0.18` 转译的用户升级后自动跳过全部第 1–8 步（零重译、零重跑视频/着色器/PSO 预热），仅更新启动器与两枚原生运行库即可直接点击开始游戏。

### 历史版本摘要（`0.0.18`）

- **新增游戏内「显示设置 / 画质设置」原生页、AMD FSR 3.1+ 超分与 AMD FSR 3 帧生成**：
  - 暂停菜单新增逐项可调的显示与画质设置页（66 项活跃画质项 + 14 项专家流送项，15 秒分辨率确认回滚、实时 DXGI 显存条、`F10` 精简/详细双口径 OSD）；
  - 原生集成 **AMD FSR 3.1+ 超分**（可调渲染比例与 RCAS 锐化，默认保持 TAA2 1:1 零画质降级）与 **AMD FSR 3 帧生成**（显式派发 `NO_SWAPCHAIN_CONTEXT_NOTIFY`，设置页手动开启、默认关闭时 `0` 次加载 FG DLL，支持 4K 独立 UI 渲染目标，OSD 强制双口径 `Nat XX -> Disp ZZ [FG x2]`）；
  - 随发布包内置官方签名 **AMD FidelityFX SDK 2.0** 三个 MIT 运行库（`loader` + `upscaler` 55.00 MiB + `framegeneration` 28.30 MiB，合计 83.34 MiB）并由启动器自动同步至转译目录，同时补录极高预设 129 条 PSO 入随包内置热集（清单 `106,696` 行、热种子 `3,594` 键、干净首局 `cold_compile=0 / load_miss=0 / fg_fresh_pso=0`）。
- **新增原生 Mod 加载器与手机 Mod 图标**：
  - 支持扫描 `Mods/<名称>/` 目录与 `ws_start`/`ws_stop` 热启停修改器（如 `WorldSmith`），在设置页提供原生 **「MOD 管理」** 顶栏页签并在手机主屏第 11 格注入原生 **「Mod」** 图标入口（无 Mod 时零开销）；
  - 重构为严格 10 节 W^X PE 布局并修复 `.reloc` 页升序恢复 ASLR，同时键盘采集改走标准 Win32 `WM_KEY*` 路径原生遵循 `WH_KEYBOARD_LL` 消除浮层按键穿透。
- **键鼠体验专项修复（Xbox 手柄 100% 原样透传）**：
  - **驾驶自由视角不再强制自动回正**：构建期改写 `camOrbitOrientationComponent`（`0x007c5ee1`），键鼠驾车停手零漂移，切手柄瞬间恢复原版自动回正；
  - **偷车打火改成长按 `R` 1.80 s**：砍掉旧左键/空格/回车与假双摇杆模拟，直驱 360° `[R]` 进度环与教学文案，松手回落，手柄双半圆原样透传；
  - **BUG #18 & #19**：新增 250 ms 按键手势仲裁器与仅哈希 `ActionNode` 解析（短按 `↑` 开手机、长按 `↑` 进 AI 窥视互不误触）；武器柜迁至 `[TAB] 装备`、`87` 复归 `RMB` 并新增活跃提示掩体抑制（`Q` 不再冲突）。
- **核心流送加载与稳定性修复（BUG #20 & #21）**：
  - **BUG #20（剧情切镜建筑与室内加载慢）**：`pc_storage.rs` 落地 `FILE_FLAG_OVERLAPPED` 异步重叠读、线程局部可复用 `zlib` 解压、跨队列 FIFO 公平调度与积压滞回突发并发，RX 9070 实测 `mark_005` 切镜落位耗时由 `7.99 s` 降至 **`3.78 s`（提速 `-52.7%`）**；
  - **BUG #21（看门狗 `0xDEAD6903` 误杀）**：吞并独立 `Alt` 触发的 `SC_KEYMENU` / `SC_MOUSEMENU` 系统菜单激活，在模态循环/拖拽/最小化期间暂停 15 秒无新帧看门狗（绝不放松 3 秒 GPU/Present 熔断），`WM_CLOSE` 置干净退出标志并改 `256 KiB BufWriter` 刷盘，`Alt` 静置 20+ s 稳态不中断、`Alt+F4` 干净退出 `ExitCode=0`。
- **增量升级说明**：
  - 已完成 `0.0.17` / `0.0.17a` 转译的用户升级后自动跳过约 280 GB 大文件、全部 789 条视频与着色器（Steps 1–6），仅自动同步 FFX 运行库并快速重跑第 7 步主程序重链接与第 8 步最新 PSO 种子（约数秒至十余秒）即可游玩。
- **已知问题（诚实说明）**：
  - **均帧与 1% low 倍率（默认 1440p 1:1 最高画质、TAA2、帧生成关）**：RX 9070 稳态实测 `city_1209` **`16.26 ms (61.49 fps, 1% low 24.23 ms [1.49×], >33.3=1)`**、`drive_real` **`17.78 ms (56.23 fps, 1% low 24.50 ms [1.38×], >33.3=0)`**——默认 1:1 下 `drive_real` 均帧与 1% low 倍率仍未全线达目标线（可通过新开放的画质设置页 / FSR 3.1+ 超分或帧生成按需调节）；
  - **需重启生效画质项**：画质页中 `25` 项（含部分极高预设项）属于 `Restart-Only`，修改后需重启游戏生效；
  - **未覆盖硬件与环境**：HDR（当前 SDR 交换链置灰）、双实体屏跨屏切换、高刷物理 VRR 屏肉眼帧生成手感、6 核 12 线程物理机及合入终版在远程 **RTX 4060 Ti** 上的回归未在本轮重测（Phase 4 独立分支已验证 RTX 4060 Ti 1440p FSR 67% + FG `Nat 30 -> Disp 60`）。

### 历史版本摘要（`0.0.17a`）

- **第一章终局《游客陷阱》「狂点左键」挣扎 QTE 点不动修复（P0，Xbox 手柄 100% 原样透传）**：
  - **纯原生补齐 `ActionNode::DispatchInputEvent (0x041c6040)` 事件派发**：RAGE 挣扎条状态机（`0x04672fa0 → 0x04673b10`）与近战连击输入缓冲（`cb3 @ 0x04639240`）不轮询通道当前值，只依赖动作节点回调事件（`cb1 @ 0x046558a0`、`cb2 @ 0x046558c0`、`cb3`）；补齐无白名单通用派发并严格按 `SimpleBinding` 原生触发模式分流（`mode == 3` 上升沿 1:1 计次，`mode == 6` 按住连发）；
  - **新增 `DigitalEdgeState` 无损快速连点边沿队列**：消除 10+ Hz 狂点或帧间 `up+down` 被布尔锁存合并吞边沿的问题，同时完整保留常规长按语义（瞄准/射击/奔跑/长按退出）；
  - **RX 9070 第一章终局实机验收**：黑面罩背后擒抱 `[LMB]` 圆形白环（`321 INPUTHC_0xadeaf48c`）在 10 Hz / 5 Hz 狂点下稳定 1:1 触发上升沿（`321:78`），白环在 +1 s 即涨至 ~75% 并顺畅拉满挣脱反杀（对照持续长按负向对照：`321` 在第一段 0 次重复上升沿、+1.9 s 白环仍为空灰，仅走引擎原生慢速兜底），常规近战/暂停/自由漫游零回归。
- **极速零重译增量升级说明**：
  - 本热修**仅改动 `assets/snap_platform.dll` 与启动器/教程**，`snap_native.dll`、着色器、PSO 清单与主程序 `snap.exe` 相对 `0.0.17` 零改动；已完成 `0.0.17` 转译的用户升级后自动跳过全部第 1–8 步（零重译、零重跑 PSO 预热）即可直接游玩。
- **已知问题（诚实说明，与 `0.0.17` 一致）**：
  - 2560×1440 1:1 最高画质下，RX 9070 稳态实测 `city_1209` **`16.32 ms (61.27 fps, >33.3=0)`**、`city_2148` **`16.44 ms (60.82 fps, >33.3=0)`**、`drive_real` **`17.91 ms (55.84 fps, >33.3=2)`**——**`drive_real` 均帧与三路线 `1% low` 倍率（`1.48×–1.63×`）仍未全线达目标线**；
  - **BUG #11 原剧情摩托追逐节点**、**键鼠 `#12/#14/#16` 原剧情点位** 及 **320 Hz 高刷 + 驱动叠加层环境** 待玩家实机复测确认；本版未追加远程 **RTX 4060 Ti** 实测；
  - 实验性双在途帧 3/4 槽资源环开关保持默认关闭。

### 历史版本摘要（`0.0.17`）

- **性能收口专版：BUG #11 追杀区粒子雪崩根治 + 1% low 录制尾帧治理 + PSO 热集第 4+5 轮 `G6SD0002`**：

- **BUG #11（P0）追杀区粒子雪崩掉帧修复**：
  - **纯原生修正 `PcProgram +0x27` ABI 错位**：修复自早期提交引入的 `PcProgram` 字段布局错位导致未改写 RAGE 粒子分发器跳过推送 `emitter_slot`、全部 GPU 粒子发射器挤入 `slot 0` 持续滚雪球出数万至数十万幽灵粒子的根因；
  - **RX 9070 1440p 1:1 实测**：原卡至 `19 fps` 的空水泥桥 `mark_004` 恢复至 **`62.2–66.8 fps`**（`14.98 ms`, `1% low 20.78 ms`, `>33.3 ms = 0`），灌木点位 `mark_003` 达 **`65.1 fps`**（`15.36 ms`, `1% low 19.45 ms`, `>33.3 ms = 0`），粒子光栅计算 `P95` 压降约 `97.5%`。
- **`1% low` 录制尾帧与气泡治理（零画质/分辨率/光追降级）**：
  - **命令录制与描述符热路径瘦身**：落地单调用纹理屏障相邻/重叠 mip/array 区间合并（每帧减少 `129–321` 条屏障）、每命令列表 `ExecuteIndirect (sig, argbuf)` 缓存（命中 `96.1%–98.3%`）、`CopyDescriptors` 连续源句柄合并（单段直走 `CopyDescriptorsSimple`）；
  - **动态几何预解码有界 LRU 守卫**：定位 `drive_real` 汽车旅馆点位高频远距 LOD 切换暴露的 `dxr_geom_sidecar` 无效重复解码缺陷，新增有界 `hot_repeat` 预解码守卫（显存承压立刻归零），同步将缓冲上传批上限提至 `1,024`、`Normal` 压下离线备用 slab 增至 `2`；
  - **同条件实测收益**：同会话 `city_1209` `1% low` 降低 **`2.10 ms`**（`FRAME_TRACE` 降低 **`2.33 ms`**），`drive_real` 重复几何解码 CPU 耗时（原 `2.003 ms/f`）双双跌出 Top-30，录制线程同步停顿次数降 `67%`。
- **PSO 热集第 4+5 轮收口（`G6SD0002` + 只读 `shaders.rpf` 按需借用）**：
  - 补录清单外动态蓝图（`bp_id=74204`）等实测键，随包热种子扩至 **`3,251` 键**，并新增零 DXIL 落盘的紧凑描述符包 **`G6SD0002`**（`1,600` 项，`110,388 B`）与两阶段门控预加载，对极少数延迟至 3D 才注册的阶段直接从只读 `shaders.rpf` 按需借用并通过 5 层校验（每趟仅借用 `4` PSO / `22.3 KiB` / `0.11–0.18 ms`, `fail=0`）；
  - **干净首局实测**：全部 12/12 趟 RX 9070 跑测 **`WORLD_ANCHOR fg_disk_hit = 0/0.0 ms`**、B 类动态 Gfx 全部归零（`newgame` 全程 `0/0.0 ms`、`city_1209` Clean S1 `gfx=0 / comp=0`）、`cold_compile = 0 / load_miss = 0 / fg_fresh_pso = 0`。
- **增量升级说明**：
  - 已完成 `0.0.16` 转译的用户升级后自动跳过约 280 GB 大文件、全部 789 条视频、着色器与主程序重链接（Steps 1–7），自动同步新版运行库并按更新后的 PSO 清单刷新一次第 8 步以生成最新 `3,251` 键种子与 `G6SD0002` 描述符包。
- **已知问题（诚实说明）**：
  - 2560×1440 1:1 最高画质下，RX 9070 3 趟稳态均值实测 `city_1209` **`16.95 ms (59.01 fps, >33.3=0/3r, r2 16.49 ms)`**、`city_2148` **`16.53 ms (60.51 fps, >33.3=2/3r)`**、`drive_real` **`17.85 ms (56.01 fps, >33.3=3/3r)`**——**`drive_real` 均帧与三路线 `1% low` 倍率（`1.48×–1.63×`）仍未全线达目标线**；
  - **BUG #11 原剧情摩托追逐节点**、**键鼠 `#12/#14/#16` 原剧情点位** 及 **320 Hz 高刷 + 驱动叠加层环境** 待玩家实机复测确认；本版未追加远程 **RTX 4060 Ti** 实测；
  - 实验性双在途帧 3/4 槽资源环开关 **`GTA6_EXP_INFLIGHT_2` 保持默认关闭**。

### 历史版本摘要（`0.0.16`）

- **BUG #13（P0）跟马提亚飙车进城掉帧/卡顿修复**：
  - **后台流送与内存预清零不再抢核**：3D 活跃期将后台流送解压与内存预清零改为自适应并发并避开主渲染核心，避免高速进城流送高峰挤占渲染与音频线程；
  - **单帧纹理爆发改 128 MiB 异步暂存环 + 环回回收**：消除大批量纹理加载时的同步回退拷贝与池未命中阻塞（实测 `fb_tot=0 / pool_miss=0`）；
  - **32 GiB 机 RAM 压力误判修正**：修正 32 GiB 物理内存机器在可用内存充裕时误触发内存压力阈值导致的抖动。
- **PSO 热集第 3 轮收口（随包内置 3,224 键，零画质/光追降级）**：
  - 将 13 号单飙车进城新增的 10 个重型 PSO 与夜店点位（Nine1Nine）24 个漏键写入随包内置热集表（`pso_hot_seed_w64_v6.bin` 共 `3,224` 键）；
  - 干净首局实测：夜店点位锚点后 `fg_disk_hit` 由 **`28 次 / 30.1 ms`** 降至 **`4 次 / 0.8 ms`**（`cold_compile=0 / load_miss=0`）；RX 9070 1440p 1:1 最高画质无升采样稳态实测：`city_1209` **`62.8 fps`**（`15.92 ms`）、`city_2148` **`61.0 fps`**（`16.41 ms`）、`drive_real` **`57.0 fps`**（`17.55 ms`），三路线 `>33.3 ms` 慢帧全归零。
- **键鼠第 8 轮修复（Xbox 手柄 100% 原样透传）**：
  - **过场与交互场景长按 `LMB`/`E` 无反应（`#12/#14`）**：`is_pause_menu_open` 改由原生 HUD 管理器查询真实暂停菜单与设置菜单状态，不再将黑屏过渡或活跃脚本场景误判为暂停菜单，保留 `Esc` 正常开关暂停与恢复；
  - **手持照片/笔记本检视 `X`/`Y` 无反应（`#16`）**：补齐物品检视界面核心动作放行，同时保持自由漫游下 `X`/`Y`/`Q`/`E` 零菜单串扰。
- **极速增量升级说明**：
  - 已完成 `0.0.15` 转译的用户升级后自动跳过约 280 GB 大文件、全部 789 条视频、着色器与主程序重链接（Steps 1–7），仅同步新版运行库即可启动；老用户可在启动器可选重跑一次第 8 步以立即同步全量 3,224 键内置 PSO 热种子（新装用户自动包含）。
- **已知问题（诚实说明）**：
  - 2560×1440 1:1 最高画质下，**`drive_real` 均帧（`17.55–17.57 ms`）与三路线 1% low 倍率（`1.36×–1.48×`，候选回归 `1.405×–1.460×`）仍高于目标线**；
  - 尚未在 **6 核 12 线程物理机** 与 **320 Hz 高刷 + 驱动叠加层** 环境下实测，需依靠新日志等玩家实机反馈；
  - 键鼠 **`#12/#14/#16` 原剧情点位** 待玩家实机复测确认；本版发版期间 **RTX 4060 Ti 远程机不可达**，未追加 `0.0.16` 实机复测；
  - 实验性双在途帧 3/4 槽资源环开关 **`GTA6_EXP_INFLIGHT_2` 保持默认关闭**。

### 历史版本摘要（`0.0.15`）

- **键鼠 R6 + R7 专项修复（Xbox 手柄 100% 原样透传）**：
  - **洗游艇喷水枪等混合瞄准视角转动（`#4`）**：修复同帧背景相机抢吞活跃瞄准相机鼠标增量的问题，同步 `ActionNode[6..11]` 与摇杆兜底，确保 `RMB` 瞄准与混合相机可正常转动且零双倍旋转；
  - **第一章终局《游客陷阱》R 反击与近战 P0**：补齐三段埋伏反抗 QTE 与二阶段抱摔读取的 `308 INPUT_MELEE_ATTACK_RESIST` 并归属左键 `[LMB]`（随近战攻击改键原子镜像）；放行手持近战武器（`GROUP_MELEE` 小刀/球棒等）；将近战格挡/反击（`315/316`）统一至 `Space` 并与 `RMB` 锁定（`307`）解耦；修正缠斗转身（`325`）改 `Ctrl`、推搡（`836/299/683`）改 `R`；
  - **偷袭抓取（`#9-A`）、查克武器店 `Q/E`（`#10`）与自行车/摩托键位解耦（`#5`）**：修复空手状态恒判持枪导致近战抓取 `[LMB]` 被拦的根因并增加手机打开时近战压制；补齐武器店顶栏切换页签动作 `453/454`（`Q/E`）；自行车/摩托俯仰迁至 `LShift/LCtrl`（副键 `Numpad8/5`）、`S` 渐进前刹、`Space` 后刹、`E` 车铃、`J` 兔跳，同步单一真源键帽图标。
- **音频与 HUD / 手机文字 P0 修复**：
  - **根治全局突然无声音（`#6/#9-B`）**：核对原版 Opus 音频状态机后补齐 `Reset`/`Close` 队列清理与 `Open` 残余槽位防御回收，彻底消除队头死锁（RX 9070 与 RTX 4060 Ti 高频开关 `12,518–20,824` 次压测全程 `err=0 / orphan_ws=0 / q_stuck=(0/0)`、`spatial skips=0`）；
  - **根治手机「聊么」与 HUD 动态文字缺字乱码（`#7`）**：为全部动态映射纹理提供独立持久上传背衬与脏行带拷贝，并在直连图形队列头单批刷出保 WAR/RAW 顺序（手机「聊么」全部 7 行联系人、聊天详情页与主屏通知恢复 100% 完整清晰）。
- **流畅度、Present 周期卡顿与 PSO 首局体验优化（零画质/分辨率/光追降级）**：
  - **Present 周期卡顿治理（`#8`）与鼠标快转 Mip 颠簸优化**：`Present` 前释放直连队列锁、默认移除与 `ALLOW_TEARING` 冲突的 Waitable 等待对象、抑制同尺寸冗余 `ResizeBuffers` 并合并动态纹理直连上传批次；在显存正常压力下延展视锥外 Mip 驱逐窗（800°/s 鼠标快转 1% low 降低 `12.5 ms`、`>25 ms` 慢帧降 `95%`）；
  - **PSO 升级写回修复与「干净首局即预热」内置热集（`#1`）**：修复历史膨胀 `pso_hot_keys` 永久写回断链（升级有界版本化 `G6HK0002`）、预热上限提至 `3,584` 并在启动 `~0.5 s` 双层预热，补齐 648 支 `CS_RaytracingResolve` 与 503 条双波实测捕获规范键入随包内置表（干净首局 RX 9070 `WORLD_ANCHOR` 前台加载归零、`city_1209 61.1 fps / city_2148 61.8 fps / drive_real 56.5 fps` 且三路线 `>33.3 ms` 全归零；RTX 4060 Ti 干净首局前台 PSO 加载由 `1,838 ms` 压至 `66.9 ms`、`>=20 ms` 尖刺归零、1440p 市区升至 `25.8 fps`）。
- **增量升级说明**：
  - 已完成 `0.0.13` / `0.0.14` 转译的用户升级后自动跳过约 280 GB 大文件、全部 789 条视频与着色器（Steps 1–6），仅需几秒自动重跑第 7 步主程序更新即可游玩；老用户也可在启动器内手动重跑一次第 8 步以立即生成最新全量内置 PSO 热集种子（新装用户自动包含）。
- **已知问题（诚实说明）**：
  - 2560×1440 1:1 最高画质下，全路线 **1% low 倍率（RX 9070 `1.32×–1.52×`）仍高于 `1.25×` 目标线**；
  - 除 RX 9070 / RTX 4060 Ti 外的其它 **NVIDIA / AMD 显卡长时游玩稳定性**、320 Hz 高刷 + Adrenalin 叠加层下的 Present 周期表现、数小时长局音频与洗游艇实景/真实自行车物理手感待玩家实机反馈闭环；
  - 实验性双在途帧 3/4 槽资源环开关 **`GTA6_EXP_INFLIGHT_2` 保持默认关闭**（开启会增加 +1 帧输入延迟且默认关闭在 1% low 上更优）；
  - 进入 3D 后由引擎动态新建的极少数延迟蓝图（`bp_id >= 74,198`）及开放世界随机车流稀有组合在首次遇见时仍可能触发 1 次短暂加载，并会在下局由本地热键自动消除。

### 历史版本摘要（`0.0.14`）

- **键鼠第 5 轮修复**：修复非暂停 3D 局内菜单上下文门控（安全屋床睡觉 `X`、手机主屏提醒 `X`、武器轮盘 `E/Q`、衣柜/商店，暂停与大地图零回归），补齐台球瞄准/拉杆/旋球轴向与通用鼠标增量→模拟轴通路（按住 `RMB` 移动鼠标平滑转杆且停手零弹回）。

### 历史版本摘要（`0.0.13`）

- **RDNA2 `32.0.21045.35002` 像素着色器预热崩溃离线根治 + 描述符尾帧专项优化（零降质）**：离线新增 `opt.rs::guard_sunk_input_sample_coords()`（严格 IEEE-754 恒等 `fadd -0.0`），同驱动 RDNA2 全量 `96,375/96,375` 预热 0 崩溃通过；落地 `P380` 紧凑静态池与原地 L2 热动态槽位复用（新建描述符降 `44%–48%`，RX 9070 1440p 市中心达 `60.8–61.4 fps`、RTX 4060 Ti 1440p 市区 `24.9 fps` / 驾驶 `20.3 fps`）。

### 历史版本摘要（`0.0.12`）

- **RX 6000 / RDNA2 预热 PBQP 崩溃修复 + 60 fps 性能突破 + 体验修复**：离线保留 waterfall 循环 `getDimensions` 句柄一致性并补齐预热 SEH 黑匣子；新增 `dag_collapse.rs`（`CS_ScreenProbes_ActivateRays -92%`）、GPU 等待省略与主线程物理核隔离（RX 9070 1440p 市中心突破 `60 fps`）；修复开场 Logo 5.75× 加速、44.1 kHz 音频撕裂（掉包归零）与跨区 `MEM_PRESSURE` 震荡掉帧。

### 历史版本摘要（`0.0.11`）

- **第 4 轮键鼠补完 + Low 帧尾帧专项优化（零降质）**：修复手机 `Backspace` 逐级返回与退出（按 `Esc` 不弹暂停）；修正吃苹果等 13 处 Xbox 提示图标回退错位并统一为单一真源；落地异步纹理流送、资源/分配器池化与几何后台预解码（RX 9070 1440p 1:1 `1% low` 降低 `4.5%–18.9%`、`>25 ms` 慢帧减少 `36%–99%`）。

### 历史版本摘要（`0.0.10`）

- **键鼠操作 5 项专项修复**：修复家里长按 `Esc` 关电视误触发「休息」（界面切换须先松手，保留短按 `Esc` 开关暂停）；新增撬锁与偷车点火（搭线启动）键鼠统一「按住涨 / 松开落」操作（手柄原版摇杆操作不变）；修复来电通知横幅与切窗场景按键失灵；修复按 `TAB` 打开武器转盘把鼠标箭头拉到前台的问题（光标保持隐藏锁定、松开无甩镜头）。

### 历史版本摘要（`0.0.9`）

- **帧数与流畅度再提升（零画质/分辨率/光追降级）**：
  - 进一步优化 CPU 主线程多核调度、渲染录制热路径与 Wave32 离线着色器生成（净精简约 99.5 万条 Wave32 指令），城市与驾驶场景帧数提高、慢帧与卡顿减少；
  - **1:1 原生最高画质无升采样实测**：AMD RX 9070 16 GB（Win11）1440p 市中心漫游约 **`56–57 fps`**、驾驶约 **`52–53 fps`**（`>33.3 ms` 慢帧归零），1% low 明显改善；NVIDIA RTX 4060 Ti 16 GB（Win10 22H2 + i5-12490F）异步计算（`Q_COMPUTE`）耗时降约 **`24%`**、关键 Compute 批量剔除 Pass 降 **`37%–98%`**，1440p 驾驶均耗时降至约 **`50.8 ms`**（约 `19.7 fps`，1080p 驾驶约 `25.3 fps`）、1440p 市区约 **`23.7–24.1 fps`**，6 核市中心音频轻微欠载进一步减半至 `<0.4%`（过场与驾驶均为 `0`）。
- **未开启 Resizable BAR 的 N 卡显存访问优化**：
  - 针对未开启 Resizable BAR 的机器，将 `CS_InstanceRotationFixup` 等高频计算缓冲改为直接驻留本地显存并批量同步，不再走慢速 PCIe 系统内存路径，相关计算阶段耗时最高降低 **`95%`**。
- **修复换新版着色器后 N 卡首跑闪退**：
  - 修复更换新版着色器后首次加载集中编译超过 30 秒时，可能被主机版遗留的 30 秒心跳超时机制误杀闪退的问题。
- **增量升级与适配范围说明**：
  - 已完成 `0.0.8` 转译的用户升级后自动跳过约 280 GB 大文件、全部 789 条视频与主程序重链接，仅自动更新着色器与缓存预热；
  - 当前仅在 **AMD RX 9070 16 GB（Win11）** 与 **NVIDIA RTX 4060 Ti 16 GB（Win10 22H2）** 完成实机验证，最低要求 12 GB 显存（RX 6000+ / RTX 20+），推荐 16 GB 显存；8 GB 显存 / 老架构适配与画质调节选项仍在后续排期，其它型号尚未逐一实机覆盖，Intel 显卡未支持。

---

## 配置要求（以 `0.0.18` 时点为准）

> **诚实说明**：以下硬件与系统兼容性结论均以当前正式发布版本 **`0.0.18`**（tag `v0.0.18`）的实测状态为准，不夸大、不隐瞒已知限制。

### 配置一览

| 项目 | 最低配置 | 推荐配置 |
|---|---|---|
| **操作系统** | 64 位 Windows 10 2004 (19041)+<br>（须显卡与驱动支持 D3D12 增强屏障；**Win10 22H2 已实机验证通过**） | 64 位 Windows 11 22H2 / 24H2+ |
| **处理器** | 支持 AVX2 / FMA / F16C / BMI1 / BMI2 / ADX / LZCNT / AES-NI / PCLMULQDQ / MOVBE / POPCNT / SSE4.2（Intel 6 代+ / AMD Ryzen 1000+） | 6 核 12 线程及以上现代 CPU<br>（AMD Zen 2+ 自动启用原生优化路径） |
| **显卡（已实机验证）** | **AMD** RX 6000+ / **NVIDIA** RTX 20+（12 GB 显存，须支持 DXR 1.1 / Mesh Shaders / Enhanced Barriers / SM 6.6） | **AMD** RX 7000/9000 / **NVIDIA** RTX 40+（16 GB 显存；**RX 9070 16 GB 与 RTX 4060 Ti 16 GB 均已实机验证通过**） |
| **显存** | **12 GB**（8 GB 显存低于最低配置、尚未适配） | **16 GB 及以上** |
| **系统内存** | **16 GB**（须保留 ≥ 16 GB 系统页面文件并关闭高内存后台程序） | **32 GB 及以上** |
| **硬盘空间** | 转译目标盘预留 **≥ 320 GB** 可用空间（完整产物约 280–290 GB，强烈建议 SSD） | 非系统盘 NVMe SSD，预留 ≥ 320 GB |
| **操控外设** | 免手柄原生键鼠 / Xbox 手柄（XInput） | 原生键鼠 + Xbox 手柄无缝共存 |

### 1. AMD 显卡（当前可玩）

- **实机验证型号**：目前在 **AMD Radeon RX 9070 16 GB** 上完成完整 3D 实机验证（2560×1440 最高画质、内部渲染比例 1:1、无升采样、不锁帧），开场与轻载场景约 60–73 fps，开放世界市中心漫游约 **59.0–60.5 fps**（单趟可达 `60.7–61.3 fps`，`city_1209` 3/3 趟 `>33.3 ms = 0`）、驾驶约 **56.0 fps**（`17.85 ms/帧`）、追杀区空桥 `mark_004` **66.8 fps** / 灌木区 `mark_003` **65.1 fps**（`>33.3 ms = 0`）；并已在 RDNA2 架构硬件（`0x13C0`，同款 `32.0.21045.35002` 驱动）上验证第 8 步全量 `96,375/96,375` PSO 预热 0 崩溃通过。
- **硬件与驱动要求**：需支持 DXR 1.1、网格着色器（Mesh Shaders）、D3D12 增强屏障（Enhanced Barriers）、Shader Model 6.6 与百万级视图堆（对应 RX 6000 / RX 7000 / RX 9000 系列，驱动最低 Adrenalin 23.2.1，强烈推荐最新正式版；`0.0.12~0.0.13` 已离线根治 RX 6000 / RDNA2 第 8 步预热两类驱动编译器崩溃；RX 5000 及更早显卡不支持 DXR 1.1 与网格着色器）。**除 RX 9070 16 GB 外的其它 AMD 独显 3D 帧率尚未逐一实机测试。**
- **系统与 Agility SDK**：要求 64 位 Windows 10 2004 (19041)+ 或 Windows 11（推荐 Win11 22H2+）。发布包已随带微软官方可再分发 D3D12 Agility SDK（`d3d12/D3D12Core.dll` 1.621.0），在驱动支持 D3D12 Enhanced Barriers 的环境下自动加载。
- **显存要求与 8 GB 显存警示**：
  - `0.0.3` 零画质降级纯原生释放优化后，2560×1440 最高画质 1:1 实测本地显存占用：开场/植被轻载约 **6.7–7.0 GiB**，高速驾驶/市中心漫游约 **7.1–7.7 GiB**，跨区与长时移动可真实回落不再单调只增；因此**显存最低 12 GB、推荐 16 GB+**。
  - **8 GB 显存显卡（例如 RX 9060 XT 8 GB）仍低于最低配置、尚未完全适配**：在 1440p 默认最高画质下的市中心与跨区卸载场景仍超出本地显存预算约 **0.6–1.4 GiB**，溢出至系统共享内存/页面文件可能导致卡顿或被内存保护终止退出（`0xDEAD0001`）。本程序不会自动降质；8 GB 显存用户可尝试在启动器下拉框改选 1080p，并通过 `F9` 回传 `mem_ledger.txt` 协助评估。
- **内存要求**：`0.0.3` 3D 稳态物理内存已压至约 **7.8–9.5 GiB**（10 分钟多区末态约 **10.4 GiB**），虚拟内存提交稳态约 **17.6–20.0 GiB**（10 分钟峰值约 **24.7 GiB**）。**最低 16 GB、推荐 32 GB+**（16 GB 内存用户请确保系统页面文件 ≥ 16 GB 并关闭浏览器等高内存占用程序）。

### 2. NVIDIA 显卡（`0.0.7`–`0.0.15` 已完成 RTX 4060 Ti 16 GB 实机验证）

- **实机验证型号**：已在 **NVIDIA GeForce RTX 4060 Ti 16 GB + Intel Core i5-12490F + Windows 10 22H2（驱动 560.94）** 上完成全流程实机闭环验证：人物服装/皮肤黑块与面部黑膜已归零，干净 Step 8 与干净首局 PSO 内置热集预热通过（`PASS_FAST 60/60`，全程前台 PSO 加载压至 `66.9 ms`、`>=20 ms` 尖刺归零、`cold_compile=0`），过场 `1.00×` 正常倍速，本地显存约 `6.4–7.9 GiB`。
- **1:1 原生最高画质实测性能与诚实说明**：在 1:1 内部渲染比例（零升采样、全硬件光追 GI+反射、Series X 最高画质）下，RTX 4060 Ti 16 GB 开放世界实测为 **1080p 市区约 28–32 fps / 驾驶约 25 fps，1440p 市区达 25.3–25.8 fps（`38.81–39.52 ms`）/ 驾驶约 20.3 fps，4K 约 12–14 fps**（1440p 最高画质主要受 128-bit 显存带宽限制）；建议中端 N 卡优先选择 1080p，画质调节选项与进一步优化仍在后续排期。
- **其它型号提示**：除 RTX 4060 Ti 16 GB 外的其它 GeForce RTX 20 / 30 / 40 / 50 系列显卡（驱动 ≥ 531.18）尚未逐一实机覆盖；游玩中若遇到异常请按 `F9`，退出后在启动器点「导出日志」并在 [Issues](https://github.com/Native-Game-S/Snap/issues) 反馈（公开上传前请自检隐私，**切勿上传任何游戏原件、存档、PSO 缓存或已转译资产**）。

### 3. Intel / 其它显卡

- **未测试，不支持**。

---

## 下载与转译使用说明

1. 前往 [**GitHub Releases**](https://github.com/Native-Game-S/Snap/releases) 下载最新正式发布包（当前为 [`v0.0.18`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.18)，含 `snap-0.0.18.zip` 与 `.sha256` 校验文件），核对 SHA-256 后解压到任意独立目录（**不要**解压到游戏原件目录内）。
2. 双击 `SnapLauncher.exe`，依次指定：
   - **游戏本体位置**：你合法自备的 Xbox Series 原版文件目录（版本 `1.0.2.1`，程序对其严格只读）；
   - **游戏转译目录**：独立、可写、剩余空间 **≥ 320 GB** 的固态硬盘目录（例如 `E:\Snap`）。
3. 点击 **开始转译**，启动器将调用发布包内附带的离线转译工具链（含开源 GPL-3.0 `tools/shader_compiler.exe` 与闭源离线工具）完成本地 8 步转换与 PSO 预热；完成后点击 **开始游戏** 即可启动。
4. 详细操作表（原生键鼠 / Xbox 手柄 / `F9` 标记 / `F10` 性能监控 OSD）与常见故障排查见发布包根目录随附的 `使用教程.txt` 及启动器内「操作表与配置要求」弹窗。

> **更新通道说明**：本仓库源码编译出的公开版启动器默认检查 GitHub Releases 更新清单（`https://github.com/Native-Game-S/Snap/releases/latest/download/latest.json`）；也可通过启动参数 `--update-feed <url>` 或环境变量 `GTA6_UPDATE_FEED` 覆盖。自动更新仅替换启动器目录的少量文件，绝不触碰约 290 GB 的游戏转译目录与用户偏好设置。

---

## 许可与隔离边界

本仓库与二进制发布包的完整许可划分见根目录 [`LICENSE`](LICENSE) 与 [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt)：

- **启动器 UI 壳（`tools/installer/`）—— MIT License**：
  - 仅覆盖 `tools/installer/` 下的启动器界面与测试源码（完整条款见根 [`LICENSE`](LICENSE) 第 1 节）。
- **离线着色器编译器（`tools/shader_compiler/`）—— GNU GPL v3.0**：
  - 仅限 `tools/shader_compiler/` 子目录，包含独立批量着色器编译器 `shader_compiler`（`src/main.rs`）及其翻译库 `gfx10_dxil`（衍生自 GPL-3.0 上游项目 VIctory / larp `crates/victory-shader`）。
  - 完整 GPL-3.0 正文见 [`tools/shader_compiler/LICENSE`](tools/shader_compiler/LICENSE)，上游署名、显著修改摘要与对应源码说明见 [`tools/shader_compiler/NOTICE`](tools/shader_compiler/NOTICE)。
  - 在发布包中，`tools/shader_compiler.exe` **仅作为独立外部命令行子进程运行**，不静态或动态链接入任何其它二进制，也不共享进程地址空间。
- **核心原生运行库与离线工具链（`runtime/`、`tools/*`、`docs/`、`scripts/`）—— GNU GPL v3.0**：
  - 包括 `snap_native.dll`、`snap_platform.dll`、`pe_relinker.exe`、`rpf9_cooker.exe`、`bink_cooker.exe`、`pso_prewarm.exe`、`adapter_probe.exe`、`gpu_healthcheck.exe`、`r209_audit.exe`、`xm_c.dll` 与 `arch_guard` 全部源码，统一按 GNU GPL v3.0（完整正文见 [`COPYING`](COPYING)）开放阅读、修改与再分发。
- **第三方许可与微软可再分发组件**：
  - 全部宽松许可依赖（MIT / Apache-2.0 / Unlicense）与微软官方可再分发二进制（`tools/dxil.dll`、`d3d12/D3D12Core.dll` Agility SDK `1.621.0`）声明见 [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt)。

---

## 从源码构建与测试（Build from source）

### 0. 核心运行库与全部离线工具（Rust Workspace，GNU GPL v3.0）

**环境要求**：
- 64 位 Windows 10 2004+ / Windows 11；
- Rust 工具链（`x86_64-pc-windows-msvc`，支持 `edition = "2024"`，如 `rustc 1.85+`）与 MSVC 构建工具（Visual Studio Build Tools / Windows 10/11 SDK）；
- Python 3.10+（用于运行架构守卫 `bridge_guard.py`）。

#### 一键编译全部核心 DLL 与离线工具

```powershell
# 完整编译工作区（全部 11 个 crate；离线环境可加 --offline）
cargo build --release --locked --workspace
```

编译产物位于 `target/release/`：
- `snap_native.dll` — 原生 D3D12 图形/内存/同步/DXR 后端
- `snap_platform.dll` — Windows 原生平台服务（键鼠 Raw Input、音频/XMA2/Opus、DirectStorage、存档、视频）
- `pe_relinker.exe` — 构建期游戏 EXE 重链接与原生平台替换工具
- `rpf9_cooker.exe`、`bink_cooker.exe`、`xm_c.dll`、`shader_compiler.exe`、`shader_src_compiler.exe`、`shader_verify.exe`、`pso_prewarm.exe`、`adapter_probe.exe`、`gpu_healthcheck.exe`、`r209_audit.exe` — 离线转译、洁净室源码编译与检测工具

> 提示：运行离线着色器签名与洁净室 HLSL 编译需要 Windows SDK 自带的 `dxil.dll` 与 `dxcompiler.dll`；在 Windows 10 上运行或打包需要从 NuGet 获取官方未改动 `Microsoft.Direct3D.D3D12`（Agility SDK `1.621.0`）的 `D3D12Core.dll` 置于 `d3d12/`（上述微软可再分发二进制均不随源码仓库提交，见 [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt)）。

#### 运行核心单元测试与架构守卫

```powershell
# 原生图形后端单测（154 项）、平台服务/键鼠单测（117 项）与工具单测（合计 396 项）
cargo test --release --locked -p gta6_native --lib
cargo test --release --locked -p gta6_platform --lib
cargo test --release --locked -p pe_relinker
cargo test --release --locked -p rpf9_cooker
cargo test --release --locked -p bink_cooker
cargo test --release --locked -p shader_src_compiler
cargo test --release --locked -p shader_verify

# 架构守卫：校验 runtime/ 行数、桥特征标记与 4B/5B 逐项清单（期望 EXIT 0）
python tools/arch_guard/bridge_guard.py --report --check-inventory
```

#### 与官方 Release 二进制包做逐字节 SHA-256 复现核验（Reproducible Build）

```powershell
$root = (Get-Location).Path
$env:CARGO_PROFILE_RELEASE_DEBUG = '0'
$env:CARGO_PROFILE_RELEASE_STRIP = 'symbols'
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$HOME=home$([char]31)--remap-path-prefix=$root=source$([char]31)-C$([char]31)link-arg=/Brepro"
cargo build --release --locked --workspace
```

在同版本 Rust 工具链下，上述命令生成的全部 10 枚发布二进制产物（含 `snap_native.dll`、`snap_platform.dll`、`pe_relinker.exe`、`rpf9_cooker.exe`、`bink_cooker.exe`、`shader_compiler.exe`、`shader_src_compiler.exe`、`pso_prewarm.exe`、`adapter_probe.exe`、`xm_c.dll`）与 `snap-0.1.0.zip` 内发布产物 **逐字节 SHA-256 完全一致**（详见 [`docs/native/OPEN_SOURCE_AUDIT.md`](docs/native/OPEN_SOURCE_AUDIT.md) §6）。

---

### 1. 启动器 UI 壳（`tools/installer/`，MIT）

环境要求：64 位 Windows + 系统内置 `.NET Framework 4.8`（`csc.exe` 与 WPF 程序集，无需安装 Visual Studio）。

#### 独立编译 `SnapLauncher.exe`（GitHub 公开版更新源）

```powershell
$csc = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
$wpf = Join-Path $env:SystemRoot 'Microsoft.NET\Framework64\v4.0.30319\WPF'
& $csc /nologo /warnaserror+ /define:GITHUB_RELEASE /target:winexe /platform:x64 /optimize+ /debug- /utf8output `
    /win32manifest:tools\installer\app.manifest `
    "/r:$(Join-Path $wpf 'PresentationFramework.dll')" `
    "/r:$(Join-Path $wpf 'PresentationCore.dll')" `
    "/r:$(Join-Path $wpf 'WindowsBase.dll')" `
    /r:System.Xaml.dll `
    /r:System.Windows.Forms.dll /r:System.Drawing.dll `
    /r:System.IO.Compression.dll /r:System.IO.Compression.FileSystem.dll `
    /out:SnapLauncher.exe `
    tools\installer\Program.cs `
    tools\installer\LauncherDirectionH.cs `
    tools\installer\NvProfile.cs
```

#### 运行公开版启动器编译与独立回归测试

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tools\installer\tests\run_launcher_tests.ps1
```

该脚本会以 `/warnaserror+ /define:GITHUB_RELEASE` 编译启动器 UI 壳，并运行 `tools/installer/tests/LauncherRegressionTests.cs` 中的全部独立用例（无需闭源转译工具二进制）。

---

### 2. 离线着色器编译器（`tools/shader_compiler/`，GNU GPL v3.0）

环境要求：Windows x64 + Rust 工具链（`edition = "2024"`，`x86_64-pc-windows-msvc`；支持 `--offline --locked` 离线可复现构建）。

#### 构建 `shader_compiler.exe`

```powershell
cargo build --release --locked -p shader_compiler
```

构建产物位于 `target/release/shader_compiler.exe`。离线签名与校验需要 Windows SDK 可再分发组件 `dxil.dll`（位于工具同目录或 Windows SDK 安装路径）。

#### 运行测试

```powershell
# CLI crate 测试
cargo test --release --locked -p shader_compiler

# 新增离线 Pass 专项单测（ExecuteIndirect、Wave32 等价性、16-bit 整数类型化缓冲与倒数精度/Wave32 uniform 折叠）
cargo test --release --locked -p gfx10_dxil ei_fold
cargo test --release --locked -p gfx10_dxil wave32_equiv
cargo test --release --locked -p gfx10_dxil typed_int
cargo test --release --locked -p gfx10_dxil refine_rcp_nearest
cargo test --release --locked -p gfx10_dxil wave32_uniform_table

# 全量翻译库单元测试（默认在无外部原盘资产时跳过依赖 shaders.rpf 的用例；
# 注：26 项遗留上游 valu_tests / wave64_tests 仍沿用旧根输入布局，
# 其余核心 IR / 优化 / 光追 / 时间化 / Wave32 / EI Pass 单测均通过）
cargo test --release --locked -p gfx10_dxil
```

如需运行依赖只读原版 `shaders.rpf` 的离线光追着色器校验用例，可通过环境变量指定路径：

```powershell
$env:GTA6_SHADERS_RPF = "path\to\shaders.rpf"
cargo test --release --locked -p gfx10_dxil rayquery_gi_tests
```

---

## 二进制发版与对应源码 Tag 对照表（GPL-3.0 §6）

每个对外分发包中包含的独立 GPL-3.0 工具 `tools/shader_compiler.exe` 均可精确对应到本仓库中的源码标签：

| 分发包版本 | 包内 `tools/shader_compiler.exe` SHA-256 | 对应源码 Tag | 说明 |
|---|---|---|---|
| `snap-04b9953`（`seq=670`） | `07317BA29577E866B84DAA1F21324B5DD0BF19766D862D0A46E90CBB97DC1BC4` | [`shader-compiler-7ee48bd`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ee48bd) | 与 `04b9953` 编译期代码一致；`7ee48bd` 仅移除 `#[cfg(test)]` 单测中的本机路径，零改动发布版编译器代码。 |
| `snap-ab6962c`（`seq=676`） | `07317BA29577E866B84DAA1F21324B5DD0BF19766D862D0A46E90CBB97DC1BC4` | [`shader-compiler-7ee48bd`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ee48bd) | 同上，`tools/shader_compiler.exe` 逐字节一致。 |
| `snap-fe9a88b`（`seq=680`） | `07317BA29577E866B84DAA1F21324B5DD0BF19766D862D0A46E90CBB97DC1BC4` | [`shader-compiler-7ee48bd`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ee48bd) | 引入随包 D3D12 Agility SDK 1.621.0，`tools/shader_compiler.exe` 逐字节未变。 |
| `snap-fe9eb24`（`seq=685`） | `46607B6FF56F8969FFECB02117633AD4A8AC22AD214A0EFA1B9F75A809802140` | [`shader-compiler-ff93564`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-ff93564) | 合入 Wave32 通用 lane-pair 降级与 barrier 前 early-out 剥离（`lane_pairs.rs`、`wave32_audit.rs`、`wave32_equiv_tests.rs`）。 |
| `snap-bf4b935`（`seq=695`） | `8093F9530B85E85533F7F3C5E4F4D1048E6DC5C8B8D842C160FBB2EADC8074BD` | [`shader-compiler-56d553e`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-56d553e) | 新增 `ei_fold::ProducerMeshTessCalcChunkOffsets` 修复间接 `DispatchMesh` 参数 `(X,0,0) -> (X,1,1)`（修复岩石与地面发黑）。 |
| `snap-0.0.1`（`seq=723`，[`v0.0.1`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.1)） | `3F9D44D0E2CA2FBA578504DC78FC750572C679CF4305DFA0CDC12C9499882476` | [`shader-compiler-7fc4f72`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7fc4f72) | 补全 4K `>65535` 派发折叠、`tileY` 9-bit 位宽扩宽并修复 `lane_pairs.rs` Wave32 漏调 `apply_ei_fold`（修复 4K 底部光斑与 4K 派发）。 |
| `snap-0.0.2`（`seq=730`，[`v0.0.2`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.2)） | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | 新增 16-bit 整数类型化缓冲通道（`typed_int.rs`）、Wave32 PS `nonUniformIndex` 与跨半波 `LKI-05` 门控、Wave32 `v_rcp_f32` IEEE 精度增强、`ds_swizzle_b32` 失活 lane 归零与 Wave32 冗余 `waveReadLaneFirst` 折叠。 |
| `snap-0.0.3`（`seq=735`，[`v0.0.3`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.3)） | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | `tools/shader_compiler.exe` 与 `0.0.2` 逐字节一致。 |
| `snap-0.0.4`（`seq=740`，[`v0.0.4`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.4)） | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | `tools/shader_compiler.exe` 与 `0.0.2` 逐字节一致。 |
| `snap-0.0.5`（`seq=743`，[`v0.0.5`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.5)） | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | `tools/shader_compiler.exe` 与 `0.0.2` 逐字节一致。 |
| `snap-0.0.6`（`seq=745`，[`v0.0.6`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.6)） | `37C6D7B49461434809C5AE935DE70AF9A54905FEC18314C3A2028EFA2AAAA7E1` | [`shader-compiler-bab088f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bab088f) | `tools/shader_compiler.exe` 与 `0.0.2` 逐字节一致。 |
| `snap-0.0.7`（`seq=750`，[`v0.0.7`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.7)） | `DAD8C1C6EB496B49DDBBB23E2F26ED497D89DD57C9760C4A18E3563A6D6F8C81` | [`shader-compiler-857219e`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-857219e) | 几何阶段保留非融合两步舍入 `v_mad`/`v_mac` 并为 `SV_Position` 反向切片全部浮点算术附着 `!dx.precise`（根治 NVIDIA 人物服装/皮肤 Early-Z 黑色三角块与面部黑膜）。 |
| `snap-0.0.8`（`seq=766`，[`v0.0.8`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.8)） | `35701B82BA63589A3B4F295EF7BB2B8DC092A51E16D2A57DD5C32B489181B94D` | [`shader-compiler-c76541a`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c76541a) | 通用离线优化（OPT2–OPT4）：Wave32 静态安全 `max_min`/`fract` 与符号零不敏感裁剪、`lane_pairs` 守卫下沉/死半跳过/统一值单次求值，以及全量 8,765 支 Mesh Shader 动态 `setMeshOutputCounts` 与冗余 prologue `emitIndices` 消除。 |
| `snap-0.0.9`（`seq=780`，[`v0.0.9`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.9)） | `0C599D694DA93F765851AE56D51CCA5C2E8E21780AEA6C65494A443907C97651` | [`shader-compiler-10ab7fe`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-10ab7fe) | 通用性能优化 R2：Wave32 `lane_pairs` 深度优化（`mask_bits`/`waveAnyTrue` 折叠、原生 SM 6.6 `wave_section` 降级、支配树 `phi` 与局部守卫下沉 `sink_guarded_selects`，Wave32 指令净减 995,323 条）。 |
| `snap-0.0.10`（`seq=783`，[`v0.0.10`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.10)） | `0C599D694DA93F765851AE56D51CCA5C2E8E21780AEA6C65494A443907C97651` | [`shader-compiler-10ab7fe`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-10ab7fe) | `tools/shader_compiler.exe` 与 `0.0.9` 逐字节一致。 |
| `snap-0.0.11`（`seq=803`，[`v0.0.11`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.11)） | `0C599D694DA93F765851AE56D51CCA5C2E8E21780AEA6C65494A443907C97651` | [`shader-compiler-10ab7fe`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-10ab7fe) | `tools/shader_compiler.exe` 与 `0.0.9` 逐字节一致。 |
| `snap-0.0.12`（`seq=822`，[`v0.0.12`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.12)） | `4F3DD6085ED9F7BF93ABEEE632C7BB5C75339E2136053702AE15B772AD352441` | [`shader-compiler-c0b1781`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c0b1781) | 新增通用自验证纯读决策 DAG 塌缩 pass（`dag_collapse.rs`）与显式 waterfall 循环 `getDimensions` 句柄一致性保留（`opt.rs::localize_heap_handles()`，离线修复 AMD RX 6000 / RDNA2 驱动 PBQP 预热崩溃）。 |
| `snap-0.0.13`（`seq=831`，[`v0.0.13`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.13)） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | 新增像素着色器非入口块隐式导数采样坐标守卫（`opt.rs::guard_sunk_input_sample_coords()`，严格 IEEE-754 逐比特恒等 `fadd -0.0`），离线根治 AMD RDNA2 驱动 `32.0.21045.35002` 第 8 步预热 `amdxc64+0xcdef1c` 空指针崩溃。 |
| `snap-0.0.14`（`seq=836`，[`v0.0.14`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.14)） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | `tools/shader_compiler.exe` 与 `0.0.13` 逐字节一致。 |
| `snap-0.0.15`（`seq=868`，[`v0.0.15`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.15)） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | `tools/shader_compiler.exe` 与 `0.0.13` 逐字节一致。 |
| `snap-0.0.16`（`seq=881`，[`v0.0.16`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.16)） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | `tools/shader_compiler.exe` 与 `0.0.13` 逐字节一致。 |
| `snap-0.0.17`（`seq=904`，[`v0.0.17`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.17)） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | `tools/shader_compiler.exe` 与 `0.0.13` 逐字节一致。 |
| `snap-0.0.17a`（`seq=910`，[`v0.0.17a`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.17a)） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | `tools/shader_compiler.exe` 与 `0.0.13` 逐字节一致；核心源码现已全面以 GPL-3.0 开源。 |
| `snap-0.0.18`（`seq=949`，[`v0.0.18`](https://github.com/Native-Game-S/Snap/releases/tag/v0.0.18)） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | `tools/shader_compiler.exe` 与 `0.0.13` 逐字节一致；全部 0.0.18 核心源码同步于 `main`/`source` 与 `v0.0.18`（GPL-3.0）。 |
| `snap-0.0.18a`~`0.0.19`（`seq=953`~`967`） | `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` | [`shader-compiler-c3f61d5`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-c3f61d5) | `tools/shader_compiler.exe` 与 `0.0.13` 逐字节一致，复用 `shader-compiler-c3f61d5`。 |
| **`snap-0.1.0`**（`seq=1055`，[`v0.1.0`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.0)） | `FB5FEC8BA516A7782FF6021E3F5A1AD321B458C21066439CB1F42522A1012754` | [`shader-compiler-3d13fd6`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-3d13fd6) | 新增 `sr_fullres.rs`（`gi=3` 全分辨率光追镜面反射修复，`BTreeSet` 确定性构建）与 NVIDIA 通用性能第 1 轮离线 `lane_pairs`/DXIL 优化及 `split_lds` 加固；全部 0.1.0 核心源码与首批 16 支洁净室 HLSL 源码着色器同步于 `main`/`source` 与 `v0.1.0`（GPL-3.0）。 |
| `snap-0.1.1`~`0.1.2`（`seq=1083`~`1091`） | `F258E35C53328BD7A116C205C0A7455BF853AE3D9D7BE38E1B16CC18D8D6DF2D` | [`shader-compiler-afe7ad9`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-afe7ad9) | 离线修复 FSR/FG 8×8 暗块与泊松黑斑（BUG #30）及经典 RT 局部阴影，0.1.2 逐字节复用。 |
| `snap-0.1.3`~`0.1.3b`（`seq=1122`~`1126`，[`v0.1.3b`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.3b)） | `6345430FBAFF6FF385D2A94D27281383350400BD9D9E3BF0F1313C7035C65322` | [`shader-compiler-249288f`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-249288f) | 离线修复车漆闪烁与 `GI=3` 水面反射，0.1.3a/0.1.3b 逐字节复用。 |
| `snap-0.1.4a`（`seq=1201`，[`v0.1.4a`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.4a)） | `109A04787BC0B4593AF5B56C04112C160D7F10DB62EF1BBA2F5D45D38BC148C9` | [`shader-compiler-7ae1bfb`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-7ae1bfb) | 仅修复启动器跨线程崩溃（原 `0.1.4` 已下架），包内 `tools/shader_compiler.exe` 及全部原生 Rust 二进制与 `0.1.4` 逐字节一致；含 `t1_material_depth.rs`（桥特征标记清零 `5 -> 0`）与 59 支洁净室 HLSL 着色器（GPL-3.0）。 |
| `snap-0.1.4b`（`seq=1202`，[`v0.1.4b`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.4b)） | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | 新增通用 LDS 原子减/取负原子加改写无锁 `cmpxchg` 循环 Pass（`opt.rs::rewrite_lds_atomic_sub_to_cmpxchg`，修复 NVIDIA Blackwell 驱动 `0x8007000E`，全包 25,906 支中仅 `weatherParticle:CS_BeginUpdate_f7374ac1_Wrapped` 1 支变化）并修复 `lower.rs` `pred::IUGE` 整数谓词（GPL-3.0）。 |
| `v0.1.4c`（`seq=1205`，[`v0.1.4c`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.4c)） | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | 包内 `tools/shader_compiler.exe` 及全部离线工具与 `0.1.4b` 逐字节一致（复用标签 `shader-compiler-bb08888`）；新增 14 支洁净室 HLSL `rtdirectionalshadows` 着色器（活跃源码着色器 59 -> 73 支，根治金属杆/围栏 alpha-cutout 光追阴影缺失）并补齐随包内置 PSO 热集（GPL-3.0）。 |
| `v0.1.5`（`seq=1210`，[`v0.1.5`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.5)） | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | 包内 `tools/shader_compiler.exe` 与 `0.1.4b`/`0.1.4c` 逐字节一致（复用标签 `shader-compiler-bb08888`）；全面更名 Snap，新增无限手套呼吸光效与 60fps 破碎粒子特效启动器，完成 73 支洁净室 HLSL 全量 0-RED 性能优化与台账登记（GPL-3.0）。 |
| `v0.1.5a`（`seq=1212`，[`v0.1.5a`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.5a)） | `553E587BE35DFB1474A1AF75137FFE6DD53E81F3298D4D9B6E60F02D3CBE9AB6` | [`shader-compiler-bb08888`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-bb08888) | 包内 `tools/shader_compiler.exe` 及全部离线工具与 `0.1.5` 逐字节一致（复用标签 `shader-compiler-bb08888`）；新增独立存档保险箱（Save Vault 备份/事务恢复/退出自动备份）与 `0.1.0–0.1.4c` 老用户配置/路径只读静默继承，修复换版丢存档根因（GPL-3.0）。 |
| **`snap-0.1.6`**（`seq=1283`，[`v0.1.6`](https://github.com/Native-Game-S/Snap/releases/tag/v0.1.6)） | `C69DF0C380B8529AF6E128549BD2D6C6B9C5A9EAEA9AD5870CD00DA5C9BA519B` | [`shader-compiler-e2f2973`](https://github.com/Native-Game-S/Snap/tree/shader-compiler-e2f2973) | 离线编译器新增 Wave32 PS `v_mbcnt_lo(-1,b)` 全波通道保留（根治蓝棚等 146 支 PS 4 帧条纹闪烁）、BoolOp DAG、Mesh 输出前置与活跃区间压缩、菱形空边折叠、FTZ `-0.0` 消除、`lane_pairs` 合批与 Wave32 UNORM/SNORM 优化；原生层集成 XeSS 3.0.2 + Anti-Lag 2 + 119 支洁净室 HLSL + 根治 NoReBAR 崩溃与头发翻转（GPL-3.0）。 |

---

## 目录结构

```text
.
├── Cargo.toml                        # 完整 11-crate Rust 工作区（runtime + 全部离线工具）
├── Cargo.lock                        # 锁定 Rust 依赖版本，支持离线/可复现构建
├── VERSION                           # 当前语义化版本号（0.1.6）
├── COPYING                           # GNU GPL v3.0 完整正文
├── LICENSE                           # 组件许可边界总览（核心 GPL-3.0 / 启动器 MIT）
├── THIRD_PARTY_NOTICES.txt           # 第三方宽松许可与微软/AMD 可再分发组件声明
├── AGENTS.md                         # 零桥原生移植架构约束与验收规则
├── README.md / README.en.md          # 中英文项目说明、构建指南与发版记录
├── mods_sdk/ / examples/             # GNU GPL v3.0：原生 Mod 纯 C ABI 头文件与示例 Mod
├── shaders_src/                      # GNU GPL v3.0：洁净室自研 HLSL 源码着色器（59 支活跃 + manifest）
├── runtime/                          # GNU GPL v3.0：原生核心运行库源码
│   ├── minidump.rs                   # 黑匣子崩溃转储辅助
│   ├── native/                       # snap_native.dll（D3D12 原生图形/内存/同步/DXR/OSD）
│   └── platform/                     # snap_platform.dll（原生键鼠、音频/XMA2/Opus、存储、存档）
├── tools/                            # 离线转译、审计与启动器工具链
│   ├── pe_relinker/                  # GNU GPL v3.0：构建期 EXE 重链接与补丁脚本
│   ├── rpf9_cooker/                  # GNU GPL v3.0：资产/纹理/签名离线烘焙器
│   ├── bink_cooker/                  # GNU GPL v3.0：D3D12 硬件视频离线编码器
│   ├── shader_compiler/              # GNU GPL v3.0：GFX10.3 → SM 6.6 DXIL 离线编译器
│   ├── shader_src_compiler/          # GNU GPL v3.0：洁净室 HLSL → G6DX 离线编译器（DXC）
│   ├── shader_verify/                # GNU GPL v3.0：源码化着色器离线回放与数值校验器
│   ├── pso_prewarm/                  # GNU GPL v3.0：PSO 清单与预热工具
│   ├── arch_guard/                   # GNU GPL v3.0：零桥架构守卫（bridge_guard.py）
│   ├── gpu_healthcheck/              # GNU GPL v3.0：D3D12 显卡体检工具
│   ├── r209_audit/                   # GNU GPL v3.0：纹理布局离线审计工具
│   ├── installer/                    # MIT 许可：WPF 单文件启动器 UI 壳与独立回归测试
│   └── bench/ / creator/ / frame_census/ / routes/ / user_mark/
├── docs/                             # GNU GPL v3.0：ABI 边界、桥清单、开源审计、画质截图与架构文档
├── scripts/                          # GNU GPL v3.0：本地游玩、构建、打包与便携脚本
└── config/                           # 默认运行配置模板
```
