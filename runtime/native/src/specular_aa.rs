//! Pure Windows Native D3D12 Deferred Geometric Specular Anti-Aliasing (Tokuyoshi & Kaplanyan 2019/2021).
//!
//! Runs two race-free SM 6.6 compute passes (`CS_SpecularAA_Compute` + `CS_SpecularAA_Apply`)
//! directly on `Q_DIR` immediately after `deferred_to_gbuffer_fill:CS_2GBufFixupAndClearTemp`:
//! - Uses RAGE's already-bound `VIEW_HEAP` via `ResourceDescriptorHeap[]` (`0` `SetDescriptorHeaps` calls).
//! - Prebuilds RootSignature + both PSOs at boot off-RT (`prebuild_psos()`, `0` lazy 3D PSO compiles).
//! - Caches up to 4 `(w, h)` `R8_UNORM` DEFAULT-heap scratch textures (`0` per-frame allocs or descriptors).
//! - Live toggleable in PC Settings (`pc_settings::specular_aa_enabled()`) or `GTA6_SPECULAR_AA=0|1`.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_GROUP, D3D12_BARRIER_GROUP_0,
    D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS, D3D12_BARRIER_SYNC_COMPUTE_SHADING,
    D3D12_BARRIER_TYPE_GLOBAL, D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_GLOBAL_BARRIER,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_PIPELINE_STATE_FLAG_NONE, D3D12_RESOURCE_DESC1, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_ROOT_CONSTANTS, D3D12_ROOT_PARAMETER1,
    D3D12_ROOT_PARAMETER1_0, D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
    D3D12_ROOT_SIGNATURE_DESC1, D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
    D3D12_SHADER_BYTECODE, D3D12_SHADER_VISIBILITY_ALL, D3D12_TEXTURE_LAYOUT_UNKNOWN,
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC, D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0,
    D3D12SerializeVersionedRootSignature, D3D_ROOT_SIGNATURE_VERSION_1_1, ID3D12Device10,
    ID3D12GraphicsCommandList, ID3D12GraphicsCommandList7, ID3D12PipelineState, ID3D12Resource,
    ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC};
use windows_core::Interface;

use crate::{descriptors, device, internal_shaders, safety};

/// Default Tokuyoshi-Kaplanyan normal-curvature deadzone `|dN|^2` (~18.2 deg/px).
/// Smooth curved surfaces, puddles, walls, and faces stay well below 0.10 (bit-exact untouched);
/// faceted sub-pixel metallic rims/pipes (>= 30 deg facet step => |dN|^2 >= 0.268) are caught cleanly.
const DEFAULT_DEADZONE: f32 = 0.10;
/// Roughness variance gain applied above `DEFAULT_DEADZONE`.
const DEFAULT_STRENGTH: f32 = 2.80;
/// Maximum perceptual roughness^2 variance added (preserves metallic sheen while suppressing spikes).
const DEFAULT_MAX_VAR: f32 = 0.55;
/// Skip already-matte pixels (smoothness <= 0.12 => roughness >= 0.88).
const DEFAULT_MIN_SMOOTH: f32 = 0.12;

struct SpecularAaPipelines {
    rs: ID3D12RootSignature,
    pso_compute: ID3D12PipelineState,
    pso_apply: ID3D12PipelineState,
}
unsafe impl Send for SpecularAaPipelines {}
unsafe impl Sync for SpecularAaPipelines {}

static PIPELINES: OnceLock<Option<SpecularAaPipelines>> = OnceLock::new();

struct ScratchEntry {
    w: u32,
    h: u32,
    res: ID3D12Resource,
    heap_slot: u32,
    last_use: u64,
}
unsafe impl Send for ScratchEntry {}

struct ScratchCache {
    entries: [Option<ScratchEntry>; 4],
    tick: u64,
}

static SCRATCH_CACHE: OnceLock<Mutex<ScratchCache>> = OnceLock::new();
static HIT_COUNT: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
struct SpecularAaRootParams {
    depth_slot: u32,
    gb2_slot: u32,
    scratch_slot: u32,
    flags: u32,
    deadzone: f32,
    strength: f32,
    max_var: f32,
    min_smooth: f32,
}

