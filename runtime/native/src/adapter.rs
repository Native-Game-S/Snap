//! Native DXGI Adapter selection (Hardware vs `GTA6_ADAPTER=warp`) and comprehensive
//! D3D12 capability probing (Mesh Shader, Enhanced Barriers, GPU_UPLOAD ReBAR,
//! Raytracing, ResourceBindingTier, descriptor increments and wave operations).

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D_SHADER_MODEL_6_7, D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
    D3D12_DESCRIPTOR_HEAP_TYPE_RTV, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
    D3D12_FEATURE_D3D12_OPTIONS, D3D12_FEATURE_D3D12_OPTIONS2, D3D12_FEATURE_D3D12_OPTIONS5,
    D3D12_FEATURE_D3D12_OPTIONS7, D3D12_FEATURE_D3D12_OPTIONS12, D3D12_FEATURE_DATA_D3D12_OPTIONS,
    D3D12_FEATURE_DATA_D3D12_OPTIONS2, D3D12_FEATURE_DATA_D3D12_OPTIONS5,
    D3D12_FEATURE_DATA_D3D12_OPTIONS7, D3D12_FEATURE_DATA_D3D12_OPTIONS12, D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT,
    D3D12_FEATURE_DATA_SHADER_MODEL, D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT,
    D3D12_FEATURE_SHADER_MODEL, D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
    D3D12CreateDevice, D3D12GetDebugInterface, ID3D12Debug, ID3D12Debug1, ID3D12Debug2,
    ID3D12DescriptorHeap, ID3D12Device, ID3D12Device5, ID3D12Device10,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_DEBUG,
    DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter1, IDXGIAdapter3,
    IDXGIDevice, IDXGIFactory4, IDXGIFactory6,
};
use windows_core::Interface;

use crate::safety;

use windows::Win32::Graphics::Direct3D12::{D3D12_FEATURE_D3D12_OPTIONS1, D3D12_FEATURE_DATA_D3D12_OPTIONS1};

#[derive(Debug, Clone)]
pub struct AdapterCaps {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub is_warp: bool,
    pub dedicated_vram_bytes: u64,
    pub local_budget_bytes: u64,
    pub resource_binding_tier: i32,
    pub resource_heap_tier: i32,
    pub tiled_resources_tier: i32,
    pub highest_shader_model: u32,
    pub raytracing_tier: i32,
    pub mesh_shader_tier: i32,
    pub enhanced_barriers_supported: bool,
    pub relaxed_format_casting_supported: bool,
    pub gpu_upload_heap_supported: bool,
    pub depth_bounds_test_supported: bool,
    pub max_gpu_va_bits_per_resource: u32,
    pub inc_cbv_srv_uav: u32,
    pub inc_sampler: u32,
    pub inc_rtv: u32,
    pub inc_dsv: u32,
    pub wave_min: u32,
    pub wave_max: u32,
    pub view_heap_hr: i32,
    pub driver: u64,
    /// Hardware vendor ID after guarding against third-party DXGI vendor spoofing
    /// (e.g. OptiScaler reporting NVIDIA `0x10de` over an AMD Wave64 `0x1002` driver).
    pub effective_vendor_id: u32,
    /// Non-`None` when DXGI adapter identity conflicts with loaded GPU UMD / wave invariants.
    pub gpu_spoof_detail: Option<String>,
    /// Loaded non-System32 proxy/injector DLLs detected in this process (pure read-only Win32 probe).
    pub third_party_proxy_dlls: Vec<String>,
}

impl AdapterCaps {
    pub fn wave(&self) -> u32 { if self.wave_max >= 64 { 64 } else { 32 } }

    /// Returns the true hardware vendor ID (corrected if a third-party injector spoofed DXGI).
    pub fn effective_vendor_id(&self) -> u32 {
        if self.effective_vendor_id != 0 {
            self.effective_vendor_id
        } else {
            self.vendor_id
        }
    }

    pub fn has_third_party_interference(&self) -> bool {
        self.gpu_spoof_detail.is_some() || !self.third_party_proxy_dlls.is_empty()
    }

    pub fn missing_requirements(&self, has_device10: bool) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.view_heap_hr < 0 {
            missing.push("100万级着色器可见视图堆(1M ViewHeap)");
        }
        if !self.is_warp {
            if self.resource_binding_tier < 3 {
                missing.push("ResourceBinding Tier 3");
            }
            if self.highest_shader_model < 0x66 {
                missing.push("Shader Model 6.6");
            }
            if self.mesh_shader_tier == 0 {
                missing.push("网格着色器(Mesh Shader)");
            }
            if self.raytracing_tier < 11 {
                missing.push("DXR 1.1 光线追踪");
            }
            if !self.enhanced_barriers_supported || !has_device10 {
                missing.push("增强屏障(Enhanced Barriers，需显卡驱动支持)");
            }
            if self.wave_min > 32 || self.wave_max < 32 {
                missing.push("Wave32/Wave64 着色器波操作");
            }
        }
        missing
    }
}

