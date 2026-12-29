//! Phase 1.5: Native Windows Virtual Streaming Memory (`pgStreamer` / `sysMemVirtualAllocator`).
//!
//! Replaces RAGE's Xbox UMA dual-pool + 6,236 MiB physical-page pool + `UpdateVirtualMemoryMappingsX`
//! machinery (`0x01e6c110`, `0x00f2c470`, `0x00b18dc0`) with pure Windows `VirtualAlloc(MEM_RESERVE)` /
//! `VirtualAlloc(MEM_COMMIT)` / `VirtualFree(MEM_DECOMMIT)`:
//! - Single native 24 GiB virtual reservation (`Pool1 == Pool2`), matching RAGE's own single-pool
//!   mode (`0x01e6c40b`) so all 16 Group-2 streaming allocator functions operate with zero address
//!   translation (`addr - Pool1 + Pool2 == addr`).
//! - Demand-committed RAM (`MEM_COMMIT` on map, `MEM_DECOMMIT` on unmap): eliminates the 6,236 MiB
//!   `CreateFileMappingW` pagefile pre-commit, the 710 MiB Render-Graph physical pool (`0x05eb2780`),
//!   all `MapViewOfFile3` / `UnmapViewOfFile2` placeholder splitting, and all GPU page-table updates!
//! - Lock-free 64 KiB `VMEM_MAPPED_BITMAP` (`0..32 GiB` pool-relative) and direct PC virtual
//!   addresses stored in `[0x71bfb10][vpage]` so `DStorage OPT_PAGE_DEST` writes directly to RAM
//!   with zero Xbox PFN simulation or PFN->VA lookup tables.

use parking_lot::{Condvar, Mutex, RwLock, RwLockReadGuard};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Once, OnceLock};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS,
    PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualQuery,
};

use crate::big0::exe_base;
use crate::safety;

// RAGE EXE RVAs (game_scarlett_master.exe v1.0.2.1)
const RVA_POOL1_BASE: usize = 0x09e1_dac0;
const RVA_POOL_SIZE: usize = 0x09e1_dac8;
const RVA_POOL2_BASE: usize = 0x09e1_dad0;

const RVA_VM_PHYS_POOL_VA: usize = 0x071b_faa8;
const RVA_VM_PHYS_FLAGS: usize = 0x071b_fab0;
const RVA_VM_PHYS_SIZE: usize = 0x071b_fac8;
const RVA_VM_LOCK: usize = 0x071b_fad8;
const RVA_VM_PAGE_TABLE: usize = 0x071b_fb08;
const RVA_VM_VA_TABLE: usize = 0x071b_fb10;
const RVA_VM_PFN_PACKED: usize = 0x071b_fcc0;
const RVA_VM_REG_POOL_HANDLE: usize = 0x071b_fcc8;
const RVA_VM_FREE_NEXT_PACKED: usize = 0x071b_fcd0;
const RVA_VM_FREE_HEAD: usize = 0x071b_fcd8;
const RVA_VM_FREE_TAIL: usize = 0x071b_fcdc;
const RVA_VM_FREE_COUNT: usize = 0x071b_fce0;
const RVA_VM_GPU_QUEUE: usize = 0x071b_fce8;
const RVA_VM_UNMAP_COUNT: usize = 0x071b_fef8;
const RVA_VM_UNMAP_ARRAY: usize = 0x071b_ff00;

const RVA_RAGE_LOCK: usize = 0x0000_4b40;
const RVA_RAGE_UNLOCK: usize = 0x04d9_dab0;
const RVA_RAGE_ALLOC: usize = 0x04f9_7130;
const RVA_VM_INIT_PT: usize = 0x0555_b0f0;
const RVA_VM_CLEAR_PAGE_PID: usize = 0x0221_ba60;

// Preferred low virtual address hint + pool-relative lock-free 64 KiB bitmap (up to 32 GiB pool)
const VMEM_LOW_MIN: usize = 0x0000_0001_0000_0000; // 4 GiB
const VMEM_LOW_MAX: usize = 0x0000_001F_FFFF_FFFF; // 128 GiB - 1
const MEM_EXTENDED_PARAMETER_ADDRESS_REQUIREMENTS: u64 = 1;

const VMEM_BM_PAGES: usize = 1 << 19; // 32 GiB / 64 KiB (pool-relative!)
const VMEM_BM_WORDS: usize = VMEM_BM_PAGES / 64; // 8192 * 8B = 64 KiB

#[repr(C)]
struct MemAddressRequirements {
    lowest_starting_address: *mut c_void,
    highest_ending_address: *mut c_void,
    alignment: usize,
}

#[repr(C)]
struct MemExtendedParameter {
    type_and_reserved: u64,
    pointer: *mut c_void,
}

type FnVirtualAlloc2 = unsafe extern "system" fn(
    HANDLE,
    *mut c_void,
    usize,
    u32,
    u32,
    *mut c_void,
    u32,
) -> *mut c_void;

fn virtual_alloc2_fn() -> Option<FnVirtualAlloc2> {
    static FN: OnceLock<Option<FnVirtualAlloc2>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let kb = GetModuleHandleA(c"kernelbase.dll".as_ptr().cast());
        if kb.is_null() {
            return None;
        }
        let p = GetProcAddress(kb, c"VirtualAlloc2".as_ptr().cast())?;
        Some(std::mem::transmute::<_, FnVirtualAlloc2>(p))
    })
}

/// Reserves plain Windows virtual address space (`MEM_RESERVE`, NO placeholders),
/// preferring `[4 GiB .. 128 GiB)` so all streaming VAs fit inside `VMEM_MAPPED_BITMAP`.
fn reserve_streaming_region(size: usize) -> *mut c_void {
    if let Some(va2) = virtual_alloc2_fn() {
        let mut req = MemAddressRequirements {
            lowest_starting_address: VMEM_LOW_MIN as *mut c_void,
            highest_ending_address: VMEM_LOW_MAX as *mut c_void,
            alignment: 0x10000,
        };
        let mut ext = MemExtendedParameter {
            type_and_reserved: MEM_EXTENDED_PARAMETER_ADDRESS_REQUIREMENTS,
            pointer: (&raw mut req).cast(),
        };
        let p = unsafe {
            va2(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                size,
                MEM_RESERVE,
                PAGE_NOACCESS,
                (&raw mut ext).cast(),
                1,
            )
        };
        if !p.is_null() {
            return p;
        }
    }
    unsafe { VirtualAlloc(std::ptr::null(), size, MEM_RESERVE, PAGE_NOACCESS) }
}

static VMEM_MAPPED_BITMAP: [AtomicU64; VMEM_BM_WORDS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    [ZERO; VMEM_BM_WORDS]
};

/// Tracks 64 KiB pool pages currently OS-committed (`MEM_COMMIT`), including recently unmapped
/// pages kept warm in the bounded lazy-decommit cache (`VMEM_LAZY_CACHE_PAGES = 256 MiB`).
static VMEM_COMMITTED_BITMAP: [AtomicU64; VMEM_BM_WORDS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    [ZERO; VMEM_BM_WORDS]
};

/// Deduplication bitmap guaranteeing each unmapped 64 KiB page appears at most once in `LAZY_DECOMMIT_Q`.
static VMEM_QUEUED_BITMAP: [AtomicU64; VMEM_BM_WORDS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    [ZERO; VMEM_BM_WORDS]
};

/// Tracks committed, unmapped 64 KiB warm pages whose 64 KiB contents have already been zeroed
/// off-thread by `gta6-vmem-prezero`, eliminating synchronous `write_bytes(0)` inside `vmem_commit_pages`.
static VMEM_ZEROED_BITMAP: [AtomicU64; VMEM_BM_WORDS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    [ZERO; VMEM_BM_WORDS]
};

/// Deduplication bitmap guaranteeing each unmapped 64 KiB page appears at most once in `PREZERO_Q`.
static VMEM_PREZERO_Q_BITMAP: [AtomicU64; VMEM_BM_WORDS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    [ZERO; VMEM_BM_WORDS]
};

/// Zero-ABA R6 pending-release bitmap for strictly interior 64 KiB `Pool1` pure GPU texture pages
/// whose pixels have finished copying into D3D12 staging memory. Cleared on EVERY map & unmap in
/// `vmem_commit_pages` / `vmem_flush_unmap_queue` so a recycled page is never released by R6.
static VMEM_R6_PENDING_BITMAP: [AtomicU64; VMEM_BM_WORDS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    [ZERO; VMEM_BM_WORDS]
};

/// Tracks 64 KiB pool pages currently undergoing off-lock OS `VirtualFree(MEM_DECOMMIT)` in
/// `lazy_decommit_worker` or `r6_release_worker`. Both workers clear `VMEM_COMMITTED_BITMAP`
/// under a nanosecond `VMEM_UNMAP_RWLOCK.write()`, drop BOTH `VMEM_UNMAP_RWLOCK` and
/// `VMEM_OS_LOCK`, and only then issue `VirtualFree` so `RT` / streaming threads are never
/// blocked on 16-core TLB shootdowns. `vmem_commit_pages` waits on `VMEM_DECOMMIT_CV` strictly
/// if it tries to remap an exact page whose bit is set here (leaf lock, deadlock-free).
static VMEM_DECOMMITTING_BITMAP: [AtomicU64; VMEM_BM_WORDS] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const ZERO: AtomicU64 = AtomicU64::new(0);
    [ZERO; VMEM_BM_WORDS]
};
static VMEM_DECOMMIT_MTX: Mutex<()> = Mutex::new(());
static VMEM_DECOMMIT_CV: Condvar = Condvar::new();

#[inline]
fn any_decommitting(p0: usize, p1: usize) -> bool {
    for p in p0..p1 {
        if bitmap_test_page(&VMEM_DECOMMITTING_BITMAP, p) {
            return true;
        }
    }
    false
}

