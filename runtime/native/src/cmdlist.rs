//! Phase 3.1: Pure Native Windows D3D12 Command Lists, Allocators, Command Signatures,
//! Barriers & Cross-Queue Fence Synchronization.
//!
//! Replaces RAGE's Xbox `ID3D12GraphicsCommandList8` / `ID3D12CommandAllocator` /
//! `ID3D12CommandSignature` layer and directly replaces RAGE's 9 core EXE command-list
//! control functions via `tools/pe_relinker`:
//! - `0x02474cc0` (`cl_resetx`) -> `cl_reset_rage` (with per-CL & per-allocator fence wait!)
//! - `0x000320e0` (`barrier_flush1`, Gfx) -> `cl_flush_barriers_gfx`
//! - `0x04da61b0` (`barrier_flush2`, Comp) -> `cl_flush_barriers_comp`
//! - `0x006c6630` (`sig_gfx`) -> `cl_signal_sync_gfx`
//! - `0x007d2150` (`sig_comp`) -> `cl_signal_sync_comp`
//! - `0x02484ad0` (`wait_gfx`) -> `cl_wait_sync_gfx`
//! - `0x0248ff40` (`wait_comp`) -> `cl_wait_sync_comp`
//! - `0x0248ffd0` (`wv32`) -> `InlineRet`
//! - `0x00979650` (`copy_mem`) -> `cl_copy_mem_rage`
//!
//! ZERO inline Xbox PM4 packets (`put == [0; 5]`), ZERO legacy `XboxResource` wrappers,
//! ZERO CPU page-watch tracking, and per-CL `last_submit_fence` wait before `Reset` (eliminates
//! WARP `id=553` in-flight command-list reset races).

#![allow(non_snake_case)]

use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use windows::Win32::Foundation::{FALSE, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows_core::Interface;

use crate::{big0, descriptors, device, image, internal_shaders, pipeline, safety};

const S_OK: i32 = 0;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;


// RAGE EXE RVAs for lazy CL open, native CL close, submission node append & global sync counter
const RVA_CL_LAZY_GFX: usize = 0x0018_8430;
const RVA_CL_LAZY_COMP: usize = 0x0247_4a90;
const RVA_CL_CLOSE_GFX: usize = 0x0000_7270;
const RVA_CL_CLOSE_COMP: usize = 0x0010_e0b0;
const RVA_CL_APPEND_NODE_GFX: usize = 0x04f2_0320;
const RVA_CL_APPEND_NODE_COMP: usize = 0x0522_3500;
const RVA_GLOBAL_SYNC_VAL: usize = 0x0a94_37ac;

/// Native RAGE SubmissionThread node types (`0x02481e90` / `0x02482217`):
/// - `4`: `queue->Signal(fence, val)` (`[node+0x08]=0`, `[node+0x10]=ID3D12Fence*`, `[node+0x18]=val`, `[node+0x01]=1` flush)
/// - `5`: `queue->Wait(fence, val)` (`[node+0x08]=0`, `[node+0x10]=ID3D12Fence*`, `[node+0x18]=val`)
pub const NODE_TYPE_NATIVE_SIGNAL: u8 = 4;
pub const NODE_TYPE_NATIVE_WAIT: u8 = 5;

// Telemetry counters (read by Frame #N stats)
pub static TOTAL_DRAWS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_DISPATCHES: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_RT_DISPATCHES: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_MESH_DISPATCHES: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_TRANSITIONS: AtomicU64 = AtomicU64::new(0);
pub static TOTAL_ENH_BARRIERS: AtomicU64 = AtomicU64::new(0);
pub static WV_FENCE_SIGNALS: AtomicU64 = AtomicU64::new(0);
pub static WV_FENCE_WAITS: AtomicU64 = AtomicU64::new(0);
pub static WV_CL_SPLITS: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NativeCmdListStats {
    pub draws: u64,
    pub dispatches: u64,
    pub rt_dispatches: u64,
    pub mesh_dispatches: u64,
    pub transitions: u64,
    pub enh_barriers: u64,
    pub wv_signals: u64,
    pub wv_waits: u64,
    pub wv_splits: u64,
    pub upring_bytes: u64,
    pub upring_wraps: u64,
    pub upring_waits: u64,
    pub root_srv_bytes: u64,
    pub root_srv_allocs: u64,
}

pub fn fill_stats(out: *mut NativeCmdListStats) {
    if out.is_null() {
        return;
    }
    unsafe {
        *out = NativeCmdListStats {
            draws: TOTAL_DRAWS.load(Ordering::Relaxed),
            dispatches: TOTAL_DISPATCHES.load(Ordering::Relaxed),
            rt_dispatches: TOTAL_RT_DISPATCHES.load(Ordering::Relaxed),
            mesh_dispatches: TOTAL_MESH_DISPATCHES.load(Ordering::Relaxed),
            transitions: TOTAL_TRANSITIONS.load(Ordering::Relaxed),
            enh_barriers: TOTAL_ENH_BARRIERS.load(Ordering::Relaxed),
            wv_signals: WV_FENCE_SIGNALS.load(Ordering::Relaxed),
            wv_waits: WV_FENCE_WAITS.load(Ordering::Relaxed),
            wv_splits: WV_CL_SPLITS.load(Ordering::Relaxed),
            upring_bytes: 0,
            upring_wraps: 0,
            upring_waits: 0,
            root_srv_bytes: 0,
            root_srv_allocs: 0,
        };
    }
}

#[inline]
fn to_native_list_type(kind: u32) -> D3D12_COMMAND_LIST_TYPE {
    match kind {
        2 if !safety::diag_serialize_compute() => D3D12_COMMAND_LIST_TYPE_COMPUTE,
        3 => D3D12_COMMAND_LIST_TYPE_COPY,
        _ => D3D12_COMMAND_LIST_TYPE_DIRECT,
    }
}

#[inline]
fn borrow_native_res(raw: *mut c_void) -> Option<ID3D12Resource> {
    if raw.is_null() {
        return None;
    }
    unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&raw) }.cloned()
}

// =============================================================================
// Native PC ID3D12CommandAllocator (ZERO COM vtable wrapper!)
// =============================================================================

const MAX_SPARE_ALLOCS: u64 = 48;
const MAX_IDLE_SPARES_PER_BUCKET: usize = 24;

/// Pressure-aware `ID3D12CommandAllocator` recreate interval on hardware GPUs:
/// command allocator PM4 chunks live in host/NonLocal system RAM, NOT local VRAM. Keep warm
/// allocators untouched (`u32::MAX`) whenever host physical RAM is ample (`!sys_ram_tight`)—
/// including under VRAM-only `Moderate`/`High`/`Critical`—eliminating periodic AMD UMD
/// `CreateCommandAllocator` / `MakeResident` storms on `RT` and `REC_WRK`. Tighten to `32`/`16`
/// only when host physical RAM is genuinely tight (`sys_ram_tight == true`).
#[inline]
pub(crate) fn alloc_recreate_interval_eval(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) -> u32 {
    if !sys_ram_tight {
        return u32::MAX;
    }
    match level {
        crate::mem_pressure::PressureLevel::Normal => u32::MAX,
        crate::mem_pressure::PressureLevel::Moderate => 32,
        crate::mem_pressure::PressureLevel::High
        | crate::mem_pressure::PressureLevel::Critical => 16,
    }
}

#[inline]
fn alloc_recreate_interval() -> u32 {
    alloc_recreate_interval_eval(
        crate::mem_pressure::level(),
        crate::mem_pressure::is_sys_ram_tight(),
    )
}

#[inline]
pub(crate) fn idle_spares_for_pressure_eval(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) -> usize {
    if !sys_ram_tight {
        return MAX_IDLE_SPARES_PER_BUCKET;
    }
    match level {
        crate::mem_pressure::PressureLevel::Normal => MAX_IDLE_SPARES_PER_BUCKET,
        crate::mem_pressure::PressureLevel::Moderate => 1,
        crate::mem_pressure::PressureLevel::High
        | crate::mem_pressure::PressureLevel::Critical => 0,
    }
}

#[inline]
fn idle_spares_for_pressure(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) -> usize {
    idle_spares_for_pressure_eval(level, sys_ram_tight)
}

/// Actively sweeps completed idle spare command allocators from `BUSY_ALLOC_POOLS` when host
/// physical RAM is genuinely tight (`sys_ram_tight == true`).
pub fn trim_idle_allocators_for_pressure(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) {
    if safety::is_submission_frozen() || !sys_ram_tight {
        return;
    }
    let Some(pools) = BUSY_ALLOC_POOLS.get() else {
        return;
    };
    let Some(done) = safety::capture_completed_queue_fvs() else {
        return;
    };
    let max_idle = idle_spares_for_pressure(level, sys_ram_tight);
    let mut trim_raws: Vec<usize> = Vec::new();
    for bucket in pools.iter() {
        let Some(mut q) = bucket.try_lock() else {
            continue;
        };
        let mut completed_kept = 0usize;
        let mut i = 0usize;
        while i < q.len() {
            if entry_is_completed(&q[i].entry, &done) {
                completed_kept += 1;
                if completed_kept > max_idle {
                    if let Some(ba) = q.remove(i) {
                        trim_raws.push(ba.alloc.into_raw() as usize);
                        continue;
                    }
                }
            }
            i += 1;
        }
    }
    if !trim_raws.is_empty() {
        let n_trim = trim_raws.len() as u64;
        {
            let mut map = alloc_fvs_map().write();
            for &raw in &trim_raws {
                map.remove(&raw);
            }
        }
        let _ = ALLOC_POOL_SPARES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
            Some(c.saturating_sub(n_trim))
        });
        crate::retire::drop_com_async(trim_raws);
    }
}

struct AllocEntry {
    fvs: [AtomicU64; safety::MAX_WATCHED_QUEUES],
    resets: AtomicU32,
}

type AllocFvs = Arc<AllocEntry>;

struct BusyAlloc {
    alloc: ID3D12CommandAllocator,
    entry: AllocFvs,
}

static ALLOC_FVS: OnceLock<RwLock<FxHashMap<usize, AllocFvs>>> = OnceLock::new();
static BUSY_ALLOC_POOLS: OnceLock<[Mutex<VecDeque<BusyAlloc>>; 3]> = OnceLock::new();
static ALLOC_POOL_SPARES: AtomicU64 = AtomicU64::new(0);
static ALLOC_SWAP_RECYCLED: AtomicU64 = AtomicU64::new(0);
static ALLOC_SWAP_CREATED: AtomicU64 = AtomicU64::new(0);
static ALLOC_SWAP_BLOCKED: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn alloc_swap_stats() -> (u64, u64, u64, u64) {
    (
        ALLOC_POOL_SPARES.load(Ordering::Relaxed),
        ALLOC_SWAP_RECYCLED.load(Ordering::Relaxed),
        ALLOC_SWAP_CREATED.load(Ordering::Relaxed),
        ALLOC_SWAP_BLOCKED.load(Ordering::Relaxed),
    )
}

fn alloc_fvs_map() -> &'static RwLock<FxHashMap<usize, AllocFvs>> {
    ALLOC_FVS.get_or_init(|| RwLock::new(FxHashMap::default()))
}

fn busy_alloc_pools() -> &'static [Mutex<VecDeque<BusyAlloc>>; 3] {
    BUSY_ALLOC_POOLS.get_or_init(|| {
        [
            Mutex::new(VecDeque::with_capacity(64)),
            Mutex::new(VecDeque::with_capacity(32)),
            Mutex::new(VecDeque::with_capacity(16)),
        ]
    })
}

#[inline]
fn native_type_bucket(kind: u32) -> usize {
    match kind {
        2 if !safety::diag_serialize_compute() => 1,
        3 => 2,
        _ => 0,
    }
}

#[inline]
fn entry_is_completed(entry: &AllocEntry, done: &safety::AllQueueFvs) -> bool {
    for (slot, fv_atom) in entry.fvs.iter().enumerate() {
        let need = fv_atom.load(Ordering::Acquire);
        if need > 0 && done[slot] < need {
            return false;
        }
    }
    true
}

#[inline]
fn clear_entry_after_complete(entry: &AllocEntry) {
    for fv_atom in &entry.fvs {
        fv_atom.store(0, Ordering::Release);
    }
}

#[inline]
fn borrow_native_alloc(raw: *mut c_void) -> Option<ID3D12CommandAllocator> {
    if raw.is_null() {
        return None;
    }
    unsafe { <ID3D12CommandAllocator as Interface>::from_raw_borrowed(&raw) }.cloned()
}

#[inline]
fn lookup_alloc_fvs(raw: *const c_void) -> Option<AllocFvs> {
    if raw.is_null() {
        return None;
    }
    alloc_fvs_map().read().get(&(raw as usize)).cloned()
}

/// Replaces `mov rcx, [rsi]; mov rax, [rcx]; call [rax + 0x40]` (`ID3D12CommandAllocator::Reset`)
/// at `0x04e9b575` (`sga::CommandAllocator::Recycle`, called with `rcx = rsi = item`, while the
/// per-item mutex `[item + 0x10]` is held):
/// - Fast path: if all fences recorded on the current allocator have completed on the GPU, clears
///   its fence state and calls native `ID3D12CommandAllocator::Reset`.
/// - Busy path (GPU still executing command lists from this allocator): NEVER stalls the caller
///   mid-frame (`WAIT_QSLOT`). Instead swaps `*(item + 0x00)` with a completed allocator from the
///   per-type `BUSY_ALLOC_POOLS` (or creates a spare native allocator up to `MAX_SPARE_ALLOCS`)
///   and parks the in-flight allocator safely in `BUSY_ALLOC_POOLS` until its fences complete.
#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_alloc_reset(item: *mut u8) -> i32 {
    if item.is_null() {
        return E_INVALIDARG;
    }
    let old_raw = unsafe { *(item as *const *mut c_void) };
    if old_raw.is_null() {
        return E_INVALIDARG;
    }
    let kind = unsafe { *(item.add(0x28) as *const u32) };

    let Some(old_entry) = lookup_alloc_fvs(old_raw) else {
        if let Some(na) = borrow_native_alloc(old_raw) {
            if let Err(e) = unsafe { na.Reset() } {
                return e.code().0;
            }
        }
        return S_OK;
    };

    let Some(done) = safety::capture_completed_queue_fvs() else {
        safety::trip_device_removed(0x887A_0005u32 as i32, "gta6_native_alloc_reset");
        return 0x887A_0005u32 as i32;
    };

    if entry_is_completed(&old_entry, &done) {
        clear_entry_after_complete(&old_entry);
        let reset_n = old_entry.resets.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let recreate_every = alloc_recreate_interval();
        if recreate_every != u32::MAX
            && reset_n % recreate_every == 0
            && !safety::is_submission_frozen()
            && let Some(g) = device::try_gpu()
            && !g.caps.is_warp
        {
            let t_al = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
            if let Ok(fresh_alloc) = unsafe {
                g.device
                    .CreateCommandAllocator::<ID3D12CommandAllocator>(to_native_list_type(kind))
            } {
                if let Some(t0) = t_al {
                    let us = t0.elapsed().as_micros() as u64;
                    crate::stutter::note_alloc_new(us);
                    crate::profile::lowframe_note_slow("cmd_alloc_recreate", us, kind as u64);
                }
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_cmd_alloc(&fresh_alloc);
                }
                let fresh_raw = fresh_alloc.into_raw();
                {
                    let mut map = alloc_fvs_map().write();
                    map.remove(&(old_raw as usize));
                    map.insert(
                        fresh_raw as usize,
                        Arc::new(AllocEntry {
                            fvs: std::array::from_fn(|_| AtomicU64::new(0)),
                            resets: AtomicU32::new(0),
                        }),
                    );
                }
                unsafe {
                    *(item as *mut *mut c_void) = fresh_raw;
                }
                crate::retire::drop_com_async(vec![old_raw as usize]);
                return S_OK;
            }
        }
        if let Some(na) = borrow_native_alloc(old_raw) {
            if let Err(e) = unsafe { na.Reset() } {
                return e.code().0;
            }
        }
        return S_OK;
    }

    // Busy path: swap in a completed allocator from the pool or allocate a bounded spare.
    let bucket = native_type_bucket(kind);
    let mut trim_raws: Vec<usize> = Vec::new();
    let recycled = {
        let mut q = busy_alloc_pools()[bucket].lock();
        let pos = q.iter().position(|ba| entry_is_completed(&ba.entry, &done));
        let taken = pos.and_then(|idx| q.remove(idx));
        // Trim excess completed idle spares in this bucket beyond the pressure-aware floor.
        let max_idle = idle_spares_for_pressure(
            crate::mem_pressure::level(),
            crate::mem_pressure::is_sys_ram_tight(),
        );
        let mut completed_kept = 0usize;
        let mut i = 0usize;
        while i < q.len() {
            if entry_is_completed(&q[i].entry, &done) {
                completed_kept += 1;
                if completed_kept > max_idle {
                    if let Some(ba) = q.remove(i) {
                        trim_raws.push(ba.alloc.into_raw() as usize);
                        continue;
                    }
                }
            }
            i += 1;
        }
        taken
    };
    if !trim_raws.is_empty() {
        let n_trim = trim_raws.len() as u64;
        {
            let mut map = alloc_fvs_map().write();
            for &raw in &trim_raws {
                map.remove(&raw);
            }
        }
        let _ = ALLOC_POOL_SPARES.fetch_update(Ordering::AcqRel, Ordering::Acquire, |c| {
            Some(c.saturating_sub(n_trim))
        });
        crate::retire::drop_com_async(trim_raws);
    }
    if let Some(rec) = recycled {
        clear_entry_after_complete(&rec.entry);
        if let Err(e) = unsafe { rec.alloc.Reset() } {
            // Put back untouched so we never drop an allocator unexpectedly; propagate error.
            busy_alloc_pools()[bucket].lock().push_back(rec);
            return e.code().0;
        }
        let old_owned = unsafe { ID3D12CommandAllocator::from_raw(old_raw) };
        unsafe {
            *(item as *mut *mut c_void) = rec.alloc.into_raw();
        }
        busy_alloc_pools()[bucket].lock().push_back(BusyAlloc {
            alloc: old_owned,
            entry: old_entry,
        });
        ALLOC_SWAP_RECYCLED.fetch_add(1, Ordering::Relaxed);
        return S_OK;
    }

    if let Some(g) = device::gpu() {
        let reserved = ALLOC_POOL_SPARES
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < MAX_SPARE_ALLOCS).then_some(cur + 1)
            })
            .is_ok();
        if reserved {
            let t_al = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
            match unsafe {
                g.device
                    .CreateCommandAllocator::<ID3D12CommandAllocator>(to_native_list_type(kind))
            } {
                Ok(fresh_alloc) => {
                    if let Some(t0) = t_al {
                        let us = t0.elapsed().as_micros() as u64;
                        crate::stutter::note_alloc_new(us);
                        crate::profile::lowframe_note_slow("cmd_alloc_swap_new", us, kind as u64);
                    }
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_cmd_alloc(&fresh_alloc);
                    }
                    let fresh_raw = fresh_alloc.into_raw();
                    alloc_fvs_map().write().insert(
                        fresh_raw as usize,
                        Arc::new(AllocEntry {
                            fvs: std::array::from_fn(|_| AtomicU64::new(0)),
                            resets: AtomicU32::new(0),
                        }),
                    );
                    let old_owned = unsafe { ID3D12CommandAllocator::from_raw(old_raw) };
                    unsafe {
                        *(item as *mut *mut c_void) = fresh_raw;
                    }
                    busy_alloc_pools()[bucket].lock().push_back(BusyAlloc {
                        alloc: old_owned,
                        entry: old_entry,
                    });
                    ALLOC_SWAP_CREATED.fetch_add(1, Ordering::Relaxed);
                    return S_OK;
                }
                Err(_) => {
                    ALLOC_POOL_SPARES.fetch_sub(1, Ordering::AcqRel);
                }
            }
        }
    }

    // Bounded-cap fallback: wait on in-flight fences and reset in place (flushes deferred Signal).
    // Never reset the command allocator unless every queue slot fence actually completed on GPU.
    ALLOC_SWAP_BLOCKED.fetch_add(1, Ordering::Relaxed);
    for (slot, fv_atom) in old_entry.fvs.iter().enumerate() {
        let need = fv_atom.load(Ordering::Acquire);
        if need > 0 && !safety::wait_queue_slot(slot, need) {
            return 0x887A_0005u32 as i32;
        }
    }
    clear_entry_after_complete(&old_entry);
    if let Some(na) = borrow_native_alloc(old_raw) {
        if let Err(e) = unsafe { na.Reset() } {
            return e.code().0;
        }
    }
    S_OK
}

pub fn create_allocator(
    _owner_dev: *mut c_void,
    kind: u32,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let Some(g) = device::gpu() else {
        unsafe { *out = std::ptr::null_mut() };
        return E_INVALIDARG;
    };
    match unsafe {
        g.device
            .CreateCommandAllocator::<ID3D12CommandAllocator>(to_native_list_type(kind))
    } {
        Ok(alloc) => {
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_cmd_alloc(&alloc);
            }
            let raw = alloc.into_raw();
            alloc_fvs_map().write().insert(
                raw as usize,
                Arc::new(AllocEntry {
                    fvs: std::array::from_fn(|_| AtomicU64::new(0)),
                    resets: AtomicU32::new(0),
                }),
            );
            unsafe { *out = raw };
            S_OK
        }
        Err(e) => {
            unsafe { *out = std::ptr::null_mut() };
            e.code().0
        }
    }
}

// =============================================================================
// Native PC ID3D12CommandSignature (ZERO COM vtable wrapper!)
// =============================================================================

const MAX_CMD_SIGS: usize = 64;

struct CmdSigSlot {
    raw: AtomicUsize,
    // bit 31 = is_compute, bits 0..31 = byte_stride
    meta: AtomicU32,
}

static CMD_SIG_SLOTS: [CmdSigSlot; MAX_CMD_SIGS] = [const {
    CmdSigSlot {
        raw: AtomicUsize::new(0),
        meta: AtomicU32::new(0),
    }
}; MAX_CMD_SIGS];
static CMD_SIG_COUNT: AtomicUsize = AtomicUsize::new(0);
static CMD_SIG_REG_LOCK: Mutex<()> = Mutex::new(());
static CMD_SIG_OVERFLOW: OnceLock<Mutex<FxHashMap<usize, (bool, u32)>>> = OnceLock::new();

fn register_cmd_sig_meta(raw: usize, is_compute: bool, byte_stride: u32) {
    let packed = (byte_stride & 0x7FFF_FFFF) | if is_compute { 0x8000_0000 } else { 0 };
    let _g = CMD_SIG_REG_LOCK.lock();
    let n = CMD_SIG_COUNT.load(Ordering::Relaxed);
    for i in 0..n {
        if CMD_SIG_SLOTS[i].raw.load(Ordering::Relaxed) == raw {
            CMD_SIG_SLOTS[i].meta.store(packed, Ordering::Release);
            return;
        }
    }
    if n < MAX_CMD_SIGS {
        CMD_SIG_SLOTS[n].meta.store(packed, Ordering::Relaxed);
        CMD_SIG_SLOTS[n].raw.store(raw, Ordering::Release);
        CMD_SIG_COUNT.store(n + 1, Ordering::Release);
        return;
    }
    CMD_SIG_OVERFLOW
        .get_or_init(|| Mutex::new(FxHashMap::default()))
        .lock()
        .insert(raw, (is_compute, byte_stride));
}

#[inline]
fn lookup_cmd_sig_meta(p: *const c_void) -> Option<(bool, u32)> {
    let raw = p as usize;
    if raw == 0 {
        return None;
    }
    let n = CMD_SIG_COUNT.load(Ordering::Acquire);
    for i in 0..n {
        if CMD_SIG_SLOTS[i].raw.load(Ordering::Acquire) == raw {
            let m = CMD_SIG_SLOTS[i].meta.load(Ordering::Relaxed);
            let stride = m & 0x7FFF_FFFF;
            return (stride != 0).then_some(((m & 0x8000_0000) != 0, stride));
        }
    }
    if let Some(ov) = CMD_SIG_OVERFLOW.get() {
        let &(is_compute, stride) = ov.lock().get(&raw)?;
        return (stride != 0).then_some((is_compute, stride));
    }
    None
}

#[inline]
fn res_width_fast_or_desc(res_raw: usize, res: &ID3D12Resource) -> u64 {
    if let Some(w) = big0::res_width_fast(res_raw) {
        return w;
    }
    if let Some(w) = crate::buffer::slab_res_width_fast(res_raw) {
        return w;
    }
    unsafe { res.GetDesc().Width }
}

const TLS_IND_CACHE_LEN: usize = 8;

struct TlsIndBufCache {
    epoch: u64,
    next: usize,
    entries: [(usize, u64, u64); TLS_IND_CACHE_LEN],
}

impl TlsIndBufCache {
    const fn empty() -> Self {
        Self {
            epoch: 0,
            next: 0,
            entries: [(0, 0, 0); TLS_IND_CACHE_LEN],
        }
    }
}

thread_local! {
    static TLS_IND_BUF_CACHE: RefCell<TlsIndBufCache> = const { RefCell::new(TlsIndBufCache::empty()) };
}

/// Fast lock-free thread-local lookup of `(width, gpu_va)` for indirect-argument/count buffers,
/// invalidated automatically whenever any native buffer is destroyed or VA-unmapped.
#[inline]
fn res_width_and_va_cached(res_raw: usize, res: &ID3D12Resource, need_va: bool) -> (u64, u64) {
    let cur_gen = crate::buffer::destroy_gen();
    let hit = TLS_IND_BUF_CACHE.with(|c| {
        let b = c.borrow();
        if b.epoch == cur_gen {
            for &(k, w, va) in &b.entries {
                if k == res_raw && (!need_va || va != 0) {
                    return Some((w, va));
                }
            }
        }
        None
    });
    if let Some(pair) = hit {
        return pair;
    }
    let w = res_width_fast_or_desc(res_raw, res);
    let va = if need_va {
        unsafe { res.GetGPUVirtualAddress() }
    } else {
        0
    };
    TLS_IND_BUF_CACHE.with(|c| {
        let mut b = c.borrow_mut();
        if b.epoch != cur_gen {
            b.epoch = cur_gen;
            b.next = 0;
            b.entries = [(0, 0, 0); TLS_IND_CACHE_LEN];
        }
        for e in &mut b.entries {
            if e.0 == res_raw {
                e.1 = w;
                if va != 0 {
                    e.2 = va;
                }
                return;
            }
        }
        let slot = b.next;
        b.entries[slot] = (res_raw, w, va);
        b.next = (slot + 1) & (TLS_IND_CACHE_LEN - 1);
    });
    (w, va)
}

