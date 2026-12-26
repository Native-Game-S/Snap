//! Phase 1.2 / Step 2: Pure Native Unified `BIG0` (`CUSTOM(WRITE_BACK, L0) | ALLOW_UNORDERED_ACCESS`).
//!
//! Replaces RAGE's Xbox UMA `BIG0` (`0x01e86440`, `0x0247ac20`, `0x02473090`, `0x024731c0`,
//! `0x02481c30`, `0x003d0e20`) with:
//! - Unified Contiguous Write-Back `L0` `BIG0` (`R0` 27 MiB + `R1` 47 MiB + `R2` 100 MiB + `P380` 64 MiB):
//!   a single native `CUSTOM(WRITE_BACK, L0) | ALLOW_UNORDERED_ACCESS` resource
//!   (`GetCustomHeapProperties(0, D3D12_HEAP_TYPE_READBACK)`) persistent-mapped directly into
//!   CPU address space (`[0x75df140] = big0_vbase`, `PAGE_READWRITE` CPU-cacheable, matching Xbox
//!   `0x01e86661` `0x2004` cacheable `BIG0_R2`), with its real PC `ID3D12Resource*` in `[0x75df108]`
//!   and real PC GPU VA in `[0x75df120]` & `[0x75df138]`.
//!   - **0 bytes/frame `CopyBufferRegion`**, 0 `VirtualAlloc` `DescSpace`, 0 staging partner, 0 `clwb`!

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_READBACK,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    D3D12_RESOURCE_FLAGS, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATES,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Device, ID3D12Heap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::{Interface, PCWSTR};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::{device, safety};

// RAGE EXE RVAs (game_scarlett_master.exe v1.0.2.1)
const RVA_BIG0_READY: usize = 0x075df0e0;
const RVA_BIG0_BUF: usize = 0x075df0e8;
const RVA_BIG0_FLAGS: usize = 0x075df0f6;
const RVA_BIG0_RES: usize = 0x075df108;
const RVA_BIG0_GPU_VA: usize = 0x075df120;
const RVA_BIG0_SRV: usize = 0x075df128;
const RVA_BIG0_UAV: usize = 0x075df130;
const RVA_BIG0_R0_GPU: usize = 0x075df138;
const RVA_BIG0_VBASE: usize = 0x075df140;
const RVA_BIG0_R1_BASE: usize = 0x075df148;
const RVA_BIG0_R2_BASE: usize = 0x075df150;
const RVA_BIG0_R0_SZ: usize = 0x075df168;
const RVA_BIG0_PFNS: usize = 0x075df180;
const RVA_BIG0_RING_BASE: usize = 0x075df1b8;
const RVA_BIG0_RING_NODES: usize = 0x075df1c0;
const RVA_BIG0_RING_CNT: usize = 0x075df1c8;
const RVA_BIG0_RING_BLKSZ: usize = 0x075df1cc;
const RVA_BIG0_RING_TOTAL: usize = 0x075df1d0;
const RVA_BIG0_RING_TAIL: usize = 0x075df1d8;
const RVA_BIG0_RING_HEAD: usize = 0x075df1e0;
const RVA_BIG0_RING_CONST32: usize = 0x075df1e8;
const RVA_BIG0_RING_CONST8: usize = 0x075df208;
const RVA_BIG0_RING_CONST4: usize = 0x075df210;

// RAGE EXE helper RVAs
const RVA_SGA_BUF_CTOR: usize = 0x00320090;
const RVA_RAGE_HEAP_ALLOC: usize = 0x04f97130;
const RVA_RING_CONST_SRC: usize = 0x0615c240;
const RVA_SGA_BUFFER_CPP_VTBL: usize = 0x061e0360;
const RVA_RELEASE_SRV_VIEW: usize = 0x006b9a20;
const RVA_RELEASE_UAV_VIEW: usize = 0x01b78860;
const RVA_BUF_DTOR_BASE: usize = 0x04fafd60;
const RVA_BUF_RESET_BASE: usize = 0x0501f480;
const RVA_P380_INIT_INNER: usize = 0x05acf100;
const RVA_P380_ALLOC_ORIG: usize = 0x000f9f00;

