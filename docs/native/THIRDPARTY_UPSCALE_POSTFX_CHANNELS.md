# 第三方超分（外部 NGX / OptiScaler）与原生后超分 D3D12 Mod 通道架构设计

- **分支**：`feat/thirdparty-upscale-postfx-channel`（基于 `master` `dbb03d40`）
- **归类**：原生后端（`runtime/native/src/{post_upscale_mod.rs, ngx.rs, fsr.rs, framegen.rs, pc_settings.rs, osd.rs, device.rs, lib.rs}`、`gta6_native.def`）/ 原生平台服务（`runtime/platform/src/{pc_mods.rs, pc_input.rs, pc_gfx_settings_ui.rs, lib.rs}`、`gta6_platform.def`）/ Mod SDK（`mods_sdk/snap_mod_api.h`）/ 文档
- **架构红线（`AGENTS.md`）**：
  1. **游戏本体 0 桥、默认 0 开销**：默认状态下不加载任何第三方 DLL、不探测 `nvngx.dll`、不插入任何额外 D3D12 屏障或回调（`ACTIVE_CALLBACK_COUNT == 0`、`allow_external_ngx == false` 均为单次 relaxed atomic 判断，~1 ns）。
  2. **零捆绑、零第三方代码分发**：不内置 OptiScaler、不内置 ViceShot、不内置未授权二进制；所有外部 DLL/Mod 均由玩家自行获取并显式启用。
  3. **硬件真实性隔离（`adapter.rs` 保护不动）**：即使外部工具（如 OptiScaler）在 AMD/Intel 显卡上伪装 DXGI `VendorId = 0x10de`，Snap 本体全部着色器、Wave64/Wave32 管线选择、Anti-Lag 2 与崩溃诊断仍严格遵循 `effective_vendor_id()`（真实显卡厂商），防止 AMD Wave64 硬件误走 NVIDIA Wave32 管线导致 TDR。
  4. **0 新增 `pe_relinker` 补丁、0 新增桥特征标记**：完全复用现役 5 处外部超分入口（`0x028ef22f` / `0x028ef512` / `0x028ef5db` / `0x028eff80` / `0x028f061f`）与统一超分封装点（`0x0290_b0a0`）。

---

## 1. 问题背景与双通道设计

社区摄影棚/后期特效 Mod（如 `ViceShot`）与第三方超分工具（如 `OptiScaler`）在 Snap 上存在两类接入需求：
1. **后超分 D3D12 后期通道（全显卡、全超分通用）**：摄影棚/后期特效只需要在超分完成后、UI 与帧生成之前拿到开放的 Direct `ID3D12GraphicsCommandList*`、超分后 HDR `Output`（`UAV` 态）、渲染分辨率 `Depth`（`NON_PIXEL_SR` 态）、`MotionVectors`、`Jitter` 与相机参数，**本质上并不依赖 DLSS 或 `nvngx.dll`**；同时自由视角需要过滤手柄 `XInputGetState`（隐藏 HUD 时的 Y 键与十字键）。
2. **外部 NGX（`nvngx.dll` / `_nvngx.dll`）直连超分通道（显式可选）**：部分现有第三方工具与 Mod（如 OptiScaler + `ViceShot.dll`）强依赖标准 PC `NVSDK_NGX_D3D12_{Create,Evaluate,Release}Feature` 数据流经过 `nvngx.dll`；主干现役 Streamline 路径在 AMD/Intel 上因 `NotNvidia` 与签名校验被锁定，且即便在 N 卡上 `sl.dlss.dll` 也在其内部私有 IAT 调用 `_nvngx.dll`。

本分支同时开放两条互补、默认零开销的纯 PC 通道：

---

## 2. 通道一：原生后超分 D3D12 Mod 回调 + 手柄过滤（`snap_mod_api.h` ABI v2）