#[inline]
fn wait_pages_not_decommitting(p0: usize, p1: usize) {
    if !any_decommitting(p0, p1) {
        return;
    }
    let mut g = VMEM_DECOMMIT_MTX.lock();
    while any_decommitting(p0, p1) {
        VMEM_DECOMMIT_CV.wait(&mut g);
    }
}

#[inline]
fn finish_decommitting_pages(pages: &[u32]) {
    let _g = VMEM_DECOMMIT_MTX.lock();
    for &p_u32 in pages {
        bitmap_set_page(&VMEM_DECOMMITTING_BITMAP, p_u32 as usize, false);
    }
    VMEM_DECOMMIT_CV.notify_all();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum R6Mode {
    Off,
    Decommit,
    Discard,
}

fn r6_mode() -> R6Mode {
    static MODE: OnceLock<R6Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = match std::env::var("GTA6_R6_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "0" | "off" | "false" => R6Mode::Off,
            "discard" => R6Mode::Discard,
            _ => R6Mode::Decommit,
        };
        let label = match m {
            R6Mode::Off => "off",
            R6Mode::Decommit => "decommit (VirtualFree MEM_DECOMMIT)",
            R6Mode::Discard => "discard (DiscardVirtualMemory)",
        };
        safety::log_line(&format!("NativeVmem R6 Pool1 texture-page release mode: {label}"));
        m
    })
}

type FnDiscardVirtualMemory = unsafe extern "system" fn(*mut c_void, usize) -> u32;

fn discard_virtual_memory_fn() -> Option<FnDiscardVirtualMemory> {
    static FN: OnceLock<Option<FnDiscardVirtualMemory>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let kb = GetModuleHandleA(c"kernelbase.dll".as_ptr().cast());
        if kb.is_null() {
            return None;
        }
        let p = GetProcAddress(kb, c"DiscardVirtualMemory".as_ptr().cast())?;
        Some(std::mem::transmute::<_, FnDiscardVirtualMemory>(p))
    })
}

static R6_RELEASE_Q: OnceLock<Mutex<VecDeque<u32>>> = OnceLock::new();
static R6_RELEASE_CV: Condvar = Condvar::new();
static CNT_R6_RELEASED_PAGES: AtomicU64 = AtomicU64::new(0);
static CNT_R6_DISCARDED_PAGES: AtomicU64 = AtomicU64::new(0);

/// Computes the strictly interior whole 64 KiB VA range `[p_start, p_end)` fully contained inside
/// `[src_va, src_va + byte_len)`. Partial boundary pages (which may share 4 KiB `Pool1` sub-pages
/// with `sys_seg` or neighboring allocations) are NEVER included.
#[inline]
pub(crate) fn r6_interior_va_range(src_va: u64, byte_len: u64) -> Option<(u64, u64)> {
    if src_va == 0 || byte_len < 65536 {
        return None;
    }
    let p_start = src_va.checked_add(65535)? & !65535;
    let p_end = src_va.saturating_add(byte_len) & !65535;
    (p_end > p_start).then_some((p_start, p_end))
}

#[inline]
fn r6_release_queue() -> &'static Mutex<VecDeque<u32>> {
    let q = R6_RELEASE_Q.get_or_init(|| Mutex::new(VecDeque::with_capacity(4096)));
    static R6_STARTED: Once = Once::new();
    R6_STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("gta6-vmem-r6".into())
            .spawn(r6_release_worker);
    });
    q
}

/// Enqueues strictly interior whole 64 KiB `Pool1` pages of a pure GPU texture (RPF9 `grcTexture`
/// or uploaded sparse `.ttpf` standard mip) for off-thread OS RAM release strictly AFTER
/// `stage_into` finishes copying into D3D12 staging memory. Zero syscalls on caller thread.
pub fn enqueue_r6_texture_release(src_va: u64, byte_len: u64) {
    if safety::is_submission_frozen() || r6_mode() == R6Mode::Off {
        return;
    }
    let Some((p_start_va, p_end_va)) = r6_interior_va_range(src_va, byte_len) else {
        return;
    };
    let Some(pool) = VMEM_POOL.get() else {
        return;
    };
    let Some((p0, p1)) = pool_page_range(pool, p_start_va, p_end_va - p_start_va) else {
        return;
    };
    let mut pushed = false;
    {
        // Hold `VMEM_UNMAP_RWLOCK.read()` while marking `VMEM_R6_PENDING_BITMAP` so no concurrent
        // `vmem_commit_pages` unmap can race with setting the pending bit.
        let _r = VMEM_UNMAP_RWLOCK.read();
        let mut q = r6_release_queue().lock();
        for p in p0..p1 {
            if !bitmap_test_page(&VMEM_MAPPED_BITMAP, p)
                || !bitmap_test_page(&VMEM_COMMITTED_BITMAP, p)
            {
                continue;
            }
            let w = p >> 6;
            let bit = 1u64 << (p & 63);
            if (VMEM_R6_PENDING_BITMAP[w].fetch_or(bit, Ordering::AcqRel) & bit) == 0 {
                q.push_back(p as u32);
                pushed = true;
            }
        }
    }
    if pushed {
        R6_RELEASE_CV.notify_one();
    }
}

