//! Phase 1.4a: Native Windows D3D12 `sga::Image` Lifecycle.
//!
//! Replaces RAGE's Xbox UMA texture creation, materialization, address query, mapping,
//! unmapping, and destruction (`0x0193de10`, `0x056f7fc0`, `0x04fb0460`, `0x04fb0540`,
//! `0x04ecc8f0`, plus `0x05121690`/`0x04e8abe0` image paths):
//! - Normal GPU textures (RT, DSV, UAV, Compute/Render-Graph transients): native
//!   `D3D12_HEAP_TYPE_DEFAULT` (`CreateCommittedResource3` with Relaxed Format Casting when
//!   supported, fallback `CreateCommittedResource`), zero wasted CPU RAM allocation!
//! - Xbox `D16_UNORM_S8` (`118`) -> native PC `R24G8_TYPELESS` (`44`, DSV `45`, SRV `46`/`47`).
//! - R38 Plan B (`R2-07`/`OI-009`): ONLY T1 (`[0x08d41f58]`, `0x00cd17b7`) retains its upfront
//!   `DepthCompanion` (`R16_TYPELESS` depth plane); `StencilCompanion` is deleted (T1 stencil uses
//!   an independent native `R8_UINT` RT). Any non-T1 `DSV | UAV` (`flags & 6 == 6`) creation fails
//!   fast with a fatal log + panic.
//! - `ALLOW_DISPLAY` SwapChain 4K RTs -> native `DEFAULT` `R8G8B8A8_UNORM` `ALLOW_RT | ALLOW_UAV`.
//! - Linear staging texture buffers (`u==0x100` / `u&0x200` + `cpu_access=1|2`) -> persistent-mapped
//!   native `UPLOAD` / `READBACK` buffers (zero `XboxResource` wrapper, zero Map/Unmap overhead).
//! - Writable/Bink `DEFAULT` texture `Map`/`Unmap` & `flush_staging` -> persistent-mapped `UPLOAD`
//!   buffer + async `CopyTextureRegion` on `g.upload_queue` with `pending_upload_fence`.
//! - Sparse / tiled textures (`flags_44 & 0x10`) temporarily pass through to `CreatePlacedResourceX`
//!   until Phase 1.5 replaces sparse + all 18 page-pool functions together.

use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BARRIER_ACCESS, D3D12_BARRIER_ACCESS_COMMON, D3D12_BARRIER_ACCESS_COPY_DEST,
    D3D12_BARRIER_ACCESS_COPY_SOURCE, D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ,
    D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE, D3D12_BARRIER_ACCESS_NO_ACCESS,
    D3D12_BARRIER_ACCESS_RENDER_TARGET, D3D12_BARRIER_ACCESS_RESOLVE_DEST,
    D3D12_BARRIER_ACCESS_RESOLVE_SOURCE, D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
    D3D12_BARRIER_ACCESS_SHADING_RATE_SOURCE, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
    D3D12_BARRIER_LAYOUT, D3D12_BARRIER_LAYOUT_COMMON, D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
    D3D12_BARRIER_LAYOUT_UNDEFINED,
    D3D12_BARRIER_SYNC, D3D12_BARRIER_SYNC_ALL,
    D3D12_BARRIER_SYNC_ALL_SHADING, D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_SYNC_DEPTH_STENCIL,
    D3D12_BARRIER_SYNC_NONE, D3D12_BARRIER_SYNC_PIXEL_SHADING, D3D12_BARRIER_SYNC_RENDER_TARGET,
    D3D12_BARRIER_SYNC_RESOLVE, D3D12_BOX, D3D12_CLEAR_VALUE, D3D12_CLEAR_VALUE_0,
    D3D12_CPU_DESCRIPTOR_HANDLE, D3D12_DEPTH_STENCIL_VALUE,
    D3D12_DEPTH_STENCIL_VIEW_DESC, D3D12_DEPTH_STENCIL_VIEW_DESC_0, D3D12_DESCRIPTOR_HEAP_DESC,
    D3D12_DESCRIPTOR_HEAP_FLAG_NONE, D3D12_DESCRIPTOR_HEAP_TYPE_DSV, D3D12_DSV_DIMENSION_TEXTURE2D,
    D3D12_DSV_DIMENSION_TEXTURE2DARRAY, D3D12_DSV_FLAG_NONE, D3D12_SRV_DIMENSION_TEXTURE2D,
    D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD, D3D12_MIP_REGION,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DESC1,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE1D,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_DIMENSION_TEXTURE3D,
    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_FLAGS,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_DEPTH_WRITE,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATE_RENDER_TARGET,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    D3D12_SHADER_RESOURCE_VIEW_DESC, D3D12_TEX2D_ARRAY_DSV,
    D3D12_TEX2D_DSV, D3D12_TEX2D_UAV,
    D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_UAV_DIMENSION_TEXTURE2D,
    D3D12_UAV_DIMENSION_TEXTURE2DARRAY, D3D12_UNORDERED_ACCESS_VIEW_DESC,
    D3D12_UNORDERED_ACCESS_VIEW_DESC_0, ID3D12DescriptorHeap, ID3D12Device12, ID3D12Heap,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::{GUID, Interface};
use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};

use crate::big0::exe_base;
use crate::{buffer, device, retire, safety};

// RAGE EXE RVAs (game_scarlett_master.exe v1.0.2.1)
const RVA_POOL_COUNT: usize = 0x0a943ab8;
const RVA_POOL_TABLE: usize = 0x0a943ac0;

const RVA_IMG_WRAP_INIT: usize = 0x0048d940;
const RVA_IMG_INITIAL_LAYOUT: usize = 0x01f75ba0;
const RVA_RAGE_STATE_TO_LAYOUT: usize = 0x04dbffb0;
const NATIVE_IMG_META_GUID: GUID = GUID::from_u128(0x4754_4136_4e41_5449_5645_494d_474d_4554);
const MSAA_SHIFTS: [u8; 17] = [1, 2, 3, 4, 0, 0, 1, 1, 2, 0, 1, 2, 3, 1, 2, 3, 4];

pub struct NativeReadbackView {
    pub res: ID3D12Resource,
    pub mapped_ptr: u64,
    pub byte_len: u64,
    pub src_init_layout: i32,
    pub footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
}

/// Sentinel stored at `map_ctx+0x10` for write-mapped `DEFAULT` textures backed by a persistent
/// `UPLOAD` resource (`NativeMappedTexBacking`). Never dereferenced as a COM pointer.
pub(crate) const MAPPED_TEX_UNMAP_SENTINEL: *mut c_void = 2usize as *mut c_void;

/// Persistent CPU-writable `D3D12_HEAP_TYPE_UPLOAD` backing buffer for a dynamic `DEFAULT` texture
/// mapped via `sga::Image::Map`/`Unmap` (e.g., Scaleform `GlyphTextureImage` font atlases).
/// Preserves previously written subregions across partial `Map`/`Unmap` updates without pool-buffer
/// reuse corruption or runtime diff scanning.
pub(crate) struct NativeMappedTexBacking {
    pub(crate) res: ID3D12Resource,
    pub(crate) mapped_ptr: u64,
    layout: NativeStagingLayout,
    /// Per-subresource fence values so multi-mip updates (e.g. 6x `128x72 mips=7` updated
    /// back-to-back in a single frame) never stall waiting on sibling subresources.
    pub(crate) subres_last_fv: Box<[AtomicU64]>,
    pub(crate) total_bytes: u64,
    pub(crate) map_count: AtomicU64,
    pub(crate) subrect_copies: AtomicU64,
    pub(crate) full_copies: AtomicU64,
}
unsafe impl Send for NativeMappedTexBacking {}
unsafe impl Sync for NativeMappedTexBacking {}

#[derive(Clone, Copy)]
struct SgaImageSpec {
    dim: u32,
    width: u32,
    height: u32,
    depth_or_array: u16,
    mips: u16,
    format: u32,
    samples: u32,
    raw_flags: u32,
    swizzle_code: u8,
    flags_0c: u8,
    dim_code: u8,
    usage_flags: u32,
}

impl SgaImageSpec {
    unsafe fn from_raw(desc_ptr: *const u8, usage_flags: u32) -> Self {
        let raw_w = (unsafe { std::ptr::read_unaligned(desc_ptr as *const u16) } as u32).max(1);
        let raw_h = unsafe { std::ptr::read_unaligned(desc_ptr.add(2) as *const u16) } as u32;
        let raw_d = unsafe { std::ptr::read_unaligned(desc_ptr.add(4) as *const u16) }.max(1);
        let dim_code = unsafe { *desc_ptr.add(6) };
        let (dim, height) = match dim_code {
            0 => (2u32, 1u32),
            3 => (4u32, raw_h.max(1)),
            _ => (3u32, raw_h.max(1)),
        };
        let format = unsafe { *desc_ptr.add(7) } as u32;
        let swizzle_code = unsafe { *desc_ptr.add(8) };
        let msaa_code = unsafe { *desc_ptr.add(9) };
        let samples = if dim == 3 && (1..=17).contains(&msaa_code) {
            1u32 << MSAA_SHIFTS[(msaa_code - 1) as usize]
        } else {
            1u32
        };
        let mips = (unsafe { *desc_ptr.add(0x0a) } as u16).max(1);
        let flags_0c = unsafe { *desc_ptr.add(0x0c) };
        let raw_flags = (usage_flags >> 5) & 0x7;
        Self {
            dim,
            width: raw_w,
            height,
            depth_or_array: raw_d,
            mips,
            format,
            samples,
            raw_flags,
            swizzle_code,
            flags_0c,
            dim_code,
            usage_flags,
        }
    }

    fn xg_layout_code(&self) -> u32 {
        if (self.flags_0c & 0x80) != 0 {
            return crate::tex_cooked::LAYOUT_PC_D3D12_FOOTPRINT;
        }
        let is_uav_only_2d_ff =
            (self.usage_flags & 0xe0) == 0x80 && self.swizzle_code == 0xff && self.dim_code == 1;
        if self.swizzle_code != 0 && is_uav_only_2d_ff {
            return 0x102;
        }
        if (self.flags_0c & 0x08) != 0 {
            return if self.swizzle_code == 0 { 0x100 } else { 0 };
        }
        if (self.flags_0c & 0x10) != 0 {
            return 0x10a;
        }
        if self.swizzle_code == 0 {
            0x100
        } else if self.swizzle_code == 0xff {
            1
        } else {
            0x100 | (self.swizzle_code as u32)
        }
    }

    fn to_d3d12_resource_desc(&self) -> D3D12_RESOURCE_DESC {
        let d3d_dim = match self.dim {
            2 => D3D12_RESOURCE_DIMENSION_TEXTURE1D,
            4 => D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            _ => D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        };
        let is_ds = (self.raw_flags & 2) != 0;
        let res_fmt = if is_ds {
            match self.format {
                45 => 44, // D24_UNORM_S8_UINT -> R24G8_TYPELESS
                40 => 39, // D32_FLOAT -> R32_TYPELESS
                55 => 53, // D16_UNORM -> R16_TYPELESS
                20 => 19, // D32_FLOAT_S8X24_UINT -> R32G8X24_TYPELESS
                other => other,
            }
        } else {
            self.format
        };
        let flags = if is_ds {
            self.raw_flags & !4
        } else {
            self.raw_flags
        };
        let mut w = self.width as u64;
        let mut h = self.height;
        if matches!(res_fmt, 70..=84 | 94..=99) && self.dim >= 3 {
            w = (w + 3) & !3;
            h = (h + 3) & !3;
        }
        D3D12_RESOURCE_DESC {
            Dimension: d3d_dim,
            Alignment: 0,
            Width: w,
            Height: h,
            DepthOrArraySize: self.depth_or_array,
            MipLevels: self.mips,
            Format: DXGI_FORMAT(res_fmt as i32),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: self.samples,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAGS(flags as i32),
        }
    }
}

pub struct DepthCompanion {
    pub res: ID3D12Resource,
    pub res_fmt: u32,
    pub uav_view_fmt: AtomicU32,
    pub writable_dsv: D3D12_CPU_DESCRIPTOR_HANDLE,
    pub dsv_fmt: u32,
    pub width: u32,
    pub height: u32,
}

std::thread_local! {
    /// Scoped creation gate: ONLY `0x00cd17b7` (T1 `[0x08d41f58]` Plan B depth plane) sets this
    /// while creating its `DepthCompanion`. Any other `flags & 6 == 6` (`DSV | UAV`) creation
    /// panics immediately.
    static IN_T1_DEPTH_CREATE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Independent native `R8_UINT (RTV | SRV | UAV)` render target replacing T1's deleted
/// `StencilCompanion` (created alongside `[0x08d41f58]` at `0x00cd17b7`, destroyed at `0x035d5778`).
static T1_STENCIL_RT: AtomicUsize = AtomicUsize::new(0);
static T1_STENCIL_CUR_LAY: AtomicI32 = AtomicI32::new(0);
/// Exact `sga::Image*` of T1 Depth (`[0x08d41f58]->image`), recorded at `0x00cd17b7` so deferred
/// RenderGraph realization (`0x02473e20` -> `rg_realize_placed_image`) recognizes ONLY T1 while
/// still failing fast on every non-T1 `flags & 6 == 6` texture.
static T1_DEPTH_IMG_OBJ: AtomicUsize = AtomicUsize::new(0);

struct NativeStagingLayout {
    footprints: Box<[D3D12_PLACED_SUBRESOURCE_FOOTPRINT]>,
    num_rows: Box<[u32]>,
    row_sizes: Box<[u64]>,
    total_bytes: u64,
    mips: u32,
    slices: u32,
    #[allow(dead_code)]
    planes: u32,
}

fn compute_native_copyable_footprints(
    g: &device::NativeGpu,
    spec: &SgaImageSpec,
) -> Option<NativeStagingLayout> {
    let mut rd = spec.to_d3d12_resource_desc();
    rd.Flags = D3D12_RESOURCE_FLAG_NONE;
    rd.SampleDesc = DXGI_SAMPLE_DESC {
        Count: 1,
        Quality: 0,
    };
    let planes: u32 = if matches!(spec.format, 19 | 20 | 44 | 45) {
        2
    } else {
        1
    };
    let slices: u32 = if spec.dim == 4 {
        1
    } else {
        spec.depth_or_array.max(1) as u32
    };
    let mips: u32 = spec.mips.max(1) as u32;
    let total_subs = (planes.saturating_mul(slices).saturating_mul(mips)).max(1) as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); total_subs];
    let mut num_rows = vec![0u32; total_subs];
    let mut row_sizes = vec![0u64; total_subs];
    let mut total_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
            &rd,
            0,
            total_subs as u32,
            0,
            Some(footprints.as_mut_ptr()),
            Some(num_rows.as_mut_ptr()),
            Some(row_sizes.as_mut_ptr()),
            Some(&mut total_bytes),
        );
    }
    if total_bytes == 0 || total_bytes == u64::MAX {
        return None;
    }
    // `GetCopyableFootprints` omits trailing row padding on the final row of the final subresource;
    // round up to cover full `RowPitch * num_rows * Depth` so callers using `map_ctx+0x18` (`sub_bytes`)
    // can never overrun the persistent `UPLOAD` backing buffer.
    let mut padded_total = total_bytes;
    for si in 0..total_subs {
        let sub_span = u64::from(footprints[si].Footprint.RowPitch)
            .saturating_mul(u64::from(num_rows[si].max(1)))
            .saturating_mul(u64::from(footprints[si].Footprint.Depth.max(1)));
        padded_total = padded_total.max(footprints[si].Offset.saturating_add(sub_span));
    }
    Some(NativeStagingLayout {
        footprints: footprints.into_boxed_slice(),
        num_rows: num_rows.into_boxed_slice(),
        row_sizes: row_sizes.into_boxed_slice(),
        total_bytes: padded_total,
        mips,
        slices,
        planes,
    })
}

pub(crate) struct NativeImageMeta {
    img_obj: usize,
    res: ID3D12Resource,
    res_raw: usize,
    dim: u32,
    depth_or_array: u16,
    mips: u16,
    orig_format: u32,
    is_staging_buf: bool,
    staging_layout: Option<Box<NativeStagingLayout>>,
    mapped_cpu: u64,
    alloc_bytes: u64,
    cooked: Option<crate::tex_cooked::ImageCookedHandle>,
    init_state: u32,
    init_layout: i32,
    depth_companion: Option<DepthCompanion>,
    pub(crate) is_readback_staging: AtomicBool,
    pub(crate) readback_view: Mutex<Option<Arc<NativeReadbackView>>>,
    pub(crate) mapped_upload_backing: Mutex<Option<Arc<NativeMappedTexBacking>>>,
    backing_heap: Option<Arc<ID3D12Heap>>,
}
unsafe impl Send for NativeImageMeta {}
unsafe impl Sync for NativeImageMeta {}

impl NativeImageMeta {
    #[allow(clippy::too_many_arguments)]
    fn new(
        img_obj: usize,
        res: ID3D12Resource,
        dim: u32,
        depth_or_array: u16,
        mips: u16,
        orig_format: u32,
        is_staging_buf: bool,
        mapped_cpu: u64,
        alloc_bytes: u64,
        cooked: Option<crate::tex_cooked::ImageCookedHandle>,
        init_state: u32,
        init_layout: i32,
        depth_companion: Option<DepthCompanion>,
    ) -> Arc<Self> {
        let res_raw = res.as_raw() as usize;
        Arc::new(Self {
            img_obj,
            res,
            res_raw,
            dim,
            depth_or_array,
            mips,
            orig_format,
            is_staging_buf,
            staging_layout: None,
            mapped_cpu,
            alloc_bytes,
            cooked,
            init_state,
            init_layout,
            depth_companion,
            is_readback_staging: AtomicBool::new(false),
            readback_view: Mutex::new(None),
            mapped_upload_backing: Mutex::new(None),
            backing_heap: None,
        })
    }
}

struct NativeImageRegistry {
    /// Only populated for RPF placement-new `sga::Image` C++ structs inside `Pool1`, so if
    /// `pgStreamer` decommits an RPF page without invoking C++ dtors, its VRAM resource retires.
    /// Stores `(res_raw, Weak<NativeImageMeta>)` so `on_img_obj_decommit_batch` can upgrade to a
    /// strong `Arc` (holding a live `ID3D12Resource`) before calling `GetPrivateData`, eliminating
    /// any UAF race against concurrent `sga::Image::Destroy` / `retire_replaced`.
    placed_objs: std::collections::BTreeMap<u64, (usize, std::sync::Weak<NativeImageMeta>)>,
}

impl NativeImageRegistry {
    fn new() -> Self {
        Self {
            placed_objs: std::collections::BTreeMap::new(),
        }
    }
}

const META_PRIV_STRIPES: usize = 64;
static META_PRIV_LOCKS: [RwLock<()>; META_PRIV_STRIPES] =
    [const { RwLock::new(()) }; META_PRIV_STRIPES];

#[inline]
fn meta_priv_lock(res_raw: usize) -> &'static RwLock<()> {
    &META_PRIV_LOCKS[((res_raw >> 6) ^ (res_raw >> 12)) & (META_PRIV_STRIPES - 1)]
}

fn attach_meta_to_resource(meta: Arc<NativeImageMeta>) {
    let img_va = meta.img_obj as u64;
    let res_raw = meta.res_raw;
    let res = meta.res.clone();
    let weak = Arc::downgrade(&meta);
    let raw_meta_ptr = Arc::into_raw(meta) as usize;
    {
        let _g = meta_priv_lock(res_raw).write();
        let _ = unsafe {
            res.SetPrivateData(
                &NATIVE_IMG_META_GUID,
                std::mem::size_of::<usize>() as u32,
                Some((&raw_meta_ptr as *const usize).cast()),
            )
        };
    }
    if img_va != 0 && crate::vmem::is_in_streaming_pool_bitmap(img_va) {
        registry()
            .write()
            .placed_objs
            .insert(img_va, (res_raw, weak));
    }
}

#[inline]
fn meta_from_res(res_ptr: *mut c_void) -> Option<Arc<NativeImageMeta>> {
    if res_ptr.is_null() {
        return None;
    }
    let _g = meta_priv_lock(res_ptr as usize).read();
    let res = unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }?;
    let mut raw_meta_ptr: usize = 0;
    let mut sz = std::mem::size_of::<usize>() as u32;
    if unsafe {
        res.GetPrivateData(
            &NATIVE_IMG_META_GUID,
            &mut sz,
            Some((&mut raw_meta_ptr as *mut usize).cast()),
        )
    }
    .is_err()
        || sz != std::mem::size_of::<usize>() as u32
        || raw_meta_ptr == 0
    {
        return None;
    }
    let ptr = raw_meta_ptr as *const NativeImageMeta;
    unsafe {
        Arc::increment_strong_count(ptr);
        Some(Arc::from_raw(ptr))
    }
}

fn take_meta_from_res(res_ptr: *mut c_void) -> Option<Arc<NativeImageMeta>> {
    if res_ptr.is_null() {
        return None;
    }
    let meta = {
        let _g = meta_priv_lock(res_ptr as usize).write();
        let res = unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }?;
        let mut raw_meta_ptr: usize = 0;
        let mut sz = std::mem::size_of::<usize>() as u32;
        if unsafe {
            res.GetPrivateData(
                &NATIVE_IMG_META_GUID,
                &mut sz,
                Some((&mut raw_meta_ptr as *mut usize).cast()),
            )
        }
        .is_err()
            || sz != std::mem::size_of::<usize>() as u32
            || raw_meta_ptr == 0
        {
            return None;
        }
        let zero: usize = 0;
        let _ = unsafe {
            res.SetPrivateData(
                &NATIVE_IMG_META_GUID,
                std::mem::size_of::<usize>() as u32,
                Some((&zero as *const usize).cast()),
            )
        };
        unsafe { Arc::from_raw(raw_meta_ptr as *const NativeImageMeta) }
    };
    let img_va = meta.img_obj as u64;
    let res_raw = meta.res_raw;
    if img_va != 0 {
        let mut reg = registry().write();
        if reg.placed_objs.get(&img_va).map(|&(r, _)| r) == Some(res_raw) {
            reg.placed_objs.remove(&img_va);
        }
    }
    Some(meta)
}

