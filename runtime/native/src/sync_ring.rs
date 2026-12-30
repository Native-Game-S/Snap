//! Default-OFF low-overhead per-queue GPU Sync Ring & Thread State Tracker (`GTA6_DIAG_SYNC_RING=1`).
//!
//! Records every `Wait`, `Signal`, `ExecuteCommandLists`, `UpdateTileMappings`, `Present`, and CPU
//! `ID3D12Fence::Signal` into a fixed-size, lock-free atomic ring buffer per watched queue (~15-20 ns
//! per op, zero heap allocations, zero locks, zero COM calls on the hot path; ~0.5 ns single relaxed
//! atomic load when disabled).
//!
//! When the GPU Watchdog (`0xDEAD6900`), Hard Watchdog (`0xDEAD6901/6902`), or DeviceRemoved breaker
//! (`0xDEADD312`) fires, `dump_on_watchdog()` prints:
//! 1. Every queue's submitted-but-uncompleted entries (plus 4 context entries before the last completed
//!    watchdog fence signal);
//! 2. A deduplicated fence summary comparing live `GetCompletedValue()` against max waited & max
//!    signaled values (when `allow_com == true`);
//! 3. Active submission & fence-waiting thread states with elapsed wait durations.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::ID3D12Fence;
use windows_core::Interface;
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::safety::{self, MAX_WATCHED_QUEUES};

/// Dedicated ring slot index for CPU-side `ID3D12Fence::Signal` calls (e.g. `upload_epoch_publish`).
pub const CPU_RING_SLOT: usize = MAX_WATCHED_QUEUES;
const TOTAL_RING_SLOTS: usize = MAX_WATCHED_QUEUES + 1;
const RING_CAP: usize = 256; // power of 2 (covers 4-5 frames of Q_DIRECT_0 without wrapping)
const RING_MASK: usize = RING_CAP - 1;

const MAX_TRACKED_THREADS: usize = 32;
const MAX_NAMED_FENCES: usize = 32;

// Sync operation kinds (packed into meta[7:0])
pub const OP_WAIT: u8 = 1;
pub const OP_SIGNAL: u8 = 2;
pub const OP_EXEC: u8 = 3;
pub const OP_TILE_MAP: u8 = 4;
pub const OP_CPU_SIGNAL: u8 = 5;
pub const OP_PRESENT: u8 = 6;

// Callsite tags (packed into meta[15:8])
pub const TAG_WD_SIGNAL: u8 = 1;
pub const TAG_EXEC_WAIT_BUF: u8 = 2;
pub const TAG_EXEC_WAIT_TEX: u8 = 3;
pub const TAG_EXEC_BATCH: u8 = 4;
pub const TAG_RAGE_SYNC_SIGNAL: u8 = 5;
pub const TAG_RAGE_SYNC_WAIT: u8 = 6;
pub const TAG_RAGE_QUEUE_SIGNAL: u8 = 7;
pub const TAG_BUF_DMA_EXEC: u8 = 8;
pub const TAG_BUF_DMA_SIGNAL: u8 = 9;
pub const TAG_TEX_DMA_EXEC: u8 = 10;
pub const TAG_TILE_MAP: u8 = 11;
pub const TAG_TILE_UNMAP: u8 = 12;
pub const TAG_UPLOAD_EPOCH_PUB: u8 = 13;
pub const TAG_PRESENT_FLIP: u8 = 14;
pub const TAG_OUTDOOR_CAP_SIG: u8 = 15;
pub const TAG_VID_REC_SIG: u8 = 16;
pub const TAG_PROBE_SIG: u8 = 17;
pub const TAG_UPLOAD_EPOCH_WAIT: u8 = 18;
pub const TAG_BUF_DMA_READER_WAIT: u8 = 19;

// Submission / wait thread states
pub const THR_IDLE: u32 = 0;
pub const THR_SUB_EXEC_WAIT_BUF: u32 = 1;
pub const THR_SUB_EXEC_WAIT_TEX: u32 = 2;
pub const THR_SUB_EXEC_SUBMIT: u32 = 3;
pub const THR_SUB_SYNC_NODE: u32 = 4;
pub const THR_SUB_QUEUE_SIGNAL: u32 = 5;
pub const THR_SUB_PRESENT_LATENCY: u32 = 6;
pub const THR_SUB_PRESENT_BB_FENCE: u32 = 7;
pub const THR_SUB_PRESENT_DXGI: u32 = 8;
pub const THR_CPU_FENCE_WAIT_RAGE: u32 = 9;
pub const THR_CPU_WAIT_QUEUE_SLOT: u32 = 10;
pub const THR_CPU_ASYNC_TEX_WAIT: u32 = 11;
pub const THR_CPU_BUF_DMA_WAIT: u32 = 12;
pub const THR_CPU_OUTDOOR_CAP_WAIT: u32 = 13;

