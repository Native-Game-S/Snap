//! Default-OFF (`GTA6_DIAG_HANG=1`) GPU `WriteBufferImmediate` Breadcrumb &
//! Lifecycle/Refcount Forensic Diagnostics (ZERO overhead when OFF, ZERO DRED).
//!
//! When `GTA6_DIAG_HANG=1`:
//! 1. Allocates one 128 KiB persistent-mapped `D3D12_HEAP_TYPE_READBACK` ring buffer per queue
//!    kind (4,096 segments × 32 B = `[enter_seg_id, issued_kind, issued_op_id, exit_seg_id,
//!    done_kind, done_op_id, rsv0, rsv1]`) and emits native
//!    `ID3D12GraphicsCommandList2::WriteBufferImmediate` markers on every Direct/Compute/Copy CL
//!    segment start, per-op issue (`MODE_DEFAULT`) & per-op completion (`MARKER_OUT`), RTAS
//!    build/copy, ExecuteIndirect, and segment end (`MARKER_OUT`).
//! 2. Lazily allocates lock-free `DIAG_OPS` (65,536 slots, ~18 full 3D frames) and `RTAS_OPS`
//!    (4,096 slots) ONLY when `GTA6_DIAG_HANG=1`, keeping normal gameplay at 0 extra RAM / 0 overhead.
//! 3. On `DeviceRemoved` (`safety::trip_device_removed`), reads the persistent-mapped
//!    READBACK buffer directly on CPU (zero D3D12 calls, zero blocking locks), logs every
//!    in-flight segment that ENTERED (`word[0] == seg_id`) but NEVER FINISHED (`word[3] != seg_id`),
//!    and dumps the full ordered op timeline of the hung segment with `[DONE]` / `[HUNG>>]` /
//!    `[INFLT]` / `[UNRUN]` tags pinpointing the exact first uncompleted shader & args.
//! 4. Observes COM refcounts on `PlacedTexPool` reclaim, `Sparse` whole-resource drop,
//!    `UploadDmaSlot::keep_alive` clear, and Direct CL post-split draw state WITHOUT
//!    altering runtime behavior, so existing bugs reproduce identically with full proof.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_core::Interface;

use crate::{device, safety};

const RING_SLOTS: usize = 4096;
const RING_MASK: usize = RING_SLOTS - 1;
const SLOT_WORDS: usize = 8; // [enter_seg, issued_kind, issued_op, exit_seg, done_kind, done_op, 0, 0]
const SLOT_STRIDE: u64 = (SLOT_WORDS as u64) * 4; // 32 B
const RING_BYTES: u64 = (RING_SLOTS as u64) * SLOT_STRIDE; // 128 KiB per queue kind

const DIAG_OP_SLOTS: usize = 65536;
const DIAG_OP_MASK: usize = DIAG_OP_SLOTS - 1;
const TILE_OP_SLOTS: usize = 128;
const TILE_OP_MASK: usize = TILE_OP_SLOTS - 1;

static ENABLED: OnceLock<bool> = OnceLock::new();
static NEXT_DIAG_OP_ID: AtomicU32 = AtomicU32::new(1);
static NEXT_TILE_OP_ID: AtomicU32 = AtomicU32::new(1);

// Stage / operation codes written into WBI word[1] and DiagOpSlot.kind
pub const OP_DRAW: u32 = 0x1000;
pub const OP_MESH: u32 = 0x1200;
pub const OP_DISPATCH: u32 = 0x2000;
pub const OP_RTAS: u32 = 0x3000;
pub const OP_EXEC_INDIRECT_GFX: u32 = 0x4000;
pub const OP_EXEC_INDIRECT_COMP: u32 = 0x4001;
pub const OP_COPY_TEX_DIRECT: u32 = 0x5100;
pub const OP_UPLOAD_BUF_DMA: u32 = 0x6000;
pub const OP_UPLOAD_TEX_DMA: u32 = 0x6100;
pub const OP_T1_MATERIAL_DEPTH_PS: u32 = 0x7000;

struct DiagOpSlot {
    op_id: AtomicU32,
    seg_id: AtomicU32,
    kind: AtomicU32,
    stage_pair: AtomicU32, // stage0[7:0] | stage1[15:8] | n_shaders[23:16]
    sh0_lo: AtomicU64,
    sh0_hi: AtomicU64,
    sh1_lo: AtomicU64,
    sh1_hi: AtomicU64,
    arg0: AtomicU64,
    arg1: AtomicU64,
    arg2: AtomicU32,
}

impl DiagOpSlot {
    const fn new() -> Self {
        Self {
            op_id: AtomicU32::new(0),
            seg_id: AtomicU32::new(0),
            kind: AtomicU32::new(0),
            stage_pair: AtomicU32::new(0),
            sh0_lo: AtomicU64::new(0),
            sh0_hi: AtomicU64::new(0),
            sh1_lo: AtomicU64::new(0),
            sh1_hi: AtomicU64::new(0),
            arg0: AtomicU64::new(0),
            arg1: AtomicU64::new(0),
            arg2: AtomicU32::new(0),
        }
    }
}

static DIAG_OPS: OnceLock<Box<[DiagOpSlot]>> = OnceLock::new();

#[inline]
fn diag_ops_or_init() -> &'static [DiagOpSlot] {
    DIAG_OPS
        .get_or_init(|| {
            (0..DIAG_OP_SLOTS)
                .map(|_| DiagOpSlot::new())
                .collect::<Vec<_>>()
                .into_boxed_slice()
        })
        .as_ref()
}

#[inline]
fn diag_ops_if_init() -> Option<&'static [DiagOpSlot]> {
    DIAG_OPS.get().map(|b| b.as_ref())
}

struct TileOpSlot {
    op_id: AtomicU32,
    is_unmap: AtomicU32,
    frame: AtomicU64,
    res_raw: AtomicU64,
    heap_raw: AtomicU64,
    subresource: AtomicU32,
    num_tiles: AtomicU32,
    regions: AtomicU32,
}

impl TileOpSlot {
    const fn new() -> Self {
        Self {
            op_id: AtomicU32::new(0),
            is_unmap: AtomicU32::new(0),
            frame: AtomicU64::new(0),
            res_raw: AtomicU64::new(0),
            heap_raw: AtomicU64::new(0),
            subresource: AtomicU32::new(0),
            num_tiles: AtomicU32::new(0),
            regions: AtomicU32::new(0),
        }
    }
}

static TILE_OPS: [TileOpSlot; TILE_OP_SLOTS] = [const { TileOpSlot::new() }; TILE_OP_SLOTS];

#[inline]
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        std::env::var("GTA6_DIAG_HANG")
            .is_ok_and(|v| matches!(v.trim(), "1" | "2"))
    })
}

/// When enabled (default ON under `GTA6_DIAG_HANG=1`, opt-out via `GTA6_DIAG_HANG_OP_EOP=0`),
/// emits GPU EOP `WriteBufferImmediate(MARKER_OUT)` after every `Dispatch` / `ExecuteIndirect`
/// so `gpu_done` pinpoints the exact first uncompleted op even inside barrier-free non-RT
/// compute bursts (measured delta vs RT-only `MARKER_OUT`: +0.04 ms/f on RX 9070 1440p).
/// Setting `GTA6_DIAG_HANG_OP_EOP=0` restricts `MARKER_OUT` to `end_seg`, `RTAS`, `RT GI`,
/// `T1`, and readback copies (useful if diagnosing a concurrency-sensitive Heisenbug).
#[inline]
pub fn strict_op_eop_enabled() -> bool {
    static STRICT: OnceLock<bool> = OnceLock::new();
    *STRICT.get_or_init(|| {
        enabled() && !std::env::var("GTA6_DIAG_HANG_OP_EOP").is_ok_and(|v| v.trim() == "0")
    })
}

struct BreadcrumbBuf {
    _res: ID3D12Resource,
    gpu_va: u64,
    cpu_ptr: *const u32,
}
unsafe impl Send for BreadcrumbBuf {}
unsafe impl Sync for BreadcrumbBuf {}

struct BreadcrumbSet {
    // Dedicated READBACK buffer per queue kind (0=Direct, 1=Upload, 2=Compute, 3=Copy)
    // so concurrent queues never write to the same ID3D12Resource (D3D12 error #1047).
    bufs: [BreadcrumbBuf; 4],
    support_flags: u32,
}

static BC_BUF: OnceLock<Option<BreadcrumbSet>> = OnceLock::new();
static NEXT_SEG_ID: AtomicU32 = AtomicU32::new(1);

// Lock-free per-segment metadata ring (one writer per active CL recording, read on DeviceRemoved).
struct SegMetaSlot {
    seg_id: AtomicU32,
    cl_kind: AtomicU32,
    frame: AtomicU64,
    cl_raw: AtomicU64,
    split_idx: AtomicU32,
    submitted: AtomicU32,
    waits_cnt: AtomicU32,
    sigs_cnt: AtomicU32,
    draws: AtomicU32,
    dispatches: AtomicU32,
    rtas_builds: AtomicU32,
    last_pso_lo: AtomicU32,
    last_pso_hi: AtomicU32,
    last_stage: AtomicU32,
    last_op_id: AtomicU32,
    first_op_id: AtomicU32,
    split_missing_ia: AtomicU32,
}