fn diag_adapter_device_id() -> Option<u32> {
    let raw = std::env::var("GTA6_DIAG_ADAPTER_DEVICE_ID").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u32::from_str_radix(hex, 16).ok()
}

pub fn pick_hardware_adapter(factory: &IDXGIFactory4) -> Result<IDXGIAdapter3, String> {
    unsafe {
        if let Some(want_dev) = diag_adapter_device_id() {
            for idx in 0..16 {
                let Ok(a1) = factory.EnumAdapters1(idx) else {
                    break;
                };
                let Ok(desc) = a1.GetDesc1() else { continue };
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                if desc.DeviceId == want_dev {
                    if let Ok(a3) = a1.cast::<IDXGIAdapter3>() {
                        let end = desc
                            .Description
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.Description.len());
                        let name = String::from_utf16_lossy(&desc.Description[..end]);
                        safety::log_line(&format!(
                            "DIAG: GTA6_DIAG_ADAPTER_DEVICE_ID={want_dev:#06x} selected adapter[{idx}]='{name}' (Vendor={:#06x}, Device={:#06x})",
                            desc.VendorId, desc.DeviceId
                        ));
                        return Ok(a3);
                    }
                }
            }
            return Err(format!(
                "DIAG: GTA6_DIAG_ADAPTER_DEVICE_ID={want_dev:#06x} 未匹配到任何硬件 DXGI 适配器"
            ));
        }
        if let Ok(factory6) = factory.cast::<IDXGIFactory6>() {
            for idx in 0..8 {
                let Ok(a1) = factory6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                    idx,
                    DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                ) else {
                    break;
                };
                let Ok(desc) = a1.GetDesc1() else { continue };
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }
                if let Ok(a3) = a1.cast::<IDXGIAdapter3>() {
                    return Ok(a3);
                }
            }
        }
        for idx in 0..8 {
            let Ok(a1) = factory.EnumAdapters1(idx) else {
                break;
            };
            let Ok(desc) = a1.GetDesc1() else { continue };
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            if let Ok(a3) = a1.cast::<IDXGIAdapter3>() {
                return Ok(a3);
            }
        }
        Err("未找到支持 Direct3D 12 的硬件显卡".to_string())
    }
}

/// Probes the primary high-performance hardware adapter without rejecting unsupported capabilities,
/// returning `(caps, missing_requirements)` so callers like `adapter_probe --launch-check` can
/// display exact hardware details and missing features.
pub fn probe_hardware_adapter_raw() -> Result<(AdapterCaps, Vec<&'static str>), String> {
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
            .map_err(|e| format!("CreateDXGIFactory2 failed: {e:?}"))?;
        let adapter = pick_hardware_adapter(&factory)?;
        let mut dev_opt: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt)
            .map_err(|e| format!("D3D12CreateDevice failed: {e:?}"))?;
        let device = dev_opt.ok_or_else(|| "D3D12CreateDevice returned null".to_string())?;
        let device10: Option<ID3D12Device10> = device.cast().ok();
        let caps = probe_caps(&adapter, &device, false);
        let missing = caps.missing_requirements(device10.is_some());
        Ok((caps, missing))
    }
}

use windows::Win32::Graphics::Direct3D12::{D3D12_FEATURE_DATA_D3D12_OPTIONS16, D3D12_FEATURE_D3D12_OPTIONS16};

