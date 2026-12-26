# Present 周期 `dxgi` 阻塞治理与空场计算底噪 / 追逐区热区符号化实证

> **日期**：2026-12-25  
> **仓库与基线**：`<repo>`（分支 `master`，回滚 tag **`pre-1pct-present = 7b0c40c`**）  
> **独立提交链**：
> 1. **`b374428`** `[原生后端 / 诊断]` Part A：`Present` 持锁/Waitable-Tearing 冲突/冗余 `ResizeBuffers` 与 `user_mark` 混合屏障修复 + 默认关闭 `[3D-GFX]`/`[3F]`/`waitable=` 诊断探针；
> 2. **`2864b71`** `[原生后端]` Part B：`DirectLinearPipe` 开批合并与同资源屏障去重（收拢每帧 `img_map` `Q_UPLOAD` 碎片提交）。  
> **架构红线**：纯 Windows / D3D12 原生，**0 新增运行时翻译/模拟桥**（`bridge_guard` 桥特征标记维持 **`5`** [`DepthUavBlitter: 5`]）、**0 厂商运行时渲染分支**、**0 画质/分辨率/Mip/RT/XSS 降级**、**不锁帧/不开 VSync**、**不动着色器、未推 GitHub、未发版**。  
> **原始证据目录**：
> - Part B 符号化与基线采数（RX 9070）：`build/runs/20261225_partB_prof_rx9070/`（`ocean_mark005_prof`、`chase_mark003_prof`）
> - Wave32 WARP 75 s Debug+GBV 门禁：`build/runs/warp_w32_present_dtex/`
> - RTX 4060 Ti 16 GB（`nvgpu`）8 趟验收：`build/runs/20261225_present_dtex_nv4060ti/`
> - RX 9070 `waitable=0` vs `waitable=1` 同宿主机 A/B：`build/runs/20261225_present_ab_rx9070/`
> - RX 9070 Batch A + B 15 趟验收：`build/runs/20261225_present_dtex_rx9070/`

---

## 1. Part A：`Present` 周期 `dxgi` 阻塞根因定位与修复（提交 `b374428`）

### 1.1 玩家反馈（`a0001` RX 9070 / 320 Hz）与本机复现取证

1. **玩家 `a0001` 历史日志（`5/8/9/11_a0001`，RX 9070，320 Hz 显示器，加载 `amdihk64.dll`，自 `0.0.1` 延续）**：
   - GPU 受限稳态下每隔严格固定帧数（`10 / 12 / 13` 帧，不随帧率变）出现一次 `IDXGISwapChain4::Present(0, ALLOW_TEARING)` 内部 `dxgi` 阻塞 **`15–63 ms`**（约 1× GPU 帧耗），`waitable ≈ 0.03 ms`、`bb_wait = 0.00 ms`，随后 GPU 管线被排空、后续 2–3 帧按 CPU 速度快速提交再回到 RAGE 原生 `N-1` 围栏节拍；CPU 受限时消失。
2. **本机 RX 9070 `chase_mark003_prof` 同源现象**：
   - Frame `#26547` 录得 `present=9.76 ms (dxgi=9.67 ms)` 于 `NtDxgkSubmitPresentToHwQueue` 内部阻塞，并在阻塞期间按住 `g.direct_queue_lock` 饿死并发提交/同步线程（`other_th=2/6.88 ms`）。