fn init_pipelines() -> Option<&'static SpecularAaPipelines> {
    PIPELINES
        .get_or_init(|| {
            let g = device::gpu()?;
            let param = D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 8,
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
            let mut err_blob: Option<ID3DBlob> = None;
            if let Err(e) = unsafe {
                D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut err_blob))
            } {
                safety::log_line(&format!(
                    "[SpecularAA] D3D12SerializeVersionedRootSignature failed: {e:?}"
                ));
                return None;
            }
            let blob = blob?;
            let rs_bytes = unsafe {
                std::slice::from_raw_parts(
                    blob.GetBufferPointer().cast::<u8>(),
                    blob.GetBufferSize(),
                )
            };
            let rs: ID3D12RootSignature = match unsafe { g.device.CreateRootSignature(0, rs_bytes) }
            {
                Ok(r) => r,
                Err(e) => {
                    safety::log_line(&format!("[SpecularAA] CreateRootSignature failed: {e:?}"));
                    return None;
                }
            };
            let make_pso = |label: &str, dxil: &[u8]| -> Option<ID3D12PipelineState> {
                let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: unsafe { std::mem::transmute_copy(&rs) },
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
                        safety::log_line(&format!(
                            "[SpecularAA] CreateComputePipelineState({label}) failed: {e:?}"
                        ));
                        None
                    }
                }
            };
            let pso_compute = make_pso("Compute", internal_shaders::CS_SPECULAR_AA_COMPUTE)?;
            let pso_apply = make_pso("Apply", internal_shaders::CS_SPECULAR_AA_APPLY)?;
            Some(SpecularAaPipelines {
                rs,
                pso_compute,
                pso_apply,
            })
        })
        .as_ref()
}

/// Prebuilds Specular AA RootSignature and both compute PSOs off-RT during boot so 3D steady state
/// incurs zero lazy PSO compilation (`internal_helper_pso == 0`).
pub(crate) fn prebuild_psos() {
    if init_pipelines().is_some() {
        safety::log_line("[SpecularAA] prebuilt Compute + Apply SM 6.6 PSOs off-RT");
    }
}

fn ensure_scratch_uav_slot(g: &device::NativeGpu, w: u32, h: u32) -> Option<u32> {
    let cache = SCRATCH_CACHE.get_or_init(|| {
        Mutex::new(ScratchCache {
            entries: [None, None, None, None],
            tick: 0,
        })
    });
    let mut guard = cache.lock();
    guard.tick = guard.tick.wrapping_add(1);
    let now = guard.tick;

    for e in guard.entries.iter_mut().flatten() {
        if e.w == w && e.h == h {
            e.last_use = now;
            return Some(e.heap_slot);
        }
    }

    // Pick an empty slot or evict the least-recently-used resolution slot.
    let mut target_idx = 0usize;
    let mut oldest = u64::MAX;
    for (i, slot) in guard.entries.iter().enumerate() {
        match slot {
            None => {
                target_idx = i;
                break;
            }
            Some(e) => {
                if e.last_use < oldest {
                    oldest = e.last_use;
                    target_idx = i;
                }
            }
        }
    }

    let dev10: ID3D12Device10 = g.device.cast().ok()?;
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let rd = D3D12_RESOURCE_DESC1 {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(w),
        Height: h,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        SamplerFeedbackMipRegion: Default::default(),
    };
    let mut res_opt: Option<ID3D12Resource> = None;
    let hr = unsafe {
        dev10.CreateCommittedResource3(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &rd,
            D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
            None,
            None,
            None,
            &mut res_opt,
        )
    };
    if let Err(e) = hr {
        safety::log_line(&format!(
            "[SpecularAA] CreateCommittedResource3({w}x{h} R8_UNORM) failed: {e:?}"
        ));
        return None;
    }
    let res = res_opt?;
    let heap_slot = descriptors::ensure_specular_aa_scratch_uav_slot(g, target_idx, &res)?;
    if let Some(old) = guard.entries[target_idx].replace(ScratchEntry {
        w,
        h,
        res,
        heap_slot,
        last_use: now,
    }) {
        crate::retire::enqueue_resource(old.res);
    }
    Some(heap_slot)
}

