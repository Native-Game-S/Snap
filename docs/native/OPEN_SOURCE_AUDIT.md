# doomsday 核心源码开源前审计报告（`OPEN_SOURCE_AUDIT.md`）

> **审计基线**：私仓 `master`（回滚 tag `pre-opensource = 18898c9`，对应已发布版本 `doomsday 0.0.17a` / `v0.0.17a` / `seq=910`）
> **暂存产物**：本地单提交洁净快照仓库 `gta6-pc-opensource-staging`（零远端、未推送，停等审核放行）
> **目标许可证**：核心运行库、离线工具链、文档与脚本采用 **GNU GPL v3.0**（根目录 `COPYING` 全文 + `LICENSE` 边界总览 + `Cargo.toml` `license = "GPL-3.0-or-later"`）；启动器 UI 壳（`tools/installer/`）保留 **MIT License**；离线着色器编译器（`tools/shader_compiler/`）保持 **GNU GPL v3.0**；第三方宽松组件与微软可再分发组件见 `THIRD_PARTY_NOTICES.txt`。

---

## 1. 为什么采用「洁净单提交快照」而非直接推送私有仓历史

在审计私有仓全部历史提交后，确认旧历史包含四类不可公开发布的内容：
1. **个人开发机用户名与本机路径**（历史 13 个提交含个人用户目录路径）；
2. **私有国内更新镜像服务器运维信息**（历史 4 个提交含私服公网 IP、34 个提交含私有更新源域名与部署目录）；
3. **早期未清理前的过渡记录**（包括早期已删除的历史文件、私有测试反馈路径与 `redist/` 微软二进制提交记录）。

因此**严禁直接推送私有仓 git 历史**；本轮在不改写私有仓 `master` 历史、不触碰公开仓 `main` 与任何远端的前提下，通过可重放脚本导出**洁净单提交快照**至本地暂存目录，供审核通过后合并/发布。

---

## 2. 公开清单 vs 排除清单（按目录逐项核定）

### 2.1 公开纳入清单（共 387 个文件，`~21.1 MiB`）

| 目录 / 文件 | 纳入数量 | 许可证 | 公开理由与脱敏处理 |
|---|---:|---|---|
| **根目录文件**（`COPYING`, `LICENSE`, `README.md`, `README.en.md`, `THIRD_PARTY_NOTICES.txt`, `Cargo.toml`, `Cargo.lock`, `VERSION`, `.gitignore`, `AGENTS.md`, `Play_GTA6.bat`, `Record_Drive_GTA6.bat`） | 12 | GPL-3.0（边界见 `LICENSE`） | 项目总览、完整 workspace 构建与依赖锁定、`Build from source` 步骤、零桥约束规则；移除 `AGENTS.md` 与 `Record_Drive_GTA6.bat` 中的开发机绝对路径。 |
| `config/gta6_settings.ini` | 1 | GPL-3.0 | 152 B 文本配置模板，零游戏资产、零个人路径。 |
| `runtime/`（`minidump.rs` + `runtime/native/` 56 文件 + `runtime/platform/` 18 文件） | 75 | GPL-3.0 | 全部 133,832 行原生 D3D12 图形后端与 Windows 平台服务源码，直接接受社区独立审查“零桥真原生”。仅将 `pc_xma2.rs` `#[cfg(test)]` 单测辅助中的个人开发路径改为环境变量 `GTA6_XMA2_TEST_SAMPLE_DIR`（零运行期变更、零行号偏移）。 |
| `tools/pe_relinker/` | 18 | GPL-3.0 | 构建期 PE 重链接器与 1,424 条可重放补丁定义，源码零个人路径。 |
| `tools/rpf9_cooker/` | 29 | GPL-3.0 | 离线资产/纹理/图标/签名烘焙工具；将 `cook_input_icons.rs` 单测本机路径改为环境变量 `GTA6_TEST_DATA_RPF`。 |
| `tools/bink_cooker/` | 4 | GPL-3.0 | 跨厂商 D3D12 硬件视频离线编码器与 `xm_c.dll`，源码干净。 |
| `tools/shader_compiler/` | 52 | GPL-3.0 | 既有 GPL-3.0 离线 GFX10.3 → SM 6.6 DXIL 编译器（含 `LICENSE`/`NOTICE`，与现网 `shader-compiler-c3f61d5` 源码一致）。 |
| `tools/pso_prewarm/` | 7 | GPL-3.0 | PSO 预热与校验工具 + 纯生成的 `gfx_pso_manifest.tsv.gz`（4.48 MiB 哈希/渲染状态元数据，零游戏资产/DXIL/代码）；将 `src/main.rs` 单测与 `scan_pso_crashes.ps1` 中的开发机路径改为环境变量/相对路径。 |
| `tools/arch_guard/` | 6 | GPL-3.0 | 零桥架构守卫（`bridge_guard.py` 已补齐对 `target/release/*.dll` 的回退定位，公开仓克隆编译后可直接跑 `--report --check-inventory` 返回 `EXIT 0`）。 |
| `tools/gpu_healthcheck/`、`tools/r209_audit/`、`tools/user_mark/`、`tools/routes/`、`tools/creator/` | 26 | GPL-3.0 | 显卡体检、纹理布局审计、F9 标记汇总、测试路线与反射提取工具；移除注释/示例中的开发机绝对路径。 |
| `tools/bench/`、`tools/frame_census/` | 57 | GPL-3.0 | 性能回归与帧率无关性验证脚本；全部硬编码开发机路径与参考截图个人路径改写为相对仓库根 `Path(__file__).resolve().parents[2]` 或环境变量。 |
| `tools/installer/` | 6 | **MIT** | 沿用现网公开仓已脱敏的 MIT 版 WPF 单文件启动器与独立回归测试（默认更新源严格指向 GitHub Releases）。 |
| `scripts/`（含 `scripts/portable/` 8 文件） | 14 | GPL-3.0 | 本地游玩、打包、构建与便携使用教程；移除开发机路径并将 `使用教程.txt` 默认更新源指向 GitHub Releases。 |
| `docs/`（`ABI_BOUNDARY.md` + `docs/native/` 79 份架构/桥清单/专项文档） | 80 | GPL-3.0 | “零桥真原生”核心技术证据（含 `BRIDGE_INVENTORY.md`、`bridge_inventory_items.md`、`OPEN_ISSUES.md`、`PROGRESS.md`、`KBM_IMPL.md`、`OPEN_SOURCE_AUDIT.md` 等）；已重写 5 个文档中共 9 处超过 10 行的原版反汇编摘录为「RVA 地址 + 语义摘要」，并全量脱敏个人路径与私服信息。 |