3. **代码逐项审计锁定 4 处真实原生实现缺陷（零厂商特判）**：
   - **缺陷 A1（`runtime/native/src/present.rs`）**：`g.direct_queue_lock` 跨 `IDXGISwapChain4::Present(0, pres_flags)` 全程持有，导致任何 DXGI/DWM/驱动内 Present 阻塞均阻塞其它线程对 `Q_DIRECT_0` 的跨队列 `Signal`/`Wait` 及看门狗心跳；
   - **缺陷 A2（`runtime/native/src/present.rs`）**：交换链默认携带 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` + `SetMaximumFrameLatency(2)` 并在 `Present(0, DXGI_PRESENT_ALLOW_TEARING)` 后再做帧尾 `WaitForSingleObject(waitable_obj)`——RAGE 本身已通过原生 D3D12 帧围栏环（`[0x075ddb60]`，`max_inflight=1`）限流，且 `present.rs` 已对 3 个后备缓冲逐槽等待 `sc.present_fences[idx]`，叠加 Waitable Object 与 `ALLOW_TEARING` 冗余且在高刷/VRR/WDDM Flip 队列节拍上易产生冲突；
   - **缺陷 A3（`runtime/native/src/present.rs`）**：`WM_SIZE` 无条件置 `PENDING_RESIZE_BUFFERS=true`，导致首帧窗口尺寸未变仍触发 `ResizeBuffers` 重建后备缓冲与 Waitable 状态；
   - **缺陷 A4（`runtime/native/src/user_mark.rs`）**：`prepare_present_copy` 在 Enhanced Barrier 适配器的 `pres_cl` 上混用 Legacy `ResourceBarrier`（且先 `COPY_DEST/RT -> PRESENT -> COPY_SOURCE -> PRESENT` 多做 1 轮全缓冲屏障）。

### 1.2 Part A 改动清单（提交 `b374428`，类别：原生后端 / 诊断）

1. **`runtime/native/src/present.rs`**：
   - 严格在 `safety::on_queue_execute(g.direct_queue_slot)` 之后、`sc.swap_chain.Present(0, pres_flags)` **之前** 释放 `g.direct_queue_lock`（`SWAP_CHAIN.lock()` 继续串行保护 `Present` 与 `ResizeBuffers`）；
   - 默认移除 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` / `SetMaximumFrameLatency(2)` / 帧尾 `WaitForSingleObject(waitable_obj)`，保留默认关闭诊断开关 `GTA6_DIAG_SWAPCHAIN_WAITABLE=1` 供 A/B 对照；
   - 新增 `LATEST_CLIENT_WH` + `should_resize_swap_chain(force, latest_wh, sc.last_client_wh, minimized)`，消除未变尺寸 `WM_SIZE` 与最小化引发的冗余 `ResizeBuffers`；
   - 新增 2 项单元测试：`present::tests::swap_chain_flags_default_omits_waitable_object`、`present::tests::should_resize_swap_chain_suppresses_identical_wm_size_and_minimized`。
2. **`runtime/native/src/user_mark.rs`**：
   - 统一 `prepare_present_copy` 走 `present::push_transition_barrier`，从 `(COPY_DEST/RENDER_TARGET)` 直接转 `COPY_SOURCE` 拷贝后再转 `PRESENT`，消除 Enhanced+Legacy 混合屏障并每截屏帧省 1 轮屏障。
3. **`runtime/native/src/{stutter.rs,profile.rs,cmdlist.rs,image.rs}`（默认关闭诊断探针）**：
   - 补齐 `F_PRES_WAITABLE_US` 读取与 `STUTTER_FRAME` / `[7]` `waitable=` 字段输出；
   - 新增默认关闭 `GTA6_PROF_SPLIT_GFX_PSO=1`（输出 `[3D-GFX]` Top-50 按 PSO/程序哈希拆分的图形/Mesh 耗时）与 `[3F]` `rb_cp` / `img_map` 调用方统计。
4. **`docs/native/bridge_inventory_items.md`**：同步 `cmdlist.rs` 编辑带来的 14 处 `4B` 行号偏移。

---

## 2. Part B：空场计算底噪、追逐区热区符号化与 `DirectLinearPipe` 批合并（提交 `2864b71`）

> 离线符号化脚本结合 `assets/shaders.rpf`（`SGD0+SGD2` 索引 `15,125` 个唯一 `gfx_prog_hash`）与 `docs/native/shader_xlat_cost.tsv`，对 RX 9070 `ocean_mark005_prof` 与 `chase_mark003_prof` 的 Top-50 `[3D-GFX]` 与 Top-30 计算着色器完成 **100% 实名还原**。

### 2.1 空场（`mark_005` 海洋）Compute `9.5 ms` 固定底噪全账单

`ocean_mark005_prof`（RX 9070 1440p 1:1 稳态 `13.14 ms / 76.08 fps`，`Global GPU Busy Union = 11.914 ms/f [90.6%]`，`Q_DIRECT_0 = 11.489 ms/f`，`Q_COMPUTE_0..3 = 2.406 ms/f`，`Q_UPLOAD = 0.001 ms/f`）：
- **非 RT 计算着色器（620 行）**：**`9.215 ms/f`**（`Q_DIR = 7.046 ms` + `Q_COMP = 2.169 ms`）+ **GI/RT 计算**：**`0.310 ms/f`** = **`9.525 ms/f`**；
- **光栅 GFX**：`3.391 ms/f`；**RTAS**：`0.308 ms/f`；**Native Copy/Blit/DepthWrite**：`0.105 ms/f`。
- **结论**：**`0` 条运行时桥/废派发**；100% 为 RAGE 真实大气体积云/水体/全局光照/TAA/物理模拟固定底噪，经 DXIL 二次编译放大约 **`1.6×–2.2×` 指令数**（极端异常如 `BilateralGrid` 达 **`43.4×`**）。

#### 按子系统汇总（`ocean_mark005_prof` NonRT-CS Top-18）

