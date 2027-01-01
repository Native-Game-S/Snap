# Snap 通用社区 Mod 兼容与离线/加载期 PC 化架构设计（`feat/universal-mod-compat`）

- **基线**：`master` @ `78791f80`（Tag：`pre-universal-mod-compat`），游戏构建 `1.0.2.1`
- **归类**：EXE 改写（`pe_relinker`）/ 离线转换工具（`rpf9_cooker`）/ 原生后端（`rpf9_verify.rs`、`dxr_geom_sidecar.rs`）/ 原生平台服务（`pc_mods.rs`、`pc_addon_packs.rs`、`pc_mod_ttpf.rs`、`pc_ro_reuse.rs`、`pc_storage.rs`、`pc_kbm.rs`）/ 启动器（`SnapLauncher`）/ 单元测试 / 文档
- **核心原则**：
  - **0 单个 Mod 硬编码、0 第三方代码/资产分发、0 本体桥特征标记增量（`bridge_guard` 维持 `0`）**；
  - **游戏本体 200 GB 资产严格维持 `StrictPcV2Only` fail-closed，无 Mod 时 0 开销、0 行为变化**；
  - **覆盖两类主流社区 Mod 生态**：① `VISE` / `ViceHook` / `.asi` + 松散 `.ttpf` / `RSC8` / `RawStreamer` 类 Mod；② Add-on DLC 扩展包（`pack/<addon>/`）与修改根 RPF9（`data.rpf` / `common.rpf` / `script.rpf`）类 Mod（如衣柜/服饰/载具/地图 DLC 扩展包，彻底取代第三方 `NtCreateFile` 劫持与 `0x008EC200` 签名破坏）。

---

## 1. 解决的六大通用问题（按类别、不按单个 Mod）

