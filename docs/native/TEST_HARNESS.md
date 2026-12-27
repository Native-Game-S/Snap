# 固定世界测试框架（第 1、2 层设计与实现 + 第 3、4 层调查）

2026-12-16，`features/test-harness`（已合并 `master@d062125`，含 `c9efad8`、`4436506`）。本分支已完成**第 1、2 层的全静态证明、地址标定、默认关闭的构建期补丁实现与离线重链接验证**（本窗口未运行游戏、未跑 WARP、未进真卡队列；主窗口已在 `d062125` 合并时完成单趟真卡运行）。全部地址、证据、验证状态与补丁点见 [TEST_HARNESS_SITES.tsv](TEST_HARNESS_SITES.tsv)。

## 总览：本轮结论与实现范围

| 层 / 主题 | 静态结论 | 状态 |
|---|---|---|
| 构建隔离：正式版 EXE 不变，平台 DLL 增 10 个未调用导出 | **成立**：`pe_relinker` 新增 `--test-harness` 开关（默认关闭）。默认构建跳过全部 `TEST_HARNESS_PATCHES`、不导入 `gta6_pc_th_*`，产出 `gta6pc.exe` 与 `master@4436506` 原版 relinker 产物 **SHA-256 逐字节一致**（`native-zen2` 与 `compat` 双配置均已核验，见 §3.3）；默认 `gta6_platform.dll` 因 `lib.rs` 无条件包含 `mod diag_test_harness;` 而在 `.def` 多了 10 个默认不调用的导出。加 `--test-harness` 产出独立测试 EXE（含 27 处补丁、10 个 `gta6_pc_th_*` 导入），由 `tools/bench/run_teleport_run.ps1 -TestHarness` 选用 | 已实现并完成基于 `master@4436506` 的双配置 SHA-256 核验 |
| 第 1 层：冻结模拟后渲染管线是否每帧完整运行 | **成立**：主循环 `0081269b`（`023cb230` 渲染构建）与 `008126a2`（`023cf6a0(1)` 同步唤醒渲染线程）无任何暂停分支；DrawList 生产者（88+151 函数）及渲染/Present 线程（120 函数）与全部 468 个暂停检查函数交集为 **0**；直接发 `PauseA/B` 不改暂停菜单状态 `[[0a02d000]]` | 已实现（`GTA6_FREEZE_WORLD=1`），渲染对比口径见 §4 |
| 第 1 层：暂停时镜头能否移动 | **成立**：`000f1770` 仅读取并返回 `[098c14e6]`；实际暂停判定在 **`0073d370`**（`000f1770() ? 0 : (04f7b6a0() \|\| [0abbe2e0] \|\| [0abbe2e1])`），结果写入 `[0a02cf1d]` bit 0。默认 `[098c14e6] == 0` 时相机在 Stage 0/7/9/10/16/17 因 `051d8c80` 返回 1 而早退，Stage 22 (`00a811e0`) 无条件重发冻结姿态；置 `[098c14e6] = 1` 则暂停时镜头仍可动 | 已实现（默认锁死防漂移；可选 `GTA6_FREEZE_ALLOW_CAM=1` 放开；自动等 `GTA6_TELEPORT` settle 后再冻结） |
| 第 2 层：行人/车辆密度系数标定 | **成立**：`0abb6918` 证实为 `joaat("peds")`，`0abbe8c8` 证实为 `joaat("vehicles")`；`09274020 + 4*i (0..6)` 全部为 `CPed` 7 个分类（0 人类场景、1 载具乘员、2 环境步行 `"Humans"`、3/4/5 环境野生动物子类〔待真卡确认〕、6 动物场景）；**本轮新定位真正的 `CVehiclePopulation` 5 槽控制块 `0a4a7d14..0a4a7d24`**（行驶/随机/停放 `ThisFrame` + 持久上限） | 已实现（`GTA6_PED_DENSITY`、`GTA6_VEH_DENSITY`），分类 3/4/5 细分及既有存量清除边界待真卡确认 |
| 第 2 层：全二进制随机源定种 | **成立**：定位到 RAGE 主随机源 `rage::mthRandom`（MWC `0x5cdcfaa7`，2,026 函数 / 3,491 处，主全局 `06df5b88` 覆盖 1,431 函数），纳入全二进制 **25 处**构建期定种点（20 处 QPC/墙钟初种 + **2 处 `[0abbef40]` 覆写主 RNG `06df5b88` 的重播点 `036e91d5`/`036f4002`** + 1 处渲染线程 CRT `srand` + 1 处 `std::mt19937` + 1 处 xorshift32），并明确列出其余非墙钟重播点与 12 处局部 QPC 共享原子计数器在多线程调度下的确定性边界 | 已实现（`GTA6_FIXED_SEED=<u64>`），跨趟重复性边界见 §2.2 与 §4 |
| 第 3 层：确定性回放 | 保留原调查结论：短段按模拟代对齐可行；全世界逐位一致不立项 | 调查保留（§5） |
| 第 4 层：剧情与存档 | 保留原调查结论：合法进度存档副本库可行；未定位跳章/跳任务入口；已解出 145 个 MissionId | 调查保留（§6 与附录） |

## 证据口径

- **已核实 / 成立**：直接来自原版 Xbox EXE 反汇编（`<xbox-1.0.2.1-original-dir>/game_scarlett_master.exe`，SHA-256 `e95020b2fa4a721db3df59fdecf75621730ac559d8835252f6c3b658d5a08993`，PE32+ 首选基址 `140000000`，文中 8 位小写十六进制均为 RVA）、只读 RE 库 `<worktree-repo>/build/re/gta6_re.sqlite`、以及当前 worktree 源码与离线构建产物。
- **需要真卡跑一趟才能定**：涉及运行时 GPU pass/draw 完整性、时域渲染器相位（TAA/GI/水面/粒子/云/发丝）、既有实体存量清除，以及野生动物分类 `3 / 4 / 5` 的具体归属；§4 给出可单趟跑完的真卡验收方案与未冻结基线取法。
- 严格遵守 `AGENTS.md` §2 与 `并行静态任务_通用规则.md`：所有开关默认关闭，运行时只读环境变量，不引入桥特征标记、hook、VEH 或页保护陷阱；未运行游戏、未跑 WARP、未改动主 worktree 的 `assets/`。

---

## 1. 第 1 层静态证明：暂停态下的渲染管线与相机行为

### 1.1 暂停状态下，渲染管线是否每帧照常完整地跑？

**结论：成立（静态完整证明；GPU 实测 pass 数与耗时相等性留待真卡单趟核对 §4.3）。**

#### 主循环反汇编链（`053ebfe0 -> 00812620 CApp::RunUpdate`）

- **主循环调用序 RVA 摘要（`0x053ebfe0 -> 0x00812620 CApp::RunUpdate`，原反汇编清单改写）**：
  - `0x00812676`：`0x02361910` 读 `[[0x0a02d000]] == 1` 时才走暂停菜单请求（直接调 `PauseA 0x02226a50` / `PauseB 0x02226a70` 不改该状态、不弹暂停 UI）；
  - `0x0081267b`：`0x02246930`（`TH-L1` 补丁点 `gta6_pc_th_frame_tick`），先于早/晚两路采时（`[0x07453cc0]==0` 时走早采时 `0x022264d0`）；
  - `0x00812680..0x00812696`：`0x023c1540` 帧前准备 → `0x00a1c290(1)` → `0x021b6ca0 CGame::Process`（`CGameSkeleton::Update` 组 1/2：`0x006ae8c0` 跳过物理模拟，输入轮询 `0x01e09dfd` 照常执行）；
  - `0x0081269b..0x008126a2`：`0x023cb230` 渲染构建/冲刷与 `0x023cf6a0 CRenderThreadInterface::Synchronise(true)`（置 `[0x09c3b740]+8=1` 唤醒渲染线程 `0x0a210cc0`），两处均无条件执行、0 暂停检查；
  - `0x008126b8..0x008126c6`：`0x00a1c290(2)` → 若 `[0x07453cc0]==1` 则调晚采时 `0x022264d0 fwTimer::Update`。

#### 全二进制渲染与暂停交集核查（`成立`）