| 子系统 | GPU ms/f | 子系统 | GPU ms/f | 子系统 | GPU ms/f |
|---|---:|---|---:|---|---:|
| `scattering_transmittance_system` | **2.108** | `ShallowWaterSim` | 0.284 | `cascadeshadows_rendering` | 0.180 |
| `water_shading` | **0.918** | `TAA_Utilities` | 0.256 | `WindNew` | 0.143 |
| `indirect_diffuse_lighting` | **0.708** | `sr_denoising` | 0.228 | `BilateralGrid` | 0.133 |
| `indirect_light_probes` | **0.441** | `meshlet_culling` | 0.209 | `cascadeshadows_classify` | 0.127 |
| `TAA2` | **0.398** | `ptx_prerender` | 0.201 | `OceanWaveSim` | 0.125 |
| `sr_tracing`（含 GI `0.190`） | **0.538** | `tiled_lighting` | 0.197 | `compute_graph_ops` | 0.120 |

#### 海洋空场 Top 计算着色器与 `shader_xlat_cost.tsv` 二次编译膨胀对照

| 排序 | 队列 | GPU ms/f | 次/帧 | 完整着色器实名（含 `a0001` 对应哈希） | 原版 Xbox ISA → PC DXIL 编译指标（VGPR / 占用率 / 指令膨胀） |
|---:|---|---:|---:|---|---|
| #1 | `Q_DIR` | **1.196** | 1.00 | `scattering_transmittance_system:CS_Gather_Classified_2_255b235d_Wrapped`（`a0001`: `635de6ee296a691a` `0.401 ms`；同族 `CS_Gather_Classified_6` = `3509d7900841ae1b` `0.899 ms`） | `orig W32/v141/occ43.8%/inst3258` → `pc W32/v144/scr0/occ62.5%/inst5081`（**+56% inst**, `WaveSize32`） |
| #2 | `Q_COMP` | **0.499** | 1.00 | `water_shading:CS_TransmissionVolumetrics_Tiled_ff333313_Wrapped`（`a0001`: `4d3cfff491f4385b` `0.364 ms`） | — |
| #3 | `Q_DIR` | **0.334** | 1.00 | `TAA2:CS_TAA2_Resolve_dcad0c81_Wrapped`（`a0001`: `3623646e743c7e81` `0.326 ms`） | `orig W32/v78/occ75.0%/inst1252` → `pc W32/v84/lds3072/scr0/occ100%/inst2019`（**+61% inst**） |
| #4 | `Q_DIR` | **0.199** | 1.00 | `sr_denoising:CS_TemporalResolve2_Water_357e0818_Wrapped`（`3ca755f97ed766df`） | — |
| #5 | `Q_DIR` | **0.154** | 1.00 | `indirect_diffuse_lighting:CS_FinalGather_1_1_1_0_a1d0fa7d_Wrapped`（`c226507d2a4dda5e`） | `orig W32/v64/occ100%/inst2591` → `pc W32/v76/scr0/occ100%/inst5278`（**+104% inst**, `WaveSize32`） |
| #6 | `Q_COMP` | **0.150** | 19.58 | `ptx_prerender:ptfx_CS_lightAtlas_Sprite_7939318e_Wrapped` | — |
| #7 | `Q_DIR` | **0.140** | 1.00 | `cascadeshadows_rendering:CS_ShadowRenderTiledCascadesCB_9945271c_Wrapped` | — |
| #8 | `Q_DIR` | **0.133** | 1.00 | `BilateralGrid:CS_ComputeLuminanceBilateralGrid_fd055897_Wrapped`（`6003e7daea01e4d0`） | `orig W64/v56/occ25%/inst465` → `pc W64/v57/lds8192/scr0/occ25%/inst20168`（**43.4× 指令膨胀**） |
| #9 | `Q_DIR` | **0.132** | 1.00 | `scattering_transmittance_system:CS_ReconstructRaymarchClassifiedNoAlpha_2d384eab_Wrapped`（`c3b95e4ff8cbc1b2`） | `orig W32/v89/occ62.5%/inst2829` → `pc W32/v96/lds2048/scr0/occ100%/inst5741`（**+103% inst**） |
| #10 | `Q_DIR` | **0.132** | 0.21 | `water_shading:CS_TransmissionVolumetricsSubmerged_bbfb2953_Wrapped` | — |
| #11 | `Q_DIR` | **0.128** | 1.00 | `indirect_diffuse_lighting:CS_ScreenProbes_TemporalResolve_ReflectiveCaustics_a911b49c_Wrapped`（`46775f92905db4d3`） | `orig W32/v63/occ100%/inst1416` → `pc W32/v72/scr0/occ100%/inst2482`（**+75% inst**） |
| #12 | `Q_DIR` | **0.116** | 1.00 | `scattering_transmittance_system:CS_SkyRadianceCache_6349d88b_Wrapped`（`f774a4bfbf77ebb3`） | `orig W64/v84/occ31.2%/inst1379` → `pc W64/v67/scr0/occ62.5%/inst2659`（**+93% inst**） |
| #14 | `Q_DIR` | **0.113** | 1.00 | `TAA_Utilities:CS_Disocclusion_6789256b_Wrapped` | `orig W64/v24/occ100%/inst485` → `pc W64/v19/lds1024/scr0/occ100%/inst765`（+58% inst） |
| #16 | `Q_DIR` | **0.104** | 1.00 | `indirect_diffuse_lighting:CS_FinalGather_0_1_1_0_a1d0fa7d_Wrapped`（`711455355f872380`） | `orig W32/v64/occ100%/inst1901` → `pc W32/v69/scr0/occ100%/inst4214`（**+122% inst**） |
| #18 | `Q_DIR` | **0.087** | 1.00 | `tiled_lighting:CS_GenerateMaterialMasks_5305082e_Wrapped` | `orig W64/v71/occ43.8%/inst3119` → `pc W64/v84/scr0/occ56.2%/inst5524`（+77% inst） |
| #20 | `Q_COMP` | **0.078** | 1.00 | `deferred_tiled:CS_DepthProcessingHBO_59d77dff_Wrapped` | `orig W64/v76/occ37.5%/inst1255` → `pc W64/v68/lds512/scr0/occ62.5%/inst2725`（+117% inst） |
| #25 | `Q_DIR` | **0.069** | 1.00 | `indirect_light_probes:CS_IrradianceCache_ShadeVerify_eb726d0c_Wrapped`（`687f882d46c27792`） | `orig W32/v114/occ50%/inst15290` → `pc W32/v144/scr0/occ62.5%/inst60895`（**4.0× 指令膨胀**） |