### 2.2 排除清单（不公开，说明理由）

| 排除路径 | 类型 / 数量 | 排除理由 |
|---|---:|---|
| `assets/`（全部未跟踪烘焙产物 + 8 个已跟踪元数据文件：`MicrosoftGame.Config`、`appxmanifest.xml`、`layout_*.xml`、`resources.pri`、`Update.alignmentchunk`、`pc_rpf9_signatures.tsv`、`pc_rt_geom_signatures.tsv`、`shader_failures.tsv`） | 8 跟踪 + 全部烘焙目录 | 包含原版 Xbox 应用清单/配置与本地转译签名产物；严格遵守零版权游戏文件/资产原则，**一律不公开**。 |
| `build/`、`target/` | 全部未跟踪目录 | 编译中间产物、存档、日志、PSO 缓存、崩溃转储与压测截图，均不公开。 |
| `redist/`（`redist/d3d12/D3D12Core.dll` 4.95 MiB、`LICENSE.txt`） | 2 跟踪文件 | 微软官方 D3D12 Agility SDK 1.621.0 可再分发二进制（按 `THIRD_PARTY_NOTICES.txt` Part B 仅随二进制 Release 包原样再分发，不作为二进制大文件提交进源码仓库；`README` 已注明 NuGet 获取方式）。 |
| `.agents/hooks.json` | 1 跟踪文件 | 本地代理工作流钩子配置，与开源构建无关。 |
| `scripts/publish_update.ps1`、`scripts/boot_test.ps1`、`scripts/cook_remaining_and_build.ps1` | 3 跟踪脚本 | 分别包含私有更新镜像服务器运维脚本（私服 IP/SSH 部署）、个人测试录制路径与个人原盘路径。 |
| `docs/native/FEEDBACK_002_NV_4070S_ANALYSIS.md`、`FEEDBACK_4070_62124_ANALYSIS.md`、`FEEDBACK_A248757_ANALYSIS.md` | 3 跟踪文档 | 玩家私发反馈包排查笔记（含玩家本机硬件/路径与反馈归档文件名），基于隐私原则不公开。 |
| `docs/native/RELEASE_NAMING.md`、`docs/native/LAUNCHER_AUTOUPDATE.md`、`docs/native/LICENSE_AUDIT.md` | 3 跟踪文档 | 记录私有国内镜像服务器部署布局、运维目录与已废弃的早期闭源审计口径（现由本文档与 `LICENSE_COMPLIANCE.md` 取代）。 |
| `docs/native/archive/`（18 份历史日志归档） | 18 跟踪文档 | 约 1.4 MiB 内部按日流水归档，内含大量早期私服运维细节、旧名迁移流水与开发机路径；核心架构结论已沉淀至 `PROGRESS.md` 与各专题设计文档。 |