pub fn probe_caps(adapter: &IDXGIAdapter3, device: &ID3D12Device, is_warp: bool) -> AdapterCaps {
    let mut name = String::from("Unknown");
    let mut vendor_id = 0u32;
    let mut device_id = 0u32;
    let mut dedicated_vram_bytes = 0u64;
    if let Ok(desc) = unsafe { adapter.GetDesc1() } {
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        name = String::from_utf16_lossy(&desc.Description[..end]);
        vendor_id = desc.VendorId;
        device_id = desc.DeviceId;
        dedicated_vram_bytes = desc.DedicatedVideoMemory as u64;
    }

    let mut vmi = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    let local_budget_bytes = if unsafe {
        adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut vmi)
    }
    .is_ok()
    {
        vmi.Budget
    } else {
        dedicated_vram_bytes
    };

    macro_rules! options {
        ($kind:ident, $ty:ident) => {{
            let mut data = $ty::default();
            unsafe { device.CheckFeatureSupport($kind, (&raw mut data).cast(), size_of_val(&data) as u32) }
                .map(|_| data).unwrap_or_default()
        }};
    }
    let opt0 = options!(D3D12_FEATURE_D3D12_OPTIONS, D3D12_FEATURE_DATA_D3D12_OPTIONS);
    let opt2 = options!(D3D12_FEATURE_D3D12_OPTIONS2, D3D12_FEATURE_DATA_D3D12_OPTIONS2);
    let opt5 = options!(D3D12_FEATURE_D3D12_OPTIONS5, D3D12_FEATURE_DATA_D3D12_OPTIONS5);
    let opt7 = options!(D3D12_FEATURE_D3D12_OPTIONS7, D3D12_FEATURE_DATA_D3D12_OPTIONS7);
    let opt12 = options!(D3D12_FEATURE_D3D12_OPTIONS12, D3D12_FEATURE_DATA_D3D12_OPTIONS12);
    let opt16 = options!(D3D12_FEATURE_D3D12_OPTIONS16, D3D12_FEATURE_DATA_D3D12_OPTIONS16);

    let mut sm = D3D12_FEATURE_DATA_SHADER_MODEL {
        HighestShaderModel: D3D_SHADER_MODEL_6_7,
    };
    let _ = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_SHADER_MODEL,
            (&mut sm as *mut D3D12_FEATURE_DATA_SHADER_MODEL).cast(),
            std::mem::size_of::<D3D12_FEATURE_DATA_SHADER_MODEL>() as u32,
        )
    };

    let va_sup = options!(D3D12_FEATURE_GPU_VIRTUAL_ADDRESS_SUPPORT, D3D12_FEATURE_DATA_GPU_VIRTUAL_ADDRESS_SUPPORT);

    let increment = |kind| unsafe { device.GetDescriptorHandleIncrementSize(kind) };

    let mut wave = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
    unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut wave).cast(),
        size_of_val(&wave) as u32) }.expect("D3D12_OPTIONS1 wave capability query");
    let heap = D3D12_DESCRIPTOR_HEAP_DESC {
        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        NumDescriptors: 1_000_000,
        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0,
    };
    let wave_max = if wave.WaveOps.as_bool() { wave.WaveLaneCountMax } else { 0 };
    let (effective_vendor_id, gpu_spoof_detail) =
        probe_gpu_spoof(vendor_id, &name, wave_max, is_warp);
    let third_party_proxy_dlls = probe_loaded_third_party_proxies();
    AdapterCaps {
        name,
        vendor_id,
        device_id,
        is_warp,
        dedicated_vram_bytes,
        local_budget_bytes,
        resource_binding_tier: opt0.ResourceBindingTier.0,
        resource_heap_tier: opt0.ResourceHeapTier.0,
        tiled_resources_tier: opt0.TiledResourcesTier.0,
        highest_shader_model: sm.HighestShaderModel.0 as u32,
        raytracing_tier: opt5.RaytracingTier.0,
        mesh_shader_tier: opt7.MeshShaderTier.0,
        enhanced_barriers_supported: opt12.EnhancedBarriersSupported.as_bool(),
        relaxed_format_casting_supported: opt12.RelaxedFormatCastingSupported.as_bool(),
        gpu_upload_heap_supported: opt16.GPUUploadHeapSupported.as_bool(),
        depth_bounds_test_supported: opt2.DepthBoundsTestSupported.as_bool(),
        max_gpu_va_bits_per_resource: va_sup.MaxGPUVirtualAddressBitsPerResource,
        inc_cbv_srv_uav: increment(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV),
        inc_sampler: increment(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER),
        inc_rtv: increment(D3D12_DESCRIPTOR_HEAP_TYPE_RTV),
        inc_dsv: increment(D3D12_DESCRIPTOR_HEAP_TYPE_DSV),
        wave_min: wave.WaveLaneCountMin,
        wave_max,
        view_heap_hr: unsafe { device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&heap) }.err().map_or(0, |e| e.code().0),
        driver: if is_warp { 0 } else { unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.expect("DXGI driver version") as u64 },
        effective_vendor_id,
        gpu_spoof_detail,
        third_party_proxy_dlls,
    }
}

pub const VENDOR_AMD: u32 = 0x1002;
pub const VENDOR_NVIDIA: u32 = 0x10de;
pub const VENDOR_INTEL: u32 = 0x8086;

