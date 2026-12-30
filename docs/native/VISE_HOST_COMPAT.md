# Snap 原生 VISE 核心接口托管说明（`feat/vise-host`）

- **归类**：原生平台服务 / 启动器预热防护 / 单元测试 / 文档（**0 运行时桥、0 模拟转发、0 第三方代码/资产分发**）
- **适用范围**：Snap 原生 Mod 系统（`runtime/platform/src/pc_mods.rs`），仅托管第三方自备的 **VISE 核心生命周期接口**（`vise_core_bootstrap` / `vise_core_shutdown`）；不内置、不分发任何 VISE 文件、插件或脚本，也不在 `snap_platform.dll` 内重新实现 `vise_host_api_v1`。

## 1. 宿主接口边界

Snap 仅承担“安全发现、安全拉起、安全停用与崩溃归因”的最小宿主职责，模块内部的 `.asi` 插件、`.luau` 脚本与配置完全由玩家自行管理：

| 环节 | Snap 行为 |
|---|---|
| **放置位置** | `<游戏根目录>\Mods\<任意合法目录名>\`（例如 `Mods\VISE\vise_core.dll`），**不要**把 `xinput1_4.dll` 放进 `assets\` |
| **静态发现** | 启动期在 `gta6_pc_early_init` 静态检查 x64 PE 导出表（深度 `<= 2`，浅层优先，禁止符号链接/目录逃逸，**0 `LoadLibraryExW`**）；无需手写 `mod.json`，同时支持通过 `mod.json` 显式声明 `"entry": "vise_core.dll"` |
| **防双重代理拉起** | 若目录内残留 `xinput1_4.dll` 代理，扫描自动忽略它；在加载 `vise_core.dll` 前自动设置 `VISE_XINPUT_NO_BOOTSTRAP=1`，防止子依赖触发二次代理拉起 |
| **安全模式与 PSO 预热门禁** | `--prewarm-pso` / `--prewarm-selfcheck` / `--no-mods` / `GTA6_NO_MODS=1` 下 **0 扫描、0 加载**；启动器在 Step 8 预热子进程同时显式设置 `GTA6_NO_MODS=1` 与 `VISE_XINPUT_NO_BOOTSTRAP=1` |
| **拉起与热停用** | 默认在 `post_init`（首次 `Present` 后）通过 `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR \| LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)` 装载，在 MSVC SEH 护罩内调用 `vise_core_bootstrap(root_dir_w)`；在游戏内 Mod 管理页关闭或卸载时在 SEH 护罩内调用 `vise_core_shutdown()`（不调用 `FreeLibrary`） |
| **正常退出清理** | `snap_native.dll` 在 `flush_platform_input_on_exit` 通知 `snap_platform.dll!gta6_pc_mods_on_shutdown`，在 `ExitProcess(0)` 前于 OS Loader Lock 之外安全调用所有活跃 Mod 的停用回调（含 `vise_core_shutdown`） |
| **子插件崩溃归因与自动隔离** | `diagnostic_crash_handler` 先查 `MOD_RANGE_SLOTS`（精确模块区间），未命中时无锁/零堆分配查 `MOD_DIR_SLOTS`（目录前缀匹配，覆盖 `Mods\<id>\plugins\*.asi` 等二级加载模块），在日志输出 `[MOD_BLAME] mod=<id> dll=<child.asi>+0x...` 并触发连续/启动期崩溃自动隔离 |

## 2. 玩家自管边界（非阻塞提示）

- Snap **不拦截、不删除**玩家在 VISE 目录内放置的插件或脚本，仅在 `snap.log` 中记录非阻塞诊断提示：
  - `plugins/vise-mnk.asi`：可能与 Snap 原生 Raw Input 键鼠输入重叠；
  - `plugins/vise-vfs.asi`：Snap 采用离线 PC 线性资产烘焙并已移除 Xbox `XCRDAPI`/`IDStorage*X` COM 虚表，依赖 Xbox DirectStorage/原盘纹理的 VFS 层能力不适用；
  - 开启 DLSS-G / FSR3 帧生成时，建议玩家在 `vise.ini` 中将 `frame_gen_compat` 设为 `auto` 或 `safe`。
- 若排查闪退或性能问题，可先用 `--no-mods` 或 `GTA6_NO_MODS=1` 进入安全模式区分本体与第三方 Mod。