struct InternalDsvHeap {
    _heap: ID3D12DescriptorHeap,
    cpu_start: usize,
    inc: u32,
    cursor: u32,
    cap: u32,
}
unsafe impl Send for InternalDsvHeap {}

static IMG_REGISTRY: OnceLock<RwLock<NativeImageRegistry>> = OnceLock::new();
static INTERNAL_DSV_HEAP: OnceLock<Option<Mutex<InternalDsvHeap>>> = OnceLock::new();

static CNT_IMG_GPU: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_SWAPCHAIN: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_STAGING: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_DEFERRED_RO: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_SPARSE_PASS: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_ENSURE: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_DESTROY: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_VRAM_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_IMG_STAGING_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_IMG_READBACK_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_IMG_MAPPED_UPLOAD_BYTES: AtomicU64 = AtomicU64::new(0);
static PEAK_IMG_MAPPED_UPLOAD_BYTES: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_MAPPED_BACKINGS: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_MAPPED_SUBRECT_COPIES: AtomicU64 = AtomicU64::new(0);
static CNT_IMG_MAPPED_FULL_COPIES: AtomicU64 = AtomicU64::new(0);

static DIAG_MAPPED_TEX: OnceLock<bool> = OnceLock::new();

#[inline]
fn diag_mapped_tex_enabled() -> bool {
    *DIAG_MAPPED_TEX.get_or_init(|| {
        std::env::var("GTA6_DIAG_MAPPED_TEX")
            .ok()
            .map_or(false, |v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

fn update_peak_atomic(peak: &AtomicU64, cur: u64) -> u64 {
    let mut prev = peak.load(Ordering::Relaxed);
    while cur > prev {
        match peak.compare_exchange_weak(prev, cur, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return cur,
            Err(actual) => prev = actual,
        }
    }
    prev
}
static READBACK_COPY_CALLS: AtomicU64 = AtomicU64::new(0);
static READBACK_COPY_BYTES: AtomicU64 = AtomicU64::new(0);
static READBACK_COPY_CALLS_LAST: AtomicU64 = AtomicU64::new(0);
static READBACK_COPY_BYTES_LAST: AtomicU64 = AtomicU64::new(0);
static READBACK_ITEM_BUFS: OnceLock<Mutex<FxHashMap<u64, Arc<NativeReadbackView>>>> =
    OnceLock::new();

fn readback_item_bufs() -> &'static Mutex<FxHashMap<u64, Arc<NativeReadbackView>>> {
    READBACK_ITEM_BUFS.get_or_init(|| Mutex::new(FxHashMap::default()))
}

#[inline]
pub fn note_readback_copy(bytes: u64) {
    READBACK_COPY_CALLS.fetch_add(1, Ordering::Relaxed);
    READBACK_COPY_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[inline]
pub fn readback_copy_stats(reset_delta: bool) -> (u64, u64, u64, u64) {
    let calls = READBACK_COPY_CALLS.load(Ordering::Relaxed);
    let bytes = READBACK_COPY_BYTES.load(Ordering::Relaxed);
    if reset_delta {
        let prev_c = READBACK_COPY_CALLS_LAST.swap(calls, Ordering::Relaxed);
        let prev_b = READBACK_COPY_BYTES_LAST.swap(bytes, Ordering::Relaxed);
        (
            calls,
            bytes,
            calls.saturating_sub(prev_c),
            bytes.saturating_sub(prev_b),
        )
    } else {
        let prev_c = READBACK_COPY_CALLS_LAST.load(Ordering::Relaxed);
        let prev_b = READBACK_COPY_BYTES_LAST.load(Ordering::Relaxed);
        (
            calls,
            bytes,
            calls.saturating_sub(prev_c),
            bytes.saturating_sub(prev_b),
        )
    }
}

#[inline]
pub fn mem_breakdown() -> (u64, u64) {
    (
        CNT_IMG_VRAM_BYTES.load(Ordering::Relaxed),
        LIVE_IMG_STAGING_BYTES
            .load(Ordering::Relaxed)
            .saturating_add(LIVE_IMG_READBACK_BYTES.load(Ordering::Relaxed))
            .saturating_add(LIVE_IMG_MAPPED_UPLOAD_BYTES.load(Ordering::Relaxed)),
    )
}

fn registry() -> &'static RwLock<NativeImageRegistry> {
    IMG_REGISTRY.get_or_init(|| RwLock::new(NativeImageRegistry::new()))
}

pub fn relaxed_castable_formats(pc_fmt: u32) -> Option<&'static [DXGI_FORMAT]> {
    static CAST_32: [DXGI_FORMAT; 19] = [
        DXGI_FORMAT(42),
        DXGI_FORMAT(41),
        DXGI_FORMAT(43),
        DXGI_FORMAT(67),
        DXGI_FORMAT(26),
        DXGI_FORMAT(28),
        DXGI_FORMAT(29),
        DXGI_FORMAT(30),
        DXGI_FORMAT(31),
        DXGI_FORMAT(32),
        DXGI_FORMAT(34),
        DXGI_FORMAT(35),
        DXGI_FORMAT(36),
        DXGI_FORMAT(37),
        DXGI_FORMAT(38),
        DXGI_FORMAT(24),
        DXGI_FORMAT(25),
        DXGI_FORMAT(87),
        DXGI_FORMAT(91),
    ];
    static CAST_64: [DXGI_FORMAT; 8] = [
        DXGI_FORMAT(10),
        DXGI_FORMAT(11),
        DXGI_FORMAT(12),
        DXGI_FORMAT(13),
        DXGI_FORMAT(14),
        DXGI_FORMAT(16),
        DXGI_FORMAT(17),
        DXGI_FORMAT(18),
    ];
    static CAST_16: [DXGI_FORMAT; 9] = [
        DXGI_FORMAT(49),
        DXGI_FORMAT(50),
        DXGI_FORMAT(51),
        DXGI_FORMAT(52),
        DXGI_FORMAT(54),
        DXGI_FORMAT(56),
        DXGI_FORMAT(57),
        DXGI_FORMAT(58),
        DXGI_FORMAT(59),
    ];
    static CAST_8: [DXGI_FORMAT; 4] = [
        DXGI_FORMAT(61),
        DXGI_FORMAT(62),
        DXGI_FORMAT(63),
        DXGI_FORMAT(64),
    ];
    static CAST_128: [DXGI_FORMAT; 3] = [DXGI_FORMAT(2), DXGI_FORMAT(3), DXGI_FORMAT(4)];
    static CAST_BC1: [DXGI_FORMAT; 2] = [DXGI_FORMAT(71), DXGI_FORMAT(72)];
    static CAST_BC2: [DXGI_FORMAT; 2] = [DXGI_FORMAT(74), DXGI_FORMAT(75)];
    static CAST_BC3: [DXGI_FORMAT; 2] = [DXGI_FORMAT(77), DXGI_FORMAT(78)];
    static CAST_BC4: [DXGI_FORMAT; 2] = [DXGI_FORMAT(80), DXGI_FORMAT(81)];
    static CAST_BC5: [DXGI_FORMAT; 2] = [DXGI_FORMAT(83), DXGI_FORMAT(84)];
    static CAST_BC6: [DXGI_FORMAT; 2] = [DXGI_FORMAT(95), DXGI_FORMAT(96)];
    static CAST_BC7: [DXGI_FORMAT; 2] = [DXGI_FORMAT(98), DXGI_FORMAT(99)];
    match pc_fmt {
        23..=39 | 41..=43 | 67 | 87 | 90 | 91 => Some(&CAST_32),
        9..=18 => Some(&CAST_64),
        48..=54 | 56..=59 => Some(&CAST_16),
        60..=64 => Some(&CAST_8),
        1..=4 => Some(&CAST_128),
        70..=72 => Some(&CAST_BC1),
        73..=75 => Some(&CAST_BC2),
        76..=78 => Some(&CAST_BC3),
        79..=81 => Some(&CAST_BC4),
        82..=84 => Some(&CAST_BC5),
        94..=96 => Some(&CAST_BC6),
        97..=99 => Some(&CAST_BC7),
        _ => None,
    }
}

pub fn formats_view_compatible(res_fmt: u32, view_fmt: u32) -> bool {
    if res_fmt == view_fmt || view_fmt == 0 {
        return true;
    }
    match res_fmt {
        1 => matches!(view_fmt, 2..=4),
        5 => matches!(view_fmt, 6..=8),
        9 => matches!(view_fmt, 10..=14),
        15 => matches!(view_fmt, 16..=18),
        19 => matches!(view_fmt, 20..=22),
        23 => matches!(view_fmt, 24..=25),
        27 => matches!(view_fmt, 28..=32),
        33 => matches!(view_fmt, 34..=38),
        39 => matches!(view_fmt, 40..=43),
        44 => matches!(view_fmt, 45..=47),
        48 => matches!(view_fmt, 49..=52),
        53 => matches!(view_fmt, 54..=59),
        60 => matches!(view_fmt, 61..=64),
        70 => matches!(view_fmt, 71..=72),
        73 => matches!(view_fmt, 74..=75),
        76 => matches!(view_fmt, 77..=78),
        79 => matches!(view_fmt, 80..=81),
        82 => matches!(view_fmt, 83..=84),
        90 => matches!(view_fmt, 87 | 91),
        92 => matches!(view_fmt, 88 | 93),
        94 => matches!(view_fmt, 95..=96),
        97 => matches!(view_fmt, 98..=99),
        _ => false,
    }
}

fn alloc_internal_dsv(
    g: &device::NativeGpu,
    res: &ID3D12Resource,
    fmt: DXGI_FORMAT,
    is_array: bool,
) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    let mtx = INTERNAL_DSV_HEAP
        .get_or_init(|| {
            let desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: 4096,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            };
            let heap: ID3D12DescriptorHeap = unsafe { g.device.CreateDescriptorHeap(&desc) }.ok()?;
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_desc_heap(
                    &g.device,
                    &heap,
                    crate::vram_ledger::Cat::DescHeap,
                );
            }
            let cpu_start = unsafe { heap.GetCPUDescriptorHandleForHeapStart().ptr };
            let inc = unsafe {
                g.device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV)
            };
            Some(Mutex::new(InternalDsvHeap {
                _heap: heap,
                cpu_start,
                inc,
                cursor: 0,
                cap: 4096,
            }))
        })
        .as_ref()?;
    let mut h = mtx.lock();
    if h.cursor >= h.cap {
        return None;
    }
    let slot = h.cursor;
    h.cursor += 1;
    let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: h.cpu_start + (slot as usize) * (h.inc as usize),
    };
    let dsv_desc = if is_array {
        D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
            Flags: D3D12_DSV_FLAG_NONE,
            Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_DSV {
                    MipSlice: 0,
                    FirstArraySlice: 0,
                    ArraySize: 1,
                },
            },
        }
    } else {
        D3D12_DEPTH_STENCIL_VIEW_DESC {
            Format: fmt,
            ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2D,
            Flags: D3D12_DSV_FLAG_NONE,
            Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_DSV { MipSlice: 0 },
            },
        }
    };
    unsafe { g.device.CreateDepthStencilView(res, Some(&dsv_desc), handle) };
    if crate::diag_shader_capture::enabled() {
        crate::diag_shader_capture::note_dsv_created(handle.ptr, res.as_raw() as usize, Some(dsv_desc));
    }
    Some(handle)
}

/// Uploads tightly-packed linear initial subresource data (`init_desc+0x00`) into a newly created
/// native `DEFAULT` texture via `tex_cooked::upload_linear_subresources` on `g.upload_queue`.
fn upload_initial_tex_data(g: &device::NativeGpu, meta: &Arc<NativeImageMeta>, init_src: u64) -> bool {
    if init_src == 0 {
        return false;
    }
    let rd = unsafe { meta.res.GetDesc() };
    let mips = meta.mips.max(1) as u32;
    let slices = if meta.dim == 4 {
        1u32
    } else {
        meta.depth_or_array.max(1) as u32
    };
    let total_subs = (mips * slices).max(1) as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); total_subs];
    let mut num_rows = vec![0u32; total_subs];
    let mut row_sizes = vec![0u64; total_subs];
    let mut total_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
            &rd,
            0,
            total_subs as u32,
            0,
            Some(footprints.as_mut_ptr()),
            Some(num_rows.as_mut_ptr()),
            Some(row_sizes.as_mut_ptr()),
            Some(&mut total_bytes),
        );
    }
    if total_bytes == 0 {
        return false;
    }
    crate::tex_cooked::upload_linear_subresources(
        g,
        &meta.res,
        meta.init_layout,
        meta.init_state,
        0,
        &footprints,
        total_bytes,
        |dst_base| {
            let mut src_off = 0usize;
            unsafe {
                let src_base = init_src as *const u8;
                for si in 0..total_subs {
                    let fp = &footprints[si];
                    let rows = num_rows[si] as usize;
                    let row_b = row_sizes[si] as usize;
                    let dst_pitch = fp.Footprint.RowPitch as usize;
                    let depth = fp.Footprint.Depth.max(1) as usize;
                    let slice_dst_stride = dst_pitch * rows;
                    for z in 0..depth {
                        for y in 0..rows {
                            let dst =
                                dst_base.add(fp.Offset as usize + z * slice_dst_stride + y * dst_pitch);
                            let src = src_base.add(src_off);
                            std::ptr::copy_nonoverlapping(src, dst, row_b);
                            src_off += row_b;
                        }
                    }
                }
            }
        },
    )
}

pub(crate) fn set_debug_name_for_res_ptr(res_ptr: *mut c_void, name: &str) {
    if let Some(m) = meta_from_res(res_ptr) {
        set_res_debug_name(&m.res, name);
    }
}

fn set_res_debug_name(res: &ID3D12Resource, name: &str) {
    let mut w: Vec<u16> = name.encode_utf16().collect();
    w.push(0);
    unsafe {
        let _ = res.SetName(windows_core::PCWSTR(w.as_ptr()));
    }
}

fn create_native_default_texture(
    g: &device::NativeGpu,
    spec: &SgaImageSpec,
    clear_opt: Option<D3D12_CLEAR_VALUE>,
    is_swapchain_rt: bool,
    raw_init_layout: i32,
) -> Option<(ID3D12Resource, u32, u32, i32, bool, u64)> {
    let nd = spec.to_d3d12_resource_desc();
    let nheap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let native_flags = nd.Flags.0 as u32;
    let is_ds = (nd.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0) != 0;
    let is_rt = (nd.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0) != 0;
    // `raw_init_layout` from patched `0x01f75ba0` is already a valid PC `D3D12_BARRIER_LAYOUT`;
    // transient resources pass UNDEFINED (-1), created in COMMON (0) to satisfy LayoutBefore=-1 or 0.
    let mut actual_layout = if raw_init_layout < 0 { 0 } else { raw_init_layout };
    let init_state = if is_ds {
        D3D12_RESOURCE_STATE_DEPTH_WRITE
    } else if is_rt {
        D3D12_RESOURCE_STATE_RENDER_TARGET
    } else {
        D3D12_RESOURCE_STATE_COMMON
    };
    let mut res_opt: Option<ID3D12Resource> = None;
    let mut actual_state = init_state.0 as u32;
    let mut relaxed_castable = false;

    if g.caps.enhanced_barriers_supported {
        if let Some(dev10) = g.device10.as_ref() {
            let castable_opt = if !is_swapchain_rt
                && !is_ds
                && nd.SampleDesc.Count <= 1
                && g.caps.relaxed_format_casting_supported
            {
                relaxed_castable_formats(nd.Format.0 as u32)
            } else {
                None
            };
            let nd1 = D3D12_RESOURCE_DESC1 {
                Dimension: nd.Dimension,
                Alignment: nd.Alignment,
                Width: nd.Width,
                Height: nd.Height,
                DepthOrArraySize: nd.DepthOrArraySize,
                MipLevels: nd.MipLevels,
                Format: nd.Format,
                SampleDesc: nd.SampleDesc,
                Layout: nd.Layout,
                Flags: nd.Flags,
                SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
            };
            let init_lay_d3d = D3D12_BARRIER_LAYOUT(actual_layout);
            let mut hr3 = unsafe {
                dev10.CreateCommittedResource3(
                    &nheap,
                    D3D12_HEAP_FLAG_NONE,
                    &nd1,
                    init_lay_d3d,
                    clear_opt.as_ref().map(|c| c as *const _),
                    None,
                    castable_opt,
                    &mut res_opt,
                )
            };
            if hr3.is_err() && clear_opt.is_some() {
                hr3 = unsafe {
                    dev10.CreateCommittedResource3(
                        &nheap,
                        D3D12_HEAP_FLAG_NONE,
                        &nd1,
                        init_lay_d3d,
                        None,
                        None,
                        castable_opt,
                        &mut res_opt,
                    )
                };
            }
            if hr3.is_err() && actual_layout != 0 {
                hr3 = unsafe {
                    dev10.CreateCommittedResource3(
                        &nheap,
                        D3D12_HEAP_FLAG_NONE,
                        &nd1,
                        D3D12_BARRIER_LAYOUT_COMMON,
                        None,
                        None,
                        castable_opt,
                        &mut res_opt,
                    )
                };
                if hr3.is_ok() && res_opt.is_some() {
                    actual_layout = 0;
                }
            }
            if hr3.is_ok() && res_opt.is_some() {
                relaxed_castable = castable_opt.is_some();
            }
        }
    }

    if res_opt.is_none() {
        let hr = unsafe {
            g.device.CreateCommittedResource(
                &nheap,
                D3D12_HEAP_FLAG_NONE,
                &nd,
                init_state,
                clear_opt.as_ref().map(|c| c as *const _),
                &mut res_opt,
            )
        };
        if hr.is_err() {
            actual_state = D3D12_RESOURCE_STATE_COMMON.0 as u32;
            actual_layout = 0;
            let hr2 = unsafe {
                g.device.CreateCommittedResource(
                    &nheap,
                    D3D12_HEAP_FLAG_NONE,
                    &nd,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut res_opt,
                )
            };
            if let Err(ref e2) = hr2 {
                safety::log_line(&format!(
                    "WARN: NativeImg CreateCommittedResource FAILED dim={} {}x{}x{} mips={} fmt={}->{} flags={:#x} hr={e2:?}",
                    spec.dim,
                    spec.width,
                    spec.height,
                    spec.depth_or_array,
                    spec.mips,
                    spec.format,
                    nd.Format.0,
                    nd.Flags.0
                ));
                let code = e2.code().0 as u32;
                if matches!(code, 0x887A_0005 | 0x887A_0006 | 0x887A_0007) {
                    safety::trip_device_removed(code as i32, "img_create_committed");
                }
                return None;
            }
        }
    }

    let res = res_opt?;
    if g.debug_enabled {
        let label = format!(
            "Img_{}x{}x{}_m{}_f{}_fl{:#x}_lay{}",
            nd.Width, nd.Height, nd.DepthOrArraySize, nd.MipLevels, nd.Format.0, nd.Flags.0, actual_layout
        );
        set_res_debug_name(&res, &label);
    }
    if crate::diag_ar::prio_enabled() {
        crate::diag_ar::maybe_prio(&g.device, &res, &nheap, nd.Flags);
    }
    if crate::vram_ledger::enabled() {
        let cat = if is_rt
            || is_ds
            || (nd.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0) != 0
        {
            crate::vram_ledger::Cat::ImgRtDsUav
        } else {
            crate::vram_ledger::Cat::ImgDefault
        };
        crate::vram_ledger::track_resource(&g.device, &res, cat);
    }
    let ai = unsafe { g.device.GetResourceAllocationInfo(0, &[nd]) };
    let vram_bytes = ai.SizeInBytes;
    CNT_IMG_VRAM_BYTES.fetch_add(vram_bytes, Ordering::Relaxed);
    note_scene_render_target(
        is_ds,
        is_rt,
        is_swapchain_rt,
        nd.Width as u32,
        nd.Height,
        nd.DepthOrArraySize,
        nd.MipLevels,
        nd.Format.0,
        native_flags,
    );
    Some((
        res,
        native_flags,
        actual_state,
        actual_layout,
        relaxed_castable,
        vram_bytes,
    ))
}

#[derive(Default)]
struct SceneTargetsTracker {
    seen: FxHashSet<(u8, u32, u32, u16, u16, i32)>,
    depth_by_dim: FxHashMap<(u32, u32), (u32, Vec<i32>)>,
    color_by_dim: FxHashMap<(u32, u32), (u32, Vec<i32>)>,
}

static SCENE_TARGETS_TRACKER: OnceLock<Mutex<SceneTargetsTracker>> = OnceLock::new();

fn note_scene_render_target(
    is_ds: bool,
    is_rt: bool,
    is_swapchain_rt: bool,
    w: u32,
    h: u32,
    slices: u16,
    mips: u16,
    d3d_fmt: i32,
    native_flags: u32,
) {
    if (!is_ds && !is_rt) || w < 640 || h < 360 || w == h {
        return;
    }
    let (kind, tag) = if is_ds {
        (0u8, "3D_DEPTH")
    } else if is_swapchain_rt {
        (2u8, "SWAP_RT")
    } else {
        (1u8, "3D_COLOR_RT")
    };
    let mtx = SCENE_TARGETS_TRACKER.get_or_init(|| Mutex::new(SceneTargetsTracker::default()));
    let mut tr = mtx.lock();
    if is_ds && slices == 1 && mips == 1 {
        let entry = tr.depth_by_dim.entry((w, h)).or_insert_with(|| (0, Vec::new()));
        entry.0 += 1;
        if !entry.1.contains(&d3d_fmt) {
            entry.1.push(d3d_fmt);
            entry.1.sort_unstable();
        }
    } else if is_rt && !is_swapchain_rt && slices == 1 && mips == 1 {
        let entry = tr.color_by_dim.entry((w, h)).or_insert_with(|| (0, Vec::new()));
        entry.0 += 1;
        if !entry.1.contains(&d3d_fmt) {
            entry.1.push(d3d_fmt);
            entry.1.sort_unstable();
        }
    }
    let is_new = tr.seen.insert((kind, w, h, slices, mips, d3d_fmt));
    drop(tr);
    if is_new {
        let frame = crate::present::current_frame();
        safety::log_line(&format!(
            "NativeSceneTarget[{tag}]: created {w}x{h}x{slices} mips={mips} d3d_fmt={d3d_fmt} flags={native_flags:#x} frame=#{frame}"
        ));
    }
}