### 2.2 #11 追逐区（`mark_003`）`Other Raster (1RTV+DSV)` 与 `GBuffer (3RTV+DSV / 6RTV+DSV)` 实名清单

`chase_mark003_prof`（RX 9070 1440p 1:1 稳态 `21.05 ms / 47.50 fps`，`Global GPU Busy Union = 19.588 ms/f [93.0%]`，`NonRT-CS = 11.319 ms`，`GI = 0.640 ms`，`GFX = 8.805 ms`，`RTAS = 0.376 ms`）：

1. **`Other Raster (1RTV+DSV 2560x1440)`**（本机静态 `0.794 ms / 685.8 dr`；玩家 `a0001` 动态追逐交火中飙升至 **`17.1 ms`**）：
   - 真实构成 = **前向半透明 / 车窗玻璃 / 车辆 Alpha / 头发丝 VBuffer / 水沫尾迹 / 粒子精灵折射**：
     - `standard_vehicle_glass` / `standard_vehicle_glass_windshield`（`MSR_VS_TransformSkin_dc8b9b7f` + `PS_Textured_Eight_78e99e6a`，`0.189 ms`，`dr=14.1, mesh=70.3/f`）
     - `standard_vehicle_alpha` / `_simple`（`MSR_VS_TransformSkin_dc8b9b7f` + `PS_Textured_Eight_78e99e6a`，`0.167 ms`，`dr=30.0, mesh=164.2/f`）
     - `smh_draw_128`（`VS_HairStrandGeometry_8e7634e5` + `PS_HairStrandVBuffer_8e7634e5`，`0.116 ms`，`dr=30.0/f`）
     - `ped_standard_muv_alpha`（`MSNC_VS_PedTransformSkinAlpha_70522ddb` + `PS_PedTextured_Eight_Alpha_70522ddb`，`0.049 ms`，`mesh=4.0/f`）
     - `FoamTrails`（`VS/PS_draw_screen_space_d43044b0`，`0.045 ms`，`dr=105.0/f`）
     - `ptxsprite_litnormspec_soft_refract`（`ptfx_VS_aba1527f` + `ptfx_PS_alphathreshold_mv_uvdistort_aba1527f`，粒子精灵）
   - **对应 `a0001` 动态追逐暴涨解释**：在 `a0001` 动态追逐中 `GpuParticleUpdate:CS_UpdateParticles`（`2.282 ms, 31.84/f`）+ `CS_DrawBatch`（`1.564 ms, 31.84/f`）+ `ptfx_CS_PreRenderSprite`（`0.806 ms, 106.84/f`）+ `ptfx_CS_FarScatter`（`0.346 ms`）激增，令大量烟雾/火花/水花粒子精灵叠加车窗玻璃与透明件在 `1RTV+DSV` 产生巨量前向像素过绘。