pub fn create_command_signature(
    _owner_dev: *mut c_void,
    desc: *const D3D12_COMMAND_SIGNATURE_DESC,
    out: *mut *mut c_void,
) -> i32 {
    if out.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    let Some(g) = device::gpu() else {
        return E_INVALIDARG;
    };
    let d = unsafe { &*desc };
    let byte_stride = d.ByteStride;
    let args = if !d.pArgumentDescs.is_null() && d.NumArgumentDescs > 0 {
        unsafe {
            std::slice::from_raw_parts(d.pArgumentDescs, (d.NumArgumentDescs as usize).min(16))
        }
    } else {
        &[]
    };
    let is_compute = args.iter().any(|a| a.Type.0 == 2);
    let mut sig_opt: Option<ID3D12CommandSignature> = None;
    let hr = unsafe { g.device.CreateCommandSignature(d, None, &mut sig_opt) };
    static CS_LOG: AtomicU64 = AtomicU64::new(0);
    if CS_LOG.fetch_add(1, Ordering::Relaxed) < 16 {
        let types: Vec<i32> = args.iter().map(|a| a.Type.0).collect();
        safety::log_line(&format!(
            "Native PC CreateCommandSignature (real COM): stride={byte_stride} nargs={} types={types:?} ok={}",
            args.len(),
            hr.is_ok() && sig_opt.is_some()
        ));
    }
    let sig = match (hr, sig_opt) {
        (Ok(()), Some(s)) => s,
        (Err(e), _) => return e.code().0,
        _ => return E_INVALIDARG,
    };
    let recorded_stride = byte_stride;
    let raw = sig.into_raw();
    register_cmd_sig_meta(raw as usize, is_compute, recorded_stride);
    unsafe { *out = raw };
    S_OK
}

// =============================================================================
// NativeCommandList State & Layout
// =============================================================================

struct RootState {
    words: [u32; pipeline::PC_ROOT_WORDS],
    views: [u64; 16],
    tlas: [u64; 16],
}

impl Default for RootState {
    fn default() -> Self {
        Self { words: [0; pipeline::PC_ROOT_WORDS], views: [0; 16], tlas: [0; 16] }
    }
}

struct DrawState {
    allocator: Option<ID3D12CommandAllocator>,
    allocator_fvs: Option<AllocFvs>,
    gfx_srv_slots: [u8; crate::g6pr::G6PR_MAX_ROOT_SRVS],
    comp_srv_slots: [u8; crate::g6pr::G6PR_MAX_ROOT_SRVS],
    gfx_prog_hash: u64,
    comp_prog_hash: u64,
    comp_ctx_raw: usize,
    comp_is_gbuf_fixup: bool,
    comp_table_counts: [u32; 4],
    gfx_table_counts: [u32; 4],
    diag_gfx_cap: Option<crate::diag_shader_capture::PendingCapture>,
    gfx: RootState,
    comp: RootState,
    dirty_gfx_root: bool,
    dirty_comp_root: bool,
    /// Last bound PC `ID3D12RootSignature*`, root constants, and root SRV VAs per pipeline so
    /// `flush_bindings` emits only changed constant spans and changed SRV VAs (100% invalidated
    /// whenever RS changes, `Set*RootSignature` runs, internal native draws run, or `reset_fast`).
    gfx_bound_rs: usize,
    comp_bound_rs: usize,
    gfx_bound_valid: bool,
    comp_bound_valid: bool,
    gfx_bound_words: [u32; pipeline::PC_ROOT_WORDS],
    comp_bound_words: [u32; pipeline::PC_ROOT_WORDS],
    gfx_bound_srv_va: [u64; crate::g6pr::G6PR_MAX_ROOT_SRVS],
    comp_bound_srv_va: [u64; crate::g6pr::G6PR_MAX_ROOT_SRVS],
    /// Last compute dispatch's `(cb0[0] = GLOBAL, cb0[1] = LOCAL)` `HEAP0` byte offsets recorded
    /// in `flush_bindings(l, true)` so `PS_T1MaterialDepth` reuses Pass 1B's exact live tables.
    last_comp_cb0_words: [u32; 2],
    last_comp_cb0_valid: bool,
    /// Native PC Root SRV `t244, space1` (`SLOT_EI_ARGS`) base VA of the active 32B indirect-arg slot.
    ei_arg_slot_va: u64,
    /// Per-CL last-seen `ExecuteIndirect` command signature & argument buffer cache
    /// (`~98.3%` same-sig, `~96.1%` same-argbuf hit; skips `CMD_SIG_SLOTS` Acquire scan
    /// and `TLS_IND_BUF_CACHE` RefCell borrow + 8-entry scan across `5.8k–7.5k` calls/frame).
    last_ei_sig: usize,
    last_ei_is_compute: bool,
    last_ei_stride: u32,
    last_ei_argbuf: usize,
    last_ei_argbuf_cap: u64,
    last_ei_argbuf_va: u64,
    last_ei_argbuf_gen: u64,
    gpu_ts_span: Option<crate::profile::GpuTsSpan>,
    prof_pass: crate::profile::ClPassState,
    /// DIAG-ONLY (`GTA6_DIAG_AR=1`, default OFF): AR tail timestamp group still to be written
    /// at the next `flush_bindings` / `Close()`. `None` in every normal run.
    diag_ar_tail: Option<u32>,
    /// DIAG-ONLY (`GTA6_DIAG_RG_TRACE=1`, default OFF): per-CL RenderGraph barrier trace.
    rg_trace_evs: Vec<String>,
    /// DIAG-ONLY (`GTA6_DIAG_HANG=1`, default OFF): GPU WriteBufferImmediate breadcrumb segment ID.
    diag_seg_id: u32,
    /// DIAG-ONLY (`GTA6_DIAG_DEPTH_BOUNDS=1`, default OFF): last `gfx_ctx`, pass target metadata,
    /// and per-CL counts of 3D draws using a `DepthBoundsTestEnable == TRUE` PSO.
    diag_gfx_ctx: usize,
    diag_rtv_cnt: u8,
    diag_has_dsv: bool,
    diag_rt_epoch: u32,
    diag_db_draws: u32,
    diag_db_nondefault_draws: u32,
    /// DIAG-ONLY (`GTA6_DIAG_TIMING_DISPATCH=1` / `GTA6_DIAG_HAIR_TICK=1`, default OFF):
    /// read-only binding state of compute descriptor group `word == 0` slot 22 (SMH collider SRV).
    diag_comp_slot22_state: u8,
    /// Reusable per-CL scratch buffers for zero-alloc within-call Enhanced Barrier deduplication.
    bar_scratch_glob: Vec<D3D12_GLOBAL_BARRIER>,
    bar_scratch_tex: Vec<D3D12_TEXTURE_BARRIER>,
    bar_scratch_buf: Vec<D3D12_BUFFER_BARRIER>,
    /// Per-CL batched draw/dispatch/barrier counters flushed once in `gta6_native_cl_close`
    /// (eliminates ~16k/frame cross-core atomic `fetch_add` cache-line bounces across 5 render workers).
    cl_draws: u32,
    cl_dispatches: u32,
    cl_rt_dispatches: u32,
    cl_mesh_dispatches: u32,
    cl_enh_barriers: u32,
    /// Per-CL `PROF=1` descriptor snapshot stat accumulator (flushed once per `gta6_native_cl_close`).
    desc_prof: crate::desc_pool::ClDescProfStats,
}

impl Default for DrawState {
    fn default() -> Self {
        Self {
            allocator: None,
            allocator_fvs: None,
            gfx_srv_slots: [0xFF; crate::g6pr::G6PR_MAX_ROOT_SRVS],
            comp_srv_slots: [0xFF; crate::g6pr::G6PR_MAX_ROOT_SRVS],
            gfx_prog_hash: 0,
            comp_prog_hash: 0,
            comp_ctx_raw: 0,
            comp_is_gbuf_fixup: false,
            comp_table_counts: [0; 4],
            gfx_table_counts: [0; 4],
            diag_gfx_cap: None,
            gfx: RootState::default(),
            comp: RootState::default(),
            dirty_gfx_root: false,
            dirty_comp_root: false,
            gfx_bound_rs: 0,
            comp_bound_rs: 0,
            gfx_bound_valid: false,
            comp_bound_valid: false,
            gfx_bound_words: [0; pipeline::PC_ROOT_WORDS],
            comp_bound_words: [0; pipeline::PC_ROOT_WORDS],
            gfx_bound_srv_va: [0; crate::g6pr::G6PR_MAX_ROOT_SRVS],
            comp_bound_srv_va: [0; crate::g6pr::G6PR_MAX_ROOT_SRVS],
            last_comp_cb0_words: [0; 2],
            last_comp_cb0_valid: false,
            ei_arg_slot_va: 0,
            last_ei_sig: 0,
            last_ei_is_compute: false,
            last_ei_stride: 0,
            last_ei_argbuf: 0,
            last_ei_argbuf_cap: 0,
            last_ei_argbuf_va: 0,
            last_ei_argbuf_gen: 0,
            gpu_ts_span: None,
            prof_pass: crate::profile::ClPassState::default(),
            diag_ar_tail: None,
            rg_trace_evs: Vec::new(),
            diag_seg_id: 0,
            diag_gfx_ctx: 0,
            diag_rtv_cnt: 0,
            diag_has_dsv: false,
            diag_rt_epoch: 0,
            diag_db_draws: 0,
            diag_db_nondefault_draws: 0,
            diag_comp_slot22_state: 0,
            bar_scratch_glob: Vec::new(),
            bar_scratch_tex: Vec::new(),
            bar_scratch_buf: Vec::new(),
            cl_draws: 0,
            cl_dispatches: 0,
            cl_rt_dispatches: 0,
            cl_mesh_dispatches: 0,
            cl_enh_barriers: 0,
            desc_prof: crate::desc_pool::ClDescProfStats::default(),
        }
    }
}

impl DrawState {
    #[inline]
    fn flush_counters(&mut self) {
        if self.cl_draws != 0 {
            TOTAL_DRAWS.fetch_add(u64::from(self.cl_draws), Ordering::Relaxed);
            self.cl_draws = 0;
        }
        if self.cl_dispatches != 0 {
            TOTAL_DISPATCHES.fetch_add(u64::from(self.cl_dispatches), Ordering::Relaxed);
            self.cl_dispatches = 0;
        }
        if self.cl_rt_dispatches != 0 {
            TOTAL_RT_DISPATCHES.fetch_add(u64::from(self.cl_rt_dispatches), Ordering::Relaxed);
            self.cl_rt_dispatches = 0;
        }
        if self.cl_mesh_dispatches != 0 {
            TOTAL_MESH_DISPATCHES.fetch_add(u64::from(self.cl_mesh_dispatches), Ordering::Relaxed);
            self.cl_mesh_dispatches = 0;
        }
        if self.cl_enh_barriers != 0 {
            TOTAL_ENH_BARRIERS.fetch_add(u64::from(self.cl_enh_barriers), Ordering::Relaxed);
            self.cl_enh_barriers = 0;
        }
    }

    #[inline]
    fn reset_fast(&mut self) {
        self.flush_counters();
        self.allocator = None;
        self.gfx_srv_slots = [0xFF; crate::g6pr::G6PR_MAX_ROOT_SRVS];
        self.comp_srv_slots = [0xFF; crate::g6pr::G6PR_MAX_ROOT_SRVS];
        self.gfx_prog_hash = 0;
        self.comp_prog_hash = 0;
        self.comp_ctx_raw = 0;
        self.comp_is_gbuf_fixup = false;
        self.comp_table_counts = [0; 4];
        self.gfx_table_counts = [0; 4];
        self.diag_gfx_cap = None;
        self.gfx = RootState::default();
        self.comp = RootState::default();
        self.dirty_gfx_root = false;
        self.dirty_comp_root = false;
        self.gfx_bound_rs = 0;
        self.comp_bound_rs = 0;
        self.gfx_bound_valid = false;
        self.comp_bound_valid = false;
        self.gfx_bound_srv_va = [0; crate::g6pr::G6PR_MAX_ROOT_SRVS];
        self.comp_bound_srv_va = [0; crate::g6pr::G6PR_MAX_ROOT_SRVS];
        self.last_comp_cb0_words = [0; 2];
        self.last_comp_cb0_valid = false;
        self.ei_arg_slot_va = 0;
        self.last_ei_sig = 0;
        self.last_ei_is_compute = false;
        self.last_ei_stride = 0;
        self.last_ei_argbuf = 0;
        self.last_ei_argbuf_cap = 0;
        self.last_ei_argbuf_va = 0;
        self.last_ei_argbuf_gen = 0;
        self.gpu_ts_span = None;
        self.prof_pass.reset_fast();
        self.diag_ar_tail = None;
        if !self.rg_trace_evs.is_empty() {
            self.rg_trace_evs.clear();
        }
        self.diag_seg_id = 0;
        self.diag_comp_slot22_state = 0;
        self.diag_gfx_ctx = 0;
        self.diag_rtv_cnt = 0;
        self.diag_has_dsv = false;
        self.diag_rt_epoch = 0;
        self.diag_db_draws = 0;
        self.diag_db_nondefault_draws = 0;
        self.desc_prof.clear();
    }
}

struct ActiveCl {
    list: Option<ID3D12GraphicsCommandList>,
    list_base: Option<ID3D12CommandList>,
    list4: Option<ID3D12GraphicsCommandList4>,
    list6: Option<ID3D12GraphicsCommandList6>,
    list7: Option<ID3D12GraphicsCommandList7>,
}

/// Pure native PC command-list state (zero COM wrapper, zero Xbox PM4 ring padding!).
/// RAGE holds the real PC `ID3D12GraphicsCommandList*` directly; this side-state is looked up
/// in O(1) lock-free via `CL_SLOTS`.
pub struct NativeClState {
    pub kind: u32,
    internal_refs: u32,
    active: UnsafeCell<ActiveCl>,
    pub last_submit_fvs: [AtomicU64; safety::MAX_WATCHED_QUEUES],
    pub needed_tex_seq: AtomicU64,
    audit_last_ts_q0: AtomicU32,
    audit_barriers: AtomicU32,
    audit_ops: AtomicU32,
    audit_had_op_since_bar: AtomicBool,
    state: UnsafeCell<DrawState>,
}
unsafe impl Sync for NativeClState {}

impl NativeClState {
    #[inline]
    unsafe fn cl(&self) -> Option<&ID3D12GraphicsCommandList> {
        unsafe { (*self.active.get()).list.as_ref() }
    }

    #[inline]
    unsafe fn cl_base(&self) -> Option<&ID3D12CommandList> {
        unsafe { (*self.active.get()).list_base.as_ref() }
    }

    #[inline]
    unsafe fn cl4(&self) -> Option<&ID3D12GraphicsCommandList4> {
        unsafe { (*self.active.get()).list4.as_ref() }
    }

    #[inline]
    unsafe fn cl6(&self) -> Option<&ID3D12GraphicsCommandList6> {
        unsafe { (*self.active.get()).list6.as_ref() }
    }

    #[inline]
    unsafe fn cl7(&self) -> Option<&ID3D12GraphicsCommandList7> {
        unsafe { (*self.active.get()).list7.as_ref() }
    }
}

const MAX_CL_SLOTS: usize = 4096;
const CL_TOMBSTONE: usize = 1;

struct ClSlot {
    raw_cl: AtomicUsize,
    state: AtomicPtr<NativeClState>,
}

static CL_SLOTS: [ClSlot; MAX_CL_SLOTS] = [const {
    ClSlot {
        raw_cl: AtomicUsize::new(0),
        state: AtomicPtr::new(std::ptr::null_mut()),
    }
}; MAX_CL_SLOTS];

static CL_REG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

static CL_REG_GEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static TLS_CL_CACHE: Cell<(u64, usize, *const NativeClState)> =
        const { Cell::new((0, 0, std::ptr::null())) };
}

#[inline]
fn cl_hash(raw: usize) -> usize {
    ((raw >> 6) ^ (raw >> 14)) & (MAX_CL_SLOTS - 1)
}

#[inline]
fn lookup_cl(p: *const c_void) -> Option<&'static NativeClState> {
    let raw = p as usize;
    if raw <= CL_TOMBSTONE {
        return None;
    }
    let cur_gen = CL_REG_GEN.load(Ordering::Acquire);
    let (g, cached_raw, cached_ptr) = TLS_CL_CACHE.with(Cell::get);
    if g == cur_gen && cached_raw == raw && !cached_ptr.is_null() {
        return Some(unsafe { &*cached_ptr });
    }
    let mut idx = cl_hash(raw);
    for _ in 0..MAX_CL_SLOTS {
        let k = CL_SLOTS[idx].raw_cl.load(Ordering::Acquire);
        if k == raw {
            let sp = CL_SLOTS[idx].state.load(Ordering::Acquire);
            if !sp.is_null() {
                TLS_CL_CACHE.with(|c| c.set((cur_gen, raw, sp)));
                return Some(unsafe { &*sp });
            }
            return None;
        }
        if k == 0 {
            return None;
        }
        idx = (idx + 1) & (MAX_CL_SLOTS - 1);
    }
    None
}

fn register_cl(raw: usize, obj: Box<NativeClState>) {
    let _g = CL_REG_LOCK.get_or_init(|| Mutex::new(())).lock();
    let ptr = Box::into_raw(obj);
    let mut idx = cl_hash(raw);
    let mut first_tomb: Option<usize> = None;
    for _ in 0..MAX_CL_SLOTS {
        let k = CL_SLOTS[idx].raw_cl.load(Ordering::Relaxed);
        if k == raw {
            let old = CL_SLOTS[idx].state.swap(ptr, Ordering::Release);
            CL_REG_GEN.fetch_add(1, Ordering::AcqRel);
            if !old.is_null() {
                drop(unsafe { Box::from_raw(old) });
            }
            return;
        }
        if k == CL_TOMBSTONE && first_tomb.is_none() {
            first_tomb = Some(idx);
        }
        if k == 0 {
            let dst = first_tomb.unwrap_or(idx);
            CL_SLOTS[dst].state.store(ptr, Ordering::Release);
            CL_SLOTS[dst].raw_cl.store(raw, Ordering::Release);
            return;
        }
        idx = (idx + 1) & (MAX_CL_SLOTS - 1);
    }
    if let Some(dst) = first_tomb {
        CL_SLOTS[dst].state.store(ptr, Ordering::Release);
        CL_SLOTS[dst].raw_cl.store(raw, Ordering::Release);
        return;
    }
    safety::log_line(&format!(
        "WARN: CL_SLOTS full ({MAX_CL_SLOTS}); dropping NativeClState"
    ));
    drop(unsafe { Box::from_raw(ptr) });
}

pub fn maybe_unregister_last_cl_ref(raw: usize, left_refs: u32) {
    if raw <= CL_TOMBSTONE {
        return;
    }
    let Some(st) = lookup_cl(raw as *const c_void) else {
        return;
    };
    if left_refs > st.internal_refs {
        return;
    }
    let _g = CL_REG_LOCK.get_or_init(|| Mutex::new(())).lock();
    let mut idx = cl_hash(raw);
    for _ in 0..MAX_CL_SLOTS {
        let k = CL_SLOTS[idx].raw_cl.load(Ordering::Relaxed);
        if k == raw {
            let old = CL_SLOTS[idx]
                .state
                .swap(std::ptr::null_mut(), Ordering::AcqRel);
            CL_SLOTS[idx].raw_cl.store(CL_TOMBSTONE, Ordering::Release);
            CL_REG_GEN.fetch_add(1, Ordering::AcqRel);
            if !old.is_null() {
                drop(unsafe { Box::from_raw(old) });
            }
            return;
        }
        if k == 0 {
            return;
        }
        idx = (idx + 1) & (MAX_CL_SLOTS - 1);
    }
}

pub fn create_list(kind: u32, allocator: *mut c_void, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let Some(g) = device::gpu() else {
        unsafe { *out = std::ptr::null_mut() };
        return E_INVALIDARG;
    };
    let na_opt = borrow_native_alloc(allocator);
    let cl = if let Some(ref na) = na_opt {
        match unsafe {
            g.device
                .CreateCommandList::<_, _, ID3D12GraphicsCommandList>(
                    0,
                    to_native_list_type(kind),
                    na,
                    None,
                )
        } {
            Ok(cl) => cl,
            Err(e) => {
                safety::log_line(&format!(
                    "WARN: CreateCommandList(kind={kind}, alloc={allocator:p}) failed hr={:#x}",
                    e.code().0 as u32
                ));
                unsafe { *out = std::ptr::null_mut() };
                return e.code().0;
            }
        }
    } else {
        let dev4 = match g.device.cast::<ID3D12Device4>() {
            Ok(d4) => d4,
            Err(e) => {
                safety::log_line(&format!(
                    "WARN: create_list(kind={kind}, alloc=NULL): no ID3D12Device4 hr={:#x}",
                    e.code().0 as u32
                ));
                unsafe { *out = std::ptr::null_mut() };
                return e.code().0;
            }
        };
        match unsafe {
            dev4.CreateCommandList1::<ID3D12GraphicsCommandList>(
                0,
                to_native_list_type(kind),
                D3D12_COMMAND_LIST_FLAG_NONE,
            )
        } {
            Ok(cl) => cl,
            Err(e) => {
                safety::log_line(&format!(
                    "WARN: CreateCommandList1(kind={kind}, alloc=NULL) failed hr={:#x}",
                    e.code().0 as u32
                ));
                unsafe { *out = std::ptr::null_mut() };
                return e.code().0;
            }
        }
    };
    if safety::debug_layer_enabled() || safety::dred_enabled() || crate::diag_hang::enabled() {
        static CL_SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = CL_SEQ.fetch_add(1, Ordering::Relaxed);
        let tag = match kind {
            0 => "CL_DIRECT",
            2 => "CL_COMPUTE",
            3 => "CL_COPY",
            _ => "CL_OTHER",
        };
        let name_w: Vec<u16> = format!("{tag}_{seq}\0").encode_utf16().collect();
        let _ = unsafe { cl.SetName(windows_core::PCWSTR(name_w.as_ptr())) };
    }
    let list_base = cl.cast::<ID3D12CommandList>().ok();
    let list4 = cl.cast::<ID3D12GraphicsCommandList4>().ok();
    let list6 = cl.cast::<ID3D12GraphicsCommandList6>().ok();
    let list7 = cl.cast::<ID3D12GraphicsCommandList7>().ok();
    let internal_refs = 1
        + u32::from(list_base.is_some())
        + u32::from(list4.is_some())
        + u32::from(list6.is_some())
        + u32::from(list7.is_some());
    let out_raw = cl.clone().into_raw();
    let initial_seg_id = if na_opt.is_some() && crate::diag_hang::enabled() {
        crate::diag_hang::begin_seg(list4.as_ref(), kind, out_raw as usize, 0)
    } else {
        0
    };
    let obj = Box::new(NativeClState {
        kind,
        internal_refs,
        active: UnsafeCell::new(ActiveCl {
            list: Some(cl),
            list_base,
            list4,
            list6,
            list7,
        }),
        last_submit_fvs: std::array::from_fn(|_| AtomicU64::new(0)),
        needed_tex_seq: AtomicU64::new(0),
        audit_last_ts_q0: AtomicU32::new(u32::MAX),
        audit_barriers: AtomicU32::new(0),
        audit_ops: AtomicU32::new(0),
        audit_had_op_since_bar: AtomicBool::new(true),
        state: UnsafeCell::new(DrawState {
            allocator: na_opt,
            allocator_fvs: lookup_alloc_fvs(allocator),
            diag_seg_id: initial_seg_id,
            ..DrawState::default()
        }),
    });
    register_cl(out_raw as usize, obj);
    unsafe { *out = out_raw };
    S_OK
}

// =============================================================================
// Direct Native Batch Command-List Execution (Zero Runtime CL Splitting)
// =============================================================================

/// Executes a batch of real PC `ID3D12GraphicsCommandList*` directly on a native
/// `ID3D12CommandQueue*` (caller holds queue lock). Cross-queue `Signal` / `Wait` fences
/// are emitted as native RAGE submission-ring nodes (`type=4/5`, `0x02482217`) rather than
/// runtime command-list splitting.
pub fn execute_batch_on_queue(
    queue_raw: *mut c_void,
    lists: *const *mut c_void,
    count: u32,
    audit_batch: (u32, u8, u8),
) -> (bool, u64) {
    if queue_raw.is_null() || lists.is_null() || count == 0 || safety::is_submission_frozen() {
        return (false, 0);
    }
    let Some(nq) = (unsafe { <ID3D12CommandQueue as Interface>::from_raw_borrowed(&queue_raw) })
    else {
        return (false, 0);
    };
    let slice = unsafe { std::slice::from_raw_parts(lists, count as usize) };
    let mut stack_batch: [Option<ID3D12CommandList>; 64] = [const { None }; 64];
    let mut stack_len = 0usize;
    let mut heap_batch: Vec<Option<ID3D12CommandList>> = if slice.len() > 64 {
        Vec::with_capacity(slice.len())
    } else {
        Vec::new()
    };
    let use_heap = slice.len() > 64;
    let trace_on = crate::rg_pool::rg_trace_active();
    let diag_hang_on = crate::diag_hang::enabled();
    let sync_ring_on = crate::sync_ring::enabled();
    let gpu_audit_on = crate::diag_gpu_audit::enabled();
    let diag_db_on = safety::diag_depth_bounds_enabled();
    let batch_cl_cnt = slice.len().min(u16::MAX as usize) as u16;
    let mut last_sh64: u64 = 0;
    let mut diag_db_sub_cls: Vec<(usize, u32, u32, u32)> = Vec::new();
    for (idx_in_batch, &p) in slice.iter().enumerate() {
        let Some(l) = lookup_cl(p) else {
            continue;
        };
        if diag_db_on {
            let st = unsafe { &mut *l.state.get() };
            if st.diag_db_draws > 0 {
                let d_tot = std::mem::replace(&mut st.diag_db_draws, 0);
                let d_nd = std::mem::replace(&mut st.diag_db_nondefault_draws, 0);
                diag_db_sub_cls.push((p as usize, l.kind, d_tot, d_nd));
            }
        }
        if gpu_audit_on {
            let q0 = l.audit_last_ts_q0.load(Ordering::Relaxed);
            if q0 != u32::MAX {
                crate::diag_gpu_audit::tag_cl_submit(
                    q0,
                    audit_batch.0,
                    audit_batch.1,
                    audit_batch.2,
                    idx_in_batch.min(u16::MAX as usize) as u16,
                    batch_cl_cnt,
                    l.audit_barriers.load(Ordering::Relaxed).min(u16::MAX as u32) as u16,
                    l.audit_ops.load(Ordering::Relaxed).min(u16::MAX as u32) as u16,
                );
            }
        }
        if sync_ring_on {
            let st = unsafe { &*l.state.get() };
            last_sh64 = if st.comp_prog_hash != 0 { st.comp_prog_hash } else { st.gfx_prog_hash };
        }
        if diag_hang_on {
            let st = unsafe { &mut *l.state.get() };
            let seg_id = std::mem::replace(&mut st.diag_seg_id, 0);
            crate::diag_hang::note_seg_submitted(seg_id, 0, 0);
        }
        if trace_on {
            let st = unsafe { &mut *l.state.get() };
            let evs = std::mem::take(&mut st.rg_trace_evs);
            crate::rg_pool::rg_trace_push(format!("EXEC_CL\tq={}\tcl={:#x}", l.kind, p as usize));
            crate::rg_pool::rg_trace_push_many(&evs);
        }
        let base_opt = if let Some(b) = unsafe { l.cl_base() } {
            Some(b.clone())
        } else if let Some(cl) = unsafe { l.cl() } {
            cl.cast::<ID3D12CommandList>().ok()
        } else {
            None
        };
        if let Some(base) = base_opt {
            if use_heap {
                heap_batch.push(Some(base));
            } else {
                stack_batch[stack_len] = Some(base);
                stack_len += 1;
            }
        }
    }
    let slice_ref: &[Option<ID3D12CommandList>] = if use_heap {
        &heap_batch
    } else {
        &stack_batch[..stack_len]
    };
    if !slice_ref.is_empty() {
        unsafe { nq.ExecuteCommandLists(slice_ref) };
        if diag_db_on && !diag_db_sub_cls.is_empty() {
            for (cl_raw, q_kind, d_tot, d_nd) in diag_db_sub_cls {
                crate::pipeline::diag_on_db_cl_submitted(cl_raw, q_kind, d_tot, d_nd);
            }
        }
        (true, last_sh64)
    } else {
        (false, 0)
    }
}

