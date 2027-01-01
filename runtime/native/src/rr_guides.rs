//! Shared Native Ray Regeneration / Ray Reconstruction Guide-Buffer Manager (`Phase 0` Base).
//!
//! Pure Windows / D3D12 native guide extraction and writeback shared by:
//! - Phase 1: AMD FidelityFX FSR Ray Regeneration (`afrr.rs`, `FFX_DENOISER_SIGNAL_INDIRECT_SPECULAR`)
//! - Phase 2: NVIDIA DLSS Ray Reconstruction (`streamline.rs`, `sl.dlss_d.dll`)
//!
//! Architectural guarantees (`AGENTS.md`):
//! - **Default OFF = 0 VRAM, 0 textures, 0 passes, 0 barriers, 0 DLL loads**: guide resources
//!   are allocated strictly on demand when a Ray Regeneration backend is actively enabled and
//!   freed immediately after GPU drain when disabled.
//! - **Zero lazy 3D PSO compiles**: `prebuild_psos()` prebuilds the two offline-compiled SM 6.6
//!   compute PSOs (`CS_RR_PACK_GUIDES` + `CS_RR_AFRR_WRITEBACK`) off-RT during boot.
//! - **Legacy-barrier isolation**: all 6 guide textures are created via `CreateCommittedResource`
//!   in `D3D12_RESOURCE_STATE_UNORDERED_ACCESS` and transitioned exclusively with Legacy
//!   `ResourceBarrier`s, never touching RAGE's Enhanced Barrier resource tracker.
//! - **Zero per-frame descriptors**: persistent UAV/SRV descriptors occupy reserved tail slots
//!   in RAGE's shader-visible `VIEW_HEAP` (`descriptors::ensure_rr_{uav,srv}_slot`), written once
//!   per allocation/resize.

use parking_lot::Mutex;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_PIPELINE_STATE_FLAG_NONE, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_ROOT_CONSTANTS, D3D12_ROOT_PARAMETER1,
    D3D12_ROOT_PARAMETER1_0, D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, D3D12_ROOT_SIGNATURE_DESC1,
    D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED, D3D12_SHADER_BYTECODE,
    D3D12_SHADER_VISIBILITY_ALL, D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_VERSIONED_ROOT_SIGNATURE_DESC,
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0, D3D12SerializeVersionedRootSignature,
    D3D_ROOT_SIGNATURE_VERSION_1_1, ID3D12GraphicsCommandList, ID3D12PipelineState, ID3D12Resource,
    ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R11G11B10_FLOAT, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_R32_FLOAT, DXGI_SAMPLE_DESC,
};

use crate::{descriptors, device, internal_shaders, safety};

pub(crate) const PACK_ROOT_DWORDS: u32 = 46;
pub(crate) const WRITEBACK_ROOT_DWORDS: u32 = 16;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct RrPackParams {
    pub depth_srv: u32,
    pub norm_rough_srv: u32,
    pub gb3_srv: u32,
    pub mv_srv: u32,
    pub rt_rad_srv: u32,
    pub ray_hit_srv: u32,
    pub rt_flags_srv: u32,
    pub exp_raw_srv: u32,
    pub out_lin_depth_uav: u32,
    pub out_mv_uav: u32,
    pub out_norm_rough_uav: u32,
    pub out_spec_albedo_uav: u32,
    pub out_spec_in_uav: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub full_w: u32,
    pub full_h: u32,
    pub flags: u32,
    pub cam_pos: [f32; 3],
    pub cam_near: f32,
    pub cam_right_scaled: [f32; 3],
    pub cam_far: f32,
    pub cam_up_scaled: [f32; 3],
    pub inv_full_w: f32,
    pub cam_fwd: [f32; 3],
    pub inv_full_h: f32,
    pub prev_cam_pos: [f32; 3],
    pub jitter_x: f32,
    pub prev_cam_fwd: [f32; 3],
    pub jitter_y: f32,
    pub mv_scale_xy: [f32; 2],
    pub _pad0: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct RrWritebackParams {
    pub wb_afrr_out_srv: u32,
    pub wb_sr_depth_srv: u32,
    pub wb_sr_norm_srv: u32,
    pub wb_full_depth_srv: u32,
    pub wb_full_norm_srv: u32,
    pub wb_exp_raw_srv: u32,
    pub wb_dst_r9_uav: u32,
    pub wb_full_w: u32,
    pub wb_full_h: u32,
    pub wb_sr_w: u32,
    pub wb_sr_h: u32,
    pub wb_flags: u32,
    pub wb_cam_near: f32,
    pub wb_cam_far: f32,
    pub wb_pad0: f32,
    pub wb_pad1: f32,
}

pub(crate) struct RrPipelines {
    pub rs_pack: ID3D12RootSignature,
    pub pso_pack: ID3D12PipelineState,
    pub rs_writeback: ID3D12RootSignature,
    pub pso_writeback: ID3D12PipelineState,
}
unsafe impl Send for RrPipelines {}
unsafe impl Sync for RrPipelines {}

static PIPELINES: OnceLock<Option<RrPipelines>> = OnceLock::new();

fn build_root_sig(g: &device::NativeGpu, num_dwords: u32, label: &str) -> Option<ID3D12RootSignature> {
    let param = D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: 0,
                Num32BitValues: num_dwords,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: 1,
                pParameters: &param,
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    if let Err(e) = unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut err)) } {
        safety::log_line(&format!("[RRGuides] SerializeRootSig({label}) failed: {e:?}"));
        return None;
    }
    let blob = blob?;
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    match unsafe { g.device.CreateRootSignature(0, bytes) } {
        Ok(rs) => Some(rs),
        Err(e) => {
            safety::log_line(&format!("[RRGuides] CreateRootSignature({label}) failed: {e:?}"));
            None
        }
    }
}