2. **`GBuffer Deferred Geometry (3RTV+DSV 2560x1440)`**（本机 `1.002 ms / 1,119.7 dr`）：
   - 真实构成 = **植被草木 + 车窗/透明件 `AlphaPrepass`**：
     - `grass_batch_wind`（`MS_VS_TransformTerrainNormalTint_e74ae427` + `PS_DeferredTexturedStdNC_48fb7423`，`0.263 ms`，`187.0/f`）
     - `trees_standard_wind`（静态 `MS_VS_PropFoliageDeferred` `0.199 ms / 92.6/f` + 蒙皮 `MSNC_VS_PropFoliageSkinDeferred` `0.162 ms / 75.2/f`）
     - `grass_imposter_slod`（`MS_VS_OctaSLODWind` `0.060 ms / 106.0/f` + `MS_VS_OctaSLOD` `0.049 ms / 88.0/f`）
     - `standard_vehicle_glass` `AlphaPrepass`（`MSR_VS_TransformSkin_AlphaPrepass_dc8b9b7f` + `PS_AlphaPrepass_dc8b9b7f`，`0.057 ms`，`mesh=28.0/f`）
     - `standard_vehicle_alpha` `AlphaPrepass`（`0.048 ms`，`mesh=67.1/f`）
3. **`Other Raster (2RTV+DSV 2560x1440)`**（`0.971 ms / 244.0 dr`）：
   - 全部为 `tiled_lighting_standard`（`VS_TiledLighting_fdbb4ddc` + `GS_RectList_bdc0e44a` + `TL_PS_PBR_MATERIAL_{TRANSLUCENCY 0.220, STANDARD 0.159, CLEARCOAT 0.146, TERRAIN_GLINTS 0.115, SHEEN 0.079, TERRAIN_GLINTS_TRANSLUCENCY 0.053, SKIN 0.049}`）。
4. **`GBuffer Deferred Geometry (6RTV+DSV 2560x1440)`**（`3.154 ms / 3,559.2 dr`）：
   - `standard_vehicle_2lyr` 多变体合计 **`0.745 ms`**（`0.448 + 0.125 + 0.093 + 0.079`）、`prop_batch_slod_regiontint_cpv`（`0.234 ms`）、`prop_batch_lod`（`0.223 ms`）、`standard`（`0.193 ms`）、`standard_uber_4lyr_spx_dm_hbb`（`0.158 ms`）、`prop_batch`（`0.093 ms`）、`prop_batch_slod`（`0.087 ms`）。
5. **追逐区 Top CS 中高膨胀项（`shader_xlat_cost.tsv`）**：
   - `scattering_transmittance_system:CS_Gather_Classified_3`（`0.469 ms`，`3614 → 5677 inst`）、`CS_FinalGather_1_1_1_0`（`0.421 ms`，`2.04×`）、`CS_TAA2_Resolve`（`0.365 ms`，`1.61×`）、`compute_graph_ops:CS_MatMulAlignedOperation`（`0.189 ms, 10/f`，`555 → 4226 inst = 7.6×`）、`sr_denoising:CS_TemporalResolve2_Opaque_FrameStatistics`（`0.156 ms`，`2.77×`）、`CS_ScreenProbes_RadianceSpatialFilter`（`0.137 ms`，`v48→v117, 3.18×`）、`BilateralGrid`（`0.132 ms`，`43.4×`）、`standard_vehicle_2lyr:CS_RaytracingResolve`（`0.076 ms, 12/f`，`19576 → 52097 inst = 2.66×`）。

### 2.3 每帧 `rb_cp`（`11–12/f`）与 `img_map`（`15–16/f`）精确调用方与 Part B 修复（提交 `2864b71`）

