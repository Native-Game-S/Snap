# GTA VI Windows 原生移植：PSO 创建路径静态盘点、创建期实例化架构设计与第 2 / 第 3 步落地验收

> **分支 / 工作树**：`arch/pso-create-time`（独立 linked worktree `<worktree>/`，不触碰主仓 `<repo>/` 与 `master`）  
> **当前分支基线与回滚 tag**：分支起点 `pre-pso-create-r1` → `7b0c40c`；R1–R3 定稿 `edb2439`（`pre-pso-step2`）；第 2 步第 1 闸 `289db65`（`pre-pso-step2-gate2`）；第 2 步第 2 闸 `697a543`（`pre-pso-gate2-r2`）；R2 收口 `830a946`（`pre-pso-step3`）→ 第 3 步 `a820585`..`40ee7e7`（**第 3 步修订前置回滚 tag `pre-pso-step3-fix = 40ee7e7`**，经独立复审 `第3步_审核.md` 裁决「有条件通过」，提出 2 项必须先修项 `S3-B1`/`S3-B2`）→ **第 3 步修订提交链：`68710b1`（合入最新 `master fb857f4 / 0.0.18d` 并迁移 `0.0.18a` `1bb38b8` `AvailPageFile` 保护至 `CreateBgScheduler` / `PreMatDynRunner`，闭环 `S3-B2`）→ `ebdaf05`（修复 `PreMatDynRunner::step_mode` 满载 `PREMAT_LIVE >= MAX_PREMAT_LIVE_PSOS` 门控并补齐 `S3-B1`/`S3-B2` 回归单测）+ 本文档提交（尚未合入 `master`、未推远端、未发版）**  
> **主线对齐说明**：本分支已于 `68710b1` 完整合入最新 `master`（**`fb857f4` / `0.0.18d`**，含 `0.0.18a` `1bb38b8` 16 GiB `AvailPageFile` 热修、`0.0.18b` `3f3e23d` `RADIO_GRP` 修复、`0.0.18c` `07815a6` FG 析构延迟 + `RequestDeviceReset` + 互斥输入选择、`0.0.18d` `fb857f4` FFX FSR 4/3.1 与 ML FG 自动检测）。  
> **第 3 步修订（`S3-B1` + `S3-B2`）验收状态**：✅ Rust 全量 release 单测 **`gta6_native 151/151` + `gta6_platform 101/101` + `pe_relinker 38/38` PASS**（含新增 `s3_b1_*`/`s3_b2_*` 与 `0.0.18a` `pagefile_emergency_*` 单测）+ `pso_prewarm` PASS；✅ `bridge_guard --report --check-inventory EXIT=0`（`runtime/ 163,208` 行，桥特征标记严格 **`59`** = **`5` 真实 [`DepthUavBlitter: 5`, 0 新增]** + `54` 经核非桥 `shadow`，`4B 406 / 5B 1441`，`R2=2`，旧路径符号扫描 **`0` 命中**）；✅ Wave32 WARP 75 s Debug+GBV（`pso_eager=true`）`ExitCode=0 / total=0 / srv=0 uav=0 / rt_pso_compile=0 / plib=(released=1, rc_after=0)`（跑完已删 `build/WARP_ONLY`，主包 Wave64 `assets/shaders.rpf 685,891,040 B` 逐字节未变）；✅ **双卡真卡冒烟全绿**（隐藏桌面 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST `gpu_healthcheck 100 PASS`，搬运全 `0`，`d3d12_errors=0`，`cold=0 / lm_fg=0 / fg_disk_hit=0`，驱动缓存 `+0.00M,+0f`，`plib=(released=1, rc_after=0)`）：RX 9070 `s1_city_1209` `17.42 ms (57.41 fps, 1%low 26.88 ms, max 29.36 ms, >33.3=0, >50=0, stut_pso_post=0)` + `s1_newgame_mom` `"是为了我妈才偷的"` `out_f25816_t51.0s.png exact_mag=0`；RTX 4060 Ti 16 GB `nvgpu` 匹配 `13:35` 盘库 `s1_city_r1_v3` `ExitCode=0`, `loaded=160, claimed=6, rpf=6/8/0, post_wait=0/0.00 ms, stut_pso_post=0, avg=40.69 ms (24.58 fps)`（同盘库前趟 `v2` `39.30 ms / 25.44 fps, 1%low 49.31 ms`），`out_f17520_t62.3s.png exact_mag=0`。详见 §4.8 与 `OPEN_ISSUES.md`。  
> **分析对象（只读）**：原始 Xbox EXE `game_scarlett_master.exe`（PE ImageBase `0x140000000`，下文统一用 RVA 标注）+ 仓库 `runtime/native/src/{pipeline,pso_stream_key,pso_heavy_keys,prewarm,mem_pressure,retire,present,safety,stutter,cmdlist,mem_support,osd}.rs`、`tools/pe_relinker/src/{r2_10_patches,main}.rs`、`tools/pso_prewarm/src/main.rs` + 第 2 步 44 趟、第 3 步双卡 29 趟（RX 9070 v1 13 趟 + v2 12 趟 + Step 8；RTX 4060 Ti v1/v2 + Step 8）与 3 趟 Wave32 WARP 75 s 门禁日志。

---

## 第一部分：PSO 创建与绑定路径完整静态盘点

### 1.1 创建侧全链路盘点（历史演进、EXE 补丁、内部辅助 PSO 与全部调用点）

#### 1.1.1 历史演进与现行导出入口
- 早期遗留桥/过渡函数 `pso_create_stream_rage` / `pso_create_compute_rage` 已在 R2-10（提交 `60de563`）重构移除，现行原生入口为：
  - 图形 / 网格 PSO：**`gta6_native_pc_create_gfx_pso`** → `runtime/native/src/pipeline.rs:6149`（`pc_create_gfx_pso`）；
  - 计算 PSO：**`gta6_native_pc_create_comp_pso`** → `runtime/native/src/pipeline.rs:6463`（`pc_create_comp_pso`）。
- 原始 EXE 经过 `tools/pe_relinker` 构建期重链接后，在 `0x02479760` 与 `0x0247fd30` 内直接构造纯 PC `D3D12_PIPELINE_STATE_STREAM_DESC` / `D3D12_COMPUTE_PIPELINE_STATE_DESC`（使用离线转换的 PC DXIL 与 `G6PR` 原生 `ID3D12RootSignature`），不经过任何 Xbox→PC 运行时对象转发。

#### 1.1.2 全 EXE `IID_ID3D12PipelineState` 与 `IID_ID3D12StateObject` 引用穷尽核查（`F5` 修订）
对原始只读 EXE 扫描 `.rdata` 中 `IID_ID3D12PipelineState`（RVA `0x061e06b8`，`{765a30f3-f624-4c6f-a828-ace948622445}`）的全部引用共 **5 处**，以及独立核实的 **DXR 状态对象**创建点 `fn_0x024801b0`（`IID_ID3D12StateObject`，RVA `0x061e06d8`），100% 已有对应 `pe_relinker` 处置：

| # | `IID` 引用 RVA | 所属 EXE 函数 | 原始 D3D12 / D3D12X 调用（精确指令 RVA） | `pe_relinker` 补丁位置与动作 | 当前状态 |
|---|---|---|---|---|---|
| 1 | `0x02479a79`（`0x061e06b8`） | `fn_0x02479760`（`sga::GraphicsPipelineState::Create`） | `0x02479a59..0x02479aa0`: `ID3D12Device2::CreatePipelineState`（`vtbl+0x2b0` via `[0x075df000]`） | `r2_10_patches.rs:228` `r2_10_pc_gfx_pso_0x2479a59` → 改调 `gta6_native_pc_create_gfx_pso` | **唯一活跃 RAGE Graphics/Mesh 创建口** |
| 2 | `0x0247fe5a`（`0x061e06b8`） | `fn_0x0247fd30`（`sga::ComputePipelineState::Create`） | `0x0247fe39..0x0247fe6f`: `ID3D12Device::CreateComputePipelineState`（`vtbl+0x1f0` via `[0x08759d00]`） | `r2_10_patches.rs:254` `r2_10_pc_comp_pso_0x247fe39` → 改调 `gta6_native_pc_create_comp_pso` | **唯一活跃 RAGE Compute 创建口** |
| 3 | `0x02477557`（`0x061e06b8`） | `fn_0x024774c0` | `0x02477578`: `call qword ptr [rax + 0x1c8]`（Xbox D3D12X PM4 PipelineCache 加载） | `main.rs:2825` `pm4_pso1_0x2477578` → 返回 `E_NOTIMPL` | 已禁用 |
| 4 | `0x0247a59e`（`0x061e06b8`） | `fn_0x02479f40` | **`0x0247a5c2`: `call qword ptr [rax + 0x1b8]`**（注：前序 `mov rax, [rcx]` 在 `0x0247a5b2`，故补丁名沿用 `0x247a5b2`） | `main.rs:2833` `pm4_pso2_0x247a5b2` → 返回 `E_NOTIMPL` | 已禁用 |
| 5 | `0x024800bf`（`0x061e06b8`） | `fn_0x02480050` | `0x024800d5`: `call qword ptr [rax + 0x218]`（Xbox PM4 PipelineCache 加载） | `main.rs:2847` `pm4_pso3_0x24800d5` → 返回 `E_NOTIMPL` | 已禁用 |
| 6 | **`0x024813e8`**（`0x061e06d8` `IID_ID3D12StateObject`） | **`fn_0x024801b0`**（DXR 光追 StateObject 创建，**非** Xbox PipelineLibrary 初始化） | `0x024813ef`: `call qword ptr [rax + 0x328]`（`ID3D12Device5::CreateStateObject`），后接 `0x02481427` `QI(0x061e06e8 IID_ID3D12StateObjectProperties)`；其提交包装 `0x02480100`（`0x02480115` 调 `0x00f9fbd0`）与 worker `0x02480180`（`0x02480198` 调 `0x024801b0` + `0x024801a0` 调 `0x00699390`）是 **32 槽作业环的第 3 个使用者** | `main.rs:1259` `plib_init_0x24801b0` → `ret`（历史命名误导，实际禁用 DXR RTPSO；游戏光追走 Inline RayQuery CS） | 已禁用 |

#### 1.1.2b `runtime/native/src/` 内部自带辅助 PSO 创建点完整盘点（`F5` 新增）
除 `pipeline.rs` 承接的 RAGE 游戏 PSO 外，`runtime/native/src/` 内还存在 **5 处内部固定着色器 `CreateGraphicsPipelineState` 调用**，必须透明入账并纳入「渲染线程零 PSO 编译」口径定义：

| # | 源码位置 | 用途与着色器 | 当前触发线程与时机 | 第 2 步处置策略 |
|---|---|---|---|---|
| N1 | `runtime/native/src/cmdlist.rs:2959` | `PS_DepthUpscale`（深度上采样辅助 pass） | **CL 录制/渲染线程**，首次遇到该 DSV 格式时懒创建（按格式缓存，极少数固定格式） | **第 2 步在 `device` 初始化期预建已知常用格式**（`D32_FLOAT` / `D32_FLOAT_S8X24_UINT` / `D24_UNORM_S8_UINT`），确保 3D 录制期零触发；极端未知格式兜底记独立计数 `internal_helper_pso_cnt` |
| N2 | `runtime/native/src/mem_support.rs:291` | `DepthUavBlitter`（当前 `bridge_guard` 仅剩 5 处标记所在模块） | **CL 录制/渲染线程**，首次使用该格式时懒创建 | 同 N1：预建固定格式或独立归账；长期随 R2 剩余项移除 |
| N3 | `runtime/native/src/osd.rs:1641` | `VS_OSD` / `PS_OSD`（原生性能/调试叠层） | 首次开启 OSD 渲染时创建（非 3D 热路径） | 仅 OSD 启用时一次性创建，独立于 RAGE 游戏 PSO 统计 |
| N4 | `runtime/native/src/present.rs:1462` | `VS_UI_COMPOSITE` / `PS_UI_COMPOSITE`（SwapChain UI 合成） | SwapChain 初始化期创建一次（非 3D 帧中编译） | 保持初始化期一次创建 |
| N5 | `runtime/native/src/present.rs:3592` | `GTA6_DIAG_VIDEO_CROP_OUT` 半分辨率视频录制诊断 blit | 仅诊断环境变量开启时在录制初始化期创建（默认关闭） | 保持默认关闭 |

> **口径明确化**：下文验收不变量 `rt_pso_compile == 0` 覆盖**全部 RAGE 游戏 PSO（`pipeline.rs`）**；N1/N2 在第 2 步预建常见格式后，3D 稳态录制线程对 `CreateGraphicsPipelineState` 的总调用亦严格为 `0`（N3/N4/N5 仅在设备/SwapChain/诊断初始化期执行一次）。

#### 1.1.3 Graphics / Mesh 与 Compute 创建内部机制（反汇编实证）
1. **Graphics / Mesh 单一汇聚点 `fn_0x00b5a5d0`（`sga::GraphicsPipelineStateCache::GetOrCreate(desc, bSync)`）**：
   - `fn_0x02479760` 全 EXE 仅有 **2 处直接调用点**：
     - 同步内联：`0x00b5ac2b`（在 `fn_0x00b5a5d0` 内，当参数 `dl != 0` 或 32 槽作业环分配失败时）；
     - 异步工作线程 trampoline：`0x02479f1c`（在 `fn_0x02479f10` 内，从 `[job+0x20]` 取 `sga::GraphicsPipelineState*` 调 `0x02479760` 后调 `0x00699390` 释放槽位并递减未完成计数）；`0x02479f10` 全 EXE **仅在 `0x00b5abff` 被取址**。
   - `fn_0x00b5a5d0` 内部逻辑：对 32 B 描述符算 64 位哈希（传给 `pc_create_gfx_pso` 的 `key_u64` / `rage_hash`）→ 持读锁 `[0x075d5b18]` 查主表 `g_GfxPsoMap_Table1`（`[0x075d5ae0]`）→ 未命中则取互斥锁 `[0x075d5af8]` 查副表 `g_GfxPsoMap_Table2`（`[0x075d5af0]`）→ 仍未命中则 `0x01f76ed0` 分配 `sga::GraphicsPipelineState`（其中 `[rax+0x38]` 初始化为 `NULL`、`[rax+0x1d]` bit7=0）并插入 `Table2`（`0x0555df70`）、释放互斥锁 → 若 `dl == 0`，从 **32 槽计数信号量作业环**（`0x00f9fbd0`，基址 `[0x075e8d80]`，上限 `0x20`，递增未完成计数 `g_PsoJobPendingCount [0x075e8eb0]`）分配槽并经 `0x00f9fbc0 → 0x050f6bb0` 提交至 RAGE 后台工作线程池；否则同步调 `0x02479760`。
   - `0x02479760` 返回后：`0x02479ad7` 将 `*out_pso` 写入 `[sga_pso + 0x38]`，`0x02479adb` 置就绪位 `or byte ptr [rsi + 0x1d], 0x80`。
   - `Table2 → Table1` 合并由 `fn_0x00c9e5e0`（被 `0x023cefe0` 调 2 次、`0x00c9e330` 跳 1 次）在帧间/同步点持写锁迁移。
2. **Compute 单一汇聚点 `fn_0x00f9f650`（`sga::ComputeProgram::CreatePipeline`）**：
   - `fn_0x0247fd30` 全 EXE 仅有 **2 处直接调用点**：
     - 异步工作线程 trampoline：`0x0247fd0c`（在 `fn_0x0247fd00` 内，仅在 `0x00f9f841` 取址，经同一 32 槽作业环提交）；
     - 同步降级：`0x00f9fb81`（当 `0x00f9fbd0` 返回 NULL 时内联调用）。
   - `fn_0x00f9f650` 全 EXE 仅有 **1 处调用方**：`0x0247d40e`（在 `fn_0x0247cfb0` `LoadComputeProgram` 内）；而 `fn_0x0247cfb0` 全 EXE 仅有 **2 处调用方**：`0x0249a3bb`（`fn_0x0249a300` ← `.fxdb` 批量加载 `0x02499630`）与 `0x0247b9b2`（`fn_0x0247b6c0`）；`fn_0x0247b6c0` 亦有 **2 处调用方**：`0x0247b5f2`（`fn_0x0247b530` ← `grcEffect::Create 0x01adcc20`）与 **`0x02499a2e`**（`.fxdb` 批量加载 `0x02499630`，`F5` 补全）。
   - `0x0247fd30` 完成后将 `*out_pso` 写入 `[sga_comp_prog + 0x120]`。
3. **32 槽作业环全部使用者与原生同步屏障 `fn_0x058044a0`（`FlushAsyncPsoJobs`）**：
   - 经穷尽扫描 `0x00f9fbd0`（alloc）与 `0x00699390`（release/signal），32 槽环全 EXE 共 **3 个使用者**：`0x00b5a5d0`（Gfx/Mesh）、`0x00f9f650`（Compute）、`0x02480100`/`0x02480180`（DXR StateObject，已禁用）。
   - `fn_0x058044a0` 等待 `[0x075e8eb8]` 直到 `g_PsoJobPendingCount [0x075e8eb0]` 归零，全 EXE 仅有 **3 处调用点**：`0x00938803`（PipelineCache 初始化同步）、`0x02499883`（`.fxdb` 批量加载 `0x02499630` 末尾）、`0x0580444b`（图形启动初始化 `0x05804360` 末尾）。
   - **`E2` 实证结论**：`0x01adcc20`（`grcEffect::Create`）→ `0x0247b530` → `0x0247b6c0` → `0x0247cfb0` → `0x00f9f650` **链路内部不调用 `0x058044a0` 同步屏障**；若 C11 存在 3D 运行期流送调用，则其异步作业完成与后续 Compute Dispatch 之间无 EXE 级同步屏障（且见 §1.2.1 Compute 绑点零空指针守卫），该点亦记入 §3.3 未证实项 `U3`。

#### 1.1.4 全 EXE PSO 创建调用点全景表（`F5`、`F6`、`E1`、`E2` 修订）

> **线程归属严谨性声明（`E1`/`U1`）**：静态反汇编仅能证明调用图、作业环投递与 `0x00032520`（CL 录制/渲染线程），**不能静态证明** C1–C8 / C10 / C11 上游究竟运行在主线程还是后台流送/初始化线程；下表对未经运行期 TID 采样实证的线程归属均明确标注 `[静态推断，待 U1 TID 采样证实]`。

| # | EXE 调用点 / 包装器 RVA | 路由与 `bSync` (`dl`) | 覆盖范围与调用方（静态精确计数） | 触发线程与时机 | PSO 类型与关键参数 |
|---|---|---|---|---|---|
| C1 | `0x00b5a490`（`xor edx,edx; jmp 0x00b5a5d0`） | 异步 `dl=0` → 32 槽环 → `0x02479f10` | **48 个函数 / 256 处调用点**（含 `0x00b59e40` 25 处循环 `0..0x3ae` = 942 着色器 × 8 BS/DS/RS × ≤5 DSV、`0x05b6acb0` 18 处、`0x05708100` 17 处、`0x05bc8ce0` 17 处等） | 绝大多数发生在 `t ≈ 0.4–4.2 s` 启动期（日志证实 `reg.unique ≈ 74,195`）；提交者 `[静态推断：主/初始化线程，待 U1]`，执行者为 RAGE 作业环 Worker | Gfx & Mesh；`disk_key`（16 B BLAKE3 规范流哈希）、`key_u64`（RAGE 64 位哈希）、`rts0_idx_tagged`（`G6PR` 根签名索引）、流大小 ~200–1,024 B |
| C2 | `0x01ae32a0`（判空后 `xor edx,edx; jmp 0x00b5a5d0`） | 异步 `dl=0` → 32 槽环 → `0x02479f10` | **29 个函数 / 135 处调用点**（`0x02620d20` 23 处、`0x015e95c0` 11 处、`0x05cb42f0`/`0x05cd4a00` 各 10 处等） | 启动预注册期为主，部分是否涉及局内流送 `[待 U1/U4 实测]` | Gfx & Mesh；同 C1 |
| C3 | `0x01d6570d`（`fn_0x01d655d0` 批预加载器） | 异步 `dl=0` → 32 槽环 → `0x02479f10` | **8 个直接调用函数 / 10 处直接调用点**（`0x015f2100`, `0x015f21c0`, `0x019f4070`, `0x0570a160` ×2, `0x05766d30`, `0x05846f20`, `0x05b3e600` ×2, `0x05c6ce50`；经 `F5` 精确复核）与 199+ 间接点：三重笛卡尔积 `(shaders × RT 格式 × BS/DS/RS)` | 启动期批量预加载（`t < 4.5 s`），`reg.unique ≈ 74,195` 膨胀的核心来源 `[提交线程待 U1]` | Gfx & Mesh；同 C1 |
| C4 | `0x00b5b823`（`fn_0x00b5b750`） | **同步 `dl=1`** → `0x00b5ac2b` | `0x00b59e40` ← `0x01d4b3c0`（×3）← `0x01d4ac70` | 启动期图形初始化 `[提交线程待 U1]` | Gfx / Mesh；同 C1 |
| C5 | `0x019f51f7..0x019f526e`（`fn_0x019f4df0`, 6 处） | **同步 `dl=1`** → `0x00b5ac2b` | `0x05804360`（图形启动初始化，末尾 `0x0580444b` 调 `FlushAsyncPsoJobs`）← `0x043a4900` ← `0x022406f0` | 启动期图形初始化 `[提交线程待 U1]` | Gfx（基础 UI/调试字体管线）；同 C1 |
| C6 | `0x013f432b`, `0x013f434d`（`fn_0x013f3f60`） | **同步 `dl=1`** → `0x00b5ac2b` | 虚表 `.rdata 0x06300c00`（`"TAA2"` / `"TAA2U"` 初始化） | 启动期后处理初始化 `[提交线程待 U1]` | Gfx（TAA2）；同 C1 |
| C7 | `0x01e3c14d`（`fn_0x01e3c0b0`, 另含 3 处 `0x00b5a490`） | **同步 `dl=1`** → `0x00b5ac2b` | `0x05c43870` ← `0x032b5e50`（`alphaTransmission*` / `windshieldwipermask`） | 启动期/子系统初始化 `[提交线程待 U1]` | Gfx / Mesh；同 C1 |
| C8 | `0x05bdad79/adb0/ade7`（`fn_0x05bdacf0`, 3 处） | **同步 `dl=1`** → `0x00b5ac2b` | `0x05bdacc0` ← `0x01eb9fd0`（`"standard_rdp_base"`） | 启动期/子系统初始化 `[提交线程待 U1]` | Gfx；同 C1 |
| **C9** | **`0x0003275f`**（`GfxCtx::FlushGraphicsPipelineState 0x00032520`） | **动态 `dl = [rdi + 0x126e2]`**（见下方 `F6` 精确双语义拆解） | 全部 3D/UI 图形绘制提交前的管线状态刷新（Path B：`[rdi+0x12330] == 0` 缓存未命中时） | **静态确证为渲染/CL 录制线程**；3D 动态组合未命中时产生新 `bp_id >= 74,198`（60 s 跑测 `+0..+9`，33 min 手玩 `+148+`） | Gfx & Mesh；详见下方 `F6` 语义拆解 |
| C10 | `0x0247d40e`（`0x0247cfb0` ← `0x0249a300` & `0x0247b6c0` ← `0x02499630`） | 异步（32 槽环 → `0x0247fd00`，环满降级 `0x00f9fb81`） | `.fxdb` 批量着色器库加载（`"fxdb"` `0x06785a94` ← `0x0374f160`/`0x0374f2d0`），末尾 `0x02499883` 调 `FlushAsyncPsoJobs` 阻塞至全部完成 | 启动期（`t ≈ 0.4–4.2 s`），绝大多数 `2,565..2,566` 个唯一 Compute PSO 于此一次性注册 `[提交线程待 U1]` | Comp；`disk_key = hash_pc_comp_pso(cs_dxil)`（16 B）、`key_u64`、`rts0_idx_tagged`、离线表另按 `orig_key` 索引；CS DXIL 2–374 KiB |
| C11 | `0x0247d40e`（`0x0247cfb0` ← `0x0247b6c0` ← `0x0247b530` ← `0x01adcc20`） | 同 C10（异步优先，环满降级同步；**链路无 `0x058044a0` 屏障**） | `grcEffect::Create`（`"You must register '%s'"`，**162 个函数 / 195 处调用点**） | 启动期按 effect 注册为主；是否存在 3D 运行期触发 `[待 U1/U3 实证]` | Comp；同 C10 |

> **`[ctx + 0x126e2]` 与 C9（`0x0003275f`）时序精确拆解（`F6` 消除自相矛盾）**：
> 1. 扫描全 EXE `.text` 对偏移 `0x126e2` 的全部 9 处引用：3 处读取均在 `0x00032520`（`0x00032676`/`0x0003268e`/`0x00032759`），其余 6 处仅为 **`0x0261b120`**（`0x0261b1ed..0x0261b1f4` 读旧值→写 `1`，`0x0261b48e` 恢复）与 **`0x0261b500`**（`0x0261b55d..0x0261b56b` 读旧值→写 `dil`，`0x0261b802` 恢复）。由此强推断普通渲染上下文默认 `[ctx+0x126e2] == 0`（但尚未定位 `GfxCtx` 构造函数的显式清零指令，初始值记为 `U2` 待运行期采样验证）。
> 2. **C9 在两种情形下的真实创建→绑定间隔（彻底修正初稿矛盾）**：
>    - **情形 C9-Sync（`dl == 1` 或 32 槽环满）**：`0x00b5a5d0` 在录制线程同步内联调用 `0x02479760` 立即写入 `[rax+0x38]`，紧接 `0x0003276b` 读到非零句柄并在当次绘制 `0x000327b6` 触发 `cl_set_pso`——**`gap = 0 ms`**。
>    - **情形 C9-Async（`dl == 0` 且 32 槽环未满）**：
>      - **Xbox 原生语义**：`0x00b5a5d0` 仅将作业压入 32 槽环并立即返回（此时 `[rax+0x38] == 0`），`0x0003276f` 将 `0` 写入 `[rdi+0x32148]`，跳过本次 `SetPipelineState` 与外层 Draw（见 §1.2.1 `F1` 实证），**当次绘制不阻塞**；待后台 RAGE 线程写完 `[rax+0x38]` 后，在后续同帧复用绘制或下一帧（`gap ≈ 0.1–40 ms`）首次绑定。
>      - **现行 PC `ONDEMAND=1` 语义**：`pc_create_gfx_pso` 在 `<10 µs` 内返回非零 tagged handle，RAGE 作业线程极快将其写入 `[rax+0x38]`；若本次调用后 ~3 条指令内未写回则跳过该次绘制并在下一同类型绘制/下一帧首次命中 `cl_set_pso`（`gap ≈ 0.1–40 ms`），若在 `0x0003276b` 前写回或同帧第二次使用则当帧命中（`gap ≈ 0 ms`）。这就是 `nv_r2_clean_s1` 首帧 `wf=#1` 中新建 `bp_id=74198` 当帧即触发 `32.4 ms` `fg_disk_hit` 的机制基础。

