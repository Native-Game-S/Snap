//! Standalone D3D12 capability probe for WARP and Hardware GPU (zero shaders, < 0.5s).

use doomsday_native::adapter::{
    create_adapter_and_device, format_caps_report, probe_hardware_adapter_raw,
    query_loaded_d3d12_core,
};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::Interface;

/// Microsoft D3D12 Agility SDK 1.621.0 exports (`tools/adapter_probe.exe` -> `..\d3d12\D3D12Core.dll`).
#[cfg(not(test))]
mod agility_sdk_exports {
    #[repr(transparent)]
    pub struct AgilitySdkPath(*const u8);
    unsafe impl Sync for AgilitySdkPath {}

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKVersion: u32 = 621;

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKPath: AgilitySdkPath = AgilitySdkPath(c"..\\d3d12\\".as_ptr().cast());

    #[unsafe(link_section = ".drectve")]
    #[used]
    static D3D12_AGILITY_EXPORTS: [u8; 56] =
        *b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";
}

fn probe_rebar_uav(dev: &ID3D12Device, label: &str) {
    let iq = dev.cast::<ID3D12InfoQueue>().ok();
    if let Some(ref q) = iq {
        unsafe { q.ClearStoredMessages() };
    }
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: 65536,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let hp_gu = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
        ..Default::default()
    };
    let mut r_gu: Option<ID3D12Resource> = None;
    let hr_gu = unsafe {
        dev.CreateCommittedResource(
            &hp_gu,
            D3D12_HEAP_FLAG_NONE,
            &rd,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut r_gu,
        )
    };
    let errs_gu = iq
        .as_ref()
        .map_or(0, |q| unsafe { q.GetNumStoredMessages() });
    if let Some(ref q) = iq {
        unsafe { q.ClearStoredMessages() };
    }

    let mut r_gu3: Option<ID3D12Resource> = None;
    let hr_gu3 = if let Ok(dev10) = dev.cast::<ID3D12Device10>() {
        let rd1 = D3D12_RESOURCE_DESC1 {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: 65536,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
        };
        unsafe {
            dev10.CreateCommittedResource3(
                &hp_gu,
                D3D12_HEAP_FLAG_NONE,
                &rd1,
                D3D12_BARRIER_LAYOUT_UNDEFINED,
                None,
                None,
                None,
                &mut r_gu3,
            )
        }
    } else {
        Err(windows_core::Error::from_hresult(windows_core::HRESULT(
            0x8000_4002_u32 as i32,
        )))
    };
    let errs_gu3 = iq
        .as_ref()
        .map_or(0, |q| unsafe { q.GetNumStoredMessages() });
    if let Some(ref q) = iq {
        unsafe { q.ClearStoredMessages() };
    }

    let hp_l1 = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L1,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
    };
    let mut r_l1: Option<ID3D12Resource> = None;
    let hr_l1 = unsafe {
        dev.CreateCommittedResource(
            &hp_l1,
            D3D12_HEAP_FLAG_NONE,
            &rd,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut r_l1,
        )
    };
    let errs_l1 = iq
        .as_ref()
        .map_or(0, |q| unsafe { q.GetNumStoredMessages() });
    if let Some(ref q) = iq {
        unsafe { q.ClearStoredMessages() };
    }

    println!(
        "[{label}] ReBAR+UAV probe: GPU_UPLOAD(CCR)={:?}(msgs={errs_gu}) GPU_UPLOAD(CCR3)={:?}(msgs={errs_gu3}) CUSTOM_WC_L1={:?}(msgs={errs_l1})",
        hr_gu.map(|_| "OK"),
        hr_gu3.map(|_| "OK"),
        hr_l1.map(|_| "OK"),
    );
}

struct CpuProbe {
    brand: String,
    vendor: String,
    profile: &'static str,
    sig: String,
    missing: Vec<&'static str>,
    avx2: bool,
    fma: bool,
    f16c: bool,
    bmi1: bool,
    bmi2: bool,
    adx: bool,
    lzcnt: bool,
    popcnt: bool,
    movbe: bool,
    aes: bool,
    pclmul: bool,
    sse42: bool,
    clzero: bool,
    rdpru: bool,
    mwaitx: bool,
    sse4a: bool,
    rdpid: bool,
    clwb: bool,
}

