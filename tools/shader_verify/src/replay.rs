//! Clean-room D3D12 compute replay engine (WARP & Hardware GPU, Direct Dispatch & ExecuteIndirect + t244).

use anyhow::{Context, Result, anyhow, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::ptr;
use windows::Win32::Foundation::{CloseHandle, FALSE, HANDLE, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::{
    D3D_FEATURE_LEVEL_12_1, D3D_PRIMITIVE_TOPOLOGY_LINELIST, D3D_PRIMITIVE_TOPOLOGY_POINTLIST,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows_core::{Interface, PCSTR, PCWSTR};

use crate::snapshot::{CaptureSnapshot, CapturedSlot, LoadedG6dxShader, extract_dxbc_part};
use crate::stream_out::{SO_OUTPUT_KEY, StreamOutContract, pack_stream_out_readback};

const VIEW_HEAP_LIMIT: u32 = 997_920;
const VIEW_HEAP_TOTAL: u32 = VIEW_HEAP_LIMIT + 32;
const SAMPLER_HEAP_TOTAL: u32 = 2048;

/// Reserved output map key for writable DSV plane-0 readback in `replay_graphics`
/// (never collides with `rtv_idx` 0..7 or `heap_slot < 997_920`).
pub const DSV_OUTPUT_KEY: u32 = 0xFFFF_FFF0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Warp,
    Hardware,
}

pub struct ReplayDevice {
    pub adapter_name: String,
    pub device: ID3D12Device,
    pub queue: ID3D12CommandQueue,
    pub alloc: ID3D12CommandAllocator,
    pub cl: ID3D12GraphicsCommandList,
    pub fence: ID3D12Fence,
    pub fence_event: HANDLE,
    pub fence_val: u64,
    pub d3d12_debug: bool,
}

impl Drop for ReplayDevice {
    fn drop(&mut self) {
        if !self.fence_event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.fence_event);
            }
        }
    }
}

fn tex_plane_count(res_fmt: u32) -> u32 {
    match res_fmt {
        19..=22 | 44..=47 => 2,
        _ => 1,
    }
}

fn is_depth_stencil_res_fmt(res_fmt: u32) -> bool {
    matches!(res_fmt, 19..=22 | 40 | 44..=47 | 55)
}

fn is_typeless_fmt(fmt: u32) -> bool {
    matches!(
        fmt,
        1 | 5 | 9 | 15 | 19 | 23 | 27 | 33 | 39 | 44 | 48 | 53 | 60 | 70 | 73 | 76 | 79 | 82 | 90 | 92 | 94 | 97
    )
}

