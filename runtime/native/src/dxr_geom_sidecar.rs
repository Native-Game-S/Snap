//! Native PC DXR Offline Geometry Sidecar Loader (`G6RG` v1).
//!
//! Loads pre-cooked PC DXR geometry sidecars (`assets/pc_rt_geom/*.g6rg`, offline-generated
//! during installation after Step 1 verifies the original inputs):
//! - **R3**: Keeps each `.g6rg` file's sorted 40-byte `geom_index` directly read-only file-mapped
//!   (`CreateFileMappingW(PAGE_READONLY)` + `MapViewOfFile(FILE_MAP_READ)`), avoiding a ~392 MiB
//!   private heap `FxHashMap` commit and scanning 4.34M entries at boot.
//! - **V2**: Registers lightweight pending geometry identities during `grmGeometry::Place`
//!   (`0x04ec52e0`) with 0 disk payload read and 0 VRAM; decodes & uploads pure PC
//!   `DXGI_FORMAT_R32G32B32_FLOAT (6)` vertex positions and `DXGI_FORMAT_R16_UINT (57)` normal /
//!   winding-swapped index buffers into static `D3D12_HEAP_TYPE_DEFAULT` GPU memory lazily on first
//!   real DXR BLAS build (`lookup_geom_sidecar`), synchronized automatically by
//!   `queue.rs` -> `buffer::pending_upload_fence` before `ExecuteCommandLists`.
//!
//! Zero runtime Xbox geometry format decoding (`IndexFormat = 53`, `VertexFormat = 16` untouched at runtime).

use parking_lot::{Condvar, Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, VecDeque};
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READONLY, UnmapViewOfFile,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};

const INVALID_HANDLE_VALUE_PTR: HANDLE = (-1isize) as HANDLE;
const GENERIC_READ_FLAG: u32 = 0x8000_0000;
const FILE_SHARE_ALL_READ: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
const OPEN_EXISTING_DISP: u32 = 3;
const FILE_FLAG_OVERLAPPED_BITS: u32 = 0x4000_0000;
const WIN32_ERROR_IO_PENDING: u32 = 997;

#[repr(C)]
struct WinOverlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: HANDLE,
}

const _: () = assert!(std::mem::size_of::<WinOverlapped>() == 32);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        lpfilename: *const u16,
        dwdesiredaccess: u32,
        dwsharemode: u32,
        lpsecurityattributes: *const c_void,
        dwcreationdisposition: u32,
        dwflagsandattributes: u32,
        htemplatefile: HANDLE,
    ) -> HANDLE;
    fn ReOpenFile(
        horiginalfile: HANDLE,
        dwdesiredaccess: u32,
        dwsharemode: u32,
        dwflagsandattributes: u32,
    ) -> HANDLE;
    fn ReadFile(
        hfile: HANDLE,
        lpbuffer: *mut c_void,
        nnumberofbytestoread: u32,
        lpnumberofbytesread: *mut u32,
        lpoverlapped: *mut WinOverlapped,
    ) -> i32;
    fn GetOverlappedResult(
        hfile: HANDLE,
        lpoverlapped: *const WinOverlapped,
        lpnumberofbytestransferred: *mut u32,
        bwait: i32,
    ) -> i32;
    fn CreateEventW(
        lpeventattributes: *const c_void,
        bmanualreset: i32,
        binitialstate: i32,
        lpname: *const u16,
    ) -> HANDLE;
    fn CreateFileMappingW(
        hfile: HANDLE,
        lpfilemappingattributes: *const c_void,
        flprotect: u32,
        dwmaximumsizehigh: u32,
        dwmaximumsizelow: u32,
        lpname: *const u16,
    ) -> HANDLE;
}

use crate::buffer::{self, StaticDefaultBacking};
use crate::rpf9_verify::resolve_canonical_archive_key;
use crate::safety;

const G6RG_MAGIC: &[u8; 4] = b"G6RG";
const G6RG_VERSION: u32 = 1;
const G6RG_VERSION_V2: u32 = 2;
const G6RG_HEADER_LEN: u64 = 64;
const G6RG_RECORD_LEN: usize = 40;

const GEOM_FLAG_HAS_VB_FLOAT3: u16 = 0x0001;
const GEOM_FLAG_HAS_IB_R16: u16 = 0x0002;
const GEOM_FLAG_HAS_IB_SWAPPED_R16: u16 = 0x0004;
const GEOM_FLAG_PAYLOAD_ZLIB: u16 = 0x0008;
const GEOM_FLAG_PAYLOAD_ZSTD: u16 = 0x0010;
const GEOM_FLAG_DERIVE_SWAPPED_IB: u16 = 0x0020;

// RAGE streaming / geometry RVAs (`game_scarlett_master.exe` v1.0.2.1)
const RVA_STR_INDEX_TO_PACKFILE_HANDLE: usize = 0x04e7_01f0;
const RVA_PACKFILE_MGR_PTR: usize = 0x098d_4b30;
/// `strPackfileManager::GetCollection(mgr, handle)` — returns `fiCollection*` (`fiPackfileHdr*`
/// with `[col + 0x00] == base + RVA_FIPACKFILE_HDR_TABLE` for RPF9 archives, or a non-packfile
/// collection such as `strRawStreamer`'s subobject `0x0631_d1e0` for loose mod assets).
const RVA_HANDLE_TO_COLLECTION: usize = 0x04ef_ca30;
const RVA_GRM_GEOMETRY_PLACE: usize = 0x04ec_52e0;
const RVA_GRM_GEOMETRY_DTOR: usize = 0x04fa_fbf0;

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

#[inline]
fn os_alloc_granularity() -> u64 {
    static GRAN: OnceLock<u64> = OnceLock::new();
    *GRAN.get_or_init(|| {
        let mut si: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        unsafe { GetSystemInfo(&mut si) };
        (si.dwAllocationGranularity as u64).max(65_536)
    })
}

#[derive(Clone, Copy)]
pub(crate) struct SidecarAssetIdentity {
    pub aid: u32,
    pub entry_idx: u32,
    pub geom_sys_off: u32,
    pub vb_float3_va: u64,
    pub ib_norm_va: u64,
    pub ib_swap_va: u64,
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(crate) struct SidecarGeomGpu {
    pub vb_float3_va: u64,
    pub ib_norm_va: u64,
    pub ib_swap_va: u64,
    pub vertex_count: u32,
    pub index_count: u32,
    pub flags: u16,
    pub sys_raw_srv_rel: u16,
}

struct UploadedSidecar {
    gpu: SidecarGeomGpu,
    asset: SidecarAssetIdentity,
    backing: StaticDefaultBacking,
    uploaded_bytes: u64,
}

struct LiveSidecarGeom {
    entry_gen: u64,
    aid: u32,
    entry_idx: u32,
    geom_sys_off: u32,
    rec: DiskGeomRecord,
    last_touch_frame: AtomicU64,
    uploaded: Option<UploadedSidecar>,
}

#[derive(Default)]
struct LiveSidecarState {
    by_geom: FxHashMap<usize, LiveSidecarGeom>,
    by_addr: BTreeSet<usize>,
    by_sidecar_va: FxHashMap<u64, SidecarAssetIdentity>,
    /// Reverse index for static (`vb_float3_va != 0`) sidecars only so `StaticBlasLru` eviction
    /// can safely drop unused static sidecar VRAM (re-uploadable lazily from mmap `.g6rg` on reuse).
    by_static_va_to_geom: FxHashMap<u64, usize>,
}

static LIVE_STATE: OnceLock<RwLock<LiveSidecarState>> = OnceLock::new();

#[inline]
fn live_state() -> &'static RwLock<LiveSidecarState> {
    LIVE_STATE.get_or_init(|| RwLock::new(LiveSidecarState::default()))
}

static SIDECAR_ENTRY_GEN: AtomicU64 = AtomicU64::new(1);
static SIDECAR_HIT_COUNT: AtomicU64 = AtomicU64::new(0);
static SIDECAR_REGISTERED_COUNT: AtomicU64 = AtomicU64::new(0);
static SIDECAR_LIVE_COUNT: AtomicU64 = AtomicU64::new(0);
static SIDECAR_LAZY_UPLOAD_COUNT: AtomicU64 = AtomicU64::new(0);
static SIDECAR_UPLOADED_BYTES: AtomicU64 = AtomicU64::new(0);
static SIDECAR_EVICTED_COUNT: AtomicU64 = AtomicU64::new(0);
static MISSING_SIDECAR_COUNT: AtomicU64 = AtomicU64::new(0);
static SIDECAR_FREE_EPOCH: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn sidecar_free_epoch() -> u64 {
    SIDECAR_FREE_EPOCH.load(Ordering::Acquire)
}

#[inline]
pub(crate) fn are_sidecar_vas_live(vas: &[u64]) -> bool {
    if vas.is_empty() {
        return false;
    }
    let st = live_state().read();
    vas.iter().all(|va| st.by_sidecar_va.contains_key(va))
}

#[inline]
pub fn sidecar_hit_count() -> u64 {
    SIDECAR_HIT_COUNT.load(Ordering::Relaxed)
}

#[inline]
pub fn sidecar_live_count() -> u64 {
    SIDECAR_LIVE_COUNT.load(Ordering::Relaxed)
}

#[inline]
#[allow(dead_code)]
pub fn sidecar_lazy_upload_count() -> u64 {
    SIDECAR_LAZY_UPLOAD_COUNT.load(Ordering::Relaxed)
}

#[inline]
#[allow(dead_code)]
pub fn sidecar_uploaded_bytes() -> u64 {
    SIDECAR_UPLOADED_BYTES.load(Ordering::Relaxed)
}

/// Returns `(live_uploaded_count, live_uploaded_bytes, evicted_count)`.
#[inline]
pub fn sidecar_mem_stats() -> (u64, u64, u64) {
    (
        SIDECAR_LIVE_COUNT.load(Ordering::Relaxed),
        SIDECAR_UPLOADED_BYTES.load(Ordering::Relaxed),
        SIDECAR_EVICTED_COUNT.load(Ordering::Relaxed),
    )
}

/// Evicts uploaded static (`vb_float3_va != 0`) sidecar VRAM buffers whose referencing `StaticBlasLru`
/// entry was just evicted, keeping the lightweight `LiveSidecarGeom` metadata registered so any
/// future BLAS rebuild lazily re-uploads from the read-only mmap `.g6rg` file.
/// Never touches dynamic skinning IBs (`vb_float3_va == 0`) or recently touched geometries (`< 16` frames).
pub(crate) fn evict_uploaded_static_by_vas(vas: &[u64]) {
    if vas.is_empty() {
        return;
    }
    let cur_frame = crate::present::current_frame();
    let mut freed: Vec<(StaticDefaultBacking, u64)> = Vec::new();
    {
        let mut st = live_state().write();
        for &va in vas {
            if va == 0 {
                continue;
            }
            let Some(&geom_key) = st.by_static_va_to_geom.get(&va) else {
                continue;
            };
            let eligible = st.by_geom.get(&geom_key).is_some_and(|ent| {
                let touched = ent.last_touch_frame.load(Ordering::Relaxed);
                cur_frame.saturating_sub(touched) >= 16
                    && ent
                        .uploaded
                        .as_ref()
                        .is_some_and(|up| up.asset.vb_float3_va == va)
            });
            if !eligible {
                continue;
            }
            if let Some(ent) = st.by_geom.get_mut(&geom_key)
                && let Some(up) = ent.uploaded.take()
            {
                st.by_sidecar_va.remove(&va);
                st.by_static_va_to_geom.remove(&va);
                SIDECAR_FREE_EPOCH.fetch_add(1, Ordering::Release);
                let _ = SIDECAR_LIVE_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                    Some(c.saturating_sub(1))
                });
                let _ = SIDECAR_UPLOADED_BYTES.fetch_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |c| Some(c.saturating_sub(up.uploaded_bytes)),
                );
                SIDECAR_EVICTED_COUNT.fetch_add(1, Ordering::Relaxed);
                freed.push((up.backing, va));
            }
        }
    }
    for (backing, va) in freed {
        crate::dxr::on_sidecar_va_freed(va);
        buffer::free_static_default(backing);
    }
}

#[inline]
pub fn missing_sidecar_count() -> u64 {
    MISSING_SIDECAR_COUNT.load(Ordering::Relaxed)
}