/// Pure-function classification of DXGI GPU vendor spoofing from hardware invariants
/// (`wave_max` and loaded user-mode D3D12 driver DLLs).
/// Safe for hybrid AMD/Intel iGPU + NVIDIA dGPU laptops because NVIDIA UMD presence
/// (`has_nv_umd == true`) takes precedence over co-loaded iGPU drivers.
pub fn classify_gpu_spoof(
    reported_vendor_id: u32,
    reported_name: &str,
    wave_max: u32,
    has_amd_umd: bool,
    has_nv_umd: bool,
    has_intel_umd: bool,
    is_warp: bool,
) -> (u32, Option<String>) {
    if is_warp {
        return (reported_vendor_id, None);
    }
    if reported_vendor_id == VENDOR_NVIDIA {
        if has_amd_umd && !has_nv_umd {
            return (
                VENDOR_AMD,
                Some(format!(
                    "DXGI reported NVIDIA 0x10de ('{reported_name}', wave_max={wave_max}) while AMD UMD (amdxc64.dll) is loaded without NVIDIA UMD -> using true vendor 0x1002 (AMD)"
                )),
            );
        }
        if wave_max >= 64 && !has_nv_umd {
            let inferred = if has_intel_umd && !has_amd_umd {
                VENDOR_INTEL
            } else {
                VENDOR_AMD
            };
            return (
                inferred,
                Some(format!(
                    "DXGI reported NVIDIA 0x10de ('{reported_name}') with impossible WaveLaneCountMax={wave_max} -> using effective vendor {inferred:#06x}"
                )),
            );
        }
    } else if reported_vendor_id == VENDOR_AMD && has_nv_umd && !has_amd_umd {
        return (
            VENDOR_NVIDIA,
            Some(format!(
                "DXGI reported AMD 0x1002 ('{reported_name}') while NVIDIA UMD (nvwgf2umx.dll) is loaded without AMD UMD -> using true vendor 0x10de (NVIDIA)"
            )),
        );
    } else if reported_vendor_id == VENDOR_INTEL && !has_intel_umd {
        if has_amd_umd && !has_nv_umd {
            return (
                VENDOR_AMD,
                Some(format!(
                    "DXGI reported Intel 0x8086 ('{reported_name}') while AMD UMD (amdxc64.dll) is loaded -> using true vendor 0x1002 (AMD)"
                )),
            );
        }
        if has_nv_umd && !has_amd_umd {
            return (
                VENDOR_NVIDIA,
                Some(format!(
                    "DXGI reported Intel 0x8086 ('{reported_name}') while NVIDIA UMD (nvwgf2umx.dll) is loaded -> using true vendor 0x10de (NVIDIA)"
                )),
            );
        }
    }
    (reported_vendor_id, None)
}

fn loaded_module_path(name: &str) -> Option<String> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let hmod = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if hmod.is_null() {
        return None;
    }
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..n]))
}

fn module_is_loaded(name: &str) -> bool {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    !unsafe { GetModuleHandleW(wide.as_ptr()) }.is_null()
}

fn windows_system32_dir_lower() -> String {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 512];
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let mut dir = if n > 0 && n < buf.len() {
        String::from_utf16_lossy(&buf[..n]).to_ascii_lowercase()
    } else {
        "c:\\windows\\system32".to_string()
    };
    if !dir.ends_with('\\') {
        dir.push('\\');
    }
    dir
}

/// Pure helper determining whether a loaded system DLL path comes from authentic Windows
/// System32 / SysWOW64 / WinSxS rather than a third-party proxy dropped in the game folder.
pub fn is_system32_module_path(path: &str, system32_dir_lower: &str) -> bool {
    let norm = path
        .trim()
        .trim_start_matches("\\\\?\\")
        .replace('/', "\\")
        .to_ascii_lowercase();
    let sys_norm = system32_dir_lower
        .trim()
        .trim_start_matches("\\\\?\\")
        .replace('/', "\\")
        .to_ascii_lowercase();
    let sys_prefix = if sys_norm.ends_with('\\') {
        sys_norm
    } else {
        format!("{sys_norm}\\")
    };
    norm.starts_with(&sys_prefix)
        || norm.contains("\\windows\\system32\\")
        || norm.contains("\\windows\\syswow64\\")
        || norm.contains("\\windows\\winsxs\\")
}

fn probe_gpu_spoof(
    reported_vendor_id: u32,
    reported_name: &str,
    wave_max: u32,
    is_warp: bool,
) -> (u32, Option<String>) {
    let has_amd_umd = module_is_loaded("amdxc64.dll") || module_is_loaded("amdxcffx64.dll");
    let has_nv_umd = module_is_loaded("nvwgf2umx.dll") || module_is_loaded("nvgpucomp64.dll");
    let has_intel_umd = module_is_loaded("igd12umd64.dll")
        || module_is_loaded("igd12um64xel.dll")
        || module_is_loaded("igd12um64kbl.dll")
        || module_is_loaded("igd12um64.dll")
        || module_is_loaded("igc64.dll");
    classify_gpu_spoof(
        reported_vendor_id,
        reported_name,
        wave_max,
        has_amd_umd,
        has_nv_umd,
        has_intel_umd,
        is_warp,
    )
}