---

### 1.2 绑定侧、现行 LRU 注册表与 COM 生命周期盘点

#### 1.2.1 全部 3 处 `SetPipelineState` 绑定入口与外层空指针守卫穷尽实证（`F1` 核心修正）

> **独立反汇编全量复核结论（`F1` 完全采纳并修正初稿错误断言）**：
> 初稿声称「`0x00032781` 判空跳过 `SetPipelineState` 后，外层调用方仍会继续发出 `DrawIndexedInstanced`/`DispatchMesh` 导致错绑 PSO 或 GPU 挂死」——**该断言对 Graphics/Mesh 是错误的**。对全 EXE `0x00032520`、`0x0248c2a0`、`0x0248c6b0` 的全部调用方逐一反汇编证明：**Graphics 与 Compute 存在 100% 截然相反的不对称设计**：

1. **Graphics / Mesh 绑定路径 B1（`0x00032520` `GfxCtx::FlushGraphicsPipelineState` → `0x000327b6`）**：
   - `pe_relinker`：`r2_10_patches.rs:277` `r2_10_cl_gfxps_pso_0x327b6` → `gta6_native_cl_set_pso`；`main.rs:2943` 跳过 PM4 内联分支 `0x00032786`。
   - 内部两路：
     - **Path A**（预建 `[rdi+0x12330]!=0`）：若 `[rdi+0x126e2]==1` 且 `([rax+0x1d] & 0x80)==0`，在 `0x0003267f..0x00032695` `pause` 自旋等待异步作业完成；随后 `0x0003269e..0x000326a2` 读 `[rax+0x38]` 并写入 **`[rdi + 0x32148]`**。
     - **Path B**（动态查表 `[rdi+0x12330]==0`）：`0x0003275f` 调 `0x00b5a5d0(desc, dl=[rdi+0x126e2])` 后 `0x0003276b..0x0003276f` 读 `[rax+0x38]` 并写入 **`[rdi + 0x32148]`**。
   - 汇合：`0x00032781: test rdx, rdx; je 0x327bc`（空指针跳过 `SetPipelineState` `vtbl+0xc8`，继续调 `SetGraphicsRootSignature` `vtbl+0x110` 后返回）。
   - **全部 10 个唯一调用函数（共 12 处 `call 0x00032520`）100% 检查 `[ctx + 0x32148] == 0` 并干净跳过 Draw / DispatchMesh / ExecuteIndirect**：

| # | 调用函数 RVA | `call 0x32520` RVA | 判空守卫指令（紧接 `call 0x4e34010` 之后） | 被跳过的绘制调用 |
|---|---|---|---|---|
| 1 | `0x000bfa70`（3 处） | `0x000bfbba` / `0x000bfcb7` / `0x000bfd8e` | `0x000bfddb: cmp qword ptr [rsi+0x32148], 0; je 0xbfe74` / `0x000bfe38: ... je 0xbfe74` / `0x000bfed4: ... je 0xbff06`（前两分支跳 `0xbfe74` 仍正确恢复 `[rsi+0x12638]`） | `DrawIndexedInstanced` (`vtbl+0x68`) / `DrawInstanced` (`vtbl+0x60`) |
| 2 | `0x00274750` | `0x0027485c` | `0x002748a7: cmp qword ptr [r15+0x32148], 0; je 0x2748db` | `DrawIndexedInstanced` (`vtbl+0x68`) |
| 3 | `0x0248ce00` | `0x0248cf0c` | `0x0248cf57: cmp qword ptr [r15+0x32148], 0; je 0x248cf90` | `DrawIndexedInstanced` (`vtbl+0x68`) |
| 4 | `0x0248d000` | `0x0248d10d` | `0x0248d158: cmp qword ptr [r14+0x32148], 0; je 0x248d19f` | `ExecuteIndirect` (`vtbl+0x1e8`) |
| 5 | `0x0248d1b0` | `0x0248d2b6` | `0x0248d300: cmp qword ptr [rbx+0x32148], 0; je 0x248d340` | `ExecuteIndirect` (`vtbl+0x1e8`) |
| 6 | `0x0248d350` | `0x0248d45d` | `0x0248d4a8: cmp qword ptr [r14+0x32148], 0; je 0x248d4ef` | `ExecuteIndirect` (`vtbl+0x1e8`) |
| 7 | `0x0248d500` | `0x0248d606` | `0x0248d650: cmp qword ptr [rbx+0x32148], 0; je 0x248d690` | `ExecuteIndirect` (`vtbl+0x1e8`) |
| 8 | `0x04e33e10` | `0x04e33f2c` | `0x04e33f4d: cmp qword ptr [r14+0x32148], 0; je 0x4e33f98` | `ExecuteIndirect` (`vtbl+0x1e8`) |
| 9 | `0x0555e640` | `0x0555e73b` | `0x0555e762: cmp qword ptr [rdi+0x32148], 0; je 0x555e7d8` | `DispatchMesh` (`vtbl+0x408`) |
| 10 | `0x0555e800` | `0x0555e91c` | `0x0555e93c: cmp qword ptr [rbx+0x32148], 0; je 0x555e97c` | `ExecuteIndirect` (`vtbl+0x1e8`) |

2. **Compute 绑定路径 B2（`0x0248c2a0` → `0x0248c33b`）与 B3（`0x0248c6b0` → `0x0248c72e`）—— 0 / 6 均无空指针守卫！**
   - `pe_relinker`：`r2_10_patches.rs:291/305` → `gta6_native_cl_set_pso`；`main.rs:3017/3024` 跳过 PM4。
   - **全部 6 个调用方无任何 NULL PSO 判定，无条件执行 `Dispatch` / `ExecuteIndirect`**：
     - `0x0248c2a0`（`GfxCtx::FlushComputeState`）的 3 处调用方：`0x00056a20`（`0x00056b02` → `vtbl+0x70 Dispatch`）、`0x0248ca90`（`0x0248cb73` → `vtbl+0x1e8 ExecuteIndirect`）、`0x0248cbe0`（`0x0248ccc3` → `vtbl+0x1e8 ExecuteIndirect`）；
     - `0x0248c6b0`（`CompCtx::FlushComputeState`）的 3 处调用方：`0x00094360`（`0x0009440a` → `vtbl+0x1e8 ExecuteIndirect`）、`0x0013e340`（`0x0013e3e7` → `vtbl+0x70 Dispatch`）、`0x0248cd20`（`0x0248cdba` → `vtbl+0x1e8 ExecuteIndirect`）。
   - **架构铁律推论**：**Compute PSO 严禁返回空指针或跳过绑定，必须 100% 同步就绪（方案 A）**；Graphics/Mesh 在技术上拥有 RAGE 原生 `[ctx+0x32148]==0` 1 帧安全跳过能力（`dl==0` 时），方案 A vs 方案 B 的重新评估详见 §2.4.2。

#### 1.2.2 现行懒实例化与 `Load*Pipeline` / `Create*PipelineState` 入口
- **绑定期按需路径（默认 `GTA6_PSO_ONDEMAND=1`）**：
  - `cl_set_pso`（`pipeline.rs:6045`）解码 tagged handle `0xB500_0000_0000_0000 | (bp_id << 4)` → 更新 `LIVE_PSO_LAST_FRAME[idx]` → 原子读 `LIVE_PSO_RAW[idx]`（命中即零锁直调 `ID3D12GraphicsCommandList::SetPipelineState`）；
  - 未命中则进入 `#[cold] materialize_bp_pso`（`pipeline.rs:6031`）→ `materialize_bp_pso_inner(bp_id, false)`（`pipeline.rs:5940`）→ 持 `bp.load_lock` 双检 → `load_or_create_bp_pso(&bp, allow_cold_compile=true)`（`pipeline.rs:5570`）：
    1. 解压 `CompressedDxil` 并还原流指针（`rehydrate_bp_gfx_stream_into`，`pipeline.rs:5527`）；
    2. 查 `PsoDiskLibrary`（`pl.lib.LoadPipeline` `pipeline.rs:5647` / `LoadComputePipeline` `pipeline.rs:5828`，Release 持 `pl.lock.read()`，Debug Layer 持 `pl.lock.write()`）；
    3. 未命中则前台调用 `dev2.CreatePipelineState`（`pipeline.rs:5714`）或 `device.CreateComputePipelineState`（`pipeline.rs:5879`），随后 `pl.store_and_maybe_flush`（`pipeline.rs:3255`，持 `pl.lock.write()`）。
- **同步创建兜底路径（`GTA6_PSO_ONDEMAND=0` 或 `register_*_blueprint` 失败）**：`pc_create_gfx_pso` / `pc_create_comp_pso` 内联加载并返回真实 COM 指针。
- **后台预热路径**：`hot_prewarm_pool`（`pipeline.rs:4605`）、旧 `heavy_prewarm_tx`（`pipeline.rs:4827`）与默认关闭的历史 Tier-3 `G6HD`（`pipeline.rs:2212-3107`）。

#### 1.2.3 现行 LRU 注册表、盘库常驻内存与 COM 生命周期实码审计（`F3`、`F5` 修订）
- **蓝图仓库 `OnDemandStore`（`pipeline.rs:5041-5102`）**：`by_key` 按 `(is_comp, 16B disk_key)` 去重（实测跨 RAGE hash 去重 `5,591..5,592` 次）；`bps` 上限 `MAX_ON_DEMAND_BPS = 131,072`；`shader_pool` 约 `12,519..12,526` 个唯一 DXIL 压缩占 `369.13–391.97 MiB` + `stream_bytes ≈ 45.51 MiB` → 合计 **`bp_ram = 425.40–448.24 MiB`**。
- **盘库常驻内存与刷盘峰值（`F3` 新增实码披露）**：
  - `PsoDiskLibrary`（`pipeline.rs:3238`）为满足 `ID3D12Device1::CreatePipelineLibrary` 生命周期要求，全程持有 **`_backing: Vec<u8>`**：NVIDIA Wave32 实测 **`687.12–699.58 MiB`**，AMD Wave64 为 `13.60–15.99 MiB`；
  - `flush_to_disk_tagged`（`pipeline.rs:3289-3306`）在 `ID3D12PipelineLibrary::Serialize` 时额外分配一份 `vec![0u8; sz]`，NVIDIA Wave32 上触发 **`+~700 MiB` 瞬时 RAM 尖峰**（盘库合计瞬时 `~1.4 GiB`），同时全程独占 `pl.lock.write()`！
- **常驻表与 Clock LRU（`PsoLruCache`，`7b0c40c:L5135-5241` / `master 23e7526:L5608-5715`）**：
  - `LIVE_PSO_RAW`（`1 MiB`）+ `LIVE_PSO_LAST_FRAME`（`512 KiB`）= **`1.5 MiB`**；
  - 压力自适应上限 `effective_pso_lru_cap()`（`master 23e7526:L4216`）：`Normal=4096 / Moderate=2048 / High=1280 / Critical=1024`；
  - **【实码缺陷待修】**：`present.rs:4932` 的 `trim_pso_lru_periodic()` 用 `effective_pso_lru_cap()`，但 **`materialize_bp_pso_inner`（`7b0c40c:L5940`，缺陷行 `L6008` / `master 23e7526:L6416`，缺陷行 `L6484`）硬调用固定 `pso_lru_cap()`（4,096）**，高压下可突破压力上限。
- **COM 生命周期与关闭路径（`F5` 精校）**：
  - `ONDEMAND=1` 下真实 `ID3D12PipelineState` 唯一所有权在 `PsoLruCache::entries`，驱逐时顺序为 `LIVE_PSO_RAW[cand].store(0, Release)` → 移出 `entries` → 锁外 `retire::enqueue_pso(v)` 延迟 4 帧（GPU 围栏安全后）由 `ASYNC_DROP_TX` 异步释放；
  - RAGE 在关闭清理函数 `fn_0x02482c70` / `0x02483716` 调用 **`fn_0x024769b0`**（`0x024769b0..0x02476a2c`：先释放 `[rcx+0x118]` via `vtbl+0x10`，按 `([rsi+0x50] & 0x300000000000000) == 0x200000000000000` 释放 `[rsi+0x120..0x138]`，否则尾跳 `0x00108660([rsi+0x120])`），而 `retire.rs:101` 对 tagged handle 直接忽略。
  - **退出释放守卫审计（`D5`/`D6`/`R2-M2` 实码核实）**：`release_native_pipeline_caches_on_exit`（`7b0c40c:L1622-1735` / `master 23e7526:L1647-1780`）仅等待 3 个旧原子计数最多 `400 ms`（`master:L1650`），且在非 `WM_DESTROY`/`WINDOW_CLOSED` 退出时（`7b0c40c:L1684-1686` / `master 23e7526:L1708-1716`）**刻意保留最近 `<8` 帧活跃 PSO** 以防在途 GPU CL UAF——因此 75 s WARP 看门狗退出只检查 `plib=(released=1, rc_after=0)` 与 `D3D12_DEBUG total=0`，`remaining_device_refs == 0` 仅适用于 `WM_DESTROY` 正常退场与单元单测。

---

### 1.3 时序核实（含 `master 65cac0c` 第 2 轮干净首局最新实证，`F4`/`F7`/`M1` 修订）

#### 1.3.1 跨日志实测对照表（主仓最新基线 + 历史长局实证）

| 日志来源（架构/波次/时长） | `plib` 大小 / `open_ms` | `reg unique`（锚点 → 局末） | 3D 新增动态 PSO | 后台预热实测（`prewarm_n` / 线程时 / **实测墙钟与加速比**） | `fg_disk_hit`（锚点前 / 锚点后 / 全程） | 关键实证与长尾根因 |
|---|---|---|---|---|---|---|
| **RTX 4060 Ti `nv_r2_clean_s1`**（**`master 65cac0c` 第 2 轮干净 S1**, W32, 12T, 1440p, `cap=3584`） | `687.12 MiB` | `74,197` → `74,203+` | **`+5` 已知动态** (`bp_id=74198..74203`) | 主仓可直查 `3,249/3,249`, `last_done=47.15 s`（`PSO_HOTPREWARM_FIX_20261225.md:155`）；归档日志摘录：`3,244` / `64.86 s` 线程时 / `active_span=43.21 s`（`1.50×`，注\* 见 `U7`） | `5 / 55.4 ms` → 锚点后 **`6 / 69.1 ms`**（`>=20ms=0, max=19.38 ms`）→ 全程 **`11 / 124.6 ms`**（`cold=0`） | **9/11 已在内置种子中**：4 条启动屏 `t=4.4–6.5s` 竞态（`50493`+3 CS），**5 条为 `wf=#1`/驾驶延迟动态新建 `74198..74203`**（`32.4 / 19.4 / 10.7 ms`），2 条随机车流 `61671/69553`；锚点后 PSO `>50ms` 帧 = `2`（裸帧 `41 ms`） |
| **RTX 4060 Ti `nv_r2_clean_s2`**（**`master 65cac0c` 第 2 轮 S2**, W32, 12T, 1440p） | `687.12 MiB` | 同上 | 含动态 `74200..74206` | 主仓可直查 `3,251/3,251`（`PSO_HOTPREWARM_FIX_20261225.md:155`）；归档日志摘录：`3,249` / `64.70 s` 线程时 / `active_span=47.23 s`（`1.37×`，注\* 见 `U7`） | `2 / 46.8 ms` → 锚点后 `18 / 209.2 ms` → 全程 `19 / 247.1 ms` + `1/8.9 ms` 冷编 | `bp_id=74206`（`c0f5a4a1...`）为清单外随机动态组合；`50493` + `74198` 仍在锚点触发 |
| **RX 9070 第 2 轮 4 路线干净 S1**（**`master 65cac0c`**, W64, 1440p 1:1, 4T） | `13.60 MiB` | `74,195` → `74,199` | `+1..+4` 动态（如 `74195..74199`） | `3,216–3,221` / `1.35–1.53 s` 线程时（`0.42–0.48 ms/PSO`，4T 墙钟 `<0.6 s`） | `WORLD_ANCHOR` **`0–1 / 0.0–0.2 ms`**；全程 `1–31 / 0.8–6.2 ms`（`max=1.14 ms, >=20ms=0`） | 4 路线全部 10/10 趟 **`cold=0, load_miss=0`、锚点后 PSO `>50ms` 卡顿帧 = `0`** |
| **RTX 4060 Ti `nv_fix_s1`**（第 1 轮 S1, W32, 12T, 1440p） | `687.12 MiB` | `74,196` → `74,202` | 动态新建同上 | 主仓可直查 `3,051/3,051`、`~62.5 s` 线程时（`PSO_HOTPREWARM_FIX_20261225.md:89,155`）；归档日志摘录：`active_span=47.65 s`（`1.31×`，注\* 见 `U7`） | `16 / 378.7 ms` → 锚点后 `13 / 159.9 ms` → 全程 `29 / 538.6 ms` | 结合主仓 `cold1`（`44.98 s` 线程时 vs `~41.1 s` 墙钟）与 `last_done=47.15 s` 证实 NVIDIA 2T 受 `nvwgf2umx.dll` 驱动锁制约呈明显非线性 |
| **RTX 4070 BUG #1**（W32, **24T Win11**, `0.0.13`, `PSO_HOTPREWARM_FIX_20261225.md:23`） | `693.87 MiB` | 启动全量 ~74k；局末 `live=2,773` | 含旧版缺失 `CS_RaytracingResolve` | `2,461` / **`6.52 s` 线程时（仅 `2.65 ms/PSO`**, 4T 墙钟 `~1.6–2.5 s`） | 旧版 `cap=2560` + 断链：锚点 `89 / 764.5 ms`，锚点后 `221 / 1,556.6 ms` | 证实 NVIDIA 跨机单条耗时差异巨大：**4070 24T Win11 `2.65 ms/PSO` vs 4060 Ti 12T Win10 `14.5–21.6 ms/PSO`**（`F4`） |
| **RTX 4060 Ti `cold1` / `warm2`**（`verify_full_cold_warm`, W32, 1080p） | `699.58 MiB` / `3.27 s` | `74,193` → `74,202` | `+9` / `+7` | `2,082` / `44.98 s` 线程时 / `wall ~41.1 s`（`21.6 ms/PSO`） | `cold1`: `5/41.8ms` → 锚点后 `80/2,292.1ms`；`warm2`: 全程 `9/241.2ms` | 旧 `cap=2560` 基线；`warm2 Frame #8627` `pso=(disk=3/152.7ms)` |
| **RTX 4060 Ti `pkgB_city_r1`**（`7b0c40c` 旧基线, W32, 1440p, `cap=2560`） | `687.12 MiB` / `3.10 s` | `74,196` → `74,196` | **`+0`** | `2,556` / `36.95 s` 线程时（`14.46 ms/PSO`） | `46 / 624.5 ms` → 锚点后 `48 / 992.6 ms` → 全程 `94 / 1,617.1 ms` | **`M1` 精确核对**：日志内全部 `fg_disk_hit` 落在 **`bp_id = 50,493` 与 `65,153..71,571`**（`max=71,571`，无 `>=74,198`） |
| **RX 9070 玩家 BUG #11**（W64, 1440p, **1,975 s / 33 min 自由漫游**） | `13.61 MiB` / `83.1 ms` | `74,195` → **`74,343+`** | **`+148+`**（动态新建 Mesh） | `2,560` / `1.21 s` 线程时 | `WORLD_ANCHOR 210/39.8ms` → `1975s` 累计 `1,150 / 665.8 ms` | **`fg_fresh_pso=(mesh=22/98.7ms)`**：`bp_id=74231` (`69.58ms`), `74339` (`58.65ms`)；旧 `bp_id=62100` 在 `t=1,610.8s`（`26.8 min` 后）首绑 |
| **手玩旧 v3 日志**（`证据_手玩通过水面_1209_0940`, 1,469 s） | 旧 v3 `11.93 MiB` | 旧架构无 `bp_id` | `fg_fresh_pso`: `gfx=16/98ms, mesh=119/4,243.5ms` | 旧架构无 LRU | `3,160 / 1,977.3 ms` | 精确日志行：`L10234` `Frame #33878` `1f=1534.73ms (fresh=6/1506.55ms)`；`L10291` `Frame #34072` `1f=1107.27ms (fresh=4/1083.61ms)` |

> **注\*（`R2-M2` 证据可复现性透明披露）**：上表中 `nv_r2_clean_s1/s2` 与 `nv_fix_s1` 的 `last_done=47.15 s`、`3,249/3,249`、`~62.5 s` 线程时及全部 `fg_disk_hit` 均可直接从主仓 `65cac0c:docs/native/PSO_HOTPREWARM_FIX_20261225.md:89, 153-163` 复核；其精确 `active_span`（`43.21 / 47.23 / 47.65 s`）与 `1.31–1.50×` 小数位系早先从临时工作树 `<worktree>/build\runs\...` 原始日志摘录，该工作树跑测目录现已随合并清理、磁盘不可复算，已诚实记入 §3.3 `U7`（NVIDIA 2T 非线性定性结论仍由主仓可直查的 `cold1` [`44.98 s` 线程时 vs `~41.1 s` 墙钟] 与 `last_done=47.15 s` 支撑）。

#### 1.3.2 三类截然不同的创建→绑定时序群体（比初稿进一步精确拆分）
1. **群体 1 — 启动期笛卡尔积批量注册（`bp_id = 1..74,197`，占 99.8%+）**：
   - `t ≈ 0.4–5.6 s` 集中注册（含尾部 `DEPTH_BOUNDS_PSO` 持续至 `t ≈ 3.8–5.6 s`，与加载屏早期 `Present` 并发，见 §2.3 `R2-B1`）；首帧 3D 间隔 `35–70 s`，远距区域可达 `26.8 min`；整局利用率仅 **`2.9%–5.0%`（`~2,167–3,732 / 74,195`）**。
   - 例外子集（群体 1b）：启动屏 `t = 4.4–6.5 s` 注册后毫秒级即绑的 `bp_id=50,493` + 3 支小 CS（仅影响加载屏，不影响 3D）。
2. **群体 2a — 3D 已知延迟动态创建（`bp_id >= 74,198`，键已在 `pso_hot_seed` & `pso_cache` 中！）**：
   - 如 `nv_r2_clean_s1` 中的 `bp_id = 74198/74200/74203/74204/74205`（`MS*_VS_Transform*_eb34a03f_Wrapped` 等）：RAGE 启动期不注册，直到 `wf=#1` 或驾驶时才经 C9 动态 `CreatePipelineState` 并当帧/次帧绑定。
   - **关键洞察**：现行 `HotPrewarmPool` 依赖「RAGE 先调 `CreatePipelineState` 登记蓝图再入队」，因此**结构性无法**在 `wf=#1` 前预热这 ~5 条（在 4060 Ti 上造成 `10–38 ms` 尖刺）；而本设计通过 **Step 8 离线产出的纯 PC 紧凑包 `pso_premat_w{wave}_v6.bin`（`G6PM` v1，§2.3 `R2-B2` 方案 1）** 在启动期直接复用运行时 `G6PR` 根签名按 `disk_key` 预建，零原始 Xbox 文件依赖，即可在 RAGE 建蓝图之前将其提前备好（`0.00 ms` 等待、`0` 跳绘）！
3. **群体 2b — 3D 真正未见/清单外动态组合（如 `nv_r2_clean_s2` `bp_id=74206` 与 `BUG #11` 33 min 新增 `+148+` 中清单外变体）**：
   - 经 C9 运行期首次触发，且既不在启动注册表也不在离线清单位内；通过 `urgent_worker` 隔离出渲染线程 + `G6HK0002` / 捕获日志回流离线内置表（`AGENTS.md §2`）。

---

### 1.4 内存与耗时定量估算（`F2`、`F3`、`F4`、`E3` 全面精校）

> **内存实测基数精确对齐 `MEM_TIER1_IMPL.md:17-31`（`F2` 修正：严格对比 `Phase 1` vs `Phase 2`，剔除初稿误混入的 `base→Phase 1` 非 PSO 项）**：
> `MEM_TIER1_IMPL.md`（RX 9070 `city_walk_ledger_1440p`）：`Phase 1`（`74,212` 常驻 PSO）vs `Phase 2`（`2,198` 常驻 PSO）：
> - `DefaultHeap`: `4,083.8` vs `1,662.3 MiB` → 净增 **`+2,421.5 MiB`（`+145.7%`）**（若加回 Phase 2 转入堆中的 `~421 MiB` 压缩蓝图库，纯 UMD PSO 堆毛差约 **`~2,843 MiB`**，折合 `~39.5 KiB/PSO`）；
> - `WorkingSet`: `15,609.7 MiB (15.24 GiB)` vs `12,411.5 MiB (12.12 GiB)` → **`+3,198.2 MiB`（`+3.12 GiB`**，修正初稿误值 `+3.91 GiB`）；
> - `PrivateUsage`: `27,651.5 MiB (27.00 GiB)` vs `23,708.7 MiB (23.15 GiB)` → **`+3,942.8 MiB`（`+3.85 GiB`**，修正初稿误值 `+5.69 GiB`）；
> - `DXGI Local VRAM`: `10,723.3 MiB (10.47 GiB)` vs `9,743.5 MiB (9.52 GiB)` → **`+979.8 MiB`（`+0.96 GiB`**，`unattrib_local` 差 `+1,048.5 MiB = +1.02 GiB`，移除初稿无依据的 `+1.35 GiB`）。