pub(crate) fn note_missing_sidecar(geom_ptr: usize, orig_pos_fmt: u8, has_meshlet: bool) {
    let n = MISSING_SIDECAR_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= 16 || n == 100 || n == 1000 || n % 5000 == 0 {
        safety::log_line(&format!(
            "NativeDXR GeomSidecar: missing sidecar #{n} for geom={geom_ptr:#x} (pos_fmt={orig_pos_fmt}, meshlet={has_meshlet}) -> skipping BLAS build (0 fake geometry)"
        ));
    }
}

// =============================================================================
// Bounded Background Pre-Decode Pool + RAM Packed-Geometry LRU (`Normal` only)
// Offloads `.g6rg` `NtReadFile` + `zlib_rs` inflate + 16B alignment packing off
// the critical `REC_WRK` RTAS thread into 4 `BELOW_NORMAL` bg-core-pinned workers triggered at
// `grmGeometry::Place`. Consumed entries are freed immediately via `take()` on GPU upload so the
// cache stays well under budget during teleports, while unuploaded cycled far-LOD assets
// (`0x53be`/`0x4820`) stay LRU-cached across `dtor`/`va_unmap` instead of re-decoding every 7 frames.
// Uses 0 extra VRAM and drops immediately to 0 MiB RAM at `Moderate+` memory pressure.
// =============================================================================

const PREDECODE_CACHE_MAX_BYTES_STD: u64 = 96 * 1024 * 1024;
const PREDECODE_CACHE_MAX_BYTES_LARGE_RAM: u64 = 256 * 1024 * 1024;
const PREDECODE_CACHE_MAX_BYTES_XL_RAM: u64 = 384 * 1024 * 1024;
const PREDECODE_MAX_RECORD_BYTES: u32 = 4 * 1024 * 1024;
const PREDECODE_QUEUE_CAP: usize = 8192;
const PREDECODE_WORKERS: usize = 4;
const PREDECODE_RECENT_DTOR_CAP: usize = 1024;
const PREDECODE_HOT_REPEAT_CAP: usize = 512;

