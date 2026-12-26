//! Per-source process memory accounting (`PrivateUsage` & `WorkingSet`), zero-allocation
//! Job Object memory-limit snapshot formatter, and default-OFF `GTA6_MEM_STATS=1` telemetry.

use std::ffi::c_void;
use std::fmt::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    GetProcessHeap, GetProcessHeaps, MEM_COMMIT, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE,
    MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOPY, VirtualQuery,
};

use crate::{big0, buffer, descriptors, device, image, pipeline, present, safety, shaders, tex_cooked, vmem};

const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PlatformMemStats {
    pub heap_small_live_bytes: u64,
    pub heap_small_count: u64,
    pub heap_large_live_bytes: u64,
    pub heap_large_count: u64,
    pub valloc_calls: u64,
    pub valloc_high_live_bytes: u64,
    pub bink_open_total: u64,
    pub bink_close_total: u64,
    pub bink_live_handles: u64,
    pub bink_live_mf_tracks: u64,
    pub bink_live_iyuv_1f_bytes: u64,
    pub bink_frames_decoded: u64,
    pub ds_open_files: u64,
    pub ds_live_queues: u64,
    pub ds_inflight_reqs: u64,
    pub ds_inflight_buf_bytes: u64,
    pub ds_peak_inflight_buf_bytes: u64,
}

type FnFillPlatformMemStats = unsafe extern "C" fn(*mut PlatformMemStats);

fn query_platform_stats() -> PlatformMemStats {
    static FN: OnceLock<Option<FnFillPlatformMemStats>> = OnceLock::new();
    let f_opt = *FN.get_or_init(|| unsafe {
        let hm = GetModuleHandleA(c"doomsday_platform.dll".as_ptr().cast());
        if hm.is_null() {
            return None;
        }
        let p = GetProcAddress(hm, c"gta6_pc_fill_platform_mem_stats".as_ptr().cast())?;
        Some(std::mem::transmute::<_, FnFillPlatformMemStats>(p))
    });
    let mut out = PlatformMemStats::default();
    if let Some(f) = f_opt {
        unsafe { f(&mut out) };
    }
    out
}

#[repr(C)]
struct Win32HeapSummary {
    cb: u32,
    cb_allocated: usize,
    cb_committed: usize,
    cb_reserved: usize,
    cb_max_reserve: usize,
}

type FnHeapSummary = unsafe extern "system" fn(HANDLE, u32, *mut Win32HeapSummary) -> i32;

fn heap_walk_enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| std::env::var("GTA6_MEM_STATS_HEAP_WALK").is_ok_and(|v| v.trim() == "1"))
}

fn heap_summary_fn() -> Option<FnHeapSummary> {
    if !heap_walk_enabled() {
        return None;
    }
    static FN: OnceLock<Option<FnHeapSummary>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let hm = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
        if hm.is_null() {
            return None;
        }
        let p = GetProcAddress(hm, c"HeapSummary".as_ptr().cast())?;
        Some(std::mem::transmute::<_, FnHeapSummary>(p))
    })
}

#[derive(Clone, Copy, Default)]
pub struct VadEntry {
    pub base: u64,
    pub committed_bytes: u64,
    pub reserved_span: u64,
}

const TOP_ARENAS: usize = 8;
const TOP_VADS: usize = 10;

#[derive(Clone, Copy, Default)]
pub struct MemSnapshot {
    pub ws_bytes: u64,
    pub peak_ws_bytes: u64,
    pub private_commit_bytes: u64,
    pub peak_commit_bytes: u64,
    pub job_limit_bytes: u64,

    // VirtualQuery whole-process totals
    pub vq_private_total: u64,
    pub vq_mapped_ro: u64,
    pub vq_mapped_rw: u64,
    pub vq_image_ro_rx: u64,
    pub vq_image_rw_cow: u64,

    // VirtualQuery MEM_PRIVATE exclusive partition
    pub vq_priv_vmem_pool: u64,
    pub vq_priv_game_arenas: u64,
    pub vq_priv_thread_stacks: u64,
    pub vq_thread_stack_count: u32,
    pub vq_game_arena_count: u32,
    pub vq_priv_other_vads: u64,
    pub vq_priv_driver_128m_slabs: u64,
    pub vq_driver_128m_slab_count: u32,

    pub top_arenas: [VadEntry; TOP_ARENAS],
    pub top_other_vads: [VadEntry; TOP_VADS],

    // Win32 Heaps (skipped when emergency_oom == true to avoid heap lock contention)
    pub heaps_queried: bool,
    pub heap_count: u32,
    pub default_heap_alloc: u64,
    pub default_heap_commit: u64,
    pub secondary_heaps_alloc: u64,
    pub secondary_heaps_commit: u64,
    pub top_sec_heap_commit: [u64; 4],

    // DXGI Video Memory (skipped when emergency_oom == true)
    pub dxgi_queried: bool,
    pub dxgi_local_usage: u64,
    pub dxgi_local_budget: u64,
    pub dxgi_nonlocal_usage: u64,
    pub dxgi_nonlocal_budget: u64,

    // Native subsystem live counters
    pub vmem_live_counter_bytes: u64,
    pub vmem_warm_cache_bytes: u64,
    pub vmem_r6_saved_bytes: u64,
    pub big0_gpu_upload_bytes: u64,
    pub buf: buffer::BufferMemBreakdown,
    pub tex: tex_cooked::TexCookedMemBreakdown,
    pub img_default_vram_bytes: u64,
    pub img_staging_bytes: u64,
    pub shaders_pak_ram_bytes: u64,
    pub shaders_pak_mmap_ro_bytes: u64,
    pub shaders_index_ram_bytes: u64,
    pub shaders_names_ram_bytes: u64,
    pub pso_disk_backing_ram_bytes: u64,
    pub pso_compiled_count: u64,
    pub pso_created_count: u64,
    pub pso_unique_rootsig_count: u64,
    pub desc_meta_ram_bytes: u64,
    pub desc_mirror_ram_bytes: u64,
    pub plat: PlatformMemStats,
}

