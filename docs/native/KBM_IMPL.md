# 原生键鼠与窗口输入 · 第 1 轮实现报告（`KBM_IMPL.md`）

- **分支与基线**：独立 worktree `<repo>-kbm`，分支 `feat/native-kbm`，回滚 tag `pre-kbm-r1`（`979a357`）；主仓 `<repo>` 与既有着色器 / PSO 缓存 100% 未改动。
- **设计依据**：[`PC_INPUT.md`](PC_INPUT.md)、[`PC_ACTIONS.tsv`](PC_ACTIONS.tsv)、[`PC_FEATURES.md`](PC_FEATURES.md)，严格遵守 `AGENTS.md` §1/§2/§4/§5/§6（零运行时转发/翻译/模拟、零键盘写入 `ioPad`、构建期直接改写 EXE 并链接原生平台服务）。
- **本轮范围**：① Windows Raw Input 键鼠原生采集层；② 彻底剥离 `pc_input.rs` 键盘兜底模拟手柄；③ 接入 RAGE `MainPlayerControl` 原生键盘动作源与最小步行/菜单闭环；④ 接入相机朝向增量阶段线性无 `dt` 鼠标视角（含暂停/过场/锁定丢弃）；⑤ 取消 Xbox 主机 TCR 控制器断连阻断窗使无手柄键鼠可原生进入 3D 游玩；⑥ 默认关闭的 `GTA6_KBM_DIAG` 诊断、`.g6in v2` 来源分离录放与单测/双端验收。

---

## 1. 反汇编结论与构建期接入点（`game_scarlett_master.exe` v1.0.2.1）

所有偏移均从只读原始 Xbox 可执行文件 `<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe`（`SHA256=E95020B2FA4A721DB3DF59FDECF75621730AC559D8835252F6C3B658D5A08993`）经离线数据库 `gta6_re.sqlite` 与 Capstone 核实：

| 子系统 | RVA / 全局符号 | 核实语义 | 构建期处理（`tools/pe_relinker/src/main.rs`） |
|---|---|---|---|
| 键盘设备更新 | `0x043a1c30` (`ioKeyboard::Update`) | 刷新全局 `ioKeyboard` 状态矩阵 | 已有 `JumpToExport -> gta6_pc_kb_update`，本轮由 118-VK `GetAsyncKeyState` 切换为 Raw Input 采集快照 |
| 动作求值与提交 | `0x041cb948` (`call 0x0544ac20`，位于 `0x041cb8e0` 内，`ActionMapper` 锁已持有) | 在手柄完成通道 0 写入后、调用 `0x0544ac20` 提交脏 `ActionNode` 与触发回调前 | 新增 5B `CallExport -> gta6_pc_kbm_eval_and_commit`（0 NOP），直接写 `MainPlayerControl` (`0x0ab778d0`) `ActionNode` 后调用原 `0x0544ac20` |
| 动作表辅助函数 | `0x0501bdd0` 查节点、`0x00a04c90` 禁用检查、`0x00a04c00` 步进 tick、`0x04db8640` 读当前值、`0x043a25f0` 写值、`0x041cc100`/`0x05091e40` 标脏 | `ActionNode` 步长 `0x160`，`+0x158 & 2` 为当前上下文激活位；按 `|kbm| > |existing|` 与手柄做原生幅度仲裁，绝不写 `ioPad` | 由 `gta6_pc_kbm_eval_and_commit` 直接调用 |
| 镜头视角增量 | `0x00e4e3d0(look_state, locked_or_zero)`，全游戏仅 2 个调用点：`0x0420a142`（第三人称/肩视 `camOrbitOrientationComponent::Update` `0x0420a0e0`）与 `0x03220cd3`（第一人称/瞄准 `0x03220c70`） | 计算 `(delta_yaw_rad, delta_pitch_rad)` 写 `[look_state+0x00/+0x04]`，随后立即进入原生后坐力与偏航/俯仰夹限阶段（`0x008f3960`/`0x008f3a30`/`0x008f3a90`）；`[+0x30/+0x34]` 为缩放，`[+0x90/+0x94]` 为主动转视角时间戳与标志 | 新增 2 处 5B `CallExport -> gta6_pc_kbm_camera_look_update`（0 NOP）；先调原 `0x00e4e3d0`，再叠加线性无 `dt` 鼠标弧度增量 |
| Xbox 控制器断连阻断窗 | `0x02234800(uint32_t* out_hash)`（被 `0x0085e860` 弹“控制器断开连接”全屏警告、`0x00878890` 禁用 `MainPlayerControl` 并暂停游戏、`0x027e7e30`/`0x027e7e70` 音频/UI 门控共 4 处调用） | Xbox 主机 TCR 专用：当 `MainPlayerControl+0x3844` (`0x0ab7b114`) 对应 `ioPad` 句柄未连接时写 `0xf12ffbe6` 冻结游戏 | 新增 8B `RawBytes`（`c7 01 00 00 00 00 c3 90` = `mov dword ptr [rcx], 0; ret; nop`），在 PC 端取消断连阻断窗且保持 `ioPad` 真实未连接 |
| 暂停菜单与系统 UI 状态 | `0x04f862f0` (`IsPauseMenuActive`)、`0x04da3590`/`0x04da3560`、`0x05071940` (`IsSystemUiShowing`) | 识别暂停菜单/系统 UI，供 `Esc` 在 3D 与暂停内分流及暂停期鼠标增量丢弃 | 由 `pc_kbm.rs` 直接查询；配合 `CAM_LOOK_EPOCH` 相机未步进帧数（`cam_idle_ticks >= 2`）与 `INPUT_LOOK_LR` 上下文检查，确保暂停/地图/过场/加载期间全量丢弃鼠标增量，恢复 3D 零甩尾 |

---

## 2. 改动清单与提交分类

| 提交 | 类别 | 核心改动与文件 |
|---|---|---|
| `346466b` | `文档` | 从 `features/pc-input-settings` 引入设计基线 [`PC_INPUT.md`](PC_INPUT.md)、[`PC_ACTIONS.tsv`](PC_ACTIONS.tsv)、[`PC_FEATURES.md`](PC_FEATURES.md) |
| `2e4419c` | `删除桥代码` | [`runtime/platform/src/pc_input.rs`](../../runtime/platform/src/pc_input.rs)：移除全部键盘合成手柄代码（`poll_xinput_or_kb` → `poll_xinput_pad`）；`gta6_pc_pad_poll_state` / `gta6_pc_pad_check_active` 仅反映物理 XInput（及默认关闭的 `GTA6_AUTO_SCRIPT`/`GTA6_AUTOPRESS_A_SEC`/回放），断连补 1 帧清零释放，保留 `XInputSetState` 震动 |
| `7f76cfc` | `平台服务` | 新增 [`runtime/platform/src/pc_kbm.rs`](../../runtime/platform/src/pc_kbm.rs)、更新 [`runtime/platform/Cargo.toml`](../../runtime/platform/Cargo.toml)、[`runtime/platform/gta6_platform.def`](../../runtime/platform/gta6_platform.def)、[`runtime/platform/src/pc_input.rs`](../../runtime/platform/src/pc_input.rs)、[`runtime/native/src/present.rs`](../../runtime/native/src/present.rs)：在 `sgaWindowClass` HWND 注册前台 Raw Input 键鼠（`RIDEV_DEVNOTIFY`），处理 `WM_INPUT`（`GetRawInputData` + 有界 `GetRawInputBuffer` 批排空）、`WM_INPUT_DEVICE_CHANGE`（`GIDC_REMOVAL`）、`WM_KILLFOCUS`/`WM_SETFOCUS`/`WM_ACTIVATE`/`WM_ACTIVATEAPP`，保留 `DefWindowProcA`、`Alt+F4`/`Alt+Tab`/`Alt+Enter`/IME/F9；完整解析 AT Set-1 扫描码 + `E0`/`E1` + 左右修饰键 + 小键盘/导航键区分；区分相对/绝对鼠标（绝对首包零跳变）；边沿锁存防单帧短按丢失；切换 `gta6_pc_kb_update` 为 Raw Input 状态源 |
| `76fdb9f` | `EXE 改写` / `平台服务` | [`runtime/platform/src/pc_kbm.rs`](../../runtime/platform/src/pc_kbm.rs)、[`runtime/platform/gta6_platform.def`](../../runtime/platform/gta6_platform.def)、[`tools/pe_relinker/src/main.rs`](../../tools/pe_relinker/src/main.rs)：实现第 1 轮主/副键位表、`gta6_pc_kbm_eval_and_commit`（`0x041cb948`）与 `gta6_pc_kbm_camera_look_update`（`0x0420a142`/`0x03220cd3`，`Δyaw = -Σdx·s`，`Δpitch = ±Σdy·s`，默认 `s = 0.07°/count`，支持 `GTA6_MOUSE_SENS`/`GTA6_MOUSE_INVERT_Y`） |
| `84d714a` | `诊断` / `测试` | [`runtime/platform/src/pc_kbm.rs`](../../runtime/platform/src/pc_kbm.rs)、[`runtime/platform/src/diag_input_rec.rs`](../../runtime/platform/src/diag_input_rec.rs)：退出汇总 `[KBM_DIAG_SUMMARY]`（默认关闭，`GTA6_KBM_DIAG=1` 启用）、`.g6in v2` 来源分离录制（新增 `mouse_dx`/`mouse_dy`/`mouse_btns`/`source` 字段，`keyboard`/`mouse`/`pad`/`mixed`/`none`）、隐藏桌面安全诊断驱动 `GTA6_KBM_TEST_SCRIPT`（默认关闭，直入 `KbmCollector` 避免 `SendInput` 干扰用户前景桌面）与 7 项 `pc_kbm` 单测 |
| `033a965` | `EXE 改写` / `平台服务` | [`tools/pe_relinker/src/main.rs`](../../tools/pe_relinker/src/main.rs)、[`runtime/platform/src/pc_input.rs`](../../runtime/platform/src/pc_input.rs)、[`runtime/platform/src/pc_kbm.rs`](../../runtime/platform/src/pc_kbm.rs)：新增 `0x02234800` 取消 Xbox 控制器断连阻断窗；新增 `tick_diag_if_pad_unpolled` 使无手柄模式下 `GTA6_PRINT_POS`/`GTA6_TELEPORT`/`GTA6_INPUT_RECORD` 正常按帧运行；在 `is_pause_menu_open` 接入 `0x04f862f0` 并叠加 `cam_idle_ticks >= 2` + `INPUT_LOOK_LR` 上下文检查彻底消除暂停恢复首帧视角甩尾 |
| （本提交） | `文档` | 更新 [`bridge_inventory_items.md`](bridge_inventory_items.md)、[`KBM_IMPL.md`](KBM_IMPL.md)、[`PROGRESS.md`](PROGRESS.md) 与 [`PROGRESS_2026-12-22.md`](archive/progress/PROGRESS_2026-12-22.md) |

### 隐藏桌面与 `SendInput` 边界说明
Windows NT 的 `SendInput` 只能注入当前活动输入桌面（用户正在使用的 `WinSta0\Default`），无法送达后台隔离桌面 `WinSta0\gta6-bench`。为严守 AGENTS §6.8 绝不向用户前景桌面注入输入或弹窗，本轮自动化测试通过默认关闭的 `GTA6_KBM_TEST_SCRIPT` 向 `KbmCollector::push_keyboard_packet` / `push_mouse_packet` 喂入与真实 `WM_INPUT` 相同格式的 AT Set-1 扫描码与相对鼠标计数，完整走通 Raw Input 解码、边沿锁存、`ioKeyboard`、`ActionNode` 写入、线性鼠标视角与 `.g6in v2` 录制全链；真实硬件 `WM_INPUT` 链路、`Alt+Tab` 失焦与 `Alt+Enter`/`Alt+F4`/IME 交互需由用户在可见桌面通过 `Play_User.bat` 手动验收（见 §6）。

---

## 3. 构建、单测、守卫与只读产物核验

1. **离线单测（`cargo test --release --offline --locked -p gta6_native -p gta6_platform -p pe_relinker`）**：**`79 / 79 PASS`**（`gta6_native` 37 + `gta6_platform` 17 [含 `pc_kbm` 7 项：Set-1/E0/E1/左右修饰/Numpad 解码、短按边沿锁存、相对/绝对鼠标无首包跳变、失焦与设备热拔出清键清增量、线性无 `dt` 鼠标视角、数字与双向轴绑定仲裁、暂停态 `Esc` 分流] + `pe_relinker` 25）。
2. **2-pass 确定性重链接（源盘只读 `<xbox-1.0.2.1-original-dir>\game_scarlett_master.exe`）**：
   - `build/gta6pc.pass1.exe == build/gta6pc.pass2.exe`：**`2PASS_BYTE_IDENTICAL=PASS`**
   - 终态产物 SHA-256（仅位于 worktree `<repo>-kbm`）：
     - `assets/gta6pc.exe`：`D756504E3F9AE3F1B980EECA991A0F9214FD2A920438CE2616C5FA531C2AAAF3`
     - `assets/gta6_native.dll`：`1FD3E09D4A2DC11287D0DB9E69C14D9A03262790AE6B53628D98EDD86B2F4729`
     - `assets/gta6_platform.dll`：`1E076731978769F4836A886A32DD783264DFC8272E1FDA5E393A339FD9B11D9E`
3. **主仓只读资产与 PSO 缓存 SHA-256 逐字节未变**（`git -C <repo> status -s` 为空）：
   - `<repo>\assets\shaders.rpf`：`FD21F37736227D62E7789608274B9892064E0F6643352629B96220E23FF7963D`
   - `<repo>\assets\shaders.w32.rpf`：`10931EDCCF5DDCB664E4A8CDECF76643EBC2D5631B09F140B9BE8DB132FA4D86`
   - `<repo>\build\pso_cache_w64_v6.bin`：`6B598052FEE8EB7C9D985194635FA040236136B77EAAB496144337659FCD076B`
   - `<repo>\build\pso_cache_warp_w32_v6.bin`：`BB560679F4235D8A840030353C75AE365420914CA1FDE1CBAD51E494BE8336FB`
4. **`bridge_guard.py` 架构守卫**：
   - `python tools/arch_guard/bridge_guard.py --check-inventory`：**EXIT 0**（`4B 322`，`5B 1326`）
   - `python tools/arch_guard/bridge_guard.py --report`：
     - `runtime/` 总行数：`87,315`（`minidump.rs=183, native=75,455, platform=11,677`）
     - 桥特征标记总数：**`5`**（`DepthUavBlitter: 5`，零新增）
     - 虚拟盘符桥：`0`，Xbox 风格导出项：`0`
     - EXE 补丁：`1,326`（`+4` 原生项：改调导出 `420 → 423`，返回常量 `160`，RawBytes/EmitStub `742 → 743`）
     - `R2` 剩余数：`2 -> R2-07(桥（仅 T1）), R2-09(桥)`

---

## 4. 隔离桌面双端运行验收（全部经 `queue.ps1 -Owner kbm` 与 `WinSta0\gta6-bench`）

| 趟次 | 环境与配置 | 预/后体检与桌面校验 | 关键行为与定量结果 | 渲染/错误/搬运 |
|---|---|---|---|---|
| **WARP 门禁（终态二进制）** | Wave32 WARP 75s 真实 `D3D12_DEBUG=1 GBV=1`，`WARP_ONLY=False` | `WinSta0\gta6-bench` `HDESK+PEB`，`ExitCode=0` | `Frame #2220`，Raw Input 注册成功（`HWND=0xc170f3a`），物理 XInput slot 0 + KBM 菜单动作均生效 | `D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`，`cold_miss=0`，`workers_rem=(bg=0,flusher=0)` |
| **RX 9070 Run 1（无手柄 3D 最小闭环）** | `2560×1440` 最高画质不锁帧，`IsolatePad=1`（零物理手柄、零 `AUTO_SCRIPT`），`city_center`，`GTA6_KBM_DIAG=1` + `GTA6_INPUT_RECORD` | PRE `0.01 ms` / POST `0.01 ms` PASS，`3/3 HDESK+PEB`，`ExitCode=0` | 纯键盘 `ENTER` 过片头进 3D；`W` 步行 `2.961 m/2s`；`W+LShift` 冲刺 `4.907 m/2s (1.66×)`；`Space` 跳 `dz=+0.205 m`；`A/D/S` 转向移动；`MOUSE(1400,-220)` 视角精确变化 **`(-98.00°, +15.40°)`（误差 `0.00°`）**；`V` 切视角；`Esc` 开暂停菜单 + `DOWN/UP` 导航 + 暂停期 `MOUSE(500,200)` **100% 丢弃（`discard_cnt=50, discard_d=(500,200)`）** + `Esc` 回 3D **甩尾 `(+0.00°, +0.00°)`**；`pad_wins=0`；`.g6in v2`: `keyboard=612, mouse=69, pad_nz=0` | 4 截图全 `magenta=0`；`d3d12_errors=0`，`cold_miss=0`，`upring=0.0M`，`big0_cp=0.00M/f`，`reup=0`，`nat_desc=(0,0)`，`dc=0`，`steady_30_60s=15.02 ms/f (66.57 fps)`（注：非纯性能稳态跑测） |
| **RX 9070 Run 2（物理手柄共存）** | `2560×1440`，`IsolatePad=0`（宿主机真实物理 Xbox 手柄 slot 0 接入）+ 原生 KBM，`city_center` | PRE `0.02 ms` / POST `0.01 ms` PASS，`3/3 HDESK+PEB`，`ExitCode=0` | `Xbox XInput controller connected on slot 0!` 与原生 KBM 无冲突共存；`W`/`W+LShift` 移动 `7.626 m`，`MOUSE(700,-110)` 视角 `(-49.09°, +7.74°)`，暂停期 `MOUSE(300,100)` 全丢弃（`discard_cnt=37, discard_d=(300,100)`），回 3D 甩尾 `(+0.00°, +0.00°)` | 4 截图全 `magenta=0`；`d3d12_errors=0`，`cold_miss=0`，核心搬运全 `0`，`steady_30_60s=15.30 ms/f (65.34 fps)` |
| **RX 9070 Run 3（`AUTO_SCRIPT` 非回归）** | `2560×1440`，`IsolatePad=1`，无 KBM 脚本，既有 `GTA6_AUTO_SCRIPT`（`LSU+A:3000, RSR:1500`），`city_center` | PRE `0.01 ms` / POST `0.01 ms` PASS，`3/3 HDESK+PEB`，`ExitCode=0` | 既有手柄脚本正常进 3D，位移 `4.753 m`、右摇杆转角 `-34.80°`；`KBM_DIAG` `raw_kb=0 raw_mouse=0 kb_writes=0`；`.g6in v2`: `pad=266, none=516`（零键鼠串扰） | 2 截图全 `magenta=0`；`d3d12_errors=0`，`cold_miss=0`，核心搬运全 `0`，`steady_30_60s=17.27 ms/f (57.91 fps)` |

