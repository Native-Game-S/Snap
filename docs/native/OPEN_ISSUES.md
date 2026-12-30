# 原生移植待解议题与架构边界跟踪（`OPEN_ISSUES.md`）

## 第 14 轮：[已修复 `b592293`] 镜头移动时碎窗细纹滞后，停稳后恢复

- **修复提交**：`b592293`（类别：离线着色器，2026-12-14 第 15 轮）。
- **根因**：透明速度解包着色器 `PS_AlphaVelocityDepthResolve_ab6941f7_Wrapped`（`efcf449c`）将 `#629`（`R32G32_FLOAT`）中打包的 `2×f16` 玻璃速度解包写入 `#442`（`R16G16_FLOAT`）。Xbox ISA `0060 v_cvt_f32_f16 v2, v0` + `0064 v_cvt_f32_f16_sdwa v3, v0 src0_sel:WORD_1` 经 `gfx10_dxil` `lower.rs::half_src` 翻译时在右移 16 位后多发了一条冗余 `%23 = and i32 (lshr i32 %16, 16), 65535` 再喂给 `dx.op.legacyF16ToF32`；RX 9070 XT 驱动编译导出到 `R16G16_FLOAT` 时误将该序列编成导出 `(hi16, 0x0000)` 而非 `(lo16, hi16)`（`r15_11_glass_diag` 实测 26,450/26,450 玻璃像素全错；`r15_12` / `r15_13` 14 变体 A/B 独立硬件验证仅去掉该冗余 `and` 即可恢复正确输出），导致玻璃像素水平速度完全丢失，TAA2 与运动模糊将裂纹钉在旧屏位并拉成条纹。
- **通用修复与验证**：在 `tools/shader_compiler/gfx10_dxil/src/emit/lower.rs`（`half_src`）与 `bitcode/opt.rs`（`simplify`）通用化简无操作 `and` 掩码与 `legacyF16ToF32` 无效低 16 位掩码（不按哈希分支、不按显卡厂商分支；`w64` 全包 19,510/25,899 着色器受益）；全量重建 `shaders.w64.dxil.pak` 与 `shaders.w32.dxil.pak`（均 25,899/25,899，`TranslateErr=0, ValidateErr=0`）并 `--fresh` 全量离线预热 83,611/83,611 PSO（`r15_14_pso64`，`failed=0`）；WARP 75s Debug+GBV 零错误。真卡同机位修前 3 次（`r14_14`、 `r15_09`、`r15_10`，运动中滞后 15～31 px、多峰残影）→ 修后 3 次干净验证（`r15_16_glass_fix2`、`r15_17_glass_fix3`、`r15_18_glass_fix4`，运动中相对同深度窗框/门板偏差 `≤ 1 px`、单锐峰、0 残影/条纹；对照图 [glass_pre_vs_post.png](../../build/runs/r15/glass_pre_vs_post.png)）。详见 PROGRESS 第 15 轮。

## 第 10 轮：回放偏离后背景持续大块错乱

`build/runs/r10/r10_24_drive/`，输入 60 秒时偏 2.73 米，之后偏离。约 94～119 秒的多个候选中，人物、车辆、HUD 可见，背景大面积变黑或呈几何碎片：[95.88 秒](../../build/runs/r10/r10_24_drive/tri_12064.png)、[108.25 秒](../../build/runs/r10/r10_24_drive/tri_12286.png)、[118.89 秒](../../build/runs/r10/r10_24_drive/tri_12668.png)。相邻帧同样异常，单独登记，不算单帧局部贴图闪烁，也不算正常运动误报。体检 0.03/0.02 ms、退出 0、无设备移除。与第 9 轮水景黑屏的关系未定。复查时从 #12022 前后的最终合成输入和场景深度开始。

## 第 9 轮：一次水景 3D 黑屏，原因未定

`build/runs/r9/r9_10_water/`：进入 3D 后约 120 ms/帧，四处传送均 `timeout=false`，但 [岸边](../../build/runs/r9/r9_10_water/captures/out_f07613_t26.7s.png)、[桥面](../../build/runs/r9/r9_10_water/captures/out_f07760_t44.9s.png)、浅水和深水的世界区域均黑，部分 HUD 正常。`gta6_native.log:589,698,727,751,771`。未出现缺 DXIL、现编、D3D12 错误、熔断或体检异常。相同包 #14 开分析器和 #15 原参数复核均未复现，不能据此判定问题已修复。若再出现，保留两份日志，比较首帧至最终色彩输出之间的渲染目标、曝光和 GPU 时间；目前无证据归因于某个着色器。

## 第 7 轮复核（下文第 6 轮交接状态为历史）

- `c402ff3` 五个图形调用点已在 EXE 直接提交绘制，但 `gta6_native_bind_graphics` 仍从 RAGE 根状态生成 PC 绑定，不能按 DLL 导出减少量推断描述符拷贝下降。`#26` 是新档开场，不与 `#11` 的市区场景直接比较。`#29` 菜单 `build/runs/r7/r7_29_menu1/gta6_native.log:871` 还记录了 1 个 Mesh 现编（1.4 ms）；未录键，未知与 `#25` 是否相同。
- 38 个 `hc_*` 的 72 个直接引用仅能证明部分失败传播，外加 2 个 `xgr_net_p_*` 固定离线错误。需定位服务启动和用户状态机，证实不构造联网客户端且 UI 走真实离线分支。原件的 88 项常量重判见 [逐条引用与现行入口](r7_constants.tsv)，余下 85 项仍按伪造结果处理。

- `e01e902` 恢复 OI-010、OI-018 对应候选改动；OI-009 的全屏深度写回、OI-011 的间接参数改写、OI-017 的 VA 反查与几何旁表仍未移除。R2-02/05 真实计数及删除边界见 [REMAINING_BRIDGE](REMAINING_BRIDGE.md)。
- [原 251 键及复验结果](r7_shaders.tsv) 来自 `build/r7_shader_audit.console.txt`、`build/r7_shader_usage.tsv`、`build/r7_shader_full2.console.txt`、`build/shader_failures.tsv`。`c545356` 通用静态采样器合流改动使 37 PS、3 MS 通过；剩 195 GS、10 PS 硬件 SGPR、5 CS TLAS 歧义、1 PS 不透明 lane mask。`8633ef3` 的 `build/r7_sources.tsv` 表明 211 个源 DXIL 段均缺 LLVM magic，不能直接作为 PC 位码。195 项为 `HwStage::Gs`，需补 geometry 输入/输出、流与拓扑及 PSO 阶段接入，不能拿 RectList 的 217 个生成 GS 顶替。`build/r7_bvh.console.txt` 中 5 项虽各有 `(1,24)`，BVH 输入追踪含回边仍为空；须查 MEMORY 访存链，不能凭唯一候选猜绑定。`GTA6_SHADER_TRACE_INPUTS=1` 仅在离线工具显式启用。
- 旧路径 `compile_native_pso → get_or_build → resolve_pso_view=0 → flush_bindings=false` 可跳过命令；`30079b7` 将查包缺键改为带 PSO、阶段和摘要的 panic，`c402ff3` 去掉绑定失败返回 false 的分支。`pso_create_stream_rage` 另有遇未知/截短子对象提前结束、`extract_dxbc_key` 无法提取时不附加的路径；须核实哪些是引擎固定结构内合法缺省项，不能据此声称全程无跳过。
- `tools/arch_guard/shader_usage.py` 逐键交叉检查：80835 个图形/网格 PSO，VS/PS/MS 唯一键 1165/8523/6685；与 251 项无交集。清单不含独立计算管线，也不能覆盖所有玩法或证明未引用。#04 全程新建 2 mesh，#05 新建 1 gfx 和 7 mesh。#09/10 虽在已部署主包上 100% 预热命中，#25 水景 `gta6_native.log:932` 仍首次记录 1 个 foreground mesh（3.6 ms），该次无 `gfx_pso_manifest.tsv`，汇总不能反推出完整状态。下次先用 `-RecordManifest` 在水景采集新组合，合入 Git 清单后用全量新主包重新 Fresh / Check，再查全程计数。

> 依据 [AGENTS.md](file:///<workspace>) §3：遇到无法简单单点替换或依赖深层离线编译器改造的部分，记入本文件并说明实测证据与备选方案，不退回遗留桥，先推进其余可原生化模块。

---

## OI-001：全部 59 个游戏 RT 着色器在 `image_bvh*` 之外直接用 `global_load_*` 解析 RDNA2 BVH4 内存

- **发现阶段**：Phase 0 前置静态审计（2026-12-06，直接解码 `shaders.rpf` 原始 GFX10 指令流与 `assets/shaders.dxil.pak`）。
- **静态实测证据**：
  - `assets/shaders.dxil.pak`（25,575 个着色器）中，使用 `t254`（`SLOT_MEMORY`）/ `u253`（`SLOT_FAULTS`）的共 **59 个**，全部为 RT 计算着色器（36 个 `image_bvh_intersect_ray` `0xe6` + 23 个 `image_bvh64_intersect_ray` `0xe7`）；其余 25,516 个非 RT 着色器使用数为 **0**。
  - **全部 59/59 个 RT 着色器均同时包含 `global_load_*` 指令（每着色器 6 ~ 460 条）**，并通过 `USER_VIEW_ADDRESS`（`0x101`/`0x102`，共 109 对）取出 RTAS 基址。
  - 典型样本 `GpuParticleCollision:CS_CollisionRaytraced_2776e795_Wrapped` 明确使用 `global_load_*` 直接读取 TLAS/BLAS 加速结构头以及 128 字节 RDNA2 BVH4 Instance 节点（kind 6：`+0` dwordx4、`+64` dwordx3、`+76..+108` dwords，对应 BLAS 指针、3×4 变换矩阵、instance mask/ID/flags）与命中后三角形元数据。
  - `shaders.rpf` 中另有 5 个当前未编入包的 RT 阴影着色器（`shadowmask:CS_TraceShadowRays_*`），同样含 `image_bvh*` + `global_load_*`。
- **架构影响**：
  - 原计划 B1（“仅将 `image_bvh64_intersect_ray` 降级为 `RayQuery`”）**前提不成立**——若只换求交指令而不重写外围遍历循环，着色器里的 `global_load_*` 仍会按 RDNA2 BVH4 二进制格式去读原生 DXR 的不透明加速结构，必然出错。
- **Phase 4.2 进展（2026-12-06）**：
  - 全二进制扫描 `game_scarlett_master.exe.bak` 确认全部 25 处光追加速结构调用均汇聚于 `XboxBvhBuilder.dll` 7 个 IAT 槽（`0x6793f78..0x6793fa8`），已由 `pe_relinker` 全部重定向至 `gta6_native.dll` 并实现于 `runtime/native/src/dxr.rs`（原 `runtime/gta6_win/src/pc_dxr.rs` 整文件删除，`gta6_win` 彻底剥离全部 D3D12/DXGI 依赖）。
  - `runtime/native/src/dxr.rs` 已接入真实原生 PC `ID3D12Device5::GetRaytracingAccelerationStructurePrebuildInfo`（WARP 与 RX 9070 均实测 DXR Tier 1.1），默认安全模式零缺页。
- **2026-12-08 光追关闭（用户决定）与 `SLOT_MEMORY` / `SLOT_FAULTS` 删除记录（`tag: pre-rt-off`）**：
  - **状态定性**：**光追关闭（用户决定）**（不算修复；作为拆桥期间的阶段决定，先通过游戏自身非光追路径关闭光追，从而删除 `t254`/`u253` 运行时地址翻译桥）。
  - **实现与保留边界**：
    1. 新增真实 PC 设置项 `raytracing = off | on`（[config/gta6_settings.ini](file:///<workspace>) + `GTA6_RAYTRACING` 覆盖，默认 `off`；设为 `on` 而原生光追未实现时在日志输出 `"原生光追未实现，保持关闭"` 并保持关闭）；
    2. 通过 RAGE 自身的 `CSettings` 非光追画质项（`rt_directional_shadows=0`、`rt_local_shadows=0`、`rt_lod_light_shadows=0`、`rt_dynamic_shadows=0`、`bvh_quality=0`、`water_reflection_ssr=1`）配合 4 个 BVH/TLAS 根入口构建期门控（`0x00cc572c`、`0x00cc576f`、`0x0093cd9c`、`0x0022c941`），让全引擎 46 处 `CBvhSceneManager::HasValidTLAS`（`0x04fd8550`）自然走内置非光追回退路径（CSM 级联阴影、局部光源阴影贴图、ScreenProbes/DeferredGather/PPR 非 BVH Fallback 着色器与 SSR），59 个光追着色器派发次数为 `0`、建加速结构调用次数为 `0`；
    3. 已从 [mem_support.rs](file:///<workspace>) 删除 `t254`/`u253` 页目录与缺页映射器，并从 [descriptors.rs](file:///<workspace>) 删除 `MEMORY_COPY_SLOTS = 4,096` 预留槽位（`SLOT_MEMORY` 桥标记 `12 -> 0`）；同时完整保留 [dxr.rs](file:///<workspace>)、`pe_relinker` 中 `XboxBvhBuilder` 7 个 IAT 槽重定向及 `shaders.dxil.pak` 中的 59 个光追着色器；
    4. 已取证的 59 个光追着色器遍历模式、BVH 字段读取清单与 27 处加速结构构建位点已完整归档至 [docs/native/RT_NATIVE.md](file:///<workspace>)（旧 `t254` 实现可从 `git tag pre-rt-off` 找回）。

---

## OI-002：`STRIDES_BUF (t255)` 被 6,857 个 SM 6.6 动态描述符堆着色器使用

- **发现阶段**：Phase 0 前置静态审计（2026-12-06，扫描 `assets/shaders.dxil.pak` 与 `tools/shader_compiler/gfx10_dxil/src/emit/lower.rs`）。
- **静态实测证据**：
  - `assets/shaders.dxil.pak` 中共 **6,857 / 25,575** 个着色器（`VS=872, PS=9, CS=1321, MS=4655`）因 `Lower::slot_stride()`（`lower.rs:6865-6907`）发射了 `t255, space 1` 读取。
  - 触发原因：当 RAGE 着色器通过动态索引访问 `ResourceDescriptorHeap[dyn_idx]` 且 `gfx10_dxil` 无法在编译期确定该槽是 `T#`、特定步长的 `V#`（StructuredBuffer/RawBuffer）还是 `CBV` 时，编译器将全部 StructuredBuffer 降为 RAW `R32_TYPELESS`，运行时从 8 MiB `t255` 查 4 字节 stride 做 `index * stride` 及 `stride == u32::MAX`（CBV）判别。
- **Phase 2 深度源码审计结论（2026-12-06，`lower.rs:5862-5906` & `6878-6920`）**：
  - RDNA2 硬件中 `V#` 缓冲描述符在指令层不区分 `CBV` 与 `SRV`（`s_buffer_load_dword` / `buffer_load_dword` 从 128 位 `V#` 内嵌步长直接取数），而 RAGE 的 `BatchCullMeshlets` 等着色器在运行时从 `ResourceDescriptorHeap[dyn_idx]` 以动态索引取 `V#`，DXBC 容器内无 `used-resource` 条目（`kind == None`），同一指令路径可能命中的槽位在运行期可能是 `StructuredBuffer`（任意步长）、`CBV` 或空/纹理槽（未执行 lane）。
  - **P1 全量精准分类实测（2026-12-07，`shader_compiler --audit-strides`，扫描全部 25,899 个着色器，25,646 个通过离线翻译，`task-4942`）**：
    - `total_t255 = 6,910`（占 26.9%），但其中 **`6,700` 个（97.0%）从不执行 `element * stride` 乘法**：
      - `4,523` 个（`mask=0x8`）仅含 Typed Buffer（`v_typed=1`，既不做 stride 乘法也不读 CBV，仅因 `lower.rs:10934` 对 `used==None` 统一加了 `stride != 0` 保护）；
      - `2,177` 个（`mask=0x1..0x3, 0x9..0xb`）仅做 `s_buf`/`v_raw`/`v_typed` 判别（CBV vs RawBuffer vs 0 槽保护），若将描述符堆内全部 CBV 统一创建为 Raw Buffer SRV（与 RDNA2 硬件 `V#` 一致）并在 `gfx10_dxil` 以 `rawBufferLoad` 读取堆内 CBV，即可消除 CBV/SRV 歧义。
    - **仅 `210` 个（占全量着色器 0.8%，`VS=0, PS=2, MS=2, CS=206`）真正执行 `element * stride` 乘法**：主要是 `*:CS_RaytracingResolve_*`（161 个，`mask=0xf`）、`InstanceCulling:CS_*_BatchCull*`（33 个，`mask=0x4`）与 `firevbuffer:CS_EntityFire*`（15 个，`mask=0xe`）。
  - PC SM 6.6 DXIL 规范对 `createHandleFromHeap` + `annotateHandle` 强制编译期写死 `StructuredBuffer` 步长且无运行时描述符步长自省指令；后续专项方向：① 将堆内 CBV 统一为 Raw SRV + 验证 0 槽/纹理槽保护边界以从 6,700 个着色器移除 `t255`；② 逐个审计仅存的 210 个 `ACTUAL_STRIDE_MUL` 着色器（判断是否固定步长或需静态特化）。
  - **当前原生后端处理**：在 `runtime/native/src/descriptors.rs` 中将 `t255` 实现为**单一持久映射 `GPU_UPLOAD`（ReBAR，无 ReBAR 时回退 `UPLOAD`）8 MiB 缓冲**，创建/拷贝视图时仅单条 4 字节 CPU 直写。

---

## OI-003：`Root SRV (t2/t3)` 精确越界返 0 vs 连续大缓冲保护区验证

- **发现阶段**：Phase 0 前置审计（`t2=718` 着色器，`t3=8,930` 着色器；历史记录 `GTA6_BISECT_BOUNDED_ROOT_SRV=0` 曾在遗留桥小资源边界上触发 `0x887A0006`）。
- **Phase 2–3 实测结论（2026-12-06）**：
  - 原生后端已在 `runtime/native/src/{big0,buffer,descriptors}.rs` 中将 Class A（64 MiB `GPU_UPLOAD` Slab）与 `BIG0_R0`（27 MiB `GPU_UPLOAD` 环）建在连续大原生缓冲上，尾部留有零填充保护区；`t2`/`t3` Root SRV 零开销直绑原生 `SetGraphicsRootShaderResourceView`，同时在 `descriptors.rs` 保留 131,072 槽 Bounded Root-SRV 环仅在诊断或小外部缓冲边界需要精确越界返 0 时兜底。WARP 与 RX 9070 120s 23,171 纹理实测均实现 `d3d12_errors=0`、0 缺页。

---

## OI-004：WARP 软光栅器无法在合理时间内稳定进入并运行 3D 世界（加载完切入 3D 时 ~84s `DeviceRemoved` / CPU 软光栅 >30s/帧）

- **发现与二分阶段**：2026-12-07 远程安全排查（固定输入脚本 `GTA6_AUTO_SCRIPT="21:A:250,23:A:250,25:A:250,27:A:250,29:A:250,31:A:250,33:A:250"`，28 GiB Job Object 上限，6 GiB 主机可用物理内存下限）。
- **全历史二分实测结果（`build/bisect_logs/`）**：
  - **`pre-zero-bridge`（`2194387`，清桥前基线）**：加载期 `99.5s` 触碰 28 GiB 进程提交内存上限被看门狗结束，`t_anc = -1`，未进 3D；
  - **`0bd809b`（Step 2）**：加载期 `75.4s` 触碰 28 GiB 上限，`t_anc = -1`，未进 3D；
  - **`2e16845`（Step 3）与 `05c4658`（Step 4）**：加载期 `101–102s` 在 `gta6pc.exe+0x23cf683` 触发 `0xC0000005`（`t_anc = -1`）。根因为 Step 3 删除 `vmem` 页表时在 `tex_cooked.rs` 的 1.5 GiB 软上限逐帧调用全地址空间 `VirtualQuery` 遍历，卡住主/流送线程超过 30 秒，触发 RAGE 内置 30 秒挂起看门狗（主动执行 `mov dword ptr [0], 0x4D8BD421`）；已在提交 `0f5e6bd`（原生后端）彻底修复；
  - **`471f255`（Step 5）与 `7a4fc8a`（纠偏第 2 步）**：在 WARP 上暴露两处 `d3d10warp.dll` 自身的 SM 6.6 驱动缺陷：① 未挂 Debug Layer 时后台 PSO 活跃性分析线程在 `d3d10warp.dll+0xa843b`（`RDX=0xffffffff`）空指针崩溃；② SM 6.6 `ResourceDescriptorHeap[]` 动态索引命中 `pResource = None` 的 D3D12 空描述符时，WARP JIT 生成的代码解引用空内部资源指针（`READ addr=0x388, RCX=0x0`）。已在提交 `7584ecd`（诊断/WARP 专用）按 `is_warp` 隔离绕行，真卡路径零改动；
  - **结论**：包括 `pre-zero-bridge` 在内，历史上没有任何提交在 WARP 上成功稳定跑进过 3D。
- **修复上述两项崩溃后 WARP 当前停顿位置与已排除项**：
  - 在 `0f5e6bd` + `7584ecd` 之后，WARP 可 `0` 崩溃、`d3d12_errors = 0` 跑完整个世界流送加载（峰值 commit 仅 `~19.1 GiB < 28 GiB`，系统可用内存 `~15.8 GiB > 6 GiB`），但在 ~84–87s 切入首个 3D 世界帧时触发 WARP 异步 `DeviceRemoved (0x887A0005)`（`D3DKMTGetDeviceState != ACTIVE`）。
  - **已排除**：
    1. 进程或系统内存耗尽（commit `19.1 GiB`，可用物理内存 `15.86 GiB`）；
    2. 单个 DXIL 着色器或 PSO 编译失败（独立 WARP 测试遍历全量 8,762 个 Mesh Shader、切入 3D 时的 `MS 22d79f48.. + PS fbd186f2..` 组合以及全量 2,675 个 Compute Shader，全部 `0` 次 `DeviceRemoved`；其中 1,282 个 CS 因 WARP 不支持 `WaveSize(32/64)` 仅同步返回 `E_INVALIDARG`）；
    3. 84s 之前的同步 D3D12 校验错误（`D3D12SDKLayers` 全程 `d3d12_errors = 0`）。
  - **根因定位与搁置策略**：诊断对比实验表明，将多队列（`Direct + 4× Compute`）提交串行化后 `0x887A0005` 消失，WARP 可跨过 `WORLD_ANCHOR`（`Frame #2999, mesh = 1,496`），但 CPU 软光栅单帧执行 1,496 个 Mesh Shader 耗时超过 30 秒/帧，再次触发游戏 EXE 内置的 RAGE 30 秒帧耗时看门狗（`0x23cf683`）。因此 WARP 仅适合作为加载期与渲染管线提交前的 `Debug Layer + GBV` 零错误门禁（跑至加载最深处），3D 稳态验证与性能测量统一在真卡（配合 `GTA6_IA_GUARD=1`、`gpu_healthcheck` 与看门狗门禁）上执行，暂不再追查 WARP 软光栅 3D。

---

## OI-005：[已离线解决 `ad62c1d` / `b6f98ec`] 计算着色器 `#759/2675`（`ped_standard_lod_skin:CS_RaytracingResolve_ae7b7f3c_Wrapped`）触发 AMD 驱动编译器 `amdxc64.dll+0x861b9f` 空指针崩溃（`0xC0000005`）

- **发现阶段**：2026-12-07 纠偏第 4 步，使用独立离线工具 `tools/pso_prewarm` 单线程预编 `assets/shaders.dxil.pak` 全量 `2,675` 个计算 PSO 时定位，并通过单着色器隔离重放确认 100% 稳定复现。
- **精确故障着色器信息**：
  - **序号**：`[759 / 2675]`（按 `shaders.dxil.pak` 计算着色器索引顺序）
  - **16B DXBC Digest（`key`）**：`4a754f838de3dd36f6f1cd599ced8196`
  - **PSO 缓存键（`pso`）**：`Pbf98986753939a849b50380d31d72e60`
  - **DXIL 字节长度**：修复前 `331,496 B` → 修复后 `331,740 B`（`fold_1d_4x = false`，均通过离线 Windows SDK `dxil.dll` 签名校验）
  - **RAGE 着色器名**：`ped_standard_lod_skin:CS_RaytracingResolve_ae7b7f3c_Wrapped`
- **三次一致崩溃实测证据**：
  1. `17:58:57`（多线程 `PREWARM_CACHE=1`，Windows 应用程序事件日志 `Report ID: e0ce30af-a8b8-4a65-9fe2-377409cce502`）：`amdxc64.dll`（版本 `32.0.32029.2010`）偏移 `+0x0000000000861b9f`，异常码 `0xC0000005`（退出码 `-1073741819`）；
  2. `18:50:05`（`tools/pso_prewarm` **单线程**全量预编，在成功新编 `#1..#758` 中 `416` 个计算 PSO 并刷盘至 `1,622 / 2,675` 后，刷盘日志最后一行停在 `[ 759/2675] COMPILING key=4a754f838de3dd36f6f1cd599ced8196`；Windows 事件日志 `Report ID: 6bec9618-b425-4eb3-a7b4-89d21ed679bb`）：同一模块 `amdxc64.dll` 同一偏移 `+0x0000000000861b9f`，异常码 `0xC0000005`；
  3. `18:52:28`（`pso_prewarm.exe --only-key 4a754f838de3dd36f6f1cd599ced8196` 单着色器独立重放）：稳定返回 **`ExitCode = -1073741819`（`0xC0000005`）**；崩溃前后 `gpu_healthcheck` 均为 `0.01 ms` PASS（仅用户态编译器进程崩溃，GPU 硬件队列零影响）。
- **离线编译器修复与 100% 预编验证结果（2026-12-07 纠偏第 5 步，`tag: pre-oi005-getdims`，提交 `ad62c1d` / `b6f98ec`）**：
  - **根因**：缓冲区 `dx.op.getDimensions` 与 `dx.op.rawBufferLoad` 共用 uniform heap handle 或在同一基本块（如 `#759` `<label>:4904` 骨骼缓冲 `getDimensions #1`）被 bitcode CSE 合并为同一局部堆索引 SSA 节点，触发 `amdxc64.dll+0x861b9f` SC 后端空指针解引用（参见 `<workspace-root>\ref\larp\docs\troubleshooting-and-crashes.md` §2.B.1）。
  - **构建期修复（`ad62c1d`，类别：离线编译器）**：在 [lower.rs](file:///<workspace>) 新增 `buffer_size_dword_read` + `buffer_get_dims_handle`，仅为真实消费缓冲区长度（描述符 dword 2）的 `getDimensions` 生成不读写 `self.handles` 缓存的独立 `nonUniformIndex = true` 句柄，并对非 waterfall 标量描述符堆索引经 `waveReadLaneFirst.i32` 隔离 SSA（同步设置 `flags::WAVE_OPS`）。
  - **全包重编与变更范围核验**：`assets/shaders.dxil.pak` 全量 `25,646` 个着色器 `ValidateErr = 0`，仅 **`776` 个着色器**（`VS=48, PS=274, CS=101, MS=353`）DXIL 字节发生变化；逐一 `dxc -dumpbin` 核查确认 **`776 / 776`（100.00%）均含缓冲区 `dx.op.getDimensions`，范围外变更 `0` 个**。
  - **全量计算 PSO 预编 100% 验证（`b6f98ec`）**：
    - `#759` 单着色器 `pso_prewarm --only-key 4a754f838de3dd36f6f1cd599ced8196`：**`ExitCode = 0`**（`2,199 ms`）；
    - 原缓存 `1,623` 条计算 PSO（`1,622 + #759`）因本次 `101` 个 CS 的 DXIL 变化失效 **`64` 条**（保留命中 `1,559` 条）；
    - 单线程全量预编 `2,675` 个计算着色器：**`ExitCode = 0`**，`newly_compiled = 1116`，`already_cached = 1559`，`failed = 0`，耗时 `476.31s`（随后在 `0.94s` 内将 `64` 条失效同名键重建入干净 `pso_cache_v3.bin`，`396,772 B`）；
    - `pso_prewarm --check`：**`COMPUTE_PSO_CHECK PASS: 100.00% (2675/2675)`**，`misses = 0`，**`ExitCode = 0`**，D3D12 检查耗时 **`0.907s`**（含重执行为 `gta6pc.exe` 总墙钟 `1.622s`，确认直接命中 `gta6pc.exe` 的 `%LOCALAPPDATA%\AMD\DxcCache\7009bd5c.*.parc` 驱动缓存分区）。

---

## OI-006：[已修复 `60cac4d`] 清单图形/Mesh PSO `#60223/80816` 等 `PS_DeferredPedTexturedNC_*` 家族触发 AMD 驱动编译器 `amdxc64.dll+0xe8f875` 空指针崩溃（`0xC0000005`）

- **发现阶段**：2026-12-07 纠偏第 7 步，使用 `tools/pso_prewarm` 单线程离线预编 WARP 采集的全量 `80,816` 条图形/Mesh PSO 清单（`build/gfx_pso_manifest.tsv`）时定位，并通过 `--only-pso` 单条 PSO 独立重放确认 100% 稳定复现。
- **精确故障 PSO 与着色器信息**：
  - **清单序号**：`[GM 60223 / 80816]`（同一 MS+PS 对在清单中仅出现 2 次：第 `60223` 行与第 `63845` 行，`#60223` 为二者首次触发编译）
  - **PSO 缓存键（`pso`）**：`P01a524c8f1235fbfc0c2bc3476b2fb58`（`kind = mesh`，`nrt = 6`，`rtv_formats = [29,28,28,28,28,28]`，`dsv_format = 20`，`max_dxil = 110,810 B`）
  - **Mesh Shader（`stage = 3`）**：`a269ad159d22d655322492f3cda18e08`（`MSNC_VS_PedTransformSkinD_52c46280_Wrapped`，blob 总长 `76,609 B`）
  - **Pixel Shader（`stage = 1`）**：`44213692c73dfda040dcca3da336a9f3`（`PS_DeferredPedTexturedNC_52c46280_Wrapped`，DXIL `110,810 B`，blob 总长 `111,006 B`）
- **两次一致崩溃实测证据**：
  1. `22:35:18`（`pso_prewarm` 单线程全量预编，在 `306.46s` 内成功新编 `60,113` 条图形/Mesh PSO、累计推进至 `#60222` 并刷盘 `9,341,300 B` 至 `build/pso_cache_v3.bin` 后，刷盘日志 `build/pso_prewarm.log` 最后一行停在 `[GM 60223/80816] COMPILING kind=mesh pso=P01a524c8f1235fbfc0c2bc3476b2fb58`；Windows 应用程序事件日志 `Report ID: ad557ad1-94ce-4249-80a0-d450f359cc67`）：出错模块 **`amdxc64.dll`**（版本 `32.0.32029.2010`），偏移 **`+0x0000000000e8f875`**（不同于 `OI-005` 的 `+0x861b9f`），异常码 **`0xC0000005`**（退出码 `-1073741819`）；
  2. `22:41:39`（`pso_prewarm.exe --only-pso 01a524c8f1235fbfc0c2bc3476b2fb58` 独立单 PSO 进程重放，`build/pso_prewarm_oi006_single.log`）：无需前置编译 6 万条 PSO，单独创建即稳定返回 **`ExitCode = -1073741819`（`0xC0000005`）**；前后 `gpu_healthcheck 100` 均为 `0.01 ms` PASS（仅用户态编译器崩溃，GPU 硬件零影响）。
- **与 `larp` 已知项对照**：
  - 检索 `<workspace-root>\ref\larp`（文档、源码与全部 git log，`0xe8f875` / `PS_DeferredPedTexturedNC` / `PedTextured`）确认：`larp` 无 `0xe8f875` 或 `PS_DeferredPedTexturedNC` 的已知根因记录（仅在 `by_hash/code.rs` 与 `ordered_views.rs` 中有 `PS_PedTexturedCutOutTint_Zero` ROV 顺序视图规则；对未修复的 RDNA 4 `amdxc64` 崩溃，`larp` 在运行时以 `#669 LARP_COMPILER_GUARD=1` 捕获编译线程 AV 并写入 `warm-bad.txt` 跳过，不符合我们“零伪造、不跳过、不换假着色器”规则）。
- **后续离线排查进展（2026-12-07 纠偏第 8 步，崩溃续跑诊断全量排查触发 `>10` 门禁，`build/pso_crash_census.tsv`）**：
  - 使用 `tools/pso_prewarm/scan_pso_crashes.ps1` 从 `#1` 扫至 `#60,581` 时累计捕获 **`11` 个崩溃 PSO**，按“崩溃的 PSO 超过 10 个就停下汇报”门禁立即停机：
    - **11 / 11 全部崩在同一偏移 `amdxc64.dll+0xe8f875`（`0xC0000005`）**；
    - **11 / 11 全部可单条独立复现（`--only-pso` 均为 `0xC0000005`）**；
    - **11 / 11 全部属于同一像素着色器家族 `PS_DeferredPedTexturedNC_*`**（共涉及 8 个不同 `PS_DeferredPedTexturedNC_*` 像素着色器；全包共 `104` 个该名像素着色器、清单中共 `269` 条 PSO 使用该名像素着色器）；
    - **已由日志直接证明是 PS 问题而非 MS 问题**：例如 `#60291`（`MS:136c973d...` + `PS:9d881c76...`）崩溃，而同一 `MS:136c973d...` 搭配 `PS:c125e155...` 在 `#60560` 编译通过（`DONE`）；同时 `PS:9d881c76...`、`PS:e32db7a7...`、`PS:72833424...` 各自搭配两个不同 `MS`（`PedTransformD` 与 `PedTransformPreSkinD`）时 100% 稳定崩溃；
    - **与第 6 步首帧 401 个 PSO（含第 402 个在编项）交叉核对**：**`0 / 11` 出现在第 6 步首帧 PSO 中**（不仅这 11 条 PSO 与其 19 个 MS/PS 着色器均不在第 6 步日志里，整个第 6 步首帧 402 条日志中也包含 **`0` 个 `PS_DeferredPedTexturedNC_*`**）。
- **单指令级 IR 根因与离线编译器修复（2026-12-07 纠偏第 9 步，`tag: pre-oi006` = `2c28506`，提交 `60cac4d`，类别：离线编译器）**：
  - **精确 IR 根因**：对 `PS:9d881c76c126fef4cec1fa0a11e67b77`（`<label>:6103`）与 `PS:44213692c73dfda040dcca3da336a9f3`（`<label>:6157`）做单指令级二分定位证明：第 6 步 `LKI-05`（`2c6abec`）在像素着色器中将非 waterfall 动态描述符堆索引经 `dx.op.waveReadLaneFirst.i32` 标量化后，当非入口基本块（`b != 0`，分支或循环控制流）内同时存在由 `descriptor_data()` 等生成的 `dx.op.getDimensions` 与同纹理/缓冲的 `dx.op.sample.f32` / `rawBufferLoad` 时，`opt.rs::localize_heap_handles` 虽然为 `getDimensions` 克隆了 `nonUniformIndex = true` 的 `createHandleFromHeap`，但其堆索引参数 `heap_args[1]` 仍与 `nonUniformIndex = false` 的采样句柄**共用同一个源自 `waveReadLaneFirst.i32` 的限幅索引 SSA 值**；AMD RDNA 4 驱动编译器（`amdxc64.dll+0xe8f875`）据此证明该索引全 wave 一致、忽略 `nonUniformIndex = true` 将纹理 `getDimensions` 描述符与 uniform 采样描述符强行合并（与计算着色器缓冲区 `OI-005` `+0x861b9f` 同源的纹理侧变体），触发 `0xC0000005` 空指针解引用。
  - **离线修复（`60cac4d`）**：在 [opt.rs](file:///<workspace>) 的 `localize_heap_handles`（位于 `drop_dead` 死代码消除之后）中，仅当 `self.pixel == true`（像素着色器）、`b != 0` 的 `dx.op.getDimensions` 与某个 `nonUniformIndex = false` 句柄共用同一个包裹 `waveReadLaneFirst.i32` 的限幅索引 SSA 值时，仅对 `getDimensions` 的 `nonUniformIndex = true` 句柄剥离 `waveReadLaneFirst.i32` 重新克隆限幅表达式，同时 **100% 保留 `sample*` / `load*` / `rawBufferLoad*` 句柄上的 `LKI-05` `waveReadLaneFirst.i32` 标量化保护**。
  - **验证结果**：
    1. 全包重编 `assets/shaders.dxil.pak`：`25,646 / 25,899` 编译+签名校验通过，**`ValidateErr = 0`**（`TranslateErr = 253` 不变）；DXIL 变化的着色器共 **`750` 个**，阶段分布 **`PS = 750`，`VS = 0`，`CS = 0`，`MS = 0`，`GS = 0`**，100% 落在含该模式的像素着色器内；
    2. Step 8 普查出的 **11 / 11 条崩溃 PSO** 经 `pso_prewarm --only-pso` 逐条实测退出码全部为 **`0`**；
    3. 全清单从 `#1` 重新扫描至 `#75,830 / 80,816`（覆盖整个 `PS_DeferredPedTexturedNC_*` 区间）：**`amdxc64.dll+0xe8f875` 与 `PS_DeferredPedTexturedNC_*` 崩溃数为 `0`**。

---

## OI-007：[已修复 `0d38316`] `ID3D12PipelineLibrary1::LoadPipeline` 对 `MeshPsoStream` 缓存回读命中为 `0 / 24,805`（`StorePipeline` 成功但 `LoadPipeline` 失配）

- **发现阶段**：2026-12-07 纠偏第 7 步，对已刷盘 `9,341,300 B` 的 `build/pso_cache_v3.bin` 执行 `pso_prewarm.exe --check` 时暴露。
- **D3D12 Debug Layer 定位的精确失配根因（2026-12-07 纠偏第 8 步，未启动游戏，仅 `pso_prewarm --d3d12-debug`）**：
  - `LoadPipeline` 失败返回 `E_INVALIDARG (0x80070057)`，Debug Layer 输出 `D3D12_MESSAGE_ID 972`：`ID3D12PipelineLibrary::Load*Pipeline: The pipeline state desc provided does not match the one used to create the PSO stored with name "P89838f63743d7d5b28d4ae866e703fcb".`；
  - **具体原因**：原 `MeshPsoStream` 未包含 `D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY`（`subobject kind = 14`）子对象。`ID3D12Device2::CreatePipelineState` 在缺失该子对象时会从 Mesh Shader DXIL 输出拓扑推断出 `D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE (3)` 并将其写入 `ID3D12PipelineLibrary1` 序列化条目（清单全部 `24,805 / 24,805` 条 Mesh PSO 的 `topology_type` 均为 `3`）；而 `ID3D12PipelineLibrary1::LoadPipeline` 在解析流描述符时对缺失的 `PRIMITIVE_TOPOLOGY` 子对象默认填 `UNDEFINED (0)`，与已存条目的 `3` 对比失配，导致 100% 回读失败。
- **共享流构造修复与 100% 命中验证（提交 `0d38316`，类别：原生后端）**：
  - 新增单一共享源文件 [mesh_pso_stream.rs](file:///<workspace>)，由 `runtime/native/src/pipeline.rs` 与 `tools/pso_prewarm/src/main.rs` 共同编译同一份 `MeshPsoStream::new(...)`，显式写入 `D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY`；
  - 验证 ①（单条存一个、读一个，Debug Layer 开启 `0` 警告/错误）：`pso_prewarm` 新编存入单条 Mesh PSO `P89838f63743d7d5b28d4ae866e703fcb` 后 `--check` 返回 **`hits=1/1 (100.00%) (mesh=1/1)`**；
  - 验证 ②（原 `build/pso_cache_v3.bin` 已刷盘区间 `#1..#60,186` 直接回读）：无需重编缓存，`pso_prewarm --check` 的 `mesh` 命中数立即从 `0 / 24,805` 升至 **`4,750 / 24,805`**——其中 `#1..#60,186` 已刷盘区间内全部 **`4,669 / 4,669`（`100.00%`）** 个 Mesh PSO（外加第 6 步预存的 `81` 个规范化键 Mesh PSO）全部一次命中。

---

## OI-008：[已修复 `b3f6274`] 清单图形/Mesh PSO `#75831/80816`（`MS_VS_Transform_Fire_AlphaPrepass_eb34a03f_Wrapped` + `PS_AlphaPrepass_Fire_eb34a03f_Wrapped`）触发新偏移 `amdxc64.dll+0xb96e2b` 空指针崩溃（`0xC0000005`）

- **发现阶段**：2026-12-08 纠偏第 9 步第三节，修复 `OI-006`（`60cac4d`）后使用 `tools/pso_prewarm/scan_pso_crashes.ps1 -StartGm 1` 从 `#1` 连续零崩溃扫过 `#1..#75,830 / 80,816`（`93.83%`），在 **`[GM 75831 / 80816]`** 首次遇到**新的 `amdxc64.dll` 崩溃偏移（`+0xb96e2b`）与新的着色器家族（`PS_AlphaPrepass_Fire`）**，按第三节门禁立即停机汇报（`build/pso_crash_census.tsv`）；并在纠偏第 10 步第一部分真卡运行预登记 `#7`（`48.9s` 加载期后台预编）中实际触发同一 `amdxc64.dll+0xb96e2b` 崩溃，证实 `OI-008` 挡在进 3D 的路径上。
- **精确故障 PSO 与着色器信息**：
  - **清单序号**：`[GM 75831 / 80816]`（同一 `MS+PS` 对在 `build/gfx_pso_manifest.tsv` 中共出现 2 次：第 `75832` 行 `[GM 75831]` 与第 `75950` 行 `[GM 75949]`）
  - **PSO 缓存键（`pso`）**：`Pb0407aedc60dcef1167638f082dce673`（`kind = mesh`，`nrt = 3`，`rtv_formats = [41,61,61]`，`dsv_format = 20`，`max_dxil = 84,817 B`；真卡后台预编另一线程 `tid=42576` 同时在 `[GM 75832]` `P6dbd46c25dc9cce86ba326a70776b755` 触发同一偏移）
  - **Mesh Shader（`stage = 3`）**：`356678f91ff6bbec1f27b2b023801587`（`MS_VS_Transform_Fire_AlphaPrepass_eb34a03f_Wrapped`，DXIL `84,817 B`，blob `84,953 B`）
  - **Pixel Shader（`stage = 1`）**：`df09ad1d2cb9e9deff54eb8953b77c9b`（`PS_AlphaPrepass_Fire_eb34a03f_Wrapped`，DXIL `43,947 B`，blob `44,023 B`）
- **实测崩溃证据**：
  1. 全量扫描在 `[GM 75831 / 80816]` 退出码 **`-1073741819`（`0xC0000005`）**，Windows 应用程序事件日志记录模块 **`amdxc64.dll`**，故障偏移 **`+0xb96e2b`**（不同于 `OI-005` 的 `+0x861b9f` 与 `OI-006` 的 `+0xe8f875`）；真卡预登记 `#7` 日志 `build/gta6_native_hw_step10_1440p.log:L659-L677` 记录 `tid=42444`（`Pb0407aedc60dcef1167638f082dce673`）与 `tid=42576`（`P6dbd46c25dc9cce86ba326a70776b755`）均在 `amdxc64.dll+0xb96e2b` 触发 `0xC0000005`（`READ addr=0x28`，`mov r8, [r13+0x28]`，`R13=0x0`）；
  2. 单条隔离复现（`pso_prewarm.exe --fresh --only-pso b0407aedc60dcef1167638f082dce673`）：**`YES(0xC0000005)`** 100% 稳定复现；
  3. 崩溃前后 `gpu_healthcheck.exe 100` 均为 **`0.01 ms` PASS**（仅用户态编译器进程崩溃，GPU 硬件零影响）；
  4. 同家族相邻对照样本：紧邻的 **`[GM 75828 / 80816]`**（`P3bfa35952f98e29f084d92324561b47f`，`MS:f1e8b05fe4f954bde6a8f7c8430623f2(MS_VS_Transform_Fire_AlphaPrepass_eb34a03f_Wrapped)` [`20,525 B`] + `PS:30ae6cb77c3089c32d4f955b16a07124(PS_AlphaPrepass_Fire_eb34a03f_Wrapped)` [`69,675 B`]）正常编译通过（`DONE`）；
  5. 检索 `<workspace-root>\ref\larp`（`0xb96e2b`、`AlphaPrepass`、`Fire`）：文档、代码及全部 git log 均 **`0` 条命中**。
- **跨基本块 IR 根因与离线编译器修复（2026-12-08 纠偏第 10 步第二部分，`tag: pre-oi008` = `d3953f2`，提交 `b3f6274`，类别：离线编译器）**：
  - **阶段隔离与 IR 根因**：首先构造仅含 `MS` 的深度 Mesh PSO 单条编译，证实 `MS:356678f91ff6bbec1f27b2b023801587` 与 `MS:79ae2a087bfee2295407389aca206a75` 单独编译退出码均为 `0`，崩溃 100% 位于像素着色器 `PS_AlphaPrepass_Fire_*`。对比 `PS:df09ad1d2cb9e9deff54eb8953b77c9b` 与同家族通过样本 `PS:30ae6cb77c3089c32d4f955b16a07124` 并做自动化二分证明：`PS:df09ad1d...` 在 `<label>:2273`（`L2601`）与 `<label>:2766`（`L3137`）中对底层动态纹理堆索引 `%2340 = lshr i32 %2339, 5` 分别发射了 `%2341 = waveReadLaneFirst.i32(118, %2340)` 与 `%2871 = waveReadLaneFirst.i32(118, %2340)` 供 `dx.op.getDimensions` 使用，而在被支配子块 `<label>:3448`（`L3719`）中又对同一个 `%2340` 发射了 `%3449 = waveReadLaneFirst.i32(118, %2340)` 供 `nonUniformIndex = false` 的 `dx.op.sampleLevel.f32` 使用。由于 `waveReadLaneFirst` 在 `opt.rs` 中标记为 `Effect::Lanes`（不跨基本块 CSE），三个块生成了不同的限幅 SSA ID（`%2344`、`%2874`、`%3452`），使得 `60cac4d` 基于完全相同 SSA ID 的 `uniform_heap_indices` 过滤漏过了该跨块情形；`amdxc64.dll` 内部 GVN 跨支配块将 `%2341`/`%2871`/`%3449` 合并后，再次忽略 `nonUniformIndex = true` 合并 `getDimensions` 与 `sampleLevel` 描述符并在 `+0xb96e2b` 解引用空指针 `[R13+0x28]`。
  - **离线修复（`b3f6274`）**：在 [opt.rs](file:///<workspace>) 的 `localize_heap_handles` 中移除同 SSA ID 预扫描限制，对像素着色器（`self.pixel`）所有非入口基本块（`b != 0`）中包裹 `waveReadLaneFirst.i32` 的存活 `dx.op.getDimensions` 句柄统一剥离 `waveReadLaneFirst.i32` 重新克隆限幅表达式，同时 **100% 保留全部 `sample*` / `load*` / `rawBufferLoad*` 句柄上的 `LKI-05` `waveReadLaneFirst.i32` 首通道标量化保护**。
  - **验证结果**：
    1. 全包重编 `assets/shaders.dxil.pak`：`25,646 / 25,899` 编译+签名校验通过，**`ValidateErr = 0`**（`TranslateErr = 253` 不变）；相对 `pre-oi008` DXIL 变化的着色器共 **`489` 个**，阶段分布 **`PS = 489`，`VS = 0`，`CS = 0`，`MS = 0`，`GS = 0`**，0 范围外变更；
    2. `#75831`（`--only-pso b0407aedc60dcef1167638f082dce673`）与 `#75832`（`--only-pso 6dbd46c25dc9cce86ba326a70776b755`）单条测试退出码均为 **`0`**；
    3. 从 `#75,831` 续扫至 `#80,816`（`scan_pso_crashes.ps1 -StartGm 75831`）：`67.29s` 内扫完全部 `4,986` 条 PSO（新编 `4,981` 条，缓存命中 `5` 条），**`total_crashes = 0`，`failed = 0`**；
    4. 随后执行正常全量 `pso_prewarm.exe`（`114.49s`，流式替换 `930` 条因 DXIL 更新失效的同名键，**`ExitCode = 0`，`failed = 0`**）与 `pso_prewarm.exe --check`（**`ExitCode = 0`**）：
       - **`COMPUTE_PSO_CHECK PASS: 100.00% (2675/2675)`**（`misses = 0`）
       - **`GFX_MESH_PSO_CHECK PASS: 100.00% (80816/80816)`**（`misses = 0`，`gfx = 56011/56011`，`mesh = 24805/24805`）。

---

## OI-009：[已彻底原生化闭环 — P1 `G-02 / R2-07`，`tag: pre-r207-depth`] PC D3D12 硬件规范禁止 `ALLOW_DEPTH_STENCIL | ALLOW_UNORDERED_ACCESS` 同体 —— T1 深度平面改由离线 SM 6.6 `PS_T1MaterialDepth` 直写纯原生 DSV，`DepthCompanion` / `DepthUavBlitter` 清零（桥标记 `5 → 0`，`R2 剩余 1 → 0`）

- **发现与终审阶段**：2026-12-08 剩余桥机制逐项拆除核查与第二部分原生化改造（前置标签 `tag: pre-oi009-native` = `3ed50b2`，对应 [REMAINING_BRIDGE.md](file:///<workspace>) 机制 **M1**，原 61 处 `shadow` 标记已随懒创建、屏障改写与 `OMSetRenderTargets` 运行时检查一并删除）。
- **PC D3D12 硬件规范硬约束**：Microsoft PC D3D12 规范及 `d3d12core.dll` 在所有 PC 显卡与 WARP 上严禁同一 `ID3D12Resource` 同时携带 `D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL` 与 `D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS`（返回 `E_INVALIDARG 0x80070057`），且禁止对任何深度/模板格式创建 UAV。
- **全 `.text`（145 MB）深度目标与 UAV 视图调用点完整盘点**：
  - 全 EXE 纹理创建收口：`sga::Image::Init`（`0x0193de10` → `gta6_native_img_init`）与 `sga::Image::EnsureResource`（`0x056f7fc0` → `gta6_native_img_ensure`）；全 EXE 唯一纹理 UAV 描述符创建点：`sga::ImageView::InitUAV` 内的 `0x0164752d`（涵盖立即初始化 `0x01647200` 与 RenderGraph 池化实例化 `0x02473be4`）。
  - 逐一反汇编全 EXE 全部 **44 处**深度目标创建点（`CreateDepthTarget 0x01d962a0` 的 37 处调用点 + `CreateDepthTargetEx 0x014a6140` 的 7 处调用点），确认同时声明 `DSV | UAV`（`usage & 0xC0 == 0xC0` / `flags & 0x6 == 0x6`）的目标共 **6 类（`T1..T6`）**，其中实际创建并绑定 UAV 的仅 **4 个目标（`T1..T4`）**：
    1. **`T1` — 延迟分块材质分类深度/模板目标 `global[0x08d41f58]`（3D 稳态主要来源）**：
       - **EXE 创建点**：`0x00cd17b7`（函数 `0x00cd0da0..0x00cd3b40`），格式 `D16_UNORM (0x37)` 或 `D16_UNORM_S8_UINT (0x76)`（`[0x08d42aa8]=1`），`usage=0xC8 (SRV|DSV|UAV)`，池 `0x550046`；视图：模板 SRV `[0x08d41f78]`（`0x00cd1802`）、只读 DSV `[0x08d41f60]`（`0x00cd1840`）、深度 UAV `[0x08d41f68]`（`0x00cd186c`）、模板 UAV `[0x08d41f70]`（`0x00cd1895`）。
       - **UAV 写入 Pass**：
         - **Pass 1A**：`0x035d93d0..0x035d9a57`（`tiled_lighting:CS_GenerateMaterialMasks_5305082e_Wrapped`），在 `0x035d95eb` / `0x035d9625` 绑定深度+模板 UAV，`0x035d99b3` 派发，`0x035d9a03` 排队转换至 `0x10f`。
         - **Pass 1B**：`0x035d9a60..0x035daf8f`（`tiled_lighting:CS_MaterialTilesInitial_62659891_Wrapped` / `tiled_lighting:CS_MaterialTiles_d49ba56b_Wrapped`），在 `0x035da152` 绑定深度 UAV，`0x035da4f8` 派发，`0x035da54f` 排队转换至 `0x10f`。
       - **下游消费方**：(a) 只读模板 SRV 消费方（`0x004d6ec2`、`0x0358fbe1`、`0x03591757`）直读 `R8` 模板伴生 SRV（0 Blit）；(b) DSV 深度/模板硬件测试消费方（`0x03596bce`、`0x035dbfef`、`0x0261dbf4 -> 0x025ed190`）与 `0x035d3b81`/`0x035d43de` 深度 SRV 消费方使用由 Pass 1A（`0x035d9a03`）与 Pass 1B（`0x035da54f`）末尾显式 `SV_Depth` Pass 写入的主 DSV（每帧仅在 2 个写入 Pass 末尾各写 1 次，消除了原 `OMSetRenderTargets` 每帧约 10 次重复同步检查）。
    2. **`T2` — 动态分辨率 / 后处理上采样深度目标 `global[0x07b97610]`**：
       - **EXE 创建点**：`0x01df9a8a`（函数 `0x01df8700..0x01df9dcb`），`D32_FLOAT (0x28)`，池 `0xae00a5`；当 `0x025f3d80()`（渲染分辨率 != 输出分辨率）为真时置 `UAV` 并在 `0x01df9b23` 创建深度 UAV `[0x07b97620]`（只读 DSV `[0x07b97618]` 在 `0x01df9abd`）。
       - **UAV 写入 Pass**：`0x025f3da0..0x025f454e`（`postfx:CS_DepthUpscale_ba568097_Wrapped`），在 `0x025f4044` 绑定深度 UAV，`0x025f447a` 派发，`0x025f4502` 排队转换至 `0x10f`。
       - **下游消费方**：后处理/UI DSV 深度测试与 `0x017c1356` SRV；在 `0x025f4502` Pass 末尾显式执行 `SV_Depth` 写入主 DSV。
    3. **`T3` — 动态贴花高度图深度/模板目标 `global[0x076585e0]`（`getter 0x01d18690`）**：
       - **EXE 创建点**：`0x01ebcbf8`（函数 `0x01ebc1e0..0x01ebcd23`），`D32_FLOAT_S8X24_UINT (0x14)`，池 `0x6f003d`；深度 SRV `[0x07658648]`（`0x01ebcc30`）、深度 UAV `[0x07658630]`（`0x01ebcc6e`，`getter 0x025e73d0`）、模板 SRV `[0x07658638]`（`0x01ebcca2`）。（注：主 GBuffer 深度为 `[0x07665bc0]` `getter 0x04e6b070`，无 UAV。）
       - **UAV 写入 Pass**：`0x03597cb0..0x035980ca`（`0x025e73d0` 的唯一调用方 `0x03597e52`，`PS_Decal_Dynamic_Heightmap_UAV_9ba80689_Wrapped`），`0x03597f96` 绘制并在 Pass 末尾 `0x03598063` 直接调用引擎自身的 `0x0248c230`（原 Xbox `ExpandDepthSurface` 封装：先调 `0x04e34010` 刷新屏障，再尾跳 `0x0248c283`）。
       - **下游消费方**：与 `0x025e6b20` / `0x025e6c90` 硬件 DSV 光栅化及深度 SRV `[0x07658648]` 共用主 DSV；在构建期将 `0x0248c283` 直接尾跳到 `gta6_native_cl_write_companion_depth` 执行显式 `SV_Depth` 写入。
    4. **`T4` — `"im"` 计算降采样深度目标 `global[0x07665bc8]`（纯 SRV 消费方，0 Blit）**：
       - **EXE 创建点**：`0x01edb9a9`（函数 `0x01edb000..0x01edcf63`），`D32_FLOAT_S8X24_UINT (0x14)`，池 `0x300030`，深度 UAV `[0x07665bd0]`（`0x01edb9e0`）。
       - **UAV 写入 Pass**：`0x02618891 -> 0x02619080`（`im:CS_DepthDownsample_9c3b492b_Wrapped` / `im:CS_DepthDoubleDownsample*` / `im:CS_CopyDepthStencil_fbc475fa_Wrapped`）。
       - **下游消费方**：全 EXE **0 次 DSV 绑定、0 次 DSV Clear**，仅在 `0x026189c8..0x02618a12` 转 `0x103 (SHADER_RESOURCE)` 读取 `default_srv`（由引擎自带全屏 PS 写入纯 DSV `[0x07665bc0]`）。在构建期改写 `0x01edb9a9` 标记该目标为纯 SRV 伴生直读，`img_write_srv` 直接将其 `Plane 0` SRV 绑定到 `R32` 伴生纹理（`R32_FLOAT`），**0 次 `SV_Depth` Blit**。
    5. **`T5`（`0x02e67e6a` `[rsi+0x9d330]`）与 `T6`（`0x00f7db5d` / `0x0327d541` `"shadowZCM"`）**：
       - **更正（2026-12-15 第 21 轮实测）**：原记录误判 `.bss [0x0849fb80]` 恒为 `0`；实际上启动函数 `0x00cba800 -> 0x00cbfe40` 在 `0x00cbfe81` 将 `[0x0849fb80]` 置 `1`，导致 `0x00f7d8be`/`0x0327d28c` 给全部 104 张局部阴影贴图带 `ALLOW_UAV` 分配 `DepthCompanion`、`0x00f7ca4a`/`0x00f7d01f` 调用 `InitUAV`、且 `0x01064960` 走计算着色器 `0x03281920` 写入伴生纹理而不回写主 DSV/SRV，直接造成动态局部阴影槽位残留错灯阴影与局部灯光随镜头消失。第 21 轮（`3fa2221`）在构建期将 `0x00cbfe81` 改为写 `0` 并修复图形路径 `0x0106534f` 的 3-slice 屏障越界，令 `shadowZCM` 走 RAGE 自带纯原生图形 `SV_Depth` 拷贝路径（`0x010652b9`），`T6` 彻底不再产生 `ALLOW_UAV`、`InitUAV` 与 `DepthCompanion`（0 桥、0 Blit）。
- **分配处同步创建与构建期 EXE 改写实施**：
  1. **分配处同步创建**：在 [image.rs](file:///<workspace>) `img_init` / `img_ensure` 创建 `DSV | UAV` 2D 纹理时，**当场一并创建**主 `DEPTH_STENCIL` 资源、`DepthCompanion`（`R32_TYPELESS`/`R16_TYPELESS`，`ALLOW_UNORDERED_ACCESS | ALLOW_SIMULTANEOUS_ACCESS`，`D3D12_BARRIER_LAYOUT_COMMON`）及含模板格式的 `StencilCompanion`（`R8_TYPELESS`），直接挂入 `NativeImageMeta`，彻底删除 `descriptors::create_uav` 内的懒创建 `get_or_create_uav_shadow`。
  2. **构建期视图直绑与显式 `SV_Depth` Pass 插入**：通过 [pe_relinker](file:///<workspace>) 静态改写 6 处调用点——`0x0164752d`（`gta6_native_img_write_uav` 直绑伴生 UAV）、`0x01edb9a9`（`T4` 纯 SRV 直绑伴生 SRV，0 Blit）、`0x035d9a03` / `0x035da54f` / `0x025f4502`（`T1` Pass 1A/1B 与 `T2` Pass 末尾 `gta6_native_ctx_queue_flush_write_companion_depth`）与 `0x0248c283`（`T3` Pass 末尾 `gta6_native_cl_write_companion_depth`）。
  3. **删除桥代码**：删除 `get_or_create_uav_shadow`、`PlannedTexBarrier::is_shadow` 屏障改写、`DEPTH_UAV_COMPUTE_EPOCH`、`depth_uav_sync_check`、`on_dsv_clear`、`uav_barrier_targets`、`DSV_HEAP_META_PTR`/`lookup_dsv_res_raw` 以及 `gta6_native_cl_set_rtvs` 内的运行时同步钩子（61 处真实 `shadow` 桥标记全部删除，`shadow: 62 -> 1`，全 `runtime/` 桥特征标记 `70 -> 9`，剩余 9 处均为不动名字/注释的“只是名字或注释”项）。
- **第 37 轮 D4 同二进制成对量化实验结论（2026-12-18/19，`tag: pre-r37-d4` 后，类别：诊断，未拆任何桥）**：
  - **实验目标**：定量裁决 `T1`（`global[0x08d41f58]`）深度面取 **方案 A**（0 回写：取消 `T1_dsv`，消费方 PS 改读 `T1_mat_uav` SRV + `discard`）还是 **方案 B**（诚实留账 `T1` 2 次/帧 `SV_Depth` 全屏拷贝，下轮仅拆 T2/T4/T5/T3/`StencilCompanion`）。
  - **同二进制单开关实现（`GTA6_EXP_T1_SRV_DISCARD`，默认关）**：离线 `shader_compiler --exp-t1-srv-discard-slot 999999` 精准改写并经 `dxil.dll` 校验全部 **242/242** 个 T1 深度消费 PS（240 个 `TL_PS_*` + 2 个 `PS_SSSResolve_*`；含 158 非 quad 早退 + 84 `GLINTS` quad-any 早退；精度证明 `fabs(tex_z - pos_z) > 0x37000080` 对全 `0..65535` 比特精确），产出 `build/shaders_exp_t1.w{64,32}.dxil.pak`；A 模式在 `rg_probe_image`/`img_init` 将 T1 原生建为 `R16_TYPELESS`（7.50 MiB）+ 独立 `R8_TYPELESS`（3.75 MiB），0 DSV / 0 伴随纹理 / 0 `SV_Depth` 拷贝，固定 `SLOT_EXP_T1_DEPTH_SRV = 999,999`，PSO `dsv_format=45 -> 0, DE=0` 并写入独立缓存 `pso_cache_exp_t1_w64_v5.bin`（B 模式路径与缓存 0 改动）；`profile.rs` 拆分 `CompanionDepthBlitT1` 与 `t1_site_tag`（Site 2/3/4）并输出 `[D4_T1_SUMMARY]`（与 `shader_xchk` 精确到 `0.0000 ms` / `192.00 draws/f`）。
  - **功能与像素等价门禁（隐藏桌面 `WinSta0\gta6-bench`）**：
    - WARP 75s Debug+GBV：`warp_B`（`ExitCode=0`, `Frame #1740`, `d3d12_errors=0`）与 `warp_A`（`ExitCode=0`, `Frame #1680`, `d3d12_errors=0`，确认 `Created T1 native R16_TYPELESS` + `A-mode PSO #1..#240`）。
    - RX 9070 3D 像素与 Debug Layer：`pix_newgame_A`（`t51.0s` vs R36 B **`PSNR = 31.74 dB, MAE = 2.65/255, magenta = 0`**，肉眼与 8 倍差分图确认光照/SSS/毛发完全一致）与白昼静止 `city_walk`（`pix_city_A` vs `pix_city_B` 全部静态建筑/路面/玻璃/光照区域 8 倍差分全黑、`magenta = 0`，`id=615` 归零、T1 相关 3D Debug Layer 报错为 0）。
  - **RX 9070 `city_walk` 2560×1440 同二进制成对交替实测**（`build/runs/r37_d4/`，`warmup` 丢弃 + `A1..B4` 4 对完整配对 + `A5` 完成、`B5` 于 `t_settle=23.89s` 因前台用机 WDDM 抢占 3011ms 触发 `0xDEAD6900`（`dev_removed=0x0`，POST 体检 `0.02ms`）；依 `AGENTS.md §6.4` 不做原样重跑）：
    - `N = 4` 完整配对（`df = 3, t_{0.975} = 3.1824`）：`Σ_T1(A)` 均值 `1.5543 ms/f`（`1.5129/1.5732/1.5595/1.5714`；`A5=1.5500`） vs `Σ_T1(B)` 均值 `1.1999 ms/f`（`1.1454/1.2592/1.2155/1.1795`），增量 **`+0.3543 ms/f`（`+29.64%`, 95% CI `[+23.63%, +35.64%]`）**；`SV_Depth_T1(B)` 均值 **`0.0483 ms/f`**（`2.00/f`；A 模式 `0.0000 ms/f`）。
    - **核心指标净差 `d_i = (Σ_T1(A_i) - Σ_T1(B_i)) - SV_Depth_T1(B_i)`**：`d_1=+0.3196`, `d_2=+0.2646`（即便 `B2` 整体 `GpuBusy` 更高仍 `+24.9%`）, `d_3=+0.2968`, `d_4=+0.3431` → **均值 `+0.3060 ms/f`（`sd=0.0335`, `h=0.0533`），95% CI = `[+0.2528, +0.3593] ms/f`**；下界 **`+0.2528 ms/f` 远大于 `+0.050 ms/f`**。**第 38 轮台账复算更正**：标准零假设 `H_0: Δ = 0` 下 **`t_0 = 0.3060 / (0.0335 / 2) = 18.29`（`df = 3`, 单侧 `p < 0.0002`）**；原第 37 轮所写 `t = 15.30` 实为相对 `+0.050 ms/f` 失败门槛的单侧检验值 `t_{0.05} = (0.3060 - 0.050) / (0.0335 / 2) = 15.28`（未舍入原始值 `0.306025 / 0.033468` 得 `15.30`）；对抗性 `N = 5` 下 `t_0 = 16.01`、`t_{0.05} = 13.28`。
    - **第 38 轮第 0 步 B5 熔断系统事件/WER 复核更正**：核查 `2026-12-19 00:18:38` 前后 Windows Event Log 与 WER（`ReportArchive` / `LiveKernelReports`），发现 `00:18:45`（`0xDEAD6900` 后 7 秒）存在真实 **Windows Error Reporting Event 1001 `LiveKernelEvent P1: 141`（`VIDEO_ENGINE_TIMEOUT_DETECTED`）** 及内核转储 `C:\Windows\LiveKernelReports\WATCHDOG\WATCHDOG-20261219-0018.dmp`（AMD 显示驱动 `amdkmdag`；黑匣子确认 `q[6] Q_COMPUTE_2` 最先停摆 `3011ms`，`q[0]`/`q[3]` 随后约 `2911ms`）。因此更正原第 37 轮"前台用机 WDDM 抢占"推测——该次停摆伴随真实 GPU 引擎超时事件；第 38 轮严格按 `AGENTS.md §6.4` 未对第 37 轮原二进制做任何原样重跑，而是先完成代码修改 → WARP 75s Debug+GBV 门禁 → `gpu_healthcheck 100` 通过后方进入真卡验收。
    - 稳健性复核：对抗性 `N=5` 上界（`A5=1.5500` 配最慢 B `1.2592`/`0.0494`）95% CI 仍为 `[+0.2423, +0.3439] ms/f`；按 R32 空载 GPU 缩放（`B Σ_T1 ≈ 0.940 ms/f`, `SV_T1=0.045`）净差 95% CI 仍为 **`[+0.1771, +0.2901] ms/f`**。
  - **硬件机理与最终裁决**：**方案 A 失败 → 锁定方案 B**。Tiled PBR 每帧 180 次 8×8 瓦片绘制存在 2–4× 跨材质过绘；B 模式靠 RDNA 4 固定管线 DB Early-Z/Hi-Z 在发射 PS wavefront 前零代价剔除失配像素，而 A 模式必须全瓦片发射 PS wave + 执行 `T1_mat_uav` L1/L2 纹理读 + 软件 `discard`（占用 VGPR 与波前槽位），导致 `Σ_T1` 增加 `+0.354 ms/f`（6.3× 于其省掉的 `0.048 ms/f` 全屏 `SV_Depth` 拷贝）。
- **第 38 轮方案 B 正式拆除与定稿验收（2026-12-19，`tag: pre-r38-r207b` = `ff2c6b7` → `2b1ea14` + `d5b16d2`，类别：离线转换 / EXE 改写 / 删除桥代码 / 原生后端）**：
  1. **第 1 步（`2b1ea14`）**：整删第 37 轮 `GTA6_EXP_T1_SRV_DISCARD` 全部代码（12 个源码文件逐字节复原至 `3b31608`）、7 条 `exp_t1_*` 补丁、4 份 `build/*exp_t1*` 产物。
  2. **第 2 步 — 公共零回写拆除（`d5b16d2`，所有非 T1 目标 0 伴生、0 回写）**：
     - **T4（`0x01edb9a9`，`[0x07665bc8]`）与 T5（`0x02e67e6a`，`[rsi+0x9d330]`）**：`pe_relinker` 新增纯 x64 `PatchAction::CallNonDsvTargetHelper`（复制 `0x01d962a0` 并将 `or r10d, 0x48` 改为 `0x08` 去掉 DSV 标志调用 `0x00cc2520`，0 新增导出），将 T4 改为原生 `R32_FLOAT (0x29) SRV|UAV`（`0x01edb946`/`0x01edb9a9`/`0x01edb9bd`），T5 去掉 DSV 标志（`0x02e67e6a`）；删除 `im_depth_srv_only_0x1edb9a9`、`gta6_native_create_srv_only_companion_depth_target`、`SRV_ONLY_COMPANION_IMG_OBJ`、`mark_rt_srv_only_companion` 与 `companion_srv_direct`（`img_write_srv` 现已彻底无任何伴生重定向）。
     - **T2（`0x01df9a8a`，`[0x07b97610]`，`0x025f3da0`）**：`tools/shader_compiler/gfx10_dxil/src/emit/t2_depth_upscale.rs` 离线编译 SM 6.6 全屏 `PS_DepthUpscale`（键 `743270738785ab1537cc04cc83b8a66b`，`TextureGather` + 4 路 `FMax` 直接输出 `SV_Depth`；经 `dxil.dll` 校验，重建 `shaders.w64.dxil.pak` 与 `shaders.w32.dxil.pak` 均 **`25,900/25,900` 100% `TranslateErr=0, ValidateErr=0`**）；构建期剥离 T2 `UAV`（`0x01df9a58`/`0x01df9ad5`）并将 `0x025f3dda` 改调 `gta6_native_t2_depth_upscale_ps`（`DrawInstanced(3, 1, 0, 0)` 直写纯 `D32_FLOAT` DSV），删除 `t2_depthupscale_write_depth_0x25f4502` 钩子；`0x028f1e70` 默认仍锁 1:1（`+0x90 = +0x94 = 1.0f`），新增默认关闭诊断 `GTA6_DIAG_RENDER_SCALE_PCT=50..99`（仅降 `+0x90`、保留 `+0x94 = 1.0f`）以实测动态分辨率路径。
     - **T1 模板平面（`[0x08d41f70]` UAV / `[0x08d41f78]` SRV）**：`0x00cd17b7` 同步创建独立原生 `R8_UINT (RTV|SRV|UAV)` 渲染目标 `T1_STENCIL_RT`（`0x035d5778` 同步销毁），`0x00cd1802` 经 RAGE `0x0501f530` 原生 swizzle 编码 `0x0220 ^ 0x1924 = 0x1B04`（`(FORCE_0, R, FORCE_0, FORCE_1)`）直绑 SRV（0 运行时 swizzle 改写）、`0x00cd1895` 直绑 UAV，`0x035d95da`/`0x035d9a03` 原生屏障切换；彻底删除 `StencilCompanion` 全部代码。
     - **T3（`0x01ebcbf8`，`[0x076585e0]`）— 事实纠偏与零回写拆除（第 38 轮 + 第 39 轮纠偏）**：第 38 轮全函数反汇编证实 `[0x076585e0]`（`994×624` `D32_FLOAT_S8X24_UINT`）实为 **Mirror Reflection G-Buffer DSV**（而非先前误记的动态贴花高度图），`0x0248c230`（`cl_copyres2_0x248c27a`）全 EXE 仅 **1** 处调用点 `0x03598063`（位于 `0x03597cb0` 内），而 `0x03597cb0` 全 EXE 亦仅 **1** 处调用点 `0x025ee941`（受 `0x025e6af0()` 门控）。**第 39 轮审计进一步查明**：`0x025e6af0()` 判 `[0x0ab4b8c0] > 0.0f`，该地址实为 `g_timeCycle.m_currRenderKeyframe.m_vars[1328]`（`.rdata` 1,407 项 `tcVarInfo` 表 `0x065d9a20` 第 `1328` 项 `0x065e16a0`，hash `0xc9bf9d1d`，**零售默认值 `1.0f` = `true`**，并非恒 `false` 死开关；先前户外 0 命中是因为 `0x03597cb0` 另受室内平面镜可见性判断门控），且 `0x025e6c90` 的 Branch A（`0x025e6cd8`）是全 EXE 唯一清除 5 张 Mirror G-Buffer RT（`[0x076585a0..5c8]`）的位点（R38 强锁 `0x025e6af0=false` 会跳过该 5 RT 清除且违反 §1 禁止伪造返回）。因此第 39 轮删除 `t3_mirror_disable_uav_cull_0x25e6af0` 恢复 `0x025e6af0` 原始代码，改为两处构建期纯原生改写：① `t3_mirror_clear_depth_zero_0x1ebcbcf` 将 T3 创建期最优清除深度由 `1.0f`（reversed-Z 近平面全遮挡）改为 `0.0f`（reversed-Z 远平面可通行，保留 `stencil=7`），使 `0x025e6cd8` 一次原生清除全部 5 张 Mirror G-Buffer RT 与 T3 DSV `(0.0f, 7)` 且零 fast-clear 失配警告；② `t3_mirror_skip_uav_precull_0x329c0c4` 在唯一调用点 `0x0329c0c4` 跳过 Xbox 专属 UAV 预剔除优化 `0x025ee930 -> 0x03597cb0`（保留 `t3_mirror_strip_uav_flag_0x1ebcbc3` / `t3_mirror_skip_uav_create_0x1ebcc6e`，整删 `cl_copyres2_0x248c27a` 与 `gta6_native_cl_write_companion_depth`）。**取舍记录**：去掉 `0x03597cb0` 仅失去室内平面镜被前景部分遮挡时的 Xbox UAV 早期深度预剔除优化，视觉结果 100% 等价且保留 5 RT 正常清除；若后续室内镜面反射成为 GPU 热点，可离线改写为原生图形 `SV_Depth` 预通道替代。第 39 轮 RX 9070 `bathroom_mirror_dbg67` 实测室内椭圆镜清晰呈现墙砖与挂钩反射、T3 相关 Debug Layer 报错为 0。
  3. **第 3 步 — T1 深度平面方案 B 留账、死码清理与硬守卫（`d5b16d2`）**：
     - **格式事实纠偏**：T1 深度伴生实际由 `CS_GenerateMaterialMasks`/`CS_MaterialTiles*` 以 `R16_UNORM (56)`（经 `R16_TYPELESS (53)`）写入，须由 **`PS_DEPTH_BLIT_F32`**（`Texture2D<float>`）采样输出 `SV_Depth`；而 `PS_DEPTH_BLIT_U16`（`R16_UINT`）与 `PS_DEPTH_BLIT_U32`（`R32_UINT`）均为死码，已整段删除（`internal_shaders.rs` `1,279 -> 840` 行，净减 `-439` 行）。
     - 仅保留 T1 深度 `DepthCompanion`、`0x035d9a03`/`0x035da54f`（2 次/帧）、`VS_DEPTH_BLIT` + `PS_DEPTH_BLIT_F32`、`*gfx_ctx.add(0x123fd) = 4;`（已加注“T1 方案 B 留账所需”）与 `mem_support.rs` 5 处 `DepthUavBlitter` 标记（`bridge_guard = 5`、`R2 剩余 = 4`）。
     - 在 `create_t1_depth_companion` 加入强守卫：除 `IN_T1_DEPTH_CREATE` 或延迟 RenderGraph 实现 `0x02473e20` 精准匹配 `T1_DEPTH_IMG_OBJ`（`[0x08d41f58]->image`）外，任何非 T1 `flags & 6 == 6` 立即日志 `FATAL` 并 `panic!`。
     - 顺带修复 3D Debug Layer 下抓出的既有 `image::rage_state_to_barrier_layout` 未掩码 `& 0x00ff` 问题（原传入 `0x010f` 落入 `0x04dbffb0` 越界分支误返 `0 (COMMON)` 而非 `4 (DEPTH_STENCIL_WRITE)`），令 T1 的 **143 条 `id=1334` 冗余屏障报错归零**并省去每帧 4 条多余屏障。
  4. **第 4 步全量验收（隐藏桌面 `WinSta0\gta6-bench`，RX 9070 经 `queue.ps1` 排队且 PRE/POST `gpu_healthcheck 100` 均 `0.01–0.05ms` PASS，`build/runs/r38_r207b/`）**：
     - **WARP 75s Debug+GBV**（`warp_gate` & `warp_gate_final`）：`ExitCode=0`, `Frame #2220 / #2160`, `d3d12_errors=0`，日志确认仅 T1 分配 `DepthCompanion`，T2/T3/T4/T5 均纯原生 0 伴随，`T1_STENCIL_NATIVE` 独立 `R8_UINT` 正常。
     - **`pso_prewarm --check`**：Compute `2682/2682 (100.00%)`、GFX+Mesh `101561/101561 (100.00%)`，`misses=0`（`01_pso_check`）。
     - **RX 9070 `city_walk`**（2560×1440 1.0×, 30s Profiled）：`AUTO_EXIT` 干净，`d3d12_errors=0`，`fg_fresh_pso=0`，`main_3d_depth` DSV `12 -> 11`、`main_3d_color` RT `87 -> 89`（T4 转原生 `R32_FLOAT` + T1 模板转独立 `R8_UINT`），`Native: Companion SV_Depth Write Pass = 0.045 ms/f`（`2.00/f`）、`Tiled PBR (180 draws/f) = 0.913 ms/f`，静止建筑区对比 R37 `pix_city_B` `PSNR = 36.44–40.85 dB / MAE = 1.75–2.10/255`，目检无异常、`magenta=0`。
     - **RX 9070 `newgame`**：`ANCHOR_AUTO_EXIT`，`d3d12_errors=0`，`fg_fresh_pso=0`，`t51.0s` 对比 R36 B `PSNR = 31.16 dB / MAE = 3.45/255`（与 R37 A `31.74 dB / 2.65` 同级，属过场帧相抖动）、对比 Xbox 实机 `PSNR = 25.18 dB / MAE = 4.88/255`，目检无异常、`magenta=0`。
     - **RX 9070 `drive`**（`-SaveSource build\temp\save_r23_src`）：`SETTLE_AUTO_EXIT`，`d3d12_errors=0`，`fg_fresh_pso=0`，道路 decal/车身后窗反射/天空云层目检正常、`magenta=0`。
     - **RX 9070 动态分辨率 67%**（`GTA6_DIAG_RENDER_SCALE_PCT=67`，`3d_render=1715x964 -> 3d_max=2560x1440`）：`t2_scale67_ps`（3D Debug Layer，`ExitCode=0`，`[T2_PS_DEPTH_UPSCALE] total_calls=975`）、`t2_scale67_ps_v2`（验证 T1 `143 -> 0` `id=1334` 归零，但传送期发生 `0xC0000005` 崩溃，见下第 39 轮根因与修复）与 `t2_scale67_final`（`ExitCode=0`, `[T2_PS_DEPTH_UPSCALE] total_calls=1844`, `d3d12_errors=0`, `fg_fresh_pso=0`, `skybridge PSNR=34.35 dB / MAE=3.46`, `magenta=0`，后处理与画面清晰无异常）。
- **第 39 轮 R38 审计收尾 5 项核查与修复（2026-12-19，`tag: pre-r39-closeout` = `52bfe21`，类别：原生后端 / EXE 改写 / 诊断 / 文档台账）**：
  1. **`t2_scale67_ps_v2` `0xC0000005` 根因与修复（Item 1）**：符号化 `crash-20261219-020240-17532.dmp` 证实 `tid=22404` 与 `tid=11252` 同时在 `D3D12Core.dll+0x20a73a`（`CGraphicsCommandList::SetPipelineState`，`RDX=0`）← `D3D12SDKLayers.dll+0xb8be7`（读取 `NDebug::CPipelineState+0x28` 得 `0`）← `gta6_native::cmdlist::flush_bindings+0x133` ← `gta6_native_bind_graphics+0xf8` ← `gta6pc.exe+0xb07201b`（既有 `DispatchMesh` 桩）崩溃；两线程持有完全相同的 `NativePsoView`（`pso=0x2d5687d41a0`, `is_mesh=1`）。反汇编 `D3D12SDKLayers.dll`（`0x31634` `FinalRelease` 清零 `[rsi+0x28]`）并审查 `pipeline.rs` 查明：**非 R38 引入，但亦无历史先例（撤回“既有竞态”表述），实为我们 `pipeline.rs` 自身 bug**——`bg_materialize_worker` 与前台 `NativePso::get_or_build` 在 `pl.lock.read()` 下无同步并发对同一 `pso_key`（`wname`）调用 `ID3D12PipelineLibrary::LoadPipeline`（违反 Microsoft `ID3D12PipelineLibrary` 线程安全契约，且败者析构 `ID3D12PipelineState` 触发 Debug Layer 包装状态损坏）。修复：`PsoSlot` 升级为 `PsoSlotEntry { val, load_lock: Mutex<()> }`（`bg_materialize_worker` `try_lock()` 遇前台即让出，前台先无锁读 `val` 再持 `load_lock` 初始化）+ `g.debug_enabled` 下 `Load*Pipeline` 改持 `pl.lock.write()`（非 Debug 零开销）。RX 9070 `city_center_dbg67` 与 `bathroom_mirror_dbg67` 均在 `D3D12Debug=1` + 67% + 真实传送流送下 `ExitCode=0` 零崩溃通过。
  2. **3D Debug Layer 全量误差谱与 300 条日志截断（Item 2）**：查明 `present.rs:1168` 存在 300 条逐条日志上限（计数器仍递增）；R39 新增仅 Debug 生效的全量无截断按 ID 统计（`D3D12_DEBUG_SUMMARY` + `D3D12_DEBUG_SAMPLE`）与资源/CL `SetName` 命名（`Img_*`/`RG_*`/`T1_*`/`T2_*`/`RtasSlab_*`/`CL_DIRECT_TEX_*`）。R39 三趟真卡采得按 ID 无截断总量：① `t2_scale67_dbg`（3,171 帧，`total=15,122`：`1158:5591, 1334:6344, 1417:3170, 1422:17`）；② `city_center_dbg67`（1,114 帧，`total=4,985`：`538:1, 1158:1626, 1334:2228, 1417:1112, 1422:18`）；③ `bathroom_mirror_dbg67`（802 帧含实时室内镜面，`total=3,076`：`1158:655, 1334:1604, 1417:800, 1422:17`）。**第 40 轮更正说明**：R39 的 `extract_debug_obj_name()` 仅匹配 `"Name: '"` 而未匹配 D3D12 Debug Layer 实际的 `0x<hex>:'<name>'` 格式，导致 R39 三趟日志中 `D3D12_DEBUG_BY_OBJ` 全部落入 `<unnamed>`，无法单凭 R39 产物完成 300 条上限之后的按对象级 0 错证明；该缺口已于下方第 40 轮修复并补测实证。（注：既有 `id=1158` `RtasSlab` 尾部越界、`id=1334` 主深度 `lay6` 2/f、`id=1417` `RG_f41_fl0x4` 1/f 记入待排查，非 R38 引入。）
  3. **T2 `CS_DepthUpscale`（`8785ab15`）DXIL 完整核对（Item 3）**：对 `assets/shaders.w64.dxil.pak` 内原 CS `8785ab1537cc04cc83b8a66b1f90de1a` 与转换 PS `743270738785ab1537cc04cc83b8a66b` 执行 `dxc.exe -dumpbin` 并核对 `0x025f3da0..0x025f454e`，确认原 CS 全文**严格仅 1 条 `dx.op.textureStore.f32`**（零第 2 输出目标/UAV；仅绑 1 CBV `0x319c667f`、1 SRV `0xd06be418`、1 UAV `0xc22275c3`），采样坐标 `((x+0.5)*inv_w, (y+0.5)*inv_h)` 与 `SV_Position.xy * inv_wh`、静态采样器 `s0`（`MIN_MAG_MIP_POINT`, `CLAMP×3`, `lod=[0,12]`）、`TextureGather(offset=(0,0), ch=0)` 及 3 次 `FMax`（无 clamp/mask）完全等价，已在 `t2_depth_upscale.rs` 补注。
  4. **T3 `0x025e6af0` 纠偏与像素核查（Item 4）**：见上 T3 纠偏与取舍；`newgame` `t51.0s` 相对 R37 A `-0.58 dB` 经 5 时刻表与局部静态裁剪核实为过场动画/字幕帧相差异（静止背景反超 R37 A `+1.86..+2.34 dB`），`drive` 与 `bathroom_mirror_dbg67` 截图目检清晰且 `magenta=0`。
  5. **`bridge_guard.py --check-inventory` 修复（Item 5）**：修正 `bridge_inventory_items.md` 中 `52bfe21` 引入的 10 处非法定性字符串与 8 处缺失 `:line`，`--check-inventory` 恢复零格式 `ValueError` 解析（全表重同步于下方第 40 轮完成）。
- **第 40 轮 R39 审核未通过两项收口（2026-12-19，类别：诊断 / 文档台账）**：
  1. **修复 `D3D12_DEBUG_BY_OBJ` 解析并补测 RX 9070 全周期按对象实证**：重构 `runtime/native/src/present.rs::extract_debug_obj_name`（优先按词边界锚定 `pResource`/`pDstResource`/`pSrcResource`/`Resource` 后紧邻的 `0x<hex>:'<name>'`，其次兼容 `Name: '<name>'`，兜底扫描 `0x<hex>:'<name>'` 且避开 `CL_*`/`Unnamed ID3D12GraphicsCommandList Object`，避免按 CL 名碎片化），扩容 `DEBUG_BY_OBJ_MAX_KEYS` `128 -> 512` 并新增 `D3D12_DEBUG_BY_OBJ_OVERFLOW` 溢出守恒核对 + `cargo test` 单元测试 `debug_obj_name_tests`（`1 passed`）；在 `runtime/native/src/buffer.rs` 为专用/placed/RenderGraph 缓冲补充仅 `g.debug_enabled` 生效的 `SetName`（非 Debug 零开销）。离线回放全部 3 份 R39 真卡日志共 **`913/913`** 条真实报错消息均精准抽名（**`<unnamed>=0`**）；WARP 75s Debug+GBV（`ExitCode=0`, `d3d12_errors=0`）通过后，执行 RX 9070 `build/runs/r40_closeout/city_center_dbg67`（`WinSta0\gta6-bench`, PRE/POST HC `0.01/0.01 ms PASS`, `ExitCode=0`, `[T2_PS_DEPTH_UPSCALE] total_calls=1126`），采得全周期无截断 `D3D12_DEBUG_SUMMARY[SETTLE_AUTO_EXIT]: total=3539 distinct_ids=4 logged_cap=300 by_obj_keys=25/512 by_id=[1158:146, 1334:2252, 1417:1124, 1422:17]`（**`0` 条 `<unnamed>`、`0` 条 overflow**，每个 ID 下 `D3D12_DEBUG_BY_OBJ` 之和 100% 等于 `by_id`）：
     - `id=1158 (146)`：5 块 64 MiB `RtasSlab_67108864B`（`7+19+24+70+26=146`，既有 DXR BLAS/TLAS 尾越界）；
     - `id=1334 (2,252)`：`Img_1715x964x1_m1_f19_fl0x2_lay6`（`2,250` = `2×1,125` 主场景深度，既有）+ `Img_32x32x36_m1_f42_fl0x4_lay3`（`2`，3D LUT 既有）；
     - `id=1417 (1,124)`：`RG_1715x964x1_m1_f41_fl0x4_lay-1_off0xdaf0000`（`1,124`，仅 UAV `fl=0x4` RenderGraph 瞬态，区别于经 `0x00cc2520` 创建、恒带 `fl=0x5` 的 T4/T5）；
     - `id=1422 (17)`：首帧 17 资源各 1 次 `CREATE_NOT_ZEROED`（含 **`T1_Depth_1715x964_f45` ×1** + 16 个 RenderGraph `fl=0x5` 目标）。
     - **精准对象级结论**：全周期 1,126 帧实证 **T2 `PS_DepthUpscale`（`T2_DepthUpscale_2560x1440_D32F`）、T1 独立 `R8_UINT` 模板、T1 `DepthCompanion`、T4、T5 均严格 0 条报错**；**`T1_Depth_1715x964_f45` 仅首帧 1 次 `id=1422`（`CREATE_NOT_ZEROED`），后续 1,125 帧 0 报错且 0 条 `id=1334`**；**T3 镜面 DSV 在户外 `city_center_dbg67` 为 0 报错**（如实注明：R40 按最小化原则仅补跑 `city_center_dbg67`，未重跑室内镜面 `bathroom_mirror_dbg67`；室内实时镜面像素反射与按 ID 谱已在 R39 验证，但激活态按对象级 0 报错尚未单跑补采）。
  2. **`bridge_guard.py --check-inventory` 全表同步**：在不改动 `tools/arch_guard/bridge_guard.py` 规则的前提下，完整重同步 `docs/native/bridge_inventory_items.md` 至 HEAD（`4B 318` / `5B 1,217`），`python -B -X utf8 tools/arch_guard/bridge_guard.py --check-inventory` 退出码 **`0`**，`--report` 保持 `DepthUavBlitter: 5`、EXE 补丁 `1,217`、`R2 剩余: 4`。
- **2026-12-28 原生化总控第 3 轮 P1 #2（`G-02 / R2-07`）彻底闭环（`tag: pre-r207-depth` = `ffe251e`，分支 `chore/native-p0`，类别：离线着色器 / 原生后端 / EXE 改写 / 删除桥代码 / 单测 / 文档）**：
  1. **离线数据流与控制流完备证明**：全游戏 25,906 支着色器仅 `CS_GenerateMaterialMasks_5305082e`（`e006fc6e`，`LOCAL+64`）与 `CS_MaterialTilesInitial_62659891`（`6086e106`，`LOCAL+160`）写入 `T1_DEPTH_UAV`（Pass 1B 回退变体 `CS_MaterialTiles_d49ba56b` 不写深度 UAV）；反汇编与依赖锥核验实证全部 6 处写点（Pass 1A 2 处 + Pass 1B 4 处）的输入仅含每像素只读缓冲/纹理与 CB0（`g_off`/`l_off`），**零 `groupshared` LDS、零屏障、零原子、零跨 lane 依赖**（Pass 1B 的 37 处 `groupshared` 仅服务于瓦片链表归约，与深度值生成完全解耦），且 `0x035d9a03`（Pass 1A 末）至 `0x035da54f`（Pass 1B 末）之间不存在任何读取 T1 深度面的消费者。
  2. **离线着色器剥离与 `PS_T1MaterialDepth` 合成（不失 Hi-Z 且无伴生/回写）**：
     - 在 [t1_material_depth.rs](file:///<workspace>) 离线剥离两支 CS 对 `T1_DEPTH_UAV` 的写入（`CS_GenerateMaterialMasks` 新 `comp_prog_hash = 052560a4f2f542a6`，`CS_MaterialTilesInitial` 新 `comp_prog_hash = 9a767c2c8b7398fe`），并直接生成通过 Windows SDK `dxil.dll` 校验的 SM 6.6 全屏 `PS_T1MaterialDepth`（键 `743170736086e1067597ff986789dcc0`，`5,529 B`，4×32-bit 根常量 `b0[0..1]=(g_off, l_off)`，0 静态采样器，`SV_Position.xy -> SV_Depth`），单 Pass 合并执行原 Pass 1A+1B 全部材质分类深度分支（含精确 `D24_UNORM` 量化 `(id * (1/65535)) * (2^24 - 1)`）；
     - 真实 D3D12 WARP + Debug Layer 像素回读单测 `t1_material_depth_ps_warp_pixel_exact` 覆盖 **26 场景 × 256 像素 = 6,656 像素**，全部与参考模型比特精确一致且 `d3d12_errors = 0`（`3/3 PASS`）；
     - 双波全量重烤 `shaders.rpf`（W64）与 `shaders.w32.rpf`（W32），各 `25,906/25,906` 0 失败（`shader_failures = 0 B`），112B `G6PR` 头在 `60..64` / `104..112` 存入 `t1_ps_len` / `t1_ps_off`（`verify-shaders OK`，`t1_ps=5529B`）。
  3. **彻底删桥与无条件 `assert_no_dsv_uav` 守卫**：
     - 整删 `mem_support.rs` `DepthUavBlitter`（全部 5 处桥标记清零）、`internal_shaders.rs` `PS_DEPTH_BLIT_F32`（`-218` 行）、`image.rs` `DepthCompanion` / `InternalDsvHeap` / `IN_T1_DEPTH_CREATE` / `T1_DEPTH_IMG_OBJ` / `img_write_uav` / `get_depth_companion_write_params`、`descriptors.rs` `write_direct_image_uav`（`-67` 行）、`cmdlist.rs` 旧伴生写回路径与 `pe_relinker` `img_uav_direct_res_0x164752d`；
     - 新增 `t1_skip_depth_uav_create_0x00cd186c` / `t1_pass1a_skip_depth_uav_bind_0x035d95e9` / `t1_pass1b_skip_enter_uav_bar_0x035da141` / `t1_pass1b_skip_depth_uav_bind_0x035da150` 4 条构建期剥离补丁，`0x035d9a03` 改调 `gta6_native_t1_pass1a_exit_barrier`（仅转换 `T1_STENCIL_RT`），`0x035da54f` 改调 `gta6_native_t1_write_material_depth_ps`（`T1MaterialDepthPipe` 开机预建 `[45, 55, 40]` PSO，记录 `last_comp_cb0_words` + CL 切分安全 `TLS_LAST_COMP_CB0`，单次 `DrawInstanced(3)` 直写纯原生 `D24_UNORM_S8_UINT` `[0x08d41f58]` DSV）；
     - `image.rs` 全引擎启用无条件 `assert_no_dsv_uav`（任何 `flags & 6 == 6` 立即 `FATAL+panic`），零 `DSV|UAV` 伴生资源。
  4. **全量离线单测、架构守卫与双卡 + WARP 门禁全绿**：
     - 离线单测 **`366/366 PASS`**（`gfx10_dxil t1_material_depth 3 + gta6_native 151 + gta6_platform 118 + pe_relinker 41 + rpf9_cooker 53`）+ `test_bridge_guard.py 5/5 PASS`；`bridge_guard.py --report --check-inventory EXIT 0`（`runtime/ 172,963 → 172,138` `-825` 行，桥特征标记 **`5 → 0`**，`R2 剩余 1 → 0`，`4B=409 / 5B=1,505`）；
     - Wave32 WARP 75s Debug+GBV：`rc=0 / D3D12_DEBUG_SUMMARY total=0 / Frame #5160`；
     - **RX 9070（2560×1440 1:1，`build/runs/20261228_r207_gates/`，PRE/POST HC `0.02 ms PASS`）**：Clean Step 8 `PASS_FAST (60/60, miss=0)`；Clean `city_1209` 30s **`15.53 ms/f (64.38 fps, med=15.22 ms, 1% low=24.33 ms, max=26.67 ms, >33.3=0, >50=0)`**（`fg_fresh_pso=0 / fg_disk_hit=0 / d3d12_errors=0`，`T1_PS_MATERIAL_DEPTH total_calls=3443`）；Profiler（`-ProfileOn 1`, `1,858f`）实证 **`depth_blit=0.00/f (tot=0)`**、T1 链路总 GPU 耗时从 `0.356 ms/f`（`CS_GenMatMasks 0.236 + CS_MatTilesInit 0.073 + DepthBlit×2 0.047`）降至 **`0.300 ms/f`**（`0.196 + 0.064 + PS_T1MaterialDepth 0.040`，**`-0.056 ms/f / -15.7%`**），下游 `Tiled PBR (2RTV+DSV 2560x1440)` 从 `0.915` 降至 **`0.794 ms/f`**（100% 保留硬件 Hi-Z 零退化）、运行时搬运全 `0`；`gi=3 city_1209` **`22.26 ms/f (44.92 fps, >50=0)`**（优于 `fe27986` `22.49 ms/f`）；`newgame` `"是为了我妈才偷的。"` / 浴室镜面 / 海岸 / 夜景全部 `rc=0 / d3d12_errors=0 / magenta=0` 且目检与基线一致；
     - **RTX 4060 Ti 16 GB（`nvgpu`，Wave32，2560×1440 1:1，`build/runs/20261228_r207_nvgpu/`）**：`PRE/POST HC=0 / rc=0 / d3d12_errors=0 / STEP8 PASS_FAST (60/60)`、`city_1209` 30s **`37.83 ms/f (26.44 fps)`**、`T1_PS_MATERIAL_DEPTH total_calls=1485`、`out_f20393_t54.2s.png magenta=0` 目检无异常。

---

## OI-010：[已解决 `f7d84c3` + `e848a2e`] 水体/LUT 回读残余全面拆除 —— 删除 `res_map` 三路兜底与 `gta6_native_res_get_gpu_va` 导出，`0x04fd2940` 构建期改恒等（`mov rax, rcx; ret`）

- **发现与历史阶段**：2026-12-08 第 22 步（拆分 `TexUploadRing`）与 2026-12-12 第 6 轮再审；**2026-12-18 第 33 轮提交 `83cc3b2`（D1 只读审计，`tag: pre-r33-oi010`）+ `f7d84c3`（正式拆除）+ 第 33 轮补 `e848a2e`（`tag: pre-r33b-oi010-closeout`，fail-closed 清 `map_ctx` 与 BIG0 生命周期收尾）完全清零闭环**。
- **D1 全路线只读审计实测证据（`GTA6_DIAG_FROZEN_AUDIT=1`，75s WARP Debug+GBV + RX 9070 `coast_walk` / `city_walk` / `newgame` 均 ≥30s 稳态）**：
  - 全 EXE 静态交叉引用证实 `0x04fd2980` 全文件仅有 **1** 处调用（`0x04fd2944`，位于 `0x04fd2940` 内部），0 处 64 位 VA 引用，0 处 RIP 相对 `lea` 引用；`0x04fd2940` 共有 17 处直接调用。
  - 4 趟跑测下 `res_map_fb_0x1600 = 0`、`res_map_fb_d3d_null = 0`、`res_map_fb_raw_d3d = 0`、`res_get_gpuva_non_water = 0`、`img_destroy_ds_special = 0`（`0x04fd2980` 真 GPU VA 命中恒为 **0**）。
  - `0x04fd2940` 活跃调用点中，`.ttpf` Pool1（`0x04fd27fd`/`0x043c4e87`，单趟 13k–20k 次）、RGBA8 校验（`0x0077a75d`，`city_walk` 2,224 次）与 8 处静态水面/材质点（`0x000b46cb`/`0x000b4751`/`0x000b47d2`/`0x02e78289`/`0x02e7832b`/`0x02e783cb`/`0x001f29d2`/`0x002deceb`）100% 传入非零 Pool1 `[img+0x18]`；**唯一**传 `fb == 0` 且命中 `readback_view` 的调用点为水体查询项 State 3 `0x01491356`（`coast_walk`/`city_walk` 各 1 次）。
  - `map_up_callers[]` 全部为 6 处引擎原生纹理上传点（`0x0325943d`/`0x03259629`/`0x032594d2`/`0x032592e9`/`0x00a05d34`/`0x01336551`，`fb=0`）。
- **拆除与收尾实施（`f7d84c3` + `e848a2e`）**：
  1. **残余 A（`0x04fd2940` / `0x04fd2980`）**：在 [pe_relinker](file:///<workspace>) 删除 `res_get_gpu_va_0x4fd2980` 跳转补丁，新增 `sga_get_cpu_addr_0x4fd2940`（`RawBytes` 将 `[0x04fd2940, 0x04fd2975)`（53 B = `0x35`）整函数静态替换为 `mov rax, rcx; ret` + `int3` 填充，消除 Xbox UMA Pool2→Pool1 区间翻译与 `0x04fd2980` 唯一调用点），新增 `rb_water_query_item_cpu_ptr_0x1491356`（`CallExport` → `gta6_native_img_alloc_cpu_readback_view`，直取显式原生 READBACK 缓冲 CPU 指针且不覆写 `[img+0x18]`）；从 [image.rs](file:///<workspace>) / [lib.rs](file:///<workspace>) / [gta6_native.def](file:///<workspace>) 删除 `res_get_gpu_va` 与 `gta6_native_res_get_gpu_va` 导出（PE 导出表确认已缺失），`img_destroy` 中旧 `0x04fd2940` 调回改为 `VirtualFree(cpu_ptr, 0, MEM_RELEASE)`（原版控制流未验证风险另见文末条目）。
  2. **残余 B（`res_map` 三路非原生兜底与 BIG0 生命周期）**：在 [big0.rs](file:///<workspace>) `big0_init` 处增加二次初始化防护（日志 + 断言）并将全局 `sga::Buffer` 对象 `exe_base + 0x075df0e8`（`RVA_BIG0_BUF`）以 `BufClass::Big0Unified` 原生注册进 `buffer::registry().by_buf`（不入 `cpu_ranges`/`gpu_ranges`，不干扰 `RVA_BIG0_CHECK_FREE` 子分配释放），在 `big0_shutdown`（同时覆盖 `big0_reset`）中调用 `buffer::unregister_big0_buf` 摘除登记并扣减 `LIVE_BUF_COUNT`，`buf_destroy` 公共尾部对 `BufClass::Big0Unified` 跳过 `pool0_free(field_38)`；删除 [buffer.rs](file:///<workspace>) `res_map` 全部 3 条非原生兜底（`0x1600` 读 `[obj+0x18]`、`d3d_res==NULL` 读 `[obj+0x38]`、裸 `d3d_res->Map()`），全部失败路径均先通过 `clear_map_ctx` 清零 `[map_ctx+0x00/+0x08/+0x10/+0x18]` 再返回 `0`（反汇编确认不查 AL 的 `0x03a0138e` 与 `0x043a4bf1` 遇 `[map_ctx+0]==0` 均零解引用安全返回），未登记对象同时记数告警 + `debug_assert`。
- **拆后验收（隐藏桌面 `WinSta0\gta6-bench`，RX 9070 前后 `gpu_healthcheck 100` `0.01ms` PASS）**：
  - **75s WARP Debug+GBV 门禁**（`e848a2e`，`build/runs/r33b_verify/warp_gate/gta6_native.log`）：`Frame #2220`，`d3d12_errors=0`，`[  75.034s] [D1_OI010_AUDIT] res_map_unknown=0 ...`，`[  75.034s] WATCHDOG: reached GTA6_MAX_SECONDS=75s — clean termination`，`ExitCode=0`（注：第 33 轮 `r33_verify/warp_gate/gta6_native.log` 因平台侧计时线程先触发退出而止于 `74.021s` 缺 clean 行，本轮补重跑已补齐完整证据）。
  - **RX 9070 6 路线稳态验证**（均 `res_map_unknown=0`、0 行 `res_map unregistered`、`fb=0`、`d3d12_errors=0`、`fg_fresh_pso=(0/0/0)`）：
    - `f7d84c3`：`coast_walk`（`15.64ms / 63.95fps`, `1% low 19.22ms`, `>33.3=0`, `rb_cp=175/34.97M`, 水面/船只吃水线/浪花目检正常）、`newgame`（`14.15ms / 70.67fps`, `>33.3=1 (33.82ms)`, `t51.0s` 回归帧目检正常，`magenta=0`，vs `build/runs/r32_post_pix_fixed/r32_post_newgame_pix/captures/out_f15894_t51.0s.png` `MAE=1.395/255 PSNR=37.58dB`，vs Xbox `MAE=4.733/255`）、`city_walk`（`18.02ms / 55.49fps`, `>33.3=1 (34.61ms)`）；
    - `e848a2e`（附落盘 `healthcheck_pre.txt`/`healthcheck_post.txt` 均 `0.01ms PASS`）：`veg_walk`（`17.35ms / 57.64fps`, `1% low 22.93ms`, `>33.3=0`, `max 23.87ms`）、`suburb_walk`（`r33b_suburb_walk_r2`: `18.83ms / 53.10fps`, `1% low 24.59ms`, `>33.3=0`, `max 25.54ms`）、`drive`（`19.25ms / 51.95fps`, `1% low 25.91ms`, `>33.3=0`, `max 28.40ms`）。

---

## OI-011：[已解决，2026-12-18 第 36 轮] PC D3D12 硬件规范单维 `ThreadGroupCountX <= 65535` 限制与 GPU 原子动态写入的间接计算派发缓冲（`run_cs211_guard: 4 -> 0`）

- **发现与核查阶段**：2026-12-08 第二轮删桥审计（对应 [REMAINING_BRIDGE.md](file:///<workspace>) **R2-04**）。
- **PC D3D12 硬件规范硬约束**：Xbox Series RDNA2 命令处理器允许 `Dispatch(X, 1, 1)` 与 `ExecuteIndirect(DISPATCH)` 的单维 `ThreadGroupCountX > 65535`（上限 `2^31 - 1`）；而 Microsoft PC D3D12 规范（`D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION = 65535`）在所有 PC 显卡驱动、WARP 及 Debug Layer 上严禁任意单维超过 `65535`。
- **精确调用点反汇编、着色器摘要与静态不可消除性证明**：
  1. **直接派发（`0x00056b2b` / `0x0013e404` → `gta6_native_cl_dispatch`，0 处桥标记）**：离线着色器编译器 `gfx10_dxil` 已在离线编译 `assets/shaders.dxil.pak` 时将大 1D 计算着色器的 `SV_GroupID` 静态折叠为 2D `((X + 3) >> 2, 4, 1)` 并写入离线包元数据 `fold_1d_4x = 1`，录制期直接按 `((x + 3) >> 2, 4, 1)` 下发，0 额外 GPU 开销。
  2. **间接派发（`0x00094445` / `0x0248cbba` / `0x0248cd09` → `gta6_native_cl_exec_indirect`，4 处 `run_cs211_guard` 标记）**：当 `stride == 12`、`max_cnt == 1` 时，12 字节 `D3D12_DISPATCH_ARGUMENTS (X, 1, 1)` 位于 GPU `DEFAULT` 显存缓冲内，由同一命令列表上游的分类/剔除 Compute Pass 通过 `InterlockedAdd` 在 GPU 侧实时算出并写入，随后立即供 `CS_DenoiseLDSPacked_113e2add`（`6d23364622418869dac8dae919206fde`）、`CS_TraceCheckerboard_c568be8a`（`6497e1581ce50123b860aae7c8ba3afd`）、`vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Vectorized_466256e5_Wrapped`（`40b353b4a749119569f7ad67d67f2932`）、`vfx_proj_decal_vbuffer:CS_ProjDecalResolve_Scalarized_466256e5_Wrapped`（`489fa6032f235d7fa7a24ae56321ed52`）及 `fold_1d_4x` 间接计算 PSO 消费。由于 `X` 完全由 GPU 运行时动态生成（CPU 构建期与录制期均不可知），且上游生产者参数缓冲在多个非折叠与折叠消费者间复用，无法在构建期通过静态改 EXE 常数消除，故保留 1-thread GPU 参数限幅/2D 折叠计算管线 `Cs211GuardPipe::run_cs211_guard`（[cmdlist.rs](file:///<workspace>) 2 处、[mem_support.rs](file:///<workspace>) 2 处，共 4 处标记）。
- **第 35 轮 D3 只读消费者与生产者审计完成（2026-12-18，详见 [OI_011_D3_AUDIT.md](file:///<workspace>)）**：
  - 通过默认关闭开关 `GTA6_DIAG_R204_AUDIT=1` 完成 WARP 75s Debug+GBV + RX 9070 四路线（`coast_walk`/`drive`/`city_walk`/`newgame`，共 `15,530,475` 次计算 EI、`140,701` 次 `eiguard`）全量采集，**锁定 8 份受保护缓冲 / 11 个受保护槽位的精确生产者-消费者映射**；
  - **`direct_dispatch_fold_hits = 0`**（`any_yz = 0`）：确认 `water_shading:CS_Transmission_ce7846c1` 动态点 `0x02916c38 → 0x02916c95` 从不走直接 `Dispatch`，第 36 轮可直接删除 `cl_dispatch` 折叠分支（`0` 处直接 `Dispatch` EXE 补丁）；
  - **`unlisted_over65k_cs = 0`**：已知 11 键外 621 个 `UNLISTED` 计算 EI CS 全量归档（419 材质 `CS_RaytracingResolve` + 202 非材质跨 24 家族），均不与 11 个受保护槽位共槽且 4 路线 0 TDR / 0 D3D12 错；
  - **关键纠偏与第 36 轮方案锁定**：① 全部 11 个受保护槽位在槽级均无非折叠 1D 消费者冲突，但 DXIL 证实 GI (`6086e106`)、SR (`581dab2c`/`0d981141`/`1226dd44`) 与 ProjDecal (`d67829d2`) 用 `AtomicAdd(off+0, wave_cnt)` 作瓦片列表写索引 → 这 3 族走**模式 A `+16` 双槽（`AtomicMax` 写 `+16`、消费点仅 8 处 EXE `arg_offset += 16`）**，Shadowmask 两份独占 32B 缓冲（`7334bda1` 非原子 1-thread `RawBufferStore`）走**纯模式 B 原地折叠（0 EXE 补丁）**；② `water_shading` `pass=11` 锁定为 `CS_Transmission_ce7846c1`（`SR_buf_B_1+0x00`），`Water_buf_vol` 与 `SR_buf_A` 零折叠消费者无需改动；③ `108c1287`/`581dab2c` 共写 `SR_buf_C`（`CS_SpatialFilter*`），第 36 轮改写须按独立 UAV 句柄隔离 `SR_buf_C`；④ 顺带采得 **D5-a `pso_create_calls_total = 84,190–84,196` → `Tier 3 (>15,000: bg_prewarm_pool)`**。
- **第 36 轮正式拆除与闭环验收（2026-12-18，`tag: pre-r36-r204`）**：
  1. **离线着色器改写（[ei_fold.rs](file:///<workspace>) + [shader_compiler/src/main.rs](file:///<workspace>)）**：
     - 9 个生产者 CS（Shadowmask `7334bda1` 模式 B 原地写 `+0=(ceil(X/4), 4, 1), +12=X`；GI `70e2fecb`/`6086e106`、SR+Water `108c1287`/`581dab2c`/`0d981141`/`1226dd44`、ProjDecal `5cc27812`/`d67829d2` 模式 A `+16` 双槽 Clear/Reset 写 `(0,4,1)` + 原子追加 `AtomicUMax(uav[off+16], (old + delta + 3) >> 2)`，严格按 `MAT` 偏移隔离 `SR_buf_C`）；
     - 11 个消费者 CS（原 7 个 `fold_1d_4x` + 原 4 个 `over_65k_content`）全部在离线 DXIL 中折叠 `GroupId.x = (GroupId.x << 2) | GroupId.y`（置 G6DX flag `0x08`）并加入线程组一致尾组早退 `if (linear_gid >= RawBufferLoad(t244, n_off)) return;`（9 个模式 A 读 `n_off=0`，2 个模式 B Shadowmask 读 `n_off=12`）；
     - 全量离线重建并部署 `assets/shaders.w64.dxil.pak` 与 `assets/shaders.w32.dxil.pak`（均为 `25,899/25,899 (100.00%)`，`TranslateErr=0, ValidateErr=0`），增量刷新 `build/pso_cache_w64_v5.bin` + `assets/pso_cache_w64_v5.bin`（精准 `new=20 / cached=2662 / stale_replaced=13 / failed=0`，`pso_prewarm --check` `2682/2682` & `101561/101561` 100% 命中）。
  2. **构建期 EXE 补丁（[r2_04_patches.rs](file:///<workspace>)，合计 `+10` 条 → EXE 补丁总数 `1,194 -> 1,204`）**：
     - 8 条 pass 专属 `arg_offset` 补丁（`+0x00 -> +0x10` / `+0x20 -> +0x30`）：GI `0x0356faa0`/`0x0356fc26`、SR Opaque+Alpha `0x004d78cf`、Water pass=11 `0x02916eff`、ProjDecal Reduce `0x039e5f85`/`0x039e61f2`、ProjDecal Resolve `0x0151021c`/`0x01510542`（Shadowmask 0 条、直接 `Dispatch` 0 条）；
     - 2 条 Enhanced Barrier `state 0x06`（`INDIRECT_ARGUMENT`）补丁：`0x04e3a7a0`（Sync `0x800 -> 0x880`: `EXECUTE_INDIRECT | COMPUTE_SHADING`）与 `0x04e3a846`（Access `0x200 -> 0x280`: `INDIRECT_ARGUMENT | SHADER_RESOURCE`），使 11 个消费者在 `ExecuteIndirect` 期间通过标准 PC Root SRV `t244` 读取间接参数槽尾组上限 `N` 完全符合 D3D12 Enhanced Barrier 规范且零额外屏障。
  3. **整删运行时护栏与审计代码**：彻底删除 `run_cs211_guard`、`CS_GUARD_EI`、`Cs211GuardPipe`、`Cs211ClScratch`、`cs211_guard_pipe`、`cs211_scratch`、`cs211_fallback_scratch`、`fold_1d_4x`、`over_65k_content`、`need_ei_guard`、`diag_safe_indirect`、`diag_r204_audit`（整文件）、`Z_EI_GUARD_DISPATCHES`、`note_ei_guard`（全 `runtime/` 14 符号 grep = `0`），在 `cmdlist.rs` 中仅保留纯原生 PC Root SRV `slot 244`（`ei_arg_slot_va = arg_va + (arg_off & !0x1F)`）直绑 + `cl.ExecuteIndirect` 直发；`bridge_guard` `run_cs211_guard: 4 -> 0`、桥特征标记总数 `9 -> 5`、R2 剩余 `5 -> 4`。
  4. **拆后验收全通过（隐藏桌面 `WinSta0\gta6-bench`）**：WARP 75s Debug+GBV（`ExitCode=0`, `Frame #2040`, `d3d12_errors=0`, `EXECUTEINDIRECT_INVALID_DISPATCH_PARAMETERS=0`）与 RX 9070 四路线（`city_walk`/`coast_walk`/`drive`/`newgame`，PRE/POST HC `0.01–0.12ms PASS`、0 TDR / 0 `DeviceRemoved` / 0 `0xC0000005` / `d3d12_errors=0`、四张 2560×1440 稳态截图目检无异常且 `magenta=0`、`newgame t51.0s` vs R34 `PSNR=35.83dB / MAE=1.24`、vs R35 `31.85dB / 3.26`、vs Xbox `25.25dB / 5.11`、运行时搬运量与 `fg_fresh_pso` 全 0）。
- **拆后保留的两项明确观察项**（详见文末第 36 轮观察项）：① 4K（2160p）下 `SR_buf_B_* + 0x40`（`sr_tracing` / `sr_denoising:CS_TemporalResolve2_Water`）`8×8` 全屏瓦片数 `129,600 > 65535` 风险；② 四路线从未执行的 14 个 `CS_FinalGather_*` 变体未做投机改写。

---

## OI-012：[已解决 `c1f07aa`] 跨队列 `Write64BitValue` / `WaitOnAddress` 原生化 —— 彻底删除 `split_compute_cl_for_wait` 与全部 VB/IB/管线影子状态（`split_compute_cl_for_wait: 2 -> 0`、`vb_views/ib_view: 11 -> 0`）

- **发现与核查阶段**：2026-12-08 第二轮删桥第 3 步（`tag: pre-native-cmd-and-sync`，对应 [REMAINING_BRIDGE.md](file:///<workspace>) **R2-06**）；2026-12-12 第 3 轮 `7d4ee6f` 与第 4 轮曾将其扩大至 Direct CL 与 VB/IB 镜像（登记为 `BD-016`）；**2026-12-12 第 5 轮第一阶段提交 `c1f07aa` 彻底拆除**。
- **已完成的分配处原生化（`WV_FENCES: 2 -> 0`）**：
  - 全 `.text` 交叉引用证明 `sga::CrossQueueSyncPoint` 拥有全 EXE 唯一的虚表 `0x061ece48`（仅在 `0x015de013` 引用）、唯一的分配函数 `0x015ddff0`（`0x015ddff9: mov ecx, 0x58`）、唯一的创建入口 `0x015ddf70 -> 0x015ddfa0`（41 处调用点）与唯一的虚析构 `0x056a6e40`（`0x056a6e76: mov edx, 0x58`）/ `0x024892b0`。
  - 通过 `pe_relinker` 构建期将对象分配与释放尺寸从 `0x58` 扩至 `0x60` 字节（`0x015ddff9`、`0x056a6e76`），在 `0x015ddf85` 分配时当场创建真实 PC `ID3D12Fence*` 存入内联槽位 `[sync_obj + 0x58]`，在 `0x056a6e63` / `0x024892b8` 析构时经 `retire_com` 延迟释放并归还 `0x024892d0` 128 槽空闲链表，在跨队列等待点 `0x04e39e69`（Gfx）与 `0x05207f19`（Comp）直接以 4B NOP 保留 `rdx = sync_obj` 传入同步点对象，**整套删除 `WV_FENCES` 哈希表、`wv_get_or_create_fence`、`wv_lookup_fence` 与 `rec_sig == 0` 跳过 `Wait`**。
- **第 5 轮第一阶段彻底原生化拆除（`c1f07aa`，`BD-016` 与 `OI-012` 同步清零）**：
  - 反汇编 `sga::SubmissionThread`（`0x02481ef0..0x02482244`）与 RAGE 命令上下文状态机证实，RAGE 提交链原生支持多节点有序排队，引擎自带原生 `CloseCL` 与 `EnsureOpenCL`（新开命令列表时引擎按自身脏位重绑描述符堆、视口、剪裁、拓扑、混合因子、模板参考值、RTV/DSV 与 VB/IB，无需任何运行时影子状态重放）。
  - 在 `cmdlist.rs` 将 `cl_signal_sync_rage`（`0x006c6630`/`0x007d2150`）与 `cl_wait_sync_rage`（`0x02484ad0`/`0x0248ff40`）改写为调用 RAGE 原生 `CloseCL` 并向提交链追加原生节点 `NODE_TYPE_NATIVE_SIGNAL (type=4)` / `NODE_TYPE_NATIVE_WAIT (type=5)`，在 `sga::SubmissionThread` `0x02482217` 挂载 `gta6_native_queue_sync_node` 按节点顺序原生执行 `ID3D12CommandQueue::Signal` / `Wait`；
  - 整段删除 `split_compute_cl_for_wait`、`split_cls`、`vb_views`、`vb_bound_mask`、`ib_view`、`wv_signals`/`wv_waits` 延迟队列表及 7 个冗余命令列表转发导出（`cl_blend_factor`、`cl_stencil_ref`、`cl_set_ib`、`cl_set_vbs`、`cl_copy_buf`、`cl_copy_res`、`cl_copy_tex_x`），单步净减 `-725` 行，`bridge_guard` 标记清零（`grep = 0`），经 75s WARP Debug+GBV 门禁与 RX 9070 真卡全套回归验收通过。

---

## OI-013：[已离线消除并删除运行时指纹桥] 离线全量 PC 线性转换 7 个含纹理 RPF9 归档 + 构建期改写 EXE 直读 PC 纹理（`compute_xbox_tex_fast_key: 2 -> 0`、`stage_linear_fallback: 2 -> 0`，桥特征标记 `19 -> 15`）

- **发现与解决阶段**：2026-12-08 第二轮删桥记入 `OI-013`；2026-12-09 阶段一（前置标签 `tag: pre-native-pc-textures`）完成全量离线 PC 归档转换、构建期 EXE 改写与运行时指纹桥删除。
- **离线资产转换与构建期 EXE 改写实施**：
  1. **原始 Xbox 文件 100% 只读保护**：全量审计 `<local-assets>` 下全部 22 个 `.rpf` 归档，确认仅 7 个归档（`textures.rpf` `4,604` 张、`data.rpf` `12,904` 张、`pack/story000_restofworld/story000_restofworld.rpf` `51` 张、`pack/shared_minigame000/shared_minigame000.rpf` `635` 张、`pack/core_restofworld/core_restofworld.rpf` `357` 张、`pack/story000/story000.rpf` `3,700` 张及 `levels.rpf`）含内嵌 `grcTexture`（其余 15 个 `.rpf` 为 `0` 张；57 个 `.ttpf` 此前已 100% 离线解块标记 `ETPF_PC_LINEAR_MARKER = 0x50`）。修正 `tools/rpf9_cooker` 对混合 `TBL_FILES + TBL_RSC + TBL_ENC` 归档（`data.rpf`）的逐条目保留加密数据与 BCn 对齐 mip 尺寸计算，从只读原盘转换写入全新临时文件 `.pc_tmp`、先断开 `assets/*.rpf` 的 NTFS 硬链接再原子重命名安装，原盘文件字节与时间戳 100% 未动。
  2. **构建期改写 RPF9 签名校验唯一调用点 `0x008ec22c`（`0x028ce530` 原样保留于 HC-1）与修复 `SW_64KB_D` `.ttpf` `Case 3` 拦截**：全 `.text` 扫描证实 `0x028ce530`（RSA-2048 校验，无返回真假以外的任何副作用）在全 EXE 仅有唯一调用点 `0x008ec22c`（位于 `0x008ec210` TOC 挂载入口），`0x028ce530`、`0x006bd040`、`0x008ec350` 与 `0x00c63230` 全部保持原样且受 HC-1 硬保护；`rpf9_cooker` 在构建期对每个重打包 PC 归档（含顶层与嵌套 `.rpf`）按原 RSA-2048 覆盖的完全相同 4 段 TOC 字节区间（`0x01fb2380`：`toc[0x00..0x10]`、`toc[0x18..sig_off]`、`toc[sig_off+0x100..sz2]`、`toc[sz2..sz1]`）离线生成静态 SHA-256 清单 `pc_rpf9_signatures.tsv`；`pe_relinker` 仅改写 `0x008ec22c` 调用 `gta6_native_rpf9_verify_toc_or_rsa`——清单内归档现场计算同区间 SHA-256 比对（不一致返回失败拒绝挂载并写日志），不在清单内的原始归档照常调用未改动的 `0x028ce530` RSA-2048 校验；同时在 `image.rs` 将 `Case 4` 移至 `Case 3` 之前并在 `tex_stream_alloc_info` 识别 `SW_64KB_D`（`Swizzle(10)`）与 `PC_COOKED_LINEAR_FLAG`，修复全包 `39,283` 张 `SW_64KB_D` `.ttpf` 纹理此前被建成 0 映射空稀疏资源的问题。
  3. **删除运行时桥代码**：从 [tex_cooked.rs](file:///<workspace>) 整套删除 `RpfTexSidecar`（`rpf_textures_pc.pak` / `rpf_textures_fast.idx`）、`compute_xbox_tex_fast_key`（`2 -> 0`）、`lookup_sidecar_pc_linear`、`extract_sidecar_idx`（消除渲染线程二次 Zlib 解压）与 `stage_linear_fallback`（`2 -> 0`），`bridge_guard` 桥特征标记从 **`19` 降至 `15`**，未转换分块纹理 fallback 次数降至 **`0`**。

---

## OI-014：只读资产驱动的 PSO Stream `topology_type == 19`（Xbox `RectList`）与离线预生成 `RectList` GS 挂载识别（0 处桥标记）

- **发现与核查阶段**：2026-12-08 第二轮删桥第 2～3 步（对应 [REMAINING_BRIDGE.md](file:///<workspace>) **R2-10**）。
- **已删除的上游与运行时转换**：
  - 第 29 步已删除 [pipeline.rs](file:///<workspace>) 与 `pso_prewarm` 中的 `pc_dxgi_format` 格式转换；
  - 第 30 步已在 EXE 唯一 `IASetPrimitiveTopology` 调用点 `0x0003258a` 构建期静态将 `D3D_PRIMITIVE_TOPOLOGY_RECTLIST (17)` 改写为 `D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST (4)`，并删除 `cmdlist.rs` 运行时 `if topo == 17` 分支。
- **PSO Stream 中保留 `topology_type == 19` 识别的技术原因**：
  - PC D3D12 硬件光栅化器无 Xbox 3 顶点屏幕对齐矩形原语（`RECTLIST`）；离线着色器编译器 `gfx10_dxil` 已在离线编译 `assets/shaders.dxil.pak` 时为所有全屏 3 顶点矩形 VS 预编译了配套离线 Geometry Shader（输入 `triangle` 3 个角点、输出 `TriangleStream` 2 个三角形补齐第 4 顶点）。
  - 在 `0x02479de0`（`gta6_native_pso_create_stream_rage`）解析 RAGE 渲染 pass 产出的 PSO Stream 时，同一个全屏 VS 既可能被普通三角形 pass（`topology_type == 3`，不得挂载 `RectList` GS）使用，也可能被矩形后处理 pass（`topology_type == 19`，必须将 `PrimitiveTopologyType` 设为 `D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE` 并自动挂载离线 `rect_list_gs_for_vs` GS）使用。若在上游把 `19` 提前抹为 `3`，将丢失“是否挂载离线 `RectList` GS”的区分位；且全部 `80,823` 条 Gfx/Mesh PSO 均已 100% 离线预热进 `assets/pso_cache_v3.bin`（3D 稳态 `fg_fresh_pso = (0,0,0)`，每帧执行 `0` 次）。

---

## OI-015：`SamplerDescriptorHeap` 6 个 `sga_filter=0x0000` 采样器（`slot 1 / 2 / 4 / 6 / 83 / 104`）在构建期 `0x012b96b0` 与 `larp v1.3.0` 之间的 `POINT` vs `ANISOTROPIC(MaxAniso=1)` 差异（暂不修改，待 `larp` 参考图后定）

- **发现与核查阶段**：2026-12-09 `GTA6_DIAG_SAMPLERS=1` 采样器逐字段对照（`1b6b2af`，完整报告见 `build/sampler_diff_larp_v130.md`，对照目标 `larp` `release/amd-v1.3.0` `5abf5e33`）。大世界 3D 共创建 54 种采样器，其中 48 种（含主角皮肤 draw 使用的 `Sampler[75]` 与 `Sampler[82]`）100% 一致，仅以下 6 个槽位的 `Filter` 字段不同。
- **游戏原始 36B 输入（RAGE `sga::SamplerDesc`，位于 `0x075b1ee8 + slot * 36` 经 `0x012b9680` 处理后送入 `0x012b96b0`）与原版 108B 主机采样器中间值**：
  - 6 个槽位共同特征：`+0x0a u16 sga_filter = 0x0000`，`MipLODBias = 0.000`，`MaxAnisotropy = (raw[8] & 0x1f) = 1`，`ComparisonFunc = 1 (NEVER)`，`MinLOD = 0.00`，`MaxLOD = 12.00`；原版 `0x012b96b0`（`0x012b96e5..0x012b97f5`）由 `and eax, 4; cmp eax, 1; adc esi, 1` 产出的 108B 主机结构字段均为 `w[1]=MagFilter=2`、`w[2]=MinFilter=2`、`w[3]=MipFilter=1`、`w[5]=Mode=0`、`w[13]=MaxAnisotropy=1`、`w[16]=ComparisonFunc=1`。
  - 逐槽位原始 36B 十六进制输入与寻址模式：
    1. `slot 1`：`000101010000000001010000000000000000000000000000000000000000000000004041` — `Addr=(WRAP, WRAP, WRAP)`，`Border=(0,0,0,0)`，`aniso_byte=0x01`
    2. `slot 2`：`000101030000000001010000000000000000000000000000000000000000000000004041` — `Addr=(WRAP, WRAP, CLAMP)`，`Border=(0,0,0,0)`，`aniso_byte=0x01`
    3. `slot 4`：`000303030000000001010000000000000000000000000000000000000000000000004041` — `Addr=(CLAMP, CLAMP, CLAMP)`，`Border=(0,0,0,0)`，`aniso_byte=0x01`
    4. `slot 6`：`000202030000000001010000000000000000000000000000000000000000000000004041` — `Addr=(MIRROR, MIRROR, CLAMP)`，`Border=(0,0,0,0)`，`aniso_byte=0x01`
    5. `slot 83`：`530404040000000001010000000000000000000000000000000000000000000000004041` — `Addr=(BORDER, BORDER, BORDER)`，`Border=(0,0,0,0)`，`aniso_byte=0x01`
    6. `slot 104`：`680404040000000021010000000000000000000000000000000000000000000000004041` — `Addr=(BORDER, BORDER, BORDER)`，`Border=(0,0,0,0)`，`aniso_byte=0x21`（`bit 5` 为全局 LOD bias 标记位，低 5 位 `MaxAniso=1`）
- **双方给出的 52B PC `D3D12_SAMPLER_DESC`**：
  - **我们（`442e754` 构建期重写 `0x012b96b0`）**：`Filter = 0x000 (D3D12_FILTER_MIN_MAG_MIP_POINT)`，`MaxAnisotropy = 1`（其余 `AddressU/V/W`、`MipLODBias=0.0`、`ComparisonFunc=1(NEVER)`、`BorderColor`、`LOD=[0.00..12.00]` 与 `larp` 完全相同）。
  - **`larp v1.3.0`（`5abf5e33`，`crates/larp-gpu/src/sampler.rs:31-51`）**：`Filter = 0x055 (D3D12_FILTER_ANISOTROPIC)`，`MaxAnisotropy = 1`（在 PC D3D12 中 `ANISOTROPIC` 配合 `MaxAnisotropy=1` 实际执行三线性过滤）。
- **两种解释**：
  1. **解释一（RAGE `sga_filter` 直接使用标准 `D3D12_FILTER` 编码，`larp` 把主机枚举值 `2=POINT` 误判进 `>= 2` 各向异性分支）**：RAGE 36B 输入中 `+0x0a u16` 的全部取值（`0x0000`、`0x0014`、`0x0015`、`0x0055`、`0x0095` 等）与标准 D3D12 `D3D12_FILTER` 位编码一一吻合；原版 `0x012b96b0` 将 `bit == 0` 编码为主机枚举 `2`（`POINT`）、`bit != 0` 编码为 `1`（`LINEAR`）、`bit 6 != 0` 编码为 `3`（`ANISO`），而 `larp` `sampler.rs:32` 写了 `let is_aniso = self.mag >= 2 || self.min >= 2;`，将 `2` 与 `3` 一并映射成 `0x055 (ANISOTROPIC)`。按此解释，游戏本意即为点采样 `MIN_MAG_MIP_POINT`。
  2. **解释二（以实机画面对齐为唯一标准，未拍到 `larp v1.3.0` 参考图前不单凭静态反汇编定论）**：`larp v1.3.0` 已经过大量玩家实机画面检验；在拿到官方 `larp v1.3.0` 同位置实机参考画面并核对引用 `slot 1/2/4/6/83/104` 的具体渲染通道效果前，不能单凭反汇编断定哪一侧在画面上正确。
- **当前处理结论**：`#58b`（`build/ped_decor_forensics_58_cb0/forensic_report.txt`）已确认这 6 个槽位**不在主角皮肤 draw（`PS_DeferredPedTexturedNC_b1a27fc2`，仅用 `Sampler[75]` / `[82]`）上，与主角背部横纹无关**。当前保持 `0x012b96b0` 不改，待取得官方 `larp v1.3.0` 参考图后再行定夺。

---

## OI-016：RAGE 静态世界/室内流送 `core_bvh4.rpf`（`Rehydrate`）与静态/动态网格 BLAS 几何输入采用 Xbox 专有格式（`IndexFormat = 53` Meshlet 压缩索引、`StrideInBytes | 0x8000` 双面绕序位、`VertexFormat = 16` `-32B` 头量化坐标）且与光栅/GI 材质着色器共用原始缓冲

- **发现与取证阶段**：2026-12-10 原生光追 GI（`tag: pre-native-rt-gi`）前置设计与全路径反汇编取证（参见 [RT_NATIVE.md](file:///<workspace>) §2.3.5）。
- **静态反汇编与只读原盘归档审计证据**：
  1. **静态世界与室内 BLAS 不调用实时 `Build`，而是流送 `core_bvh4.rpf` 预烘烤 Xbox RDNA2 BVH4 树调用 `RehydrateRaytracingAccelerationStructureBatched2X`**：
     - 只读原盘 `rpf9_cooker audit` 实测：`pack/core_bvh4/core_bvh4.rpf`（磁盘 `7.91 GB`，`1,286` 个嵌套归档，另加 `shared_minigame000_bvh4.rpf` `59.1 MB`）包含 **`293,938` 个专有 BVH4 RSC 资源**（`Ver 15 = 249,207`、`Ver 17 = 22,430`、`Ver 16 = 22,301`），解压后 Graphics 段总计 **`129.87 GB`** 的预烘烤 Xbox RDNA2 BVH4 二进制节点树。
     - 流送进 `vmem` 后，RAGE 在 `0x0029206b..0x00293700` 调用 `0x00acfb70`（`rt_make_blob_bvh_record`）排队至 `RehydrateRaytracingAccelerationStructureBatched2X`（`0x00fe5573`、`0x02490bce`、`0x02490d81`），在流送页原地修补相对指针并将 `vmem` 地址写入 `[drawable_bvh + 0x20]` → TLAS `AccelerationStructure`（`0x0007586d`），流送卸载时直接丢弃 `vmem` 页而不调 `0x00bfafb0`（`xmem_free_bvh`）。
     - PC D3D12 硬件加速结构（`D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE`）是各厂商/各版本显卡驱动私有的不透明 GPU 显存结构：既不存在 `Rehydrate` Xbox BVH4 的接口，也不存在跨显卡通用的离线预编译 PC BLAS 磁盘格式（`SerializeRaytracingAccelerationStructure` 产物含驱动私有 `DriverMatchingIdentifier` 且仍需在运行时经 GPU 命令列表反序列化）。因此 PC 原生路径必须在流送加载期分配原生 `DEFAULT` 加速结构槽位（把真实 PC GPU VA 存入 `[drawable_bvh + 0x20]`，0 地址映射表），并从 Drawable 原始三角形几何（`[blob_rec + 0x28]`）调用原生 `BuildRaytracingAccelerationStructure`。
  2. **全部静态与动态 Mesh-Shaded Drawable 的 BLAS 几何构造函数 `0x04ee0430`（`xmem_bvh_title_geometry_from_drawable_q`，全 EXE 共 10 个调用点）输出 PC D3D12 不支持的 Xbox 专有几何格式**：
     - **`IndexFormat = 53`（`0x35`，Xbox Meshlet 压缩连接流）—— 静态与动态 BLAS 全部命中**：
       - 在 `0x04ee04e1..0x04ee0500`，当传统 IB `[rdi + 0x10] == NULL` 且 Meshlet 压缩缓冲 `[rdi + 0x40]` 有效时，**无论 `r9b`（`own_format`）为 `1` 还是 `0`**，`0x04ee04fc` 一律写入 `mov byte ptr [rsi + 0x19], 0x35`（`IndexFormat = 53`），并将 `IndexBuffer` 指到 Meshlet 缓冲（16B `Group` 头 + `nv` 个 `u16` 局部→全局顶点映射 + `nt` 个 `10+10+10` bit 局部三角形索引三元组）。
       - 这不仅覆盖 **2 处静态 RSC8 Drawable 调用点**（`0x00292ed9`、`0x00292f06`，传 `r9b = 1`），还覆盖 **全部 8 处每帧动态 GPU 蒙皮/变形角色、车辆、布料、破坏网格调用点**（`0x006aaf43`、`0x032679a2`、`0x03269215`、`0x0326a4cd`、`0x04edfd52`、`0x0515fe8f`、`0x0536e233`、`0x05575eee`，均传 `xor r9d, r9d` 即动态 `R32G32B32_FLOAT` 变形顶点缓冲 + 静态 RSC8 `IndexFormat = 53` Meshlet 索引缓冲）！
       - 此外，对双面材质拆分出的背面几何（`0x00292f0f: or byte ptr [r12 + rsi], 4`），`0x00acfcf9..0x00acfd9f` 将 `VertexBuffer.StrideInBytes` 或上 **`0x8000`（bit 15）** 指示 `XboxBvhBuilder.dll` 交换三角形第 `0` 与第 `2` 顶点；而 PC D3D12 仅允许 `IndexFormat ∈ {0, 57(R16_UINT), 42(R32_UINT)}`（传 `53` 立即报 `E_INVALIDARG`），并会把 `StrideInBytes | 0x8000` 当作 >32 KiB 的顶点步长越界读取。
     - **`VertexFormat = 16`（`0x10`，Xbox 8B `24+24+16` 位整数量化坐标 + `vb_ptr - 32` 负偏移 32B 缩放/平移头）—— 全部静态世界/室内 Drawable 命中**：
       - 在 `0x00292ed3` / `0x00292f00`（`r9b = 1`）走入 `0x04ee0515..0x04ee0529`，从 `[vb_decl + 0x104]` 写入 `VertexFormat = 0x10`、`StrideInBytes = 8`，反量化参数 `(float3 offset, u32 axis_mode, float3 scale)` 存放在 RSC8 页内 **`vb_ptr - 32`** 处；
       - PC D3D12 中 `DXGI_FORMAT(16)` 是二维浮点 `DXGI_FORMAT_R32G32_FLOAT`（`Z = 0` 且无 `-32B` 头），且 `sga::Buffer::Init`（`buffer.rs:1410`）仅把 `[vb_ptr .. vb_ptr + byte_size)` 上传进 GPU `DEFAULT` 缓冲。
     - **原 RSC8 缓冲不可原地覆盖，且图元/绕序须 1:1 严格对齐**：
       - 只读原盘 `levels.rpf`（磁盘 `84.26 GB`，含 `162,399` 个 `Ver 2` `#dr`、`50,802` 个 `Ver 3` `#dd`、`22,379` 个 `Ver 4` `#ft`，解压 Graphics 段 `108.82 GB`）、`story000.rpf`（`19.17 GB`）、`packs.rpf`（`4.58 GB`）中的原始 8B `vb` 与 Meshlet `packed` 缓冲被全部光栅化 `MS_*`/`VS_*` 着色器及 GI 材质求值着色器（`T4 + 0x260`，按 `CommittedInstanceContributionToHitGroupIndex() + CommittedGeometryIndex()` 与 `CommittedPrimitiveIndex()`、`CommittedTriangleBarycentrics()` 插值 UV/法线）直接读取，不能原地替换，且 PC BLAS 的 `GeometryIndex`、`PrimitiveIndex` 与三角形三顶点顺序必须与 `IndexFormat = 53` + `Stride | 0x8000` 完全一致。
- **架构合规判定（[AGENTS.md](file:///<workspace>) §1 vs §2）**：
  - `larp`（`crates/larp-gpu/src/rt.rs:3026-3089, 3840-3988`）在每次运行时 `Build` / `Rehydrate` 时拦截 `IndexFormat = 53` 与 `VertexFormat = 16`，从 CPU 读 `[vb_cpu - 32]` 并派发 `DECODE` / `POSITIONS` 计算着色器实时解码为临时 `R16_UINT` / `R32G32B32_FLOAT` 缓冲，再用 `MAP` + `INSTANCES` 二分查找着色器运行时翻译实例里的 Xbox BLAS 地址。
  - 按 `AGENTS.md` §1 口诀（“运行时收到 Xbox 格式/地址，再把它转换成 PC 的东西——就是桥”）：
    - **地址与实例侧已可 100% 零翻译原生化**：通过构建期替换 `0x056abf90`/`0x00bfafb0` + 流送加载期向 `[drawable_bvh + 0x20]` 直存真实 PC `DEFAULT` BLAS GPU VA + 构建期改 `0x055aceff` 掩码，**完全不需要 `MAP` 地址表与 `INSTANCES` 实例地址翻译着色器**；21 个 GI 着色器也可 100% 离线翻译为标准 DXIL `RayQuery`（且 `0 / 21` 读叶节点顶点，无需 `R-04` 旁路缓冲）。
    - **唯独几何缓冲侧（`IndexFormat = 53`、`Stride | 0x8000`、`VertexFormat = 16` `-32B` 头）**：若不离线转换 `.rpf` 资产，在运行时（流送加载或建 BLAS 时）把 Xbox `format 53 / 16` 解码为 PC `R16_UINT / R32G32B32_FLOAT` 属于**运行时 Xbox→PC 格式转换**。
- **已实施的方案 A 离线转换 + 构建期 EXE 改写结果（`0757c84`、`e2a310c`、`bcfe4c9`）与剩余 PC D3D12 硬件架构边界**：
  1. **已完成（0 运行时几何格式解码、0 运行时构建路径修正）**：
     - 全量离线转换 7 个 `.g6rg` PC 原生 DXR 几何侧车（`1,440` 个归档、`4,336,695` 个几何体，`44.95 GiB`，带 `pc_rt_geom_signatures.tsv` SHA-256 校验），将全部静态/动态 `IndexFormat = 53` Meshlet 压缩连接流离线预解码为标准 PC `DXGI_FORMAT_R16_UINT (57)` 索引（含 `0x8000` 双面翻转副本），并将全部静态 `VertexFormat = 16` `-32B` 头量化坐标离线预解码为 `DXGI_FORMAT_R32G32B32_FLOAT (6)` 顶点缓冲；
     - 在 `gta6_native_bvh_geom_from_drawable`（`0x04ee0430`）将 `swap_delta = ib_swap_va - ib_norm_va` 存入 `compact_geom + 0x04`，通过 `pe_relinker` 构建期改写 `0x00acfd7a`、`0x000756d2`、`0x0007573b`（`StrideInBytes & 0x8000` 处直接加上 `swap_delta` 并清零 bit 15）与 `0x04ee2a9f`（预构建 `Transform3x4` `u64::MAX -> 0x10` 合法非空哨兵），并在 `bcfe4c9` **整套删除 `dxr.rs` 构建路径中的 `ib_norm_to_swap` 地址表、`lookup_swapped_ib`、`sanitize_blas_geoms`、`Flags & 0x3F`、`PERFORM_UPDATE` 降级、`is_valid_gpu_va_range` 扫描、`ARRAY_OF_POINTERS` `Vec` 重排、`built_as` 表与静默跳过**；
     - 全部 `59 / 59` 个固定视图光追着色器已在 `e2a310c` 100% 离线翻译为标准 DXIL `RayQuery` + 原生 `DEFAULT` 堆 `R-04` 元数据（`t243` `BlasGeomMetaArena`、`t244..t247` `InstMetaRing`）。
  2. **剩余 PC D3D12 硬件规范边界（无需运行时格式翻译，仅记录架构差异）**：
     - PC D3D12 加速结构（`RAYTRACING_ACCELERATION_STRUCTURE`）为显卡驱动私有的不透明 GPU 显存结构，不存在跨 GPU / 跨驱动版本通用的离线预烘焙磁盘 BLAS 二进制格式，故对原 Xbox `core_bvh4.rpf` `Rehydrate` 路径在构建期改写 `0x00291a97` / `0x032631b2` 走引擎自身的无预烘焙分支，在流送加载期直接从离线 `.g6rg` 原生 PC 三角形缓冲调用 `BuildRaytracingAccelerationStructure`（稳态每帧静态全量构建仅 `0.01/f ≈ 0.000 ms`）。

---

## OI-017：PC DXR 1.1 不透明加速结构无叶节点原始三角形顶点暴露导致离线 `RayQuery` 需 `R-04` 旁表（`t243`/`t244..t247` 与 `sys_raw_srv_for_pc_buffer_va`，`bridge_guard` 2 处标记）

- **发现与建账阶段**：2026-12-12 第 5 轮第一阶段全量桥审计（[BRIDGE_INVENTORY.md](file:///<workspace>) §2），原未建账于 `OPEN_ISSUES.md`，现正式建账。
- **硬件与着色器约束**：Xbox Series 部分 RDNA2 光追着色器（如 `sr_tracing` 反射、`rtdirectionalshadows`、`GpuParticleCollision`）在命中三角形后直接用 `global_load_*` 从 BVH4 叶节点读取命中三角形的 3 个原始顶点坐标以计算几何法线与精确命中位置；而 PC D3D12 DXR 1.1（SM 6.6 `RayQuery`）加速结构对着色器完全不透明，不提供 `CommittedTriangleVertices` 指令。因此离线着色器编译器在 `e2a310c` 生成了标准 `RayQuery` + `R-04` 旁表查找（`t243` `BlasGeomMetaArena`、`t244..t247` `InstMetaRing`）。
- **第 5 轮已消除的运行时查找与剩余部分**：
  - `500bb98` 已彻底删除 `tlas_write_instance_desc` 中的 `buffer::gpu_va_for_cpu_upload_ptr` CPU→GPU VA 范围扫描（`0x0007586d` 改直传 `map_ctx` 读取 `[[map_ctx+0x30]+0x38]` 真实 PC GPU VA，`grep = 0`）；
  - `2169cee` 已彻底删除 `BD-011` `RageBatchedRtasDesc2` 批量壳；
  - 剩余：`dxr.rs` `gta6_native_cl_build_rtas` 仍调用 `buffer::sys_raw_srv_for_pc_buffer_va`（`bridge_guard` 2 处标记）根据 VB/IB GPU VA 反查其系统堆尾 `R32_TYPELESS` SRV 槽索引，并维护 `BLAS_META_OFF_MAP`。后续原生化方向是在 `sga::Buffer::Init` / `.g6rg` 几何对象内直接存放系统 SRV 槽索引，彻底消除运行时 GPU VA 范围查找。

---

## OI-018：`BIG0` 动态常量缓冲绑定（`0x04da8e40` / `0x04e6cdf0`）交接版仍有 `resolve_cbv_base_off`（3 处标记）

- **发现与建账阶段**：2026-12-12 第 5 轮第一阶段全量桥审计（[BRIDGE_INVENTORY.md](file:///<workspace>) §2），正式建账。
- **实码证据**：[big0.rs](file:///<workspace>) 中 `gta6_native_set_big0_cbv_gfx`（替 `0x04da8e40`）与 `gta6_native_set_big0_cbv_comp`（替 `0x04e6cdf0`）每次绘制调用 `resolve_cbv_base_off`（`bridge_guard` 3 处标记），在运行时判断传入指针落在 `BIG0` CPU 映射区、`BIG0` GPU VA 区还是非 `BIG0` 区（回退写 NULL Raw SRV）。
- **第 6 轮证据**：`0x04da8e30 / 04e6cdc0` 分别有 15 / 6 个直接引用。下层从 `[075df140]` 取映射基址算偏移，4 处内联 CBV 写入已有资源和偏移。候选 `7c40876` 删除歧义判断与空视图兜底。#01 市区通过，但组合候选 #13 未过性能门槛，因此交接未纳入，需单独复验。

## [已修复 `9346079`] 水面方块彩色光点（第 11 轮暂停，第 15 轮 2026-12-14 修复）

- **修复提交**：`9346079`（类别：原生后端，2026-12-14 第 15 轮）。
- **根因**：pass 103 半分辨率水体体积光纯 UAV 纹理 `#146`（1280×720、`R11G11B10_FLOAT`，写入者 `water_shading:CS_TransmissionVolumetrics_Tiled_LocalLights_ff333313_Wrapped` `7099a57f`）在 RenderGraph Tier 2 统一别名堆上与任意 `ALLOW_RENDER_TARGET` 纹理（默认布局下为 `#610`，第 11 轮 `r11_14_class` 布局下为 RT+UAV `#192`）发生显存重叠时，即便具备完整跨队列 fence 串行化、`DISCARD` 激活屏障与激活清零，仍在写入后残留 `8×4`（128 B 硬件压缩/DCC 块粒度）坏值（如 `(12672, 60416, 448)`），经 `#148` 合成与 TAA 后放大为水面/远岸方块彩块。核对 `7099a57f` 确认第 9/12 轮未改变该 CS 语义（第 15 轮 `SARC0000` 固定机位修前仍稳定复现 `35/0、36/0、56/0`）。
- **原生修复与验证**：在 [rg_pool.rs](file:///<workspace>) 中将 Tier 2 RenderGraph 别名池的 RT/DS 纹理独立放入标准 `D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES` 堆（桶 2），缓冲与非 RT/DS 纹理（含 `#146`）继续在 `D3D12_HEAP_FLAG_ALLOW_ALL_BUFFERS_AND_TEXTURES` 堆（桶 0）内混用复用（`placed=641/641`，别名池由 704 MiB 增至 744.1 MiB，仍较未别名 3,375.6 MiB 节省 2,631.6 MiB；不按显卡厂商分支、零桥、无钳位）。WARP 75s Debug+GBV 零错误；真卡 `SARC0000` 双机位修前 3 次（`r15_06..08`：`35/0、36/0、56/0`，合计 127 块）→ 修后 3 次（`r15_19..21`：`0/0、0/0、0/0`，120/120 帧全部 0 块；对照图 [water_pre_vs_post.png](../../build/runs/r15/water_pre_vs_post.png)），且 `r15_25_water_reg` 岸边/桥面/浅水/深水四站均无异常。详见 PROGRESS 第 15 轮。

## 第 12 轮：NVIDIA 实机待朋友反馈（2026-12-13）

- **wave32 语义与同步**：两包各 25,899 个 DXIL 校验通过。离线结构和 CPU 模型不代表 NVIDIA 执行结果。按纠偏停止 #01，取消 AMD 强制 wave32 回归和差分。朋友若遇到错贴或卡死，按着色器名、首帧和 DRED 查跨半波交换、组屏障及 LDS 原子分配。
- **NVIDIA 驱动与 PSO**：`0x001ABC0F` 是未经本项目实测的私有 DRS 设置，读回成功不等于可容纳全部管线。朋友的机器需回传实际能力、DRS 结果、83,611 个预热目标的失败数、进入 3D 后的现编键及 DRED。若出现 DeviceRemoved，停止重试并保留反馈包。
- **安装链路**：已测中文空格路径、输入错版拒绝、离线清单与反馈归档。按纠偏不在本机做整包安装实测，朋友用自己的原件转换一份所选 wave 包，回传 Logs.cmd 的 ZIP。水面问题仍按第 11 轮暂停，实验代码仅在 `sparkle-r11-wip` 保留。
- **AMD 本轮记录**：#03 的持久池不足已由 `95dd80d` 修复，#04～06 均进 3D 正常退出。#05 市区 t_settle 2～32 s 平均 32.67 ms，917 帧中 167 帧 >50 ms，慢于第十轮合并 21.60 ms。仅记录，不从这一次数据判因，见 [PROGRESS](PROGRESS.md#最终交付6feeedf)。

## 第 6 轮再审：可改写的调用关系（2026-12-12）

本节优先于上面的历史判断。下列方案没有被证明不可行；不能从 PC API 限制推出运行时转换不可删除。候选 `12e4371` 的证据见 `PROGRESS.md`，部署代码为 `2169cee`。

| 项目 | 证据与实际边界 | 下一步 |
|---|---|---|
| OI-009 | `D3D12_RESOURCE_FLAGS` 的 ALLOW_DEPTH_STENCIL 与 ALLOW_UNORDERED_ACCESS 互斥。分配处已分开资源，但 `mem_support.rs:573` 切自用堆，着色器写 SV_Depth，#11 仍 2 次/帧。仅分开建资源不会更新 DSV。 | 追踪 0x0248c283 的生产 pass、深度测试和采样读者；把深度输出改为图形 pass，或由后续读者直接消费分离平面。未改写消费者前不能删写回。 |
| OI-010 | **[已解决 `f7d84c3` + `e848a2e`]** 第 33 轮 D1 审计证实 `res_map` 三路兜底与 `0x04fd2980` 真 GPU VA 均 0 命中，唯一 `fb==0` 读回点 `0x01491356` 改直调 `gta6_native_img_alloc_cpu_readback_view`，`[0x04fd2940, 0x04fd2975)` 静态改 `mov rax, rcx; ret`，`big0_init`/`big0_shutdown` 闭环登记 `0x075df0e8` 进 `by_buf`，整删 `gta6_native_res_get_gpu_va` 导出与 `res_map` 三路兜底（失败清 `map_ctx` 并返 0）。 | 已闭环（75s WARP 完整 clean termination + RX 9070 6 路线 `res_map_unknown=0`、`fb=0`、水面与 `t51.0s` 回归帧正常）。 |
| OI-011 | **[已解决，2026-12-18 第 36 轮]** 离线改写 9 个生产者 CS（Shadowmask `7334bda1` 纯模式 B；GI/SR+Water/ProjDecal 8 生产者模式 A `+16` `AtomicUMax` 并隔离 `SR_buf_C`）+ 11 个消费者 CS（2D 折叠 + 原生 `t244` 尾组早退）+ `r2_04_patches.rs` 10 条 EXE 补丁（8 `arg_offset += 16` + 2 `state 0x06` Enhanced Barrier），整删 `run_cs211_guard`/`CS_GUARD_EI`/`fold_1d_4x`/`over_65k_content`/`diag_safe_indirect`（`bridge_guard` `4 → 0`）。 | 已闭环（WARP 75s Debug+GBV + RX 9070 四路线全通过；文末登记 4K `SR_buf_B_* + 0x40` 与 14 个未运行 `CS_FinalGather_*` 变体两项观察项）。 |
| OI-014 | 0x3258a 的补丁在执行时比较 17 并写 4；0x3257e/83 还处理 6、19。PSO 流另判 19。已有 217 个离线 GS，不能证明关联已离线。 | 找到所有拓扑写入者，将 PC 枚举、GS 索引和缓存键共同烘焙。`c83ebba` 仅去 CL 副本，不删除该转换。 |
| OI-017 | `sys_raw_srv_for_pc_buffer_va` 两处命中；DXR 查询并不提供原始顶点缓冲的描述符索引。`t243/t244..247`、BLAS_META_OFF_MAP 仍在。 | 将 slab SRV 索引和字节偏移直接写进几何元数据，覆盖压缩克隆、销毁和重用，再改离线命中着色器直读；单删查表会丢失几何映射。 |

R2-09：`.ttpf` 在 `0x051fbbae` 调 `0x003441f0`；`0x051fbbbb` 读 `[rsp+69]`，`0x051fbc35/3f` 对偏移与大小左移 4。仅替换成 `GetResourceTiling` 不会同步变更在盘页数据。R2-10：`NativePso` 中的根绑定、阶段和构建键都要移进构建期记录，不能只把指针强制转换为 COM。

---

## 第 24 轮：市区高速流送突发慢帧（33.3–51.65 ms，2026-12-16）

- **来源**：第 24 轮手测会话 `build/playtests/session_20261216_092539/mark_004_t414.0s_f25498/telemetry_30s.tsv`（30 s 窗口共 1,510 帧，22 帧 > 33.3 ms）。
- **已修复的 131.81 ms 尖峰**（`L1407`, `f=25394`）：并非流送本身，而是 `Play_User.bat` 默认开启 `GTA6_STUTTER_LOG=1` 时，`L1396`（`f=25383`, `51.65 ms`）触发 `mem_stats::log_stutter_mem_snapshot`，在 `GTA6_MEM_STATS=0` 下无条件派发 `STUTTER_BG_REFRESH` 后台线程调用 Win32 `HeapSummary()` 持有全进程堆锁 (`RtlLockHeap`) 约 376 ms，阻塞主线程 122.94 ms。已将 `STUTTER_BG_REFRESH` 门控到 `GTA6_MEM_STATS=1`，并将 `HeapSummary()` 门控到显式 `GTA6_MEM_STATS_HEAP_WALK=1`（默认关）。
- **剩余 21 帧（33.3–51.65 ms）**：均为市区高密度建筑群移动时的真实流送突发（如 `L1396 f=25383 51.65ms new_cooked=653 bg_rd_kb=8502.8`、`L278 f=24265 45.68ms new_cooked=264 bg_rd_kb=8356.8`、`L241 f=24228 38.62ms new_cooked=162 bg_rd_kb=3286.2`、`L144 f=24131 36.06ms new_cooked=286 bg_rd_kb=5204.6`），系单帧大量新建/重传贴图及主线程流送解压并发所致，留待后续流送与创建分摊优化。

---

## 第 28 轮：偶发静默闪退（待真机黑匣子现场捕获，2026-12-17）

- **状态**：**2026-12-18 第 33 轮补首趟 `r33b_suburb_walk` 已由黑匣子捕获完整现场（待单独专项修复，不混入 OI-010 拆桥轮）**：
  - **现场文件（完整保留，未覆盖）**：`build/runs/r33b_verify/r33b_suburb_walk/blackbox_exit-20261218-120852-31632.txt`、`crash-20261218-120852-31632.dmp`（657,857 B）、`gta6_native.log`、`gta6pc.log`、`healthcheck_pre/post.txt`（POST `0.01ms PASS`）。
  - **崩溃现场与 PDB 符号化栈**：`2026-12-18 12:08:52`，`t=76.172s`（`t_anc=34.54s`），`Frame #14389`，`PlayerPos=<-2290.895, -5567.033, 2.943>`，`tid=20252` 触发 `0xC0000005 (READ 0x0, RCX=0)`：
    `d3d12.dll+0x23bd <- D3D12Core.dll+0x60707 <- alloc::sync::Arc::drop_slow<gta6_native::pipeline::CompiledNativePso> <- gta6_native::pipeline::bg_materialize_worker [runtime/native/src/pipeline.rs:1962]`。
  - **直接触发机制**：`t=76.08s..76.47s` 间前台流送触发 `fg_disk_hit`（`2 -> 4`），与后台 `bg_materialize_worker` 对同一 PSO `slot` 竞态调用 `compile_native_pso`；后台线程在 `pipeline.rs:1962` 执行 `slot.set(Some(Arc::new(c)))` 失败（前台已抢先写入），立即 drop 重复的 `Arc<CompiledNativePso>` 并在 `ID3D12PipelineState::Release()` 内部空指针解引用崩溃（与 OI-010 无关，0 `res_map unregistered`，`fb=0`，8 条队列 fence 正常前进）。留待单独修复 `bg_materialize_worker` / `ID3D12PipelineLibrary1` 并发加载释放路径。
- **历史已知闪退清单（均以 `build/temp/*.crash.log` 为准）**：
  此前因游戏自带 RAGE Breakpad 过滤器在 `SetUnhandledExceptionFilter` 链中抢先静默退出且未留 minidump，仅在 `build/temp/*.crash.log` 留下时间戳与坐标：

  | 地点 / 场景 | 时间（文件） | 构建 | 玩家坐标 | 关键指标（`crash.log`） |
  |---|---|---|---|---|
  | `city_walk` 市区步行（#1） | `2026-12-17 04:47:31` (`gta6pc-20261217-044731-37144.crash.log`) | `74e8426`（R26 Step 4） | `<-661.000, -195.000, 3.407>` | `1m03s`, `Frame 2999`, `Streaming Requests=548`, `TileHeap 3348/6236M`, `13:45` |
  | `city_walk` 市区步行（#2） | `2026-12-17 11:10:28` (`gta6pc-20261217-111028-42584.crash.log`) | `ab6bf14`（R27 `after_city_walk` 首趟） | `<-661.000, -195.000, 3.407>` | `1m08s`, `Frame 3292`, `Streaming Requests=2479`, `TileHeap 2892/6236M`, `13:45` |
  | `SAFEHOUSE` 安全屋（#1） | `2026-12-16 16:05:41` (`gta6pc_testharness-20261216-160541-35872.crash.log`) | `test-harness` (`4436506` 前) | `<-2352.713, -5522.367, 7.018>` | `0m42s`, `Frame 1502`, `sr=9`, `TileHeap 3383/6236M`, `19:59`, `SFH_HRT_IG5_REPLACE_STEPS` |
  | `SAFEHOUSE` 安全屋（#2） | `2026-12-16 16:09:17` (`gta6pc_testharness-20261216-160917-39836.crash.log`) | `test-harness` (`4436506` 前) | `<-2352.713, -5522.367, 7.018>` | `0m42s`, `Frame 1527`, `sr=10`, `TileHeap 3135/6236M`, `19:59`, `SFH_HRT_IG5_REPLACE_STEPS` |
  | `SAFEHOUSE` 安全屋（#3） | `2026-12-17 04:05:39` (`gta6pc-20261217-040539-19692.crash.log`) | `74e8426`（R26） | `<-2352.713, -5522.367, 7.018>` | `0m43s`, `Frame 1646`, `sr=10`, `TileHeap 3144/6236M`, `19:59`, `SFH_HRT_IG5_REPLACE_STEPS` |
  | 初始出生点 / `drive`（#1） | `2026-12-17 03:27:54` (`gta6pc-20261217-032754-10728.crash.log`) | `ffe7c82`（R26 Step 1） | `<-2438.087, -5871.875, 3.934>` | `1m14s`, `Frame 3416`, `sr=19`, `TileHeap 3304/6236M`, `13:45` |

  *(注：`2026-12-16 20:16:30 / 21:13:12 / 21:27:05` 的 3 次 `suburb_walk`/`coast_walk` 闪退发生在 `7900776` 修复 `image::placed_objs` 裸指针 UAF 之前，单独区分不混计。)*

- **第 28 轮定向复现与压力跑结论（`05aa277`，全部 0 次复现）**：
  - `r28_repro_cw`（8 趟）、`r28_repro_cw2`（8 趟）、`r28_repro_fast`（14 趟），合计 **30 趟**定向 `city_walk` 复现，外加 **20 站流送压力跑** 与 **安全屋检查**：**`0` 次复现**（均正常退出）。
- **已部署的黑匣子现场留存保障（`05aa277` + 本轮收尾）**：
  - 禁用 RAGE Breakpad 静默吞异常（`pe_relinker` 补丁），默认常开黑匣子（`GTA6_BLACKBOX=1`），崩溃文件按时间戳+PID 命名（`crash-YYYYMMDD-HHMMSS-<pid>.dmp`、`blackbox_exit-YYYYMMDD-HHMMSS-<pid>.txt`、`env_snapshot-YYYYMMDD-HHMMSS-<pid>.txt`），手玩入口 `scripts/play_gta6.ps1` 自动全部归档至 `build/playtests/session_<时间戳>/logs/`，任何跑测脚本不再删除其他 PID 的崩溃包；
  - 预创建独立 512 KiB `gta6-blackbox-dumper` 线程 + 两阶段落盘 + 有界超时（默认 `4000 ms`），栈溢出（`0xC00000FD`）与堆/loader 锁死锁下均能留档且不冻死进程；`catch_unwind` panic 与 Job 内存上限通知不再消耗一次性致命退出标志。
- **下次撞上时优先检查的字段**（按优先级）：
  1. **`blackbox_exit-*.txt` → `[FaultingException]`**：`Code`（如 `0xC0000005` 读/写地址 `AccessAddr` 是否落在 `vmem` `Pool1` 24.4 GiB 区间、空指针偏移还是已释放堆地址）、`RIP` 所属模块+RVA（`gta6pc.exe+...` vs `gta6_native.dll+...` vs `amdxc64.dll+...`）与反汇编字节；
  2. **`[GameState]`**：`PlayerPos`、`Heading`、`Clock`、`LoadSceneActive`、`LastTeleport`（preset/target/age），对照上表是否再次命中 `<-661,-195>` 或 `SAFEHOUSE`；
  3. **`[ActiveWorkerThreads]` 与 `[AllThreadStacks]`**：查看崩溃瞬间并发活跃的 `vmem`、`tex_cooked`、`BLAS/TLAS`、`Submit`、`PSO` 线程操作及完整线程栈；
  4. **`crash-*.dmp`**：配合对应构建的 `gta6_native.pdb` / `gta6_platform.pdb` 还原源码行号与局部变量；
  5. **`[QueueFences]`、`[DRED]` 与同目录 `gta6_native.log` / `gta6pc.log` / `*.crash.log`**：排除 GPU 超时/设备移除及内存提交耗尽。
- **静态审计留档的 3 条流送并发候选线索（待命中现场后对照验证，未在无复现情况下盲改）**：
  1. `runtime/native/src/vmem.rs` `vmem_commit_pages`：在 `VirtualAlloc(MEM_COMMIT)` 与清零前释放了 `RAGE_VM_LOCK (0x071bfad8)`，而原版 Xbox `0x00f2c470` 跨 OS 映射持有该锁；高并发流送下 RAGE `<64 KiB` 子分配器（`0x052384c0`）可能刚解锁即落到尚未完成提交/清零的新页。
  2. *(已于第 34 轮 `963f7be` 拆除解决)* 原 `runtime/native/src/mem_support.rs` `copy_cpu_source_fast` / `copy_committed_or_zero` 及 `XMEM_ARENAS` 已整体删除；替代函数 `buffer::copy_buf_init_src` 读取 `Pool1` 外部流送页时已持有 `vmem::read_guard()`，消除与 `vmem_flush_unmap_queue` 的竞态。
  3. `runtime/platform/src/pc_storage.rs` `OPT_PAGE_DEST`：异步写入缓存的 `snap_va` 前未校验页仍处于映射状态。

---

## 第 33 轮补：`img_destroy` DS 特殊分支未验证双释放风险（2026-12-18）

- **位置**：[image.rs](file:///<workspace>)（未登记纹理回退路径）。
- **原件反汇编事实（`game_scarlett_master.exe.bak` `0x04fb0460..0x04fb0537`）**：
  - 当 `(usage_flags & 0x40) != 0 && (mem_flags & 4) != 0 && (flags_45 & 4) != 0` 时，原版 `0x04fb04e8..0x04fb0500` 调用 `0x04fd2940([img+0x18], [img+0x20])` 并将返回值传入 `api-ms-win-core-memory-l1-1-0.dll!VirtualFree(p, 0, MEM_RELEASE)`（IAT `0x06793a70`）；
  - 紧随其后的 `0x04fb0506` 为 `jmp 0x4fb04b7`（**并非直接返回**），继续调用 `0x04fb0540`（`sga::Image::ReleaseParts`，内部经 `0x001086b0` `free_mem` 释放由 `0x04ecc8f0` 取得的 `parts.mem_ptr`）。
- **触发条件与未验证风险**：
  - 触发条件：`!was_reg && (usage_flags & 0x40) != 0 && (mem_flags & 4) != 0 && (flags_45 & 4) != 0 && cpu_ptr != 0`。
  - 未验证说明：第 33 轮 D1 审计 4 趟（WARP 75s + RX 9070 `coast_walk`/`city_walk`/`newgame`）下 `img_destroy_ds_special = 0`，该分支从未命中。因原版 `0x04fb0506` 确为跳转 `ReleaseParts` 而非提前返回，第 33 轮补保持 `image.rs` 控制流不变；但若日后真实命中，连续执行 `VirtualFree(cpu_ptr, 0, MEM_RELEASE)` 与 `buffer::free_mem((mem_flags & 3), cpu_ptr)` 存在对同一 `cpu_ptr` 二次释放的风险，留待实际命中时结合调用方分配来源核实处理。

---

## 第 41 轮 Step 0 只读复核：OI-014 / R2-10（设计 §5 vs HEAD `b784c06` 差异表）

> 基线 tag：`pre-r41-r210` → `b784c06`。本节记录在动代码前对 `static/frozen-bridges-design` (`27cfa16`) `docs/native/FROZEN_BRIDGES_PLAN.md` §5 全部 RVA、`expected` 字节、调用方、vtable 槽位、资产结构与 `pipeline.rs`/`cmdlist.rs`/`shaders.rs`/`retire.rs` 逐项核实出的差异。

| # | 项目 | 设计文档 §5（`27cfa16`） | 当前 HEAD `b784c06` 实测 | 处置方案 |
|---:|---|---|---|---|
| 1 | 行号与 R39/R40 漂移 | `pipeline.rs` 约 2,020 行；`cl_gfxps_db_0x33390` 在 `main.rs:3087`；旧台账编号 | `pipeline.rs` 实际 **2,435 行**，新增 R39 `PsoSlotEntry { val, load_lock }`（`967-993`）、`lock_plib_for_load`（`1001-1007`）、`HotPsoKeys` + `bg_materialize_worker`（`1015-1100, 1889-2004`）；`cl_gfxps_db_0x33390` 在 `main.rs:3095`；R40 重编 `bridge_inventory_items.md`（导出 `#57..#60/#115`；补丁 `#117..#121/#262/#263/#270/#272/#273/#275/#276`） | 保留 R39 `PsoSlotEntry { val, load_lock }` 与 `HotPsoKeys` + `bg_materialize_worker`；保留 R40 `present.rs` / `buffer.rs` 改动；仅按最新行号与编号更新台账 |
| 2 | 唯一 PC `RTS0` 数量与粒度 | 247 种 `RTS0`、可挂在 VS 上 | **`247`** 仅是 manifest 第 13 列文本串去重数；考虑同采样器数下的静态采样器描述符差异后，实际唯一序列化 PC `RTS0` = **288（Gfx/Mesh）+ 168（CS）= 456 种**；且 **83/1,172 VS**、**521/6,687 MS** 对应 **`>1` 种 `RTS0`**（RAGE `0x02476e20` 只取首个非空阶段传入 `0x00fa09f0`） | `RTS0` 必须按 **Program 级**（`[prog+0x68]` / `[cs+0x18]`）烘焙进 cooked `shaders.w{64,32}.rpf` 的 `G6PR` 节（含 `SGD0`/`SGD2` 全部 17,355 Gfx/Mesh + 2,682 CS + manifest + 15 内嵌 + `T2_PS_DEPTH_UPSCALE_KEY`），严禁挂在 VS 上 |
| 3 | RectList 共享程序（`b8cf136b`） | §6.2 称「共享 VS = `0`」 | `gfx_pso_manifest.tsv.gz`（101,561 行）中 94/95 RectList VS 独占 `topo=19`（`SGD0` 86 个 / 391 pass → 仅 **4** 种 `OSG1`，`t2: 195→199`；`SGD2` 8 个 / 11 pass → **1** 种 `OSG1`，`t2: 0→1`），**但 1 个共享程序** `0:b8cf136be7f6aa5e66843a8238568adf` (`sga_dr_vs_pos_color_tex_c32788bc_Wrapped`) + `1:7a4b51ea55018b5a3bdde581e25f0c71` (`default_ps_tex_c32788bc_Wrapped`，位于 `SGD2` Effect `im` pass 97) 同时出现在 **12 行 `topo=19`**（`50453`, `101531..101541`）与 **2 行 `topo=3`**（`101561`, `101562`，`10ee91e` 补录）；`rect.rs:17-19` 会把等正 `w` 的轴对齐直角三角形转为四边形 | 94 个独占 VS 的 402 个 pass 全部离线烘焙 PC RectList GS 进 `SGD0`/`SGD2` `t2`；`im` pass 97（`b8cf136b`）因 12 行 `topo=19` 与 2 行 `topo=3` 共用同一 pass 且动态拓扑写点 78 处未拆（属 R2-03 范围），本轮不在 runtime 加 `is_rect_list` 分支；诚实登记此项：先离线检查/实测，严禁伪装成「共享 VS = 0」 |
| 4 | Wave64 vs Wave32 cooked `shaders.rpf` | 未区分双 wave 资产 | RX 9070 选 `wave=64`，WARP（`WaveLaneCountMax=4`）与 NVIDIA/Intel 选 `wave=32`（`adapter.rs:60`）；`w64` vs `w32` 仅 7,588/25,900 着色器字节相同 | `cook-shaders` 同时产出 `shaders.w64.rpf`（装为 `assets/shaders.rpf`，先解除硬链接保护原盘！）与 `shaders.w32.rpf`（`assets/shaders.w32.rpf`，WARP 门禁脚本通过临时资产视图挂载，0 运行时路径重定向） |
| 5 | EXE 内嵌 `Sh\x06\x01` 漏编 5 个压缩着色器 | 未提压缩内嵌项 | `Sh#1`（RVA `0x0688e110`, len `0x38c4`, 唯一引用 `0x05904dd1`）含 10 个裸 `DXBC` + **2 个 `0x000ddce7` 压缩**（`PS_ClearMulti4`, `PS_ClearMulti2_F16_Uint16`）；`Sh#2`（RVA `0x06891a30`, len `0xf7c`, 唯一引用 `0x05804502`）含 **3 个 `0x000ddce7` 压缩**（`TextVSQuad`, `TextPS_Tex`, `TextPS_Sdf`）；这 5 个均不在现有 `shaders.w{64,32}.dxil.pak`（`extract_embedded_dxbc` 只扫裸 `DXBC`）；且 10 个裸 `DXBC` 转 PC DXIL 后膨胀 2–3× 无法原地覆盖 | 修复 `tools/shader_compiler::extract_embedded_dxbc` 同时提取 `0x000ddce7` 并重编双 wave 包；`rpf9_cooker` 生成 PC `Sh\x06\x01` 块 `embedded_sh0.bin` / `embedded_sh1.bin`，由 `pe_relinker` 放入 `.gta6pc` 并重指 `0x05904dd1` 与 `0x05804502`（同步更新 `r9d` 长度） |
| 6 | `DSVFormat==0` 归一与 `DEPTH_STENCIL1` 4B | 设计要求与 `0x00b5a63b` 一致、升级 manifest | `0x0086f356` 未像 `0x00b5a63b` 那样在 `DSVFormat==0` 时将 DS 归一至 `[0x09dd6f40]`；`gfx_pso_manifest.tsv.gz` 第 12 列现为 52 B `DEPTH_STENCIL_DESC`（缺 `DepthBoundsTestEnable` 4 B） | 在 `0x0086f090` 补丁桩和 `pso_prewarm v6` 均补 `DSVFormat==0` 归一；保留 `0x0086f35f` 原生 56 B `DEPTH_STENCIL1`，将 `pso_prewarm` 与清单录盘升级为 56 B（兼容旧 52 B 行默认补 0 并在真卡核查 `DepthBoundsTestEnable` 实值） |
| 7 | `SGD5` `Pass` 索引宽度与 `G6PR` 存放 | 未展开 `Pass` 索引格式 | `SGD5` 6 张全局表之后有 910（`SGD0`）/ 22（`SGD2`）个 `Effect`，末尾 5 B 固定为 `01 00 00 00 00`；`Pass` 步长 `0x18`，前 6 字节为 **Effect 本地 `u8` 索引**（`0=NULL`, `1..cnt` 映射到全局 `u32` 表），因此仅需向对应 Effect 的本地 `t2` 追加 1 项；`SGD0.t2`: `195→199 (<=254)`，`SGD2.t2`: `0→1 (<=254)` | `cook-shaders` 按精确解析格式重写 `SGD0`/`SGD2`（更新 `size`/`n2`/`unp_len`/内联 `u64 [shader+0x18]` 哈希、注入 RectList GS 到 94 个独占 VS），并将 `G6PR`（`RTS0` + `root_srv_slots[6]` + `T2_PS_DEPTH_UPSCALE` DXIL）附于 cooked `shaders.rpf` 尾（48 B Footer，不动 RAGE `TBL_FILES` 表项） |

- **其余已核对一致项（`game_scarlett_master.exe.bak` vs 设计 §5）**：`create_root_sig_0xfa09f0`、`build_default_rs_0x247fc40`、`load_shader_0x86f8e0`（10 调用方）、`link_program_0x2476d40`、`gfx_prog_init_rs`（`0x02476e20`）、`comp_prog_init_rs`（`0x00f9f650`）、`0x0086f2e3`（`0x18→0x19`）、`0x0086f86f`（`0x17→0x18`）、`0x0086f475`/`0x0086f485`、`0x01819538`（`0x158` B）、`0x011bc929`（`0x50` B）、`0x00033390`（`+0x1f0`）、`.rdata 0x061edaf0`（`19→3`）、`0x02479a59`/`0x0247fe39`、`0x000327b6`/`0x000327c5`/`0x0248c33b`/`0x0248c373`/`0x0248c72e`/`0x0248c74a`、释放点 `0x02482cec`/`0x02482dc4`/`0x024832ea`/`0x0247fe7b` 以及 PC D3D12 vtable 偏移（`+0x58/+0x80/+0x178/+0xc8/+0xe8/+0xf0/+0x1f0`）全部一致。
- **根视图上限复核**：manifest 12,341 Gfx/Mesh 程序 `root_srv` `{0: 1946, 1: 10395}`（上限 1），`w64` CS 2,682 程序 `{0: 2562, 1: 81, 2: 25, 3: 8, 4: 3, 6: 3}`（上限 6，`cbv=0, uav=0`），`cook-shaders` 对全量 `SGD0`+`SGD2`+manifest+embedded 加硬断言 `<= 6`。
- **原件硬链接警示**：`<workspace>` 与只读原盘 `<local-assets>` 为 **NTFS HardLink**！安装 cooked 文件前必须先写临时新文件、`unlink` `assets/shaders.rpf`，再重命名安装，严禁原地写。
- **Step 1 实测补充（`pso_stream_key.rs` 磁盘键 + `Sh#2` 双 wave 一致性）**：
  - **PSO 磁盘缓存键**：反汇编 `0x00b5a5d0` + `0x011bc690`/`0x011bca50`/`0x01819290`/`0x053c46eb`/`0x075a4870` 证实 `gfx_pso_manifest.tsv.gz` 不含 RAGE 内部 `sga::VertexDecl` 52 槽位掩码及 `0x075a4870` 表，故无法离线重建 `[rsi+0x28]`。取舍：运行时 `PSO_SLOTS` RAM 快路径按 RAGE `[rsi+0x28]`/`[rsi+0x18]`（`u64`）索引（保留 R39 `PsoSlotEntry { val, load_lock }`）；`ID3D12PipelineLibrary1` 磁盘缓存 `v6`（`runtime/native` 与 `tools/pso_prewarm` 共用 `runtime/native/src/pso_stream_key.rs`）按 PC `D3D12_PIPELINE_STATE_STREAM_DESC` / CS DXIL 规范化 128-bit `blake3` 哈希（剔除 COM `RootSig*` 指针）索引。
  - **内嵌 `Sh#2` 双 wave 差异**：`Sh#1` (`embedded_sh0`) 的 w64/w32 SHA-256 完全一致；`Sh#2` (`embedded_sh1`) 中 `TextPS_Sdf_deee7a46_Wrapped` 在 w64（4,307 B）与 w32（4,463 B）字节不同，经 `dxc -dumpbin` 核实二者元数据完全相同（无 `dx.waveSize` 限制，仅用 SM 6.6 `QuadReadLaneAt`）。因此 `.gta6pc` 统一嵌入 `embedded_sh0_w64.bin` / `embedded_sh1_w64.bin`，`cook-shaders` 构建 `shaders.w32.rpf` 时传入 `--emb-dxil-pak shaders.w64.dxil.pak`，保证双 wave `G6PR` 均精确匹配内嵌哈希。

### 第 41 轮闭环结论与观察项（2026-12-19，`OI-014 / R2-10` 闭环）

- **状态**：**`OI-014 / R2-10` 已闭环（`R2 剩余: 4 -> 3`）**。
- **关键修复**：
  1. `244d141`：保留 `ComputeProgram.root_srv_slots[6]` 跨 `link_program`（空分支写 `[0xFF; 6]`），消除预锚点挂死。
  2. `068ec84`：`cook_shaders.rs` 对 `SGD0`/`SGD2` 及烘焙 `RectList GS` 改用 RAGE `0x0247f78b..0x0247f7d5` 精确哈希（`payload + meta_0x90 + extra`），修复 `cityhash64(pc.dxil)` 造成的 `2,593+` 组跨绑定 `inline_hash` 碰撞（如 `CS_InitBatchCullDispatchArgs` 与 `CS_ClearComputeListCount` 撞键致 `BIG0` 间接派发参数残留、挂死 RX 9070 `Q_COMPUTE`）；`verify-shaders` 增加跨绑定零碰撞硬断言（`SGD0`: `24,808`, `exact_dups=5,799`, `0` 碰撞；`SGD2`: `1,700`, `exact_dups=647`, `0` 碰撞；`G6PR`: `wave=64/32, rts0=557, gfx_progs=15,943, comp_progs=2,648, t2_ps=2,729B`）。
  3. `safety.rs`：将 `JOB_MEMORY_LIMIT_BYTES` 从 `28 GiB` 提至 `32 GiB`（移除惰性 `NativePso` 包装后，启动期实装 `79,787` 个真实 AMD `ID3D12PipelineState` COM 对象使 `Unattributed_Private_VAlloc` 从 `3,966.0 MiB` 升至 `5,879.6 MiB`，`+1,913.6 MiB ≈ 74,665 × 25.6 KiB`；而 R38 `city_walk` 峰值原已达 `27,204 / 28,672 MiB`）。
- **验证摘要**：WARP 75s Debug+GBV（`ExitCode=0`, `D3D12_DEBUG_SUMMARY: total=0`, 仅启动期 8 条上限内 `id=622` Wave32>4）；RX 9070 四项验证全部 `ExitCode=0`、`WinSta0\gta6-bench`、PRE/POST HC `0.01–0.02 ms PASS`、`d3d12_errors=0`（`city_walk` 峰值 `commit=30,049.3 MiB / 32 GiB`, `drive=28,211.1 MiB`, `newgame=26,440.3 MiB`, `cold_miss_check` 71 条 `PSO_COLD_MISS` + 写出 `8.63 MB` `pso_cache_w64_v6.bin`）。
- **遗留观察项（非 R2-10 回归，待后续轮次跟踪）**：
  1. *(已于第 44 轮 `R2-03` 闭环，`tag: pre-r44-r203` → `0b42e49`/`3b42790`/`e63eac1`)* **`b8cf136b` 共享 RectList+non-RectList pass**：离线在 `cook_shaders.rs` 保留 `SGD2 im` `pass[97]`（`tech[96]` `default_pos_cpv_tex`）无 GS 给普通三角形调用点 `0x029e3220`，追加专用 `pass[154]` / `tech[117]`（`default_pos_cpv_tex_rect`，绑定 `GS_RectList_9228a971`，同步修正全 155 pass `pass[0x10..0x12]` `pe_vals` 相对偏移），并将唯一 RectList 调用点 `0x00126238`（`0x00125ba0` 内）改为直选 `tech[117]`（`0x75`）；经真实 D3D12 WARP 像素回读反例单测（3/3 PASS：普通直角三角形 `120px` vs RectList GS `256px`，全部 14 行 manifest 12 rect GS=1 + 2 tri GS=0 键不重叠且 0 Debug 错）、`pso_prewarm --check --d3d12-debug`（`miss=0, live=0`）与 WARP/RX 9070 三路线闭环验证。注：**`OI-014` 本身仍因第 43 轮项 3“游戏进程零泄漏未证实”保持开启待审核，本轮不关闭 `OI-014`**。
  2. *(已于第 42 轮闭环)* `bridge_guard.py` 已纳入 `r2_10_patches.rs`（`22` 条，合计 `1,228` 条）并完成 `5B 1,228` 台账同步（`--check-inventory` 退出码 `0`）。
  3. *(已于第 42 轮闭环)* `pipeline.rs` 已将并发锁与槽位表统一至规范 `(is_comp, disk_key)` 键，实测 `city_walk` 去重 `5,553` 次跨 `rage_hash` 碰撞（唯一 PSO 降至 `74,202`，`0` 重复 `Load*/Create*/StorePipeline`）。
  4. **旧 `v5` 引用清理**：`tools/installer/Program.cs` 已于第 48 轮（`f067e91`）全部升级为 `pso_cache_w{wave}_v6.bin` 与 `cook-shaders` 链路并移除旧 v5 跳过分支；未纳入 `package_playtest.ps1` 打包清单的旧脚本 `scripts/portable/launch.ps1:100` 仍残留 `v5` 引用，留待另行清理。

### 第 42 轮审核返工（历史记录，2026-12-19，`tag: pre-r42-r210-fix` = `2215548`；外部复审部分通过，以下原“全部闭环”与 `+22,454` 归因表述已于第 43 轮更正）

针对第 41 轮 `R2-10 / OI-014` 审核未通过的 5 项逐一修复并留盘验证（证据目录 `build/runs/r42_r210_fix/`）：
1. **项 1（`disk_key` 唯一并发保护与去重）**：`pipeline.rs` 将双 `u64` 表合并为单一 `PSO_SLOTS: FxHashMap<PsoCacheKey { is_comp, disk_key }, PsoSlot>` + per-`disk_key` `load_lock`（锁序严格 `slot.load_lock -> pl.lock`，非 Debug 并发 `Load*` 用 `read()`，Debug `Load*` 与所有 `StorePipeline`/`Serialize` 用 `write()`）。WARP Debug 单元测试 `pipeline::tests::test_disk_key_concurrency_dedup_and_com_zero_leak_on_warp_debug`（8 线程不同 `rage_hash` 并发撞同 `disk_key`）实证 `create_calls=1`, `store_calls=1`, `cross_rage_dedup=7`；实机 `city_walk` 跨 `rage_hash` 去重 `5,553` 次、`drive` `5,540` 次、`newgame` `5,592` 次、WARP `1,195` 次（WARP CS 失败数因去重从 `1,275` 降至精准 `1,243`）。
2. **项 2（Tier-3 有界后台活跃集预热池）**：`device.rs::init_native_gpu` 末尾立即启动 `pipeline::start_bg_prewarm_if_enabled()`（`GTA6_PSO_BG_PREWARM` 默认硬件开/WARP 关，注册于 `safety.rs`；有界 2 个 `THREAD_PRIORITY_BELOW_NORMAL` 线程；从有界 32 MiB 着色器预算的 `G6HD` v1 活跃集蓝图 `build/pso_hot_descs_w64_v6.bin` [`24.88 MiB`, `51,223` PSOs] 经 `pso_stream_key` 一致性自检后调真实 `LoadPipeline`/`LoadComputePipeline`；`try_lock` + `FG_LOADING_PLIB` 前台优先让路）。`city_walk` 实测 `bg_disk_hit=(pre=28,016, post=0, total=28,016, gfx=27,268, comp=748, 2,253.5ms, fg_claimed=28,016 [100%], skipped_loaded=4,058, yielded_fg=19,149, parity_ok=28,016, parity_fail=0)`，取代旧写死 `0/0.0ms`；`WORLD_ANCHOR` 提前至 `44.313s`（较未命中大集 `46.941s` 快 `2.63s`），`fg_disk_hit` 降至 `7,231.7ms`（`-1.37s`）。
3. **项 3（最终 `068ec84` 资产重跑 `pso_prewarm` 与 `--check`）**：修复 `tools/pso_prewarm/src/cooked_shaders.rs` 中 `by_orig_key` 仅留首项导致 `068ec84` 多变体 `pc_hash` 在第 `55,509` 行 `G6PR` 失配的真实 bug，并对 `comp_progs` 按 `disk_key` 去重编译。最终 `assets/shaders.rpf`（`95580220...`）实测：`verify-shaders` `SGD0=24,808 / SGD2=1,700 / G6PR wave=64 rts0=557 gfx_progs=15,943 comp_progs=2,648`；`pso_prewarm --fresh` 产出 `build/pso_cache_w64_v6.bin`（`13.29 MiB`，`CS new=2,565 / GM new=91,621 / failed=0`，`2,648` `comp_progs` 折合 `2,565` 唯一 CS `disk_key`）；`pso_prewarm --check --d3d12-debug`（及 3D 刷盘 118 个 `DepthBounds` PSO 后 `13.31 MiB` 复检）均通过 **`CS=2648/2648 (miss=0) GM=91621/91621 (miss=0)`**、`content-parity self-check OK` 与 **`COM_RLDO_CHECK: live_pso=0 live_rs=0 live_plib=0`**；同步刷新 WARP `pso_cache_warp_w32_v6.bin`（`13.12 MiB`, `CS=1,323`, `GM=91,621`, `failed=1,243`）。`pso_cache_w64_v5.bin`（`15,428,836 B`, `2026/12/18 20:59:09`）未触碰。
4. **项 4（五项验证证据补齐）**：
   - **4.1 WARP 75s Debug+GBV**：修复 `runtime/platform/src/pc_platform.rs:429` 备用熔断器在 `75.0s` 抢先 `TerminateProcess` 导致漏写 `D3D12_DEBUG_SUMMARY` 的竞态（改为 `limit + 5s` 兜底），并在 `present.rs` 串行化 `InfoQueue` 轮询与统计 `warp_id622_wave32_gt4`。留盘 `build/runs/r42_r210_fix/warp_75s/`：`ExitCode=0`、`D3D12_DEBUG_SUMMARY[WATCHDOG_MAX_SECONDS]: total=0 distinct_ids=0 warp_id622_wave32_gt4=1243 by_id=[]`、`fg_disk_hit=(57045: gfx=54747 mesh=975 comp=1323)`、`fg_fail=(gfx=0, comp=1243)`（100% 为 `0x80070057 / id=622` Wave32>4，与 `1323+1243=2566` 唯一 CS 精确守恒）。
   - **4.2 `drive` 车内同状态回归帧**：补回漏传的 `-AutoScript tools\routes\r18_drive.txt`，`t_settle=30.13s` 采得车内驾驶蓝色 Vapid 皮卡（`J26 B7`）行驶于 US-1 公路的 2560×1440 帧（`out_f19192_t51.7s.png`，`magenta=0`，目检车身/道路/植被/阴影/小地图正常）。
   - **4.3 `DEPTH_STENCIL1` Depth Bounds Test 专项核对**：四趟（WARP / `newgame` / `city_walk` / `drive`）均实测精确 `depth_bounds_psos=(unique=116, calls=116)`（全部 `kind=gfx, dsv_fmt=20 [D32_FLOAT_S8X24_UINT], num_rtvs=1, size=688`；`newgame` 首次冷编译 118 个并刷盘后，`city_walk`/`drive` `fg_cold_ok=0`）。三场景 2560×1440 目检与 R38 对照无错误剔除或光照缺陷（`newgame t51.0s` vs R38 `PSNR=31.42 dB / MAE=3.47`、vs Xbox `25.58 dB / MAE=4.89`；`city_walk` vs R38 `23.84 dB / MAE=4.68`；三图均 `magenta=0`）。
   - **4.4 COM 零泄漏证据**：① 实机 `COM_REFCOUNT_AUDIT` 全四趟 `pso` 均 `unaccounted_excess=0`（`city_walk`: `74,202 + 79,794 = 153,996 == live_refs`；`rs` 仅 `gta6_native` 缓存 `557` + 交付 `17,786` = `18,343`，其余 `22,454` 为 RAGE 自身 `ComPtr` `AddRef`）；② 真实 D3D12 Debug Layer `ID3D12DebugDevice::ReportLiveDeviceObjects` 双证均零泄漏——单元测试 `TEST_COM_RLDO: live_pso=0 live_rs=0 live_plib=0`（同时断言 `rs_rc_with_pso == 1`）与 RX 9070 `pso_prewarm --check --d3d12-debug` `COM_RLDO_CHECK: live_pso=0 live_rs=0 live_plib=0`。
   - **4.5 最终资产 `cold_miss_check`**：隔离空 `GTA6_BUILD_DIR`（`build/temp/r42_cold_miss_build`）15s 实测：`0.00 MiB loaded`、`bg_disk_hit=0`、`fg_cold_ok=(gfx=54,747 mesh=975 comp=2,565)`、`fg_fail=(0, 0)`、`cross_rage_disk_key_dedup=1,196`、`pso unaccounted_excess=0`、`ExitCode=0`、`d3d12_errors=0`，正常刷盘 `pso_cache_w64_v6.bin`（`8,627,348 B` = `8.23 MiB`）。
5. **项 5（`r2_10_patches.rs` 纳入 `bridge_guard.py` 与 `5B` 台账同步）**：`bridge_guard.py` 补扫 `r2_10_patches.rs`（`22` 条，总 EXE 补丁 `1,206 -> 1,228`），`bridge_inventory_items.md` `5B` 补齐全部 22 条（均标 `**原生**`），`--check-inventory` 退出码 `0`（`4B 318` / `5B 1,228`）。

### 第 43 轮复审返工（2026-12-19，`tag: pre-r43-r210-audit` = `0aa1210`，锁定候选构建 `f64cc5b`，`OI-014` 暂不关闭待审核）

仅处理第 42 轮外部审核指出的剩余 4 项（证据目录 `build/runs/r43_r210_audit/`，全部 5 趟跑测共用同一最终提交 `f64cc5b` 洁净工作树与逐字节一致的 `gta6pc.exe`/`gta6_native.dll`/`gta6_platform.dll`）：
1. **项 1（通过 — 零运行时根签名反查 + 真实后台预热）**：彻底删除 `RS_RAW_TO_IDX`、`rs_raw_map()`、`lookup_rts0_idx_by_raw()` 与 `ExtractedStreamBlueprint.root_sig_raw`（`runtime/`+`tools/` grep=`0`）。改为源头直传离线 `G6PR` `rts0_idx` 标签（`0xA5A5_0000 | rts0_idx`）：Graphics/Mesh 由 `init_prog_rs_gfx` 写 `[GraphicsProgram+0x7c]`、经 `r2_10_pc_gfx_pso_0x2479a59`（RVA `0x02479a59`, `40B+16 nop`）传第 5 参至 `gta6_native_pc_create_gfx_pso`；Compute 由 `init_prog_rs_comp` 写 `[ComputeProgram+0xe4]`、经 `r2_10_pc_comp_pso_0x247fe39`（RVA `0x0247fe39`, `28B+24 nop`）传 `r9d` 至 `gta6_native_pc_create_comp_pso`。`GTA6_PSO_BG_PREWARM=0` 时同步跳过热描述采集，任何模式均 0 反查。删除旧 `pso_hot_descs_w64_v6.bin` 后由 `newgame` 零旧蓝图生成新文件 `26,238,742 B`（`51,231` PSOs，`rts0_prop=(gfx_ok=71635/bad=0, comp_ok=2565/bad=0)`）；后续 `city_walk` 锚点前实测 `bg_disk_hit=(pre=31554, post=0, gfx=30805, comp=749, fg_claimed=31549, parity_ok=31554, parity_fail=0)`，`drive` `bg_disk_hit=(pre=32010, post=0, fg_claimed=32006, parity_fail=0)`，3D 稳态 `fg_fresh_pso=0`、0 崩溃。
2. **项 2（通过 — 3D 绘制期 DepthBounds 实测与提交实证）**：新增默认关闭 `GTA6_DIAG_DEPTH_BOUNDS=1`，区分能力支持 / PSO 创建（116/116）/ `OMSetDepthBounds` 边界设置 / 3D 实际绘制 / `ExecuteCommandLists` 提交 5 阶段：
   - `newgame`（`t_anc=0..54.00s`，`8,794,654` 3D 绘制，`missing_ctx=0`）：**已观测但未命中**（夜间近景/室内过场，`db_draws=0`）；
   - `city_walk`（`t_anc=0..62.02s`，`19,313,108` 3D 绘制，`missing_ctx=0`）：**命中**（`21,884` 次 3D 绘制 / `21,868` 次已提交跨 `1,368` CL；`0RTV+DSV 2560x1440 dsv_fmt=20` `prog_hash=0x8a8baa112951c6c2` 成对 `ds_idx=171/172` 两个 PSO 各 `10,942` 次，非默认反向 Z `om_db_min=[0.000018..0.000024], om_db_max=[0.000093..0.000093]`）；
   - `drive`（`r18_drive.txt`，`t_anc=0..80.58s`，`32,045,979` 3D 绘制，`missing_ctx=0`）：**命中**（`23,490` 次 3D 绘制 / `23,490` 次已提交跨 `1,333` CL；同 2 个 PSO 各 `11,745` 次，非默认边界 `om_db_min=[0.000008..0.000034], om_db_max=[0.000093..0.000093]`）；
   - 三路线同趟 2560×1440 截图均 `magenta=0`，目检对照 R38 与 Xbox 实机无错误剔除/缺面/光照遮挡退化（`newgame t51.0s` vs R38 `32.99 dB / MAE 3.02`；`drive` 确认车内驾驶蓝色 Vapid 皮卡 `J26 487`）。
3. **项 3（未证实 — 标为“游戏进程零泄漏未证实”，保留未决项）**：
   - 100% 实证拆解 R42 `+22,454` 根签名差值（更正 R42 无证据归因）：`557` 槽实际经 `d3d12core.dll::CreateRootSignature` 合并为 **`536` 个不同 COM 对象（`21` 个同字节别名槽导致 R42 按槽求和重复膨胀 `+19,806`）**，加只读遍历 RAGE `[exe+0x075ddb90]+0x278`（`sga::PipelineCache::m_computeRootSigs`）测得的 **`+2,648`** 个引用（`19,806 + 2,648 = 22,454`）。去重核算后全部 5 趟 `rs` 与 `pso` 均 **`unexplained_diff=0, mismatch_objs=0`**（RX 9070：`557 + 15,138 + 2,648 + 2,648 = 20,991`；WARP：`20,991 - 1,275 [0x0247fe7b->retire.rs 实测释放] = 19,716`）。
   - 退出前真实释放本模块全部自持对象（绝不强删 RAGE 引用）：`ID3D12PipelineLibrary1` 全部 `rc_after=0` 销毁；`city_walk`/`drive` 本模块释放全部 `74,201`/`74,203` PSO 引用时分别实测 **`5`/`4` 个后台预热未领用 PSO 真实析构归零**，其余精确回归 RAGE 交付数（`79,788`/`79,791`）；`rs` 释放全部 `557` 槽精确回归 `20,434`。
   - **未闭环缺口（保留 `OI-014`）**：由于自动退出/关窗路径经 `TerminateProcess` 结束进程，RAGE 侧未走 `0x0248bd00`/`0x0248bf00` 引擎全局析构（Debug `RLDO_POST_NATIVE_RELEASE` 仍见 `Live ID3D12Device Refcount: 66140 / 64233`），无法在真实游戏进程中安全观测到 RAGE 持有的 `74,196+` PSO 与 `536` RS 释放归零，明确标为 **“游戏进程零泄漏未证实”**。
4. **项 4（通过 — 同版最终构建 `f64cc5b` 补齐 WARP + 隔离 Debug 冷编译 + 3D 路线）**：
   - WARP 75s Debug+GBV（`warp_75s/`）：`ExitCode=0`，`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0 warp_id622_wave32_gt4=1242 by_id=[]`（`fg_fail.comp=1243`，0 RootSig/Mesh/DepthBounds/未解释错误）。
   - RX 9070 隔离空目录 Debug 冷编译（`cold_miss_dbg/`）：`adapter=HARDWARE debug=true gbv=false dred=false`，空目录 `0` 文件、`0.00 MiB loaded`，`fg_cold_ok=(gfx=54747 mesh=975 comp=2565)`，`store_plib=(ok=58287 dup=0 err=0)`，`fg_fail=(0,0)`，写出隔离 `pso_cache_w64_v6.bin` `8,627,348 B` (`8.23 MiB`)，**`D3D12_DEBUG_SUMMARY: total=0 distinct_ids=0 by_id=[]`**，`ExitCode=0`，PRE/POST HC `0.01/0.01 ms PASS`。
   - 资产/键/缓存格式未变，沿用第 42 轮最终资产两次 `pso_prewarm --check --d3d12-debug`（`CS=2648/2648, GM=91621/91621, miss=0, COM_RLDO_CHECK: 0/0/0`）；旧 `pso_cache_w64_v5.bin` 未触碰。

---

## 第 36 轮观察项（OI-011 拆除后保留，2026-12-18；2026-12-23 `7fc4f72` 更新 4K 专轮结果）

1. **[2026-12-23 `7fc4f72` 已修主要 4K 路径；部分未触发变体保持观察] 4K（2160p）分辨率下 `>65535` 计算派发与 ScreenProbes 底部光斑**：
   - **2026-12-23 专轮实测与修复（`7fc4f72`，回滚 tag `pre-xma2-4k-spots` = `ee69146`，证据见 `build/runs/xma2_4k_20261223/`）**：
     - 在 RX 9070 原生 `3840×2160`（1:1）露西亚牢房与 `city_center` 实测捕获并离线修复全部触发的 4K `>65535` 间接/直接计算派发及 `tileY >= 256` 8-bit 截断：`tools/shader_compiler` 扩展至 `18` 个 `BUILTIN_FOLD_1D_X4_KEYS`、`22` 个 `BUILTIN_EI_PRODUCER_RULES`（含 `indirect_diffuse_lighting:CS_ScreenProbes_GenerateShaderBins_f54cc70b` `ee754d94` `ConsumerDirectFoldX4`）与 `64` 个 `BUILTIN_SCAT_GATHER_9BIT_Y_KEYS`，同步修复 `lane_pairs.rs` Wave32 漏调 `apply_ei_fold`（双波 25,905/25,905 `dxil.dll` 0 错，严格 G6DX diff `W64=84/84, W32=95/95, out_of_scope=0`）；`tools/pe_relinker/src/r2_04_patches.rs` 新增 4K 直接派发折叠补丁（含 `r2_04_dir_gi_genshdbins_y_0x3572692` / `_x_0x35726a8`）；
     - 同步经 A/B 控制实验证明 4K 露西亚牢房底部 `y>=2048` 彩斑根因为 `runtime/native/src/rg_pool.rs` Pool #0 Tier-2 混合堆将 ScreenProbes 缓冲（`#336/#338/#331/#344/#343`）与非 RT/DS UAV 纹理混叠且 `D3D12_BUFFER_BARRIER` 无 `UNDEFINED/DISCARD` 导致 RDNA 4 纹理压缩/DCC 元数据污染 `L2/L3`，已改为 Tier 1/Tier 2 统一三类标准 D3D12 独立堆（零厂商分支、零桥代码），Gate 2a/2b 4K 露西亚牢房（4 机位）与 `city_center`（2 机位）均通过 `D3D12_DEBUG_SUMMARY total=0` 与 1:1 底部裁切目检 0 光斑（`y2048..2159 max=81..99, hi160=0, hi200=0, mag=0, neon=0`）。
   - **仍保持观察的未覆盖分支**：本轮 4K 实测覆盖室内牢房与晴天城区街道，未涵盖水体高光/暴风雨全屏反射路径；若后续 4K 水体场景触发 `SR_buf_B_0/alpha/1 + 0x40`（`CS_TemporalResolve2_Water` 等）或以下未触发 `CS_FinalGather_*` 变体超 `65535`，仍按同套离线模式 A 补录，禁止回退运行时 guard。
2. **未运行的 `CS_FinalGather_*` 变体未做投机改写观察项**：
   - 依据第 35 轮 D3 四路线实测（[OI_011_D3_AUDIT.md](OI_011_D3_AUDIT.md)）与 2026-12-23 4K 复核，仅对实际执行消费折叠缓冲的变体做离线改写，未执行的变体不做投机改动；若后续切换画质/天气/关卡触发其余变体，按 `(key, 0)` 补入 `tools/shader_compiler/src/main.rs` 的 `BUILTIN_FOLD_1D_X4_KEYS` 并离线重编即可。

---

## 第 45 轮记录（2026-12-19，任务 B + 任务 A 阻塞跟踪；`OI-014` 保持开启）

1. **任务 B — 手玩证据 19 个 Mesh PSO（`435e009`）**：
   - 经 `pso_prewarm --diff-keys` 逐键规范核对全部 `101,561` 行主清单与 `671` 行历史额外清单（`db=true/false`、`w64/w32`），实证 **19/19 为真缺失**；精确解析手玩 `pso_hot_descs_w64_v6.bin`（`33,554,287 / 33,554,432 B`，余 `145 B`，`MS=0/AS=0`，而最小 MS DXIL 为 `4,280 B`）数学证实 19/19 均因 `pipeline.rs:2221` 32 MiB 预算上限未被记录，不可从现有盘面可靠恢复（严禁伪造状态或分发本机驱动缓存）。
   - 已部署默认关闭的目标键捕获机制 `GTA6_PSO_CAPTURE_KEYS`（支持 `RamHit` / `DiskHit` / `ColdMiss` 全三路、去重有界原子落盘 `G6TC` v1）与 `pso_prewarm --replay-capture --export-manifest --verify-replay-d3d12`；后续用户复跑手玩或触发该 19 键时开启 `GTA6_PSO_CAPTURE_KEYS=<mesh19.tsv 路径>` 即可精准捕获并导出跨 wave manifest 并入离线预热。
2. **任务 A — `R2-09` 全量 57 包重烘焙前置阻塞与验收跟踪（详见 [`R2_09_TEXTURE_LAYOUT_AUDIT.md`](R2_09_TEXTURE_LAYOUT_AUDIT.md)）**：
   - **前置 1（转换批准与空间/硬链接预算，R47 复测 `2026-12-20 00:53:52 +08:00`）**：`D:\` 现剩余 **`134.89 GiB`**（`144,837,103,616 B`），现有 57 包 `assets/` `.ttpf` `66.382 GiB` 仍为 57/57 `NumberOfLinks >= 2` 硬链接（与 `gta6-pc-vodkabench/assets/` 共享），其余 883 个非 `.ttpf` 只读资产 `217.441 GiB`。同卷 `D:\` 独立版本目录物理新增预算 **`78.0–83.0 GiB`**（对未改非 `.ttpf` 资产建同卷只读硬链接；跨卷完全独立复制需 `~295.4–302.8 GiB`，不假定 `E:\`/`F:\` 许可）；**空间足够不代表获准转换**，仍待用户明确批准。
   - **前置 2（文件归属，R48 已消除跨窗口依赖）**：R45–R47 期间 `tools/rpf9_cooker/src/cook_ttpf.rs` 归属分离启动器窗口；第 48 轮（`5c54097` / `f067e91`）已将 `cook_ttpf.rs` 与 `tools/installer/Program.cs` 统一合入单仓 `master`（保留 `0x50` 未切），不再需要跨窗口协调。在获批执行全量转换前 `R2-09` 仍保持 `桥`（`R2 剩余 = 2`），不切换运行时或手玩资产。
   - **第 47 轮隔离实测通过（`build/runs/r47_r209/20261220_0048_r47`）**：承接第 46 轮静态改动并完成三项防假通过加固后，同版 `r209_audit.exe` 通过 28/28 单测、WARP (Debug+GBV 实证启用) 与 RX 9070 两趟独立体检实测（57 包 792 形态纯 PC v2 磁盘列 `0/792` 差异、同份 `sample_pc_v2.ttpf` SHA-256 前后不变、`11/11` 样本含单片+数组 `live_std < canon_std` 按级分页读盘/0 提前读 mip 3/驱逐释放 CPU 重读回读一致、`11/11` 拒绝 + `2/2` 复用检查 PASS、0 D3D12 错；NVIDIA/Intel 未实测）；`OI-014` 保持原样开启未触碰。

---

## 第 48 轮登记：N 卡分支（`nv/wave32-hang` `6b06ae6`）未合入差异、阻塞项与后续验收依赖（2026-12-20）

> 第 48 轮仅将 `perf/launcher-first-run` 与 `nv/wave32-hang` 中兼容 `master` 的启动器、离线转换工具与打包入口统一至单仓 `master`（`5c54097` / `31a77cd` / `f067e91`）。以下来自 `nv/wave32-hang` 的 4 类改动未在 `master` 落地；**在此之前不得宣称 `master` 运行时已统一 A/N**。

1. **[已合入 `ff93564`，待 N 卡实机验证] `e875c3c`（`tools/shader_compiler` 12 文件 + `docs/native/WAVE32_AUDIT.md` + `assets/pc_rpf9_signatures.tsv`）**：
   - **内容**：通用 Wave32 lane-pair 降级（`gfx10_dxil/src/emit/lane_pairs.rs`）、barrier 前 early-out 剥离（`ir.rs`/`lower.rs`/`bitcode.rs`/`opt.rs`/`rayquery.rs`/`resource.rs`）、Wave32 审计与等价单测（`wave32_audit.rs`、`wave32_equiv_tests.rs`、`docs/native/WAVE32_AUDIT.md`）。
   - **2026-12-22 主线合入与验证进展（`ff93564`，发版 `doomsday-fe9eb24`）**：已基于当前 `master` 对齐合入（无 `spirv`、无本地硬编码路径，保留主线全部 R32/R56/R63/R64/R68 pass），通过 `--audit-wave32` 全量 2,682 CS（风险 `316 → 0`，A1/A2/A3/B/C 全 `0`）、`wave32_equiv` `5/5 PASS`、双波 `25,905/25,905` `dxil.dll` 校验（Wave64 逐字节 `0` 改动）、`verify-shaders` `0` 错 `0` 碰撞、匹配 Wave32 `Sh#1/#2` 的 WARP 75s Debug+GBV（`ExitCode=0, total=0, 0 FATAL`）与 RX 9070 `w64` 零回归。
   - **未闭环项**：本机无 NVIDIA 显卡，**N 卡实机 3D 稳态尚未验证**；仍不得宣称 NVIDIA 实机已闭环，须待 RTX 实机使用 `doomsday-fe9eb24` 复测（如仍挂死请开启 `GTA6_DRED=1` + `GTA6_DIAG_HANG=1` 抓日志）。
2. **[已合入并扩展 `f490736`] `92d4d20`（`runtime/native/src/{image.rs,tex_cooked.rs,safety.rs,pipeline.rs}`）**：
   - **内容与进展（2026-12-22）**：已将 `92d4d20` 的冻结/DeviceRemoved 后静默停车思路合入 `master` 并扩展覆盖 `tex_cooked.rs` 全部提交路径（`submit_mapped_texture`/`record_linear_copy`/`submit_direct_linear_copy`/`submit_cooked_copy`/`upload_cooked_texture`）、`image.rs`（`img_map`/`unmap_upload`/`img_write_srv`）与 `safety.rs` RAM breaker 有界无阻塞退场（`flush_disk_cache_bounded_ram_safe(250 ms)`），消除 8 GB 显存 + 16 GB 内存触发 `0xDEAD0001` 时的并发次生 panic（`APPCRASH e06d7363`）；已补 6 线程 WARP 冻结并发提交单测（`gta6_native --lib 53/53 PASS`）并通过 WARP 75s 与 RX 9070 验证。注：8 GB 显存显卡（低于 12 GB 最低配置）仍未做降质/降分辨率专项适配，将在后续专轮评估。
3. **[已迁移至 `master` `75eced2` / `031afec`；2026-12-23 N 卡暖热假设被证伪，可观测性修复与自检落于分支 `fix/nv-pso` `787f302`，待 4070 实机判定候选 A/B] `e4716ee`（`runtime/native/src/prewarm.rs` + `Program.cs::RunInGamePrewarm` + 管线库命中/失败审计）**：
   - **2026-12-22 迁移与实测进展（回滚 tag `pre-real-exe-prewarm` = `0ee3171`，详文档 [`PSO_PREWARM_REAL_EXE.md`](PSO_PREWARM_REAL_EXE.md)）**：
     - 针对 RTX 4070 SUPER（`Feedback-20261222-221752.zip`）旧 `pso_prewarm_host\doomsday.exe` 冒充宿主预热完 `96,374` PSO 但首次正式启动仍重编 777 PSO 撞 15s 加载看门狗的问题，已将 Step 8 全量预热迁入真正 `assets\doomsday.exe --prewarm-pso`（按当前 `master` `doomsday.exe`、`G6PR` `assets\shaders.rpf`、`pso_cache_w{wave}_v6.bin`、随包 Agility SDK 1.621 与共享 `ApplyGameDiagEnvStatic` 重新适配，**零厂商分支**），彻底删除 `pso_prewarm_host` 复制/重执行与 `sync_agility_dll_for_host_alias`（无 fallback）。
     - `--prewarm-pso` 在 `gta6_native_early_init` 顶端运行并严格隔离存档/偏好/OSD/F9/反馈包/网络/窗口/`doomsday_native.log`/`doomsday.log`，使用专用预热看门狗（300s 进度停滞 / 7200s 墙钟），并将全量进度与汇总双写 `stdout`（`launcher.log`）、`pso_prewarm.log` 与 `doomsday_native_prewarm.log`（及 `env_snapshot_prewarm-*.txt`）。
     - **已过门禁（AMD / WARP）**：全仓 Rust 单测 + 启动器 `233/233`、WARP `--prewarm-pso` 与 75s Debug+GBV `total=0`、RX 9070 全量预热（`96,373/96,373`, `failed=0`, `--check miss=0`）与紧接 3D 实测（`WORLD_ANCHOR` `1,251/1,251` 100% 命中 `422.7ms`, `cold_compile=0`, 1440p `r18_city_walk` 稳态 `21.04 ms/f` 零退化）。
   - **2026-12-23 N 卡证伪结论与 `fix/nv-pso` 诊断/自检后续（回滚 tag `pre-nv-pso-diag` = `ee69146`，代码提交 `787f302`，详见 [`PSO_PREWARM_REAL_EXE.md`](PSO_PREWARM_REAL_EXE.md) §7）**：
     - **证伪事实（`Feedback-20261223-014548.zip`, RTX 4070, `bf4b935`）**：Wave32 GPU 挂死在 `bf4b935` 消失（5.5 min 3D `d3d12_errors=0`），真 `doomsday.exe --prewarm-pso`（PID 21844）以 100% 一致环境编完 `96,374/96,374`（`689.4s`, `708.57 MiB` plib + 约 `4.16 GB` 非 plib 写盘），但 7 s 后首开正式游戏（PID 31116）仍因 10 线程在 `Load*Pipeline` 内同步重编 SASS 烧掉 `106.54 CPU-s` 触发 `0xDEAD6903`（15 s 看门狗）；19 s 后二开（PID 31268）虽然 `pso_cache_w32_v6.bin` 管线库描述符命中 `2,486/2,488 (99.92%)`，却仍在 `fg_disk_hit` 耗时 **`56.65 s`**（锚点后 1,296 条 `45.75 s`, `>=20ms` 占 `26.7%`, 首 3D 帧 `6.85 s`, `mark_003` `4.70 s + 2.40 s`）。对照证实：PID 31116（强杀但仅编几百条）暖热了 PID 31268，而完整 Step 8 未暖热 PID 31116/31268。
     - **两条待判定候选根因（未定性前不凭猜改预热架构/缓存格式）**：**候选 A**（NVIDIA 默认 4 GB LRU 着色器缓存上限被 Step 8 ~4.16 GB 写盘自淘汰）vs **候选 B**（`--prewarm-pso --fresh` 仅 `CreatePipelineState+StorePipeline+Serialize` 路径与正式 `Load*Pipeline` 在驱动缓存键/路径上结构不复用；PID 31268 锚点前 `63/63` 条重编长尾全为 Compute/Mesh、Gfx 为 0）。
     - **`fix/nv-pso` (`787f302`) 已落地 3 项缺陷修复与可判定实验（待主窗口合入）**：① `--prewarm-pso` 双向隔离 `pso_disk_lib()` 与 `gta6-native-pso-flusher`（不再误读旧缓存）；② 4 处前台 `fg_disk_hit` 接入 `PsoCompileGuard` / `safety::note_pso_fg_compile` / `stutter::note_fg_pso(true, us)` 并新增分类型（`gfx`/`mesh`/`comp`）`PSO_FG_DISK_HIT_DIST`（含 `>=20ms` 占比）；③ 黑匣子 `blackbox_exit-*.txt` Stage 1/2 均附无锁 `[PsoCacheAudit]`，`env_snapshot` 新增 `[DriverShaderCacheDirs]` 与只读 `[DriverShaderCacheLimit (Read-Only)]`（NVIDIA 硬件 adapter 只读 NVAPI DRS 查询）；④ `prewarm.rs` 新增落盘后同进程重开与独立 `--prewarm-selfcheck` 分层（`early`/`late`）20 CS + 20 Mesh + 20 Gfx 计时自检及 `PREWARM_IO_AND_CACHE_DELTA`。
     - **未闭环项**：本机无 NVIDIA 显卡；WARP 与 RX 9070 已全绿通过（`gta6_native 64/64`, RX 9070 同进程/独立自检 `60/60 3.3/4.2ms ge20ms=0%`, 1440p `r18_drive` `18.86 ms/f`, `STUTTER_FRAME` 实证 `disk=1260/494.72ms`），仍须待 RTX 4070 玩家按 [`PSO_PREWARM_REAL_EXE.md`](PSO_PREWARM_REAL_EXE.md) §7.4 清单（检查并改 Shader Cache Size 为无限制/100 GB + 第一/二次启动反馈包）及合入后的自检数据完成候选 A/B 定性后，再立下一轮根因修复。
   - **2026-12-23 晚 `0.0.4`（回滚 tag `pre-nv-pso-004` = `4b23196`，代码提交 `0ef0aa5`，详见 [`FEEDBACK_002_NV_4070S_ANALYSIS.md`](FEEDBACK_002_NV_4070S_ANALYSIS.md) 与 [`PSO_PREWARM_REAL_EXE.md`](PSO_PREWARM_REAL_EXE.md) §8）**：
     - **候选 A 已证伪，锁定候选 B**：RTX 4070 SUPER（`Feedback-20261223-185522.zip`, `0.0.1→0.0.2`）实证面板为 `Unlimited`（`DXCache 18.3 GiB + D3DSCache 49.0 GiB`）、同进程自检 `60/60` 全快，但正式进 3D 仍撞 `0xDEAD6903` 15 秒看门狗并重编（Run #1 `60,319.9 ms`、`mesh 227.55 ms`）；跑完并落盘 `D3DSCache +26.76 MiB` 后 Run #2 `mesh` 快 `16.7×`（`13.37 ms`），证明游戏进程自身落盘可跨次复用，问题锁定候选 B（B1 跨进程不复用/退出截断刷盘、B2 游戏独有设备初始化差异、B3 96k 条内部覆写）。
     - **本轮已落地代码与验证（零桥、零厂商分支、零画质/PSO 跳过降级）**：① **P0-1** 自动独立新进程 `--prewarm-selfcheck --selfcheck-samples 40`（Step 8 结束自动拉起，自动输出 `PREWARM_SELFCHECK_VERDICT` [`PASS_FAST`/`B1_CROSS_PROCESS_SLOW`/`B3_EARLY_EVICTED`/`MISS_DETECTED`] 并入反馈包）；② **P0-2** B1 局部 `PrewarmGpuContext` + `teardown_cleanly()`（`remaining_device_refs=0`, RX 9070 `dev_drop_ms=45.5–285.8 ms` 清 `D3DSCache` 临时文件）+ 落盘后 `PREWARM_HOT_RELOAD_PASS`；B2 对齐 8 队列 / 1M+2048 堆 / 只读 DXR 探针（触发 `nvrtum64.dll`）并打印 `PREWARM_ENV_ALIGNMENT`；B3 将 5 路线 2,097 条实测热集放全量末尾编译并实测 `--hot-only` 对比（核心 `0.1 s / 0.30 MiB` vs 全量 `1.5 s / 13.60 MiB`）；③ **P0-3** 进程内并行热集预热（真卡默认开、WARP 关，0..=4 RAM 自适应线程、低压暂停、上限 2,560；RX 9070 `r18_city_walk` 锚点前 `fg_disk_hit 1,436→127 [-91.2%]`，全程 `2,128→336 [-84.2%, ge20ms 2→0]`，`living_room` 锚点前 `0`，30s 稳态 `18.97 ms/f` 零退化）；④ **看门狗配套**（仅让首次编译跑完落盘，**不是修复**；`pso_busy>0` 且有前台 PSO 完成推进时以最后完成时间刷新加载计时，总上限 `180 s`，3 s GPU fence / 3 s Present / `DeviceRemoved` 硬规则零改动，标题非阻塞提示“正在编译着色器 (X 条)”）；⑤ **5 项 P1 修复**：RAM 熔断竞态与分页感知阈值、预热线程按可用物理内存自动收紧、`pso_disk_lib()` 先开再起 `t0`、退场廉价 dirty 跳过 700 MiB 重写并加固退出释放顺序、补录 2 条缺失 `db=1` Gfx PSO 至 `gfx_pso_manifest.tsv.gz`（`106,566` 行，双波 `audit-manifest` 100% 通过，`living_room` `load_miss=0, cold_compile=0`）。
     - **诚实待闭环**：开发机无 NVIDIA 真卡，全部验证限于单测（`83+31+33+4+244`）、Wave32 WARP 75s Debug+GBV（`total=0`）与 AMD RX 9070；**N 卡是否吃上预热缓存、进程内热集预热的 N 卡加速比及首次进 3D 可用性，待 `0.0.4` 的 4070S/4070 反馈包自动判定**。
4. **[单仓无需合入 / 已淘汰] `fa6c752` 部分项**：
   - `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`（`nv` `106,563` 行）已被 `master` `5ff6495`（`106,564` 行）严格超集覆盖（`in_nv_only=0, in_master_only=1`）；
   - `tools/arch_guard/bridge_guard.py` `--git-common-dir` 仅服务多 worktree，单仓 `master` 保持守卫脚本零改动；
   - `Program.cs` `c41eaac` 旧 v5 续跑逻辑与 `master` R2-10/R2-03/v6 不兼容，已淘汰。

---

## 第 57 轮登记（第 56 / 56.1 轮 `StrandMeshHair` 时间驱动收口记录项，2026-12-20，不改代码）

1. **[1440p 开放世界帧耗时观察 / 宿主机显存预算收缩实证] 热修后 `r54_tick` 纯 Diag-OFF 复跑（`18ecbe1`）未回到 12:47 的 `18.46 ms/f`（证据：`build/runs/r56_closeout/`）**：
   - **实测现象（2560×1440 1.0x 纯 Diag-OFF `r54_tick`, `t_settle=2..32 s`）**：热修前主轮次 `r56_post_B_off_1440p`（12:47，`SystemRAM avail=24.27 GiB`）为 `18.464 ms/f (54.16 fps)` / 1% low `38.250 ms` / `>33.3=18`；锁定构建 `18ecbe1` 三趟（18:03 `r56_fix_B_off_1440p` `21.062 ms/f`、20:11 `B_off_rerun1` `21.866 ms/f`、20:14 `B_off_rerun2` `21.988 ms/f`，1% low `57.08–61.98 ms`，`>33.3=41..54`，`SystemRAM avail=21.00–22.37 GiB`）均落在 `21.06–21.99 ms/f`（注：热修前 R55 `r55_v2_B_off_1440p` 10:30 亦为 `21.860 ms/f`）。
   - **有界定位结论（`B_prof_1440p` GPU 分析器 + 静态逐条审 `git show 18ecbe1 -- runtime/native/src/smh_hair.rs`，详表见 [`localization_prof_smh_diff.txt`](../../build/runs/r56_closeout/localization_prof_smh_diff.txt)）**：
     - **已排除 `smh_hair.rs` 为慢化主因**：`[3C]` `smh_sim_*` GPU 合计仅 `0.116 -> 0.135 ms/f`（**`+0.019 ms/f`**，仅占 `B_prof_1440p` 整帧增量 `+6.74 ms/f` 的 `0.28%`），`[4]` Top-30 CPU 热点中 `smh_hair` 为 `0` 项，`[5]` 桥开销 `0.00 ms/f`；静态审阅确认 `18ecbe1` 未增加正常帧步数或派发（并删去 `Phase B4` 减少 `k>=2` 派发与屏障，仅 `Phase D` 增 1 次微秒级 `LodBlend` 尾屏障）。
     - **实证宿主机 `DXGI LOCAL VRAM Budget` 收缩触发 WDDM 超预算换页**：`B_prof_1440p`（20:17）中游戏自身 `DXGI LOCAL VRAM Usage` 反而比 12:49 低 `-37.3 MiB`（`max 11,978.4` vs `12,015.7 MiB`），但宿主机分配给游戏的 `DXGI LOCAL VRAM Budget` 由 `12,929.9..15,419.5 MiB`（`over_budget=false, 0/1,449` 帧）降至 `11,455.8..11,530.2 MiB`（**`over_budget=true, 585/1,094` 帧 = `53.5%`, `max_delta=+518.5 MiB`**），导致全部无关图形/RTAS/计算 Pass 普涨 `+3.636 ms/f`（`Global GPU Busy Union 16.834 -> 20.491 ms/f`）且 `GPU Idle` 升 `+3.083 ms/f`。
     - **未闭环边界**：因纯 Diag-OFF 模式不记录 `DXGI LOCAL VRAM Budget`，尚缺在空闲宿主机（`DXGI LOCAL VRAM Budget >= 13 GiB`、`over_budget=false`）下的纯 Diag-OFF 复测以闭环 `~18.5 ms` 回归复核；本轮不改代码，待后续干净宿主机环境下按需复核。
2. **[已知语义变化] `StrandMeshHair` 正常路径不再消费 `dt_inst_raw` 逐实体时间缩放覆盖（`18ecbe1`）**：
   - **现状**：[`runtime/native/src/smh_hair.rs:182`](../../runtime/native/src/smh_hair.rs#L182) `resolve_dt_frame` 在 `dt_game > 1e-4` 时恒用权威 `fwTimer::sm_fTimeStep`（`dt_game`），仅在 `dt_game <= 1e-4` 时回退 `dt_inst_raw`。热修前主轮次 `POST_B1440` 有 `4,888 / 37,126` 实例帧走 `dt_inst`，热修后 `r56_fix_B_1440p_unlocked` 为 `dt_f_used_dt_inst_cnt = 0`（`dt_f_over_dt_game_ratio = 1.00000`）。
   - **依据与后续方向**：实测 `smh_inst[+0x3c]`（`dt_inst_raw`）含跨帧 EMA 平滑，帧耗时抖动时与本帧真实变换 `M_frame` 的真实间隔 `dt_game` 失配达 `±35%` 并破坏帧内等分时间守恒；若后续需要支持逐实体独立时间缩放（如局部慢动作特效），须在引擎侧读取未平滑的真实每实体缩放系数而非 `smh_inst[+0x3c]`，本轮不改代码。
   - 注：Rule 1 饱和边界（`s0 > 1.1976`）经全 8 个 w64/w32 Spline 约束着色器静态 DXIL 回溯，已证实 `s0 = uitofp(u32 & 255) * (1/255) ∈ [0.0, 1.0]`、`0.835 * s0 <= 0.835 < 1.0` 恒成立，属数学不可达项（记录于 [`HAIR_TIME_BASED.md`](HAIR_TIME_BASED.md) §2.4，不构成待修缺陷）。

---

## 2026-12-22 反馈包排查登记（回滚 tag `pre-fb1222-black-audio` = `50cdd75`，提交 `be6cc11` / `056aca3`）

1. **[已实现并经 RX 9070 自动化指标验证（`896cf63`），待用户可见桌面人耳实听闭环] `audGranularSubmix` 车辆引擎颗粒合成 100% 走 XMA2（`format == 5`），原因 `d3abec9` 去除了 Xbox `AcpHal.dll` 硬件解码而整路静音**：
   - **反汇编证据（`game_scarlett_master.exe`）**：
     - `audDecoderFactory`（`0x04ee95f0`）按格式分派：`format == 11` → `audDecoderOpus`（`xapu.dll`）、`format == 5` → `audDecoderXma2`（`AcpHal.dll`，vtable `0x065f4fc0`）、`format <= 3` → `audDecoderPcm`；
     - `audGranularSubmix`（`0x04ee8a10` / `0x00078560`）明确判断 `cmp byte ptr [rcx+0x1c], 5; mov byte ptr [rax+0x60], 1`；
     - `tools/pe_relinker/src/main.rs:4453-4634`（`d3abec9`）构建期去除了 `AcpHalCreate`、`IAcpHal::SubmitCommandList`（`ENABLE_XMA 0x043a73ff`、`DISABLE_XMA 0x00092603`、`ADVANCE_XMA_READ 0x00078509`）与 `ApuMap*`。
   - **2026-12-23 零桥构建期原生替换（回滚 tag `pre-xma2-4k-spots` = `ee69146`，提交 `896cf63`，设计见 [`XMA2_NATIVE_DESIGN.md`](XMA2_NATIVE_DESIGN.md)）**：
     - 新增 `runtime/platform/src/pc_xma2.rs`（纯 Windows 原生 `WMADMOD.DLL` COM/DMO，`WAVE_FORMAT_WMAUDIO3 = 0x0162`，`wEncodeOptions = 0x00D6`，支持 `O(log n)` 2048 B 包索引定位、1 帧 MDCT 预热精确 `playBegin/playEnd/loopBegin/loopEnd`、直写 RAGE `audRingBuffer`、线程本地 DMO 池及默认关闭 `GTA6_DIAG_AUDIO=1` 信号/频带统计；同口径扫描 GPL 重合率 **`0.0000%`**，零 `AcpHal`/零 `APU_HEAP`/零新增 Cargo 依赖）；
     - 在 `tools/pe_relinker/src/main.rs` 构建期静态替换 `audDecoderXma2` 全部 6 入口（`Init 0x78f00` / `Shutdown 0x92580` / `SubmitPacket 0x785d0` / `Update 0x78120` / `Abort 0x50f2ae0` / `ClearBuffer 0x4ee89e0`）；
     - 离线单测：`cargo test -p gta6_platform` **`26/26 PASS`**（含 5 条实盘 GTA VI 引擎 XMA2 样本全解 0 削波 + 0-LSB 位级随机 seek + 多轮无缝循环）；
     - 终版合体包真卡复验（Gate 4 `build/runs/xma2_4k_20261223/gate4_final_drive_audio/doomsday.log`，RX 9070 `r18_drive`，`GTA6_DIAG_AUDIO=1`，`ExitCode=0`）：全程 32 条 `[DIAG_AUDIO]` 实测 **`gran_dec == pc_xma2.act`** 1:1 精确吻合（`20..36` 路），`xma_in_use=0/350, xma_en=0/350, xma_cur=0`，累计 `init=1,836 / shut=1,812 / sub=17,956 / upd=325,103 / frames=115,034 / smp=39,251,734 / err=0`，有效非零样本 `win_nz=1,162,130/1,162,191`、`rms=0.2480`、`peak=31,030`、`band_lmh=83.6%/11.2%/5.2%`；同期 Opus `dec=238,262 err=0`，`chad` 混响 `k1_sub=19,787`；
     - **次因已在 `be6cc11` 修复**：`chad.dll` `kind=1` 卷积混响已用清洁室 2048 点基-2 FFT 重叠保留分块卷积修复（`out_hf/in_hf` 收敛至 `0.197..1.231`，`p50=0.419`）。
     - **待闭环项**：自动化隔离桌面仅可校验解码状态与 PCM/RMS/频带，**尚待用户在可见桌面实机驾驶人耳确认引擎转速、换挡与排气质感及是否存在爆音/断续后再正式关闭本项**。

2. **[`mark_002` 已定性并修复（`56d553e`）；8 GB 紫车街道黑三角待 8 GB 实测] Pack A `mark_002`（`-3630.343, 7227.302, 53.264`）池塘边黑岩根因确证为 `meshlet_tessellation:CS_CalcChunkOffsets` 间接 `DispatchMesh` 参数 `(X, 0, 0)` 语义差异，已离线修复**：
   - **单帧抓包定性证据（`build/runs/r_black_rock/{mark002_pixel_cap_fr,mark002_pixel_cap_depth}/pixel_cap/`）**：
     - 深度预通（`DEPTH_ONLY`，`seq=4`，`d_idx=13..16`，`t3=0x4a01e1800 / 0x4a0259300 / 0x4a026bd00 / 0x4a0274300`）由非细分 `MS_VS_Transform_PositionOnly_bda55aba_Wrapped`（`ff93e0cf...`）正常写入 3D 深度（`P0_upper_black=0.00606`、`P1_lower_black=0.01005`、`P2_left_sheen=0.00891`、`Stencil=0x00`）；
     - G-Buffer 阶段（`GBUF`，`seq=16`，`ord=13..16`，`rtv_cnt=6`，`bp_id=60127`）同批 4 条 draw 使用 `MST_DS_TerrainTransform_81e6aabb_Wrapped`（`a55b048b...`）+ `PS_TexturedDeferred_11edf958_Wrapped`（`ba21e916...`）经 `ExecuteIndirect(DispatchMesh)` 提交，但整个黑岩足迹 4 张 MRT（`MRT0..MRT3`）全保持 `0x00000000`（邻近非细分 `P3_norm_boulder` / `P4_norm_stones` / `P5_norm_gravel` 由常规 `MS_VS_Transform*` 正常写入 G-Buffer；`P2_left_sheen` 仅被后续水体 pass 覆写呈暗绿反光）。
   - **原始 Xbox 1.0.2.1 只读二进制证据（`<workspace-root>\ref\xbox_clean_1021_view\shaders.rpf`）**：
     - 唯一间接参数生产计算着色器 `meshlet_tessellation:CS_CalcChunkOffsets_bef0f0d3_Wrapped`（key `361772dcd2da74d851a222fca85492f5`）原盘 RDNA2 ISA：`0x01c4: v_mov_b32 v5, 0`、`0x01c8: v_mov_b32 v6, 0`、`0x0224: v_add3_u32 v4, v7, v4, v9`、`0x022c: v_mov_b32 v7, 0`、`0x024c: buffer_store_dwordx4 v[4:7], v18, s[0:3], 0 offen`（对应 DXIL `RawBufferStore(..., i32 %115, i32 0, i32 0, i32 0, i8 15, i32 4)`）。
     - Xbox Series X 的间接 `DispatchMesh` 为 1D 分派且忽略 Y/Z；标准 PC D3D12 按 `ThreadGroupCountX * ThreadGroupCountY * ThreadGroupCountZ` 分派，导致 `(X, 0, 0)` 执行 `0` 个网格线程组，整类曲面细分岩石/地形 G-Buffer 全未绘制。全仓扫描全部 301 个间接/细分/剔除 CS 确证 `361772dc` 为唯一写 `(X, 0, 0)` 的 `DispatchMesh` 生产者。
   - **纯离线零桥修复与回归验证（回滚 tag `pre-black-rock-capture` = `628f07d`，提交 `56d553e`）**：
     - 在 GPL-3.0 隔离离线编译器 `tools/shader_compiler/gfx10_dxil/src/emit/ei_fold.rs` 与 `tools/shader_compiler/src/main.rs` 新增 `EiFoldRule::ProducerMeshTessCalcChunkOffsets`（失配即 fail-closed，2 项单测 PASS），将 `CS_CalcChunkOffsets` 的 `RawBufferStore(X, 0, 0, 0, mask=15)` 离线改写为 `(X, 1, 1, 0, mask=15)`（`0 runtime/` 改动、`0` 运行时桥、`0` 厂商分支）；
     - 双波全量 25,905/25,905 重编 + `dxil.dll` 校验 0 错，双波 G6DX 差异均为精确 `1 / 25,905`（仅 `361772dc`），`rpf9_cooker cook-shaders / verify-shaders`（0 `PRIV` / 0 碰撞）更新双波 `shaders.rpf`（TOC SHA-256 `e818099a...8b60`）与 `shaders.w32.rpf`（`28cf7fa8...b49a`）及签名清单；
     - RX 9070 `mark_002` 修复后抓包（`mark002_post_fix_cap`）与洁净版 D3D12 Debug Layer 复检（`mark002_post_fix_clean_dbg`，`ExitCode=0`，`D3D12_DEBUG_SUMMARY total=0`，`PSO load_miss=0`）证实三处黑岩均由 `MST_DS_TerrainTransform_81e6aabb_Wrapped` 正常绘制并恢复高度位移与完整岸边岩石/落叶纹理：`P0_upper_black` `MRT0 0x00000000→0xafa48e00`、成图 RGB `(11,9,6)→(195,177,155)`；`P1_lower_black` `MRT0 0x00000000→0x85775e00`、RGB `(9,5,4)→(95,81,70)`；`P2_left_sheen` `MRT0 0x00000000→0x5c53441a`、RGB `(56,59,44)→(119,102,87)`；邻近正常岩石与巨石不受影响；
     - Wave32 WARP 75s Debug+GBV `ExitCode=0, total=0`；RX 9070 `2560×1440` `r18_city_walk` 30 s 稳态 `22.88 ms/f (43.70 fps, 1% low 50.44 ms, >33.3=57, d3d12_errors=0, 搬运全 0)`（宿主机并发 `PetitPlanet` 2,332 MiB VRAM 致 `DXGI Budget` 降至 `10.28–10.60 GiB`，且曲面细分 `MST_DS_*` 现已实际执行；待空闲宿主机复测分离两项增量）。
   - **剩余未覆盖项**：用户另一张紫车城市街道黑三角形截图无 `mark` 坐标，且 Pack A 在 8 GB RX 9060 XT 上已超预算（`7,587/6,732 MiB`, `NonLocal=1,708 MiB`, 348.7 s 触发 `FATAL RAM BREAKER` `AvailPhys=0.25 GiB`），待 8 GB 显卡开启默认关闭诊断 `GTA6_DIAG_VRAM_FAIL=1` 实测（不排除原版细分黑洞同样波及城市细分网格，待新包复测确认）。





---

## 2026-12-23 用户反馈包 `Native-Test-a248757.zip` 跟踪登记（报告 [`FEEDBACK_A248757_ANALYSIS.md`](FEEDBACK_A248757_ANALYSIS.md)）

1. **[P0 #1 已实现并过全量开发机门禁（`8bfc01f`），待用户干净 Win11 机器 A/B 实锤] 全局 1 ms 系统时钟分辨率（`timeBeginPeriod(1)`）——音频欠载根因 B 与跨分辨率 `42.00 FPS`（`15.8 / 31.8 ms` 锯齿）**：
   - **根因与反汇编复核（`game_scarlett_master.exe`）**：全 EXE 共 `102` 处直接调用 `rage::sysIpcSleep`（`0x0092eca0 -> jmp [IAT 0x6793b98] api-ms-win-core-synch-l1-2-0.dll!Sleep`），包含音频混音循环 `0x01e950a0..0x01e951c9`（256 采样 @ 48 kHz = `5.3333 ms`，`xmm8=4.333` 预留 `1.0 ms` 余量按 `trunc(clamp(4.333 - elapsed_ms, 0, 5.333))` 调 `Sleep(1..4 ms)`，环形缓冲满时 `Sleep(1)`）、`audMixerTick`（`0x043ae2a8`）与渲染/帧等待循环（`0x02474d46` / `0x022426b9`）。此前普通游玩模式全进程零 `timeBeginPeriod(1)`，在干净 Win11 26300 默认 `15.625 ms`（64 Hz）下混音供给跌至 `~16.4 kHz` 且触发 3 量子/2 帧（`47.62 ms / 2f = 42.00 FPS`）锯齿。
   - **实现（回滚 tag `pre-timer-resolution` = `2c95693`，提交 `8bfc01f`）**：新增 `runtime/native/src/timer_res.rs`，选用官方文档化、进程内引用计数的 Win32 `winmm`（`timeGetDevCaps` / `timeBeginPeriod` / `timeEndPeriod`）+ Win11 `SetProcessInformation(ProcessPowerThrottling, IGNORE_TIMER_RESOLUTION=0)` 节流豁免 + 只读 `ntdll!NtQueryTimerResolution` 与启动 3 样本 `Sleep(1)` 探针；支持 `GTA6_TIMER_RES_MS`（默认 `1`，`0` 关供 A/B）；在游戏模式（`safety::early_init`）与 `--prewarm-pso` 模式（`safety::early_init_prewarm`）均生效，覆盖 `atexit` 与全部正常/看门狗/熔断退出路径成对释放；不改 RAGE 睡眠语义与混音调度。
   - **开发机实测与待验证边界（证据目录 `build/runs/timer_res_20261223/`）**：
     - 已实锤：单测 `gta6_native 60/60`（+3）、Wave32 WARP 75s Debug+GBV `total=0`、真 exe `--prewarm-pso --check` `miss=0` 且均留存 `TimerRes ACTIVE applied=1ms -> released rc=0`；RX 9070 1440p `r18_city_walk` `18.51 ms/f (54.02 fps, R(63.15Hz)=0.008)`、1080p 窗口化 `borderless=false` `16.07 ms/f (62.23 fps, >33.3=0, R=0.065)`、`r18_drive` WASAPI Loopback 15 s 实测 `active=2,998/3,004 (99.80%)`、`>=10 ms` 断流 `0`、`rms=0.05044`。
     - **偶发单包零间隙观察记录（留档讨论，本轮不凭猜改混音调度）**：在 `r18_drive` 15 s WASAPI Loopback（44.1 kHz, 1,499 包）中检出 `6` 次孤立单包 `9.16–9.75 ms` 零间隙（`0.40%`；`timer0` 约 8.5 s 活跃段检出 `3` 次 `9.55–9.84 ms` = `0.35%`），无 `>=10 ms` 连续断流；后续结合用户可见桌面实听评估是否需升级为 `CreateWaitableTimerExW(HIGH_RESOLUTION)` 或事件驱动。
     - **待用户干净机器 A/B 实锤**：本开发机因常驻桌面进程（`msedge`/`steam`/`GameViewer`/`Antigravity`/`RadeonSoftware` 等）已将系统全局时钟拉至 `0.500 ms`，故 `GTA6_TIMER_RES_MS=0` 无法在本机复现 `15.625 ms` 下的 `42.00 FPS`（`15.8/31.8 ms`）锯齿与 34% 混音欠载；须待用户在干净系统升级至含 `be6cc11` + `896cf63` + `8bfc01f` 的新包后，在 1440p 窗口化与 `Alt+Enter` 无边框下各测 30 s 实证（并可从 `doomsday_native.log` 的 `TimerRes[game]` 行直接核对 `nt_before/nt_after` 与 `sleep1_probe_ms`）。
2. **[P0 #2 已修复并过全量开发机门禁（回滚 tag `pre-veh-2lyr-fix` = `e4e0f92`），待用户营救唐尼原任务段复测确认] `standard_vehicle_2lyr_compute` 载具计算缓冲池并发损坏崩溃（`0xC0000005` @ `0x0262691d`）**：
   - **独立取证与因果链实证（`crash-20261222-175728-10476.dmp` + 只读反汇编 `game_scarlett_master.exe`）**：
     - 解析崩溃栈帧与寄存器确证：`entry_idx=0x98`、`req_size=0x2f`（`47 B`，`0xdc = nodes[0].offset(0xad) + 0x2f`）、`RAX=R10=&nodes[0]`、`RCX=0`、`R8=nodes[0].free_prev=0x0b47`、`RDX=0x4fffffffb`（`nodes[0].free_next=-1` 零扩展 `mov edx,edx; lea rdx,[rdx+rdx*4]`）、`R11=0x1501`；`standard_vehicle_2lyr_compute`（`0x00cc3eae`）与 `0x026268f0` 均为全 120 MB EXE 唯一实例。
     - 完整锁矩阵审计确证 `0x00004b40`/`0x04d9dab0` 为可重入 `rage::sysCriticalSectionToken`，严格锁序为 `0x076b8e50 -> 0x076b8e70`（仅 `FreeEntry 0x00ad4fe0` 嵌套双锁），而 `Vehicle2LyrUpdate`（`0x00bc0380`）及其全部被调函数从不获取 `0x076b8e50`。
     - 4 项并发/不变式缺陷串联成完整崩链：① `Vehicle2LyrUpdate`（`0x00bc0380`）跨 `0x076b8e70` 拆锁 TOCTOU（释放后重入并行 `sysTaskManager` worker `0x051c39a0` 致同节点双分配）；② `FreeEntry`（`0x00ad5066`）先解锁 `0x076b8e70` 再将 `refcount` 减至 0（与 `AllocEntry` 重用竞态）；③ `FreeBlock`（`0x00ad5100`）在 `0x00ad51cf` 空闲槽耗尽时穿透 `int3` 覆写 `nodes[HEAD]`，且 `0x00ad5228` 回溯 `phys_prev` 遇 `0xFFFF`（无符号 `>= 2n`）越界读 `nodes[65535]` 的 `0` 字段把已分配 `nodes[0]` 链入空闲链表；④ `UnlinkFreeNode`（`0x026268f0`）对 `nodes[0]`（`free_next = -1`）执行无符号零扩展越界写 `+5 GiB` 触发 `0xC0000005`。
   - **纯构建期 EXE 改写修复（`tools/pe_relinker/src/veh_2lyr_pool_patches.rs` + `main.rs`，`0` 运行时导出、`0` 桥特征、`0` 吞崩溃）**：
     - 6 处 `.gta6pc` 原生 x86-64 补丁：① `veh_2lyr_update_lock_0xbc0380`（`0x00bc0380` 整函数持有可重入锁 `0x076b8e70` 并锁内复核 `entry_idx`/`refcount`/指针）；② `veh_2lyr_free_entry_order_0xad5066`（`0x00ad5066` 锁内清零条目字段并递减 `refcount` 后再解锁）；③ `veh_2lyr_alloc_front_0x2626830` 与 ④ `veh_2lyr_alloc_back_0x2626930`（自愈重复分配、强制 `2n <= ax < HEAD` 与步数/邻居边界）；⑤ `veh_2lyr_unlink_free_0x26268f0`（原崩溃点入口校验 `2n <= cx < HEAD` 与 `free_prev/next < total`）；⑥ `veh_2lyr_free_block_0xad5100`（封堵耗尽 `int3`/覆写 `HEAD` 与 `0xFFFF` 越界回溯）。
     - **实车驾驶压测顺带发现并修复的同仓 P0 补丁缺陷**：160 s 真实驾驶回放在第 ~60 s 暴露 `feat/kbm-full` 合入的 `kbm_settings_dp_close_0x185d4c4`（`main.rs:8509`）误将 `75 e8`（`jne 0x185d4ad`）尾字节与 `mov dword ptr [rsi+0xb4], 0` 当成 `call 0x23a5b90` 覆盖，致 `0x0185d4c5` 触发 `0xC000001D` 非法指令崩溃；全表扫描 940 项 `FnPatchSpec` 确证其为唯一指令中间字节误匹配，已移除并同步 `bridge_inventory_items.md`（总补丁 `1,385`）。
   - **全量验证（证据目录 `build/runs/p0_veh_2lyr_20261223/final_verify/`，全经 `queue.ps1`、`WinSta0\gta6-bench HDESK+PEB`、`WARP_ONLY=False`）**：
     - 单测：`pe_relinker 33/33 PASS`（含 6 项 `VirtualAlloc(RWX)` 实机 CPU 执行测试：精确 `nodes[0]`/`0x0b47`/`-1` 复现、耗尽/`0xFFFF` 护栏、10,000 次随机操作不变式、8 线程 40,000 次并发压测与锁序验证）、`gta6_native 68/68`、`gta6_platform 28/28`；W64（`848AEF44...0E58C`）与 W32（`F076D4AC...61B2B`）均 2-pass 逐字节一致；`bridge_guard.py --check-inventory` `exit 0`（桥特征维持 `5`，`runtime/` `105,653` 行零新增）；
     - Wave32 WARP 75s Debug+GBV：`ExitCode=0, D3D12_DEBUG_SUMMARY total=0`；RX 9070 `--prewarm-pso --check` `CS=2565/2565, GM=93808/93808, miss=0`；
     - RX 9070 `2560×1440` 1:1 真实 160 s 高速驾驶回放（`drive_20261212_170604.g6in` + `save_snapshots/drive_20261212_170604`，行驶 `374.5 m`，PRE/POST HC `0.02/0.02 ms`）：`ExitCode=0, d3d12_errors=0, cold_compile=0`，零 `0xC0000005`/零 `0xC000001D`，纯 3D 驾驶窗 `t_anc=60..90s` `20.10 ms/f (49.75 fps, 1% low=31.04 ms, >33.3=2)`、`t_anc=90..120s` `21.20 ms/f (47.17 fps, 1% low=26.02 ms, >33.3=0)`，4/4 截图 `mag=0` 且双层载具/地图开合目检清晰；
     - RX 9070 `2560×1440` 1:1 `r18_city_walk` 30 s 稳态（PRE/POST HC `0.02/0.02 ms`）：`avg=18.84 ms/f (53.08 fps, 1% low=32.72 ms, >33.3=3 [0.2%], >50=0, d3d12_errors=0, 搬运全 0)`，与 `v0.0.1` 基线（`18.48 ms/f`）在正常波动内零退化。
   - **诚实边界**：开发机本地存档仅含自由漫游与开场检查点，未覆盖原报告中的“营救唐尼后开飞机降落”具体任务段；该任务段的最终端到端确认待下一次发包后由用户在原任务段复测闭环。
3. **[P1 待用户新包 F9 复采] 监狱第二道门剧情软锁、营救唐尼人物消失与阴影变化异常**：
   - 监狱第二道门已证伪“进程卡死”（`42.08 FPS` 持续渲染、输入响应，属任务脚本/对话/门状态机软锁）；唐尼消失与阴影异常缺 F9 现场快照；待用户升级包含混响+XMA2+时钟修复的新包后复测，若再现立即按 F9 留档（详见 [`FEEDBACK_A248757_ANALYSIS.md`](FEEDBACK_A248757_ANALYSIS.md) §5–§7.2）。

---

## 2026-12-23 用户反馈包 `13600kf_32g_4070_驱动621.24_启动器bf4b935_人物有小黑块，说话不张嘴_.zip`（RTX 4070 12 GB + 驱动 621.24，`0.0.1 seq=723`）跟踪登记（报告 [`FEEDBACK_4070_62124_ANALYSIS.md`](FEEDBACK_4070_62124_ANALYSIS.md) 与会话 `e043efc2` GPU-bound 分析）

### 一、画面缺陷 P0/P1–P6 状态（纯离线着色器 + 原生描述符，零运行时翻译桥、零厂商渲染分支）
1. **[P0/P1 已离线修复，待 0.0.2 N 卡玩家实测确认] 16-bit 整型类型化缓冲路径缺失（说话不张嘴 + `0xFFFF` f16 NaN 波及头皮/表情/SSS）**：
   - **修复**：新增 `tools/shader_compiler/gfx10_dxil/src/emit/typed_int.rs`（`ValueUseIndex`、`is_read_only_as_half16`、`is_half_only_format_load`、`collect_half16_table_places`），在 `lower.rs` 对全部 `d16` 与仅作半字/整数读取的固定表类型化缓冲直接离线发射 `TypedBuffer<4xU32>` / `RWTypedBuffer<4xU32>`（`0x405`）+ `dx.op.bufferLoad.i32` / `bufferStore.i32`（彻底消除缓冲边界 `legacyF32ToF16`/`legacyF16ToF32` 错转与 `0xFFFF` NaN 写回）；在 `shader.rs` + `descriptors.rs` 复用保留空槽 `0` (SRV) / `16` (UAV) 提供精确 `DXGI_FORMAT_R32G32B32A32_UINT` 空描述符（零堆扩容）。
   - **覆盖审计**：全包 25,905 着色器精确命中 **77/77**（`65/65` `compute_graph_ops:*` + `CS_BlendshapeTranslationsHSSGraphOutputExtract` `023720d375ec` + `7` 个 GI/IrradianceCache `R16_UINT` 消费 CS + `4` 个光照/体积 `R16_UINT` 消费着色器，0 误命中）；`CS_FormulaOperation` (`cf2ef4bb9443`) `bufLoad_f32 17→0 / bufLoad_i32 0→17`、`bufStore_f32 15→0 / bufStore_i32 0→15`、`legacyF32ToF16 49→24`、`legacyF16ToF32 49→30`；`wave32_equiv` 含 `CS_QuantizeU8Operation` 3 种子×3 调度逐位 PASS；RX 9070 `newgame`（露西亚/杰森对话）`D3D12Debug=1` `total=0`、口型目检零退化。
2. **[P2 已离线修复，待 0.0.2 N 卡玩家实测确认] PS 无条件 `LKI-05` `waveReadLaneFirst` 与 `Source::Phi` 缺 `NonUniformResourceIndex`**：
   - **修复**：`lower.rs` 将 `pixel_first_lane_heap_index` 收敛至 `host_max_wave() >= 64`（Wave64 AMD 零改动），Wave32（NVIDIA）PS 消除无条件 `waveReadLaneFirst.i32`（`PS_DeferredPedTexturedNC` `10→0`、`PS_PedTexturedCutOutTint_Zero` `16→0`、`PS_BakeDecorations_1011` `15→2`，全包 Wave32 PS `wave_op` 相对 Wave64 降 **-96,747 / -36.9%**）；增加 `source_is_lane_uniform` 跨 `Source::Phi`/`Source::Select` 一致性判定，分歧时对 Wave32 发射 `createHandleFromHeap(..., nonUniformIndex=true)`（如 `CS_ScreenProbes_ActivateRays` 增 `27` 处、`CS_IrradianceCache_Shade` 增 `1` 处）。
3. **[P3 已修复并实证非空 0 命中，待 0.0.2 N 卡复核] `StructuredBuffer` vs `rawBufferLoad` 视图契约**：
   - **修复与实证**：`descriptors.rs` 将 `NULL_KIND_STRUCT_BUF_SRV` 与 `NULL_KIND_STRUCT_BUF_UAV` 统一为 `RAW`（`DXGI_FORMAT_R32_TYPELESS, Stride=0, Flags=RAW`）；新增低开销实测计数器 `DESC_UNALIGNED_STRUCT_SUMMARY`：Wave32 WARP 75s、RX 9070 `newgame` (`D3D12Debug=1`)、`r18_city_walk`、`r18_drive` 四场景均实测 **`srv=0 uav=0`**（无任何非空未转 RAW 的 `StructuredBuffer` 落盘视图）。
4. **[P4 已离线修复，待 0.0.2 N 卡实测确认] `v_rcp_f32` Wave32 精度修正**：
   - **修复**：`lower.rs` 对 Wave32 `v_rcp_f32` 新增 `is_rcp_quantized` + `refine_rcp_nearest`（标准 IEEE `Bin::SDiv` 无 `arcp`，Wave64 零改动）；4,096 组随机与极值浮点 × ±3 ULP 扰动单测 100% 精确还原最近 IEEE 倒数。
5. **[P5 实测留档（不加 `t255` 运行时桥），待 0.0.2 N 卡 Debug/实机复核] 动态堆 `buffer_atomic_*` 对类型化与 `RWByteAddressBuffer` 区分**：
   - **静态与真卡实证**：抽查代表着色器 `CS_GenerateShadowMasksCheckerboard_SampleHair`（`830efe8079b4`）与 `CS_DistanceWindowEmissivesCulling`（`b1396cf1050a`）均实际操作 `RWByteAddressBuffer`（间接参数与 stride=20 缓冲）；RX 9070 `newgame` 58 s 3D 全流程 `D3D12Debug=1` 实测 `D3D12_DEBUG_SUMMARY total=0`（**0 条 `UAV Dimension Expected: RawBuffer, In Descriptor: TypedBuffer` 告警**）。若无静态可知描述符表槽而盲目在运行时按 `t255` 分支会违背 `AGENTS.md §1`（引入运行时旁路表桥），本轮坚持零桥不加 `t255`，持续以 0.0.2 反馈跟踪。
6. **[P6 已离线修复 + Debug Layer 核验，待 0.0.2 N 卡实测确认] `ds_swizzle_b32` 非活跃 lane 置零与 SSS/ShadowMask 告警核验**：
   - **修复与核验**：`lower.rs` 为 Wave32 `ds_swizzle_b32` 补齐非活跃 lane `EXEC` 掩码置零（`select(guard, x, 0)`）；`--audit-wave32` 2,682 CS 风险保持 `total_risky_shaders=0`（444 个 `lane_pairs` 实证 100% `crosses_halves=1`，无冗余降级）；RX 9070 `newgame` `D3D12Debug=1` 对 `CS_SSSDilateFull_MipMaps` / `CS_DenoiseShadowMaskLDSPacked` 实测 0 条 Component Type 告警。

### 二、RTX 4070 纯 GPU-bound 帧数分析（会话 `e043efc2` 补录）与本轮推进 / 留待现场数据项
- **原反馈包（`0.0.1 seq=723`）稳态归因要点**：226 个无 PSO 加载稳态窗口中 `pres`（等 GPU）占 **91–96%**（`25.4–35.8 ms/f`），渲染线程 CPU 仅 `1.4–3.9 ms/f`，已排除 CPU 瓶颈、运行时搬运、VSync/锁帧、显存溢出与 PSO 编译加载。纯 GPU 耗时 28–37 ms 的静态候选包括：① 1440p 1:1 + 光追 GI 全开 + 高 RTAS 密度（`75–103` rtas_builds/f，为 RX 9070 `city_walk` 43 的 ~2×）；② `StaticBlasLru` 128 MiB 颠簸（累计 `miss=62,351 / evict=1,571`）；③ 显存逼近 90%（`9.7 / 10.7 GiB`）；④ Wave32 `lane_pairs` 与高 VGPR/Scratch Spill（`CS_ScreenProbes_ActivateRays` RGA `256 VGPR / 2,416 B spill / 4,357` 溢出指令）；⑤ PS 无条件 `LKI-05 waveReadLaneFirst`；⑥ 全程 `USER_MARK` 1440p/60fps 硬件编码录屏。
- **本轮已落地并验证（进入 `0.0.2`）**：
  1. **`USER_MARK` 降常驻开销**：`d3d12_video.rs` + `user_mark.rs` 将回放 H.264 硬件编码默认改为 `D3D12VideoProcessor` 硬件缩放到 `≤720p`（`1280×720`）+ `≤30 fps` + 跳过 `BOOT_MENU`/`PAUSE_MENU`（保留原生分辨率无损 `frame.png` 与 `clip_gaps=0`）；RX 9070 1440p `r18_city_walk` 实测 `USER_MARK=1` `18.62 ms/f` vs `USER_MARK=0` `18.65 ms/f`（稳态开销降至统计零，单段 18.7 s 回放仅 `7.84 MiB`）。
  2. **`StaticBlasLru` 显存自适应与高压主动缩容**：`dxr.rs` 按 DXGI `Budget` 自适应 standby 预算（`≥13 GiB → 256 MiB`，`10.5–13 GiB [12 GB 4070] → 192 MiB`，`9–10.5 GiB → 128 MiB`，`<9 GiB → 64 MiB`），且显存使用率 `≥88%` 时主动柔和缩回 `128 MiB`（`>100%` 缩至 `64 MiB`）防止挤爆 12 GB 显存；RX 9070 实测 `r18_city_walk` `evict=405`（`standby=255.9 MiB`, `vram_peak=9,490.7 MiB`）、`r18_drive` `evict=74`（`standby=249.5 MiB`, `vram_peak=9,156.3 MiB`, `>33.3ms=0`）。
  3. **Wave32 离线编译器效率**：`bitcode/opt.rs` 新增 Wave32 专属 O(N) 全深度 `compute_wave32_uniform_table` 折叠冗余 `waveReadLaneFirst.i32` + P2 收敛 PS `LKI-05`；Wave32 全包 DXIL 缩小 **-1.67 MB**，VS/MS/PS `wave_op` 分别降 **-48.7% / -56.7% / -36.9%**，`CS_ScreenProbes_ActivateRays` `rfl 463→451`（剩余主要为 UAV/原始 `v_readfirstlane` 语义必需），444 个 `lane_pairs` 确证 100% `crosses_halves=1` 不可盲裁。
  4. **零环境变量自动现场采集 + 反馈包媒体自动打包**：`osd.rs` + `profile.rs` + `user_mark.rs` + `Program.cs` 内置平时零开销 3.0 s 硬件 GPU Pass Top 突发采集（Top-30 GPU Pass + Top-15 CS + Queue Busy Union + RTAS + 只读 DXGI/AMD ADL2/NVIDIA NVAPI 频率/温度/功耗/显存 → `gpu_pass_top.txt`），F9 自动采集 + 持续 `<35 fps` 满 8 s 自动限频采集（每会话最多 2 次、冷却 120 s → `auto_lowfps_*.txt`）；启动器“导出日志”自动打包 `gpu_pass_top.txt`、`auto_lowfps_*.txt`、最新 6 张 `frame.png` 与最新 3 段 `clip.mp4`（80 MiB 媒体预算内）。
- **留待 0.0.2 4070 玩家正常游玩 + F9 回传后排专轮**：
  - RTX 4070 真实逐 Pass GPU 毫秒拆账（光追 GI / RTAS / Shadow / G-Buffer / SSS 占比）；
  - RTX 4070 实机 GPU 频率、功耗墙、温度墙与显存带宽实测；
  - `CS_ScreenProbes_ActivateRays` 等热点在 NVIDIA 驱动后端上的实际耗时占比与是否需要进一步寄存器/溢出优化。
  - **上述所有 N 卡画面与性能收益当前均标为“待 0.0.2 N 卡玩家实测确认”，不提前宣告关闭。**

---

## 2026-12-23 纯原生显存/内存释放与加载机制优化 + 键鼠交互修复留账（回滚 tag `pre-mem-release-opt` = `8edd3ad`）

1. **[诚实缺口留档，绝不以 XSS/降画质填补] 8 GB 显卡在 `2560×1440` 1:1 最高画质 + 光追开启下仍余 `~0.6–1.4 GiB` 显存缺口**：
   - 本轮在零画质降级、零 XSS 配置红线下，通过 4 KiB 小纹理池、16 MiB 分级纹理/缓冲/RTAS 池、8 MiB 稀疏瓦片池、Sidecar 随 BLAS 淘汰同步驱逐（`[A4]` 实驱逐 `11,561` 条）、R6 稀疏 `.ttpf` 后台 `MEM_DECOMMIT`、`CommandAllocator` 加速轮换及 `mem_pressure.rs` 实时压力裁剪，已将 RX 9070 1440p 1:1 稳态/切区/10 分钟 `DXGI Local VRAM` 压降 **`-1.61 ~ -2.31 GiB`**（`newgame 6.70 GiB`、`veg_walk 6.96 GiB`、`drive 7.14 GiB`、`city_walk 7.70 GiB`、`zone_unload 8.40 GiB`）。
   - 距离 8 GB 显卡 Windows WDDM 真实可用预算（`~6.8–7.1 GiB`），市中心稳态仍超约 `0.6–0.8 GiB`，多区卸载停驻后仍超约 `1.4 GiB`（其中 `Placed16M` + `DefaultSlab16M` 不可直接搬迁的内部碎片空洞占 **`~1,995 MiB`**，`ImgRT_DS_UAV` 占 `1,427 MiB`）。后续若需继续零降质压低，仅可走 D3D12 在线堆重整搬迁（`CopyResource` + 描述符重绑）或由 8 GB 卡在 `1080p` 原生分辨率下带 F9 `mem_ledger.txt` 实机回传复测。
2. **[反汇编边界留档] RPF9 `grcTexture` 不可盲目执行 R6 `MEM_DECOMMIT`**：
   - 首趟全量 R6 实测在 `doomsday.exe+0x53b09f4` 触发 `0xC0000005`（读 `Pool1`）；只读反汇编 `game_scarlett_master.exe` 证实 `0x53b09f0` 为 CPU BC1 解码器，由 `0x1f2960` 经 `sga_get_cpu_addr (0x4fd2940)` 懒取纹理 CPU 地址（全 EXE 共 `17` 处 `0x4fd2940` 调用与 `34` 处 `grcTexture::Lock 0x2913410` 调用，因 Xbox UMA 均不设 `cpu_access`）。故 R6 严格限定于 `pgStreamer (0x043c49f0)` 管理的稀疏 `.ttpf` 标准 mip（实省 `55–260 MiB`，零崩溃），RPF9 纹理 `Pool1` 页保留提交以确保 100% 稳定。
3. **[已修复并通过 RX 9070 `living_room` 实测，待玩家对应存档点可见桌面确认] `部分场景按键无反应.zip` 与电视长按 `Esc` 冲突**：
   - 已在 `runtime/platform/src/{pc_kbm.rs,pc_kbm_config.rs,pc_kbm_icons.rs}` 补全缺失命名/安全未命名 `P` 类脚本动作（含 `677 -> F`、`697..700` 轴与 `Backspace` 副键）、修复 `eval_in_game_pause_open` 固定镜头误判暂停（改用 `fwTimer` `0x0abb_e2e0/e1` + `0x0abb_ef40` 时钟停步判据）并实现 `Esc` `>=250 ms` 长按退出 vs `<250 ms` 短按暂停分离（详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §10）。具体公寓检查箱子/看电视存档点手感待玩家可见桌面手测最终闭环。

---

## 2026-12-24 租机 RTX 4060 Ti 16 GB 实机闭环登记（完整证据 `<local-assets>`）

1. **[已真机实锤并闭环] NVIDIA 跨进程 PSO 缓存不复用 / 首次加载重编长尾与 `DXCache\*.toc` 落盘**：
   - 详见 [`PSO_PREWARM_REAL_EXE.md`](PSO_PREWARM_REAL_EXE.md) §9。通过 `RTS0_PRECREATE_DETERMINISTIC`（`0..558` 确定性预创建）、Wave 匹配 `pso_hot_seed_w{wave}_v6.bin`、干净退出 `ExitProcess(0)` 与 `NV_PerDriver_DXCache` 观测，RTX 4060 Ti 全量预热后独立自检 `120/120 PASS_FAST`（`DXCache +0.00 MiB`），冷启锚点 `fg_disk_hit` 由 `1,109 / 55,241 ms` 降至 `5 / 41.8 ms`（`-99.92%`）、启动 `84.7 s → 44.9 s`，热启启动 `39.7 s`、全程 `fg_disk_hit = 9 / 241.2 ms`、`cold_compile = 0`。
2. **[已真机实锤并离线根治，零运行时 `DepthBias` 补丁] NVIDIA 人物服装/皮肤黑色三角块（Early-Z 反向 Z 深度差）**：
   - **根因**：原盘 Xbox Scarlett RDNA2 ISA 中 `MS_VS_PedTransformPreSkinD_*` 与 `MSNC_VS_PedTransformSkinD_*` 的 `SV_Position` 计算全采用两步舍入非融合乘加（`v_mac_f32`/`v_mad_f32` 与 `v_mul_f32+v_add_f32` 在 RDNA2 上按位一致）；`gfx10_dxil` 此前误将 `v_mac_f32`/`v_mad_f32` 降级为 `dx.op.tertiary.f32(FMad)`，使 NVIDIA 在 `PositionOnly` Depth-Prepass 编译为 1 步舍入 `FFMA`、在 G-Buffer 对 `fmul+fadd` 编译为 2 步舍入 `FMUL+FADD`，引发 `±1..50 ULP` 深度差与 Early-Z `GREATER_EQUAL` 剔除发黑。
   - **修复与实证**：`lower.rs` 对几何阶段（VS/MS/GS）将 `v_mac_f32`/`v_mad_f32`/`v_madak_f32`/`v_madmk_f32` 降级为严格非融合 `unfused_mad`（`BinStrict::Mul` + `BinStrict::Add`），`bitcode.rs` 为 `SV_Position` 反向切片全部浮点算术附着 `!dx.precise !{i32 1}` 并消除 `FDivArcp`。双波 `25,905/25,905` `dxil.dll` 校验 `0` 错；RTX 4060 Ti 无任何 `DepthBias` 补丁下，酒吧女服务员/背部男子（`exp16_unfused_mad_svpos`）与开放世界白天 `city_center`/`drive`（`nv4060ti_freeroam`）全部黑块完全消失；RX 9070 画面与帧率零退化。
3. **[诚实硬件上限留档，非软件故障] RTX 4060 Ti 16 GB 在 1:1 Series X 最高画质（无升采样）下纯 GPU 带宽/填充受限**：
   - 消除 PSO 现编后，RTX 4060 Ti 在 `1080p / 1440p / 2160p` 开放世界稳态实测：`city_center_move` `31.30 ms (31.95 fps)` / `43.46 ms (23.01 fps)` / `73.96 ms (13.52 fps)`，`drive` `40.72 ms (24.56 fps)` / `52.09 ms (19.20 fps)` / `85.67 ms (11.67 fps)`。`1440p` GPU 硬件时间戳证实 `Global GPU Busy Union = 42.397 ms/f (94.1%)`、显存 `7.03 / 15.34 GiB`（不爆显存）、搬运与现编全 `0`，与 RX 9070（`19.46 ms / 51.38 fps`）的 `2.23×` 帧耗时比直接对应 128-bit (`288 GB/s`) vs 256-bit (`640 GB/s`) 的 `2.22×` 显存带宽与 6-MRT GBuffer（`8.193 ms` vs `3.433 ms`）物理吞吐差异。后续提帧须依靠通用管线优化或原生升采样器接入，不得降质或跳过渲染。

---

## 2026-12-24 玩家 5 项键鼠反馈修复登记（`<local-assets>`，`0.0.10` / 回滚 tag `pre-kbm-fix = 7ff5a97`）

1. **[已修复并通过单测 + WARP + RX 9070 隔离桌面实证，待玩家可见桌面对应存档点最终手测确认] 5 项键鼠问题全量修复（详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §11）**：
   - ① **家里长按 `Esc` 关电视误触发休息**：`SharedKeyLogic::eval_esc_dispatch` 按 `data.rpf P` 尊重 `460 INPUT_QUIT` 原生 `1000ms` 长按修饰符、固定镜头优先 `650` 并在上下文签名变化时锁存「必须松手」，同步修正 `831`、`211` 与 `UNNAMED_P_DIGITAL_FALLBACKS` 错位映射；
   - ②③ **撬锁与偷车点火（搭线启动）**：在 `0x036f1a1a` 替换 `Lockpick::ReadSticks` 为 `gta6_pc_kbm_lockpick_read_sticks`，落地唯一一套「按住涨 / 松开落」进度模型（`LMB`/`Space`/`Enter`），同步 `[LMB]` 图标并 100% 保留 Xbox 手柄原始单/双摇杆操作；
   - ④ **来电横幅等场景按键失灵**：对齐 RAGE `0x006affb0(UI_APP_MGR, HASH_UI_CELLPHONE) != 0x4aa67983`，移除 `phone_open` 对 `World3D`/驾驶/视角/鼠标捕获的全局封锁，补齐失焦状态机复位与 `GetForegroundWindow()` 焦点自愈；
   - ⑤ **`TAB` 武器转盘把系统光标拉到前台**：`wheel_open` 保持 `capture=1 cursor=hidden reason=wheel_active`，`camera_look_update` 不消费轮盘期鼠标增量、100% 路由至 `WheelRadialSelector`，关闭当帧排空残留实现零甩动。
   - **待确认边界**：具体公寓电视+休息点、撬锁/偷车搭线点火任务段、真实来电语音驾驶及实体鼠标 TAB 手感待玩家升级 `0.0.10` 在可见桌面手测最终确认。

---

## 2026-12-24 Low 帧专项后诚实遗留边界（回滚 tag `pre-lowframe = 7068053`，终态 `6394175`，详证见 [`LOWFRAME_OPT_20261224.md`](LOWFRAME_OPT_20261224.md)）

1. **[未达 §4 全部三线，已收窄差距] RX 9070 1440p 1:1 最高画质（无升采样）均值与 1% low 剩余差距**：
   - 经 13 笔纯原生提交（`5567f40..6394175`），`city_1209` 1% low 3 趟均值从 `28.00 → 22.72 ms`（`-5.28 ms / -18.9%`，倍率 `1.586× → 1.295×`，`>33.3: 2/3r → 0/3r`，`>25: 78 → 1`），`drive` 从 `25.79 → 24.64 ms`（`1.344× → 1.287×`，`>33.3: 1/3r → 0/3r`），`city_2148` 从 `26.65 → 25.24 ms`（`1.538× → 1.423×`，`>33.3=1/3r` [r1 `f#24431 34.35 ms`，r2/r3=0]）。
   - **未达标项（实报不隐瞒）**：① 平均耗时仍超 `16.67 ms` 线（`city_1209 +0.87 ms`、`city_2148 +1.07 ms`、`drive +2.48 ms`），`PROF=1` 证实 `Global GPU Busy Union = 93.3–94.4%`（`Q_DIR 16.61–18.60 ms`，由 GBuffer 6RTV `3.0–3.4 ms`、Dynamic BLAS `1.79–1.90 ms`、DepthPrepass `1.36–1.91 ms`、ScreenProbes/FinalGather `1.21–1.27 ms` 主导）；② 1% low 倍率距 `<=1.25×` 仍余 `+0.037×`（`drive`）、`+0.045×`（`city_1209`）、`+0.173×`（`city_2148`）；③ `city_2148` 3 趟中仍有 1 帧 `>33.3 ms`。
2. **[下一轮低帧尾帧软件候选] RT 同步 `stage_pc_linear_subresources` WC 拷贝与 RAGE `REC_WRK` 并行录制尾**：
   - `final_forensic/city_1209_final_lf` 显示 `RT` 同步写 WC `UPLOAD` 暂存（`stage_pc_linear_subresources` <- `exe+0x121e87 / 0x122096`）占剩余 RT 尖峰栈 `5/30 (16.7%)`，在顶峰帧（`f#19721`/`f#18975`/`drive f#21894`）仍占 `2.35–3.52 ms`；
   - `final_forensic/drive_final_lf` 显示 `RT` 等待 RAGE 5 个 `REC_WRK` 线程（`NtWaitForSingleObject <- exe+0x43c3d5d`）占 `59/120 (49.2%)`，伴随偶发 `[WRK]` `sidecar_lazy_upload`（`0.25–1.10 ms`）、`vmem_os_lock_wait`（`0.28–1.29 ms`）与 `[SUB]` `pres_post_drain`（`0.52–0.93 ms`），及单帧 GPU 突发（`ptfx_CS_lightAtlas_Sprite P95=2.21 ms`、`Dynamic BLAS Full Build P95=1.21 ms`）。
3. **[租机预热口径提示] RTX 4060 Ti 租机仅跑 `--hot-only` 导致 `clean` 偶发 1–2 帧冷编 PSO**：
   - `nv4060ti_lf_1440p_city_clean_r1/r2` 与 `drive_clean_r1` 出现 1–2 帧 `489–3,762 ms` 冷编（0 冷编的 `city_prof`/`drive_prof` 1% low 分别为 `56.64 ms`/`73.84 ms`，均优于或持平 R2）。后续租机跑测应在更换着色器/清单后先补齐一次完整预热，避免冷编混入稳态 1% low 统计。

---

## 2026-12-24 第 4 轮键鼠修复（`fix/kbm-bindings` 合入 `master`）：手机 `Backspace` 返回、吃苹果 `↑` vs `E` 错位与真卡补测跟踪

1. **[已根因修复并通过单测 + WARP + RX 9070 实证，待玩家可见桌面场景手测最终闭环] 手机 `Backspace` 与全量提示↔键位单一真源（详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §12）**：
   - ① **手机 `Backspace` 失效**：移除 `is_phone_ui_active()` 中已废弃的 `is_action_enabled(375)`，严格对齐 RAGE `0x023bf947..0x023bf98d`（`is_ui_component_open(APP_MGR, 0xc44a10d7) && state != 0x4aa67983`），并在 `eval_esc_dispatch()` 增加 `en_ui_cancel` 使纯 `Backspace` 在手机与全部非暂停 3D 局内菜单发射 `426`/`397`/`387`；RX 9070 `kbmfix_r4_phone_bksp` 已实证 `phone=1 (raw=1 st=0xc44a10d7)`、右下角 `退出 [BKSP]` 与手机内 `ESC` 关闭不弹暂停（`394=0`），**手机内子页逐级 `BACKSPACE` 实机手感待合并复测及可见桌面手测确认**。
   - ② **吃苹果提示显示 `↑`、按 `E` 才生效**：从 `data.rpf/sub[513]/fi=2` `input_icons.gfx` 实绘 38 个 `Main_Button_4..59` 矢量精灵并对照 `.rdata 0x0619d150..0x0619d1bf` 修正 `pc_icon_id_for_xbox_fallback()` 13 处错位（`36=RB→E` 原错映 `↑`），并将 241 项 `UNNAMED_P_DIGITAL_FALLBACKS`、3 处未挂接动作句柄图标解析点（`0x02260941`/`0x02271cf5`/`0x02271cd9`，`pe_relinker` 补丁 `1,394 → 1,397`）、`738/747` 归入 `UNNAMED_LB`、`sync_derived_bindings` 镜像及 26+5 项设置页中文标签全部收口至单一真源。**吃苹果/手持消耗品实景交互（确认屏幕提示 `[E]` 且按 `E` 生效）待玩家在可见桌面对应场景最终手测确认**。
2. **[既有脚本/关机竞态留账（源自 `fix/kbm-bindings` Run 4 180s 退出暴露）]**：
   - `fix/kbm-bindings` 独立分支 Run 4（传入不存在的 `-Teleport r18_city_walk` 致跑满 180s）在 `WATCHDOG_MAX_SECONDS` 退出瞬间暴露两处既有边界待后续专轮处理：① `tools/bench/run_teleport_run.ps1:337` `$p.Terminate(0xDEAD0700)` UInt32 强转异常；② `runtime/platform/src/pc_bink.rs:293` 退出时视频上传线程未提前静默退出。合并回 `master` 后按正常预设补完 1440p 回归验证。

---

## 2026-12-24 手玩归档三项专项修复登记与诚实边界（回滚 tag `pre-0.0.12-fixes = 83b1c12`，终态 `87df76d`，详证见 [`LOGO_AUDIO_MEMPRESSURE_FIX_20261224.md`](LOGO_AUDIO_MEMPRESSURE_FIX_20261224.md)）

1. **[已实机验证通过，待玩家手测最终确认] 开场 R 星 Logo 加速、44.1 kHz 音频撕裂与 `MEM_PRESSURE` 高频震荡**：
   - **Logo（`8612b82`/`87df76d`）**：补齐 `BinkHandle +0x11c paused` 消除越界读，`gta6_pc_video_pause` 仅在真实暂停→恢复切换重置单调截止时钟，RX 9070 8/8 趟均按 `14.947–14.951 s` 播完 450f @ 30 fps；
   - **音频（`fa2a08e`）**：实证本机 `44.1 kHz` UR22mkII 下 Windows Spatial Audio 仅接受 `48 kHz`（`audiodg` 原生重采样，无桥）；通过 `pe_relinker` 空间环 4→12 块（`4,096→12,288 B / 64 ms`）+ P2 埋点（`0x043ae49d`）+ 非阻塞 `retire_opus_slot` + 多核工作池避开音频独占核（`0xdfff`），在默认 44.1 kHz 端点 5 趟实测 `126,068` fills（含 P2 4 次）、**`spatial skips = 0 (0.000%)`**、`margin_min_b = 6,884–7,652 B`（相对修前 `100 B` 提升 68.8×+）；
   - **`MEM_PRESSURE`（`45def8a`）**：按本地显存占比（`≥75%/≥82%`）或紧内存（`<6/<4 GiB`）门控常规 `NonLocal` 溢出并保留 `4/5 GiB` 硬兜底与宽滞回，RX 9070 8/8 趟（含 90 s 户外驾驶）`MEM_PRESSURE = 0` 次切换。
2. **[跨配置实机未覆盖边界] Win10 / 48 kHz 端点 / 8–12 GB 低显存与 16 GB 内存真机保护复验**：
   - 本轮未上租机 Win10/N 卡及低显存/紧内存实体机，低显存与紧内存 `MEM_PRESSURE` 触发逻辑目前由 `mem_pressure.rs` 单元测试验证，48 kHz 端点与 8/12 GB 显卡长跑保护待后续跨机复核或反馈包实证。
3. **[既有偶发引擎竞态留档] `doomsday.exe+0x247480c` RAGE 延迟退役环偶发空虚表崩溃**：
   - 首趟测试 `newgame_diag_audio` 偶发一次 `0xc0000005 @ doomsday.exe+0x247480c`（与 [`A2_AUDIO_MIXER_FIX_20261224.md`](A2_AUDIO_MIXER_FIX_20261224.md) §7 所记 RAGE 4096 槽延迟退役环 `[0x075d5b50]` 一致）；本轮先修复了 SEH 写转储触发 3 s `0xDEAD6902` 假熔断的看门狗误报（`87df76d`），随后 8/8 趟终态验证均 0 崩溃，但该 RAGE 偶发竞态本身仍待后续专轮定位。

---

## 2026-12-25 平均帧与 1% low 专项冲刺遗留边界与多帧在途 TDR 取证（回滚 tag `pre-perf-sprint = e8bea05`，终态 `7b4eff7`，详证见 [`PERF_SPRINT_20261225.md`](PERF_SPRINT_20261225.md)）

1. **[未达 §4 全部三线，诚实留档] RX 9070 1440p 1:1 最高画质剩余差距**：
   - 经 4 笔纯原生提交（`d7f3f26` / `78f0adf` / `ad9fa18` / `7b4eff7`），RX 9070 3 趟纯净均值已将 `city_1209` 压至 **`16.56 ms (60.37 fps)`**（3/3 趟 `≤16.67 ms`）、`city_2148` 压至 **`16.63 ms (60.13 fps)`**（均值 `≤16.67 ms`），`drive_real` 从 `19.15 → 18.29 ms (54.67 fps)`。
   - **未达标项（实报不隐瞒）**：① `drive_real` 平均帧距 `<= 16.67 ms` 仍余 `+1.62 ms`（`Global GPU Busy = 18.102 ms / 93.3%`，主耗时为 `GBuffer 6RTV/3RTV`、`DepthPrepass 1024² 1.445 ms` 与光追 GI）；② 三路线 1% low 倍率仍为 `1.422×–1.581×`（`26.01–26.30 ms`，超 `<= 1.25×` 线），慢帧中 GPU Busy 仅 `16.97–18.71 ms`，多出的 `10–22 ms` 为 CPU 描述符快照（`desc=10.28–20.75 ms`）/后台解压瞬时拉长叠加 `max_inflight=1` 零缓冲所致；③ 三路线 3 趟中仍各余 `1–3` 帧 `>33.3 ms`（未清零）。
2. **[Step 5 已证伪直接放宽方案并回撤，待用户决策] `max_inflight = 2`（`0x0247476d`）在 3D 下受限于 RAGE `[0x0a9437b4] = 2` 双槽动态缓冲**：
   - 反汇编 `0x0247476d` 确认 RAGE 原始帧围栏环仅允许 `max_inflight = 1`（等待 Frame `N-1`）。
   - 将围栏环扩至 4 槽并以默认关闭开关 `GTA6_EXP_INFLIGHT_2=1` 测试后，双套 Wave32 WARP 75 s Debug+GBV 菜单门禁（OFF/ON）均 `total=0`，但 RX 9070 3D（`build/runs/20261225_perf_sprint_step5_inflight2/city_1209_inflight2_prof/`）在进入 3D 第 8 帧（`Frame #25419, wf=#8, t_anc=0.14 s`）触发 `DEVICE_REMOVED`（2.3 s TDR，`POST HC = 0.02 ms PASS`）。
   - 进一步反汇编 `0x024747c6..0x024747dc` 证实 RAGE 每帧动态资源轮换索引 `[0x0a9437b0]` 对常量 `[0x0a9437b4] = 2` 取模；`max_inflight = 2` 允许 Frame `N+2` 覆写 GPU 正在执行的 Frame `N` 的 2 槽活跃资源（`RTAS Pool A`、每帧动态缓冲），必然引发 GPU 故障。已完整回撤；若要安全启用 `max_inflight = 2`，须另开专轮审计并扩容 `[0x0a9437b4]` 关联的全部 2 槽每帧资源环至 3 槽，留待用户决策。
3. **[已通过 A/B 证伪并关闭的静态候选留档]**：
   - **方向 C（Mesh Shader 输出 LDS）**：RGA `gfx1201` 实测确认 OPT4（`c76541a`）已将 3 组最热 GBuffer MS `USED_LDS_BYTES` 压至 `1,024 B`（原 22–26 KB 为旧文档数据），且 `amdxc64` 链接期已自动裁除未使用输出；
   - **方向 D（AMD 动态 BLAS 串行 1.7 ms）**：按批合并 `PROF=1` RTAS 时间戳后证实真实 GPU 耗时仅 `0.197–0.269 ms/f`（`74%–78%` 与 `Q_DIR` 重叠），此前 `1.7 ms` 实为逐项时间戳查询引起的观测排空假象；
   - **方向 B1（放大 `0x02479690` 流送预算）与 F1（`0x0221c3b9`/`0x04da4240` 30 µs Dekker 自旋）**：均经 RX 9070 A/B 实测证伪为负收益并已回撤（详见 [`PERF_SPRINT_20261225.md`](PERF_SPRINT_20261225.md) §4.2）。

---

## OI-019：[已离线修复 `347d0ce` / `fee704c`，已合入 `master`] AMD RDNA2（RX 6000 系列，`32.0.21045` 驱动分支）第 8 步 PSO 预热触发 `amdxc64.dll+0xD5AAB0/+0xD5AE70` SC PBQP 空指针崩溃（`0xC0000005`）与 `--prewarm-pso` SEH 黑匣子补齐

- **发现阶段**：2026-12-25，玩家反馈包 `Feedback-20261224-235339.zip`（`doomsday 0.0.11`，Win10 19045，i5-13400F，**AMD Radeon RX 6750 GRE 10GB** `0x1002:0x73ff`，RDNA2 驱动 `32.0.21045.35002`）第 1–7 步全过，但第 8 步 `--prewarm-pso --wave 64 --threads 12 --fresh` 连续 3/3 次在首条 `[CS] compiled 250/2565` 之前以 `0xC0000005` 崩于 `amdxc64.dll+0xD5AE70`。
- **同源复现与反汇编证据**：在本机同源 RDNA2 核显（`DEV_13C0`，驱动 `32.0.21045.29003`，`U0206089.INF` 同覆盖 `DEV_73FF`）1:1 复现于 `amdxc64.dll+0xD5AAB0`（`0xC0000005 WRITE 0x2000000C`，`RDI=R14=0xFFFFFFFF`，`R12=[rbp+8]=0x0`）；反汇编证实与 `OI-006`（RDNA4 `+0xe8f875`）同属 AMD SC PBQP `from_spill`/`pbqp_pre_color`（`0xd59290..0xd5d613`）。基线 `shaders.rpf` 在 RDNA2 上仅扫描前 1,553 个 CS 即触发 **`288` 次崩溃**，且 `288/288` 全部位于 `+0xD5AAB0`（含 `#53`/`#54`/`#146`/`#791 [OI-005]`/`#1218`/`#1219`）；2026-12-13 旧包 `#53` 同样崩（非 `0.0.11` 回归）。
- **精确 IR 根因（与 `OI-005` / `OI-006` / `OI-008` 同源的显式 waterfall 变体）**：单指令二分锁定显式 waterfall 自循环块（如 `#146` `<label>:20929`）内 `Texture1D` `dx.op.getDimensions`——`lower.rs` 因索引已由该循环 `waveReadLaneFirst.i32` 标量化而发射了 `nonUniformIndex = false`，但 `opt.rs::localize_heap_handles()` 对所有 `b != 0` `getDimensions` 盲目改写为 `nonUniformIndex = true`，令 RDNA2 SC 在已有 waterfall 循环 + 标量 SGPR 索引上构造矛盾非均匀描述符，触发 PBQP 溢出着色返回哨兵 `0xFFFFFFFF` 并写空位图指针。
- **纯离线通用修复与诊断补齐（零运行时跳过/黑名单/替换桥、零 per-hash 特判）**：
  1. `347d0ce`（离线着色器）：[opt.rs](../../tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs) `localize_heap_handles()` 新增 `collect_waterfall_first_lanes()` + `value_uses_any()`，保留显式 waterfall 回边 `waveReadLaneFirst.i32` 标量化 `getDimensions` 的 `nonUniformIndex = false`（仍保持独立局部句柄），全部非 waterfall 与 `OI-005`/`OI-006`/`OI-008` 保护零改动；补齐单测。
  2. `5987b25`（离线转换）：更新双波 `shaders.rpf`/`shaders.w32.rpf` RPF9 TOC 签名清单（合并后与 `dag_collapse` 统一重编刷新）。
  3. `fee704c`（诊断）：[safety.rs](../../runtime/native/src/safety.rs) `early_init_prewarm()` 补注册 `SetUnhandledExceptionFilter` 接入 `handle_platform_blackbox_capture(1, ...)` + `minidump` 回退（与 `87df76d` 无冲突）并新增隔离子进程端到端单测；[adapter.rs](../../runtime/native/src/adapter.rs) 新增默认关闭的 `GTA6_DIAG_ADAPTER_DEVICE_ID` 双卡诊断开关。
- **全量验证结果（详证见 [`RDNA2_PBQP_FIX_20261225.md`](RDNA2_PBQP_FIX_20261225.md)）**：
  - 双波 `25,905/25,905` `dxil.dll` 校验 `0` 错（Wave64 仅 1,018 支变更 `CS=1015/VS=3`，Wave32 仅 1,016 支变更 `CS=1013/VS=3`，0 范围外变更、字节与 IR 指令增量均 `0`）；
  - 本机 RDNA2 (`0x13C0`, `32.0.21045.29003`)：单线程全量 **`2,648/2,648` CS 0 崩溃 0 失败**；真实 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12` **`96,375/96,375`（`CS=2,565 + GM=93,810 [mesh=23,458, gfx=70,352]`，426.3 s）0 崩溃 0 失败、`PASS_FAST (60/60)`**；
  - RX 9070 (`0x7550`, `32.0.32029.2010`)：全量 `--prewarm-pso --fresh` **`96,375/96,375`（248.1 s）0 失败 `PASS_FAST`**；1440p `newgame` 45 s 稳态 `14.77 ms (67.72 fps)`、搬运全 0、`d3d12_errors=0`、固定回归帧 4/4 `magenta=0`；
  - Wave32 WARP 75s Debug+GBV `ExitCode=0 / D3D12_DEBUG_SUMMARY total=0`；`gta6_native 92/92`、`gfx10_dxil emit::bitcode 42/42`；`bridge_guard.py --report --check-inventory` `exit 0`（桥标记维持 **`5`**）。
- **诚实边界**：本机为 RDNA2 核显 `DEV_13C0`（同驱动分支 `32.0.21045`、`U0206089.INF` 同覆盖 `DEV_73FF`），真实独立 RX 6750 GRE 实卡结果待 `0.0.12` 发版后由玩家验证。

---

## OI-020：[已离线修复并通过本机同驱动 `32.0.21045.35002` RDNA2 全量 `96,375/96,375` 验证，待下次发版玩家 RX 6750 GRE 实卡复验] AMD RDNA2 驱动 `32.0.21045.35002` 第 8 步 PSO 预热像素着色器 `amdxc64.dll+0xcdef1c` 空指针崩溃（`0xC0000005`）

- **发现阶段**：2026-12-25，玩家升级 `doomsday 0.0.12` 后回传 `Feedback-20261225-114448.zip`（**AMD Radeon RX 6750 GRE 10GB** `0x1002:0x73ff`，RDNA2 驱动 **`32.0.21045.35002`**）：`OI-019` 全部 `2,565/2,565` CS 已过，但进入 `[GM]` 阶段在 `[GM] compiled 66000/93810...` 附近连续 5/5 次以 `0xC0000005` 崩于 **`amdxc64.dll+0xcdef1c`**（`READ 0x0`，`RCX=0`，`R12=R15=0x24`）。
- **本机同驱动 1:1 复现与根因实证（详证见 [`RDNA2_PS_SINK_FIX_20261225.md`](RDNA2_PS_SINK_FIX_20261225.md)）**：
  - 本机 RDNA2 核显 `DEV_13C0` 运行逐字节相同的 `32.0.21045.35002`（`B026884\amdxc64.dll`），1:1 复现 `+0xcdef1c` 并隔离出 16 支 `PS_BreakableGlass_AlphaPrepass*_026ff189_Wrapped` 中唯一崩溃着色器 `c9813e5153d20758e25abdbeff4da54f`；
  - 二进制 PDATA 对比旧版 `.29003`（`B026794`，96,375/96,375 全过）vs 新版 `.35002`（`B026884`）锁定 AMD 在 PS 专属入口块下沉 Pass（`0xa0e110 → 0xa0e320`，`0xa0e59c` 翻转 `jne → je`）开启了 `BB 0` `IL_OP_MOV(INTERP)`（`dx.op.loadInput.f32`）下沉；现场内存 `DUMP_IL=1` 实证 `CRASH_INST`（`IL_OP_MOV` 组装非入口块隐式导数 `dx.op.sample.f32` 的 `.y` 坐标 `%40`）引用的 `SRC_HOP1` 被下沉至晚于 `CRASH_INST` 的位置（`slot[0].def = 0x0` 未降级为 SC-IR），导致 `0xcdd3b0 → 0xcdef1c` 解引用空操作数指针 `RCX = 0`。
- **纯离线通用修复（零运行时跳过/黑名单/替换桥、零 per-hash 特判）**：
  - [opt.rs](../../tools/shader_compiler/gfx10_dxil/src/emit/bitcode/opt.rs#L453-L618) 在 `Module::optimise()` 末尾新增 **`guard_sunk_input_sample_coords()`**：仅对像素着色器（`self.pixel`）中非入口块一致句柄的隐式导数纹理操作（`sample.f32` / `sampleBias.f32` / `sampleCmp.f32` / `calculateLOD.f32`），若坐标直接引用在 `BB 0` 内 0 使用的 `loadInput.f32`，则按 `(block, coord_id)` 去重插入严格 IEEE-754 逐比特恒等 `fadd float %coord, -0.0` 解耦坐标组装与 `IL_OP_MOV(INTERP)`；新增单测 `guard_sunk_input_sample_coords_decouples_non_entry_only_ps_inputs`。
- **全量验证结果（均经 `queue.ps1 -Owner main`、`WinSta0\gta6-bench HDESK+PEB`、PRE/POST `gpu_healthcheck 100` `0.02 ms PASS`）**：
  - 双波全量重编与 `dxil.dll` 校验：Wave64/Wave32 均为 `25,905/25,905`（`TranslateErr=0, ValidateErr=0`），均仅 `3,359` 支变更且 100% 为 `PS`（`VS/MS/CS/GS = 0`，`c9813e5153d2 +36 B`），双波 `verify-shaders OK`，Wave32 静态审计 `errors=0`，`pe_relinker` 2-pass 一致；
  - 本机 RDNA2 `0x13C0`（同驱动 `32.0.21045.35002`）：`c9813e5153d2` 定点 A/B `CRASH +0xcdef1c → PASS hr=0x0`；真实 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12` **`96,375/96,375`（`CS=2,565 + GM=93,810 [mesh=23,458, gfx=70,352]`，`177.5 s`）0 崩溃 0 失败、`PASS_FAST (60/60)`**；
  - RX 9070 `0x7550`：增量预热 `CS hit=2565/new=0, GM hit=77833/new=15977, failed=0, PASS_FAST (60/60)`；1440p 1:1 3D `newgame` 30 s 稳态 `15.67 ms/f (63.82 fps)`、搬运全 0、`cold_compile=0`、`d3d12_errors=0`，固定回归帧 `"是为了我妈才偷的"` `out_f28365_t51.0s.png` `magenta=0` / `PSNR=41.54 dB` 目检无瑕疵；
  - Wave32 WARP 75s Debug+GBV `ExitCode=0 / D3D12_DEBUG_SUMMARY total=0 / srv=0 uav=0`；`gfx10_dxil` `emit::bitcode 46/46 + wave32_equiv 5/5` 全过；`bridge_guard --report --check-inventory exit 0`（桥标记维持 **`5`**）。
- **诚实边界**：因玩家 `rdna2` 机 Tailscale `sshd` 未就绪未能直连实卡，本轮以本机同源 RDNA2 `DEV_13C0` + 逐字节相同 `32.0.21045.35002` 驱动完成全部 `96,375/96,375` 实测；独立 RX 6750 GRE 实卡待下次发版后由玩家复验闭环。


---

## 2026-12-25 描述符快照与 `CopyDescriptors` 尾帧专项改造后诚实遗留边界（回滚 tag `pre-desc-opt = 3c3cbae`，终态 `4b4414a`，详证见 [`DESC_OPT_20261225.md`](DESC_OPT_20261225.md)）

1. **[已验证收窄但未全线满足 AGENTS §4 三线，诚实留档] 描述符改造后的物理边界**：
   - 本轮将 RX 9070 1440p 1:1 3 趟纯净均值推进至 `city_1209 16.44 ms (60.83 fps, 1% low 25.33 ms, >33.3=0)`、`city_2148 16.29 ms (61.38 fps, 1% low 26.28 ms, >33.3=3 [r2/r3=0])`、`drive_real 18.31 ms (54.61 fps, 1% low 24.60 ms [1.344×, r2=1.248×], >33.3=1 [r2/r3=0])`，并将 RTX 4060 Ti 1440p `city_clean` 压至 `40.12 ms (-0.94 ms)`、`drive_clean` 压至 `49.21 ms (-2.26 ms, 1% low 115.09→68.84 ms)`。
   - **未达标项（实报不隐瞒）**：① `drive_real` 平均帧距 `<= 16.67 ms` 仍余 `+1.64 ms`（`Global GPU Busy = 17.985 ms / 93.6%`，属 GPU 渲染吞吐地板）；② 三路线 3 趟 1% low 均值仍为 `1.344×–1.613×`（超 `<= 1.25×` 线）；③ `city_2148`（`3/3r`）与 `drive_real`（`1/3r`）仍偶发 `>33.3 ms` 帧（仅 `city_1209` 在 3 趟 `5,476` 帧中归零）。
2. **[非描述符主导的剩余 1% low 根因留档]**：
   - `city_1209_s4_spike` 实证：Stage 4 将 `P380` 静态池轮换压至 `rot = 0`、1-slot `g2` 零拷贝直绑率达 `99.9%+`、`R0/R1/R2` 视图创建压降 `-44% ~ -48%` 且保持每线程 `98 KiB` L2 局部性后，`CopyDescriptors` 总 CPU 仅余 `0.53–0.91 CPU-ms/f`；残余 `3–5 ms` 单次尖峰出现在仅 2 条指令的 TLS 原子递增 `reserve` 内部（如 `Frame #26190 res=3,691.2 µs`），属 **Windows 线程时间片抢占 / 后台解压突发** 叠加 **`max_inflight = 1`（`[0x0a9437b4] = 2` 双槽限制）零在途缓冲** 所致。
   - 不改动离线着色器根签名 ABI（将 `g1` 热动态 CBV 改为 Root Constant / Root CBV）前，多槽 `g1`（`8.4k–11.9k/f`）因每 draw 至少 1 槽变动，同步 `CopyDescriptors` 已接近纯原生 CPU 下限。

---

## 2026-12-25 一批 1% low / 尾帧两路并治后状态更新与诚实边界（回滚 tag `pre-1pct-batch = 03e1f5f`，A 包 `fb376ee` + B 包 `c885a44`，详证见 [`MIP_STREAM_AND_3SLOT_20261225.md`](MIP_STREAM_AND_3SLOT_20261225.md)）

1. **[已闭环解除 TDR，保留默认关闭可选开关] RAGE `[0x0a9437b4]=2` 双槽资源环扩 3/4 槽与 `GTA6_EXP_INFLIGHT_2=1`（对应上轮 Step 5 Frame `#25419` TDR 登记）**：
   - 本轮 B 包（`c885a44`）完成了全部 10 组每帧资源环的静态审计与扩容（4 槽围栏环、3 后备缓冲、双 NULL 延迟释放哨兵、4×128 B 面包屑环、4×16 B 延迟视图清理环、`BIG0 R1/R2` `(1,3,4,4,1,3)` + 1.5× 竞技场、`0x035ddb10 UP_UAV` 4 槽 GPU 环、`sga::DynamicBuffer` 2→3 槽升级 + Update 线程最老在途围栏守卫、8 处 `g_frame_counter` 滞后 2→3 + `dxr.rs`/`tex_cooked.rs` 滞后-3）。
   - Wave32 WARP 75 s Debug+GBV OFF/ON 均 `total=0`，RX 9070 ON 稳定性门禁（`city_1209` 65 s + 多次进出 3D + 185 s / 12,446 帧自由漫游 `>33.3=0`）、全路线 3 趟跑测与 RTX 4060 Ti 16/16 趟全程 **`0` TDR / `0` `DEVICE_REMOVED` / `0` `d3d12_errors`**，`"是为了我妈才偷的"` 与开放世界 33/33 PNG `magenta=0`。
   - **结构性物理边界（保持默认 OFF 原因）**：`sga::DynamicBuffer` 在全 EXE 287 处调用点以 3 槽内联结构嵌入各 RAGE C++ 对象中，无法在不重写全引擎类布局的前提下扩至 4 槽；故 3 槽 Update+Render 实例在 `max_inflight=2`（4 帧并发）下必须由 `dynbuf_update_fence_guard` 在 Update 线程等待 GPU `Frame R-1`（实测 `3.1–6.8 ms/f` RX 9070 / `6.7–14.4 ms/f` 4060 Ti），将渲染线程节省的 `RT Record`（`-4.5 ~ -14.9 ms`）转化为 `RT Idle`（`+4.4 ~ +13.8 ms`），并引入 `+1.000` 帧输入延迟（RX 9070 `+15.6–18.0 ms` / 4060 Ti `+39.7–49.5 ms`）。双卡 3 趟实证默认 OFF 在 1% low 与输入延迟上均优于 ON，故保留 `GTA6_EXP_INFLIGHT_2=1` 为默认关闭开关。
2. **[显著收窄但未全线满足 AGENTS §4 三线，诚实留档] A 包 + B 包后 RX 9070 1440p 1:1 剩余差距**：
   - A 包（`fb376ee`）已将鼠标 800°/s 快转 `c3_mouse_fast` 的 Mip 颠簸削减 `82%–98.6%`（`16.84 → 15.68 ms / 63.76 fps`、1% low `37.41 → 24.92 ms [-12.49 ms]`、`>25ms 107 → 5.0`、`>33.3ms 16 → 0.67`），同时将默认 OFF 常规路线推至 `city_1209 16.35 ms (61.16 fps) / 1% low 23.33 ms (1.427×) / >33.3=0`、`city_2148 16.23 ms (61.63 fps) / 1% low 24.42 ms (1.505×) / >33.3=2`、`drive_real 18.07 ms (55.35 fps) / 1% low 24.23 ms (1.341×) / >33.3=0`。
   - **仍未达 §4 全部三线**：① `drive_real` 均帧 `18.03–18.07 ms` 仍高于 `16.67 ms` 线（GPU Busy `17.6–17.8 ms` 地板）；② 四路线 1% low 倍率 `1.341×–1.589×`（ON `1.366×–1.616×`）仍高于 `<= 1.25×` 线（剩余尾帧由 Windows 线程抢占导致单帧 `desc=6–23 ms` 与偶发后台解压/几何突发主导）；③ 默认 OFF 下 `city_2148`（`2/3r`）与 `c3_mouse_fast`（`2/3r`）偶发 `>33.3 ms` 帧。
3. **[既有偶发传送/退役竞态复现记录]**：
   - 本轮自动化传送跑测中复现 1 次既有 `OPEN_ISSUES.md`（2026-12-24 §3）已留档的 `0x0247480c`（`[0x075d5b50]` 延迟退役环脏虚表，`city_1209_off_r2` 首跑 `t_anc=16.58s` 传送后 `0.09s`，重跑全绿），另记录 1 次传送瞬间 `0.15s` RAGE 纯 CPU `[0x084063e0]` `sysMemSimpleAllocator::Free` 堆校验 `int3`（`doomsday.exe+0x1884a`，`c3_mouse_fast_ab_r3` 首跑，重跑全绿）；两起均非 GPU 熔断（`PRE/POST HC=0.02 ms PASS`、`d3d12_errors=0`），留待后续引擎传送/卸载竞态专轮追踪。

---

## 2026-12-25 `Present` 周期 `dxgi` 阻塞治理与空场计算底噪定位后外部验证边界（回滚 tag `pre-1pct-present = 7b0c40c`，提交 `b374428` + `2864b71`，详证见 [`PRESENT_DXGI_AND_OCEAN_CHASE_PROF_20261225.md`](PRESENT_DXGI_AND_OCEAN_CHASE_PROF_20261225.md)）

1. **[已修原生 `Present` 4 项缺陷并通过双卡/WARP 门禁，玩家 320 Hz + Adrenalin 环境待发版实测闭环] `a0001` 周期 `10/12/13` 帧 `dxgi=15–63 ms` 尖峰**：
   - 提交 `b374428` 已修复本端可确证的 4 项原生缺陷：① 释放 `g.direct_queue_lock` 于 `Present` 之前；② 默认去除与 `ALLOW_TEARING` 冲突且与 RAGE `N-1` 围栏冗余的 `FRAME_LATENCY_WAITABLE_OBJECT` / 帧尾 `WaitForSingleObject`（同宿主机 RX 9070 A/B 实证新默认 `waitable=0` 均帧 `-0.25 ms`、1% low `-0.39 ms` 优于旧 `waitable=1`）；③ 抑制同尺寸 `WM_SIZE` 冗余 `ResizeBuffers`（全量实测 `0` 次）；④ 统一 `user_mark` 截屏为 Enhanced Barrier 消除混合屏障。双卡 3D 全程 `dxgi >= 5 ms = 0`（RX 9070 海洋 `max_dxgi=0.38 ms`，4060 Ti 海洋 `1.68 ms`）。
   - **未验证外部边界（实报不隐瞒）**：自动化测试运行在 60 Hz 隐藏桌面 `WinSta0\gta6-bench`（无 320 Hz 高刷 VRR，未启用玩家侧 AMD Adrenalin Anti-Lag / Enhanced Sync / 叠加层），**无法在本机 1:1 复现玩家 `a0001` 的 320 Hz + `amdihk64.dll` 外部翻页阻塞条件**；须待下次发版后由 `a0001` 真机对比验证（含勾选/关闭 Adrenalin 驱动特性与 `GTA6_DIAG_SWAPCHAIN_WAITABLE=1` 对照）以确认是否完全归零。
2. **[宿主机并发外部 30 Hz 干扰留档] RX 9070 常规四路线绝对空闲复测**：
   - 本轮 RX 9070 验收窗口期间宿主机 `Default` 桌面持续运行 `PetitPlanet`（`~5.5%` 3D @ 30 Hz + `-3.6 GiB` 显存预算）、`GameViewerServer`（`7.9–10.2%` 视频编解码）与 `wemeetapp`，经频谱与 Rayleigh 检验（$R=0.588\text{–}0.601, z=169\text{–}181$）证实叠加了 `+0.5–0.7 ms` 均帧与 `3.0–3.7 ms` 的 30 Hz 调制并在 4 趟触发 `MEM_PRESSURE NORMAL -> MODERATE`（干净无干扰的 RTX 4060 Ti `city_clean` 实测改进 **`-1.01 ms`**）。RX 9070 纯空闲四路线绝对值待宿主机空闲后按同脚本补采。
3. **[空场计算底噪与追逐区过绘的架构性归因]**：
   - 海洋空场 `9.525 ms` 计算底噪中 **`0` 条运行时桥/废派发**，全部为 RAGE 原生体积云/水体/GI/TAA/模拟计算着色器经 DXIL 二次编译放大 `1.6×–2.2×` 指令数（极端项如 `BilateralGrid` `43.4×`、`CS_MatMulAlignedOperation` `7.6×`、`CS_IrradianceCache_ShadeVerify` `4.0×`）；不改着色器前提下已触及纯原生运行时下限，进一步压缩须依靠离线着色器编译优化或源码级重写专项。

---

## 2026-12-25 第 6 轮键鼠修复（独立分支 `fix/kbm-r6`，随 `fix/kbm-r7` 合入 `master`）诚实未实测边界（详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §14）

1. **[缺任务存档，待带存档或玩家手测确认] BUG #4 第一章“如梦方醒”洗游艇高压水枪实景**：
   - 本地存档库（`xgamesave_backup_20261219_2148` 处于前期“整装待发”约早 35 分钟）不含第一章“如梦方醒”洗游艇任务存档；本轮已通过 EXE 反汇编、`P.bin` 核查、52 项单测与 RX 9070 `r6_verify_bug4_cam` 实证 `CamFrameMouseShare` 零丢弃、`ActionNode[6..11]` 与 `142/145/642..645` 实时写入及 `RMB` 瞄准零双倍旋转（`0.00°` 对称误差），但洗游艇高压水枪任务本体待有任务存档后或由玩家手测最终闭环。
2. **[自由探索无贴身敌对 NPC，待带敌对 NPC 场景/手测确认] BUG #9-A 活体 NPC 背后潜行处决动画**：
   - RX 9070 `@mark_008`（`r6_verify_bug9a_melee`）已实证 `local_ped_has_weapon_obj` 查组件 `0x19` / `WEAPON_UNARMED (0xa2719263)` 修复后近战全族 `307..315/317/319/320` 触发、`GATE_BLOCKED = 0`、`phone=1` 零串扰与单源图标；因该自由探索存档点前方无站立敌对 NPC，活体 NPC 背后 `[LMB] 抓住` 处决进入后的 `318`/`321..325` 缠斗动画尚未在自动化脚本中触发，待玩家手测确认。
3. **[动作分发已实证，载具物理手感待玩家手测确认] BUG #5 真实自行车与摩托车物理骑行手感**：
   - RX 9070 `@city_drive`（`r6_verify_bug5_veh2`，`in_veh=1`）在解锁四轮交通车 `卡林 致远`（RAGE 同步使能全部 `255..262`）实证了 `LShift/LCtrl` 轴解耦、`S` 渐进前刹曲线（`0.091..1.000`）、`Space` 后刹/手刹无 `262` 串扰、`E` 车铃（`261`）与 `J` 兔跳（`262`）动作分发；真实骑乘自行车/摩托车时的物理压车头、翘头、刹车手感与实体 Xbox 手柄热切待玩家可见桌面手测确认。
4. **[既有 1440p 性能上限，非本轮回归] `city_1209` 1440p 1:1 单趟非回归**：
   - `r6_city_1209_1440p`（`GTA6_KBM_DIAG=0, ProfileOn=0`）测得 `17.76 ms/f (56.30 fps)`, `1% low = 31.47 ms (1.772×)`, `>33.3ms = 5 (0.3%)`, `>50ms = 0`，搬运/冷编/D3D12 错误全 `0`；未达 AGENTS §4 全部三线，属上文已登记的既有 GPU/尾帧上限边界与单趟宿主波动，非键鼠改动引入。

---

## 2026-12-25 P0 缺陷修复第 1 轮（分支 `fix/p0-audio-glyph`，待合入 `master`）：音频 Opus 队列死锁（`#6`/`#9-B`，`bd089f2`）与动态字形纹理覆写（`#7`，`d9a2eec`）诚实边界

1. **[已根因修复并通过单测 + WARP + 双卡高频压测，待长时间数小时手玩最终确认] 音频 Opus 队列头死锁（`#6`/`#9-B`，提交 `bd089f2`）**：
   - 反汇编核对原版 Xbox EXE `0x04eaa940`/`0x04eaa9b0`/`0x04eaa970`/`0x04f20900`/`0x00048390`/`0x04f20a60` 已 100% 锁定根因；单元测试 `opus_close_reset_open_prevent_bug6_queue_head_deadlock` 已 1:1 复现修前死锁并验证修后 500 轮随机队列压测 0 残留；RX 9070（`open=13,316/close=13,213/reset=564/dec=327,233`）与 RTX 4060 Ti（`open=20,824/close=20,682/reset=776/dec=405,427`）高密压测均 `err=0 / orphan_ws=0 / q_stuck=(0/0) / open_reclaim=0`。
   - **未覆盖边界**：原反馈 `#6`/`#9-B` 偶发于数小时长局或多段复杂剧情切换；自动化压测单趟为 65 s 窗口，未运行 2–4 小时连续游戏手玩，长局极低概率静音归零需合入发版后结合 `GTA6_DIAG_AUDIO=1` 玩家反馈做最终闭环。
2. **[已 1:1 复现并双卡实证恢复，待可见桌面长局全 UI 手玩复核] `cpu_access` 动态纹理局部更新覆写（`#7`，提交 `d9a2eec`）**：
   - 已在 RX 9070 `keys_stop_corner` 同存档同脚本下 1:1 复现修前「聊么」前 4 行整行空白、雪莉/布雷特缺字、返主屏 `"6条通知"`/`"聊么"` 消失，并在 RX 9070 与 RTX 4060 Ti 上双卡实证修后全部恢复、22/22 PNG `magenta=0`、`city_center` 30s 稳态 `15.65 ms (63.91 fps, >33.3=0)` 无退步、Wave32 WARP 75s Debug+GBV `total=0`。
   - **未覆盖边界**：本轮仅实测了手机「聊么」（列表/聊天页/主屏/HUD）与开场过场字幕 `"是为了我妈才偷的"`，未穷举商店菜单/图鉴/浏览器等其余所有中文 Scaleform 子界面，且 RTX 4060 Ti 未单独跑 30s `city_center` 稳态对照（仅跑手机「聊么」`37.28 ms` + 音频 `menu_3d_stress`）。因修复作用于全部 `!is_staging_buf` 动态写映射纹理的通用底层背衬与 `Q_DIRECT_0` 批刷路径，其余中文 Scaleform 子界面同源受益，待合入发版后由可见桌面手玩复核。

---

## 2026-12-25 第 7 轮键鼠 P0 修复（分支 `fix/kbm-r7`，含合入 `fix/p0-audio-glyph`，待合入 `master`）诚实未实测边界（详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §15）

1. **[反汇编 + 单测 + 空手实机已证，待带近战武器槽位存档/玩家手测确认] 手持近战武器（`GROUP_MELEE` 小刀/球棒/酒瓶等）与枪械切换实机验证**：
   - `a95dd10` 已通过 EXE 反汇编 `CWeaponInfo::IsGroup (0x00fa3040)` / `0x0049f1a0`、JOAAT 哈希精确校验（`GROUP_UNARMED=0xa00fc1e4` / `GROUP_MELEE=0xd49321d4`）、单测 `test_r7_ranged_weapon_gate_allows_unarmed_and_melee_weapons_blocks_firearms` 及 RX 9070 空手零崩溃实证；因本地测试存档 `@mark_008`（`xgamesave`）角色背包无 2 号近战武器/3 号手枪槽位，自动化脚本未能实机切出小刀/球棒与手枪做端到端对比，待持械存档或玩家可见桌面手测复核。
2. **[代码未动且 R6 已 7/7 截图实证，R7 自动化仅测到 `RMB` 聚焦去串扰] 查克武器店 `#10` 在 R7 上二次进四页签**：
   - `r7_reg_shop2` 已实证按住 `RMB` 聚焦店员写入 `307/528` 且不再误写 `315 INPUT_MELEE_BLOCK`（消除了 R6 遗留的 `315:99` 串扰）；因 `F` 触发时机落于 NPC 招呼台词中，未在本次自动化窗口二次展开四页签（`453/454` 与 R6 逐字节一致且单测全过）。
3. **[前四段 QTE 与击倒首敌已实证，终局二阶段逃离与实体键鼠/手柄手感待手测] 第一章终局《游客陷阱》完整通关与二阶段后半程**：
   - `r7_after_ch1_finale` 与 `r7_after_ch1_audio_diag` 已实机通过三段埋伏反抗 QTE（`308`）、燃烧客厅击倒红面罩劫匪、二阶段黑面罩抱摔 QTE #4（屏上 `[LMB]` 图标与 `318/321..324` 缠斗实机触发），未脚本化跑完二阶段彻底击倒并逃出燃烧房屋；且实体高刷新鼠标、实体 Xbox 手柄热切、及合入 `fix/p0-audio-glyph` 后人耳听感待玩家可见桌面复核。
4. **[既有 1440p 1% low 边界，非本轮回归] `r7_city_1209_1440p` 单趟 1% low 比例**：
   - `r7_city_1209_1440p` 30s 稳态均值 **`15.74 ms/f (63.55 fps)`** 与 **`>33.3 ms = 0`** 已达 §4 两条线，`1% low = 25.38 ms (1.612×)` 较 R6（`31.47 ms`）显著收窄但仍高于 `1.25×` 目标线（既有 GPU/流送尾帧边界，非键鼠改动引入）。

---

## 2026-12-25 PSO 热集预热时机与按需加载尖刺专项（`fix/pso-hotprewarm` 第 1+2 轮，已合入 `master`，回滚 tag `pre-pso-hotfix = 03e1f5f` / `pre-pso-hotfix-r2 = 9b2895f`，详证见 [`PSO_HOTPREWARM_FIX_20261225.md`](PSO_HOTPREWARM_FIX_20261225.md)）

1. **[第 2 轮已实现双卡干净首局（S1）大幅收口，留档无法在绑定前预热的三类物理/架构边界]**：
   - 经第 1 轮（`a2bc3dd`/`a01919f`）与第 2 轮（`5ab2df7`，随包内置表扩至 `HOT_PREWARM_MANIFEST_KEYS_HI64=3,004` [+441 GM]、`HOT_PREWARM_CS_ORIG_KEYS_HI64=1,720` [+62 CS]、`HOT_PSO_RAGE_HASHES=2,299` [+196] 并释放 Tier 2 无效 256 槽硬底），清空全部本机热键/重键/缓存重跑干净 Step 8（`--prewarm-pso --fresh`，W64 `3,198` 键 / W32 `3,199` 键）后的**干净首局（S1，零本机写回）**：
     - **RX 9070 Wave64**：`WORLD_ANCHOR fg_disk_hit` 降至 `city_1209 1/0.2 ms (-99.6% vs R1 S1)`、`city_2148 0/0.0 ms`、`drive_real 0/0.0 ms`、`newgame 0/0.0 ms`，全程 `1–31 / 1.0–6.2 ms`（`>=20ms=0`，10/10 趟锚点后 PSO `>50ms` 卡顿帧全 `0`）；
     - **RTX 4060 Ti Wave32**：`WORLD_ANCHOR fg_disk_hit` 降至 `5/55.4 ms (-93.1% vs base, -85.4% vs R1 S1)`，锚点后降至 `6/69.1 ms (-93.3% vs base, >=20ms=0, max=19.38 ms)`，全程 `11/124.6 ms`（优于第 1 轮 S2 暖局 `12/160.0 ms`），`cold_compile=0`、`NV_PerDriver_DXCache`/`D3DSCache +0.00M,+0f`。
   - **无法在首次绑定前预热的诚实边界（逐键取证）**：
     1. **启动屏即时注册即绑竞态（不影响 3D）**：`bp_id=50493`（`VS_Blit_6e5520d1_Wrapped`, `14.9–16.4 ms` on 4060 Ti）及 3 支小 CS（`1.7–4.7 ms`）虽已在内置热种子中，但 RAGE 在启动后 `t=4.4–6.5 s`（进 3D 前 ~40 s）注册后数毫秒即刻绑定，在 2 线程 NVIDIA 机上早于后台 worker 出队（`skip_live=5`）。
     2. **进入 3D 后才动态创建蓝图的延迟 Mesh PSO（`bp_id >= 74,198`）**：如 `09aff230...`（`bp_id=74198`，`wf=#1` `30.5–32.4 ms` on 4060 Ti / `0.17 ms` on RX 9070）、`71ecad8a...`（`74200`, `10.7–14.6 ms`）、`df155c06...`（`74203`, `38.2 ms`）、`4932fa1c...`（`74203/74204`, `19.4–20.2 ms`）、`ff3a322c...`（`74205`, `30.1 ms`），对应 `MS*_VS_Transform*_eb34a03f_Wrapped` 家族。它们**已在 `pso_hot_seed` 与 `pso_cache` 中**，但 RAGE 直到进 3D 当帧才首次调用 `CreatePipelineState` 并立刻 `SetPipelineState`，因此依赖引擎注册触发的 `HotPrewarmPool` 无法提前加载；后续若需彻底消除，需新设「启动期直接从 `gfx_pso_manifest` + `CookedShaderStore` 按 `disk_key` 预建并缓存 `ID3D12PipelineState` 供后续 `CreatePipelineState` 认领」的预建机制。
     3. **开放世界非确定性车流/行人稀有变体、清单外新组合与 NVIDIA 反序列化物理地板**：`nv_r2_clean_s1` 实测 74,197 个启动蓝图中仅 2 条随机车流 Mesh（`bp_id=61671/69553`）未命中内置种子（S2 即经 Tier 1 消除）；`nv_r2_clean_s2` 随机车流遇到 1 条不在 `gfx_pso_manifest.tsv.gz` 内的动态新组合（`bp_id=74206`, `c0f5a4a1...`, `8.9 ms` 冷编后写入 `plib`）。NVIDIA 上未命中的单个大 Mesh PSO 仍存在 `~11–39 ms` 纯驱动反序列化地板（`NV_PerDriver_DXCache`/`D3DSCache +0.00M,+0f`）。
     4. 本次 NVIDIA 实测仍在 RTX 4060 Ti 16 GB（12T Win10）执行，玩家原机 RTX 4070（24T Win11）与仅覆盖 DLL 不重跑 Step 8 路径的实测收益待合入发版后闭环验证。

---

## 2026-12-26 `doomsday 0.0.15`（`v0.0.15`, `seq=868`）合入与发版后诚实遗留边界（详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[AGENTS §4 三线现况]**：RX 9070 2560×1440 1:1 空闲稳态下，`city_1209 16.37 ms (61.09 fps, 1% low 23.70 ms [1.448×], >33.3=0)`、`city_2148 16.17 ms (61.84 fps, 1% low 24.50 ms [1.515×], >33.3=0)`、`drive_real 17.71 ms (56.47 fps, 1% low 23.32 ms [1.317×], >25=0, >33.3=0)`——三路线 `>33.3 ms` 全部归零，但 `drive_real` 均帧仍高出 `16.67 ms` 线 `+1.04 ms` 且三路线 1% low 倍率（`1.317×–1.515×`）仍高于 `1.25×` 目标线；`GTA6_EXP_INFLIGHT_2` 保持默认关闭。
2. **[合入后 2 项自动化脚本时机未入态说明]**：`rel015_smoke_shop_qe` / `shop_qe_v2` 未在店员台词结束后保持 `RMB` 聚焦进菜单、`rel015_smoke_veh_bike` / `veh_bike_v2` 在 `city_drive` 处交通车辆未停靠身旁未进 `in_veh=1`；因 `git diff fix/kbm-r7..HEAD -- runtime/platform/` 为 0 行差异（平台库与已通过 R6 7/7 商店截图 / R7 `in_veh=1` 的 `fix/kbm-r7` 逐字节一致且单测 `59/59 PASS`），未再加跑额外耗时脚本，实景手玩反馈（洗游艇、真实自行车物理、持近战武器切换、多卡长时稳定性、320 Hz + Adrenalin 叠加层 `Present`）继续跟踪。
3. **[已于 2026-12-26 经新账号重建闭环] GTA HUB 镜像补齐**：新账号 `doomsday-native`（ID `7287`）已自建公开仓库 `https://git.gtahub.st/doomsday-native/doomsday`（ID `1674`），推送 `main 6425cc0` 与全部 26 个 tag（与 GitHub 100% 吻合），并完整镜像 `v0.0.1`–`v0.0.16` 共 16 个 Release / 48 个资产且完成匿名下载 SHA-256 校验（详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md) 与 [`RELEASE_NAMING.md`](RELEASE_NAMING.md) §2.2）。

---

## 2026-12-26 BUG #13 飙车进城 CPU 流送与单帧纹理爆发治理（`pre-bug13` → `0c2d221`/`cf12667`/`c189241`，详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[本机 8C/16T + 60 Hz 隐藏桌面已全量实证，6C/12T 实机与 320 Hz Adrenalin 长局待玩家实测闭环]**：
   - 本轮已在 8C/16T + RX 9070 上通过 `GTA6_DIAG_DS_3D_WORKERS=2` 策略对照（`burst_seq_w2`）及 `nine1nine_prof`/`city_drive_prof`/`burst_seq`/三稳态路线证实：活跃 3D 后台并发限流、核隔离、`WorkerScratch` 零分配、`128 MiB AsyncTexStagingRing` 环回回收、`DirectLinearPipe 8 MiB` 与 32 GiB `mem_pressure` 防误触使 `fb_tot`/`pool_miss` 全降至 `0`、飙车/追逐区均帧与 1% low 显著改善且不拖慢加载/传送；
   - **未覆盖实机边界（诚实留档）**：① 本机为 8C/16T CPU，未能直接在 6C/12T Ryzen 5 5600XT 物理机上实测高速连续飙车进城的 CPU 占用曲线；② 玩家 `a0001` 原 3 帧 `1.79 s` 级联（`dxgi=200.14..200.19 ms` × 3 + `other_th=707..858 ms`）录于 `0.0.14`（`b374428` 前）且叠加 320 Hz 高刷 + Adrenalin 驱动特性，本机 60 Hz 隐藏桌面全部 11 趟均 `dxgi >= 50 ms = 0`；后续发版后须结合玩家新日志（含 `0c2d221` 新增的 `other_th[rage/tex/q]` 拆分字段）确认 6C/12T 与 320 Hz 实机表现是否完全收敛。
2. **[AGENTS §4 三线更新]**：本次治理后 RX 9070 1440p 1:1 30 s 纯净稳态测得 `city_1209 16.51 ms (60.55 fps, 1% low 24.16 ms [1.463×], >33.3=0)`、`city_2148 16.01 ms (62.48 fps, 1% low 22.47 ms [1.403×], >33.3=0)`、`drive_real 17.58 ms (56.89 fps, 1% low 23.86 ms [1.357×], >33.3=0)`；`drive_real` 均帧（`+0.91 ms`）与三路线 1% low 倍率（`1.357×–1.463×`）较 `0.0.15` 进一步收窄但仍未全线达 `<= 16.67 ms` / `<= 1.25×` 参照线，继续跟踪。

---

## 2026-12-26 PSO 热集第 3 轮专项（分支 `fix/pso-hotprewarm2` `5589e60`，已合入 `master`，回滚 tag `pre-pso-hotfix-r3 = 23e7526`，代码提交 `38316f0`，详证见 [`PSO_HOTPREWARM_FIX_20261225.md`](PSO_HOTPREWARM_FIX_20261225.md) §7）

1. **[已闭环补入随包热集并通过干净 Step 8 + RX 9070 验收] BUG #13 全部 10 条重型 PSO（含 README 8 键）与 `mark_003` Nine1Nine 24 条实跑漏键**：
   - 核查确认 BUG #13 中 6 条 `CS_RaytracingResolve` 与 `#3`/`#10` 已在 `0.0.15` Step 8 种子内，真正缺席种子的是 `#4`（`bp=69656`, `5a36bae4...`）与 `#7`（README #5, `bp=59222`, `7b414468...`），且 10/10 均缺席 `HOT_PSO_RAGE_HASHES` / `HEAVY_PSO_SEED_KEYS_W64`；提交 `38316f0` 已将上述全部键连同 `mark_003` 实跑漏出的 24 键（4 支 `CS_InterpolateStrands` + 20 支 Mesh）一并补入 `pso_heavy_keys.rs`（`MANIFEST 3,004→3,026`, `CS_ORIG 1,720→1,724`, `RAGE 2,299→2,310`, `HEAVY_W64 34→44`）。
   - 干净 Step 8 生成的 `pso_hot_seed_w64_v6.bin`（`3,224` 键，距 `cap=3,584` 留 `360` 槽，`PASS_FAST 60/60`）已逐键实证包含 BUG #13 `10/10` 与 `mark_003` `24/24`；RX 9070 `mark_003` 干净首局 S1 锚点后 `fg_disk_hit` 由 `28/30.1 ms` 降至 **`9/5.3 ms (-82.4% ms, comp 4→0)`**（合入 #13 后 `4/0.8 ms`），BUG #13 10 键与 `mark_003` 22 支启动蓝图均为 `0` 命中，3 路线稳态非回归。
2. **[继续保留的诚实架构/外部边界]**：
   - **动态延迟蓝图（`bp_id >= 74,198`）**：BUG #13 `#10`（README #8, `bp=74232`, `e5a66c4c...`）与 `mark_003` `bp=74199..74205`（含 `063cb5bd...`、`ea46d268...`、`cdef9c29...`）均已进入随包种子与 `HOT_PSO_RAGE_HASHES`，但若 RAGE 在进入 3D 当帧才调用 `CreatePipelineState` 并立刻绑定，仍受限于现有「引擎登记触发入队」预热架构，无法在蓝图创建前抢跑。
   - **清单外动态组合（`bp_id=74204`, `d0d920664c38861e26950c6871741371`）**：`mark003_fix_clean_s1` 在 `t=96.1 s` 触发 `1` 次 `17.56 ms` 冷编（`cold_compile=1 / load_miss=1`，`STUTTER_WITH_PSO=0`），已核查 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz` 为 `0` 命中；后续需经 `-RecordManifest` 扩展清单后方可纳入 Step 8 离线预编。
   - **跨卡实测与 AGENTS §4 三线现况**：本轮新增规范键双波通用，但未重租 NVIDIA RTX 4060 Ti 实跑 Wave32 干净 S1（已通过 Wave32 WARP 75 s Debug+GBV `total=0`）；且本轮未修改 3D 稳态渲染吞吐，`drive_real` 均帧（`17.62 ms`）与三路线 1% low 倍率（`1.385×–1.551×`）仍未全线满足 AGENTS §4 三线。

---

## 2026-12-26 第 8 轮键鼠修复（分支 `fix/kbm-r8` `1b41d88`/`e55dda3`，已合入 `master`）诚实未实测边界（详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §16）

1. **[已实机验证同类交互式脚本场景，待玩家原任务存档复核 exact 节点] BUG #12（船长小屋握手）与 BUG #14（杰森室内雨窗对话）原任务剧情节点**：
   - 本地现有存档（`xgamesave` / `saves_test_openworld_1209` `垂钓`、`xgamesave_backup_20261219_2148` `管道活`/`整装待发`、`saves_backup_20261209_user` `序幕` 与 `NewGame`）均不含 `a0001` 原任务进度节点；本轮已在 RX 9070 上实机验证同源脚本场景机制（`NewGame` 开场 `sid=0x3, scene=1` 长按 `E` 写 `533/542` + 过场内 `ESC` 暂停/恢复，以及安全屋起床 `sid=0x13/0x14, scene=1` 长按 `LMB` 写 `708` / 长按 `E` 写 `706`），`a0001` 船长小屋与雨窗原剧情实景待玩家合入发版后手测闭环。
2. **[EXE 反汇编 + 单测 + 自由漫游零泄漏已证，待含手持线索道具的任务存档/玩家手测实机闭环] BUG #16（唐尼拖车内手持照片/笔记本 `[X] 翻转` / `[Y] 显示文字`）**：
   - 本地无触发唐尼拖车任务线索道具（照片/笔记本）的剧情存档，自动化无法在 `3d_active` 下进入真实 `CTaskItemInteraction::IsInspectingItem == true` 状态；已通过 EXE 反汇编精确核实 `0x04f3e9a0` / `0x009cca30` / `0x03084940`（`HASH_UI_INSPECT_TEXT = 0xc2da7498`）、单测 `test_non_pause_3d_menu_context_gate_matrix`（含 5b/5c 手持检视矩阵）及 RX 9070 实机证实手机 `X`（`398/427/386`）正常且自由漫游 `X/Y/Q/E` `MenuAny` `100% GATE_BLOCKED` 零泄漏，待玩家在手持照片/笔记本实景中实测确认 `X` 翻转、`Y` 显示/隐藏文字及 `INSPECT_TEXT` 打开后的翻页/滚轮手感。
3. **[自动化时机未入态，代码 0 行改动] `#5` 载具/自行车与安全屋床睡觉/台球复跑**：
   - `r8_reg_bug5_veh` 在 `city_drive` 处因随机车流未停靠身旁未触发 `in_veh=1`（`pc_kbm_config.rs` 与 `master` 为 `0` 行差异，已于 R6/R7 实机通过）；安全屋床睡觉 `X` 与台球瞄准在本轮未重复跑独立脚本（对应 `eval_3d_menu_ctx_detail` 非手持 `MenuNoWheel` 与鼠标轴路由经单测全覆盖）。
4. **[未动原生渲染/流送，记录既有 1440p 1% low 边界] `r8_city_1209_1440p` 单趟指标**：
   - 2560×1440 1:1 30 s 稳态 `16.46 ms/f (60.74 fps)`、`>33.3 ms = 0` 已达 §4 两条线，`1% low = 23.32 ms (1.417×)` 略优于 `0.0.15`（`23.70 ms`），仍高于 `1.25×` 参照线（既有 GPU/流送尾帧边界，非键鼠改动引入）。

---

## 2026-12-26 `doomsday 0.0.16`（`v0.0.16`, `seq=881`）发版后诚实遗留边界（详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[AGENTS §4 三线现况]**：RX 9070 2560×1440 1:1 30 s 稳态最终验收（`0147227`）：`city_1209 15.92 ms (62.80 fps, 1% low 23.49 ms [1.476×], >33.3=0)`、`city_2148 16.41 ms (60.95 fps, 1% low 24.21 ms [1.475×], >33.3=0)`、`drive_real 17.55 ms (56.98 fps, 1% low 23.92 ms [1.363×], >33.3=0)`（候选 `78efd6a`：`16.19 / 15.76 / 17.57 ms`，`1.405×–1.460×`）。三路线 `>33.3 ms` 全归零，但 `drive_real` 均帧与三路线 1% low 倍率仍高于目标线；`GTA6_EXP_INFLIGHT_2` 保持默认关闭。
2. **[待玩家实机闭环项]**：6C/12T 物理机（如 Ryzen 5 5600XT）高速飙车进城 CPU 曲线与 320 Hz + Adrenalin 叠加层长局需靠 `0.0.16` 新日志反馈；键鼠 `#12/#14/#16`（船长小屋握手、雨窗对话、唐尼拖车手持照片/笔记本检视）原剧情精确节点待玩家实机复测确认。
3. **[本版未覆盖环境与镜像]**：发版窗口期间远程 RTX 4060 Ti（`nvgpu`）`Connection refused` 不可达，未追加 `0.0.16` N 卡真卡复测（已过 Wave32 WARP 75 s Debug+GBV `total=0`）；GTA HUB 镜像已于 2026-12-26 经新账号 `doomsday-native`（ID `7287`）重建公开仓 `https://git.gtahub.st/doomsday-native/doomsday`（ID `1674`）并补齐 `main` + 26 tag + `v0.0.1`–`v0.0.16` 全 16 个 Release（48 资产）与匿名 SHA-256 校验。

---

## 2026-12-26 PSO 热集第 4 轮专项：动态蓝图 `G6SD0001` 预加载与 `bp_id=74204` 清单补录收口（分支 `fix/pso-hotprewarm2` `6bea83f`，已合入 `master`，回滚 tag `pre-pso-hotfix-r4 = 5589e60`，代码提交 `1af5303`，详证见 [`PSO_HOTPREWARM_FIX_20261225.md`](PSO_HOTPREWARM_FIX_20261225.md) §8）

1. **[已以纯原生通用机制闭环解决并实证清零] 第 2/3 轮遗留的两类核心缺口**：
   - **动态延迟蓝图（`bp_id >= 74,198`, `reg_post=1`，含 BUG #13 README #8 `e5a66c4c...`）**：新增零 DXIL 落盘的 `G6SD0001` 描述符包（`pso_hot_seed_descs_w{wave}_v6.bin`, `1,600` 项 `94,172 B`）与启动期 `DynPreloadRunner`（复用 `OD_STORE.shader_pool` + `G6PR` 于 `WORLD_ANCHOR` 前异步 `LoadPipeline` 预加载，`register_gfx_blueprint` O(1) 校验 `(disk_key, rts0_idx)` 零毫秒认领，退出时于 `plib` 之前清零释放）。RX 9070 `mark_003` Nine1Nine 干净 S1 实证 **`7/7`（100%）** 锚点后动态蓝图 `0.000 ms` 认领（`dyn_preload=(loaded=248, claimed=235→242, live=6, 18.4 ms, miss=0, race=0, rts0_mm=0)`），`city_1209`/`city_2148`/`drive_real` 动态 Mesh 蓝图同样 100% 认领。
   - **清单外 `17.56 ms` 动态冷编 `bp_id=74204`（`d0d920664c38861e26950c6871741371`）**：经 128-bit `blake3` 密码学唯一匹配恢复为 `MS_VS_Transform_eb34a03f_Wrapped + PS_Textured_Eight_e0305669_Wrapped`（`rts0=529`, `db=0`, `col0_hi64=0x1e86384c6620d9d0`），补入 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`（`106,566 → 106,567` 行）与内置热集；连同第 3/4 轮全部 25 条 GM / 2 条 CS / 28 条 `rage_hash` 补表后，RX 9070 全部 11/11 趟实测 **`cold_compile = 0`、`load_miss = 0`、`fg_fresh_pso = 0`、`HEAVY_MAT = 0`、锚点后 PSO `>50 ms` 卡顿帧 `= 0`**；`mark_003` 干净 S1 锚点后 `fg_disk_hit` 压至 **`5 / 1.7 ms`（`max=0.42 ms`, `-92.6%` vs R3）**，`city_1209_r2` 与 `city_2148_r2/r3` 全程 `fg_disk_hit = 0 / 0.0 ms`。
2. **[诚实留档：确实无法靠当前机制预知/预热的残余项与长期方案]**：
   - **A 类 — 开放世界随机街景/车流/NPC/VFX 启动蓝图（`not_in_seed`）**：`mark_003` 干净 S1 残余 `7` 条（`1.9 ms`, `max=0.42 ms`）、`city_1209` `6` 条、`city_2148` `5` 条、`drive_real` `14` 条（均在 `pso_cache` 中，单条 `0.09–1.44 ms`，`0` 冷编、`0` 卡顿帧）。因引擎共注册 `74,198` 个启动蓝图而 `PSO_LRU` 有界上限为 `4,096`（`HotPrewarmPool cap = 3,584`，内置种子现为 `3,251`），无法为非确定性随机生成穷举预加载；由本地 `G6HK0002` 热键写回自动覆盖次局（已实证次局 `city_1209_r2` / `city_2148_r2,r3` 全程 `0/0.0 ms`）。
   - **B 类 — 阶段 DXIL 延迟至 3D 才注册的 `3–5` 个动态 Gfx PSO（`skip_sh = 1..5`）**：如 `city_1209_clean_s1` `wf=#1` 的 `bp_id=74198`（`bd4ac700...`, `VS_BlitWorld_f2baa29c + PS_BlitDiffuse_f2baa29c`, `rts0=0`, `0.34 ms`）与 `newgame_clean_s1` 2 个动态 Gfx（`0.20–0.35 ms`，`sh 12,520→12,523`）。因 `G6SD0001` 故意零 DXIL 落盘而从 `OD_STORE.shader_pool` 取字节，首次进 3D 前尚无对应 DXIL 指针。**长期方案**：在 `DynPreloadRunner` 对 `shader_pool` 未命中的极少数阶段直接按 `G6PR` 索引从只读映射的 `assets/shaders.rpf` 借用 DXIL 字节完成 `LoadPipeline`（零额外磁盘开销）。
   - **跨卡实测与 AGENTS §4 三线现况**：`G6SD0001` 双波通用且已过 Wave32 WARP 75 s Debug+GBV（`total=0, plib rc_after=0`），但本轮未重租 NVIDIA RTX 4060 Ti 实跑 Wave32 干净 S1；3 路线 3 趟稳态（`city_1209 15.71 ms [63.65 fps, >33.3=0]`、`city_2148 16.34 ms [61.19 fps, >33.3=2/3r]`、`drive_real 17.54 ms [57.00 fps, >33.3=0]`）较 R3 无回归且 `city_1209`/`drive_real` 优于 R3，但 `drive_real` 均帧与三路线 1% low 倍率（`1.366×–1.527×`）仍未全线满足 AGENTS §4 三线（本轮未修改稳态渲染管线）。

---

## 2026-12-26 主窗口 0.0.16 后第 1 轮：合入 PSO 热集第 4 轮（`1c013dd`）与 `drive_real` / 1% low 热点定性（只测不改，详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[AGENTS §4 三线与 `drive_real` `+0.9–1.0 ms` 定量归因]**：
   - RX 9070 1440p 1:1 纯净 `PROF=0` 30 s 验收（`1c013dd`）：`city_1209 15.92 ms (62.82 fps, 1% low 23.90 ms [1.501×], >33.3=0)`、`city_2148 16.23 ms (61.61 fps, 1% low 24.25 ms [1.494×], >33.3=0)`、`drive_real 17.65 ms (56.64 fps, 1% low 23.78 ms [1.347×], >33.3=0)`。
   - 测量实证 `drive_real` 运行时搬运/桥开销为 `0`；均帧超出 `16.67 ms` 来自 **GPU 吞吐地板（`TRACE` `gpu_busy=17.35 ms` / `PROF=1` `18.19 ms [93.9%]`, `[3C]` Pass 总和 `20.637 ms` 较 `city_1209` 重 `+2.020 ms`）** 与 **`Q_DIR` 帧内气泡（`1.43–1.61 ms/f`）** 叠加。净增项全为沿海高速驾驶真实渲染负载（`CS: Water/Ocean/Wind +0.809`、`CS: Volumetrics +0.498`、`GFX: 3RTV+DSV 1440p 植被/Alpha +0.491`、`GFX: Shadow Depth +0.469`、`GFX: Other Raster +0.376`、`RTAS +0.191`、`CS: Shadows/GI/RaytracingResolve +0.520 ms`），压缩至 `<16.67 ms` 需由 **着色器源码化**（重型 Compute）+ **`#11` 渲染性能**（GBuffer/Other Raster/Shadow）+ **主窗口**（消 `1.4–1.6 ms` `Q_DIR` 气泡）共同消化。
2. **[`1% low` 尾帧主因定性与新线索留档]**：
   - 全 34 个最慢 1% 帧与 365 条 `STUTTER_FRAME` 实证 **`pso=0.00 ms`、`pres_dxgi=0.10–0.12 ms`、`other_th.tex=0.00 ms`、`other_th.q=0.00 ms`**；
   - `1% low` 偏高（`1.35×–1.50×`）由 **`max_inflight=1` 单在途帧串行围栏等待（`other_th.rage 7.38–7.78 ms`）叠加 CPU 录制尾帧与后台流送突发** 驱动：`drive_real` 最慢 1%（`+6.38 ms`）中 `gpu_busy` 占 `34% (+2.18 ms)`、**`cpu/sync_gap` 占 `66% (+4.20 ms)`**（且 17/17 集中在进城 `t_settle=20–32s`, `draws 6,287→8,512`, `bg_dec 4.25→12.41 ms`）；`city_1209` 最慢 1%（`+7.53 ms`）中 `gpu_busy` 仅占 `11% (+0.84 ms)`、**`cpu/sync_gap` 高达 `89% (+6.69 ms)`**（`cl_flush_barriers_rage 3,145–4,288/f`、`ExecuteIndirect(max=1) 6,753–7,485/f`、`CopyDescriptors 83k–96k/f`、`CL::Reset`、`sidecar_lazy_upload 0.25–1.51 ms`、`bg_dec` 峰值 `47.3 ms`）。
   - **[待下轮主窗口排查新线索] `drive_real` 短周期同 VA 纹理驱逐重传**：`r4m_drive_real_prof` `[2D]` 在本地显存余量 `-7.30 GiB`（`8.12 / 15.42 GiB`）下录得 **`exact_1to1_nonzero_reloaded = 7,260 (568.79 MiB, same_va=6,909)`**，其中 **`<0.1 s` 占 `6,765` 次（`93.2%`, `p50=42 ms`）**（`city_1209` 仅 `84` 次），同步抬升 `DirectStorage Zlib` 至 `4.45 ms/f`（峰值 `53 ms`）；下轮需先定位该 6,765 次 `<0.1 s` 重传的 exact 来源，再决定治理方式。

---

## 2026-12-26 主窗口 0.0.16 后第 2 轮：`1% low` 录制尾帧治理与 `drive_real` 纹理驱逐定性（`pre-main-r2 = e77f964` → `73b7168`，详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[已 100% 定性为原版 RAGE 行为，不加假 pin；移植层伴生重解缺陷已由 `73b7168` 根治] `drive_real` 短周期同 VA 纹理驱逐重传（`str_idx=0x53be` & `0x4820`）**：
   - 经 `20261226_main_r2_diag` 实机取证与 EXE 反汇编，上轮 `exact_1to1_nonzero_reloaded = 7,163–7,260`（`568.79 MiB, p50=42 ms`）100% 锁定为原版 RAGE 在汽车旅馆坐标 `(-2353, -5535)` 对 **`str_idx=0x53be`**（`nb_15b_slod1_children`, `levels.rpf@0xc8cef4000`, `166` geoms + `31` 张 1D tint palette 纹理）与 **`str_idx=0x4820`**（`bk04_apt_1_gfa_bespoke_lod`, `levels.rpf@0x12400a000`, `5` geoms）的 7 帧周期远距 LOD 切换（驱逐链 RVAs：`0x258b87b` / `0x4db64d0` / `0x258be00` / `0x258ca80` / `0x2590e60`）；该现象在 A1 前 8 GiB 池同样存在、0 报错/0 拒绝、离开该区域或 `newgame` 即归零，属于原版流送判定而非显存压力或移植故障。
   - 遵循 `AGENTS.md §1` 禁止伪造/扭曲引擎行为原则，**不在 RAGE 流送层对上述资产加假 pin**；移植层真正存在的放大缺陷（`dxr_geom_sidecar.rs` 在每次 `dtor`/`va_unmap` 清空缓存致 30 s 重复解压 `37,546` 次 / `2.003 CPU-ms/f` / `18` 次 `REC_WRK >250 µs` 停顿）已由 `73b7168` 有界 `recent_dtor (1024)` → `hot_repeat (<=512 keys)` 守卫根治（`sidecar+zlib` 跌出 Top-30，`REC_WRK >250 µs` `18 → 6`、`max 1.05 → 0.45 ms`）。
2. **[EXE 反汇编确证维持默认关闭] `sga::DynamicBuffer` 内联 3 槽布局与 `GTA6_EXP_INFLIGHT_2=0`**：
   - 反汇编 `0x05121550` / `0x024959d0` / `0x05d159a0` / `0x05eb2d00` / `0x04e6cf90` 证实：`max_inflight=1` 下 `STUTTER_FRAME` 录得的 `other_th.rage`（`0x43c421e`, `7.38–7.78 ms`）系 Update 线程正常的帧步调空闲等待；`sga::DynamicBuffer` 每对象仅内联 3 个槽位，在不重构引擎对象布局前提下绕过 RAGE 偷换槽位存在数据竞争风险，因此继续维持 **`GTA6_EXP_INFLIGHT_2=0` 默认关闭**。
3. **[诚实未覆盖与 AGENTS §4 剩余差距]**：
   - **宿主机下午后台并发干扰与绝对空闲复测**：本轮 `20261226_main_r2_final` 下午 3× 纯净 `PROF=0` 矩阵（`city_1209 16.67 / 24.34 ms`, `city_2148 16.78 / 28.17 ms`, `drive_real 18.08 / 25.16 ms`）期间宿主机持续存在 `wemeetapp`+`dwm`+`Antigravity`（`1.04–2.67%` 3D 占用；`ab2` 时段达 `4.65–4.89%`，Batch A2 `city_1209_r2` 更曾出现外部显存预算骤降至 `12.31 GiB` 触发 `MEM_PRESSURE MODERATE`），使下午原始帧耗时较上午绝对空闲偏高 `+0.43–0.75 ms`；而同会话 `ab2`、`PROF=1` 与 `FRAME_TRACE` 均已独立证实净收益（均帧 `-0.42–-0.76 ms`、1% low `-0.46–-2.33 ms`、`GPU busy -0.56–-0.74 ms`）。绝对空闲三路线基线留待宿主机空闲后按同脚本补采；
   - **`newgame_mom` 种子路径时序说明**：`final/newgame_mom`（`out_f25543_t51.0s.png`, `magenta=0`, 稳态 `13.81 ms / 1% low 24.14 ms`）执行于 Batch A2 修正 Step 8 `cwd=assets` 将 `pso_hot_seed*` 写至 `assets\build\` 之前，故该趟 `fg_disk_hit=112/33.3 ms (ge20ms=0, cold_compile=0, load_miss=0)`；迁移至 `build\` 并清空本机热键后的 Batch B 干净 S1 `city_1209_s1_r1` 已实证 `WORLD_ANCHOR fg_disk_hit=1/0.3 ms`、全程 `2/0.5 ms`；
   - **跨卡未覆盖**：远程 NVIDIA RTX 4060 Ti（`nvgpu`）本轮未测（代码零厂商分支且已过 Wave32 WARP 75 s Debug+GBV `total=0`），合入发版前建议在 `nvgpu` 恢复可达后补做 Wave32 复测；
   - **AGENTS §4 三线剩余差距**：`drive_real` 1440p 1:1 GPU 吞吐地板现已压至 `16.79 ms`（`FRAME_TRACE`, 较 R1 `17.35 ms` 降 `-0.56 ms`），仍略超 `16.67 ms` 且三路线 `1% low / avg`（`1.35×–1.46×`）仍高于 `1.25×` 参照线，后续须由着色器源码化（`arch/shader-source`）与 `#11` 渲染性能（`fix/bug11-veg-raster`）继续消化 GPU 吞吐地板。

---

## 2026-12-26 BUG #11（追杀区植被/粒子光栅 19 fps）`PcProgram +0x27` 原生修复与诚实遗留边界（分支 `fix/bug11-veg-raster`，已合入 `master`，详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[已根因定位并通过单测 / WARP / RX 9070 22 趟验证，待带剧情任务存档或玩家 `a0001` 最终复核] BUG #11 GPU 粒子 `slot 0` 雪崩失控（提交 `1808602`）**：
   - 根因：自 `3c955fc63` 起 `runtime/native/src/cmdlist.rs` 中 `struct PcProgram` 将 `views[0][1]=srvs (0)` 放在 `+0x27`（覆盖原版 RAGE `ComputeProgram +0x10f` / `GraphicsProgram +0x57` 的 `root_const_words`），致 3 处未改写 RAGE 分发器（`0x04f25bb1`、`0x04fd7533`、`0x024955ee`）跳过 `SetComputeRootConstants(emitter_slot, 0)`，全部发射器挤入 `slot 0` 每帧累加 `+64 * K` 个不死零化幽灵粒子（未修基线 `truck_bush_repro` 探针实测 `max_s0 = 45,445`，`s0 > 64` 占 `225/465` 采样）。
   - 修复与验证：`1808602` 重排 `PcProgram` 令 `constants[1]=words` 回归 `+0x27` 并增加编译期布局断言与单测；5-crate 单测 `256/256 PASS`、`bridge_guard --report --check-inventory EXIT 0`（`runtime/ 129,610` 行，桥标记维持 **`5`**）、Wave32 WARP 75 s Debug+GBV `total=0 / srv=0 uav=0`；RX 9070 9/9 趟粒子探针修后实测 **`max_s0 = 12, s0 > 64 = 0`**，`truck_bush_repro 21.76 → 19.05 ms (+6.54 fps)`、`ptfx_CS_lightAtlas_Sprite P95 1.858 → 0.047 ms (-97.5%)`、`acc_mark003_shoot_bush` 103 活发射器下 5 支粒子 CS 仅 `0.174 ms/f`、`acc_mark004_clean 16.08 ms (62.17 fps, >33.3=0)`，三路线非回归无退步，22/22 PNG `magenta=0`。
   - **未覆盖边界**：本地存档库不含剧情任务“再次营救唐尼”摩托追逐存档，无法 1:1 复跑原剧情摩托撞灌木过场；剧情任务实景闭环待合入发版后由玩家 `a0001` 复核。
2. **[外部 320 Hz + Adrenalin 环境未复核边界] 玩家 `a0001` 瓶颈 B 周期 `dxgi=51–63 ms` 尖峰**：
   - `0.0.15` (`b374428`) 已修原生 `Present` 持锁/Waitable-Tearing 冲突与冗余 `ResizeBuffers`，本机 60 Hz 隐藏桌面 22 趟全程无 `dxgi` 阻塞，但是否在 `a0001` 320 Hz + AMD Adrenalin（`amdihk64.dll`）真机完全归零仍待玩家实机回传。
3. **[着色器源码分支交接清单] 粒子与前向半透明着色器 DXIL 二次编译膨胀**：
   - `PcProgram +0x27` 修复后剩余开销属正常几何/阴影/散射/GI 与 DXIL 二次编译膨胀（不属运行时 bug，已按 RGA `gfx1201` 与 `shader_xlat_cost.tsv` 量化交接）：`ptfx_CS_lightAtlas_Sprite`（`52.2 KB` DXIL, **`166 VGPR`**, `44.7 KB` ISA）、`CS_UpdateParticles`（`91.0 KB` DXIL, `84 VGPR`, **`88.2 KB` ISA**）、`ptfx_CS_lightAtlas_NonLocalLights_Sprite`（`32.5 KB` DXIL, `89 VGPR`, `24.5 KB` ISA）、`CS_DrawBatch`（`28.1 KB` DXIL, `68 VGPR`, `25.0 KB` ISA）、`PS_Textured_Eight_*`（`1RTV+DSV` 车窗/车辆 Alpha，`W32→W64` `183–230 VGPR`, `1.91×–3.15×` 指令膨胀与占用率腰斩）以及既有 `BilateralGrid`（`43.4×`）、`CS_MatMulAlignedOperation`（`7.6×`）、`CS_IrradianceCache_ShadeVerify`（`4.0×`）。
4. **[按 AGENTS §2 登记动态清单外 Mesh PSO 键（供 PSO 预热分支补入）]**：
   - 本轮未改基线 `23e7526` 在 `base_mark004_prof` 捕获 1 条动态清单外 Mesh PSO 冷编：`kind=mesh`, **`key=d43ef9f76168da1db9d0b6703eddf14c`**, **`rage_hash=0x520ee70e6ad6e378`**（`size=592, db=0, compile_ms=614.8`）；修后全部 22 趟实测 `cold_compile=0 / load_miss=0 / fg_fresh_pso=0` 未再触发，特此按 §2 记录该键供 PSO 预热分支纳入随包内置清单。
5. **[AGENTS §4 三线诚实边界]**：
   - 本轮 `1808602` 后 RX 9070 1440p 1:1 3 趟纯净稳态：`city_1209 16.47 ms (60.70 fps, 1% low 25.48 ms [1.547×], >33.3=2)`、`city_2148 16.20 ms (61.72 fps, 1% low 24.00 ms [1.481×], >33.3=1)`、`drive_real(2148) 18.37 ms (54.44 fps, 1% low 25.36 ms [1.381×], >33.3=0)`；`drive_real` 均帧与三路线 1% low 倍率仍未全线达 §4 参照线（属既有 GPU 吞吐与尾帧边界，非本轮回归）。

---

## 2026-12-26 PSO 热集第 5 轮专项：动态 Gfx 阶段 DXIL 只读 `shaders.rpf` 借用（`G6SD0002`）收口 B 类残余（分支 `fix/pso-hotprewarm2`，已合入 `master`，回滚 tag `pre-pso-hotfix-r5 = 6bea83f`，代码提交 `14404c5` / `cdb7f7f` / `ead4806`，详证见 [`PSO_HOTPREWARM_FIX_20261225.md`](PSO_HOTPREWARM_FIX_20261225.md) §9）

1. **[已闭环清零并经 11/11 趟 RX 9070 + Wave32 WARP 实证] 第 4 轮 B 类残余（`3–5` 个阶段 DXIL 延迟至 3D 才注册的动态 Gfx PSO）**：
   - 将伴随描述符包升级为向后兼容的 **`G6SD0002`**（`pso_hot_seed_descs_w{wave}_v6.bin`, `110,400 B` [`+15.8 KiB` vs `G6SD0001`], `1,600` 项, `rpf_stages=3,379/3,385 [99.82%]`, Step 8 32 阶段自检 PASS），复用 `G6PR_STORE` 已映射的只读 `assets/shaders.rpf` 视图（零 DXIL 落盘、零额外 mmap、零全文件拷贝）；当 `DynPreloadRunner` 在 `OD_STORE.shader_pool` 未命中阶段时，以 5 层 fail-closed 校验（越界/`SGD5` 头/raw deflate 长度/`DXBC` 魔数/128-bit `blake3`）借用单阶段字节完成原生 `ID3D12PipelineLibrary1::LoadPipeline` 并即刻释放临时缓冲。
   - `ead4806` 进一步将 `DynPreloadRunner` 精炼为 `DecodeOnly`（早预解码 `3.83–6.33 ms`，0 次 `LoadPipeline`）+ `Preload`（严格等待 `reg_unique >= 74,100 && reg_mesh >= 15,900` 且 `HOT_PREWARM_INFLIGHT == 0`），避免早醒抢跑与并发重叠，将 RPF 借用收敛至全部 11/11 趟稳定 **`4` PSOs / `5` 阶段 / `22.3 KiB` / `0.11–0.13 ms` / `fail=0`**（`DynPreload` 共 `22` 条 `3.7–4.6 ms`）。
   - **RX 9070 11/11 趟全量实测结果**：**B 类动态 Gfx 残余（`city_1209 wf=#1 bd4ac700`、`newgame e0c10bc6`/`a1eb456c` 等）全 `0 / 0.0 ms`**；全部 11/11 趟 **`WORLD_ANCHOR fg_disk_hit = 0 / 0.0 ms`**、`cold_compile = 0`、`load_miss = 0`、`fg_fresh_pso = 0`、`RPF_FAIL = 0`、`HEAVY_MAT = 0`、`STUTTER_WITH_PSO = 0`、`plib=(released=1, rc_after=0)`、`dyn_released == dyn_destroyed_to_0`、`DxcCache/DxCache/D3DSCache +0.00M,+0f`；`mark_003` 干净 S1 全程 `fg_disk_hit` 压至 **`1/0.3 ms (-84.2% vs R4)`**、`newgame` 干净 S1 压至 **`1/0.5 ms (gfx=0, -61.5% vs R4)`**、`city_2148` 压至 **`2/0.7 ms (gfx=0)`**、`city_1209` `gfx=0`。
2. **[继续诚实留档的残余边界（均在预期内，无隐瞒）]**：
   - **A 类 — 开放世界随机街景/车流/NPC/VFX 启动蓝图（`not_in_seed`，本轮不在改造范围）**：RX 9070 5 路线干净 S1 残余 `1–12` 条（`0.3–6.9 ms`，`0` 冷编、`0` `>50 ms` 卡顿帧），受 `PSO_LRU = 4,096` / `HotPrewarmPool cap = 3,584` 物理容量上限约束，由次局 `G6HK0002` 本地写回自动吸收。
   - **1 条 EXE 内嵌 `rts0=557` 条目（`14935b4f8df1885df7e247638051d20e`）**：`G6SD0002` 全部 `6/3,385` 个 `rpf_payload_len == 0` 阶段属于 3 条 EXE 内嵌 `Sh#1`/`Sh#2` 条目（物理不在 `assets/shaders.rpf` 内），其中 2 条启动即注册，仅 `14935b4f` 于 3/11 趟（`city_1209_s1`、`city_2148_s1`、`newgame_s1`）触发 `skip_sh=1` 且在全部 11/11 趟中 **`0` 次引起前台 `fg_disk_hit`**（`gfx=0`），按 fail-closed 原则保留不强求。
   - **跨卡实测与 AGENTS §4 三线现况**：`G6SD0002` 双波通用且已通过 Wave32 WARP 75 s Debug+GBV（`total=0`, `srv=0 uav=0`, `plib rc_after=0`），本轮未重租 NVIDIA RTX 4060 Ti 实跑 Wave32 干净 S1；RX 9070 3 路线 3 趟稳态（`city_1209 16.61 ms [60.20 fps, 1% low 25.38 ms, >33.3=2/3r]`、`city_2148 16.65 ms [60.05 fps, 1% low 27.25 ms, >33.3=4/3r]`、`drive_real 17.92 ms [55.80 fps, 1% low 24.60 ms, >33.3=0/3r]`，稳态窗在所有后台预热线程退出 25+ s 之后，波动系宿主机常规后台进程环境噪声）中 `drive_real` 均帧、三路线 1% low 倍率（`1.373×–1.637×`）与市区偶发 `>33.3 ms` 帧仍未全线满足 AGENTS §4 三线（本轮未修改稳态渲染管线）。
   - **中间提交排查留档**：研发迭代中 `cdb7f7f`（修复前存在 `DynPreload` 与 4 线程 `HotPrewarmPool` 并发重叠）曾在 `city_1209_clean_s1` 退出释放 `plib` 时出现 1 次 `D3D12Core.dll+0x108435`（`0xC0000005`）退出崩溃；按 AGENTS §6.4 停跑反汇编定位并在 `ead4806` 引入 `HOT_PREWARM_INFLIGHT == 0` 门控消除并发重叠后，WARP 75 s Debug+GBV 与终版 RX 9070 **11/11 趟 `0` 崩溃**（`ExitCode=0`, `plib rc_after=0`）。

---

## 2026-12-26 `doomsday 0.0.17`（`v0.0.17`, `seq=904`）三通道发版后诚实遗留边界（详证见 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[AGENTS §4 三线现况]**：RX 9070 2560×1440 1:1 30 s 稳态 3 趟均值（`5a97a20`, 宿主机背景 3D `1.03–1.92%`）：`city_1209 16.95 ms (59.01 fps, 1% low 25.11 ms [1.482×], >33.3=0/3r; r2 16.49 ms / 23.66 ms)`、`city_2148 16.53 ms (60.51 fps, 1% low 26.95 ms [1.631×], >33.3=2/3r)`、`drive_real 17.85 ms (56.01 fps, 1% low 26.41 ms [1.479×], >33.3=3/3r)`；BUG #11 专项 `bug11_mark003 15.36 ms (65.09 fps, 1% low 19.45 ms [1.266×], >33.3=0)`、`bug11_mark004 14.98 ms (66.75 fps, 1% low 20.78 ms [1.387×], >33.3=0)`。`drive_real` 均帧与三路线 `1% low` 倍率仍未全线满足 §4 参照线，`GTA6_EXP_INFLIGHT_2` 保持默认关闭，后续由着色器源码化与 0.0.18+ 专项继续推进。
2. **[待玩家实机闭环项]**：BUG #11 原剧情摩托追逐节点（本地无任务存档，已在 `mark_003`/`mark_004` 同点位与粒子探针验证）、键鼠 `#12/#14/#16` 原剧情点位、6C/12T 物理机高速进城曲线及 320 Hz 高刷 + Adrenalin 叠加层长局表现待玩家 `0.0.17` 实机回传闭环。
3. **[未覆盖环境]**：本版未追加远程 NVIDIA RTX 4060 Ti（`nvgpu`）真卡复测（已过 Wave32 WARP 75 s Debug+GBV `total=0 / plib rc_after=0` 且无厂商渲染分支）。
4. **[不进 0.0.17 的已审分支]**：超分 Phase 1（`features/upscale-settings-design`）、PSO 架构第 2 步（`arch/pso-create-time`）、着色器源码化（`arch/shader-source`）与 Mods 均按版本线留至 `0.0.18+`。

---

## 2026-12-26 `doomsday 0.0.17a`（`v0.0.17a`, `seq=910`）键鼠狂点 QTE 热修三通道发布与诚实遗留边界（合自 `fix/kbm-r9` `696d9a6`/`eac5ba8`，详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §17 与 [`archive/progress/PROGRESS_2026-12-26.md`](archive/progress/PROGRESS_2026-12-26.md)）

1. **[已合入 `master`、经完整 `13.60 MiB` 缓存与第一章终局成对正/负对照验收并完成三通道发布]**：
   - 双层根因（`apply_native_kbm_action` 缺失 `[ActionNode+0x34/+0x38]` 原生事件派发 `0x041c6040`；`KbmCollector` 布尔 `held | latch` 吞没快速连点边沿）已由 `696d9a6`（仅改 `pc_kbm.rs` + `bridge_inventory_items.md`）纯原生闭合并随 `doomsday 0.0.17a` 上线国内源 / GitHub `v0.0.17a` / GTA HUB `v0.0.17a`；`16/21` 文件与 `0.0.17` 逐字节一致（`0.0.17 → 0.0.17a` 跳过全部 Steps 1–8）。
   - **完整 `13.60 MiB` Step 8 缓存复验**：RX 9070 1440p 1:1 30 s 纯净稳态 `city_1209_s1 16.32 ms (61.27 fps, 1% low 24.24 ms [1.485×], >33.3=0, fg_disk_hit=1/0.1 ms)`、`city_2148 16.44 ms (60.82 fps, 1% low 24.48 ms [1.489×], >33.3=0)`、`drive_real 17.91 ms (55.84 fps, 1% low 29.27 ms [1.634×], >33.3=2, WORLD_ANCHOR=0/0.0 ms)`、`newgame_mom 13.75 ms (72.75 fps, >33.3=0, 全程 fg_disk_hit=0/0.0 ms)`，搬运/冷编/错误全 `0`。
   - **第一章终局 `321` 10 Hz vs 持续长按成对对照 + EXE 反汇编实证**：`kbm_ch1_grapple321_10hz_v3`（`321:78 322:243`，+1.0 s 白环即达 ~75% 并顺畅拉满反杀）vs `kbm_ch1_grapple321_hold_neg_v4`（`321:2 322:538`，第一段 3 s 持续按住期间 `321` 严格 `0` 次重复上升沿，+1.9 s 白环仍为空灰）；反汇编 `0x0467405f → 0x046741b0` 与 `0x04673b10`/`0x04673b70` 证实 RAGE 引擎自身为该段注册了 `cb2 @ 0x046558c0`（`322 mode==6 WHILE_DOWN`）并在无近期连点时回落至较慢 `[+0x14]` 速率，证明 `pc_kbm.rs` 与原版 Xbox RAGE 语义 100% 一致。
2. **[诚实留档的未证实/遗留边界（无隐瞒）]**：
   - **测试期间未改动 `0.0.17` `doomsday_native.dll` 上观测到的 1 次死亡读检查点淡出 `DeviceRemoved (0x887a0006)`**：在中间脚本 `kbm_ch1_grapple321_hold_neg_v2` 角色死亡按 `SPACE` 重载检查点黑屏淡出瞬间（`124.957s`, `Frame #27720 draws=2 mesh=0`, `Q_DIRECT_0 sub=78681 last=78678 stall=2418ms`），`doomsday_native.dll`（与已发布 `0.0.17` 0 行代码差异）触发 1 次 `0x887a0006` 熔断（`POST gpu_healthcheck 0.03 ms PASS`）；已严格按 AGENTS §6.4 符号化分析 `blackbox_exit-20261226-204236-164.txt`、在 `aa7ba5e` 补齐 `run_teleport_run.ps1` 熔断 `SYNC_RING`/队列栅栏摘要并通过熔断后 Wave32 WARP 75 s Debug+GBV（`total=0`）后继续验收，后续 `v3`/`v4` 均 `0` 熔断。该低概率读检查点淡出 GPU 停滞属既有原生后端偶发问题，暂记入本页待后续复现时凭 `breaker_triage.txt` 抓 `SYNC_RING` 深入定位。
   - **其它章节同类狂点 QTE 与玩家人工手测**：实机仅用第一章终局存档 `SARC0015` 闭环验证（其余章节 `313/317/48` 经 EXE 反汇编证实共用同一 `0x04673eb0 → 0x041c6040` 链路）；待玩家群 `"5600xt 9070 32g"` 升级 `0.0.17a` 实机确认手感闭环。
   - **跨卡与 `0.0.17` 既有性能边界**：本热修未改动任何图形/着色器/PSO 代码，未追加远程 NVIDIA RTX 4060 Ti 复测（已两次通过 Wave32 WARP 75 s Debug+GBV `total=0`）；`drive_real` 均帧与三路线 `1% low` 倍率（`1.48×–1.63×`）、BUG #11 原剧情追逐点位、键鼠 `#12/#14/#16` 原剧情点位、6C/12T 与 320 Hz + Adrenalin 叠加层长局边界与 `0.0.17` 相同，继续在后续版本线跟进。

---

## 2026-12-26 键鼠第 10 轮：驾驶视角自动回正原生治理与诚实遗留边界（独立分支 `fix/kbm-r10`，代码提交 `59031dd`，回滚 tag `pre-kbm-r10 = 18898c9`，详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §18）

1. **[已闭环并经 RX 9070 + Wave32 WARP 75 s + 67/67 单测实证]**：
   - 定位全 EXE 唯一载具跟随视角自动回正调用点 `0x007c5ee1`（`call 0x00b69900`）并经 `pe_relinker` 构建期替换至原生 `gta6_pc_kbm_cam_auto_center_update`；仅在键鼠模式、乘载具、`camGameplayDirector` 主导（`0x050ea1c0 == 0x05073c10`）、非阻塞 UI 且 `rst == 0` 时走 RAGE 原生 `dl = 1` 分支（`0x00b699a2 → 0x00b6a610`）保持玩家视角并清零 4 组弹簧；Xbox 手柄、步行、过场/电影镜头、UI 与 `rst != 0` 全部原样透传（`bridge_guard EXIT 0`，桥标记严格保持 `5`）。
   - RX 9070 实机实证：汽车静止（`0.0 m/s`）、低速转向（`2.6–10.5 m/s` + `93°` 拐弯 5.1 s）与中高速（`13.2 m/s`）均零自动回正（对照未改基线 1 s 回拉 `101°–115°`、`AB_ON` 2 s 回拉 `104°`）；两轮车（自行车）`11.2 m/s` 全速 5 s `0.00°` 漂移且行驶中触发 `PAD_ACTIVE` 切回手柄后 +1.5 s 即由原生弹簧平滑回正 `176°` 贴合车尾 `2.98° → 0.25°`；`C` 回头看、`RMB` 车内瞄准、`F` 上下车与步行/瞄准均无回归。
2. **[诚实留档的未证实边界与后续演进（无隐瞒）]**：
   - **高速长直道与全载具类型覆盖**：本轮自动化实测涵盖汽车（静止 `0.0 m/s`、低速转向 `2.6–10.5 m/s`、中高速 `13.2 m/s` [`48 km/h`]）与两轮自行车（全速 `11.2 m/s` [`40 km/h`]）；未单独在自动化脚本中跑 `>25 m/s`（`>90 km/h`）汽车长直道巡航，也未实测摩托、船只与飞机（静态反汇编已证实 `dl = 1` 分支完全跳过速度相关弹簧更新且 `CPedVehicleComponent` 与 `0x007c5ee1` 为全载具共用，但仍标注为未实机覆验）。
   - **实体 Xbox 手柄硬件与可见桌面主观手测**：本轮通过隐藏桌面 `PAD_ACTIVE` 实机验证了 `KBM ↔ Gamepad` 运行时无缝切换与原生回正恢复（`pad=412`），未接入实体 Xbox 物理手柄及玩家可见桌面直接手玩评估真实弯道手感。
   - **游戏内设置项与可选“延长空闲延迟”档位**：本轮默认采用“键鼠模式关闭”并提供诊断环境变量 `GTA6_KBM_VEH_AUTO_CENTER=on|off`，尚未在游戏内原生设置 UI（`pc_settings_ui.rs`）暴露可视化选项，也未实现“空闲 N 秒后再缓慢回正”中间档；若玩家手玩后提出需要可选项，可在 `gta6_pc_kbm_cam_auto_center_update` 与 `pc_kbm_config.rs` 平滑扩展。
   - **合入与发版影响（供主窗口决策）**：本轮新增 1 条 `pe_relinker` 补丁（`kbm_cam_auto_center_0x7c5ee1`），升级需要重链接 `doomsday.exe`（区别于 `0.0.17a` 纯 DLL 跳过全部步骤的热修；启动器仅需重跑轻量的 Step 7 重链接，无需重译着色器或重跑 Step 8 PSO 预热）；且本分支当前尚未合入 `master`、未跑 `city_1209`/`city_2148`/`drive_real` 30 s 稳态全量矩阵与远程 RTX 4060 Ti，建议在主窗口合入 `0.0.18` 时一并纳入全量回归验收。

---

## 2026-12-27 第 11 轮键鼠 P1：偷车打火原生改成长按 `R` 键诚实遗留边界（独立分支 `fix/kbm-r11`，代码提交 `9192d67`，详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §18 与 [`archive/progress/PROGRESS_2026-12-27.md`](archive/progress/PROGRESS_2026-12-27.md)）

1. **[未接入物理 Xbox 手柄摇杆实操]**：本机未物理插入 Xbox 手柄，无法做物理手柄摇杆推拉点火手测；Xbox 手柄模式 100% 原生透传（`0x036f1e10` / `0x036f2920` / `0x036f3660` / `0x036f36b0`）及双半圆 HUD `(L►)/(◄R)` 实时热切已由代码审查、单元测试（`67/67 PASS`）及 RX 9070 `r11_after_hotwire_v7`（`PAD_ACTIVE` 实机切至 `hotwire_gamepad_passthrough` + `hotwire_hud_show mode=xbox_native` 截图 `out_f30946_t46.4s.png`）交叉验证；物理手柄实操与英文语言环境下的左上角英文文案 `"Hold [R] to hotwire the vehicle."` 留待合入发版前或手测复核（英文分支已由 `test_hotwire_help_text_override_kbm_and_gamepad` 单测覆盖）。
2. **[按本轮定向验收范围未重跑非相关重型回归]**：本轮改动仅涉 `runtime/platform/src/{pc_kbm.rs,pc_kbm_icons.rs,pc_settings_ui.rs}`、`gta6_platform.def` 与 `tools/pe_relinker/src/main.rs` 5 处逻辑/UI 补丁（`runtime/native/` 与 `tools/shader_compiler/` 0 行改动），按《GPU队列纪律》与任务要求未重跑无关的 2560×1440 30 s 稳态全路线、固定回归帧 `"是为了我妈才偷的"` 与 Wave32 WARP 75 s；上述全量回归与跨卡复测留待主窗口合入 `master` 发版前统一验收。
3. **[非偷车单摇杆门锁/保险箱（`type 1..4, 7..10`）实机存档缺口]**：本地存档库无单摇杆撬门/保险箱存档，本轮已确认 `type != 5 && type != 6` 100% 走原单摇杆路径且图标保留 `Mouse_LMB`（`840..=841`、`0x54be5b81`）并通过单测回归，未做实体门锁场景实机抓拍。
4. **[分支状态]**：所有改动仅提交在独立工作树 `<workspace>` 分支 `fix/kbm-r11`（回滚 tag `pre-kbm-r11 = 5397e5e`），尚未合入 `master`、未推远端、未发版。

---

## 2026-12-27 键鼠第 12 轮（分支 `fix/kbm-r12`，待合入 `master`）：BUG #18 长按 `↑` 手机 AI爽窥与 BUG #19 武器柜 `Q`/`Tab` 重叠修复及诚实遗留边界（回滚 tag `pre-kbm-r12 = 5397e5e`，代码提交 `e3bf141`，详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §18 与 [`archive/progress/PROGRESS_2026-12-27.md`](archive/progress/PROGRESS_2026-12-27.md)）

1. **[已以纯原生通用机制闭合并经 RX 9070 6 趟前后对照 + 68/68 单测实证]**：
   - **BUG #18**：新增按哈希解析非句柄表 `ActionNode`（`0xbd38_566b` / `0x8f87_bfd6` / `0xc294_bf44`）与实时读取 `[ActionNode+0x04/+0x08]` `SequenceBinding`（`0x065b_4e00`）的通用 `KbmKeyGestureArbiter`（零 per-action 白名单），实机证实短按 `↑`（`75 ms`）开常规手机、长按 `↑`（`>=250 ms`）进「AI爽窥」且 `56:INPUT_PHONE` 零误触，同时 `Tab` 短按拔枪 / 长按开轮盘正常无回归。
   - **BUG #19**：实机 verbose 日志证实枪店武器柜「装备」即动作 `75`（`INPUTHC_0x16b3b441`），将 `72/73/75` + `0xc294_bf44` 迁至 `Tab`（镜像 `74`）、`87 INPUT_COVER_AIM` 复归 `RMB`（镜像 `52`），武器柜提示自动变为 `[F] 管理武器 / [TAB] 装备` 且长按 `Tab` 干净打开武器柜完整装备轮盘（`cov:0`）；同时新增原生 `g_PromptManager (0x078a_ef30)` + 2 槽 HUD (`0x074d_d958`) + `705` 只读扫描 `CoverPromptSuppressor`（松手锁存），在手机「AI爽窥」长按 `Q` 实证触发 `cover_86_suppressed aid=547 (cov:0)` 并完成车辆扫描。
2. **[诚实留档的未覆盖/遗留边界（无隐瞒）]**：
   - **物理 Xbox 手柄热插拔未实机接入**：本机测试环境未接物理 Xbox 手柄，仅通过代码审查与单测确证全部新增仲裁/抑制逻辑严格运行于 KBM 写入分支且与 `pc_input.rs` 原生手柄路径完全解耦（手柄 100% 透传）；合入发版前/后若有手柄可做一键切换手测。
   - **非 `g_PromptManager` 3D 空间 `[Q]` 提示**：`CoverPromptSuppressor` 覆盖全部经 `g_PromptManager (0x078a_ef30)`、2 槽 HUD 组件 (`0x074d_d958`) 与 `705` 注册的活跃提示（已覆盖 AI爽窥 `[Q]` 及通用 HUD 提示），而武器柜 `[Q] 装备` 已由根本键位归位 (`75 -> Tab`) 彻底消除冲突；若后续极个别剧情/迷你游戏存在不走这三条原生通道的 3D 世界悬浮 `[Q]` 提示且邻近掩体，需抓具体动作 ID 再排查，不在无依据时盲目全局屏蔽 `86`。
   - **`R` 键持枪非满弹靠近 `[R]` 场景提示的轻微共享**：`Q/E/F/R` 系统审计发现 `89 INPUT_RELOAD`（原 Xbox `B`）与场景动作 `149/703/UNNAMED_X`（原 Xbox `X`）共绑 `R`（PC 习惯换弹键），在手持非满弹枪械且贴近 `[R]` 交互点按 `R` 时可能顺带触发换弹；属于既有键位设计权衡，暂不贸然拆键，记录备查。
   - **1440p 30 s 稳态非回归与 Wave32 WARP 75 s Debug+GBV**：本轮仅改动 `runtime/platform/src/pc_kbm*.rs`（未动 `runtime/native/`、`pe_relinker`、着色器与 PSO），按第 12 轮定点验证范围仅在 RX 9070 跑 6 趟 1080p 功能与回归实测（全部 `ExitCode=0 / d3d12_errors=0 / 搬运全 0 / magenta=0`），1440p 30 s 稳态与 Wave32 WARP 75 s 留待合入 `master` / 发版门禁统一补齐。

---

## 2026-12-27 BUG #20（分支 `fix/bug20-streaming`，`pre-bug20 = 5397e5e` → `ae98a8a`）：剧情切镜/多公里传送建筑室内未加载专项定性与诚实未证实边界（详证见 [`archive/progress/PROGRESS_2026-12-27.md`](archive/progress/PROGRESS_2026-12-27.md)）

1. **[已实证根治四层平台存储流送瓶颈并大幅压缩黑洞时长，仍保留约 1.5–2.0 s 冷传送物理流送下界]**：
   - RX 9070 同点位验证证实 `ae98a8a` 将 `mark_005` 落位从 `7.99 s (W=2) / 5.42 s (W=4)` 压至 **`3.12 s (-61.0% / -42.4%)`**（黑洞 `5.5–6.5 s → 1.5–2.0 s`，峰值解压 `449 → 1,303 MB/s`，`q_wait_max 707.4 → 118.7 ms`），`mark_001` 从 `6.31 s (W=2) / 4.74 s (W=4)` 压至 **`2.67 s (-57.7% / -43.7%)`**（`cap=6` 模拟 12T 档 `+3.11 s` 排空 `1,032 MB/s`）。
   - **物理与架构剩余边界**：单次 2+ km 冷传送需要从磁盘读取 `~1.26–1.36 GiB` 并 CPU 解压 `~2.77–3.01 GiB`（约 `3.85–4.28` 万个 RFC 1950 小块）且穿越 RAGE 自身 ~8–10 级顺序依赖链（`ymap → ytyp → ydr → ytd → MLO interior → props`）；在当前 `~1.0–1.3 GB/s` 突发 CPU 吞吐下，跨城冷切镜仍存在约 **`1.5–2.0 s`** 的物理加载窗口（较 Xbox Series X 硬件解压 `2.4–4.8 GB/s` 仍有约 `2–3×` CPU 解压硬件代差；若后续需进一步逼近 1 s 以内，需评估无锁批读/预取或多请求聚合，但不得以假 pin/跳过可见性等桥手段换取）。
2. **[待玩家 6C/12T 物理机与真实剧情连跳存档最终闭环]**：
   - 本机为 8C/16T CPU，已通过 `GTA6_DIAG_DS_3D_WORKERS=6` 验证 12T 突发并发档（`mark_001` 流送 `+3.11 s` 排空、峰值 `1,032 MB/s`），但未在 6C/12T Ryzen 5 5600XT 物理机 80–90% 实机 CPU 负载下直接跑过原任务剧情连续 4 跳（`mark_001` 6 秒 4 次多公里切镜）与旧货店劫案剧情（`mark_005`）存档，亦未验证 `MEM_PRESSURE=MODERATE` 长局叠加场景；合入发版后须由玩家 `a0001` 实机回传确认 6C/12T 上突发 `NORMAL` 优先级（仍严格排除 Core 0 SMT 与音频核）是否出现 CPU 抢占卡顿或残余延迟。
3. **[诊断工具既有现象留档（非本轮引入）]**：
   - `mark_001` 的 `@raw:` 预设带 `snap=1` 且坐标位于便利店室内，从安全屋室内原点 `(-2353.66, -5527.43)` 发起时偶发 `CWarpManager` 地面探测 `20 s` 超时（`p1_m001_w2_warm` 与 `p2_m001_fix_cap6` 均录得 `plc=+20.07 s`，而视觉与 `[DS_STREAM]` 分别于 `+6.55 s` / `+3.11 s` 实际完成加载）；系原版 `CWarpManager` 室内 `snap=1` 行为，不影响游戏正常剧情切镜。
4. **[AGENTS §4 三线与未覆盖项]**：
   - `city_1209` 30 s 纯净稳态 `16.76 ms/f (59.68 fps, 1% low 25.95 ms [1.548×], max 30.99 ms, >33.3=0)` 较 `0.0.17` 3 趟均值（`16.95 ms / 25.11 ms / >33.3=0`）无退步且 `warp_wait` 由 `10.65 → 6.37 s (-40.2%)`；但既有 `1% low / avg` 倍率仍高于 §4 `1.25×` 参照线，且本轮按《GPU 队列纪律》未重跑 `city_2148` / `drive_real` / `newgame` / Wave32 WARP 75 s / RTX 4060 Ti（未改动任何 `runtime/native/` 渲染、着色器或同步路径）。

---

## 2026-12-27 主窗口第 7 轮：BUG #21 剧情途中“闪退”（实为 `0xDEAD6903` 误杀 Win32 模态循环）与 5 小时退出竞态修复（分支 `fix/bug21-watchdog`，`pre-bug21 = 5397e5e`，提交 `874e109`，待 `0.0.18` 合入，详证见 [`archive/progress/PROGRESS_2026-12-27.md`](archive/progress/PROGRESS_2026-12-27.md)）

1. **[已在 `fix/bug21-watchdog` (`874e109`) 以纯原生方式闭环并通过单测 / `bridge_guard` / RX 9070 正负对照验收] 双根因 `0xDEAD6903` 误杀**：
   - **根因 1（`0.0.17` Dump #1 `crash-20261226-212025-12156.dmp`, `tid=6192`）**：反汇编随包 `doomsday_native.dll+0x368c37` 与栈帧寄存器还原 100% 实锤为左 `Alt` 释放 `WM_SYSKEYUP(0x0105, VK_MENU=0x12, lparam=0xC0380001)` 穿透 `DefWindowProcA` → 重入 `WM_SYSCOMMAND(0x0112, SC_KEYMENU=0xF100)` → Win32 同步模态系统菜单循环把 `sga::Present` 卡死 `15,030 ms`（8 条 GPU 队列全空闲），且 `eval_loading_watchdog` 未感知模态循环/拖拽/最小化状态而强杀 `0xDEAD6903`。
   - **根因 2（`0.0.16` Dump #2 `crash-20261226-202245-8124.dmp`, `tid=13024`, 5 小时 / `1,768,473` 帧）**：反汇编 `doomsday_native.dll+0x35f227/+0x35ee9c/+0x35f318` 实锤为用户关闭窗口 `WM_SYSCOMMAND(SC_CLOSE=0xF060) → WM_CLOSE → WM_DESTROY` 时，`dump_frame_times_tsv_now()` 无缓冲逐行写 176 万行 `frame_times_3d.tsv` 超 15 s 且未置位 `WATCHDOG_EXITING`，被看门狗在正常退出中途误杀 `0xDEAD6903`。
   - **修复与验收**：`874e109` 在 `present.rs` 吞掉独立 `VK_MENU`/`VK_F10`/OSD 热键 `WM_SYSKEYUP` 与 `SC_KEYMENU`/`SC_MOUSEMENU`（保留 `Alt+F4`/`Alt+Enter`/`Alt+Tab`/`SC_CLOSE`/`SC_MINIMIZE`/`SC_MOVE`/`SC_SIZE`）、新增 `WND_IN_MENU_LOOP` 并联动释放鼠标捕获与看门狗暂停、`WM_CLOSE`/`WM_DESTROY` 置 `WATCHDOG_EXITING` 且 `frame_times_3d.tsv` 改用 256 KiB `BufWriter`；在 `safety.rs` 仅于 `gpu_fences_all_ok && window_pause_reason.is_some()` 时暂停 15 s `no_new_present_loading`（绝不放松 3 s 队列 fence / `inside_present` / `DeviceRemoved` 熔断）。`gta6_native 120/120 (+2)`、`gta6_platform 65/65`、`bridge_guard EXIT 0`（桥标记 `5`）；RX 9070 `WinSta0\gta6-bench` Session A（Dump #1 Alt+21.5 s `16.12 ms/62.05 fps`、真实 `WM_CONTEXTMENU` 22 s、`SC_MOVE` 21.5 s、`SW_MINIMIZE` 21.5 s、Raw Input `LALT` `id=41`、`113.6 MB` MP4）+ Session D（`Alt+Enter`/`Alt+Tab`/`Alt+F4 ExitCode=0`）+ 两条负对照（`between_present 15,002 ms → 0xDEAD6903`、`inside_present 3,006 ms → 0xDEAD6901`）全部通过。
2. **[诚实留档的未证实项（待 `0.0.18` 合入发版后闭环）]**：
   - **双主角存档中角色轮盘 `40 INPUT_CHARACTER_WHEEL` 实景弹窗**：本机已验证 `LALT` 经 `WM_INPUT (0x00FF)`（与 `WM_SYSKEYUP`/`WM_SYSCOMMAND` 完全解耦）完整进入 `pc_kbm` 并写入同键绑定的 `id=41 INPUT_SELECT_CHARACTER_MICHAEL`（`pc_kbm_config.rs:236-237` 同绑 `40` 与 `41`），但测试用第一章单人存档 `SARC0015` 剧情尚未解锁切人功能，引擎侧 `is_action_enabled(40) == 0`，实际双主角存档按住 `Alt` 弹出角色轮盘 UI 留待双主角存档或 `0.0.18` 玩家实测复核。
   - **真实物理键盘在可见桌面手玩剧情与第三方叠加层交互**：自动化均在隐藏隔离桌面 `WinSta0\gta6-bench` 以 `PostMessageA` + `WM_CONTEXTMENU` + `SC_MOVE` + `ShowWindow` + `GTA6_KBM_TEST_SCRIPT` 覆盖等价 Win32 消息路径；可见桌面物理键盘 `Alt+Tab` 切窗及玩家 `a0001` 实机剧情长局（含 5 小时 176 万帧 `Alt+F4` 关窗）待 `0.0.18` 合入发版后由玩家实机闭环。
   - **跨卡与全路线 30 s 稳态**：按第 7 轮范围（窗口消息/看门狗逻辑改动，不触及 GPU 渲染路径）未跑 WARP 75 s、三路线 30 s 矩阵、固定回归帧与 NVIDIA RTX 4060 Ti 复测；合入 `0.0.18` 发版前由主窗口按发版流程统一补齐。


---


---

## 2026-12-26 超分/画质 Phase 2（分支 `features/upscale-settings-design`，未合入 `master`）安全封顶项、机制发现与诚实未覆盖边界（详证见 [`UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md`](UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md) §D.6）

1. **[真卡捕获并已硬封顶 `0..=2`] `global_illumination_quality = 3`（`CSettings+0x4a8`）霓虹绿反射错乱与未预热 PSO 暴增**：
   - **证据**：RX 9070 `build/runs/phase2_ab_rx9070/gi_3/` 实测 GI Pass 从 `2.87 → 7.88 ms`（整帧 GPU `+6.26 ms`，平均帧时 `23.90 ms / 41.8 fps`），新增 `100` 条未在默认清单热集中的 PSO，且截屏 `gi_3/captures/out_f23647_t31.6s.png` 肉眼可见建筑玻璃窗与车身表面出现大面积**霓虹绿色反射错乱**；同机位 `gi=0/1/2` 均 100% 干净无瑕疵。
   - **处置**：已在 `runtime/native/src/pc_settings.rs` 硬夹紧 `global_illumination_quality` 至 `0..=2`（带单测），Phase 3 UI 严禁开放 `3` 档，待后续离线排查 GI 3 档专用着色器后再评估。
2. **[真卡捕获并已硬锁定 `=2`] `water_surface_wave_sim_quality = 1`（`CSettings+0x608`）进 3D 确定性访问违规崩溃**：
   - **证据**：RX 9070 `build/runs/phase2_ab_rx9070/wat_wave_1/` 在 `0x608=1` 下进入 3D 瞬间确定性触发 `0xc0000005`（`READ target=0xffffffffffffffff`），黑匣子栈回溯为 `doomsday.exe+0x2f19014 <- 0x2f1581a <- 0x21c2278 <- 0x21c26cd`（`blackbox_exit-20261226-214743-4164.txt`）；Series X 默认值 `2` 全程稳定。
   - **处置**：已在 `runtime/native/src/pc_settings.rs` 将 `water_surface_wave_sim_quality` 强制锁定为 `2`（带单测），Phase 3 UI 严禁暴露 `=1` 降档。
3. **[`bridge_guard.py` 静态子串误报说明] `runtime/native/src/pc_settings.rs` 含 `54` 处 `shadow` 键名字面匹配**：
   - `tools/arch_guard/bridge_guard.py` 对 `runtime/**/*.rs` 的 `shadow` 特征标记做字面子串统计。`pc_settings.rs` 内部 Rust 结构体字段均已规避 `shadow` 命名（采用 `csm_quality` / `loc_shad_quality` 等），但 Schema v2 `settings.json` 规范键名（如 `"directional_shadow_quality"`、`"rt_directional_shadows"` 等）与 `GTA6_GFX_OVERRIDE` 解析键必须保持字面可读，产生 `54` 处误报；`runtime/` 真实桥特征标记数仍严格为 **`5`（`DepthUavBlitter: 5`，0 新增，0 UMA 影子拷贝）**，且未改动 `bridge_guard.py`。
4. **[高显存组合瞬时 `MEM_PRESSURE MODERATE` 触发 `PSO_LRU` 驱逐] `p2_final_tier_high_shad` 微秒级 `plib` 回读现象**：
   - 最终干净首局 `p2_final_tier_high_shad`（`locShad=3 + GI=2 + RT Loc=1`，显存 `9,044 MiB`）在 `WORLD_ANCHOR` 达到 `fg_disk_hit = 0 / 0.0 ms`，但 `t=57.86s` 时宿主机 DXGI 预算短暂由 `15,419.5 MiB` 下探至 `12,370.3 MiB`（`75.1%`）触发 `11.7 s` `MEM_PRESSURE MODERATE`，导致 `PSO_LRU` 驱逐 `1,681` 条已预热 PSO，随后绑定其中 `549` 条时自内存 `ID3D12PipelineLibrary1` 回读（`p50=16 µs`，总计 `9.7 ms`，`max=0.44 ms`，`cold_compile=0`，`ge20ms=0`）；离线核键证实 **`544/546`（99.63%）本就在随包热种子内**（真正 `not_in_seed=2`）。后续如需在 `MODERATE` 压力下减少回读，可单独评估 `PSO_LRU` 软压力驱逐阈值（Phase 2 不改现有内存压力框架）。
5. **[诚实未覆盖边界与 AGENTS §4 现况]**：
   - **HDR 与多显示器**：当前交换链为 SDR `RGBA8_UNORM`，4 项 HDR 滑块与多显示器物理切换（`output_index`）未在真 HDR 显示器/双屏桌面实测；
   - **特定时段/环境独占画质项**：夜间多局部光源（`locShad` / `rt_local_shadows`）、高速雨夜粒子/爆炸（`ptfx` / `ptfx_lit` / `decal`）、动物皮毛特写（`fur_display_quality`）及 8 GB 显存长时间跑图下 `0x52c..0x560` 专家贴图流送长尾压力，在本次白天标准外景 10–30 s 窗口中仅验证了稳定性、0 报错与 0 伪影，视觉/性能极端差异幅值待专项场景与 8 GB 实卡进一步补采；
   - **AGENTS §4 参照线**：本轮未修改默认 1440p 1:1 稳态渲染吞吐，RX 9070 默认 0 env 30 s 稳态测得 `r18_city_walk 17.09 ms (58.5 fps, >33.3=0)`、`r18_veg_walk 16.74 ms (59.7 fps)`、`r18_drive 17.70 ms (56.5 fps)`，原生 1:1 仍未全路线达 `<=16.67 ms` / `1% low <= 1.25×` 参照线（开启 FSR 67% 或组合降档即可稳定 `>60–72 fps`，详见 `UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md` §D.6）。

---

## 2026-12-27 超分/画质 Phase 3（分支 `features/upscale-settings-design`，未合入 `master`）诚实未证实项与收口边界（详证见 [`UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md`](UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md) §D.7）

1. **[本 Xbox 开发版无独立标题主菜单设置页，仅实测 3D 暂停菜单入口]**：
   - `r3c_main_menu_probe`、`r3c_main_menu_after_signin` 与 `r3b_clean_first_run`（`out_f22925_t17.5s.png`）截屏实证：本 Xbox Series X 开发版（`930.048.020`）在账号登录提示（`选择账户 [Y] <local-user> [ENTER]`）确认后直接载入 3D 剧情，无独立前导主菜单；且暂停菜单 `游戏` 子项仅有 `保存游戏 / 加载游戏 / 新游戏`，无 `"退出至标题界面"`。因此本轮仅在 3D 暂停菜单 `设置 → 显示` 完整实测（底层复接全局 `SettingsMenuDataProvider`，若其他构建含主菜单设置页将天然共用同一套实现）。
2. **[25 项 `Restart-Only` 运行期边界（遵循 `§D.5.2` 安全阀）]**：
   - 5 项启动池（`bvh_quality`/`ped_prop_max_texture_quality`/`vehicle_max_texture_quality`/`vehicle_hd_count`/`weapon_max_texture_quality`）+ 2 项光追阴影初始化项（`rt_dir_shad`/`rt_loc_shad`）+ 3 项毛发预算/曲面细分项（`hair_gpu_memory_budget`/`water_tessellation_quality`/`tree_tessellation_enabled`）+ 15 项尚未逐项完成运行期帧重建压测的 `NeedsReset (0x022448c0)` 字段当前统一标记为 `需重启游戏`，运行期由 `IN_LIVE_RUNTIME_APPLY` + `present::current_frame() > 0` 禁止写入活体 `CSettings`（保存 `settings.json` v2 后冷启动 100% 生效）。初版 `r2_gfx_live_debug_v2` 曾暴露在未隔离时运行期直写启动表项导致退暂停于 `doomsday.exe+0x4eab97e` 访问违规，隔离后 `r2_gfx_live_debug_v3` 与 `r3a` 全程 0 崩溃、`D3D12_DEBUG_SUMMARY: total=0`。后续若需将 15 项 `NeedsReset` 逐项开放运行期热切，须逐项通过 `GTA6_D3D12_DEBUG=1` 连续压测后再放宽。
3. **[Phase 4 已收口 `129` 条 `Ultra*` 冷编 PSO 入清单与随包热集，干净首局冷编由 `129 → 1 (0.1 ms)`]**：
   - Phase 4 经干净 Step 8 + `GTA6_PSO_CAPTURE_COLD=1` 捕获 `129` 条（`gfx=6, mesh=123`）`Ultra*` 热切冷编至 `G6TC` 并全部回环合入 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`（`106,567 → 106,696`）与 `runtime/native/src/pso_heavy_keys.rs`（`RAGE 2,406→2,487`, `MANIFEST 3,172→3,573`, `CS_ORIG 1,784→1,799`）。重跑干净 Step 8（`96,505` PSO / `3,594` 键）后，`p4_b4_default_city`、`p4_b4_default_drive`、`p4_b4_fg_on_dbg` 全部达到 **`cold_compile=0 / load_miss(fg)=0 / fg_fresh_pso=0`**；`p4_b4_ultra_clean_v2`（`Ultra*` 热切干净首局）冷编由 `129 (6.1 ms)` 降至 **`1` 条随机车流/场景 mesh（`0.1 ms`，`-99.2%`，0 卡顿帧 `>50 ms`）**，残余 1 条极微小动态变体留待 Phase 5 全路线扫尾一并纳入。
4. **[实体多显示器 / 真 HDR / N 卡复测 / 30 s 稳态矩阵留待后续阶段]**：
   - 本机自动化桌面 `WinSta0\gta6-bench` 未实际插接双物理显示器实测跨屏移动窗口（`output_index` 枚举列表在 UI 中实证显示 `1 / 2` 但未在双实体屏切换），HDR 在当前 SDR `RGBA8_UNORM` 交换链下诚实保持只读置灰；RTX 4060 Ti 已于 Phase 4 补齐 1440p FG OFF / TAA2+FG / FSR67+FG 3 趟冒烟，完整 7 路线 30 s 稳态回归归入 Phase 5。

---

## 2026-12-27 超分/画质 Phase 4：帧生成显式派发（分支 `features/upscale-settings-design`，未合入 `master`）诚实未证实项与收口边界（详证见 [`UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md`](UPSCALE_FRAMEGEN_SETTINGS_DESIGN.md) §B.5）

1. **[实体高刷屏（120/144/200 Hz VRR/非 VRR）肉眼流畅度与半帧节拍体感待实机手玩确认]**：
   - 自动化验证均运行于隐藏隔离桌面 `WinSta0\gta6-bench`（`ALLOW_TEARING` 无锁帧，实测半帧节拍误差 `fg_pacing_err_ms = 0.024–0.027 ms` [RX 9070] / `0.140–0.158 ms` [RTX 4060 Ti]，且经像素对 `MAE 1.22–2.36` 证实真实插帧输出）。但隐藏桌面无物理高刷 VRR 面板扫描输出，高刷物理屏下开启 VSync / 帧率上限与无 VSync 时的实际撕裂/体感平滑度、及 `max_inflight=1` 下约 `+1` 帧操作延迟体感须合入后在可见桌面实体高刷屏手玩确认。
2. **[热切/切分辨率动态重建 FG 上下文与 4K NVIDIA 真卡未单独脚本化覆盖]**：
   - 代码已在 `present.rs::on_resize_or_mode_change` 实现 GPU 排空→销毁→按新尺寸重建 FG 上下文（失败安全回退 OFF）及设置页即时开关 FG（非重启项）；本轮实测覆盖了 RX 9070 1440p TAA2/FSR67/`drive`、RX 9070 4K FSR67 + 暂停菜单复位、缺 DLL 置灰 UI、可用态 UI 与 RTX 4060 Ti 1440p FG OFF/TAA2/FSR67，未在运行期开启 FG 时脚本化连续 `Alt+Enter`/分辨率切换压测，亦未在 RTX 4060 Ti 上单独跑 4K FG（4K 16 GB 65 ms 原生帧率过低，官方建议原生 ≥45 fps 开启）。
3. **[`amd_fidelityfx_framegeneration_dx12.dll` 发版包体体积与打开设置页单次可用性探测说明]**：
   - 官方 MIT `amd_fidelityfx_framegeneration_dx12.dll`（v4.0.2.4555）体积为 `29,679,376 B`（`28.30 MiB`），连同 `upscaler`（`55.00 MiB`）合计约 `83.34 MiB`，发版打包（`0.0.18`）需决策随包分发或按需下载（缺失时已实证诚实置灰零报错）。
   - 默认 FG OFF 正常游玩（`p4_b4_default_city` / `p4_b4_default_drive`）严格 **`0` 次加载 FG DLL**（`FG_MENTIONS=0`）；仅当玩家主动打开暂停菜单 `设置 → 显示/画质` 页时，UI 为判定 `AMD FSR 帧生成` 行是否置灰会探测加载一次 DLL（不创建任何 GPU 上下文、不分配任何显存、0 派发，关闭退出零残留）。
4. **[AGENTS §4 参照线现况（严格按 FG OFF 原生真实帧口径）]**：
   - Phase 4 干净首局默认 FG OFF 30 s 稳态测得：RX 9070 1440p `r18_city_walk 17.71 ms (56.5 fps, 1% low 27.15 ms [1.53×], >33.3=1)`、`r18_drive 15.81 ms (63.2 fps, 1% low 23.62 ms [1.49×], >33.3=0)`；`drive` 均帧与 `>33.3 ms` 已达 §4 两条线，1% low 倍率及 `city_walk` 原生 1:1 均帧仍受既有渲染/流送尾帧制约（本轮未修改原生 1:1 渲染吞吐，且插帧绝不计入 §4 指标）。
5. **[`p4_b4_ultra_clean_v2` 残余 1 条 `0.1 ms` 动态 mesh 冷编]**：
   - 经 `129` 条 `G6TC` 随包收口后，`Ultra*` 热切干净首局冷编已由 `129 (6.1 ms)` 降至 `1 (0.1 ms)`、`fg_disk_hit` 由 `19 (2.9 ms)` 降至 `1 (1.3 ms)`；残余 1 条 `0.1 ms` 非确定性开放世界动态 mesh 留待 Phase 5 全路线回归扫尾。

---

## 2026-12-26 Mod 系统 Phase 1（独立分支 `features/mods-design` `779643c`，tag `pre-mods-phase1` = `7715a80`，未合入 `master`）诚实未实测与阶段边界

1. **[WARP 菜单期门禁 vs 真卡 3D 全链]**：受既有 `OI-004`（WARP 软光栅无法稳定进 3D）限制，Wave32 WARP Debug+GBV 75 s（`mod_hello`）与 30 s（`mod_fault_test` 实弹 `0xC0000005` SEH 隔离）仅覆盖加载期与菜单期（验证 `protected_rvas=1420`、`post_init`、帧 Tick、RVA 读写与禁区拦截、SEH 异常隔离及 `mods_state.json` 落盘）；`Gta6ModOnWorldReady` 及 3D 稳态验证是在 RX 9070 实机 `p1_mod_hello_city_1209`（`local_ped=0x2a00ecf86c0`）完成的。
2. **[单趟真卡波动与 `master` 既有 §4 差距]**：RX 9070 1440p 1:1 30 s 单趟实测无 Mod `city_1209 15.92 ms`（与 `master` `15.92 ms` 持平，1% low `21.28 ms` 优 `-2.62 ms`）、`city_2148 15.93 ms`（优 `-0.30 ms`）、`drive_real 17.93 ms`（较 `master` `17.65 ms` 高 `+0.28 ms` 单趟波动），带 `mod_hello` `city_1209 16.29 ms`（较无 Mod 高 `+0.37 ms` 单趟波动），全趟运行时搬运为 `0`、`>33.3 ms = 0`；未对无 Mod vs `mod_hello` 做多趟重复配对测量，且 `master` 既有 `drive_real > 16.67 ms` 与全路线 1% low `1.34×–1.44×` 差距不在 Phase 1 治理范围内，原样保留。
3. **[Phase 1 刻意未实现项与未覆盖硬件]**：
   - `Gta6ModHostApiV1` 中的 `hook_install` / `hook_remove` 于 Phase 1 保持预留（对禁区 RVA 返回 `GTA6_MOD_ERR_PROTECTED_RVA`，对其余 RVA 返回 `GTA6_MOD_ERR_UNSUPPORTED`），无默认开启的第三方内联 Hook 引擎；
   - Phase 2（崩溃归因自动隔离、混合即时管理后端、主菜单/暂停菜单原生管理页）、Phase 3（1 趟真卡 `GTA6_DIAG_PHONE_PROBE=1` 探针 + 手机原生 `"Mod"` 图标与管理页）与 Phase 4（`.zip`/目录导入安装）严格留待后续阶段实施；
   - 远程 NVIDIA RTX 4060 Ti（`nvgpu`）Wave32 真卡未在本阶段实测（已通过 Wave32 WARP 75 s/30 s Debug+GBV `total=0`）。

---

## 2026-12-26 Mod 系统 Phase 2（独立分支 `features/mods-design` `04d0194`，tag `pre-mods-phase2` = `3da2117`，未合入 `master`）诚实未实测与阶段边界

1. **[启动直入 3D 故事模式与共享 `SettingsMenuDataProvider` 入口边界]**：GTA VI Xbox Series `v1.0.2.1` 当前流程在账户选择页（`选择账户 [Y] | <local-user> [ENTER]`）按下确认后直接载入 3D 故事模式，不存在独立于 3D 之外的二级主菜单“设置”落脚页；但全 EXE 仅存在唯一共享的 `SettingsMenuDataProvider`（`0x02350ee0 -> 0x023512b0 -> 0x023a5490 -> 0x023a5590`），任何原版设置入口（含暂停菜单 `设置`）均自动呈现原生 `MOD 管理` 顶栏页签。若用户在进 3D 前即因问题 Mod 崩溃，须使用已实证的 `--no-mods` / `GTA6_NO_MODS=1` 安全模式进入 3D 后打开暂停菜单 `设置 -> MOD 管理` 禁用或卸载（连续 2 次故障亦会自动隔离并跳过）。
2. **[未处理后台线程硬崩溃归因的真卡实弹边界]**：SEH 边界内故障（`mod_fault_test` `0xC0000005`）的连续 2 次自动隔离、重启跳过与双路径解除隔离均已在 RX 9070 实机全链验证；而 Mod 私有后台线程绕过 SEH 的未处理异常归因（`diagnostic_crash_handler` 查 `MOD_RANGE_SLOTS` 写 `<state_path>.blame` → 下次启动合并并隔离）目前通过 Rust 单测 `pc_mods::tests::test_phase2_crash_blame_auto_quarantine_and_unquarantine` 覆盖，未在真卡上刻意让游戏进程以未处理异常强退实测。
3. **[非回归 5 趟与最终 3 处 `DoesTextLabelExist*` 补丁的先后关系]**：5 趟 1440p 1:1 稳态非回归（`p2_nomod_*` + `p2_mod_hello_city_1209`）跑于追加 3 处 `CText::LookupInner (0x0375d280)` 补丁之前（`1,427` 补丁版，`protected_rvas=1423`）；追加该 3 处纯 UI 文本查询补丁后的最终 `1,430` 补丁版（`protected_rvas=1426`, `doomsday.exe` `FAF4E0F3...F11A`）已完整通过 2-pass 逐字节一致、`221/221` 单测、`bridge_guard EXIT 0`、最终 Wave32 WARP 75 s Debug+GBV `total=0` 及全部 5 趟 RX 9070 1440p 1:1 UI/生命周期/安全模式 E2E（且 `git diff pre-mods-phase2..HEAD -- runtime/native/` 为 0 行，零渲染管线改动）。非回归单趟录得 `p2_nomod_city_1209` 1 次非 PSO 宿主机毛刺（`max 94.66 ms`）与 `city_2148`/`drive_real` 单趟波动（`16.92 / 18.68 ms`），`master` 既有 §4 `drive_real` 与 1% low 差距未变更。
4. **[Phase 3/4 刻意未实施与跨卡边界]**：
   - `GTA6_DIAG_PHONE_PROBE=1` 只读手机探针按 Phase 2 规则保持默认关闭、未在真卡运行，未改动手机原版图标与 `data.rpf`，留待 Phase 3 启动时单趟真卡采证后实施 C-1b；
   - Phase 4 的 `.zip`/目录导入与启动器入口留待后续阶段；
   - 远程 NVIDIA RTX 4060 Ti（`nvgpu`）Wave32 真卡未在本阶段实测（已通过最终产物 Wave32 WARP 75 s Debug+GBV `total=0`）。

---

## 2026-12-27 Mod 系统 Phase 3（独立分支 `features/mods-design` `dc9c0b8`，tag `pre-mods-phase3` = `657ca59`，未合入 `master`）诚实未实测与阶段边界

> **开源致谢与许可声明（GPL-3.0 §7(b)）**：本阶段 Track A 验证使用第三方开源修改器 **`WorldSmith`**（原作者 `worldsmithh`，**GPL-3.0-or-later**）未修改二进制作为外部运行期测试样本；本仓库零源码复制、零二进制/配置入仓、零运行时兼容层。

1. **[隐藏隔离桌面下 `WorldSmith` 独立浮层与热键限制]**：按 `AGENTS.md §6.8`，全部自动化真卡跑测均在隐藏隔离桌面 `WinSta0\gta6-bench` 执行。`WorldSmith` 自身菜单依赖 `GetAsyncKeyState` / 桌面热键（`Insert`/`F11`）及独立 Win32 `UpdateLayeredWindow` 浮层，在非激活隔离桌面下无法接收跨桌面热键合成或正常合成透明顶层窗；因此 Track A 在 `p3_worldsmith_e2e_v3` 中通过其原版 `settings.txt` 自动恢复机制实证了未修改 `forge_core.dll` 对原版 `1.0.2.1` 10 节 PE 的零误差识别、11 项修改器开关真实生效（冲刺耐力条保持 `100%`）以及 `MOD 管理` 调用 `ws_stop()` 即时热停用（回 3D 冲刺耐力自然消耗至 `~70%`）。用户交互桌面（`Play_User.bat` / `Default` 桌面）下按 `Insert`/`F11` 呼出 `WorldSmith` 浮层菜单的手感留待用户手玩验证。
2. **[RX 9070 稳态非回归按范围界定未重跑]**：按第 4 步约束，Phase 3 在 RX 9070 上仅执行与 Phase 3 和 `WorldSmith` 直接相关的 E2E（`p3_worldsmith_e2e_v3` 与 `p3_phone_mod_app_e2e`，均含菜单/手机切换交互而非纯 30 s 稳态，期间搬运全 `0`、`d3d12_errors=0`、`cold_compile=0`、`load_miss=0`、`8/8` PNG `magenta=0`），刻意未重跑 `city_1209`/`city_2148`/`drive_real`/`newgame` 30 s 稳态；已核实 `git diff pre-mods-phase3..HEAD -- runtime/native/` 为 **0 行**（零渲染/流送改动）。
3. **[手机 `"Mod"` 图标复用原版纹理与后续阶段留白]**：Phase 3 采用已拍板方案 C-1b，手机第 11 格 `"Mod"` 图标复用原版设置齿轮 `TiledTextureId`（`0x6fc7906f07ce87ba`，零 `data.rpf` 重打包）并在点击后自动收起手机直达原生设置页第 9 页签 `MOD 管理`；专属定制图标纹理烘焙、停留在手机窄屏内的方案 C-1a 子页，以及 Phase 4 的游戏内 `.zip`/目录导入与启动器入口留待后续阶段实施。
4. **[跨卡边界]**：远程 NVIDIA RTX 4060 Ti（`nvgpu`）Wave32 真卡未在本阶段实测（最终 10 节 W^X + 手机 C-1b 产物已通过常规双 Mod 与 `GTA6_NO_MODS=1` 安全模式两趟 Wave32 WARP 75 s Debug+GBV `total=0 / srv=0 uav=0 / plib rc_after=0`）。

---

## 2026-12-27 Mod 系统第 5 步：WorldSmith 实机可用性修复（独立分支 `features/mods-design` `bd04579`，tag `pre-mods-phase3-fix` = `656807f`，未合入 `master`）闭环与诚实边界

> **开源致谢与许可声明（GPL-3.0 §7(b)）**：本轮实机定位与验证使用第三方开源修改器 **`WorldSmith`**（原作者 `worldsmithh`，**GPL-3.0-or-later**）未修改发布二进制 `forge_core.dll` 作为外部黑盒验证样本；本仓库零源码复制、零二进制/配置入仓、未修改 `forge_core.dll`、零 Forge/Darner 兼容层、零合成输入。

1. **[已闭环修复并实机证实的两项根因]**：
   - **P0（ASLR 静默失效导致 `vmhook1..4` 全败）**：Phase 3 `dc9c0b8` 在 `.reloc` 末尾 `.tls (0x0af3e000)` 之后直接追加 `.retplne (0x0af3c000)` 破坏升序页序，致 Windows 内核关闭 ASLR 把 `doomsday.exe` 钉死在 `0x140000000`、`[0x100000000..0x140000000)` 0 个 64 KiB 空闲槽、`vmhook1_ok=0`、`vmhook2_ok=0`、`wallet` 连续 43 次失败。提交 `bd04579` 修复 `.reloc` 严格升序页合并后，RX 9070 `rx9070_ws_after_fix` + `rx9070_ws_hotrestart` 实证 `doomsday.exe = 0x7ff7dd4a0000`（`15,998` 个 64 KiB 空闲槽）、`ws_forge.log` 原声记录 **`gamethread: installed`**、**`scriptthread: 6820 commands bound, hook true`**、**`wallet: cap lifted -> cap restored (ok) -> cap lifted`**，且 `vmhook1/2` 与目标原字节完整通过 `1 -> 0 -> 1` 热停用/热重启闭环。
   - **P1（Raw Input 键盘绕过 `WH_KEYBOARD_LL` 致浮层键穿透游戏）**：提交 `bd04579` 将键盘切换至标准 Win32 `WM_KEYDOWN/WM_KEYUP/WM_SYSKEYDOWN/WM_SYSKEYUP` 扫描码路径（鼠标保持 Raw Input `RIDEV_DEVNOTIFY`，保留中文 IME `VK_PROCESSKEY`、自动重复去重与双 Shift 同步），已通过单测、WARP 75 s 及 RX 9070 两趟实机键鼠交互验证，零浮层特判即可原生遵循标准 Win32 `WH_KEYBOARD_LL` 吞键。
2. **[诚实未证实项与手动验收边界]**：
   - **可见桌面（`Default`）物理键盘按 `Insert` 呼出浮层目检与实操**：因 `AGENTS.md §6.8` 禁止自动化在可见桌面启动窗口，本轮未在 `Default` 桌面自动注入或目检 `Insert`/`F5`/`F7`/`F8`/`F10`/`F11` 物理键盘交互、浮层 DWM 叠加视觉以及 `WH_KEYBOARD_LL` 吞键后的实际游戏手感；同时须注意 `<local-assets>` 启动的是不含 Mod 系统的 `master` 目录 `<workspace>`，用户手测须将未修改 `forge_core.dll` 放至 `<workspace>` 并运行 `<workspace>`。
   - **可选按需钩子 `vmhook3`/`vmhook4`**：`vmhook3`（体型物理 `0x05089540`）与 `vmhook4`（Timecycle `0x00494c90`）仅在用户打开菜单主动拨动对应选项时按需安装（静态确认目标字节与 `protected_rvas` 零冲突、且同享已恢复的 `15,998` 个低位 64 KiB 槽），自动化未在隐藏桌面合成菜单按键触发二者。
   - **纯 30 s 稳态非回归与跨卡覆盖**：本轮仅改动 `.reloc` 排序与窗口键盘消息转发（零渲染/流送/着色器改动），RX 9070 仅执行针对性 WorldSmith E2E（含 `MOD 管理` 切换交互，期间 `>33.3 ms = 0`、`d3d12_errors = 0`、搬运全 `0`），未重跑 `city_1209`/`city_2148`/`drive_real`/`newgame` 纯 30 s 稳态路线；远程 RTX 4060 Ti（`nvgpu`）Wave32 未实测（已过 Wave32 WARP 75 s Debug+GBV `total=0`）。

---

## 2026-12-27 `doomsday 0.0.18` 七支合入发版（`v0.0.18 = fb6c390`，公开仓 `520d97c`）诚实未证实项与遗留边界

1. **AGENTS §4 参照线现况（默认 1440p 1:1 最高画质、TAA2、FG OFF）**：
   - RX 9070 干净首局 `s1_city_1209_clean` 30 s 稳态 **`16.26 ms (61.49 fps, 1% low 24.23 ms [1.490×], >33.3=1)`**、`steady_drive_real` 30 s 稳态 **`17.78 ms (56.23 fps, 1% low 24.50 ms [1.378×], >33.3=0)`**——默认 1:1 下 `drive_real` 均帧与 `1% low` 倍率（`1.38×–1.49×`）仍高于 `<=16.67 ms` / `<=1.25×` 参照线（玩家可通过本版开放的画质设置页 / FSR 3.1+ / FG 按需调节）；
   - 架构守卫 `bridge_guard.py` 原始标记总数 `59` 中，**`5` 为真实桥标记（`DepthUavBlitter: 5`，相对 0.0.17a +0 新增）**，其余 **`54`** 经逐行核对全为非桥 `shadow` 键名/分析器字符串（`pc_settings.rs` 53 处 + `profile.rs:4425` 1 处 + `pso_heavy_keys.rs:770` 注释 1 处，按规则不改 `bridge_guard.py` 如实汇报）。
2. **隐藏隔离桌面与可见桌面边界（Mods `WorldSmith` & FG VRR）**：
   - 合入终版在隐藏隔离桌面 `WinSta0\gta6-bench` 验证了 `WorldSmith` 高位 ASLR（`0x7ff68a7f0000`）、`[MODS] loaded 'WorldSmith'`、`worldsmith_menu=0x47114c / worldsmith_esp=0x2011e2` 活体创建及 `ws_stop` 热停用归零（`0x0 / 0x0`）；但 `WH_KEYBOARD_LL` 在隐藏桌面无法接收跨桌面 `PostMessage(VK_INSERT)`（可见桌面物理 `Insert` 呼出菜单已由用户于放行前手测确认），且默认未启用 `forge.log` 落盘开关（`gamethread: installed` / `scriptthread: 6820 commands bound, hook true` 已于合入前同源 `bd04579` `rx9070_ws_hotrestart` `ws_forge.log` 实证）；
   - 物理高刷 VRR 屏肉眼帧生成手感、HDR（当前 SDR 交换链只读置灰）、实体多屏跨屏切换与热切 FG 时连续切分辨率压测仍待实体屏手玩覆盖。
3. **硬件与设置边界**：
   - 画质设置页中 `25` 项（含部分 `Ultra*` 极高预设项）属于 `Restart-Only`，修改后需重启生效；`Ultra*` 热切干净首局仍留 `1` 条 `0.1 ms` 随机动态 mesh 变体（冷编 `129 → 1`）；
   - 合入终版 `0.0.18` 未在物理 **6 核 12 线程 CPU**、**8 GB 显存显卡** 或远程 **RTX 4060 Ti** 上重跑全量回归（RTX 4060 Ti 1440p FSR 67% + FG `Nat 30 -> Disp 60` 已在合入前 Phase 4 独立分支 `e328cf9` 实机通过）。
4. **明确未合入项（留待 `0.0.19+`）**：
   - `arch/shader-source`（`cac4ddb` 着色器源码化第 2 步，待审核）与 `arch/pso-create-time`（`830a946` PSO 架构第 3 步未实施）均按范围保留在各自独立分支。

---

## 2026-12-26 PSO 创建期实例化重构第 2 步第 2 闸与修订 R2（分支 `arch/pso-create-time`，提交 `289db65` / `4e56666` / `8b40117` / `697a543` → R2 `2c46613` / `f1c5d37` / `3676021` / `ae59285`，`GTA6_PSO_EAGER=0` 默认关；详证见 [`PSO_CREATE_TIME_REFACTOR.md`](PSO_CREATE_TIME_REFACTOR.md) §4.4 & §4.6）诚实边界与待闭环项

1. **[R2 已闭环全部 3 项阻断 `G2-B1`/`G2-B2`/`G2-B3` 与 2 条非阻断项，双卡 + WARP 重验全绿]**：
   - **`G2-B3` + 非阻断 #2（`2c46613` + `f1c5d37`）**：合入 `master cfae91e` 保留双侧语义（吸收 `bp_id=74204` 清单与 R3/R4 热集、BUG #13 修复），彻底删除重复 `G6SD0001` 代码与写出（双卡 Step 8 实证 `LEGACY_G6SD_EXISTS=False`），统一收口至唯一 `G6PM v1`（`pso_premat_w{wave}_v6.bin`，`16` 项 / `25` 着色器）同时服务 `EAGER=0` 与 `EAGER=1`，并补齐 `rts0_idx` 匹配守卫（双卡全趟 `rts0_mm=0`、`premat_released == to0`）。
   - **`G2-B1` & `G2-B2`（`3676021` + `ae59285`）**：修复 `P2→P0` 重复计数、真实非嵌套 `drained` 判定、冷盘 `BgQueues.retired` 回滚早期 P2、内存压力检查前移至 `pop_front()` 前、以及 `bg_worker[0]` 退场原子置 `retired` 并无嵌套锁转交 P1 至 `urgent_mtx.p1_fallback`。R2 双卡实测 Clean S1 与 `A1-冷` `SETTLE_AUTO_EXIT` 均达 **`drained=true`**，NV `A1-冷` `elapsed=21.17 s > 15 s` 零误杀且 **`hot_prewarm=1474/1478`** 彻底消除漂移；NV Clean S1 锚点后等待由第 2 闸的 `7/114.96 ms` 直降至 **`2/42.14 ms (-63.3%, max=36.63 ms)`**（同步更正第 2 闸文档原「因 `drained=false` 未排空」的误归因）。
   - **保留的 NV 侧诚实观察**：① NV Step 8 跨进程自检 `60/60` 全命中（`0 miss`），但 R2 单趟出现 `late_ge20=6/30`（`verdict=B1_CROSS_PROCESS_SLOW`，NV 驱动冷缓存抖动，实玩 Clean S1 `cold=0, load_miss=0, stut_pso_post=0`）；② 启动屏（`t ~ 1.5–4.0 s`）首次绑点等待 `687 MiB` `plib` 冷打开（`open_ms=3.34 s`）仍计入 `pre`；③ 全部暖 NV 跑测 `cold_compile=0`，`D2`（`>=100 MiB` 3D 局内禁 `Serialize`）分支由单测覆盖；④ NV/AMD `a5_pressure_cap1280` 8 帧热保护（`1,452–1,593 > 1,280`）继续按设计防 UAF。
2. **[A4 / A5 局部开放世界方差与 `cap=1280` 8 帧热保护下限如实留档]**：
   - 第 2 闸 RX 9070 3 路线 ×3 趟同二进制 A/B 中，`city_1209` 全面优于 `EAGER=0`（`anc -0.617 s / wf1 -7.77 ms / avg -0.28 ms / 1%low -0.86 ms / >33.3 4→0 / VRAM -104.8 MiB`）；`city_2148`（`avg -0.27 ms`，`1%low +1.02 ms`，`VRAM +101.9 MiB`）与 `drive_real`（`avg +0.13 ms`，`1%low +1.52 ms`，`WS -37.1 MiB`，`VRAM -75.5 MiB`）因单趟开放世界车流/流送突发在 3 趟中位数上呈 `+1.02 / +1.52 ms` `1% low` 波动；R2 同日对照中 `EAGER=1` 在双卡均快于同二进制 `EAGER=0`（RX 9070 `17.52 vs 17.78 ms, -0.26 ms`；RTX 4060 Ti `40.58 vs 42.03 ms, -1.45 ms`）。
   - **A5 模拟高压 `GTA6_PSO_LRU_CAP=1280`**：双卡均零 UAF 零 `d3d12_errors`（RX 9070 `evicts=4,730 / rebind=3,986`，RTX 4060 Ti `evicts=4,585 / rebind=3,706`）；因 3D 场景单 8 帧热窗口内同时活跃绑定的唯一 PSO 达 `1,452–1,593` 条（`> 1,280`），`PSO_LRU_MIN_AGE_FRAMES=8` 安全保留在途热项防 UAF（Normal 稳态双卡全趟均严格 `3,216–3,299 <= 4,096`）。
3. **[R2 残余锚点后动态键（按 `AGENTS.md §2` 诚实留档供后续离线反查回填）]**：
   - R2 将 `PREMAT_DYNAMIC_KEYS_HI64` 扩至 17 条后，Clean S1 认领量由 `1–2` 条增至 RX 9070 `5–7` 条、RTX 4060 Ti `3` 条（全 `rts0_mm=0`）；少量尚未命中清单的开放世界/场景特定动态键仍如实留档：如 W32 `city_center` `mesh:bp=74197@df155c06b21de719cff1265e8e0b9920@0x9ac425da756ad2bb`（1 条）、W64 `city_1209` `f6322d50d5272258702f36a6f5142f9d` 与 `a682a4cc...`/`a315dc58...`/`d74e7328...`、`newgame` `1ddb9d4b...`/`e0c10bc6...`/`e5413478...`/`a1eb456c...`；双卡仍 100% 实证 `post_anchor_reg comp=0`，待后续反查增量补入 `PREMAT_DYNAMIC_KEYS_HI64`（<=64 上限）。
4. **[既有 `AGENTS.md §4` 1440p 1:1 基线差距与后续合入/第 3 步状态]**：
   - RX 9070 `city_1209`/`drive_real` 稳态 1% low 倍率（`1.337×–1.386×`）及 `drive_real` 均帧属 `EAGER=0` 与 `EAGER=1` 共同的既有非 PSO 性能基线，非本分支引入；当前 `GTA6_PSO_EAGER=0` 保持默认关闭，等待独立审核窗口 `fa38f259` 完成 Gate 2 R2 复审后由主窗口合入 `master`（注：外部 `master` 在 R2 期间推进至 `55f5de6` 的 3 笔 `sidecar/cmdlist/buffer` 提交与本分支 PSO 核心文件零重叠）再启动第 3 步切默认与删旧池。

---

## 2026-12-27 PSO 创建期实例化重构第 3 步（分支 `arch/pso-create-time`，回滚 tag `pre-pso-step3 = 830a946`，提交 `a820585` / `1ec1d08` / `69c3792` / `173a1af`，默认 `GTA6_PSO_EAGER=1`；未合入 `master`；详证见 [`PSO_CREATE_TIME_REFACTOR.md`](PSO_CREATE_TIME_REFACTOR.md) §4.7）闭环与诚实边界

1. **[第 3 步已闭环项]**：
   - 完成与 `master 0.0.18`（`6ddd9cc`）合并对齐，并将 `r5` `G6SD0002`（`pso_hot_seed_descs_w{wave}_v6.bin`）+ 5 层校验只读 `assets/shaders.rpf` 借用 + 两阶段门控统一合流至 `CreateBgScheduler` `bg_worker[0]` → 单一 `PreMatCache`（`PREMAT_BY_DISK_KEY`），删除重复 `G6PM v1` 与 `DynPreloadRunner`；
   - 将 `GTA6_PSO_EAGER` 默认翻转为 `1 (true)`（保留 `=0` 零旧池应急开关），彻底删除 `G6HD` v1、旧 `HotPrewarmPool` 与 `HEAVY_PSO_SEED_KEYS_W64`，净删 **`-2,214` 行**（`+960 / -3,174`）；
   - 真卡首跑即时捕获并修复 `PreMatDynRunner::step` 复水缓冲未 `resize`（`len == 0`）致 `156` 条未注册 `G6SD0002` 条目全量跳过的缺陷（`173a1af`，含 WARP RLDO 单元回归测试）；修后双卡 15/15 趟均实证 `loaded=155–156, miss=0, rts0_mm=0, rpf_borrow=(psos=5,st=7,fail=0)`，RTX 4060 Ti `r2`/`r3` 锚点后 PSO 等待降至 **`0 / 0.00 ms`**，全量 28/28 默认 ON 趟 `rt_pso_compile=0 / cold_compile=0 / load_miss(fg)=0 / fg_disk_hit=0 / d3d12_errors=0 / 搬运=0 / plib=(released=1, rc_after=0)`。
2. **[诚实未证实项与残余边界]**：
   - **`PreMatDynRunner` 个别 `skip_sh=1` 时序竞态（RX 9070 7/12 趟）**：RX 9070 `step3_rx9070_v2` 中 7/12 趟录得 `skip_sh=1`（`loaded=156` 不变、1 条 `G6SD0002` 项在 `bg_worker[0]` 扫描瞬间着色器尚未注册且未在 RPF 借用白名单内；RTX 4060 Ti 3/3 趟 `skip_sh=0`），若该项局内绑定会平滑走 `urgent_worker` P0 盘库加载（0 冷编、0 崩溃）。
   - **少量非确定性开放世界动态键（`post_anchor_reg=0..6`）**：Clean S1 仍有极少量场景/车流相关锚点后动态键（如 `city_center`/`mark_004`/`newgame`）经 `urgent_worker` P0 盘库命中消化（Clean S1 6/6 RX 9070 趟与 3/3 RTX 4060 Ti 趟均达成 `stut_pso_post=0`），留待后续常规热集巡检按 `AGENTS.md §2` 增量收入。
   - **RX 9070 v2 宿主机 `ToDesk`/`wemeetapp` 争用与 `MEM_PRESSURE MODERATE` 边界**：`step3_rx9070_v2` 期间宿主机桌面常驻 `ToDesk` 与 `wemeetapp` 间歇占用 ~`3.4 GiB` VRAM，将 RX 9070 DXGI 预算由 `15,419 MiB` 压低至 `11,918–12,156 MiB`，致 6/12 趟触发 `MEM_PRESSURE MODERATE`（`cap_eff 4096 → 2048`、`evicts=1,427–1,697`、`rebind=1–252`，含 `steady_city_2148_r3` 1 帧 `50.32 ms` 含 `11.52 ms` 重绑 wait）并令 `s1_city_2148_r1`（`23.20 ms`）、`steady_city_2148_r3`（`26.83 ms`）及 `s1_mark_003`（`29.53 ms`）出现非 PSO GPU 争用偏慢；同分支零压力 `NORMAL` 趟均达 `>60 fps`（`16.20–16.57 ms`），且同分支 v1 `DRED=1` `city_2148` 稳定 `17.46–17.88 ms`。如需补拍 100% 无桌面录屏争用的 RX 9070 `city_2148`/`mark_003` 纯净 3 趟基线，可在关闭宿主机录屏软件后单独补跑。
   - **未在本轮重复覆盖项与既有限制**：RTX 4060 Ti `A1-冷`（零盘库）与双卡 `A5 cap=1280` 人工高压压测已于第 2 步第 2 闸与 R2 全量通过，本轮第 3 步未改动对应冷编/LRU 驱逐状态机故未重跑（RX 9070 v2 的 6 趟 `MODERATE cap=2048` 实况验证了活体驱逐重绑零错）；原 `bridge_guard` `54` 处非桥 `shadow` 字面误报与 1440p 1:1 既有 `AGENTS.md §4` 均帧/1% low 非 PSO 差距保持原样。

---

## 2026-12-27 PSO 创建期实例化重构第 3 步修订（分支 `arch/pso-create-time`，回滚 tag `pre-pso-step3-fix = 40ee7e7`，提交 `68710b1` / `ebdaf05`；未合入 `master`；详证见 [`PSO_CREATE_TIME_REFACTOR.md`](PSO_CREATE_TIME_REFACTOR.md) §4.8）闭环与诚实边界

1. **[复审 2 项必须先修项 `S3-B1`、`S3-B2` 均已闭环]**：
   - **`S3-B2`（`68710b1`）**：合入最新 `master fb857f4 (0.0.18d)` 并保留双侧全部修复（`safety.rs` 同时保留 `0.0.18a` `eval_pagefile_emergency` + `D5` `freeze_submissions_for_clean_exit()` + `D3` 进度计数），将 `query_os_avail_mem_bytes()`、`AvailPageFile` 线程门控（`<2 GiB → 0`, `<4 GiB → <=1`）与 `<1536 MiB` 暂停守卫显式迁入 `resolve_create_bg_threads`、`create_bg_scheduler`、`bg_worker_should_pause_under_pressure`、`bg_worker`（`pop_front` 前无损暂停）与 `PreMatDynRunner::step`。
   - **`S3-B1`（`ebdaf05`）**：在 `PreMatDynRunner::step_mode` 补回 `PREMAT_LIVE >= MAX_PREMAT_LIVE_PSOS → Wait` 门控并新增 `s3_b1_*` / `s3_b2_*` 单测，全量 `290` 项 Rust 单测（`151+101+38`）、`bridge_guard EXIT=0`（0 新增桥）、旧符号 `0` 残留、Wave32 WARP 75 s `total=0` 及双卡 Clean S1 冒烟全部通过。
2. **[诚实未证实项与旁路观察]**：
   - **物理 16 GiB RAM + 紧缩 `AvailPageFile < 1.5 GiB` 实体机实跑**：本机（48 GiB RAM / `138 GiB` PF）与 `nvgpu`（64 GiB RAM / `57.9 GiB` PF）均为大内存主机，`S3-B2` 的 `<2 GiB` / `<4 GiB` / `<1536 MiB` 边界由单测 `s3_b2_avail_pagefile_gates_bg_threads_and_pauses_under_1536mib` 与 `safety::tests::pagefile_emergency_*` / `pc_platform` 单测覆盖，未在物理 16 GiB 机复放；
   - **`S3-B1` 主菜单静置 `>=36 s` 满载 `512` 项真机触发**：由 `s3_b1_premat_dyn_step_mode_waits_when_live_cap_reached_preventing_spin` 单测直接覆盖 `MAX-1 / MAX / MAX+16` 全边界，未在真机刻意停驻主菜单 40 s 复现；
   - **旁路观察（非 PSO 既有竞态）**：远程 `nvgpu` 匹配盘库 `v2` 趟在 `SETTLE_AUTO_EXIT (111.920 s)` 冻结提交瞬间触发 1 次 `runtime/platform/src/pc_bink.rs:297` 视频上传线程 panic（不属本分支改动文件；补跑 `v3` `ExitCode=0 / plib=(released=1, rc_after=0)` 通过），留待后续独立跟进 `pc_bink.rs` 退出同步。


---

## 2026-12-27 主窗口第 12 轮：PSO 架构重构第 3 步合入 `master`（`8fc4178`，基线 `fa8abeb`，回滚 tag `pre-pso-step3-merge`）合入后诚实未证实项与旁路观察

1. **[已闭环合入与验证范围]**：
   - `arch/pso-create-time @ cb74675` 已以 `git merge --no-ff` 零手工冲突合入 `master`（`8fc4178`），并通过 `297/297` Rust 单测、`bridge_guard EXIT=0`（桥标记 `59` = `5` 真实 + `54` 非桥 `shadow`，`+0` 新增）、Wave32 WARP 75 s Debug+GBV `total=0`、RX 9070 Clean Step 8 + `city_1209` 30 s（`17.12 ms / 58.42 fps`）+ `newgame`（`"是为了我妈才偷的"` `exact_mag=0`）及 RTX 4060 Ti 16 GB `nvgpu` Clean S1 `city_center` 30 s（`39.79 ms / 25.13 fps, >50=0, post_wait=0/0.00 ms, exact_mag=0`）全部合入后门禁；分支 `arch/pso-create-time` 可归档。
2. **[诚实未证实项（沿用并明确记录）]**：
   - **物理 16 GiB RAM + 紧缩 `AvailPageFile < 1.5 GiB` 实体机复放**：本机（48 GiB RAM / `134.9 GiB` PF）与 `nvgpu`（64 GiB RAM / `58.0 GiB` PF）均为大内存主机，`S3-B2` 的 `<2 GiB` / `<4 GiB` / `<1536 MiB` 门控与无损暂停由 `s3_b2_*` + `safety::tests::pagefile_emergency_*` + `gta6_platform` 单测覆盖，未在物理 16 GiB 低页面文件主机上实跑复放；
   - **`S3-B1` 主菜单静置 `>=36 s` 满载 `512` 项真机触发**：由 `s3_b1_premat_dyn_step_mode_waits_when_live_cap_reached_preventing_spin` 单测直接覆盖 `MAX-1 / MAX / MAX+16` 全边界，未在真机刻意停驻主菜单 40 s 复现；
   - **RTX 4060 Ti 合入后离线 Step 8 重跑与全路线扩展**：`nvgpu` 本轮采用与已验证 Wave32 `shaders.rpf` 匹配的现成 Clean Wave32 `pso_cache_w32_v6.bin` + `pso_hot_seed_w32_v6.bin` + `G6SD0002`（零本机 `pso_hot_keys`），覆盖了 `city_center` 30 s Clean S1，未在 `nvgpu` 重跑全量 Step 8、`A1-冷` 或 `A5 cap=1280`（前序第 3 步独立分支已验证）；RX 9070 合入后未重跑全 7 路线矩阵（`drive_real`/`veg_walk`/`coast_walk`/`suburb_walk` 等）及 `GTA6_PSO_EAGER=0` 应急开关；
   - **宿主机桌面争用与 `AGENTS.md §4` 1440p 1:1 既有基线**：RX 9070 `s1_city_1209_default` 在 `t=93.03..95.16 s` 受宿主机桌面软件（`GameViewerServer`/`dwm`）瞬时占用影响使 DXGI 预算短暂降至 `12,046.1 MiB`（`2.13 s` `MODERATE→NORMAL`，期间活体 `evicts=1,476 / rebind=185` 零错，含 PSO 卡顿仍为 `0`）；默认 1440p 1:1 下 `city_1209` `1% low` 倍率（`1.880×`）与均帧（`17.12 ms`）仍受既有非 PSO 渲染/流送开销及宿主机争用制约；
   - **旁路观察（非 PSO 既有缺陷）**：① 首跑 `s1_city_1209`（未设 `GTA6_IGNORE_SETTINGS_JSON=1` 加载了本机用户全极高+光追 `settings.json`）在 `SETTLE_AUTO_EXIT` 退场后 `3 ms` 再次撞到既有 `runtime/platform/src/pc_bink.rs:297` 退出竞态 panic（隔离设置后 `s1_city_1209_default` 与 `s1_newgame_mom` 均 `ExitCode=0`），留待后续独立修复 `pc_bink.rs` 退出同步；② `tools/bench/run_teleport_run.ps1:442` 在 `$cbHits` 命中时引用未定义变量 `$RunDir`（应为 `$OutDir`），且正则会把黑盒文本里的字面量 `DeviceRemoved` 误判为熔断，留待后续清理脚本时一并修正。

---

## 2026-12-28 主窗口第 13 轮：`gi=3` 全分辨率光追镜面反射合入 `master`（`b628103` + `fd12205`，基线 `e530a45`，回滚 tag `pre-gi3-merge`）诚实未证实项与旁路观察

1. **[已闭环合入、确定性修复与验证范围]**：
   - `feat/gi3-fullres-sr @ 89ed35e` 已以 `git merge --no-ff` 合入 `master`（`b628103`，3 文件解冲保留双侧语义且 `pso_heavy_keys.rs` 热表 0 键丢失）；同步修复离线编译器 `sr_fullres.rs` `HashSet` 随机迭代非确定性（`fd12205`，2-pass 全量 25,905 支 Wave64 逐字节一致），重烤双波 `shaders.rpf` / `shaders.w32.rpf` 并更新签名表。
   - 全部合入后门禁通过：`gta6_native 153/153`、`gta6_platform 106/106`、`pe_relinker 39/39`、`gfx10_dxil` `sr_fullres 2/2 + ei_fold 5/5`、`bridge_guard EXIT=0`（桥标记 `59` = `5` 真实 + `54` 非桥 `shadow`，`+0` 新增）、Wave32 WARP 75 s Debug+GBV `total=0`、RX 9070 Clean Step 8 + 默认 `city_1209` 30 s（`17.13 ms / 58.39 fps`）+ `gi=3 city_1209` 30 s（`23.73 ms / 42.15 fps`, `>50=0`, `x%8_range=0.210`, 零绿紫/条纹）+ `gi=3 newgame`（`"是为了我妈才偷的。"` `exact_mag=0`）以及 RTX 4060 Ti 16 GB `nvgpu` Clean S1 `gi=3 city_center` 30 s（`r3 ExitCode=0 / 55.25 ms / out_f12996_t85.7s.png gcast40=0 exact_mag=0 x%8_range=0.186`；`r1 NORMAL` 压力 `premat=156/5/151, post_wait=0/0.00 ms`）；分支 `feat/gi3-fullres-sr` 可归档。
2. **[诚实未证实项与旁路观察]**：
   - **既有 `gfx10_dxil` 全 crate 单测 26 项失败（非本轮回归）**：运行 `cargo test --release --offline --locked -p gfx10_dxil` 报 `240 passed; 26 failed`，全部 26 项均为上游 `dfdc1a3` 既有 `valu_tests`/`wave64_tests`（`"root input outside PC b0"`），与 `sr_fullres`（`2/2 PASS`）和 `ei_fold`（`5/5 PASS`）无关，留待编译器单测清理专项修复。
   - **启动转场偶发 `doomsday.exe+0x31f50`（`0x80000003`）BIG0 子池 1 游标耗尽（与 `gi=3` 无关，待跟踪）**：合入后 RX 9070 首跑 `s1_city_1209_gi3` 于 `t=2.31 s`（Frame `#2293`，进入 3D 前，`dispatches=0, rt_dispatches=0`）在 `0x4fd1c3e -> 0x12224f -> 0x4d5a53 -> 0x4e310f0 -> 0x4e319c0(0x7fc, 4, 1) -> 0x31e30` 触发 RAGE `int3`（`R12=1, R14=0, R15=0xfffff800`，BIG0 子池 1 顶部游标耗尽归零），当时 4 条 PSO `CreateBg` 后台线程正并发预热且恰逢 `AsyncTexStagingRing` 启动转场；复跑 `s1_city_1209_gi3_r2` 与 `s1_newgame_mom_gi3` 均未复现（`ExitCode=0`），留待后续排查 `CreateBg` 与加载期主线程单帧 `0x4d5a53` 排空的时序竞争。
   - **RTX 4060 Ti (`nvgpu`) 着色器与压力边界**：远端 `nvgpu` 冒烟采用合入 `master` 二进制 + 远端同源 `gi=3` Wave32 `gi3_stage/shaders.rpf`（仅在 5 支 `CS_TemporalResolve*` 常量池 ID 排序上早于 `fd12205`，指令语义等价）+ 合并二进制现场 `--prewarm-pso --hot-only` 产出匹配 `G6SD0002`/`hot_seed`，未通过公网重传 `698 MiB` `shaders.w32.rpf` 并重跑完整 96,506 条 Step 8；此外 `r3` 期间远端主机外部任务短暂将显存预算压低至 `8,202 MiB` 触发 `HIGH` 压力（`evicts=2,320`，零错，`ExitCode=0`），而 `r1`（`NORMAL` 压力 `premat=156/5/151, post_wait=0/0.00 ms`）在 `SETTLE_AUTO_EXIT` 后 `0.034 s` 再次撞到既有 `pc_bink.rs:297` 退出竞态。
   - **未在本轮重复覆盖项与 `0.0.20` 发版前置项**：合入后未重拍画质设置页 UI 重启提示截图（独立分支 `ui_gi3_final/out_f23468_t19.5s.png` 已核实）及全 7 路线 `gi=3` 矩阵；`gi=3`（全分辨率光追）在 1440p 1:1 属用户手动开启的超规格档位（RX 9070 `23.73 ms / 42.15 fps`，RTX 4060 Ti `55.25 ms / 18.10 fps`），默认 Series X 预设（`gi=1`）仍保持 `17.13 ms / 58.39 fps`；后续发版（`0.0.20`）时须随打包流程同步刷新 `tools/installer/Program.cs` 中锁定的 `shader_compiler` / `rpf9_cooker` SHA。

---

## 2026-12-28 主窗口第 15 轮：`0.1.0` 前 BUG #22 / #26 修复、BUG #33 定性与 5 条冷编 PSO 热键（`35799d4` / `f787000` / `94cb535`，基线 `f27f788`，回滚 tag `pre-010-bugfix`）诚实未证实项与留档项

1. **[BUG #33 定性留档：原版 `1.0.2.1` 蝴蝶门超跑受损维修后上下车瞬移回退（非 PC 移植缺陷）]**：
   - 取证来源：`<local-assets>`（`0.0.19`, `0 mods`）。全量审查 `pe_relinker` 1,448 条补丁、`runtime/platform/src/pc_kbm*.rs` 与 `runtime/native/` 确认：**0 处**改动触及载具车门碰撞、修车状态、车门铰链或 `CTaskEnterVehicle`/`CTaskExitVehicle` 状态机；该现象为原版 Xbox `1.0.2.1` RAGE 引擎对蝴蝶门超跑（Emerus 等）受损维修后门位受阻触发的内置瞬移入座/离座兜底行为，按规则不作魔改脚本或伪造结果；
   - **未实跑项**：本轮未在隐藏隔离桌面生成受损维修后的 Emerus 实车复现并对照正常街车 `F`/`Y` 上下车，仅完成完整静态与证据取证定性。
2. **[旁路崩溃留档：`33_a0001` (`0.0.19`) 中捕获的 FFX FG `PrepareV2` 空指针 SEH 崩溃]**：
   - `33_a0001` 反馈包日志与崩溃记录暴露 `amd_fidelityfx_framegeneration_dx12.dll+0x2995`（`0xC0000005` 空指针解引用），属独立于 `#33` 车门动画的帧生成管线缺陷，当前由独立分支 `fgfix` 专项跟进修复，本轮未在 `master` 重复修改。
3. **[`#32`（4 条）+ `#33`（1 条）5 条冷编 PSO 的离线 `G6TC` 采集边界 + Clean S1 `03` 单条动态 `0.3 ms` P1 键]**：
   - 5 条冷编 `rage_hash` 已全部合入内置 `HOT_PSO_RAGE_HASHES`（`f787000`，`2,606→2,611`）；因这 5 条键产生于 Ultra 档 / 特定玩法场景且尚未离线抓入 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz`，Step 8 `pso_hot_seed_w64_v6.bin` 仍为 `3,615` 条（后续若在对应存档与画质下用 `GTA6_PSO_CAPTURE_COLD=1` 采得 `G6TC` 行，可直接并入 `gfx_pso_manifest.tsv.gz` 自动纳入离线预编译）；
   - Clean Step 8 后的干净首局 `03_s1_city_1209_clean` 全程 `fg_fresh_pso=0 / load_miss(fg)=0 / fg_disk_hit=0 / rt_pso_compile=0 / post_wait=0/0.00 ms`，但在 `WORLD_ANCHOR (47.150 s)` 录得 1 条 688 B 动态 gfx PSO `4e7f5e036b98bc23c84ff991101284f9`（`rage_hash=0xe093a5357d25abb8`, `prio=P1`, `compile_ms=0.3 ms`）未命中盘库并在后台存回 `plib`（后续 `04..09` 全部 `cold=0`），诚实留档供后续离线 `G6TC` 增量补入。
4. **[诚实未证实与环境边界]**：
   - **未测硬件与路线**：本轮全部真卡验证在本地 RX 9070（Wave64，1440p 1:1 Series X 默认）完成，未在远程 RTX 4060 Ti（Wave32）、RDNA2、6 核 CPU 或 8 GB 显存实机重跑，也未重跑全 7 路线（`drive_real`/`veg_walk`/`coast_walk`/`suburb_walk` 等）矩阵；
   - **宿主机后台 CPU 争用对 `09_city_1209_steady_noprof` 的影响**：`09_city_1209_steady_noprof`（`-ProfileOn 0`）在 12:15 跑测时遭遇宿主机并行编译 CPU 争用（`plib open_ms=104.2 ms`、`bg=6,482 ms` 约 2.5× 慢），录得 `20.45 ms (48.90 fps, med 18.97 ms, >33.3=69, >50=12)`；同批次无争用时 `03_s1_city_1209_clean`（除单帧剖析落盘）`16.29 ms (61.38 fps)`、`04_bug22_phone_postfix` `16.37 ms (61.10 fps)`、`05_bug26_mark005_usermark` `15.33 ms (65.24 fps, >50=0)`；
   - **既有限制延续**：`06_bug26_mark006_budget12045` 在 `Frame #30001` 遇晨间 245 MiB / 2,776 纹理流送突发将 `vram_local` 推至 `9.56→10.30 GiB`（余量 `<2.5 GiB`）属真实流送尖峰触发的单次 `MODERATE`；既有退出期 `pc_bink.rs:297` 竞态仅在早期临时诊断跑测 `diag_22_dsp_dump*` 出现一次，正式 9/9 验证趟全部 `ExitCode=0`；`bridge_guard` 原始 `59` 标记仍含 `54` 处非桥 `shadow` 字面量与 `5` 处 `DepthUavBlitter`（`+0` 新增）。

---

## 2026-12-28 着色器源码化分支（`arch/shader-source @ 3ada0e9`）合入诚实边界记录

1. **[诚实回撤，零放宽阈值，`enabled = false`] 2 支未启用的 WIP 着色器**：
   - `CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` (`a3ab37da548f`)：原版离线 w64 (`v_rcp_f32`) 与 w32 (`refine_rcp_nearest`) Oracle 自身存在 26 处 `R8_UINT` 帧计数整数位失配，已置 `enabled = false` 退回 Oracle 保留 WIP 源码；
   - `CS_ScreenProbes_RadianceSpatialFilter` (`7238682add31`)：视差截止临界边界 `cos_err = 0.995` 存在 `0.0002%–0.0010%` 像素权重翻转及 Oracle WARP OOB，已置 `enabled = false` 退回 Oracle 保留 WIP 源码。
2. **[WARP 平台硬限，承接 `OI-004`] 6 支 Oracle 显式声明 `[WaveSize(32/64)]` 的 CS**：
   - `BilateralGrid` (`aeafbb31c677`)、`b5b838548eaa`、`87e6a65cc86e`、`6e87de15f83d`、`189706aae8c1` (`CS_TAA2_Resolve`)、`80b5ede01fb8` (`CS_ProjectionIteration`) 的官方 Oracle DXIL 显式声明 `[WaveSize(32/64)]`，Microsoft WARP Wave4 依 `OI-004` 拒编 Oracle PSO；我方波宽无关 w32 洁净室候选在 `shader_verify --backend warp --d3d12-debug` 与整机 Wave32 WARP 75 s Debug+GBV 中全部 0 D3D12 Debug 错，等价性已由 RX 9070 + RDNA2 双卡双波全 PASS 及 `nvgpu` RTX 4060 Ti 16 支实测闭环（`-9.9%..-12.2%`, 0 摘除）覆盖。
3. **[已修复] `CS_Disocclusion` (`4791687e3a14`)**：经离线 `wave_policy = "wave64_explicit_w32_agnostic"`（零运行时分支），RDNA2 w64 已翻正为净提速 `-9.28%~-17.54%`，RX 9070 w64 `-24.3%~-27.6%` / w32 `-51.4%~-51.8%`。
4. **[独立分支阶段 `nvgpu` 观测记录]**：`arch/shader-source` 独立验测中远端 `nvgpu` 偶见虚拟显示驱动 `OrayIddDriver`/DWM 拉高 `Present`（`4.3 → 9.3 ms`）及既有 NVIDIA `post_anchor` 未入热种盘命中延迟（`FEEDBACK_002`，与 Oracle 对照持平）；合入 `master` 后将随联合双波重烘重新执行完整的 `nvgpu` Wave32 门禁。

---

## 2026-12-28 键鼠第 14 轮：方案 B + 左 Alt 伴侣/角色切换菜单与独立 `LALT`/`RALT` 键帽（分支 `feat/kbm-pc-redesign`，基线 `fd12205`，回滚 tag `pre-kbm-pc-redesign`；详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §21）诚实边界与待手测项

1. **已闭环与实机证实项**：右 Alt 默认彻底零反应 + v1→v2 配置迁移、左 Alt 呼出 `ctx[480]` + 鼠标左右选人（`cur=Some(Jason)` 直读 `CPed` 模型哈希 + 伴侣哈希反推兜底）+ 0.00° 3D 视角锁定 + 松手 3 拍 `42`/2 拍 `41` 脉冲、`ctx[480]` 局部 `E/Q/R/F/LMB → 701/703/702+802/704/705` 改键 + 全冲突抑制（含 `830/831`）+ 退出松手锁存（`sup=0x08` 实证零泄漏）、以及离线 101 枚键帽重烘焙下 `Key_LAlt (169, "LALT")` 与 `Key_RAlt (200, "RALT")` 双键帽在 RX 9070 实机同屏渲染。
2. **诚实未覆盖 / 留待后续边界**：
   - **角色切换界面实时高亮反馈（`_jasonHighlighted` / `_luciaHighlighted`）**：经静态查证属 `data.rpf:602#824` 中 Scaleform/Noesis `UiHudDataProvider._characterSwitchData` 数据绑定路径而非 EXE 静态裸全局偏移，按第 14 轮约束未猜测写偏移，当前鼠标左右选人逻辑/确认/取消闭环完整，视觉头像边框实时高亮留待后续接入 Noesis/Scaleform 数据绑定；
   - **第 2 章双主角同屏真实切镜与场景 6 伴侣遇险实战**：本机可用存档（`city_center_save` 等）均处于第 1 章单主角阶段（露西娅尚未解锁可切），实机已验证 `ctx[480]` 全功能、鼠标选人武装、松手脉冲 `42+41` 与 0° 镜头锁；双主角真实跨人切镜、伴侣实际指令动画及场景 6 遇险紧急切人留待用户切至第 2 章双人存档后在可见桌面手测；
   - **旁路观察（非 KBM 既有缺陷）**：`r14_partner_switch_final` 在 25 s 全部测试完成进入 `SETTLE_AUTO_EXIT` 退场 `38 ms` 后再次复现上条已登记的 `runtime/platform/src/pc_bink.rs:297` 停机视频上传线程竞态；同批 `r14_partner_switch_verify` 与 `r14_lalt_ralt_icon_visual_v2` 均 `ExitCode=0`；
   - **未在本轮范围**：按第 14 轮定向范围未跑 1440p 1:1 30 s 七路线稳态矩阵与 Wave32 WARP 75 s（纯平台输入/离线图标改动，留待合入 `master` 发版门禁）；键鼠 PC 重设计第 2 批（主情境状态机路由器、20 个仅哈希节点全覆盖、`aid=87` 掩体短按纠偏等）留待下一轮继续推进。

---

## 2026-12-28 键鼠第 15 轮：`KBM1-M1` + BUG #29/#23/#27/#24 修复与 BUG #32F 核查（分支 `feat/kbm-pc-redesign`，回滚 tag `pre-kbm-r15 = f8d1115`，提交 `7120756` / `f10d45a` / `87d0588` / `4355c6d` / `e15cebb`；详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §22）诚实边界与留待 `0.1.0` 复测项

1. **已完成单测与 RX 9070 实机闭环项**：
   - 5 项代码改动全部通过 `gta6_platform 115/115` 离线单测与 `bridge_guard EXIT=0`（0 新增桥标记、0 新增 EXE 补丁、0 新增 DLL 导出）；
   - RX 9070 实机已直接证实：`INPUT_VEH_QUICK_ABILITY_TAP -> pc_id=118 (Key_E)`（BUG #29 图标闭环）、`mark_007` 徒步长按 `Shift`/`Ctrl` 零 `154..=157/188` 泄漏（BUG #27 放宽安全边界）、`F`（`50:INPUT_ENTER`）触发车门交互与 `[F] 复制钥匙 / [R] 砸窗` 提示、以及第 14 轮 `LAlt` 伴侣菜单 + `RAlt` 0 反应完整非回归（含 `KBM1-M1` 守卫）。
2. **诚实未覆核实机任务现场（本机无对应任务中期存档，留待 `0.1.0` 合入后用原任务存档/可见桌面复测）**：
   - **BUG #23（`mark_003` 复制钥匙 2D 选方向与防踢车）**：第 1 章默认自由存档 `SARC0015` 未持复制钥匙设备（`r15_r18drive_bug29_bug32f_r14` 截图 `out_f26807_t31.3s.png` 实证货车门 `[F] 复制钥匙` 置灰），单摇杆 2D 方向控制器（鼠标+`WASD`/`IJKL`/方向键）、`LMB` 踢车抑制与 `[Mouse]` 图标由反汇编校验 + 单测全覆盖，真实复制钥匙转环过关留待持该道具的任务存档实测；
   - **BUG #27（`mark_007` 黄色剪叉升降台实机升降）**：RX 9070 传送至精确坐标 `(-845.684, 764.727, 0.637)` 证实该升降台为任务生成道具（自由漫游仅见褐砖外墙），已实机确认放宽 `154..=157/188` 至 `World3D` 徒步 0 泄漏，任务内踩台 `Shift`/`Ctrl` 升降留待原任务存档复测；
   - **BUG #24（`mark_004` 地铁持枪压制 `LMB` 施压）**：本机无地铁压制任务存档，持枪且 `51 INPUT_ATTACK` 被 RAGE 禁用时放行 `308..=312` 及正常持枪枪战拦截由 `M.bin` 审计 + 单元回归覆盖，真实任务压制互动留待 `mark_004` 复测；
   - **BUG #29（实车内按 `E` 触发氮气加速）**：已在 RX 9070 实证 `INPUT_VEH_QUICK_ABILITY_TAP -> Key_E` 图标统一，但 `r18_drive_lot` 刷出上锁货车、`city_drive` 传送在人行道前车距 ~30 m，尚未在氮气装备车 `in_veh=1` 下实测喷射特效，留待 `0.1.0` 实车复测；
   - **BUG #32F（`mark_001` 早餐店肌肉车 `F` 进车）**：经静态审计 `50 INPUT_ENTER` 与 `F` 路径无键鼠缺陷，且验证租机 `save_waitress` 为“9 个月前”咖啡馆女侍者过场而非早餐店停车场存档；结合 `32_a0001/clip.mp4` 中 `0.0.18b` 左上角 `长按 [ALT] 与您的伴侣互动`（现已由第 14 轮迁回左 Alt），建议在 `0.1.0` 合入后按 **`needs_retest`** 复测，未做无效特判；
   - **旁路观察与范围声明**：`r15_city_drive_inveh_bug29_bug32f` 在跑完 18 s 触发 `SETTLE_AUTO_EXIT` 31 ms 后再次命中上条已登记的非 KBM 既有竞态 `runtime/platform/src/pc_bink.rs:297`（PRE/POST HC 均 `0.02 ms PASS`）；按 `GPU队列纪律_通用.md` 本轮未跑 WARP 及 1440p 30 s 七路线全矩阵（留待合入 `0.1.0` 主窗口回归门禁）。

---

## 2026-12-28 主窗口第 16 轮：`doomsday 0.1.0` 合入发布（`e79446b`, `seq=1055`, 公开 `v0.1.0 = 680d629`, GPL tag `shader-compiler-3d13fd6`）诚实未证实项与遗留边界

1. **[明确未合入 `0.1.0` 的分支与特性]**：
   - `fix/fg-crash-30-32`（`<workspace>`）仍为未提交/未合入状态，不在 `0.1.0` 发布清单中；因此 `0.1.0` 公告已如实写明**帧生成（FG）开启时的崩溃/黑影/荧光绿专项仍在独立分支修复中**（默认帧生成关闭不受影响），未作任何失实宣称。
2. **[诚实保留的已知性能与硬件边界]**：
   - **AGENTS §4 参照线现状**：RX 9070 1440p 1:1 默认最高画质 `city_1209` 稳态达 **`15.79 ms / 63.31 fps`**（`>33.3 ms = 0`），但 1% low 倍率 `1.601×`（`25.28 ms`）仍高于 `≤1.25×` 目标线，且本次发版门禁未重跑完整 7 路线矩阵（`drive_real`/`veg_walk`/`coast_walk`/`suburb_walk` 等）；
   - **RTX 4060 Ti 16 GB（非 ReBAR）**：`city_1209` 提升至 **`37.92 ms / 26.37 fps`**（`1% low 47.62 ms [1.256×]`），但其它 NVIDIA 型号（RTX 20/30/40/50 其余 SKU）、RDNA2 实机与 8 GB 显存（低于 12 GB 最低配置）仍待后续扩展覆盖；
   - **Clean S1 单条 0.4 ms 动态 P1 PSO**：RX 9070 Clean S1 `03_s1_city_1209_clean_noprof` 全程 `fg_fresh_pso=0 / load_miss(fg)=0 / fg_disk_hit=0 / >50 ms=0`，仅在后台记录 1 条已登记的 `0.4 ms` 动态 gfx PSO（`4e7f5e03...`, `rage_hash=0xe093a5357d25abb8`），留待后续离线 `G6TC` 采集补入 `gfx_pso_manifest.tsv.gz`。
3. **[源码化着色器与任务点位留待后续]**：
   - 2 支 WIP 源码着色器（`a3ab37da548f` / `7238682add31`）在 `shaders_src/manifest.toml` 中保持 `enabled = false` 退回 Oracle（`burndown.py 16 / 25,905`, `Verify 16/16`）；
   - 键鼠第 15 轮 BUG #23/#24/#27/#29/#32F 的特定任务中期实景存档、以及既有偶发 `pc_bink.rs:297` 退出竞态与 `gfx10_dxil` 上游 26 项遗留 `valu_tests`/`wave64_tests` 单测，均按原样留待 `0.1.x` 专项收口；
   - **私仓本地 tag 说明**：私仓 `v0.1.0` 本地 tag 按 `AGENTS.md §5` 不删除、不强推，仍指向 `5cef9f1`，最终发包及 `Program.cs` `--workspace` SHA 校准提交位于 `e79446b`（`seq=1055`）；公开仓 GitHub 与 GTA HUB 的 `v0.1.0` 与 `shader-compiler-3d13fd6` 均直接指向包含 `e79446b` 完整校准的最终脱敏提交 `680d629`。

---

## 2026-12-28 主窗口第 17 轮：`P1 #1 (G-01 / R2-09)` 全量 PC Native v2 `.ttpf` 切换与 `tex_layout.rs` 删除（`ddc0b10..0ac698a`，回滚 tag `pre-r209-v2-default = 3e1adbf`）诚实边界与留待后续项

1. **[原生化清单剩余项]**：`R2-09` 已正式由 **`桥 → 原生`**（`runtime/native/src/tex_layout.rs` 整删 `-1,110` 行，`bridge_guard --report --check-inventory EXIT 0`），`BRIDGE_INVENTORY.md` §1 `R2-01..R2-11` 仅余 **`1` 项：`R2-07`（桥（仅 T1））** 留待下一原生化专项清除。
2. **[性能与硬件覆盖边界]**：
   - RX 9070 1440p 1:1 Clean S1 `city_1209` 稳态达 **`15.50 ms/f (64.50 fps)`**（优于 `0.1.0` `-0.29 ms`），但 1% low 倍率 `1.621×`（`25.12 ms`）与单帧 `>33.3 ms`（`1` 帧 `35.57 ms`）尚未达到 `AGENTS.md §4` 终态目标线（`≤1.25×` 且 `>33.3=0`），且本轮按定向门禁未跑完整 7 路线矩阵（留待 `0.2.0` 发版验收）；
   - Clean S1 仍保留与 `0.1.0` 同源的 1 条后台 `0.4 ms` 动态 gfx PSO（`4e7f5e03...` / `rage_hash=0xe093a5357d25abb8`，`fg_fresh_pso=0 / fg_disk_hit=0 / load_miss(fg)=0`），留待后续 `G6TC` 补入 `gfx_pso_manifest.tsv.gz`；
   - RTX 4060 Ti 16 GB（`nvgpu`）实测 `city_1209` **`37.23 ms/f (26.86 fps)`**（优于 `0.1.0` `-0.69 ms`），其余 NVIDIA/AMD/Intel GPU 型号留待后续扩展验证。
3. **[开发期单测栈深说明]**：`tools/rpf9_cooker/tests/r52_pc_v2_e2e.rs` 在 Windows 默认 1 MiB 调试栈下调用非优化 `cook_ttpf_v2` 会触发主线程栈溢出（`--release` 下 `0.71 s` 全 PASS，且 `rpf9_cooker --lib` 24/24 debug 全 PASS）；留待后续将测试/烘焙器内大栈帧迁堆或为 `rpf9_cooker` 增加 `/STACK:4194304`。
4. **[未发版与 `0.2.0` 升级说明]**：本轮仅合入 `master` 本地闭环（未推 GitHub、未发版）；因 57 `.ttpf` 格式由 `0x50` 升级为 PC Native v2 `0x52`（体积 `66.382 → 72.730 GiB`，`+6.348 GiB`），安装器 `T-01` 已接入 `v4-pcv2:s3:` 增量重烘路径，发版至 `0.2.0` 时须在更新公告中告知老用户需重跑 Step 3（自动跳过 Steps 2/4/5）。

---

## 2026-12-28 第 7 轮：FG 崩溃 P0（`#33`）+ BUG #30 + BUG #32② 修复（分支 `fix/fg-crash-30-32`，提交 `0eb925c` / `afe7ad9` / `fcfed54` / `dd53cde`，回滚 tag `pre-fgfix = f27f788`；已合入 `master` 待发 `0.1.1`）闭环与诚实边界

1. **[已闭环项]**：
   - **P0 `#33`（`0eb925c`）**：纯原生修复 `runtime/native/src/{framegen.rs, present.rs}` 中 `0.0.19` 帧生成 `SEH 0xC0000005`（`amd_fidelityfx_framegeneration_dx12.dll+0x2995`）生命周期、GPU 同步与前置校验，保留 `RequestDeviceReset`、实时 FG 开关与切镜重置；RX 9070 压测（`gate3_p0_stress`, `Alt+Enter`×6 + 缩放 + 实时关/开 FG + `D3D12Debug=1`）实证 `ExitCode=0 / fg_gen=3036 / resets=14 / resize_kept=8 / preflight_fail=0 / first_err=0 / total=0`；RTX 4060 Ti Wave32 compat 跨厂冒烟（`nv_fgfix_fsr75_fg_on`）实证 `EXIT=0 / fg_gen=1208 / disp 0.281 ms / pace_err 0.150 ms / Nat 30->Disp 60`。
   - **BUG #30（`afe7ad9` + `fcfed54` + `dd53cde`）**：离线着色器完成 `ProducerRTShadowsModeB`（13 支 Mode-B `shadowmask` 折叠）、`rayquery.rs` `tmin_spec` 跳过 AnyHit 候选体与 `lower.rs` 单波组 LDS 屏障，EXE 改写于 `0x05b2814d` 关闭与 240 支 `TL_PS_*` 线性 `b/255` 解码不兼容的 `g_bRTConstantCostShadows`/`g_bRTHairShadowMask`（保持 `g_bRTLocalShadows=1` 走 RAGE 经典逐像素线性 RT 局部阴影管线），并补齐 4 支经典 RT shadowmask CS 随包热键；RX 9070 `b30_part3b_check`（终版 EXE `F41F0627...` + 终版 W64 着色器 `2A072D43...`）`mark_001`/`mark_002` `D3D12 total=0` 且 1:1 裁切目检 `8×8` 暗/灰块与泊松盘黑斑完全消除、实时光追阴影平滑。
   - **BUG #32②（`fcfed54` + `dd53cde`）**：`taa2_entitymask_patches.rs` 3 条补丁消除 `TAA2 75%` 凝神模式整屏荧光绿及水平/竖直接缝（Ultra+FG 与 Default+FG OFF 双趟 `D3D12 total=0` 目检全通）。
2. **[诚实未证实项与后续前置项]**：
   - **14:06 主仓并行 R2-09 `PC_V2_0x52` 共享资产覆写导致终版未能在本地复跑 `gate3`/`gate5`/`gate6`**：主仓 `<workspace>` 并行 R2-09 窗口于 14:06:05 原地将所有工作树共享 Junction 的 `assets/data/ttdb/*.ttpf` 转换为 `PC_V2_0x52`，导致基于 `f27f788` 的本分支加载 `.ttpf` 时报 `DStorage hr=0x8007000d` 并在进 3D 前触发既有 `pc_bink.rs:297` panic（`d3d12_errors=0, POST HC=0.02 ms`）。终版重建产物已通过 Wave32 WARP 75 s Debug+GBV（`gate1`）、RX 9070 Clean Step 8（`gate2`）、RX 9070 BUG #30 `mark_001`/`mark_002`（`b30_part3b_check`）与 RTX 4060 Ti Wave32 FG ON 冒烟（`nv_fgfix_fsr75_fg_on`）；`gate3`/`gate5`/`gate6` 采用本分支在 14:06 前同源实测证据（`rt_local_shadows_patches.rs` 在默认 `rt_local_shadows=0` 下零执行）。**本分支合入包含 R2-09 的 `master` 后，须在合入树补跑一趟默认 1440p 1:1 `r18_city_walk`/`newgame` 回归与 P0 压测终验**。
   - **默认 `city_walk` 稳态 `1% low` 与 1 条启动期 `0.3 ms` P1 gfx 冷编**：`gate6a_def_city_walk` 录得 30 s 稳态 `17.31 ms/f (57.78 fps, 1% low 27.27 ms, >33.3=1, >50=0)`（与 `master` 基线 `17.13 ms` 一致，属既有非本轮引入基线）及 1 条启动期 `P1` 后台 `0.3 ms` gfx PSO（`key=4e7f5e036b98bc23c84ff991101284f9, rage_hash=0xe093a5357d25abb8`，0 前台阻塞，`post_anchor=0`）。
   - **BUG #32①③ 归属分流**：`#32①③` 属键鼠输入/交互问题，按范围未在本分支改动，建议由键鼠窗口跟进。
   - **后续发版刷新**：本分支含 `shader_compiler`（`afe7ad9`）与 `pe_relinker`（`fcfed54`）改动，合入发版时须同步刷新启动器工具 SHA-256 及重烤双波 `shaders.rpf` / `shaders.w32.rpf`。

---

## 2026-12-28 第 8 轮收口（分支 `fix/fg-crash-30-32`，合入 `master @ fe27986` = `e8a02fb`，回滚 tag `pre-fgfix = f27f788` / `pre-fgfix-r8-merge = e0aa3bf`；已合入 `master` 待发 `0.1.1`）闭环、污染标废与诚实边界

1. **[正式标废并发污染趟次并已全量重跑替代]**：
   - 第 7 轮于 `14:05–14:10` 期间经共享 Junction 运行的 `build/runs/fgfix_v3_final/{gate1_warp_w32_75s, gate2_step8_clean, gate3_p0_stress}` **正式标废（作废原因：并发污染）**；
   - 第 8 轮已彻底断开 5/5 指向主仓的 Junction（`<alt-drive>` `157.55 GiB` + 本地 `d3d12` `4.95 MiB`，`verify-all-ttpf-v2 57/57 PASS`），对齐合入 `master @ fe27986` 重建全套产物并单批通过 `build/runs/fgfix_r8_v3_gates/` 全 6 组门禁（WARP 75 s `total=0`、Clean Step 8 `96,505 PSO PASS_FAST`、P0 `#33` 压测 `total=0 / fg_gen=3027 / resize_kept=8`、BUG `#30` `mark_001`/`mark_002` `total=0` 1:1 裁切目检归零、BUG `#32②` Ultra/Default `total=0 / gcast40=0` 目检归零、默认 Series X 1440p 1:1 `r18_city_walk` `17.22 ms / 58.08 fps` & `newgame` `13.77 ms / 72.61 fps` 均 `cold_compile=0 / fg_fresh_pso=0 / FG_MENTIONS=0`、同路线 FG ON `16.65 ms Nat -> Disp 107–123 fps [FG4 x2]`、`24/24 PNG exact_mag=0`）。
2. **[按 `AGENTS.md §2` 登记 2 条非默认模式动态 `db=0` 图形 PSO（无法离线预热之证据）]**：
   - 干净首局默认 Series X 1440p 1:1（`gate6a_def_city_walk`、`gate6b_def_newgame`）严格达标 **`fg_fresh_pso=0 / cold_compile=0 / load_miss(fg)=0 / fg_disk_hit=0 / 含 PSO >50 ms 帧=0`**；
   - 在非默认缩放/凝神模式下捕获 2 条不在 Xbox 离线 `shaders.rpf` 清单（Step 8 已 100% 预编译全部 `96,505` 条清单 PSO，`failed=0`）中的运行时动态 `size=688, db=0` 图形 PSO：
     - `key=4e7f5e036b98bc23c84ff991101284f9`（`rage_hash=0xe093a5357d25abb8`，与主窗口第 15/16/17 轮已登记项同源）：于 `FSR4 75%`（`gate3` / `gate4a` / `gate6c`）首次以 `prio=P1` 在后台编译 `0.3–0.9 ms`（`fg_fresh_pso=0, fg_disk_hit=0`）并写回 `pso_cache_w64_v6.bin`（`gate4b` 复用即 `cold_compile=0`）；
     - `key=26841e636011306df649d7bc2d4e868a`（`rage_hash=0xa26b3fbe19298707`）：于 `TAA2 75%` 凝神模式 `CAPSLOCK`（`gate5a` / `gate5b`）首次以 `prio=P1` 在后台编译 `0.1 ms`（`fg_fresh_pso=0, fg_disk_hit=0`）并写回 `pso_cache_w64_v6.bin`；
   - 原因与后续路线：上述 2 条 PSO 的流描述符（`688 B`）在 Xbox 原版 `shaders.rpf` 离线清单的 `106,696` 行中均不存在，仅在 PC 特定缩放/凝神路径运行期首次构造，因此 Step 8 无法凭原清单离线预编；其仅在后台异步编 `0.1–0.9 ms`（0 前台阻塞、0 `>50 ms` 卡顿），留待后续用 `GTA6_PSO_CAPTURE_COLD=1` 采得 `G6TC` 描述符行并入 `tools/pso_prewarm/gfx_pso_manifest.tsv.gz` 后即可彻底清零。
3. **[诚实未证实项与 `0.1.1` 合入发版前置项]**：
   - **合并后 `nvgpu`（RTX 4060 Ti Wave32）未重跑**：本分支在合并前 `e0aa3bf` 已实证 `nvgpu` Wave32 Compat FG ON 冒烟 PASS（`EXIT=0, fg_gen=1208, disp 0.281 ms, pace_err 0.150 ms, Nat 30->Disp 60`），且 `master @ fe27986` 已实证 `nvgpu` R2-09 `city_1209` `37.23 ms` PASS；第 8 轮在合并树 `e8a02fb` 上未再次排远程 `nvgpu` 复跑，建议主窗口合入 `0.1.1` 发版门禁时补跑 1 趟 `nvgpu` Wave32 FG ON 终验；
   - **默认 `r18_city_walk` 稳态与 `AGENTS.md §4` 终态目标线**：合并后默认 1440p 1:1 `r18_city_walk` 30 s 稳态 `17.22 ms/f (58.08 fps, 1% low 28.99 ms, >33.3=1, >50=0)` 与合并前基线 `17.31 ms` 持平（零回归，略高于 `≤16.67 ms` 目标线且 1% low `1.68× > 1.25×`），全 7 路线矩阵留待 `0.1.1`/`0.2.0` 主窗口发版门禁；
   - **`#32①③` 分流**：仍属键鼠窗口范围，未在本分支修改；
   - **`0.1.1` 发版打包注意**：主窗口合入本分支后，须按发版流程重烘主仓双波 `shaders.rpf`/`shaders.w32.rpf`（含 16 支源码覆写）、同步刷新 `tools/installer/Program.cs` 中锁定的工具（`shader_compiler.exe` / `pe_relinker.exe` 等）SHA-256，并在公告中说明 `0.1.0 → 0.1.1` 的 R2-09 Step 3 增量升级与本分支修复的 P0 `#33` / `#30` / `#32②`。

---

## 2026-12-28 BUG #34 T0 热修旁路登记：长跑 VRAM 堆碎片（`CookedTex Placed16M` ~45% / `RtasSlab16M` ~62%）

- **来源证据**：`<local-assets>`（`session_20261228_164236`，RX 9070 16 GiB 原生 1440p TAA2 100% 连续游玩 46.5 分钟，`mark_001` `mem_ledger.txt`）。
- **已由 T0 热修立即闭环的故障链（`9e12083`，并入 `0.1.1`）**：
  - `mem_pressure.rs` 为 `High` 及其退出滞回补齐与 `Moderate` 同口径的保守显存绝对余量门控（`min(dxgi_free, phys_free) < 1.5 GiB` / 滞回 `< 1.75 GiB`）+ `is_sys_ram_tight()`，杜绝 16 GiB 卡在 82%（余量 ~2.5 GiB）直接跳过 `Moderate` 跳入 `High` 或因堆碎片卡在 79% 长达 12–19 秒；
  - `PsoLru` 缩容（`mem_pressure.rs`）、后台 PSO worker 暂停（`pipeline.rs`）与侧车主机预解码缓存清空（`dxr_geom_sidecar.rs`）在 `High` 分支全部补齐 `is_sys_ram_tight()` 门控，防止主机空闲 8–11 GiB 时被 VRAM 压力误杀；
  - Mip 流送保留期改为 `High` 阶梯目标 `1,000 ms` + 每次轮询限速渐降（`-1,500 ms/poll`，`Critical` `-3,000 ms/poll`），消除单帧 `6,000 ms → 0` 雪崩驱逐。
- **中期留待治理的根因（堆碎片膨胀）**：
  1. **`CookedTex Placed16M` 45.1% 堆碎片**：长跑驾驶 34+ 分钟后实测 `alloc = 3,744 MiB` vs `live = 2,055.6 MiB`；当 RAGE 释放 ~1 GiB 逻辑纹理时，由于零散小纹理钉住多个 16 MiB 堆块，仅能整块归还极少 `16 MiB` 堆给 DXGI，导致 DXGI Local VRAM 长期滞留高位；
  2. **`RtasSlab16M` 62.5% 堆碎片**：长跑实测 `alloc = 1,072 MiB` vs `used = 402 MiB`，同样因混合生命周期 BLAS 钉住 16 MiB Slab 而无法整块回收。
  - **后续方向**：中期引入尺寸分桶 / 生命周期隔离（或后台低优先级置放重整 / 紧凑子分配器），使逻辑纹理与 BLAS 释放能真实归还 DXGI 本地显存预算。

---

## 2026-12-28 键鼠第 16 轮：伴侣菜单原生头像高亮 + 第 2 章双主角双向实机切镜闭环（分支 `feat/kbm-pc-redesign`，对齐 `master fe27986`，回滚 tag `pre-kbm-r16 = 0f7506e`，代码提交 `7e2d9cf`；已合入 `master` 待发 `0.1.1`；详证见 [`KBM_IMPL.md`](KBM_IMPL.md) §23）

1. **[已闭环并由 RX 9070 实机像素证实（关闭第 14 轮两项主遗留）]**：
   - **原生头像高亮（`_jasonHighlighted` / `_luciaHighlighted`）**：复用既有 RAGE9 `fwui` + Script DataBinding 基础设施动态绑定 `UiHudDataProvider._characterSwitchData`（`mode=ref, sw_off=0x20, sub_tid=0x112824c0, jason_off=0x5c, lucia_off=0x1c`），0 新增 EXE 补丁、0 新增桥标记、0 自绘叠层；第 1 章与第 2 章 RX 9070 实机截图全像素证实 4 态切换（杰森亮框 / 露西娅亮框 / 回滑双暗取消 / 地图 `M` 叠层打断复位）；
   - **第 2 章双主角真实跨人双向切镜（Jason ↔ Lucia）**：反汇编 `story000#r366` 根治松手 `41` 脉冲翻转清零高亮缺陷（改由绑定就绪时原生释放 `42` 触发 `0x30fb27` 切人与 `0x258150` 自动复位），并修复第 2 章出生持 3D 手机道具误判 `phone_open=true` 拦死左 Alt/瞄准射击/Esc 暂停的真实缺陷（`M.bin 0x3ec0..0x4560` 原生 `46/47/0x8f87bfd6` 上下文门控）；RX 9070 `r16_ch2_sarc0015_real_switch_v5` 实机跑通 Jason → Lucia（`201公寓`）→ Jason（公寓楼梯间）完整双向切镜与坐标跳转，且 `r16_city_center_phone_and_steady` 实证真实交互手机 `phone=1 ctx=1/1/1` 正常拦截左 Alt 并保留原生 `"Mod"` 瓷砖注入（`city_center` 30 s 稳态 `16.36 ms/f [61.13 fps], >50=0`）。
2. **[诚实未覆盖边界（继续保留）]**：
   - **场景 6 伴侣遇险紧急切人（`emergency_switch_703`）**：核查用户上传第 2 章存档包（`SARC0000..SARC0009` + `SARC0015` 共 10 槽，均处于任务后自由漫游或安全屋落地态）确认无交战中伴侣遇险点位；`detect_emergency_switch_703` 与 `SwitchConfirmTarget::Emergency703` 状态机及松手脉冲路径保持 `test_partner_menu_contexts_306_8_vs_314_and_scene6_emergency_switch` 单元测试覆盖，真实交战遇险场景留待含遇险瞬间的实景存档或可见桌面手测复核；
   - **第 15 轮特定任务点位、物理 Xbox 手柄与全 7 路线性能矩阵**：同前条按原样留待合入 `master` 发版前或原任务存档复测；本轮初跑 `r16_city_1209_highlight_verify` 退场后 1 ms 再次偶现既有非 KBM 竞态 `pc_bink.rs:297`（后续终态 4 趟 `v3/v4/v5`、`city_1209_final_verify`、`city_center_phone_and_steady` 均 `ExitCode=0`）。

---

## 2026-12-28 主窗口第 18 轮：`doomsday 0.1.1` 三通道正式发布（`b6336af`, `v0.1.1`, `seq=1084`, 公开 `main=544be6a` / `source=43e5b0d` / GPL tag `shader-compiler-afe7ad9`）诚实未证实项与遗留边界

1. **[本次正式合入关闭的 0.1.0 遗留项]**：
   - `fix/fg-crash-30-32`（BUG `#30` FSR3/4+FG 头发/边缘 `8×8` 暗灰块、BUG `#32②` `TAA2 75%+FG` 凝神荧光绿与接缝、`P0 #33` FG `PrepareV2` 空指针闪退）已正式随 `0.1.1` 发布并通过 RX 9070（`FSR4 4.0.2`）与 RTX 4060 Ti（`FSR3 3.1.6`）双卡实机验证；
   - 键鼠第 16 轮伴侣/切角色菜单原生头像高亮（`_jasonHighlighted`/`_luciaHighlighted`）、第 2 章双主角双向切镜与手持 3D 手机道具误拦修复已随 `0.1.1` 发布；
   - BUG `#34` 长跑 1440p 显存压力 `HIGH` 误触发掉帧 T0 热修（`9e12083`）与 `R2-09` PC Native v2 `.ttpf`（`fe27986`）已随 `0.1.1` 发布（`0.1.0` 老用户升级自动跳过 Steps 2/4/5）。
2. **[诚实保留的已知边界与排期项]**：
   - **1% low 倍率与全 7 路线矩阵**：RX 9070 1440p 1:1 `city_1209` 闲置稳态达 **`15.57 ms / 64.22 fps`**（`1% low 24.33 ms [1.563×]`, **`>33.3 ms = 0`**），较 `fe27986` `1% low` 改善 `-0.79 ms`，但倍率仍高于 `AGENTS.md §4` `≤1.25×` 终态目标线；本版小步快发门禁未重跑全 7 路线（`drive_real`/`veg_walk`/`coast_walk`/`suburb_walk` 等）矩阵；
   - **F9 完整复现反馈包排期**：现有 F9 保留 15 s 视频 + 当帧 PNG + 30 s 遥测；带存档快照与 15 s 原始输入记录/重放的 F9 升级排入 `0.1.3` / `0.1.4`；
   - **Clean S1 极少数非清单动态图形 PSO**：RX 9070 Clean S1 `03b_city_1209_idle` 全程 `fg_fresh_pso=0 / load_miss(fg)=0 / fg_disk_hit=0 / >33.3=0 / >50=0`，仅在后台记录 1 条已登记的 Xbox 离线清单外动态 gfx PSO `4e7f5e03...`（`rage_hash=0xe093a5357d25abb8`, `2 ms` 后台编译零卡顿）；`newgame`（`04`）与 RTX 4060 Ti（`01`/`02`）均 `cold_compile=0`；
   - **长跑显存堆碎片与硬件/任务点位**：`CookedTex Placed16M`（~45%）/`RtasSlab16M`（~62%）长跑堆碎片中期治理、8 GB 显存低于 12 GB 最低配置、其它 NVIDIA SKU、第 15 轮任务中期点位（#23/#24/#27/#29/#32F）与场景 6 遇险切人（`703`）及既有偶发 `pc_bink.rs:297` 退出竞态均保持登记跟进。

---

## 2026-12-28 主窗口第 19 轮：`doomsday 0.1.2` 三通道正式发布（`050a5d0`, `v0.1.2`, `seq=1091`, 公开 `main=4c84046` / `source=efaefb8` / 复用 GPL tag `shader-compiler-afe7ad9`）诚实未证实项与遗留边界

1. **[本次正式合入关闭项]**：
   - **启动器完整英文界面与即时语言切换**（`feat/launcher-i18n`, `7ed4ed8`）：单 EXE 内置 534 条双语键值，默认跟随系统 UI 语言（非中文系统自动英文），顶栏 `EN`/`ZH` 即时切换 + 配置页语言下拉持久化至 `launcher_prefs.txt`（亦支持 `--lang`/`GTA6_LAUNCHER_LANG`），`adapter_probe` 特性文案 C# 侧英文化；
   - **非简体中文 Windows 游戏内文字方块（tofu）热修**（`fix/ingame-font-latin`, `3260067`）：`pc_i18n.rs` Scaleform 字库安全门禁在 `efigs`/日/韩/繁中等字库下为游戏内所有 PC 注入设置页（Display / Graphics / Controls / Mods）强制输出 100% 纯 ASCII 英文，Keybind HUD 与编译窗口标题同步双语化并加入 `Segoe UI` + `GetGlyphIndicesW` 字形实测与自动回退英文兜底；真实 `en-US` 与默认 `zh-CN` 实机截图均验证 0 方块、0 回归。
2. **[诚实未证实项与遗留边界]**：
   - **第三方中文 Mod 元数据在英文模式下可能缺字**：若玩家在英文 Windows（`gfxfontlib_efigs`，0 个汉字字形）下安装自带中文名称/描述的第三方 Mod，其外部元数据中的中文字符在原版 `efigs` 字库下仍可能显示缺字（所有内置设置页、Mod 管理页固定标签与 Keybind HUD 均已 100% 纯 ASCII 英文化、0 方块）；
   - **中文 Win11 下打包启动器英文截图的口径说明**：中文 Windows 11 的 `Set-Culture en-US` 仅修改区域格式（`GetUserDefaultLocaleName`，RAGE 游戏用）而不修改 Windows 显示语言包（`CultureInfo.CurrentUICulture`，WPF 启动器默认语言用），因此本机打包版 `doomsday启动器.exe` 英文实截通过 `--lang en` 采集；无 `--lang` 时 `CurrentUICulture=en-US/ja-JP` 默认切英文的逻辑由 `LauncherRegressionTests::i18n_sta_default_en_us_os` / `i18n_sta_default_ja_jp_os_falls_back_en`（私仓 303/303、公开仓 267/267）验证；尚未在原生英文显示语言包 Windows 实机双点启动器复验；
   - **`city_1209` 宿主机桌面环境 `>33.3 ms` 偶发抖动与 `1% low` 倍率**：本轮测试期间宿主机运行 `ToDesk`/`wemeetapp`，`0.1.2` `city_1209` 测得 `15.72 ms / 63.60 fps`（`1% low 25.54 ms`, `>33.3=3`），同会话背靠背未改动 `0.1.1` 对照 `15.69 ms / 63.72 fps`（`1% low 28.54 ms`, `>33.3=2, max 41.03 ms`），证实 0 回归，但 `1% low` 倍率仍未达 `AGENTS.md §4` `≤1.25×` 终态线，且小步快发版未重跑 NVIDIA 4060 Ti 与全 7 路线矩阵（`0.1.2` 零着色器/EXE/渲染改动）；
   - **既有排期与跟踪项沿用**：F9 存档快照 + 15 s 输入复现（`0.1.3`/`0.1.4`）、长跑显存堆碎片（`Placed16M`/`RtasSlab16M`）、8 GB 显存低于 12 GB 最低配置、Clean S1 1 条非清单后台动态 gfx PSO（`0xe093a5357d25abb8`）、其它 N 卡 SKU、第 15 轮任务中期点位及偶发 `pc_bink.rs:297` 退出竞态均保持登记跟进。

---

## 2026-12-29 车漆/遮阳伞光追反射排查收口 + GI3 水面反射与双释放原生修复（仅本地提交，基线 `a18fe04`，回滚 tag `pre-carpaint-gi3water-fix`，**未发版、未推 GitHub**；复现条件详见 [`CARPAINT_WINDSHIELD_REPRO_20261229.md`](CARPAINT_WINDSHIELD_REPRO_20261229.md)）

1. **[已原生修复并验证的 4 项车漆/DXR/停机实锤缺陷（A1–A4）]**：
   - **A1（原生后端，`runtime/native/src/dxr.rs`）**：`gta6_native_cl_build_rtas` 在动态 BLAS `PERFORM_UPDATE`（`Flags & 0x20 != 0`）分支同步刷新 `t243` `BlasGeomMeta`（含 `blas_meta_block_matches` 零分配不变快路径、16 帧宽限回收 `retire_blas_meta_block`、`dyn_upd_meta=(upd=... same=...)` 汇总计数及单测）。RX 9070 实机证实现场 **`33.0%–45.1%`** 的动态更新实际变更了 VB/IB/描述符地址（`gi3_water_after`: `upd=61,493 / same=124,916`；`carpaint_newview_after`: `upd=41,937 / same=51,057`；`gi3_mirror_spot`: `upd=10,278 / same=35,700`）。
   - **A2（原生后端，`runtime/native/src/dxr.rs`）**：提取共享 `compact_geom_ib_and_stride(cg, b0)` 同步修复 `write_blas_geom_meta_from_compact` 与 `compute_static_blas_key_from_compact` 中 `b0 & 4` 绕序翻转漏加 `swap_delta = *(cg + 0x04)` 及 bit-15 `0x8000` 污染 `stride` 缺陷，附单测；同时删除临时诊断开关 `GTA6_DIAG_DXR_BOX` / `GTA6_DIAG_FORCE_CULL_DISABLE`。
   - **A3（离线着色器编译器，`tools/shader_compiler/gfx10_dxil/src/{structure.rs, emit/lower.rs, emit/wave32_audit.rs}`）**：新增 `Atom::Helper`（跟踪 `entry_exec` / `no_helpers` / `saw_wqm`），修复 WQM 后 `s_andn2(a, entry_exec)` / `s_andn1(entry_exec, c)` 被常量折为 `0` 的问题，使像素着色器正确发射 SM 6.6 `dx.op.isHelperLane.i1`（opcode `221`），附单测（`structure::tests` 13/13、`wave32_equiv_tests` 6/6）。双波全量重编 `25,905 / 25,905`（`TranslateErr=0, ValidateErr=0`），共 **`1,123` 支 PS**（含 `VEH_FLAKES_ON` `0062cd15e7be88bd41d59ea0cccdd2a9`）恢复发射 `isHelperLane.i1`；双波重烘 `shaders.rpf` / `shaders.w32.rpf`（保留 16 支源码覆写，`verify-shaders` 0 错）并更新 `assets/pc_rpf9_signatures.tsv`（`913` 项）。
   - **A4（平台服务/原生后端，`runtime/native/src/image.rs`, `runtime/platform/src/{pc_platform.rs, pc_bink.rs}`）**：区分进程停机提交冻结（`status == 2`）与真正上传失败（`status == 0`），彻底闭环 0.1.1/0.1.2 多次留档的 `pc_bink.rs:297` 退出竞态 panic（运行期真错保持 `assert_eq!(status, 1)`）。本轮 WARP 75 s + 全部 7 趟 RX 9070 退出均 `ExitCode=0`、0 次 `pc_bink` panic。
2. **[已原生修复并验证的同批次 GI3 水面反射、双释放与 4K 越界缺陷（B1–B3）及室内镜面抽查（B4）]**：
   - **B1 + B3（EXE 改写 + 离线着色器，`tools/pe_relinker/src/gi3_fullres_sr_patches.rs`, `tools/shader_compiler/src/main.rs`）**：静态确认 `0x004d6570` 在 Layer 2 分流前已绑定全分辨率水体瓦片表 `[0x0876e690]` 且描述符槽与下游 `water_combined_reflections` 契约一致；新增构建期桩 `WaterTemporalResolveFullRes`（`0x004d_75e5`）在 `!is_sr_half_res()` 时将 Layer 2 原生分流至 RAGE 自带 1:1 `eax=0x0f`（`CS_TemporalResolve1_Water`, `cdbeec94`，已具 LDS 12×12 且已在 `pso_heavy_keys.rs` 随包热集），`gi=0..2` 位级不变且不动全局 `0x06b4df58`；同步将 `cdbeec94` 加入 `BUILTIN_FOLD_1D_X4_KEYS`（38→39 项）配对 `0x004d_78cf` Mode A 双槽折叠，一并原生兜底 `OPEN_ISSUES.md` L314/L588 记录的 4K `gi=3` 水面 `>65,535` 越界。RX 9070 `lanto_shore` 修前（`gi3_water_before/captures/out_f24408_t25.0s.png` 整片水面反射缺失/糊块）→ 修后（`gi3_water_after/captures/out_f23714_t25.3s.png` 清晰锐利 1:1 全分辨率栈桥/天空/云/船/人物倒影）目检闭环。
   - **B2（EXE 改写，`tools/pe_relinker/src/gi3_fullres_sr_patches.rs`）**：新增构建期桩 `SrDestroyAliasGuard`（`0x0358_d4a6`）拦截 `0x0358_D170` 销毁时 `gi=3` 共享槽（`0x0876e660==0x0876e6a0` / `0x0876e640==0x0876e680`）重复释放；RX 9070 `gi3_destroy_clean_4x` 连续 4 次 `gi=3↔2` `RequestDeviceReset -> ApplyPendingSettings (0x022429d0)` 全部 `synced cleanly, ExitCode=0`。
   - **B4（室内镜面抽查，`gi3_mirror_spot`）**：`bathroom_mirror` 在 `gi=3` 下实拍 `out_f24771_t22.8s.png`，左侧入画镜面反射墙面/挂钩/绿瓷砖清晰干净、**未复现发粉/发蓝**（诚实注明仅左侧约 1/3 镜面入画，后续可补正对全镜特写），暂不修改 `ULTRA_ROW + 0xF0`。
3. **[全套本地门禁通过与诚实留档边界]**：
   - **门禁**：Wave32 WARP 75 s Debug+GBV `ExitCode=0 / D3D12_DEBUG_SUMMARY total=0 / srv=0 uav=0`；清空本机热键后干净 Step 8 `--prewarm-pso --fresh --wave 64 --threads 12` `33.1 s, 96,505/96,505, PASS_FAST 60/60, rc=0`；干净首局 `city_center_steady_sx` 与后续全部 6 趟 RX 9070 均 `fg_fresh_pso=0 / fg_disk_hit=0 / load_miss(fg)=0 / cold_compile=0 / >50ms PSO 卡顿=0`；`bridge_guard --report` 桥特征标记严格维持 **`5`**（`DepthUavBlitter: 5`, `+0` 新增）；`city_center_sx_30s`（2560×1440 1:1 默认 Series X 30 s 稳态）测得 **`17.17 ms/f (58.24 fps, 1% low 26.45 ms [1.540×], max 34.45 ms, >33.3=1, 搬运全 0)`**；`city_center_gi3_30s`（`gi=3`）受宿主机 DXGI 预算 4 次 `15.4 → 11.5 GiB` 波动影响录得 `27.80 ms/f (35.98 fps, GPU busy 21.69 ms/f, 搬运全 0)`。
   - **玩家实录遮阳伞扇区穿透闪烁（诚实留档待玩家与跨卡复测）**：本机 RX 9070 在 NEW VIEW HOTEL 2 号车位（预设 `@raw:vb_newview_car:1974.4:655.1:3.0:135.0:-32.0:1:11_00:58:135.0`）执行 `vb_repro_11/14/15/16/17`（含 Ultra 8 项与 `FG4 x2` 插帧捕获）及修后 `carpaint_newview_after` 均未复现扇区穿透闪烁；且离线证实伞布 `g2_2212130` 为严格共面双层三角（`754 nz>0 + 754 nz<0, dz=0.000000`），A/B 证实强加 `CULL_DISABLE` 会恶化共面 Z-fighting（`max_diff 118 → 160`）故严禁合入。完整复现步骤与单行预设见 [`CARPAINT_WINDSHIELD_REPRO_20261229.md`](CARPAINT_WINDSHIELD_REPRO_20261229.md)，待发版后由回报玩家与远端 RDNA2 / RTX 4060 Ti 复核。
   - **待分配远端真卡复验清单**：远端 RTX 4060 Ti (`nvgpu`, Wave32) 与 RDNA2 的 `lanto_shore` `gi=3` 水面修前/修后对照、`city_1209` / `city_center` 30 s 稳态及 4K `gi=3` 满屏水体压测（详见 `CARPAINT_WINDSHIELD_REPRO_20261229.md` §4）。

---

## 2026-12-29 着色器源码化第 3 步第 4 批真卡全量验收闭环（分支 `arch/shader-source`，对齐 `master 0.1.2 a18fe04`，回滚 tag `pre-shadersrc-step3b4 = 3ada0e9` / `pre-shadersrc-step3b4-hw`）诚实回撤与遗留边界

1. **[本次真卡验收闭环（3 支通过并合入活跃清单 → 19 / 25,905，Verify 19 / 19）]**：
   - `40a9a6b296e1`（`CS_MatMulAlignedOperation`，15/15 逐比特 `0 ULP`）、`0f42d8e0b8e9`（`CS_ScreenProbes_Inject` `fix4`，20/20 PASS）、`3d3cf5bfbddc`（`CS_TransmissionVolumetricsTemporal_Tiled` `fix4`，20/20 逐比特 `0 ULP`）已全部通过严苛阈值 `shader_verify`（RX 9070 + RDNA2 双波 + WARP+D3D12Debug）、Wave32 WARP 75 s Debug+GBV（`total=0, srv=0, uav=0`）、三卡 Clean Step 8（RDNA2/RX 9070 `96,505/96,505` + RTX 4060 Ti `96,506/96,506`, `PASS_FAST 60/60`）以及 RX 9070 / RTX 4060 Ti 1440p 1:1 干净首局与背靠背 A/B 验收（详证见 [`SHADER_SOURCE_REWRITE_PLAN.md`](SHADER_SOURCE_REWRITE_PLAN.md) §12.5）。
2. **[本次在严苛门禁下诚实回撤（`enabled = false`，HLSL 保留待第 5 批处理）的 4 支候选与实证根因]**：
   - **`b5c2446f9cb3`（`scattering_transmittance_system:CS_Gather_Classified_0`）**：`DIAG_ORA_VS_ORA`（`build/step3b4_verify/diag/b5c2_ora_vs_ora/`）实证 **Oracle 自身对拍即不通过严苛门禁**（RX 9070 `uav2/uav3 max_ulp=34/51, 0-ULP=98.278% < 99.5%`；WARP `max_ulp=68`），系相邻 8×4 TG 在等深度 3×3 块上无同步竞争写同一输出所致；需第 5 批先扩展 `shader_verify` 明确非确定性写竞态掩码或引入确定性归约后再复验；
   - **`24126c14dc76`（`water_shading:CS_TransmissionVolumetrics_Tiled`）**：4 张 2D 输出 UAV（`uav0,3,4,5`）在 16/16 HW 全部通过（`0–1 ULP`，RX 9070 提速 `-23%..-66%` / RDNA2 `-19%..-42%`），但 `DIAG_ORA_VS_ORA`（`build/step3b4_verify/b1f/2412_ora_vs_ora/`）证实 **Oracle 自身在 3D froxel `uav1`/`uav2` 即失败**（`drive_w2 ulp=1761, UNORM10 PSNR=29.83 dB < 60 dB, black=2496`；`lanto_shore (51,84,1..) ulp=1443, EV+4 PSNR=35.75 dB < 48 dB, black=384`）。反汇编锁定 Rockstar 原版 `2412_ora_w64.ll:253-270` 将 `@lds[0]=0; @lds[1]=-1;` 放在 `if (gidx == 0 && lane_alive)` 内，导致所有左上角像素 `(0,0)` 为陆地/天空的边缘水体瓦片读取**未初始化 LDS 垃圾值**（8/8 失败瓦片均实证 `gidx0_alive == False`）。本批拒绝放宽门禁，已诚实回撤；因 `2412` 是 N 卡 Top 热点（`2.665 ms`），建议第 5 批单立专题修复该原版未初始化 LDS 缺陷并采用双帧/确定性参考验证后上线；
   - **`489fa6032f23`（`CS_ProjDecalResolve_Scalarized`）与 `40b353b4a749`（`CS_ProjDecalResolve_Vectorized`）**：在全部 10 个活体 3D 场景（含 `weather=52` 雨景、`drive_real`、`city_1209`、`lanto_shore` 及 `GTA6_IGNORE_SETTINGS_JSON=1`）均仅录得空转 `0` 瓦片派发（`ei_args=(0,1,1,0,0,4,1,0)`, `changed_uavs=0`）；拒绝空转假通过，已诚实回撤，待录制含活跃投影贴花（如轮胎胎痕/弹孔/积水投影贴花）的实景存档后再行活体验证。
3. **[诚实未覆盖/环境边界与第 5 批顺延候选]**：
   - **RX 9070 `ora_drive_real_prof_pure` 宿主机瞬态内存干扰**：同日背靠背对照中 `ora_drive_real_prof_pure` 因宿主机后台内存波动触发 `p:CRITICAL / cap_eff=1024 / evicts=6223` 致帧时异常至 `46.82 ms`（`cand_drive_real_prof_pure` 正常 `19.28 ms, >33.3=0`），故本报告不采信该次异常 Oracle 降幅，改以 `city_center`/`city_1209` 健康背靠背、独立微基准与 RTX 4060 Ti 健康背靠背为准；
   - **`40a9` 在 `nvgpu` 30 s 窗口未触发**：`40a9` 在 RX 9070 `drive_real`（`14..44 s`）活跃触发 `8.45/f (0.051 ms/f)` 且独立双卡双波微基准净提速 `-17.6%..-74.7%`；RTX 4060 Ti `drive_real`（`6..36 s` @ ~22 fps 行驶距离较短）未驶入触发点，留待更长行驶窗口复测；
   - **Oracle 基础包版本差异说明**：本工作树基于 `a18fe04 (0.1.2)`，本地复烘复用共享只读 `<workspace>`（已于 2026-12-29 05:01 随主仓 `249288f` 刷新），`--disable-source-keys` 全关 19 支已与该基线 100% 逐字节对拍（`F6C9E356...C01F` / `5C648228...5B46`）；远端 `nvgpu` 基于严格 `0.1.2` `shaders.w32.dxil.pak` 实证 `Oracle E8A02364...33F1` vs `Src19 C13B1822...A494`；合入 `master` 发版 `0.1.3` 时须用目标发布分支的 `dxil.pak` 统一重烘生产双波 RPF 与签名；
   - **`AGENTS.md §4` 1% low 终态线与既有退场竞态**：RX 9070 `city_center` 洁净首局达 `15.57 ms (64.23 fps), >33.3=0`，但 `1% low = 24.24 ms (1.557×)` 仍高于 `≤1.25×` 终态目标线；`cand_drive_real_prof_pure` 在 `PROF_AUTO_EXIT` 写完报告后复现 1 次既有非着色器 `pc_bink.rs:297` 退出竞态；
   - **顺延至第 5 批的候选清单**：① `24126c14dc76`（确定性验证路径解锁 N 卡 `2.665 ms` 大头）；② `b5c2446f9cb3`（跨 TG 竞态容错验证）；③ `489f`/`40b3`（补录活跃投影贴花存档）；④ `b690dcdb564a`/`ee48bcb1aac8`（4 处全局 UAV 原子追加）、`c143868fdbb1`/`5e9fcef8720e`/`f2dd09fc9ee8`（20k–55k 行巨型 CS）与 `BatchCull` 族；既有排除（`e006`/`6086`/`TL_PS_*`/`919f`）与第 1 批回撤（`7238`/`a3ab`）保持不变。

---

## 2026-12-29 主窗口第 20 轮：合入着色器源码化第 4 批（`1c34112 → c571f96`）与流送优化（`a9a6cb7 → 6ae5b8d`）及本机手测部署（回滚 tag `pre-0.1.3-merge = 249288f`，**仅本地提交，不升版、不打 `v0.1.3`、不推 GitHub、不发版**）

1. **[合入与收口闭环项]**：
   - 完整保留 `master 249288f` 的 `tools/shader_compiler/`（0 字节变动，`Atom::Helper` + 39 项 `BUILTIN_FOLD_1D_X4_KEYS` + `#30` 修复全部保留），联合双波重编 `19` 支活跃洁净室源码覆写并重烘 `assets/shaders.rpf` / `assets/shaders.w32.rpf`（`override_hits=19`，`verify-shaders` 0 错，`--disable-source-keys` 全关 19 支与 `249288f` 纯 Oracle 100% 逐字节一致：`w64 F6C9E356...C01F` / `w32 5C648228...5B46`），刷新 `assets/pc_rpf9_signatures.tsv`（`shaders.rpf=803e7c8a...`, `shaders.w32.rpf=3775a78b...`，WARP/RX 9070 启动 `NativeRpf9Verify` 通过）；
   - 在本轮 RX 9070 剖析门禁中额外捕获并修复 `runtime/native/src/dxr.rs` `refresh_blas_geom_meta_on_update` 读 Write-Combined `GPU_UPLOAD` 显存导致的 `1.133 CPU-ms/f` 开销：改用缓存 RAM 128-bit 指纹（`BlasMetaEntry`），实测降为 **`0.002 CPU-ms/f`（-99.82%）** 且无需获取 `BLAS_GEOM_META_ARENA` 锁；
   - 全套本地门禁通过：6 核心 crate + `gfx10_dxil`（排除既有 29 项上游 `valu_tests/wave64_tests`）共 `646` 项单测全绿、`burndown.py` `Active 19 / 25,905 (Verify 19/19)`、`bridge_guard.py --report --check-inventory` EXIT 0（`4B 413 / 5B 1508`，桥标记严格保持 `5`，`R2` 剩余 `1` [未夹带 `G-02`]）、Wave32 WARP 75 s Debug+GBV `total=0 / srv=0 uav=0`、RX 9070 Clean Step 8 `96,505/96,505 (PASS_FAST 60/60)`、全部 RX 9070 跑测 `fg_fresh_pso=0 / fg_disk_hit=0 / load_miss(fg)=0 / cold_compile=0 / exact_mag=0`、真实市中心 30 s 站立 `15.85 ms/f (63.07 fps, >33.3=1, >50=0)` / 移动无剖析 `17.97 ms/f (55.64 fps, >33.3=0, >50=0)` / 移动开剖析 `17.66 ms/f (GPU Busy 15.688 ms/f, 搬运全 0)`、`boat_drive` 30 s 无剖析 `18.01 ms/f (55.53 fps, >33.3=1, >50=0)`、`newgame`（`"是为了我妈才偷的。"`）与 `gi=3` 水面/市中心对照全部目检清晰。
2. **[诚实未证实项与待手测/远端项]**：
   - **`dxr.rs` WC 读热修后的 WARP 75 s 未重复重跑**：`01_warp_w32_75s`（`total=0`）跑于 `dxr.rs` 128-bit 指纹优化前；优化后已通过 `gta6_native` `161/161` 单测（含 `blas_meta_content_hash_detects_vb_and_xf_changes`）、`bridge_guard --check-inventory` EXIT 0 及 4 趟 RX 9070 实机验证（`ExitCode=0`, `DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`, `dyn_upd` 总计 `>59 万` 次正常刷新/跳过）；
   - **宿主机桌面争用与 `AGENTS.md §4` 1% low 终态线**：本次 RX 9070 跑测期间宿主机运行 `ToDesk`/`wemeetapp`，期间仍偶发 DXGI 本地预算自 `15.4 GiB` 瞬时跌至 `11.2–11.4 GiB`（触发 `MODERATE`），且 1440p 1:1 移动/开船场景 `1% low / avg`（`1.55×–1.64×`）仍高于 `≤1.25×` 终态目标线；
   - **跨卡与玩家手测项**：本轮为本地合并部署手测版，尚未在远端 RTX 4060 Ti (`nvgpu`, Wave32) 与 RDNA2 跑联合重烘后的全量回归，亦未升级版本号/发版/更新公开仓；待用户完成本机手测（车漆/遮阳伞反射、`gi=3` 水面、城市流送、开船、树林）后再决定 `0.1.3` 发版节奏。

---

## 2026-12-29 着色器源码化第 3 步第 5 批：无序原子比对器与 5 支 L1 热点闭环（分支 `arch/shader-source`，对齐 `master @ 694d19d`，回滚 tag `pre-shadersrc-step3b5 = 1c34112`，活跃 `24 / 25,905`，Verify `24 / 24`）诚实顺延与遗留边界

1. **[本批闭环关闭项（任务 A 工具 + 5 支新活跃源码着色器）]**：
   - **任务 A 无序原子比对器（`ad7b124` + `af830f7`）**：在 `tools/shader_verify` 中新增显式 `--uav-unordered` 4 种洁净室比对模式（`SortedMultiset` / `CounterBounded` / `BucketedMultiset` / `GroupPrefixAlloc`），仅作用于显式声明的 UAV、严苛阈值零放宽，`12/12` 单测全绿，并同步 `shader_src_compiler` `KNOWN_PC_CONTRACTS 142 → 143`（`cdbeec94723f`）；
   - **5 支新活跃 L1 热点（累计 `24 / 25,905`，`Verify 24 / 24`）**：`919fa8da66a6`（`CS_GenerateShaderBinOffsets`，正式从第 4 批排除清单移出并用 `GroupPrefixAlloc` 严苛解锁）、`2b53ca687fa9`（`CS_TemporalResolve2_Opaque_FrameStatistics`，`CounterBounded` + 去 `[WaveSize(64)]`，RTX 4060 Ti `city_1209 -43.5%` / RDNA2 w32 `-53%..-54%` / RX 9070 w32 `-36.5%..-46.2%`）、`85bcfd271191`（`CS_2GBufFixupAndClearTemp`）、`3c3bda65d900`（`CS_ReconstructSurfaces`）、`4ccc7f86b920`（`DepthOfField:CS_MainBlur`，DXIL `-37.5%` / Core `-39.9%`），68/68 双卡双波 `shader_verify` 全过、Wave32 WARP 75 s Debug+GBV `total=0`、三卡 Clean Step 8 `PASS_FAST 60/60`、RX 9070 与 RTX 4060 Ti 1440p 1:1 干净首局与背靠背 `[3C]/[3G]` 全部通过（详证见 [`SHADER_SOURCE_REWRITE_PLAN.md`](SHADER_SOURCE_REWRITE_PLAN.md) §13）。
2. **[本批实证阻塞并诚实顺延至第 6 批的候选清单]**：
   - **`b690dcdb564a` / `ee48bcb1aac8`（`CS_GenerateShadowMasks_Checkerboard_{NoHair,HairOnly}`）**：Task A `CounterBounded` 已实证可在 `uav1`/`uav2` 上正常通过无序比对，但存在两项明确工具缺口待第 6 批补齐：① `diag_shader_capture` 尚未支持选择性抓取 pool0 bindless 阴影贴图图集，致 `live_oracle_sanity` 仅测到 `56` 活跃瓦片（活体 `2,193`）；② `uav5[tile_xy]` 存储跨 TG 非确定性 `InterlockedAdd(uav0[0], 1)` 分配出的间接瓦片 ID 并被 `uav3`/`uav4` 索引，致 `DIAG_ORA_VS_ORA` 自拍即因 `75/75/17` 个互换瓦片 ID 失败，需在第 6 批新增“跨 UAV 间接索引置换等价比对器”；
   - **`de588635f852`（`CS_AllocBatchCSCullOutput`）**：按线程变长 bump 分配器向固定 `uav[tid]` 写基址，N 卡仅 `0.019 ms` 且 `0%` Wave32 膨胀，投入产出比低，延后处理；
   - **`shadowSmartBlit:PS_copyDepth`**：`tools/shader_verify/src/replay.rs:1468` 当前校验要求 `!snap.rtvs.is_empty()`，尚不支持 `0 RTV + DSV-only` 像素着色器回放，需扩展 `shader_verify` 后再迁入；
   - **第 4 批顺延项继续保持登记**：`24126c14dc76`（N 卡 `2.665 ms` 大头，需在确定性参考验证下修复 Rockstar 原版 `2412_ora_w64.ll:253-270` 未初始化 LDS 缺陷）、`b5c2446f9cb3`（跨 TG 写竞态）、`489f`/`40b3`（待补录含活跃投影贴花瓦片的实景存档）、巨型 CS（`c143868fdbb1`/`5e9fcef8720e`/`f2dd09fc9ee8`）与 `BatchCull` 族。
3. **[环境与终态目标线诚实留档]**：
   - **RX 9070 首跑 `cand_city1209_prof` 宿主磁盘 I/O 争用**：首跑受宿主机 D 盘瞬时争用（`bg_io read=11,203 ms`, `GPU Idle 39%`）影响致降频至 `31.96 ms`，已按纪律复跑洁净趟 `cand_city1209_prof_clean`（`17.71 ms / 56.46 fps`, `GPU Busy 16.027 ms [-0.211 ms vs Oracle]`, `B5-5 -7.1%`, `All-24 -13.3%`）；
   - **远端 `nvgpu` `drive_real` `06_ab_src24_drive_real_prof` 初始流送单帧尖峰**：`PROF_START=6..36 s` 窗内捕获 1 帧初始流送加载尖峰（`wf=#95 t_anc=14.17 s, 4,790 ms`, `pso=0/0.00 ms`），该趟 `[3C]/[3G]` 逐着色器仍实证 B5-5 `-9.0%`、All-24 `-8.2%`；无剖析洁净 `city_1209` 首局 Src24 `42.07 ms` 快于 Oracle `42.73 ms`（`-0.66 ms`）；
   - **`AGENTS.md §4` 终态性能目标线**：本轮 RX 9070 1440p 1:1 `city_1209` 洁净无剖析已达 `16.35 ms/f (61.15 fps) ≤ 16.67 ms`，但 `city_center`（`17.24 ms`）、`drive_real`（`19.25 ms`）及全路线 `1% low / avg`（`1.65×–1.73× > 1.25×`）仍未全面达标，继续由后续批次与主线优化推进。
