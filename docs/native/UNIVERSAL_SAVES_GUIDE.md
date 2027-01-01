# Snap 统一通用存档使用指南 / Unified Native `7952987A` Save Guide

> **核心变更**：`snap_platform.dll` 现已直接原生读写全社区统一的 **`7952987A` 原子版本化存档格式**（与 `VIctory` / `larp` / `WingVIn` / `Suspect` / `mandy` / `Vodka` / `Clancy` / `Darner` / `Beddie` 完全一致）。**不再区分两套格式，零转换、零复制，直接选目录即可实时互通！**
> - **架构红线**：属于本地 Windows 磁盘文件/存档平台服务（`AGENTS.md §2`），**零新增运行时桥、零图形桥、零额外帧开销**。
> - **老 Snap 用户 0 感知兼容**：升级后首次启动游戏时，若检测到旧版 `build\saves\xgamesave\`，自动无损迁入 `build\saves\7952987A\...`（原 `xgamesave\` 保留不删），旧保险箱 ZIP 依然可直接恢复。

---

## 一、中文极简用法（1 步直连）

1. **打开存档管理**：点启动页左下角金色 **`存档管理`**（或配置页 **`选择存档`**）。
2. **直接共用其它启动器的存档（零转换、实时互通）**：
   - 如果本机装过 `WingVIn` / `Suspect` / `mandy` / `Vodka` / `VIctory` / `larp` 等，顶部会自动弹出金色检测栏，直接点 **`直接共用`** 即可；
   - 或者点上方 **`选择目录…`**，随便选其它启动器的根目录、`data`、`saves` 或 `7952987A` 目录（甚至新建一个共享文件夹）；
   - 下次点 **开始游戏**，`Snap` 直接读写那个目录，和其它启动器来回切换进度**实时同步**。点 **`默认`** 可随时切回 Snap 自带目录。
3. **带走 / 分享存档**：点 **`导出通用 ZIP`**，导出单一标准 `7952987A` 压缩包；无论是导回 Snap（点 **`导入 ZIP…`**）还是放进任何其它启动器都能直接读取。

---

## 二、English Quick Guide (Single Format, Zero Conversion)

Snap now natively reads and writes the exact same **`7952987A`** atomic versioned save format used by `VIctory`, `larp`, `WingVIn`, `Suspect`, `mandy`, `Vodka`, `Clancy`, `Darner`, and `Beddie` (legacy Snap `build\saves\xgamesave\` saves auto-migrate transparently on first launch).

1. Click **`Saves`** on the bottom-left of the **Launch** screen (or **Config & HW → `Select Saves`**).
2. **Share saves directly with any other launcher (zero conversion, live-synced)**:
   - If saves from another launcher exist on your PC, click **`Use Directly`** in the top gold bar; OR
   - Click **`Choose Folder…`** and pick any launcher's root, `data`, `saves`, or `7952987A` folder. Snap will read and write it directly with zero copying or conversion. Click **`Default`** anytime to switch back.
3. **Take / share saves anywhere**: Click **`Export ZIP`** to save a single standard `7952987A` `.zip` that works directly in Snap (`Import ZIP…`) and every other launcher.
