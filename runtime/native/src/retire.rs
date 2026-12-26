//! Phase 1.3: Fence-Gated Deferred Release Ring (`RetireRing`).
//!
//! Replaces RAGE's immediate `0x00108660` (`IUnknown::Release`) and backs native
//! `sga::Buffer` / `sga::Image` / slab sub-block reclamation with real D3D12 fence
//! completion checks — zero premature GPU use-after-free, zero frame leaks.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use windows::Win32::Graphics::Direct3D12::{ID3D12Heap, ID3D12PipelineState, ID3D12Resource};

use crate::{device, safety};

/// Keep retired GPU resources alive for at least 4 full Present frames AND until EVERY registered
/// GPU queue (`Q_DIRECT_0`, `Q_UPLOAD`, `Q_COMPUTE_0/1/2/3`, `Q_COPY_0`) has completed all work
/// submitted at retirement time (including any open `UploadDmaRing` batch flushed beforehand).
const RETIRE_FRAME_LAG: u64 = 4;

#[derive(Clone, Copy)]
struct RetireStamp {
    target_frame: u64,
    buf_upload_fv: u64,
    fvs: safety::AllQueueFvs,
}

impl RetireStamp {
    #[inline]
    fn capture() -> Self {
        Self {
            target_frame: crate::present::current_frame().saturating_add(RETIRE_FRAME_LAG),
            buf_upload_fv: crate::buffer::capture_upload_dma_fv(),
            fvs: safety::capture_all_queue_fvs(),
        }
    }

    #[inline]
    fn is_ready(&self, cur_frame: u64, upload_done: u64) -> Option<bool> {
        if cur_frame < self.target_frame {
            return Some(false);
        }
        if self.buf_upload_fv > 0 && upload_done < self.buf_upload_fv {
            return Some(false);
        }
        safety::all_queues_completed(&self.fvs)
    }
}

enum RetiredItem {
    ComRaw(usize),
    Resource(ID3D12Resource),
    PipelineState(ID3D12PipelineState),
    Heap(Arc<ID3D12Heap>),
    SlabBlock {
        is_default: bool,
        slab_idx: usize,
        offset: u64,
        size: u64,
    },
    RtasSlabBlock {
        slab_idx: usize,
        offset: u64,
        size: u64,
    },
    BvhWbSlabBlock {
        slab_idx: usize,
        offset: u64,
        size: u64,
    },
    DedBufRecycle {
        kind: u8,
        size: u64,
        res: ID3D12Resource,
        gpu_va: u64,
        mapped_cpu: u64,
    },
}

struct RetireState {
    queue: VecDeque<(RetireStamp, RetiredItem)>,
}

static RETIRE: OnceLock<Mutex<RetireState>> = OnceLock::new();
static TOTAL_ENQUEUED: AtomicU64 = AtomicU64::new(0);
static TOTAL_RECLAIMED: AtomicU64 = AtomicU64::new(0);

#[inline]
fn ring() -> &'static Mutex<RetireState> {
    RETIRE.get_or_init(|| {
        Mutex::new(RetireState {
            queue: VecDeque::with_capacity(512),
        })
    })
}

use windows_core::Interface;

#[inline]
unsafe fn release_raw_com(raw: usize) {
    if raw == 0 || crate::pipeline::is_tagged_pso_handle(raw) {
        return;
    }
    let obj = raw as *mut c_void;
    unsafe {
        let vtbl = *(obj as *const *const usize);
        if !vtbl.is_null() {
            let rel: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
            let left = rel(obj);
            if safety::diag_com_audit_enabled() {
                crate::pipeline::diag_on_retire_com_release(raw, left);
            }
            if left == 1 {
                crate::descriptors::maybe_unregister_last_heap_ref(raw);
            }
            if left <= 4 {
                crate::cmdlist::maybe_unregister_last_cl_ref(raw, left);
            }
            if left == 0 {
                crate::buffer::on_com_resource_destroyed(raw);
                crate::tex_cooked::on_com_resource_destroyed(raw);
            }
        }
    }
}

#[inline]
fn release_d3d_resource(res: ID3D12Resource) {
    let raw = res.into_raw() as usize;
    if raw == 0 {
        return;
    }
    let obj = raw as *mut c_void;
    unsafe {
        let vtbl = *(obj as *const *const usize);
        if !vtbl.is_null() {
            let rel: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
            let left = rel(obj);
            if left == 0 {
                crate::buffer::on_com_resource_destroyed(raw);
                crate::tex_cooked::on_com_resource_destroyed(raw);
            }
        }
    }
}