fn build_compute_pso(
    g: &device::NativeGpu,
    rs: &ID3D12RootSignature,
    dxil: &[u8],
    label: &str,
) -> Option<ID3D12PipelineState> {
    let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        pRootSignature: unsafe { std::mem::transmute_copy(rs) },
        CS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: dxil.as_ptr().cast(),
            BytecodeLength: dxil.len(),
        },
        NodeMask: 0,
        CachedPSO: Default::default(),
        Flags: D3D12_PIPELINE_STATE_FLAG_NONE,
    };
    let res = unsafe { g.device.CreateComputePipelineState(&pso_desc) };
    std::mem::forget(pso_desc.pRootSignature);
    match res {
        Ok(p) => Some(p),
        Err(e) => {
            safety::log_line(&format!("[RRGuides] CreateComputePipelineState({label}) failed: {e:?}"));
            None
        }
    }
}

pub(crate) fn pipelines() -> Option<&'static RrPipelines> {
    PIPELINES
        .get_or_init(|| {
            let g = device::try_gpu()?;
            let rs_pack = build_root_sig(g, PACK_ROOT_DWORDS, "PackGuides")?;
            let pso_pack = build_compute_pso(g, &rs_pack, internal_shaders::CS_RR_PACK_GUIDES, "PackGuides")?;
            let rs_writeback = build_root_sig(g, WRITEBACK_ROOT_DWORDS, "AfrrWriteback")?;
            let pso_writeback = build_compute_pso(
                g,
                &rs_writeback,
                internal_shaders::CS_RR_AFRR_WRITEBACK,
                "AfrrWriteback",
            )?;
            Some(RrPipelines {
                rs_pack,
                pso_pack,
                rs_writeback,
                pso_writeback,
            })
        })
        .as_ref()
}

/// Prebuilds the two tiny SM 6.6 helper PSOs off-RT during boot so live FrameReset enabling
/// incurs zero lazy 3D PSO compilation (`0` VRAM textures allocated while Ray Regen is OFF).
pub(crate) fn prebuild_psos() {
    if pipelines().is_some() {
        safety::log_line("[RRGuides] prebuilt PackGuides + AfrrWriteback SM 6.6 PSOs off-RT (0 VRAM alloc)");
    }
}

pub(crate) struct RrGuideResources {
    pub width: u32,
    pub height: u32,
    pub linear_depth: ID3D12Resource,
    pub motion_vectors: ID3D12Resource,
    pub normals: ID3D12Resource,
    pub specular_albedo: ID3D12Resource,
    pub indirect_spec_in: ID3D12Resource,
    pub indirect_spec_out: ID3D12Resource,
    // Persistent reserved VIEW_HEAP UAV slots (0..6)
    pub uav_lin_depth: u32,
    pub uav_mv: u32,
    pub uav_normals: u32,
    pub uav_spec_albedo: u32,
    pub uav_spec_in: u32,
    #[allow(dead_code)]
    pub uav_spec_out: u32,
    // Persistent reserved VIEW_HEAP SRV slots (0..4) for writeback read
    pub srv_spec_out: u32,
    pub srv_lin_depth: u32,
    pub srv_normals: u32,
    pub srv_spec_in: u32,
    pub approx_vram_bytes: u64,
}
unsafe impl Send for RrGuideResources {}

