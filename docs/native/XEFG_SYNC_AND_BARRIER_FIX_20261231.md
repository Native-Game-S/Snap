# Intel XeSS-FG 同步、屏障与线程安全根因修复设计（0.1.6 AMD RX 6800 XT 掉驱动排查）

- **文档状态**：已实施并通过全量离线 / WARP Debug+GBV / RX 9070 真卡验证（分支：`fix/xefg-sync-and-barriers`，基线：`81c4f910`）
- **归类**：原生后端（`runtime/native/src/{xess,present,framegen}.rs`）
- **原则（[`AGENTS.md`](../../AGENTS.md)）**：不禁用、不阉割、不靠“让玩家关功能”绕过；直接按 PC 原生 D3D12 与 `libxess_fg.dll` 真实二进制语义修复根因；默认 FG OFF 零额外开销、零桥代码、零伪造结果。

---

## 1. 事故取证与根因定位

玩家反馈包 `Feedback-20261231-103751.zip`（`Snap 0.1.6`，`AMD Radeon RX 6800 XT` RDNA2 Wave64，ReBAR=true，驱动 `32.0.23031.1003`）：
- 玩家局内动态开启 `xefg_x2` 运行 6 分钟后，于 `t=511.242s` 进入商店/菜单游标界面（`cursor_ui -> active`，`HASH_UI_SHOP_MENU = 0x4ce0_2008`）；
- `t=511.277s`（+35 ms 后）在 `Present`（`swap_chain_present`）内部返回 `DXGI_ERROR_DEVICE_HUNG (0x887A0006)`，同时 Windows 触发 `LiveKernelEvent 141`（TDR）；
- 事故前后 `cold_compile=0`、`load_miss=0`、`fg_fresh_pso=0`、显存余量充足（~10.9 GiB / 16 GiB），排除 PSO / VRAM / 非 ReBAR 路径问题。

对官方签名的 `redist/xess/libxess_fg.dll`（v1.3.1.78，`ts=0x69cb0f4d`）静态反汇编直接揭示了 5 个叠加根因：

| # | 根因 | `libxess_fg.dll` / 源码证据 | 后果 |
|---|---|---|---|
| **R1** | `HUDLESS_COLOR` (`src_res`) 与 `UI` (`sc.dlssg_ui[idx]`) 以 `XEFG_RV_UNTIL_NEXT_PRESENT (0)` 裸指针标记，而 `libxess_fg.dll` 内部创建独立 `D3D12_COMMAND_QUEUE_PRIORITY_HIGH (0x64)` 异步呈现队列（`+0x209ce0..+0x209d4a`） | `+0x21b900` 仅 `AddRef` 裸指针不拷贝；异步队列在 `Present` 期间/之后直接读取 `src_res` 与 `sc.dlssg_ui[idx]` 并对其发 Legacy `ResourceBarrier` | 与 RAGE 下一帧渲染写入 `src_res`、以及 `present_list` 对 `src_res` / `sc.dlssg_ui[idx]` 的 Enhanced Barrier 发生跨队列并发读写与压缩元数据竞态 |
| **R2** | `depth`（RDNA2 HTILE 压缩）与 `motion_vectors`、`HUDLESS_COLOR`、`UI` 在 `xess.rs` 中以非 `COPY_SOURCE` 状态传入，导致 `libxess_fg.dll` 对 RAGE Enhanced-Barrier 托管纹理发出 Legacy `ResourceBarrier` | `+0x218d3e..+0x218e66` 关键分支：`cmp dword ptr [rdi+0x20], 0x800` (`D3D12_RESOURCE_STATE_COPY_SOURCE`) → `setne bl` → `NumBarriers = bl + 1`。当 `incoming_state != 0x800` 时，`libxess_fg.dll` 对用户纹理发出 Legacy `ResourceBarrier`；**当 `incoming_state == 0x800` 时，`bl == 0`，只对 XeFG 自身内部拷贝纹理发 1 条屏障，对用户纹理发出 0 条 Legacy 屏障** | 在同一 RAGE Enhanced-Barrier 资源上混用 Enhanced Barrier 与 Legacy `ResourceBarrier`（尤其 RDNA2 HTILE 深度缓冲）易触发驱动压缩/解压缩状态错乱与 TDR |
| **R3** | `Present()` 后未在 `Q_DIRECT_0` 追加 post-Present fence；且切换/缩放交换链时 `XEFG_SWAPCHAIN_ACTIVE` 未在 `drain_swap_chain` 前冻结 | `present.rs:6184, 6238-6280` 仅记录 `Present()` 前的 `fv`；`switch_streamline_swap_chain` 与 `resize_swap_chain_buffers` 在 `drain_swap_chain` 之后才停用 XeFG，且 `stop_fg_generation` 未复位 `XEFG_UI_COMP_APPLIED` / `XEFG_MULT_APPLIED` | `sc.present_fences[idx]` 未覆盖 `Present()` 内向 `Q_DIRECT_0` 提交的 XeFG 拷贝/计算工作；热切或 `ResizeBuffers` 期间渲染线程仍可能向即将销毁的上下文录制 `CopyResource` |
| **R4** | `xefg_swapchain_context_handle_t` 无锁跨线程并发调用 + 4 槽环（`frame_id & 3`）回绕覆写 | `+0x21b900` (`TagFrameResource`) 与 `+0x202700` (`TagFrameConstants`) 均无内部互斥锁，直接按 `frame_id & 3` 索引 4 槽环；若 `slot.frame_id != frame_id` 立即调用 `0x4a30` 释放该槽所有资源。原 `xess.rs` 复制 `ctx` 后即释放 `XEFG_STATE` 锁，且 `MAX_LAG = 3` 允许渲染线程推进到 `(N+4) & 3 == N & 3` | 渲染线程与呈递线程并发修改内部池/4 槽环，或在 `Present(N)` 正在读取槽 `N & 3` 时被渲染线程清空释放 |
| **R5** | `framegen.rs::read_rage_pause_and_fade` 遗漏 `HASH_UI_SHOP_MENU` / `HASH_UI_MAP` / `HASH_UI_SETTINGS_MENU (0x7241_7e17)` / `HASH_UI_PAUSE_APP_ALT`，且 `XeCamera` 缺少非有限值保护 | `framegen.rs:96-97, 1658-1662` 未覆盖商店/地图等全屏游标菜单；商店预览镜头突变期间持续向插帧器送帧 | 商店/地图切换瞬间向 XeFG / DLSS-G / FSR FG 送入突变镜头与潜在退化矩阵，成为诱发上述并发/屏障窗口崩毁的导火索 |