#[inline]
fn adaptive_predecode_cache_bytes() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| {
        let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
            if ms.ullTotalPhys >= 32 * 1024 * 1024 * 1024 {
                PREDECODE_CACHE_MAX_BYTES_XL_RAM
            } else if ms.ullTotalPhys >= 24 * 1024 * 1024 * 1024 {
                PREDECODE_CACHE_MAX_BYTES_LARGE_RAM
            } else {
                PREDECODE_CACHE_MAX_BYTES_STD
            }
        } else {
            PREDECODE_CACHE_MAX_BYTES_STD
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct PredecodeKey {
    file_idx: u16,
    flags: u16,
    comp_len: u32,
    uncomp_len: u32,
    data_offset: u64,
}

impl PredecodeKey {
    #[inline]
    fn from_rec(rec: &DiskGeomRecord) -> Self {
        Self {
            file_idx: rec.file_idx,
            flags: rec.flags,
            comp_len: rec.comp_len,
            uncomp_len: rec.uncomp_len,
            data_offset: rec.data_offset,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PackedGeomLayout {
    vb_len: usize,
    ib_len: usize,
    disk_swap_len: usize,
    swap_len: usize,
    derive_swap: bool,
    vb_off: usize,
    ib_off: usize,
    swap_off: usize,
    total_packed: usize,
}

#[inline]
fn compute_packed_layout(rec: &DiskGeomRecord) -> Option<PackedGeomLayout> {
    let has_vb = (rec.flags & GEOM_FLAG_HAS_VB_FLOAT3) != 0;
    let has_ib = (rec.flags & GEOM_FLAG_HAS_IB_R16) != 0;
    let has_disk_swap = (rec.flags & GEOM_FLAG_HAS_IB_SWAPPED_R16) != 0;
    let derive_swap =
        has_ib && !has_disk_swap && (rec.flags & GEOM_FLAG_DERIVE_SWAPPED_IB) != 0;
    let vb_len = if has_vb {
        (rec.vertex_count as usize).saturating_mul(12)
    } else {
        0
    };
    let ib_len = if has_ib {
        (rec.index_count as usize).saturating_mul(2)
    } else {
        0
    };
    let disk_swap_len = if has_disk_swap {
        (rec.index_count as usize).saturating_mul(2)
    } else {
        0
    };
    if derive_swap && (ib_len % 6 != 0) {
        return None;
    }
    let expected_raw = vb_len.saturating_add(ib_len).saturating_add(disk_swap_len);
    if expected_raw == 0 || expected_raw != rec.uncomp_len as usize {
        return None;
    }
    let swap_len = if has_disk_swap || derive_swap {
        (rec.index_count as usize).saturating_mul(2)
    } else {
        0
    };
    let align16 = |x: usize| (x + 15) & !15;
    let vb_off = 0usize;
    let ib_off = align16(vb_off + vb_len);
    let swap_off = align16(ib_off + ib_len);
    let total_packed = align16(swap_off + swap_len);
    Some(PackedGeomLayout {
        vb_len,
        ib_len,
        disk_swap_len,
        swap_len,
        derive_swap,
        vb_off,
        ib_off,
        swap_off,
        total_packed,
    })
}

fn pack_decoded_into(layout: &PackedGeomLayout, raw: &[u8], dst: &mut Vec<u8>) -> bool {
    if raw.len() != layout.vb_len + layout.ib_len + layout.disk_swap_len || raw.is_empty() {
        return false;
    }
    dst.clear();
    dst.resize(layout.total_packed, 0);
    let mut src_cur = 0usize;
    if layout.vb_len > 0 {
        dst[layout.vb_off..layout.vb_off + layout.vb_len]
            .copy_from_slice(&raw[src_cur..src_cur + layout.vb_len]);
        src_cur += layout.vb_len;
    }
    let ib_start = src_cur;
    if layout.ib_len > 0 {
        dst[layout.ib_off..layout.ib_off + layout.ib_len]
            .copy_from_slice(&raw[src_cur..src_cur + layout.ib_len]);
        src_cur += layout.ib_len;
    }
    if layout.disk_swap_len > 0 {
        dst[layout.swap_off..layout.swap_off + layout.disk_swap_len]
            .copy_from_slice(&raw[src_cur..src_cur + layout.disk_swap_len]);
    } else if layout.derive_swap && layout.swap_len > 0 {
        // Pure PC R16_UINT winding reversal `(i0, i1, i2) -> (i2, i1, i0)` from decoded PC IB_NORM.
        let ib_src = &raw[ib_start..ib_start + layout.ib_len];
        let sw_dst = &mut dst[layout.swap_off..layout.swap_off + layout.swap_len];
        for (s6, d6) in ib_src.chunks_exact(6).zip(sw_dst.chunks_exact_mut(6)) {
            d6[0] = s6[4];
            d6[1] = s6[5];
            d6[2] = s6[2];
            d6[3] = s6[3];
            d6[4] = s6[0];
            d6[5] = s6[1];
        }
    }
    true
}

struct PredecodedCache {
    map: FxHashMap<PredecodeKey, (Vec<u8>, u64)>,
    order: VecDeque<(PredecodeKey, u64)>,
    next_seq: u64,
    total_bytes: u64,
    max_bytes: u64,
    recent_dtor: VecDeque<PredecodeKey>,
    recent_dtor_set: FxHashSet<PredecodeKey>,
    hot_repeat: VecDeque<PredecodeKey>,
    hot_repeat_set: FxHashSet<PredecodeKey>,
}

impl PredecodedCache {
    fn new(max_bytes: u64) -> Self {
        Self {
            map: FxHashMap::default(),
            order: VecDeque::with_capacity(2048),
            next_seq: 0,
            total_bytes: 0,
            max_bytes,
            recent_dtor: VecDeque::with_capacity(PREDECODE_RECENT_DTOR_CAP),
            recent_dtor_set: FxHashSet::default(),
            hot_repeat: VecDeque::with_capacity(PREDECODE_HOT_REPEAT_CAP),
            hot_repeat_set: FxHashSet::default(),
        }
    }

    fn contains(&self, key: &PredecodeKey) -> bool {
        self.map.contains_key(key)
    }

    #[inline]
    fn compact_order_if_needed(&mut self) {
        if self.order.len() > self.map.len().saturating_mul(2).saturating_add(1024) {
            let map_ref = &self.map;
            self.order
                .retain(|(k, seq)| map_ref.get(k).is_some_and(|(_, cur_seq)| *cur_seq == *seq));
        }
    }

    /// Promotes `key` to MRU if present, returning `true` on hit (zero re-decode for cycled LODs).
    fn touch_if_present(&mut self, key: &PredecodeKey) -> bool {
        let Some(entry) = self.map.get_mut(key) else {
            return false;
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        entry.1 = self.next_seq;
        self.order.push_back((*key, entry.1));
        self.compact_order_if_needed();
        true
    }

    /// Checked at `enqueue_predecode`:
    /// - If `key` is already cached, promotes it to MRU and returns `true` (skip worker decode).
    /// - If `key` was recently destroyed by `~grmGeometry` and immediately re-placed (e.g.
    ///   vanilla RAGE 7-frame far-LOD cycling of `0x53be`/`0x4820`), marks it in the bounded
    ///   `hot_repeat` set (`<= 512` keys) so future `dtor`/`va_unmap` calls keep it cached.
    fn on_place_check(&mut self, key: &PredecodeKey) -> bool {
        if self.touch_if_present(key) {
            return true;
        }
        if self.recent_dtor_set.contains(key) && self.hot_repeat_set.insert(*key) {
            self.hot_repeat.push_back(*key);
            while self.hot_repeat.len() > PREDECODE_HOT_REPEAT_CAP {
                if let Some(old_k) = self.hot_repeat.pop_front() {
                    self.hot_repeat_set.remove(&old_k);
                }
            }
        }
        false
    }

    /// Evicts a dead unuploaded entry on `dtor`/`va_unmap` (keeping cache headroom free on zone
    /// unloads & teleports), EXCEPT retains confirmed `hot_repeat` keys to stop cyclic re-decodes.
    fn evict_unless_hot_repeat(&mut self, key: &PredecodeKey, record_recent_dtor: bool) -> bool {
        if self.hot_repeat_set.contains(key) {
            return false;
        }
        if record_recent_dtor && self.recent_dtor_set.insert(*key) {
            self.recent_dtor.push_back(*key);
            while self.recent_dtor.len() > PREDECODE_RECENT_DTOR_CAP {
                if let Some(old_k) = self.recent_dtor.pop_front() {
                    self.recent_dtor_set.remove(&old_k);
                }
            }
        }
        self.take(key).is_some()
    }

    /// Consumes and frees CPU RAM immediately on GPU `DEFAULT` upload so the bounded cache never
    /// saturates with already-uploaded geometries during loading or teleports.
    fn take(&mut self, key: &PredecodeKey) -> Option<Vec<u8>> {
        let (v, _) = self.map.remove(key)?;
        self.total_bytes = self.total_bytes.saturating_sub(v.len() as u64);
        Some(v)
    }

    fn insert(&mut self, key: PredecodeKey, packed: Vec<u8>) {
        let sz = packed.len() as u64;
        if sz == 0 || sz > self.max_bytes {
            return;
        }
        if let Some((old, _)) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len() as u64);
        }
        while self.total_bytes.saturating_add(sz) > self.max_bytes {
            let Some((evict_k, evict_seq)) = self.order.pop_front() else {
                self.map.clear();
                self.total_bytes = 0;
                break;
            };
            if self
                .map
                .get(&evict_k)
                .is_some_and(|(_, cur_seq)| *cur_seq == evict_seq)
            {
                if let Some((old, _)) = self.map.remove(&evict_k) {
                    self.total_bytes = self.total_bytes.saturating_sub(old.len() as u64);
                }
            }
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.map.insert(key, (packed, seq));
        self.order.push_back((key, seq));
        self.total_bytes = self.total_bytes.saturating_add(sz);
        self.compact_order_if_needed();
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.total_bytes = 0;
        self.recent_dtor.clear();
        self.recent_dtor_set.clear();
        self.hot_repeat.clear();
        self.hot_repeat_set.clear();
    }
}

struct PredecodeQueue {
    items: VecDeque<DiskGeomRecord>,
    pending: FxHashSet<PredecodeKey>,
    idle_waiters: u32,
}

static PREDECODED_CACHE: OnceLock<Mutex<PredecodedCache>> = OnceLock::new();
static PREDECODE_QUEUE: OnceLock<(Mutex<PredecodeQueue>, Condvar)> = OnceLock::new();
static PREDECODE_WORKERS_STARTED: AtomicBool = AtomicBool::new(false);
static PREDECODE_CACHE_BYTES: AtomicU64 = AtomicU64::new(0);
static PREDECODE_HITS: AtomicU64 = AtomicU64::new(0);
static PREDECODE_MISSES: AtomicU64 = AtomicU64::new(0);

#[inline]
fn predecoded_cache() -> &'static Mutex<PredecodedCache> {
    PREDECODED_CACHE.get_or_init(|| Mutex::new(PredecodedCache::new(adaptive_predecode_cache_bytes())))
}

#[inline]
fn predecode_queue() -> &'static (Mutex<PredecodeQueue>, Condvar) {
    PREDECODE_QUEUE.get_or_init(|| {
        (
            Mutex::new(PredecodeQueue {
                items: VecDeque::with_capacity(PREDECODE_QUEUE_CAP),
                pending: FxHashSet::default(),
                idle_waiters: 0,
            }),
            Condvar::new(),
        )
    })
}

/// Pre-decoded sidecar cache lives purely in host RAM (not local VRAM): keep it active on
/// `Normal` and on VRAM-only `Moderate`/`High`/`Critical` (BUG #34 + R21), pausing/trimming
/// ONLY when host physical RAM is actually tight (`sys_ram_tight == true`).
#[inline]
pub(crate) fn predecode_allowed_eval(
    pl: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) -> bool {
    pl == crate::mem_pressure::PressureLevel::Normal || !sys_ram_tight
}

#[inline]
fn predecode_allowed() -> bool {
    predecode_allowed_eval(
        crate::mem_pressure::level(),
        crate::mem_pressure::is_sys_ram_tight(),
    )
}

fn ensure_predecode_workers() {
    if PREDECODE_WORKERS_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    for wid in 0..PREDECODE_WORKERS {
        let _ = std::thread::Builder::new()
            .name(format!("gta6-sidecar-predec-{wid}"))
            .spawn(move || {
                crate::vmem::configure_bg_worker_thread();
                let (mtx, cv) = predecode_queue();
                loop {
                    let rec = {
                        let mut q = mtx.lock();
                        loop {
                            // LIFO pop so freshly placed nearby geometries decode immediately
                            // ahead of older background placements before their first BLAS build.
                            if let Some(r) = q.items.pop_back() {
                                break r;
                            }
                            q.idle_waiters += 1;
                            cv.wait(&mut q);
                            q.idle_waiters = q.idle_waiters.saturating_sub(1);
                        }
                    };
                    let key = PredecodeKey::from_rec(&rec);
                    let skip = safety::is_submission_frozen()
                        || !predecode_allowed()
                        || predecoded_cache().lock().contains(&key);
                    if !skip {
                        if let Some(layout) = compute_packed_layout(&rec) {
                            let mut packed = Vec::with_capacity(layout.total_packed);
                            if decode_and_pack_record(registry(), &rec, &layout, &mut packed)
                                && !safety::is_submission_frozen()
                                && predecode_allowed()
                            {
                                let mut c = predecoded_cache().lock();
                                c.insert(key, packed);
                                PREDECODE_CACHE_BYTES.store(c.total_bytes, Ordering::Relaxed);
                            }
                        }
                    }
                    mtx.lock().pending.remove(&key);
                }
            });
    }
}

fn enqueue_predecode(rec: DiskGeomRecord) {
    if safety::is_submission_frozen()
        || rec.comp_len == 0
        || rec.uncomp_len == 0
        || rec.uncomp_len > PREDECODE_MAX_RECORD_BYTES
        || !predecode_allowed()
        || crate::device::try_gpu().is_none()
    {
        return;
    }
    let key = PredecodeKey::from_rec(&rec);
    if PREDECODED_CACHE.get().is_some() && predecoded_cache().lock().on_place_check(&key) {
        return;
    }
    ensure_predecode_workers();
    let (mtx, cv) = predecode_queue();
    let mut q = mtx.lock();
    if !q.pending.insert(key) {
        return;
    }
    while q.items.len() >= PREDECODE_QUEUE_CAP {
        if let Some(dropped) = q.items.pop_front() {
            q.pending.remove(&PredecodeKey::from_rec(&dropped));
        } else {
            break;
        }
    }
    q.items.push_back(rec);
    if q.idle_waiters > 0 {
        cv.notify_one();
    }
}

fn evict_predecoded_keys(keys: &[PredecodeKey], record_recent_dtor: bool) {
    if keys.is_empty() {
        return;
    }
    let Some(mtx) = PREDECODED_CACHE.get() else {
        return;
    };
    let mut c = mtx.lock();
    let mut removed_any = false;
    for k in keys {
        if c.evict_unless_hot_repeat(k, record_recent_dtor) {
            removed_any = true;
        }
    }
    if removed_any {
        PREDECODE_CACHE_BYTES.store(c.total_bytes, Ordering::Relaxed);
    }
}

/// Pure predicate deciding whether `trim_for_pressure` should flush host-RAM sidecar predecode
/// queues/caches: true on `Moderate`/`High`/`Critical` ONLY when `sys_ram_tight == true`.
#[inline]
pub(crate) fn should_trim_predecode_for_pressure_eval(
    level: crate::mem_pressure::PressureLevel,
    sys_ram_tight: bool,
) -> bool {
    level >= crate::mem_pressure::PressureLevel::Moderate && sys_ram_tight
}

/// Releases all pre-decoded sidecar host RAM on `Moderate`/`High`/`Critical` ONLY when
/// host physical RAM is actually tight (`sys_ram_tight == true`).
pub fn trim_for_pressure(level: crate::mem_pressure::PressureLevel, sys_ram_tight: bool) {
    if !should_trim_predecode_for_pressure_eval(level, sys_ram_tight) {
        return;
    }
    if let Some((mtx, _)) = PREDECODE_QUEUE.get() {
        if let Some(mut q) = mtx.try_lock() {
            q.items.clear();
            q.pending.clear();
        }
    }
    if let Some(mtx) = PREDECODED_CACHE.get() {
        if let Some(mut c) = mtx.try_lock() {
            c.clear();
            PREDECODE_CACHE_BYTES.store(0, Ordering::Relaxed);
        }
    }
}

fn upload_record_to_gpu(
    reg: &SidecarRegistry,
    aid: u32,
    entry_idx: u32,
    geom_sys_off: u32,
    rec: &DiskGeomRecord,
) -> Option<(UploadedSidecar, u64)> {
    let layout = compute_packed_layout(rec)?;
    let key = PredecodeKey::from_rec(rec);
    let predecoded = if PREDECODE_CACHE_BYTES.load(Ordering::Relaxed) > 0 {
        let mut c = predecoded_cache().lock();
        let hit = c.take(&key);
        if hit.is_some() {
            PREDECODE_CACHE_BYTES.store(c.total_bytes, Ordering::Relaxed);
        }
        hit
    } else {
        None
    };

    let (backing, base_va, sys_raw_srv_rel) = if let Some(packed) = predecoded {
        PREDECODE_HITS.fetch_add(1, Ordering::Relaxed);
        buffer::alloc_and_upload_static_default(&packed)?
    } else {
        PREDECODE_MISSES.fetch_add(1, Ordering::Relaxed);
        decode_pack_and_upload_scratch(reg, rec, &layout)?
    };

    let vb_float3_va = if layout.vb_len > 0 {
        base_va + layout.vb_off as u64
    } else {
        0
    };
    let ib_norm_va = if layout.ib_len > 0 {
        base_va + layout.ib_off as u64
    } else {
        0
    };
    let ib_swap_va = if layout.swap_len > 0 {
        base_va + layout.swap_off as u64
    } else {
        ib_norm_va
    };

    let gpu = SidecarGeomGpu {
        vb_float3_va,
        ib_norm_va,
        ib_swap_va,
        vertex_count: rec.vertex_count,
        index_count: rec.index_count,
        flags: rec.flags,
        sys_raw_srv_rel,
    };
    let asset = SidecarAssetIdentity {
        aid,
        entry_idx,
        geom_sys_off,
        vb_float3_va,
        ib_norm_va,
        ib_swap_va,
    };
    Some((
        UploadedSidecar {
            gpu,
            asset,
            backing,
            uploaded_bytes: layout.total_packed as u64,
        },
        layout.total_packed as u64,
    ))
}

/// Returns the uploaded PC DXR geometry sidecar for `geom_ptr`, lazily decoding & uploading into
/// static `DEFAULT` GPU memory on first real BLAS build (V2). `queue.rs` flushes `UploadDmaRing`
/// and waits on `BUF_UPLOAD_FENCE` before every `ExecuteCommandLists`.
#[inline]
pub(crate) fn lookup_geom_sidecar(geom_ptr: usize) -> Option<SidecarGeomGpu> {
    let cur_frame = crate::present::current_frame();
    let pending = {
        let st = live_state().read();
        let entry = st.by_geom.get(&geom_ptr)?;
        entry.last_touch_frame.store(cur_frame, Ordering::Relaxed);
        if let Some(ref up) = entry.uploaded {
            return Some(up.gpu);
        }
        (
            entry.entry_gen,
            entry.aid,
            entry.entry_idx,
            entry.geom_sys_off,
            entry.rec,
        )
    };

    let (entry_gen, aid, entry_idx, geom_sys_off, rec) = pending;
    let reg = registry();
    let t_sc = crate::profile::diag_lowframe_enabled().then(std::time::Instant::now);
    let (uploaded, total_packed) = upload_record_to_gpu(reg, aid, entry_idx, geom_sys_off, &rec)?;
    if let Some(t0) = t_sc {
        crate::profile::lowframe_note_slow("sidecar_lazy_upload", t0.elapsed().as_micros() as u64, total_packed);
    }
    let gpu = uploaded.gpu;
    let asset = uploaded.asset;

    let mut discard_backing: Option<StaticDefaultBacking> = None;
    let result = {
        let mut st = live_state().write();
        let st = &mut *st;
        if let Some(ent) = st.by_geom.get_mut(&geom_ptr) {
            if ent.entry_gen == entry_gen {
                ent.last_touch_frame.store(cur_frame, Ordering::Relaxed);
                if let Some(ref existing) = ent.uploaded {
                    discard_backing = Some(uploaded.backing);
                    Some(existing.gpu)
                } else {
                    ent.uploaded = Some(uploaded);
                    if asset.vb_float3_va != 0 {
                        st.by_sidecar_va.insert(asset.vb_float3_va, asset);
                        st.by_static_va_to_geom.insert(asset.vb_float3_va, geom_ptr);
                    } else if asset.ib_norm_va != 0 {
                        st.by_sidecar_va.insert(asset.ib_norm_va, asset);
                        if asset.ib_swap_va != 0 && asset.ib_swap_va != asset.ib_norm_va {
                            st.by_sidecar_va.insert(asset.ib_swap_va, asset);
                        }
                    }
                    SIDECAR_LIVE_COUNT.fetch_add(1, Ordering::Relaxed);
                    SIDECAR_UPLOADED_BYTES.fetch_add(total_packed, Ordering::Relaxed);
                    let up_n = SIDECAR_LAZY_UPLOAD_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                    if up_n <= 8 || up_n == 100 || up_n == 1000 || up_n % 5000 == 0 {
                        safety::log_line(&format!(
                            "NativeDXR GeomSidecar lazy-upload #{up_n} geom={geom_ptr:#x} aid={aid} entry={entry_idx} sys_off={geom_sys_off:#x} verts={} idxs={} bytes={total_packed} (registered={}, live={}, predec=hit:{}/miss:{}, cache={:.1}MiB)",
                            rec.vertex_count,
                            rec.index_count,
                            SIDECAR_REGISTERED_COUNT.load(Ordering::Relaxed),
                            SIDECAR_LIVE_COUNT.load(Ordering::Relaxed),
                            PREDECODE_HITS.load(Ordering::Relaxed),
                            PREDECODE_MISSES.load(Ordering::Relaxed),
                            PREDECODE_CACHE_BYTES.load(Ordering::Relaxed) as f64 / 1048576.0,
                        ));
                    }
                    Some(gpu)
                }
            } else {
                discard_backing = Some(uploaded.backing);
                None
            }
        } else {
            discard_backing = Some(uploaded.backing);
            None
        }
    };
    if let Some(b) = discard_backing {
        buffer::free_static_default(b);
    }
    result
}

#[inline]
pub(crate) fn lookup_asset_by_sidecar_va(
    vb_va: u64,
    ib_va: u64,
) -> Option<(SidecarAssetIdentity, u64)> {
    let st = live_state().read();
    if vb_va != 0
        && let Some(&id) = st.by_sidecar_va.get(&vb_va)
    {
        return Some((id, vb_va));
    }
    if ib_va != 0
        && let Some(&id) = st.by_sidecar_va.get(&ib_va)
        && id.vb_float3_va == 0
    {
        return Some((id, id.ib_norm_va));
    }
    None
}

// =============================================================================
// On-Disk `.g6rg` Read-Only Mmap Sorted Index Registry (R3)
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiskGeomRecord {
    file_idx: u16,
    flags: u16,
    vertex_count: u32,
    index_count: u32,
    data_offset: u64,
    comp_len: u32,
    uncomp_len: u32,
}

struct MappedGeomIndex {
    map_handle: HANDLE,
    map_view: *mut c_void,
    index_ptr: *const u8,
    num_geoms: usize,
}
unsafe impl Send for MappedGeomIndex {}
unsafe impl Sync for MappedGeomIndex {}

impl Drop for MappedGeomIndex {
    fn drop(&mut self) {
        unsafe {
            if !self.map_view.is_null() {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.map_view,
                });
                self.map_view = std::ptr::null_mut();
            }
            if !self.map_handle.is_null() {
                let _ = CloseHandle(self.map_handle);
                self.map_handle = std::ptr::null_mut();
            }
        }
    }
}