static SYNC_RING_STATE: AtomicU8 = AtomicU8::new(0); // 0=uninit, 1=off, 2=on
static QPC_T0: AtomicU64 = AtomicU64::new(0);
static QPC_FREQ: OnceLock<f64> = OnceLock::new();
static UPLOAD_EPOCH_FENCE_RAW: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn qpc_now() -> u64 {
    let mut v: i64 = 0;
    unsafe { QueryPerformanceCounter(&mut v) };
    v as u64
}

fn qpc_freq_hz() -> f64 {
    *QPC_FREQ.get_or_init(|| {
        let mut f: i64 = 10_000_000;
        unsafe { QueryPerformanceFrequency(&mut f) };
        (f.max(1)) as f64
    })
}

fn qpc_t0() -> u64 {
    let cur = QPC_T0.load(Ordering::Relaxed);
    if cur != 0 {
        return cur;
    }
    let now = qpc_now().max(1);
    let _ = QPC_T0.compare_exchange(0, now, Ordering::AcqRel, Ordering::Acquire);
    QPC_T0.load(Ordering::Acquire)
}

#[cold]
fn init_sync_ring_state() -> bool {
    let on = std::env::var("GTA6_DIAG_SYNC_RING").is_ok_and(|v| {
        let t = v.trim();
        !t.is_empty() && t != "0"
    });
    let _ = qpc_t0();
    let _ = qpc_freq_hz();
    SYNC_RING_STATE.store(if on { 2 } else { 1 }, Ordering::Release);
    if on {
        safety::log_line("DIAG: GTA6_DIAG_SYNC_RING=1 enabled (256-entry lock-free per-queue ring + thread state tracker)");
    }
    on
}

#[inline]
pub fn enabled() -> bool {
    match SYNC_RING_STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => init_sync_ring_state(),
    }
}

struct SyncRingEntry {
    seq: AtomicU64, // 0 = empty; odd = writing; even = committed (2*seq)
    qpc: AtomicU64,
    fence_ptr: AtomicUsize,
    value: AtomicU64,
    meta: AtomicU64, // op[7:0] | tag[15:8] | extra[31:16] | tid[63:32]
}

impl SyncRingEntry {
    const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            qpc: AtomicU64::new(0),
            fence_ptr: AtomicUsize::new(0),
            value: AtomicU64::new(0),
            meta: AtomicU64::new(0),
        }
    }
}

struct QueueSyncRing {
    next_seq: AtomicU64,
    entries: [SyncRingEntry; RING_CAP],
}

impl QueueSyncRing {
    const fn new() -> Self {
        Self {
            next_seq: AtomicU64::new(0),
            entries: [const { SyncRingEntry::new() }; RING_CAP],
        }
    }
}

static RINGS: [QueueSyncRing; TOTAL_RING_SLOTS] = [const { QueueSyncRing::new() }; TOTAL_RING_SLOTS];

// Static named-fence lookup (lock-free linear scan, populated only on init).
struct NamedFenceSlot {
    ptr: AtomicUsize,
    name_idx: AtomicU8, // 0=unused, 1..=N
}
static NAMED_FENCES: [NamedFenceSlot; MAX_NAMED_FENCES] = [const {
    NamedFenceSlot {
        ptr: AtomicUsize::new(0),
        name_idx: AtomicU8::new(0),
    }
}; MAX_NAMED_FENCES];

pub const FNAME_MAIN: u8 = 1;
pub const FNAME_UPLOAD: u8 = 2;
pub const FNAME_BUF_DMA: u8 = 3;
pub const FNAME_UPLOAD_EPOCH: u8 = 4;
pub const FNAME_Q_COMPUTE_0: u8 = 5;
pub const FNAME_Q_COPY_0: u8 = 6;
pub const FNAME_Q_COMPUTE_1: u8 = 7;
pub const FNAME_Q_COMPUTE_2: u8 = 8;
pub const FNAME_Q_COMPUTE_3: u8 = 9;
pub const FNAME_OUTDOOR_CAP: u8 = 10;
pub const FNAME_VID_REC: u8 = 11;
pub const FNAME_PROBE: u8 = 12;
pub const FNAME_WD_OTHER: u8 = 13;