---

## 2. 五项原生根因修复方案

### 2.1 `present.rs` + `xess.rs`：`HUDLESS_COLOR` 与 `UI` 改为 `XEFG_RV_ONLY_NOW` + `COPY_SOURCE (0x800)`
- 在 `present.rs` 的 `present_list` 录制期间：
  - `src_res` 在 `plist.CopyResource(dst, src_res)` 后已处于 `D3D12_BARRIER_LAYOUT_COPY_SOURCE (7)`，直接调用 `xe_frame.tag_hudless_on_cl(plist, src_res, (sc.width, sc.height))`（`XEFG_RV_ONLY_NOW`, `incoming_state = D3D12_RESOURCE_STATE_COPY_SOURCE`）：**0 条额外屏障，0 条 `libxess_fg.dll` Legacy 屏障**；
  - UI 绘制到 `sc.dlssg_ui[idx].tex` 后，若 `xe_generate && xe_hudless_ok`，以 `push_transition_barrier` 将其从 `RENDER_TARGET (2) -> COPY_SOURCE (7)`，调用 `xe_frame.tag_ui_on_cl(plist, &t.tex, (sc.width, sc.height))`（`XEFG_RV_ONLY_NOW`, `incoming_state = D3D12_RESOURCE_STATE_COPY_SOURCE`），再转回 `COPY_SOURCE (7) -> COMMON (0)`（仅 DLSS-G 路径保持原有 `RT -> COMMON` 不变）；
- `xe_frame.configure_generation(xe_generate && xe_hudless_ok, xe_ui_ok)` 彻底移除 `XEFG_RV_UNTIL_NEXT_PRESENT` 裸指针标记，只做 `set_num_interpolated` / `set_ui_comp_state` / `set_enabled`。
- 结果：XeFG 异步高优呈现队列只读取自身内部环缓冲区拷贝，永远不跨队列触碰 RAGE 的 `src_res` 或 `sc.dlssg_ui[idx]`。

### 2.2 `framegen.rs` + `xess.rs`：`depth` 与 `motion_vectors` 全程原生 Enhanced Barrier 到 `COPY_SOURCE (0x800)`
- `xe_after_upscaler` 先检查 `xess::has_active_render_frame()`，若当前帧被 4 槽环保护限流或未开启渲染跟踪，直接返回（0 屏障、0 CL 操作）。
- 若 `depth_img` / `mv_img` 在 RAGE Render Graph 资源池内（`pool_id - 1 < pool_cnt`），经 RAGE 原生 `0x04db_ce00`（`all_sub = [0xFFFF_FFFF, 0x0000_FFFF]`）排队切换至 `0x0118`（GraphicsContext `COPY_SOURCE` → `D3D12_BARRIER_LAYOUT_COPY_SOURCE (7)`），随后 `rage_open_direct_cl` 经 `0x04e3_4010` 统一刷出 Enhanced Barrier（自动正确处理深度+模板双平面）；若不在 RG 池内，回退为 `present::push_transition_barrier`（`6 -> 7 -> 6`）。
- 调用 `xess::end_render_frame` 时传入 `state = D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32 (0x800)`，使 `libxess_fg.dll+0x218d56` 跳过对 `depth` 和 `motion_vectors` 的 Legacy `ResourceBarrier`。