pub fn mark_list_submitted(cl_ptr: *const c_void, wd_slot: u32, fence_val: u64) {
    let idx = wd_slot as usize;
    if fence_val == 0 || idx >= safety::MAX_WATCHED_QUEUES {
        return;
    }
    let Some(l) = lookup_cl(cl_ptr) else {
        return;
    };
    l.last_submit_fvs[idx].fetch_max(fence_val, Ordering::Release);
    let st = unsafe { &mut *l.state.get() };
    if let Some(ref entry) = st.allocator_fvs {
        entry.fvs[idx].fetch_max(fence_val, Ordering::Release);
    }
}

// =============================================================================
// Core Binding Flush (Direct Native Pipeline, Descriptors & BIG0/Buffer VAs)
// =============================================================================

pub fn diag_cl_seg_info(raw_cl: *const c_void) -> (u32, u32) {
    let Some(l) = lookup_cl(raw_cl) else {
        return (0, 0);
    };
    (l.kind, unsafe { (*l.state.get()).diag_seg_id })
}

pub fn with_cl4<R>(
    raw_cl: *const c_void,
    f: impl FnOnce(&ID3D12GraphicsCommandList, &ID3D12GraphicsCommandList4) -> R,
) -> Option<R> {
    let l = lookup_cl(raw_cl)?;
    let cl = unsafe { l.cl() }?;
    let cl4 = unsafe { l.cl4() }?;
    if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_before_rtas(cl, &mut st.prof_pass);
    }
    if crate::diag_hang::enabled() {
        let seg_id = unsafe { (*l.state.get()).diag_seg_id };
        crate::diag_hang::mark_stage(Some(cl4), l.kind, seg_id, 0x3000, 0, 0);
    }
    if crate::diag_gpu_audit::enabled() {
        l.audit_had_op_since_bar.store(true, Ordering::Relaxed);
        l.audit_ops.fetch_add(1, Ordering::Relaxed);
    }
    let out = f(cl, cl4);
    unsafe {
        let st = &mut *l.state.get();
        st.dirty_comp_root = true;
        st.comp_bound_valid = false;
        st.comp_bound_rs = 0;
    }
    Some(out)
}

#[inline]
fn prog_hash_key16(hash: u64) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[0..8].copy_from_slice(&hash.to_le_bytes());
    k
}

#[inline]
fn no_root_dedup_enabled() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| {
        std::env::var("GTA6_NO_ROOT_DEDUP")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    })
}

fn flush_bindings(l: &NativeClState, is_compute: bool) {
    let cl = unsafe { l.cl() }.unwrap_or_else(|| panic!("bind: inactive CL {l:p} compute={is_compute}"));
    let st = unsafe { &mut *l.state.get() };
    // DIAG-ONLY (default OFF): close the AR tail at the first command emitted after it, i.e. right
    // before the next draw/dispatch. One `enabled()` load decides everything else.
    if crate::diag_ar::enabled() {
        if let Some(g) = st.diag_ar_tail.take() {
            crate::diag_ar::end_tail(cl, g);
        }
    }

    unsafe {
        let need_root = if is_compute {
            st.dirty_comp_root
        } else {
            st.dirty_gfx_root
        };
        if need_root {
            if is_compute {
                st.comp.words[32] = crate::pc_settings::shader_aa_flags();
            }
            let force_full = no_root_dedup_enabled();
            let ei_va = st.ei_arg_slot_va;
            let (srv_slots, rs, bound_valid, bound_words, bound_srv_va) = if is_compute {
                (
                    &st.comp_srv_slots,
                    &st.comp,
                    &mut st.comp_bound_valid,
                    &mut st.comp_bound_words,
                    &mut st.comp_bound_srv_va,
                )
            } else {
                (
                    &st.gfx_srv_slots,
                    &st.gfx,
                    &mut st.gfx_bound_valid,
                    &mut st.gfx_bound_words,
                    &mut st.gfx_bound_srv_va,
                )
            };
            let full_upload = force_full || !*bound_valid;
            if full_upload {
                let n = pipeline::PC_ROOT_WORDS as u32;
                if is_compute {
                    cl.SetComputeRoot32BitConstants(0, n, rs.words.as_ptr().cast(), 0);
                } else {
                    cl.SetGraphicsRoot32BitConstants(0, n, rs.words.as_ptr().cast(), 0);
                }
                *bound_words = rs.words;
            } else {
                let mut first = pipeline::PC_ROOT_WORDS;
                let mut last = 0usize;
                for k in 0..pipeline::PC_ROOT_WORDS {
                    if rs.words[k] != bound_words[k] {
                        if first == pipeline::PC_ROOT_WORDS {
                            first = k;
                        }
                        last = k;
                    }
                }
                if first <= last {
                    let cnt = (last - first + 1) as u32;
                    if is_compute {
                        cl.SetComputeRoot32BitConstants(
                            0,
                            cnt,
                            rs.words.as_ptr().add(first).cast(),
                            first as u32,
                        );
                    } else {
                        cl.SetGraphicsRoot32BitConstants(
                            0,
                            cnt,
                            rs.words.as_ptr().add(first).cast(),
                            first as u32,
                        );
                    }
                    bound_words[first..=last].copy_from_slice(&rs.words[first..=last]);
                }
            }
            for (i, &slot) in srv_slots.iter().enumerate() {
                if slot == 0xFF {
                    break;
                }
                let va = match slot {
                    244 => ei_va,
                    243 => crate::dxr::blas_geom_meta_gpu_va(),
                    208..=223 => crate::dxr::tlas_inst_meta_gpu_va(rs.tlas[usize::from(slot - 208)]),
                    224..=239 => {
                        let va = rs.tlas[usize::from(slot - 224)];
                        crate::profile::note_tlas_root(va);
                        if va == 0 { crate::dxr::empty_tlas_va() } else { va }
                    }
                    s => rs.views[usize::from(s)],
                };
                if va == 0 {
                    continue;
                }
                if !full_upload && bound_srv_va[i] == va {
                    continue;
                }
                let param_index = 1 + i as u32;
                if is_compute {
                    cl.SetComputeRootShaderResourceView(param_index, va);
                } else {
                    cl.SetGraphicsRootShaderResourceView(param_index, va);
                }
                bound_srv_va[i] = va;
            }
            *bound_valid = !force_full;

            if is_compute {
                st.dirty_comp_root = false;
            } else {
                st.dirty_gfx_root = false;
            }
        }
        if is_compute {
            let pair = [st.comp.words[0], st.comp.words[1]];
            st.last_comp_cb0_words = pair;
            st.last_comp_cb0_valid = true;
            TLS_LAST_COMP_CB0.with(|c| c.set((true, pair)));
        }
    }
}

// =============================================================================
// Barriers (Direct Native PC `ID3D12GraphicsCommandList7::Barrier` + Within-Call Dedup)
// =============================================================================

#[inline]
fn is_readonly_barrier_access(acc: D3D12_BARRIER_ACCESS) -> bool {
    const WRITE_MASK: i32 = D3D12_BARRIER_ACCESS_RENDER_TARGET.0
        | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0
        | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0
        | D3D12_BARRIER_ACCESS_STREAM_OUTPUT.0
        | D3D12_BARRIER_ACCESS_COPY_DEST.0
        | D3D12_BARRIER_ACCESS_RESOLVE_DEST.0
        | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE.0
        | D3D12_BARRIER_ACCESS_VIDEO_DECODE_WRITE.0
        | D3D12_BARRIER_ACCESS_VIDEO_PROCESS_WRITE.0
        | D3D12_BARRIER_ACCESS_VIDEO_ENCODE_WRITE.0;
    acc != D3D12_BARRIER_ACCESS_COMMON
        && acc != D3D12_BARRIER_ACCESS_NO_ACCESS
        && (acc.0 & WRITE_MASK) == 0
}

#[inline]
fn merge_barrier_sync(a: D3D12_BARRIER_SYNC, b: D3D12_BARRIER_SYNC) -> D3D12_BARRIER_SYNC {
    if a == D3D12_BARRIER_SYNC_ALL || b == D3D12_BARRIER_SYNC_ALL {
        return D3D12_BARRIER_SYNC_ALL;
    }
    let mut m = a.0 | b.0;
    if (m & D3D12_BARRIER_SYNC_ALL_SHADING.0) != 0 {
        const SUBSUMED_BY_ALL_SHADING: i32 = D3D12_BARRIER_SYNC_VERTEX_SHADING.0
            | D3D12_BARRIER_SYNC_PIXEL_SHADING.0
            | D3D12_BARRIER_SYNC_COMPUTE_SHADING.0
            | D3D12_BARRIER_SYNC_RAYTRACING.0;
        m &= !SUBSUMED_BY_ALL_SHADING;
    }
    D3D12_BARRIER_SYNC(m)
}

#[inline]
fn is_noop_global_barrier(b: &D3D12_GLOBAL_BARRIER) -> bool {
    (b.SyncBefore == D3D12_BARRIER_SYNC_NONE && b.SyncAfter == D3D12_BARRIER_SYNC_NONE)
        || (b.SyncBefore != D3D12_BARRIER_SYNC_NONE
            && b.SyncAfter != D3D12_BARRIER_SYNC_NONE
            && b.AccessBefore == b.AccessAfter
            && is_readonly_barrier_access(b.AccessBefore))
}

#[inline]
fn is_noop_buf_barrier(b: &D3D12_BUFFER_BARRIER) -> bool {
    (b.SyncBefore == D3D12_BARRIER_SYNC_NONE && b.SyncAfter == D3D12_BARRIER_SYNC_NONE)
        || (b.SyncBefore != D3D12_BARRIER_SYNC_NONE
            && b.SyncAfter != D3D12_BARRIER_SYNC_NONE
            && b.AccessBefore == b.AccessAfter
            && is_readonly_barrier_access(b.AccessBefore))
}

#[inline]
fn is_noop_tex_barrier(b: &D3D12_TEXTURE_BARRIER) -> bool {
    (b.SyncBefore == D3D12_BARRIER_SYNC_NONE && b.SyncAfter == D3D12_BARRIER_SYNC_NONE)
        || (b.SyncBefore != D3D12_BARRIER_SYNC_NONE
            && b.SyncAfter != D3D12_BARRIER_SYNC_NONE
            && b.LayoutBefore == b.LayoutAfter
            && b.AccessBefore == b.AccessAfter
            && is_readonly_barrier_access(b.AccessBefore)
            && b.Flags == D3D12_TEXTURE_BARRIER_FLAG_NONE)
}

#[inline]
fn buf_res_raw(b: &D3D12_BUFFER_BARRIER) -> usize {
    unsafe { std::mem::transmute_copy::<_, usize>(&b.pResource) }
}

#[inline]
fn tex_res_raw(b: &D3D12_TEXTURE_BARRIER) -> usize {
    unsafe { std::mem::transmute_copy::<_, usize>(&b.pResource) }
}

#[inline]
fn try_merge_buf_barrier(dst: &mut D3D12_BUFFER_BARRIER, src: &D3D12_BUFFER_BARRIER) -> bool {
    if buf_res_raw(dst) != buf_res_raw(src) || dst.Offset != src.Offset || dst.Size != src.Size {
        return false;
    }
    if dst.SyncBefore == src.SyncBefore
        && dst.SyncAfter == src.SyncAfter
        && dst.AccessBefore == src.AccessBefore
        && dst.AccessAfter == src.AccessAfter
    {
        return true;
    }
    if dst.SyncBefore == D3D12_BARRIER_SYNC_NONE
        || src.SyncBefore == D3D12_BARRIER_SYNC_NONE
        || dst.SyncAfter == D3D12_BARRIER_SYNC_NONE
        || src.SyncAfter == D3D12_BARRIER_SYNC_NONE
        || dst.AccessBefore == D3D12_BARRIER_ACCESS_COMMON
        || src.AccessBefore == D3D12_BARRIER_ACCESS_COMMON
        || dst.AccessBefore == D3D12_BARRIER_ACCESS_NO_ACCESS
        || src.AccessBefore == D3D12_BARRIER_ACCESS_NO_ACCESS
        || dst.AccessAfter == D3D12_BARRIER_ACCESS_COMMON
        || src.AccessAfter == D3D12_BARRIER_ACCESS_COMMON
        || dst.AccessAfter == D3D12_BARRIER_ACCESS_NO_ACCESS
        || src.AccessAfter == D3D12_BARRIER_ACCESS_NO_ACCESS
    {
        return false;
    }
    let before_compat = dst.AccessBefore == src.AccessBefore
        || (is_readonly_barrier_access(dst.AccessBefore)
            && is_readonly_barrier_access(src.AccessBefore));
    let after_compat = dst.AccessAfter == src.AccessAfter
        || (is_readonly_barrier_access(dst.AccessAfter)
            && is_readonly_barrier_access(src.AccessAfter));
    if !before_compat || !after_compat {
        return false;
    }
    dst.SyncBefore = merge_barrier_sync(dst.SyncBefore, src.SyncBefore);
    dst.SyncAfter = merge_barrier_sync(dst.SyncAfter, src.SyncAfter);
    dst.AccessBefore = D3D12_BARRIER_ACCESS(dst.AccessBefore.0 | src.AccessBefore.0);
    dst.AccessAfter = D3D12_BARRIER_ACCESS(dst.AccessAfter.0 | src.AccessAfter.0);
    true
}

/// Attempts to deduplicate or coalesce `src` into `dst` strictly within a single atomic
/// `ID3D12GraphicsCommandList7::Barrier` call.
/// Returns `None` if incompatible, `Some(false)` if `src` is an exact duplicate or subsumed,
/// or `Some(true)` if `dst`'s contiguous mip or array-slice subresource range expanded.
#[inline]
fn try_merge_tex_barrier(
    dst: &mut D3D12_TEXTURE_BARRIER,
    src: &D3D12_TEXTURE_BARRIER,
) -> Option<bool> {
    if tex_res_raw(dst) != tex_res_raw(src)
        || dst.SyncBefore != src.SyncBefore
        || dst.SyncAfter != src.SyncAfter
        || dst.AccessBefore != src.AccessBefore
        || dst.AccessAfter != src.AccessAfter
        || dst.LayoutBefore != src.LayoutBefore
        || dst.LayoutAfter != src.LayoutAfter
        || dst.Flags != src.Flags
    {
        return None;
    }
    let a = &mut dst.Subresources;
    let b = &src.Subresources;
    if a.IndexOrFirstMipLevel == b.IndexOrFirstMipLevel
        && a.NumMipLevels == b.NumMipLevels
        && a.FirstArraySlice == b.FirstArraySlice
        && a.NumArraySlices == b.NumArraySlices
        && a.FirstPlane == b.FirstPlane
        && a.NumPlanes == b.NumPlanes
    {
        return Some(false);
    }
    // Never coalesce single-subresource index / ALL_SUBRESOURCES (`NumMipLevels == 0`).
    if a.NumMipLevels == 0
        || b.NumMipLevels == 0
        || a.NumArraySlices == 0
        || b.NumArraySlices == 0
        || a.NumPlanes == 0
        || b.NumPlanes == 0
        || a.IndexOrFirstMipLevel == 0xFFFF_FFFF
        || b.IndexOrFirstMipLevel == 0xFFFF_FFFF
        || a.FirstPlane != b.FirstPlane
        || a.NumPlanes != b.NumPlanes
    {
        return None;
    }
    // 1. Identical array slice range -> coalesce contiguous or overlapping mip ranges.
    if a.FirstArraySlice == b.FirstArraySlice && a.NumArraySlices == b.NumArraySlices {
        let a0 = a.IndexOrFirstMipLevel;
        let a1 = a0.checked_add(a.NumMipLevels)?;
        let b0 = b.IndexOrFirstMipLevel;
        let b1 = b0.checked_add(b.NumMipLevels)?;
        if a0 <= b1 && b0 <= a1 {
            let lo = a0.min(b0);
            let hi = a1.max(b1);
            let expanded = lo != a0 || hi != a1;
            a.IndexOrFirstMipLevel = lo;
            a.NumMipLevels = hi - lo;
            return Some(expanded);
        }
        return None;
    }
    // 2. Identical mip range -> coalesce contiguous or overlapping array-slice ranges.
    if a.IndexOrFirstMipLevel == b.IndexOrFirstMipLevel && a.NumMipLevels == b.NumMipLevels {
        let a0 = a.FirstArraySlice;
        let a1 = a0.checked_add(a.NumArraySlices)?;
        let b0 = b.FirstArraySlice;
        let b1 = b0.checked_add(b.NumArraySlices)?;
        if a0 <= b1 && b0 <= a1 {
            let lo = a0.min(b0);
            let hi = a1.max(b1);
            let expanded = lo != a0 || hi != a1;
            a.FirstArraySlice = lo;
            a.NumArraySlices = hi - lo;
            return Some(expanded);
        }
    }
    None
}

/// Deduplicates and coalesces barriers strictly *within* a single atomic `cl7.Barrier()` call.
/// Never merges across separate `cl_flush_barriers_rage` calls (preserving RenderGraph alias
/// `A -> UNDEFINED` deactivation strictly before `UNDEFINED -> B (DISCARD)` activation).
fn dedup_barrier_groups_into(
    gs: &[D3D12_BARRIER_GROUP],
    out_glob: &mut Vec<D3D12_GLOBAL_BARRIER>,
    out_tex: &mut Vec<D3D12_TEXTURE_BARRIER>,
    out_buf: &mut Vec<D3D12_BUFFER_BARRIER>,
) {
    out_glob.clear();
    out_tex.clear();
    out_buf.clear();
    let mut last_tex_idx = 0usize;
    let mut last_buf_idx = 0usize;
    for g in gs {
        let cnt = g.NumBarriers as usize;
        if cnt == 0 {
            continue;
        }
        if g.Type == D3D12_BARRIER_TYPE_GLOBAL {
            let ptr = unsafe { g.Anonymous.pGlobalBarriers };
            if ptr.is_null() {
                continue;
            }
            let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
            for b in bs {
                if is_noop_global_barrier(b) {
                    continue;
                }
                if !out_glob.iter().any(|e| {
                    e.SyncBefore == b.SyncBefore
                        && e.SyncAfter == b.SyncAfter
                        && e.AccessBefore == b.AccessBefore
                        && e.AccessAfter == b.AccessAfter
                }) {
                    out_glob.push(*b);
                }
            }
        } else if g.Type == D3D12_BARRIER_TYPE_TEXTURE {
            let ptr = unsafe { g.Anonymous.pTextureBarriers };
            if ptr.is_null() {
                continue;
            }
            let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
            for b in bs {
                if is_noop_tex_barrier(b) {
                    continue;
                }
                let mut merged_idx: Option<usize> = None;
                let mut expanded = false;
                if let Some(prev) = out_tex.get_mut(last_tex_idx) {
                    if let Some(exp) = try_merge_tex_barrier(prev, b) {
                        merged_idx = Some(last_tex_idx);
                        expanded = exp;
                    }
                }
                if merged_idx.is_none() {
                    for (idx, existing) in out_tex.iter_mut().enumerate() {
                        if idx != last_tex_idx {
                            if let Some(exp) = try_merge_tex_barrier(existing, b) {
                                merged_idx = Some(idx);
                                expanded = exp;
                                break;
                            }
                        }
                    }
                }
                if let Some(mut mi) = merged_idx {
                    if expanded && out_tex.len() > 1 {
                        let res_key = tex_res_raw(&out_tex[mi]);
                        let mut j = 0usize;
                        while j < out_tex.len() {
                            if j != mi && tex_res_raw(&out_tex[j]) == res_key {
                                let cand = unsafe { std::ptr::read(&out_tex[j]) };
                                if let Some(more_exp) = try_merge_tex_barrier(&mut out_tex[mi], &cand)
                                {
                                    out_tex.swap_remove(j);
                                    if mi == out_tex.len() {
                                        mi = j;
                                    }
                                    if more_exp {
                                        j = 0;
                                    }
                                    continue;
                                }
                            }
                            j += 1;
                        }
                    }
                    last_tex_idx = mi;
                } else {
                    last_tex_idx = out_tex.len();
                    // Bitwise copy preserves ManuallyDrop<Option<ID3D12Resource>> without refcount traffic.
                    out_tex.push(unsafe { std::ptr::read(b) });
                }
            }
        } else if g.Type == D3D12_BARRIER_TYPE_BUFFER {
            let ptr = unsafe { g.Anonymous.pBufferBarriers };
            if ptr.is_null() {
                continue;
            }
            let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
            for b in bs {
                if is_noop_buf_barrier(b) {
                    continue;
                }
                let mut merged = false;
                if let Some(prev) = out_buf.get_mut(last_buf_idx) {
                    if try_merge_buf_barrier(prev, b) {
                        merged = true;
                    }
                }
                if !merged {
                    for (idx, existing) in out_buf.iter_mut().enumerate() {
                        if idx != last_buf_idx && try_merge_buf_barrier(existing, b) {
                            last_buf_idx = idx;
                            merged = true;
                            break;
                        }
                    }
                }
                if !merged {
                    last_buf_idx = out_buf.len();
                    out_buf.push(unsafe { std::ptr::read(b) });
                }
            }
        }
    }
}

fn single_group_is_noop(gs: &[D3D12_BARRIER_GROUP]) -> bool {
    for g in gs {
        if g.NumBarriers == 0 {
            continue;
        }
        if g.Type == D3D12_BARRIER_TYPE_GLOBAL {
            let ptr = unsafe { g.Anonymous.pGlobalBarriers };
            if !ptr.is_null() && is_noop_global_barrier(unsafe { &*ptr }) {
                return true;
            }
        } else if g.Type == D3D12_BARRIER_TYPE_TEXTURE {
            let ptr = unsafe { g.Anonymous.pTextureBarriers };
            if !ptr.is_null() && is_noop_tex_barrier(unsafe { &*ptr }) {
                return true;
            }
        } else if g.Type == D3D12_BARRIER_TYPE_BUFFER {
            let ptr = unsafe { g.Anonymous.pBufferBarriers };
            if !ptr.is_null() && is_noop_buf_barrier(unsafe { &*ptr }) {
                return true;
            }
        }
    }
    false
}

fn trace_rg_barriers(rg_trace_evs: &mut Vec<String>, gs: &[D3D12_BARRIER_GROUP]) {
    for g in gs {
        let cnt = g.NumBarriers as usize;
        if cnt == 0 {
            continue;
        }
        if g.Type == D3D12_BARRIER_TYPE_TEXTURE {
            let ptr = unsafe { g.Anonymous.pTextureBarriers };
            if !ptr.is_null() {
                let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
                for b in bs {
                    let raw = tex_res_raw(b);
                    if let Some(m) = crate::rg_pool::rg_trace_lookup(raw) {
                        rg_trace_evs.push(format!(
                            "TEX\t#{}\tb={}\t{}..{}\t{:#x}+{:#x}\t{}->{}\ts={:#x}->{:#x}\ta={:#x}->{:#x}\tfl={:#x}\tsub=m{}+{}a{}+{}p{}+{}\t{}",
                            m.idx, m.bucket, m.first_pass, m.last_pass, m.heap_off, m.size,
                            b.LayoutBefore.0, b.LayoutAfter.0,
                            b.SyncBefore.0, b.SyncAfter.0,
                            b.AccessBefore.0, b.AccessAfter.0,
                            b.Flags.0,
                            b.Subresources.IndexOrFirstMipLevel, b.Subresources.NumMipLevels,
                            b.Subresources.FirstArraySlice, b.Subresources.NumArraySlices,
                            b.Subresources.FirstPlane, b.Subresources.NumPlanes,
                            m.fmt_dims,
                        ));
                    }
                }
            }
        } else if g.Type == D3D12_BARRIER_TYPE_BUFFER {
            let ptr = unsafe { g.Anonymous.pBufferBarriers };
            if !ptr.is_null() {
                let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
                for b in bs {
                    let raw = buf_res_raw(b);
                    if let Some(m) = crate::rg_pool::rg_trace_lookup(raw) {
                        rg_trace_evs.push(format!(
                            "BUF\t#{}\tb={}\t{}..{}\t{:#x}+{:#x}\t-\ts={:#x}->{:#x}\ta={:#x}->{:#x}\tfl=0\tsub=-\t{}",
                            m.idx, m.bucket, m.first_pass, m.last_pass, m.heap_off, m.size,
                            b.SyncBefore.0, b.SyncAfter.0,
                            b.AccessBefore.0, b.AccessAfter.0,
                            m.fmt_dims,
                        ));
                    }
                }
            }
        } else if g.Type == D3D12_BARRIER_TYPE_GLOBAL {
            let ptr = unsafe { g.Anonymous.pGlobalBarriers };
            if !ptr.is_null() {
                let bs = unsafe { std::slice::from_raw_parts(ptr, cnt) };
                for b in bs {
                    rg_trace_evs.push(format!(
                        "GLOB\t-\t-\t-\t-\t-\ts={:#x}->{:#x}\ta={:#x}->{:#x}\tfl=0\tsub=-\t-",
                        b.SyncBefore.0, b.SyncAfter.0,
                        b.AccessBefore.0, b.AccessAfter.0,
                    ));
                }
            }
        }
    }
}