impl SegMetaSlot {
    const fn new() -> Self {
        Self {
            seg_id: AtomicU32::new(0),
            cl_kind: AtomicU32::new(0),
            frame: AtomicU64::new(0),
            cl_raw: AtomicU64::new(0),
            split_idx: AtomicU32::new(0),
            submitted: AtomicU32::new(0),
            waits_cnt: AtomicU32::new(0),
            sigs_cnt: AtomicU32::new(0),
            draws: AtomicU32::new(0),
            dispatches: AtomicU32::new(0),
            rtas_builds: AtomicU32::new(0),
            last_pso_lo: AtomicU32::new(0),
            last_pso_hi: AtomicU32::new(0),
            last_stage: AtomicU32::new(0),
            last_op_id: AtomicU32::new(0),
            first_op_id: AtomicU32::new(0),
            split_missing_ia: AtomicU32::new(0),
        }
    }
}

static SEG_META: [SegMetaSlot; RING_SLOTS] = [const { SegMetaSlot::new() }; RING_SLOTS];

// Refcount & lifecycle forensic counters (observation-only!)
static PLACED_TEX_FREE_TOTAL: AtomicU64 = AtomicU64::new(0);
static PLACED_TEX_FREE_ALIVE: AtomicU64 = AtomicU64::new(0);
static PLACED_TEX_HEAP_DROP_TOTAL: AtomicU64 = AtomicU64::new(0);
static PLACED_TEX_HEAP_DROP_TAINTED: AtomicU64 = AtomicU64::new(0);
static SPARSE_TEX_FREE_TOTAL: AtomicU64 = AtomicU64::new(0);
static SPARSE_TEX_FREE_ALIVE: AtomicU64 = AtomicU64::new(0);
static PLACED_BUF_KEEPALIVE_LEAK: AtomicU64 = AtomicU64::new(0);
static DIRECT_CL_SPLITS: AtomicU64 = AtomicU64::new(0);
static DIRECT_SPLIT_MISSING_VB: AtomicU64 = AtomicU64::new(0);
static DIRECT_SPLIT_MISSING_IB: AtomicU64 = AtomicU64::new(0);
static CBV_DIAG_PERS: AtomicU64 = AtomicU64::new(0);
static CBV_DIAG_BIG0: AtomicU64 = AtomicU64::new(0);
static CBV_DIAG_NULL: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn note_cbv_create(kind: u8) {
    if !enabled() {
        return;
    }
    match kind {
        0 => { CBV_DIAG_PERS.fetch_add(1, Ordering::Relaxed); }
        1 => { CBV_DIAG_BIG0.fetch_add(1, Ordering::Relaxed); }
        _ => { CBV_DIAG_NULL.fetch_add(1, Ordering::Relaxed); }
    }
}

// Per-heap taint bitset for up to 256 PlacedTexPool heaps (set when any resource in hidx had left>0 on free)
static TAINTED_PLACED_TEX_HEAPS: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];

const RTAS_OP_SLOTS: usize = 4096;
const RTAS_OP_MASK: usize = RTAS_OP_SLOTS - 1;
static NEXT_RTAS_OP_ID: AtomicU32 = AtomicU32::new(1);

struct RtasOpMeta {
    op_id: AtomicU32,
    seg_id: AtomicU32,
    kind: AtomicU32, // 1=BuildBLAS, 2=BuildTLAS, 3=CopyRTAS
    flags: AtomicU32,
    num_descs: AtomicU32,
    dest_va: AtomicU64,
    src_va: AtomicU64,
    scratch_va: AtomicU64,
    g_vb_or_inst_va: AtomicU64,
    g_ib_va: AtomicU64,
    g_xform_va: AtomicU64,
    post_va: AtomicU64,
    g_vcnt: AtomicU32,
    g_icnt: AtomicU32,
    g_vfmt_ifmt: AtomicU32,
    g_stride: AtomicU32,
    va_checks: AtomicU32,
    bad_geom_idx: AtomicU32,
}

impl RtasOpMeta {
    const fn new() -> Self {
        Self {
            op_id: AtomicU32::new(0),
            seg_id: AtomicU32::new(0),
            kind: AtomicU32::new(0),
            flags: AtomicU32::new(0),
            num_descs: AtomicU32::new(0),
            dest_va: AtomicU64::new(0),
            src_va: AtomicU64::new(0),
            scratch_va: AtomicU64::new(0),
            g_vb_or_inst_va: AtomicU64::new(0),
            g_ib_va: AtomicU64::new(0),
            g_xform_va: AtomicU64::new(0),
            post_va: AtomicU64::new(0),
            g_vcnt: AtomicU32::new(0),
            g_icnt: AtomicU32::new(0),
            g_vfmt_ifmt: AtomicU32::new(0),
            g_stride: AtomicU32::new(0),
            va_checks: AtomicU32::new(0),
            bad_geom_idx: AtomicU32::new(0),
        }
    }
}

static RTAS_OPS: OnceLock<Box<[RtasOpMeta]>> = OnceLock::new();

#[inline]
fn rtas_ops_or_init() -> &'static [RtasOpMeta] {
    RTAS_OPS
        .get_or_init(|| {
            (0..RTAS_OP_SLOTS)
                .map(|_| RtasOpMeta::new())
                .collect::<Vec<_>>()
                .into_boxed_slice()
        })
        .as_ref()
}

#[inline]
fn rtas_ops_if_init() -> Option<&'static [RtasOpMeta]> {
    RTAS_OPS.get().map(|b| b.as_ref())
}

static RTAS_BAD_VA_LOGS: AtomicU64 = AtomicU64::new(0);
static RTAS_NULL_IB_LOGS: AtomicU64 = AtomicU64::new(0);
static RTAS_NULL_VB_LOGS: AtomicU64 = AtomicU64::new(0);

fn ensure_buf() -> Option<&'static BreadcrumbSet> {
    if !enabled() {
        return None;
    }
    BC_BUF
        .get_or_init(|| {
            let g = device::gpu()?;
            let hp = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_READBACK,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Alignment: 0,
                Width: RING_BYTES,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_NONE,
            };
            let names = [
                "DIAG_HANG_WBI_DIRECT\0",
                "DIAG_HANG_WBI_UPLOAD\0",
                "DIAG_HANG_WBI_COMPUTE\0",
                "DIAG_HANG_WBI_COPY\0",
            ];
            let mut vec_bufs: Vec<BreadcrumbBuf> = Vec::with_capacity(4);
            for nm in names {
                let mut res_opt: Option<ID3D12Resource> = None;
                unsafe {
                    g.device
                        .CreateCommittedResource(
                            &hp,
                            D3D12_HEAP_FLAG_NONE,
                            &desc,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut res_opt,
                        )
                        .ok()?;
                }
                let res = res_opt?;
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_resource(&g.device, &res, crate::vram_ledger::Cat::Diag);
                }
                let name_w: Vec<u16> = nm.encode_utf16().collect();
                let _ = unsafe { res.SetName(windows_core::PCWSTR(name_w.as_ptr())) };
                let mut mapped: *mut c_void = std::ptr::null_mut();
                let read_range = D3D12_RANGE {
                    Begin: 0,
                    End: RING_BYTES as usize,
                };
                if unsafe { res.Map(0, Some(&read_range), Some(&mut mapped)) }.is_err()
                    || mapped.is_null()
                {
                    return None;
                }
                let gpu_va = unsafe { res.GetGPUVirtualAddress() };
                vec_bufs.push(BreadcrumbBuf {
                    _res: res,
                    gpu_va,
                    cpu_ptr: mapped.cast::<u32>(),
                });
            }
            let bufs: [BreadcrumbBuf; 4] = vec_bufs.try_into().ok()?;
            let mut opts3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
            let support_flags = if unsafe {
                g.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS3,
                    &mut opts3 as *mut _ as *mut c_void,
                    std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32,
                )
            }
            .is_ok()
            {
                opts3.WriteBufferImmediateSupportFlags.0 as u32
            } else {
                0
            };
            safety::log_line(&format!(
                "DIAG_HANG: initialized per-queue-kind GPU WriteBufferImmediate rings (4x{RING_SLOTS}x{SLOT_STRIDE}B slots, ops={DIAG_OP_SLOTS}, rtas_ops={RTAS_OP_SLOTS}, strict_op_eop={}, direct_va={:#x}, wbi_flags={support_flags:#x})",
                strict_op_eop_enabled(),
                bufs[0].gpu_va
            ));
            Some(BreadcrumbSet {
                bufs,
                support_flags,
            })
        })
        .as_ref()
}

#[inline]
fn supports_wbi(set: &BreadcrumbSet, cl_kind: u32) -> bool {
    match cl_kind {
        0 | 1 => (set.support_flags & (D3D12_COMMAND_LIST_SUPPORT_FLAG_DIRECT.0 as u32)) != 0,
        2 => (set.support_flags & (D3D12_COMMAND_LIST_SUPPORT_FLAG_COMPUTE.0 as u32)) != 0,
        3 => (set.support_flags & (D3D12_COMMAND_LIST_SUPPORT_FLAG_COPY.0 as u32)) != 0,
        _ => false,
    }
}

