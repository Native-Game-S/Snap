# 创作平台离线底座 · 第 1 步：ParCodeGen 反射表提取与三类数据验证

- 日期：2026-12-22（Asia/Shanghai）
- 分支 / 工作区：`feat/creator-tooling`（基线 `master` `b831602`），工作区 `<repo>-creator`
- 范围边界：**纯离线分析与离线工具**。未启动游戏、未跑 WARP/真卡、未触及 `runtime/`、`tools/pe_relinker/` 或游戏 EXE；所有原始 Xbox 文件仅以 `rb` 只读打开；零 GPL 代码复制；`bridge_guard` 指标与基线 `b831602` 保持一致（`runtime/` 91,008 行，桥特征标记 5）。
- 原始 EXE：`<xbox-1.0.2.1-original-dir>/game_scarlett_master.exe`（镜像基址 `0x140000000`，SHA-256 `e95020b2fa4a721db3df59fdecf75621730ac559d8835252f6c3b658d5a08993`）。

---

## 1. ParCodeGen 反射表在原版 EXE 中的定位与提取方法

### 1.1 静态注册入口（穷举确认）

反汇编验证原版 EXE 中 `BuildStructureFromStaticData`（`0x00c88700`）全程序仅有 2 处调用者，`parManager::RegisterStruct`（`0x00c885d0`）仅有 2 处调用者，`parManager::RegisterEnum`（`0x0110b880`）仅有 1 处调用者；全局 `parManager*` 位于 `0x0abcd240`。由此确认全部静态反射注册入口完备：

| 入口 RVA | 功能语义 | 静态调用次数 | 解析失败数 |
|---|---|---:|---:|
| `0x00c884b0` | `parBuildStructure` v1 | 19,535 | 0 |
| `0x01737990` | `parBuildStructure` v2（虚表 `0x065a1960`） | 127 | 0 |
| `0x004284e0` | `parStructure::SetBaseClass` | 12,384 | 0 |
| `0x003aa8f0` | `parStructure::SetFactories` | 18,611 | — |
| `0x006d14d0` → `0x0110b880` | `parRegisterEnum` | 3,877 | 0 |

另在成员枚举引用中发现 1 个未经过 `0x006d14d0` 注册的空枚举表（`0x06dbefa0`，哈希 `0x00000000`，0 项），合计 **3,878** 个枚举表。

### 1.2 核心二进制布局与提取要点

1. **`parStructureStaticData` 布局**（`extract_reflection.py` 读取）：
   - `+0x00`：`parStructure*` 运行时缓存（静态镜像中为 0）；
   - `+0x08`：`dir*` 字段目录指针。`dir` 首部为 `u8 flags`、`u16 nmem`、`u16 rel_offs[nmem]`，按位可选附带 8B 额外属性指针（`flags & 2`）及混淆字符串表指针（`flags & 4`，含结构体名与 `nmem` 个字段名）。其中 **2,992 个 0 成员结构体** 的 3 字节全零 `dir` 位于 `.data` 的 BSS 未初始化区（`va + SizeOfRawData <= rva < va + VirtualSize`），提取器需区分原始文件映射区与 BSS 区。
   - `+0x10`：`u32 name_hash`（大小写敏感 Jenkins one-at-a-time `joaat_cs`，全库 19,662 个结构体无哈希冲突）；
   - `+0x14`：`u32 size`（C++ `sizeof`）；
   - `+0x18`：`u16 packed_meta`（`& 0x7f` 为 `version_major`，仅 5 个结构体非零，含 `rage__fwSettingsData` v6；`(w >> 7) & 7` 为 `align_pow2`；高 6 位为运行时标志）；
   - `+0x1a`：`u32 member_offsets[nmem]`（按 2 字节非对齐紧排的 C++ `offsetof` 数组）。
