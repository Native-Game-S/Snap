# 游戏内字体热修与多语言安全门禁（非中文 Windows 设置页/HUD 方块修复）

- **问题来源**：0.1.1 英文 Windows 玩家反馈（Discord，VenoM）——进入 SETTINGS（DISPLAY / GRAPHICS 等）后，大量标签、分组标题、说明与底部按键提示显示为豆腐块（`▯▯▯▯`），仅 `< AMD FSR 3.1 (3.1.0) >`、`100%`、`0`、`3 / 28` 等 ASCII 英文/数字正常。
- **分支与基线**：独立 worktree `<worktree>/`，分支 `fix/ingame-font-latin`，基线 `master` `230c6f4`（已先打 tag `pre-font-hotfix`）。
- **分类**：平台服务 / UI / 文档（零新增 EXE 补丁、零 `data.rpf` 重打包、零运行时翻译桥）。

---

## 1. 根因与字形渲染路径（反汇编 + RPF9 实证）

游戏内由 PC 运行时注入的可见文本共走 **两条独立渲染路径**，均存在非简体中文 Windows 下变方块（tofu）的缺陷：

### 路径 A（主因）：RAGE 原生 Scaleform / `fwui` 设置页（`CText::Get`）
- **涉及模块**：`pc_gfx_settings_ui.rs`（336 处生产中文）、`pc_settings_ui.rs`（144 处）、`pc_kbm_config.rs`（97 处）、`pc_mods.rs`（52 处）、`present.rs`（显示器名 2 处）。
- **不走 Windows 系统字体**：Scaleform 文本**完全不调用** Win32 GDI/DirectWrite 系统字体，而是从 `data.rpf:510:e0..e5` 预烘焙的 6 份互斥 SWF `DefineFont3`（Tag 75）矢量字库中按语言择一加载：
  1. 启动期 `game_scarlett_master.exe` **`0x02217550`** 调用 `api-ms-win-core-localization-l1-2-0.dll!GetUserDefaultLocaleName`（`IAT 0x06793a90`）与 `LocaleNameToLCID`（`IAT 0x06793a98`），将区域映射为 RAGE 语言 JOAAT 哈希缓存至 **`[0x071b8c74]`**（游戏内切换语言写入 **`[0x071b8c70]`** via `0x02217630`，缺省回退 `joaat("en") = 0x08659ed8` via `0x0195fac0`）。
  2. Scaleform 字库加载器 **`0x05a7e7b0`** 调 **`0x05a7e800(lang_hash)`**（经 `0x074464c0` / `0x07453de8+0x68` -> `0x05a7ea10` 查 `platform:/data/language_sheets.zmt` 哈希表 `0x07453e08`）拼出 **`gfxfontlib_%s%s`**（空时回退 `"efigs"`）。
  3. 离线解析原版 `data.rpf:510` 全部 6 份 `gfxfontlib_*` SWF `DefineFont3` 码表结果如下：

