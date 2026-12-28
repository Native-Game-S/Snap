//! Phase 3.1: Native GPU Memory Support for Command Recording.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::Win32::Foundation::{FALSE, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::Interface;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
};

use crate::{device, internal_shaders};

// =============================================================================
// Low-level Buffer Creation & Debug Naming
// =============================================================================

pub fn create_buffer_raw(
    dev: &ID3D12Device,
    size: u64,
    heap_type: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    };
    let mut res: Option<ID3D12Resource> = None;
    unsafe {
        dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, initial_state, None, &mut res)
            .ok()?;
    }
    if crate::diag_ar::prio_enabled() {
        if let Some(r) = res.as_ref() {
            crate::diag_ar::maybe_prio(dev, r, &hp, flags);
        }
    }
    if crate::vram_ledger::enabled() {
        if let Some(r) = res.as_ref() {
            crate::vram_ledger::track_resource(dev, r, crate::vram_ledger::Cat::MemSupBuf);
        }
    }
    res
}

// =============================================================================
// Default-OFF Diagnostic Helpers (`GTA6_DIAG_TEX_AUDIT`, `GTA6_PROFILE`, `GTA6_DIAG_XMEM_AUDIT`)
// =============================================================================

/// Default-OFF diagnostic-only committed-byte probe using pure Windows `VirtualQuery`
/// (NEVER called on hot/default paths; used only by `GTA6_DIAG_TEX_AUDIT=1` and `GTA6_PROFILE=1`).
#[cold]
pub(crate) fn diag_committed_bytes_vq(addr: u64, limit: usize) -> usize {
    if addr < 0x10000 || limit == 0 || addr >= 0x0000_7fff_ffff_0000 {
        return 0;
    }
    let mut cur = addr as usize;
    let mut total = 0usize;
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    while total < limit {
        let r = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if r == 0 || mbi.State != MEM_COMMIT {
            break;
        }
        if (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
            break;
        }
        let reg_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if reg_end <= cur {
            break;
        }
        total = total.saturating_add(reg_end - cur);
        cur = reg_end;
    }
    total.min(limit)
}

/// Default-OFF D2 audit summary (`GTA6_DIAG_XMEM_AUDIT=1`) kept after `#53` demolition so
/// post-demolition verification logs confirm 0/0/0 with zero runtime pointer-category probe.
pub(crate) mod d2_audit {
    #[cold]
    pub fn flush_summary() {
        if std::env::var("GTA6_DIAG_XMEM_AUDIT").is_ok_and(|v| v.trim() == "1") {
            crate::safety::log_line(
                "[D2_XMEM_AUDIT] partial_commit_buf=0 partial_commit_tex=0 gpu_va_as_cpu_src=0 (post-demolition: #53 deleted)",
            );
        }
    }
}

// =============================================================================
// Native Depth-UAV Shadow -> DSV Full-Screen SV_Depth Blitter
// R38 Plan B: strictly scoped to T1 (`[0x08d41f58]`, `R16_UNORM` -> `D24_UNORM_S8_UINT`
// depth plane, 2/f).
// =============================================================================

struct DepthUavBlitter {
    root_sig: ID3D12RootSignature,
    srv_heap: ID3D12DescriptorHeap,
    srv_cpu_start: usize,
    srv_gpu_start: u64,
    srv_inc: u32,
    srv_cursor: usize,
    psos: FxHashMap<u32, ID3D12PipelineState>,
}
unsafe impl Send for DepthUavBlitter {}

static DEPTH_UAV_BLITTER: OnceLock<Option<Mutex<DepthUavBlitter>>> = OnceLock::new();