fn fence_name_from_id(id: u8) -> &'static str {
    match id {
        FNAME_MAIN => "Q_DIRECT_0/main_fence",
        FNAME_UPLOAD => "Q_UPLOAD/upload_fence",
        FNAME_BUF_DMA => "BUF_UPLOAD_FENCE",
        FNAME_UPLOAD_EPOCH => "RAGE_UPLOAD_EPOCH",
        FNAME_Q_COMPUTE_0 => "Q_COMPUTE_0/wd",
        FNAME_Q_COPY_0 => "Q_COPY_0/wd",
        FNAME_Q_COMPUTE_1 => "Q_COMPUTE_1/wd",
        FNAME_Q_COMPUTE_2 => "Q_COMPUTE_2/wd",
        FNAME_Q_COMPUTE_3 => "Q_COMPUTE_3/wd",
        FNAME_OUTDOOR_CAP => "OUTDOOR_CAP",
        FNAME_VID_REC => "VID_REC",
        FNAME_PROBE => "PROBE_PIXELS",
        FNAME_WD_OTHER => "Q_OTHER/wd",
        _ => "RAGE_FENCE",
    }
}

pub fn register_fence_name(raw: *mut c_void, name_id: u8) {
    let p = raw as usize;
    if p == 0 {
        return;
    }
    if name_id == FNAME_UPLOAD_EPOCH {
        UPLOAD_EPOCH_FENCE_RAW.store(p, Ordering::Release);
    }
    for slot in &NAMED_FENCES {
        let cur = slot.ptr.load(Ordering::Acquire);
        if cur == p {
            slot.name_idx.store(name_id, Ordering::Release);
            return;
        }
        if cur == 0
            && slot
                .ptr
                .compare_exchange(0, p, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            slot.name_idx.store(name_id, Ordering::Release);
            return;
        }
    }
}

pub fn register_queue_fence_name(name: &str, raw: *mut c_void) {
    let id = match name {
        "Q_DIRECT_0" => FNAME_MAIN,
        "Q_UPLOAD" => FNAME_UPLOAD,
        "Q_COMPUTE_0" => FNAME_Q_COMPUTE_0,
        "Q_COPY_0" => FNAME_Q_COPY_0,
        "Q_COMPUTE_1" => FNAME_Q_COMPUTE_1,
        "Q_COMPUTE_2" => FNAME_Q_COMPUTE_2,
        "Q_COMPUTE_3" => FNAME_Q_COMPUTE_3,
        _ => FNAME_WD_OTHER,
    };
    register_fence_name(raw, id);
}

#[inline]
pub fn is_upload_epoch_fence(raw: *mut c_void) -> bool {
    let u = UPLOAD_EPOCH_FENCE_RAW.load(Ordering::Relaxed);
    u != 0 && u == (raw as usize)
}

fn lookup_fence_name(ptr: usize) -> &'static str {
    if ptr == 0 {
        return "-";
    }
    for slot in &NAMED_FENCES {
        let cur = slot.ptr.load(Ordering::Acquire);
        if cur == ptr {
            return fence_name_from_id(slot.name_idx.load(Ordering::Relaxed));
        }
        if cur == 0 {
            break;
        }
    }
    "RAGE_XSYNC/QFENCE"
}

fn op_str(op: u8) -> &'static str {
    match op {
        OP_WAIT => "WAIT",
        OP_SIGNAL => "SIGNAL",
        OP_EXEC => "EXEC",
        OP_TILE_MAP => "TILE",
        OP_CPU_SIGNAL => "CPU_SIG",
        OP_PRESENT => "PRESENT",
        _ => "?",
    }
}

fn tag_str(tag: u8) -> &'static str {
    match tag {
        TAG_WD_SIGNAL => "wd_sig",
        TAG_EXEC_WAIT_BUF => "exec_wait_buf",
        TAG_EXEC_WAIT_TEX => "exec_wait_tex",
        TAG_EXEC_BATCH => "exec_batch",
        TAG_RAGE_SYNC_SIGNAL => "rage_sync_sig",
        TAG_RAGE_SYNC_WAIT => "rage_sync_wait",
        TAG_RAGE_QUEUE_SIGNAL => "rage_q_sig",
        TAG_BUF_DMA_EXEC => "buf_dma_exec",
        TAG_BUF_DMA_SIGNAL => "buf_dma_sig",
        TAG_TEX_DMA_EXEC => "tex_dma_exec",
        TAG_TILE_MAP => "tile_map",
        TAG_TILE_UNMAP => "tile_unmap",
        TAG_UPLOAD_EPOCH_PUB => "upload_epoch_pub",
        TAG_PRESENT_FLIP => "present_flip",
        TAG_OUTDOOR_CAP_SIG => "outdoor_cap_sig",
        TAG_VID_REC_SIG => "vid_rec_sig",
        TAG_PROBE_SIG => "probe_sig",
        TAG_UPLOAD_EPOCH_WAIT => "upload_epoch_wait",
        TAG_BUF_DMA_READER_WAIT => "buf_dma_rdr_wait",
        _ => "unknown",
    }
}