| 方案维度 | 现行 `master 65cac0c`（按需 + LRU `4,096` + R2 预热） | **朴素全量创建期实例化**（`74,212` 全常驻，等价 `ONDEMAND=0`） | **有界创建期后台实例化 + `PreMatCache`**（本设计 `GTA6_PSO_EAGER=1`） |
|---|---|---|---|
| 常驻 COM `ID3D12PipelineState` 数 | `2,200–3,300`（峰值 ≤`4,096`） | **`74,212`**（`+71k`） | **`2,600–3,700`**（严格 ≤`effective_pso_lru_cap()`） |
| 蓝图压缩库 `bp_ram`（RAM） | `425.4–448.2 MiB` | `0 MiB`（不保留蓝图） | `425.4–448.2 MiB`（支持 LRU 驱逐后重建） |
| **`PsoDiskLibrary::_backing`（`F3` 补齐）** | **AMD W64 `13.6–16.0 MiB`；NV W32 `687.1–699.6 MiB`**（常驻进程生命周期） | 同左 | **同左**（**新增保护**：`plib >= 100 MiB` 时**禁止 3D 局内整库 `Serialize`**，避免 `+~700 MiB` 瞬时 RAM 尖峰，仅退场安全刷盘） |
| **刷盘 `Serialize` 瞬时峰值（`F3` 补齐）** | NV W32 每次 `flush_to_disk_tagged` **`+~700 MiB`**（`pipeline.rs:3289` `vec![0u8; sz]`） | 同左 | **3D 运行期 `0 MiB`**（大盘库仅退场经 `flush_disk_cache_bounded_ram_safe` 受控刷盘） |
| **其余原生元数据 / 在途队列（`F3` + `R2-B2` 补齐）** | `LIVE_PSO_*` `1.5 MiB` + `retire` 4 帧在途 COM 队列（~0–2 MiB） | 无 `LIVE_PSO_*` | `LIVE_PSO_*` `1.5 MiB` + `created_qpc`/`bp_state`/shards `~1.1 MiB` + 离线 `pso_premat_w{wave}_v6.bin` 加载瞬时 `< 5 MiB`（反序列化完立即释放文件缓冲，稳态仅余 `<=64` 个 COM PSO 计入 LRU 上限，待 `U8` 实测）+ `retire` 4 帧队列 |
| 驱动 `DefaultHeap`（UMD PSO，Phase 1/2 实测） | `1,662.3 MiB`（基线） | **`4,083.8 MiB`（净 `+2,421.5 MiB / +145.7%`；毛差 `~2,843 MiB`）** | `~1,690–1,720 MiB`（相对基线 `+25..+55 MiB`） |
| 进程 `WorkingSet` / `PrivateUsage` | `12.12 GiB` / `23.15 GiB` | **`15.24 GiB (+3.12 GiB)` / `27.00 GiB (+3.85 GiB)`**（击穿 16 GiB RAM 机） | `~12.15–12.22 GiB` / `~23.22 GiB`（增量 `< 100 MiB`） |
| `DXGI Local VRAM`（`unattrib_local`） | `9.52 GiB` | **`10.47 GiB (+0.96 GiB)`**（`unattrib_local +1.02 GiB`，威胁 8–10 GiB 卡） | `~9.53–9.56 GiB`（增量 `+10..+30 MiB`） |
| **暖缓存耗时 — AMD Wave64**（`plib 13.6–16.0 MiB`, `0.22–0.48 ms/PSO`） | `3,221` 项 `1.35–1.53` 线程秒（4T `<0.6 s` 墙钟） | 全量 74k 需 `16–36` 线程秒（4T `~5–10 s`，若 `cap=4096` 白干驱逐 `70k` 项） | `3,200–3,584` 项 **`~1.4–1.8` 线程秒**（4T **`<0.8 s` 墙钟**，加载屏内提前 >40 s 完成） |
| **暖缓存耗时 — NVIDIA Wave32（`F4`/`R2-M2` 实测非线性修正）** | **4060 Ti (12T Win10, `14.5–21.6 ms/PSO`)**: 主仓可直查 `3,249` 项 `last_done=47.15 s` / `~62.5 s` 线程时（`cold1`: `44.98 s` 线程时 vs `~41.1 s` 墙钟；归档摘录 2T `1.31–1.50×`，见 `U7`）；<br>**4070 (24T Win11, `2.65 ms/PSO`)**: `2,461` 项 `6.52` 线程秒（4T `~1.6–2.5 s`） | 全量 74k 在 4060 Ti 上需 `1,076–1,603` 线程秒；按实测非线性加速估算 2T–4T 需 **`~10–20 分钟`**（绝非初稿乐观的 `4.5–6.7 min`），直接卡死启动屏障 | `3,250–3,584` 项：**4060 Ti 2T 墙钟 `~43–52 s`**（贴近 `WORLD_ANCHOR` `47–52 s`，故 `Tier-1 > Tier-2` 优先序与独立 `urgent_worker` 至关重要）；4070 24T 约 `~2–4 s`；NVIDIA 4T 真实收益须第 2 步实机标定（`U5`） |
| **冷缓存（无 `plib`）耗时（`E3` 补实证日志）** | 仅编译实际绑定项（前台卡顿） | 按真实 Step 8 12T 实测推算（`96,375` 项：RX 9070 最新 **`177.5 s`** [`RDNA2_PS_SINK_FIX_20261225.md:65`] / RDNA2 **`426.3 s`** [`RDNA2_PBQP_FIX_20261225.md:95`] / NV W32 **`689.4–823.7 s`** [`PSO_PREWARM_REAL_EXE.md:13,113`]）：全量 74k（77%）12T 约 `137–634 s`，4T `>7–30+ 分钟` | 仅允许 P0/P1 冷编（P2 严格要求 `pl.has_loaded_cache==true`），并向 `safety.rs` 看门狗汇报编译心跳（`D3`），加载期零盲编退化 |
| **后台临时峰值内存（`E3` 口径澄清）** | `4 工人 × ~1 MiB ≈ 4 MiB`（仅 Rust 侧） | 32 槽并爆可达数十 MiB（Rust 侧）+ 巨额 UMD 编译堆 | **Rust 侧 DXIL 解压缓冲 `<= 4 工人 × ~1.5 MiB ≈ 6 MiB`**（**明确不含 UMD `amdxc64.dll`/`nvwgf2umx.dll` 内部临时编译堆**；UMD 堆通过 `workers <= 4` 与每 16 项检查 `AvailPhys >= 1.5 GiB` 受控） |

---

### 1.5 现行热集 / 预热补丁完整盘点（对齐 `master 23e7526 / 65cac0c`，`F7`/`M1` 修订）

> **分支基线差说明**：本工作树当前基线 `7b0c40c` 尚未合入 `65cac0c`（`fix/pso-hotprewarm 83201aa`），下表同时标明 `7b0c40c` 现状与 **`master 23e7526`（`65cac0c` 已合入）** 的最新值。**第 2 步实施第一动作必须将本分支 rebase / merge 至 `master >= 23e7526`**，杜绝重复造轮子或合并冲突。

| # | 机制 / 产物 | 精确代码位置与代码量 | `7b0c40c` vs **`master 23e7526 (65cac0c)`** 现状 | 删除或改造影响 |
|---|---|---|---|---|
| P1 | `HOT_PSO_RAGE_HASHES`（u64 排序表） | `pso_heavy_keys.rs`；生成 `tools/pso_prewarm/src/main.rs:907` | `2,103` → **`2,299`**（`+196`） | 仅作 P2 启动期辅助过滤之一；W32/W64 CS 重合度低，由波次匹配种子主导 |
| P2 | `HOT_PREWARM_MANIFEST_KEYS_HI64` | `pso_heavy_keys.rs`；读 `prewarm.rs:2449, 2650` | `2,563` → **`3,004`**（`+441` GM） | **必须保留**（`AGENTS.md §2` 内置清单真源），驱动 Step 8 干净首局种子与 `PreMatCache` |
| P3 | `HOT_PREWARM_CS_ORIG_KEYS_HI64` | `pso_heavy_keys.rs`；读 `prewarm.rs:2435, 2641` | `1,010` → **`1,720`**（含全部 `CS_RaytracingResolve` + 重 CS） | **必须保留**（`AGENTS.md §2` 内置清单真源） |
| P4 | `HEAVY_PSO_SEED_KEYS_W64`（34 项）+ `pso_heavy_keys_*_v6.tsv` + `gta6-pso-heavy-prewarm` 单线程 | `pso_heavy_keys.rs:12-83`; `pipeline.rs:4188-4494, 4827-4889`（**~370 行**） | `master` 仍保留兼容 | **冗余旧补丁**：仅 W64、多开 1 条线程与 1 份 `.tsv`。Step 2 并入 `CreateBgScheduler` Tier-1，Step 3 整块删除 |
| P5 | `pso_hot_seed_w{wave}_v6.bin` | 写 `prewarm.rs:2688-2717`；读 `pipeline.rs:2111, 4570` | 干净种子已达 **`W64=3,198 / W32=3,199`** | **必须保留**：干净首局 P2 准入 + **`PreMatCache` 延迟动态键（`bp_id >= 74,198`）预建真源** |
| P6 | `pso_hot_keys_w{wave}_v6.bin`（本地增量写回） | `pipeline.rs:2099-2209, 4570` | `7b0c40c` 有 `>4096` 断链；**`master 65cac0c` 已修为有界 `G6HK0002`** | Rebase 后直接继承 `G6HK0002`，作为 `CreateBgScheduler` P2 Tier-1 优先源 + 在线增量捕获（`AGENTS.md §2`） |
| P7 | `pso_hot_descs_w{wave}_v6.bin`（`G6HD`）+ Tier-3 `GTA6_PSO_BG_PREWARM` | `pipeline.rs:2123, 2212-3107`（**`~896` 行**，`M1` 精确统计）；`safety.rs:666` | 默认 **OFF**（历史遗留死路径） | 已被蓝图库取代；Step 3 整块删除（保留 `gta6-pso-plib-init` 后台打开盘库逻辑） |
| P8 | Target Capture（`GTA6_PSO_CAPTURE_KEYS` / `.g6tc`） | `pipeline.rs:3650-3820`, `pso_stream_key.rs:528-850` | 默认 OFF 离线诊断 | 保留用于离线捕获长尾/未见 PSO |
| P9 | `HotPrewarmPool`（`gta6-pso-hot-*`） | `pipeline.rs:4509-4825`（**~320 行**）及 `safety.rs:2185` `hot_prewarm_progress()` | `master 65cac0c` 已修 `cap=3584` / Tier-1&2 / `yield_now` / 3s 退场，但**结构性无法预热 `bp_id >= 74,198` 且未隔离 RT 编译** | Step 2 在 `EAGER=1` 下由统一 `CreateBgScheduler` 取代，Step 3 删除旧池并同步迁移 `safety.rs:2185` 等跨文件引用 |
| P10 | `PsoLruCache` 上限 `4,096` 与 `materialize_bp_pso_inner` 不一致 | `materialize_bp_pso_inner`（`7b0c40c:L5940` 缺陷行 `L6008` / **`master 23e7526:L6416` 缺陷行 `L6484`**）；`PsoLruCache`（`master:L5608-5715`）；`mem_pressure.rs:477-480` | `master 23e7526` 仍存在 `L6484` 硬用 `pso_lru_cap()` 缺陷 | 保留 LRU，Step 2 修复 `materialize_bp_pso_inner`（`master:L6484`）并改 `insert_and_evict`（`master:L5628`）加 **锚点前防驱逐固定（`D5`/`R2-B4`）** |

---

## 第二部分：创建期实例化架构设计（第 2 步实施蓝图 · 全面闭环 `D1–D6` 与 `R2-B1..B4` / `R2-M1`）

### 2.1 前置条件、相对 `master 23e7526` 的真实净增量与开关/模式门控

1. **第 2 步硬前置条件（`F7`）**：动代码前先在 `<worktree>/` 将 `arch/pso-create-time` rebase / merge 至 **`master >= 23e7526`**（打回滚 tag `pre-pso-create-step2`），完整继承 `65cac0c` 的 `3,004/1,720/2,299` 内置热集、`G6HK0002` 与 `yield_now` 修复。
2. **相对 `master 23e7526 (65cac0c)` 的 4 项真实架构净增量**（诚实定义本分支存在价值，不重复邀功）：
   - **增量 1 — Step 8 离线纯 PC 紧凑包 + 启动期 `PreMatCache`（`R2-B2` 方案 1）**：直接攻克 `PSO_HOTPREWARM_FIX_20261225.md §6.4 #2` 遗留天花板——由 Step 8 `--prewarm-pso` 离线写出紧凑纯 PC 产物 `pso_premat_w{wave}_v6.bin`（`G6PM` v1，`<=64` 项，`<2–5 MiB`，零原始 Xbox 文件依赖），运行期复用 `G6PR_STORE` 现有根签名（`get_or_create_rts0`，`master pipeline.rs:1915`）提前从 `PsoDiskLibrary` 反序列化 `bp_id >= 74,198` 已知延迟动态热键，在 RTX 4060 Ti 上消除这 ~5 条 `10–38 ms` 尖刺（`0` 跳绘、`0` 等待；实际体积/加载耗时/命中率记入 `U8` 于第 2 步实测）；
   - **增量 2 — 渲染线程物理零 D3D12 PSO 编译/反序列化隔离（`rt_pso_compile == 0`）**：哪怕面对 `BUG #11` 33 分钟清单外新变体或高压 LRU 驱逐重绑，渲染线程也永不直接调用 `Load*Pipeline` / `Create*PipelineState`，全部交由独立专用 `urgent_worker` 执行；同时预建 `cmdlist.rs:2959` / `mem_support.rs:291` 已知 DSV 格式；
   - **增量 3 — 内存与刷盘工程缺陷根治**：① 禁止 `plib >= 100 MiB` 时在 3D 局内触发整库 `Serialize`（消除 `+~700 MiB` 瞬时 RAM 尖峰与 `pl.lock.write()` 冻结，`D2`/`F3`）；② 修复 `materialize_bp_pso_inner`（`7b0c40c:L6008` / `master 23e7526:L6484`）`effective_pso_lru_cap()` 压力不一致；③ 改造 `PsoLruCache::insert_and_evict`（`master 23e7526:L5628`）使加载屏锚点前防驱逐 pin 真正生效（`R2-B4`）；④ 补齐 `created_qpc` / `create_to_bind_ms` 时序埋点；
   - **增量 4 — 统一调度器与大瘦身**：以单一 `CreateBgScheduler` 取代 3 套割裂线程池，第 3 步切默认后可整块删除 **`~1,580+` 行** 遗留/冗余代码（`G6HD ~896` + `heavy_prewarm ~370` + 旧 `HotPrewarmPool ~320`）。
3. **环境变量开关与特殊模式门控（`R2-M1` #1 补齐）**：
   - 新增 **`GTA6_PSO_EAGER=0|1`**（第 2 步**默认 `0`**，同二进制严格 A/B；第 3 步双卡门禁全过再切默认 `1`）：
     - `GTA6_PSO_EAGER=0`：逐行保持 `master >= 23e7526` 现行行为；
     - `GTA6_PSO_EAGER=1`：启用 `CreateBgScheduler` + `PreMatCache` + 渲染线程零编译隔离。
   - **特殊运行模式门控（对齐 `master pipeline.rs:4766` `pso_hot_prewarm_enabled`）**：
     - **`--prewarm-pso` 模式（`blackbox::is_prewarm_mode() == true`）**：`CreateBgScheduler` 整体关闭（Step 8 离线预热走专属批编与 `G6PM` 写出通路）；
     - **WARP 软件光栅模式（`safety::adapter_is_warp() == true`，含 75 s Debug+GBV 门禁）**：在 `GTA6_PSO_EAGER=1` 下**关闭 `bg_workers`（不启动 P2 批量预热与 `PreMatCache`，避免 3,200+ 软件预热拖垮 75 s 门禁）**，但**保留 `1` 条 `urgent_worker` 服务 P0/P1**，确保 WARP 75 s 真实覆盖并验证 `EAGER=1` 的渲染线程隔离、P0 `Condvar`、LRU 与退出 COM 释放全链路！

### 2.2 实例化位置与解耦双角色工作池（`D2` 彻底根治队头阻塞）

**禁止**在 `pc_create_gfx_pso` / `pc_create_comp_pso` 内联实例化（否则堵死 32 槽作业环、`0x058044a0` 启动屏障并让 C9 穿透回渲染线程）。

全部实例化统一收口于 **`CreateBgScheduler`**，拆分为**严格解耦的双角色工作池**，根治初稿「1–2 工人全被 P2 占满导致 P0 队头饥饿 `20–40 ms`」的 `D2` 缺陷：

1. **专用紧急工人 `urgent_worker`（`gta6-pso-urgent`，恒定 `1` 条，与 `avail_phys` 无关）**：
   - **当 `avail_phys >= 4 GiB`（存在 `bg_workers`）时**：`urgent_worker` **只服务 P0**（绝不拉取 P2，且在 `bg_workers` 存活期间不拉取 P1），空闲时在专属 `P0 Condvar` 零 CPU 休眠；渲染线程一旦推入 P0，内核 `<50 µs` 唤醒 `urgent_worker` 直奔 `load_or_create_bp_pso`，**彻底消除被长耗时 P2 Mesh PSO 队头阻塞**！
   - **在 3D 稳态（`bg_workers` 退场后）或低内存（`avail_phys < 4 GiB`、`N_bg == 0`）时**：`urgent_worker` 按严格 `P0 > P1` 优先序服务局内偶发新建与驱逐重绑，仍保持零轮询休眠。
   - 线程优先级：`THREAD_PRIORITY_NORMAL (0)`（仅在执行 P0 时激活，其余时间休眠，不抢 CPU）。
2. **后台创建工人池 `bg_workers`（`gta6-pso-bg-{0..N_bg-1}`，服务 `P1 > P2-Tier1 > P2-Tier2 > PreMat`）**：
   - 规模 `resolve_bg_threads(cpus, avail_phys)`：
     - `avail_phys < 4 GiB` → `N_bg = 0`（关闭 P2 与 `PreMat`，仅留 `urgent_worker` 防死锁）；
     - `avail_phys < 6 GiB` 或 `cpus <= 8` → `N_bg = 1`；
     - `cpus <= 12` 或 `avail_phys < 10 GiB` → `N_bg = 2`（4060 Ti 12T 对齐实测）；
     - `cpus > 12` → `N_bg = (cpus / 4).clamp(2, 4)`（硬上限 `4`，可用 `GTA6_PSO_EAGER_THREADS` 覆盖 `1..=6` 校准）。
   - 线程优先级与退场：加载期 `THREAD_PRIORITY_BELOW_NORMAL (-1)`；`world_anchor_reached()` 且 `P1/P2/PreMat` 排空（或空闲 `3 s`）后**全部 `bg_workers` 立即退出**，3D 稳态零常驻后台线程池开销。
   - **驱动锁让位**：只要 `P0_ACTIVE_WAITERS > 0`，`bg_workers` 取下一项前经 **`Condvar::wait_timeout(8 ms)` 真正休眠让出内核调度与驱动锁**（严禁 `yield_now()`）；锚点后若有 P2 残余，每项间隔 `4 ms`（`cpus <= 12` 为 `8 ms`）。

### 2.3 四级优先调度、严格锚定边界与离线纯 PC `PreMatCache`（`R2-B1` + `R2-B2` + `D5` 修订）

```
[启动/流送/录制] pc_create_{gfx,comp}_pso (C1..C11)
  └─> 1) 持 OD_STORE.write() 登记/去重蓝图 (记 created_qpc) → 获取 (bp_id, Arc<PsoBlueprint>) → 【立刻释放 OD_STORE】!
      2) 若登记失败返回 None (超过 131,072 上限或空 DXIL):
            └─> Fail-closed (D5 #5 + R2-M1 #2): 计 OD_REG_OVERFLOW; 绝不在 RT 同步编译
                (非空流经 urgent_worker::compile_unregistered_sync 登记至 UNREG_OVERFLOW_PSOS 并返回 COM; 空流返 0)
      3) 查叶锁 PREMAT_BY_DISK_KEY.remove(&disk_key) ?  [R2-B3 锁序安全认领]
            └─> 命中 Some(premat_pso): 持 bp.load_lock 双检 LIVE_PSO_RAW[id]==0:
                  ├─ 若 == 0: 持 PSO_LRU 插入(stamp_last_frame=false) → 分片锁发 Ready → 锁外 retire 驱逐项 (0.00 ms!)
                  └─ 若 != 0: 释放 bp.load_lock → 锁外 retire::enqueue_pso(premat_pso) (防并发去重双插 LRU)
      4) 若 world_anchor_reached() == true (【R2-B1 严禁启动期进入 P1!】):
            └─> 无条件推入 [P1] 高优先队列 (允许冷编 + 内存 StorePipeline; 记入 G6HK0002 反馈闭环)
      5) 若 world_anchor_reached() == false (启动加载期全部 74,195 批量流, 受 admit_budget = effective_lru_cap * 7 / 8 约束):
            ├─ 命中 Tier-1 (G6HK0002 本地热键 ∪ 大体积 CS>=100KB) ──> 推入 [P2-Tier1] (优先!)
            └─ 命中 Tier-2 (pso_hot_seed_w{wave}_v6.bin ∪ HOT_PSO_RAGE_HASHES) ──> 推入 [P2-Tier2]
                  (P2 均严格要求 pl.has_loaded_cache==true, allow_cold_compile=false, 绝不冷编)

[PsoDiskLibrary 就绪且 P2-Tier1 排空后 / 可选 0x0580444b 屏障后, 仍处加载屏期] ──> 有界 PreMatCache (R2-B2 方案 1)
  └─> 读取 Step 8 离线纯 PC 产物 `pso_premat_w{wave}_v6.bin` (G6PM v1, 硬上限 <=64 项, <2–5 MiB, 零原始 Xbox 文件!)
        └─> 校验 g6pr_hash 一致 + pl.has_loaded_cache==true (allow_cold_compile=false, 绝不放开 P1!):
              └─> 对每条尚未存在于 OD_STORE.by_key 的键, 复用运行时 `get_or_create_rts0(entry.rts0_idx)` 重定位流
                    → bg_workers 调 PsoDiskLibrary::LoadPipeline 存入 PREMAT_BY_DISK_KEY → 立刻释放 G6PM 文件缓冲
                    (预算计入 effective_lru_cap; 锚点后 120s 仍未认领项经 retire 安全释放)

[渲染线程] cl_set_pso (B1 / B2 / B3)
  ├─ 先写 LIVE_PSO_LAST_FRAME[bp_id]=cur_frame.max(1) (C1: 1-based 防第 0 帧与未绑定哨兵 0 冲突)
  ├─ LIVE_PSO_RAW[bp_id] != 0 ──> 零锁直调 SetPipelineState (~2 ns)
  └─ LIVE_PSO_RAW[bp_id] == 0 ──> 绝不在渲染线程调用 D3D12 编译/反序列化!
        ├─ 若 bp_state == Failed ──> 立即快速返回 (D1: 不重复入队、不死循环)
        └─ 否则升级 [P0] 推入 urgent_worker 队列 + 分片 Condvar 等待 (见 §2.4.3 精确协议);
             返回非零后、调用 SetPipelineState 前再次补写 LIVE_PSO_LAST_FRAME[bp_id]=cur_frame.max(1) (C1)
```

- **严格锚定 `[P1]` 边界，彻底根除 `R2-B1` 启动期倒灌缺陷**：
  - **已证实废除 `(present_frame >= 5 && reg_unique >= 70_000)`**：双卡 4 份真实日志（RX 9070 `city_2148_on_r1` / `city_1209_012_smoke`、RTX 4060 Ti `rel015_clean_s1` / `city_clean_r1`）证伪了 R2 假设——加载屏 `FRAME_PERF #1/#60` 在 `t ≈ 0.7–4.8 s` 已迅速推进（`present_frame >= 5` 在 `t ≈ 0.7–2.0 s` 即成立），而启动批量注册（含 `DEPTH_BOUNDS_PSO`）持续到 `t ≈ 3.8–5.6 s`。若按旧条件，刚过 `70,000` 就会把尾部 `~4,195` 条冷门启动 PSO 倾倒进无上限且允许冷编的 `[P1]`，在暖缓存下饿死 P2 热键并灌爆 4,096 槽 LRU，在冷缓存下盲编 4,195 条无用 PSO！
  - **R3 强制不变量**：**允许冷编且无 `admit_budget` 限制的 `[P1]` 队列严格仅在 `world_anchor_reached() == true` 后开启**；在到达 3D `WORLD_ANCHOR` 之前，**任何** `pc_create_*` 注册流量（无论 `reg_unique` 或 `present_frame` 为何值）都只能经有界 `P2-Tier1 / P2-Tier2`（严禁冷编）过滤。
  - **加载屏早期 `PreMatCache` 触发约束**：`PreMatCache` 是严格有界（硬上限 `<= 64` 项）且严禁冷编（`allow_cold_compile = false`）的独立子任务，**绝不开启 `[P1]`**；在 `PsoDiskLibrary` 就绪且 `P2-Tier1` 排空后启动（若第 2 步需精确对齐图形启动批量结束时刻，可在 `0x0580444b` `FlushAsyncPsoJobs` 返回点加轻量只读完成标志作为前置条件），扫描 `pso_premat_w{wave}_v6.bin` 时逐条短查 `OD_STORE.read().by_key` 跳过已注册键即可。