static GUIDES_STORE: Mutex<Option<RrGuideResources>> = Mutex::new(None);

fn create_legacy_uav_tex2d(
    g: &device::NativeGpu,
    w: u32,
    h: u32,
    fmt: DXGI_FORMAT,
    label: &str,
) -> Option<ID3D12Resource> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(w),
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let mut out: Option<ID3D12Resource> = None;
    let hr = unsafe {
        g.device.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &rd,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            None,
            &mut out,
        )
    };
    if let Err(e) = hr {
        safety::log_line(&format!(
            "[RRGuides] CreateCommittedResource({label}, {w}x{h}, fmt={}) failed: {e:?}",
            fmt.0
        ));
        return None;
    }
    out
}

/// Ensures the 6 Legacy-isolated guide textures exist at `(w, h)` and invokes `f` with them.
/// On resolution change, retires the previous textures safely through `retire::enqueue_resource`.
pub(crate) fn with_guides<R>(
    g: &device::NativeGpu,
    w: u32,
    h: u32,
    f: impl FnOnce(&RrGuideResources) -> R,
) -> Option<R> {
    if w < 64 || h < 64 || w > 7680 || h > 4320 {
        return None;
    }
    let mut guard = GUIDES_STORE.lock();
    let needs_alloc = match guard.as_ref() {
        Some(res) => res.width != w || res.height != h,
        None => true,
    };
    if needs_alloc {
        let linear_depth = create_legacy_uav_tex2d(g, w, h, DXGI_FORMAT_R32_FLOAT, "linear_depth")?;
        let motion_vectors =
            create_legacy_uav_tex2d(g, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, "motion_vectors")?;
        let normals = create_legacy_uav_tex2d(g, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, "normals")?;
        let specular_albedo =
            create_legacy_uav_tex2d(g, w, h, DXGI_FORMAT_R11G11B10_FLOAT, "specular_albedo")?;
        let indirect_spec_in =
            create_legacy_uav_tex2d(g, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, "indirect_spec_in")?;
        let indirect_spec_out =
            create_legacy_uav_tex2d(g, w, h, DXGI_FORMAT_R16G16B16A16_FLOAT, "indirect_spec_out")?;

        let uav_lin_depth =
            descriptors::ensure_rr_uav_slot(g, 0, DXGI_FORMAT_R32_FLOAT, &linear_depth)?;
        let uav_mv =
            descriptors::ensure_rr_uav_slot(g, 1, DXGI_FORMAT_R16G16B16A16_FLOAT, &motion_vectors)?;
        let uav_normals =
            descriptors::ensure_rr_uav_slot(g, 2, DXGI_FORMAT_R16G16B16A16_FLOAT, &normals)?;
        let uav_spec_albedo =
            descriptors::ensure_rr_uav_slot(g, 3, DXGI_FORMAT_R11G11B10_FLOAT, &specular_albedo)?;
        let uav_spec_in = descriptors::ensure_rr_uav_slot(
            g,
            4,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            &indirect_spec_in,
        )?;
        let uav_spec_out = descriptors::ensure_rr_uav_slot(
            g,
            5,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            &indirect_spec_out,
        )?;

        let srv_spec_out = descriptors::ensure_rr_srv_slot(
            g,
            0,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            &indirect_spec_out,
        )?;
        let srv_lin_depth =
            descriptors::ensure_rr_srv_slot(g, 1, DXGI_FORMAT_R32_FLOAT, &linear_depth)?;
        let srv_normals =
            descriptors::ensure_rr_srv_slot(g, 2, DXGI_FORMAT_R16G16B16A16_FLOAT, &normals)?;
        let srv_spec_in = descriptors::ensure_rr_srv_slot(
            g,
            3,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            &indirect_spec_in,
        )?;

        // Bytes per pixel: R32F(4) + 4*RGBA16F(32) + R11G11B10F(4) = 40 B/px
        let approx_vram_bytes = u64::from(w) * u64::from(h) * 40;
        let new_res = RrGuideResources {
            width: w,
            height: h,
            linear_depth,
            motion_vectors,
            normals,
            specular_albedo,
            indirect_spec_in,
            indirect_spec_out,
            uav_lin_depth,
            uav_mv,
            uav_normals,
            uav_spec_albedo,
            uav_spec_in,
            uav_spec_out,
            srv_spec_out,
            srv_lin_depth,
            srv_normals,
            srv_spec_in,
            approx_vram_bytes,
        };
        if let Some(old) = guard.replace(new_res) {
            retire_guide_resources(old);
        }
        safety::log_line(&format!(
            "[RRGuides] allocated 6 Legacy-isolated guide textures: {w}x{h} (~{:.1} MiB)",
            approx_vram_bytes as f64 / (1024.0 * 1024.0)
        ));
    }
    guard.as_ref().map(f)
}