fn thr_state_str(st: u32) -> &'static str {
    match st {
        THR_IDLE => "IDLE",
        THR_SUB_EXEC_WAIT_BUF => "SUB_EXEC_WAIT_BUF",
        THR_SUB_EXEC_WAIT_TEX => "SUB_EXEC_WAIT_TEX",
        THR_SUB_EXEC_SUBMIT => "SUB_EXEC_SUBMIT",
        THR_SUB_SYNC_NODE => "SUB_SYNC_NODE",
        THR_SUB_QUEUE_SIGNAL => "SUB_QUEUE_SIGNAL",
        THR_SUB_PRESENT_LATENCY => "SUB_PRESENT_LATENCY",
        THR_SUB_PRESENT_BB_FENCE => "SUB_PRESENT_BB_FENCE",
        THR_SUB_PRESENT_DXGI => "SUB_PRESENT_DXGI",
        THR_CPU_FENCE_WAIT_RAGE => "CPU_FENCE_WAIT_RAGE",
        THR_CPU_WAIT_QUEUE_SLOT => "CPU_WAIT_QUEUE_SLOT",
        THR_CPU_ASYNC_TEX_WAIT => "CPU_ASYNC_TEX_WAIT",
        THR_CPU_BUF_DMA_WAIT => "CPU_BUF_DMA_WAIT",
        THR_CPU_OUTDOOR_CAP_WAIT => "CPU_OUTDOOR_CAP_WAIT",
        _ => "UNKNOWN",
    }
}

/// Records one sync/submission event into `slot_id`'s 128-entry lock-free ring.
/// No-op (~0.5 ns) when `GTA6_DIAG_SYNC_RING` is not enabled.
#[inline]
pub fn record(
    slot_id: usize,
    op: u8,
    tag: u8,
    fence_ptr: *mut c_void,
    value: u64,
    extra: u16,
) {
    if !enabled() || slot_id >= TOTAL_RING_SLOTS {
        return;
    }
    let ring = &RINGS[slot_id];
    let seq = ring.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let e = &ring.entries[(seq as usize) & RING_MASK];
    let tid = unsafe { GetCurrentThreadId() };
    let qpc = qpc_now();
    let meta = (op as u64)
        | ((tag as u64) << 8)
        | ((extra as u64) << 16)
        | ((tid as u64) << 32);
    // Seqlock write protocol: odd during write, even on commit.
    e.seq.store((seq << 1) - 1, Ordering::Release);
    e.qpc.store(qpc, Ordering::Relaxed);
    e.fence_ptr.store(fence_ptr as usize, Ordering::Relaxed);
    e.value.store(value, Ordering::Relaxed);
    e.meta.store(meta, Ordering::Relaxed);
    e.seq.store(seq << 1, Ordering::Release);
}

// =============================================================================
// Lock-Free Per-Thread Submission / Wait State Tracker
// =============================================================================

struct ThreadStateSlot {
    tid: AtomicU32,
    state: AtomicU32,
    last_state: AtomicU32,
    fence_ptr: AtomicUsize,
    want_val: AtomicU64,
    enter_qpc: AtomicU64,
    extra: AtomicU64,
}

impl ThreadStateSlot {
    const fn new() -> Self {
        Self {
            tid: AtomicU32::new(0),
            state: AtomicU32::new(THR_IDLE),
            last_state: AtomicU32::new(THR_IDLE),
            fence_ptr: AtomicUsize::new(0),
            want_val: AtomicU64::new(0),
            enter_qpc: AtomicU64::new(0),
            extra: AtomicU64::new(0),
        }
    }
}

static THREAD_STATES: [ThreadStateSlot; MAX_TRACKED_THREADS] =
    [const { ThreadStateSlot::new() }; MAX_TRACKED_THREADS];
static SUBMISSION_TID: AtomicU32 = AtomicU32::new(0);

