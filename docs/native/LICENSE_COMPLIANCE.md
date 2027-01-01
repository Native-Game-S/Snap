# GPL-3.0 开源合规与第三方分发运维文档（`LICENSE_COMPLIANCE.md`）

本文档与仓库根级 `LICENSE` 及 `THIRD_PARTY_NOTICES.txt`（公开仓及 PortWatch G0 认证现行有效口径）保持严格一致，记录 Snap 开源产物许可划分、独立 GPL-3.0 着色器编译器隔离边界、第三方可再分发组件边界（含 AMD FidelityFX SDK / NVIDIA Streamline / Intel XeSS / 微软 D3D12 Agility SDK）以及对应源码发布流程。

---

## 1. 组件许可清单与边界声明

| 组件 | 许可证 | 衍生/上游来源 | 边界与分发说明 |
|---|---|---|---|
| `assets/snap_native.dll`、`assets/snap_platform.dll`、`tools/{pe_relinker,rpf9_cooker,bink_cooker,pso_prewarm,shader_src_compiler,adapter_probe}.exe`、`tools/xm_c.dll` | **GNU GPL v3.0** | Snap 开源主干仓（含宽松许可第三方 Rust crate / MIT 上游组件，详见 `THIRD_PARTY_NOTICES.txt`） | 遵循仓库根级 `LICENSE`（GPL-3.0）完整开源；严禁将闭源/专有厂商模型权重或非 MIT 专有二进制静态链接或提交入源码树（例如 `nvngx_dlssd.dll` 严禁入仓） |
| `tools/shader_compiler.exe`（`tools/shader_compiler/src/main.rs` + `tools/shader_compiler/gfx10_dxil/`） | **GNU GPL v3.0** | `VIctory` / `larp`（`crates/victory-shader`, GPL-3.0） | 仍保持作为**独立外部 CLI 子进程**在离线安装/准备阶段执行（输入只读 `.rpf`/`.exe`，输出标准 `shaders.*.dxil.pak`），保留独立 `tools/shader_compiler/LICENSE` 与 `NOTICE` 及 GPLv3 §5(a) 修改说明 |
| `SnapLauncher.exe`（`tools/installer/` WPF 启动器） | **MIT License** | Snap 自研（.NET Framework 4.8 WPF） | 按 `THIRD_PARTY_NOTICES.txt` 保持 MIT 许可；负责安装编排与可选闭源厂商组件（如 Phase 2 的 `nvngx_dlssd.dll`）的按需 SHA-256 校验下载 |
| `redist/ffx/amd_fidelityfx_{loader,upscaler,framegeneration,denoiser}_dx12.dll` | **MIT License** | AMD FidelityFX SDK v2.4.0（官方签名二进制） | 随包内置；默认关闭态按需懒加载（关闭光线再生时不加载 `amd_fidelityfx_denoiser_dx12.dll`） |
| `redist/streamline/sl.{interposer,common,dlss,dlss_d,pcl,reflex}.dll` | **MIT License** | NVIDIA Streamline SDK v2.14.16（官方签名框架/插件） | 随包内置（`sl.reflex.dll` 另附 NVIDIA Reflex SDK 条款）；关闭光线重建时不加载 `sl.dlss_d.dll` |
| `nvngx_dlssd.dll`（NVIDIA DLSS Ray Reconstruction 专有模型库） | **NVIDIA RTX SDK 专有许可** | NVIDIA Streamline / DLSS-D 官方发行包 | **严禁提交进开源仓**；改由 MIT 许可的 `SnapLauncher.exe` 作为可选组件按需下载并执行 SHA-256 + `WinVerifyTrust` 双重校验后安装 |
| `tools/dxil.dll`、`tools/dxcompiler.dll`、`d3d12/D3D12Core.dll` | **Microsoft DirectX / Windows SDK 可再分发许可** | Microsoft Windows SDK & Direct3D 12 Agility SDK 1.621.0 | 原样未修改随包分发，附带 `d3d12/LICENSE.txt` |

全部 Rust 第三方 crate 依赖均仅使用宽松许可（MIT / Apache-2.0 / BSD / Zlib / ISC / Unicode-3.0 / CC0-1.0 / BSL-1.0），无未审计的 copyleft 外部 crate 混入（详见 [LICENSE_AUDIT.md](./LICENSE_AUDIT.md) 与 [AGILITY_SDK.md](./AGILITY_SDK.md)）。

---

## 2. 仓库与分发包中的许可文件位置

### 2.1 源码仓库内