关键截图路径（`<repo>-kbm\build\runs\kbm_r1\`）：
- Run 1 进 3D 基线：`kbm_r1_gpu_no_pad\captures\out_f18969_t35.5s.png`
- Run 1 移动 + 鼠标转向后：`kbm_r1_gpu_no_pad\captures\out_f19737_t49.0s.png`
- Run 1 暂停菜单打开：`kbm_r1_gpu_no_pad\captures\out_f20032_t52.5s.png`
- Run 1 返回 3D（零甩尾）：`kbm_r1_gpu_no_pad\captures\out_f20483_t57.0s.png`
- Run 1 日志与录放：`kbm_r1_gpu_no_pad\{gta6pc.log,gta6_native.log,rec.g6in,rec.g6in.pos.tsv,hidden_desktop.log}`

### 真机试跑期间发现并当轮修复的两项真实问题
1. **无手柄弹出 Xbox“控制器断开连接”全屏阻断窗**：首趟 `IsolatePad=1` 进 3D 后触发主机 TCR 断连弹窗并冻结 `MainPlayerControl`；经反汇编精确定位唯一判定函数 `0x02234800`，以 8 字节构建期纯原生改写消除，且保持 `ioPad` 真实未连接（提交 `033a965`）。
2. **暂停菜单期鼠标增量未丢弃导致恢复首帧甩尾**：首趟 `city_center` 遥测捕获 `0x04da3560(0x04da3590())` 在暂停菜单打开时返回 `0`，使暂停期 `MOUSE(500,200)` 留存至恢复 3D 首帧甩尾 `(-35.00°, -14.00°)`；改为联合检测 `0x04f862f0` (`IsPauseMenuActive`) + `cam_idle_ticks >= 2` + `INPUT_LOOK_LR` 上下文，复测确认 `discard_d=(500,200)` 100% 丢弃且恢复甩尾 `(+0.00°, +0.00°)`（提交 `033a965`）。

---

## 5. 后续轮次留项（R2+）

以下未纳入本轮第 1 轮最小闭环，按 [`PC_FEATURES.md`](PC_FEATURES.md) 留待后续轮次：
- 武器瞄准/开火/换弹/武器轮盘（鼠标左右键与滚轮接入 `INPUT_AIM`/`INPUT_ATTACK`/轮盘角度选择及射线一致性校验）；
- 载具/船/航空器键盘渐进器（转向/回正/油门/制动）与载具鼠标视角；
- 交互/掩体/蹲伏/手机/大地图光标与缩放；
- 鼠标捕获光标锁定（`ClipCursor` + 隐藏系统光标策略，需在真实可见桌面交互轮完善）；
- 按键提示图标切换（PC 键帽替换 Xbox 图标）与游戏内 PC 键位重绑定/灵敏度设置界面；
- 完整 7 路线 30 秒无干扰稳态性能基准复验（需宿主无并发游戏负载）。

---

## 6. 需用户在可见桌面手测的清单（`Play_User.bat`）

以下涉及 Windows 真实前景输入桌面交互，自动化隔离桌面无法替代，请在方便时手测：
1. **无手柄直玩**：拔掉或关闭手柄启动游戏，确认无“控制器断开连接”阻断窗，纯键盘 `Enter` 进 3D、`WASD` 移动、`Shift` 冲刺、`Space` 跳跃、`V` 切视角、`Esc` 开关暂停与菜单 `方向键/Enter/Esc/Backspace` 正常。
2. **真实鼠标手感**：实体鼠标水平/垂直转动是否线性顺滑、无死区/加速/粘滞；暂停菜单内大幅晃动鼠标后按 `Esc` 回 3D 是否完全无视角甩尾；如需调整灵敏度或反转 Y 轴可试 `GTA6_MOUSE_SENS`（默认 `0.07`）/ `GTA6_MOUSE_INVERT_Y=1`。
3. **系统热键、失焦与热拔出**：按住 `W` 时 `Alt+Tab` 切出再切回，确认无卡键/自动乱跑；验证 `Alt+Enter` 窗口/无边框切换、`Alt+F4` 正常退出、系统 IME 中文输入法不被破坏；插拔实体 USB 键鼠或手柄确认热拔出清键与无缝切换。

---

## 7. 自审核对表（每项声明 ↔ 实证）

| 声明 | 实证来源 |
|---|---|
| 键盘彻底脱离 `ioPad` 合成手柄 | `pc_input.rs` 提交 `2e4419c` + Run 1 `gta6pc.log` 无 `XInput connected` + `pad_wins=0` + `rec.g6in` `pad_nz=0` |
| Raw Input 正确注册且解码 Set-1/E0/E1/绝对鼠标/失焦/拔出 | `pc_kbm.rs` 提交 `7f76cfc` + 7 项单测 `79/79 PASS` + Run 1/2/3/WARP 日志 `[KBM] Raw Input registered on HWND=... (keyboard+mouse, RIDEV_DEVNOTIFY)` |
| 无手柄原生进入 3D 并跑通步行/冲刺/跳跃/转向/切视角/暂停与恢复 | Run 1 `kbm_r1_gpu_no_pad` 4 张 1440p 截图（全 `magenta=0`）+ `rec.g6in.pos.tsv`（步行 `2.961m` / 冲刺 `4.907m` / 跳 `+0.205m` / 鼠标 `-98.00°,+15.40°`）+ `KBM_DIAG_SUMMARY` 全 25 个 `first_actions` 均 `source=keyboard`/`mouse` |
| 暂停期鼠标增量全量丢弃、恢复 3D 零甩尾 | Run 1 `discard_cnt=50, discard_d=(500,200)`, `whip=(+0.00°, +0.00°)`；Run 2 `discard_cnt=37, discard_d=(300,100)`, `whip=(+0.00°, +0.00°)` |
| 物理 XInput 手柄共存与既有 `GTA6_AUTO_SCRIPT` 无回归 | Run 2 实机检测到 slot 0 物理手柄并共存通过；Run 3 `AUTO_SCRIPT` 移动 `4.753m` / 右摇杆 `-34.80°` / `.g6in v2` 纯 `pad=266` |
| 2-pass 确定性重链接、WARP Debug+GBV 零错、架构守卫零新增桥标记、主仓零污染 | `2PASS_BYTE_IDENTICAL=PASS` (`D756504E...`)；WARP 75s `ExitCode=0, D3D12_DEBUG_SUMMARY total=0, WARP_ONLY=False`；`bridge_guard --check-inventory exit 0` / 桥标记 `5`；主仓 4 份着色器/PSO SHA-256 逐字节一致且 `git status` 为空 |

---

## 8. 第 2 轮全量键鼠移植与离线 PC 提示图标（`feat/kbm-full`，RX 9070 A–E 全量验证通过）

- **分支与回滚点**：独立 worktree `<repo>-kbmfull`，分支 `feat/kbm-full`，从 `master` `896cf63` 切出，回滚 tag `pre-kbm-full` = `896cf63`；未合入 `master`，未触动 `<repo>`、`<repo>-kbm` 与只读原盘 `<xbox-1.0.2.1-original-dir>\`。
- **关键提交与类别**：
  1. `6f7e348`（`离线转换`）：[`tools/rpf9_cooker/src/pc_input_icons_def.rs`](../../tools/rpf9_cooker/src/pc_input_icons_def.rs)、[`tools/rpf9_cooker/src/cook_input_icons.rs`](../../tools/rpf9_cooker/src/cook_input_icons.rs)、[`tools/rpf9_cooker/src/rpf9.rs`](../../tools/rpf9_cooker/src/rpf9.rs) — 纯 Rust Scaleform `GFX*` v42 矢量键帽/鼠标图形与 `DoABC` 离线烘焙器（`cook-input-icons` / `verify-input-icons` + `cver=3` 分块扩展），向 `data.rpf` 内 `input_icons.gfx` 嵌入 100 个原创矢量 PC 图标（`100..=199`，双注册 `pc.input_icons.<Sym>` 与 `platform_xbsx.input_icons.Main_Button_100..199`，完整保留 38 个 Xbox 图标，回读验证 `xbox=38, pc=100, sprites=238`，`28,148B -> 92,421B`）。
  2. `3fba206`（`平台服务` / `原生后端` / `EXE 改写`）：
     - `runtime/platform/src/{pc_kbm_config.rs,pc_kbm_icons.rs,pc_kbm.rs,pc_input.rs,lib.rs}` + `gta6_platform.def`（+10 导出）：8 大板块全玩法输入、载具/船/航空器/潜艇/跳伞/自行车键盘渐进器（`VehicleKeyboardRamp`）、载具鼠标自由观察 + 静止自动回正、`F` 上下车防双触发、`H` 短按大灯(`168`)/长按 ≥350ms 车顶(`191`)、交互/掩体/蹲伏/近战/游泳/角色轮盘/特技/手机、大地图 Win32 光标+左键拖拽平移+滚轮缩放、跳过过场与长按确认、8 处动态 PC↔Xbox 图标解析钩子、原子落盘 `%LocalAppData%\doomsday\kbm_config.json`（含 `kbm_prefs.txt` 镜像）。
     - `runtime/native/src/{kbm_menu.rs,present.rs,lib.rs}`：3D 焦点态 `ClipCursor` + 成对 `ShowCursor` + `WM_SETCURSOR` 鼠标捕获策略，及原生 D3D12 `F8` 控制与键位设置界面 + 暂停菜单 `[F8] PC CONTROLS & KEYBINDS` 提示条。
     - `tools/pe_relinker/src/main.rs`（+11 补丁，共 `1,343` 条）：`0x01736f45`（步行枪械扳机统一读 `ActionNode 51`）、`0x02322ec3`/`0x02323392`（大地图拖拽平移/Win32 指针）、`0x05b6ca64`/`0x02271dad`/`0x02272103`/`0x0227220e`/`0x02271d2d`/`0x02260922`/`0x02271d6d`/`0x02a52f7d`（提示图标动态解析与符号格式化）。
  3. `bdd9cf5`（`平台服务`）：解析 RAGE 预哈希令牌 `INPUTHC_0x<hex>` / `INPUTGROUPHC_0x<hex>` 直查动作表实时改键。
  4. `d7fcc60`（`平台服务` / `诊断`）：`is_cutscene_skip_active` 叠加 `!ACTION_ID_LOOK_LR` 防护、`set_last_pause_state` 排除过场/地图/系统 UI、`GTA6_KBM_TEST_SCRIPT` 支持 `$` 相对 `TELEPORT_SETTLED` 计时。
  5. `7fa7a0f`（`离线转换`）：`rpf9.rs` (`cook_input_icons_in_rpf_buffer`) 改为外层容器**偏移保持 + EOF 搬迁**，仅将扩容的 `data.rpf@0x12d66000` UI 子包迁至 `0x1e1aa000`，确保 `data.rpf@0x1544d000` 等全部 4 个 `data.g6rg` DXR 几何子包与所有兄弟子包偏移字节不变（消除全部 20 次 `missing sidecar`）。
  6. `53845c9`（`平台服务`）：补全 GTA VI 局内 `ESC` 暂停菜单识别（`in_game_pause_open`：3D 相机停更 `cam_idle_ticks >= 3` 且非地图/手机/轮盘/过场/系统 UI），使局内暂停立即展示 `[F8] PC CONTROLS & KEYBINDS` 提示条并进入暂停上下文门控。
  7. `415cefe`（`平台服务`）：将自行车默认 `_ALT` 动作 `256`/`258` 主键绑定为 `W`/`LSHIFT`（副键 `UP`/`CAPSLOCK`）并在图标解析器自动剥离 `_ALT` 后缀。

### 8.1 门禁、单测、重链接与架构守卫
- **Rust 单测全绿**：`gta6_platform 24/24`、`rpf9_cooker 46/46`（含 `cver3`、`cook_input_icons`、`r52_pc_v2_e2e`）、`gta6_native`、`pe_relinker`；`run_launcher_tests.ps1` **`233/233 PASS`**（`HIDDEN_DESKTOP_VERIFIED=2/2`）。
- **离线 PC 图标验证**：`rpf9_cooker verify-input-icons assets\data.rpf` → `xbox_icons=38 pc_icons=100 total_sprites=238`；`data.rpf` 全 6 个关键子包偏移（含全 4 个 `data.g6rg` 键 `0x3532000`/`0x35f2000`/`0x88d4000`/`0x1544d000`）均匹配 `9FPR` 零偏移。
- **纯净 PSO 预热（重启后 RX 9070）**：`assets\doomsday.exe --prewarm-pso --fresh` 16 s 完成 **`96,373/96,373 failed=0`**，`build\pso_cache_w64_v6.bin` (`13.60 MiB`)，实跑 `WORLD_ANCHOR` `cold_compile=0`。
- **Wave32 WARP 75s Debug+GBV 门禁（`7fa7a0f` 熔断修复后）**：**`ExitCode=0, D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`**，`WinSta0\gta6-bench (HDESK+PEB)`，`INPUTHC_0x7c0162c0 -> Key_Y (138)`、`INPUTHC_0xc7b5340a -> Key_Enter (163)`。
- **架构守卫**：`python tools/arch_guard/bridge_guard.py --check-inventory` → **`EXIT 0`**；`--report`：`runtime/` 总行数 `103,647`（`minidump.rs=183, native=85,133, platform=18,331`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，零新增），`subst=0`，Xbox 导出 `0`，EXE 补丁 `1,343`，`R2 剩余=2`。

### 8.2 RX 9070 真卡全套验证（Runs A–E，全经 `queue.ps1 -Owner kbmfull` + `WinSta0\gta6-bench HDESK+PEB`）

| 趟次 | 场景与配置 | 体检与退出 | 核心实测数据与目检证据 |
|---|---|---|---|
| **Run A** (`run_a_openworld`) | 开放世界 `city_center`（`xgamesave_backup_20261219_2148`），零 `ioPad`，武器/瞄射/换弹/滚轮/武器轮/交互/掩体/蹲/跳/手机/大地图/暂停/失焦复焦 | PRE `0.03 ms` / POST `0.02 ms` PASS，`ExitCode=0`，`missing_sidecar=0`，`d3d12_errors=0` | `pad_wins=0`，`kb_writes=2,792`，`aim_cam_ray #1..#16`（`sens=0.050, firing=1`），`map=(cur:444, pan:98)`，`cap=(in:4, out:4)`（3D↔武器轮↔大地图↔暂停↔`no_focus`↔退出全即时），`icons=(pc:25, xbox:0)`；6 张 2560×1440 截图目检确认 `本地人 [RMB]`、武器轮 `[E]/[LMB]/[RMB]`、大地图 `[Q]/[E]/[CTRL]/[SHIFT]/[X]/[ENTER]/[BKSP]`、暂停 `[R]/[ENTER]/[BKSP]` 均清晰渲染 |
| **Run B** (`run_b_vehicle`) | `@raw:r18_drive_lot`（零 `ioPad`），`F` 上车/骑行、`W/S/A/D` 渐进转向/油门/刹车、载具鼠标自由观察+自然回正、`E` 喇叭、`H` 短按/长按、`Space` 手刹、车内瞄射、`F` 下车 | PRE `0.02 ms` / POST `0.02 ms` PASS，`ExitCode=0`，`missing_sidecar=0`，`d3d12_errors=0` | `50:INPUT_ENTER:21` 上车零双触发，`165:VEH_ACCELERATE:372` / `158/159` 斜坡 `0.08 -> 1.00`，`168:HEADLIGHT:1`（120ms 短按）/ `191:ROOF:7`（500ms 长按），`169:VEH_EXIT:13`；4 张 1440p 截图目检确认鼠标右视后自动回正归中、教学框 `[TAB]/[MouseWheel]` 与互动提示 `[E]/[Q]/[RMB]` 清晰 |
| **Run C1a + C1b** (`run_c1a_f8_rebind` / `run_c1b_persist`) | `city_center`（零 `ioPad`）：打开 `F8` 覆盖层 → 实时将 `INPUT_JUMP(49)` 改绑为 `B` + 切 `ICON_PC` + `SAVE_CFG` → 验旧键失效/新键触发 → 重启进程零改键直读同一 JSON | PRE/POST `0.02 ms` PASS，双趟 `ExitCode=0`，`d3d12_errors=0` | `F8` 界面打开即释放捕获（`reason=kbm_menu`），2 张 1440p 截图目检确认 6 标签/滑条/图标模式实时由 `< AUTO >` 切为 `< PC KEYCAPS (FORCED) >`；`script_rebind 49 -> B (icon=115 Key_B, swapped=Some(112))` 原子落盘 `kbm_config.json`，旧 `SPACE` 不再触发 `49`、新 `B` 触发 `49:23`；`C1b` 重启日志 `[KBM_CFG] loaded source=kbm_config.json ... icons=pc` 且按 `B` 直接触发 `49:INPUT_JUMP:23` |
| **Run C2** (`run_c2_cutscene_skip`) | 监狱开场过场（`xgamesave`，零 `ioPad`）：长按 `Space` 触发 `39 INPUT_SKIP_CUTSCENE` | PRE/POST `0.02 ms` PASS，`ExitCode=0`，`d3d12_errors=0` | `INPUTHC_0xcdc4e4e9 -> Key_Space (162)`，`39:INPUT_SKIP_CUTSCENE:191`，过场画面无 `[F8]` 提示条；`out_f15229_t6.5s.png` 右下角目检确认原生白色长按进度圈内精准渲染 PC `[SPACE]` 键帽图标，随后成功跳过过场 |
| **Run D1** (`run_d1_icon_switch`) | `city_center` `Auto` 模式：KBM 开局内暂停 → `PAD_ACTIVE` + `AutoScript A/RB` 进大地图 → KBM 按 `Q` 切页 | PRE `0.03 ms` / POST `0.02 ms` PASS，`ExitCode=0`，`d3d12_errors=0` | `device_switch #1: KBM -> Gamepad` / `#2: Gamepad -> KBM`（`icons=(pc:12, xbox:8, sw:2, mode:auto)`）；3 张 1440p 截图并排目检：① 暂停态右上 `[F8] PC CONTROLS & KEYBINDS` + 右下 PC `[R]/[ENTER]/[BKSP]`；② 切手柄后大地图顶栏 `[LB]/[RB]` + 右下 Xbox `[LS]/[RS]/[X]/[A]/[B]`；③ 按 `Q` 切回键鼠后右下立即恢复 PC `[BKSP]` |
| **Run E** (`run_e_perf_1440p_city_move`) | **AGENTS §4 稳态基准 + `GTA6_AUTO_SCRIPT` 非回归**：`2560×1440` 1:1 解锁、`city_center_move.txt`、`ProfileOn=0`、`GTA6_KBM_DIAG=0`、`t_settle=2.0..32.0s` | PRE/POST `0.02 ms` PASS，`ExitCode=0`，`missing_sidecar=0`，`d3d12_errors=0`，`RENDER_1TO1_VERIFY` 全 1:1（`sub_2_3=0`） | `n=1,730` 帧：**均帧 `17.34 ms/f (57.66 fps)`**（`p50=17.11 ms`, `p90=20.83 ms`, `p99=26.03 ms`, `1% low=29.71 ms / 33.65 fps`, `>33.3ms=3`, `>50ms=0`）；搬运全零：`upring=0.0M (w=0/wt=0)`, `big0_cp=0.00M/f (0fl)`, `reup=0/0.0ms`, `nat_desc=(0,0,unres=0)`, `dc=0/0.0ms`；`.g6in v2` (`170,192 B`) 零回归 |