#[inline]
fn insert_top_vad<const N: usize>(arr: &mut [VadEntry; N], entry: VadEntry) {
    if entry.committed_bytes < 4 * 1024 * 1024 {
        return;
    }
    let mut min_idx = 0usize;
    let mut min_val = arr[0].committed_bytes;
    for (i, it) in arr.iter().enumerate().skip(1) {
        if it.committed_bytes < min_val {
            min_val = it.committed_bytes;
            min_idx = i;
        }
    }
    if entry.committed_bytes > min_val {
        arr[min_idx] = entry;
    }
}

fn sort_vads_desc<const N: usize>(arr: &mut [VadEntry; N]) {
    for i in 0..N {
        for j in (i + 1)..N {
            if arr[j].committed_bytes > arr[i].committed_bytes {
                arr.swap(i, j);
            }
        }
    }
}

/// Zero-heap-allocation whole-process memory snapshot.
/// Safe to invoke inside `JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT` when `emergency_oom == true`.
pub fn collect_snapshot(emergency_oom: bool) -> MemSnapshot {
    let (ws_b, peak_ws_b, cm_b, peak_cm_b) = safety::process_memory_bytes();
    let mut snap = MemSnapshot {
        ws_bytes: ws_b,
        peak_ws_bytes: peak_ws_b,
        private_commit_bytes: cm_b,
        peak_commit_bytes: peak_cm_b,
        job_limit_bytes: safety::active_job_memory_limit_bytes() as u64,
        ..Default::default()
    };

    // 1. Lock-free atomic counters across all subsystems
    let mut vm_st = vmem::NativeVmemStats::default();
    vmem::fill_stats(&mut vm_st);
    snap.vmem_live_counter_bytes = vm_st.live_pages.saturating_mul(65536);
    snap.vmem_warm_cache_bytes = vmem::warm_cache_bytes();
    snap.vmem_r6_saved_bytes = vmem::r6_live_saved_bytes();
    let (big0_sz, _, _) = big0::mem_info();
    snap.big0_gpu_upload_bytes = big0_sz;
    snap.buf = buffer::mem_breakdown();
    snap.tex = tex_cooked::mem_breakdown();
    let (img_vram, img_stg) = image::mem_breakdown();
    snap.img_default_vram_bytes = img_vram;
    snap.img_staging_bytes = img_stg;
    let (sh_pak, sh_mmap, sh_idx, sh_nm) = shaders::cpu_ram_breakdown();
    snap.shaders_pak_ram_bytes = sh_pak;
    snap.shaders_pak_mmap_ro_bytes = sh_mmap;
    snap.shaders_index_ram_bytes = sh_idx;
    snap.shaders_names_ram_bytes = sh_nm;
    let (pso_bak, pso_comp, pso_cre, pso_rs) = pipeline::cpu_ram_breakdown();
    snap.pso_disk_backing_ram_bytes = pso_bak;
    snap.pso_compiled_count = pso_comp;
    snap.pso_created_count = pso_cre;
    snap.pso_unique_rootsig_count = pso_rs;
    let (desc_meta, desc_mir) = descriptors::cpu_ram_breakdown();
    snap.desc_meta_ram_bytes = desc_meta;
    snap.desc_mirror_ram_bytes = desc_mir;
    snap.plat = query_platform_stats();

    // 2. Linear O(1)-stack VirtualQuery walk over 64-bit user address space
    let (pool_lo, pool_hi) = vmem::streaming_pool_range();
    let mut cur_vad_base: u64 = 0;
    let mut cur_vad_end: u64 = 0;
    let mut cur_vad_commit: u64 = 0;
    let mut cur_vad_type: u32 = 0;
    let mut cur_vad_guard: bool = false;

    let flush_vad = |s: &mut MemSnapshot,
                     vbase: u64,
                     vend: u64,
                     vcommit: u64,
                     vtype: u32,
                     vguard: bool| {
        if vbase == 0 || vcommit == 0 || vtype != MEM_PRIVATE {
            return;
        }
        let span = vend.saturating_sub(vbase);
        if pool_hi > pool_lo && vbase >= pool_lo && vbase < pool_hi {
            s.vq_priv_vmem_pool = s.vq_priv_vmem_pool.saturating_add(vcommit);
        } else if vguard {
            s.vq_priv_thread_stacks = s.vq_priv_thread_stacks.saturating_add(vcommit);
            s.vq_thread_stack_count = s.vq_thread_stack_count.saturating_add(1);
        } else {
            if span == 128 * 1024 * 1024 && vcommit == 128 * 1024 * 1024 {
                s.vq_priv_driver_128m_slabs =
                    s.vq_priv_driver_128m_slabs.saturating_add(vcommit);
                s.vq_driver_128m_slab_count = s.vq_driver_128m_slab_count.saturating_add(1);
            }
            s.vq_priv_other_vads = s.vq_priv_other_vads.saturating_add(vcommit);
            insert_top_vad(
                &mut s.top_other_vads,
                VadEntry {
                    base: vbase,
                    committed_bytes: vcommit,
                    reserved_span: span,
                },
            );
        }
    };

    let mut addr: usize = 0x10000;
    const USER_VA_MAX: usize = 0x0000_7FFF_FFFE_0000;
    while addr < USER_VA_MAX {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let got = unsafe {
            VirtualQuery(
                addr as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 || mbi.RegionSize == 0 {
            break;
        }
        let reg_base = mbi.BaseAddress as u64;
        let reg_end = reg_base.saturating_add(mbi.RegionSize as u64);
        let alloc_base = mbi.AllocationBase as u64;

        if alloc_base != cur_vad_base {
            flush_vad(
                &mut snap,
                cur_vad_base,
                cur_vad_end,
                cur_vad_commit,
                cur_vad_type,
                cur_vad_guard,
            );
            cur_vad_base = alloc_base;
            cur_vad_end = reg_end;
            cur_vad_commit = 0;
            cur_vad_type = mbi.Type;
            cur_vad_guard = false;
        } else {
            cur_vad_end = reg_end;
        }

        if (mbi.Protect & PAGE_GUARD) != 0 {
            cur_vad_guard = true;
        }

        if mbi.State == MEM_COMMIT {
            let sz = mbi.RegionSize as u64;
            cur_vad_commit = cur_vad_commit.saturating_add(sz);
            let base_prot = mbi.Protect & 0xFF;
            let is_writable = matches!(
                base_prot,
                PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
            );
            match mbi.Type {
                MEM_PRIVATE => {
                    snap.vq_private_total = snap.vq_private_total.saturating_add(sz);
                }
                MEM_MAPPED => {
                    if is_writable {
                        snap.vq_mapped_rw = snap.vq_mapped_rw.saturating_add(sz);
                    } else {
                        snap.vq_mapped_ro = snap.vq_mapped_ro.saturating_add(sz);
                    }
                }
                MEM_IMAGE => {
                    if is_writable {
                        snap.vq_image_rw_cow = snap.vq_image_rw_cow.saturating_add(sz);
                    } else if base_prot != PAGE_NOACCESS || base_prot == PAGE_READONLY {
                        snap.vq_image_ro_rx = snap.vq_image_ro_rx.saturating_add(sz);
                    }
                }
                _ => {}
            }
        }

        let next = reg_end as usize;
        if next <= addr {
            break;
        }
        addr = next;
    }
    flush_vad(
        &mut snap,
        cur_vad_base,
        cur_vad_end,
        cur_vad_commit,
        cur_vad_type,
        cur_vad_guard,
    );
    sort_vads_desc(&mut snap.top_arenas);
    sort_vads_desc(&mut snap.top_other_vads);

    CACHED_VQ_PRIV_TOTAL.store(snap.vq_private_total, Ordering::Relaxed);
    CACHED_GAME_ARENAS_BYTES.store(snap.vq_priv_game_arenas, Ordering::Relaxed);
    CACHED_IMG_COW_STACK_BYTES.store(
        snap.vq_image_rw_cow
            .saturating_add(snap.vq_priv_thread_stacks),
        Ordering::Relaxed,
    );

    if !emergency_oom {
        // 3. Win32 Heaps summary (non-OOM path only)
        if let Some(hs_fn) = heap_summary_fn() {
            let def_heap = unsafe { GetProcessHeap() };
            let mut handles: [HANDLE; 64] = [std::ptr::null_mut(); 64];
            let total_heaps = unsafe { GetProcessHeaps(64, handles.as_mut_ptr()) };
            snap.heaps_queried = true;
            snap.heap_count = total_heaps;
            let n = (total_heaps as usize).min(handles.len());
            for &h in &handles[..n] {
                if h.is_null() {
                    continue;
                }
                let mut hs = Win32HeapSummary {
                    cb: std::mem::size_of::<Win32HeapSummary>() as u32,
                    cb_allocated: 0,
                    cb_committed: 0,
                    cb_reserved: 0,
                    cb_max_reserve: 0,
                };
                if unsafe { hs_fn(h, 0, &mut hs) } != 0 {
                    let alloc_b = hs.cb_allocated as u64;
                    let comm_b = hs.cb_committed as u64;
                    if h == def_heap {
                        snap.default_heap_alloc = alloc_b;
                        snap.default_heap_commit = comm_b;
                    } else {
                        snap.secondary_heaps_alloc =
                            snap.secondary_heaps_alloc.saturating_add(alloc_b);
                        snap.secondary_heaps_commit =
                            snap.secondary_heaps_commit.saturating_add(comm_b);
                        let mut min_i = 0usize;
                        for k in 1..4 {
                            if snap.top_sec_heap_commit[k] < snap.top_sec_heap_commit[min_i] {
                                min_i = k;
                            }
                        }
                        if comm_b > snap.top_sec_heap_commit[min_i] {
                            snap.top_sec_heap_commit[min_i] = comm_b;
                        }
                    }
                }
            }
            snap.top_sec_heap_commit.sort_unstable_by(|a, b| b.cmp(a));
            CACHED_DEF_HEAP_COMMIT.store(snap.default_heap_commit, Ordering::Relaxed);
            CACHED_SEC_HEAP_COMMIT.store(snap.secondary_heaps_commit, Ordering::Relaxed);
        }

        // 4. DXGI Local (VRAM) and NonLocal (Shared System RAM) usage
        if let Some(g) = device::try_gpu() {
            let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let mut nonloc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let ok1 = unsafe {
                g.adapter
                    .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
            }
            .is_ok();
            let ok2 = unsafe {
                g.adapter
                    .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nonloc)
            }
            .is_ok();
            if ok1 || ok2 {
                snap.dxgi_queried = true;
                snap.dxgi_local_usage = loc.CurrentUsage;
                snap.dxgi_local_budget = loc.Budget;
                snap.dxgi_nonlocal_usage = nonloc.CurrentUsage;
                snap.dxgi_nonlocal_budget = nonloc.Budget;
            }
        }
    }

    snap
}

/// Fixed-capacity stack `core::fmt::Write` buffer (`0` heap allocations).
pub struct StackTextBuf<const CAP: usize> {
    buf: [u8; CAP],
    len: usize,
}

impl<const CAP: usize> StackTextBuf<CAP> {
    #[inline]
    pub const fn new() -> Self {
        Self {
            buf: [0u8; CAP],
            len: 0,
        }
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        unsafe { std::str::from_utf8_unchecked(&self.buf[..self.len]) }
    }
}

impl<const CAP: usize> std::fmt::Write for StackTextBuf<CAP> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let rem = CAP.saturating_sub(self.len);
        if rem == 0 {
            return Ok(());
        }
        let b = s.as_bytes();
        let copy_n = b.len().min(rem);
        self.buf[self.len..self.len + copy_n].copy_from_slice(&b[..copy_n]);
        self.len += copy_n;
        Ok(())
    }
}

