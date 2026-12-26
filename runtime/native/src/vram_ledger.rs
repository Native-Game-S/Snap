//! Default-OFF VRAM ledger (`GTA6_VRAM_LEDGER=1`). Diagnostic only: it measures, never changes
//! allocation behaviour (no heap type / size / flags / priority changes).
//!
//! How release is detected without touching any free path: after a resource / heap / descriptor
//! heap / PSO is created we attach a tiny hand-written `IUnknown` (`Tracker`) through
//! `ID3D12Object::SetPrivateDataInterface`. D3D12 releases every private-data interface when the
//! object is destroyed, so `Tracker::Release` reaching zero is the "object is gone" signal. The
//! ledger never keeps a COM pointer or a clone of the tracked object, so tracking cannot extend
//! its lifetime.
//!
//! Lock discipline: while the ledger `Mutex` is held we call **no** D3D12/DXGI functions and do
//! **no** logging — `on_destroy` can run on any thread from inside any other lock.
//!
//! Env:
//!   `GTA6_VRAM_LEDGER=1`        enable (anything else / absent = OFF)
//!   `GTA6_VRAM_LEDGER_OUT=<d>`  output dir (default `safety::build_dir()`)

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows_core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface};

/// Private-data GUID for the ledger tracker (distinct from `image.rs`'s NATIVE_IMG_META_GUID).
const VRAM_LEDGER_GUID: GUID = GUID::from_u128(0x4c56_5241_4d4c_4544_4745_525f_3132_3334);

const S_OK: HRESULT = HRESULT(0);
const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002u32 as i32);

// ---------------------------------------------------------------------------
// Switch (read once) + output dir
// ---------------------------------------------------------------------------

#[inline]
pub fn enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_VRAM_LEDGER").is_ok_and(|v| v.trim() == "1"))
}

fn out_dir() -> PathBuf {
    static V: OnceLock<PathBuf> = OnceLock::new();
    V.get_or_init(|| match std::env::var("GTA6_VRAM_LEDGER_OUT") {
        Ok(s) if !s.trim().is_empty() => PathBuf::from(s.trim()),
        _ => crate::safety::build_dir(),
    })
    .clone()
}

// ---------------------------------------------------------------------------
// Categories (fixed order = column order in vram_ledger.tsv)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cat {
    Big0Buf = 0,
    Big0Heap,
    BufSlab,
    BufDed,
    DescNullBacking,
    Diag,
    DxrRtas,
    ImgRtDsUav,
    ImgDefault,
    ImgCompanion,
    ImgInit,
    ImgReadback,
    MemSupBuf,
    WarpPrewarm,
    TexUpload,
    TexPlacedHeap,
    TexTileHeap,
    TexCommitted,
    DescHeap,
    Swapchain,
    Pso,
    UnknownHeap,
}

pub const CAT_COUNT: usize = 22;

pub const CAT_ALL: [Cat; CAT_COUNT] = [
    Cat::Big0Buf,
    Cat::Big0Heap,
    Cat::BufSlab,
    Cat::BufDed,
    Cat::DescNullBacking,
    Cat::Diag,
    Cat::DxrRtas,
    Cat::ImgRtDsUav,
    Cat::ImgDefault,
    Cat::ImgCompanion,
    Cat::ImgInit,
    Cat::ImgReadback,
    Cat::MemSupBuf,
    Cat::WarpPrewarm,
    Cat::TexUpload,
    Cat::TexPlacedHeap,
    Cat::TexTileHeap,
    Cat::TexCommitted,
    Cat::DescHeap,
    Cat::Swapchain,
    Cat::Pso,
    Cat::UnknownHeap,
];

pub fn cat_name(c: Cat) -> &'static str {
    match c {
        Cat::Big0Buf => "big0_buf",
        Cat::Big0Heap => "big0_heap",
        Cat::BufSlab => "buf_slab",
        Cat::BufDed => "buf_ded",
        Cat::DescNullBacking => "desc_null_backing",
        Cat::Diag => "diag",
        Cat::DxrRtas => "dxr_rtas",
        Cat::ImgRtDsUav => "img_rt_ds_uav",
        Cat::ImgDefault => "img_default",
        Cat::ImgCompanion => "img_companion",
        Cat::ImgInit => "img_init",
        Cat::ImgReadback => "img_readback",
        Cat::MemSupBuf => "memsup_buf",
        Cat::WarpPrewarm => "warp_prewarm",
        Cat::TexUpload => "tex_upload",
        Cat::TexPlacedHeap => "tex_placed_heap",
        Cat::TexTileHeap => "tex_tile_heap",
        Cat::TexCommitted => "tex_committed",
        Cat::DescHeap => "desc_heap",
        Cat::Swapchain => "swapchain",
        Cat::Pso => "pso",
        Cat::UnknownHeap => "unknown_heap",
    }
}

struct CatStat {
    local: AtomicU64,
    nonlocal: AtomicU64,
    count: AtomicU64,
}