- **关键截图证据路径（`<repo>-kbmfull\build\runs\kbm_full\`）**：
  - 3D 交互 / 武器轮 / 大地图：`run_a_openworld\captures\{out_f21704_t34.2s,out_f21922_t38.1s,out_f22701_t49.1s}.png`
  - 载具教学框 / 鼠标自由视角与自动回正：`run_b_vehicle\captures\{out_f19829_t30.7s,out_f20182_t37.5s,out_f20300_t40.0s,out_f20556_t45.7s}.png`
  - `F8` 原生控制与键位 UI：`run_c1a_f8_rebind\captures\{out_f19143_t29.4s,out_f19320_t32.4s}.png`
  - 过场长按进度圈 PC `[SPACE]` 键帽：`run_c2_cutscene_skip\captures\out_f15229_t6.5s.png`
  - 局内暂停 `[F8]` 提示条与 PC ↔ Xbox 实时切换并排对比：`run_d1_icon_switch\captures\{out_f22130_t32.6s,out_f22491_t35.6s,out_f22779_t38.3s}.png`

### 8.3 可见桌面手测清单（`Play_User.bat`）与如实说明
- **需在可见桌面手测确认**：
  1. 实体高频鼠标（125/1000 Hz）3D 捕获锁定（`ClipCursor` + 隐藏光标）以及进入暂停 / 大地图 / 手机 / 武器轮 / `F8` 界面 / `Alt+Tab` 切窗后光标立刻释放、点回 3D 重新锁定且零甩尾；
  2. 真实鼠标点击与滑条拖拽操作 `F8` 界面、现场按任意键/鼠标侧键/滚轮完成实时改键与冲突互换，以及 `Play_User.bat` 重启后生效；
  3. 实体鼠标在大地图中直接移动光标、左键拖拽平移、滚轮缩放、左键设标；
  4. 汽车、摩托、船、飞机/直升机、潜水艇、跳伞、自行车的 `WASD` 渐进转向/油门、`Numpad 4/6/5/8` 滚转/俯仰、`H` 短按大灯与长按车顶、载具鼠标自由观察与自动回正手感；
  5. 实体 XInput 手柄与键鼠快速交替操作时的图标热切换与零冲突。
- **如实边界**：① 本轮性能回归在 `city_center_move` 单路线 30 s 实测均帧 `17.34 ms/f (57.66 fps)`，尚未达 AGENTS §4 终极全 7 路线 `≤16.67 ms/f (≥60 fps)` 目标（属于整体图形优化线，键鼠模块本身零新增运行时搬运或帧耗时退化）；② `data.rpf` 离线烘焙了 PC 图标，合入 `master` 时同步执行一次 `rpf9_cooker cook-input-icons` 并刷新 `pc_rpf9_signatures.tsv` 即可，无需重建任何 `.g6rg` 几何侧车或着色器/PSO 缓存。

---

## 9. 键鼠设置并入游戏原生设置页、彻底去掉 `F8` 叠加层（`feat/kbm-full`，RX 9070 Runs S1–S3 全量验收）

- **目标与回滚点**：彻底删除自绘 D3D12 `F8` 覆盖层与暂停 `[F8]` 提示条，将全部键鼠参数与实时改键原生集成至 GTA VI 自身 `设置 → 控制方案`（主菜单设置与局内暂停设置共用 `SettingsMenuDataProvider`）；回滚 tag `pre-native-settings-ui` = `e01953f`（未合入 `master`，未推送，未触动主仓与原盘）。
- **核心架构与改动清单**：
  1. **删除桥/自绘覆盖层（`删除代码` / `原生后端` / `平台服务`）**：
     - 永久删除 [`runtime/native/src/kbm_menu.rs`](../../runtime/native/src/kbm_menu.rs)（`68,152 B`），从 `runtime/native/src/{lib.rs,present.rs}` 移除 `mod kbm_menu`、`VK_F8` 热键、`WM_APP_KBM_MENU_SET`、`CAP_REASON_KBM_MENU` 与绘制调用；从 `runtime/platform/src/{pc_kbm_icons.rs,pc_kbm.rs}` 及 `gta6_platform.def` 移除 3 个 F8 UI 导出与 `MenuF8` 状态。全仓 `runtime/` `F8` 覆盖层残留为 `0`。
  2. **游戏原生设置页后端（`平台服务` / `EXE 改写`）**：
     - 新增 [`runtime/platform/src/pc_settings_ui.rs`](../../runtime/platform/src/pc_settings_ui.rs)（+14 项 `gta6_platform.def` 原生导出），在 `tools/pe_relinker/src/main.rs` 新增 27 处构建期 5 字节 `CallExport`/`TailJumpExport` 直接调用点补丁（总补丁 `1,369` 条，0 `.rdata`/LEA 间接引用）：
       - `CText::Get (0x00b85cf0)`：`0x00b856a4`/`0x010fbf9b`/`0x0375e66f`/`0x0375e692`（不相交哈希段 `0x7F00_0001..=0x7F0F_FFFF` 提供实时 UTF-8 中文标题与右侧 `InfoPanel` 说明，无需改写 `data.rpf` 文本表，交替相位哈希触发 `fwui` 原位刷新零滚跳）；
       - `DP_PopulateCat (0x0239d1b0)`：`0x0239d19e`/`0x023acf93`/`0x023ad0ff`/`0x023ad1a5`；`ItemSrc_Populate (0x0239d470)`：`0x0239d3de`/`0x023aceb5`/`0x023acf63`；
       - `OnRadioPressed (0x023accd0)`：`0x02350cd9`；`RestoreSingle (0x023a70b0)`：`0x0131d0a3`/`0x02350c98`；`RestoreAll (0x023a6f10)`：`0x0131d0b3`；
       - `HasUnapplied_DP (0x0239abd0)`：`0x0239d185`/`0x027d91e7`；`HasUnapplied_Gen (0x022476b0)`：`0x027d9434`；
       - `ApplyControlScheme (0x023a5ed0)`：`0x0131d0ff`；`RevertControlScheme (0x023a71c0)`：`0x0131d0d5`；`CommitGeneralSettings (0x023a5a50)`：`0x0131d0f1`/`0x023a59eb`；`RestorePreviousSettings (0x023a7180)`：`0x0131d0c4`；`ApplyDisplaySetting (0x023a7250)`：`0x0131d149`；`DP_Close (0x023a5b90)`：`0x0185d4c4`/`0x02350fc9`。
     - **交互与布局**：在原生 `设置 → 控制方案`（`ControlsSetting = 0x1b243adf`）顶部插入第 0 组原生 `RadioToggle` **输入设备**（`手柄` / `键盘鼠标`）：
       - 选 `手柄`：保留原版 8 套 Xbox 控制方案与右侧 Xbox 手柄键位图（并在 `pc_kbm_icons.rs` 中保持手柄图示数字令牌 `INPUT_<n>` 为真实 Xbox 键帽，同时底栏导航保持 PC 键帽）；
       - 选 `键盘鼠标`：隐藏手柄图（`ControlConfigVisible=false`）、切标准列表布局（`0xe4df46d5`）并启用原生右侧 `InfoPanel`，按原版 Rockstar 反射结构（`offset_of!` 单测强校验，Rust 自管无锁释放）构造原生 `FloatSlider`×3（步行/瞄准/驾驶灵敏度 `1..=100`）、`Toggle`×1（反转鼠标 Y 轴）、`RadioToggle`×3（按键提示图标：`自动切换` / `始终显示 PC 键鼠图标` / `始终显示 Xbox 手柄图标`）、5 大分组 76 项实时改键行（共 9 组 / 87 项设置 / 105 行，支持键盘/鼠标键/滚轮捕获、120ms 防误触 + 180ms 退出护盾、`ESC` 取消不退设置页、`DEL` 清除、同类别冲突自动交换、原生 `X` 单项恢复默认、原生 `长按 Y` 全部恢复默认）及显式 `应用并保存` / `恢复默认` 行，并与原生未保存修改退出确认弹窗（`更改控制方案?`）无缝衔接，原子落盘 `%LocalAppData%\doomsday\kbm_config.json`（镜像 `kbm_prefs.txt`）。
  3. **真卡实测中发现并彻底修复的 4 项引擎级问题**：
     - **重入锁死锁修复**：`gta6_pc_settings_item_src_populate` 先在锁内构造 Rust-owned 条目与 `GroupPlan`，**释放 `SETTINGS_STATE` 锁后再调用 RAGE `fwui` 接口**，彻底消除 `finalize_item_source_counts` 回调 `CText::Get` 时的同线程自死锁；
     - **RAGE 历史环形缓冲长按修复（`pc_kbm.rs`）**：反汇编 `step_tick (0x00a04c00)` → `0x00a04d40` / `0x00a04ed0` 与 `IsHeldForDuration (0x043a2560)` 证实原实现先 `step_tick` 再 `write_val` 会每帧插入 `0.0` 撑爆历史环导致长按进度无法达标；改为在 `step_tick` 前直写 `channel+0x10/+0x14` 待提交槽，使所有原生持续长按进度环（`是 (长按 ENTER)` `670`、`全部还原 (长按 Y)` `399`、`跳过过场 (长按 SPACE)` `39`）100% 正常工作；
     - **模态确认弹窗动作绑定（`pc_kbm_config.rs`）**：补齐 `M+0x2530..0x2540` 模态确认框原生动作 `670`（`ENTER` 确认）、`671`（`ESC`/`BKSP` 取消）、`672..674` 及暂停 `摄影工坊` `413`（`R`/`F6`）；
     - **中文缺字与 3D 捕获复位**：将 GTA VI 中文字库缺失的 `「」` 全部替换为实测清晰的 `“”`，并在 `pc_kbm.rs` 增加 `auto_close_on_world_resume()` 兜底确保返回 3D 后 `cap=1(3d_active)` 必定恢复。

### 9.1 门禁、单测、重链接与架构守卫
- **Rust 单测全绿**：`gta6_platform 28/28`（含 `pc_settings_ui` 4 项反射偏移/分段文本/暂存回滚单测）、`gta6_native 56/56`、`pe_relinker`、`rpf9_cooker 46/46`；`run_launcher_tests.ps1` **`233/233 PASS`**（`HIDDEN_DESKTOP_VERIFIED=2/2`）。
- **2-pass 确定性重链接**：`pe_relinker` 2-pass 一致 **`SHA256 = 1093F793C5681780B0AF7C8297757FF1A736BD81C366DFD61AA33CF6424F013D`**（`1,369` 条补丁）。
- **离线 PC 图标验证**：`rpf9_cooker verify-input-icons assets\data.rpf` → `xbox_icons=38 pc_icons=100 total_sprites=238`。
- **Wave32 WARP 75s Debug+GBV 门禁（死锁修复后）**：**`ExitCode=0, D3D12_DEBUG_SUMMARY total=0 distinct_ids=0`**，`WinSta0\gta6-bench (HDESK+PEB)`，`WARP_ONLY=False`。
- **架构守卫**：`python tools/arch_guard/bridge_guard.py --check-inventory` → **`EXIT 0`**（`4B 351 / 5B 1369`）；`--report`：`runtime/` 总行数 **`103,858`**（`minidump.rs=183, native=83,109, platform=20,566`），**桥特征标记总数 = `5`**（`DepthUavBlitter: 5`，零新增），`subst=0`，Xbox 导出 `0`，`R2 剩余=2`。

### 9.2 RX 9070 真卡端到端验收（Runs S1–S3，全经 `queue.ps1 -Owner kbmfull` + `WinSta0\gta6-bench HDESK+PEB`）

| 趟次 | 场景与验证点 | 体检与退出 | 核心日志与目检证据（共 18 张 2560×1440 截图全目检） |
|---|---|---|---|
| **Run S1** (`run_s1_native_settings_e2e`) | 零 `ioPad`：暂停无 `[F8]` → 原生 `设置 → 控制方案`（手柄图真实 Xbox 键帽）→ 切 `键盘鼠标` → 调步行灵敏度（+5→`17`）、切换反转 Y、切 `PC` 图标 → 滚至 `跳跃 / 攀爬` 实时捕获改绑为 `B`（与 `112` 互换）→ `ESC` 弹原生 `更改控制方案?` → 长按 `ENTER` 约 `1.55s` 确认落盘 → 回 3D 验 `SPACE` 失效/`B` 跳跃且捕获恢复 | PRE/POST `0.02 ms` PASS，`ExitCode=0`，`missing_sidecar=0`，`d3d12_errors=0` | `populate Controls mode=KBM groups=9 key_rows=76 rows=105 settings=87`；`rebind action_id=49 -> B (swapped=Some(112))`；`670:INPUT_WARNING_ACCEPT:105` 长按驱动原生白色进度环完成保存 `kbm_config.json`（`walk=0.170, drive=0.120, icons=pc, 49=B`）；`settings_auto_closed` → `cap=1(3d_active)`；3D 按 `SPACE` 未触发 `49`、按 `B` 触发 `49:INPUT_JUMP:20`；9 张截图零缺字框且目检 `out_f22403_t46.9s.png` 进度环填充清晰 |
| **Run S2** (`run_s2_persist_and_reset`) | 零 `ioPad` 冷重启加载 Run S1 `kbm_config.json` → 3D 直接按 `B` 跳跃 → 进原生设置页验证持久值（`17`/`5`/`12`/`[B]`）→ `ESC` 取消捕获留在设置页 → `DEL` 清除为 `[未绑定]` → `X` 单项恢复 `[SPACE]` → 长按 `Y` 唤出原生 `还原默认设置?` 并长按 `ENTER` 全部恢复默认并落盘 | PRE/POST `0.02 ms` PASS，`ExitCode=0`，`missing_sidecar=0`，`d3d12_errors=0` | 启动 `[KBM_CFG] loaded source=kbm_config.json ... walk=0.170 ... icons=pc`；3D 立即触发 `49:INPUT_JUMP:21`；`rebind cancelled action_id=49`；`rebind cleared action_id=49`；`398:INPUT_FRONTEND_X` → `restore_single action_id=49`；`399:INPUT_FRONTEND_Y:95` 弹 `还原默认设置?` → `restore_all_defaults (Controls/KBM)` → 原子写回默认值（`walk=0.070, aim=0.050, drive=0.070, inv_y=0, icons=auto, 49=SPACE`）；7 张截图全目检无瑕 |
| **Run S3** (`run_s3_perf_1440p_city_move`) | **AGENTS §4 稳态基准 + `GTA6_AUTO_SCRIPT` 非回归**：`2560×1440` 1:1 解锁、`city_center_move.txt`、`ProfileOn=0`、`GTA6_KBM_DIAG=0`、`t_settle=2.0..32.0s` | PRE/POST `0.02 ms` PASS，`ExitCode=0`，`missing_sidecar=0`，`d3d12_errors=0`，`RENDER_1TO1_VERIFY` 100% 1:1（`sub_2_3=0`） | `n=1,670` 帧：**均帧 `17.97 ms/f (55.65 fps)`**（`med=17.66 ms`, `p90=22.14 ms`, `p99=29.12 ms`, `1% low=32.56 ms / 30.71 fps`, `>33.3ms=5`, `>50ms=0`）；搬运全零：`upring=0.0M (w=0/wt=0)`, `big0_cp=0.00M/f (0fl)`, `reup=0/0.0ms`, `nat_desc=(0,0,unres=0)`, `dc=0/0.0ms`；2 张 3D 截图清晰无异常 |

- **关键截图证据路径（`<repo>-kbmfull\build\runs\kbm_native_settings\`）**：
  - 暂停无 F8 / 原生控制方案手柄图 / 键鼠页滑条与开关 / 实时改键捕获与冲突交换 / 原生退出确认框与长按进度环：`run_s1_native_settings_e2e\captures\{out_f21233_t29.2s,out_f21577_t32.7s,out_f21704_t34.9s,out_f21953_t39.2s,out_f22096_t41.7s,out_f22167_t42.9s,out_f22249_t44.3s,out_f22332_t45.7s,out_f22403_t46.9s}.png`
  - 冷重启持久值 / `ESC` 取消捕获 / `DEL` 清除 / `X` 单项还原 / 长按 `Y` 全部还原确认框与还原后界面：`run_s2_persist_and_reset\captures\{out_f22481_t36.0s,out_f22693_t39.6s,out_f22794_t41.3s,out_f22900_t43.1s,out_f22977_t44.4s,out_f23154_t47.4s,out_f23319_t50.2s}.png`
  - 1440p 1:1 稳态性能回归 3D 画面：`run_s3_perf_1440p_city_move\captures\{out_f21442_t29.3s,out_f22401_t46.3s}.png`

### 9.3 更新后的可见桌面手测清单（`Play_User.bat`）
1. 进主菜单或 3D 局内按 `ESC` 打开暂停菜单：确认无任何 `[F8]` 自绘横幅，按 `F8` 无反应；
2. 进入 `设置 → 控制方案`：确认顶部出现 `输入设备（手柄 / 键盘鼠标）`，选 `手柄` 时右侧 Xbox 手柄键位图完整显示真实 Xbox 图标；
3. 选 `键盘鼠标`：确认隐藏 Xbox 手柄图、显示原生右侧说明栏；用方向键或鼠标拖动 3 条灵敏度滑条、切换 `反转鼠标Y轴`、切换提示图标模式，点击/回车任一改键项测试实时按键/鼠标侧键/滚轮绑定、`ESC` 取消、`DEL` 清除、`X` 单项还原、长按 `Y` 全部还原；
4. 按 `ESC` 退离设置页触发原生 `更改控制方案?`：分别测试按 `ESC`（否，放弃修改）与长按 `ENTER`（是，保存至 `%LocalAppData%\doomsday\kbm_config.json`），关闭并重开 `Play_User.bat` 确认改键与灵敏度持久生效；
5. 实体 125/1000 Hz 鼠标 3D 捕获锁定、大地图光标/拖拽/缩放、全载具渐进与自由观察、与实体 XInput 手柄交替热切图标。

---

## 10. 2026-12-23：`部分场景按键无反应.zip` 根因修复、固定镜头误判暂停修复与电视 `Esc` 长按/短按分离

### 10.1 `部分场景按键无反应.zip` 根因定位
结合玩家回报日志（`部分场景按键无反应.zip`，含公寓电视/物品检查等 `[F] 检查`、`(F) 检查箱子` 场景）与只读 `data.rpf` 全动作表交叉核查，锁定**三层叠加根因**：
1. **命名与未命名脚本/情境/小游戏动作漏绑**：`pc_kbm_config.rs` 仅绑定了主干通用动作，缺失一批命名脚本/情境/交互/小游戏/菜单动作（`85, 124, 406..408, 530, 535, 547, 588, 667, 701..715, 725, 729..733, 749..750, 753..757, 797, 799..800, 803..810, 824, 827..829, 834, 847..848`）、脚本摇杆轴 `697..700`，以及大量 `data.rpf` 中仅按手柄键位标记、无英文符号名的 `P` 类脚本/物品检查/轮盘动作（例如 `677` 对应检查 `[F]` / Xbox `Y`）。
2. **固定镜头交互场景被误判为局内暂停菜单（锁死 `World3D` 按键）**：原 `in_game_pause_open` 仅凭 `cam_idle_ticks >= 3`（轨道相机 `camOrbitOrientationComponent::Update` 停止步进）即判定暂停打开。公寓看电视、照片/箱子近距离检查等固定镜头脚本同样会暂停轨道相机，但游戏仿真时钟仍在运行；误判为 `pause_open = true` 后触发 `ContextGate::World3D` 拦截，导致玩家在场景内按键全部无响应。
3. **电视等界面“长按 `Esc` 退出”与局内暂停菜单冲突**：旧绑定将 `Esc` 同时直连 `394 INPUT_FRONTEND_PAUSE` 与 `460 INPUT_QUIT` / `650 INPUT_MINIGAME_QUIT` / `831 INPUT_VEH_RACE_QUIT`。在 3D 电视/小游戏场景中按住 `Esc` 时，首帧立刻发射 `394` 弹出局内暂停菜单，抢断长按退出。

### 10.2 纯原生修复方案（`runtime/platform/src/{pc_kbm.rs,pc_kbm_config.rs,pc_kbm_icons.rs}`）
1. **补齐全部命名与安全未命名 `P` 类动作**：补齐上述全部命名情境/脚本/小游戏/舞蹈/街机动作及 `697..700` 脚本摇杆轴（含 `pc_kbm_icons.rs` 图标解析）；新增编译期静态表 `UNNAMED_P_DIGITAL_FALLBACKS` 覆盖安全未命名 `P` 类脚本/交互/检查/轮盘/菜单动作（含 `677 -> F`，显式排除近战 `307/308/312/314/318..324`，`A` 键在 `World3D` 仅用 `KeyNoAlt(KEY_ENTER)` 防误触空格）；为 `460/650/831` 增加 `Backspace` 作为副键。
2. **修复 `in_game_pause_open` 误判（`eval_in_game_pause_open`）**：叠加真仿真时钟暂停条件 `game_clock_paused`——读取 `fwTimer` 锁存暂停标志（`0x0abb_e2e0` / `0x0abb_e2e1`）及 `RVA_GAME_TIME_MS`（`0x0abb_ef40`）连续 ≥ 3 tick 冻结（注：暂停时 `RVA_GAME_TIME_MS + 0x0c` 保留上一帧 `dt` 并不归零，故不依赖 `dt_game <= 1e-5`）。固定镜头交互时游戏时钟继续步进，`in_game_pause_open` 恒为 `false`，`World3D` 按键绝不锁死；真正打开暂停菜单时时钟停步，`pause=1` 与鼠标释放立即生效。
3. **`Esc` 长按退出 vs 短按暂停分离（`SharedKeyLogic::eval_esc_pause_vs_quit`）**：在 3D 中按住 `Esc` 立即向 `460/650/831` 及情境取消 `B` 输出；若按住时长 `>= 250 ms`（电视/小游戏长按退出），全程及松手均**绝不触发** `394 INPUT_FRONTEND_PAUSE`；若短按 `< 250 ms` 后松手，在松手时输出 2 tick `394` 脉冲打开局内暂停菜单；在暂停/地图/手机/设置/模态框（`671`）内按 `Esc` 关闭界面时抑制松手脉冲，确保绝不二次重开暂停。

### 10.3 单测与 RX 9070 实机验证
- **Rust 单测**：`cargo test --release --offline --locked -p gta6_platform` **`31/31 PASS`**（新增 `test_esc_hold_tv_quit_does_not_open_pause_and_short_tap_opens_pause`、`test_fixed_camera_scene_not_classified_as_pause_menu`、`test_contextual_script_and_unnamed_bindings_have_no_duplicates`）。
- **RX 9070 `living_room` 实测（`build/runs/r_mem_release_opt/after_opt/after_kbm_esc_verify_v2/`，PRE/POST HC `0.02 ms PASS`，`ExitCode=0`，`WinSta0\gta6-bench HDESK+PEB`）**：
  - `$1500:300:F`（`t=63.079s`）：成功触发 `150:INPUT_CONTEXT_Y`、`537:INPUT_INTERACT_LOCKON_Y`、`677:UNNAMED_Y`、`50:INPUT_ENTER` 等全部 `Y`/检查动作（15 ticks），无暂停误触；
  - `$3000:600:ESC`（`t=64.577s`，600ms 长按）：连续 37 ticks 发射 `460:INPUT_QUIT`、`650:INPUT_MINIGAME_QUIT`、`831:INPUT_VEH_RACE_QUIT` 与 `UNNAMED_B`，**`394:INPUT_FRONTEND_PAUSE` 触发次数为 `0`**，未弹暂停菜单；
  - `$6000:80:ESC`（`t=67.657s`，80ms 短按）：松手触发 `394:INPUT_FRONTEND_PAUSE`，`83 ms` 后 `ui_ctx` 立即切至 `pause=1 cursor=1 cap=0(pause)` 并加载暂停底栏 PC 图标（`Key_Backspace`/`Key_R`/`Key_Enter`）；
  - `$8500:80:ESC`（`t=70.506s`，二次 80ms 短按）：干净关闭暂停菜单并恢复 `pause=0 cap=1(3d_active)`，全程 `394:INPUT_FRONTEND_PAUSE` 严格保持 `2` ticks（关闭松手零重开）。
- **诚实边界**：自动化验证已覆盖公寓客厅 `living_room` 的动作派发、长按/短按分离与暂停开关闭环；具体公寓电视节目切换/箱子近景交互脚本的实机触控手感，仍待玩家在可见桌面对应存档点手测最终确认。

---

## 11. 2026-12-24：玩家 5 项键鼠反馈全量修复（`0.0.10` / 回滚 tag `pre-kbm-fix = 7ff5a97`）

基于玩家在 `0.0.8`/`0.0.9` 实机测试反馈与证据包 `<local-workspace>/证据_键鼠反馈_20261224\键鼠反馈.zip`（含 `doomsday_native.log`、F9 截图与录像）及 `game_scarlett_master.exe` / `data.rpf P`（默认预设 `0xf130222b`）只读反汇编，定位并纯原生修复全部 5 项问题（零运行时转发/模拟桥、零新增桥标记、零叠加层 UI）：

### 11.1 五项根因与纯原生改动
1. **家里长按 `Esc` 关电视误触发「休息」冲突**：
   - **根因**：`data.rpf P` 核验 `460 INPUT_QUIT` 原生携带 `1000ms` 长按修饰符（`0xff7a7cb6`），此前 `pc_kbm.rs` 第 1 帧就提前发射 `460` 并同时向全部 `UNNAMED_B`、`650`、`704`、`397/426/387` 广播，且无「上下文切换后必须松手」锁存，导致关电视后继续按住 `Esc` 溢出触发「休息」；此外 `UNNAMED_B` 误混入 `123`（L3 100ms）、`172`（X）、`833`（A），且 `831`（Y）误绑 `Esc`。
   - **修复**：新增 `EscContextSig` / `EscDispatchInputs` / `EscDispatchOutput` 与 `SharedKeyLogic::eval_esc_dispatch()`（`ESC_B_HOLD_START_MS=120`, `ESC_HOLD_THRESHOLD_MS=250`, `QUIT_460_HOLD_MS=1000`）；固定镜头下优先 `650` 而不广播 `UNNAMED_B`；一旦激活上下文签名发生切换（如电视关闭后暴露休息提示）立即置位 `esc_b_require_release` 阻断后续所有 B/460/650/704 直到物理松手；保留短按 `Esc` 暂停（`394`）与菜单取消；将 `831` 改回 `F`/`Backspace`、`211` 绑定为命名 `R`，并全量修正 `UNNAMED_P_DIGITAL_FALLBACKS` 中错位映射（`LB↔RB`、`LT↔RT`、`L3↔R3`、`X`-in-`A` 与 `123/172/833/299/683/836`）。
2. **撬锁（Lockpick）与 3. 偷车点火（Car Hotwire / 搭线启动）键鼠统一「按住涨 / 松开落」**：
   - **反汇编定位**：小游戏类 vtable `0x064b6000`（`ctor 0x036f12b0`、`Update 0x036f1970`、`ReadSticks 0x036f1e10` @ `0x036f1a1a`、`UpdateSweetSpotAndProgress 0x036f2920`、`0x036f35e0`/`0x036f36b0`），单摇杆（`0x5fb136b9`）与双摇杆（`0x5ae93154`）共用同一入口；IAT 实证角度约定 `x = -mag * sin(angle), y = +mag * cos(angle)`（`mag >= 0.9375`）。此前 `351..354`/`840..841` 键鼠完全未绑定。
   - **纯原生实现**：遵守玩家方案，**仅实现唯一一套「按住涨 / 松开落」单一进度模型**（不做鼠标拖拽模拟摇杆，不做点按切档模式）。新增 `LockpickHoldGauge`（`LOCKPICK_RISE_PER_SEC=0.50`、`LOCKPICK_FALL_PER_SEC=0.38`）与原生导出 `gta6_pc_kbm_lockpick_read_sticks`（`gta6_platform.def:177` + `pe_relinker` `kbm_lockpick_read_sticks_0x36f1a1a` @ `0x036f1a1a`，总补丁 `1,394`）：先调用原 `0x036f1e10`，若实机 Xbox 手柄有输入（`mag > 0.05`）100% 透传原手柄单/双摇杆行为；键鼠下按住 `LMB` / `Space` / `Enter` 进度稳定上涨、松开稳定回落，自动映射至当前阶段有效弧段并驱动 RAGE 原生甜区与 HUD；同步 `pc_kbm_icons.rs` 将 `351..354`/`840..841`/`INPUTGROUP_LOCKPICK_*`（含哈希 `0xc5d72e5d`/`0x4f6b0e92`/`0x54be5b81`）显示为 `[LMB]`，并绑定 `357`/`358`（`A/D`, `W/S`）。
4. **来电横幅等场景按键失灵**：
   - **证据与根因**：反馈视频与 `doomsday_native.log`（`L2028..2132`）及 F9 截图实证：驾驶中途弹出 `兰迪 来电......` 通知横幅时，`is_phone_ui_active()` 仅查 `is_ui_component_open(HASH_UI_CELLPHONE)` 触发 `capture=0 cursor=visible reason=phone`，进而被 `EvalCtx::allows()` 拦截全部 `World3D`/`World3DVehicle` 键鼠驾驶与视角长达 `15.8 s`。反汇编 `0x023bf947..0x023bf98d` 证实 RAGE 自身按 `0x006affb0(UI_APP_MGR, HASH_UI_CELLPHONE) != 0x4aa67983` 判定真实交互手机状态。
   - **修复**：`is_phone_ui_active()` 改为双条件 `is_action_enabled(375) && get_ui_component_state(RVA_UI_APP_MGR, HASH_UI_CELLPHONE) != 0x4aa67983`；从 `EvalCtx::allows()` `blocking_ui`、`evaluate_mouse_capture()` 与 `camera_look_update` `look_blocked` 中移除 `phone_open`（仅在交互手机打开时将 LMB/RMB 武器攻击让位给手机确认/取消）；在全部失焦/最小化消息中复位 `SharedKeyLogic` + `LockpickHoldGauge` 状态机，并在 `process_wm_input()` 补齐 `GetForegroundWindow() == hwnd` 焦点自愈；修复 `present.rs` `WM_SIZE` 最小化释放原因码。
5. **`TAB` 武器转盘把鼠标光标拉到前台**：
   - **根因**：`evaluate_mouse_capture()` 在 `wheel_open` 时返回 `should_capture=false`，导致 `present.rs` 释放 `ClipCursor(NULL)` 并 `ShowCursor(1)` 显示系统箭头；同时 `camera_look_update` 先消费了 Raw Input 鼠标增量。
   - **修复**：`evaluate_mouse_capture()` 在 `wheel_open` 返回 `should_capture=true, reason_code=CAP_REASON_WHEEL (9), reason_name="wheel_active"`，保持 OS 光标隐藏且锁定窗口内；`gta6_pc_kbm_camera_look_update()` 在 `is_wheel_menu_active()` 时直接返回不消费鼠标增量，由 `WheelRadialSelector` 独占 100% 相对鼠标位移；`WHEEL_WAS_ACTIVE` 在关闭 `TAB` 当帧排空 1 次残留增量实现零镜头甩动。

### 11.2 验证结果（全部 `WinSta0\gta6-bench HDESK+PEB`）
- **单测与静态门禁**：`gta6_platform 40/40 PASS`（+3 新单测覆盖全部 5 项）、`gta6_native 86/86 PASS`、`pe_relinker 33/33 PASS`（2-pass 确定性一致 `863F5614...2CB5`，`1,394` 补丁）；`bridge_guard.py --report --check-inventory exit 0`（`runtime/ 115,850` 行，桥标记 **`5`** [0 新增]，`4B 355 / 5B 1394`）；Wave32 WARP 75s Debug+GBV `ExitCode=0 / D3D12_DEBUG_SUMMARY total=0 / DESC_UNALIGNED srv=0 uav=0`。
- **RX 9070 1440p 实机验证（`build/runs/r_010_kbm_fix/`，PRE/POST HC `0.02–0.03 ms PASS`、`d3d12_errors=0`、搬运全 `0`）**：
  - `kbm_fix_3d_living_room`：进 3D 立即 `phone=0 cap=1(3d_active)`（零 `phone=1` 误锁）；`TAB` 全程保持 `wheel=1 cursor=0 cap=1(wheel_active)` 从未释放捕获或显示系统光标；`1200ms` 长按 `Esc` 在 `+137ms` 启动 `650`/`UNNAMED_B`、在 `+1021ms` 精准发射 `460 INPUT_QUIT` 且 `394=0`；`80ms` 短按 `Esc` 开关暂停菜单闭环（`394=2` ticks 零二次重开）；`FOCUS_LOSS`→`no_focus`→`FOCUS_GAIN`→`3d_active` + `W` 恢复正常。
  - `kbm_fix_wheel_mouse`：发送 3D `MOUSE(120,-40)` → `TAB` 内 `MOUSE(260,-100)` → 关 `TAB` 后 `MOUSE(80,20)`，日志实证 `sum_dx=200 (120+80)`、`sum_dy=-20 (-40+20)`、`773/774` & `13/14` 收到 `76` 次鼠标轮盘写入（峰 `0.94/0.37`），`TAB` 内鼠标 100% 进轮盘、`0 px` 泄漏到视角、关闭零甩动、全程 `capture=1 cursor=hidden`。
  - `kbm_fix_newgame_mom`：`"是为了我妈才偷的"` 在 `t=51.0s` 画面完好、`3/3` PNG `magenta=0`，3D 稳态 `14.66 ms/f (68.22 fps)`；`kbm_fix_r18_city_walk`：1440p 30 s 稳态 **`18.18 ms/f (55.01 fps, 1% low=28.07 ms, >33.3=0)`**，零性能退化。
- **诚实边界**：公寓真看电视/休息现场、真实撬锁门锁与偷车搭线点火任务段、真实来电语音驾驶及实体鼠标 TAB 轮盘手感，仍待玩家在可见桌面对应存档点手测最终确认。

---

## 12. 2026-12-24（第 4 轮 / `fix/kbm-bindings` 分支）：手机 `Backspace` 返回失效根治、吃苹果提示 `↑` vs `E` 错位根治与全量提示↔键位单一真源审计

基于玩家实测反馈（① 手机界面右下角显示 `BKSP` 返回但按 `Backspace` 完全无反应，无法逐级返回和退出；② 吃苹果等场景屏幕提示按 `↑` 但按 `↑` 无反应、实际按 `E` 才生效）与只读 `game_scarlett_master.exe` / `data.rpf`（`input_icons.gfx` 原始 38 个 `Main_Button_4..59` 矢量精灵渲染、`P.bin` 标准预设 `0xf130222b` 与 `M.bin` 全量 858 动作）交叉取证，在独立工作树 `<repo>-kbmfix`（分支 `fix/kbm-bindings`，基于 `7068053`）落地纯原生修复（零运行时转发/翻译桥、零新增桥标记、零叠加层 UI、手柄原始逻辑 100% 透传不动）。

### 12.1 两大根因实锤证据
1. **手机 `Backspace` 返回失效（`3209e2a` 引入的三连根因）**：
   - `375 INPUT_CELLPHONE_CANCEL` 在 GTA VI v1.0.2.1 中彻底废弃（`PC_ACTIONS.tsv:377` 为 `P=-, M=-`，`.text` 零引用 `0xdd833287`/`0x43d3b373`）；
   - `is_phone_ui_active()`（`pc_kbm.rs`）此前门控于 `is_action_enabled(375)`，导致 `phone_open` 恒为 `false`，进而让 `Esc` 误弹暂停且手机内 `LMB`/`RMB` 让位失效；
   - 手机及 80+ 局内菜单实际使用 `426 INPUT_GAME_MENU_CANCEL`（及 `397`/`387`），`pc_kbm.rs` 将其全部截流给 `eval_esc_dispatch()`，但该函数仅在 `blocking_ui || cursor_ui` 为真时才发射 `emit_ui_cancel`——`phone_open` 恒为 `false` 导致 `Backspace` 在手机及全部非暂停 3D 局内菜单（衣柜/商店/ATM/检查）均无法发射 `426`/`397`/`387`。
   - **纯原生修复（`pc_kbm.rs`）**：新增纯函数 `eval_phone_ui_active(comp_open, comp_state)`，使 `is_phone_ui_active()` 严格按 RAGE 原生 `0x023bf947..0x023bf98d` 判定 `is_ui_component_open(RVA_UI_APP_MGR, HASH_UI_CELLPHONE) && get_ui_component_state(...) != 0x4aa67983`（保留 `0x4aa67983` 被动来电横幅不阻断驾驶/视角，同时在真实手机主页与子页返回 `true`）；在 `EscContextSig` 新增 `en_ui_cancel`（`is_action_enabled(426) || is_action_enabled(397)`），使纯 `Backspace`（`!esc_b_started_by_esc`）在手机与全部非暂停 3D 局内菜单中均发射 `emit_ui_cancel`（且具备上下文切换后必须松手锁存），不干扰 `Esc` 短按暂停（`394`）或长按 `Esc` 电视→休息分离。
2. **吃苹果提示显示 `↑`、按 `↑` 无反应、实际按 `E` 才生效（双重错配根因）**：
   - **单一真源断链**：`pc_kbm_icons.rs::resolve_pc_icon_for_action_id()` 此前完全忽略 `pc_kbm.rs::UNNAMED_P_DIGITAL_FALLBACKS` 中的 241 项未命名情境/交互动作（包含绑定到 `E` 的全部 16 项 `UNNAMED_RB`：`54, 60, 110, 126, 136, 305, 546, 549, 613, 640, 692, 693, 721, 737, 826, 854`），导致它们回退到 `pc_icon_id_for_xbox_fallback(orig_xbox_id)`；
   - **`pc_icon_id_for_xbox_fallback()` 13/38 个 Xbox `Main_Button_*` 编号整体错位**：直接从 `data.rpf/sub[513]/fi=2` 提取并渲染全部 38 个 `Main_Button_4..59` 矢量精灵并与 `.rdata 0x0619d150..0x0619d1bf`（`0x01b4e7c0`）交叉核验，证实 **`Main_Button_36` 是 `RB`（而非方向键上 `D-Up`）**，此前表把 `36` 错映为 `PC_ICON_UP (↑)`，导致所有未命名 RB 交互提示（吃苹果/咬一口/使用手持物品等）屏幕画 `↑` 而真实触发键是 `E`！同时发现并修正其余 12 处错位：`4=D-Up→UP`（原 RMB）、`5=D-Down→DOWN`（原 Q）、`6=D-Left→LEFT`（原 E）、`7=D-Right→RIGHT`（原 LMB）、`8/9/10/11=D-Pad→ARROWS`（原 UNBOUND/WASD/MouseMove）、`34=LB→Q`（原 TAB）、`35=LT→RMB`（原 ESC）、`37=RT→LMB`（原 RIGHT）、`38=Menu→ESC`（原 LEFT）、`39=View→TAB`（原 DOWN）。

### 12.2 全量提示↔键位一致性审计与闭环修复
1. **单一真源重构（`pc_kbm.rs` + `pc_kbm_icons.rs`）**：公开 `lookup_unnamed_fallback_cond(action_id)` 与 `resolve_action_id_from_handle(base, idx, hgen)`；`resolve_pc_icon_for_action_id_with_cfg(cfg, aid)` 成为全动作唯一真源，完整覆盖全部轴、共享键（`50/169`、`91/102/106/109/784/832`、`168/191/851`）、324 项 `cfg.digital` 及全部 241 项 `UNNAMED_P_DIGITAL_FALLBACKS`。
2. **`UNNAMED_P_DIGITAL_FALLBACKS` `738/747` 错归组与冲突修正（`pc_kbm.rs`）**：核查 `P.bin` 标准预设 `0xf130222b` 证实 `738`（`P+0x6b10`）与 `747`（`P+0x7830`）仅有 `LB (0x74a40aee)` 记录，原误放 `UNNAMED_RB (E)` 导致在 `M+0x06034` 与 `737 (RB)` 同键冲突；已迁至 `UNNAMED_LB (Q)`。
3. **封堵 EXE 最后 3 处未挂接动作句柄提示解析点（`pc_kbm_icons.rs` + `gta6_platform.def:178..179` + `pe_relinker/src/main.rs`）**：新增原生导出 `gta6_pc_kbm_resolve_handle_icon`（替 `0x01b4e3d0` 两处调用 `0x02260941` / `0x02271cf5`）与 `gta6_pc_kbm_resolve_handle_list_icon`（替 `0x022d9920` 于 `0x02271cd9` Case 0 `InputIconV2/Hint/Target`），通过 `RVA_ACTION_HANDLES (0x0ab7a320)` 反查动作 ID 并走单一真源解析 PC 键帽（总补丁 `1,394 → 1,397`）。
4. **`sync_derived_bindings` 改键镜像补全与原生设置页中文标签全量纠错（`pc_kbm_config.rs`）**：扩展 `mirror_pairs` 覆盖 `(77 → 101/147/153/533/535/542)`、`(168 → 191/851)`、`(397 → 426/387/375)`，确保改键同步刷新全部关联动作与图标；修正 `action_zh_label` 中 5 处错位载具/飞行标签（`162=车载瞄准`、`163=车载开火`、`164=车载装弹`、`167=车内低头躲避`，移除错标 `181=起落架`）、清理 7 个孤立 ID、补齐全部 26 项缺失 `user_visible` 中文标签。

### 12.3 单测、静态门禁、WARP 与 RX 9070 验证
- **Rust 单测全绿**：`gta6_platform 44/44`（+4 项穷举单测覆盖手机 `Backspace`/来电不阻断、38 项 `input_icons.gfx` 回退表全核验、全部命名+241 未命名动作单一真源一致性、全量 `user_visible` 中文标签）、`gta6_native 86/86`、`pe_relinker 33/33`、`rpf9_cooker 46/46`。
- **2-pass 重链接与架构守卫**：`pe_relinker` 2-pass 逐字节一致 **`SHA256 = A1B7B4A10B54F0EBAA4A5E32C999EFA25AA1E18844C27ED73F93A3877D1E89AE`**（`1,397` 补丁）；`bridge_guard.py --report --check-inventory` **`EXIT 0`**（`runtime/ 116,411` 行 [`minidump=183, native=91,778, platform=24,450`]，桥特征标记 **`5`** [`DepthUavBlitter: 5`, 0 新增]，`4B 357 / 5B 1397`，`subst=0`，Xbox 导出 `0`，`R2=2`）。
- **Wave32 WARP 75s Debug+GBV 门禁（`WinSta0\gta6-bench HDESK+PEB`）**：**`ExitCode=0`**（`Frame #5400`, `d3d12_errors=0`），`DESC_UNALIGNED_STRUCT_SUMMARY: srv=0 uav=0`，**`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`**。
- **RX 9070 真卡验证（`build/runs/r4_kbmfix/`，全部经 `queue.ps1 -Owner kbmfix` + `WinSta0\gta6-bench HDESK+PEB`）**：
  - `kbmfix_r4_phone_bksp`（1080p，零手柄 `GTA6_AUTO_SCRIPT=""`，PRE/POST HC `0.02 ms PASS`，`ExitCode=0`，`d3d12_errors=0`）：`UP` 打开手机实证 `ui_ctx phone=1 (raw=1 st=0xc44a10d7)`；新句柄挂钩首次真卡命中 `handle(567,2)->427 Key_X`、`handle(597,2)->425 Key_Enter`、`handle(95,2)->426 Key_Backspace`，截图 `out_f24428_t32.2s.png` 目检右下角清晰显示 `提醒事项 [X] / 选择 [ENTER] / 退出 [BKSP]`；手机内按 `ESC` 直接关闭手机不弹暂停（`394=0`，`out_f24655_t35.5s.png`）；3D 短按 `ESC` 开暂停（`394=2`，`out_f25007_t39.2s.png`）+ `BACKSPACE` 关闭暂停（`out_f25316_t42.5s.png`）；`TAB` 转盘 `wheel=1 cap=1(wheel_active)` 且显示 `[E]`/`[LMB]`/`[RMB]`（`out_f25433_t44.5s.png`）。
  - `kbmfix_r4_living_room`（1080p，零手柄，PRE/POST HC `0.02 ms PASS`，`ExitCode=0`，`d3d12_errors=0`）：公寓客厅 `living_room`（`out_f23733_t23.1s.png`）`1250ms Esc` 长按非回归（`650`/`UNNAMED_B` 60 ticks + `460` 2 ticks，`394=0`），`E/F/Q/R` 全量派发正常，`12.97 ms/f (77.12 fps, 1% low=19.03 ms, >33.3=0)`，搬运全 `0`。
  - `kbmfix_r4_r18_city_walk_1440p`（2560×1440 1:1 解锁，`GTA6_AUTO_SCRIPT` 共存，PRE HC `0.02 ms PASS`）：因 `teleport_presets.tsv` 无 `r18_city_walk` 预设跑满 `180s`（`t_anc=0..137.50s` 共 10,455 帧 3D、`d3d12_errors=0`、搬运全 `0`：`upring=0.0M`, `big0_cp=0.00M/f`, `reup=0`, `nat_desc=(0,0)`, `dc=0`；兰托岛 30s 稳态 `t_anc=30..60s` `19.53 ms/f [51.20 fps]`、`60..90s` `19.54 ms/f [51.19 fps]`、`sampled_1f >33.3=0`）。但 `180.023s` 退出阶段遭遇 `pc_bink.rs:293` 关机竞态 panic 及 `run_teleport_run.ps1:337` `Terminate(0xDEAD0700)` UInt32 强转异常，紧接 POST `gpu_healthcheck 100` 触发 `hard self-kill timeout after 1500ms` 失败。**严格按 `AGENTS.md §6.2 / §6.5` 立即停用真卡并等待用户重启**；待重启体检通过后再补跑手机子页 `BACKSPACE` 逐级截图、`city_center` 1440p 稳态与 `"是为了我妈才偷的"` 固定回归帧。