pub fn scene_targets_for_dim(w: u32, h: u32) -> ((u32, Vec<i32>), (u32, Vec<i32>)) {
    let Some(mtx) = SCENE_TARGETS_TRACKER.get() else {
        return ((0, Vec::new()), (0, Vec::new()));
    };
    let tr = mtx.lock();
    let d = tr.depth_by_dim.get(&(w, h)).cloned().unwrap_or((0, Vec::new()));
    let c = tr.color_by_dim.get(&(w, h)).cloned().unwrap_or((0, Vec::new()));
    (d, c)
}

unsafe fn extract_clear_value(img: *const u8, usage_flags: u16, spec: &SgaImageSpec) -> Option<D3D12_CLEAR_VALUE> {
    let is_rt = (usage_flags & 0x20) != 0;
    let is_ds = (usage_flags & 0x40) != 0;
    if !is_rt && !is_ds {
        return None;
    }
    let pool_id = unsafe { *(img.add(0x12) as *const u16) } as usize;
    if pool_id == 0 {
        return None;
    }
    let table = unsafe { *((exe_base() + RVA_POOL_TABLE) as *const *const *const u8) };
    if table.is_null() {
        return None;
    }
    let pool_entry = unsafe { *table.add(pool_id - 1) };
    if pool_entry.is_null() {
        return None;
    }
    let sub_idx = unsafe { *(pool_entry.add(0x80) as *const u16) } as usize;
    let off = sub_idx * 96 + 0x84;
    let orig_fmt = unsafe { *(img.add(0x3f) as *const u8) } as u32;
    let cv_fmt = if is_ds {
        match orig_fmt {
            44 | 45 => 45,
            19 | 20 => 20,
            39 | 40 => 40,
            53 | 55 => 55,
            _ => orig_fmt,
        }
    } else if spec.format == 0 {
        orig_fmt
    } else {
        spec.format
    };
    if is_rt {
        let mut color = [0.0f32; 4];
        unsafe {
            std::ptr::copy_nonoverlapping(
                pool_entry.add(off) as *const f32,
                color.as_mut_ptr(),
                4,
            );
        }
        Some(D3D12_CLEAR_VALUE {
            Format: DXGI_FORMAT(cv_fmt as i32),
            Anonymous: D3D12_CLEAR_VALUE_0 { Color: color },
        })
    } else {
        let depth = unsafe { *(pool_entry.add(off) as *const f32) };
        let stencil = unsafe { *pool_entry.add(off + 4) };
        Some(D3D12_CLEAR_VALUE {
            Format: DXGI_FORMAT(cv_fmt as i32),
            Anonymous: D3D12_CLEAR_VALUE_0 {
                DepthStencil: D3D12_DEPTH_STENCIL_VALUE {
                    Depth: depth,
                    Stencil: stencil,
                },
            },
        })
    }
}

fn log_img_stats_periodic() {
    let total = CNT_IMG_GPU.load(Ordering::Relaxed)
        + CNT_IMG_STAGING.load(Ordering::Relaxed)
        + CNT_IMG_SWAPCHAIN.load(Ordering::Relaxed);
    if total == 64 || total == 256 || total == 600 {
        safety::log_line(&format!(
            "NativeImg stats@{total}: gpu={} sc={} stg={} defRO={} sparse={} ensure={} dtor={} vram={:.1} MiB",
            CNT_IMG_GPU.load(Ordering::Relaxed),
            CNT_IMG_SWAPCHAIN.load(Ordering::Relaxed),
            CNT_IMG_STAGING.load(Ordering::Relaxed),
            CNT_IMG_DEFERRED_RO.load(Ordering::Relaxed),
            CNT_IMG_SPARSE_PASS.load(Ordering::Relaxed),
            CNT_IMG_ENSURE.load(Ordering::Relaxed),
            CNT_IMG_DESTROY.load(Ordering::Relaxed),
            CNT_IMG_VRAM_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
        ));
    }
}

fn create_companion_uav_texture(
    g: &device::NativeGpu,
    width: u64,
    height: u32,
    depth_or_array: u16,
    mips: u16,
    res_fmt: u32,
) -> Option<(ID3D12Resource, u64)> {
    let cdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: width.max(1),
        Height: height.max(1),
        DepthOrArraySize: depth_or_array.max(1),
        MipLevels: mips.max(1),
        Format: DXGI_FORMAT(res_fmt as i32),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
    };
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut r: Option<ID3D12Resource> = None;
    let created = if g.caps.enhanced_barriers_supported {
        if let Some(dev10) = g.device10.as_ref() {
            let cdesc1 = D3D12_RESOURCE_DESC1 {
                Dimension: cdesc.Dimension,
                Alignment: cdesc.Alignment,
                Width: cdesc.Width,
                Height: cdesc.Height,
                DepthOrArraySize: cdesc.DepthOrArraySize,
                MipLevels: cdesc.MipLevels,
                Format: cdesc.Format,
                SampleDesc: cdesc.SampleDesc,
                Layout: cdesc.Layout,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
                    | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
                SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
            };
            unsafe {
                dev10.CreateCommittedResource3(
                    &hp,
                    D3D12_HEAP_FLAG_NONE,
                    &cdesc1,
                    D3D12_BARRIER_LAYOUT_COMMON,
                    None,
                    None,
                    None,
                    &mut r,
                )
            }
            .is_ok()
                && r.is_some()
        } else {
            false
        }
    } else {
        false
    };
    if !created
        && unsafe {
            g.device.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &cdesc,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                None,
                &mut r,
            )
        }
        .is_err()
    {
        return None;
    }
    let r = r?;
    if crate::diag_ar::prio_enabled() {
        crate::diag_ar::maybe_prio(&g.device, &r, &hp, cdesc.Flags);
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(&g.device, &r, crate::vram_ledger::Cat::ImgCompanion);
    }
    let ai = unsafe { g.device.GetResourceAllocationInfo(0, &[cdesc]) };
    Some((r, ai.SizeInBytes))
}

/// R38 Plan B (`R2-07` / `OI-009`): strictly scoped upfront `DepthCompanion` creation ONLY for
/// T1 (`[0x08d41f58]` at `0x00cd17b7`). Zero `StencilCompanion`. Any non-T1 `DSV | UAV`
/// (`flags & 6 == 6`) texture creation panics immediately so no forgotten target can silently
/// allocate a companion.
fn create_t1_depth_companion(
    g: &device::NativeGpu,
    primary_res: &ID3D12Resource,
    spec: &SgaImageSpec,
    img_obj: usize,
) -> (Option<DepthCompanion>, u64) {
    if (spec.raw_flags & 0x6) != 0x6 {
        return (None, 0);
    }
    let is_t1 = IN_T1_DEPTH_CREATE.with(|c| c.get())
        || (img_obj != 0 && T1_DEPTH_IMG_OBJ.load(Ordering::Acquire) == img_obj);
    if !is_t1 {
        let msg = format!(
            "FATAL: Non-T1 DSV|UAV (flags&6==6) texture creation forbidden! \
             img={img_obj:#x} dim={} {}x{}x{} mips={} fmt={} samples={} usage={:#x} raw_flags={:#x}",
            spec.dim,
            spec.width,
            spec.height,
            spec.depth_or_array,
            spec.mips,
            spec.format,
            spec.samples,
            spec.usage_flags,
            spec.raw_flags,
        );
        safety::log_line(&msg);
        panic!("{msg}");
    }
    if spec.dim != 3 || spec.samples > 1 {
        return (None, 0);
    }
    let dsv_fmt = match spec.format {
        44 | 45 => 45u32,
        53 | 55 => 55u32,
        other => {
            let msg = format!(
                "FATAL: Unexpected T1 DSV|UAV format={other} (expected D16/D16_S8 -> 44/45/53/55)"
            );
            safety::log_line(&msg);
            panic!("{msg}");
        }
    };
    let comp_res_fmt = 53u32; // R16_TYPELESS -> R16_UNORM (56)
    let default_view_fmt = 56u32;
    let mut extra_vram = 0u64;
    let depth_comp = create_companion_uav_texture(
        g,
        spec.width as u64,
        spec.height,
        spec.depth_or_array,
        spec.mips,
        comp_res_fmt,
    )
    .and_then(|(cres, cbytes)| {
        let writable_dsv = alloc_internal_dsv(
            g,
            primary_res,
            DXGI_FORMAT(dsv_fmt as i32),
            spec.depth_or_array > 1,
        )?;
        extra_vram = extra_vram.saturating_add(cbytes);
        if g.debug_enabled {
            set_res_debug_name(primary_res, &format!("T1_Depth_{}x{}_f{dsv_fmt}", spec.width, spec.height));
            set_res_debug_name(&cres, &format!("T1_DepthComp_{}x{}_f{comp_res_fmt}", spec.width, spec.height));
        }
        Some(DepthCompanion {
            res: cres,
            res_fmt: comp_res_fmt,
            uav_view_fmt: AtomicU32::new(default_view_fmt),
            writable_dsv,
            dsv_fmt,
            width: spec.width.max(1),
            height: spec.height.max(1),
        })
    });
    if extra_vram > 0 {
        CNT_IMG_VRAM_BYTES.fetch_add(extra_vram, Ordering::Relaxed);
    }
    safety::log_line(&format!(
        "[R38_T1_PLAN_B] T1 DepthCompanion allocated: {}x{} dsv_fmt={dsv_fmt} comp_fmt={comp_res_fmt} vram={} KiB (zero StencilCompanion)",
        spec.width,
        spec.height,
        extra_vram / 1024
    ));
    (depth_comp, extra_vram)
}

struct T1DepthCreateGuard(bool);
impl Drop for T1DepthCreateGuard {
    fn drop(&mut self) {
        IN_T1_DEPTH_CREATE.with(|c| c.set(self.0));
    }
}

/// Build-time wrapper for `0x00cd17b7` (`call 0x01d962a0`, T1 `[0x08d41f58]`):
/// 1. Opens `IN_T1_DEPTH_CREATE` strictly around T1's `CreateDepthTarget` call (Plan B depth plane).
/// 2. Creates/updates an independent native `R8_UINT (RTV | SRV | UAV)` `sga::RenderTarget`
///    (`T1_STENCIL_RT`, zero DSV, zero `StencilCompanion`) for `[0x08d41f70]` UAV / `[0x08d41f78]` SRV.
pub unsafe fn t1_create_depth_and_stencil(
    rg_id: u32,
    name: u64,
    existing_rt: *mut u8,
    desc: *const u8,
    clear_val: *const c_void,
    usage: u32,
) -> *mut u8 {
    let base = exe_base();
    let create_dt: unsafe extern "C" fn(u32, u64, *mut u8, *const u8, *const c_void, u32) -> *mut u8 =
        unsafe { std::mem::transmute(base + 0x01d9_62a0) };
    let t1_rt = {
        let prev = IN_T1_DEPTH_CREATE.with(|c| c.replace(true));
        let _guard = T1DepthCreateGuard(prev);
        unsafe { create_dt(rg_id, name, existing_rt, desc, clear_val, usage) }
    };
    let t1_img = if t1_rt.is_null() {
        0usize
    } else {
        unsafe { *(t1_rt.add(0x08) as *const *mut u8) as usize }
    };
    T1_DEPTH_IMG_OBJ.store(t1_img, Ordering::Release);
    if !desc.is_null() {
        let mut stencil_desc = [0u8; 16];
        unsafe {
            std::ptr::copy_nonoverlapping(desc, stencil_desc.as_mut_ptr(), 16);
        }
        stencil_desc[7] = 62; // DXGI_FORMAT_R8_UINT
        stencil_desc[0x0b] &= 0xfe;
        stencil_desc[0x0c] &= 0xfe;
        stencil_desc[0x0d] |= 0x10; // UAV bit
        let prev_stencil = T1_STENCIL_RT.load(Ordering::Acquire) as *mut u8;
        let null_name: u64 = 0;
        let zero_clear: [u32; 4] = [0; 4];
        let create_rt: unsafe extern "C" fn(
            u32,
            *const u64,
            *mut u8,
            *const u8,
            *const [u32; 4],
            u8,
            u64,
            u32,
            u8,
            u64,
        ) -> *mut u8 = unsafe { std::mem::transmute(base + 0x00cc_2520) };
        let stencil_rt = unsafe {
            create_rt(
                0,
                &null_name,
                prev_stencil,
                stencil_desc.as_ptr(),
                &zero_clear,
                1,
                0,
                0x88, // SRV | UAV (0x00cc2780 ORs 0x20 RTV -> pure native R8_UINT RTV|SRV|UAV, no DSV)
                0,
                0,
            )
        };
        assert!(!stencil_rt.is_null(), "R38 T1 native R8_UINT stencil RT creation failed");
        T1_STENCIL_RT.store(stencil_rt as usize, Ordering::Release);
        let simg = unsafe { *(stencil_rt.add(0x08) as *const *mut u8) };
        let pool_id = if simg.is_null() {
            0
        } else {
            unsafe { *(simg.add(0x12) as *const u16) }
        };
        let init_lay = if simg.is_null() {
            0
        } else {
            let rp = unsafe { *(simg.add(0x20) as *const *mut c_void) };
            meta_from_res(rp).map_or(0, |m| {
                if device::gpu().is_some_and(|g| g.debug_enabled) {
                    set_res_debug_name(&m.res, "T1_Stencil_R8_UINT");
                }
                m.init_layout
            })
        };
        T1_STENCIL_CUR_LAY.store(init_lay, Ordering::Release);
        let w = u16::from_le_bytes([stencil_desc[0], stencil_desc[1]]);
        let h = u16::from_le_bytes([stencil_desc[2], stencil_desc[3]]);
        safety::log_line(&format!(
            "[T1_STENCIL_NATIVE] created R8_UINT RT={stencil_rt:p} img={simg:p} {w}x{h} pool_id={pool_id} init_lay={init_lay} (t1_depth_img={t1_img:#x})"
        ));
    }
    t1_rt
}

/// Build-time wrapper for `0x00cd1802` (`call 0x01ce8b90`, `[0x08d41f78]` T1 Stencil SRV):
/// binds directly to `T1_STENCIL_RT` (`R8_UINT`, plane 0) with RAGE native `Shader4ComponentMapping`
/// `(FORCE_0, R, FORCE_0, FORCE_1)` (`0x1B04`, encoded via `0x0220 ^ 0x1924` in `0x0501f530`)
/// so SR/GI shaders reading `.g` receive the `R8_UINT` stencil byte with zero runtime swizzle patch.
pub unsafe fn t1_create_stencil_srv(
    _t1_rt: *mut u8,
    desc: *const u8,
    existing: *mut u8,
) -> *mut u8 {
    let stencil_rt = T1_STENCIL_RT.load(Ordering::Acquire) as *mut u8;
    assert!(!stencil_rt.is_null() && !desc.is_null(), "t1_create_stencil_srv without T1_STENCIL_RT");
    let mut local = [0u8; 32];
    unsafe {
        std::ptr::copy_nonoverlapping(desc, local.as_mut_ptr(), 32);
        // `0x0501f58c..0x0501f5a0`: `r9d = (ecx & !0x1000) ^ 0x1924`.
        // `0x0220 ^ 0x1924 = 0x1B04` = D3D12_ENCODE_SHADER_4_COMPONENT_MAPPING(4, 0, 4, 5).
        *(local.as_mut_ptr() as *mut u32) = 0x0220;
        local[0x18] = 0; // plane 0
        local[0x1a] = 62; // DXGI_FORMAT_R8_UINT
    }
    let init_srv: unsafe extern "C" fn(*mut u8, *const u8, *mut u8) -> *mut u8 =
        unsafe { std::mem::transmute(exe_base() + 0x01ce_8b90) };
    unsafe { init_srv(stencil_rt, local.as_ptr(), existing) }
}

/// Build-time wrapper for `0x00cd1895` (`call 0x01647200`, `[0x08d41f70]` T1 Stencil UAV):
/// binds directly to `T1_STENCIL_RT` (`R8_UINT`, plane 0, zero `StencilCompanion`).
pub unsafe fn t1_create_stencil_uav(
    _t1_rt: *mut u8,
    desc: *const u8,
    existing: *mut u8,
) -> *mut u8 {
    let stencil_rt = T1_STENCIL_RT.load(Ordering::Acquire) as *mut u8;
    assert!(!stencil_rt.is_null() && !desc.is_null(), "t1_create_stencil_uav without T1_STENCIL_RT");
    let mut local = [0u8; 32];
    unsafe {
        std::ptr::copy_nonoverlapping(desc, local.as_mut_ptr(), 32);
        local[0x18] = 0; // plane 0
        local[0x1a] = 62; // DXGI_FORMAT_R8_UINT
    }
    let init_uav: unsafe extern "C" fn(*mut u8, *const u8, *mut u8) -> *mut u8 =
        unsafe { std::mem::transmute(exe_base() + 0x0164_7200) };
    unsafe { init_uav(stencil_rt, local.as_ptr(), existing) }
}

/// Build-time wrapper for `0x035d5778` (`call 0x0529c130`, destroy T1 `[0x08d41f58]`):
/// destroys both `T1_RT` and the companion-free standalone native `T1_STENCIL_RT`.
pub unsafe fn t1_destroy_rt(t1_rt: *mut u8) {
    T1_DEPTH_IMG_OBJ.store(0, Ordering::Release);
    let destroy_rt: unsafe extern "C" fn(*mut u8) =
        unsafe { std::mem::transmute(exe_base() + 0x0529_c130) };
    if !t1_rt.is_null() {
        unsafe { destroy_rt(t1_rt) };
    }
    let old = T1_STENCIL_RT.swap(0, Ordering::AcqRel);
    if old != 0 {
        unsafe { destroy_rt(old as *mut u8) };
    }
}

/// Returns `(sga::Image*, &T1_STENCIL_CUR_LAY)` for the standalone native `R8_UINT` T1 stencil RT.
#[inline]
pub fn t1_stencil_img_and_lay() -> Option<(*mut u8, &'static AtomicI32)> {
    let rt = T1_STENCIL_RT.load(Ordering::Acquire) as *mut u8;
    if rt.is_null() {
        return None;
    }
    let img = unsafe { *(rt.add(0x08) as *const *mut u8) };
    (!img.is_null()).then_some((img, &T1_STENCIL_CUR_LAY))
}