#[inline]
fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Formats a complete, human-readable per-source `PrivateUsage` & `VRAM` breakdown into `out`
/// with **zero heap allocations**.
pub fn format_snapshot_zero_alloc<const CAP: usize>(
    out: &mut StackTextBuf<CAP>,
    tag: &str,
    frame: u64,
    t_anc: f64,
    s: &MemSnapshot,
) {
    let pct = if s.job_limit_bytes > 0 {
        (s.private_commit_bytes as f64 * 100.0) / (s.job_limit_bytes as f64)
    } else {
        0.0
    };
    let kernel_wddm_commit = s
        .private_commit_bytes
        .saturating_sub(s.vq_private_total.saturating_add(s.vq_image_rw_cow));

    // Known items residing inside Default Process Heap (`GetProcessHeap()` / Rust `std::alloc`)
    let known_rust_heap = s
        .shaders_pak_ram_bytes
        .saturating_add(s.shaders_index_ram_bytes)
        .saturating_add(s.shaders_names_ram_bytes)
        .saturating_add(s.pso_disk_backing_ram_bytes)
        .saturating_add(s.tex.sidecar_index_ram_bytes)
        .saturating_add(s.tex.zlib_tls_ram_bytes)
        .saturating_add(s.desc_meta_ram_bytes)
        .saturating_add(s.plat.heap_small_live_bytes)
        .saturating_add(s.plat.ds_inflight_buf_bytes);

    let d3d_cpu_visible_heaps = s
        .big0_gpu_upload_bytes
        .saturating_add(s.buf.upload_slab_total_bytes)
        .saturating_add(s.buf.upload_ded_bytes)
        .saturating_add(s.buf.readback_ded_bytes)
        .saturating_add(s.buf.upload_dma_ring_bytes)
        .saturating_add(s.tex.async_staging_bytes)
        .saturating_add(s.img_staging_bytes);

    let total_win32_heaps_commit = s
        .default_heap_commit
        .saturating_add(s.secondary_heaps_commit);
    let known_large_valloc = s
        .plat
        .heap_large_live_bytes
        .saturating_add(s.plat.valloc_high_live_bytes);
    let is_warp = device::try_gpu().is_some_and(|g| g.caps.is_warp);
    let non_heap_priv_pool = if s.heaps_queried {
        s.vq_priv_other_vads
            .saturating_sub(total_win32_heaps_commit.saturating_add(known_large_valloc))
    } else {
        s.vq_priv_other_vads.saturating_sub(known_large_valloc)
    };
    let dxgi_total_vram_backing = s.dxgi_local_usage.saturating_add(s.dxgi_nonlocal_usage);
    let driver_umd_valloc = if is_warp {
        s.dxgi_local_usage.min(non_heap_priv_pool)
    } else {
        // WDDM VidMm pagefile commit backing for resident D3D12 heaps/resources + UMD 128M slabs
        dxgi_total_vram_backing
            .max(s.vq_priv_driver_128m_slabs)
            .min(non_heap_priv_pool)
    };
    let known_non_heap_valloc = known_large_valloc.saturating_add(driver_umd_valloc);
    let unattributed_priv_vads = non_heap_priv_pool.saturating_sub(driver_umd_valloc);

    let explained_commit = s
        .vq_priv_vmem_pool
        .saturating_add(s.vq_priv_game_arenas)
        .saturating_add(s.vq_priv_thread_stacks)
        .saturating_add(s.vq_image_rw_cow)
        .saturating_add(known_non_heap_valloc)
        .saturating_add(if s.heaps_queried {
            total_win32_heaps_commit
        } else {
            known_rust_heap
        })
        .saturating_add(kernel_wddm_commit.min(
            d3d_cpu_visible_heaps.saturating_add(s.dxgi_nonlocal_usage),
        ));
    let explained_pct = if s.private_commit_bytes > 0 {
        ((explained_commit.min(s.private_commit_bytes) as f64) * 100.0)
            / (s.private_commit_bytes as f64)
    } else {
        100.0
    };

    let _ = writeln!(
        out,
        "MEM_BREAKDOWN [{tag}] frame=#{frame} t_anc={t_anc:.2}s | PrivateUsage={:.1} MiB / {:.1} MiB ({pct:.1}% of Job cap, peak={:.1} MiB) | WorkingSet={:.1} MiB (peak={:.1} MiB) | explained>={explained_pct:.1}%",
        mib(s.private_commit_bytes),
        mib(s.job_limit_bytes),
        mib(s.peak_commit_bytes),
        mib(s.ws_bytes),
        mib(s.peak_ws_bytes),
    );
    let _ = writeln!(
        out,
        "  [OS VirtualQuery] MEM_PRIVATE={:.1}M | MEM_IMAGE(rw_cow={:.1}M, ro_rx={:.1}M) | MEM_MAPPED(ro_files={:.1}M [0 commit], rw_views={:.1}M) | Kernel+WDDM_Section_Commit={:.1}M",
        mib(s.vq_private_total),
        mib(s.vq_image_rw_cow),
        mib(s.vq_image_ro_rx),
        mib(s.vq_mapped_ro),
        mib(s.vq_mapped_rw),
        mib(kernel_wddm_commit),
    );
    let _ = writeln!(
        out,
        "  [1. Game CPU Pools] NativeVmem_Pool1={:.1}M (counter={:.1}M, warm_cache={:.1}M, r6_saved={:.1}M) | Game_VirtualArenas(<128G)={:.1}M ({} arenas) | Game_HeapAlloc(>=64K_valloc={:.1}M/{}blk, <64K_heap={:.1}M/{}blk, >=128G_valloc={:.1}M)",
        mib(s.vq_priv_vmem_pool),
        mib(s.vmem_live_counter_bytes),
        mib(s.vmem_warm_cache_bytes),
        mib(s.vmem_r6_saved_bytes),
        mib(s.vq_priv_game_arenas),
        s.vq_game_arena_count,
        mib(s.plat.heap_large_live_bytes),
        s.plat.heap_large_count,
        mib(s.plat.heap_small_live_bytes),
        s.plat.heap_small_count,
        mib(s.plat.valloc_high_live_bytes),
    );
    let _ = writeln!(
        out,
        "  [2. D3D12 CPU-Vis] Total={:.1}M => BIG0(GPU_UPLOAD)={:.1}M | BufUploadSlabs={:.1}M(used={:.1}M) | BufUploadDed={:.1}M | BufReadbackDed={:.1}M | BufDmaStaging(UPLOAD)={:.1}M | TexAsyncStaging(UPLOAD)={:.1}M | MappedUpPool={:.1}M | ImgStaging={:.1}M",
        mib(d3d_cpu_visible_heaps),
        mib(s.big0_gpu_upload_bytes),
        mib(s.buf.upload_slab_total_bytes),
        mib(s.buf.upload_slab_used_bytes),
        mib(s.buf.upload_ded_bytes),
        mib(s.buf.readback_ded_bytes),
        mib(s.buf.upload_dma_ring_bytes),
        mib(s.tex.async_staging_bytes),
        mib(s.tex.mapped_upload_pool_bytes),
        mib(s.img_staging_bytes),
    );
    let _ = writeln!(
        out,
        "  [3. D3D12 DEFAULT & DXGI] DXGI_Local_VRAM={:.1}M/{:.1}M | DXGI_NonLocal_SysRAM={:.1}M/{:.1}M | CookedTex_VRAM={:.1}M [PlacedHeaps={:.1}M(live={:.1}M,idle={:.1}M) Small4K={:.1}M(live={:.1}M,idle={:.1}M) SparseTileHeaps={:.1}M(live={:.1}M,idle={:.1}M/{}tex) Committed={:.1}M] | BufDefaultSlabs={:.1}M(used={:.1}M) BufPlacedHeaps={:.1}M(idle={:.1}M) BufDefaultDed={:.1}M(bufs={}) | SpareHeaps=(tex:{:.1}M,tile:{:.1}M,buf:{:.1}M) | ImgDefault_RT_DS_UAV={:.1}M",
        mib(s.dxgi_local_usage),
        mib(s.dxgi_local_budget),
        mib(s.dxgi_nonlocal_usage),
        mib(s.dxgi_nonlocal_budget),
        mib(s.tex.cooked_vram_live_bytes),
        mib(s.tex.placed_pool_heap_bytes),
        mib(s.tex.placed_vram_live_bytes),
        mib(s.tex.placed_pool_idle_heap_bytes),
        mib(s.tex.small_pool_heap_bytes),
        mib(s.tex.small_vram_live_bytes),
        mib(s.tex.small_pool_idle_heap_bytes),
        mib(s.tex.tile_pool_heap_bytes),
        mib(s.tex.sparse_tiles_live_bytes),
        mib(s.tex.tile_pool_idle_heap_bytes),
        s.tex.sparse_tex_live,
        mib(s.tex.committed_vram_live_bytes),
        mib(s.buf.default_slab_total_bytes),
        mib(s.buf.default_slab_used_bytes),
        mib(s.buf.placed_buf_heap_bytes),
        mib(s.buf.placed_buf_idle_heap_bytes),
        mib(s.buf.default_ded_bytes),
        s.buf.live_buf_count,
        mib(s.tex.spare_tex_heap_bytes),
        mib(s.tex.spare_tile_heap_bytes),
        mib(s.buf.spare_buf_heap_bytes),
        mib(s.img_default_vram_bytes),
    );
    let _ = writeln!(
        out,
        "  [4. Pak/PSO/Desc/Stream/Video] ShadersPak_Vec={:.1}M(mmap_ro={:.1}M[0_commit],idx={:.1}M,names={:.1}M) | PsoCache_Vec={:.1}M(compiled={}/created={}/rootsigs={}) | DescMeta={:.1}M(mirror={:.1}M) | TexSidecar_Idx={:.1}M(zlib_tls={:.1}M, pak_mmap_ro={:.1}M[0_commit]) | DStorage_Scratch={:.1}M(peak={:.1}M,reqs={},files={},qs={}) | Bink_MF=(open={} close={} live={} tracks={} iyuv_1f={:.1}M frames={})",
        mib(s.shaders_pak_ram_bytes),
        mib(s.shaders_pak_mmap_ro_bytes),
        mib(s.shaders_index_ram_bytes),
        mib(s.shaders_names_ram_bytes),
        mib(s.pso_disk_backing_ram_bytes),
        s.pso_compiled_count,
        s.pso_created_count,
        s.pso_unique_rootsig_count,
        mib(s.desc_meta_ram_bytes),
        mib(s.desc_mirror_ram_bytes),
        mib(s.tex.sidecar_index_ram_bytes),
        mib(s.tex.zlib_tls_ram_bytes),
        mib(s.tex.sidecar_mmap_ro_bytes),
        mib(s.plat.ds_inflight_buf_bytes),
        mib(s.plat.ds_peak_inflight_buf_bytes),
        s.plat.ds_inflight_reqs,
        s.plat.ds_open_files,
        s.plat.ds_live_queues,
        s.plat.bink_open_total,
        s.plat.bink_close_total,
        s.plat.bink_live_handles,
        s.plat.bink_live_mf_tracks,
        mib(s.plat.bink_live_iyuv_1f_bytes),
        s.plat.bink_frames_decoded,
    );
    let def_heap_other = s.default_heap_commit.saturating_sub(known_rust_heap);
    let _ = writeln!(
        out,
        "  [5. Heaps/Stacks/Driver] Win32Heaps(n={}, queried={}): DefaultHeap_Commit={:.1}M(alloc={:.1}M, known_rust={:.1}M, crt_com_other={:.1}M) + SecondaryHeaps_Commit={:.1}M(alloc={:.1}M, top4=[{:.1}M,{:.1}M,{:.1}M,{:.1}M]) | WddmVidMm_UMD_VAlloc={:.1}M(128M_slabs={}) | ThreadStacks={:.1}M({}th) | EXE_RW_Data={:.1}M | Unattributed_Private_VAlloc={:.1}M",
        s.heap_count,
        s.heaps_queried,
        mib(s.default_heap_commit),
        mib(s.default_heap_alloc),
        mib(known_rust_heap),
        mib(def_heap_other),
        mib(s.secondary_heaps_commit),
        mib(s.secondary_heaps_alloc),
        mib(s.top_sec_heap_commit[0]),
        mib(s.top_sec_heap_commit[1]),
        mib(s.top_sec_heap_commit[2]),
        mib(s.top_sec_heap_commit[3]),
        mib(driver_umd_valloc),
        s.vq_driver_128m_slab_count,
        mib(s.vq_priv_thread_stacks),
        s.vq_thread_stack_count,
        mib(s.vq_image_rw_cow),
        mib(unattributed_priv_vads),
    );
    let _ = write!(out, "  [6. Top Game Arenas]");
    let mut any_a = false;
    for a in &s.top_arenas {
        if a.committed_bytes > 0 {
            any_a = true;
            let _ = write!(
                out,
                " {:#x}:{:.1}M/{:.1}M_res",
                a.base,
                mib(a.committed_bytes),
                mib(a.reserved_span)
            );
        }
    }
    if !any_a {
        let _ = write!(out, " (none >= 4 MiB)");
    }
    let _ = writeln!(out);

    let _ = write!(out, "  [7. Top Other Private VADs]");
    let mut any_v = false;
    for v in &s.top_other_vads {
        if v.committed_bytes > 0 {
            any_v = true;
            let _ = write!(
                out,
                " {:#x}:{:.1}M/{:.1}M_res",
                v.base,
                mib(v.committed_bytes),
                mib(v.reserved_span)
            );
        }
    }
    if !any_v {
        let _ = write!(out, " (none >= 4 MiB)");
    }
    let _ = writeln!(out);
}