1. **DrawList 生产者（`gDrawListMgr = 09c3b740`）**：全二进制中直接引用 `09c3b740` 的函数共 **88 个**，其 1 跳调用者共 **151 个**；全二进制中检查任意暂停标志（`0abbe2e0`、`0abbe2e1`、`07446278`、`04f7b6a0`、`0523c910`、`006ae8c0`）的函数共 **468 个**。两组交集为 **0 / 88** 与 **0 / 151**。
2. **渲染线程与 Present 线程**：
   - 渲染线程入口 `023cefb0`（同时于 `023cefba/c2` 调 `srand(_time64(NULL))`）-> 循环 `023cefe0` -> 单帧执行 `023cf210`：等待主线程同步信号 -> 经 `043c4690` 执行完整 DrawList 环形缓冲 `[09c3b740]+0x50` -> 翻转渲染缓冲索引 (`023cf3e0`) -> 通知主线程 (`01f6e8e0`)。
   - 帧尾 Present 链：虚表 `065f43a0`/`06195020` 槽 7 (`+0x38`) `00120790 -> 00c9e330 -> 00c9e5e0 -> 024846d0 -> 00cd72b0 -> 00cd7320` -> 唤醒 Present 线程 `02481e90` (`024824ab` `PresentX`)。
   - 从 `023cefe0` 与 `00c9e330` 做深度 3 BFS 共访问 **120 个函数**，其中暂停检查数为 **0**。
3. **计时域锁存与残留 `dt` 注意事项（`022264d0`）**：
   - `022265c3..65ff`：将 `07446279` 锁存到 `0abbe2e1`（PauseB），将 `0744627a/7b` 锁存到 `0abbe2e0`（PauseA）并清请求字节。
   - `02226710..6735`：仅当 `(!0abbe2e0 && !04f7b6a0() && !0abbe2e1) || bl`（`bl = (06dd88f4 < 1.0f) && [098f8278]`）时推进游戏时间域 `0abbef40`、`074fa558`、`0a943768`、`0856c6b4`；暂停时全部跳过，而实时域 `0a943788` 照常推进（`022267d8..67e8`）。
   - **残留 `dt` 风险**：跳过 `0abbef40` 累计时，上一帧写入的 `0abbef4c`（`dt_sec`）仍保持正值。若个别视觉子系统（如头发 `04ed92f2`、天气过渡 `023709b1`、粒子/水面/云）未显式查暂停位，可能继续读取该残留正值；**禁止盲目清零 `0abbef4c`**（`02226927` 会算 `1/dt`），此类子系统相位需在真卡核对 §4.3 中逐项记录。

### 1.2 暂停时镜头还能不能动？

**结论：默认不能动（`[098c14e6] == 0` 时完全锁死游戏相机）；若将引擎原生覆盖字节 `[098c14e6]` 置为 `1`，则暂停时镜头仍可动（成立）。**

#### 相机 23 阶段更新链反汇编证据（派发表 `063da690`，调度器 `053b0d60 <- 01c1a680`）

| 阶段 / 函数 | 反汇编行为（已核实） | 暂停时效果（`[098c14e6]==0`） |
|---|---|---|
| Stage 2：`0073c4e0 -> 0073c730 -> 0073d260` | 于 `0073d30d` 调用 **`0073d370`**，返回值写入 **`[0a02cf1d]` bit 0** | 置位 `[0a02cf1d] |= 1` |
| 覆盖读口：`000f1770` | 仅 2 条指令（7B）：`mov al, byte ptr [098c14e6]; ret`（`03ddd120` 置 1，`00529e60` 清 0） | 返回 `0`（不覆盖） |
| 暂停判定：**`0073d370`** | 先调用 `000f1770()`；若返回值非零直接返回 `0`（不暂停相机）；否则实际执行暂停判定，返回 `04f7b6a0() \|\| [0abbe2e0] \|\| [0abbe2e1]` | 返回 `1`（锁相机）；当 `GTA6_FREEZE_ALLOW_CAM=1` 置 `[098c14e6]=1` 时返回 `0` |
| 门控读口：`051d8c80` (`camManager::IsPaused`) | 返回 `[0a02cf1d] & 1`（全二进制共 17 处调用） | 返回 `1` |
| Stage 0 Director：`053b0d80 -> 0073c900`、`053b0df0 -> 0073c9c0` | 若 `[[director+0x248]+0x2c] == 1` 且 `051d8c80() != 0`，**直接 `ret`**，跳过 `director->Update()` (`[vtable+0xa8]` / `053b0e70`) | 跳过输入转向与相机平滑 |
| Stage 7/9/10/16/17：`0031ec90`/`0031ed20`/`007ffa70`/`0013eed0`/`007ffaf0`/`00356740` | 检查 `051d8c80()` 或暂停标志，**直接早退**，跳过 `0073c5a0` 相机作业派发 | 跳过相机辅助作业 |
| Stage 22：`00a811e0 -> 00a81940 -> 05db2bd0` | **0 个暂停检查**，无条件把当前冻结相机帧发布至渲染相机缓冲 `[0a02cf40]`（`0520bd90` 读取） | 每帧稳定输出冻结取景 |

**架构推论**：默认锁相机正好保证测试期间不会因手柄微漂移或鼠标触碰改变取景，因此 `GTA6_FREEZE_WORLD=1` 与 `GTA6_TELEPORT` 联合使用时，**必须等待 `diag_teleport` 完成落点与流送稳定（`TpPhase::Settled`）并再过 3 帧让最终矩阵写入 `[0a02cf40]` 之后，才触发 `PauseA/B`**（已在 `diag_test_harness.rs` 自动协调；若 `@seq:` 切往下一个传送点则自动解冻、传送、重新冻结）。

### 1.3 冻结后仍可能运动的时域渲染项（保留原调查供真卡核对）

只发暂停请求不能保证以下按绘制帧/实时时钟驱动的渲染项自动静止，需在 §4.3 真卡核对中区分“TAA 亚像素抖动”与“时域相位变化”：

| 项目 | 已核实静态证据 | 暂停后预期（待真卡验 §4.3） |
|---|---|---|
| TAA 抖动 | `02902a9c` 取 TemporalAA，`028f22c8` 读 `0a9437ac` 帧戳；R16 `CS_TAA2_Resolve` 1 次/帧 | 按绘制帧继续抖动（允许亚像素微小差异） |
| 时域 GI / 反射 | `CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` 1 次/帧；`0677ba9d` 水面反射 | 历史重投影与收敛按绘制帧继续 |
| 粒子 / 水面 / 布料 / 发丝 / 风 / 云 | `01af3ba9` GpuParticleUpdate；`005012bc` 水面；`04ed92f2` 发丝读 `0abbef4c`；`0236dda8` WindNew；`023709b1` 云/天气累加 `0abbef4c` | 未查暂停位的消费者可能读残留正 `0abbef4c` 或实时帧戳 |
| UI | `00bd7c36` `scaleform.gfx`；实时时间域 `0a943788` 暂停路仍走 | HUD 动画可能按实时时钟继续 |

---

## 2. 第 2 层完整地址清单：密度系数标定与全二进制随机源

### 2.1 密度系数静态标定（纠正旧文档归属并补全 `CVehiclePopulation`）

#### A. 关键对象池与管理器静态实证（`成立`）

| 符号 / 池 | RVA | 初始化函数与散列实证（100% 匹配 Jenkins OAT 小写） |
|---|---|---|
| `CPed::_ms_pPool` | `0abb6918` | `01d811a0` 传入 `0x8da12117 == joaat("peds")`（全 EXE 7,323 处引用） |
| `CVehicle::_ms_pPool` | `0abbe8c8` | `024de2e0@024de2ed` 传入 `0x74b31be3 == joaat("vehicles")` |
| `CPedPopulation::Init` | `03b68be0` | `058a2b2f` 以 `0xc09bae66 == joaat("CPedPopulation")` 注册（`ecx==0x20` 会话初始化） |
| 环境步行人类生成器 | `00f6c6e0` (`0652bb90`) | `00f6c6e7..ed` 硬编码 `r8d=2`、`r9d=0x1adcbf33 == joaat("Humans")` |
| `species_human` 判定 | `053807b0` | `cmp ecx, 0xf6a70676; setne al`，`0xf6a70676 == joaat("species_human")` |

#### B. `CPedPopulation` 主/副预算系数（`06d31b54`、`06d31b58`）

