# `doomsday` 原生 Mod 系统与游戏内手机 “Mod” App 管理页设计

- **文档状态**：**Phase 1 已实施并验证通过**（代码提交 `779643c`，回滚 tag `pre-mods-phase1` = `7715a80`，分支 `features/mods-design`，6 项用户决策全部按推荐项拍板；待进入 Phase 2）
- **适用基线**：`master` `cfae91e`（tag `pre-mods-design`，Phase 1 前置 tag `pre-mods-phase1` = `7715a80`，游戏构建 `1.0.2.1`）
- **归类**：原生平台服务 / EXE 改写 / SDK / 单测 / 文档（**0 运行时桥、0 模拟转发**）
- **实测 `bridge_guard` 指标**：基线 `cfae91e` 为 `runtime/ 132,082` 行 / 桥特征标记 `5`；Phase 1（`779643c`）实测 `runtime/` 总行数 `135,815`（`minidump.rs=183`, `native=104,127`, `platform=31,505`），桥特征标记总数 **`5`**（`DepthUavBlitter: 5`，**0 新增**），虚拟盘符桥 `0`，Xbox 风格导出项 `0`，`4B 387 / 5B 1424`，R2 剩余 `2`（`R2-07`, `R2-09`），`--check-inventory EXIT 0`。

---

## 0. 执行摘要与静态核验结论

### 0.1 四块核心结论