impl MappedGeomIndex {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        if self.num_geoms == 0 || self.index_ptr.is_null() {
            &[]
        } else {
            unsafe {
                std::slice::from_raw_parts(self.index_ptr, self.num_geoms * G6RG_RECORD_LEN)
            }
        }
    }
}

/// Owned Windows file handle opened with `FILE_FLAG_OVERLAPPED` (no `FILE_FLAG_RANDOM_ACCESS`),
/// allowing all 4 background `gta6-sidecar-predec` workers and all `REC_WRK` threads to execute
/// concurrent NVMe reads without serializing on NT's synchronous `FileObject->Lock` (eliminating
/// priority inversion where `REC_WRK` stalled behind `BELOW_NORMAL` predecode workers).
struct OverlappedSidecarHandle {
    raw: HANDLE,
}
unsafe impl Send for OverlappedSidecarHandle {}
unsafe impl Sync for OverlappedSidecarHandle {}

impl OverlappedSidecarHandle {
    fn open_read_only(path: &Path) -> Result<Self, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ_FLAG,
                FILE_SHARE_ALL_READ,
                std::ptr::null(),
                OPEN_EXISTING_DISP,
                FILE_FLAG_OVERLAPPED_BITS,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == INVALID_HANDLE_VALUE_PTR {
            return Err(format!("open failed: {}", std::io::Error::last_os_error()));
        }
        Ok(Self { raw: h })
    }

    #[inline]
    fn raw(&self) -> HANDLE {
        self.raw
    }

    /// Reopens the exact same kernel file object synchronously (`ReOpenFile`, zero TOCTOU) for
    /// one-time header + archive-table parsing during `open_g6rg`.
    fn reopen_sync_file(&self) -> Result<File, String> {
        let h = unsafe { ReOpenFile(self.raw, GENERIC_READ_FLAG, FILE_SHARE_ALL_READ, 0) };
        if h.is_null() || h == INVALID_HANDLE_VALUE_PTR {
            return Err(format!(
                "reopen failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(unsafe { File::from_raw_handle(h) })
    }
}

impl Drop for OverlappedSidecarHandle {
    fn drop(&mut self) {
        if !self.raw.is_null() && self.raw != INVALID_HANDLE_VALUE_PTR {
            unsafe {
                let _ = CloseHandle(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

struct SidecarFileHandle {
    file: OverlappedSidecarHandle,
    index: MappedGeomIndex,
    payload_end: u64,
}

struct SidecarRegistry {
    files: Vec<SidecarFileHandle>,
    archive_key_to_id: FxHashMap<String, u32>,
    /// Global archive ID -> `(file_idx, local_aid)` locations (typically 1 per archive; Vec for safety).
    gid_to_locs: Vec<Vec<(u16, u32)>>,
}

static REGISTRY: OnceLock<SidecarRegistry> = OnceLock::new();

#[inline]
fn read_rec_key(idx_bytes: &[u8], i: usize) -> (u32, u32, u32) {
    let base = i * G6RG_RECORD_LEN;
    let local_aid = u32::from_le_bytes(idx_bytes[base..base + 4].try_into().unwrap());
    let entry_idx = u32::from_le_bytes(idx_bytes[base + 4..base + 8].try_into().unwrap());
    let geom_sys_off = u32::from_le_bytes(idx_bytes[base + 8..base + 12].try_into().unwrap());
    (local_aid, entry_idx, geom_sys_off)
}

fn bsearch_geom_index_slice(
    idx_bytes: &[u8],
    num_geoms: usize,
    file_idx: u16,
    payload_end: u64,
    target_local_aid: u32,
    target_entry_idx: u32,
    target_geom_sys_off: u32,
) -> Option<DiskGeomRecord> {
    if num_geoms == 0 || idx_bytes.len() < num_geoms * G6RG_RECORD_LEN {
        return None;
    }
    let target = (target_local_aid, target_entry_idx, target_geom_sys_off);
    let mut lo = 0usize;
    let mut hi = num_geoms;
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let k = read_rec_key(idx_bytes, mid);
        if k < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= num_geoms || read_rec_key(idx_bytes, lo) != target {
        return None;
    }
    let base = lo * G6RG_RECORD_LEN;
    let flags = u16::from_le_bytes(idx_bytes[base + 12..base + 14].try_into().unwrap());
    let vertex_count = u32::from_le_bytes(idx_bytes[base + 16..base + 20].try_into().unwrap());
    let index_count = u32::from_le_bytes(idx_bytes[base + 20..base + 24].try_into().unwrap());
    let data_offset = u64::from_le_bytes(idx_bytes[base + 24..base + 32].try_into().unwrap());
    let comp_len = u32::from_le_bytes(idx_bytes[base + 32..base + 36].try_into().unwrap());
    let uncomp_len = u32::from_le_bytes(idx_bytes[base + 36..base + 40].try_into().unwrap());
    if data_offset < G6RG_HEADER_LEN
        || data_offset.saturating_add(comp_len as u64) > payload_end
    {
        return None;
    }
    Some(DiskGeomRecord {
        file_idx,
        flags,
        vertex_count,
        index_count,
        data_offset,
        comp_len,
        uncomp_len,
    })
}

impl SidecarRegistry {
    fn lookup_record(&self, gid: u32, entry_idx: u32, geom_sys_off: u32) -> Option<DiskGeomRecord> {
        let locs = self.gid_to_locs.get(gid as usize)?;
        for &(file_idx, local_aid) in locs {
            let fh = self.files.get(file_idx as usize)?;
            if let Some(rec) = bsearch_geom_index_slice(
                fh.index.as_bytes(),
                fh.index.num_geoms,
                file_idx,
                fh.payload_end,
                local_aid,
                entry_idx,
                geom_sys_off,
            ) {
                return Some(rec);
            }
        }
        None
    }
}

fn candidate_sidecar_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(ad) = std::env::var("GTA6_ASSETS_DIR") {
        let t = ad.trim();
        if !t.is_empty() {
            out.push(PathBuf::from(t).join("pc_rt_geom"));
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        out.push(dir.join("pc_rt_geom"));
        if let Some(parent) = dir.parent() {
            out.push(parent.join("assets").join("pc_rt_geom"));
            out.push(parent.join("build").join("pc_rt_geom"));
        }
    }
    out.push(PathBuf::from(r"assets\pc_rt_geom"));
    out
}

fn map_geom_index_ro(
    raw_h: HANDLE,
    geom_index_off: u64,
    num_geoms: usize,
) -> Result<MappedGeomIndex, String> {
    if num_geoms == 0 {
        return Ok(MappedGeomIndex {
            map_handle: std::ptr::null_mut(),
            map_view: std::ptr::null_mut(),
            index_ptr: std::ptr::null(),
            num_geoms: 0,
        });
    }
    let idx_bytes_len = (num_geoms as u64)
        .checked_mul(G6RG_RECORD_LEN as u64)
        .ok_or_else(|| "geom_index size overflow".to_string())?;
    let gran = os_alloc_granularity();
    let aligned_off = geom_index_off & !(gran - 1);
    let delta = (geom_index_off - aligned_off) as usize;
    let map_len = (delta as u64)
        .checked_add(idx_bytes_len)
        .ok_or_else(|| "geom_index map_len overflow".to_string())?;
    let map_len_usize =
        usize::try_from(map_len).map_err(|_| "geom_index map_len exceeds usize".to_string())?;

    let mh = unsafe { CreateFileMappingW(raw_h, std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null()) };
    if mh.is_null() {
        return Err("CreateFileMappingW(PAGE_READONLY) failed".into());
    }
    let view = unsafe {
        MapViewOfFile(
            mh,
            FILE_MAP_READ,
            (aligned_off >> 32) as u32,
            (aligned_off & 0xFFFF_FFFF) as u32,
            map_len_usize,
        )
    };
    if view.Value.is_null() {
        unsafe { CloseHandle(mh) };
        return Err("MapViewOfFile(FILE_MAP_READ) failed".into());
    }
    let index_ptr = unsafe { (view.Value as *const u8).add(delta) };
    Ok(MappedGeomIndex {
        map_handle: mh,
        map_view: view.Value,
        index_ptr,
        num_geoms,
    })
}

fn open_g6rg(
    path: &Path,
    file_idx: u16,
    archive_key_to_id: &mut FxHashMap<String, u32>,
    gid_to_locs: &mut Vec<Vec<(u16, u32)>>,
) -> Result<(SidecarFileHandle, usize), String> {
    let ov_file = OverlappedSidecarHandle::open_read_only(path)?;
    let mut f = ov_file.reopen_sync_file()?;
    let actual_len = f
        .metadata()
        .map_err(|e| format!("stat failed: {e}"))?
        .len();
    if actual_len < G6RG_HEADER_LEN {
        return Err(format!("file too short ({actual_len})"));
    }

    let mut hdr = [0u8; 64];
    f.read_exact(&mut hdr)
        .map_err(|e| format!("header read failed: {e}"))?;
    if &hdr[0..4] != G6RG_MAGIC {
        return Err("invalid G6RG magic".into());
    }
    let ver = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
    if ver != G6RG_VERSION && ver != G6RG_VERSION_V2 {
        return Err(format!("unsupported G6RG version {ver}"));
    }
    let num_archives = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
    let num_geoms = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
    let payload_len = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
    let archive_table_off = u64::from_le_bytes(hdr[24..32].try_into().unwrap());
    let geom_index_off = u64::from_le_bytes(hdr[32..40].try_into().unwrap());
    let block_hashes_off = u64::from_le_bytes(hdr[40..48].try_into().unwrap());
    let total_file_len = u64::from_le_bytes(hdr[56..64].try_into().unwrap());

    let geom_index_end = geom_index_off.saturating_add((num_geoms as u64).saturating_mul(40));
    let payload_end = G6RG_HEADER_LEN.saturating_add(payload_len);
    if total_file_len != actual_len
        || archive_table_off < payload_end
        || geom_index_off < archive_table_off
        || geom_index_end > block_hashes_off
        || block_hashes_off > total_file_len
    {
        return Err("corrupt G6RG section bounds".into());
    }

    // Read ONLY the tiny archive-name table (a few dozen KiB), never the 156+ MiB geom_index!
    let arch_bytes_len = (geom_index_off - archive_table_off) as usize;
    let mut arch_buf = vec![0u8; arch_bytes_len];
    f.seek(SeekFrom::Start(archive_table_off))
        .map_err(|e| format!("archive table seek failed: {e}"))?;
    f.read_exact(&mut arch_buf)
        .map_err(|e| format!("archive table read failed: {e}"))?;

    let mut cur = 0usize;
    for local_aid in 0..num_archives {
        if cur + 2 > arch_bytes_len {
            return Err("archive table truncated".into());
        }
        let klen = u16::from_le_bytes(arch_buf[cur..cur + 2].try_into().unwrap()) as usize;
        cur += 2;
        if cur + klen > arch_bytes_len {
            return Err("archive key truncated".into());
        }
        let key = std::str::from_utf8(&arch_buf[cur..cur + klen])
            .map_err(|_| "invalid UTF-8 archive key")?
            .to_ascii_lowercase();
        cur += klen;
        let gid = *archive_key_to_id.entry(key).or_insert_with(|| {
            let id = gid_to_locs.len() as u32;
            gid_to_locs.push(Vec::with_capacity(1));
            id
        });
        gid_to_locs[gid as usize].push((file_idx, local_aid as u32));
    }

    drop(f);
    let index = map_geom_index_ro(ov_file.raw(), geom_index_off, num_geoms)?;
    Ok((
        SidecarFileHandle {
            file: ov_file,
            index,
            payload_end,
        },
        num_geoms,
    ))
}

fn registry() -> &'static SidecarRegistry {
    REGISTRY.get_or_init(|| {
        let mut chosen_dir: Option<PathBuf> = None;
        let mut disk_files: Vec<PathBuf> = Vec::new();
        for dir_p in candidate_sidecar_dirs() {
            if let Ok(rd) = std::fs::read_dir(&dir_p) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("g6rg"))
                    {
                        disk_files.push(p);
                    }
                }
                if !disk_files.is_empty() {
                    chosen_dir = Some(dir_p);
                    break;
                }
            }
        }

        let Some(sidecar_dir) = chosen_dir else {
            safety::log_line(
                "NativeDXR GeomSidecar: pc_rt_geom/*.g6rg not found -> 0 sidecars loaded (drawables without sidecars will skip BLAS build)",
            );
            return SidecarRegistry {
                files: Vec::new(),
                archive_key_to_id: FxHashMap::default(),
                gid_to_locs: Vec::new(),
            };
        };
        disk_files.sort();

        let mut files = Vec::new();
        let mut archive_key_to_id = FxHashMap::default();
        let mut gid_to_locs = Vec::new();
        let mut total_geoms = 0usize;

        for p in disk_files {
            let fidx = files.len() as u16;
            match open_g6rg(&p, fidx, &mut archive_key_to_id, &mut gid_to_locs) {
                Ok((fh, n)) => {
                    files.push(fh);
                    total_geoms += n;
                }
                Err(reason) => {
                    safety::log_line(&format!(
                        "ERROR: NativeDXR GeomSidecar failed to open '{}': {reason}",
                        p.display()
                    ));
                }
            }
        }

        safety::log_line(&format!(
            "NativeDXR GeomSidecar: overlapped+mmap-ro indexed {} .g6rg files ({} archives, {} geometries, 0 heap index commit) from {}",
            files.len(),
            archive_key_to_id.len(),
            total_geoms,
            sidecar_dir.display()
        ));

        SidecarRegistry {
            files,
            archive_key_to_id,
            gid_to_locs,
        }
    })
}

const SIDECAR_SCRATCH_MAX_CAP: usize = 4 * 1024 * 1024;
const SIDECAR_SCRATCH_TRIM_CAP: usize = 256 * 1024;

/// Per-thread reusable buffers, Win32 overlapped I/O event, and `zlib_rs::Inflate` instance.
/// Eliminates per-record heap alloc/zeroing (both `uncomp_len` and `42 KiB` `Inflate` window)
/// across both `gta6-sidecar-predec` background workers and `REC_WRK` render threads.
struct SidecarDecodeScratch {
    comp_buf: Vec<u8>,
    raw_buf: Vec<u8>,
    packed_buf: Vec<u8>,
    inflater: Option<zlib_rs::Inflate>,
    zstd_dctx: Option<zstd_safe::DCtx<'static>>,
    io_event: HANDLE,
}

impl SidecarDecodeScratch {
    const fn new() -> Self {
        Self {
            comp_buf: Vec::new(),
            raw_buf: Vec::new(),
            packed_buf: Vec::new(),
            inflater: None,
            zstd_dctx: None,
            io_event: std::ptr::null_mut(),
        }
    }

    #[inline]
    fn ensure_io_event(&mut self) -> Option<HANDLE> {
        if self.io_event.is_null() {
            let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if ev.is_null() {
                return None;
            }
            self.io_event = ev;
        }
        Some(self.io_event)
    }

    #[inline]
    fn trim_vec(v: &mut Vec<u8>) {
        if v.capacity() > SIDECAR_SCRATCH_MAX_CAP {
            v.clear();
            v.shrink_to(SIDECAR_SCRATCH_TRIM_CAP);
        }
    }

    #[inline]
    fn trim_oversized(&mut self) {
        Self::trim_vec(&mut self.comp_buf);
        Self::trim_vec(&mut self.raw_buf);
        Self::trim_vec(&mut self.packed_buf);
    }
}

impl Drop for SidecarDecodeScratch {
    fn drop(&mut self) {
        if !self.io_event.is_null() {
            unsafe {
                let _ = CloseHandle(self.io_event);
            }
            self.io_event = std::ptr::null_mut();
        }
    }
}

thread_local! {
    static TLS_SIDECAR_SCRATCH: RefCell<SidecarDecodeScratch> =
        const { RefCell::new(SidecarDecodeScratch::new()) };
}

fn read_exact_at_overlapped(
    file: &OverlappedSidecarHandle,
    mut offset: u64,
    mut dst: &mut [u8],
    io_event: HANDLE,
) -> bool {
    while !dst.is_empty() {
        let to_read = dst.len().min(0x4000_0000) as u32;
        let mut ov = WinOverlapped {
            internal: 0,
            internal_high: 0,
            offset: offset as u32,
            offset_high: (offset >> 32) as u32,
            h_event: io_event,
        };
        let mut nread: u32 = 0;
        let ok = unsafe {
            ReadFile(
                file.raw(),
                dst.as_mut_ptr().cast(),
                to_read,
                &mut nread,
                &mut ov,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(0) as u32;
            if err == WIN32_ERROR_IO_PENDING {
                let wait_ok = unsafe { GetOverlappedResult(file.raw(), &ov, &mut nread, 1) };
                if wait_ok == 0 {
                    return false;
                }
            } else {
                return false;
            }
        } else if nread == 0 && ov.internal_high > 0 {
            nread = ov.internal_high as u32;
        }
        if nread == 0 {
            return false;
        }
        let n = (nread as usize).min(dst.len());
        offset = offset.wrapping_add(n as u64);
        dst = &mut dst[n..];
    }
    true
}

#[inline]
fn inflate_exact_reused(
    inf: &mut zlib_rs::Inflate,
    dst: &mut [u8],
    src: &[u8],
) -> Result<usize, zlib_rs::InflateError> {
    inf.reset(true);
    let mut in_pos = 0usize;
    let mut out_pos = 0usize;
    loop {
        match inf.decompress(
            &src[in_pos..],
            &mut dst[out_pos..],
            zlib_rs::InflateFlush::NoFlush,
        ) {
            Ok(zlib_rs::Status::StreamEnd) => return Ok(inf.total_out() as usize),
            Ok(zlib_rs::Status::Ok) => {
                let new_in = inf.total_in() as usize;
                let new_out = inf.total_out() as usize;
                if new_in == in_pos && new_out == out_pos {
                    return Err(zlib_rs::InflateError::DataError);
                }
                in_pos = new_in;
                out_pos = new_out;
            }
            Ok(zlib_rs::Status::BufError) => return Err(zlib_rs::InflateError::DataError),
            Err(e) => return Err(e),
        }
    }
}

/// Decodes `rec` directly from the overlapped `.g6rg` handle into `scratch`'s reusable buffers
/// (ZERO `FileObject->Lock` serialization, ZERO per-record `42 KiB` `Inflate` alloc/zero, ZERO
/// intermediate `raw` heap alloc) and returns a slice borrowing the decoded raw geometry bytes.
fn read_and_decode_into_scratch<'a>(
    reg: &SidecarRegistry,
    rec: &DiskGeomRecord,
    scratch: &'a mut SidecarDecodeScratch,
) -> Option<&'a [u8]> {
    let fh = reg.files.get(rec.file_idx as usize)?;
    if rec.comp_len == 0 || rec.uncomp_len == 0 {
        return None;
    }
    let io_ev = scratch.ensure_io_event()?;
    let clen = rec.comp_len as usize;
    let ulen = rec.uncomp_len as usize;
    if scratch.comp_buf.len() < clen {
        scratch.comp_buf.resize(clen, 0);
    }
    if !read_exact_at_overlapped(&fh.file, rec.data_offset, &mut scratch.comp_buf[..clen], io_ev) {
        return None;
    }
    let is_zlib = (rec.flags & GEOM_FLAG_PAYLOAD_ZLIB) != 0;
    let is_zstd = (rec.flags & GEOM_FLAG_PAYLOAD_ZSTD) != 0;
    if is_zlib && is_zstd {
        return None;
    }
    if is_zstd {
        if scratch.raw_buf.len() < ulen {
            scratch.raw_buf.resize(ulen, 0);
        }
        let dctx = scratch
            .zstd_dctx
            .get_or_insert_with(zstd_safe::DCtx::create);
        match dctx.decompress(&mut scratch.raw_buf[..ulen], &scratch.comp_buf[..clen]) {
            Ok(got) if got == ulen => Some(&scratch.raw_buf[..ulen]),
            other => {
                safety::log_line(&format!(
                    "WARN: NativeDXR GeomSidecar zstd decompress failed ({other:?}, exp={ulen})"
                ));
                None
            }
        }
    } else if is_zlib {
        if scratch.raw_buf.len() < ulen {
            scratch.raw_buf.resize(ulen, 0);
        }
        let inf = scratch
            .inflater
            .get_or_insert_with(|| zlib_rs::Inflate::new(true, 15));
        match inflate_exact_reused(inf, &mut scratch.raw_buf[..ulen], &scratch.comp_buf[..clen]) {
            Ok(got) if got == ulen => Some(&scratch.raw_buf[..ulen]),
            other => {
                safety::log_line(&format!(
                    "WARN: NativeDXR GeomSidecar zlib inflate failed ({other:?}, exp={ulen})"
                ));
                None
            }
        }
    } else if clen == ulen {
        Some(&scratch.comp_buf[..clen])
    } else {
        None
    }
}

fn decode_and_pack_record(
    reg: &SidecarRegistry,
    rec: &DiskGeomRecord,
    layout: &PackedGeomLayout,
    dst_packed: &mut Vec<u8>,
) -> bool {
    TLS_SIDECAR_SCRATCH.with(|cell| {
        let mut s = cell.borrow_mut();
        let ok = if let Some(raw) = read_and_decode_into_scratch(reg, rec, &mut s) {
            pack_decoded_into(layout, raw, dst_packed)
        } else {
            false
        };
        s.trim_oversized();
        ok
    })
}

/// Zero-allocation `REC_WRK` cache-miss path: reads, inflates, packs into TLS `packed_buf`, and
/// uploads into static `DEFAULT` GPU memory without a single per-record heap allocation.
fn decode_pack_and_upload_scratch(
    reg: &SidecarRegistry,
    rec: &DiskGeomRecord,
    layout: &PackedGeomLayout,
) -> Option<(StaticDefaultBacking, u64, u16)> {
    TLS_SIDECAR_SCRATCH.with(|cell| {
        let mut s = cell.borrow_mut();
        let fh = reg.files.get(rec.file_idx as usize)?;
        if rec.comp_len == 0 || rec.uncomp_len == 0 {
            return None;
        }
        let io_ev = s.ensure_io_event()?;
        let clen = rec.comp_len as usize;
        let ulen = rec.uncomp_len as usize;
        if s.comp_buf.len() < clen {
            s.comp_buf.resize(clen, 0);
        }
        if !read_exact_at_overlapped(&fh.file, rec.data_offset, &mut s.comp_buf[..clen], io_ev) {
            s.trim_oversized();
            return None;
        }
        let is_zlib = (rec.flags & GEOM_FLAG_PAYLOAD_ZLIB) != 0;
        let is_zstd = (rec.flags & GEOM_FLAG_PAYLOAD_ZSTD) != 0;
        let packed_ok = if is_zlib && is_zstd {
            false
        } else if is_zstd {
            if s.raw_buf.len() < ulen {
                s.raw_buf.resize(ulen, 0);
            }
            let SidecarDecodeScratch {
                comp_buf,
                raw_buf,
                packed_buf,
                zstd_dctx,
                ..
            } = &mut *s;
            let dctx = zstd_dctx.get_or_insert_with(zstd_safe::DCtx::create);
            match dctx.decompress(&mut raw_buf[..ulen], &comp_buf[..clen]) {
                Ok(got) if got == ulen => pack_decoded_into(layout, &raw_buf[..ulen], packed_buf),
                other => {
                    safety::log_line(&format!(
                        "WARN: NativeDXR GeomSidecar zstd decompress failed ({other:?}, exp={ulen})"
                    ));
                    false
                }
            }
        } else if is_zlib {
            if s.raw_buf.len() < ulen {
                s.raw_buf.resize(ulen, 0);
            }
            let SidecarDecodeScratch {
                comp_buf,
                raw_buf,
                packed_buf,
                inflater,
                ..
            } = &mut *s;
            let inf = inflater.get_or_insert_with(|| zlib_rs::Inflate::new(true, 15));
            match inflate_exact_reused(inf, &mut raw_buf[..ulen], &comp_buf[..clen]) {
                Ok(got) if got == ulen => pack_decoded_into(layout, &raw_buf[..ulen], packed_buf),
                other => {
                    safety::log_line(&format!(
                        "WARN: NativeDXR GeomSidecar zlib inflate failed ({other:?}, exp={ulen})"
                    ));
                    false
                }
            }
        } else if clen == ulen {
            let SidecarDecodeScratch {
                comp_buf,
                packed_buf,
                ..
            } = &mut *s;
            pack_decoded_into(layout, &comp_buf[..clen], packed_buf)
        } else {
            false
        };
        let res = if packed_ok {
            buffer::alloc_and_upload_static_default(&s.packed_buf)
        } else {
            None
        };
        s.trim_oversized();
        res
    })
}

#[cfg(test)]
fn read_and_decode_record(reg: &SidecarRegistry, rec: &DiskGeomRecord) -> Option<Vec<u8>> {
    TLS_SIDECAR_SCRATCH.with(|cell| {
        let mut s = cell.borrow_mut();
        let res = read_and_decode_into_scratch(reg, rec, &mut s).map(|b| b.to_vec());
        s.trim_oversized();
        res
    })
}

// =============================================================================
// Direct `datResource` (`[rsc + 0x08] = str_index`) -> Archive & Entry Lookup
// =============================================================================

#[derive(Clone, Copy)]
struct PlaceRscCtx {
    archive_id: Option<u32>,
    entry_idx: u32,
}

thread_local! {
    static TLS_LAST_STR_CTX: Cell<(u32, PlaceRscCtx)> = const {
        Cell::new((
            0xFFFF_FFFF,
            PlaceRscCtx {
                archive_id: None,
                entry_idx: 0,
            },
        ))
    };
}

unsafe fn lookup_str_index_ctx_cached(str_index: u32) -> PlaceRscCtx {
    let masked = str_index & 0x0FFF_FFFF;
    if masked == 0x0FFF_FFFF {
        return PlaceRscCtx {
            archive_id: None,
            entry_idx: 0,
        };
    }
    TLS_LAST_STR_CTX.with(|cell| {
        let (last_idx, last_ctx) = cell.get();
        if last_idx == masked {
            return last_ctx;
        }
        let ctx = unsafe { resolve_str_index_to_ctx(masked) };
        cell.set((masked, ctx));
        ctx
    })
}

unsafe fn resolve_str_index_to_ctx(str_index: u32) -> PlaceRscCtx {
    let base = exe_base();
    if base == 0 {
        return PlaceRscCtx {
            archive_id: None,
            entry_idx: 0,
        };
    }
    type StrIdxToHandleFn = unsafe extern "C" fn(*mut u32, u32);
    type HandleToCollectionFn = unsafe extern "C" fn(usize, u32) -> *const u8;

    let mut handle: u32 = 0xFFFF_FFFF;
    let get_handle: StrIdxToHandleFn =
        unsafe { std::mem::transmute(base + RVA_STR_INDEX_TO_PACKFILE_HANDLE) };
    unsafe { get_handle(&mut handle, str_index) };
    if handle == 0xFFFF_FFFF {
        return PlaceRscCtx {
            archive_id: None,
            entry_idx: 0,
        };
    }
    let entry_idx = handle & 0xFFFF;
    let mgr = unsafe { *((base + RVA_PACKFILE_MGR_PTR) as *const usize) };
    if mgr == 0 {
        return PlaceRscCtx {
            archive_id: None,
            entry_idx,
        };
    }
    let get_col: HandleToCollectionFn =
        unsafe { std::mem::transmute(base + RVA_HANDLE_TO_COLLECTION) };
    let col = unsafe { get_col(mgr, handle) };
    if col.is_null() {
        return PlaceRscCtx {
            archive_id: None,
            entry_idx,
        };
    }
    // Only RPF9 `fiPackfileHdr` collections carry offline `.g6rg` geometry sidecars; loose
    // streamers (`RawStreamer`, custom mod collections) return cleanly with `archive_id: None`.
    let col_tbl = unsafe { *(col as *const usize) };
    if col_tbl != base.wrapping_add(crate::rpf9_verify::RVA_FIPACKFILE_HDR_TABLE) {
        return PlaceRscCtx {
            archive_id: None,
            entry_idx,
        };
    }
    let pf = unsafe { *(col.add(0x58) as *const *const u8) };
    let Some(key) = (unsafe { resolve_canonical_archive_key(pf) }) else {
        return PlaceRscCtx {
            archive_id: None,
            entry_idx,
        };
    };
    let archive_id = registry().archive_key_to_id.get(&key).copied();
    PlaceRscCtx {
        archive_id,
        entry_idx,
    }
}

/// Computes the exact RSC `sys_seg` (`tag == 5`) byte offset of `geom_ptr` by inverting RAGE's
/// multi-chunk `datResourceMap` address fixup (`0x04da62d0` / `0x04db8d90`).
unsafe fn compute_geom_sys_off(geom_ptr: usize, rsc: *const u8) -> Option<u32> {
    if geom_ptr == 0 || rsc.is_null() {
        return None;
    }
    let map = unsafe { *(rsc as *const *const u8) };
    if map.is_null() {
        return None;
    }
    let num_virt = (unsafe { *map } as usize).min(64);
    let gva = geom_ptr as u64;
    for i in 0..num_virt {
        let chunk = unsafe { map.add(0x10 + i * 0x18) };
        let src_addr = unsafe { *(chunk as *const u64) };
        let dest_ptr = unsafe { *(chunk.add(0x08) as *const u64) };
        let size = unsafe { *(chunk.add(0x10) as *const u64) };
        if (src_addr >> 28) == 5 && gva >= dest_ptr && gva < dest_ptr.saturating_add(size) {
            let base_off = src_addr & 0x0FFF_FFFF;
            let off = base_off.saturating_add(gva - dest_ptr);
            if off <= u32::MAX as u64 {
                return Some(off as u32);
            }
        }
    }
    None
}

pub(crate) enum DetachedSidecar {
    Uploaded(StaticDefaultBacking, u64),
    Unuploaded(PredecodeKey),
}

fn remove_live_geom_entry(
    st: &mut LiveSidecarState,
    geom_key: usize,
) -> Option<DetachedSidecar> {
    let entry = st.by_geom.remove(&geom_key)?;
    st.by_addr.remove(&geom_key);
    let _ = SIDECAR_REGISTERED_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
        Some(c.saturating_sub(1))
    });
    let Some(up) = entry.uploaded else {
        return Some(DetachedSidecar::Unuploaded(PredecodeKey::from_rec(&entry.rec)));
    };
    let primary_va = if up.asset.vb_float3_va != 0 {
        st.by_sidecar_va.remove(&up.asset.vb_float3_va);
        st.by_static_va_to_geom.remove(&up.asset.vb_float3_va);
        up.asset.vb_float3_va
    } else if up.asset.ib_norm_va != 0 {
        st.by_sidecar_va.remove(&up.asset.ib_norm_va);
        if up.asset.ib_swap_va != 0 && up.asset.ib_swap_va != up.asset.ib_norm_va {
            st.by_sidecar_va.remove(&up.asset.ib_swap_va);
        }
        up.asset.ib_norm_va
    } else {
        0
    };
    if primary_va != 0 {
        SIDECAR_FREE_EPOCH.fetch_add(1, Ordering::Release);
    }
    let _ = SIDECAR_LIVE_COUNT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
        Some(c.saturating_sub(1))
    });
    let _ = SIDECAR_UPLOADED_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
        Some(c.saturating_sub(up.uploaded_bytes))
    });
    Some(DetachedSidecar::Uploaded(up.backing, primary_va))
}