#[inline]
fn buf_for_kind(set: &BreadcrumbSet, cl_kind: u32) -> &BreadcrumbBuf {
    &set.bufs[(cl_kind as usize).min(3)]
}

fn cl_kind_name(k: u32) -> &'static str {
    match k {
        0 => "Q_DIRECT",
        1 => "Q_UPLOAD",
        2 => "Q_COMPUTE",
        3 => "Q_COPY",
        _ => "Q_OTHER",
    }
}

fn op_kind_name(k: u32) -> &'static str {
    match k {
        OP_DRAW => "Draw",
        OP_MESH => "DispatchMesh",
        OP_DISPATCH => "Dispatch",
        OP_RTAS => "RTAS",
        0x3101 => "BuildBLAS",
        0x3102 => "BuildTLAS",
        0x3203 => "CopyRTAS",
        OP_EXEC_INDIRECT_GFX => "ExecIndirect(Gfx)",
        OP_EXEC_INDIRECT_COMP => "ExecIndirect(Comp)",
        OP_COPY_TEX_DIRECT => "CopyTex(Direct)",
        OP_UPLOAD_BUF_DMA => "UploadBufDMA",
        OP_UPLOAD_TEX_DMA => "UploadTexDMA",
        OP_T1_MATERIAL_DEPTH_PS => "T1MaterialDepthPs",
        _ => "Stage",
    }
}

#[inline]
fn slot_va(set: &BreadcrumbSet, cl_kind: u32, seg_id: u32, word_idx: u64) -> u64 {
    let idx = (seg_id as usize) & RING_MASK;
    buf_for_kind(set, cl_kind).gpu_va + (idx as u64) * SLOT_STRIDE + word_idx * 4
}

/// Allocates a new breadcrumb `seg_id` and emits START markers `[seg_id, 0, 0]` onto `cl4`.
pub fn begin_seg(
    cl4: Option<&ID3D12GraphicsCommandList4>,
    cl_kind: u32,
    cl_raw: usize,
    split_idx: u32,
) -> u32 {
    if !enabled() {
        return 0;
    }
    let Some(buf) = ensure_buf() else {
        return 0;
    };
    let mut seg_id = NEXT_SEG_ID.fetch_add(1, Ordering::Relaxed);
    if seg_id == 0 {
        seg_id = NEXT_SEG_ID.fetch_add(1, Ordering::Relaxed);
    }
    let m = &SEG_META[(seg_id as usize) & RING_MASK];
    m.seg_id.store(seg_id, Ordering::Release);
    m.cl_kind.store(cl_kind, Ordering::Relaxed);
    m.frame
        .store(crate::present::current_frame(), Ordering::Relaxed);
    m.cl_raw.store(cl_raw as u64, Ordering::Relaxed);
    m.split_idx.store(split_idx, Ordering::Relaxed);
    m.submitted.store(0, Ordering::Relaxed);
    m.waits_cnt.store(0, Ordering::Relaxed);
    m.sigs_cnt.store(0, Ordering::Relaxed);
    m.draws.store(0, Ordering::Relaxed);
    m.dispatches.store(0, Ordering::Relaxed);
    m.rtas_builds.store(0, Ordering::Relaxed);
    m.last_pso_lo.store(0, Ordering::Relaxed);
    m.last_pso_hi.store(0, Ordering::Relaxed);
    m.last_stage.store(1, Ordering::Relaxed);
    m.last_op_id.store(0, Ordering::Relaxed);
    m.first_op_id.store(0, Ordering::Relaxed);
    m.split_missing_ia.store(0, Ordering::Relaxed);

    if supports_wbi(buf, cl_kind) {
        if let Some(c4) = cl4 {
            let params = [
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 0),
                    Value: seg_id,
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 1),
                    Value: 1,
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 2),
                    Value: 0,
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 4),
                    Value: 0,
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 5),
                    Value: 0,
                },
            ];
            let modes = [
                D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_IN,
                D3D12_WRITEBUFFERIMMEDIATE_MODE_DEFAULT,
                D3D12_WRITEBUFFERIMMEDIATE_MODE_DEFAULT,
                D3D12_WRITEBUFFERIMMEDIATE_MODE_DEFAULT,
                D3D12_WRITEBUFFERIMMEDIATE_MODE_DEFAULT,
            ];
            unsafe {
                c4.WriteBufferImmediate(
                    params.len() as u32,
                    params.as_ptr(),
                    Some(modes.as_ptr()),
                );
            }
        }
    }
    seg_id
}

/// Records a rich GPU operation into the lock-free `DIAG_OPS` ring and emits a 2-dword
/// `WriteBufferImmediate` `[kind, op_id]` marker onto `cl4`.
/// Zero overhead (single relaxed bool load) when `GTA6_DIAG_HANG` is OFF.
#[allow(clippy::too_many_arguments)]
pub fn record_op(
    cl4: Option<&ID3D12GraphicsCommandList4>,
    cl_kind: u32,
    seg_id: u32,
    kind: u32,
    sh0: Option<(u8, [u8; 16])>,
    sh1: Option<(u8, [u8; 16])>,
    arg0: u64,
    arg1: u64,
    arg2: u32,
) -> u32 {
    if seg_id == 0 || !enabled() {
        return 0;
    }
    let Some(buf) = ensure_buf() else {
        return 0;
    };
    let mut op_id = NEXT_DIAG_OP_ID.fetch_add(1, Ordering::Relaxed);
    if op_id == 0 {
        op_id = NEXT_DIAG_OP_ID.fetch_add(1, Ordering::Relaxed);
    }
    let ops = diag_ops_or_init();
    let slot = &ops[(op_id as usize) & DIAG_OP_MASK];
    let mut n_sh = 0u32;
    let mut s0 = 0xFFu32;
    let mut s1 = 0xFFu32;
    let (sh0_lo, sh0_hi) = if let Some((st, k)) = sh0 {
        n_sh += 1;
        s0 = st as u32;
        (
            u64::from_le_bytes(k[0..8].try_into().unwrap()),
            u64::from_le_bytes(k[8..16].try_into().unwrap()),
        )
    } else {
        (0, 0)
    };
    let (sh1_lo, sh1_hi) = if let Some((st, k)) = sh1 {
        n_sh += 1;
        s1 = st as u32;
        (
            u64::from_le_bytes(k[0..8].try_into().unwrap()),
            u64::from_le_bytes(k[8..16].try_into().unwrap()),
        )
    } else {
        (0, 0)
    };
    slot.seg_id.store(seg_id, Ordering::Relaxed);
    slot.kind.store(kind, Ordering::Relaxed);
    slot.stage_pair.store(s0 | (s1 << 8) | (n_sh << 16), Ordering::Relaxed);
    slot.sh0_lo.store(sh0_lo, Ordering::Relaxed);
    slot.sh0_hi.store(sh0_hi, Ordering::Relaxed);
    slot.sh1_lo.store(sh1_lo, Ordering::Relaxed);
    slot.sh1_hi.store(sh1_hi, Ordering::Relaxed);
    slot.arg0.store(arg0, Ordering::Relaxed);
    slot.arg1.store(arg1, Ordering::Relaxed);
    slot.arg2.store(arg2, Ordering::Relaxed);
    slot.op_id.store(op_id, Ordering::Release);

    let m = &SEG_META[(seg_id as usize) & RING_MASK];
    if m.seg_id.load(Ordering::Relaxed) == seg_id {
        m.last_stage.store(kind, Ordering::Relaxed);
        m.last_op_id.store(op_id, Ordering::Relaxed);
        let _ = m.first_op_id.compare_exchange(0, op_id, Ordering::AcqRel, Ordering::Relaxed);
        if let Some((_, k)) = sh0 {
            m.last_pso_lo.store(u32::from_le_bytes([k[0], k[1], k[2], k[3]]), Ordering::Relaxed);
            m.last_pso_hi.store(u32::from_le_bytes([k[4], k[5], k[6], k[7]]), Ordering::Relaxed);
        }
        match kind & 0xF000 {
            0x1000 => {
                m.draws.fetch_add(1, Ordering::Relaxed);
            }
            0x2000 => {
                m.dispatches.fetch_add(1, Ordering::Relaxed);
            }
            0x3000 => {
                m.rtas_builds.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }
    if supports_wbi(buf, cl_kind) {
        if let Some(c4) = cl4 {
            let params = [
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 1),
                    Value: kind,
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 2),
                    Value: op_id,
                },
            ];
            unsafe {
                c4.WriteBufferImmediate(params.len() as u32, params.as_ptr(), None);
            }
        }
    }
    op_id
}

/// Emits a per-op completion breadcrumb (`MARKER_OUT`) into `[word 4, word 5]` right after
/// the GPU op is recorded onto `cl4`.
///
/// Because `MARKER_OUT` writes in end-of-pipe completion order (after all preceding commands
/// finish), the first op in a hung segment with `op_id > done_op` is the earliest op that
/// failed to finish — even inside barrier-free concurrent compute/RayQuery blocks.
#[inline]
pub fn complete_op(
    cl4: Option<&ID3D12GraphicsCommandList4>,
    cl_kind: u32,
    seg_id: u32,
    kind: u32,
    op_id: u32,
) {
    if op_id == 0 || seg_id == 0 || !enabled() {
        return;
    }
    let Some(buf) = ensure_buf() else {
        return;
    };
    if supports_wbi(buf, cl_kind) {
        if let Some(c4) = cl4 {
            let params = [
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 4),
                    Value: kind,
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 5),
                    Value: op_id,
                },
            ];
            let modes = [
                D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT,
                D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT,
            ];
            unsafe {
                c4.WriteBufferImmediate(
                    params.len() as u32,
                    params.as_ptr(),
                    Some(modes.as_ptr()),
                );
            }
        }
    }
}

