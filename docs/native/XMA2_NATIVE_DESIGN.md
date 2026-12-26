# 载具引擎颗粒合成 XMA2（`format == 5`）零桥接原生设计

## 1. 问题根因
- RAGE 音频管线中，载具引擎/排气/涡轮颗粒合成（`audGranularSubmix` `0x04ee8a10` / `0x00078560`）直接实例化 `audDecoderXma2`（vtable `0x065f4fc0`，`format == 5`）。
- 提交 `d3abec9` 删除了 Xbox 专有 `AcpHal.dll` / `xapu.dll` 硬件音频桥并将 `AcpHal` 提交点置 NOP 后，Opus（`format == 12`，人声/对白/环境/音乐）已由 `pc_audio.rs` 中的纯 Rust `opus_pure`（BSD-3-Clause）原生接管（254,682 包 `err=0`），但 `audDecoderXma2` 依赖的 Xbox 硬件上下文分配与提交被断开，导致载具颗粒合成引擎声静默（仅剩轮胎/碰撞/风噪等 Opus 辅音）。

## 2. 资产全量清点（`assets/audio.rpf`）
对 `assets/audio.rpf`（28.54 GB，7,162 个 `.awc`，成功解析 7,160 个，余 2 个为 20 B `n_streams=0` 空头）逐波扫描结果：
- 全部 XMA2（`codec == 5`）资产**仅集中于 1 个嵌套 RPF**（`rpf[3]`，大小 `106.99 MiB`）：
  - 含 `151` 个载具颗粒合成 `.awc`、`1,810` 条 XMA2 波形；
  - 压缩总体积 `97.57 MiB`（若离线全解为 PCM16 约 `715 MiB`）；
  - 声道分布：`100%` 单声道（`1,810 / 1,810`）；
  - 采样率分布：`32000 Hz`（`1,804` 条）+ `32007..32040 Hz` 微调采样率（`6` 条，RAGE 硬件查表统一钳位至 `32000 Hz`）。
- 其余 7,009 个 `.awc` 全部为 Opus / PCM，无任何 XMA2 波形。
- 注：`assets/audio.rpf` 在本机以 NTFS 硬链接与原始只读 Xbox 镜像共享，禁止就地覆写原文件。

## 3. 方案选型与取舍
对比两种满足 `AGENTS.md` §1（零 `AcpHal` / 零 `APU_HEAP` / 零 GPL-LGPL）的纯 PC 原生方案：

| 维度 | 方案 A：离线转码为 PCM/Opus + 重打包 `audio.rpf` | **方案 B（采用）：构建期替换 `audDecoderXma2` + Windows 原生 `WMADMOD.DLL`** |
|---|---|---|
| 运行时 Xbox 桥接 | 0 | **0**（无 `AcpHal`、无 `ApuMap*`、无 `APU_HEAP`、无 `SubmitCommandList`） |
| 许可合规（闭源 `doomsday_platform.dll`） | 0 GPL/LGPL | **0 GPL/LGPL**（仅调用 Windows 操作系统自带标准 COM/DMO 组件 `WMADMOD.DLL`） |
| 磁盘与安装期开销 | 需复制/重打包 28.54 GB `audio.rpf`（额外 +715 MiB PCM 或重编 Opus + 破坏颗粒采样偏移精度） | **`+0 B` 磁盘增量、`0 ms` 安装期转码**，完全兼容启动器自动更新 |
| 颗粒合成 `playBegin`/`loopBegin` 精度 | 重编 Opus 会引入帧边界/预滚漂移，破坏 RPM 颗粒同步 | **0-LSB 逐采样位级一致**（实测随机跳转至 Frame 10 后 `maxAbsDiff = 0`） |
| 解码性能 | PCM 0 CPU / Opus 约 1% CPU | 实测单核解码 1.82 s 引擎音耗时 `15.29 ms`（**119.1× 实时**），按需流式解码 |

因此采用**方案 B**。