/// Replaces `0x0193de10` (`sga::Image::Init(img, init_desc) -> bool`).
pub extern "C" fn img_init(img: *mut u8, init_desc: *const u8) -> u8 {
    if img.is_null() {
        return 0;
    }
    let Some(g) = device::gpu() else {
        safety::log_line("FATAL: img_init called before NativeGpu init");
        return 0;
    };
    let t_stutter = crate::stutter::io_tex_enabled().then(std::time::Instant::now);

    let usage_flags = unsafe { *(img.add(0x0e) as *const u16) };
    let mem_flags = unsafe { *(img.add(0x10) as *const u16) };
    let cpu_access = ((mem_flags >> 3) & 3) as u8; // 0=GPU, 1=WRITE, 2=READ, 3=RW

    // Preamble matching 0x0193de2b..0x0193de73
    if !init_desc.is_null() {
        let ext_ptr = unsafe { *(init_desc.add(0x10) as *const u64) };
        let ext_sz = unsafe { *(init_desc.add(0x18) as *const u64) };
        let init_18 = if ext_ptr != 0 && ext_sz != 0 && (mem_flags & 0x10) != 0 {
            ext_ptr
        } else {
            0
        };
        unsafe { *(img.add(0x18) as *mut u64) = init_18 };
        // Case 1: Wrap existing resource ([init_desc + 0x20] != 0)
        let wrap_flag = unsafe { *(init_desc.add(0x20) as *const u32) };
        if wrap_flag != 0 {
            unsafe {
                *(img.add(0x20) as *mut u64) = ext_ptr;
                let wrap_fn: extern "C" fn(*mut u8, u16) =
                    std::mem::transmute(exe_base() + RVA_IMG_WRAP_INIT);
                wrap_fn(img, 0x116);
            }
            return 1;
        }
    } else {
        unsafe { *(img.add(0x18) as *mut u64) = 0 };
    }

    // Case 2: Linear texture staging buffer ((u == 0x100 || u & 0x200) && cpu_access in 1..=2)
    // Uses native PC `ID3D12Device::GetCopyableFootprints` at creation time (zero Xbox layout math).
    if (usage_flags == 0x100 || (usage_flags & 0x200) != 0) && (cpu_access == 1 || cpu_access == 2) {
        let spec = unsafe { SgaImageSpec::from_raw(img.add(0x38), usage_flags as u32) };
        let Some(staging_layout) = compute_native_copyable_footprints(g, &spec) else {
            return 0;
        };
        let linear_sz = staging_layout.total_bytes.max(256);
        let is_rb = cpu_access == 2;
        let (ht, init_st) = if is_rb {
            (D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST)
        } else {
            (D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ)
        };
        let bdesc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: linear_sz,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let hp = D3D12_HEAP_PROPERTIES {
            Type: ht,
            ..Default::default()
        };
        let mut res_opt: Option<ID3D12Resource> = None;
        if unsafe {
            g.device.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &bdesc,
                init_st,
                None,
                &mut res_opt,
            )
        }
        .is_err()
        {
            return 0;
        }
        let Some(res) = res_opt else { return 0 };
        if crate::diag_ar::prio_enabled() {
            crate::diag_ar::maybe_prio(&g.device, &res, &hp, bdesc.Flags);
        }
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::ImgInit);
        }
        let mut mp: *mut c_void = std::ptr::null_mut();
        if unsafe { res.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
            return 0;
        }
        if is_rb {
            unsafe {
                std::ptr::write_bytes(mp as *mut u8, 0, linear_sz as usize);
            }
        }
        let res_for_rage = res.clone().into_raw();
        let mut meta = NativeImageMeta::new(
            img as usize,
            res,
            spec.dim,
            spec.depth_or_array.max(1),
            spec.mips.max(1),
            spec.format,
            true,
            mp as u64,
            linear_sz,
            None,
            init_st.0 as u32,
            0,
            None,
        );
        if let Some(m) = Arc::get_mut(&mut meta) {
            m.staging_layout = Some(Box::new(staging_layout));
        }
        if is_rb {
            meta.is_readback_staging.store(true, Ordering::Release);
        }
        attach_meta_to_resource(meta);
        unsafe {
            *(img.add(0x20) as *mut *mut c_void) = res_for_rage;
        }
        CNT_IMG_STAGING.fetch_add(1, Ordering::Relaxed);
        LIVE_IMG_STAGING_BYTES.fetch_add(linear_sz, Ordering::Relaxed);
        if let Some(t0) = t_stutter {
            crate::stutter::note_new_img(t0.elapsed().as_micros() as u64);
        }
        log_img_stats_periodic();
        return 1;
    }

    let flags_44 = unsafe { *(img.add(0x44) as *const u8) };

    // Case 4 (evaluated BEFORE Case 3 so `SW_64KB_D` `.ttpf` streaming textures carrying
    // `flags_44 = 0x50 (0x40 | 0x10)` materialize & upload their offline-cooked PC-linear mips
    // instead of creating unmapped empty `CreateReservedResource2` placeholders!):
    // Deferred RO / PC-cooked RPF9 & `.ttpf` texture (matches 0x0193deac..0x0193df54).
    let pool_id = unsafe { *(img.add(0x12) as *const u16) };
    let pool_cnt = unsafe { *((exe_base() + RVA_POOL_COUNT) as *const u16) };
    let in_rg_pool = pool_id.wrapping_sub(1) < pool_cnt;
    let is_srv = (usage_flags & 0x08) != 0;
    if is_srv && !in_rg_pool && !init_desc.is_null() && cpu_access == 0 {
        let ext_ptr = unsafe { *(init_desc.add(0x10) as *const u64) };
        if ext_ptr != 0 {
            unsafe {
                *(img.add(0x18) as *mut u64) = ext_ptr;
                *(img.add(0x20) as *mut u64) = 0;
            }
            CNT_IMG_DEFERRED_RO.fetch_add(1, Ordering::Relaxed);
            let is_ttpf_stream = (flags_44 & 0x40) != 0 && (flags_44 & 0x80) == 0;
            let ready_now = !is_ttpf_stream && crate::tex_cooked::pool1_or_full_len(ext_ptr, 64) >= 64;
            if ready_now {
                let _ = materialize_cooked_on_image(img, 0, false);
            }
            return 1;
        }
    }

    // Case 3: Non-streaming engine sparse / tiled textures (flags_44 & 0x10) -> native CreateReservedResource
    if (flags_44 & 0x10) != 0 {
        CNT_IMG_SPARSE_PASS.fetch_add(1, Ordering::Relaxed);
        let spec = unsafe { SgaImageSpec::from_raw(img.add(0x38), usage_flags as u32) };
        let mut rdesc = spec.to_d3d12_resource_desc();
        rdesc.Layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE;
        unsafe {
            let mut a = *(img.add(0x18) as *const u64);
            if a == 0 {
                let w0c = *(img.add(0x0c) as *const u16);
                *(img.add(0x0c) as *mut u16) = (w0c & 0xf000) | 0x400;
                if init_desc.is_null() {
                    return 0;
                }
                a = *(init_desc.add(0x10) as *const u64);
                *(img.add(0x18) as *mut u64) = a;
                let mut sz = *(init_desc.add(0x18) as *const u64);
                if sz == 0 {
                    sz = g
                        .device
                        .GetResourceAllocationInfo(0, std::slice::from_ref(&rdesc))
                        .SizeInBytes;
                }
                *(img.add(0x08) as *mut u32) = (sz >> 10) as u32;
            }
        }
        let mut res_opt: Option<ID3D12Resource> = None;
        let can_sparse = rdesc.SampleDesc.Count <= 1
            && !(g.caps.tiled_resources_tier < 4 && rdesc.DepthOrArraySize > 1);
        let sparse_init_lay = 6i32; // RAGE 0x0193dfd4: mov r9d, 6 (D3D12_BARRIER_LAYOUT_SHADER_RESOURCE)
        let mut created_sparse_lay = 0i32;
        if can_sparse {
            if g.caps.enhanced_barriers_supported {
                if let Some(dev10) = g.device10.as_ref() {
                    if unsafe {
                        dev10.CreateReservedResource2(
                            &rdesc,
                            D3D12_BARRIER_LAYOUT_SHADER_RESOURCE,
                            None,
                            None,
                            None,
                            &mut res_opt,
                        )
                    }
                    .is_ok()
                        && res_opt.is_some()
                    {
                        created_sparse_lay = sparse_init_lay;
                    }
                }
            }
            if res_opt.is_none()
                && unsafe {
                    g.device.CreateReservedResource(
                        &rdesc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut res_opt,
                    )
                }
                .is_ok()
                && res_opt.is_some()
            {
                created_sparse_lay = 0;
            }
        }
        let (res, _native_flags, init_state, init_layout, _, vram_bytes) =
            if let Some(r) = res_opt {
                (
                    r,
                    rdesc.Flags.0 as u32,
                    0u32,
                    created_sparse_lay,
                    false,
                    0u64,
                )
            } else if let Some(tup) =
                create_native_default_texture(g, &spec, None, false, sparse_init_lay)
            {
                tup
            } else {
                return 0;
            };
        let res_for_rage = res.clone().into_raw();
        let meta = NativeImageMeta::new(
            img as usize,
            res,
            spec.dim,
            spec.depth_or_array.max(1),
            spec.mips.max(1),
            spec.format,
            false,
            0,
            vram_bytes,
            None,
            init_state,
            init_layout,
            None,
        );
        attach_meta_to_resource(meta);
        unsafe {
            *(img.add(0x20) as *mut *mut c_void) = res_for_rage;
        }
        if let Some(t0) = t_stutter {
            crate::stutter::note_new_img(t0.elapsed().as_micros() as u64);
        }
        return 1;
    }

    // Determine transient render-graph aliasing flag (matches 0x0193e02b..0x0193e055)
    let mut is_transient: u8 = 0;
    if (mem_flags & 4) == 0 {
        let mut node = unsafe { *(img.add(0x30) as *const *const u64) };
        while !node.is_null() {
            let val = unsafe { *node };
            if (val & 7) == 2 {
                let b11 = unsafe { *((node as *const u8).add(0x11)) };
                is_transient = u8::from(b11 != 0xff);
                break;
            }
            node = (val & !7u64) as *const u64;
        }
    }

    let spec = unsafe { SgaImageSpec::from_raw(img.add(0x38), usage_flags as u32) };
    let clear_opt = unsafe { extract_clear_value(img, usage_flags, &spec) };
    let is_swapchain_rt = (flags_44 & 0x08) != 0;

    let (init_src, ext_ptr) = if !init_desc.is_null() && !is_swapchain_rt {
        (
            unsafe { *(init_desc as *const u64) },
            unsafe { *(init_desc.add(0x10) as *const u64) },
        )
    } else {
        (0, 0)
    };

    // Compute exact RAGE initial D3D12_BARRIER_LAYOUT (matches 0x0193e0fd..0x0193e11d):
    // if init_desc == NULL && usage_flags == 8 -> COMMON (0), else call 0x01f75ba0(usage_flags, is_transient).
    let raw_init_layout: i32 = if init_desc.is_null() && usage_flags == 8 {
        0
    } else {
        unsafe {
            let init_lay_fn: extern "C" fn(u32, u8) -> i32 =
                std::mem::transmute(exe_base() + RVA_IMG_INITIAL_LAYOUT);
            init_lay_fn(usage_flags as u32, is_transient)
        }
    };

    let Some((res, native_flags, init_state, init_layout, _, vram_bytes)) =
        create_native_default_texture(g, &spec, clear_opt, is_swapchain_rt, raw_init_layout)
    else {
        return 0;
    };

    let (depth_comp, comp_vram) =
        create_t1_depth_companion(g, &res, &spec, img as usize);
    let res_raw = res.as_raw() as usize;
    let res_for_rage = res.clone().into_raw();
    let meta = NativeImageMeta::new(
        img as usize,
        res,
        spec.dim,
        spec.depth_or_array.max(1),
        spec.mips.max(1),
        spec.format,
        false,
        0,
        vram_bytes.saturating_add(comp_vram),
        None,
        init_state,
        init_layout,
        depth_comp,
    );

    if init_src != 0 && ext_ptr == 0 {
        let mut uploaded_via_backing = false;
        if cpu_access == 1 || cpu_access == 3 {
            if let Some(backing) =
                create_mapped_tex_backing(g, &meta, usage_flags, cpu_access, true)
            {
                let total_subs = backing.layout.footprints.len();
                let mut src_off = 0usize;
                unsafe {
                    let src_base = init_src as *const u8;
                    let dst_base = backing.mapped_ptr as *mut u8;
                    for si in 0..total_subs {
                        let fp = &backing.layout.footprints[si];
                        let rows = backing.layout.num_rows[si] as usize;
                        let row_b = backing.layout.row_sizes[si] as usize;
                        let dst_pitch = fp.Footprint.RowPitch as usize;
                        let depth = fp.Footprint.Depth.max(1) as usize;
                        let slice_dst_stride = dst_pitch * rows;
                        for z in 0..depth {
                            for y in 0..rows {
                                let dst = dst_base.add(
                                    fp.Offset as usize + z * slice_dst_stride + y * dst_pitch,
                                );
                                let src = src_base.add(src_off);
                                std::ptr::copy_nonoverlapping(src, dst, row_b);
                                src_off += row_b;
                            }
                        }
                    }
                }
                let mut all_ok = true;
                for si in 0..total_subs {
                    let fp = backing.layout.footprints[si];
                    let flush_last = si + 1 == total_subs;
                    if let Some(fv) = crate::tex_cooked::submit_mapped_texture_direct(
                        g,
                        &meta.res,
                        meta.init_layout,
                        meta.init_state,
                        si as u32,
                        fp,
                        &backing.res,
                        0,
                        None,
                        flush_last,
                    ) {
                        backing.subres_last_fv[si].store(fv, Ordering::Release);
                    } else {
                        all_ok = false;
                    }
                }
                *meta.mapped_upload_backing.lock() = Some(backing);
                uploaded_via_backing = all_ok;
            }
        }
        let ok = if uploaded_via_backing {
            true
        } else {
            upload_initial_tex_data(g, &meta, init_src)
        };
        static INIT_UP_LOG: AtomicU64 = AtomicU64::new(0);
        let n = INIT_UP_LOG.fetch_add(1, Ordering::Relaxed);
        if n < 8 {
            safety::log_line(&format!(
                "NativeImg Case6 init_data upload #{n}: ok={ok} backing={uploaded_via_backing} dim={} {}x{}x{} mips={} fmt={} cpu_acc={cpu_access}",
                spec.dim,
                spec.width,
                spec.height,
                spec.depth_or_array,
                spec.mips,
                spec.format
            ));
        }
    }

    attach_meta_to_resource(meta);

    unsafe {
        *(img.add(0x20) as *mut *mut c_void) = res_for_rage;
        // Discrete VRAM `DEFAULT` RT/DS/UAV targets are not directly CPU-readable; clearing `0x18`
        // (`cpu_access == 2`) activates RAGE's native `0x05bca600` (`ReadbackTarget::Init`) ->
        // `0x01dc93f0` (`Case 2` `READBACK` staging buffer) + `0x052dd400` (`CopyTexture`).
        if !is_swapchain_rt && cpu_access == 2 && (usage_flags & 0xe0) != 0 && ext_ptr == 0 {
            *(img.add(0x10) as *mut u16) = mem_flags & !0x18;
        }
    }

    if is_swapchain_rt {
        let idx = CNT_IMG_SWAPCHAIN.fetch_add(1, Ordering::Relaxed);
        safety::log_line(&format!(
            "NativeImg SwapChain RT #{idx}: {}x{} fmt={} flags={:#x} state={init_state:#x} res={res_raw:#x}",
            spec.width, spec.height, spec.format, native_flags
        ));
    } else {
        CNT_IMG_GPU.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(t0) = t_stutter {
        crate::stutter::note_new_img(t0.elapsed().as_micros() as u64);
    }
    log_img_stats_periodic();
    1
}

/// Replaces `0x056f7fc0` (`sga::Image::EnsureResource(img)`).
pub extern "C" fn img_ensure(img: *mut u8) {
    if img.is_null() {
        return;
    }
    if unsafe { *(img.add(0x20) as *const u64) } != 0 {
        return;
    }
    let Some(g) = device::gpu() else {
        return;
    };
    let t_stutter = crate::stutter::io_tex_enabled().then(std::time::Instant::now);
    let usage_flags = unsafe { *(img.add(0x0e) as *const u16) };
    let spec = unsafe { SgaImageSpec::from_raw(img.add(0x38), usage_flags as u32) };
    // RAGE 0x056f800c: mov r9d, 6 (D3D12_BARRIER_LAYOUT_SHADER_RESOURCE)
    let Some((res, _native_flags, init_state, init_layout, _, vram_bytes)) =
        create_native_default_texture(g, &spec, None, false, 6)
    else {
        return;
    };
    let (depth_comp, comp_vram) =
        create_t1_depth_companion(g, &res, &spec, img as usize);
    let res_for_rage = res.clone().into_raw();
    let meta = NativeImageMeta::new(
        img as usize,
        res,
        spec.dim,
        spec.depth_or_array.max(1),
        spec.mips.max(1),
        spec.format,
        false,
        0,
        vram_bytes.saturating_add(comp_vram),
        None,
        init_state,
        init_layout,
        depth_comp,
    );
    attach_meta_to_resource(meta);
    unsafe {
        *(img.add(0x20) as *mut *mut c_void) = res_for_rage;
    }
    if let Some(t0) = t_stutter {
        crate::stutter::note_new_img(t0.elapsed().as_micros() as u64);
    }
    CNT_IMG_ENSURE.fetch_add(1, Ordering::Relaxed);
}

// =============================================================================
// Native RenderGraph Placed Aliasing (`0x02473E20`) — Probe & Placed Realization
// =============================================================================

pub(crate) struct RgImagePlan {
    pub size_bytes: u64,
    pub alignment: u64,
    pub cast_enlarged: bool,
    pub is_rt_or_ds: bool,
    pub is_transient: bool,
    spec: SgaImageSpec,
    pub desc: D3D12_RESOURCE_DESC,
    clear_opt: Option<D3D12_CLEAR_VALUE>,
    raw_init_layout: i32,
    castable_opt: Option<&'static [DXGI_FORMAT]>,
}

/// Probes an `sga::Image*` inside RAGE's RenderGraph pool (`0x02473E20`) for native
/// `ID3D12Heap` placed realization. Returns `None` if the image requires committed fallback
/// (CPU-accessible, sparse/tiled, or swapchain RT).
pub(crate) fn rg_probe_image(g: &device::NativeGpu, img: *mut u8) -> Option<RgImagePlan> {
    if img.is_null() {
        return None;
    }
    let usage_flags = unsafe { *(img.add(0x0e) as *const u16) };
    let mem_flags = unsafe { *(img.add(0x10) as *const u16) };
    let flags_44 = unsafe { *(img.add(0x44) as *const u8) };
    let cpu_access = ((mem_flags >> 3) & 3) as u8;
    // Only place GPU-only non-sparse non-swapchain textures.
    if cpu_access != 0 || (flags_44 & 0x18) != 0 {
        return None;
    }
    let mut is_transient_u8: u8 = 0;
    if (mem_flags & 4) == 0 {
        let mut node = unsafe { *(img.add(0x30) as *const *const u64) };
        while !node.is_null() {
            let val = unsafe { *node };
            if (val & 7) == 2 {
                let b11 = unsafe { *((node as *const u8).add(0x11)) };
                is_transient_u8 = u8::from(b11 != 0xff);
                break;
            }
            node = (val & !7u64) as *const u64;
        }
    }
    let spec = unsafe { SgaImageSpec::from_raw(img.add(0x38), usage_flags as u32) };
    let desc = spec.to_d3d12_resource_desc();
    let is_ds = (desc.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0) != 0;
    let is_rt = (desc.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0) != 0;
    let clear_opt = unsafe { extract_clear_value(img, usage_flags, &spec) };
    let raw_init_layout: i32 = unsafe {
        let init_lay_fn: extern "C" fn(u32, u8) -> i32 =
            std::mem::transmute(exe_base() + RVA_IMG_INITIAL_LAYOUT);
        init_lay_fn(usage_flags as u32, is_transient_u8)
    };
    let castable_opt = if !is_ds
        && desc.SampleDesc.Count <= 1
        && g.caps.relaxed_format_casting_supported
    {
        relaxed_castable_formats(desc.Format.0 as u32)
    } else {
        None
    };
    let ai = unsafe { g.device.GetResourceAllocationInfo(0, &[desc]) };
    if ai.SizeInBytes == 0 || ai.SizeInBytes == u64::MAX {
        return None;
    }
    let mut raw_size = ai.SizeInBytes;
    let mut raw_align = ai.Alignment;
    let mut cast_enlarged = false;
    if let Some(casts) = castable_opt {
        if let Ok(dev12) = g.device.cast::<ID3D12Device12>() {
            let desc1 = D3D12_RESOURCE_DESC1 {
                Dimension: desc.Dimension,
                Alignment: desc.Alignment,
                Width: desc.Width,
                Height: desc.Height,
                DepthOrArraySize: desc.DepthOrArraySize,
                MipLevels: desc.MipLevels,
                Format: desc.Format,
                SampleDesc: desc.SampleDesc,
                Layout: desc.Layout,
                Flags: desc.Flags,
                SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
            };
            let cnt = casts.len() as u32;
            let list_ptr = casts.as_ptr();
            let ai3 = unsafe {
                dev12.GetResourceAllocationInfo3(
                    0,
                    1,
                    &desc1,
                    Some(&cnt),
                    Some(&list_ptr),
                    None,
                )
            };
            if ai3.SizeInBytes != 0 && ai3.SizeInBytes != u64::MAX && ai3.Alignment != 0 {
                if ai3.SizeInBytes > raw_size || ai3.Alignment > raw_align {
                    cast_enlarged = true;
                }
                raw_size = raw_size.max(ai3.SizeInBytes);
                raw_align = raw_align.max(ai3.Alignment);
            }
        }
    }
    let alignment = raw_align.max(65_536);
    let size_bytes = (raw_size.saturating_add(65_535)) & !65_535;
    Some(RgImagePlan {
        size_bytes,
        alignment,
        cast_enlarged,
        is_rt_or_ds: is_rt || is_ds,
        is_transient: is_transient_u8 != 0,
        spec,
        desc,
        clear_opt,
        raw_init_layout,
        castable_opt,
    })
}

