# D3D12 Agility SDK 随包集成与增强屏障门槛说明（`AGILITY_SDK.md`）

> 生效版本：`fe9a88b`（`seq=680`，2026-12-22；回滚基线 tag `pre-agility-sdk` = `7ee48bd`，发布 tag `doomsday-fe9a88b` = `fe9a88b`）。
> 目标：在不引入遗留 `ResourceBarrier` 运行时翻译、不伪造能力报告的前提下，随包附带微软官方可再分发 **Direct3D 12 Agility SDK**（x64 `D3D12Core.dll`），将 `ID3D12Device10` / Enhanced Barriers 的操作系统最低门槛从 **Windows 11 22H2 (22621)+** 下放至 **Windows 10 2004 (19041)+**（前提：显卡硬件与驱动本身支持 `EnhancedBarriersSupported`）。

---

## 1. 官方组件来源、哈希与数字签名

| 项目 | 实测值 |
|---|---|
| NuGet 包名与版本 | `Microsoft.Direct3D.D3D12` **`1.621.0`**（稳定版，支持 `ID3D12Device10` / Enhanced Barriers） |
| 官方源 URL | `https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/1.621.0/microsoft.direct3d.d3d12.1.621.0.nupkg` |
| `.nupkg` SHA-256 | `560FB6B1904812529FB505A71840674EC1F34BBE48FBA47729170370CDAF0141` |
| 随包二进制（仅 x64，**不含** `d3d12SDKLayers.dll`） | `redist/d3d12/D3D12Core.dll` → 包内 `d3d12/D3D12Core.dll`（`4,949,312 B`） |
| `D3D12Core.dll` SHA-256 | `156098A8827828F378FC62D1A148B44CD062429E7DEC14F109540F7B5B2048DF` |
| `FileVersion` / `ProductVersion` | `1.621.0.0.20261130.2` |
| 导出 `D3D12SDKVersion` | **`621`**（高于本机 Win11 26300 内置 `System32\D3D12Core.dll` 的 `616`） |
| Authenticode 数字签名 | `Status = Valid`（`Signature verified.`）；Subject：`CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US`；Issuer：`CN=Microsoft Code Signing PCA 2024, O=Microsoft Corporation, C=US`；Thumbprint：`1D77A9B9E8FE2075D9AD15123257FB90DB0DA4A1` |
| 再分发许可依据 | 包内 `distributable files.txt` 明确列出 `D3D12Core.dll`；适用条款为 `LICENSE.txt`（`MICROSOFT SOFTWARE LICENSE TERMS — MICROSOFT DIRECTX`），随仓保留于 `redist/d3d12/LICENSE.txt` 并随包分发至 `d3d12/LICENSE.txt`，同步登记于 `THIRD_PARTY_NOTICES.txt` PART B |

---

## 2. PE 导出表与路径布局方案

按微软 Agility SDK ABI，主模块 EXE 需导出两个数据符号：
- `D3D12SDKVersion`：32 位无符号整型（`DWORD = 621`）；
- `D3D12SDKPath`：指向以 `\0` 结尾 UTF-8 相对路径字符串的 `const char*` 指针（带结尾反斜杠，**严禁**绝对路径；PE32+ 下为 8 字节 VA，且启用 `DYNAMIC_BASE` ASLR 时必须带 `IMAGE_REL_BASED_DIR64` 基址重定位）。

### 2.1 `doomsday.exe`（`tools/pe_relinker/src/agility_exports.rs`）
- `game_scarlett_master.exe` 原镜像启用 `DYNAMIC_BASE | HIGH_ENTROPY_VA`，且已有 1 项既有导出（`ord=1, __XMemAllocationHooks__ @ 0x6844380`）与 `.reloc`（`vsz=0x12a350, rsz=0x12a400`，末尾含 `176 B` 零填充余量）。
- `emit_agility_sdk_exports()` 在 `.gta6pc` 节中：
  1. 先于 `IMAGE_EXPORT_DIRECTORY` 写入 `D3D12SDKVersion`（`u32 = 621`）、`".\\d3d12\\\0"` 与 8 字节对齐的 `D3D12SDKPath` 指针（`ImageBase + str_rva`），保证导出数据 RVA 严格落在 `[ExportDirRVA, ExportDirRVA + ExportDirSize)` 之外，不被加载器误判为导出转发串；
  2. 重建 `IMAGE_EXPORT_DIRECTORY`（`TimeDateStamp = 0` 保证确定性），原样保留 `ord=1 __XMemAllocationHooks__`，新增 `ord=2 D3D12SDKPath` 与 `ord=3 D3D12SDKVersion`，并按严格 ASCII 字节序排序 `AddressOfNames`（`D3D12SDKPath` < `D3D12SDKVersion` < `__XMemAllocationHooks__`）满足 `GetProcAddress` 二分查找；
  3. 为 `D3D12SDKPath` 指针槽生成 12 字节 `IMAGE_BASE_RELOCATION` 块（`IMAGE_REL_BASED_DIR64 = 10` + `ABSOLUTE` 填充）；原 `.reloc` 有零余量时原位追加并更新 `DD[5].Size` 与 `.reloc.VirtualSize`（无余量时回退复制到 `.gta6pc` 并重指 `DD[5]`）；
  4. `mod agility_exports;` 置于 `FN_PATCH_TABLE` 之后，保持既有 `1,326` 项补丁语义、行号清单与 `bridge_guard --check-inventory` 零变化；2-pass 重链接 `doomsday.exe` 逐字节一致（`SHA-256 = 4A4BBF2E56D8C6FD535F45F5A11CABDCA3581C90F4C4929D00C935F9B39E96BD`）。