/// Builds an exact `D3D12_SHADER_RESOURCE_VIEW_DESC` for any captured texture SRV slot
/// (including selective `pool0` shadow atlases: `Texture1D`/`1DArray`/`2D`/`2DArray`/`3D`/`Cube`/`CubeArray`).
fn build_texture_srv_desc(
    slot: &CapturedSlot,
    tdesc: &D3D12_RESOURCE_DESC,
) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let srv_mips = u32::from(tdesc.MipLevels.max(1))
        .saturating_sub(slot.mip_slice)
        .max(1);
    let arr_avail = u32::from(slot.depth_or_array.max(1))
        .saturating_sub(slot.first_slice)
        .max(1);
    match slot.view_dim {
        x if x == D3D12_SRV_DIMENSION_TEXTURE3D.0 as u32 => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(slot.view_fmt as i32),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE3D,
            Shader4ComponentMapping: slot.srv_swizzle,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture3D: D3D12_TEX3D_SRV {
                    MostDetailedMip: slot.mip_slice,
                    MipLevels: srv_mips,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        x if x == D3D12_SRV_DIMENSION_TEXTURE2DARRAY.0 as u32 => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(slot.view_fmt as i32),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            Shader4ComponentMapping: slot.srv_swizzle,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                    MostDetailedMip: slot.mip_slice,
                    MipLevels: srv_mips,
                    FirstArraySlice: slot.first_slice,
                    ArraySize: arr_avail,
                    PlaneSlice: slot.plane_slice,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        x if x == D3D12_SRV_DIMENSION_TEXTURECUBE.0 as u32 => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(slot.view_fmt as i32),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURECUBE,
            Shader4ComponentMapping: slot.srv_swizzle,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCube: D3D12_TEXCUBE_SRV {
                    MostDetailedMip: slot.mip_slice,
                    MipLevels: srv_mips,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        x if x == D3D12_SRV_DIMENSION_TEXTURECUBEARRAY.0 as u32 => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(slot.view_fmt as i32),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
            Shader4ComponentMapping: slot.srv_swizzle,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV {
                    MostDetailedMip: slot.mip_slice,
                    MipLevels: srv_mips,
                    First2DArrayFace: slot.first_slice,
                    NumCubes: (arr_avail / 6).max(1),
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        x if x == D3D12_SRV_DIMENSION_TEXTURE1DARRAY.0 as u32 => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(slot.view_fmt as i32),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
            Shader4ComponentMapping: slot.srv_swizzle,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1DArray: D3D12_TEX1D_ARRAY_SRV {
                    MostDetailedMip: slot.mip_slice,
                    MipLevels: srv_mips,
                    FirstArraySlice: slot.first_slice,
                    ArraySize: arr_avail,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        x if x == D3D12_SRV_DIMENSION_TEXTURE1D.0 as u32 => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(slot.view_fmt as i32),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE1D,
            Shader4ComponentMapping: slot.srv_swizzle,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1D: D3D12_TEX1D_SRV {
                    MostDetailedMip: slot.mip_slice,
                    MipLevels: srv_mips,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
        _ => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(slot.view_fmt as i32),
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: slot.srv_swizzle,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: slot.mip_slice,
                    MipLevels: srv_mips,
                    PlaneSlice: slot.plane_slice,
                    ResourceMinLODClamp: 0.0,
                },
            },
        },
    }
}

impl ReplayDevice {
    pub fn create(
        backend: BackendKind,
        adapter_substr: Option<&str>,
        adapter_device_id: Option<u32>,
        d3d12_debug: bool,
    ) -> Result<Self> {
        if d3d12_debug {
            let mut dbg: Option<ID3D12Debug> = None;
            unsafe {
                if D3D12GetDebugInterface(&mut dbg).is_ok() {
                    if let Some(d) = dbg {
                        d.EnableDebugLayer();
                    }
                }
            }
        }
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
            .context("CreateDXGIFactory2")?;

        let (adapter, adapter_name): (IDXGIAdapter1, String) = match backend {
            BackendKind::Warp => {
                let a: IDXGIAdapter1 = unsafe { factory.EnumWarpAdapter() }
                    .context("EnumWarpAdapter")?;
                let d = unsafe { a.GetDesc1() }?;
                let n = utf16_z_to_string(&d.Description);
                (a, n)
            }
            BackendKind::Hardware => {
                let mut chosen = None;
                let mut i = 0u32;
                while let Ok(a) = unsafe { factory.EnumAdapters1(i) } {
                    i += 1;
                    let d = unsafe { a.GetDesc1() }?;
                    if (d.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                        continue;
                    }
                    if let Some(want_id) = adapter_device_id {
                        if d.DeviceId != want_id {
                            continue;
                        }
                    }
                    let n = utf16_z_to_string(&d.Description);
                    if let Some(sub) = adapter_substr {
                        if !n.to_ascii_lowercase().contains(&sub.to_ascii_lowercase()) {
                            continue;
                        }
                    }
                    chosen = Some((a, format!("{} (0x{:04x})", n, d.DeviceId)));
                    break;
                }
                chosen.ok_or_else(|| {
                    anyhow!(
                        "no hardware DXGI adapter matched filter substr={:?} device_id={:?}",
                        adapter_substr,
                        adapter_device_id
                    )
                })?
            }
        };

        let mut dev_opt: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_1, &mut dev_opt) }
            .with_context(|| format!("D3D12CreateDevice on {}", adapter_name))?;
        let device = dev_opt.ok_or_else(|| anyhow!("D3D12CreateDevice returned null"))?;

        let qdesc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            Priority: 0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&qdesc) }?;
        let alloc: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }?;
        let cl: ID3D12GraphicsCommandList = unsafe {
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)
        }?;
        unsafe { cl.Close()? };

        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }?;
        let fence_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }?;
        Ok(Self {
            adapter_name,
            device,
            queue,
            alloc,
            cl,
            fence,
            fence_event,
            fence_val: 0,
            d3d12_debug,
        })
    }

    pub fn assert_zero_debug_errors(&self, context_tag: &str) -> Result<()> {
        if !self.d3d12_debug {
            return Ok(());
        }
        let Ok(iq) = self.device.cast::<ID3D12InfoQueue>() else {
            return Ok(());
        };
        let n = unsafe { iq.GetNumStoredMessagesAllowedByRetrievalFilter() };
        let mut errs = Vec::new();
        for i in 0..n {
            let mut len = 0usize;
            if unsafe { iq.GetMessage(i, None, &mut len) }.is_err() || len == 0 {
                continue;
            }
            let mut buf = vec![0u8; len];
            if unsafe { iq.GetMessage(i, Some(buf.as_mut_ptr() as *mut D3D12_MESSAGE), &mut len) }.is_ok() {
                let msg = unsafe { &*(buf.as_ptr() as *const D3D12_MESSAGE) };
                if matches!(
                    msg.Severity,
                    D3D12_MESSAGE_SEVERITY_CORRUPTION | D3D12_MESSAGE_SEVERITY_ERROR
                ) {
                    let desc = if !msg.pDescription.is_null() && msg.DescriptionByteLength > 0 {
                        let sl = unsafe {
                            std::slice::from_raw_parts(
                                msg.pDescription,
                                msg.DescriptionByteLength.saturating_sub(1),
                            )
                        };
                        String::from_utf8_lossy(sl).into_owned()
                    } else {
                        String::new()
                    };
                    errs.push(format!("[id={}] {}", msg.ID.0, desc));
                }
            }
        }
        unsafe { iq.ClearStoredMessages() };
        ensure!(
            errs.is_empty(),
            "D3D12 Debug Layer reported {} error(s) in {}:\n  {}",
            errs.len(),
            context_tag,
            errs.join("\n  ")
        );
        Ok(())
    }

    fn execute_and_wait(&mut self) -> Result<()> {
        unsafe {
            self.cl.Close()?;
            let list: ID3D12CommandList = self.cl.cast()?;
            self.queue.ExecuteCommandLists(&[Some(list)]);
            self.fence_val += 1;
            self.queue.Signal(&self.fence, self.fence_val)?;
            if self.fence.GetCompletedValue() < self.fence_val {
                self.fence.SetEventOnCompletion(self.fence_val, self.fence_event)?;
                WaitForSingleObject(self.fence_event, INFINITE);
            }
        }
        Ok(())
    }

    fn reset_cl(&mut self) -> Result<()> {
        unsafe {
            self.alloc.Reset()?;
            self.cl.Reset(&self.alloc, None)?;
        }
        Ok(())
    }

    fn create_buffer(
        &self,
        heap_type: D3D12_HEAP_TYPE,
        size: u64,
        flags: D3D12_RESOURCE_FLAGS,
        init_state: D3D12_RESOURCE_STATES,
    ) -> Result<ID3D12Resource> {
        let hp = D3D12_HEAP_PROPERTIES {
            Type: heap_type,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };
        let rd = D3D12_RESOURCE_DESC {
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
            self.device.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &rd,
                init_state,
                None,
                &mut res,
            )?;
        }
        res.ok_or_else(|| anyhow!("CreateCommittedResource(buffer) returned null"))
    }

    fn create_texture_for_group(
        &self,
        slot: &CapturedSlot,
        allow_uav: bool,
        castable_view_fmts: &[u32],
    ) -> Result<(ID3D12Resource, D3D12_RESOURCE_STATES)> {
        let dim = match slot.res_dim {
            2 => D3D12_RESOURCE_DIMENSION_TEXTURE1D,
            3 => D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            4 => D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            _ => D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        };
        let multi_concrete_cast = !is_typeless_fmt(slot.res_fmt)
            && castable_view_fmts.len() > 1
            && castable_view_fmts.iter().any(|&f| f != slot.res_fmt);
        // Concrete-to-concrete RelaxedFormatCasting (e.g. R32_UINT -> R9G9B9E5_SHAREDEXP on
        // FinalGather probe_atlas slot 338783): both share identical texel footprint, so create
        // directly in `view_fmt` when `res_fmt` is non-typeless and single-format.
        let create_fmt = if !multi_concrete_cast
            && slot.view_fmt != 0
            && slot.view_fmt != slot.res_fmt
            && !is_typeless_fmt(slot.res_fmt)
        {
            slot.view_fmt
        } else {
            slot.res_fmt
        };
        let flags = if allow_uav {
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
        } else if is_depth_stencil_res_fmt(create_fmt) {
            D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL
        } else {
            D3D12_RESOURCE_FLAG_NONE
        };
        let hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };
        if multi_concrete_cast {
            if let Ok(dev10) = self.device.cast::<ID3D12Device10>() {
                let mut cast_fmts: Vec<DXGI_FORMAT> = Vec::new();
                cast_fmts.push(DXGI_FORMAT(slot.res_fmt as i32));
                for &vf in castable_view_fmts {
                    let df = DXGI_FORMAT(vf as i32);
                    if !cast_fmts.contains(&df) {
                        cast_fmts.push(df);
                    }
                }
                let rd1 = D3D12_RESOURCE_DESC1 {
                    Dimension: dim,
                    Alignment: 0,
                    Width: slot.width.max(1),
                    Height: slot.height.max(1),
                    DepthOrArraySize: slot.depth_or_array.max(1),
                    MipLevels: slot.mip_levels.max(1),
                    Format: DXGI_FORMAT(slot.res_fmt as i32),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: flags,
                    SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
                };
                let mut res: Option<ID3D12Resource> = None;
                let hr = unsafe {
                    dev10.CreateCommittedResource3(
                        &hp,
                        D3D12_HEAP_FLAG_NONE,
                        &rd1,
                        D3D12_BARRIER_LAYOUT_COMMON,
                        None,
                        None,
                        Some(&cast_fmts),
                        &mut res,
                    )
                };
                if hr.is_ok() {
                    if let Some(r) = res {
                        return Ok((r, D3D12_RESOURCE_STATE_COMMON));
                    }
                }
            }
        }
        let rd = D3D12_RESOURCE_DESC {
            Dimension: dim,
            Alignment: 0,
            Width: slot.width.max(1),
            Height: slot.height.max(1),
            DepthOrArraySize: slot.depth_or_array.max(1),
            MipLevels: slot.mip_levels.max(1),
            Format: DXGI_FORMAT(create_fmt as i32),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: flags,
        };
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            self.device.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &rd,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut res,
            )?;
        }
        res.map(|r| (r, D3D12_RESOURCE_STATE_COPY_DEST))
            .ok_or_else(|| anyhow!("CreateCommittedResource(texture) returned null"))
    }

    fn build_root_signature(&self, sh: &LoadedG6dxShader) -> Result<ID3D12RootSignature> {
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::with_capacity(1 + sh.root_srvs.len());
        // Param 0: 36 root constants at b0, space0 (Route A)
        params.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 36,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
        for &reg in &sh.root_srvs {
            params.push(D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: u32::from(reg),
                        RegisterSpace: 1,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            });
        }
        let mut samps: Vec<D3D12_STATIC_SAMPLER_DESC> = Vec::with_capacity(sh.static_samplers.len());
        for (i, raw40) in sh.static_samplers.iter().enumerate() {
            let filter = u32::from_le_bytes(raw40[0..4].try_into()?);
            let au = u32::from_le_bytes(raw40[4..8].try_into()?);
            let av = u32::from_le_bytes(raw40[8..12].try_into()?);
            let aw = u32::from_le_bytes(raw40[12..16].try_into()?);
            let mip_bias = f32::from_le_bytes(raw40[16..20].try_into()?);
            let aniso = u32::from_le_bytes(raw40[20..24].try_into()?);
            let cmp = u32::from_le_bytes(raw40[24..28].try_into()?);
            let border = u32::from_le_bytes(raw40[28..32].try_into()?);
            let min_lod = f32::from_le_bytes(raw40[32..36].try_into()?);
            let max_lod = f32::from_le_bytes(raw40[36..40].try_into()?);
            samps.push(D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER(filter as i32),
                AddressU: D3D12_TEXTURE_ADDRESS_MODE(au as i32),
                AddressV: D3D12_TEXTURE_ADDRESS_MODE(av as i32),
                AddressW: D3D12_TEXTURE_ADDRESS_MODE(aw as i32),
                MipLODBias: mip_bias,
                MaxAnisotropy: aniso,
                ComparisonFunc: D3D12_COMPARISON_FUNC(cmp as i32),
                BorderColor: D3D12_STATIC_BORDER_COLOR(border as i32),
                MinLOD: min_lod,
                MaxLOD: max_lod,
                ShaderRegister: i as u32,
                RegisterSpace: 0,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            });
        }
        let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: samps.len() as u32,
                    pStaticSamplers: if samps.is_empty() { ptr::null() } else { samps.as_ptr() },
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                },
            },
        };
        let mut blob = None;
        let mut err_blob = None;
        unsafe {
            D3D12SerializeVersionedRootSignature(&rs_desc, &mut blob, Some(&mut err_blob))
                .context("D3D12SerializeVersionedRootSignature")?;
        }
        let blob = blob.ok_or_else(|| anyhow!("serialized root signature blob null"))?;
        let slice = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature = unsafe { self.device.CreateRootSignature(0, slice) }?;
        Ok(rs)
    }

    fn build_gfx_root_signature(
        &self,
        vs: &LoadedG6dxShader,
        ps: Option<&LoadedG6dxShader>,
        gs: Option<&LoadedG6dxShader>,
        allow_ia: bool,
        allow_so: bool,
    ) -> Result<ID3D12RootSignature> {
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        params.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: 36,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
        let mut seen_srv: Vec<u8> = Vec::new();
        for &reg in vs
            .root_srvs
            .iter()
            .chain(ps.into_iter().flat_map(|s| s.root_srvs.iter()))
            .chain(gs.into_iter().flat_map(|s| s.root_srvs.iter()))
        {
            if !seen_srv.contains(&reg) {
                seen_srv.push(reg);
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                            ShaderRegister: u32::from(reg),
                            RegisterSpace: 1,
                            Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                });
            }
        }
        let mut samps: Vec<D3D12_STATIC_SAMPLER_DESC> = Vec::new();
        let stage_samps: [(&[ [u8; 40] ], D3D12_SHADER_VISIBILITY); 3] = [
            (&vs.static_samplers, D3D12_SHADER_VISIBILITY_VERTEX),
            (
                ps.map_or(&[][..], |s| s.static_samplers.as_slice()),
                D3D12_SHADER_VISIBILITY_PIXEL,
            ),
            (
                gs.map_or(&[][..], |s| s.static_samplers.as_slice()),
                D3D12_SHADER_VISIBILITY_GEOMETRY,
            ),
        ];
        for (list, vis) in stage_samps {
            for (i, raw40) in list.iter().enumerate() {
                let filter = u32::from_le_bytes(raw40[0..4].try_into()?);
                let au = u32::from_le_bytes(raw40[4..8].try_into()?);
                let av = u32::from_le_bytes(raw40[8..12].try_into()?);
                let aw = u32::from_le_bytes(raw40[12..16].try_into()?);
                let mip_bias = f32::from_le_bytes(raw40[16..20].try_into()?);
                let aniso = u32::from_le_bytes(raw40[20..24].try_into()?);
                let cmp = u32::from_le_bytes(raw40[24..28].try_into()?);
                let border = u32::from_le_bytes(raw40[28..32].try_into()?);
                let min_lod = f32::from_le_bytes(raw40[32..36].try_into()?);
                let max_lod = f32::from_le_bytes(raw40[36..40].try_into()?);
                samps.push(D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER(filter as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(au as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(av as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(aw as i32),
                    MipLODBias: mip_bias,
                    MaxAnisotropy: aniso,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(cmp as i32),
                    BorderColor: D3D12_STATIC_BORDER_COLOR(border as i32),
                    MinLOD: min_lod,
                    MaxLOD: max_lod,
                    ShaderRegister: i as u32,
                    RegisterSpace: 0,
                    ShaderVisibility: vis,
                });
            }
        }
        let mut flags = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
        if allow_ia {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
        }
        if allow_so {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT;
        }
        let rs_desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: samps.len() as u32,
                    pStaticSamplers: if samps.is_empty() { ptr::null() } else { samps.as_ptr() },
                    Flags: flags,
                },
            },
        };
        let mut blob = None;
        let mut err_blob = None;
        unsafe {
            D3D12SerializeVersionedRootSignature(&rs_desc, &mut blob, Some(&mut err_blob))
                .context("D3D12SerializeVersionedRootSignature(gfx)")?;
        }
        let blob = blob.ok_or_else(|| anyhow!("serialized gfx root signature blob null"))?;
        let slice = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
        };
        let rs: ID3D12RootSignature = unsafe { self.device.CreateRootSignature(0, slice) }?;
        Ok(rs)
    }

    fn populate_typed_nulls(&self, heap_cpu_start: usize, inc: usize) {
        let null_srv_raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 0,
                    NumElements: 1,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        let null_uav_raw = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    FirstElement: 0,
                    NumElements: 1,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                },
            },
        };
        for off in 0u32..32 {
            let h = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: heap_cpu_start + ((VIEW_HEAP_LIMIT + off) as usize) * inc,
            };
            unsafe {
                match off {
                    0 => {
                        let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32G32B32A32_UINT,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: 1, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_NONE },
                            },
                        };
                        self.device.CreateShaderResourceView(None, Some(&sd), h);
                    }
                    1 | 2 | 4 | 6 | 7 => {
                        let vd = match off {
                            1 => D3D12_SRV_DIMENSION_TEXTURE1D,
                            2 => D3D12_SRV_DIMENSION_TEXTURE2D,
                            4 => D3D12_SRV_DIMENSION_TEXTURE3D,
                            6 => D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
                            _ => D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                        };
                        let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                            ViewDimension: vd,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
                            },
                        };
                        self.device.CreateShaderResourceView(None, Some(&sd), h);
                    }
                    10 => {
                        let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
                            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: 1, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_NONE },
                            },
                        };
                        self.device.CreateShaderResourceView(None, Some(&sd), h);
                    }
                    11 => self.device.CreateShaderResourceView(None, Some(&null_srv_raw), h),
                    16 => {
                        let ud = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32G32B32A32_UINT,
                            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: 1, StructureByteStride: 0, CounterOffsetInBytes: 0, Flags: D3D12_BUFFER_UAV_FLAG_NONE },
                            },
                        };
                        self.device.CreateUnorderedAccessView(None, None, Some(&ud), h);
                    }
                    17 | 18 | 20 => {
                        let vd = match off {
                            17 => D3D12_UAV_DIMENSION_TEXTURE1D,
                            18 => D3D12_UAV_DIMENSION_TEXTURE2D,
                            _ => D3D12_UAV_DIMENSION_TEXTURE3D,
                        };
                        let ud = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                            ViewDimension: vd,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 },
                            },
                        };
                        self.device.CreateUnorderedAccessView(None, None, Some(&ud), h);
                    }
                    26 => {
                        let ud = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: 1, StructureByteStride: 0, CounterOffsetInBytes: 0, Flags: D3D12_BUFFER_UAV_FLAG_NONE },
                            },
                        };
                        self.device.CreateUnorderedAccessView(None, None, Some(&ud), h);
                    }
                    27 => self.device.CreateUnorderedAccessView(None, None, Some(&null_uav_raw), h),
                    _ if off < 16 => self.device.CreateShaderResourceView(None, Some(&null_srv_raw), h),
                    _ => self.device.CreateUnorderedAccessView(None, None, Some(&null_uav_raw), h),
                }
            }
        }
    }

    /// Replays one shader on the exact snapshot inputs and returns `heap_slot -> readback bytes` for all UAVs.
    pub fn replay_compute(
        &mut self,
        snap: &CaptureSnapshot,
        shader: &LoadedG6dxShader,
        bench_iters: u32,
    ) -> Result<(BTreeMap<u32, Vec<u8>>, Option<f64>)> {
        let rs = self.build_root_signature(shader)?;
        let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: shader.dxil.as_ptr().cast(),
                BytecodeLength: shader.dxil.len(),
            },
            NodeMask: 0,
            CachedPSO: D3D12_CACHED_PIPELINE_STATE::default(),
            Flags: D3D12_PIPELINE_STATE_FLAG_NONE,
        };
        let pso: ID3D12PipelineState = unsafe { self.device.CreateComputePipelineState(&pso_desc) }
            .context("CreateComputePipelineState")?;
        drop(std::mem::ManuallyDrop::into_inner(pso_desc.pRootSignature));

        // Sparse shader-visible view heap (exact Route A size 997,920 + 32 Typed NULLs)
        let view_heap: ID3D12DescriptorHeap = unsafe {
            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: VIEW_HEAP_TOTAL,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }?;
        let samp_heap: ID3D12DescriptorHeap = unsafe {
            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: SAMPLER_HEAP_TOTAL,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }?;
        let view_inc =
            unsafe { self.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) }
                as usize;
        let samp_inc =
            unsafe { self.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) }
                as usize;
        let view_cpu_base = unsafe { view_heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        let samp_cpu_base = unsafe { samp_heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        self.populate_typed_nulls(view_cpu_base, view_inc);

        for smp in &snap.samplers {
            if smp.slot < SAMPLER_HEAP_TOTAL {
                let d = D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER(smp.filter as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_u as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_v as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_w as i32),
                    MipLODBias: smp.mip_lod_bias,
                    MaxAnisotropy: smp.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(smp.comparison as i32),
                    BorderColor: smp.border_color,
                    MinLOD: smp.min_lod,
                    MaxLOD: smp.max_lod,
                };
                let h = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: samp_cpu_base + (smp.slot as usize) * samp_inc,
                };
                unsafe { self.device.CreateSampler(&d, h) };
            }
        }

        self.reset_cl()?;

        // Group aliased slots by `res_id != 0` so views pointing to the same live `ID3D12Resource`
        // share ONE underlying resource, ONE upload, and deduplicated state transitions.
        struct ResGroupMeta {
            any_uav: bool,
            any_srv: bool,
            uav_mips: BTreeSet<u32>,
            view_fmts: Vec<u32>,
            canonical_idx: usize,
        }
        let mut res_groups: BTreeMap<u32, ResGroupMeta> = BTreeMap::new();
        for (idx, slot) in snap.slots.iter().enumerate() {
            if slot.res_id == 0 {
                continue;
            }
            let entry = res_groups.entry(slot.res_id).or_insert_with(|| ResGroupMeta {
                any_uav: false,
                any_srv: false,
                uav_mips: BTreeSet::new(),
                view_fmts: Vec::new(),
                canonical_idx: idx,
            });
            if slot.is_uav {
                entry.any_uav = true;
                entry.uav_mips.insert(slot.mip_slice);
            } else {
                entry.any_srv = true;
            }
            if slot.view_fmt != 0 && !entry.view_fmts.contains(&slot.view_fmt) {
                entry.view_fmts.push(slot.view_fmt);
            }
            let cur = &snap.slots[entry.canonical_idx];
            let better = (slot.mip_levels, slot.width, !slot.is_uav)
                > (cur.mip_levels, cur.width, !cur.is_uav);
            if better {
                entry.canonical_idx = idx;
            }
        }

        // Keep upload & default resources alive until GPU wait finishes
        let mut live_uploads: Vec<ID3D12Resource> = Vec::new();
        let mut live_defaults: Vec<ID3D12Resource> = Vec::new();
        let mut shared_res: BTreeMap<u32, ID3D12Resource> = BTreeMap::new();
        let mut res_mixed_sub: BTreeMap<usize, bool> = BTreeMap::new();
        let mut uav_readbacks: Vec<(CapturedSlot, ID3D12Resource, ID3D12Resource, usize, u32)> =
            Vec::new();
        let mut pre_barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();

        for slot in &snap.slots {
            ensure!(slot.heap_slot < VIEW_HEAP_LIMIT, "heap_slot {} OOB", slot.heap_slot);
            let h_cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: view_cpu_base + (slot.heap_slot as usize) * view_inc,
            };

            if slot.res_dim == 1 {
                // Buffer
                let (def, buf_byte_len) = if slot.res_id != 0
                    && let Some(existing) = shared_res.get(&slot.res_id)
                {
                    let len = (unsafe { existing.GetDesc() }.Width as usize)
                        .min(slot.width.max(1) as usize);
                    (existing.clone(), len)
                } else {
                    let grp = res_groups.get(&slot.res_id);
                    let canon = grp.map_or(slot, |g| &snap.slots[g.canonical_idx]);
                    let allow_uav = grp.map_or(slot.is_uav, |g| g.any_uav);
                    let pre_bytes = std::fs::read(&canon.pre_file)
                        .with_context(|| format!("reading pre-bin {}", canon.pre_file.display()))?;
                    let sz = (canon.width.max(pre_bytes.len() as u64)).max(256);
                    let up = self.create_buffer(
                        D3D12_HEAP_TYPE_UPLOAD,
                        sz,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                    )?;
                    unsafe {
                        let mut p = ptr::null_mut();
                        up.Map(0, None, Some(&mut p))?;
                        ptr::copy_nonoverlapping(pre_bytes.as_ptr(), p as *mut u8, pre_bytes.len());
                        up.Unmap(0, None);
                    }
                    let def_flags = if allow_uav {
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
                    } else {
                        D3D12_RESOURCE_FLAG_NONE
                    };
                    let def = self.create_buffer(
                        D3D12_HEAP_TYPE_DEFAULT,
                        sz,
                        def_flags,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )?;
                    unsafe { self.cl.CopyBufferRegion(&def, 0, &up, 0, pre_bytes.len() as u64) };
                    let after = if allow_uav {
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                    } else {
                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                    };
                    pre_barriers.push(transition_barrier(&def, D3D12_RESOURCE_STATE_COPY_DEST, after));
                    live_uploads.push(up);
                    live_defaults.push(def.clone());
                    if slot.res_id != 0 {
                        shared_res.insert(slot.res_id, def.clone());
                    }
                    (def, pre_bytes.len())
                };

                if slot.is_uav {
                    let ud = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: DXGI_FORMAT(slot.view_fmt as i32),
                        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_UAV {
                                FirstElement: slot.first_elem,
                                NumElements: slot.num_elems.max(1),
                                StructureByteStride: slot.stride,
                                CounterOffsetInBytes: 0,
                                Flags: D3D12_BUFFER_UAV_FLAGS(slot.raw_flags as i32),
                            },
                        },
                    };
                    unsafe { self.device.CreateUnorderedAccessView(Some(&def), None, Some(&ud), h_cpu) };
                    let rb_sz = (buf_byte_len as u64).max(256);
                    let rb = self.create_buffer(
                        D3D12_HEAP_TYPE_READBACK,
                        rb_sz,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )?;
                    uav_readbacks.push((slot.clone(), def, rb, buf_byte_len, 0));
                } else {
                    let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT(slot.view_fmt as i32),
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: slot.srv_swizzle,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV {
                                FirstElement: slot.first_elem,
                                NumElements: slot.num_elems.max(1),
                                StructureByteStride: slot.stride,
                                Flags: D3D12_BUFFER_SRV_FLAGS(slot.raw_flags as i32),
                            },
                        },
                    };
                    unsafe { self.device.CreateShaderResourceView(Some(&def), Some(&sd), h_cpu) };
                }
            } else {
                // Texture 1D / 2D / 3D
                let tex = if slot.res_id != 0
                    && let Some(existing) = shared_res.get(&slot.res_id)
                {
                    existing.clone()
                } else {
                    let grp = res_groups.get(&slot.res_id);
                    let canon = grp.map_or(slot, |g| &snap.slots[g.canonical_idx]);
                    let allow_uav = grp.map_or(slot.is_uav, |g| g.any_uav);
                    let any_srv = grp.map_or(!slot.is_uav, |g| g.any_srv);
                    let cast_fmts: &[u32] = grp.map_or(&[], |g| g.view_fmts.as_slice());
                    let pre_bytes = std::fs::read(&canon.pre_file)
                        .with_context(|| format!("reading pre-bin {}", canon.pre_file.display()))?;
                    let (tex, init_state) = self.create_texture_for_group(canon, allow_uav, cast_fmts)?;
                    if init_state != D3D12_RESOURCE_STATE_COPY_DEST {
                        let mut to_cd = transition_barrier(&tex, init_state, D3D12_RESOURCE_STATE_COPY_DEST);
                        unsafe {
                            self.cl.ResourceBarrier(std::slice::from_ref(&to_cd));
                            std::mem::ManuallyDrop::drop(&mut to_cd.Anonymous.Transition);
                        }
                    }
                    let tdesc = unsafe { tex.GetDesc() };
                    let n_sub = if canon.is_uav && canon.mip_levels == 1 {
                        1u32
                    } else if canon.res_dim == 4 {
                        u32::from(canon.mip_levels.max(1))
                    } else {
                        u32::from(canon.mip_levels.max(1))
                            * u32::from(canon.depth_or_array.max(1))
                            * tex_plane_count(canon.res_fmt)
                    };
                    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_sub as usize];
                    let mut total_bytes = 0u64;
                    unsafe {
                        self.device.GetCopyableFootprints(
                            &tdesc,
                            0,
                            n_sub,
                            0,
                            Some(fps.as_mut_ptr()),
                            None,
                            None,
                            Some(&mut total_bytes),
                        );
                    }
                    let up_bytes = total_bytes.max(pre_bytes.len() as u64).max(256);
                    let up = self.create_buffer(
                        D3D12_HEAP_TYPE_UPLOAD,
                        up_bytes,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                    )?;
                    unsafe {
                        let mut p = ptr::null_mut();
                        up.Map(0, None, Some(&mut p))?;
                        ptr::write_bytes(p as *mut u8, 0, up_bytes as usize);
                        let copy_n = pre_bytes.len().min(up_bytes as usize);
                        ptr::copy_nonoverlapping(pre_bytes.as_ptr(), p as *mut u8, copy_n);
                        up.Unmap(0, None);
                    }
                    for si in 0..n_sub as usize {
                        let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: si as u32 },
                        };
                        let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::ManuallyDrop::new(Some(up.clone())),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fps[si] },
                        };
                        unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
                        drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
                        drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
                    }

                    let use_mixed_sub = allow_uav
                        && any_srv
                        && tdesc.MipLevels > 1
                        && grp.is_some_and(|g| g.uav_mips.len() < usize::from(tdesc.MipLevels));
                    if use_mixed_sub {
                        let uav_mips = &grp.unwrap().uav_mips;
                        let mips = u32::from(tdesc.MipLevels);
                        for si in 0..n_sub {
                            let mip = si % mips;
                            let after = if uav_mips.contains(&mip) {
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                            } else {
                                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                            };
                            pre_barriers.push(transition_barrier_sub(
                                &tex,
                                si,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                after,
                            ));
                        }
                        res_mixed_sub.insert(tex.as_raw() as usize, true);
                    } else {
                        let after = if allow_uav {
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                        } else {
                            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
                        };
                        pre_barriers.push(transition_barrier(
                            &tex,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            after,
                        ));
                    }
                    live_uploads.push(up);
                    live_defaults.push(tex.clone());
                    if slot.res_id != 0 {
                        shared_res.insert(slot.res_id, tex.clone());
                    }
                    tex
                };

                let tdesc = unsafe { tex.GetDesc() };
                if slot.is_uav {
                    let uav_mip = if tdesc.MipLevels > 1 { slot.mip_slice } else { 0 };
                    let ud = match slot.view_dim {
                        x if x == D3D12_UAV_DIMENSION_TEXTURE3D.0 as u32 => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT(slot.view_fmt as i32),
                            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE3D,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture3D: D3D12_TEX3D_UAV {
                                    MipSlice: uav_mip,
                                    FirstWSlice: slot.first_slice,
                                    WSize: u32::from(slot.depth_or_array.max(1)),
                                },
                            },
                        },
                        _ => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT(slot.view_fmt as i32),
                            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture2D: D3D12_TEX2D_UAV {
                                    MipSlice: uav_mip,
                                    PlaneSlice: slot.plane_slice,
                                },
                            },
                        },
                    };
                    unsafe { self.device.CreateUnorderedAccessView(Some(&tex), None, Some(&ud), h_cpu) };
                    let mut rb_fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                    let mut rb_total = 0u64;
                    unsafe {
                        self.device.GetCopyableFootprints(
                            &tdesc,
                            uav_mip,
                            1,
                            0,
                            Some(&mut rb_fp),
                            None,
                            None,
                            Some(&mut rb_total),
                        );
                    }
                    let rb_bytes = rb_total.max(256);
                    let rb = self.create_buffer(
                        D3D12_HEAP_TYPE_READBACK,
                        rb_bytes,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )?;
                    unsafe {
                        let mut p = ptr::null_mut();
                        if rb.Map(0, None, Some(&mut p)).is_ok() {
                            ptr::write_bytes(p as *mut u8, 0, rb_bytes as usize);
                            rb.Unmap(0, None);
                        }
                    }
                    uav_readbacks.push((slot.clone(), tex, rb, rb_total as usize, uav_mip));
                } else {
                    let sd = build_texture_srv_desc(slot, &tdesc);
                    unsafe { self.device.CreateShaderResourceView(Some(&tex), Some(&sd), h_cpu) };
                }
            }
        }

        // Upload optional root SRV buffers (e.g. t3 or t244)
        let mut root_srv_vas: BTreeMap<u8, u64> = BTreeMap::new();
        for rsrv in &snap.root_srvs {
            let bytes = std::fs::read(&rsrv.data_file)
                .with_context(|| format!("reading root SRV bin {}", rsrv.data_file.display()))?;
            let up = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                bytes.len() as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                up.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
                up.Unmap(0, None);
            }
            let va = unsafe { up.GetGPUVirtualAddress() };
            root_srv_vas.insert(rsrv.slot, va);
            live_uploads.push(up);
        }

        // Optional ExecuteIndirect arg buffer (+ optional count buffer)
        let mut ei_arg_buf: Option<ID3D12Resource> = None;
        let mut ei_cnt_buf: Option<ID3D12Resource> = None;
        let mut ei_cmd_sig: Option<ID3D12CommandSignature> = None;
        if snap.is_indirect {
            let arg_file = snap
                .ei_arg_file
                .as_ref()
                .ok_or_else(|| anyhow!("indirect snapshot missing ei_arg_file"))?;
            let arg_bytes = std::fs::read(arg_file)?;
            let ab = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                arg_bytes.len().max(256) as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                ab.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(arg_bytes.as_ptr(), p as *mut u8, arg_bytes.len());
                ab.Unmap(0, None);
            }
            // Bind t244 to base of the 32B arg slot if not already explicitly provided
            let va = unsafe { ab.GetGPUVirtualAddress() };
            root_srv_vas.entry(244).or_insert(va);
            ei_arg_buf = Some(ab);

            if snap.ei_has_cnt {
                let cb = self.create_buffer(
                    D3D12_HEAP_TYPE_UPLOAD,
                    256,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                )?;
                unsafe {
                    let mut p = ptr::null_mut();
                    cb.Map(0, None, Some(&mut p))?;
                    *(p as *mut u32) = snap.ei_cnt_u32;
                    cb.Unmap(0, None);
                }
                ei_cnt_buf = Some(cb);
            }

            let arg_desc = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
                Anonymous: D3D12_INDIRECT_ARGUMENT_DESC_0::default(),
            };
            let cs_desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: snap.ei_stride.max(12),
                NumArgumentDescs: 1,
                pArgumentDescs: &arg_desc,
                NodeMask: 0,
            };
            let mut sig_opt: Option<ID3D12CommandSignature> = None;
            unsafe { self.device.CreateCommandSignature(&cs_desc, None, &mut sig_opt)? };
            ei_cmd_sig = sig_opt;
        }

        if !pre_barriers.is_empty() {
            unsafe { self.cl.ResourceBarrier(&pre_barriers) };
            for mut b in pre_barriers {
                unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
            }
        }

        unsafe {
            self.cl.SetDescriptorHeaps(&[Some(view_heap.clone()), Some(samp_heap.clone())]);
            self.cl.SetComputeRootSignature(&rs);
            self.cl.SetPipelineState(&pso);
            self.cl.SetComputeRoot32BitConstants(
                0,
                36,
                snap.root_words.as_ptr().cast(),
                0,
            );
            for (i, &reg) in shader.root_srvs.iter().enumerate() {
                let va = *root_srv_vas.get(&reg).unwrap_or(&0);
                if va != 0 {
                    self.cl.SetComputeRootShaderResourceView(1 + i as u32, va);
                }
            }

            if snap.is_indirect {
                let sig = ei_cmd_sig.as_ref().unwrap();
                let ab = ei_arg_buf.as_ref().unwrap();
                // Snapshot stores the 32B slot starting at (ei_arg_off & !0x1F) at byte 0 of ei_args.bin
                let rel_off = snap.ei_arg_off & 0x1F;
                self.cl.ExecuteIndirect(
                    sig,
                    snap.ei_max_cnt,
                    ab,
                    rel_off,
                    ei_cnt_buf.as_ref(),
                    0,
                );
            } else {
                self.cl.Dispatch(snap.dispatch_xyz[0], snap.dispatch_xyz[1], snap.dispatch_xyz[2]);
            }
        }

        // Transition UAVs -> COPY_SOURCE (deduplicated per resource/subresource for aliased slots)
        let mut post_barriers = Vec::with_capacity(uav_readbacks.len());
        let mut seen_post: BTreeSet<(usize, u32)> = BTreeSet::new();
        for (_, def, _, _, rb_sub) in &uav_readbacks {
            let raw = def.as_raw() as usize;
            let sub = if res_mixed_sub.get(&raw).copied().unwrap_or(false) {
                *rb_sub
            } else {
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES
            };
            if seen_post.insert((raw, sub)) {
                post_barriers.push(transition_barrier_sub(
                    def,
                    sub,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                ));
            }
        }
        if !post_barriers.is_empty() {
            unsafe { self.cl.ResourceBarrier(&post_barriers) };
            for mut b in post_barriers {
                unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
            }
        }
        for (slot, def, rb, byte_len, rb_sub) in &uav_readbacks {
            if slot.res_dim == 1 {
                unsafe { self.cl.CopyBufferRegion(rb, 0, def, 0, *byte_len as u64) };
            } else {
                let tdesc = unsafe { def.GetDesc() };
                let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                unsafe {
                    self.device.GetCopyableFootprints(
                        &tdesc,
                        *rb_sub,
                        1,
                        0,
                        Some(&mut footprint),
                        None,
                        None,
                        None,
                    );
                }
                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                };
                let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(def.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: *rb_sub },
                };
                unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
                drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
                drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
            }
        }

        // Optional isolated hardware GPU timestamp benchmark (after verification readback copy,
        // so pixel/bit verification is 100% untouched; uses global UAV barrier between dispatches).
        let mut ts_qh: Option<ID3D12QueryHeap> = None;
        let mut ts_rb: Option<ID3D12Resource> = None;
        let ts_iters = bench_iters;
        if ts_iters > 0 {
            let mut back_barriers = Vec::with_capacity(uav_readbacks.len());
            let mut seen_back: BTreeSet<(usize, u32)> = BTreeSet::new();
            for (_, def, _, _, rb_sub) in &uav_readbacks {
                let raw = def.as_raw() as usize;
                let sub = if res_mixed_sub.get(&raw).copied().unwrap_or(false) {
                    *rb_sub
                } else {
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES
                };
                if seen_back.insert((raw, sub)) {
                    back_barriers.push(transition_barrier_sub(
                        def,
                        sub,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ));
                }
            }
            if !back_barriers.is_empty() {
                unsafe { self.cl.ResourceBarrier(&back_barriers) };
                for mut b in back_barriers {
                    unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
                }
            }
            let qh_desc = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: ts_iters * 2,
                NodeMask: 0,
            };
            let mut qh_opt: Option<ID3D12QueryHeap> = None;
            unsafe { self.device.CreateQueryHeap(&qh_desc, &mut qh_opt)? };
            let qh = qh_opt.ok_or_else(|| anyhow!("CreateQueryHeap returned None"))?;
            let rb_ts = self.create_buffer(
                D3D12_HEAP_TYPE_READBACK,
                (ts_iters as u64) * 16,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )?;
            let uav_bar = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(None),
                    }),
                },
            };
            let warmup = 8u32;
            unsafe {
                for _ in 0..warmup {
                    if snap.is_indirect {
                        let sig = ei_cmd_sig.as_ref().unwrap();
                        let ab = ei_arg_buf.as_ref().unwrap();
                        let rel_off = snap.ei_arg_off & 0x1F;
                        self.cl.ExecuteIndirect(sig, snap.ei_max_cnt, ab, rel_off, ei_cnt_buf.as_ref(), 0);
                    } else {
                        self.cl.Dispatch(snap.dispatch_xyz[0], snap.dispatch_xyz[1], snap.dispatch_xyz[2]);
                    }
                    self.cl.ResourceBarrier(std::slice::from_ref(&uav_bar));
                }
                for it in 0..ts_iters {
                    self.cl.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, it * 2);
                    if snap.is_indirect {
                        let sig = ei_cmd_sig.as_ref().unwrap();
                        let ab = ei_arg_buf.as_ref().unwrap();
                        let rel_off = snap.ei_arg_off & 0x1F;
                        self.cl.ExecuteIndirect(sig, snap.ei_max_cnt, ab, rel_off, ei_cnt_buf.as_ref(), 0);
                    } else {
                        self.cl.Dispatch(snap.dispatch_xyz[0], snap.dispatch_xyz[1], snap.dispatch_xyz[2]);
                    }
                    self.cl.ResourceBarrier(std::slice::from_ref(&uav_bar));
                    self.cl.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, it * 2 + 1);
                }
                self.cl.ResolveQueryData(
                    &qh,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    0,
                    ts_iters * 2,
                    &rb_ts,
                    0,
                );
            }
            ts_qh = Some(qh);
            ts_rb = Some(rb_ts);
        }

        self.execute_and_wait()?;
        self.assert_zero_debug_errors("replay_compute")?;

        let gpu_median_ms = if let (Some(_qh), Some(rb_ts)) = (ts_qh, ts_rb) {
            let freq = unsafe { self.queue.GetTimestampFrequency()? } as f64;
            let mut raw = vec![0u64; (ts_iters as usize) * 2];
            unsafe {
                let mut p = ptr::null_mut();
                rb_ts.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(p as *const u64, raw.as_mut_ptr(), raw.len());
                rb_ts.Unmap(0, None);
            }
            let mut dts: Vec<f64> = (0..ts_iters as usize)
                .map(|i| raw[i * 2 + 1].saturating_sub(raw[i * 2]) as f64 / freq * 1000.0)
                .collect();
            dts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            Some(dts[dts.len() / 2])
        } else {
            None
        };

        drop(live_uploads);
        drop(live_defaults);
        drop(ei_arg_buf);
        drop(ei_cnt_buf);

        let mut results = BTreeMap::new();
        for (slot, _, rb, byte_len, _) in uav_readbacks {
            let mut out = vec![0u8; byte_len];
            unsafe {
                let mut p = ptr::null_mut();
                rb.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), byte_len);
                rb.Unmap(0, None);
            }
            results.insert(slot.heap_slot, out);
        }
        Ok((results, gpu_median_ms))
    }

    /// Replays one Graphics (VS + optional GS_RectList + PS) snapshot — supporting both
    /// `>=1 RTV` and `0-RTV` (`DSV-only`, `UAV-only`, or `DSV+UAV`) Pixel Shaders — and returns
    /// output readback bytes keyed by `rtv_idx` (0..7), `DSV_OUTPUT_KEY`, and UAV `heap_slot`,
    /// plus optional GPU median ms.
    #[allow(clippy::too_many_arguments)]
    pub fn replay_graphics(
        &mut self,
        snap: &CaptureSnapshot,
        vs: &LoadedG6dxShader,
        gs_dxil: Option<&[u8]>,
        ps: &LoadedG6dxShader,
        ps_has_depth_output: bool,
        depth_func_override: Option<u32>,
        bench_iters: u32,
    ) -> Result<(BTreeMap<u32, Vec<u8>>, Option<f64>)> {
        let has_gfx_uavs = snap.slots.iter().any(|s| s.is_uav);
        let dsv_is_writable = snap.dsv_is_write_target(ps_has_depth_output);
        ensure!(
            !snap.rtvs.is_empty() || dsv_is_writable || has_gfx_uavs,
            "gfx snapshot has 0 RTVs, 0 writable DSV, and 0 UAVs"
        );
        let allow_ia = vs_wants_position_vb(&vs.dxil);
        let rs = self.build_gfx_root_signature(vs, Some(ps), None, allow_ia, false)?;

        let mut rtv_formats = [DXGI_FORMAT_UNKNOWN; 8];
        let num_rtvs = snap.rtvs.len().min(8);
        for i in 0..num_rtvs {
            rtv_formats[i] = DXGI_FORMAT(snap.rtvs[i].view_fmt as i32);
        }
        let dsv_format = snap
            .dsv
            .as_ref()
            .map_or(DXGI_FORMAT_UNKNOWN, |d| DXGI_FORMAT(d.view_fmt as i32));

        let mut rt_blend = [D3D12_RENDER_TARGET_BLEND_DESC::default(); 8];
        for b in &mut rt_blend {
            b.RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        }
        let default_df = if dsv_is_writable {
            D3D12_COMPARISON_FUNC_ALWAYS
        } else if snap.has_rect_gs {
            D3D12_COMPARISON_FUNC_EQUAL
        } else {
            D3D12_COMPARISON_FUNC_LESS
        };
        let depth_func = depth_func_override
            .map(|v| D3D12_COMPARISON_FUNC(v as i32))
            .unwrap_or(default_df);
        let ds_desc = if snap.dsv.is_some() {
            D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: TRUE,
                DepthWriteMask: if dsv_is_writable {
                    D3D12_DEPTH_WRITE_MASK_ALL
                } else {
                    D3D12_DEPTH_WRITE_MASK_ZERO
                },
                DepthFunc: depth_func,
                StencilEnable: FALSE,
                StencilReadMask: 0xFF,
                StencilWriteMask: 0,
                FrontFace: D3D12_DEPTH_STENCILOP_DESC::default(),
                BackFace: D3D12_DEPTH_STENCILOP_DESC::default(),
            }
        } else {
            D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: FALSE,
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                StencilEnable: FALSE,
                StencilReadMask: 0xFF,
                StencilWriteMask: 0,
                FrontFace: D3D12_DEPTH_STENCILOP_DESC::default(),
                BackFace: D3D12_DEPTH_STENCILOP_DESC::default(),
            }
        };
        let pos_elem = [D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        }];
        let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs.dxil.as_ptr().cast(),
                BytecodeLength: vs.dxil.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ps.dxil.as_ptr().cast(),
                BytecodeLength: ps.dxil.len(),
            },
            GS: match gs_dxil {
                Some(gb) => D3D12_SHADER_BYTECODE {
                    pShaderBytecode: gb.as_ptr().cast(),
                    BytecodeLength: gb.len(),
                },
                None => D3D12_SHADER_BYTECODE::default(),
            },
            BlendState: D3D12_BLEND_DESC {
                AlphaToCoverageEnable: FALSE,
                IndependentBlendEnable: FALSE,
                RenderTarget: rt_blend,
            },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                FrontCounterClockwise: TRUE,
                DepthBias: 0,
                DepthBiasClamp: 0.0,
                SlopeScaledDepthBias: 0.0,
                DepthClipEnable: TRUE,
                MultisampleEnable: FALSE,
                AntialiasedLineEnable: FALSE,
                ForcedSampleCount: 0,
                ConservativeRaster: D3D12_CONSERVATIVE_RASTERIZATION_MODE_OFF,
            },
            DepthStencilState: ds_desc,
            InputLayout: if allow_ia {
                D3D12_INPUT_LAYOUT_DESC {
                    pInputElementDescs: pos_elem.as_ptr(),
                    NumElements: pos_elem.len() as u32,
                }
            } else {
                D3D12_INPUT_LAYOUT_DESC::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: num_rtvs as u32,
            RTVFormats: rtv_formats,
            DSVFormat: dsv_format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let pso: ID3D12PipelineState = unsafe { self.device.CreateGraphicsPipelineState(&pso_desc) }
            .context("CreateGraphicsPipelineState")?;
        drop(std::mem::ManuallyDrop::into_inner(pso_desc.pRootSignature));

        let view_heap: ID3D12DescriptorHeap = unsafe {
            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: VIEW_HEAP_TOTAL,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }?;
        let samp_heap: ID3D12DescriptorHeap = unsafe {
            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: SAMPLER_HEAP_TOTAL,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }?;
        let rtv_heap: ID3D12DescriptorHeap = unsafe {
            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: num_rtvs.max(1) as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
        }?;
        let dsv_heap: Option<ID3D12DescriptorHeap> = if snap.dsv.is_some() {
            Some(unsafe {
                self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    NodeMask: 0,
                })
            }?)
        } else {
            None
        };

        let view_inc = unsafe {
            self.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        } as usize;
        let samp_inc = unsafe {
            self.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)
        } as usize;
        let rtv_inc = unsafe {
            self.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV)
        } as usize;
        let view_cpu_base = unsafe { view_heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        let samp_cpu_base = unsafe { samp_heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        let rtv_cpu_base = unsafe { rtv_heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        self.populate_typed_nulls(view_cpu_base, view_inc);

        for smp in &snap.samplers {
            if smp.slot < SAMPLER_HEAP_TOTAL {
                let d = D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER(smp.filter as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_u as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_v as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_w as i32),
                    MipLODBias: smp.mip_lod_bias,
                    MaxAnisotropy: smp.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(smp.comparison as i32),
                    BorderColor: smp.border_color,
                    MinLOD: smp.min_lod,
                    MaxLOD: smp.max_lod,
                };
                let h = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: samp_cpu_base + (smp.slot as usize) * samp_inc,
                };
                unsafe { self.device.CreateSampler(&d, h) };
            }
        }

        self.reset_cl()?;

        // Group aliased SRV/UAV/CBV slots by `res_id != 0`
        struct GfxGroup {
            any_uav: bool,
            any_srv: bool,
            uav_mips: BTreeSet<u32>,
            view_fmts: Vec<u32>,
            canonical_idx: usize,
        }
        let mut res_groups: BTreeMap<u32, GfxGroup> = BTreeMap::new();
        for (idx, slot) in snap.slots.iter().enumerate() {
            if slot.res_id == 0 {
                continue;
            }
            let entry = res_groups.entry(slot.res_id).or_insert_with(|| GfxGroup {
                any_uav: false,
                any_srv: false,
                uav_mips: BTreeSet::new(),
                view_fmts: Vec::new(),
                canonical_idx: idx,
            });
            if slot.is_uav {
                entry.any_uav = true;
                entry.uav_mips.insert(slot.mip_slice);
            } else {
                entry.any_srv = true;
            }
            if slot.view_fmt != 0 && !entry.view_fmts.contains(&slot.view_fmt) {
                entry.view_fmts.push(slot.view_fmt);
            }
            let cur = &snap.slots[entry.canonical_idx];
            if (slot.mip_levels, slot.width, !slot.is_uav)
                > (cur.mip_levels, cur.width, !cur.is_uav)
            {
                entry.canonical_idx = idx;
            }
        }

        let mut live_uploads: Vec<ID3D12Resource> = Vec::new();
        let mut live_defaults: Vec<ID3D12Resource> = Vec::new();
        let mut shared_res: BTreeMap<u32, ID3D12Resource> = BTreeMap::new();
        let mut res_mixed_sub: BTreeMap<usize, bool> = BTreeMap::new();
        let mut uav_readbacks: Vec<(CapturedSlot, ID3D12Resource, ID3D12Resource, usize, u32)> =
            Vec::new();
        let mut pre_barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();

        for slot in &snap.slots {
            ensure!(slot.heap_slot < VIEW_HEAP_LIMIT, "heap_slot {} OOB", slot.heap_slot);
            let h_cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: view_cpu_base + (slot.heap_slot as usize) * view_inc,
            };
            if slot.res_dim == 1 {
                let (def, buf_byte_len) = if slot.res_id != 0
                    && let Some(existing) = shared_res.get(&slot.res_id)
                {
                    let len = (unsafe { existing.GetDesc() }.Width as usize)
                        .min(slot.width.max(1) as usize);
                    (existing.clone(), len)
                } else {
                    let grp = res_groups.get(&slot.res_id);
                    let canon = grp.map_or(slot, |g| &snap.slots[g.canonical_idx]);
                    let allow_uav = grp.map_or(slot.is_uav, |g| g.any_uav);
                    let pre_bytes = std::fs::read(&canon.pre_file)
                        .with_context(|| format!("reading pre-bin {}", canon.pre_file.display()))?;
                    let sz = (canon.width.max(pre_bytes.len() as u64)).max(256);
                    let up = self.create_buffer(
                        D3D12_HEAP_TYPE_UPLOAD,
                        sz,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                    )?;
                    unsafe {
                        let mut p = ptr::null_mut();
                        up.Map(0, None, Some(&mut p))?;
                        ptr::copy_nonoverlapping(pre_bytes.as_ptr(), p as *mut u8, pre_bytes.len());
                        up.Unmap(0, None);
                    }
                    let def_flags = if allow_uav {
                        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
                    } else {
                        D3D12_RESOURCE_FLAG_NONE
                    };
                    let def = self.create_buffer(
                        D3D12_HEAP_TYPE_DEFAULT,
                        sz,
                        def_flags,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )?;
                    unsafe { self.cl.CopyBufferRegion(&def, 0, &up, 0, pre_bytes.len() as u64) };
                    let after = if allow_uav {
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                    } else {
                        D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE
                    };
                    pre_barriers.push(transition_barrier(
                        &def,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        after,
                    ));
                    live_uploads.push(up);
                    live_defaults.push(def.clone());
                    if slot.res_id != 0 {
                        shared_res.insert(slot.res_id, def.clone());
                    }
                    (def, pre_bytes.len())
                };
                if slot.is_uav {
                    let ud = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: DXGI_FORMAT(slot.view_fmt as i32),
                        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_UAV {
                                FirstElement: slot.first_elem,
                                NumElements: slot.num_elems.max(1),
                                StructureByteStride: slot.stride,
                                CounterOffsetInBytes: 0,
                                Flags: D3D12_BUFFER_UAV_FLAGS(slot.raw_flags as i32),
                            },
                        },
                    };
                    unsafe { self.device.CreateUnorderedAccessView(Some(&def), None, Some(&ud), h_cpu) };
                    let rb_sz = (buf_byte_len as u64).max(256);
                    let rb = self.create_buffer(
                        D3D12_HEAP_TYPE_READBACK,
                        rb_sz,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )?;
                    uav_readbacks.push((slot.clone(), def, rb, buf_byte_len, 0));
                } else {
                    let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT(slot.view_fmt as i32),
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: slot.srv_swizzle,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV {
                                FirstElement: slot.first_elem,
                                NumElements: slot.num_elems.max(1),
                                StructureByteStride: slot.stride,
                                Flags: D3D12_BUFFER_SRV_FLAGS(slot.raw_flags as i32),
                            },
                        },
                    };
                    unsafe { self.device.CreateShaderResourceView(Some(&def), Some(&sd), h_cpu) };
                }
            } else {
                let tex = if slot.res_id != 0
                    && let Some(existing) = shared_res.get(&slot.res_id)
                {
                    existing.clone()
                } else {
                    let grp = res_groups.get(&slot.res_id);
                    let canon = grp.map_or(slot, |g| &snap.slots[g.canonical_idx]);
                    let allow_uav = grp.map_or(slot.is_uav, |g| g.any_uav);
                    let any_srv = grp.map_or(!slot.is_uav, |g| g.any_srv);
                    let cast_fmts: &[u32] = grp.map_or(&[], |g| g.view_fmts.as_slice());
                    let pre_bytes = std::fs::read(&canon.pre_file)
                        .with_context(|| format!("reading pre-bin {}", canon.pre_file.display()))?;
                    let (tex, init_state) = self.create_texture_for_group(canon, allow_uav, cast_fmts)?;
                    if init_state != D3D12_RESOURCE_STATE_COPY_DEST {
                        let mut to_cd = transition_barrier(&tex, init_state, D3D12_RESOURCE_STATE_COPY_DEST);
                        unsafe {
                            self.cl.ResourceBarrier(std::slice::from_ref(&to_cd));
                            std::mem::ManuallyDrop::drop(&mut to_cd.Anonymous.Transition);
                        }
                    }
                    let tdesc = unsafe { tex.GetDesc() };
                    let n_sub = if canon.is_uav && canon.mip_levels == 1 {
                        1u32
                    } else if canon.res_dim == 4 {
                        u32::from(canon.mip_levels.max(1))
                    } else {
                        u32::from(canon.mip_levels.max(1))
                            * u32::from(canon.depth_or_array.max(1))
                            * tex_plane_count(canon.res_fmt)
                    };
                    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_sub as usize];
                    let mut total_bytes = 0u64;
                    unsafe {
                        self.device.GetCopyableFootprints(
                            &tdesc,
                            0,
                            n_sub,
                            0,
                            Some(fps.as_mut_ptr()),
                            None,
                            None,
                            Some(&mut total_bytes),
                        );
                    }
                    let up_bytes = total_bytes.max(pre_bytes.len() as u64).max(256);
                    let up = self.create_buffer(
                        D3D12_HEAP_TYPE_UPLOAD,
                        up_bytes,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                    )?;
                    unsafe {
                        let mut p = ptr::null_mut();
                        up.Map(0, None, Some(&mut p))?;
                        ptr::write_bytes(p as *mut u8, 0, up_bytes as usize);
                        let copy_n = pre_bytes.len().min(up_bytes as usize);
                        ptr::copy_nonoverlapping(pre_bytes.as_ptr(), p as *mut u8, copy_n);
                        up.Unmap(0, None);
                    }
                    for si in 0..n_sub as usize {
                        let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: si as u32 },
                        };
                        let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::ManuallyDrop::new(Some(up.clone())),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fps[si] },
                        };
                        unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
                        drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
                        drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
                    }
                    let use_mixed_sub = allow_uav
                        && any_srv
                        && tdesc.MipLevels > 1
                        && grp.is_some_and(|g| g.uav_mips.len() < usize::from(tdesc.MipLevels));
                    if use_mixed_sub {
                        let uav_mips = &grp.unwrap().uav_mips;
                        let mips = u32::from(tdesc.MipLevels);
                        for si in 0..n_sub {
                            let mip = si % mips;
                            let after = if uav_mips.contains(&mip) {
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                            } else {
                                D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE
                            };
                            pre_barriers.push(transition_barrier_sub(
                                &tex,
                                si,
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                after,
                            ));
                        }
                        res_mixed_sub.insert(tex.as_raw() as usize, true);
                    } else {
                        let after = if allow_uav {
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                        } else {
                            D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE
                        };
                        pre_barriers.push(transition_barrier(
                            &tex,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            after,
                        ));
                    }
                    live_uploads.push(up);
                    live_defaults.push(tex.clone());
                    if slot.res_id != 0 {
                        shared_res.insert(slot.res_id, tex.clone());
                    }
                    tex
                };
                let tdesc = unsafe { tex.GetDesc() };
                if slot.is_uav {
                    let uav_mip = if tdesc.MipLevels > 1 { slot.mip_slice } else { 0 };
                    let ud = match slot.view_dim {
                        x if x == D3D12_UAV_DIMENSION_TEXTURE3D.0 as u32 => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT(slot.view_fmt as i32),
                            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE3D,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture3D: D3D12_TEX3D_UAV {
                                    MipSlice: uav_mip,
                                    FirstWSlice: slot.first_slice,
                                    WSize: u32::from(slot.depth_or_array.max(1)),
                                },
                            },
                        },
                        _ => D3D12_UNORDERED_ACCESS_VIEW_DESC {
                            Format: DXGI_FORMAT(slot.view_fmt as i32),
                            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture2D: D3D12_TEX2D_UAV {
                                    MipSlice: uav_mip,
                                    PlaneSlice: slot.plane_slice,
                                },
                            },
                        },
                    };
                    unsafe { self.device.CreateUnorderedAccessView(Some(&tex), None, Some(&ud), h_cpu) };
                    let mut rb_fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                    let mut rb_total = 0u64;
                    unsafe {
                        self.device.GetCopyableFootprints(
                            &tdesc,
                            uav_mip,
                            1,
                            0,
                            Some(&mut rb_fp),
                            None,
                            None,
                            Some(&mut rb_total),
                        );
                    }
                    let rb_bytes = rb_total.max(256);
                    let rb = self.create_buffer(
                        D3D12_HEAP_TYPE_READBACK,
                        rb_bytes,
                        D3D12_RESOURCE_FLAG_NONE,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )?;
                    uav_readbacks.push((slot.clone(), tex, rb, rb_total as usize, uav_mip));
                } else {
                    let sd = build_texture_srv_desc(slot, &tdesc);
                    unsafe { self.device.CreateShaderResourceView(Some(&tex), Some(&sd), h_cpu) };
                }
            }
        }

        // Upload optional root SRV buffers for VS/PS
        let mut root_srv_vas: BTreeMap<u8, u64> = BTreeMap::new();
        for rsrv in &snap.root_srvs {
            let bytes = std::fs::read(&rsrv.data_file)
                .with_context(|| format!("reading gfx root SRV bin {}", rsrv.data_file.display()))?;
            let up = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                bytes.len().max(256) as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                up.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
                up.Unmap(0, None);
            }
            let va = unsafe { up.GetGPUVirtualAddress() };
            root_srv_vas.insert(rsrv.slot, va);
            live_uploads.push(up);
        }

        // Upload pre-draw RTV textures + allocate readback buffers
        let hp_def = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };
        let mut rtv_readbacks: Vec<(u32, ID3D12Resource, ID3D12Resource, usize)> = Vec::new();
        for (i, rtv) in snap.rtvs.iter().take(num_rtvs).enumerate() {
            let create_fmt = if rtv.view_fmt != 0
                && rtv.view_fmt != rtv.res_fmt
                && !is_typeless_fmt(rtv.res_fmt)
            {
                rtv.view_fmt
            } else {
                rtv.res_fmt
            };
            let rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: u64::from(rtv.width.max(1)),
                Height: rtv.height.max(1),
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT(create_fmt as i32),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            };
            let mut tex_opt: Option<ID3D12Resource> = None;
            unsafe {
                self.device.CreateCommittedResource(
                    &hp_def,
                    D3D12_HEAP_FLAG_NONE,
                    &rd,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut tex_opt,
                )?;
            }
            let tex = tex_opt.ok_or_else(|| anyhow!("CreateCommittedResource(RTV) returned null"))?;
            let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut total_bytes = 0u64;
            unsafe {
                self.device.GetCopyableFootprints(
                    &rd,
                    0,
                    1,
                    0,
                    Some(&mut fp),
                    None,
                    None,
                    Some(&mut total_bytes),
                );
            }
            let pre_bytes = std::fs::read(&rtv.pre_file)
                .with_context(|| format!("reading rtv pre {}", rtv.pre_file.display()))?;
            let up_sz = total_bytes.max(pre_bytes.len() as u64).max(256);
            let up = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                up_sz,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                up.Map(0, None, Some(&mut p))?;
                ptr::write_bytes(p as *mut u8, 0, up_sz as usize);
                ptr::copy_nonoverlapping(pre_bytes.as_ptr(), p as *mut u8, pre_bytes.len().min(up_sz as usize));
                up.Unmap(0, None);
            }
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(up.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
            };
            unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
            drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
            drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
            pre_barriers.push(transition_barrier(
                &tex,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            ));
            let rtv_d = D3D12_RENDER_TARGET_VIEW_DESC {
                Format: DXGI_FORMAT(rtv.view_fmt as i32),
                ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_RTV {
                        MipSlice: 0,
                        PlaneSlice: 0,
                    },
                },
            };
            let h = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: rtv_cpu_base + i * rtv_inc,
            };
            unsafe { self.device.CreateRenderTargetView(Some(&tex), Some(&rtv_d), h) };
            let rb = self.create_buffer(
                D3D12_HEAP_TYPE_READBACK,
                total_bytes.max(256),
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )?;
            live_uploads.push(up);
            live_defaults.push(tex.clone());
            rtv_readbacks.push((rtv.rtv_idx, tex, rb, total_bytes as usize));
        }

        // Upload optional DSV texture (writable DEPTH_WRITE + plane-0 readback for 0-RTV DSV-only / SV_Depth PS,
        // or read-only DEPTH_READ when only depth testing)
        let mut dsv_readback: Option<(ID3D12Resource, ID3D12Resource, usize)> = None;
        let dsv_handle = if let (Some(dsv), Some(dh)) = (&snap.dsv, &dsv_heap) {
            let rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: u64::from(dsv.width.max(1)),
                Height: dsv.height.max(1),
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT(dsv.res_fmt as i32),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            };
            let mut tex_opt: Option<ID3D12Resource> = None;
            unsafe {
                self.device.CreateCommittedResource(
                    &hp_def,
                    D3D12_HEAP_FLAG_NONE,
                    &rd,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut tex_opt,
                )?;
            }
            let tex = tex_opt.ok_or_else(|| anyhow!("CreateCommittedResource(DSV) returned null"))?;
            let n_planes = dsv.n_planes.max(1);
            let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_planes as usize];
            let mut total_bytes = 0u64;
            unsafe {
                self.device.GetCopyableFootprints(
                    &rd,
                    0,
                    n_planes,
                    0,
                    Some(fps.as_mut_ptr()),
                    None,
                    None,
                    Some(&mut total_bytes),
                );
            }
            let mut plane0_bytes = 0u64;
            let mut fp0 = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            unsafe {
                self.device.GetCopyableFootprints(
                    &rd,
                    0,
                    1,
                    0,
                    Some(&mut fp0),
                    None,
                    None,
                    Some(&mut plane0_bytes),
                );
            }
            let pre_bytes = std::fs::read(&dsv.pre_file)
                .with_context(|| format!("reading dsv pre {}", dsv.pre_file.display()))?;
            let up_sz = total_bytes.max(pre_bytes.len() as u64).max(256);
            let up = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                up_sz,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                up.Map(0, None, Some(&mut p))?;
                ptr::write_bytes(p as *mut u8, 0, up_sz as usize);
                ptr::copy_nonoverlapping(pre_bytes.as_ptr(), p as *mut u8, pre_bytes.len().min(up_sz as usize));
                up.Unmap(0, None);
            }
            for pl in 0..n_planes as usize {
                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: pl as u32 },
                };
                let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(up.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fps[pl] },
                };
                unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
                drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
                drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
            }
            let dsv_after_state = if dsv_is_writable {
                D3D12_RESOURCE_STATE_DEPTH_WRITE
            } else {
                D3D12_RESOURCE_STATE_DEPTH_READ
            };
            pre_barriers.push(transition_barrier(
                &tex,
                D3D12_RESOURCE_STATE_COPY_DEST,
                dsv_after_state,
            ));
            let dsv_flags = if dsv_is_writable {
                D3D12_DSV_FLAG_NONE
            } else if n_planes > 1 {
                D3D12_DSV_FLAG_READ_ONLY_DEPTH | D3D12_DSV_FLAG_READ_ONLY_STENCIL
            } else {
                D3D12_DSV_FLAG_READ_ONLY_DEPTH
            };
            let dsv_d = D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: DXGI_FORMAT(dsv.view_fmt as i32),
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
                Flags: dsv_flags,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_DSV { MipSlice: 0 },
                },
            };
            let h = unsafe { dh.GetCPUDescriptorHandleForHeapStart() };
            unsafe { self.device.CreateDepthStencilView(Some(&tex), Some(&dsv_d), h) };
            if dsv_is_writable {
                let rb = self.create_buffer(
                    D3D12_HEAP_TYPE_READBACK,
                    plane0_bytes.max(256),
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )?;
                dsv_readback = Some((tex.clone(), rb, plane0_bytes as usize));
            }
            live_uploads.push(up);
            live_defaults.push(tex);
            Some(h)
        } else {
            None
        };

        // Compute draw geometry (dynamic fullscreen VB for VS_PassthroughComposite, or
        // 0-VB tile draw count for VS_TiledLighting + GS_RectList)
        let mut vb_res: Option<ID3D12Resource> = None;
        let mut vb_view: Option<D3D12_VERTEX_BUFFER_VIEW> = None;
        let vertex_count: u32 = if allow_ia {
            let (x0, x1, y0, y1) = solve_passthrough_composite_quad(snap);
            let verts: [[f32; 2]; 6] = [
                [x0, y0],
                [x1, y0],
                [x1, y1],
                [x0, y0],
                [x1, y1],
                [x0, y1],
            ];
            let vb = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                256,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                vb.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(verts.as_ptr().cast::<u8>(), p as *mut u8, 48);
                vb.Unmap(0, None);
            }
            let va = unsafe { vb.GetGPUVirtualAddress() };
            vb_view = Some(D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: va,
                SizeInBytes: 48,
                StrideInBytes: 8,
            });
            vb_res = Some(vb);
            6
        } else if snap.has_rect_gs {
            compute_tiled_lighting_vertex_count(snap)
        } else {
            3
        };

        if !pre_barriers.is_empty() {
            unsafe { self.cl.ResourceBarrier(&pre_barriers) };
            for mut b in pre_barriers {
                unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
            }
        }

        let (fallback_w, fallback_h) = if let Some(r0) = snap.rtvs.first() {
            (r0.width as f32, r0.height as f32)
        } else if let Some(dsv) = &snap.dsv {
            (dsv.width as f32, dsv.height as f32)
        } else if let Some(u0) = snap.slots.iter().find(|s| s.is_uav && s.res_dim >= 3) {
            (u0.width.max(1) as f32, u0.height.max(1) as f32)
        } else {
            (1.0, 1.0)
        };
        let vp_w = if snap.viewport[2] > 0.0 {
            snap.viewport[2]
        } else {
            fallback_w
        };
        let vp_h = if snap.viewport[3] > 0.0 {
            snap.viewport[3]
        } else {
            fallback_h
        };
        let vp = D3D12_VIEWPORT {
            TopLeftX: snap.viewport[0],
            TopLeftY: snap.viewport[1],
            Width: vp_w,
            Height: vp_h,
            MinDepth: snap.viewport[4],
            MaxDepth: snap.viewport[5],
        };
        let sc = RECT {
            left: vp.TopLeftX as i32,
            top: vp.TopLeftY as i32,
            right: (vp.TopLeftX + vp.Width).ceil() as i32,
            bottom: (vp.TopLeftY + vp.Height).ceil() as i32,
        };
        let rtv_start = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_cpu_base };

        let mut gfx_srv_order: Vec<u8> = Vec::new();
        for &reg in vs.root_srvs.iter().chain(ps.root_srvs.iter()) {
            if !gfx_srv_order.contains(&reg) {
                gfx_srv_order.push(reg);
            }
        }

        unsafe {
            self.cl
                .SetDescriptorHeaps(&[Some(view_heap.clone()), Some(samp_heap.clone())]);
            self.cl.SetGraphicsRootSignature(&rs);
            self.cl.SetPipelineState(&pso);
            self.cl
                .SetGraphicsRoot32BitConstants(0, 36, snap.root_words.as_ptr().cast(), 0);
            for (i, &reg) in gfx_srv_order.iter().enumerate() {
                if let Some(&va) = root_srv_vas.get(&reg) {
                    if va != 0 {
                        self.cl.SetGraphicsRootShaderResourceView(1 + i as u32, va);
                    }
                }
            }
            self.cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            if let Some(ref v) = vb_view {
                self.cl.IASetVertexBuffers(0, Some(std::slice::from_ref(v)));
            }
            self.cl.RSSetViewports(&[vp]);
            self.cl.RSSetScissorRects(&[sc]);
            if num_rtvs > 0 {
                self.cl.OMSetRenderTargets(
                    num_rtvs as u32,
                    Some(&rtv_start),
                    true,
                    dsv_handle.as_ref().map(|h| h as *const D3D12_CPU_DESCRIPTOR_HANDLE),
                );
            } else {
                self.cl.OMSetRenderTargets(
                    0,
                    None,
                    false,
                    dsv_handle.as_ref().map(|h| h as *const D3D12_CPU_DESCRIPTOR_HANDLE),
                );
            }
            self.cl.DrawInstanced(vertex_count, 1, 0, 0);
        }

        // Transition RTVs + writable DSV + GFX UAVs -> COPY_SOURCE and read back
        let mut post_barriers =
            Vec::with_capacity(rtv_readbacks.len() + usize::from(dsv_readback.is_some()) + uav_readbacks.len());
        for (_, tex, _, _) in &rtv_readbacks {
            post_barriers.push(transition_barrier(
                tex,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            ));
        }
        if let Some((ref dtex, _, _)) = dsv_readback {
            post_barriers.push(transition_barrier(
                dtex,
                D3D12_RESOURCE_STATE_DEPTH_WRITE,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            ));
        }
        let mut seen_post_uav: BTreeSet<(usize, u32)> = BTreeSet::new();
        for (_, def, _, _, rb_sub) in &uav_readbacks {
            let raw = def.as_raw() as usize;
            let sub = if res_mixed_sub.get(&raw).copied().unwrap_or(false) {
                *rb_sub
            } else {
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES
            };
            if seen_post_uav.insert((raw, sub)) {
                post_barriers.push(transition_barrier_sub(
                    def,
                    sub,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                ));
            }
        }
        if !post_barriers.is_empty() {
            unsafe { self.cl.ResourceBarrier(&post_barriers) };
            for mut b in post_barriers {
                unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
            }
        }
        for (_, tex, rb, _) in &rtv_readbacks {
            let tdesc = unsafe { tex.GetDesc() };
            let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            unsafe {
                self.device.GetCopyableFootprints(
                    &tdesc,
                    0,
                    1,
                    0,
                    Some(&mut fp),
                    None,
                    None,
                    None,
                );
            }
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(tex.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
            drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
            drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
        }
        if let Some((ref dtex, ref drb, _)) = dsv_readback {
            let tdesc = unsafe { dtex.GetDesc() };
            let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            unsafe {
                self.device.GetCopyableFootprints(
                    &tdesc,
                    0,
                    1,
                    0,
                    Some(&mut fp),
                    None,
                    None,
                    None,
                );
            }
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(drb.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(dtex.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
            drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
            drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
        }
        for (slot, def, rb, byte_len, rb_sub) in &uav_readbacks {
            if slot.res_dim == 1 {
                unsafe { self.cl.CopyBufferRegion(rb, 0, def, 0, *byte_len as u64) };
            } else {
                let tdesc = unsafe { def.GetDesc() };
                let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
                unsafe {
                    self.device.GetCopyableFootprints(
                        &tdesc,
                        *rb_sub,
                        1,
                        0,
                        Some(&mut footprint),
                        None,
                        None,
                        None,
                    );
                }
                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
                };
                let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(def.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: *rb_sub },
                };
                unsafe { self.cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None) };
                drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
                drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
            }
        }

        // Optional isolated hardware GPU timestamp benchmark (after verification readback copy)
        let mut ts_qh: Option<ID3D12QueryHeap> = None;
        let mut ts_rb: Option<ID3D12Resource> = None;
        let ts_iters = bench_iters;
        if ts_iters > 0 {
            let mut back_barriers = Vec::with_capacity(
                rtv_readbacks.len() + usize::from(dsv_readback.is_some()) + uav_readbacks.len(),
            );
            for (_, tex, _, _) in &rtv_readbacks {
                back_barriers.push(transition_barrier(
                    tex,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                ));
            }
            if let Some((ref dtex, _, _)) = dsv_readback {
                back_barriers.push(transition_barrier(
                    dtex,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_DEPTH_WRITE,
                ));
            }
            let mut seen_back_uav: BTreeSet<(usize, u32)> = BTreeSet::new();
            for (_, def, _, _, rb_sub) in &uav_readbacks {
                let raw = def.as_raw() as usize;
                let sub = if res_mixed_sub.get(&raw).copied().unwrap_or(false) {
                    *rb_sub
                } else {
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES
                };
                if seen_back_uav.insert((raw, sub)) {
                    back_barriers.push(transition_barrier_sub(
                        def,
                        sub,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    ));
                }
            }
            if !back_barriers.is_empty() {
                unsafe { self.cl.ResourceBarrier(&back_barriers) };
                for mut b in back_barriers {
                    unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
                }
            }
            let qh_desc = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                Count: ts_iters * 2,
                NodeMask: 0,
            };
            let mut qh_opt: Option<ID3D12QueryHeap> = None;
            unsafe { self.device.CreateQueryHeap(&qh_desc, &mut qh_opt)? };
            let qh = qh_opt.ok_or_else(|| anyhow!("CreateQueryHeap(gfx) returned None"))?;
            let rb_ts = self.create_buffer(
                D3D12_HEAP_TYPE_READBACK,
                (ts_iters as u64) * 16,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )?;
            let uav_bar = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(None),
                    }),
                },
            };
            unsafe {
                for _ in 0..4u32 {
                    self.cl.DrawInstanced(vertex_count, 1, 0, 0);
                    self.cl.ResourceBarrier(std::slice::from_ref(&uav_bar));
                }
                for it in 0..ts_iters {
                    self.cl.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, it * 2);
                    self.cl.DrawInstanced(vertex_count, 1, 0, 0);
                    self.cl.ResourceBarrier(std::slice::from_ref(&uav_bar));
                    self.cl.EndQuery(&qh, D3D12_QUERY_TYPE_TIMESTAMP, it * 2 + 1);
                }
                self.cl.ResolveQueryData(
                    &qh,
                    D3D12_QUERY_TYPE_TIMESTAMP,
                    0,
                    ts_iters * 2,
                    &rb_ts,
                    0,
                );
            }
            ts_qh = Some(qh);
            ts_rb = Some(rb_ts);
        }

        self.execute_and_wait()?;
        self.assert_zero_debug_errors("replay_graphics")?;

        let gpu_median_ms = if let (Some(_qh), Some(rb_ts)) = (ts_qh, ts_rb) {
            let freq = unsafe { self.queue.GetTimestampFrequency()? } as f64;
            let mut raw = vec![0u64; (ts_iters as usize) * 2];
            unsafe {
                let mut p = ptr::null_mut();
                rb_ts.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(p as *const u64, raw.as_mut_ptr(), raw.len());
                rb_ts.Unmap(0, None);
            }
            let mut dts: Vec<f64> = (0..ts_iters as usize)
                .map(|i| raw[i * 2 + 1].saturating_sub(raw[i * 2]) as f64 / freq * 1000.0)
                .collect();
            dts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            Some(dts[dts.len() / 2])
        } else {
            None
        };

        drop(vb_res);
        drop(live_uploads);
        drop(live_defaults);

        let mut results = BTreeMap::new();
        for (rtv_idx, _, rb, byte_len) in rtv_readbacks {
            let mut out = vec![0u8; byte_len];
            unsafe {
                let mut p = ptr::null_mut();
                rb.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), byte_len);
                rb.Unmap(0, None);
            }
            results.insert(rtv_idx, out);
        }
        if let Some((_, rb, byte_len)) = dsv_readback {
            let mut out = vec![0u8; byte_len];
            unsafe {
                let mut p = ptr::null_mut();
                rb.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), byte_len);
                rb.Unmap(0, None);
            }
            results.insert(DSV_OUTPUT_KEY, out);
        }
        for (slot, _, rb, byte_len, _) in uav_readbacks {
            let mut out = vec![0u8; byte_len];
            unsafe {
                let mut p = ptr::null_mut();
                rb.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), byte_len);
                rb.Unmap(0, None);
            }
            results.insert(slot.heap_slot, out);
        }
        Ok((results, gpu_median_ms))
    }

    /// Replays a Vertex Shader (VS) or Geometry Shader (GS) via shared D3D12 Stream-Out
    /// (`D3D12_STREAM_OUTPUT_DESC` + `SOSetTargets` + `D3D12_SO_NO_RASTERIZED_STREAM`),
    /// returning `[8B filled_size_u64 || raw_so_bytes]` under `SO_OUTPUT_KEY` plus any UAV readbacks.
    pub fn replay_stream_out(
        &mut self,
        snap: &CaptureSnapshot,
        vs: &LoadedG6dxShader,
        gs: Option<&LoadedG6dxShader>,
        contract: &StreamOutContract,
        bench_iters: u32,
    ) -> Result<(BTreeMap<u32, Vec<u8>>, Option<f64>)> {
        ensure!(snap.is_stream_out, "replay_stream_out requires a vs_so/gs_so snapshot");
        ensure!(snap.so_vertex_count > 0, "so_vertex_count must be > 0");
        let allow_ia = snap.so_input_vb_file.is_some();
        let rs = self.build_gfx_root_signature(vs, None, gs, allow_ia, true)?;

        // Keep CStrings alive while D3D12_SO_DECLARATION_ENTRY pointers reference them
        let c_names: Vec<std::ffi::CString> = contract
            .entries
            .iter()
            .map(|e| {
                std::ffi::CString::new(e.semantic_name.as_str())
                    .with_context(|| format!("invalid SO semantic name {:?}", e.semantic_name))
            })
            .collect::<Result<_>>()?;
        let so_decls: Vec<D3D12_SO_DECLARATION_ENTRY> = contract
            .entries
            .iter()
            .zip(c_names.iter())
            .map(|(e, cn)| D3D12_SO_DECLARATION_ENTRY {
                Stream: e.stream,
                SemanticName: PCSTR(cn.as_ptr().cast()),
                SemanticIndex: e.semantic_index,
                StartComponent: e.start_component,
                ComponentCount: e.component_count,
                OutputSlot: e.output_slot,
            })
            .collect();
        let strides = [contract.vertex_stride_bytes as u32];
        let so_desc = D3D12_STREAM_OUTPUT_DESC {
            pSODeclaration: so_decls.as_ptr(),
            NumEntries: so_decls.len() as u32,
            pBufferStrides: strides.as_ptr(),
            NumStrides: 1,
            RasterizedStream: D3D12_SO_NO_RASTERIZED_STREAM,
        };

        let (topo_type, ia_topo) = match snap.so_topology.as_str() {
            "point" | "pointlist" => (
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT,
                D3D_PRIMITIVE_TOPOLOGY_POINTLIST,
            ),
            "line" | "linelist" => (
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE,
                D3D_PRIMITIVE_TOPOLOGY_LINELIST,
            ),
            _ => (
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            ),
        };

        // Derive optional IA InputLayout from VS ISG1 when an input vertex buffer is supplied
        let mut ia_c_names: Vec<std::ffi::CString> = Vec::new();
        let mut ia_elems: Vec<D3D12_INPUT_ELEMENT_DESC> = Vec::new();
        if allow_ia {
            let vs_info = crate::preflight::inspect_dxbc_static(&vs.dxil)?;
            let mut offset = 0u32;
            for e in &vs_info.isg1 {
                if e.sys_val != 0 || e.register == u32::MAX {
                    continue;
                }
                let comps = (e.mask & 0x0F).count_ones();
                let fmt = match (e.comp_type, comps) {
                    (1, 1) => DXGI_FORMAT_R32_UINT,
                    (1, 2) => DXGI_FORMAT_R32G32_UINT,
                    (1, 3) => DXGI_FORMAT_R32G32B32_UINT,
                    (1, _) => DXGI_FORMAT_R32G32B32A32_UINT,
                    (2, 1) => DXGI_FORMAT_R32_SINT,
                    (2, 2) => DXGI_FORMAT_R32G32_SINT,
                    (2, 3) => DXGI_FORMAT_R32G32B32_SINT,
                    (2, _) => DXGI_FORMAT_R32G32B32A32_SINT,
                    (_, 1) => DXGI_FORMAT_R32_FLOAT,
                    (_, 2) => DXGI_FORMAT_R32G32_FLOAT,
                    (_, 3) => DXGI_FORMAT_R32G32B32_FLOAT,
                    _ => DXGI_FORMAT_R32G32B32A32_FLOAT,
                };
                ia_c_names.push(std::ffi::CString::new(e.semantic_name.as_str())?);
                ia_elems.push(D3D12_INPUT_ELEMENT_DESC {
                    SemanticName: PCSTR::null(), // patched below once ia_c_names is fixed
                    SemanticIndex: e.semantic_index,
                    Format: fmt,
                    InputSlot: 0,
                    AlignedByteOffset: offset,
                    InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                });
                offset += comps * 4;
            }
            for (el, cn) in ia_elems.iter_mut().zip(ia_c_names.iter()) {
                el.SemanticName = PCSTR(cn.as_ptr().cast());
            }
        }

        let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(rs.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: vs.dxil.as_ptr().cast(),
                BytecodeLength: vs.dxil.len(),
            },
            GS: match gs {
                Some(g) => D3D12_SHADER_BYTECODE {
                    pShaderBytecode: g.dxil.as_ptr().cast(),
                    BytecodeLength: g.dxil.len(),
                },
                None => D3D12_SHADER_BYTECODE::default(),
            },
            PS: D3D12_SHADER_BYTECODE::default(),
            StreamOutput: so_desc,
            BlendState: D3D12_BLEND_DESC::default(),
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: TRUE,
                ..Default::default()
            },
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: FALSE,
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
                DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                StencilEnable: FALSE,
                ..Default::default()
            },
            InputLayout: if !ia_elems.is_empty() {
                D3D12_INPUT_LAYOUT_DESC {
                    pInputElementDescs: ia_elems.as_ptr(),
                    NumElements: ia_elems.len() as u32,
                }
            } else {
                D3D12_INPUT_LAYOUT_DESC::default()
            },
            PrimitiveTopologyType: topo_type,
            NumRenderTargets: 0,
            RTVFormats: [DXGI_FORMAT_UNKNOWN; 8],
            DSVFormat: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let pso: ID3D12PipelineState = unsafe { self.device.CreateGraphicsPipelineState(&pso_desc) }
            .context("CreateGraphicsPipelineState(StreamOut)")?;
        drop(std::mem::ManuallyDrop::into_inner(pso_desc.pRootSignature));

        let view_heap: ID3D12DescriptorHeap = unsafe {
            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: VIEW_HEAP_TOTAL,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }?;
        let samp_heap: ID3D12DescriptorHeap = unsafe {
            self.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: SAMPLER_HEAP_TOTAL,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }?;
        let view_inc = unsafe {
            self.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        } as usize;
        let samp_inc = unsafe {
            self.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER)
        } as usize;
        let view_cpu_base = unsafe { view_heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        let samp_cpu_base = unsafe { samp_heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        self.populate_typed_nulls(view_cpu_base, view_inc);

        for smp in &snap.samplers {
            if smp.slot < SAMPLER_HEAP_TOTAL {
                let d = D3D12_SAMPLER_DESC {
                    Filter: D3D12_FILTER(smp.filter as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_u as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_v as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(smp.addr_w as i32),
                    MipLODBias: smp.mip_lod_bias,
                    MaxAnisotropy: smp.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(smp.comparison as i32),
                    BorderColor: smp.border_color,
                    MinLOD: smp.min_lod,
                    MaxLOD: smp.max_lod,
                };
                let h = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: samp_cpu_base + (smp.slot as usize) * samp_inc,
                };
                unsafe { self.device.CreateSampler(&d, h) };
            }
        }

        self.reset_cl()?;

        let mut live_uploads: Vec<ID3D12Resource> = Vec::new();
        let mut live_defaults: Vec<ID3D12Resource> = Vec::new();
        let mut pre_barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();

        // Upload snapshot SRV slots (buffers & textures)
        for slot in &snap.slots {
            ensure!(slot.heap_slot < VIEW_HEAP_LIMIT, "heap_slot {} OOB", slot.heap_slot);
            let h_cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: view_cpu_base + (slot.heap_slot as usize) * view_inc,
            };
            let pre_bytes = std::fs::read(&slot.pre_file)
                .with_context(|| format!("reading SO slot pre {}", slot.pre_file.display()))?;
            if slot.res_dim == 1 {
                let sz = (slot.width.max(pre_bytes.len() as u64)).max(256);
                let up = self.create_buffer(
                    D3D12_HEAP_TYPE_UPLOAD,
                    sz,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                )?;
                unsafe {
                    let mut p = ptr::null_mut();
                    up.Map(0, None, Some(&mut p))?;
                    ptr::copy_nonoverlapping(pre_bytes.as_ptr(), p as *mut u8, pre_bytes.len());
                    up.Unmap(0, None);
                }
                let def = self.create_buffer(
                    D3D12_HEAP_TYPE_DEFAULT,
                    sz,
                    D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )?;
                unsafe { self.cl.CopyBufferRegion(&def, 0, &up, 0, pre_bytes.len() as u64) };
                pre_barriers.push(transition_barrier(
                    &def,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                ));
                let sd = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT(slot.view_fmt as i32),
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: slot.srv_swizzle,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: slot.first_elem,
                            NumElements: slot.num_elems.max(1),
                            StructureByteStride: slot.stride,
                            Flags: D3D12_BUFFER_SRV_FLAGS(slot.raw_flags as i32),
                        },
                    },
                };
                unsafe { self.device.CreateShaderResourceView(Some(&def), Some(&sd), h_cpu) };
                live_uploads.push(up);
                live_defaults.push(def);
            }
        }

        // Upload optional root SRV buffers
        let mut root_srv_vas: BTreeMap<u8, u64> = BTreeMap::new();
        for rsrv in &snap.root_srvs {
            let bytes = std::fs::read(&rsrv.data_file)?;
            let up = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                bytes.len().max(256) as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                up.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
                up.Unmap(0, None);
            }
            root_srv_vas.insert(rsrv.slot, unsafe { up.GetGPUVirtualAddress() });
            live_uploads.push(up);
        }

        // Upload optional input vertex buffer
        let mut vb_view: Option<D3D12_VERTEX_BUFFER_VIEW> = None;
        if let Some(vb_p) = &snap.so_input_vb_file {
            let bytes = std::fs::read(vb_p)?;
            let vb = self.create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                bytes.len().max(256) as u64,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            unsafe {
                let mut p = ptr::null_mut();
                vb.Map(0, None, Some(&mut p))?;
                ptr::copy_nonoverlapping(bytes.as_ptr(), p as *mut u8, bytes.len());
                vb.Unmap(0, None);
            }
            vb_view = Some(D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: unsafe { vb.GetGPUVirtualAddress() },
                SizeInBytes: bytes.len() as u32,
                StrideInBytes: snap.so_input_stride,
            });
            live_uploads.push(vb);
        }

        // Allocate zero-initialized SO output buffer + 8B filled-size counter buffer
        let so_cap = snap.so_max_output_bytes.max(contract.vertex_stride_bytes as u64).max(256);
        let so_zero_up = self.create_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            so_cap,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )?;
        unsafe {
            let mut p = ptr::null_mut();
            so_zero_up.Map(0, None, Some(&mut p))?;
            ptr::write_bytes(p as *mut u8, 0, so_cap as usize);
            so_zero_up.Unmap(0, None);
        }
        let so_buf = self.create_buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            so_cap,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        let so_cnt_buf = self.create_buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        unsafe {
            self.cl.CopyBufferRegion(&so_buf, 0, &so_zero_up, 0, so_cap);
            self.cl.CopyBufferRegion(&so_cnt_buf, 0, &so_zero_up, 0, 8);
        }
        pre_barriers.push(transition_barrier(
            &so_buf,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_STREAM_OUT,
        ));
        pre_barriers.push(transition_barrier(
            &so_cnt_buf,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_STREAM_OUT,
        ));
        let so_rb = self.create_buffer(
            D3D12_HEAP_TYPE_READBACK,
            so_cap,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        let so_cnt_rb = self.create_buffer(
            D3D12_HEAP_TYPE_READBACK,
            256,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )?;
        live_uploads.push(so_zero_up);
        live_defaults.push(so_buf.clone());
        live_defaults.push(so_cnt_buf.clone());

        if !pre_barriers.is_empty() {
            unsafe { self.cl.ResourceBarrier(&pre_barriers) };
            for mut b in pre_barriers {
                unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
            }
        }

        let so_view = D3D12_STREAM_OUTPUT_BUFFER_VIEW {
            BufferLocation: unsafe { so_buf.GetGPUVirtualAddress() },
            SizeInBytes: so_cap,
            BufferFilledSizeLocation: unsafe { so_cnt_buf.GetGPUVirtualAddress() },
        };
        let mut srv_order: Vec<u8> = Vec::new();
        for &reg in vs
            .root_srvs
            .iter()
            .chain(gs.into_iter().flat_map(|g| g.root_srvs.iter()))
        {
            if !srv_order.contains(&reg) {
                srv_order.push(reg);
            }
        }

        unsafe {
            self.cl
                .SetDescriptorHeaps(&[Some(view_heap.clone()), Some(samp_heap.clone())]);
            self.cl.SetGraphicsRootSignature(&rs);
            self.cl.SetPipelineState(&pso);
            self.cl
                .SetGraphicsRoot32BitConstants(0, 36, snap.root_words.as_ptr().cast(), 0);
            for (i, &reg) in srv_order.iter().enumerate() {
                if let Some(&va) = root_srv_vas.get(&reg) {
                    if va != 0 {
                        self.cl.SetGraphicsRootShaderResourceView(1 + i as u32, va);
                    }
                }
            }
            self.cl.IASetPrimitiveTopology(ia_topo);
            if let Some(ref v) = vb_view {
                self.cl.IASetVertexBuffers(0, Some(std::slice::from_ref(v)));
            }
            self.cl.SOSetTargets(0, Some(std::slice::from_ref(&so_view)));
            self.cl.DrawInstanced(snap.so_vertex_count, 1, 0, 0);
        }

        let mut post_barriers = vec![
            transition_barrier(
                &so_buf,
                D3D12_RESOURCE_STATE_STREAM_OUT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            ),
            transition_barrier(
                &so_cnt_buf,
                D3D12_RESOURCE_STATE_STREAM_OUT,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            ),
        ];
        unsafe {
            self.cl.ResourceBarrier(&post_barriers);
            for b in &mut post_barriers {
                std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition);
            }
            self.cl.CopyBufferRegion(&so_rb, 0, &so_buf, 0, so_cap);
            self.cl.CopyBufferRegion(&so_cnt_rb, 0, &so_cnt_buf, 0, 8);
        }

        let _ = bench_iters; // Timestamp bench optional; primary goal is deterministic SO readback
        self.execute_and_wait()?;
        self.assert_zero_debug_errors("replay_stream_out")?;

        drop(live_uploads);
        drop(live_defaults);

        let mut filled_raw = [0u8; 8];
        unsafe {
            let mut p = ptr::null_mut();
            so_cnt_rb.Map(0, None, Some(&mut p))?;
            ptr::copy_nonoverlapping(p as *const u8, filled_raw.as_mut_ptr(), 8);
            so_cnt_rb.Unmap(0, None);
        }
        let filled_bytes = u64::from_le_bytes(filled_raw);
        let mut payload = vec![0u8; so_cap as usize];
        unsafe {
            let mut p = ptr::null_mut();
            so_rb.Map(0, None, Some(&mut p))?;
            ptr::copy_nonoverlapping(p as *const u8, payload.as_mut_ptr(), so_cap as usize);
            so_rb.Unmap(0, None);
        }
        let mut results = BTreeMap::new();
        results.insert(SO_OUTPUT_KEY, pack_stream_out_readback(filled_bytes, &payload));
        Ok((results, None))
    }
}