fn r6_release_worker() {
    let Some(q_mtx) = R6_RELEASE_Q.get() else {
        return;
    };
    let mode = r6_mode();
    let mut batch: Vec<u32> = Vec::with_capacity(16);
    let mut to_release: Vec<u32> = Vec::with_capacity(16);
    let mut runs: Vec<(u64, u64)> = Vec::with_capacity(16);

    loop {
        if safety::is_submission_frozen() {
            return;
        }
        batch.clear();
        let more_after = {
            let mut q = q_mtx.lock();
            while q.is_empty() {
                if safety::is_submission_frozen() {
                    return;
                }
                R6_RELEASE_CV.wait(&mut q);
            }
            let take = q.len().min(16);
            for _ in 0..take {
                if let Some(p) = q.pop_front() {
                    batch.push(p);
                }
            }
            !q.is_empty()
        };
        if batch.is_empty() {
            continue;
        }
        let Some(pool) = VMEM_POOL.get() else {
            continue;
        };
        // Strict lock hierarchy: Level 1 `VMEM_OS_LOCK` -> Level 3 `VMEM_UNMAP_RWLOCK.write()`.
        // For `R6Mode::Decommit`, clear `COMMITTED` under a nanosecond write lock, mark
        // `VMEM_DECOMMITTING_BITMAP`, and drop BOTH locks BEFORE calling `VirtualFree` so
        // `RT` and streaming workers are never blocked by multi-core TLB shootdowns.
        let mut do_offlock_decommit = false;
        {
            let _os_guard = lock_vmem_os();
            to_release.clear();
            for &p_u32 in &batch {
                let p = p_u32 as usize;
                // Only release if `R6_PENDING` is STILL set (zero unmap/remap since enqueue!)
                // and the page is still mapped & committed.
                if bitmap_test_and_clear_page(&VMEM_R6_PENDING_BITMAP, p)
                    && bitmap_test_page(&VMEM_MAPPED_BITMAP, p)
                    && bitmap_test_page(&VMEM_COMMITTED_BITMAP, p)
                    && !bitmap_test_page(&VMEM_DECOMMITTING_BITMAP, p)
                {
                    to_release.push(p_u32);
                }
            }
            if !to_release.is_empty() {
                to_release.sort_unstable();
                runs.clear();
                for &p_u32 in &to_release {
                    let va = pool.pool_base + (p_u32 as u64) * 65536;
                    if let Some(last) = runs.last_mut() {
                        if last.0.saturating_add(last.1) == va {
                            last.1 = last.1.saturating_add(65536);
                            continue;
                        }
                    }
                    runs.push((va, 65536));
                }
                match mode {
                    R6Mode::Decommit => {
                        for &p_u32 in &to_release {
                            bitmap_set_page(&VMEM_DECOMMITTING_BITMAP, p_u32 as usize, true);
                        }
                        {
                            let _w = VMEM_UNMAP_RWLOCK.write();
                            for &p_u32 in &to_release {
                                bitmap_set_page(&VMEM_COMMITTED_BITMAP, p_u32 as usize, false);
                                bitmap_set_page(&VMEM_ZEROED_BITMAP, p_u32 as usize, false);
                            }
                        }
                        do_offlock_decommit = true;
                    }
                    R6Mode::Discard => {
                        if let Some(disc) = discard_virtual_memory_fn() {
                            let _w = VMEM_UNMAP_RWLOCK.write();
                            for &(va, bytes) in &runs {
                                unsafe {
                                    let _ = disc(va as *mut c_void, bytes as usize);
                                }
                            }
                            CNT_R6_DISCARDED_PAGES
                                .fetch_add(to_release.len() as u64, Ordering::Relaxed);
                        }
                    }
                    R6Mode::Off => {}
                }
            }
        }
        if do_offlock_decommit {
            for &(va, bytes) in &runs {
                unsafe {
                    VirtualFree(va as *mut c_void, bytes as usize, MEM_DECOMMIT);
                }
            }
            finish_decommitting_pages(&to_release);
            CNT_R6_RELEASED_PAGES.fetch_add(to_release.len() as u64, Ordering::Relaxed);
        }
        if more_after {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

/// Exact live CPU RAM bytes currently saved by R6 (`MAPPED && !COMMITTED` interior texture pages).
pub fn r6_live_saved_bytes() -> u64 {
    let mut saved_pages = 0u64;
    for w in 0..VMEM_BM_WORDS {
        let m = VMEM_MAPPED_BITMAP[w].load(Ordering::Relaxed);
        if m != 0 {
            let c = VMEM_COMMITTED_BITMAP[w].load(Ordering::Relaxed);
            saved_pages += (m & !c).count_ones() as u64;
        }
    }
    saved_pages.saturating_mul(65536)
}

#[inline]
pub fn r6_stats() -> (u64, u64) {
    (
        r6_live_saved_bytes(),
        CNT_R6_RELEASED_PAGES.load(Ordering::Relaxed)
            + CNT_R6_DISCARDED_PAGES.load(Ordering::Relaxed),
    )
}

/// Level-2 per-page-stripe locks serializing `gta6-vmem-prezero` zeroing of an unmapped warm page
/// against `vmem_commit_pages` remapping that exact page.
/// Strict global lock hierarchy (no cycles):
///   Level 1: `VMEM_OS_LOCK`
///   Level 2: `ZERO_SHARDS[p & 63]` (at most one shard held at a time)
///   Level 3: `VMEM_UNMAP_RWLOCK`
static ZERO_SHARDS: [Mutex<()>; 64] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const INIT: Mutex<()> = Mutex::new(());
    [INIT; 64]
};

/// Keep up to 2,048 recently-unmapped 64 KiB pages (128 MiB) committed on `Normal` pressure;
/// dynamically tightened to 64 MiB (`Moderate`), 16 MiB (`High`), or 0 MiB (`Critical`).
const VMEM_LAZY_CACHE_PAGES: usize = 2048;
static VMEM_LAZY_CACHE_TARGET_PAGES: AtomicUsize = AtomicUsize::new(VMEM_LAZY_CACHE_PAGES);

/// Pure target warm-page cache capacity (64 KiB pages): `NativeVmem` Pool1 lives purely in
/// host RAM (zero local VRAM), so VRAM-only pressure (`!sys_ram_tight`) preserves the full
/// 128 MiB (2,048 pages) warm cache to avoid `VMEM_OS_LOCK` commit/decommit storms. Only when
/// host physical RAM is genuinely tight (`sys_ram_tight == true`) does the warm cache shrink.
#[inline]
pub(crate) fn warm_cache_target_pages_eval(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) -> usize {
    if !sys_ram_tight {
        return VMEM_LAZY_CACHE_PAGES;
    }
    match level {
        crate::mem_pressure::PressureLevel::Normal => VMEM_LAZY_CACHE_PAGES,
        crate::mem_pressure::PressureLevel::Moderate => 1024, // 64 MiB
        crate::mem_pressure::PressureLevel::High => 256,      // 16 MiB
        crate::mem_pressure::PressureLevel::Critical => 0,    // 0 MiB
    }
}

pub fn set_warm_cache_for_pressure(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) {
    let target = warm_cache_target_pages_eval(level, sys_ram_tight);
    let prev = VMEM_LAZY_CACHE_TARGET_PAGES.swap(target, Ordering::Release);
    if target < prev || (target == 0 && warm_cache_bytes() > 0) {
        LAZY_DECOMMIT_CV.notify_one();
    }
}
/// Background worker adaptive decommit slices: 16 pages (1 MiB)/2ms steady; 64 pages (4 MiB)/1ms
/// during large zone-unload bursts (`excess > 2048` pages) — executed outside `VMEM_OS_LOCK` &
/// `VMEM_UNMAP_RWLOCK` so multi-core TLB shootdowns never block `RT` or streaming threads.
const VMEM_LAZY_CHUNK_STEADY_PAGES: usize = 16;
const VMEM_LAZY_CHUNK_BURST_PAGES: usize = 64;

static LAZY_DECOMMIT_Q: OnceLock<Mutex<VecDeque<u32>>> = OnceLock::new();
static LAZY_DECOMMIT_CV: Condvar = Condvar::new();
static PREZERO_Q: OnceLock<Mutex<VecDeque<u32>>> = OnceLock::new();
static PREZERO_CV: Condvar = Condvar::new();
static CNT_LAZY_REUSED_PAGES: AtomicU64 = AtomicU64::new(0);
static CNT_LAZY_BG_DECOMMIT_PAGES: AtomicU64 = AtomicU64::new(0);
static CNT_PREZERO_BG_PAGES: AtomicU64 = AtomicU64::new(0);
static CNT_PREZERO_HIT_PAGES: AtomicU64 = AtomicU64::new(0);
static VMEM_OS_LOCK_WAIT_US: AtomicU64 = AtomicU64::new(0);
static VMEM_OS_LOCK_MAX_WAIT_US: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn prezero_stats() -> (u64, u64) {
    (
        CNT_PREZERO_BG_PAGES.load(Ordering::Relaxed),
        CNT_PREZERO_HIT_PAGES.load(Ordering::Relaxed),
    )
}

/// Exact RAM bytes currently held in the warm lazy-decommit cache (OS-committed in-pool 64 KiB
/// pages that are no longer mapped by RAGE). Computed directly from the two lock-free bitmaps
/// so reused pages still sitting in `LAZY_DECOMMIT_Q` are never double-counted.
pub fn warm_cache_bytes() -> u64 {
    let mut warm_pages = 0u64;
    for w in 0..VMEM_BM_WORDS {
        let c = VMEM_COMMITTED_BITMAP[w].load(Ordering::Relaxed);
        if c != 0 {
            let m = VMEM_MAPPED_BITMAP[w].load(Ordering::Relaxed);
            warm_pages += (c & !m).count_ones() as u64;
        }
    }
    warm_pages.saturating_mul(65536)
}

#[inline]
pub fn os_lock_wait_stats() -> (u64, u64) {
    (
        VMEM_OS_LOCK_WAIT_US.load(Ordering::Relaxed),
        VMEM_OS_LOCK_MAX_WAIT_US.load(Ordering::Relaxed),
    )
}

#[inline]
fn lock_vmem_os() -> parking_lot::MutexGuard<'static, ()> {
    if let Some(g) = VMEM_OS_LOCK.try_lock() {
        return g;
    }
    let t0 = std::time::Instant::now();
    let g = VMEM_OS_LOCK.lock();
    let us = t0.elapsed().as_micros() as u64;
    if us > 0 {
        VMEM_OS_LOCK_WAIT_US.fetch_add(us, Ordering::Relaxed);
        VMEM_OS_LOCK_MAX_WAIT_US.fetch_max(us, Ordering::Relaxed);
        crate::profile::lowframe_note_slow("vmem_os_lock_wait", us, 0);
    }
    g
}

/// Shared-reader / exclusive-unmapper lock preventing concurrent `VirtualFree(MEM_DECOMMIT)`
/// while cooked-texture upload workers or DirectStorage workers read/write streaming pages.
static VMEM_UNMAP_RWLOCK: RwLock<()> = RwLock::new(());

/// Serializes OS `VirtualAlloc(MEM_COMMIT)` / `VirtualFree(MEM_DECOMMIT)` batches so concurrent
/// `vmem_commit_pages` / `vmem_flush_unmap_queue` calls never reorder map vs unmap on the same VA.
/// Lock hierarchy: Level 1 `VMEM_OS_LOCK` -> Level 2 RAGE `[0x71bfad8]` -> Level 3 `VMEM_UNMAP_RWLOCK`.
static VMEM_OS_LOCK: Mutex<()> = Mutex::new(());

struct VmemPool {
    pool_base: u64,
    pool_size: u64,
    phys_pages: usize,
    free_pids: Mutex<Vec<u32>>,
}

static VMEM_POOL: OnceLock<VmemPool> = OnceLock::new();

static CNT_COMMIT_CALLS: AtomicU64 = AtomicU64::new(0);
static CNT_MAPPED_PAGES: AtomicU64 = AtomicU64::new(0);
static CNT_UNMAPPED_PAGES: AtomicU64 = AtomicU64::new(0);
static CNT_LIVE_PAGES: AtomicU64 = AtomicU64::new(0);
static CNT_PEAK_LIVE_PAGES: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct DetachedUnmaps {
    bufs: Vec<std::sync::Arc<crate::buffer::NativeBufferMeta>>,
    imgs: Vec<std::sync::Arc<crate::image::NativeImageMeta>>,
    sidecars: Vec<crate::dxr_geom_sidecar::DetachedSidecar>,
}

impl DetachedUnmaps {
    #[inline]
    fn extend_detach(&mut self, runs: &[(u64, u64)]) {
        self.bufs.extend(crate::buffer::detach_va_unmap_batch(runs));
        self.imgs.extend(crate::image::detach_img_obj_decommit_batch(runs));
        self.sidecars.extend(crate::dxr_geom_sidecar::detach_va_unmap_batch(runs));
    }

    #[inline]
    fn finish(self) {
        if !self.bufs.is_empty() {
            crate::buffer::finish_va_unmap_batch(self.bufs);
        }
        if !self.imgs.is_empty() {
            crate::image::finish_img_obj_decommit_batch(self.imgs);
        }
        if !self.sidecars.is_empty() {
            crate::dxr_geom_sidecar::finish_va_unmap_batch(self.sidecars);
        }
    }
}

#[inline]
fn notify_va_unmap(va: u64, bytes: u64) {
    if va != 0 && bytes != 0 {
        notify_va_unmap_batch(&[(va, bytes)]);
    }
}

#[inline]
fn notify_va_unmap_batch(runs: &[(u64, u64)]) {
    let mut d = DetachedUnmaps::default();
    d.extend_detach(runs);
    d.finish();
}

#[inline]
pub fn read_guard() -> RwLockReadGuard<'static, ()> {
    VMEM_UNMAP_RWLOCK.read()
}

pub fn read_lock_raw() {
    std::mem::forget(VMEM_UNMAP_RWLOCK.read());
}

pub fn read_unlock_raw() {
    unsafe { VMEM_UNMAP_RWLOCK.force_unlock_read() };
}