/// Pure read-only Win32 inspection for third-party proxy / upscaler-injector DLLs currently
/// loaded in this process (zero hooks, zero DLL loads, zero runtime overhead after boot).
pub fn probe_loaded_third_party_proxies() -> Vec<String> {
    let sys32 = windows_system32_dir_lower();
    let mut hits = Vec::new();
    for sys_dll in [
        "winmm.dll",
        "dxgi.dll",
        "version.dll",
        "d3d12.dll",
        "dinput8.dll",
        "dbghelp.dll",
    ] {
        if let Some(path) = loaded_module_path(sys_dll) {
            if !is_system32_module_path(&path, &sys32) {
                hits.push(format!("{sys_dll} -> {path}"));
            }
        }
    }
    for injector in [
        "OptiScaler.dll",
        "dlssg_to_fsr3_amd_is_better.dll",
        "nvngx.dll",
    ] {
        if let Some(path) = loaded_module_path(injector) {
            hits.push(format!("{injector} -> {path}"));
        }
    }
    if let Some(path) = loaded_module_path("amd_fidelityfx_loader_dx12.dll") {
        if path.to_ascii_lowercase().contains("\\optiscaler\\") {
            hits.push(format!("amd_fidelityfx_loader_dx12.dll (OptiScaler) -> {path}"));
        }
    }
    hits
}

pub fn format_third_party_interference_lines(c: &AdapterCaps) -> String {
    let mut out = String::new();
    if let Some(ref detail) = c.gpu_spoof_detail {
        out.push_str(&format!("[3P_GPU_SPOOF] {detail}\n"));
    }
    if !c.third_party_proxy_dlls.is_empty() {
        out.push_str(&format!(
            "[3P_PROXY_DLL] loaded non-System32 proxy/injector DLL(s): {}\n",
            c.third_party_proxy_dlls.join(" | ")
        ));
    }
    out
}

pub fn format_caps_report(c: &AdapterCaps) -> String {
    let (d, wave) = (c.driver, c.wave());
    let d3d12_core = format_d3d12_core_summary();
    let mut report = format!(
        "AdapterCaps [{}]: '{}' (Vendor={:#06x}, Device={:#06x}, VRAM={:.2} GiB, Budget={:.2} GiB)\n\
         \x20 Tiers: ResourceBinding=Tier{} ResourceHeap=Tier{} TiledResources=Tier{} ShaderModel={:#x} MeshShader={} Raytracing={} MaxResVABits={}\n\
         \x20 Features: EnhancedBarriers={} RelaxedFormatCasting={} GPUUploadHeap(ReBAR)={} DepthBoundsTest={}\n\
         \x20 DescriptorIncrements: CBV_SRV_UAV={}B SAMPLER={}B RTV={}B DSV={}B\n\
         \x20 ViewHeap requested=1000000 HRESULT={:#010x} WaveLaneCountMin={} WaveLaneCountMax={}\n\
         \x20 driver={d:016x} wave={wave} driver_version={}.{}.{}.{} shaders=shaders.rpf(G6PR,w{wave})\n\
         \x20 {d3d12_core}",
        if c.is_warp { "WARP" } else { "HARDWARE" }, c.name, c.vendor_id, c.device_id,
        c.dedicated_vram_bytes as f64 / (1u64 << 30) as f64, c.local_budget_bytes as f64 / (1u64 << 30) as f64,
        c.resource_binding_tier, c.resource_heap_tier, c.tiled_resources_tier, c.highest_shader_model,
        c.mesh_shader_tier, c.raytracing_tier, c.max_gpu_va_bits_per_resource, c.enhanced_barriers_supported,
        c.relaxed_format_casting_supported, c.gpu_upload_heap_supported, c.depth_bounds_test_supported, c.inc_cbv_srv_uav, c.inc_sampler,
        c.inc_rtv, c.inc_dsv, c.view_heap_hr, c.wave_min, c.wave_max,
        d >> 48, (d >> 32) & 0xffff, (d >> 16) & 0xffff, d & 0xffff,
    );
    for line in format_third_party_interference_lines(c).lines() {
        report.push_str("\n  ");
        report.push_str(line);
    }
    report
}

#[derive(Debug, Clone)]
pub struct D3D12CoreInfo {
    pub path: String,
    pub file_version: String,
    pub sdk_version: Option<u32>,
    pub from_system32: bool,
}

#[repr(C)]
struct VsFixedFileInfo {
    dw_signature: u32,
    dw_struc_version: u32,
    dw_file_version_ms: u32,
    dw_file_version_ls: u32,
    dw_product_version_ms: u32,
    dw_product_version_ls: u32,
    dw_file_flags_mask: u32,
    dw_file_flags: u32,
    dw_file_os: u32,
    dw_file_type: u32,
    dw_file_subtype: u32,
    dw_file_date_ms: u32,
    dw_file_date_ls: u32,
}

type FnGetFileVersionInfoSizeW = unsafe extern "system" fn(*const u16, *mut u32) -> u32;
type FnGetFileVersionInfoW =
    unsafe extern "system" fn(*const u16, u32, u32, *mut std::ffi::c_void) -> i32;
type FnVerQueryValueW = unsafe extern "system" fn(
    *const std::ffi::c_void,
    *const u16,
    *mut *mut std::ffi::c_void,
    *mut u32,
) -> i32;

struct SystemVersionFns {
    get_size: FnGetFileVersionInfoSizeW,
    get_info: FnGetFileVersionInfoW,
    query_val: FnVerQueryValueW,
}