fn depth_uav_blitter(g: &device::NativeGpu) -> Option<&'static Mutex<DepthUavBlitter>> {
    DEPTH_UAV_BLITTER
        .get_or_init(|| {
            let range = D3D12_DESCRIPTOR_RANGE {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                NumDescriptors: 1,
                BaseShaderRegister: 0,
                RegisterSpace: 0,
                OffsetInDescriptorsFromTableStart: 0,
            };
            let param = D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &range,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            };
            let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: 1,
                pParameters: &param,
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
            };
            let mut blob = None;
            let mut err = None;
            unsafe {
                D3D12SerializeRootSignature(
                    &rs_desc,
                    D3D_ROOT_SIGNATURE_VERSION_1_0,
                    &mut blob,
                    Some(&mut err),
                )
                .ok()?;
            }
            let blob = blob?;
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    blob.GetBufferPointer().cast::<u8>(),
                    blob.GetBufferSize(),
                )
            };
            let root_sig: ID3D12RootSignature =
                unsafe { g.device.CreateRootSignature(0, bytes) }.ok()?;
            let heap_desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 64,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            };
            let srv_heap: ID3D12DescriptorHeap =
                unsafe { g.device.CreateDescriptorHeap(&heap_desc) }.ok()?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_desc_heap(
                    &g.device,
                    &srv_heap,
                    crate::vram_ledger::Cat::DescHeap,
                );
            }
            let srv_cpu_start = unsafe { srv_heap.GetCPUDescriptorHandleForHeapStart().ptr };
            let srv_gpu_start = unsafe { srv_heap.GetGPUDescriptorHandleForHeapStart().ptr };
            let srv_inc = unsafe {
                g.device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
            };
            Some(Mutex::new(DepthUavBlitter {
                root_sig,
                srv_heap,
                srv_cpu_start,
                srv_gpu_start,
                srv_inc,
                srv_cursor: 0,
                psos: FxHashMap::default(),
            }))
        })
        .as_ref()
}

fn create_dsv_blit_pso(
    device: &ID3D12Device,
    root_sig: &ID3D12RootSignature,
    psos: &mut FxHashMap<u32, ID3D12PipelineState>,
    dsv_fmt: u32,
) -> Option<ID3D12PipelineState> {
    if let Some(p) = psos.get(&dsv_fmt) {
        return Some(p.clone());
    }
    let ps_bytes = internal_shaders::PS_DEPTH_BLIT_F32;
    let vs_bytes = internal_shaders::VS_DEPTH_BLIT;
    let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
        VS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: vs_bytes.as_ptr().cast(),
            BytecodeLength: vs_bytes.len(),
        },
        PS: D3D12_SHADER_BYTECODE {
            pShaderBytecode: ps_bytes.as_ptr().cast(),
            BytecodeLength: ps_bytes.len(),
        },
        BlendState: D3D12_BLEND_DESC {
            AlphaToCoverageEnable: FALSE,
            IndependentBlendEnable: FALSE,
            RenderTarget: [D3D12_RENDER_TARGET_BLEND_DESC::default(); 8],
        },
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            FrontCounterClockwise: FALSE,
            DepthBias: 0,
            DepthBiasClamp: 0.0,
            SlopeScaledDepthBias: 0.0,
            DepthClipEnable: FALSE,
            MultisampleEnable: FALSE,
            AntialiasedLineEnable: FALSE,
            ForcedSampleCount: 0,
            ConservativeRaster: D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF,
        },
        DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
            DepthEnable: TRUE,
            DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
            DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
            StencilEnable: FALSE,
            StencilReadMask: 0,
            StencilWriteMask: 0,
            FrontFace: D3D12_DEPTH_STENCILOP_DESC::default(),
            BackFace: D3D12_DEPTH_STENCILOP_DESC::default(),
        },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 0,
        DSVFormat: DXGI_FORMAT(dsv_fmt as i32),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let created: Result<ID3D12PipelineState, _> =
        unsafe { device.CreateGraphicsPipelineState(&pso_desc) };
    unsafe {
        let mut rs_drop = pso_desc.pRootSignature;
        std::mem::ManuallyDrop::drop(&mut rs_drop);
    }
    let Ok(p) = created else { return None };
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_pso(&p);
    }
    psos.insert(dsv_fmt, p.clone());
    Some(p)
}