/// Default-OFF `GTA6_MEM_STATS=1`: enables periodic & milestone per-source memory breakdowns.
#[inline]
pub fn enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| std::env::var("GTA6_MEM_STATS").is_ok_and(|v| v.trim() == "1"))
}

#[inline]
fn interval_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("GTA6_MEM_STATS_INTERVAL_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&s| s > 0)
            .unwrap_or(30)
            * 1000
    })
}

static CACHED_VQ_PRIV_TOTAL: AtomicU64 = AtomicU64::new(0);
static CACHED_GAME_ARENAS_BYTES: AtomicU64 = AtomicU64::new(0);
static CACHED_DEF_HEAP_COMMIT: AtomicU64 = AtomicU64::new(0);
static CACHED_SEC_HEAP_COMMIT: AtomicU64 = AtomicU64::new(0);
static CACHED_IMG_COW_STACK_BYTES: AtomicU64 = AtomicU64::new(0);
static LAST_BG_REFRESH_MS: AtomicU64 = AtomicU64::new(0);

pub fn log_breakdown_now(tag: &str, frame: u64, t_anc: f64) {
    LAST_BG_REFRESH_MS.store(safety::elapsed_ms(), Ordering::Relaxed);
    let snap = collect_snapshot(false);
    let mut buf = StackTextBuf::<4096>::new();
    format_snapshot_zero_alloc(&mut buf, tag, frame, t_anc, &snap);
    for line in buf.as_str().lines() {
        safety::log_line(line);
    }
}