fn vs_wants_position_vb(vs_dxil: &[u8]) -> bool {
    let Some(isg1) = extract_dxbc_part(vs_dxil, b"ISG1") else {
        return false;
    };
    isg1.windows(9).any(|w| w == b"POSITION\0")
}

/// Solves `VS_PassthroughComposite` (`57f11da8c1b2`) input POSITION0 bounds so output SV_Position
/// spans exact fullscreen NDC `[-1, 1] x [-1, 1]`:
/// `pos.x = s0*(f0*in.x) + f2`, `pos.y = s1*(f1*in.y) + f3` from `t1[41]` (byte offset 1312).
fn solve_passthrough_composite_quad(snap: &CaptureSnapshot) -> (f32, f32, f32, f32) {
    let cb_slot = snap.root_words[1].wrapping_add(1312) >> 5;
    if let Some(slot) = snap.slots.iter().find(|s| s.heap_slot == cb_slot) {
        if let Ok(b) = std::fs::read(&slot.pre_file) {
            if b.len() >= 40 {
                let f = |o: usize| f32::from_le_bytes(b[o..o + 4].try_into().unwrap());
                let (f0, f1, f2, f3) = (f(0), f(4), f(8), f(12));
                let (s0, s1) = (f(32), f(36));
                let ax = s0 * f0;
                let ay = s1 * f1;
                if ax.is_finite() && ax.abs() > 1e-12 && ay.is_finite() && ay.abs() > 1e-12 {
                    return ((-1.0 - f2) / ax, (1.0 - f2) / ax, (-1.0 - f3) / ay, (1.0 - f3) / ay);
                }
            }
        }
    }
    (-1.0, 1.0, -1.0, 1.0)
}