### 2.3 `present.rs` + `xess.rs`：Post-Present Fence 追踪 + 无竞态 Resize / Teardown
- 当 `xefg_swapchain_active() || streamline::session_live()` 且 `hr.is_ok()` 时，在 `sc.swap_chain.Present()` 与 `mark_present_end()` 之后、`safety::on_present_complete(frame)` 之前，持有 `g.direct_queue_lock` 执行一次 `safety::on_queue_execute(g.direct_queue_slot)` 取得 `post_fv`，更新 `fv`、`sc.present_fences[idx]`、`device::note_queue_submit_fv(0, fv)` 及 `record_present_queue_fvs(frame)`。默认 FG OFF 路径 0 额外 `Signal`。
- 新增 `xess::begin_swapchain_teardown()`（在 `switch_streamline_swap_chain` 调用 `drain_swap_chain` **之前**持锁关闭 `XEFG_SWAPCHAIN_ACTIVE`、`st.initialized = false`、调用 `set_enabled(0)` 并复位所有缓存原子量与帧配对队列）和 `xess::on_resize_begin()` / `on_resize_end()`（在 `resize_swap_chain_buffers` 调用 `drain_swap_chain` **之前**持锁置 `st.resizing = true` 并禁用/清空，待 `ResizeBuffers` 完成后解除），杜绝排空后渲染线程继续向旧上下文录制拷贝的 UAF。

### 2.4 `xess.rs`：`XEFG_STATE` 互斥串行化 + 4 槽环防回绕守卫
- 所有非阻塞 `xefgSwapChain*` API 调用（`tag_constants`、`tag_resource`、`set_enabled`、`set_num_interpolated`、`set_ui_comp_state`、`set_present_id`、`get_last_present_status`、`stop_fg_generation`、`on_resize_begin`、`begin_swapchain_teardown`、`destroy`）全程持有 `XEFG_STATE` 锁；绝不在 `xellSleep` 或 `sc.swap_chain.Present()` 期间持锁。
- `XeFramePairing`：将 `MAX_LAG` 从 `3` 收紧至 `2`，并追踪当前正在呈递的 `presenting_id: Option<u32>`（`present_take` 写入，`mark_present_end` 与 `XePresentFrame::Drop` 兜底清除）；`render_begin` 拒绝发放 `next > present_last + 2` 或 `next >= presenting_id + 3` 的帧号，在数学上保证渲染线程永远不会覆写 `Present(N)` 正在读取的槽 `N & 3` 及历史槽 `(N - 1) & 3`。

### 2.5 `framegen.rs` + `xess.rs`：补齐模态游标 UI 暂停集合 + `XeCamera` 合法性校验
- `framegen.rs::read_rage_pause_and_fade` 统一检查 `FG_PAUSE_UI_HASHES`：`PAUSE_MENU (0x01c4_6ad2)`、`SETTINGS_MENU_LEGACY (0xa9f7_aa87)`、`SETTINGS_MENU (0x7241_7e17)`、`PAUSE_APP_ALT (0xbaab_6434)`、`MAP (0x8646_b488)`、`SHOP_MENU (0x4ce0_2008)`。
- `XeCamera::is_valid()` 校验基向量/位置/近远裁剪面/FOV/宽高比全部有限且非退化，`world_to_view()` / `view_to_clip()` 全部有限，并对 `jitter` 做有限值兜底；非法帧跳过打标并返回 `fg_ready = false` 平滑暂停一帧。

---

