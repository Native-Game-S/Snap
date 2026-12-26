//! Native PC multi-threaded async file & zlib streaming scheduler (`XCRDAPI.dll` dropped completely).
//!
//! Reads our pre-cooked PC-linear `.ttpf` and `.rpf` files directly from Windows disk
//! using multi-threaded I/O + `zlib-rs` inflation with direct opaque Rust handles
//! (ZERO `IDStorage*X` COM objects or fake COM vtables, ZERO runtime BCPack decoding).

use parking_lot::{Condvar, Mutex};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::fs::File;
use std::os::windows::fs::FileExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::pc_log;
use crate::pc_v2_layout::{
    self, ETPF_LEGACY_V1_MARKER, ETPF_PC_NATIVE_V2_MARKER, ParsedV2Pack, V2RejectReason,
};

unsafe extern "system" {
    fn GetFinalPathNameByHandleW(
        hfile: *mut c_void,
        lpszfilepath: *mut u16,
        cchfilepath: u32,
        dwflags: u32,
    ) -> u32;
}

/// Resolves the canonical Win32 filesystem path of an already-open `File` handle
/// via `GetFinalPathNameByHandleW` (strips `\\?\` extended-length prefix for logging).
pub fn canonical_path_for_file(file: &File, fallback: &Path) -> String {
    let mut buf = vec![0u16; 1024];
    let n = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
    };
    if n == 0 {
        return fallback.to_string_lossy().into_owned();
    }
    let len = if (n as usize) >= buf.len() {
        buf.resize((n as usize) + 1, 0);
        let n2 = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
        };
        if n2 == 0 || (n2 as usize) >= buf.len() {
            return fallback.to_string_lossy().into_owned();
        }
        n2 as usize
    } else {
        n as usize
    };
    let s = String::from_utf16_lossy(&buf[..len]);
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
}

pub type HRESULT = i32;
const S_OK: HRESULT = 0;
const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
const ERROR_HANDLE_EOF_HR: HRESULT = 0x8007_0026_u32 as i32;
const ERROR_INVALID_DATA_HR: HRESULT = 0x8007_000D_u32 as i32;

fn from_io_err(e: &std::io::Error) -> HRESULT {
    e.raw_os_error()
        .map_or(E_INVALIDARG, |c| (0x8007_0000 | (c as u32 & 0xFFFF)) as i32)
}

// =============================================================================
// Direct native PC file, status, and queue handles (ZERO COM vtables, ZERO path translation)
// =============================================================================

/// Explicit `.ttpf` archive validation policy on open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtpfOpenMode {
    /// Default runtime mode: legacy `0x50` `.ttpf` packs continue untouched through the original
    /// reader; any `.ttpf` presenting PC Native v2 (`ETPF[7] == 0x52` or `G6T2`) MUST pass full
    /// fail-closed `open_and_validate_pc_v2_ttpf_handle` validation with ZERO silent fallback.
    LegacyDefaultWithV2Guard,
    /// Strict PC Native v2 mode: ONLY valid `ETPF[7] == 0x52` + `G6T2 v2` `.ttpf` packs are
    /// accepted. Legacy `0x50`, raw Xbox `0x00`, unknown versions, truncated/trailing/OOB/gapped/
    /// overlapping archives, bad `pc_lut32`, or illegal RDS5 codecs are ALL rejected fail-closed.
    StrictPcV2Only,
}

#[derive(Debug, Clone)]
pub enum DsTtpfFormat {
    NotTtpf,
    LegacyV1_0x50,
    PcNativeV2 {
        pack: Arc<ParsedV2Pack>,
        canonical_path: String,
    },
}

pub struct DsFile {
    file: File,
    #[allow(dead_code)]
    path: String,
    #[allow(dead_code)]
    canonical_path: String,
    ttpf: DsTtpfFormat,
}

impl DsFile {
    #[allow(dead_code)]
    pub fn ttpf_format(&self) -> &DsTtpfFormat {
        &self.ttpf
    }

    #[allow(dead_code)]
    pub fn canonical_path(&self) -> &str {
        &self.canonical_path
    }
}

fn is_ttpf_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("ttpf"))
}

fn default_ttpf_open_mode() -> TtpfOpenMode {
    static STRICT_V2: OnceLock<bool> = OnceLock::new();
    let strict = *STRICT_V2.get_or_init(|| {
        std::env::var("GTA6_TTPF_V2_STRICT")
            .ok()
            .is_some_and(|v| v.trim() == "1")
    });
    if strict {
        TtpfOpenMode::StrictPcV2Only
    } else {
        TtpfOpenMode::LegacyDefaultWithV2Guard
    }
}

/// Opens a file with explicit `.ttpf` validation policy on the single opened OS handle
/// (zero TOCTOU between validation and I/O).
pub fn open_ds_file_with_mode(
    pc_path: &Path,
    mode: TtpfOpenMode,
) -> Result<DsFile, (HRESULT, Option<V2RejectReason>)> {
    let mut file = File::open(pc_path).map_err(|e| (from_io_err(&e), None))?;
    let canonical_path = canonical_path_for_file(&file, pc_path);
    let ttpf = if !is_ttpf_path(pc_path) {
        DsTtpfFormat::NotTtpf
    } else {
        match mode {
            TtpfOpenMode::StrictPcV2Only => {
                let pack = pc_v2_layout::open_and_validate_pc_v2_ttpf_handle(&mut file)
                    .map_err(|r| (ERROR_INVALID_DATA_HR, Some(r)))?;
                DsTtpfFormat::PcNativeV2 {
                    pack: Arc::new(pack),
                    canonical_path: canonical_path.clone(),
                }
            }
            TtpfOpenMode::LegacyDefaultWithV2Guard => {
                match pc_v2_layout::probe_ttpf_marker_from_handle(&mut file) {
                    Ok(Some(ETPF_PC_NATIVE_V2_MARKER)) => {
                        let pack = pc_v2_layout::open_and_validate_pc_v2_ttpf_handle(&mut file)
                            .map_err(|r| (ERROR_INVALID_DATA_HR, Some(r)))?;
                        DsTtpfFormat::PcNativeV2 {
                            pack: Arc::new(pack),
                            canonical_path: canonical_path.clone(),
                        }
                    }
                    Ok(Some(ETPF_LEGACY_V1_MARKER)) => DsTtpfFormat::LegacyV1_0x50,
                    Ok(_) | Err(_) => DsTtpfFormat::LegacyV1_0x50,
                }
            }
        }
    };
    Ok(DsFile {
        file,
        path: pc_path.to_string_lossy().into_owned(),
        canonical_path,
        ttpf,
    })
}

/// Strictly opens and validates a PC Native v2 `.ttpf` file (fail-closed on legacy `0x50`,
/// raw Xbox `0x00`, unknown versions, or any structural/layout violation).
#[allow(dead_code)]
pub fn open_pc_v2_ttpf_strict(pc_path: &Path) -> Result<DsFile, (HRESULT, V2RejectReason)> {
    open_ds_file_with_mode(pc_path, TtpfOpenMode::StrictPcV2Only)
        .map_err(|(hr, r)| (hr, r.unwrap_or(V2RejectReason::BadChunkBounds)))
}

/// Strictly validates every RDS5 chunk payload (zlib/raw) of an already-opened PC v2 `DsFile`.
#[allow(dead_code)]
pub fn validate_v2_all_chunks(ds_file: &DsFile) -> Result<(), V2RejectReason> {
    let DsTtpfFormat::PcNativeV2 { ref pack, .. } = ds_file.ttpf else {
        return Err(V2RejectReason::LegacyV1Marker0x50);
    };
    let mut cloned = ds_file
        .file
        .try_clone()
        .map_err(|_| V2RejectReason::ShortRead)?;
    pc_v2_layout::validate_v2_rds5_all_chunks_handle(&mut cloned, pack)
}

/// Reads an uncompressed `[u_start .. u_start + u_len)` range directly from an already-validated
/// PC Native v2 `DsFile` handle (ZERO silent fallback to legacy `0x50`).
#[allow(dead_code)]
pub fn read_v2_uncomp_range(
    ds_file: &DsFile,
    u_start: u64,
    u_len: usize,
) -> Result<pc_v2_layout::DiskReadTrace, V2RejectReason> {
    let DsTtpfFormat::PcNativeV2 { ref pack, .. } = ds_file.ttpf else {
        return Err(V2RejectReason::LegacyV1Marker0x50);
    };
    let mut cloned = ds_file
        .file
        .try_clone()
        .map_err(|_| V2RejectReason::ShortRead)?;
    pc_v2_layout::read_v2_range_from_handle(&mut cloned, &pack.chunks, u_start, u_len)
}