/// Realizes an `sga::Image*` as a native placed resource at `(heap, heap_offset)` with
/// `D3D12_BARRIER_LAYOUT_UNDEFINED` for transient aliased textures (or RAGE's exact initial
/// layout for persistent pool textures). Physical VRAM is tracked once on `heap`, not per alias.
pub(crate) fn rg_realize_placed_image(
    g: &device::NativeGpu,
    img: *mut u8,
    plan: &RgImagePlan,
    heap: &Arc<ID3D12Heap>,
    heap_offset: u64,
) -> bool {
    let nd = plan.desc;
    let is_ds = (nd.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0) != 0;
    let is_rt = (nd.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0) != 0;
    let native_flags = nd.Flags.0 as u32;
    let mut actual_layout = if plan.is_transient || plan.raw_init_layout < 0 {
        D3D12_BARRIER_LAYOUT_UNDEFINED.0
    } else {
        plan.raw_init_layout
    };
    let mut actual_state = if is_ds {
        D3D12_RESOURCE_STATE_DEPTH_WRITE.0 as u32
    } else if is_rt {
        D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u32
    } else {
        D3D12_RESOURCE_STATE_COMMON.0 as u32
    };
    let mut res_opt: Option<ID3D12Resource> = None;

    if g.caps.enhanced_barriers_supported {
        if let Some(dev10) = g.device10.as_ref() {
            let nd1 = D3D12_RESOURCE_DESC1 {
                Dimension: nd.Dimension,
                Alignment: nd.Alignment,
                Width: nd.Width,
                Height: nd.Height,
                DepthOrArraySize: nd.DepthOrArraySize,
                MipLevels: nd.MipLevels,
                Format: nd.Format,
                SampleDesc: nd.SampleDesc,
                Layout: nd.Layout,
                Flags: nd.Flags,
                SamplerFeedbackMipRegion: D3D12_MIP_REGION::default(),
            };
            let init_lay = D3D12_BARRIER_LAYOUT(actual_layout);
            let mut hr = unsafe {
                dev10.CreatePlacedResource2(
                    heap.as_ref(),
                    heap_offset,
                    &nd1,
                    init_lay,
                    plan.clear_opt.as_ref().map(|c| c as *const _),
                    plan.castable_opt,
                    &mut res_opt,
                )
            };
            if hr.is_err() && plan.clear_opt.is_some() {
                hr = unsafe {
                    dev10.CreatePlacedResource2(
                        heap.as_ref(),
                        heap_offset,
                        &nd1,
                        init_lay,
                        None,
                        plan.castable_opt,
                        &mut res_opt,
                    )
                };
            }
            if hr.is_err() && plan.castable_opt.is_some() {
                safety::log_line(&format!(
                    "WARN: NativeRG CreatePlacedResource2 with castable failed (fmt={} {}x{} off={heap_offset:#x}): {hr:?}, retrying without castable",
                    nd.Format.0, nd.Width, nd.Height
                ));
                hr = unsafe {
                    dev10.CreatePlacedResource2(
                        heap.as_ref(),
                        heap_offset,
                        &nd1,
                        init_lay,
                        plan.clear_opt.as_ref().map(|c| c as *const _),
                        None,
                        &mut res_opt,
                    )
                };
            }
            let _ = hr;
        }
    }

    if res_opt.is_none() {
        safety::log_line(&format!(
            "WARN: NativeRG falling back to legacy CreatePlacedResource (fmt={} {}x{} off={heap_offset:#x})",
            nd.Format.0, nd.Width, nd.Height
        ));
        let mut hr = unsafe {
            g.device.CreatePlacedResource(
                heap.as_ref(),
                heap_offset,
                &nd,
                D3D12_RESOURCE_STATE_COMMON,
                plan.clear_opt.as_ref().map(|c| c as *const _),
                &mut res_opt,
            )
        };
        if hr.is_err() && plan.clear_opt.is_some() {
            hr = unsafe {
                g.device.CreatePlacedResource(
                    heap.as_ref(),
                    heap_offset,
                    &nd,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut res_opt,
                )
            };
        }
        if hr.is_ok() && res_opt.is_some() {
            actual_state = D3D12_RESOURCE_STATE_COMMON.0 as u32;
            actual_layout = 0;
        }
    }

    let Some(res) = res_opt else {
        return false;
    };
    if g.debug_enabled {
        let label = format!(
            "RG_{}x{}x{}_m{}_f{}_fl{:#x}_lay{}_off{:#x}",
            nd.Width, nd.Height, nd.DepthOrArraySize, nd.MipLevels, nd.Format.0, nd.Flags.0, actual_layout, heap_offset
        );
        set_res_debug_name(&res, &label);
    }
    let (depth_comp, comp_vram) =
        create_t1_depth_companion(g, &res, &plan.spec, img as usize);
    let res_for_rage = res.clone().into_raw();
    let res_raw = res.as_raw() as usize;
    let meta = Arc::new(NativeImageMeta {
        img_obj: img as usize,
        res,
        res_raw,
        dim: plan.spec.dim,
        depth_or_array: plan.spec.depth_or_array.max(1),
        mips: plan.spec.mips.max(1),
        orig_format: plan.spec.format,
        is_staging_buf: false,
        staging_layout: None,
        mapped_cpu: 0,
        alloc_bytes: comp_vram,
        cooked: None,
        init_state: actual_state,
        init_layout: actual_layout,
        depth_companion: depth_comp,
        is_readback_staging: AtomicBool::new(false),
        readback_view: Mutex::new(None),
        mapped_upload_backing: Mutex::new(None),
        backing_heap: Some(heap.clone()),
    });
    attach_meta_to_resource(meta);
    unsafe {
        *(img.add(0x18) as *mut u64) = 0;
        *(img.add(0x20) as *mut *mut c_void) = res_for_rage;
    }
    note_scene_render_target(
        is_ds,
        is_rt,
        false,
        nd.Width as u32,
        nd.Height,
        nd.DepthOrArraySize,
        nd.MipLevels,
        nd.Format.0,
        native_flags,
    );
    CNT_IMG_GPU.fetch_add(1, Ordering::Relaxed);
    true
}

/// Replaces `0x04ecc8f0` (`sga::Image::GetAddr(img) -> u64`).
/// Returns the image's backing CPU/virtual address (`0` for pure committed VRAM textures, zero synthetic keys).
pub extern "C" fn img_get_addr(img: *mut u8) -> u64 {
    if img.is_null() {
        return 0;
    }
    let raw_18 = unsafe { *(img.add(0x18) as *const u64) };
    if raw_18 != 0 {
        return raw_18;
    }
    let res_ptr = unsafe { *(img.add(0x20) as *const *mut c_void) };
    if !res_ptr.is_null() {
        if let Some(meta) = meta_from_res(res_ptr) {
            if meta.is_staging_buf {
                return meta.mapped_cpu;
            }
            return 0;
        }
        if let Some(res) = unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) } {
            return unsafe { res.GetGPUVirtualAddress() };
        }
    }
    0
}

/// Retires `res_ptr` private metadata & companion resources.
/// Returns `(was_registered, consumed_rage_com_ref)`.
fn unregister_and_retire_meta(res_ptr: *mut c_void, take_rage_com_ref: bool) -> (bool, bool) {
    if res_ptr.is_null() {
        return (false, false);
    }
    let Some(meta) = take_meta_from_res(res_ptr) else {
        return (false, false);
    };
    crate::descriptors::scrub_retired_resource(meta.res.as_raw() as usize);
    let mut consumed_com = false;
    if let Some(ref cooked) = meta.cooked {
        let owned_res = if take_rage_com_ref {
            consumed_com = true;
            unsafe { ID3D12Resource::from_raw(res_ptr) }
        } else {
            meta.res.clone()
        };
        crate::tex_cooked::retire_handle(owned_res, cooked);
    } else {
        retire::enqueue_resource(meta.res.clone());
    }
    if let Some(ref h) = meta.backing_heap {
        retire::enqueue_heap(h.clone());
    }
    if let Some(ref dc) = meta.depth_companion {
        crate::descriptors::scrub_retired_resource(dc.res.as_raw() as usize);
        retire::enqueue_resource(dc.res.clone());
    }
    if let Some(rb) = meta.readback_view.lock().take() {
        let _ = LIVE_IMG_READBACK_BYTES.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |c| Some(c.saturating_sub(rb.byte_len)),
        );
        retire::enqueue_resource(rb.res.clone());
    }
    if let Some(backing) = meta.mapped_upload_backing.lock().take() {
        let live_after = LIVE_IMG_MAPPED_UPLOAD_BYTES
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(backing.total_bytes))
            })
            .unwrap_or(0)
            .saturating_sub(backing.total_bytes);
        if diag_mapped_tex_enabled() {
            safety::log_line(&format!(
                "NativeMappedTexBacking retire: img={:#x} bytes={} maps={} subrect={} full={} live_after={:.2}MiB peak={:.2}MiB",
                meta.img_obj,
                backing.total_bytes,
                backing.map_count.load(Ordering::Relaxed),
                backing.subrect_copies.load(Ordering::Relaxed),
                backing.full_copies.load(Ordering::Relaxed),
                live_after as f64 / (1024.0 * 1024.0),
                PEAK_IMG_MAPPED_UPLOAD_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
            ));
        }
        retire::enqueue_resource(backing.res.clone());
    }
    if meta.is_staging_buf {
        if meta.alloc_bytes > 0 {
            let _ = LIVE_IMG_STAGING_BYTES.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(meta.alloc_bytes)),
            );
        }
    } else if meta.alloc_bytes > 0 {
        CNT_IMG_VRAM_BYTES.fetch_sub(meta.alloc_bytes, Ordering::Relaxed);
    }
    (true, consumed_com)
}

static IMG_DECOMMIT_GPD_SKIP: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn img_decommit_gpd_skip_count() -> u64 {
    IMG_DECOMMIT_GPD_SKIP.load(Ordering::Relaxed)
}

/// Phase 1 (pure in-memory detach, safe under `VMEM_OS_LOCK`): removes all placement-new
/// `sga::Image` records inside `runs` from `IMG_REGISTRY::placed_objs` and upgrades their weak
/// metadata references WITHOUT taking `META_PRIV_LOCK` or calling D3D12 `GetPrivateData`/`SetPrivateData`.
pub(crate) fn detach_img_obj_decommit_batch(runs: &[(u64, u64)]) -> Vec<Arc<NativeImageMeta>> {
    if runs.is_empty() {
        return Vec::new();
    }
    {
        let reg = registry().read();
        if reg.placed_objs.is_empty() {
            return Vec::new();
        }
        let has_hit = runs.iter().any(|&(va, len)| {
            va != 0 && len != 0 && reg.placed_objs.range(va..va.saturating_add(len)).next().is_some()
        });
        if !has_hit {
            return Vec::new();
        }
    }
    let mut reg = registry().write();
    let mut keys: Vec<u64> = Vec::new();
    for &(va, len) in runs {
        if va == 0 || len == 0 {
            continue;
        }
        let end = va.saturating_add(len);
        for (&img_va, _) in reg.placed_objs.range(va..end) {
            keys.push(img_va);
        }
    }
    let mut candidates = Vec::with_capacity(keys.len());
    for img_va in keys {
        if let Some((_, weak)) = reg.placed_objs.remove(&img_va)
            && let Some(alive) = weak.upgrade()
        {
            candidates.push(alive);
        }
    }
    candidates
}

/// Phase 2 (runs OUTSIDE `VMEM_OS_LOCK`): clears `NATIVE_IMG_META_GUID` private data under
/// per-resource striped `META_PRIV_LOCKS`, scrubs descriptor slots, and enqueues GPU retirement in one batch.
pub(crate) fn finish_img_obj_decommit_batch(candidates: Vec<Arc<NativeImageMeta>>) {
    if candidates.is_empty() {
        return;
    }
    let mut metas: Vec<(*mut c_void, Arc<NativeImageMeta>)> = Vec::with_capacity(candidates.len());
    {
        let zero: usize = 0;
        for alive in &candidates {
            let _g = meta_priv_lock(alive.res_raw).write();
            let mut raw_meta_ptr: usize = 0;
            let mut sz = std::mem::size_of::<usize>() as u32;
            if unsafe {
                alive.res.GetPrivateData(
                    &NATIVE_IMG_META_GUID,
                    &mut sz,
                    Some((&mut raw_meta_ptr as *mut usize).cast()),
                )
            }
            .is_err()
                || sz != std::mem::size_of::<usize>() as u32
                || raw_meta_ptr == 0
            {
                IMG_DECOMMIT_GPD_SKIP.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let _ = unsafe {
                alive.res.SetPrivateData(
                    &NATIVE_IMG_META_GUID,
                    std::mem::size_of::<usize>() as u32,
                    Some((&zero as *const usize).cast()),
                )
            };
            let meta = unsafe { Arc::from_raw(raw_meta_ptr as *const NativeImageMeta) };
            metas.push((meta.res_raw as *mut c_void, meta));
        }
    }
    drop(candidates);
    if metas.is_empty() {
        return;
    }
    let mut cooked_batch: Vec<(ID3D12Resource, &crate::tex_cooked::ImageCookedHandle)> =
        Vec::with_capacity(metas.len());
    let mut sub_staging = 0u64;
    let mut sub_vram = 0u64;
    for (res_ptr, meta) in &metas {
        crate::descriptors::scrub_retired_resource(meta.res.as_raw() as usize);
        if let Some(ref cooked) = meta.cooked {
            let owned_res = unsafe { ID3D12Resource::from_raw(*res_ptr) };
            cooked_batch.push((owned_res, cooked));
        } else {
            retire::enqueue_resource(meta.res.clone());
        }
        if let Some(ref h) = meta.backing_heap {
            retire::enqueue_heap(h.clone());
        }
        if let Some(ref dc) = meta.depth_companion {
            crate::descriptors::scrub_retired_resource(dc.res.as_raw() as usize);
            retire::enqueue_resource(dc.res.clone());
        }
        if let Some(rb) = meta.readback_view.lock().take() {
            let _ = LIVE_IMG_READBACK_BYTES.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(rb.byte_len)),
            );
            retire::enqueue_resource(rb.res.clone());
        }
        if let Some(backing) = meta.mapped_upload_backing.lock().take() {
            let _ = LIVE_IMG_MAPPED_UPLOAD_BYTES.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |c| Some(c.saturating_sub(backing.total_bytes)),
            );
            retire::enqueue_resource(backing.res.clone());
        }
        if meta.is_staging_buf {
            sub_staging += meta.alloc_bytes;
        } else {
            sub_vram += meta.alloc_bytes;
        }
    }
    if !cooked_batch.is_empty() {
        crate::tex_cooked::retire_handles_batch(cooked_batch);
    }
    if sub_staging > 0 {
        let _ = LIVE_IMG_STAGING_BYTES.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |c| Some(c.saturating_sub(sub_staging)),
        );
    }
    if sub_vram > 0 {
        CNT_IMG_VRAM_BYTES.fetch_sub(sub_vram, Ordering::Relaxed);
    }
}

/// Batched VA unmap handler for placement-new `sga::Image` objects across all `[va, va + bytes)` runs.
pub fn on_img_obj_decommit_batch(runs: &[(u64, u64)]) {
    let candidates = detach_img_obj_decommit_batch(runs);
    if !candidates.is_empty() {
        finish_img_obj_decommit_batch(candidates);
    }
}

/// Retires any RPF placement-new `sga::Image` objects whose C++ struct memory inside `Pool1`
/// was decommitted by `pgStreamer` without invoking `sga::Image::Destroy`.
pub fn on_img_obj_decommit(va: u64, len: u64) {
    if va == 0 || len == 0 {
        return;
    }
    on_img_obj_decommit_batch(&[(va, len)]);
}

fn materialize_cooked_on_image(
    img: *mut u8,
    req_first_mip: u32,
    is_mip_rewrite: bool,
) -> Option<(ID3D12Resource, u32, SgaImageSpec, u64)> {
    materialize_cooked_on_image_ex(img, req_first_mip, is_mip_rewrite, None)
        .map(|(r, s, ispec, fv, _)| (r, s, ispec, fv))
}

fn materialize_cooked_on_image_ex(
    img: *mut u8,
    req_first_mip: u32,
    is_mip_rewrite: bool,
    defer_submit_atom: Option<Arc<AtomicU64>>,
) -> Option<(ID3D12Resource, u32, SgaImageSpec, u64, bool)> {
    let usage_flags = unsafe { *(img.add(0x0e) as *const u16) } as u32;
    let ispec = unsafe { SgaImageSpec::from_raw(img.add(0x38), usage_flags) };
    let src_cpu_addr = unsafe { *(img.add(0x18) as *const u64) };
    if src_cpu_addr == 0 {
        return None;
    }
    let orig_w = ispec.width.max(1);
    let orig_h = if ispec.dim == 2 { 1 } else { ispec.height.max(1) };
    let mut cw = orig_w;
    let mut ch = orig_h;
    if matches!(ispec.format, 70..=84 | 94..=99) && ispec.dim >= 3 {
        cw = (cw + 3) & !3;
        ch = (ch + 3) & !3;
    }
    let spec = crate::tex_cooked::CookedTexSpec {
        dimension: ispec.dim,
        width: cw,
        height: ch,
        orig_width: orig_w,
        orig_height: orig_h,
        depth_or_array: ispec.depth_or_array.max(1),
        mips: ispec.mips.max(1),
        format: ispec.format,
        layout: ispec.xg_layout_code(),
    };
    let (res, _native_flags, init_state, init_layout, cooked, async_submitted) =
        crate::tex_cooked::create_for_image_with_owner_ex(
            spec,
            src_cpu_addr,
            req_first_mip,
            is_mip_rewrite,
            img as *const u8,
            defer_submit_atom,
        )?;
    let mip_shift = cooked.mip_shift;
    let upload_fv = cooked.upload_fv;
    let actual_mips = spec.mips.saturating_sub(mip_shift as u16).max(1);
    let actual_d = if ispec.dim == 4 {
        (spec.depth_or_array >> mip_shift).max(1)
    } else {
        spec.depth_or_array
    };
    let res_for_rage = res.clone().into_raw();
    let meta = NativeImageMeta::new(
        img as usize,
        res.clone(),
        ispec.dim,
        actual_d,
        actual_mips,
        ispec.format,
        false,
        0,
        0,
        Some(cooked),
        init_state,
        init_layout,
        None,
    );
    attach_meta_to_resource(meta);
    unsafe {
        *(img.add(0x20) as *mut *mut c_void) = res_for_rage;
    }
    Some((res, mip_shift, ispec, upload_fv, async_submitted))
}

// Already submitted draws can still follow the old bindless index. Keep its
// resource and descriptor together until the replacement's copy has finished.
struct MipChange {
    old: Option<ID3D12Resource>,
    next: ID3D12Resource,
    desc: Option<D3D12_SHADER_RESOURCE_VIEW_DESC>,
    shift: u32,
    dim: u32,
    format: u32,
    ready: u64,
    ready_atom: Option<Arc<AtomicU64>>,
}
unsafe impl Send for MipChange {}

impl MipChange {
    #[inline]
    fn is_ready(&self, done: u64) -> bool {
        if let Some(ref atom) = self.ready_atom {
            let fv = atom.load(Ordering::Acquire);
            fv != u64::MAX && fv <= done
        } else {
            self.ready != 0 && self.ready <= done
        }
    }
}

static MIP_CHANGES: std::sync::LazyLock<Mutex<FxHashMap<u64, MipChange>>> =
    std::sync::LazyLock::new(Default::default);

fn retire_replaced(old: ID3D12Resource) {
    let _ = unregister_and_retire_meta(old.as_raw(), false);
}

pub(crate) fn cancel_mip_change(dest: u64) {
    let removed = MIP_CHANGES.lock().remove(&dest);
    if let Some(change) = removed {
        if let Some(old) = change.old {
            retire_replaced(old);
        }
    }
}

pub(crate) fn publish_mip_changes(done: u64) {
    let mut changes = MIP_CHANGES.lock();
    let mut retired = Vec::new();
    for (dest, change) in changes.extract_if(|_, change| change.is_ready(done)) {
        if meta_from_res(change.next.as_raw()).is_some() {
            crate::descriptors::write_direct_image_srv(Some(change.next),
                change.desc.as_ref().map_or(std::ptr::null(), |d| d), change.dim, change.format, change.shift, dest);
        }
        if let Some(old) = change.old {
            retired.push(old);
        }
    }
    drop(changes);
    for old in retired { retire_replaced(old); }
}