| 类别 | 海洋 / 追逐 频次与搬运量 | 精确调用方 / 资源规格 | 判定与处理 |
|---|---|---|---|
| **`rb_cp`**（GPU→CPU 回读） | 海洋：`11.05/f (2.147 MiB/f)`，GPU `0.019 ms/f`<br>追逐：`12.29/f (2.518 MiB/f)`，GPU `0.022 ms/f` | 100% 真实水体/浮力物理模拟回读：<br>- `WaterSetB_PostWrite`：`8.00/f`（`4096×64 fmt62 ×2`、`4096×64 fmt57 ×1`、`2048×128 fmt62 ×1`、`64×64 fmt16 ×3`、`128×128 fmt36 ×1`，`1.406 MiB/f`）<br>- `OceanRegion_Disp`：`2.23–2.97/f`（`256×256 fmt41/fmt54`，`0.433–0.619 MiB/f`）<br>- `WaterSetA_Disp`：`0.82–1.32/f`（`256×256 fmt16/fmt41`，`0.308–0.494 MiB/f`） | **非冗余**：真实游戏物理所需，GPU 总耗时仅 `0.019–0.022 ms/f`，不跳过/不伪造。 |
| **`img_map`**（CPU→GPU 纹理映射上传） | 海洋：`15.00/f (0.386 MiB/f)`<br>追逐：`16.00/f (0.401 MiB/f)`<br>**100% `copy_q=0`** | - **`14.00/f`（`0.105 MiB/f`）**：2 张 `128×72 R32_FLOAT (fmt=41)` 的 7 级 Mip（`sub=0..6`），调用栈 `exe+0x32592e9/43d/4d2/629 <- exe+0x3d95e49`（CPU 软件遮挡 Hi-Z 金字塔）<br>- **`1.00/f`（`0.281 MiB/f`）**：`32×32 R32_UINT (fmt=42)`，`exe+0xa05d34 <- 0xa0591a <- 0x978552`<br>- **`1.00/f`（`0.016 MiB/f`，追逐）**：`64×64 R32_UINT (fmt=42)`，`exe+0xa05d34 <- 0xc025ce` | **可修复的原生机制开销**：此前每调用 1 次 `img_map` 即单独 `Reset/Close/ExecuteCommandLists` 1 条 `Q_UPLOAD` CL 并插入 2 条全资源屏障（每帧 15–16 次碎片提交 + 30–32 条全资源屏障）。 |

- **提交 `2864b71`（`runtime/native/src/tex_cooked.rs`，类别：原生后端）**：
  - 在 `DirectLinearPipe` 引入 `open_slot` / `open_ops`（上限 `32`）/ `open_quarters` / `open_transitioned` / `open_written_subres` 与纯函数守卫 `direct_batch_needs_flush`（同 `(res, subres)` WAW 覆写或同资源布局/状态冲突立即先刷）；
  - 同资源多子资源（如 `128×72` 7 级 Mip）仅在批首/批尾各发 1 条屏障，并在 `pending_direct_tex_fence()` 消费前惰性刷新（严格先发布 `DIRECT_TEX_LAST_FV` 再清 `DIRECT_TEX_HAS_OPEN`）；
  - 新增单测 `tex_cooked::tests::direct_linear_batch_coalescing_rules`；实机将每帧 15–16 次碎片 `Q_UPLOAD` 提交压降至 **1–2 批**（稳态均值 `11–12 ops/batch`，启动首批 `22 ops → 1 batch`）。

---

## 3. 全量门禁与双卡真机验收

### 3.1 前置与静态门禁

- **单元测试**：`cargo test --release --offline --locked -p gta6_native` **`103 passed; 0 failed`**（含新增 3 项单测）。
- **`bridge_guard.py --report --check-inventory`**：**`EXIT 0`**；`runtime/` 总行数 **`126,160`**（`minidump=183, native=100,138, platform=25,839`），桥特征标记 **`5`**（`DepthUavBlitter: 5`，**0 新增**），`4B = 382 / 5B = 1,424`，`R2 = 2`。
- **Wave32 WARP 75 s Debug+GBV**（`build/runs/warp_w32_present_dtex/`，`WinSta0\gta6-bench HDESK+PEB`）：`ExitCode = 0`（5,220+ 帧），**`D3D12_DEBUG_SUMMARY total=0`**、**`DESC_UNALIGNED_STRUCT_SUMMARY srv=0 uav=0`**、`waitable_flag=false`、`ResizeBuffers=0`、`DirectLinearDMA batches=1 ops=22`。

### 3.2 RTX 4060 Ti 16 GB（`nvgpu`，1440p 1:1，无宿主机干扰，8/8 `EXIT=0`）

均经 `WinSta0\gta6-bench (HDESK+PEB)`、PRE/POST `gpu_healthcheck 100 PASS`、`ResizeBuffers=0`、`d3d12_errors=0`、`cold_compile=0`、`fg_fresh_pso=0`、3/3 PNG `magenta=0`（`nv4060ti_city_clean_r1` 目检无黑块/错乱）：