/// Validates a DirectStorage read request against a parsed PC Native v2 `.ttpf` RDS5 chunk table.
pub fn validate_ds_request_on_v2(
    pack: &ParsedV2Pack,
    offset: u64,
    src_len: usize,
    dst_len: usize,
    options: u64,
) -> Result<(), HRESULT> {
    if (options & OPT_BCPACK_MASK) != 0 {
        return Err(ERROR_INVALID_DATA_HR);
    }
    let end = offset
        .checked_add(src_len as u64)
        .ok_or(ERROR_HANDLE_EOF_HR)?;
    if end > pack.file_len {
        return Err(ERROR_HANDLE_EOF_HR);
    }
    if (options & OPT_ZLIB) != 0 {
        let idx = pack.chunks.partition_point(|c| c.file_off < offset);
        let Some(ch) = pack.chunks.get(idx) else {
            return Err(ERROR_INVALID_DATA_HR);
        };
        if ch.file_off != offset
            || ch.codec4 != 8
            || src_len < ch.comp_exact
            || src_len > ch.comp_span
            || dst_len != ch.uncomp_len
        {
            return Err(ERROR_INVALID_DATA_HR);
        }
        return Ok(());
    }
    // Uncompressed read on PC v2 `.ttpf`: allow RDS5 header/index/chunk-0 reads or an in-bounds raw chunk.
    let copy_len = dst_len.min(src_len);
    let c0_end = pack
        .chunks
        .first()
        .map_or(0, |c| c.file_off + c.comp_span as u64);
    if offset.saturating_add(copy_len as u64) <= c0_end {
        return Ok(());
    }
    let idx = pack.chunks.partition_point(|c| c.file_off <= offset);
    let Some(ch) = idx.checked_sub(1).and_then(|i| pack.chunks.get(i)) else {
        return Err(ERROR_INVALID_DATA_HR);
    };
    let ch_end = ch.file_off + ch.comp_span as u64;
    if ch.codec4 != 0
        || offset.saturating_add(copy_len as u64) > ch_end
        || copy_len > ch.uncomp_len
    {
        return Err(ERROR_INVALID_DATA_HR);
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ds_open_file(
    path: *const u16,
    out: *mut *mut DsFile,
) -> HRESULT {
    if path.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let len = unsafe { (0..).take_while(|&i| *path.add(i) != 0).count() };
    let raw = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(path, len) });
    let pc_path = Path::new(raw.trim());
    let mode = default_ttpf_open_mode();
    match open_ds_file_with_mode(pc_path, mode) {
        Ok(ds_file) => {
            DS_OPEN_FILES.fetch_add(1, Ordering::Relaxed);
            match &ds_file.ttpf {
                DsTtpfFormat::PcNativeV2 { pack, canonical_path } => {
                    pc_log!(
                        "pc_ds::open_file({}) [PC_V2_0x52 canonical='{}' tex={} chunks={} uncomp={} lut29={}]",
                        pc_path.display(),
                        canonical_path,
                        pack.etpf_descs.len(),
                        pack.chunks.len(),
                        pack.uncomp_total,
                        pack.pc_lut32[29]
                    );
                }
                DsTtpfFormat::LegacyV1_0x50 => {
                    pc_log!(
                        "pc_ds::open_file({}) [LEGACY_0x50 canonical='{}']",
                        pc_path.display(),
                        ds_file.canonical_path
                    );
                }
                DsTtpfFormat::NotTtpf => {
                    pc_log!("pc_ds::open_file({})", pc_path.display());
                }
            }
            let handle = Box::into_raw(Box::new(ds_file));
            unsafe { *out = handle };
            S_OK
        }
        Err((hr, reason)) => {
            if let Some(r) = reason {
                pc_log!(
                    "ERROR: pc_ds::open_file({}) REJECTED PC v2 .ttpf (fail-closed, zero fallback): {r}",
                    pc_path.display()
                );
            } else {
                pc_log!("WARN: pc_ds::open_file({}) failed: hr={hr:#x}", pc_path.display());
            }
            unsafe { *out = std::ptr::null_mut() };
            hr
        }
    }
}