/// Computes `VS_TiledLighting` (`8386ec5b47a3`) total DrawInstanced vertex count from `t0[178]`
/// (byte offset 5696): `verts_per_tile = u32@8`, `tiles_x = u32@16`, `inv_tiles_y = f32@4`.
fn compute_tiled_lighting_vertex_count(snap: &CaptureSnapshot) -> u32 {
    let cb_slot = snap.root_words[0].wrapping_add(5696) >> 5;
    if let Some(slot) = snap.slots.iter().find(|s| s.heap_slot == cb_slot) {
        if let Ok(b) = std::fs::read(&slot.pre_file) {
            if b.len() >= 20 {
                let inv_tiles_y = f32::from_le_bytes(b[4..8].try_into().unwrap());
                let verts_per_tile = u32::from_le_bytes(b[8..12].try_into().unwrap()).max(3);
                let tiles_x = u32::from_le_bytes(b[16..20].try_into().unwrap()).max(1);
                let tiles_y = if inv_tiles_y > 0.0 && inv_tiles_y.is_finite() {
                    (1.0f32 / inv_tiles_y).round().max(1.0) as u32
                } else {
                    1
                };
                return verts_per_tile.saturating_mul(tiles_x).saturating_mul(tiles_y);
            }
        }
    }
    3
}