| # | 通用冲突面 | 根因实证 | 通用原生解法 |
|---|---|---|---|
| **1** | **EXE 节布局检查** | 社区 `.asi`/`VISE`/`ViceHook` 修改器校验原版 `1.0.2.1` 的 `TimeDateStamp (0x6AF783D4)`、`SizeOfImage (0x0B06D000)`、RSDS `GUID + Age=1` 与前三节（`.text`/`.rdata`/`.data`）的 `VA + VirtualSize`。`snap.exe` 前 5 项均已一致，仅 `pe_relinker` 回收 `.rdata` 尾部 500 B 零填充导致 `.rdata VirtualSize` 由 `0x008a0c0c` 变为 `0x008a0e00` | `tools/pe_relinker` 停止回收 `rdata_zero_tail`，保持 `.rdata VirtualSize == 0x008a0c0c`；加构建期断言锁死前三节布局不回退 |
| **2** | **静态 Mod / Add-on Pack / 根 RPF9 离线 PC 化与无损还原** | 社区模型/贴图/服装/载具/DLC Mod 发布原始 Xbox 瓦片格式（`ETPF[7]=0x00` `.ttpf`、松散 `RSC8` `.zdd`/`.zft`/`.zdr`、Add-on `pack/<addon>/` 或修改的 `data.rpf`/`common.rpf`/`script.rpf`） | `rpf9_cooker` 新增 `cook-mod-assets` + `restore-vanilla-assets` 及 `SnapLauncher` `05 // Mod 资产转换` 面板：① 松散 `.ttpf` 离线预烘焙入 `assets/_mod_ttpf_v2_cache/<sha256>.ttpf`（源文件 100% 不可变，不破坏自校验）；② 独立 `RSC8` 离线线性化；③ 识别 `pack/<addon>/`（含顶层 `Mods/<ModName>/pack/`）及 `rpf/{data,common,script}.rpf`，首次覆写前自动备份原版至 `assets/_vanilla_backup/`（含 `manifest.tsv`），完成 `data.rpf` 4 步融合烘焙（含 `data.g6rg`、`input_icons` v2、`pc_ui_prefabs`）与 `pc_rpf9_signatures.tsv` / `pc_rt_geom_signatures.tsv` 原子重建，写入 `assets/pc_addon_packs.tsv`；④ 点击「还原原版资产」可逐字节无损回滚并清理导入的 Add-on Pack |
| **3** | **Mod 动态生成的 `.ttpf` 与 RAGE `0x01ACD760` 统一接入** | 反汇编 `snap.exe @ 0x01ACD760 -> 0x03bdd340` 确认：RAGE 挂载任意 `.ttpf` 先经 `fiDevice::OpenBulk`（`gta6_pc_ro_create_file_w/a`）读 `ETPF` 头，再经 `gta6_pc_ds_open_file`（`pc_storage.rs`）读流送块 | 新增 `runtime/platform/src/pc_mod_ttpf.rs`，挂在 `pc_ro_reuse` 与 `pc_storage` 两处统一解析：① 0 Mod 时单次 relaxed atomic（~1 ns）；② 严格排除本体目录（`data/ttdb/`、`pack/core_*`、`pack/story*`、`pack/shared_*`）；③ 非本体 `0x00` `.ttpf` 按内容 SHA-256 命中 `_mod_ttpf_v2_cache/<sha256>.ttpf`（未命中时调 `rpf9_cooker cook-ttpf-v2` 一次性生成并校验发布）；`0x01ACD760` 原始字节 100% 不动 |
| **4** | **通用原生 Add-on Pack 路径映射、可移植 `%ROOT%` 路径、引导顺序与 ItemDB 目录优先级** | Add-on DLC 扩展包（如衣柜/服饰/载具包）需要：① `common.rpf/data/levels/americas/dlclist.xml` 中的 `<Path>G:/pack/<name></Path>` 在去 `subst G:` 的纯 PC 环境下无法被 RAGE 解析；② RAGE `pack/<scheme>/` 非 `_gc` 虚拟挂载映射进 `rpf9_verify` 与 `dxr_geom_sidecar`；③ 在 `story000 GROUP_DEFAULT` 前执行 `GROUP_STARTUP` + `GROUP_DEFAULT`；④ 防止延迟异步 `story000:/data/itemdatabase/*` 覆写已激活的 Add-on 目录 | ① `rpf9_cooker` 在离线烘焙 `common.rpf` 等 RPF9 时自动将 `SMandatoryPacksData`（`dlclist.xml`）中的 Xbox 盘符 `<Path>G:/...</Path>`/`G:\...` 改写为可移植原生宏 `<Path>%ROOT%...</Path>`（零硬编码盘符、移动游戏目录不失效）；② `tools/pe_relinker` 构建期包装 `0x05BA57D0`（`RegisterPathMacros`，启动单次调用）→ `gta6_pc_register_path_macros`，向 RAGE 原生宏表 `0x05BA5810` 注册 `%ROOT%`（`0xC090AFAD`）→ `g_RootPath`（`0x074530B0`），使 `0x0555CB80` 原生展开并直通 `PcGetDeviceRouter`；③ `rpf9_verify.rs` 通用映射 `<scheme>:/<rest>` → `pack/<scheme>/<rest>`；④ `pe_relinker` 包装 `0x02756D90`（`CContentPackMgr::RunGroup`）与 `0x058A5DF0`（`ItemDB::SetCatalogActive`）由 `assets/pc_addon_packs.tsv` 驱动（0 Add-on 时 ~1 ns 直通），彻底无需 `WardrobeStudioArchives.dll` 的 `NtCreateFile` 劫持、`0x008EC200` 破验签与 `subst G:` |
| **5** | **双标准宿主（`VISE` / `ViceHook`）与键鼠浮层防穿透** | ① `pc_mods.rs` 原未在 `early_init` 真实加载 `Early` 阶段插件，且缺少 `ViceHook.dll` 宿主发现；② `pc_kbm.rs` 的 `WM_KEYDOWN` 与 Raw Input `WM_INPUT` 鼠标会绕过 `ViceHook`/`UiKit` 的 `GetAsyncKeyState` / `WH_MOUSE_LL` 拦截 | ① `pc_mods.rs` 在 `early_init` 支持 `Early` 阶段（`--prewarm-pso`/`--no-mods`/`GTA6_NO_MODS=1` 下 0 加载）、支持 `ViceHook.dll` 宿主（调 `gameImageSet`、优先同目录 `vise_core.dll` 不重复加载、跳过破坏验签的 `WardrobeStudioArchives.dll`）；② `pc_kbm.rs` 仅在活跃 Mod 时启用 `GetKeyState` vs `GetAsyncKeyState` 键盘交叉防穿透，以及节流（<=20 Hz）检测同 PID 位于游戏窗口之上的可见 `WS_EX_LAYERED` 分层浮层窗口（如 Direct2D `UpdateLayeredWindow` 菜单），自动暂停相机旋转/鼠标按下与释放光标捕获（保留松键防卡键），关闭浮层后自动恢复 |
| **6** | **松散 Mod 几何经 `RawStreamer` 加载导致 `rpf9_verify` 崩溃** | 真卡 3D 跑测实证：社区 Mod 通过 `rage::strRawStreamer`（主表 `0x0631cdd0`，多继承 `[+0x08]` 为次表 `0x0631d1e0`）流式加载自定义松散 `RSC8` 几何时，`rpf9_verify` 误将 `[+0x08]` 当作 `fiPackfileHdr*` 解引用导致 `0xC0000005` | `dxr_geom_sidecar.rs` 改调 `0x04efca30`（`strPackfileManager::GetCollection`）校验 `fiPackfileHdr` 表指针（`0x062fd890`）；`rpf9_verify.rs` 校验 `fiPackfile`（`0x062fd480`）/`fiPackfileHdr`（`0x062fd890`）表指针并快速放行 `strRawStreamer` |