| `data.rpf:510` | 字库名称 | 大小 | CJK 汉字数 (`4E00-9FFF`) | ASCII-95 (`0x20-0x7E`) | 简体设置样本 (44 字) | 缺失简体字 |
|---|---|---:|---:|---:|---:|---|
| `e2` | `gfxfontlib_efigs`（EN/FR/DE/IT/ES/PT-BR/RU/PL） | 926 KB | **0** | **95/95** | **0/44** | **全部 44 字** |
| `e5` | `gfxfontlib_korean`（ko-KR） | 1.87 MB | **0** | **95/95** | **0/44** | **全部 44 字** |
| `e0` / `e1` | `gfxfontlib_jefigs` / `japanese`（ja-JP） | 5.38 MB | 3,257 | **95/95**（`noto_sans_jp` 缺 `` ` ``） | **23/44** | 21 字 (`显质设键盘标开启关闭帧辨锯齿阴纹应复认绑隐`) |
| `e3` | `gfxfontlib_chinese_traditional`（zh-TW/zh-HK） | 5.39 MB | 5,205（`noto_sans_tc` / `taipei_sans_tc`） | **95/95** | **23/44** | 21 字 (`显画质设键盘标开启关闭帧锯齿阴纹应复认绑隐`) |
| `e4` | `gfxfontlib_chinese_simplified`（zh-CN/zh-SG） | 6.61 MB | 5,918（`noto_sans_sc_regular/bold`） | **95/95** | **44/44** | 0（全库生产文案审计 `miss=''`） |

- **故障机制**：
  - 在英文（或法/德/西/俄/波/韩/日/甚至繁体中文）Windows 上，RAGE 按系统区域加载英文/对应语言原生文本及 `gfxfontlib_efigs`（0 个汉字字形），但 `pc_gfx_settings_ui.rs` / `pc_settings_ui.rs` / `pc_kbm_config.rs` / `pc_mods.rs` / `present.rs` 在 `CText::Get`（`0x7F00_0001..=0x7F2F_FFFF`）中**忽略游戏当前语言与字库，无条件返回硬编码简体中文**。
  - Scaleform 查不到汉字字形便全部绘制为豆腐块；而同字符串中的 ASCII 英文与数字（如 `AMD FSR 3.1 (3.1.0)`、`100%`、`3 / 28`）命中 `e2` 字形故显示正常。与 VenoM 截图现象 100% 吻合。

### 路径 B（次因）：自绘 D3D12 右侧按键提示 HUD（`keybind_hud.rs` + `pc_keybind_hud.rs`）与加载标题（`safety.rs`）
- `pc_keybind_hud.rs`（79 处生产中文）与 `keybind_hud.rs:1120`（`"隐藏提示"`）硬编码中文，且 `keybind_hud.rs:527-531` 硬编码 Win32 GDI `CreateFontW("Microsoft YaHei UI", ...)`。
- 在未安装可选功能「简体中文补充字体（`msyh.ttc`）」的英文/欧洲 Windows 10/11 上，`Microsoft YaHei UI` 不存在，GDI 静默映射到无 CJK 字形的西文字体，导致右侧按键提示 HUD 同样出现方块；`safety.rs:2318` 窗口标题也硬编码中文。

---

## 2. 复现方法

1. **真实非中文 Windows 环境复现（无需改系统 UI 语言包）**：
   - 备份当前区域格式后，在 PowerShell 执行 `Set-Culture en-US`（修改 `HKCU\Control Panel\International\LocaleName`，`GetUserDefaultLocaleName` 立即返回 `"en-US"`），启动游戏；RAGE 原生菜单切为英文并加载 `data.rpf:510:e2`（`gfxfontlib_efigs`）。测试结束后 `Set-Culture zh-CN` 还原。
   - **修复前**：进入 SETTINGS -> DISPLAY / GRAPHICS / CONTROLS / MODS，所有 PC 注入中文标签呈豆腐块，仅 ASCII 数值/FSR 版本号正常。
   - **修复后**：所有 PC 注入标签、选项、说明、底部按键提示、显示器名及按键提示 HUD 自动切换为纯 ASCII 英文，零方块且与游戏原生英文菜单一致。
2. **中文测试机快速模拟英文 UI（零系统改动）**：
   - 设置环境变量 `GTA6_UI_LANG=en` 启动游戏：所有 PC 设置页、Mod 页、显示器名、按键 HUD 与编译标题直接切换为英文，可快速回归英文文案与排版宽度。

---

## 3. 原生修复方案

1. **单一语言真源与 Scaleform 字库安全门禁（新增 `runtime/platform/src/pc_i18n.rs`）**：
   - 验证宿主 PE `SizeOfImage >= 0x0800_0000` 后，读取 RAGE 活跃语言 `[0x071b8c70]`（覆盖）/ `[0x071b8c74]`（系统），在 `[0x074464c0] != NULL && [0x07453e00] != 0` 时调用 `0x05a7e800(lang_hash)` 直接获取 Scaleform 实际加载的字库名；初始化前安全回退至 Win32 `GetUserDefaultLocaleName`。
   - **Scaleform 字库安全门禁**：仅当 `gfxfontlib` 后缀为 `"chinese_simplified"` 时向 Scaleform 输出简体中文；其余 12 种语言（含 `efigs`、`chinese_traditional`、`japanese`、`korean`）**强制输出纯可打印 ASCII 英文**（无 `<`/`>`/`` ` ``，100% 覆盖 `data.rpf:510:e0..e5` 全部 6 份字库），即便设置了 `GTA6_UI_LANG=zh` 也不会向 EFIGS 字库吐出汉字造成方块。
   - `CString` 指针缓存键由 `u32` 升级为 `((lang as u64) << 32) | (hash as u64)`：游戏内热切语言即时生效，且旧指针永不悬垂。
   - 经 `gta6_platform.def` 导出 `gta6_pc_ui_active_lang`、`gta6_pc_ui_overlay_lang`、`gta6_pc_ui_set_hud_cjk_font_ok` 供 `doomsday_native.dll` 统一查询。