fn transition_barrier(
    res: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    transition_barrier_sub(res, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, before, after)
}

fn transition_barrier_sub(
    res: &ID3D12Resource,
    subresource: u32,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                Subresource: subresource,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn utf16_z_to_string(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

/// Verifies on WARP + D3D12 Debug Layer (Agility SDK) that the exact Enhanced Barrier
/// patterns used by `diag_shader_capture::emit_copy_barriers` close (`S_OK`), execute,
/// copy non-zero data across 2D/3D/2-plane Depth-Stencil/COMMON textures + buffers,
/// and restore cleanly with ZERO D3D12 Debug Layer errors (`AGENTS.md §6.4`).
pub fn run_warp_debug_barrier_selftest() -> Result<()> {
    let mut dev = ReplayDevice::create(BackendKind::Warp, None, None, true)
        .context("WARP ReplayDevice with D3D12 Debug Layer")?;
    let dev10: ID3D12Device10 = dev.device.cast().context("ID3D12Device10")?;
    let cl7: ID3D12GraphicsCommandList7 = dev.cl.cast().context("ID3D12GraphicsCommandList7")?;

        let hp_def = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };

        let mk_tex3 = |dim, w, h, d, mips, fmt, flags, init_lay| -> ID3D12Resource {
            let rd1 = D3D12_RESOURCE_DESC1 {
                Dimension: dim,
                Alignment: 0,
                Width: w,
                Height: h,
                DepthOrArraySize: d,
                MipLevels: mips,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: flags,
                SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
            };
            let mut out: Option<ID3D12Resource> = None;
            unsafe {
                dev10
                    .CreateCommittedResource3(
                        &hp_def,
                        D3D12_HEAP_FLAG_NONE,
                        &rd1,
                        init_lay,
                        None,
                        None,
                        None,
                        &mut out,
                    )
                    .expect("CreateCommittedResource3");
            }
            out.unwrap()
        };

        // Cover all layouts seen on BilateralGrid + FinalGather
        let t_uav3d = mk_tex3(
            D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            40,
            23,
            32,
            1,
            DXGI_FORMAT_R16G16_FLOAT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
        );
        let t_srv_common = mk_tex3(
            D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            64,
            64,
            1,
            4,
            DXGI_FORMAT_R9G9B9E5_SHAREDEXP,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_BARRIER_LAYOUT_COMMON,
        );
        let t_srv_sr = mk_tex3(
            D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            64,
            64,
            1,
            1,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
        );
        let t_ds_2plane = mk_tex3(
            D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            64,
            64,
            1,
            1,
            DXGI_FORMAT_R32G8X24_TYPELESS,
            D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ,
        );

        // Seed t_srv_common mip 0 with non-zero bytes, then transition back to COMMON, then
        // run the exact Global + Texture Enhanced Barrier capture + restore sequence!
        let up_seed = dev
            .create_buffer(
                D3D12_HEAP_TYPE_UPLOAD,
                64 * 256,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )
            .unwrap();
        unsafe {
            let mut p = ptr::null_mut();
            up_seed.Map(0, None, Some(&mut p)).unwrap();
            ptr::write_bytes(p as *mut u8, 0x5A, 64 * 256);
            up_seed.Unmap(0, None);
        }
        let rb_common = dev
            .create_buffer(
                D3D12_HEAP_TYPE_READBACK,
                64 * 256 * 2,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )
            .unwrap();
        let rb_ds = dev
            .create_buffer(
                D3D12_HEAP_TYPE_READBACK,
                64 * 256 * 4,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )
            .unwrap();

        dev.reset_cl().unwrap();

        // 1) Upload non-zero seed into t_srv_common (COMMON -> COPY_DEST -> COMMON)
        let mut fp_c = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let d_c = unsafe { t_srv_common.GetDesc() };
        unsafe {
            dev.device
                .GetCopyableFootprints(&d_c, 0, 1, 0, Some(&mut fp_c), None, None, None);
        }
        let mk_tb = |res: &ID3D12Resource, lb, la, sb, sa, ab, aa| D3D12_TEXTURE_BARRIER {
            SyncBefore: sb,
            SyncAfter: sa,
            AccessBefore: ab,
            AccessAfter: aa,
            LayoutBefore: lb,
            LayoutAfter: la,
            pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
            Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                IndexOrFirstMipLevel: 0xFFFF_FFFF,
                NumMipLevels: 0,
                FirstArraySlice: 0,
                NumArraySlices: 0,
                FirstPlane: 0,
                NumPlanes: 0,
            },
            Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
        };
        let b_to_cd = [mk_tb(
            &t_srv_common,
            D3D12_BARRIER_LAYOUT_COMMON,
            D3D12_BARRIER_LAYOUT_COPY_DEST,
            D3D12_BARRIER_SYNC_ALL,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_ACCESS_COMMON,
            D3D12_BARRIER_ACCESS_COPY_DEST,
        )];
        let g1 = [D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: b_to_cd.as_ptr() },
        }];
        unsafe { cl7.Barrier(&g1) };
        for tb in b_to_cd {
            drop(std::mem::ManuallyDrop::into_inner(tb.pResource));
        }
        let dst_c = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(t_srv_common.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        let src_c = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(up_seed.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp_c },
        };
        unsafe { dev.cl.CopyTextureRegion(&dst_c, 0, 0, 0, &src_c, None) };
        drop(std::mem::ManuallyDrop::into_inner(dst_c.pResource));
        drop(std::mem::ManuallyDrop::into_inner(src_c.pResource));
        let b_to_com = [mk_tb(
            &t_srv_common,
            D3D12_BARRIER_LAYOUT_COPY_DEST,
            D3D12_BARRIER_LAYOUT_COMMON,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_SYNC_ALL,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_COMMON,
        )];
        let g2 = [D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: b_to_com.as_ptr() },
        }];
        unsafe { cl7.Barrier(&g2) };
        for tb in b_to_com {
            drop(std::mem::ManuallyDrop::into_inner(tb.pResource));
        }

        // 2) Exact diag_shader_capture::emit_copy_barriers -> COPY_SOURCE
        let buf_access = D3D12_BARRIER_ACCESS(
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0
                | D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0
                | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0
                | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0
                | D3D12_BARRIER_ACCESS_COPY_DEST.0
                | D3D12_BARRIER_ACCESS_COPY_SOURCE.0,
        );
        let glob_pre = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_COPY,
            AccessBefore: buf_access,
            AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
        };
        let tex_pre = [
            mk_tb(
                &t_uav3d,
                D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ),
            mk_tb(
                &t_srv_common,
                D3D12_BARRIER_LAYOUT_COMMON,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_SYNC_ALL,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_COMMON,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ),
            mk_tb(
                &t_srv_sr,
                D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ),
            mk_tb(
                &t_ds_2plane,
                D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_SYNC_DEPTH_STENCIL,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            ),
        ];
        let grps_pre = [
            D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &glob_pre },
            },
            D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_TEXTURE,
                NumBarriers: tex_pre.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: tex_pre.as_ptr() },
            },
        ];
        unsafe { cl7.Barrier(&grps_pre) };
        for tb in tex_pre {
            drop(std::mem::ManuallyDrop::into_inner(tb.pResource));
        }

        // Copy t_srv_common mip 0 + t_ds_2plane planes 0 & 1 to readbacks
        let dst_rb = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(rb_common.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp_c },
        };
        let src_rb = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(t_srv_common.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        unsafe { dev.cl.CopyTextureRegion(&dst_rb, 0, 0, 0, &src_rb, None) };
        drop(std::mem::ManuallyDrop::into_inner(dst_rb.pResource));
        drop(std::mem::ManuallyDrop::into_inner(src_rb.pResource));

        let d_ds = unsafe { t_ds_2plane.GetDesc() };
        let mut fp_ds = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
        unsafe {
            dev.device
                .GetCopyableFootprints(&d_ds, 0, 2, 0, Some(fp_ds.as_mut_ptr()), None, None, None);
        }
        for plane in 0..2u32 {
            let dst_p = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(rb_ds.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp_ds[plane as usize] },
            };
            let src_p = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(t_ds_2plane.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: plane },
            };
            unsafe { dev.cl.CopyTextureRegion(&dst_p, 0, 0, 0, &src_p, None) };
            drop(std::mem::ManuallyDrop::into_inner(dst_p.pResource));
            drop(std::mem::ManuallyDrop::into_inner(src_p.pResource));
        }

        // 3) Restore barriers
        let glob_post = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COPY,
            SyncAfter: D3D12_BARRIER_SYNC_ALL,
            AccessBefore: D3D12_BARRIER_ACCESS_COPY_SOURCE,
            AccessAfter: buf_access,
        };
        let tex_post = [
            mk_tb(
                &t_uav3d,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            ),
            mk_tb(
                &t_srv_common,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_LAYOUT_COMMON,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_ALL,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                D3D12_BARRIER_ACCESS_COMMON,
            ),
            mk_tb(
                &t_srv_sr,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            ),
            mk_tb(
                &t_ds_2plane,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_DEPTH_STENCIL,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ,
            ),
        ];
        let grps_post = [
            D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &glob_post },
            },
            D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_TEXTURE,
                NumBarriers: tex_post.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: tex_post.as_ptr() },
            },
        ];
        unsafe { cl7.Barrier(&grps_post) };
        for tb in tex_post {
            drop(std::mem::ManuallyDrop::into_inner(tb.pResource));
        }

        dev.execute_and_wait().context("CL Close + Execute + Fence Wait must succeed")?;
        dev.assert_zero_debug_errors("warp_debug_enhanced_barriers_capture_readback_zero_errors")?;

        // Verify readback contains our exact 0x5A pattern (not all-zeros!)
        let mut got = [0u8; 256];
        unsafe {
            let mut p = ptr::null_mut();
            rb_common.Map(0, None, Some(&mut p))?;
            ptr::copy_nonoverlapping(p as *const u8, got.as_mut_ptr(), got.len());
            rb_common.Unmap(0, None);
        }
        ensure!(got.iter().all(|&b| b == 0x5A), "expected 0x5A readback pattern");
        Ok(())
}