| 地址 | 写口 / 脚本 Native（64 位散列） | 消费者与语义（`成立`） | 重置相位 |
|---|---|---|---|
| `06d31b54` | `03b6e460` <- `04512250` <- `04506ce0` (`0x78eda3613bacc1c1`) | `00040580` 若 `< 1.0f` **直接短路返回**，经 `04e592d0` 乘 `min(04e59360(), [0abb6918]+0xc)` 缩放 `CPed` 池目标预算。写 `0.0f` 强制预算为 0 | 持久（非每帧重置，镜像初值 `1.0f`） |
| `06d31b58` | `03b6e490` <- `04512260` <- `04506c90` (`0x370cefe995818886`) | `00040580` 参与 `min(06d31b58, popZone, [06c0c148])`，当 `055c4c20()!=0` 时受 `[[0927f7a8]+0xc0]` 下界保护 | 持久（镜像初值 `1.0f`） |

#### C. `CPedPopulation` 7 分类系数（`09274020 + 4*i`，`i = 0..6`）

**静态总证明（`成立`）**：`04e58ce0` 遍历 `CPed::_ms_pPool (0abb6918)`，对每个行人调用 `04e59220` 读 `[ped_comp_0x34 + 0xb8]`（取值 `0..6`），统计各分类计数至 `0927f978[0..6]` 并与 `0927f9fc[0..6]`/`0927fa20[0..6]` 配额比对；所有 9 个生成描述符子类（虚表 `0652d140..0652d440`，槽 6 `+0x30` 返回分类号，由 `04ebabf0` 在构造生成器 `00752a70` 时写入 `[spawner+0x70]`）均归属于 `CPedPopulation` 的 4 个生成器（虚表 `0652b910`/`0652ba50`/`0652baf0`/`0652bb90`）。写口 `03b6e4c0`，读口 `00076cb0` -> `04ed5050`（`<= 0.0f` 直接拒绝）& `04ee53b0`，重置 `03b68cf0`（位于 `CPedPopulation::Init 03b68be0`），共享禁门 `0926abec`（`04ed5020`）。

| `i` | 地址 | 写口脚本 Native（散列） | 对应生成器 / 门控 | 静态标定类别与反汇编证据 | 状态 |
|---:|---|---|---|---|---|
| `0` | `09274020` | `04bd6540 -> 04be3570` (`0x68ef9b06b8871b09`) | `0652ba50` (`04eba5f0`，查 `06dd58ae`，池 `09e576c8`) | **人类场景行人（Human Scenario Peds）**：描述符 `0652d2c0`/`0652d320` 经 `053807b0` 判 `species == species_human (0xf6a70676)` 返回 `0` | **成立** |
| `1` | `09274024` | *无独立脚本 native* | `0652baf0` (`04ed5150`，查 `06dd58ae`) | **载具内乘员行人（Vehicle-Occupant Peds）**：`001896a0` 检查 `[rdx+0xb8]==1` 并直接索引 **`CVehicle::_ms_pPool (0abbe8c8)`**（`joaat("vehicles")`）；描述符 `0652d1a0`/`d200`/`d260` 返回 `1` | **成立** |
| `2` | `09274028` | `04bd6590 -> 04be3560` (`0x99493085d9fe3483`) | `0652bb90` (`04ebac80`，天气过滤 `04ed50f0` + `06dd58af`) | **环境步行人类行人（Ambient On-Foot `"Humans"`）**：`00f6c6e0` 硬编码 `r8d=2` 与 `r9d=0x1adcbf33 == joaat("Humans")`；描述符 `0652d440` 返回 `2` | **成立** |
| `3` | `0927402c` | `04bd64f0 -> 04be3580` (`0x2fa6155207fe6d2e`) | `0652b910` (`04ed4fd0`，天气过滤 + `06dd58af` + 野生动物门 `06dd58b0`) | **环境野生动物子类（`[+8]==0`）**：描述符 `0652d380`/`0652d3e0` 返回 `3`；与 `4/5` 共用野生动物生成器 `0652b910` 及门控 `06dd58b0` | **待真卡确认** |
| `4` | `09274030` | `04bd64a0 -> 04be3590` (`0x281f2aea2300c516`) | `0652b910` (`04ed4fd0` 跳过 `04ed50f0` 天气过滤) | **环境野生动物子类（`[+8]==2`）**：描述符返回 `4`；`04ed4fe1` 仅 `cat==4` 跳过天气过滤、`00d729be` 读 `[0927f7a8]+0x50`、`04ed4f38` 玩家高速时抑制 | **待真卡确认** |
| `5` | `09274034` | `04bd6400 -> 04be35b0` (`0xf9fd66af8509b6c3`) | `0652b910` (`04ed4fd0`，天气过滤 + `06dd58af` + `06dd58b0`) | **环境野生动物子类（`[+8]==1`）**：描述符返回 `5`；`04ed50a7` 在 `[09276e50]==1`（`00c8f1a0` 速度平方超阈值）时读 `[[0927f7a8]+0xa4]` 限额 | **待真卡确认** |
| `6` | `09274038` | `04bd6450 -> 04be35a0` (`0x4b7555797dc86c67`) | `0652ba50` (`04eba5f0`，查 `06dd58ae` 且 `!06dd58b0` 时按 `053807b0` 拒绝) | **非人类/动物场景行人（Wildlife Scenario Peds）**：描述符 `0652d2c0`/`0652d320` 经 `053807b0` 判 `species != species_human` 返回 `6` | **成立** |

*(注：另有 `0652b9b0` (`03b66cb0 <- 00ac6640`) 硬编码 `r8d=0xb (11)`，超出 `0..6` 分类数组，用于特殊事件/场景点占用。)*

#### D. `CPedPopulation` 道路/生成器倍率 8 槽（`06dd5880..06dd589c`）

纠正旧文档将 `06dd5880..589c` 推测为车流/停放车辆的假设：全二进制 `.text` RIP 相对字节扫描与调用链追踪证实，该 8 槽属于 `CPedPopulation`（`0926/0927` 域及 `04bdxxxx` 命名空间），由 `0062f300`（`0062f2a0 <- 03922dd0`，注册于 `0391de39` 散列 `0xcfe03338`）重置为 `1.0f`，并与 `03b68b60` 写入的 `06dd5870..7c` 曲线系数相乘：

| 槽位 | 写口 / Native | 实际消费者（全 `.text` 扫描证实） |
|---|---|---|
| `06dd5880` | `03b6d4f0` (`04bd8960` `0x20e10293d13add21`) | `04ed4f00` (`* [06dd5870]`) -> **同时**服务于行人生成器 `04ed4d10`/`00071dc0` 与路径段密度 `04ea8400 -> 04ea8110` |
| `06dd5884` | 无直接写口（仅 `0062f300` 重置） | `000e9f30` (`* [06dd5878]`) -> `03b70b50`（生成器预算缩放） |
| `06dd5888` | `03b6d500` (`04bdbd40` `0x1df591da54f2aac0`，min) | `04ea85a0` (`* [06dd58a0]`) -> `04ea8400 -> 04ea8110` |
| `06dd588c` | `03b6d520` (`04bdb5e0` `0x5e3fc76785aa9ebc`，min) | **全 `.text` 0 处直接 RIP 相对读取**（非实际停放车开关，原推测不成立） |
| `06dd5894` | 无直接写口（仅 `0062f300` 重置） | `04ea8400@04ea8435` 直接相乘 |
| `06dd5890`/`98`/`9c` | 仅 `0062f300` 8 槽 `ymm` 重置 | 无其他直接引用 |

#### E. `CVehiclePopulation` 真正的车辆密度 5 槽控制块（`0a4a7d14..0a4a7d24`，**本轮新发现，成立**）

全二进制 `04400000..04c50000` 单浮点脚本 native 扫描定位出真正的 `CVehiclePopulation` 密度块（位于车辆 native 段 `04a8e170..04a92940`）。会话初始化由 `05b4cb20` 将 `0a4a7cf0..0a4a7d4c` 全置 `1.0f`；**每帧重置由 `0095c690 -> 0095c700`**（调用链 `02e26c50 -> 0095c640 -> 0095c690`）将 `0a4a7d14`、`0a4a7d18`、`0a4a7d20` 写回 `1.0f`：