### 2.2 用户侧 D3D12 工具与运行库同步
- `tools/adapter_probe.exe`、`tools/pso_prewarm.exe`、`tools/rpf9_cooker.exe`（`0.0.5` 补齐）、`tools/bink_cooker.exe`（`0.0.6` 接入 `ID3D12VideoDevice3` + `ID3D12VideoEncoder` 跨厂商硬件编码）、`tools/gpu_healthcheck.exe`、`tools/r209_audit.exe` 均在 `#[cfg(not(test))]` 下通过 `#[unsafe(no_mangle)]` + `#[unsafe(link_section = ".drectve")]`（`/EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA`）导出 `D3D12SDKVersion = 621` 与 `D3D12SDKPath = "..\\d3d12\\"`（全部随包 D3D12 工具与发布剥离版均含 `DIR64` 重定位，且由 `scripts/package_playtest.ps1` 打包期强制校验）。
  - 注：`0.0.4` 及更早版本遗漏 `tools/rpf9_cooker.exe` 导出，导致 Windows 10 上第 6 步 `cook-shaders` 调用 `D3D12SerializeVersionedRootSignature` 序列化 SM 6.6 标志 `0xc01` 时回退加载系统旧版 `System32\D3D12Core.dll` 并报 `0x80070057: Unsupported bit-flag set (root signature flags c01)`（实测反馈包 `Feedback-20261223-225657.zip`）；`0.0.5` 补齐导出后已获 Windows 10 22H2 (`10.0.19045`) + RTX 4060 Ti 真机实测通过（`Feedback-20261224-001318.zip` 显示 `D3D12Core: ...\d3d12\D3D12Core.dll`，第 1/2/3/4/6/7 步全部通过），并在启动器 `CanonicalizeToolShaForTokenStatic` 中对 `0.0.1–0.0.4` 旧版 `rpf9_cooker.exe` 哈希及 `0.0.1–0.0.5` 旧版 `bink_cooker.exe` 哈希做输出等价映射，保证已转译用户升级零重转译。