pub struct StatusArray {
    entries: Box<[AtomicI32]>,
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_ds_create_status(capacity: u32) -> *const StatusArray {
    let cap = capacity.max(1);
    let entries = (0..cap).map(|_| AtomicI32::new(S_OK)).collect();
    Arc::into_raw(Arc::new(StatusArray { entries }))
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ds_destroy_status(arr: *const StatusArray) {
    if !arr.is_null() {
        drop(unsafe { Arc::from_raw(arr) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ds_is_complete(arr: *const StatusArray) -> bool {
    if arr.is_null() {
        return true;
    }
    let entries = &unsafe { &*arr }.entries;
    entries
        .first()
        .map_or(true, |e| e.load(Ordering::Acquire) != E_PENDING)
}

#[repr(C)]
pub struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ds_create_queue(
    desc: *const QueueDesc,
    out: *mut *mut DsQueue,
) -> HRESULT {
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    };
    let Some(sched) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let name = if desc.name.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(desc.name) }
            .to_string_lossy()
            .into_owned()
    };
    let mut g = sched.lanes.lock();
    let id = g.next_id;
    g.next_id += 1;
    let class = match desc.priority {
        p if p < 0 => 0,
        0 => 1,
        _ => 2,
    };
    g.lanes.insert(
        id,
        Lane {
            class,
            capacity: (desc.capacity as usize).max(16),
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            running: BTreeSet::new(),
            failures: BTreeMap::new(),
            closed: false,
        },
    );
    drop(g);
    DS_LIVE_QUEUES.fetch_add(1, Ordering::Relaxed);
    pc_log!(
        "pc_ds::create_queue(id={id}, cap={}, prio={}, name={name})",
        desc.capacity,
        desc.priority
    );
    unsafe { *out = Box::into_raw(Box::new(DsQueue { id })) };
    S_OK
}

// =============================================================================
// Queue & Worker Pool (Pure Windows I/O + zlib-rs, ZERO BCPack!)
// =============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DsRequest {
    options: u64,
    destination: *mut c_void,
    page_offset: u64,
    destination_size: u32,
    source: *const c_void,
    offset: u64,
    source_size: u32,
    intermediate_size: u32,
    tag: u64,
    name: *const c_char,
}

const OPT_ZLIB: u64 = 1;
const OPT_BCPACK_MASK: u64 = 0xF << 1;
const OPT_PAGE_DEST: u64 = 1 << 21;
const OPT_MEM_SRC: u64 = 1 << 22;

struct StatusEntry {
    array: Arc<StatusArray>,
    index: u32,
}
unsafe impl Send for StatusEntry {}

enum Command {
    Read(DsRequest),
    Status(StatusEntry),
}
unsafe impl Send for Command {}

struct SubmittedRead {
    req: DsRequest,
    page_vas: Option<Box<[u64]>>,
}
unsafe impl Send for SubmittedRead {}

struct Lane {
    class: usize,
    capacity: usize,
    unsubmitted: Vec<Command>,
    reads: VecDeque<(u64, SubmittedRead)>,
    statuses: VecDeque<(u64, StatusEntry)>,
    running: BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
}
unsafe impl Send for Lane {}

impl Lane {
    fn entries(&self) -> usize {
        self.unsubmitted.len() + self.reads.len() + self.statuses.len() + self.running.len()
    }

    fn flush(&mut self) {
        loop {
            let Some(&(seq, _)) = self.statuses.front() else {
                return;
            };
            let pending_before = self.reads.front().is_some_and(|&(s, _)| s < seq)
                || self.running.first().is_some_and(|&s| s < seq);
            if pending_before {
                return;
            }
            let Some((_, st)) = self.statuses.pop_front() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first_err = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            let superseded = self.statuses.iter().any(|(_, later_st)| {
                Arc::ptr_eq(&later_st.array, &st.array) && later_st.index == st.index
            }) || self.unsubmitted.iter().any(|cmd| match cmd {
                Command::Status(later_st) => {
                    Arc::ptr_eq(&later_st.array, &st.array) && later_st.index == st.index
                }
                _ => false,
            });
            if superseded {
                if let Some(err) = first_err {
                    self.failures.entry(seq).or_insert(err);
                }
            } else {
                let entry = &st.array.entries[st.index as usize];
                entry.store(first_err.unwrap_or(S_OK), Ordering::Release);
            }
        }
    }
}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    next_seq: u64,
    active_workers: usize,
    sync_waiters: usize,
}

struct Scheduler {
    lanes: Mutex<Lanes>,
    work: Condvar,
    finished: Condvar,
}

static SCHED_GLOBAL: OnceLock<Scheduler> = OnceLock::new();
static DS_ACTIVE_3D: AtomicBool = AtomicBool::new(false);

/// Optional default-OFF diagnostic override (`GTA6_DIAG_DS_3D_WORKERS=1..4`) for A/B testing
/// active-3D background decompression concurrency without recompiling.
#[inline]
fn diag_ds_3d_workers_override() -> Option<usize> {
    static OVR: OnceLock<Option<usize>> = OnceLock::new();
    *OVR.get_or_init(|| {
        std::env::var("GTA6_DIAG_DS_3D_WORKERS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&v| (1..=4).contains(&v))
    })
}

/// Pure concurrency policy for background `pc-dstorage` workers:
/// - During boot, loading screens, black-screen transitions, and warps (`!active_3d`): runs all
///   `total_workers` (up to 4) at full throughput so loading times never regress.
/// - During live 3D gameplay (`active_3d`): bounds concurrent background `zlib` inflation to `2`
///   on <= 12-thread CPUs (e.g. 6C/12T Ryzen 5 5600XT, leaving 10 threads for RAGE/audio while
///   still sustaining ~700-1000 MB/s AVX2 inflate) and `3` on > 12-thread CPUs (e.g. 8C/16T+).
#[inline]
pub(crate) fn max_active_ds_workers_eval(
    total_workers: usize,
    logical_cpus: usize,
    active_3d: bool,
    diag_override: Option<usize>,
) -> usize {
    let total = total_workers.max(1);
    if !active_3d {
        return total;
    }
    if let Some(ovr) = diag_override {
        return ovr.clamp(1, total);
    }
    let cap = if logical_cpus <= 12 { 2 } else { 3 };
    cap.min(total).max(1)
}

#[inline]
fn current_active_worker_cap(total_workers: usize, logical_cpus: usize, sync_waiters: usize) -> usize {
    if sync_waiters > 0 {
        return total_workers.max(1);
    }
    max_active_ds_workers_eval(
        total_workers,
        logical_cpus,
        DS_ACTIVE_3D.load(Ordering::Acquire),
        diag_ds_3d_workers_override(),
    )
}

/// Notified by `doomsday_native.dll` on active-3D state edges (`true` when `draws_per_frame >= 100`
/// post-anchor, `false` on loading/transition screens). Transitions `true -> false` immediately
/// wake all parked workers so loading & warp bursts use 100% of the worker pool.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_set_streaming_3d_active(active: u32) {
    let now = active != 0;
    let prev = DS_ACTIVE_3D.swap(now, Ordering::AcqRel);
    if prev && !now
        && let Some(sched) = SCHED_GLOBAL.get()
    {
        let _g = sched.lanes.lock();
        sched.work.notify_all();
    }
}

static BCPACK_ERROR_COUNT: AtomicU64 = AtomicU64::new(0);
static TOTAL_READ_BYTES: AtomicU64 = AtomicU64::new(0);
pub static DS_COMPLETED_REQS: AtomicU64 = AtomicU64::new(0);
pub static DS_DISK_INFLIGHT_REQS: AtomicU64 = AtomicU64::new(0);
pub static DS_DISK_COMPLETED_REQS: AtomicU64 = AtomicU64::new(0);
pub static DS_DISK_READ_BYTES: AtomicU64 = AtomicU64::new(0);
pub static DS_OPEN_FILES: AtomicU64 = AtomicU64::new(0);
pub static DS_LIVE_QUEUES: AtomicU64 = AtomicU64::new(0);
pub static DS_INFLIGHT_REQS: AtomicU64 = AtomicU64::new(0);

struct DsDiskGuard;
impl DsDiskGuard {
    #[inline]
    fn enter() -> Self {
        DS_DISK_INFLIGHT_REQS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for DsDiskGuard {
    #[inline]
    fn drop(&mut self) {
        let _ = DS_DISK_INFLIGHT_REQS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
            Some(c.saturating_sub(1))
        });
    }
}

/// Returns actual disk-file DirectStorage streaming counters `(disk_inflight, disk_completed_reqs, disk_read_bytes)`,
/// excluding `OPT_MEM_SRC` in-memory video/audio buffer copies.
#[inline]
pub fn streaming_counters() -> (u64, u64, u64) {
    (
        DS_DISK_INFLIGHT_REQS.load(Ordering::Relaxed),
        DS_DISK_COMPLETED_REQS.load(Ordering::Relaxed),
        DS_DISK_READ_BYTES.load(Ordering::Relaxed),
    )
}
pub static DS_INFLIGHT_BUF_BYTES: AtomicU64 = AtomicU64::new(0);
pub static DS_PEAK_INFLIGHT_BUF_BYTES: AtomicU64 = AtomicU64::new(0);

struct DsScratchGuard(u64);
impl DsScratchGuard {
    #[inline]
    fn add(bytes: usize) -> Self {
        let b = bytes as u64;
        if b > 0 {
            let cur = DS_INFLIGHT_BUF_BYTES.fetch_add(b, Ordering::Relaxed) + b;
            DS_PEAK_INFLIGHT_BUF_BYTES.fetch_max(cur, Ordering::Relaxed);
        }
        Self(b)
    }
}
impl Drop for DsScratchGuard {
    #[inline]
    fn drop(&mut self) {
        if self.0 > 0 {
            let _ = DS_INFLIGHT_BUF_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(self.0))
            });
        }
    }
}

struct DsReqGuard;
impl DsReqGuard {
    #[inline]
    fn enter() -> Self {
        DS_INFLIGHT_REQS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}
impl Drop for DsReqGuard {
    #[inline]
    fn drop(&mut self) {
        let _ = DS_INFLIGHT_REQS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
            Some(c.saturating_sub(1))
        });
    }
}

fn scheduler() -> Option<&'static Scheduler> {
    let sched = SCHED_GLOBAL.get_or_init(|| Scheduler {
        lanes: Mutex::new(Lanes {
            lanes: HashMap::new(),
            next_id: 1,
            next_seq: 1,
            active_workers: 0,
            sync_waiters: 0,
        }),
        work: Condvar::new(),
        finished: Condvar::new(),
    });
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let logical_cpus = std::thread::available_parallelism().map_or(8, |n| n.get());
        let workers = logical_cpus.clamp(2, 4);
        let active_3d_cap = max_active_ds_workers_eval(
            workers,
            logical_cpus,
            true,
            diag_ds_3d_workers_override(),
        );
        for i in 0..workers {
            let _ = std::thread::Builder::new()
                .name(format!("pc-dstorage-{i}"))
                .spawn(move || worker_loop(sched, workers, logical_cpus));
        }
        pc_log!(
            "DStorage PC worker pool started ({workers} threads, 3D active cap={active_3d_cap}/{workers}, logical_cpus={logical_cpus}, BELOW_NORMAL, bg-core-isolated, ZERO BCPack)"
        );
    });
    Some(sched)
}

/// Reusable per-thread scratch buffers eliminating per-request `vec![0u8; n]` heap alloc/zero/free
/// contention during multi-thousand-request city streaming bursts. Oversized buffers (> 4 MiB) are
/// trimmed back to `DS_SCRATCH_KEEP_CAP` immediately after the request completes.
const DS_SCRATCH_KEEP_CAP: usize = 4 * 1024 * 1024;

struct WorkerScratch {
    comp_buf: Vec<u8>,
    page_buf: Vec<u8>,
}

impl WorkerScratch {
    const fn new() -> Self {
        Self {
            comp_buf: Vec::new(),
            page_buf: Vec::new(),
        }
    }

    #[inline]
    fn acquire_slice(buf: &mut Vec<u8>, len: usize) -> &mut [u8] {
        if buf.len() < len {
            buf.resize(len, 0);
        }
        &mut buf[..len]
    }

    #[inline]
    fn trim_buf(buf: &mut Vec<u8>) {
        if buf.capacity() > DS_SCRATCH_KEEP_CAP {
            buf.truncate(DS_SCRATCH_KEEP_CAP);
            buf.shrink_to_fit();
        }
    }

    #[inline]
    fn trim_oversized(&mut self) {
        Self::trim_buf(&mut self.comp_buf);
        Self::trim_buf(&mut self.page_buf);
    }
}

std::thread_local! {
    static IS_DS_BG_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WORKER_SCRATCH: RefCell<WorkerScratch> = const { RefCell::new(WorkerScratch::new()) };
}