/// Records an `UpdateTileMappings` call (map or NULL-unmap) in the lock-free `TILE_OPS` ring.
#[inline]
pub fn record_tile_op(
    is_unmap: bool,
    res_raw: usize,
    heap_raw: usize,
    subresource: u32,
    num_tiles: u32,
    regions: u32,
) {
    if !enabled() {
        return;
    }
    let mut op_id = NEXT_TILE_OP_ID.fetch_add(1, Ordering::Relaxed);
    if op_id == 0 {
        op_id = NEXT_TILE_OP_ID.fetch_add(1, Ordering::Relaxed);
    }
    let s = &TILE_OPS[(op_id as usize) & TILE_OP_MASK];
    s.is_unmap.store(u32::from(is_unmap), Ordering::Relaxed);
    s.frame.store(crate::present::current_frame(), Ordering::Relaxed);
    s.res_raw.store(res_raw as u64, Ordering::Relaxed);
    s.heap_raw.store(heap_raw as u64, Ordering::Relaxed);
    s.subresource.store(subresource, Ordering::Relaxed);
    s.num_tiles.store(num_tiles, Ordering::Relaxed);
    s.regions.store(regions, Ordering::Relaxed);
    s.op_id.store(op_id, Ordering::Release);
}

fn format_diag_op(op_id: u32) -> Option<String> {
    if op_id == 0 {
        return None;
    }
    let ops = diag_ops_if_init()?;
    let s = &ops[(op_id as usize) & DIAG_OP_MASK];
    if s.op_id.load(Ordering::Acquire) != op_id {
        return None;
    }
    let seg = s.seg_id.load(Ordering::Relaxed);
    let kind = s.kind.load(Ordering::Relaxed);
    let sp = s.stage_pair.load(Ordering::Relaxed);
    let n_sh = (sp >> 16) & 0xFF;
    let st0 = (sp & 0xFF) as u8;
    let st1 = ((sp >> 8) & 0xFF) as u8;
    let arg0 = s.arg0.load(Ordering::Relaxed);
    let arg1 = s.arg1.load(Ordering::Relaxed);
    let arg2 = s.arg2.load(Ordering::Relaxed);
    let mut sh_str = String::new();
    if n_sh >= 1 {
        let mut k0 = [0u8; 16];
        k0[0..8].copy_from_slice(&s.sh0_lo.load(Ordering::Relaxed).to_le_bytes());
        k0[8..16].copy_from_slice(&s.sh0_hi.load(Ordering::Relaxed).to_le_bytes());
        sh_str.push_str(&crate::shaders::format_key_and_name(st0, &k0));
    }
    if n_sh >= 2 {
        let mut k1 = [0u8; 16];
        k1[0..8].copy_from_slice(&s.sh1_lo.load(Ordering::Relaxed).to_le_bytes());
        k1[8..16].copy_from_slice(&s.sh1_hi.load(Ordering::Relaxed).to_le_bytes());
        sh_str.push_str(", ");
        sh_str.push_str(&crate::shaders::format_key_and_name(st1, &k1));
    }
    let detail = match kind {
        OP_DISPATCH => format!("groups=({arg0},{arg1},{arg2})"),
        OP_EXEC_INDIRECT_GFX | OP_EXEC_INDIRECT_COMP => {
            format!("max_cnt={arg0} arg_off={arg1:#x} has_cnt={arg2}")
        }
        OP_COPY_TEX_DIRECT | OP_UPLOAD_TEX_DMA => {
            format!("res={arg0:#x} ops_or_sub={arg1} bytes_or_fmt={arg2}")
        }
        OP_UPLOAD_BUF_DMA => format!("dst={arg0:#x} bytes={arg1} ops={arg2}"),
        OP_T1_MATERIAL_DEPTH_PS => format!("dsv={arg0:#x} {arg1}x{arg2}"),
        _ => format!("a0={arg0:#x} a1={arg1:#x} a2={arg2}"),
    };
    Some(format!(
        "op={op_id} seg={seg} {}({kind:#x}) [{sh_str}] {detail}",
        op_kind_name(kind)
    ))
}

/// Emits a lightweight stage/PSO breadcrumb into `[word 1, word 2]`.
/// `stage_kind`: `0x1000` = Gfx PSO, `0x2000` = Comp PSO, `0x3000` = RTAS, `0x4000` = ExecIndirect.
#[inline]
pub fn mark_stage(
    cl4: Option<&ID3D12GraphicsCommandList4>,
    cl_kind: u32,
    seg_id: u32,
    stage_code: u32,
    pso_hash_lo: u32,
    pso_hash_hi: u32,
) {
    if seg_id == 0 || !enabled() {
        return;
    }
    let Some(buf) = ensure_buf() else {
        return;
    };
    let m = &SEG_META[(seg_id as usize) & RING_MASK];
    if m.seg_id.load(Ordering::Relaxed) == seg_id {
        m.last_stage.store(stage_code, Ordering::Relaxed);
        if pso_hash_lo != 0 || pso_hash_hi != 0 {
            m.last_pso_lo.store(pso_hash_lo, Ordering::Relaxed);
            m.last_pso_hi.store(pso_hash_hi, Ordering::Relaxed);
        }
        match stage_code & 0xF000 {
            0x1000 => {
                m.draws.fetch_add(1, Ordering::Relaxed);
            }
            0x2000 => {
                m.dispatches.fetch_add(1, Ordering::Relaxed);
            }
            0x3000 => {
                m.rtas_builds.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }
    if supports_wbi(buf, cl_kind) {
        if let Some(c4) = cl4 {
            let params = [
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 1),
                    Value: stage_code,
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 2),
                    Value: pso_hash_lo,
                },
            ];
            unsafe {
                c4.WriteBufferImmediate(params.len() as u32, params.as_ptr(), None);
            }
        }
    }
}

/// Emits END marker (`word[3] = seg_id`, `MARKER_OUT`) right before `Close()`.
#[inline]
pub fn end_seg(cl4: Option<&ID3D12GraphicsCommandList4>, cl_kind: u32, seg_id: u32) {
    if seg_id == 0 || !enabled() {
        return;
    }
    let Some(buf) = ensure_buf() else {
        return;
    };
    if supports_wbi(buf, cl_kind) {
        if let Some(c4) = cl4 {
            let param = D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                Dest: slot_va(buf, cl_kind, seg_id, 3),
                Value: seg_id,
            };
            let mode = D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT;
            unsafe {
                c4.WriteBufferImmediate(1, &param, Some(&mode));
            }
        }
    }
}

#[inline]
fn va_ok_any(va: u64) -> bool {
    va != 0 && (crate::buffer::is_known_gpu_va(va) || crate::dxr::is_known_rtas_va(va))
}