fn note_capture_tex_barriers(gs: &[D3D12_BARRIER_GROUP]) {
    for g in gs {
        if g.Type == D3D12_BARRIER_TYPE_TEXTURE && g.NumBarriers > 0 {
            let p = unsafe { g.Anonymous.pTextureBarriers };
            if !p.is_null() {
                let tbs = unsafe { std::slice::from_raw_parts(p, g.NumBarriers as usize) };
                for tb in tbs {
                    if let Some(ref res) = *tb.pResource {
                        crate::diag_shader_capture::note_tex_barrier(
                            res.as_raw() as usize,
                            tb.LayoutAfter,
                        );
                    }
                }
            }
        }
    }
}

fn emit_native_barrier_groups(
    l: &NativeClState,
    num_groups: u32,
    groups: *const D3D12_BARRIER_GROUP,
) {
    if num_groups == 0 || groups.is_null() {
        return;
    }
    let Some(cl7) = (unsafe { l.cl7() }) else {
        return;
    };
    let gs = unsafe { std::slice::from_raw_parts(groups, num_groups as usize) };
    let mut raw_nb = 0u64;
    for g in gs {
        raw_nb += g.NumBarriers as u64;
    }
    if raw_nb == 0 {
        return;
    }

    if raw_nb == 1 {
        if single_group_is_noop(gs) {
            return;
        }
        static LOGGED_CL7_1: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !LOGGED_CL7_1.swap(true, Ordering::Relaxed) {
            safety::log_line("Native ID3D12GraphicsCommandList7::Barrier active (within-call dedup enabled)");
        }
        unsafe {
            let st = &mut *l.state.get();
            st.cl_enh_barriers = st.cl_enh_barriers.saturating_add(1);
        }
        crate::profile::note_d3d_barrier(1);
        if crate::diag_gpu_audit::enabled() {
            let b2b = !l.audit_had_op_since_bar.swap(false, Ordering::Relaxed);
            l.audit_barriers.fetch_add(1, Ordering::Relaxed);
            crate::diag_gpu_audit::note_enh_barrier_groups(l.kind == 2, gs, 1, b2b);
        }
        if crate::rg_pool::rg_trace_active() {
            let st = unsafe { &mut *l.state.get() };
            trace_rg_barriers(&mut st.rg_trace_evs, gs);
        }
        if crate::diag_shader_capture::enabled() {
            let st = unsafe { &mut *l.state.get() };
            if let Some(cap) = st.diag_gfx_cap.take() {
                if let Some(cl) = unsafe { l.cl() } {
                    crate::diag_shader_capture::after_gfx_draw(cl, Some(cl7), cap);
                }
            }
            note_capture_tex_barriers(gs);
        }
        unsafe {
            cl7.Barrier(gs);
        }
        return;
    }

    let st = unsafe { &mut *l.state.get() };
    dedup_barrier_groups_into(
        gs,
        &mut st.bar_scratch_glob,
        &mut st.bar_scratch_tex,
        &mut st.bar_scratch_buf,
    );
    let mut out_groups = [D3D12_BARRIER_GROUP::default(); 3];
    let mut n_out = 0usize;
    if !st.bar_scratch_glob.is_empty() {
        out_groups[n_out] = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: st.bar_scratch_glob.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pGlobalBarriers: st.bar_scratch_glob.as_ptr(),
            },
        };
        n_out += 1;
    }
    if !st.bar_scratch_tex.is_empty() {
        out_groups[n_out] = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: st.bar_scratch_tex.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pTextureBarriers: st.bar_scratch_tex.as_ptr(),
            },
        };
        n_out += 1;
    }
    if !st.bar_scratch_buf.is_empty() {
        out_groups[n_out] = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: st.bar_scratch_buf.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: st.bar_scratch_buf.as_ptr(),
            },
        };
        n_out += 1;
    }
    let nb = (st.bar_scratch_glob.len() + st.bar_scratch_tex.len() + st.bar_scratch_buf.len()) as u64;
    if nb > 0 {
        let out_slice = &out_groups[..n_out];
        static LOGGED_CL7: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !LOGGED_CL7.swap(true, Ordering::Relaxed) {
            safety::log_line(&format!(
                "Native ID3D12GraphicsCommandList7::Barrier within-call dedup active (in={raw_nb} -> out={nb})"
            ));
        }
        st.cl_enh_barriers = st.cl_enh_barriers.saturating_add(nb as u32);
        crate::profile::note_d3d_barrier(nb);
        if crate::diag_gpu_audit::enabled() {
            let b2b = !l.audit_had_op_since_bar.swap(false, Ordering::Relaxed);
            l.audit_barriers.fetch_add(nb as u32, Ordering::Relaxed);
            crate::diag_gpu_audit::note_enh_barrier_groups(l.kind == 2, out_slice, nb, b2b);
        }
        if crate::rg_pool::rg_trace_active() {
            trace_rg_barriers(&mut st.rg_trace_evs, out_slice);
        }
        if crate::diag_shader_capture::enabled() {
            if let Some(cap) = st.diag_gfx_cap.take() {
                if let Some(cl) = unsafe { l.cl() } {
                    crate::diag_shader_capture::after_gfx_draw(cl, Some(cl7), cap);
                }
            }
            note_capture_tex_barriers(out_slice);
        }
        unsafe {
            cl7.Barrier(out_slice);
        }
    }
    st.bar_scratch_glob.clear();
    st.bar_scratch_tex.clear();
    st.bar_scratch_buf.clear();
}

// =============================================================================
// Direct RAGE EXE Whole-Function Replacements (Phase 3.1 `pe_relinker` patches)
// =============================================================================

#[inline]
unsafe fn rage_lazy_open_cl(cl_wrap: *mut u8, is_comp: bool) -> *mut c_void {
    let cl_ptr = unsafe { *(cl_wrap.add(0x48) as *const *mut c_void) };
    if !cl_ptr.is_null() {
        return cl_ptr;
    }
    let base = big0::exe_base();
    if base == 0 {
        return std::ptr::null_mut();
    }
    let rva = if is_comp {
        RVA_CL_LAZY_COMP
    } else {
        RVA_CL_LAZY_GFX
    };
    let lazy_fn: unsafe extern "C" fn(*mut u8) = unsafe { std::mem::transmute(base + rva) };
    unsafe { lazy_fn(cl_wrap) };
    unsafe { *(cl_wrap.add(0x48) as *const *mut c_void) }
}

/// Replaces `0x02474cc0` (`cl_resetx(cl, alloc)`): per D3D12 spec and `0x024821dd..0x02482201`,
/// `ID3D12GraphicsCommandList::Reset(new_alloc, None)` is valid immediately after
/// `ExecuteCommandLists` returns on `sga::SubmissionThread` (per-allocator GPU completion is
/// tracked on `AllocFvs` and enforced in `gta6_native_alloc_reset` at `0x04e9b578`).
pub fn cl_reset_rage(cl_ptr: *mut c_void, alloc_ptr: *mut c_void) {
    promote_render_thread_priority_once("cl_reset"); let Some(l) = lookup_cl(cl_ptr) else { return };
    let st = unsafe { &mut *l.state.get() };
    st.reset_fast();
    l.needed_tex_seq.store(0, Ordering::Relaxed);
    if let Some(na) = borrow_native_alloc(alloc_ptr) {
        if let Some(cl) = unsafe { l.cl() } {
            let _ = unsafe { cl.Reset(&na, None) };
            if crate::diag_hang::enabled() {
                st.diag_seg_id =
                    crate::diag_hang::begin_seg(unsafe { l.cl4() }, l.kind, cl_ptr as usize, 0);
            }
            if l.kind != 3 {
                let (qk, tag) = if l.kind == 2 {
                    (
                        if safety::diag_serialize_compute() { 0 } else { 2 },
                        crate::profile::GPU_TAG_GAME_ASYNC_COMP_CL,
                    )
                } else {
                    (0, crate::profile::GPU_TAG_GAME_DIRECT_CL)
                };
                st.prof_pass.set_queue_kind(qk);
                st.gpu_ts_span = crate::profile::gpu_ts_begin(cl, qk, tag);
                if crate::diag_gpu_audit::enabled() {
                    let q0 = st.gpu_ts_span.map_or(u32::MAX, |s| s.q0);
                    l.audit_last_ts_q0.store(q0, Ordering::Relaxed);
                    l.audit_barriers.store(0, Ordering::Relaxed);
                    l.audit_ops.store(0, Ordering::Relaxed);
                    l.audit_had_op_since_bar.store(true, Ordering::Relaxed);
                }
            }
        }
        st.allocator = Some(na);
        st.allocator_fvs = lookup_alloc_fvs(alloc_ptr);
    }
}

/// Replaces `0x000320e0` (`barrier_flush1`, Gfx) & `0x04da61b0` (`barrier_flush2`, Comp),
/// and also serves as the RenderGraph alias deactivation batch flush (`0x04dbf714` / `0x04dc04cb`)
/// so `A -> UNDEFINED (SyncAfter=SYNC_ALL)` is submitted strictly before `UNDEFINED -> B (DISCARD)`.
pub fn cl_flush_barriers_rage(cl_wrap: *mut u8, is_comp: bool) {
    if cl_wrap.is_null() {
        return;
    }
    let count = unsafe { *(cl_wrap.add(0x1b1a0) as *const u32) };
    if count == 0 {
        return;
    }
    let cl_ptr = unsafe { rage_lazy_open_cl(cl_wrap, is_comp) };
    if let Some(l) = lookup_cl(cl_ptr) {
        if l.kind != 3 && crate::profile::pass_ts_active() {
            if let Some(cl) = unsafe { l.cl() } {
                let st = unsafe { &mut *l.state.get() };
                crate::profile::pass_ts_on_barrier_if_rtas(cl, &mut st.prof_pass);
            }
        }
        let groups = unsafe { cl_wrap.add(0xa0) as *const D3D12_BARRIER_GROUP };
        emit_native_barrier_groups(l, count, groups);
    }
    unsafe {
        std::ptr::write_bytes(cl_wrap.add(0x1b1a0), 0, 24);
    }
}

/// Constructs a `0x60`-byte `sga::CrossQueueSyncPoint` via `0x015ddfa0`, initializes
/// `[sync_obj + 0x58]` with a real native PC `ID3D12Fence*` (`0x015ddf85`).
pub fn sync_point_create_rage(a0: *const u32, a1: u32, a2: u32) -> *mut u8 {
    let base = big0::exe_base();
    assert_ne!(base, 0, "0x015ddf85: missing image base");
    let orig_create: unsafe extern "C" fn(*const u32, u32, u32) -> *mut u8 =
        unsafe { std::mem::transmute(base + 0x015d_dfa0) };
    let sync_obj = unsafe { orig_create(a0, a1, a2) };
    assert!(!sync_obj.is_null(), "0x015ddfa0: failed to allocate sync point ({a0:p}, {a1}, {a2})");
    let gpu = device::gpu().expect("0x015ddf85: missing device");
    let raw = unsafe { gpu.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }
        .unwrap_or_else(|e| panic!("CreateFence sync={sync_obj:p} hr={:?}", e.code()))
        .into_raw();
    unsafe {
        *(sync_obj.add(0x58) as *mut *mut c_void) = raw;
    }
    sync_obj
}

/// Idempotently zeroes `[sync_obj + 0x10..0x20]` and fence-gated retires `[sync_obj + 0x58]`
/// when `sga::CrossQueueSyncPoint` is destroyed via `vtable[0]` (`0x056a6e63`).
pub fn sync_point_release_rage(sync_obj: *mut u8) {
    if sync_obj.is_null() {
        return;
    }
    unsafe {
        *(sync_obj.add(0x10) as *mut u32) = 0;
        *(sync_obj.add(0x18) as *mut u64) = 0;
    }
    let fence_raw = unsafe {
        std::ptr::replace(
            sync_obj.add(0x58) as *mut *mut c_void,
            std::ptr::null_mut(),
        )
    };
    if !fence_raw.is_null() {
        crate::retire::retire_com(fence_raw);
    }
}

/// Fence-gated retires the native PC `ID3D12Fence*` at `[sync_obj + 0x58]` and returns
/// `[sync_obj + 0x50]` to RAGE's 128-entry cell freelist (`0x024892d0`).
pub fn sync_point_destroy_rage(sync_obj: *mut u8) {
    if sync_obj.is_null() {
        return;
    }
    let fence_raw = unsafe {
        std::ptr::replace(
            sync_obj.add(0x58) as *mut *mut c_void,
            std::ptr::null_mut(),
        )
    };
    if !fence_raw.is_null() {
        crate::retire::retire_com(fence_raw);
    }
    let base = big0::exe_base();
    if base != 0 {
        let free_cell: unsafe extern "C" fn(*mut u8) =
            unsafe { std::mem::transmute(base + 0x0248_92d0) };
        unsafe { free_cell(sync_obj) };
    }
}

/// Native helper: close any open CL on `cl_wrap` via RAGE's own `CloseCL` (`0x00007270` Gfx /
/// `0x0010e0b0` Comp), then allocate & link a `0x78`-byte submission node via RAGE's own
/// `AppendNode` (`0x04f20320` Gfx / `0x05223500` Comp) for `sga::SubmissionThread` (`0x02482217`).
#[inline]
unsafe fn append_native_sync_node(
    cl_wrap: *mut u8,
    is_comp: bool,
    node_type: u8,
    flush_flag: u8,
    fence_raw: usize,
    val: u64,
) {
    let base = big0::exe_base();
    assert!(base != 0 && !cl_wrap.is_null() && fence_raw != 0 && val != 0,
        "sync: base={base:#x} cl={cl_wrap:p} type={node_type} fence={fence_raw:#x} value={val}");
    let close_fn: unsafe extern "C" fn(*mut u8) = unsafe {
        std::mem::transmute(base + if is_comp { RVA_CL_CLOSE_COMP } else { RVA_CL_CLOSE_GFX })
    };
    unsafe { close_fn(cl_wrap) };

    let append_fn: unsafe extern "C" fn(*mut u8) -> *mut u8 = unsafe {
        std::mem::transmute(
            base + if is_comp {
                RVA_CL_APPEND_NODE_COMP
            } else {
                RVA_CL_APPEND_NODE_GFX
            },
        )
    };
    let node = unsafe { append_fn(cl_wrap) };
    assert!(!node.is_null(), "AppendNode: cl={cl_wrap:p} type={node_type} fence={fence_raw:#x} value={val}");
    unsafe {
        *node = node_type;
        *node.add(1) = flush_flag;
        // CRITICAL: keep `[node + 0x08] = 0` so Compute's batch-cancel path (`0x001f6130`,
        // which rewrites `type -> 1`) cleanly skips this node at `0x0248222b`.
        *(node.add(0x08) as *mut u64) = 0;
        *(node.add(0x10) as *mut usize) = fence_raw;
        *(node.add(0x18) as *mut u64) = val;
    }
    if crate::rg_pool::rg_trace_active() {
        crate::rg_pool::rg_trace_push(format!(
            "NATIVE_SYNC_NODE\tcomp={}\ttype={node_type}\tfence={fence_raw:#x}\tv={val}",
            u8::from(is_comp)
        ));
    }
}

// The CPU upload job publishes the epoch incremented at 0x00302810. This is
// distinct from a CrossQueueSyncPoint: the producer never runs on a GPU queue.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_upload_epoch_init(initial: u64) -> *mut c_void {
    let gpu = device::gpu().expect("0x02479312: upload epoch without device");
    let raw = unsafe { gpu.device.CreateFence::<ID3D12Fence>(initial, D3D12_FENCE_FLAG_NONE) }
        .unwrap_or_else(|e| panic!("upload CreateFence initial={initial} hr={:?}", e.code()))
        .into_raw();
    crate::sync_ring::register_fence_name(raw, crate::sync_ring::FNAME_UPLOAD_EPOCH);
    raw
}

fn upload_epoch() -> Option<(*mut c_void, u64)> {
    let base = big0::exe_base();
    assert_ne!(base, 0, "upload epoch without image");
    let raw = unsafe { *((base + 0x075e_75d0) as *const *mut c_void) };
    // Both original leaves (0x0044b6ba, 0x0031a6fa) explicitly branch to RET
    // before device initialization. A null handle is never a queued wait.
    (!raw.is_null()).then(|| (raw, unsafe { *((base + 0x0689_1a00) as *const u64) }))
}

/// Read-only watchdog diagnostic: returns `(fence_completed, current_epoch)` for `UPLOAD_EPOCH`.
pub fn diag_upload_epoch_state() -> (u64, u64) {
    let base = big0::exe_base();
    if base == 0 {
        return (0, 0);
    }
    let raw = unsafe { *((base + 0x075e_75d0) as *const *mut c_void) };
    let cur = unsafe { *((base + 0x0689_1a00) as *const u64) };
    let done = if let Some(f) = unsafe { ID3D12Fence::from_raw_borrowed(&raw) } {
        unsafe { f.GetCompletedValue() }
    } else {
        0
    };
    (done, cur)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_upload_epoch_publish() {
    if let Some((raw, epoch)) = upload_epoch() {
        let f = unsafe { ID3D12Fence::from_raw_borrowed(&raw) }.expect("upload fence");
        unsafe { f.Signal(epoch) }.unwrap_or_else(|e| {
            panic!("upload Signal fence={raw:p} epoch={epoch} hr={:?}", e.code())
        });
        crate::sync_ring::record(
            crate::sync_ring::CPU_RING_SLOT,
            crate::sync_ring::OP_CPU_SIGNAL,
            crate::sync_ring::TAG_UPLOAD_EPOCH_PUB,
            raw,
            epoch,
            0,
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_upload_epoch_consume(ctx: *mut u8) {
    if let Some((raw, epoch)) = upload_epoch() {
        assert!(!ctx.is_null(), "0x0031a6f0: null graphics context epoch={epoch}");
        if crate::diag_gpu_audit::enabled() {
            if let Some(f) = unsafe { ID3D12Fence::from_raw_borrowed(&raw) } {
                let done = unsafe { f.GetCompletedValue() };
                if done != u64::MAX && done >= epoch {
                    crate::diag_gpu_audit::note_wait_already_done(true, true, false);
                }
            }
        }
        unsafe {
            append_native_sync_node(ctx.add(0x12780), false, NODE_TYPE_NATIVE_WAIT, 0, raw as usize, epoch);
        }
    }
}

/// Replaces `0x006c6630` (`sig_gfx`) & `0x007d2150` (`sig_comp`).
/// Closes the active CL natively via RAGE `CloseCL` and appends a native `NODE_TYPE_NATIVE_SIGNAL`
/// (`type=4`, `flush=1`) node so `sga::SubmissionThread` executes prior CLs and calls
/// `ID3D12CommandQueue::Signal(fence, val)` natively (zero runtime CL splitting).
pub fn cl_signal_sync_rage(cl_wrap: *mut u8, sync_obj: *const u8, is_comp: bool) {
    let base = big0::exe_base();
    assert!(base != 0 && !sync_obj.is_null(), "Signal: base={base:#x} cl={cl_wrap:p} sync={sync_obj:p}");
    let fence_raw = unsafe { *(sync_obj.add(0x58) as *const usize) };
    let val = unsafe { *((base + RVA_GLOBAL_SYNC_VAL) as *const u32) as u64 };
    unsafe { append_native_sync_node(cl_wrap, is_comp, NODE_TYPE_NATIVE_SIGNAL, 1, fence_raw, val) };
}

/// Replaces `0x02484ad0` (`wait_gfx`) & `0x0248ff40` (`wait_comp`).
/// Closes any preceding CL natively via RAGE `CloseCL` and appends a native `NODE_TYPE_NATIVE_WAIT`
/// (`type=5`) node so `sga::SubmissionThread` executes prior CLs, issues `ID3D12CommandQueue::Wait`,
/// and subsequent RAGE draws/dispatches open a fresh CL via `EnsureOpenCL` (with full native
/// RAGE state invalidation & re-emission).
pub fn cl_wait_sync_rage(cl_wrap: *mut u8, sync_ptr: usize, val: u64, is_comp: bool) {
    assert!(sync_ptr >= 0x10000, "Wait: cl={cl_wrap:p} sync={sync_ptr:#x} value={val}");
    let fence_raw = unsafe { *((sync_ptr as *const u8).add(0x58) as *const usize) };
    unsafe { append_native_sync_node(cl_wrap, is_comp, NODE_TYPE_NATIVE_WAIT, 0, fence_raw, val) };
}

/// Replaces `0x00979650` (`ReadbackItem::CopyToCpu(gfx_ctx, copy_desc)`).
/// All 6 callers in the EXE pass a `ReadbackItem*` backed by `D3D12_HEAP_TYPE_READBACK`;
/// records a native GPU `CopyTextureRegion` on the graphics command list (zero CPU memcpy).
pub fn cl_copy_mem_rage(gfx_ctx: *mut u8, copy_desc: *const u8) {
    if gfx_ctx.is_null() || copy_desc.is_null() {
        return;
    }
    let dst_va = unsafe { *(copy_desc.add(0x50) as *const u64) };
    if dst_va == 0 {
        return;
    }
    if let Some(rb) = image::lookup_readback_item_buf(dst_va) {
        let src_img = unsafe { *(copy_desc.add(0x30) as *const *mut u8) };
        if !src_img.is_null() {
            let d3d_res = unsafe { *(src_img.add(0x20) as *const *mut c_void) };
            if let Some(src_res) = borrow_native_res(d3d_res) {
                unsafe {
                    record_readback_copy_into_view(
                        gfx_ctx,
                        src_img,
                        &src_res,
                        &rb,
                        "ReadbackItem_CopyMem",
                    )
                };
                return;
            }
        }
    }
    static NON_RB_COPY_WARN: AtomicU64 = AtomicU64::new(0);
    if NON_RB_COPY_WARN.fetch_add(1, Ordering::Relaxed) < 8 {
        safety::log_line(&format!(
            "WARN: cl_copy_mem_rage called with non-readback dst_va={dst_va:#x} (skipped; no CPU memcpy)"
        ));
    }
}

// =============================================================================
// Direct Native Command-List Recording Exports (ZERO Xbox COM VTable!)
// RAGE passes real PC `ID3D12GraphicsCommandList*`; thin `NativeClState` is
// resolved lock-free via `lookup_cl`.
// =============================================================================

#[inline]
pub(crate) fn cl_needed_tex_seq(cl_raw: *mut c_void) -> Option<u64> {
    lookup_cl(cl_raw).map(|l| l.needed_tex_seq.load(Ordering::Acquire))
}

#[inline]
pub(crate) fn invalidate_cl_pipeline_cache(cl_raw: *mut c_void) {
    if let Some(l) = lookup_cl(cl_raw) {
        let st = unsafe { &mut *l.state.get() };
        st.dirty_gfx_root = true;
        st.dirty_comp_root = true;
        st.gfx_bound_valid = false;
        st.gfx_bound_rs = 0;
        st.comp_bound_valid = false;
        st.comp_bound_rs = 0;
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_cl_close(cl_raw: *mut c_void) -> i32 {
    if crate::profile::diag_lowframe_enabled() {
        crate::profile::note_rec_worker_tid();
    }
    let Some(l) = lookup_cl(cl_raw) else {
        return E_INVALIDARG;
    };
    let mut hr = S_OK;
    if let Some(cl) = unsafe { l.cl() } {
        let st = unsafe { &mut *l.state.get() };
        // DIAG-ONLY (GTA6_DIAG_AR=1, default OFF): close a pending AR tail before Close().
        // Deliberately outside the profiler's `has_pending()` / `in_window()` condition.
        if crate::diag_ar::enabled() {
            if let Some(g) = st.diag_ar_tail.take() {
                crate::diag_ar::end_tail(cl, g);
            }
        }
        if st.prof_pass.has_pending() {
            crate::profile::pass_ts_on_cl_close(cl, &mut st.prof_pass);
        }
        if let Some(sp) = st.gpu_ts_span.take() {
            crate::profile::gpu_ts_end(cl, sp);
        }
        if crate::diag_shader_capture::enabled() {
            if let Some(cap) = st.diag_gfx_cap.take() {
                crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, cap);
            }
        }
        if crate::diag_hang::enabled() && st.diag_seg_id != 0 {
            crate::diag_hang::end_seg(unsafe { l.cl4() }, l.kind, st.diag_seg_id);
        }
        st.flush_counters();
        st.desc_prof.flush_on_close();
        l.needed_tex_seq.store(crate::tex_cooked::current_recorded_seq(), Ordering::Release);
        if let Err(e) = unsafe { cl.Close() } {
            hr = e.code().0;
            static CLOSE_ERR_CNT: AtomicU64 = AtomicU64::new(0);
            let n = CLOSE_ERR_CNT.fetch_add(1, Ordering::Relaxed);
            if n < 16 {
                safety::log_line(&format!(
                    "WARN: NativeCL Close() FAILED #{n} cl={cl_raw:p} kind={} hr={:#x}",
                    l.kind,
                    hr as u32
                ));
            }
            if safety::debug_layer_enabled() {
                crate::present::poll_debug_messages(false);
            }
        }
    }
    hr
}

// Both RAGE contexts bind the two real heaps and native PSO/RS/DepthBounds via these PC vtable slots.
const _: () = {
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, SetPipelineState) == 0xc8);
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, SetDescriptorHeaps) == 0xe0);
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, SetComputeRootSignature) == 0xe8);
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, SetGraphicsRootSignature) == 0xf0);
    assert!(std::mem::offset_of!(windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList1_Vtbl, OMSetDepthBounds) == 0x1f0);
};

pub const PC_PROG_SRV_SLOTS_OFF: usize = 42;

#[repr(C)]
struct PcProgram {
    materials: [*const u8; 4],
    table_words: [u8; 4],
    views_srv: [u8; 2],
    /// `[first_root_word, root_const_words]`.
    /// Byte `+0x27` (`ComputeProgram + 0x10f`, `GraphicsProgram + 0x57`) MUST remain
    /// `root_const_words` (`words`): unpatched RAGE dispatchers (`0x04f25bb1`, `0x04fd7533`,
    /// `0x024955ee`) read that exact byte to decide whether/where to push per-dispatch root
    /// constants (e.g. GPU particle `emitter_slot`).
    constants: [u8; 2],
    views_uav: [u8; 2],
    root_srv_slots: [u8; 6],
}