fn probe_cpu() -> CpuProbe {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{__cpuid, __cpuid_count, _xgetbv};

        let l0 = __cpuid(0);
        let max_std = l0.eax;
        let mut vendor_bytes = [0u8; 12];
        vendor_bytes[0..4].copy_from_slice(&l0.ebx.to_le_bytes());
        vendor_bytes[4..8].copy_from_slice(&l0.edx.to_le_bytes());
        vendor_bytes[8..12].copy_from_slice(&l0.ecx.to_le_bytes());
        let vendor = String::from_utf8_lossy(&vendor_bytes).trim().to_string();

        let (sse42, popcnt, aes, pclmul, movbe, f16c, fma_hw, avx_hw, osxsave) = if max_std >= 1 {
            let l1 = __cpuid(1);
            (
                ((l1.ecx >> 20) & 1) != 0,
                ((l1.ecx >> 23) & 1) != 0,
                ((l1.ecx >> 25) & 1) != 0,
                ((l1.ecx >> 1) & 1) != 0,
                ((l1.ecx >> 22) & 1) != 0,
                ((l1.ecx >> 29) & 1) != 0,
                ((l1.ecx >> 12) & 1) != 0,
                ((l1.ecx >> 28) & 1) != 0,
                ((l1.ecx >> 27) & 1) != 0,
            )
        } else {
            (false, false, false, false, false, false, false, false, false)
        };

        let os_avx = osxsave && (unsafe { _xgetbv(0) } & 0x6) == 0x6;
        let avx = avx_hw && os_avx;
        let fma = fma_hw && os_avx;

        let (avx2, bmi1, bmi2, adx, clwb, rdpid) = if max_std >= 7 {
            let l7 = __cpuid_count(7, 0);
            (
                (((l7.ebx >> 5) & 1) != 0) && os_avx,
                ((l7.ebx >> 3) & 1) != 0,
                ((l7.ebx >> 8) & 1) != 0,
                ((l7.ebx >> 19) & 1) != 0,
                ((l7.ebx >> 24) & 1) != 0,
                ((l7.ecx >> 22) & 1) != 0,
            )
        } else {
            (false, false, false, false, false, false)
        };

        let max_ext = __cpuid(0x8000_0000).eax;
        let (lzcnt, sse4a, mwaitx) = if max_ext >= 0x8000_0001 {
            let e1 = __cpuid(0x8000_0001);
            (
                ((e1.ecx >> 5) & 1) != 0,
                ((e1.ecx >> 6) & 1) != 0,
                ((e1.ecx >> 29) & 1) != 0,
            )
        } else {
            (false, false, false)
        };

        let brand = if max_ext >= 0x8000_0004 {
            let mut buf = [0u8; 48];
            for (i, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].iter().enumerate() {
                let r = __cpuid(*leaf);
                let off = i * 16;
                buf[off..off + 4].copy_from_slice(&r.eax.to_le_bytes());
                buf[off + 4..off + 8].copy_from_slice(&r.ebx.to_le_bytes());
                buf[off + 8..off + 12].copy_from_slice(&r.ecx.to_le_bytes());
                buf[off + 12..off + 16].copy_from_slice(&r.edx.to_le_bytes());
            }
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..end]).split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            vendor.clone()
        };

        let (clzero, rdpru) = if max_ext >= 0x8000_0008 {
            let e8 = __cpuid(0x8000_0008);
            ((e8.ebx & 1) != 0, ((e8.ebx >> 4) & 1) != 0)
        } else {
            (false, false)
        };

        let mut missing = Vec::new();
        for (name, ok) in [
            ("SSE4.2", sse42),
            ("POPCNT", popcnt),
            ("AES-NI", aes),
            ("PCLMULQDQ", pclmul),
            ("MOVBE", movbe),
            ("F16C", f16c),
            ("AVX", avx),
            ("AVX2", avx2),
            ("FMA", fma),
            ("BMI1", bmi1),
            ("BMI2", bmi2),
            ("ADX", adx),
            ("LZCNT", lzcnt),
        ] {
            if !ok {
                missing.push(name);
            }
        }

        // Strict CPUID feature-bit selection (NEVER vendor string):
        // native-zen2 iff ALL 6 console optional features are supported in hardware.
        let all_zen2 = clzero && rdpru && mwaitx && sse4a && rdpid && clwb;
        let profile = if all_zen2 { "native-zen2" } else { "compat" };
        let sig = format!(
            "{profile}:z={}{}{}{}{}{}",
            u8::from(clzero),
            u8::from(rdpru),
            u8::from(mwaitx),
            u8::from(sse4a),
            u8::from(rdpid),
            u8::from(clwb),
        );

        CpuProbe {
            brand,
            vendor,
            profile,
            sig,
            missing,
            avx2,
            fma,
            f16c,
            bmi1,
            bmi2,
            adx,
            lzcnt,
            popcnt,
            movbe,
            aes,
            pclmul,
            sse42,
            clzero,
            rdpru,
            mwaitx,
            sse4a,
            rdpid,
            clwb,
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        CpuProbe {
            brand: "non-x86_64".into(),
            vendor: "unknown".into(),
            profile: "compat",
            sig: "compat:z=000000".into(),
            missing: vec!["x86_64"],
            avx2: false, fma: false, f16c: false, bmi1: false, bmi2: false, adx: false,
            lzcnt: false, popcnt: false, movbe: false, aes: false, pclmul: false, sse42: false,
            clzero: false, rdpru: false, mwaitx: false, sse4a: false, rdpid: false, clwb: false,
        }
    }
}