/// Direct `sga::Image` SRV creation & mip-residency update (`0x0501f66e` & `0x04ecc5d9`).
/// Zero `CreatePlacedSRV_X`, zero `image::by_addr`, zero `COOKED_TEX_CACHE` / `COOKED_BY_ADDR`.
pub extern "C" fn img_write_srv(
    img: *mut u8,
    srv_desc: *const D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest: u64,
    is_mip_rewrite: u32,
) {
    if img.is_null() || dest < 0x10000 {
        return;
    }
    let is_rewrite = is_mip_rewrite != 0;
    let flags_44 = unsafe { *(img.add(0x44) as *const u8) };
    let is_ttpf_stream = (flags_44 & 0x40) != 0 && (flags_44 & 0x80) == 0;
    let sz_08 = unsafe { *(img.add(0x08) as *const u32) };
    let total_mips = (unsafe { *(img.add(0x42) as *const u8) } as u32).max(1);
    let raw_fmt = unsafe { *(img.add(0x3f) as *const u8) } as u32;
    let raw_dim_tag = unsafe { *(img.add(0x3e) as *const u8) };
    let fallback_dim = match raw_dim_tag {
        0 => 2u32,
        3 => 4u32,
        _ => 3u32,
    };
    let req_first_mip: u32 = unsafe { srv_desc.as_ref() }
        .map_or(0u32, |d| unsafe {
            match d.ViewDimension.0 {
                2 | 3 | 4 | 5 | 8 | 9 | 10 => d.Anonymous.Texture2D.MostDetailedMip,
                _ => 0,
            }
        })
        .min(total_mips.saturating_sub(1));

    let res_ptr = unsafe { *(img.add(0x20) as *const *mut c_void) };
    // A write owns the destination until it either publishes or queues its replacement.
    let pending = MIP_CHANGES.lock().remove(&dest);
    let pending = pending.and_then(|p| {
        if p.next.as_raw() == res_ptr { return Some(p); }
        if let Some(old) = p.old { retire_replaced(old); }
        None
    });
    let mut replacing = None;
    if !res_ptr.is_null() {
        let meta_opt = meta_from_res(res_ptr);
        if let Some(meta) = meta_opt {
            if let Some(ref cooked) = meta.cooked {
                let src_cpu_addr = unsafe { *(img.add(0x18) as *const u64) };
                match cooked.backing {
                    crate::tex_cooked::ImageCookedBacking::Sparse { .. } => {
                        if let Some(p) = pending {
                            if let Some(old) = p.old { retire_replaced(old); }
                        }
                        if is_rewrite {
                            match crate::tex_cooked::update_sparse_mips_with_owner_async(
                                &meta.res,
                                cooked,
                                src_cpu_addr,
                                req_first_mip,
                                img as *const u8,
                            ) {
                                crate::tex_cooked::SparseUpdateReady::Pending(atom) => {
                                    MIP_CHANGES.lock().insert(
                                        dest,
                                        MipChange {
                                            old: None,
                                            next: meta.res.clone(),
                                            desc: unsafe { srv_desc.as_ref() }.copied(),
                                            shift: 0,
                                            dim: meta.dim,
                                            format: meta.orig_format,
                                            ready: 0,
                                            ready_atom: Some(atom),
                                        },
                                    );
                                    return;
                                }
                                crate::tex_cooked::SparseUpdateReady::Ready(ready_fv) => {
                                    if ready_fv != 0
                                        && ready_fv > crate::tex_cooked::async_upload_done()
                                    {
                                        MIP_CHANGES.lock().insert(
                                            dest,
                                            MipChange {
                                                old: None,
                                                next: meta.res.clone(),
                                                desc: unsafe { srv_desc.as_ref() }.copied(),
                                                shift: 0,
                                                dim: meta.dim,
                                                format: meta.orig_format,
                                                ready: ready_fv,
                                                ready_atom: None,
                                            },
                                        );
                                        return;
                                    }
                                }
                            }
                        } else if !is_ttpf_stream && !cooked.src_populated && src_cpu_addr != 0 {
                            let _ = crate::tex_cooked::update_sparse_mips_with_owner(
                                &meta.res,
                                cooked,
                                src_cpu_addr,
                                req_first_mip,
                                img as *const u8,
                            );
                        }
                        if crate::diag_vram_fail::enabled()
                            && !crate::tex_cooked::sparse_mip_is_mapped(cooked, req_first_mip)
                        {
                            crate::diag_vram_fail::on_sparse_srv_unmapped_m0(
                                cooked.spec.width,
                                cooked.spec.height,
                                cooked.spec.format,
                                req_first_mip,
                                is_rewrite,
                                src_cpu_addr,
                                dest,
                            );
                        }
                        crate::descriptors::write_direct_image_srv(
                            Some(meta.res.clone()),
                            srv_desc,
                            meta.dim,
                            meta.orig_format,
                            0,
                            dest,
                        );
                        return;
                    }
                    crate::tex_cooked::ImageCookedBacking::Placed { .. }
                    | crate::tex_cooked::ImageCookedBacking::Committed { .. } => {
                        let stream_ready = !is_ttpf_stream || (is_rewrite && sz_08 != 0);
                        // When VRAM/RAM pressure is Normal — or soft RAM-only Moderate with roomy
                        // local VRAM (<75%) — keep the existing high-mip ID3D12Resource on RAGE mip
                        // demotion (`req_first_mip > cooked.mip_shift`) and only update the SRV's
                        // `MostDetailedMip` instead of destroying and re-uploading a smaller texture.
                        let pl = crate::mem_pressure::level();
                        let pressure_shrink = pl >= crate::mem_pressure::PressureLevel::High
                            || (pl == crate::mem_pressure::PressureLevel::Moderate
                                && crate::mem_pressure::is_local_vram_tight());
                        let need_rematerialize = stream_ready
                            && ((req_first_mip < cooked.mip_shift)
                                || (is_ttpf_stream
                                    && is_rewrite
                                    && req_first_mip > cooked.mip_shift
                                    && pressure_shrink
                                    && cooked.vram_bytes() >= 256 * 1024)
                                || (!cooked.src_populated
                                    && src_cpu_addr != 0
                                    && crate::tex_cooked::pool1_or_full_len(src_cpu_addr, 64) >= 64)
                                || (is_ttpf_stream
                                    && is_rewrite
                                    && cooked.mip_shift == 0
                                    && req_first_mip == 0
                                    && src_cpu_addr != 0
                                    && cooked.src_addr != src_cpu_addr));
                        if need_rematerialize && src_cpu_addr != 0 {
                            // Transfer the image's COM reference, not a borrowed pointer.
                            replacing = Some(unsafe { ID3D12Resource::from_raw(res_ptr) });
                            unsafe {
                                *(img.add(0x20) as *mut u64) = 0;
                            }
                        } else {
                            if let Some(mut change) = pending {
                                change.desc = unsafe { srv_desc.as_ref() }.copied();
                                MIP_CHANGES.lock().insert(dest, change);
                                return;
                            }
                            crate::descriptors::write_direct_image_srv(
                                Some(meta.res.clone()),
                                srv_desc,
                                meta.dim,
                                meta.orig_format,
                                cooked.mip_shift,
                                dest,
                            );
                            return;
                        }
                    }
                }
            } else {
                if let Some(mut sd) = unsafe { srv_desc.as_ref() }.copied() {
                    let pc_fmt = sd.Format.0 as u32;
                    if matches!(pc_fmt, 22 | 47) {
                        unsafe {
                            if sd.ViewDimension == D3D12_SRV_DIMENSION_TEXTURE2D {
                                sd.Anonymous.Texture2D.PlaneSlice = 1;
                            } else if sd.ViewDimension == D3D12_SRV_DIMENSION_TEXTURE2DARRAY {
                                sd.Anonymous.Texture2DArray.PlaneSlice = 1;
                            }
                        }
                        crate::descriptors::write_direct_image_srv(
                            Some(meta.res.clone()),
                            &sd,
                            meta.dim,
                            meta.orig_format,
                            0,
                            dest,
                        );
                        return;
                    }
                }
                crate::descriptors::write_direct_image_srv(
                    Some(meta.res.clone()),
                    srv_desc,
                    meta.dim,
                    meta.orig_format,
                    0,
                    dest,
                );
                return;
            }
        } else {
            // Wrapped external resource (e.g. Case 1 SwapChain RT)
            let borrowed =
                unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }.cloned();
            crate::descriptors::write_direct_image_srv(
                borrowed,
                srv_desc,
                fallback_dim,
                raw_fmt,
                0,
                dest,
            );
            return;
        }
    }

    let can_materialize = !is_ttpf_stream || (is_rewrite && sz_08 != 0);
    if can_materialize {
        let defer_atom = replacing
            .as_ref()
            .map(|_| Arc::new(AtomicU64::new(u64::MAX)));
        if let Some((res, mip_shift, ispec, ready, async_submitted)) =
            materialize_cooked_on_image_ex(img, req_first_mip, is_rewrite, defer_atom.clone())
        {
            if let Some(old) = replacing.take() {
                let old = if let Some(p) = pending {
                    retire_replaced(old);
                    p.old
                } else { Some(old) };
                MIP_CHANGES.lock().insert(dest, MipChange {
                    old,
                    next: res,
                    desc: unsafe { srv_desc.as_ref() }.copied(),
                    shift: mip_shift,
                    dim: ispec.dim,
                    format: ispec.format,
                    ready,
                    ready_atom: if async_submitted { defer_atom } else { None },
                });
                return;
            }
            crate::descriptors::write_direct_image_srv(
                Some(res),
                srv_desc,
                ispec.dim,
                ispec.format,
                mip_shift,
                dest,
            );
            return;
        }
    }
    if replacing.is_some() {
        if safety::is_submission_frozen() {
            return;
        }
        assert!(replacing.is_none(), "mip replacement failed img={img:p} dest={dest:#x} mip={req_first_mip}");
    }
    let src_cpu_addr = unsafe { *(img.add(0x18) as *const u64) };
    crate::diag_vram_fail::on_null_srv_fallback(
        can_materialize,
        img as usize,
        fallback_dim,
        raw_fmt,
        is_rewrite,
        sz_08,
        src_cpu_addr,
        dest,
    );
    crate::descriptors::write_direct_image_srv(None, srv_desc, fallback_dim, raw_fmt, 0, dest);
}

/// Direct `sga::Image` UAV binding (`0x0164752d` in `sga::ImageView::InitUAV`).
/// R38 Plan B: binds T1's upfront `DepthCompanion` (`R16_TYPELESS` -> `R16_UNORM`); `StencilCompanion` deleted.
pub extern "C" fn img_write_uav(
    img: *mut u8,
    uav_desc: *const D3D12_UNORDERED_ACCESS_VIEW_DESC,
    dest: u64,
) {
    if img.is_null() || dest < 0x10000 {
        return;
    }
    let res_ptr = unsafe { *(img.add(0x20) as *const *mut c_void) };
    if !res_ptr.is_null() {
        let meta_opt = meta_from_res(res_ptr);
        if let Some(meta) = meta_opt {
            if let Some(ref dc) = meta.depth_companion {
                let raw_d_opt = unsafe { uav_desc.as_ref() }.copied();
                let req_fmt = raw_d_opt.map_or(0u32, |d| d.Format.0 as u32);
                if req_fmt != 0 && formats_view_compatible(dc.res_fmt, req_fmt) {
                    dc.uav_view_fmt.store(req_fmt, Ordering::Release);
                }
                let eff_fmt = DXGI_FORMAT(dc.uav_view_fmt.load(Ordering::Acquire) as i32);
                let mut uav_d = raw_d_opt.unwrap_or(D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: eff_fmt,
                    ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Texture2D: D3D12_TEX2D_UAV {
                            MipSlice: 0,
                            PlaneSlice: 0,
                        },
                    },
                });
                let cur_f = uav_d.Format.0 as u32;
                if cur_f == 0 || !formats_view_compatible(dc.res_fmt, cur_f) {
                    uav_d.Format = eff_fmt;
                } else {
                    uav_d.Format = DXGI_FORMAT(cur_f as i32);
                }
                if uav_d.ViewDimension == D3D12_UAV_DIMENSION_TEXTURE2D {
                    uav_d.Anonymous.Texture2D.PlaneSlice = 0;
                } else if uav_d.ViewDimension == D3D12_UAV_DIMENSION_TEXTURE2DARRAY {
                    uav_d.Anonymous.Texture2DArray.PlaneSlice = 0;
                }
                crate::descriptors::write_direct_image_uav(&dc.res, &uav_d, dest);
                return;
            }
        }
    }
    crate::descriptors::create_uav(res_ptr, std::ptr::null_mut(), uav_desc, dest, 0);
}

/// Replaces `0x04fb0460` (`sga::Image::Destroy(img)`).
pub extern "C" fn img_destroy(img: *mut u8) {
    if img.is_null() {
        return;
    }
    CNT_IMG_DESTROY.fetch_add(1, Ordering::Relaxed);
    let res_ptr = unsafe { *(img.add(0x20) as *const *mut c_void) };
    let mem_flags = unsafe { *(img.add(0x10) as *const u16) };
    let usage_flags = unsafe { *(img.add(0x0e) as *const u16) };
    let flags_45 = unsafe { *(img.add(0x45) as *const u8) };
    let cpu_ptr = unsafe { *(img.add(0x18) as *const u64) };

    let (was_reg, consumed_com) = unregister_and_retire_meta(res_ptr, true);

    unsafe {
        *(img.add(0x20) as *mut u64) = 0;
    }

    if was_reg {
        if !res_ptr.is_null() && !consumed_com {
            retire::retire_com(res_ptr);
        }
        if (mem_flags & 4) != 0 && cpu_ptr != 0 {
            unsafe { *(img.add(0x18) as *mut u64) = 0 };
            buffer::free_mem((mem_flags & 3) as u32, cpu_ptr);
        }
        return;
    }

    // Legacy fallback matching 0x04fb0479..0x04fb0506 (0x04fd2940 is identity `rcx` under PC single-pool)
    if (usage_flags & 0x40) != 0 && (mem_flags & 4) != 0 && (flags_45 & 4) != 0 && cpu_ptr != 0 {
        unsafe { VirtualFree(cpu_ptr as *mut c_void, 0, MEM_RELEASE) };
    }
    if !res_ptr.is_null() {
        crate::descriptors::scrub_retired_resource(res_ptr as usize);
        retire::retire_com(res_ptr);
    }
    if (mem_flags & 4) != 0 && cpu_ptr != 0 {
        unsafe { *(img.add(0x18) as *mut u64) = 0 };
        buffer::free_mem((mem_flags & 3) as u32, cpu_ptr);
    }
}

/// Replaces `0x04fb0540` (`sga::Image::ReleaseParts(parts)`).
/// `parts`: `+0x00 = com_ptr`, `+0x08 = mem_ptr`, `+0x14 = pool_kind: u8`.
pub extern "C" fn img_release_parts(parts: *const u8) {
    if parts.is_null() {
        return;
    }
    let com_ptr = unsafe { *(parts as *const *mut c_void) };
    let mem_ptr = unsafe { *(parts.add(0x08) as *const u64) };
    let pool_kind = unsafe { *(parts.add(0x14) as *const u8) } as u32;
    if !com_ptr.is_null() {
        let (was_reg, consumed_com) = unregister_and_retire_meta(com_ptr, true);
        if !was_reg {
            crate::descriptors::scrub_retired_resource(com_ptr as usize);
        }
        if !consumed_com {
            retire::retire_com(com_ptr);
        }
    }
    if mem_ptr != 0 {
        buffer::free_mem(pool_kind, mem_ptr);
    }
}

fn compute_resource_copyable_footprints(
    g: &device::NativeGpu,
    res: &ID3D12Resource,
) -> Option<NativeStagingLayout> {
    let mut rd = unsafe { res.GetDesc() };
    rd.Flags = D3D12_RESOURCE_FLAG_NONE;
    rd.SampleDesc = DXGI_SAMPLE_DESC {
        Count: 1,
        Quality: 0,
    };
    let planes: u32 = if matches!(rd.Format.0, 19 | 20 | 44 | 45) {
        2
    } else {
        1
    };
    let slices: u32 = if rd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        rd.DepthOrArraySize.max(1) as u32
    };
    let mips: u32 = rd.MipLevels.max(1) as u32;
    let total_subs = (planes.saturating_mul(slices).saturating_mul(mips)).max(1) as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); total_subs];
    let mut num_rows = vec![0u32; total_subs];
    let mut row_sizes = vec![0u64; total_subs];
    let mut total_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
            &rd,
            0,
            total_subs as u32,
            0,
            Some(footprints.as_mut_ptr()),
            Some(num_rows.as_mut_ptr()),
            Some(row_sizes.as_mut_ptr()),
            Some(&mut total_bytes),
        );
    }
    if total_bytes == 0 || total_bytes == u64::MAX {
        return None;
    }
    // `GetCopyableFootprints` omits trailing row padding on the final row of the final subresource;
    // round up to cover full `RowPitch * num_rows * Depth` so callers using `map_ctx+0x18` (`sub_bytes`)
    // can never overrun the persistent `UPLOAD` backing buffer.
    let mut padded_total = total_bytes;
    for si in 0..total_subs {
        let sub_span = u64::from(footprints[si].Footprint.RowPitch)
            .saturating_mul(u64::from(num_rows[si].max(1)))
            .saturating_mul(u64::from(footprints[si].Footprint.Depth.max(1)));
        padded_total = padded_total.max(footprints[si].Offset.saturating_add(sub_span));
    }
    Some(NativeStagingLayout {
        footprints: footprints.into_boxed_slice(),
        num_rows: num_rows.into_boxed_slice(),
        row_sizes: row_sizes.into_boxed_slice(),
        total_bytes: padded_total,
        mips,
        slices,
        planes,
    })
}

fn create_mapped_tex_backing(
    g: &device::NativeGpu,
    meta: &NativeImageMeta,
    usage_flags: u16,
    cpu_access: u8,
    has_init_src: bool,
) -> Option<Arc<NativeMappedTexBacking>> {
    let layout = compute_resource_copyable_footprints(g, &meta.res)?;
    let total_bytes = layout.total_bytes;
    let bdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: total_bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        ..Default::default()
    };
    let mut res_opt: Option<ID3D12Resource> = None;
    if let Err(e) = unsafe {
        g.device.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &bdesc,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut res_opt,
        )
    } {
        let hr = e.code().0;
        if matches!(hr as u32, 0x887A_0005 | 0x887A_0006 | 0x887A_0007) {
            safety::trip_device_removed(hr, "image::create_mapped_tex_backing");
        } else {
            safety::log_line(&format!(
                "WARN: NativeMappedTexBacking CreateCommittedResource failed img={:#x} bytes={total_bytes} hr={hr:#010x}: {e}",
                meta.img_obj
            ));
        }
        return None;
    }
    let res = res_opt?;
    if g.debug_enabled {
        let rd = unsafe { meta.res.GetDesc() };
        let label = format!(
            "MappedTexUpload_{}x{}x{}_m{}_f{}",
            rd.Width, rd.Height, rd.DepthOrArraySize, rd.MipLevels, rd.Format.0
        );
        set_res_debug_name(&res, &label);
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::TexUpload);
    }
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let no_read = windows::Win32::Graphics::Direct3D12::D3D12_RANGE::default();
    if let Err(e) = unsafe { res.Map(0, Some(&no_read), Some(&mut ptr)) } {
        let hr = e.code().0;
        if matches!(hr as u32, 0x887A_0005 | 0x887A_0006 | 0x887A_0007) {
            safety::trip_device_removed(hr, "image::mapped_tex_backing_map");
        } else {
            safety::log_line(&format!(
                "WARN: NativeMappedTexBacking Map failed img={:#x} bytes={total_bytes} hr={hr:#010x}: {e}",
                meta.img_obj
            ));
        }
        return None;
    }
    if ptr.is_null() {
        return None;
    }
    // Zero-initialize ONCE on creation so untouched texels and row padding start deterministic
    // and previously rasterized glyphs survive all subsequent partial Map/Unmap updates.
    unsafe {
        std::ptr::write_bytes(ptr as *mut u8, 0, total_bytes as usize);
    }
    let seq = CNT_IMG_MAPPED_BACKINGS.fetch_add(1, Ordering::Relaxed) + 1;
    let live_after = LIVE_IMG_MAPPED_UPLOAD_BYTES.fetch_add(total_bytes, Ordering::Relaxed) + total_bytes;
    let peak_after = update_peak_atomic(&PEAK_IMG_MAPPED_UPLOAD_BYTES, live_after);
    if diag_mapped_tex_enabled() {
        let rd = unsafe { meta.res.GetDesc() };
        safety::log_line(&format!(
            "NativeMappedTexBacking #{seq}: img={:#x} dim={} {}x{}x{} mips={} fmt={} orig_fmt={} usage={usage_flags:#x} cpu_acc={cpu_access} init_lay={} init_st={:#x} bytes={total_bytes} init_src={} live={:.2}MiB peak={:.2}MiB",
            meta.img_obj,
            meta.dim,
            rd.Width,
            rd.Height,
            rd.DepthOrArraySize,
            rd.MipLevels,
            rd.Format.0,
            meta.orig_format,
            meta.init_layout,
            meta.init_state,
            u8::from(has_init_src),
            live_after as f64 / (1024.0 * 1024.0),
            peak_after as f64 / (1024.0 * 1024.0),
        ));
    }
    let subres_last_fv = (0..layout.footprints.len())
        .map(|_| AtomicU64::new(0))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    Some(Arc::new(NativeMappedTexBacking {
        res,
        mapped_ptr: ptr as u64,
        layout,
        subres_last_fv,
        total_bytes,
        map_count: AtomicU64::new(0),
        subrect_copies: AtomicU64::new(0),
        full_copies: AtomicU64::new(0),
    }))
}

/// Converts a `sga::Unmap` written byte interval `[written_begin, written_end)` inside a mapped
/// subresource footprint into a D3D12-valid `(dst_y, Option<D3D12_BOX>)` row-band copy region.
///
/// - When `written_end == 0` (e.g., Scaleform `MappedTexture::Unmap` at `0x020a8f20`), or the
///   interval covers the entire subresource, or `Depth > 1`, returns `(0, None)` (full subresource
///   copy from the pixel-preserving persistent `UPLOAD` backing buffer).
/// - For partial 2D row bands, aligns `top`/`bottom` to block height (`4` for BC1..BC7, `1` for
///   uncompressed formats) so `CopyTextureRegion` satisfies D3D12 Debug Layer + GBV rules.
fn compute_dirty_row_box(
    fp: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    num_rows: u32,
    written_begin: usize,
    written_end: usize,
) -> (u32, Option<D3D12_BOX>) {
    let row_pitch = fp.Footprint.RowPitch as usize;
    if written_end == 0
        || written_end <= written_begin
        || fp.Footprint.Depth > 1
        || row_pitch == 0
        || num_rows == 0
        || fp.Footprint.Width == 0
        || fp.Footprint.Height == 0
    {
        return (0, None);
    }
    let sub_bytes = row_pitch.saturating_mul(num_rows as usize);
    if written_begin >= sub_bytes {
        return (0, None);
    }
    let clamped_end = written_end.min(sub_bytes);
    let first_row = (written_begin / row_pitch) as u32;
    let last_row_excl = ((clamped_end + row_pitch - 1) / row_pitch).min(num_rows as usize) as u32;
    if first_row == 0 && last_row_excl >= num_rows {
        return (0, None);
    }
    let is_bc = matches!(fp.Footprint.Format.0, 70..=84 | 94..=99);
    let block_h = if is_bc { 4u32 } else { 1u32 };
    let top_y = first_row.saturating_mul(block_h);
    let bottom_y = last_row_excl
        .saturating_mul(block_h)
        .min(fp.Footprint.Height);
    if bottom_y <= top_y || (top_y == 0 && bottom_y >= fp.Footprint.Height) {
        return (0, None);
    }
    if is_bc && ((top_y & 3) != 0 || (bottom_y & 3) != 0 || (fp.Footprint.Width & 3) != 0) {
        return (0, None);
    }
    (
        top_y,
        Some(D3D12_BOX {
            left: 0,
            top: top_y,
            front: 0,
            right: fp.Footprint.Width,
            bottom: bottom_y,
            back: 1,
        }),
    )
}