---

## 3. 原版代码大段摘录（`>10` 行反汇编/伪代码）处置清单

全量扫描公开 `docs/` 中所有超过 10 行的代码块，定位并处置如下（**处置后剩余原版 Xbox 反汇编/伪代码大段摘录 = 0**）：

| 文档 | 原代码块位置与行数 | 处置结果 |
|---|---|---|
| `docs/native/PC_INPUT.md` | L9–L25（15 行）、L76–L93（16 行） | **已改写**为 RVA 地址 + 语义摘要（保留全部关键偏移与设计说明）。 |
| `docs/native/RT_BUDGET_GATE_PLAN.md` | L144–L167（22 行）、L173–L210（36 行）、L231–L246（14 行）、L283–L296（12 行） | **已改写**为闸门 1/2/4 与 `0x0078AFA0` 的 RVA 地址 + 语义摘要（注：同文件 L437–L507 为本项目的自研 Rust 设计示例，保留）。 |
| `docs/native/RT_FAIL_ATTRIBUTION.md` | L31–L62（30 行含机器码字节） | **已改写**为 `0x04EE28E0` 两条闸门的 RVA 地址 + 语义摘要。 |
| `docs/native/RT_NEED_CACHE.md` | L61–L73（11 行） | **已改写**为 `0x000752E1..0x00075343` 的地址 + 语义摘要。 |
| `docs/native/TEST_HARNESS.md` | L33–L54（20 行） | **已改写**为主循环 `0x00812676..0x008126c6` 调用序摘要。 |
| `docs/native/RDNA2_PBQP_FIX_20261225.md` | L45–L58（12 行 `llvm` 块） | **保留（非原版代码）**：系本项目自研 GPL-3.0 `gfx10_dxil` 编译器输出的 LLVM/DXIL IR 诊断片段，不含原版 Xbox 机器码或反汇编。 |

---

## 4. 脱敏扫描结果摘要（原始全量输出另存本地审核证据文件）

对暂存树全部文件执行 17 类敏感规则扫描，结果如下（完整逐行日志见审核证据 `脱敏扫描_原始输出.txt`）：