| 地址 | 写口 / 脚本 Native（64 位散列） | 语义与消费者（`成立`） | 重置相位 |
|---|---|---|---|
| `0a4a7d14` | `0095c720` <- `04a90fd0` (`0x6f1e15f3e06e2bbb`) | **行驶/环境车辆本帧密度（`ThisFrame`）**：`abs(cur-1)<=eps ? new : min(cur,new)`；由 **`0513f300`** 汇总，直接喂给 `00274720`（`<=0` 拒绝）、`00d57360`（`<=0` 拒绝）、`0170e840`、`02139100`、`05572550` | 每帧 `0095c713` 写回 `1.0f` |
| `0a4a7d18` | `031091c0` <- `04a92940` (`0x48e24b3273b0167d`) | **随机道路车流本帧密度（`ThisFrame`）**：`ThisFrame` min 语义；由 **`03110a40@03110b65`** 车流循环直接读取 | 每帧 `0095c713`（`vmovlps qword [0a4a7d14]`）写回 `1.0f` |
| `0a4a7d1c` | `03109200` <- `04a8e170` (`0xfa3ff61b2cbda50c`) | **行驶/环境车辆持久上限**：在 **`0513f300@0513f348`** 末尾以 `vminss` 夹取（写 `0.0f` 强制 `0513f300` 恒返 `0.0f`） | 仅会话初始化 `05b4cb5f` |
| `0a4a7d20` | `0095c760` <- `04a908c0` (`0xc729e2b501205689`) | **停放车辆本帧密度（`ThisFrame`）**：`ThisFrame` min 语义；由 **`04f566a0`** 汇总，直接喂给 `04ea2d70` (`030f8670` 停放车/车位生成) 与 `04f565d0` | 每帧 `0095c709` 写回 `1.0f` |
| `0a4a7d24` | `03109210` <- `04a90870` (`0xe0650b81a99ac517`) | **停放车辆持久上限**：在 **`04f566a0@04f566b8`** 末尾以 `vminss` 夹取（写 `0.0f` 强制 `04f566a0` 恒返 `0.0f`） | 仅会话初始化 `05b4cb5f` |

---

### 2.2 全二进制随机源清单与构建期定种方案

本轮对 PE 导入表全部时间/熵 API（`QueryPerformanceCounter`、`GetTickCount64`、`_time64`、`srand`/`rand`、`std::_Random_device`、`BCryptGenRandom`、`GetSystemTime*`）及全 `.text` 主流 PRNG 常数（`0x5cdcfaa7`、`214013/2531011`、`1664525/1013904223`、`0x6c078965`/`0x9908b0df`、`69069`、`rdrand`/`rdseed`）完成了穷举审计，将全 EXE 随机源归为 6 组：

#### 组 1（核心新发现）：RAGE `rage::mthRandom`（MWC `0x5cdcfaa7 = 1557985959`，2,026 函数 / 3,491 处）

- 核心接口：`04e52400` = `mthRandom::Reset(this, u32 seed)`（`seed==0` 变 `1`，算 `(s * 0x5cdcfaa7) + (s ^ ror16(s))` 存 `[rcx]`）；`04e523e0` = 构造包装；`04ea3f00` = `mthRandom::SetFullSeed(this, u64 state)`（`mov [rcx], rdx; ret`）。
- 重要发现：`CPedPopulation` 自身随机状态 `0926e7f0`（`03b68c8d..ca4`）以及 `01561780`、`0302a570`、`05ac25a0` 均**从主全局 `06df5b88` 抽种派生**；因此锁定 `06df5b88` 即可同步锁定人口主随机流。
- 全二进制 **22 处 `mthRandom` 非确定性初种/重播点**（20 处 QPC/墙钟初种 + **2 处可变 dt 游戏毫秒 `[0abbef40]` 重播主全局 `06df5b88`**，全部已纳入 `--test-harness` 补丁表 `test_harness_patches.rs`）：

| 编号 | 播种/重播点 RVA | 原指令（字节） | 目标随机状态 / 影响面 | 构建期定种导出 |
|---|---|---|---|---|
| 1a | `021b76a3` | `call [06793550]` QPC (`ff 15 a7 be 5d 04`) | `CGame::Init` 初播 **`06df5b88`（主玩法 RNG，1,431 函数 / 3,605 引用）** 与 `098f8270` | `gta6_pc_th_seed_qpc_master`（独立固定盐，零线程竞态） |
| 1a-r1 / r2 | `036e91d5`, `036f4002` | `call 04e52400` (`e8 26 92 76 01` / `e8 f9 e3 75 01`) | `036e91c0` 与 `036f3fc0` 读取可变 dt 游戏毫秒 **`[0abbef40]`** 直接调用 `mthRandom::Reset(&06df5b88, edx)` 且**不恢复原态**，若不拦会直接冲掉 `1a` 设定的固定种子 | `gta6_pc_th_seed_mth_reset_reseed`（开启 `GTA6_FIXED_SEED` 时以 `SALT_MTH_RESEED` + `SEQ_MTH_RESEED` 派生非零定种替代 `edx`；未开时原样透传） |
| 1b | `05cb1714` | `call 04e4ba80` ms (`e8 67 a3 19 ff`) | 播 **`0ab7ef38`（#2 全局 `mthRandom`，232 函数 / 355 引用）** | `gta6_pc_th_seed_systime_ms` |
| 1c | `03deca14` | `call [06793550]` QPC (`ff 15 36 6b 9a 02`) | 播 `098c1808` | `gta6_pc_th_seed_qpc` |
| 1d | `05c8f59d` | `call 04e4bad0` ticks (`e8 2e c5 1b ff`) | 播 `071b6388` + `071b6380`（调用者循环要求低 32 位非零，已保证非零） | `gta6_pc_th_seed_systime_ticks` |
| 1e | `02ee19b1` | `call [06793550]` QPC (`ff 15 99 1b 8b 03`) | 播静态局部 `07ed5298` | `gta6_pc_th_seed_qpc` |
| 1f | `05cd2632` | `call [06793550]` QPC (`ff 15 18 0f ac 00`) | 播静态全局 `078d3d08`（经 `04ea3f00`） | `gta6_pc_th_seed_qpc` |
| 1g–1h | `04b998b1`, `0594b06b` | `call 04e4ba80` ms | 2 处局部 `mthRandom`（经 `04e52400`/`04e523e0`） | `gta6_pc_th_seed_systime_ms` |
| 1i–1t | `01285dd1`, `01285eae`, `012c44b0`, `01441faf`, `01488f10`, `0285d099`, `0285d6d6`, `02e47309`, `0464036f`, `048905af`, `059bb9e1`, `05a94fb3` | `call [06793550]` QPC（6B） | 全部 12 处局部 `mthRandom(1) -> QPC -> 04ea3f00(u64)` | `gta6_pc_th_seed_qpc`（输出合法非零 64 位 MWC 态） |

#### 主 RNG `06df5b88` 其余重播点与多线程共享计数器边界（重要说明）

1. **其余 4 处 `mthRandom::Reset(&06df5b88, ...)` 审计结果**（全 `.text` 穷举 `lea ..., [06df5b88]` 共 9 处：除 `021b76b4` 初种、`036e91d5`/`036f4002` 已修补的 `[0abbef40]` 重播，以及 `02d02070`/`03b59010` 两处仅取 fallback 指针不重播外，尚余 4 处）：
   - `04ebc920@04ebc9b7` 与 `04ebca19`：以对象缓存时间戳 `[rax+0xc]`（与 `[0abbef40]` 比对）暂播 `06df5b88` 抽 1 次冷却延迟后，于 `04ebca19` 改用 `[rsi+0x220]` 重播 `06df5b88`；该路径在冻结态不运行，但在非冻结动态运行中 `[rax+0xc]` 仍受可变 dt 影响且 `[rsi+0x220]` 会覆盖 `06df5b88` 当前流位置。
   - `010f8f10@010f8f2f`（可选非空 `[r8]`）、`03c78830@03c7887c`（实体字段 `word [rax+0xf8]`）、`052976c0@05297898`（`[rcx+0x220]`）：均由实体/区域确定性数据而非墙钟重播，但也表明游戏本身会按实体逻辑临时重设 `06df5b88`。
   - *(注：全局 `0ab4e7c0`、`0abc3ca8`、`0a958478`、`09aac800`、`09aabc90`、`06dd59d0` 均以常量 `1` 初始化；另有 18 处从 CRT `rand()` 取种，随组 2 自动定种。)*