/// Wraps `0x04ec528b` (`jmp 0x04ec52e0`, sole entry to `grmGeometry::Place(this, rsc)`).
/// Registers only the lightweight disk record metadata (`uploaded: None`); GPU upload happens
/// lazily on first BLAS build in `lookup_geom_sidecar`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_grm_geometry_place(geom_ptr: *mut u8, rsc: *const u8) {
    let base = exe_base();
    if base != 0 {
        type OrigPlaceFn = unsafe extern "C" fn(*mut u8, *const u8);
        let orig: OrigPlaceFn = unsafe { std::mem::transmute(base + RVA_GRM_GEOMETRY_PLACE) };
        unsafe { orig(geom_ptr, rsc) };
    }
    if geom_ptr.is_null() || rsc.is_null() {
        return;
    }

    let raw_str_index = unsafe { *(rsc.add(0x08) as *const u32) };
    let PlaceRscCtx {
        archive_id: Some(aid),
        entry_idx,
    } = (unsafe { lookup_str_index_ctx_cached(raw_str_index) })
    else {
        return;
    };
    let Some(geom_sys_off) = (unsafe { compute_geom_sys_off(geom_ptr as usize, rsc) }) else {
        return;
    };

    let reg = registry();
    let Some(rec) = reg.lookup_record(aid, entry_idx, geom_sys_off) else {
        return;
    };

    let geom_key = geom_ptr as usize;
    let entry_gen = SIDECAR_ENTRY_GEN.fetch_add(1, Ordering::Relaxed);
    let prev_removed = {
        let mut st = live_state().write();
        let prev = remove_live_geom_entry(&mut st, geom_key);
        st.by_addr.insert(geom_key);
        st.by_geom.insert(
            geom_key,
            LiveSidecarGeom {
                entry_gen,
                aid,
                entry_idx,
                geom_sys_off,
                rec,
                last_touch_frame: AtomicU64::new(crate::present::current_frame()),
                uploaded: None,
            },
        );
        SIDECAR_REGISTERED_COUNT.fetch_add(1, Ordering::Release);
        prev
    };
    match prev_removed {
        Some(DetachedSidecar::Uploaded(old, old_va)) => {
            if old_va != 0 {
                crate::dxr::on_sidecar_va_freed(old_va);
            }
            buffer::free_static_default(old);
        }
        Some(DetachedSidecar::Unuploaded(k)) => {
            if k != PredecodeKey::from_rec(&rec) {
                evict_predecoded_keys(&[k], false);
            }
        }
        None => {}
    }

    enqueue_predecode(rec);

    let hits = SIDECAR_HIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if hits <= 8 || hits == 100 || hits == 1000 {
        safety::log_line(&format!(
            "NativeDXR GeomSidecar: registered lazy #{hits} geom={geom_key:#x} aid={aid} entry={entry_idx} sys_off={geom_sys_off:#x} verts={} idxs={} uncomp={}",
            rec.vertex_count, rec.index_count, rec.uncomp_len
        ));
    }
}