fn print_cpu_probe(cpu: &CpuProbe) {
    let ok = u8::from(cpu.missing.is_empty());
    println!(
        "CPU: {} (vendor={}) | exe_profile={} | baseline_ok={} | AVX2={} FMA={} F16C={} BMI1={} BMI2={} ADX={} LZCNT={} POPCNT={} MOVBE={} AES={} PCLMUL={} SSE4.2={} | Zen2: CLZERO={} RDPRU={} MWAITX={} SSE4A={} RDPID={} CLWB={}",
        cpu.brand,
        cpu.vendor,
        cpu.profile,
        ok,
        u8::from(cpu.avx2),
        u8::from(cpu.fma),
        u8::from(cpu.f16c),
        u8::from(cpu.bmi1),
        u8::from(cpu.bmi2),
        u8::from(cpu.adx),
        u8::from(cpu.lzcnt),
        u8::from(cpu.popcnt),
        u8::from(cpu.movbe),
        u8::from(cpu.aes),
        u8::from(cpu.pclmul),
        u8::from(cpu.sse42),
        u8::from(cpu.clzero),
        u8::from(cpu.rdpru),
        u8::from(cpu.mwaitx),
        u8::from(cpu.sse4a),
        u8::from(cpu.rdpid),
        u8::from(cpu.clwb),
    );
    println!(
        "@@CPU ok={ok}|brand={}|vendor={}|profile={}|sig={}|missing={}|avx2={}|fma={}|f16c={}|bmi1={}|bmi2={}|adx={}|lzcnt={}|popcnt={}|movbe={}|aes={}|pclmul={}|sse42={}|clzero={}|rdpru={}|mwaitx={}|sse4a={}|rdpid={}|clwb={}",
        cpu.brand.replace('|', " "),
        cpu.vendor.replace('|', " "),
        cpu.profile,
        cpu.sig,
        cpu.missing.join("、"),
        u8::from(cpu.avx2),
        u8::from(cpu.fma),
        u8::from(cpu.f16c),
        u8::from(cpu.bmi1),
        u8::from(cpu.bmi2),
        u8::from(cpu.adx),
        u8::from(cpu.lzcnt),
        u8::from(cpu.popcnt),
        u8::from(cpu.movbe),
        u8::from(cpu.aes),
        u8::from(cpu.pclmul),
        u8::from(cpu.sse42),
        u8::from(cpu.clzero),
        u8::from(cpu.rdpru),
        u8::from(cpu.mwaitx),
        u8::from(cpu.sse4a),
        u8::from(cpu.rdpid),
        u8::from(cpu.clwb),
    );
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--launch-check") {
        let cpu = probe_cpu();
        print_cpu_probe(&cpu);

        let (caps, missing) = probe_hardware_adapter_raw().unwrap_or_else(|e| {
            println!("@@ADAPTER ok=0 error={e}");
            println!("Adapter check failed: {e}");
            std::process::exit(1)
        });
        let d = caps.driver;
        let drv_ver = format!(
            "{}.{}.{}.{}",
            d >> 48,
            (d >> 32) & 0xffff,
            (d >> 16) & 0xffff,
            d & 0xffff
        );
        let ok = if missing.is_empty() { 1 } else { 0 };
        println!("{}", format_caps_report(&caps));
        if let Some(core) = query_loaded_d3d12_core() {
            println!(
                "@@D3D12CORE path={}|version={}|sdk={}|bundled={}",
                core.path.replace('|', " "),
                core.file_version.replace('|', " "),
                core.sdk_version.map(|v| v.to_string()).unwrap_or_else(|| "0".to_string()),
                u8::from(!core.from_system32),
            );
        }
        println!(
            "@@ADAPTER ok={ok}|name={}|vendor={:#06x}|device={:#06x}|driver={d:016x}|driver_version={drv_ver}|wave={}|vram_mb={}|view_heap_hr={:#010x}|rebar={}|missing={}",
            caps.name.replace('|', " "),
            caps.vendor_id,
            caps.device_id,
            caps.wave(),
            caps.dedicated_vram_bytes / (1024 * 1024),
            caps.view_heap_hr,
            u8::from(caps.gpu_upload_heap_supported),
            missing.join("、"),
        );
        if !missing.is_empty() {
            println!("Adapter check failed: missing {}", missing.join(", "));
            std::process::exit(1);
        }
        if !cpu.missing.is_empty() {
            println!("CPU check failed: missing {}", cpu.missing.join(", "));
            std::process::exit(1);
        }
        return;
    }
    println!("=== Probing WARP Software Adapter (Debug Layer ON, DRED OFF) ===");
    match create_adapter_and_device(true, true, false) {
        Ok(c) => {
            println!("{}", format_caps_report(&c.caps));
            probe_rebar_uav(&c.device, "WARP");
        }
        Err(e) => eprintln!("WARP probe FAILED: {e}"),
    }

    println!("\n=== Probing Hardware GPU Adapter (Debug Layer ON, DRED OFF) ===");
    match create_adapter_and_device(false, true, false) {
        Ok(c) => {
            println!("{}", format_caps_report(&c.caps));
            probe_rebar_uav(&c.device, "HW");
        }
        Err(e) => eprintln!("Hardware probe FAILED: {e}"),
    }
}