/// 64 MiB dedicated 256B-aligned `p380` constant-buffer arena inside unified `BIG0` (`GPU_UPLOAD`),
/// giving 262,144 256-byte units (~3.5x RAGE's 18 MiB `p380` pool) within 32-bit `BIG0_SRV` offsets.
const P380_UNIFIED_SZ: u64 = 64 * 1024 * 1024;

#[inline]
pub fn exe_base() -> usize {
    static BASE: OnceLock<usize> = OnceLock::new();
    *BASE.get_or_init(|| unsafe { GetModuleHandleW(std::ptr::null()) as usize })
}

#[inline]
unsafe fn write_exe<T>(rva: usize, val: T) {
    unsafe { ((exe_base() + rva) as *mut T).write(val) };
}

#[inline]
unsafe fn read_exe<T: Copy>(rva: usize) -> T {
    unsafe { ((exe_base() + rva) as *const T).read() }
}

fn create_buffer_with_heap(
    device: &ID3D12Device,
    size: u64,
    heap: &D3D12_HEAP_PROPERTIES,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
    name: &str,
    debug_enabled: bool,
) -> Result<ID3D12Resource, String> {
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
        device
            .CreateCommittedResource(
                heap,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                initial_state,
                None,
                &mut res,
            )
            .map_err(|e| format!("CreateCommittedResource({name}, {size}B) failed: {e:?}"))?;
    }
    let r = res.ok_or_else(|| format!("CreateCommittedResource({name}) returned null"))?;
    if crate::diag_ar::prio_enabled() {
        crate::diag_ar::maybe_prio(device, &r, heap, flags);
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(device, &r, crate::vram_ledger::Cat::Big0Buf);
    }
    if debug_enabled {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = r.SetName(PCWSTR(wide.as_ptr()));
        }
    }
    Ok(r)
}

#[allow(dead_code)]
pub struct Big0State {
    #[allow(dead_code)]
    pub gpu_heap: Option<ID3D12Heap>,
    pub gpu_res: ID3D12Resource,
    pub gpu_res_mod4: Option<ID3D12Resource>,
    pub gpu_res_mod8: Option<ID3D12Resource>,
    pub gpu_res_raw: usize,
    pub gpu_res_mod4_raw: usize,
    pub gpu_res_mod8_raw: usize,
    pub gpu_va: u64,
    pub gpu_total_sz: u64,
    pub big0_vbase: u64,
    pub r0_sz: u64,
    pub r1_cpu_base: u64,
    pub r1_sz: u64,
    pub r2_cpu_base: u64,
    pub r2_sz: u64,
    pub p380_vbase: u64,
    pub p380_sz: u64,
}
unsafe impl Send for Big0State {}
unsafe impl Sync for Big0State {}

static BIG0: OnceLock<Big0State> = OnceLock::new();
static EXE_BIG0_META: AtomicPtr<u64> = AtomicPtr::new(std::ptr::null_mut());

/// Records the `.gta6pc` 64-byte `g_pc_big0_meta` pointer passed by the Early EntryPoint trampoline.
/// Layout: `[mod4_raw, mod8_raw, total_sz, prof_active, cbv_cnt, srv_cnt, uav_cnt, audit_cb]`.
pub fn set_exe_big0_meta_ptr(ptr: *mut u64) {
    EXE_BIG0_META.store(ptr, Ordering::Release);
}

pub fn set_exe_audit_cb(cb_addr: u64) {
    let ptr = EXE_BIG0_META.load(Ordering::Acquire);
    if !ptr.is_null() {
        unsafe {
            let slot = &*(ptr.add(7) as *const AtomicU64);
            slot.store(cb_addr, Ordering::Release);
        }
    }
}

#[inline]
pub fn set_prof_active(active: bool) {
    let ptr = EXE_BIG0_META.load(Ordering::Acquire);
    if !ptr.is_null() {
        unsafe {
            let slot = &*(ptr.add(3) as *const AtomicU64);
            slot.store(u64::from(active), Ordering::Release);
        }
    }
}