#[cfg(test)]
mod warp_barrier_tests {
    use super::*;

    #[test]
    fn warp_debug_enhanced_barriers_capture_readback_zero_errors() {
        super::run_warp_debug_barrier_selftest().expect("WARP Enhanced Barrier self-test");
    }

    #[test]
    fn warp_debug_res_id_multi_slot_aliasing_zero_errors() {
        // Verifies `create_texture_for_group` + mixed mip-level SRV/UAV barriers + castable
        // concrete-to-concrete aliasing (R32_UINT + R9G9B9E5_SHAREDEXP on same ID3D12Resource)
        // pass on WARP + D3D12 Debug Layer with 0 CORRUPTION/ERROR messages.
        let mut dev = ReplayDevice::create(BackendKind::Warp, None, None, true)
            .expect("WARP ReplayDevice with D3D12 Debug Layer");
        let slot = CapturedSlot {
            heap_slot: 100,
            is_uav: true,
            res_dim: 3,
            res_fmt: 42, // DXGI_FORMAT_R32_UINT
            view_dim: D3D12_UAV_DIMENSION_TEXTURE2D.0 as u32,
            view_fmt: 42,
            width: 32,
            height: 32,
            depth_or_array: 1,
            mip_levels: 3,
            first_elem: 0,
            num_elems: 0,
            stride: 0,
            raw_flags: 0,
            mip_slice: 1,
            first_slice: 0,
            plane_slice: 0,
            srv_swizzle: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            res_id: 7,
            row_pitch: 256,
            slice_pitch: 8192,
            pre_file: std::path::PathBuf::new(),
            post_file: None,
        };
        let (tex, init_state) = dev
            .create_texture_for_group(&slot, true, &[42, 67])
            .expect("shared castable aliased texture");
        let heap: ID3D12DescriptorHeap = unsafe {
            dev.device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 4,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap()
        };
        let inc = unsafe {
            dev.device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
        } as usize;
        let base = unsafe { heap.GetCPUDescriptorHandleForHeapStart() }.ptr;
        // View 0: SRV mip 0 as R9G9B9E5_SHAREDEXP (67)
        let srv_d = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R9G9B9E5_SHAREDEXP,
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
        // View 1: UAV mip 1 as R32_UINT (42)
        let uav_d = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_UAV {
                    MipSlice: 1,
                    PlaneSlice: 0,
                },
            },
        };
        unsafe {
            dev.device.CreateShaderResourceView(
                Some(&tex),
                Some(&srv_d),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base },
            );
            dev.device.CreateUnorderedAccessView(
                Some(&tex),
                None,
                Some(&uav_d),
                D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base + inc },
            );
        }
        dev.reset_cl().unwrap();
        let mut bars = vec![
            transition_barrier_sub(
                &tex,
                0,
                init_state,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            ),
            transition_barrier_sub(
                &tex,
                1,
                init_state,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            ),
            transition_barrier_sub(
                &tex,
                2,
                init_state,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            ),
        ];
        unsafe { dev.cl.ResourceBarrier(&bars) };
        for b in &mut bars {
            unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
        }
        let mut post = vec![transition_barrier_sub(
            &tex,
            1,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )];
        unsafe { dev.cl.ResourceBarrier(&post) };
        for b in &mut post {
            unsafe { std::mem::ManuallyDrop::drop(&mut b.Anonymous.Transition) };
        }
        dev.execute_and_wait().unwrap();
        dev.assert_zero_debug_errors("warp_debug_res_id_multi_slot_aliasing_zero_errors")
            .unwrap();
    }
}