2. **12 处局部 QPC 点共享单一原子计数器（`SEQ_QPC_LOCAL`）对确定性的影响**：
   - 单次初始化的主全局源（`021b76a3` 主 RNG `gta6_pc_th_seed_qpc_master`、`023cefba` 渲染线程 CRT `srand`、`0415e794` `std::mt19937`）各自使用独立常量盐且无共享序号，**不受线程调度竞态影响**。
   - 相反，`1c`/`1e`/`1f` 与 `1i–1t`（12 处局部 QPC 点）共用 `SEQ_QPC_LOCAL.fetch_add(1)`（同理 `SEQ_SYSTIME_MS`、`SEQ_MTH_RESEED`、`SEQ_TICK64` 各自按调用次序递增）。在多线程作业调度或 DirectStorage 流送到达时序略有波动的非冻结运行中，**不同工作线程/对象调用 `gta6_pc_th_seed_qpc` 的先后顺序可能跨趟互换，导致具体哪个对象领到第 `k` 个派生种子发生变化**。
   - 因此，第 2 层 `GTA6_FIXED_SEED` 消除的是**墙钟 / QPC / OS 熵源的非确定性**，确保在固定顺序（如启动初始化与静止/冻结场景）下种子严格可复现；但它**不保证多线程并发流送与可变 dt 下的逐对象跨趟绝对一致**（后者属于第 3 层固定步长 + 按线程/实体键定种范畴）。

#### 组 2–6：其余随机源（全部核实）

| 组 | 随机源与播种点 | 影响面 | 构建期定种策略 |
|---|---|---|---|
| 组 2 | **CRT `srand`/`rand`**：全 EXE 仅 **`023cefba`**（渲染线程 `023cefb0` 调 `_time64(NULL)` -> `023cefc2 srand`）一处播种；全 EXE 28 处 `rand()` 调用（含 18 处向 `mthRandom` 喂种）；其余线程在 Windows UCRT 下默认从确定性 `_holdrand = 1` 起步 | 渲染线程与 CRT `rand()` 消费者 | 补丁 `023cefba` -> `gta6_pc_th_seed_crt_time64`（独立固定盐，零线程竞态） |
| 组 3 | **`std::mt19937`**：全 EXE 仅 **`0415e794`** 调 `05f3fdc0 -> [06793708] std::_Random_device` 初始化 `099fd80c`（624 字状态，游标 `099fd808`，扭转 `04199a20`，取样 `01cc3e30`） | `05a093da/e6` 等消费者 | 补丁 `0415e794` -> `gta6_pc_th_seed_std_random_device`（独立固定盐） |
| 组 4 | **8 字 xorshift32**：**`05b57a96`** 调 `01726330 -> [06793bc8] GetTickCount64`，传 `05b57ab0` (`13/17/5`) 扩 8 字；`0457c7ca` 构造后在 `0457c7d5` 用 `[rsi+0x10]` 重播，`05b57a50` 直接使用初种 | `05b57a50` 等实例 | 补丁 `05b57a96` -> `gta6_pc_th_seed_tick_count64`（保证非零） |
| 组 5 | **`bcrypt.dll!BCryptGenRandom`**：`05f40420 -> 0216b40b`，仅 `0216ab4f` / `0216ad54` 两处（负错误码 `-0x67/-0x68/-0xad`，加密/TLS 库 DRBG） | 网络/TLS 安全随机，非玩法世界 | **明确排除**，不改动 |
| 组 6 | **非玩法/无熵源常量**：`06dd59cc`（MSVC LCG `214013/2531011`，固定初值 `0xcb536e6a`，证实为 `00845a80` 字节混淆编码）；全 `.text` 0 处 `rdrand`/`rdseed` | 无墙钟熵注入 | **无需补丁** |

---

## 3. 第 1、2 层补丁架构、构建隔离与开关规范（已实现并离线验证）

### 3.1 代码布局与构建产物差异（事实口径）

- **EXE 补丁表（独立文件）**：`tools/pe_relinker/src/test_harness_patches.rs`（共 **27 条** `FnPatchSpec`，含 `036e91d5`/`036f4002` 两处主 RNG 重播修复，全部精确校验原字节并在 `validate_patch_table()` 中纳入全集重叠校验）。
- **`tools/pe_relinker/src/main.rs`（构建期 `--test-harness` 门控）**：新增 `--test-harness` CLI 参数（默认 `false`）；`all_patches(profile, test_harness)` 与 `patch_count(profile, test_harness)` 仅在 `--test-harness` 为 `true` 时合入 `TEST_HARNESS_PATCHES`。
  - **正式版默认构建（不带 `--test-harness`）**：**正式版 EXE（`gta6pc.exe`）不变**——不写入 `TEST_HARNESS_PATCHES`，也不导入任何 `gta6_pc_th_*` 符号，与 `master@4436506` 原版 relinker 产出 EXE 的 SHA-256 逐字节一致（见 §3.3 两组哈希对照）。
  - **平台 DLL（`gta6_platform.dll`）的变化**：`runtime/platform/src/lib.rs` 无条件编译 `mod diag_test_harness;`，`runtime/platform/gta6_platform.def` 多了 **10 个** `gta6_pc_th_*` 导出。因此默认构建出的 `gta6_platform.dll` 带着这些诊断代码与 10 个导出；正式版 EXE 不导入也不调用它们，不为此另加 Cargo feature（诊断代码默认关闭，符合 `AGENTS.md` §2）。
  - **独立测试版构建（带 `--test-harness`）**：产出独立测试 EXE（如 `build/testharness/gta6pc.exe` 或 `build/gta6pc_testharness.exe`），在 27 处调用点经 `.gta6pc` 蹦床调用 `gta6_platform.dll!gta6_pc_th_*`。测试 EXE 存在蹦床转发开销：即使环境变量全部未设置，这 27 处仍会经过跨 DLL 转发与 `OnceLock` 配置检查后再调用原 RAGE/Win32/CRT 函数。
- **运行时诊断模块（默认关闭）**：`runtime/platform/src/diag_test_harness.rs`（导出 **10 个** `gta6_pc_th_*` 符号，登记于 `runtime/platform/gta6_platform.def`；冻结锁存后每 5 s 节流输出 `[TEST_HARNESS_STATUS]`，含主更新循环计数 `frame_ticks`、`paused=(a,b,menu,cam)`、`game_ms=[0abbef40]`、`game_gen=[0abbef44]`、`rt_ms=[0a943788]`，其中 `menu` 解引用 `dword ptr [[0a02d000]]`；`runtime/platform/src/diag_teleport.rs` 仅暴露 `is_teleport_settled()` 原子布尔；不含任何 `bridge_guard.py` 桥特征标记）。
- **基准脚本支持**：`tools/bench/run_teleport_run.ps1`（合并 `4436506` 与 `d062125` 后同时保留 `-ExtraEnv` / `frame_trace.tsv` 与测试框架参数）提供可选参数 `-TestHarness`（优先选用 `build/testharness/gta6pc.exe` 以复用 AMD DxcCache，不存在时回退 `assets/gta6pc_testharness.exe`）、`-ExePath`（显式指定 EXE 路径，覆盖默认与 `-TestHarness`），以及 `-FreezeWorld`、`-FreezeMode`、`-FreezeAfterMs`、`-FreezeAllowCam`、`-PedDensity`、`-VehDensity`、`-FixedSeed`（全部默认空；若未传 `-TestHarness`/`-ExePath` 却传了测试框架参数则告警）。

### 3.2 环境变量开关（仅对 `--test-harness` EXE 生效，全部默认关闭）

| 环境变量 | 默认值 | 层级 | 作用说明 |
|---|---|---|---|
| `GTA6_FREEZE_WORLD=1` | 关 | 第 1 层 | 在主循环 `0081267b`（早晚采时之前）调用原生 `PauseA` (`02226a50`) 冻结模拟而保持完整渲染；待 `0abbe2e0` 锁存后打印 `[TEST_HARNESS_FROZEN]` 并每 5 s 输出 `[TEST_HARNESS_STATUS]`。若同时设 `GTA6_TELEPORT`，自动等待 `TELEPORT_SETTLED` + 3 帧后再冻结（`@seq:` 切点时自动解冻并重新冻结） |
| `GTA6_FREEZE_MODE=a\|b` | `a` | 第 1 层 | 选择原生 `PauseA` (`02226a50`) 或 `PauseB` (`02226a70`) |
| `GTA6_FREEZE_AFTER_MS=<ms>` | `18000` | 第 1 层 | 未设 `GTA6_TELEPORT` 时，3D 锚点后等待指定毫秒且切人/载入空闲后触发冻结 |
| `GTA6_FREEZE_ALLOW_CAM=1` | `0`（锁相机） | 第 1 层 | 设为 `1` 时置引擎字节 `[098c14e6] = 1` 允许冻结态移动镜头；默认 `0` 锁死镜头防漂移 |
| `GTA6_PED_DENSITY=<0..1>` | 关 | 第 2 层 | 每帧覆写 `CPedPopulation` 主/副预算（`06d31b54/58`）、全 7 分类（`09274020..38`）及道路/生成器槽（`06dd5880/84/88/8c/94`） |
| `GTA6_VEH_DENSITY=<0..1>` | 关 | 第 2 层 | 于每帧 `0095c700` 重置之后及 `0081267b` 覆写 `CVehiclePopulation` 5 槽（`0a4a7d14/18/1c/20/24`） |
| `GTA6_FIXED_SEED=<u64>` | 关 | 第 2 层 | 支持十进制或 `0x` 十六进制；以 SplitMix64 + 独立域盐替换 23 处非加密熵初种点及 `036e91d5`/`036f4002` 两处 `[0abbef40]` 重播点（强制非零防死循环/零不动点） |