### 2.1 `runtime/native/src/post_upscale_mod.rs`
- **触发时机**：挂接在 `framegen.rs::on_upscaler_dispatch`（`0x0290_b0a0`）中 `orig(out_result, params)` 刚刚返回之后、帧生成（FSR FG / XeSS-FG / DLSS-G）准备之前。覆盖 **TAA2 / AMD FSR 3.1 / FSR 4.1 / Intel XeSS 3 / NVIDIA DLSS 4.5 / 外部 NGX** 全部 5 种超分路径。
- **零开销快路径**：`ACTIVE_CB_COUNT: AtomicU32` 为 `0` 时直接返回（单次 `Relaxed` load）。
- **严格 Enhanced Barrier 契约（零 Legacy/Enhanced 混用）**：
  - 按 `0x017bf070` / `0x00ddc560` 实证布局从 `out_result` 读取 `out_view`（优先 `[out_result + 0x30]`，为空时回退 `[out_result + 0x00]`）→ `sga::Image*` → `ID3D12Resource*`；
  - 经 RAGE 原生 Enhanced Barrier 追踪器 `0x04db_ce00` 将 `out_img` 从 `0x103`（`ALL_SR`）切至 `0x105`（`UNORDERED_ACCESS`）→ `0x04e3_4010` 刷屏障并确保 Direct CL 处于打开状态；
  - 在 `catch_unwind` 隔离下依次调用已注册的 `Gta6ModPostUpscaleFn(user_data, &frame)`；
  - 回调返回后**无条件**调用 `rage_restore_cl_state(0x04e8_a9e0)`，并经 `0x04db_ce00` 将 `out_img` 切回 `0x103`（`ALL_SR`），保证 RAGE 后续后处理/UI/帧生成与 D3D12 Debug Layer + GBV 0 错误。
- **导出 C-ABI（`snap_native.dll`）**：
  - `gta6_native_register_post_upscale_cb(cb, user_data, out_handle) -> i32`
  - `gta6_native_unregister_post_upscale_cb(handle) -> i32`

### 2.2 `runtime/platform/src/pc_input.rs` 手柄过滤回调
- 新增 `gta6_pc_register_xinput_filter_cb` / `gta6_pc_unregister_xinput_filter_cb`（默认 `0` 个回调时单次 `Relaxed` atomic 零开销）。
- 在 `pc_input.rs` 调用 `XInputGetState(slot, &mut xs)` 成功后，依次调用已注册过滤器 `fn(user_data, slot, &mut xs)`，允许自由视角等 Mod 干净地读取或屏蔽手柄按键（如 Y + 十字键），无需破坏性 IAT Hook。

### 2.3 `mods_sdk/snap_mod_api.h`（ABI v2，100% 向下兼容 v1）
- `Gta6ModHostApiV1` 全部原有字段与偏移 100% 不变；末尾追加 4 个函数指针（`register_post_upscale_cb` / `unregister_post_upscale_cb` / `register_xinput_filter_cb` / `unregister_xinput_filter_cb`），`abi_version = 2`，`struct_size = sizeof(Gta6ModHostApiV1)`。
- 现有 ABI v1 Mod 校验 `abi_version >= 1 && struct_size >= offsetof(V1 end)` 继续无缝运行；v2 Mod 可直接经 `host->register_post_upscale_cb` 与 `host->register_xinput_filter_cb` 注册，且非 SDK Mod（VISE / ViceHook / 桥接 DLL）亦可直接 `GetProcAddress` 调用导出函数。

---

## 3. 通道二：显式可选外部 NGX（`nvngx.dll` / OptiScaler）超分通道（`runtime/native/src/ngx.rs`）

### 3.1 严格可选门控（默认全关，零副作用）
- **开启方式（任一）**：
  - 环境变量：`GTA6_EXT_NGX=1`（或指定完整 DLL 路径 `GTA6_EXT_NGX=D:\path\to\nvngx.dll`，兼容别名 `GTA6_ALLOW_EXT_DLSS=1`）；
  - `settings.json` v2：`"upscaling": { "allow_external_ngx": true }`；
  - 游戏内原生 `画质` 设置页：`外部 NGX 通道` 开关（默认 `关`）。
- **关闭时**：不探测、不加载 `nvngx.dll` / `_nvngx.dll`，不影响默认 `TAA2` / `FSR 4.1` / `XeSS 3` / `Streamline DLSS 4.5` 任何逻辑。
- **开启后行为**：
  - 搜索用户自备的 `nvngx.dll`（优先，OptiScaler / 第三方中介器）或 `_nvngx.dll`（目录顺序：显式路径 / `GTA6_NGX_DIR` / `exe_dir` / `exe_dir\ngx` / `build_dir` / `build_dir\ngx` / `assets_dir` / `assets_dir\ngx`）；
  - 支持新增 `UpscaleMode::ExtNgx`（`"ext_ngx"` / `"ngx"` / `"optiscaler"`）；同时，若用户在非 N 卡上开启了 `allow_external_ngx` 且配置文件/环境变量指定 `"dlss"`，自动路由至 `ExtNgx` 通道执行。
  - **关键兼容细节**：`ngx.rs` 在解析 `NVSDK_NGX_D3D12_*` 导出时，优先通过主程序（`snap.exe`）IAT 中的 `GetProcAddress` 槽位解析（未 Hook 时即标准 `kernelbase!GetProcAddress`；若用户加载了如 `ViceShot.dll` 这类 Hook 主程序 `GetProcAddress` IAT 的 Mod，则自动让其拦截 `CreateFeature` / `EvaluateFeature` / `ReleaseFeature`），无需任何 Mod 专属硬编码。
  - **自动探测 `NVSDK_NGX_Parameter` 虚表布局**：首次初始化时分配临时参数对象校验 MSVC（重载逆序）与 Itanium（正序）两种虚表索引，避免不同编译器构造的 `nvngx.dll` 发生槽位错位。