fn log_breakdown_async(tag: &'static str, frame: u64, t_anc: f64) {
    static TX: OnceLock<std::sync::mpsc::SyncSender<(&'static str, u64, f64)>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(&'static str, u64, f64)>(4);
        let _ = std::thread::Builder::new()
            .name("gta6-mem-stats-bg".into())
            .spawn(move || {
                while let Ok((tg, fr, ta)) = rx.recv() {
                    log_breakdown_now(tg, fr, ta);
                }
            });
        tx
    });
    let _ = tx.try_send((tag, frame, t_anc));
}

/// Ultra-low-overhead (`< 30 us`, ZERO `VirtualQuery` walk, ZERO heap locks) per-source memory
/// breakdown emitted synchronously on `> 50 ms` stutter frames so diagnostics never induce
/// render-thread stutter cascades, while waking `gta6-mem-stats-bg` at most once every 10s
/// to refresh Win32 heap & VAD cache totals in the background.
pub fn log_stutter_breakdown_fast(frame: u64, t_anc: f64) {
    let (ws_b, peak_ws_b, cm_b, peak_cm_b) = safety::process_memory_bytes();
    let lim_b = safety::active_job_memory_limit_bytes() as u64;
    let pct = if lim_b > 0 {
        (cm_b as f64 * 100.0) / (lim_b as f64)
    } else {
        0.0
    };
    let mut vm_st = vmem::NativeVmemStats::default();
    vmem::fill_stats(&mut vm_st);
    let vmem_b = vm_st.live_pages.saturating_mul(65536);
    let (big0_b, _, _) = big0::mem_info();
    let buf = buffer::mem_breakdown();
    let tex = tex_cooked::mem_breakdown();
    let (img_vram, img_stg) = image::mem_breakdown();
    let (_, sh_mmap, sh_idx, sh_nm) = shaders::cpu_ram_breakdown();
    let (pso_bak, pso_comp, pso_cre, pso_rs) = pipeline::cpu_ram_breakdown();
    let (desc_meta, desc_mir) = descriptors::cpu_ram_breakdown();
    let plat = query_platform_stats();

    let mut dxgi_loc_u = 0u64;
    let mut dxgi_loc_b = 0u64;
    let mut dxgi_nl_u = 0u64;
    if let Some(g) = device::try_gpu() {
        let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut nl = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
        }
        .is_ok()
        {
            dxgi_loc_u = loc.CurrentUsage;
            dxgi_loc_b = loc.Budget;
        }
        if unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nl)
        }
        .is_ok()
        {
            dxgi_nl_u = nl.CurrentUsage;
        }
    }

    let arenas_b = CACHED_GAME_ARENAS_BYTES.load(Ordering::Relaxed);
    let def_heap_b = CACHED_DEF_HEAP_COMMIT.load(Ordering::Relaxed);
    let sec_heap_b = CACHED_SEC_HEAP_COMMIT.load(Ordering::Relaxed);
    let img_stack_b = CACHED_IMG_COW_STACK_BYTES.load(Ordering::Relaxed);

    let mut out = StackTextBuf::<2048>::new();
    let _ = writeln!(
        &mut out,
        "MEM_STUTTER_FAST [STUTTER_50MS] frame=#{frame} t_anc={t_anc:.2}s | PrivateUsage={:.1}/{:.1}M ({pct:.1}%, peak={:.1}M) | WorkingSet={:.1}M (peak={:.1}M) | DXGI_VRAM={:.1}/{:.1}M NonLocal={:.1}M",
        mib(cm_b),
        mib(lim_b),
        mib(peak_cm_b),
        mib(ws_b),
        mib(peak_ws_b),
        mib(dxgi_loc_u),
        mib(dxgi_loc_b),
        mib(dxgi_nl_u),
    );
    let _ = write!(
        &mut out,
        "  Sources: NativeVmem_Pool1={:.1}M GameArenas={:.1}M DefaultHeap={:.1}M SecHeaps={:.1}M PlatLargeVAlloc={:.1}M | BIG0={:.1}M BufSlabs=(def={:.1}M[used={:.1}M] up={:.1}M) BufComm=(def={:.1}M up={:.1}M rb={:.1}M) | CookedTex=(placed={:.1}M sparse={:.1}M comm={:.1}M ring={:.1}M) Img=(vram={:.1}M stg_rb={:.1}M) | PSO=(lib={:.1}M comp={pso_comp}/cre={pso_cre} rs={pso_rs}) Shaders=(mmap_ro={:.1}M idx={:.1}M) Desc=(meta={:.1}M mir={:.1}M) Bink=(live={} iyuv={:.1}M) DS=(open={} inf={}/{:.1}M) ImgStack={:.1}M",
        mib(vmem_b),
        mib(arenas_b),
        mib(def_heap_b),
        mib(sec_heap_b),
        mib(plat.valloc_high_live_bytes),
        mib(big0_b),
        mib(buf.default_slab_total_bytes),
        mib(buf.default_slab_used_bytes),
        mib(buf.upload_slab_total_bytes),
        mib(buf.default_ded_bytes),
        mib(buf.upload_ded_bytes),
        mib(buf.readback_ded_bytes),
        mib(tex.placed_pool_heap_bytes),
        mib(tex.tile_pool_heap_bytes),
        mib(tex.committed_vram_live_bytes),
        mib(tex.async_staging_bytes),
        mib(img_vram),
        mib(img_stg),
        mib(pso_bak),
        mib(sh_mmap),
        mib(sh_idx.saturating_add(sh_nm)),
        mib(desc_meta),
        mib(desc_mir),
        plat.bink_live_handles,
        mib(plat.bink_live_iyuv_1f_bytes),
        plat.ds_open_files,
        plat.ds_inflight_reqs,
        mib(plat.ds_inflight_buf_bytes),
        mib(img_stack_b),
    );
    for line in out.as_str().lines() {
        safety::log_line(line);
    }

    if enabled() {
        let now_ms = safety::elapsed_ms();
        let prev_bg = LAST_BG_REFRESH_MS.load(Ordering::Relaxed);
        if prev_bg == 0 || now_ms.saturating_sub(prev_bg) >= 10_000 {
            LAST_BG_REFRESH_MS.store(now_ms, Ordering::Relaxed);
            log_breakdown_async("STUTTER_BG_REFRESH", frame, t_anc);
        }
    }
}