- **诚实边界**：手机子页 `BACKSPACE` 逐级返回现场截图、吃苹果/手持消耗品实景交互（验证显示 `[E]` 而非 `↑` 且按 `E` 生效）、以及上述重启后待补跑的两趟 1440p 真卡回归，待玩家重启/可见桌面手测确认。

---

## 13. 2026-12-25（第 5 轮 / `fix/kbm-sleep-billiards` 分支）：非暂停 3D 局内菜单门控修复（睡觉 `X` 等）与台球瞄准轴 + 通用鼠标增量→模拟轴通路

基于上一轮诊断基线 `fd9045b`（回滚 tag `pre-kbm-sleep-billiards-fix`）与只读 `data.rpf` `P.bin`（标准预设 `0xf130222b`）/`M.bin` 核查，在独立工作树 `<repo>-kbm-sleep-billiards`（分支 `fix/kbm-sleep-billiards`）完成两项纯原生修复（零运行时转发/模拟桥、零新增桥标记、零叠加层 UI、手柄透传 100% 不动）：

### 13.1 非暂停 3D 局内菜单上下文门控修复（`pc_kbm.rs` / `pc_kbm_config.rs` / `pc_kbm_icons.rs`）
- **根因**：`427 INPUT_GAME_MENU_OPTION`（`Key_X`）及同族菜单键（`428`, `433..436`, `398/399`, `385/386`, `400..409`, `412`, `437..455`, `UNNAMED_MENU_*`）此前统挂 `ContextGate::PauseOrMap`。在床上休息（`pause=0, map=0, phone=1`）、手机主屏提醒事项、武器轮盘切页/治疗、衣柜/商店等非暂停 3D 局内菜单中全部被拦死；同时普通 3D 步行态 RAGE 后台仍让 `380..409/412..422/425..442/460..462` 保持使能，因此不能粗暴改为 `Always`。
- **通用门控矩阵（无逐动作特判）**：
  - 新增 `EvalCtx::in_3d_menu_ctx` 与纯函数 `eval_in_3d_menu_ctx()`：依据 RAGE 实时使能动作集合判定——① 独占菜单动作使能（`447..452 / 455 / 670..671`，仅菜单激活时出现），或 ② 非过场/非载具/非右键瞄准且步战主动作（`65/66/49/51/52`）被 RAGE 关闭同时核心菜单动作（`425..428/396..397/433..434`）使能。
  - 将 `ContextGate` 拆分为语义清晰的通用门控：
    - **`MenuAny`**（放行于 `pause || map || phone || wheel || in_3d_menu_ctx`）：`427/428`, `398/399`, `385/386`, `400..405`, `409`, `433..436`, `447/448`, `449/450`, `UNNAMED_MENU_*`（`418..421, 456..462`）；
    - **`MenuNoWheel`**（放行于 `MenuAny && !wheel_open`）：`406/407/408/412/455/437/438/391`（避免武器转盘内 `Tab/E/W/S` 窜触发菜单/社交功能）；
    - **`MenuExclusive`**（放行于 `pause || map || in_3d_menu_ctx`，排除 `phone/wheel`）：`439..442`, `451/452`（避免手机/轮盘内 `WASD` 移动与菜单摇杆互扰）；
    - **`CursorOrOverlay`**（放行于 `pause || map || cursor_ui_active`）：`565/566/571..573`；
    - **`PauseOrMap`**（严格保留）：地图专属 `517..526`, `422` 与暂停摄影工坊 `413`。
  - `sync_derived_bindings` `mirror_pairs` 补齐 `(398 → [427, 386])`、`(399 → [428, 385])`，并增强 `pc_kbm_icons.rs` 逗号复合提示解析（如 `INPUTHC_0x911cb09e,INPUTHC_0x4403f97f` 自动归并为 `PC_ICON_ARROWS`，使睡觉闹钟提示显示 `[方向键]`）。