#[inline]
pub fn take_exe_desc_counts() -> (u64, u64, u64) {
    let ptr = EXE_BIG0_META.load(Ordering::Acquire);
    if ptr.is_null() {
        return (0, 0, 0);
    }
    unsafe {
        let cbv = (*(ptr.add(4) as *const AtomicU64)).load(Ordering::Relaxed);
        let srv = (*(ptr.add(5) as *const AtomicU64)).load(Ordering::Relaxed);
        let uav = (*(ptr.add(6) as *const AtomicU64)).load(Ordering::Relaxed);
        (cbv, srv, uav)
    }
}

#[inline]
pub fn state() -> Option<&'static Big0State> {
    BIG0.get()
}

/// Returns `(gpu_heap_bytes, cpu_vbase, cpu_vend)` for `BIG0` unified `GPU_UPLOAD` memory accounting.
#[inline]
pub fn mem_info() -> (u64, u64, u64) {
    let Some(s) = state() else {
        return (0, 0, 0);
    };
    let aligned = (s.gpu_total_sz + 65535) & !65535;
    let heap_sz = if s.gpu_heap.is_some() {
        196_608 + aligned
    } else {
        s.gpu_total_sz
    };
    (heap_sz, s.big0_vbase, s.big0_vbase.saturating_add(s.gpu_total_sz))
}

#[inline]
pub fn is_big0_res_raw(res_raw: usize) -> bool {
    let Some(s) = state() else { return false };
    res_raw != 0
        && (res_raw == s.gpu_res_raw
            || res_raw == s.gpu_res_mod4_raw
            || res_raw == s.gpu_res_mod8_raw)
}

#[inline]
pub fn res_width_fast(res_raw: usize) -> Option<u64> {
    if res_raw == 0 {
        return None;
    }
    let s = state()?;
    if res_raw == s.gpu_res_raw {
        return Some(s.gpu_total_sz);
    }
    if res_raw == s.gpu_res_mod4_raw {
        return Some(s.gpu_total_sz + 131_072);
    }
    if res_raw == s.gpu_res_mod8_raw {
        return Some(s.gpu_total_sz + 65_536);
    }
    None
}