/// Wraps `0x0260561b` and `0x04fafbcb` (`call 0x04fafbf0`, sole callers of `~grmGeometry`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_grm_geometry_dtor(geom_ptr: *mut u8) {
    if !geom_ptr.is_null() && SIDECAR_REGISTERED_COUNT.load(Ordering::Acquire) > 0 {
        let old = {
            let mut st = live_state().write();
            remove_live_geom_entry(&mut st, geom_ptr as usize)
        };
        match old {
            Some(DetachedSidecar::Uploaded(b, old_va)) => {
                if old_va != 0 {
                    crate::dxr::on_sidecar_va_freed(old_va);
                }
                buffer::free_static_default(b);
            }
            Some(DetachedSidecar::Unuploaded(k)) => {
                evict_predecoded_keys(&[k], true);
            }
            None => {}
        }
    }
    let base = exe_base();
    if base != 0 {
        type OrigDtorFn = unsafe extern "C" fn(*mut u8);
        let orig: OrigDtorFn = unsafe { std::mem::transmute(base + RVA_GRM_GEOMETRY_DTOR) };
        unsafe { orig(geom_ptr) };
    }
}

/// Phase 1 (pure in-memory detach, safe under `VMEM_OS_LOCK`): removes any registered geometry
/// sidecars (pending or uploaded) whose `grmGeometry` (`0x48` B) overlaps `runs` and returns
/// uploaded GPU backings + dead predecode keys for Phase 2 retirement.
pub(crate) fn detach_va_unmap_batch(runs: &[(u64, u64)]) -> Vec<DetachedSidecar> {
    if runs.is_empty() || SIDECAR_REGISTERED_COUNT.load(Ordering::Acquire) == 0 {
        return Vec::new();
    }
    {
        let st = live_state().read();
        let has_hit = runs.iter().any(|&(addr, len)| {
            if addr == 0 || len == 0 {
                return false;
            }
            let lo = (addr.saturating_sub(0x48)) as usize;
            let hi = (addr.saturating_add(len)) as usize;
            st.by_addr.range(lo..hi).any(|&k| {
                let g = k as u64;
                g < addr.saturating_add(len) && g.saturating_add(0x48) > addr
            })
        });
        if !has_hit {
            return Vec::new();
        }
    }
    let mut to_free = Vec::new();
    {
        let mut st = live_state().write();
        let mut keys = Vec::new();
        for &(addr, len) in runs {
            if addr == 0 || len == 0 {
                continue;
            }
            let lo = (addr.saturating_sub(0x48)) as usize;
            let hi = (addr.saturating_add(len)) as usize;
            for &k in st.by_addr.range(lo..hi) {
                let g = k as u64;
                if g < addr.saturating_add(len) && g.saturating_add(0x48) > addr {
                    keys.push(k);
                }
            }
        }
        for k in keys {
            if let Some(removed) = remove_live_geom_entry(&mut st, k) {
                to_free.push(removed);
            }
        }
    }
    to_free
}