### 13.2 台球轴向绑定与通用 Raw Input 鼠标增量→模拟 `ActionNode` 通路
- **台球 4 轴绑定（与 `P.bin` 标准预设 `0xf130222b` 源轴、`pc_kbm_icons.rs`、`docs/native/PC_ACTIONS.tsv` 单一真源一致）**：
  - `766 INPUT_MINIGAME_POOL_CUE_SPIN_UD`（`P+0x5538`, `LS_Y`）：`W/S`（副键 `Up/Down`），图标 `Key_WS`；
  - `767 INPUT_MINIGAME_POOL_CUE_SPIN_LR`（`P+0x5544`, `LS_X`）：`A/D`（副键 `Left/Right`），图标 `Key_AD`；
  - `768 INPUT_MINIGAME_POOL_SHOOT_UD`（`P+0x5550`, `LS_Y`）：`W/S`（副键 `Up/Down`），图标 `Key_WS`；
  - `770 INPUT_MINIGAME_POOL_ADJUST_AIM_LR`（`P+0x555c`, `RS_X`）：`MouseX` + `A/D` + `Left/Right`，图标 `Mouse_Move`；
  - `769/771/772` 沿用 `Enter`/`F`/`LMB`。
- **补齐遗漏模拟轴通用兜底**：新增编译期表 `UNNAMED_P_ANALOG_FALLBACKS`（25 项场景独占未命名模拟轴：`UNNAMED_LS_X` 7 项、`UNNAMED_LS_Y` 8 项、`UNNAMED_RS_X` 4 项、`UNNAMED_RS_Y` 6 项；排除普通 3D 常驻未知槽 `12/142/145/332/642..645` 及未用 `639`），并为 `160/161`（载具炮塔）、`449/450`（菜单右摇杆）、`699/700`（脚本右摇杆）同步启用 `MouseAxisMode::X/Y/YCamera`。
- **通用鼠标增量→模拟 `ActionNode` 通路（无台球特判）**：
  - `KbmCollector` 新增独立累加器 `mouse_action_dx`/`mouse_action_dy`（失焦/重获焦点/设备拔插清零，在 `snapshot_for_actions()` 排空），与 `camera_look_update` / `WheelRadialSelector` 消费的 `mouse_rel_dx/dy` 完全解耦，普通 3D 视角与每帧视角重置互不干扰；
  - 新增 `MouseAxisMode { None, X, Y, YCamera }` 及帧率无关转换函数 `mouse_delta_to_analog_axis()`（`MOUSE_AXIS_FULL_COUNTS_PER_SEC = 900.0`，按当前灵敏度比例缩放，停止即归零零漂移）；
  - `eval_live_axis()` 仅在 `ctx.mouse_analog_ok`（非暂停/地图/设置/光标 UI/转盘/过场且有焦点）时取键盘与鼠标模拟量幅值较大者，保持原生手柄高于阈值透传优先级不变。