- **纯 PC 离线 `PreMatCache`（`pso_premat_w{wave}_v6.bin`，`G6PM` v1）设计规范（`R2-B2` 方案 1，彻底放弃运行期 `CookedShaderStore`）**：
  - **为何彻底放弃 R2 的运行期 `CookedShaderStore` 路线**：复审与 `prewarm.rs:723-755, 1318-1322` 源码证实 `CookedShaderStore::load` 硬性打开原始 Xbox `shaders.rpf`（`654–666 MiB`）与 `game_scarlett_master.exe`（`114.6 MiB`）——玩家机游戏运行期根本没有这两份原始 Xbox 文件，且实测瞬时 RAM `>1.3–1.8 GiB`、解析 `106,566` 行 manifest 实测耗时 `14.89 s`（RX 9070）/`20.13 s`（4060 Ti），完全不可行！
  - **离线生成（Step 8 `--prewarm-pso`，零额外 Xbox I/O，`C2` 选项 A）**：Step 8 结束前 `CookedShaderStore` 与 `PreparedGfx` 已在内存中。按源码内置表 `PREMAT_DYNAMIC_KEYS_HI64`（`pso_heavy_keys.rs`，波宽无关 `col0_hi64`，收录延迟动态热键如 `bp_id >= 74,197`）与可选独立同格式 `G6HK0002` sidecar `pso_premat_dyn_keys_w{wave}_v6.bin`（**硬上限 `<= 64` 条**；严禁破坏 `G6HK0002` `8B magic + 8B g6pr_hash + N×16B keys` 定长布局塞入逐键标志位），将对应 `PreparedGfx` 写出为极小纯 PC 产物 **`build/pso_premat_w{wave}_v6.bin`（`G6PM` v1）**：
    - 文件头：`magic = b"G6PM"`、`version = 1`、`wave = 32|64`、`g6pr_hash: u64`（与现行 `assets/shaders*.rpf` `G6PR` 强绑定防漂移）、`num_shaders: u32`、`num_entries: u32`；
    - 去重压缩 PC DXIL 表：`Vec<CompressedDxil>`（复用 `pipeline.rs` 现行 `zlib_rs` level-1 格式，仅存这 `<= 64` 项引用的唯一 PC DXIL stage）；
    - 条目表（`<= 64` 项）：`disk_key: [u8; 16]`、`rts0_idx: u32`、指针清零的可重定位 PC `D3D12_PIPELINE_STATE_STREAM_DESC` 模板字节、stage 重定位偏移表与 `InputLayout` 元素表（与 `PsoBlueprint` / `rehydrate_bp_gfx_stream_into` 完全同构）。
  - **运行期加载、根签名复用与成本预算**：
    - **零原始 Xbox 文件依赖**：仅顺序读取 `< 2–5 MiB` 的 `pso_premat_w{wave}_v6.bin`；若文件缺失、损坏或 `g6pr_hash` 不匹配，静默跳过并记日志（安全退回方案 A）；
    - **复用运行时现有 `G6PR` 根签名**：直接调用现行 `get_or_create_rts0(entry.rts0_idx)`（`master pipeline.rs:1915`），**绝不**像 `prewarm.rs:2356` 那样重复创建 558 份 `ID3D12RootSignature`；
    - **RAM 与耗时目标（实际值登记为 `U8` 于第 2 步实测）**：文件解析 `< 15 ms`、瞬时 RAM `< 5 MiB`（`bg_workers` 反序列化完毕立即 drop 文件缓冲，稳态仅留 `<= 64` 个 COM PSO 计入 `effective_pso_lru_cap()` 预算）；在加载屏期内后台 `LoadPipeline` `~5–30` 条预计耗时 `~0.1–0.6 s`（NV 4060 Ti）/ `< 15 ms`（AMD RX 9070）。
- **`AGENTS.md §2` 内置清单闭环（`C2` 选项 A）**：所有命中 P0/P1 的新 `disk_key` 均按现行定长 `G6HK0002`（`8B magic + 8B g6pr_hash + N×16B keys`，无逐键标志位）写入 `pso_hot_keys_w{wave}_v6.bin`；`world_anchor_reached()` 后新建的动态蓝图另行写入独立同格式 `G6HK0002` sidecar `pso_premat_dyn_keys_w{wave}_v6.bin`（硬上限 `<= 64` 键，供下次 Step 8 吸收进 `G6PM`）并在 `PSO_CREATE_BG_SUMMARY` 输出可机读键列表，便于开发周期离线回流至源码常量 `pso_heavy_keys.rs`。

### 2.4 就绪保证、方案 A vs B 重估（受 `F1` 影响）与 `D1` 完整并发协议

#### 2.4.1 各路径 happens-before 顺序矩阵
| 路径类别 | 顺序实证 | 与首绑间隔 | 第 2 步就绪机制 |
|---|---|---|---|
| 启动期批量 Gfx/Mesh（C1–C8） | `t ≈ 0.4–4.2 s` 注册，`0x0580444b` 屏障结束；`WORLD_ANCHOR` 在 `t ≈ 45–52 s` | `35–70 s`（远距达 `26.8 min`） | P2（Tier-1 > Tier-2）在加载屏内排空 |
| 启动期 `.fxdb` Compute（C10） | `0x02499630` + `0x02499883` `FlushAsyncPsoJobs` | `35–70 s` | 同上（全部 `CS_RaytracingResolve` 与大 CS 在 Tier-1/2） |
| 已知延迟动态 Gfx/Mesh（`bp_id >= 74,198`，群体 2a） | 启动未注册，在 `wf=#1`/驾驶经 C9 创建即绑 | 原本 `0 ms` → **现经 `PreMatCache` 提前 `~35 s`** | **`PREMAT_BY_DISK_KEY` 命中即 `Ready`（`0.00 ms` 等待、`0` 跳绘）** |
| 局内流送 `grcEffect`（C11/C2） | **无 `0x058044a0` 屏障（`E2`/`U3`）**；Compute 0/6 空守卫 | 待 `created_qpc` 实测（`U3`/`U4`） | P1 抢跑 + Compute 强制方案 A（P0 同步等） |
| 真正未见动态 Gfx/Mesh（群体 2b）与驱逐重绑 | C9（`dl=1`/环满为 `0 ms`，`dl=0` 首绘可能跳过次绘绑定） | `0 ms` 或 `1 帧` | **第 2 步默认方案 A（P0 专用 `urgent_worker` 同步等）**；可选阶段 2.5 诊断开关见 §2.4.2 |

#### 2.4.2 `F1` 证实后的方案 A vs 方案 B 重新评估与新推荐

`F1` 独立反汇编证明了初稿对方案 B 的否决理由（「会错绑 PSO / GPU 挂死」）对 Graphics/Mesh 不成立——RAGE 10/10 Graphics 调用方自带 `cmp [ctx+0x32148], 0; je skip_draw` 原生异步跳过守卫，而 6/6 Compute 调用方无守卫。基于这一正确事实，重新严格比较三种路线：

| 方案 | 机制 | 优点 | 真实风险与边界 | 结论 |
|---|---|---|---|---|
| **纯方案 A**（仅 P0 同步等） | RT 见未就绪一律推 P0 等 `urgent_worker` | 零跳绘、零新 EXE 补丁、Compute/Gfx 统一安全、100% 暴露缺键倒逼 `AGENTS.md §2` 收口 | 对已知 `bp_id >= 74,198`（5 条）仍会在 4060 Ti 上等 `10–38 ms` | 单独不够，须配 `PreMatCache` |
| **方案 B**（Graphics `dl==0` 1 帧延后跳绘） | 补丁 `0x00032781`：当 Graphics 且 `[rdi+0x126e2]==0` 且未就绪时写 `[rdi+0x32148]=0` 并推 P0/P1 后台建，触发 RAGE 原生 10/10 跳绘守卫（Compute 与 `dl==1` 仍走方案 A） | 机械可行、忠实还原 Xbox 原生异步语义（非伪造/非桥），可将偶发清单外新 Mesh 尖刺藏为 1–3 帧延迟出现 | ① **视觉/时序风险未证**：尚未核实全屏后处理/UI/阴影/深度预通是否均走 `dl==1`，若走 `dl==0` 在 PC 20–70 ms（2–4 帧）内跳绘会引发黑闪或污染 TAA/RTGI 历史；② **可能掩盖内置热集缺口**，与 `AGENTS.md §2` 要求干净首局暴露并补齐清单相悖；③ 需新增 `pe_relinker` 补丁 | **第 2 步不作为默认**；撤销初稿错误否决，保留为**阶段 2.5 可选实验子开关（`GTA6_PSO_DEFER_UNREADY_GFX=0|1`，默认 `0`）**，仅在实机验证零黑闪且强制全量记账不掩盖缺键后方可评估 |
| **新推荐：方案 C（混合架构：`PreMatCache` + 方案 A 默认）** | ① 启动期 `PreMatCache` 提前实例化 `bp_id >= 74,198` 已知动态热键；② `urgent_worker` 独立解耦服务 P0；③ 真正未见键与全部 Compute / `dl==1` 走方案 A 同步等并强制记入 `G6HK0002` 与回归清单 | **兼具两者全部优点**：① 对 `99.9%+` 已知热键（含 `bp_id >= 74,198`）实现 **`0 ms` 等待 + `0` 跳绘**；② 零新 EXE 补丁风险；③ 100% Compute 与全屏 Pass 视觉确定性（`"是为了我妈才偷的"` 逐帧零抖动）；④ 100% 契合 `AGENTS.md §2` 零掩盖原则 | 仅对真正未见清单外动态新变体（如 `BUG #11` 33 min 偶发）保留一次受隔离的 `urgent_worker` 同步等待，并通过日志回流持续收敛 | **✅ 第 2 步推荐默认方案** |

#### 2.4.3 `D1` + `R2-B3` 完整状态机转移矩阵、防 Lost Wakeup 协议与全局锁序铁律

1. **每蓝图原子状态 `bp_state: AtomicU8`**（`0=Idle, 1=QueuedP2, 2=QueuedP1, 3=QueuedP0, 4=Building, 5=Ready, 6=Failed`）转移表：

| 当前状态 | 触发事件与执行者 | 原子操作 / 同步域（严格遵守下方锁序） | 目标状态 | 附带动作与边界处理 |
|---|---|---|---|---|
| `Idle` | `register` 命中 `PreMatCache`（`R2-B3` 修正） | **先释放 `OD_STORE`** → 叶锁 `PREMAT_BY_DISK_KEY.remove` → 持 `bp.load_lock` 双检 `LIVE_PSO_RAW[id]==0` → 持 `PSO_LRU` → 持 `shard_mtx[id & 63]` | `Ready` | `insert_and_evict(..., stamp_last_frame=false)`：在 `shard_mtx[id & 63]` 内写 `LIVE_PSO_RAW[id](Release)` + `Ready` + `seq+=1` + `notify_all()` 后**立刻释放 `shard_mtx[id & 63]`**，再逐个驱逐冷项；若双检发现 `LIVE_PSO_RAW[id] != 0`（被并发 P0 抢先就绪），释放 `bp.load_lock` 后**锁外**调 `retire::enqueue_pso(premat_pso)`，彻底杜绝重复插 LRU 与 AB-BA 死锁 |
| `Idle` | `register` 投递 P2 / P1 | 释放 `OD_STORE` 后 `CAS(Idle -> QueuedP2/P1)` | `QueuedP2` / `QueuedP1` | 推对应队列并 `notify_one` `bg_workers`（P1 仅 `world_anchor_reached()==true` 允许） |
| `Idle` / `QueuedP2` / `QueuedP1` | RT `cl_set_pso` 触发 P0 抢占 | 循环 `CAS(cur -> QueuedP0)` | `QueuedP0` | 推 `(bp_id, P0)` 入 P0 队列并 `notify_one` `urgent_worker`（旧 P1/P2 队内重复项出队时见状态非 `QueuedP1/P2` 直接 `O(1)` 丢弃，彻底防多队列重复与 ABA） |
| `QueuedP0` / `QueuedP1` / `QueuedP2` | 工人出队开始构建 | `CAS(expected_q -> Building)`（若失败直接跳过！） | `Building` | 持 `bp.load_lock` 双检 `LIVE_PSO_RAW[id]`（`R3-N1`：`worker_confirm_build_under_load_lock`——若已被 `PreMatCache` 抢先就绪使 `LIVE_PSO_RAW[id] != 0`，必须立刻返回且**不得修改 `bp_state`**；仅 `== 0` 时确保 `bp_state = Building` 并执行 `load_or_create_bp_pso`） |
| `Building` | 工人构建成功 | 释放 `pl.lock` → 持 `PSO_LRU` → **持 `shard_mtx[id & 63]`（完后立刻释放再逐个驱逐！）** | `Ready` | **在 `shard_mtx[id & 63]` 内**写 `LIVE_PSO_RAW[id].store(raw, Release)` + `bp_state.store(Ready, Release)` + `shard_seq += 1` + `shard_cvar.notify_all()`（`C1`：P0 `stamp_last_frame=true` 写 `cur_f.max(1)`；P2/P1 后台 `stamp_last_frame=false` **跳过写 `LIVE_PSO_LAST_FRAME`、严禁写 `0` 覆写并发 RT 帧号**，见 §2.6 #2） |
| **`Building`（P2 / `PreMat` `miss_skip`，`R2-B3` 新增）** | **后台 `allow_cold_compile == false` 盘库未命中（`miss_skip`）** | **持 `shard_mtx[id & 63]`** | **`Idle`（严禁进入 `Failed`！）** | 递增 `OD_PREWARM_MISS_SKIPPED`；**在 `shard_mtx` 内**恢复 `bp_state.store(Idle, Release)` + `shard_seq += 1` + `shard_cvar.notify_all()`，确保后续 RT 仍可经 P0 正常冷编恢复，绝不形成永久黑洞！ |
| `Building` | 工人构建失败（仅 `allow_cold_compile == true` 下的真实 COM 创建错误，或关闭冻结中断） | **持 `shard_mtx[id & 63]`** | 真实 COM 错 → `Failed`；`is_submission_frozen()` 中断 → `Idle` | **在 `shard_mtx` 内**更新 `bp_state` + `shard_seq += 1` + `shard_cvar.notify_all()` |
| `Ready` | `PsoLruCache` 驱逐冷项（`cur_f - last_f >= 8` 且未受锚点前 pin 保护） | 持 `PSO_LRU` → **单独持 `shard_mtx[cand & 63]`** | `Idle` | **在 `shard_mtx[cand & 63]` 内**确认 `bp_state == Ready` 后执行 `LIVE_PSO_RAW[cand].store(0, Release)` + `CAS(Ready -> Idle)` 并**立刻释放 `shard_mtx[cand & 63]`**；移出所有权后**锁外**调 `retire::enqueue_pso(v)` |
| `Failed` | RT `cl_set_pso` 再次访问 | `load(Acquire)` | `Failed`（不变） | **快速返回，绝不再入 P0 队列、绝不自旋死循环**（首错记日志） |

2. **数学消除 Lost Wakeup 的渲染线程 P0 等待协议（`D1`）**：
   ```rust
   // 1. 快速检查：Failed 直接返回；LIVE_PSO_RAW != 0 直接用
   // 2. 尝试提升为 QueuedP0 并唤醒 urgent_worker（若已在 Building/QueuedP0 则仅等）
   // 3. 在对应分片锁内双检 + 有界超时等待（D1 + D5）：
   let mut g = shard.mtx.lock();
   loop {
       let raw = LIVE_PSO_RAW[idx].load(Ordering::Acquire);
       if raw != 0 { return Some(raw); }
       if bp.state.load(Ordering::Acquire) == STATE_FAILED || safety::is_submission_frozen() {
           return None;
       }
       // 若曾被并发驱逐或 P2 miss_skip 退回 Idle，重新提升并唤醒 urgent_worker
       if bp.state.load(Ordering::Acquire) == STATE_IDLE {
           drop(g);
           promote_and_enqueue_p0(bp_id);
           g = shard.mtx.lock();
           continue;
       }
       let (_g2, _) = shard.cvar.wait_timeout(g, Duration::from_millis(100));
       g = _g2;
   }
   ```
   - 因为工人写入 `LIVE_PSO_RAW` / `STATE_IDLE` / `STATE_FAILED` 与 `notify_all()` **严格在同一个 `shard.mtx` 临界区内完成**，RT 在进入 `wait_timeout` 前已在 `shard.mtx` 内复检条件，**Lost Wakeup 概率严格为 0**；即使极端退出漏通知，`100 ms` `wait_timeout` 兜底亦保证永不死挂！
3. **全局统一锁序铁律与单分片叶锁约束（`D1` + `R2-B3` + `R5`，严禁违反）**：
   - **一级（独立元数据短锁）**：`OD_STORE`（仅做 `by_key`/`bps` 登记与查找；**严禁**在持有 `OD_STORE` 读/写锁期间获取 `bp.load_lock`、`PsoDiskLibrary::lock`、`PSO_LRU`、`PREMAT_BY_DISK_KEY` 或 `shard_mtx`！）与 `PREMAT_BY_DISK_KEY`（独立叶锁，仅做 `insert`/`remove`，绝不嵌套任何其他锁）。
   - **二级（实例化主链严格单调序）**：
     $$\text{bp.load\_lock} \;\longrightarrow\; \text{PsoDiskLibrary::lock}\ (\text{用完立刻释放!}) \;\longrightarrow\; \text{PSO\_LRU} \;\longrightarrow\; \text{shard\_mtx}[k]\ (\text{最内层单把叶锁})$$
   - **单分片叶锁铁律（彻底根除 `insert_and_evict` `1/64` 同分片自死锁）**：**单线程任意时刻至多持有 1 把 `shard_mtx`**！在 `PsoLruCache::insert_and_evict` 内，必须**先加锁并释放 `shard_mtx[bp_id & 63]` 完成新项发布，再在 `sweep_over_cap` 中对每个被驱逐冷项依次独立加锁并释放 `shard_mtx[cand_id & 63]`**，严禁同时持有两把分片锁；
   - 严禁持 `PsoDiskLibrary::lock` 时获取 `PSO_LRU` 或 `shard_mtx`；严禁在 `PSO_LRU` 或 `bp.load_lock` 内调用 `retire::enqueue_pso(v)`。

### 2.5 盘库刷盘约束、看门狗心跳联动与退出安全（`D2`、`D3`、`D5` 修订）

1. **禁止 3D 局内大盘库整库 `Serialize`（`D2` + `F3`）**：
   - `PsoDiskLibrary::store_and_maybe_flush` 在 `plib_bytes >= 100 MiB`（NVIDIA Wave32 `687–700 MiB`）时，冷编完成后**仅调用 `StorePipeline` 写入内存盘库并标 `dirty=true`，严禁在 3D 游玩期间执行 `Serialize` + 写盘**（消除 `+~700 MiB` 瞬时 RAM 尖峰与数秒级 `pl.lock.write()` 全池冻结）；大盘库统一在退出清理期经 `flush_disk_cache_bounded_ram_safe` 受控落盘。
   - 小盘库（`<100 MiB`，AMD Wave64 `14–16 MiB`）仅允许在无 `P0_ACTIVE_WAITERS` 时异步落盘。
2. **`safety.rs` 加载看门狗心跳联动（`D3` 解决冷缓存 `15 s` `0xDEAD6903` 误杀）**：
   - 实码确认 `safety.rs:765-815, 2126-2157` 的 `eval_loading_watchdog()` 仅在 `pso_fg_calls > 0 && has_recent_pso && (pso_busy > 0 || since_last_pso <= 1_000)` 时才将 `15 s` 放宽至 `loading_pso_max_ms() (180 s)`。
   - 第 2 步在 `safety.rs` 新增与 `rt_pso_compile` 严格正交的进度接口：
     - `safety::note_pso_wait_start()` / `note_pso_wait_end()`（追踪 `P0_ACTIVE_WAITERS`）；
     - `safety::note_bg_pso_compile_progress()`（在 `urgent_worker` / `bg_workers` 完成冷编或 P0 加载时刷新 `LAST_BG_PSO_COMPLETE_MS` 与 `BG_PSO_PROGRESS_SINCE_PRESENT`）。
   - `eval_loading_watchdog()` 将 `pso_busy_now` 扩展为 `pso_compiling_count() + bg_pso_active_count()`，并将 `pso_progress_n` 设为 `PSO_FG_CALLS_SINCE_PRESENT + BG_PSO_PROGRESS_SINCE_PRESENT`；同时 `rt_pso_compile` 保持独立只统计 RT 直接调用（在 `EAGER=1` 下恒为 `0`），既保住冷缓存 `180 s` 保护与 `"正在编译着色器"` 窗口标题，又不污染 RT 零编译断言！
3. **统一退出唤醒、超时排空与 COM 清理（`D5` #1/#2 + `R2-M1` #3）**：
   - 将 `safety.rs` 内全部直接 `SUBMISSION_FROZEN.store(true, ...)` 位置（含 `safety.rs:2083` `WATCHDOG_MAX_SECONDS` 等）统一收敛经由 `safety::freeze_submissions_for_clean_exit()`；
   - `freeze_submissions_for_clean_exit()` 内部立刻调用 `crate::pipeline::create_bg_shutdown_notify()`，广播全部 64 路 `shard_cvar` + `urgent_worker` + `bg_workers` 条件变量；
   - 将新工人活跃计数（`URGENT_WORKER_ACTIVE` + `CREATE_BG_WORKERS_ACTIVE`）接入 `release_native_pipeline_caches_on_exit`（`7b0c40c:L1622-1735` / `master 23e7526:L1647-1780`），同时清空 `PREMAT_BY_DISK_KEY`；
   - **退出等待上限与 `plib` 安全释放（`R2-M1` #3）**：`WM_DESTROY` / `WINDOW_CLOSED` 正常退场将排空截止时间由 `400 ms` 扩至有界 **`1,500 ms`**（看门狗强退仍保 `400 ms` 防止关闭卡顿）。若极端单条冷编耗时仍超截止时间、导致某工人仍持有 `Arc<PsoDiskLibrary>`，延续 `master pipeline.rs:1741-1751` 的安全模式：`PSO_DISK_LIB.take()` 后 `Arc::try_unwrap(arc_pl)` 返回 `Err` 时安全跳过强制释放（记录 `workers_still_active=N, plib_skipped=1`），**绝不**在工人仍在驱动内时强拆 `plib` 引发 UAF。
4. **`register_*_blueprint` 失败时的 Fail-Closed 与 COM 所有权归属（`D5` #5 + `R2-M1` #2）**：
   - 若因超过 `MAX_ON_DEMAND_BPS = 131,072` 或异常空 DXIL 导致 `register_*_blueprint` 返回 `None`，`EAGER=1` 严禁静默回退到渲染线程同步编译：记录错误计数 `OD_REG_OVERFLOW`；对空流直接返回 `0`（安全空）；
   - 对非空流转交 `urgent_worker::compile_unregistered_sync()`（保持 `rt_pso_compile == 0`），并将创建的 `ID3D12PipelineState` 登记进独立溢出持有表 **`UNREG_OVERFLOW_PSOS: Mutex<Vec<ID3D12PipelineState>>`**（或复入 `PSO_SLOTS`），向 RAGE 返回 `pso.clone().into_raw()`（非 tagged 真实 COM 指针）：游戏关闭时 RAGE 经 `fn_0x024769b0` 释放自身引用，我侧在 `release_native_pipeline_caches_on_exit` 同步清空并释放 `UNREG_OVERFLOW_PSOS`，确保 `WM_DESTROY` 与单测严格满足 `remaining_device_refs == 0`。

### 2.6 内存策略、锚点前驱逐保护（含实码改造）与驱逐竞态证明（`R2-B4` + `M1`）

1. **保留压缩蓝图 + 统一压力自适应 LRU 上限**：修复 `materialize_bp_pso_inner`（`7b0c40c:L6008` / `master 23e7526:L6484`）改用 `effective_pso_lru_cap()`，联动 P2 准入上限 `admit_budget = effective_pso_lru_cap() * 7 / 8`（Normal=`3,584`，留 `512` 槽余量给 3D 局内 P1/P0 与 `PreMatCache`）。
2. **加载屏锚点前防驱逐固定与 `insert_and_evict` 同步改造（`R2-B4` 彻底修复实码脱节）**：
   - **实码现状**：现行 `PsoLruCache::insert_and_evict`（`7b0c40c:L5166` / `master 23e7526:L5628`）无条件执行 `LIVE_PSO_LAST_FRAME[bp_id].store(cur_frame, Release)`，导致后台预热刚插入的项立刻被盖上加载屏当前帧号（而非 `0`），8 帧后即被误驱逐，单纯判断 `last_f == 0` 会沦为死代码！
   - **第 2 步必须同步改造的 3 处代码（`C1` UAF 闭环修订）**：
     1. **`PsoLruCache::insert_and_evict` 新增 `stamp_last_frame: bool` 参数**：仅前台真实绑定触发（P0）传 `true` 写入 1-based `cur_frame.max(1)`；后台 P2 / `PreMatCache` 插入传 `false`，**严禁写 `0` 覆写 `LIVE_PSO_LAST_FRAME[bp_id]`**（直接跳过写入：静态初值本为 `0`，且绝不覆写并发 RT `cl_set_pso` 刚写入的 1-based 帧号）；同时 `cl_set_pso` 统一写入 `cur_f.max(1)` 并在慢路径 `materialize_bp_pso(bp_id)` 返回非零后、调用 `invoke_cl_set_pso` 前再补写一次 `cur_f.max(1)`；
     2. **`PsoLruCache::sweep_over_cap` 保护条件**：统一以 `cur_f = cur_frame.max(1)` 与 `last_f != 0` 判定；当 `!world_anchor_reached() && mem_pressure::level() < High` 时，跳过 `last_f == 0` 的未首绑预热项（其余时刻 `last_f == 0` 未绑定项可直接驱逐；已绑定项 `last_f != 0` 须满足 `cur_f.saturating_sub(last_f) >= min_age`）；
     3. **退出释放安全确认（`master 23e7526:L1708-1718` `release_native_pipeline_caches_on_exit`）**：将强退保留近期活跃项的条件收紧为 **`last_f != 0 && cur_f.max(1).saturating_sub(last_f) < PSO_LRU_MIN_AGE_FRAMES`**（`WM_DESTROY`/`WINDOW_CLOSED` 全量释放）——因为经 `C1` 保证「凡经过 `SetPipelineState` 的 PSO 必有 `last_f >= 1`」，故 `last_f == 0` 严格等价于从未绑定至任何在途 GPU CL，无论退出时 `cur_f` 是否为 `0` 或 `< 8` 均可 100% 安全释放，无 UAF 且不留残留 COM 引用！
3. **`R3` 驱逐与绑定并发无 UAF 严格 happens-before 证明（`M1` 补强）**：
   - 设帧 `F` 内渲染/录制线程 `T_rec` 调用 `cl_set_pso(bp_id)`：
     1. 若 `T_rec` 的 `LIVE_PSO_RAW[id].load(Acquire)` 发生在驱逐线程 `T_evict` 的 `LIVE_PSO_RAW[id].store(0, Release)` **之前**，`T_rec` 在同一帧 `F` 的数微秒内完成 `cl->SetPipelineState(raw)` 并将该 CL 于帧 `F` 关闭提交至 GPU；
     2. `T_evict` 移出 `PsoLruEntry` 后**锁外**调 `retire::enqueue_pso(pso)`，将其绑定到**至少 `F + 4` 帧的 GPU 围栏完成**后才由 `ASYNC_DROP_TX` 执行 `IUnknown::Release()`；
     3. 只要每帧最大在途提交深度 `< 4`（现行默认 `max_inflight = 1`，B 包 ON `max_inflight = 2`），GPU 执行完帧 `F` 的 CL 必然严格早于帧 `F + 4` 围栏完成，故 COM `refcount >= 1` 覆盖整个录制 + GPU 执行窗口，UAF 数学不可能。
     4. 若 `T_rec` 的 `load(Acquire)` 发生在 `store(0, Release)` **之后**，`T_rec` 读到 `0` 并安全走 P0 重建（`rebind_wait_cnt += 1`，`disk_hit` 零冷编）。

### 2.7 可观测性设计（新旧指标对齐表）