static SYSTEM_VERSION_FNS: std::sync::OnceLock<Option<SystemVersionFns>> =
    std::sync::OnceLock::new();

/// Resolves `version.dll` exclusively from `%SystemRoot%\System32` so `snap_native.dll`
/// carries no static `version.dll` import table entry that third-party proxy DLLs can hijack.
fn system_version_fns() -> Option<&'static SystemVersionFns> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    SYSTEM_VERSION_FNS
        .get_or_init(|| {
            const VER_W: [u16; 12] = [
                b'v' as u16,
                b'e' as u16,
                b'r' as u16,
                b's' as u16,
                b'i' as u16,
                b'o' as u16,
                b'n' as u16,
                b'.' as u16,
                b'd' as u16,
                b'l' as u16,
                b'l' as u16,
                0,
            ];
            unsafe {
                let hmod = LoadLibraryExW(
                    VER_W.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                );
                if hmod.is_null() {
                    return None;
                }
                let p_sz = GetProcAddress(hmod, b"GetFileVersionInfoSizeW\0".as_ptr())?;
                let p_info = GetProcAddress(hmod, b"GetFileVersionInfoW\0".as_ptr())?;
                let p_val = GetProcAddress(hmod, b"VerQueryValueW\0".as_ptr())?;
                Some(SystemVersionFns {
                    get_size: std::mem::transmute(p_sz),
                    get_info: std::mem::transmute(p_info),
                    query_val: std::mem::transmute(p_val),
                })
            }
        })
        .as_ref()
}

fn query_file_version_w(path_w: &[u16]) -> String {
    let Some(vf) = system_version_fns() else {
        return "unknown".to_string();
    };
    unsafe {
        let mut handle = 0u32;
        let sz = (vf.get_size)(path_w.as_ptr(), &mut handle);
        if sz == 0 {
            return "unknown".to_string();
        }
        let mut buf = vec![0u8; sz as usize];
        if (vf.get_info)(path_w.as_ptr(), 0, sz, buf.as_mut_ptr().cast()) == 0 {
            return "unknown".to_string();
        }

        // Prefer full StringFileInfo FileVersion (e.g. 1.621.0.0.20261130.2).
        let mut lang_cp = (0x0409u16, 0x04B0u16);
        let trans_q: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
        let mut trans_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut trans_len = 0u32;
        if (vf.query_val)(buf.as_ptr().cast(), trans_q.as_ptr(), &mut trans_ptr, &mut trans_len) != 0
            && !trans_ptr.is_null()
            && trans_len >= 4
        {
            let pair = std::slice::from_raw_parts(trans_ptr.cast::<u16>(), 2);
            lang_cp = (pair[0], pair[1]);
        }
        let sfi_sub = format!(
            "\\StringFileInfo\\{:04x}{:04x}\\FileVersion\0",
            lang_cp.0, lang_cp.1
        );
        let sfi_w: Vec<u16> = sfi_sub.encode_utf16().collect();
        let mut val_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut val_len = 0u32;
        if (vf.query_val)(buf.as_ptr().cast(), sfi_w.as_ptr(), &mut val_ptr, &mut val_len) != 0
            && !val_ptr.is_null()
            && val_len > 1
        {
            let slice = std::slice::from_raw_parts(val_ptr.cast::<u16>(), val_len as usize);
            let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let s = String::from_utf16_lossy(&slice[..end]).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }

        // Fallback to VS_FIXEDFILEINFO numeric quadruple.
        let root_w: [u16; 2] = [b'\\' as u16, 0];
        let mut ffi_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut ffi_len = 0u32;
        if (vf.query_val)(buf.as_ptr().cast(), root_w.as_ptr(), &mut ffi_ptr, &mut ffi_len) != 0
            && !ffi_ptr.is_null()
            && (ffi_len as usize) >= std::mem::size_of::<VsFixedFileInfo>()
        {
            let ffi = &*ffi_ptr.cast::<VsFixedFileInfo>();
            if ffi.dw_signature == 0xFEEF_04BD {
                return format!(
                    "{}.{}.{}.{}",
                    ffi.dw_file_version_ms >> 16,
                    ffi.dw_file_version_ms & 0xFFFF,
                    ffi.dw_file_version_ls >> 16,
                    ffi.dw_file_version_ls & 0xFFFF
                );
            }
        }
        "unknown".to_string()
    }
}

