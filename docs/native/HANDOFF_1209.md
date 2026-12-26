# 2026-12-09 会话交接（HANDOFF_1209）

> **当前工作模式（最高优先级）**：**禁止跨项自主推进**。一次只做一项，做完立即停下汇报并直接嵌入拼好的对比 `.jpg`（宽 `≤2560`、单张 `<2 MB`，存 `build/report_<日期时间>/`），等用户回复确认后才做下一项。

## 1. 今日事项状态（已确认 vs 已提交待和 larp 对照验收）

### 已完成并经用户确认
- **水面 CPU 回读原生化**（`3b58aa6`、`ad4b11d`，tag `pre-native-cpu-readback`）：分配处绑定常驻映射 `READBACK` 缓冲并在构建期写入点直录 `CopyTextureRegion`，船只浮力物理恢复。
- **过场后水面回读闪退修复**（`d8bda4e`，tag `pre-fix-readback-cl-crash`（`d9bba6b`）；默认开启纯记录 `GTA6_CRASH_VEH=1` `7088ab0`）：修复异步计算上下文误用 `GraphicsSubCtx (+0x12780)` 空指针，用户实机手玩通过过场与水上主线进入大世界。
- **RPF9 离线 SHA-256 清单真校验**（`a05f161`）：保留 `0x028ce530` 原 RSA-2048（HC-1 保护不动），仅在唯一调用点 `0x008ec22c` 对重打包归档做 TOC SHA-256 清单真校验，双篡改反例均拒绝挂载。

### 已提交，画面待和 larp 对照验收（用户审阅上次汇报后认为贴图明显仍不对，未认可）
- **贴图全量离线转 PC 与删 `OI-013` 指纹桥**（`e75c103`，tag `pre-native-pc-textures`；**已提交，画面待和 larp 对照验收**）：离线重打包 7 个含纹理 RPF9 为 PC 线性归档，启用 `SW_64KB_D` `.ttpf` 上传，删除 `compute_xbox_tex_fast_key` / `stage_linear_fallback`（`uncooked_fallback=0`，桥标记 `19 → 15`）。注意：主角皮肤横纹也可能出在离线转换后的皮肤贴图上，`e75c103` 不能当成已排除。
- **采样器 `0x012b96b0` 构建期原生重写**（`442e754`，tag `pre-fix-ped-decor`；诊断器 `65577f6`，看门狗非初始化查询修复 `f4bc9ff`，台账 `11e677b`；**已提交，画面待和 larp 对照验收**）：`pe_relinker` 就地重写 `0x012b96b0` 直接生成原生 52B PC `D3D12_SAMPLER_DESC`（修复 `WRAP→BORDER/CLAMP`、`POINT→Aniso/Linear`、`MaxLOD 0→12`），`#51` 满背重复骷髅/飞鹰纹身与 `#49` 脊柱暗斑已消除，但整体画面仍待与 larp v1.3.0 对照验收。

## 2. 正在做、未完成：主角皮肤横纹（含暂存 Stash 说明）
- **现象**：`#56` 主角站在室内黄框横百叶窗前时，赤膊背部出现 19 道等距明暗横纹，在垂下的双臂上转为纵向条纹（见 `<local-workspace>/back_51_vs_56.jpg`、`build/captures_hw56_ped_decor_fixed/view_17_f06067.png`、`view_22_f06689.png`）。
- **已排除**（注意：`e75c103` 离线转换后的皮肤贴图本身尚未排除，横纹也可能出在离线转换后的皮肤贴图上）：
  1. 角色装饰合成目标与压缩纹理污染已排除：`#57`/`#58b` 导出的 `PedTarget` `mip 0..5` 与 `CompositeRT` PNG（`build/ped_decor_forensics_57_mips/`、`build/ped_decor_forensics_58_cb0/`）后背与双臂 UV 区域 100% 透明干净；
  2. 衣物层 `PS_DeferredPedTexturedNC_28d6614a` 引用的 22 张贴图 `mip 0..6`（`build/ped_decor_forensics_58_cb0/pedtex_draw99_*`、`pedtex_draw404_*`）全部干净无横纹；
  3. 根签名静态采样器（`pipeline.rs`）不经 `0x012b96b0`，修复前后未变。
- **既有两类推测（改用 `<local-workspace>/反重力_参考对照法.md` 的 larp v1.3.0 参考画面 + 采样器/SRV 对照表定性，不再凭推理猜测）**：
  1. **阴影图自阴影条纹（shadow acne）或百叶窗/阴影采样变化**：`0x012b96b0` 改变了动态采样器堆中采样器的 `Filter`（含 `0x80` 比较位）、`ComparisonFunc`、`BorderColor` 与 `MaxLOD 0→12`（`build/report_20261209_1745/04_indoor_glare_and_window_jamb_shadow.jpg` 黄框左侧内壁在 `#56` 新出现阴影斑）。
  2. **赤膊皮肤着色器 `PS_DeferredPedTexturedNC_b1a27fc2` 底层贴图（`e75c103` 离线转换产物）或 SRV / 低级 Mip 问题**：条纹在垂下的双臂上旋转 90° 成纵纹、穿过右肩阳光亮斑并在短裤/侧脸处截断（`build/report_20261209_1745/05_hw56_stripe_geometry_closeup.jpg`）。`#58b` 已定位该 draw 的 6 个皮肤贴图槽位位于 `BIG0` 偏移 `cb0[3].z`（`0xb83a800`），尚未导出与对照。