### 3.2 与 `fsr.rs` 现役 5 处超分入口集成
- 新增 `BACKEND_EXT_NGX = 4` 与 `EXT_NGX_CONTEXT_TAG` 哨兵句柄；
- `dlss_try_create` / `upscaler_destroy_ctx` / `dlss_try_jitter` / `dlss_try_dispatch` / `dlss_try_gpu_mem` 统一支持 `UpscaleMode::ExtNgx`，在 RAGE 打开的 Direct CL 上直接传递 `Color` / `Output` / `Depth` / `MotionVectors` / `ExposureTexture` / `Jitter.Offset.{X,Y}` / `DLSS.Render.Subrect.Dimensions.{Width,Height}` / `OutWidth` / `OutHeight` / `MV.Scale.{X,Y}` / `Reset`，与 `streamline.rs` 和 `xess.rs` 共用同一套 RAGE 纹理状态与 Halton(2,3) 抖动相数。
- 每次释放 `NVSDK_NGX_Handle` 前排空主队列 fence，防止动态切模式/切分辨率时 GPU 仍在使用 NGX 内部资源引发 `0x887A0006`。

---

## 4. 验证计划
1. **离线单测与架构守卫**：
   - `cargo test --release -p gta6_native --lib`（`ngx` 虚表布局/参数构造/错误码/模式解析、`post_upscale_mod` 注册/注销/去重/容错、`fsr` 与 `pc_settings` Schema v2 + C-ABI v8 尺寸锁定）；
   - `cargo test --release -p gta6_platform --lib`（`pc_mods` ABI v2 向下兼容 v1、`pc_input` XInput 过滤链、`pc_gfx_settings_ui` C-ABI v8 与选项矩阵）；
   - `python tools/arch_guard/bridge_guard.py --report --check-inventory`（桥特征标记维持 `0`）。
2. **WARP Debug Layer + GBV 门禁（隐藏桌面 `WinSta0\gta6-bench`）**：
   - 默认 OFF 0-Mod 跑测：`ExitCode=0`、`D3D12_DEBUG_SUMMARY: total=0`、0 外部 DLL 加载；
   - `GTA6_EXT_NGX=1` + `GTA6_UPSCALE_MODE=ext_ngx`（缺 `nvngx.dll` 时诚实不可用回退 TAA2）：`ExitCode=0`、`d3d12_errors=0`。
3. **RX 9070 真卡隐藏桌面验证（`D:\gpu-queue\queue.ps1` + 前后 `gpu_healthcheck 100`）**：
   - 0-Mod 默认 1440p 1:1 30s 稳态非回归（确认帧时与零搬运指标无退化、`fg_fresh_pso=0`）；
   - 使用原创自测 Mod DLL 端到端验证 **通道一（`register_post_upscale_cb` 在 TAA2 与 FSR4 下均成功回调、`Output` UAV 与 `Depth` SRV 维度/格式/状态正确 + D3D12 Debug Layer `total=0`）** 及 **通道二（自建最小 mock `nvngx.dll` 验证 `Init_ProjectID`/`AllocateParameters`/`CreateFeature`/`EvaluateFeature`/`ReleaseFeature` 全流程经由 `snap.exe` `GetProcAddress` IAT 完整跑通并清理测试产物）**。

## 6. 实机验证记录（分支 `feat/thirdparty-upscale-postfx-channel`）

### 6.1 离线门禁
- `cargo test --release --offline -p gta6_native --lib`：248 passed, 0 failed。
- `cargo test --release --offline -p gta6_platform --lib`：189 passed, 0 failed。
- `python tools/arch_guard/bridge_guard.py --report`：桥特征标记总数 `0`，R2 剩余数 `0`，EXE 补丁合计 `1540`（+0 新增），`runtime/` 总行数 `223830`。
- `python tools/arch_guard/bridge_guard.py --check-inventory`：`4B 453`、`5B 1540`，PASS。

### 6.2 隐藏桌面 WARP Debug+GBV 门禁（`WinSta0\gta6-bench`）
- 默认 0-Mod（55s）：`ExitCode=0`，`D3D12_DEBUG_SUMMARY: total=0`，`fg_fresh_pso=0`，`upring=0.0M`。
- `GTA6_EXT_NGX=1` + `GTA6_UPSCALE_MODE=ext_ngx` + ABI v2 自测 Mod（45s）：`[ExtNGX] opt-in enabled, but running on WARP -> channel disabled` 诚实回退原生 TAA2；`XInputFilter` 回调 `3375` 次；`ExitCode=0`，`D3D12_DEBUG_SUMMARY: total=0`。