/// Inspects the currently loaded `D3D12Core.dll` module in this process (path, file version,
/// exported `D3D12SDKVersion`, and whether it came from `System32` vs bundled Agility SDK).
pub fn query_loaded_d3d12_core() -> Option<D3D12CoreInfo> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleW, GetProcAddress,
    };
    unsafe {
        let mod_name: Vec<u16> = "D3D12Core.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(mod_name.as_ptr());
        if hmod.is_null() {
            return None;
        }
        let mut path_buf = vec![0u16; 1024];
        let n = GetModuleFileNameW(hmod, path_buf.as_mut_ptr(), path_buf.len() as u32) as usize;
        if n == 0 || n >= path_buf.len() {
            return None;
        }
        path_buf.truncate(n + 1);
        path_buf[n] = 0;
        let path = String::from_utf16_lossy(&path_buf[..n]);
        let file_version = query_file_version_w(&path_buf);
        let sdk_version = GetProcAddress(hmod, c"D3D12SDKVersion".as_ptr().cast())
            .map(|p| *(p as *const () as *const u32));
        let lower = path.to_ascii_lowercase();
        let from_system32 = lower.contains("\\system32\\") || lower.contains("\\syswow64\\");
        Some(D3D12CoreInfo {
            path,
            file_version,
            sdk_version,
            from_system32,
        })
    }
}

pub fn format_d3d12_core_summary() -> String {
    match query_loaded_d3d12_core() {
        Some(info) => {
            let sdk = info
                .sdk_version
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let source = if info.from_system32 {
                "system32"
            } else {
                "bundled"
            };
            format!(
                "D3D12Core: {} (FileVersion={}, D3D12SDKVersion={}, source={})",
                info.path, info.file_version, sdk, source
            )
        }
        None => "D3D12Core: not_loaded".to_string(),
    }
}

pub struct CreatedAdapterDevice {
    pub factory: IDXGIFactory4,
    pub adapter: IDXGIAdapter3,
    pub device: ID3D12Device,
    pub device5: ID3D12Device5,
    pub device10: Option<ID3D12Device10>,
    pub caps: AdapterCaps,
}