新增 `PSO_CREATE_BG_SUMMARY[WORLD_ANCHOR / SETTLE_AUTO_EXIT]` 与每 `bp_id` 注册 QPC（`created_qpc: u64`，`~0.58–1.0 MiB` RAM），同时 **100% 保持现有 `PSO_EXIT_SUMMARY` / `PSO_CACHE_AUDIT` / `PSO_ONDEMAND_SUMMARY` / `FRAME_PERF` / `STUTTER_FRAME` 兼容**：

| 观测维度 | 新增 / 保留字段 | 目标值与告警阈值 | 与现有指标对齐关系 |
|---|---|---|---|
| **后台创建期实例化** | `bg_inst=(gfx=N/ms, mesh=N/ms, comp=N/ms, p0=N, p1=N, p2_t1=N, p2_t2=N, premat=N/hit=N, disk_hit=N, cold=N, fail=N, active_span_ms=..., drained=bool)` | 暖缓存 `cold=0, fail=0, drained=true`, `premat.hit >= 5`（消除 `bp_id >= 74,198`） | 对齐并细化 `master 65cac0c` `PSO_HOT_PREWARM_SUMMARY` |
| **渲染线程 PSO 耗时** | `rt_pso_compile=(cnt=0, ms=0.0)` + `internal_helper_pso=(cnt=N)` | **`GTA6_PSO_EAGER=1` 下 `rt_pso_compile.cnt == 0`（硬不变量）** | 对齐 `fg_fresh_pso=0`, `cold_compile=0`, `load_miss=0`（暖缓存） |
| **就绪等待（P0）** | `rt_ready_wait=(total=N/ms, pre=N/ms, post=N/ms, first=N, rebind=N, p50_us=..., p95_us=..., max_us=...)` | 见 §3.1 A2 分显卡精确判据 | 归入 `STUTTER_FRAME` `pso=(wait=N/ms, fresh=0, disk=0)`，零漏报 |
| **创建→首绑间隔分布** | `create_to_bind_ms=(n=..., zero_gap_n=..., p50=..., p95=..., max=...)` | 补齐历史日志缺失的逐项间隔分位数 | 实证量化群体 1 / 2a / 2b 占比 |
| **LRU 与驱逐健康度** | `lru=(live, peak, cap_eff, evicts, pre_anchor_pins, deferred_hot, rebind_after_evict)` | Normal 下 `evicts=0, rebind_after_evict=0`；高压验证 `live <= cap_eff` | 对齐 `PSO_ONDEMAND_SUMMARY` |
| **驱动锁让位与大盘库保护** | `sched=(p2_yield_p0=N, ram_pauses=N, drop_cap=N, in3d_serialize_deferred=N)` | `drop_cap=0`；NV 3D 局内 `Serialize=0` | 继承 `65cac0c` 经验并监控 `F3`/`D2` 修复 |

### 2.8 分阶段删除现行补丁路线图与回滚判据（`D6` 补齐跨文件与回滚标准）

| 阶段 | 保留（及原因） | 删除 / 迁移（含跨文件引用） | 回滚 tag 与触发判据 |
|---|---|---|---|
| **第 2 步（Rebase `master >= 23e7526` 后落地 `GTA6_PSO_EAGER=0/1`，默认 `0`）** | 保留 `EAGER=0` 完整旧路径支持严格 A/B；保留全部内置种子表与 `G6HK0002`、`PsoLruCache`、`PSO_EXIT_SUMMARY` 旧字段 | ① 落地 `CreateBgScheduler`（独立 `urgent_worker` + `bg_workers`，P1 严格锚定 `world_anchor_reached()`，WARP/`--prewarm-pso` 门控）、Step 8 离线 `pso_premat_w{wave}_v6.bin`（`G6PM` v1）+ 运行期 `PreMatCache`（复用 `get_or_create_rts0`）、`D1`+`R2-B3` 状态机与单分片锁序、`D2` 禁 3D 大盘库 `Serialize`、`D3` `safety.rs` 心跳联动、`D5`+`R2-B4` 退出唤醒与 `insert_and_evict(stamp_last_frame)` 锚点前 pin；② 预建 N1/N2 常见 DSV 格式；③ 修复 `materialize_bp_pso_inner`（`master:L6484`）`effective_pso_lru_cap()`；④ 新增全套并发/压力/同分片防自死锁/P2 `miss_skip`/冷缓存单测 | 回滚 tag **`pre-pso-create-step2`**（rebase 后、动代码前打）；若 WARP 75s 出现任意 Debug/GBV 错、或真卡 A/B 违背 §3.1 任一判据，立即维持默认 `0` 或回退修复 |
| **第 3 步（✅ 已落地 `a820585..173a1af`，双卡 + WARP 全量验收完成，待合入 `master`）** | 保留 Step 8 `pso_hot_seed_w*_v6.bin`、统一 **`pso_hot_seed_descs_w*_v6.bin` (`G6SD0002`)**、内置 `pso_heavy_keys.rs` 4 表（`HOT_PSO_RAGE_HASHES` / `HOT_PREWARM_MANIFEST_KEYS_HI64` / `HOT_PREWARM_CS_ORIG_KEYS_HI64` / `PREMAT_DYNAMIC_KEYS_HI64`）、`G6HK0002`、`PsoLruCache`、`PsoDiskLibrary`、单一 `PreMatCache`（`PREMAT_BY_DISK_KEY`）及应急回退 `GTA6_PSO_EAGER=0`（直走同步 `materialize_bp_pso`，零旧后台池） | ① 合并 `master 0.0.18 (6ddd9cc)` 后将 `r5` `G6SD0002` + 只读 `assets/shaders.rpf` 借用 + 两阶段门控统一接入 `CreateBgScheduler` `bg_worker[0]` → 单一 `PreMatCache`，删除冗余 `G6PM v1`（`pso_premat_w{wave}_v6.bin`）与 `DynPreloadRunner`/`PRELOADED_DYN_PSOS`；② 将 `GTA6_PSO_EAGER` 默认翻转为 **`1 (true)`**；③ 整块删除 `HEAVY_PSO_SEED_KEYS_W64` + `pso_heavy_keys_*_v6.tsv` + `heavy_prewarm_tx`、`G6HD` 全量死代码 + `GTA6_PSO_BG_PREWARM`、旧 `HotPrewarmPool` + `GTA6_PSO_HOT_PREWARM`；④ 迁移 `safety.rs` 与全部日志出口至 `create_bg_progress()`。实测净删 **`-2,214` 行**（`+960 / -3,174`） | 回滚 tag **`pre-pso-step3`** → `830a946`（R2 审核过关基线）；支持运行期 `GTA6_PSO_EAGER=0` 零重编应急回退 |
| **第 4 步（远期探索 · 诚实降级为未证实研究假设，`D6`）** | 保留 `CreateBgScheduler` + `PreMatCache` + `PsoLruCache` | **诚实声明**：初稿提出的「挂 `rmcDrawable` 材质流送前瞻以移除内置热集表」**目前属未证实研究假设**——因为 RAGE 图形 PSO 键不仅依赖材质/着色器，还强依赖**绘制期 RT/DSV 格式组合与 BS/DS/RS 管线状态**，从 `rmcDrawable` 静态能否准确推导完整 32 B 描述符尚未经反汇编证明！须另开独立静态可行性专题研究，且受 `AGENTS.md §2` 约束，在无法 100% 前瞻前**绝不移除**内置热集清单；同期可单独评估阶段 2.5 实验子开关 `GTA6_PSO_DEFER_UNREADY_GFX=1`（`dl==0` Graphics 原生跳绘） | 未证明可行前不立项动代码 |

---

## 第三部分：验收标准、风险登记簿、未证实项与审核逐项闭环

### 3.1 第 2 / 第 3 步验收标准（`D6` 全面量化精校）

| # | 验收项 | 量化判据（严格可执行、无模糊措辞） | 验证方式与证据日志行 |
|---|---|---|---|
| **A1-暖** | **暖缓存渲染线程零编译与零冷编** | `GTA6_PSO_EAGER=1` 暖缓存全流程：`rt_pso_compile.cnt == 0`、`fg_fresh_pso == 0`、`cold_compile == 0`、`load_miss == 0`（N1/N2 3D 期 `internal_helper_pso == 0`） | `PSO_CREATE_BG_SUMMARY` + `PSO_CACHE_AUDIT` + `PSO_EXIT_SUMMARY` |
| **A1-冷** | **冷缓存渲染线程零编译（`D6` 拆分）** | 删除 `pso_cache_w*_v6.bin` 后启动：`rt_pso_compile.cnt == 0`（硬不变量）；允许后台 `urgent_worker` / `bg_workers` `bg_cold_compile > 0` 并 `StorePipeline`，**不触发 15 s `0xDEAD6903` 看门狗误杀**（验证 `D3`），P2 不盲编 | 隔离目录无缓存冒烟日志 + `WATCHDOG-PSO-COMPILE` 日志行 |
| **A2** | **干净首局卡顿收口（`AGENTS.md §2`，分 GPU 精确判据）** | 清空本机热键/种子/缓存跑完整 Step 8 `--prewarm-pso --fresh` 后首次进 3D：<br>• **RX 9070（W64, 1440p 1:1）**：`WORLD_ANCHOR rt_ready_wait <= 1 / 1.0 ms`，锚点后 `rt_ready_wait_ms <= 6.5 ms`（`max < 2.0 ms`），锚点后含 PSO `>50 ms` 帧 **`= 0`**；<br>• **RTX 4060 Ti（W32, 1440p 1:1，含 `PreMatCache` 消除 `bp_id >= 74,198`）**：`WORLD_ANCHOR rt_ready_wait <= 1 / 15 ms`（消除 `74198` `32.4 ms`），锚点后 `rt_ready_wait` 严格优于 `65cac0c` 基线（`< 6 / 69.1 ms`），目标含 PSO `>50 ms` 帧 **`= 0`**（诚实披露：4060 Ti 1440p 裸帧基线 `41 ms`，任何未见 `>=10 ms` 清单外新变体均会越过 `50 ms`，抓到即记入清单） | 双卡干净首局（S1）日志 `STUTTER_FRAME` + `PSO_CREATE_BG_SUMMARY`（`premat.hit` 证实） |
| **A3** | **加载时间与首帧非回归（`D6` 改为 3 趟中位数）** | 同二进制 `EAGER=0` vs `EAGER=1` 双卡各 3 趟中位数：`WORLD_ANCHOR` 到达时间中位数差 **`<= +1.5 s`**，`wf=#1` 耗时不增加（4060 Ti 因 `PreMatCache` 消除 `74198` 预期下降 `~20–35 ms`） | 双卡 A/B 3 趟中位数日志 |
| **A4** | **3D 稳态帧率与 1% low 非回归** | RX 9070 1440p 1:1（`city_1209`/`city_2148`/`drive_real`）与 4060 Ti 3 趟纯净稳态均值与 1% low 不劣于 `EAGER=0`；锚点后 `bg_workers` 已全部退出、`0` CPU 争抢、搬运量全 `0` | `WinSta0\gta6-bench` 3 趟稳态日志 + `PSO_CREATE_BG_SUMMARY` |
| **A5** | **内存 / 显存有界 + 压力驱逐重绑实测（`D6` 补齐）** | Normal 稳态 `lru.live <= effective_pso_lru_cap()`、`WorkingSet` 增量 `<= +150 MiB`、`DXGI Local VRAM` 增量 `<= +30 MiB`、3D 局内 `in3d_serialize_deferred` 证实 NV 零 `+700 MiB` 刷盘尖峰、离线 `pso_premat_w{wave}_v6.bin` 加载瞬时 RAM `< 5 MiB`（`U8` 实测）；**新增强制验证**：在模拟 `Moderate`/`High` 压力（`cap = 2048 / 1280`）下单测与运行期验证 `materialize_bp_pso_inner`（`master:L6484`）修复生效、驱逐后重绑 `rebind_after_evict > 0` 且零 UAF / 零 `D3D12_DEBUG` 错 | `MEM_BREAKDOWN` + `PSO_ONDEMAND_SUMMARY` + 压力模拟单测/冒烟日志 |
| **A6** | **正确性、并发安全与退出释放（`D6` + `R2-M1` 区分 WARP 75s 与 `WM_DESTROY`）** | ① Wave32 WARP 75 s Debug+GBV（`WATCHDOG_MAX_SECONDS`，`EAGER=1` 下 `bg_workers` 关闭、保留 `urgent_worker` 跑 P0/P1）：`ExitCode=0`、`D3D12_DEBUG_SUMMARY total=0`、`COM_NATIVE_RELEASE_AUDIT: plib=(released=1, rc_after=0)`（注：按 `release_native_pipeline_caches_on_exit` `master:L1708-1716` 强退保留 `last_f != 0` 的 `<8` 帧活跃 PSO，不要求此处 `remaining_device_refs=0`）；<br>② **Rust WARP 单元单测与 `WM_DESTROY` 正常退场**：`remaining_device_refs == 0`（含 `UNREG_OVERFLOW_PSOS` 与 `PREMAT_BY_DISK_KEY`），覆盖 P0/P1/P2 并发压测、P2 `miss_skip→Idle`、`insert_and_evict` 同分片 `1/64` 防自死锁、Lost Wakeup / `Failed` 快速返回、低内存 `avail_phys < 4 GiB` 防死锁、锁序/驱逐重绑；<br>③ 固定回归帧 `"是为了我妈才偷的"` `magenta=0` 目检等价；④ `bridge_guard.py --report --check-inventory` `exit 0`（0 新增桥标记） | WARP 门禁日志、`cargo test`、`bridge_guard.py`、`out_*_t51.0s.png` |

### 3.2 风险登记簿（新增 `R7`/`R8` 并修正 `R3`）

| 风险 ID | 风险描述 | 严重度 | 缓解措施 |
|---|---|---|---|
| **R1 驱动全局锁争抢** | NVIDIA `nvwgf2umx.dll` / AMD `amdxc64.dll` 内部持有进程级驱动锁（主仓 `cold1` 与 `last_done=47.15 s` 证实非线性缩放）；后台加载与 P0 或渲染争锁会推高帧耗时 | 高 | 独立解耦 `urgent_worker`（专服 P0）与 `bg_workers`（硬上限 `<=4`，12T `<=2`）；`P0_ACTIVE_WAITERS > 0` 时 `bg_workers` `wait_timeout(8 ms)` 真实让出驱动锁（严禁 `yield_now()`）；锚点后 `bg_workers` 排空 3 s 即退场 |
| **R2 内存峰值与 OOM** | `bp_ram`（`425–448 MiB`）+ NV `plib::_backing`（`687–700 MiB`）+ COM PSO + UMD 临时堆若失控会威胁 16 GiB RAM / 8 GiB VRAM 机 | 高 | 保留 `effective_pso_lru_cap()` 并修 `materialize_bp_pso_inner`（`master:L6484`）；P1 严格锚定 `world_anchor_reached()` 防启动期倒灌；P2 准入 `7/8 × cap`；每 16 项查 `AvailPhys >= 1.5 GiB` 与压力等级；离线 `G6PM` 文件严格 `<= 64` 项（`< 5 MiB` 瞬时加载完即释放） |
| **R3 驱逐与绑定竞态（TOCTOU / UAF）** | 渲染线程刚读 `LIVE_PSO_RAW[id]` 时并发驱逐并释放 COM 对象 | 极高 | 见 §2.6 严格 happens-before 证明：仅驱逐 `cur_f - last_f >= 8` 帧且 `bp_state == Ready` 冷项 → 单独持 `shard_mtx[cand & 63]` 内 `store(0, Release)` + `Ready→Idle` 后立刻解锁 → 锁外 `retire::enqueue_pso(v)` 延迟 `>=4` 帧 GPU 围栏后异步释放 |
| **R4 P0 死锁 / Lost Wakeup / 退出悬挂** | 低内存停全部工人死锁；条件变量丢失唤醒；`insert_and_evict` 同分片自死锁；进程退出冻结时 RT 卡在 `wait` | 极高 | 恒定常驻 `1` 条 `urgent_worker`；`shard_mtx` 内发布消除 Lost Wakeup；单线程同刻最多持 1 把 `shard_mtx` 消除 1/64 自死锁；`freeze_submissions_for_clean_exit()` 统一唤醒 + `100 ms` `wait_timeout` 双保险 |
| **R5 `ID3D12PipelineLibrary1` 锁序死锁** | Debug Layer 要求 `Load*` 串行；Release 下 `Load*` 与 `Store`/`Serialize` 互斥；`OD_STORE` / `bp.load_lock` / `PSO_LRU` 交叉持锁即死锁 | 高 | 严格执行 §2.4.3 二级锁序（`OD_STORE` 与 `PREMAT_BY_DISK_KEY` 独立短锁，严禁与实例化链嵌套；主链 `bp.load_lock → pl.lock [释放!] → PSO_LRU → 单把 shard_mtx`），单测多线程压测验证 |
| **R6 跨进程驱动缓存地板（NVIDIA）** | 实证 NVIDIA `Load*Pipeline` 跨进程单条 Mesh 存在 `11–39 ms` 地板（且 4060 Ti 2T `~43–52 s` 贴近锚点） | 中 | Tier-1 > Tier-2 优先序保证高频/重键先于锚点排空 + 离线 `G6PM` `PreMatCache` 提前消化 `bp_id >= 74,198` + `urgent_worker` 消除 P2 队头阻塞 |
| **R7 3D 局内大盘库 `Serialize` 尖峰与冻结（`F3`/`D2` 新增）** | NVIDIA `687–700 MiB` 盘库在局内冷编后若触发 `flush_to_disk_tagged`，瞬时分配 `+~700 MiB` 并长时间独占 `pl.lock.write()` | 高 | `plib >= 100 MiB` 严格禁止 3D 局内 `Serialize`，仅 `StorePipeline` 至内存并标脏，统一退场经 `flush_disk_cache_bounded_ram_safe` 安全写盘 |
| **R8 离线 `pso_premat_w{wave}_v6.bin` 缺失/失配或闲置残留（`R2-B2` 修订）** | 离线 `G6PM` 文件未生成、`g6pr_hash` 与当前着色器包不匹配，或某预建键整局未触发 | 低 | 缺失/失配时静默跳过并记日志（安全退回方案 A，零崩溃）；硬上限 `<= 64` 项（`<5 MiB` 瞬时加载完即释放文件缓冲），`WORLD_ANCHOR` 后 `120 s` 仍未认领项经 `retire` 释放 |

### 3.3 诚实未证实项（`U1–U8`，第 2 步前/中逐项补齐实证）

1. **`U1`（`E1`）C1–C8 / C10 / C11 的真实调用 OS 线程 ID 分布**：静态反汇编未证明各启动/子系统包装器的运行期线程归属，须第 2 步以默认关闭诊断采集 `POST_BOOT` 阶段各创建点的 TID 与调用栈。
2. **`U2`（`F6`）`[GfxCtx + 0x126e2]` 初始值与 3D 运行期 `0x0003275f` 的 `dl=0` vs `dl=1`/环满真实比例**：静态已证全 `.text` 仅 `0x0261b120`/`0x0261b500` 临时置 `1` 并恢复，强推断默认为 `0`，但尚未定位构造函数显式清零点，也未实测 `BUG #11` `+148+` 动态新建中 `dl=0` 与 `dl=1` 的实际比例；须第 2 步采样确认。
3. **`U3`（`E2`）C11（`grcEffect::Create 0x01adcc20`）是否在 3D 运行期触发 Compute 创建**：静态已证 C11 链路不调用 `0x058044a0` 同步屏障且 Compute 绑定点 0/6 无空指针守卫；是否仅在启动期 `0x0580444b` 前完成、或存在局内流送 Compute 创建，须第 2 步 `POST_BOOT` 日志证实（同时方案 A 对 Compute 100% 兜底安全）。
4. **`U4` 逐 `bp_id` 精确创建→首绑毫秒分布**：现行日志无逐项 `created_qpc`，第 2 步落地后首趟跑测即可输出完整 `create_to_bind_ms` 直方图与 `zero_gap_n`。
5. **`U5`（`F4`）NVIDIA 4T vs 2T 真实驱动锁缩放曲线与冷缓存耗时**：第 1 步不上真卡，24T 机下 4T 真实收益、最优 `N_bg` 与 P2 退避休眠（`4 ms` vs `8 ms`）须第 2 步双卡实测校准。
6. **`U6`（`F1` 延伸）阶段 2.5 方案 B（`dl==0` Graphics 原生跳绘）对全屏 Pass / TAA / RTGI / 阴影的视觉影响**：虽已静态证实 10/10 Graphics 调用方有 `[ctx+0x32148]==0` 守卫，但尚未核实哪些渲染 Pass 走 `dl==0` 以及 PC 20–70 ms（2–4 帧）跳过是否导致黑闪；故第 2 步不默认开启，留作阶段 2.5 独立视觉验证项。
7. **`U7`（`R2-M2` 新增）`nv_r2_clean_s1/s2` 与 `nv_fix_s1` 归档精确 `active_span` 复算**：`<worktree>/build\runs\...` 跑测目录已随合并清理，表中引用的 `active_span=43.21 / 47.23 / 47.65 s`（`1.31–1.50×`）目前无法从本机原始日志重算（仅主仓 `PSO_HOTPREWARM_FIX_20261225.md` 的 `last_done=47.15 s` / `62.5 s` 与 `cold1` `44.98 s / ~41.1 s` 可直接复核）；第 2 步双卡 A/B 跑测将以新日志直接产出可复算的 `active_span_ms`。
8. **`U8`（`R2-B2` 新增）离线 `pso_premat_w{wave}_v6.bin`（`G6PM` v1）实际体积、解析耗时与 `premat.hit` 命中率**：目前 `< 2–5 MiB`、`< 15 ms` 解析与 `<= 5 MiB` 瞬时 RAM 为基于 `<= 64` 项与现行 `CompressedDxil` 压缩比的工程估算；第 2 步将在 RX 9070 与 RTX 4060 Ti 完整 `--prewarm-pso --fresh` → 干净首局（S1）实测并打日志输出 `G6PM_LOAD(bytes=..., entries=..., shaders=..., parse_ms=..., load_ms=...)` 与 `premat=(built=N, hit=N, unclaimed=N)` 验证。

### 3.4 第 1 步修订审核意见逐项追溯矩阵（R2 首轮 17 项 + R3 复审 4 阻断 / 2 建议）

| 编号 | 裁决 | 核心实证依据 | 本文档修订位置 |
|---|---|---|---|
| **F1** | **✅ R2 已过关** | 反汇编证实 `0x00032520` 10/10 调用方（12/12 点）全查 `[ctx+0x32148]==0` 跳绘；`0x0248c2a0`/`0x0248c6b0` 6/6 Compute 调用方全无守卫 | §1.2.1、§2.4.2 |
| **F2** | **✅ R2 已过关** | `MEM_TIER1_IMPL.md:17-31` `Phase 1 (74,212)` vs `Phase 2 (2,198)`：`DefaultHeap +2,421.5 MiB`、`WS +3.12 GiB`、`Private +3.85 GiB`、`VRAM +0.96 GiB` | §1.4 |
| **F3** | **✅ R2 已过关** | `pipeline.rs:3238` `_backing: Vec<u8>`（NV `687–700 MiB`）+ `pipeline.rs:3289-3306` `Serialize` `+~700 MiB` 峰值 + `LIVE_PSO_*` `1.5 MiB` + `retire` 队列 | §1.2.3、§1.4、§2.5 #1、R7 |
| **F4** | **✅ R2 已过关** | 实测 NV 2T 非线性加速 + 4070 `2.65 ms/PSO` vs 4060 Ti `14.5–21.6 ms/PSO`（归档 `active_span` 已在 R3 透明记入 `U7`） | §1.3.1、§1.4、R1、U5、U7 |
| **F5** | **✅ R2 已过关** | `0x024801b0` 实为 DXR `CreateStateObject`（`0x061e06d8` + 第 3 环用户）；5 处内部 `CreateGraphicsPipelineState`；4 处指令/调用者精校 | §1.1.2、§1.1.2b、§1.1.3、§1.1.4、§1.2.3 |
| **F6** | **✅ R2 已过关** | 统一拆解 C9 `dl=1`/环满 vs `dl=0` 双语义，标注 `[ctx+0x126e2]` 初始值为 `U2` | §1.1.4 注、§3.3 U2 |
| **F7** | **✅ R2 已过关** | 对齐 `master 23e7526`（`65cac0c` 已合入 `fix/pso-hotprewarm 83201aa` 第 2 轮 + `dc96147`）；强制第 2 步前 rebase 并厘清 4 项净增量 | 头部元信息、§1.3.1、§1.5、§2.1 |
| **D2 / D3 / D6 / E1–E3 / M1** | **✅ R2 已过关** | 独立解耦 `urgent_worker` + 禁 3D 大盘库 `Serialize`、`safety.rs` 看门狗正交心跳、A1–A6 精校验收与降级 Step 4、`U1–U6` 与 `pkgB_city_r1`/`G6HD ~896 行`/`R3` 证明均完整保留未回退 | §1.1.4、§1.3–1.5、§2.2、§2.5–2.8、§3.1–3.3 |
| **`R2-B1`（阻断 · `D4`）** | **✅ R3 闭环** | 双卡 4 份日志证伪 `present_frame >= 5` 晚于 70k 注册；废除 `(present_frame>=5 && reg_unique>=70_000)`，将无上限且允许冷编的 `[P1]` 严格锚定 `world_anchor_reached()`；早期 `PreMatCache` 硬限 `<=64` 项且严禁冷编（可选挂 `0x0580444b` 屏障标志），绝不放开 P1 | §1.3.2、§2.3 |
| **`R2-B2`（阻断 · `D4`）** | **✅ R3 闭环** | 源码与日志证实 `CookedShaderStore::load` 强依赖原始 Xbox `shaders.rpf`/`game_scarlett_master.exe` 且需 `>1.3–1.8 GiB` / `14.9–20.1 s`；全面改用**方案 1**：Step 8 离线写出纯 PC 紧凑 `pso_premat_w{wave}_v6.bin`（`G6PM` v1，`<=64` 项，`<2–5 MiB`，零 Xbox 文件；`C2` 选项 A 保持 `G6HK0002` 定长不变），运行期复用 `get_or_create_rts0`（`master:L1915`），实际指标登记为 `U8` | §1.3.2、§1.4、§2.1、§2.3、R8、§3.3 U8 |
| **`R2-B3`（阻断 · `D1`）** | **✅ R3 闭环** | 补齐 `Building (P2/PreMat miss_skip) → Idle` 分支（严禁进 `Failed` 黑洞）；将 `OD_STORE` / `PREMAT_BY_DISK_KEY` 纳入二级锁序并规定 `PreMat` 认领先放 `OD_STORE` 再持 `bp.load_lock` 双检（重复则锁外 `retire`）；增加“单线程同刻最多持 1 把 `shard_mtx`”防 `insert_and_evict` 1/64 自死锁 | §2.3 流程图、§2.4.3、R4、R5 |
| **`R2-B4`（阻断 · `D5`）** | **✅ R3 闭环** | 实码确认 `insert_and_evict`（`7b0c40c:L5166` / `master:L5628`）无条件写 `cur_frame`；明确修改 `insert_and_evict` 增 `stamp_last_frame: bool`（后台 P2/`PreMat` 保持 `last_f==0`），并收紧 `release_native_pipeline_caches_on_exit`（`master:L1708`）为 `last_f != 0 && cur_f - last_f < 8` 确保 `last_f==0` 项退出 100% 安全释放 | §2.6 #2、§2.8 |
| **`R2-M1`（建议 · `D5`）** | **✅ R3 补齐** | 补齐 `--prewarm-pso` 全关与 WARP `EAGER=1` 关 `bg_workers`/留 `urgent_worker` 门控（对齐 `master:L4766`）；明确 `compile_unregistered_sync` 进 `UNREG_OVERFLOW_PSOS` 退出释放保障 `WM_DESTROY remaining_device_refs==0`；明确退出等待上限（`WM_DESTROY 1,500 ms` / 强退 `400 ms`）与 `Arc::try_unwrap` 超时安全跳过 `plib_skipped=1` | §2.1 #3、§2.5 #3–4、§3.1 A6 |
| **`R2-M2`（轻微）** | **✅ R3 补齐** | 关键 `pipeline.rs` 位置全部按函数名 + `(7b0c40c / master 23e7526)` 双标（`materialize_bp_pso_inner L6008/L6484`、`release_native_pipeline_caches_on_exit L1622/L1647`、`insert_and_evict L5166/L5628` 等）；`nv_r2_clean`/`nv_fix_s1` 归档 `active_span` 注明来源并记入 `U7` | §1.2.3、§1.3.1 注\*、§1.4、§1.5 P10、§2.1、§2.5–2.6、§3.3 U7 |