impl CatStat {
    const fn new() -> Self {
        Self {
            local: AtomicU64::new(0),
            nonlocal: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }
}

static CATS: [CatStat; CAT_COUNT] = [const { CatStat::new() }; CAT_COUNT];

static CREATES_TOTAL: AtomicU64 = AtomicU64::new(0);
static DESTROYS_TOTAL: AtomicU64 = AtomicU64::new(0);
static ATTACH_FAILED: AtomicU64 = AtomicU64::new(0);
static CMD_ALLOC_LIVE: AtomicU64 = AtomicU64::new(0);
static QUERY_HEAP_LIVE: AtomicU64 = AtomicU64::new(0);
static NATIVE_RTAS_GATE_REJECT_NEW: AtomicU64 = AtomicU64::new(0);
static NATIVE_RTAS_GATE_REJECT_KEEP: AtomicU64 = AtomicU64::new(0);
static IN_SELFTEST: AtomicBool = AtomicBool::new(false);

#[inline]
pub fn record_native_rtas_gate_reject(is_keep: bool) {
    if is_keep {
        NATIVE_RTAS_GATE_REJECT_KEEP.fetch_add(1, Ordering::Relaxed);
    } else {
        NATIVE_RTAS_GATE_REJECT_NEW.fetch_add(1, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Ledger (plain data only — never a COM pointer)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Entry {
    cat: Cat,
    local: bool,
    bytes_req: u64,
    bytes_alloc: u64,
    dim: u32,
    w: u64,
    h: u32,
    depth_or_array: u16,
    mips: u16,
    fmt: u32,
    res_flags: u32,
    heap_type: u32,
    created_ms: u64,
    /// GPU VA of the resource when it is an RTAS allocation (0 otherwise).
    rtas_va: u64,
    /// Extra object-kind tag for non-Cat object counters: 0 = regular, 1 = CommandAllocator, 2 = QueryHeap.
    obj_tag: u8,
}

struct Ledger {
    live: HashMap<u64, Entry>,
    next_id: u64,
    rows: u64,
    anc_done: [bool; 4],
    set_done: [bool; 3],
    snap_count: u64,
}

static LEDGER: OnceLock<Mutex<Ledger>> = OnceLock::new();

fn ledger() -> &'static Mutex<Ledger> {
    LEDGER.get_or_init(|| {
        Mutex::new(Ledger {
            live: HashMap::new(),
            next_id: 0,
            rows: 0,
            anc_done: [false; 4],
            set_done: [false; 3],
            snap_count: 0,
        })
    })
}

fn add_counters(e: &Entry) {
    if e.obj_tag == 1 {
        CMD_ALLOC_LIVE.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if e.obj_tag == 2 {
        QUERY_HEAP_LIVE.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let s = &CATS[e.cat as usize];
    if e.local {
        s.local.fetch_add(e.bytes_alloc, Ordering::Relaxed);
    } else {
        s.nonlocal.fetch_add(e.bytes_alloc, Ordering::Relaxed);
    }
    s.count.fetch_add(1, Ordering::Relaxed);
}

fn remove_counters(e: &Entry) {
    if e.obj_tag == 1 {
        CMD_ALLOC_LIVE.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    if e.obj_tag == 2 {
        QUERY_HEAP_LIVE.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    let s = &CATS[e.cat as usize];
    if e.local {
        s.local.fetch_sub(e.bytes_alloc, Ordering::Relaxed);
    } else {
        s.nonlocal.fetch_sub(e.bytes_alloc, Ordering::Relaxed);
    }
    s.count.fetch_sub(1, Ordering::Relaxed);
}

fn insert_entry(e: Entry) -> u64 {
    let mut g = ledger().lock();
    g.next_id += 1;
    let id = g.next_id;
    // Counters are bumped BEFORE the object can ever be destroyed, so a later `on_destroy`
    // can never underflow them.
    add_counters(&e);
    g.live.insert(id, e);
    id
}

/// Called by `Tracker::Release` when the tracked D3D12 object is destroyed.
/// MUST NOT call D3D12/DXGI or log while holding the ledger lock.
fn on_destroy(id: u64) {
    let mut va = 0u64;
    {
        let mut g = ledger().lock();
        if let Some(e) = g.live.remove(&id) {
            remove_counters(&e);
            DESTROYS_TOTAL.fetch_add(1, Ordering::Relaxed);
            if e.cat == Cat::DxrRtas {
                va = e.rtas_va;
            }
        }
    }
    // The ledger lock is released before touching the RTAS bookkeeping (no nested diagnostics).
    if va != 0 {
        rtas_note_destroyed(va);
    }
}

// ---------------------------------------------------------------------------
// Tracker: hand-written IUnknown (no hook / VEH / vtable patching)
// ---------------------------------------------------------------------------

#[repr(C)]
struct Tracker {
    vtbl: *const IUnknown_Vtbl,
    refs: AtomicU32,
    id: u64,
}

static TRACKER_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: tr_qi,
    AddRef: tr_add_ref,
    Release: tr_release,
};

unsafe extern "system" fn tr_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if this.is_null() {
        return E_NOINTERFACE;
    }
    if iid.is_null() || out.is_null() {
        return E_NOINTERFACE;
    }
    if unsafe { *iid } == IUnknown::IID {
        unsafe { tr_add_ref(this) };
        unsafe { *out = this };
        S_OK
    } else {
        unsafe { *out = std::ptr::null_mut() };
        E_NOINTERFACE
    }
}

unsafe extern "system" fn tr_add_ref(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let t = this as *const Tracker;
    unsafe { (*t).refs.fetch_add(1, Ordering::AcqRel) + 1 }
}

unsafe extern "system" fn tr_release(this: *mut c_void) -> u32 {
    if this.is_null() {
        return 0;
    }
    let t = this as *mut Tracker;
    let prev = unsafe { (*t).refs.fetch_sub(1, Ordering::AcqRel) };
    let n = prev.saturating_sub(1);
    if n == 0 {
        let id = unsafe { (*t).id };
        on_destroy(id);
        drop(unsafe { Box::from_raw(t) });
    }
    n
}

/// Attach a tracker to `obj`. False when `SetPrivateDataInterface` failed.
fn attach(obj: &ID3D12Object, e: Entry) -> bool {
    let id = insert_entry(e);
    let raw = Box::into_raw(Box::new(Tracker {
        vtbl: &TRACKER_VTBL,
        refs: AtomicU32::new(1),
        id,
    }));
    let unk: IUnknown = unsafe { IUnknown::from_raw(raw as *mut c_void) };
    let hr = unsafe { obj.SetPrivateDataInterface(&VRAM_LEDGER_GUID, &unk) };
    if hr.is_ok() {
        CREATES_TOTAL.fetch_add(1, Ordering::Relaxed);
        // Our local reference goes away here; D3D12 keeps its own until the object dies.
        drop(unk);
        true
    } else {
        // Not attached: withdraw the entry and its counters, then free the tracker (no destroy).
        {
            let mut g = ledger().lock();
            if let Some(e) = g.live.remove(&id) {
                remove_counters(&e);
            }
        }
        ATTACH_FAILED.fetch_add(1, Ordering::Relaxed);
        drop(unk);
        false
    }
}

// ---------------------------------------------------------------------------
// Registration entry points (each call site is a one-liner behind `enabled()`)
// ---------------------------------------------------------------------------

fn is_gpu_local(heap_type: D3D12_HEAP_TYPE, pool: D3D12_MEMORY_POOL) -> bool {
    if heap_type == D3D12_HEAP_TYPE_DEFAULT || heap_type == D3D12_HEAP_TYPE_GPU_UPLOAD {
        return true;
    }
    if heap_type == D3D12_HEAP_TYPE_UPLOAD || heap_type == D3D12_HEAP_TYPE_READBACK {
        return false;
    }
    if heap_type == D3D12_HEAP_TYPE_CUSTOM {
        return pool == D3D12_MEMORY_POOL_L1;
    }
    true
}

fn maybe_start_thread() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("gta6-vram-ledger".to_string())
            .spawn(sampler_thread);
    });
}

fn run_selftest(dev: &ID3D12Device) -> bool {
    IN_SELFTEST.store(true, Ordering::Relaxed);
    let before_d = DESTROYS_TOTAL.load(Ordering::Relaxed);
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: 65536,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut res: Option<ID3D12Resource> = None;
    let created = unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut res,
        )
        .is_ok()
            && res.is_some()
    };
    if created {
        if let Some(r) = res.take() {
            track_resource_impl(dev, &r, Cat::Diag);
            drop(r);
        }
    }
    let after_d = DESTROYS_TOTAL.load(Ordering::Relaxed);
    IN_SELFTEST.store(false, Ordering::Relaxed);
    created && after_d > before_d
}

fn ensure_selftest(dev: &ID3D12Device) {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let before_c = CREATES_TOTAL.load(Ordering::Relaxed);
        let before_d = DESTROYS_TOTAL.load(Ordering::Relaxed);
        let ok = run_selftest(dev);
        if ok {
            crate::safety::log_line("VRAM_LEDGER_SELFTEST ok");
        } else {
            crate::safety::log_line(&format!(
                "VRAM_LEDGER_SELFTEST FAILED creates={} destroys={}",
                CREATES_TOTAL.load(Ordering::Relaxed) - before_c,
                DESTROYS_TOTAL.load(Ordering::Relaxed) - before_d
            ));
        }
    });
}

pub fn track_resource(dev: &ID3D12Device, res: &ID3D12Resource, cat: Cat) {
    if !IN_SELFTEST.load(Ordering::Relaxed) {
        ensure_selftest(dev);
    }
    maybe_start_thread();
    track_resource_impl(dev, res, cat);
}

fn track_resource_impl(dev: &ID3D12Device, res: &ID3D12Resource, mut cat: Cat) {
    let desc = unsafe { res.GetDesc() };
    let bytes_alloc = unsafe { dev.GetResourceAllocationInfo(0, std::slice::from_ref(&desc)) }
        .SizeInBytes;
    let bytes_req = if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        desc.Width
    } else {
        bytes_alloc
    };
    let mut hp = D3D12_HEAP_PROPERTIES::default();
    let mut hflags = D3D12_HEAP_FLAGS::default();
    let local = match unsafe { res.GetHeapProperties(Some(&mut hp), Some(&mut hflags)) } {
        Ok(()) => is_gpu_local(hp.Type, hp.MemoryPoolPreference),
        Err(_) => {
            cat = Cat::UnknownHeap;
            true
        }
    };
    let rtas_va = if cat == Cat::DxrRtas {
        unsafe { res.GetGPUVirtualAddress() }
    } else {
        0
    };
    let Ok(obj) = res.cast::<ID3D12Object>() else {
        ATTACH_FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    attach(
        &obj,
        Entry {
            cat,
            local,
            bytes_req,
            bytes_alloc,
            dim: desc.Dimension.0 as u32,
            w: desc.Width,
            h: desc.Height,
            depth_or_array: desc.DepthOrArraySize,
            mips: desc.MipLevels,
            fmt: desc.Format.0 as u32,
            res_flags: desc.Flags.0 as u32,
            heap_type: hp.Type.0 as u32,
            created_ms: crate::safety::elapsed_ms(),
            rtas_va,
            obj_tag: 0,
        },
    );
}