1. **A. `Mods/` 目录规范**：统一置于 `<游戏目录>\Mods\<mod-id>\`（与 `assets\`、`build\` 平级，支持 `GTA6_MODS_DIR` 覆盖）。每个 Mod 独立子目录 + `mod.json`（Schema v1），启动期由 `doomsday_platform.dll` 统一扫描、Fail-Closed 校验、按依赖拓扑排序；状态持久化推荐统一存入 `%LOCALAPPDATA%\doomsday\mods_state.json`（与 `kbm_config.json`、`settings.json` 同目录，按规范化游戏根目录隔离，支持原子写与 `GTA6_TEST_LOCALAPPDATA` 测试隔离）。现有启动器自更新白名单（`IsAllowedPackageMemberStatic`）天然不碰 `Mods/`，升级与重装不丢 Mod。
2. **B. 原生进程内 Mod 加载器**：完全置于 `doomsday_platform.dll`（`runtime/platform/src/pc_mods.rs`），`doomsday_native.dll` 保持 100% 纯图形后端。`--prewarm-pso` / `--prewarm-selfcheck` / `GTA6_NO_MODS=1` / `--no-mods` 下 **0 扫描、0 加载**。正常启动时，在 `gta6_pc_early_init` 执行 `pending_delete` 删盘与清单扫描；默认在 `post_init`（首次 `Present` / 标题界面就绪）通过 `LoadLibraryExW` 加载启用 Mod，并在 3D 世界激活时触发 `Gta6ModOnWorldReady`。提供原创纯 C ABI `mods_sdk/doomsday_mod_api.h`（带 `pe_relinker` 禁区保护的 RVA 读写、SEH 边界隔离、崩溃归因与自动隔离），**明确不提供** Xbox/D3D12X/UMA 桥或 Darner 运行时兼容层。
3. **C. 游戏内手机 “Mod” App（管理页）**：已完成 EXE 与 `data.rpf` 全链路取证。GTA VI 手机 OS 并非由 `phone.gfx` 硬编码，而是由 `data.rpf@0x148ae000` 内 1,132 个 `RBF0` 文件驱动，且主屏图标列表直接绑定动态数据容器 `UiHomeScreenApp._homeScreenDynamicAppList`（`fi=401`），单图标控件为 `phone/app_homescreen/controls/app_tile`（`fi=124`），点击确认触发 `LaunchFocusedApp`。推荐采用**分两步演进的原生路线**：Phase 3 首发 **方案 C-1b（手机主屏原生 “Mod” 图标 + 复用 `pc_settings_ui.rs` 原生 `SettingsMenuDataProvider` 管理页，同时挂接主菜单/暂停菜单入口）**，无需重打包 `data.rpf@0x148ae000`；随后可按需升级为 **方案 C-1a（纯手机内 `phone/app_mods/*` 原生屏，走现有 `rpf9_verify.rs` SHA-256 清单合规打包）**；若 1 趟真卡探针发现脚本强锁图标列表无法无侵入注入，则诚实退回 **方案 C-2（主菜单/暂停菜单原生管理页）**，绝不做假图标或外挂浮层。
4. **D. 分阶段实施与验收**：拆为 Phase 1（规范 + 加载器 + 示例 Mod）→ Phase 2（状态机 + 崩溃隔离 + 暂停菜单紧急入口）→ Phase 3（1 趟真卡探针 + 手机 “Mod” App 与管理页）→ Phase 4（ZIP/目录导入安装 + 跨场景回归）。每阶段均设置硬门禁（AGENTS §4 1440p 帧时、0 搬运量增量、`bridge_guard` 0 新增、WARP 75 s Debug+GBV、干净首局 PSO、固定回归帧 `magenta=0`、隐藏隔离桌面 `WinSta0\gta6-bench`）。

### 0.2 关键技术假设核验总表（严格区分“成立 / 不成立 / 需真卡实测”）

| 假设 / 问题 | 当前核验状态 | 证据摘要 |
|---|---|---|
| 启动器自更新与卸载重装不会误删 `<游戏目录>\Mods\` | **已静态实证成立** | `tools/installer/Program.cs:2784-2801` `IsAllowedPackageMemberStatic` 仅允许覆盖启动器包内 7 类固定路径，完全不触碰游戏输出目录 `_outputDir\Mods\` |
| `--prewarm-pso` 干净首局可做到 100% 跳过 Mod | **已静态实证成立** | `tools/pe_relinker/src/main.rs:9637-9655` 入口先调 `gta6_native_early_init` → `prewarm::maybe_run_and_exit()`，命中即退出，根本不会走到 `gta6_pc_early_init` |
| `CText::Get (0x00b85cf0)` 可零改 `data.rpf` 注入中文 Mod 管理页文案 | **已静态实证成立** | `tools/pe_relinker/src/main.rs:8255-8299` 已全量重定向至 `gta6_pc_settings_ctext_get`，`pc_settings_ui.rs:158-160` 占用 `0x7F00_0001..=0x7F0F_FFFF`；划出 `0x7F20_0000..=0x7F2F_FFFF` 零冲突 |
| 手机主屏图标列表由数据绑定驱动，而非写死在 `phone.gfx` | **已静态实证成立** | `data.rpf@0xbf85000 (fi=511)` `phone.gfx` 仅含矢量动效；`data.rpf@0x148ae000 (fi=602)` 中 `fi=401` 明确绑定 `UiHomeScreenApp._homeScreenDynamicAppList` 与 `LaunchFocusedApp` |
| 手机 `app_settings` 原生控件可作为纯手机内 Mod 页蓝本 | **已静态实证成立** | `data.rpf@0x148ae000` 含 `phone/app_settings/controls/phone_settings_plugin_card` (`fi=834`)、`list_item_phone_settings_button_toggle_card` (`fi=625`)、`list_item_phone_settings_card` (`fi=626`)、`app_action_sheet_confirmation` (`fi=13`) |
| 现有 Darner 社区 Mod（如 `mods.zip`）可在不建兼容层下 100% 直接运行 | **已静态实证不成立** | `worldsmith.log` 依赖将 `game_scarlett_master.exe` 作为次级 DLL 映射（如 `0x7ffbdfee0000`）或依赖宿主命名/外挂 GDI Hook；`doomsday.exe` 是主映像且已静态替换 ~1,424 处引擎位点 |
| 进程内调用 `FreeLibrary` 卸载任意第三方 Mod DLL 是安全的 | **已静态实证不成立** | 任意 C++/Rust DLL 可能残留工作线程、CRT/TLS 回调、已挂接的游戏指针或 RAGE 对象引用；直接 `FreeLibrary` 极易触发延迟 UAF 崩溃 |
| C++ 向 `UiHomeScreenApp._homeScreenDynamicAppList` 追加 “Mod” 项后，游戏脚本是否每帧覆写或拒绝未知 App ID | **需要真卡跑一趟才能定** | EXE 中无 `UiHomeScreenApp` / `_homeScreenDynamicAppList` 符号，确认为 `.ysc` 脚本驱动；需 Phase 3 前在 `WinSta0\gta6-bench` 用 1 趟默认关闭诊断探针（`GTA6_DIAG_PHONE_PROBE=1`）实测确认 |

---

## A. `Mods/` 目录规范（游戏统一读取）

### A.1 目录定位与路径解析规则

在现有安装目录布局（`tools/installer/Program.cs:3533-3536, 6165-6166, 6424` 与 `runtime/platform/src/pc_platform.rs:106-131`）中，游戏输出根目录 `_outputDir` 下已有 `assets\` 和 `build\` 两个一级目录。新增 **`Mods\`** 作为第三一级目录，与二者平级：

```text
<游戏根目录>/                         # 如 <dev-root>-PC\（安装器 _outputDir）
├── assets/                          # [只读游戏本体，由安装器/转换流程产出]
│   ├── doomsday.exe                 # 重链接主程序（构建期替换 ~1424 处）
│   ├── doomsday_native.dll          # 纯原生 D3D12 图形后端
│   ├── doomsday_platform.dll        # 原生平台服务（含 Mod 加载器与管理后端）
│   ├── d3d12/                       # D3D12Core.dll / dxil.dll
│   ├── pc_rpf9_signatures.tsv       # HC-1 RPF9 签名清单
│   └── *.rpf / *.ttpf               # 离线烘焙资产
├── build/                           # [运行时日志/缓存/存档，不放 Mod]
│   ├── doomsday.log                 # 平台与 Mod 宿主主日志
│   ├── doomsday_native.log          # D3D12 图形日志
│   ├── mods_logs/                   # [新增] 单 Mod 独立日志目录（<mod-id>.log）
│   ├── saves/xgamesave/             # 本地存档
│   ├── temp/                        # RAGE 临时目录（g_TempPath）
│   └── pso_cache_w*_v6.bin          # PSO 缓存
└── Mods/                            # [新增：全部 Mod 统一根目录]
    ├── hello_world/                 # 按文件夹区分，目录名 == mod.json 中的 id
    │   ├── mod.json                 # 必填：Mod 清单（Schema v1）
    │   ├── hello_world.dll          # 必填：入口 x64 原生 DLL（由 entry 字段指定）
    │   ├── icon.png                 # 可选：管理页图标（建议 128×128 RGBA PNG）
    │   ├── config/                  # 可选：Mod 自有配置目录（宿主动提供只写此目录）
    │   └── data/                    # 可选：Mod 自有静态资源（本地化/表/音效等）
    └── vehicle_spawner/
        ├── mod.json
        ├── bin/
        │   └── vehicle_spawner.dll  # 支持相对子目录路径，但严禁越出本 Mod 文件夹
        └── config/
            └── presets.json
```

**路径解析优先级（与 `pc_platform.rs:120-131` `build_dir()` 严格对称）**：
1. 环境变量 `GTA6_MODS_DIR`（非空时使用，供自动化测试/多套 Mod 配置隔离）；
2. 默认 `assets_dir().parent().join("Mods")`（即 `<游戏根目录>\Mods`）；
3. 若 `<游戏根目录>\Mods` 不存在：启动时**静默视为 0 个 Mod**（不强行报错）；仅当玩家在管理页执行“导入/刷新”或启动器点击“打开 Mods 文件夹”时自动创建该目录，保持干净安装目录整洁（也可在安装器步骤结束时创建空 `Mods/` 并附一份 `README.txt` 说明放置方法）。

**红线约束**：
- **禁止**扫描 `assets/`、`build/` 或根目录散落 DLL；所有 Mod 必须按 `<mod-id>/` 子文件夹归位，防止“覆盖本体文件”造成不可逆损坏或与 RPF9 校验冲突。
- **禁止**在 `Mods/` 根目录直接放裸 `.dll`（扫描器若检测到 `Mods/*.dll`，不加载，并在 `doomsday.log` 与管理页顶部提示“发现未归目录的散落 DLL，请放入独立子文件夹并附带 `mod.json`”）。

### A.2 `<mod-id>` 命名与目录边界规范

- **合法正则**：`^[a-z0-9][a-z0-9_-]{0,63}$`（纯小写 ASCII 字母/数字/下划线/连字符，长度 1–64）。
- **目录名与清单一致**：文件夹名必须与 `mod.json` 内 `id` 字段**逐字节一致**（大小写敏感校验，防止 Windows 不区分大小写导致两个目录映射到同一 ID）。
- **禁止保留名**：拒绝 Windows 设备名（`con`, `prn`, `aux`, `nul`, `com1`..`com9`, `lpt1`..`lpt9`）以及内部保留名（`_staging`, `_trash`, `_disabled`, `core`, `doomsday`）。
- **路径隔离（防穿越 / 防符号链接逃逸）**：
  - `entry` 与 `icon` 必须是**规范化相对路径**（不得以 `/`、`\`、`\\?\` 或盘符 `C:` 开头，不得包含 `..`）。
  - 宿主通过 `GetFileAttributesW` 检查 `<mod-dir>` 与目标文件是否存在 `FILE_ATTRIBUTE_REPARSE_POINT`（符号链接 / Junction），并通过 `GetFinalPathNameByHandleW`（复用 `pc_storage.rs:37-59` 的 `canonical_path_for_file`）验证真实规范路径严格以 `<mod-dir>` 为前缀；任何越界直接拒绝加载。

### A.3 `mod.json` 清单规范（Schema v1）

每个 Mod 子目录下必须包含 UTF-8（无 BOM 或兼容去 BOM）编码的 `mod.json`，文件大小上限 **64 KiB**。

| 字段名 | 类型 | 必填 | 说明与校验规则 |
|---|---|---|---|
| `schema_version` | `u32` | 是 | 固定为 `1`；未知大版本拒绝加载并提示“需要更新 doomsday” |
| `id` | `string` | 是 | Mod 唯一标识，须匹配 `^[a-z0-9][a-z0-9_-]{0,63}$` 且等于所在文件夹名 |
| `name` | `string` | 是 | 显示名称（1–64 UTF-8 字符，不含控制字符；供手机/设置页展示） |
| `version` | `string` | 是 | SemVer 2.0 字符串（如 `"1.2.0"` 或 `"0.1.0-beta.1"`） |
| `author` | `string` | 是 | 作者名（1–64 UTF-8 字符） |
| `description` | `string` | 否 | 简介（≤ 512 UTF-8 字符，支持中/英；缺失时显示为空字符串） |
| `name_i18n` / `description_i18n` | `object` | 否 | 可选多语种映射，如 `{"zh-CN": "...", "en-US": "..."}`，优先按当前游戏语言选取 |
| `entry` | `string` | 是 | 入口 DLL 相对路径（必须以 `.dll` 结尾，如 `"hello_world.dll"` 或 `"bin/core.dll"`） |
| `api_version` | `u32` | 是 | 目标宿主 ABI 版本（当前仅接受 `1`） |
| `game_build` | `string` | 是 | 兼容的游戏构建范围，支持精确 `"1.0.2.1"` 或简单区间 `">=1.0.2.1 <1.0.3.0"` / `"1.0.2.*"` |
| `load_stage` | `string` | 否 | `"post_init"`（默认，首次 Present/标题就绪）、`"on_world_ready"`（进 3D 后）、`"early"`（仅特殊需求：D3D12 设备就绪后、主菜单前） |
| `load_order` | `i32` | 否 | 加载优先级权重（默认 `0`，范围 `-1000..=1000`，数值越小越先加载；仅作无依赖边时的确定性排序） |
| `dependencies` | `array<object>` | 否 | 依赖列表：`[{"id": "base_lib", "version": ">=1.0.0"}]`（可省 `version` 表示任意版本） |
| `conflicts` | `array<string>` | 否 | 声明互斥的 `mod-id` 列表；双方同时启用时按顺序保留前者、跳过后者并在管理页报错 |
| `icon` | `string` | 否 | 可选图标相对路径（`.png`，≤ 512 KiB，尺寸 ≤ 512×512；Phase 3b 选用） |
| `license` | `string` | 否 | SPDX 许可标识（如 `"MIT"`, `"Apache-2.0"`, `"GPL-3.0-or-later"`），供管理页详情展示 |
| `supports_hot_stop` | `bool` | 否 | 默认 `false`；声明 `true` 表示 `Gta6ModStop()` 可立即安全停用功能、注销回调与 Hook（不重启生效） |
| `supports_hot_unload` | `bool` | 否 | 默认 `false`；仅在作者保证无残留线程/TLS/静态回调时置 `true`（宿主默认仍保守不调 `FreeLibrary`，见 §B.5） |
| `homepage` | `string` | 否 | 可选项目主页 URL（仅文本展示，游戏进程内**绝不**自动联网访问） |

**合法 `mod.json` 示例**：
```json
{
  "schema_version": 1,
  "id": "hello_world",
  "name": "示例 Mod",
  "name_i18n": {
    "zh-CN": "示例 Mod",
    "en-US": "Hello World Mod"
  },
  "version": "1.0.0",
  "author": "doomsday",
  "description": "原生 Mod 加载器自测示例，仅在日志记录 3D 世界就绪事件。",
  "entry": "hello_world.dll",
  "api_version": 1,
  "game_build": "1.0.2.1",
  "load_stage": "post_init",
  "load_order": 100,
  "dependencies": [],
  "conflicts": [],
  "license": "MIT",
  "supports_hot_stop": true,
  "supports_hot_unload": false
}
```

### A.4 统一启动扫描、校验与排序流水线

启动扫描在 `gta6_pc_early_init` 内完成（仅读磁盘元数据与 PE 头，**不调用 `LoadLibraryExW`**），总耗时预算 < 15 ms（50 个 Mod 以内）：

1. **安全开关门禁**：若命令行含 `--no-mods` / `--prewarm-pso` / `--prewarm-selfcheck`，或环境变量 `GTA6_NO_MODS=1`，直接跳过扫描与加载，记录 `[MODS] disabled by safe-mode/prewarm flag`。
2. **先清理待卸载目录**：读取 `mods_state.json`，对所有 `pending_delete == true` 且路径通过合法性校验的 `<mod-id>`，调用安全递归删除（拒绝穿透重解析点），删除成功后清除对应条目并落盘。因此时任何 Mod DLL 尚未映射，**零文件句柄锁冲突**。
3. **枚举 `<ModsDir>` 一级子目录**：跳过 `_staging` 等内部临时目录；发现根目录裸 `.dll` 记录告警但不加载。
4. **单目录 Fail-Closed 校验**（任一失败不中断其余 Mod，记录结构化错误码 `ModErrorCode` 供 UI 展示）：
   - `ERR_MANIFEST_MISSING` / `ERR_MANIFEST_TOO_LARGE` / `ERR_MANIFEST_JSON_INVALID`
   - `ERR_ID_MISMATCH`（目录名 ≠ `mod.json.id` 或非法字符）
   - `ERR_SCHEMA_UNSUPPORTED` / `ERR_API_VERSION_UNSUPPORTED`
   - `ERR_GAME_BUILD_MISMATCH`（当前游戏构建 `1.0.2.1` 不在 `game_build` 范围内）
   - `ERR_ENTRY_PATH_ESCAPE`（路径穿越或重解析点）
   - `ERR_ENTRY_MISSING` / `ERR_ENTRY_NOT_PE64`（校验 DOS 头 `MZ` + PE 头 `PE\0\0` + `Machine == 0x8664 (AMD64)` + `Characteristics & IMAGE_FILE_DLL != 0`）
5. **状态合并与默认启用策略**：
   - 已有记录的 Mod 沿用 `mods_state.json` 中的 `enabled` 与 `quarantined`。
   - **新发现的未记录 Mod**：默认 `enabled = true`（符合玩家“放进 `Mods/` 就能生效”的直觉）还是 `false`？**推荐默认 `enabled = true`**（已在 `Mods/` 手动放入即表意启用，但若被 `quarantined` 或校验失败则自动禁用；见附录 B 也可由用户拍板）。
6. **依赖解析、冲突检测与拓扑排序**：
   - 仅对 `校验通过 && enabled && !quarantined` 的 Mod 构建依赖有向图（依赖指向被依赖者）；
   - 若缺失依赖或依赖版本不满足或依赖本身未启用 → 标记 `ERR_DEP_MISSING` / `ERR_DEP_DISABLED` 并跳过；
   - 若存在依赖环 → 环上全部节点标记 `ERR_DEP_CYCLE` 并跳过；
   - 若与已入选 Mod 命中 `conflicts` → 权重靠后者标记 `ERR_CONFLICT` 并跳过；
   - 通过 Kahn 拓扑排序输出最终加载序列，入度为 0 的候选集合按 `(load_order ASC, id ASC)` 稳定排序（使用最小堆确保跨机器 100% 确定性顺序）。

### A.5 状态持久化文件：路径对比、推荐与 Schema

| 维度 | 方案 S-1（推荐）：`%LOCALAPPDATA%\doomsday\mods_state.json` | 方案 S-2：`<游戏目录>\Mods\mods_state.json` |
|---|---|---|
| 与现有配置一致性 | **高**：与 `pc_kbm_config.rs:1253-1276` 的 `kbm_config.json` 及超分设计 `settings.json` 同目录 | 低：独立游离于 `%LOCALAPPDATA%\doomsday\` |
| 测试隔离机制 | 直接复用现有 `GTA6_TEST_LOCALAPPDATA`（零新增隔离约定）+ 专属 `GTA6_MODS_STATE_PATH` | 需单独配置 `GTA6_MODS_DIR` 才能隔离 |
| 游戏目录只读/重装韧性 | 即使游戏装在只读/受控目录或重装本体，启用/禁用偏好与崩溃隔离记录保留 | 随游戏目录整体拷贝/移动（绿色便携性强） |
| 多份游戏目录并存风险 | 若全局扁平存储，两份目录会互相覆盖——**通过在 JSON 内按规范化 `mods_dir` 路径分桶（`profiles[canonical_mods_dir]`）即可根治** | 天然按目录隔离，零串扰 |

**推荐方案**：采用 **方案 S-1（`%LOCALAPPDATA%\doomsday\mods_state.json`，内部按规范化 `mods_dir` 分桶，并支持 `GTA6_MODS_STATE_PATH` / `GTA6_TEST_LOCALAPPDATA` 覆盖）**。同时将最终选址列入附录 B 供用户拍板。

**原子写入策略**（复用 `pc_kbm_config.rs` / `UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md` 规范）：
写入 `mods_state.json.tmp` → `FlushFileBuffers` → `MoveFileExW(tmp, dst, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`，防止游戏中途崩溃或断电留下半截 JSON。若文件损坏，先备份为 `mods_state.json.corrupt.<timestamp>` 再以干净默认值重建并在日志告警。

**`mods_state.json`（Schema v1）示例**：
```json
{
  "schema_version": 1,
  "profiles": {
    "<install-dir>\\Mods": {
      "safe_mode_notice_ack": true,
      "mods": {
        "hello_world": {
          "enabled": true,
          "pending_delete": false,
          "quarantined": false,
          "crash_count": 0,
          "last_game_build": "1.0.2.1",
          "last_version": "1.0.0",
          "last_entry_sha256": "e3b0c442...",
          "last_status": "loaded_active",
          "last_error_code": "",
          "last_error_msg": "",
          "last_load_ms": 4,
          "updated_utc": "2026-12-26T04:30:00Z"
        }
      }
    }
  }
}
```

### A.6 与现有目录、更新、卸载重装与版本升级的交互

| 场景 | 行为规范 | 现有代码证据 |
|---|---|---|
| **启动器自更新**（如 v0.0.16 → v0.0.17） | 启动器自更新白名单仅覆盖启动器包内 `doomsday启动器.exe`、`version.txt`、`使用教程.txt`、`tools/`、`scripts/`、`assets/`、`d3d12/`，**绝不触碰**游戏目录 `_outputDir\Mods\` 与 `%LOCALAPPDATA%\doomsday\mods_state.json` | `tools/installer/Program.cs:2784-2801`（`IsAllowedPackageMemberStatic`）、`docs/native/RELEASE_NAMING.md §3` |
| **重新运行转换/重链接**（更新 `doomsday.exe` / `doomsday_native.dll` / `doomsday_platform.dll`） | 仅更新 `_outputDir\assets\` 与 `_outputDir\build\`；`_outputDir\Mods\` 原封不动保留 | `tools/installer/Program.cs:3533-3536, 6165-6166, 6424` |
| **游戏本体版本升级**（例如将来出现 `1.0.2.2` 或 ABI 升至 `v2`） | 启动扫描校验 `mod.json.game_build` 与 `api_version`；不匹配的 Mod **自动跳过加载**（不删文件、不改其 `enabled` 偏好，仅记 `last_status = "build_mismatch"`），防止旧 RVA 偏移写坏新 EXE 内存；管理页高亮提示“版本不兼容（需 Mod 更新）” | 本文 §A.4 |
| **彻底卸载游戏本体** | 卸载引导若实现清理功能，默认保留 `Mods/` 与 `%LOCALAPPDATA%\doomsday\`（或提供未默认勾选的“同时清除 Mod 与用户配置”复选框） | 与现有 `saves/xgamesave` / `kbm_config.json` 保守策略一致 |
| **PSO 干净首局预热**（`--prewarm-pso --fresh`） | Step 8 预热在 `gta6_native_early_init` 内即结束进程，**0 Mod 加载**，确保干净首局 PSO 基线不受第三方 Mod 干扰 | `runtime/native/src/lib.rs:56-57`、`runtime/native/src/prewarm.rs:1-13` |

---

## B. Mod 加载器（原生，游戏进程内）

### B.1 架构归属与零桥声明

- **唯一宿主**：`doomsday_platform.dll`（新增模块 `runtime/platform/src/pc_mods.rs` + 少量 C SEH 垫片 `runtime/platform/src/pc_mods_seh.c`）。
- **职责边界**：`doomsday_native.dll` 保持 100% 纯 D3D12 图形后端（与 `runtime/native/src/lib.rs:1-4` 一致），不引入任何 Mod 扫描、DLL 加载或 JSON 逻辑；仅通过既有 `GetProcAddress` 边沿通知模式（仿照 `runtime/native/src/present.rs:152-179, 1865`）在“首次 Present 完成”与“3D 世界就绪”时通知 `doomsday_platform.dll`。
- **AGENTS §1 零桥保证**：
  - 不暴露、不模拟任何 Xbox / D3D12X / XMem / UMA / Darner 宿主 COM 或翻译接口；
  - 不修改 `tools/arch_guard/bridge_guard.py` 规则；所有新增代码不引入任何桥特征标记（`bridge_guard` 桥标记保持 `5`，新增严格 `0`）。

### B.2 启动时间线与 `pe_relinker` 衔接

对照现役 `.gta6pc` 入口蹦床（`tools/pe_relinker/src/main.rs:9616-9662`）与窗口/渲染生命周期：

```mermaid
flowchart TD
    S0["doomsday.exe .gta6pc 入口蹦床\npe_relinker/src/main.rs:9627-9661"] --> S1["gta6_native_early_init\nruntime/native/src/lib.rs:56"]
    S1 --> P0{"--prewarm-pso /\n--prewarm-selfcheck?"}
    P0 -- 是 --> EXIT["执行离线 PSO 预热后退出\n(0 Mod 扫描 / 0 DLL 加载)"]
    P0 -- 否 --> S2["gta6_pc_early_init\nruntime/platform/src/pc_platform.rs:923"]
    S2 --> M1["Mod 阶段 1 (CRT 前)\n1. 检查 GTA6_NO_MODS / --no-mods\n2. 执行 pending_delete 删盘\n3. 扫描 Mods/ 清单并拓扑排序\n(本阶段 0 LoadLibrary)"]
    M1 --> CRT["jmp orig_entry_rva -> RAGE CRT\nD3D12 设备创建 -> 引擎窗口注册\n(gta6_pc_kbm_register_hwnd)"]
    CRT --> M2["Mod 阶段 2 (可选 early)\n仅加载 load_stage=early 的 Mod\n(默认为空，非必要不用)"]
    M2 --> PRES["首次 Present 完成 (标题界面就绪)\npresent.rs 边沿通知 gta6_pc_mods_on_post_init"]
    PRES --> M3["Mod 阶段 3 (默认 post_init)\nLoadLibraryExW -> Gta6ModGetInfo -> Gta6ModStart\n全部在 SEH 护罩与计时监控下执行"]
    M3 --> W3D["3D 世界激活\n[base+0x0ab56e38] Ped != NULL &\ngta6_pc_set_streaming_3d_active(1)"]
    W3D --> M4["Mod 阶段 4 (on_world_ready)\n加载 load_stage=on_world_ready 的 Mod\n并向已加载 Mod 派发 Gta6ModOnWorldReady"]
```

**为何推荐 `post_init`（首次 `Present` 完成）作为默认加载阶段**：
1. 此时 RAGE CRT、堆分配器、D3D12 设备、SwapChain、Win32 主窗口（`HWND`）、`fwui` 单例（`0x09e24e10` / `0x074f8af8` / `0x09e24da0`）均已完成初始化；
2. 仍早于玩家加载存档进入 3D 世界，Mod 可在标题/暂停菜单前完成注册，同时若某 Mod 导致 3D 内崩溃，玩家重启后仍可在**标题主菜单的 Mod 管理页**将其关闭；
3. 不会拖慢或干扰 `--prewarm-pso` 与 D3D12 设备初始化，也不会在 `DllMain` 持 Loader Lock 期间做任何危险调用。

### B.3 `LoadLibraryExW` 安全加载与符号解析

对排序后的每个启用 Mod，加载器执行严格顺序：
1. **安全 DLL 搜索路径**：
   ```c
   HMODULE h = LoadLibraryExW(
       canonical_dll_path_w,
       NULL,
       LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
   );
   ```
   - `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` 允许 Mod 自身的伴随依赖 DLL 放在同一 `<mod-dir>` 下被自动找到；
   - `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` 仅包含系统目录与应用程序目录，**绝不搜索当前工作目录或不受控 `PATH`**，杜绝 DLL 劫持。
   - 不使用全局 `SetDllDirectoryW`（避免多线程互相污染搜索目录）。
2. **导出解析（纯 C ABI，无名称修饰）**：
   - 必填导出：`Gta6ModGetInfo`、`Gta6ModStart`、`Gta6ModStop`；
   - 可选导出：`Gta6ModOnWorldReady`、`Gta6ModUnload`；
   - 若缺失必填导出，立即记录 `ERR_MISSING_EXPORT`，对该尚未执行业务代码的 DLL 调用 `FreeLibrary` 回收并记入失败状态。
3. **ABI 双重握手**：
   - 调用 `Gta6ModGetInfo(&info)`（在 SEH 护罩内）；
   - 校验 `info.struct_size >= sizeof(Gta6ModInfoV1)`、`info.abi_version == 1`、`info.mod_id == manifest.id`；
   - 组装只读 `Gta6ModHostApi`（每个 Mod 拥有独立上下文句柄 `host_ctx`，使日志、路径、回调和 Hook 全部精确归属到该 `mod-id`），调用 `Gta6ModStart(&api)`。
4. **超时与启动诊断**：
   - 记录每个 Mod 的 `LoadLibraryExW` 与 `Gta6ModStart` 毫秒耗时存入 `mods_state.json.last_load_ms`；单 Mod 启动超过 `2000 ms` 在 `doomsday.log` 打印告警，超过看门狗窗口由现有原生看门狗保护。

### B.4 `mods_sdk/` 原生 C ABI 与 `Gta6ModHostApi`

完整头文件草案见 **附录 A（`mods_sdk/doomsday_mod_api.h`）**。核心能力与边界如下：

| 能力域 | 提供的 Host API | 安全/架构约束 |
|---|---|---|
| **构建与映像信息** | `game_base` (`GetModuleHandleW(NULL)`), `game_image_size`, `game_build` (`"1.0.2.1"`), `doomsday_version`, `api_version`, `struct_size` | 真实 PC 主进程基址，0 伪装 |
| **RVA 安全读** | `rva_read_safe(rva, out_buf, len)` | 检查 `rva + len <= game_image_size` + `VirtualQuery` 已提交可读 + SEH 护罩，越界返回错误码不崩溃 |
| **RVA 安全写** | `rva_write_safe(rva, data, len)` | **先查 `pe_relinker` 禁区表**（拒绝覆写 `.gta6pc` 节、已静态替换的 D3D12/平台/设置/键鼠补丁位点与 IAT）→ `VirtualProtect` 临时放写 → 写入 → 恢复原保护 → `FlushInstructionCache` → 审计写盘日志 |
| **受管游戏逻辑 Hook（可选）** | `hook_install(rva, detour_fn, &orig_tramp)` / `hook_remove(handle)` | **仅允许**挂接游戏玩法逻辑（非图形/非平台/非 `pe_relinker` 禁区），统一追踪归属并在 `Gta6ModStop` 时可自动摘除；绝不是 Xbox 兼容桥 |
| **主线程 Tick 回调** | `register_tick_cb(fn, user)` / `unregister_tick_cb(handle)` | 在每帧游戏逻辑安全点按顺序调用，每个回调受独立 SEH 护罩与耗时统计（>2 ms 记告警），`Gta6ModStop` 时自动注销 |
| **日志与目录** | `log_utf8(level, msg)`, `get_mod_dir_utf8`, `get_mod_config_dir_utf8` | 自动加 `[MOD:<id>]` 前缀写入 `doomsday.log` 与 `build/mods_logs/<id>.log` |
| **只读世界状态** | `is_3d_world_active()`, `get_local_ped_ptr()`, `get_game_hwnd()` | 直接读取已验证的 `pc_storage` 3D 状态、`[base + 0x0ab56e38]`、`pc_kbm` HWND |
| **明确不提供** | 任何 `ID3D12*X` / D3D12X / UMA 影子内存 / Darner `ws_*` / `larp` 兼容接口 / 联机或遥测接口 | 严格遵守 `AGENTS.md §1` |

> **如何维护 `pe_relinker` 禁区表**：`tools/pe_relinker` 构建阶段已经持有完整 `all_patches(...)` 列表（`1,424` 处补丁 RVA 与长度），可在 Phase 1/2 顺手导出一段极小的只读排序表（`(rva, len)`，约 11 KiB）供 `doomsday_platform.dll` 校验，确保第三方 Mod 误写底层图形/平台补丁位点时被直接拦截并报 `GTA6_MOD_ERR_PROTECTED_RVA`，而不是造成难以排查的渲染崩溃。

### B.5 崩溃隔离、自动隔离机制与诚实局限

1. **同步调用 SEH 护罩**：
   - Rust 自身不直接暴露 Win32 SEH `__try`/`__except`；在 `runtime/platform` 内新增 ~60 行极简 C 文件 `pc_mods_seh.c`（由 `build.rs` 调用 MSVC `cc` 编译链接进 `doomsday_platform.dll`），提供 `gta6_mods_seh_call(fn, arg, &out_code, &out_addr)`。
   - **仅包裹**宿主同步调用 Mod 入口（`Gta6ModGetInfo`、`Gta6ModStart`、`Gta6ModStop`、`Gta6ModOnWorldReady`）以及 Mod 注册的 `Tick` 回调。
   - 一旦触发硬件异常（如 `0xC0000005` AV、`0xC000001D` 非法指令、`0xC0000094` 除零），SEH 捕获后**立即标记该 Mod 状态为 `FAULTED`、注销其所有回调、`crash_count += 1` 写盘**，记录异常码与故障偏移，主游戏继续运行且管理页高亮提示错误。
2. **全局未处理异常归因与崩溃环自动隔离**：
   - 复用现役 `diagnostic_crash_handler`（`runtime/platform/src/pc_platform.rs:775-919`），该处理器保持 **只记录、不伪造恢复**（返回 `EXCEPTION_CONTINUE_SEARCH = 0`）。
   - 增强：利用已有 `format_module_addr(rip)` 与 `unwind_ctx_chain(&*ctx, 32)`，若故障 RIP 或栈顶 6 帧内命中任意已加载 Mod DLL 的地址区间 `[base, base + size_of_image)`，立即打印 `[MOD_BLAME] mod=<id> dll=<name>+0x<off>`，并将该 Mod 的 `crash_count` 递增落盘（不依赖堆分配，使用预分配固定缓冲写临时标记文件 `build/mods_last_blame.txt`，下次启动由 `gta6_pc_early_init` 合并进 `mods_state.json`）。
   - **自动隔离（Auto-Quarantine）**：若同一 Mod 累计导致未处理崩溃 `crash_count >= 2`（或在加载后 15 秒内崩溃 1 次），下次启动自动置 `quarantined = true` 跳过加载，防止游戏陷入“启动即闪退无法进入管理页”的死循环；玩家在管理页可查看崩溃偏移、点击“解除隔离并重新开启”或“卸载”。
3. **诚实技术边界（不可夸大）**：
   - 进程内原生 Win32 DLL 与游戏共享同一虚拟地址空间、进程堆与 D3D12 设备。SEH 护罩**无法阻止**以下 4 类灾难性缺陷拖死游戏：
     1. Mod 后台自建线程未捕获异常（仅能通过 `diagnostic_crash_handler` 归因并在下次启动自动隔离）；
     2. Mod 越界写坏进程堆或 RAGE 内存池（引发延迟在游戏代码内部崩溃）；
     3. Mod 干扰 GPU/窗口消息循环导致 D3D12 `DeviceRemoved` 或死锁；
     4. Mod 钩住游戏函数但破坏调用约定/栈平衡。
   - 因此，**必须**同步提供：① 启动器/命令行安全模式（`--no-mods` / `GTA6_NO_MODS=1`）；② 崩溃归因自动隔离；③ 管理页免责提示与加载器日志审计。

### B.6 装载 / 开启 / 关闭 / 卸载 四项语义设计与理由

#### 1. 为什么默认不对已加载的 Mod DLL 调用 `FreeLibrary`？
在 Windows 原生进程内，对任意第三方 C/C++/Rust DLL 执行 `FreeLibrary` 存在 4 个不可靠的底层风险：
1. **悬空后台线程**：若 Mod 内部启动了工作线程且 `Gta6ModStop()` 未完全 `WaitForSingleObject` 汇合，卸载代码页后该线程下一条指令立即触发 `0xC0000005`（执行已释放内存）；
2. **游戏数据结构残留指针**：若 Mod 向 RAGE 回调链表、函数指针表或窗口过程注册了地址但漏清一条，卸载后立即 UAF；
3. **静态/TLS 析构与 CRT 死锁**：Rust `std`/C++ 运行时在 `DLL_PROCESS_DETACH` 持有 Loader Lock 时若访问互斥锁或等待线程，极易直接死锁；
4. **Windows 引用计数固定**：若 DLL 内部加载了 COM/WinRT 或自身引用被增持，`FreeLibrary` 实际不会解除映射，反而制造“以为卸载了其实还在”的假象。

因此，**设计核心原则是：将“逻辑停用（`Gta6ModStop`）”与“映像解映射 / 文件删盘（延迟到下次启动 CRT 前）”解耦**。

#### 2. 四项操作精确语义表

| 操作 | 触发场景 | 立即动作 | 持久化与重启语义 | 界面状态迁移 |
|---|---|---|---|---|
| **装载（Load / Install）** | **含义①（热扫描/装载本地）**：玩家放入 `Mods/<id>/` 后点“刷新扫描”或对“未装载”项点“装载”<br>**含义②（导入安装）**：通过文件选择框选 `.zip` 或文件夹导入到 `Mods/` | ① 校验 `mod.json` 与 PE64；若 `load_stage != early` 且本会话未曾加载过，**立即 `LoadLibraryExW` + `Gta6ModStart`**<br>② 流式校验 ZIP/目录 → 解压至 `Mods/_staging/<tmp>` → 校验通过后原子重命名为 `Mods/<id>/` → 立即走 ① 流程 | 写 `enabled = true`；若 `load_stage == early` 或需覆盖已加载旧版，则提示“需重启生效” | `未装载` → `已装载·已开启`（或 `已开启·需重启`） |
| **开启（Enable）** | 对“已关闭”或“已隔离”的 Mod 点开启 | 若本会话**从未加载**且 `load_stage != early`，立即加载并调用 `Gta6ModStart`；若本会话曾加载并关闭，且声明 `supports_hot_stop = true` 且支持重入，可直接再次调用 `Gta6ModStart`（否则标记需重启） | 写 `enabled = true`, `quarantined = false`, `crash_count = 0` | `已关闭` → `已装载·已开启` 或 `已开启·需重启` |
| **关闭（Disable）** | 对“已开启”的 Mod 点关闭 | 若当前已加载且 `supports_hot_stop == true`：**立即调用 `Gta6ModStop()`**，注销其所有 Host Tick 回调与受管 Hook（**不调 `FreeLibrary`**，保持映像安全滞留至退出）；若 `supports_hot_stop == false`：不强杀，仅提示重启后生效 | 写 `enabled = false`（下次启动绝不 `LoadLibraryExW`） | `已装载·已开启` → `已关闭`（若已立即停用）或 `已关闭·需重启` |
| **卸载（Uninstall）** | 对任意 Mod 点卸载（**强制弹原生二次确认框**） | ① 若运行中先调 `Gta6ModStop()`；<br>② 若本会话**从未映射 DLL**（如已关闭或加载失败的 Mod）：**立即安全删除 `Mods/<id>/`** 并从列表移除；<br>③ 若本会话**已映射 DLL**（文件被 OS 映像锁占用）：标记 `pending_delete = true, enabled = false`，提示“已停用，将在下次启动时自动彻底删除目录” | 立即删盘则删除状态项；延迟删盘则下次 `gta6_pc_early_init` 自动删盘并清理状态项 | 立即移出列表，或进入 `待卸载（重启清理）` |

> **ZIP 导入安装安全校验细则（Phase 4，对标 `tools/installer/Program.cs:2750-2782`）**：
> - 流式扫描全部条目：拒绝任何含 `..`、前导 `/` / `\`、盘符 `:`、空段或长度 > 240 字符的路径（防 Zip-Slip）；
> - 拒绝 UNIX symlink 外部属性条目（`0xA000`）；
> - 限制压缩包总解压体积 ≤ `256 MiB`、总文件数 ≤ `2048`、单文件压缩比异常防护（防 Zip Bomb）；
> - 自动识别两种合法打法：① 根目录直接有 `mod.json`；② 唯一顶层文件夹 `<id>/mod.json`；
> - 若 `Mods/<id>/` 已存在：弹出原生确认框提示“检测到同名 Mod（旧版 vX → 新版 vY），是否覆盖？”；若旧版当前已加载占用文件，则将新版落盘至 `Mods/_staging/<id>.pending_update` 并在下次 `gta6_pc_early_init` 原子替换。

### B.7 现有社区 Mod（Darner `mods.zip` 布局）兼容性评估

对只读参考样本 `<local-reference-artifact>`（解压于临时 scratch，**未入库、未复制代码**）与参考目录 `<reference-larp-repo>\apps\larp\src\{mods.rs,host_name.rs}` 的纯事实核查如下：

#### 1. `mods.zip` 实测结构与运行机理（纯事实）
- **目录布局**：`mods/forge.dll`（323,584 B，Rust 编译热重载代理）+ `mods/forge/forge_core.dll`（3,399,680 B，功能核心）+ 运行日志/文本（`forge.log`、`settings.txt`、`spawn-journal.txt`、`worldsmith.log`）。
- **导入表实测**：
  - `forge.dll` 导出 `ws_notice`，仅导入标准 Win32 DLL（`kernel32`、`ntdll`、`api-ms-win-core-synch-l1-2-0`），`DllMain` 创建单实例互斥体与监视线程，把 `forge_core.dll` 影子复制后 `LoadLibraryW` 并调用 `ws_start`/`ws_stop`。
  - `forge_core.dll` 导出 `ws_notice` / `ws_start` / `ws_stop`，仅导入标准 Win32 DLL（`kernel32`、`ntdll`、`user32`、`gdi32`、`cabinet`、`psapi`、`bcryptprimitives`、`synch`），**并未静态导入任何 Darner/larp 专属 DLL 导出**。界面通过 Win32 GDI 分层窗口（`UpdateLayeredWindow`）+ `SetWindowsHookExW` / `GetAsyncKeyState` 覆盖绘制。
- **关键运行差异（`worldsmith.log` 实证）**：
  - 日志记录 `game build 1.0.2.1 at 0x7ffbdfee0000`——Darner/larp 是由外部宿主 EXE（`darner.exe`/`larp.exe`）启动并将 `game_scarlett_master.exe` 作为次级模块加载到高地址（`0x7ffb...`），同时 `larp` 使用 `host_name.rs` 修改 `PEB.Ldr` 伪装宿主模块名。
  - 在 `doomsday` 中，**`doomsday.exe` 本身就是重链接后的游戏主进程映像**（`GetModuleHandleW(NULL)` 位于 `0x7ff6/0x7ff7...`）：游戏玩法相关的 `.text` RVA 与 `.data`/`.bss` 全局变量（玩家 Ped、载具、相机、通缉、脚本 VM、ActionMapper、UI 管理器）仍保持在原版 Xbox `1.0.2.1` RVA，但 ~1,424 处 D3D12X / Xbox 平台函数已由 `tools/pe_relinker` 静态替换为原生 PC 实现。

#### 2. 社区 Mod 分类兼容性判定表

| 社区 Mod 类型 | 在 `doomsday` 上能否直接运行 | 决定性原因 |
|---|---|---|
| **① 仅依赖 `1.0.2.1` 玩法 RVA + 自动按 PE 头/构建号扫描主映像的纯内存修改器** | **原理上可运行（但仍需包一层 `mod.json` 与入口约定，不建议裸加载）** | 游戏玩法逻辑 `.text` / `.data` 保持原版 `1.0.2.1` RVA；若 Mod 通过扫描所有模块或 `GetModuleHandleW(NULL)` 定位主映像且不碰 D3D12/平台函数，逻辑可成立 |
| **② 硬编码模块名查找 `game_scarlett_master.exe` / `darner.exe` / `larp.exe` 或假设游戏映像在高位 DLL 区的 Mod** | **不能直接运行** | `doomsday` 主进程名为 `doomsday.exe`，无独立加载的 `game_scarlett_master.exe` 次级模块 |
| **③ 依赖 Darner/larp 私有加载器导出、PEB 宿主名伪装或 UMA 影子内存/DXGI 代理 Hook 的 Mod** | **不能运行** | `doomsday` 无 UMA 模拟层、无 `ID3D12*X` COM 对象、无 Darner 宿主导出 |
| **④ 勾挂 `pe_relinker` 已静态替换的图形/输入/窗口/存储函数，或安装 `SetWindowsHookExW` + `UpdateLayeredWindow` 浮层的 Mod** | **高风险冲突 / 崩溃** | `SetWindowsHookExW` / `GetAsyncKeyState` 与 `pc_kbm.rs` 原生 Raw Input 鼠标捕获及无边框全屏 Flip Model 冲突；覆写 `pe_relinker` 补丁位点会直接破坏图形/平台链 |

#### 3. 是否提供 Darner 兼容层？——明确推荐：**不做**
1. **架构红线（`AGENTS.md §1`）**：伪造 `PEB.Ldr` 宿主名、模拟 `darner.exe` 加载模型或翻译第三方加载器接口，本质上是引入新的运行时兼容桥，违背“0 运行时转发、0 模拟”的终态目标。
2. **稳定性与维护成本**：裸加载无 `mod.json`、无 `Gta6ModStop` 契约的任意 `DllMain` 注入 DLL 无法被管理页安全开启/关闭，极易污染玩家帧率与崩溃日志。
3. **许可与合规边界**：参考样本 `forge_core.dll` 明确包含 `worldsmith by worldsmithh` 的 **GPL-3.0-or-later 及附加署名条款**；我们不复用其代码、不内置任何第三方 Mod、也不为其做定制兼容胶水。
4. **正向生态替代方案**：向社区提供极简原创 `mods_sdk/doomsday_mod_api.h`（< 50 行即可把任意原版 `1.0.2.1` 玩法 Mod 包装成标准 `doomsday` 原生 Mod），获得管理页可视化开关、崩溃归因、中文提示和 `pe_relinker` 禁区保护。

---

## C. 游戏内手机 “Mod” App（管理页）

### C.1 RAGE 手机系统与 `fwui` 逆向取证（100% 实证）

本节所有地址与文件偏移均基于只读查验 `game_scarlett_master.exe`（v1.0.2.1）、`<repo>\assets\data.rpf`、`<worktree-repo>\build\re\gta6_re.sqlite` 及现役 `runtime/platform/src/{pc_kbm.rs,pc_settings_ui.rs}`。

#### 1. 手机资源归属：`phone.gfx` 只管美术，手机 OS 全由 `data.rpf@0x148ae000` 的 `RBF0` 驱动

| 归档位置 | 文件 / 索引 | 大小与格式 | 实证内容与结论 |
|---|---|---|---|
| `data.rpf@0xbf85000` (`fi=511`) | `fi=4` (`phone.gfx`) | `1,379,793 B` (`GFX*` v42) | 仅包含 Scaleform 矢量/动效（`general.phone.Main`, `HighlightPhone`, `MessageBubble`, `TaxiAppSplash`, `PaymentAppAnim*` 及 `phone_IB09.dds`/`phone_IB0D.dds`）。**不定义 App 列表，也不定义页面布局。** |
| `data.rpf@0x148ae000` (`fi=602`, `enc=0x9`) | 共 1,168 文件（其中 1,132 个未加密 `RBF0 v1` XML 树） | 手机与 UI 全套流图/页面/预制体 | **RAGE `fwui` 手机 OS 的真正定义层**（详表见下） |
| `data/ttdb/ui/ttdb_ui.ttpf` | `APP_ICON_*` 切片纹理 | 烘焙 PC 线性纹理包 | 存放所有手机 App 图标（`APP_ICON_SETTINGS`, `APP_ICON_AI_ASSISTANT`, `APP_ICON_CRYPTO`, `APP_ICON_PHONE` 等） |

#### 2. `data.rpf@0x148ae000` 手机核心 `RBF0` 清单（全量核实）

| `fi` | 字节长 | `RBF0` 根类型 / 资源路径 | 关键绑定字段与设计价值 |
|---|---|---|---|
| `831` | `2,159` | `UIMovieView` (`MV_Phone`) | 手机视口根节点：`MV_Phone.PAN_PhoneContainer.VB_PhoneScaler.PAN_PhoneContent.PAN_PhoneHost`，绑定 `UiCellphoneApplicationBase._renderTargetId` |
| `832` | `19,678` | `rage__fwuiFlowBlock` (`phone_launcher`) | 手机总状态机：路由 `app_homescreen_view` ↔ 17 个内置 App（`app_calls`, `app_camera`, `app_contacts`, `app_crypto`, `app_dating`, `app_fitness`, `app_gallery`, `app_news`, `app_payment`, `app_property_management`, `app_settings`, `app_social_media`, `app_taxi`, `app_text_messenger`, `app_texture_display_only`, `app_vehicle_management`, `app_weather`），通过 `to_app_*` / `to_homescreen` / `exit_app` 跳转 |
| `401` | `27,806` | `UIScreen` (`phone/app_homescreen/screens/homescreen_main`) | 手机主屏：`WPAN_AppList`（`rage__fwuiWrapPanel`）+ `rage__fwuiUIItemCreatorConversion` **动态绑定 `UiHomeScreenApp._homeScreenDynamicAppList`**；当前焦点标题 `UiHomeScreenApp._appHomeScreenFocusedAppLabel`；焦点索引 `_focusedIndex`；分页 `_currentTab`/`_tabCount`；按确认键派发脚本事件 **`LaunchFocusedApp`**（通道 `CELLPHONE`，输入消息 `rage__fwuiInputMessageAccept`） |
| `124` | `3,902` | `rage__fwuiPrefab` (`phone/app_homescreen/controls/app_tile`) | 单个桌面 App 图标模板：绑定 `_cellphoneAppId`、`_appTiledTextureId`、`_isAppEnabled`、`_notificationVisible`、`_triggerPulseAnimation`、`UiHomeScreenApp._appNarrationLabel` |
| `90..92` | `1,661` / `3,360` / `3,430` | `phone/app_sandbox` (`UiSandboxApp`) | Rockstar 自带的极简 2 屏示例 App 流图与列表页（`SP_Options` + `list_item_labeled_button`），直接证明手机 App 接入结构极简 |
| `94..100` | `5,601..25,154` | `phone/app_settings` (`UiSettingsApp`) | 内置手机设置 App，其中 `fi=97`（`app_settings_plugin`）本身就是“手机插件管理页”模板 |
| `625..627`, `833..836` | `1,717..9,860` | `phone/app_settings/controls/*` | 现成原生控件：`list_item_phone_settings_button_toggle_card` (`fi=625`)、`list_item_phone_settings_card` (`fi=626`，自带 `pluginStateInstalling`/`pluginStateInstalled`/`PHONE_OS_INSTALL`)、`phone_settings_plugin_card` (`fi=834`，带 `IMG_App` + `TXT_Version`)、`phone_settings_plugin_info_card` (`fi=835`)、`phone_settings_button_toggle` (`fi=833`) |
| `57`, `12`, `13` | `4,680` / `46,396` / `23,649` | `phone<mirror-archive>` | 通用导航栏 `app_navigation_bar` (`fi=57`)、底部操作菜单 `app_action_sheet` (`fi=12`)、二次确认弹窗 `app_action_sheet_confirmation` (`fi=13`) |

#### 3. EXE 原生 `fwui` 单例、哈希规则与已验证 RVA

- **哈希算法实证**：
  - `fwui` 属性/控件模板/分类使用**区分大小写 JOAAT（`lower=False`）**：`Controls=0x1b243adf`、`RadioToggle=0x99337444`、`Toggle=0x21fd55a2`、`Slider=0x80f3187a`、`Enabled=0x769b5cd3`、`Value=0xf4e53011`、`Index=0x3dbcf2f4`；
  - 顶层 `UIApp` 与状态名使用**小写 JOAAT（`lower=True`）**：`cellphone=0xc44a10d7`、`cellphone_camera=0x85f484de`、`phone_app_camera=0x4aa67983`（顺带勘误：`pc_kbm.rs:1496` 原注释将其称为 `HASH_CELLPHONE_IDLE_STATE`，实为 `joaat("phone_app_camera")`）、`pause_menu=0x01c46ad2`、`settings_menu=0x72417e17`。
- **核心引擎对象 RVA**（均在 `0x05841b30` 初始化、`0x022b49d0` 清理）：
  - **44 项 UIApp 枚举表**：`.rdata 0x061b2990..0x061b2b9f`（12 B 步长），反射描述 `0x06860df0`/`0x06860e10`（懒加载 `0x05ca12b0`），`cellphone (0xc44a10d7)` 位于 `0x061b2a50`；
  - **`fwuiApplicationManager`**：全局指针 `0x09e24e10` 与 `0x0999abd8`（`0x05841c60`/`0x05841c67` 均接收 `[rdi+0x9fc30]`），Getter `0x01883db0`（18 处调用）；`is_open = 0x0006e5d0`、`is_visible = 0x000e87b0`、`get_state = 0x006affb0`；启动/切换 `0x023098a0`/`0x023555d0`；命令派发 `0x0583f040 -> 0x01b15010`；
  - **`fwuiDataBindingManager`**：全局指针 `0x074f8af8`（Getter `0x011407a0`，37 处调用），容器查找 `0x00593210`，属性更新派发 `0x0583ef00`（23 处调用，内置临界区 `[mgr+0x1420]`）；
  - **`fwuiEventQueue`（`UIEVENTS`）**：全局指针 `0x09e24da0`（`[rdi+0x85e20]`，29 处引用），脚本事件接收 `0x044c2ca0 -> 0x044ef060` (`vt+0x68`) 与 `0x044c2c50 -> 0x044ef080` (`vt+0x70`)；
  - **EXE 中仅 4 处 `.text` 直接引用 `cellphone (0xc44a10d7)`**：`0x00d933e0`、`0x023bf890`（`pc_kbm.rs:3208` 已对齐此函数逻辑）、`0x029768f0`、`0x03d3c3a0`；
  - **`CText::Get`**：`0x00b85cf0`（已由 `tools/pe_relinker/src/main.rs:8255-8299` 构建期静态替换 4 处调用点至 `gta6_pc_settings_ctext_get`）；
  - **`SettingsMenuDataProvider` 全套控制点**：`pc_settings_ui.rs:45-79` 已验证 15 个函数 RVA（`0x0239d1b0`、`0x0239d470`、`0x023acd20`、`0x023a5a50`、`0x023a5b90` 等）并在 `pe_relinker` 完成 27 处构建期替换，支持 `RadioToggle` / `Toggle` / `Slider` / 右侧 `InfoPanel` / 原生确认弹窗，在标题主菜单与暂停菜单双端均已稳定服役。

#### 4. 关键未定项与 1 趟真卡探针方案（诚实标注）
对 `game_scarlett_master.exe` 全文扫描确认：**EXE 中不存在** `UiHomeScreenApp`、`_homeScreenDynamicAppList`、`LaunchFocusedApp`、`UiSettingsApp`、`to_app_*` 的字符串或 JOAAT 哈希。这证实手机 App 列表与跳转完全由 `.ysc` 脚本经 `fwuiDataBindingManager (0x074f8af8)` 与 `fwuiEventQueue (0x09e24da0)` 驱动。

因此，**仅有一项核心运行事实“需要真卡跑一趟才能定”**：
- 当玩家在 3D 世界掏出手机时，手机脚本是**仅在打开主屏时一次性构建** `UiHomeScreenApp._homeScreenDynamicAppList`，还是**每帧清空重建**？以及点击 `LaunchFocusedApp` 后，脚本传递给 `fwuiEventQueue` 的载荷结构（`_cellphoneAppId` 整数/哈希偏移）是什么？

**Phase 3 前的 1 趟定向探针规格**（严格遵守 `AGENTS.md §6` 隐藏隔离桌面 `WinSta0\gta6-bench`）：
- **开关**：默认关闭诊断环境变量 `GTA6_DIAG_PHONE_PROBE=1`；
- **观察点**：仅在 `fwuiDataBindingManager::0x0583ef00` 与 `fwuiEventQueue::0x044ef060` 命中 `UiHomeScreenApp` 相关哈希时打印只读日志（容器指针、元素个数、元素结构体前 64 B、更新频率、按确认键时的事件载荷）；
- **退出判定**：在 3D 世界掏出手机停留 3 秒、移动焦点、按确认键进入“设置”再退出，全程 1 趟 30 秒即可 100% 锁定数据布局并回答上述问题。

---

### C.2 三条原生技术路线对比与推荐

严守底线：**全部三条路线均为 100% 游戏原生 `fwui` UI，绝不自绘 Win32 GDI 浮层 / ImGui 外挂覆盖，绝不做假图标。**

| 对比维度 | 方案 C-1a：纯手机内原生 App（推荐终态） | 方案 C-1b：手机原生 “Mod” 图标 + 复用 `SettingsMenuDataProvider` 原生管理页（推荐 Phase 3 首发） | 方案 C-2：纯主菜单/暂停菜单 `SettingsMenuDataProvider` 管理页（诚实保底） |
|---|---|---|---|
| **手机主屏 “Mod” 图标** | 有（通过 `fwuiDataBindingManager` 注入 `app_tile`） | 有（同左；点击后挂起手机并直接弹出原生全屏管理页） | 无（不强做假图标） |
| **标题/暂停菜单也能进？** | 需额外加入口（否则 3D 进不去时无法关崩溃 Mod） | **天然双入口**：既可从游戏内手机 “Mod” 点开，也可从标题主菜单/暂停菜单 `设置 -> Mod 管理` 点开 | 主菜单 + 暂停菜单 `设置 -> Mod 管理` |
| **是否需要离线重打包 `data.rpf@0x148ae000`** | **需要**：Step 2 离线写入 `phone/app_mods/*` RBF0 并更新 `phone_launcher` (`fi=832`)，同步记入 `assets/pc_rpf9_signatures.tsv` 走 `rpf9_verify.rs` HC-1 合规校验 | **不需要**（0 RPF 资产改动，不触碰 `data.rpf@0x148ae000`） | **不需要**（0 RPF 资产改动） |
| **手机窄屏 vs 长文本/多操作适配** | 手机窄屏宽度有限，显示“名称 + 版本 + 作者 + 报错原因 + 4 项操作”需做成两级页面（列表页 + `app_action_sheet` 抽屉 + `app_action_sheet_confirmation` 确认框） | 全屏双栏原生列表（左栏 Mod 列表/分组操作，右栏 `InfoPanel` 完整显示作者/版本/简介/许可/失败堆栈/重启提示），中文长文案阅读体验极佳 | 同 C-1b，体验完全一致 |
| **工程风险与工期** | 中等（依赖 1 趟真卡探针 + `rpf9_cooker` 新增 RBF0 编码器与图标烘焙） | **低（风险最小、交付最快）**：图标注入仅依赖 1 趟探针，管理页 100% 复用 `pc_settings_ui.rs` 现役已验证原生控件 | **极低（100% 静态已证实可行）**，零未知风险 |
| **触发条件** | 1 趟探针确认图标注入可行且用户希望完全停留于手机屏幕内 | 1 趟探针确认图标注入可行（**推荐 Phase 3 优先落地，验证后再按需升 C-1a**） | 若 1 趟探针证实手机脚本强锁 App 枚举且无法安全注入图标，立即启用本保底方案 |

**推荐决策路径**：
1. **Phase 2 先落 `SettingsMenuDataProvider` 后端与“主菜单/暂停菜单 → Mod 管理”入口**（保障崩溃救援通路，且 100% 零风险）；
2. **Phase 3 跑 1 趟真卡探针后落地 方案 C-1b**（手机主屏直接出现原生 “Mod” 图标，点开即进入原生 Mod 管理页，零 RPF 重打包；若用户偏好“完全在手机窄屏里操作不切全屏”，则在 Phase 3b 扩展 `rpf9_cooker` 升至 **方案 C-1a**）；
3. 若探针发现手机脚本存在不可绕过的强校验，不硬做假图标，直接诚实交付 **方案 C-2** 并附探针日志证据。

> **关于 HC-1 合规性说明（仅方案 C-1a 涉及）**：现役 `runtime/native/src/rpf9_verify.rs:1-15`（`0x008ec22c` 构建期替换）已支持离线烘焙的 PC RPF9 子归档经 `assets/pc_rpf9_signatures.tsv` 做现场 FIPS 180-4 SHA-256 校验，而未修改归档仍 100% 走原版 `0x028ce530` RSA-2048 校验（已在 `tools/rpf9_cooker/src/cook_input_icons.rs` 烘焙 `data.rpf@0x1e1aa000` 验证通过）。若实施 C-1a，将沿用完全相同的离线烘焙 + 签名清单机制，不破环任何原始 Xbox 文件。

---

### C.3 游戏内 “Mod” 管理页 UI/UX 交互设计

#### 1. App 图标名称与视觉选择
- **推荐图标名**：**`"Mod"`**（与用户原话一致，3 个字符在手机主屏图标下方零换行/零截断，中文与英文玩家均一眼可懂；若需严格区分游戏语言，可在英文界面显示 `"Mods"`、中文界面显示 `"Mod"`）。
- **图标纹理**：
  - Phase 3 首发（零 RPF 重打包）：复用 `ttdb_ui.ttpf` 内现有清晰系统工具类图标哈希（如 `APP_ICON_AI_ASSISTANT` 或待探针列出的未占用系统图标哈希），配独立标题 `"Mod"`；
  - Phase 3b（可选图标美化）：通过现有 `tools/rpf9_cooker` 离线向 `ttdb_ui.ttpf` 烘焙原创极简齿轮/拼图样式 `APP_ICON_MODS` 切片纹理。

#### 2. 界面线框图（方案 C-1b 双栏原生页 / 方案 C-1a 手机两级页对照）

**方案 C-1b（手机点 “Mod” 图标 → 原生双栏管理页，同时支持主菜单/暂停菜单进入）**：
```text
┌────────────────────────────────────────────────────────────────────────────┐
│  [手机主屏]                     点击 "Mod" 图标                             │
│  ┌────┐ ┌────┐ ┌────┐           ==============>                            │
│  │短信│ │设置│ │Mod │  (聚焦底栏: "Mod"  [Enter/A 打开] [Esc/B 返回])        │
│  └────┘ └────┘ └────┘                                                      │
└────────────────────────────────────────────────────────────────────────────┘

┌────────────────────────────────────────────────────────────────────────────┐
│  Mod 管理                        [!] 有 1 项变更将在下次重启游戏后生效        │
├──────────────────────────────────────┬─────────────────────────────────────┤
│  ▼ 快捷操作                          │  详情面板 (原生 InfoPanel)           │
│   > 刷新扫描 Mods 目录                │                                     │
│     导入安装 Mod (压缩包/文件夹)       │  示例 Mod (hello_world)              │
│                                      │  版本：1.0.0   作者：doomsday        │
│  ▼ 已发现的 Mod (3)                  │  状态：已装载 · 已开启 (4 ms)        │
│   > 示例 Mod         [已装载·已开启] │  许可：MIT    加载阶段：post_init    │
│     自定义车库       [已关闭]        │                                     │
│     旧版画质包       [加载失败]      │  简介：                              │
│                                      │  原生 Mod 加载器自测示例，仅在日志   │
│  ▼ 当前选中项操作 (示例 Mod)          │  记录 3D 世界就绪事件。              │
│     状态切换         [开启 / 关闭]   │                                     │
│     立即装载         (不可用:已装载)  │  操作提示：                          │
│     卸载此 Mod       [删除文件]      │  关闭将立即停用功能；彻底释放 DLL    │
│                                      │  文件将在下次重启时生效。           │
├──────────────────────────────────────┴─────────────────────────────────────┤
│  [Enter/A] 确认   [Esc/B] 返回   [R/Y] 刷新扫描   [Del/X] 卸载选中 Mod      │
└────────────────────────────────────────────────────────────────────────────┘
```

**方案 C-1a（纯手机内两级页，复用 `app_settings` + `app_action_sheet` 原生控件）**：
```text
┌─────────────────────────┐          ┌─────────────────────────┐
│ ←  Mod            [刷新]│  按确认   │ ←  示例 Mod             │
├─────────────────────────┤  =====>  ├─────────────────────────┤
│ [!] 1 项需重启生效       │          │ 版本 1.0.0 · doomsday   │
├─────────────────────────┤          │ 状态：已装载 · 已开启    │
│ 示例 Mod         [开 ●] │          │ ─────────────────────── │
│ v1.0.0 · doomsday       │          │ [ 关闭此 Mod ]          │
│ 已装载 · 已开启          │          │ [ 卸载此 Mod ] (红字)   │
├─────────────────────────┤          │ ─────────────────────── │
│ 自定义车库       [关 ○] │          │ 简介 / 错误详情：       │
│ v0.4.2 · alice          │          │ (可滚动查看完整说明或    │
│ 已关闭                  │          │  加载失败原因/崩溃偏移) │
├─────────────────────────┤          └─────────────────────────┘
│ 旧版画质包       [异常!] │                     │ 按“卸载”
│ v0.9.0 · bob            │                     ▼
│ 加载失败：版本不兼容     │          ┌─────────────────────────┐
├─────────────────────────┤          │  确认卸载 “示例 Mod”？   │
│ + 导入安装 Mod...       │          │  已运行中，将于下次启动  │
└─────────────────────────┘          │  自动删除 Mods\hello_.. │
                                     │  [ 确认卸载 ]  [ 取消 ] │
                                     └─────────────────────────┘
```

#### 3. 状态徽章与失败原因全枚举

| 状态码 (`ModUiState`) | 中文显示文案 | 触发条件与可执行操作 |
|---|---|---|
| `LoadedActive` | `已装载 · 已开启` | DLL 已加载且 `Gta6ModStart` 成功；可 **关闭** / **卸载** |
| `EnabledPendingRestart` | `已开启 · 需重启` | 已置 `enabled=true`，但因 `load_stage=early` 或不支持重入需重启生效；可 **关闭** / **卸载** |
| `Disabled` | `已关闭` | `enabled=false` 且本会话未加载（或已安全 `Gta6ModStop`）；可 **开启** / **装载** / **卸载** |
| `DisabledPendingRestart` | `已关闭 · 需重启` | 本会话已加载且不支持热停用，下次启动不加载；可 **重新开启** / **卸载** |
| `NotLoaded` | `未装载` | 刷新扫描新发现的目录，尚未加载；可 **装载（并开启）** / **卸载** |
| `PendingDelete` | `待卸载（重启清理）` | 运行中点击卸载，已停用并排入下次启动前自动删盘；可 **取消待卸载**（若反悔） |
| `Quarantined` | `已隔离（崩溃保护）` | 该 Mod 曾触发未处理崩溃自动隔离；显示崩溃偏移，可 **解除隔离并开启** / **卸载** |
| `LoadFailed` | `加载失败：<简短原因>` | 清单错误、PE 非法、版本不兼容、缺依赖、冲突、`Gta6ModStart` 返回非 0 或触发 SEH 异常；详情区展示完整错误码与日志路径，可 **刷新重试** / **卸载** |

#### 4. 键鼠 + 手柄双端输入与提示图标（沿用单源体系）

完全沿用现役 `pc_kbm.rs` 与 `pc_kbm_icons.rs` 的单源键位映射与提示图标切换（`PromptIconMode::Auto / PC / Xbox`），**零额外输入层、零独立 `SetWindowsHookExW`**：

| 语义操作 | 键盘/鼠标（PC 单源） | 手柄（Xbox 原生） | 底层状态机衔接 |
|---|---|---|---|
| 打开/收起手机 | `↑` / `鼠标中键`（按 `kbm_config.json` 现行手机键） | `D-Pad Up` | 已有 `pc_kbm.rs:3202-3221` `eval_phone_ui_active` 自动切换手机焦点态 |
| 上下/网格移动 | `W/S/A/D` 或方向键 / 鼠标悬停与滚轮 | `左摇杆` / `D-Pad` | 复用原生 `uiScreenNavigationBehavior`（手机）或 `SettingsMenuDataProvider` |
| 确认 / 切换开关 | `Enter` / `鼠标左键` | `A` | 复用原生 `rage__fwuiInputMessageAccept` |
| 返回上一级 / 关闭管理页 | `Esc` / `Backspace` / `鼠标右键` | `B` | 复用原生 `rage__fwuiInputMessageBack` |
| 刷新扫描 `Mods/` | `R`（或点列表顶部的“刷新扫描”项） | `Y` | 同步执行安全目录扫描（耗时 <15 ms）并触发双相位原地刷新 |
| 卸载选中项 | `Delete`（或点“卸载此 Mod”按钮） | `X` | 强制弹出原生二次确认弹窗，默认焦点在“取消”防误触 |

> **关键输入细节**：在方案 C-1b/Phase 4 调用 Win32 `IFileOpenDialog`（导入安装 `.zip` / 文件夹）前，必须先通过 `pc_kbm.rs` 暂停 Raw Input 鼠标锁定并切回可见系统光标、暂停游戏输入派发，关闭对话框后再恢复光标捕获状态，避免鼠标被游戏吸死在屏幕中央。

#### 5. 中文本地化方案（零修改 `data.rpf` 文本包）

- **独占哈希命名空间**：复用 `CText::Get (0x00b85cf0)`（已由 `pe_relinker` 静态替换为 `gta6_pc_settings_ctext_get`），在 `pc_settings_ui.rs` 中将分派扩展到独立不重叠区间：
  - `0x7F00_0001..=0x7F0F_FFFF`：既有 KBM 键鼠设置与超分/画质设置（不动）；
  - **`0x7F20_0000..=0x7F2F_FFFF`（新增）**：Mod 管理系统专属 UTF-8 文本池：
    - `0x7F20_0001..=0x7F20_0FFF`：静态界面文案（中文/英文按当前游戏语言自动返回，例如“Mod”、“Mod 管理”、“刷新扫描”、“导入安装”、“已装载 · 已开启”、“需重启生效”、“确认卸载”等）；
    - `0x7F21_0000..=0x7F27_FFFF`：**双相位（P0 / P1 交替）动态文本槽**，为每个 Mod 的名称、状态徽章、版本/作者副标题、错误详情动态分配稳定槽位；状态变化时翻转相位（P0 ↔ P1）即可驱动 RAGE `fwui` **原地重绘文本且绝不重置滚动条位置**（已由 `pc_settings_ui.rs` 验证可行）。
- **已核实的字体红线**（见 `KBM_IMPL.md §9` / `UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md`）：GTA VI 简中字库缺失 `「」` 字符，所有静态文案与格式化模板严禁出现 `「」`，统一使用全角 `“”` 或半角 `()`，且对第三方 `mod.json` 传入的字符串做控制字符剥离与超长截断保护（防止恶意超长字符串撑爆 UI 排版）。

---

## D. 分阶段实施、验收矩阵与风险/许可治理

### D.1 分阶段排期与独立可验收交付物

| 阶段 | 核心实施内容 | 依赖 | 独立验收判据（必须全部通过才算本阶段闭环） |
|---|---|---|---|
| **Phase 1：规范、核心加载器与示例 Mod** | ① 实现 `runtime/platform/src/pc_mods.rs` + `pc_mods_seh.c`（目录扫描、Schema v1 校验、拓扑排序、`mods_state.json` 原子读写、`LoadLibraryExW`、`post_init`/`on_world_ready` 生命周期、SEH 护罩、`pe_relinker` 禁区表导出）；<br>② 落地 `mods_sdk/doomsday_mod_api.h`；<br>③ 编写 100% 原创示例 Mod `examples/mod_hello`（打印 3D 就绪日志 + 暴露 `supports_hot_stop=true`）与 1 个故意触发 AV 的测试 Mod `examples/mod_fault_test`（仅测 SEH 隔离，不随包分发）；<br>④ 补充 Rust 单元测试（合法/坏 JSON、依赖环、冲突、路径穿越、重解析点拒绝、原子写坏文件恢复） | 用户拍板 #1/#2/#4 | ① `cargo test` 全绿；<br>② `bridge_guard --report` 桥标记保持 `5`（0 新增）；<br>③ WARP 75 s Debug+GBV（隔离桌面 `WinSta0\gta6-bench`）携带 `mod_hello` 启动：`ExitCode=0`, `d3d12_errors=0`，日志确认 `post_init` 与 `on_world_ready` 正常触发；<br>④ 携带 `mod_fault_test` 时 SEH 拦截标记 `FAULTED` 且主进程不崩；<br>⑤ `--prewarm-pso --fresh` 干净首局日志确认 `0` Mod 加载，且 `fg_fresh_pso=0 / cold_compile=0 / load_miss=0`；<br>⑥ 无 Mod 时真卡 1440p 稳态 30 s 与基线 0 退化（`≤ 16.67 ms`, 1% low `≤ 1.25×`, `>33.3 ms = 0`, 固定回归帧 `magenta=0`） |
| **Phase 2：管理后端命令与崩溃隔离 + 紧急入口** | ① 实现统一管理命令状态机（刷新扫描、装载、开启、关闭、卸载 + `pending_delete` 下次启动清理）；<br>② 增强 `diagnostic_crash_handler` 模块归因 + 连续崩溃自动隔离 `quarantined` + `--no-mods`/`GTA6_NO_MODS=1` 安全模式；<br>③ 在 `pc_settings_ui.rs` 下接入“主菜单 / 暂停菜单 → Mod 管理”原生页面（独占 `0x7F20_xxxx` 文本池），先打通全部开关/卸载/错误查看/崩溃解封流程 | Phase 1 | ① `pending_delete` 下次启动前自动删盘与崩溃隔离自动触发均有可复现自动化用例通过；<br>② 标题主菜单 + 暂停菜单 + 键鼠/手柄双端完整交互通过（0 缺字 `「」`、0 滚动重置）；<br>③ 100% 满足 Phase 1 的 `bridge_guard=5`、WARP Debug+GBV、1440p 稳态帧时与 `magenta=0` 门禁 |
| **Phase 3：1 趟手机真卡探针 + 手机 “Mod” App** | ① 在隔离桌面 `WinSta0\gta6-bench` 跑 1 趟默认关闭探针 `GTA6_DIAG_PHONE_PROBE=1`，实测 `_homeScreenDynamicAppList` 写入节律与 `LaunchFocusedApp` 载荷；<br>② 若可行：按用户拍板落地 **方案 C-1b**（手机主屏原生 “Mod” 图标 + 拉起原生管理页，0 RPF 重打包）或升级 **方案 C-1a**（离线烘焙 `phone/app_mods/*` RBF0 进 `data.rpf@0x148ae000` + `pc_rpf9_signatures.tsv` HC-1 校验 + 专用 `APP_ICON_MODS`）；<br>③ 若探针证实不可行：诚实锁定 **方案 C-2** 并把探针日志证据写入 `docs/native/OPEN_ISSUES.md` | Phase 2 + 用户拍板 #5/#6 | ① 附探针实测日志与手机主屏/管理页真卡截图（`WinSta0\gta6-bench`）；<br>② 手机内掏出 → 选中 “Mod” → 装载/开启/关闭/卸载 → 返回 3D 全流程在键鼠 + 手柄双端无卡死、不破坏 `eval_phone_ui_active` 与相机控制；<br>③ 方案 C-1a 额外门禁：`rpf9_verify.rs` SHA-256 校验通过，原版 RSA 校验 `0x028ce530` 未被绕过；<br>④ 满足全部 AGENTS §4 真卡稳态与 `bridge_guard=5` / 干净首局 PSO / `magenta=0` 门禁 |
| **Phase 4：ZIP/文件夹导入安装 + 启动器联动 + 全量回归** | ① 实现流式 ZIP/文件夹导入安装器（含 Zip-Slip、软链、Zip Bomb、重名覆盖确认、`pending_update` 热覆盖队列）与 Win32 `IFileOpenDialog` 光标安全切换；<br>② 启动器 `tools/installer` 新增只读辅助按钮“打开 Mods 文件夹”（自动建空 `Mods/` + `README.txt`），不改变 `IsAllowedPackageMemberStatic` 更新白名单；<br>③ 跨场景（`city_walk`/`drive`/`newgame`）+ 模拟升级/重装全量回归 | Phase 3 + 用户拍板 #3 | ① Zip-Slip / 符号链接 / 越界路径 / 损坏包 / 重名覆盖全套安全单测通过；<br>② 模拟启动器自更新覆盖后 `Mods/` 与 `mods_state.json` 100% 完好；<br>③ 全路线真卡 1440p 稳态验收（加载示例 Mod 与 0 Mod 两组对比均满足 `≤ 16.67 ms`、1% low `≤ 1.25×`、`>33.3 ms = 0`、上传环/BIG0/纹理重传/动态 CBV 增量 = `0`、固定回归帧 `magenta=0`、干净首局 PSO 0 冷编、`bridge_guard` 桥标记 = `5`） |

> **自动化安全执行红线（`AGENTS.md §6.8`）**：上述所有需要启动窗口的阶段验证（真卡跑测、WARP 门禁、探针采集、固定帧对比、PSO 预热、显卡体检）统一经 `<gpu-queue>/queue.ps1` 排队并通过 `tools/bench/hidden_desktop.ps1` 在隐藏隔离桌面 `WinSta0\gta6-bench` 内运行，日志须核验 `[HIDDEN_DESKTOP] ... desktop='WinSta0\gta6-bench'`。

### D.2 风险评估与许可/安全边界

| 风险类别 | 具体风险 | 缓解与硬性边界 |
|---|---|---|
| **第三方开源许可污染** | 社区已有 Mod（如只读样本 `mods.zip` 中的 `forge_core.dll`）采用 GPL-3.0-or-later 且带附加署名条款（`worldsmith by worldsmithh` / Cavs） | 本仓 **100% 原创**加载器、`mods_sdk` 头文件与示例 Mod；**严禁**复制/反编译/移植任何第三方 Mod 或 `larp`（GPL-3.0）代码；发布包**绝不捆绑**任何第三方 Mod |
| **任意原生 DLL 安全风险** | `Mods/` 允许加载任意 Win32 x64 DLL，恶意 Mod 拥有与当前 Windows 账户相同的本机进程权限 | ① 首次进入 Mod 管理页展示明确中文安全提示（“Mod 属于第三方原生代码，仅从可信来源安装”）；<br>② 禁止游戏内联网下载/自动执行远程脚本；<br>③ 严防 Zip-Slip / 符号链接越界；<br>④ 记入 `entry_sha256` 便于玩家与排障溯源 |
| **Mod 稳定性拖累本体口碑** | 第三方 Mod 写坏内存或拖慢帧率，用户误以为是 `doomsday` 本体退化 | ① 崩溃日志明确标注 `[MODS_LOADED: ...]` 与 `[MOD_BLAME]`，避免与本体 bug 混淆；<br>② 崩溃环自动隔离（`quarantined`）；<br>③ 提供一键安全模式（`--no-mods` / `GTA6_NO_MODS=1`）；<br>④ `pe_relinker` 禁区表拦截误覆写图形/平台补丁的 Mod |
| **杀软 / Windows SmartScreen 误报** | 宿主通过 `LoadLibraryExW` 动态加载非签名 DLL 并提供 `rva_write_safe` 能力 | 仅使用标准合法 Win32 API（`LoadLibraryExW`、`VirtualProtect`、`FlushInstructionCache`），不做任何进程外注入、反调试或 PEB 伪装 |
| **干净首局与 PSO 污染** | 若在 `--prewarm-pso` 期间加载 Mod，可能改变着色器或引发首局卡顿 | `--prewarm-pso` / `--prewarm-selfcheck` 物理短路在加载器之前退出，保证干净首局基线 100% 纯净 |

---

## 附录 A：`mods_sdk/doomsday_mod_api.h`（C/C++ ABI v1 草案）

> 说明：本阶段为纯静态设计，此头文件以草案形式嵌入文档；Phase 1 实施时正式落盘为 `mods_sdk/include/doomsday_mod_api.h` 并附带零依赖示例 `examples/mod_hello`。

```c
/*
 * doomsday_mod_api.h — Native Windows Mod SDK ABI v1 for doomsday (GTA VI PC Native Port)
 * Original work. Pure C99/C11 ABI, zero Xbox/D3D12X/UMA bridge dependencies.
 */