2. **41 项成员类型表**（`0x066de9d0`，41 × 3B：`(fixed_size, fixed_align, class_kind 0..10)`），与 `par_types.py` 启动时逐字节校验。相较 GTA V 的 RAGE 9 新增/变更类型实测如下：
   - `ENUM`（`type=14`，大小表 `0x065a1fe0`）：`sub=0` 为 **8B（64 位枚举）**，`sub=1/2/3` 分别为 4/2/1B；
   - `STRING`（`type=11`）：`sub=3`（`atString`，16B）在 `byte[15] & 0x80` 时采用 **SSO 内联短字符串**（长度 `byte[15] & 0x7f`，字符内嵌于 `bytes[0..15]`）；`sub=14/15` 为 64 位哈希字符串（8B）；
   - `ARRAY`（`type=13`）：`sub=10`（16B）布局为 `(u32 count, u32 cap, u64 prd_ref)`（指针在末尾）；`sub=11`（`ATFIXEDARRAY_64`）为 `(u32 count, u32 cap)` 后接内联元素；
   - `MAP`（`type=16`）：`sub=1`（`atBinaryMap`，24B）=`u64 hdr + atArray`；`sub=2`（16B 开放寻址平面哈希表）；`sub=3`（16B **16 路 SIMD SwissTable `atSwissMap`**，`(u32 num_groups, u32 num_used, u64 prd_ref)`，每组 `u8 ctrl[16]` + 对齐的 `Pair[16]`）；
   - `SET`（`type=38`，`parMemberSet` `0x05718b30`）：`sub=0` 平面哈希集，`sub=1` 16 路 SwissTable 哈希集；
   - `GUID`（`class_kind=9`）：`type=34`（8B `GUID64`）、`type=39`（16B `GUID128`）；`type=40`（12B `VEC3F`）。
3. **运行时回填的子结构体指针**：静态 `.data` 中 `parMemberStructData[+0x24]` 为 0，由外层 `GetStruct` 函数调用 `child_GetStruct`（部分经 1 跳 `E9` 尾跳 thunk）并将返回值（有时经 `mov rcx, rax` 等寄存器传递）写入 `[member_desc + 0x24]`。利用 `.pdata` 函数边界 + 通用寄存器数据流传播 + `E9` thunk 追踪，成功解析 **11,259 / 11,331** 个结构体引用（`0` 处未知函数；剩余 72 处为显式 `NULL` 多态/外部指针：71 处 `STRUCT/sub=5` + 1 处 `STRUCT/sub=1`）。
4. **混淆字符串解码（`0x01a41050`）**：首字节为长度 `L`，后 `L` 字节逐字节异或滚动密钥 `key = (key + 0x9e) & 0xff`（初值 `0x9e`）。
5. **统一二进制容器模型（`0DRP` = `PSIN_PSO2`）**：
   - v73（`CMapData`）/ v74（`CMapTypes`）的 RSC 资源负载（`0DRP`）与现代 `PSIN`（`PSIN`/`LSCH`/`LENM`/`LSNS`/`LGID`/`LRSC`/`CHKS`）共享同一套 `psoResourceData` 块与 `prd_ref = slot | (delta << 20)` 寻址模型（`LRSC` 即指针掩码化后的 80B `0DRP` 头，写端见 `0x04083450..0x0408376e`）。
   - v73 资源中部分数组块（如 `0xea6b3a96`）位于 RSC 显存段（`0x6xxxxxxx`），需同时解压 `sys_size + gfx_size`。
   - `PSIN` 尾部 20B `CHKS` 校验和（`0x0408371e..0x04083754`、`0x04dd1900`/`0x04dd1920`）：将 `CHKS[8..16]` 清零后，对全文件执行**有符号字节（`movsx`）Jenkins OAA**（初值 `0x3fac7125`）。

---

## 2. 提取目录规模与定量指标