fn worker_loop(sched: &'static Scheduler, total_workers: usize, logical_cpus: usize) {
    IS_DS_BG_WORKER.with(|c| c.set(true));
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let _ = crate::pc_audio::apply_bg_worker_affinity();
    let mut g = sched.lanes.lock();
    loop {
        let cap = current_active_worker_cap(total_workers, logical_cpus, g.sync_waiters);
        if g.active_workers >= cap {
            sched.work.wait(&mut g);
            continue;
        }
        // Pick highest priority class (2 > 1 > 0) with ready reads
        let chosen_id = g
            .lanes
            .iter()
            .filter(|(_, l)| !l.reads.is_empty())
            .max_by_key(|(_, l)| l.class)
            .map(|(&id, _)| id);

        let Some(id) = chosen_id else {
            sched.work.wait(&mut g);
            continue;
        };
        let Some(lane) = g.lanes.get_mut(&id) else {
            continue;
        };
        let Some((seq, sub_req)) = lane.reads.pop_front() else {
            continue;
        };
        lane.running.insert(seq);
        g.active_workers += 1;
        drop(g);

        let res = execute_request(&sub_req);
        if let Err(hr) = res {
            static DS_ERR_LOG: AtomicU64 = AtomicU64::new(0);
            if DS_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 12 {
                let req = &sub_req.req;
                pc_log!(
                    "WARN: DStorage request FAILED hr={:#x} opts={:#x} dst={:?} dst_sz={} src_sz={} off={:#x}",
                    hr as u32, req.options, req.destination, req.destination_size, req.source_size, req.offset
                );
            }
        }

        g = sched.lanes.lock();
        g.active_workers = g.active_workers.saturating_sub(1);
        if let Some(lane) = g.lanes.get_mut(&id) {
            lane.running.remove(&seq);
            if let Err(hr) = res {
                lane.failures.insert(seq, hr);
            }
            lane.flush();
        }
        let next_cap = current_active_worker_cap(total_workers, logical_cpus, g.sync_waiters);
        if g.active_workers + 1 < next_cap && g.lanes.values().any(|l| !l.reads.is_empty()) {
            sched.work.notify_one();
        }
        sched.finished.notify_all();
    }
}

fn read_exact_at(file: &File, mut offset: u64, mut dst: &mut [u8]) -> Result<(), HRESULT> {
    let _disk_g = DsDiskGuard::enter();
    let total_b = dst.len() as u64;
    let t_rd = crate::pc_platform::stutter_log_enabled().then(std::time::Instant::now);
    while !dst.is_empty() {
        match file.seek_read(dst, offset) {
            Ok(0) => return Err(ERROR_HANDLE_EOF_HR),
            Ok(n) => {
                offset += n as u64;
                dst = &mut dst[n..];
            }
            Err(e) => return Err(from_io_err(&e)),
        }
    }
    DS_DISK_COMPLETED_REQS.fetch_add(1, Ordering::Relaxed);
    DS_DISK_READ_BYTES.fetch_add(total_b, Ordering::Relaxed);
    if let Some(t0) = t_rd {
        let kind = if IS_DS_BG_WORKER.with(|c| c.get()) { 10 } else { 0 };
        crate::pc_platform::native_note_platform_io(kind, total_b, t0.elapsed().as_micros() as u64);
    }
    Ok(())
}

fn execute_request(sub: &SubmittedRead) -> Result<(), HRESULT> {
    let req = &sub.req;
    if (req.options & !0x0060_001F) != 0 {
        static UNK_OPT_LOG: AtomicU64 = AtomicU64::new(0);
        if UNK_OPT_LOG.fetch_add(1, Ordering::Relaxed) < 24 {
            pc_log!(
                "WARN: DStorage unknown opts={:#x} dst={:?} dst_len={:#x} src_len={:#x} off={:#x} page_off={:#x}",
                req.options,
                req.destination,
                req.destination_size,
                req.source_size,
                req.offset,
                req.page_offset
            );
        }
    }
    if req.options & OPT_BCPACK_MASK != 0 {
        let c = BCPACK_ERROR_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if c <= 10 {
            pc_log!(
                "ERROR: DStorage received Xbox BCPack request (opts={:#x}) — assets must be cooked offline!",
                req.options
            );
        }
        return Err(ERROR_INVALID_DATA_HR);
    }
    if req.destination.is_null() || req.destination_size == 0 {
        return Ok(());
    }
    let _req_guard = DsReqGuard::enter();
    WORKER_SCRATCH.with(|cell| {
        let mut ws = cell.borrow_mut();
        let res = execute_request_with_scratch(sub, &mut ws);
        ws.trim_oversized();
        res
    })
}

fn execute_request_with_scratch(sub: &SubmittedRead, ws: &mut WorkerScratch) -> Result<(), HRESULT> {
    let req = &sub.req;
    let dst_len = req.destination_size as usize;
    let is_page_dest = (req.options & OPT_PAGE_DEST) != 0;

    let _page_tmp_guard = DsScratchGuard::add(if is_page_dest { dst_len } else { 0 });
    let dst_slice: &mut [u8] = if is_page_dest {
        WorkerScratch::acquire_slice(&mut ws.page_buf, dst_len)
    } else {
        unsafe { std::slice::from_raw_parts_mut(req.destination.cast::<u8>(), dst_len) }
    };

    if req.options & OPT_ZLIB != 0 {
        // Read compressed bytes (from memory or file), then inflate with zlib-rs
        let src_len = req.source_size as usize;
        let _comp_guard: DsScratchGuard;
        let mut is_strict_pc_v2 = false;
        let src_slice: &[u8] = if req.options & OPT_MEM_SRC != 0 {
            if req.source.is_null() {
                return Err(E_INVALIDARG);
            }
            _comp_guard = DsScratchGuard::add(0);
            unsafe { std::slice::from_raw_parts(req.source.cast::<u8>(), src_len) }
        } else {
            if req.source.is_null() {
                return Err(E_INVALIDARG);
            }
            let ds_file = unsafe { &*(req.source.cast::<DsFile>()) };
            if let DsTtpfFormat::PcNativeV2 { ref pack, .. } = ds_file.ttpf {
                validate_ds_request_on_v2(pack, req.offset, src_len, dst_len, req.options)?;
                is_strict_pc_v2 = true;
            }
            _comp_guard = DsScratchGuard::add(src_len);
            let comp_slice = WorkerScratch::acquire_slice(&mut ws.comp_buf, src_len);
            read_exact_at(&ds_file.file, req.offset, comp_slice)?;
            &*comp_slice
        };

        // Try RFC 1950 zlib first; for validated PC v2 `.ttpf` fail closed with ZERO raw-deflate fallback.
        let t_dec = crate::pc_platform::stutter_log_enabled().then(std::time::Instant::now);
        let (out_len, rc) = {
            let (out, rc) = zlib_rs::decompress_slice(
                dst_slice,
                src_slice,
                zlib_rs::InflateConfig::default(),
            );
            (out.len(), rc)
        };
        if rc != zlib_rs::ReturnCode::Ok || out_len != dst_len {
            if is_strict_pc_v2 {
                return Err(ERROR_INVALID_DATA_HR);
            }
            let (out2, rc2) = zlib_rs::decompress_slice(
                dst_slice,
                src_slice,
                zlib_rs::InflateConfig { window_bits: -15 },
            );
            if rc2 != zlib_rs::ReturnCode::Ok || out2.len() != dst_len {
                static ZLIB_ERR_LOG: AtomicU64 = AtomicU64::new(0);
                if ZLIB_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 24 {
                    pc_log!(
                        "WARN: DStorage ZLIB failed: rc={rc:?} out={out_len} rc2={rc2:?} out2={} dst_len={dst_len:#x} src_len={src_len:#x} off={:#x} opts={:#x}",
                        out2.len(),
                        req.offset,
                        req.options
                    );
                }
                return Err(ERROR_INVALID_DATA_HR);
            }
        }
        if let Some(t0) = t_dec {
            let kind = if IS_DS_BG_WORKER.with(|c| c.get()) { 11 } else { 1 };
            crate::pc_platform::native_note_platform_io(
                kind,
                dst_len as u64,
                t0.elapsed().as_micros() as u64,
            );
        }
    } else {
        // Uncompressed raw read directly into destination RAM
        let copy_len = dst_len.min(req.source_size as usize);
        if req.options & OPT_MEM_SRC != 0 {
            if req.source.is_null() {
                return Err(E_INVALIDARG);
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    req.source.cast::<u8>(),
                    dst_slice.as_mut_ptr(),
                    copy_len,
                );
            }
        } else {
            if req.source.is_null() {
                return Err(E_INVALIDARG);
            }
            let ds_file = unsafe { &*(req.source.cast::<DsFile>()) };
            if let DsTtpfFormat::PcNativeV2 { ref pack, .. } = ds_file.ttpf {
                validate_ds_request_on_v2(pack, req.offset, req.source_size as usize, dst_len, req.options)?;
            }
            read_exact_at(&ds_file.file, req.offset, &mut dst_slice[..copy_len])?;
        }
        if is_page_dest && copy_len < dst_len {
            dst_slice[copy_len..dst_len].fill(0);
        }
    }

    DS_COMPLETED_REQS.fetch_add(1, Ordering::Relaxed);
    TOTAL_READ_BYTES.fetch_add(dst_len as u64, Ordering::Relaxed);
    if is_page_dest {
        const VMEM_GUARD_BATCH_PAGES: usize = 16; // 1 MiB (~20-40 us per lock hold)
        let page_vas_ptr = req.destination.cast::<u64>();
        let snap_vas = sub.page_vas.as_deref();
        let init_off = (req.page_offset as usize) & 0xFFFF;
        let mut p_idx = 0usize;
        let mut off = init_off;
        let mut pos = 0usize;
        let first_va = snap_vas
            .and_then(|s| s.first().copied())
            .filter(|&v| v >= 0x10000 && (v & 0xFFFF) == 0)
            .unwrap_or_else(|| unsafe {
                AtomicU64::from_ptr(page_vas_ptr).load(Ordering::Acquire)
            });
        while pos < dst_len {
            let _vmem_r = crate::pc_platform::vmem_read_guard();
            let mut batch_pages = 0usize;
            while pos < dst_len && batch_pages < VMEM_GUARD_BATCH_PAGES {
                let chunk = (65536 - off).min(dst_len - pos);
                let snap_va = snap_vas.and_then(|s| s.get(p_idx).copied()).unwrap_or(0);
                let page_va = if snap_va >= 0x10000 && (snap_va & 0xFFFF) == 0 {
                    snap_va
                } else {
                    unsafe { AtomicU64::from_ptr(page_vas_ptr.add(p_idx)).load(Ordering::Acquire) }
                };
                if page_va < 0x10000 || (page_va & 0xFFFF) != 0 {
                    static BAD_VA_LOG: AtomicU64 = AtomicU64::new(0);
                    if BAD_VA_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                        pc_log!("WARN: DStorage OPT_PAGE_DEST unmapped page_va={page_va:#x} (page_idx={p_idx}, dst_len={dst_len}, init_off={init_off:#x})");
                    }
                    return Err(E_INVALIDARG);
                }
                let page_ptr = page_va as *mut u8;
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        ws.page_buf.as_ptr().add(pos),
                        page_ptr.add(off),
                        chunk,
                    );
                }
                pos += chunk;
                p_idx += 1;
                off = 0;
                batch_pages += 1;
            }
        }
        static PAGE_OK_LOG: AtomicU64 = AtomicU64::new(0);
        if PAGE_OK_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
            pc_log!(
                "DStorage OPT_PAGE_DEST OK: dst_len={dst_len}, src_len={}, pages={p_idx}, off={init_off:#x}, first_va={first_va:#x}, zlib={}",
                req.source_size,
                (req.options & OPT_ZLIB) != 0
            );
        }
    }
    crate::pc_platform::native_note_dstorage_io();
    Ok(())
}