### 13.3 单测、架构守卫与 RX 9070 实机验证（全部 `WinSta0\gta6-bench HDESK+PEB`）
- **单测与架构守卫**：`cargo test --release --offline --locked -p gta6_platform` **`49/49 PASS`**（新增 `test_non_pause_3d_menu_context_gate_matrix` 与 `test_billiards_axes_and_generic_mouse_delta_analog_pathway`）；`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`EXIT 0`**（`runtime/ 124,500` 行 [`platform=25,839`]，桥特征标记总数 **`5`** [`DepthUavBlitter: 5`, 0 新增]，`4B 360 / 5B 1399`，`subst=0`，Xbox 导出 `0`）。
- **RX 9070 1080p 实机验证（`build/runs/kbm_r5_verify/`，全部经 `<gpu-queue>/queue.ps1 -Owner kbm`，PRE/POST `gpu_healthcheck 100` `0.02–0.03 ms PASS`，`d3d12_errors=0`，搬运量 `upring=0.0M` / `big0_cp=0.00M/f` / `reup=0` / `nat_desc=(0,0)` / `dc=0` / `cold_compile=0`）**：
  1. **睡觉全流程（`r5_sleep_full_cycle`，1080p 30s 稳态 `11.65 ms/f [85.85 fps], 1% low=25.24 ms, >33.3ms=4[0.2% 切昼夜]`；纯床上菜单 `r5_sleep_inbed` 稳态 `12.94 ms/f [77.31 fps], 1% low=15.83 ms, >33.3ms=0`）**：
     - 杰森安全屋上床（`out_f25660_t27.8s.png`，`pause=0, map=0, phone=1`）按 `X` 直接写入 `id=427 INPUT_GAME_MENU_OPTION`（`31` ticks，零 `GATE_BLOCKED`），26 ms 后进入睡觉子菜单（`out_f25813_t29.8s.png`：`10:18 am / 闹钟 [方向键] / 一直睡到晚上 [ENTER] / 返回 [BKSP]`）；
     - 按 `UP` 闹钟切至 `一直睡到深夜`（`out_f25966_t31.8s.png`）；按 `ENTER` 确认入睡，`clock` 从 `10:19:59` 跳转至 `00:00:06`→`00:02:00`（`weather 50->52`），深夜醒来（`out_f27202_t46.0s.png`）并起身（`out_f27900_t54.0s.png`）。
  2. **同族非暂停 3D 菜单 + 暂停/大地图/3D 视角回归（`r5_menus_regression`，1080p 30s 稳态 `10.59 ms/f [94.40 fps], 1% low=21.10 ms`）**：
     - 手机主屏按 `X`（`out_f25896_t22.5s.png` → `out_f26085_t24.7s.png`）直接打开 `提醒事项 (6)`（零 `GATE_BLOCKED 427`），`BKSP` 逐级返回并关闭；
     - 武器轮盘 `TAB` 内 `X`/`E`（`427/434/401/775`）放行并切至 `物品` 页（`out_f26594_t31.3s.png`，保持 `cap=1(wheel_active)`），`407/412` 仍被 `MenuNoWheel` 正确隔离；
     - 暂停菜单短按 `ESC`（`394:2` ticks，`out_f27069_t36.5s.png`）+ `E`/`Q` + `BKSP` 关闭、大地图 `M`（`out_f28048_t45.0s.png`）+ `WHEEL_UP`（`422/571`）+ `BKSP`（`518`）关闭及退出后 3D `MOUSE(300,0)`（`cam h: -75.82° → -111.82°`, 误差 `0.00°`, `out_f28544_t50.0s.png`）全部零回归。
  3. **台球开局 + 鼠标/键盘旋转轨迹 + 击球（`r5_pool_billiards_aim`，1080p 30s 稳态 `13.62 ms/f [73.45 fps], 1% low=23.46 ms, >33.3ms=0`）**：
     - 锈锚酒吧取杆、挑战对手 `打台球 ($5) [E]`（`out_f26887_t30.6s.png`）、就位开球端（`out_f27389_t38.1s.png`）并按住 `RMB` 进入瞄准态（`enabled_all n=40 → n=296`，`out_f27494_t39.6s.png`，`cam h=74.98°`，单源解析 `768 -> Key_WS`、`772 -> Mouse_LMB`）；
     - 鼠标右移 `MOUSE(900,0)`：`cam h 74.98° → 56.87° → 36.76°`（`out_f27619_t41.5s.png`）；鼠标左移 `MOUSE(-1400,0)`：`cam h 36.76° → 50.50° → 91.89°`（`out_f27779_t43.9s.png`），停手 1 秒恒定 `91.89°`（`0.00°` 弹回/漂移）；
     - 键盘 `A`（`91.89° → 129.23°`, `out_f27961_t46.1s.png`）、`D`（`129.23° → 91.16°`, `out_f28111_t47.9s.png`）、`LEFT`（`→ 130.02°`）、`RIGHT`（`→ 90.21°`, `out_f28373_t51.1s.png`）全部顺滑响应；`S`（`768`）+ `LMB`（`772`）完成实际开球击打（`out_f28658_t54.9s.png`）。
- **诚实边界**：衣柜放大、商店切页、武器轮盘吃药回血、台球旋球/移母球（`766/767/769/771`）交互及实体鼠标高刷新率手感与实体 Xbox 手柄热切未在自动化脚本中逐场景覆跑，待玩家可见桌面手测确认；本轮未做 1440p 基准跑测。

---

## 14. 第 6 轮键鼠修复（分支 `fix/kbm-r6`：洗游艇瞄准多相机抢占、潜行抓取与空手持枪误判、查克武器店 `Q/E` 切页、自行车/摩托键位解耦）

基于 `master` 基线 `fb376ee`（回滚 tag `pre-kbm-r6`），在独立工作树 `<repo>-kbm-r6`（分支 `fix/kbm-r6`）以“每 Bug 1 笔独立提交”完成 4 项纯原生键鼠修复（`9cf1678` / `462f4ec` / `799203e` / `5d10b1e`；仅改 `runtime/platform/src/pc_kbm*.rs`，零 `pe_relinker` / `gta6_native` 改动、零新增桥标记、零叠加层 UI、Xbox 手柄 100% 透传）：

### 14.1 BUG #4（P0）：多相机帧内鼠标增量抢占与 `ActionNode[6..11]` 同步（`9cf1678`）
- **根因定位（EXE 反汇编 + `P.bin` 核查）**：
  1. **同帧多相机“先抢后丢”**：`gta6_pc_kbm_camera_look_update`（`0x00e4e3d0`）每次进入均无条件 `take_mouse_delta()` 消费 Raw Input 增量；任务/载具/专用瞄准镜头（如第一章“如梦方醒”洗游艇按住 `RMB` 切换至混合瞄准相机）与背景相机在同一渲染帧内先后进入 `0x00e4e3d0` 时，若背景相机先进入且处于 blocked 态，会把整帧鼠标增量直接吞掉丢弃，导致随后真正活跃的瞄准相机拿到 `(0, 0)`；
  2. **`ActionNode[6..11]` 未同步**：EXE 内存在 27 处二线视角读取者（含 `0x04a20480` 覆盖 7 个相机虚表、`0x00b69ce0` 以及 `.ysc` 脚本 `GET_CONTROL_NORMAL(LOOK_LR/UD)`），直接读 `ActionNode[6..=11]` 与 `[look_state+0x10/+0x14/+0x8c/+0x3c0]`；此前仅走 `camera_look_update` 写相机角度导致非主路径脚本/专用瞄准相机读到 `0`；
  3. **未命名右/左摇杆兜底缺失**：`P.bin` 标准预设中 `142`/`643`（`RS_Y`）、`642`（`RS_X`）、`145`/`644`（`LS_X`）、`645`（`LS_Y`）此前被排除在 `UNNAMED_P_ANALOG_FALLBACKS` 之外。
- **纯原生修复（`pc_kbm.rs`）**：
  - 新增 `CamFrameMouseShare`（`resolve_for_camera` / `reset`）：blocked 相机绝不消耗本帧 Raw Input 增量，首个未阻塞相机消费并在同帧内向其他独立混合相机安全共享（同一 `look_state` 指针不重复施加，切帧或超 100 ms 自动重置）；
  - `gta6_pc_kbm_eval_and_commit` 在 `ctx.mouse_analog_ok` 时同步写入 `ActionNode[6..=11]`（`INPUT_LOOK_LR/UD` 及 `*_ONLY`），并以 `KBM_WROTE_LOOK_MASK` 精准记录仅 KBM 写入位；进入 `0x00e4e3d0` 原函数前仅对 KBM 写入位临时遮蔽并在返回后恢复（`mask_kbm_look_nodes_for_orig` / `restore_kbm_look_nodes_after_orig`），实现 **0 重复旋转 + Xbox 手柄 100% 原样透传**，同时回填归一化角速度至 `[look_state+0x10/+0x14/+0x8c/+0x3c0]`；
  - 将 `145/644`（`UNNAMED_LS_X`）、`645`（`UNNAMED_LS_Y`）、`642`（`UNNAMED_RS_X`）、`142/643`（`UNNAMED_RS_Y_CAM`，`MouseAxisMode::YCamera`）纳入编译期兜底表。
- **验证（`r6_verify_bug4_cam`，1080p RX 9070）**：`discard_cnt=0`、`CAM_LOOK_BLOCKED=0`、`ActionNode[6..11]/142/642/643` 实时写入；按住 `RMB` 瞄准下 `MOUSE(+300,0)` / `MOUSE(-300,0)` 航向角 `-32.43° → -49.83° → -32.43°`（精确对称误差 `0.00°`，零双倍旋转）；6 张截图目检正常。

### 14.2 BUG #9-A（P1）：潜行抓取 `[LMB] 抓住`、近战动作族纠偏与 `local_ped_has_weapon_obj` 隐性根因（`462f4ec`）
- **实机暴露的关键隐性根因**：
  - 原 `local_ped_has_weapon_obj()` 调用组件 `0x33`（`0x04da6540`）并判 `*(ext + 0x10e8) != 0`；RX 9070 实机诊断证实 `ext + 0x10e8` 是常驻非空的 `CPedWeaponInputTracker` 指针，导致**空手状态下恒返回 `has_weapon=true`**，自 `3fba206` 以来将全部 `ContextGate::World3DUnarmed` 近战动作（`308/309/310/311/312/315/316`）100% 拦死！
  - 反汇编 EXE `0x00c170f7..0x00c171fb` 与 `0x024ab485..0x024ab4a4` 证实真实持枪判定应调用组件 `0x19`（`0x050e1520`，`CPedWeaponManager`）并沿 `[wmgr+0x90] → +0x20 → +0x28 → +0x20` 判武器哈希 `!= 0xa2719263`（`WEAPON_UNARMED`）。
- **纯原生修复（`pc_kbm_config.rs` / `pc_kbm.rs`）**：
  - 修正 `local_ped_has_weapon_obj()` 改查组件 `0x19` 与 `WEAPON_UNARMED (0xa2719263)` 哈希；
  - `313 INPUT_MELEE_FIRE`（`RMB/World3DUnarmed → LMB/World3D`）、`317 INPUT_MELEE_GRAPPLE`（`F/World3DUnarmed → LMB/World3D`）、`321 INPUT_MELEE_GRAPPLE_ATTACK` 与 `325 INPUT_MELEE_GRAPPLE_TURN`（`World3DUnarmed → World3D`，由 RAGE 自身在非抓取态禁用）；
  - 修正 LT/RT 注释倒置，补齐此前排除的 10 个未命名近战动作：`307`（`UNNAMED_LT`, `RMB/World3D`）、`314/318/319/320`（`UNNAMED_RT`, `LMB/World3D`）、`308/312`（`UNNAMED_MELEE_B_LIGHT`, `LMB/World3DUnarmed`）、`322/323`（`UNNAMED_MELEE_GRAPPLE_B_LIGHT`, `LMB/World3D`）、`324`（`UNNAMED_MELEE_GRAPPLE_B_HEAVY`, `R/World3D`）；
  - `phone_open` 时统一压制 `317` 及 `UNNAMED_LT/RT/MELEE_*` 防止点手机误挥拳/误抓取。
- **验证（`r6_verify_bug9a_melee`，`@mark_008`，1080p RX 9070）**：`307/308/309/310/311/312/313/314/315/317/319/320` 全族实机触发，近战 `GATE_BLOCKED = 0`（近战写入 `mel=177` 对比修前 `62`），`out_f31469_t24.8s.png` 目检呈空手蹲伏突进；`phone=1` 下 `LMB` 仅触发 `396/425`，零近战串扰。

### 14.3 BUG #10（P1）：查克武器店 `Q/E` 切换页签缺失动作 `453/454`（`799203e`）
- **根因**：查克渔猎武器店柜台（`@shop_counter`）顶栏 `[Q] 改装包 副武器 长武器 弹药与装备 [E]` 在 RAGE 菜单里读取的是 `453 INPUT_GAME_MENU_TAB_LEFT_ALT` 与 `454 INPUT_GAME_MENU_TAB_RIGHT_ALT`（`P.bin` 为 `LB`/`RB`），此前未登记于 `default_digital_bindings`。
- **纯原生修复（`pc_kbm_config.rs` / `pc_kbm.rs`）**：在 `default_digital_bindings` 注册 `453`（`Q`, `MenuAny`）与 `454`（`E`, `MenuAny`），并在 `sync_derived_bindings` 中镜像至 `(400, &[433, 453])`、`(401, &[434, 454])`，保证用户改键后键位与提示图标同步单一真源。
- **验证（`r6_verify_bug10_shop`，`@shop_counter`，1080p RX 9070，`>33.3ms=0`）**：7/7 张截图逐帧目检实证纯键鼠完整切页：`改装包`（`out_f32099_t31.4s.png`）→ `E` → `副武器`（`out_f32346_t33.9s.png`）→ `E` → `长武器`（`out_f32587_t36.4s.png`）→ `E` → `弹药与装备`（`out_f32827_t38.9s.png`）→ `Q` → `长武器`（`out_f33050_t41.4s.png`）→ `Q` → `副武器`（`out_f33279_t43.9s.png`）→ `BKSP` 正常退出回柜台（`out_f33495_t46.4s.png`）；`453/454` 实机写入 `31/50` ticks，`icons=(pc:68, xbox:0)`。

### 14.4 BUG #5（P2）：自行车与摩托键位解耦（`5d10b1e`）
- **根因（EXE 反汇编实证）**：
  - `156/157`（`INPUT_VEH_MOVE_UP_ONLY`/`DOWN_ONLY`）与 `155/188` 此前同绑 `W/S`，导致骑自行车/摩托按 `W` 加速同时压车头、按 `S` 刹车同时翘头；
  - `171`（`HANDBRAKE_ALT`）、`259`（`PUSHBIKE_FRONT_BRAKE`）、`261`（未命名 `LS`）混挤在 `LCtrl` 上；
  - EXE `0x02234020`（`cmp r8d, 8` 在自行车下选 `261` 否则 `177`）证实 `261` 为 **`INPUT_VEH_PUSHBIKE_BELL`（车铃）**；EXE `0x02234080` & `0x0381cf00` 证实 `262`（`INPUT_VEH_PUSHBIKE_JUMP`）为松键触发兔跳（Xbox `X`，独立于 `260` 后刹 Xbox `RB`），原与 `260` 同绑 `Space` 会导致松开后刹误兔跳。
- **纯原生修复（`pc_kbm_config.rs` / `pc_kbm.rs` / `pc_kbm_icons.rs`）**：
  - `156`/`157` 从 `W/S` 解耦至 `LShift`/`LCtrl`（副键 `Numpad8`/`Numpad5`，`user_visible = true`，中文标签 `"载具前倾 / 压车头"` / `"载具后仰 / 翘头"`），在 `sync_derived_bindings` 同步至 `155`/`188` 轴；
  - `171` 离 `LCtrl` 迁至 `Space`（镜像自 `170`）；`259` 离 `LCtrl` 迁至 `S`（镜像自 `166`，接入 `is_custom_dispatched_digital` 与 `VehicleKeyboardRamp` `ramp_brk` 渐进刹车曲线）；`260` 离 `S` 迁至 `Space`（镜像自 `170`）；
  - `261 INPUT_VEH_PUSHBIKE_BELL` 移出 `UNNAMED_LS`（`unnamed_fallback_entries().len() 251 → 250`）并在 `pc_kbm_config.rs` 显式登记为 `E`（`World3DVehicle`，镜像自 `177`）；`262 INPUT_VEH_PUSHBIKE_JUMP` 离 `Space` 迁至 `J`（镜像自 `192`）；
  - `pc_kbm_icons.rs`：`INPUTGROUP_VEH_MOVE_UD` 指向 `PC_ICON_SHIFT`，移除 `(has(156) && has(157)) → PC_ICON_WS` 硬编码覆写以走配置单一真源；保留四轮汽车与步战全部默认键位不变。
- **验证（`r6_verify_bug5_veh2`，`@city_drive`，`in_veh=1`，1080p RX 9070）**：`LShift → 156/155(-1)/188(-1)/257/258`（`31` ticks）；`LCtrl → 157/155(+1)/188(+1)`（`57` ticks，**零 `171/259/261`**）；`S → 166/259/294` 平滑渐进刹车 `0.091..1.000`（`68` ticks，**零 `155/157/188`**）；`Space → 170/171/260`（`43` ticks，**零 `262`**）；`E → 177/261`（`29` ticks）；`J → 192/262`（`33` ticks）；`W+D → 165/293/154/290/255/256`（`22` ticks，**零 `155/156/188`**）。

### 14.5 第 6 轮全量门禁、1440p 非回归与诚实边界
- **单测与架构守卫**：`cargo test --release --offline --locked -p gta6_platform` **`52/52 PASS`**（新增 BUG #4/#10/#5 专项单测）；`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`EXIT 0`**（`runtime/ = 125,315` 行 [`minidump.rs=183, native=98,775, platform=26,357`]，桥特征标记总数 **`5`** [`DepthUavBlitter: 5`, 0 新增]，`4B 363 / 5B 1402`，`subst=0`，Xbox 导出 `0`，`R2=2`）。
- **Wave32 WARP 75s Debug+GBV 门禁（`WinSta0\gta6-bench HDESK+PEB`）**：`build/doomsday_native_warp_kbmr6_75s.log` **`ExitCode = 0`**，`D3D12_DEBUG_SUMMARY total=0`，`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`，`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`。
- **RX 9070 `city_1209` 2560×1440 1:1 30 s 稳态非回归（`build/runs/20261225/r6_city_1209_1440p/`，`GTA6_KBM_DIAG=0, ProfileOn=0`，`WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0.02/0.02 ms PASS`）**：
  - `RENDER_1TO1_VERIFY` 100% `2560×1440`（`sub_2_3_targets=0`），`ExitCode=0`，`n=1,689` 帧（`#26418..#28106`, `t_settle=2.0..32.0s`）：均值 **`17.76 ms/f (56.30 fps)`**，`med=17.71 ms`，`p90=23.79 ms`，`p99=27.32 ms`，`1% low = 31.47 ms (31.77 fps)`，`>33.3ms = 5 (0.3%)`，`>50ms = 0`；
  - 搬运与错误全零：`upring=0.0M (w=0/wt=0)`、`big0_cp=0.00M/f`、`reup=0`、`nat_desc=(0,0,unres=0)`、`dc=0`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`；2 张 1440p 截图目检无瑕疵。
- **诚实未实测边界（已同步登记 `OPEN_ISSUES.md`）**：① 本地存档库（`xgamesave_backup_20261219_2148` 位于“整装待发”）无第一章“如梦方醒”洗游艇任务存档，洗游艇实景需带任务存档由玩家或后续复核；② `@mark_008` 自由探索无贴身敌对 NPC，实机 NPC 背后潜行抓取处决动画（`318/321..325`）未触发；③ BUG #5 实机动作分发与渐进刹车曲线在四轮车 `卡林 致远`（RAGE 同启用 `255..262`）实证，真实自行车/摩托物理翘头/压车头/车铃手感待玩家可见桌面手测确认；④ `city_1209` 1440p 单趟未达 §4 全部三线（同既有 GPU/尾帧上限边界，非键鼠改动引入）。

---

## 15. 第 7 轮键鼠 P0 修复（分支 `fix/kbm-r7`：第一章终局《游客陷阱》反抗 QTE `308`、近战格挡反击 `315/316` 统一与近战武器放行；同步合入 `fix/p0-audio-glyph`）

针对玩家反馈（QQ 群 `"5600xt 9070 32g"`，`doomsday 0.0.14`）：*“第一章最后玩不了一点，R 键反抗不了，近战也打不了”*，基于 `fix/kbm-r6`（`c8cec12`，回滚 tag `pre-kbm-r7 = c8cec12`）在独立工作树 `<repo>-kbm-r7` 完成 1:1 实机复现、反汇编核查、5 笔独立原子提交（`a95dd10` / `ac5e4e5` / `e75ab50` / `164b361` / `89abc72`），并按用户要求合入音频/字形修复分支 `fix/p0-audio-glyph`（`299eaac`）。

### 15.1 第一章终局《游客陷阱》1:1 实机复现与根因拆解
- **复现存档与确定性触发**：玩家存档 `doomsday存档-0.0.14-20261225.zip`（`SARC0015 (自动保存) 游客陷阱`）部署至 `build/saves/ch1_player_0014/`，传至杰森家前门外 `@raw:jason_door:-2350.500:-5537.500:5.983:0.0:0.0:0` 并步行 `$800:1500:W` 进门即 100% 稳定触发室内埋伏 QTE 与燃烧客厅近战。
- **核心根因（`0.0.14` 玩家为何看到 `[R]` 却按 `R` 和任何键都反抗不了、且近战打不了）**：
  1. **反抗 QTE 动作 ID 实锤为 `aid = 308`（`hash = 0xc70bfbb8`）**：实机 `r7_ch1_front_door` 捕获 `[70.127s] [KBM_ICONS_V] token="INPUTHC_0xc70bfbb8" orig_xbox=[32]`（查 EXE `.rdata 0x06191240` 精确对应 `aid = 308`）。在 GTA VI 生效的默认 Xbox 方案（`data.rpf P+0x7cb0`）中，`308..312` 位于 Xbox `X`（`orig_xbox=[32]`）；`0.0.14`（`master`）显式排除了 `308/312/322..324` 且完全未绑定，导致 `resolve_pc_icon_for_action_id(308)` 返回 `None` 并回退到 `pc_icon_id_for_xbox_fallback(32) = Key_R`——玩家屏上看到闪烁 `[R]`，狂按 `R` 和 `LMB` 均不写 `308`，第 3 段酒瓶反抗必死；
  2. **近战“打不了”的叠加根因**：`0.0.14` 同时存在 `local_ped_has_weapon_obj` 查组件 `0x33+0x10e8`（空手恒判持枪，`462f4ec` 已修）以及以下 5 项在 `c8cec12` 仍遗留的缺陷：
     - ① **`local_ped_has_weapon_obj` 误拦全部手持近战武器**：仅判 `whash != WEAPON_UNARMED (0xa2719263)`，手持小刀/球棒/酒瓶/撬棍等 `GROUP_MELEE` 武器时会令 `World3DUnarmed` 拦截全部近战与 QTE `308..312/315/316`；
     - ② **`315 INPUT_MELEE_BLOCK` 与 `316 INPUT_MELEE_COUNTER` 割裂且与 `307` 锁定冲突**：原 `315` 绑 `RMB`（与 `307` LT 锁定冲突）、`316` 绑 `Space`，但 `data.rpf` 全部中文近战教程均以 `~INPUT_MELEE_BLOCK~`（`315`）同时提示“长按格挡 / 适时按反击 / 躲闪”，且 `P.bin` 中 `315`/`316`/`49` 共享同一按键（默认方案 Xbox `A`），独立于 `307`（LT）；
     - ③ **`308/312/322/323/324` 停留在未命名兜底组且不可随改键联动**：`309` 不可见，用户改键不会原子同步 QTE `308` 及连击/缠斗动作与提示图标；
     - ④ **`325 INPUT_MELEE_GRAPPLE_TURN` 误建为 `A/D` 轴**：`P.bin` (`0x7b48`) 为 `L3` 数字点击，EXE `0x046642a2` 调数字读取 `0x007ccb90`；
     - ⑤ **`836 INPUT_SHOVE`（推正载具）与 `299/683` 误归 `UNNAMED_B`（`Esc/Bksp`）**：`P.bin` 标准方案（`0x5e38/0x5e68/0x6018`）均为 Xbox `X`（`R`），`836` 原显示 `[ESC]` 并与暂停菜单冲突。

### 15.2 五笔纯原生修复提交与 `fix/p0-audio-glyph` 合并
1. **`a95dd10`（平台服务）— `World3DUnarmed` 按 `CWeaponInfo m_uGroup` 放行近战武器**：反汇编 `CWeaponInfo::IsGroup (0x00fa3040)` 与 `0x0049f1a0` 证实 `[[winfo+0x10]+0x2c]` 为 `m_uGroup`（`GROUP_UNARMED = 0xa00fc1e4`、`GROUP_MELEE = 0xd49321d4`）；`local_ped_has_ranged_weapon_obj` + 纯函数 `is_ranged_weapon_info` 仅对枪械/投掷物返回 `true`，空手与全部近战武器均放行；`GATE_BLOCKED_*` 诊断补输出 `ranged=`，`melee=` 计数补齐 `307..325`。
2. **`ac5e4e5`（平台服务）— 统一 `315`/`316` 至 `Space` 并与 `RMB` 锁定 `307` 解耦**：`315 INPUT_MELEE_BLOCK`（`user_visible=true`，中文 `"近战格挡 / 反击躲闪"`）与 `316 INPUT_MELEE_COUNTER` 统一绑 `Space`（`World3DUnarmed`），`sync_derived_bindings` 镜像 `(315, &[316])`；`rebind_action` 隔离 `World3DUnarmed` 与枪械 `World3D` 互换防误抢 `51`/`89`；`phone_open` 同步压制 `316`；同步 `PC_ACTIONS.tsv`。
3. **`e75ab50`（平台服务）— 提升 `308/312/322/323/324` 入 `KbmConfig` 并由 `309/311` 原子镜像**：`309 INPUT_MELEE_ATTACK` 设为 `user_visible=true`（中文 `"近战攻击 / 反抗挣脱"`），按 JOAAT 哈希精确还原 `312 INPUT_MELEE_ATTACK_COMBO`、`318 INPUT_MELEE_GRAPPLE_RELEASE`、`319 INPUT_MELEE_GRAPPLE_AUTO_GRAB`、`323 INPUT_MELEE_GRAPPLE_ATTACK_LIGHT`、`324 INPUT_MELEE_GRAPPLE_ATTACK_HEAVY`，移除旧 `UNNAMED_MELEE_*` 组，在 `sync_derived_bindings` 镜像 `(309, &[308, 310, 312, 321, 322, 323])` 与 `(311, &[324])`，扩展 `phone_open` 压制并同步 `PC_ACTIONS.tsv`。
4. **`164b361`（平台服务）— `325 INPUT_MELEE_GRAPPLE_TURN` 改数字键 `Ctrl`**：自 `default_axis_bindings`（`A/D`）迁入 `default_digital_bindings`（`LCtrl`/`RCtrl`, `World3D`），图标自动解析为 `Key_Ctrl`，同步 `PC_ACTIONS.tsv`。
5. **`89abc72`（平台服务）— `836 INPUT_SHOVE` 与 `299/683` 从 `Esc` 改归 `R`**：按 JOAAT 精确验证 `836 = INPUT_SHOVE (0x5bb51f11/0xfedbb790)` 并纳入 `default_digital_bindings`（`R`, `World3D`）；`299/683` 迁入 `UNNAMED_X`（`R`），同步 `UNNAMED_B_IDS`（移出 3 项，`unnamed_fallback_entries().len() = 244`）与 `PC_ACTIONS.tsv`。
6. **`299eaac`（合并 `fix/p0-audio-glyph` `43af41e`）**：合入 `bd089f2`（Opus `Reset/Close` 补 `SetState(2/3)->PurgeQueues` 根治高切换队头死锁）与 `d9a2eec`（动态字形纹理持久 `UPLOAD` 背衬 + `Q_DIRECT_0` 单批刷），代码 0 冲突，同步 `bridge_inventory_items.md` 4B 行号。

### 15.3 实机前后对照、音频遥测排查与全量门禁（全部 `WinSta0\gta6-bench HDESK+PEB`）
- **单测与架构守卫**：`gta6_platform` **`59/59 PASS`**（新增 5 项 R7 专项单测 + `bd089f2` Opus 队列单测）、`gta6_native` **`101/101 PASS`**；`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`EXIT 0`**（`runtime/ = 127,355` 行 [`minidump.rs=183, native=99,977, platform=27,195`]，桥特征标记总数 **`5`** [`DepthUavBlitter: 5`, 0 新增]，`4B 363 / 5B 1402`，`subst=0`，Xbox 导出 `0`，`R2=2`）。
- **第一章终局《游客陷阱》RX 9070 实机对照（PRE/POST HC `0.03/0.03 ms PASS`）**：
  - **修前**：`r7_ch1_front_door`（无连点 `308` 被按墙/锁喉死亡）与 `r7_ch1_mash_lmb_r6`（`308` 停点即死于酒瓶 QTE #3）；`0.0.14` 下 `308` 彻底未绑并回退显示 `[R]` 致必死；
  - **修后**：`r7_after_ch1_finale`（`11.16 ms/f [89.64 fps], >33.3ms=0`）与 `r7_after_ch1_audio_diag`（`11.12 ms/f [89.90 fps], >33.3ms=0`）连续通过 QTE #1（推墙）、QTE #2（砸凳）、QTE #3（抓酒瓶砸晕），在燃烧客厅中以 `RMB`（`307` 锁定，0 `315` 串扰）+ `Space`（`315+316` 格挡反击，实机日志 `[145.145s] INPUTHC_0xb5eeefb7 -> pc_id=162 (Key_Space)`）+ `LMB`（`308/309/310/312/313/317`）+ `R`（`311` 重击 / `836`）击倒红面罩劫匪入火（`out_f31138_t88.0s.png`），随后黑面罩劫匪背后抱摔触发 QTE #4（屏上清晰呈现闪烁 `[LMB]` 图标 `out_f31447_t92.0s.png`），连点 `LMB` 挣脱并触发真实缠斗动作 `318/321/322/323/324` 进入二阶段对峙（`out_f32321_t104.0s.png`），全程近战 `GATE_BLOCKED = 0`。
