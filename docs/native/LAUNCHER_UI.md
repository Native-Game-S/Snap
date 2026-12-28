# `doomsday` 启动器 UI 架构与方向 H（终末日食）实现说明

> 本文档对应分支 `feat/launcher-beautify-h`（基于 `b831602`），记录 `doomsday启动器.exe` 方向 H（终末日食 / Doomsday Eclipse）纯界面重制的技术路线、控件映射、动效节能机制、验证结果与合并影响面。

## 1. 技术路线选择：`.NET Framework 4.8 WPF` 单文件自包含

在保持零后端回归、单 EXE 分发与自动更新白名单不变的前提下，对三种候选技术路线进行了对比：

| 候选路线 | 分发形态 | 运行时与更新包影响 | 视觉与动效能力 | 决策 |
| :--- | :--- | :--- | :--- | :--- |
| **`.NET Framework 4.8 WPF`（选用）** | 单文件 `doomsday启动器.exe`（246,784 B / 241 KB） | **0 新增文件**；复用 Windows 11 系统自带 `PresentationFramework.dll` / `PresentationCore.dll` / `WindowsBase.dll` / `System.Xaml.dll`；`ExtractAndValidatePackageStatic` 15 文件白名单与 `publish_update.ps1` 零改动 | 原生 DirectX/MIL 矢量化渐变、圆角、阴影、`BlurEffect` 景深模糊、DirectWrite 中文排版、`KeySpline` 重阻尼曲线、自定义暗黑模板（无 Win32 白色控件残留） | **采用** |
| WebView2 (`Microsoft.Web.WebView2`) | 需随包附带 `WebView2Loader.dll` 与托管 SDK DLL，运行期拉起 `msedgewebview2.exe` 子进程 | 破坏单 EXE 形态，需扩大自更新白名单并处理多进程 NTFS 文件锁与隔离桌面初始化稳定性 | 完整 CSS `backdrop-filter` | 放弃（分发与更新复杂度收益不匹配） |
| WinForms + 纯 GDI+ 自绘 | 单文件 EXE | 零新增文件 | 高 DPI 字体抗锯齿、矢量曲线圆环、复杂暗黑下拉框与重阻尼动画维护成本高 | 放弃 |

### 编译与可复现性
- 编译器：`C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe`（C# 5.0 语法，`/warnaserror+ /target:winexe /platform:x64 /optimize+ /debug- /utf8output`）。
- 源文件：`tools/installer/Program.cs` + `tools/installer/LauncherDirectionH.cs`（`partial class LauncherForm : System.Windows.Window`）+ `scripts/portable/NvProfile.cs`。
- 文件夹选择器仅在点击「浏览…」时按需调用 `System.Windows.Forms.FolderBrowserDialog`（经 `WindowInteropHelper` 绑定 WPF 所有者句柄），窗口本体零 WinForms 界面元素。
- 确定性构建：经 `scripts/package_playtest.ps1` 的 `Normalize-ManagedPe` 归一化 PE `TimeDateStamp` 与 CLR MVID 后，间隔双遍独立编译产物 **246,784 字节逐字节完全一致**（实测双遍 SHA-256 均为 `8B7F2B4870696530074944B4A090C96AE926C6D70B43AC191F064A4C34F74E17`，`BYTE_IDENTICAL=True`），零本机路径/用户名泄漏。

## 2. 方向 H（终末日食）视觉架构与全控件无损映射

- **固定画布**：`960×580` 逻辑像素无边框圆角窗口（Win11 `DwmSetWindowAttribute` `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND` + 顶部拖拽区），**所有状态与标签页切换绝不跳变窗口高度**。
- **克制色板**：深空黑曜石底色 `#040706` + 毁灭绿日冕 `#0B3D2C` / `#148C5E` / `#2CE69B` + 拉丝冷钛白字标 `#EDF3F0`；告警/错误仅用克制琥珀 `#F5B014` 与警示红 `#F87171`。
- **零外部旧名泄漏**：外部可见标题严格为 `doomsday — 安装与启动器 (<rev>)`，UI 文本审计断言确认零 `GTA` / `Rockstar` / `doomsdy` 字符串；内部环境变量（`GTA6_DISPLAY_MODE`、`GTA6_MOUSE_SENS`、`GTA6_UPDATE_FEED` 等）与 `%LocalAppData%\doomsday` 一次性旧目录迁移逻辑 100% 保留。

### 原有功能与新界面一一映射表