#ifndef DOOMSDAY_MOD_API_H
#define DOOMSDAY_MOD_API_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define GTA6_MOD_ABI_VERSION 1u

typedef enum Gta6ModResult {
    GTA6_MOD_OK                = 0,
    GTA6_MOD_ERR_INVALID_ARG   = -1,
    GTA6_MOD_ERR_OUT_OF_RANGE  = -2,
    GTA6_MOD_ERR_PROTECTED_RVA = -3, /* Hit pe_relinker / .gta6pc protected graphics/platform region */
    GTA6_MOD_ERR_ACCESS_FAULT  = -4, /* SEH / VirtualQuery rejected memory access */
    GTA6_MOD_ERR_HOOK_CONFLICT = -5,
    GTA6_MOD_ERR_INTERNAL      = -6
} Gta6ModResult;

typedef enum Gta6ModLogLevel {
    GTA6_MOD_LOG_DEBUG = 0,
    GTA6_MOD_LOG_INFO  = 1,
    GTA6_MOD_LOG_WARN  = 2,
    GTA6_MOD_LOG_ERROR = 3
} Gta6ModLogLevel;

typedef enum Gta6ModFlags {
    GTA6_MOD_FLAG_NONE              = 0u,
    GTA6_MOD_FLAG_SUPPORTS_HOT_STOP = 1u << 0, /* Gta6ModStop() cleanly suspends all features immediately */
    GTA6_MOD_FLAG_SUPPORTS_UNLOAD   = 1u << 1  /* Reserved; host defaults to keeping DLL mapped until exit */
} Gta6ModFlags;