#[inline]
unsafe fn emit_global_uav_barrier(cl7: &ID3D12GraphicsCommandList7) {
    let gb = D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
    };
    let grp = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_GLOBAL,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pGlobalBarriers: &gb,
        },
    };
    unsafe { cl7.Barrier(&[grp]) };
}

/// Executes Pass 1 (`CS_SpecularAA_Compute`) + Global UAV Barrier + Pass 2 (`CS_SpecularAA_Apply`)
/// right after `CS_2GBufFixupAndClearTemp` on `Q_DIR`. Returns `true` if dispatched (caller must
/// then restore RAGE's compute RS/PSO and mark `dirty_comp_root = true`).
pub(crate) unsafe fn run_after_gbuf_fixup(
    cl: &ID3D12GraphicsCommandList,
    cl7: Option<&ID3D12GraphicsCommandList7>,
    ud1_bytes: u32,
    groups_x: u32,
    groups_y: u32,
) -> bool {
    if groups_x == 0 || groups_y == 0 || groups_x > 2048 || groups_y > 2048 || ud1_bytes == 0 {
        return false;
    }
    let Some(cl7) = cl7 else {
        return false;
    };
    let depth_slot = (ud1_bytes >> 5).saturating_add(1);
    let gb2_slot = (ud1_bytes >> 5).saturating_add(5);
    if depth_slot >= descriptors::VIEW_SLOTS || gb2_slot >= descriptors::VIEW_SLOTS {
        return false;
    }
    let Some(g) = device::gpu() else {
        return false;
    };
    let Some(pipes) = init_pipelines() else {
        return false;
    };
    let scratch_w = groups_x.saturating_mul(8);
    let scratch_h = groups_y.saturating_mul(8);
    let Some(scratch_slot) = ensure_scratch_uav_slot(g, scratch_w, scratch_h) else {
        return false;
    };

    let params = SpecularAaRootParams {
        depth_slot,
        gb2_slot,
        scratch_slot,
        flags: 1,
        deadzone: DEFAULT_DEADZONE,
        strength: DEFAULT_STRENGTH,
        max_var: DEFAULT_MAX_VAR,
        min_smooth: DEFAULT_MIN_SMOOTH,
    };

    unsafe {
        // 1. Synchronize CS_2GBufFixupAndClearTemp writes to u_gb2 (and prior frame scratch reads)
        emit_global_uav_barrier(cl7);

        // 2. Pass 1: Read t_depth + u_gb2, write filtered smoothness to R8_UNORM scratch
        cl.SetComputeRootSignature(&pipes.rs);
        cl.SetPipelineState(&pipes.pso_compute);
        cl.SetComputeRoot32BitConstants(0, 8, (&params as *const SpecularAaRootParams).cast(), 0);
        cl.Dispatch(groups_x, groups_y, 1);

        // 3. Synchronize scratch writes + u_gb2 reads before in-place u_gb2.x merge
        emit_global_uav_barrier(cl7);

        // 4. Pass 2: Merge reduced smoothness into u_gb2.x (leaving u_gb2.yzw bit-exact)
        cl.SetPipelineState(&pipes.pso_apply);
        cl.Dispatch(groups_x, groups_y, 1);
    }

    let n = HIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 {
        safety::log_line(&format!(
            "[SpecularAA] first hit: groups=({groups_x}x{groups_y}) scratch={scratch_w}x{scratch_h} depth_slot={depth_slot} gb2_slot={gb2_slot} scratch_slot={scratch_slot} deadzone={DEFAULT_DEADZONE:.2} strength={DEFAULT_STRENGTH:.2}"
        ));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_params_layout_matches_8_dwords() {
        assert_eq!(std::mem::size_of::<SpecularAaRootParams>(), 32);
    }

    #[test]
    fn embedded_dxil_blobs_have_dxbc_magic() {
        assert!(internal_shaders::CS_SPECULAR_AA_COMPUTE.starts_with(b"DXBC"));
        assert!(internal_shaders::CS_SPECULAR_AA_APPLY.starts_with(b"DXBC"));
    }
}