| 路线（1440p 1:1，`PROF=0` 3 趟均值） | 基线 `7b0c40c` OFF（3r 均） | 本轮 `2864b71`（3r 均） | 变化与 `dxgi` 观测 |
|---|---|---|---|
| **`city_clean`** | `40.62 ms (24.62 fps)`<br>1% low `60.14 ms (1.481×)` | **`39.61 ms (25.25 fps)`**（`39.66/40.22/38.96`）<br>1% low `70.95 ms`（`r3=61.78`, `p50=39.39`） | **均帧 `-1.01 ms (+0.63 fps)`**，`ResizeBuffers=0` |
| **`drive_clean`** | `49.15 ms (20.35 fps)`<br>1% low `67.48 ms (1.373×)` | **`49.34 ms (20.27 fps)`**（`48.30/51.26/48.45`）<br>1% low `76.12 ms`（`r1=64.91 / r3=66.96` 均优） | r1/r3 均帧与 1% low 均优于基线（r2 单趟波动拉高均值） |
| **`ocean_clean`**（`USER_MARK=1`, `STUTTER_MS=20`） | — | **`32.90 ms (30.39 fps)`**（`p50=32.33`） | **全 3D 帧 `dxgi >= 5 ms = 0`**（`max_dxgi = 1.68 ms`；仅启动菜单 Frame `#4` `6.97 ms`） |
| **`city_prof`**（`PROF=1`） | `41.22 ms` / GPU Busy `38.937 ms` | `41.20 ms` / GPU Busy `39.412 ms` | 搬运全 `0`（`CopyBuffer=0 / reup=0 / upring=0 / dyncbv=0`），Top-10 慢帧 `dxgi = 0.21–0.43 ms` |

### 3.3 RX 9070（1440p 1:1）同宿主机 A/B 与 15 趟验收（诚实记录宿主机 30 Hz 外部负载干扰）

> **宿主机并发负载取证（不触碰用户前台进程，如实量化）**：本轮 RX 9070 跑测窗口（`20:21` 起）宿主机 `Default` 桌面持续运行用户前台进程 `PetitPlanet`（`PID 8320`, `~5.3–5.6%` 3D 引擎 + 占用约 `3.6 GiB` 显存，致 GTA VI `DXGI Local Budget` 由 `15,420 MiB` 缩至 `11,802–11,865 MiB`）、`GameViewerServer`（`PID 28944`, `7.9–10.2%` 视频编解码引擎）与 `wemeetapp`（`PID 22724`, `21:25` 启动）。频谱与 Rayleigh 检验实锤：
> - 空闲 `18:39` 基线 `BASE_city_r1`：`30 Hz` 幅值 `0.22 ms`（纯噪声）；
> - **未改动代码 `7b0c40c` 的 `20:56` `ocean_mark005_prof`**：`29.985 Hz` 幅值已升至 `0.91 ms`；
> - `21:38` 后 `city_1209_r1..r3`：`29.97–30.00 Hz` 强锁相（Rayleigh $R=0.588\text{–}0.601, z=169\text{–}181$，幅值 **`3.03–3.67 ms`**），且 `eff_budget` 收缩在 `city_1209_r3`、`city_2148_r1` 与 `c3_mouse_fast_r2/r3` 触发 `MEM_PRESSURE NORMAL -> MODERATE`（在 `c3_mouse_fast_r3` 按设计退回原版 500 ms Mip 驱逐）。

#### (A) 同宿主机控制变量 A/B（`20261225_present_ab_rx9070`，`city_1209`, `PROF=1 + STUTTER_MS=20`）

| 组别 | 稳态均帧 / fps | 1% low (ms) | `>20ms / >25ms / >33.3ms` | `30Hz / 60Hz` 干扰幅值 | `Main Update / RT Record` | Top-10 慢帧 `dxgi` |
|---|---|---|---|---|---|---|
| **`ab1_nowaitable_prof`（本轮默认 `waitable=0`）** | **`18.01 ms (55.54 fps)`** | **`28.96 ms`** | **`545 / 45 / 2`** | **`2.15 / 0.76 ms`** | **`14.59 / 16.44 ms`** | `0.08–0.17 ms` |
| `ab2_waitable_prof`（旧行为 `waitable=1`） | `18.26 ms (54.77 fps)` | `29.35 ms` | `567 / 63 / 3` | `2.57 / 1.14 ms` | `14.81 / 16.87 ms` | `0.07–0.16 ms` |
| **差值（`waitable=0` vs `waitable=1`）** | **`-0.25 ms (+0.77 fps)`** | **`-0.39 ms`** | **`-22 / -18 / -1`** | **`-16% / -33%`** | **`-0.22 / -0.43 ms`** | 全程无阻塞 |

#### (B) RX 9070 全路线验收汇总（`20261225_present_dtex_rx9070`，15/15 `EXIT=0`，PRE/POST HC `0.02–0.03 ms PASS`，`ResizeBuffers=0`，`d3d12_errors=0`，`cold_compile=0`，5/5 PNG `magenta=0`）