2. **全量游戏内 PC UI 双语化（简体中文 + 纯 ASCII 英文）**：
   - `pc_gfx_settings_ui.rs`：Display / Graphics 两页全部 95+ 控件标题、17 项分组头、所有步进选项、动作按钮、显存条、FSR/FG 标签与不可用原因、15 秒倒计时与状态反馈全部双语化；`localize_monitor_name` 确保 DXGI 显示器名在英文模式下永不残留汉字。
   - `pc_settings_ui.rs` & `pc_kbm_config.rs`：Controls（键鼠设置、全部改键分类/动作/未绑定/捕获提示/底部按键提示）与 Mod 管理页全部双语化。
   - `pc_mods.rs`：全部 52 处用户可见操作回报与缺省字段双语化。
   - `pc_keybind_hud.rs`、`present.rs`、`safety.rs`：全部 9 种玩法模式 HUD 文案（含 `"WHEEL"`/`"滚轮"`、`"Hide Hints"`/`"隐藏提示"`）、显示器名及着色器编译窗口标题双语化。
3. **Keybind HUD GDI 字形覆盖校验与私载字体回退（`runtime/native/src/keybind_hud.rs`）**：
   - 支持进程私有加载随包可再分发 SIL OFL 字体（`AddFontResourceExW(..., FR_PRIVATE, NULL)`，扫描 `GTA6_HUD_FONT_PATH` / `fonts/NotoSansSC-UI.ttf` / `assets/fonts/NotoSansSC-UI.ttf`，零系统修改、退出自动卸载）。
   - 分离西文与 CJK 显式回退链（西文：`Segoe UI -> Arial -> Tahoma -> MS Shell Dlg 2`；CJK：`Noto Sans SC -> Source Han Sans SC -> Microsoft YaHei UI -> Microsoft YaHei -> DengXian -> SimHei -> SimSun -> Yu Gothic UI -> Malgun Gothic`），通过 Win32 **`GetGlyphIndicesW(..., GGI_MARK_NONEXISTING_GLYPHS)`** 逐字实测字形覆盖（拒收 `0xFFFF` 缺字）。
   - **零方块兜底**：若目标 Windows 未装任何 CJK 系统字体且未放置私载字体包，通过 `gta6_pc_ui_set_hud_cjk_font_ok(0)` 自动通知平台侧将 HUD 切回英文（100% 由 `Segoe UI` 覆盖），绝不绘制豆腐块；同时将透明 HUD 画布逻辑宽由 `286` 扩至 `316`，避免较长英文标签裁切。

---

## 4. 离线验证结果（全静态，未触碰真卡与游戏启动）

- `cargo test -p gta6_platform --lib -j 4`：**128 / 128 通过**（含新增 BCP-47 区域判定、Scaleform 字库安全门禁、HUD 零方块字库守卫、Display/Graphics 全量 95+ 控件纯 ASCII 英文遍历、Controls/Mods 全量英文纯 ASCII 校验、9 模式 HUD 英文纯 ASCII 与缓冲区不截断校验、语言热切 `CString` 缓存不悬垂测试）。
- `cargo test -p gta6_native --lib -j 4`：**158 / 158 通过**（含新增 `GetGlyphIndicesW` 正/负字形覆盖实测——确认 `Segoe UI` 覆盖 ASCII 且准确检出 CJK 缺字、1080p/1440p/4K 英文 HUD 光栅化无裁切验证）。
- 离线 `data.rpf:510:e4` 码表审计：全部修改文件的中文生产文案在 `noto_sans_sc_regular` 与 `noto_sans_sc_bold` 中均为 **0 缺字**。
- `cargo build --release -p gta6_platform -p gta6_native -j 4`：零新增告警编译通过，确认导出 `gta6_pc_ui_active_lang` / `gta6_pc_ui_overlay_lang` / `gta6_pc_ui_set_hud_cjk_font_ok`。

---

## 5. 真卡隐藏桌面 2 趟验证结果（已实机通过）

两趟验证均经 `<gpu-queue>/queue.ps1 -Run -Owner font` 排队，在隐藏隔离桌面 `WinSta0\gta6-bench`（`verified=HDESK+PEB`）执行，且每趟均通过 PRE/POST `gpu_healthcheck 100`（`AMD Radeon RX 9070`，`submit_wait = 0.02–0.04 ms`），隔离加载本分支编译的 `doomsday_platform.dll` + `doomsday_native.dll`（未修改主树 `<repo>/`），测试结束后自动恢复系统文化为 `zh-CN`（子进程 Win32 `GetUserDefaultLocaleName = 'zh-CN'` 校验通过）：