/// Phase 2 (runs OUTSIDE `VMEM_OS_LOCK`): notifies `dxr::StaticBlasLru`, frees GPU buffers,
/// and evicts dead un-uploaded predecoded RAM entries in one batch (retaining confirmed
/// `hot_repeat` cycled LOD keys).
pub(crate) fn finish_va_unmap_batch(to_free: Vec<DetachedSidecar>) {
    let mut dead_predec: Vec<PredecodeKey> = Vec::new();
    for item in to_free {
        match item {
            DetachedSidecar::Uploaded(b, old_va) => {
                if old_va != 0 {
                    crate::dxr::on_sidecar_va_freed(old_va);
                }
                buffer::free_static_default(b);
            }
            DetachedSidecar::Unuploaded(k) => {
                dead_predec.push(k);
            }
        }
    }
    if !dead_predec.is_empty() {
        evict_predecoded_keys(&dead_predec, false);
    }
}

/// Batched VA unmap handler across all sorted `[va, va + bytes)` runs (1 read/write lock).
pub fn on_va_unmap_batch(runs: &[(u64, u64)]) {
    let to_free = detach_va_unmap_batch(runs);
    if !to_free.is_empty() {
        finish_va_unmap_batch(to_free);
    }
}

/// Retires any registered geometry sidecar entries (and GPU allocations if uploaded) whose
/// `grmGeometry` (`0x48` B) resides in `[addr, addr + len)` when `pgStreamer` unmaps streamed
/// virtual pages without invoking C++ dtors.
pub fn on_va_unmap(addr: u64, len: u64) {
    if addr == 0 || len == 0 {
        return;
    }
    on_va_unmap_batch(&[(addr, len)]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn build_record_bytes(
        local_aid: u32,
        entry_idx: u32,
        geom_sys_off: u32,
        flags: u16,
        vtx: u32,
        idx: u32,
        data_off: u64,
        comp: u32,
        uncomp: u32,
    ) -> [u8; G6RG_RECORD_LEN] {
        let mut b = [0u8; G6RG_RECORD_LEN];
        b[0..4].copy_from_slice(&local_aid.to_le_bytes());
        b[4..8].copy_from_slice(&entry_idx.to_le_bytes());
        b[8..12].copy_from_slice(&geom_sys_off.to_le_bytes());
        b[12..14].copy_from_slice(&flags.to_le_bytes());
        b[16..20].copy_from_slice(&vtx.to_le_bytes());
        b[20..24].copy_from_slice(&idx.to_le_bytes());
        b[24..32].copy_from_slice(&data_off.to_le_bytes());
        b[32..36].copy_from_slice(&comp.to_le_bytes());
        b[36..40].copy_from_slice(&uncomp.to_le_bytes());
        b
    }

    #[test]
    fn r3_bsearch_and_mmap_roundtrip() {
        let payload = [0xABu8; 48];
        let payload_off = G6RG_HEADER_LEN;
        let payload_len = payload.len() as u64;
        let arch_off = payload_off + payload_len;
        let mut arch_tbl = Vec::new();
        for name in ["alpha.rpf", "beta.rpf"] {
            arch_tbl.extend_from_slice(&(name.len() as u16).to_le_bytes());
            arch_tbl.extend_from_slice(name.as_bytes());
        }
        let geom_index_off = arch_off + arch_tbl.len() as u64;
        let recs = [
            build_record_bytes(0, 1, 0x100, GEOM_FLAG_HAS_VB_FLOAT3, 4, 0, payload_off, 48, 48),
            build_record_bytes(0, 5, 0x200, GEOM_FLAG_HAS_IB_R16, 0, 24, payload_off, 48, 48),
            build_record_bytes(1, 2, 0x080, GEOM_FLAG_HAS_VB_FLOAT3, 4, 0, payload_off, 48, 48),
        ];
        let block_hashes_off = geom_index_off + (recs.len() * G6RG_RECORD_LEN) as u64;
        let total_len = block_hashes_off;

        let mut hdr = [0u8; 64];
        hdr[0..4].copy_from_slice(G6RG_MAGIC);
        hdr[4..8].copy_from_slice(&G6RG_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&2u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&(recs.len() as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&payload_len.to_le_bytes());
        hdr[24..32].copy_from_slice(&arch_off.to_le_bytes());
        hdr[32..40].copy_from_slice(&geom_index_off.to_le_bytes());
        hdr[40..48].copy_from_slice(&block_hashes_off.to_le_bytes());
        hdr[56..64].copy_from_slice(&total_len.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!(
            "gta6_test_r3_{}.g6rg",
            std::process::id()
        ));
        {
            let mut f = File::create(&tmp).unwrap();
            f.write_all(&hdr).unwrap();
            f.write_all(&payload).unwrap();
            f.write_all(&arch_tbl).unwrap();
            for r in &recs {
                f.write_all(r).unwrap();
            }
        }
        let mut key_to_id = FxHashMap::default();
        let mut gid_to_locs = Vec::new();
        let (fh, n) = open_g6rg(&tmp, 0, &mut key_to_id, &mut gid_to_locs).unwrap();
        assert_eq!(n, 3);
        let reg = SidecarRegistry {
            files: vec![fh],
            archive_key_to_id: key_to_id,
            gid_to_locs,
        };
        let aid0 = reg.archive_key_to_id["alpha.rpf"];
        let aid1 = reg.archive_key_to_id["beta.rpf"];
        assert_eq!(reg.lookup_record(aid0, 1, 0x100).unwrap().vertex_count, 4);
        assert_eq!(reg.lookup_record(aid0, 5, 0x200).unwrap().index_count, 24);
        assert_eq!(reg.lookup_record(aid1, 2, 0x080).unwrap().vertex_count, 4);
        assert!(reg.lookup_record(aid0, 1, 0x104).is_none());
        assert!(reg.lookup_record(aid1, 9, 0x000).is_none());
        let rec = reg.lookup_record(aid0, 1, 0x100).unwrap();
        let dec = read_and_decode_record(&reg, &rec).unwrap();
        assert_eq!(dec.as_slice(), &payload);
        drop(reg);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn predecoded_cache_bounds_eviction_take_and_pack_layout() {
        let rec = DiskGeomRecord {
            file_idx: 0,
            flags: GEOM_FLAG_HAS_VB_FLOAT3 | GEOM_FLAG_HAS_IB_R16,
            vertex_count: 1, // 12B -> aligned 16B
            index_count: 3,  // 6B -> aligned 16B
            data_offset: 64,
            comp_len: 18,
            uncomp_len: 18,
        };
        let layout = compute_packed_layout(&rec).expect("valid layout");
        assert_eq!(layout.vb_off, 0);
        assert_eq!(layout.ib_off, 16);
        assert_eq!(layout.total_packed, 32);
        let mut packed = Vec::new();
        let raw: Vec<u8> = (1u8..=18u8).collect();
        assert!(pack_decoded_into(&layout, &raw, &mut packed));
        assert_eq!(packed.len(), 32);
        assert_eq!(&packed[0..12], &raw[0..12]);
        assert_eq!(&packed[12..16], &[0, 0, 0, 0]);
        assert_eq!(&packed[16..22], &raw[12..18]);

        let mut cache = PredecodedCache::new(64);
        let k1 = PredecodeKey { file_idx: 0, flags: 1, comp_len: 10, uncomp_len: 32, data_offset: 100 };
        let k2 = PredecodeKey { file_idx: 0, flags: 1, comp_len: 10, uncomp_len: 32, data_offset: 200 };
        let k3 = PredecodeKey { file_idx: 0, flags: 1, comp_len: 10, uncomp_len: 32, data_offset: 300 };
        cache.insert(k1, vec![1u8; 32]);
        cache.insert(k2, vec![2u8; 32]);
        assert_eq!(cache.total_bytes, 64);
        // `touch_if_present(&k1)` promotes k1 to MRU so inserting k3 evicts true LRU (k2)
        assert!(cache.touch_if_present(&k1));
        assert!(!cache.touch_if_present(&k3));
        cache.insert(k3, vec![3u8; 32]);
        assert!(cache.contains(&k1));
        assert!(!cache.contains(&k2));
        assert!(cache.contains(&k3));
        assert_eq!(cache.total_bytes, 64);
        // Consuming `take(&k1)` frees cache headroom immediately upon GPU upload
        assert_eq!(cache.take(&k1).unwrap().len(), 32);
        assert_eq!(cache.total_bytes, 32);
        // Normal dtor evicts k3 and records it in `recent_dtor`; re-place promotes it to `hot_repeat`
        assert!(cache.evict_unless_hot_repeat(&k3, true));
        assert!(!cache.contains(&k3));
        assert!(!cache.on_place_check(&k3)); // miss -> promotes to hot_repeat
        cache.insert(k3, vec![3u8; 32]);
        // Subsequent dtor retains confirmed `hot_repeat` k3 and next place hits cache in O(1)!
        assert!(!cache.evict_unless_hot_repeat(&k3, true));
        assert!(cache.contains(&k3));
        assert!(cache.on_place_check(&k3));
        cache.clear();
        assert_eq!(cache.total_bytes, 0);
    }

    #[test]
    fn bug34_sidecar_predecode_and_trim_gated_by_sys_ram_tight_on_high() {
        use crate::mem_pressure::PressureLevel;

        // Normal: always allowed, never trimmed.
        assert!(predecode_allowed_eval(PressureLevel::Normal, false));
        assert!(predecode_allowed_eval(PressureLevel::Normal, true));
        assert!(!should_trim_predecode_for_pressure_eval(PressureLevel::Normal, false));
        assert!(!should_trim_predecode_for_pressure_eval(PressureLevel::Normal, true));

        // Moderate & High: VRAM-only (sys_ram_tight == false) MUST keep predecode allowed and NOT clear cache.
        assert!(predecode_allowed_eval(PressureLevel::Moderate, false));
        assert!(!should_trim_predecode_for_pressure_eval(PressureLevel::Moderate, false));
        assert!(predecode_allowed_eval(PressureLevel::High, false));
        assert!(!should_trim_predecode_for_pressure_eval(PressureLevel::High, false));

        // Moderate & High with tight host RAM/commit (sys_ram_tight == true): pause & trim cleanly.
        assert!(!predecode_allowed_eval(PressureLevel::Moderate, true));
        assert!(should_trim_predecode_for_pressure_eval(PressureLevel::Moderate, true));
        assert!(!predecode_allowed_eval(PressureLevel::High, true));
        assert!(should_trim_predecode_for_pressure_eval(PressureLevel::High, true));

        // Critical: VRAM-only (sys_ram_tight == false) MUST keep predecode allowed & untrimmed;
        // RAM-tight Critical (sys_ram_tight == true) pauses & trims cleanly.
        assert!(predecode_allowed_eval(PressureLevel::Critical, false));
        assert!(!should_trim_predecode_for_pressure_eval(PressureLevel::Critical, false));
        assert!(!predecode_allowed_eval(PressureLevel::Critical, true));
        assert!(should_trim_predecode_for_pressure_eval(PressureLevel::Critical, true));
    }

    #[test]
    fn overlapped_concurrent_zlib_sidecar_decode_and_pack() {
        use std::sync::Arc;

        // Build a .g6rg fixture with 16 distinct zlib-compressed VB+IB geometries (varying sizes)
        // and verify 8 concurrent threads reading & inflating through the single OverlappedSidecarHandle.
        const N_GEOMS: usize = 16;
        let mut payload_blob: Vec<u8> = Vec::new();
        let mut expected_packed: Vec<Vec<u8>> = Vec::with_capacity(N_GEOMS);
        let mut recs: Vec<[u8; G6RG_RECORD_LEN]> = Vec::with_capacity(N_GEOMS);

        for g in 0..N_GEOMS {
            let vtx = (17 + g * 19) as u32;
            let idx = (21 + g * 15) as u32; // multiple of 3, non-16B-aligned lengths exercise padding!
            let vb_len = (vtx as usize) * 12;
            let ib_len = (idx as usize) * 2;
            let raw_len = vb_len + ib_len;
            let mut raw = vec![0u8; raw_len];
            for (k, b) in raw.iter_mut().enumerate() {
                *b = ((g * 43 + k * 11 + (k >> 5)) & 0xFF) as u8;
            }
            let mut comp = vec![0u8; zlib_rs::compress_bound(raw_len)];
            let clen = zlib_rs::compress_slice(&mut comp, &raw, zlib_rs::DeflateConfig::new(1))
                .0
                .len();
            let data_off = G6RG_HEADER_LEN + payload_blob.len() as u64;
            payload_blob.extend_from_slice(&comp[..clen]);

            let flags = GEOM_FLAG_HAS_VB_FLOAT3 | GEOM_FLAG_HAS_IB_R16 | GEOM_FLAG_PAYLOAD_ZLIB;
            recs.push(build_record_bytes(
                0,
                g as u32,
                (g as u32) * 0x100,
                flags,
                vtx,
                idx,
                data_off,
                clen as u32,
                raw_len as u32,
            ));
            let rec_meta = DiskGeomRecord {
                file_idx: 0,
                flags,
                vertex_count: vtx,
                index_count: idx,
                data_offset: data_off,
                comp_len: clen as u32,
                uncomp_len: raw_len as u32,
            };
            let layout = compute_packed_layout(&rec_meta).unwrap();
            let mut packed = Vec::new();
            assert!(pack_decoded_into(&layout, &raw, &mut packed));
            expected_packed.push(packed);
        }

        let payload_len = payload_blob.len() as u64;
        let arch_off = G6RG_HEADER_LEN + payload_len;
        let mut arch_tbl = Vec::new();
        let name = "stream_city.rpf";
        arch_tbl.extend_from_slice(&(name.len() as u16).to_le_bytes());
        arch_tbl.extend_from_slice(name.as_bytes());
        let geom_index_off = arch_off + arch_tbl.len() as u64;
        let block_hashes_off = geom_index_off + (recs.len() * G6RG_RECORD_LEN) as u64;
        let total_len = block_hashes_off;

        let mut hdr = [0u8; 64];
        hdr[0..4].copy_from_slice(G6RG_MAGIC);
        hdr[4..8].copy_from_slice(&G6RG_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&(recs.len() as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&payload_len.to_le_bytes());
        hdr[24..32].copy_from_slice(&arch_off.to_le_bytes());
        hdr[32..40].copy_from_slice(&geom_index_off.to_le_bytes());
        hdr[40..48].copy_from_slice(&block_hashes_off.to_le_bytes());
        hdr[56..64].copy_from_slice(&total_len.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!(
            "gta6_test_sidecar_ov_{}.g6rg",
            std::process::id()
        ));
        {
            let mut f = File::create(&tmp).unwrap();
            f.write_all(&hdr).unwrap();
            f.write_all(&payload_blob).unwrap();
            f.write_all(&arch_tbl).unwrap();
            for r in &recs {
                f.write_all(r).unwrap();
            }
        }

        let mut key_to_id = FxHashMap::default();
        let mut gid_to_locs = Vec::new();
        let (fh, n) = open_g6rg(&tmp, 0, &mut key_to_id, &mut gid_to_locs).unwrap();
        assert_eq!(n, N_GEOMS);
        let reg = Arc::new(SidecarRegistry {
            files: vec![fh],
            archive_key_to_id: key_to_id,
            gid_to_locs,
        });
        let exp = Arc::new(expected_packed);
        let aid = reg.archive_key_to_id[name];

        let mut threads = Vec::new();
        for tid in 0..8usize {
            let reg_c = Arc::clone(&reg);
            let exp_c = Arc::clone(&exp);
            threads.push(std::thread::spawn(move || {
                let mut packed = Vec::new();
                for iter in 0..48usize {
                    let g = (tid * 5 + iter * 3) % N_GEOMS;
                    let rec = reg_c.lookup_record(aid, g as u32, (g as u32) * 0x100).unwrap();
                    let layout = compute_packed_layout(&rec).unwrap();
                    assert!(decode_and_pack_record(&reg_c, &rec, &layout, &mut packed));
                    assert_eq!(packed, exp_c[g], "tid={tid} iter={iter} geom={g} mismatch");
                }
            }));
        }
        for th in threads {
            th.join().expect("concurrent overlapped sidecar worker panicked");
        }
        drop(reg);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn g6rg_v2_zstd_and_derived_swapped_ib_bit_exact_with_v1() {
        use std::sync::Arc;

        // Build a G6RG v2 file (Zstd compressed, NO on-disk IB_SWAP, GEOM_FLAG_DERIVE_SWAPPED_IB set)
        // and verify packed GPU output is bit-for-bit identical to a v1 record containing on-disk IB_SWAP.
        const N_GEOMS: usize = 12;
        let mut payload_blob: Vec<u8> = Vec::new();
        let mut expected_v1_packed: Vec<Vec<u8>> = Vec::with_capacity(N_GEOMS);
        let mut recs: Vec<[u8; G6RG_RECORD_LEN]> = Vec::with_capacity(N_GEOMS);
        let mut cctx = zstd_safe::CCtx::create();

        for g in 0..N_GEOMS {
            let vtx = (11 + g * 13) as u32;
            let tris = (7 + g * 9) as u32;
            let idx = tris * 3;
            let vb_len = (vtx as usize) * 12;
            let ib_len = (idx as usize) * 2;

            let mut vb = vec![0u8; vb_len];
            for (k, b) in vb.iter_mut().enumerate() {
                *b = ((g * 37 + k * 7) & 0xFF) as u8;
            }
            let mut ib_norm = vec![0u8; ib_len];
            let mut ib_swap = vec![0u8; ib_len];
            for t in 0..tris as usize {
                let i0 = ((t * 3) as u16).to_le_bytes();
                let i1 = ((t * 3 + 1) as u16).to_le_bytes();
                let i2 = ((t * 3 + 2) as u16).to_le_bytes();
                ib_norm[t * 6..t * 6 + 2].copy_from_slice(&i0);
                ib_norm[t * 6 + 2..t * 6 + 4].copy_from_slice(&i1);
                ib_norm[t * 6 + 4..t * 6 + 6].copy_from_slice(&i2);
                ib_swap[t * 6..t * 6 + 2].copy_from_slice(&i2);
                ib_swap[t * 6 + 2..t * 6 + 4].copy_from_slice(&i1);
                ib_swap[t * 6 + 4..t * 6 + 6].copy_from_slice(&i0);
            }

            // Reference v1 packed output (VB + IB_NORM + on-disk IB_SWAP)
            let mut v1_raw = Vec::with_capacity(vb_len + ib_len * 2);
            v1_raw.extend_from_slice(&vb);
            v1_raw.extend_from_slice(&ib_norm);
            v1_raw.extend_from_slice(&ib_swap);
            let v1_rec = DiskGeomRecord {
                file_idx: 0,
                flags: GEOM_FLAG_HAS_VB_FLOAT3 | GEOM_FLAG_HAS_IB_R16 | GEOM_FLAG_HAS_IB_SWAPPED_R16,
                vertex_count: vtx,
                index_count: idx,
                data_offset: G6RG_HEADER_LEN,
                comp_len: v1_raw.len() as u32,
                uncomp_len: v1_raw.len() as u32,
            };
            let v1_layout = compute_packed_layout(&v1_rec).unwrap();
            let mut v1_packed = Vec::new();
            assert!(pack_decoded_into(&v1_layout, &v1_raw, &mut v1_packed));
            expected_v1_packed.push(v1_packed);

            // v2 payload (VB + IB_NORM only, Zstd compressed)
            let mut v2_raw = Vec::with_capacity(vb_len + ib_len);
            v2_raw.extend_from_slice(&vb);
            v2_raw.extend_from_slice(&ib_norm);
            let mut comp = vec![0u8; zstd_safe::compress_bound(v2_raw.len())];
            let clen = cctx.compress(&mut comp, &v2_raw, 12).expect("zstd compress");
            let data_off = G6RG_HEADER_LEN + payload_blob.len() as u64;
            payload_blob.extend_from_slice(&comp[..clen]);

            let v2_flags = GEOM_FLAG_HAS_VB_FLOAT3
                | GEOM_FLAG_HAS_IB_R16
                | GEOM_FLAG_DERIVE_SWAPPED_IB
                | GEOM_FLAG_PAYLOAD_ZSTD;
            recs.push(build_record_bytes(
                0,
                g as u32,
                (g as u32) * 0x100,
                v2_flags,
                vtx,
                idx,
                data_off,
                clen as u32,
                v2_raw.len() as u32,
            ));
        }

        let payload_len = payload_blob.len() as u64;
        let arch_off = G6RG_HEADER_LEN + payload_len;
        let mut arch_tbl = Vec::new();
        let name = "levels_v2.rpf";
        arch_tbl.extend_from_slice(&(name.len() as u16).to_le_bytes());
        arch_tbl.extend_from_slice(name.as_bytes());
        let geom_index_off = arch_off + arch_tbl.len() as u64;
        let block_hashes_off = geom_index_off + (recs.len() * G6RG_RECORD_LEN) as u64;
        let total_len = block_hashes_off;

        let mut hdr = [0u8; 64];
        hdr[0..4].copy_from_slice(G6RG_MAGIC);
        hdr[4..8].copy_from_slice(&G6RG_VERSION_V2.to_le_bytes());
        hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&(recs.len() as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&payload_len.to_le_bytes());
        hdr[24..32].copy_from_slice(&arch_off.to_le_bytes());
        hdr[32..40].copy_from_slice(&geom_index_off.to_le_bytes());
        hdr[40..48].copy_from_slice(&block_hashes_off.to_le_bytes());
        hdr[56..64].copy_from_slice(&total_len.to_le_bytes());

        let tmp = std::env::temp_dir().join(format!(
            "gta6_test_sidecar_v2_{}.g6rg",
            std::process::id()
        ));
        {
            let mut f = File::create(&tmp).unwrap();
            f.write_all(&hdr).unwrap();
            f.write_all(&payload_blob).unwrap();
            f.write_all(&arch_tbl).unwrap();
            for r in &recs {
                f.write_all(r).unwrap();
            }
        }

        let mut key_to_id = FxHashMap::default();
        let mut gid_to_locs = Vec::new();
        let (fh, n) = open_g6rg(&tmp, 0, &mut key_to_id, &mut gid_to_locs).unwrap();
        assert_eq!(n, N_GEOMS);
        let reg = Arc::new(SidecarRegistry {
            files: vec![fh],
            archive_key_to_id: key_to_id,
            gid_to_locs,
        });
        let exp = Arc::new(expected_v1_packed);
        let aid = reg.archive_key_to_id[name];

        let mut threads = Vec::new();
        for tid in 0..8usize {
            let reg_c = Arc::clone(&reg);
            let exp_c = Arc::clone(&exp);
            threads.push(std::thread::spawn(move || {
                let mut packed = Vec::new();
                for iter in 0..36usize {
                    let g = (tid * 3 + iter * 5) % N_GEOMS;
                    let rec = reg_c.lookup_record(aid, g as u32, (g as u32) * 0x100).unwrap();
                    let layout = compute_packed_layout(&rec).unwrap();
                    assert!(layout.derive_swap);
                    assert_eq!(layout.disk_swap_len, 0);
                    assert_eq!(layout.swap_len, layout.ib_len);
                    assert!(decode_and_pack_record(&reg_c, &rec, &layout, &mut packed));
                    assert_eq!(packed, exp_c[g], "v2 vs v1 mismatch tid={tid} g={g}");
                }
            }));
        }
        for th in threads {
            th.join().expect("v2 concurrent worker panicked");
        }
        drop(reg);
        let _ = std::fs::remove_file(&tmp);
    }
}