### 3.3 离线构建与 SHA-256 核验结果（基于当前 `master@4436506` / `d062125`，仅在本 worktree 内）

- `cargo build --release -j 4 -p gta6_platform -p pe_relinker`：0 错误，新增文件 0 警告。
- **正式版 EXE SHA-256 对照（本分支默认构建不带 `--test-harness` vs `master@4436506` 原版 `pe_relinker`）**：
  - `native-zen2`（1,191 补丁，`120,206,848 B`）：
    - `master@4436506`：`79b9128638f1e91a44df23900ae3431c81372427104db1c6605e5af62ceb217d`
    - 本分支默认构建 `build/gta6pc.exe`：`79b9128638f1e91a44df23900ae3431c81372427104db1c6605e5af62ceb217d`（**完全一致**，`gta6_pc_th_*` 导入数 = **`0`**）
  - `compat`（1,223 补丁，`120,207,872 B`）：
    - `master@4436506`：`d9f8975362e5f6cd511dcbe2d58e614dafb3b89b6d3c52914dd4ea2d310d3558`
    - 本分支默认构建：`d9f8975362e5f6cd511dcbe2d58e614dafb3b89b6d3c52914dd4ea2d310d3558`（**完全一致**）
- **独立测试版 EXE 构建与 `pefile + capstone` 二次核验（`--test-harness`）**：
  - `native-zen2` -> `build/gta6pc_testharness.exe`（1,218 补丁 = 1,191 + 27，`120,207,872 B`，SHA-256 `9ad059d813af2cc741e6f5dce9141bbf655a50bdd538fa1930b8efa1dd1216f4`）
  - `compat`（1,250 补丁 = 1,223 + 27，`120,208,384 B`，SHA-256 `2db57c0ab8efa70b66534190ed1b7c4eb8024e396ba15c3674d49141a9b51312`）
  - `gta6_platform.dll` 导出 128 项（比原版多 10 个默认不调用的 `gta6_pc_th_*` 导出），`build/gta6pc_testharness.exe` 导入 126 项（缺失 = 0，含全部 10 个 `gta6_pc_th_*`），全部 **27 / 27** 处补丁指令精确解析为 `call .gta6pc_tramp`（6B 原指令补 1B `nop`）-> `ff 25 [IAT]` -> 对应 `gta6_pc_th_*`。

---

## 4. 真卡验证方案与对照口径（Single-Run Verification Plan）

> **执行前提**：经 `<gpu-queue>/queue.ps1` 排队，先过 `tools/gpu_healthcheck`（空命令列表 fence < 100 ms），看门狗按 `AGENTS.md` §6 执行；测试版 EXE 由 `pe_relinker --test-harness --dst build/testharness/gta6pc.exe`（保持文件名 `gta6pc.exe` 以复用 AMD DxcCache）独立产出，不覆盖正式版 `assets/gta6pc.exe`。

### 4.1 明确区分两种对照目的与基线取法

冻结验证趟关闭了行人和车辆（`-PedDensity "0" -VehDensity "0"`），与常规未关闭人口的基线**渲染负载不同**（动态蒙皮 BLAS 与动态车辆/行人绘制量更低）。因此必须按验证目的区分基线：

1. **只证明“世界是静止的”**：**不需要未冻结基线**。单跑 §4.2 冻结趟，直接看 `game_ms/game_gen`、`[PRINT_POS]` 坐标/镜头/时钟及冻结窗内 PNG 两两差值即可。
2. **要证明“GPU 每帧仍在完整渲染”（直接比较 draw 数与 GPU 帧耗时）**：**未冻结基线也必须关闭行人和车辆**（且使用同一只读存档母副本、同一预设 `city_center`、同一 `2560x1440`、同一 `ProfileOn=1` 与 `ProfAfterSettle="2.0:30.0"`，仅去掉 `-FreezeWorld`）：

```powershell
# 等负载未冻结基线（同样关闭行人和车辆，用于直接对比 draw 数与 GPU 帧耗时）
.\tools\bench\run_teleport_run.ps1 `
    -RunName "th_base_city_unfrozen_empty" `
    -TestHarness -Teleport "city_center" -PrintPos "1" `
    -PedDensity "0" -VehDensity "0" -FixedSeed "42" `
    -ProfAfterSettle "2.0:30.0" -ExitAfterSettle "35.0" `
    -CapAfterSettle "5.0,20.0,32.0" -ProfileOn "1" -MaxSeconds 180
```

*(若只用正式版 `gta6pc.exe` 的常规 `city_center` 基线〔行人/车流开启，如 `city_stand_prof1`〕作参考，因两边动态负载不同，仅可用于核对渲染主管线结构未塌缩，不可把两边 draw 数或 GPU 毫秒差直接当作冻结本身的影响。)*

### 4.2 单趟冻结验证命令

**仅跑 1 趟**（单一路线 `city_center`，固定种子 `GTA6_FIXED_SEED=42`，冻结稳态持续 **≥ 30 s**）：

```powershell
.\tools\bench\run_teleport_run.ps1 `
    -RunName "th_verify_city_frozen" `
    -TestHarness -Teleport "city_center" -PrintPos "1" `
    -FreezeWorld "1" -PedDensity "0" -VehDensity "0" -FixedSeed "42" `
    -ProfAfterSettle "2.0:30.0" -ExitAfterSettle "35.0" `
    -CapAfterSettle "5.0,20.0,32.0" -ProfileOn "1" -MaxSeconds 180
```

### 4.3 验收指标、对照关系与阈值说明

> **指标口径注意**：`[TEST_HARNESS_STATUS]` 中的 `frame_ticks` 是在主线程 `CApp::RunUpdate`（`0081267b`）里累加的，计的是**主更新循环次数**，不是渲染帧数（仅作辅助确认主循环未阻塞）。判断“GPU 每帧仍在完整渲染”一律以**渲染侧计数**为准：`profile_report.txt` 的 `Present` 次数、`frame_times_3d.tsv` 行数 / `TELEPORT_STEADY_SUMMARY` 渲染帧号、每帧 draw/dispatch 数，以及硬件 GPU 时间戳。