pub struct DsQueue {
    id: u64,
}

impl Drop for DsQueue {
    fn drop(&mut self) {
        if let Some(sched) = scheduler() {
            let mut g = sched.lanes.lock();
            if let Some(lane) = g.lanes.get_mut(&self.id) {
                lane.closed = true;
                lane.unsubmitted.clear();
                lane.reads.clear();
                lane.statuses.clear();
            }
            while g.lanes.get(&self.id).is_some_and(|l| !l.running.is_empty()) {
                sched.finished.wait(&mut g);
            }
            g.lanes.remove(&self.id);
            let _ = DS_LIVE_QUEUES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
        }
    }
}

fn push_cmd(this: *const DsQueue, cmd: Command) {
    if this.is_null() {
        return;
    }
    let id = unsafe { (*this).id };
    let Some(sched) = scheduler() else { return };
    let mut g = sched.lanes.lock();
    loop {
        let Some(lane) = g.lanes.get(&id).filter(|l| !l.closed) else {
            return;
        };
        if lane.entries() + 1 < lane.capacity
            || (lane.reads.is_empty() && lane.running.is_empty())
        {
            break;
        }
        sched.finished.wait(&mut g);
    }
    // Never prematurely auto-submit before `gta6_pc_ds_submit_and_status`:
    // RAGE enqueues `OPT_PAGE_DEST` requests pointing into `PFN_TABLE` BEFORE calling
    // `CommitPageOperations` (`exe+0xf2c460`) + `Submit()` (`exe+0xe8932`).
    if let Some(lane) = g.lanes.get_mut(&id) {
        lane.unsubmitted.push(cmd);
    }
}

fn snapshot_page_vas(r: &DsRequest) -> Option<Box<[u64]>> {
    if (r.options & OPT_PAGE_DEST) == 0 || r.destination.is_null() || r.destination_size == 0 {
        return None;
    }
    let init_off = (r.page_offset as usize) & 0xFFFF;
    let dst_len = r.destination_size as usize;
    let n_pages = (init_off + dst_len + 65535) / 65536;
    if n_pages == 0 {
        return None;
    }
    let ptr = r.destination.cast::<u64>();
    let mut vas = Vec::with_capacity(n_pages);
    for i in 0..n_pages {
        let va = unsafe { AtomicU64::from_ptr(ptr.add(i)).load(Ordering::Acquire) };
        vas.push(va);
    }
    Some(vas.into_boxed_slice())
}