#[inline]
pub fn note_submission_thread() {
    if !enabled() {
        return;
    }
    if SUBMISSION_TID.load(Ordering::Relaxed) == 0 {
        SUBMISSION_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    }
}

fn thread_slot_idx() -> usize {
    thread_local! {
        static MY_SLOT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }
    MY_SLOT.with(|c| {
        let cur = c.get();
        if cur != usize::MAX {
            return cur;
        }
        let tid = unsafe { GetCurrentThreadId() }.max(1);
        for (i, s) in THREAD_STATES.iter().enumerate() {
            let existing = s.tid.load(Ordering::Acquire);
            if existing == tid {
                c.set(i);
                return i;
            }
            if existing == 0
                && s.tid
                    .compare_exchange(0, tid, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                c.set(i);
                return i;
            }
        }
        MAX_TRACKED_THREADS
    })
}

pub struct ScopedThreadState {
    slot: usize,
    prev_state: u32,
    prev_fence: usize,
    prev_val: u64,
    prev_qpc: u64,
    prev_extra: u64,
}

impl ScopedThreadState {
    #[inline]
    pub fn enter(state: u32, fence_ptr: *mut c_void, want_val: u64, extra: u64) -> Self {
        if !enabled() {
            return Self {
                slot: usize::MAX,
                prev_state: 0,
                prev_fence: 0,
                prev_val: 0,
                prev_qpc: 0,
                prev_extra: 0,
            };
        }
        let slot = thread_slot_idx();
        if slot >= MAX_TRACKED_THREADS {
            return Self {
                slot: usize::MAX,
                prev_state: 0,
                prev_fence: 0,
                prev_val: 0,
                prev_qpc: 0,
                prev_extra: 0,
            };
        }
        let s = &THREAD_STATES[slot];
        let prev_state = s.state.load(Ordering::Relaxed);
        let prev_fence = s.fence_ptr.load(Ordering::Relaxed);
        let prev_val = s.want_val.load(Ordering::Relaxed);
        let prev_qpc = s.enter_qpc.load(Ordering::Relaxed);
        let prev_extra = s.extra.load(Ordering::Relaxed);
        s.fence_ptr.store(fence_ptr as usize, Ordering::Relaxed);
        s.want_val.store(want_val, Ordering::Relaxed);
        s.extra.store(extra, Ordering::Relaxed);
        s.enter_qpc.store(qpc_now(), Ordering::Relaxed);
        s.last_state.store(state, Ordering::Relaxed);
        s.state.store(state, Ordering::Release);
        Self {
            slot,
            prev_state,
            prev_fence,
            prev_val,
            prev_qpc,
            prev_extra,
        }
    }
}

impl Drop for ScopedThreadState {
    #[inline]
    fn drop(&mut self) {
        if self.slot < MAX_TRACKED_THREADS {
            let s = &THREAD_STATES[self.slot];
            s.fence_ptr.store(self.prev_fence, Ordering::Relaxed);
            s.want_val.store(self.prev_val, Ordering::Relaxed);
            s.extra.store(self.prev_extra, Ordering::Relaxed);
            s.enter_qpc.store(self.prev_qpc, Ordering::Relaxed);
            s.state.store(self.prev_state, Ordering::Release);
        }
    }
}

// =============================================================================
// Watchdog Dump (Lock-Free Reader; Optional Live Fence Query when `allow_com`)
// =============================================================================

#[derive(Clone, Copy)]
struct SnapEntry {
    seq: u64,
    qpc: u64,
    fence_ptr: usize,
    value: u64,
    op: u8,
    tag: u8,
    extra: u16,
    tid: u32,
}

fn read_ring_snapshot(slot_id: usize) -> Vec<SnapEntry> {
    let ring = &RINGS[slot_id];
    let mut out = Vec::with_capacity(RING_CAP);
    for e in &ring.entries {
        let s1 = e.seq.load(Ordering::Acquire);
        if s1 == 0 || (s1 & 1) != 0 {
            continue;
        }
        let qpc = e.qpc.load(Ordering::Relaxed);
        let fence_ptr = e.fence_ptr.load(Ordering::Relaxed);
        let value = e.value.load(Ordering::Relaxed);
        let meta = e.meta.load(Ordering::Relaxed);
        let s2 = e.seq.load(Ordering::Acquire);
        if s1 != s2 {
            continue;
        }
        out.push(SnapEntry {
            seq: s1 >> 1,
            qpc,
            fence_ptr,
            value,
            op: (meta & 0xFF) as u8,
            tag: ((meta >> 8) & 0xFF) as u8,
            extra: ((meta >> 16) & 0xFFFF) as u16,
            tid: (meta >> 32) as u32,
        });
    }
    out.sort_unstable_by_key(|x| x.seq);
    out
}