struct AsyncDropBatch {
    com_raws: Vec<usize>,
    resources: Vec<ID3D12Resource>,
    psos: Vec<ID3D12PipelineState>,
    heaps: Vec<Arc<ID3D12Heap>>,
    raw_heaps: Vec<ID3D12Heap>,
}

static ASYNC_DROP_TX: OnceLock<std::sync::mpsc::Sender<AsyncDropBatch>> = OnceLock::new();

fn execute_drop_batch(batch: AsyncDropBatch) {
    for raw in batch.com_raws {
        unsafe { release_raw_com(raw) };
    }
    for res in batch.resources {
        release_d3d_resource(res);
    }
    drop(batch.psos);
    drop(batch.heaps);
    drop(batch.raw_heaps);
}

/// Offloads synchronous WDDM `NtGdiDdDDIDestroyAllocation2` / `FreeGpuVirtualAddress` calls for
/// fence-completed `ID3D12Resource`s (and backing `ID3D12Heap`s, strictly AFTER resources) off the
/// Present and streaming worker threads.
pub fn drop_resources_async(batch: Vec<ID3D12Resource>) {
    drop_com_resources_and_heaps_async(Vec::new(), batch, Vec::new(), Vec::new(), Vec::new());
}

/// Offloads synchronous WDDM teardown of emptied `ID3D12Heap`s off render/streaming threads.
pub fn drop_heaps_async(batch: Vec<ID3D12Heap>) {
    drop_com_resources_and_heaps_async(Vec::new(), Vec::new(), Vec::new(), Vec::new(), batch);
}

/// Offloads synchronous COM `Release()` of fence-completed raw objects (e.g. rotated
/// `ID3D12CommandAllocator`s) off render threads.
pub fn drop_com_async(batch: Vec<usize>) {
    drop_com_resources_and_heaps_async(batch, Vec::new(), Vec::new(), Vec::new(), Vec::new());
}

fn drop_com_resources_and_heaps_async(
    com_raws: Vec<usize>,
    resources: Vec<ID3D12Resource>,
    psos: Vec<ID3D12PipelineState>,
    heaps: Vec<Arc<ID3D12Heap>>,
    raw_heaps: Vec<ID3D12Heap>,
) {
    if com_raws.is_empty()
        && resources.is_empty()
        && psos.is_empty()
        && heaps.is_empty()
        && raw_heaps.is_empty()
    {
        return;
    }
    let msg = AsyncDropBatch {
        com_raws,
        resources,
        psos,
        heaps,
        raw_heaps,
    };
    if safety::is_submission_frozen() {
        execute_drop_batch(msg);
        return;
    }
    let tx = ASYNC_DROP_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<AsyncDropBatch>();
        let _ = std::thread::Builder::new()
            .name("gta6-d3d12-reaper".into())
            .spawn(move || {
                while let Ok(b) = rx.recv() {
                    execute_drop_batch(b);
                }
            });
        tx
    });
    if let Err(e) = tx.send(msg) {
        execute_drop_batch(e.0);
    }
}

fn drop_ready(ready: Vec<RetiredItem>) {
    let count = ready.len() as u64;
    let mut com_batch = Vec::new();
    let mut res_batch = Vec::new();
    let mut pso_batch = Vec::new();
    let mut heap_batch = Vec::new();
    for item in ready {
        match item {
            RetiredItem::ComRaw(raw) => com_batch.push(raw),
            RetiredItem::Resource(res) => res_batch.push(res),
            RetiredItem::PipelineState(pso) => pso_batch.push(pso),
            RetiredItem::Heap(heap) => heap_batch.push(heap),
            RetiredItem::SlabBlock {
                is_default,
                slab_idx,
                offset,
                size,
            } => {
                if is_default {
                    crate::buffer::recycle_default_slab_block(slab_idx, offset, size);
                } else {
                    crate::buffer::recycle_upload_slab_block(slab_idx, offset, size);
                }
            }
            RetiredItem::RtasSlabBlock {
                slab_idx,
                offset,
                size,
            } => {
                crate::dxr::recycle_rtas_slab_block(slab_idx, offset, size);
            }
            RetiredItem::BvhWbSlabBlock {
                slab_idx,
                offset,
                size,
            } => {
                crate::dxr::recycle_bvh_wb_slab_block(slab_idx, offset, size);
            }
            RetiredItem::DedBufRecycle {
                kind,
                size,
                res,
                gpu_va,
                mapped_cpu,
            } => {
                if let Some(unpooled) =
                    crate::buffer::return_recycled_ded_buf(kind, size, res, gpu_va, mapped_cpu)
                {
                    res_batch.push(unpooled);
                }
            }
        }
    }
    if !com_batch.is_empty()
        || !res_batch.is_empty()
        || !pso_batch.is_empty()
        || !heap_batch.is_empty()
    {
        drop_com_resources_and_heaps_async(com_batch, res_batch, pso_batch, heap_batch, Vec::new());
    }
    if count > 0 {
        TOTAL_RECLAIMED.fetch_add(count, Ordering::Relaxed);
    }
}