// The next field in both RAGE objects starts at +48.
const _: () = assert!(std::mem::size_of::<PcProgram>() == 48);
const _: () = assert!(std::mem::offset_of!(PcProgram, materials) == 0x00);
const _: () = assert!(std::mem::offset_of!(PcProgram, table_words) == 0x20);
const _: () = assert!(std::mem::offset_of!(PcProgram, constants) + 1 == 0x27);
const _: () = assert!(std::mem::offset_of!(PcProgram, root_srv_slots) == PC_PROG_SRV_SLOTS_OFF);

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_link_program(
    out: *mut u8, src: *const [*const u8; 4], words: u8, srvs: u8, uavs: u8,
) {
    let materials = if src.is_null() { [std::ptr::null(); 4] } else { unsafe { src.read_unaligned() } };
    let mut next = 0;
    let table_words = materials.map(|m| {
        if m.is_null() { return u8::MAX; }
        let word = next;
        next += 1;
        word
    });
    let views_srv = [next, srvs];
    let views_uav = [next + srvs, uavs];
    let block = next + srvs + uavs;
    let first = if words > 0 {
        assert!((1..=4).contains(&block) && words <= 6,
            "PC program {out:p}: constants={words} block={block} tables={next} srv={srvs} uav={uavs}");
        4 + 6 * (block - 1)
    } else { 0 };
    let program = out.cast::<PcProgram>();
    unsafe {
        (&raw mut (*program).materials).write(materials);
        (&raw mut (*program).table_words).write(table_words);
        (&raw mut (*program).views_srv).write(views_srv);
        (&raw mut (*program).constants).write([first, words]);
        (&raw mut (*program).views_uav).write(views_uav);
        // Do NOT touch `root_srv_slots`: `init_prog_rs_comp` (`0x00f9f7a0`/`0x00f9faa2`)
        // populates it before `0x0247c72f` calls `link_program`, whereas `0x01d65b59`
        // calls `link_program` before `init_prog_rs_gfx` (`0x02476e20`).
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_record_graphics_roots(
    ctx: *mut u8, dirty: u64, cl: *mut c_void, program: *const u8,
) {
    unsafe {
        let prog_hash = program.add(0x68).cast::<u64>().read();
        let slot6 = crate::pipeline::decode_rts0_slot6(program.add(0x7c).cast::<u32>().read());
        let cur_rs = program.add(0x80).cast::<usize>().read();
        record_roots(ctx, cl, program.add(0x30), dirty, 0x32160, 0x32180, 0xda40, 0x47a48, false, 0, prog_hash, slot6, cur_rs);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_record_compute_roots(
    ctx: *mut u8, asynchronous: u32, cl: *mut c_void, program: *const u8,
) {
    let (flags, globals, cache, constants, path_kind) = if asynchronous != 0 {
        (0x20, 0x31ce0, 0x31d00, 0x47120, 2usize)
    } else {
        (0x12528, 0x32160, 0x479e0, 0x475a0, 1usize)
    };
    unsafe {
        let dirty = ctx.add(flags).cast::<u64>().read();
        let prog_hash = program.add(0x18).cast::<u64>().read();
        let slot6 = crate::pipeline::decode_rts0_slot6(program.add(0xe4).cast::<u32>().read());
        let cur_rs = program.add(0x118).cast::<usize>().read();
        record_roots(ctx, cl, program.add(0xe8), dirty, globals, cache, 0xdac0, constants, true, path_kind, prog_hash, slot6, cur_rs);
        let list = lookup_cl(cl).unwrap_or_else(|| panic!("record comp roots: ctx={ctx:p} cl={cl:p}"));
        let state = &mut *list.state.get();
        if asynchronous == 0 {
            state.comp_ctx_raw = ctx as usize;
            state.comp_is_gbuf_fixup = crate::pipeline::is_gbuf_fixup_comp_hash(prog_hash);
        } else {
            state.comp_ctx_raw = 0;
            state.comp_is_gbuf_fixup = false;
        }
    }
}

// The material groups and their invalidation bits belong to the engine.
// A group update writes the final PC b0 image directly, shared by every stage.
#[allow(clippy::too_many_arguments)]
unsafe fn record_roots(ctx: *mut u8, cl: *mut c_void, groups: *const u8, dirty: u64,
    globals: usize, cache: usize, views: usize, constants: usize, compute: bool, path_kind: usize, prog_hash: u64, slot6: u8, cur_rs: usize) {
    let audit_on = crate::diag_desc_audit::active();
    if audit_on {
        crate::diag_desc_audit::on_record_roots_enter(path_kind);
    }
    let list = lookup_cl(cl).unwrap_or_else(|| panic!("record roots: ctx={ctx:p} cl={cl:p}"));
    unsafe {
        let state = &mut *list.state.get();
        if compute {
            // Compute SetComputeRootSignature (`0x248c373`/`0x248c74a`) sets bits `0x70 << 32` in `dirty`.
            if cur_rs != state.comp_bound_rs || (dirty & (0x70u64 << 32)) != 0 {
                state.comp_bound_valid = false;
                state.comp_bound_rs = cur_rs;
                state.comp_bound_srv_va = [0; crate::g6pr::G6PR_MAX_ROOT_SRVS];
            }
        } else {
            // Graphics SetGraphicsRootSignature (`0x327c5`) sets bits `0x0f01` in `dirty`.
            if cur_rs != state.gfx_bound_rs || (dirty & 0x0f00) != 0 {
                state.gfx_bound_valid = false;
                state.gfx_bound_rs = cur_rs;
                state.gfx_bound_srv_va = [0; crate::g6pr::G6PR_MAX_ROOT_SRVS];
            }
        }
        let (roots, desc_prof) = if compute {
            (&mut state.comp, &mut state.desc_prof)
        } else {
            (&mut state.gfx, &mut state.desc_prof)
        };
        let program = &*groups.cast::<PcProgram>();
        let mut srv_slots = [0xFFu8; crate::g6pr::G6PR_MAX_ROOT_SRVS];
        srv_slots[..6].copy_from_slice(&program.root_srv_slots);
        srv_slots[6] = slot6;
        if compute {
            state.comp_srv_slots = srv_slots;
            state.comp_prog_hash = prog_hash;
        } else {
            state.gfx_srv_slots = srv_slots;
            state.gfx_prog_hash = prog_hash;
            if safety::diag_depth_bounds_enabled()
                || safety::diag_topo_audit_enabled()
                || crate::diag_shader_capture::enabled()
            {
                state.diag_gfx_ctx = ctx as usize;
            }
        }
        for (i, &word) in program.table_words.iter().enumerate() {
            if word == u8::MAX { continue; }
            let cached = ctx.add(cache).cast::<u64>().add(i);
            let mut offset = cached.read();
            if dirty & (0x1011 << i) != 0 || offset == 0 {
                let global = ctx.add(globals).cast::<u64>().add(i).read();
                offset = if global != 0 {
                    if audit_on { crate::diag_desc_audit::on_record_roots_group(path_kind, 1); }
                    u64::from(descriptors::global_offset(global))
                } else {
                    if audit_on { crate::diag_desc_audit::on_record_roots_group(path_kind, 2); }
                    let trig = if audit_on {
                        crate::diag_desc_audit::classify_trigger(dirty, i, offset)
                    } else {
                        0
                    };
                    let material = program.materials[i];
                    let tlas = (word == 1).then_some(&mut roots.tlas);
                    u64::from(descriptors::snapshot_batched(
                        ctx,
                        material,
                        tlas,
                        desc_prof,
                        path_kind,
                        i,
                        trig,
                    ))
                };
                cached.write(offset);
            } else if audit_on {
                crate::diag_desc_audit::on_record_roots_group(path_kind, 0);
            }
            if compute && word == 0 && crate::diag_hair_tick::enabled() {
                let global = ctx.add(globals).cast::<u64>().add(i).read();
                state.diag_comp_slot22_state =
                    descriptors::diag_inspect_group_slot(ctx, global, program.materials[i], 22);
            }
            if crate::diag_shader_capture::enabled() && (word as usize) < 4 {
                let global = ctx.add(globals).cast::<u64>().add(i).read();
                let cnt = if global != 0 {
                    256
                } else {
                    program.materials[i].add(8).cast::<u16>().read() as u32
                };
                if compute {
                    state.comp_table_counts[usize::from(word)] = cnt;
                } else {
                    state.gfx_table_counts[usize::from(word)] = cnt;
                }
            }
            roots.words[..4][usize::from(word)] = offset as u32;
        }
        for (bank, [first, n]) in [program.views_srv, program.views_uav].into_iter().enumerate() {
            let first = usize::from(first);
            for i in 0..usize::from(n) {
                let va = ctx.add(views + bank * 64).cast::<u64>().add(i).read();
                roots.views[first + i] = va & !15;
                if first + i < 4 { roots.words[28 + first + i] = va as u32 & 15; }
            }
        }
        let [start, n] = program.constants.map(usize::from);
        if n != 0 {
            roots.words[start..start+n].copy_from_slice(std::slice::from_raw_parts(ctx.add(constants).cast(), n));
        }
        if compute {
            state.dirty_comp_root = true;
        } else {
            state.dirty_gfx_root = true;
        }
    }
}

// 0x325ba calls the real PC vtable directly. Keep the slot checked against the SDK.
const _: () = assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, IASetPrimitiveTopology) == 0xa0);

const _: () = assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, RSSetViewports) == 0xa8);
const _: () = assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, RSSetScissorRects) == 0xb0);
const _: () = assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, OMSetRenderTargets) == 0x170);

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_profile_targets(gfx_ctx: *const u8, count: u32, has_depth: u32) {
    let prof_on = crate::profile::pass_ts_active();
    let db_on = safety::diag_depth_bounds_enabled();
    let topo_on = safety::diag_topo_audit_enabled();
    let cap_on = crate::diag_shader_capture::enabled();
    if prof_on || db_on || topo_on || cap_on {
        let cl_raw = unsafe { *gfx_ctx.add(0x127c8).cast::<*mut c_void>() };
        if let Some(l) = lookup_cl(cl_raw) {
            let st = unsafe { &mut *l.state.get() };
            if cap_on {
                if let Some(cap) = st.diag_gfx_cap.take() {
                    if let Some(cl) = unsafe { l.cl() } {
                        crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, cap);
                    }
                }
            }
            if db_on || topo_on || cap_on {
                st.diag_gfx_ctx = gfx_ctx as usize;
            }
            if db_on || cap_on {
                st.diag_rtv_cnt = count as u8;
                st.diag_has_dsv = has_depth != 0;
                if db_on {
                    st.diag_rt_epoch = st.diag_rt_epoch.wrapping_add(1);
                }
            }
            if prof_on {
                let cl = unsafe { ID3D12GraphicsCommandList::from_raw_borrowed(&cl_raw) }
                    .expect("33311: missing graphics list");
                let vp = unsafe { &*gfx_ctx.add(0x12338).cast::<D3D12_VIEWPORT>() };
                crate::profile::pass_ts_on_set_rtvs(cl, &mut st.prof_pass, count as u8, has_depth != 0, vp);
            }
        }
    }
}

static MAIN_3D_DEPTH_LAST: AtomicU64 = AtomicU64::new(0);
static MAIN_3D_TARGET_RESIZES: AtomicU64 = AtomicU64::new(0);

pub fn main_3d_depth_info() -> ((u32, u32, u32), u64) {
    let dp = MAIN_3D_DEPTH_LAST.load(Ordering::Relaxed);
    let dw = (dp >> 32) as u32;
    let dh = ((dp >> 16) & 0xFFFF) as u32;
    let df = (dp & 0xFFFF) as u32;
    (
        (dw, dh, df),
        MAIN_3D_TARGET_RESIZES.load(Ordering::Relaxed),
    )
}

std::thread_local! {
    /// CL-split-safe thread-local fallback of the most recent compute dispatch's
    /// `(GLOBAL, LOCAL)` `HEAP0` byte offsets (`cb0[0..2]`). Consumed at `0x035da54f`
    /// right after `CS_MaterialTilesInitial`'s `Dispatch` (`0x035da4e1`).
    static TLS_LAST_COMP_CB0: std::cell::Cell<(bool, [u32; 2])> = const { std::cell::Cell::new((false, [0, 0])) };
}

/// Helper: transitions standalone native `R8_UINT` `T1_STENCIL_RT` to UAV (`0x105` / layout 3) or
/// cross-queue SRV (`0x103` / layout 6). If `T1_STENCIL_RT` is in RAGE's RG pool, queues directly
/// via `0x04dbce00`; otherwise emits an explicit Enhanced Barrier on `cl7`.
unsafe fn transition_t1_stencil_rt(gfx_ctx: *mut u8, to_uav: bool, flush_after_queue: bool) {
    let Some((stencil_img, lay_cell)) = image::t1_stencil_img_and_lay() else {
        return;
    };
    let base = big0::exe_base();
    if base == 0 || gfx_ctx.is_null() {
        return;
    }
    let pool_id = unsafe { *(stencil_img.add(0x12) as *const u16) };
    let pool_cnt = unsafe { *((base + 0x0a94_3ab8) as *const u16) };
    let in_pool = pool_id.wrapping_sub(1) < pool_cnt;
    if in_pool {
        let all_sub: [u32; 2] = [0xFFFF_FFFF, 0x0000_FFFF];
        let queue_bar: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const c_void, u16) =
            unsafe { std::mem::transmute(base + 0x04db_ce00) };
        let st_code: u16 = if to_uav { 0x0105 } else { 0x0103 };
        unsafe {
            *gfx_ctx.add(0x121a4) = 1;
            queue_bar(gfx_ctx, 1, stencil_img, all_sub.as_ptr().cast(), st_code);
        }
        return;
    }
    // Non-pool standalone committed `R8_UINT`: emit single texture Enhanced Barrier directly.
    let res_raw = unsafe { *(stencil_img.add(0x20) as *const *mut c_void) };
    let Some(res) = borrow_native_res(res_raw) else {
        return;
    };
    let sub_ctx = unsafe { gfx_ctx.add(0x12780) };
    let cl_raw = unsafe { rage_lazy_open_cl(sub_ctx, false) };
    if flush_after_queue {
        cl_flush_barriers_rage(sub_ctx, false);
    }
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl7) = (unsafe { l.cl7() }) else { return };
    let target_lay = if to_uav { 3i32 } else { 6i32 };
    let cur_lay = lay_cell.swap(target_lay, Ordering::AcqRel);
    let (sb, ab) = image::default_sync_access_for_layout(cur_lay);
    let (sa, aa) = if to_uav {
        (
            D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        )
    } else {
        (
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
        )
    };
    unsafe {
        emit_single_tex_barrier(
            cl7,
            &res,
            sb,
            sa,
            ab,
            aa,
            D3D12_BARRIER_LAYOUT(cur_lay),
            D3D12_BARRIER_LAYOUT(target_lay),
        );
    }
}

/// Build-time wrapper for `0x035d95da` (Pass 1A `CS_GenerateMaterialMasks` entry barrier):
/// transitions ONLY standalone native `R8_UINT` `T1_STENCIL_RT` to `UNORDERED_ACCESS`.
/// T1 depth (`[0x08d41f58]`) is no longer written by compute (pure native DSV|SRV).
pub unsafe fn t1_pass1a_enter_barrier(
    gfx_ctx: *mut u8,
    _flag: u8,
    _img: *mut u8,
    _subres: *const c_void,
    _layout: u16,
) {
    if gfx_ctx.is_null() {
        return;
    }
    unsafe { transition_t1_stencil_rt(gfx_ctx, true, false) };
}

/// Build-time wrapper for `0x035d9a03` (Pass 1A `CS_GenerateMaterialMasks` exit):
/// transitions ONLY standalone native `R8_UINT` `T1_STENCIL_RT` -> `SHADER_RESOURCE` (`0x103`).
/// Zero T1 depth barrier and zero companion blit pass (depth is written once directly by
/// `PS_T1MaterialDepth` at Pass 1B exit `0x035da54f`).
pub unsafe fn t1_pass1a_exit_barrier(
    gfx_ctx: *mut u8,
    _flag: u8,
    _img: *mut u8,
    _subres: *const c_void,
    _layout: u16,
) {
    if gfx_ctx.is_null() {
        return;
    }
    unsafe { transition_t1_stencil_rt(gfx_ctx, false, false) };
}

// =============================================================================
// G-02 / R2-07 T1: Native Full-Screen PS_T1MaterialDepth -> Pure D24_UNORM_S8_UINT DSV
// Replaces T1's depth companion & 2x/f fullscreen SV_Depth copy with an
// offline-compiled SM 6.6 Pixel Shader writing the exact combined Pass 1A + 1B
// `SV_Depth` directly into `[0x08d41f58]`'s native writable DSV (0 companions, 0 blits).
// =============================================================================

struct T1MaterialDepthPipe {
    root_sig: ID3D12RootSignature,
    ps_dxil: &'static [u8],
    psos: FxHashMap<u32, ID3D12PipelineState>,
}
unsafe impl Send for T1MaterialDepthPipe {}

static T1_MAT_DEPTH_PIPE: OnceLock<Option<Mutex<T1MaterialDepthPipe>>> = OnceLock::new();
static T1_PS_DEPTH_CALLS: AtomicU64 = AtomicU64::new(0);

pub fn log_t1_material_depth_summary() {
    let calls = T1_PS_DEPTH_CALLS.load(Ordering::Relaxed);
    if calls > 0 {
        safety::log_line(&format!(
            "[T1_PS_MATERIAL_DEPTH] summary: total_calls={calls} (native PS_T1MaterialDepth -> pure DSV, 0 companions, 0 depth_blits)"
        ));
    }
}

fn t1_material_depth_pipe(g: &device::NativeGpu) -> Option<&'static Mutex<T1MaterialDepthPipe>> {
    T1_MAT_DEPTH_PIPE
        .get_or_init(|| {
            let ps_dxil = crate::pipeline::g6pr_t1_ps()?;
            let param = D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 4,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            };
            let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: 1,
                pParameters: &param,
                NumStaticSamplers: 0,
                pStaticSamplers: std::ptr::null(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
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
            Some(Mutex::new(T1MaterialDepthPipe {
                root_sig,
                ps_dxil,
                psos: FxHashMap::default(),
            }))
        })
        .as_ref()
}

fn create_t1_material_depth_pso(
    g: &device::NativeGpu,
    pipe: &mut T1MaterialDepthPipe,
    dsv_fmt: u32,
) -> Option<ID3D12PipelineState> {
    if let Some(p) = pipe.psos.get(&dsv_fmt) {
        return Some(p.clone());
    }
    let vs_bytes = internal_shaders::VS_DEPTH_BLIT;
    let ps_bytes = pipe.ps_dxil;
    let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(pipe.root_sig.clone())),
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
        unsafe { g.device.CreateGraphicsPipelineState(&pso_desc) };
    unsafe {
        let mut rs_drop = pso_desc.pRootSignature;
        std::mem::ManuallyDrop::drop(&mut rs_drop);
    }
    let Ok(p) = created else {
        return None;
    };
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_pso(&p);
    }
    pipe.psos.insert(dsv_fmt, p.clone());
    Some(p)
}

/// Prebuilds common DSV formats for `PS_T1MaterialDepth` during device/boot initialization
/// so 3D command-list recording triggers zero lazy `CreateGraphicsPipelineState` calls.
pub fn prebuild_common_t1_material_depth_psos() {
    let Some(g) = device::try_gpu() else { return };
    let Some(mtx) = t1_material_depth_pipe(g) else { return };
    let mut pipe = mtx.lock();
    for dsv_fmt in [45u32, 55u32, 40u32] {
        let _ = create_t1_material_depth_pso(g, &mut pipe, dsv_fmt);
    }
}

/// Build-time wrapper for `0x035da54f` (Pass 1B `CS_MaterialTilesInitial` exit):
/// 1. Transitions T1 `[0x08d41f58]` directly to `DEPTH_STENCIL_WRITE` (`0x010f`) via RAGE's tracker;
/// 2. Flushes `GraphicsSubCtx` barriers onto `[gfx_ctx + 0x127c8]`;
/// 3. Renders offline SM 6.6 `PS_T1MaterialDepth` (`DrawInstanced(3, 1, 0, 0)`) directly into
///    `[0x08d41f58]`'s native writable DSV using Pass 1B's live `HEAP0` `(GLOBAL, LOCAL)` tables.
pub unsafe fn t1_write_material_depth_ps(
    gfx_ctx: *mut u8,
    flag: u8,
    img: *mut u8,
    subres: *const c_void,
    layout: u16,
) {
    if gfx_ctx.is_null() {
        return;
    }
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let queue_bar: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const c_void, u16) =
        unsafe { std::mem::transmute(base + 0x04db_ce00) };
    unsafe { queue_bar(gfx_ctx, flag, img, subres, layout) };
    if img.is_null() {
        return;
    }
    let sub_ctx = unsafe { gfx_ctx.add(0x12780) };
    let cl_raw = unsafe { rage_lazy_open_cl(sub_ctx, false) };
    cl_flush_barriers_rage(sub_ctx, false);
    if cl_raw.is_null() {
        return;
    }
    let Some(l) = lookup_cl(cl_raw) else { return };
    if l.kind != 0 {
        return;
    }
    let Some(cl) = (unsafe { l.cl() }) else { return };
    let Some(g) = device::gpu() else { return };
    let Some(mtx) = t1_material_depth_pipe(g) else {
        panic!("G-02 T1 PS_T1MaterialDepth shader missing from cooked G6PR shaders.rpf");
    };

    let t1_rt = unsafe { *((base + 0x08d4_1f58) as *const *mut u8) };
    if t1_rt.is_null() {
        return;
    }
    let dst_dsv_ptr = unsafe { *(t1_rt.add(0x20) as *const usize) };
    if dst_dsv_ptr < 0x10000 {
        static LOG_NO_DSV: AtomicBool = AtomicBool::new(false);
        if !LOG_NO_DSV.swap(true, Ordering::Relaxed) {
            safety::log_line(&format!(
                "[T1_PS_MATERIAL_DEPTH] WARN: [0x08d41f58]+0x20 DSV handle invalid ({dst_dsv_ptr:#x})"
            ));
        }
        return;
    }
    let dst_dsv = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dst_dsv_ptr };

    let mip = ((unsafe { *t1_rt.add(0x12) } >> 1) & 0x0f) as u32;
    let raw_w = unsafe { *(img.add(0x38) as *const u16) } as u32;
    let raw_h = unsafe { *(img.add(0x3a) as *const u16) } as u32;
    let w = (raw_w >> mip).max(1);
    let h = (raw_h >> mip).max(1);
    let raw_fmt = unsafe { *img.add(0x3f) } as u32;
    let dsv_fmt = match raw_fmt {
        44 | 45 => 45u32, // D24_UNORM_S8_UINT
        53 | 55 => 55u32, // D16_UNORM
        39 | 40 => 40u32, // D32_FLOAT
        19 | 20 => 20u32, // D32_FLOAT_S8X24_UINT
        _ => 45u32,
    };

    if g.debug_enabled {
        static T1_NAMED: AtomicBool = AtomicBool::new(false);
        if !T1_NAMED.swap(true, Ordering::Relaxed) {
            let dsv_res_raw = unsafe { *(img.add(0x20) as *const *mut c_void) };
            let name = format!("T1_MaterialDepth_{w}x{h}_f{dsv_fmt}");
            crate::image::set_debug_name_for_res_ptr(dsv_res_raw, &name);
        }
    }
    if w >= 640 && h >= 360 && w != h {
        let packed = ((w as u64) << 32) | (((h as u64) & 0xFFFF) << 16) | ((dsv_fmt as u64) & 0xFFFF);
        let prev = MAIN_3D_DEPTH_LAST.swap(packed, Ordering::Relaxed);
        if prev != 0 && (prev >> 16) != (packed >> 16) {
            let r = MAIN_3D_TARGET_RESIZES.fetch_add(1, Ordering::Relaxed) + 1;
            safety::log_line(&format!(
                "WARN: Main 3D depth target resized (#{r}): {}x{} -> {w}x{h} (dsv_fmt={dsv_fmt})",
                (prev >> 32) as u32,
                ((prev >> 16) & 0xFFFF) as u32
            ));
        }
    }

    let (g_off, l_off) = {
        let st = unsafe { &*l.state.get() };
        if st.last_comp_cb0_valid {
            (st.last_comp_cb0_words[0], st.last_comp_cb0_words[1])
        } else {
            let (ok, pair) = TLS_LAST_COMP_CB0.with(|c| c.get());
            if !ok {
                static LOG_NO_CB0: AtomicBool = AtomicBool::new(false);
                if !LOG_NO_CB0.swap(true, Ordering::Relaxed) {
                    safety::log_line("[T1_PS_MATERIAL_DEPTH] WARN: missing Pass 1B cb0[0..2]");
                }
                return;
            }
            (pair[0], pair[1])
        }
    };

    let (root_sig, pso) = {
        let mut pipe = mtx.lock();
        let pso = if let Some(p) = pipe.psos.get(&dsv_fmt) {
            p.clone()
        } else {
            if crate::present::world_anchor_reached() {
                crate::pipeline::note_internal_helper_pso_created();
            }
            create_t1_material_depth_pso(g, &mut pipe, dsv_fmt).unwrap_or_else(|| {
                panic!("G-02 T1 PS_T1MaterialDepth CreateGraphicsPipelineState failed dsv_fmt={dsv_fmt}")
            })
        };
        (pipe.root_sig.clone(), pso)
    };

    let prof_t1 = if crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_begin_special(
            cl,
            &mut st.prof_pass,
            crate::profile::SpecialGpuOp::T1MaterialDepthPs,
        )
    } else {
        false
    };
    let diag_t1_op = if crate::diag_hang::enabled() {
        let seg_id = unsafe { (*l.state.get()).diag_seg_id };
        if seg_id != 0 {
            let dsv_res_raw = unsafe { *(img.add(0x20) as *const *mut c_void) };
            let op_id = crate::diag_hang::record_op(
                unsafe { l.cl4() },
                l.kind,
                seg_id,
                crate::diag_hang::OP_T1_MATERIAL_DEPTH_PS,
                None,
                None,
                dsv_res_raw as usize as u64,
                w as u64,
                h,
            );
            (seg_id, op_id)
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };

    let c0: [u32; 4] = [g_off, l_off, 0, 0];
    let vp = D3D12_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: w as f32,
        Height: h as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let sc = RECT {
        left: 0,
        top: 0,
        right: w as i32,
        bottom: h as i32,
    };
    unsafe {
        let heaps = [0x075e_7390, 0x075e_73d8].map(|rva| {
            let raw = *((base + rva) as *const *mut c_void);
            assert!(!raw.is_null(), "T1 PS_T1MaterialDepth: missing descriptor heap at {rva:#x}");
            raw
        });
        (Interface::vtable(cl).SetDescriptorHeaps)(cl.as_raw(), 2, heaps.as_ptr());
        cl.SetGraphicsRootSignature(&root_sig);
        cl.SetPipelineState(&pso);
        cl.SetGraphicsRoot32BitConstants(0, 4, c0.as_ptr().cast(), 0);
        cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        cl.RSSetViewports(&[vp]);
        cl.RSSetScissorRects(&[sc]);
        cl.OMSetRenderTargets(0, None, false, Some(&dst_dsv));
        cl.DrawInstanced(3, 1, 0, 0);
        cl.OMSetRenderTargets(0, None, false, None);
        if diag_t1_op.1 != 0 {
            crate::diag_hang::complete_op(
                l.cl4(),
                l.kind,
                diag_t1_op.0,
                crate::diag_hang::OP_T1_MATERIAL_DEPTH_PS,
                diag_t1_op.1,
            );
        }
        *gfx_ctx.add(0x12520).cast::<u64>() |= 1 << 27;
        *gfx_ctx.add(0x123fd) = 4;
        *gfx_ctx.add(0x123b0).cast::<u64>() = 0;
        *gfx_ctx.add(0x32148).cast::<u64>() = 0;
        *gfx_ctx.add(0x32150).cast::<u64>() = 0;
    }
    let st = unsafe { &mut *l.state.get() };
    st.dirty_gfx_root = true;
    st.dirty_comp_root = true;
    st.gfx_bound_valid = false;
    st.gfx_bound_rs = 0;
    st.comp_bound_valid = false;
    st.comp_bound_rs = 0;
    if prof_t1 {
        crate::profile::pass_ts_end_special(cl, &mut st.prof_pass);
    }
    TOTAL_DRAWS.fetch_add(1, Ordering::Relaxed);
    crate::profile::note_d3d_draw();

    let n = T1_PS_DEPTH_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 {
        safety::log_line(&format!(
            "[T1_PS_MATERIAL_DEPTH] first hit: dst={w}x{h} dsv_fmt={dsv_fmt} g_off={g_off:#x} l_off={l_off:#x} (pure DSV, 0 companions, 0 depth_blits)"
        ));
    }
}