## 3. 验证计划
1. **离线单测与架构守卫**：`cargo test -p gta6_native --lib`（含 4 槽环防碰撞、`XePresentFrame::Drop` 清理、`XeCamera` NaN/退化拒绝、缓存原子复位、`FG_PAUSE_UI_HASHES` 覆盖单测）+ `python tools/arch_guard/bridge_guard.py --report --check-inventory`。
2. **WARP Debug Layer + GBV（隐藏桌面 `WinSta0\gta6-bench`）**：默认 FG OFF（0 XeSS DLL 加载、`D3D12_DEBUG_SUMMARY total=0`）与 `GTA6_FG_MODE=xefg_x2`（WARP 诚实回退、`total=0`）。
3. **RX 9070 真卡验证（`D:\gpu-queue\queue.ps1` + 体检 + 隐藏桌面 `WinSta0\gta6-bench`）**：
   - `GTA6_FG_MODE=xefg_x2` + D3D12 Debug Layer + `GTA6_XESS_DEBUG=1`：验证 `D3D12_DEBUG_SUMMARY total=0`、0 XeSS-SDK 错误/告警、`framesPresented=2`、`frameGenResult=0`、`cold_compile=0`、`fg_fresh_pso=0`；
   - `GTA6_FG_MODE=xefg_x2` 1440p 3D 30 秒稳态跑测（含动态开关/缩放或长时间稳定运行核验）；
   - 默认 FG OFF 1440p 1:1 3D 30 秒稳态非回归。

---

## 4. 实测验证结果（2026-12-31，均经 `D:\gpu-queue\queue.ps1` + 隐藏桌面 `WinSta0\gta6-bench`）

1. **离线单测与架构守卫**：
   - `cargo test --release --offline --locked -p gta6_native --lib -- --test-threads=1`：**217 passed / 0 failed**（含 4 槽环防碰撞、`XeCamera` NaN/退化校验、缓存原子复位、`FG_PAUSE_UI_HASHES` 覆盖单测），改动文件 0 新增编译告警；
   - `python tools/arch_guard/bridge_guard.py --report --check-inventory`：**退出码 0**（`4B 432 / 5B 1535`，`runtime/ 总行数=203711`，`桥特征标记总数=0`，`虚拟盘符桥=0`，`Xbox 风格导出项=0`，`R2 剩余数=0`）。
2. **WARP Wave32 Debug Layer + GBV 门禁（`1920x1080`，`WinSta0\gta6-bench`）**：
   - `warp_off_gbv`（60 s，默认 FG OFF）：`ExitCode=0`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`，0 次 XeSS DLL 加载；
   - `warp_xefg_req_gbv`（45 s，`GTA6_FG_MODE=xefg_x2` 诚实回退）：`ExitCode=0`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`，0 次 XeSS DLL 加载。
3. **AMD Radeon RX 9070 真卡验证（`2560x1440` Series X 默认档位，`WinSta0\gta6-bench`，每趟前后置 `gpu_healthcheck 100` 均 PASS `0.02–0.03 ms`）**：
   - **`hw_xefg_x2_debug`**（D3D12 Debug Layer + `GTA6_FG_MODE=xefg_x2` + `GTA6_XESS_DEBUG=1`）：`ExitCode=0`，**`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`**，993/1,011 3D 帧插帧提交成功（隐藏桌面返回 `DXGI_STATUS_OCCLUDED`），0 条 XeSS-SDK Warning/Error，`cold_compile=0`、`load_miss=0`、`fg_disk_hit=0`、`fg_fresh_pso=0`；
   - **`hw_xefg_x2_pause_debug`**（D3D12 Debug Layer + `downtown_night_ave` + 两次完整暂停菜单开关 `ON -> PAUSED -> ON -> PAUSED -> ON`）：`ExitCode=0`，**`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0`**，1,736 次插帧提交，0 条 XeSS-SDK Warning/Error，`cold_compile=0`、`load_miss=0`、`fg_disk_hit=0`、`fg_fresh_pso=0`；
   - **`hw_xefg_x2_30s_steady`**（Release 性能态 `downtown_night_ave` 30 s 稳态，`GTA6_FG_MODE=xefg_x2`）：`ExitCode=0`，2,721 次插帧提交，0 条 XeSS-SDK Warning/Error，`avg=20.88 ms/f (47.90 fps 原生)`、`med=21.22 ms`、`1% low=36.24 ms`、`>50 ms = 0`，`upring=0.0M`、`big0_cp=0.00M/f`、`reup=0`、`nat_desc=(0,0,unres=0)`，`cold_compile=0`、`fg_fresh_pso=0`；
   - **`hw_off_30s_steady`**（Release 性能态 `downtown_night_ave` 30 s 稳态，默认 `FG OFF` 1:1 原生 TAA2）：`ExitCode=0`，**0 次 XeSS/XeLL DLL 加载**，`avg=18.74 ms/f (53.35 fps)`、`med=18.67 ms`、`p90=21.76 ms`、`p99=25.01 ms`、`1% low=27.59 ms (36.24 fps)`、`max=32.58 ms`、`>33.3 ms = 0 (0.0%)`、`>50 ms = 0 (0.0%)`，`upring=0.0M`、`big0_cp=0.00M/f`、`reup=0`、`nat_desc=(0,0,unres=0)`，`cold_compile=0`、`fg_fresh_pso=0`。