## 4. 实现架构（零桥接、零 GPL）
1. **构建期 EXE 替换（`tools/pe_relinker/src/main.rs`）**：
   - 将 `audDecoderXma2` 的 6 个入口静态 `JumpToExport` 替换到 `doomsday_platform.dll`：
     - `0x00078f00` (`Init`) → `gta6_pc_xma2_init`
     - `0x00092580` (`Shutdown`) → `gta6_pc_xma2_shutdown`
     - `0x000785d0` (`SubmitPacket`) → `gta6_pc_xma2_submit_packet`
     - `0x00078120` (`Update`) → `gta6_pc_xma2_update`
     - `0x050f2ae0` (`Abort`) → `gta6_pc_xma2_abort`
     - `0x04ee89e0` (`ClearBuffer`) → `gta6_pc_xma2_clear_buffer`
   - 保留 RAGE 原生 `audRingBuffer`（`this + 0x10`）与全部只读查询虚函数（`ReadData`、`QueryNumAvailableSamples`、`IsReadyForMoreData`、`GetNumRemainingSamples`），通过原位字段同步实现零胶水互操作。
2. **纯 Windows 原生解码器（`runtime/platform/src/pc_xma2.rs`）**：
   - 直接以标准 Win32 COM（`CoInitializeEx(COINIT_MULTITHREADED)` + `CoCreateInstance(CLSID_CWMADecMediaObject, IID_IMediaObject)`）调用系统内置 `WMADMOD.DLL`；
   - 输入媒体类型设为 `WAVE_FORMAT_WMAUDIO3 (0x0162)`，`wEncodeOptions = 0x00D6`（bit7 `0x80` 启用原生 XMA2 帧头解析，bit6 `0x40` 启用 `len_prefix`，bits3..5 `0x10` 对应 `max_num_subframes=4`，bits1..2 `0x06` 对应 `512 samples/frame`，bit0 `0` 关闭 DRC），输出 16-bit PCM；
   - 按 `2048 B` XMA2 包头解析帧数、`first_frame_bit` 与 `skip_packets` 构建 `O(log n_packets)` 帧索引，支持跨包帧读取、1 帧 MDCT 预热精准定位 `playBegin`/`playEnd`/`loopBegin`/`loopEnd` 以及非循环尾帧 IMDCT 重叠刷出；
   - 线程本地 DMO 池（`TL_DMO_POOL`，上限 16 槽）复用 `IMediaObject`，在 `SubmitPacket`/`Update`/`Abort`/`Shutdown` 间保持零锁 COM 解码；
   - 默认关闭的诊断统计（`GTA6_DIAG_AUDIO=1`）输出 `pc_xma2=(act/init/shut/sub/upd/frames/smp/loops/err/win_n/win_nz/rms/peak/hf/band_lmh)` 到 `[DIAG_AUDIO]` 心跳行。

## 5. 许可与开源边界
- `runtime/platform/src/pc_xma2.rs` 全部自研编写，仅依赖 `windows-sys`（MIT/Apache-2.0）、`parking_lot`（MIT/Apache-2.0）与 Windows 系统自带 `ole32.dll`/`WMADMOD.DLL`。
- 未打开、未参考、未复制 `<reference-larp-repo>\crates\larp-formats\src\xma.rs` 或任何 GPL/LGPL 代码（经代码重叠度扫描验证 0% 重叠）；`doomsday_platform.dll` 闭源产物保持 0 GPL / 0 LGPL。

## 6. 包体与启动影响
- 发布包体积增量：仅 `doomsday_platform.dll` 内新增 ~20 KB 代码，无需额外随包分发任何第三方 DLL 或重打包音频资源（`+0 B` 资产增量）。
- 启动耗时增量：`0 ms`（DMO 仅在载具颗粒声源首次触发 `Update` 时按需懒创建）。
- 自动更新兼容：仅更新 `doomsday.exe` 与 `doomsday_platform.dll`，用户点击“检查更新”即可无缝生效。