#[inline]
fn bitmap_set_range(va: u64, bytes: u64, set: bool) {
    if (va & 0xFFFF) != 0 || bytes == 0 {
        return;
    }
    let Some(pool) = VMEM_POOL.get() else {
        return;
    };
    if va < pool.pool_base || va >= pool.pool_base.saturating_add(pool.pool_size) {
        return;
    }
    let p0 = ((va - pool.pool_base) >> 16) as usize;
    let np = (bytes >> 16) as usize;
    let max_pages = ((pool.pool_size >> 16) as usize).min(VMEM_BM_PAGES);
    let p1 = p0.saturating_add(np).min(max_pages);
    for p in p0..p1 {
        let w = p >> 6;
        let bit = 1u64 << (p & 63);
        if set {
            VMEM_MAPPED_BITMAP[w].fetch_or(bit, Ordering::Release);
        } else {
            VMEM_MAPPED_BITMAP[w].fetch_and(!bit, Ordering::Release);
        }
    }
}

#[inline]
fn bitmap_test_page(bm: &[AtomicU64; VMEM_BM_WORDS], p: usize) -> bool {
    if p >= VMEM_BM_PAGES {
        return false;
    }
    (bm[p >> 6].load(Ordering::Acquire) & (1u64 << (p & 63))) != 0
}

#[inline]
fn bitmap_set_page(bm: &[AtomicU64; VMEM_BM_WORDS], p: usize, set: bool) {
    if p >= VMEM_BM_PAGES {
        return;
    }
    let w = p >> 6;
    let bit = 1u64 << (p & 63);
    if set {
        bm[w].fetch_or(bit, Ordering::Release);
    } else {
        bm[w].fetch_and(!bit, Ordering::Release);
    }
}

#[inline]
fn bitmap_test_and_clear_page(bm: &[AtomicU64; VMEM_BM_WORDS], p: usize) -> bool {
    if p >= VMEM_BM_PAGES {
        return false;
    }
    let w = p >> 6;
    let bit = 1u64 << (p & 63);
    (bm[w].fetch_and(!bit, Ordering::AcqRel) & bit) != 0
}

#[inline]
fn clear_zeroed_range(pool: &VmemPool, va: u64, bytes: u64) {
    if let Some((p0, p1)) = pool_page_range(pool, va, bytes) {
        for p in p0..p1 {
            bitmap_set_page(&VMEM_ZEROED_BITMAP, p, false);
        }
    }
}

#[inline]
fn prezero_queue() -> &'static Mutex<VecDeque<u32>> {
    let q = PREZERO_Q.get_or_init(|| Mutex::new(VecDeque::with_capacity(4096)));
    static PREZERO_STARTED: Once = Once::new();
    PREZERO_STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("gta6-vmem-prezero".into())
            .spawn(prezero_worker);
    });
    q
}

fn enqueue_prezero_runs(pool: &VmemPool, runs: &[(u64, u64)]) {
    let q_mtx = prezero_queue();
    let mut pushed = false;
    {
        let mut q = q_mtx.lock();
        for &(va, bytes) in runs {
            let Some((p0, p1)) = pool_page_range(pool, va, bytes) else {
                continue;
            };
            for p in p0..p1 {
                if !bitmap_test_page(&VMEM_COMMITTED_BITMAP, p)
                    || bitmap_test_page(&VMEM_MAPPED_BITMAP, p)
                    || bitmap_test_page(&VMEM_ZEROED_BITMAP, p)
                {
                    continue;
                }
                let w = p >> 6;
                let bit = 1u64 << (p & 63);
                if (VMEM_PREZERO_Q_BITMAP[w].fetch_or(bit, Ordering::AcqRel) & bit) == 0 {
                    q.push_back(p as u32);
                    pushed = true;
                }
            }
        }
    }
    if pushed {
        PREZERO_CV.notify_one();
    }
}

/// Applies `BELOW_NORMAL` priority and excludes Core 0's SMT pair (`0x0003`, Main Thread) +
/// the `TIME_CRITICAL` audio core on >= 8-thread CPUs for background native helper workers
/// (`vmem` pre-zeroing, DXR geometry sidecar pre-decode, spare DEFAULT slab replenishment).
pub(crate) fn configure_bg_worker_thread() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, SetThreadPriority,
        THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe extern "system" {
        fn SetThreadAffinityMask(hThread: HANDLE, dwThreadAffinityMask: usize) -> usize;
    }
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        let mut proc_mask = 0usize;
        let mut sys_mask = 0usize;
        if GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask) != 0
            && proc_mask != 0
        {
            let cnt = proc_mask.count_ones();
            let audio_bit = if (proc_mask & 0x2000) != 0 {
                0x2000
            } else {
                1usize << (usize::BITS - 1 - proc_mask.leading_zeros())
            };
            let mask = if cnt >= 8 {
                let t = proc_mask & !(audio_bit | (proc_mask & 0x0003));
                if t != 0 { t } else { proc_mask }
            } else if cnt >= 4 {
                let t = proc_mask & !audio_bit;
                if t != 0 { t } else { proc_mask }
            } else {
                proc_mask
            };
            if mask != proc_mask {
                let _ = SetThreadAffinityMask(GetCurrentThread(), mask);
            }
        }
    }
}

fn prezero_worker() {
    configure_bg_worker_thread();
    let Some(q_mtx) = PREZERO_Q.get() else {
        return;
    };
    let mut batch: Vec<u32> = Vec::with_capacity(32);
    loop {
        if safety::is_submission_frozen() {
            return;
        }
        batch.clear();
        {
            let mut q = q_mtx.lock();
            while q.is_empty() {
                if safety::is_submission_frozen() {
                    return;
                }
                PREZERO_CV.wait(&mut q);
            }
            for _ in 0..32 {
                if let Some(p) = q.pop_front() {
                    bitmap_set_page(&VMEM_PREZERO_Q_BITMAP, p as usize, false);
                    batch.push(p);
                } else {
                    break;
                }
            }
        }
        let Some(pool) = VMEM_POOL.get() else {
            continue;
        };
        let mut zeroed_now = 0u64;
        for &p_u32 in &batch {
            if safety::is_submission_frozen() {
                return;
            }
            let p = p_u32 as usize;
            // Fast lock-free pre-filter before taking Level-2 shard + Level-3 read lock.
            if bitmap_test_page(&VMEM_MAPPED_BITMAP, p)
                || !bitmap_test_page(&VMEM_COMMITTED_BITMAP, p)
                || bitmap_test_page(&VMEM_ZEROED_BITMAP, p)
            {
                continue;
            }
            // Strict lock hierarchy: Level 2 `ZERO_SHARDS[p & 63]` -> Level 3 `VMEM_UNMAP_RWLOCK.read()`.
            // Never acquires Level 1 `VMEM_OS_LOCK`; held for 1 single 64 KiB page (~2-3 us).
            let _shard = ZERO_SHARDS[p & 63].lock();
            let _r = VMEM_UNMAP_RWLOCK.read();
            if !bitmap_test_page(&VMEM_MAPPED_BITMAP, p)
                && bitmap_test_page(&VMEM_COMMITTED_BITMAP, p)
                && !bitmap_test_page(&VMEM_ZEROED_BITMAP, p)
            {
                let pva = pool.pool_base + (p as u64) * 65536;
                unsafe {
                    std::ptr::write_bytes(pva as *mut u8, 0, 65536);
                }
                bitmap_set_page(&VMEM_ZEROED_BITMAP, p, true);
                zeroed_now += 1;
            }
        }
        if zeroed_now > 0 {
            CNT_PREZERO_BG_PAGES.fetch_add(zeroed_now, Ordering::Relaxed);
        }
    }
}

#[inline]
fn pool_page_range(pool: &VmemPool, va: u64, bytes: u64) -> Option<(usize, usize)> {
    if (va & 0xFFFF) != 0 || bytes == 0 {
        return None;
    }
    if va < pool.pool_base || va >= pool.pool_base.saturating_add(pool.pool_size) {
        return None;
    }
    let p0 = ((va - pool.pool_base) >> 16) as usize;
    let np = (bytes >> 16) as usize;
    let max_pages = ((pool.pool_size >> 16) as usize).min(VMEM_BM_PAGES);
    let p1 = p0.saturating_add(np).min(max_pages);
    (p1 > p0).then_some((p0, p1))
}

#[inline]
fn lazy_decommit_queue() -> &'static Mutex<VecDeque<u32>> {
    let q = LAZY_DECOMMIT_Q.get_or_init(|| Mutex::new(VecDeque::with_capacity(8192)));
    static WORKER_STARTED: Once = Once::new();
    WORKER_STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("gta6-vmem-decommit".into())
            .spawn(lazy_decommit_worker);
    });
    q
}

/// Queues unmapped in-pool 64 KiB pages for amortized off-thread `VirtualFree(MEM_DECOMMIT)` once
/// the warm cache exceeds `VMEM_LAZY_CACHE_PAGES` (256 MiB). Zero syscalls on the calling thread.
fn enqueue_lazy_decommit_runs(pool: &VmemPool, runs: &[(u64, u64)]) {
    let q_mtx = lazy_decommit_queue();
    let mut q = q_mtx.lock();
    for &(va, bytes) in runs {
        let Some((p0, p1)) = pool_page_range(pool, va, bytes) else {
            continue;
        };
        for p in p0..p1 {
            if !bitmap_test_page(&VMEM_COMMITTED_BITMAP, p) {
                continue;
            }
            let w = p >> 6;
            let bit = 1u64 << (p & 63);
            if (VMEM_QUEUED_BITMAP[w].fetch_or(bit, Ordering::AcqRel) & bit) == 0 {
                q.push_back(p as u32);
            }
        }
    }
    if q.len() > VMEM_LAZY_CACHE_TARGET_PAGES.load(Ordering::Acquire) {
        LAZY_DECOMMIT_CV.notify_one();
    }
}