pub fn track_heap(heap: &ID3D12Heap, cat: Cat) {
    maybe_start_thread();
    let desc = unsafe { heap.GetDesc() };
    let local = is_gpu_local(desc.Properties.Type, desc.Properties.MemoryPoolPreference);
    let Ok(obj) = heap.cast::<ID3D12Object>() else {
        ATTACH_FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    attach(
        &obj,
        Entry {
            cat,
            local,
            bytes_req: desc.SizeInBytes,
            bytes_alloc: desc.SizeInBytes,
            dim: 0,
            w: desc.SizeInBytes,
            h: 1,
            depth_or_array: 1,
            mips: 1,
            fmt: 0,
            res_flags: desc.Flags.0 as u32,
            heap_type: desc.Properties.Type.0 as u32,
            created_ms: crate::safety::elapsed_ms(),
            rtas_va: 0,
            obj_tag: 0,
        },
    );
}

pub fn track_desc_heap(dev: &ID3D12Device, dh: &ID3D12DescriptorHeap, cat: Cat) {
    maybe_start_thread();
    let desc = unsafe { dh.GetDesc() };
    let inc = unsafe { dev.GetDescriptorHandleIncrementSize(desc.Type) } as u64;
    let bytes = (desc.NumDescriptors as u64).saturating_mul(inc);
    let local = (desc.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0) != 0;
    let Ok(obj) = dh.cast::<ID3D12Object>() else {
        ATTACH_FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    attach(
        &obj,
        Entry {
            cat,
            local,
            bytes_req: bytes,
            bytes_alloc: bytes,
            dim: 0,
            w: bytes,
            h: 1,
            depth_or_array: 1,
            mips: 1,
            fmt: 0,
            res_flags: desc.Flags.0 as u32,
            heap_type: 0,
            created_ms: crate::safety::elapsed_ms(),
            rtas_va: 0,
            obj_tag: 0,
        },
    );
}

pub fn track_pso<T: Interface>(obj: &T) {
    maybe_start_thread();
    let Ok(object) = obj.cast::<ID3D12Object>() else {
        ATTACH_FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    attach(
        &object,
        Entry {
            cat: Cat::Pso,
            local: true,
            bytes_req: 0,
            bytes_alloc: 0,
            dim: 0,
            w: 0,
            h: 0,
            depth_or_array: 0,
            mips: 0,
            fmt: 0,
            res_flags: 0,
            heap_type: 0,
            created_ms: crate::safety::elapsed_ms(),
            rtas_va: 0,
            obj_tag: 0,
        },
    );
}

pub fn track_cmd_alloc<T: Interface>(obj: &T) {
    maybe_start_thread();
    let Ok(object) = obj.cast::<ID3D12Object>() else {
        ATTACH_FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    attach(
        &object,
        Entry {
            cat: Cat::Diag,
            local: false,
            bytes_req: 0,
            bytes_alloc: 0,
            dim: 0,
            w: 0,
            h: 0,
            depth_or_array: 0,
            mips: 0,
            fmt: 0,
            res_flags: 0,
            heap_type: 0,
            created_ms: crate::safety::elapsed_ms(),
            rtas_va: 0,
            obj_tag: 1,
        },
    );
}

pub fn track_query_heap<T: Interface>(obj: &T) {
    maybe_start_thread();
    let Ok(object) = obj.cast::<ID3D12Object>() else {
        ATTACH_FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    attach(
        &object,
        Entry {
            cat: Cat::Diag,
            local: false,
            bytes_req: 0,
            bytes_alloc: 0,
            dim: 0,
            w: 0,
            h: 0,
            depth_or_array: 0,
            mips: 0,
            fmt: 0,
            res_flags: 0,
            heap_type: 0,
            created_ms: crate::safety::elapsed_ms(),
            rtas_va: 0,
            obj_tag: 2,
        },
    );
}

// ---------------------------------------------------------------------------
// Sampling thread: vram_ledger.tsv every 500 ms + snapshots
// ---------------------------------------------------------------------------

fn dxgi_mem() -> Option<(f64, f64, f64)> {
    let g = crate::device::try_gpu()?;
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
    if !ok1 && !ok2 {
        return None;
    }
    const MB: f64 = 1024.0 * 1024.0;
    Some((
        loc.CurrentUsage as f64 / MB,
        loc.Budget as f64 / MB,
        nonloc.CurrentUsage as f64 / MB,
    ))
}

struct Totals {
    local: f64,
    nonlocal: f64,
    per_cat_local: [f64; CAT_COUNT],
    pso_live: u64,
}

fn totals() -> Totals {
    let mut out = Totals {
        local: 0.0,
        nonlocal: 0.0,
        per_cat_local: [0.0; CAT_COUNT],
        pso_live: 0,
    };
    let g = ledger().lock();
    for (i, s) in CATS.iter().enumerate() {
        let l = s.local.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
        out.per_cat_local[i] = l;
        out.local += l;
        out.nonlocal += s.nonlocal.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
    }
    out.pso_live = CATS[Cat::Pso as usize].count.load(Ordering::Relaxed);
    drop(g);
    out
}

fn tsv_path() -> PathBuf {
    out_dir().join("vram_ledger.tsv")
}

fn open_append(path: &PathBuf, header: &str) -> Option<std::fs::File> {
    let fresh = std::fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    if fresh && !header.is_empty() {
        let mut f2 = f.try_clone().ok()?;
        let _ = f2.write_all(header.as_bytes());
        let _ = f2.flush();
    }
    Some(f)
}

fn write_ledger_row(start: Instant) {
    let dxgi = dxgi_mem();
    // Gather the "old counter" columns BEFORE taking the ledger lock (they read their own atomics).
    let tb = crate::tex_cooked::mem_breakdown();
    let bb = crate::buffer::mem_breakdown();
    let img_old = crate::image::mem_breakdown().0;
    let vmem_warm_mb = crate::vmem::warm_cache_bytes() as f64 / (1024.0 * 1024.0);
    let spare_vram_mb = (tb.spare_tex_heap_bytes
        + tb.spare_tile_heap_bytes
        + bb.spare_buf_heap_bytes) as f64
        / (1024.0 * 1024.0);
    let idle_vram_mb = (tb.placed_pool_idle_heap_bytes
        + tb.tile_pool_idle_heap_bytes
        + bb.placed_buf_idle_heap_bytes) as f64
        / (1024.0 * 1024.0);
    let t = totals();
    let frame = crate::present::current_frame();
    let t_anc = crate::present::secs_since_world_anchor();
    let t_settle = crate::present::secs_since_teleport_settled();

    let mut line = String::with_capacity(512);
    let _ = write!(
        line,
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}",
        start.elapsed().as_millis(),
        frame,
        t_anc.map(|v| format!("{v:.3}")).unwrap_or_default(),
        t_settle.map(|v| format!("{v:.3}")).unwrap_or_default(),
        dxgi.map(|d| format!("{:.1}", d.0)).unwrap_or_default(),
        dxgi.map(|d| format!("{:.1}", d.1)).unwrap_or_default(),
        dxgi.map(|d| format!("{:.1}", d.2)).unwrap_or_default(),
        t.local,
        t.nonlocal,
        dxgi.map(|d| d.0 - t.local).unwrap_or(f64::NAN),
    );
    for v in t.per_cat_local.iter() {
        let _ = write!(line, "\t{v:.3}");
    }
    let _ = write!(
        line,
        "\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{}\t{}\n",
        t.pso_live,
        tb.placed_vram_live_bytes as f64 / (1024.0 * 1024.0),
        tb.sparse_tiles_live_bytes as f64 / (1024.0 * 1024.0),
        bb.default_slab_used_bytes as f64 / (1024.0 * 1024.0),
        img_old as f64 / (1024.0 * 1024.0),
        CREATES_TOTAL.load(Ordering::Relaxed),
        DESTROYS_TOTAL.load(Ordering::Relaxed),
        spare_vram_mb,
        idle_vram_mb,
        vmem_warm_mb,
        dxgi.map(|d| d.2 - t.nonlocal).unwrap_or(f64::NAN),
        CMD_ALLOC_LIVE.load(Ordering::Relaxed),
        QUERY_HEAP_LIVE.load(Ordering::Relaxed),
    );

    let mut header = String::from(
        "t_ms\tframe\tt_anc\tt_settle\tdxgi_local_mb\tdxgi_budget_mb\tdxgi_nonlocal_mb\t\
         ledger_local_mb\tledger_nonlocal_mb\tunattributed_local_mb",
    );
    for c in CAT_ALL.iter() {
        let _ = write!(header, "\t{}_local_mb", cat_name(*c));
    }
    header.push_str(
        "\tpso_live\ttex_placed_live_mb\ttex_tile_live_mb\tbuf_slab_used_mb\t\
         old_img_counter_mb\tcreates_total\tdestroys_total\tspare_heaps_mb\tidle_heaps_mb\tvmem_warm_ram_mb\t\
         unattributed_nonlocal_mb\tcmd_alloc_live\tquery_heap_live\n",
    );

    if let Some(mut f) = open_append(&tsv_path(), &header) {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
        let mut g = ledger().lock();
        g.rows += 1;
    }
}

fn write_snapshots(tag: &str) {
    let dxgi = dxgi_mem();
    let t = totals();
    // Copy the live table under the lock, sort outside it.
    let mut items: Vec<(u64, Entry)> = {
        let g = ledger().lock();
        g.live.iter().map(|(k, v)| (*k, v.clone())).collect()
    };
    items.sort_unstable_by(|a, b| b.1.bytes_alloc.cmp(&a.1.bytes_alloc));

    let mut items_txt = String::with_capacity(4096);
    items_txt.push_str(
        "snap\tcat\tlocal\tbytes_alloc_mb\tbytes_req_mb\tdim\tw\th\tdepth_or_array\tmips\t\
         fmt\tres_flags\theap_type\tcreated_ms\n",
    );
    for (_id, e) in items.iter().take(40) {
        let _ = writeln!(
            items_txt,
            "{tag}\t{}\t{}\t{:.3}\t{:.3}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            cat_name(e.cat),
            if e.local { 1 } else { 0 },
            e.bytes_alloc as f64 / (1024.0 * 1024.0),
            e.bytes_req as f64 / (1024.0 * 1024.0),
            e.dim,
            e.w,
            e.h,
            e.depth_or_array,
            e.mips,
            e.fmt,
            e.res_flags,
            e.heap_type,
            e.created_ms
        );
    }
    let p = out_dir().join("vram_top_items.tsv");
    if let Some(mut f) = open_append(&p, "") {
        let _ = f.write_all(items_txt.as_bytes());
        let _ = f.flush();
    }

    // Grouped by (cat, dim, w, h, depth_or_array, mips, fmt, res_flags).
    let mut groups: HashMap<
        (usize, u32, u64, u32, u16, u16, u32, u32),
        (u64, u64),
    > = HashMap::new();
    for (_id, e) in items.iter() {
        let k = (
            e.cat as usize,
            e.dim,
            e.w,
            e.h,
            e.depth_or_array,
            e.mips,
            e.fmt,
            e.res_flags,
        );
        let g = groups.entry(k).or_insert((0, 0));
        g.0 += 1;
        g.1 += e.bytes_alloc;
    }
    let mut gv: Vec<_> = groups.into_iter().collect();
    gv.sort_unstable_by(|a, b| b.1.1.cmp(&a.1.1));
    let mut groups_txt = String::with_capacity(4096);
    groups_txt.push_str(
        "snap\tcat\tdim\tw\th\tdepth_or_array\tmips\tfmt\tres_flags\tcount\ttotal_mb\n",
    );
    for ((ci, dim, w, h, doa, mips, fmt, flags), (count, total)) in gv.iter().take(30) {
        let _ = writeln!(
            groups_txt,
            "{tag}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.3}",
            cat_name(CAT_ALL[*ci]),
            dim,
            w,
            h,
            doa,
            mips,
            fmt,
            flags,
            count,
            *total as f64 / (1024.0 * 1024.0)
        );
    }
    let p2 = out_dir().join("vram_top_groups.tsv");
    if let Some(mut f) = open_append(&p2, "") {
        let _ = f.write_all(groups_txt.as_bytes());
        let _ = f.flush();
    }

    // One line per snapshot in the native log (cheap, outside any ledger lock).
    crate::safety::log_line(&format!(
        "VRAM_LEDGER_SNAP {tag} local_mb={:.1} budget_mb={:.1} ledger_local_mb={:.1} nonloc_mb={:.1} ledger_nonloc_mb={:.1} pso_live={} cmd_alloc_live={} qh_live={}",
        dxgi.map(|d| d.0).unwrap_or(-1.0),
        dxgi.map(|d| d.1).unwrap_or(-1.0),
        t.local,
        dxgi.map(|d| d.2).unwrap_or(-1.0),
        t.nonlocal,
        t.pso_live,
        CMD_ALLOC_LIVE.load(Ordering::Relaxed),
        QUERY_HEAP_LIVE.load(Ordering::Relaxed),
    ));

    let mut g = ledger().lock();
    g.snap_count += 1;
}

// ---------------------------------------------------------------------------
// RTAS composition (diagnostic): where the `dxr_rtas` bytes actually are.
//
// The runtime's RTAS allocator (`0x00075440`) hands out either a dedicated resource (>32 MiB) or
// a slice of a 64 MiB slab. Every such allocation is recorded here with its exact size, and each
// RTAS build / scratch / copy target that lands in one of those ranges (or in the game's own BVH
// arena) tags it with how it is used. Nothing here changes allocation behaviour.
// ---------------------------------------------------------------------------

use std::collections::{BTreeMap, HashSet};

const U_BLAS_COMP: u8 = 1;
const U_BLAS_PLAIN: u8 = 2;
const U_TLAS: u8 = 4;
const U_SCRATCH: u8 = 8;
const U_COMPACT_DST: u8 = 16;
const U_CLONE_DST: u8 = 32;

struct RtAlloc {
    size: u64,
    mask: u8,
    dedicated: bool,
}

struct RtState {
    /// Every allocation our allocator returned, keyed by base VA (sub-alloc or dedicated).
    allocs: BTreeMap<u64, RtAlloc>,
    /// Bytes of dedicated RTAS resources that are still alive as D3D12 objects.
    ded_bytes: u64,
    /// Bases of 64 MiB slab resources, and the bytes of slabs still alive as D3D12 objects.
    slab_bases: HashSet<u64>,
    slab_bytes_total: u64,
    /// Game BVH arena (`g_mem_bvh_arena_q`): identified as the dedicated allocation whose size
    /// equals the game's `[0x084207E0]` global.
    pool_size: u64,
    pool_ptr: u64,
    pool_va: u64,
    pool_dest: HashSet<u64>,
    pool_scratch: HashSet<u64>,
    pool_copy: HashSet<u64>,
    pool_dest_sz: BTreeMap<u64, u64>,
    pool_scratch_sz: BTreeMap<u64, u64>,
    pool_max_off: u64,
    // counters
    builds: u64,
    blas_comp: u64,
    blas_plain: u64,
    tlas: u64,
    updates: u64,
    copies: u64,
    copies_compact: u64,
    copies_clone: u64,
    pool_builds: u64,
    pool_scratch_hits: u64,
    pool_copy_hits: u64,
    unknown_dest: u64,
    unknown_scratch: u64,
    unknown_copy: u64,
    unknown_addrs: [u64; 10],
    unknown_addr_count: u64,
    // most recent D3D12 prebuild sizes (pairing heuristic for pool byte estimates)
    pb: [(u64, u64); 8],
    pb_idx: usize,
}

fn new_rt_state() -> RtState {
    RtState {
        allocs: BTreeMap::new(),
        ded_bytes: 0,
        slab_bases: HashSet::new(),
        slab_bytes_total: 0,
        pool_size: 0,
        pool_ptr: 0,
        pool_va: 0,
        pool_dest: HashSet::new(),
        pool_scratch: HashSet::new(),
        pool_copy: HashSet::new(),
        pool_dest_sz: BTreeMap::new(),
        pool_scratch_sz: BTreeMap::new(),
        pool_max_off: 0,
        builds: 0,
        blas_comp: 0,
        blas_plain: 0,
        tlas: 0,
        updates: 0,
        copies: 0,
        copies_compact: 0,
        copies_clone: 0,
        pool_builds: 0,
        pool_scratch_hits: 0,
        pool_copy_hits: 0,
        unknown_dest: 0,
        unknown_scratch: 0,
        unknown_copy: 0,
        unknown_addrs: [0; 10],
        unknown_addr_count: 0,
        pb: [(0, 0); 8],
        pb_idx: 0,
    }
}

static RTAS: OnceLock<Mutex<RtState>> = OnceLock::new();

fn rtas() -> &'static Mutex<RtState> {
    RTAS.get_or_init(|| Mutex::new(new_rt_state()))
}

impl RtState {
    fn classify(&self, va: u64) -> Option<(u64, bool)> {
        if va == 0 {
            return None;
        }
        if self.pool_va != 0 && va >= self.pool_va && va < self.pool_va + self.pool_size {
            return Some((self.pool_va, true));
        }
        let (&base, a) = self.allocs.range(..=va).next_back()?;
        if va < base + a.size {
            Some((base, false))
        } else {
            None
        }
    }

    fn last_pb(&self) -> (u64, u64) {
        let i = if self.pb_idx == 0 {
            self.pb.len() - 1
        } else {
            self.pb_idx - 1
        };
        self.pb[i]
    }

    /// `kind`: 0 = build destination, 1 = scratch, 2 = copy destination.
    fn note_unknown(&mut self, va: u64, kind: u8) {
        match kind {
            0 => self.unknown_dest += 1,
            1 => {
                // Scratch is sometimes taken from allocators other than the RTAS one; it is
                // counted on its own and does not fail the "every target address classified"
                // check (that check is about build/copy destinations).
                self.unknown_scratch += 1;
                return;
            }
            _ => self.unknown_copy += 1,
        }
        if self.unknown_addr_count < 10 {
            self.unknown_addrs[self.unknown_addr_count as usize] = va;
            self.unknown_addr_count += 1;
        }
    }
}

/// One allocation from the runtime RTAS allocator (dedicated resource or slab slice).
pub fn rtas_note_alloc(va: u64, size: u64, dedicated: bool) {
    let mut s = rtas().lock();
    s.allocs.insert(
        va,
        RtAlloc {
            size,
            mask: 0,
            dedicated,
        },
    );
    if dedicated {
        s.ded_bytes = s.ded_bytes.saturating_add(size);
    }
}

/// One RTAS allocation released back to the allocator. Slab slices free their bucket slot
/// immediately; dedicated blocks stay counted until the D3D12 object is really destroyed, so the
/// totals match the `dxr_rtas` category (which counts live objects).
pub fn rtas_note_free(va: u64) {
    let mut s = rtas().lock();
    if let Some(a) = s.allocs.get(&va) {
        if a.dedicated {
            return;
        }
    }
    s.allocs.remove(&va);
}

/// A 64 MiB slab resource was created (bytes counted until the object is destroyed).
pub fn rtas_note_slab_created(va: u64, bytes: u64) {
    let mut s = rtas().lock();
    if s.slab_bases.insert(va) {
        s.slab_bytes_total = s.slab_bytes_total.saturating_add(bytes);
    }
}

/// A tracked RTAS D3D12 resource was destroyed: drop its dedicated bytes and, for a slab base,
/// the slab's bytes.
pub fn rtas_note_destroyed(va: u64) {
    let mut s = rtas().lock();
    if s.slab_bases.remove(&va) {
        s.slab_bytes_total = s.slab_bytes_total.saturating_sub(64 * 1024 * 1024);
        return;
    }
    if let Some(a) = s.allocs.remove(&va) {
        if a.dedicated {
            s.ded_bytes = s.ded_bytes.saturating_sub(a.size);
        }
    }
}

/// D3D12 prebuild sizes, used only to estimate bytes for game-arena blocks (whose per-block
/// sizes are not visible to the runtime).
pub fn rtas_note_prebuild(result_max: u64, scratch: u64) {
    let mut s = rtas().lock();
    let i = s.pb_idx;
    s.pb[i] = (result_max, scratch);
    s.pb_idx = (i + 1) % 8;
}

pub fn rtas_note_build(dest: u64, scratch: u64, is_tlas: bool, compaction: bool, update: bool) {
    let mut s = rtas().lock();
    s.builds += 1;
    if update {
        s.updates += 1;
    }
    if is_tlas {
        s.tlas += 1;
    } else if compaction {
        s.blas_comp += 1;
    } else {
        s.blas_plain += 1;
    }
    let (pb_res, pb_scratch) = s.last_pb();

    match s.classify(dest) {
        Some((base, true)) => {
            s.pool_builds += 1;
            let off = dest - base;
            if off > s.pool_max_off {
                s.pool_max_off = off;
            }
            s.pool_dest.insert(dest);
            s.pool_dest_sz.entry(dest).or_insert(pb_res);
        }
        Some((base, false)) => {
            let bit = if is_tlas {
                U_TLAS
            } else if compaction {
                U_BLAS_COMP
            } else {
                U_BLAS_PLAIN
            };
            if let Some(a) = s.allocs.get_mut(&base) {
                a.mask |= bit;
            }
        }
        None => s.note_unknown(dest, 0),
    }

    match s.classify(scratch) {
        Some((base, true)) => {
            s.pool_scratch_hits += 1;
            let off = scratch - base;
            if off > s.pool_max_off {
                s.pool_max_off = off;
            }
            s.pool_scratch.insert(scratch);
            s.pool_scratch_sz.entry(scratch).or_insert(pb_scratch);
        }
        Some((base, false)) => {
            if let Some(a) = s.allocs.get_mut(&base) {
                a.mask |= U_SCRATCH;
            }
        }
        None => s.note_unknown(scratch, 1),
    }
}

pub fn rtas_note_copy(dst: u64, mode: i32) {
    let mut s = rtas().lock();
    s.copies += 1;
    let bit = if mode == 1 {
        s.copies_compact += 1;
        U_COMPACT_DST
    } else if mode == 0 {
        s.copies_clone += 1;
        U_CLONE_DST
    } else {
        0
    };
    if bit == 0 {
        return;
    }
    match s.classify(dst) {
        Some((_base, true)) => {
            s.pool_copy_hits += 1;
            s.pool_copy.insert(dst);
        }
        Some((base, false)) => {
            if let Some(a) = s.allocs.get_mut(&base) {
                a.mask |= bit;
            }
        }
        None => s.note_unknown(dst, 2),
    }
}

// ---------------------------------------------------------------------------
// RT failure attribution: counters that live only in OUR functions.
//
// Nothing here changes behaviour: every counter is bumped after the original work, reads only
// arguments already in registers, and is skipped entirely when the switch is off.
// ---------------------------------------------------------------------------

static PB_CALLS: AtomicU64 = AtomicU64::new(0);
static PB_MAX_RESULT: AtomicU64 = AtomicU64::new(0);
static PB_MAX_SCRATCH: AtomicU64 = AtomicU64::new(0);
static PB_MAX_SUM: AtomicU64 = AtomicU64::new(0);
/// `[result>64M, result>256M, result>450M, scratch>64M, scratch>256M, scratch>450M,
///   sum>64M, sum>256M, sum>450M]`
static PB_OVER: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static PB_TOP_CALLS: AtomicU64 = AtomicU64::new(0);
static PB_BOT_CALLS: AtomicU64 = AtomicU64::new(0);
static PB_TOP_RES_MAX: AtomicU64 = AtomicU64::new(0);
static PB_TOP_SCR_MAX: AtomicU64 = AtomicU64::new(0);
static PB_BOT_RES_MAX: AtomicU64 = AtomicU64::new(0);
static PB_BOT_SCR_MAX: AtomicU64 = AtomicU64::new(0);

static GEOM_ENTRIES: AtomicU64 = AtomicU64::new(0);
/// 0 = out null, 1 = geom null (skip), 2 = sidecar/vb null (skip), 3 = sidecar/decl null (skip),
/// 4 = sidecar output A, 5 = sidecar output B, 6 = missing sidecar (skip)
static GEOM_RET: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_ZERO: AtomicU64 = AtomicU64::new(0);
static ALLOC_MAX: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Default)]
struct PbTopEntry {
    t_ms: u64,
    is_top: bool,
    inst_count: u32,
    num_descs: u32,
    flags: u32,
    vtx_count: u32,
    vtx_fmt: u32,
    idx_count: u32,
    idx_fmt: u32,
    result: u64,
    scratch: u64,
    update: u64,
}

struct PbTop {
    by_result: Vec<PbTopEntry>,
    by_scratch: Vec<PbTopEntry>,
    last_write_ms: u64,
}

static PB_TOP: OnceLock<Mutex<PbTop>> = OnceLock::new();

fn pb_top() -> &'static Mutex<PbTop> {
    PB_TOP.get_or_init(|| {
        Mutex::new(PbTop {
            by_result: Vec::with_capacity(10),
            by_scratch: Vec::with_capacity(10),
            last_write_ms: 0,
        })
    })
}