- **路径映射一致性**：
  - `<pkgRoot>\tools\{adapter_probe,pso_prewarm,gpu_healthcheck}.exe` → `..\d3d12\D3D12Core.dll` = `<pkgRoot>\d3d12\D3D12Core.dll`；
  - `pso_prewarm.exe` 宿主别名重执行至 `<outputDir>\build\pso_prewarm_host\doomsday.exe` 前，`sync_agility_dll_for_host_alias()` 自动将 `D3D12Core.dll` 同步至 `<outputDir>\build\d3d12\D3D12Core.dll`，使 `..\d3d12\` 同样命中同一份包内 DLL；
  - 启动器 `SyncRuntimeDllsStatic()` 在跨目录与同目录两种输出布局下，均强制校验并按 SHA-256 同步 `<pkgRoot>\d3d12\D3D12Core.dll` → `<outputDir>\assets\d3d12\D3D12Core.dll`，使 `<outputDir>\assets\doomsday.exe` 的 `.\d3d12\` 稳定命中。
- **AMD / D3D12 管线库缓存说明**：切换至 Agility SDK `1.621.0` 后，旧系统 v616 生成的 `pso_cache_w64_v6.bin` 会由 D3D12 返回 `0x887E0002`（版本不匹配）；启动器 Step 8 因 `pso_prewarm.exe` 哈希变更会自动在 v621 下重建 `pso_cache_w64_v6.bin`（Steps 1–6 大文件保持跳过）。

---

## 3. 兼容策略与不回退原则

- `runtime/native/src/adapter.rs`：`missing_requirements` 缺失项文案改为 `增强屏障(Enhanced Barriers，需显卡驱动支持)`，不再硬绑 Win11 22H2；当驱动报 `EnhancedBarriersSupported=false` 或 `ID3D12Device10` 转换失败时，仍明确拒绝并列出缺项。
- **零遗留回退、零运行时翻译**：不增加 `ResourceBarrier` 回退路径，不伪造能力；`bridge_guard.py --report` 桥特征标记保持 `5`（0 新增）。
- `adapter.rs` 新增 `query_loaded_d3d12_core()`，在游戏日志（`doomsday_native.log`）与 `adapter_probe --launch-check`（`D3D12Core:` 与 `@@D3D12CORE`）中直接输出当前进程实际加载的 `D3D12Core.dll` 完整路径、`FileVersion`、`D3D12SDKVersion` 与来源（`bundled` vs `system32`）。

---

## 4. 本机 Win11 实测证据与 Windows 10 验证状态

### 4.1 本机 Win11 Build 26300 + AMD Radeon RX 9070 实测
- **打包内解压 `tools\adapter_probe.exe --launch-check`**：
  - `Features: EnhancedBarriers=true ...`
  - `D3D12Core: ...\pkg_verify_fe9a88b\d3d12\D3D12Core.dll (FileVersion=1.621.0.0.20261130.2, D3D12SDKVersion=621, source=bundled)`
  - `@@D3D12CORE ...|version=1.621.0.0.20261130.2|sdk=621|bundled=1`
- **WARP 75 s Debug+GBV（1920×1080，`WinSta0\gta6-bench HDESK+PEB`）**：
  - `D3D12Core: <repo>\build\assets_warp_w32\d3d12\D3D12Core.dll (FileVersion=1.621.0.0.20261130.2, D3D12SDKVersion=621, source=bundled)`
  - `ExitCode=0`，`4,680+` 帧，`D3D12_DEBUG_SUMMARY total=0`，`d3d12_errors=0`。
- **RX 9070 `2560×1440` `newgame`（`pso_prewarm` v621 预热 `96,373/96,373` 后，`WinSta0\gta6-bench HDESK+PEB`，PRE/POST `gpu_healthcheck 100` `0.02 ms`）**：
  - `D3D12Core: <repo>\assets\d3d12\D3D12Core.dll (FileVersion=1.621.0.0.20261130.2, D3D12SDKVersion=621, source=bundled)`（确认未走 `System32\D3D12Core.dll` v616）
  - `NativePipeline Disk Cache v6: initialized ... (13.60 MiB loaded)`，`fg_fresh_pso=0` / `fg_disk_hit=1662`
  - 30 s 稳态（`t_anc 5..35s`，`1,783` 帧）：`16.83 ms/f (59.43 fps)`、`Global GPU Busy Union = 15.320 ms/f`、`1% low = 32.91 ms`、`>33.3 ms = 5`、`d3d12_errors = 0`、`magenta = 0`、核心搬运量全 `0`。

### 4.2 Windows 10 实测状态与用户侧验证步骤
- **本机无 Windows 10 2004+ 实体机或虚拟机，因此未在 Windows 10 上实测**。
- **Windows 10 用户侧验证步骤**：
  1. 确认系统为 **64 位 Windows 10 2004（内部版本 19041）或更高版本**，并已安装支持 Enhanced Barriers 的现代显卡驱动（AMD Adrenalin 23.2.1+ / NVIDIA 531.18+）；
  2. 解压 `doomsday-fe9a88b.zip`（确认根目录含 `d3d12\D3D12Core.dll`），双击 `doomsday启动器.exe`；
  3. 观察启动器显卡检测与日志：不再报缺“增强屏障”，`launcher.log` 中出现 `[GPU]   D3D12Core: <解压目录>\d3d12\D3D12Core.dll (FileVersion=1.621.0.0.20261130.2, D3D12SDKVersion=621, source=bundled)` 与 `EnhancedBarriers=true`；
  4. 完成转译/重链接（若已有转译目录，仅重跑 Step 7 与 Step 8，约 15–30 秒）后点击“开始游戏”进入 3D 世界，确认 `build\doomsday_native.log` 中 `D3D12Core:` 指向 `<转译目录>\assets\d3d12\D3D12Core.dll` 且正常渲染。
- **从旧版（`ab6962c` 及之前）升级提示**：旧版启动器自更新白名单早于 `d3d12/` 目录引入，不支持通过旧版原地自动更新直接解包 `d3d12/D3D12Core.dll`；老用户需手动下载并解压 `doomsday-fe9a88b.zip` 一次（转译目录与偏好自动保留）；自 `fe9a88b` 起 `d3d12/` 已纳入白名单，后续版本可无缝自动更新。