| 原 WinForms 控件/功能 | 方向 H 归属视图 | 新控件与交互说明 |
| :--- | :--- | :--- |
| 窗口标题 / 最小化 / 关闭 | 顶部悬浮栏 | 钛金属 `D` 徽章 + `doomsday — 安装与启动器 (<rev>)` + 拖拽移动 + 圆形最小化/关闭按钮 |
| 顶部导航切换 | 顶部居中胶囊 | iOS 磨砂三段胶囊：`启动` / `配置与硬件` / `日志`（`Esc` 返回主舞台或关闭弹窗） |
| 游戏本体目录 / 浏览 / 状态 | `配置与硬件` 左列 `01` | `_txtSource` + `_btnBrowse` + `_lblSourceStatus`（保留 88 项 1.0.2.1 预检与重叠拦截） |
| 游戏转译目录 / 浏览 / 状态 | `配置与硬件` 左列 `01` | `_txtOutput` + `_btnBrowseOutput` + `_lblOutputStatus` + 盘型徽章（NVMe/SSD/HDD/重叠） |
| 显卡 / CPU / 内存 / 磁盘 4 项检测 | `启动` 单行遥测条 + `配置与硬件` 右列 `03` | 主舞台以可点击单行状态胶囊展示摘要；配置舱以 4 行细线列表呈现完整检测信息与徽章 |
| 游戏分辨率 7 项下拉 + 自定义输入/应用 + 提示 | `配置与硬件` 左列 `02` | 自定义暗黑模板 `_cmbDisplayMode`（7 项不变）+ 圆角 `_txtCustomRes` + `_btnApplyCustomRes` + `_lblDisplayHint` |
| 原生键鼠灵敏度 + 反转 Y 轴 | `配置与硬件` 左列 `02` | 翡翠色滑块 `_sldMouseSens` 与圆角数值框 `_txtMouseSens` 双向同步（`[0.01, 1.00]`）+ iOS 开关 `_chkInvertY` |
| 自动更新开关 / 状态 / 检查 / 重启更新 | `配置与硬件` 左列底栏 + 顶部更新胶囊 | `_chkAutoUpdate`（iOS 开关）+ `_lblUpdateStatus` + `_btnCheckUpdate` + `_btnApplyUpdate`；顶部 `_btnTopUpdatePill` 实时同步并在更新就绪时高亮 `↻ 重启更新 <ver>` |
| 进度条 / 阶段状态 / 耗时与剩余 | `启动` 中央日食环 + 底部黑曜石操作坞 | 转译时中央切换大号百分比与 DAG 状态，日食外缘绘制动态弧形进度环；底坞常驻 8 段发丝进度条（`01 校验`~`08 PSO`）与实时耗时/ETA |
| 展开日志 / 实时日志 / 导出日志 | `启动` 3 行内嵌日志 + `日志` 全页 | 转译中自动显示 3 行语法着色内嵌日志（不涨高窗口）；`展开日志 ▼` 切入 `日志` 全页（支持完整/精简折叠切换与 `导出日志`） |
| 错误横幅 | `启动` 顶部告警条 + `配置与硬件` 右下告警框 | 双视图同步显示，不撑大窗口；主舞台告警条提供一键「前往配置」按钮 |
| 转译 / 继续转译 / 更新 PSO / 开始游戏 | `启动` 底部操作坞右侧 | 未完成时「开始转译」为锻造翡翠主 CTA；8/8 完成后「▶ 开始游戏」翻转为冷白铂金主 CTA |
| 操作表与配置要求 | 顶部 `操作表` 按钮 → 居中磨砂模态弹窗 | 双列展示硬件要求 + 视觉键帽操作表（含 `F9` 问题标记、`F10` 性能 OSD、`Alt+Enter` 切窗等） |

## 3. 动效设计与节能暂停规则

1. **氛围动效（30 fps 节流）**：
   - 日冕呼吸：8 秒周期轻柔缩放（`0.985 ↔ 1.03`）与透明度呼吸（`0.20 ↔ 0.36`），`Timeline.SetDesiredFrameRate = 30`。
   - 日食冷光环：38 秒极慢匀速旋转，`Timeline.SetDesiredFrameRate = 30`。
2. **交互动效**：
   - 视图切换采用电影级重阻尼曲线 `KeySpline(0.16, 1.0, 0.30, 1.0)`：离开主舞台时背景日食柔和景深虚化（`BlurEffect.Radius 0 → 22`、`Scale 1.0 → 1.05`）并淡入配置/日志黑曜石玻璃舱。
   - 黑曜石玻璃卡片支持轻量指针追踪微光（`RadialGradientBrush`）。
3. **强制暂停机制（不抢游戏与后台算力）**：
   - 判定函数 `LauncherForm.ShouldRunAmbientAnimationStatic(isWindowActive, isMinimized, isGameRunning, uiAnimationsAllowed)`。
   - 窗口失焦（`Deactivated`）、最小化（`WindowState == Minimized`）、游戏运行中（`LaunchGameAndWait` 通过 `try/finally` 包裹 `SetGameRunningState(true/false)`）或系统关闭客户端动画时，立即 `Pause()` 全部氛围 `Storyboard`，恢复前台且空闲时 `Resume()`。

## 4. 实机验证与概念图差异说明