/// Native `sga::Image::Map` called by `buffer::res_map` (`0x05121690`) for `obj_kind == 0x0980`.
pub unsafe fn img_map(map_ctx: *mut u8, img: *mut u8, mflags: u16) -> u8 {
    let subres = unsafe { *(map_ctx.add(0x38) as *const u32) };
    let d3d_res = unsafe { *(img.add(0x20) as *const *mut c_void) };
    let meta = meta_from_res(d3d_res)
        .unwrap_or_else(|| panic!("map image={img:p} resource={d3d_res:p} subres={subres}"));
    if !meta.is_staging_buf {
        let cpu_acc = ((mflags >> 3) & 3) as u8;
        if cpu_acc == 2 {
            if let Some(ref rb) = *meta.readback_view.lock() {
                let si = subres as usize;
                let fp = rb.footprints[si];
                let row_pitch = fp.Footprint.RowPitch;
                let slice_pitch = row_pitch.saturating_mul(fp.Footprint.Height.max(1));
                let sub_bytes = slice_pitch.saturating_mul(fp.Footprint.Depth.max(1));
                let ptr = rb.mapped_ptr.saturating_add(fp.Offset);
                unsafe {
                    *(map_ctx as *mut u64) = ptr;
                    *(map_ctx.add(0x08) as *mut u32) = row_pitch;
                    *(map_ctx.add(0x0c) as *mut u32) = slice_pitch;
                    *(map_ctx.add(0x10) as *mut usize) = 0;
                    *(map_ctx.add(0x18) as *mut u32) = sub_bytes;
                }
                return 1;
            }
            panic!("missing readback image={img:p} subres={subres} flags={mflags:#x}");
        }
        let g = device::gpu().expect("mapped texture device");
        if safety::is_submission_frozen() {
            while safety::is_submission_frozen() {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            return 0;
        }
        let usage_flags = unsafe { *(img.add(0x0e) as *const u16) };
        let backing = {
            let mut slot = meta.mapped_upload_backing.lock();
            if let Some(existing) = slot.as_ref() {
                Arc::clone(existing)
            } else {
                let Some(created) =
                    create_mapped_tex_backing(g, &meta, usage_flags, cpu_acc, false)
                else {
                    if safety::is_submission_frozen() {
                        while safety::is_submission_frozen() {
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                    }
                    return 0;
                };
                *slot = Some(Arc::clone(&created));
                created
            }
        };
        let si = subres as usize;
        if si >= backing.layout.footprints.len() {
            safety::log_line(&format!(
                "WARN: image::img_map subres={subres} OOB (subs={}) img={img:p}",
                backing.layout.footprints.len()
            ));
            return 0;
        }
        // Ensure any prior `Q_DIRECT_0` copy reading this exact subresource has completed before CPU writes.
        let prev_fv = backing.subres_last_fv[si].load(Ordering::Acquire);
        if prev_fv != 0 {
            crate::tex_cooked::wait_mapped_tex_direct_fence(g, prev_fv);
        }
        let fp = backing.layout.footprints[si];
        let rows = backing.layout.num_rows[si].max(1);
        let row_pitch = fp.Footprint.RowPitch;
        let slice_pitch = row_pitch.saturating_mul(rows);
        let sub_bytes = slice_pitch.saturating_mul(fp.Footprint.Depth.max(1));
        if crate::profile::in_window() {
            let rd = unsafe { meta.res.GetDesc() };
            let copy_compat = crate::tex_cooked::is_copy_queue_compatible(
                g,
                meta.init_layout,
                meta.init_state,
            );
            crate::profile::note_prof_img_map(
                rd.Width as u32,
                rd.Height,
                rd.Format.0 as u32,
                subres,
                u64::from(sub_bytes),
                copy_compat,
            );
        }
        let ptr = backing.mapped_ptr.saturating_add(fp.Offset);
        backing.map_count.fetch_add(1, Ordering::Relaxed);
        unsafe {
            *(map_ctx as *mut u64) = ptr;
            *(map_ctx.add(0x08) as *mut u32) = row_pitch;
            *(map_ctx.add(0x0c) as *mut u32) = slice_pitch;
            *(map_ctx.add(0x10) as *mut *mut c_void) = MAPPED_TEX_UNMAP_SENTINEL;
            *(map_ctx.add(0x18) as *mut u32) = sub_bytes;
        }
        return 1;
    }
    let sl = meta.staging_layout.as_ref().expect("mapped staging texture layout");
    let si = subres as usize;
    let fp = sl.footprints[si];
    let rows = sl.num_rows[si].max(1);
    let row_pitch = fp.Footprint.RowPitch;
    let slice_pitch = row_pitch.saturating_mul(rows);
    let mip_size = slice_pitch.saturating_mul(fp.Footprint.Depth.max(1));
    unsafe {
        *(map_ctx as *mut u64) = meta.mapped_cpu.saturating_add(fp.Offset);
        *(map_ctx.add(0x08) as *mut u32) = row_pitch;
        *(map_ctx.add(0x0c) as *mut u32) = slice_pitch;
        *(map_ctx.add(0x10) as *mut u64) = 0; // persistent-mapped: Unmap is no-op
        *(map_ctx.add(0x18) as *mut u32) = mip_size;
    }
    1
}

pub unsafe fn unmap_upload(img: *mut u8, subres: u32, written_begin: usize, written_end: usize) {
    if safety::is_submission_frozen() {
        return;
    }
    let raw = unsafe { *img.add(0x20).cast::<*mut c_void>() };
    let Some(meta) = meta_from_res(raw) else {
        if !safety::is_submission_frozen() {
            panic!("unmap image={img:p} resource={raw:p} subres={subres}");
        }
        return;
    };
    let Some(g) = device::gpu() else {
        return;
    };
    let Some(backing) = meta.mapped_upload_backing.lock().clone() else {
        return;
    };
    let si = subres as usize;
    if si >= backing.layout.footprints.len() {
        return;
    }
    let fp = backing.layout.footprints[si];
    let rows = backing.layout.num_rows[si].max(1);
    let (dst_y, src_box) = compute_dirty_row_box(&fp, rows, written_begin, written_end);
    let copied_bytes = if let Some(ref b) = src_box {
        let is_bc = matches!(fp.Footprint.Format.0, 70..=84 | 94..=99);
        let copied_rows = if is_bc {
            (b.bottom - b.top) / 4
        } else {
            b.bottom - b.top
        };
        backing.subrect_copies.fetch_add(1, Ordering::Relaxed);
        CNT_IMG_MAPPED_SUBRECT_COPIES.fetch_add(1, Ordering::Relaxed);
        u64::from(fp.Footprint.RowPitch).saturating_mul(u64::from(copied_rows))
    } else {
        backing.full_copies.fetch_add(1, Ordering::Relaxed);
        CNT_IMG_MAPPED_FULL_COPIES.fetch_add(1, Ordering::Relaxed);
        u64::from(fp.Footprint.RowPitch)
            .saturating_mul(u64::from(rows))
            .saturating_mul(u64::from(fp.Footprint.Depth.max(1)))
    };
    crate::tex_cooked::note_mapped_img_upload(copied_bytes);
    if let Some(fv) = crate::tex_cooked::submit_mapped_texture_direct(
        g,
        &meta.res,
        meta.init_layout,
        meta.init_state,
        subres,
        fp,
        &backing.res,
        dst_y,
        src_box,
        false,
    ) {
        backing.subres_last_fv[si].store(fv, Ordering::Release);
    } else if !safety::is_submission_frozen() {
        if let Err(rem) = unsafe { g.device.GetDeviceRemovedReason() } {
            safety::trip_device_removed(rem.code().0, "image::unmap_upload");
        } else {
            safety::log_line(&format!(
                "WARN: image::unmap_upload submit_mapped_texture_direct failed img={img:p} subres={subres}"
            ));
        }
    }
    if diag_mapped_tex_enabled() {
        let mc = backing.map_count.load(Ordering::Relaxed);
        if mc == 1 || mc == 4 || mc % 32 == 0 {
            safety::log_line(&format!(
                "NativeMappedTexUpload: img={img:p} sub={subres} wb={written_begin} we={written_end} dst_y={dst_y} subrect={} copied={copied_bytes}B maps={mc} totals=(backings={} subrect={} full={} live={:.2}MiB peak={:.2}MiB)",
                u8::from(src_box.is_some()),
                CNT_IMG_MAPPED_BACKINGS.load(Ordering::Relaxed),
                CNT_IMG_MAPPED_SUBRECT_COPIES.load(Ordering::Relaxed),
                CNT_IMG_MAPPED_FULL_COPIES.load(Ordering::Relaxed),
                LIVE_IMG_MAPPED_UPLOAD_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
                PEAK_IMG_MAPPED_UPLOAD_BYTES.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0),
            ));
        }
    }
}
/// Uploads a linear CPU 2D plane directly into subresource 0 of a native `ID3D12Resource*`
/// (used by native Windows Media Foundation H.264/IYUV video decoding via `AsyncTexPipe`).
pub fn upload_tex2d_plane(
    res_raw: *mut c_void,
    src_ptr: *const u8,
    src_stride: u32,
    width: u32,
    height: u32,
) -> u32 {
    if res_raw.is_null() || src_ptr.is_null() || src_stride == 0 || width == 0 || height == 0 {
        return 0;
    }
    let Some(g) = device::gpu() else {
        return 0;
    };
    let Some(meta) = meta_from_res(res_raw) else {
        return 0;
    };
    let rd = unsafe { meta.res.GetDesc() };
    let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut total_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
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
    if total_bytes == 0 {
        return 0;
    }
    let dst_pitch = fp.Footprint.RowPitch as usize;
    let src_pitch = src_stride as usize;
    let copy_w = (width as usize).min(src_pitch).min(dst_pitch);
    let rows = (height as usize).min(fp.Footprint.Height.max(1) as usize);
    u32::from(crate::tex_cooked::upload_linear_subresources(
        g,
        &meta.res,
        meta.init_layout,
        meta.init_state,
        0,
        std::slice::from_ref(&fp),
        total_bytes,
        |dst_ptr| unsafe {
            let dst_base = dst_ptr.add(fp.Offset as usize);
            if copy_w == src_pitch && copy_w == dst_pitch {
                std::ptr::copy_nonoverlapping(src_ptr, dst_base, copy_w * rows);
            } else {
                for r in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        src_ptr.add(r * src_pitch),
                        dst_base.add(r * dst_pitch),
                        copy_w,
                    );
                }
            }
        },
    ))
}

#[inline]
pub fn rage_state_to_barrier_layout(rage_state: u16, plane: u32) -> i32 {
    unsafe {
        let f: extern "C" fn(u16, u32) -> i32 =
            std::mem::transmute(exe_base() + RVA_RAGE_STATE_TO_LAYOUT);
        f(rage_state & 0x00ff, plane)
    }
}

#[inline]
pub fn default_sync_access_for_layout(layout: i32) -> (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS) {
    match layout {
        -1 => (D3D12_BARRIER_SYNC_NONE, D3D12_BARRIER_ACCESS_NO_ACCESS),
        0 => (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_ACCESS_COMMON),
        1 => (
            D3D12_BARRIER_SYNC(D3D12_BARRIER_SYNC_ALL_SHADING.0 | D3D12_BARRIER_SYNC_COPY.0),
            D3D12_BARRIER_ACCESS(
                D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 | D3D12_BARRIER_ACCESS_COPY_SOURCE.0,
            ),
        ),
        2 => (
            D3D12_BARRIER_SYNC_RENDER_TARGET,
            D3D12_BARRIER_ACCESS_RENDER_TARGET,
        ),
        3 => (
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        ),
        4 => (
            D3D12_BARRIER_SYNC_DEPTH_STENCIL,
            D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE,
        ),
        5 => (
            D3D12_BARRIER_SYNC_DEPTH_STENCIL,
            D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ,
        ),
        6 => (
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
        ),
        7 => (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE),
        8 => (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST),
        9 => (
            D3D12_BARRIER_SYNC_RESOLVE,
            D3D12_BARRIER_ACCESS_RESOLVE_SOURCE,
        ),
        10 => (
            D3D12_BARRIER_SYNC_RESOLVE,
            D3D12_BARRIER_ACCESS_RESOLVE_DEST,
        ),
        11 => (
            D3D12_BARRIER_SYNC_PIXEL_SHADING,
            D3D12_BARRIER_ACCESS_SHADING_RATE_SOURCE,
        ),
        19 => (
            D3D12_BARRIER_SYNC(
                D3D12_BARRIER_SYNC_DEPTH_STENCIL.0
                    | D3D12_BARRIER_SYNC_ALL_SHADING.0
                    | D3D12_BARRIER_SYNC_COPY.0,
            ),
            D3D12_BARRIER_ACCESS(
                D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0
                    | D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0
                    | D3D12_BARRIER_ACCESS_COPY_SOURCE.0,
            ),
        ),
        _ => (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_ACCESS_COMMON),
    }
}

/// Fetches upfront `DepthCompanion` parameters for the explicit pass-end `SV_Depth` write pass.
pub fn get_depth_companion_write_params(
    res_raw: *mut c_void,
) -> Option<(
    ID3D12Resource,
    ID3D12Resource,
    u32,
    u32,
    u32,
    D3D12_CPU_DESCRIPTOR_HANDLE,
    u32,
    u32,
)> {
    let m = meta_from_res(res_raw)?;
    let dc = m.depth_companion.as_ref()?;
    Some((
        m.res.clone(),
        dc.res.clone(),
        dc.uav_view_fmt.load(Ordering::Acquire),
        dc.res_fmt,
        dc.dsv_fmt,
        dc.writable_dsv,
        dc.width,
        dc.height,
    ))
}

// =============================================================================
// P0a-2: Native Replacements for `xg_xs.dll` Callers (zero xg_xs.dll COM interfaces!)
// Replaces `0x003441f0` (SparseTilingInfo), `0x00979c40` (`sga::TextureMapper::Init`),
// `0x055acdd0` (`GetTexelOffset`), `0x02484b70` (`CopyInto`), `0x00979e30` (`CopyFrom`).
// =============================================================================

fn build_tex_layout(d: &SgaImageSpec, force_64kb: bool) -> Option<crate::tex_layout::Texture> {
    use crate::tex_layout::{Dimension, Swizzle, Texture, TextureDesc};
    let dim_e = match d.dim {
        2 => Dimension::Tex1d,
        3 => Dimension::Tex2d,
        4 => Dimension::Tex3d,
        _ => return None,
    };
    let lcode = d.xg_layout_code();
    let swizzle = if force_64kb {
        Swizzle::SW_64KB_S
    } else if lcode == 1 || lcode == 0 {
        Swizzle::LINEAR
    } else if (lcode & !0xFF) == 0x100 {
        Swizzle(lcode & 0xFF)
    } else {
        Swizzle::LINEAR
    };
    let mut w = d.width.max(1);
    let mut h = d.height.max(1);
    if matches!(d.format, 70..=84 | 94..=99) && d.dim >= 3 {
        w = (w + 3) & !3;
        h = (h + 3) & !3;
    }
    Texture::new(&TextureDesc {
        dimension: dim_e,
        width: w,
        height: h,
        depth_or_array: d.depth_or_array.max(1) as u32,
        mips: d.mips.max(1) as u32,
        format: d.format,
        samples: d.samples.max(1),
        swizzle,
    })
    .ok()
}

/// Pure PC Native v2 `SparseTilingInfo` entry (shared `pc_v2_layout`, ZERO `tex_layout`, ZERO GPU calls).
/// Kept explicitly separate from default legacy `0x50` `query_sparse_tiling` until full R2-09 cutover.
#[allow(dead_code)]
pub fn query_sparse_tiling_pc_v2(img_desc: *const u8, out_info: *mut u8) -> u8 {
    match unsafe { crate::pc_v2_tex::query_sparse_tiling_pc_v2_raw(img_desc, out_info) } {
        Ok(()) => 1,
        Err(_) => 0,
    }
}

/// Replaces `0x003441f0` (fills 32B `SparseTilingInfo` directly without `XGCreateTextureComputer`).
/// Legacy `0x50` default path retained intact until R2-09 full cutover.
pub extern "C" fn query_sparse_tiling(img_desc: *const u8, out_info: *mut u8) -> u8 {
    use crate::tex_layout::{Dimension, Layout, Swizzle};
    if img_desc.is_null() || out_info.is_null() {
        return 0;
    }
    if (unsafe { *img_desc.add(0x0c) } & 0x10) == 0 {
        return 0;
    }
    let spec = unsafe { SgaImageSpec::from_raw(img_desc, 8) };
    let Some(tex) = build_tex_layout(&spec, false) else {
        return 0;
    };
    let Some(p0) = tex.planes.first() else {
        return 0;
    };
    let fallback_layout;
    let l = if p0.layout.desc.swizzle.block_log2() == Some(16) {
        &p0.layout
    } else {
        let mut d64 = p0.layout.desc;
        d64.swizzle = Swizzle::SW_64KB_S;
        match Layout::new(&d64) {
            Ok(built) => {
                fallback_layout = built;
                &fallback_layout
            }
            Err(_) => &p0.layout,
        }
    };
    let total_mips = (l.mips.len() as u32).max(1);
    let is_3d = l.desc.dimension == Dimension::Tex3d;
    let array_slices = if is_3d { 1 } else { l.slices.max(1) };
    let tiles_per_slice = if is_3d {
        (l.size.div_ceil(65536)).max(1) as u32
    } else {
        (l.slice_size.div_ceil(65536)).max(1) as u32
    };
    let total_tiles = tiles_per_slice.saturating_mul(array_slices).max(1);
    let mut num_std = l.first_tail_mip.min(total_mips);
    let mut num_packed = total_mips.saturating_sub(num_std);
    if num_packed > 0 && num_std > 5 {
        num_packed += num_std - 5;
        num_std = 5;
    } else if num_packed == 0 && num_std > 6 {
        num_packed = num_std - 5;
        num_std = 5;
    }
    unsafe { std::ptr::write_bytes(out_info, 0, 32) };
    let total_m = (num_std + num_packed) as u8;
    let std_m = num_std as u8;
    unsafe {
        *out_info.add(0x18) = total_m;
        *out_info.add(0x19) = std_m;
    }
    let slots_needed = num_std + u32::from(num_packed > 0);
    if slots_needed >= 7 {
        return 0;
    }
    let mut sum_std_tiles = 0u32;
    for mip in 0..num_std {
        let m = &l.mips[mip as usize];
        let mut w_tiles = (m.pitch / l.block[0].max(1)).max(1);
        let h_tiles = (m.rows / l.block[1].max(1)).max(1);
        let d_tiles = if is_3d {
            (m.depth_pitch / l.block[2].max(1)).max(1)
        } else {
            1
        };
        if is_3d && d_tiles > 1 {
            w_tiles = w_tiles.saturating_mul(d_tiles);
        }
        let start_tile = (m.offset / 65536) as u32;
        sum_std_tiles = sum_std_tiles.saturating_add((h_tiles & 0xFF).saturating_mul(w_tiles));
        let packed = ((h_tiles & 0xFF) << 24) | ((w_tiles & 0xFF) << 16) | (start_tile & 0xFFFF);
        unsafe { std::ptr::write_unaligned(out_info.add((mip as usize) * 4) as *mut u32, packed) };
    }
    let is_3d_desc = unsafe { *img_desc.add(6) } == 3;
    let img_slices = if is_3d_desc {
        1u16
    } else {
        unsafe { std::ptr::read_unaligned(img_desc.add(4) as *const u16) }.max(1)
    };
    let tps = total_tiles / (img_slices as u32);
    unsafe {
        std::ptr::write_unaligned(out_info.add(0x1a) as *mut u16, total_tiles as u16);
        std::ptr::write_unaligned(out_info.add(0x1c) as *mut u16, tps as u16);
        std::ptr::write_unaligned(out_info.add(0x1e) as *mut u16, img_slices);
        if total_m > std_m {
            let packed_t = tps.saturating_sub(sum_std_tiles);
            *out_info.add((std_m as usize) * 4 + 2) = packed_t as u8;
            *out_info.add((std_m as usize) * 4 + 3) = 1;
        }
    }
    1
}

/// Inline `sub_base_off` storage inside `sga::TextureMapper`'s unused alignment padding
/// slots (`+0x34` low `u32`, `+0x1c` high `u32`, verified unused in `0x00979c40` & `0x018ef710`).
#[inline]
unsafe fn tex_mapper_set_base_off(this: *mut u8, off: usize) {
    let v = off as u64;
    unsafe {
        *(this.add(0x34) as *mut u32) = v as u32;
        *(this.add(0x1c) as *mut u32) = (v >> 32) as u32;
    }
}

#[inline]
unsafe fn tex_mapper_get_base_off(this: *const u8) -> usize {
    let lo = unsafe { *(this.add(0x34) as *const u32) } as u64;
    let hi = unsafe { *(this.add(0x1c) as *const u32) } as u64;
    ((hi << 32) | lo) as usize
}

/// Replaces `0x00979c40` (`sga::TextureMapper::Init` — native PC `ID3D12Device::GetCopyableFootprints`,
/// ZERO `XGTextureAddressComputer`, ZERO Xbox RDNA2 layout math, stores all fields inline in `sga::TextureMapper`).
pub extern "C" fn tex_mapper_init(
    this: *mut u8,
    img_desc: *const u8,
    usage: u32,
    mip: u32,
    slice: u32,
) -> u8 {
    if this.is_null() || img_desc.is_null() {
        return 0;
    }
    let Some(g) = device::gpu() else {
        return 0;
    };
    let spec = unsafe { SgaImageSpec::from_raw(img_desc, usage) };
    let Some(sl) = compute_native_copyable_footprints(g, &spec) else {
        return 0;
    };
    let m_idx = mip.min(sl.mips.saturating_sub(1));
    let s_idx = slice.min(sl.slices.saturating_sub(1));
    let si = (s_idx.saturating_mul(sl.mips).saturating_add(m_idx) as usize)
        .min(sl.footprints.len().saturating_sub(1));
    let fp = sl.footprints[si];
    let rows = sl.num_rows[si].max(1) as usize;
    let packed_row = sl.row_sizes[si] as usize;
    let row_pitch = (fp.Footprint.RowPitch as usize).max(packed_row);
    let depth = fp.Footprint.Depth.max(1) as usize;
    let packed_slice = packed_row.saturating_mul(rows);
    let slice_pitch = row_pitch.saturating_mul(rows);
    let sub_size = slice_pitch.saturating_mul(depth);
    let sub_base_off = fp.Offset as usize;
    let bpe = crate::tex_layout::format(spec.format).map_or(4, |f| f.bytes as usize);
    let mips_in_img = unsafe { *img_desc.add(0x0a) } as u32;
    let subresource = slice.saturating_mul(mips_in_img.max(sl.mips)).saturating_add(mip);

    unsafe {
        *(this.add(0x08) as *mut u64) = 0; // null -> dtor 0x018ef710 skips COM Release
        *(this.add(0x10) as *mut u32) = row_pitch as u32;
        *(this.add(0x14) as *mut u32) = mip;
        *(this.add(0x18) as *mut u32) = subresource;
        *(this.add(0x20) as *mut u32) = packed_row as u32;
        *(this.add(0x24) as *mut u32) = packed_slice as u32;
        *(this.add(0x28) as *mut u32) = rows as u32;
        *(this.add(0x2c) as *mut u32) = depth as u32;
        *(this.add(0x30) as *mut u32) = bpe as u32;
        *(this.add(0x38) as *mut u64) = sub_size as u64;
        *(this.add(0x40) as *mut u64) = slice_pitch as u64;
        tex_mapper_set_base_off(this, sub_base_off);
    }
    1
}

/// Replaces `0x055acdd0` (`sga::TextureMapper::GetTexelOffsetBytes`).
pub extern "C" fn tex_mapper_get_offset(
    this: *const u8,
    x: u32,
    y: u32,
    z: u32,
    _sample: u32,
) -> u64 {
    if this.is_null() {
        return 0;
    }
    let sub_base_off = unsafe { tex_mapper_get_base_off(this) } as u64;
    let row_pitch = unsafe { *(this.add(0x10) as *const u32) } as u64;
    let slice_pitch = unsafe { *(this.add(0x40) as *const u64) };
    let bpe = unsafe { *(this.add(0x30) as *const u32) } as u64;
    sub_base_off + (z as u64) * slice_pitch + (y as u64) * row_pitch + (x as u64) * bpe
}