fn lazy_decommit_worker() {
    // Keep NORMAL thread priority so holding `VMEM_OS_LOCK` + `VMEM_UNMAP_RWLOCK.write()` for a
    // tiny 16-page (1 MiB) decommit slice never suffers priority inversion against foreground
    // streaming/render threads.
    let Some(q_mtx) = LAZY_DECOMMIT_Q.get() else {
        return;
    };
    let mut batch: Vec<u32> = Vec::with_capacity(VMEM_LAZY_CHUNK_BURST_PAGES);
    let mut to_free: Vec<u32> = Vec::with_capacity(VMEM_LAZY_CHUNK_BURST_PAGES);
    let mut runs: Vec<(u64, u64)> = Vec::with_capacity(VMEM_LAZY_CHUNK_BURST_PAGES);

    loop {
        batch.clear();
        let (more_after, burst_mode) = {
            let mut q = q_mtx.lock();
            loop {
                let target = VMEM_LAZY_CACHE_TARGET_PAGES.load(Ordering::Acquire);
                if q.len() > target {
                    break;
                }
                LAZY_DECOMMIT_CV.wait(&mut q);
            }
            let target = VMEM_LAZY_CACHE_TARGET_PAGES.load(Ordering::Acquire);
            let excess = q.len().saturating_sub(target);
            let burst = excess > target.max(512);
            let chunk = if burst {
                VMEM_LAZY_CHUNK_BURST_PAGES
            } else {
                VMEM_LAZY_CHUNK_STEADY_PAGES
            };
            let take = excess.min(chunk);
            for _ in 0..take {
                if let Some(p) = q.pop_front() {
                    batch.push(p);
                }
            }
            (q.len() > target, burst)
        };
        if batch.is_empty() {
            continue;
        }
        let Some(pool) = VMEM_POOL.get() else {
            continue;
        };

        // Strict lock hierarchy: Level 1 `VMEM_OS_LOCK` -> Level 3 `VMEM_UNMAP_RWLOCK.write()`.
        // Mark `VMEM_DECOMMITTING_BITMAP`, clear `COMMITTED` under a nanosecond write lock, and
        // drop BOTH locks BEFORE issuing `VirtualFree(MEM_DECOMMIT)`.
        let mut do_offlock_decommit = false;
        {
            let _os_guard = lock_vmem_os();
            to_free.clear();
            for &p_u32 in &batch {
                let p = p_u32 as usize;
                bitmap_set_page(&VMEM_QUEUED_BITMAP, p, false);
                if !bitmap_test_page(&VMEM_MAPPED_BITMAP, p)
                    && bitmap_test_page(&VMEM_COMMITTED_BITMAP, p)
                    && !bitmap_test_page(&VMEM_DECOMMITTING_BITMAP, p)
                {
                    to_free.push(p_u32);
                }
            }
            if !to_free.is_empty() {
                to_free.sort_unstable();
                runs.clear();
                for &p_u32 in &to_free {
                    let va = pool.pool_base + (p_u32 as u64) * 65536;
                    if let Some(last) = runs.last_mut() {
                        if last.0.saturating_add(last.1) == va {
                            last.1 = last.1.saturating_add(65536);
                            continue;
                        }
                    }
                    runs.push((va, 65536));
                }
                for &p_u32 in &to_free {
                    bitmap_set_page(&VMEM_DECOMMITTING_BITMAP, p_u32 as usize, true);
                }
                {
                    let _w = VMEM_UNMAP_RWLOCK.write();
                    for &p_u32 in &to_free {
                        bitmap_set_page(&VMEM_COMMITTED_BITMAP, p_u32 as usize, false);
                        bitmap_set_page(&VMEM_ZEROED_BITMAP, p_u32 as usize, false);
                    }
                }
                do_offlock_decommit = true;
            }
        }
        if do_offlock_decommit {
            for &(va, bytes) in &runs {
                unsafe {
                    VirtualFree(va as *mut c_void, bytes as usize, MEM_DECOMMIT);
                }
            }
            finish_decommitting_pages(&to_free);
            CNT_LAZY_BG_DECOMMIT_PAGES.fetch_add(to_free.len() as u64, Ordering::Relaxed);
        }
        if more_after {
            let sleep_ms = if burst_mode { 1 } else { 2 };
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
        }
    }
}

/// Lock-free, zero-syscall contiguous committed-extent lookup over all native streaming pages
/// (pool-relative indexing, works at any Windows ASLR address).
#[inline]
pub fn fast_mapped_end(cur: u64, need: usize) -> Option<u64> {
    let pool = VMEM_POOL.get()?;
    if cur < pool.pool_base || cur >= pool.pool_base.saturating_add(pool.pool_size) {
        return None;
    }
    let max_pages = ((pool.pool_size >> 16) as usize).min(VMEM_BM_PAGES);
    let max_words = (max_pages + 63) >> 6;
    let p0 = ((cur - pool.pool_base) >> 16) as usize;
    if p0 >= max_pages {
        return None;
    }
    let mut w = p0 >> 6;
    let b = p0 & 63;
    let first = (VMEM_MAPPED_BITMAP[w].load(Ordering::Acquire)
        & VMEM_COMMITTED_BITMAP[w].load(Ordering::Acquire))
        >> b;
    if (first & 1) == 0 {
        return None;
    }
    let run = first.trailing_ones() as usize;
    let mut end_page = p0 + run;
    let want_end = cur.saturating_add(need.max(1) as u64);
    if run == 64 - b {
        w += 1;
        while w < max_words && pool.pool_base.saturating_add((end_page as u64) << 16) < want_end {
            let word = VMEM_MAPPED_BITMAP[w].load(Ordering::Acquire)
                & VMEM_COMMITTED_BITMAP[w].load(Ordering::Acquire);
            if word == u64::MAX {
                end_page += 64;
                w += 1;
            } else {
                end_page += word.trailing_ones() as usize;
                break;
            }
        }
    }
    Some(pool.pool_base.saturating_add((end_page.min(max_pages) as u64) << 16))
}

/// Lock-free zero-alloc range query for `NativeVmem` 24.4 GiB streaming virtual pool.
#[inline]
pub fn streaming_pool_range() -> (u64, u64) {
    VMEM_POOL
        .get()
        .map_or((0, 0), |p| (p.pool_base, p.pool_base.saturating_add(p.pool_size)))
}