/// Emits a per-item pre-build WriteBufferImmediate `[0x3100 | kind, op_id]` and captures all GPU VAs.
pub fn begin_rtas_build(
    cl4: &ID3D12GraphicsCommandList4,
    cl_kind: u32,
    seg_id: u32,
    bd: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC,
    post: Option<&[D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC]>,
) -> u32 {
    if !enabled() {
        return 0;
    }
    let mut op_id = NEXT_RTAS_OP_ID.fetch_add(1, Ordering::Relaxed);
    if op_id == 0 {
        op_id = NEXT_RTAS_OP_ID.fetch_add(1, Ordering::Relaxed);
    }
    let is_tlas = bd.Inputs.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL;
    let kind = if is_tlas { 2u32 } else { 1u32 };
    let dest_va = bd.DestAccelerationStructureData;
    let src_va = bd.SourceAccelerationStructureData;
    let scratch_va = bd.ScratchAccelerationStructureData;
    let post_va = post.and_then(|s| s.first()).map_or(0, |p| p.DestBuffer);
    let num_descs = bd.Inputs.NumDescs;
    let flags = bd.Inputs.Flags.0 as u32;

    let mut g_vb_or_inst_va = 0u64;
    let mut g_ib_va = 0u64;
    let mut g_xform_va = 0u64;
    let mut g_vcnt = 0u32;
    let mut g_icnt = 0u32;
    let mut g_vfmt_ifmt = 0u32;
    let mut g_stride = 0u32;
    let mut bad_geom_idx = 0u32;

    let mut checks = 0u32;
    if va_ok_any(dest_va) && (dest_va & 255) == 0 {
        checks |= 1 << 0;
    }
    if src_va == 0 || (va_ok_any(src_va) && (src_va & 255) == 0) {
        checks |= 1 << 1;
    }
    if va_ok_any(scratch_va) && (scratch_va & 255) == 0 {
        checks |= 1 << 2;
    }
    if post_va == 0 || (va_ok_any(post_va) && (post_va & 7) == 0) {
        checks |= 1 << 6;
    }

    if is_tlas {
        let inst_va = if num_descs > 0 {
            unsafe { bd.Inputs.Anonymous.InstanceDescs }
        } else {
            0
        };
        g_vb_or_inst_va = inst_va;
        if num_descs == 0 || (va_ok_any(inst_va) && (inst_va & 15) == 0) {
            checks |= 1 << 3;
        }
        checks |= (1 << 4) | (1 << 5);
    } else {
        let mut all_vb_ok = true;
        let mut all_ib_ok = true;
        let mut all_xf_ok = true;
        let is_ptrs = bd.Inputs.DescsLayout == D3D12_ELEMENTS_LAYOUT_ARRAY_OF_POINTERS;
        for i in 0..(num_descs as usize) {
            let gd_opt = unsafe {
                if is_ptrs {
                    let pp = bd.Inputs.Anonymous.ppGeometryDescs;
                    if pp.is_null() {
                        None
                    } else {
                        let p = *pp.add(i);
                        (!p.is_null()).then(|| *p)
                    }
                } else {
                    let p = bd.Inputs.Anonymous.pGeometryDescs;
                    (!p.is_null()).then(|| *p.add(i))
                }
            };
            let Some(gd) = gd_opt else {
                continue;
            };
            if gd.Type != D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                continue;
            }
            let tri = unsafe { &gd.Anonymous.Triangles };
            let vb = tri.VertexBuffer.StartAddress;
            let ib = tri.IndexBuffer;
            let xf = tri.Transform3x4;
            let vb_ok = tri.VertexCount == 0 || va_ok_any(vb);
            let ib_ok = tri.IndexCount == 0 || tri.IndexFormat.0 == 0 || va_ok_any(ib);
            let xf_ok = xf == 0 || (va_ok_any(xf) && (xf & 15) == 0);
            if tri.IndexFormat.0 != 0 && ib == 0 {
                let n = RTAS_NULL_IB_LOGS.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 32 {
                    safety::log_line(&format!(
                        "DIAG_HANG_RTAS_NULL_IB #{n}: op={op_id} seg={seg_id} g={i}/{num_descs} flags={flags:#x} dest={dest_va:#x} src={src_va:#x} scratch={scratch_va:#x} vb={vb:#x} ib=0x0 xf={xf:#x} vc={} ic={} vfmt={} ifmt={} st={}",
                        tri.VertexCount,
                        tri.IndexCount,
                        tri.VertexFormat.0,
                        tri.IndexFormat.0,
                        tri.VertexBuffer.StrideInBytes,
                    ));
                }
            }
            if tri.VertexCount > 0 && vb == 0 {
                let n = RTAS_NULL_VB_LOGS.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 32 {
                    safety::log_line(&format!(
                        "DIAG_HANG_RTAS_NULL_VB #{n}: op={op_id} seg={seg_id} g={i}/{num_descs} flags={flags:#x} dest={dest_va:#x} src={src_va:#x} scratch={scratch_va:#x} vb=0x0 ib={ib:#x} xf={xf:#x} vc={} ic={} vfmt={} ifmt={} st={}",
                        tri.VertexCount,
                        tri.IndexCount,
                        tri.VertexFormat.0,
                        tri.IndexFormat.0,
                        tri.VertexBuffer.StrideInBytes,
                    ));
                }
            }
            if i == 0 || ((!vb_ok || !ib_ok || !xf_ok) && bad_geom_idx == 0) {
                g_vb_or_inst_va = vb;
                g_ib_va = ib;
                g_xform_va = xf;
                g_vcnt = tri.VertexCount;
                g_icnt = tri.IndexCount;
                g_vfmt_ifmt = ((tri.VertexFormat.0 as u32) & 0xFFFF)
                    | (((tri.IndexFormat.0 as u32) & 0xFFFF) << 16);
                g_stride = tri.VertexBuffer.StrideInBytes as u32;
                if !vb_ok || !ib_ok || !xf_ok {
                    bad_geom_idx = (i as u32) + 1;
                }
            }
            all_vb_ok &= vb_ok;
            all_ib_ok &= ib_ok;
            all_xf_ok &= xf_ok;
        }
        if all_vb_ok {
            checks |= 1 << 3;
        }
        if all_ib_ok {
            checks |= 1 << 4;
        }
        if all_xf_ok {
            checks |= 1 << 5;
        }
    }

    let rtas_ops = rtas_ops_or_init();
    let r = &rtas_ops[(op_id as usize) & RTAS_OP_MASK];
    r.seg_id.store(seg_id, Ordering::Relaxed);
    r.kind.store(kind, Ordering::Relaxed);
    r.flags.store(flags, Ordering::Relaxed);
    r.num_descs.store(num_descs, Ordering::Relaxed);
    r.dest_va.store(dest_va, Ordering::Relaxed);
    r.src_va.store(src_va, Ordering::Relaxed);
    r.scratch_va.store(scratch_va, Ordering::Relaxed);
    r.g_vb_or_inst_va.store(g_vb_or_inst_va, Ordering::Relaxed);
    r.g_ib_va.store(g_ib_va, Ordering::Relaxed);
    r.g_xform_va.store(g_xform_va, Ordering::Relaxed);
    r.post_va.store(post_va, Ordering::Relaxed);
    r.g_vcnt.store(g_vcnt, Ordering::Relaxed);
    r.g_icnt.store(g_icnt, Ordering::Relaxed);
    r.g_vfmt_ifmt.store(g_vfmt_ifmt, Ordering::Relaxed);
    r.g_stride.store(g_stride, Ordering::Relaxed);
    r.va_checks.store(checks, Ordering::Relaxed);
    r.bad_geom_idx.store(bad_geom_idx, Ordering::Relaxed);
    r.op_id.store(op_id, Ordering::Release);

    if checks != 0x7F {
        let n = RTAS_BAD_VA_LOGS.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 24 {
            safety::log_line(&format!(
                "DIAG_HANG_RTAS_BAD_VA #{n}: op={op_id} seg={seg_id} kind={kind} flags={flags:#x} n={num_descs} checks={checks:#x} bad_g={bad_geom_idx} dest={dest_va:#x} src={src_va:#x} scratch={scratch_va:#x} vb/inst={g_vb_or_inst_va:#x} ib={g_ib_va:#x} xf={g_xform_va:#x} post={post_va:#x} vc={g_vcnt} ic={g_icnt} vfmt={} ifmt={} st={g_stride}",
                g_vfmt_ifmt & 0xFFFF,
                g_vfmt_ifmt >> 16,
            ));
        }
    }

    if seg_id != 0 {
        if let Some(buf) = ensure_buf() {
            if supports_wbi(buf, cl_kind) {
                let params = [
                    D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                        Dest: slot_va(buf, cl_kind, seg_id, 1),
                        Value: 0x3100 | kind,
                    },
                    D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                        Dest: slot_va(buf, cl_kind, seg_id, 2),
                        Value: op_id,
                    },
                ];
                unsafe {
                    cl4.WriteBufferImmediate(params.len() as u32, params.as_ptr(), None);
                }
            }
        }
    }
    op_id
}

/// Emits a per-item pre-copy WriteBufferImmediate `[0x3203, op_id]` and captures dst/src VAs.
pub fn begin_rtas_copy(
    cl4: &ID3D12GraphicsCommandList4,
    cl_kind: u32,
    seg_id: u32,
    dst: u64,
    src: u64,
    mode: i32,
) -> u32 {
    if !enabled() {
        return 0;
    }
    let mut op_id = NEXT_RTAS_OP_ID.fetch_add(1, Ordering::Relaxed);
    if op_id == 0 {
        op_id = NEXT_RTAS_OP_ID.fetch_add(1, Ordering::Relaxed);
    }
    let mut checks = 0x7Cu32;
    if va_ok_any(dst) && (dst & 255) == 0 {
        checks |= 1 << 0;
    }
    if va_ok_any(src) && (src & 255) == 0 {
        checks |= 1 << 1;
    }
    let rtas_ops = rtas_ops_or_init();
    let r = &rtas_ops[(op_id as usize) & RTAS_OP_MASK];
    r.seg_id.store(seg_id, Ordering::Relaxed);
    r.kind.store(3, Ordering::Relaxed);
    r.flags.store(mode as u32, Ordering::Relaxed);
    r.num_descs.store(0, Ordering::Relaxed);
    r.dest_va.store(dst, Ordering::Relaxed);
    r.src_va.store(src, Ordering::Relaxed);
    r.scratch_va.store(0, Ordering::Relaxed);
    r.g_vb_or_inst_va.store(0, Ordering::Relaxed);
    r.g_ib_va.store(0, Ordering::Relaxed);
    r.g_xform_va.store(0, Ordering::Relaxed);
    r.post_va.store(0, Ordering::Relaxed);
    r.g_vcnt.store(0, Ordering::Relaxed);
    r.g_icnt.store(0, Ordering::Relaxed);
    r.g_vfmt_ifmt.store(0, Ordering::Relaxed);
    r.g_stride.store(0, Ordering::Relaxed);
    r.va_checks.store(checks, Ordering::Relaxed);
    r.bad_geom_idx.store(0, Ordering::Relaxed);
    r.op_id.store(op_id, Ordering::Release);

    if checks != 0x7F {
        let n = RTAS_BAD_VA_LOGS.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 24 {
            safety::log_line(&format!(
                "DIAG_HANG_RTAS_BAD_VA #{n}: COPY op={op_id} seg={seg_id} mode={mode} checks={checks:#x} dst={dst:#x} src={src:#x}"
            ));
        }
    }

    if seg_id != 0 {
        if let Some(buf) = ensure_buf() {
            if supports_wbi(buf, cl_kind) {
                let params = [
                    D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                        Dest: slot_va(buf, cl_kind, seg_id, 1),
                        Value: 0x3203,
                    },
                    D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                        Dest: slot_va(buf, cl_kind, seg_id, 2),
                        Value: op_id,
                    },
                ];
                unsafe {
                    cl4.WriteBufferImmediate(params.len() as u32, params.as_ptr(), None);
                }
            }
        }
    }
    op_id
}