// 90% Job-limit warning state (default ON, zero overhead when < 90% of Job cap)
static WARN_90_ACTIVE: AtomicBool = AtomicBool::new(false);
static WARN_90_LAST_BYTES: AtomicU64 = AtomicU64::new(0);
static WARN_90_LAST_MS: AtomicU64 = AtomicU64::new(0);

/// Checks whether current `PrivateUsage` exceeds 90% of the active Job Object `ProcessMemoryLimit`
/// (`29,491.2 MiB` for the 32 GiB limit). Default ON; zero cost (`< 1 us` integer compare) below 90%.
pub fn check_limit_90pct(commit_bytes: u64, frame: u64, t_anc: f64) {
    let lim = safety::active_job_memory_limit_bytes() as u64;
    if lim == 0 {
        return;
    }
    let thresh_90 = (lim / 10) * 9;
    let reset_88 = (lim / 100) * 88;
    if commit_bytes < thresh_90 {
        if commit_bytes < reset_88 && WARN_90_ACTIVE.load(Ordering::Relaxed) {
            WARN_90_ACTIVE.store(false, Ordering::Relaxed);
            WARN_90_LAST_BYTES.store(0, Ordering::Relaxed);
        }
        return;
    }
    let now_ms = safety::elapsed_ms();
    let was_active = WARN_90_ACTIVE.swap(true, Ordering::Relaxed);
    let prev_b = WARN_90_LAST_BYTES.load(Ordering::Relaxed);
    let prev_ms = WARN_90_LAST_MS.load(Ordering::Relaxed);
    let grew_256m = commit_bytes >= prev_b.saturating_add(256 * 1024 * 1024);
    let elapsed_30s = now_ms.saturating_sub(prev_ms) >= 30_000;
    if !was_active || grew_256m || elapsed_30s {
        WARN_90_LAST_BYTES.store(commit_bytes, Ordering::Relaxed);
        WARN_90_LAST_MS.store(now_ms, Ordering::Relaxed);
        safety::log_line(&format!(
            "WARN [MEM_LIMIT_90PCT]: current PrivateUsage {:.1} MiB >= 90% of Job limit ({:.1} MiB / {:.1} MiB) at Frame #{frame} (t_anc={t_anc:.2}s)!",
            mib(commit_bytes),
            mib(thresh_90),
            mib(lim),
        ));
        log_breakdown_async("WARN_90PCT", frame, t_anc);
    }
}