- `tools/shader_compiler/LICENSE` — 官方 FSF GNU General Public License v3.0 完整正文（35,823 字节，逐字未改）。
- `tools/shader_compiler/NOTICE` — GPL-3.0 归属声明、上游 `VIctory`/`larp` 致谢、GPLv3 §5(a) 显著修改摘要、进程隔离边界与 §6 对应源码获取说明。
- `tools/shader_compiler/README.md` — 独立构建与单测说明（`cargo build --release --locked -p shader_compiler`）。
- `tools/rpf9_cooker/THIRD_PARTY_NOTICES.txt` — `rpf9_cooker.exe` 使用的宽松许可上游声明（AMD Mesa `addrlib` MIT、`bcpack-rs` MIT/Apache-2.0、Microsoft `silicon-rans` MIT、`gta6x` MIT、`bcdec` MIT/Unlicense）。
- `redist/d3d12/LICENSE.txt` — Microsoft Direct3D 12 Agility SDK（`Microsoft.Direct3D.D3D12 1.621.0`）官方再分发许可正文（`MICROSOFT SOFTWARE LICENSE TERMS — MICROSOFT DIRECTX`，适用于 `d3d12/D3D12Core.dll`）。
- `THIRD_PARTY_NOTICES.txt` — 仓库根级总第三方声明（涵盖 PART A 独立 GPL 工具指向、PART B Microsoft 可再分发组件 `dxil.dll` 与 Agility SDK `d3d12/D3D12Core.dll` 声明、PART C 全部 MIT/Apache-2.0/Unlicense 完整条款）。

### 2.2 分发包 `snap-<rev>.zip` 内（由 `scripts/package_playtest.ps1` 自动打包）

全部许可/致谢文本均按白名单放置在受控子目录（`tools/` 与 `d3d12/`）：

- `tools/THIRD_PARTY_NOTICES.txt`
- `tools/shader_compiler_LICENSE_GPLv3.txt`
- `tools/shader_compiler_NOTICE.txt`
- `d3d12/LICENSE.txt`

打包脚本对上述全部文件执行零本机路径/用户名扫描及确定性时间戳归一化。

---

## 3. `tools/shader_compiler/src/main.rs` 处置决策

**采用方案 1（直接纳入 GPL-3.0 随 `tools/shader_compiler` 一并开源）**，理由如下：

1. **法律与边界清晰**：`main.rs` 直接 `use gfx10_dxil::emit::*` 静态链接 GPL-3.0 库，按 GPL-3.0 §5 必须作为同一衍生作品整体随 `shader_compiler.exe` 提供对应源码。
2. **零游戏受版权资产数据**：经审计，`main.rs` 仅含常规 CLI 参数解析、RPF/PE 容器读取偏移及若干通用着色器键名/折叠规则常量，不含任何游戏资产、密钥表或闭源运行库核心实现；与 `larp`/`victory-fork` 的文本重叠率仅为 `4.81%`（全为通用 Rust 样板）。
3. **零格式与回归风险**：保留原 `G6DX` 打包路径，不引入冗余中间容器格式，保证已生成的 `assets/shaders.*.dxil.pak` 与 `assets/shaders*.rpf` 100% 字节兼容。

---

## 4. 未使用模块清理

- 已彻底删除 `tools/shader_compiler/gfx10_dxil/src/spirv/`（原未使用的 Vulkan SPIR-V 后端，减少约 6,024 行 GPL 代码）及对应的 `vulkan_tests` Cargo feature 和死代码挂钩（`emit_ir_from_parts_for_spirv` / `translate_ir_for_spirv` / `SPIRV_MODE` / `optimise_for_spirv`）。
- 删除前后在 10 个真实 Xbox 着色器上验证 `shader_compiler.exe` 输出 `G6DX` 文件 **SHA-256 100% 字节一致**（`3FE6FFD610F60B6F3FAADFAA7100AC86A56D72164B7D637A64DE18280729FA34`，`167,788 B`）。

---

## 5. 对应源码发布与版本对应流程（GPL-3.0 §6）

每次对外分发包含 `tools/shader_compiler.exe` 的二进制更新包（`Native-Test-<rev>.zip`）时，必须同步执行以下检查表：

1. **提取独立源码包**：以当前发布 commit `<rev>`（与包内 `version.txt` 一致）导出 `tools/shader_compiler/`（含 `Cargo.toml`、`LICENSE`、`NOTICE`、`README.md`、`src/`、`gfx10_dxil/` 及独立构建所需最小 `Cargo.lock`）。
2. **确认脱敏**：检查导出的源码树不含本机路径、用户名、私有更新源地址、SSH 凭证及任何游戏资产文件。
3. **验证离线/锁定可重建**：在干净目录确认 `cargo build --release --locked -p shader_compiler` 能够从对应源码树独立编译出可用的 `shader_compiler.exe`。
4. **版本号与 Tag 对应**：在公开的 `shader_compiler` GPL-3.0 源码仓库（或随二进制同渠道提供的源码压缩包 `shader_compiler-src-<rev>.zip`）打上与 `version.txt` 一致的标签 `shader-compiler-<rev>`，记录发布日期、`shader_compiler.exe` SHA-256 及对应源码压缩包 SHA-256。
5. **保留历史版本**：所有已对外分发过的历史 `<rev>` 对应的 `shader_compiler` 源码归档须持续保持可获取状态，不得删除已发布 tag。