#[inline]
pub fn end_rtas_op(
    cl4: &ID3D12GraphicsCommandList4,
    cl_kind: u32,
    seg_id: u32,
    op_id: u32,
    kind: u32,
) {
    if op_id == 0 || seg_id == 0 || !enabled() {
        return;
    }
    if let Some(buf) = ensure_buf() {
        if supports_wbi(buf, cl_kind) {
            let params = [
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 4),
                    Value: 0x3F00 | (kind & 0xF),
                },
                D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
                    Dest: slot_va(buf, cl_kind, seg_id, 5),
                    Value: op_id,
                },
            ];
            let modes = [
                D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT,
                D3D12_WRITEBUFFERIMMEDIATE_MODE_MARKER_OUT,
            ];
            unsafe {
                cl4.WriteBufferImmediate(
                    params.len() as u32,
                    params.as_ptr(),
                    Some(modes.as_ptr()),
                );
            }
        }
    }
}

fn format_rtas_op(op_id: u32) -> Option<String> {
    if op_id == 0 {
        return None;
    }
    let rtas_ops = rtas_ops_if_init()?;
    let r = &rtas_ops[(op_id as usize) & RTAS_OP_MASK];
    if r.op_id.load(Ordering::Acquire) != op_id {
        return None;
    }
    let vf_if = r.g_vfmt_ifmt.load(Ordering::Relaxed);
    Some(format!(
        "op={op_id} seg={} kind={} flags={:#x} n={} checks={:#x} bad_g={} dest={:#x} src={:#x} scratch={:#x} vb/inst={:#x} ib={:#x} xf={:#x} post={:#x} vc={} ic={} vfmt={} ifmt={} st={}",
        r.seg_id.load(Ordering::Relaxed),
        r.kind.load(Ordering::Relaxed),
        r.flags.load(Ordering::Relaxed),
        r.num_descs.load(Ordering::Relaxed),
        r.va_checks.load(Ordering::Relaxed),
        r.bad_geom_idx.load(Ordering::Relaxed),
        r.dest_va.load(Ordering::Relaxed),
        r.src_va.load(Ordering::Relaxed),
        r.scratch_va.load(Ordering::Relaxed),
        r.g_vb_or_inst_va.load(Ordering::Relaxed),
        r.g_ib_va.load(Ordering::Relaxed),
        r.g_xform_va.load(Ordering::Relaxed),
        r.post_va.load(Ordering::Relaxed),
        r.g_vcnt.load(Ordering::Relaxed),
        r.g_icnt.load(Ordering::Relaxed),
        vf_if & 0xFFFF,
        vf_if >> 16,
        r.g_stride.load(Ordering::Relaxed),
    ))
}

#[inline]
pub fn note_seg_submitted(seg_id: u32, waits_cnt: u32, sigs_cnt: u32) {
    if seg_id == 0 || !enabled() {
        return;
    }
    let m = &SEG_META[(seg_id as usize) & RING_MASK];
    if m.seg_id.load(Ordering::Relaxed) == seg_id {
        m.waits_cnt.store(waits_cnt, Ordering::Relaxed);
        m.sigs_cnt.store(sigs_cnt, Ordering::Relaxed);
        m.submitted.store(1, Ordering::Release);
    }
}

pub fn note_placed_tex_release(
    raw: usize,
    left: u32,
    hidx: usize,
    sblk: u32,
    cnt: u32,
    deferred: bool,
) {
    PLACED_TEX_FREE_TOTAL.fetch_add(1, Ordering::Relaxed);
    if left > 0 {
        let n = PLACED_TEX_FREE_ALIVE.fetch_add(1, Ordering::Relaxed) + 1;
        if !deferred && hidx < TAINTED_PLACED_TEX_HEAPS.len() {
            TAINTED_PLACED_TEX_HEAPS[hidx].store(true, Ordering::Release);
        }
        if n <= 16 || n % 250 == 0 {
            let tag = if deferred {
                "DIAG_HANG_DEFERRED: PlacedTexPool deferred block free (still alive"
            } else {
                "DIAG_HANG_UAF: PlacedTexPool freeing blocks while ID3D12Resource STILL ALIVE"
            };
            safety::log_line(&format!(
                "{tag} left={left})! #{n} raw={raw:#x} hidx={hidx} sblk={sblk} cnt={cnt} frame={}",
                crate::present::current_frame()
            ));
        }
    }
}

pub fn note_placed_tex_heap_dropped(hidx: usize) {
    PLACED_TEX_HEAP_DROP_TOTAL.fetch_add(1, Ordering::Relaxed);
    let tainted = hidx < TAINTED_PLACED_TEX_HEAPS.len()
        && TAINTED_PLACED_TEX_HEAPS[hidx].swap(false, Ordering::AcqRel);
    if tainted {
        let n = PLACED_TEX_HEAP_DROP_TAINTED.fetch_add(1, Ordering::Relaxed) + 1;
        safety::log_line(&format!(
            "DIAG_HANG_CRITICAL_UAF: PlacedTexPool DESTROYED ID3D12Heap hidx={hidx} that had ALIVE (left>0) placed resource(s)! #{n} frame={}",
            crate::present::current_frame()
        ));
    }
}

pub fn note_sparse_tex_release(raw: usize, left: u32, tile_cnt: usize) {
    SPARSE_TEX_FREE_TOTAL.fetch_add(1, Ordering::Relaxed);
    if left > 0 {
        let n = SPARSE_TEX_FREE_ALIVE.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 16 || n % 100 == 0 {
            safety::log_line(&format!(
                "DIAG_HANG_UAF: SparseTex whole_res dropped with refcount left={left} > 0! #{n} raw={raw:#x} tiles={tile_cnt} frame={}",
                crate::present::current_frame()
            ));
        }
    }
}

pub fn format_summary() -> String {
    format!(
        "placed_tex_free={}/alive={} heap_drop={}/tainted={} | sparse_free={}/alive={} | buf_ka_leak={} | rtas_null_ib={} rtas_null_vb={} rtas_bad_va={} | dir_splits={} miss_vb={} miss_ib={} | cbv=(pers={},big0={},null={})",
        PLACED_TEX_FREE_TOTAL.load(Ordering::Relaxed),
        PLACED_TEX_FREE_ALIVE.load(Ordering::Relaxed),
        PLACED_TEX_HEAP_DROP_TOTAL.load(Ordering::Relaxed),
        PLACED_TEX_HEAP_DROP_TAINTED.load(Ordering::Relaxed),
        SPARSE_TEX_FREE_TOTAL.load(Ordering::Relaxed),
        SPARSE_TEX_FREE_ALIVE.load(Ordering::Relaxed),
        PLACED_BUF_KEEPALIVE_LEAK.load(Ordering::Relaxed),
        RTAS_NULL_IB_LOGS.load(Ordering::Relaxed),
        RTAS_NULL_VB_LOGS.load(Ordering::Relaxed),
        RTAS_BAD_VA_LOGS.load(Ordering::Relaxed),
        DIRECT_CL_SPLITS.load(Ordering::Relaxed),
        DIRECT_SPLIT_MISSING_VB.load(Ordering::Relaxed),
        DIRECT_SPLIT_MISSING_IB.load(Ordering::Relaxed),
        CBV_DIAG_PERS.load(Ordering::Relaxed),
        CBV_DIAG_BIG0.load(Ordering::Relaxed),
        CBV_DIAG_NULL.load(Ordering::Relaxed),
    )
}

pub fn maybe_log_periodic(frame: u64) {
    if enabled() && frame > 0 && frame % 150 == 0 {
        safety::log_line(&format!("DIAG_HANG_STATS [f=#{frame}]: {}", format_summary()));
    }
}

/// Classifies a single recorded `op_id` inside a hung segment given `(issued_op, done_op)`
/// and whether the first uncompleted op has already been emitted.
#[inline]
fn classify_hung_seg_op(
    op_id: u32,
    issued_op: u32,
    done_op: u32,
    first_uncompleted_seen: &mut bool,
) -> &'static str {
    if done_op != 0 {
        if op_id <= done_op {
            "DONE  "
        } else if !*first_uncompleted_seen {
            *first_uncompleted_seen = true;
            "HUNG>>"
        } else if issued_op != 0 && op_id <= issued_op {
            "INFLT "
        } else {
            "UNRUN "
        }
    } else if issued_op != 0 {
        if op_id < issued_op {
            "ISSUED"
        } else if op_id == issued_op {
            *first_uncompleted_seen = true;
            "HUNG>>"
        } else {
            "UNRUN "
        }
    } else if !*first_uncompleted_seen {
        *first_uncompleted_seen = true;
        "HUNG>>"
    } else {
        "UNRUN "
    }
}