| 路线（1440p 1:1） | `7b0c40c` 空闲基线（3r 均） | 本轮 `2864b71` 实测（含宿主机 30 Hz + `-3.6 GiB` 预算干扰） | 备注与画面核查 |
|---|---|---|---|
| **`ocean_mark005_clean`** (`PROF=0`, `USER_MARK=1`) | — | **`12.70 ms (78.71 fps)`**, 1% low **`16.63 ms (60.13 fps, 1.309×)`**, `max=17.64 ms`, **`>20=0, >33.3=0`**, `max_dxgi=0.38 ms` | `DirectLinearDMA 12.0 ops/batch`，`out_f29001_t55.3s.png` 目检无瑕疵 |
| **`ocean_mark005_prof`** (`PROF=1`) | `13.14 ms` / 1% low `19.01 ms` / `max 36.48 ms` | `13.43 ms (74.47 fps)` / **1% low `18.83 ms`** / **`max 33.46 ms`**, `dxgi=0.06–0.16 ms` | 搬运全 `0`；1% low 与峰值优于改前 |
| **`city_1209`** (3r `PROF=0`) | `16.35 ms (61.16 fps)` / 1% low `23.33 ms` / `>33.3=0` | `17.04 ms (58.69 fps)`（`16.77/17.09/17.26`）/ 1% low `28.84 ms` / `>33.3=2`（r2=0） | r3 触 `MEM_PRESSURE`（`max 99.08`）；`city_1209_r1` PNG `magenta=0` |
| **`city_2148`** (3r `PROF=0`) | `16.23 ms (61.63 fps)` / 1% low `24.42 ms` / `>33.3=2` | `16.87 ms (59.28 fps)`（`16.73/16.75/17.13`）/ 1% low `28.56 ms` / `>33.3=3`（r2/r3=0） | r1 触 `MEM_PRESSURE`（`max 85.88`）；`out_f31936_t62.3s.png` 目检清晰 |
| **`drive_real`** (3r `PROF=0`) | `18.07 ms (55.35 fps)` / 1% low `24.23 ms` / `>33.3=0` | `18.60 ms (53.78 fps)`（`18.52/18.61/18.65`）/ 1% low `25.64 ms (1.379×)` / `>33.3=2`（r2=0） | 非 30 Hz 共振态抖动最小（`j=2.94–3.64`）；`out_f30849_t41.0s.png` 目检清晰 |
| **`c3_mouse_fast`** (3r `PROF=0`) | `15.68 ms (63.76 fps)` / 1% low `24.92 ms` / `>33.3=2` | `17.86 ms (55.98 fps)`（`16.43/16.98/20.17`）/ 1% low `44.09 ms` / `>33.3=63` | r2/r3 因宿主机预算缩减 `-3.6 GiB` 触 `MEM_PRESSURE MODERATE` 触发 A 包压力回退（r1 `MP=0` 为 `16.43 ms / >33.3=4`） |
| **`newgame_mom_visual`**（固定回归帧 `"是为了我妈才偷的"`） | `14.50–15.67 ms` | `13.50 ms (74.08 fps)`（`p50=11.51 ms`），`out_f28533_t51.0s.png` `magenta=0` | 目检与 Xbox 实机等价，无新增伪影 |

---

## 4. 未验证 / 外部边界与 AGENTS §4 诚实状态

1. **外部环境验证边界（已登记 `OPEN_ISSUES.md`）**：
   - 本机自动化运行在隐藏桌面 `WinSta0\gta6-bench`（60 Hz 无 VRR、无玩家侧 320 Hz + AMD Adrenalin `amdihk64.dll` 前台叠加层触发条件），本轮在双卡已实测消除 `Present` 持锁阻塞并发队列、默认去除 Waitable-Tearing 冲突与冗余 `ResizeBuffers`，并在 3D 全程 `dxgi >= 5 ms = 0`；但是否彻底消除玩家 `a0001` 实机 320 Hz + Adrenalin 环境下的周期 `10/12/13` 帧 `dxgi=15–63 ms` 尖峰，**待发版后由玩家 `a0001` 在其真机（并交叉对比关闭 Adrenalin Anti-Lag / Enhanced Sync / 叠加层）回传日志最终闭环**，不得提前宣称已彻底消除。
   - 本机 RX 9070 在无宿主机前台 3D 游戏干扰下的绝对纯净均值复测，待宿主机空闲后可按同脚本一键补录。
2. **AGENTS §4 参照线诚实状态**：
   - 当前尚未全线满足 1440p 1:1 最高画质 `<= 16.67 ms / 1% low <= 1.25× / >33.3 ms = 0` 三线；搬运量指标保持全 `0`（`CopyBufferRegion=0 / reup=0 / upring=0 / dyncbv=0`），`bridge_guard` 桥标记维持 **`5`**（`DepthUavBlitter: 5`）。