typedef uint64_t Gta6ModHandle;

typedef void (*Gta6ModTickFn)(void* user_data, double delta_sec);

/* Filled by the Mod inside Gta6ModGetInfo() */
typedef struct Gta6ModInfoV1 {
    uint32_t    struct_size; /* Must be set to sizeof(Gta6ModInfoV1) */
    uint32_t    abi_version; /* Must be GTA6_MOD_ABI_VERSION (1) */
    const char* mod_id;      /* UTF-8, must match mod.json "id" and directory name */
    const char* name;        /* UTF-8 display name */
    const char* version;     /* UTF-8 SemVer */
    const char* author;      /* UTF-8 author */
    uint32_t    flags;       /* Bitmask of Gta6ModFlags */
    uint32_t    reserved;    /* Must be 0 */
} Gta6ModInfoV1;

/* Provided by doomsday_platform.dll to Gta6ModStart() — valid until process exit */
typedef struct Gta6ModHostApiV1 {
    uint32_t    struct_size;
    uint32_t    abi_version;         /* GTA6_MOD_ABI_VERSION (1) */
    void*       host_ctx;            /* Opaque per-mod context, pass back as first arg */

    /* Primary game image facts (native doomsday.exe, zero spoofing) */
    uintptr_t   game_base;           /* GetModuleHandleW(NULL) */
    size_t      game_image_size;     /* SizeOfImage of doomsday.exe */
    const char* game_build;          /* e.g. "1.0.2.1" */
    const char* doomsday_version;    /* e.g. "0.0.16" */

    /* Logging & directories (UTF-8) */
    void        (*log_utf8)(void* host_ctx, Gta6ModLogLevel level, const char* msg);
    int32_t     (*get_mod_dir_utf8)(void* host_ctx, char* out_buf, size_t out_cap);
    int32_t     (*get_mod_config_dir_utf8)(void* host_ctx, char* out_buf, size_t out_cap);

    /* Guarded RVA memory access (SEH + pe_relinker protected-region denylist) */
    Gta6ModResult (*rva_read_safe)(void* host_ctx, uint32_t rva, void* out_buf, size_t len);
    Gta6ModResult (*rva_write_safe)(void* host_ctx, uint32_t rva, const void* data, size_t len);

    /* Optional managed gameplay-only inline hook (blocked on graphics/platform patches) */
    Gta6ModResult (*hook_install)(
        void*          host_ctx,
        uint32_t       rva,
        void*          detour_fn,
        void**         out_orig_trampoline,
        Gta6ModHandle* out_handle
    );
    Gta6ModResult (*hook_remove)(void* host_ctx, Gta6ModHandle handle);

    /* Main-thread frame tick & read-only world queries */
    Gta6ModResult (*register_tick_cb)(
        void*          host_ctx,
        Gta6ModTickFn  fn,
        void*          user_data,
        Gta6ModHandle* out_handle
    );
    Gta6ModResult (*unregister_tick_cb)(void* host_ctx, Gta6ModHandle handle);

    uint32_t    (*is_3d_world_active)(void* host_ctx);  /* 1 when 3D world active, else 0 */
    uintptr_t   (*get_local_ped_ptr)(void* host_ctx);   /* Safe read of [game_base + 0x0ab56e38] */
    void*       (*get_game_hwnd)(void* host_ctx);       /* Native Win32 HWND (nullable before window init) */
} Gta6ModHostApiV1;