/// Collects every still-live `op_id` in `ops` belonging to `seg` within `[first_op..=last_op]`.
fn collect_seg_ops_from_ring(
    ops: &[DiagOpSlot],
    seg: u32,
    first_op: u32,
    last_op: u32,
) -> (Vec<u32>, bool) {
    if first_op == 0 || last_op < first_op {
        return (Vec::new(), false);
    }
    // Bound scan span in case of extreme cross-thread interleaving; 65536 is the full ring.
    let span = last_op.saturating_sub(first_op);
    let scan_lo = if span >= DIAG_OP_SLOTS as u32 {
        last_op.saturating_sub((DIAG_OP_SLOTS as u32) - 1)
    } else {
        first_op
    };
    let mut found = Vec::new();
    let mut any_missing = scan_lo > first_op;
    for cand in scan_lo..=last_op {
        let s = &ops[(cand as usize) & DIAG_OP_MASK];
        if s.op_id.load(Ordering::Acquire) == cand {
            if s.seg_id.load(Ordering::Relaxed) == seg {
                found.push(cand);
            }
        } else if cand == first_op || cand == last_op {
            any_missing = true;
        }
    }
    (found, any_missing)
}

fn format_last_pso_le(lo: u32, hi: u32) -> String {
    let h64 = ((hi as u64) << 32) | (lo as u64);
    if h64 == 0 {
        return "0x0".to_string();
    }
    let mut k = [0u8; 16];
    k[0..8].copy_from_slice(&h64.to_le_bytes());
    if let Some(name) = crate::shaders::lookup_name(&k) {
        format!("{h64:#018x}({name})")
    } else {
        format!("{h64:#018x}")
    }
}