| 验收维度 | 采集来源与对照对象 | 量化判据 | 阈值性质与取法说明 |
|---|---|---|---|
| **1. 世界模拟与游戏时钟冻结** | `gta6pc.log` 中 `[TEST_HARNESS_FROZEN]` 至 30 s 内全部 `[TEST_HARNESS_STATUS]`（每 5 s 一次）〔自证，无需基线〕 | `paused=(a=1,b=0,menu=0,cam=1)`（`menu` 为 `dword ptr [[0a02d000]]` != 1）；`Δgame_ms ([0abbef40]) == 0` 且 `Δgame_gen ([0abbef44]) == 0` | **精确条件**：反汇编 `02226710..02226735` 证实暂停后跳过 `0abbef40` 域推进，任何非零增量均代表冻结未生效或中途解冻 |
| **2. 世界坐标、镜头姿态与 `CClock` 静止** | `gta6pc.log` 中 `[TEST_HARNESS_FROZEN]` 之后 30 s 内全部 `[PRINT_POS]`（每 1 s 一次）〔自证，无需基线〕 | `ped=(x,y,z)` 变化 `= 0.000 m`；`cam=(x,y,z)` 变化 `= 0.000 m`；`cam (h,p)` 变化 `= 0.00 deg`；`clock` 恒定 `13:45:00` | **日志精度条件**：由 `diag_teleport.rs:752` 输出格式（坐标 `%.3f` m、角度 `%.2f` deg）与 §1.2 Stage 0/7/9/10/16/17 早退决定；*(如需单独证明 `PauseA` 自身冻结 `CClock` 而非 `diag_teleport` 锁钟，可改用同坐标 `time=keep` 变体确认 `clock=HH:MM:SS(p=0)` 停走)* |
| **3. GPU 每帧仍在完整渲染** | **渲染侧指标**：`frame_times_3d.tsv` 行数、`gta6_native.log`（`TELEPORT_STEADY_SUMMARY` 帧号区间）、`profile_report.txt`（`Present=1.0/f`、每帧 `Draws`/`DispatchMesh`/`ExecuteIndirect`/`Dispatches`/`RT GI Dispatches`、GPU 时间戳 `Q_DIRECT_0` / `Q_COMPUTE_0..3`）〔与 §4.1 同空街未冻结基线 `th_base_city_unfrozen_empty` 对照〕 | 1. 30 s 窗内 `frame_times_3d.tsv` 渲染帧数 **≥ 900 帧**且 `Present = 1.0/f`（同时实时域 `Δrt_ms >= 30,000 ms`、`frame_ticks` 持续递增）；<br>2. 与同空街未冻结基线 `th_base_city_unfrozen_empty` 逐项对照 `Draws`/`DispatchMesh`/`ExecuteIndirect`/`TLAS Build`/`RT GI Dispatches` 与 `Q_DIRECT_0`/`Q_COMPUTE_0..3` GPU 耗时，确认未发生暂停短路或空帧退化 | **`≥ 900` 帧为经验值**：按保守下限 `30 fps × 30 s` 取定，约为 `r23_08_city_walk_full`（1440p, `ProfileOn=1`, 30 s 窗 `1,371` 帧 = `45.69 fps`）的 `0.66×`、约为 `r23_01_city_walk_base`（30 s 窗 `1,624` 帧 = `54.14 fps`）的 `0.55×`。`r23_08_city_walk_full/profile_report.txt` 完整管线参考量级：`ECL=36.2/f, Draws=278.4/f, Disp=2719.6/f, Mesh=1128.5/f, EI=6452.9/f, TLAS=5.00/f, RT GI=16.11/f, Q_DIRECT_0=17.717 ms/f, Q_COMPUTE_0..3=2.982 ms/f`（该 `r23_08` 含车流/行人，仅作量级参考；等负载对比以 `th_base_city_unfrozen_empty` 为准） |
| **4. 冻结窗内画面静止与残留 `dt` 边界** | 本趟 `captures/` 下 `t_settle = 5.0 s / 20.0 s / 32.0 s` 三张无损 PNG 两两对比〔自证，无需基线〕 | 静态建筑/角落区域 `MAE <= 1.0 / 255`，全图 `median <= 2.0 / 255`；另单列水面/云/植被/粒子区域 `mean` 差值以记录残留正 `0abbef4c` 与实时帧戳的影响 | **`1.0` 与 `2.0` 均为经验值**：参照 `PROGRESS.md:2935` 中 `r23_final_pix_newgame` vs `r23_base_pix_newgame`（`t=51.0 s` 同取景 PNG 对比实测：`static_corner = 0.28 / 255`、`median = 1.00 / 255`、`mean = 4.29 / 255`），分别按实测值的 **`~3.6×`（`1.0 / 0.28`）** 与 **`2.0×`（`2.0 / 1.00`）** 取余量，兼顾 TAA 抖动相位并能检出场景/相机漂移 |
| **5. 种子日志与 0 熔断** | `gta6pc.log`（`[TEST_HARNESS_SEED]`）+ `run_teleport_run.ps1` 退出码 | 打印 `[TEST_HARNESS_SEED] ... GTA6_FIXED_SEED=42 -> lo32=...`；前后 `gpu_healthcheck 100` PASS，0 `DeviceRemoved`，0 看门狗超时，退出码 `0` | **精确条件**：对应 `diag_test_harness.rs` 主种子确定性派生与 `AGENTS.md` §6 真卡安全规则 |

*(注：如需后续做**跨趟方差收敛**对照，已有同构建未冻结两趟实测噪底作为参照：`<repo>/build/runs/r23/` 中 `r23_01_city_walk_base` vs `r23_01b_city_walk_base`（`2..32 s`）均值差 **`0.102 ms`**〔`18.472` vs `18.574 ms`，中位差 `0.293 ms`〕，`r23_06_drive_base` vs `r23_06b_drive_base`（`15..45 s`）均值差 **`0.956 ms`**〔`21.342` vs `22.298 ms`，中位差 `0.941 ms`，1% low 差 `6.493 ms`〕。其余可选细项如 `GTA6_FREEZE_ALLOW_CAM=1` 摇杆测试、`GTA6_FREEZE_MODE=b`、`PED`/`VEH` 独立消融及野生动物 `3/4/5` 实地分类核验，按需单点抽查即可，不纳入主验收单趟。)*

### 4.4 核实状态汇总（已静态核实 vs 仍需真卡确认）

- **已静态核实（成立）**：
  - 构建期 `--test-harness` 门控与 EXE 哈希对照：`pe_relinker` 默认构建（`native-zen2` / `compat`）产出的正式版 EXE 与 `master@4436506` 原版 relinker 产物 SHA-256 一致，`0` 个 `gta6_pc_th_*` 导入；默认 `gta6_platform.dll` 包含 10 个默认不调用的 `gta6_pc_th_*` 导出；`--test-harness` 构建 27 / 27 处补丁与 10 / 10 导出全部核验通过。
  - 主循环暂停门控与渲染管线无暂停短路：`00812620`、`00812676`、`0081267b`、`00812696`、`0081269b`、`008126a2`、`021b6ca0`、`023cb230`、`023cf6a0`、`023cefb0..023cf210`、`09c3b740`、`00120790..024824ab`。
  - 暂停请求/锁存/计时域：`02226a50/60/70/80`、`07446279/7a/7b`、`0abbe2e0/e1`、`04f7b6a0`、`022264d0..67e8`、`0abbef40/44/4c`、`0a943788`。
  - 相机锁定与覆盖机制：`063da690`、`0073d260`、**`000f1770`（仅读 `[098c14e6]`）**、**`0073d370`（实际暂停判定）**、`098c14e6`、`0a02cf1d`、`051d8c80`、`0073c900`/`0073c9c0`、`00a811e0`。
  - 池与 `CPedPopulation` 密度及 7 分类：`0abb6918 (peds)`、`0abbe8c8 (vehicles)`、`03b68be0 (CPedPopulation)`、`06d31b54/58`、`00040580`、`04e592d0`、`09274020..38`（类 0 人类场景、类 1 载具乘员、类 2 `"Humans"`、类 6 动物场景成立；类 3/4/5 属野生动物生成器 `0652b910` 成立、具体子类待真卡确认）、`06dd5880..9c`（`06dd588c` 证实无直接读取）。
  - `CVehiclePopulation` 5 槽及每帧重置：`0095c690 -> 0095c700`、`05b4cb20`、`0a4a7d14/18/1c/20/24`、`0513f300`、`04f566a0`、`03110a40`。
  - 全二进制 25 处 RNG 补丁点：`04e52400`/`04e523e0`/`04ea3f00`、`021b76a3 -> 06df5b88/098f8270`、**`036e91d5`/`036f4002`（`[0abbef40]` 重播 `06df5b88` 修复）**、`05cb1714 -> 0ab7ef38`、`03deca14 -> 098c1808`、`05c8f59d -> 071b6388`、`02ee19b1 -> 07ed5298`、`05cd2632 -> 078d3d08`、`04b998b1`、`0594b06b`、12 处局部 `QPC -> 04ea3f00`、`023cefba` (CRT)、`0415e794` (MT19937)、`05b57a96` (xorshift32)，以及排除 `05f40420` (`BCryptGenRandom`) 与 `06dd59cc` (混淆编码)。
- **仍需真卡确认**：
  - 冻结态下 GPU timestamp 逐 pass 耗时与同预设未冻结基线的精确对照（确认无隐藏渲染子 pass 在暂停态退化或跳执行）；
  - 残留正 `0abbef4c` 与实时帧戳对水面、云、粒子、发丝、布料在 30 s 冻结窗内的像素级影响幅度；
  - `0927402c` (`i=3`)、`09274030` (`i=4`)、`09274034` (`i=5`) 三个野生动物子类的具体对应；
  - `GTA6_PED_DENSITY=0` / `GTA6_VEH_DENSITY=0` 对已加载存量对象与纯脚本生成对象的边界；
  - `GTA6_FIXED_SEED` 在多线程作业并发（`SEQ_QPC_LOCAL`）与 `04ebc920` 等动态重播存在时的实际方差收敛幅度。

---

## 5. 第 3 层：确定性回放调查（保留原调查）