1. **第 1 趟（真实 `en-US` + `gfxfontlib_efigs`）**：
   - 环境：`Set-Culture en-US`（子进程 `GetUserDefaultLocaleName = 'en-US'`），清除临时存档副本中 `SettingsProfileSettings` 的中文覆盖字段 `0xb45136c5 -> 0x00000000`（不触碰原存档），使 RAGE 原生加载 `data.rpf:510:e2`（`gfxfontlib_efigs`）。
   - 关键日志：
     - `[UI_I18N] Scaleform language resolved: ui_lang=En rage_font_lib="efigs" os_locale="en-US" env_override=None`
     - `KEYBIND_HUD: verified GDI faces latin='Segoe UI' cjk=Some("Noto Sans SC") cjk_verified=true`
     - `d3d12_errors=0`，`fg_disk_hit=0`，`fg_cold_ok=0`，`cold_compile=0`，`SETTLE_AUTO_EXIT` 正常退出（`ExitCode=0`）。
     - 窗口标题观测为 `doomsday`（因预热命中 `fg_fresh_pso=0` 未触发慢编着色器告警；`safety.rs` 编译标题共用已实机校验为 `En` 的 `gta6_pc_ui_overlay_lang` 接口）。
   - 视觉逐帧复核（均位于 `build/runs/font_verify/en_us/captures/`）：
     - 3D + 右侧按键 HUD（`out_f29078_t25.2s.png`）：全部 12 行英文按键提示清晰无裁切、0 方块。
     - SETTINGS -> CONTROL SCHEME（`out_f29722_t32.0s.png`）：全部标签、选项、右侧描述与底部提示均为纯英文，0 方块、0 裁切/重叠。
     - SETTINGS -> DISPLAY（`out_f29955_t36.2s.png`）：含 `Display 1 (2560x1440)`、显存条、全部选项与右侧描述，0 方块、0 裁切/重叠。
     - SETTINGS -> GRAPHICS（`out_f30177_t39.7s.png`）：含分组头、滑块、FSR 4.1.2 识别说明与右侧描述，0 方块、0 裁切/重叠。
     - SETTINGS -> MODS（`out_f30642_t47.0s.png`）：含快捷操作、已发现 Mod（`WorldSmith v1.0.0 (Third-Party Native Mod) [Not Loaded]`）、操作列表与右侧描述，0 方块、0 裁切/重叠。
2. **第 2 趟（默认简体中文 `zh-CN` 回归）**：
   - 环境：默认 `zh-CN` 与完整基线存档。
   - 关键日志：
     - `[UI_I18N] Scaleform language resolved: ui_lang=ZhHans rage_font_lib="chinese_simplified" os_locale="zh-CN" env_override=None`
     - `d3d12_errors=0`，`fg_disk_hit=0`，`fg_cold_ok=0`，`cold_compile=0`，`ExitCode=0`。
   - 视觉逐帧复核（均位于 `build/runs/font_verify/zh_cn/captures/`）：3D + 右侧按键 HUD（`out_f27198_t25.7s.png`）、控制方案（`out_f27844_t32.5s.png`）、显示（`out_f28093_t36.7s.png`）、画质（`out_f28319_t40.2s.png`）、MOD 管理（`out_f28791_t47.5s.png`）与 `0.1.1` 逐项一致，无英文串漏出、无布局变化、0 方块。
   - 额外验证：当 `SettingsProfileSettings` 内显式保存中文覆盖 `0xb45136c5` 而系统文化为 `en-US` 时，字库安全门禁准确识别 `rage_font_lib="chinese_simplified"` 并保持中文 UI 与游戏原生菜单一致，不出现中英混排。

---

## 6. 灰度 / 热更发布建议

- **最小增量热更（无需重下整包、无需重跑 Step 1–8）**：
  - 本次改动**不触碰 `pe_relinker.exe`、`rpf9_cooker.exe`、`bink_cooker.exe`、`shader_compiler.exe`、`data.rpf` 与 PSO 缓存**。
  - 查阅 `tools/installer/Program.cs:4045-4073` 与 `scripts/package_playtest.ps1:112-114`：增量更新仅需替换 **`assets/doomsday_platform.dll`（~2.6 MB）+ `assets/doomsday_native.dll`（~5.9 MB）**（压缩后约 3–4 MB），不会使任何已完成的 Step 1–8 检查点失效，老玩家秒级热更即生效。
  - 若希望英文 Windows 上强开中文 HUD（`GTA6_UI_LANG=zh`）也能在无微软雅黑的系统显示汉字，后续可额外随增量包下发单个 SIL OFL 子集化字体 `assets/fonts/NotoSansSC-UI.ttf`（仅需涵盖 HUD 117 个常用汉字，体积约 40–60 KB），`keybind_hud.rs` 已内置 `FR_PRIVATE` 自动探测加载支持，无需改代码。