static MILESTONE_ANCHOR_DONE: AtomicBool = AtomicBool::new(false);
static MILESTONE_5M_DONE: AtomicBool = AtomicBool::new(false);
static MILESTONE_10M_DONE: AtomicBool = AtomicBool::new(false);
static LAST_PERIODIC_MS: AtomicU64 = AtomicU64::new(0);

/// Called on Present when `GTA6_MEM_STATS=1` to emit exact breakdowns at `Frame #1`, `Frame #600`,
/// `WORLD_ANCHOR` (`0s`), `WORLD_ANCHOR+5m` (`300s`), `WORLD_ANCHOR+10m` (`600s`), and periodic intervals.
pub fn on_present_mem_stats(frame: u64, wf_cur: u64, t_anc: f64) {
    if !enabled() {
        return;
    }
    if frame == 1 {
        LAST_PERIODIC_MS.store(safety::elapsed_ms(), Ordering::Relaxed);
        log_breakdown_async("BOOT_FRAME_1", frame, t_anc);
        return;
    }
    if frame == 600 && wf_cur == 0 {
        LAST_PERIODIC_MS.store(safety::elapsed_ms(), Ordering::Relaxed);
        log_breakdown_async("LOADING_FRAME_600", frame, t_anc);
        return;
    }
    if wf_cur >= 1 && !MILESTONE_ANCHOR_DONE.swap(true, Ordering::Relaxed) {
        LAST_PERIODIC_MS.store(safety::elapsed_ms(), Ordering::Relaxed);
        log_breakdown_async("WORLD_ANCHOR_0S", frame, t_anc);
        return;
    }
    if wf_cur >= 1 && t_anc >= 300.0 && !MILESTONE_5M_DONE.swap(true, Ordering::Relaxed) {
        LAST_PERIODIC_MS.store(safety::elapsed_ms(), Ordering::Relaxed);
        log_breakdown_async("WORLD_ANCHOR_PLUS_5MIN", frame, t_anc);
        return;
    }
    if wf_cur >= 1 && t_anc >= 600.0 && !MILESTONE_10M_DONE.swap(true, Ordering::Relaxed) {
        LAST_PERIODIC_MS.store(safety::elapsed_ms(), Ordering::Relaxed);
        log_breakdown_async("WORLD_ANCHOR_PLUS_10MIN", frame, t_anc);
        return;
    }
    let now_ms = safety::elapsed_ms();
    let prev = LAST_PERIODIC_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(prev) >= interval_ms() {
        LAST_PERIODIC_MS.store(now_ms, Ordering::Relaxed);
        log_breakdown_async("PERIODIC", frame, t_anc);
    }
}

pub fn on_clean_exit_mem_stats(reason: &str) {
    if !enabled() {
        return;
    }
    let frame = present::current_frame();
    let t_anc = present::secs_since_world_anchor().unwrap_or(-1.0);
    log_breakdown_now(reason, frame, t_anc);
}