**主更新是可变 dt，不是固定 30 Hz。** `022266a1..66e1` 量 QPC 差，`02226040` 算本步和余数。R16 已在 `0222605a/02226854` 把晚路下限从帧率倒数重指 `06847660`，普通受限路在 1 倍约为 `[1/3000,1/15] s`。主域 `0abbef40` 的 `+00/+04/+08/+0c/+10/+14/+18` 为累计毫秒、代号、上次累计、本步秒、截断毫秒、倒数和余数。

- **两趟差异来源**：`diag_input_rec.rs:361` 的 `START_POS` 仅恢复镜头角，不恢复玩家 XYZ/速度/任务；录放各自按 `min(轮询墙钟差,100 ms)` 累加，与主域 `1/15 s` 上限存在相位差；`CNewLoadScene` 活动字节 `09dd7d4d` 清零不等价于碰撞/导航/细 mip 全就绪；水面 GPU 高度/流向回读（`0124dbc4 -> 0124e100`）可反馈至浮力模拟。
- **阶段边界**：第 1、2 层先解决“静态冻结取景”与“空街/定种降噪”；第 3 层若需进一步压缩动态路线分叉，再立项按模拟代录放输入及固定步长。

---

## 6. 第 4 层：剧情与存档调查（保留原调查）

- **存档库**：`pc_xgameruntime.rs:945` 从 `GTA6_SAVE_DIR` 选本地根目录，`tools/bench/run_teleport_run.ps1` 复制独立只读母副本运行。`02895850` 引 `SARC`，`028d1f8d..1fc4` 读写 `Save Game Header` (`0x128`B) 与 `Save Game Data`，`028af2ea..36c` 区分 `ScriptSaveBlock` / `CodeSaveBlock`。
- **跳章/跳任务**：当前未定位可直接调用的跳章或通用完成入口；优先用各章自然存档母副本。
- **离线任务清单**：`common.rpf`（SHA-256 `31dc6aa5394dd8cd3c83b90c9661f37325f22851cc6d5d7150e11041c7618ced`）偏移 `0x219000` zlib 流解出 33,563B `CMissions` v3 XML（SHA-256 `e6f60f5500fdbac906a31b12ca215057f7c4da63e34d338033e04baadb017265`），含 5 个章节标记、145 个不同 `MissionId`（`CH1`: 32, `CH2`: 24, `CH3`: 37, `CH4`: 30, `CH5`: 16, 无章标: 6），明细同下附录。

## 附录：离线任务 ID（保留自 `common.rpf@0x219000`）

| 标签 | 索引与 MissionId |
|---|---|
| CH1 | `1:INT_PROLO`、`2:INT_CHASE`、`3:FT_AMUCO`、`4:FT_KMODSHP`、`5:COM_KBOS_SHOP`、`6:COM_KBOS_COLAT`、`7:COM_KBOS_RADR`、`8:COM_KBOS_NEIGHB`、`9:COM_SFH_MVFN`、`10:INT_PRISO`、`11:INT_BANK`、`12:CTI_PIL_RD_BC_PARENT`、`13:COM_KBOS_PLNDATE`、`14:INT_PLNSH`、`15:BIL_FUN`、`16:INT_AIR`、`17:COM_KBOS_CLEAN`、`18:HO_PAR_KEYCO`、`19:BIL_PICK`、`20:BIL_HOUSE`、`21:BIL_WHEEL`、`101:CSC_TRH_CHART`、`117:BIL_PICK_DAY_TIME_START`、`118:BIL_PICK_NIGHT_TIME_START`、`119:FT_AMUCO_FIRST_INTERACTION`、`120:FT_AMUCO_SECOND_INTERACTION`、`121:FT_KMODSHP_FIRST`、`122:FT_KMODSHP_SECOND`、`123:INT_PRISO_TRIGGER_EARLY`、`124:INT_PRISO_TRIGGER_LATE`、`129:COM_SFH_FLTPK`、`142:COM_KBOS_PLNDATE_PLANE_N_DINNER_DATE` |
| CH2 | `22:MTL_WAKE`、`24:FT_MOTEL_SHOP`、`25:MTL_DRIVE`、`26:COM_MECH_INTR`、`27:CTI_MECH_STFC`、`28:MTL_PAIN`、`29:MTL_MONT`、`30:HO_PAR_FRINT`、`31:MTL_CONT`、`32:MTL_MUD`、`33:CSC_DRT_CNVY`、`34:BIL_MOTEL`、`35:CLB_MEET`、`104:MTL_CHECK_LOW_REL`、`105:MTL_CHECK_HIGH_REL`、`115:BIL_MOTEL_NON_VIOLENT`、`116:BIL_MOTEL_VIOLENT`、`132:UP_MLSPM`、`133:UP_MLSPM_CONFRONT`、`136:FT_UP_MMRENT`、`137:FT_UP_MMRENT_MANAGER_INITIAL`、`138:FT_UP_MMRENT_MANAGER_CONFRONTED`、`139:FT_UP_MMRENT_MANAGER_LATE_NO_COPS`、`140:FT_UP_MMRENT_MANAGER_LATE_COPS` |
| CH3 | `23:robbergetawaydriverprep`、`36:CLB_DEAL`、`37:ROB_VEH`、`38:ANT_SRCH`、`39:ANT_CHASE`、`40:CSC_MOM_FLIP`、`42:COM_DEAL_INTR`、`43:COM_DLR_MISS`、`44:AO_DEAL_T_SYNTH`、`46:COM_ROB_DRIVEPREP`、`47:CLB_SCUFF`、`48:COM_CBO_CBINT`、`49:ROB_DRIVE`、`50:BIL_RED`、`51:ROB_BOAT_J`、`52:ROB_BANK`、`53:CTI_SHOW_HATH`、`54:AO_SHOW_L_EXP`、`56:BAN_SETUP`、`57:BAN_RESCU`、`58:CLB_STEAL`、`59:BAN_EXPLO`、`60:BAN_CARTE`、`61:BAN_SAFE`、`62:CLB_VIDEO`、`63:CLB_TOWER`、`64:FT_BAN_DISTR`、`65:BAN_FINAL`、`98:ANT_RECOV`、`99:ANT_INTRO`、`114:ANT_CHASE_AUTOLAUNCH`、`126:ANT_INTRO_APARTMENT`、`127:ANT_INTRO_STORAGE`、`131:ROB_BOAT_L_LUCIA`、`135:ANT_GIVE`、`141:BAN_PKBMB`、`143:ROB_BOAT_J_JASON` |
| CH4 | `66:MNY_HOTEL`、`68:MNY_CAR`、`69:CSC_DIG_DATA`、`70:MNY_PARTY`、`71:AIR_TAIL`、`72:CLB_HELI`、`73:AIR_TRAIN`、`74:CLB_PROMO`、`75:AIR_BEACH`、`76:AIR_BUS`、`77:AIR_GANG`、`78:AIR_SCOPE`、`79:MNY_ESCRT`、`80:CLB_EVI`、`81:AIR_TRUCK`、`82:MNY_KIDNP`、`83:CLB_PARTY`、`84:AIR_DRONE`、`85:AIR_HACK`、`86:AIR_RECRU`、`87:AIR_CATER`、`88:AIR_FINAL`、`109:AIR_CATER_DHF`、`110:AIR_CATER_DHP`、`111:AIR_CATER_DHS`、`112:AIR_FINAL_DATA_HACK_FAILED`、`113:AIR_FINAL_DATA_HACK_PASSED`、`125:MNY_KIDNP_AUTO-LAUNCH`、`130:COM_UP_BBWOR`、`146:MNY_HOTEL_AUTOLAUNCH` |
| CH5 | `67:SFH_TAXI`、`89:ROB_DEATH`、`90:BIL_CONFR`、`91:COA_HELIS`、`92:BIL_BOSS`、`93:BIL_PREG`、`94:COA_DOG`、`95:COA_SHIP`、`96:BIL_PRECI`、`97:BIL_PENT`、`100:BIL_LAW`、`102:BIL_PENT_M_MENDEZ`、`103:BIL_PENT_B_BRIAN`、`134:FIN_CONT`、`144:BIL_FINALE_M`、`145:BIL_FINAL_B` |
| 无章标 | `41:CSC_MOM_MSEVN`、`45:COM_DLR_COOK`、`55:COM_SHOW_TRAILER`、`106:RecoverDropTipShackDonnieAlive`、`107:RecoverDropTipShackDonnieDeadUnknown`、`108:INT_CRED` |