- 诊断截图开关默认关闭，仅在环境变量 `GTA6_LAUNCHER_CAPTURE_DIR` 设置时在隔离桌面 `WinSta0\gta6-bench` 离屏触发导出（隔离 `GTA6_TEST_LOCALAPPDATA`，零 GPU 调用，不污染本机用户目录）。
- 实机截图目录：`build/runs/r_launcher_h/`
  - `01_就绪.png`
  - `02_转译中.png`
  - `03_配置与硬件.png`
  - `04_日志.png`
  - `05_告警.png`
  - `06_完成可启动.png`
  - `07_操作表弹窗.png`
  - `对比_实机WPF_vs_概念r3.png`（4 组实机 WPF 单 EXE vs `概念_r3` 并排对比图）
- **与 `概念_r3` 的细微差异（均已人工复核）**：
  1. **毛玻璃实现**：WPF 原生未提供 Web CSS `backdrop-filter`，改为背景日食层景深 `BlurEffect` + 半透明深黑曜石渐变压暗 + 顶部渐变 1px 内高光边实现，视觉质感与概念图高度一致且零额外依赖。
  2. **完成态按钮左右顺序**：保持「转译/已完成转译」在左、「开始游戏」在右的固定空间位置（与未完成态一致），通过将「▶ 开始游戏」翻转为高对比冷白铂金按钮来引导焦点，避免按钮互换导致肌肉记忆误触。
  3. **鼠标灵敏度交互**：在保留精确数值输入框的同时新增翡翠色滑块，调节更直观。
  4. **窗口阴影与圆角**：运行期在 Win11 桌面由 DWM 原生提供窗口圆角与外投影（离屏 `RenderTargetBitmap` 截图仅捕获窗口内容区 `960×580`）。

## 5. 测试与验证摘要

- 回归脚本：`tools/installer/tests/run_launcher_tests.ps1`
  - `rpf9_cooker` 单元测试：18/18 通过；`bink_cooker` 单元测试：3/3 通过。
  - `doomsday启动器.exe` 编译：`/warnaserror+` 零警告通过；零本机路径/用户名泄漏检查 3/3 CLEAN。
  - `LauncherRegressionTests.exe`：**205/205 通过，0 失败**（保留全部 177 项既有断言，新增 28 项方向 H 界面尺寸/控件/状态/偏好持久化/品牌零泄漏/动效启停断言）。
  - 隔离桌面 `WinSta0\gta6-bench` 实机冒烟：`--export-logs`、`overlap_rejected` 与 7 态截图均记录 `desktop='WinSta0\gta6-bench' ... verified=HDESK+PEB`。

## 6. 合并至 `master` 前的影响面核对清单（供主窗口参考）

| 检查项 | 是否有变更 | 说明 |
| :--- | :---: | :--- |
| `scripts/package_playtest.ps1` | **已更新** | 仅在 `csc.exe` 调用增加 4 个系统自带 WPF DLL 引用、`/warnaserror+` 与 `tools\installer\LauncherDirectionH.cs`；ZIP 内容清单与 `Normalize-ManagedPe` 逻辑完全兼容 |
| `scripts/publish_update.ps1` | **无变更** | 不受影响，仍发布单 ZIP + `latest.json` |
| 更新包 15 文件白名单（`RequiredPackageFiles` / `IsAllowedPackageMemberStatic`） | **无变更** | 仍为纯单 EXE `doomsday启动器.exe`，零新增随包 DLL |
| 偏好配置与迁移（`launcher_prefs.txt` / `%LocalAppData%\doomsday`） | **无变更** | 字段格式与旧目录（`doomsdy`、`GTA6NativePC`）一次性迁移逻辑原样保留 |
| 自更新与重链接/转译后端（Step 1–8 / DAG / PSO / NVAPI / 日志导出） | **无变更** | `Program.cs` 仅替换 UI 层绑定，后端管线零改动 |
| `tools/installer/tests/run_launcher_tests.ps1` | **已更新** | 同步 WPF 编译引用与 `LauncherDirectionH.cs`，并跑全 205 项测试 |

## 界面语言（中文 / English）

- `启动` 主舞台右上角的按钮切换中英文，按钮上写的是点击后切换到的语言。切换时重建控件树（`SwitchLanguage` → `BuildUiTree`），不需要重启；转译或游戏运行期间按钮禁用。
- 选择保存为 `launcher_prefs.txt` 的 `language=zh|en`。用户没有选过时跟随 Windows 显示语言：中文系统为中文，其他为英文。
- 文本表在 `tools/installer/LauncherLocalization.cs`，以中文原文为键。新增界面、错误或日志文本时写 `Loc.T("中文")` 并在表中补英文；缺少英文条目时显示中文。不要把 `Loc.T` 的结果缓存到静态字段，否则切换后不会更新。
- 文件名（`doomsday启动器.exe`、`使用教程.txt`）不翻译；切换前已写入的日志行保持原语言；子工具自身的输出不翻译。
- 启动器按钮只影响启动器。游戏内 PC 自有界面（设置页、改键、Mod 管理、右侧按键提示）的语言见 [`PC_INPUT.md`](PC_INPUT.md) 的“PC 自有界面语言”。