/// Replaces `0x02484b70` (`sga::TextureMapper::CopyIntoSubresource`).
pub extern "C" fn tex_mapper_copy_into(
    this: *const u8,
    dst_base: *mut u8,
    src_linear: *const u8,
) -> u8 {
    if this.is_null() || dst_base.is_null() || src_linear.is_null() {
        return 0;
    }
    let sub_base_off = unsafe { tex_mapper_get_base_off(this) };
    let row_pitch = unsafe { *(this.add(0x10) as *const u32) } as usize;
    let packed_row = unsafe { *(this.add(0x20) as *const u32) } as usize;
    let packed_slice = unsafe { *(this.add(0x24) as *const u32) } as usize;
    let height = unsafe { *(this.add(0x28) as *const u32) } as usize;
    let depth = unsafe { *(this.add(0x2c) as *const u32) } as usize;
    let slice_pitch = unsafe { *(this.add(0x40) as *const u64) } as usize;
    if packed_row == 0 || height == 0 || depth == 0 {
        return 0;
    }
    for z in 0..depth {
        let s_z = z * packed_slice;
        let d_z = sub_base_off + z * slice_pitch;
        for y in 0..height {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src_linear.add(s_z + y * packed_row),
                    dst_base.add(d_z + y * row_pitch),
                    packed_row,
                );
            }
        }
    }
    1
}

/// Replaces `0x00979e30` (`sga::TextureMapper::CopyFromSubresource`).
pub extern "C" fn tex_mapper_copy_from(
    this: *const u8,
    dst_linear: *mut u8,
    src_base: *const u8,
) -> u8 {
    if this.is_null() || dst_linear.is_null() || src_base.is_null() {
        return 0;
    }
    let sub_base_off = unsafe { tex_mapper_get_base_off(this) };
    let row_pitch = unsafe { *(this.add(0x10) as *const u32) } as usize;
    let packed_row = unsafe { *(this.add(0x20) as *const u32) } as usize;
    let packed_slice = unsafe { *(this.add(0x24) as *const u32) } as usize;
    let height = unsafe { *(this.add(0x28) as *const u32) } as usize;
    let depth = unsafe { *(this.add(0x2c) as *const u32) } as usize;
    let slice_pitch = unsafe { *(this.add(0x40) as *const u64) } as usize;
    if packed_row == 0 || height == 0 || depth == 0 {
        return 0;
    }
    for z in 0..depth {
        let s_z = sub_base_off + z * slice_pitch;
        let d_z = z * packed_slice;
        for y in 0..height {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src_base.add(s_z + y * row_pitch),
                    dst_linear.add(d_z + y * packed_row),
                    packed_row,
                );
            }
        }
    }
    1
}

/// Replaces `0x0555e9e0` (`sga::FillTextureCopyLocation` — fills standard PC `D3D12_TEXTURE_COPY_LOCATION`
/// using native `ID3D12Device::GetCopyableFootprints` for linear staging buffers and direct
/// `SubresourceIndex` math for GPU textures; eliminates Xbox `0x05121980` layout wrapper).
pub unsafe extern "C" fn fill_tex_copy_loc(
    out: *mut u8,
    view_sub: *const u16,
    mip_delta: u32,
    slice_delta: u32,
    plane_delta: u32,
    img: *const u8,
) {
    if out.is_null() || view_sub.is_null() || img.is_null() {
        return;
    }
    let w0 = unsafe { *view_sub } as u32;
    let mip = (w0 & 0xf).saturating_add(mip_delta);
    let plane = plane_delta.saturating_add((w0 >> 4) & 1);
    let d3d_res = unsafe { *(img.add(0x20) as *const *mut c_void) };
    let usage = unsafe { *(img.add(0x0e) as *const u16) };
    let cpu_acc = (unsafe { *img.add(0x10) } >> 3) & 3;
    let is_placed = (usage == 0x100 || (usage & 0x200) != 0) && (cpu_acc == 1 || cpu_acc == 2);

    unsafe {
        *(out as *mut *mut c_void) = d3d_res;
    }
    if !is_placed {
        let slice = (w0 >> 5).saturating_add(slice_delta);
        let w2 = unsafe { *view_sub.add(2) } as u32;
        let num_mips = w2 >> 12;
        let num_slices = w2 & 0xfff;
        let subres = plane
            .saturating_mul(num_slices)
            .saturating_add(slice)
            .saturating_mul(num_mips)
            .saturating_add(mip);
        unsafe {
            *(out.add(0x08) as *mut u32) = 0; // D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX
            *(out.add(0x10) as *mut u32) = subres;
        }
        return;
    }
    let slice = slice_delta;
    let mip_idx = mip_delta;
    let fp = if let Some(meta) = meta_from_res(d3d_res)
        && let Some(ref sl) = meta.staging_layout
    {
        let si = ((plane.saturating_mul(sl.slices).saturating_add(slice))
            .saturating_mul(sl.mips)
            .saturating_add(mip_idx)) as usize;
        sl.footprints
            .get(si)
            .copied()
            .or_else(|| sl.footprints.first().copied())
    } else if let Some(g) = device::gpu() {
        let spec = unsafe { SgaImageSpec::from_raw(img.add(0x38), usage as u32) };
        compute_native_copyable_footprints(g, &spec).and_then(|sl| {
            let si = ((plane.saturating_mul(sl.slices).saturating_add(slice))
                .saturating_mul(sl.mips)
                .saturating_add(mip_idx)) as usize;
            sl.footprints
                .get(si)
                .copied()
                .or_else(|| sl.footprints.first().copied())
        })
    } else {
        None
    };
    if let Some(fp) = fp {
        unsafe {
            *(out.add(0x08) as *mut u32) = 1; // D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT
            *(out.add(0x10) as *mut D3D12_PLACED_SUBRESOURCE_FOOTPRINT) = fp;
        }
    } else {
        unsafe {
            *(out.add(0x08) as *mut u32) = 0;
            *(out.add(0x10) as *mut u32) = 0;
        }
    }
}

/// Pure PC Native v2 `.ttpf` stream allocation query (shared `pc_v2_layout`, ZERO `tex_layout`).
/// Kept explicitly separate from default legacy `0x50` `tex_stream_alloc_info` until full R2-09 cutover.
#[allow(dead_code)]
pub fn tex_stream_alloc_info_pc_v2(
    img_desc: *const u8,
    out_size: *mut u32,
    out_align: *mut u32,
) -> Result<u8, crate::pc_v2_layout::LayoutReject> {
    let Some((desc, swizzle_code, flags_0c)) =
        (unsafe { crate::pc_v2_tex::pc_tex_desc_from_img_desc(img_desc) })
    else {
        return Err(crate::pc_v2_layout::LayoutReject::InvalidExtent {
            width: 0,
            height: 0,
            depth_or_array: 0,
            mips: 0,
        });
    };
    let is_sparse_64kb = (flags_0c & 0x10) != 0;
    let (sz, align) = crate::pc_v2_tex::stream_alloc_info_pc_v2(&desc, is_sparse_64kb)?;
    unsafe {
        if !out_size.is_null() {
            *out_size = sz;
        }
        if !out_align.is_null() {
            *out_align = align;
        }
    }
    Ok(swizzle_code)
}

/// Replaces `0x051fbd80` (`sga::GetImageStreamedByteSize` — archive decompression / virtual
/// memory byte footprint for read-only `.rpf` / `.ttpf` streamed textures; real PC VRAM resources
/// call Windows `ID3D12Device::GetResourceAllocationInfo` directly).
pub extern "C" fn tex_stream_alloc_info(
    img_desc: *const u8,
    usage: u32,
    out_size: *mut u32,
    out_align: *mut u32,
) -> u8 {
    use crate::tex_layout::{Dimension, Swizzle, Texture, TextureDesc};
    if img_desc.is_null() {
        return 0;
    }
    let spec = unsafe { SgaImageSpec::from_raw(img_desc, usage) };
    let mut cw = spec.width.max(1);
    let mut ch = if spec.dim == 2 { 1 } else { spec.height.max(1) };
    if matches!(spec.format, 70..=84 | 94..=99) && spec.dim >= 3 {
        cw = (cw + 3) & !3;
        ch = (ch + 3) & !3;
    }
    if (spec.flags_0c & 0x80) != 0 {
        let cspec = crate::tex_cooked::CookedTexSpec {
            dimension: spec.dim,
            width: cw,
            height: ch,
            orig_width: spec.width.max(1),
            orig_height: if spec.dim == 2 { 1 } else { spec.height.max(1) },
            depth_or_array: spec.depth_or_array.max(1),
            mips: spec.mips.max(1),
            format: spec.format,
            layout: crate::tex_cooked::LAYOUT_PC_D3D12_FOOTPRINT,
        };
        let total = crate::tex_cooked::pc_d3d12_total_bytes(&cspec).unwrap_or(65536);
        let sz = ((total.max(4096) + 4095) & !4095) as u32;
        unsafe {
            if !out_size.is_null() {
                *out_size = sz;
            }
            if !out_align.is_null() {
                *out_align = 4096;
            }
        }
        return spec.swizzle_code;
    }
    let dim_e = match spec.dim {
        2 => Dimension::Tex1d,
        3 => Dimension::Tex2d,
        4 => Dimension::Tex3d,
        _ => Dimension::Tex2d,
    };
    let is_uav_only_2d_ff =
        (usage & 0xe0) == 0x80 && spec.swizzle_code == 0xff && spec.dim_code == 1;
    let swizzle = if spec.swizzle_code == 0 && (spec.flags_0c & 0x10) == 0 {
        Swizzle::LINEAR
    } else if is_uav_only_2d_ff {
        Swizzle(2)
    } else if (spec.flags_0c & 0x10) != 0 {
        Swizzle(10) // SW_64KB_D (matches cook_ttpf.rs:51 & xg_layout_code 0x10a)
    } else if spec.swizzle_code != 0 && spec.swizzle_code != 0xff {
        Swizzle(spec.swizzle_code as u32)
    } else {
        Swizzle::SW_4KB_S
    };
    let (w, h) = if (spec.flags_0c & 0x40) != 0 {
        (spec.width.max(1), spec.height.max(1))
    } else {
        (cw, ch)
    };
    let (sz, align) = match Texture::new(&TextureDesc {
        dimension: dim_e,
        width: w,
        height: h,
        depth_or_array: spec.depth_or_array.max(1) as u32,
        mips: spec.mips.max(1) as u32,
        format: spec.format,
        samples: spec.samples.max(1),
        swizzle,
    }) {
        Ok(t) => {
            let a = t.alignment.max(4096);
            let s = (t.size.max(4096) + a - 1) & !(a - 1);
            (s as u32, a as u32)
        }
        Err(_) => (65536u32, 65536u32),
    };
    unsafe {
        if !out_size.is_null() {
            *out_size = sz;
        }
        if !out_align.is_null() {
            *out_align = align;
        }
    }
    spec.swizzle_code
}

// =============================================================================
// Creation-Time Persistent-Mapped `D3D12_HEAP_TYPE_READBACK` Views & Items
// =============================================================================

fn create_readback_view_for_resource(
    g: &device::NativeGpu,
    src_res: &ID3D12Resource,
    src_init_layout: i32,
    min_bytes: u64,
) -> Option<Arc<NativeReadbackView>> {
    let rd = unsafe { src_res.GetDesc() };
    let mips = rd.MipLevels.max(1) as u32;
    let slices = if rd.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1u32
    } else {
        rd.DepthOrArraySize.max(1) as u32
    };
    let total_subs = (mips * slices).max(1) as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); total_subs];
    let mut total_bytes = 0u64;
    unsafe {
        g.device.GetCopyableFootprints(
            &rd,
            0,
            total_subs as u32,
            0,
            Some(footprints.as_mut_ptr()),
            None,
            None,
            Some(&mut total_bytes),
        );
    }
    let byte_len = ((total_bytes.max(min_bytes).max(256)) + 255) & !255;
    let bdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: byte_len,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        ..Default::default()
    };
    let mut res_opt: Option<ID3D12Resource> = None;
    if unsafe {
        g.device.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &bdesc,
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut res_opt,
        )
    }
    .is_err()
    {
        return None;
    }
    let res = res_opt?;
    if crate::diag_ar::prio_enabled() {
        crate::diag_ar::maybe_prio(&g.device, &res, &hp, bdesc.Flags);
    }
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::ImgReadback);
    }
    let mut mp: *mut c_void = std::ptr::null_mut();
    if unsafe { res.Map(0, None, Some(&mut mp)) }.is_err() || mp.is_null() {
        return None;
    }
    unsafe {
        std::ptr::write_bytes(mp as *mut u8, 0, byte_len as usize);
    }
    LIVE_IMG_READBACK_BYTES.fetch_add(byte_len, Ordering::Relaxed);
    Some(Arc::new(NativeReadbackView {
        res,
        mapped_ptr: mp as u64,
        byte_len,
        src_init_layout,
        footprints,
    }))
}

/// Build-time creation replacement (`0x0291347b`, `0x01fe2ec5`, `0x04f41a04`, `0x04f41a20`):
/// attaches a persistent-mapped `D3D12_HEAP_TYPE_READBACK` buffer (256-byte row alignment)
/// directly to `d3d_res` at creation time and returns its CPU pointer.
pub extern "C" fn alloc_cpu_readback_view(fallback_addr: u64, d3d_res: *mut c_void) -> u64 {
    if !d3d_res.is_null() {
        if let Some(m) = meta_from_res(d3d_res) {
            if m.is_staging_buf {
                return m.mapped_cpu;
            }
            if fallback_addr != 0 {
                return fallback_addr;
            }
            let mut guard = m.readback_view.lock();
            if guard.is_none() {
                if let Some(g) = device::gpu() {
                    *guard = create_readback_view_for_resource(g, &m.res, m.init_layout, 0);
                }
            }
            return guard.as_ref().map_or(0, |rb| rb.mapped_ptr);
        }
    }
    fallback_addr
}

/// Build-time creation wrapper for `0x02926120` (`call 0x029134b0` in `0x029260e0`):
/// creates the `64x64 R8G8_UNORM` Water Query Item target and binds its persistent-mapped
/// `D3D12_HEAP_TYPE_READBACK` buffer at creation time.
pub unsafe extern "C" fn water_query_target_create_square(
    target_out: *mut *mut u8,
    fmt: u8,
    size: u32,
    a3: u64,
    a4: u32,
) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let create_sq: unsafe extern "C" fn(*mut *mut u8, u8, u32, u64, u32) =
        unsafe { std::mem::transmute(base + 0x0291_34b0) };
    unsafe { create_sq(target_out, fmt, size, a3, a4) };
    if target_out.is_null() {
        return;
    }
    let rt = unsafe { *target_out };
    if rt.is_null() {
        return;
    }
    let img = unsafe { *(rt.add(0x08) as *const *mut u8) };
    if img.is_null() {
        return;
    }
    let d3d_res = unsafe { *(img.add(0x20) as *const *mut c_void) };
    let _ = alloc_cpu_readback_view(0, d3d_res);
}

/// Build-time tail replacement for `0x00979af9` (`xmem_readback_item_alloc_dest_q`):
/// allocates a persistent-mapped `D3D12_HEAP_TYPE_READBACK` buffer for `[item + 0x30]`
/// and stores its CPU pointer into `[item + 0x50]` and `[item + 0x18]`.
pub unsafe extern "C" fn readback_item_alloc_dest(item: *mut u8) {
    if item.is_null() {
        return;
    }
    let src_img = unsafe { *(item.add(0x30) as *const *mut u8) };
    if src_img.is_null() {
        return;
    }
    let d3d_res = unsafe { *(src_img.add(0x20) as *const *mut c_void) };
    if d3d_res.is_null() {
        return;
    }
    let Some(g) = device::gpu() else { return };
    let Some(src_res) = (unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&d3d_res) })
    else {
        return;
    };
    let src_lay = meta_from_res(d3d_res).map_or(0, |m| m.init_layout);
    let min_bytes = unsafe { *(item.add(0x24) as *const u32) as u64 };
    let Some(rb) = create_readback_view_for_resource(g, src_res, src_lay, min_bytes) else {
        return;
    };
    let ptr = rb.mapped_ptr;
    unsafe {
        *(item.add(0x50) as *mut u64) = ptr;
        *(item.add(0x18) as *mut u64) = ptr;
        *(item.add(0x24) as *mut u32) = rb.byte_len as u32;
        // `0x00979af4: call 0x0019c380` stores `sga::TextureMapper*` at `[item + 0x38]`
        // (`[item + 0x08..0x16]` = `ImageDesc`, `[item + 0x24]` = `u32 size`, `[item + 0x30]` = `src_img`).
        let mapper = *(item.add(0x38) as *const *mut u8);
        let sub_idx = if !mapper.is_null() {
            (*(mapper.add(0x18) as *const u32) as usize)
                .min(rb.footprints.len().saturating_sub(1))
        } else {
            0
        };
        if let Some(fp) = rb.footprints.get(sub_idx) {
            let rp = fp.Footprint.RowPitch;
            if rp > 0 {
                *(item.add(0x58) as *mut u32) = rp;
                if !mapper.is_null() {
                    let h = (*(mapper.add(0x28) as *const u32) as usize).max(1);
                    let d = (*(mapper.add(0x2c) as *const u32) as usize).max(1);
                    let sp = (rp as usize) * h;
                    *(mapper.add(0x10) as *mut u32) = rp;
                    *(mapper.add(0x38) as *mut u64) = (sp * d) as u64;
                    *(mapper.add(0x40) as *mut u64) = sp as u64;
                    tex_mapper_set_base_off(mapper, fp.Offset as usize);
                }
            }
        }
    }
    readback_item_bufs().lock().insert(ptr, rb);
}

/// Replaces `0x01f79130` (`tex_readback_item_free_copy_dest_q`): fence-retires the
/// `D3D12_HEAP_TYPE_READBACK` buffer bound at `[item + 0x50]`.
pub unsafe extern "C" fn readback_item_free_dest(item: *mut u8) {
    if item.is_null() {
        return;
    }
    let ptr = unsafe { *(item.add(0x50) as *const u64) };
    if ptr == 0 {
        return;
    }
    unsafe {
        *(item.add(0x50) as *mut u64) = 0;
    }
    if let Some(rb) = readback_item_bufs().lock().remove(&ptr) {
        let _ = LIVE_IMG_READBACK_BYTES.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |c| Some(c.saturating_sub(rb.byte_len)),
        );
        retire::enqueue_resource(rb.res.clone());
    }
}

pub fn lookup_readback_item_buf(mapped_ptr: u64) -> Option<Arc<NativeReadbackView>> {
    if mapped_ptr == 0 {
        return None;
    }
    readback_item_bufs().lock().get(&mapped_ptr).cloned()
}

pub fn lookup_image_readback_target(
    img: *mut u8,
) -> Option<(ID3D12Resource, Arc<NativeReadbackView>)> {
    if img.is_null() {
        return None;
    }
    let d3d_res = unsafe { *(img.add(0x20) as *const *mut c_void) };
    let meta = meta_from_res(d3d_res)?;
    let rb = meta.readback_view.lock().as_ref()?.clone();
    Some((meta.res.clone(), rb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D12::D3D12_SUBRESOURCE_FOOTPRINT;

    fn mk_fp(fmt: i32, width: u32, height: u32, depth: u32, row_pitch: u32) -> D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT(fmt),
                Width: width,
                Height: height,
                Depth: depth,
                RowPitch: row_pitch,
            },
        }
    }

    #[test]
    fn compute_dirty_row_box_handles_r8_glyph_atlas_and_scaleform_zero_range() {
        // 1024x1024 R8_UNORM (fmt=61), RowPitch=1024, num_rows=1024.
        let fp = mk_fp(61, 1024, 1024, 1, 1024);
        // Scaleform MappedTexture::Unmap passes written_begin=0, written_end=0 -> full copy.
        assert_eq!(compute_dirty_row_box(&fp, 1024, 0, 0), (0, None));
        // Partial glyph band written on rows 32..48 (even with mid-row start/end bytes).
        let (dst_y, box_opt) = compute_dirty_row_box(&fp, 1024, 32 * 1024 + 17, 47 * 1024 + 500);
        assert_eq!(dst_y, 32);
        let b = box_opt.expect("partial dirty row band");
        assert_eq!((b.left, b.top, b.right, b.bottom, b.front, b.back), (0, 32, 1024, 48, 0, 1));
        // Full range collapses to (0, None).
        assert_eq!(compute_dirty_row_box(&fp, 1024, 0, 1024 * 1024), (0, None));
        // Out-of-bounds or inverted range safely falls back to full copy.
        assert_eq!(compute_dirty_row_box(&fp, 1024, 500, 100), (0, None));
        assert_eq!(compute_dirty_row_box(&fp, 1024, 2 * 1024 * 1024, 3 * 1024 * 1024), (0, None));
    }

    #[test]
    fn compute_dirty_row_box_aligns_bc7_rows_to_4_texel_blocks_and_falls_back_on_3d() {
        // 128x128 BC7_UNORM (fmt=98): 32 block rows, RowPitch=512 (32 blocks * 16B).
        let fp_bc = mk_fp(98, 128, 128, 1, 512);
        let (dst_y, box_opt) = compute_dirty_row_box(&fp_bc, 32, 5 * 512 + 16, 9 * 512 + 1);
        assert_eq!(dst_y, 20);
        let b = box_opt.expect("BC7 block-aligned dirty band");
        assert_eq!((b.left, b.top, b.right, b.bottom, b.front, b.back), (0, 20, 128, 40, 0, 1));
        assert_eq!(b.top & 3, 0);
        assert_eq!(b.bottom & 3, 0);

        // 3D texture always falls back to full subresource copy.
        let fp_3d = mk_fp(28, 64, 64, 8, 256);
        assert_eq!(compute_dirty_row_box(&fp_3d, 64, 256, 512), (0, None));
    }
}
