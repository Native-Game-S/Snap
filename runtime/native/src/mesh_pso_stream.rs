//! Shared Native D3D12 Graphics / Mesh Pipeline State Stream Builders.
//!
//! Single source of truth compiled into `tools/pso_prewarm` (and matching RAGE `0x0086f090` +
//! `r2_10_patches.rs::emit_stream_fixup_stub` byte-for-byte in `runtime/native`).
//! Uses 56-byte `D3D12_DEPTH_STENCIL_DESC1` (subobject tag `21` = `DEPTH_STENCIL1`, 64 B slot)
//! and explicit `PRIMITIVE_TOPOLOGY (14) = TRIANGLE (3)` for Mesh PSOs (OI-007).

use std::ffi::c_void;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BLEND_DESC, D3D12_DEPTH_STENCIL_DESC1, D3D12_INPUT_LAYOUT_DESC,
    D3D12_PIPELINE_STATE_STREAM_DESC, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC,
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE, D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH,
    D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT, D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
    D3D12_RASTERIZER_DESC, D3D12_RT_FORMAT_ARRAY, D3D12_SHADER_BYTECODE,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjRootSig {
    pub kind: u32,
    pub _pad: u32,
    pub rs: *mut c_void,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjBytecode {
    pub kind: u32,
    pub _pad: u32,
    pub bc: D3D12_SHADER_BYTECODE,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjBlend {
    pub kind: u32,
    pub blend: D3D12_BLEND_DESC,
    pub _pad: u32,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjU32 {
    pub kind: u32,
    pub val: u32,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjRast {
    pub kind: u32,
    pub rast: D3D12_RASTERIZER_DESC,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjDepthStencil1 {
    pub kind: u32,
    pub ds: D3D12_DEPTH_STENCIL_DESC1,
    pub _pad: u32,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjInputLayout {
    pub kind: u32,
    pub _pad: u32,
    pub il: D3D12_INPUT_LAYOUT_DESC,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjRtFormats {
    pub kind: u32,
    pub rts: D3D12_RT_FORMAT_ARRAY,
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct PsoSubobjSampleDesc {
    pub kind: u32,
    pub sd: DXGI_SAMPLE_DESC,
    pub _pad: u32,
}

/// Compact Mesh/Amplification PSO stream (568 / 592 / 616 B with optional AS/PS).
/// Fixed-layout struct holds AS + MS + PS (616 B); callers omitting AS/PS should use
/// `MeshPsoStream::to_compact_bytes`.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct MeshPsoStream {
    pub root_sig: PsoSubobjRootSig,
    pub as_stage: PsoSubobjBytecode,
    pub ms_stage: PsoSubobjBytecode,
    pub ps_stage: PsoSubobjBytecode,
    pub blend: PsoSubobjBlend,
    pub sample_mask: PsoSubobjU32,
    pub rast: PsoSubobjRast,
    pub ds: PsoSubobjDepthStencil1,
    pub topo: PsoSubobjU32,
    pub rt_formats: PsoSubobjRtFormats,
    pub dsv_format: PsoSubobjU32,
    pub sample_desc: PsoSubobjSampleDesc,
}

/// Full Graphics PSO stream matching RAGE `0x0086f090` (`0x2b0` = 688 B) byte-for-byte.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct GfxPsoStream {
    pub root_sig: PsoSubobjRootSig,       // 0x000
    pub vs_stage: PsoSubobjBytecode,      // 0x010
    pub ps_stage: PsoSubobjBytecode,      // 0x028
    pub ds_stage: PsoSubobjBytecode,      // 0x040
    pub hs_stage: PsoSubobjBytecode,      // 0x058
    pub gs_stage: PsoSubobjBytecode,      // 0x070
    pub blend: PsoSubobjBlend,            // 0x088
    pub sample_mask: PsoSubobjU32,        // 0x1d8
    pub rast: PsoSubobjRast,              // 0x1e0
    pub ds: PsoSubobjDepthStencil1,       // 0x210
    pub sample_desc: PsoSubobjSampleDesc, // 0x250
    pub il: PsoSubobjInputLayout,         // 0x260
    pub topo: PsoSubobjU32,               // 0x278
    pub rt_formats: PsoSubobjRtFormats,   // 0x280
    pub dsv_format: PsoSubobjU32,         // 0x2a8
}

const _: () = assert!(std::mem::size_of::<PsoSubobjRootSig>() == 16);
const _: () = assert!(std::mem::size_of::<PsoSubobjBytecode>() == 24);
const _: () = assert!(std::mem::size_of::<PsoSubobjBlend>() == 336);
const _: () = assert!(std::mem::size_of::<PsoSubobjU32>() == 8);
const _: () = assert!(std::mem::size_of::<PsoSubobjRast>() == 48);
const _: () = assert!(std::mem::size_of::<D3D12_DEPTH_STENCIL_DESC1>() == 56);
const _: () = assert!(std::mem::size_of::<PsoSubobjDepthStencil1>() == 64);
const _: () = assert!(std::mem::size_of::<PsoSubobjInputLayout>() == 24);
const _: () = assert!(std::mem::size_of::<PsoSubobjRtFormats>() == 40);
const _: () = assert!(std::mem::size_of::<PsoSubobjSampleDesc>() == 16);
const _: () = assert!(std::mem::size_of::<MeshPsoStream>() == 616);
const _: () = assert!(std::mem::size_of::<GfxPsoStream>() == 0x2b0);
const _: () = assert!(std::mem::offset_of!(GfxPsoStream, blend) == 0x088);
const _: () = assert!(std::mem::offset_of!(GfxPsoStream, ds) == 0x210);
const _: () = assert!(std::mem::offset_of!(GfxPsoStream, sample_desc) == 0x250);
const _: () = assert!(std::mem::offset_of!(GfxPsoStream, il) == 0x260);
const _: () = assert!(std::mem::offset_of!(GfxPsoStream, topo) == 0x278);
const _: () = assert!(std::mem::offset_of!(GfxPsoStream, rt_formats) == 0x280);
const _: () = assert!(std::mem::offset_of!(GfxPsoStream, dsv_format) == 0x2a8);

#[inline]
pub fn primitive_topology_u32(topology_type: u32) -> u32 {
    let t = match topology_type {
        1 => D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT,
        2 => D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE,
        4 => D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH,
        _ => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
    };
    t.0 as u32
}

pub struct MeshPsoBuildArgs {
    pub root_sig_raw: *mut c_void,
    pub as_bc: D3D12_SHADER_BYTECODE,
    pub ms_bc: D3D12_SHADER_BYTECODE,
    pub ps_bc: D3D12_SHADER_BYTECODE,
    pub blend: D3D12_BLEND_DESC,
    pub sample_mask: u32,
    pub rasterizer: D3D12_RASTERIZER_DESC,
    pub depth_stencil: D3D12_DEPTH_STENCIL_DESC1,
    pub topology_type: u32,
    pub rtv_formats: [DXGI_FORMAT; 8],
    pub num_rtvs: u32,
    pub dsv_format: DXGI_FORMAT,
    pub sample_count: u32,
    pub sample_quality: u32,
}

impl MeshPsoStream {
    #[inline]
    pub fn new(a: MeshPsoBuildArgs) -> Self {
        Self {
            root_sig: PsoSubobjRootSig {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE.0 as u32,
                _pad: 0,
                rs: a.root_sig_raw,
            },
            as_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_AS.0 as u32,
                _pad: 0,
                bc: a.as_bc,
            },
            ms_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS.0 as u32,
                _pad: 0,
                bc: a.ms_bc,
            },
            ps_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS.0 as u32,
                _pad: 0,
                bc: a.ps_bc,
            },
            blend: PsoSubobjBlend {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND.0 as u32,
                blend: a.blend,
                _pad: 0,
            },
            sample_mask: PsoSubobjU32 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK.0 as u32,
                val: a.sample_mask,
            },
            rast: PsoSubobjRast {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER.0 as u32,
                rast: a.rasterizer,
            },
            ds: PsoSubobjDepthStencil1 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1.0 as u32,
                ds: a.depth_stencil,
                _pad: 0,
            },
            topo: PsoSubobjU32 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY.0 as u32,
                val: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE.0 as u32,
            },
            rt_formats: PsoSubobjRtFormats {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS.0 as u32,
                rts: D3D12_RT_FORMAT_ARRAY {
                    RTFormats: a.rtv_formats,
                    NumRenderTargets: a.num_rtvs.min(8),
                },
            },
            dsv_format: PsoSubobjU32 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT.0 as u32,
                val: a.dsv_format.0 as u32,
            },
            sample_desc: PsoSubobjSampleDesc {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC.0 as u32,
                sd: DXGI_SAMPLE_DESC {
                    Count: a.sample_count.max(1),
                    Quality: a.sample_quality,
                },
                _pad: 0,
            },
        }
    }

    #[inline]
    pub fn write_compact(&self, out: &mut [u8; 616]) -> usize {
        let mut cur = 0usize;
        macro_rules! push_obj {
            ($field:expr) => {{
                let sz = std::mem::size_of_val(&$field);
                let src = unsafe { std::slice::from_raw_parts((&raw const $field).cast::<u8>(), sz) };
                out[cur..cur + sz].copy_from_slice(src);
                cur += sz;
            }};
        }
        push_obj!(self.root_sig);
        if !self.as_stage.bc.pShaderBytecode.is_null() && self.as_stage.bc.BytecodeLength > 0 {
            push_obj!(self.as_stage);
        }
        push_obj!(self.ms_stage);
        if !self.ps_stage.bc.pShaderBytecode.is_null() && self.ps_stage.bc.BytecodeLength > 0 {
            push_obj!(self.ps_stage);
        }
        push_obj!(self.blend);
        push_obj!(self.sample_mask);
        push_obj!(self.rast);
        push_obj!(self.ds);
        push_obj!(self.topo);
        push_obj!(self.rt_formats);
        push_obj!(self.dsv_format);
        push_obj!(self.sample_desc);
        cur
    }

    #[inline]
    pub fn stream_desc(&self) -> D3D12_PIPELINE_STATE_STREAM_DESC {
        D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: std::mem::size_of::<Self>(),
            pPipelineStateSubobjectStream: (self as *const Self).cast_mut().cast(),
        }
    }
}