/*
 * Required Mod DLL exports (C linkage, exact symbol names):
 *   __declspec(dllexport) int32_t Gta6ModGetInfo(Gta6ModInfoV1* out_info);
 *   __declspec(dllexport) int32_t Gta6ModStart(const Gta6ModHostApiV1* host);
 *   __declspec(dllexport) void    Gta6ModStop(void);
 *
 * Optional Mod DLL exports:
 *   __declspec(dllexport) void    Gta6ModOnWorldReady(void);
 *   __declspec(dllexport) void    Gta6ModUnload(void);
 */

#ifdef __cplusplus
}
#endif

#endif /* DOOMSDAY_MOD_API_H */
```

---

## 附录 B：用户拍板的 6 项决策（已全部按推荐方案确认生效）

> 以下 6 项均已于 Phase 1 启动前经用户确认，全部采用“推荐方案”作为后续全部阶段的唯一真源。

| # | 已拍板问题 | 已确认方案（推荐） | 备选方案与权衡（归档） |
|---|---|---|---|
| **1** | **Mod 状态文件保存位置** | **已确认：`%LOCALAPPDATA%\doomsday\mods_state.json`**（按规范化 `Mods` 目录分桶，与现有 `kbm_config.json`、`settings.json` 同目录，原生支持 `GTA6_TEST_LOCALAPPDATA` 隔离且重装本体不丢配置） | 备选：`<游戏目录>\Mods\mods_state.json`（绿色拷贝整个游戏目录时连状态一并带走，但与现有 `%LOCALAPPDATA%\doomsday\` 配置体系割裂） |
| **2** | **开启 / 关闭是否即时生效** | **已确认：混合即时（默认安全）**——本会话未加载的非 `early` Mod 点“开启”可立即装载生效；支持 `supports_hot_stop` 的 Mod 点“关闭”立即调用 `Gta6ModStop()` 停功能但**不调 `FreeLibrary`**；其余情况标“需重启生效”，卸载运行中 Mod 走 `pending_delete` 下次启动前自动删盘 | 备选：全部严格“下次重启生效”（实现更简单，零即时态分支，但交互反馈不如“即开即停”直观）；不建议强行 `FreeLibrary`（UAF 崩溃风险高） |
| **3** | **管理页“装载”按钮的语义范围** | **已确认：两者兼顾，分阶段落地**——Phase 2/3 先支持“刷新扫描并立即装载已放入 `Mods/` 的 Mod”；Phase 4 再补“游戏内文件选择框导入 `.zip` / 文件夹（含 Zip-Slip 安全校验）+ 启动器打开 `Mods/` 文件夹” | 备选：仅支持“扫描装载已放入 `Mods/` 的 Mod”，把压缩包解压留给用户手动或启动器完成（避免全屏游戏弹 Win32 文件选择框切焦点） |
| **4** | **是否建设 Darner / `mods.zip` 运行时兼容层** | **已确认：不做兼容层**（恪守 `AGENTS.md §1` 零模拟/零转发与 GPL-3.0 隔离原则；提供极简 `doomsday_mod_api.h` 供作者原生适配） | 备选：仅在后期以默认关闭的诊断开关支持扫描裸 DLL（风险极高：无 `Gta6ModStop`、与 `pc_kbm.rs` / `pe_relinker` 冲突频发，不推荐） |
| **5** | **手机 “Mod” App 落地路线** | **已确认：Phase 3 先落方案 C-1b（手机原生 “Mod” 图标 + 复用 `SettingsMenuDataProvider` 双栏管理页，零 `data.rpf` 重打包且同步支持主菜单/暂停菜单救援入口）**；若后续追求完全停留在手机窄屏内，再于 Phase 3b 扩展至方案 C-1a（离线烘焙 `phone/app_mods/*` RBF0 + HC-1 签名校验） | 备选：Phase 3 一步到位直接做方案 C-1a（视觉最原汁原味，但需新增 RBF0 编码器与重打包 `data.rpf@0x148ae000`，且仍需保留主菜单入口用于崩溃救援） |
| **6** | **手机 App 图标名称** | **已确认：`"Mod"`**（与需求原话一致，简短 3 字符在手机图标下绝不截断，中英文通用；若选按语种切换，英文界面可显示 `"Mods"`） | 备选：全语种统一 `"Mods"`（更贴合英文复数习惯，但略偏离中文口语“Mod”） |

---

## 实施进度与验收记录

### Phase 1：目录规范 + `doomsday_mod_api.h` + 原生加载器 + SEH 护罩 + `pe_relinker` 禁区表 + 示例 Mod（已通过验证）

- **代码提交**：`779643c`（前置回滚 tag `pre-mods-phase1` = `7715a80`，分支 `features/mods-design`，严格未含 Phase 2–4 UI）
- **类别**：原生平台服务 / EXE 改写 / SDK / 单测 / 文档台账（**0 运行时桥、0 模拟转发**）
- **交付物**：
  1. `mods_sdk/doomsday_mod_api.h`（132 行，纯 C ABI v1，`Gta6ModInfoV1` / `Gta6ModHostApiV1`，无任何 Xbox/D3D12X/UMA 桥接）；
  2. `tools/pe_relinker/src/main.rs`：构建期在 `.gta6pc` 内嵌按起止 RVA 排序合并的 **`1,420` 项受保护禁区表**（`11,360 B @ 0xb074f50`，覆盖 `[0, 0x1000)` PE 头 + 全部 `1,424` 处补丁 + `.gta6pc` 节）并由入口蹦床登记至 `gta6_pc_mods_register_protected_rvas`；
  3. `runtime/platform/src/{pc_mods.rs,pc_mods_seh.c}` + `gta6_platform.def`（`+4` 导出）：完整实现 `Mods/` 扫描、`mod.json` Schema v1 Fail-Closed 校验（RFC 8259 JSON / SemVer / SHA-256 / 路径穿越拒绝 / 重解析点拒绝 / PE64 检验）、Kahn 确定性拓扑排序与冲突裁剪、`mods_state.json` 原子写与损坏备份恢复、`pending_delete` 启动前删盘、`LoadLibraryExW` 安全加载、MSVC `__try/__except` SEH 边界隔离、`--prewarm-pso`/`--prewarm-selfcheck`/`--no-mods`/`GTA6_NO_MODS=1` 零扫描短路，及 `GTA6_MODS_DIR`/`GTA6_MODS_STATE_PATH`/`GTA6_TEST_LOCALAPPDATA` 隔离；无 `Mods/` 目录时零磁盘写入且帧热路径仅 ~1 ns relaxed atomic 检查；
  4. `runtime/native/src/present.rs`：经 `GetProcAddress` 边沿通知 `post_init` / `on_world_ready` 与帧 Tick；
  5. `examples/{mod_hello,mod_fault_test,build_example_mods.ps1}`：原创参考 Mod（`rva_read_safe` 读 `'MZ'`、验证 `rva_write_safe` 拦截 PE 头返回 `-3`、`register_tick_cb`、`Gta6ModOnWorldReady` 写独立日志）与 SEH 故障隔离测试 Mod（不随发行包分发）。
- **验证摘要（证据目录 `build/runs/20261226_mods_phase1/`，全经 `<gpu-queue>/queue.ps1 -Owner mods`、`WinSta0\gta6-bench HDESK+PEB`、每趟 PRE/POST `gpu_healthcheck 100` `0.02 ms PASS`）**：
  - **单测**：`gta6_platform 71/71 PASS`（含 9 项 `pc_mods::tests::*` 覆盖 JSON/循环/冲突/路径穿越/真实 `mklink /J` 重解析点/原子状态与损坏恢复/禁区二分/短路开关/实弹 SEH `0xC0000005` 捕获）+ `gta6_native 112/112 PASS`；
  - **架构守卫**：`bridge_guard.py --report --check-inventory EXIT 0`（`runtime/ 135,815` 行，桥标记 **`5`** [`0` 新增]，`4B 387 / 5B 1424`，`R2=2`）；
  - **Wave32 WARP Debug+GBV**：`warp_w32_75s_mod_hello`（75 s）与 `warp_w32_30s_mod_fault`（30 s）均 `ExitCode=0 / D3D12 total=0 / DESC_UNALIGNED srv=0 uav=0 / plib rc_after=0`；实证 `mod_fault_test` 触发 `0xC0000005` 被 SEH 拦截为 `ERR_MOD_FAULTED_START` 并原子落盘 `crash_count=1`，`mod_hello` 与宿主正常跑满；
  - **干净 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12`**：`PREWARM v6 DONE in 1.3 s`（`96,376` PSO, `failed=0`, `3,251` 热种子键 + `1,600` `G6SD` 项），`PASS_FAST (60/60)`，且在已放置 `mod_hello` 下实证 `mods_state_created=False` / `doomsday_platform_log_created=False`（**0 Mod 扫描、0 加载**）；
  - **RX 9070 1440p 1:1 30 s 稳态（搬运全 `0`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`、9/9 PNG `magenta=0`）**：无 Mod `city_1209 15.92 ms (62.83 fps, 1% low 21.28 ms, >33.3=0)`、`city_2148 15.93 ms (62.78 fps, 1% low 22.87 ms, >33.3=0)`、`drive_real 17.93 ms (55.76 fps, 1% low 24.30 ms, >33.3=0)`、`newgame_mom`（`"是为了我妈才偷的"`）`magenta=0` 目检清晰；带 `mod_hello` `city_1209 16.29 ms (61.40 fps, 1% low 23.12 ms, >33.3=0)` 且 `build/mods_logs/mod_hello.log` 实证 `post_init → first frame tick → on_world_ready (3d_active=1, local_ped=0x2a00ecf86c0)` 全链贯通。
- **诚实未实测边界**：见 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)（WARP 为菜单期门禁、`hook_install`/`hook_remove` 于 Phase 1 保留接口暂返 `UNSUPPORTED`、RTX 4060 Ti Wave32 未测、`master` 既有 `drive_real` 与 1% low 差距未变更）。

---

### Phase 2：管理后端状态机 + 崩溃归因自动隔离 + 原生设置页 `"MOD 管理"` 独立页签 + 预留只读手机探针（已通过验证）

- **代码提交**：`04d0194`（前置回滚 tag `pre-mods-phase2` = `3da2117`，分支 `features/mods-design`，严格未含 Phase 3 手机图标改写与 Phase 4 `.zip` 导入）
- **类别**：原生平台服务 / EXE 改写 / 诊断 / 单测 / 文档台账（**0 运行时桥、0 模拟转发、0 自绘 UI、0 `data.rpf` 重打包**）
- **交付物与关键设计实现**：
  1. **管理后端状态机（`runtime/platform/src/pc_mods.rs`）**：
     - 完整状态机与持久化原子写：`ModUiStatus`（`LoadedActive` / `EnabledPendingRestart` / `Disabled` / `DisabledPendingRestart` / `NotLoaded` / `PendingDelete` / `Quarantined` / `LoadFailed` / `Incompatible`），`is_incompatible_error_code()` 精确识别 `ERR_GAME_BUILD_MISMATCH` / `ERR_API_VERSION_UNSUPPORTED` / `ERR_SCHEMA_UNSUPPORTED` / `ERR_ABI_VERSION_MISMATCH`；
     - **混合即时生效（永不 `FreeLibrary`）**：`refresh_mods_for_ui()` 重扫 `Mods/` 标记新目录为 `[未装载]`；`load_new_mods_for_ui()` 刷新并立即 `LoadLibraryExW` + `Gta6ModStart` 装载非 `early` 新 Mod（进 3D 后同步补发 `Gta6ModOnWorldReady`）；对声明 `supports_hot_stop=true` 的 Mod 执行立即 `Gta6ModStop()` 热停用与就地热重启（不调用 `FreeLibrary`），未声明热停用者标 `[关闭需重启]`；
     - **安全卸载**：未在本会话映射的 Mod 二次确认后立即安全删盘（重解析点与根目录 containment 校验）；已映射 Mod 二次确认后先停用（若 `supports_hot_stop=true`）并写入 `pending_delete=true`（支持“取消待卸载”），下次启动 `early_init` 在 CRT/Mod 加载前自动删除目录；
     - **安全模式救援**：`--no-mods` / `GTA6_NO_MODS=1` 启动期零扫描、零 DLL 加载；玩家进入 `"MOD 管理"` 时经 `ensure_safe_mode_catalog_loaded()` 仅做纯元数据目录扫描（零 `LoadLibraryExW`），显示安全模式提示并允许关闭、卸载或解除隔离以救援坏 Mod。
  2. **崩溃归因与自动隔离（`runtime/platform/src/pc_platform.rs` + `pc_mods.rs`）**：
     - 装载任何 Mod 前先将模块地址区间登记至无锁固定槽位表 `MOD_RANGE_SLOTS`；
     - `diagnostic_crash_handler` 捕获未处理崩溃时零堆分配检查 `RIP` 与前 6 帧展开返回地址，命中已登记 Mod 区间即经原生 Win32 `CreateFileW/WriteFile` 原子写出 `<state_path>.blame`；下次 `early_init` 自动合并该归因文件；
     - 连续 SEH 故障或未处理崩溃达 `crash_count >= 2`（或启动 `<= 15 s` 内归因崩溃）自动置 `quarantined=true, enabled=false` 并在下次启动跳过加载；UI 清晰展示失败/隔离原因与双解除路径（`解除隔离并开启` / `仅解除隔离（保持关闭）`）。
  3. **原版设置页独立 `"MOD 管理"` 页签（`runtime/platform/src/pc_settings_ui.rs` + `tools/pe_relinker/src/main.rs` + `gta6_platform.def`）**：
     - 复用 GTA VI 唯一共享的 `SettingsMenuDataProvider`（`0x023a5590 BuildCategories`），经 5B `CallExport` 补丁 `mods_settings_build_cats_0x23a551c` 在原版 8 个顶栏页签末尾原生追加第 9 页签 `MOD 管理`（`CAT_MODS_SETTING = 0x7F20_0000`, `tabs=8->9`）；
     - **CText `DoesTextLabelExist*` 根因修复**：静态逆向发现 Scaleform `fwuiTextField` 在顶栏标签测量前调用 `DoesTextLabelExist*`（`0x012b7d00`/`0x01cd5270`/`0x0375e5f0` -> 唯一内部查表 `0x0375d280`）；新增导出 `gta6_pc_settings_ctext_lookup_inner` 与 3 处 5B 补丁（`0x12b7d28`/`0x1cd529f`/`0x375e623`），使独占哈希段 `0x7F20_0001..=0x7F2F_FFFF` 原生通过存在性校验与文本解析（同步为 Phase 3 手机 `"Mod"` 标签复用铺平道路）；
     - **原生三组双栏布局**：Group 0（快捷操作：刷新扫描 / 装载新发现）、Group 1（已发现的 Mod：名称/版本/作者/中文状态标签，自动替换缺字 `「」→“”`）、Group 2（当前选中项操作：开启/装载/解除隔离/取消待卸载、关闭/仅解除隔离、卸载二次确认 + `X` 键取消）；右侧复用原版 `InfoPanel` 展示完整元数据、错误/隔离原因与即时反馈；所有单行状态更新采用 `P0/P1` 交替哈希就地刷新，**零滚动位置重置**；键鼠（`ESC`/`↑↓`/`Enter`/`Q`/`E`/`X`/`Backspace`）与手柄（`START`/`DPAD`/`A`/`LB`/`RB`/`B`）均正常导航，原版 `控制方案` 页签与返回 3D 零破坏。
  4. **预留默认关闭 Phase 3 手机只读探针（`runtime/platform/src/pc_phone_probe.rs` + `pc_kbm.rs`）**：
     - 仅在显式设置 `GTA6_DIAG_PHONE_PROBE=1` 时观测 `0x0583ef55`（DataBinding Update）、`0x044c2cc3`（UI Event Queue Recv）与手机开关边沿（零写入、零修改行为、默认关闭 0 开销）；Phase 2 严格未跑真卡探针、未改动手机图标。
  5. **`pe_relinker` 2-pass 确定性与台账同步**：`4B = 391 (+4)`、`5B = 1,430 (+6)`、受保护禁区表 `protected_rvas = 1,426`；2-pass 重链接逐字节一致（`doomsday.exe` SHA-256 `FAF4E0F3...F11A`，`doomsday_platform.dll` SHA-256 `28A60AAE...8DD2`）；`docs/native/bridge_inventory_items.md` 已同步。
- **验证摘要（证据目录 `build/runs/20261226_mods_phase2/`，全经 `<gpu-queue>/queue.ps1 -Owner mods`、`WinSta0\gta6-bench HDESK+PEB`、每趟 PRE/POST `gpu_healthcheck 100` `0.02–0.04 ms PASS`）**：
  - **单测**：**`221 / 221 PASS`**（`gta6_platform 76/76` [0 警告，含 Phase 2 状态机/崩溃归因隔离/安全模式/UI 文本格式化/手机探针单测] + `pe_relinker 33/33` + `gta6_native 112/112`）；
  - **架构守卫**：`bridge_guard.py --report --check-inventory EXIT 0`（`runtime/ 139,837` 行 [`minidump.rs=183, native=104,127, platform=35,527`]，桥标记 **`5`** [`DepthUavBlitter: 5`, **0 新增**]，虚拟盘符桥 `0`，Xbox 导出 `0`，`4B 391 / 5B 1430`，`R2=2`）；
  - **Wave32 WARP 75 s Debug+GBV（最终 `1430`-patch 产物 `p2_warp_w32_75s_final` + `mod_hello`）**：`ExitCode=0`，`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`，`DESC_UNALIGNED srv=0 uav=0`，`cold_compile=0`，`load_miss=0`，`fg_fresh_pso=0`，`plib rc_after=0`，`D3DSCache +0.00M,+0f`，`protected_rvas=1426`；
  - **干净 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12`（`p2_step8_prewarm_clean`，预置 `mod_hello`）**：`PREWARM v6 DONE in 1.5 s`（`96,376` PSO, `failed=0`, `3,251` 热种子键），`PASS_FAST (60/60)`，`mods_state_created=False` / `doomsday_platform_log_created=False`（**0 Mod 扫描/加载**）；
  - **RX 9070 1440p 1:1 非回归 5 趟（`p2_nomod_{city_1209,city_2148,drive_real,newgame_mom}` + `p2_mod_hello_city_1209`，搬运全 `0`，`d3d12_errors=0`，`cold_compile=0`，`load_miss=0`，`fg_fresh_pso=0`，9/9 PNG `magenta=0`）**：无 Mod `city_1209 16.19 ms (61.77 fps)`、`city_2148 16.92 ms (59.10 fps)`、`drive_real 18.68 ms (53.54 fps)`、`"是为了我妈才偷的"` `out_f26170_t51.0s.png` 目检清晰；带 `mod_hello` `city_1209 16.52 ms (60.53 fps, >33.3=0)` 且 `on_world_ready` 实证触发；
  - **RX 9070 1440p 1:1 `"MOD 管理"` 全生命周期 + 安全模式 + 键鼠/手柄实机 E2E（5 趟：`p2_e2e_boot1_kbm`、`p2_e2e_boot2_reboot_gamepad`、`p2_e2e_lifecycle_b1`、`p2_e2e_lifecycle_b2`、`p2_e2e_safemode`，24/24 PNG `magenta=0` 全部目检无缺字与滚动跳回）**：实机完整闭环验证顶栏 `MOD 管理` 独立页签、运行期拖入 `mod_hello` 后 `刷新扫描` 发现 `[未装载]` → `装载新发现` 即时 `LoadLibraryExW + Gta6ModStart + on_world_ready` → `关闭（立即停用）` 调 `Gta6ModStop` 不调 `FreeLibrary` 且就地变 `[已关闭]`（光标停 `6/7` 零滚动重置）→ `开启` 热重启 → 未映射 Mod 二次确认立即删盘 → 已映射 Mod 卸载二次确认 + `X` 键取消 + 确认落盘 `pending_delete=true` `[待卸载/需重启]` → 重启 `early_init` 自动删盘（`mod_hello_deleted=True`）→ 连续 2 次故障自动隔离 `[已隔离]` 并次局跳过加载 → 双路径解除隔离（`解除隔离并开启` 与 `仅解除隔离（保持关闭）`）→ `GTA6_NO_MODS=1` 安全模式 0 DLL 加载与页面救援关闭 → 键鼠/手柄往返原版 `控制方案` 并关闭返回 3D。
- **诚实未实测边界**：见 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)（GTA VI v1.0.2.1 账户页按 Enter 直入 3D 故事模式无独立主菜单设置落脚页但全 EXE 共享唯一 `SettingsMenuDataProvider`；未处理子线程原生崩溃归因经单测覆盖尚未在真卡刻意制造子线程 AV 退出；Phase 3 `GTA6_DIAG_PHONE_PROBE=1` 真卡探针按计划未执行；RTX 4060 Ti Wave32 未测；`master` 既有 §4 `drive_real`/1% low 差距未变更）。

---

### Phase 3：严格 W^X 原生 10 节 PE 布局 + 参考修改器 WorldSmith 原生生效（Track A）+ 手机主屏原生 `"Mod"` 入口 C-1b（Track B）（已通过验证）

> **开源致谢与许可声明（GPL-3.0 §7(b)）**：本阶段 Track A 联调测试使用了第三方开源修改器 **`WorldSmith`**（原作者 `worldsmithh`，许可协议 **GPL-3.0-or-later**）的未修改发布二进制 `forge_core.dll` 作为外部黑盒验证样本；本仓库**零复制**其源码、字符串、签名或资产，亦**未提交**任何 `WorldSmith` 二进制/配置/日志文件入仓，且未构建任何运行时兼容层/转发层。

- **代码提交**：`dc9c0b8`（前置回滚 tag `pre-mods-phase3` = `657ca59`，分支 `features/mods-design`，严格未含 Phase 4 `.zip` 导入与 Scheme C-1a `data.rpf` 烘焙）
- **类别**：EXE 改写 / 原生平台服务 / 单测 / 架构台账 / 文档（**0 运行时桥、0 模拟转发、0 Darner/Forge 兼容层、0 自绘 UI、0 `data.rpf` 重打包**）
- **交付物与关键设计实现**：
  1. **Track A（P0）：严格 W^X 原生 10 节 PE 布局 + 内嵌着色器早启解压 + 原生 `ws_start`/`ws_stop` 加载**：
     - **`tools/pe_relinker/src/{in_image_arena.rs,main.rs,r68_p2_tail_patches.rs}`**：消除 `.gta6pc` 附加节与全部 RWX 节，按 W^X 分区将蹦床/补丁代码、合成 IAT、BSS 与只读表压缩安置进原始 PE 10 节的空闲间隙（`RX .text 18,181/18,971 B`、`RW IAT 2,864/2,864 B`、`RW BSS 664/2,048 B`、`RO .rdata 38,110/43,643 B`，`.pdata` 尾部紧凑裁剪 `233` 项），保持 **`NumberOfSections = 10`、`SizeOfImage = 0x0b06d000`（与原版 Xbox `1.0.2.1` 完全一致）、`RWX_count = 0`、RSDS GUID + Age=1 完整不变**；2 个内嵌 PC DXIL 着色器经离线 LZ77 压缩嵌入 `.rdata`，启动期由 `pc_platform.rs` 一次性解压至原有只读缓存（`Sh#1=22,548 B [11 chunks]`、`Sh#2=9,386 B [4 chunks]`）；受保护禁区表增至 **`1,667` 项（`13,336 B @ 0x688e110`）**；`pe_relinker` 2-pass 重链接逐字节一致（`doomsday.exe` `120,185,344 B`, `SHA-256 = 93F746CE6A354D5294106227B35D86710B0ED9F2B8CE7E822D0694ECA036121A`）。
     - **`runtime/platform/src/{pc_platform.rs,pc_mods.rs}` + `gta6_platform.def`**：原生识别并加载导出 `ws_start`/`ws_stop` 的独立原生 Mod（传入真实 `data_dir`、不伪造 Xbox/Darner 环境、不调用 `FreeLibrary`），完整纳入 `MOD 管理` 列表与即时热停用（`ws_stop()`）状态机；`r68_p2_tail_patches.rs` 将原自写 stub 改为严格 RX 代码 + RW BSS 分离并由 `f01_disturber_trail_30hz_gate_strict_wx_rx_code_rw_bss` 单测强约束。
  2. **Track B：手机主屏原生 `"Mod"` 图标与直达 `"MOD 管理"` 入口（方案 C-1b）**：
     - **`tools/pe_relinker/src/main.rs`（`+3` 5B 补丁 → `5B=1,431`，`4B=393`）**：将原只读探针升级为 3 处精准原生挂接：① `BindScriptClassToUI` (`0x044ccf63` -> `gta6_pc_phone_bind_script_class`, `0x059d4340`)；② `uiFocusedScriptEventBehavior::SendFocusEvent` (`0x0233a7bf` -> `gta6_pc_phone_evq_push_event` -> `fwuiScriptEventQueue::PushEvent 0x01b96760`)；③ `ScriptEventOp::Execute` (`0x022f8f90` -> `gta6_pc_phone_evq_push_script_event` -> `0x01b96760`)；默认关闭诊断开关 `GTA6_DIAG_PHONE_PROBE=1`（默认 0 日志）。
     - **`runtime/platform/src/{pc_phone_probe.rs,pc_kbm.rs,pc_settings_ui.rs,pc_mods.rs}`**：
       - 在 `BindScriptClassToUI` 捕获 `vm_idx`（`gs:[0x58]->[+0x1458]`），进入原版 `ScriptVmGcScope`（`0x00644b10/0x00644ef0` ↔ `0x00645130/0x00644920`），按移动 GC 安全的 32 位强句柄规则（`*(u32*)(ctr + 0x4c0)`，`0x0154100f..0x0154104c`）解析实时 `UiHomeScreenApp` 对象；
       - 通过 `ScriptVM::AllocObject (0x05369240)` + RAGE9 卡表写屏障（`0x0abce178/0x0abce1e8/0x0abce1f8`）分配原生 GC 托管的 `UiListItem` + `AppTile`，复用原版设置齿轮纹理（`_appTiledTextureId 0xb650aea9 = 0x6fc7906f07ce87ba`，零 `data.rpf` 重打包），写入 `_cellphoneAppId = 0x7F20_AA01`、`_isAppEnabled = 1`、`_notificationVisible = has_error_or_quarantined_for_ui()`（只读零写盘），幂等追加至 `_homeScreenDynamicAppList`（`10 -> 11`）并通知 `g_fwuiDataBinding (0x09e24da8)`（`0x003877d0 + 0x00787a70`）；
       - 在 `0x0233a7bf` 拦截 `CELLPHONE (0xc44a10d7)` 上 `0x7F20_AA01` 的 `ITEM_FOCUSED (0x984750e7)` / `ITEM_UNFOCUSED (0xda4d50f6)`，于主线程 `poll_on_game_thread` 解析实时 `UiHomeScreenApp` 更新 `_appHomeScreenFocusedAppLabel (0xd1ddb326)` / `_appNarrationLabel (0xc76b4d6f)` 为 `H_PHONE_MOD_APP_LABEL = 0x7F20_0002`（`"Mod"`）并置 `_showAppName (0xfc9c5015) = 1`，出 GC 域后经 `0x003877d0 + 0x00787a70` 脏路径刷新底栏显示 **`Mod`**；
       - 在 `0x022f8f90` 拦截聚焦 `"Mod"` 时的 `ITEM_SELECTED (0xb841988c)` + `LaunchFocusedApp (0xe15de0a1)`，将其原地改写为原版 `TEMP_EXIT_SCREEN (0xde4d21cb)` 交回 `0x01b96760` 使手机脚本干净收起 3D 手机道具，待 `!phone_open` 后调用 `LaunchUiAppByHash (0x023098a0)` 启动 `settings_menu (0x72417e17)` 并携带 `start_cat_hash = CAT_MODS_SETTING (0x7F20_0000)` 直达原生第 9 页签 **`MOD 管理`**；关闭设置页后平滑恢复 3D，再次打开手机幂等保持 11 格图标。
- **验证摘要（证据目录 `build/runs/20261226_mods_phase3/`，全经 `<gpu-queue>/queue.ps1 -Owner mods`、`WinSta0\gta6-bench HDESK+PEB`、RX 9070 每趟 PRE/POST `gpu_healthcheck 100` `0.02 ms PASS`）**：
  - **单测**：**`228 / 228 PASS`**（`gta6_platform 80/80` [0 警告] + `pe_relinker 36/36` + `gta6_native 112/112`）；`runtime/native/` 自 `pre-mods-phase3` **0 行改动**；
  - **架构守卫**：`bridge_guard.py --report` 与 `--check-inventory` 双 **`EXIT 0`**（`runtime/ 141,937` 行 [`minidump.rs=183, native=104,127, platform=37,627`]，桥标记 **`5`** [`DepthUavBlitter: 5`, **0 新增**]，虚拟盘符桥 `0`，Xbox 导出 `0`，`4B 393 / 5B 1431`，`R2=2`）；
  - **最终产物 Wave32 WARP 75 s Debug+GBV（常规 `p3_warp_w32_75s_final` [`WorldSmith + mod_hello`] 与安全模式 `p3_warp_w32_75s_safemode_final` [`GTA6_NO_MODS=1`]）**：双 `ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`、`DESC_UNALIGNED srv=0 uav=0`、`cold_compile=0`、`load_miss=0`、`plib=(released=1, rc_after=0)`、`D3DSCache +0.00M,+0f`；常规日志实证 `protected_rvas=1667`、`Unpacked in-image cooked PC embedded shaders`、`WorldSmith` + `mod_hello` 装载 `loaded=2 failed=0`、`[PHONE_PROBE]` 0 行；安全模式实证 `mods_state_created=False` 与 `[MODS] bypassed (GTA6_NO_MODS=1): 0 scan, 0 DLL loaded`；
  - **RX 9070 1440p 1:1 Track A E2E（`p3_worldsmith_e2e_v3`，搬运全 `0`，`d3d12_errors=0`，`cold_compile=0`，`load_miss=0`，`3/3` PNG `magenta=0`）**：未修改 `forge_core.dll` 自动识别原版 `1.0.2.1` 布局（`img_sz=0xb06d000`），`ws_forge.log` 实证 `settings: restored (11 toggles on)`、冲刺截图 `out_f25694_t34.2s.png` 耐力条满格 `100%` → 进入 `MOD 管理` 点击停用触发 `ws_stop()`（`core stopping`，`out_f27069_t53.2s.png` 就地切为 `[已关闭]`）→ 返回 3D 再次冲刺截图 `out_f27891_t65.2s.png` 耐力条可见消耗至 `~70%`；
  - **RX 9070 1440p 1:1 Track B E2E（`p3_phone_mod_app_e2e`，`WorldSmith + mod_hello`，搬运全 `0`，`d3d12_errors=0`，`cold_compile=0`，`load_miss=0`，`plib rc_after=0`，`5/5` PNG `magenta=0` 全目检通过）**：① `out_f24596_t34.1s.png` 手机主屏 11 格原生图标（第 2 行末位 `"Mod"` 齿轮清晰）；② `out_f24897_t38.4s.png` 聚焦第 11 格白色选中框且底栏清晰显示 **`Mod`**；③ `out_f25206_t43.1s.png` 确认后自动收起手机并直达原生设置第 9 页签 **`MOD 管理`**（完整列出 `WorldSmith` 与 `doomsday 示例 Mod` 均 `[已装载/已开启]`）；④ `out_f25462_t47.1s.png` 退出设置平滑回 3D 且手机已干净收进口袋、杰森正常前走；⑤ `out_f25708_t51.0s.png` 二次掏出手机幂等保持精确 11 格无重复项。
- **诚实未实测边界**：见 [`OPEN_ISSUES.md`](OPEN_ISSUES.md)（隐藏隔离桌面 `WinSta0\gta6-bench` 下 `WorldSmith` `Insert`/`F11` 热键浮层无法接收跨桌面输入/合成，已通过 `settings.txt` 自动恢复 + 实机冲刺耐力前后对照与 `ws_stop()` 停用证明其原生生效；手机图标复用原版设置齿轮纹理，专属图标烘焙 / C-1a 手机内子页与 Phase 4 `.zip` 导入留待后续；按第 4 步 RX 9070 范围边界未重跑 30 s 稳态非回归路线，且未测 RTX 4060 Ti Wave32）。

---

### Phase 3-fix（第 5 步）：修复 10 节 PE `.reloc` 乱序禁用 ASLR 与键盘输入绕过 `WH_KEYBOARD_LL`（WorldSmith 实机全功能可用）

> **开源致谢与许可声明（GPL-3.0 §7(b)）**：本轮诊断与实机验证使用第三方开源修改器 **`WorldSmith`**（原作者 `worldsmithh`，许可协议 **GPL-3.0-or-later**）的未修改发布二进制 `forge_core.dll` 作为外部黑盒验证样本；本仓库**零复制**其源码、字符串、签名或资产，亦**未提交**任何 `WorldSmith` 二进制/配置/日志文件入仓，未修改 `forge_core.dll` 任何字节，未构建任何 Forge/Darner 兼容层或合成输入。

- **代码提交**：`bd04579`（前置回滚 tag `pre-mods-phase3-fix` = `656807f`，分支 `features/mods-design`，未合入 `master`/未发版）
- **类别**：EXE 改写 / 原生平台服务 / 原生后端 / 单测 / 架构台账 / 文档（**0 运行时桥、0 模拟转发、0 Forge/Darner 兼容层、0 合成输入**）
- **定位的两项真实根因（附修前实机证据）**：
  1. **根因 #1（P0，导致全部 100+ RAGE 脚本原生功能与钱包上限解除全部失效）——10 节 PE `.reloc` 页块乱序静默禁用 Windows ASLR**：
     - Phase 3（`dc9c0b8`）将 Agility SDK 导出表移入 `.retplne`（页 `0x0af3c000`）时，`tools/pe_relinker/src/agility_exports.rs` 直接把 12 B `.reloc` 块追加在原末尾 `.tls` 块（`0x0af3e000`）之后，破坏了 `DataDirectory[5]` 的升序页序（`0x0af3c000 < 0x0af3e000`）；
     - 经 `NtCreateSection(SEC_IMAGE)` + `NtMapViewOfSection` 及 RX 9070 实机只读探针（`build/runs/20261227_mods_p3_fix/diag_live_probe/probe_out.txt`）双重实证：Windows 内核静默降级禁用 ASLR + `HIGH_ENTROPY_VA`，把 `doomsday.exe` 钉死在首选基址 **`0x0000000140000000`**；启动后 `[0x100000000..0x140000000)` 低位 1 GiB 被常规底向上堆分配占满（`nonfree=316`，**`0` 个 64 KiB 对齐空闲槽**）；
     - 所有依赖 `doomsday.exe` 下方 1000 MiB（`0x3e800000`）rel32 低位蹦床的原生修改器钩子全部静默失败：修前实机 **`vmhook1_ok = 0x0`、`vmhook2_ok = 0x0`、`vmhook3_addr = 0x0`、`vmhook4_addr = 0x0`**，`exe+0x051f20f0` 未改写（原字节 `4157415641545657...`），`ws_forge.log` 连续 43 次报 `wallet: cash entry not found, cap left alone`，100+ 依赖脚本线程与 `vmhook2_ok` 的功能（刷车/传送/武器/通缉/天气/钱袋等）全部退化报错 `"script thread not ready"`；
     - 仅交换这两个 12 B `.reloc` 块并逐一审计全部 `598,283` 条 `DIR64` 重定位（与 Phase 3 全部代码腔碰撞数 `0`），内核立即恢复高位 ASLR（`0x7ff7...`）。
  2. **根因 #2（P1，导致交互式浮层菜单打开时按键穿透控制游戏）——Raw Input 键盘绕过 `WH_KEYBOARD_LL`**：
     - `runtime/platform/src/pc_kbm.rs` 原注册了 `HID_USAGE_GENERIC_KEYBOARD` Raw Input（`WM_INPUT`），在 Windows 上 Raw Input 会绕过返回 `1` 吞键的标准 `SetWindowsHookExW(WH_KEYBOARD_LL)` 钩子；
     - 任意原生进程内浮层菜单（含 WorldSmith `worldsmith_menu`）打开并拦截方向键/`Enter`/`Backspace`/`Esc`/搜索字母键时，GTA VI 仍同步收到 `WM_INPUT` 按键并打开手机、弹出暂停菜单或移动人物。
- **纯原生零桥修复方案（`bd04579`）**：
  1. **`tools/pe_relinker/src/agility_exports.rs`**：重写 `DataDirectory[5]`（`.reloc`）插入与合并逻辑，无论原位空隙还是后备重写路径均严格按 `VirtualAddress` 页升序插入/合并并加单调递增断言；新增 2 项回归单测（`inserts_reloc_block_in_strict_ascending_page_order_for_aslr`、`merges_reloc_entry_into_existing_page_block_without_duplicate_pages`）；
  2. **`runtime/native/src/present.rs` + `runtime/platform/src/pc_kbm.rs`**：Raw Input 改为仅注册鼠标（`HID_USAGE_GENERIC_MOUSE` + `RIDEV_DEVNOTIFY`），键盘改为消费标准 Win32 `WM_KEYDOWN`/`WM_KEYUP`/`WM_SYSKEYDOWN`/`WM_SYSKEYUP` 的硬件 PS/2 Set 1 扫描码与 `E0` 位（完整保留中文 IME `VK_PROCESSKEY` 扫描码识别、长按自动重复去重、双 Shift 状态同步及 `Alt+Enter`/`Alt+F4`/`LAlt` 不误触 `SC_KEYMENU`），零浮层特判即可原生遵循所有 Win32 `WH_KEYBOARD_LL` 钩子；新增回归单测 `test_wnd_key_message_decodes_scancodes_e0_syskey_ime_and_repeat`，同步 `docs/native/bridge_inventory_items.md` 7 处行号。
- **验证摘要（证据目录 `build/runs/20261227_mods_p3_fix/`，全经 `<gpu-queue>/queue.ps1 -Owner mods`、`WinSta0\gta6-bench HDESK+PEB`、RX 9070 每趟 PRE/POST `gpu_healthcheck 100` `0.02 ms PASS`）**：
  - **单测**：**`231 / 231 PASS`**（`gta6_native 112/112` + `gta6_platform 81/81` [+1, 0 警告] + `pe_relinker 38/38` [+2]）；
  - **2-pass 确定性与内核 ASLR 验证**：`pe_relinker` 2-pass 逐字节一致（`doomsday.exe` `120,185,344 B`, `SHA-256 = 8B80C239E0A55D2B4CD1B3FEF8BEFE9EFB73DE8FD6B1F86E3EC3B6F3B085649D`, `NumberOfSections=10, SizeOfImage=0x0b06d000, RWX=0`）；`NtCreateSection(SEC_IMAGE)` 实证 `MapBase = 0x00007ff7dd4a0000`；
  - **架构守卫**：`bridge_guard.py --report` & `--check-inventory` 双 **`EXIT 0`**（`runtime/ 142,079` 行 [`minidump.rs=183, native=104,147, platform=37,749`]，桥标记 **`5`** [`DepthUavBlitter: 5`, **0 新增**]，虚拟盘符桥 `0`，Xbox 导出 `0`，`4B 393 / 5B 1431`，`R2=2`）；
  - **Wave32 WARP 75 s Debug+GBV（`warp_w32_75s_aslr_ws`，含 WorldSmith）**：`ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`、`DESC_UNALIGNED srv=0 uav=0`、`cold_compile=0`、`load_miss=0`、`plib=(released=1, rc_after=0)`、`D3DSCache +0.00M,+0f`、`[KBM] Raw Input registered ... (mouse RIDEV_DEVNOTIFY + Win32 WM_KEY* keyboard)`、`[MODS] loaded 'WorldSmith' via native ws_start/ws_stop (2 ms)`；
  - **RX 9070 1440p 1:1 修前 vs 修后全闭环对照（`diag_live_probe` vs `rx9070_ws_after_fix` + `rx9070_ws_hotrestart`，搬运全 `0`，`d3d12_errors=0`，`cold_compile=0`，`load_miss=0`，`plib rc_after=0`，`7/7` PNG `magenta=0`）**：
    - 修后 `doomsday.exe = 0x7ff7dd4a0000 (ASLR_HIGH=True)`，`[exe-1000 MiB..exe]` 空闲内存 **`1000.0 MiB` / `15,998` 个 64 KiB 槽位**（修前为 `0` 槽）；
    - `rx9070_ws_hotrestart` 完整记录三态热切换闭环与 `ws_forge.log` 原声输出：
      - **T1 激活态**：`vmhook1_ok = 1`（`exe+0x051f20f0 = e90bdfdffa909090`）、`vmhook2_ok = 1`（`exe+0x04504480 = e97bbbadfb9090`）、`menu_hwnd = 0x40c06a2`、`esp_hwnd = 0x4400b1e`、`wallet: cap lifted at 0x5196501e0`；
      - **T2 `MOD 管理` 点击关闭（`ws_stop`）**：`vmhook1_ok = 0`、`vmhook2_ok = 0`、`menu_hwnd = 0`、`esp_hwnd = 0`、`exe+0x051f20f0` 与 `0x04504480` 100% 还原原版序言（`4157415641545657` / `5657534883ec30`）、`wallet: cap restored (ok)`；
      - **T3 `MOD 管理` 点击开启（同会话热重启 `ws_start`）**：`ws_forge.log` 原声打印 **`game build 1.0.2.1 at 0x7ff7dd4a0000`**、**`gamethread: installed`**、**`scriptthread: 6820 commands bound, hook true`**、**`settings: restored (11 toggles on)`**、**`wallet: cap lifted at 0x5196501e0`**，`vmhook1_ok = 1`、`vmhook2_ok = 1`、`menu_hwnd = 0x40d06a2`、`esp_hwnd = 0x4420b1e`，退回 3D 流畅运行并 `ExitCode = 0`。
- **用户可见桌面一步手测指南（因 `AGENTS.md §6.8` 禁止自动化在 `Default` 桌面起窗）**：
  1. **确认启动目录（重要）**：Mod 系统位于独立 worktree **`<worktree-repo>\`**（`<local-workspace>/Play_User.bat` 启动的是不含 Mod 系统的 `master` 目录 `<repo>`）；
  2. **放置 WorldSmith**：将未修改的 `forge_core.dll`（及同目录 `settings.txt` 等可选配置）放到 **`<worktree-repo>\Mods\WorldSmith\forge\`**（亦支持 `Mods\forge\` 或 `Mods\WorldSmith\mods\forge\`，无需自写 `mod.json`）；
  3. **直接双击启动**：运行 **`<worktree-repo>\Play_GTA6.bat`** 进入 3D 世界；
  4. **按键与预期现象**：按 **`Insert`** 呼出左上角 WorldSmith 浮层菜单（用方向键/小键盘移动、`Enter`/右箭头执行、`Tab` 搜索期间游戏手机/暂停/人物均不应再被穿透触发；快捷热键 `F5` 传送到标点、`F7` 补弹药、`F8` 清通缉、`F10` 指令提示、`F11` 复制/生成附近道具），也可掏出手机点 **`Mod`** 图标或暂停菜单 `设置 -> MOD 管理` 热关闭/热重启；
  5. **排障日志位点**：`<worktree-repo>\build\doomsday.log`（确认 `[MODS] loaded 'WorldSmith'` 与 `[KBM] Raw Input registered ... (mouse RIDEV_DEVNOTIFY + Win32 WM_KEY* keyboard)`）及 `<worktree-repo>\Mods\WorldSmith\forge\forge.log`（在 WorldSmith 设置内开启日志后可核对 `gamethread: installed` 与 `scriptthread: 6820 commands bound, hook true`）。