/// Replaces `0x01e86440` (`BIG0` allocation & resource creation).
pub extern "C" fn big0_init(
    _sub0a_sz: u64,
    _sub0b_sz: u64,
    r0_sz: u64,
    r1_sz: u64,
    r2_sz: u64,
) -> u8 {
    if BIG0.get().is_some() {
        safety::log_line("ERROR: big0_init called twice while BIG0 is already initialized");
        assert!(false, "big0_init called twice while BIG0 is already initialized");
        return 0;
    }
    let Some(g) = device::gpu() else {
        safety::log_line("FATAL: big0_init called but NativeGpu failed to initialize");
        return 0;
    };
    // Package B (`GTA6_EXP_INFLIGHT_2=1`, default OFF): expand `R1` and `R2` by 1.5x so the
    // expanded `(1, 3, 4, 4, 1, 3)` per-frame BIG0 sub-pool rings fit with comfortable headroom.
    let (r1_eff_sz, r2_eff_sz) = if crate::frame_ring::exp_inflight_2() {
        (
            (r1_sz.saturating_add(r1_sz / 2) + 255) & !255,
            (r2_sz.saturating_add(r2_sz / 2) + 255) & !255,
        )
    } else {
        (r1_sz, r2_sz)
    };
    // Add 256 KiB tail headroom for 16-byte LCM alignment of `p390` sub-pools, plus 64 MiB
    // 256B-aligned `p380` arena and 64 KiB trailing SIMD zero guard.
    let r2_alloc_sz = (r2_eff_sz.saturating_add(0x40000) + 255) & !255;
    let p380_off = (r0_sz.saturating_add(r1_eff_sz).saturating_add(r2_alloc_sz) + 255) & !255;
    let gpu_total_sz = p380_off.saturating_add(P380_UNIFIED_SZ).saturating_add(0x10000);

    // Allocate unified BIG0 on CPU-cacheable Write-Back L0 heap (`CUSTOM(WRITE_BACK, L0)` via
    // `GetCustomHeapProperties(0, D3D12_HEAP_TYPE_READBACK)`) at allocation site `0x01e86440`,
    // matching Xbox `0x01e86661` (`0x2004` cacheable `BIG0_R2` read heavily on CPU by `0x03261fd0`
    // and RMW'd by `0x04f141a5`), with `{64K, 128K, 192K}` placed aliases covering all `mod 12` offsets.
    let wb_heap_props =
        unsafe { g.device.GetCustomHeapProperties(0, D3D12_HEAP_TYPE_READBACK) };
    let aligned_total = (gpu_total_sz + 65535) & !65535;
    let placed_pair: Option<(ID3D12Heap, ID3D12Resource, ID3D12Resource, ID3D12Resource)> = (|| {
        let hdesc = D3D12_HEAP_DESC {
            SizeInBytes: 196_608 + aligned_total,
            Properties: wb_heap_props,
            Alignment: 65_536,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut heap_opt: Option<ID3D12Heap> = None;
        unsafe { g.device.CreateHeap(&hdesc, &mut heap_opt).ok()? };
        let heap = heap_opt?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_heap(&heap, crate::vram_ledger::Cat::Big0Heap);
        }
        let mk_placed = |hoff: u64, width: u64| -> Option<ID3D12Resource> {
            let rdesc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: width,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            };
            let mut out: Option<ID3D12Resource> = None;
            unsafe {
                g.device
                    .CreatePlacedResource(
                        &heap,
                        hoff,
                        &rdesc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut out,
                    )
                    .ok()?;
            }
            out
        };
        let r0 = mk_placed(196_608, gpu_total_sz)?;
        let r4 = mk_placed(65_536, gpu_total_sz + 131_072)?;
        let r8 = mk_placed(131_072, gpu_total_sz + 65_536)?;
        Some((heap, r0, r4, r8))
    })();

    let (gpu_heap, gpu_res, gpu_res_mod4, gpu_res_mod8) = if let Some((h, r0, r4, r8)) = placed_pair
    {
        (Some(h), r0, Some(r4), Some(r8))
    } else {
        let r = match create_buffer_with_heap(
            &g.device,
            gpu_total_sz,
            &wb_heap_props,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COMMON,
            "NAT_BIG0_UNIFIED_WB_L0",
            g.debug_enabled,
        ) {
            Ok(r) => r,
            Err(e) => {
                safety::log_line(&format!("FATAL: BIG0 unified CUSTOM(WRITE_BACK, L0) failed: {e}"));
                return 0;
            }
        };
        (None, r, None, None)
    };
    let mut mapped: *mut c_void = std::ptr::null_mut();
    if let Err(e) = unsafe { gpu_res.Map(0, None, Some(&mut mapped)) } {
        safety::log_line(&format!("FATAL: BIG0 unified CUSTOM(WRITE_BACK, L0) Map failed: {e:?}"));
        return 0;
    }
    unsafe { std::ptr::write_bytes(mapped.cast::<u8>(), 0, gpu_total_sz as usize) };
    let big0_vbase = mapped as u64;
    let r1_cpu_base = big0_vbase.saturating_add(r0_sz);
    let r2_cpu_base = r1_cpu_base.saturating_add(r1_eff_sz);
    let p380_vbase = big0_vbase.saturating_add(p380_off);
    let gpu_va = unsafe { gpu_res.GetGPUVirtualAddress() };
    let gpu_res_raw = gpu_res.as_raw() as usize;
    let gpu_res_mod4_raw = gpu_res_mod4.as_ref().map_or(0, |r| r.as_raw() as usize);
    let gpu_res_mod8_raw = gpu_res_mod8.as_ref().map_or(0, |r| r.as_raw() as usize);
    let meta_ptr = EXE_BIG0_META.load(Ordering::Acquire);
    if !meta_ptr.is_null() {
        unsafe {
            meta_ptr.add(0).write(gpu_res_mod4_raw as u64);
            meta_ptr.add(1).write(gpu_res_mod8_raw as u64);
            meta_ptr.add(2).write(gpu_total_sz);
        }
    }

    unsafe {
        write_exe::<u64>(RVA_BIG0_R0_GPU, gpu_va);
        write_exe::<u64>(RVA_BIG0_VBASE, big0_vbase);
        write_exe::<u64>(RVA_BIG0_R1_BASE, r1_cpu_base);
        write_exe::<u64>(RVA_BIG0_R2_BASE, r2_cpu_base);
        write_exe::<u64>(RVA_BIG0_PFNS, 0);

        let ctor: extern "C" fn(*mut c_void, u32, u32, u8, u32, u8, u8, u8) =
            std::mem::transmute(exe_base() + RVA_SGA_BUF_CTOR);
        ctor(
            (exe_base() + RVA_BIG0_BUF) as *mut c_void,
            (gpu_total_sz >> 2) as u32,
            4,
            1,
            0x19f,
            1,
            0x27,
            0,
        );
        let res_owned = gpu_res.clone().into_raw();
        write_exe::<*mut c_void>(RVA_BIG0_RES, res_owned);
        write_exe::<u64>(RVA_BIG0_GPU_VA, gpu_va);
        let big0_buf = exe_base() + RVA_BIG0_BUF;
        let uflags = *((big0_buf + 0x0e) as *const u16);
        let mflags = *((big0_buf + 0x10) as *const u16);
        crate::buffer::register_big0_buf(big0_buf, gpu_res.clone(), gpu_va, big0_vbase, gpu_total_sz, uflags, mflags);
    }

    crate::desc_pool::note_big0_layout(r0_sz, r0_sz.saturating_add(r1_eff_sz), p380_off);
    let _ = BIG0.set(Big0State {
        gpu_heap,
        gpu_res,
        gpu_res_mod4,
        gpu_res_mod8,
        gpu_res_raw,
        gpu_res_mod4_raw,
        gpu_res_mod8_raw,
        gpu_va,
        gpu_total_sz,
        big0_vbase,
        r0_sz,
        r1_cpu_base,
        r1_sz: r1_eff_sz,
        r2_cpu_base,
        r2_sz: r2_alloc_sz,
        p380_vbase,
        p380_sz: P380_UNIFIED_SZ,
    });

    safety::log_line(&format!(
        "BIG0 Unified WB_L0 (CUSTOM(WRITE_BACK,L0)|UAV, placed={}, 0 runtime copies, 0 DescSpace VirtualAlloc): cpu={big0_vbase:#x} gpu={gpu_va:#x} total={:.2} MiB (R0={:.1}M R1={:.1}M R2={:.1}M)",
        BIG0.get().is_some_and(|s| s.gpu_heap.is_some()),
        gpu_total_sz as f64 / (1024.0 * 1024.0),
        r0_sz as f64 / (1024.0 * 1024.0),
        r1_eff_sz as f64 / (1024.0 * 1024.0),
        r2_alloc_sz as f64 / (1024.0 * 1024.0),
    ));
    1
}