/// Lightweight VA-unmap notification invoked by `gta6_pc_virtual_free` immediately BEFORE OS
/// `VirtualFree(MEM_DECOMMIT | MEM_RELEASE)`.
///
/// Detaches any native GPU resources (`sga::Buffer`, `sga::Image`, `dxr_geom_sidecar`) backed by
/// the unmapped external CPU range and waits for in-flight `read_guard()` readers to finish.
/// When `bytes == 0` (whole-region `MEM_RELEASE` / `MEM_DECOMMIT`), queries the OS allocation
/// extent via `VirtualQuery` instead of maintaining a runtime arena table or 4 MiB bitmap.
pub fn on_va_unmap_notify(addr: u64, bytes: u64) {
    if addr < 0x10000 {
        return;
    }
    let start = addr & !0xFFF;
    let span = if bytes > 0 {
        let end = addr.saturating_add(bytes).saturating_add(0xFFF) & !0xFFF;
        end.saturating_sub(start)
    } else {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let ok = unsafe {
            VirtualQuery(
                start as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ok == 0 || mbi.RegionSize == 0 {
            return;
        }
        let alloc_base = mbi.AllocationBase;
        let mut end = (mbi.BaseAddress as u64).saturating_add(mbi.RegionSize as u64);
        while !alloc_base.is_null() {
            let mut next = MEMORY_BASIC_INFORMATION::default();
            let next_ok = unsafe {
                VirtualQuery(
                    end as *const c_void,
                    &mut next,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            if next_ok == 0 || next.RegionSize == 0 || next.AllocationBase != alloc_base {
                break;
            }
            let next_end = (next.BaseAddress as u64).saturating_add(next.RegionSize as u64);
            if next_end <= end {
                break;
            }
            end = next_end;
        }
        end.saturating_sub(start)
    };
    if span == 0 {
        return;
    }
    notify_va_unmap(start, span);
    let _w = VMEM_UNMAP_RWLOCK.write();
}

/// Returns true when `addr` falls within `Pool1` and inside the pool-relative `VMEM_MAPPED_BITMAP`.
#[inline]
pub fn is_in_streaming_pool_bitmap(addr: u64) -> bool {
    VMEM_POOL.get().is_some_and(|p| {
        addr >= p.pool_base
            && addr < p.pool_base.saturating_add(p.pool_size)
            && ((addr - p.pool_base) >> 16) < (VMEM_BM_PAGES as u64)
    })
}

#[repr(C)]
#[derive(Default)]
pub struct NativeVmemStats {
    pub commit_calls: u64,
    pub mapped_pages: u64,
    pub unmapped_pages: u64,
    pub live_pages: u64,
    pub peak_live_pages: u64,
    pub pool_base: u64,
    pub pool_size: u64,
}

pub fn fill_stats(out: *mut NativeVmemStats) {
    if out.is_null() {
        return;
    }
    let (pool_base, pool_size) = VMEM_POOL
        .get()
        .map_or((0, 0), |p| (p.pool_base, p.pool_size));
    unsafe {
        *out = NativeVmemStats {
            commit_calls: CNT_COMMIT_CALLS.load(Ordering::Relaxed),
            mapped_pages: CNT_MAPPED_PAGES.load(Ordering::Relaxed),
            unmapped_pages: CNT_UNMAPPED_PAGES.load(Ordering::Relaxed),
            live_pages: CNT_LIVE_PAGES.load(Ordering::Relaxed),
            peak_live_pages: CNT_PEAK_LIVE_PAGES.load(Ordering::Relaxed),
            pool_base,
            pool_size,
        };
    }
}

/// Replaces `0x01e6c110` (`InitStreamingVirtualPool(pool_size, phys_size) -> bool`).
///
/// Reserves ONE native 24 GiB `MEM_RESERVE` region (`Pool1 == Pool2`), initializes RAGE's
/// pure-CPU virtual page metadata table (`0x555b0f0`), zeroes the per-vpage PC virtual-address
/// table `[0x71bfb10]`, and commits ZERO physical RAM up front!
pub extern "C" fn vmem_init_phys_pool(pool_size: u64, phys_size: u64) -> u8 {
    let base = exe_base();
    unsafe {
        if *((base + RVA_POOL1_BASE) as *const u64) != 0 {
            return 0;
        }
    }
    let pool_size = if pool_size == 0 {
        24u64 * 1024 * 1024 * 1024
    } else {
        pool_size
    };
    let pool_pages = ((pool_size >> 16) as usize).max(1);
    let phys_pages = ((phys_size >> 16) as usize).max(1);
    let ptr = reserve_streaming_region(pool_size as usize);
    if ptr.is_null() {
        safety::log_line(&format!(
            "FATAL: NativeVmem VirtualAlloc(MEM_RESERVE, {:.1} GiB) failed",
            pool_size as f64 / (1024.0 * 1024.0 * 1024.0)
        ));
        return 0;
    }
    let pool_base = ptr as u64;

    unsafe {
        *((base + RVA_VM_PHYS_SIZE) as *mut u64) = phys_size;
        *((base + RVA_POOL1_BASE) as *mut u64) = pool_base;
        *((base + RVA_POOL2_BASE) as *mut u64) = pool_base; // Single-pool mode: Pool1 == Pool2!
        *((base + RVA_POOL_SIZE) as *mut u64) = pool_size;

        // Initialize RAGE's virtual page metadata table [0x71bfb08], DStorage page destination
        // table [0x71bfb10], and buddy allocator bucket heads via RAGE's pure-CPU 0x555b0f0.
        let init_pt: extern "C" fn(u32) = std::mem::transmute(base + RVA_VM_INIT_PT);
        init_pt(pool_pages as u32);
        let va_table = *((base + RVA_VM_VA_TABLE) as *const *mut u64);
        if va_table.is_null() {
            return 0;
        }
        std::ptr::write_bytes(va_table, 0, pool_pages);

        // Allocate zeroed per-phys-page byte flags [0x71bfab0] (read by 0x04fd2870).
        let rage_alloc: extern "C" fn(usize) -> *mut u8 = std::mem::transmute(base + RVA_RAGE_ALLOC);
        let flags_buf = rage_alloc(phys_pages);
        if flags_buf.is_null() {
            return 0;
        }
        std::ptr::write_bytes(flags_buf, 0, phys_pages);
        *((base + RVA_VM_PHYS_FLAGS) as *mut *mut u8) = flags_buf;

        // Signal single-pool mode (`[0x71bfaa8] = 0`) and zero unused Xbox handles/packed PFN table.
        *((base + RVA_VM_PFN_PACKED) as *mut u64) = 0;
        *((base + RVA_VM_PHYS_POOL_VA) as *mut u64) = 0;
        *((base + RVA_VM_REG_POOL_HANDLE) as *mut u64) = 0;
        *((base + RVA_VM_GPU_QUEUE) as *mut u64) = 0;
        *((base + RVA_VM_FREE_NEXT_PACKED) as *mut u64) = 0;
        *((base + RVA_VM_FREE_HEAD) as *mut u32) = 0;
        *((base + RVA_VM_FREE_TAIL) as *mut u32) = (phys_pages.saturating_sub(1)) as u32;
        *((base + RVA_VM_FREE_COUNT) as *mut u32) = phys_pages as u32;
    }

    let free_pids: Vec<u32> = (0..phys_pages as u32).rev().collect();
    let _ = VMEM_POOL.set(VmemPool {
        pool_base,
        pool_size,
        phys_pages,
        free_pids: Mutex::new(free_pids),
    });

    safety::log_line(&format!(
        "NativeVmem INIT OK: single-pool Pool1==Pool2={pool_base:#x} reserve={:.1} GiB logical_budget={phys_pages} pages ({:.1} MiB, 0 MiB pre-committed!)",
        pool_size as f64 / (1024.0 * 1024.0 * 1024.0),
        phys_size as f64 / (1024.0 * 1024.0)
    ));
    1
}

#[derive(Clone, Copy)]
struct OsRangeOp {
    is_map: bool,
    va: u64,
    bytes: u64,
}

/// Replaces `0x00f2c470` (`CommitVirtualPages(queue)`).
///
/// Translates RAGE's batched map/unmap command stream (`ops 0..5`) directly into coalesced
/// Windows `VirtualAlloc(MEM_COMMIT)` / `VirtualFree(MEM_DECOMMIT)` calls while storing real
/// 64-bit PC virtual addresses directly in `[0x71bfb10][vpage]` (read by `0x04ffd900` for
/// `DStorage OPT_PAGE_DEST`, with zero PFN simulation or PFN->VA table).
pub extern "C" fn vmem_commit_pages(queue: *mut u8) {
    if queue.is_null() {
        return;
    }
    let _bb_vm = crate::blackbox::ScopedThreadOp::enter(
        crate::blackbox::OP_VMEM_COMMIT,
        "vmem_commit_pages",
        1,
    );
    let Some(pool) = VMEM_POOL.get() else {
        return;
    };
    let base = exe_base();
    let pool_pages = (pool.pool_size >> 16) as usize;

    let mut detached = DetachedUnmaps::default();
    let os_guard = lock_vmem_os();

    let mut ops: Vec<OsRangeOp> = Vec::new();
    let mut batch_mapped: u64 = 0;
    let mut batch_unmapped: u64 = 0;

    unsafe {
        let rage_lock: extern "C" fn(*mut c_void) = std::mem::transmute(base + RVA_RAGE_LOCK);
        let rage_unlock: extern "C" fn(*mut c_void) = std::mem::transmute(base + RVA_RAGE_UNLOCK);
        let clear_page_pid: extern "C" fn(u32) -> u32 =
            std::mem::transmute(base + RVA_VM_CLEAR_PAGE_PID);
        let lock_ptr = (base + RVA_VM_LOCK) as *mut c_void;

        rage_lock(lock_ptr);

        let page_table = *((base + RVA_VM_PAGE_TABLE) as *const *mut u64);
        let va_table = *((base + RVA_VM_VA_TABLE) as *const *mut u64);
        let start = *(queue as *const *const u32);
        let end = *(queue.add(8) as *const *const u32);
        if !start.is_null()
            && !end.is_null()
            && end > start
            && !page_table.is_null()
            && !va_table.is_null()
        {
            let n_cmds = (end as usize - start as usize) / 4;
            ops.reserve(n_cmds);
            let mut free = pool.free_pids.lock();
            let free_cnt_ptr = (base + RVA_VM_FREE_COUNT) as *mut u32;
            let mut cur = start;
            while cur < end {
                let w = *cur;
                cur = cur.add(1);
                let op = w >> 29;
                let vpage = (w >> 8) & 0x1F_FFFF;
                let count = (w & 0xFF) + 1;
                let va = pool.pool_base + (vpage as u64) * 65536;
                let bytes = (count as u64) * 65536;
                match op {
                    0 | 1 | 2 => {
                        for i in 0..count {
                            let vp = (vpage + i) as usize;
                            if vp >= pool_pages {
                                break;
                            }
                            let Some(pid) = free.pop() else {
                                static OOM_LOG: AtomicU64 = AtomicU64::new(0);
                                if OOM_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                                    safety::log_line(&format!(
                                        "WARN: NativeVmem logical pid pool exhausted at vpage={vpage:#x}"
                                    ));
                                }
                                break;
                            };
                            *free_cnt_ptr = (*free_cnt_ptr).wrapping_sub(1);
                            let pt_slot = page_table.add(vp);
                            *pt_slot = (*pt_slot & 0xffff_fe00_000f_ffff)
                                | (((pid as u64) & 0x1f_ffff) << 20);
                            let page_va = pool.pool_base + (vp as u64) * 65536;
                            AtomicU64::from_ptr(va_table.add(vp))
                                .store(page_va, Ordering::Release);
                        }
                        batch_mapped += count as u64;
                        if let Some(last) = ops.last_mut() {
                            if last.is_map && last.va + last.bytes == va {
                                last.bytes += bytes;
                                continue;
                            }
                        }
                        ops.push(OsRangeOp {
                            is_map: true,
                            va,
                            bytes,
                        });
                    }
                    3 | 4 | 5 => {
                        for i in 0..count {
                            let vp = vpage + i;
                            let pid = clear_page_pid(vp);
                            if (vp as usize) < pool_pages {
                                AtomicU64::from_ptr(va_table.add(vp as usize))
                                    .store(0, Ordering::Release);
                            }
                            if (pid as usize) < pool.phys_pages {
                                free.push(pid);
                                *free_cnt_ptr = (*free_cnt_ptr).wrapping_add(1);
                            }
                        }
                        batch_unmapped += count as u64;
                        if let Some(last) = ops.last_mut() {
                            if !last.is_map && last.va + last.bytes == va {
                                last.bytes += bytes;
                                continue;
                            }
                        }
                        ops.push(OsRangeOp {
                            is_map: false,
                            va,
                            bytes,
                        });
                    }
                    _ => {}
                }
            }
            drop(free);
        }

        // Reset queue cursors identically to 0x00f2cb68..0x00f2cb7c
        *(queue.add(8) as *mut *const u32) = start;
        *(queue.add(0x18) as *mut u64) = 0;
        *(queue.add(0x20) as *mut u32) = 0;

        rage_unlock(lock_ptr);
    }

    if ops.is_empty() {
        return;
    }

    let mut i = 0usize;
    let trace_io = crate::stutter::io_tex_enabled();
    let mut tot_cmt_us = 0u64;
    let mut tot_zero_us = 0u64;
    let mut tot_unmap_us = 0u64;
    while i < ops.len() {
        if ops[i].is_map {
            let t_op = trace_io.then(std::time::Instant::now);
            let op = ops[i];
            if let Some((p0, p1)) = pool_page_range(pool, op.va, op.bytes) {
                wait_pages_not_decommitting(p0, p1);
                let total_p = p1 - p0;
                let mut already_committed = 0usize;
                for p in p0..p1 {
                    if bitmap_test_page(&VMEM_COMMITTED_BITMAP, p) {
                        already_committed += 1;
                    }
                }
                if already_committed == total_p {
                    // 100% warm cache hit: claim each page under Level-2 `ZERO_SHARDS[p & 63]`
                    // (setting `MAPPED = true` and consuming `VMEM_ZEROED_BITMAP`). Pages already
                    // zeroed off-thread by `gta6-vmem-prezero` skip synchronous `write_bytes(0)`!
                    let t_z = trace_io.then(std::time::Instant::now);
                    let mut prezero_hits = 0u64;
                    let mut dirty_start: Option<usize> = None;
                    for p in p0..p1 {
                        bitmap_set_page(&VMEM_R6_PENDING_BITMAP, p, false);
                        let was_zeroed = {
                            let _shard = ZERO_SHARDS[p & 63].lock();
                            bitmap_set_page(&VMEM_MAPPED_BITMAP, p, true);
                            bitmap_test_and_clear_page(&VMEM_ZEROED_BITMAP, p)
                        };
                        if was_zeroed {
                            prezero_hits += 1;
                            if let Some(ds) = dirty_start.take() {
                                let dva = pool.pool_base + (ds as u64) * 65536;
                                let dlen = (p - ds) * 65536;
                                unsafe {
                                    std::ptr::write_bytes(dva as *mut u8, 0, dlen);
                                }
                            }
                        } else if dirty_start.is_none() {
                            dirty_start = Some(p);
                        }
                    }
                    if let Some(ds) = dirty_start {
                        let dva = pool.pool_base + (ds as u64) * 65536;
                        let dlen = (p1 - ds) * 65536;
                        unsafe {
                            std::ptr::write_bytes(dva as *mut u8, 0, dlen);
                        }
                    }
                    if let Some(tz) = t_z {
                        tot_zero_us += tz.elapsed().as_micros() as u64;
                    }
                    if prezero_hits > 0 {
                        CNT_PREZERO_HIT_PAGES.fetch_add(prezero_hits, Ordering::Relaxed);
                    }
                    CNT_LAZY_REUSED_PAGES.fetch_add(total_p as u64, Ordering::Relaxed);
                } else {
                    let p = unsafe {
                        VirtualAlloc(
                            op.va as *const c_void,
                            op.bytes as usize,
                            MEM_COMMIT,
                            PAGE_READWRITE,
                        )
                    };
                    if p.is_null() {
                        static FAIL_LOG: AtomicU64 = AtomicU64::new(0);
                        if FAIL_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                            safety::log_line(&format!(
                                "WARN: NativeVmem VirtualAlloc(MEM_COMMIT) FAILED va={:#x} bytes={:#x}",
                                op.va, op.bytes
                            ));
                        }
                    } else {
                        let t_z = (already_committed > 0 && trace_io).then(std::time::Instant::now);
                        let mut prezero_hits = 0u64;
                        for pg in p0..p1 {
                            bitmap_set_page(&VMEM_R6_PENDING_BITMAP, pg, false);
                            if bitmap_test_page(&VMEM_COMMITTED_BITMAP, pg) {
                                let was_zeroed = {
                                    let _shard = ZERO_SHARDS[pg & 63].lock();
                                    bitmap_set_page(&VMEM_MAPPED_BITMAP, pg, true);
                                    bitmap_test_and_clear_page(&VMEM_ZEROED_BITMAP, pg)
                                };
                                if was_zeroed {
                                    prezero_hits += 1;
                                } else {
                                    let pva = pool.pool_base + (pg as u64) * 65536;
                                    unsafe {
                                        std::ptr::write_bytes(pva as *mut u8, 0, 65536);
                                    }
                                }
                            } else {
                                // Freshly OS-committed page: Windows guarantees zero-fill.
                                // Mark `MAPPED = true` BEFORE `COMMITTED = true` so `prezero_worker`
                                // never observes `!mapped && committed` on a brand-new page.
                                bitmap_set_page(&VMEM_ZEROED_BITMAP, pg, false);
                                bitmap_set_page(&VMEM_MAPPED_BITMAP, pg, true);
                                bitmap_set_page(&VMEM_COMMITTED_BITMAP, pg, true);
                            }
                        }
                        if let Some(tz) = t_z {
                            tot_zero_us += tz.elapsed().as_micros() as u64;
                        }
                        if prezero_hits > 0 {
                            CNT_PREZERO_HIT_PAGES.fetch_add(prezero_hits, Ordering::Relaxed);
                        }
                        if already_committed > 0 {
                            CNT_LAZY_REUSED_PAGES
                                .fetch_add(already_committed as u64, Ordering::Relaxed);
                        }
                    }
                }
            } else {
                let p = unsafe {
                    VirtualAlloc(
                        op.va as *const c_void,
                        op.bytes as usize,
                        MEM_COMMIT,
                        PAGE_READWRITE,
                    )
                };
                if !p.is_null() {
                    bitmap_set_range(op.va, op.bytes, true);
                }
            }
            if let Some(to) = t_op {
                tot_cmt_us += to.elapsed().as_micros() as u64;
            }
            i += 1;
        } else {
            let t_u = trace_io.then(std::time::Instant::now);
            // Batch consecutive unmap ops: clear `VMEM_MAPPED_BITMAP` in microseconds under write
            // lock (zero `VirtualFree` syscall!), notify observers, and hand in-pool pages to the
            // bounded 256 MiB lazy-decommit cache / background worker.
            let start_i = i;
            while i < ops.len() && !ops[i].is_map {
                i += 1;
            }
            let mut runs: Vec<(u64, u64)> = ops[start_i..i]
                .iter()
                .map(|o| (o.va, o.bytes))
                .collect();
            runs.sort_unstable_by_key(|&(va, _)| va);
            let mut merged: Vec<(u64, u64)> = Vec::with_capacity(runs.len());
            for (va, bytes) in runs {
                if let Some(last) = merged.last_mut() {
                    if last.0.saturating_add(last.1) == va {
                        last.1 = last.1.saturating_add(bytes);
                        continue;
                    }
                }
                merged.push((va, bytes));
            }
            {
                let _w = VMEM_UNMAP_RWLOCK.write();
                for &(va, bytes) in &merged {
                    bitmap_set_range(va, bytes, false);
                    clear_zeroed_range(pool, va, bytes);
                    if let Some((p0, p1)) = pool_page_range(pool, va, bytes) {
                        for p in p0..p1 {
                            bitmap_set_page(&VMEM_R6_PENDING_BITMAP, p, false);
                        }
                    } else {
                        unsafe {
                            VirtualFree(va as *mut c_void, bytes as usize, MEM_DECOMMIT);
                        }
                    }
                }
            }
            // Phase 1 only (pure in-memory VA detach); heavy `META_PRIV_LOCK`, D3D12
            // `SetPrivateData`, and GPU retirement run in Phase 2 AFTER dropping `VMEM_OS_LOCK`.
            detached.extend_detach(&merged);
            enqueue_lazy_decommit_runs(pool, &merged);
            enqueue_prezero_runs(pool, &merged);
            if let Some(tu) = t_u {
                tot_unmap_us += tu.elapsed().as_micros() as u64;
            }
        }
    }
    drop(os_guard);
    let t_fin = trace_io.then(std::time::Instant::now);
    detached.finish();
    if let Some(tf) = t_fin {
        tot_unmap_us += tf.elapsed().as_micros() as u64;
    }
    if trace_io {
        if batch_mapped > 0 || tot_cmt_us > 0 {
            crate::stutter::note_vmem_commit(tot_cmt_us, tot_zero_us, batch_mapped);
        }
        if tot_unmap_us > 0 {
            crate::stutter::note_vmem_unmap(tot_unmap_us);
        }
    }

    let idx = CNT_COMMIT_CALLS.fetch_add(1, Ordering::Relaxed);
    if batch_mapped > 0 {
        CNT_MAPPED_PAGES.fetch_add(batch_mapped, Ordering::Relaxed);
    }
    if batch_unmapped > 0 {
        CNT_UNMAPPED_PAGES.fetch_add(batch_unmapped, Ordering::Relaxed);
    }
    let live = CNT_MAPPED_PAGES
        .load(Ordering::Relaxed)
        .saturating_sub(CNT_UNMAPPED_PAGES.load(Ordering::Relaxed));
    CNT_LIVE_PAGES.store(live, Ordering::Relaxed);
    CNT_PEAK_LIVE_PAGES.fetch_max(live, Ordering::Relaxed);

    if idx < 12 || (idx % 500 == 0 && idx > 0) {
        let (pz_bg, pz_hit) = prezero_stats();
        safety::log_line(&format!(
            "NativeVmem commit #{idx}: +{} -{} pages (live={} = {:.1} MiB, peak={:.1} MiB, reused={}, pz_hit={}, pz_bg={}, bg_decommit={}, ops={})",
            batch_mapped,
            batch_unmapped,
            live,
            (live as f64 * 65536.0) / (1024.0 * 1024.0),
            (CNT_PEAK_LIVE_PAGES.load(Ordering::Relaxed) as f64 * 65536.0) / (1024.0 * 1024.0),
            CNT_LAZY_REUSED_PAGES.load(Ordering::Relaxed),
            pz_hit,
            pz_bg,
            CNT_LAZY_BG_DECOMMIT_PAGES.load(Ordering::Relaxed),
            ops.len()
        ));
    }
}

/// Replaces `0x00b18dc0` (`FlushDeferredUnmapQueue`).
///
/// Decommits up to 512 queued 64 KiB VAs from `[0x71bff00 ..]` using native `VirtualFree(MEM_DECOMMIT)`.
pub extern "C" fn vmem_flush_unmap_queue() {
    let _bb_vm = crate::blackbox::ScopedThreadOp::enter(
        crate::blackbox::OP_VMEM_UNMAP,
        "vmem_flush_unmap_queue",
        1,
    );
    let base = exe_base();
    let mut detached = DetachedUnmaps::default();
    {
        let _os_guard = lock_vmem_os();
        let count_ptr = (base + RVA_VM_UNMAP_COUNT) as *mut u32;
        let n = unsafe { *count_ptr } as usize;
        if n == 0 {
            return;
        }
        let take = n.min(512);
        let mut vas = [0u64; 512];
        unsafe {
            let arr = (base + RVA_VM_UNMAP_ARRAY) as *const u64;
            std::ptr::copy_nonoverlapping(arr, vas.as_mut_ptr(), take);
            *count_ptr = 0;
        }
        // Sort and coalesce contiguous 64 KiB pages into minimal runs before calling
        // `VirtualFree(MEM_DECOMMIT)` and `detach` (eliminates up to 512 individual
        // cross-core TLB shootdowns and 1,536 registry lock acquisitions per flush!).
        let mut valid_n = 0usize;
        for i in 0..take {
            let va = vas[i];
            if va != 0 {
                vas[valid_n] = va;
                valid_n += 1;
            }
        }
        if valid_n == 0 {
            return;
        }
        vas[..valid_n].sort_unstable();
        let mut runs: [(u64, u64); 512] = [(0, 0); 512];
        let mut run_n = 0usize;
        let mut unmapped_pages = 0u64;
        for &va in &vas[..valid_n] {
            if run_n > 0 {
                let (prev_va, prev_bytes) = runs[run_n - 1];
                if prev_va.saturating_add(prev_bytes) == va {
                    runs[run_n - 1].1 = prev_bytes.saturating_add(65536);
                    unmapped_pages += 1;
                    continue;
                } else if va < prev_va.saturating_add(prev_bytes) {
                    continue; // duplicate VA in queue
                }
            }
            runs[run_n] = (va, 65536);
            run_n += 1;
            unmapped_pages += 1;
        }
        if let Some(pool) = VMEM_POOL.get() {
            {
                let _w = VMEM_UNMAP_RWLOCK.write();
                for &(va, bytes) in &runs[..run_n] {
                    bitmap_set_range(va, bytes, false);
                    clear_zeroed_range(pool, va, bytes);
                    if let Some((p0, p1)) = pool_page_range(pool, va, bytes) {
                        for p in p0..p1 {
                            bitmap_set_page(&VMEM_R6_PENDING_BITMAP, p, false);
                        }
                    } else {
                        unsafe {
                            VirtualFree(va as *mut c_void, bytes as usize, MEM_DECOMMIT);
                        }
                    }
                }
            }
            if unmapped_pages > 0 {
                CNT_UNMAPPED_PAGES.fetch_add(unmapped_pages, Ordering::Relaxed);
                let live = CNT_MAPPED_PAGES
                    .load(Ordering::Relaxed)
                    .saturating_sub(CNT_UNMAPPED_PAGES.load(Ordering::Relaxed));
                CNT_LIVE_PAGES.store(live, Ordering::Relaxed);
            }
            detached.extend_detach(&runs[..run_n]);
            enqueue_lazy_decommit_runs(pool, &runs[..run_n]);
            enqueue_prezero_runs(pool, &runs[..run_n]);
        } else {
            {
                let _w = VMEM_UNMAP_RWLOCK.write();
                for &(va, bytes) in &runs[..run_n] {
                    bitmap_set_range(va, bytes, false);
                    unsafe {
                        VirtualFree(va as *mut c_void, bytes as usize, MEM_DECOMMIT);
                    }
                }
            }
            if unmapped_pages > 0 {
                CNT_UNMAPPED_PAGES.fetch_add(unmapped_pages, Ordering::Relaxed);
                let live = CNT_MAPPED_PAGES
                    .load(Ordering::Relaxed)
                    .saturating_sub(CNT_UNMAPPED_PAGES.load(Ordering::Relaxed));
                CNT_LIVE_PAGES.store(live, Ordering::Relaxed);
            }
            detached.extend_detach(&runs[..run_n]);
        }
    }
    detached.finish();
}

/// Replaces `0x04fd2870` (`IsStreamingRangePendingUnmap(addr, len) -> bool`).
/// Safely bounds-checks `addr` against `[Pool1..Pool1+Size)` / `[Pool2..Pool2+Size)` so native
/// D3D12 resources living outside RAGE's streaming virtual pools immediately return `0` instead
/// of underflowing `(addr - Pool2) >> 16` and faulting on `PAGE_TABLE[0xfffde39f]` at `0x4fd2919`.
pub extern "C" fn vmem_is_range_pending_unmap(addr: u64, len: u64) -> u8 {
    if addr == 0 || len == 0 {
        return 0;
    }
    let base = exe_base();
    unsafe {
        let pool1 = *((base + RVA_POOL1_BASE) as *const u64);
        let pool_sz = *((base + RVA_POOL_SIZE) as *const u64);
        let pool2 = *((base + RVA_POOL2_BASE) as *const u64);
        if pool_sz == 0 {
            return 0;
        }
        let pool_base = if pool1 != 0 && addr >= pool1 && addr < pool1.saturating_add(pool_sz) {
            pool1
        } else if pool2 != 0 && addr >= pool2 && addr < pool2.saturating_add(pool_sz) {
            pool2
        } else {
            return 0;
        };
        let page_table = *((base + RVA_VM_PAGE_TABLE) as *const *const u64);
        let phys_flags = *((base + RVA_VM_PHYS_FLAGS) as *const *const u8);
        if page_table.is_null() || phys_flags.is_null() {
            return 0;
        }
        let max_pages = (pool_sz >> 16) as usize;
        if max_pages == 0 {
            return 0;
        }
        let first_p64 = ((addr - pool_base) >> 16) as usize;
        let end_va = addr
            .saturating_add(len)
            .saturating_sub(1)
            .min(pool_base.saturating_add(pool_sz - 1));
        let last_p64 = (((end_va - pool_base) >> 16) as usize).min(max_pages - 1);
        for p64 in first_p64..=last_p64 {
            let entry = *page_table.add(p64);
            let pid = ((entry >> 20) & 0x1f_ffff) as u32;
            if pid != 0x1f_ffff && *phys_flags.add(pid as usize) != 0 {
                return 1;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zeroed_bitmap_test_and_clear_is_once() {
        let idx = 131_071usize; // arbitrary high page index unused during unit test
        bitmap_set_page(&VMEM_ZEROED_BITMAP, idx, false);
        assert!(!bitmap_test_page(&VMEM_ZEROED_BITMAP, idx));
        assert!(!bitmap_test_and_clear_page(&VMEM_ZEROED_BITMAP, idx));
        bitmap_set_page(&VMEM_ZEROED_BITMAP, idx, true);
        assert!(bitmap_test_page(&VMEM_ZEROED_BITMAP, idx));
        assert!(bitmap_test_and_clear_page(&VMEM_ZEROED_BITMAP, idx));
        assert!(!bitmap_test_page(&VMEM_ZEROED_BITMAP, idx));
        assert!(!bitmap_test_and_clear_page(&VMEM_ZEROED_BITMAP, idx));
    }

    #[test]
    fn r6_interior_page_range_excludes_partial_boundaries() {
        // Sub-64KiB texture -> no interior page
        assert_eq!(r6_interior_va_range(0x1000_0000, 65535), None);
        // Unaligned start & end -> strictly interior pages only
        assert_eq!(r6_interior_va_range(0x1000_1000, 0x24000), Some((0x1001_0000, 0x1002_0000)));
        // Exact 64 KiB alignment -> all interior pages
        assert_eq!(r6_interior_va_range(0x1002_0000, 0x40000), Some((0x1002_0000, 0x1006_0000)));
        // Unaligned spanning only 2 partial pages (no whole page inside)
        assert_eq!(r6_interior_va_range(0x1000_8000, 0x14000), None);
    }

    #[test]
    fn r6_bitmap_accounting_and_pending_clear() {
        let p = 131_070usize;
        bitmap_set_page(&VMEM_MAPPED_BITMAP, p, true);
        bitmap_set_page(&VMEM_COMMITTED_BITMAP, p, true);
        bitmap_set_page(&VMEM_R6_PENDING_BITMAP, p, true);
        let before = r6_live_saved_bytes();
        // Simulate R6 decommit: clear COMMITTED while MAPPED stays 1
        assert!(bitmap_test_and_clear_page(&VMEM_R6_PENDING_BITMAP, p));
        bitmap_set_page(&VMEM_COMMITTED_BITMAP, p, false);
        assert_eq!(r6_live_saved_bytes(), before + 65536);
        // Simulate subsequent unmap: MAPPED becomes 0 -> saved returns to baseline
        bitmap_set_page(&VMEM_MAPPED_BITMAP, p, false);
        assert_eq!(r6_live_saved_bytes(), before);
    }

    #[test]
    fn offlock_decommitting_bitmap_wakes_remapper() {
        let p = 131_069usize;
        bitmap_set_page(&VMEM_DECOMMITTING_BITMAP, p, true);
        assert!(any_decommitting(p, p + 1));
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            finish_decommitting_pages(&[p as u32]);
        });
        wait_pages_not_decommitting(p, p + 1);
        assert!(!any_decommitting(p, p + 1));
        handle.join().unwrap();
    }
}