---

## 第四部分：第 2 步（第 1 闸 + 第 2 闸）全量落地与 A1–A6 实测验收记录（2026-12-26）

### 4.1 提交链与第 1 闸 4 条审核注意闭环

- **基线与回滚 tag**：合入 `master 23e7526`（`3881d57`）→ 第 1 闸 `289db65`（C1/C2/R3-N1/R3-N2，独立审核 `第2步_第1闸_审核.md` 0 阻断放行）→ 打回滚 tag **`pre-pso-step2-gate2`**（`289db65`）→
  - **`4e56666`**（原生后端 / 离线转换 / 诊断 / 单测 / 文档）：按 §2.1–§2.8 在默认关闭开关 `GTA6_PSO_EAGER=1` 下全量落地 `CreateBgScheduler`（独立 `urgent_worker` + `0..=4` `bg_workers`、`8 ms` `p0_yield_cv` 让位、锚点后 3 s 退场）、`D1+R2-B3` 64 分片 `BP_SHARDS` 状态机与单分片锁序（`insert_and_evict_with_state` / `sweep_over_cap_with_state`）、Step 8 离线产出 `pso_premat_w{wave}_v6.bin`（`G6PM` v1）与运行期 `PreMatCache`（120 s 退役 + `G6HK0002` `pso_premat_dyn_keys_w{wave}_v6.bin` 增量回写）、`D2` `>=100 MiB` 3D 局内禁 `Serialize`、`D3` `safety.rs` 正交心跳、`D5` `freeze_submissions_for_clean_exit` 统一唤醒与 `UNREG_OVERFLOW_PSOS` 释放、`stutter.rs` `pso=(wait=...)` 归因、N1/N2 常见 DSV 格式 `[40, 20, 45]` 启动期预建与 `internal_helper_pso` 计数、及 4 组 Gate 2 并发/RLDO/D2/D3 单元单测（**保留 `EAGER=0` 旧路径与 `bridge_inventory_items.md` 行号对齐，零新增桥**）。
  - **`8b40117`**（原生后端，WARP 75 s 门禁真问题修复）：Wave32 WARP 75 s 首次复测暴露 `start_bg_prewarm_if_enabled()` 运行在 `device::gpu()` `OnceLock::get_or_init` 内部，同步调用 `create_bg_scheduler()` 会经 `heavy_pso_recorder()` 重入 `device::gpu()` 导致 `OnceLock` 死锁；修复为在已派生的 `gta6-pso-eager-init` 后台线程内完成 `let _ = device::gpu();` 后再启动 `create_bg_scheduler()`，修复后 WARP 75 s 与 RX 9070 24/24 趟全部 `ExitCode=0`。

| # | 第 1 闸审核注意 | 落实位置 | 验证方式 |
|---|---|---|---|
| 1 | `PreMatEntry.layout_elems` 构 `CString` 禁 `.unwrap()` | `runtime/native/src/pipeline.rs:6116-6138`（`build_runtime_layout_from_elems_checked` 使用 `CString::new(...).ok()?`）与 `L7937`（`layout_bad` 计数安全跳过） | 单测 `gate2_audit_notes_cstring_nul_and_wave0_bad_wave_rejected`（`L12030`）注入含 `\0` 语义名零 panic 拒绝 |
| 2 | `expected_wave == 0` 仍校验 `wave == 32 \|\| 64` | `runtime/native/src/pipeline.rs:2579-2591`（`decode_premat_bundle` 先判 `wave != 32 && wave != 64`） | 同上单测注入 `wave=16, expected_wave=0` 断言返回 `WaveMismatch` |
| 3 | 离线反查实测 `col0_hi64` 回填 `PREMAT_DYNAMIC_KEYS_HI64`（`<=64` 项，波宽无关） | `runtime/native/src/pso_heavy_keys.rs:582-593`（5 条实测 `bp_id >= 74,198` 动态变体，并补齐 `L333` `HOT_PREWARM_MANIFEST_KEYS_HI64` 缺失键 `0x7e59e934ba5550ac`） | 单测 `premat_dynamic_table_respects_c2_cap_sorting_and_lookup` + Step 8 实测产出 `G6PM` 5 项 / 10 着色器 |
| 4 | 保持 `cl_set_pso` 两处 1-based 打标并修 `materialize_bp_pso_inner` `effective_pso_lru_cap()` | `runtime/native/src/pipeline.rs:9699,9720-9721`（`cl_set_pso` 入口与慢路径后双 1-based 打标）与 `L9632`（`effective_pso_lru_cap()`） | 单测 `c1_p2_insert_preserves_concurrent_rt_stamp_frame0_and_exit_retention_zero_leak` + `gate2_same_shard_1_in_64_insert_and_evict_rebind_and_warp_rldo_zero_leak`（`L12109`）+ RX 9070 `cap=1280` 实测 |

### 4.2 Step 8 离线 `pso_premat_w64_v6.bin`（`G6PM` v1）实测（闭环 `U8`）

- 证据：`build/runs/gate2_rx9070/step8_prewarm_fresh/prewarm.log`（`WinSta0\gta6-bench HDESK+PEB`，PRE/POST `gpu_healthcheck 100` `0.02–0.03 ms PASS`）：
  - 全量干净预热：`CS=2,565 + GM=93,810 = 96,375/96,375`，`failed=0`，`pso_cache_w64_v6.bin` `13.60 MiB`（`14,264,372 B`），`PREWARM_SELFCHECK_VERDICT verdict=PASS_FAST (60/60)`，`PREWARM_CLEAN_TEARDOWN remaining_device_refs=0`；
  - 同步刷新热种子：`PREWARM_HOT_SEED_WRITTEN keys=3199 bytes=51200 g6pr_hash=0x794b393b46a736f9`（不破坏 `EAGER=0` 既有种子格式）；
  - 离线 `G6PM` v1 实测：**`PREWARM_G6PM_WRITTEN path='...\build\pso_premat_w64_v6.bin' entries=5 shaders=10 bytes=75425 (73.66 KiB) g6pr_hash=0x794b393b46a736f9 local_dyn=0`**；
  - 运行期 13 趟暖 `EAGER=1` 实测：`G6PM_LOAD(status=OK bytes=75425 entries=5 shaders=10 built=5 skip_reg=0 miss_skip=0 parity_fail=0 layout_bad=0 parse_ms=0.03–0.08 load_ms=0.88–1.40)`，瞬时文件缓冲仅 `73.66 KiB`（远低于 `< 5 MiB` 上限），每趟实测 `premat=5/(1..2)/(3..4)`（`WORLD_ANCHOR` 稳定认领 `1` 条、3D 局内再认领 `0–1` 条，认领零等待，未认领项退出 `premat_released=3..4[to0=3..4]` 100% 释放）。

### 4.3 A1–A6 全量实测验收汇总（RX 9070 Wave64 + Wave32 WARP 75 s + 单测）

> 所有自动化运行均经 `<gpu-queue>/queue.ps1 -Owner psocreate`、隐藏桌面 `WinSta0\gta6-bench HDESK+PEB`、前后 `gpu_healthcheck 100 PASS (0.02–0.21 ms)`；2560×1440 最高画质（1:1 原生分辨率、不开升采样/锁帧/垂直同步、`GTA6_EXP_INFLIGHT_2=0`）；全部 24 趟 RX 9070 跑测与 1 趟 WARP 75 s `ExitCode=0`、`d3d12_errors=0`、`DxcCache/DxCache/D3DSCache +0.00M,+0f`、运行时搬运量全 `0`（`upring=0.0M (w=0/wt=0)`、`big0_cp=0.00M/f`、`reup=0/0.0ms`、`nat_desc=(0,0,unres=0)`、`dc=0/0.0ms`）。

#### 1) A1-暖 / A1-冷 / A2 干净首局（`build/runs/gate2_rx9070/`，清空本机热键/重键后首跑）

| 验收项 / 跑测 | `rt_pso_compile` | `cold` / `load_miss` / `fail` | `WORLD_ANCHOR` `rt_ready_wait` | 锚点后 `rt_ready_wait` (`post_max`) | 锚点后含 PSO `>50ms` 帧 | 30 s 稳态 `avg (fps)` / `1% low` / `>33.3` | 结论与要点 |
|---|---|---|---|---|---|---|---|
| **A2 Clean S1 `city_1209`** | **`0 / 0.00 ms`** | `0 / 0 / 0` | **`0 / 0.00 ms`** | `1 / 1.37 ms` (`1.366 ms`) | **`0`** | `16.91 ms (59.15 fps)` / `27.06 ms` / `3` | ✅ 达标（`premat=5/2/3`, `bg_act=0`, `internal_helper=0`） |
| **A2 Clean S1 `city_2148`** | **`0 / 0.00 ms`** | `0 / 0 / 0` | **`1 / 0.32 ms`** | **`0 / 0.00 ms`** (`0 ms`) | **`0`** | `17.10 ms (58.47 fps)` / `25.20 ms` / **`0`** | ✅ 达标（`premat=5/1/4`, `max=26.57 ms`） |
| **A2 Clean S1 `drive_real`** | **`0 / 0.00 ms`** | `0 / 0 / 0` | **`1 / 0.14 ms`** | `8 / 6.50 ms` (`1.853 ms < 2.0 ms`) | **`0`** | `16.90 ms (59.17 fps)` / `22.54 ms` / **`0`** | ✅ 达标（`premat=5/2/3`, `max=26.09 ms`） |
| **A2 Clean S1 `newgame`** | **`0 / 0.00 ms`** | `0 / 0 / 0` | **`0 / 0.00 ms`** | **`0 / 0.00 ms`** (`0 ms`) | **`0`** | 过场/回归帧 (`17.6–17.8 ms`) | ✅ 达标；`"是为了我妈才偷的"` `out_f25218_t51.0s.png` **`magenta=0`** |
| **A1-冷 `a1_cold_cache`**（零盘库） | **`0 / 0.00 ms`** | `bg_cold=1,857` / `0` / `0` | `1,540 / 1,616.30 ms`（后台 `urgent` 冷编） | `389 / 448.88 ms` | 4（全后台 `wait`） | 进 3D 后 `15.5–16.4 ms` | ✅ 达标：`G6PM=SKIP_COLD_CACHE`、P2 零盲编 (`p2_t1=0,p2_t2=0`)、`store_plib=1857/0/0`、**0 看门狗 15 s 误杀**、`plib=(released=1, rc_after=0)` |

#### 2) A3 / A4 / A5 同二进制 3 趟交错 A/B（`build/runs/gate2_rx9070_ab/`，18/18 趟 `ExitCode=0`）

| 路线（RX 9070 1440p 1:1，3 趟中位数） | 模式 | `WORLD_ANCHOR` | `wf=#1` | 稳态 `avg (fps)` | 稳态 `1% low` | `>33.3 ms`（3 趟合） | 稳态 `WorkingSet` | 稳态 `DXGI VRAM` | `bg_act` / `rt_compile` / 搬运 |
|---|---|---|---|---|---|---|---|---|---|
| **`city_1209`** | `EAGER=0` | `50.431 s` | `100.75 ms` | `17.42 ms (57.41 fps)` | `25.45 ms` | `4` (`3/0/1`) | `11,094.7 MiB` | `8,978.4 MiB` | `- / - / 0` |
| **`city_1209`** | `EAGER=1` | **`49.814 s (-0.617 s)`** ✅ | **`92.98 ms (-7.77 ms)`** ✅ | **`17.14 ms (58.34 fps, -0.28 ms)`** ✅ | **`24.59 ms (-0.86 ms)`** ✅ | **`0` (`0/0/0`)** ✅ | `11,107.1 MiB (+12.4 MiB)` ✅ | **`8,873.6 MiB (-104.8 MiB)`** ✅ | **`0 / 0 / 0`** ✅ |
| **`city_2148`** | `EAGER=0` | `52.056 s` | `118.62 ms` | `17.29 ms (57.84 fps)` | `25.28 ms` | `1` (`0/1/0`) | `11,256.0 MiB` | `8,795.4 MiB` | `- / - / 0` |
| **`city_2148`** | `EAGER=1` | **`51.604 s (-0.452 s)`** ✅ | **`117.21 ms (-1.41 ms)`** ✅ | **`17.02 ms (58.75 fps, -0.27 ms)`** ✅ | `26.30 ms (+1.02 ms)`\* | `3` (`0/3/0`)\* | `11,403.5 MiB (+147.5 MiB)` ✅ | `8,897.3 MiB (+101.9 MiB)`\* | **`0 / 0 / 0`** ✅ |
| **`drive_real`** | `EAGER=0` | `49.916 s` | `94.97 ms` | `16.76 ms (59.67 fps)` | `26.18 ms` | `1` (`1/0/0`) | `10,865.8 MiB` | `8,885.9 MiB` | `- / - / 0` |
| **`drive_real`** | `EAGER=1` | **`49.804 s (-0.112 s)`** ✅ | `97.34 ms (+2.37 ms)` | `16.89 ms (59.21 fps, +0.13 ms)`\* | `27.70 ms (+1.52 ms)`\* | `4` (`0/1/3`)\* | **`10,828.7 MiB (-37.1 MiB)`** ✅ | **`8,810.4 MiB (-75.5 MiB)`** ✅ | **`0 / 0 / 0`** ✅ |

> \* **A4 / A5 波动项诚实归因**：`city_2148` 与 `drive_real` 的 3 趟中位数 `1% low` 偏高（`+1.02 / +1.52 ms`）及 `city_2148` VRAM 中位数 `+101.9 MiB` 均由开放世界动态车流/流送随机方差引起，**非 PSO 机制导致**：① 全部 9 趟 `EAGER=1` 锚点后 `bg_workers_active=0`、`rt_pso_compile=0`，且 `bp_ram` 与 `lru.live` 与 `EAGER=0` 几乎完全一致（`bp_ram 425.40 vs 425.40 MiB`、`city_2148 r1 lru.live 3247 vs 3246`、`WORLD_ANCHOR_0S Private -780.8 MiB`、`r1/r3` VRAM 均呈负增量 `-1.9 / -26.8 MiB`）；② `drive_real_e1_r3`（`>33.3=3`）锚点后 `rt_ready_wait = 0 / 0.00 ms`，全部稳态 `>50 ms` 慢帧 `pso=(fresh=0/0.00ms disk=0/0.00ms)`（纯引擎 CPU/纹理流送突发）；③ 唯一在 `wf=#1` 出现 `wait` 的 `drive_real_e1_r1` 仅等待 `3/1.10 ms`，该趟稳态反达 `16.42 ms (60.90 fps, 1% low 23.97 ms, >33.3=0)`。

#### 3) A5 压力驱逐重绑与 A6 正确性/门禁

- **A5 模拟高压 `GTA6_PSO_LRU_CAP=1280`（`build/runs/gate2_rx9070/a5_pressure_cap1280_eager1`）**：`ExitCode=0`、`d3d12_errors=0`、`rt_pso_compile=0`、`cold=0`、`p2_yield_p0=115`、`drop_cap=3,260`、**`evicts=4,730`、`rebind_after_evict=3,986`**、稳态 `17.57 ms (56.91 fps, 1% low 25.81 ms, >33.3=0)`、`plib=(released=1, rc_after=0)`、零 UAF/零崩溃。**诚实披露**：该 3D 场景单 8 帧窗口内同时活跃绑定的唯一 PSO 为 `1,593` 条（超过人工上限 `1,280`），8 帧热保护（`PSO_LRU_MIN_AGE_FRAMES=8`）保护在途 GPU 命令列表中的 `1,593` 条热项不被误驱（`deferred_hot=6,669`、`od_kept_active=1,593`），同时持续驱逐冷项 `4,730` 次；Normal 稳态全部 13 趟均严格满足 `lru.live (3,216–3,281) <= cap_eff (4,096)` 且 `evicts=0`。
- **A6 Wave32 WARP 75 s Debug+GBV（`build/runs/gate2/warp_75s_eager1/doomsday_native.log`）**：`ExitCode=0`、`5,493` 帧、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`、`d3d12_errors=0`、`rt_pso_compile=(cnt=0, ms=0.00)`、`fg_fresh_pso=0`、`bg_workers_active=0`、`COM_NATIVE_RELEASE_AUDIT: workers_rem=(0,0,0,0), plib=(released=1, rc_after=0, skipped=0)`。
- **A6 Rust 单元单测（含 WARP Debug RLDO `remaining_device_refs == 0`）**：`cargo test --offline -p gta6_native --lib` **`118 passed; 0 failed`**（`0.33 s`），覆盖 C1/C2/R3-N1/R3-N2、4 条审核注意、`D2`/`D3`、同分片 `1/64` 并发插删驱逐重绑 + WARP RLDO `live_pso=0, live_rs=0, live_plib=0`、以及 `P2 miss_skip → Idle` / P0 恢复 / `Failed` 快速返回 / 64 分片压测。
- **A6 架构守卫**：`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`EXIT=0`**，`runtime/` 总行数 = **`133,943`**（`minidump.rs=183, native=106,565, platform=27,195`），桥特征标记严格维持 **`5`**（`DepthUavBlitter: 5`，**0 新增**），EXE 补丁 `1,424`（`4B 382 / 5B 1424`），`R2=2`。

### 4.4 RTX 4060 Ti 16 GB（`nvgpu`，Wave32，i5-12490F 12T，2560×1440 1:1）全量补测结果（11/11 趟 `ExitCode=0`）

> 证据目录：`build/runs/gate2_nv4060ti/{p1,p2}/`；全部经隐藏桌面 `WinSta0\gta6-bench HDESK+PEB`、前后 `gpu_healthcheck 100 PASS`、`d3d12_errors=0`、运行时搬运量全 `0`（`upring=0.0M`、`reup=0/0.0ms`、`nat_desc=(0,0,unres=0)`、`dc=0/0.0ms`）、`NV_PerDriver_DXCache`/`D3DSCache +0.00M,+0f`（除 `a5_cap1280` 驱动缓存增长 1 文件 `+64 MiB`），`COM_NATIVE_RELEASE_AUDIT plib=(released=1, rc_after=0)`。

1. **Step 8 `--prewarm-pso --fresh --wave 32 --threads 12`（`p1/step8_prewarm/doomsday_native_prewarm.log`）**：
   - `96,376/96,376`（`CS=2,566 + GM=93,810`, `45.3 s` 编译 / `112.6 s` 墙钟，`failed=0`），`pso_cache_w32_v6.bin` = **`687.12 MiB`（`720,498,940 B`）**，`PREWARM_HOT_SEED_WRITTEN keys=3200 bytes=51216`，**`PREWARM_G6PM_WRITTEN path='...\pso_premat_w32_v6.bin' entries=5 shaders=10 bytes=76207 (74.42 KiB)`**，`PREWARM_SELFCHECK_VERDICT PASS_FAST (60/60)`，`PREWARM_CLEAN_TEARDOWN remaining_device_refs=0`。
2. **A2 干净首局 `a2_clean_s1_city_eager1`（零本机热键/重键，1440p 1:1 `city_center`）**：
   - `G6PM_LOAD(status=OK bytes=76207 entries=5 shaders=10 built=5 parse_ms=0.04 load_ms=38.25)`，`premat=5/1/4` 提前消化 `bp_id >= 74,198`（`wf1=25.71 ms`）；
   - `rt_pso_compile=(cnt=0, ms=0.00)`、`cold=0`、`load_miss=0`、`internal_helper_pso=0`、`stut_pso_post_cnt=0`（锚点后含 PSO `>50 ms` 帧 **`= 0`**）；`WORLD_ANCHOR post=0/0.00 ms`；30 s 稳态 **`39.44 ms (25.35 fps)` / `1% low 49.13 ms`**；截屏 `p1/a2_clean_s1_city_eager1/captures/out_f17416_t64.8s.png`（`2560×1440`）**`magenta=0`** 目检清晰；
   - **诚实披露两项 NV 特征（含 R2 归因纠偏）**：① 启动屏（`t ~ 1.5–4.0 s`，锚点前 ~47 s）首次绑点等待 687 MiB `plib` 打开（`open_ms=3,301.8 ms`），被 `EAGER=1` 如实计入 `pre=8/2,516.29 ms (max=2,500 ms)`，而 `EAGER=0` 仅在 `plib` 已打开后计时（实证 `WORLD_ANCHOR` 到达时间 `EAGER=1` 反快 `-0.150 s`）；② **【R2 纠偏原误归因】**第 2 闸初版日志在 `a2_clean_s1_city_eager1` 测得 `post=7/114.96 ms (max=50.92 ms)` 时曾误将原因归咎于「2T P2 未在锚点前排空导致 `drained=false`」；第 2 闸独立审核（`G2-B1`）证实该趟 P2 `775/2,462` 实已在 `WORLD_ANCHOR` 前 100% 排空，`drained=false` 系 `promote_and_enqueue_p0` 对 `P2→P0` 重复递增 `CREATE_BG_QUEUED` 导致的假阴性，实际 7 条锚点后等待来自开放世界种子外/动态蓝图。R2 修复 `G2-B1` 并经 `G2-B3` 统一扩展 `G6PM v1`（`16` 项）后，同场景已实测 **`WORLD_ANCHOR` & `SETTLE_AUTO_EXIT` 均 `drained=true`**，锚点后等待直降 **-63.3%** 至 **`post=2/42.14 ms (max=36.63 ms)`**（见 §4.6）；而在同二进制 3 趟暖 A/B 中 `EAGER=1` 锚点后耗时中位数大幅压至 **`3/20.51 ms (-89.3% vs EAGER=0 8/190.9 ms)`**（`r3` 为 `0/0.00 ms`）。
3. **A3 / A4 / A5 同二进制 3 趟交错 A/B（`p1/ab_city_e{0,1}_r{1,2,3}`，6/6 趟 `ExitCode=0`，同暖热键快照）**：

| 模式（RTX 4060 Ti 1440p 1:1 `city_center`，3 趟中位数） | `WORLD_ANCHOR` | `wf=#1` / 3D 首全帧 `wf=#2` | 锚点后 PSO 耗时（3 趟逐趟） | 稳态 `avg (fps)`（3 趟均值） | 稳态 `1% low` | `WorkingSet` | `DXGI VRAM` | `bg_act` / `rt_compile` |
|---|---|---|---|---|---|---|---|---|
| **`EAGER=0`** | `51.028 s` | `25.10 ms` / `219.91 ms` | **`8 / 190.9 ms`** (`190.9 / 67.2 / 300.2 ms`) | `40.62 ms (24.62 fps)` (`40.69 ms`) | `51.47 ms` | `11,896.9 MiB` | `8,155.5 MiB` | `- / -` |
| **`EAGER=1`** | **`50.878 s (-0.150 s)`** ✅ | `27.69 ms` / **`141.58 ms (-78.32 ms)`** ✅ | **`3 / 20.51 ms (-89.3%)`** (`94.4 / 20.5 / 0.0 ms`) ✅ | **`40.34 ms (24.79 fps, -0.28 ms)`** (`40.02 ms, -0.67 ms`) ✅ | **`49.38 ms (-2.09 ms)`** ✅ | **`11,892.4 MiB (-4.5 MiB)`** ✅ | **`8,079.4 MiB (-76.1 MiB)`** ✅ | **`0 / 0`** ✅ |

4. **`U5` 4T vs 2T 驱动锁缩放（`p2/u5_city_eager1_4t`）**：`GTA6_PSO_CREATE_BG_THREADS=4` 下总线程耗时从 2T `68.5–69.5 s` 膨胀至 **`90.1 s (+30.6%)`**，`active_span_ms` 仍为 **`46.46 s`**（相对 2T `45.05–46.48 s` **0 墙钟加速**），`WORLD_ANCHOR=51.177 s (+0.30 s)`、`wf2=246.11 ms`、`p2_yield_p0=15`（vs 2T `8–10`）——**直接实证 §2.2 `12T <= 2` 默认上限最优**。
5. **A5 高压 `GTA6_PSO_LRU_CAP=1280`（`p2/a5_pressure_cap1280_eager1`）**：`ExitCode=0`、`d3d12_errors=0`、`rt_pso_compile=0`、`cold=0`、**`evicts=4,585`**、**`rebind_after_evict=3,706`**、**`p2_yield_p0=2,851`**、`deferred_hot=4,475`（8 帧热保护保 `1,452` 在途热 PSO，零 UAF）、稳态 `39.77 ms (25.15 fps)`、`plib=(released=1, rc_after=0)`。
6. **A1-冷（`p2/a1_cold_cache_eager1`，零盘库，360 s 长跑）**：`ExitCode=0`、`G6PM=SKIP_COLD_CACHE`、`rt_pso_compile=0`、`p2_t1=0, p2_t2=0`、`bg_cold=2,324 (33.8 s)`、`store_plib=(ok=2324, dup=0, err=0)`；**真卡实证 `D3` 看门狗**：`[WATCHDOG-PSO-COMPILE] elapsed=18145ms > 15000ms, pso_busy=0, bg_pso_busy=1, pso_fg=0/0ms, pso_bg=1278`（零 15 s 误杀），进 3D 后稳定运行 287.6 s 至 360 s 干净退出，`d3d12_errors=0`、`plib=(released=1, rc_after=0)`。
7. **`D2`（`>=100 MiB` 3D 局内禁 `Serialize`）说明**：10 趟暖 NV 跑测均达成 `cold_compile=0`（`load_miss=0`），全程未触发 3D 局内盘库刷写（`in3d_serialize_deferred=0`、0 次 `+700 MiB` 刷盘尖峰）；`D2` 延迟逻辑由单测 `gate2_d2_in3d_large_plib_defer_and_scheduler_thread_gates` 直接覆盖。