/// Replaces `0x0247ac20` (`BIG0` transient ring allocator init).
pub extern "C" fn big0_ring_init(_orig_base: u64, block_count: u32, block_size: u32) {
    let base = state().map_or(_orig_base, |s| s.big0_vbase);
    let total = (block_count as u64).saturating_mul(block_size as u64);
    unsafe {
        write_exe::<u64>(RVA_BIG0_RING_BASE, base);
        write_exe::<u32>(RVA_BIG0_RING_CNT, block_count);
        write_exe::<u32>(RVA_BIG0_RING_BLKSZ, block_size);
        write_exe::<u64>(RVA_BIG0_RING_TOTAL, total);

        let nodes_bytes = (block_count as usize) * 0x58;
        let alloc_fn: extern "C" fn(usize) -> *mut u8 =
            std::mem::transmute(exe_base() + RVA_RAGE_HEAP_ALLOC);
        let nodes = alloc_fn(nodes_bytes);

        let tail_addr = (exe_base() + RVA_BIG0_RING_TAIL) as u64;
        write_exe::<*mut u8>(RVA_BIG0_RING_NODES, nodes);
        write_exe::<*mut u8>(RVA_BIG0_RING_HEAD, nodes);

        let c32 = read_exe::<[u8; 32]>(RVA_RING_CONST_SRC);
        write_exe::<[u8; 32]>(RVA_BIG0_RING_CONST32, c32);
        write_exe::<u64>(RVA_BIG0_RING_CONST8, 0xff09_ffff_ff08_ffff);
        write_exe::<u32>(RVA_BIG0_RING_CONST4, 0xff0a_ffff);

        let mut prev = tail_addr;
        let mut cur_va = base;
        let mut last_node = tail_addr;
        for i in 0..(block_count as usize) {
            let n = nodes.add(i * 0x58);
            let next = if i + 1 < block_count as usize {
                nodes.add((i + 1) * 0x58) as u64
            } else {
                tail_addr
            };
            (n as *mut u64).write(prev);
            (n.add(0x08) as *mut u64).write(next);
            (n.add(0x10) as *mut u64).write(cur_va);
            (n.add(0x18) as *mut u64).write(u64::MAX);
            (n.add(0x20) as *mut u64).write(0);
            (n.add(0x28) as *mut u32).write(u32::MAX);
            (n.add(0x30) as *mut [u8; 16]).write([0u8; 16]);
            (n.add(0x48) as *mut u64).write(0);
            (n.add(0x50) as *mut u32).write(u32::MAX);
            prev = n as u64;
            last_node = n as u64;
            cur_va = cur_va.saturating_add(block_size as u64);
        }
        write_exe::<u64>(RVA_BIG0_RING_TAIL, last_node);
    }
}