fn enqueue_item(item: RetiredItem) {
    if device::try_gpu().is_none() || safety::is_submission_frozen() {
        // Before NativeGpu init or after DeviceRemoved: release immediately without stalling.
        drop_ready(vec![item]);
        return;
    }
    let target = RetireStamp::capture();
    let cur_frame = crate::present::current_frame();
    let upload_done = crate::buffer::upload_dma_completed_fv();
    TOTAL_ENQUEUED.fetch_add(1, Ordering::Relaxed);
    let mut ready = Vec::new();
    {
        let mut st = ring().lock();
        while let Some(&(stamp, _)) = st.queue.front() {
            if stamp.is_ready(cur_frame, upload_done) == Some(true) {
                if let Some((_, it)) = st.queue.pop_front() {
                    ready.push(it);
                }
            } else {
                break;
            }
        }
        st.queue.push_back((target, item));
    }
    if !ready.is_empty() {
        drop_ready(ready);
    }
}

/// Drains all retired objects whose target frame and GPU fence values have completed across EVERY queue.
pub fn drain() {
    if device::try_gpu().is_none() || safety::is_submission_frozen() {
        return;
    }
    let cur_frame = crate::present::current_frame();
    let upload_done = crate::buffer::upload_dma_completed_fv_and_drain_ka();
    let mut ready = Vec::new();
    {
        let mut st = ring().lock();
        while let Some(&(stamp, _)) = st.queue.front() {
            if stamp.is_ready(cur_frame, upload_done) == Some(true) {
                if let Some((_, it)) = st.queue.pop_front() {
                    ready.push(it);
                }
            } else {
                break;
            }
        }
    }
    if !ready.is_empty() {
        drop_ready(ready);
    }
}

pub fn enqueue_resource(res: ID3D12Resource) {
    enqueue_item(RetiredItem::Resource(res));
}

pub fn enqueue_pso(pso: ID3D12PipelineState) {
    enqueue_item(RetiredItem::PipelineState(pso));
}

pub fn enqueue_heap(heap: Arc<ID3D12Heap>) {
    enqueue_item(RetiredItem::Heap(heap));
}

pub fn enqueue_slab_block(slab_idx: usize, offset: u64, size: u64) {
    enqueue_item(RetiredItem::SlabBlock {
        is_default: false,
        slab_idx,
        offset,
        size,
    });
}

pub fn enqueue_default_slab_block(slab_idx: usize, offset: u64, size: u64) {
    enqueue_item(RetiredItem::SlabBlock {
        is_default: true,
        slab_idx,
        offset,
        size,
    });
}

pub fn enqueue_rtas_slab_block(slab_idx: usize, offset: u64, size: u64) {
    enqueue_item(RetiredItem::RtasSlabBlock {
        slab_idx,
        offset,
        size,
    });
}

pub fn enqueue_bvh_wb_slab_block(slab_idx: usize, offset: u64, size: u64) {
    enqueue_item(RetiredItem::BvhWbSlabBlock {
        slab_idx,
        offset,
        size,
    });
}

pub fn enqueue_ded_buf_recycle(
    kind: u8,
    size: u64,
    res: ID3D12Resource,
    gpu_va: u64,
    mapped_cpu: u64,
) {
    enqueue_item(RetiredItem::DedBufRecycle {
        kind,
        size,
        res,
        gpu_va,
        mapped_cpu,
    });
}

/// Replaces `0x00108660` (`sga::DeferredReleaseCom(IUnknown* obj)`).
pub extern "C" fn retire_com(obj: *mut c_void) {
    if obj.is_null() {
        return;
    }
    let raw = obj as usize;
    if crate::pipeline::is_tagged_pso_handle(raw) {
        return;
    }
    enqueue_item(RetiredItem::ComRaw(raw));
}