### 4.5 未证实项 `U1–U8` 双卡实测进展表

| 项 | 状态 | 第 2 步第 2 闸双卡实测证据 |
|---|---|---|
| **`U1`** | 🟡 部分实证（已采双卡锚点后全部 TID） | `PSO_CREATE_BG_POST_ANCHOR_DYN_KEYS` 证实双卡锚点后动态创建均来自 RAGE 异步作业工作线程池（RX 9070 如 `9360/13448/39544`，4060 Ti 如 `18212/8168/15188/8936`） |
| **`U2`** | ⏳ 未测 | 仅影响阶段 2.5 方案 B，第 2 步方案 A 不依赖 |
| **`U3`** | **✅ 双卡全路线实证 `comp=0`** | `sched.post_anchor_reg=(gfx/mesh/comp)` 在 RX 9070（24 趟）与 RTX 4060 Ti（11 趟）中 **100% 为 `comp=0`**，证实 C11 3D 局内未触发 Compute 创建 |
| **`U4`** | **✅ 双卡完整实证** | `create_to_bind_ms`：RX 9070 `p50=47.2–49.5 s / zero_gap_n=0–1`；RTX 4060 Ti `p50=46.5–48.2 s / zero_gap_n=0`——实证 99.95%–100% 绑定 PSO 具备 ~47–49 s 创建期提前窗口 |
| **`U5`** | **✅ RTX 4060 Ti 实证闭环** | 12T + 4060 Ti：`2T` `68.5–69.5 s` 线程时 / `45.0–46.5 s` 跨度 vs `4T` `90.1 s (+30.6%)` / `46.46 s`（0 墙钟加速、锁争抢反增），实证 §2.2 `12T <= 2` 最优 |
| **`U6`** | ⏳ 留阶段 2.5 | 方案 B 视觉影响评估不属第 2 步范围 |
| **`U7`** | **✅ 双卡新日志可复算闭环** | RX 9070 13 趟与 RTX 4060 Ti 7 趟新日志均完整输出可复算 `active_span_ms`（NV 2T 锚点跨度 `45.05 / 46.43 / 46.48 / 46.90 s`） |
| **`U8`** | **✅ 双波完整实证（W64 + W32，R2 统一 `G6PM v1`）** | R2 统一收口后（17 键清单产出 16 项 / 25 着色器）：W64 **`428,238 B (418.2 KiB)`** `parse 0.14–0.21 ms / load 5.05–5.64 ms` `premat.claimed=5–7 (rts0_mm=0)`；W32 **`432,918 B (422.8 KiB)`** `parse 0.09–0.12 ms / load 215.96–253.86 ms` `premat.claimed=3 (rts0_mm=0)`，同时服务 `EAGER=0` 与 `EAGER=1` 且彻底删除 `G6SD0001` |

---

### 4.6 第 2 步第 2 闸修订 R2（合入 `master cfae91e` + `G2-B1`/`G2-B2`/`G2-B3` 与非阻断项收口 + 双卡/WARP 复验）

> **回滚 tag**：`pre-pso-gate2-r2` → `697a543`；**原子提交链（均仅提交于 `arch/pso-create-time`，未合入 `master`、未推远端）**：
> 1. **`2c46613`**（合并）：`merge: 合入 master (cfae91e) 并解冲保留双侧语义`（解决 `prewarm.rs`/`pso_heavy_keys.rs`/`pipeline.rs` + 4 份文档共 7 处冲突，完整吸收 `master 1af5303` 的 `bp_id=74204` 清单与 R3/R4 热集、BUG #13 流送/暂存环修复与 `doomsday 0.0.16`）；
> 2. **`f1c5d37`**（原生后端 / 离线转换 / 删除重复代码 / 单测，净减 **`-836` 行**）：**`G2-B3` + 非阻断 #2** — 统一预注册动态预加载至唯一 **`G6PM v1`** 路径（`pso_premat_w{wave}_v6.bin`），彻底删除重复的 `G6SD0001` 编解码器（`pso_stream_key.rs`）、Step 8 写出与 `DynPreloadRunner`/`PRELOADED_DYN_PSOS`（`prewarm.rs` `--fresh` 主动清理旧 `pso_hot_seed_descs_w{wave}_v6.bin`）；经离线 `pso_prewarm --resolve-hot-keys` 将 `PREMAT_DYNAMIC_KEYS_HI64` 扩展至 **17** 条已实证键（含 `bp_id=74204` `0x1e86384c6620d9d0`、BUG #13 `#10` `0xc9e49ef99dcc0585` 与 B 类 `bp=74198`），同步 `0xc38e45fcae8b4401` 至 `HOT_PREWARM_MANIFEST_KEYS_HI64`（`3,053` 键）；`PreMatEntryLive` 增 `rts0_idx: u32`，`take_premat_pso`（`pipeline.rs:6748`）与 `claim_premat_for_bp`（`pipeline.rs:6777`）严格校验 `expected_rts0 == Some(removed.rts0_idx)`（失配记 `PREMAT_RTS0_MISMATCH` 并锁外 drop），`run_premat_g6pm_load_once`（`pipeline.rs:8154`）统一供默认 `EAGER=0`（`HotPrewarmPool` worker 0）与 `EAGER=1`（`CreateBgScheduler` worker 0）共用，带 Dekker 竞态挂接并满足 `C1`/`R2-B3` 单分片与锁外 `retire` 不变量；新增 WARP RLDO 0 泄漏单测 `g2_b3_unified_premat_claim_rts0_guard_and_warp_zero_leak`（`pipeline.rs:12599`）；
> 3. **`3676021`**（原生后端 / 单测）：**`G2-B1`** — `promote_and_enqueue_p0`（`pipeline.rs:8748`）仅在 `cur == BP_STATE_IDLE` 首次入队时递增 `CREATE_BG_QUEUED`（消除 `P2→P0` 重复计数）；新增非嵌套锁 `is_create_bg_drained`（`pipeline.rs:7146`）按真实 `bg_mtx.{p1,p2_t1,p2_t2}` + `urgent_mtx.{p0,unreg,p1_fallback}` 空且 `BG_PSO_BUILDING_ACTIVE == 0` 判定 `drained`；`BgQueues` 新增 `retired: bool` 与 `retire_bg_queues`（`pipeline.rs:7165`），冷盘（`!has_cache`）及 `bg_worker[0]` 退场时置 `retired=true` 并回滚早期已入队未消费 `P2` 至 `BP_STATE_IDLE` 同时扣减 `CREATE_BG_QUEUED`，杜绝冷盘 `hot_prewarm` 漂移；新增单测 `g2_b1_p2_to_p0_promotion_accounting_drained_and_cold_cache_retired_no_drift`（`pipeline.rs:12826`）；
> 4. **`ae59285`**（原生后端 / 单测）：**`G2-B2`** — 将 `bg_worker_should_pause_under_pressure`（`pipeline.rs:7092`）与停机判定统一前移至 `pop_front()` **之前**（同时修复 `bg_worker` 与 `HotPrewarmPool`，杜绝压力暂停静默丢弃已弹出任务）；`bg_worker[0]` 全部退出路径在递减 `CREATE_BG_WORKERS_ACTIVE` 前调用 `retire_bg_queues` 先在 `bg_mtx` 内置 `retired=true` 并取走残留 `g.p1`，释放 `bg_mtx` 后再转入 `urgent_mtx.p1_fallback` 并唤醒 `urgent_cv`（严禁双锁嵌套）；全部 `P1` 投递统一经 `enqueue_p1_bg_or_fallback`（`pipeline.rs:7108`）按 `retired` 原子路由；新增含 4 线程 × 16 轮并发压测的单测 `g2_b2_pressure_never_drops_popped_task_and_retire_handoffs_p1_without_toctou`（`pipeline.rs:12948`）；
> 5. **文档提交（本提交）**：**非阻断 #1 + `G2-B1` 归因纠偏** — 修正本文档头部 L4–L7 笔误与 §4.4 L569 对 NV Clean S1 的归因偏差，补全 R2 双卡/WARP 复验记录并同步 `PROGRESS.md`、`archive/progress/PROGRESS_2026-12-26.md` 与 `OPEN_ISSUES.md`。

#### 1) R2 单测、架构守卫与 Wave32 WARP 75 s Debug+GBV 门禁（HEAD `ae59285`）

- **Rust 单测**：`cargo test --offline -p gta6_native --lib` **`122 passed; 0 failed`**（`0.38 s`，3 项新增 `g2_b1`/`g2_b2`/`g2_b3` 单测全过）；`cargo test --offline -p gta6_platform --lib` **`62 passed; 0 failed`**（`0.37 s`）；`cargo check --offline -p pso_prewarm` PASS。
- **架构守卫**：`python tools/arch_guard/bridge_guard.py --report --check-inventory` **`EXIT=0`**；`runtime/` 总行数 = **`136,046`**（`minidump.rs=183, native=108,036, platform=27,827`），桥特征标记严格维持 **`5`**（`DepthUavBlitter: 5`，**0 新增**），虚拟盘符桥 `0`，Xbox 导出 `0`，`4B 383 / 5B 1424`，`R2=2`。
- **Wave32 WARP 75 s Debug+GBV（`GTA6_PSO_EAGER=1`，`build/runs/gate2_r2/warp_75s_eager1/doomsday_native.log`）**：`ExitCode=0`、`WinSta0\gta6-bench`、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`、`PSO_CREATE_BG_SUMMARY drained=true rt_pso_compile=0/0.00ms cold=0 fail=0`、`COM_NATIVE_RELEASE_AUDIT workers_rem=(0,0,0,0) plib=(released=1, rc_after=0, skipped=0)`。

#### 2) R2 双卡真卡复验明细（全 9/9 趟 `ExitCode=0`，`WinSta0\gta6-bench HDESK+PEB`，PRE/POST `gpu_healthcheck 100 PASS`，2560×1440 1:1 `sub_2_3_targets=0`，搬运全 `0` [`upring=0.0M`, `nat_desc=(0,0,unres=0)`]，`d3d12_errors=0`，`plib=(released=1, rc_after=0)`）

| 平台与跑测（日志目录） | 关键模式 / 产出 | `G6PM` 统一路径（`rts0_mm` / `premat_rel`） | `drained`（锚点 / 退出） | `rt_compile` / `cold` / `miss` | 锚点后 PSO 等待 / `fg_disk_hit` | 3D 稳态 `avg (fps)` / `1% low` / `>33.3` | 备注与画面验证 |
|---|---|---|---|---|---|---|---|
| **RX 9070 Step 8** (`gate2_r2_rx9070/step8_prewarm`) | `--fresh --wave 64` `1.8 s` `96,376/96,376` (`13.60 MiB`) | `pso_premat_w64_v6.bin` **`16` 项 / `25` sh (`428,238 B`)**，`LEGACY_G6SD_EXISTS=False` | `-` | `failed=0` | `PASS_FAST (60/60)` | `-` | `hot_seed=3,252` 键，`remaining_device_refs=0` |
| **RX 9070 Clean S1 `EAGER=1`** (`gate2_r2_rx9070/s1_city_1209_eager1`) | 零本机热键 `city_1209` | `mode=eager1 built=16 (5.21 ms)`，`claimed=7 (rts0_mm=0)`，`rel=9[to0=9]` | **`true` / `true`** ✅ | **`0 / 0 / 0`** | `WORLD_ANCHOR 0/0.00ms`；退出 `7/6.39ms (max 1.21ms)`，`stut_pso_post=0` | `17.52 ms (57.09 fps)` / `24.22 ms (1.382×)` / **`>33.3=0`** | 同日对照优于 `EAGER=0`（`-0.26 ms`），驱动缓存 `+0.00M,+0f` |
| **RX 9070 Clean S1 `EAGER=0`** (`gate2_r2_rx9070/s1_city_1209_eager0`) | 默认 `EAGER=0` `city_1209` | `mode=eager0 built=16 (5.64 ms)`，`claimed=6 (rts0_mm=0)`，`rel=10[to0=10]` | `true` (`3268/3268`) | **`0 / 0 / 0`** | `fg_disk_hit=2/2.1ms (max 1.28ms)` | `17.78 ms (56.25 fps)` / `23.78 ms (1.337×)` / **`>33.3=0`** | 证实默认 `EAGER=0` 已直走统一 `G6PM v1` 且零回归 |
| **RX 9070 `A1-冷` `EAGER=1`** (`gate2_r2_rx9070/a1_cold_cache_eager1`) | 零盘库 `city_1209` | `SKIP_COLD_CACHE`，`p2_t1=0, p2_t2=0` | **`true` / `true`** ✅ | `0 / 2182(bg) / 0` | `p0=2178, p1=4`, `bg_workers_active=0` | `16.31 ms (61.31 fps)` / `22.19 ms` / **`>33.3=0`**（8 s） | 冷盘 `retired` 零 P2 死队列、零漂移、零误杀 |
| **RX 9070 `NewGame` `EAGER=1`** (`gate2_r2_rx9070/s1_newgame_mom_eager1`) | 零本机热键固定回归帧 | `mode=eager1 built=16 (5.05 ms)`，`claimed=5 (rts0_mm=0)`，`rel=11[to0=11]` | **`true` / `true`** ✅ | **`0 / 0 / 0`** | `WORLD_ANCHOR 0/0.00ms`；退出 `3/3.13ms (max 1.17ms)`，`stut_pso_post=0` | 过场至 `t_anc=54.9s` | **`out_f24448_t51.0s.png` (`2560×1440`, `magenta=0`) 目检等价** |
| **RTX 4060 Ti Step 8** (`gate2_r2_nv4060ti/step8_prewarm`) | `--fresh --wave 32` `45.3 s/112.6 s` `96,377/96,377` (`687.12 MiB`) | `pso_premat_w32_v6.bin` **`16` 项 / `25` sh (`432,918 B`)**，`LEGACY_G6SD_EXISTS=False` | `-` | `failed=0` | `total_hits=60, total_miss=0`（注：NV `B1_CROSS_PROCESS_SLOW late=6/30`） | `-` | `hot_seed=3,253` 键，`remaining_device_refs=0`，缓存 `+0.00M,+0f` |
| **RTX 4060 Ti Clean S1 `EAGER=1`** (`gate2_r2_nv4060ti/s1_city_eager1`) | 零本机热键 `city_center` | `mode=eager1 built=16 (215.96 ms)`，`claimed=3 (rts0_mm=0)`，`rel=13[to0=13]` | **`true` / `true`** ✅ | **`0 / 0 / 0`** | **`post=2/42.14ms (max 36.63ms)`**（vs 第 2 闸 `7/114.96ms`, **-63.3%**），`stut_pso_post=0` | **`40.58 ms (24.64 fps)`** / `53.26 ms (1.312×)` / `>50=8` | 同日对照优于 `EAGER=0`（`-1.45 ms`）；**`out_f17580_t77.7s.png` `magenta=0`** |
| **RTX 4060 Ti Clean S1 `EAGER=0`** (`gate2_r2_nv4060ti/s1_city_eager0`) | 默认 `EAGER=0` `city_center` | `mode=eager0 built=16 (253.86 ms)`，`claimed=3 (rts0_mm=0)`，`rel=13[to0=13]` | `true` (`3294/3294`) | **`0 / 0 / 0`** | `fg_disk_hit=7/97.4ms`（`post=3/70.0ms`） | `42.03 ms (23.79 fps)` / `51.68 ms (1.230×)` / `>50=9` | 证实 NV 默认 `EAGER=0` 走通统一 `G6PM v1` 且零泄漏 |
| **RTX 4060 Ti `A1-冷` `EAGER=1`** (`gate2_r2_nv4060ti/a1_cold_cache_eager1`) | 零盘库 `city_center` | `SKIP_COLD_CACHE`，`p2_t1=0, p2_t2=0` | `false(P0在途)` / **`true`** ✅ | `0 / 2139(bg) / 0` | `WATCHDOG elapsed=21.17s > 15s (0 误杀)`，**`hot_prewarm=1474/1478`**（仅 4 条 P0 在途，零漂移） | `38.30 ms (26.11 fps)`（8 s） | 彻底消除第 2 闸 `hot_prewarm=1298/2321` 漂移 |

> **R2 诚实边界说明**：① RTX 4060 Ti Step 8 自检 `60/60` 全命中（`0 miss`），但 NV 驱动跨进程复检偶发 `late_ge20=6/30`（`verdict=B1_CROSS_PROCESS_SLOW`，属 NV 驱动冷缓存抖动，非本分支引入）；② RX 9070 R2 `city_1209` 单趟稳态（`17.52 / 17.78 ms`）略慢于同机空白期（`16.0–17.1 ms`），系同宿主机多工位 CPU 后台编译及开放世界车流方差所致（同日紧邻 `a1_cold_cache` 稳态达 `16.31 ms / 61.31 fps`，且 `EAGER=1` 仍快于同日 `EAGER=0` `-0.26 ms`）；③ `GTA6_PSO_EAGER=0` 保持默认关闭，第 3 步切默认与删旧池（`G6HD`/`HotPrewarmPool`/`HEAVY_PSO_SEED_KEYS_W64`）及合入 `master` 均严格等待审核窗口 `fa38f259` 复审放行。

---

### 4.7 第 3 步：合入 `master 0.0.18`、统一 `G6SD0002` + RPF 借用、默认启用 `GTA6_PSO_EAGER=1` 并删除旧路径（2026-12-27）

#### 1) 原子提交链与净删减清单（回滚 tag `pre-pso-step3 = 830a946`）

| 序号 | 提交 SHA | 改动类别 | 摘要与精确行变更 |
|---|---|---|---|
| 1 | **`a820585`** | 合并 | 合入 `master 0.0.18`（`6ddd9cc`，`v0.0.18 = fb6c390`），保留双侧全部语义（吸收 `r5` `G6SD0002` 只读 `shaders.rpf` 借用与两阶段门控、全部 7 支合入及 `0.0.18` 随包热集） |
| 2 | **`1ec1d08`** | 原生后端 / 离线转换 / 删除重复代码 | 将 `r5` `G6SD0002` + 5 层校验只读 `assets/shaders.rpf` 借用 + 两阶段门控统一接入 `CreateBgScheduler` `bg_worker[0]` → 单一 `PreMatCache`（`PREMAT_BY_DISK_KEY`），删除重复 `G6PM v1`（`pso_premat_w{wave}_v6.bin`）与 `DynPreloadRunner`/`PRELOADED_DYN_PSOS`（`2 files, +713 / -840`，净 **`-127` 行**） |
| 3 | **`69c3792`** | 原生后端 / 删除旧代码 / 诊断 | 翻转 `GTA6_PSO_EAGER` 默认值为 **`1`（`true`）**（`GTA6_PSO_EAGER=0` 仅保留直走同步 `materialize_bp_pso` 的应急回退，零旧后台池），整块删除 `G6HD` v1、`HEAVY_PSO_SEED_KEYS_W64` / heavy TSV / worker、旧 `HotPrewarmPool` 并迁移 `safety.rs` 引用（`4 files, +362 / -2,485`，净 **`-2,123` 行**） |
| 4 | **`173a1af`** | 原生后端 / 单测（真卡捕获修复） | 修复 `PreMatDynRunner::step` 传入 `Vec::with_capacity(640)`（`len == 0`）导致 `rehydrate_bp_gfx_stream_into` 全量返回 `false` 跳过全部 `156` 条未注册 `G6SD0002` 条目的真卡缺陷；新增 `rehydrate_bp_gfx_stream_vec`（先 `buf.resize(zeroed_stream.len(), 0)`）及空缓冲/超长缩容 WARP RLDO 单元回归测试（`1 file, +39 / -3`，净 `+36` 行） |
| 5 | 本提交 | 文档 / 架构台账 | 同步 `docs/native/bridge_inventory_items.md`（合并 `master` 后 `cmdlist.rs` 7 处 `4B` 行号对齐）与 `PSO_CREATE_TIME_REFACTOR.md` / `PROGRESS.md` / `archive/progress/PROGRESS_2026-12-27.md` / `OPEN_ISSUES.md` |

- **第 3 步净代码变更（`git diff --shortstat a820585..HEAD`）**：**`5 files changed, 960 insertions(+), 3174 deletions(-)`**，净删 **`-2,214` 行**（超出原 `~1,580+` 行目标）；全仓 `grep` 核实 `G6HD`、`HotPrewarmPool`、`HEAVY_PSO_SEED_KEYS_W64`、`pso_premat_w`、`G6PM`、`DynPreloadRunner`、`PRELOADED_DYN_PSOS`、`GTA6_PSO_BG_PREWARM`、`GTA6_PSO_HOT_PREWARM`、`hot_prewarm_progress` 均已清零（代码残留 `0` 命中）。

#### 2) 与 `r5`（`G6SD0002` + 只读 `assets/shaders.rpf` 借用）统一设计及真卡缺陷闭环

- **统一数据格式与单一内存所有权**：放弃第 2 步重复的 `G6PM v1`（`pso_premat_w{wave}_v6.bin`），Step 8 `--prewarm-pso --fresh` 主动删除任何遗留 `pso_premat_w{wave}_v6.bin`，只写出唯一的紧凑离线描述符包 **`pso_hot_seed_descs_w{wave}_v6.bin`（`G6SD0002`，约 `126 KiB`：`1,871` 条描述、`priority_dyn=16`、`18` 条输入布局、`3,848/3,858` 条 RPF 阶段条目、`selfcheck=32`）**。
- **单一线程入口与不变量延续**：运行期由 `CreateBgScheduler` 的 `bg_worker[0]` 在两阶段门控就绪后（Pass 1 预加载已注册热阶段；Pass 2 在 `74.1k / 15.9k` 启动注册稳定后对缺失单阶段以 5 层校验 [magic/wave/size/SHA-1/DXIL-sig] 零分配借用只读 `assets/shaders.rpf` DXIL）直接通过 `rehydrate_bp_gfx_stream_vec` 复水二进制流并调用 `ID3D12PipelineLibrary1::LoadPipeline`，结果统一写入 **`PREMAT_BY_DISK_KEY`（`PreMatCache`）**，携带 `rts0_idx: u32`、遵循 `C1`/`R2-B3` 单分片锁序与 Dekker 竞态挂接、锚点后 `120 s` 自动退役并在 `release_native_pipeline_caches_on_exit` 全量释放（零独立 `DynPreloadRunner` 线程、零第二套 `PRELOADED_DYN_PSOS`）。
- **真卡首跑捕获并闭环的 `rehyd_buf` 缺陷（`173a1af`）**：初版 RX 9070 / RTX 4060 Ti 真卡跑测中，`PSO_DYN_PRELOAD_DONE` 暴露 `loaded=0 skip_reg=1715 miss=156 rpf_borrow=(psos=0,st=7,fail=0)`——根因为 `let mut rehyd_buf = Vec::with_capacity(640);` 的 `.len()` 为 `0`，触发 `rehydrate_bp_gfx_stream_into` 内 `if buf.len() < zeroed_stream.len() { return false; }` 守卫。修复提交 `173a1af` 后，双卡复测 15/15 趟全部达成 **`loaded=155–156, miss=0, parity_fail=0, layout_bad=0, rts0_mismatch=0, rpf_borrow=(psos=5,st=7,bytes=31566..31575,ms=0.16..0.30,fail=0)`**，其中 RTX 4060 Ti `r2`/`r3` 锚点后 `rt_ready_wait` 由修前 `2/35.9 ms`、`2/58.0 ms` 直接压至 **`0 / 0.00 ms`**！

#### 3) 离线门禁、WARP 75 s 与双卡真卡全量验收明细

- **Rust 单元单测**：`gta6_native --lib` **`144/144 PASS`**（含 `rehydrate_bp_gfx_stream_vec` 空/缩容 WARP RLDO 0 泄漏及全部 `g2_b1..b3`/并发/驱逐单测）、`gta6_platform --lib` **`97/97 PASS`**、`pso_prewarm` check PASS。
- **架构守卫（`python tools/arch_guard/bridge_guard.py --report --check-inventory`）**：**`EXIT=0`**；`runtime/ 总行数 = 161,819`（`minidump.rs=183, native=115,779, platform=45,857`，较合并 `master 0.0.18` 后 `a820585` 的 `164,033` 行净减 **`-2,214` 行**）；桥特征标记总数 **`59`**（`DepthUavBlitter: 5` 真实桥 + `shadow: 54` 经核非桥 `pc_settings.rs`/`profile.rs` 键名，相对 `master 0.0.18` **`+0` 新增**）；虚拟盘符桥 `0`；Xbox 风格导出 `0`；EXE 补丁 `1,441`（`4B 406 / 5B 1441`）；`R2 = 2`。
- **Wave32 WARP 75 s Debug+GBV（`build/runs/step3_warp_75s/`，未设 `GTA6_PSO_EAGER`，隐藏桌面 `WinSta0\gta6-bench HDESK+PEB`）**：`ExitCode=0`、`pso_eager=true`、`D3D12_DEBUG_SUMMARY total=0 distinct_ids=0 warp_id622_wave32_gt4=0`、`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`、`PSO_CREATE_BG_SUMMARY bg_inst=(p0=6, p2=0, drained=true) rt_pso_compile=(cnt=0, ms=0.00) internal_helper_pso=(post_anchor=0, total=0)`、`cold_compile=0`、`load_miss(fg)=0`、`COM_NATIVE_RELEASE_AUDIT workers_rem=(0,0,0,0) plib=(released=1, rc_after=0, skipped=0)`、`D3DSCache +0.00M,+0f`。

##### A. RX 9070（Wave64，2560×1440 1:1 最高画质，`WinSta0\gta6-bench HDESK+PEB`，全趟 PRE/POST `gpu_healthcheck 100 PASS [0.02–0.03 ms]`，`d3d12_errors=0`，搬运全 `0` [`upring=0.0M (w=0/wt=0)`, `big0_cp=0.00M/f`, `reup=0/0.0ms`, `nat_desc=(0,0,unres=0)`, `dc=0/0.0ms`]，驱动缓存 `+0.00M,+0f`，`plib=(released=1, rc_after=0)`）

1. **干净 Step 8（`build/runs/step3_rx9070/step8_prewarm_fresh/prewarm.log`）**：`--prewarm-pso --fresh --wave 64 --threads 12` 耗时 **`1.4 s`**，产出 `pso_cache_w64_v6.bin` `13.62 MiB`（`CS=2,565 + GM=93,940 [mesh=23,582, gfx=70,358] = 96,505/96,505, failed=0`）、`pso_hot_seed_w64_v6.bin` `3,595` 键（`57,536 B`）、唯一 **`pso_hot_seed_descs_w64_v6.bin`（`G6SD0002`, `1,871` 项, `priority_dyn=16`, `layouts=18`, `rpf_stages=3,848/3,858`, `126,367 B`）**，预植旧 `pso_premat_w64_v6.bin` 已证实删除（`LEGACY_G6PM_EXISTS=False`），`PREWARM_HOT_RELOAD_PASS miss=0 ge20ms=0 (405.9 ms)`、`PASS_FAST (60/60)`、`remaining_device_refs=0`。
2. **修复版 `173a1af` 12 趟默认 `GTA6_PSO_EAGER` 未设置（=`true`）全路线实测（`build/runs/step3_rx9070_v2/`，`GTA6_DRED=0 + GTA6_STUTTER_LOG=1` 对齐 `0.0.18` 生产默认）+ 紧急回退冒烟（`build/runs/step3_rx9070/rollback_eager0_smoke/`）**：

| 跑测名称 | 模式 / `PreMatCache`（`loaded/claimed/rel[to0]`, `rpf`, `skip_sh`） | `WA` `drain` / `wait` | `rt_compile` / `cold` / `lm_fg` / `fg_disk_hit` | 锚点后 `wait` (`max`) / `stut_pso_post` | 30 s 稳态 `avg (fps)` / `1% low` / `>33.3` / `>50` | `MEM_PRESSURE` & 备注 / 截图 |
|---|---|---|---|---|---|---|
| **`s1_city_1209_r1`**（Clean S1） | 默认 ON · `156/8/148[148]`, `rpf=5/7/0`, `skip_sh=0` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `153/64.53ms (2.28ms, reb=146)` / **`0/2`** | `17.08 ms (58.55 fps)` / `31.68 ms (1.855×)` / `3` / `1` | 宿主机 `eff_budget 12.1G` 触发 `MODERATE`（`evicts=1,574, reb=146` 零错） |
| **`steady_city_1209_r2`** | 默认 ON · `156/11/145[145]`, `rpf=5/7/0`, `skip_sh=0` | `true` / `1/0.23ms` | **`0 / 0 / 0 / 0`** | `3/2.35ms (1.29ms, reb=0)` / `1/1`\* | **`16.42 ms (60.89 fps)`** / `23.62 ms (1.438×)` / **`0`** / **`0`** | `NORMAL` 零压力；\*`wf=#1` `104.6ms` 仅含 `0.23ms` wait |
| **`steady_city_1209_r3`** | 默认 ON · `156/8/148[148]`, `rpf=5/7/0`, `skip_sh=1` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `130/115.81ms (5.32ms, reb=128)` / **`0/6`** | `19.31 ms (51.79 fps)` / `35.73 ms (1.850×)` / `2` / `1` | 宿主机 `eff_budget 12.1G` 触发 `MODERATE`（`evicts=1,566, reb=128` 零错） |
| **`s1_city_2148_r1`**（Clean S1） | 默认 ON · `156/5/151[151]`, `rpf=5/7/0`, `skip_sh=0` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `2/2.54ms (1.69ms, reb=1)` / **`0/2`** | `23.20 ms (43.11 fps)`\* / `33.74 ms (1.454×)` / `5` / **`0`** | \*宿主机 `ToDesk`/`wemeetapp` 争用 GPU/VRAM（`eff_budget 12.15G` `MODERATE`，PSO 仅 `2.54ms/30s`） |
| **`steady_city_2148_r2`** | 默认 ON · `156/4/152[152]`, `rpf=5/7/0`, `skip_sh=0` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | **`0/0.00ms`** (`reb=0`) / **`0/1`** | **`16.20 ms (61.74 fps)`** / `25.35 ms (1.565×)` / **`0`** / **`0`** | `NORMAL` 零压力，锚点后零等待 |
| **`steady_city_2148_r3`** | 默认 ON · `156/5/151[151]`, `rpf=5/7/0`, `skip_sh=1` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `213/316.50ms (11.48ms, reb=211)` / `1/9`\* | `26.83 ms (37.27 fps)`\* / `49.11 ms (1.830×)` / `76` / `2` | \*同上宿主机 GPU/VRAM 争用触发 `MODERATE`（`evicts=1,630, reb=211`），1 帧 `50.32ms` 含 `11.52ms` 重绑 wait |
| **`s1_drive_real_r1`**（Clean S1） | 默认 ON · `156/8/148[148]`, `rpf=5/7/0`, `skip_sh=1` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `16/16.62ms (4.32ms, reb=0)` / **`0/1`** | **`16.29 ms (61.37 fps)`** / `27.74 ms (1.703×)` / `3` / **`0`** | `NORMAL` 零压力，Clean S1 达 `>61 fps` |
| **`steady_drive_real_r2`** | 默认 ON · `156/7/149[149]`, `rpf=5/7/0`, `skip_sh=1` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `258/115.94ms (3.99ms, reb=252)` / **`0/4`** | `17.50 ms (57.16 fps)` / `27.37 ms (1.564×)` / `1` / **`0`** | `MODERATE`（`eff_budget 11.92G`, `evicts=1,697, reb=252` 零错） |
| **`steady_drive_real_r3`** | 默认 ON · `156/7/149[149]`, `rpf=5/7/0`, `skip_sh=1` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `100/115.41ms (18.26ms, reb=100)` / **`0/7`** | `18.09 ms (55.27 fps)` / `50.81 ms (2.809×)` / `41` / `3` | `NORMAL→MODERATE(12.04G)→NORMAL(15.42G)` 动态恢复，零错 |
| **`s1_mark_003`**（BUG #13 Clean S1） | 默认 ON · `156/7/149[149]`, `rpf=5/7/0`, `skip_sh=0` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `3/11.14ms (5.20ms, reb=0)` / **`0/8`** | `29.53 ms (33.86 fps)`\* / `40.83 ms` / `106` / **`0`** | `out_f22097_t62.1s.png` **`exact_mag=0 near_mag=0`** 目检清晰（\*v1 同位 `21.45 ms`） |
| **`s1_mark_004`**（BUG #11 Clean S1） | 默认 ON · `156/11/145[145]`, `rpf=5/7/0`, `skip_sh=1` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `38/39.19ms (6.55ms, reb=0)` / **`0/4`** | **`16.57 ms (60.37 fps)`** / `32.22 ms (1.944×)` / `3` / `2` | `out_f21490_t54.8s.png` **`exact_mag=0 near_mag=0`** 目检清晰（桥面零粒子错乱） |
| **`s1_newgame_mom`**（Clean S1 回归帧） | 默认 ON · `156/7/149[149]`, `rpf=5/7/0`, `skip_sh=1` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | **`1/0.29ms (0.295ms)`** / **`0/2`** | 过场至 `t_anc=55 s` | **`out_f23657_t51.0s.png` (`2560×1440`, `exact_mag=0 near_mag=0`)** `"是为了我妈才偷的"` 目检等价 |
| **`rollback_eager0_smoke`**（紧急回退） | `GTA6_PSO_EAGER=0` · 零旧池直走同步 `materialize` | `-` / `-` | `cold=0 / lm_fg=0`, `fg_disk_hit=2212 (765.3ms)` | 仅验证回退可用 | `17.09 ms (58.50 fps)` / `25.68 ms` / **`0`** / **`0`**（8 s） | `ExitCode=0`, `d3d12_err=0`, `plib=(released=1, rc_after=0)` |