/// Replaces `0x024731c0` (release BIG0 views and resource COM ref).
pub extern "C" fn big0_release_views() {
    unsafe {
        let flags = read_exe::<u16>(RVA_BIG0_FLAGS);
        write_exe::<u16>(RVA_BIG0_FLAGS, flags & !4);
        let srv = read_exe::<*mut c_void>(RVA_BIG0_SRV);
        if !srv.is_null() {
            let rel_srv: extern "C" fn(*mut c_void) =
                std::mem::transmute(exe_base() + RVA_RELEASE_SRV_VIEW);
            rel_srv(srv);
            write_exe::<*mut c_void>(RVA_BIG0_SRV, std::ptr::null_mut());
        }
        let uav = read_exe::<*mut c_void>(RVA_BIG0_UAV);
        if !uav.is_null() {
            let rel_uav: extern "C" fn(*mut c_void) =
                std::mem::transmute(exe_base() + RVA_RELEASE_UAV_VIEW);
            rel_uav(uav);
            write_exe::<*mut c_void>(RVA_BIG0_UAV, std::ptr::null_mut());
        }
        let res = read_exe::<*mut c_void>(RVA_BIG0_RES);
        if !res.is_null() {
            let _owned = ID3D12Resource::from_raw(res);
            write_exe::<*mut c_void>(RVA_BIG0_RES, std::ptr::null_mut());
        }
        write_exe::<u16>(RVA_BIG0_FLAGS, flags | 4);
    }
}

/// Replaces `0x02473090` (BIG0 shutdown).
pub extern "C" fn big0_shutdown() {
    crate::buffer::unregister_big0_buf(exe_base() + RVA_BIG0_BUF);
    big0_release_views();
    unsafe {
        let dtor: extern "C" fn(*mut c_void) = std::mem::transmute(exe_base() + RVA_BUF_DTOR_BASE);
        dtor((exe_base() + RVA_BIG0_BUF) as *mut c_void);
    }
}

/// Replaces `0x02481c30` (BIG0 full reset).
pub extern "C" fn big0_reset() {
    big0_shutdown();
    unsafe {
        write_exe::<u8>(RVA_BIG0_READY, 0);
        let reset_fn: extern "C" fn(*mut c_void) =
            std::mem::transmute(exe_base() + RVA_BUF_RESET_BASE);
        reset_fn((exe_base() + RVA_BIG0_BUF) as *mut c_void);
        write_exe::<u64>(RVA_BIG0_BUF, (exe_base() + RVA_SGA_BUFFER_CPP_VTBL) as u64);
        write_exe::<u64>(RVA_BIG0_RES, 0);
        write_exe::<u64>(RVA_BIG0_GPU_VA, 0);
        write_exe::<[u64; 6]>(RVA_BIG0_SRV, [0u64; 6]);
        write_exe::<[u64; 6]>(RVA_BIG0_R0_SZ, [0u64; 6]);
    }
}