// =============================================================================
// R38 / R2-07 T2: Native Full-Screen PS_DepthUpscale -> Pure D32_FLOAT DSV
// Replaces `0x025f3dda..0x025f4507` (`postfx:CS_DepthUpscale` `8785ab15` UAV pass)
// with an offline-compiled SM 6.6 Pixel Shader writing `SV_Depth` directly into
// `[0x07b97610]`'s native writable DSV (zero DepthCompanion, zero private heap).
// =============================================================================

// `T2_PS_DEPTH_UPSCALE` now loads directly from cooked `G6PR` (`pipeline::g6pr_t2_ps()`).

struct T2DepthUpscalePipe {
    root_sig: ID3D12RootSignature,
    ps_dxil: &'static [u8],
    psos: FxHashMap<u32, ID3D12PipelineState>,
}
unsafe impl Send for T2DepthUpscalePipe {}

static T2_UPSCALE_PIPE: OnceLock<Option<Mutex<T2DepthUpscalePipe>>> = OnceLock::new();
static T2_PS_UPSCALE_CALLS: AtomicU64 = AtomicU64::new(0);

pub fn log_t2_upscale_summary() {
    let calls = T2_PS_UPSCALE_CALLS.load(Ordering::Relaxed);
    if calls > 0 {
        safety::log_line(&format!(
            "[T2_PS_DEPTH_UPSCALE] summary: total_calls={calls} (native PS_DepthUpscale -> pure DSV, 0 companions)"
        ));
    }
}

fn t2_upscale_pipe(g: &device::NativeGpu) -> Option<&'static Mutex<T2DepthUpscalePipe>> {
    T2_UPSCALE_PIPE
        .get_or_init(|| {
            let (ps_dxil, s0_raw) = crate::pipeline::g6pr_t2_ps()?;
            let param = D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 4,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            };
            let rd_u32 = |off: usize| u32::from_le_bytes(s0_raw[off..off + 4].try_into().unwrap());
            let rd_f32 = |off: usize| f32::from_le_bytes(s0_raw[off..off + 4].try_into().unwrap());
            let static_samp = D3D12_STATIC_SAMPLER_DESC {
                Filter: D3D12_FILTER(rd_u32(0) as i32),
                AddressU: D3D12_TEXTURE_ADDRESS_MODE(rd_u32(4) as i32),
                AddressV: D3D12_TEXTURE_ADDRESS_MODE(rd_u32(8) as i32),
                AddressW: D3D12_TEXTURE_ADDRESS_MODE(rd_u32(12) as i32),
                MipLODBias: rd_f32(16),
                MaxAnisotropy: rd_u32(20),
                ComparisonFunc: D3D12_COMPARISON_FUNC(rd_u32(24) as i32),
                BorderColor: D3D12_STATIC_BORDER_COLOR(rd_u32(28) as i32),
                MinLOD: rd_f32(32),
                MaxLOD: rd_f32(36),
                ShaderRegister: 0,
                RegisterSpace: 0,
                ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            };
            let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
                NumParameters: 1,
                pParameters: &param,
                NumStaticSamplers: 1,
                pStaticSamplers: &static_samp,
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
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
            Some(Mutex::new(T2DepthUpscalePipe {
                root_sig,
                ps_dxil,
                psos: FxHashMap::default(),
            }))
        })
        .as_ref()
}

fn create_t2_depth_upscale_pso(
    g: &device::NativeGpu,
    pipe: &mut T2DepthUpscalePipe,
    dsv_fmt: u32,
) -> Option<ID3D12PipelineState> {
    if let Some(p) = pipe.psos.get(&dsv_fmt) {
        return Some(p.clone());
    }
    let vs_bytes = internal_shaders::VS_DEPTH_BLIT;
    let ps_bytes = pipe.ps_dxil;
    let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: std::mem::ManuallyDrop::new(Some(pipe.root_sig.clone())),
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
        unsafe { g.device.CreateGraphicsPipelineState(&pso_desc) };
    unsafe {
        let mut rs_drop = pso_desc.pRootSignature;
        std::mem::ManuallyDrop::drop(&mut rs_drop);
    }
    let Ok(p) = created else {
        return None;
    };
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_pso(&p);
    }
    pipe.psos.insert(dsv_fmt, p.clone());
    Some(p)
}

/// Prebuilds common DSV formats for `PS_DepthUpscale` (N1) during device/boot initialization
/// so 3D command-list recording triggers zero lazy `CreateGraphicsPipelineState` calls.
pub fn prebuild_common_depth_upscale_psos() {
    let Some(g) = device::try_gpu() else { return };
    let Some(mtx) = t2_upscale_pipe(g) else { return };
    let mut pipe = mtx.lock();
    for dsv_fmt in [40u32, 20u32, 45u32] {
        let _ = create_t2_depth_upscale_pso(g, &mut pipe, dsv_fmt);
    }
}

/// Native full-screen `PS_DepthUpscale` pass replacing `0x025f3dda..0x025f4507`.
/// Directly renders `SV_Depth` into `[0x07b97610]`'s pure native `D32_FLOAT` DSV.
pub unsafe fn t2_depth_upscale_ps(src_img: *mut u8, dst_rt: *mut u8, gfx_ctx: *mut u8) {
    if src_img.is_null() || dst_rt.is_null() || gfx_ctx.is_null() {
        return;
    }
    let dst_img = unsafe { *(dst_rt.add(0x08) as *const *mut u8) };
    if dst_img.is_null() {
        return;
    }
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let Some(g) = device::gpu() else { return };
    let Some(mtx) = t2_upscale_pipe(g) else {
        panic!("R38 T2 PS_DepthUpscale shader missing from cooked G6PR shaders.rpf");
    };

    // 1. Transition src_img -> SHADER_RESOURCE (0x103) and dst_img -> DEPTH_STENCIL_WRITE (0x10f)
    //    via RAGE's own Enhanced Barrier tracker (leaves dst_img in 0x10f matching original 0x025f4502!).
    let pool_cnt = unsafe { *((base + 0x0a94_3ab8) as *const u16) };
    let queue_bar: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const c_void, u16) =
        unsafe { std::mem::transmute(base + 0x04db_ce00) };
    let all_sub: [u32; 2] = [0xFFFF_FFFF, 0x0000_FFFF];
    let src_pid = unsafe { *(src_img.add(0x12) as *const u16) };
    if src_pid.wrapping_sub(1) < pool_cnt {
        unsafe {
            *gfx_ctx.add(0x121a4) = 1;
            queue_bar(gfx_ctx, 0, src_img, all_sub.as_ptr().cast(), 0x0103);
        }
    }
    let dst_pid = unsafe { *(dst_img.add(0x12) as *const u16) };
    if dst_pid.wrapping_sub(1) < pool_cnt {
        unsafe {
            *gfx_ctx.add(0x121a4) = 1;
            queue_bar(gfx_ctx, 0, dst_img, all_sub.as_ptr().cast(), 0x010f);
        }
    }

    let sub_ctx = unsafe { gfx_ctx.add(0x12780) };
    let cl_raw = unsafe { rage_lazy_open_cl(sub_ctx, false) };
    cl_flush_barriers_rage(sub_ctx, false);
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl) = (unsafe { l.cl() }) else { return };

    // 2. Resolve src depth SRV slot in RAGE's global HEAP0 & dst native writable DSV handle.
    let src_srv_obj = unsafe { *(src_img.add(0x28) as *const *const u8) };
    if src_srv_obj.is_null() {
        static LOG_NO_SRV: AtomicBool = AtomicBool::new(false);
        if !LOG_NO_SRV.swap(true, Ordering::Relaxed) {
            safety::log_line("[T2_PS_DEPTH_UPSCALE] WARN: src_img+0x28 SRV is null");
        }
        return;
    }
    let src_cpu_h = unsafe { *(src_srv_obj.add(0x18) as *const u64) };
    let Some(src_slot) = descriptors::persistent_srv_slot(src_cpu_h) else {
        static LOG_NO_SLOT: AtomicBool = AtomicBool::new(false);
        if !LOG_NO_SLOT.swap(true, Ordering::Relaxed) {
            safety::log_line(&format!(
                "[T2_PS_DEPTH_UPSCALE] WARN: persistent_srv_slot({src_cpu_h:#x}) returned None"
            ));
        }
        return;
    };
    let dst_dsv_ptr = unsafe { *(dst_rt.add(0x20) as *const usize) };
    if dst_dsv_ptr < 0x10000 {
        static LOG_NO_DSV: AtomicBool = AtomicBool::new(false);
        if !LOG_NO_DSV.swap(true, Ordering::Relaxed) {
            safety::log_line(&format!(
                "[T2_PS_DEPTH_UPSCALE] WARN: dst_rt+0x20 DSV handle invalid ({dst_dsv_ptr:#x})"
            ));
        }
        return;
    }
    let dst_dsv = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dst_dsv_ptr };

    let mip = ((unsafe { *dst_rt.add(0x12) } >> 1) & 0x0f) as u32;
    let raw_w = unsafe { *(dst_img.add(0x38) as *const u16) } as u32;
    let raw_h = unsafe { *(dst_img.add(0x3a) as *const u16) } as u32;
    let dst_w = (raw_w >> mip).max(1);
    let dst_h = (raw_h >> mip).max(1);
    if g.debug_enabled {
        static T2_NAMED: AtomicBool = AtomicBool::new(false);
        if !T2_NAMED.swap(true, Ordering::Relaxed) {
            let dst_res_ptr = unsafe { *(dst_img.add(0x20) as *const *mut c_void) };
            let name = format!("T2_DepthUpscale_{dst_w}x{dst_h}_D32F");
            crate::image::set_debug_name_for_res_ptr(dst_res_ptr, &name);
        }
    }
    let raw_fmt = unsafe { *dst_img.add(0x3f) } as u32;
    let dsv_fmt = match raw_fmt {
        39 | 40 => 40u32, // D32_FLOAT
        44 | 45 => 45u32, // D24_UNORM_S8_UINT
        19 | 20 => 20u32, // D32_FLOAT_S8X24_UINT
        53 | 55 => 55u32, // D16_UNORM
        _ => 40u32,
    };

    // 3. Get or build cached native Graphics PSO (once per dsv_fmt).
    let (root_sig, pso) = {
        let mut pipe = mtx.lock();
        let pso = if let Some(p) = pipe.psos.get(&dsv_fmt) {
            p.clone()
        } else {
            if crate::present::world_anchor_reached() {
                crate::pipeline::note_internal_helper_pso_created();
            }
            create_t2_depth_upscale_pso(g, &mut pipe, dsv_fmt).unwrap_or_else(|| {
                panic!("R38 T2 PS_DepthUpscale CreateGraphicsPipelineState failed dsv_fmt={dsv_fmt}")
            })
        };
        (pipe.root_sig.clone(), pso)
    };

    // 4. Record native DrawInstanced(3, 1, 0, 0) using RAGE's own global HEAP0.
    let c0: [u32; 4] = [
        src_slot,
        (1.0f32 / dst_w as f32).to_bits(),
        (1.0f32 / dst_h as f32).to_bits(),
        0,
    ];
    let vp = D3D12_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: dst_w as f32,
        Height: dst_h as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let sc = RECT {
        left: 0,
        top: 0,
        right: dst_w as i32,
        bottom: dst_h as i32,
    };
    unsafe {
        let heaps = [0x075e_7390, 0x075e_73d8].map(|rva| {
            let raw = *((base + rva) as *const *mut c_void);
            assert!(!raw.is_null(), "T2 PS_DepthUpscale: missing descriptor heap at {rva:#x}");
            raw
        });
        (Interface::vtable(cl).SetDescriptorHeaps)(cl.as_raw(), 2, heaps.as_ptr());
        cl.SetGraphicsRootSignature(&root_sig);
        cl.SetPipelineState(&pso);
        cl.SetGraphicsRoot32BitConstants(0, 4, c0.as_ptr().cast(), 0);
        cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        cl.RSSetViewports(&[vp]);
        cl.RSSetScissorRects(&[sc]);
        cl.OMSetRenderTargets(0, None, false, Some(&dst_dsv));
        cl.DrawInstanced(3, 1, 0, 0);
        cl.OMSetRenderTargets(0, None, false, None);
        *gfx_ctx.add(0x12520).cast::<u64>() |= 1 << 27;
        *gfx_ctx.add(0x123fd) = 4;
        *gfx_ctx.add(0x123b0).cast::<u64>() = 0;
        *gfx_ctx.add(0x32148).cast::<u64>() = 0;
        *gfx_ctx.add(0x32150).cast::<u64>() = 0;
    }
    let st = unsafe { &mut *l.state.get() };
    st.dirty_gfx_root = true;
    st.gfx_bound_valid = false;
    st.gfx_bound_rs = 0;
    TOTAL_DRAWS.fetch_add(1, Ordering::Relaxed);
    crate::profile::note_d3d_draw();

    let n = T2_PS_UPSCALE_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 {
        let src_w = unsafe { *(src_img.add(0x38) as *const u16) };
        let src_h = unsafe { *(src_img.add(0x3a) as *const u16) };
        safety::log_line(&format!(
            "[T2_PS_DEPTH_UPSCALE] first hit: src={src_w}x{src_h} (HEAP0 slot={src_slot}) -> dst={dst_w}x{dst_h} dsv_fmt={dsv_fmt} (pure DSV, 0 companions)"
        ));
    }
}

/// Replaces `0x028f1e70` (`TAA2` scale init): locks native 1:1 (`1.0f`) by default, or honors
/// default-OFF `GTA6_SCALING_MODE` / `GTA6_RENDER_SCALE` / `GTA6_DIAG_RENDER_SCALE_PCT`.
pub unsafe fn taa2_init_scale(taa2_obj: *mut u8) {
    if taa2_obj.is_null() {
        return;
    }
    let cfg = crate::fsr::render_scale_config();
    unsafe {
        *(taa2_obj.add(0x90) as *mut u32) = cfg.scale.to_bits();
        *(taa2_obj.add(0x94) as *mut u32) = 1.0f32.to_bits();
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_cl_clear_rtv(
    cl_raw: *mut c_void,
    rtv: u64,
    color: *const [f32; 4],
    num_rects: u32,
    rects: *const RECT,
) {
    if color.is_null() || rtv < 0x10000 {
        return;
    }
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl) = (unsafe { l.cl() }) else {
        return;
    };
    let nh = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv as usize };
    let rs = if num_rects > 0 && !rects.is_null() {
        Some(unsafe { std::slice::from_raw_parts(rects, num_rects as usize) })
    } else {
        None
    };
    if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_before_clear(cl, &mut st.prof_pass);
    }
    if crate::diag_gpu_audit::enabled() {
        l.audit_had_op_since_bar.store(true, Ordering::Relaxed);
        l.audit_ops.fetch_add(1, Ordering::Relaxed);
    }
    if crate::diag_shader_capture::enabled() {
        let st = unsafe { &mut *l.state.get() };
        if let Some(cap) = st.diag_gfx_cap.take() {
            crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, cap);
        }
    }
    unsafe { cl.ClearRenderTargetView(nh, &*color, rs) };
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_cl_clear_dsv(
    cl_raw: *mut c_void,
    dsv: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    num_rects: u32,
    rects: *const RECT,
) {
    if dsv < 0x10000 {
        return;
    }
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl) = (unsafe { l.cl() }) else {
        return;
    };
    let nh = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: dsv as usize };
    let rs = if num_rects > 0 && !rects.is_null() {
        Some(unsafe { std::slice::from_raw_parts(rects, num_rects as usize) })
    } else {
        None
    };
    if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_before_clear(cl, &mut st.prof_pass);
    }
    if crate::diag_gpu_audit::enabled() {
        l.audit_had_op_since_bar.store(true, Ordering::Relaxed);
        l.audit_ops.fetch_add(1, Ordering::Relaxed);
    }
    if crate::diag_shader_capture::enabled() {
        let st = unsafe { &mut *l.state.get() };
        if let Some(cap) = st.diag_gfx_cap.take() {
            crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, cap);
        }
    }
    unsafe {
        cl.ClearDepthStencilView(nh, D3D12_CLEAR_FLAGS(flags as i32), depth, stencil, rs);
    }
}

const _: () = {
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, DrawInstanced) == 0x60);
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList_Vtbl, DrawIndexedInstanced) == 0x68);
    assert!(std::mem::offset_of!(ID3D12GraphicsCommandList6_Vtbl, DispatchMesh) == 0x278);
};

#[cold]
#[inline(never)]
fn diag_inspect_gfx_draw_depth_bounds(
    l: &NativeClState,
    cl_raw: usize,
    is_mesh: bool,
    is_indirect: bool,
) {
    let st = unsafe { &mut *l.state.get() };
    let ctx = st.diag_gfx_ctx as *const u8;
    if ctx.is_null() {
        crate::pipeline::diag_on_3d_gfx_draw_missing_ctx();
        return;
    }
    // Disassembled RAGE `FlushDrawState` (`0x0003276b` / `0x00033317..0x00033390`):
    // - `[gfx_ctx + 0x32148]`: currently bound `ID3D12PipelineState*`
    // - `[gfx_ctx + 0x1236e]`: DepthStencilState index (`u16`)
    // - `[gfx_ctx + 0x12370]`: requested `(DepthMin, DepthMax)` (`f32, f32`)
    // - `[gfx_ctx + 0x123f0]`: last `(DepthMin, DepthMax)` passed to `OMSetDepthBounds` (`0x00033390`)
    // - `[gfx_ctx + 0x12338]`: active `D3D12_VIEWPORT` (`Width` at +8, `Height` at +12)
    let (bound_pso, ds_idx, req_min, req_max, db_min, db_max, vp_w, vp_h) = unsafe {
        let pso = *ctx.add(0x32148).cast::<usize>();
        let ds_i = *ctx.add(0x1236e).cast::<u16>();
        let rmin = *ctx.add(0x12370).cast::<f32>();
        let rmax = *ctx.add(0x12374).cast::<f32>();
        let dmin = *ctx.add(0x123f0).cast::<f32>();
        let dmax = *ctx.add(0x123f4).cast::<f32>();
        let vp = &*ctx.add(0x12338).cast::<D3D12_VIEWPORT>();
        (pso, ds_i, rmin, rmax, dmin, dmax, vp.Width, vp.Height)
    };
    let (is_db_pso, is_nondefault_bounds) = crate::pipeline::diag_on_3d_gfx_draw(
        cl_raw,
        bound_pso,
        st.gfx_prog_hash,
        is_mesh,
        is_indirect,
        db_min,
        db_max,
        req_min,
        req_max,
        ds_idx,
        vp_w,
        vp_h,
        st.diag_rtv_cnt,
        st.diag_has_dsv,
        st.diag_rt_epoch,
    );
    if is_db_pso {
        st.diag_db_draws = st.diag_db_draws.saturating_add(1);
        if is_nondefault_bounds {
            st.diag_db_nondefault_draws = st.diag_db_nondefault_draws.saturating_add(1);
        }
    }
}

#[cold]
#[inline(never)]
fn diag_inspect_gfx_draw_topo(
    l: &NativeClState,
    is_mesh: bool,
    is_indirect: bool,
) {
    let post_anchor = crate::present::world_anchor_reached();
    let st = unsafe { &*l.state.get() };
    let ctx = st.diag_gfx_ctx as *const u8;
    if ctx.is_null() {
        crate::pipeline::diag_on_gfx_draw_topo_missing_ctx(post_anchor, is_mesh, is_indirect);
        return;
    }
    let (bound_pso, desired_ia, bound_ia) = unsafe {
        let pso = *ctx.add(0x32148).cast::<usize>();
        let des = *ctx.add(0x1237d);
        let bnd = *ctx.add(0x123fd);
        (pso, des, bnd)
    };
    crate::pipeline::diag_on_gfx_draw_topo(
        bound_pso,
        desired_ia,
        bound_ia,
        st.gfx_prog_hash,
        is_mesh,
        is_indirect,
        post_anchor,
    );
}

// The EXE owns the draw/mesh arguments. Its mesh tail call borrows the queried
// CL6 interface, which need not have the same COM address as the base CL.
#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_bind_graphics(cl_raw: *mut c_void, mesh: u32) -> *mut c_void {
    let l = lookup_cl(cl_raw).unwrap_or_else(|| panic!("graphics: unknown CL {cl_raw:p} mesh={mesh}"));
    flush_bindings(l, false);
    let cl = unsafe { l.cl() }.expect("graphics: lost active command list");
    if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        let ghash = st.gfx_prog_hash;
        crate::profile::pass_ts_before_gfx(cl, &mut st.prof_pass, ghash, mesh != 0);
    }
    if crate::diag_gpu_audit::enabled() {
        l.audit_had_op_since_bar.store(true, Ordering::Relaxed);
        l.audit_ops.fetch_add(1, Ordering::Relaxed);
    }
    if safety::diag_depth_bounds_enabled() && crate::present::world_anchor_reached() {
        diag_inspect_gfx_draw_depth_bounds(l, cl_raw as usize, mesh != 0, false);
    }
    if safety::diag_topo_audit_enabled() {
        diag_inspect_gfx_draw_topo(l, mesh != 0, false);
    }
    if crate::diag_shader_capture::enabled() {
        let st = unsafe { &mut *l.state.get() };
        if let Some(cap) = st.diag_gfx_cap.take() {
            crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, cap);
        }
        if mesh == 0 || crate::diag_shader_capture::gfx_mesh_enabled() {
            st.diag_gfx_cap = crate::diag_shader_capture::before_gfx_draw(
                cl,
                unsafe { l.cl7() },
                st.diag_gfx_ctx,
                st.gfx_prog_hash,
                &st.gfx.words,
                &st.gfx_srv_slots,
                &st.gfx_table_counts,
                st.diag_rtv_cnt,
                st.diag_has_dsv,
            );
        }
    }
    if mesh != 0 {
        unsafe { (*l.state.get()).cl_mesh_dispatches += 1 };
        crate::profile::note_d3d_mesh_dispatch();
        unsafe { l.cl6() }.unwrap_or_else(|| panic!("graphics: CL6 unavailable for {cl_raw:p}")).as_raw()
    } else {
        unsafe { (*l.state.get()).cl_draws += 1 };
        crate::profile::note_d3d_draw();
        cl.as_raw()
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_cl_dispatch(cl_raw: *mut c_void, x: u32, y: u32, z: u32) {
    let l = lookup_cl(cl_raw).unwrap_or_else(|| panic!("dispatch: unknown CL {cl_raw:p} groups=({x},{y},{z})"));
    flush_bindings(l, true);
    let cl = unsafe { l.cl() }.expect("dispatch: lost active command list");
    crate::profile::note_d3d_dispatch();
    let (cs_key, is_rt) = {
        let st = unsafe { &mut *l.state.get() };
        st.cl_dispatches += 1;
        let has_rtas = st.comp_srv_slots.iter().any(|&s| s != 0xFF && (224..240).contains(&s));
        if has_rtas {
            st.cl_rt_dispatches += 1;
        }
        (prog_hash_key16(st.comp_prog_hash), has_rtas)
    };
    let gi_open = if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_before_compute(
            cl,
            &mut st.prof_pass,
            &cs_key,
            is_rt,
            false,
            x,
            y,
            z,
        )
    } else {
        false
    };
    // DIAG-ONLY (GTA6_DIAG_AR=1, default OFF): AR self-time start, right before the
    // Dispatch and after flush_bindings. Single `enabled()` load when off.
    let mut diag_ar_grp: Option<u32> = None;
    if crate::diag_ar::enabled() {
        diag_ar_grp = crate::diag_ar::begin(cl, &cs_key, l.kind);
    }
    if crate::diag_hair_tick::enabled() {
        let st = unsafe { &*l.state.get() };
        let cb1 = [st.comp.words[4], st.comp.words[5], st.comp.words[6], st.comp.words[7]];
        crate::diag_hair_tick::note_compute_dispatch(
            st.comp_prog_hash,
            cb1,
            x,
            false,
            st.diag_comp_slot22_state,
        );
    }
    let diag_disp_op = if crate::diag_hang::enabled() {
        let seg_id = unsafe { (*l.state.get()).diag_seg_id };
        if seg_id != 0 {
            let op_id = crate::diag_hang::record_op(
                unsafe { l.cl4() },
                l.kind,
                seg_id,
                crate::diag_hang::OP_DISPATCH,
                Some((2, cs_key)),
                None,
                x as u64,
                y as u64,
                z,
            );
            (seg_id, op_id)
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };
    if crate::diag_gpu_audit::enabled() {
        l.audit_had_op_since_bar.store(true, Ordering::Relaxed);
        l.audit_ops.fetch_add(1, Ordering::Relaxed);
    }
    let diag_cap = if crate::diag_shader_capture::enabled() {
        let st = unsafe { &mut *l.state.get() };
        if let Some(gcap) = st.diag_gfx_cap.take() {
            crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, gcap);
        }
        crate::diag_shader_capture::before_compute_dispatch(
            cl,
            unsafe { l.cl7() },
            l.kind as u8,
            st.comp_prog_hash,
            &st.comp.words,
            &st.comp_srv_slots,
            &st.comp_table_counts,
            [x, y, z],
            None,
        )
    } else {
        None
    };
    unsafe { cl.Dispatch(x, y, z) };
    if diag_disp_op.1 != 0 && (is_rt || crate::diag_hang::strict_op_eop_enabled()) {
        crate::diag_hang::complete_op(
            unsafe { l.cl4() },
            l.kind,
            diag_disp_op.0,
            crate::diag_hang::OP_DISPATCH,
            diag_disp_op.1,
        );
    }
    if let Some(cap) = diag_cap {
        crate::diag_shader_capture::after_compute_dispatch(cl, unsafe { l.cl7() }, cap);
    }
    if l.kind == 0 && crate::pc_settings::specular_aa_enabled() {
        let (is_fixup, ud1_bytes, comp_ctx_raw) = {
            let st = unsafe { &*l.state.get() };
            (st.comp_is_gbuf_fixup, st.comp.words[1], st.comp_ctx_raw)
        };
        if is_fixup
            && unsafe {
                crate::specular_aa::run_after_gbuf_fixup(cl, l.cl7(), ud1_bytes, x, y)
            }
        {
            // Invalidate RAGE's cached active PSO (`+0x32148`) and Compute RS (`+0x32150`)
            // identically to `write_companion_depth_to_dsv` (`cmdlist.rs:2803-2804`) and
            // `T2_PS_DEPTH_UPSCALE` (`cmdlist.rs:3317-3318`), plus mark compute root dirty.
            unsafe {
                if comp_ctx_raw != 0 {
                    let ctx = comp_ctx_raw as *mut u8;
                    *ctx.add(0x32148).cast::<u64>() = 0;
                    *ctx.add(0x32150).cast::<u64>() = 0;
                }
                let st = &mut *l.state.get();
                st.dirty_comp_root = true;
                st.comp_bound_valid = false;
                st.comp_bound_rs = 0;
            }
        }
    }
    if gi_open {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_after_gi_dispatch(cl, &mut st.prof_pass);
    }
    if crate::diag_ar::enabled() {
        if let Some(grp) = diag_ar_grp {
            crate::diag_ar::end(cl, grp);
            let st = unsafe { &mut *l.state.get() };
            st.diag_ar_tail = Some(grp);
            crate::diag_ar::note(grp, l.kind, "D", x, y, z, 0);
        }
    }
}