- **音频撕裂原因实测定位（`r7_after_ch1_audio_diag`, `GTA6_DIAG_AUDIO=1`）**：
  - 第一章终局 155 s 内 Opus 切换密度极高（`open=14,832 / close=14,721 / reset=2,534 / dec=694,295`），合入 `fix/p0-audio-glyph`（`bd089f2`）前缺少 `Reset/Close` 清理 Queue A/B 易在高频切换下诱发队头卡塞；合入后 77 条 `[DIAG_AUDIO]` 心跳全程 `spatial skips=0`（`margin_min=7,396 B`）、`mix rate=0.998–1.002x / clamps=0`、`opus err=0 / late5ms=0 / stuck_ws=0 / orphan_ws=0 / q_stuck=(0/0)`、`dsp late20ms=0`、`pc_xma2 err=0`。
- **关键回归与门禁**：
  - RX 9070 回归：`r7_reg_melee_weapon_cam`（`@mark_008`：`#4` `LOOK_LEFT/RIGHT` 80/80 对称、`307` 与 `315/316` 解耦、`836/299/683` 走 `R`、手机开时 `LMB` 零近战串扰）、`r7_reg_shop2`（`@shop_counter`：`RMB` 聚焦 `307/528` 彻底消除 R6 的 `315` 误写）、`r7_reg_veh`（`city_drive`：`#5` 载具/自行车 `165/166/170/171/192/255..262` 与 `veh_ramp` 零回归，`>33.3ms=0`）；
  - Wave32 WARP 75s Debug+GBV 门禁（`build/doomsday_native_warp_kbmr7_75s.log`）：`ExitCode=0`，`D3D12_DEBUG_SUMMARY total=0`，`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`，`cold_compile=0`，`load_miss=0`，`fg_fresh_pso=0`；
  - RX 9070 `city_1209` 2560×1440 1:1 30 s 纯净稳态非回归（`build/runs/20261226/r7_city_1209_1440p/`，`GTA6_KBM_DIAG=0, GTA6_DIAG_AUDIO=0, ProfileOn=0`，PRE/POST HC `0.02/0.02 ms PASS`）：`RENDER_1TO1_VERIFY 2560×1440 (sub_2_3_targets=0)`，`n=1,906` 帧均值 **`15.74 ms/f (63.55 fps)`**，`med=15.63 ms`，`p90=17.46 ms`，`p99=22.72 ms`，`1% low = 25.38 ms (39.40 fps)`，`>33.3ms = 0 (0.0%)`，`>50ms = 0`，`max = 29.22 ms`；搬运/冷编/错误全 `0`（`upring=0.0M (w=0/wt=0)`、`big0_cp=0.00M/f`、`reup=0/0.0ms`、`nat_desc=(0,0,unres=0)`、`dc=0/0.0ms`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`）；2 张 1440p 截图目检无瑕疵。
- **诚实未实测边界**：见 `OPEN_ISSUES.md`（手持近战武器实体槽位切换实机验证、商店打开进四页签在 R7 复跑时因 NPC 招呼时机未二次进页签、第一章终局二阶段打完逃离与实体手柄热切手感待玩家手测）。

---

## 16. 第 8 轮键鼠修复（分支 `fix/kbm-r8`：交互式过场 `pause` 误判 `#12/#14` 与手持物件检视 `X/Y` 拦截 `#16`）

基于 `master` 基线 `23e7526`（回滚 tag **`pre-kbm-r8`**），在独立工作树 `<repo>-kbm-r8`（分支 `fix/kbm-r8`）提交代码修复 **`1b41d88`**（仅改 `runtime/platform/src/pc_kbm.rs` 与 `docs/native/bridge_inventory_items.md` 7 处行号；零新增桥、零伪造输入、零 per-action 白名单、零 `pe_relinker`/`gta6_native`/游戏逻辑改动、Xbox 手柄 100% 透传）：

### 16.1 BUG #12 / #14（P0 同根因）：交互式过场按住 `[LMB] 握手` / `[E] 提起布莱恩要金盆洗手` 无响应
- **玩家证据（`<local-workspace>/证据_BUG单_20261225\{12,14}_a0001\`）**：
  - `#12`（船长小屋 `mark_001`: `-2260.584:-5247.051:2.249`）：`doomsday.log` L3458→L4166 连续 55.2 s 锁死 `reason=pause`（`cap=0`）；
  - `#14`（杰森室内雨窗 `mark_005`: `-2351.051:-5525.740:6.474`）：`doomsday.log` L27351→L29052 连续 47.6 s 锁死 `reason=pause`（`cap=0`）。
- **EXE 反汇编实锤根因**：
  - 旧 `is_pause_menu_open` 错误调用了 `0x04f862f0`（实际为 **`camInterface::IsScreenFadedOut()`**）与 `0x04da3590` + `0x04da3560`（实际为 **活跃脚本场景 / 交互式过场句柄** `sid != 0 && sact == 1`），而非暂停菜单组件！
  - 因此只要游戏进入任何交互式过场或同步场景（开场过场 `sid=0x3`、安全屋起床 `sid=0x13/0x14`、`#12` 握手、`#14` 雨窗对话），`raw_pause_open` 即恒返回 `true` → `pause_open = true` → `cap=0(pause)` → `EvalCtx::allows(World3D) = false`，整批拦截 `LMB`（`708 INPUT_SCRIPT_RT` / `152` / `51` / `UNNAMED_RT`）与 `E`（`706 INPUT_SCRIPT_RB` / `533/542` / `101/147` / `UNNAMED_RB`）。
  - 核对 RAGE 原生暂停/设置菜单实现（EXE `0x0073d340`、`0x027899b0`、`0x00a78400`、`0x006aff40`、`0x02356330`、`0x04f7b6a0`）：真正的暂停与设置界面位于 `RVA_UI_HUD_MGR (0x0999abd8)` 下的 **`HASH_UI_PAUSE_MENU (0x01c46ad2)`** 与 **`HASH_UI_SETTINGS_MENU (0x72417e17)`**，并配合 `fwTimer` 用户暂停锁 **`RVA_PAUSED_REFLOCK_FLAG (0x07446278) & 1`**（bit 0 为用户暂停，排除 bit 1 加载/淡出系统暂停）。
- **通用修复（`pc_kbm.rs` L1459–1490, L1927–1940, L3047–3116）**：
  - 精确更名为 `RVA_IS_SCREEN_FADED_OUT`、`RVA_ACTIVE_SCENE_ID`、`RVA_ACTIVE_SCENE_IS_RUNNING` 与 `is_screen_faded_out()` / `is_scripted_scene_active()`；
  - 重写 `is_pause_menu_open(base)` 直接查询 `HUD_MGR` 内 `HASH_UI_PAUSE_MENU` / `HASH_UI_SETTINGS_MENU` 的 `is_ui_component_open (0x0006e5d0)` / `is_ui_component_visible (0x000e87b0)`；
  - 新增 `eval_pause_open(raw_pause_ui_open, settings_open, in_game_fallback)` 并在 `scene_active || faded_out` 时压制时钟空闲回退，防止过场/淡出误判 `pause=1`；保留主标题页（`ped_ptr == 0`）光标与菜单可用（`cursor_ui_active`）。

### 16.2 BUG #16（P1）：手持照片 / 笔记本检视按 `[X] 翻转` / `[Y] 显示文字` 无响应
- **玩家证据（`<local-workspace>/证据_BUG单_20261225\16_a0001\`）**：
  - 唐尼拖车内 `mark_003`（手持照片 `[X] 翻转 / [BKSP] 放进包里`）与 `mark_004/005`（手持笔记本 `[Y] 显示文字 / [X] 翻转 / [BKSP] 放进包里`）：全程处于 `reason=3d_active`（`cam_fov=0.13`，鼠标视角可动）；`BKSP`（`397/426`）经 `Always` / `eval_esc_dispatch` 正常生效，而 `X`（`398/427/386`）与 `Y`（`399/428/385`）属 `MenuAny` 被 `m3d=0` 拦截。
- **EXE 反汇编实锤根因**：
  - 反汇编 `LABEL_TYPE_INSPECTTEXT_*`（`0x03084a70` / `0x03084940` / `0x01ff2620`）及手持物件提示虚表（`0x064b4b80` `ShowText`、`0x064b31e0` `Flip`、`0x064b1d60` `Stow`、`0x064b55c0/0x064b5ae0` `Prev/NextPage`）：
    1. RAGE 原生手持检视状态由 **`CTaskItemInteraction`**（Task ID `0x162`，经 `RVA_GET_PED_ITEM_INTERACTION_TASK = 0x04f3e9a0` 获取）及其状态查询 **`IsInspectingItem`**（`0x009cca30([task+0x1e0], [task+0x3f0]) != 0`）表征；按 `[Y] 显示文字` 后 `0x03084940` 打开 UI 组件 **`HASH_UI_INSPECT_TEXT (0xc2da7498)`**（`HUD_MGR` / `APP_MGR`）。
    2. 旧 `eval_in_3d_menu_ctx()` 一方面在 `menu_core_enabled` 中遗漏了 `398`（`INPUT_FRONTEND_X`）与 `399`（`INPUT_FRONTEND_Y`），另一方面只要 `gameplay_active`（`65/66/49/51/52`）为真就整段返回 `false`，导致手持检视（仍保留 3D 镜头与移动动作集启用）下 `MenuAny` 被全数门控。
- **通用修复（`pc_kbm.rs` L1474–1498, L1707–1785, L3229–3265）**：
  - 新增 `is_item_inspect_active(base, ped_ptr)` 原生查询 `HASH_UI_INSPECT_TEXT` 与 `CTaskItemInteraction::IsInspectingItem`；
  - 补全 `menu_core_enabled` 加入 `398` / `399`；
  - 拆分 `Menu3dCtx { menu_any, menu_exclusive }` 与 `eval_3d_menu_ctx_detail(...)` + `EvalCtx.in_3d_menu_exclusive`：当 `inspect_active`（手持物件检视）或固定镜头非战斗检视（`!combat_or_jump && cam_fixed && menu_core`）时放行 `MenuAny`/`MenuNoWheel`（`398/399/427/428/385/386`、`Q/E`、翻页与滚轮），但**绝不放行 `MenuExclusive`**（防止劫持 3D 走动 `WASD`），且在常规 3D 自由漫游（`inspect_active=0 && cam_fixed=0`）中保持 `m3d=0` 零泄漏。

### 16.3 全量门禁、RX 9070 实机验证与稳态非回归（全部 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0.02–0.03 ms PASS`）
- **单测与架构守卫**：`cargo test --release --offline --locked -p gta6_platform --lib` **`60/60 PASS`（0 warnings）**（新增 `test_interactive_cutscene_and_fadeout_never_trigger_pause_menu` 与扩展 `test_non_pause_3d_menu_context_gate_matrix` 5b/5c）；`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`EXIT 0`**（`runtime/ = 129,958` 行 [`minidump.rs=183, native=102,199, platform=27,576`]，桥特征标记总数 **`5`** [`DepthUavBlitter: 5`, **0 新增**]，`4B 382 / 5B 1424`，`subst=0`，Xbox 导出 `0`，`R2=2`）。
- **RX 9070 实机前/后验证（`build/runs/20261226/`，25/25 截图 `magenta=0`）**：
  1. `r8_verify_newgame_cutscene`（`NewGame=1` 开场交互过场 `sid=0x3, scene=1`，1080p）：修前 `raw=1, pause=1, cap=0(pause)` 拦截全部按键 → 修后 `pause=0, raw=0, ig=0, pm_open=0`，长按 `E` 实机写入 `533 INPUT_INTERACT_LOCKON_POS` 与 `542 INPUT_INTERACT_POS`（各 `220` ticks，`0` 次 `World3D GATE_BLOCKED`）；过场中按 `ESC` 立即打开暂停菜单（`394=1 -> pm_open=1, pm_vis=1, pm_st=0x1c46ad2, pause=1, cap=0(pause)`，`out_f25194_t9.5s.png`），再按 `ESC` 平滑恢复过场（`out_f25630_t14.0s.png`）；
  2. `r8_verify_ui_and_settings`（安全屋起床交互脚本场景 `sid=0x13/0x14, scene=1` + 暂停/设置/手机/武器轮盘，1080p，`12.66 ms/f [79.01 fps]`）：起床场景中 `pause=0, cap=1(3d_active)`，长按 `LMB` 写入 **`708 INPUT_SCRIPT_RT = 1.0`（25 ticks）**、长按 `E` 写入 **`706 INPUT_SCRIPT_RB = 1.0`（23 ticks）**；`ESC` 瞬开暂停（`pm_open=1, pm_vis=1`）、进设置菜单（`pm_open=1, pm_vis=0, set=(h:1,a:1), fw=(rl:0x1), settings=1, pause=1`，`out_f25401..out_f26482`）、手机 `X` 打开 `提醒事项 (6条通知)`（`398/427/386`，`out_f26881_t49.6s.png`）、武器轮盘 `TAB+E` 切至 `物品` 页（`434/401/775`，`out_f27093_t54.6s.png`）；
  3. `r8_verify_map_and_freeroam_xy`（大地图 + 自由漫游 `X/Y/Q/E` 零泄漏 + `ESC` 根开关，1080p，`10.67 ms/f [93.75 fps], >25ms=0, >33.3ms=0`）：`M` 打开 3D 大地图（`map=1, cap=0(map)`，`out_f27503_t29.7s.png`）→ `BKSP` 退回 `3d_active`；自由漫游下 `X`/`Y`/`Q`/`E` 对 `398/386/427/399/385/428/400/433/401/434/408/526` 全数 `GATE_BLOCKED`（`m3d=0`，零串扰）；`ESC` 两次完整开关暂停菜单根（`out_f28274_t38.2s.png` → `out_f28535_t40.7s.png`）；
  4. 回归冒烟：`r8_reg_bug10_shop`（`10.35 ms/f [96.63 fps], >33.3ms=0`，查克武器店 `out_f31834..out_f33330` `Q/E` 四页签实机切换 `433/434/453/454` + `BKSP` 退出）、`r8_reg_bug9a_melee`（`12.00 ms/f [83.31 fps]`，近战 `307..320` 零拦截 + 手机开时 `LMB` 仅 `396/425` 无攻击串扰，`out_f29717..out_f30400`）、`r8_reg_bug5_veh`（`13.17 ms/f [75.92 fps], >25ms=0, >33.3ms=0`，说明见 `OPEN_ISSUES.md`）；
  5. **`r8_city_1209_1440p`（2560×1440 1:1 30 s 纯净稳态非回归，`GTA6_KBM_DIAG=0, ProfileOn=0`）**：`RENDER_1TO1_VERIFY 2560×1440 (sub_2_3_targets=0)`，`n=1,822` 帧均值 **`16.46 ms/f (60.74 fps)`**、`med=16.51 ms`、`p90=18.41 ms`、`p99=21.41 ms`、**`1% low = 23.32 ms (42.87 fps)`**、`max=29.47 ms`、**`>33.3ms = 0 (0.0%)`**、`>50ms = 0`；搬运/冷编/错误全 `0`（`upring=0.0M (w=0/wt=0)`、`big0_cp=0.00M/f`、`reup=0/0.0ms`、`nat_desc=(0,0,unres=0)`、`dc=0/0.0ms`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`、`WORLD_ANCHOR fg_disk_hit=0`、`DxcCache/DxCache/D3DSCache +0.00M,+0f`）；2 张 1440p 截图 `magenta=0` 目检清晰；
  6. **Wave32 WARP 75 s Debug+GBV 门禁（`build/doomsday_native_warp_kbmr8_75s.log`）**：`ExitCode = 0`，**`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`**，**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**，`COM_NATIVE_RELEASE_AUDIT plib=(released=1, rc_after=0)`，`D3DSCache +0.00M,+0f`。