---

## 2. 安全边界与零回归不变量

1. **零 Mod / 零 Add-on 零开销**：未加载任何 Mod 或无 `assets/pc_addon_packs.tsv` 时，`pc_mod_ttpf`、`pc_addon_packs`（`0x02756D90`/`0x058A5DF0`）与 `pc_kbm` 浮层防穿透均处于 `false` 原子门控（~1 ns），零分配、零磁盘 I/O、零 Win32 枚举。
2. **本体零兜底与原版可回滚**：`data/ttdb/`、`pack/core_*`、`pack/story*`、`pack/shared_*` 永远被 `pc_mod_ttpf` 与 `pc_addon_packs` 排除，继续受 `StrictPcV2Only` fail-closed 强约束；任何根 RPF9 覆写前均首次留存于 `assets/_vanilla_backup/`，`restore-vanilla-assets` 一键逐字节还原。
3. **零运行时解块代码进入 `runtime/`**：所有 `.ttpf`/RPF9/`RSC8`/`dlclist.xml` 转换全部由离线工具 `rpf9_cooker.exe` 完成并校验，`runtime/native/src/tex_cooked.rs` 一行不改，`bridge_guard.py` 桥特征标记保持 `0`，`--check-inventory` 全量 `4B 444 / 5B 1539` 零偏差。
4. **不适配模拟层私有内部与虚拟盘符桥**：不伪造 `D3D12XboxCreateDevice`（如 `goreskin`）、不伪造 VODKA 私有图形结构体、不恢复 `G:/` 虚拟盘符或 `LARP_GAME_DIR`/`VODKA_GAME_DIR` 私有约定。

---

## 3. 实测验证记录（RX 9070 真卡 + 隐藏桌面 `WinSta0\gta6-bench`）

- **构建、单测与架构守卫**：
  - `pe_relinker` **49/49** 通过，双趟重链接 SHA-256 位级一致（`EF7D86C1...EA773EE`），`.rdata VirtualSize = 0x008a0c0c`、`SizeOfImage = 0x0b06d000`、`TimeDateStamp = 0x6AF783D4`，`0x02756d90`（7B 包装桩）、`0x058a5df0`（11B 包装桩）与 `0x05ba57d0`（5B 包装桩）校验通过；
  - `rpf9_cooker` **57/57** 通过（含 `cook_dlclist_xbox_paths_rewrites_g_drive_to_portable_root_macro`、`test_addon_pack_detection_backup_and_lossless_restore` 与 `r52_pc_v2_e2e`）；
  - `gta6_platform`（`pc_addon_packs` **3/3** 含 `PLATFORM`/`ROOT` 哈希校验、`pc_mod_ttpf` **3/3**、`pc_mods` **19/19**、`pc_kbm` **55/55** 含分层浮层鼠标防穿透）与 `gta6_native`（`rpf9_verify` **3/3** 含通用非 `_gc` pack 路径映射）全部通过；
  - `SnapLauncher` `csc /warnaserror+` 0 警告、0 路径泄漏，`LauncherRegressionTests` **556/556** 通过，隐藏桌面 UI 冒烟 **4/4** 通过；
  - `bridge_guard.py --report`：桥特征标记总数 **`0`**、虚拟盘符桥 **`0`**、Xbox 风格导出 **`0`**、R2 剩余 **`0`**；`--check-inventory` 通过（`4B 444` / `5B 1539`）。