fn insert_top(v: &mut Vec<PbTopEntry>, e: PbTopEntry, key: fn(&PbTopEntry) -> u64) {
    let pos = v.iter().position(|x| key(x) < key(&e));
    match pos {
        Some(i) => {
            v.insert(i, e);
            if v.len() > 10 {
                v.truncate(10);
            }
        }
        None => {
            if v.len() < 10 {
                v.push(e);
            }
        }
    }
}

/// Called from `gta6_native_rtas_get_prebuild_info` with the arguments already extracted.
#[allow(clippy::too_many_arguments)]
pub fn attrib_prebuild(
    is_top: bool,
    num_descs: u32,
    inst_count: u32,
    flags: u32,
    vtx_count: u32,
    vtx_fmt: u32,
    idx_count: u32,
    idx_fmt: u32,
    result: u64,
    scratch: u64,
    update: u64,
) {
    const M64: u64 = 64 * 1024 * 1024;
    const M256: u64 = 256 * 1024 * 1024;
    const M450: u64 = 450 * 1024 * 1024;
    PB_CALLS.fetch_add(1, Ordering::Relaxed);
    if is_top {
        PB_TOP_CALLS.fetch_add(1, Ordering::Relaxed);
        PB_TOP_RES_MAX.fetch_max(result, Ordering::Relaxed);
        PB_TOP_SCR_MAX.fetch_max(scratch, Ordering::Relaxed);
    } else {
        PB_BOT_CALLS.fetch_add(1, Ordering::Relaxed);
        PB_BOT_RES_MAX.fetch_max(result, Ordering::Relaxed);
        PB_BOT_SCR_MAX.fetch_max(scratch, Ordering::Relaxed);
    }
    PB_MAX_RESULT.fetch_max(result, Ordering::Relaxed);
    PB_MAX_SCRATCH.fetch_max(scratch, Ordering::Relaxed);
    let sum = result.saturating_add(scratch);
    PB_MAX_SUM.fetch_max(sum, Ordering::Relaxed);
    for (i, v) in [result, scratch, sum].iter().enumerate() {
        for (j, lim) in [M64, M256, M450].iter().enumerate() {
            if v > lim {
                PB_OVER[i * 3 + j].fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let e = PbTopEntry {
        t_ms: crate::safety::elapsed_ms(),
        is_top,
        inst_count,
        num_descs,
        flags,
        vtx_count,
        vtx_fmt,
        idx_count,
        idx_fmt,
        result,
        scratch,
        update,
    };
    let mut t = pb_top().lock();
    insert_top(&mut t.by_result, e, |x| x.result);
    insert_top(&mut t.by_scratch, e, |x| x.scratch);
}

/// `ret`: 0..6 as documented on `GEOM_RET`; `flags600` is the dword we actually wrote at `+0`.
pub fn attrib_geom_enter() {
    GEOM_ENTRIES.fetch_add(1, Ordering::Relaxed);
}

pub fn attrib_geom(ret: usize) {
    GEOM_RET[ret.min(6)].fetch_add(1, Ordering::Relaxed);
}

pub fn attrib_alloc(size: u64, ret_va: u64) {
    ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
    ALLOC_MAX.fetch_max(size, Ordering::Relaxed);
    if ret_va == 0 {
        ALLOC_ZERO.fetch_add(1, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Per-call need trace (diagnostic): who adds what into [0x0840DB10] between calls.
// Fixed-size, lock-free, written by the game threads and drained by the sampler.
// ---------------------------------------------------------------------------

pub const NEED_CAP: usize = 1_000_000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct NeedRow {
    pub seq: u64,
    pub t_us: u64,
    pub frame: u32,
    pub tid: u32,
    pub func: u8,
    pub is_top: u8,
    pub use_pool: u8,
    pub _pad: u8,
    pub result: u64,
    pub scratch: u64,
    pub alloc_size: u64,
    pub pend_in: u64,
    pub pend_out: u64,
    pub used_in: u64,
    pub key: u64,
    pub flags: u64,
    pub dest: u64,
}

const NEED_ZERO: NeedRow = NeedRow {
    seq: 0,
    t_us: 0,
    frame: 0,
    tid: 0,
    func: 0,
    is_top: 0,
    use_pool: 0,
    _pad: 0,
    result: 0,
    scratch: 0,
    alloc_size: 0,
    pend_in: 0,
    pend_out: 0,
    used_in: 0,
    key: 0,
    flags: 0,
    dest: 0,
};

static NEED_BUF: OnceLock<Box<[NeedRow]>> = OnceLock::new();
static NEED_IDX: AtomicU64 = AtomicU64::new(0);
static NEED_WRITTEN: AtomicU64 = AtomicU64::new(0);
static NEED_DROPPED: AtomicU64 = AtomicU64::new(0);
static NEED_SEQ: AtomicU64 = AtomicU64::new(1);

fn need_buf() -> &'static [NeedRow] {
    NEED_BUF.get_or_init(|| vec![NEED_ZERO; NEED_CAP].into_boxed_slice())
}

fn need_buf_mut(i: usize) -> *mut NeedRow {
    let b = need_buf();
    unsafe { (b.as_ptr() as *mut NeedRow).add(i) }
}

fn need_push(mut r: NeedRow) {
    r.seq = NEED_SEQ.fetch_add(1, Ordering::Relaxed);
    let i = NEED_IDX.fetch_add(1, Ordering::Relaxed) as usize;
    if i >= NEED_CAP {
        NEED_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let _ = need_buf();
    unsafe { std::ptr::write_volatile(need_buf_mut(i), r) };
}

/// Read-only game globals used by the trace (same RVAs as the ledger columns).
pub fn game_pending() -> u64 {
    read_game_u64(0x0840_DB10)
}

pub fn game_used() -> u64 {
    read_game_u64(0x0842_0800)
}

pub fn need_trace_prebuild(is_top: bool, result: u64, scratch: u64, pend_in: u64, pend_out: u64, used_in: u64, key: u64) {
    need_push(NeedRow {
        seq: 0,
        t_us: crate::safety::elapsed_ms().saturating_mul(1000),
        frame: crate::present::current_frame() as u32,
        tid: unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
        func: 0,
        is_top: if is_top { 1 } else { 0 },
        use_pool: 0,
        _pad: 0,
        result,
        scratch,
        alloc_size: 0,
        pend_in,
        pend_out,
        used_in,
        key,
        flags: 0,
        dest: 0,
    });
}

/// `[0x0840A4F4]`: when non-zero the game skips clearing "待记" at the window start.
pub fn game_pend_clear_gate() -> u64 {
    read_game_u32(0x0840_A4F4) as u64
}

pub fn need_trace_build(key: u64, is_top: bool, flags: u32, dest: u64, pend_in: u64, pend_out: u64, used_in: u64) {
    need_push(NeedRow {
        seq: 0,
        t_us: crate::safety::elapsed_ms().saturating_mul(1000),
        frame: crate::present::current_frame() as u32,
        tid: unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
        func: 2,
        is_top: if is_top { 1 } else { 0 },
        use_pool: 0,
        _pad: 0,
        result: 0,
        scratch: 0,
        alloc_size: 0,
        pend_in,
        pend_out,
        used_in,
        key,
        flags: flags as u64,
        dest,
    });
}

pub fn need_trace_alloc(size: u64, use_pool: u8, pend_in: u64, pend_out: u64, used_in: u64) {
    need_push(NeedRow {
        seq: 0,
        t_us: crate::safety::elapsed_ms().saturating_mul(1000),
        frame: crate::present::current_frame() as u32,
        tid: unsafe { windows::Win32::System::Threading::GetCurrentThreadId() },
        func: 1,
        is_top: 0,
        use_pool,
        _pad: 0,
        result: 0,
        scratch: 0,
        alloc_size: size,
        pend_in,
        pend_out,
        used_in,
        key: 0,
        flags: 0,
        dest: 0,
    });
}

fn rtas_need_trace_file() -> PathBuf {
    out_dir().join("rtas_need_trace.tsv")
}

const NEED_HDR: &str = "seq\tt_us\tframe\ttid\tfn\tis_top\tresult\tscratch\talloc_size\tuse_pool\tpend_in\tpend_out\tused_in\tkey\tflags\tdest\n";

fn write_need_trace() {
    if NEED_BUF.get().is_none() {
        return;
    }
    let end = NEED_IDX.load(Ordering::Acquire).min(NEED_CAP as u64);
    let start = NEED_WRITTEN.load(Ordering::Acquire);
    if end <= start {
        return;
    }
    let mut s = String::with_capacity(((end - start) as usize) * 96 + 256);
    for i in start..end {
        let r = unsafe { std::ptr::read_volatile(need_buf_mut(i as usize)) };
        let _ = write!(
            s,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            r.seq, r.t_us, r.frame, r.tid,
            match r.func { 0 => "pb", 1 => "alloc", _ => "build" },
            r.is_top, r.result, r.scratch, r.alloc_size, r.use_pool, r.pend_in, r.pend_out, r.used_in,
            r.key, r.flags, r.dest
        );
    }
    NEED_WRITTEN.store(end, Ordering::Release);
    let p = rtas_need_trace_file();
    let hdr = p.exists();
    if let Some(mut f) = open_append(&p, if hdr { "" } else { NEED_HDR }) {
        let _ = f.write_all(s.as_bytes());
        let _ = f.flush();
    }
}

fn rtas_prebuild_top_file() -> PathBuf {
    out_dir().join("rtas_prebuild_top.tsv")
}

const PB_TOP_HDR: &str = "rank_by\tt_ms\tkind\tnum_descs\tinst_count\tflags\tvtx_count\tvtx_fmt\tidx_count\tidx_fmt\t\
result_bytes\tscratch_bytes\tupdate_scratch_bytes\n";

fn write_prebuild_top(force: bool) {
    let now = crate::safety::elapsed_ms();
    let mut t = pb_top().lock();
    if !force && now.saturating_sub(t.last_write_ms) < 5_000 {
        return;
    }
    t.last_write_ms = now;
    let mut s = String::with_capacity(4096);
    s.push_str(PB_TOP_HDR);
    for (tag, list) in [("result", &t.by_result), ("scratch", &t.by_scratch)] {
        for e in list.iter() {
            let kind = if e.is_top { "top" } else { "bottom" };
            let _ = write!(
                s,
                "{}\t{}\t{}\t{}\t{}\t{:#x}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                tag,
                e.t_ms,
                kind,
                e.num_descs,
                e.inst_count,
                e.flags,
                e.vtx_count,
                e.vtx_fmt,
                e.idx_count,
                e.idx_fmt,
                e.result,
                e.scratch,
                e.update
            );
        }
    }
    drop(t);
    let p = rtas_prebuild_top_file();
    let _ = std::fs::write(&p, s.as_bytes());
}

fn push_u64(s: &mut String, v: u64) {
    let _ = write!(s, "	{}", v);
}

fn attrib_columns() -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mut s = String::with_capacity(640);
    let mut push = |v: u64| {
        let _ = write!(s, "\t{}", v);
    };
    push_u64(&mut s, PB_CALLS.load(Ordering::Relaxed));
    let _ = write!(
        s,
        "\t{:.2}\t{:.2}\t{:.2}",
        PB_MAX_RESULT.load(Ordering::Relaxed) as f64 / MB,
        PB_MAX_SCRATCH.load(Ordering::Relaxed) as f64 / MB,
        PB_MAX_SUM.load(Ordering::Relaxed) as f64 / MB
    );
    for i in 0..9 {
        push_u64(&mut s, PB_OVER[i].load(Ordering::Relaxed));
    }
    push_u64(&mut s, GEOM_ENTRIES.load(Ordering::Relaxed));
    for i in 0..7 {
        push_u64(&mut s, GEOM_RET[i].load(Ordering::Relaxed));
    }
    push_u64(&mut s, ALLOC_CALLS.load(Ordering::Relaxed));
    push_u64(&mut s, ALLOC_ZERO.load(Ordering::Relaxed));
    let _ = write!(s, "\t{:.2}", ALLOC_MAX.load(Ordering::Relaxed) as f64 / MB);
    push_u64(&mut s, PB_TOP_CALLS.load(Ordering::Relaxed));
    push_u64(&mut s, PB_BOT_CALLS.load(Ordering::Relaxed));
    let _ = write!(
        s,
        "\t{:.2}\t{:.2}\t{:.2}\t{:.2}",
        PB_TOP_RES_MAX.load(Ordering::Relaxed) as f64 / MB,
        PB_TOP_SCR_MAX.load(Ordering::Relaxed) as f64 / MB,
        PB_BOT_RES_MAX.load(Ordering::Relaxed) as f64 / MB,
        PB_BOT_SCR_MAX.load(Ordering::Relaxed) as f64 / MB
    );
    s
}
const ATTRIB_HDR: &str = "pb_calls\tpb_max_result_mb\tpb_max_scratch_mb\tpb_max_sum_mb\t\
pb_r_over64\tpb_r_over256\tpb_r_over450\tpb_s_over64\tpb_s_over256\tpb_s_over450\t\
pb_t_over64\tpb_t_over256\tpb_t_over450\t\
geom_entries\tgeom_p0\tgeom_p1\tgeom_p2\tgeom_p3\tgeom_p4\tgeom_p5\tgeom_p6\t\
alloc_calls\talloc_zero\talloc_max_mb\tpb_top_calls\tpb_bottom_calls\t\
pb_top_result_max_mb\tpb_top_scratch_max_mb\tpb_bottom_result_max_mb\tpb_bottom_scratch_max_mb\n";

fn read_game_u32(rva: usize) -> u32 {
    let base = crate::big0::exe_base();
    if base == 0 {
        return 0;
    }
    unsafe { *((base + rva) as *const u32) }
}

fn read_game_u64(rva: usize) -> u64 {
    let base = crate::big0::exe_base();
    if base == 0 {
        return 0;
    }
    unsafe { *((base + rva) as *const u64) }
}

fn rtas_pool_file() -> PathBuf {
    out_dir().join("rtas_ledger.tsv")
}

const RTAS_HDR: &str = "t_ms\tframe\tt_anc\tt_settle\t\
pool_cfg_mb\tpool_obj_ptr\tpool_found\tpool_builds\tpool_scratch_hits\tpool_copy_hits\t\
pool_distinct_dest\tpool_distinct_scratch\tpool_est_used_mb\tpool_max_off_mb\t\
slab_count\tslab_mb\tded_mb\ttotal_mb\tdxr_rtas_local_mb\t\
blas_compact_mb\tblas_plain_mb\ttlas_mb\tcompact_dst_mb\tclone_dst_mb\tscratch_only_mb\tnever_used_mb\t\
slab_free_mb\tslab_pending_mb\t\
builds\tbuilds_blas\tbuilds_update\tbuilds_tlas\tbuilds_compact_flag\tcopies\tcopies_compact\tcopies_clone\t\
game_alloc_fail0\tgame_alloc_fail1\tunknown_dest\tunknown_scratch\tunknown_copy\tunknown_addr_first\t\
arena_used_mb\tarena_pending_mb\tarena_sizecache_mb\tpool_avail_mb\tpool_obj_base\tpool_obj_size_mb\t\
fail_idx\tfail_idx2\tpend_clear_gate\t";

fn rtas_hdr() -> String {
    let mut s = String::from(RTAS_HDR);
    s.push_str(ATTRIB_HDR);
    s
}

fn write_rtas_row(start: Instant) {
    // Game globals are read-only here; never written, and no game function is called.
    let pool_cfg = read_game_u64(0x0842_07E0);
    let pool_ptr = read_game_u64(0x0842_0808);
    let fail0 = read_game_u64(0x0840_DB20);
    let fail1 = read_game_u64(0x0840_DB28);
    // Game-side accounting (read-only): `[0x08420800]` = bytes in use, `[0x0840DB10]` = pending
    // used, `[0x084207F0]` = size cache. The pool object's `+0x88` is what vtable `+0x80`
    // (RVA 0x04EE2960 -> 0x04EE29A0) returns as "available bytes"; `+0x20` / `+0x30` are the
    // arena base VA / size it was built with. Every dereference is guarded by a null check.
    let arena_used = read_game_u64(0x0842_0800);
    let arena_pending = read_game_u64(0x0840_DB10);
    let arena_size_cache = read_game_u64(0x0842_07F0);
    let fail_idx = read_game_u64(0x0840_D8A8) & 0xFFFF_FFFF;
    let fail_idx2 = read_game_u64(0x0840_D8A4) & 0xFFFF_FFFF;
    let (pool_avail, pool_base, pool_size) = if pool_ptr != 0 {
        unsafe {
            (
                *((pool_ptr as usize + 0x88) as *const u64),
                *((pool_ptr as usize + 0x20) as *const u64),
                *((pool_ptr as usize + 0x30) as *const u64),
            )
        }
    } else {
        (0, 0, 0)
    };
    let (slab_count, _slab_bytes, slab_free, _slab_used, slab_pending) =
        crate::dxr::rtas_pool_stats();
    let dxr_rtas = CATS[Cat::DxrRtas as usize].local.load(Ordering::Relaxed) as f64
        / (1024.0 * 1024.0);
    let frame = crate::present::current_frame();
    let t_anc = crate::present::secs_since_world_anchor();
    let t_settle = crate::present::secs_since_teleport_settled();

    let mut s = rtas().lock();
    s.pool_size = pool_cfg;
    s.pool_ptr = pool_ptr;
    if s.pool_va == 0 && pool_cfg > 0 {
        // Identify the arena: the dedicated allocation whose size equals the configured size.
        let hit = s
            .allocs
            .iter()
            .find(|(_, a)| a.size == pool_cfg)
            .map(|(va, _)| *va);
        if let Some(va) = hit {
            s.pool_va = va;
        }
    }
    let pool_found = if s.pool_va != 0 { 1 } else { 0 };

    let mut b = [0u64; 7]; // blas_compact, blas_plain, tlas, compact_dst, clone_dst, scratch, never
    let mut outside = 0u64;
    for (va, a) in s.allocs.iter() {
        if s.pool_va != 0 && *va == s.pool_va {
            continue;
        }
        outside += a.size;
        let i = if a.mask & U_BLAS_COMP != 0 {
            0
        } else if a.mask & U_TLAS != 0 {
            2
        } else if a.mask & U_BLAS_PLAIN != 0 {
            1
        } else if a.mask & U_COMPACT_DST != 0 {
            3
        } else if a.mask & U_CLONE_DST != 0 {
            4
        } else if a.mask & U_SCRATCH != 0 {
            5
        } else {
            6
        };
        b[i] += a.size;
    }
    const MB: f64 = 1024.0 * 1024.0;
    let pool_est = s.pool_dest_sz.values().sum::<u64>() + s.pool_scratch_sz.values().sum::<u64>();
    let total = s.ded_bytes.saturating_add(s.slab_bytes_total);

    let mut line = String::with_capacity(512);
    let _ = write!(
        line,
        "{}\t{}\t{}\t{}\t{:.1}\t{:#x}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.1}\t{:.1}\t{}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:#x}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:#x}\t{:.2}\t{}\t{}\t{}",
        start.elapsed().as_millis(),
        frame,
        t_anc.map(|v| format!("{v:.3}")).unwrap_or_default(),
        t_settle.map(|v| format!("{v:.3}")).unwrap_or_default(),
        pool_cfg as f64 / MB,
        pool_ptr,
        pool_found,
        s.pool_builds,
        s.pool_scratch_hits,
        s.pool_copy_hits,
        s.pool_dest.len(),
        s.pool_scratch.len(),
        pool_est as f64 / MB,
        s.pool_max_off as f64 / MB,
        slab_count,
        s.slab_bytes_total as f64 / MB,
        s.ded_bytes as f64 / MB,
        total as f64 / MB,
        dxr_rtas,
        b[0] as f64 / MB,
        b[1] as f64 / MB,
        b[2] as f64 / MB,
        b[3] as f64 / MB,
        b[4] as f64 / MB,
        b[5] as f64 / MB,
        b[6] as f64 / MB,
        slab_free as f64 / MB,
        slab_pending as f64 / MB,
        s.builds,
        s.builds - s.tlas,
        s.updates,
        s.tlas,
        s.blas_comp,
        s.copies,
        s.copies_compact,
        s.copies_clone,
        fail0,
        fail1,
        s.unknown_dest,
        s.unknown_scratch,
        s.unknown_copy,
        s.unknown_addrs[0],
        arena_used as f64 / MB,
        arena_pending as f64 / MB,
        arena_size_cache as f64 / MB,
        pool_avail as f64 / MB,
        pool_base,
        pool_size as f64 / MB,
        fail_idx,
        fail_idx2,
        game_pend_clear_gate(),
    );
    drop(s);

    line.push_str(&attrib_columns());
    line.push('\n');
    if let Some(mut f) = open_append(&rtas_pool_file(), &rtas_hdr()) {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
    let _ = outside;
}

fn sampler_thread() {
    let start = Instant::now();
    let mut next = Duration::from_millis(500);
    loop {
        if start.elapsed() >= next {
            if enabled() {
                write_ledger_row(start);
                write_rtas_row(start);
                write_prebuild_top(false);
                write_need_trace();
                check_snapshots();
            }
            next += Duration::from_millis(500);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn check_snapshots() {
    let t_anc = crate::present::secs_since_world_anchor();
    let t_settle = crate::present::secs_since_teleport_settled();
    const ANC: [f64; 4] = [0.0, 6.0, 12.0, 30.0];
    const ANC_TAG: [&str; 4] = ["anc0", "anc6", "anc12", "anc30"];
    const SET: [f64; 3] = [0.0, 10.0, 30.0];
    const SET_TAG: [&str; 3] = ["set0", "set10", "set30"];

    let mut do_tags: Vec<&'static str> = Vec::new();
    if let Some(a) = t_anc {
        let mut g = ledger().lock();
        for (i, th) in ANC.iter().enumerate() {
            if !g.anc_done[i] && a >= *th {
                g.anc_done[i] = true;
                do_tags.push(ANC_TAG[i]);
            }
        }
    }
    if let Some(s) = t_settle {
        let mut g = ledger().lock();
        for (i, th) in SET.iter().enumerate() {
            if !g.set_done[i] && s >= *th {
                g.set_done[i] = true;
                do_tags.push(SET_TAG[i]);
            }
        }
    }
    for tag in do_tags {
        write_snapshots(tag);
    }
}

/// Exit hook (called next to `diag_ar::flush_now()`): final snapshot + summary line.
#[cold]
pub fn flush_now() {
    if !enabled() {
        return;
    }
    if LEDGER.get().is_none() {
        return;
    }
    maybe_start_thread();
    write_snapshots("exit");
    write_prebuild_top(true);
    write_need_trace();
    let dxgi = dxgi_mem();
    let t = totals();
    let live = { ledger().lock().live.len() };
    let rows = { ledger().lock().rows };
    crate::safety::log_line(&format!(
        "VRAM_LEDGER_SUMMARY rows={} creates={} destroys={} live={} ledger_local_mb={:.1} dxgi_local_mb={:.1} ledger_nonloc_mb={:.1} dxgi_nonloc_mb={:.1} pso_live={} cmd_alloc_live={} qh_live={} native_rtas_gate_reject=(new={},keep={}) rtas_slab_live_mb={:.1}",
        rows,
        CREATES_TOTAL.load(Ordering::Relaxed),
        DESTROYS_TOTAL.load(Ordering::Relaxed),
        live,
        t.local,
        dxgi.map(|d| d.0).unwrap_or(-1.0),
        t.nonlocal,
        dxgi.map(|d| d.2).unwrap_or(-1.0),
        t.pso_live,
        CMD_ALLOC_LIVE.load(Ordering::Relaxed),
        QUERY_HEAP_LIVE.load(Ordering::Relaxed),
        NATIVE_RTAS_GATE_REJECT_NEW.load(Ordering::Relaxed),
        NATIVE_RTAS_GATE_REJECT_KEEP.load(Ordering::Relaxed),
        crate::dxr::rtas_slab_live_bytes() as f64 / (1024.0 * 1024.0),
    ));
    let _ = ATTACH_FAILED.load(Ordering::Relaxed);
}