/// Lock-free, zero-D3D12 dump invoked from `safety::trip_device_removed` right before `TerminateProcess`.
pub fn dump_on_device_removed() {
    if !enabled() {
        return;
    }
    safety::log_fatal_for_diag(&format!("DIAG_HANG_FINAL_STATS: {}", format_summary()));
    let Some(buf) = BC_BUF.get().and_then(|o| o.as_ref()) else {
        safety::log_fatal_for_diag("DIAG_HANG_BC: breadcrumb buffer not initialized");
        return;
    };
    let head = NEXT_SEG_ID.load(Ordering::Acquire).saturating_sub(1);
    let scan_n = head.min(512);
    let start_id = head.saturating_sub(scan_n).saturating_add(1);
    let op_head = NEXT_DIAG_OP_ID.load(Ordering::Acquire).saturating_sub(1);
    let mut active_lines: Vec<String> = Vec::new();
    let mut unstarted_lines: Vec<String> = Vec::new();
    let mut unstarted_submitted = 0u32;
    let mut completed = 0u32;
    let mut last_completed_line: Option<String> = None;

    let push_hung_seg_timeline = |out: &mut Vec<String>,
                                  seg: u32,
                                  w1: u32,
                                  w2: u32,
                                  w4: u32,
                                  w5: u32,
                                  first_op: u32,
                                  last_op: u32| {
        let is_rtas_issued = (w1 & 0xF000) == 0x3000 && w2 != 0;
        let is_rtas_done = (w4 & 0xF000) == 0x3000 && w5 != 0;
        if is_rtas_issued || is_rtas_done {
            let mut rtas_cands: Vec<u32> = Vec::new();
            for base_op in [w5, w2] {
                if base_op != 0 {
                    for cand in [
                        base_op.saturating_sub(1),
                        base_op,
                        base_op.saturating_add(1),
                    ] {
                        if cand != 0 && !rtas_cands.contains(&cand) {
                            rtas_cands.push(cand);
                        }
                    }
                }
            }
            rtas_cands.sort_unstable();
            for cand in rtas_cands {
                if let Some(s) = format_rtas_op(cand) {
                    let tag = if is_rtas_done && cand == w5 {
                        "DONE  "
                    } else if is_rtas_done && cand == w5.saturating_add(1) {
                        "HUNG>>"
                    } else if is_rtas_issued && cand == w2 {
                        "ISSUED"
                    } else {
                        "ADJ   "
                    };
                    out.push(format!("    RTAS[{tag}]: {s}"));
                }
            }
        }

        let issued_diag_op = if (w1 & 0xF000) != 0x3000 { w2 } else { 0 };
        let done_diag_op = if (w4 & 0xF000) != 0x3000 { w5 } else { 0 };

        if first_op != 0 && last_op >= first_op {
            if let Some(ops) = diag_ops_if_init() {
                let (seg_ops, wrapped) = collect_seg_ops_from_ring(ops, seg, first_op, last_op);
                if wrapped || seg_ops.is_empty() {
                    out.push(format!(
                        "    DIAG_OPS_RING_NOTE: seg_ops={} wrapped={} seg_range=[{first_op}..={last_op}] op_head={op_head} ring_slots={DIAG_OP_SLOTS}",
                        seg_ops.len(),
                        wrapped
                    ));
                }
                if !seg_ops.is_empty() {
                    let n = seg_ops.len();
                    let mut first_uncompleted_seen = false;
                    let mut tagged: Vec<(&'static str, u32)> = Vec::with_capacity(n);
                    let mut hung_idx: Option<usize> = None;
                    let mut issued_idx: Option<usize> = None;
                    for (idx, &oid) in seg_ops.iter().enumerate() {
                        let tag = classify_hung_seg_op(
                            oid,
                            issued_diag_op,
                            done_diag_op,
                            &mut first_uncompleted_seen,
                        );
                        if tag == "HUNG>>" {
                            hung_idx = Some(idx);
                        }
                        if issued_diag_op != 0 && oid == issued_diag_op {
                            issued_idx = Some(idx);
                        }
                        tagged.push((tag, oid));
                    }
                    // Print full CL when <= 64 ops; otherwise print head(4) + window around [HUNG..ISSUED] + tail(4).
                    let show_all = n <= 64;
                    let win_lo = hung_idx
                        .or(issued_idx)
                        .unwrap_or(0)
                        .saturating_sub(8);
                    let win_hi = issued_idx
                        .or(hung_idx)
                        .unwrap_or(n.saturating_sub(1))
                        .saturating_add(8)
                        .min(n.saturating_sub(1));
                    let mut prev_printed: Option<usize> = None;
                    for (idx, &(tag, oid)) in tagged.iter().enumerate() {
                        let keep = show_all
                            || idx < 4
                            || idx + 4 >= n
                            || (idx >= win_lo && idx <= win_hi);
                        if !keep {
                            continue;
                        }
                        if let Some(pp) = prev_printed
                            && idx > pp + 1
                        {
                            out.push(format!("    ... ({} ops omitted) ...", idx - pp - 1));
                        }
                        prev_printed = Some(idx);
                        if let Some(desc) = format_diag_op(oid) {
                            let marker = if issued_diag_op != 0 && oid == issued_diag_op {
                                " <-- GPU_ISSUED"
                            } else if done_diag_op != 0 && oid == done_diag_op {
                                " <-- GPU_DONE"
                            } else {
                                ""
                            };
                            out.push(format!("    [{idx:03}/{n:03} {tag}] {desc}{marker}"));
                        }
                    }
                    return;
                }
            }
        }

        // Fallback if segment had no recorded first_op..last_op or ring wrapped: probe exact w5/w2.
        for (lbl, oid) in [("DONE_EXACT", done_diag_op), ("ISSUED_EXACT", issued_diag_op)] {
            if oid != 0 {
                if let Some(desc) = format_diag_op(oid) {
                    out.push(format!("    OP_{lbl}: {desc}"));
                }
            }
        }
    };

    for id in start_id..=head {
        let idx = (id as usize) & RING_MASK;
        let m = &SEG_META[idx];
        if m.seg_id.load(Ordering::Acquire) != id {
            continue;
        }
        let cl_kind = m.cl_kind.load(Ordering::Relaxed);
        let qbuf = buf_for_kind(buf, cl_kind);
        let base = idx * SLOT_WORDS;
        let w0 = unsafe { std::ptr::read_volatile(qbuf.cpu_ptr.add(base)) };
        let w1 = unsafe { std::ptr::read_volatile(qbuf.cpu_ptr.add(base + 1)) };
        let w2 = unsafe { std::ptr::read_volatile(qbuf.cpu_ptr.add(base + 2)) };
        let w3 = unsafe { std::ptr::read_volatile(qbuf.cpu_ptr.add(base + 3)) };
        let w4 = unsafe { std::ptr::read_volatile(qbuf.cpu_ptr.add(base + 4)) };
        let w5 = unsafe { std::ptr::read_volatile(qbuf.cpu_ptr.add(base + 5)) };
        let entered = w0 == id;
        let finished = w3 == id;
        let sub = m.submitted.load(Ordering::Acquire) != 0;
        let qname = cl_kind_name(cl_kind);
        let last_op = m.last_op_id.load(Ordering::Relaxed);
        let first_op = m.first_op_id.load(Ordering::Relaxed);
        if entered && finished {
            completed += 1;
            let op_desc = format_diag_op(last_op).unwrap_or_default();
            last_completed_line = Some(format!(
                "  LAST_COMPLETED seg={id} {qname}(k={cl_kind}) cl={:#x} f=#{} ops=(d={},c={},rt={}) last_op=({op_desc})",
                m.cl_raw.load(Ordering::Relaxed),
                m.frame.load(Ordering::Relaxed),
                m.draws.load(Ordering::Relaxed),
                m.dispatches.load(Ordering::Relaxed),
                m.rtas_builds.load(Ordering::Relaxed),
            ));
        } else if entered && !finished {
            let pso_str = format_last_pso_le(
                m.last_pso_lo.load(Ordering::Relaxed),
                m.last_pso_hi.load(Ordering::Relaxed),
            );
            active_lines.push(format!(
                "  IN_FLIGHT_HUNG seg={id} {qname}(k={cl_kind}) cl={:#x} f=#{} split={} sub={} w={} s={} cpu_ops=(d={},c={},rt={}) gpu_issued=({}({w1:#x}),op={w2}) gpu_done=({}({w4:#x}),op={w5}) cpu_last=(st={:#x},op={last_op},first_op={first_op},pso={pso_str},miss_ia={})",
                m.cl_raw.load(Ordering::Relaxed),
                m.frame.load(Ordering::Relaxed),
                m.split_idx.load(Ordering::Relaxed),
                u8::from(sub),
                m.waits_cnt.load(Ordering::Relaxed),
                m.sigs_cnt.load(Ordering::Relaxed),
                m.draws.load(Ordering::Relaxed),
                m.dispatches.load(Ordering::Relaxed),
                m.rtas_builds.load(Ordering::Relaxed),
                op_kind_name(w1),
                op_kind_name(w4),
                m.last_stage.load(Ordering::Relaxed),
                m.split_missing_ia.load(Ordering::Relaxed),
            ));
            push_hung_seg_timeline(&mut active_lines, id, w1, w2, w4, w5, first_op, last_op);
        } else if sub && !entered {
            unstarted_submitted += 1;
            if unstarted_lines.len() < 16 {
                unstarted_lines.push(format!(
                    "  SUBMITTED_NOT_STARTED seg={id} {qname}(k={cl_kind}) cl={:#x} f=#{} split={} w={} s={} ops=(d={},c={},rt={}) first_op={first_op} last_op={last_op}",
                    m.cl_raw.load(Ordering::Relaxed),
                    m.frame.load(Ordering::Relaxed),
                    m.split_idx.load(Ordering::Relaxed),
                    m.waits_cnt.load(Ordering::Relaxed),
                    m.sigs_cnt.load(Ordering::Relaxed),
                    m.draws.load(Ordering::Relaxed),
                    m.dispatches.load(Ordering::Relaxed),
                    m.rtas_builds.load(Ordering::Relaxed),
                ));
                if first_op != 0 {
                    if let Some(d) = format_diag_op(first_op) {
                        unstarted_lines.push(format!("    FIRST_OP: {d}"));
                    }
                }
                if last_op != 0 && last_op != first_op {
                    if let Some(d) = format_diag_op(last_op) {
                        unstarted_lines.push(format!("    LAST_OP : {d}"));
                    }
                }
            }
        }
    }

    let hung_seg_cnt = active_lines
        .iter()
        .filter(|l| l.starts_with("  IN_FLIGHT_HUNG "))
        .count();
    safety::log_fatal_for_diag(&format!(
        "DIAG_HANG_BC_SUMMARY: scanned=[{start_id}..={head}] op_head={op_head} completed={completed} in_flight_hung={hung_seg_cnt} submitted_not_started={unstarted_submitted}",
    ));
    if let Some(lc) = last_completed_line {
        safety::log_fatal_for_diag(&lc);
    }
    for line in active_lines.iter().take(256) {
        safety::log_fatal_for_diag(line);
    }
    for line in unstarted_lines.iter().take(24) {
        safety::log_fatal_for_diag(line);
    }

    // Recent UpdateTileMappings calls (sparse texture tile map / unmap)
    let tile_head = NEXT_TILE_OP_ID.load(Ordering::Acquire).saturating_sub(1);
    if tile_head > 0 {
        let t_lo = tile_head.saturating_sub(7).max(1);
        safety::log_fatal_for_diag(&format!(
            "DIAG_HANG_RECENT_TILE_OPS (total={tile_head}, showing {t_lo}..={tile_head}):"
        ));
        for tid in t_lo..=tile_head {
            let s = &TILE_OPS[(tid as usize) & TILE_OP_MASK];
            if s.op_id.load(Ordering::Acquire) == tid {
                let act = if s.is_unmap.load(Ordering::Relaxed) != 0 {
                    "UNMAP(NULL)"
                } else {
                    "MAP"
                };
                safety::log_fatal_for_diag(&format!(
                    "  tile#{tid} {act} f=#{} res={:#x} heap={:#x} sub={} tiles={} regions={}",
                    s.frame.load(Ordering::Relaxed),
                    s.res_raw.load(Ordering::Relaxed),
                    s.heap_raw.load(Ordering::Relaxed),
                    s.subresource.load(Ordering::Relaxed),
                    s.num_tiles.load(Ordering::Relaxed),
                    s.regions.load(Ordering::Relaxed),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diag_ops_ring_survives_multi_frame_interleaving() {
        assert_eq!(DIAG_OP_SLOTS, 65536);
        assert_eq!(SLOT_WORDS, 8);
        assert_eq!(SLOT_STRIDE, 32);

        let ops: Box<[DiagOpSlot]> = (0..DIAG_OP_SLOTS)
            .map(|_| DiagOpSlot::new())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let target_seg = 114_490u32;
        let expected_ops: Vec<u32> = (0..19).map(|i| 1_839_105 + i * 4).collect();
        for &oid in &expected_ops {
            let s = &ops[(oid as usize) & DIAG_OP_MASK];
            s.seg_id.store(target_seg, Ordering::Relaxed);
            s.kind.store(OP_DISPATCH, Ordering::Relaxed);
            s.op_id.store(oid, Ordering::Release);
        }
        // Simulate 10,000 subsequent ops (~3 full 3D frames recorded ahead on CPU).
        let after_start = *expected_ops.last().unwrap() + 1;
        for oid in after_start..(after_start + 10_000) {
            let s = &ops[(oid as usize) & DIAG_OP_MASK];
            s.seg_id.store(target_seg + 10, Ordering::Relaxed);
            s.kind.store(OP_DISPATCH, Ordering::Relaxed);
            s.op_id.store(oid, Ordering::Release);
        }
        let (found, wrapped) = collect_seg_ops_from_ring(
            &ops,
            target_seg,
            *expected_ops.first().unwrap(),
            *expected_ops.last().unwrap(),
        );
        assert!(!wrapped);
        assert_eq!(found, expected_ops);
    }

    #[test]
    fn hung_op_classification_pinpoints_first_uncompleted_in_concurrent_block() {
        // Case 1: With EOP completion (`done_op != 0`, e.g. RT GI / RTAS / DIAG_HANG=2):
        // op 14 completed (MARKER_OUT), op 18 hung inside a barrier-free block,
        // and front-end kept issuing up to op 22.
        let ops = [10u32, 14, 18, 22, 26];
        let mut seen = false;
        let tags: Vec<&str> = ops
            .iter()
            .map(|&oid| classify_hung_seg_op(oid, 22, 14, &mut seen))
            .collect();
        assert_eq!(tags, vec!["DONE  ", "DONE  ", "HUNG>>", "INFLT ", "UNRUN "]);

        // Case 2: Without per-op EOP (`done_op == 0`, standard DIAG_HANG=1 non-RT compute):
        // front-end issued up to op 18; ops before 18 are ISSUED, op 18 is HUNG>>, after is UNRUN.
        let mut seen2 = false;
        let tags2: Vec<&str> = ops
            .iter()
            .map(|&oid| classify_hung_seg_op(oid, 18, 0, &mut seen2))
            .collect();
        assert_eq!(tags2, vec!["ISSUED", "ISSUED", "HUNG>>", "UNRUN ", "UNRUN "]);

        // Case 3: Neither done nor issued recorded yet (`done_op == 0, issued_op == 0`):
        let mut seen3 = false;
        let tags3: Vec<&str> = ops
            .iter()
            .map(|&oid| classify_hung_seg_op(oid, 0, 0, &mut seen3))
            .collect();
        assert_eq!(tags3, vec!["HUNG>>", "UNRUN ", "UNRUN ", "UNRUN ", "UNRUN "]);
    }

    #[test]
    fn last_pso_le_format_matches_comp_prog_hash() {
        let hash: u64 = 0x49a9_a728_5181_ead5;
        let k = hash.to_le_bytes();
        let lo = u32::from_le_bytes([k[0], k[1], k[2], k[3]]);
        let hi = u32::from_le_bytes([k[4], k[5], k[6], k[7]]);
        let formatted = format_last_pso_le(lo, hi);
        assert!(
            formatted.starts_with("0x49a9a7285181ead5"),
            "unexpected format: {formatted}"
        );
    }
}