### 6.3 隐藏桌面 RX 9070 真卡 3D 端到端验证（`WinSta0\gta6-bench`，每趟前后 `gpu_healthcheck 100` PASS）
1. **默认 0-Mod 1440p 1:1 30s 稳态不退化（`downtown_night_ave`）**：
   - 30s 稳态（1557 帧）：平均 `19.28 ms/f`（`51.88 fps`），1% low `24.16 ms`（`41.39 fps`），max `31.37 ms`，`>33.3 ms = 0`。
   - 运行时搬运量：`CopyBufferRegion = 0.000 MiB/f`、`upring = 0.000 MiB/f (wraps=0)`、`reup = 0.00/f`、`dyncbv = 0.00/f`、`fg_fresh_pso = 0`。
2. **通道一（原生 TAA2 + D3D12 Debug）**：
   - ABI v2 自测 Mod 收到 `2382/2382` 帧有效 `Gta6ModPostUpscaleFrameV1`（`kind=0`, `2560x1440`, `depth=true`, `mv=true`），`D3D12_DEBUG_SUMMARY: total=0`。
3. **通道一（AMD FSR 4.1.2 67% + D3D12 Debug）**：
   - ABI v2 自测 Mod 收到 `2604/2604` 帧有效 `Gta6ModPostUpscaleFrameV1`（`kind=1`, `1706x960 -> 2560x1440`, `depth=true`, `mv=true`），`D3D12_DEBUG_SUMMARY: total=0`。
4. **通道二 + 通道一联动（AMD RX 9070 + `GTA6_EXT_NGX=1` + `GTA6_UPSCALE_MODE=dlss` + mock `nvngx.dll` + 主 EXE `GetProcAddress` IAT 拦截 + D3D12 Debug）**：
   - 真实硬件厂商严格保持 `true_vendor=0x1002`（Wave64 着色器零污染）；非 NVIDIA 卡上的 `dlss` 自动路由至 `ExtNGX`（`mode=7`）；
   - `ExtNGX` 会话与 `NVSDK_NGX_D3D12_*` 符号延迟至首个 3D 帧才解析，确保 `post_init` / `world_ready` Mod 对 `snap.exe` IAT `GetProcAddress` 的拦截必然先就位；
   - 实测 `gpa_iat_hits=6`、`iat_create=1`、`iat_eval=2747`（全部 2747 帧经主 EXE IAT 拦截流向 `nvngx.dll`）、同时通道一 `post_calls=2747/2747 (kind=4)`，`D3D12_DEBUG_SUMMARY: total=0`。

### 6.4 用户点点点一键操作（Snap 启动器图形界面，默认完全关闭）
1. 打开 **Snap 启动器** → 顶部切到 **「配置与硬件」** → 点击右下角常驻按钮 **「超分插件」**（或滚动至右侧 `06 // 第三方超分插件`），弹出居中管理弹窗；
2. 点击右下角金色主按钮 **「一键导入插件 (ZIP / DLL)…」**，直接选中下载好的 OptiScaler `.zip` 压缩包或 `nvngx.dll` / `OptiScaler.dll`：
   - 启动器自动安全解压（含 ZipSlip 拦截）、自动剥离外层目录、若未运行过 `setup_windows.bat` 则自动将 `OptiScaler.dll` 配置为 `assets\ngx\nvngx.dll` 并保留 `OptiScaler.ini`；
   - 自动打开 **「启用外部超分通道」** 与 **「启动游戏时默认切换到外部 NGX」** 开关，并放行已授权的 OptiScaler/NGX 代理检测（同时保留对 `winmm.dll`/`dxgi.dll` 等系统劫持 DLL 的警告，Step 8 PSO 预热仍强制关闭）；
3. 返回点击 **「开始游戏」** 即可自动生效；进游戏后在 **「设置 → 画质 → 超分辨率」** 也会直接显示 `外部 NGX (DLSS)`，可随时实时切回 `AMD FSR 4` / `Intel XeSS 3` / `原生 TAA2`；
4. 如需恢复 100% 纯原生模式，随时点击弹窗左下角 **「移除插件」** 一键清理并关闭开关。

（高级用户/自动化脚本仍可直接使用环境变量 `GTA6_EXT_NGX=1`、`GTA6_NGX_DIR` 或 `settings.json` 的 `"upscaling": { "allow_external_ngx": true }`。）