fn retire_guide_resources(old: RrGuideResources) {
    crate::retire::enqueue_resource(old.linear_depth);
    crate::retire::enqueue_resource(old.motion_vectors);
    crate::retire::enqueue_resource(old.normals);
    crate::retire::enqueue_resource(old.specular_albedo);
    crate::retire::enqueue_resource(old.indirect_spec_in);
    crate::retire::enqueue_resource(old.indirect_spec_out);
}

/// Immediately releases all guide textures (MUST be called only after GPU Direct queue drain).
pub(crate) fn destroy_after_gpu_drain() {
    let old = GUIDES_STORE.lock().take();
    if let Some(res) = old {
        let mb = res.approx_vram_bytes as f64 / (1024.0 * 1024.0);
        let (w, h) = (res.width, res.height);
        drop(res);
        descriptors::clear_rr_slot_cache();
        safety::log_line(&format!(
            "[RRGuides] destroyed guide textures after GPU drain ({w}x{h}, freed ~{mb:.1} MiB)"
        ));
    }
}

/// Returns approximate allocated guide VRAM in bytes (`0` when OFF).
pub(crate) fn allocated_vram_bytes() -> u64 {
    GUIDES_STORE
        .lock()
        .as_ref()
        .map_or(0, |r| r.approx_vram_bytes)
}

#[inline]
pub(crate) unsafe fn emit_legacy_transitions(
    cl: &ID3D12GraphicsCommandList,
    transitions: &[(&ID3D12Resource, D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES)],
) {
    if transitions.is_empty() {
        return;
    }
    let mut bars: [D3D12_RESOURCE_BARRIER; 8] = unsafe { std::mem::zeroed() };
    let n = transitions.len().min(bars.len());
    for i in 0..n {
        let (res, before, after) = transitions[i];
        bars[i] = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: unsafe { std::mem::transmute_copy(res) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        };
    }
    unsafe { cl.ResourceBarrier(&bars[..n]) };
    // Avoid dropping borrowed ID3D12Resource pointers inside ManuallyDrop.
}

#[inline]
pub(crate) fn transition_inputs_uav_to_srv(cl: &ID3D12GraphicsCommandList, res: &RrGuideResources) {
    unsafe {
        emit_legacy_transitions(
            cl,
            &[
                (
                    &res.linear_depth,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ),
                (
                    &res.motion_vectors,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ),
                (
                    &res.normals,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ),
                (
                    &res.specular_albedo,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ),
                (
                    &res.indirect_spec_in,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                ),
            ],
        );
    }
}

#[inline]
pub(crate) fn transition_out_uav_to_srv(cl: &ID3D12GraphicsCommandList, res: &RrGuideResources) {
    unsafe {
        emit_legacy_transitions(
            cl,
            &[(
                &res.indirect_spec_out,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )],
        );
    }
}

#[inline]
pub(crate) fn transition_all_srv_to_uav(cl: &ID3D12GraphicsCommandList, res: &RrGuideResources) {
    unsafe {
        emit_legacy_transitions(
            cl,
            &[
                (
                    &res.linear_depth,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
                (
                    &res.motion_vectors,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
                (
                    &res.normals,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
                (
                    &res.specular_albedo,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
                (
                    &res.indirect_spec_in,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
                (
                    &res.indirect_spec_out,
                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                ),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_param_layouts_match_hlsl_cbuffers() {
        assert_eq!(std::mem::size_of::<RrPackParams>(), (PACK_ROOT_DWORDS * 4) as usize);
        assert_eq!(
            std::mem::size_of::<RrWritebackParams>(),
            (WRITEBACK_ROOT_DWORDS * 4) as usize
        );
    }

    #[test]
    fn embedded_dxil_blobs_have_dxbc_magic() {
        assert!(internal_shaders::CS_RR_PACK_GUIDES.starts_with(b"DXBC"));
        assert!(internal_shaders::CS_RR_AFRR_WRITEBACK.starts_with(b"DXBC"));
    }

    #[test]
    fn default_off_has_zero_guide_vram() {
        assert_eq!(allocated_vram_bytes(), 0);
    }
}