- **Git Stash 说明**：`stash@{0}`（`横纹排查半成品 1209`）存有 4 个文件的默认关闭取证扩展：`cmdlist.rs`（`last_ps_ud` 捕获像素根常量）、`descriptors.rs`（描述符创建/拷贝追踪）、`image.rs`（`live_images` 活跃资源校验）、`diag_ped_decor.rs`（`SamplerDescriptorHeap`、`ByteAddressBuffer` 与 `mip 0..6` PNG 导出；若恢复使用，需把 `buf_x2752` 读取偏移由 `b2752.byte_off` 改为 `b2752.byte_off + cb3_z as u64`）。

## 3. 用户评审结论与验收准则
- 用户审阅上次汇报（`<local-workspace>/back_51_vs_56.jpg` 及 `build/report_20261209_1745/01..05_*.jpg`）后明确指出贴图明显仍不对，`e75c103` 与 `442e754` 画面均未认可。后续所有画面与材质验收不再靠主观判断或自身前后对比，统一以 **larp v1.3.0 官方发布版（AMD 包 `larp-v1.3.0-amd-windows-amd-FULL.zip`）同一处画面**及 **larp `release/amd-v1.3.0`（`5abf5e33`）源码描述符翻译**为标准答案（本机 `victory-bench` 中的 VIctory 为用户改版，不得用作标准答案）。

## 4. 后续待办清单（须逐项等用户确认后推进）
1. 按 `<local-workspace>/反重力_参考对照法.md`（先取 larp v1.3.0 同一处参考画面并建立采样器 / 纹理 SRV 对照表，包含 `e75c103` 离线转换的皮肤贴图）定性并原生修完主角皮肤横纹；其中"左上臂预设贴花 `ITEM[0]=0x210f0db4` 在原版是否显示"也用 larp v1.3.0 同一处的画面回答。
2. **贴图与采样器按 larp v1.3.0 对照验收**（原"用 `pre-native-pc-textures` 和 `HEAD` 各补拍做前后对比"作废：前后对比只能说明画面变了，不能说明对了）：按 `<local-workspace>/反重力_参考对照法.md` 与 larp v1.3.0 官方发布版对照，每项修复验收标准均为"材质和 larp 一致"并附同一处 larp 对比图。
3. **`1% low` 达标**：大世界 B 路线 `1% low ≥ 0.7 × 平均 fps`（不锁帧、标准 A 场景不回退；基线见 `证据_手玩通过水面_1209_0940/` 与 `docs/native/LARP_126_NOTES.md`）。
4. **原生光追 GI**：先诊断关光追后回退着色器/体素化为何暗部纯黑，再在 `docs/native/RT_NATIVE.md` 设计实施原生 DXR BLAS/TLAS + 离线 GFX10 BVH→DXIL RayQuery（开光追后 B 路线 `1% low` 仍须达标）。

## 5. 已知坑与存档准备
- **脚本移动三处坑**：
  1. 大世界存档测试**不要设** `GTA6_AUTOPRESS_A_SEC=12`（进 3D 后仍每 3 秒按 `A` 干扰移动和交互）；
  2. 右摇杆 `RSL_SLOW`/`RSR_SLOW`（`±0.35`）在 RAGE 死区内不转镜头，须用 `RSL`/`RSR`（`±0.65`）；
  3. 出安全屋露台门不能只按秒数盲走：走到滑门 `(Y) 打开` 提示处长按 `Y:1700..1800`，等约 4 秒开门动画到位后先 `LSR:1300` 绕开左侧重叠固定玻璃扇，再 `LSU` 走出露台（成功参数见 `#49`）。
- **存档隔离准备**：用户原件 `build/saves/xgamesave` **严格只读严禁写入**；测试母本为 `build/saves_test_openworld_1209/`，**每次运行前**必须重新复制一份全新临时目录并设 `GTA6_SAVE_DIR` 指向该临时目录（游戏会自动存档改写目录内容）。

## 6. 今日真卡熔断与环境状态
- **今日白天累计熔断**：**`1 / 2` 次**（仅 `#50` 启动 3.1s 看门狗线程误触发冷缓存 `D3D12CreateDevice`，已于 `f4bc9ff` 修复）。
- **当前环境**：已部署干净 `HEAD` 二进制，`build/WARP_ONLY = 1` 已锁定，`<gpu-queue>/queue.ps1 -Status` 为 `FREE`；`bridge_guard.py --report` 桥标记 `15`、Xbox 导出 `0`。