- **WARP Debug+GBV 75s 门禁**（Wave32 独立硬链沙盒，新重链接 `snap.exe`，0-Mod 隐藏桌面）：`ExitCode=0`，`5580 frames`，`d3d12_errors=0`，日志确认 `[PATH_MACRO] registered native %ROOT% (0xc090afad)` 生效。
- **真卡 0-Mod 3D 稳态回归**（`downtown_night_ave` 2560×1440 Series X 原生画质 30 s 窗口）：平均 `20.19 ms/f`（`49.54 fps`）、1% low `27.28 ms`（`36.66 fps`）、`CopyBufferRegion = 0.0 B/f`、`Dynamic CBV = 0.00/f`、`Texture re-uploads = 0.00/f`、`Transient ring = 0.0 B/f`、`fg_fresh_pso = 0`；前后 `gpu_healthcheck` `0.03 ms` 通过，3D 截图清晰无回归。
- **真卡社区 Mod 端到端 #1（`PlanckianLilt 2.1.0 + VISE 1.1.0`，测毕已清理）**：`ExitCode=0`，离线预烘焙 51/51 `.ttpf` + `ws_m134_model_view01.zft` 3/3 贴图，6/6 `.asi` 加载、6989 native 注册、M134 加特林经 `RawStreamer` 零崩溃运行、`d3d12_errors=0`、`fg_fresh_pso=0`、`upring=0.0M`、`reup=0`、前后 `gpu_healthcheck` `0.02 ms` 通过。
- **真卡社区 Mod 端到端 #2（`Leonida Outfitters 2.3.3` + 官方 `VISE 1.1.0`，不含 `WardrobeStudioArchives.dll`，测毕已清理）**：
  - 离线构建与烘焙（`rpf9_cooker cook-mod-assets`，39.96 s）：烘焙 `pack/wardrobe000`（17 `.rpf` + 2 `.ttpf` `ttdb_peds.ttpf` 154 贴图 / `ttdb_ui.ttpf` 1046 贴图均验证 `ETPF[7]=0x52` PC Native v2）+ `common.rpf`（`dlclist.xml` `G:/pack/wardrobe000` → `%ROOT%pack/wardrobe000`，`185B -> 188B`）+ `data.rpf`（`+ data.g6rg + input_icons v2 + 4 pc_ui_prefabs` 均通过校验），重建 `pc_rpf9_signatures.tsv`（937 项含全部 17 个 `pack/wardrobe000/*.rpf` + `common.rpf` + `data.rpf`）；
  - RX 9070 真卡 3D 稳态（`downtown_night_ave` 2560×1440 30 s 窗口，隐藏桌面 `WinSta0\gta6-bench`）：`ExitCode=0`，平均 **`19.76 ms/f`（`50.61 fps`）**，1% low `32.96 ms`，`d3d12_errors=0`，`fg_fresh_pso=0`，`CopyBufferRegion=0.0 B/f`，`Dynamic CBV=0.00/f`，`reup=0.00/f`，`upring=0.0 B/f`，前后 `gpu_healthcheck` `0.02 ms` / `0.03 ms` 通过；
  - 关键原生链路日志全命中：`[MODS] SKIP known RPF9-hijacker 'WardrobeStudioArchives.dll'` → `[PATH_MACRO] registered native %ROOT% (0xc090afad)` → `[ADDON_PACK] pre-boot pack='wardrobe000' (0xccfc931a) startup=1 default=1` → `NativeRpf9Verify: PC manifest SHA-256 OK`（`chinesesimp_wardrobe000.rpf`、`catalog_{sp,awards_sp,shop_sp,price_sp}.rpf` 全部验签通过）→ `ttdb_ui.ttpf` / `ttdb_peds.ttpf` 原生 `PC_V2_0x52` 加载；
  - 插件实机功能全验证（`vise.log` + `WorldOutfits.log`）：`0-WardrobeStudioRow.asi` 暂停菜单行注册、`UiKit 1.1.4` + DX12 ImGui 浮层就绪、`WardrobeStudio 2.3.3` 检出引擎表 `184` 个眼妆（含 54 个新增）、`2388` 个套装奖励、`96` 个套装解锁、`25542` 件新增服饰列表与 `ws_studio_gfa` 室内 `654081`；`WorldOutfits.asi` 在 3D 世界实机探测并点亮 `full-plate-brasserie-bar-e70a`（`11.7 m` 发光提示）；3 张 2560×1440 实机 3D 截图清晰无花屏/无洋红；
  - 无损还原（`restore-vanilla-assets`，0.26 s）：移除 `pack/wardrobe000`、`pc_addon_packs.tsv`、`_vanilla_backup`，`data.rpf`/`common.rpf`/`script.rpf`/`data.g6rg`/`pc_rpf9_signatures.tsv`/`pc_rt_geom_signatures.tsv` **6/6 逐字节 SHA-256 完全一致**。