产物：[reflection_catalog.json](file:///<repo>-creator/build/runs/r_creator_p0/reflection_catalog.json)（66,662,077 字节）。  
工具：[extract_reflection.py](file:///<repo>-creator/tools/creator/extract_reflection.py) + [par_types.py](file:///<repo>-creator/tools/creator/par_types.py) + [test_creator.py](file:///<repo>-creator/tools/creator/tests/test_creator.py)（9/9 单元测试通过）。  
确定性验证：连续两次独立运行输出逐字节一致，SHA-256 均为 `b9b20740bfcaa623f2e606eccf9dd4a79ff023e5c24c47fdefa47c7083529968`（单次提取耗时 ~9.2 s）。

| 指标 | 实测数值 | 比例 / 说明 |
|---|---:|---|
| 结构体总数 | **19,662** | builder1 `19,535` + builder2 `127`；解析失败 `0`；BSS 空目录 `2,992` |
| 含基类继承的结构体 | **12,384** | 基类解析率 **100.0%**（`0` 未解析，最大继承深度 14，无环） |
| 带非零版本号结构体 | **5** | 仅 `rage__fwSettingsData`（v6）及 4 个匿名结构体（v1/v1/v2/v5）；v73/v74 为 RSC 资源版本号，不在 ParCodeGen 结构版本位中 |
| 结构体可读名（EXE 内嵌混淆名） | **15** | **0.0763%**（全部为 `settings.xml` 相关类，如 `rage__fwSettingsData`） |
| 结构体可读名（EXE `.rdata`/`.data` 字符串哈希碰撞补充） | **+3** | **0.0153%**（合计可读 18 / 19,662 = **0.0915%**） |
| 字段总数 | **79,222** | — |
| 字段类型与内存尺寸可解析数 | **79,222** | **100.0%**（`0` 处未知类型、`0` 处 `computed_size=None`） |
| 字段可读名（EXE 内嵌混淆名） | **158** | **0.1994%** |
| 字段可读名（EXE 字符串哈希碰撞补充） | **+991** | **1.2509%**（合计可读 1,149 / 79,222 = **1.4504%**） |
| 枚举表总数 / 枚举值总数 | **3,878 / 50,476** | 注册 `3,877` + 成员引用空枚举 `1`；含内嵌可读名枚举 `3` 个（24 个值），字符串碰撞补充 `406` 个值 |
| 未解析结构体 / 枚举 / 字段数 | **0 / 0 / 0** | `unresolved_reasons = {}` |

### 提取期发现的 EXE 反射元数据内部异常（12 处成员区间重叠）

对全部 19,662 个结构体展开继承链后做 `offset + computed_size` 自检，共发现 **12 处**成员区间重叠（归为两类）：

1. **C++ 合法 `union` 注册（6 处，3 个结构体）**：`0x5c748ce6`、`0x5e41bbbe`、`0xd9412362` 均在 `+0` 与 `+4` 处注册了两个 4B `STRING/ATNSHASHSTRING`，同时在 `+0` 处重叠注册了 8B `UINT64`（同一块 8 字节内存的拆分/合并视图）。
2. **上游 Rockstar ParCodeGen XML 缺漏 `size="8"` 缺陷（6 处，6 个结构体）**：`0x0f12ca2e`、`0x2d5cc7bc`、`0x35b83028`、`0x3855140d`、`0xb4896eb1`、`0xe6398dcf` 中，均有 `ENUM/sub=1`（声明为 32 位 4B）后仅隔 **1 字节** 即紧跟下一个成员（`BOOL`/`UCHAR`/`ENUM`）。其中 `0x35b83028`（`size=16`，静态数据 `0x0693bb68`）的成员 `0x0db20c91` 偏移 `13`、声明宽度 `4`（`13 + 4 = 17 > 16`），实查其引用的两个枚举 `0x3bf6bc75`（值 `[0..6, 255]`）与 `0xcb0b874c`（值 `[0, 1, 2]`）均为实际 1 字节 `uint8_t` 枚举。通用读写器写回这类结构体时不可盲目按 4B 覆盖，必须结合结构大小与相邻成员偏移防越界。

---

## 3. 三类真实数据交叉验证与往返测试结果

验证工具：[validate_samples.py](file:///<repo>-creator/tools/creator/validate_samples.py)（使用通用反射编解码器 [codec.py](file:///<repo>-creator/tools/creator/codec.py) 与只读 RPF9 读取器 [rpf9_reader.py](file:///<repo>-creator/tools/creator/rpf9_reader.py)，**解码字段全程不读取文件内嵌的 `LSCH`/`p28` schema，严格仅用 EXE `reflection_catalog.json` 驱动**）。  
机器可读总报告：[validation_summary.json](file:///<repo>-creator/build/runs/r_creator_p0/validation_summary.json)（经 `<gpu-queue>/queue.ps1` 排队执行，总耗时 310.35 s，累计校验 **32,920** 份文件）。

### 3.1 逐格式读写往返与布局一致性总表

| 数据源与格式 | 样本量（占全包比例） | `LSCH`/`p28` vs EXE 布局一致性 | 严格零初始化逐字节往返 | 保留填充逐字节往返 | 覆盖字节差异文件数 | 加权字节覆盖率 | 样本 JSON 证据 |
|---|---:|---|---:|---:|---:|---:|---|
| **v73 `CMapData`**（`levels.rpf` 29 子包：16 目标 + 步长 150 分层） | **26,035**（15.68% / 166,072） | 114/114 匹配；**0 缺失，0 尺寸/偏移/成员差异** | **26,035 / 26,035（100.0%）** | **26,035 / 26,035（100.0%）** | **0** | 93.185%（余 6.815% 全零对齐填充） | [sample_v73_cmapdata.json](file:///<repo>-creator/build/runs/r_creator_p0/sample_v73_cmapdata.json) |
| **v74 `CMapTypes`**（同上 29 子包） | **1,283**（20.34% / 6,308） | 84/84 匹配；**0 缺失，0 尺寸/偏移/成员差异** | **1,283 / 1,283（100.0%）** | **1,283 / 1,283（100.0%）** | **0** | 89.313%（余 10.687% 全零对齐填充） | [sample_v74_cmaptypes.json](file:///<repo>-creator/build/runs/r_creator_p0/sample_v74_cmaptypes.json) |
| **PSIN `script.rpf`**（根 `0xde396fe2`） | **1,012**（100.0% 穷举） | 4/4 匹配；**0 缺失，0 差异** | **1,012 / 1,012（100.0%）** | **1,012 / 1,012（100.0%）** | **0** | 92.198%（0 非零未覆盖） | [sample_psin_script.json](file:///<repo>-creator/build/runs/r_creator_p0/sample_psin_script.json) |
| **PSIN `story000_script.rpf`**（根 `0xf4fc446b`） | **2,309**（100.0% 穷举） | 55/55 匹配；0 缺失；1 处位域对齐差（`0x1a5c6829` `+0x64` vs `+0x68`） | **2,309 / 2,309（100.0%）** | **2,309 / 2,309（100.0%）** | **0** | 58.434%（余 41.566% 为空 SwissTable 槽与零填充） | [sample_psin_story.json](file:///<repo>-creator/build/runs/r_creator_p0/sample_psin_story.json) |
| **PSIN `data.rpf` 嵌套子包**（14 种根类型） | **1,906**（100.0% 穷举） | 1,214/1,214 匹配；0 缺失；1 处 `__BANK` 尺寸差（`0xa560bed1` 40B vs 16B） | **1,885 / 1,906（98.898%）** | **1,906 / 1,906（100.0%）** | **0** | 86.774%（21 份含 `__BANK` 调试串如 `"cam_..."`） | — |
| **PSIN `data.rpf` 顶层**（189 种 PSO2 根类型 + 56 旧版 PSO1） | **375**（100.0% 穷举：319 PSO2 + 56 PSO1） | 2,925/2,943 匹配；**18 缺失**；168 尺寸差；547 偏移差；241 盘上多余成员；20 EXE 多余成员 | **277 / 294（94.218%）**（另有 25 份因布局漂移越界异常） | **294 / 294（100.0%）**（占 319 份 PSO2 的 **92.16%**） | **0** | 71.129% | [sample_psin_data.json](file:///<repo>-creator/build/runs/r_creator_p0/sample_psin_data.json) |

### 3.2 与既有离线成果的跨源字段一致性核对

所有核对均以 `git show features/interiors:...` 只读读取参照表，并与纯 EXE 反射解码的 JSON 字段逐条比对：

| 参照来源 | 核对字段 | 命中 / 总数 | 差异数 |
|---|---|---:|---:|
| `INTERIORS.tsv`（v73 `CMapData` + `CMloInstanceDef`） | `archetype`、`name_hash`、`xyz`、`exterior_portals`、`map_flags`、`content_flags`、`stream_bounds`、`default_sets`（8 项全检） | **870 / 870** 放置（6,960 项字段） | **0** |
| `INTERIORS.tsv`（v73 `map_door_states`） | `CExtensionDefDoor` → `0x6bb2edb8`：`InitialLockedState` / `InitialFrozenState` / `InitialOpenRatio` | **1,457 / 1,457** | **0** |
| `INTERIORS_ENTRANCES.tsv`（v73 外门） | `door_guid`、`locked`、`frozen`、`ratio`、`hinge_xyz` | **1,572 / 1,572** | **0** |
| `INTERIORS.tsv`（v74 `CMapTypes` + `CMloArchetypeDef`） | `name_hash`、`rooms`、`room0=0xe69e4c84`、`portals`（4 项全检） | **262 / 262** 原型（1,048 项字段） | **0** |
| `INTERIORS.tsv`（v74 `inner_doors`） | 基础实体 + 默认实体集中的内部门 GUID 集合 | **65 / 65** | **0** |
| `INTERIORS.tsv`（`script.rpf:1/e514`） | 资源键 `d49d38cfad8cb4e6` 解码结果包含原型键 `00a7f6cf8aa0049e` | **1 / 1** | **0** |
| `INTERIORS_STORY.tsv`（`story000_script.rpf` 全量） | `psin_key`、根 `Name` 哈希（`0xacec22be`）、嵌套 `atBinaryMap` `dict_key` → `0x153359ed` `door_guid` | **117 / 117** | **0** |
| `INTERIORS.md`（`data.rpf/e620` 键 `35e90613ccdb62f1`） | 外层根 `0x8fb9ae81` 不在零售 EXE；内嵌 `0x519011b6` 在 EXE 中，用反射解码全部 371 ID + 21 预设，`startsLocked`（`0xbf01e4bb`）全为 `False` | **392 / 392** | **0** |

### 3.3 原地字段修改往返验证（Mutation Round-Trip）

在不改变块长度的前提下，直接修改解码出的 JSON 字段并回写为二进制，逐字节 diff 并重新解码验证：

- **v73 `CMapData`**（`levels.rpf:1874/e52` 门 `0xcfc71183a05acd0f`）：翻转 `InitialLockedState`（`True → False`）并改 `InitialOpenRatio`（`0.0 → 0.5`）→ 仅 `0x49eb`、`0x49f3` 共 **2 字节** 变化（IEEE-754 `0.0` 到 `0.5` 仅最高字节 `0x00→0x3f` 变化），重解码读回值完全吻合。
- **v74 `CMapTypes`**（`levels.rpf:600/e0` 原型 `0x8370dc9438055930`）：修改 `lodDist`（`0xbf74dfa7`：`30.0 → 42.25`）→ 仅 `0x2782a..0x2782b` 共 **2 字节** 变化，重解码读回值完全吻合。
- **PSIN `story000_script.rpf:2/e0`**（`0xf4fc446b`）：修改布尔字段 `0x68c71137` 与整数字段 `0x53149a19` → 负载区仅目标 **5 字节** 变化，尾部 `CHKS` 仅 4 字节哈希更新，独立 `chks_hash` 复算与重解码全部通过。

---

## 4. "这把钥匙开多大"：定量结论与缺口清单

### 4.1 结论摘要

**核心判断：这把钥匙对地图资产（v73/v74）和任务配置（3,321 份脚本 PSIN）完全成立，且 0 手写结构 schema 即可达成 100% 字节级往返；但对全游戏通用配置（`data.rpf`）与可读编辑体验，存在 4 项必须正视的结构性缺口。**

按本轮 32,920 份实测样本量化切分：

1. **只靠零售 EXE 反射表（零手写 per-type schema）即可自动无损读写的比例**：
   - **v73 `CMapData` + v74 `CMapTypes` + `script.rpf` PSIN + `story000_script.rpf` PSIN**：**30,639 / 30,639（100.0%）** 达成严格零初始化逐字节往返；覆盖字节差异为 **0**。
   - **`data.rpf` 嵌套 PSIN**：**1,906 / 1,906（100.0%）** 保留填充无损往返，**1,885 / 1,906（98.90%）** 严格零初始化往返。
   - **`data.rpf` 顶层 PSIN**：在 319 份 PSO2 文件中，**294 / 319（92.16%）** 保留填充无损往返、**277 / 319（86.83%）** 严格零初始化往返；计入 56 份旧版 PSO1 后，占顶层 375 份的 **78.40%**（保留填充）/ **73.87%**（严格零初始化）。
2. **必须手写（不属于反射表本身）的通用基础设施层**：
   以下均为**与具体业务类型无关**的一次性容器胶水，而非逐类手写 schema：
   - **归档与加密层**：RPF9 TOC、TFIT2-CBC 解密、zlib 分块解压/重压；
   - **RSC 双段内存寻址**：`0x5xxxxxxx`（System）与 `0x6xxxxxxx`（Graphics）段指针映射与块分配；
   - **容器外框与校验**：`0DRP` 80B 头、`PSIN` 块表与 16B 对齐、`LSCH`/`LENM`/`LSNS`/`LGID`/`LRSC` 节组织、尾部 `CHKS` 有符号 Jenkins OAA 重算；
   - **容器结构布局规则**：RAGE 9 `atString` SSO 标志位、`atArray sub=10` 指针尾置、`atBinaryMap` 24B、`atHashMap`/`atSwissMap` 16 路 SIMD control-byte 分组布局、`STRUCT sub=5` 非块外部哈希引用（`$ext_ref`）；
   - **变长/增删编辑时的块重排与重定位器**（本轮验证了等长原地改写；若往数组/Map 新增元素导致块膨胀，必须手写统一的块分配器、`prd_ref` 重定位及 `LSCH` 重建器）。

### 4.2 实测发现的 4 类元数据缺口与歧义

1. **符号名几乎被全量 strip（最大可用性缺口）**：
   - 零售 Xbox EXE 仅保留了 **15 / 19,662（0.0763%）** 结构体名与 **158 / 79,222（0.1994%）** 字段名（几乎全是 `settings.xml` 图形设置类），其余全部只剩 32 位大小写敏感 `joaat_cs` 哈希；
   - 即便对 EXE `.rdata`/`.data` 全量字符串做精确哈希反查，也仅把可读率提升至结构体 **0.0915%**、字段 **1.4504%**；
   - 这意味着**机器可以 100% 精准无损读写字段，但人类编辑者看到的是 `0x33290396: true` 而不是 `InitialLockedState: true`**。实用化编辑器必须配套外部词典（历史 RAGE 词表 + `LSNS` 字符串库分析 + 脚本/XML/字符串逆向沉淀）做名称标注层（不影响底层哈希键与二进制往返）。
2. **`data.rpf` 中零售 `__FINAL` EXE 与工具链 `__BANK` 构建的布局漂移（实测 25 + 21 + 13 份文件）**：
   - `v73/v74`（RSC 直映内存）要求盘上布局与零售 C++ `sizeof/offsetof` 100% 严丝合缝（实测 0 处偏差）；
   - 但 `data.rpf` 的 `PSIN_PSO2` 由 Rockstar 开发/工具链构建烘焙，加载时引擎走 `psoLoadObject` **按成员哈希从 `LSCH` 逐字段拷贝**，而非内存直映。因此 `data.rpf` 顶层出现 **168 个结构体尺寸不同、547 处成员偏移不同**（含工具链编译进 `#if __BANK` 调试字符串如 `"cam_..."` / `"sc_P..."`，以及 PSO 紧缩去掉 C++ 虚表或未反射运行时成员），直接导致纯 EXE 布局解码在 `data.rpf` 顶层触发 **25 / 319（7.84%）** 越界异常。
   - **工程解法清晰且通用**：通用编解码器对 `PSIN_PSO2` 应采取 **EXE 反射为主 + 文件内嵌 `LSCH` 布局对齐/回退**（同一份代码即同时消解这 25 份布局漂移文件以及 `data.rpf` 中 5 份缺席 EXE 的文件）。
3. **5 份 `data.rpf` 文件含零售 EXE 缺失的 18 个非合成结构体**：
   - 仅集中于 `e162`（9 个）、`e226`（1 个）、`e302`（3 个）、`e620`（4 个，含根 `0x8fb9ae81`）、`e630`（1 个），其中 17/18 在 125 MB EXE 中 0 字节出现（工具专用外包装或已裁切类型）。以 `e620` 为例，其内嵌业务体 `0x519011b6` 仍在 EXE 反射中，仅外层容器包装未注册到 `parManager`。
4. **旧版 PSO1 遗留格式（56 份 `data.rpf` 顶层文件）与平台版本说明**：
   - `data.rpf` 顶层有 **56 / 375（14.93%）** 文件仍采用旧版大端 `PMAP`/`PSCH`（PSO v1）格式，不含 `LRSC`，需单独的 PSO1 容器解析器（约 150 行）方可读写。
   - **Xbox 版 vs PC 版差异**：当前仅有原版 Xbox Series 零售二进制，不存在官方 PC EXE 可对照；在 64 位小端 `x86-64` 架构下，RAGE C++ 反射结构体与 0DRP/PSIN 数据布局本身与显卡架构无关（GPU 侧差异在 RSC Graphics 段几何/纹理格式，不在 ParCodeGen 反射层）。

---

## 5. 下一步路线实测建议与风险

基于本轮实测数据（不画大而空蓝图），在三条候选路线——(A) ParCodeGen 全量双向读写器、(B) L3 Native 签名库、(C) 几何 UV/材质解析——中的优先级判断如下：

1. **第 1 优先：补齐 ParCodeGen 通用双向读写器的两块短板（预期工作量最小、杠杆最大）**
   - **依据**：本轮已证实 ParCodeGen 反射表直接打通了地图放置（v73）、原型与室内（v74）、3,321 份脚本任务配置及 >92% 的 `data.rpf` 全局参数；只需要再补两件通用离线模块即可把"数据层自由创作"彻底闭环：
     1. **块分配器 + `prd_ref` 重定位 + `LSCH` 重建器**（支持向数组/Map 增删元素、改长字符串、新增实体放置，而不仅限于等长原地改写），并加入 **`LSCH` 布局对齐回退**（一次解决 `data.rpf` 25 份 `__BANK` 布局漂移 + 5 份缺席结构体）；
     2. **只读符号名词典层**（合并 RAGE 已知词表 + `INTERIORS` 已验证字段名 + 离线批量哈希匹配 `LSNS`/XML/脚本字符串，把高频结构如 `CMapData`/`CMapTypes`/`CMlo*`/`CExtensionDefDoor`/载具/光照的字段可读率拉高到可人工编辑的程度）。
   - **风险**：改长度后的 `0DRP`/`PSIN` 块重排、RSC System/Graphics 段页表与 RPF9 重打包，**必须到后续阶段经游戏实机加载验证**（目前只能离线校验格式自洽，不能证明引擎运行时不触发隐式对齐/容量上限断言）。
2. **第 2 优先：几何顶点/UV/法线/材质解析（查看模型 & 替换模型的前提）**
   - **依据**：现有 `tools/rpf9_cooker/src/cook_geom.rs` 仅解包了 BLAS 所需的位置（`pos_fmt=16/6`）与 meshlet 三角索引（`idx_fmt=53`），不含完整顶点声明（UV/法线/切线/蒙皮权重）与 `grmShaderGroup` 材质参数映射。若下一阶段目标是"查看并替换 3D 模型"，这部分必须独立攻克，ParCodeGen 反射表帮不上忙（几何/着色器块不是 ParCodeGen 序列化）。
   - **风险**：Xbox Series 压缩顶点格式种类多，需要针对静态建筑、载具、带骨骼角色分别做格式清点。
3. **第 3 优先：L3 Native 签名与脚本反编译（新任务/新玩法的前提）**
   - **依据**：`gta6-pc-re` 知识库目前处于 L0/L1（298,742 函数、调用图、虚表/RTTI），而 3,321 份 PSIN 任务配置已经通过本轮反射表可直接读改；仅靠改 PSIN 数据就能调整大量既有任务参数/门/触发器，不必等完整 L3 NativeDB 才开工。L3 Native 签名工作量大（数千个 native 处理器），适合在数据层读写闭环后与 `gta6-pc-re` 支线并行推进。

---

## 6. 本轮明确不能证明的部分

为保持严格口径，以下结论**不能**从本轮离线验证中推出：

1. **未证明运行时加载兼容性**：本轮严格纯离线、未启动游戏/WARP/真卡，因此**尚未证明**经本工具原地改写后的 v73/v74/PSIN 重新打包进 RPF9 后，游戏引擎运行时是否无报错加载并呈现预期效果（例如是否存在未在 `0DRP`/`PSIN` 内部的外部索引校验、缓存签名或运行时不变量检查）。
2. **未证明变长编辑（增删数组元素/新增实体）的二进制正确性**：本轮实测的 3 组修改往返均为**等长原地字段修改**；改变块长度所需的块分配、指针重定位与 `LSCH`/RSC 页表重建尚未实现，因此当前不能证明增删对象后的重编码正确。
3. **未对 `levels.rpf` 全部 166,072 份 v73 与 6,308 份 v74 做 100% 穷举**：本轮测试了 29 个嵌套子包（16 个高密度 MLO 目标子包 + 步长 150 全范围分层抽样），覆盖 **26,035 份 v73（15.68%）** 与 **1,283 份 v74（20.34%）**；不能排除未抽到的其余子包中存在极少数未见结构体或非零填充个例（但 `script.rpf` 1,012、`story000_script.rpf` 2,309、`data.rpf` 2,281 均为 **100% 穷举**）。
4. **未覆盖 56 份旧版 PSO1（`PMAP`/`PSCH`）文件的读写**：仅完成识别分类，未实现旧版大端 PSO1 解码与往返编码。
5. **未对比官方 PC 版 EXE**：当前仅有原版 Xbox Series EXE（v1.0.2.1），无法直接验证未来官方 PC 发行版是否会调整 ParCodeGen 结构体字段或偏移。
6. **高价值业务字段的语义命名仍不完整**：尽管结构与字节偏移 100% 明确，但 99.8% 以上的字段哈希尚未还原为人类可读英文名；仅能对已通过跨源对照或字符串碰撞命中的字段确认语义。