- **诚实未实测边界**：见 `OPEN_ISSUES.md`（本地无 `a0001` 船长小屋握手 / 杰森雨窗对话 / 唐尼拖车任务线索道具存档，`#16` 为 EXE 反汇编 + 逻辑单测 + 自由漫游零泄漏验证，手持物件实体道具实机闭环待任务存档或玩家手测确认；`r8_reg_bug5_veh` 未停靠路边载具未入 `in_veh=1`，`pc_kbm_config.rs` 0 行改动）。

---

## 17. 第 9 轮 P0 修复：第一章终局「狂点」QTE 左键点不动（`fix/kbm-r9`，回滚 tag `pre-kbm-r9 = 5a97a20`，代码提交 `696d9a6`）

### 17.1 玩家反馈与复现结论
- **玩家反馈**（QQ 群，用户 `"5600xt 9070 32g"`，`0.0.16`/`0.0.17`）：
  > “那个最后一章那里，你换成了鼠标左键，打架没问题，但是出现需要狂点的情况下，就点不动了”
- **第一章终局存档复现（`SARC0015 (自动保存) 游客陷阱`）**：
  - 未修基线（`5a97a20` + `rel015_smoke_ch1_finale_audio`）：三段埋伏 `308 INPUT_MELEE_ATTACK_RESIST`（`INPUTHC_0xc70bfbb8` → `Mouse_LMB`）与常规拳脚打架（`309/310` 轮询 `GetCurVal`）均可推进，但当燃烧客厅二阶段黑面罩背后擒抱露西娅弹出圆形白环狂点 QTE（`130.054s`，`token="INPUTHC_0xadeaf48c"` → `Mouse_LMB`，动作 **`321 INPUT_MELEE_GRAPPLE_ATTACK`** / **`322 INPUT_MELEE_GRAPPLE_ATTACK_ALT`**）时，虽然 `321/322/323` 各收到 `200` 次 LMB 写入，挣扎白环纹丝不动（`ev_disp=0`），露西娅只能耗尽挣扎条被摔倒在地（`rel015_smoke_ch1_finale_audio/captures/out_f31811_t88.0s.png`）。

### 17.2 EXE 反汇编实锤双层根因（`game_scarlett_master.exe` + `data.rpf` `P.bin`）
1. **主因（致命）：`apply_native_kbm_action` 缺失 `[ActionNode + 0x34 / +0x38]` 原生输入事件派发（`0x041c6040`）**：
   - 全 EXE 仅 **11 处** `ActionNode::AddInputEventListener (0x041cc860 → 0x041c60b0)` 调用点，仅注册 3 个回调：
     - **`cb1 @ 0x046558a0`**（擒抱/挣扎狂点连打回调，由 `0x04673eb0` 挂于 **`321`** / `313` / `48` / `317`）：收到 `event.type == 1` 时置 `[struggle + 0x30] |= 1` 并写 `[struggle + 0x28] = RVA_GAME_TIME_MS (0x0abbef40)`；
     - **`cb2 @ 0x046558c0`**（辅助按住模式回调，挂于 **`322`** / `314` / `48` / `320`）：收到 `event.type == 1` 时置 `[struggle + 0x30] |= 2`；
     - **`cb3 @ 0x04639240`**（近战连击输入缓冲回调，由 `0x05e6b720` 挂于 **`309`** / **`310`** / **`311`**）：写入 `[combat + 0x5b4]` 并在 `309` 置 `[combat + 0x135] |= 4`。
   - 挣扎条状态机（`0x04672fa0 → 0x04673200 → 0x04673b10 → 0x04673480`）**从不轮询 `ActionNode::GetCurVal()`**，只读 `[struggle + 0x30]` 的 bit 0 / bit 1 与 `[struggle + 0x28]`（每帧末尾由 `0x046737c0` 清零 `&= 0xfc`）。原版 Xbox 输入（`0x041c5e80`）在写值后会调用 **`ActionNode::DispatchInputEvent (0x041c6040)(node, binding, 1)`**（上述 3 个回调均不解引用 `event.binding`），而旧 `apply_native_kbm_action` 从未调用 `0x041c6040`，致 `cb1`/`cb2`/`cb3` 恒为 0 次触发。
2. **次因：`KbmCollector` 布尔锁存吞没快速连点边沿**：
   - 旧 `mouse_btns = held | latch; latch = 0`（及 `keys[i] = held || latch`）在 10+ Hz 狂点或偶发帧波动出现帧间 `up+down`（或单帧多次 `down+up`）时将连续点击合并成无 `0.0` 间隙的持续 `1, 1, 1`，使依赖 `0.0 → 1.0` 上升沿的狂点判定（`321` 回调与 `308` 轮询）漏计点击。

### 17.3 通用纯原生修复（零桥、零伪造输入、零 per-action 白名单、Xbox 手柄 100% 透传）
- **[`runtime/platform/src/pc_kbm.rs`](../../runtime/platform/src/pc_kbm.rs)**（`696d9a6`，仅改平台输入层，未改 `pc_kbm_config.rs` / 游戏逻辑 / `pe_relinker` / `gta6_native`）：
  1. **`DigitalEdgeState` 无损边沿状态机（L427–504，替换 `KbmCollector` 鼠标 5 键与全键盘键 `L513–975`）**：正常点击零额外延迟、持续按住保持连续 `1.0`（保留 `IsHeldForDuration`/瞄准/射击/奔跑）；一旦前一次发出 `true` 后发生物理 `UP` 且再次 `DOWN`，强制插入 1 tick `0.0` 释放间隙并在下一 tick 投递队列中的上升沿（队列上限 `MAX_PENDING_PRESSES = 4`），失焦与热拔插时清零；
  2. **原生 `ActionNode::DispatchInputEvent (0x041c6040)` 零白名单事件派发（L1529–1534, L3473–3519, L3562–3577, L3651–3683）**：
     - 写入前精确读取通道 `[+0x04 cur / +0x0c prev]` 与 `[node + 0x114 tick]` 计算 `(prev_was_zero, existing_before_write_zero)`（已按 `0x00a04c00` / `0x00a04d40` / `0x04db8640` 反汇编逐字节核对）；
     - 写入成功后仅当 `*(node + 0x34) != 0`（确实挂有监听器的节点，零额外开销）时，实时读取 `[ActionNode + 0x04 / +0x08]` 原生绑定表并检测 `SimpleBinding`（`RVA_SIMPLE_BINDING_VT = 0x065b_4c80`，`[+0x4c] trig_cnt`、`*[+0x50] mode`）：若为连续触发模式 `mode == 6`（`WHILE_DOWN`，如辅助按住 `322/314/320/48`）则每激活拍派发；其余模式（如 `mode == 3` `ON_PRESS` `321/313/317/309` 或复合绑定 `310/311`）**严格仅在 `prev_was_zero && existing_before_write_zero` 上升沿派发**，既保证狂点每次点击 1:1 计数，也确保长按左键不会自动秒过狂点 QTE；
  3. **默认关闭诊断补强（`GTA6_KBM_DIAG=1`）**：汇总行增打 `ev_disp=`、退出增打 `[KBM_DIAG_EVENTS]`、`VERBOSE` 增打 `[KBM_DIAG_V] INPUT_EVENT aid=... cnt=... cont=... prev0=... ev#=...`；
  4. **新增 3 项单元测试（L7815–7961）**：覆盖持续按住 / 跨帧 `up+down` / 单帧多点击队列、Raw Input 5 Hz / 10 Hz 鼠标连点与失焦清零、以及 `should_dispatch_action_input_event` 上升沿 vs 连续模式策略矩阵。
- **[`docs/native/bridge_inventory_items.md`](bridge_inventory_items.md)**：同步 7 处 `gta6_pc_kbm_*` 导出函数行号。

### 17.4 门禁与 RX 9070 实机验收（全部 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0.02–0.03 ms PASS`）
- **单测与架构守卫**：`cargo test --release --offline --locked -p gta6_platform --lib` **`65/65 PASS`（0 warnings）**；`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`EXIT 0`**（`runtime/ = 133,832` 行 [`minidump.rs=183, native=105,465, platform=28,184`]，桥特征标记总数 **`5`** [`DepthUavBlitter: 5`, **0 新增**]，`4B 383 / 5B 1424`，`subst=0`，Xbox 导出 `0`，`R2=2`）。
- **RX 9070 第一章终局修后实机验收（`build/runs/20261226_kbmr9_grapple321/` & `build/runs/20261226_kbmr9_after/`，全部截图 `magenta=0`）**：
  1. **`r9_grapple321_rel015_10hz`（1080p，精确复现 `rel015` 背后擒抱 `321` 并以 10 Hz 狂点 LMB，9/9 PNG `magenta=0`）**：
     - `130.811s`（`t_settle=61.37s`）弹出黑面罩背后擒抱 `[LMB]` 圆形狂点白环（`token="INPUTHC_0xadeaf48c" -> Mouse_LMB`）；
     - 10 Hz LMB 狂点从 `131.056s` 起以精确 `100 ms` 节奏连续派发 **`[KBM_DIAG_EVENTS] 321:79 322:162`**（`aid=321` 全部 `79/79` 次均为 `cnt=1 cont=0 prev0=1` 上升沿零漏计，`aid=322` 按 `cont=1` 连续派发）；
     - 9 张连拍截图（`out_f28156_t80.5s` → `out_f29048_t93.0s`）完整实证：**第一段背后擒抱白环 60% → 85% → 100% 满格 → 露西娅挣脱反制跃上黑面罩后背锁喉 → 第二段锁喉 `[LMB]` 圆形狂点白环拉满 → 将黑面罩绞杀摔倒**（对照修前 `rel015` `ev_disp=0` 被摔倒）；稳态 `11.29 ms/f (88.60 fps), >33.3=0, d3d12_errors=0`。
  2. **`r9_after_ch1_10hz_grapple` & `r9_after_ch1_5hz_grapple`（1080p，10 Hz / 5 Hz LMB 狂点，30/30 PNG `magenta=0`）**：两档频率均 100% 打通三段埋伏 `308` QTE（`INPUTHC_0xc70bfbb8 -> Mouse_LMB`）与燃烧客厅红/黑面罩战斗并推进至 `"逃离房子"`，且 `10 Hz` 实机观测到 `[KBM_DIAG_EVENTS] 309:3 310:3 311:1` 近战连击缓冲事件上升沿派发（`11.45 / 11.26 ms/f [87.37 / 88.81 fps], >33.3=0`）。
  3. **`r9_after_reg_combat_pause_freeroam`（`@mark_008`，1080p，`10.91 ms/f [91.67 fps], >33.3=0`，5/5 PNG `magenta=0`）**：近战锁定/拳脚/格挡反击/重击、自由漫游 `X/Y/Q/E` 零菜单泄漏（`m3d=0`）、手机开时 LMB 拦截近战串扰、`ESC` 开关暂停菜单（`pm_open=1, pm_vis=1, pm_st=0x1c46ad2`）全部无回归。
- **RX 9070 1440p 1:1 稳态非回归 & 固定回归帧 & Wave32 WARP 75 s Debug+GBV**：
  - **`r9_city_1209_1440p`**（2560×1440 1:1，`PROF=0, GTA6_KBM_DIAG=0`）：`RENDER_1TO1_VERIFY 2560×1440 (sub_2_3_targets=0)`，`n=1,826` 帧均 **`16.43 ms/f (60.86 fps)`**、`med=16.22 ms`、`p90=18.92 ms`、`p99=23.69 ms`、`1% low = 25.77 ms (38.81 fps)`（注：独立 worktree 局部 `pso_cache_w64_v6.bin` 仅 `0.35 MiB`，含部分首次按需加载）、`max=30.08 ms`、**`>33.3 ms = 0 (0.0%)`**、`>50 ms = 0`；搬运量全 `0`（`upring=0.0M (w=0/wt=0)`, `reup=0/0.0ms`, `nat_desc=(0,0,unres=0)`, `dc=0/0.0ms`）、`d3d12_errors = 0`、2/2 PNG `magenta = 0`；
  - **`r9_newgame_mom_1440p`**（2560×1440 1:1）：固定回归帧 `"是为了我妈才偷的。"` `out_f25185_t51.0s.png` **`magenta = 0`**，目检清晰无瑕疵、`d3d12_errors = 0`；
  - **`r9_warp_75s_w32`**（Wave32 WARP 75 s Debug+GBV，`build/doomsday_native_warp_kbmr9_75s.log`）：`ExitCode = 0`、`shaders=shaders.rpf(G6PR,w32)`、**`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`**、**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**、`COM_NATIVE_RELEASE_AUDIT plib=(released=1, rc_after=0)`、`D3DSCache +0.00M,+0f`。
- **诚实未证实边界**：见 `OPEN_ISSUES.md`（独立分支未合入 `master`、未发版；未重跑全量 Step 8 `13.60 MiB` 缓存下的 `city_1209` 与远程 N 卡 4060 Ti；辅助选项“长按替代连按”下 `322` `cb2` 的视觉实机未切设置开关单测，仅日志实证 `322:162 cont=1` 派发与反汇编证实）。


### 17.5 合入 `master`（`1d73693`）与 `doomsday 0.0.17a`（`v0.0.17a`）发版复验（`10hz_v3` vs `hold_neg_v4` + EXE 原生 `322` 按住兜底实证）
- **合并与完整缓存复验（`build/runs/20261226_rel017a_cand/`，完整 `13.60 MiB` Step 8 缓存）**：合并提交 `1d73693`（仅 `pc_kbm.rs` 与 `bridge_inventory_items.md`）后，`gta6_native 118/118 + gta6_platform 65/65 PASS`、`bridge_guard EXIT 0`（桥标记 `5`）、两次 Wave32 WARP 75 s Debug+GBV `total=0`；RX 9070 1440p 1:1 纯净稳态 `city_1209_s1 16.32 ms (61.27 fps, >33.3=0)`、`city_2148 16.44 ms (60.82 fps, >33.3=0)`、`drive_real 17.91 ms (55.84 fps)`、`newgame_mom 13.75 ms (全程 fg_disk_hit=0/0.0 ms, magenta=0)`。
- **第一章终局 `321` 狂点 vs 持续长按成对对照与 EXE 反汇编核实**：
  - `kbm_ch1_grapple321_10hz_v3`（`11.33 ms/f, >33.3=0`）：黑面罩背后擒抱 `321 (INPUTHC_0xadeaf48c)` 在 10 Hz LMB 狂点下派发 **`321:78 / 322:243`**，+1.0 s（`out_f28398_t87.1s.png`）白环涨至 ~75% 并顺畅拉满挣脱反杀；
  - `kbm_ch1_grapple321_hold_neg_v4`（`11.27 ms/f, >33.3=0`，与 `10hz_v3` 前 65.5 s 一致后接 0.75 s 释放间隙与 12.2 s 连续按住 LMB）：派发 **`321:2 / 322:538`**——`321 (mode==3)` 在第一段 3 s 持续按住期间 **`0` 次重复上升沿**，+1.9 s（`out_f28136_t87.8s.png`）白环仍为空灰；反汇编 `0x0467405f → 0x046741b0`（检查 `[struggle+0x4c]` flag bit 9 或无障碍连按辅助 `0x22d7690 == 4`）与 `0x04673b10`/`0x04673b70` 证实 RAGE 自身为该段注册了 `cb2 @ 0x046558c0`（`322 mode==6 WHILE_DOWN`）并在无近期 `321` 连点时回落至 `bit 1` 较慢速率 `[struggle+0x14]`，证明 `pc_kbm.rs` 与原版 Xbox RAGE 语义 100% 一致。已随 `doomsday 0.0.17a`（`v0.0.17a`, `seq=910`）三通道上线。