/// Creates a native DXGI Factory4 + chosen Adapter (WARP or first hardware GPU) +
/// native ID3D12Device with diagnostics configured before creation.
pub fn create_adapter_and_device(
    force_warp: bool,
    enable_debug: bool,
    enable_gbv: bool,
) -> Result<CreatedAdapterDevice, String> {
    let force_warp = force_warp || safety::warp_forced_by_file();
    unsafe {
        if enable_debug || enable_gbv {
            let mut dbg: Option<ID3D12Debug> = None;
            if D3D12GetDebugInterface(&mut dbg).is_ok() {
                if let Some(d) = dbg {
                    d.EnableDebugLayer();
                    if enable_gbv {
                        if let Ok(d1) = d.cast::<ID3D12Debug1>() {
                            d1.SetEnableGPUBasedValidation(true);
                        }
                        if let Ok(d2) = d.cast::<ID3D12Debug2>() {
                            d2.SetGPUBasedValidationFlags(
                                D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                            );
                        }
                    }
                }
            }
        }
        if safety::dred_enabled() {
            use windows::Win32::Graphics::Direct3D12::{ID3D12DeviceRemovedExtendedDataSettings, D3D12_DRED_ENABLEMENT_FORCED_ON};
            let mut settings: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            D3D12GetDebugInterface(&mut settings).map_err(|e| format!("DRED settings: {e}"))?;
            let settings = settings.expect("DRED settings unavailable");
            settings.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
            settings.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
        }

        let flags = if enable_debug || enable_gbv {
            DXGI_CREATE_FACTORY_DEBUG
        } else {
            DXGI_CREATE_FACTORY_FLAGS(0)
        };
        let factory: IDXGIFactory4 = match CreateDXGIFactory2(flags) {
            Ok(f) => f,
            Err(e) if enable_debug || enable_gbv => {
                safety::log_line(&format!(
                    "INFO: CreateDXGIFactory2(DEBUG) failed ({e:?}); retrying without DXGI_CREATE_FACTORY_DEBUG"
                ));
                CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
                    .map_err(|e2| format!("CreateDXGIFactory2 failed: {e2:?}"))?
            }
            Err(e) => return Err(format!("CreateDXGIFactory2 failed: {e:?}")),
        };

        let adapter: IDXGIAdapter3 = if force_warp {
            factory
                .EnumWarpAdapter()
                .map_err(|e| format!("EnumWarpAdapter failed: {e:?}"))?
        } else {
            pick_hardware_adapter(&factory)?
        };

        let mut dev_opt: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt)
            .map_err(|e| format!("D3D12CreateDevice failed: {e:?}"))?;
        let device = dev_opt.ok_or_else(|| "D3D12CreateDevice returned null".to_string())?;
        let device5: ID3D12Device5 = device
            .cast()
            .map_err(|e| format!("cast ID3D12Device5 failed: {e:?}"))?;
        let device10: Option<ID3D12Device10> = device.cast().ok();
        let caps = probe_caps(&adapter, &device, force_warp);
        let missing = caps.missing_requirements(device10.is_some());
        if !missing.is_empty() {
            return Err(format!(
                "unsupported D3D12 capabilities [missing: {}]: {}",
                missing.join(", "),
                format_caps_report(&caps)
            ));
        }

        Ok(CreatedAdapterDevice {
            factory,
            adapter,
            device,
            device5,
            device10,
            caps,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_capable_hw_caps() -> AdapterCaps {
        AdapterCaps {
            name: "Test GPU".to_string(),
            vendor_id: 0x1002,
            device_id: 0x7550,
            is_warp: false,
            dedicated_vram_bytes: 16u64 << 30,
            local_budget_bytes: 15u64 << 30,
            resource_binding_tier: 3,
            resource_heap_tier: 2,
            tiled_resources_tier: 4,
            highest_shader_model: 0x67,
            raytracing_tier: 11,
            mesh_shader_tier: 10,
            enhanced_barriers_supported: true,
            relaxed_format_casting_supported: true,
            gpu_upload_heap_supported: true,
            depth_bounds_test_supported: true,
            max_gpu_va_bits_per_resource: 47,
            inc_cbv_srv_uav: 32,
            inc_sampler: 16,
            inc_rtv: 32,
            inc_dsv: 304,
            wave_min: 32,
            wave_max: 64,
            view_heap_hr: 0,
            driver: 0x0020_0000_7d1d_07da,
            effective_vendor_id: 0x1002,
            gpu_spoof_detail: None,
            third_party_proxy_dlls: Vec::new(),
        }
    }

    #[test]
    fn enhanced_barriers_requirement_rejects_unsupported_without_win11_lock() {
        let ok_caps = sample_capable_hw_caps();
        assert!(ok_caps.missing_requirements(true).is_empty());

        let mut no_eb = sample_capable_hw_caps();
        no_eb.enhanced_barriers_supported = false;
        let miss = no_eb.missing_requirements(true);
        assert_eq!(miss.len(), 1);
        assert!(miss[0].contains("Enhanced Barriers"));
        assert!(!miss[0].contains("Win11"));

        let miss_no_dev10 = ok_caps.missing_requirements(false);
        assert_eq!(miss_no_dev10.len(), 1);
        assert!(miss_no_dev10[0].contains("Enhanced Barriers"));
    }

    #[test]
    fn gpu_spoof_classifier_catches_optiscaler_and_preserves_hybrid_laptops() {
        // OptiScaler spoofing AMD RX 9070 XT (Wave64 + amdxc64.dll) as RTX 5090 (0x10de)
        let (eff, detail) = classify_gpu_spoof(
            VENDOR_NVIDIA,
            "NVIDIA GeForce RTX 5090",
            64,
            true,
            false,
            false,
            false,
        );
        assert_eq!(eff, VENDOR_AMD);
        assert!(detail.as_deref().unwrap_or("").contains("amdxc64.dll"));

        // Wave64 + NVIDIA without any UMD loaded still trips impossible-wave guard
        let (eff2, detail2) = classify_gpu_spoof(
            VENDOR_NVIDIA,
            "NVIDIA GeForce RTX 5090",
            64,
            false,
            false,
            false,
            false,
        );
        assert_eq!(eff2, VENDOR_AMD);
        assert!(detail2.as_deref().unwrap_or("").contains("WaveLaneCountMax=64"));

        // Hybrid AMD iGPU + real NVIDIA RTX dGPU laptop (both UMDs loaded, Wave32): NO false positive
        let (eff3, detail3) = classify_gpu_spoof(
            VENDOR_NVIDIA,
            "NVIDIA GeForce RTX 5070 Laptop GPU",
            32,
            true,
            true,
            false,
            false,
        );
        assert_eq!(eff3, VENDOR_NVIDIA);
        assert!(detail3.is_none());

        // Authentic AMD RX 9070: NO false positive
        let (eff4, detail4) = classify_gpu_spoof(
            VENDOR_AMD,
            "AMD Radeon RX 9070",
            64,
            true,
            false,
            false,
            false,
        );
        assert_eq!(eff4, VENDOR_AMD);
        assert!(detail4.is_none());

        // WARP never flagged
        let (eff5, detail5) =
            classify_gpu_spoof(0x1414, "Microsoft Basic Render Driver", 64, true, false, false, true);
        assert_eq!(eff5, 0x1414);
        assert!(detail5.is_none());
    }

    #[test]
    fn system32_module_path_distinguishes_os_from_game_proxy() {
        let sys = "c:\\windows\\system32\\";
        assert!(is_system32_module_path("C:\\Windows\\System32\\winmm.dll", sys));
        assert!(is_system32_module_path("\\\\?\\C:\\Windows\\SYSTEM32\\dxgi.dll", sys));
        assert!(is_system32_module_path("C:\\Windows\\SysWOW64\\version.dll", sys));
        assert!(!is_system32_module_path("D:\\gta\\assets\\winmm.dll", sys));
        assert!(!is_system32_module_path("D:\\gta\\assets\\dxgi.dll", sys));
    }
}
