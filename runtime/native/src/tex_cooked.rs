//! Native Windows D3D12 Direct PC-Linear Texture Streaming, 64 MiB Placed Texture Pool,
//! Async Texture DMA Ring, and 64 KiB Sparse Tile Pool (`CreateReservedResource2` + `UpdateTileMappings`).
//!
//! Direct `sga::Image` ownership + 100% Offline-Cooked PC-Linear Archives:
//! - Every RPF9 `grcTexture` (`PC_COOKED_LINEAR_FLAG = 0x80` -> `LAYOUT_PC_D3D12_FOOTPRINT`) and
//!   every `.ttpf` mip-streamed texture (`ETPF_PC_LINEAR_MARKER = 0x50` -> `flags_0c & 0x40 != 0`)
//!   is detiled ONCE offline at install time into PC-linear layout.
//! - ZERO runtime sidecar (`rpf_textures_pc.pak`), ZERO runtime Xbox texture fingerprint hashing,
//!   ZERO `COOKED_TEX_CACHE`, ZERO `COOKED_BY_ADDR` CPU-address lookup table, ZERO runtime RDNA2 detiling.

use parking_lot::{Condvar, Mutex, RwLock};
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Once, OnceLock};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_GROUP, D3D12_BARRIER_GROUP_0, D3D12_BARRIER_LAYOUT_COMMON,
    D3D12_BARRIER_SUBRESOURCE_RANGE, D3D12_BARRIER_TYPE_TEXTURE, D3D12_BOX,
    D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_HEAP_DESC,
    D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD, D3D12_MIP_REGION, D3D12_PACKED_MIP_INFO,
    D3D12_PACKED_TILE, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_ALLOCATION_INFO,
    D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DESC1,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE1D,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_DIMENSION_TEXTURE3D,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COMMON,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_SUBRESOURCE_TILING, D3D12_TEXTURE_BARRIER,
    D3D12_TEXTURE_BARRIER_FLAG_NONE, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_TILE_MAPPING_FLAG_NONE, D3D12_TILE_RANGE_FLAG_NONE,
    D3D12_TILE_RANGE_FLAG_NULL, D3D12_TILE_REGION_SIZE, D3D12_TILE_SHAPE,
    D3D12_TILED_RESOURCE_COORDINATE, ID3D12CommandAllocator, ID3D12CommandList, ID3D12Device,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12GraphicsCommandList7, ID3D12Heap,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::Interface;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::device::{self, NativeGpu};
use crate::tex_layout::{self, Dimension, Swizzle, Texture, TextureDesc};
use crate::{safety, vmem};

unsafe extern "system" {
    fn CreateEventW(
        attrs: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
}

/// Lock-free `Pool1` streaming-page extent query:
/// - Inside `Pool1` (`vmem::is_in_streaming_pool_bitmap`): returns contiguous mapped bytes up to
///   `limit` via `vmem::fast_mapped_end` (zero syscalls).
/// - Outside `Pool1`: caller-owned CPU memory (RAGE heap / `.data` / `VirtualAlloc`) is trusted
///   committed for its full requested `limit` (ZERO runtime pointer-category probe / `VirtualQuery`).
#[inline]
pub(crate) fn pool1_or_full_len(addr: u64, limit: usize) -> usize {
    if addr < 0x10000 || limit == 0 {
        return 0;
    }
    if vmem::is_in_streaming_pool_bitmap(addr) {
        return vmem::fast_mapped_end(addr, limit)
            .map_or(0, |end| (end.saturating_sub(addr) as usize).min(limit));
    }
    limit
}

pub(crate) fn create_upload_buf(device: &ID3D12Device, size: u64) -> Option<ID3D12Resource> {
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
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut out,
            )
            .ok()?;
    }
    if crate::diag_ar::prio_enabled() {
        if let Some(r) = out.as_ref() {
            crate::diag_ar::maybe_prio(device, r, &hp, desc.Flags);
        }
    }
    if crate::vram_ledger::enabled() {
        if let Some(r) = out.as_ref() {
            crate::vram_ledger::track_resource(device, r, crate::vram_ledger::Cat::TexUpload);
        }
    }
    out
}

const MAPPED_UPLOAD_MIN_SHIFT: u32 = 12; // 4 KiB
const MAPPED_UPLOAD_MAX_SHIFT: u32 = 24; // 16 MiB
const MAPPED_UPLOAD_BUCKETS: usize = (MAPPED_UPLOAD_MAX_SHIFT - MAPPED_UPLOAD_MIN_SHIFT + 1) as usize;
const MAPPED_UPLOAD_POOL_CAP_BYTES: u64 = 32 * 1024 * 1024;

static MAPPED_UP_IMG_CALLS: AtomicU64 = AtomicU64::new(0);
static MAPPED_UP_IMG_BYTES: AtomicU64 = AtomicU64::new(0);
static MAPPED_UP_FB_CALLS: AtomicU64 = AtomicU64::new(0);
static MAPPED_UP_FB_BYTES: AtomicU64 = AtomicU64::new(0);
static MAPPED_UP_FB_TOTAL_CALLS: AtomicU64 = AtomicU64::new(0);
static MAPPED_UP_POOL_MISS: AtomicU64 = AtomicU64::new(0);
static MAPPED_UP_POOL_LIVE_BYTES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn take_mapped_upload_stats() -> (u64, u64, u64, u64) {
    (
        MAPPED_UP_IMG_CALLS.swap(0, Ordering::Relaxed),
        MAPPED_UP_IMG_BYTES.swap(0, Ordering::Relaxed),
        MAPPED_UP_FB_CALLS.swap(0, Ordering::Relaxed),
        MAPPED_UP_FB_BYTES.swap(0, Ordering::Relaxed),
    )
}

#[inline]
pub fn mapped_upload_fallback_totals() -> (u64, u64) {
    (
        MAPPED_UP_FB_TOTAL_CALLS.load(Ordering::Relaxed),
        MAPPED_UP_POOL_MISS.load(Ordering::Relaxed),
    )
}

#[inline]
pub(crate) fn note_mapped_fb_upload(bytes: u64) {
    MAPPED_UP_FB_CALLS.fetch_add(1, Ordering::Relaxed);
    MAPPED_UP_FB_TOTAL_CALLS.fetch_add(1, Ordering::Relaxed);
    MAPPED_UP_FB_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_mapped_img_upload(bytes: u64) {
    MAPPED_UP_IMG_CALLS.fetch_add(1, Ordering::Relaxed);
    MAPPED_UP_IMG_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

struct MappedUploadPool {
    buckets: [Vec<ID3D12Resource>; MAPPED_UPLOAD_BUCKETS],
    pooled_bytes: u64,
}
unsafe impl Send for MappedUploadPool {}

static MAPPED_UPLOAD_POOL: OnceLock<Mutex<MappedUploadPool>> = OnceLock::new();

fn mapped_upload_pool() -> &'static Mutex<MappedUploadPool> {
    MAPPED_UPLOAD_POOL.get_or_init(|| {
        Mutex::new(MappedUploadPool {
            buckets: std::array::from_fn(|_| Vec::new()),
            pooled_bytes: 0,
        })
    })
}

/// Acquires a reusable power-of-2 `UPLOAD` staging buffer (`4 KiB..16 MiB`) for `sga::Image::Map`,
/// eliminating per-Map `CreateCommittedResource` WDDM VidMM paging stalls.
pub(crate) fn acquire_upload_buf(device: &ID3D12Device, size: u64) -> Option<ID3D12Resource> {
    let max_cap = 1u64 << MAPPED_UPLOAD_MAX_SHIFT;
    if size <= max_cap {
        let cap = size.max(1u64 << MAPPED_UPLOAD_MIN_SHIFT).next_power_of_two();
        let bidx = (cap.trailing_zeros() - MAPPED_UPLOAD_MIN_SHIFT) as usize;
        {
            let mut pool = mapped_upload_pool().lock();
            if let Some(res) = pool.buckets[bidx].pop() {
                pool.pooled_bytes = pool.pooled_bytes.saturating_sub(cap);
                MAPPED_UP_POOL_LIVE_BYTES.store(pool.pooled_bytes, Ordering::Relaxed);
                return Some(res);
            }
        }
        MAPPED_UP_POOL_MISS.fetch_add(1, Ordering::Relaxed);
        return create_upload_buf(device, cap);
    }
    MAPPED_UP_POOL_MISS.fetch_add(1, Ordering::Relaxed);
    create_upload_buf(device, size)
}

#[inline]
fn mapped_upload_pool_cap_eval(
    level: crate::mem_pressure::PressureLevel,
    local_vram_tight: bool,
) -> u64 {
    match level {
        crate::mem_pressure::PressureLevel::Normal => MAPPED_UPLOAD_POOL_CAP_BYTES,
        crate::mem_pressure::PressureLevel::Moderate => {
            if local_vram_tight {
                4 * 1024 * 1024
            } else {
                16 * 1024 * 1024
            }
        }
        crate::mem_pressure::PressureLevel::High | crate::mem_pressure::PressureLevel::Critical => 0,
    }
}

fn mapped_upload_pool_cap_bytes() -> u64 {
    mapped_upload_pool_cap_eval(
        crate::mem_pressure::level(),
        crate::mem_pressure::is_local_vram_tight(),
    )
}

fn drain_mapped_upload_pool_to(cap_bytes: u64) {
    let Some(mtx) = MAPPED_UPLOAD_POOL.get() else {
        return;
    };
    let mut dropped = Vec::new();
    {
        let mut pool = mtx.lock();
        if pool.pooled_bytes <= cap_bytes {
            return;
        }
        // Evict largest buckets first to reclaim NonLocal SysRAM fastest.
        for bidx in (0..MAPPED_UPLOAD_BUCKETS).rev() {
            let cap = 1u64 << (MAPPED_UPLOAD_MIN_SHIFT + bidx as u32);
            while pool.pooled_bytes > cap_bytes {
                if let Some(res) = pool.buckets[bidx].pop() {
                    pool.pooled_bytes = pool.pooled_bytes.saturating_sub(cap);
                    dropped.push(res);
                } else {
                    break;
                }
            }
            if pool.pooled_bytes <= cap_bytes {
                break;
            }
        }
        MAPPED_UP_POOL_LIVE_BYTES.store(pool.pooled_bytes, Ordering::Relaxed);
    }
    if !dropped.is_empty() {
        crate::retire::drop_resources_async(dropped);
    }
}

pub(crate) fn recycle_upload_bufs(bufs: Vec<ID3D12Resource>) {
    if bufs.is_empty() {
        return;
    }
    let min_cap = 1u64 << MAPPED_UPLOAD_MIN_SHIFT;
    let max_cap = 1u64 << MAPPED_UPLOAD_MAX_SHIFT;
    let pool_cap = mapped_upload_pool_cap_bytes();
    let mut overflow: Vec<ID3D12Resource> = Vec::new();
    {
        let mut pool = mapped_upload_pool().lock();
        for res in bufs {
            let cap = unsafe { res.GetDesc().Width };
            if cap.is_power_of_two()
                && (min_cap..=max_cap).contains(&cap)
                && pool.pooled_bytes.saturating_add(cap) <= pool_cap
            {
                let bidx = (cap.trailing_zeros() - MAPPED_UPLOAD_MIN_SHIFT) as usize;
                pool.buckets[bidx].push(res);
                pool.pooled_bytes += cap;
            } else {
                overflow.push(res);
            }
        }
        MAPPED_UP_POOL_LIVE_BYTES.store(pool.pooled_bytes, Ordering::Relaxed);
    }
    if !overflow.is_empty() {
        crate::retire::drop_resources_async(overflow);
    }
}

fn check_hr_removed(g: &NativeGpu, hr: i32, ctx: &str) {
    let removed = unsafe { g.device.GetDeviceRemovedReason() };
    let is_fatal = matches!(hr as u32, 0x887A_0005 | 0x887A_0006 | 0x887A_0007);
    if let Err(e) = removed {
        safety::trip_device_removed(e.code().0, ctx);
    } else if is_fatal {
        safety::trip_device_removed(hr, ctx);
    }
}

// =============================================================================
// Public Telemetry & Stats Struct (C-ABI)
// =============================================================================

#[repr(C)]
#[derive(Default)]
pub struct NativeTexStats {
    pub cooked_vram_bytes: u64,
    pub total_cooked_uploads: u64,
    pub sidecar_hits: u64,
    pub sidecar_fast_hits: u64,
    pub sparse_tex_count: u64,
    pub sparse_tiles_live: u64,
    pub tile_pool_heaps: u64,
    pub unmap_evicted_count: u64,
    pub unmap_evicted_bytes: u64,
    pub total_reuploads: u64,
    pub reup_us_delta: u64,
    pub reup_calls_delta: u64,
    pub new_us_delta: u64,
    pub new_calls_delta: u64,
}

static COOKED_TEX_VRAM: AtomicU64 = AtomicU64::new(0);
static TOTAL_COOKED_TEX_UPLOADS: AtomicU64 = AtomicU64::new(0);
static DIRECT_PC_RPF_UPLOADS: AtomicU64 = AtomicU64::new(0);
static SPARSE_TEX_COUNT: AtomicU64 = AtomicU64::new(0);
static SPARSE_TILES_LIVE: AtomicU64 = AtomicU64::new(0);
static TILE_POOL_HEAPS: AtomicU64 = AtomicU64::new(0);
static TILE_POOL_IDLE_HEAPS: AtomicU64 = AtomicU64::new(0);
static TILE_POOL_BYTES: AtomicU64 = AtomicU64::new(0);
static TILE_POOL_IDLE_BYTES: AtomicU64 = AtomicU64::new(0);
static PLACED_POOL_HEAPS: AtomicU64 = AtomicU64::new(0);
static PLACED_POOL_IDLE_HEAPS: AtomicU64 = AtomicU64::new(0);
static SMALL_POOL_HEAPS: AtomicU64 = AtomicU64::new(0);
static SMALL_POOL_IDLE_HEAPS: AtomicU64 = AtomicU64::new(0);
static SPARE_TEX_HEAP_BYTES: AtomicU64 = AtomicU64::new(0);
static SPARE_TILE_HEAP_BYTES: AtomicU64 = AtomicU64::new(0);
static SPARE_TEX_HEAP_FAIL: AtomicU64 = AtomicU64::new(0);
static SPARE_TILE_HEAP_FAIL: AtomicU64 = AtomicU64::new(0);
static UNMAP_EVICTED_COUNT: AtomicU64 = AtomicU64::new(0);
static UNMAP_EVICTED_BYTES: AtomicU64 = AtomicU64::new(0);
static PERF_NEW_US: AtomicU64 = AtomicU64::new(0);
static PERF_NEW_CALLS: AtomicU64 = AtomicU64::new(0);
static LAST_FRAME: AtomicU64 = AtomicU64::new(0);
static ASYNC_STAGING_RING_BYTES: AtomicU64 = AtomicU64::new(0);
static SPARSE_TEX_LIVE: AtomicU64 = AtomicU64::new(0);
static COMMITTED_TEX_VRAM_LIVE: AtomicU64 = AtomicU64::new(0);
static PLACED_TEX_VRAM_LIVE: AtomicU64 = AtomicU64::new(0);
static SMALL_TEX_VRAM_LIVE: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn spare_tex_heap_fail_count() -> (u64, u64) {
    (
        SPARE_TEX_HEAP_FAIL.load(Ordering::Relaxed),
        SPARE_TILE_HEAP_FAIL.load(Ordering::Relaxed),
    )
}

#[derive(Clone, Copy, Default)]
pub struct TexCookedMemBreakdown {
    pub async_staging_bytes: u64,
    pub cooked_vram_live_bytes: u64,
    pub placed_pool_heap_bytes: u64,
    pub placed_pool_idle_heap_bytes: u64,
    pub placed_vram_live_bytes: u64,
    pub small_pool_heap_bytes: u64,
    pub small_pool_idle_heap_bytes: u64,
    pub small_vram_live_bytes: u64,
    pub tile_pool_heap_bytes: u64,
    pub tile_pool_idle_heap_bytes: u64,
    pub sparse_tiles_live_bytes: u64,
    pub spare_tex_heap_bytes: u64,
    pub spare_tile_heap_bytes: u64,
    pub mapped_upload_pool_bytes: u64,
    pub committed_vram_live_bytes: u64,
    pub sidecar_index_ram_bytes: u64,
    pub sidecar_mmap_ro_bytes: u64,
    pub zlib_tls_ram_bytes: u64,
    pub sparse_tex_live: u64,
}

#[inline]
pub fn mem_breakdown() -> TexCookedMemBreakdown {
    TexCookedMemBreakdown {
        async_staging_bytes: ASYNC_STAGING_RING_BYTES.load(Ordering::Relaxed),
        cooked_vram_live_bytes: COOKED_TEX_VRAM.load(Ordering::Relaxed),
        placed_pool_heap_bytes: PLACED_POOL_HEAPS.load(Ordering::Relaxed) * PLACED_HEAP_BYTES,
        placed_pool_idle_heap_bytes: PLACED_POOL_IDLE_HEAPS.load(Ordering::Relaxed)
            * PLACED_HEAP_BYTES,
        placed_vram_live_bytes: PLACED_TEX_VRAM_LIVE.load(Ordering::Relaxed),
        small_pool_heap_bytes: SMALL_POOL_HEAPS.load(Ordering::Relaxed) * SMALL_HEAP_BYTES,
        small_pool_idle_heap_bytes: SMALL_POOL_IDLE_HEAPS.load(Ordering::Relaxed)
            * SMALL_HEAP_BYTES,
        small_vram_live_bytes: SMALL_TEX_VRAM_LIVE.load(Ordering::Relaxed),
        tile_pool_heap_bytes: TILE_POOL_BYTES.load(Ordering::Relaxed),
        tile_pool_idle_heap_bytes: TILE_POOL_IDLE_BYTES.load(Ordering::Relaxed),
        sparse_tiles_live_bytes: SPARSE_TILES_LIVE.load(Ordering::Relaxed) * 65536,
        spare_tex_heap_bytes: SPARE_TEX_HEAP_BYTES.load(Ordering::Relaxed),
        spare_tile_heap_bytes: SPARE_TILE_HEAP_BYTES.load(Ordering::Relaxed),
        mapped_upload_pool_bytes: MAPPED_UP_POOL_LIVE_BYTES.load(Ordering::Relaxed),
        committed_vram_live_bytes: COMMITTED_TEX_VRAM_LIVE.load(Ordering::Relaxed),
        sidecar_index_ram_bytes: 0,
        sidecar_mmap_ro_bytes: 0,
        zlib_tls_ram_bytes: 0,
        sparse_tex_live: SPARSE_TEX_LIVE.load(Ordering::Relaxed),
    }
}

pub fn read_stats(out: *mut NativeTexStats, swap_perf: bool) {
    if out.is_null() {
        return;
    }
    let (nu, nc) = if swap_perf {
        (
            PERF_NEW_US.swap(0, Ordering::Relaxed),
            PERF_NEW_CALLS.swap(0, Ordering::Relaxed),
        )
    } else {
        (
            PERF_NEW_US.load(Ordering::Relaxed),
            PERF_NEW_CALLS.load(Ordering::Relaxed),
        )
    };
    let direct_rpf = DIRECT_PC_RPF_UPLOADS.load(Ordering::Relaxed);
    unsafe {
        *out = NativeTexStats {
            cooked_vram_bytes: COOKED_TEX_VRAM.load(Ordering::Relaxed),
            total_cooked_uploads: TOTAL_COOKED_TEX_UPLOADS.load(Ordering::Relaxed),
            sidecar_hits: direct_rpf,
            sidecar_fast_hits: direct_rpf,
            sparse_tex_count: SPARSE_TEX_COUNT.load(Ordering::Relaxed),
            sparse_tiles_live: SPARSE_TILES_LIVE.load(Ordering::Relaxed),
            tile_pool_heaps: TILE_POOL_HEAPS.load(Ordering::Relaxed),
            unmap_evicted_count: UNMAP_EVICTED_COUNT.load(Ordering::Relaxed),
            unmap_evicted_bytes: UNMAP_EVICTED_BYTES.load(Ordering::Relaxed),
            total_reuploads: 0,
            reup_us_delta: 0,
            reup_calls_delta: 0,
            new_us_delta: nu,
            new_calls_delta: nc,
        };
    }
}

// =============================================================================
// Direct `sga::Image` Residency Types (Zero CPU-Address Key!)
// =============================================================================

/// Layout code marking an RPF9 `grcTexture` (`flags_0c & 0x80 != 0`) whose Graphics segment
/// pixels were offline-detiled into exact PC D3D12 `GetCopyableFootprints` subresource
/// placement (`256B` row pitch, `512B` subresource offset & total size alignment).
pub const LAYOUT_PC_D3D12_FOOTPRINT: u32 = 0x200;
#[allow(unused_imports)]
pub use crate::pc_v2_tex::{LAYOUT_PC_V2_LINEAR, LAYOUT_PC_V2_SPARSE};

#[derive(Clone, Copy)]
pub struct CookedTexSpec {
    pub dimension: u32,
    pub width: u32,
    pub height: u32,
    pub orig_width: u32,
    pub orig_height: u32,
    pub depth_or_array: u16,
    pub mips: u16,
    pub format: u32,
    pub layout: u32,
}

pub enum ImageCookedBacking {
    Placed {
        heap_idx: usize,
        start_block: u32,
        block_count: u32,
        vram_bytes: u64,
        is_small_4k: bool,
    },
    Committed {
        vram_bytes: u64,
    },
    Sparse {
        state: Arc<Mutex<SparseTexState>>,
    },
}

pub struct ImageCookedHandle {
    pub upload_fv: u64,
    pub spec: CookedTexSpec,
    pub mip_shift: u32,
    pub src_addr: u64,
    pub src_populated: bool,
    pub backing: ImageCookedBacking,
}

impl ImageCookedHandle {
    #[inline]
    pub fn vram_bytes(&self) -> u64 {
        match self.backing {
            ImageCookedBacking::Placed { vram_bytes, .. }
            | ImageCookedBacking::Committed { vram_bytes } => vram_bytes,
            ImageCookedBacking::Sparse { ref state } => state.lock().mapped_bytes(),
        }
    }
}

// =============================================================================
// Native Segregated 16 MiB Placed Texture Pool (`64 KiB` blocks, Med <= 1 MiB / Large 1..4 MiB)
// + 4 MiB Small Texture Pool (`4 KiB` D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT blocks)
// =============================================================================

const PLACED_HEAP_BLOCKS: u32 = 256; // 256 * 64 KiB = 16 MiB per heap (4x finer release vs 64 MiB)
const PLACED_HEAP_BYTES: u64 = (PLACED_HEAP_BLOCKS as u64) * 65536;
const PLACED_HEAP_WORDS: usize = (PLACED_HEAP_BLOCKS as usize) / 64; // 4 * u64
const PLACED_MAX_ALLOC_BYTES: u64 = 4 * 1024 * 1024; // > 4 MiB goes Committed for instant VRAM return
const PLACED_CLASS_MED_MAX_BLOCKS: u32 = 16; // <= 1 MiB vs 1..4 MiB segregation

const SMALL_HEAP_BLOCKS: u32 = 1024; // 1024 * 4 KiB = 4 MiB per small-texture heap
const SMALL_HEAP_BYTES: u64 = (SMALL_HEAP_BLOCKS as u64) * 4096;
const SMALL_HEAP_WORDS: usize = (SMALL_HEAP_BLOCKS as usize) / 64; // 16 * u64

const TEX_CLASS_MED: u8 = 0;
const TEX_CLASS_LARGE: u8 = 1;

#[inline]
fn tex_size_class(need_blocks: u32) -> u8 {
    if need_blocks <= PLACED_CLASS_MED_MAX_BLOCKS {
        TEX_CLASS_MED
    } else {
        TEX_CLASS_LARGE
    }
}

#[inline]
fn idle_heap_floor_eval(level: crate::mem_pressure::PressureLevel, _local_vram_tight: bool) -> u64 {
    match level {
        crate::mem_pressure::PressureLevel::Normal => 2,
        // Retain 1 idle heap on `Moderate` (even when local VRAM is tight) to prevent the
        // 30-frame CreateHeap/DestroyHeap sawtooth storm during streaming; `High`/`Critical` drop to 0.
        crate::mem_pressure::PressureLevel::Moderate => 1,
        _ => 0,
    }
}

#[inline]
fn idle_heap_floor_for_pressure() -> u64 {
    idle_heap_floor_eval(
        crate::mem_pressure::level(),
        crate::mem_pressure::is_local_vram_tight(),
    )
}

struct PlacedHeapChunk {
    heap: Option<ID3D12Heap>,
    size_class: u8,
    used_bm: [u64; PLACED_HEAP_WORDS],
    free_blocks: u32,
}

struct PlacedTexPool {
    chunks: Vec<PlacedHeapChunk>,
}
unsafe impl Send for PlacedTexPool {}

static PLACED_TEX_POOL: OnceLock<Mutex<PlacedTexPool>> = OnceLock::new();

fn placed_pool() -> &'static Mutex<PlacedTexPool> {
    PLACED_TEX_POOL.get_or_init(|| Mutex::new(PlacedTexPool { chunks: Vec::new() }))
}

struct SmallHeapChunk {
    heap: Option<ID3D12Heap>,
    used_bm: [u64; SMALL_HEAP_WORDS],
    free_blocks: u32,
}

struct SmallTexPool {
    chunks: Vec<SmallHeapChunk>,
}
unsafe impl Send for SmallTexPool {}

static SMALL_TEX_POOL: OnceLock<Mutex<SmallTexPool>> = OnceLock::new();

fn small_pool() -> &'static Mutex<SmallTexPool> {
    SMALL_TEX_POOL.get_or_init(|| Mutex::new(SmallTexPool { chunks: Vec::new() }))
}

fn bitmap_set_range(bm: &mut [u64], free_blocks: &mut u32, start: u32, count: u32, used: bool) {
    for b in start..start + count {
        let w = (b / 64) as usize;
        let bit = 1u64 << (b & 63);
        if used {
            bm[w] |= bit;
        } else {
            bm[w] &= !bit;
        }
    }
    if used {
        *free_blocks = free_blocks.saturating_sub(count);
    } else {
        *free_blocks = free_blocks.saturating_add(count);
    }
}

fn bitmap_find_and_alloc(bm: &mut [u64], free_blocks: &mut u32, total_blocks: u32, need: u32) -> Option<u32> {
    if *free_blocks < need || need == 0 || need > total_blocks {
        return None;
    }
    if need == 1 {
        for (wi, &word) in bm.iter().enumerate() {
            if word != u64::MAX {
                let bit = (!word).trailing_zeros();
                let blk = (wi as u32) * 64 + bit;
                bitmap_set_range(bm, free_blocks, blk, 1, true);
                return Some(blk);
            }
        }
        return None;
    }
    let mut run_start = 0u32;
    let mut run_len = 0u32;
    for wi in 0..bm.len() {
        let word = bm[wi];
        if word == u64::MAX {
            run_len = 0;
            continue;
        }
        if word == 0 {
            if run_len == 0 {
                run_start = (wi as u32) * 64;
            }
            run_len += 64;
            if run_len >= need {
                bitmap_set_range(bm, free_blocks, run_start, need, true);
                return Some(run_start);
            }
            continue;
        }
        let base = (wi as u32) * 64;
        for bit in 0..64u32 {
            if (word & (1u64 << bit)) == 0 {
                if run_len == 0 {
                    run_start = base + bit;
                }
                run_len += 1;
                if run_len >= need {
                    bitmap_set_range(bm, free_blocks, run_start, need, true);
                    return Some(run_start);
                }
            } else {
                run_len = 0;
            }
        }
    }
    None
}

impl PlacedHeapChunk {
    #[inline]
    fn set_range(&mut self, start: u32, count: u32, used: bool) {
        bitmap_set_range(&mut self.used_bm, &mut self.free_blocks, start, count, used);
    }

    #[inline]
    fn find_and_alloc(&mut self, need: u32) -> Option<u32> {
        bitmap_find_and_alloc(&mut self.used_bm, &mut self.free_blocks, PLACED_HEAP_BLOCKS, need)
    }
}

impl SmallHeapChunk {
    #[inline]
    fn set_range(&mut self, start: u32, count: u32, used: bool) {
        bitmap_set_range(&mut self.used_bm, &mut self.free_blocks, start, count, used);
    }

    #[inline]
    fn find_and_alloc(&mut self, need: u32) -> Option<u32> {
        bitmap_find_and_alloc(&mut self.used_bm, &mut self.free_blocks, SMALL_HEAP_BLOCKS, need)
    }
}

impl PlacedTexPool {
    /// Zero-alloc segregated best-fit scan over existing 16 MiB placed texture heaps:
    /// prefers the fullest eligible heap of matching size class (or reclaims an idle heap of any class)
    /// so tail overflow heaps drain to 100% free and release VRAM promptly.
    fn try_alloc_existing(&mut self, need_blocks: u32) -> Option<(usize, ID3D12Heap, u32)> {
        if need_blocks == 0 || need_blocks > PLACED_HEAP_BLOCKS {
            return None;
        }
        let want_class = tex_size_class(need_blocks);
        let mut best_idx: Option<usize> = None;
        let mut best_fb = u32::MAX;
        for (i, c) in self.chunks.iter().enumerate() {
            if c.heap.is_some()
                && c.free_blocks >= need_blocks
                && (c.size_class == want_class || c.free_blocks == PLACED_HEAP_BLOCKS)
                && c.free_blocks < best_fb
            {
                best_fb = c.free_blocks;
                best_idx = Some(i);
            }
        }
        if let Some(idx) = best_idx {
            let chunk = &mut self.chunks[idx];
            let was_idle = chunk.free_blocks == PLACED_HEAP_BLOCKS;
            if let Some(start) = chunk.find_and_alloc(need_blocks)
                && let Some(ref h) = chunk.heap
            {
                if was_idle {
                    chunk.size_class = want_class;
                    let _ = PLACED_POOL_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                }
                return Some((idx, h.clone(), start));
            }
        }
        for (i, chunk) in self.chunks.iter_mut().enumerate() {
            if Some(i) == best_idx
                || chunk.heap.is_none()
                || chunk.free_blocks < need_blocks
                || (chunk.size_class != want_class && chunk.free_blocks != PLACED_HEAP_BLOCKS)
            {
                continue;
            }
            let was_idle = chunk.free_blocks == PLACED_HEAP_BLOCKS;
            if let Some(start) = chunk.find_and_alloc(need_blocks)
                && let Some(ref h) = chunk.heap
            {
                if was_idle {
                    chunk.size_class = want_class;
                    let _ = PLACED_POOL_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                }
                return Some((i, h.clone(), start));
            }
        }
        None
    }

    fn insert_new_heap(
        &mut self,
        heap: ID3D12Heap,
        need_blocks: u32,
    ) -> (usize, ID3D12Heap, u32) {
        let mut chunk = PlacedHeapChunk {
            heap: Some(heap.clone()),
            size_class: tex_size_class(need_blocks),
            used_bm: [0u64; PLACED_HEAP_WORDS],
            free_blocks: PLACED_HEAP_BLOCKS,
        };
        chunk.set_range(0, need_blocks, true);
        if let Some(reuse_idx) = self.chunks.iter().position(|c| c.heap.is_none()) {
            self.chunks[reuse_idx] = chunk;
            (reuse_idx, heap, 0)
        } else {
            let idx = self.chunks.len();
            self.chunks.push(chunk);
            (idx, heap, 0)
        }
    }

    fn free_blocks(&mut self, heap_idx: usize, start_block: u32, count: u32) -> Option<ID3D12Heap> {
        if let Some(chunk) = self.chunks.get_mut(heap_idx) {
            if chunk.heap.is_none() {
                return None;
            }
            let was_idle = chunk.free_blocks == PLACED_HEAP_BLOCKS;
            chunk.set_range(start_block, count, false);
            if !was_idle && chunk.free_blocks == PLACED_HEAP_BLOCKS {
                let keep_idle = idle_heap_floor_for_pressure();
                if PLACED_POOL_IDLE_HEAPS.load(Ordering::Relaxed) >= keep_idle {
                    let old = chunk.heap.take();
                    let _ = PLACED_POOL_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    return old;
                } else {
                    PLACED_POOL_IDLE_HEAPS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        None
    }

    fn trim_idle_heaps(&mut self, max_idle: usize) -> Vec<ID3D12Heap> {
        let mut dropped = Vec::new();
        let mut kept = 0usize;
        for chunk in &mut self.chunks {
            if chunk.heap.is_some() && chunk.free_blocks == PLACED_HEAP_BLOCKS {
                if kept < max_idle {
                    kept += 1;
                } else if let Some(h) = chunk.heap.take() {
                    let _ = PLACED_POOL_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    let _ = PLACED_POOL_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    dropped.push(h);
                }
            }
        }
        dropped
    }
}

impl SmallTexPool {
    fn try_alloc_existing(&mut self, need_blocks: u32) -> Option<(usize, ID3D12Heap, u32)> {
        if need_blocks == 0 || need_blocks > SMALL_HEAP_BLOCKS {
            return None;
        }
        let mut best_idx: Option<usize> = None;
        let mut best_fb = u32::MAX;
        for (i, c) in self.chunks.iter().enumerate() {
            if c.heap.is_some() && c.free_blocks >= need_blocks && c.free_blocks < best_fb {
                best_fb = c.free_blocks;
                best_idx = Some(i);
            }
        }
        if let Some(idx) = best_idx {
            let chunk = &mut self.chunks[idx];
            let was_idle = chunk.free_blocks == SMALL_HEAP_BLOCKS;
            if let Some(start) = chunk.find_and_alloc(need_blocks)
                && let Some(ref h) = chunk.heap
            {
                if was_idle {
                    let _ = SMALL_POOL_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                }
                return Some((idx, h.clone(), start));
            }
        }
        for (i, chunk) in self.chunks.iter_mut().enumerate() {
            if Some(i) == best_idx || chunk.heap.is_none() || chunk.free_blocks < need_blocks {
                continue;
            }
            let was_idle = chunk.free_blocks == SMALL_HEAP_BLOCKS;
            if let Some(start) = chunk.find_and_alloc(need_blocks)
                && let Some(ref h) = chunk.heap
            {
                if was_idle {
                    let _ = SMALL_POOL_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                }
                return Some((i, h.clone(), start));
            }
        }
        None
    }

    fn insert_new_heap(
        &mut self,
        heap: ID3D12Heap,
        need_blocks: u32,
    ) -> (usize, ID3D12Heap, u32) {
        let mut chunk = SmallHeapChunk {
            heap: Some(heap.clone()),
            used_bm: [0u64; SMALL_HEAP_WORDS],
            free_blocks: SMALL_HEAP_BLOCKS,
        };
        chunk.set_range(0, need_blocks, true);
        if let Some(reuse_idx) = self.chunks.iter().position(|c| c.heap.is_none()) {
            self.chunks[reuse_idx] = chunk;
            (reuse_idx, heap, 0)
        } else {
            let idx = self.chunks.len();
            self.chunks.push(chunk);
            (idx, heap, 0)
        }
    }

    fn free_blocks(&mut self, heap_idx: usize, start_block: u32, count: u32) -> Option<ID3D12Heap> {
        if let Some(chunk) = self.chunks.get_mut(heap_idx) {
            if chunk.heap.is_none() {
                return None;
            }
            let was_idle = chunk.free_blocks == SMALL_HEAP_BLOCKS;
            chunk.set_range(start_block, count, false);
            if !was_idle && chunk.free_blocks == SMALL_HEAP_BLOCKS {
                let keep_idle = idle_heap_floor_for_pressure();
                if SMALL_POOL_IDLE_HEAPS.load(Ordering::Relaxed) >= keep_idle {
                    let old = chunk.heap.take();
                    let _ = SMALL_POOL_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    return old;
                } else {
                    SMALL_POOL_IDLE_HEAPS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        None
    }

    fn trim_idle_heaps(&mut self, max_idle: usize) -> Vec<ID3D12Heap> {
        let mut dropped = Vec::new();
        let mut kept = 0usize;
        for chunk in &mut self.chunks {
            if chunk.heap.is_some() && chunk.free_blocks == SMALL_HEAP_BLOCKS {
                if kept < max_idle {
                    kept += 1;
                } else if let Some(h) = chunk.heap.take() {
                    let _ = SMALL_POOL_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    let _ = SMALL_POOL_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    dropped.push(h);
                }
            }
        }
        dropped
    }
}

// =============================================================================
// Fence-Gated Retirement for Placed/Committed Textures & 64 KiB Sparse Tiles
// =============================================================================

#[derive(Clone, Copy)]
struct TexRetireStamp {
    frame: u64,
    async_fv: u64,
    fvs: safety::AllQueueFvs,
}

impl TexRetireStamp {
    fn capture(delay_frames: u64) -> Self {
        let open_fv = ASYNC_TEX_OPEN_TARGET_FV.load(Ordering::Acquire);
        let last_fv = ASYNC_TEX_LAST_FV.load(Ordering::Acquire);
        let async_fv = open_fv.max(last_fv);
        Self {
            frame: crate::present::current_frame().saturating_add(delay_frames.max(4)),
            async_fv,
            fvs: safety::capture_all_queue_fvs(),
        }
    }

    #[inline]
    fn is_safe(&self, cur_frame: u64, async_done: u64) -> bool {
        cur_frame >= self.frame
            && async_done >= self.async_fv
            && safety::all_queues_completed(&self.fvs) == Some(true)
    }
}

struct RetiredTexItem {
    stamp: TexRetireStamp,
    res: ID3D12Resource,
    placed: Option<(usize, u32, u32, bool)>,
}
unsafe impl Send for RetiredTexItem {}

struct PendingTileUnmapItem {
    stamp: TexRetireStamp,
    sparse_state: Option<(ID3D12Resource, Arc<Mutex<SparseTexState>>)>,
    whole_res: Option<ID3D12Resource>,
    sub_coord: u32,
    num_tiles: u32,
    unmap_gen: u64,
    tiles: Vec<(usize, Vec<u32>)>,
}
unsafe impl Send for PendingTileUnmapItem {}

struct RetiredTilesItem {
    stamp: TexRetireStamp,
    tiles: Vec<(usize, Vec<u32>)>,
}
unsafe impl Send for RetiredTilesItem {}

static RETIRED_TEXS: OnceLock<Mutex<VecDeque<RetiredTexItem>>> = OnceLock::new();
static PENDING_TILE_UNMAPS: OnceLock<Mutex<VecDeque<PendingTileUnmapItem>>> = OnceLock::new();
static RETIRED_TILES: OnceLock<Mutex<VecDeque<RetiredTilesItem>>> = OnceLock::new();

fn retired_texs() -> &'static Mutex<VecDeque<RetiredTexItem>> {
    RETIRED_TEXS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn pending_tile_unmaps() -> &'static Mutex<VecDeque<PendingTileUnmapItem>> {
    PENDING_TILE_UNMAPS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn retired_tiles() -> &'static Mutex<VecDeque<RetiredTilesItem>> {
    RETIRED_TILES.get_or_init(|| Mutex::new(VecDeque::new()))
}

pub fn retire_handle(res: ID3D12Resource, handle: &ImageCookedHandle) {
    let stamp = TexRetireStamp::capture(4);
    retire_handle_with_stamp(res, handle, stamp);
}

/// Batched cooked-texture retirement: captures `TexRetireStamp` ONCE and appends all retired
/// items to `pending_tile_unmaps` / `retired_texs` / `retired_tiles` under a single lock each.
pub fn retire_handles_batch(items: Vec<(ID3D12Resource, &ImageCookedHandle)>) {
    if items.is_empty() {
        return;
    }
    let stamp = TexRetireStamp::capture(4);
    let mut tile_unmaps: Vec<PendingTileUnmapItem> = Vec::new();
    let mut ret_texs: Vec<RetiredTexItem> = Vec::with_capacity(items.len());
    let mut ret_tiles: Vec<RetiredTilesItem> = Vec::new();
    let prof_on = crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed);
    let mut sub_vram = 0u64;
    let mut sub_placed = 0u64;
    let mut sub_small = 0u64;
    let mut sub_committed = 0u64;
    let mut sub_sparse_tiles = 0u64;
    let mut sub_sparse_tex = 0u64;
    let mut evict_cnt = 0u64;
    let mut evict_bytes = 0u64;

    for (res, handle) in items {
        match handle.backing {
            ImageCookedBacking::Sparse { ref state } => {
                let mut guard = state.lock();
                let num_tiles_total = guard.num_tiles_total;
                let mut owned = std::mem::take(&mut guard.owned_tiles);
                for slot in &mut guard.std_owned {
                    if let Some(pair) = slot.take() {
                        owned.push(pair);
                    }
                }
                guard.std_mapped.fill(false);
                guard.packed_mapped.fill(false);
                guard.sub_uploaded.fill(false);
                drop(guard);
                let tile_cnt: u64 = owned.iter().map(|(_, v)| v.len() as u64).sum();
                let tile_bytes = tile_cnt * 65536;
                sub_vram += tile_bytes;
                sub_sparse_tiles += tile_cnt;
                sub_sparse_tex += 1;
                evict_cnt += 1;
                evict_bytes += tile_bytes;
                if prof_on {
                    prof_note_tex_retired(res.as_raw() as usize, tile_bytes);
                }
                if !owned.is_empty() && num_tiles_total > 0 {
                    tile_unmaps.push(PendingTileUnmapItem {
                        stamp,
                        sparse_state: None,
                        whole_res: Some(res),
                        sub_coord: 0,
                        num_tiles: num_tiles_total,
                        unmap_gen: 0,
                        tiles: owned,
                    });
                } else {
                    ret_texs.push(RetiredTexItem {
                        stamp,
                        res,
                        placed: None,
                    });
                    if !owned.is_empty() {
                        ret_tiles.push(RetiredTilesItem { stamp, tiles: owned });
                    }
                }
            }
            ImageCookedBacking::Placed {
                heap_idx,
                start_block,
                block_count,
                vram_bytes,
                is_small_4k,
            } => {
                sub_vram += vram_bytes;
                if is_small_4k {
                    sub_small += vram_bytes;
                } else {
                    sub_placed += vram_bytes;
                }
                evict_cnt += 1;
                evict_bytes += vram_bytes;
                if prof_on {
                    prof_note_tex_retired(res.as_raw() as usize, vram_bytes);
                }
                ret_texs.push(RetiredTexItem {
                    stamp,
                    res,
                    placed: Some((heap_idx, start_block, block_count, is_small_4k)),
                });
            }
            ImageCookedBacking::Committed { vram_bytes } => {
                sub_vram += vram_bytes;
                sub_committed += vram_bytes;
                evict_cnt += 1;
                evict_bytes += vram_bytes;
                if prof_on {
                    prof_note_tex_retired(res.as_raw() as usize, vram_bytes);
                }
                ret_texs.push(RetiredTexItem {
                    stamp,
                    res,
                    placed: None,
                });
            }
        }
    }

    if sub_vram > 0 {
        let _ = COOKED_TEX_VRAM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(sub_vram))
        });
    }
    if sub_placed > 0 {
        let _ = PLACED_TEX_VRAM_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(sub_placed))
        });
    }
    if sub_small > 0 {
        let _ = SMALL_TEX_VRAM_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(sub_small))
        });
    }
    if sub_committed > 0 {
        let _ = COMMITTED_TEX_VRAM_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(sub_committed))
        });
    }
    if sub_sparse_tiles > 0 {
        let _ = SPARSE_TILES_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(sub_sparse_tiles))
        });
    }
    if sub_sparse_tex > 0 {
        let _ = SPARSE_TEX_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(sub_sparse_tex))
        });
    }
    if evict_cnt > 0 {
        UNMAP_EVICTED_COUNT.fetch_add(evict_cnt, Ordering::Relaxed);
        UNMAP_EVICTED_BYTES.fetch_add(evict_bytes, Ordering::Relaxed);
    }
    if !tile_unmaps.is_empty() {
        pending_tile_unmaps().lock().extend(tile_unmaps);
    }
    if !ret_texs.is_empty() {
        retired_texs().lock().extend(ret_texs);
    }
    if !ret_tiles.is_empty() {
        retired_tiles().lock().extend(ret_tiles);
    }
}

fn retire_handle_with_stamp(res: ID3D12Resource, handle: &ImageCookedHandle, stamp: TexRetireStamp) {
    match handle.backing {
        ImageCookedBacking::Sparse { ref state } => {
            let mut guard = state.lock();
            let num_tiles_total = guard.num_tiles_total;
            let mut owned = std::mem::take(&mut guard.owned_tiles);
            for slot in &mut guard.std_owned {
                if let Some(pair) = slot.take() {
                    owned.push(pair);
                }
            }
            guard.std_mapped.fill(false);
            guard.packed_mapped.fill(false);
            guard.sub_uploaded.fill(false);
            drop(guard);
            let tile_cnt: u64 = owned.iter().map(|(_, v)| v.len() as u64).sum();
            let tile_bytes = tile_cnt * 65536;
            let _ = COOKED_TEX_VRAM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(tile_bytes))
            });
            let _ = SPARSE_TILES_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(tile_cnt))
            });
            let _ = SPARSE_TEX_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(1))
            });
            UNMAP_EVICTED_COUNT.fetch_add(1, Ordering::Relaxed);
            UNMAP_EVICTED_BYTES.fetch_add(tile_bytes, Ordering::Relaxed);
            if crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed) {
                prof_note_tex_retired(res.as_raw() as usize, tile_bytes);
            }
            if !owned.is_empty() && num_tiles_total > 0 {
                pending_tile_unmaps().lock().push_back(PendingTileUnmapItem {
                    stamp,
                    sparse_state: None,
                    whole_res: Some(res),
                    sub_coord: 0,
                    num_tiles: num_tiles_total,
                    unmap_gen: 0,
                    tiles: owned,
                });
            } else {
                retired_texs().lock().push_back(RetiredTexItem {
                    stamp,
                    res,
                    placed: None,
                });
                if !owned.is_empty() {
                    retired_tiles()
                        .lock()
                        .push_back(RetiredTilesItem { stamp, tiles: owned });
                }
            }
        }
        ImageCookedBacking::Placed {
            heap_idx,
            start_block,
            block_count,
            vram_bytes,
            is_small_4k,
        } => {
            let _ = COOKED_TEX_VRAM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(vram_bytes))
            });
            if is_small_4k {
                let _ = SMALL_TEX_VRAM_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(vram_bytes))
                });
            } else {
                let _ = PLACED_TEX_VRAM_LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(vram_bytes))
                });
            }
            UNMAP_EVICTED_COUNT.fetch_add(1, Ordering::Relaxed);
            UNMAP_EVICTED_BYTES.fetch_add(vram_bytes, Ordering::Relaxed);
            if crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed) {
                prof_note_tex_retired(res.as_raw() as usize, vram_bytes);
            }
            retired_texs().lock().push_back(RetiredTexItem {
                stamp,
                res,
                placed: Some((heap_idx, start_block, block_count, is_small_4k)),
            });
        }
        ImageCookedBacking::Committed { vram_bytes } => {
            let _ = COOKED_TEX_VRAM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(vram_bytes))
            });
            let _ = COMMITTED_TEX_VRAM_LIVE.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |cur| Some(cur.saturating_sub(vram_bytes)),
            );
            UNMAP_EVICTED_COUNT.fetch_add(1, Ordering::Relaxed);
            UNMAP_EVICTED_BYTES.fetch_add(vram_bytes, Ordering::Relaxed);
            if crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed) {
                prof_note_tex_retired(res.as_raw() as usize, vram_bytes);
            }
            retired_texs().lock().push_back(RetiredTexItem {
                stamp,
                res,
                placed: None,
            });
        }
    }
}

static ASYNC_TILE_UNMAP_TX: OnceLock<std::sync::mpsc::Sender<Vec<PendingTileUnmapItem>>> =
    OnceLock::new();

static DEFERRED_PLACED_BLOCKS: OnceLock<Mutex<FxHashMap<usize, (usize, u32, u32, bool)>>> =
    OnceLock::new();
static DEFERRED_PLACED_COUNT: AtomicU64 = AtomicU64::new(0);
static DEFERRED_SPARSE_TILES: OnceLock<Mutex<FxHashMap<usize, Vec<(usize, Vec<u32>)>>>> =
    OnceLock::new();
static DEFERRED_SPARSE_COUNT: AtomicU64 = AtomicU64::new(0);

#[inline]
fn deferred_placed_blocks() -> &'static Mutex<FxHashMap<usize, (usize, u32, u32, bool)>> {
    DEFERRED_PLACED_BLOCKS.get_or_init(|| Mutex::new(FxHashMap::default()))
}

#[inline]
fn deferred_sparse_tiles() -> &'static Mutex<FxHashMap<usize, Vec<(usize, Vec<u32>)>>> {
    DEFERRED_SPARSE_TILES.get_or_init(|| Mutex::new(FxHashMap::default()))
}

#[inline]
fn release_d3d_res_raw_count(res: ID3D12Resource) -> (usize, u32) {
    let raw = res.into_raw() as usize;
    if raw == 0 {
        return (0, 0);
    }
    let obj = raw as *mut c_void;
    let left = unsafe {
        let vtbl = *(obj as *const *const usize);
        if !vtbl.is_null() {
            let rel: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
            rel(obj)
        } else {
            0
        }
    };
    (raw, left)
}

/// Invoked whenever ANY path drops the final COM reference (`Release() == 0`) of an
/// `ID3D12Resource`. Completes any deferred `PlacedTexPool` block/heap free or `SparseTex`
/// stage-2 tile reclaim so an `ID3D12Heap` or tile is NEVER recycled while a placed/sparse
/// resource referencing it is still alive.
pub fn on_com_resource_destroyed(raw: usize) {
    if raw == 0 {
        return;
    }
    if DEFERRED_PLACED_COUNT.load(Ordering::Acquire) > 0 {
        let opt = deferred_placed_blocks().lock().remove(&raw);
        if let Some((hidx, sblk, cnt, is_small)) = opt {
            DEFERRED_PLACED_COUNT.fetch_sub(1, Ordering::AcqRel);
            let dead_heap = if is_small {
                small_pool().lock().free_blocks(hidx, sblk, cnt)
            } else {
                placed_pool().lock().free_blocks(hidx, sblk, cnt)
            };
            if let Some(h) = dead_heap {
                if !is_small && crate::diag_hang::enabled() {
                    crate::diag_hang::note_placed_tex_heap_dropped(hidx);
                }
                crate::retire::drop_heaps_async(vec![h]);
            }
        }
    }
    if DEFERRED_SPARSE_COUNT.load(Ordering::Acquire) > 0 {
        let opt = deferred_sparse_tiles().lock().remove(&raw);
        if let Some(tiles) = opt {
            DEFERRED_SPARSE_COUNT.fetch_sub(1, Ordering::AcqRel);
            if !tiles.is_empty() {
                let cur_frame = LAST_FRAME.load(Ordering::Acquire);
                let stage2_stamp = TexRetireStamp {
                    frame: cur_frame.saturating_add(crate::frame_ring::frame_lag_min() as u64),
                    async_fv: ASYNC_TEX_LAST_FV.load(Ordering::Acquire),
                    fvs: safety::capture_all_queue_fvs(),
                };
                retired_tiles().lock().push_back(RetiredTilesItem {
                    stamp: stage2_stamp,
                    tiles,
                });
            }
        }
    }
}

fn release_tex_keep_alive_vec(batch: Vec<ID3D12Resource>) {
    for res in batch {
        let (raw, left) = release_d3d_res_raw_count(res);
        if left == 0 {
            on_com_resource_destroyed(raw);
            crate::buffer::on_com_resource_destroyed(raw);
        }
    }
}

fn process_ready_unmaps(ready_unmaps: Vec<PendingTileUnmapItem>) {
    if ready_unmaps.is_empty() || safety::is_submission_frozen() {
        return;
    }
    let Some(g) = device::gpu() else {
        return;
    };
    let has_sparse_partial = ready_unmaps
        .iter()
        .any(|it| it.whole_res.is_none() && it.sparse_state.is_some());
    if has_sparse_partial && ASYNC_TEX_HAS_OPEN.load(Ordering::Acquire) {
        if let Some(Some(pipe_mtx)) = ASYNC_TEX_PIPE.get() {
            let mut ap = pipe_mtx.lock();
            ap.flush_open_batch(g);
        }
    }
    let mut tiles_to_stage2: Vec<(usize, Vec<u32>)> = Vec::with_capacity(ready_unmaps.len());
    let mut did_null_unmap = false;
    let diag = crate::diag_hang::enabled();
    for it in ready_unmaps {
        if let Some(wres) = it.whole_res {
            // Register tiles BEFORE `Release()` so whichever thread observes `left == 0`
            // (this worker or a concurrent `AsyncTexPipe` keep_alive release) atomically takes
            // ownership of the tiles with zero race window and zero premature tile recycling.
            let tile_cnt: usize = it.tiles.iter().map(|(_, v)| v.len()).sum();
            let raw_pre = wres.as_raw() as usize;
            if !it.tiles.is_empty() && raw_pre != 0 {
                deferred_sparse_tiles().lock().insert(raw_pre, it.tiles);
                DEFERRED_SPARSE_COUNT.fetch_add(1, Ordering::AcqRel);
            }
            let (raw, left) = release_d3d_res_raw_count(wres);
            if diag {
                crate::diag_hang::note_sparse_tex_release(raw, left, tile_cnt);
            }
            if left == 0 && raw != 0 {
                if let Some(tiles) = deferred_sparse_tiles().lock().remove(&raw) {
                    DEFERRED_SPARSE_COUNT.fetch_sub(1, Ordering::AcqRel);
                    tiles_to_stage2.extend(tiles);
                }
            }
            continue;
        }
        if let Some((ref sres, ref sp_mtx)) = it.sparse_state {
            // Hold `sp_mtx` across the generation check and `UpdateTileMappings(NULL)` (matching
            // the global lock order `sp_mtx -> pipe_mtx -> upload_queue_lock`) so a concurrent
            // `upload_sparse_cooked_texture` cannot remap this subresource in between.
            let sp = sp_mtx.lock();
            let sub = it.sub_coord as usize;
            let should_null = sub < sp.std_mapped.len()
                && !sp.std_mapped[sub]
                && sp.sub_map_gen.get(sub).copied().unwrap_or(0) == it.unmap_gen;
            if should_null && it.num_tiles > 0 && !safety::is_submission_frozen() {
                let _uq = g.tex_copy_queue_lock.lock();
                let coord = D3D12_TILED_RESOURCE_COORDINATE {
                    X: 0,
                    Y: 0,
                    Z: 0,
                    Subresource: it.sub_coord,
                };
                let reg = D3D12_TILE_REGION_SIZE {
                    NumTiles: it.num_tiles,
                    UseBox: false.into(),
                    Width: 0,
                    Height: 0,
                    Depth: 0,
                };
                let flags = [D3D12_TILE_RANGE_FLAG_NULL];
                let counts = [it.num_tiles];
                unsafe {
                    g.tex_copy_queue.UpdateTileMappings(
                        sres,
                        1,
                        Some(&coord),
                        Some(&reg),
                        None,
                        1,
                        Some(flags.as_ptr()),
                        None,
                        Some(counts.as_ptr()),
                        D3D12_TILE_MAPPING_FLAG_NONE,
                    );
                }
                crate::sync_ring::record(
                    g.tex_copy_queue_slot as usize,
                    crate::sync_ring::OP_TILE_MAP,
                    crate::sync_ring::TAG_TILE_UNMAP,
                    std::ptr::null_mut(),
                    it.num_tiles as u64,
                    it.sub_coord as u16,
                );
                crate::diag_hang::record_tile_op(
                    true,
                    sres.as_raw() as usize,
                    0,
                    it.sub_coord,
                    it.num_tiles,
                    1,
                );
                did_null_unmap = true;
            }
            drop(sp);
        }
        tiles_to_stage2.extend(it.tiles);
    }
    if did_null_unmap && !safety::is_submission_frozen() {
        if let Some(Some(pipe_mtx)) = ASYNC_TEX_PIPE.get() {
            let mut ap = pipe_mtx.lock();
            if ap.open_slot.is_some() {
                let _ = ap.flush_open_batch(g);
            } else {
                let _uq = g.tex_copy_queue_lock.lock();
                let fv = safety::on_queue_execute(g.tex_copy_queue_slot);
                if fv != 0 {
                    ap.fence_val = fv;
                    ASYNC_TEX_LAST_FV.store(fv, Ordering::Release);
                }
            }
        }
    }
    if !tiles_to_stage2.is_empty() {
        let cur_frame = LAST_FRAME.load(Ordering::Acquire);
        let stage2_stamp = TexRetireStamp {
            frame: cur_frame.saturating_add(crate::frame_ring::frame_lag_min() as u64),
            async_fv: ASYNC_TEX_LAST_FV.load(Ordering::Acquire),
            fvs: safety::capture_all_queue_fvs(),
        };
        retired_tiles().lock().push_back(RetiredTilesItem {
            stamp: stage2_stamp,
            tiles: tiles_to_stage2,
        });
    }
}

// =============================================================================
// Bounded Pressure-Aware Placed Texture Resource Pool (`PlacedTexResPool`)
// =============================================================================
// Recycles fence-completed, refcount==1, non-UAV `COMMON`-layout placed `ID3D12Resource`s
// (`<= 1 MiB`) keyed by exact D3D12 resource descriptor shape so steady-state streaming
// (`13x1` 1D LUTs, `64x64`/`128x128`/`256x256`/`512x512` textures) avoids thousands of
// synchronous `CreatePlacedResource2` -> `NtGdiDdDDIMapGpuVirtualAddress`/`CreateAllocation`
// kernel calls on `RT`. Automatically trimmed to 0 MiB at `Moderate+` memory pressure.

const PLACED_RES_POOL_SMALL_MAX_BYTES: u64 = 32 * 1024 * 1024;
const PLACED_RES_POOL_MED_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PLACED_RES_POOL_SMALL_ITEM_CUTOFF: u64 = 64 * 1024;
const PLACED_RES_POOL_MAX_ITEM_BYTES: u64 = 1024 * 1024;

#[inline]
fn placed_res_pool_max_per_key(vram_bytes: u64) -> usize {
    if vram_bytes <= 16 * 1024 {
        512
    } else if vram_bytes <= 64 * 1024 {
        256
    } else if vram_bytes <= 256 * 1024 {
        64
    } else {
        32
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct PlacedResKey {
    dim: i32,
    width: u64,
    height: u32,
    depth_or_array: u16,
    mips: u16,
    format: i32,
    is_small_4k: bool,
}

struct PooledPlacedRes {
    res: ID3D12Resource,
    heap_idx: usize,
    start_block: u32,
    block_count: u32,
    is_small_4k: bool,
    vram_bytes: u64,
}
unsafe impl Send for PooledPlacedRes {}

struct PlacedResPoolState {
    by_key: FxHashMap<PlacedResKey, Vec<PooledPlacedRes>>,
    small_bytes: u64,
    med_bytes: u64,
    pooled_bytes: u64,
    pooled_count: usize,
}

static PLACED_RES_POOL: OnceLock<Mutex<PlacedResPoolState>> = OnceLock::new();
static PLACED_RES_POOL_HITS: AtomicU64 = AtomicU64::new(0);
static PLACED_RES_POOL_PUSHES: AtomicU64 = AtomicU64::new(0);
static PLACED_RES_POOL_BYTES: AtomicU64 = AtomicU64::new(0);

#[inline]
fn placed_res_pool() -> &'static Mutex<PlacedResPoolState> {
    PLACED_RES_POOL.get_or_init(|| {
        Mutex::new(PlacedResPoolState {
            by_key: FxHashMap::default(),
            small_bytes: 0,
            med_bytes: 0,
            pooled_bytes: 0,
            pooled_count: 0,
        })
    })
}

#[inline]
fn com_refcount_is_one(res: &ID3D12Resource) -> bool {
    let obj = res.as_raw();
    if obj.is_null() {
        return false;
    }
    unsafe {
        let vtbl = *(obj as *const *const usize);
        if vtbl.is_null() {
            return false;
        }
        let add_ref: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(1));
        let release: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
        let after_add = add_ref(obj);
        let _ = release(obj);
        after_add == 2
    }
}

fn try_pop_placed_res(key: PlacedResKey) -> Option<(ID3D12Resource, usize, u32, u32, bool)> {
    if PLACED_RES_POOL_BYTES.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let mut pool = placed_res_pool().lock();
    let item = {
        let bucket = pool.by_key.get_mut(&key)?;
        bucket.pop()?
    };
    if item.vram_bytes <= PLACED_RES_POOL_SMALL_ITEM_CUTOFF {
        pool.small_bytes = pool.small_bytes.saturating_sub(item.vram_bytes);
    } else {
        pool.med_bytes = pool.med_bytes.saturating_sub(item.vram_bytes);
    }
    pool.pooled_bytes = pool.small_bytes.saturating_add(pool.med_bytes);
    pool.pooled_count = pool.pooled_count.saturating_sub(1);
    PLACED_RES_POOL_BYTES.store(pool.pooled_bytes, Ordering::Relaxed);
    PLACED_RES_POOL_HITS.fetch_add(1, Ordering::Relaxed);
    Some((
        item.res,
        item.heap_idx,
        item.start_block,
        item.block_count,
        item.is_small_4k,
    ))
}

fn try_recycle_placed_res(
    res: ID3D12Resource,
    hidx: usize,
    sblk: u32,
    cnt: u32,
    is_small: bool,
) -> Option<ID3D12Resource> {
    let vram_bytes = (cnt as u64) * if is_small { 4096 } else { 65536 };
    if safety::is_submission_frozen()
        || crate::diag_hang::enabled()
        || vram_bytes == 0
        || vram_bytes > PLACED_RES_POOL_MAX_ITEM_BYTES
        || crate::mem_pressure::level() != crate::mem_pressure::PressureLevel::Normal
        || crate::dxr::dxgi_over_budget()
        || !com_refcount_is_one(&res)
    {
        return Some(res);
    }
    let desc = unsafe { res.GetDesc() };
    if desc.Flags != D3D12_RESOURCE_FLAG_NONE
        || desc.SampleDesc.Count != 1
        || desc.Layout != D3D12_TEXTURE_LAYOUT_UNKNOWN
    {
        return Some(res);
    }
    let key = PlacedResKey {
        dim: desc.Dimension.0,
        width: desc.Width,
        height: desc.Height,
        depth_or_array: desc.DepthOrArraySize,
        mips: desc.MipLevels,
        format: desc.Format.0,
        is_small_4k: is_small,
    };
    let is_small_tier = vram_bytes <= PLACED_RES_POOL_SMALL_ITEM_CUTOFF;
    let mut pool = placed_res_pool().lock();
    if is_small_tier {
        if pool.small_bytes.saturating_add(vram_bytes) > PLACED_RES_POOL_SMALL_MAX_BYTES {
            return Some(res);
        }
    } else if pool.med_bytes.saturating_add(vram_bytes) > PLACED_RES_POOL_MED_MAX_BYTES {
        return Some(res);
    }
    let bucket_len = pool.by_key.get(&key).map_or(0, Vec::len);
    if bucket_len >= placed_res_pool_max_per_key(vram_bytes) {
        return Some(res);
    }
    pool.by_key.entry(key).or_default().push(PooledPlacedRes {
        res,
        heap_idx: hidx,
        start_block: sblk,
        block_count: cnt,
        is_small_4k: is_small,
        vram_bytes,
    });
    if is_small_tier {
        pool.small_bytes = pool.small_bytes.saturating_add(vram_bytes);
    } else {
        pool.med_bytes = pool.med_bytes.saturating_add(vram_bytes);
    }
    pool.pooled_bytes = pool.small_bytes.saturating_add(pool.med_bytes);
    pool.pooled_count = pool.pooled_count.saturating_add(1);
    PLACED_RES_POOL_BYTES.store(pool.pooled_bytes, Ordering::Relaxed);
    PLACED_RES_POOL_PUSHES.fetch_add(1, Ordering::Relaxed);
    None
}

fn drain_placed_res_pool() -> Vec<(ID3D12Resource, usize, u32, u32, bool)> {
    let Some(mtx) = PLACED_RES_POOL.get() else {
        return Vec::new();
    };
    let mut pool = mtx.lock();
    if pool.pooled_count == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(pool.pooled_count);
    for (_, mut bucket) in pool.by_key.drain() {
        for item in bucket.drain(..) {
            out.push((
                item.res,
                item.heap_idx,
                item.start_block,
                item.block_count,
                item.is_small_4k,
            ));
        }
    }
    pool.small_bytes = 0;
    pool.med_bytes = 0;
    pool.pooled_bytes = 0;
    pool.pooled_count = 0;
    PLACED_RES_POOL_BYTES.store(0, Ordering::Relaxed);
    out
}

enum PlacedReclaimMsg {
    DropKeepAlive(Vec<ID3D12Resource>),
    ReclaimPlaced(Vec<(ID3D12Resource, usize, u32, u32, bool)>),
    DestroyPlaced(Vec<(ID3D12Resource, usize, u32, u32, bool)>),
}
unsafe impl Send for PlacedReclaimMsg {}

static ASYNC_PLACED_RECLAIM_TX: OnceLock<std::sync::mpsc::Sender<PlacedReclaimMsg>> =
    OnceLock::new();

fn process_ready_placed_reclaim(
    batch: Vec<(ID3D12Resource, usize, u32, u32, bool)>,
    allow_pool: bool,
) {
    let diag = crate::diag_hang::enabled();
    let mut to_free_64k = Vec::with_capacity(batch.len());
    let mut to_free_4k = Vec::new();
    for (res, hidx, sblk, cnt, is_small) in batch {
        let res = if allow_pool {
            match try_recycle_placed_res(res, hidx, sblk, cnt, is_small) {
                None => continue,
                Some(unpooled) => unpooled,
            }
        } else {
            res
        };
        // Register `(hidx, sblk, cnt, is_small)` BEFORE `Release()` so whichever thread observes
        // `left == 0` atomically reclaims the heap blocks with zero race window.
        let raw_pre = res.as_raw() as usize;
        if raw_pre != 0 {
            deferred_placed_blocks()
                .lock()
                .insert(raw_pre, (hidx, sblk, cnt, is_small));
            DEFERRED_PLACED_COUNT.fetch_add(1, Ordering::AcqRel);
        }
        let (raw, left) = release_d3d_res_raw_count(res);
        if diag && !is_small {
            crate::diag_hang::note_placed_tex_release(raw, left, hidx, sblk, cnt, true);
        }
        if left == 0 && raw != 0 {
            if let Some((h, sb, c, sm)) = deferred_placed_blocks().lock().remove(&raw) {
                DEFERRED_PLACED_COUNT.fetch_sub(1, Ordering::AcqRel);
                if sm {
                    to_free_4k.push((h, sb, c));
                } else {
                    to_free_64k.push((h, sb, c));
                }
            }
        }
    }
    let mut dead_heaps: Vec<ID3D12Heap> = Vec::new();
    if !to_free_64k.is_empty() {
        let mut pool = placed_pool().lock();
        for (hidx, sblk, cnt) in to_free_64k {
            if let Some(h) = pool.free_blocks(hidx, sblk, cnt) {
                if diag {
                    crate::diag_hang::note_placed_tex_heap_dropped(hidx);
                }
                dead_heaps.push(h);
            }
        }
    }
    if !to_free_4k.is_empty() {
        let mut pool = small_pool().lock();
        for (hidx, sblk, cnt) in to_free_4k {
            if let Some(h) = pool.free_blocks(hidx, sblk, cnt) {
                dead_heaps.push(h);
            }
        }
    }
    if !dead_heaps.is_empty() {
        crate::retire::drop_heaps_async(dead_heaps);
    }
}

fn send_placed_reclaim_msg(msg: PlacedReclaimMsg) {
    if safety::is_submission_frozen() {
        match msg {
            PlacedReclaimMsg::DropKeepAlive(ka) => release_tex_keep_alive_vec(ka),
            PlacedReclaimMsg::ReclaimPlaced(batch) => process_ready_placed_reclaim(batch, false),
            PlacedReclaimMsg::DestroyPlaced(batch) => process_ready_placed_reclaim(batch, false),
        }
        return;
    }
    let tx = ASYNC_PLACED_RECLAIM_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<PlacedReclaimMsg>();
        let _ = std::thread::Builder::new()
            .name("gta6-placed-reclaim".into())
            .spawn(move || {
                while let Ok(m) = rx.recv() {
                    match m {
                        PlacedReclaimMsg::DropKeepAlive(ka) => release_tex_keep_alive_vec(ka),
                        PlacedReclaimMsg::ReclaimPlaced(items) => {
                            process_ready_placed_reclaim(items, true)
                        }
                        PlacedReclaimMsg::DestroyPlaced(items) => {
                            process_ready_placed_reclaim(items, false)
                        }
                    }
                }
            });
        tx
    });
    if let Err(e) = tx.send(msg) {
        match e.0 {
            PlacedReclaimMsg::DropKeepAlive(ka) => release_tex_keep_alive_vec(ka),
            PlacedReclaimMsg::ReclaimPlaced(items) => process_ready_placed_reclaim(items, false),
            PlacedReclaimMsg::DestroyPlaced(items) => process_ready_placed_reclaim(items, false),
        }
    }
}

fn dispatch_ready_placed_reclaim_async(batch: Vec<(ID3D12Resource, usize, u32, u32, bool)>) {
    if batch.is_empty() {
        return;
    }
    send_placed_reclaim_msg(PlacedReclaimMsg::ReclaimPlaced(batch));
}

fn dispatch_ready_unmaps_async(batch: Vec<PendingTileUnmapItem>) {
    if batch.is_empty() {
        return;
    }
    if safety::is_submission_frozen() {
        drop(batch);
        return;
    }
    let tx = ASYNC_TILE_UNMAP_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<PendingTileUnmapItem>>();
        let _ = std::thread::Builder::new()
            .name("gta6-tile-unmapper".into())
            .spawn(move || {
                while let Ok(items) = rx.recv() {
                    process_ready_unmaps(items);
                }
            });
        tx
    });
    if let Err(e) = tx.send(batch) {
        process_ready_unmaps(e.0);
    }
}

pub fn async_upload_done() -> u64 {
    ASYNC_TEX_FENCE
        .get()
        .map_or(u64::MAX - 1, |f| unsafe { f.GetCompletedValue() })
}

pub fn reclaim_retired(cur_frame: u64) -> u64 {
    LAST_FRAME.store(cur_frame, Ordering::Release);
    if safety::is_submission_frozen() {
        return 0;
    }
    let Some(g) = device::gpu() else {
        return 0;
    };
    let async_done = async_upload_done();
    if async_done == u64::MAX {
        check_hr_removed(g, 0x887A_0005_u32 as i32, "tex_async_reclaim_fence");
        return 0;
    }
    crate::image::publish_mip_changes(async_done);

    // Drain completed closed AsyncTexPipe slots' `keep_alive` refs BEFORE dispatching
    // `ready_placed` onto the SAME FIFO worker so placed textures drop to `left == 0` promptly
    // every frame (including during Pause Menu when `new_tex == 0`!).
    if let Some(Some(pipe_mtx)) = ASYNC_TEX_PIPE.get() {
        let mut drained_ka: Vec<ID3D12Resource> = Vec::new();
        let mut drained_rec: Vec<ID3D12Resource> = Vec::new();
        if let Some(mut ap) = pipe_mtx.try_lock() {
            let open = ap.open_slot;
            for (i, slot) in ap.slots.iter_mut().enumerate() {
                if Some(i) != open && slot.pending_fv != 0 && slot.pending_fv <= async_done {
                    if !slot.keep_alive.is_empty() {
                        drained_ka.extend(slot.keep_alive.drain(..));
                    }
                    if !slot.recycle_uploads.is_empty() {
                        drained_rec.extend(slot.recycle_uploads.drain(..));
                    }
                }
            }
        }
        if !drained_ka.is_empty() {
            send_placed_reclaim_msg(PlacedReclaimMsg::DropKeepAlive(drained_ka));
        }
        if !drained_rec.is_empty() {
            recycle_upload_bufs(drained_rec);
        }
    }

    let mut ready_unmaps: Vec<PendingTileUnmapItem> = Vec::new();
    {
        let mut uq = pending_tile_unmaps().lock();
        let mut i = 0;
        while i < uq.len() {
            if uq[i].stamp.is_safe(cur_frame, async_done) {
                if let Some(it) = uq.swap_remove_back(i) {
                    ready_unmaps.push(it);
                }
            } else {
                i += 1;
            }
        }
    }
    if !ready_unmaps.is_empty() {
        dispatch_ready_unmaps_async(ready_unmaps);
    }

    let mut freed_count = 0u64;
    let mut ready_committed = Vec::new();
    let mut ready_placed: Vec<(ID3D12Resource, usize, u32, u32, bool)> = Vec::new();
    {
        let mut q = retired_texs().lock();
        let mut i = 0;
        while i < q.len() {
            if q[i].stamp.is_safe(cur_frame, async_done) {
                if let Some(item) = q.swap_remove_back(i) {
                    if let Some((hidx, sblk, cnt, is_small)) = item.placed {
                        ready_placed.push((item.res, hidx, sblk, cnt, is_small));
                    } else {
                        ready_committed.push(item.res);
                    }
                    freed_count += 1;
                }
            } else {
                i += 1;
            }
        }
    }
    if !ready_placed.is_empty() {
        dispatch_ready_placed_reclaim_async(ready_placed);
    }
    if !ready_committed.is_empty() {
        crate::retire::drop_resources_async(ready_committed);
    }
    let mut released_tiles = Vec::new();
    {
        let mut q = retired_tiles().lock();
        let mut i = 0;
        while i < q.len() {
            if q[i].stamp.is_safe(cur_frame, async_done) {
                if let Some(item) = q.swap_remove_back(i) {
                    released_tiles.extend(item.tiles);
                }
            } else {
                i += 1;
            }
        }
    }
    if !released_tiles.is_empty() {
        let dead_heaps = tile_pool().lock().free_tiles(released_tiles);
        if !dead_heaps.is_empty() {
            crate::retire::drop_heaps_async(dead_heaps);
        }
    }
    freed_count
}

// =============================================================================
// Native 32-Slot / 64–128 MiB Async Texture Copy Ring (`g.tex_copy_queue`, SDMA COPY, R5)
// =============================================================================

const ASYNC_TEX_SLOTS: usize = 32;
const ASYNC_TEX_QUARTERS: usize = 8;
const ASYNC_TEX_QUARTER_BYTES_BASE: u64 = 8 * 1024 * 1024;
const ASYNC_TEX_QUARTER_BYTES_LARGE: u64 = 16 * 1024 * 1024;
const ASYNC_TEX_MAX_BATCH_OPS: u32 = 512;

/// Pure sizing policy for `AsyncTexStagingRing` per-quarter size (8 quarters total):
/// - `16 MiB` (`128 MiB` ring) on non-WARP systems with >= 12 GiB dedicated VRAM and >= 24 GiB RAM
///   so 4K/uncompressed textures (>8 MiB) and fast-drive bursts stay on the lock-free SDMA ring.
/// - `8 MiB` (`64 MiB` ring) on smaller VRAM/RAM systems and WARP to avoid extra SysRAM footprint.
#[inline]
fn async_tex_quarter_bytes_policy(
    dedicated_vram_bytes: u64,
    total_phys_ram_bytes: u64,
    is_warp: bool,
) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    if !is_warp && dedicated_vram_bytes >= 12 * GIB && total_phys_ram_bytes >= 24 * GIB {
        ASYNC_TEX_QUARTER_BYTES_LARGE
    } else {
        ASYNC_TEX_QUARTER_BYTES_BASE
    }
}

#[inline]
fn query_total_phys_ram_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        ms.ullTotalPhys
    } else {
        0
    }
}

#[inline]
fn gpu_vram_ge_12g() -> bool {
    static GE_12G: OnceLock<bool> = OnceLock::new();
    *GE_12G.get_or_init(|| {
        device::gpu().is_some_and(|g| {
            !g.caps.is_warp
                && unsafe { g.adapter.GetDesc1().ok() }
                    .is_some_and(|d| (d.DedicatedVideoMemory as u64) >= 12 * 1024 * 1024 * 1024)
        })
    })
}

/// Target pre-warmed spare DEFAULT heap count for placed (16 MiB) and sparse tile (8 MiB) pools.
/// Preserves zero extra VRAM overhead on < 12 GiB GPUs / WARP / VRAM-tight pressure while
/// cushioning fast-drive streaming bursts on 12+ GiB GPUs without synchronous `CreateHeap` stalls.
#[inline]
fn spare_heap_target_eval(
    level: crate::mem_pressure::PressureLevel,
    vram_ge_12g: bool,
    local_vram_tight: bool,
    is_tile: bool,
) -> usize {
    if !vram_ge_12g {
        return 0;
    }
    match level {
        crate::mem_pressure::PressureLevel::Normal => {
            if is_tile { 3 } else { 2 }
        }
        crate::mem_pressure::PressureLevel::Moderate if !local_vram_tight => 1,
        _ => 0,
    }
}

struct AsyncTexSlot {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    list_cmd: Option<ID3D12CommandList>,
    list4: Option<windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList4>,
    diag_seg_id: u32,
    gpu_ts_span: Option<crate::profile::GpuTsSpan>,
    pending_fv: u64,
    keep_alive: Vec<ID3D12Resource>,
    recycle_uploads: Vec<ID3D12Resource>,
}
unsafe impl Send for AsyncTexSlot {}

static SPARE_PLACED_HEAP: OnceLock<Mutex<Vec<ID3D12Heap>>> = OnceLock::new();
static SPARE_HEAP_BUILDING: AtomicBool = AtomicBool::new(false);
static SPARE_SMALL_HEAP: OnceLock<Mutex<Option<ID3D12Heap>>> = OnceLock::new();
static SPARE_SMALL_HEAP_BUILDING: AtomicBool = AtomicBool::new(false);

fn spare_placed_heap_slot() -> &'static Mutex<Vec<ID3D12Heap>> {
    SPARE_PLACED_HEAP.get_or_init(|| Mutex::new(Vec::with_capacity(2)))
}

fn spare_small_heap_slot() -> &'static Mutex<Option<ID3D12Heap>> {
    SPARE_SMALL_HEAP.get_or_init(|| Mutex::new(None))
}

fn maybe_replenish_spare_small_heap() {
    if safety::is_submission_frozen()
        || SMALL_POOL_IDLE_HEAPS.load(Ordering::Relaxed) > 0
        || crate::mem_pressure::level() != crate::mem_pressure::PressureLevel::Normal
        || crate::dxr::dxgi_over_budget()
        || device::gpu().is_none_or(|g| {
            g.caps.is_warp
                || unsafe { g.adapter.GetDesc1().ok() }
                    .is_some_and(|d| (d.DedicatedVideoMemory as u64) < 12 * 1024 * 1024 * 1024)
        })
        || spare_small_heap_slot().lock().is_some()
    {
        return;
    }
    if SPARE_SMALL_HEAP_BUILDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("native-small-spare-heap".into())
        .spawn(|| {
            unsafe {
                let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                );
            }
            if !safety::is_submission_frozen()
                && crate::mem_pressure::level() == crate::mem_pressure::PressureLevel::Normal
            {
                if let Some(g) = device::gpu() {
                    if let Some(h) = create_tex_default_heap(&g.device, SMALL_HEAP_BYTES) {
                        if crate::vram_ledger::enabled() {
                            crate::vram_ledger::track_heap(
                                &h,
                                crate::vram_ledger::Cat::TexPlacedHeap,
                            );
                        }
                        let mut slot = spare_small_heap_slot().lock();
                        if slot.is_none()
                            && !safety::is_submission_frozen()
                            && crate::mem_pressure::level()
                                == crate::mem_pressure::PressureLevel::Normal
                        {
                            *slot = Some(h);
                        }
                    }
                }
            }
            SPARE_SMALL_HEAP_BUILDING.store(false, Ordering::Release);
        });
}

fn create_tex_default_heap(device: &ID3D12Device, bytes: u64) -> Option<ID3D12Heap> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: bytes,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: 65536,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
    };
    let mut heap_opt: Option<ID3D12Heap> = None;
    let t_hp = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
    let res = unsafe { device.CreateHeap(&desc, &mut heap_opt) };
    if let Some(t0) = t_hp {
        let us = t0.elapsed().as_micros() as u64;
        crate::stutter::note_heap_new(us);
        crate::profile::lowframe_note_slow("tex_default_create_heap", us, bytes);
    }
    match res {
        Ok(()) => heap_opt,
        Err(e) => {
            crate::diag_vram_fail::on_placed_tex_heap_fail(e.code().0, bytes);
            None
        }
    }
}

fn maybe_replenish_spare_placed_heap() {
    let target = spare_heap_target_eval(
        crate::mem_pressure::level(),
        gpu_vram_ge_12g(),
        crate::mem_pressure::is_local_vram_tight(),
        false,
    );
    if target == 0
        || safety::is_submission_frozen()
        || crate::dxr::dxgi_over_budget()
    {
        return;
    }
    let idle = PLACED_POOL_IDLE_HEAPS.load(Ordering::Relaxed) as usize;
    let cur_spares = spare_placed_heap_slot().lock().len();
    if idle.saturating_add(cur_spares) >= target {
        return;
    }
    if SPARE_HEAP_BUILDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("native-tex-spare-heap".into())
        .spawn(|| {
            unsafe {
                let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                );
            }
            loop {
                let target_now = spare_heap_target_eval(
                    crate::mem_pressure::level(),
                    gpu_vram_ge_12g(),
                    crate::mem_pressure::is_local_vram_tight(),
                    false,
                );
                if target_now == 0 || safety::is_submission_frozen() || crate::dxr::dxgi_over_budget() {
                    break;
                }
                let idle_now = PLACED_POOL_IDLE_HEAPS.load(Ordering::Relaxed) as usize;
                let have_now = spare_placed_heap_slot().lock().len();
                if idle_now.saturating_add(have_now) >= target_now {
                    break;
                }
                let Some(g) = device::gpu() else {
                    break;
                };
                if let Some(h) = create_tex_default_heap(&g.device, PLACED_HEAP_BYTES) {
                    if crate::vram_ledger::enabled() {
                        crate::vram_ledger::track_heap(
                            &h,
                            crate::vram_ledger::Cat::TexPlacedHeap,
                        );
                    }
                    let mut slot = spare_placed_heap_slot().lock();
                    let still_want = spare_heap_target_eval(
                        crate::mem_pressure::level(),
                        gpu_vram_ge_12g(),
                        crate::mem_pressure::is_local_vram_tight(),
                        false,
                    );
                    if !safety::is_submission_frozen() && slot.len() < still_want {
                        slot.push(h);
                        SPARE_TEX_HEAP_BYTES.store(
                            (slot.len() as u64) * PLACED_HEAP_BYTES,
                            Ordering::Relaxed,
                        );
                    } else {
                        break;
                    }
                } else {
                    SPARE_TEX_HEAP_FAIL.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
            SPARE_HEAP_BUILDING.store(false, Ordering::Release);
        });
}

fn alloc_placed_tex_blocks(
    device: &ID3D12Device,
    need_blocks: u32,
) -> Option<(usize, ID3D12Heap, u32)> {
    if need_blocks == 0 || need_blocks > PLACED_HEAP_BLOCKS {
        return None;
    }
    if let Some(hit) = placed_pool().lock().try_alloc_existing(need_blocks) {
        let target_bytes = (spare_heap_target_eval(
            crate::mem_pressure::level(),
            gpu_vram_ge_12g(),
            crate::mem_pressure::is_local_vram_tight(),
            false,
        ) as u64)
            * PLACED_HEAP_BYTES;
        if PLACED_POOL_IDLE_HEAPS.load(Ordering::Relaxed) == 0
            && SPARE_TEX_HEAP_BYTES.load(Ordering::Relaxed) < target_bytes
        {
            maybe_replenish_spare_placed_heap();
        }
        return Some(hit);
    }
    let spare = {
        let mut slot = spare_placed_heap_slot().lock();
        let taken = slot.pop();
        if taken.is_some() {
            SPARE_TEX_HEAP_BYTES.store(
                (slot.len() as u64) * PLACED_HEAP_BYTES,
                Ordering::Relaxed,
            );
        }
        taken
    };
    maybe_replenish_spare_placed_heap();
    let heap = match spare {
        Some(h) => h,
        None => {
            let h = create_tex_default_heap(device, PLACED_HEAP_BYTES)?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_heap(&h, crate::vram_ledger::Cat::TexPlacedHeap);
            }
            h
        }
    };
    let hc = PLACED_POOL_HEAPS.fetch_add(1, Ordering::Relaxed) + 1;
    if hc <= 8 || hc % 16 == 0 {
        safety::log_line(&format!(
            "NativeTex PlacedPool: allocated 16 MiB non-RT/DS texture heap #{hc}"
        ));
    }
    Some(placed_pool().lock().insert_new_heap(heap, need_blocks))
}

fn alloc_small_tex_blocks(
    device: &ID3D12Device,
    need_blocks_4k: u32,
) -> Option<(usize, ID3D12Heap, u32)> {
    if need_blocks_4k == 0 || need_blocks_4k > SMALL_HEAP_BLOCKS {
        return None;
    }
    if let Some(hit) = small_pool().lock().try_alloc_existing(need_blocks_4k) {
        if SMALL_POOL_IDLE_HEAPS.load(Ordering::Relaxed) == 0
            && !SPARE_SMALL_HEAP_BUILDING.load(Ordering::Relaxed)
        {
            maybe_replenish_spare_small_heap();
        }
        return Some(hit);
    }
    let spare = spare_small_heap_slot().lock().take();
    maybe_replenish_spare_small_heap();
    let heap = match spare {
        Some(h) => h,
        None => {
            let h = create_tex_default_heap(device, SMALL_HEAP_BYTES)?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_heap(&h, crate::vram_ledger::Cat::TexPlacedHeap);
            }
            h
        }
    };
    let hc = SMALL_POOL_HEAPS.fetch_add(1, Ordering::Relaxed) + 1;
    if hc <= 8 || hc % 16 == 0 {
        safety::log_line(&format!(
            "NativeTex SmallPool(4K): allocated 4 MiB non-RT/DS texture heap #{hc}"
        ));
    }
    Some(small_pool().lock().insert_new_heap(heap, need_blocks_4k))
}

/// Pure leaf-locked staging ring decoupled from `AsyncTexPipe` (`pipe_mtx`) so `RT` and streaming
/// `[WRK]` threads reserving staging space never block on `CopyTextureRegion`, `ExecuteCommandLists`,
/// `UpdateTileMappings`, or `wait_fence`.
struct AsyncTexStagingRing {
    staging_buf: ID3D12Resource,
    staging_cpu: *mut u8,
    quarter_bytes: u64,
    cur_quarter: usize,
    head: u64,
    quarter_fv: [u64; ASYNC_TEX_QUARTERS],
    quarter_writers: [u32; ASYNC_TEX_QUARTERS],
    fence: ID3D12Fence,
}
unsafe impl Send for AsyncTexStagingRing {}

enum AsyncStagingStep {
    Acquired {
        q: usize,
        res: ID3D12Resource,
        cpu: *mut u8,
        off: u64,
        advanced_quarter: bool,
    },
    NeedFlushAndWait {
        next_q_fv: u64,
    },
    Busy,
}

struct AsyncTexPipe {
    slots: Vec<AsyncTexSlot>,
    cursor: usize,
    fence: ID3D12Fence,
    fence_val: u64,
    event: HANDLE,
    open_slot: Option<usize>,
    open_ops: u32,
    open_max_seq: u64,
}
unsafe impl Send for AsyncTexPipe {}

static ASYNC_TEX_STAGING_RING: OnceLock<Option<Mutex<AsyncTexStagingRing>>> = OnceLock::new();
static ASYNC_TEX_PIPE: OnceLock<Option<Mutex<AsyncTexPipe>>> = OnceLock::new();
static ASYNC_TEX_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();
static ASYNC_TEX_LAST_FV: AtomicU64 = AtomicU64::new(0);
static ASYNC_TEX_OPEN_TARGET_FV: AtomicU64 = AtomicU64::new(0);
static ASYNC_TEX_HAS_OPEN: AtomicBool = AtomicBool::new(false);
static ASYNC_TEX_RECORDED_SEQ: AtomicU64 = AtomicU64::new(0);
static ASYNC_TEX_FLUSHED_SEQ: AtomicU64 = AtomicU64::new(0);
static ASYNC_TEX_BATCH_SEQ: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
static ASYNC_TEX_BATCH_FV: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
static ASYNC_TEX_BATCHES: AtomicU64 = AtomicU64::new(0);
static ASYNC_TEX_OPS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn current_recorded_seq() -> u64 {
    ASYNC_TEX_RECORDED_SEQ.load(Ordering::Acquire)
}

fn async_tex_staging_ring(g: &NativeGpu) -> Option<&'static Mutex<AsyncTexStagingRing>> {
    ASYNC_TEX_STAGING_RING
        .get_or_init(|| unsafe {
            let dedicated_vram = g
                .adapter
                .GetDesc1()
                .ok()
                .map_or(0, |d| d.DedicatedVideoMemory as u64);
            let total_ram = query_total_phys_ram_bytes();
            let quarter_bytes =
                async_tex_quarter_bytes_policy(dedicated_vram, total_ram, g.caps.is_warp);
            let staging_bytes = quarter_bytes * (ASYNC_TEX_QUARTERS as u64);
            let staging_buf = create_upload_buf(&g.device, staging_bytes)?;
            let mut staging_ptr: *mut c_void = std::ptr::null_mut();
            if staging_buf.Map(0, None, Some(&mut staging_ptr)).is_err() || staging_ptr.is_null() {
                return None;
            }
            let fence = g.tex_copy_fence.clone();
            let _ = ASYNC_TEX_FENCE.set(fence.clone());
            ASYNC_STAGING_RING_BYTES.store(staging_bytes, Ordering::Relaxed);
            safety::log_line(&format!(
                "NativeTex AsyncTexStagingRing ready: {} MiB ({} x {} MiB quarters)",
                staging_bytes / (1024 * 1024),
                ASYNC_TEX_QUARTERS,
                quarter_bytes / (1024 * 1024),
            ));
            Some(Mutex::new(AsyncTexStagingRing {
                staging_buf,
                staging_cpu: staging_ptr.cast(),
                quarter_bytes,
                cur_quarter: 0,
                head: 0,
                quarter_fv: [0; ASYNC_TEX_QUARTERS],
                quarter_writers: [0; ASYNC_TEX_QUARTERS],
                fence,
            }))
        })
        .as_ref()
}

#[inline]
fn finish_async_staging_quarter(q: usize, submitted_fv: u64) {
    if let Some(Some(ring_mtx)) = ASYNC_TEX_STAGING_RING.get() {
        ring_mtx.lock().finish_staging_quarter(q, submitted_fv);
    }
}

impl AsyncTexStagingRing {
    fn reserve_staging_step(&mut self, size: u64) -> AsyncStagingStep {
        let sz = size.max(512);
        if sz > self.quarter_bytes {
            return AsyncStagingStep::Busy;
        }
        let mut advanced_quarter = false;
        for _ in 0..=ASYNC_TEX_QUARTERS {
            let cur_q = self.cur_quarter;
            let q_end = ((cur_q as u64) + 1) * self.quarter_bytes;
            let off = (self.head + 511) & !511;
            if off + sz <= q_end {
                self.head = off + sz;
                self.quarter_writers[cur_q] += 1;
                return AsyncStagingStep::Acquired {
                    q: cur_q,
                    res: self.staging_buf.clone(),
                    cpu: unsafe { self.staging_cpu.add(off as usize) },
                    off,
                    advanced_quarter,
                };
            }
            let old_q = cur_q;
            let next_q = (old_q + 1) % ASYNC_TEX_QUARTERS;
            let cur_fv = ASYNC_TEX_OPEN_TARGET_FV
                .load(Ordering::Acquire)
                .max(ASYNC_TEX_LAST_FV.load(Ordering::Acquire));
            if cur_fv > 0 {
                self.quarter_fv[old_q] = self.quarter_fv[old_q].max(cur_fv);
            }
            if self.quarter_writers[next_q] > 0 {
                // Another worker / async-submit job is still staging from `next_q`; never block.
                return AsyncStagingStep::Busy;
            }
            let need = self.quarter_fv[next_q];
            if need > 0 {
                let done = unsafe { self.fence.GetCompletedValue() };
                if done == u64::MAX {
                    return AsyncStagingStep::Busy;
                }
                if done < need {
                    return AsyncStagingStep::NeedFlushAndWait { next_q_fv: need };
                }
            }
            self.quarter_fv[next_q] = 0;
            self.cur_quarter = next_q;
            self.head = (next_q as u64) * self.quarter_bytes;
            advanced_quarter = true;
        }
        AsyncStagingStep::Busy
    }

    #[cfg(test)]
    fn reserve_staging(&mut self, size: u64) -> Option<(usize, ID3D12Resource, *mut u8, u64)> {
        match self.reserve_staging_step(size) {
            AsyncStagingStep::Acquired { q, res, cpu, off, .. } => Some((q, res, cpu, off)),
            _ => None,
        }
    }

    #[inline]
    fn finish_staging_quarter(&mut self, q: usize, submitted_fv: u64) {
        if submitted_fv > 0 {
            self.quarter_fv[q] = self.quarter_fv[q].max(submitted_fv);
        }
        self.quarter_writers[q] = self.quarter_writers[q].saturating_sub(1);
    }
}

/// Lock-free brief wait on `ASYNC_TEX_FENCE` (never holding `ring_mtx` or `pipe_mtx`) so a burst
/// that wraps all 8 quarters of `AsyncTexStagingRing` reclaims the oldest SDMA quarter in ~0.5 ms
/// instead of falling back to hundreds of synchronous `CreateCommittedResource(UPLOAD)` stalls.
fn wait_async_tex_fence_brief(g: &NativeGpu, target_fv: u64, timeout_ms: u32) -> bool {
    if target_fv == 0 || safety::is_submission_frozen() {
        return false;
    }
    let Some(fence) = ASYNC_TEX_FENCE.get() else {
        return false;
    };
    let done0 = unsafe { fence.GetCompletedValue() };
    if done0 == u64::MAX {
        check_hr_removed(g, 0x887A_0005_u32 as i32, "async_tex_ring_wait");
        return false;
    }
    if done0 >= target_fv {
        return true;
    }
    let ev = device::thread_local_fence_event();
    if ev.is_null() {
        return false;
    }
    let t_wait = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
    unsafe {
        device::reset_win_event(ev);
        let done1 = fence.GetCompletedValue();
        if done1 == u64::MAX {
            check_hr_removed(g, 0x887A_0005_u32 as i32, "async_tex_ring_wait");
            return false;
        }
        if done1 >= target_fv {
            return true;
        }
        if fence.SetEventOnCompletion(target_fv, HANDLE(ev)).is_err() {
            return false;
        }
        let _ = WaitForSingleObject(ev, timeout_ms);
    }
    if let Some(t0) = t_wait {
        crate::stutter::note_cpu_fence_wait_tagged(
            crate::stutter::FENCE_SRC_TEX,
            t0.elapsed().as_micros() as u64,
        );
    }
    let after = unsafe { fence.GetCompletedValue() };
    after != u64::MAX && after >= target_fv
}

/// Lock-order-safe staging reservation (`ring_mtx` and `pipe_mtx` are NEVER held simultaneously):
/// 1. Reserves from `AsyncTexStagingRing`; if a quarter boundary was crossed, opportunistically
///    flushes any open `AsyncTexPipe` batch (`try_lock`) so SDMA drains the completed quarter in
///    parallel while subsequent quarters are filled.
/// 2. If all 8 quarters are occupied by already-copied batches (`quarter_writers[next_q] == 0`),
///    flushes any unflushed open `AsyncTexPipe` batch, waits briefly for SDMA completion (~0.5 ms),
///    and retries once before falling back to `MappedUploadPool`.
fn reserve_async_staging(
    g: &NativeGpu,
    ring_mtx: &Mutex<AsyncTexStagingRing>,
    pipe_mtx: &Mutex<AsyncTexPipe>,
    size: u64,
) -> Option<(usize, ID3D12Resource, *mut u8, u64)> {
    // CRITICAL: bind `step` to drop the `ring_mtx` guard BEFORE `match`!
    // In Rust, `match ring_mtx.lock().reserve_staging_step(...)` extends the temporary
    // `MutexGuard` lifetime to the end of the entire `match` expression, which would
    // self-deadlock on the retry `ring_mtx.lock()` inside `NeedFlushAndWait` AND violate
    // lock-ordering with `pipe_mtx`.
    let step = ring_mtx.lock().reserve_staging_step(size);
    match step {
        AsyncStagingStep::Acquired {
            q,
            res,
            cpu,
            off,
            advanced_quarter,
        } => {
            if advanced_quarter && ASYNC_TEX_HAS_OPEN.load(Ordering::Acquire) {
                if let Some(mut ap) = pipe_mtx.try_lock() {
                    if ap.open_slot.is_some() {
                        ap.flush_open_batch(g);
                    }
                }
            }
            Some((q, res, cpu, off))
        }
        AsyncStagingStep::NeedFlushAndWait { next_q_fv } => {
            if ASYNC_TEX_HAS_OPEN.load(Ordering::Acquire) {
                let mut ap = pipe_mtx.lock();
                if ap.open_slot.is_some() {
                    ap.flush_open_batch(g);
                }
            }
            let submitted = ASYNC_TEX_LAST_FV.load(Ordering::Acquire);
            let wait_fv = next_q_fv.min(submitted);
            if wait_fv > 0 {
                let _ = wait_async_tex_fence_brief(g, wait_fv, 50);
            }
            let retry = ring_mtx.lock().reserve_staging_step(size);
            match retry {
                AsyncStagingStep::Acquired { q, res, cpu, off, .. } => Some((q, res, cpu, off)),
                _ => None,
            }
        }
        AsyncStagingStep::Busy => None,
    }
}

fn async_tex_pipe(g: &NativeGpu) -> Option<&'static Mutex<AsyncTexPipe>> {
    let _ = async_tex_staging_ring(g)?;
    ASYNC_TEX_PIPE
        .get_or_init(|| unsafe {
            let fence = g.tex_copy_fence.clone();
            let raw_ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
            if raw_ev.is_null() {
                return None;
            }
            let event = HANDLE(raw_ev);
            let mut slots = Vec::with_capacity(ASYNC_TEX_SLOTS);
            for slot_i in 0..ASYNC_TEX_SLOTS {
                let alloc: ID3D12CommandAllocator = g
                    .device
                    .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
                    .ok()?;
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_cmd_alloc(&alloc);
                }
                let list: ID3D12GraphicsCommandList = g
                    .device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &alloc, None)
                    .ok()?;
                if safety::debug_layer_enabled() || safety::dred_enabled() || crate::diag_hang::enabled() {
                    let nw: Vec<u16> = format!("CL_COPY_TEX_{slot_i}\0").encode_utf16().collect();
                    let _ = list.SetName(windows_core::PCWSTR(nw.as_ptr()));
                }
                let list_cmd = list.cast::<ID3D12CommandList>().ok();
                let list4 = list
                    .cast::<windows::Win32::Graphics::Direct3D12::ID3D12GraphicsCommandList4>()
                    .ok();
                let _ = list.Close();
                slots.push(AsyncTexSlot {
                    alloc,
                    list,
                    list_cmd,
                    list4,
                    diag_seg_id: 0,
                    gpu_ts_span: None,
                    pending_fv: 0,
                    keep_alive: Vec::with_capacity(128),
                    recycle_uploads: Vec::new(),
                });
            }
            let _ = ASYNC_TEX_FENCE.set(fence.clone());
            Some(Mutex::new(AsyncTexPipe {
                slots,
                cursor: 0,
                fence,
                fence_val: 0,
                event,
                open_slot: None,
                open_ops: 0,
                open_max_seq: 0,
            }))
        })
        .as_ref()
}

impl AsyncTexPipe {
    fn wait_fence(&self, g: &NativeGpu, fv: u64) -> bool {
        if fv == 0 {
            return true;
        }
        let _thr_st = crate::sync_ring::ScopedThreadState::enter(
            crate::sync_ring::THR_CPU_ASYNC_TEX_WAIT,
            self.fence.as_raw(),
            fv,
            0,
        );
        unsafe {
            let t_wait = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
            for attempt in 1..=3 {
                let cur = self.fence.GetCompletedValue();
                if cur == u64::MAX {
                    check_hr_removed(g, 0x887A_0005_u32 as i32, "async_tex_wait");
                    return false;
                }
                if cur >= fv {
                    if let Some(t0) = t_wait {
                        crate::stutter::note_cpu_fence_wait_tagged(
                            crate::stutter::FENCE_SRC_TEX,
                            t0.elapsed().as_micros() as u64,
                        );
                    }
                    return true;
                }
                device::reset_win_event(self.event.0);
                let cur2 = self.fence.GetCompletedValue();
                if cur2 == u64::MAX {
                    check_hr_removed(g, 0x887A_0005_u32 as i32, "async_tex_wait");
                    return false;
                }
                if cur2 >= fv {
                    if let Some(t0) = t_wait {
                        crate::stutter::note_cpu_fence_wait_tagged(
                            crate::stutter::FENCE_SRC_TEX,
                            t0.elapsed().as_micros() as u64,
                        );
                    }
                    return true;
                }
                if self.fence.SetEventOnCompletion(fv, self.event).is_err() {
                    check_hr_removed(g, 0x887A_0005_u32 as i32, "async_tex_set_ev");
                    return false;
                }
                let wait_res = WaitForSingleObject(self.event.0, 5000);
                let now = self.fence.GetCompletedValue();
                if now == u64::MAX {
                    check_hr_removed(g, 0x887A_0006_u32 as i32, "async_tex_timeout");
                    return false;
                }
                if now >= fv {
                    if let Some(t0) = t_wait {
                        crate::stutter::note_cpu_fence_wait_tagged(
                            crate::stutter::FENCE_SRC_TEX,
                            t0.elapsed().as_micros() as u64,
                        );
                    }
                    return true;
                }
                if wait_res != 0 {
                    let reason = g.device.GetDeviceRemovedReason();
                    safety::log_line(&format!(
                        "WARN: NativeTex AsyncTexPipe fence wait timeout #{attempt} (want={fv}, cur={now}, removed={reason:?})"
                    ));
                    if reason.is_err() {
                        let hr = reason.err().map_or(0x887A_0006_u32 as i32, |e| e.code().0);
                        check_hr_removed(g, hr, "async_tex_timeout");
                        return false;
                    }
                }
                if attempt == 3 {
                    check_hr_removed(g, 0x887A_0006_u32 as i32, "async_tex_timeout3");
                    return false;
                }
            }
        }
        false
    }

    fn flush_open_batch(&mut self, g: &NativeGpu) -> u64 {
        let Some(idx) = self.open_slot.take() else {
            return self.fence_val;
        };
        let ops = self.open_ops;
        let max_seq = self.open_max_seq;
        self.open_ops = 0;
        let slot = &mut self.slots[idx];
        unsafe {
            let seg_id = std::mem::take(&mut slot.diag_seg_id);
            if seg_id != 0 && crate::diag_hang::enabled() {
                let last_res = slot.keep_alive.last().map_or(0, |r| r.as_raw() as usize as u64);
                crate::diag_hang::record_op(
                    slot.list4.as_ref(),
                    1,
                    seg_id,
                    crate::diag_hang::OP_UPLOAD_TEX_DMA,
                    None,
                    None,
                    last_res,
                    ops as u64,
                    slot.keep_alive.len() as u32,
                );
                crate::diag_hang::end_seg(slot.list4.as_ref(), 1, seg_id);
            }
            if let Some(sp) = slot.gpu_ts_span.take() {
                crate::profile::gpu_ts_end(&slot.list, sp);
            }
            let _ = slot.list.Close();
            if ops == 0 || safety::is_submission_frozen() {
                ASYNC_TEX_OPEN_TARGET_FV.store(0, Ordering::Release);
                ASYNC_TEX_HAS_OPEN.store(false, Ordering::Release);
                let ka = std::mem::take(&mut slot.keep_alive);
                let rec = std::mem::take(&mut slot.recycle_uploads);
                if !ka.is_empty() {
                    send_placed_reclaim_msg(PlacedReclaimMsg::DropKeepAlive(ka));
                }
                if !rec.is_empty() {
                    recycle_upload_bufs(rec);
                }
                return self.fence_val;
            }
            if let Some(cl) = slot.list_cmd.clone() {
                let _uq = g.tex_copy_queue_lock.lock();
                if seg_id != 0 {
                    crate::diag_hang::note_seg_submitted(seg_id, 0, 0);
                }
                g.tex_copy_queue.ExecuteCommandLists(&[Some(cl)]);
                crate::sync_ring::record(
                    g.tex_copy_queue_slot as usize,
                    crate::sync_ring::OP_EXEC,
                    crate::sync_ring::TAG_TEX_DMA_EXEC,
                    std::ptr::null_mut(),
                    ops as u64,
                    0,
                );
                let fv = safety::on_queue_execute(g.tex_copy_queue_slot);
                drop(_uq);
                if fv == 0 {
                    ASYNC_TEX_OPEN_TARGET_FV.store(0, Ordering::Release);
                    ASYNC_TEX_HAS_OPEN.store(false, Ordering::Release);
                    check_hr_removed(g, 0x887A_0005_u32 as i32, "async_tex_sig");
                    return self.fence_val;
                }
                self.fence_val = fv;
                slot.pending_fv = fv;
                let ridx = (fv as usize) & 63;
                ASYNC_TEX_BATCH_FV[ridx].store(fv, Ordering::Relaxed);
                ASYNC_TEX_BATCH_SEQ[ridx].store(max_seq, Ordering::Release);
                // Publish `ASYNC_TEX_LAST_FV` and `ASYNC_TEX_FLUSHED_SEQ` strictly BEFORE clearing
                // `ASYNC_TEX_OPEN_TARGET_FV` / `ASYNC_TEX_HAS_OPEN` so lock-free readers never
                // observe a stale lower fence!
                ASYNC_TEX_LAST_FV.store(fv, Ordering::Release);
                ASYNC_TEX_FLUSHED_SEQ.fetch_max(max_seq, Ordering::Release);
                ASYNC_TEX_OPEN_TARGET_FV.store(0, Ordering::Release);
                ASYNC_TEX_HAS_OPEN.store(false, Ordering::Release);
                let batches = ASYNC_TEX_BATCHES.fetch_add(1, Ordering::Relaxed) + 1;
                if batches == 1 || batches == 50 || batches % 200 == 0 {
                    safety::log_line(&format!(
                        "NativeTex AsyncCopyDMA batches={batches} ops={} (last_batch_ops={ops})",
                        ASYNC_TEX_OPS.load(Ordering::Relaxed),
                    ));
                }
                return fv;
            }
            ASYNC_TEX_OPEN_TARGET_FV.store(0, Ordering::Release);
            ASYNC_TEX_HAS_OPEN.store(false, Ordering::Release);
        }
        self.fence_val
    }

    fn ensure_open_slot(&mut self, g: &NativeGpu) -> Option<usize> {
        if let Some(idx) = self.open_slot {
            return Some(idx);
        }
        let idx = self.cursor % self.slots.len();
        self.cursor = self.cursor.wrapping_add(1);
        let pending = self.slots[idx].pending_fv;
        if pending > 0 && !self.wait_fence(g, pending) {
            return None;
        }
        let slot = &mut self.slots[idx];
        slot.pending_fv = 0;
        let ka = std::mem::take(&mut slot.keep_alive);
        let rec = std::mem::take(&mut slot.recycle_uploads);
        if !ka.is_empty() {
            send_placed_reclaim_msg(PlacedReclaimMsg::DropKeepAlive(ka));
        }
        if !rec.is_empty() {
            recycle_upload_bufs(rec);
        }
        unsafe {
            if slot.alloc.Reset().is_err() || slot.list.Reset(&slot.alloc, None).is_err() {
                return None;
            }
        }
        slot.diag_seg_id = if crate::diag_hang::enabled() {
            crate::diag_hang::begin_seg(slot.list4.as_ref(), 1, slot.list.as_raw() as usize, 0)
        } else {
            0
        };
        slot.gpu_ts_span = crate::profile::gpu_ts_begin(
            &slot.list,
            1,
            crate::profile::GPU_TAG_RUNTIME_REUP_DMA,
        );
        self.open_slot = Some(idx);
        self.open_ops = 0;
        ASYNC_TEX_OPEN_TARGET_FV.store(self.fence_val.saturating_add(1), Ordering::Release);
        ASYNC_TEX_HAS_OPEN.store(true, Ordering::Release);
        Some(idx)
    }

    fn submit_cooked_copy(
        &mut self,
        g: &NativeGpu,
        dst_res: &ID3D12Resource,
        staging_res: &ID3D12Resource,
        staging_base_off: u64,
        footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
        keep_src: Option<ID3D12Resource>,
    ) -> u64 {
        if safety::is_submission_frozen() {
            if let Some(src_keep) = keep_src {
                recycle_upload_bufs(vec![src_keep]);
            }
            return 0;
        }
        if self.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
            self.flush_open_batch(g);
        }
        let Some(idx) = self.ensure_open_slot(g) else {
            if let Some(src_keep) = keep_src {
                recycle_upload_bufs(vec![src_keep]);
            }
            if !safety::is_submission_frozen() {
                if let Err(rem) = unsafe { g.device.GetDeviceRemovedReason() } {
                    safety::trip_device_removed(rem.code().0, "tex_cooked::submit_cooked_copy");
                } else {
                    safety::log_line("WARN: tex_cooked::submit_cooked_copy ensure_open_slot returned None");
                }
            }
            return 0;
        };
        unsafe {
            let slot = &mut self.slots[idx];
            // Non-owning shallow handles inside ManuallyDrop (never dropped): both `dst_res`
            // (cloned once below into `keep_alive`) and `staging_res` (owned by ring / `keep_src`)
            // remain live for the entire CopyTextureRegion loop, eliminating ~20 COM AddRef/Release
            // atomic operations per streamed texture.
            let dst_raw_handle = std::ptr::read(dst_res);
            let src_raw_handle = std::ptr::read(staging_res);
            let mut dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(dst_raw_handle)),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: 0,
                },
            };
            let mut src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(src_raw_handle)),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(),
                },
            };
            for (sub, fp) in footprints.iter().enumerate() {
                let mut placed = *fp;
                placed.Offset += staging_base_off;
                dst_loc.Anonymous.SubresourceIndex = sub as u32;
                src_loc.Anonymous.PlacedFootprint = placed;
                slot.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            }
            slot.keep_alive.push(dst_res.clone());
            if let Some(src_keep) = keep_src {
                slot.recycle_uploads.push(src_keep);
            }
        }
        self.open_ops += 1;
        let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        self.open_max_seq = self.open_max_seq.max(seq);
        ASYNC_TEX_OPS.fetch_add(1, Ordering::Relaxed);
        let ready = self.fence_val + 1;
        if self.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
            self.flush_open_batch(g);
        }
        ready
    }
}

const DIRECT_TEX_QUARTERS: usize = 4;
const DIRECT_TEX_QUARTER_BYTES: u64 = 8 * 1024 * 1024;
const DIRECT_TEX_STAGING_BYTES: u64 = DIRECT_TEX_QUARTER_BYTES * (DIRECT_TEX_QUARTERS as u64);
const DIRECT_TEX_MAX_BATCH_OPS: u32 = 32;

struct DirectLinearSlot {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    list_cmd: Option<ID3D12CommandList>,
    list7: Option<ID3D12GraphicsCommandList7>,
    pending_fv: u64,
    event: HANDLE,
    keep_alive: Vec<ID3D12Resource>,
    recycle_uploads: Vec<ID3D12Resource>,
}
unsafe impl Send for DirectLinearSlot {}

struct DirectLinearPipe {
    slots: Vec<DirectLinearSlot>,
    cursor: usize,
    staging_buf: ID3D12Resource,
    staging_cpu: *mut u8,
    cur_quarter: usize,
    head: u64,
    quarter_fv: [u64; DIRECT_TEX_QUARTERS],
    quarter_writers: [u32; DIRECT_TEX_QUARTERS],
    fence: ID3D12Fence,
    fence_val: u64,
    open_slot: Option<usize>,
    open_ops: u32,
    open_quarters: u8,
    open_transitioned: Vec<(ID3D12Resource, usize, i32, u32)>,
    open_written_subres: Vec<(usize, u32)>,
}
unsafe impl Send for DirectLinearPipe {}

static DIRECT_TEX_PIPE: OnceLock<Option<Mutex<DirectLinearPipe>>> = OnceLock::new();
static DIRECT_TEX_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();
static DIRECT_TEX_LAST_FV: AtomicU64 = AtomicU64::new(0);
static DIRECT_TEX_HAS_OPEN: AtomicBool = AtomicBool::new(false);
static DIRECT_TEX_BATCHES: AtomicU64 = AtomicU64::new(0);
static DIRECT_TEX_OPS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn direct_batch_needs_flush(
    open_ops: u32,
    transitioned: &[(usize, i32, u32)],
    written_subres: &[(usize, u32)],
    dst_raw: usize,
    cur_lay: i32,
    cur_state: u32,
    first_subres: u32,
    num_subres: u32,
) -> bool {
    if open_ops == 0 {
        return false;
    }
    if open_ops >= DIRECT_TEX_MAX_BATCH_OPS {
        return true;
    }
    if transitioned
        .iter()
        .any(|&(r, lay, st)| r == dst_raw && (lay != cur_lay || st != cur_state))
    {
        return true;
    }
    for si in 0..num_subres {
        if written_subres.contains(&(dst_raw, first_subres + si)) {
            return true;
        }
    }
    false
}

fn direct_tex_pipe(g: &NativeGpu) -> Option<&'static Mutex<DirectLinearPipe>> {
    DIRECT_TEX_PIPE
        .get_or_init(|| unsafe {
            let fence = g.upload_fence.clone();
            let staging_hp = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            };
            let staging_rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: DIRECT_TEX_STAGING_BYTES,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
            };
            let mut staging_opt: Option<ID3D12Resource> = None;
            g.device
                .CreateCommittedResource(
                    &staging_hp,
                    D3D12_HEAP_FLAG_NONE,
                    &staging_rd,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut staging_opt,
                )
                .ok()?;
            let staging_buf = staging_opt?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_resource(&g.device, &staging_buf, crate::vram_ledger::Cat::TexUpload);
            }
            let mut staging_ptr: *mut c_void = std::ptr::null_mut();
            if staging_buf.Map(0, None, Some(&mut staging_ptr)).is_err() || staging_ptr.is_null() {
                return None;
            }
            let mut slots = Vec::with_capacity(16);
            for slot_idx in 0..16 {
                let slot_ev = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
                if slot_ev.is_null() { return None; }
                let alloc: ID3D12CommandAllocator =
                    g.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_cmd_alloc(&alloc);
                }
                let list: ID3D12GraphicsCommandList =
                    g.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).ok()?;
                if g.debug_enabled {
                    let name = format!("CL_DIRECT_TEX_{slot_idx}");
                    let mut w: Vec<u16> = name.encode_utf16().collect();
                    w.push(0);
                    let _ = list.SetName(windows_core::PCWSTR(w.as_ptr()));
                }
                let list_cmd = list.cast::<ID3D12CommandList>().ok();
                let list7 = if g.caps.enhanced_barriers_supported {
                    list.cast::<ID3D12GraphicsCommandList7>().ok()
                } else { None };
                let _ = list.Close();
                slots.push(DirectLinearSlot {
                    alloc, list, list_cmd, list7, pending_fv: 0, event: HANDLE(slot_ev),
                    keep_alive: Vec::new(), recycle_uploads: Vec::new(),
                });
            }
            let _ = DIRECT_TEX_FENCE.set(fence.clone());
            Some(Mutex::new(DirectLinearPipe {
                slots,
                cursor: 0,
                staging_buf,
                staging_cpu: staging_ptr.cast(),
                cur_quarter: 0,
                head: 0,
                quarter_fv: [0; DIRECT_TEX_QUARTERS],
                quarter_writers: [0; DIRECT_TEX_QUARTERS],
                fence,
                fence_val: 0,
                open_slot: None,
                open_ops: 0,
                open_quarters: 0,
                open_transitioned: Vec::with_capacity(8),
                open_written_subres: Vec::with_capacity(32),
            }))
        })
        .as_ref()
}

impl DirectLinearPipe {
    fn reserve_staging(&mut self, g: &NativeGpu, size: u64) -> Option<(usize, ID3D12Resource, *mut u8, u64)> {
        let sz = size.max(512);
        if sz > DIRECT_TEX_QUARTER_BYTES {
            return None;
        }
        for _ in 0..=DIRECT_TEX_QUARTERS {
            let cur_q = self.cur_quarter;
            let q_end = ((cur_q as u64) + 1) * DIRECT_TEX_QUARTER_BYTES;
            let off = (self.head + 511) & !511;
            if off + sz <= q_end {
                self.head = off + sz;
                self.quarter_writers[cur_q] += 1;
                return Some((
                    cur_q,
                    self.staging_buf.clone(),
                    unsafe { self.staging_cpu.add(off as usize) },
                    off,
                ));
            }
            let old_q = cur_q;
            let next_q = (old_q + 1) % DIRECT_TEX_QUARTERS;
            if self.quarter_writers[next_q] > 0 {
                return None;
            }
            if self.open_slot.is_some()
                && ((self.open_quarters & ((1u8 << old_q) | (1u8 << next_q))) != 0)
            {
                self.flush_open_batch(g);
            }
            self.quarter_fv[old_q] = self.quarter_fv[old_q].max(self.fence_val);
            let need = self.quarter_fv[next_q];
            if need > 0 {
                let done = unsafe { self.fence.GetCompletedValue() };
                if done == u64::MAX || done < need {
                    return None;
                }
            }
            self.quarter_fv[next_q] = 0;
            self.cur_quarter = next_q;
            self.head = (next_q as u64) * DIRECT_TEX_QUARTER_BYTES;
        }
        None
    }

    #[inline]
    fn finish_staging_quarter(&mut self, q: usize, submitted_fv: u64) {
        if submitted_fv > 0 {
            self.quarter_fv[q] = self.quarter_fv[q].max(submitted_fv);
        }
        self.quarter_writers[q] = self.quarter_writers[q].saturating_sub(1);
    }

    fn flush_open_batch(&mut self, g: &NativeGpu) -> u64 {
        let Some(idx) = self.open_slot.take() else {
            DIRECT_TEX_HAS_OPEN.store(false, Ordering::Release);
            return self.fence_val;
        };
        let ops = std::mem::replace(&mut self.open_ops, 0);
        let q_mask = std::mem::replace(&mut self.open_quarters, 0);
        let transitioned = std::mem::take(&mut self.open_transitioned);
        self.open_written_subres.clear();

        let slot = &mut self.slots[idx];
        for (res, _raw, cur_lay, cur_state) in transitioned {
            emit_linear_upload_barrier(
                g,
                &slot.list,
                slot.list7.as_ref(),
                &res,
                8,
                cur_lay,
                D3D12_RESOURCE_STATE_COPY_DEST.0 as u32,
                cur_state,
            );
        }
        unsafe {
            let _ = slot.list.Close();
        }
        if ops == 0 || safety::is_submission_frozen() {
            DIRECT_TEX_HAS_OPEN.store(false, Ordering::Release);
            let ka = std::mem::take(&mut slot.keep_alive);
            let rec = std::mem::take(&mut slot.recycle_uploads);
            if !ka.is_empty() {
                send_placed_reclaim_msg(PlacedReclaimMsg::DropKeepAlive(ka));
            }
            if !rec.is_empty() {
                recycle_upload_bufs(rec);
            }
            return self.fence_val;
        }
        if let Some(cl) = slot.list_cmd.clone() {
            let _uq = g.upload_queue_lock.lock();
            if safety::is_submission_frozen() {
                drop(_uq);
                DIRECT_TEX_HAS_OPEN.store(false, Ordering::Release);
                let ka = std::mem::take(&mut slot.keep_alive);
                let rec = std::mem::take(&mut slot.recycle_uploads);
                if !ka.is_empty() {
                    send_placed_reclaim_msg(PlacedReclaimMsg::DropKeepAlive(ka));
                }
                if !rec.is_empty() {
                    recycle_upload_bufs(rec);
                }
                return self.fence_val;
            }
            unsafe {
                g.upload_queue.ExecuteCommandLists(&[Some(cl)]);
            }
            let fv = safety::on_queue_execute(g.upload_queue_slot);
            drop(_uq);
            if fv != 0 {
                slot.pending_fv = fv;
                self.fence_val = self.fence_val.max(fv);
                for q in 0..DIRECT_TEX_QUARTERS {
                    if (q_mask & (1u8 << q)) != 0 {
                        self.quarter_fv[q] = self.quarter_fv[q].max(fv);
                    }
                }
                // Publish `DIRECT_TEX_LAST_FV` strictly BEFORE clearing `DIRECT_TEX_HAS_OPEN`
                // so lock-free readers in `pending_direct_tex_fence` never miss the new batch.
                DIRECT_TEX_LAST_FV.store(fv, Ordering::Release);
            }
            DIRECT_TEX_HAS_OPEN.store(false, Ordering::Release);
            let batches = DIRECT_TEX_BATCHES.fetch_add(1, Ordering::Relaxed) + 1;
            if batches == 1 || batches == 50 || batches % 500 == 0 {
                safety::log_line(&format!(
                    "NativeTex DirectLinearDMA batches={batches} ops={} (last_batch_ops={ops})",
                    DIRECT_TEX_OPS.load(Ordering::Relaxed),
                ));
            }
            return self.fence_val;
        }
        DIRECT_TEX_HAS_OPEN.store(false, Ordering::Release);
        self.fence_val
    }
}

fn acquire_direct_open_slot<'a>(
    mtx: &'a Mutex<DirectLinearPipe>,
) -> Option<(parking_lot::MutexGuard<'a, DirectLinearPipe>, usize)> {
    loop {
        if safety::is_submission_frozen() {
            return None;
        }
        let wait_info = {
            let mut dp = mtx.lock();
            if safety::is_submission_frozen() {
                return None;
            }
            if let Some(idx) = dp.open_slot {
                return Some((dp, idx));
            }
            let n = dp.slots.len();
            let done_now = unsafe { dp.fence.GetCompletedValue() };
            if done_now == u64::MAX {
                return None;
            }
            let start = dp.cursor % n;
            let mut ready: Option<usize> = None;
            for step in 0..n {
                let cand = (start + step) % n;
                if dp.slots[cand].pending_fv <= done_now {
                    ready = Some(cand);
                    break;
                }
            }
            if let Some(idx) = ready {
                dp.cursor = idx.wrapping_add(1);
                let slot = &mut dp.slots[idx];
                slot.pending_fv = 0;
                let ka = std::mem::take(&mut slot.keep_alive);
                let rec = std::mem::take(&mut slot.recycle_uploads);
                if !ka.is_empty() {
                    send_placed_reclaim_msg(PlacedReclaimMsg::DropKeepAlive(ka));
                }
                if !rec.is_empty() {
                    recycle_upload_bufs(rec);
                }
                let ok = unsafe {
                    slot.alloc.Reset().is_ok() && slot.list.Reset(&slot.alloc, None).is_ok()
                };
                if !ok {
                    return None;
                }
                dp.open_slot = Some(idx);
                dp.open_ops = 0;
                dp.open_quarters = 0;
                dp.open_transitioned.clear();
                dp.open_written_subres.clear();
                return Some((dp, idx));
            }
            let cand = start;
            (dp.slots[cand].pending_fv, dp.fence.clone(), dp.slots[cand].event)
        };
        let (pending, fence, slot_ev) = wait_info;
        unsafe {
            let cur = fence.GetCompletedValue();
            if cur == u64::MAX || safety::is_submission_frozen() {
                return None;
            }
            if cur < pending {
                device::reset_win_event(slot_ev.0);
                if fence.GetCompletedValue() < pending {
                    let _ = fence.SetEventOnCompletion(pending, slot_ev);
                    WaitForSingleObject(slot_ev.0, 5000);
                }
            }
        }
    }
}

fn submit_direct_linear_copy(
    g: &NativeGpu,
    dst_res: &ID3D12Resource,
    cur_lay: i32,
    cur_state: u32,
    first_subres: u32,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    staging_res: &ID3D12Resource,
    base_off: u64,
    mut keep_src: Option<ID3D12Resource>,
    recycle_src: bool,
    staged_q: Option<usize>,
    need_flush: bool,
) -> bool {
    let release_keep = |keep: &mut Option<ID3D12Resource>| {
        if recycle_src {
            if let Some(src) = keep.take() {
                recycle_upload_bufs(vec![src]);
            }
        } else {
            let _ = keep.take();
        }
    };
    if safety::is_submission_frozen() {
        if let (Some(q), Some(mtx)) = (staged_q, direct_tex_pipe(g)) {
            mtx.lock().finish_staging_quarter(q, 0);
        }
        release_keep(&mut keep_src);
        return false;
    }
    let Some(mtx) = direct_tex_pipe(g) else {
        release_keep(&mut keep_src);
        return false;
    };
    let dst_raw = dst_res.as_raw() as usize;
    let num_subres = footprints.len() as u32;
    let (mut dp, idx) = loop {
        let Some((mut dp, idx)) = acquire_direct_open_slot(mtx) else {
            if let Some(q) = staged_q {
                mtx.lock().finish_staging_quarter(q, 0);
            }
            release_keep(&mut keep_src);
            return false;
        };
        let tr_view: Vec<(usize, i32, u32)> = dp
            .open_transitioned
            .iter()
            .map(|&(_, r, lay, st)| (r, lay, st))
            .collect();
        if direct_batch_needs_flush(
            dp.open_ops,
            &tr_view,
            &dp.open_written_subres,
            dst_raw,
            cur_lay,
            cur_state,
            first_subres,
            num_subres,
        ) {
            dp.flush_open_batch(g);
            drop(dp);
            continue;
        }
        break (dp, idx);
    };

    let already_transitioned = dp.open_transitioned.iter().any(|&(_, r, _, _)| r == dst_raw);
    {
        let slot = &mut dp.slots[idx];
        if !already_transitioned {
            emit_linear_upload_barrier(
                g,
                &slot.list,
                slot.list7.as_ref(),
                dst_res,
                cur_lay,
                8,
                cur_state,
                D3D12_RESOURCE_STATE_COPY_DEST.0 as u32,
            );
            slot.keep_alive.push(dst_res.clone());
        }
        unsafe {
            for (si, fp) in footprints.iter().enumerate() {
                let mut placed = *fp;
                placed.Offset += base_off;
                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(dst_res.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        SubresourceIndex: first_subres + (si as u32),
                    },
                };
                let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(staging_res.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: placed },
                };
                slot.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
                let mut dl = dst_loc;
                let mut sl = src_loc;
                std::mem::ManuallyDrop::drop(&mut dl.pResource);
                std::mem::ManuallyDrop::drop(&mut sl.pResource);
            }
        }
        if let Some(src_keep) = keep_src.take() {
            if recycle_src {
                slot.recycle_uploads.push(src_keep);
            } else {
                slot.keep_alive.push(src_keep);
            }
        }
    }
    if !already_transitioned {
        dp.open_transitioned.push((dst_res.clone(), dst_raw, cur_lay, cur_state));
    }
    for si in 0..num_subres {
        dp.open_written_subres.push((dst_raw, first_subres + si));
    }
    dp.open_ops += 1;
    DIRECT_TEX_OPS.fetch_add(1, Ordering::Relaxed);
    if let Some(q) = staged_q {
        dp.open_quarters |= 1u8 << q;
        dp.quarter_writers[q] = dp.quarter_writers[q].saturating_sub(1);
    }
    DIRECT_TEX_HAS_OPEN.store(true, Ordering::Release);
    if need_flush || dp.open_ops >= DIRECT_TEX_MAX_BATCH_OPS {
        dp.flush_open_batch(g);
    }
    true
}

pub fn pending_direct_tex_fence(out_fence: *mut *mut c_void, out_fv: *mut u64) -> u32 {
    if DIRECT_TEX_HAS_OPEN.load(Ordering::Acquire) {
        if let (Some(g), Some(Some(pipe_mtx))) = (crate::device::gpu(), DIRECT_TEX_PIPE.get()) {
            let mut dp = pipe_mtx.lock();
            if dp.open_slot.is_some() {
                dp.flush_open_batch(g);
            }
        }
    }
    let fv = DIRECT_TEX_LAST_FV.load(Ordering::Acquire);
    if fv == 0 { return 0; }
    let Some(fence) = DIRECT_TEX_FENCE.get() else { return 0 };
    let done = unsafe { fence.GetCompletedValue() };
    if done != u64::MAX && done < fv {
        if !out_fence.is_null() { unsafe { *out_fence = fence.as_raw() }; }
        if !out_fv.is_null() { unsafe { *out_fv = fv }; }
        return 1;
    }
    0
}

fn emit_linear_upload_barrier(
    g: &NativeGpu,
    list: &ID3D12GraphicsCommandList,
    cl7_opt: Option<&ID3D12GraphicsCommandList7>,
    res: &ID3D12Resource,
    before_lay: i32,
    after_lay: i32,
    before_st: u32,
    after_st: u32,
) {
    if g.caps.enhanced_barriers_supported {
        if let Some(cl7) = cl7_opt {
            if before_lay != after_lay {
                let (sb, ab) = crate::image::default_sync_access_for_layout(before_lay);
                let (sa, aa) = crate::image::default_sync_access_for_layout(after_lay);
                let mut tb = D3D12_TEXTURE_BARRIER {
                    SyncBefore: sb,
                    SyncAfter: sa,
                    AccessBefore: ab,
                    AccessAfter: aa,
                    LayoutBefore: windows::Win32::Graphics::Direct3D12::D3D12_BARRIER_LAYOUT(before_lay),
                    LayoutAfter: windows::Win32::Graphics::Direct3D12::D3D12_BARRIER_LAYOUT(after_lay),
                    pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                    Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                        IndexOrFirstMipLevel: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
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
                if crate::diag_shader_capture::enabled() {
                    crate::diag_shader_capture::note_tex_barrier(
                        res.as_raw() as usize,
                        windows::Win32::Graphics::Direct3D12::D3D12_BARRIER_LAYOUT(after_lay),
                    );
                }
                unsafe {
                    cl7.Barrier(std::slice::from_ref(&grp));
                    std::mem::ManuallyDrop::drop(&mut tb.pResource);
                }
            }
            return;
        }
    }
    let mut bar = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: D3D12_RESOURCE_STATES(before_st as i32),
                StateAfter: D3D12_RESOURCE_STATES(after_st as i32),
            }),
        },
    };
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&bar));
        let mut tr = std::mem::ManuallyDrop::take(&mut bar.Anonymous.Transition);
        std::mem::ManuallyDrop::drop(&mut tr.pResource);
    }
}

#[inline]
pub(crate) fn is_copy_queue_compatible(g: &NativeGpu, cur_lay: i32, cur_state: u32) -> bool {
    if g.caps.enhanced_barriers_supported {
        cur_lay == 0 || cur_lay == 8
    } else {
        cur_state == 0 || cur_state == 0x400
    }
}

/// Uploads linear CPU subresource bytes (`sga::Image::Init` initial data or Windows Media Foundation
/// decoded video planes) directly through `AsyncTexPipe` (`COPY` SDMA) when `COMMON`/`COPY_DEST`,
/// or `DirectLinearPipe` (`DIRECT`) when a non-`COMMON` layout transition is required.
pub fn upload_linear_subresources(
    g: &NativeGpu,
    dst_res: &ID3D12Resource,
    cur_lay: i32,
    cur_state: u32,
    first_subres: u32,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    total_bytes: u64,
    fill_staging: impl FnOnce(*mut u8),
) -> bool {
    if total_bytes == 0 || footprints.is_empty() || safety::is_submission_frozen() {
        return false;
    }
    let copy_ok = is_copy_queue_compatible(g, cur_lay, cur_state);
    let mut fill_opt = Some(fill_staging);
    if copy_ok {
        let Some(ring_mtx) = async_tex_staging_ring(g) else {
            return false;
        };
        let Some(pipe_mtx) = async_tex_pipe(g) else {
            return false;
        };
        let reserved = reserve_async_staging(g, ring_mtx, pipe_mtx, total_bytes);
        if let Some((q, sres, ptr, off)) = reserved {
            if let Some(f) = fill_opt.take() {
                f(ptr);
            }
            let (ok, fv) = {
                let mut ap = pipe_mtx.lock();
                let ok = record_linear_copy(
                    &mut ap, g, dst_res, first_subres, footprints,
                    &sres, off, None, false, false,
                );
                let fv = if ok {
                    if ap.open_slot.is_some() { ap.fence_val + 1 } else { ap.fence_val }
                } else {
                    0
                };
                (ok, fv)
            };
            ring_mtx.lock().finish_staging_quarter(q, fv);
            return ok;
        }
    } else if total_bytes <= DIRECT_TEX_QUARTER_BYTES {
        if let Some(mtx) = direct_tex_pipe(g) {
            let reserved = mtx.lock().reserve_staging(g, total_bytes);
            if let Some((q, sres, ptr, off)) = reserved {
                if let Some(f) = fill_opt.take() {
                    f(ptr);
                }
                return submit_direct_linear_copy(
                    g, dst_res, cur_lay, cur_state, first_subres, footprints,
                    &sres, off, None, false, Some(q), false,
                );
            }
        }
    }
    let Some(sres) = acquire_upload_buf(&g.device, total_bytes) else {
        return false;
    };
    note_mapped_fb_upload(total_bytes);
    let mut mp: *mut c_void = std::ptr::null_mut();
    if unsafe { sres.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
        recycle_upload_bufs(vec![sres]);
        return false;
    }
    if let Some(f) = fill_opt.take() {
        f(mp.cast());
    }
    unsafe { sres.Unmap(0, None) };
    if safety::is_submission_frozen() {
        recycle_upload_bufs(vec![sres]);
        return false;
    }
    let sref = sres.clone();
    if copy_ok {
        let Some(pipe_mtx) = async_tex_pipe(g) else {
            recycle_upload_bufs(vec![sres]);
            return false;
        };
        let mut ap = pipe_mtx.lock();
        record_linear_copy(
            &mut ap, g, dst_res, first_subres, footprints,
            &sref, 0, Some(sres), true, true,
        )
    } else {
        submit_direct_linear_copy(
            g, dst_res, cur_lay, cur_state, first_subres, footprints,
            &sref, 0, Some(sres), true, None, true,
        )
    }
}

#[cfg(test)]
pub(crate) fn submit_mapped_texture(
    g: &NativeGpu, dst: &ID3D12Resource, layout: i32, state: u32, subres: u32,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT, upload: ID3D12Resource,
) {
    if safety::is_submission_frozen() {
        recycle_upload_bufs(vec![upload]);
        return;
    }
    let src_ref = upload.clone();
    let copy_compat = is_copy_queue_compatible(g, layout, state);
    let ok = if copy_compat {
        if let Some(pipe) = async_tex_pipe(g) {
            let mut ap = pipe.lock();
            record_linear_copy(
                &mut ap, g, dst, subres, &[footprint],
                &src_ref, 0, Some(upload), true, true,
            )
        } else {
            recycle_upload_bufs(vec![upload]);
            false
        }
    } else {
        submit_direct_linear_copy(
            g, dst, layout, state, subres, &[footprint],
            &src_ref, 0, Some(upload), true, None, false,
        )
    };
    if !ok {
        if safety::is_submission_frozen() {
            return;
        }
        if let Err(rem) = unsafe { g.device.GetDeviceRemovedReason() } {
            safety::trip_device_removed(rem.code().0, "tex_cooked::submit_mapped_texture");
            return;
        }
        let kind = if copy_compat { "copy" } else { "direct" };
        safety::log_line(&format!(
            "WARN: tex_cooked::submit_mapped_texture({kind}) failed dst={:p} subres={subres}",
            dst.as_raw()
        ));
    }
}

const MAPPED_TEX_DIRECT_SLOTS: usize = 16;
const MAPPED_TEX_MAX_BATCH_OPS: u32 = 128;

static MAPPED_TEX_HAS_PENDING: AtomicBool = AtomicBool::new(false);
static MAPPED_TEX_LAST_FV: AtomicU64 = AtomicU64::new(0);
static MAPPED_TEX_LAST_FENCE_PTR: AtomicU64 = AtomicU64::new(0);

struct MappedTexDirectSlot {
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    list_cmd: Option<ID3D12CommandList>,
    list7: Option<ID3D12GraphicsCommandList7>,
    pending_fv: u64,
    event: HANDLE,
    keep_alive: Vec<ID3D12Resource>,
}

struct MappedTexDirectPipe {
    dev_raw: usize,
    slots: Vec<MappedTexDirectSlot>,
    cursor: usize,
    open_slot: Option<usize>,
    open_ops: u32,
    fence: ID3D12Fence,
    submitted_fv: u64,
    wait_event: HANDLE,
}
unsafe impl Send for MappedTexDirectPipe {}

static MAPPED_TEX_DIRECT_PIPE: OnceLock<Mutex<Option<MappedTexDirectPipe>>> = OnceLock::new();

fn init_mapped_tex_direct_pipe(g: &NativeGpu) -> Option<MappedTexDirectPipe> {
    let fence: ID3D12Fence = unsafe {
        g.device
            .CreateFence(0, windows::Win32::Graphics::Direct3D12::D3D12_FENCE_FLAG_NONE)
    }
    .ok()?;
    let wait_ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    let mut slots = Vec::with_capacity(MAPPED_TEX_DIRECT_SLOTS);
    for slot_idx in 0..MAPPED_TEX_DIRECT_SLOTS {
        let alloc: ID3D12CommandAllocator =
            unsafe { g.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.ok()?;
        let list: ID3D12GraphicsCommandList =
            unsafe { g.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .ok()?;
        let slot_ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if g.debug_enabled {
            let name = format!("CL_MAPPED_TEX_DIRECT_{slot_idx}");
            let mut w: Vec<u16> = name.encode_utf16().collect();
            w.push(0);
            let _ = unsafe { list.SetName(windows_core::PCWSTR(w.as_ptr())) };
        }
        let list_cmd = list.cast::<ID3D12CommandList>().ok();
        let list7 = if g.caps.enhanced_barriers_supported {
            list.cast::<ID3D12GraphicsCommandList7>().ok()
        } else {
            None
        };
        let _ = unsafe { list.Close() };
        slots.push(MappedTexDirectSlot {
            alloc,
            list,
            list_cmd,
            list7,
            pending_fv: 0,
            event: HANDLE(slot_ev),
            keep_alive: Vec::new(),
        });
    }
    MAPPED_TEX_LAST_FENCE_PTR.store(fence.as_raw() as usize as u64, Ordering::Release);
    MAPPED_TEX_LAST_FV.store(0, Ordering::Release);
    MAPPED_TEX_HAS_PENDING.store(false, Ordering::Release);
    Some(MappedTexDirectPipe {
        dev_raw: g.device.as_raw() as usize,
        slots,
        cursor: 0,
        open_slot: None,
        open_ops: 0,
        fence,
        submitted_fv: 0,
        wait_event: HANDLE(wait_ev),
    })
}

impl MappedTexDirectPipe {
    fn flush_open_locked(&mut self, g: &NativeGpu) -> Option<u64> {
        let idx = self.open_slot.take()?;
        let ops = self.open_ops;
        self.open_ops = 0;
        MAPPED_TEX_HAS_PENDING.store(false, Ordering::Release);
        if ops == 0 || safety::is_submission_frozen() {
            let _ = unsafe { self.slots[idx].list.Close() };
            self.slots[idx].keep_alive.clear();
            return None;
        }
        let mut submitted: Option<u64> = None;
        unsafe {
            let slot = &mut self.slots[idx];
            if slot.list.Close().is_ok() {
                if let Some(ref cl) = slot.list_cmd {
                    let _ql = g.direct_queue_lock.lock();
                    if !safety::is_submission_frozen() {
                        g.direct_queue.ExecuteCommandLists(&[Some(cl.clone())]);
                        let _ = safety::on_queue_execute(g.direct_queue_slot);
                        let fv = self.submitted_fv + 1;
                        if let Err(e) = g.direct_queue.Signal(&self.fence, fv) {
                            let hr = e.code().0 as u32;
                            if matches!(hr, 0x887A_0005 | 0x887A_0006 | 0x887A_0007) {
                                safety::trip_device_removed(
                                    hr as i32,
                                    "tex_cooked::mapped_tex_direct_signal",
                                );
                            }
                        } else {
                            self.submitted_fv = fv;
                            slot.pending_fv = fv;
                            MAPPED_TEX_LAST_FV.store(fv, Ordering::Release);
                            submitted = Some(fv);
                        }
                    }
                }
            }
            if submitted.is_none() {
                slot.keep_alive.clear();
            }
        }
        submitted
    }
}

/// Flushes any batched mapped-texture copies onto `Q_DIRECT_0` right before queue submission
/// (must be called WITHOUT holding any queue lock).
/// Returns `(1, fence_ptr, fv)` if a mapped-texture batch is in flight for non-direct queues to wait on.
pub(crate) fn flush_pending_mapped_tex_direct_if_any(g: &NativeGpu) -> (u32, *mut c_void, u64) {
    if MAPPED_TEX_HAS_PENDING.load(Ordering::Acquire) {
        if let Some(mtx) = MAPPED_TEX_DIRECT_PIPE.get() {
            let dev_raw = g.device.as_raw() as usize;
            let mut guard = mtx.lock();
            if let Some(pipe) = guard.as_mut().filter(|p| p.dev_raw == dev_raw) {
                let _ = pipe.flush_open_locked(g);
            }
        }
    }
    let fv = MAPPED_TEX_LAST_FV.load(Ordering::Acquire);
    if fv == 0 {
        return (0, std::ptr::null_mut(), 0);
    }
    let fp = MAPPED_TEX_LAST_FENCE_PTR.load(Ordering::Acquire) as usize as *mut c_void;
    if fp.is_null() {
        return (0, std::ptr::null_mut(), 0);
    }
    (1, fp, fv)
}

/// Waits on `Q_DIRECT_0`'s mapped-texture fence until `target_fv` completes so the CPU can safely
/// write into a dynamic texture subresource's persistent `UPLOAD` backing buffer without racing a
/// prior copy. If `target_fv` is still sitting in the unflushed open batch, flushes it first to
/// prevent self-deadlock.
pub(crate) fn wait_mapped_tex_direct_fence(g: &NativeGpu, target_fv: u64) {
    if target_fv == 0 || safety::is_submission_frozen() {
        return;
    }
    let dev_raw = g.device.as_raw() as usize;
    let (fence, ev) = {
        let Some(mtx) = MAPPED_TEX_DIRECT_PIPE.get() else {
            return;
        };
        let mut guard = mtx.lock();
        let Some(pipe) = guard.as_mut() else {
            return;
        };
        if pipe.dev_raw != dev_raw {
            return;
        }
        if target_fv > pipe.submitted_fv && pipe.open_slot.is_some() {
            let _ = pipe.flush_open_locked(g);
        }
        if target_fv > pipe.submitted_fv {
            return;
        }
        (pipe.fence.clone(), pipe.wait_event)
    };
    unsafe {
        let done = fence.GetCompletedValue();
        if done == u64::MAX {
            safety::trip_device_removed(0x887A_0005u32 as i32, "tex_cooked::wait_mapped_tex_direct");
            return;
        }
        if done >= target_fv {
            return;
        }
        device::reset_win_event(ev.0);
        if fence.GetCompletedValue() < target_fv {
            let _ = fence.SetEventOnCompletion(target_fv, ev);
            WaitForSingleObject(ev.0, 5000);
        }
    }
}

/// Records a dynamic mapped texture update (`CopyTextureRegion`) into `Q_DIRECT_0`'s batched
/// `MappedTexDirectPipe`:
/// - All dynamic texture unmaps in a frame (including multi-mip `128x72` pyramids and Scaleform
///   glyph atlases) coalesce into ONE `DIRECT` command list executed at the front of `Q_DIRECT_0`
///   right before `queue_exec_rage` submits scene/UI draws.
/// - Guarantees strict WAR ordering after Frame N-1's draws and strict RAW ordering before Frame N's
///   draws, while signaling `MAPPED_TEX_FENCE` right after the ~0.05 ms copy batch (before Frame N's
///   3D draws) so Frame N+1's `img_map` sees the fence already completed with zero CPU stall.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_mapped_texture_direct(
    g: &NativeGpu,
    dst_res: &ID3D12Resource,
    cur_lay: i32,
    cur_state: u32,
    subres: u32,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    src_res: &ID3D12Resource,
    dst_y: u32,
    src_box: Option<D3D12_BOX>,
    flush_now: bool,
) -> Option<u64> {
    if safety::is_submission_frozen() {
        return None;
    }
    let dev_raw = g.device.as_raw() as usize;
    let mtx = MAPPED_TEX_DIRECT_PIPE.get_or_init(|| Mutex::new(None));
    let mut guard = mtx.lock();
    if guard.as_ref().map_or(true, |p| p.dev_raw != dev_raw) {
        *guard = init_mapped_tex_direct_pipe(g);
    }
    let pipe = guard.as_mut()?;
    if pipe.open_slot.is_none() {
        let done_now = unsafe { pipe.fence.GetCompletedValue() };
        if done_now == u64::MAX {
            safety::trip_device_removed(0x887A_0005u32 as i32, "tex_cooked::mapped_tex_direct");
            return None;
        }
        let n = pipe.slots.len();
        let start = pipe.cursor % n;
        let mut chosen: Option<usize> = None;
        for step in 0..n {
            let cand = (start + step) % n;
            if pipe.slots[cand].pending_fv <= done_now {
                chosen = Some(cand);
                break;
            }
        }
        let idx = match chosen {
            Some(i) => i,
            None => {
                let i = start;
                let need = pipe.slots[i].pending_fv;
                let fence = pipe.fence.clone();
                let ev = pipe.slots[i].event;
                drop(guard);
                unsafe {
                    if fence.GetCompletedValue() < need {
                        device::reset_win_event(ev.0);
                        if fence.GetCompletedValue() < need {
                            let _ = fence.SetEventOnCompletion(need, ev);
                            WaitForSingleObject(ev.0, 5000);
                        }
                    }
                }
                guard = mtx.lock();
                if safety::is_submission_frozen() {
                    return None;
                }
                let p2 = guard.as_mut().filter(|p| p.dev_raw == dev_raw)?;
                if let Some(open_i) = p2.open_slot {
                    open_i
                } else {
                    i
                }
            }
        };
        let pipe = guard.as_mut().filter(|p| p.dev_raw == dev_raw)?;
        if pipe.open_slot.is_none() {
            pipe.cursor = idx.wrapping_add(1);
            let slot = &mut pipe.slots[idx];
            slot.keep_alive.clear();
            if unsafe { slot.alloc.Reset().is_err() || slot.list.Reset(&slot.alloc, None).is_err() }
            {
                return None;
            }
            pipe.open_slot = Some(idx);
            pipe.open_ops = 0;
        }
    }
    let pipe = guard.as_mut().filter(|p| p.dev_raw == dev_raw)?;
    let idx = pipe.open_slot?;
    let assigned_fv = pipe.submitted_fv + 1;
    unsafe {
        let slot = &mut pipe.slots[idx];
        emit_linear_upload_barrier(
            g,
            &slot.list,
            slot.list7.as_ref(),
            dst_res,
            cur_lay,
            8,
            cur_state,
            0x400,
        );
        let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(dst_res.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: subres,
            },
        };
        let src_loc = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(src_res.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: footprint,
            },
        };
        slot.list.CopyTextureRegion(
            &dst_loc,
            0,
            dst_y,
            0,
            &src_loc,
            src_box.as_ref().map(|b| b as *const D3D12_BOX),
        );
        let mut d_drop = dst_loc;
        let mut s_drop = src_loc;
        std::mem::ManuallyDrop::drop(&mut d_drop.pResource);
        std::mem::ManuallyDrop::drop(&mut s_drop.pResource);
        emit_linear_upload_barrier(
            g,
            &slot.list,
            slot.list7.as_ref(),
            dst_res,
            8,
            cur_lay,
            0x400,
            cur_state,
        );
        let dst_raw = dst_res.as_raw();
        if !slot.keep_alive.iter().any(|r| r.as_raw() == dst_raw) {
            slot.keep_alive.push(dst_res.clone());
        }
        let src_raw = src_res.as_raw();
        if !slot.keep_alive.iter().any(|r| r.as_raw() == src_raw) {
            slot.keep_alive.push(src_res.clone());
        }
    }
    pipe.open_ops += 1;
    MAPPED_TEX_HAS_PENDING.store(true, Ordering::Release);
    if flush_now || pipe.open_ops >= MAPPED_TEX_MAX_BATCH_OPS {
        pipe.flush_open_locked(g)
    } else {
        Some(assigned_fv)
    }
}

fn record_linear_copy(
    ap: &mut AsyncTexPipe, g: &NativeGpu, dst_res: &ID3D12Resource,
    first_subres: u32,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT], staging_res: &ID3D12Resource,
    base_off: u64, keep_src: Option<ID3D12Resource>, recycle_src: bool, need_flush: bool,
) -> bool {
    if safety::is_submission_frozen() {
        if recycle_src {
            if let Some(src_keep) = keep_src {
                recycle_upload_bufs(vec![src_keep]);
            }
        }
        return false;
    }
    if ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
        ap.flush_open_batch(g);
    }
    let Some(idx) = ap.ensure_open_slot(g) else {
        if recycle_src {
            if let Some(src_keep) = keep_src {
                recycle_upload_bufs(vec![src_keep]);
            }
        }
        return false;
    };
    unsafe {
        let slot = &mut ap.slots[idx];
        for (si, fp) in footprints.iter().enumerate() {
            let mut placed = *fp;
            placed.Offset += base_off;
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(dst_res.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: first_subres + (si as u32),
                },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(staging_res.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: placed,
                },
            };
            slot.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            let mut dl = dst_loc;
            let mut sl = src_loc;
            std::mem::ManuallyDrop::drop(&mut dl.pResource);
            std::mem::ManuallyDrop::drop(&mut sl.pResource);
        }
        slot.keep_alive.push(dst_res.clone());
        if let Some(src_keep) = keep_src {
            if recycle_src {
                slot.recycle_uploads.push(src_keep);
            } else {
                slot.keep_alive.push(src_keep);
            }
        }
    }
    ap.open_ops += 1;
    let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    ap.open_max_seq = ap.open_max_seq.max(seq);
    ASYNC_TEX_OPS.fetch_add(1, Ordering::Relaxed);
    if need_flush || ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
        ap.flush_open_batch(g);
    }
    true
}

pub fn pending_async_fence_for_seq(
    need_seq: u64,
    out_fence: *mut *mut c_void,
    out_fv: *mut u64,
) -> u32 {
    if !out_fence.is_null() {
        unsafe { *out_fence = std::ptr::null_mut() };
    }
    if !out_fv.is_null() {
        unsafe { *out_fv = 0 };
    }
    if need_seq == 0 {
        return 0;
    }
    if ASYNC_TEX_FLUSHED_SEQ.load(Ordering::Acquire) < need_seq && ASYNC_TEX_HAS_OPEN.load(Ordering::Acquire) {
        if let (Some(g), Some(Some(pipe_mtx))) = (crate::device::gpu(), ASYNC_TEX_PIPE.get()) {
            let mut ap = pipe_mtx.lock();
            if ASYNC_TEX_FLUSHED_SEQ.load(Ordering::Acquire) < need_seq {
                ap.flush_open_batch(g);
            }
        }
    }
    let last_fv = ASYNC_TEX_LAST_FV.load(Ordering::Acquire);
    if last_fv == 0 {
        return 0;
    }
    // Resolve the tightest flushed batch fence covering `need_seq` lock-free so `Q_DIRECT_0`
    // does not stall waiting on newer future-frame uploads queued after `CL.Close()`.
    let mut fv = last_fv;
    for i in 0..64usize {
        let s1 = ASYNC_TEX_BATCH_SEQ[i].load(Ordering::Acquire);
        if s1 >= need_seq {
            let candidate = ASYNC_TEX_BATCH_FV[i].load(Ordering::Acquire);
            let s2 = ASYNC_TEX_BATCH_SEQ[i].load(Ordering::Acquire);
            if s1 == s2 && candidate > 0 && candidate < fv {
                fv = candidate;
            }
        }
    }
    let Some(fence) = ASYNC_TEX_FENCE.get() else {
        return 0;
    };
    let done = unsafe { fence.GetCompletedValue() };
    if done != u64::MAX && done < fv {
        if !out_fence.is_null() {
            unsafe { *out_fence = fence.as_raw() };
        }
        if !out_fv.is_null() {
            unsafe { *out_fv = fv };
        }
        return 1;
    }
    0
}

// =============================================================================
// Native 64 KiB Sparse Tile Pool (`CreateReservedResource2` + `UpdateTileMappings`)
// =============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct SparseShapeKey {
    width: u32,
    height: u32,
    mips: u16,
    format: u32,
}

struct CachedSparseTiling {
    num_tiles_total: u32,
    num_std_mips: u32,
    num_packed_mips: u32,
    packed_tiles: u32,
    start_tile_packed: u32,
    tile_w: u32,
    tile_h: u32,
    tile_d: u32,
    std_w_tiles: Vec<u32>,
    std_h_tiles: Vec<u32>,
    std_d_tiles: Vec<u32>,
    std_start_tile: Vec<u32>,
    sub_tile_counts: Vec<u32>,
}

impl CachedSparseTiling {
    fn to_live_gpu_tiling(&self) -> crate::pc_v2_layout::LiveGpuTiling {
        crate::pc_v2_layout::LiveGpuTiling {
            reserved_ok: self.num_tiles_total > 0,
            num_tiles_total: self.num_tiles_total,
            num_std_mips: self.num_std_mips,
            num_packed_mips: self.num_packed_mips,
            packed_tiles: self.packed_tiles,
            start_tile_packed: self.start_tile_packed,
            tile_w: self.tile_w,
            tile_h: self.tile_h,
            tile_d: self.tile_d,
            std_w_tiles: self.std_w_tiles.clone(),
            std_h_tiles: self.std_h_tiles.clone(),
            std_d_tiles: self.std_d_tiles.clone(),
            std_start_tile: self.std_start_tile.clone(),
        }
    }
}

static SPARSE_TILING_CACHE: OnceLock<RwLock<FxHashMap<SparseShapeKey, Arc<CachedSparseTiling>>>> =
    OnceLock::new();

#[inline]
fn sparse_tiling_cache() -> &'static RwLock<FxHashMap<SparseShapeKey, Arc<CachedSparseTiling>>> {
    SPARSE_TILING_CACHE.get_or_init(|| RwLock::new(FxHashMap::default()))
}

fn create_empty_reserved_2d(g: &NativeGpu, key: SparseShapeKey) -> Option<ID3D12Resource> {
    let sparse_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: key.width.max(1) as u64,
        Height: key.height.max(1),
        DepthOrArraySize: 1,
        MipLevels: key.mips.max(1),
        Format: DXGI_FORMAT(key.format as i32),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut sp_res_opt: Option<ID3D12Resource> = None;
    if g.caps.enhanced_barriers_supported {
        if let Some(dev10) = g.device10.as_ref() {
            let _ = unsafe {
                dev10.CreateReservedResource2(
                    &sparse_desc,
                    D3D12_BARRIER_LAYOUT_COMMON,
                    None,
                    None,
                    None,
                    &mut sp_res_opt,
                )
            };
        }
    }
    if sp_res_opt.is_none() {
        let _ = unsafe {
            g.device.CreateReservedResource(
                &sparse_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut sp_res_opt,
            )
        };
    }
    sp_res_opt
}

fn get_or_query_sparse_tiling(
    g: &NativeGpu,
    key: SparseShapeKey,
    res: &ID3D12Resource,
) -> Arc<CachedSparseTiling> {
    let cache = sparse_tiling_cache();
    if let Some(hit) = cache.read().get(&key) {
        return Arc::clone(hit);
    }
    let total_subs = key.mips.max(1) as usize;
    let mut num_tiles_total = 0u32;
    let mut packed = D3D12_PACKED_MIP_INFO::default();
    let mut tile_shape = D3D12_TILE_SHAPE::default();
    let mut num_subs_t = total_subs as u32;
    let mut sub_tilings = vec![D3D12_SUBRESOURCE_TILING::default(); total_subs];
    unsafe {
        g.device.GetResourceTiling(
            res,
            Some(&mut num_tiles_total),
            Some(&mut packed),
            Some(&mut tile_shape),
            Some(&mut num_subs_t),
            0,
            sub_tilings.as_mut_ptr(),
        );
    }
    let sub_tile_counts: Vec<u32> = sub_tilings
        .iter()
        .map(|t| {
            if t.StartTileIndexInOverallResource == D3D12_PACKED_TILE {
                0
            } else {
                t.WidthInTiles
                    .saturating_mul(t.HeightInTiles as u32)
                    .saturating_mul(t.DepthInTiles as u32)
            }
        })
        .collect();
    let std_n = (packed.NumStandardMips as usize).min(sub_tilings.len());
    let mut std_w_tiles = Vec::with_capacity(std_n);
    let mut std_h_tiles = Vec::with_capacity(std_n);
    let mut std_d_tiles = Vec::with_capacity(std_n);
    let mut std_start_tile = Vec::with_capacity(std_n);
    for t in &sub_tilings[..std_n] {
        std_w_tiles.push(t.WidthInTiles);
        std_h_tiles.push(t.HeightInTiles as u32);
        std_d_tiles.push(t.DepthInTiles as u32);
        std_start_tile.push(t.StartTileIndexInOverallResource);
    }
    let entry = Arc::new(CachedSparseTiling {
        num_tiles_total,
        num_std_mips: packed.NumStandardMips as u32,
        num_packed_mips: packed.NumPackedMips as u32,
        packed_tiles: packed.NumTilesForPackedMips,
        start_tile_packed: packed.StartTileIndexInOverallResource,
        tile_w: tile_shape.WidthInTexels,
        tile_h: tile_shape.HeightInTexels,
        tile_d: tile_shape.DepthInTexels,
        std_w_tiles,
        std_h_tiles,
        std_d_tiles,
        std_start_tile,
        sub_tile_counts,
    });
    cache.write().insert(key, Arc::clone(&entry));
    entry
}

const MAX_TOTAL_POOLED_SPARSE_GPU: usize = 1024;
const MAX_TOTAL_POOLED_SPARSE_WARP: usize = 64;

struct SparseResPool {
    buckets: FxHashMap<SparseShapeKey, Vec<ID3D12Resource>>,
    targets: FxHashMap<SparseShapeKey, usize>,
    pending_q: VecDeque<SparseShapeKey>,
    pending_set: FxHashMap<SparseShapeKey, ()>,
    total_pooled: usize,
    cap: usize,
}
unsafe impl Send for SparseResPool {}

static SPARSE_RES_POOL: OnceLock<Mutex<SparseResPool>> = OnceLock::new();
static SPARSE_RES_POOL_CV: Condvar = Condvar::new();
static SPARSE_POOL_HITS: AtomicU64 = AtomicU64::new(0);
static SPARSE_POOL_MISSES: AtomicU64 = AtomicU64::new(0);
static SPARSE_POOL_LIVE: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn sparse_pool_stats() -> (u64, u64, u64) {
    (
        SPARSE_POOL_HITS.load(Ordering::Relaxed),
        SPARSE_POOL_MISSES.load(Ordering::Relaxed),
        SPARSE_POOL_LIVE.load(Ordering::Relaxed),
    )
}

fn sparse_res_pool() -> &'static Mutex<SparseResPool> {
    SPARSE_RES_POOL.get_or_init(|| {
        let is_warp = device::gpu().is_none_or(|g| g.caps.is_warp);
        Mutex::new(SparseResPool {
            buckets: FxHashMap::default(),
            targets: FxHashMap::default(),
            pending_q: VecDeque::with_capacity(64),
            pending_set: FxHashMap::default(),
            total_pooled: 0,
            cap: if is_warp {
                MAX_TOTAL_POOLED_SPARSE_WARP
            } else {
                MAX_TOTAL_POOLED_SPARSE_GPU
            },
        })
    })
}

fn sparse_prewarm_worker() {
    let pool_mtx = sparse_res_pool();
    loop {
        if safety::is_submission_frozen() {
            return;
        }
        let key = {
            let mut p = pool_mtx.lock();
            while p.pending_q.is_empty() {
                if safety::is_submission_frozen() {
                    return;
                }
                SPARSE_RES_POOL_CV.wait(&mut p);
            }
            let Some(k) = p.pending_q.pop_front() else {
                continue;
            };
            p.pending_set.remove(&k);
            k
        };
        let Some(g) = device::gpu() else {
            return;
        };
        loop {
            if safety::is_submission_frozen() {
                return;
            }
            let need_more = {
                let p = pool_mtx.lock();
                let target = p.targets.get(&key).copied().unwrap_or(0);
                let cur = p.buckets.get(&key).map_or(0, |v| v.len());
                cur < target && p.total_pooled < p.cap
            };
            if !need_more {
                break;
            }
            let Some(res) = create_empty_reserved_2d(g, key) else {
                // Format/shape unsupported or device removed: cancel replenishing this shape.
                pool_mtx.lock().targets.remove(&key);
                break;
            };
            let _ = get_or_query_sparse_tiling(g, key, &res);
            let mut p = pool_mtx.lock();
            if p.total_pooled < p.cap {
                p.buckets.entry(key).or_default().push(res);
                p.total_pooled += 1;
                SPARSE_POOL_LIVE.store(p.total_pooled as u64, Ordering::Relaxed);
            } else {
                drop(p);
                drop(res);
                break;
            }
        }
    }
}

fn ensure_sparse_prewarm_started() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        let Some(g) = device::gpu() else {
            return;
        };
        let is_warp = g.caps.is_warp;
        let t_hi = if is_warp { 2 } else { 48 };
        let t_mid = if is_warp { 2 } else { 24 };
        let t_lo = if is_warp { 1 } else { 16 };
        let seeds: &[(u32, u32, u16, u32, usize)] = &[
            // Top 5 dominant sparse shapes observed at load/streaming (BC7_SRGB/BC7/BC5/BC1 2K, BC4 4K)
            (2048, 2048, 10, 99, t_hi),
            (2048, 2048, 10, 98, t_hi),
            (2048, 2048, 10, 83, t_hi),
            (2048, 2048, 10, 71, t_hi),
            (4096, 4096, 11, 80, t_hi),
            // Common 2K/4K BC1/BC3/BC4/BC5/BC7 shapes
            (2048, 2048, 10, 80, t_mid),
            (2048, 2048, 10, 72, t_mid),
            (2048, 2048, 10, 77, t_mid),
            (2048, 2048, 10, 78, t_mid),
            (4096, 4096, 11, 99, t_mid),
            (4096, 4096, 11, 98, t_mid),
            (4096, 4096, 11, 83, t_mid),
            (4096, 4096, 11, 71, t_mid),
            // Non-square 4Kx2K / 2Kx4K / 2Kx1K / 1Kx2K & 9-mip / 12-mip 2K shapes
            (4096, 2048, 10, 80, t_lo),
            (2048, 4096, 10, 71, t_lo),
            (2048, 1024, 10, 99, t_lo),
            (2048, 1024, 10, 98, t_lo),
            (2048, 1024, 10, 83, t_lo),
            (1024, 2048, 10, 99, t_lo),
            (1024, 2048, 10, 98, t_lo),
            (1024, 2048, 10, 83, t_lo),
            (2048, 1024, 9, 99, t_lo),
            (2048, 1024, 9, 98, t_lo),
            (2048, 1024, 9, 83, t_lo),
            (2048, 1024, 9, 78, t_lo),
            (1024, 2048, 9, 99, t_lo),
            (1024, 2048, 9, 98, t_lo),
            (2048, 2048, 9, 98, t_lo),
            (2048, 2048, 9, 71, t_lo),
            (2048, 2048, 9, 72, t_lo),
            (2048, 2048, 12, 99, t_lo),
            (2048, 2048, 12, 98, t_lo),
        ];
        {
            let mut p = sparse_res_pool().lock();
            for &(w, h, m, fmt, tgt) in seeds {
                let k = SparseShapeKey {
                    width: w,
                    height: h,
                    mips: m,
                    format: fmt,
                };
                p.targets.insert(k, tgt);
                if p.pending_set.insert(k, ()).is_none() {
                    p.pending_q.push_back(k);
                }
            }
        }
        let _ = std::thread::Builder::new()
            .name("gta6-sparse-prewarm".into())
            .spawn(sparse_prewarm_worker);
        SPARSE_RES_POOL_CV.notify_one();
    });
}

fn pop_or_create_sparse_2d(g: &NativeGpu, key: SparseShapeKey) -> Option<ID3D12Resource> {
    let mut wake = false;
    let popped = {
        let mut p = sparse_res_pool().lock();
        let dyn_target = if g.caps.is_warp { 2 } else { 16 };
        let target = *p.targets.entry(key).or_insert(dyn_target);
        let res = p.buckets.get_mut(&key).and_then(|v| v.pop());
        if res.is_some() {
            p.total_pooled = p.total_pooled.saturating_sub(1);
            SPARSE_POOL_LIVE.store(p.total_pooled as u64, Ordering::Relaxed);
        }
        let rem = p.buckets.get(&key).map_or(0, |v| v.len());
        if rem <= target / 2 && p.total_pooled < p.cap && p.pending_set.insert(key, ()).is_none() {
            p.pending_q.push_back(key);
            wake = true;
        }
        res
    };
    if wake {
        SPARSE_RES_POOL_CV.notify_one();
    }
    if let Some(res) = popped {
        SPARSE_POOL_HITS.fetch_add(1, Ordering::Relaxed);
        return Some(res);
    }
    let m = SPARSE_POOL_MISSES.fetch_add(1, Ordering::Relaxed);
    if m < 24 && crate::stutter::diag_deep_enabled() {
        safety::log_line(&format!(
            "[DIAG_DEEP_SPARSE_MISS] #{m} shape={}x{} m={} fmt={}",
            key.width, key.height, key.mips, key.format
        ));
    }
    create_empty_reserved_2d(g, key)
}

fn trim_sparse_res_pool_for_pressure(level: crate::mem_pressure::PressureLevel) {
    let Some(mtx) = SPARSE_RES_POOL.get() else {
        return;
    };
    let is_warp = device::gpu().is_none_or(|g| g.caps.is_warp);
    let target_cap = if is_warp {
        MAX_TOTAL_POOLED_SPARSE_WARP
    } else {
        match level {
            crate::mem_pressure::PressureLevel::Normal => MAX_TOTAL_POOLED_SPARSE_GPU,
            crate::mem_pressure::PressureLevel::Moderate => 512,
            crate::mem_pressure::PressureLevel::High => 256,
            crate::mem_pressure::PressureLevel::Critical => 128,
        }
    };
    let mut dropped = Vec::new();
    {
        let mut guard = mtx.lock();
        let p = &mut *guard;
        p.cap = target_cap;
        if p.total_pooled > target_cap {
            for vec in p.buckets.values_mut() {
                while p.total_pooled > target_cap && !vec.is_empty() {
                    if let Some(res) = vec.pop() {
                        p.total_pooled = p.total_pooled.saturating_sub(1);
                        dropped.push(res);
                    }
                }
                if p.total_pooled <= target_cap {
                    break;
                }
            }
            SPARSE_POOL_LIVE.store(p.total_pooled as u64, Ordering::Relaxed);
        }
    }
    if !dropped.is_empty() {
        crate::retire::drop_resources_async(dropped);
    }
}

const TILE_HEAP_TILES: u32 = 128; // 8 MiB per native PC tile heap chunk (8x finer release vs 64 MiB)

struct TileHeapChunk {
    heap: Option<ID3D12Heap>,
    cap_tiles: usize,
    free_tiles: Vec<u32>,
}

struct TilePool {
    chunks: Vec<TileHeapChunk>,
}
unsafe impl Send for TilePool {}

static TILE_POOL: OnceLock<Mutex<TilePool>> = OnceLock::new();

fn tile_pool() -> &'static Mutex<TilePool> {
    TILE_POOL.get_or_init(|| Mutex::new(TilePool { chunks: Vec::new() }))
}

static SPARE_TILE_HEAP: OnceLock<Mutex<Vec<ID3D12Heap>>> = OnceLock::new();
static SPARE_TILE_HEAP_BUILDING: AtomicBool = AtomicBool::new(false);

fn spare_tile_heap_slot() -> &'static Mutex<Vec<ID3D12Heap>> {
    SPARE_TILE_HEAP.get_or_init(|| Mutex::new(Vec::with_capacity(3)))
}

fn maybe_replenish_spare_tile_heap() {
    let target = spare_heap_target_eval(
        crate::mem_pressure::level(),
        gpu_vram_ge_12g(),
        crate::mem_pressure::is_local_vram_tight(),
        true,
    );
    if target == 0
        || safety::is_submission_frozen()
        || crate::dxr::dxgi_over_budget()
    {
        return;
    }
    let idle = TILE_POOL_IDLE_HEAPS.load(Ordering::Relaxed) as usize;
    let cur_spares = spare_tile_heap_slot().lock().len();
    if idle.saturating_add(cur_spares) >= target {
        return;
    }
    if SPARE_TILE_HEAP_BUILDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("native-tile-spare-heap".into())
        .spawn(|| {
            unsafe {
                let _ = windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    windows_sys::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                );
            }
            let heap_bytes = (TILE_HEAP_TILES as u64) * 65536;
            loop {
                let target_now = spare_heap_target_eval(
                    crate::mem_pressure::level(),
                    gpu_vram_ge_12g(),
                    crate::mem_pressure::is_local_vram_tight(),
                    true,
                );
                if target_now == 0 || safety::is_submission_frozen() || crate::dxr::dxgi_over_budget() {
                    break;
                }
                let idle_now = TILE_POOL_IDLE_HEAPS.load(Ordering::Relaxed) as usize;
                let have_now = spare_tile_heap_slot().lock().len();
                if idle_now.saturating_add(have_now) >= target_now {
                    break;
                }
                let Some(g) = device::gpu() else {
                    break;
                };
                let desc = D3D12_HEAP_DESC {
                    SizeInBytes: heap_bytes,
                    Properties: D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    Alignment: 65536,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                };
                let mut heap_opt: Option<ID3D12Heap> = None;
                if unsafe { g.device.CreateHeap(&desc, &mut heap_opt) }.is_ok() {
                    if let Some(h) = heap_opt {
                        if crate::vram_ledger::enabled() {
                            crate::vram_ledger::track_heap(
                                &h,
                                crate::vram_ledger::Cat::TexTileHeap,
                            );
                        }
                        let mut slot = spare_tile_heap_slot().lock();
                        let still_want = spare_heap_target_eval(
                            crate::mem_pressure::level(),
                            gpu_vram_ge_12g(),
                            crate::mem_pressure::is_local_vram_tight(),
                            true,
                        );
                        if !safety::is_submission_frozen() && slot.len() < still_want {
                            slot.push(h);
                            SPARE_TILE_HEAP_BYTES.store(
                                (slot.len() as u64) * heap_bytes,
                                Ordering::Relaxed,
                            );
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                } else {
                    SPARE_TILE_HEAP_FAIL.fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
            SPARE_TILE_HEAP_BUILDING.store(false, Ordering::Release);
        });
}

fn alloc_sparse_tiles(
    device: &ID3D12Device,
    count: u32,
) -> Option<(usize, ID3D12Heap, Vec<u32>)> {
    if count == 0 {
        return None;
    }
    if let Some(hit) = tile_pool().lock().try_alloc_existing(count) {
        let heap_bytes = (TILE_HEAP_TILES as u64) * 65536;
        let target_bytes = (spare_heap_target_eval(
            crate::mem_pressure::level(),
            gpu_vram_ge_12g(),
            crate::mem_pressure::is_local_vram_tight(),
            true,
        ) as u64)
            * heap_bytes;
        if TILE_POOL_IDLE_HEAPS.load(Ordering::Relaxed) == 0
            && SPARE_TILE_HEAP_BYTES.load(Ordering::Relaxed) < target_bytes
        {
            maybe_replenish_spare_tile_heap();
        }
        return Some(hit);
    }
    let cap_tiles = count.max(TILE_HEAP_TILES);
    let bytes = (cap_tiles as u64) * 65536;
    let spare = if cap_tiles == TILE_HEAP_TILES {
        let mut slot = spare_tile_heap_slot().lock();
        let taken = slot.pop();
        if taken.is_some() {
            SPARE_TILE_HEAP_BYTES.store((slot.len() as u64) * bytes, Ordering::Relaxed);
        }
        taken
    } else {
        None
    };
    maybe_replenish_spare_tile_heap();
    let heap = match spare {
        Some(h) => h,
        None => {
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: bytes,
                Properties: D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                Alignment: 65536,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
            };
            let mut heap_opt: Option<ID3D12Heap> = None;
            let t_hp = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
            let res = unsafe { device.CreateHeap(&desc, &mut heap_opt) };
            if let Some(t0) = t_hp {
                let us = t0.elapsed().as_micros() as u64;
                crate::stutter::note_heap_new(us);
                crate::profile::lowframe_note_slow("sparse_tile_create_heap", us, bytes);
            }
            if let Err(e) = res {
                crate::diag_vram_fail::on_sparse_tile_heap_fail(e.code().0, cap_tiles, bytes);
                return None;
            }
            let h = heap_opt?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_heap(&h, crate::vram_ledger::Cat::TexTileHeap);
            }
            h
        }
    };
    let hc = TILE_POOL_HEAPS.fetch_add(1, Ordering::Relaxed) + 1;
    TILE_POOL_BYTES.fetch_add(bytes, Ordering::Relaxed);
    if hc <= 8 || hc % 16 == 0 {
        safety::log_line(&format!(
            "NativeTex Sparse TilePool: allocated 64 KiB tile heap #{hc} ({:.1} MiB, {cap_tiles} tiles)",
            bytes as f64 / (1024.0 * 1024.0)
        ));
    }
    Some(tile_pool().lock().insert_new_heap(heap, cap_tiles, count))
}

impl TilePool {
    fn try_alloc_existing(&mut self, count: u32) -> Option<(usize, ID3D12Heap, Vec<u32>)> {
        if count == 0 {
            return None;
        }
        let need = count as usize;
        // Best-fit: pick the fullest eligible tile heap so overflow tail heaps drain to 100% free and release VRAM.
        let best_idx = self
            .chunks
            .iter()
            .enumerate()
            .filter(|(_, c)| c.heap.is_some() && c.free_tiles.len() >= need)
            .min_by_key(|(_, c)| c.free_tiles.len())
            .map(|(i, _)| i);
        if let Some(idx) = best_idx {
            let chunk = &mut self.chunks[idx];
            let was_idle = chunk.free_tiles.len() >= chunk.cap_tiles;
            let start = chunk.free_tiles.len() - need;
            let mut tiles = chunk.free_tiles.split_off(start);
            tiles.reverse();
            if let Some(ref h) = chunk.heap {
                if was_idle {
                    let heap_bytes = (chunk.cap_tiles as u64) * 65536;
                    let _ = TILE_POOL_IDLE_HEAPS.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(1)),
                    );
                    let _ = TILE_POOL_IDLE_BYTES.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(heap_bytes)),
                    );
                }
                return Some((idx, h.clone(), tiles));
            }
        }
        None
    }

    fn insert_new_heap(
        &mut self,
        heap: ID3D12Heap,
        cap_tiles: u32,
        count: u32,
    ) -> (usize, ID3D12Heap, Vec<u32>) {
        let need = count as usize;
        let mut free_tiles: Vec<u32> = (0..cap_tiles).rev().collect();
        let start = free_tiles.len() - need;
        let mut tiles = free_tiles.split_off(start);
        tiles.reverse();
        let heap_clone = heap.clone();
        let new_chunk = TileHeapChunk {
            heap: Some(heap),
            cap_tiles: cap_tiles as usize,
            free_tiles,
        };
        if let Some(reuse_idx) = self.chunks.iter().position(|c| c.heap.is_none()) {
            self.chunks[reuse_idx] = new_chunk;
            (reuse_idx, heap_clone, tiles)
        } else {
            let idx = self.chunks.len();
            self.chunks.push(new_chunk);
            (idx, heap_clone, tiles)
        }
    }

    fn free_tiles(&mut self, released: Vec<(usize, Vec<u32>)>) -> Vec<ID3D12Heap> {
        let mut dead_heaps = Vec::new();
        let keep_idle = idle_heap_floor_for_pressure();
        for (idx, tiles) in released {
            if let Some(chunk) = self.chunks.get_mut(idx) {
                if chunk.heap.is_none() {
                    continue;
                }
                let was_idle = chunk.free_tiles.len() >= chunk.cap_tiles;
                chunk.free_tiles.extend(tiles);
                if !was_idle && chunk.free_tiles.len() >= chunk.cap_tiles {
                    let heap_bytes = (chunk.cap_tiles as u64) * 65536;
                    if TILE_POOL_IDLE_HEAPS.load(Ordering::Relaxed) >= keep_idle {
                        chunk.free_tiles.clear();
                        if let Some(old) = chunk.heap.take() {
                            dead_heaps.push(old);
                        }
                        let _ = TILE_POOL_HEAPS.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(1)),
                        );
                        let _ = TILE_POOL_BYTES.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(heap_bytes)),
                        );
                    } else {
                        TILE_POOL_IDLE_HEAPS.fetch_add(1, Ordering::Relaxed);
                        TILE_POOL_IDLE_BYTES.fetch_add(heap_bytes, Ordering::Relaxed);
                    }
                }
            }
        }
        dead_heaps
    }

    fn trim_idle_heaps(&mut self, max_idle: usize) -> Vec<ID3D12Heap> {
        let mut dropped = Vec::new();
        let mut kept = 0usize;
        for chunk in &mut self.chunks {
            if chunk.heap.is_some() && chunk.free_tiles.len() >= chunk.cap_tiles {
                if kept < max_idle {
                    kept += 1;
                } else {
                    let heap_bytes = (chunk.cap_tiles as u64) * 65536;
                    chunk.free_tiles.clear();
                    if let Some(old) = chunk.heap.take() {
                        let _ = TILE_POOL_IDLE_HEAPS.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(1)),
                        );
                        let _ = TILE_POOL_IDLE_BYTES.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(heap_bytes)),
                        );
                        let _ = TILE_POOL_HEAPS.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(1)),
                        );
                        let _ = TILE_POOL_BYTES.fetch_update(
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                            |c| Some(c.saturating_sub(heap_bytes)),
                        );
                        dropped.push(old);
                    }
                }
            }
        }
        dropped
    }
}

/// Non-blocking pressure-driven trim across all idle texture heaps, spare preallocs,
/// `MappedUploadPool`, and `SparseResPool`. Never evicts live textures or lowers quality.
pub fn trim_idle_heaps_for_pressure(level: crate::mem_pressure::PressureLevel) {
    let vram_tight = crate::mem_pressure::is_local_vram_tight();
    let max_idle = idle_heap_floor_eval(level, vram_tight) as usize;
    let placed_spare_cap = spare_heap_target_eval(level, gpu_vram_ge_12g(), vram_tight, false);
    let tile_spare_cap = spare_heap_target_eval(level, gpu_vram_ge_12g(), vram_tight, true);
    let mut dead_heaps: Vec<ID3D12Heap> = Vec::new();
    // Only drain `PLACED_RES_POOL` & `SPARE_SMALL_HEAP` on `High`/`Critical` so genuine `Moderate`
    // pressure trims spare/excess idle heaps smoothly without forcing synchronous CreatePlacedResource
    // / CreateHeap storms on the next frame.
    if level >= crate::mem_pressure::PressureLevel::High {
        let drained_res = drain_placed_res_pool();
        if !drained_res.is_empty() {
            send_placed_reclaim_msg(PlacedReclaimMsg::DestroyPlaced(drained_res));
        }
        if let Some(mtx) = SPARE_SMALL_HEAP.get() {
            let mut slot = mtx.lock();
            if let Some(h) = slot.take() {
                dead_heaps.push(h);
            }
        }
    }
    if let Some(mtx) = SPARE_PLACED_HEAP.get() {
        let mut slot = mtx.lock();
        while slot.len() > placed_spare_cap {
            if let Some(h) = slot.pop() {
                dead_heaps.push(h);
            }
        }
        SPARE_TEX_HEAP_BYTES.store((slot.len() as u64) * PLACED_HEAP_BYTES, Ordering::Relaxed);
    }
    if let Some(mtx) = SPARE_TILE_HEAP.get() {
        let mut slot = mtx.lock();
        while slot.len() > tile_spare_cap {
            if let Some(h) = slot.pop() {
                dead_heaps.push(h);
            }
        }
        let tile_heap_bytes = (TILE_HEAP_TILES as u64) * 65536;
        SPARE_TILE_HEAP_BYTES.store((slot.len() as u64) * tile_heap_bytes, Ordering::Relaxed);
    }
    if let Some(mtx) = PLACED_TEX_POOL.get() {
        dead_heaps.extend(mtx.lock().trim_idle_heaps(max_idle));
    }
    if let Some(mtx) = SMALL_TEX_POOL.get() {
        dead_heaps.extend(mtx.lock().trim_idle_heaps(max_idle));
    }
    if let Some(mtx) = TILE_POOL.get() {
        dead_heaps.extend(mtx.lock().trim_idle_heaps(max_idle));
    }
    if !dead_heaps.is_empty() {
        crate::retire::drop_heaps_async(dead_heaps);
    }
    drain_mapped_upload_pool_to(mapped_upload_pool_cap_bytes());
    trim_sparse_res_pool_for_pressure(level);
}

pub struct SparseTexState {
    num_tiles_total: u32,
    num_std_mips: u32,
    num_packed_mips: u32,
    packed_tiles: u32,
    mips: u32,
    #[allow(dead_code)]
    slices: u32,
    sub_tile_counts: Vec<u32>,
    std_mapped: Vec<bool>,
    std_owned: Vec<Option<(usize, Vec<u32>)>>,
    packed_mapped: Vec<bool>,
    owned_tiles: Vec<(usize, Vec<u32>)>,
    sub_uploaded: Vec<bool>,
    sub_map_gen: Vec<u64>,
    sub_ready_fv: Vec<u64>,
    last_src_addr: u64,
}

impl SparseTexState {
    fn max_ready_fv_from(&self, first_mip: u32) -> u64 {
        let mut mx = 0u64;
        for s in 0..self.slices {
            let base = (s * self.mips) as usize;
            for mip in first_mip..self.mips {
                if let Some(&fv) = self.sub_ready_fv.get(base + mip as usize) {
                    if fv > mx {
                        mx = fv;
                    }
                }
            }
        }
        mx
    }
    fn mapped_bytes(&self) -> u64 {
        let packed_t: u64 = self.owned_tiles.iter().map(|(_, v)| v.len() as u64).sum();
        let std_t: u64 = self
            .std_owned
            .iter()
            .filter_map(|x| x.as_ref().map(|(_, v)| v.len() as u64))
            .sum();
        (packed_t + std_t) * 65536
    }

    fn is_sub_mapped(&self, s: u32, mip: u32) -> bool {
        if mip < self.num_std_mips {
            self.std_mapped
                .get((s * self.mips + mip) as usize)
                .copied()
                .unwrap_or(false)
        } else {
            self.packed_mapped.get(s as usize).copied().unwrap_or(false)
        }
    }
}

// =============================================================================
// Direct PC-Linear Subresource Layout & Staging (ZERO Sidecar, ZERO Fingerprint Bridge!)
// =============================================================================

#[derive(Clone, Copy)]
struct PcD3d12SubFootprint {
    offset: usize,
    sub_bytes: usize,
}

fn compute_pc_d3d12_footprints(spec: &CookedTexSpec) -> Option<(Vec<PcD3d12SubFootprint>, usize)> {
    let fmt = tex_layout::format(spec.format)?;
    let is_3d = spec.dimension == 4;
    let is_1d = spec.dimension == 2;
    let depth3d = if is_3d {
        spec.depth_or_array.max(1) as u32
    } else {
        1
    };
    let slices = if is_3d {
        1
    } else {
        spec.depth_or_array.max(1) as u32
    };
    let mips = spec.mips.max(1) as u32;
    let base_w = if fmt.block > 1 && !is_1d {
        (spec.width.max(1) + 3) & !3
    } else {
        spec.width.max(1)
    };
    let base_h = if is_1d {
        1
    } else if fmt.block > 1 {
        (spec.height.max(1) + 3) & !3
    } else {
        spec.height.max(1)
    };

    let mut out = Vec::with_capacity((slices * mips) as usize);
    let mut cursor = 0usize;
    for _slice in 0..slices {
        for mip in 0..mips {
            cursor = (cursor + 511) & !511;
            let w_tex = (base_w >> mip).max(1);
            let h_tex = if is_1d { 1 } else { (base_h >> mip).max(1) };
            let d_tex = if is_3d { (depth3d >> mip).max(1) as usize } else { 1 };
            let w_elem = w_tex.div_ceil(fmt.block) as usize;
            let h_elem = h_tex.div_ceil(fmt.block) as usize;
            let active_row = w_elem * fmt.bytes as usize;
            let row_pitch = (active_row + 255) & !255;
            let sub_bytes = row_pitch * h_elem * d_tex;
            out.push(PcD3d12SubFootprint {
                offset: cursor,
                sub_bytes,
            });
            cursor += sub_bytes;
        }
    }
    let total = (cursor + 511) & !511;
    Some((out, total))
}

#[inline]
pub fn pc_d3d12_total_bytes(spec: &CookedTexSpec) -> Option<usize> {
    compute_pc_d3d12_footprints(spec).map(|(_, total)| total)
}

fn resident_slice0_bytes(plane0: &crate::tex_layout::Layout, req_first_mip: u32) -> u64 {
    let mips = plane0.mips.len() as u32;
    if mips == 0 || req_first_mip == 0 {
        return plane0.slice_size;
    }
    let fm = req_first_mip.min(mips.saturating_sub(1));
    if fm >= plane0.first_tail_mip {
        if plane0.first_tail_mip > 0 {
            plane0.mips[(plane0.first_tail_mip - 1) as usize]
                .offset
                .max(plane0.alignment.max(4096))
        } else {
            plane0.slice_size
        }
    } else {
        plane0.mips[(fm - 1) as usize]
            .offset
            .max(plane0.alignment.max(4096))
    }
}

fn stage_pc_d3d12_cooked(
    src_cpu_addr: u64,
    pc_fps: &[PcD3d12SubFootprint],
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    num_rows: &[u32],
    mip_shift: u32,
    orig_mips: u32,
    sh_mips: u32,
    slices: u32,
    total_upload_bytes: u64,
    ra: usize,
    staging_cpu: *mut u8,
) {
    let src_base = src_cpu_addr as *const u8;
    let dst_total = total_upload_bytes as usize;
    if mip_shift == 0 {
        let n = dst_total.min(ra);
        unsafe {
            if n > 0 {
                std::ptr::copy_nonoverlapping(src_base, staging_cpu, n);
            }
            if n < dst_total {
                std::ptr::write_bytes(staging_cpu.add(n), 0, dst_total - n);
            }
        }
        return;
    }
    // Avoid blanket zeroing of Write-Combined `UPLOAD` memory: only zero uncovered tails/missing
    // subresources so normal full-mip uploads perform 1 WC write instead of 2.
    for s in 0..slices {
        for local_mip in 0..sh_mips {
            let orig_mip = mip_shift + local_mip;
            let dst_sub = (s * sh_mips + local_mip) as usize;
            let dfp = &footprints[dst_sub];
            let dst_bytes = (dfp.Footprint.RowPitch as usize)
                * (num_rows[dst_sub] as usize)
                * (dfp.Footprint.Depth as usize);
            let dst_off = dfp.Offset as usize;
            if orig_mip >= orig_mips {
                if dst_bytes > 0 {
                    unsafe { std::ptr::write_bytes(staging_cpu.add(dst_off), 0, dst_bytes) };
                }
                continue;
            }
            let src_sub = (s * orig_mips + orig_mip) as usize;
            let Some(sfp) = pc_fps.get(src_sub) else {
                if dst_bytes > 0 {
                    unsafe { std::ptr::write_bytes(staging_cpu.add(dst_off), 0, dst_bytes) };
                }
                continue;
            };
            let copy_len = sfp.sub_bytes.min(dst_bytes);
            let avail_sub = if sfp.offset < ra {
                (ra - sfp.offset).min(copy_len)
            } else {
                0
            };
            if avail_sub > 0 {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src_base.add(sfp.offset),
                        staging_cpu.add(dst_off),
                        avail_sub,
                    );
                }
            }
            if avail_sub < dst_bytes {
                unsafe {
                    std::ptr::write_bytes(
                        staging_cpu.add(dst_off + avail_sub),
                        0,
                        dst_bytes - avail_sub,
                    );
                }
            }
        }
    }
}

fn stage_pc_linear_subresources(
    spec: &CookedTexSpec,
    src_cpu_addr: u64,
    tex_layout: &Texture,
    bpe: usize,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    num_rows: &[u32],
    row_sizes: &[u64],
    first_mip: u32,
    orig_mips: u32,
    sh_mips: u32,
    slices: u32,
    total_upload_bytes: u64,
    ra: usize,
    staging_cpu: *mut u8,
) {
    let src_base = src_cpu_addr as *const u8;
    if spec.layout == 1 {
        let n = (total_upload_bytes as usize).min(ra);
        unsafe {
            std::ptr::copy_nonoverlapping(src_base, staging_cpu, n);
            if n < total_upload_bytes as usize {
                std::ptr::write_bytes(staging_cpu.add(n), 0, total_upload_bytes as usize - n);
            }
        }
        return;
    }
    // Avoid blanket zeroing of Write-Combined `UPLOAD` memory: write active texels once and zero
    // only uncovered slices/rows/tails where source bytes fall short of `CopyTextureRegion` bounds.
    let plane0 = &tex_layout.planes[0].layout;
    let per_slice_sparse_holes = slices > 1 && first_mip > 0;
    let slice_limit = if per_slice_sparse_holes {
        resident_slice0_bytes(plane0, first_mip) as usize
    } else {
        0
    };
    for s in 0..slices {
        let slice_base = (s as u64 * plane0.slice_size) as usize;
        let slice_end = if per_slice_sparse_holes {
            let s_avail = pool1_or_full_len(
                src_cpu_addr.saturating_add(slice_base as u64),
                slice_limit,
            );
            slice_base.saturating_add(s_avail)
        } else {
            ra
        };
        let mut tail_cursor = 0usize;
        for orig_mip in 0..orig_mips {
            let m = &plane0.mips[orig_mip as usize];
            let src_row_bytes = m.width as usize * bpe;
            let src_slice_bytes = src_row_bytes * m.height as usize;
            let src_mip_off = if m.tail.is_none() {
                slice_base + m.offset as usize
            } else {
                tail_cursor = (tail_cursor + 15) & !15;
                let o = slice_base + tail_cursor;
                tail_cursor += src_slice_bytes * m.depth as usize;
                o
            };
            if orig_mip < first_mip {
                continue;
            }
            let local_mip = orig_mip - first_mip;
            if local_mip >= sh_mips {
                continue;
            }
            let sub = (s * sh_mips + local_mip) as usize;
            let fp = &footprints[sub];
            let dst_pitch = fp.Footprint.RowPitch as usize;
            let dst_rows = num_rows[sub] as usize;
            let dst_depth = fp.Footprint.Depth as usize;
            let dst_slice_pitch = dst_pitch * dst_rows;
            let dst_row_bytes = row_sizes[sub] as usize;
            let copy_row = src_row_bytes.min(dst_row_bytes);
            let rows = (m.height as usize).min(dst_rows);
            let depth = (m.depth as usize).min(dst_depth);
            for z in 0..depth {
                let sz_off = src_mip_off + z * src_slice_bytes;
                let dz_off = fp.Offset as usize + z * dst_slice_pitch;
                if src_slice_bytes >= 4096 && sz_off.saturating_add(src_row_bytes * rows) > slice_end {
                    if dst_slice_pitch > 0 {
                        unsafe {
                            std::ptr::write_bytes(staging_cpu.add(dz_off), 0, dst_slice_pitch);
                        }
                    }
                    continue;
                }
                if dst_pitch == src_row_bytes
                    && copy_row == dst_row_bytes
                    && sz_off.saturating_add(src_row_bytes * rows) <= slice_end
                {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            src_base.add(sz_off),
                            staging_cpu.add(dz_off),
                            src_row_bytes * rows,
                        );
                    }
                    if rows < dst_rows {
                        unsafe {
                            std::ptr::write_bytes(
                                staging_cpu.add(dz_off + rows * dst_pitch),
                                0,
                                (dst_rows - rows) * dst_pitch,
                            );
                        }
                    }
                } else {
                    for y in 0..rows {
                        let sy = sz_off + y * src_row_bytes;
                        let dy = dz_off + y * dst_pitch;
                        if sy.saturating_add(copy_row) <= slice_end {
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    src_base.add(sy),
                                    staging_cpu.add(dy),
                                    copy_row,
                                );
                                if copy_row < dst_row_bytes {
                                    std::ptr::write_bytes(
                                        staging_cpu.add(dy + copy_row),
                                        0,
                                        dst_row_bytes - copy_row,
                                    );
                                }
                            }
                        } else if dst_row_bytes > 0 {
                            unsafe {
                                std::ptr::write_bytes(staging_cpu.add(dy), 0, dst_row_bytes);
                            }
                        }
                    }
                    if rows < dst_rows {
                        unsafe {
                            std::ptr::write_bytes(
                                staging_cpu.add(dz_off + rows * dst_pitch),
                                0,
                                (dst_rows - rows) * dst_pitch,
                            );
                        }
                    }
                }
            }
            if depth < dst_depth {
                unsafe {
                    std::ptr::write_bytes(
                        staging_cpu.add(fp.Offset as usize + depth * dst_slice_pitch),
                        0,
                        (dst_depth - depth) * dst_slice_pitch,
                    );
                }
            }
        }
        if orig_mips < first_mip.saturating_add(sh_mips) {
            for local_mip in orig_mips.saturating_sub(first_mip)..sh_mips {
                let sub = (s * sh_mips + local_mip) as usize;
                let fp = &footprints[sub];
                let dst_bytes = (fp.Footprint.RowPitch as usize)
                    * (num_rows[sub] as usize)
                    * (fp.Footprint.Depth as usize);
                if dst_bytes > 0 {
                    unsafe {
                        std::ptr::write_bytes(
                            staging_cpu.add(fp.Offset as usize),
                            0,
                            dst_bytes,
                        );
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LayoutDescKey {
    dimension: u32,
    lw: u32,
    lh: u32,
    depth_or_array: u16,
    mips: u16,
    format: u32,
    swizzle_raw: u32,
}

fn build_layout_desc(spec: &CookedTexSpec) -> Option<Arc<(Dimension, Texture, usize)>> {
    static CACHE: OnceLock<RwLock<FxHashMap<LayoutDescKey, Arc<(Dimension, Texture, usize)>>>> =
        OnceLock::new();
    let dim_enum = match spec.dimension {
        2 => Dimension::Tex1d,
        3 => Dimension::Tex2d,
        4 => Dimension::Tex3d,
        _ => return None,
    };
    let swizzle = if spec.layout == 1 || spec.layout == LAYOUT_PC_D3D12_FOOTPRINT {
        Swizzle::LINEAR
    } else if (spec.layout & !0xFF) == 0x100 {
        Swizzle(spec.layout & 0xFF)
    } else {
        Swizzle::SW_4KB_S
    };
    let (lw, lh) = if (spec.layout & !0xFF) == 0x100 && (spec.layout & 0xFF) != 0 {
        (spec.orig_width.max(1), spec.orig_height.max(1))
    } else {
        (spec.width.max(1), spec.height.max(1))
    };
    let key = LayoutDescKey {
        dimension: spec.dimension,
        lw,
        lh,
        depth_or_array: spec.depth_or_array.max(1),
        mips: spec.mips.max(1),
        format: spec.format,
        swizzle_raw: swizzle.0,
    };
    let cache = CACHE.get_or_init(|| RwLock::new(FxHashMap::default()));
    if let Some(hit) = cache.read().get(&key) {
        return Some(Arc::clone(hit));
    }
    let tdesc = TextureDesc {
        dimension: dim_enum,
        width: lw,
        height: lh,
        depth_or_array: key.depth_or_array as u32,
        mips: key.mips as u32,
        format: spec.format,
        samples: 1,
        swizzle,
    };
    let fmt_info = tex_layout::format(spec.format)?;
    let tl = Texture::new(&tdesc).ok()?;
    let val = Arc::new((dim_enum, tl, fmt_info.bytes as usize));
    cache.write().insert(key, Arc::clone(&val));
    Some(val)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PcD3d12FpKey {
    dimension: u32,
    width: u32,
    height: u32,
    depth_or_array: u16,
    mips: u16,
    format: u32,
}

fn get_cached_pc_d3d12_footprints(
    spec: &CookedTexSpec,
) -> Option<Arc<(Box<[PcD3d12SubFootprint]>, usize)>> {
    static CACHE: OnceLock<RwLock<FxHashMap<PcD3d12FpKey, Arc<(Box<[PcD3d12SubFootprint]>, usize)>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(FxHashMap::default()));
    let key = PcD3d12FpKey {
        dimension: spec.dimension,
        width: spec.width,
        height: spec.height,
        depth_or_array: spec.depth_or_array,
        mips: spec.mips,
        format: spec.format,
    };
    if let Some(hit) = cache.read().get(&key) {
        return Some(Arc::clone(hit));
    }
    let (v, tot) = compute_pc_d3d12_footprints(spec)?;
    let val = Arc::new((v.into_boxed_slice(), tot));
    cache.write().insert(key, Arc::clone(&val));
    Some(val)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct TexAllocFootprintKey {
    dim: i32,
    width: u64,
    height: u32,
    depth_or_array: u16,
    mips: u16,
    format: i32,
    flags: i32,
    total_subs: u32,
}

struct CachedTexAllocFootprints {
    alloc_info: D3D12_RESOURCE_ALLOCATION_INFO,
    /// Non-zero (`4096..61440`) when the driver accepts `D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT`
    /// (`4096`) for this 2D/3D texture, allowing 4 KiB-granularity packing into `SmallTexPool`.
    small_alloc_bytes: u64,
    footprints: Box<[D3D12_PLACED_SUBRESOURCE_FOOTPRINT]>,
    num_rows: Box<[u32]>,
    row_sizes: Box<[u64]>,
    total_upload_bytes: u64,
}

fn get_cached_tex_alloc_footprints(
    device: &ID3D12Device,
    res_desc: &D3D12_RESOURCE_DESC,
    total_subs: usize,
) -> Arc<CachedTexAllocFootprints> {
    static CACHE: OnceLock<RwLock<FxHashMap<TexAllocFootprintKey, Arc<CachedTexAllocFootprints>>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(FxHashMap::default()));
    let key = TexAllocFootprintKey {
        dim: res_desc.Dimension.0,
        width: res_desc.Width,
        height: res_desc.Height,
        depth_or_array: res_desc.DepthOrArraySize,
        mips: res_desc.MipLevels,
        format: res_desc.Format.0,
        flags: res_desc.Flags.0,
        total_subs: total_subs as u32,
    };
    if let Some(hit) = cache.read().get(&key) {
        return Arc::clone(hit);
    }
    let alloc_info = unsafe { device.GetResourceAllocationInfo(0, std::slice::from_ref(res_desc)) };
    let mut small_alloc_bytes = 0u64;
    if (res_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || res_desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D)
        && res_desc.SampleDesc.Count == 1
        && res_desc.Flags == D3D12_RESOURCE_FLAG_NONE
        && alloc_info.SizeInBytes > 0
        && alloc_info.SizeInBytes <= 65536
    {
        let mut small_desc = *res_desc;
        small_desc.Alignment = 4096;
        let small_info =
            unsafe { device.GetResourceAllocationInfo(0, std::slice::from_ref(&small_desc)) };
        if small_info.Alignment == 4096
            && small_info.SizeInBytes > 0
            && small_info.SizeInBytes < 65536
            && (small_info.SizeInBytes & 4095) == 0
        {
            small_alloc_bytes = small_info.SizeInBytes;
        }
    }
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); total_subs];
    let mut num_rows = vec![0u32; total_subs];
    let mut row_sizes = vec![0u64; total_subs];
    let mut total_upload_bytes = 0u64;
    unsafe {
        device.GetCopyableFootprints(
            res_desc,
            0,
            total_subs as u32,
            0,
            Some(footprints.as_mut_ptr()),
            Some(num_rows.as_mut_ptr()),
            Some(row_sizes.as_mut_ptr()),
            Some(&mut total_upload_bytes),
        );
    }
    let entry = Arc::new(CachedTexAllocFootprints {
        alloc_info,
        small_alloc_bytes,
        footprints: footprints.into_boxed_slice(),
        num_rows: num_rows.into_boxed_slice(),
        row_sizes: row_sizes.into_boxed_slice(),
        total_upload_bytes,
    });
    cache.write().insert(key, Arc::clone(&entry));
    entry
}

pub fn create_for_image_with_owner(
    spec: CookedTexSpec,
    src_cpu_addr: u64,
    req_first_mip: u32,
    is_mip_rewrite: bool,
    owner_img: *const u8,
) -> Option<(ID3D12Resource, u32, u32, i32, ImageCookedHandle)> {
    create_for_image_with_owner_ex(spec, src_cpu_addr, req_first_mip, is_mip_rewrite, owner_img, None)
        .map(|(r, f, s, l, h, _)| (r, f, s, l, h))
}

pub fn create_for_image_with_owner_ex(
    spec: CookedTexSpec,
    src_cpu_addr: u64,
    req_first_mip: u32,
    is_mip_rewrite: bool,
    owner_img: *const u8,
    defer_submit_atom: Option<Arc<AtomicU64>>,
) -> Option<(ID3D12Resource, u32, u32, i32, ImageCookedHandle, bool)> {
    if src_cpu_addr == 0 {
        return None;
    }
    let _bb_tex = crate::blackbox::ScopedThreadOp::enter_fmt(
        crate::blackbox::OP_TEX_COOKED_UPLOAD,
        1,
        |sb| {
            use std::fmt::Write as _;
            let _ = write!(
                sb,
                "{}x{}x{} m={} f={} l={:#x}",
                spec.width, spec.height, spec.depth_or_array, spec.mips, spec.format, spec.layout
            );
        },
    );
    let g = device::gpu()?;
    ensure_sparse_prewarm_started();
    let t_stutter = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
    let mips = spec.mips.max(1) as u32;
    let req_first_mip = req_first_mip.min(mips.saturating_sub(1));
    let in_stream_pool = vmem::is_in_streaming_pool_bitmap(src_cpu_addr);
    let is_pc_d3d12_rpf = spec.layout == LAYOUT_PC_D3D12_FOOTPRINT;
    let is_pc_v2_linear = spec.layout == LAYOUT_PC_V2_LINEAR;
    let is_pc_v2_sparse = spec.layout == LAYOUT_PC_V2_SPARSE;
    let is_pc_v2 = is_pc_v2_linear || is_pc_v2_sparse;
    let pc_d3d12_opt = if is_pc_d3d12_rpf {
        get_cached_pc_d3d12_footprints(&spec)
    } else {
        None
    };
    let pc_v2_linear_opt = if is_pc_v2_linear {
        let pdesc = crate::pc_v2_tex::pc_tex_desc_from_cooked(&spec)?;
        crate::pc_v2_tex::cached_pc_v2_linear(&pdesc).ok()
    } else {
        None
    };
    let pc_v2_sparse_opt = if is_pc_v2_sparse {
        let pdesc = crate::pc_v2_tex::pc_tex_desc_from_cooked(&spec)?;
        crate::pc_v2_tex::cached_pc_v2_sparse(&pdesc).ok()
    } else {
        None
    };
    if is_pc_v2_linear && pc_v2_linear_opt.is_none() {
        return None;
    }
    if is_pc_v2_sparse && pc_v2_sparse_opt.is_none() {
        return None;
    }
    let (dim_enum, layout_arc_opt, bpe) = if pc_d3d12_opt.is_some() || is_pc_v2 {
        let dim = match spec.dimension {
            2 => Dimension::Tex1d,
            3 => Dimension::Tex2d,
            4 => Dimension::Tex3d,
            _ => return None,
        };
        (dim, None, 0usize)
    } else {
        let arc = build_layout_desc(&spec)?;
        let (dim, b) = (arc.0, arc.2);
        (dim, Some(arc), b)
    };
    let tex_layout_opt: Option<&Texture> = layout_arc_opt.as_ref().map(|a| &a.1);

    let d3d_dim = match spec.dimension {
        2 => D3D12_RESOURCE_DIMENSION_TEXTURE1D,
        3 => D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        4 => D3D12_RESOURCE_DIMENSION_TEXTURE3D,
        _ => return None,
    };
    let pc_fmt = DXGI_FORMAT(spec.format as i32);
    let allow_uav_3d = spec.dimension == 4
        && matches!(
            pc_fmt.0 as u32,
            2 | 3 | 4 | 9 | 10 | 11 | 12 | 13 | 14 | 24 | 26 | 27 | 28 | 30 | 31 | 32 | 34 | 35
                | 36 | 37 | 38 | 41 | 42 | 43 | 48 | 49 | 50 | 51 | 52 | 53 | 54 | 56 | 57 | 58
                | 59 | 60 | 61 | 62 | 63 | 64 | 65
        );

    let src_expected_bytes = if let Some(ref sp) = pc_v2_sparse_opt {
        sp.total_bytes
    } else if let Some(ref lin) = pc_v2_linear_opt {
        crate::pc_v2_layout::align_pc_v2_4kb_span(lin.total_bytes)
    } else {
        pc_d3d12_opt
            .as_deref()
            .map_or_else(|| tex_layout_opt.as_ref().unwrap().size as usize, |(_, tot)| *tot)
    };
    let region_avail = pool1_or_full_len(src_cpu_addr, src_expected_bytes.max(65536));
    let readable_src = region_avail >= 16;

    let slices = if dim_enum == Dimension::Tex3d {
        1u32
    } else {
        spec.depth_or_array.max(1) as u32
    };
    let full_rpf_ready = (is_pc_d3d12_rpf || is_pc_v2_linear) && region_avail >= src_expected_bytes;
    let want_sparse = !is_pc_d3d12_rpf
        && !is_pc_v2_linear
        && spec.dimension == 3
        && slices == 1
        && !allow_uav_3d
        && spec.layout != 1
        && spec.layout != 0x100
        && mips > 1
        && (is_pc_v2_sparse || src_expected_bytes >= 2 * 1024 * 1024);

    if want_sparse {
        let deep = crate::stutter::diag_deep_enabled();
        let t_sp_res = deep.then(std::time::Instant::now);
        let total_subs = (mips * slices) as usize;
        let shape_key = SparseShapeKey {
            width: spec.width.max(1),
            height: spec.height.max(1),
            mips: spec.mips.max(1),
            format: spec.format,
        };
        if let Some(dst_res) = pop_or_create_sparse_2d(g, shape_key) {
            let tiling = get_or_query_sparse_tiling(g, shape_key, &dst_res);
            let live_compat_ok = if let Some(ref disk) = pc_v2_sparse_opt {
                let live = tiling.to_live_gpu_tiling();
                match crate::pc_v2_layout::validate_live_gpu_compat(disk, &live) {
                    Ok(_) => true,
                    Err(e) => {
                        safety::log_line(&format!(
                            "ERROR: PC v2 sparse live GPU tiling compat rejected {}x{} m={mips} fmt={}: {e}",
                            spec.width, spec.height, spec.format
                        ));
                        false
                    }
                }
            } else {
                true
            };
            if tiling.num_tiles_total > 0 && live_compat_ok {
                let sp_state = Arc::new(Mutex::new(SparseTexState {
                    num_tiles_total: tiling.num_tiles_total,
                    num_std_mips: tiling.num_std_mips,
                    num_packed_mips: tiling.num_packed_mips,
                    packed_tiles: tiling.packed_tiles,
                    mips,
                    slices,
                    sub_tile_counts: tiling.sub_tile_counts.clone(),
                    std_mapped: vec![false; total_subs],
                    std_owned: vec![None; total_subs],
                    packed_mapped: vec![false; slices as usize],
                    owned_tiles: Vec::new(),
                    sub_uploaded: vec![false; total_subs],
                    sub_map_gen: vec![0; total_subs],
                    sub_ready_fv: vec![0; total_subs],
                    last_src_addr: src_cpu_addr,
                }));
                let sp_res_us = t_sp_res.map_or(0, |t| t.elapsed().as_micros() as u64);
                let (init_fv, sp_alloc_us, sp_map_us, sp_stg_us) =
                    if readable_src && (is_mip_rewrite || req_first_mip > 0) {
                        if let Some(ref disk) = pc_v2_sparse_opt {
                            upload_sparse_pc_v2_cooked_texture_timed(
                                g,
                                &spec,
                                src_cpu_addr,
                                &dst_res,
                                &sp_state,
                                disk,
                                req_first_mip,
                                None,
                            )
                        } else {
                            upload_sparse_cooked_texture_timed(
                                g,
                                &spec,
                                src_cpu_addr,
                                &dst_res,
                                &sp_state,
                                tex_layout_opt.as_ref().unwrap(),
                                bpe,
                                req_first_mip,
                                None,
                            )
                        }
                    } else {
                        (None, 0, 0, 0)
                    };
                if deep {
                    crate::stutter::deep_note_sparse_tex(sp_res_us, sp_alloc_us, sp_map_us, sp_stg_us);
                }
                let did_upload = init_fv.is_some();
                if tex_audit_enabled() {
                    note_tex_audit_event(
                        "ttpf_pc_linear_sparse_init",
                        &spec,
                        src_cpu_addr,
                        src_expected_bytes,
                        region_avail,
                        req_first_mip,
                        is_mip_rewrite,
                        in_stream_pool,
                        owner_img,
                    );
                }
                let mapped_now = sp_state.lock().mapped_bytes();
                let sidx = SPARSE_TEX_COUNT.fetch_add(1, Ordering::Relaxed);
                SPARSE_TEX_LIVE.fetch_add(1, Ordering::Relaxed);
                if sidx < 12 {
                    safety::log_line(&format!(
                        "NativeTex Sparse #{sidx}: {}x{} m={mips} fm={req_first_mip} fmt={} lay={:#x} mapped={:.2} MiB / virt={:.2} MiB",
                        spec.width,
                        spec.height,
                        spec.format,
                        spec.layout,
                        mapped_now as f64 / (1024.0 * 1024.0),
                        src_expected_bytes as f64 / (1024.0 * 1024.0),
                    ));
                }
                TOTAL_COOKED_TEX_UPLOADS.fetch_add(1, Ordering::Relaxed);
                if let Some(t0) = t_stutter {
                    crate::stutter::note_new_cooked_tex(t0.elapsed().as_micros() as u64);
                }
                if crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed) {
                    prof_note_tex_created(
                        dst_res.as_raw() as usize,
                        &spec,
                        src_cpu_addr,
                        mapped_now,
                        true,
                    );
                }
                return Some((
                    dst_res,
                    0,
                    D3D12_RESOURCE_STATE_COMMON.0 as u32,
                    0,
                    ImageCookedHandle {
                        upload_fv: init_fv.unwrap_or(0),
                        spec,
                        mip_shift: 0,
                        src_addr: src_cpu_addr,
                        src_populated: did_upload,
                        backing: ImageCookedBacking::Sparse { state: sp_state },
                    },
                    false,
                ));
            }
        }
    }

    let mip_shift = if !full_rpf_ready && req_first_mip > 0 && !allow_uav_3d {
        req_first_mip.min(mips.saturating_sub(1))
    } else {
        0
    };
    let sh_mips = mips.saturating_sub(mip_shift).max(1);
    let sh_width = (spec.width.max(1) >> mip_shift).max(1);
    let sh_height = (spec.height.max(1) >> mip_shift).max(1);
    let sh_depth_or_array = if d3d_dim == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        (spec.depth_or_array.max(1) >> mip_shift).max(1)
    } else {
        spec.depth_or_array.max(1)
    };
    let total_subs = (sh_mips * slices) as usize;
    let res_flags = if allow_uav_3d {
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
    } else {
        D3D12_RESOURCE_FLAG_NONE
    };
    let res_desc = D3D12_RESOURCE_DESC {
        Dimension: d3d_dim,
        Alignment: 0,
        Width: sh_width as u64,
        Height: sh_height,
        DepthOrArraySize: sh_depth_or_array,
        MipLevels: sh_mips as u16,
        Format: pc_fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: res_flags,
    };
    let res_desc1 = D3D12_RESOURCE_DESC1 {
        Dimension: res_desc.Dimension,
        Alignment: res_desc.Alignment,
        Width: res_desc.Width,
        Height: res_desc.Height,
        DepthOrArraySize: res_desc.DepthOrArraySize,
        MipLevels: res_desc.MipLevels,
        Format: res_desc.Format,
        SampleDesc: res_desc.SampleDesc,
        Layout: res_desc.Layout,
        Flags: res_desc.Flags,
        SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
    };
    let steady_state = D3D12_RESOURCE_STATE_COMMON;
    let steady_layout_i32 = 0i32;
    let init_layout = D3D12_BARRIER_LAYOUT_COMMON;
    let init_state = D3D12_RESOURCE_STATE_COMMON;

    let deep = crate::stutter::diag_deep_enabled() || crate::profile::diag_lowframe_enabled();
    let t_pl_res = deep.then(std::time::Instant::now);
    let cached_af = get_cached_tex_alloc_footprints(&g.device, &res_desc, total_subs);
    let alloc_info = cached_af.alloc_info;
    let mut upload_fv = 0;
    let mut async_submitted = false;
    let mut placed_info: Option<(usize, u32, u32, bool)> = None;
    let mut dst_res_opt: Option<ID3D12Resource> = None;

    if !allow_uav_3d && res_desc.Flags == D3D12_RESOURCE_FLAG_NONE {
        let want_small = cached_af.small_alloc_bytes > 0;
        let pool_key = PlacedResKey {
            dim: res_desc.Dimension.0,
            width: res_desc.Width,
            height: res_desc.Height,
            depth_or_array: res_desc.DepthOrArraySize,
            mips: res_desc.MipLevels,
            format: res_desc.Format.0,
            is_small_4k: want_small,
        };
        if let Some((res, hidx, sblk, cnt, is_small)) = try_pop_placed_res(pool_key) {
            dst_res_opt = Some(res);
            placed_info = Some((hidx, sblk, cnt, is_small));
        }
    }

    if dst_res_opt.is_none() && !allow_uav_3d && cached_af.small_alloc_bytes > 0 {
        let need_4k = (cached_af.small_alloc_bytes / 4096) as u32;
        if let Some((hidx, heap, sblk)) = alloc_small_tex_blocks(&g.device, need_4k) {
            let byte_off = (sblk as u64) * 4096;
            let mut small_desc = res_desc;
            small_desc.Alignment = 4096;
            let mut small_desc1 = res_desc1;
            small_desc1.Alignment = 4096;
            if g.caps.enhanced_barriers_supported {
                if let Some(dev10) = g.device10.as_ref() {
                    let _ = unsafe {
                        dev10.CreatePlacedResource2(
                            &heap,
                            byte_off,
                            &small_desc1,
                            init_layout,
                            None,
                            None,
                            &mut dst_res_opt,
                        )
                    };
                }
            }
            if dst_res_opt.is_none() {
                let _ = unsafe {
                    g.device.CreatePlacedResource(
                        &heap,
                        byte_off,
                        &small_desc,
                        init_state,
                        None,
                        &mut dst_res_opt,
                    )
                };
            }
            if dst_res_opt.is_some() {
                placed_info = Some((hidx, sblk, need_4k, true));
            } else {
                let dead = small_pool().lock().free_blocks(hidx, sblk, need_4k);
                drop(dead);
            }
        }
    }

    if dst_res_opt.is_none()
        && !allow_uav_3d
        && alloc_info.SizeInBytes > 0
        && alloc_info.SizeInBytes <= PLACED_MAX_ALLOC_BYTES
        && alloc_info.Alignment <= 65536
    {
        let need_blocks = ((alloc_info.SizeInBytes + 65535) / 65536) as u32;
        if let Some((hidx, heap, sblk)) = alloc_placed_tex_blocks(&g.device, need_blocks) {
            let byte_off = (sblk as u64) * 65536;
            if g.caps.enhanced_barriers_supported {
                if let Some(dev10) = g.device10.as_ref() {
                    let _ = unsafe {
                        dev10.CreatePlacedResource2(
                            &heap,
                            byte_off,
                            &res_desc1,
                            init_layout,
                            None,
                            None,
                            &mut dst_res_opt,
                        )
                    };
                }
            }
            if dst_res_opt.is_none() {
                let _ = unsafe {
                    g.device.CreatePlacedResource(
                        &heap,
                        byte_off,
                        &res_desc,
                        init_state,
                        None,
                        &mut dst_res_opt,
                    )
                };
            }
            if dst_res_opt.is_some() {
                placed_info = Some((hidx, sblk, need_blocks, false));
            } else {
                let dead = placed_pool().lock().free_blocks(hidx, sblk, need_blocks);
                drop(dead);
            }
        }
    }

    if dst_res_opt.is_none() {
        let t_cm = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
        let heap_props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        if g.caps.enhanced_barriers_supported {
            if let Some(dev10) = g.device10.as_ref() {
                let _ = unsafe {
                    dev10.CreateCommittedResource3(
                        &heap_props,
                        D3D12_HEAP_FLAG_NONE,
                        &res_desc1,
                        init_layout,
                        None,
                        None,
                        None,
                        &mut dst_res_opt,
                    )
                };
            }
        }
        if dst_res_opt.is_none() {
            unsafe {
                g.device
                    .CreateCommittedResource(
                        &heap_props,
                        D3D12_HEAP_FLAG_NONE,
                        &res_desc,
                        init_state,
                        None,
                        &mut dst_res_opt,
                    )
                    .ok()?;
            }
        }
        if let Some(t0) = t_cm {
            let us = t0.elapsed().as_micros() as u64;
            crate::stutter::note_heap_new(us);
            crate::profile::lowframe_note_slow("tex_committed_create", us, alloc_info.SizeInBytes);
        }
        if crate::diag_ar::prio_enabled() {
            if let Some(r) = dst_res_opt.as_ref() {
                crate::diag_ar::maybe_prio(&g.device, r, &heap_props, res_desc.Flags);
            }
        }
        if crate::vram_ledger::enabled() {
            if let Some(r) = dst_res_opt.as_ref() {
                crate::vram_ledger::track_resource(&g.device, r, crate::vram_ledger::Cat::TexCommitted);
            }
        }
    }
    let dst_res = dst_res_opt?;
    let pl_res_us = t_pl_res.map_or(0, |t| t.elapsed().as_micros() as u64);
    let mut pl_stg_us = 0u64;
    let mut pl_sub_us = 0u64;

    // For `SW_4KB_S` (`0x105`) multi-slice `.ttpf` textures (`bit59 == 1`, all 567 `arr=6` cubemaps),
    // `0x051fb993..0x051fba7e` + `0x043c4b81` streams each LOD `mip_shift` as a self-contained
    // shifted `SW_4KB_S` cubemap (`sh_width x sh_height, sh_mips, slices`) contiguously at
    // `src_cpu_addr + 0` (NOT sparse slices strided by the full unshifted `slice_size`).
    let shifted_4kb_array_layout = if !is_pc_d3d12_rpf
        && spec.layout == 0x105
        && slices > 1
        && mip_shift > 0
    {
        let sh_spec = CookedTexSpec {
            width: sh_width,
            height: sh_height,
            orig_width: (spec.orig_width.max(1) >> mip_shift).max(1),
            orig_height: if spec.dimension == 2 {
                1
            } else {
                (spec.orig_height.max(1) >> mip_shift).max(1)
            },
            mips: sh_mips as u16,
            ..spec
        };
        build_layout_desc(&sh_spec)
    } else {
        None
    };

    let res_src_bytes = if let Some(ref sh_arc) = shifted_4kb_array_layout {
        sh_arc.1.size
    } else if let Some(ref sp) = pc_v2_sparse_opt {
        if mip_shift == 0 {
            sp.total_bytes as u64
        } else {
            let s0 = crate::pc_v2_tex::pc_v2_sparse_resident_slice0_bytes(sp, mip_shift) as u64;
            (slices as u64 - 1)
                .saturating_mul(sp.slice_bytes as u64)
                .saturating_add(s0)
        }
    } else if is_pc_d3d12_rpf || is_pc_v2_linear || mip_shift == 0 {
        src_expected_bytes as u64
    } else {
        let plane0 = &tex_layout_opt.as_ref().unwrap().planes[0].layout;
        if slices <= 1 {
            resident_slice0_bytes(plane0, mip_shift)
        } else {
            (slices as u64 - 1)
                .saturating_mul(plane0.slice_size)
                .saturating_add(resident_slice0_bytes(plane0, mip_shift))
        }
    };

    let total_upload_bytes = cached_af.total_upload_bytes;
    if readable_src {
        let footprints = &cached_af.footprints;
        let num_rows = &cached_af.num_rows;
        let row_sizes = &cached_af.row_sizes;
        if total_upload_bytes == 0 || total_upload_bytes == u64::MAX {
            if let Some((hidx, sblk, cnt, is_small)) = placed_info {
                drop(dst_res);
                let dead = if is_small {
                    small_pool().lock().free_blocks(hidx, sblk, cnt)
                } else {
                    placed_pool().lock().free_blocks(hidx, sblk, cnt)
                };
                drop(dead);
            }
            return None;
        }
        let t_new = std::time::Instant::now();
        let alloc_upload_bytes = (total_upload_bytes + 511) & !511;
        let max_need = (res_src_bytes as usize).max(total_upload_bytes as usize);

        let stage_into = |staging_cpu: *mut u8| {
            let _vmem_r = vmem::read_guard();
            let ra = if !in_stream_pool {
                max_need
            } else {
                pool1_or_full_len(src_cpu_addr, max_need)
            };
            if let Some(ref lin) = pc_v2_linear_opt {
                let targets: Vec<crate::pc_v2_tex::PlacedStagingTarget> = footprints
                    .iter()
                    .enumerate()
                    .map(|(i, fp)| crate::pc_v2_tex::PlacedStagingTarget {
                        sub: i as u32,
                        dst_offset: fp.Offset,
                        row_pitch: fp.Footprint.RowPitch,
                        num_rows: num_rows[i],
                        row_size_bytes: row_sizes[i],
                    })
                    .collect();
                if let Err(e) = unsafe {
                    crate::pc_v2_tex::stage_pc_v2_linear_direct(
                        lin,
                        src_cpu_addr as *const u8,
                        ra.min(res_src_bytes as usize),
                        &targets,
                        total_upload_bytes,
                        mip_shift,
                        sh_mips,
                        staging_cpu,
                    )
                } {
                    safety::log_line(&format!(
                        "ERROR: PC v2 linear direct staging rejected {}x{} m={mips} sh={mip_shift}: {e}",
                        spec.width, spec.height
                    ));
                }
            } else if let Some(ref disk) = pc_v2_sparse_opt {
                let mut items = Vec::with_capacity((slices * sh_mips) as usize);
                for s in 0..slices {
                    for local_mip in 0..sh_mips {
                        let orig_mip = mip_shift + local_mip;
                        let sub = (s * sh_mips + local_mip) as usize;
                        let fp = &footprints[sub];
                        let sfp = disk.linear.slice0_sub(orig_mip);
                        let src_off = (s as usize) * disk.slice_bytes
                            + disk.mip_off_in_slice[orig_mip as usize];
                        let mip_avail = if in_stream_pool {
                            pool1_or_full_len(
                                src_cpu_addr.saturating_add(src_off as u64),
                                sfp.sub_exact_bytes as usize,
                            )
                        } else {
                            ra.saturating_sub(src_off).min(sfp.sub_exact_bytes as usize)
                        };
                        items.push(crate::pc_v2_tex::SparsePcV2CopyItem {
                            slice: s,
                            mip: orig_mip,
                            target: crate::pc_v2_tex::PlacedStagingTarget {
                                sub: sub as u32,
                                dst_offset: fp.Offset,
                                row_pitch: fp.Footprint.RowPitch,
                                num_rows: num_rows[sub],
                                row_size_bytes: row_sizes[sub],
                            },
                            mip_avail,
                        });
                    }
                }
                if let Err(e) = unsafe {
                    crate::pc_v2_tex::stage_pc_v2_sparse_slice_major_direct(
                        disk,
                        src_cpu_addr as *const u8,
                        &items,
                        staging_cpu,
                    )
                } {
                    safety::log_line(&format!(
                        "ERROR: PC v2 sparse placed/committed direct staging rejected {}x{}x{} m={mips}: {e}",
                        spec.width, spec.height, slices
                    ));
                }
            } else if let Some((pc_fps, _)) = pc_d3d12_opt.as_deref() {
                stage_pc_d3d12_cooked(
                    src_cpu_addr,
                    pc_fps,
                    footprints,
                    num_rows,
                    mip_shift,
                    mips,
                    sh_mips,
                    slices,
                    total_upload_bytes,
                    ra.min(res_src_bytes as usize),
                    staging_cpu,
                );
                DIRECT_PC_RPF_UPLOADS.fetch_add(1, Ordering::Relaxed);
            } else if let Some(ref sh_arc) = shifted_4kb_array_layout {
                stage_pc_linear_subresources(
                    &spec,
                    src_cpu_addr,
                    &sh_arc.1,
                    sh_arc.2,
                    footprints,
                    num_rows,
                    row_sizes,
                    0,
                    sh_mips,
                    sh_mips,
                    slices,
                    total_upload_bytes,
                    ra.min(res_src_bytes as usize),
                    staging_cpu,
                );
            } else {
                stage_pc_linear_subresources(
                    &spec,
                    src_cpu_addr,
                    tex_layout_opt.as_ref().unwrap(),
                    bpe,
                    footprints,
                    num_rows,
                    row_sizes,
                    mip_shift,
                    mips,
                    sh_mips,
                    slices,
                    total_upload_bytes,
                    ra.min(res_src_bytes as usize),
                    staging_cpu,
                );
            }
        };

        let ring_mtx = async_tex_staging_ring(g)?;
        let pipe_mtx = async_tex_pipe(g)?;
        let t_sub0 = deep.then(std::time::Instant::now);
        let reserved = reserve_async_staging(g, ring_mtx, pipe_mtx, alloc_upload_bytes);
        if let Some(t) = t_sub0 {
            pl_sub_us += t.elapsed().as_micros() as u64;
        }
        if let Some((q, staging_res, staging_cpu, staging_base_off)) = reserved {
            let t_stg = deep.then(std::time::Instant::now);
            stage_into(staging_cpu);
            if let Some(t) = t_stg {
                pl_stg_us += t.elapsed().as_micros() as u64;
            }
            let t_sub1 = deep.then(std::time::Instant::now);
            if let Some(ready_atom) = defer_submit_atom {
                dispatch_async_tex_submit(AsyncTexSubmitJob::PlacedRewriteCopy {
                    dst_res: dst_res.clone(),
                    staging_res,
                    staging_base_off,
                    cached_af: Arc::clone(&cached_af),
                    keep_src: None,
                    staged_q: Some(q),
                    ready_atom,
                });
                async_submitted = true;
            } else {
                upload_fv = pipe_mtx.lock().submit_cooked_copy(
                    g,
                    &dst_res,
                    &staging_res,
                    staging_base_off,
                    footprints,
                    None,
                );
                ring_mtx.lock().finish_staging_quarter(q, upload_fv);
            }
            if let Some(t) = t_sub1 {
                pl_sub_us += t.elapsed().as_micros() as u64;
            }
        } else {
            let t_sub1 = deep.then(std::time::Instant::now);
            let tmp = acquire_upload_buf(&g.device, alloc_upload_bytes)?;
            note_mapped_fb_upload(alloc_upload_bytes);
            let mut mp: *mut c_void = std::ptr::null_mut();
            if let Err(e) = unsafe { tmp.Map(0, None, Some(&mut mp)) } {
                recycle_upload_bufs(vec![tmp]);
                if !safety::is_submission_frozen() {
                    if let Err(rem) = unsafe { g.device.GetDeviceRemovedReason() } {
                        safety::trip_device_removed(rem.code().0, "tex_cooked::upload_cooked_map");
                    } else {
                        safety::log_line(&format!(
                            "WARN: cooked upload Map failed bytes={alloc_upload_bytes} src={src_cpu_addr:#x}: {e}"
                        ));
                    }
                }
                return None;
            }
            if mp.is_null() {
                recycle_upload_bufs(vec![tmp]);
                return None;
            }
            if let Some(t) = t_sub1 {
                pl_sub_us += t.elapsed().as_micros() as u64;
            }
            let t_stg = deep.then(std::time::Instant::now);
            stage_into(mp.cast());
            if let Some(t) = t_stg {
                pl_stg_us += t.elapsed().as_micros() as u64;
            }
            let t_sub2 = deep.then(std::time::Instant::now);
            unsafe { tmp.Unmap(0, None) };
            if let Some(ready_atom) = defer_submit_atom {
                let staging_res = tmp.clone();
                dispatch_async_tex_submit(AsyncTexSubmitJob::PlacedRewriteCopy {
                    dst_res: dst_res.clone(),
                    staging_res,
                    staging_base_off: 0,
                    cached_af: Arc::clone(&cached_af),
                    keep_src: Some(tmp),
                    staged_q: None,
                    ready_atom,
                });
                async_submitted = true;
            } else {
                upload_fv = pipe_mtx.lock().submit_cooked_copy(
                    g, &dst_res, &tmp, 0, footprints, Some(tmp.clone()),
                );
            }
            if let Some(t) = t_sub2 {
                pl_sub_us += t.elapsed().as_micros() as u64;
            }
        }
        if deep {
            crate::stutter::deep_note_placed_tex(pl_res_us, pl_stg_us, pl_sub_us, total_upload_bytes);
            if crate::profile::diag_lowframe_enabled() {
                crate::profile::lowframe_note_tex(
                    spec.dimension,
                    sh_width,
                    sh_height,
                    sh_mips as u16,
                    spec.format,
                    spec.layout,
                    placed_info.is_some(),
                    placed_info.is_some_and(|p| p.3),
                    total_upload_bytes,
                    pl_res_us,
                    pl_stg_us,
                    pl_sub_us,
                    is_mip_rewrite,
                );
            }
        }
        // Note: RPF9 `grcTexture` Pool1 pages MUST stay committed because RAGE lazily reads
        // select RPF9 textures (including BC1 maps like `0xefc05bbf` at `0x1f2960 -> 0x53b09f4`
        // and `0x2913410`) on CPU via `sga_get_cpu_addr` (`0x4fd2940`). R6 page release is
        // applied exclusively to sparse `.ttpf` standard mips (`mip < num_std_mips`), which
        // `pgStreamer` already unmaps/remaps dynamically for GPU-only streaming (`0x043c49f0`).

        if tex_audit_enabled() {
            let path_kind = if is_pc_d3d12_rpf {
                "rpf_pc_cooked_direct"
            } else if spec.layout == 1 || spec.layout == 0x100 {
                "engine_linear_direct"
            } else {
                "ttpf_pc_linear_placed"
            };
            note_tex_audit_event(
                path_kind,
                &spec,
                src_cpu_addr,
                src_expected_bytes,
                region_avail,
                req_first_mip,
                is_mip_rewrite,
                in_stream_pool,
                owner_img,
            );
        }

        static TEX_DIAG: AtomicU64 = AtomicU64::new(0);
        if TEX_DIAG.fetch_add(1, Ordering::Relaxed) < 6 {
            safety::log_line(&format!(
                "NativeTex direct PC-linear upload: dim={} {}x{} d={} m={} sh={mip_shift} fmt={} lay={:#x} pc_rpf={is_pc_d3d12_rpf} placed={}",
                spec.dimension,
                spec.width,
                spec.height,
                spec.depth_or_array,
                spec.mips,
                spec.format,
                spec.layout,
                placed_info.is_some()
            ));
        }
        PERF_NEW_US.fetch_add(t_new.elapsed().as_micros() as u64, Ordering::Relaxed);
        PERF_NEW_CALLS.fetch_add(1, Ordering::Relaxed);
    }

    let vram_bytes = placed_info.map_or(total_upload_bytes, |(_, _, cnt, is_small)| {
        (cnt as u64) * if is_small { 4096 } else { 65536 }
    });
    TOTAL_COOKED_TEX_UPLOADS.fetch_add(1, Ordering::Relaxed);
    COOKED_TEX_VRAM.fetch_add(vram_bytes, Ordering::Relaxed);
    let backing = if let Some((heap_idx, start_block, block_count, is_small_4k)) = placed_info {
        if is_small_4k {
            SMALL_TEX_VRAM_LIVE.fetch_add(vram_bytes, Ordering::Relaxed);
        } else {
            PLACED_TEX_VRAM_LIVE.fetch_add(vram_bytes, Ordering::Relaxed);
        }
        ImageCookedBacking::Placed {
            heap_idx,
            start_block,
            block_count,
            vram_bytes,
            is_small_4k,
        }
    } else {
        COMMITTED_TEX_VRAM_LIVE.fetch_add(vram_bytes, Ordering::Relaxed);
        ImageCookedBacking::Committed { vram_bytes }
    };
    let native_flags = if allow_uav_3d { 4u32 } else { 0u32 };
    if let Some(t0) = t_stutter {
        crate::stutter::note_new_cooked_tex(t0.elapsed().as_micros() as u64);
    }
    if crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed) {
        prof_note_tex_created(dst_res.as_raw() as usize, &spec, src_cpu_addr, vram_bytes, false);
    }
    Some((
        dst_res,
        native_flags,
        steady_state.0 as u32,
        steady_layout_i32,
        ImageCookedHandle {
            upload_fv,
            spec,
            mip_shift,
            src_addr: src_cpu_addr,
            src_populated: readable_src,
            backing,
        },
        async_submitted,
    ))
}

// =============================================================================
// Dedicated FIFO Async Texture Rewrite Submit Worker (`gta6-tex-async-submit`)
// =============================================================================
// Offloads D3D12 `UpdateTileMappings` (`NtGdiDdDDIUpdateGpuVirtualAddress`) and
// `AsyncTexPipe` `CopyTextureRegion` + `ExecuteCommandLists` submission off `RT`
// for mip-streaming rewrites where the old bindless SRV remains live until
// `publish_mip_changes` observes the exact flushed GPU fence value.

pub enum SparseUpdateReady {
    Ready(u64),
    Pending(Arc<AtomicU64>),
}

/// `(sub_coord, num_tiles, expected_map_gen, is_packed, slice_idx, heap, tiles)`
type SparseMappingReq = (u32, u32, u64, bool, u32, ID3D12Heap, Vec<u32>);

enum AsyncTexSubmitJob {
    SparseRewrite {
        dst_res: ID3D12Resource,
        sparse_state: Arc<Mutex<SparseTexState>>,
        new_mappings: Vec<SparseMappingReq>,
        packed_fps: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)>,
        staged: Option<(ID3D12Resource, u64, Option<ID3D12Resource>)>,
        staged_q: Option<usize>,
        slices: u32,
        mips: u32,
        min_mip: u32,
        ready_atom: Arc<AtomicU64>,
    },
    PlacedRewriteCopy {
        dst_res: ID3D12Resource,
        staging_res: ID3D12Resource,
        staging_base_off: u64,
        cached_af: Arc<CachedTexAllocFootprints>,
        keep_src: Option<ID3D12Resource>,
        staged_q: Option<usize>,
        ready_atom: Arc<AtomicU64>,
    },
}
unsafe impl Send for AsyncTexSubmitJob {}

struct PendingSubmitAtom {
    ready_atom: Arc<AtomicU64>,
    sparse_fvs: Option<(Arc<Mutex<SparseTexState>>, Vec<u32>)>,
}

static ASYNC_TEX_SUBMIT_TX: OnceLock<std::sync::mpsc::Sender<AsyncTexSubmitJob>> = OnceLock::new();

#[inline]
fn release_worker_tex_res(res: ID3D12Resource) {
    let (raw, left) = release_d3d_res_raw_count(res);
    if left == 0 && raw != 0 {
        on_com_resource_destroyed(raw);
    }
}

fn resolve_pending_submit_atoms(pending: &mut Vec<PendingSubmitAtom>, fv: u64) {
    for pa in pending.drain(..) {
        if fv != 0
            && let Some((sp_mtx, subs)) = pa.sparse_fvs
        {
            let mut sp = sp_mtx.lock();
            for sub in subs {
                if let Some(slot) = sp.sub_ready_fv.get_mut(sub as usize) {
                    *slot = (*slot).max(fv);
                }
            }
        }
        pa.ready_atom.store(fv, Ordering::Release);
    }
}

fn flush_async_submit_pending(
    g: &NativeGpu,
    pipe_mtx: &Mutex<AsyncTexPipe>,
    pending_atoms: &mut Vec<PendingSubmitAtom>,
) {
    if pending_atoms.is_empty() {
        return;
    }
    let fv = {
        let mut ap = pipe_mtx.lock();
        if ap.open_slot.is_some() {
            ap.flush_open_batch(g)
        } else {
            ap.fence_val
        }
    };
    resolve_pending_submit_atoms(pending_atoms, fv);
}

fn abort_async_tex_submit_job(job: AsyncTexSubmitJob) {
    match job {
        AsyncTexSubmitJob::SparseRewrite {
            dst_res,
            staged,
            staged_q,
            ready_atom,
            ..
        } => {
            if let Some(q) = staged_q {
                finish_async_staging_quarter(q, 0);
            }
            if let Some((_, _, Some(tmp))) = staged {
                recycle_upload_bufs(vec![tmp]);
            }
            release_worker_tex_res(dst_res);
            ready_atom.store(0, Ordering::Release);
        }
        AsyncTexSubmitJob::PlacedRewriteCopy {
            dst_res,
            keep_src,
            staged_q,
            ready_atom,
            ..
        } => {
            if let Some(q) = staged_q {
                finish_async_staging_quarter(q, 0);
            }
            if let Some(tmp) = keep_src {
                recycle_upload_bufs(vec![tmp]);
            }
            release_worker_tex_res(dst_res);
            ready_atom.store(0, Ordering::Release);
        }
    }
}

fn process_async_tex_submit_job(
    job: AsyncTexSubmitJob,
    pending_atoms: &mut Vec<PendingSubmitAtom>,
    last_staged_q: &mut Option<usize>,
) {
    if safety::is_submission_frozen() {
        if let (Some(g), Some(Some(pipe_mtx))) = (device::try_gpu(), ASYNC_TEX_PIPE.get()) {
            flush_async_submit_pending(g, pipe_mtx, pending_atoms);
            *last_staged_q = None;
        } else {
            resolve_pending_submit_atoms(pending_atoms, 0);
            *last_staged_q = None;
        }
        abort_async_tex_submit_job(job);
        return;
    }
    let Some(g) = device::gpu() else {
        abort_async_tex_submit_job(job);
        return;
    };
    let Some(pipe_mtx) = async_tex_pipe(g) else {
        abort_async_tex_submit_job(job);
        return;
    };

    match job {
        AsyncTexSubmitJob::PlacedRewriteCopy {
            dst_res,
            staging_res,
            staging_base_off,
            cached_af,
            keep_src,
            staged_q,
            ready_atom,
        } => {
            // Flush prior quarter immediately on quarter transitions so SDMA drains completed
            // quarters in parallel during high-rate streaming bursts. Fallback `keep_src` buffers
            // ride the batch via `slot.recycle_uploads` (zero per-texture `ExecuteCommandLists`).
            let crossed_q = match (*last_staged_q, staged_q) {
                (Some(prev_q), Some(cur_q)) => prev_q != cur_q,
                _ => false,
            };
            let mut flushed_fv: Option<u64> = None;
            let finish_q_fv: Option<u64>;
            {
                let mut ap = pipe_mtx.lock();
                if (crossed_q && ap.open_slot.is_some()) || ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
                    let prev_fv = ap.flush_open_batch(g);
                    drop(ap);
                    resolve_pending_submit_atoms(pending_atoms, prev_fv);
                    *last_staged_q = None;
                    ap = pipe_mtx.lock();
                }
                if let Some(idx) = ap.ensure_open_slot(g) {
                    unsafe {
                        let slot = &mut ap.slots[idx];
                        let dst_raw_handle = std::ptr::read(&dst_res);
                        let src_raw_handle = std::ptr::read(&staging_res);
                        let mut dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::ManuallyDrop::new(Some(dst_raw_handle)),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                        };
                        let mut src_loc = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::ManuallyDrop::new(Some(src_raw_handle)),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(),
                            },
                        };
                        for (sub, fp) in cached_af.footprints.iter().enumerate() {
                            let mut placed = *fp;
                            placed.Offset += staging_base_off;
                            dst_loc.Anonymous.SubresourceIndex = sub as u32;
                            src_loc.Anonymous.PlacedFootprint = placed;
                            slot.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
                        }
                        slot.keep_alive.push(dst_res.clone());
                        if let Some(src_keep) = keep_src {
                            slot.recycle_uploads.push(src_keep);
                        }
                    }
                    ap.open_ops += 1;
                    let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
                    ap.open_max_seq = ap.open_max_seq.max(seq);
                    ASYNC_TEX_OPS.fetch_add(1, Ordering::Relaxed);
                    let target_fv = ap.fence_val + 1;
                    pending_atoms.push(PendingSubmitAtom {
                        ready_atom,
                        sparse_fvs: None,
                    });
                    if ap.open_ops >= 64 {
                        let fv = ap.flush_open_batch(g);
                        flushed_fv = Some(fv);
                        finish_q_fv = Some(fv);
                        *last_staged_q = None;
                    } else {
                        finish_q_fv = Some(target_fv);
                        if staged_q.is_some() {
                            *last_staged_q = staged_q;
                        }
                    }
                } else {
                    if let Some(src_keep) = keep_src {
                        recycle_upload_bufs(vec![src_keep]);
                    }
                    finish_q_fv = Some(0);
                    ready_atom.store(0, Ordering::Release);
                }
            }
            if let (Some(q), Some(qfv)) = (staged_q, finish_q_fv) {
                finish_async_staging_quarter(q, qfv);
            }
            if let Some(fv) = flushed_fv {
                resolve_pending_submit_atoms(pending_atoms, fv);
            }
            release_worker_tex_res(dst_res);
        }
        AsyncTexSubmitJob::SparseRewrite {
            dst_res,
            sparse_state,
            new_mappings,
            packed_fps,
            staged,
            staged_q,
            slices,
            mips,
            min_mip,
            ready_atom,
        } => {
            // Lock order `sp_mtx -> tex_copy_queue_lock` matches `process_ready_unmaps` strictly,
            // guaranteeing `UpdateTileMappings(map)` can never race with `UpdateTileMappings(NULL)`.
            let valid_mappings_cnt: usize;
            let mut valid_fps: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> =
                Vec::with_capacity(packed_fps.len());
            {
                let sp = sparse_state.lock();
                let mut valid_mappings: Vec<&SparseMappingReq> = Vec::with_capacity(new_mappings.len());
                for m in &new_mappings {
                    let (sub_coord, _, exp_gen, is_packed, slice_idx, _, _) = *m;
                    let still_valid = if is_packed {
                        sp.packed_mapped.get(slice_idx as usize).copied().unwrap_or(false)
                    } else {
                        let sub = sub_coord as usize;
                        sp.std_mapped.get(sub).copied().unwrap_or(false)
                            && sp.sub_map_gen.get(sub).copied().unwrap_or(0) == exp_gen
                    };
                    if still_valid {
                        valid_mappings.push(m);
                    }
                }
                valid_mappings_cnt = valid_mappings.len();
                if !valid_mappings.is_empty() && !safety::is_submission_frozen() {
                    let mut heap_groups: Vec<(usize, &ID3D12Heap, Vec<usize>)> = Vec::new();
                    for (mi, m) in valid_mappings.iter().enumerate() {
                        let raw = m.5.as_raw() as usize;
                        if let Some(grp) = heap_groups.iter_mut().find(|g| g.0 == raw) {
                            grp.2.push(mi);
                        } else {
                            heap_groups.push((raw, &m.5, vec![mi]));
                        }
                    }
                    let _uq = g.tex_copy_queue_lock.lock();
                    for (_, heap, indices) in heap_groups {
                        let mut coords: Vec<D3D12_TILED_RESOURCE_COORDINATE> =
                            Vec::with_capacity(indices.len());
                        let mut regs: Vec<D3D12_TILE_REGION_SIZE> = Vec::with_capacity(indices.len());
                        let mut starts: Vec<u32> = Vec::new();
                        let mut counts: Vec<u32> = Vec::new();
                        for mi in indices {
                            let (sub_coord, num_tiles, _, _, _, _, ref tiles) = *valid_mappings[mi];
                            coords.push(D3D12_TILED_RESOURCE_COORDINATE {
                                X: 0,
                                Y: 0,
                                Z: 0,
                                Subresource: sub_coord,
                            });
                            regs.push(D3D12_TILE_REGION_SIZE {
                                NumTiles: num_tiles,
                                UseBox: false.into(),
                                Width: 0,
                                Height: 0,
                                Depth: 0,
                            });
                            let base_run = starts.len();
                            for &t in tiles {
                                if starts.len() > base_run {
                                    if let (Some(&ls), Some(lc)) = (starts.last(), counts.last_mut()) {
                                        if ls + *lc == t {
                                            *lc += 1;
                                            continue;
                                        }
                                    }
                                }
                                starts.push(t);
                                counts.push(1);
                            }
                        }
                        let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; starts.len()];
                        unsafe {
                            g.tex_copy_queue.UpdateTileMappings(
                                &dst_res,
                                coords.len() as u32,
                                Some(coords.as_ptr()),
                                Some(regs.as_ptr()),
                                heap,
                                starts.len() as u32,
                                Some(flags.as_ptr()),
                                Some(starts.as_ptr()),
                                Some(counts.as_ptr()),
                                D3D12_TILE_MAPPING_FLAG_NONE,
                            );
                        }
                        let tot_tiles: u32 = counts.iter().copied().sum();
                        crate::diag_hang::record_tile_op(
                            false,
                            dst_res.as_raw() as usize,
                            heap.as_raw() as usize,
                            coords.first().map_or(0, |c| c.Subresource),
                            tot_tiles,
                            coords.len() as u32,
                        );
                    }
                    crate::sync_ring::record(
                        g.tex_copy_queue_slot as usize,
                        crate::sync_ring::OP_TILE_MAP,
                        crate::sync_ring::TAG_TILE_MAP,
                        std::ptr::null_mut(),
                        valid_mappings_cnt as u64,
                        0,
                    );
                }
                for &(sub, fp) in &packed_fps {
                    if mips > 0 && sp.is_sub_mapped(sub / mips, sub % mips) {
                        valid_fps.push((sub, fp));
                    }
                }
            }

            if let Some((staging_res, staging_base_off, keep_src)) = staged {
                if valid_fps.is_empty() || safety::is_submission_frozen() {
                    if let Some(q) = staged_q {
                        finish_async_staging_quarter(q, 0);
                    }
                    if let Some(tmp) = keep_src {
                        recycle_upload_bufs(vec![tmp]);
                    }
                    release_worker_tex_res(dst_res);
                    ready_atom.store(0, Ordering::Release);
                    return;
                }
                let crossed_q = match (*last_staged_q, staged_q) {
                    (Some(prev_q), Some(cur_q)) => prev_q != cur_q,
                    _ => false,
                };
                let valid_subs: Vec<u32> = valid_fps.iter().map(|&(s, _)| s).collect();
                let mut flushed_fv: Option<u64> = None;
                let finish_q_fv: Option<u64>;
                {
                    let mut ap = pipe_mtx.lock();
                    if (crossed_q && ap.open_slot.is_some()) || ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
                        let prev_fv = ap.flush_open_batch(g);
                        drop(ap);
                        resolve_pending_submit_atoms(pending_atoms, prev_fv);
                        *last_staged_q = None;
                        ap = pipe_mtx.lock();
                    }
                    if let Some(idx) = ap.ensure_open_slot(g) {
                        unsafe {
                            let slot = &mut ap.slots[idx];
                            let dst_raw_handle = std::ptr::read(&dst_res);
                            let src_raw_handle = std::ptr::read(&staging_res);
                            let mut dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::ManuallyDrop::new(Some(dst_raw_handle)),
                                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                            };
                            let mut src_loc = D3D12_TEXTURE_COPY_LOCATION {
                                pResource: std::mem::ManuallyDrop::new(Some(src_raw_handle)),
                                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(),
                                },
                            };
                            for &(sub, fp) in &valid_fps {
                                let mut placed = fp;
                                placed.Offset += staging_base_off;
                                dst_loc.Anonymous.SubresourceIndex = sub;
                                src_loc.Anonymous.PlacedFootprint = placed;
                                slot.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
                            }
                            slot.keep_alive.push(dst_res.clone());
                            if let Some(src_keep) = keep_src {
                                slot.recycle_uploads.push(src_keep);
                            }
                        }
                        ap.open_ops += 1;
                        let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
                        ap.open_max_seq = ap.open_max_seq.max(seq);
                        ASYNC_TEX_OPS.fetch_add(1, Ordering::Relaxed);
                        let target_fv = ap.fence_val + 1;
                        pending_atoms.push(PendingSubmitAtom {
                            ready_atom,
                            sparse_fvs: Some((sparse_state, valid_subs)),
                        });
                        if ap.open_ops >= 64 {
                            let fv = ap.flush_open_batch(g);
                            flushed_fv = Some(fv);
                            finish_q_fv = Some(fv);
                            *last_staged_q = None;
                        } else {
                            finish_q_fv = Some(target_fv);
                            if staged_q.is_some() {
                                *last_staged_q = staged_q;
                            }
                        }
                    } else {
                        if let Some(tmp) = keep_src {
                            recycle_upload_bufs(vec![tmp]);
                        }
                        finish_q_fv = Some(0);
                        ready_atom.store(0, Ordering::Release);
                    }
                }
                if let (Some(q), Some(qfv)) = (staged_q, finish_q_fv) {
                    finish_async_staging_quarter(q, qfv);
                }
                if let Some(fv) = flushed_fv {
                    resolve_pending_submit_atoms(pending_atoms, fv);
                }
            } else if valid_mappings_cnt > 0 && !safety::is_submission_frozen() {
                if let Some(q) = staged_q {
                    finish_async_staging_quarter(q, 0);
                }
                let mut flushed_prev: Option<u64> = None;
                let map_fv = {
                    let mut ap = pipe_mtx.lock();
                    let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
                    ap.open_max_seq = ap.open_max_seq.max(seq);
                    if ap.open_slot.is_some() {
                        let fv = ap.flush_open_batch(g);
                        flushed_prev = Some(fv);
                        fv
                    } else {
                        let _uq = g.tex_copy_queue_lock.lock();
                        let fv = safety::on_queue_execute(g.tex_copy_queue_slot);
                        drop(_uq);
                        if fv != 0 {
                            ap.fence_val = fv;
                            let ridx = (fv as usize) & 63;
                            ASYNC_TEX_BATCH_FV[ridx].store(fv, Ordering::Relaxed);
                            ASYNC_TEX_BATCH_SEQ[ridx].store(seq, Ordering::Release);
                            ASYNC_TEX_LAST_FV.store(fv, Ordering::Release);
                            ASYNC_TEX_FLUSHED_SEQ.fetch_max(seq, Ordering::Release);
                        }
                        fv
                    }
                };
                if let Some(fv) = flushed_prev {
                    resolve_pending_submit_atoms(pending_atoms, fv);
                }
                if map_fv != 0 {
                    let mut sp = sparse_state.lock();
                    for s in 0..slices {
                        let base = (s * mips) as usize;
                        for mip in min_mip..mips {
                            if let Some(slot) = sp.sub_ready_fv.get_mut(base + mip as usize) {
                                *slot = (*slot).max(map_fv);
                            }
                        }
                    }
                }
                ready_atom.store(map_fv, Ordering::Release);
            } else {
                if let Some(q) = staged_q {
                    finish_async_staging_quarter(q, 0);
                }
                ready_atom.store(0, Ordering::Release);
            }
            release_worker_tex_res(dst_res);
        }
    }
}

fn dispatch_async_tex_submit(job: AsyncTexSubmitJob) {
    if safety::is_submission_frozen() {
        abort_async_tex_submit_job(job);
        return;
    }
    let tx = ASYNC_TEX_SUBMIT_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<AsyncTexSubmitJob>();
        let _ = std::thread::Builder::new()
            .name("gta6-tex-async-submit".into())
            .spawn(move || {
                let mut pending_atoms: Vec<PendingSubmitAtom> = Vec::with_capacity(128);
                let mut last_staged_q: Option<usize> = None;
                let max_burst = std::time::Duration::from_micros(400);
                let idle_gap = std::time::Duration::from_micros(120);
                while let Ok(first) = rx.recv() {
                    let burst_start = std::time::Instant::now();
                    process_async_tex_submit_job(first, &mut pending_atoms, &mut last_staged_q);
                    loop {
                        while let Ok(next) = rx.try_recv() {
                            process_async_tex_submit_job(next, &mut pending_atoms, &mut last_staged_q);
                        }
                        if pending_atoms.is_empty() || safety::is_submission_frozen() {
                            break;
                        }
                        let elapsed = burst_start.elapsed();
                        if elapsed >= max_burst {
                            break;
                        }
                        let wait = (max_burst - elapsed).min(idle_gap);
                        match rx.recv_timeout(wait) {
                            Ok(next) => {
                                process_async_tex_submit_job(next, &mut pending_atoms, &mut last_staged_q)
                            }
                            Err(_) => break,
                        }
                    }
                    if !pending_atoms.is_empty()
                        && let Some(g) = device::try_gpu()
                        && let Some(pipe_mtx) = async_tex_pipe(g)
                    {
                        flush_async_submit_pending(g, pipe_mtx, &mut pending_atoms);
                    } else if !pending_atoms.is_empty() {
                        resolve_pending_submit_atoms(&mut pending_atoms, 0);
                    }
                    last_staged_q = None;
                }
            });
        tx
    });
    if let Err(e) = tx.send(job) {
        abort_async_tex_submit_job(e.0);
    }
}

/// Updates mapped 64 KiB tiles & uploads newly resident mips directly on an `sga::Image`'s
/// `CreateReservedResource2` during `sga::ShaderResourceView::RewriteMipRange` (`0x04ecc510`).
pub(crate) fn sparse_mip_is_mapped(handle: &ImageCookedHandle, mip: u32) -> bool {
    let ImageCookedBacking::Sparse { ref state } = handle.backing else {
        return true;
    };
    state.lock().is_sub_mapped(0, mip)
}

/// Returns the highest `ASYNC_TEX_FENCE` value covering mips `req_first_mip..mips` (0 if none).
pub fn update_sparse_mips_with_owner(
    res: &ID3D12Resource,
    handle: &ImageCookedHandle,
    src_cpu_addr: u64,
    req_first_mip: u32,
    owner_img: *const u8,
) -> u64 {
    match update_sparse_mips_with_owner_impl(res, handle, src_cpu_addr, req_first_mip, owner_img, false) {
        SparseUpdateReady::Ready(fv) => fv,
        SparseUpdateReady::Pending(_) => 0,
    }
}

/// Async-offload variant for `is_rewrite == true` (`sga::ShaderResourceView::RewriteMipRange`):
/// executes eviction bookkeeping, tile allocation, and CPU staging synchronously on `RT`, then
/// offloads `UpdateTileMappings` (`NtGdiDdDDIUpdateGpuVirtualAddress`) and `AsyncTexPipe`
/// `CopyTextureRegion` submission onto `gta6-tex-async-submit`. Returns `Ready(fv)` immediately
/// when no new tile mapping or upload work is needed (e.g. pure eviction / already resident).
pub fn update_sparse_mips_with_owner_async(
    res: &ID3D12Resource,
    handle: &ImageCookedHandle,
    src_cpu_addr: u64,
    req_first_mip: u32,
    owner_img: *const u8,
) -> SparseUpdateReady {
    update_sparse_mips_with_owner_impl(res, handle, src_cpu_addr, req_first_mip, owner_img, true)
}

fn update_sparse_mips_with_owner_impl(
    res: &ID3D12Resource,
    handle: &ImageCookedHandle,
    src_cpu_addr: u64,
    req_first_mip: u32,
    owner_img: *const u8,
    allow_async_offload: bool,
) -> SparseUpdateReady {
    let ImageCookedBacking::Sparse { ref state } = handle.backing else {
        return SparseUpdateReady::Ready(0);
    };
    let _bb_sp = crate::blackbox::ScopedThreadOp::enter_fmt(
        crate::blackbox::OP_SPARSE_UPDATE,
        1,
        |sb| {
            use std::fmt::Write as _;
            let _ = write!(
                sb,
                "{}x{} m0={} mips={}",
                handle.spec.width, handle.spec.height, req_first_mip, handle.spec.mips
            );
        },
    );
    let Some(g) = device::gpu() else { return SparseUpdateReady::Ready(0) };
    let mips = handle.spec.mips.max(1) as u32;
    let req_first_mip = req_first_mip.min(mips.saturating_sub(1));

    // Deterministic high-mip tile eviction when RAGE raises `MostDetailedMip` (`req_first_mip > 0`):
    if req_first_mip > 0 {
        let mut evicted_subs: Vec<(u32, u32, u64, (usize, Vec<u32>))> = Vec::new();
        {
            let mut sp = state.lock();
            let evict_end = req_first_mip.min(sp.num_std_mips).min(mips);
            for mip in 0..evict_end {
                let sub = mip as usize;
                if !sp.std_mapped[sub] {
                    continue;
                }
                sp.std_mapped[sub] = false;
                if sub < sp.sub_uploaded.len() {
                    sp.sub_uploaded[sub] = false;
                }
                if sub < sp.sub_ready_fv.len() {
                    sp.sub_ready_fv[sub] = 0;
                }
                let ugen = if sub < sp.sub_map_gen.len() {
                    sp.sub_map_gen[sub] += 1;
                    sp.sub_map_gen[sub]
                } else {
                    1
                };
                let num_t = sp.sub_tile_counts[sub];
                if let Some((hidx, tiles)) = sp.std_owned[sub].take() {
                    let n = tiles.len() as u64;
                    let tb = n * 65536;
                    let _ = COOKED_TEX_VRAM.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                        Some(c.saturating_sub(tb))
                    });
                    let _ = SPARSE_TILES_LIVE.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |c| Some(c.saturating_sub(n)),
                    );
                    UNMAP_EVICTED_BYTES.fetch_add(tb, Ordering::Relaxed);
                    evicted_subs.push((mip, num_t, ugen, (hidx, tiles)));
                }
            }
        }
        if !evicted_subs.is_empty() {
            UNMAP_EVICTED_COUNT.fetch_add(1, Ordering::Relaxed);
            if crate::diag_vram_fail::enabled() {
                let ev_t: u64 = evicted_subs.iter().map(|(_, _, _, (_, v))| v.len() as u64).sum();
                crate::diag_vram_fail::on_sparse_mip_evict(ev_t);
            }
            if crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed) {
                let ev_b: u64 = evicted_subs
                    .iter()
                    .map(|(_, _, _, (_, v))| (v.len() as u64) * 65536)
                    .sum();
                prof_note_sparse_mip_evicted(evicted_subs.len() as u64, ev_b);
            }
            let stamp = TexRetireStamp::capture(4);
            let mut uq = pending_tile_unmaps().lock();
            for (sub_coord, num_tiles, unmap_gen, tiles) in evicted_subs {
                uq.push_back(PendingTileUnmapItem {
                    stamp,
                    sparse_state: Some((res.clone(), state.clone())),
                    whole_res: None,
                    sub_coord,
                    num_tiles,
                    unmap_gen,
                    tiles: vec![tiles],
                });
            }
        }
    }

    if src_cpu_addr == 0 || pool1_or_full_len(src_cpu_addr, 64) < 64 {
        return SparseUpdateReady::Ready(state.lock().max_ready_fv_from(req_first_mip));
    }
    let async_atom = allow_async_offload.then(|| Arc::new(AtomicU64::new(u64::MAX)));
    if handle.spec.layout == LAYOUT_PC_V2_SPARSE {
        let Some(pdesc) = crate::pc_v2_tex::pc_tex_desc_from_cooked(&handle.spec) else {
            return SparseUpdateReady::Ready(state.lock().max_ready_fv_from(req_first_mip));
        };
        let Ok(disk) = crate::pc_v2_tex::cached_pc_v2_sparse(&pdesc) else {
            return SparseUpdateReady::Ready(state.lock().max_ready_fv_from(req_first_mip));
        };
        {
            let mut sp = state.lock();
            sp.last_src_addr = src_cpu_addr;
        }
        let t_reup = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
        let up_opt = upload_sparse_pc_v2_cooked_texture_timed(
            g,
            &handle.spec,
            src_cpu_addr,
            res,
            state,
            &disk,
            req_first_mip,
            async_atom.clone(),
        )
        .0;
        if up_opt.is_some() {
            if let Some(t0) = t_reup {
                crate::stutter::note_reup_cooked_tex(t0.elapsed().as_micros() as u64);
            }
        }
        if up_opt == Some(u64::MAX)
            && let Some(atom) = async_atom
        {
            return SparseUpdateReady::Pending(atom);
        }
        return SparseUpdateReady::Ready(state.lock().max_ready_fv_from(req_first_mip));
    }
    let Some(layout_arc) = build_layout_desc(&handle.spec) else {
        return SparseUpdateReady::Ready(state.lock().max_ready_fv_from(req_first_mip));
    };
    let (_, ref tex_layout, bpe) = *layout_arc;
    {
        let mut sp = state.lock();
        sp.last_src_addr = src_cpu_addr;
    }
    let t_reup = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
    let up_opt = upload_sparse_cooked_texture_timed(
        g,
        &handle.spec,
        src_cpu_addr,
        res,
        state,
        &tex_layout,
        bpe,
        req_first_mip,
        async_atom.clone(),
    )
    .0;
    if up_opt.is_some() {
        if tex_audit_enabled() {
            let in_stream_pool = vmem::is_in_streaming_pool_bitmap(src_cpu_addr);
            let avail = crate::mem_support::diag_committed_bytes_vq(
                src_cpu_addr,
                (tex_layout.size as usize).max(65536),
            );
            note_tex_audit_event(
                "ttpf_pc_linear_sparse_mip",
                &handle.spec,
                src_cpu_addr,
                tex_layout.size as usize,
                avail,
                req_first_mip,
                true,
                in_stream_pool,
                owner_img,
            );
        }
        if let Some(t0) = t_reup {
            crate::stutter::note_reup_cooked_tex(t0.elapsed().as_micros() as u64);
        }
    }
    if up_opt == Some(u64::MAX)
        && let Some(atom) = async_atom
    {
        return SparseUpdateReady::Pending(atom);
    }
    SparseUpdateReady::Ready(state.lock().max_ready_fv_from(req_first_mip))
}

/// Pure PC Native v2 sparse tile-mapping + direct single-`memcpy` subresource upload.
/// Uses shared `PcV2SparseDiskLayout` (ZERO `tex_layout`, ZERO narrow-mip row-by-row repacking,
/// ZERO GPU feedback into disk offsets).
fn upload_sparse_pc_v2_cooked_texture_timed(
    g: &NativeGpu,
    spec: &CookedTexSpec,
    src_cpu_addr: u64,
    dst_res: &ID3D12Resource,
    sparse_mtx: &Arc<Mutex<SparseTexState>>,
    disk: &crate::pc_v2_layout::PcV2SparseDiskLayout,
    min_mip: u32,
    async_ready: Option<Arc<AtomicU64>>,
) -> (Option<u64>, u64, u64, u64) {
    if safety::is_submission_frozen() || src_cpu_addr == 0 {
        return (None, 0, 0, 0);
    }
    let deep = crate::stutter::diag_deep_enabled();
    let t_alloc0 = deep.then(std::time::Instant::now);
    let mips = disk.mips;
    let min_mip = if g.caps.is_warp && mips > 4 && spec.width.max(spec.height) >= 1024 {
        let warp_floor = (spec.width.max(spec.height) / 512).ilog2().min(mips - 4);
        min_mip.max(warp_floor)
    } else {
        min_mip
    };
    let slices = disk.slices;
    let total_subs = (mips * slices) as usize;
    let in_stream_pool = vmem::is_in_streaming_pool_bitmap(src_cpu_addr);
    let non_stream_avail = if !in_stream_pool { disk.total_bytes } else { 0 };

    struct V2SubSrc {
        sub: u32,
        s: u32,
        mip: u32,
        src_mip_off: usize,
        exact_bytes: usize,
        mip_avail: usize,
    }
    let mut sub_srcs = Vec::with_capacity(total_subs);
    for s in 0..slices {
        let slice_base = (s as usize) * disk.slice_bytes;
        for mip in 0..mips {
            let sub = s * mips + mip;
            let sfp = disk.linear.slice0_sub(mip);
            let exact_bytes = sfp.sub_exact_bytes as usize;
            let src_mip_off = slice_base + disk.mip_off_in_slice[mip as usize];
            let mip_avail = if in_stream_pool {
                pool1_or_full_len(
                    src_cpu_addr.saturating_add(src_mip_off as u64),
                    exact_bytes.max(16),
                )
            } else {
                non_stream_avail
                    .saturating_sub(src_mip_off)
                    .min(exact_bytes.max(16))
            };
            sub_srcs.push(V2SubSrc {
                sub,
                s,
                mip,
                src_mip_off,
                exact_bytes,
                mip_avail,
            });
        }
    }

    let mut new_mappings: Vec<SparseMappingReq> = Vec::new();
    let mut copy_indices: Vec<usize> = Vec::new();
    let num_std_mips: u32;
    {
        let mut sp = sparse_mtx.lock();
        num_std_mips = sp.num_std_mips;
        for s in 0..slices {
            if sp.num_packed_mips > 0 && sp.packed_tiles > 0 && !sp.packed_mapped[s as usize] {
                let any_packed_committed = (sp.num_std_mips.max(min_mip)..mips).any(|mip| {
                    let ss = &sub_srcs[(s * mips + mip) as usize];
                    ss.exact_bytes > 0 && ss.mip_avail >= ss.exact_bytes
                });
                if any_packed_committed {
                    if let Some((hidx, heap, tiles)) = alloc_sparse_tiles(&g.device, sp.packed_tiles) {
                        let n = tiles.len() as u64;
                        sp.owned_tiles.push((hidx, tiles.clone()));
                        sp.packed_mapped[s as usize] = true;
                        new_mappings.push((
                            s * mips + sp.num_std_mips,
                            sp.packed_tiles,
                            0,
                            true,
                            s,
                            heap,
                            tiles,
                        ));
                        COOKED_TEX_VRAM.fetch_add(n * 65536, Ordering::Relaxed);
                        SPARSE_TILES_LIVE.fetch_add(n, Ordering::Relaxed);
                    } else {
                        crate::diag_vram_fail::on_sparse_tile_alloc_fail(
                            "v2_packed",
                            spec.width,
                            spec.height,
                            spec.format,
                            s * mips + sp.num_std_mips,
                            sp.packed_tiles,
                        );
                    }
                }
            }
            for mip in min_mip..sp.num_std_mips.min(mips) {
                let sub = (s * mips + mip) as usize;
                let need_t = sp.sub_tile_counts[sub];
                let need_b = sub_srcs[sub].exact_bytes;
                if !sp.std_mapped[sub] && need_t > 0 && need_b > 0 {
                    if sub_srcs[sub].mip_avail >= need_b {
                        if let Some((hidx, heap, tiles)) = alloc_sparse_tiles(&g.device, need_t) {
                            let n = tiles.len() as u64;
                            sp.std_owned[sub] = Some((hidx, tiles.clone()));
                            sp.std_mapped[sub] = true;
                            let exp_gen = if sub < sp.sub_map_gen.len() {
                                sp.sub_map_gen[sub] += 1;
                                sp.sub_map_gen[sub]
                            } else {
                                0
                            };
                            new_mappings.push((
                                sub as u32,
                                need_t,
                                exp_gen,
                                false,
                                s,
                                heap,
                                tiles,
                            ));
                            COOKED_TEX_VRAM.fetch_add(n * 65536, Ordering::Relaxed);
                            SPARSE_TILES_LIVE.fetch_add(n, Ordering::Relaxed);
                        } else {
                            crate::diag_vram_fail::on_sparse_tile_alloc_fail(
                                "v2_std",
                                spec.width,
                                spec.height,
                                spec.format,
                                sub as u32,
                                need_t,
                            );
                        }
                    } else {
                        crate::diag_vram_fail::on_sparse_mip_avail_short(
                            "v2_std",
                            spec.width,
                            spec.height,
                            spec.format,
                            mip,
                            sub_srcs[sub].mip_avail,
                            need_b,
                        );
                    }
                }
            }
        }
        for (i, ss) in sub_srcs.iter().enumerate() {
            if ss.mip < min_mip {
                continue;
            }
            let sub = ss.sub as usize;
            if ss.exact_bytes > 0
                && ss.mip_avail >= ss.exact_bytes
                && sp.is_sub_mapped(ss.s, ss.mip)
                && !sp.sub_uploaded.get(sub).copied().unwrap_or(false)
            {
                if sub < sp.sub_uploaded.len() {
                    sp.sub_uploaded[sub] = true;
                }
                copy_indices.push(i);
            }
        }
    }

    if new_mappings.is_empty() && copy_indices.is_empty() {
        return (None, t_alloc0.map_or(0, |t| t.elapsed().as_micros() as u64), 0, 0);
    }

    let res_desc = unsafe { dst_res.GetDesc() };
    let mut packed_fps: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64, usize)> =
        Vec::with_capacity(copy_indices.len());
    let mut stage_cursor = 0u64;
    for &idx in &copy_indices {
        let sub = sub_srcs[idx].sub;
        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut nrows = 0u32;
        let mut rsz = 0u64;
        let mut sub_bytes = 0u64;
        unsafe {
            g.device.GetCopyableFootprints(
                &res_desc,
                sub,
                1,
                stage_cursor,
                Some(&mut fp),
                Some(&mut nrows),
                Some(&mut rsz),
                Some(&mut sub_bytes),
            );
        }
        if sub_bytes > 0 {
            packed_fps.push((sub, fp, nrows, rsz, idx));
            stage_cursor = (stage_cursor + sub_bytes + 511) & !511;
        }
    }

    let sp_alloc_us = t_alloc0.map_or(0, |t| t.elapsed().as_micros() as u64);
    let mut sp_stg_us = 0u64;
    let mut sp_map_us = 0u64;
    let Some(ring_mtx) = async_tex_staging_ring(g) else {
        return (None, sp_alloc_us, 0, 0);
    };
    let Some(pipe_mtx) = async_tex_pipe(g) else {
        return (None, sp_alloc_us, 0, 0);
    };

    let stage_sparse_v2_into = |staging_cpu: *mut u8| -> Result<(), crate::pc_v2_layout::LayoutReject> {
        let _vmem_r = vmem::read_guard();
        let mut items = Vec::with_capacity(packed_fps.len());
        for &(sub, fp, nrows, rsz, idx) in &packed_fps {
            let ss = &sub_srcs[idx];
            let cur_avail = if in_stream_pool {
                pool1_or_full_len(
                    src_cpu_addr.saturating_add(ss.src_mip_off as u64),
                    ss.exact_bytes,
                )
            } else {
                non_stream_avail
                    .saturating_sub(ss.src_mip_off)
                    .min(ss.exact_bytes)
            };
            items.push(crate::pc_v2_tex::SparsePcV2CopyItem {
                slice: ss.s,
                mip: ss.mip,
                target: crate::pc_v2_tex::PlacedStagingTarget {
                    sub,
                    dst_offset: fp.Offset,
                    row_pitch: fp.Footprint.RowPitch,
                    num_rows: nrows,
                    row_size_bytes: rsz,
                },
                mip_avail: cur_avail,
            });
        }
        unsafe {
            crate::pc_v2_tex::stage_pc_v2_sparse_slice_major_direct(
                disk,
                src_cpu_addr as *const u8,
                &items,
                staging_cpu,
            )?;
        }
        Ok(())
    };

    let t_stg0 = deep.then(std::time::Instant::now);
    let mut staged_q: Option<usize> = None;
    let staged: Option<(ID3D12Resource, u64, Option<ID3D12Resource>)> = if stage_cursor == 0 {
        None
    } else {
        let reserved = reserve_async_staging(g, ring_mtx, pipe_mtx, stage_cursor);
        if let Some((q, r, cpu, off)) = reserved {
            if let Err(e) = stage_sparse_v2_into(cpu) {
                safety::log_line(&format!("ERROR: PC v2 sparse staging rejected: {e}"));
                ring_mtx.lock().finish_staging_quarter(q, 0);
                return (None, sp_alloc_us, 0, t_stg0.map_or(0, |t| t.elapsed().as_micros() as u64));
            }
            safety::note_new_tex();
            staged_q = Some(q);
            Some((r, off, None))
        } else {
            let Some(tmp) = acquire_upload_buf(&g.device, stage_cursor) else {
                return (None, sp_alloc_us, 0, t_stg0.map_or(0, |t| t.elapsed().as_micros() as u64));
            };
            note_mapped_fb_upload(stage_cursor);
            let mut mp: *mut c_void = std::ptr::null_mut();
            if unsafe { tmp.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
                return (None, sp_alloc_us, 0, t_stg0.map_or(0, |t| t.elapsed().as_micros() as u64));
            }
            let st_res = stage_sparse_v2_into(mp.cast::<u8>());
            unsafe { tmp.Unmap(0, None) };
            if let Err(e) = st_res {
                safety::log_line(&format!("ERROR: PC v2 sparse fallback staging rejected: {e}"));
                return (None, sp_alloc_us, 0, t_stg0.map_or(0, |t| t.elapsed().as_micros() as u64));
            }
            safety::note_new_tex();
            Some((tmp.clone(), 0u64, Some(tmp)))
        }
    };
    if let Some(t) = t_stg0 {
        sp_stg_us += t.elapsed().as_micros() as u64;
    }
    // R6: standard sparse mips are copied once into UPLOAD staging and never read again on CPU.
    if in_stream_pool && staged.is_some() {
        for &(_, _, _, _, idx) in &packed_fps {
            let ss = &sub_srcs[idx];
            if ss.mip < num_std_mips && ss.exact_bytes >= 65536 {
                vmem::enqueue_r6_texture_release(
                    src_cpu_addr.saturating_add(ss.src_mip_off as u64),
                    ss.exact_bytes as u64,
                );
            }
        }
    }

    if let Some(ready_atom) = async_ready {
        let fps_min: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> =
            packed_fps.iter().map(|&(sub, fp, _, _, _)| (sub, fp)).collect();
        dispatch_async_tex_submit(AsyncTexSubmitJob::SparseRewrite {
            dst_res: dst_res.clone(),
            sparse_state: Arc::clone(sparse_mtx),
            new_mappings,
            packed_fps: fps_min,
            staged,
            staged_q,
            slices,
            mips,
            min_mip,
            ready_atom,
        });
        return (Some(u64::MAX), sp_alloc_us, 0, sp_stg_us);
    }

    unsafe {
        let t_map0 = deep.then(std::time::Instant::now);
        if !new_mappings.is_empty() {
            let mut heap_groups: Vec<(usize, &ID3D12Heap, Vec<usize>)> = Vec::new();
            for (mi, (_, _, _, _, _, heap, _)) in new_mappings.iter().enumerate() {
                let raw = heap.as_raw() as usize;
                if let Some(grp) = heap_groups.iter_mut().find(|g| g.0 == raw) {
                    grp.2.push(mi);
                } else {
                    heap_groups.push((raw, heap, vec![mi]));
                }
            }
            let _uq = g.tex_copy_queue_lock.lock();
            for (_, heap, indices) in heap_groups {
                let mut coords: Vec<D3D12_TILED_RESOURCE_COORDINATE> =
                    Vec::with_capacity(indices.len());
                let mut regs: Vec<D3D12_TILE_REGION_SIZE> = Vec::with_capacity(indices.len());
                let mut starts: Vec<u32> = Vec::new();
                let mut counts: Vec<u32> = Vec::new();
                for mi in indices {
                    let (sub_coord, num_tiles, _, _, _, _, ref tiles) = new_mappings[mi];
                    coords.push(D3D12_TILED_RESOURCE_COORDINATE {
                        X: 0,
                        Y: 0,
                        Z: 0,
                        Subresource: sub_coord,
                    });
                    regs.push(D3D12_TILE_REGION_SIZE {
                        NumTiles: num_tiles,
                        UseBox: false.into(),
                        Width: 0,
                        Height: 0,
                        Depth: 0,
                    });
                    let base_run = starts.len();
                    for &t in tiles {
                        if starts.len() > base_run {
                            if let (Some(&ls), Some(lc)) = (starts.last(), counts.last_mut()) {
                                if ls + *lc == t {
                                    *lc += 1;
                                    continue;
                                }
                            }
                        }
                        starts.push(t);
                        counts.push(1);
                    }
                }
                let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; starts.len()];
                g.tex_copy_queue.UpdateTileMappings(
                    dst_res,
                    coords.len() as u32,
                    Some(coords.as_ptr()),
                    Some(regs.as_ptr()),
                    heap,
                    starts.len() as u32,
                    Some(flags.as_ptr()),
                    Some(starts.as_ptr()),
                    Some(counts.as_ptr()),
                    D3D12_TILE_MAPPING_FLAG_NONE,
                );
            }
        }
        if let Some(t) = t_map0 {
            sp_map_us = t.elapsed().as_micros() as u64;
        }
        let t_stg1 = deep.then(std::time::Instant::now);
        let mut ap = pipe_mtx.lock();
        if let Some((staging_res, staging_base_off, keep_src)) = staged {
            let force_flush = keep_src.is_some();
            if ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
                ap.flush_open_batch(g);
            }
            let Some(idx) = ap.ensure_open_slot(g) else {
                drop(ap);
                if let Some(q) = staged_q {
                    ring_mtx.lock().finish_staging_quarter(q, 0);
                }
                return (None, sp_alloc_us, sp_map_us, sp_stg_us);
            };
            {
                let slot = &mut ap.slots[idx];
                for &(sub, fp, _, _, _) in &packed_fps {
                    let mut placed = fp;
                    placed.Offset += staging_base_off;
                    let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(dst_res.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
                    };
                    let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(staging_res.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: placed },
                    };
                    slot.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
                    let mut dl = dst_loc;
                    let mut sl = src_loc;
                    std::mem::ManuallyDrop::drop(&mut dl.pResource);
                    std::mem::ManuallyDrop::drop(&mut sl.pResource);
                }
                slot.keep_alive.push(dst_res.clone());
                if let Some(src_keep) = keep_src {
                    slot.recycle_uploads.push(src_keep);
                }
            }
            ap.open_ops += 1;
            let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
            ap.open_max_seq = ap.open_max_seq.max(seq);
            ASYNC_TEX_OPS.fetch_add(1, Ordering::Relaxed);
            let sub_fv = if force_flush || ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
                ap.flush_open_batch(g)
            } else {
                ap.fence_val + 1
            };
            drop(ap);
            if let Some(q) = staged_q {
                ring_mtx.lock().finish_staging_quarter(q, sub_fv);
            }
            if sub_fv != 0 {
                let mut sp = sparse_mtx.lock();
                for &(sub, _, _, _, _) in &packed_fps {
                    if let Some(slot) = sp.sub_ready_fv.get_mut(sub as usize) {
                        *slot = (*slot).max(sub_fv);
                    }
                }
            }
            if let Some(t) = t_stg1 {
                sp_stg_us += t.elapsed().as_micros() as u64;
            }
            return (Some(sub_fv), sp_alloc_us, sp_map_us, sp_stg_us);
        } else if !new_mappings.is_empty() {
            let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
            ap.open_max_seq = ap.open_max_seq.max(seq);
            let map_fv = if ap.open_slot.is_some() {
                ap.flush_open_batch(g)
            } else {
                let _uq = g.tex_copy_queue_lock.lock();
                let fv = safety::on_queue_execute(g.tex_copy_queue_slot);
                drop(_uq);
                if fv != 0 {
                    ap.fence_val = fv;
                    let ridx = (fv as usize) & 63;
                    ASYNC_TEX_BATCH_FV[ridx].store(fv, Ordering::Relaxed);
                    ASYNC_TEX_BATCH_SEQ[ridx].store(seq, Ordering::Release);
                    ASYNC_TEX_LAST_FV.store(fv, Ordering::Release);
                    ASYNC_TEX_FLUSHED_SEQ.fetch_max(seq, Ordering::Release);
                }
                fv
            };
            drop(ap);
            if map_fv != 0 {
                let mut sp = sparse_mtx.lock();
                for s in 0..slices {
                    let base = (s * mips) as usize;
                    for mip in min_mip..mips {
                        if let Some(slot) = sp.sub_ready_fv.get_mut(base + mip as usize) {
                            *slot = (*slot).max(map_fv);
                        }
                    }
                }
            }
            if let Some(t) = t_stg1 {
                sp_stg_us += t.elapsed().as_micros() as u64;
            }
            return (Some(map_fv), sp_alloc_us, sp_map_us, sp_stg_us);
        }
        if let Some(t) = t_stg1 {
            sp_stg_us += t.elapsed().as_micros() as u64;
        }
    }
    (Some(0), sp_alloc_us, sp_map_us, sp_stg_us)
}

fn upload_sparse_cooked_texture_timed(
    g: &NativeGpu,
    spec: &CookedTexSpec,
    src_cpu_addr: u64,
    dst_res: &ID3D12Resource,
    sparse_mtx: &Arc<Mutex<SparseTexState>>,
    tex_layout: &Texture,
    bpe: usize,
    min_mip: u32,
    async_ready: Option<Arc<AtomicU64>>,
) -> (Option<u64>, u64, u64, u64) {
    if safety::is_submission_frozen() || src_cpu_addr == 0 {
        return (None, 0, 0, 0);
    }
    let deep = crate::stutter::diag_deep_enabled();
    let t_alloc0 = deep.then(std::time::Instant::now);
    let mips = spec.mips.max(1) as u32;
    let min_mip = if g.caps.is_warp && mips > 4 && spec.width.max(spec.height) >= 1024 {
        let warp_floor = (spec.width.max(spec.height) / 512).ilog2().min(mips - 4);
        min_mip.max(warp_floor)
    } else {
        min_mip
    };
    let slices = spec.depth_or_array.max(1) as u32;
    let total_subs = (mips * slices) as usize;
    let plane0 = &tex_layout.planes[0].layout;
    let in_stream_pool = vmem::is_in_streaming_pool_bitmap(src_cpu_addr);
    let non_stream_avail = if !in_stream_pool {
        tex_layout.size as usize
    } else {
        0
    };

    struct SubSrc {
        sub: u32,
        s: u32,
        mip: u32,
        src_mip_off: usize,
        src_row_bytes: usize,
        rows: usize,
        mip_avail: usize,
    }
    let mut sub_srcs = Vec::with_capacity(total_subs);
    for s in 0..slices {
        let slice_base = (s as u64 * plane0.slice_size) as usize;
        let mut tail_cursor = 0usize;
        for mip in 0..mips {
            let sub = s * mips + mip;
            let m = &plane0.mips[mip as usize];
            let src_row_bytes = m.width as usize * bpe;
            let rows = m.height as usize;
            let src_bytes = src_row_bytes * rows;
            let src_mip_off = if m.tail.is_none() {
                slice_base + m.offset as usize
            } else {
                tail_cursor = (tail_cursor + 15) & !15;
                let o = slice_base + tail_cursor;
                tail_cursor += src_bytes * m.depth as usize;
                o
            };
            let mip_avail = if in_stream_pool {
                pool1_or_full_len(
                    src_cpu_addr.saturating_add(src_mip_off as u64),
                    src_bytes.max(16),
                )
            } else {
                non_stream_avail
                    .saturating_sub(src_mip_off)
                    .min(src_bytes.max(16))
            };
            sub_srcs.push(SubSrc {
                sub,
                s,
                mip,
                src_mip_off,
                src_row_bytes,
                rows,
                mip_avail,
            });
        }
    }

    let mut new_mappings: Vec<SparseMappingReq> = Vec::new();
    let mut copy_indices: Vec<usize> = Vec::new();
    let num_std_mips: u32;
    {
        let mut sp = sparse_mtx.lock();
        num_std_mips = sp.num_std_mips;
        for s in 0..slices {
            if sp.num_packed_mips > 0 && sp.packed_tiles > 0 && !sp.packed_mapped[s as usize] {
                let any_packed_committed = (sp.num_std_mips.max(min_mip)..mips).any(|mip| {
                    let ss = &sub_srcs[(s * mips + mip) as usize];
                    let need = ss.src_row_bytes * ss.rows;
                    need > 0 && ss.mip_avail >= need
                });
                if any_packed_committed {
                    if let Some((hidx, heap, tiles)) = alloc_sparse_tiles(&g.device, sp.packed_tiles) {
                        let n = tiles.len() as u64;
                        sp.owned_tiles.push((hidx, tiles.clone()));
                        sp.packed_mapped[s as usize] = true;
                        new_mappings.push((
                            s * mips + sp.num_std_mips,
                            sp.packed_tiles,
                            0,
                            true,
                            s,
                            heap,
                            tiles,
                        ));
                        COOKED_TEX_VRAM.fetch_add(n * 65536, Ordering::Relaxed);
                        SPARSE_TILES_LIVE.fetch_add(n, Ordering::Relaxed);
                    } else {
                        crate::diag_vram_fail::on_sparse_tile_alloc_fail(
                            "std_packed",
                            spec.width,
                            spec.height,
                            spec.format,
                            s * mips + sp.num_std_mips,
                            sp.packed_tiles,
                        );
                    }
                }
            }
            for mip in min_mip..sp.num_std_mips.min(mips) {
                let sub = (s * mips + mip) as usize;
                let need_t = sp.sub_tile_counts[sub];
                let need_b = sub_srcs[sub].src_row_bytes * sub_srcs[sub].rows;
                if !sp.std_mapped[sub] && need_t > 0 && need_b > 0 {
                    if sub_srcs[sub].mip_avail >= need_b {
                        if let Some((hidx, heap, tiles)) = alloc_sparse_tiles(&g.device, need_t) {
                            let n = tiles.len() as u64;
                            let prev_gen = sp.sub_map_gen.get(sub).copied().unwrap_or(0);
                            sp.std_owned[sub] = Some((hidx, tiles.clone()));
                            sp.std_mapped[sub] = true;
                            let exp_gen = if sub < sp.sub_map_gen.len() {
                                sp.sub_map_gen[sub] += 1;
                                sp.sub_map_gen[sub]
                            } else {
                                0
                            };
                            if prev_gen >= 2 && crate::profile::PROF_ENABLED_FAST.load(Ordering::Relaxed) {
                                prof_note_sparse_mip_reloaded(1, n * 65536);
                            }
                            new_mappings.push((
                                sub as u32,
                                need_t,
                                exp_gen,
                                false,
                                s,
                                heap,
                                tiles,
                            ));
                            COOKED_TEX_VRAM.fetch_add(n * 65536, Ordering::Relaxed);
                            SPARSE_TILES_LIVE.fetch_add(n, Ordering::Relaxed);
                        } else {
                            crate::diag_vram_fail::on_sparse_tile_alloc_fail(
                                "std_mip",
                                spec.width,
                                spec.height,
                                spec.format,
                                sub as u32,
                                need_t,
                            );
                        }
                    } else {
                        crate::diag_vram_fail::on_sparse_mip_avail_short(
                            "std_mip",
                            spec.width,
                            spec.height,
                            spec.format,
                            mip,
                            sub_srcs[sub].mip_avail,
                            need_b,
                        );
                    }
                }
            }
        }
        for (i, ss) in sub_srcs.iter().enumerate() {
            if ss.mip < min_mip {
                continue;
            }
            let sub = ss.sub as usize;
            let src_bytes = ss.src_row_bytes * ss.rows;
            if src_bytes > 0
                && ss.mip_avail >= src_bytes
                && sp.is_sub_mapped(ss.s, ss.mip)
                && !sp.sub_uploaded.get(sub).copied().unwrap_or(false)
            {
                if sub < sp.sub_uploaded.len() {
                    sp.sub_uploaded[sub] = true;
                }
                copy_indices.push(i);
            }
        }
    }

    if new_mappings.is_empty() && copy_indices.is_empty() {
        return (None, t_alloc0.map_or(0, |t| t.elapsed().as_micros() as u64), 0, 0);
    }

    let res_desc = unsafe { dst_res.GetDesc() };
    let mut packed_fps: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32, u64, usize)> =
        Vec::with_capacity(copy_indices.len());
    let mut stage_cursor = 0u64;
    for &idx in &copy_indices {
        let sub = sub_srcs[idx].sub;
        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut nrows = 0u32;
        let mut rsz = 0u64;
        let mut sub_bytes = 0u64;
        unsafe {
            g.device.GetCopyableFootprints(
                &res_desc,
                sub,
                1,
                stage_cursor,
                Some(&mut fp),
                Some(&mut nrows),
                Some(&mut rsz),
                Some(&mut sub_bytes),
            );
        }
        if sub_bytes > 0 {
            packed_fps.push((sub, fp, nrows, rsz, idx));
            stage_cursor = (stage_cursor + sub_bytes + 511) & !511;
        }
    }

    let sp_alloc_us = t_alloc0.map_or(0, |t| t.elapsed().as_micros() as u64);
    let mut sp_stg_us = 0u64;
    let mut sp_map_us = 0u64;

    let Some(ring_mtx) = async_tex_staging_ring(g) else {
        return (None, sp_alloc_us, 0, 0);
    };
    let Some(pipe_mtx) = async_tex_pipe(g) else {
        return (None, sp_alloc_us, 0, 0);
    };
    let stage_sparse_into = |staging_cpu: *mut u8| {
        let _vmem_r = vmem::read_guard();
        let src_base = src_cpu_addr as *const u8;
        for &(_, fp, nrows, rsz, idx) in &packed_fps {
            let ss = &sub_srcs[idx];
            let cur_avail = if in_stream_pool {
                pool1_or_full_len(
                    src_cpu_addr.saturating_add(ss.src_mip_off as u64),
                    ss.src_row_bytes * ss.rows,
                )
            } else {
                non_stream_avail
                    .saturating_sub(ss.src_mip_off)
                    .min(ss.src_row_bytes * ss.rows)
            };
            let dst_pitch = fp.Footprint.RowPitch as usize;
            let copy_row = ss.src_row_bytes.min(rsz as usize);
            let rows = ss.rows.min(nrows as usize);
            let dst_base = unsafe { staging_cpu.add(fp.Offset as usize) };
            if dst_pitch == ss.src_row_bytes && ss.src_row_bytes * rows <= cur_avail {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src_base.add(ss.src_mip_off),
                        dst_base,
                        ss.src_row_bytes * rows,
                    );
                }
            } else {
                for y in 0..rows {
                    let y_off = y * ss.src_row_bytes;
                    let dst_row = unsafe { dst_base.add(y * dst_pitch) };
                    if y_off.saturating_add(copy_row) <= cur_avail {
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                src_base.add(ss.src_mip_off + y_off),
                                dst_row,
                                copy_row,
                            );
                        }
                    } else {
                        unsafe { std::ptr::write_bytes(dst_row, 0, copy_row) };
                    }
                }
            }
        }
    };
    let t_stg0 = deep.then(std::time::Instant::now);
    let mut staged_q: Option<usize> = None;
    let staged: Option<(ID3D12Resource, u64, Option<ID3D12Resource>)> = if stage_cursor == 0 {
        None
    } else {
        let reserved = reserve_async_staging(g, ring_mtx, pipe_mtx, stage_cursor);
        if let Some((q, r, cpu, off)) = reserved {
            stage_sparse_into(cpu);
            safety::note_new_tex();
            staged_q = Some(q);
            Some((r, off, None))
        } else {
            let Some(tmp) = acquire_upload_buf(&g.device, stage_cursor) else {
                return (None, sp_alloc_us, 0, t_stg0.map_or(0, |t| t.elapsed().as_micros() as u64));
            };
            note_mapped_fb_upload(stage_cursor);
            let mut mp: *mut c_void = std::ptr::null_mut();
            if unsafe { tmp.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
                return (None, sp_alloc_us, 0, t_stg0.map_or(0, |t| t.elapsed().as_micros() as u64));
            }
            stage_sparse_into(mp.cast::<u8>());
            safety::note_new_tex();
            unsafe { tmp.Unmap(0, None) };
            Some((tmp.clone(), 0u64, Some(tmp)))
        }
    };
    if let Some(t) = t_stg0 {
        sp_stg_us += t.elapsed().as_micros() as u64;
    }
    // R6: release strictly interior 64 KiB Pool1 CPU pages of uploaded standard sparse mips.
    if in_stream_pool && staged.is_some() {
        for &(_, _, _, _, idx) in &packed_fps {
            let ss = &sub_srcs[idx];
            let mip_bytes = ss.src_row_bytes.saturating_mul(ss.rows);
            if ss.mip < num_std_mips && mip_bytes >= 65536 {
                vmem::enqueue_r6_texture_release(
                    src_cpu_addr.saturating_add(ss.src_mip_off as u64),
                    mip_bytes as u64,
                );
            }
        }
    }
    if let Some(ready_atom) = async_ready {
        let fps_min: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> =
            packed_fps.iter().map(|&(sub, fp, _, _, _)| (sub, fp)).collect();
        dispatch_async_tex_submit(AsyncTexSubmitJob::SparseRewrite {
            dst_res: dst_res.clone(),
            sparse_state: Arc::clone(sparse_mtx),
            new_mappings,
            packed_fps: fps_min,
            staged,
            staged_q,
            slices,
            mips,
            min_mip,
            ready_atom,
        });
        return (Some(u64::MAX), sp_alloc_us, 0, sp_stg_us);
    }
    unsafe {
        let t_map0 = deep.then(std::time::Instant::now);
        if !new_mappings.is_empty() {
            // Execute `UpdateTileMappings` on `g.tex_copy_queue` OUTSIDE `pipe_mtx` so WDDM tile
            // mapping IOCTLs never block `SubmissionThread` or concurrent texture staging workers.
            let mut heap_groups: Vec<(usize, &ID3D12Heap, Vec<usize>)> = Vec::new();
            for (mi, (_, _, _, _, _, heap, _)) in new_mappings.iter().enumerate() {
                let raw = heap.as_raw() as usize;
                if let Some(grp) = heap_groups.iter_mut().find(|g| g.0 == raw) {
                    grp.2.push(mi);
                } else {
                    heap_groups.push((raw, heap, vec![mi]));
                }
            }
            let _uq = g.tex_copy_queue_lock.lock();
            for (_, heap, indices) in heap_groups {
                let mut coords: Vec<D3D12_TILED_RESOURCE_COORDINATE> =
                    Vec::with_capacity(indices.len());
                let mut regs: Vec<D3D12_TILE_REGION_SIZE> = Vec::with_capacity(indices.len());
                let mut starts: Vec<u32> = Vec::new();
                let mut counts: Vec<u32> = Vec::new();
                for mi in indices {
                    let (sub_coord, num_tiles, _, _, _, _, ref tiles) = new_mappings[mi];
                    coords.push(D3D12_TILED_RESOURCE_COORDINATE {
                        X: 0,
                        Y: 0,
                        Z: 0,
                        Subresource: sub_coord,
                    });
                    regs.push(D3D12_TILE_REGION_SIZE {
                        NumTiles: num_tiles,
                        UseBox: false.into(),
                        Width: 0,
                        Height: 0,
                        Depth: 0,
                    });
                    let base_run = starts.len();
                    for &t in tiles {
                        if starts.len() > base_run {
                            if let (Some(&ls), Some(lc)) = (starts.last(), counts.last_mut()) {
                                if ls + *lc == t {
                                    *lc += 1;
                                    continue;
                                }
                            }
                        }
                        starts.push(t);
                        counts.push(1);
                    }
                }
                let flags = vec![D3D12_TILE_RANGE_FLAG_NONE; starts.len()];
                g.tex_copy_queue.UpdateTileMappings(
                    dst_res,
                    coords.len() as u32,
                    Some(coords.as_ptr()),
                    Some(regs.as_ptr()),
                    heap,
                    starts.len() as u32,
                    Some(flags.as_ptr()),
                    Some(starts.as_ptr()),
                    Some(counts.as_ptr()),
                    D3D12_TILE_MAPPING_FLAG_NONE,
                );
                let tot_tiles: u32 = counts.iter().copied().sum();
                crate::diag_hang::record_tile_op(
                    false,
                    dst_res.as_raw() as usize,
                    heap.as_raw() as usize,
                    coords.first().map_or(0, |c| c.Subresource),
                    tot_tiles,
                    coords.len() as u32,
                );
            }
            crate::sync_ring::record(
                g.tex_copy_queue_slot as usize,
                crate::sync_ring::OP_TILE_MAP,
                crate::sync_ring::TAG_TILE_MAP,
                std::ptr::null_mut(),
                new_mappings.len() as u64,
                0,
            );
        }
        if let Some(t) = t_map0 {
            sp_map_us = t.elapsed().as_micros() as u64;
        }
        let t_stg1 = deep.then(std::time::Instant::now);

        let mut ap = pipe_mtx.lock();
        if let Some((staging_res, staging_base_off, keep_src)) = staged {
            let force_flush = keep_src.is_some();
            if ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
                ap.flush_open_batch(g);
            }
            let Some(idx) = ap.ensure_open_slot(g) else {
                drop(ap);
                if let Some(q) = staged_q {
                    ring_mtx.lock().finish_staging_quarter(q, 0);
                }
                if let Some(t) = t_stg1 {
                    sp_stg_us += t.elapsed().as_micros() as u64;
                }
                return (None, sp_alloc_us, sp_map_us, sp_stg_us);
            };
            {
                let slot = &mut ap.slots[idx];
                for &(sub, fp, _, _, _) in &packed_fps {
                    let mut placed = fp;
                    placed.Offset += staging_base_off;
                    let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(dst_res.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
                    };
                    let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(staging_res.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: placed },
                    };
                    slot.list.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
                    let mut dl = dst_loc;
                    let mut sl = src_loc;
                    std::mem::ManuallyDrop::drop(&mut dl.pResource);
                    std::mem::ManuallyDrop::drop(&mut sl.pResource);
                }
                slot.keep_alive.push(dst_res.clone());
                if let Some(src_keep) = keep_src {
                    slot.recycle_uploads.push(src_keep);
                }
            }
            ap.open_ops += 1;
            let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
            ap.open_max_seq = ap.open_max_seq.max(seq);
            ASYNC_TEX_OPS.fetch_add(1, Ordering::Relaxed);
            let sub_fv = if force_flush || ap.open_ops >= ASYNC_TEX_MAX_BATCH_OPS {
                ap.flush_open_batch(g)
            } else {
                ap.fence_val + 1
            };
            drop(ap);
            if let Some(q) = staged_q {
                ring_mtx.lock().finish_staging_quarter(q, sub_fv);
            }
            if sub_fv != 0 {
                let mut sp = sparse_mtx.lock();
                for &(sub, _, _, _, _) in &packed_fps {
                    if let Some(slot) = sp.sub_ready_fv.get_mut(sub as usize) {
                        *slot = (*slot).max(sub_fv);
                    }
                }
            }
            if let Some(t) = t_stg1 {
                sp_stg_us += t.elapsed().as_micros() as u64;
            }
            return (Some(sub_fv), sp_alloc_us, sp_map_us, sp_stg_us);
        } else if !new_mappings.is_empty() {
            let seq = ASYNC_TEX_RECORDED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
            ap.open_max_seq = ap.open_max_seq.max(seq);
            let map_fv = if ap.open_slot.is_some() {
                ap.flush_open_batch(g)
            } else {
                let _uq = g.tex_copy_queue_lock.lock();
                let fv = safety::on_queue_execute(g.tex_copy_queue_slot);
                drop(_uq);
                if fv != 0 {
                    ap.fence_val = fv;
                    let ridx = (fv as usize) & 63;
                    ASYNC_TEX_BATCH_FV[ridx].store(fv, Ordering::Relaxed);
                    ASYNC_TEX_BATCH_SEQ[ridx].store(seq, Ordering::Release);
                    ASYNC_TEX_LAST_FV.store(fv, Ordering::Release);
                    ASYNC_TEX_FLUSHED_SEQ.fetch_max(seq, Ordering::Release);
                }
                fv
            };
            drop(ap);
            if map_fv != 0 {
                let mut sp = sparse_mtx.lock();
                for s in 0..slices {
                    let base = (s * mips) as usize;
                    for mip in min_mip..mips {
                        if let Some(slot) = sp.sub_ready_fv.get_mut(base + mip as usize) {
                            *slot = (*slot).max(map_fv);
                        }
                    }
                }
            }
            if let Some(t) = t_stg1 {
                sp_stg_us += t.elapsed().as_micros() as u64;
            }
            return (Some(map_fv), sp_alloc_us, sp_map_us, sp_stg_us);
        }
        if let Some(t) = t_stg1 {
            sp_stg_us += t.elapsed().as_micros() as u64;
        }
    }
    (Some(0), sp_alloc_us, sp_map_us, sp_stg_us)
}

// =============================================================================
// Default-OFF Texture Path & Layout Audit (`GTA6_DIAG_TEX_AUDIT=1`)
// =============================================================================

#[inline]
fn tex_audit_enabled() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_TEX_AUDIT").is_ok_and(|v| v.trim() == "1"))
}

struct TexAuditState {
    by_layout: std::collections::BTreeMap<(&'static str, u32, u8, u8, bool), u64>,
    by_format: std::collections::BTreeMap<(&'static str, u32, u32), u64>,
    seen_items: std::collections::HashSet<u64>,
    logged_nonstream_miss: usize,
    logged_stream_miss: usize,
    logged_pak_hit: usize,
}

static TEX_AUDIT_STATE: OnceLock<Mutex<TexAuditState>> = OnceLock::new();

fn read_owner_img_meta(owner_img: *const u8) -> (String, u16, u16, u8, u8) {
    if owner_img.is_null()
        || crate::mem_support::diag_committed_bytes_vq(owner_img as u64, 0x48) < 0x48
    {
        return (String::from("<no_owner>"), 0, 0, 0, 0);
    }
    let orig_w = unsafe { *(owner_img.add(0x38) as *const u16) };
    let orig_h = unsafe { *(owner_img.add(0x3a) as *const u16) };
    let swz = unsafe { *owner_img.add(0x40) };
    let fl0c = unsafe { *owner_img.add(0x44) };
    let name_ptr = unsafe { *(owner_img.add(0x30) as *const u64) };
    let avail = crate::mem_support::diag_committed_bytes_vq(name_ptr, 96);
    if avail >= 2 {
        let slice = unsafe { std::slice::from_raw_parts(name_ptr as *const u8, avail) };
        if let Some(end) = slice.iter().position(|&b| b == 0) {
            if end >= 1 && end <= 88 && slice[..end].iter().all(|&b| (0x20..=0x7e).contains(&b)) {
                if let Ok(s) = std::str::from_utf8(&slice[..end]) {
                    return (s.to_string(), orig_w, orig_h, swz, fl0c);
                }
            }
        }
    }
    (String::from("<unnamed>"), orig_w, orig_h, swz, fl0c)
}

static UNCOOKED_TILED_FALLBACK_EVENTS: AtomicU64 = AtomicU64::new(0);

fn note_tex_audit_event(
    path_kind: &'static str,
    spec: &CookedTexSpec,
    src_cpu_addr: u64,
    src_bytes: usize,
    avail: usize,
    req_first_mip: u32,
    is_mip_rewrite: bool,
    in_stream_pool: bool,
    owner_img: *const u8,
) {
    let (name, orig_w, orig_h, swz, fl0c) = read_owner_img_meta(owner_img);
    let is_ttpf_cooked = (fl0c & 0x40) != 0;
    let is_rpf_cooked = (fl0c & 0x80) != 0;
    let is_uncooked_tiled = !is_ttpf_cooked
        && !is_rpf_cooked
        && ((swz != 0 && swz != 0xff) || (fl0c & 0x10) != 0);
    if is_uncooked_tiled {
        UNCOOKED_TILED_FALLBACK_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
    let eff_path = if is_uncooked_tiled {
        "UNCOOKED_TILED_ERR"
    } else {
        path_kind
    };

    let sample_len = avail.min(src_bytes).min(1024);
    let mut h = blake3::Hasher::new();
    h.update(&spec.width.to_le_bytes());
    h.update(&spec.height.to_le_bytes());
    h.update(&spec.format.to_le_bytes());
    h.update(&spec.layout.to_le_bytes());
    if sample_len >= 16 {
        let _r = vmem::read_guard();
        if crate::mem_support::diag_committed_bytes_vq(src_cpu_addr, sample_len) >= sample_len {
            let s = unsafe { std::slice::from_raw_parts(src_cpu_addr as *const u8, sample_len) };
            h.update(s);
        }
    }
    let hb = h.finalize();
    let hash64 = u64::from_le_bytes(hb.as_bytes()[0..8].try_into().unwrap());

    let mtx = TEX_AUDIT_STATE.get_or_init(|| {
        Mutex::new(TexAuditState {
            by_layout: std::collections::BTreeMap::new(),
            by_format: std::collections::BTreeMap::new(),
            seen_items: std::collections::HashSet::new(),
            logged_nonstream_miss: 0,
            logged_stream_miss: 0,
            logged_pak_hit: 0,
        })
    });
    let mut st = mtx.lock();
    *st.by_layout
        .entry((eff_path, spec.layout, swz, fl0c, in_stream_pool))
        .or_insert(0) += 1;
    *st.by_format
        .entry((eff_path, spec.layout, spec.format))
        .or_insert(0) += 1;

    let dedup_key =
        hash64 ^ ((spec.layout as u64) << 32) ^ ((fl0c as u64) << 48) ^ (eff_path.as_ptr() as u64);
    if !st.seen_items.insert(dedup_key) {
        return;
    }
    let want_log = if is_uncooked_tiled {
        if st.logged_nonstream_miss < 500 {
            st.logged_nonstream_miss += 1;
            true
        } else {
            false
        }
    } else if is_rpf_cooked {
        if st.logged_pak_hit < 30 {
            st.logged_pak_hit += 1;
            true
        } else {
            false
        }
    } else if st.logged_stream_miss < 60 {
        st.logged_stream_miss += 1;
        true
    } else {
        false
    };
    drop(st);

    if want_log {
        let src_tag = if is_ttpf_cooked {
            "ttpf_pc_linear"
        } else if is_rpf_cooked {
            "rpf_pc_linear"
        } else if is_uncooked_tiled {
            "UNCOOKED_XBOX_TILED"
        } else {
            "engine_linear"
        };
        safety::log_line(&format!(
            "[TEX_AUDIT_ITEM] path={eff_path} src={src_tag} name=\"{name}\" h64={hash64:016x} orig={orig_w}x{orig_h} spec={}x{}x{} m={} fm={req_first_mip} rw={is_mip_rewrite} fmt={} lay={:#x}(swz={swz:#x},fl0c={fl0c:#x}) stream={in_stream_pool} avail={avail}/{src_bytes}",
            spec.width,
            spec.height,
            spec.depth_or_array,
            spec.mips,
            spec.format,
            spec.layout,
        ));
    }
}

pub fn flush_tex_audit_summary(reason: &str) {
    if !tex_audit_enabled() {
        return;
    }
    let Some(mtx) = TEX_AUDIT_STATE.get() else {
        return;
    };
    let st = mtx.lock();
    let mut tot = 0u64;
    for &c in st.by_layout.values() {
        tot += c;
    }
    let uncooked_fb = UNCOOKED_TILED_FALLBACK_EVENTS.load(Ordering::Relaxed);
    safety::log_line(&format!(
        "[TEX_AUDIT_SUMMARY] reason={reason} total_events={tot} unique_items={} uncooked_fallback={uncooked_fb}",
        st.seen_items.len()
    ));
    for (&(path, lay, swz, fl0c, stream), &cnt) in &st.by_layout {
        safety::log_line(&format!(
            "[TEX_AUDIT_BY_LAYOUT] path={path:24} layout={lay:#05x} swz={swz:#04x} fl0c_mask={fl0c:#04x} stream={stream:5} count={cnt}"
        ));
    }
    for (&(path, lay, fmt), &cnt) in &st.by_format {
        safety::log_line(&format!(
            "[TEX_AUDIT_BY_FORMAT] path={path:24} layout={lay:#05x} dxgi_fmt={fmt:3} count={cnt}"
        ));
    }
}

// =============================================================================
// Default-OFF `GTA6_PROFILE=1` Texture Eviction & Reload Diagnostic Counters
// (Zero calls on default path; gated by `profile::PROF_ENABLED_FAST`)
// =============================================================================

#[derive(Clone, Copy, Default)]
pub struct ProfTexEvictReloadSnap {
    pub win_whole_tex_retired: u64,
    pub win_whole_tex_retired_bytes: u64,
    pub win_whole_tex_reloaded: u64,
    pub win_whole_tex_reloaded_bytes: u64,
    pub win_sparse_mips_evicted: u64,
    pub win_sparse_mips_evicted_bytes: u64,
    pub win_sparse_mips_reloaded: u64,
    pub win_sparse_mips_reloaded_bytes: u64,
    pub tot_whole_tex_retired: u64,
    pub tot_whole_tex_reloaded: u64,
    pub tot_sparse_mips_evicted: u64,
    pub tot_sparse_mips_reloaded: u64,
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
struct ProfLiveTexMeta {
    fp256: u64,
    fp_strong: (u64, u64),
    all_zero: bool,
    src_cpu_addr: u64,
    is_sparse: bool,
    w: u32,
    h: u32,
    mips: u16,
    fmt: u32,
}

#[derive(Default)]
struct ProfTexEvictTrack {
    live_by_res: rustc_hash::FxHashMap<usize, ProfLiveTexMeta>,
    retired_fps: rustc_hash::FxHashSet<u64>,
    // 1-to-1 matched non-zero retire pool: strong 128-bit fp -> FIFO/LIFO queue of (retire_qpc, src_cpu_addr, vram_bytes)
    retired_strong: rustc_hash::FxHashMap<(u64, u64), std::collections::VecDeque<(u64, u64, u64)>>,
    snap: ProfTexEvictReloadSnap,
    // Detailed verification counters (in-window)
    win_created_tot: u64,
    win_created_all_zero: u64,
    win_created_nonzero: u64,
    win_legacy_hits_all_zero: u64,
    win_legacy_hits_nonzero: u64,
    win_exact_reloaded: u64,
    win_exact_reloaded_bytes: u64,
    win_exact_same_va: u64,
    win_exact_sparse: u64,
    // Evict -> reload interval histogram: <0.1s, 0.1-0.5s, 0.5-1s, 1-2s, 2-5s, 5-10s, 10-30s, >=30s
    dt_buckets: [u64; 8],
    dt_samples_ms: Vec<f64>,
    // Per-(w, h, mips, fmt, is_sparse, vram_bytes) exact reload breakdown: (cnt, bytes, dt_ms_samples)
    top_reloaded: rustc_hash::FxHashMap<(u32, u32, u16, u32, bool, u64), (u64, u64, Vec<f64>)>,
    // Also track all-zero retired/created by spec so we see what those zero-header textures are
    zero_specs: rustc_hash::FxHashMap<(u32, u32, u16, u32, bool), (u64, u64)>,
}

static PROF_TEX_TRACK: OnceLock<Mutex<ProfTexEvictTrack>> = OnceLock::new();

fn prof_tex_track() -> &'static Mutex<ProfTexEvictTrack> {
    PROF_TEX_TRACK.get_or_init(|| Mutex::new(ProfTexEvictTrack::default()))
}

fn prof_fingerprint_tex(spec: &CookedTexSpec, src_cpu_addr: u64) -> Option<(u64, (u64, u64), bool)> {
    if src_cpu_addr == 0 {
        return None;
    }
    let avail64k = crate::mem_support::diag_committed_bytes_vq(src_cpu_addr, 65536);
    if avail64k < 64 {
        return None;
    }
    let avail4k = avail64k.min(4096);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix_spec = |h_in: &mut u64| {
        for bytes in [
            spec.dimension.to_le_bytes().as_slice(),
            spec.width.to_le_bytes().as_slice(),
            spec.height.to_le_bytes().as_slice(),
            spec.depth_or_array.to_le_bytes().as_slice(),
            spec.mips.to_le_bytes().as_slice(),
            spec.format.to_le_bytes().as_slice(),
            spec.layout.to_le_bytes().as_slice(),
        ] {
            for &b in bytes {
                *h_in ^= b as u64;
                *h_in = h_in.wrapping_mul(0x0100_0000_01b3);
            }
        }
    };
    mix_spec(&mut h);
    let sample4k = unsafe { std::slice::from_raw_parts(src_cpu_addr as *const u8, avail4k) };
    let step = (avail4k / 256).max(1);
    let mut off = 0usize;
    let mut taken = 0usize;
    while off < avail4k && taken < 256 {
        h ^= sample4k[off] as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
        off += step;
        taken += 1;
    }

    // Stronger 128-bit fingerprint over up to 64 KiB + all-zero detector
    let full = unsafe { std::slice::from_raw_parts(src_cpu_addr as *const u8, avail64k) };
    let mut s1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut s2: u64 = 0x9e37_79b9_7f4a_7c15;
    mix_spec(&mut s1);
    mix_spec(&mut s2);
    let mut any_nz = false;
    // Hash head (up to 4096B), mid (up to 2048B), tail (up to 2048B) + stride across 64 KiB
    let mut hash_slice = |sl: &[u8]| {
        let mut i = 0usize;
        while i + 8 <= sl.len() {
            let v = u64::from_le_bytes([
                sl[i], sl[i + 1], sl[i + 2], sl[i + 3], sl[i + 4], sl[i + 5], sl[i + 6], sl[i + 7],
            ]);
            if v != 0 {
                any_nz = true;
            }
            s1 ^= v;
            s1 = s1.wrapping_mul(0x0100_0000_01b3);
            s2 = s2.rotate_left(13) ^ v.wrapping_mul(0xff51_afd7_ed55_8ccd);
            i += 8;
        }
        while i < sl.len() {
            let b = sl[i];
            if b != 0 {
                any_nz = true;
            }
            s1 ^= b as u64;
            s1 = s1.wrapping_mul(0x0100_0000_01b3);
            s2 = s2.rotate_left(7) ^ (b as u64);
            i += 1;
        }
    };
    let head_len = avail64k.min(4096);
    hash_slice(&full[..head_len]);
    if avail64k > 4096 {
        let mid_off = (avail64k / 2).saturating_sub(1024).max(4096);
        let mid_end = (mid_off + 2048).min(avail64k);
        hash_slice(&full[mid_off..mid_end]);
        let tail_off = avail64k.saturating_sub(2048).max(mid_end);
        if tail_off < avail64k {
            hash_slice(&full[tail_off..avail64k]);
        }
    }
    Some((h, (s1, s2), !any_nz))
}

#[cold]
fn prof_note_tex_created(
    res_raw: usize,
    spec: &CookedTexSpec,
    src_cpu_addr: u64,
    vram_bytes: u64,
    is_sparse: bool,
) {
    let Some((fp256, fp_strong, all_zero)) = prof_fingerprint_tex(spec, src_cpu_addr) else {
        return;
    };
    let in_win = crate::profile::IN_WINDOW.load(Ordering::Relaxed);
    let now_qpc = crate::present::qpc_now_raw();
    let qpc_freq = crate::present::qpc_freq_hz();
    let mut st = prof_tex_track().lock();
    st.live_by_res.insert(
        res_raw,
        ProfLiveTexMeta {
            fp256,
            fp_strong,
            all_zero,
            src_cpu_addr,
            is_sparse,
            w: spec.width,
            h: spec.height,
            mips: spec.mips,
            fmt: spec.format,
        },
    );
    if in_win {
        st.win_created_tot += 1;
        if all_zero {
            st.win_created_all_zero += 1;
            let ze = st
                .zero_specs
                .entry((spec.width, spec.height, spec.mips, spec.format, is_sparse))
                .or_default();
            ze.0 += 1;
            ze.1 += vram_bytes;
        } else {
            st.win_created_nonzero += 1;
        }
    }
    if st.retired_fps.contains(&fp256) {
        st.snap.tot_whole_tex_reloaded += 1;
        if in_win {
            st.snap.win_whole_tex_reloaded += 1;
            st.snap.win_whole_tex_reloaded_bytes += vram_bytes;
            if all_zero {
                st.win_legacy_hits_all_zero += 1;
            } else {
                st.win_legacy_hits_nonzero += 1;
            }
        }
    }
    if !all_zero {
        let matched = if let Some(q) = st.retired_strong.get_mut(&fp_strong) {
            let item = q.pop_back();
            if q.is_empty() {
                st.retired_strong.remove(&fp_strong);
            }
            item
        } else {
            None
        };
        if let Some((retire_qpc, prev_va, _prev_bytes)) = matched {
            if in_win {
                let dt_ms = if now_qpc >= retire_qpc && qpc_freq > 0.0 {
                    (now_qpc - retire_qpc) as f64 * 1000.0 / qpc_freq
                } else {
                    0.0
                };
                st.win_exact_reloaded += 1;
                st.win_exact_reloaded_bytes += vram_bytes;
                if prev_va == src_cpu_addr {
                    st.win_exact_same_va += 1;
                }
                if is_sparse {
                    st.win_exact_sparse += 1;
                }
                let bkt = if dt_ms < 100.0 {
                    0
                } else if dt_ms < 500.0 {
                    1
                } else if dt_ms < 1000.0 {
                    2
                } else if dt_ms < 2000.0 {
                    3
                } else if dt_ms < 5000.0 {
                    4
                } else if dt_ms < 10000.0 {
                    5
                } else if dt_ms < 30000.0 {
                    6
                } else {
                    7
                };
                st.dt_buckets[bkt] += 1;
                if st.dt_samples_ms.len() < 65536 {
                    st.dt_samples_ms.push(dt_ms);
                }
                let te = st
                    .top_reloaded
                    .entry((spec.width, spec.height, spec.mips, spec.format, is_sparse, vram_bytes))
                    .or_default();
                te.0 += 1;
                te.1 += vram_bytes;
                if te.2.len() < 512 {
                    te.2.push(dt_ms);
                }
            }
        }
    }
}

#[cold]
fn prof_note_tex_retired(res_raw: usize, vram_bytes: u64) {
    let in_win = crate::profile::IN_WINDOW.load(Ordering::Relaxed);
    let now_qpc = crate::present::qpc_now_raw();
    let mut st = prof_tex_track().lock();
    st.snap.tot_whole_tex_retired += 1;
    if in_win {
        st.snap.win_whole_tex_retired += 1;
        st.snap.win_whole_tex_retired_bytes += vram_bytes;
    }
    if let Some(meta) = st.live_by_res.remove(&res_raw) {
        st.retired_fps.insert(meta.fp256);
        if !meta.all_zero && st.retired_strong.len() < 200_000 {
            let q = st.retired_strong.entry(meta.fp_strong).or_default();
            if q.len() < 16 {
                q.push_back((now_qpc, meta.src_cpu_addr, vram_bytes));
            }
        }
    }
}

pub fn append_prof_evict_reload_detail(out: &mut String) {
    use std::fmt::Write as _;
    let st = prof_tex_track().lock();
    let _ = writeln!(
        out,
        "    Tex Evict Verification  : win_created={} (nonzero={}, all_zero={}) | legacy256_hits=(nz={}, all_zero_false_pos={}) | exact_1to1_nonzero_reloaded={} ({:.2} MiB, same_va={}, sparse={})",
        st.win_created_tot,
        st.win_created_nonzero,
        st.win_created_all_zero,
        st.win_legacy_hits_nonzero,
        st.win_legacy_hits_all_zero,
        st.win_exact_reloaded,
        st.win_exact_reloaded_bytes as f64 / 1048576.0,
        st.win_exact_same_va,
        st.win_exact_sparse,
    );
    if !st.dt_samples_ms.is_empty() {
        let mut s = st.dt_samples_ms.clone();
        s.sort_by(|a, b| a.total_cmp(b));
        let pct = |p: f64| -> f64 {
            let idx = ((s.len() - 1) as f64 * p).round() as usize;
            s[idx.min(s.len() - 1)] / 1000.0
        };
        let _ = writeln!(
            out,
            "    Tex Evict->Reload dt(s) : n={} min={:.3}s p10={:.3}s p25={:.3}s p50(med)={:.3}s p75={:.3}s p90={:.3}s p99={:.3}s max={:.3}s",
            s.len(),
            pct(0.0),
            pct(0.10),
            pct(0.25),
            pct(0.50),
            pct(0.75),
            pct(0.90),
            pct(0.99),
            pct(1.0),
        );
        let _ = writeln!(
            out,
            "    Tex Evict->Reload Hist  : <0.1s={} | 0.1-0.5s={} | 0.5-1s={} | 1-2s={} | 2-5s={} | 5-10s={} | 10-30s={} | >=30s={}",
            st.dt_buckets[0],
            st.dt_buckets[1],
            st.dt_buckets[2],
            st.dt_buckets[3],
            st.dt_buckets[4],
            st.dt_buckets[5],
            st.dt_buckets[6],
            st.dt_buckets[7],
        );
        let mut rows: Vec<_> = st.top_reloaded.iter().collect();
        rows.sort_by(|a, b| b.1.1.cmp(&a.1.1));
        let _ = writeln!(out, "    Top-12 Exact NonZero Reloaded Specs (by MiB):");
        for ((w, h, mips, fmt, sp, vb), (cnt, tot_b, dts)) in rows.iter().take(12) {
            let mut ds = dts.clone();
            ds.sort_by(|a, b| a.total_cmp(b));
            let med = if ds.is_empty() { 0.0 } else { ds[ds.len() / 2] / 1000.0 };
            let _ = writeln!(
                out,
                "      cnt={:5} tot={:7.2} MiB (each={:7.1} KiB) med_dt={:6.2}s | {}x{} m={} fmt={} sparse={}",
                cnt,
                *tot_b as f64 / 1048576.0,
                *vb as f64 / 1024.0,
                med,
                w,
                h,
                mips,
                fmt,
                sp,
            );
        }
    }
    if st.win_created_all_zero > 0 {
        let mut zrows: Vec<_> = st.zero_specs.iter().collect();
        zrows.sort_by(|a, b| b.1.1.cmp(&a.1.1));
        let _ = writeln!(out, "    Top-6 All-Zero-Header Created Specs (potential legacy256 collisions):");
        for ((w, h, mips, fmt, sp), (cnt, tot_b)) in zrows.iter().take(6) {
            let _ = writeln!(
                out,
                "      cnt={:5} tot={:7.2} MiB | {}x{} m={} fmt={} sparse={}",
                cnt,
                *tot_b as f64 / 1048576.0,
                w,
                h,
                mips,
                fmt,
                sp,
            );
        }
    }
}

#[cold]
fn prof_note_sparse_mip_evicted(subs: u64, bytes: u64) {
    let in_win = crate::profile::IN_WINDOW.load(Ordering::Relaxed);
    let mut st = prof_tex_track().lock();
    st.snap.tot_sparse_mips_evicted += subs;
    if in_win {
        st.snap.win_sparse_mips_evicted += subs;
        st.snap.win_sparse_mips_evicted_bytes += bytes;
    }
}

#[cold]
fn prof_note_sparse_mip_reloaded(subs: u64, bytes: u64) {
    let in_win = crate::profile::IN_WINDOW.load(Ordering::Relaxed);
    let mut st = prof_tex_track().lock();
    st.snap.tot_sparse_mips_reloaded += subs;
    if in_win {
        st.snap.win_sparse_mips_reloaded += subs;
        st.snap.win_sparse_mips_reloaded_bytes += bytes;
    }
}

pub fn prof_read_evict_reload_snap() -> ProfTexEvictReloadSnap {
    prof_tex_track().lock().snap
}

#[cfg(test)]
mod freeze_safety_tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12CreateDevice, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY,
        D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
        D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE,
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
        D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE,
        D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12CommandQueue,
        ID3D12Device2, ID3D12Device5, ID3D12Device10,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter3, IDXGIFactory4};
    use windows_core::Interface;

    struct FreezeRestore(bool);
    impl Drop for FreezeRestore {
        fn drop(&mut self) {
            safety::set_submission_frozen_for_test(self.0);
        }
    }

    fn make_warp_native_gpu() -> NativeGpu {
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1().expect("CreateDXGIFactory1") };
        let adapter: IDXGIAdapter3 = unsafe { factory.EnumWarpAdapter().expect("EnumWarpAdapter") };
        let mut dev_opt: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt) }
            .expect("WARP D3D12CreateDevice");
        let device = dev_opt.expect("WARP device");
        let device5: ID3D12Device5 = device.cast().expect("ID3D12Device5");
        let device2: Option<ID3D12Device2> = device.cast().ok();
        let device10: Option<ID3D12Device10> = device.cast().ok();
        let mk_q = |ty| unsafe {
            let qd = D3D12_COMMAND_QUEUE_DESC {
                Type: ty,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                NodeMask: 0,
            };
            device.CreateCommandQueue::<ID3D12CommandQueue>(&qd).expect("CreateCommandQueue")
        };
        let mk_f = || unsafe {
            device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE).expect("CreateFence")
        };
        let caps = crate::adapter::AdapterCaps {
            name: "WARP-Test".to_string(),
            vendor_id: 0x1414,
            device_id: 0x8C,
            is_warp: true,
            dedicated_vram_bytes: 0,
            local_budget_bytes: 4 * 1024 * 1024 * 1024,
            resource_binding_tier: 3,
            resource_heap_tier: 2,
            tiled_resources_tier: 3,
            highest_shader_model: 0x66,
            raytracing_tier: 11,
            mesh_shader_tier: 10,
            enhanced_barriers_supported: device10.is_some(),
            relaxed_format_casting_supported: true,
            gpu_upload_heap_supported: false,
            depth_bounds_test_supported: false,
            max_gpu_va_bits_per_resource: 40,
            inc_cbv_srv_uav: 32,
            inc_sampler: 32,
            inc_rtv: 32,
            inc_dsv: 32,
            wave_min: 4,
            wave_max: 4,
            view_heap_hr: 0,
            driver: 0,
        };
        let direct_queue = mk_q(D3D12_COMMAND_LIST_TYPE_DIRECT);
        let upload_queue = mk_q(D3D12_COMMAND_LIST_TYPE_DIRECT);
        let tex_copy_queue = mk_q(D3D12_COMMAND_LIST_TYPE_COPY);
        let compute_queue = mk_q(D3D12_COMMAND_LIST_TYPE_COMPUTE);
        let copy_queue = mk_q(D3D12_COMMAND_LIST_TYPE_COPY);
        let main_fence = mk_f();
        let upload_fence = mk_f();
        let tex_copy_fence = mk_f();
        let compute_fence = mk_f();
        let copy_fence = mk_f();
        NativeGpu {
            factory,
            adapter,
            device,
            device5,
            device2,
            device10,
            caps,
            debug_enabled: false,
            vram_limit_bytes: 4 * 1024 * 1024 * 1024,
            direct_queue,
            direct_queue_slot: u32::MAX,
            direct_queue_lock: Mutex::new(()),
            upload_queue,
            upload_queue_slot: u32::MAX,
            upload_queue_lock: Mutex::new(()),
            tex_copy_queue,
            tex_copy_queue_slot: u32::MAX,
            tex_copy_queue_lock: Mutex::new(()),
            compute_queue,
            compute_queue_slot: u32::MAX,
            compute_queue_lock: Mutex::new(()),
            copy_queue,
            copy_queue_slot: u32::MAX,
            copy_queue_lock: Mutex::new(()),
            main_fence,
            upload_fence,
            tex_copy_fence,
            compute_fence,
            next_compute_fv: AtomicU64::new(0),
            copy_fence,
            next_copy_fv: AtomicU64::new(0),
        }
    }

    fn make_test_tex2d(dev: &ID3D12Device) -> (ID3D12Resource, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u64) {
        let hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut res: Option<ID3D12Resource> = None;
        unsafe {
            dev.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut res,
            )
        }
        .expect("CreateCommittedResource tex2d");
        let res = res.expect("tex2d");
        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total_bytes = 0u64;
        unsafe {
            dev.GetCopyableFootprints(&desc, 0, 1, 0, Some(&mut fp), None, None, Some(&mut total_bytes));
        }
        (res, fp, total_bytes)
    }

    static FREEZE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn concurrent_frozen_texture_submissions_park_without_panic_and_recycle() {
        let _serial = FREEZE_TEST_LOCK.lock();
        let gpu = Arc::new(make_warp_native_gpu());
        let (dst, fp, total_bytes) = make_test_tex2d(&gpu.device);
        let _guard = FreezeRestore(safety::set_submission_frozen_for_test(true));

        let pooled_before = mapped_upload_pool().lock().pooled_bytes;
        let threads = 6usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let g = Arc::clone(&gpu);
            let b = Arc::clone(&barrier);
            let dst_c = dst.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for iter in 0..16 {
                    let up = acquire_upload_buf(&g.device, total_bytes).expect("upload buf");
                    // Alternate Copy-queue-compatible (layout=0, state=0) and Direct-queue (layout=1, state=1) paths
                    let (layout, state) = if (tid + iter) % 2 == 0 { (0, 0) } else { (1, 1) };
                    submit_mapped_texture(&g, &dst_c, layout, state, 0, fp, up);

                    // Also exercise submit_direct_linear_copy directly with keep_src recycling
                    let up2 = acquire_upload_buf(&g.device, total_bytes).expect("upload buf 2");
                    let up2_ref = up2.clone();
                    let ok_direct = submit_direct_linear_copy(
                        &g, &dst_c, 1, 1, 0, &[fp], &up2_ref, 0, Some(up2), true, None, false,
                    );
                    assert!(!ok_direct, "frozen direct copy must return false");

                    // And upload_linear_subresources fast-path
                    let ok_lin = upload_linear_subresources(
                        &g, &dst_c, layout, state, 0, &[fp], total_bytes, |_| {},
                    );
                    assert!(!ok_lin, "frozen linear upload must return false");
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread must not panic when submission is frozen");
        }
        let pooled_after = mapped_upload_pool().lock().pooled_bytes;
        assert!(
            pooled_after >= pooled_before,
            "frozen submissions must recycle upload buffers (before={pooled_before} after={pooled_after})"
        );
    }

    #[test]
    fn small_4k_and_segregated_16m_placed_pools_pack_and_release_idle_heaps() {
        let _serial = FREEZE_TEST_LOCK.lock();
        let gpu = make_warp_native_gpu();
        // Verify SmallTexPool 4 KiB packing and full release when idle
        let mut sm = SmallTexPool { chunks: Vec::new() };
        let h_sm0 = create_tex_default_heap(&gpu.device, SMALL_HEAP_BYTES).expect("small heap 0");
        let h_sm1 = create_tex_default_heap(&gpu.device, SMALL_HEAP_BYTES).expect("small heap 1");
        let (i0, _, b0) = sm.insert_new_heap(h_sm0, 4); // 16 KiB
        assert_eq!(b0, 0);
        let (i1, _, b1) = sm.try_alloc_existing(4).expect("reuse same small heap");
        assert_eq!(i1, i0);
        assert_eq!(b1, 4);
        let (i2, _, _) = sm.insert_new_heap(h_sm1, 4);
        assert_ne!(i2, i0);
        // Free everything in heap i2 -> becomes completely idle and trim_idle_heaps(0) drops it
        let _ = sm.free_blocks(i2, 0, 4);
        let dropped_sm = sm.trim_idle_heaps(0);
        assert!(
            dropped_sm.len() >= 1 || sm.chunks[i2].heap.is_none(),
            "empty 4 MiB small texture heap must release back to D3D12"
        );

        // Verify PlacedTexPool Med (<=1 MiB) vs Large (1..4 MiB) segregation & best-fit
        let mut pl = PlacedTexPool { chunks: Vec::new() };
        let h_med = create_tex_default_heap(&gpu.device, PLACED_HEAP_BYTES).expect("med heap");
        let h_lrg = create_tex_default_heap(&gpu.device, PLACED_HEAP_BYTES).expect("lrg heap");
        let (im, _, _) = pl.insert_new_heap(h_med, 4); // 256 KiB -> Med
        let (il, _, _) = pl.insert_new_heap(h_lrg, 32); // 2 MiB -> Large
        assert_eq!(pl.chunks[im].size_class, TEX_CLASS_MED);
        assert_eq!(pl.chunks[il].size_class, TEX_CLASS_LARGE);
        // A Med allocation must land in the Med heap, never polluting the Large heap
        let (im2, _, _) = pl.try_alloc_existing(2).expect("med alloc");
        assert_eq!(im2, im);
        // Freeing the Large allocation drains the Large heap completely even while Med is live!
        let _ = pl.free_blocks(il, 0, 32);
        let dropped_pl = pl.trim_idle_heaps(0);
        assert!(
            dropped_pl.len() >= 1 || pl.chunks[il].heap.is_none(),
            "segregated Large 16 MiB heap must release while Med textures remain pinned"
        );

        // Verify PlacedTexResPool recycles refcount==1 non-UAV placed resources and drains cleanly
        let h_rec = create_tex_default_heap(&gpu.device, PLACED_HEAP_BYTES).expect("rec heap");
        let td1d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE1D,
            Alignment: 0,
            Width: 13,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT(29),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut r1: Option<ID3D12Resource> = None;
        unsafe {
            gpu.device
                .CreatePlacedResource(&h_rec, 0, &td1d, D3D12_RESOURCE_STATE_COMMON, None, &mut r1)
                .expect("placed 1d");
        }
        let r1 = r1.unwrap();
        let raw1 = r1.as_raw();
        assert!(com_refcount_is_one(&r1));
        assert!(try_recycle_placed_res(r1, 9999, 0, 1, false).is_none());
        let key1d = PlacedResKey {
            dim: D3D12_RESOURCE_DIMENSION_TEXTURE1D.0,
            width: 13,
            height: 1,
            depth_or_array: 1,
            mips: 1,
            format: 29,
            is_small_4k: false,
        };
        let (popped, hidx, sblk, cnt, is_sm) = try_pop_placed_res(key1d).expect("pool hit 13x1");
        assert_eq!(popped.as_raw(), raw1);
        assert_eq!((hidx, sblk, cnt, is_sm), (9999, 0, 1, false));
        // Push back and verify dual-tier isolation: saturating `med_bytes` must never starve
        // the `<= 64 KiB` small tier (`13x1` 1D LUTs & `64x64`/`128x128` small4k textures).
        {
            let mut pool = placed_res_pool().lock();
            pool.med_bytes = PLACED_RES_POOL_MED_MAX_BYTES;
            pool.pooled_bytes = pool.small_bytes + pool.med_bytes;
        }
        assert!(try_recycle_placed_res(popped, 9999, 0, 1, false).is_none());
        let drained = drain_placed_res_pool();
        assert_eq!(drained.len(), 1);
        assert!(try_pop_placed_res(key1d).is_none());
        drop(drained);
        drop(h_rec);

        // Verify decoupled AsyncTexStagingRing reserves & finishes without touching pipe_mtx.
        let ring_mtx = async_tex_staging_ring(&gpu).expect("async staging ring");
        let pipe_mtx = async_tex_pipe(&gpu).expect("async tex pipe");
        {
            let _held_pipe = pipe_mtx.lock();
            let (q, _sres, ptr, _off) = ring_mtx
                .lock()
                .reserve_staging(4096)
                .expect("staging ring must reserve while pipe_mtx is held");
            assert!(!ptr.is_null());
            ring_mtx.lock().finish_staging_quarter(q, 0);
        }

        // Regression test for BUG #13 wraparound self-deadlock:
        // Filling all 8 quarters of `AsyncTexStagingRing` so wraparound hits `NeedFlushAndWait`
        // must drop `ring_mtx` before waiting/retrying and never self-deadlock on `ring_mtx`.
        {
            let q_bytes = ring_mtx.lock().quarter_bytes;
            let fv_next = {
                let mut ap = pipe_mtx.lock();
                let _uq = gpu.tex_copy_queue_lock.lock();
                let fv = ap.fence_val + 1;
                unsafe { gpu.tex_copy_queue.Signal(&gpu.tex_copy_fence, fv) }
                    .expect("signal tex_copy_fence");
                drop(_uq);
                ap.fence_val = fv;
                ASYNC_TEX_LAST_FV.store(fv, Ordering::Release);
                fv
            };
            // Advance across all 8 quarters first, then force `quarter_fv[next_q] > completed`
            // on wraparound to guarantee `NeedFlushAndWait` -> brief wait -> retry `ring_mtx.lock()`.
            for _ in 0..ASYNC_TEX_QUARTERS {
                let (q, _, _, _) = reserve_async_staging(&gpu, ring_mtx, pipe_mtx, q_bytes)
                    .expect("initial 8 full-quarter reservations must acquire");
                ring_mtx.lock().finish_staging_quarter(q, fv_next);
            }
            // Case 1: unsubmitted fence (`fv_next + 1`) triggers `NeedFlushAndWait` -> returns None
            // cleanly without deadlocking `ring_mtx`.
            {
                let mut r = ring_mtx.lock();
                let next_q = (r.cur_quarter + 1) % ASYNC_TEX_QUARTERS;
                r.quarter_fv[next_q] = fv_next + 1;
            }
            assert!(
                reserve_async_staging(&gpu, ring_mtx, pipe_mtx, q_bytes).is_none(),
                "unsubmitted quarter fence must return None without self-deadlocking"
            );
            // Case 2: signaled fence (`fv_next`) triggers wait/reclaim and acquires cleanly.
            {
                let mut r = ring_mtx.lock();
                let next_q = (r.cur_quarter + 1) % ASYNC_TEX_QUARTERS;
                r.quarter_fv[next_q] = fv_next;
            }
            let (q_wrap, _, _, _) = reserve_async_staging(&gpu, ring_mtx, pipe_mtx, q_bytes)
                .expect("wraparound retry after signaled fence must acquire");
            ring_mtx.lock().finish_staging_quarter(q_wrap, fv_next);
        }

        // Verify frozen async submit dispatch resolves `ready_atom` to 0 without leaking.
        let _fg = FreezeRestore(safety::set_submission_frozen_for_test(true));
        let (dst_fz, _fp_fz, _tb_fz) = make_test_tex2d(&gpu.device);
        let up_fz = acquire_upload_buf(&gpu.device, 4096).expect("upload buf fz");
        let af_fz = get_cached_tex_alloc_footprints(&gpu.device, &unsafe { dst_fz.GetDesc() }, 1);
        let ready_atom = Arc::new(AtomicU64::new(u64::MAX));
        dispatch_async_tex_submit(AsyncTexSubmitJob::PlacedRewriteCopy {
            dst_res: dst_fz,
            staging_res: up_fz.clone(),
            staging_base_off: 0,
            cached_af: af_fz,
            keep_src: Some(up_fz),
            staged_q: None,
            ready_atom: Arc::clone(&ready_atom),
        });
        assert_eq!(ready_atom.load(Ordering::Acquire), 0);
    }

    #[test]
    fn direct_linear_batch_coalescing_rules() {
        let tr = vec![(0x1000usize, 5i32, 0x40u32), (0x2000usize, 5i32, 0x40u32)];
        let wr = vec![(0x1000usize, 0u32), (0x1000usize, 1u32), (0x2000usize, 0u32)];
        // Empty open batch never flushes
        assert!(!direct_batch_needs_flush(0, &[], &[], 0x1000, 5, 0x40, 0, 1));
        // Distinct subresources on the same 128x72 Hi-Z textures coalesce without flushing
        assert!(!direct_batch_needs_flush(3, &tr, &wr, 0x1000, 5, 0x40, 2, 1));
        assert!(!direct_batch_needs_flush(3, &tr, &wr, 0x2000, 5, 0x40, 1, 6));
        // New distinct resource coalesces into the same open CL
        assert!(!direct_batch_needs_flush(3, &tr, &wr, 0x3000, 5, 0x40, 0, 1));
        // Overwriting an already-written (res, subres) WAW hazard forces flush first
        assert!(direct_batch_needs_flush(3, &tr, &wr, 0x1000, 5, 0x40, 1, 1));
        assert!(direct_batch_needs_flush(3, &tr, &wr, 0x2000, 5, 0x40, 0, 2));
        // Mismatched layout/state on same resource forces flush first
        assert!(direct_batch_needs_flush(3, &tr, &wr, 0x1000, 6, 0x40, 3, 1));
        // Reaching DIRECT_TEX_MAX_BATCH_OPS forces flush
        assert!(direct_batch_needs_flush(
            DIRECT_TEX_MAX_BATCH_OPS,
            &tr,
            &wr,
            0x3000,
            5,
            0x40,
            0,
            1
        ));
    }

    #[test]
    fn mapped_texture_direct_preserves_partial_updates_and_dirty_row_band() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_BARRIER_LAYOUT, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM;

        let _serial = FREEZE_TEST_LOCK.lock();
        let gpu = make_warp_native_gpu();

        // Exercise both COMMON (layout=0, state=0) and SHADER_RESOURCE (layout=6, state=0x80)
        // matching real dynamic R8 glyph atlases (Scaleform GlyphTextureImage).
        for &(init_lay, init_st) in &[(0i32, 0u32), (6i32, 0x80u32)] {
            let hp_def = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_DEFAULT,
                ..Default::default()
            };
            let tex_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Alignment: 0,
                Width: 64,
                Height: 64,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
                Flags: D3D12_RESOURCE_FLAG_NONE,
            };
            let mut dst_opt: Option<ID3D12Resource> = None;
            if let Some(ref dev10) = gpu.device10 {
                let d1 = D3D12_RESOURCE_DESC1 {
                    Dimension: tex_desc.Dimension,
                    Alignment: tex_desc.Alignment,
                    Width: tex_desc.Width,
                    Height: tex_desc.Height,
                    DepthOrArraySize: tex_desc.DepthOrArraySize,
                    MipLevels: tex_desc.MipLevels,
                    Format: tex_desc.Format,
                    SampleDesc: tex_desc.SampleDesc,
                    Layout: tex_desc.Layout,
                    Flags: tex_desc.Flags,
                    SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
                };
                unsafe {
                    dev10
                        .CreateCommittedResource3(
                            &hp_def,
                            D3D12_HEAP_FLAG_NONE,
                            &d1,
                            D3D12_BARRIER_LAYOUT(init_lay),
                            None,
                            None,
                            None,
                            &mut dst_opt,
                        )
                        .expect("CreateCommittedResource3 R8 glyph atlas");
                }
            } else {
                unsafe {
                    gpu.device
                        .CreateCommittedResource(
                            &hp_def,
                            D3D12_HEAP_FLAG_NONE,
                            &tex_desc,
                            D3D12_RESOURCE_STATES(init_st as i32),
                            None,
                            &mut dst_opt,
                        )
                        .expect("CreateCommittedResource R8 glyph atlas");
                }
            }
            let dst = dst_opt.expect("dst tex");

            let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut total_bytes = 0u64;
            unsafe {
                gpu.device.GetCopyableFootprints(
                    &tex_desc,
                    0,
                    1,
                    0,
                    Some(&mut fp),
                    None,
                    None,
                    Some(&mut total_bytes),
                );
            }
            let pitch = fp.Footprint.RowPitch as usize;
            assert!(pitch >= 64 && total_bytes >= (63 * pitch + 64) as u64);
            let buf_bytes = total_bytes.max((pitch * 64) as u64);

            // Persistent zero-initialized UPLOAD backing buffer.
            let buf_desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: buf_bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
            };
            let hp_up = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            };
            let mut up_opt: Option<ID3D12Resource> = None;
            unsafe {
                gpu.device
                    .CreateCommittedResource(
                        &hp_up,
                        D3D12_HEAP_FLAG_NONE,
                        &buf_desc,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                        None,
                        &mut up_opt,
                    )
                    .expect("persistent upload backing");
            }
            let backing = up_opt.expect("backing");
            let mut up_ptr: *mut c_void = std::ptr::null_mut();
            let no_read = windows::Win32::Graphics::Direct3D12::D3D12_RANGE::default();
            unsafe {
                backing.Map(0, Some(&no_read), Some(&mut up_ptr)).expect("map backing");
                std::ptr::write_bytes(up_ptr as *mut u8, 0, total_bytes as usize);
            }

            // Readback buffer + helper to inspect exact GPU VRAM contents of `dst`.
            let hp_rb = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let mut rb_opt: Option<ID3D12Resource> = None;
            unsafe {
                gpu.device
                    .CreateCommittedResource(
                        &hp_rb,
                        D3D12_HEAP_FLAG_NONE,
                        &buf_desc,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut rb_opt,
                    )
                    .expect("readback buf");
            }
            let rb = rb_opt.expect("rb");
            let rb_alloc: ID3D12CommandAllocator = unsafe {
                gpu.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            }
            .expect("rb alloc");
            let rb_list: ID3D12GraphicsCommandList = unsafe {
                gpu.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &rb_alloc, None)
            }
            .expect("rb list");
            let _ = unsafe { rb_list.Close() };
            let rb_list7 = if gpu.caps.enhanced_barriers_supported {
                rb_list.cast::<ID3D12GraphicsCommandList7>().ok()
            } else {
                None
            };
            let rb_fence: ID3D12Fence =
                unsafe { gpu.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("rb fence");
            let rb_ev = HANDLE(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) });
            let mut rb_fv = 0u64;

            let mut readback_dst = || -> Vec<u8> {
                unsafe {
                    rb_alloc.Reset().unwrap();
                    rb_list.Reset(&rb_alloc, None).unwrap();
                    emit_linear_upload_barrier(
                        &gpu,
                        &rb_list,
                        rb_list7.as_ref(),
                        &dst,
                        init_lay,
                        7, // COPY_SOURCE
                        init_st,
                        D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32,
                    );
                    let d_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
                    };
                    let s_loc = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::ManuallyDrop::new(Some(dst.clone())),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    rb_list.CopyTextureRegion(&d_loc, 0, 0, 0, &s_loc, None);
                    let mut dd = d_loc;
                    let mut sd = s_loc;
                    std::mem::ManuallyDrop::drop(&mut dd.pResource);
                    std::mem::ManuallyDrop::drop(&mut sd.pResource);
                    emit_linear_upload_barrier(
                        &gpu,
                        &rb_list,
                        rb_list7.as_ref(),
                        &dst,
                        7,
                        init_lay,
                        D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32,
                        init_st,
                    );
                    rb_list.Close().unwrap();
                    let cl: ID3D12CommandList = rb_list.cast().unwrap();
                    {
                        let _ql = gpu.direct_queue_lock.lock();
                        gpu.direct_queue.ExecuteCommandLists(&[Some(cl)]);
                        rb_fv += 1;
                        gpu.direct_queue.Signal(&rb_fence, rb_fv).unwrap();
                    }
                    if rb_fence.GetCompletedValue() < rb_fv {
                        device::reset_win_event(rb_ev.0);
                        rb_fence.SetEventOnCompletion(rb_fv, rb_ev).unwrap();
                        WaitForSingleObject(rb_ev.0, 5000);
                    }
                    let mut rptr: *mut c_void = std::ptr::null_mut();
                    rb.Map(0, None, Some(&mut rptr)).unwrap();
                    let slice = std::slice::from_raw_parts(rptr as *const u8, total_bytes as usize);
                    let out = slice.to_vec();
                    rb.Unmap(0, None);
                    out
                }
            };

            // Pass 1 (Map #1): rasterize Glyph A (8x8 block of 0xA1) at (4, 4), full-subres Unmap.
            unsafe {
                let p = up_ptr as *mut u8;
                for y in 4..12 {
                    for x in 4..12 {
                        *p.add(y * pitch + x) = 0xA1;
                    }
                }
            }
            let fv1 = submit_mapped_texture_direct(
                &gpu, &dst, init_lay, init_st, 0, fp, &backing, 0, None, false,
            )
            .expect("pass 1 batched direct copy");
            // `wait_mapped_tex_direct_fence` must auto-flush an unflushed batch without deadlocking.
            wait_mapped_tex_direct_fence(&gpu, fv1);

            // Pass 2 (Map #2): rasterize ONLY Glyph B (8x8 block of 0xB2) at (36, 20), NEVER
            // touching Glyph A's pixels (exact Scaleform partial-atlas update contract).
            unsafe {
                let p = up_ptr as *mut u8;
                for y in 20..28 {
                    for x in 36..44 {
                        *p.add(y * pitch + x) = 0xB2;
                    }
                }
            }
            let fv2 = submit_mapped_texture_direct(
                &gpu, &dst, init_lay, init_st, 0, fp, &backing, 0, None, false,
            )
            .expect("pass 2 batched direct copy");
            let (flushed_ok, _, flushed_fv) = flush_pending_mapped_tex_direct_if_any(&gpu);
            assert_eq!(flushed_ok, 1);
            assert_eq!(flushed_fv, fv2);
            wait_mapped_tex_direct_fence(&gpu, fv2);

            let img2 = readback_dst();
            for y in 0..64 {
                for x in 0..64 {
                    let got = img2[y * pitch + x];
                    let exp = if (4..12).contains(&y) && (4..12).contains(&x) {
                        0xA1
                    } else if (20..28).contains(&y) && (36..44).contains(&x) {
                        0xB2
                    } else {
                        0x00
                    };
                    assert_eq!(
                        got, exp,
                        "lay={init_lay} pass2 mismatch at ({x},{y}): got={got:#x} exp={exp:#x}"
                    );
                }
            }

            // Pass 3 (Map #3): dirty row-band copy (`src_box` rows 40..48, `dst_y=40`) writes
            // Glyph C (0xC3) at (12, 40) while preserving Glyph A & B outside rows 40..48.
            unsafe {
                let p = up_ptr as *mut u8;
                for y in 40..48 {
                    for x in 12..20 {
                        *p.add(y * pitch + x) = 0xC3;
                    }
                }
            }
            let dirty_box = D3D12_BOX {
                left: 0,
                top: 40,
                front: 0,
                right: 64,
                bottom: 48,
                back: 1,
            };
            let fv3 = submit_mapped_texture_direct(
                &gpu,
                &dst,
                init_lay,
                init_st,
                0,
                fp,
                &backing,
                40,
                Some(dirty_box),
                true,
            )
            .expect("pass 3 dirty row-band copy");
            wait_mapped_tex_direct_fence(&gpu, fv3);

            let img3 = readback_dst();
            for y in 0..64 {
                for x in 0..64 {
                    let got = img3[y * pitch + x];
                    let exp = if (4..12).contains(&y) && (4..12).contains(&x) {
                        0xA1
                    } else if (20..28).contains(&y) && (36..44).contains(&x) {
                        0xB2
                    } else if (40..48).contains(&y) && (12..20).contains(&x) {
                        0xC3
                    } else {
                        0x00
                    };
                    assert_eq!(
                        got, exp,
                        "lay={init_lay} pass3 mismatch at ({x},{y}): got={got:#x} exp={exp:#x}"
                    );
                }
            }
        }

        // Verify submission-frozen path returns None cleanly without panicking.
        let (dst_fz, fp_fz, tb_fz) = make_test_tex2d(&gpu.device);
        let up_fz = acquire_upload_buf(&gpu.device, tb_fz).expect("up_fz");
        let _fg = FreezeRestore(safety::set_submission_frozen_for_test(true));
        assert!(submit_mapped_texture_direct(&gpu, &dst_fz, 0, 0, 0, fp_fz, &up_fz, 0, None, true).is_none());
    }

    #[test]
    fn bug13_staging_ring_and_spare_heap_policies() {
        const GIB: u64 = 1024 * 1024 * 1024;
        // 16 GiB VRAM + 32 GiB RAM (non-WARP) -> 16 MiB quarters (128 MiB ring)
        assert_eq!(
            async_tex_quarter_bytes_policy(16 * GIB, 32 * GIB, false),
            ASYNC_TEX_QUARTER_BYTES_LARGE
        );
        // 8 GiB VRAM or 16 GiB RAM or WARP -> 8 MiB quarters (64 MiB ring)
        assert_eq!(
            async_tex_quarter_bytes_policy(8 * GIB, 32 * GIB, false),
            ASYNC_TEX_QUARTER_BYTES_BASE
        );
        assert_eq!(
            async_tex_quarter_bytes_policy(16 * GIB, 16 * GIB, false),
            ASYNC_TEX_QUARTER_BYTES_BASE
        );
        assert_eq!(
            async_tex_quarter_bytes_policy(16 * GIB, 32 * GIB, true),
            ASYNC_TEX_QUARTER_BYTES_BASE
        );

        // Spare heap target & idle heap floor:
        use crate::mem_pressure::PressureLevel;
        assert_eq!(spare_heap_target_eval(PressureLevel::Normal, true, false, false), 2);
        assert_eq!(spare_heap_target_eval(PressureLevel::Normal, true, false, true), 3);
        // Soft RAM-only Moderate retains 1 spare placed + 1 spare tile + 1 idle heap.
        assert_eq!(spare_heap_target_eval(PressureLevel::Moderate, true, false, false), 1);
        assert_eq!(spare_heap_target_eval(PressureLevel::Moderate, true, false, true), 1);
        assert_eq!(idle_heap_floor_eval(PressureLevel::Moderate, false), 1);
        // VRAM-tight Moderate drops spare preallocs to 0 while keeping 1 idle heap to avoid
        // CreateHeap/DestroyHeap sawtooth; High/Critical or <12 GiB VRAM drops to 0 spares / 0 idle.
        assert_eq!(spare_heap_target_eval(PressureLevel::Moderate, true, true, true), 0);
        assert_eq!(spare_heap_target_eval(PressureLevel::High, true, false, true), 0);
        assert_eq!(spare_heap_target_eval(PressureLevel::Normal, false, false, true), 0);
        assert_eq!(idle_heap_floor_eval(PressureLevel::Moderate, true), 1);
        assert_eq!(idle_heap_floor_eval(PressureLevel::High, false), 0);

        // MappedUploadPool cap scales cleanly with VRAM tightness and pressure.
        assert_eq!(mapped_upload_pool_cap_eval(PressureLevel::Normal, false), 32 * 1024 * 1024);
        assert_eq!(mapped_upload_pool_cap_eval(PressureLevel::Moderate, false), 16 * 1024 * 1024);
        assert_eq!(mapped_upload_pool_cap_eval(PressureLevel::Moderate, true), 4 * 1024 * 1024);
        assert_eq!(mapped_upload_pool_cap_eval(PressureLevel::High, false), 0);

        // DirectLinearPipe quarter >= 8 MiB covers 4K Bink Y-plane (3840x2160 = 7.91 MiB).
        assert!(DIRECT_TEX_QUARTER_BYTES >= 3840 * 2160);
    }
}