#[inline]
const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// Replaces `0x003d0e20`: aligns `(ptr - BIG0_VBASE)` up to `lcm(stride, 16)` so every
/// `p390` StructuredBuffer sub-pool is natively aligned for both `StructureByteStride` and 16B Raw views.
pub extern "C" fn big0_align_stride(ptr: u64, stride: u64) -> u64 {
    let vbase = state().map_or_else(|| unsafe { read_exe::<u64>(RVA_BIG0_VBASE) }, |s| s.big0_vbase);
    let st = stride.max(1);
    let g = gcd_u64(st, 16);
    let lcm = (st / g).saturating_mul(16);
    let off = ptr.wrapping_sub(vbase);
    let rem = off % lcm;
    if rem == 0 {
        ptr
    } else {
        ptr.wrapping_add(lcm - rem)
    }
}

#[inline]
pub fn is_r0_slice(res: *mut c_void, off: u64) -> bool {
    state().is_some_and(|s| res as usize == s.gpu_res_raw && off < s.r0_sz)
}

/// Default-OFF diagnostic (`GTA6_IA_DIAG=1`): classifies whether `va` is already in `BIG0` GPU VA
/// space (`a`) or in `BIG0` CPU virtual range (`b`), without modifying or translating the bound VA.
#[inline]
pub fn diag_ia_branch(va: u64) -> Option<(bool, &'static str, u64, u64)> {
    let s = state()?;
    if va >= s.gpu_va && va < s.gpu_va.saturating_add(s.gpu_total_sz) {
        return Some((true, "big0_gpu", va, va - s.gpu_va));
    }
    if va >= s.big0_vbase && va < s.big0_vbase.saturating_add(s.gpu_total_sz) {
        let off = va - s.big0_vbase;
        let tag = if off < s.r0_sz {
            "big0_cpu_r0"
        } else if off < s.r0_sz + s.r1_sz {
            "big0_cpu_r1"
        } else if va >= s.p380_vbase && va < s.p380_vbase.saturating_add(s.p380_sz) {
            "big0_cpu_p380"
        } else {
            "big0_cpu_r2"
        };
        return Some((false, tag, s.gpu_va + off, off));
    }
    None
}

#[inline]
pub fn is_known_committed_cpu(addr: u64, len: usize) -> bool {
    let Some(s) = state() else { return false };
    let end = addr.saturating_add(len as u64);
    addr >= s.big0_vbase && end <= s.big0_vbase.saturating_add(s.gpu_total_sz)
}

#[inline]
pub fn is_gpu_va(addr: u64) -> bool {
    let Some(s) = state() else { return false };
    addr >= s.gpu_va && addr < s.gpu_va.saturating_add(s.gpu_total_sz)
}

/// Replaces `call 0x05acf100` at `0x05acf0e4`: initializes `p380` inside the 192 MiB 256B-aligned
/// unified `BIG0` (`GPU_UPLOAD`) slice so every `p380` CBV satisfies PC D3D12 256B CBV alignment
/// and remains addressable via 32-bit `BIG0_SRV` byte offsets.
pub extern "C" fn p380_init(orig_base: u64, orig_sz: u64) {
    let (base, sz) = state().map_or((orig_base, orig_sz), |s| (s.p380_vbase, s.p380_sz));
    unsafe {
        let init_fn: extern "C" fn(u64, u64) =
            std::mem::transmute(exe_base() + RVA_P380_INIT_INNER);
        init_fn(base, sz);
    }
}

/// Wraps all 5 `call 0x000f9f00` (`p380_alloc`) sites so every allocation length is rounded up to
/// 256 bytes (`16` × 16B bitmap units), guaranteeing 256B alignment for all `p380` CBVs.
pub extern "C" fn p380_alloc(out_handle: *mut u64, size: u64) {
    let eff_sz = if size == 0 { 0 } else { (size.saturating_add(255)) & !255 };
    unsafe {
        let alloc_fn: extern "C" fn(*mut u64, u64) =
            std::mem::transmute(exe_base() + RVA_P380_ALLOC_ORIG);
        alloc_fn(out_handle, eff_sz);
    }
}