- **RX 9070 v2 3 趟原始汇总与宿主机争用透明说明**：`city_1209` 中位数 **`17.08 ms (58.55 fps)`** / 均值 `17.60 ms`（`r2 NORMAL` 达 **`16.42 ms / 60.89 fps, >33.3=0`**）；`drive_real` 中位数 **`17.50 ms (57.14 fps)`** / 均值 `17.29 ms`（`r1 NORMAL` 达 **`16.29 ms / 61.37 fps`**）；`city_2148` 原始中位数 `23.20 ms` / 均值 `22.08 ms`（`r2 NORMAL` 达 **`16.20 ms / 61.74 fps, >33.3=0, post_wait=0`**，而 `r1`/`r3` 及 `mark_003` 受宿主机常驻 `ToDesk`/`wemeetapp` 桌面录屏与会议软件间歇占走 ~`3.4 GiB` VRAM [`eff_budget 15,419 → 11,918–12,156 MiB`] 及 GPU 周期导致 `MEM_PRESSURE MODERATE` 与 GPU 帧时拉长；同分支 v1 紧前跑测 `step3_rx9070` 在 `DRED=1` 下 `city_2148` 3 趟稳定为 `17.46 / 17.88 / 17.53 ms`、`mark_003` 为 `21.45 ms`，且 `s1_city_2148_r1` 30 s 全程 PSO 等待仅 `2.54 ms`，证实 0 帧率代码回归）。同时该 6 趟 `MODERATE` 压力跑测意外完成了真卡活体 `4096 → 2048` LRU 驱逐 + `urgent_worker` 重绑（`evicts=1,427–1,697`, `rebind=1–252`）及 `MODERATE → NORMAL` 恢复实证，全程 `0` 崩溃 / `0` UAF / `rt_pso_compile=0` / `cold_compile=0`。

##### B. RTX 4060 Ti 16 GB（`nvgpu`，i5-12490F 12T，Wave32，2560×1440 1:1，`--cpu-profile compat`，`WinSta0\gta6-bench HDESK+PEB`，PRE/POST HC `0`，搬运全 `0`，`d3d12_errors=0`，驱动缓存 `+0.00M,+0f`，`plib=(released=1, rc_after=0)`）

1. **干净 Step 8（`build/runs/step3_nv4060ti/step8_prewarm/doomsday_native_prewarm.log`）**：`--prewarm-pso --fresh --wave 32 --threads 12` 编译 `45.3 s` / 墙钟 `112.8 s`，`pso_cache_w32_v6.bin` `687.15 MiB`（`CS=2,566 + GM=93,940 = 96,506/96,506, failed=0`）、`pso_hot_seed_w32_v6.bin` `3,596` 键（`57,552 B`）、唯一 **`pso_hot_seed_descs_w32_v6.bin`（`G6SD0002`, `1,871` 项, `priority_dyn=16`, `layouts=18`, `rpf_stages=3,848/3,858`, `126,479 B`）**，`legacy_premat=False`（预植旧 `pso_premat_w32_v6.bin` 已删）、`PREWARM_HOT_RELOAD_PASS miss=0 (20.8 s)`、`PASS_FAST (60/60, early=0/30, late=2/30, total_miss=0)`、`remaining_device_refs=0`。
2. **修复版 `173a1af` 3 趟默认 `GTA6_PSO_EAGER` 未设置（=`true`）`city_center` 实测（`build/runs/step3_nv4060ti_v2/`）**：

| 跑测名称 | `PreMatCache`（`loaded/claimed/rel[to0]`, `rpf`, `skip_sh`） | `WA` `drain` / `anc` / `wf1` | `rt_compile` / `cold` / `lm_fg` / `fg_disk_hit` | 锚点后 `wait` (`max`) / `stut_pso_post` | 30 s 稳态 `avg (fps)` / `1% low` / `max` / `>50` | 备注 / 截图 |
|---|---|---|---|---|---|---|
| **`s1_city_r1`**（Clean S1） | `156/5/151[151]`, `rpf=5/7/0`, `skip_sh=0`, `395.2 ms` | `true` / `47.225 s` / `26.05 ms` | **`0 / 0 / 0 / 0`** | **`1/29.16 ms`** (`29.16 ms`) / **`0/0`** | `39.91 ms (25.06 fps)` / `56.84 ms (1.424×)` / `64.90 ms` / `7` | `out_f16775_t61.9s.png` **`exact_mag=0 near_mag=0`** 目检清晰 |
| **`steady_city_r2`** | `155/4/151[151]`, `rpf=5/7/0`, `skip_sh=0`, `595.5 ms` | `true` / `47.471 s` / `22.43 ms` | **`0 / 0 / 0 / 0`** | **`0/0.00 ms`** / **`0/0`** | `39.98 ms (25.01 fps)` / `50.93 ms (1.274×)` / `52.77 ms` / `7` | 锚点后零等待、`evicts=0` |
| **`steady_city_r3`** | `156/4/152[152]`, `rpf=5/7/0`, `skip_sh=0`, `575.3 ms` | `true` / `46.832 s` / `26.01 ms` | **`0 / 0 / 0 / 0`** | **`0/0.00 ms`** / **`0/0`** | **`39.11 ms (25.57 fps)`** / `47.73 ms (1.220×)` / **`49.44 ms`** / **`0`** | 锚点后零等待、全程 `>50 ms = 0` |
| **3 趟汇总** | 3/3 `rts0_mm=0, miss=0, skip_sh=0, rpf=5/7/0` | 中位数 `47.225 s` / `26.01 ms` | **3/3 全 `0`** | **中位数 `0/0.00 ms`**，**`stut_pso_post=0`** | **中位数 `39.91 ms (25.06 fps)` / 均值 `39.67 ms (25.21 fps)`**（优于 Gate 2 `40.34 / 40.02 ms` **`-0.43 / -0.35 ms`**），`1% low` 中位数 `50.93 ms` | 全程 `MEM_PRESSURE=NORMAL`、`evicts=0` |

#### 4) 第 3 步诚实边界与合入建议

- **诚实未覆盖与残余边界**：① RX 9070 v2 7/12 趟录得 `skip_sh=1`（`G6SD0002` 个别条目的着色器句柄在 `PreMatDynRunner` 启动瞬时晚于主注册到达，156 条正常加载、其余 1 条极低概率顺延至 P0，零崩溃零冷编）；② 少量非确定性开放世界动态键（如 `city_center`/`mark_004`/`newgame` 锚点后 `post_anchor_reg=0..6`）仍留待后续增量补入随包清单；③ 本轮未在 RTX 4060 Ti 重复跑 `A1-冷`（零盘库）与 `A5 cap=1280` 压测（已于第 2 步第 2 闸 + R2 双卡全过，且第 3 步未改动冷编队列、退场 `retired` 逻辑与 `PsoLruCache` 驱逐逻辑）；④ RX 9070 v2 因宿主机运行 `ToDesk`/`wemeetapp` 导致 6 趟出现 `MEM_PRESSURE MODERATE` 及 3 趟 GPU 帧时拉长（详见上表与 `OPEN_ISSUES.md`）；⑤ 默认 1440p 1:1 下全路线 `1% low <= 1.25×` 及部分路线均帧仍受既有非 PSO 渲染/流送开销制约。
- **合入建议**：`arch/pso-create-time` 已与 `master 0.0.18`（`6ddd9cc`）完成合入对齐、统一 `G6SD0002` + RPF 借用、默认开启 `GTA6_PSO_EAGER=1`、净删 **`-2,214` 行**旧池死代码，并通过 Rust `241/241` 单测、`bridge_guard EXIT=0`（0 新增桥）、Wave32 WARP 75 s Debug+GBV `total=0` 及 AMD RX 9070 + NVIDIA RTX 4060 Ti 16 GB 双卡验证（同时保留 `GTA6_PSO_EAGER=0` 零重编应急开关），**建议作为 `0.0.19` 周期首支架构升级由主窗口按标准发版流程审核合入 `master`**（本分支严格停留在 `arch/pso-create-time`，未动 `master`/未推远端/未发版）。

---

### 4.8 第 3 步修订：闭环独立复审 2 项必须先修项（`S3-B1`、`S3-B2`）并合入最新 `master fb857f4 (0.0.18d)`（2026-12-27）

> **前置回滚 tag**：`pre-pso-step3-fix` → `40ee7e7`（对应独立复审报告 `<root>/证据_PSO架构审核/第3步_审核.md` 裁决：**有条件通过**，修完 `S3-B1`、`S3-B2` 后放行合入 `master`）。

#### 1) 原子提交链与冲突解冲摘要

| 序号 | 提交 SHA | 改动类别 | 核心内容 |
|---|---|---|---|
| 1 | **`68710b1`** | 合并 / 原生后端（`S3-B2`） | 合入最新 `master`（**`fb857f4` / `0.0.18d`**，覆盖 `0.0.18a 1bb38b8`、`0.0.18b 3f3e23d`、`0.0.18c 07815a6`、`0.0.18d fb857f4` 全部 14 笔提交）：① 解决 3 文件 4 处冲突——`safety.rs:2524` 双侧保留 `0.0.18a` `pf_trip`（`eval_pagefile_emergency`）与 `D5` `freeze_submissions_for_clean_exit()`，并保留 `D3` `pso_progress_n_now` / `bg_pso_active_count()`；`pipeline.rs` 丢弃 `master` 已被本分支删除的旧 `DynPreloadRunner`/`HotPrewarmPool` 冲突块，保留 `query_os_avail_mem_bytes() -> (u64, u64)`；`PROGRESS.md` 双侧保留；`bridge_inventory_items.md` 无冲突自动对齐。② 将 `0.0.18a`（`1bb38b8`）16 GiB PC `AvailPageFile` 保护显式迁入 `resolve_create_bg_threads`（`<2 GiB → 0`, `<4 GiB → <=1`）、`create_bg_scheduler`（日志增 `avail_pf={:.2}GiB`）、`bg_worker_should_pause_under_pressure`（`AvailPageFile < 1536 MiB` 暂停）、`bg_worker`（`pop_front` 前无损暂停，0 丢 `bp_id`）与 `PreMatDynRunner::step` |
| 2 | **`ebdaf05`** | 原生后端 / 单测（`S3-B1` + `S3-B2`） | ① **`S3-B1`**：在 `PreMatDynRunner::step_mode` 补回 `if PREMAT_LIVE.load(Ordering::Acquire) as usize >= MAX_PREMAT_LIVE_PSOS { return DynPreloadStepMode::Wait; }`（与 `master 0.0.18 6ddd9cc:L5117` 对等），根除主菜单 `>=36 s` 满载 `512` 项时 `yielded_early=true` 致 `bg_worker[0]` 零睡眠 100% CPU 忙等回归；② 新增单测 **`s3_b1_premat_dyn_step_mode_waits_when_live_cap_reached_preventing_spin`**（覆盖 `MAX-1 → Preload`、`MAX / MAX+16 → Wait`、认领回落 `MAX-1 → Preload`）；③ 新增单测 **`s3_b2_avail_pagefile_gates_bg_threads_and_pauses_under_1536mib`**（复现 16 GiB 玩家 `5.23 GiB` 物理 + `1423 MiB` 页面文件场景，`bg_workers=0` 与 `<1536 MiB` 暂停全覆） |
| 3 | 本提交 | 文档 | 更新 `PSO_CREATE_TIME_REFACTOR.md` §4.8、`PROGRESS.md`、`archive/progress/PROGRESS_2026-12-27.md`、`OPEN_ISSUES.md` |

#### 2) 离线门禁、WARP 75 s 与双卡冒烟实测（证据目录：`build/runs/step3_fix_verify/`）

- **队列外单测、守卫与残留扫描**：
  - `cargo test --release --offline --locked -p gta6_native --lib`：**`151 passed; 0 failed`**（`0.19 s`，`s3_b1_*`、`s3_b2_*`、`pagefile_emergency_*` 全过）；
  - `cargo test --release --offline --locked -p gta6_platform --lib`：**`101 passed; 0 failed`**（`0.09 s`）；
  - `cargo test --release --offline --locked -p pe_relinker`：**`38 passed; 0 failed`**（`0.01 s`）；`cargo check --offline --locked -p pso_prewarm` PASS；
  - `python tools/arch_guard/bridge_guard.py --report --check-inventory`：**`EXIT=0`**；`runtime/ 总行数 = 163,208`（`minidump.rs=183, native=116,659, platform=46,366`）；桥特征标记严格 **`59`**（`DepthUavBlitter: 5` 真实桥 + `shadow: 54` 经核非桥，**`+0` 新增**）；`4B 406 / 5B 1441`；`subst=0`；Xbox 导出 `0`；`R2=2`；
  - 全仓旧路径符号扫描（`G6HD`/`HotPrewarmPool`/`HEAVY_PSO_SEED_KEYS_W64`/`DynPreloadRunner`/`PRELOADED_DYN_PSOS`/`hot_prewarm_progress` 等 23 个符号）：**`LEGACY_HITS=0`**。
- **队列内验证（全趟 `WinSta0\gta6-bench HDESK+PEB`，PRE/POST `gpu_healthcheck 100 PASS`，搬运全 `0` [`upring=0.0M`, `big0_cp=0.00M/f`, `reup=0/0.0ms`, `nat_desc=(0,0,unres=0)`, `dc=0/0.0ms`]，`d3d12_errors=0`，驱动缓存 `+0.00M,+0f`）**：

| 平台与跑测（日志目录） | `pso_eager` / `avail_pf` / `PreMatCache` | `WA` `drain` / `wait` | `rt_compile` / `cold` / `lm_fg` / `fg_disk_hit` | 锚点后 `wait` / `stut_pso_post` | 30 s 稳态 `avg (fps)` / `1% low` / `>33.3` / `>50` | 退场与视觉核验 |
|---|---|---|---|---|---|---|
| **Wave32 WARP 75 s Debug+GBV** (`step3_fix_verify/warp_75s`) | `true` · `bg=0, is_warp=true, avail_pf=138.95GiB` | `drained=true` | **`0 / 0 / 0 / 0`** | `post=0/0.00ms` / **`0/0`** | `ExitCode=0`, `D3D12_DEBUG total=0`, `srv=0 uav=0` | `plib=(released=1, rc_after=0)`；跑完删 `build/WARP_ONLY`，主包 W64 `shaders.rpf` `685,891,040 B` 未变 |
| **RX 9070 Clean S1 `city_1209`** (`step3_fix_verify/s1_city_1209`) | `true` · `bg=4, avail_pf=138.85GiB`, `premat=156/8/148[148] (rpf=5/7/0, rts0_mm=0)` | `true` / **`0/0.00ms`** | **`0 / 0 / 0 / 0`** | `3/2.47ms (max 1.32ms)` / **`0/16`** | **`17.42 ms (57.41 fps)`** / `26.88 ms` / **`>33.3=0`** / **`>50=0`** (`max=29.36 ms`) | `ExitCode=0`, `plib=(released=1, rc_after=0)`, `MEM_PRESSURE=0` |
| **RX 9070 Clean S1 `newgame_mom`** (`step3_fix_verify/s1_newgame_mom`) | `true` · `bg=4, avail_pf=138.88GiB`, `premat=156/7/149[149] (rpf=5/7/0, rts0_mm=0)` | `true` / `1/0.29ms (pre)` | **`0 / 0 / 0 / 0`** | **`0/0.00ms`** / **`0/2`** | 过场至 `55 s` | `ExitCode=0`, `plib=(released=1, rc_after=0)`, **`out_f25816_t51.0s.png`** `"是为了我妈才偷的"` **`exact_mag=0 near_mag=0`** 目检清晰 |
| **RTX 4060 Ti 16 GB Clean S1 `city_center`** (`step3_fix_verify/nv4060ti_s1_city_r1_v3`, 匹配远端 `13:35` W32 盘库) | `true` · `bg=2, avail_pf=57.90GiB`, **`premat=160/6/154[154] (rpf=6/8/0, skip_sh=0, rts0_mm=0)`** | `true` / `pre=8/2647ms, post=0` | **`0 / 0 / 0 / 0`** | **`0/0.00ms`** / **`0/241`** | `40.69 ms (24.58 fps)` / `56.49 ms`（同盘库前趟 `v2` **`39.30 ms / 25.44 fps`**, `1%low 49.31 ms`；2 趟均值 **`40.00 ms / 25.00 fps`**） | `ExitCode=0`, `PRE/POST HC=0`, `plib=(released=1, rc_after=0)`, **`out_f17520_t62.3s.png exact_mag=0 near_mag=0`** 目检清晰 |

- **诚实说明（远端 `nvgpu` 前两趟过程现象）**：① 首趟 `nv4060ti_s1_city_r1` 复用了旧 `11:00` 缓存，与远端 `13:07` 新 `shaders.rpf` 触发 `g6pr_hash_mismatch` 走冷编 `587` 条，意外真卡验证了 `D2 in3d_serialize_deferred=71`（0 `+700 MiB` 尖峰、`rt_pso_compile=0`、`ExitCode=0`、`plib rc_after=0`）；② 切换匹配 `13:35` 盘库后的 `v2` 趟在 `SETTLE_AUTO_EXIT (111.920 s)` 冻结提交瞬间撞到无关既有 `runtime/platform/src/pc_bink.rs:297` 退出竞态（30 s 稳态已完整跑完 `39.30 ms / 25.44 fps`、`cold=0`），补跑 `v3` 后以 `ExitCode=0`、`post_wait=0/0.00 ms`、`stut_pso_post=0`、`plib=(released=1, rc_after=0)` 完整收口。
- **未证实项**：未在物理 **16 GiB RAM + 紧缩 `AvailPageFile < 1.5 GiB`** 实体机上实机复放 `0xDEAD0001` 场景（`S3-B2` 门控与暂停逻辑由 `s3_b2_*` + `safety::tests::pagefile_emergency_*` + `pc_platform` 单测覆盖，并与 `0.0.18a` 线上一模一样）；`S3-B1` 主菜单静置 `>=36 s` 触发 `PREMAT_LIVE == 512` 满载场景由 `s3_b1_*` 单测严格覆盖。
- **待审核放行**：两项复审必须先修项 `S3-B1`、`S3-B2` 均已闭环并对齐最新 `master fb857f4 (0.0.18d)`，待审核窗口 `fa38f259` 定向复核后即可由主窗口合入 `master`。