pub struct GfxPsoBuildArgs {
    pub root_sig_raw: *mut c_void,
    pub vs_bc: D3D12_SHADER_BYTECODE,
    pub ps_bc: D3D12_SHADER_BYTECODE,
    pub ds_bc: D3D12_SHADER_BYTECODE,
    pub hs_bc: D3D12_SHADER_BYTECODE,
    pub gs_bc: D3D12_SHADER_BYTECODE,
    pub blend: D3D12_BLEND_DESC,
    pub sample_mask: u32,
    pub rasterizer: D3D12_RASTERIZER_DESC,
    pub depth_stencil: D3D12_DEPTH_STENCIL_DESC1,
    pub input_layout: D3D12_INPUT_LAYOUT_DESC,
    pub topology_type: u32,
    pub rtv_formats: [DXGI_FORMAT; 8],
    pub num_rtvs: u32,
    pub dsv_format: DXGI_FORMAT,
    pub sample_count: u32,
    pub sample_quality: u32,
}

impl GfxPsoStream {
    #[inline]
    pub fn new(a: GfxPsoBuildArgs) -> Self {
        Self {
            root_sig: PsoSubobjRootSig {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE.0 as u32,
                _pad: 0,
                rs: a.root_sig_raw,
            },
            vs_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS.0 as u32,
                _pad: 0,
                bc: a.vs_bc,
            },
            ps_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS.0 as u32,
                _pad: 0,
                bc: a.ps_bc,
            },
            ds_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DS.0 as u32,
                _pad: 0,
                bc: a.ds_bc,
            },
            hs_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_HS.0 as u32,
                _pad: 0,
                bc: a.hs_bc,
            },
            gs_stage: PsoSubobjBytecode {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS.0 as u32,
                _pad: 0,
                bc: a.gs_bc,
            },
            blend: PsoSubobjBlend {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND.0 as u32,
                blend: a.blend,
                _pad: 0,
            },
            sample_mask: PsoSubobjU32 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK.0 as u32,
                val: a.sample_mask,
            },
            rast: PsoSubobjRast {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER.0 as u32,
                rast: a.rasterizer,
            },
            ds: PsoSubobjDepthStencil1 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1.0 as u32,
                ds: a.depth_stencil,
                _pad: 0,
            },
            sample_desc: PsoSubobjSampleDesc {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC.0 as u32,
                sd: DXGI_SAMPLE_DESC {
                    Count: a.sample_count.max(1),
                    Quality: a.sample_quality,
                },
                _pad: 0,
            },
            il: PsoSubobjInputLayout {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT.0 as u32,
                _pad: 0,
                il: a.input_layout,
            },
            topo: PsoSubobjU32 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY.0 as u32,
                val: primitive_topology_u32(a.topology_type),
            },
            rt_formats: PsoSubobjRtFormats {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS.0 as u32,
                rts: D3D12_RT_FORMAT_ARRAY {
                    RTFormats: a.rtv_formats,
                    NumRenderTargets: a.num_rtvs.min(8),
                },
            },
            dsv_format: PsoSubobjU32 {
                kind: D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT.0 as u32,
                val: a.dsv_format.0 as u32,
            },
        }
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                (self as *const Self).cast::<u8>(),
                std::mem::size_of::<Self>(),
            )
        }
    }

    #[inline]
    pub fn stream_desc(&self) -> D3D12_PIPELINE_STATE_STREAM_DESC {
        D3D12_PIPELINE_STATE_STREAM_DESC {
            SizeInBytes: std::mem::size_of::<Self>(),
            pPipelineStateSubobjectStream: (self as *const Self).cast_mut().cast(),
        }
    }
}