| 扫描类别 | 命中数 | 逐项处置 / 复核结论 |
|---|---:|---|
| 令牌/凭证前缀、GitHub PAT/OAuth、`Bearer` 头、私钥头、带凭据远程 URL | **0** | 全部清零。 |
| 私服公网 IP、私有镜像域名、非官方原盘目录标签、服务器目录路径 | **0** | 全部排除或改写清零。 |
| 内部流程目录名、邮箱格式、`/home/<user>` | **0** | 全部清零。 |
| 开发机绝对路径（仓库/队列/参考盘符硬编码） | **0** | 全部改为相对路径或环境变量/占位符。 |
| 开发机用户名模式 | **1**（误报） | 仅 `runtime/native/src/pso_heavy_keys.rs:287` 中 64-bit RAGE PSO 十六进制哈希字面量 `0<dev-user>a3224a3d62a1`；**真实用户名命中 = 0**。 |
| `password` / `secret` / `api_key` 关键字 | **2**（误报） | 仅 FSF GNU GPL v3.0 协议标准正文第 340 行（`COPYING` 与 `tools/shader_compiler/LICENSE`）。 |
| `token` 关键字 | **59**（全技术术语） | 全为程序逻辑标识符（如构建步骤指纹 `step_token`、键鼠图标标记 `INPUTHC_*`、GFX10 词法 token），逐行核验 **0 凭证**。 |
| Windows 用户目录前缀 | **2**（良性） | ① `runtime/native/src/blackbox.rs:2257` 单测合成假路径 `Test`；② `scripts/package_playtest.ps1:191` 打包防泄密守卫规则数组；**真实个人路径 = 0**。 |
| `AppData` 关键字 | **38**（良性） | 均为程序通用 `%LocalAppData%\doomsday` 配置读写代码与文档说明。 |
| 私有网段 IP 正则 | **10**（误报） | 全为 Windows SDK 版本号 `10.0.26100.0`（`dxil.dll`/`dxc.exe`），**0 真实内网 IP**。 |
| 本机 `file://` URI | **1**（良性） | 仅 `tools/installer/tests/LauncherRegressionTests.cs:1866` 安全拦截负面单测 `file:///C:/evil`。 |
| 二进制/压缩扩展名（`git ls-files`） | **1**（良性） | 仅 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`（4.48 MiB，纯生成哈希/状态 TSV 清单；**0 个 `.exe`/`.dll`/`.rpf`/`.pak`/`.pdb`/`.lib`**）。 |

---

## 5. SPDX 与许可证边界说明

- **为什么未在 180+ 个 `.rs`/`.c` 文件头部逐一插行加 SPDX 注释**：`tools/arch_guard/bridge_guard.py --check-inventory` 严格校对 `docs/native/bridge_inventory_items.md` 中 `4B`（383 处原生导出）与 `5B`（1,424 处重链接补丁）的**精确源码行号**。若在文件头插行会引发 1,807 处行号大面积漂移并干扰审计可追溯性。
- **现行清晰声明方式**：根目录提供完整 GNU GPL v3.0 正文 `COPYING`、组件边界总览 `LICENSE`、`Cargo.toml` `[workspace.package]` 机器可读字段 `license = "GPL-3.0-or-later"`，以及中英文 `README.md`/`README.en.md` 顶部与许可章节显式声明，同时保留 `tools/installer/` 的 MIT 许可与 `tools/shader_compiler/` 原有 `LICENSE`/`NOTICE`。

---

## 6. 离线构建、单测、架构守卫与 Release 产物逐字节复现验证

在脱离私有仓的本地暂存树上执行全量离线验证（不联网、不依赖 `assets/` 游戏资产）：

1. **README 标准离线构建**：`cargo build --release --offline --locked --workspace` — **全 9 个 crate 全部通过**。
2. **核心单元测试（0 失败）**：
   - `cargo test --release --offline --locked -p gta6_native --lib`：**`118 passed; 0 failed`**
   - `cargo test --release --offline --locked -p gta6_platform --lib`：**`65 passed; 0 failed`**
   - `cargo test --release --offline --locked -p pe_relinker`：**`33 passed; 0 failed`**
   - `cargo test --release --offline --locked -p rpf9_cooker`：**`46 passed; 0 failed`**（`21 + 24 + 1`）
   - `cargo test --release --offline --locked -p bink_cooker`：**`8 passed; 0 failed`**
   - `cargo test --release --offline --locked -p shader_compiler`：**`0 failed`**
3. **架构守卫**：`python tools/arch_guard/bridge_guard.py --report --check-inventory` — **`EXIT 0`**（`runtime/ = 133,832` 行，`桥特征标记总数 = 5`，`虚拟盘符桥 = 0`，`Xbox 风格导出项 = 0`，`4B = 383`，`5B = 1,424`，`R2 剩余数 = 2`）。
4. **与已发布 `doomsday-0.0.17a.zip` 全部 9 个二进制产物可复现性比对**（使用与 `scripts/package_playtest.ps1` 相同的 `/Brepro` + `--remap-path-prefix` + `DEBUG=0` + `STRIP=symbols` 参数构建）：

| 产物 | 字节大小 | 与 `doomsday-0.0.17a.zip` 内建产物 SHA-256 比对 |
|---|---:|---|
| `doomsday_native.dll` | `5,484,032 B` | **完全一致（100% 逐字节吻合）** `A98580A5645C2562D6CE36535305C0A1C0640987C6101D34E7082BA5B024318F` |
| `doomsday_platform.dll` | `1,760,256 B` | **完全一致（100% 逐字节吻合）** `B9BBE02D894AD85D5AAB1D4A18B38016C0661509A7B3EBCE4BD65323CF9A683C` |
| `pe_relinker.exe` | `1,312,768 B` | **完全一致（100% 逐字节吻合）** `2E32C1F76E8B479DD7B9BD1E1E3F73DD03B0541AB71E702D8C4275465EABD6D8` |
| `rpf9_cooker.exe` | `3,054,592 B` | **完全一致（100% 逐字节吻合）** `0B561B8EA13528C9A1AD51BA18D044BFD07328C7626A4CD605493C7E73C986A5` |
| `bink_cooker.exe` | `1,561,600 B` | **完全一致（100% 逐字节吻合）** `60E9A89F940538C609773F7D4876E15939C2FAB0B00587CA0E53273FB044A1B4` |
| `shader_compiler.exe` | `4,244,992 B` | **完全一致（100% 逐字节吻合）** `B99D2D1BAD127F309B0C982699320797306DE50205E9FED0B381D56E6D61E702` |
| `pso_prewarm.exe` | `1,197,056 B` | **完全一致（100% 逐字节吻合）** `A805F7553ACF95E465F17E11F17AB37A6B8E2DAC6929E3F5A56035A4A34E055D` |
| `adapter_probe.exe` | `403,456 B` | **完全一致（100% 逐字节吻合）** `A5A0C1E730BC41074671D9A33655210043551A360850EE5D6E99682711FAE7F2` |
| `xm_c.dll` | `10,240 B` | **完全一致（100% 逐字节吻合）** `30E98D2C339F7F796ACD01FE46455D79499D77B942989B375B8BA06A404CE346` |

> 注：标准默认 `cargo build --release --locked --workspace` 因 `[profile.release]` 带 `debug = 1` 且含本地绝对路径，产物包含调试路径信息，SHA-256 与发布包剥离符号后的产物不同；按上述可复现参数构建则全部 **9/9 与 `0.0.17a` 线上分发包逐字节一致**。

---

## 7. 第 6 轮复审修正与放行前复扫结论

- **修正内容（在暂存树 `184784e` 之上追加提交，不改写历史）**：
  1. 修正主管第 5 轮审核指出的唯一阻断：`tools/frame_census/audit_r67_scripts_offline.py` 第 7–9 行 docstring 中的双反斜杠开发机绝对路径改为 `<assets-dir>/script.rpf`、`<assets-dir>/pack/story000/story000_script.rpf`、`<assets-dir>/gta6pc.exe`；
  2. 同步修正 `docs/native/PROGRESS.md` 第 17 行一处文字描述中的用户目录字面量为 `<user-profile-dir>`，并修复 5 份 `tools/frame_census/*.py` 因第 5 轮插入 `import os` 位于 `from __future__ import annotations` 之前导致的语法顺序问题（全树 `.py` `py_compile` 错误归零）；
- **第 6 轮全量 `git grep` 复扫（原始输出已追加至 `脱敏扫描_原始输出.txt`「第 6 轮复扫」一节）**：
  - 全部真敏感项（开发机盘符绝对路径、个人用户目录、个人用户名、令牌/凭证、私服 IP/域名、内部流程目录与非公开内部模块名）均为 **0 命中**；
  - 仅剩明确允许的良性/误报项：`pso_heavy_keys.rs:287` 64-bit 十六进制哈希字面量（误报）、`LauncherDirectionH.cs:2836` 模拟 UI 预览裸盘符文字（C# 转义裸盘符，非开发机路径，已在线上公开仓）、`<gpu-queue>` 占位符及 `doomsdy` 旧名兼容迁移代码/文档说明；
  - 复跑离线构建、核心单测、`bridge_guard.py --report --check-inventory`（`EXIT 0`）与 `/Brepro` **9/9 Release 二进制产物 SHA-256 逐字节吻合**，满足放行推送条件；
  - **公开仓放行推送与双平台匿名验证（均 PASS）**：
    - `source` 分支推送至 GitHub (`Native-Game-S/doomsday`) 与 GTA HUB (`doomsday-native/doomsday`)，HEAD 一致为 **`5b975363b350a3cb67c8941c759573be3c275e2c`**（`184784e -> a797827 -> 5b97536`，未改写历史、未推送私有仓历史）；
    - `main` 分支（`<local-workspace>/doomsday-public`）常规提交合入全部 387 个洁净源码与文档文件（`29881f7 -> e872e58250ed8ebf09fea46d92c0518ef2f66f8b`，完整保留既有提交历史与全部 28 个历史 tag 及 Release 不动），双推 GitHub 与 GTA HUB `ls-remote` 一致；
    - 匿名 clone 验证（`GIT_TERMINAL_PROMPT=0` + `-c credential.helper=`）：GitHub `source`（`5b97536`）0 禁止二进制、0 敏感命中、`cargo build --release --offline --locked --workspace` 成功、`gta6_platform --lib 65/65` + `gta6_native --lib 118/118` 全绿、`bridge_guard.py --report --check-inventory EXIT 0`（`4B 383 / 5B 1424`）；GTA HUB `source`（`5b97536`）与 `main`（`e872e58`, 387 文件）均 0 禁止二进制、0 敏感命中、`bridge_guard.py --init && --report EXIT 0`（`runtime/ 133,832` 行 / 桥标记 `5` / `R2=2`）。