fn query_fence_completed(ptr: usize) -> Option<u64> {
    if ptr < 0x10000 {
        return None;
    }
    let raw = ptr as *mut c_void;
    let f = unsafe { <ID3D12Fence as Interface>::from_raw_borrowed(&raw) }?;
    Some(unsafe { f.GetCompletedValue() })
}

#[derive(Default)]
struct FenceSummary {
    max_wait: u64,
    wait_q_mask: u32,
    max_sig: u64,
    sig_q_mask: u32,
    completed: Option<u64>,
    in_uncompleted: bool,
}

fn format_q_mask(mask: u32, names: &[String]) -> String {
    if mask == 0 {
        return String::from("-");
    }
    let mut parts = Vec::new();
    for bit in 0..=MAX_WATCHED_QUEUES {
        if (mask & (1u32 << bit)) != 0 {
            if bit == CPU_RING_SLOT {
                parts.push("CPU".to_string());
            } else if let Some(n) = names.get(bit) {
                parts.push(format!("q[{bit}]:{n}"));
            } else {
                parts.push(format!("q[{bit}]"));
            }
        }
    }
    parts.join(",")
}

/// Dumps per-queue uncompleted sync ring entries, referenced fences' `GetCompletedValue()`, and
/// active submission/wait thread states using `safety::log_fatal_for_diag` (non-blocking).
///
/// Pass `allow_com = true` from `gta6-gpu-watchdog` (`0xDEAD6900`) and `trip_device_removed`
/// (`0xDEADD312`), and `allow_com = false` from `gta6-hard-watchdog` (`0xDEAD6901/6902`) so the
/// hard watchdog never makes a D3D12 COM call.
pub fn dump_on_watchdog(
    reason: &str,
    queue_snapshots: &[(usize, String, u64, u64, u64, usize)], // (slot_id, name, done, last_done, submitted, wd_fence_ptr)
    allow_com: bool,
) {
    if !enabled() {
        return;
    }
    let now_qpc = qpc_now();
    let t0 = qpc_t0();
    let freq_ms = qpc_freq_hz() / 1000.0;
    let q_names: Vec<String> = {
        let max_slot = queue_snapshots.iter().map(|q| q.0).max().unwrap_or(0);
        let mut v = vec![String::new(); max_slot + 1];
        for (idx, name, _, _, _, _) in queue_snapshots {
            v[*idx] = name.clone();
        }
        v
    };

    safety::log_fatal_for_diag(&format!(
        "=== WATCHDOG_SYNC_RING DUMP ({reason}, allow_com={allow_com}, t={:.3}s) ===",
        now_qpc.saturating_sub(t0) as f64 / (freq_ms * 1000.0),
    ));

    let mut fence_map: BTreeMap<usize, FenceSummary> = BTreeMap::new();
    // Always include every queue's watchdog fence + upload_epoch fence in summary.
    for &(_, _, done, last_done, sub, wf) in queue_snapshots {
        if wf != 0 {
            let eff_done = if done == u64::MAX { last_done } else { done };
            let ent = fence_map.entry(wf).or_default();
            ent.completed = Some(done);
            ent.max_sig = ent.max_sig.max(sub);
            if eff_done < sub {
                ent.in_uncompleted = true;
            }
        }
    }
    let uep = UPLOAD_EPOCH_FENCE_RAW.load(Ordering::Acquire);
    if uep != 0 {
        fence_map.entry(uep).or_default().in_uncompleted = true;
    }

    // 1. Per-queue rings
    for &(slot_id, ref name, done, last_done, sub, wd_fence_ptr) in queue_snapshots {
        let entries = read_ring_snapshot(slot_id);
        let total_seq = RINGS[slot_id].next_seq.load(Ordering::Acquire);
        let eff_done = if done == u64::MAX { last_done } else { done };
        let done_disp = if done == u64::MAX {
            format!("MAX(last={last_done})")
        } else {
            done.to_string()
        };
        if entries.is_empty() {
            safety::log_fatal_for_diag(&format!(
                "  RING q[{slot_id}] {name} (done={done_disp}/{sub}, total_ops={total_seq}): <empty>"
            ));
            continue;
        }
        // Find the last completed WD_SIGNAL (`fence_ptr == wd_fence_ptr && value <= eff_done`) so we
        // highlight everything submitted AFTER it as uncompleted (works even after DeviceRemoved!).
        let mut last_done_pos: Option<usize> = None;
        for (i, e) in entries.iter().enumerate() {
            if e.op == OP_SIGNAL && e.tag == TAG_WD_SIGNAL && e.fence_ptr == wd_fence_ptr && e.value <= eff_done {
                last_done_pos = Some(i);
            }
        }
        let uncomp_start = match last_done_pos {
            Some(p) => (p + 1).min(entries.len()),
            None => 0,
        };
        let is_stalled = eff_done < sub;
        // When stalled, ALWAYS show the transition across `eff_done -> eff_done + 1` (head window of
        // 64 entries from `uncomp_start - 4`), plus the tail 16 entries if more follow!
        let (head_lo, head_hi, tail_lo) = if is_stalled {
            let lo = uncomp_start.saturating_sub(4);
            let hi = (lo + 64).min(entries.len());
            let tlo = entries.len().saturating_sub(16);
            (lo, hi, tlo.max(hi))
        } else {
            let lo = entries.len().saturating_sub(4);
            (lo, entries.len(), entries.len())
        };
        safety::log_fatal_for_diag(&format!(
            "  RING q[{slot_id}] {name} (done={done_disp}/{sub}, stalled={is_stalled}, total_ops={total_seq}, ring={}, uncompleted_from={uncomp_start}, head={head_lo}..{head_hi}, tail={tail_lo}..{}):",
            entries.len(),
            entries.len()
        ));
        let mut omitted_logged = false;
        for (i, e) in entries.iter().enumerate() {
            let in_uncomp = is_stalled && i >= uncomp_start;
            if e.fence_ptr != 0 && matches!(e.op, OP_WAIT | OP_SIGNAL | OP_CPU_SIGNAL) {
                let fs = fence_map.entry(e.fence_ptr).or_default();
                if e.op == OP_WAIT {
                    if e.value >= fs.max_wait {
                        fs.max_wait = e.value;
                    }
                    fs.wait_q_mask |= 1u32 << slot_id;
                } else {
                    if e.value >= fs.max_sig {
                        fs.max_sig = e.value;
                    }
                    fs.sig_q_mask |= 1u32 << slot_id;
                }
                if in_uncomp {
                    fs.in_uncompleted = true;
                }
            }
            let in_head = i >= head_lo && i < head_hi;
            let in_tail = i >= tail_lo;
            if !in_head && !in_tail {
                if i >= head_hi && !omitted_logged && tail_lo > head_hi {
                    omitted_logged = true;
                    safety::log_fatal_for_diag(&format!(
                        "     ... ({} in-flight entries omitted between {head_hi} and {tail_lo}) ...",
                        tail_lo - head_hi
                    ));
                }
                continue;
            }
            let t_ms = e.qpc.saturating_sub(t0) as f64 / freq_ms;
            let age_ms = now_qpc.saturating_sub(e.qpc) as f64 / freq_ms;
            let mark = if in_uncomp { ">>" } else { "  " };
            if e.op == OP_EXEC && e.tag == TAG_EXEC_BATCH {
                safety::log_fatal_for_diag(&format!(
                    "  {mark} [+{t_ms:9.2}ms | -{age_ms:7.1}ms] #{:<7} {:7} {:17} cls={} last_sh={:016x} tid={}",
                    e.seq,
                    op_str(e.op),
                    tag_str(e.tag),
                    e.extra,
                    e.value,
                    e.tid
                ));
            } else {
                let fname = lookup_fence_name(e.fence_ptr);
                safety::log_fatal_for_diag(&format!(
                    "  {mark} [+{t_ms:9.2}ms | -{age_ms:7.1}ms] #{:<7} {:7} {:17} fence={:#x}({}) val={} extra={} tid={}",
                    e.seq,
                    op_str(e.op),
                    tag_str(e.tag),
                    e.fence_ptr,
                    fname,
                    e.value,
                    e.extra,
                    e.tid
                ));
            }
        }
    }

    // 2. CPU Signal ring (upload_epoch_publish)
    let cpu_entries = read_ring_snapshot(CPU_RING_SLOT);
    let cpu_total = RINGS[CPU_RING_SLOT].next_seq.load(Ordering::Acquire);
    if !cpu_entries.is_empty() {
        let show_from = cpu_entries.len().saturating_sub(8);
        safety::log_fatal_for_diag(&format!(
            "  RING CPU_SIGNALS (total_ops={cpu_total}, last {}):",
            cpu_entries.len() - show_from
        ));
        for e in &cpu_entries[show_from..] {
            if e.fence_ptr != 0 {
                let fs = fence_map.entry(e.fence_ptr).or_default();
                if e.value >= fs.max_sig {
                    fs.max_sig = e.value;
                }
                fs.sig_q_mask |= 1u32 << CPU_RING_SLOT;
            }
            let t_ms = e.qpc.saturating_sub(t0) as f64 / freq_ms;
            let age_ms = now_qpc.saturating_sub(e.qpc) as f64 / freq_ms;
            let fname = lookup_fence_name(e.fence_ptr);
            safety::log_fatal_for_diag(&format!(
                "     [+{t_ms:9.2}ms | -{age_ms:7.1}ms] #{:<7} {:7} {:17} fence={:#x}({}) val={} tid={}",
                e.seq,
                op_str(e.op),
                tag_str(e.tag),
                e.fence_ptr,
                fname,
                e.value,
                e.tid
            ));
        }
    }

    // 3. Thread states (record any referenced fences before summary!)
    let sub_tid = SUBMISSION_TID.load(Ordering::Relaxed);
    safety::log_fatal_for_diag(&format!(
        "  WATCHDOG_THREAD_STATES (submission_tid={sub_tid}):"
    ));
    let mut any_thr = false;
    for s in &THREAD_STATES {
        let tid = s.tid.load(Ordering::Acquire);
        if tid == 0 {
            continue;
        }
        let st = s.state.load(Ordering::Acquire);
        let last_st = s.last_state.load(Ordering::Relaxed);
        if st == THR_IDLE && tid != sub_tid {
            continue;
        }
        any_thr = true;
        let fptr = s.fence_ptr.load(Ordering::Relaxed);
        let want = s.want_val.load(Ordering::Relaxed);
        let eqpc = s.enter_qpc.load(Ordering::Relaxed);
        let extra = s.extra.load(Ordering::Relaxed);
        let age_ms = if eqpc > 0 {
            now_qpc.saturating_sub(eqpc) as f64 / freq_ms
        } else {
            0.0
        };
        if st != THR_IDLE && fptr != 0 {
            let fs = fence_map.entry(fptr).or_default();
            fs.in_uncompleted = true;
        }
        let role = if tid == sub_tid { " [SUBMISSION_THREAD]" } else { "" };
        safety::log_fatal_for_diag(&format!(
            "    tid={tid}{role} state={} (last={}) age={age_ms:.1}ms fence={:#x}({}) want={want} extra={extra}",
            thr_state_str(st),
            thr_state_str(last_st),
            fptr,
            lookup_fence_name(fptr)
        ));
    }
    if !any_thr {
        safety::log_fatal_for_diag("    <all tracked threads IDLE>");
    }

    // 4. Referenced fence summary (live GetCompletedValue when allow_com == true)
    safety::log_fatal_for_diag("  WATCHDOG_FENCE_SUMMARY:");
    for (&fptr, fs) in &mut fence_map {
        if !fs.in_uncompleted && fs.max_wait == 0 {
            continue;
        }
        if allow_com && fs.completed.is_none() {
            fs.completed = query_fence_completed(fptr);
        }
        let comp_str = match fs.completed {
            Some(u64::MAX) => String::from("0xffffffffffffffff(REMOVED)"),
            Some(v) => v.to_string(),
            None => String::from("N/A(no-com)"),
        };
        let status = match fs.completed {
            Some(u64::MAX) => "DEVICE_REMOVED",
            Some(c) if fs.max_wait > c && fs.max_wait > fs.max_sig => "UNSIGNALED_WAIT_OR_CPU_STUCK",
            Some(c) if fs.max_wait > c && fs.max_wait <= fs.max_sig => "SIGNALED_BUT_GPU_STUCK",
            Some(c) if fs.max_sig > c => "SIGNALED_INFLIGHT",
            Some(_) => "COMPLETED",
            None if fs.max_wait > fs.max_sig => "UNSIGNALED_WAIT(no-com)",
            None => "UNKNOWN(no-com)",
        };
        safety::log_fatal_for_diag(&format!(
            "    fence={:#x} ({}) completed={comp_str} | max_wait={} (by {}) | max_sig={} (by {}) | status={status}",
            fptr,
            lookup_fence_name(fptr),
            fs.max_wait,
            format_q_mask(fs.wait_q_mask, &q_names),
            fs.max_sig,
            format_q_mask(fs.sig_q_mask, &q_names),
        ));
    }
    safety::log_fatal_for_diag("=== END WATCHDOG_SYNC_RING DUMP ===");
}