#[inline]
fn ei_any_diag_enabled() -> bool {
    static ANY: OnceLock<bool> = OnceLock::new();
    *ANY.get_or_init(|| {
        crate::diag_hair_tick::enabled()
            || safety::diag_depth_bounds_enabled()
            || safety::diag_topo_audit_enabled()
            || crate::diag_hang::enabled()
            || crate::diag_ar::enabled()
            || crate::diag_gpu_audit::enabled()
            || crate::diag_shader_capture::enabled()
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_cl_exec_indirect(
    cl_raw: *mut c_void,
    sig: *mut c_void,
    max_cnt: u32,
    arg_buf: *mut c_void,
    arg_off: u64,
    cnt_buf: *mut c_void,
    cnt_off: u64,
) {
    if max_cnt == 0 {
        return;
    }
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(native_sig) =
        (unsafe { <ID3D12CommandSignature as Interface>::from_raw_borrowed(&sig) })
    else {
        return;
    };
    let Some(arg_res) = (unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&arg_buf) })
    else {
        return;
    };
    let sig_raw = sig as usize;
    let arg_raw = arg_buf as usize;
    let cur_gen = crate::buffer::destroy_gen();

    let (is_compute, stride, arg_cap, arg_base_va) = {
        let st = unsafe { &mut *l.state.get() };
        let (is_compute, stride) = if sig_raw == st.last_ei_sig && st.last_ei_stride != 0 {
            (st.last_ei_is_compute, st.last_ei_stride)
        } else {
            let Some((ic, s)) = lookup_cmd_sig_meta(sig) else {
                return;
            };
            if s == 0 {
                return;
            }
            st.last_ei_sig = sig_raw;
            st.last_ei_is_compute = ic;
            st.last_ei_stride = s;
            (ic, s)
        };
        let (arg_cap, arg_base_va) = if arg_raw == st.last_ei_argbuf
            && cur_gen == st.last_ei_argbuf_gen
            && (!is_compute || st.last_ei_argbuf_va != 0)
        {
            (st.last_ei_argbuf_cap, st.last_ei_argbuf_va)
        } else {
            let (cap, va) = res_width_and_va_cached(arg_raw, arg_res, is_compute);
            st.last_ei_argbuf = arg_raw;
            st.last_ei_argbuf_cap = cap;
            st.last_ei_argbuf_va = va;
            st.last_ei_argbuf_gen = cur_gen;
            (cap, va)
        };
        (is_compute, stride, arg_cap, arg_base_va)
    };
    if arg_off.saturating_add(stride as u64) > arg_cap {
        return;
    }
    let safe_max_cnt = if max_cnt == 1 {
        1
    } else {
        max_cnt.min(((arg_cap - arg_off) / (stride as u64)).min(u32::MAX as u64) as u32)
    };
    if safe_max_cnt == 0 {
        return;
    }
    let cnt_res: Option<&ID3D12Resource> = if cnt_buf.is_null() {
        None
    } else {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&cnt_buf) }.filter(|cr| {
            let (ccap, _) = res_width_and_va_cached(cnt_buf as usize, cr, false);
            cnt_off.saturating_add(4) <= ccap
        })
    };

    let prof_win = crate::profile::in_window();
    let pass_ts_on = crate::profile::pass_ts_active();
    let any_diag = ei_any_diag_enabled();
    let mut is_rt = false;
    let mut cs_key = [0u8; 16];
    let (ei_arg_slot_va, was_dirty_comp) = if is_compute {
        let va = arg_base_va.saturating_add(arg_off & !0x1F);
        let st = unsafe { &mut *l.state.get() };
        st.ei_arg_slot_va = va;
        if prof_win || pass_ts_on || any_diag {
            cs_key = prog_hash_key16(st.comp_prog_hash);
        }
        if st.comp_srv_slots.iter().any(|&s| s != 0xFF && (224..240).contains(&s)) {
            is_rt = true;
            st.cl_rt_dispatches += 1;
        }
        (va, st.dirty_comp_root)
    } else {
        (0, false)
    };

    flush_bindings(l, is_compute);
    let Some(cl) = (unsafe { l.cl() }) else { return };
    if is_compute && ei_arg_slot_va != 0 && !was_dirty_comp {
        let st = unsafe { &mut *l.state.get() };
        let force_full = no_root_dedup_enabled();
        for (i, &slot) in st.comp_srv_slots.iter().enumerate() {
            if slot == 0xFF {
                break;
            }
            if slot == 244 && (force_full || !st.comp_bound_valid || st.comp_bound_srv_va[i] != ei_arg_slot_va) {
                unsafe { cl.SetComputeRootShaderResourceView(1 + i as u32, ei_arg_slot_va) };
                st.comp_bound_srv_va[i] = ei_arg_slot_va;
            }
        }
    }
    if is_compute {
        unsafe { (*l.state.get()).cl_dispatches += 1 };
    } else {
        unsafe { (*l.state.get()).cl_draws += 1 };
    }

    // Normal gameplay fast path (`PROF=0`, no on-demand pass burst, all diagnostic flags OFF):
    if !prof_win && !pass_ts_on && !any_diag {
        unsafe {
            cl.ExecuteIndirect(
                native_sig,
                safe_max_cnt,
                arg_res,
                arg_off,
                cnt_res,
                cnt_off,
            );
        }
        return;
    }

    if prof_win {
        crate::profile::note_d3d_exec_indirect_detail(safe_max_cnt, is_compute, cnt_res.is_some());
        if is_compute {
            crate::profile::note_d3d_dispatch();
        }
    }
    if any_diag {
        if is_compute {
            if crate::diag_hair_tick::enabled() {
                let st = unsafe { &*l.state.get() };
                let cb1 = [st.comp.words[4], st.comp.words[5], st.comp.words[6], st.comp.words[7]];
                crate::diag_hair_tick::note_compute_dispatch(
                    st.comp_prog_hash,
                    cb1,
                    safe_max_cnt,
                    true,
                    st.diag_comp_slot22_state,
                );
            }
        } else {
            if safety::diag_depth_bounds_enabled() && crate::present::world_anchor_reached() {
                diag_inspect_gfx_draw_depth_bounds(l, cl_raw as usize, false, true);
            }
            if safety::diag_topo_audit_enabled() {
                diag_inspect_gfx_draw_topo(l, false, true);
            }
        }
    }
    let gi_open = if l.kind != 3 && pass_ts_on {
        let st = unsafe { &mut *l.state.get() };
        if is_compute {
            crate::profile::pass_ts_before_compute(
                cl,
                &mut st.prof_pass,
                &cs_key,
                is_rt,
                true,
                safe_max_cnt,
                0,
                0,
            )
        } else {
            let ghash = st.gfx_prog_hash;
            crate::profile::pass_ts_before_gfx(
                cl,
                &mut st.prof_pass,
                ghash,
                false,
            );
            false
        }
    } else {
        false
    };
    let mut diag_ar_grp: Option<u32> = None;
    let mut diag_ei_op: (u32, u32, u32) = (0, 0, 0);
    if any_diag {
        if crate::diag_hang::enabled() {
            let seg_id = unsafe { (*l.state.get()).diag_seg_id };
            if seg_id != 0 {
                let (sh0, sh1) = {
                    let h = if is_compute {
                        unsafe { (*l.state.get()).comp_prog_hash }
                    } else {
                        unsafe { (*l.state.get()).gfx_prog_hash }
                    };
                    if h != 0 {
                        (Some((if is_compute { 2u8 } else { 0u8 }, prog_hash_key16(h))), None)
                    } else {
                        (None, None)
                    }
                };
                let ei_kind = if is_compute {
                    crate::diag_hang::OP_EXEC_INDIRECT_COMP
                } else {
                    crate::diag_hang::OP_EXEC_INDIRECT_GFX
                };
                let op_id = crate::diag_hang::record_op(
                    unsafe { l.cl4() },
                    l.kind,
                    seg_id,
                    ei_kind,
                    sh0,
                    sh1,
                    safe_max_cnt as u64,
                    arg_off,
                    u32::from(!cnt_buf.is_null()),
                );
                diag_ei_op = (seg_id, ei_kind, op_id);
            }
        }
        if is_compute && crate::diag_ar::enabled() {
            diag_ar_grp = crate::diag_ar::begin(cl, &cs_key, l.kind);
        }
        if crate::diag_gpu_audit::enabled() {
            l.audit_had_op_since_bar.store(true, Ordering::Relaxed);
            l.audit_ops.fetch_add(1, Ordering::Relaxed);
        }
    }
    let diag_cap = if crate::diag_shader_capture::enabled() {
        let st = unsafe { &mut *l.state.get() };
        if let Some(gcap) = st.diag_gfx_cap.take() {
            crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, gcap);
        }
        if is_compute {
            crate::diag_shader_capture::before_compute_dispatch(
                cl,
                unsafe { l.cl7() },
                l.kind as u8,
                st.comp_prog_hash,
                &st.comp.words,
                &st.comp_srv_slots,
                &st.comp_table_counts,
                [safe_max_cnt, 1, 1],
                Some(crate::diag_shader_capture::EiCaptureArgs {
                    arg_res,
                    arg_off,
                    max_cnt: safe_max_cnt,
                    stride,
                    cnt_res,
                    cnt_off,
                }),
            )
        } else {
            None
        }
    } else {
        None
    };
    unsafe {
        cl.ExecuteIndirect(
            native_sig,
            safe_max_cnt,
            arg_res,
            arg_off,
            cnt_res,
            cnt_off,
        );
    }
    if diag_ei_op.2 != 0 && ((is_compute && is_rt) || crate::diag_hang::strict_op_eop_enabled()) {
        crate::diag_hang::complete_op(
            unsafe { l.cl4() },
            l.kind,
            diag_ei_op.0,
            diag_ei_op.1,
            diag_ei_op.2,
        );
    }
    if let Some(cap) = diag_cap {
        crate::diag_shader_capture::after_compute_dispatch(cl, unsafe { l.cl7() }, cap);
    }
    if gi_open {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_after_gi_dispatch(cl, &mut st.prof_pass);
    }
    if any_diag && crate::diag_ar::enabled() {
        if let Some(grp) = diag_ar_grp {
            crate::diag_ar::end(cl, grp);
            let st = unsafe { &mut *l.state.get() };
            st.diag_ar_tail = Some(grp);
            crate::diag_ar::note(grp, l.kind, "EI", 0, 0, 0, safe_max_cnt);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_cl_barrier(
    cl_raw: *mut c_void,
    count: u32,
    barriers: *const D3D12_RESOURCE_BARRIER,
) {
    if count == 0 || barriers.is_null() {
        return;
    }
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl) = (unsafe { l.cl() }) else { return };
    let bs = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
    TOTAL_TRANSITIONS.fetch_add(count as u64, Ordering::Relaxed);
    crate::profile::note_d3d_barrier(count as u64);
    if crate::diag_gpu_audit::enabled() {
        l.audit_barriers.fetch_add(count, Ordering::Relaxed);
        crate::diag_gpu_audit::note_legacy_barriers(l.kind == 2, bs);
    }
    if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_on_barrier_if_rtas(cl, &mut st.prof_pass);
    }
    if crate::diag_shader_capture::enabled() {
        let st = unsafe { &mut *l.state.get() };
        if let Some(cap) = st.diag_gfx_cap.take() {
            crate::diag_shader_capture::after_gfx_draw(cl, unsafe { l.cl7() }, cap);
        }
    }
    unsafe { cl.ResourceBarrier(bs) };
}

/// Replaces `0x02482b16..0x02482b37` inside `0x02482ae0` (`sga::CommandContext::WriteTimestamp`):
/// emits real native PC D3D12 GPU timestamp `EndQuery` + `ResolveQueryData` directly into the
/// persistent-mapped `READBACK` buffer owned by `sga::QueryHeap` (`kind == 2`).
#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_write_timestamp(
    cl_raw: *mut c_void,
    qh: *mut c_void,
    query_idx: u32,
) {
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl) = (unsafe { l.cl() }) else { return };
    let Some((heap, rb, rb_off, count)) = crate::buffer::lookup_ts_query_heap(qh as usize) else {
        return;
    };
    if query_idx >= count {
        return;
    }
    if crate::diag_gpu_audit::enabled() {
        crate::diag_gpu_audit::note_game_write_ts();
    }
    unsafe {
        cl.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, query_idx);
        cl.ResolveQueryData(
            &heap,
            D3D12_QUERY_TYPE_TIMESTAMP,
            query_idx,
            1,
            &rb,
            rb_off.saturating_add((query_idx as u64) * 8),
        );
    }
}

// =============================================================================
// Build-Time GPU-to-CPU Readback `CopyTextureRegion` Writer Helpers
// =============================================================================

std::thread_local! {
    /// Scoped active device context (`[comp_ctx + 0x08]`) for `0x01491040 -> 0x01491050`
    /// (`water_query_step`), consumed at `0x014917a4` (`water_query_post_dispatch`) right after
    /// `0x01491782: call [rax + 0x160]` dispatches onto that exact context.
    static WATER_QUERY_ACTIVE_CTX: std::cell::Cell<*mut u8> = const { std::cell::Cell::new(std::ptr::null_mut()) };
    /// Targets cleared by `0x01f91730` (`0x02623f02`, `0x02623fc1`, `0x02625fc0`) in the current
    /// `0x02623db0` Water Set B pass on `[tls + 0x12a8]`, drained at `0x02624014`.
    static WATER_SET_B_CLEARED_IMGS: std::cell::RefCell<Vec<*mut u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn unpooled_access_for_layout(
    lay: i32,
    flags: D3D12_RESOURCE_FLAGS,
    on_compute_cl: bool,
) -> (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS) {
    let allow_rt = (flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0) != 0;
    let allow_uav = (flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0) != 0;
    let deny_srv = (flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0) != 0;
    // On a `D3D12_COMMAND_LIST_TYPE_COMPUTE` command list, Direct-only sync bits in
    // `D3D12_BARRIER_SYNC_ALL_SHADING` (`PIXEL_SHADING` / `VERTEX_SHADING`) are invalid;
    // use `D3D12_BARRIER_SYNC_COMPUTE_SHADING`.
    let shading_sync = if on_compute_cl {
        D3D12_BARRIER_SYNC_COMPUTE_SHADING
    } else {
        D3D12_BARRIER_SYNC_ALL_SHADING
    };
    match lay {
        2 if allow_rt && !on_compute_cl => (
            D3D12_BARRIER_SYNC_RENDER_TARGET,
            D3D12_BARRIER_ACCESS_RENDER_TARGET,
        ),
        3 | 11 | 16 if allow_uav => (shading_sync, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS),
        4 if !on_compute_cl => (
            D3D12_BARRIER_SYNC_DEPTH_STENCIL,
            D3D12_BARRIER_ACCESS(
                D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0
                    | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0,
            ),
        ),
        5 if !on_compute_cl => (
            D3D12_BARRIER_SYNC_DEPTH_STENCIL,
            D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ,
        ),
        6 | 12 | 17 if !deny_srv => (shading_sync, D3D12_BARRIER_ACCESS_SHADER_RESOURCE),
        1 | 10 | 15 => {
            if !deny_srv {
                (
                    D3D12_BARRIER_SYNC(shading_sync.0 | D3D12_BARRIER_SYNC_COPY.0),
                    D3D12_BARRIER_ACCESS(
                        D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0
                            | D3D12_BARRIER_ACCESS_COPY_SOURCE.0,
                    ),
                )
            } else {
                (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE)
            }
        }
        7 | 13 | 18 => (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE),
        8 | 14 | 19 => (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST),
        _ => (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_ACCESS_COMMON),
    }
}

unsafe fn emit_single_tex_barrier(
    cl7: &ID3D12GraphicsCommandList7,
    res: &ID3D12Resource,
    sync_before: D3D12_BARRIER_SYNC,
    sync_after: D3D12_BARRIER_SYNC,
    acc_before: D3D12_BARRIER_ACCESS,
    acc_after: D3D12_BARRIER_ACCESS,
    lay_before: D3D12_BARRIER_LAYOUT,
    lay_after: D3D12_BARRIER_LAYOUT,
) {
    let mut tb = D3D12_TEXTURE_BARRIER {
        SyncBefore: sync_before,
        SyncAfter: sync_after,
        AccessBefore: acc_before,
        AccessAfter: acc_after,
        LayoutBefore: lay_before,
        LayoutAfter: lay_after,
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
    let grp = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_TEXTURE,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pTextureBarriers: &tb,
        },
    };
    TOTAL_ENH_BARRIERS.fetch_add(1, Ordering::Relaxed);
    crate::profile::note_d3d_barrier(1);
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_tex_barrier(res.as_raw() as usize, lay_after);
    }
    unsafe {
        cl7.Barrier(std::slice::from_ref(&grp));
        std::mem::ManuallyDrop::drop(&mut tb.pResource);
    }
}

/// Records `CopyTextureRegion` directly onto `ctx`'s OWN active command list right after `ctx`
/// wrote `src_img` (`0x04e6b0b5..0x04e6b128` / `0x05425f92..0x05425fad` context layout):
/// - `[ctx + 0x12295] == 0` (`sga::ComputeContext`, e.g. `[tls + 0x1108]`):
///   `ComputeSubCtx = ctx + 0x12300`, `RVA_CL_LAZY_COMP` (`0x02474a90`), `qflag = 0x0040`;
/// - `[ctx + 0x12295] in 1..=2` (`sga::GraphicsContext`, e.g. `[tls + 0x12a8]`):
///   `GraphicsSubCtx = ctx + 0x12780`, `RVA_CL_LAZY_GFX` (`0x00188430`), `qflag = 0x0100`.
unsafe fn record_readback_copy_into_view(
    ctx: *mut u8,
    src_img: *mut u8,
    src_res: &ID3D12Resource,
    rb: &image::NativeReadbackView,
    site: &'static str,
) {
    if ctx.is_null() || src_img.is_null() || rb.footprints.is_empty() {
        return;
    }
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let qtype = unsafe { *ctx.add(0x12295) };
    let (sub_ctx, is_comp, qflag) = match qtype {
        0 => (unsafe { ctx.add(0x12300) }, true, 0x0040u16),
        1 | 2 => (unsafe { ctx.add(0x12780) }, false, 0x0100u16),
        _ => {
            static BAD_QTYPE_LOG: AtomicU64 = AtomicU64::new(0);
            if BAD_QTYPE_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                safety::log_line(&format!(
                    "ERROR: record_readback_copy_into_view unexpected ctx queue_type={qtype} ctx={ctx:p}"
                ));
            }
            return;
        }
    };
    let pool_id = unsafe { *(src_img.add(0x12) as *const u16) };
    let pool_cnt = unsafe { *((base + 0x0a94_3ab8) as *const u16) };
    let in_pool = pool_id.wrapping_sub(1) < pool_cnt;
    if in_pool {
        unsafe {
            *ctx.add(0x121a4) = 1;
            let all_sub: [u32; 2] = [0xFFFF_FFFF, 0x0000_FFFF];
            let queue_bar: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const c_void, u16) =
                std::mem::transmute(base + 0x04db_ce00);
            queue_bar(ctx, 0, src_img, all_sub.as_ptr().cast(), qflag | 0x0018);
        }
    }
    let cl_raw = unsafe { rage_lazy_open_cl(sub_ctx, is_comp) };
    cl_flush_barriers_rage(sub_ctx, is_comp);
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl) = (unsafe { l.cl() }) else { return };
    let on_compute_cl = to_native_list_type(l.kind) == D3D12_COMMAND_LIST_TYPE_COMPUTE;

    let mut restore_unpooled: Option<(
        &ID3D12GraphicsCommandList7,
        D3D12_BARRIER_SYNC,
        D3D12_BARRIER_ACCESS,
        D3D12_BARRIER_LAYOUT,
        D3D12_BARRIER_LAYOUT,
    )> = None;

    if !in_pool {
        if let Some(cl7) = unsafe { l.cl7() } {
            let rflags = unsafe { src_res.GetDesc().Flags };
            let init_lay = D3D12_BARRIER_LAYOUT(rb.src_init_layout);
            let copy_lay = if rb.src_init_layout == 0 {
                D3D12_BARRIER_LAYOUT_COMMON
            } else {
                D3D12_BARRIER_LAYOUT_COPY_SOURCE
            };
            let (orig_sync, orig_acc) =
                unpooled_access_for_layout(rb.src_init_layout, rflags, on_compute_cl);
            unsafe {
                emit_single_tex_barrier(
                    cl7,
                    src_res,
                    orig_sync,
                    D3D12_BARRIER_SYNC_COPY,
                    orig_acc,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    init_lay,
                    copy_lay,
                );
            }
            if crate::diag_gpu_audit::enabled() {
                crate::diag_gpu_audit::note_readback_barrier();
            }
            restore_unpooled = Some((cl7, orig_sync, orig_acc, copy_lay, init_lay));
        }
    }

    let prof_rb = if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_begin_special(
            cl,
            &mut st.prof_pass,
            crate::profile::SpecialGpuOp::CpuReadbackCopy,
        )
    } else {
        false
    };
    let diag_copy_op = if crate::diag_hang::enabled() {
        let seg_id = unsafe { (*l.state.get()).diag_seg_id };
        if seg_id != 0 {
            let op_id = crate::diag_hang::record_op(
                unsafe { l.cl4() },
                l.kind,
                seg_id,
                crate::diag_hang::OP_COPY_TEX_DIRECT,
                None,
                None,
                src_res.as_raw() as usize as u64,
                rb.footprints.len() as u64,
                rb.byte_len.min(u32::MAX as u64) as u32,
            );
            (seg_id, op_id)
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };
    for (sub_idx, fp) in rb.footprints.iter().enumerate() {
        let mut dst_loc = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(rb.res.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: *fp,
            },
        };
        let mut src_loc = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(src_res.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: sub_idx as u32,
            },
        };
        crate::profile::note_d3d_game_copy_tex();
        unsafe {
            cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            std::mem::ManuallyDrop::drop(&mut dst_loc.pResource);
            std::mem::ManuallyDrop::drop(&mut src_loc.pResource);
        }
    }
    if diag_copy_op.1 != 0 {
        crate::diag_hang::complete_op(
            unsafe { l.cl4() },
            l.kind,
            diag_copy_op.0,
            crate::diag_hang::OP_COPY_TEX_DIRECT,
            diag_copy_op.1,
        );
    }
    image::note_readback_copy(rb.byte_len);
    if crate::profile::in_window() {
        let d = unsafe { src_res.GetDesc() };
        crate::profile::note_prof_readback(site, d.Width as u32, d.Height, d.Format.0 as u32, rb.byte_len);
    }
    if prof_rb {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_end_special(cl, &mut st.prof_pass);
    }

    if let Some((cl7, orig_sync, orig_acc, copy_lay, init_lay)) = restore_unpooled {
        if crate::diag_gpu_audit::enabled() {
            crate::diag_gpu_audit::note_readback_barrier();
        }
        unsafe {
            emit_single_tex_barrier(
                cl7,
                src_res,
                D3D12_BARRIER_SYNC_COPY,
                orig_sync,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                orig_acc,
                copy_lay,
                init_lay,
            );
        }
    }
}

#[inline]
unsafe fn record_image_readback_if_bound(ctx: *mut u8, img: *mut u8, site: &'static str) {
    if let Some((src_res, rb)) = image::lookup_image_readback_target(img) {
        unsafe { record_readback_copy_into_view(ctx, img, &src_res, &rb, site) };
    }
}

/// Build-time wrapper for `0x04e96470` (`ClearRTV` at `0x00501065`, `0x005010f4`, `0x02e79ea1`):
/// clears the target(s) on `gfx_ctx` and records `CopyTextureRegion` onto `gfx_ctx`'s own CL.
pub unsafe fn clear_rt_and_readback(
    gfx_ctx: *mut u8,
    count: u32,
    rts: *const *mut u8,
    a3: u64,
    a4: u8,
    a5: u8,
    a6: u8,
) {
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let orig_clear: unsafe extern "C" fn(*mut u8, u32, *const *mut u8, u64, u8, u8, u8) =
        unsafe { std::mem::transmute(base + 0x04e9_6470) };
    unsafe { orig_clear(gfx_ctx, count, rts, a3, a4, a5, a6) };
    // Match `0x04e96499..0x04e964a1`: when `count == 0` or `rts[0] == null`, `0x04e96470` returns
    // without opening or touching `gfx_ctx`.
    if gfx_ctx.is_null() || count == 0 || rts.is_null() || unsafe { (*rts).is_null() } {
        return;
    }
    for i in 0..(count.min(8) as usize) {
        let rt = unsafe { *rts.add(i) };
        if !rt.is_null() {
            let img = unsafe { *(rt.add(0x08) as *const *mut u8) };
            unsafe { record_image_readback_if_bound(gfx_ctx, img, "ClearRTV") };
        }
    }
}