fn submit_locked(g: &mut Lanes, id: u64) {
    let mut next_seq = g.next_seq;
    if let Some(lane) = g.lanes.get_mut(&id) {
        for cmd in std::mem::take(&mut lane.unsubmitted) {
            let seq = next_seq;
            next_seq += 1;
            match cmd {
                Command::Read(r) => {
                    let page_vas = snapshot_page_vas(&r);
                    lane.reads.push_back((seq, SubmittedRead { req: r, page_vas }));
                }
                Command::Status(s) => lane.statuses.push_back((seq, s)),
            }
        }
        lane.flush();
    }
    g.next_seq = next_seq;
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ds_enqueue_read(
    this: *const DsQueue,
    req: *const DsRequest,
) {
    if let Some(&r) = unsafe { req.as_ref() } {
        push_cmd(this, Command::Read(r));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ds_submit_and_status(
    this: *const DsQueue,
    arr: *const StatusArray,
) {
    if this.is_null() {
        return;
    }
    if !arr.is_null() {
        let entries = &unsafe { &*arr }.entries;
        if let Some(entry) = entries.first() {
            entry.store(E_PENDING, Ordering::Release);
            let arc = unsafe {
                Arc::increment_strong_count(arr);
                Arc::from_raw(arr)
            };
            push_cmd(this, Command::Status(StatusEntry { array: arc, index: 0 }));
        }
    }
    let id = unsafe { (*this).id };
    let Some(sched) = scheduler() else { return };
    let mut g = sched.lanes.lock();
    submit_locked(&mut g, id);
    // Native async completion: RAGE polls `gta6_pc_ds_is_complete(arr)` (`0x04f65820`/`0x000e8960`)
    // and only unpins pages after `arr[0] != E_PENDING`. Block synchronously ONLY if caller omitted `arr`.
    if arr.is_null() {
        g.sync_waiters += 1;
        sched.work.notify_all();
        let t_dsw = crate::pc_platform::stutter_log_enabled().then(std::time::Instant::now);
        while g
            .lanes
            .get(&id)
            .is_some_and(|l| !l.closed && (!l.reads.is_empty() || !l.running.is_empty()))
        {
            sched.finished.wait(&mut g);
        }
        g.sync_waiters = g.sync_waiters.saturating_sub(1);
        drop(g);
        if let Some(t0) = t_dsw {
            let us = t0.elapsed().as_micros() as u64;
            if us > 0 {
                crate::pc_platform::native_note_platform_io(2, 0, us);
            }
        }
    } else {
        let logical_cpus = std::thread::available_parallelism().map_or(8, |n| n.get());
        let cap = current_active_worker_cap(logical_cpus.clamp(2, 4), logical_cpus, g.sync_waiters);
        if g.active_workers < cap {
            sched.work.notify_all();
        }
        drop(g);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ds_destroy_queue(this: *mut DsQueue) {
    if !this.is_null() {
        drop(unsafe { Box::from_raw(this) });
    }
}

#[cfg(test)]
mod pc_v2_tests {
    use super::*;
    use crate::pc_v2_layout::{
        ETPF_MAX_OFFSET_4K, PcTexDesc, PcTexDim, TTPF_4KB_LEVEL_SIZE_LUT,
        align_pc_v2_4kb_span, compute_pc_copyable_footprints, compute_pc_v2_bit59_levels,
        compute_pc_v2_sparse_disk_layout, write_pc_v2_ttpf_archive_with_level,
    };
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!(
            "gta6_platform_r53_{}_{}_{}",
            std::process::id(),
            id,
            tag
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_etpf_lo(
        dim: PcTexDim,
        w: u32,
        h: u32,
        d_or_arr: u32,
        m0: u32,
        m1: u32,
        fmt: u32,
        is_64kb: bool,
        bit59: bool,
    ) -> u64 {
        let dim_bits: u64 = match dim {
            PcTexDim::Tex1d => 0,
            PcTexDim::Tex2d => 1,
            PcTexDim::Tex3d => 3,
        };
        let mut lo = ((w - 1) as u64 & 0x3FFF)
            | ((((h - 1) as u64) & 0x3FFF) << 14)
            | (((m0 as u64) & 0xF) << 28)
            | (((m1 as u64) & 0x7) << 32)
            | (((fmt as u64) & 0x7F) << 35)
            | ((((d_or_arr - 1) as u64) & 0x7FF) << 42)
            | ((dim_bits & 0x3) << 53);
        if !is_64kb {
            lo |= 1u64 << 56;
        }
        if bit59 {
            lo |= 1u64 << 59;
        }
        lo
    }

    fn build_valid_v2_fixture(path: &Path) -> (u64, usize, usize, u64, usize, u64, usize) {
        let mut lut = TTPF_4KB_LEVEL_SIZE_LUT;
        lut[29] = 57344;
        // tex[0]: 4KB ordinary 64x64 m=5 BC1 (8192 B, compressible -> zlib codec4=8)
        let lo0 = make_etpf_lo(PcTexDim::Tex2d, 64, 64, 1, 5, 0, 71, false, false);
        let len0 = align_pc_v2_4kb_span(
            compute_pc_copyable_footprints(PcTexDim::Tex2d, 64, 64, 1, 5, 71)
                .unwrap()
                .total_bytes,
        );
        // tex[1]: bit59=1 cubemap 64x64x6 m=7 BC7 (32768 + 57344 = 90112 B using lut[29]=57344)
        let lo1 = make_etpf_lo(PcTexDim::Tex2d, 64, 64, 6, 6, 1, 98, false, true);
        // tex[2]: 64KB sparse 512x512 m=8 BC1 (2 std + tail = 256 KiB)
        let lo2 = make_etpf_lo(PcTexDim::Tex2d, 512, 512, 1, 6, 2, 71, true, false);
        let desc2 = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 512,
            height: 512,
            depth_or_array: 1,
            mips: 8,
            format: 71,
            samples: 1,
        };
        let sp2 = compute_pc_v2_sparse_disk_layout(&desc2, lo2).unwrap();

        let hdr_len = 4096u64;
        let u0 = hdr_len;
        let hi0 = u0 / 4096;
        let u1 = u0 + len0 as u64;
        let hi1 = (u1 / 4096) | (8u64 << 21) | (29u64 << 26);
        let (_, len1) = compute_pc_v2_bit59_levels(
            &PcTexDesc {
                dimension: PcTexDim::Tex2d,
                width: 64,
                height: 64,
                depth_or_array: 6,
                mips: 7,
                format: 98,
                samples: 1,
            },
            lo1,
            hi1,
            &lut,
        )
        .unwrap();
        let u2 = u1 + len1 as u64;
        let hi2 = u2 / 4096;
        let uncomp_total = u2 + sp2.total_bytes as u64;

        // Pattern payloads (compressible for zlib + incompressible for raw)
        let mut pay0 = vec![0x3Cu8; len0];
        pay0[0] = 0xAA;
        pay0[len0 - 1] = 0xBB;
        let mut pay1_lv0 = vec![0x55u8; 32768];
        pay1_lv0[0] = 0xC1;
        let mut pay1_lv1 = vec![0x66u8; 57344];
        pay1_lv1[0] = 0xC2;
        let pay2_tail = vec![0x77u8; 65536];
        let pay2_m1 = vec![0x88u8; 65536];
        let pay2_m0 = vec![0x99u8; 131072];

        let chunks_in = vec![
            (u0, pay0),
            (u1, pay1_lv0),
            (u1 + 32768, pay1_lv1),
            (u2, pay2_tail),
            (u2 + 65536, pay2_m1),
            (u2 + 131072, pay2_m0),
        ];
        let (c0_off, cnt, g6_off) = write_pc_v2_ttpf_archive_with_level(
            path,
            &[(lo0, hi0), (lo1, hi1), (lo2, hi2)],
            &lut,
            &chunks_in,
            hdr_len,
            uncomp_total,
            1,
        )
        .unwrap();
        (c0_off, cnt, g6_off, u0, len0, u1, len1)
    }

    #[test]
    fn r53_platform_valid_v2_open_read_and_legacy_0x50_regression() {
        let dir = temp_dir("valid_and_legacy");
        let v2_path = dir.join("valid_pc_v2.ttpf");
        let (c0_off, cnt, _g6_off, u0, len0, u1, len1) = build_valid_v2_fixture(&v2_path);

        // 1. Strict PC v2 open validates ETPF[7]=0x52, G6T2 v2, pc_lut32, RDS5, spans, canonical path
        let ds_v2 = open_pc_v2_ttpf_strict(&v2_path).expect("valid v2 must open in strict mode");
        assert!(!ds_v2.canonical_path().is_empty());
        assert!(
            ds_v2.canonical_path().to_ascii_lowercase().ends_with("valid_pc_v2.ttpf"),
            "unexpected canonical path: {}",
            ds_v2.canonical_path()
        );
        validate_v2_all_chunks(&ds_v2).expect("all v2 RDS5 chunks must decompress cleanly");
        let tr0 = read_v2_uncomp_range(&ds_v2, u0, len0).expect("read tex[0]");
        assert_eq!(tr0.data[0], 0xAA);
        assert_eq!(tr0.data[len0 - 1], 0xBB);
        let tr1 = read_v2_uncomp_range(&ds_v2, u1, len1).expect("read tex[1] bit59");
        assert_eq!(tr1.data[0], 0xC1);
        assert_eq!(tr1.data[32768], 0xC2);

        // 2. DirectStorage execute_request on validated v2 handle (zlib chunk + raw header + reject bad reads)
        let DsTtpfFormat::PcNativeV2 { ref pack, .. } = ds_v2.ttpf else {
            panic!("expected PcNativeV2");
        };
        let ch1 = pack.chunks[1];
        assert_eq!(ch1.codec4, 8);
        let mut dst_buf = vec![0u8; ch1.uncomp_len];
        let sub_ok = SubmittedRead {
            req: DsRequest {
                options: OPT_ZLIB,
                source: (&ds_v2 as *const DsFile).cast(),
                offset: ch1.file_off,
                source_size: ch1.comp_exact as u32,
                destination: dst_buf.as_mut_ptr().cast(),
                destination_size: ch1.uncomp_len as u32,
                page_offset: 0,
                intermediate_size: 0,
                tag: 0,
                name: std::ptr::null(),
            },
            page_vas: None,
        };
        assert_eq!(execute_request(&sub_ok), Ok(()));
        assert_eq!(dst_buf[0], 0xAA);
        assert_eq!(dst_buf[len0 - 1], 0xBB);

        // Raw chunk 0 header read succeeds
        let ch0 = pack.chunks[0];
        let mut hdr_dst = vec![0u8; ch0.uncomp_len];
        let sub_hdr = SubmittedRead {
            req: DsRequest {
                options: 0,
                source: (&ds_v2 as *const DsFile).cast(),
                offset: ch0.file_off,
                source_size: ch0.uncomp_len as u32,
                destination: hdr_dst.as_mut_ptr().cast(),
                destination_size: ch0.uncomp_len as u32,
                page_offset: 0,
                intermediate_size: 0,
                tag: 0,
                name: std::ptr::null(),
            },
            page_vas: None,
        };
        assert_eq!(execute_request(&sub_hdr), Ok(()));
        assert_eq!(&hdr_dst[0..4], b"ETPF");
        assert_eq!(hdr_dst[7], ETPF_PC_NATIVE_V2_MARKER);

        // Fail-closed on BCPack flag, OOB offset, misaligned zlib offset, or wrong dst_len
        let mut bad_sub = sub_ok.req;
        bad_sub.options = OPT_BCPACK_MASK;
        assert_eq!(
            execute_request(&SubmittedRead { req: bad_sub, page_vas: None }),
            Err(ERROR_INVALID_DATA_HR)
        );
        let mut oob_sub = sub_ok.req;
        oob_sub.offset = pack.file_len;
        assert_eq!(
            execute_request(&SubmittedRead { req: oob_sub, page_vas: None }),
            Err(ERROR_HANDLE_EOF_HR)
        );
        let mut wrong_dst = sub_ok.req;
        wrong_dst.destination_size = (ch1.uncomp_len - 4096) as u32;
        assert_eq!(
            execute_request(&SubmittedRead { req: wrong_dst, page_vas: None }),
            Err(ERROR_INVALID_DATA_HR)
        );

        // 3. Default LegacyDefaultWithV2Guard also recognizes valid 0x52 as PcNativeV2
        let ds_auto_v2 = open_ds_file_with_mode(&v2_path, TtpfOpenMode::LegacyDefaultWithV2Guard)
            .expect("default mode opens valid 0x52");
        assert!(matches!(ds_auto_v2.ttpf_format(), DsTtpfFormat::PcNativeV2 { .. }));

        // 4. Legacy 0x50 .ttpf regression: works untouched under default LegacyDefaultWithV2Guard
        //    (and via C ABI gta6_pc_ds_open_file), while rejected fail-closed under StrictPcV2Only!
        let mut leg_bytes = std::fs::read(&v2_path).unwrap();
        let tr_off = 16 + cnt * 8;
        let c0 = c0_off as usize;
        // Convert to legacy 0x50 (strip G6T2 magic + set marker 0x50)
        leg_bytes[tr_off + 7] = ETPF_LEGACY_V1_MARKER;
        leg_bytes[c0 + 7] = ETPF_LEGACY_V1_MARKER;
        let g6_pos = c0 + 16 + 3 * 16;
        leg_bytes[g6_pos..g6_pos + 4].copy_from_slice(&[0u8; 4]);
        let leg_path = dir.join("legacy_0x50.ttpf");
        std::fs::write(&leg_path, &leg_bytes).unwrap();

        let ds_leg = open_ds_file_with_mode(&leg_path, TtpfOpenMode::LegacyDefaultWithV2Guard)
            .expect("default mode must keep legacy 0x50 working untouched");
        assert!(matches!(ds_leg.ttpf_format(), DsTtpfFormat::LegacyV1_0x50));
        // C ABI open_file works for legacy 0x50 too
        let mut wide: Vec<u16> = leg_path.to_string_lossy().encode_utf16().collect();
        wide.push(0);
        let mut raw_ptr: *mut DsFile = std::ptr::null_mut();
        let hr = unsafe { gta6_pc_ds_open_file(wide.as_ptr(), &mut raw_ptr) };
        assert_eq!(hr, S_OK);
        assert!(!raw_ptr.is_null());
        unsafe { drop(Box::from_raw(raw_ptr)) };

        // StrictPcV2Only MUST reject legacy 0x50 fail-closed (ZERO fallback!)
        let err_leg = open_pc_v2_ttpf_strict(&leg_path).err().unwrap();
        assert_eq!(err_leg, (ERROR_INVALID_DATA_HR, V2RejectReason::LegacyV1Marker0x50));
        assert_eq!(read_v2_uncomp_range(&ds_leg, u0, len0).err(), Some(V2RejectReason::LegacyV1Marker0x50));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r53_platform_fail_closed_on_corrupt_marker_version_lut_rds5_tail_oob_gap_overlap() {
        let dir = temp_dir("fail_closed");
        let base_path = dir.join("base_v2.ttpf");
        let (c0_off, cnt, g6_off, u0, len0, _u1, _len1) = build_valid_v2_fixture(&base_path);
        let valid_bytes = std::fs::read(&base_path).unwrap();
        let base_ds = open_pc_v2_ttpf_strict(&base_path).unwrap();
        let DsTtpfFormat::PcNativeV2 { ref pack, .. } = base_ds.ttpf else {
            unreachable!()
        };
        let c0 = c0_off as usize;
        let tr_off = 16 + cnt * 8;

        let assert_strict_reject =
            |name: &str, mutate: &dyn Fn(&mut Vec<u8>), expected: V2RejectReason, also_reject_default: bool| {
                let mut b = valid_bytes.clone();
                mutate(&mut b);
                let p = dir.join(format!("bad_{name}.ttpf"));
                std::fs::write(&p, &b).unwrap();
                let err = open_pc_v2_ttpf_strict(&p).err();
                assert_eq!(err, Some((ERROR_INVALID_DATA_HR, expected.clone())), "strict case={name}");
                if also_reject_default {
                    let err_def = open_ds_file_with_mode(&p, TtpfOpenMode::LegacyDefaultWithV2Guard).err();
                    assert_eq!(
                        err_def,
                        Some((ERROR_INVALID_DATA_HR, Some(expected))),
                        "default-v2-guard case={name} must NOT silently fall back to 0x50"
                    );
                }
            };

        // Bad RDS5 magic
        assert_strict_reject("bad_rds5_magic", &|b| b[0] = b'X', V2RejectReason::BadRds5Magic, false);
        // Raw Xbox 0x00 marker
        assert_strict_reject(
            "raw_0x00",
            &|b| {
                b[tr_off + 7] = 0x00;
                b[c0 + 7] = 0x00;
                b[c0 + g6_off..c0 + g6_off + 4].fill(0);
            },
            V2RejectReason::RawXboxMarker0x00,
            false,
        );
        // Unknown marker 0x51
        assert_strict_reject(
            "unknown_0x51",
            &|b| {
                b[tr_off + 7] = 0x51;
                b[c0 + 7] = 0x51;
                b[c0 + g6_off..c0 + g6_off + 4].fill(0);
            },
            V2RejectReason::UnknownMarker(0x51),
            false,
        );
        // Tampered trailer16 (marker 0x52 in chunk 0, mismatch in trailer16) -> rejected in BOTH strict AND default!
        assert_strict_reject(
            "trailer16_mismatch",
            &|b| b[tr_off + 15] ^= 0xFF,
            V2RejectReason::BadEtpfMagic,
            true,
        );
        // Missing G6T2 magic on 0x52 pack -> rejected in BOTH strict AND default!
        assert_strict_reject(
            "missing_g6t2",
            &|b| b[c0 + g6_off] = b'X',
            V2RejectReason::MissingOrBadG6T2,
            true,
        );
        // Unsupported G6T2 version 1 & 99 -> rejected in BOTH strict AND default!
        assert_strict_reject(
            "g6t2_ver_1",
            &|b| b[c0 + g6_off + 4..c0 + g6_off + 8].copy_from_slice(&1u32.to_le_bytes()),
            V2RejectReason::UnsupportedG6T2Version(1),
            true,
        );
        assert_strict_reject(
            "g6t2_ver_99",
            &|b| b[c0 + g6_off + 4..c0 + g6_off + 8].copy_from_slice(&99u32.to_le_bytes()),
            V2RejectReason::UnsupportedG6T2Version(99),
            true,
        );
        // Bad G6T2 flags
        assert_strict_reject(
            "g6t2_bad_flags",
            &|b| b[c0 + g6_off + 12..c0 + g6_off + 16].copy_from_slice(&0u32.to_le_bytes()),
            V2RejectReason::MissingOrBadG6T2,
            true,
        );
        // Corrupted base pc_lut32[10] (must match RAGE 0x065352f0)
        assert_strict_reject(
            "bad_base_lut10",
            &|b| {
                let o = c0 + g6_off + 16 + 10 * 4;
                b[o..o + 4].copy_from_slice(&4096u32.to_le_bytes());
            },
            V2RejectReason::Bit59LutMismatch,
            true,
        );
        // Unaligned extension pc_lut32[30]
        assert_strict_reject(
            "unaligned_lut30",
            &|b| {
                let o = c0 + g6_off + 16 + 30 * 4;
                b[o..o + 4].copy_from_slice(&4097u32.to_le_bytes());
            },
            V2RejectReason::Bit59LutMismatch,
            true,
        );
        // Zeroed pc_lut32[29] required by bit59 cubemap
        assert_strict_reject(
            "zero_lut29",
            &|b| {
                let o = c0 + g6_off + 16 + 29 * 4;
                b[o..o + 4].copy_from_slice(&0u32.to_le_bytes());
            },
            V2RejectReason::Bit59LutMismatch,
            true,
        );
        // Truncated file (tail consistency)
        assert_strict_reject(
            "truncated_64b",
            &|b| b.truncate(b.len() - 64),
            V2RejectReason::BadChunkBounds,
            true,
        );
        // Trailing garbage bytes (tail consistency)
        assert_strict_reject(
            "trailing_garbage",
            &|b| b.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]),
            V2RejectReason::BadChunkBounds,
            true,
        );
        // Illegal BCPack codec4=1 in RDS5 index
        assert_strict_reject(
            "illegal_bcpack_codec",
            &|b| {
                let q1_off = 16 + 8;
                let mut q1 = u64::from_le_bytes(b[q1_off..q1_off + 8].try_into().unwrap());
                q1 = (q1 & !(0xFu64 << 26)) | (1u64 << 26);
                b[q1_off..q1_off + 8].copy_from_slice(&q1.to_le_bytes());
            },
            V2RejectReason::BadChunkBounds,
            true,
        );
        // OOB descriptor offset
        assert_strict_reject(
            "desc_oob",
            &|b| {
                let o = c0 + 16 + 8;
                let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
                h = (h & !ETPF_MAX_OFFSET_4K) | ETPF_MAX_OFFSET_4K;
                b[o..o + 8].copy_from_slice(&h.to_le_bytes());
            },
            V2RejectReason::DescriptorOutOfBounds,
            true,
        );
        // Overlapping texture ranges (point tex[1] at tex[0])
        assert_strict_reject(
            "overlap_tex1_tex0",
            &|b| {
                let o = c0 + 16 + 16 + 8;
                let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
                h = (h & !ETPF_MAX_OFFSET_4K) | (u0 / 4096);
                b[o..o + 8].copy_from_slice(&h.to_le_bytes());
            },
            V2RejectReason::OverlappingTextureRanges,
            true,
        );
        // Gapped / uncovered texture range: inflate uncomp_total by +4096 with extra chunk so trailing 4 KiB is uncovered!
        {
            let gap_path = dir.join("bad_gapped_uncovered.ttpf");
            let mut lut = TTPF_4KB_LEVEL_SIZE_LUT;
            lut[29] = 57344;
            let lo0 = pack.etpf_descs[0].0;
            let hi0 = pack.etpf_descs[0].1;
            let uncomp_with_gap = u0 + len0 as u64 + 4096;
            write_pc_v2_ttpf_archive_with_level(
                &gap_path,
                &[(lo0, hi0)],
                &lut,
                &[(u0, vec![0x11u8; len0]), (u0 + len0 as u64, vec![0x00u8; 4096])],
                4096,
                uncomp_with_gap,
                1,
            )
            .unwrap();
            assert_eq!(
                open_pc_v2_ttpf_strict(&gap_path).err(),
                Some((ERROR_INVALID_DATA_HR, V2RejectReason::UncoveredOrGappedTextureRanges))
            );
            assert_eq!(
                open_ds_file_with_mode(&gap_path, TtpfOpenMode::LegacyDefaultWithV2Guard).err(),
                Some((ERROR_INVALID_DATA_HR, Some(V2RejectReason::UncoveredOrGappedTextureRanges)))
            );
        }

        // Corrupt zlib stream inside chunk 1 -> rejected by validate_v2_all_chunks, read_v2_uncomp_range, AND execute_request (ZERO raw-deflate fallback!)
        let ch1 = pack.chunks[1];
        assert_eq!(ch1.codec4, 8);
        let mut corrupt_z = valid_bytes.clone();
        corrupt_z[ch1.file_off as usize] ^= 0xFF;
        corrupt_z[ch1.file_off as usize + 1] ^= 0xFF;
        let cz_path = dir.join("bad_corrupt_zlib.ttpf");
        std::fs::write(&cz_path, &corrupt_z).unwrap();
        let cz_ds = open_pc_v2_ttpf_strict(&cz_path).unwrap();
        assert_eq!(validate_v2_all_chunks(&cz_ds).err(), Some(V2RejectReason::ShortRead));
        assert_eq!(read_v2_uncomp_range(&cz_ds, u0, len0).err(), Some(V2RejectReason::ShortRead));
        let mut dst = vec![0u8; ch1.uncomp_len];
        let cz_sub = SubmittedRead {
            req: DsRequest {
                options: OPT_ZLIB,
                source: (&cz_ds as *const DsFile).cast(),
                offset: ch1.file_off,
                source_size: ch1.comp_exact as u32,
                destination: dst.as_mut_ptr().cast(),
                destination_size: ch1.uncomp_len as u32,
                page_offset: 0,
                intermediate_size: 0,
                tag: 0,
                name: std::ptr::null(),
            },
            page_vas: None,
        };
        assert_eq!(execute_request(&cz_sub), Err(ERROR_INVALID_DATA_HR));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ds_active_3d_concurrency_and_bg_affinity_policy() {
        // Loading/warp (!active_3d) always gets full 4-worker pool across all CPU sizes.
        assert_eq!(max_active_ds_workers_eval(4, 12, false, None), 4);
        assert_eq!(max_active_ds_workers_eval(4, 16, false, None), 4);
        assert_eq!(max_active_ds_workers_eval(4, 8, false, None), 4);
        // Active 3D caps <=12T (e.g. 6C/12T Ryzen 5 5600XT) to 2 and >12T (8C/16T) to 3.
        assert_eq!(max_active_ds_workers_eval(4, 12, true, None), 2);
        assert_eq!(max_active_ds_workers_eval(4, 8, true, None), 2);
        assert_eq!(max_active_ds_workers_eval(4, 16, true, None), 3);
        assert_eq!(max_active_ds_workers_eval(4, 24, true, None), 3);
        // Explicit diagnostic override respected and clamped to total workers.
        assert_eq!(max_active_ds_workers_eval(4, 12, true, Some(1)), 1);
        assert_eq!(max_active_ds_workers_eval(4, 12, true, Some(4)), 4);
        assert_eq!(max_active_ds_workers_eval(2, 4, true, Some(4)), 2);

        // Background worker affinity excludes Core 0 SMT pair (0x0003) and audio core on >=8T CPUs.
        // 6C/12T (0x0FFF): audio=highest bit 0x0800, Core 0=0x0003 -> 0x07FC (9 logical CPUs).
        assert_eq!(crate::pc_audio::bg_worker_affinity_mask(0x0FFF), 0x07FC);
        // 8C/16T (0xFFFF): audio=0x2000, Core 0=0x0003 -> 0xDFFC (13 logical CPUs).
        assert_eq!(crate::pc_audio::bg_worker_affinity_mask(0xFFFF), 0xDFFC);
        // 4C/4T (0x000F): excludes audio bit 0x0008 -> 0x0007.
        assert_eq!(crate::pc_audio::bg_worker_affinity_mask(0x000F), 0x0007);
    }

    #[test]
    fn worker_scratch_reuses_and_trims_oversized() {
        let mut ws = WorkerScratch::new();
        {
            let s1 = WorkerScratch::acquire_slice(&mut ws.comp_buf, 64 * 1024);
            assert_eq!(s1.len(), 64 * 1024);
            s1[0] = 0xAB;
        }
        let ptr1 = ws.comp_buf.as_ptr();
        let cap1 = ws.comp_buf.capacity();
        // Smaller request reuses the exact same backing allocation with zero reallocation.
        {
            let s2 = WorkerScratch::acquire_slice(&mut ws.comp_buf, 16 * 1024);
            assert_eq!(s2.len(), 16 * 1024);
        }
        assert_eq!(ws.comp_buf.as_ptr(), ptr1);
        assert_eq!(ws.comp_buf.capacity(), cap1);
        // Oversized (> 4 MiB) allocation trims back down to DS_SCRATCH_KEEP_CAP after request.
        {
            let big = WorkerScratch::acquire_slice(&mut ws.page_buf, 8 * 1024 * 1024);
            assert_eq!(big.len(), 8 * 1024 * 1024);
        }
        ws.trim_oversized();
        assert!(ws.page_buf.capacity() <= DS_SCRATCH_KEEP_CAP);
        assert!(ws.page_buf.len() <= DS_SCRATCH_KEEP_CAP);
    }
}