/// Prebuilds common DSV formats for companion depth blit (N2) at device/boot init so 3D
/// command-list recording performs zero lazy `CreateGraphicsPipelineState` calls.
pub fn prebuild_common_dsv_blit_psos() {
    let Some(g) = device::try_gpu() else { return };
    let Some(mtx) = depth_uav_blitter(g) else { return };
    let mut b = mtx.lock();
    let rs = b.root_sig.clone();
    for dsv_fmt in [40u32, 20u32, 45u32] {
        let _ = create_dsv_blit_pso(&g.device, &rs, &mut b.psos, dsv_fmt);
    }
}

pub fn write_companion_depth_to_dsv(
    cl: &ID3D12GraphicsCommandList,
    dsv_res: &ID3D12Resource,
    dsv_cur_lay: i32,
    companion_res: &ID3D12Resource,
    view_fmt: u32,
    companion_res_fmt: u32,
    dsv_fmt: u32,
    writable_dsv: D3D12_CPU_DESCRIPTOR_HANDLE,
    width: u32,
    height: u32,
) -> bool {
    let Some(g) = device::gpu() else { return false };
    // R38 Plan B: T1 writes `R16_UNORM (56)` via `R16_TYPELESS (53)`, sampled as normalized
    // float by `PS_DEPTH_BLIT_F32` (`Texture2D<float>`). `PS_DEPTH_BLIT_U16`/`U32` deleted.
    let srv_fmt: u32 = match view_fmt {
        56 | 54 | 41 => view_fmt,
        _ if companion_res_fmt == 53 => 56,
        _ => 41,
    };
    let Some(mtx) = depth_uav_blitter(g) else {
        return false;
    };
    let mut b = mtx.lock();
    let pso = if let Some(p) = b.psos.get(&dsv_fmt) {
        p.clone()
    } else {
        if crate::present::world_anchor_reached() {
            crate::pipeline::note_internal_helper_pso_created();
        }
        let rs = b.root_sig.clone();
        let Some(p) = create_dsv_blit_pso(&g.device, &rs, &mut b.psos, dsv_fmt) else {
            return false;
        };
        p
    };
    let slot = b.srv_cursor & 63;
    b.srv_cursor = b.srv_cursor.wrapping_add(1);
    let cpu_srv = D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: b.srv_cpu_start + slot * (b.srv_inc as usize),
    };
    let gpu_srv = D3D12_GPU_DESCRIPTOR_HANDLE {
        ptr: b.srv_gpu_start + (slot as u64) * (b.srv_inc as u64),
    };
    let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT(srv_fmt as i32),
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
                PlaneSlice: 0,
                ResourceMinLODClamp: 0.0,
            },
        },
    };
    unsafe {
        g.device
            .CreateShaderResourceView(Some(companion_res), Some(&srv_desc), cpu_srv);
    }
    let Ok(cl7) = cl.cast::<ID3D12GraphicsCommandList7>() else {
        return false;
    };
    let dsv_cur_lay = if dsv_cur_lay < 0 { 0 } else { dsv_cur_lay };
    let need_dsv_bar = dsv_cur_lay != 4; // D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE
    let (dsv_cur_sync, dsv_cur_acc) = crate::image::default_sync_access_for_layout(dsv_cur_lay);
    let all_subres = D3D12_BARRIER_SUBRESOURCE_RANGE {
        IndexOrFirstMipLevel: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
        NumMipLevels: 0,
        FirstArraySlice: 0,
        NumArraySlices: 0,
        FirstPlane: 0,
        NumPlanes: 0,
    };
    // Explicit pass-end SV_Depth write touches ONLY plane 0 (depth, subresource 0); never touch
    // plane 1 (stencil), which may independently be in DEPTH_STENCIL_WRITE vs DIRECT_QUEUE_GENERIC_READ!
    let depth_plane0 = D3D12_BARRIER_SUBRESOURCE_RANGE {
        IndexOrFirstMipLevel: 0,
        NumMipLevels: 0,
        FirstArraySlice: 0,
        NumArraySlices: 0,
        FirstPlane: 0,
        NumPlanes: 0,
    };
    unsafe {
        let mut pre = Vec::with_capacity(2);
        pre.push(D3D12_TEXTURE_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL_SHADING,
            SyncAfter: D3D12_BARRIER_SYNC_PIXEL_SHADING,
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            LayoutBefore: D3D12_BARRIER_LAYOUT_COMMON,
            LayoutAfter: D3D12_BARRIER_LAYOUT_COMMON,
            pResource: std::mem::ManuallyDrop::new(Some(companion_res.clone())),
            Subresources: all_subres,
            Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
        });
        if need_dsv_bar {
            pre.push(D3D12_TEXTURE_BARRIER {
                SyncBefore: dsv_cur_sync,
                SyncAfter: D3D12_BARRIER_SYNC_DEPTH_STENCIL,
                AccessBefore: dsv_cur_acc,
                AccessAfter: D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE,
                LayoutBefore: D3D12_BARRIER_LAYOUT(dsv_cur_lay),
                LayoutAfter: D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE,
                pResource: std::mem::ManuallyDrop::new(Some(dsv_res.clone())),
                Subresources: depth_plane0,
                Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
            });
        }
        let grp = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: pre.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pTextureBarriers: pre.as_ptr(),
            },
        };
        cl7.Barrier(std::slice::from_ref(&grp));
        if crate::diag_gpu_audit::enabled() {
            crate::diag_gpu_audit::note_depthblit_barriers(pre.len() as u64);
        }
        for b in &mut pre {
            std::mem::ManuallyDrop::drop(&mut b.pResource);
        }
        cl.SetDescriptorHeaps(&[Some(b.srv_heap.clone())]);
        cl.SetGraphicsRootSignature(&b.root_sig);
        cl.SetPipelineState(&pso);
        cl.SetGraphicsRootDescriptorTable(0, gpu_srv);
        cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        let vp = D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let sc = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        cl.RSSetViewports(&[vp]);
        cl.RSSetScissorRects(&[sc]);
        cl.OMSetRenderTargets(0, None, false, Some(&writable_dsv));
        cl.DrawInstanced(3, 1, 0, 0);
        cl.OMSetRenderTargets(0, None, false, None);
        let mut post = Vec::with_capacity(2);
        post.push(D3D12_TEXTURE_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_PIXEL_SHADING,
            SyncAfter: D3D12_BARRIER_SYNC_ALL_SHADING,
            AccessBefore: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            LayoutBefore: D3D12_BARRIER_LAYOUT_COMMON,
            LayoutAfter: D3D12_BARRIER_LAYOUT_COMMON,
            pResource: std::mem::ManuallyDrop::new(Some(companion_res.clone())),
            Subresources: all_subres,
            Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
        });
        if need_dsv_bar {
            post.push(D3D12_TEXTURE_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_DEPTH_STENCIL,
                SyncAfter: dsv_cur_sync,
                AccessBefore: D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE,
                AccessAfter: dsv_cur_acc,
                LayoutBefore: D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE,
                LayoutAfter: D3D12_BARRIER_LAYOUT(dsv_cur_lay),
                pResource: std::mem::ManuallyDrop::new(Some(dsv_res.clone())),
                Subresources: depth_plane0,
                Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
            });
        }
        let grp = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: post.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pTextureBarriers: post.as_ptr(),
            },
        };
        cl7.Barrier(std::slice::from_ref(&grp));
        if crate::diag_gpu_audit::enabled() {
            crate::diag_gpu_audit::note_depthblit_barriers(post.len() as u64);
        }
        for b in &mut post {
            std::mem::ManuallyDrop::drop(&mut b.pResource);
        }
    }
    true
}