/// Build-time wrapper for `0x005012bc` (`call 0x00501640` in `0x00500e50` Water Set A simulation):
/// runs the compute dispatch writing heightmap `uav_block[0]` and flowmap `uav_block[1]`, then
/// records `CopyTextureRegion` for both onto `[comp_ctx + 0x08]`'s own command list.
pub unsafe fn water_set_a_dispatch_and_readback(
    a0: *mut u8,
    comp_ctx: *mut u8,
    uav_block: *const *mut u8,
    a3: *const u8,
    s0_bits: u32,
    s1_bits: u32,
    s2_bits: u32,
) {
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let orig_disp: unsafe extern "C" fn(*mut u8, *mut u8, *const *mut u8, *const u8, u32, u32, u32) =
        unsafe { std::mem::transmute(base + 0x0050_1640) };
    unsafe { orig_disp(a0, comp_ctx, uav_block, a3, s0_bits, s1_bits, s2_bits) };
    if comp_ctx.is_null() || uav_block.is_null() {
        return;
    }
    let ctx = unsafe { *(comp_ctx.add(0x08) as *const *mut u8) };
    if ctx.is_null() {
        return;
    }
    for i in 0..2usize {
        let uav = unsafe { *uav_block.add(i) };
        if !uav.is_null() {
            let img = unsafe { *(uav.add(0x08) as *const *mut u8) };
            unsafe { record_image_readback_if_bound(ctx, img, "WaterSetA_Disp") };
        }
    }
}

/// Build-time wrapper for `0x01f91730` (`0x02623f02`, `0x02623fc1`, `0x02625fc0` Water Set B clear):
/// clears `block[0..3]` RTs on `[tls + 0x12a8]` and notes their `sga::Image*` for the pass-end
/// `CopyTextureRegion` flush at `0x02624014` on that same `[tls + 0x12a8]` context.
pub unsafe fn water_set_b_clear_note(block: *const *mut u8) {
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let orig_clr: unsafe extern "C" fn(*const *mut u8) =
        unsafe { std::mem::transmute(base + 0x01f9_1730) };
    unsafe { orig_clr(block) };
    if block.is_null() {
        return;
    }
    WATER_SET_B_CLEARED_IMGS.with(|cell| {
        let mut list = cell.borrow_mut();
        for i in 0..3usize {
            let rt = unsafe { *block.add(i) };
            if !rt.is_null() {
                let img = unsafe { *(rt.add(0x08) as *const *mut u8) };
                if !img.is_null() && !list.contains(&img) {
                    list.push(img);
                }
            }
        }
    });
}

/// Build-time wrapper for `0x02624014` (`call 0x04fa7a70` right after Water Set B clears & dispatches
/// in `0x02623db0` on `ctx = [rsi + 8] = [tls + 0x12a8]`):
/// records `CopyTextureRegion` on `ctx` ONLY for targets actually cleared via `0x01f91730` or
/// dispatched via `0x02624008` (`[0x076b48a0] != 0`) in current ring slot `[0x07b99a38]`.
pub unsafe fn water_set_b_post_write_marker(ctx: *mut u8, marker_id: u32) {
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let mut written_imgs: Vec<*mut u8> = WATER_SET_B_CLEARED_IMGS.with(|cell| {
        let mut list = cell.borrow_mut();
        std::mem::take(&mut *list)
    });
    if !ctx.is_null() {
        // Match `0x02623fde: mov rcx, [0x076b48a0]; test rcx, rcx; je 0x262400b`:
        // `0x02624008` (`0x02625ee0`) only dispatches Water Set B when `[0x076b48a0] != 0`.
        let mgr_active = unsafe { *((base + 0x076b_48a0) as *const usize) } != 0;
        if mgr_active {
            let slot = unsafe { *((base + 0x07b9_9a38) as *const u32) } as usize;
            if slot < 3 {
                let recs: [usize; 4] = [
                    base + 0x07b9_96b0 + slot * 0x40,
                    base + 0x07b9_9770 + slot * 0x78,
                    base + 0x07b9_9770 + slot * 0x78 + 0x38,
                    base + 0x07b9_98d8 + slot * 0x40,
                ];
                for rec in recs {
                    let rec_ptr = rec as *const u8;
                    if unsafe { *(rec_ptr.add(0x30) as *const u32) } != 0 {
                        for rt_off in [0x00usize, 0x18usize] {
                            let rt = unsafe { *(rec_ptr.add(rt_off) as *const *mut u8) };
                            if !rt.is_null() {
                                let img = unsafe { *(rt.add(0x08) as *const *mut u8) };
                                if !img.is_null() && !written_imgs.contains(&img) {
                                    written_imgs.push(img);
                                }
                            }
                        }
                    }
                }
            }
        }
        for img in written_imgs {
            unsafe { record_image_readback_if_bound(ctx, img, "WaterSetB_PostWrite") };
        }
    }
    let push_marker: unsafe extern "C" fn(*mut u8, u32) =
        unsafe { std::mem::transmute(base + 0x04fa_7a70) };
    unsafe { push_marker(ctx, marker_id) };
}

/// Build-time replacement for `0x02e66947` (`jmp 0x00294db0` Ocean Region Map UAV dispatch):
/// runs `0x00294db0` and records `CopyTextureRegion` directly onto `[comp_ctx + 0x08]`'s own
/// command list (`ComputeSubCtx = ctx + 0x12300` on Async Compute `[tls + 0x1108]`, or
/// `GraphicsSubCtx = ctx + 0x12780` on Direct `[tls + 0x12a8]`).
pub unsafe fn ocean_region_dispatch_and_readback(a0: *mut u8, comp_ctx: *mut u8, uav: *mut u8) {
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let orig_disp: unsafe extern "C" fn(*mut u8, *mut u8, *mut u8) =
        unsafe { std::mem::transmute(base + 0x0029_4db0) };
    unsafe { orig_disp(a0, comp_ctx, uav) };
    if comp_ctx.is_null() {
        return;
    }
    let ctx = unsafe { *(comp_ctx.add(0x08) as *const *mut u8) };
    if ctx.is_null() {
        return;
    }
    if !uav.is_null() {
        let img = unsafe { *(uav.add(0x08) as *const *mut u8) };
        unsafe { record_image_readback_if_bound(ctx, img, "OceanRegion_Disp") };
    } else if !a0.is_null() {
        // `0x00294e64: je 0x00294f09`: when `uav` is null (`0x02e7a0f7`), `0x00294db0` dispatches
        // into `[a0 + 0x78]` and `[a0 + 0x88]`.
        for off in [0x78usize, 0x88usize] {
            let alt_uav = unsafe { *(a0.add(off) as *const *mut u8) };
            if !alt_uav.is_null() {
                let img = unsafe { *(alt_uav.add(0x08) as *const *mut u8) };
                unsafe { record_image_readback_if_bound(ctx, img, "OceanRegion_DispAlt") };
            }
        }
    }
}

struct WaterQueryCtxGuard(*mut u8);
impl Drop for WaterQueryCtxGuard {
    fn drop(&mut self) {
        WATER_QUERY_ACTIVE_CTX.with(|c| c.set(self.0));
    }
}

/// Build-time replacement for `0x01491040` (`jmp 0x01491050` Water Query step):
/// binds `0x01491040`'s own `comp_ctx` (`[comp_ctx + 0x08]`) for the duration of `0x01491050`
/// so `0x014917a4` (`water_query_post_dispatch`) always records `CopyTextureRegion` on the exact
/// command list where `0x01491782: call [rax + 0x160]` just dispatched.
pub unsafe fn water_query_step(comp_ctx: *mut u8) {
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let ctx = if comp_ctx.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { *(comp_ctx.add(0x08) as *const *mut u8) }
    };
    let prev = WATER_QUERY_ACTIVE_CTX.with(|c| c.replace(ctx));
    let _guard = WaterQueryCtxGuard(prev);
    let body: unsafe extern "C" fn(*mut u8) =
        unsafe { std::mem::transmute(base + 0x0149_1050) };
    unsafe { body(comp_ctx) };
}

/// Build-time wrapper for `0x014917a4` (`call 0x02926230` in `0x01491050` Water Query State 1):
/// marks the Water Query Item in-flight via `0x02926230` and records `CopyTextureRegion`
/// from `[item_158 + 0x130]` (`[item + 0x288]`) onto `WATER_QUERY_ACTIVE_CTX`'s own command list.
pub unsafe fn water_query_post_dispatch(item_158: *mut u8, a1: *const u8, a2: *const u8) {
    let base = big0::exe_base();
    if base == 0 {
        return;
    }
    let orig_step: unsafe extern "C" fn(*mut u8, *const u8, *const u8) =
        unsafe { std::mem::transmute(base + 0x0292_6230) };
    unsafe { orig_step(item_158, a1, a2) };
    if item_158.is_null() {
        return;
    }
    let ctx = WATER_QUERY_ACTIVE_CTX.with(|c| c.get());
    if ctx.is_null() {
        return;
    }
    let img = unsafe { *(item_158.add(0x130) as *const *mut u8) };
    unsafe { record_image_readback_if_bound(ctx, img, "WaterQuery_Disp") };
}

/// Clears a single SR radiance UAV target (`*(base + rt_ptr_rva)` -> `img = *(rt + 0x08)`)
/// in-place in `UNORDERED_ACCESS` layout via `ClearUnorderedAccessViewFloat`.
unsafe fn sr_clear_single_uav_target(
    ctx: *mut u8,
    base: usize,
    rt_ptr_rva: usize,
    slot_mode: usize,
) {
    let rt = unsafe { *((base + rt_ptr_rva) as *const *mut u8) };
    if rt.is_null() { return; }
    let img = unsafe { *(rt.add(0x08) as *const *mut u8) };
    if img.is_null() { return; }
    let d3d_res_raw = unsafe { *(img.add(0x20) as *const *mut c_void) };
    let Some(res) = borrow_native_res(d3d_res_raw) else { return };
    if (unsafe { res.GetDesc() }.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0) == 0 { return; }
    let Some(g) = device::gpu() else { return };
    let Some((gpu_h, cpu_h)) = descriptors::ensure_sr_clear_uav_handles(g, slot_mode, &res) else { return };
    let sub_ctx = unsafe { ctx.add(0x12780) };
    let pool_id = unsafe { *(img.add(0x12) as *const u16) };
    let in_pool = pool_id.wrapping_sub(1) < unsafe { *((base + 0x0a94_3ab8) as *const u16) };
    let all_sub: [u32; 2] = [0xFFFF_FFFF, 0x0000_FFFF];
    if in_pool {
        let queue_bar: unsafe extern "C" fn(*mut u8, u8, *mut u8, *const c_void, u16) =
            unsafe { std::mem::transmute(base + 0x04db_ce00) };
        unsafe { *ctx.add(0x121a4) = 1; queue_bar(ctx, 1, img, all_sub.as_ptr().cast(), 0x0105); }
    }
    let cl_raw = unsafe { rage_lazy_open_cl(sub_ctx, false) };
    cl_flush_barriers_rage(sub_ctx, false);
    let Some(l) = lookup_cl(cl_raw) else { return };
    let Some(cl) = (unsafe { l.cl() }) else { return };
    let is_comp = to_native_list_type(l.kind) == D3D12_COMMAND_LIST_TYPE_COMPUTE;
    let shader_sync = if is_comp { D3D12_BARRIER_SYNC_COMPUTE_SHADING } else { D3D12_BARRIER_SYNC_ALL_SHADING };
    let prof_sr = if l.kind != 3 && crate::profile::pass_ts_active() {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_begin_special(
            cl,
            &mut st.prof_pass,
            crate::profile::SpecialGpuOp::SrClearRadiance,
        )
    } else {
        false
    };
    if let Some(cl7) = unsafe { l.cl7() } {
        if crate::diag_gpu_audit::enabled() {
            crate::diag_gpu_audit::note_srclear_barrier();
        }
        unsafe {
            emit_single_tex_barrier(
                cl7, &res,
                shader_sync, D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS, D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
            );
        }
    }
    unsafe { cl.ClearUnorderedAccessViewFloat(gpu_h, cpu_h, &res, &[0.0, 0.0, 0.0, 0.0], &[]) };
    if let Some(cl7) = unsafe { l.cl7() } {
        if crate::diag_gpu_audit::enabled() {
            crate::diag_gpu_audit::note_srclear_barrier();
        }
        unsafe {
            emit_single_tex_barrier(
                cl7, &res,
                D3D12_BARRIER_SYNC_CLEAR_UNORDERED_ACCESS_VIEW, shader_sync,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS, D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS,
            );
        }
    } else {
        let mut ub = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                }),
            },
        };
        unsafe {
            cl.ResourceBarrier(std::slice::from_ref(&ub));
            let mut u = std::mem::ManuallyDrop::take(&mut ub.Anonymous.UAV);
            std::mem::ManuallyDrop::drop(&mut u.pResource);
        }
    }
    if prof_sr {
        let st = unsafe { &mut *l.state.get() };
        crate::profile::pass_ts_end_special(cl, &mut st.prof_pass);
    }
}

/// Native EXE patch (`0x035916d9` in `sr_tracing_main 0x035915a0`): clears the aliased
/// Specular Reflection radiance targets (`0x0876e210[0..3]`: Opaque #324 / Water #300 / Alpha #312)
/// in-place in `UNORDERED_ACCESS` layout via `ClearUnorderedAccessViewFloat` (zero `UAV <-> RT`
/// layout transitions and zero Graphics/Compute pipe switches). When `mode == 0` (Opaque), also
/// defensively clears `0x0876e310[0]` (SpatialFilter output UAV) so `CS_TemporalResolve2`'s 5x5
/// neighborhood never samples stale aliased / NaN texels across matte-to-reflective tile borders.
pub unsafe fn sr_clear_radiance(ctx: *mut u8, mode: u32) {
    if ctx.is_null() || mode >= 3 { return; }
    let base = big0::exe_base();
    if base == 0 || !matches!(unsafe { *ctx.add(0x12295) }, 1 | 2) { return; }
    unsafe { sr_clear_single_uav_target(ctx, base, 0x0876_e210 + (mode as usize) * 8, mode as usize) };
    if mode == 0 {
        unsafe { sr_clear_single_uav_target(ctx, base, 0x0876_e310, 3) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_entry_completion_and_clear() {
        let entry = AllocEntry {
            fvs: std::array::from_fn(|_| AtomicU64::new(0)),
            resets: AtomicU32::new(0),
        };
        let done = [10u64; safety::MAX_WATCHED_QUEUES];
        assert!(entry_is_completed(&entry, &done));
        entry.fvs[0].store(11, Ordering::Release);
        assert!(!entry_is_completed(&entry, &done));
        entry.fvs[0].store(10, Ordering::Release);
        assert!(entry_is_completed(&entry, &done));
        clear_entry_after_complete(&entry);
        assert_eq!(entry.fvs[0].load(Ordering::Acquire), 0);
        assert_eq!(native_type_bucket(0), 0);
        assert_eq!(native_type_bucket(3), 2);
    }

    fn fake_buf_barrier(
        res_id: usize,
        sb: D3D12_BARRIER_SYNC,
        sa: D3D12_BARRIER_SYNC,
        ab: D3D12_BARRIER_ACCESS,
        aa: D3D12_BARRIER_ACCESS,
    ) -> D3D12_BUFFER_BARRIER {
        let mut b = D3D12_BUFFER_BARRIER {
            SyncBefore: sb,
            SyncAfter: sa,
            AccessBefore: ab,
            AccessAfter: aa,
            pResource: std::mem::ManuallyDrop::new(None),
            Offset: 0,
            Size: u64::MAX,
        };
        unsafe {
            std::ptr::write(&mut b.pResource as *mut _ as *mut usize, res_id);
        }
        b
    }

    #[test]
    fn dedup_buffer_barriers_merges_compatible_and_preserves_incompatible() {
        let res_a = 0x1000usize;
        let res_b = 0x2000usize;
        let input = [
            // Exact duplicate + compatible read-after merge on res_a (UAV -> SRV and UAV -> SRV|INDIRECT)
            fake_buf_barrier(
                res_a,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            ),
            fake_buf_barrier(
                res_a,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            ),
            fake_buf_barrier(
                res_a,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_SYNC(D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0),
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                D3D12_BARRIER_ACCESS(D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0),
            ),
            // Opposite direction (SRV -> UAV) on same res_a must NOT mix write+read in AccessBefore/After
            fake_buf_barrier(
                res_a,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            ),
            // NO_ACCESS alias barrier must NOT merge with normal barrier, but exact dup collapses
            fake_buf_barrier(
                res_a,
                D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_SYNC_ALL,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                D3D12_BARRIER_ACCESS_NO_ACCESS,
            ),
            fake_buf_barrier(
                res_a,
                D3D12_BARRIER_SYNC_ALL_SHADING,
                D3D12_BARRIER_SYNC_ALL,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                D3D12_BARRIER_ACCESS_NO_ACCESS,
            ),
            // Pure read->read no-op dropped
            fake_buf_barrier(
                res_b,
                D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                D3D12_BARRIER_SYNC_PIXEL_SHADING,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            ),
        ];
        let grp = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: input.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pBufferBarriers: input.as_ptr(),
            },
        };
        let (mut og, mut ot, mut ob) = (Vec::new(), Vec::new(), Vec::new());
        dedup_barrier_groups_into(std::slice::from_ref(&grp), &mut og, &mut ot, &mut ob);
        assert!(og.is_empty() && ot.is_empty());
        assert_eq!(ob.len(), 3);
        assert_eq!(ob[0].AccessBefore, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS);
        assert_eq!(
            ob[0].AccessAfter.0,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0
        );
        assert_eq!(
            ob[0].SyncAfter.0,
            D3D12_BARRIER_SYNC_COMPUTE_SHADING.0 | D3D12_BARRIER_SYNC_EXECUTE_INDIRECT.0
        );
        assert_eq!(ob[1].AccessBefore, D3D12_BARRIER_ACCESS_SHADER_RESOURCE);
        assert_eq!(ob[1].AccessAfter, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS);
        assert_eq!(ob[2].AccessAfter, D3D12_BARRIER_ACCESS_NO_ACCESS);
        assert_eq!(
            merge_barrier_sync(D3D12_BARRIER_SYNC_ALL_SHADING, D3D12_BARRIER_SYNC_COMPUTE_SHADING),
            D3D12_BARRIER_SYNC_ALL_SHADING
        );
        assert_eq!(
            merge_barrier_sync(D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_SYNC_COMPUTE_SHADING),
            D3D12_BARRIER_SYNC_ALL
        );
    }

    fn fake_tex_barrier(
        res_id: usize,
        lay_b: D3D12_BARRIER_LAYOUT,
        lay_a: D3D12_BARRIER_LAYOUT,
        flags: D3D12_TEXTURE_BARRIER_FLAGS,
        m0: u32,
        nm: u32,
        a0: u32,
        na: u32,
        p0: u32,
        np: u32,
    ) -> D3D12_TEXTURE_BARRIER {
        let mut b = D3D12_TEXTURE_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            SyncAfter: D3D12_BARRIER_SYNC_ALL_SHADING,
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
            LayoutBefore: lay_b,
            LayoutAfter: lay_a,
            pResource: std::mem::ManuallyDrop::new(None),
            Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                IndexOrFirstMipLevel: m0,
                NumMipLevels: nm,
                FirstArraySlice: a0,
                NumArraySlices: na,
                FirstPlane: p0,
                NumPlanes: np,
            },
            Flags: flags,
        };
        unsafe {
            std::ptr::write(&mut b.pResource as *mut _ as *mut usize, res_id);
        }
        b
    }

    #[test]
    fn dedup_texture_barriers_coalesces_contiguous_mip_and_array_ranges() {
        let res_a = 0x3000usize;
        let res_b = 0x4000usize;
        let uav = D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS;
        let srv = D3D12_BARRIER_LAYOUT_SHADER_RESOURCE;
        let none_fl = D3D12_TEXTURE_BARRIER_FLAG_NONE;
        let disc_fl = D3D12_TEXTURE_BARRIER_FLAG_DISCARD;
        let input = [
            // 1. Out-of-order bridge m3, m1, m2 + exact dup m2 -> single m1+3
            fake_tex_barrier(res_a, uav, srv, none_fl, 3, 1, 0, 1, 0, 1),
            fake_tex_barrier(res_a, uav, srv, none_fl, 1, 1, 0, 1, 0, 1),
            fake_tex_barrier(res_a, uav, srv, none_fl, 2, 1, 0, 1, 0, 1),
            fake_tex_barrier(res_a, uav, srv, none_fl, 2, 1, 0, 1, 0, 1),
            // 2. Non-contiguous m6 on res_a must remain separate
            fake_tex_barrier(res_a, uav, srv, none_fl, 6, 1, 0, 1, 0, 1),
            // 3. Different Flags (DISCARD) on m4 must NOT merge into m1+3
            fake_tex_barrier(res_a, uav, srv, disc_fl, 4, 1, 0, 1, 0, 1),
            // 4. Contiguous array slices a0, a1, a2 on res_b -> single a0+3 (and 2D mip1 a0..a2 -> m0+2 a0+3)
            fake_tex_barrier(res_b, uav, srv, none_fl, 0, 1, 0, 1, 0, 1),
            fake_tex_barrier(res_b, uav, srv, none_fl, 0, 1, 1, 1, 0, 1),
            fake_tex_barrier(res_b, uav, srv, none_fl, 0, 1, 2, 1, 0, 1),
            fake_tex_barrier(res_b, uav, srv, none_fl, 1, 1, 0, 3, 0, 1),
            // 5. Single-subresource index barriers (`NumMipLevels == 0`) must NEVER coalesce with neighbors,
            //    only exact-dedup.
            fake_tex_barrier(res_b, uav, srv, none_fl, 0, 0, 0, 0, 0, 0),
            fake_tex_barrier(res_b, uav, srv, none_fl, 0, 0, 0, 0, 0, 0),
            fake_tex_barrier(res_b, uav, srv, none_fl, 1, 0, 0, 0, 0, 0),
        ];
        let grp = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: input.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pTextureBarriers: input.as_ptr(),
            },
        };
        let (mut og, mut ot, mut ob) = (Vec::new(), Vec::new(), Vec::new());
        dedup_barrier_groups_into(std::slice::from_ref(&grp), &mut og, &mut ot, &mut ob);
        assert!(og.is_empty() && ob.is_empty());
        assert_eq!(ot.len(), 6);
        // res_a: m1+3
        assert_eq!(tex_res_raw(&ot[0]), res_a);
        assert_eq!(ot[0].Subresources.IndexOrFirstMipLevel, 1);
        assert_eq!(ot[0].Subresources.NumMipLevels, 3);
        // res_a: m6+1
        assert_eq!(ot[1].Subresources.IndexOrFirstMipLevel, 6);
        assert_eq!(ot[1].Subresources.NumMipLevels, 1);
        // res_a: m4+1 with DISCARD
        assert_eq!(ot[2].Flags, disc_fl);
        assert_eq!(ot[2].Subresources.IndexOrFirstMipLevel, 4);
        // res_b: 2D coalesced m0+2, a0+3
        assert_eq!(tex_res_raw(&ot[3]), res_b);
        assert_eq!(ot[3].Subresources.IndexOrFirstMipLevel, 0);
        assert_eq!(ot[3].Subresources.NumMipLevels, 2);
        assert_eq!(ot[3].Subresources.FirstArraySlice, 0);
        assert_eq!(ot[3].Subresources.NumArraySlices, 3);
        // res_b: single-subresource 0 and 1 kept separate
        assert_eq!(ot[4].Subresources.IndexOrFirstMipLevel, 0);
        assert_eq!(ot[4].Subresources.NumMipLevels, 0);
        assert_eq!(ot[5].Subresources.IndexOrFirstMipLevel, 1);
        assert_eq!(ot[5].Subresources.NumMipLevels, 0);
    }

    #[test]
    fn link_program_preserves_rage_root_const_count_at_0x27_and_srv_slots() {
        let mut raw = [0xAAu8; 48];
        // Pre-populate `root_srv_slots` (+0x2a..+0x2f) as `init_prog_rs_comp` does before link_program.
        raw[PC_PROG_SRV_SLOTS_OFF..48].copy_from_slice(&[244, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        let m0 = 0x1000usize as *const u8;
        let m1 = 0x2000usize as *const u8;
        let mats: [*const u8; 4] = [m0, m1, std::ptr::null(), std::ptr::null()];
        unsafe {
            gta6_native_link_program(raw.as_mut_ptr(), &mats, 2, 0, 0);
        }
        // RAGE ComputeProgram+0x10f / GraphicsProgram+0x57 is byte +0x27 = constants_count (words).
        assert_eq!(raw[0x27], 2, "byte +0x27 must hold root constant word count");
        // With 2 material tables and 0 root views, block=2 -> first = 4 + 6*(2-1) = 10.
        assert_eq!(raw[0x26], 10, "byte +0x26 must hold first PC root word");
        // views_srv = [2, 0] at +0x24..+0x25; views_uav = [2, 0] at +0x28..+0x29.
        assert_eq!(&raw[0x24..0x26], &[2, 0]);
        assert_eq!(&raw[0x28..0x2a], &[2, 0]);
        // root_srv_slots must remain untouched.
        assert_eq!(&raw[PC_PROG_SRV_SLOTS_OFF..48], &[244, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    }
}

/// One-shot per-thread promotion for render-pipeline critical-path threads (Render Workers,
/// RenderThread, SubmissionThread, MainThread) from `THREAD_PRIORITY_NORMAL (0)` to
/// `THREAD_PRIORITY_ABOVE_NORMAL (1)` so they are never starved behind RAGE's 14 NORMAL job
/// workers or BELOW_NORMAL background decompressors while staying strictly below HIGHEST /
/// TIME_CRITICAL audio threads. Diagnostic kill-switch: `GTA6_NO_RENDER_PRIO=1`.
#[inline(always)]
pub(crate) fn promote_render_thread_priority_once(tag: &'static str) {
    thread_local! {
        static RENDER_PRIO_CHECKED: Cell<bool> = const { Cell::new(false) };
    }
    if RENDER_PRIO_CHECKED.with(|c| c.get()) {
        return;
    }
    promote_render_thread_priority_slow(tag);
    RENDER_PRIO_CHECKED.with(|c| c.set(true));
}

#[cold]
fn promote_render_thread_priority_slow(tag: &'static str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, GetThreadPriority, SetThreadPriority,
        THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
    };
    static DISABLED: OnceLock<bool> = OnceLock::new();
    static LOG_CNT: AtomicU32 = AtomicU32::new(0);
    if *DISABLED.get_or_init(|| {
        std::env::var("GTA6_NO_RENDER_PRIO")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    }) {
        return;
    }
    unsafe {
        let h = GetCurrentThread();
        let cur = GetThreadPriority(h);
        if cur == THREAD_PRIORITY_NORMAL {
            let ok = SetThreadPriority(h, THREAD_PRIORITY_ABOVE_NORMAL);
            let tid = GetCurrentThreadId();
            if LOG_CNT.fetch_add(1, Ordering::Relaxed) < 16 {
                safety::log_line(&format!(
                    "[RENDER_PRIO] tid={tid} tag={tag} prio={cur}->{THREAD_PRIORITY_ABOVE_NORMAL} ok={ok}"
                ));
            }
        }
    }
}
