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
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
};

use crate::pc_log;
use crate::pc_v2_layout::{
    self, ETPF_LEGACY_V1_MARKER, ETPF_PC_NATIVE_V2_MARKER, ParsedV2Pack, V2RejectReason,
};

const INVALID_HANDLE_VALUE_PTR: *mut c_void = (-1isize) as *mut c_void;
const GENERIC_READ_FLAG: u32 = 0x8000_0000;
const FILE_SHARE_READ_ONLY: u32 = 0x0000_0001;
const FILE_SHARE_ALL_READ: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
const OPEN_EXISTING_DISP: u32 = 3;
const FILE_FLAG_OVERLAPPED_BITS: u32 = 0x4000_0000;
const FILE_SKIP_COMPLETION_PORT_ON_SUCCESS: u8 = 0x01;
const FILE_SKIP_SET_EVENT_ON_HANDLE: u8 = 0x02;
const WIN32_ERROR_HANDLE_EOF: u32 = 38;
const WIN32_ERROR_IO_PENDING: u32 = 997;
const WIN32_INFINITE: u32 = 0xFFFF_FFFF;
const IOCP_WAKE_KEY: usize = 1;
const IOCP_IRP_KEY: usize = 2;

#[repr(C)]
struct WinOverlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: *mut c_void,
}

const _: () = assert!(std::mem::size_of::<WinOverlapped>() == 32);

#[repr(C)]
#[derive(Clone, Copy)]
struct WinOverlappedEntry {
    completion_key: usize,
    overlapped: *mut WinOverlapped,
    internal: usize,
    bytes_transferred: u32,
}

unsafe extern "system" {
    fn GetFinalPathNameByHandleW(
        hfile: *mut c_void,
        lpszfilepath: *mut u16,
        cchfilepath: u32,
        dwflags: u32,
    ) -> u32;
    fn CreateFileW(
        lpfilename: *const u16,
        dwdesiredaccess: u32,
        dwsharemode: u32,
        lpsecurityattributes: *const c_void,
        dwcreationdisposition: u32,
        dwflagsandattributes: u32,
        htemplatefile: *mut c_void,
    ) -> *mut c_void;
    fn ReOpenFile(
        horiginalfile: *mut c_void,
        dwdesiredaccess: u32,
        dwsharemode: u32,
        dwflagsandattributes: u32,
    ) -> *mut c_void;
    fn ReadFile(
        hfile: *mut c_void,
        lpbuffer: *mut c_void,
        nnumberofbytestoread: u32,
        lpnumberofbytesread: *mut u32,
        lpoverlapped: *mut WinOverlapped,
    ) -> i32;
    fn GetOverlappedResult(
        hfile: *mut c_void,
        lpoverlapped: *const WinOverlapped,
        lpnumberofbytestransferred: *mut u32,
        bwait: i32,
    ) -> i32;
    fn CreateEventW(
        lpeventattributes: *mut c_void,
        bmanualreset: i32,
        binitialstate: i32,
        lpname: *const u16,
    ) -> *mut c_void;
    fn CloseHandle(hobject: *mut c_void) -> i32;
    fn CreateIoCompletionPort(
        filehandle: *mut c_void,
        existingcompletionport: *mut c_void,
        completionkey: usize,
        numberofconcurrentthreads: u32,
    ) -> *mut c_void;
    fn GetQueuedCompletionStatusEx(
        completionport: *mut c_void,
        lpcompletionportentries: *mut WinOverlappedEntry,
        ulcount: u32,
        ulnumentriesremoved: *mut u32,
        dwmilliseconds: u32,
        falertable: i32,
    ) -> i32;
    fn PostQueuedCompletionStatus(
        completionport: *mut c_void,
        dwnumberofbytestransferred: u32,
        dwcompletionkey: usize,
        lpoverlapped: *mut WinOverlapped,
    ) -> i32;
    fn SetFileCompletionNotificationModes(filehandle: *mut c_void, flags: u8) -> i32;
}

const IOCP_STATE_UNINIT: u8 = 0;
const IOCP_STATE_ASSOCIATING: u8 = 1;
const IOCP_STATE_SKIP_ON_SUCCESS: u8 = 2;
const IOCP_STATE_ALWAYS_POST: u8 = 3;
const IOCP_STATE_SYNC_ONLY: u8 = 4;

/// Owned Windows file handle opened with `FILE_FLAG_OVERLAPPED` (preserving native Windows Cache
/// Manager sequential read-ahead on contiguous `.ttpf`/`.rpf` chunk runs while bypassing NT's
/// synchronous `FileObject->Lock` serialization). Lazily associates with the scheduler IOCP on
/// first asynchronous submission.
struct OverlappedHandle {
    raw: *mut c_void,
    iocp_state: AtomicU8,
}
unsafe impl Send for OverlappedHandle {}
unsafe impl Sync for OverlappedHandle {}

impl OverlappedHandle {
    fn open_read_only_with_share(path: &Path, share_mode: u32) -> Result<Self, std::io::Error> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ_FLAG,
                share_mode,
                std::ptr::null(),
                OPEN_EXISTING_DISP,
                FILE_FLAG_OVERLAPPED_BITS,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == INVALID_HANDLE_VALUE_PTR {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            raw: h,
            iocp_state: AtomicU8::new(IOCP_STATE_UNINIT),
        })
    }

    fn open_read_only(path: &Path) -> Result<Self, std::io::Error> {
        Self::open_read_only_with_share(path, FILE_SHARE_ALL_READ)
    }

    /// Strict read-only share mode (`GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING`) used when
    /// opening an allowlisted unmodified original RPF9 directly from `source_ro_dir`.
    fn open_source_strict_ro(path: &Path) -> Result<Self, std::io::Error> {
        Self::open_read_only_with_share(path, FILE_SHARE_READ_ONLY)
    }

    #[inline]
    fn raw(&self) -> *mut c_void {
        self.raw
    }

    #[inline]
    fn ensure_iocp(&self, iocp: *mut c_void) -> u8 {
        let st = self.iocp_state.load(Ordering::Acquire);
        if st >= IOCP_STATE_SKIP_ON_SUCCESS {
            return st;
        }
        if iocp.is_null() {
            return IOCP_STATE_SYNC_ONLY;
        }
        if self
            .iocp_state
            .compare_exchange(
                IOCP_STATE_UNINIT,
                IOCP_STATE_ASSOCIATING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            let res = unsafe { CreateIoCompletionPort(self.raw, iocp, IOCP_IRP_KEY, 0) };
            let next = if !res.is_null() {
                let modes_ok = unsafe {
                    SetFileCompletionNotificationModes(
                        self.raw,
                        FILE_SKIP_COMPLETION_PORT_ON_SUCCESS | FILE_SKIP_SET_EVENT_ON_HANDLE,
                    )
                };
                if modes_ok != 0 {
                    IOCP_STATE_SKIP_ON_SUCCESS
                } else {
                    IOCP_STATE_ALWAYS_POST
                }
            } else {
                IOCP_STATE_SYNC_ONLY
            };
            self.iocp_state.store(next, Ordering::Release);
            return next;
        }
        loop {
            let cur = self.iocp_state.load(Ordering::Acquire);
            if cur != IOCP_STATE_ASSOCIATING {
                return cur;
            }
            std::hint::spin_loop();
        }
    }

    /// Creates an independent synchronous `File` referencing the exact same kernel file object
    /// (ZERO path re-resolution / ZERO TOCTOU) for one-time open/test validation via `Read + Seek`.
    fn reopen_sync_file(&self) -> Result<File, std::io::Error> {
        let h = unsafe { ReOpenFile(self.raw, GENERIC_READ_FLAG, FILE_SHARE_ALL_READ, 0) };
        if h.is_null() || h == INVALID_HANDLE_VALUE_PTR {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(h) })
    }
}

impl Drop for OverlappedHandle {
    fn drop(&mut self) {
        if !self.raw.is_null() && self.raw != INVALID_HANDLE_VALUE_PTR {
            unsafe {
                let _ = CloseHandle(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

fn canonical_path_for_handle(handle: *mut c_void, fallback: &Path) -> String {
    let mut buf = vec![0u16; 1024];
    let n = unsafe {
        GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0)
    };
    if n == 0 {
        return fallback.to_string_lossy().into_owned();
    }
    let len = if (n as usize) >= buf.len() {
        buf.resize((n as usize) + 1, 0);
        let n2 = unsafe {
            GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, 0)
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

/// Resolves the canonical Win32 filesystem path of an already-open `File` handle
/// via `GetFinalPathNameByHandleW` (strips `\\?\` extended-length prefix for logging).
#[allow(dead_code)]
pub fn canonical_path_for_file(file: &File, fallback: &Path) -> String {
    canonical_path_for_handle(file.as_raw_handle(), fallback)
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

struct DsOverlayBacking {
    spec: Arc<crate::pc_ro_reuse::OverlaySpec>,
    base: OverlappedHandle,
    delta: OverlappedHandle,
}

enum DsBacking {
    Single(OverlappedHandle),
    Overlay(Arc<DsOverlayBacking>),
}

impl DsBacking {
    /// Maps a virtual read `[virt_off .. virt_off + len)` into a single physical `(handle, phys_off)`
    /// for Stage 1 IOCP async dispatch. Returns `None` for rare cross-extent or `Zero` spans,
    /// which fall cleanly to `read_exact_at_backing` (exact multi-extent scatter/zero-fill).
    #[inline]
    fn map_single_span(&self, virt_off: u64, len: usize) -> Option<(&OverlappedHandle, u64)> {
        match self {
            DsBacking::Single(h) => Some((h, virt_off)),
            DsBacking::Overlay(ov) => {
                let end = virt_off.checked_add(len as u64)?;
                let ext = ov.spec.ovl.find_extent(virt_off)?;
                if end > ext.virt_off.saturating_add(ext.len) {
                    return None;
                }
                let phys_off = ext.phys_off.checked_add(virt_off - ext.virt_off)?;
                match ext.source {
                    crate::pc_ovl_format::EXTENT_SRC_BASE => Some((&ov.base, phys_off)),
                    crate::pc_ovl_format::EXTENT_SRC_DELTA => Some((&ov.delta, phys_off)),
                    _ => None, // EXTENT_SRC_ZERO -> worker zero-fill path
                }
            }
        }
    }

    fn single_handle(&self) -> Option<&OverlappedHandle> {
        match self {
            DsBacking::Single(h) => Some(h),
            DsBacking::Overlay(_) => None,
        }
    }
}

pub struct DsFile {
    backing: DsBacking,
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

#[inline]
fn default_ttpf_open_mode() -> TtpfOpenMode {
    // R2-09 PC Native v2 default cutover: strictly require ETPF[7]=0x52 + G6T2 v2 on every `.ttpf`.
    // Legacy `0x50` and raw Xbox `0x00` packs fail closed with ZERO runtime repacking fallback.
    TtpfOpenMode::StrictPcV2Only
}

/// Opens a file with `FILE_FLAG_OVERLAPPED` (native Windows Cache Manager sequential read-ahead,
/// zero `FILE_FLAG_RANDOM_ACCESS`) and explicit `.ttpf` validation policy via `ReOpenFile` on the
/// exact same kernel file object (zero TOCTOU).
pub fn open_ds_file_with_mode(
    pc_path: &Path,
    mode: TtpfOpenMode,
) -> Result<DsFile, (HRESULT, Option<V2RejectReason>)> {
    open_ds_file_with_mode_and_ro(pc_path, mode, false)
}

fn open_ds_file_with_mode_and_ro(
    pc_path: &Path,
    mode: TtpfOpenMode,
    strict_source_ro: bool,
) -> Result<DsFile, (HRESULT, Option<V2RejectReason>)> {
    let handle = if strict_source_ro {
        OverlappedHandle::open_source_strict_ro(pc_path)
    } else {
        OverlappedHandle::open_read_only(pc_path)
    }
    .map_err(|e| (from_io_err(&e), None))?;
    let canonical_path = canonical_path_for_handle(handle.raw(), pc_path);
    let ttpf = if !is_ttpf_path(pc_path) {
        DsTtpfFormat::NotTtpf
    } else {
        let mut sync_file = handle
            .reopen_sync_file()
            .map_err(|e| (from_io_err(&e), None))?;
        match mode {
            TtpfOpenMode::StrictPcV2Only => {
                let pack = pc_v2_layout::open_and_validate_pc_v2_ttpf_handle(&mut sync_file)
                    .map_err(|r| (ERROR_INVALID_DATA_HR, Some(r)))?;
                DsTtpfFormat::PcNativeV2 {
                    pack: Arc::new(pack),
                    canonical_path: canonical_path.clone(),
                }
            }
            TtpfOpenMode::LegacyDefaultWithV2Guard => {
                match pc_v2_layout::probe_ttpf_marker_from_handle(&mut sync_file) {
                    Ok(Some(ETPF_PC_NATIVE_V2_MARKER)) => {
                        let pack = pc_v2_layout::open_and_validate_pc_v2_ttpf_handle(&mut sync_file)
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
        backing: DsBacking::Single(handle),
        path: pc_path.to_string_lossy().into_owned(),
        canonical_path,
        ttpf,
    })
}

fn open_ds_overlay_file(
    pc_path: &Path,
    spec: Arc<crate::pc_ro_reuse::OverlaySpec>,
) -> Result<DsFile, HRESULT> {
    let base = OverlappedHandle::open_source_strict_ro(&spec.base_path)
        .map_err(|e| from_io_err(&e))?;
    let delta = OverlappedHandle::open_read_only(&spec.delta_path)
        .map_err(|e| from_io_err(&e))?;
    let canonical_path = canonical_path_for_handle(delta.raw(), &spec.delta_path);
    Ok(DsFile {
        backing: DsBacking::Overlay(Arc::new(DsOverlayBacking { spec, base, delta })),
        path: pc_path.to_string_lossy().into_owned(),
        canonical_path,
        ttpf: DsTtpfFormat::NotTtpf,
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
        .backing
        .single_handle()
        .ok_or(V2RejectReason::ShortRead)?
        .reopen_sync_file()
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
        .backing
        .single_handle()
        .ok_or(V2RejectReason::ShortRead)?
        .reopen_sync_file()
        .map_err(|_| V2RejectReason::ShortRead)?;
    pc_v2_layout::read_v2_range_from_pack_handle(&mut cloned, pack, u_start, u_len)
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
    let target = match crate::pc_ro_reuse::resolve_ro_target_for_ds(pc_path) {
        Ok(t) => t,
        Err(win32_err) => {
            let hr = (0x8007_0000u32 | (win32_err & 0xFFFF)) as HRESULT;
            pc_log!(
                "ERROR: pc_ds::open_file({}) RO-reuse fail-closed (win32_err={win32_err}, hr={hr:#x})",
                pc_path.display()
            );
            unsafe { *out = std::ptr::null_mut() };
            return hr;
        }
    };
    let open_res = match target {
        crate::pc_ro_reuse::DsOpenTarget::Local => {
            if let Some(mod_v2_path) = crate::pc_mod_ttpf::resolve_mod_ttpf_for_read(pc_path) {
                open_ds_file_with_mode_and_ro(&mod_v2_path, mode, false)
            } else {
                open_ds_file_with_mode_and_ro(pc_path, mode, false)
            }
        }
        crate::pc_ro_reuse::DsOpenTarget::ReusedSource(verified_src) => {
            open_ds_file_with_mode_and_ro(&verified_src, mode, true)
        }
        crate::pc_ro_reuse::DsOpenTarget::Overlay(spec) => {
            open_ds_overlay_file(pc_path, spec).map_err(|hr| (hr, None))
        }
    };
    match open_res {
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
    submitted_at: Option<Instant>,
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

/// Streaming backlog burst hysteresis thresholds:
/// - Steady-state ambient 3D gameplay queues `0..60` small requests (`< 4 MiB`): stays on gentle
///   `2` (`<=12T`) / `3` (`>12T`) `BELOW_NORMAL` CPU inflate workers and `QD=12` IOCP IRPs to keep
///   DRAM-less NVMe latency low and protect `1% low` / `>33.3ms = 0` frame pacing.
/// - Cutscene cuts / warps / high-speed driving & boating flood `>= 96` reads or `>= 8 MiB`:
///   immediately unlocks all background-core-isolated workers (`6` on 12T, `8` on 16T+, kept at
///   `BELOW_NORMAL` during active 3D so RAGE render/main threads are never preempted) and full
///   `QD=32` NVMe depth, holding burst for `DS_BURST_HOLD_MS` (`120 ms`) after backlog dips below
///   exit thresholds (`<= 24` reads & `<= 2 MiB`).
#[allow(dead_code)] const DS_BURST_ENTER_READS: usize = 64;
#[allow(dead_code)] const DS_BURST_ENTER_BYTES: u64 = 8 * 1024 * 1024;
const DS_BURST_EXIT_READS: usize = 16;
const DS_BURST_EXIT_BYTES: u64 = 2 * 1024 * 1024;
const DS_BURST_HOLD_ENTER_READS: usize = 96;
const DS_BURST_HOLD_ENTER_BYTES: u64 = 8 * 1024 * 1024;
const DS_BURST_HOLD_EXIT_READS: usize = 24;
const DS_BURST_HOLD_MS: u64 = 120;

/// Native Win32 IOCP async I/O prefetch & same-file contiguous coalescing bounds.
const DS_COALESCE_MAX_GAP: u64 = 4096;
const DS_COALESCE_MAX_BYTES: u64 = 256 * 1024;
const DS_COALESCE_MAX_REQS: usize = 16;
const DS_COALESCE_UNCOMP_MAX_BYTES: u64 = 64 * 1024;
const DS_IO_MAX_INFLIGHT_IRPS: usize = 32;
const DS_IO_STEADY_3D_IRPS: usize = 12;
const DS_IO_MAX_PREFETCH_BYTES: u64 = 24 * 1024 * 1024;
const DS_IO_RESUME_PREFETCH_BYTES: u64 = 16 * 1024 * 1024;
const DS_PREFETCH_POOL_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Adaptive Stage 1 IOCP queue depth: full `QD=32` during loading/warps/bursts/sync waits for
/// maximum NVMe bandwidth, and `QD=12` during quiet steady-state 3D so DRAM-less NVMe SSDs keep
/// individual IRP latency snappy (`< 1.5 ms`) while still overlapping `12x` coalesced reads.
#[inline]
pub(crate) fn ds_io_qd_cap_eval(active_3d: bool, burst_active: bool, sync_waiters: usize) -> usize {
    if !active_3d || burst_active || sync_waiters > 0 {
        DS_IO_MAX_INFLIGHT_IRPS
    } else {
        DS_IO_STEADY_3D_IRPS
    }
}

#[inline] #[allow(dead_code)]
pub(crate) fn ds_burst_next_state(
    currently_burst: bool,
    queued_reads: usize,
    queued_bytes: u64,
) -> bool {
    if !currently_burst {
        queued_reads >= DS_BURST_ENTER_READS || queued_bytes >= DS_BURST_ENTER_BYTES
    } else {
        !(queued_reads <= DS_BURST_EXIT_READS && queued_bytes <= DS_BURST_EXIT_BYTES)
    }
}

/// Hold-time hysteresis preventing `burst 1 -> 0 -> 1` worker/priority flapping between 16 ms
/// frame batches during sustained high-speed driving, boating, and city traversal.
#[inline]
pub(crate) fn ds_burst_next_state_with_hold(
    currently_burst: bool,
    queued_reads: usize,
    queued_bytes: u64,
    now: Instant,
    hold_until: Option<Instant>,
) -> (bool, Option<Instant>) {
    let hold_dur = Duration::from_millis(DS_BURST_HOLD_MS);
    let above_enter =
        queued_reads >= DS_BURST_HOLD_ENTER_READS || queued_bytes >= DS_BURST_HOLD_ENTER_BYTES;
    let above_exit = queued_reads > DS_BURST_HOLD_EXIT_READS || queued_bytes > DS_BURST_EXIT_BYTES;
    if !currently_burst {
        if above_enter {
            (true, Some(now + hold_dur))
        } else {
            (false, None)
        }
    } else if above_exit {
        (true, Some(now + hold_dur))
    } else if hold_until.is_some_and(|deadline| now < deadline) {
        (true, hold_until)
    } else {
        (false, None)
    }
}

/// Pure predicate deciding whether `next` disk read on the same lane can coalesce into the current
/// sequential NVMe `ReadFile` span without crossing a lane status barrier.
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn can_coalesce_disk_read(
    group_file: usize,
    group_start: u64,
    group_end: u64,
    group_len: usize,
    next_file: usize,
    next_off: u64,
    next_len: u64,
    next_is_buffered: bool,
    next_seq: u64,
    lane_first_status_seq: Option<u64>,
) -> bool {
    if group_len >= DS_COALESCE_MAX_REQS
        || !next_is_buffered
        || next_file == 0
        || next_file != group_file
        || next_len == 0
    {
        return false;
    }
    if lane_first_status_seq.is_some_and(|ss| next_seq >= ss) {
        return false;
    }
    if next_off < group_end {
        return false;
    }
    let gap = next_off - group_end;
    if gap > DS_COALESCE_MAX_GAP {
        return false;
    }
    let Some(next_end) = next_off.checked_add(next_len) else {
        return false;
    };
    next_end.saturating_sub(group_start) <= DS_COALESCE_MAX_BYTES
}

/// Chooses the next lane to service: strictly highest priority class (`2 > 1 > 0`), and among
/// equal-priority lanes strictly the globally oldest submitted request (`min seq`), eliminating
/// `HashMap` iteration-order starvation across RAGE's 17 equal-priority `fiDeviceDirectStorage` lanes.
#[inline]
pub(crate) fn pick_next_lane_id_from_iter<'a, I>(lanes: I) -> Option<u64>
where
    I: IntoIterator<Item = (u64, usize, Option<u64>)>,
{
    lanes
        .into_iter()
        .filter_map(|(id, class, front_seq)| front_seq.map(|seq| (id, class, seq)))
        .max_by_key(|&(_, class, seq)| (class, std::cmp::Reverse(seq)))
        .map(|(id, _, _)| id)
}

/// Bounded reusable buffer pool for Stage 1 IOCP prefetched compressed/coalesced disk spans.
/// Shared read-only across Stage 2 parallel `zlib` workers via `Arc<PooledPrefetchBuf>`; recycled
/// automatically on last `Arc` drop with strict RAII byte backpressure accounting.
struct PrefetchBufPool {
    buckets: [Vec<Vec<u8>>; 6], // 16K, 32K, 64K, 128K, 256K, 512K
    pooled_bytes: usize,
}

impl PrefetchBufPool {
    const fn new() -> Self {
        Self {
            buckets: [Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            pooled_bytes: 0,
        }
    }

    #[inline]
    fn bucket_idx(len: usize) -> Option<(usize, usize)> {
        let cap = len.max(16 * 1024).next_power_of_two();
        match cap {
            16_384 => Some((0, 16_384)),
            32_768 => Some((1, 32_768)),
            65_536 => Some((2, 65_536)),
            131_072 => Some((3, 131_072)),
            262_144 => Some((4, 262_144)),
            524_288 => Some((5, 524_288)),
            _ => None,
        }
    }

    fn acquire(&mut self, len: usize) -> Vec<u8> {
        if let Some((bidx, cap)) = Self::bucket_idx(len)
            && let Some(mut v) = self.buckets[bidx].pop()
        {
            self.pooled_bytes = self.pooled_bytes.saturating_sub(cap);
            if v.len() < len {
                v.resize(len, 0);
            } else {
                v.truncate(len);
            }
            return v;
        }
        let alloc_cap = Self::bucket_idx(len).map_or(len, |(_, c)| c);
        let mut v = Vec::with_capacity(alloc_cap);
        // SAFETY: Stage 1 `ReadFile` overwrites `[0..len]` before Stage 2 reads any slice.
        #[allow(clippy::uninit_vec)]
        unsafe {
            v.set_len(len);
        }
        v
    }

    fn release(&mut self, mut v: Vec<u8>) {
        let cap = v.capacity();
        if let Some((bidx, bcap)) = Self::bucket_idx(cap)
            && cap == bcap
            && self.pooled_bytes.saturating_add(bcap) <= DS_PREFETCH_POOL_MAX_BYTES
        {
            v.clear();
            self.buckets[bidx].push(v);
            self.pooled_bytes += bcap;
        }
    }
}

static PREFETCH_POOL: OnceLock<Mutex<PrefetchBufPool>> = OnceLock::new();
static DS_PREFETCH_INFLIGHT_BYTES: AtomicU64 = AtomicU64::new(0);
static DS_IO_BACKPRESSURED: AtomicBool = AtomicBool::new(false);

#[inline]
fn prefetch_buf_pool() -> &'static Mutex<PrefetchBufPool> {
    PREFETCH_POOL.get_or_init(|| Mutex::new(PrefetchBufPool::new()))
}

struct PooledPrefetchBuf {
    buf: Vec<u8>,
    accounted_bytes: u64,
}

impl PooledPrefetchBuf {
    #[inline]
    fn new(buf: Vec<u8>, accounted_bytes: u64) -> Self {
        Self {
            buf,
            accounted_bytes,
        }
    }
}

impl Drop for PooledPrefetchBuf {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        if buf.capacity() > 0 {
            prefetch_buf_pool().lock().release(buf);
        }
        if self.accounted_bytes > 0 {
            let prev = DS_PREFETCH_INFLIGHT_BYTES.fetch_sub(self.accounted_bytes, Ordering::SeqCst);
            let now = prev.saturating_sub(self.accounted_bytes);
            if now < DS_IO_RESUME_PREFETCH_BYTES
                && DS_IO_BACKPRESSURED.swap(false, Ordering::SeqCst)
                && let Some(sched) = SCHED_GLOBAL.get()
            {
                sched.wake_io_direct();
            }
        }
    }
}

enum PrefetchedData {
    None,
    Buf {
        buf: Arc<PooledPrefetchBuf>,
        rel_off: usize,
        src_len: usize,
        disk_us_share: u64,
        is_ttpf: bool,
        is_strict_pc_v2: bool,
        allows_zstd: bool,
    },
    Err {
        hr: HRESULT,
        disk_us_share: u64,
        is_ttpf: bool,
    },
}

struct ReadyWork {
    lane_id: u64,
    seq: u64,
    sub_req: SubmittedRead,
    prefetched: PrefetchedData,
    _disk_guard: Option<DsDiskGuard>,
}
unsafe impl Send for ReadyWork {}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    ready: [VecDeque<ReadyWork>; 3],
    ready_count: usize,
    next_id: u64,
    next_seq: u64,
    active_workers: usize,
    sync_waiters: usize,
    push_waiters: usize,
    closing_waiters: usize,
    queued_reads: usize,
    queued_bytes: u64,
    burst_active: bool,
    burst_hold_until: Option<Instant>,
    io_needs_wake: bool,
}

impl Lanes {
    #[inline]
    fn refresh_burst(&mut self) -> bool {
        let now = Instant::now();
        let (next, hold) = ds_burst_next_state_with_hold(
            self.burst_active,
            self.queued_reads,
            self.queued_bytes,
            now,
            self.burst_hold_until,
        );
        let entered = !self.burst_active && next;
        self.burst_active = next;
        self.burst_hold_until = hold;
        entered
    }

    #[inline]
    fn has_finished_waiters(&self) -> bool {
        self.sync_waiters > 0 || self.push_waiters > 0 || self.closing_waiters > 0
    }

    #[inline]
    fn push_ready(&mut self, class: usize, item: ReadyWork) {
        let idx = class.min(2);
        self.ready[idx].push_back(item);
        self.ready_count += 1;
    }

    #[inline]
    fn pop_ready(&mut self) -> Option<ReadyWork> {
        for idx in (0..3).rev() {
            if let Some(item) = self.ready[idx].pop_front() {
                self.ready_count = self.ready_count.saturating_sub(1);
                return Some(item);
            }
        }
        None
    }
}

struct IocpHandle(*mut c_void);
unsafe impl Send for IocpHandle {}
unsafe impl Sync for IocpHandle {}

struct Scheduler {
    lanes: Mutex<Lanes>,
    work: Condvar,
    finished: Condvar,
    iocp: IocpHandle,
    total_workers: usize,
    logical_cpus: usize,
}

impl Scheduler {
    #[inline]
    fn wake_io_direct(&self) {
        if !self.iocp.0.is_null() {
            unsafe {
                let _ = PostQueuedCompletionStatus(
                    self.iocp.0,
                    0,
                    IOCP_WAKE_KEY,
                    std::ptr::null_mut(),
                );
            }
        }
    }
}

static SCHED_GLOBAL: OnceLock<Scheduler> = OnceLock::new();
static DS_ACTIVE_3D: AtomicBool = AtomicBool::new(false);

// =============================================================================
// Default-OFF Streaming Queue/Latency Diagnostic (`GTA6_DIAG_DS_STREAM=1`)
// Zero overhead when OFF (single relaxed AtomicU8 load).
// =============================================================================
static DIAG_DS_STREAM_STATE: AtomicU8 = AtomicU8::new(0); // 0=uninit, 1=off, 2=on

#[cold]
#[inline(never)]
fn init_diag_ds_stream() -> bool {
    let on = std::env::var("GTA6_DIAG_DS_STREAM")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"));
    DIAG_DS_STREAM_STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    on
}

#[inline(always)]
fn diag_ds_stream_enabled() -> bool {
    match DIAG_DS_STREAM_STATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => init_diag_ds_stream(),
    }
}

struct DsStreamDiagWindow {
    t0: Instant,
    reqs: u64,
    z_reqs: u64,
    z_rfc1950: u64,
    z_zstd: u64,
    z_raw_fb: u64,
    u_reqs: u64,
    page_reqs: u64,
    ttpf_reqs: u64,
    rpf_reqs: u64,
    mem_reqs: u64,
    disk_bytes: u64,
    dec_bytes: u64,
    zstd_dec_bytes: u64,
    raw_bytes: u64,
    q_wait_us_sum: u64,
    q_wait_us_max: u64,
    disk_us_sum: u64,
    disk_us_max: u64,
    zlib_us_sum: u64,
    zlib_us_max: u64,
    zstd_us_sum: u64,
    page_us_sum: u64,
    page_us_max: u64,
    e2e_us_sum: u64,
    e2e_us_max: u64,
    q_depth_peak: u64,
    q_bytes_peak: u64,
    lanes_active_peak: u64,
    starve_age_us_peak: u64,
    push_blk_cnt: u64,
    push_blk_us: u64,
    io_irps: u64,
    io_sync_hits: u64,
    io_coal_reqs: u64,
    io_qd_peak: u64,
}

impl DsStreamDiagWindow {
    fn new() -> Self {
        Self {
            t0: Instant::now(),
            reqs: 0,
            z_reqs: 0,
            z_rfc1950: 0,
            z_zstd: 0,
            z_raw_fb: 0,
            u_reqs: 0,
            page_reqs: 0,
            ttpf_reqs: 0,
            rpf_reqs: 0,
            mem_reqs: 0,
            disk_bytes: 0,
            dec_bytes: 0,
            zstd_dec_bytes: 0,
            raw_bytes: 0,
            q_wait_us_sum: 0,
            q_wait_us_max: 0,
            disk_us_sum: 0,
            disk_us_max: 0,
            zlib_us_sum: 0,
            zlib_us_max: 0,
            zstd_us_sum: 0,
            page_us_sum: 0,
            page_us_max: 0,
            e2e_us_sum: 0,
            e2e_us_max: 0,
            q_depth_peak: 0,
            q_bytes_peak: 0,
            lanes_active_peak: 0,
            starve_age_us_peak: 0,
            push_blk_cnt: 0,
            push_blk_us: 0,
            io_irps: 0,
            io_sync_hits: 0,
            io_coal_reqs: 0,
            io_qd_peak: 0,
        }
    }
}

#[derive(Default)]
struct ReqDiagSample {
    is_zlib: bool,
    rfc1950_ok: bool,
    zstd_ok: bool,
    raw_fb_ok: bool,
    is_page: bool,
    is_mem: bool,
    is_ttpf: bool,
    disk_bytes: u64,
    dec_bytes: u64,
    raw_bytes: u64,
    disk_us: u64,
    zlib_us: u64,
    page_us: u64,
}

static DIAG_DS_WIN: OnceLock<Mutex<DsStreamDiagWindow>> = OnceLock::new();

#[inline]
fn diag_ds_win() -> &'static Mutex<DsStreamDiagWindow> {
    DIAG_DS_WIN.get_or_init(|| Mutex::new(DsStreamDiagWindow::new()))
}

fn diag_ds_note_queue_snapshot(g: &Lanes, chosen_id: Option<u64>) {
    if !diag_ds_stream_enabled() {
        return;
    }
    let mut q_reads = 0u64;
    let mut q_bytes = 0u64;
    let mut active_lanes = 0u64;
    let mut max_other_age_us = 0u64;
    let now = Instant::now();
    for (&lid, lane) in &g.lanes {
        if !lane.reads.is_empty() {
            active_lanes += 1;
            q_reads += lane.reads.len() as u64;
            for (_, sr) in &lane.reads {
                q_bytes = q_bytes.saturating_add(sr.req.destination_size as u64);
            }
            if chosen_id.is_some_and(|cid| cid != lid)
                && let Some((_, front)) = lane.reads.front()
                && let Some(t_sub) = front.submitted_at
            {
                let age = now.saturating_duration_since(t_sub).as_micros() as u64;
                if age > max_other_age_us {
                    max_other_age_us = age;
                }
            }
        }
    }
    let mut w = diag_ds_win().lock();
    if q_reads > w.q_depth_peak {
        w.q_depth_peak = q_reads;
    }
    if q_bytes > w.q_bytes_peak {
        w.q_bytes_peak = q_bytes;
    }
    if active_lanes > w.lanes_active_peak {
        w.lanes_active_peak = active_lanes;
    }
    if max_other_age_us > w.starve_age_us_peak {
        w.starve_age_us_peak = max_other_age_us;
    }
}

fn diag_ds_note_push_block(us: u64) {
    if !diag_ds_stream_enabled() {
        return;
    }
    let mut w = diag_ds_win().lock();
    w.push_blk_cnt += 1;
    w.push_blk_us = w.push_blk_us.saturating_add(us);
}

fn diag_ds_note_io_irp(n_reqs: usize, sync_hit: bool, inflight_qd: usize) {
    if !diag_ds_stream_enabled() {
        return;
    }
    let mut w = diag_ds_win().lock();
    w.io_irps += 1;
    w.io_coal_reqs += n_reqs as u64;
    if sync_hit {
        w.io_sync_hits += 1;
    }
    if (inflight_qd as u64) > w.io_qd_peak {
        w.io_qd_peak = inflight_qd as u64;
    }
}

fn diag_ds_record_and_maybe_flush(
    sample: &ReqDiagSample,
    q_wait_us: u64,
    e2e_us: u64,
    cur_q_reads: u64,
    cur_running: usize,
    cur_cap: usize,
    total_workers: usize,
    sync_waiters: usize,
    burst_active: bool,
) {
    if !diag_ds_stream_enabled() {
        return;
    }
    let mut w = diag_ds_win().lock();
    w.reqs += 1;
    if sample.is_zlib {
        w.z_reqs += 1;
        if sample.rfc1950_ok {
            w.z_rfc1950 += 1;
        } else if sample.zstd_ok {
            w.z_zstd += 1;
        } else if sample.raw_fb_ok {
            w.z_raw_fb += 1;
        }
    } else {
        w.u_reqs += 1;
    }
    if sample.is_page {
        w.page_reqs += 1;
    }
    if sample.is_mem {
        w.mem_reqs += 1;
    } else if sample.is_ttpf {
        w.ttpf_reqs += 1;
    } else {
        w.rpf_reqs += 1;
    }
    w.disk_bytes += sample.disk_bytes;
    w.dec_bytes += sample.dec_bytes;
    if sample.zstd_ok {
        w.zstd_dec_bytes += sample.dec_bytes;
        w.zstd_us_sum += sample.zlib_us;
    }
    w.raw_bytes += sample.raw_bytes;
    w.q_wait_us_sum += q_wait_us;
    if q_wait_us > w.q_wait_us_max {
        w.q_wait_us_max = q_wait_us;
    }
    w.disk_us_sum += sample.disk_us;
    if sample.disk_us > w.disk_us_max {
        w.disk_us_max = sample.disk_us;
    }
    w.zlib_us_sum += sample.zlib_us;
    if sample.zlib_us > w.zlib_us_max {
        w.zlib_us_max = sample.zlib_us;
    }
    w.page_us_sum += sample.page_us;
    if sample.page_us > w.page_us_max {
        w.page_us_max = sample.page_us;
    }
    w.e2e_us_sum += e2e_us;
    if e2e_us > w.e2e_us_max {
        w.e2e_us_max = e2e_us;
    }

    let dt_us = w.t0.elapsed().as_micros() as u64;
    if dt_us < 500_000 {
        return;
    }
    let snap = std::mem::replace(&mut *w, DsStreamDiagWindow::new());
    drop(w);

    if snap.reqs == 0 && cur_q_reads == 0 && cur_running == 0 {
        return;
    }
    let dt_s = (dt_us as f64) / 1_000_000.0;
    let dt_ms = (dt_us as f64) / 1000.0;
    let inv_n = if snap.reqs > 0 { 1.0 / (snap.reqs as f64) } else { 0.0 };
    let inv_z = if snap.z_reqs > 0 { 1.0 / (snap.z_reqs as f64) } else { 0.0 };
    let inv_pg = if snap.page_reqs > 0 { 1.0 / (snap.page_reqs as f64) } else { 0.0 };
    let disk_mb = (snap.disk_bytes as f64) / (1024.0 * 1024.0);
    let dec_mb = (snap.dec_bytes as f64) / (1024.0 * 1024.0);
    let raw_mb = (snap.raw_bytes as f64) / (1024.0 * 1024.0);
    let total_wrk_ms = (snap.disk_us_sum + snap.zlib_us_sum + snap.page_us_sum) as f64 / 1000.0;
    let util = if dt_ms > 0.0 { total_wrk_ms / dt_ms } else { 0.0 };
    let active_3d = u8::from(DS_ACTIVE_3D.load(Ordering::Relaxed));
    let burst_u8 = u8::from(burst_active);
    let coal_ratio = if snap.io_irps > 0 {
        (snap.io_coal_reqs as f64) / (snap.io_irps as f64)
    } else {
        1.0
    };
    let zstd_mb = (snap.zstd_dec_bytes as f64) / (1024.0 * 1024.0);
    let zstd_ms = (snap.zstd_us_sum as f64) / 1000.0;
    let rfc_mb = dec_mb - zstd_mb;
    let rfc_ms = ((snap.zlib_us_sum.saturating_sub(snap.zstd_us_sum)) as f64) / 1000.0;
    pc_log!(
        "[DS_STREAM] dt={dt_ms:.0}ms 3d={active_3d} burst={burst_u8} cap={cur_cap}/{total_workers} run={cur_running} sw={sync_waiters} q_cur={cur_q_reads} q_pk={}({:.1}M) lanes_pk={} starve_pk={:.1}ms | reqs={}(z={}[rfc={},zstd={},rawfb={}],u={},pg={},ttpf={},rpf={},mem={}) | disk={disk_mb:.1}M({:.1}MB/s) dec={dec_mb:.1}M({:.1}MB/s) raw={raw_mb:.1}M util={util:.2}x | q_wait={:.2}/{:.1}ms disk={:.2}/{:.1}ms({:.0}ms) zlib={:.2}/{:.1}ms({:.0}ms) zstd_split=({zstd_mb:.1}M/{zstd_ms:.1}ms,rfc={rfc_mb:.1}M/{rfc_ms:.1}ms) page={:.2}/{:.1}ms({:.0}ms) e2e={:.2}/{:.1}ms | push_blk={}/{:.1}ms | io=(irps={},coal={coal_ratio:.2}x,sync={},qd_pk={})",
        snap.q_depth_peak,
        (snap.q_bytes_peak as f64) / (1024.0 * 1024.0),
        snap.lanes_active_peak,
        (snap.starve_age_us_peak as f64) / 1000.0,
        snap.reqs,
        snap.z_reqs,
        snap.z_rfc1950,
        snap.z_zstd,
        snap.z_raw_fb,
        snap.u_reqs,
        snap.page_reqs,
        snap.ttpf_reqs,
        snap.rpf_reqs,
        snap.mem_reqs,
        disk_mb / dt_s,
        dec_mb / dt_s,
        (snap.q_wait_us_sum as f64) * inv_n / 1000.0,
        (snap.q_wait_us_max as f64) / 1000.0,
        (snap.disk_us_sum as f64) * inv_n / 1000.0,
        (snap.disk_us_max as f64) / 1000.0,
        (snap.disk_us_sum as f64) / 1000.0,
        (snap.zlib_us_sum as f64) * inv_z / 1000.0,
        (snap.zlib_us_max as f64) / 1000.0,
        (snap.zlib_us_sum as f64) / 1000.0,
        (snap.page_us_sum as f64) * inv_pg / 1000.0,
        (snap.page_us_max as f64) / 1000.0,
        (snap.page_us_sum as f64) / 1000.0,
        (snap.e2e_us_sum as f64) * inv_n / 1000.0,
        (snap.e2e_us_max as f64) / 1000.0,
        snap.push_blk_cnt,
        (snap.push_blk_us as f64) / 1000.0,
        snap.io_irps,
        snap.io_sync_hits,
        snap.io_qd_peak,
    );
}

/// Pure worker pool sizing for background `pc-dstorage` threads pinned to `bg_worker_affinity_mask()`
/// (which excludes Core 0 SMT pair `0x0003` and the `TIME_CRITICAL` audio core on `>= 8T` CPUs):
/// - `<= 4T`: `logical_cpus.clamp(2, 4)`
/// - `5..=8T`: `4` workers
/// - `9..=12T` (e.g. 6C/12T Ryzen 5 5600XT, 9 bg-isolated threads): `6` workers
/// - `> 12T` (e.g. 8C/16T+, >= 13 bg-isolated threads): `8` workers
#[inline]
pub(crate) fn ds_pool_worker_count(logical_cpus: usize) -> usize {
    if logical_cpus <= 4 {
        logical_cpus.clamp(2, 4)
    } else if logical_cpus <= 8 {
        4
    } else if logical_cpus <= 12 {
        6
    } else {
        8
    }
}

/// Optional default-OFF diagnostic override (`GTA6_DIAG_DS_3D_WORKERS=1..8`) for A/B testing
/// active-3D background decompression concurrency without recompiling.
#[inline]
fn diag_ds_3d_workers_override() -> Option<usize> {
    static OVR: OnceLock<Option<usize>> = OnceLock::new();
    *OVR.get_or_init(|| {
        std::env::var("GTA6_DIAG_DS_3D_WORKERS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&v| (1..=8).contains(&v))
    })
}

/// Pure concurrency policy for background `pc-dstorage` workers:
/// - During boot, loading screens, black-screen transitions (`!active_3d`), synchronous waits, or
///   heavy streaming backlogs (`burst_active`, e.g. cutscene camera cuts / multi-km warps / MLO
///   interior loads with `>= 64` queued reads or `>= 8 MiB` queued): unlocks all `total_workers`
///   (`6` on 12T, `8` on 16T+) for full overlapped NVMe QD + parallel AVX2 inflate.
/// - During steady-state live 3D gameplay (`active_3d && !burst_active`): bounds concurrency to
///   `2` on `<= 12T` CPUs and `3` on `> 12T` CPUs at `BELOW_NORMAL` to protect `1% low` frame times.
#[inline]
pub(crate) fn max_active_ds_workers_eval(
    total_workers: usize,
    logical_cpus: usize,
    active_3d: bool,
    burst_active: bool,
    diag_override: Option<usize>,
) -> usize {
    let total = total_workers.max(1);
    if !active_3d {
        return total;
    }
    if let Some(ovr) = diag_override {
        return ovr.clamp(1, total);
    }
    if burst_active {
        return total;
    }
    let cap = if logical_cpus <= 12 { 2 } else { 3 };
    cap.min(total).max(1)
}

#[inline]
fn current_active_worker_cap(
    total_workers: usize,
    logical_cpus: usize,
    sync_waiters: usize,
    burst_active: bool,
) -> usize {
    if sync_waiters > 0 {
        return total_workers.max(1);
    }
    max_active_ds_workers_eval(
        total_workers,
        logical_cpus,
        DS_ACTIVE_3D.load(Ordering::Acquire),
        burst_active,
        diag_ds_3d_workers_override(),
    )
}

/// Notified by `snap_native.dll` on active-3D state edges (`true` when `draws_per_frame >= 100`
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

#[inline]
pub(crate) fn is_streaming_3d_active() -> bool {
    DS_ACTIVE_3D.load(Ordering::Acquire)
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
    let sched = SCHED_GLOBAL.get_or_init(|| {
        let logical_cpus = std::thread::available_parallelism().map_or(8, |n| n.get());
        let total_workers = ds_pool_worker_count(logical_cpus);
        let iocp = unsafe {
            CreateIoCompletionPort(INVALID_HANDLE_VALUE_PTR, std::ptr::null_mut(), 0, 1)
        };
        Scheduler {
            lanes: Mutex::new(Lanes {
                lanes: HashMap::new(),
                ready: [VecDeque::new(), VecDeque::new(), VecDeque::new()],
                ready_count: 0,
                next_id: 1,
                next_seq: 1,
                active_workers: 0,
                sync_waiters: 0,
                push_waiters: 0,
                closing_waiters: 0,
                queued_reads: 0,
                queued_bytes: 0,
                burst_active: false,
                burst_hold_until: None,
                io_needs_wake: false,
            }),
            work: Condvar::new(),
            finished: Condvar::new(),
            iocp: IocpHandle(iocp),
            total_workers,
            logical_cpus,
        }
    });
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let logical_cpus = sched.logical_cpus;
        let workers = sched.total_workers;
        let steady_3d_cap = max_active_ds_workers_eval(
            workers,
            logical_cpus,
            true,
            false,
            diag_ds_3d_workers_override(),
        );
        let burst_3d_cap = max_active_ds_workers_eval(
            workers,
            logical_cpus,
            true,
            true,
            diag_ds_3d_workers_override(),
        );
        let has_iocp = !sched.iocp.0.is_null();
        if has_iocp {
            let _ = std::thread::Builder::new()
                .name("pc-dstorage-io".into())
                .spawn(move || io_feeder_loop(sched));
        }
        for i in 0..workers {
            let _ = std::thread::Builder::new()
                .name(format!("pc-dstorage-{i}"))
                .spawn(move || worker_loop(sched, workers, logical_cpus));
        }
        pc_log!(
            "DStorage PC 2-stage pipeline started (iocp={has_iocp}, qd={DS_IO_STEADY_3D_IRPS}/{DS_IO_MAX_INFLIGHT_IRPS}, coalesce<={}K/gap<={}K/max={}, inflate_workers={workers}, 3D steady={steady_3d_cap}/{workers} burst={burst_3d_cap}/{workers} enter={DS_BURST_HOLD_ENTER_READS}r/{}M hold={DS_BURST_HOLD_MS}ms, logical_cpus={logical_cpus}, bg-core-isolated, ZERO BCPack)",
            DS_COALESCE_MAX_BYTES / 1024,
            DS_COALESCE_MAX_GAP / 1024,
            DS_COALESCE_MAX_REQS,
            DS_BURST_HOLD_ENTER_BYTES / (1024 * 1024)
        );
    });
    Some(sched)
}

/// Reusable per-thread scratch buffers, Win32 overlapped I/O event, and `zlib_rs::Inflate` state
/// eliminating per-request `vec![0u8; n]` and 42 KiB `zlib` state alloc/zero/free contention
/// during multi-thousand-request city streaming bursts. Oversized buffers (> 4 MiB) are trimmed
/// back to `DS_SCRATCH_KEEP_CAP` immediately after the request completes.
const DS_SCRATCH_KEEP_CAP: usize = 4 * 1024 * 1024;

struct WorkerScratch {
    comp_buf: Vec<u8>,
    page_buf: Vec<u8>,
    inflater: Option<zlib_rs::Inflate>,
    zstd_dctx: Option<zstd_safe::DCtx<'static>>,
    io_event: *mut c_void,
}

impl WorkerScratch {
    const fn new() -> Self {
        Self {
            comp_buf: Vec::new(),
            page_buf: Vec::new(),
            inflater: None,
            zstd_dctx: None,
            io_event: std::ptr::null_mut(),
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
    fn ensure_io_event(slot: &mut *mut c_void) -> Result<*mut c_void, HRESULT> {
        if slot.is_null() {
            let ev = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
            if ev.is_null() {
                return Err(E_OUTOFMEMORY);
            }
            *slot = ev;
        }
        Ok(*slot)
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

impl Drop for WorkerScratch {
    fn drop(&mut self) {
        if !self.io_event.is_null() {
            unsafe {
                let _ = CloseHandle(self.io_event);
            }
            self.io_event = std::ptr::null_mut();
        }
    }
}

/// Inflates `src` into `dst` using a reusable `zlib_rs::Inflate` instance (ZERO per-call heap
/// allocation and ZERO 32 KiB sliding-window zeroing). Returns `Ok(out_len)` on `StreamEnd`,
/// matching `zlib_rs::decompress_slice` (`uncompress2`) semantics including trailing padding bytes.
#[inline]
fn inflate_exact_reused(
    inf: &mut zlib_rs::Inflate,
    dst: &mut [u8],
    src: &[u8],
    zlib_header: bool,
) -> Result<usize, zlib_rs::InflateError> {
    inf.reset(zlib_header);
    let mut in_pos = 0usize;
    let mut out_pos = 0usize;
    loop {
        match inf.decompress(&src[in_pos..], &mut dst[out_pos..], zlib_rs::InflateFlush::NoFlush) {
            Ok(zlib_rs::Status::StreamEnd) => {
                return Ok(inf.total_out() as usize);
            }
            Ok(zlib_rs::Status::Ok) => {
                let new_in = inf.total_in() as usize;
                let new_out = inf.total_out() as usize;
                if new_in == in_pos && new_out == out_pos {
                    return Err(zlib_rs::InflateError::DataError);
                }
                in_pos = new_in;
                out_pos = new_out;
            }
            Ok(zlib_rs::Status::BufError) => {
                return Err(zlib_rs::InflateError::DataError);
            }
            Err(e) => return Err(e),
        }
    }
}

std::thread_local! {
    static IS_DS_BG_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static WORKER_SCRATCH: RefCell<WorkerScratch> = const { RefCell::new(WorkerScratch::new()) };
}

struct IrpSubItem {
    lane_id: u64,
    lane_class: usize,
    seq: u64,
    sub_req: SubmittedRead,
    rel_off: usize,
    read_len: usize,
    is_ttpf: bool,
    is_strict_pc_v2: bool,
    allows_zstd: bool,
    disk_guard: Option<DsDiskGuard>,
}

/// Pinned heap-allocated overlapped I/O request block for Stage 1 Win32 IOCP.
/// `ov` MUST remain the first field (`#[repr(C)]`) so `OVERLAPPED_ENTRY.overlapped` maps directly
/// back to `*mut IoIrp`. Recycled locally in `io_feeder_loop` (`free_irps`) for zero per-IRP allocs.
#[repr(C)]
struct IoIrp {
    ov: WinOverlapped,
    file_handle: *mut c_void,
    skip_on_success: bool,
    direct_uncomp: bool,
    base_offset: u64,
    total_len: usize,
    done_len: usize,
    started_at: Option<Instant>,
    dst_ptr: *mut u8,
    buf: Option<Vec<u8>>,
    accounted_bytes: u64,
    items: Vec<IrpSubItem>,
}

const _: () = assert!(std::mem::offset_of!(IoIrp, ov) == 0);

impl IoIrp {
    fn new() -> Box<Self> {
        Box::new(Self {
            ov: WinOverlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            },
            file_handle: std::ptr::null_mut(),
            skip_on_success: false,
            direct_uncomp: false,
            base_offset: 0,
            total_len: 0,
            done_len: 0,
            started_at: None,
            dst_ptr: std::ptr::null_mut(),
            buf: None,
            accounted_bytes: 0,
            items: Vec::with_capacity(DS_COALESCE_MAX_REQS),
        })
    }

    #[inline]
    fn arm_next_read(&mut self) -> (u32, *mut c_void) {
        let off = self.base_offset.wrapping_add(self.done_len as u64);
        self.ov = WinOverlapped {
            internal: 0,
            internal_high: 0,
            offset: off as u32,
            offset_high: (off >> 32) as u32,
            h_event: std::ptr::null_mut(),
        };
        let rem = (self.total_len - self.done_len).min(0x4000_0000) as u32;
        let ptr = unsafe { self.dst_ptr.add(self.done_len) }.cast::<c_void>();
        (rem, ptr)
    }
}

enum IrpSubmitOutcome {
    Pending,
    Done(Result<(), HRESULT>, bool), // (result, was_sync_hit)
}

fn submit_or_continue_irp(irp: &mut Box<IoIrp>, initial_sync_possible: bool) -> IrpSubmitOutcome {
    let mut sync_hit = initial_sync_possible;
    loop {
        if irp.done_len >= irp.total_len {
            return IrpSubmitOutcome::Done(Ok(()), sync_hit);
        }
        let (to_read, ptr) = irp.arm_next_read();
        let mut nread: u32 = 0;
        let ok = unsafe {
            ReadFile(
                irp.file_handle,
                ptr,
                to_read,
                &mut nread,
                &mut irp.ov as *mut WinOverlapped,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(0) as u32;
            if err == WIN32_ERROR_IO_PENDING {
                return IrpSubmitOutcome::Pending;
            }
            if err == WIN32_ERROR_HANDLE_EOF {
                return IrpSubmitOutcome::Done(Err(ERROR_HANDLE_EOF_HR), false);
            }
            return IrpSubmitOutcome::Done(Err((0x8007_0000 | (err & 0xFFFF)) as i32), false);
        }
        if !irp.skip_on_success {
            // Kernel will still deliver a completion packet to the IOCP.
            return IrpSubmitOutcome::Pending;
        }
        if nread == 0 && irp.ov.internal_high > 0 {
            nread = irp.ov.internal_high as u32;
        }
        if nread == 0 {
            return IrpSubmitOutcome::Done(Err(ERROR_HANDLE_EOF_HR), sync_hit);
        }
        irp.done_len = irp.done_len.saturating_add(nread as usize).min(irp.total_len);
        if irp.done_len >= irp.total_len {
            return IrpSubmitOutcome::Done(Ok(()), sync_hit);
        }
        sync_hit = false;
    }
}

fn finalize_irp(
    sched: &'static Scheduler,
    irp: &mut Box<IoIrp>,
    res: Result<(), HRESULT>,
    sync_hit: bool,
    inflight_qd_before: usize,
) {
    let n_items = irp.items.len().max(1);
    let irp_us = irp
        .started_at
        .map_or(0, |t0| t0.elapsed().as_micros() as u64);
    let total_b = irp.total_len as u64;
    if res.is_ok() {
        DS_DISK_COMPLETED_REQS.fetch_add(n_items as u64, Ordering::Relaxed);
        DS_DISK_READ_BYTES.fetch_add(total_b, Ordering::Relaxed);
        if crate::pc_platform::stutter_log_enabled() {
            crate::pc_platform::native_note_platform_io(10, total_b, irp_us);
        }
    }
    if diag_ds_stream_enabled() {
        diag_ds_note_io_irp(n_items, sync_hit, inflight_qd_before.max(1));
    }

    if irp.direct_uncomp {
        // Single uncompressed direct-to-RAM read: complete right here with ZERO Stage 2 hop!
        let Some(mut item) = irp.items.pop() else {
            return;
        };
        let req = &item.sub_req.req;
        let dst_len = req.destination_size as u64;
        if res.is_ok() {
            DS_COMPLETED_REQS.fetch_add(1, Ordering::Relaxed);
            TOTAL_READ_BYTES.fetch_add(dst_len, Ordering::Relaxed);
            crate::pc_platform::native_note_dstorage_io();
        } else if let Err(hr) = res {
            static DS_ERR_LOG: AtomicU64 = AtomicU64::new(0);
            if DS_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 12 {
                pc_log!(
                    "WARN: DStorage direct request FAILED hr={:#x} opts={:#x} dst={:?} dst_sz={} src_sz={} off={:#x}",
                    hr as u32, req.options, req.destination, req.destination_size, req.source_size, req.offset
                );
            }
        }
        let diag_on = diag_ds_stream_enabled();
        let e2e_us = item
            .sub_req
            .submitted_at
            .map_or(0, |t_sub| t_sub.elapsed().as_micros() as u64);
        let q_wait_us = match (irp.started_at, item.sub_req.submitted_at) {
            (Some(ts), Some(t_sub)) => ts.saturating_duration_since(t_sub).as_micros() as u64,
            _ => 0,
        };
        let sample = diag_on.then(|| ReqDiagSample {
            is_zlib: false,
            rfc1950_ok: false, zstd_ok: false,
            raw_fb_ok: false,
            is_page: false,
            is_mem: false,
            is_ttpf: item.is_ttpf,
            disk_bytes: item.read_len as u64,
            dec_bytes: 0,
            raw_bytes: item.read_len as u64,
            disk_us: irp_us,
            zlib_us: 0,
            page_us: 0,
        });
        drop(item.disk_guard.take());
        let mut g = sched.lanes.lock();
        g.queued_reads = g.queued_reads.saturating_sub(1);
        g.queued_bytes = g.queued_bytes.saturating_sub(dst_len);
        let _ = g.refresh_burst();
        if let Some(lane) = g.lanes.get_mut(&item.lane_id) {
            lane.running.remove(&item.seq);
            if let Err(hr) = res {
                lane.failures.insert(item.seq, hr);
            }
            lane.flush();
        }
        if g.has_finished_waiters() {
            sched.finished.notify_all();
        }
        let diag_snap = sample.as_ref().map(|_| {
            let cap_now = current_active_worker_cap(
                sched.total_workers,
                sched.logical_cpus,
                g.sync_waiters,
                g.burst_active,
            );
            (
                g.queued_reads as u64,
                g.active_workers,
                cap_now,
                g.sync_waiters,
                g.burst_active,
            )
        });
        drop(g);
        if let (Some(s), Some((cur_q, cur_run, cap_now, sw_now, burst_now))) = (sample, diag_snap) {
            diag_ds_record_and_maybe_flush(
                &s,
                q_wait_us,
                e2e_us,
                cur_q,
                cur_run,
                cap_now,
                sched.total_workers,
                sw_now,
                burst_now,
            );
        }
        return;
    }

    let accounted = std::mem::take(&mut irp.accounted_bytes);
    let raw_buf = irp.buf.take();
    let per_item_disk_us = irp_us / (n_items as u64);

    match res {
        Ok(()) => {
            let buf_arc = Arc::new(PooledPrefetchBuf::new(
                raw_buf.unwrap_or_default(),
                accounted,
            ));
            let mut g = sched.lanes.lock();
            for item in irp.items.drain(..) {
                g.push_ready(
                    item.lane_class,
                    ReadyWork {
                        lane_id: item.lane_id,
                        seq: item.seq,
                        sub_req: item.sub_req,
                        prefetched: PrefetchedData::Buf {
                            buf: Arc::clone(&buf_arc),
                            rel_off: item.rel_off,
                            src_len: item.read_len,
                            disk_us_share: per_item_disk_us,
                            is_ttpf: item.is_ttpf,
                            is_strict_pc_v2: item.is_strict_pc_v2,
                            allows_zstd: item.allows_zstd,
                        },
                        _disk_guard: item.disk_guard,
                    },
                );
            }
            let cap = current_active_worker_cap(
                sched.total_workers,
                sched.logical_cpus,
                g.sync_waiters,
                g.burst_active,
            );
            if g.active_workers < cap {
                if n_items > 1 || g.ready_count > 1 {
                    sched.work.notify_all();
                } else {
                    sched.work.notify_one();
                }
            }
        }
        Err(hr) => {
            // Release pooled prefetch buffer & backpressure bytes immediately via RAII Drop.
            if let Some(b) = raw_buf {
                drop(PooledPrefetchBuf::new(b, accounted));
            }
            let mut g = sched.lanes.lock();
            for item in irp.items.drain(..) {
                g.push_ready(
                    item.lane_class,
                    ReadyWork {
                        lane_id: item.lane_id,
                        seq: item.seq,
                        sub_req: item.sub_req,
                        prefetched: PrefetchedData::Err {
                            hr,
                            disk_us_share: per_item_disk_us,
                            is_ttpf: item.is_ttpf,
                        },
                        _disk_guard: item.disk_guard,
                    },
                );
            }
            sched.work.notify_all();
        }
    }
}

/// Stage 1 dedicated Win32 IOCP async I/O feeder (`pc-dstorage-io`).
/// Keeps up to `DS_IO_MAX_INFLIGHT_IRPS` (32) overlapped `ReadFile` IRPs in flight on NVMe,
/// coalesces consecutive same-file contiguous/near-contiguous chunks (up to 256 KiB / 16 reqs),
/// and hands prefetched spans directly to Stage 2 parallel `zlib` inflate workers.
fn io_feeder_loop(sched: &'static Scheduler) {
    IS_DS_BG_WORKER.with(|c| c.set(true));
    let _ = crate::pc_audio::apply_bg_worker_affinity();
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    }
    let iocp = sched.iocp.0;
    let mut free_irps: Vec<Box<IoIrp>> = (0..DS_IO_MAX_INFLIGHT_IRPS)
        .map(|_| IoIrp::new())
        .collect();
    let mut inflight_irps: usize = 0;
    let mut entries = [WinOverlappedEntry {
        completion_key: 0,
        overlapped: std::ptr::null_mut(),
        internal: 0,
        bytes_transferred: 0,
    }; DS_IO_MAX_INFLIGHT_IRPS];

    loop {
        // 1. Fill NVMe queue up to adaptive QD cap (12 in quiet steady 3D, 32 in warp/burst/sync)
        //    within the bounded 24 MiB prefetch RAM budget.
        let mut backpressured = false;
        while inflight_irps < DS_IO_MAX_INFLIGHT_IRPS {
            if DS_PREFETCH_INFLIGHT_BYTES.load(Ordering::Acquire) >= DS_IO_MAX_PREFETCH_BYTES {
                backpressured = true;
                break;
            }
            enum PopAction {
                Empty,
                BypassReady,
                DiskIrp(Box<IoIrp>),
            }

            let action = {
                let mut g = sched.lanes.lock();
                g.io_needs_wake = false;
                let qd_cap = ds_io_qd_cap_eval(
                    DS_ACTIVE_3D.load(Ordering::Acquire),
                    g.burst_active,
                    g.sync_waiters,
                );
                if inflight_irps >= qd_cap {
                    PopAction::Empty
                } else {
                let chosen_id = pick_next_lane_id_from_iter(
                    g.lanes
                        .iter()
                        .map(|(&id, l)| (id, l.class, l.reads.front().map(|&(s, _)| s))),
                );
                match chosen_id {
                    None => {
                        // Always arm wake so newly submitted reads immediately fill remaining NVMe
                        // QD slots instead of waiting behind an in-flight IRP.
                        g.io_needs_wake = true;
                        PopAction::Empty
                    }
                    Some(id) => {
                        if diag_ds_stream_enabled() {
                            diag_ds_note_queue_snapshot(&g, Some(id));
                        }
                        let (lane_class, first_status_seq, first_peek) = {
                            let lane = g.lanes.get(&id).unwrap();
                            let fss = lane.statuses.front().map(|&(s, _)| s);
                            let fp = lane.reads.front().map(|&(s, ref sr)| (s, sr.req));
                            (lane.class, fss, fp)
                        };
                        let Some((seq0, r0)) = first_peek else {
                            continue;
                        };
                        let is_mem0 = (r0.options & OPT_MEM_SRC) != 0;
                        let is_bcpack0 = (r0.options & OPT_BCPACK_MASK) != 0;
                        let is_zlib0 = (r0.options & OPT_ZLIB) != 0;
                        let is_page0 = (r0.options & OPT_PAGE_DEST) != 0;
                        let read_len0 = if is_zlib0 {
                            r0.source_size as usize
                        } else {
                            (r0.destination_size as usize).min(r0.source_size as usize)
                        };
                        let can_disk0 = !is_mem0
                            && !is_bcpack0
                            && !r0.source.is_null()
                            && !r0.destination.is_null()
                            && r0.destination_size > 0
                            && read_len0 > 0;
                        if !can_disk0 {
                            let (seq, sr) = g.lanes.get_mut(&id).unwrap().reads.pop_front().unwrap();
                            g.lanes.get_mut(&id).unwrap().running.insert(seq);
                            g.push_ready(
                                lane_class,
                                ReadyWork {
                                    lane_id: id,
                                    seq,
                                    sub_req: sr,
                                    prefetched: PrefetchedData::None,
                                    _disk_guard: None,
                                },
                            );
                            let cap = current_active_worker_cap(
                                sched.total_workers,
                                sched.logical_cpus,
                                g.sync_waiters,
                                g.burst_active,
                            );
                            if g.active_workers < cap {
                                sched.work.notify_one();
                            }
                            PopAction::BypassReady
                        } else {
                            let ds_file0 = unsafe { &*(r0.source.cast::<DsFile>()) };
                            let mapped0 = ds_file0.backing.map_single_span(r0.offset, read_len0);
                            let iocp_st = mapped0
                                .map(|(h, _)| h.ensure_iocp(iocp))
                                .unwrap_or(IOCP_STATE_SYNC_ONLY);
                            if iocp_st == IOCP_STATE_SYNC_ONLY {
                                let (seq, sr) =
                                    g.lanes.get_mut(&id).unwrap().reads.pop_front().unwrap();
                                g.lanes.get_mut(&id).unwrap().running.insert(seq);
                                g.push_ready(
                                    lane_class,
                                    ReadyWork {
                                        lane_id: id,
                                        seq,
                                        sub_req: sr,
                                        prefetched: PrefetchedData::None,
                                        _disk_guard: None,
                                    },
                                );
                                sched.work.notify_one();
                                PopAction::BypassReady
                            } else {
                                let (phys_h0, phys_off0) = mapped0.unwrap();
                                let (is_ttpf0, is_v2_0, allows_zstd0, v2_err0) = match ds_file0.ttpf {
                                    DsTtpfFormat::NotTtpf => (false, false, false, Ok(())),
                                    DsTtpfFormat::LegacyV1_0x50 => (true, false, false, Ok(())),
                                    DsTtpfFormat::PcNativeV2 { ref pack, .. } => (
                                        true,
                                        true,
                                        pack.allows_zstd,
                                        validate_ds_request_on_v2(
                                            pack,
                                            r0.offset,
                                            r0.source_size as usize,
                                            r0.destination_size as usize,
                                            r0.options,
                                        ),
                                    ),
                                };
                                if let Err(hr) = v2_err0 {
                                    let (seq, sr) =
                                        g.lanes.get_mut(&id).unwrap().reads.pop_front().unwrap();
                                    g.lanes.get_mut(&id).unwrap().running.insert(seq);
                                    g.push_ready(
                                        lane_class,
                                        ReadyWork {
                                            lane_id: id,
                                            seq,
                                            sub_req: sr,
                                            prefetched: PrefetchedData::Err {
                                                hr,
                                                disk_us_share: 0,
                                                is_ttpf: true,
                                            },
                                            _disk_guard: None,
                                        },
                                    );
                                    sched.work.notify_one();
                                    PopAction::BypassReady
                                } else {
                                    let mut irp =
                                        free_irps.pop().unwrap_or_else(IoIrp::new);
                                    irp.items.clear();
                                    irp.file_handle = phys_h0.raw();
                                    irp.skip_on_success = iocp_st == IOCP_STATE_SKIP_ON_SUCCESS;
                                    irp.base_offset = phys_off0;
                                    irp.done_len = 0;

                                    let lane = g.lanes.get_mut(&id).unwrap();
                                    let (s0, sr0) = lane.reads.pop_front().unwrap();
                                    debug_assert_eq!(s0, seq0);
                                    lane.running.insert(s0);
                                    let mut group_end = phys_off0.saturating_add(read_len0 as u64);
                                    irp.items.push(IrpSubItem {
                                        lane_id: id,
                                        lane_class,
                                        seq: s0,
                                        sub_req: sr0,
                                        rel_off: 0,
                                        read_len: read_len0,
                                        is_ttpf: is_ttpf0,
                                        is_strict_pc_v2: is_v2_0,
                                        allows_zstd: allows_zstd0,
                                        disk_guard: Some(DsDiskGuard::enter()),
                                    });

                                    // Coalesce consecutive same-physical-handle contiguous/near-contiguous chunks
                                    // on this lane without crossing a lane Status barrier.
                                    let r0_can_coalesce = is_zlib0
                                        || is_page0
                                        || (read_len0 as u64) <= DS_COALESCE_UNCOMP_MAX_BYTES;
                                    if r0_can_coalesce {
                                        let group_file = r0.source as usize;
                                        while let Some(&(next_seq, ref next_sr)) =
                                            lane.reads.front()
                                        {
                                            let nr = &next_sr.req;
                                            if (nr.source as usize) != group_file {
                                                break;
                                            }
                                            let n_mem = (nr.options & OPT_MEM_SRC) != 0;
                                            let n_bc = (nr.options & OPT_BCPACK_MASK) != 0;
                                            let n_z = (nr.options & OPT_ZLIB) != 0;
                                            let n_pg = (nr.options & OPT_PAGE_DEST) != 0;
                                            let n_len = if n_z {
                                                nr.source_size as usize
                                            } else {
                                                (nr.destination_size as usize)
                                                    .min(nr.source_size as usize)
                                            };
                                            let n_buf = !n_mem
                                                && !n_bc
                                                && !nr.destination.is_null()
                                                && nr.destination_size > 0
                                                && (n_z
                                                    || n_pg
                                                    || (n_len as u64)
                                                        <= DS_COALESCE_UNCOMP_MAX_BYTES);
                                            let Some((next_phys_h, next_phys_off)) =
                                                ds_file0.backing.map_single_span(nr.offset, n_len)
                                            else {
                                                break;
                                            };
                                            if next_phys_h.raw() != irp.file_handle {
                                                break;
                                            }
                                            if !can_coalesce_disk_read(
                                                group_file,
                                                irp.base_offset,
                                                group_end,
                                                irp.items.len(),
                                                nr.source as usize,
                                                next_phys_off,
                                                n_len as u64,
                                                n_buf,
                                                next_seq,
                                                first_status_seq,
                                            ) {
                                                break;
                                            }
                                            if let DsTtpfFormat::PcNativeV2 { ref pack, .. } =
                                                ds_file0.ttpf
                                            {
                                                if validate_ds_request_on_v2(
                                                    pack,
                                                    nr.offset,
                                                    nr.source_size as usize,
                                                    nr.destination_size as usize,
                                                    nr.options,
                                                )
                                                .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            let (ns, nsr) = lane.reads.pop_front().unwrap();
                                            lane.running.insert(ns);
                                            let rel_off = (next_phys_off - irp.base_offset) as usize;
                                            group_end = next_phys_off.saturating_add(n_len as u64);
                                            irp.items.push(IrpSubItem {
                                                lane_id: id,
                                                lane_class,
                                                seq: ns,
                                                sub_req: nsr,
                                                rel_off,
                                                read_len: n_len,
                                                is_ttpf: is_ttpf0,
                                                is_strict_pc_v2: is_v2_0,
                                                allows_zstd: allows_zstd0,
                                                disk_guard: Some(DsDiskGuard::enter()),
                                            });
                                        }
                                    }

                                    let span_len = (group_end - irp.base_offset) as usize;
                                    irp.total_len = span_len;
                                    irp.direct_uncomp =
                                        irp.items.len() == 1 && !is_zlib0 && !is_page0;
                                    PopAction::DiskIrp(irp)
                                }
                            }
                        }
                    }
                }
                }
            };

            match action {
                PopAction::Empty => break,
                PopAction::BypassReady => continue,
                PopAction::DiskIrp(mut irp) => {
                    if irp.direct_uncomp {
                        irp.buf = None;
                        irp.accounted_bytes = 0;
                        irp.dst_ptr = irp.items[0].sub_req.req.destination.cast::<u8>();
                    } else {
                        let span_len = irp.total_len;
                        let mut b = prefetch_buf_pool().lock().acquire(span_len);
                        irp.dst_ptr = b.as_mut_ptr();
                        irp.buf = Some(b);
                        irp.accounted_bytes = span_len as u64;
                        DS_PREFETCH_INFLIGHT_BYTES
                            .fetch_add(irp.accounted_bytes, Ordering::SeqCst);
                    }
                    irp.started_at = (diag_ds_stream_enabled()
                        || crate::pc_platform::stutter_log_enabled())
                    .then(Instant::now);

                    match submit_or_continue_irp(&mut irp, true) {
                        IrpSubmitOutcome::Pending => {
                            inflight_irps += 1;
                            // Leak Box pointer into kernel until IOCP delivers `lpOverlapped`.
                            let _raw = Box::into_raw(irp);
                        }
                        IrpSubmitOutcome::Done(res, sync_hit) => {
                            finalize_irp(sched, &mut irp, res, sync_hit, inflight_irps + 1);
                            if free_irps.len() < DS_IO_MAX_INFLIGHT_IRPS {
                                free_irps.push(irp);
                            }
                        }
                    }
                }
            }
        }

        // 2. If paused due to prefetch RAM backpressure, arm wake flag so Stage 2 releases resume
        //    Stage 1 immediately once prefetch bytes drop below `DS_IO_RESUME_PREFETCH_BYTES`.
        if backpressured {
            DS_IO_BACKPRESSURED.store(true, Ordering::SeqCst);
            if DS_PREFETCH_INFLIGHT_BYTES.load(Ordering::SeqCst) < DS_IO_MAX_PREFETCH_BYTES {
                DS_IO_BACKPRESSURED.store(false, Ordering::SeqCst);
                continue;
            }
        }

        // 3. Reap completed NVMe IRPs (batch up to 32 per syscall) or sleep until work/wake arrives.
        let mut removed: u32 = 0;
        let ok = unsafe {
            GetQueuedCompletionStatusEx(
                iocp,
                entries.as_mut_ptr(),
                entries.len() as u32,
                &mut removed,
                WIN32_INFINITE,
                0,
            )
        };
        if ok == 0 {
            std::thread::yield_now();
            continue;
        }
        let qd_snap = inflight_irps;
        for entry in &entries[..removed as usize] {
            if entry.completion_key != IOCP_IRP_KEY || entry.overlapped.is_null() {
                continue;
            }
            inflight_irps = inflight_irps.saturating_sub(1);
            let mut irp = unsafe { Box::from_raw(entry.overlapped.cast::<IoIrp>()) };
            let mut nread: u32 = 0;
            let got = unsafe { GetOverlappedResult(irp.file_handle, &irp.ov, &mut nread, 0) };
            let step_res = if got != 0 {
                if nread == 0 {
                    Err(ERROR_HANDLE_EOF_HR)
                } else {
                    irp.done_len = irp
                        .done_len
                        .saturating_add(nread as usize)
                        .min(irp.total_len);
                    Ok(())
                }
            } else {
                let err = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(0) as u32;
                if err == WIN32_ERROR_HANDLE_EOF {
                    Err(ERROR_HANDLE_EOF_HR)
                } else {
                    Err((0x8007_0000 | (err & 0xFFFF)) as i32)
                }
            };
            match step_res {
                Ok(()) if irp.done_len < irp.total_len => {
                    match submit_or_continue_irp(&mut irp, false) {
                        IrpSubmitOutcome::Pending => {
                            inflight_irps += 1;
                            let _raw = Box::into_raw(irp);
                        }
                        IrpSubmitOutcome::Done(res, _) => {
                            finalize_irp(sched, &mut irp, res, false, qd_snap);
                            if free_irps.len() < DS_IO_MAX_INFLIGHT_IRPS {
                                free_irps.push(irp);
                            }
                        }
                    }
                }
                Ok(()) => {
                    finalize_irp(sched, &mut irp, Ok(()), false, qd_snap);
                    if free_irps.len() < DS_IO_MAX_INFLIGHT_IRPS {
                        free_irps.push(irp);
                    }
                }
                Err(hr) => {
                    finalize_irp(sched, &mut irp, Err(hr), false, qd_snap);
                    if free_irps.len() < DS_IO_MAX_INFLIGHT_IRPS {
                        free_irps.push(irp);
                    }
                }
            }
        }
    }
}

fn worker_loop(sched: &'static Scheduler, total_workers: usize, logical_cpus: usize) {
    IS_DS_BG_WORKER.with(|c| c.set(true));
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let _ = crate::pc_audio::apply_bg_worker_affinity();
    let mut cur_prio_normal = false;
    let use_iocp = !sched.iocp.0.is_null();
    let mut g = sched.lanes.lock();
    loop {
        let cap = current_active_worker_cap(
            total_workers,
            logical_cpus,
            g.sync_waiters,
            g.burst_active,
        );
        if g.active_workers >= cap {
            if cur_prio_normal && DS_ACTIVE_3D.load(Ordering::Relaxed) && g.sync_waiters == 0 {
                drop(g);
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                cur_prio_normal = false;
                g = sched.lanes.lock();
                continue;
            }
            sched.work.wait(&mut g);
            continue;
        }

        let work_item = if use_iocp {
            g.pop_ready()
        } else {
            let chosen_id = pick_next_lane_id_from_iter(
                g.lanes
                    .iter()
                    .map(|(&id, l)| (id, l.class, l.reads.front().map(|&(s, _)| s))),
            );
            chosen_id.and_then(|id| {
                if diag_ds_stream_enabled() {
                    diag_ds_note_queue_snapshot(&g, Some(id));
                }
                g.lanes.get_mut(&id).and_then(|lane| {
                    lane.reads.pop_front().map(|(seq, sub_req)| {
                        lane.running.insert(seq);
                        ReadyWork {
                            lane_id: id,
                            seq,
                            sub_req,
                            prefetched: PrefetchedData::None,
                            _disk_guard: None,
                        }
                    })
                })
            })
        };

        let Some(item) = work_item else {
            if cur_prio_normal && DS_ACTIVE_3D.load(Ordering::Relaxed) && g.sync_waiters == 0 {
                drop(g);
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                cur_prio_normal = false;
                g = sched.lanes.lock();
                continue;
            }
            sched.work.wait(&mut g);
            continue;
        };

        let id = item.lane_id;
        let seq = item.seq;
        let sub_req = item.sub_req;
        let prefetched = item.prefetched;
        let disk_guard = item._disk_guard;

        g.queued_reads = g.queued_reads.saturating_sub(1);
        g.queued_bytes = g
            .queued_bytes
            .saturating_sub(sub_req.req.destination_size as u64);
        let _ = g.refresh_burst();
        g.active_workers += 1;
        // During active 3D keep Stage 2 inflate workers at BELOW_NORMAL even in burst mode so
        // bursting all 8 workers drains streaming backlogs on spare CPU cycles with ZERO preemption
        // of RAGE's NORMAL-priority main/render/REC_WRK threads.
        let want_normal = !DS_ACTIVE_3D.load(Ordering::Relaxed) || g.sync_waiters > 0;
        drop(g);

        if want_normal != cur_prio_normal {
            let prio = if want_normal {
                THREAD_PRIORITY_NORMAL
            } else {
                THREAD_PRIORITY_BELOW_NORMAL
            };
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), prio);
            }
            cur_prio_normal = want_normal;
        }

        let diag_on = diag_ds_stream_enabled();
        let t_start = diag_on.then(Instant::now);
        let q_wait_us = match (t_start, sub_req.submitted_at) {
            (Some(ts), Some(t_sub)) => ts.saturating_duration_since(t_sub).as_micros() as u64,
            _ => 0,
        };
        let mut diag_sample = if diag_on {
            Some(ReqDiagSample::default())
        } else {
            None
        };
        let res = execute_request_prefetched_diag(&sub_req, &prefetched, diag_sample.as_mut());
        // Drop prefetched Arc & disk_guard BEFORE taking the scheduler lock so backpressure
        // releases promptly and `DS_DISK_INFLIGHT_REQS` decrements before `lane.flush()`.
        drop(prefetched);
        drop(disk_guard);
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
        let e2e_us = sub_req
            .submitted_at
            .map_or(0, |t_sub| t_sub.elapsed().as_micros() as u64);

        g = sched.lanes.lock();
        g.active_workers = g.active_workers.saturating_sub(1);
        if let Some(lane) = g.lanes.get_mut(&id) {
            lane.running.remove(&seq);
            if let Err(hr) = res {
                lane.failures.insert(seq, hr);
            }
            lane.flush();
        }
        let next_cap = current_active_worker_cap(
            total_workers,
            logical_cpus,
            g.sync_waiters,
            g.burst_active,
        );
        let diag_snap = if diag_sample.is_some() {
            Some((
                g.queued_reads as u64,
                g.active_workers,
                next_cap,
                g.sync_waiters,
                g.burst_active,
            ))
        } else {
            None
        };
        if g.active_workers + 1 < next_cap && (if use_iocp { g.ready_count > 0 } else { g.queued_reads > 0 }) {
            sched.work.notify_one();
        }
        if g.has_finished_waiters() {
            sched.finished.notify_all();
        }
        if let (Some(sample), Some((cur_q, cur_run, cap_now, sw_now, burst_now))) =
            (diag_sample, diag_snap)
        {
            drop(g);
            diag_ds_record_and_maybe_flush(
                &sample,
                q_wait_us,
                e2e_us,
                cur_q,
                cur_run,
                cap_now,
                total_workers,
                sw_now,
                burst_now,
            );
            g = sched.lanes.lock();
        }
    }
}

fn read_exact_at_overlapped(
    handle: &OverlappedHandle,
    mut offset: u64,
    mut dst: &mut [u8],
    io_event: *mut c_void,
) -> Result<(), HRESULT> {
    let _disk_g = DsDiskGuard::enter();
    let total_b = dst.len() as u64;
    let t_rd = crate::pc_platform::stutter_log_enabled().then(Instant::now);
    while !dst.is_empty() {
        let to_read = dst.len().min(0x4000_0000) as u32;
        // Setting bit 0 of `h_event` is the documented Win32 mechanism preventing completion
        // posting to the handle's IOCP if this file handle is already IOCP-associated.
        let ov_event = ((io_event as usize) | 1) as *mut c_void;
        let mut ov = WinOverlapped {
            internal: 0,
            internal_high: 0,
            offset: offset as u32,
            offset_high: (offset >> 32) as u32,
            h_event: ov_event,
        };
        let mut nread: u32 = 0;
        let ok = unsafe {
            ReadFile(
                handle.raw(),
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
                let wait_ok = unsafe { GetOverlappedResult(handle.raw(), &ov, &mut nread, 1) };
                if wait_ok == 0 {
                    let werr = std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(0) as u32;
                    if werr == WIN32_ERROR_HANDLE_EOF {
                        return Err(ERROR_HANDLE_EOF_HR);
                    }
                    return Err((0x8007_0000 | (werr & 0xFFFF)) as i32);
                }
            } else if err == WIN32_ERROR_HANDLE_EOF {
                return Err(ERROR_HANDLE_EOF_HR);
            } else {
                return Err((0x8007_0000 | (err & 0xFFFF)) as i32);
            }
        } else if nread == 0 && ov.internal_high > 0 {
            nread = ov.internal_high as u32;
        }
        if nread == 0 {
            return Err(ERROR_HANDLE_EOF_HR);
        }
        let n = (nread as usize).min(dst.len());
        offset = offset.wrapping_add(n as u64);
        dst = &mut dst[n..];
    }
    DS_DISK_COMPLETED_REQS.fetch_add(1, Ordering::Relaxed);
    DS_DISK_READ_BYTES.fetch_add(total_b, Ordering::Relaxed);
    if let Some(t0) = t_rd {
        let kind = if IS_DS_BG_WORKER.with(|c| c.get()) { 10 } else { 0 };
        crate::pc_platform::native_note_platform_io(kind, total_b, t0.elapsed().as_micros() as u64);
    }
    Ok(())
}

fn read_exact_at_backing(
    backing: &DsBacking,
    mut virt_off: u64,
    mut dst: &mut [u8],
    io_event: *mut c_void,
) -> Result<(), HRESULT> {
    match backing {
        DsBacking::Single(h) => read_exact_at_overlapped(h, virt_off, dst, io_event),
        DsBacking::Overlay(ov) => {
            let Some(end) = virt_off.checked_add(dst.len() as u64) else {
                return Err(ERROR_HANDLE_EOF_HR);
            };
            if end > ov.spec.ovl.virtual_size {
                return Err(ERROR_HANDLE_EOF_HR);
            }
            while !dst.is_empty() {
                let Some(ext) = ov.spec.ovl.find_extent(virt_off) else {
                    return Err(ERROR_INVALID_DATA_HR);
                };
                let in_ext = virt_off - ext.virt_off;
                let take = ((ext.len - in_ext) as usize).min(dst.len());
                match ext.source {
                    crate::pc_ovl_format::EXTENT_SRC_ZERO => {
                        dst[..take].fill(0);
                    }
                    crate::pc_ovl_format::EXTENT_SRC_BASE => {
                        read_exact_at_overlapped(
                            &ov.base,
                            ext.phys_off + in_ext,
                            &mut dst[..take],
                            io_event,
                        )?;
                    }
                    crate::pc_ovl_format::EXTENT_SRC_DELTA => {
                        read_exact_at_overlapped(
                            &ov.delta,
                            ext.phys_off + in_ext,
                            &mut dst[..take],
                            io_event,
                        )?;
                    }
                    _ => return Err(ERROR_INVALID_DATA_HR),
                }
                virt_off += take as u64;
                dst = &mut dst[take..];
            }
            Ok(())
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn execute_request(sub: &SubmittedRead) -> Result<(), HRESULT> {
    execute_request_prefetched_diag(sub, &PrefetchedData::None, None)
}

fn execute_request_prefetched_diag(
    sub: &SubmittedRead,
    prefetched: &PrefetchedData,
    diag: Option<&mut ReqDiagSample>,
) -> Result<(), HRESULT> {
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
    if let PrefetchedData::Err {
        hr,
        disk_us_share,
        is_ttpf,
    } = prefetched
    {
        if let Some(d) = diag {
            d.is_ttpf = *is_ttpf;
            d.disk_us = *disk_us_share;
        }
        return Err(*hr);
    }
    let _req_guard = DsReqGuard::enter();
    WORKER_SCRATCH.with(|cell| {
        let mut ws = cell.borrow_mut();
        let res = execute_request_with_scratch(sub, prefetched, &mut ws, diag);
        ws.trim_oversized();
        res
    })
}

fn execute_request_with_scratch(
    sub: &SubmittedRead,
    prefetched: &PrefetchedData,
    ws: &mut WorkerScratch,
    mut diag: Option<&mut ReqDiagSample>,
) -> Result<(), HRESULT> {
    let req = &sub.req;
    let dst_len = req.destination_size as usize;
    let is_page_dest = (req.options & OPT_PAGE_DEST) != 0;
    if let Some(d) = diag.as_deref_mut() {
        d.is_page = is_page_dest;
        d.is_mem = (req.options & OPT_MEM_SRC) != 0;
    }

    let _page_tmp_guard = DsScratchGuard::add(if is_page_dest { dst_len } else { 0 });
    let dst_slice: &mut [u8] = if is_page_dest {
        WorkerScratch::acquire_slice(&mut ws.page_buf, dst_len)
    } else {
        unsafe { std::slice::from_raw_parts_mut(req.destination.cast::<u8>(), dst_len) }
    };

    if req.options & OPT_ZLIB != 0 {
        // Read compressed bytes (from Stage 1 IOCP prefetch, memory, or fallback file), then inflate with zlib-rs
        let src_len = req.source_size as usize;
        if let Some(d) = diag.as_deref_mut() {
            d.is_zlib = true;
            d.dec_bytes = dst_len as u64;
        }
        let _comp_guard: DsScratchGuard;
        let mut is_strict_pc_v2 = false;
        let mut allows_zstd = false;
        let src_slice: &[u8] = if let PrefetchedData::Buf {
            buf,
            rel_off,
            src_len: pf_len,
            disk_us_share,
            is_ttpf,
            is_strict_pc_v2: pf_v2,
            allows_zstd: pf_zstd,
        } = prefetched
        {
            is_strict_pc_v2 = *pf_v2;
            allows_zstd = *pf_zstd;
            if let Some(d) = diag.as_deref_mut() {
                d.is_ttpf = *is_ttpf;
                d.disk_bytes = *pf_len as u64;
                d.disk_us = *disk_us_share;
            }
            _comp_guard = DsScratchGuard::add(0);
            &buf.buf[*rel_off..(*rel_off + *pf_len)]
        } else if req.options & OPT_MEM_SRC != 0 {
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
            if let Some(d) = diag.as_deref_mut() {
                d.is_ttpf = !matches!(ds_file.ttpf, DsTtpfFormat::NotTtpf);
                d.disk_bytes = src_len as u64;
            }
            if let DsTtpfFormat::PcNativeV2 { ref pack, .. } = ds_file.ttpf {
                validate_ds_request_on_v2(pack, req.offset, src_len, dst_len, req.options)?;
                is_strict_pc_v2 = true;
                allows_zstd = pack.allows_zstd;
            }
            _comp_guard = DsScratchGuard::add(src_len);
            let comp_slice = WorkerScratch::acquire_slice(&mut ws.comp_buf, src_len);
            let io_ev = WorkerScratch::ensure_io_event(&mut ws.io_event)?;
            let t_d = diag.is_some().then(Instant::now);
            read_exact_at_backing(&ds_file.backing, req.offset, comp_slice, io_ev)?;
            if let (Some(d), Some(t0)) = (diag.as_deref_mut(), t_d) {
                d.disk_us = t0.elapsed().as_micros() as u64;
            }
            &*comp_slice
        };

        // Native PC v2 `.ttpf` Zstd fast path (`G6T2.flags & 0x2 != 0` and Zstd magic `28 B5 2F FD`):
        // zero per-call alloc via thread-local `zstd_safe::DCtx`, fail-closed exact length, ZERO fallback.
        // Otherwise inflate via thread-local `zlib_rs::Inflate` (100% compatible with legacy `flags=1`
        // `.ttpf v2` and all RPF9 streams).
        let t_dec = (crate::pc_platform::stutter_log_enabled() || diag.is_some()).then(Instant::now);
        if allows_zstd && src_slice.len() >= 4 && src_slice[0..4] == pc_v2_layout::ZSTD_MAGIC {
            let dctx = ws.zstd_dctx.get_or_insert_with(zstd_safe::DCtx::create);
            match dctx.decompress(dst_slice, src_slice) {
                Ok(n) if n == dst_len => {
                    if let Some(d) = diag.as_deref_mut() {
                        d.zstd_ok = true;
                    }
                }
                err => {
                    static ZSTD_ERR_LOG: AtomicU64 = AtomicU64::new(0);
                    if ZSTD_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 24 {
                        pc_log!(
                            "WARN: DStorage ZSTD failed: res={err:?} dst_len={dst_len:#x} src_len={src_len:#x} off={:#x} opts={:#x}",
                            req.offset,
                            req.options
                        );
                    }
                    return Err(ERROR_INVALID_DATA_HR);
                }
            }
        } else {
            let inf = ws
                .inflater
                .get_or_insert_with(|| zlib_rs::Inflate::new(true, 15));
            let r1 = inflate_exact_reused(inf, dst_slice, src_slice, true);
            if r1 != Ok(dst_len) {
                if is_strict_pc_v2 {
                    return Err(ERROR_INVALID_DATA_HR);
                }
                let r2 = inflate_exact_reused(inf, dst_slice, src_slice, false);
                if r2 != Ok(dst_len) {
                    static ZLIB_ERR_LOG: AtomicU64 = AtomicU64::new(0);
                    if ZLIB_ERR_LOG.fetch_add(1, Ordering::Relaxed) < 24 {
                        pc_log!(
                            "WARN: DStorage ZLIB failed: r1={r1:?} r2={r2:?} dst_len={dst_len:#x} src_len={src_len:#x} off={:#x} opts={:#x}",
                            req.offset,
                            req.options
                        );
                    }
                    return Err(ERROR_INVALID_DATA_HR);
                }
                if let Some(d) = diag.as_deref_mut() {
                    d.raw_fb_ok = true;
                }
            } else if let Some(d) = diag.as_deref_mut() {
                d.rfc1950_ok = true;
            }
        }
        if let Some(t0) = t_dec {
            let us = t0.elapsed().as_micros() as u64;
            if let Some(d) = diag.as_deref_mut() {
                d.zlib_us = us;
            }
            if crate::pc_platform::stutter_log_enabled() {
                let kind = if IS_DS_BG_WORKER.with(|c| c.get()) { 11 } else { 1 };
                crate::pc_platform::native_note_platform_io(kind, dst_len as u64, us);
            }
        }
    } else {
        // Uncompressed raw read directly into destination RAM (or from Stage 1 coalesced prefetch)
        let copy_len = dst_len.min(req.source_size as usize);
        if let Some(d) = diag.as_deref_mut() {
            d.raw_bytes = copy_len as u64;
        }
        if let PrefetchedData::Buf {
            buf,
            rel_off,
            src_len: pf_len,
            disk_us_share,
            is_ttpf,
            ..
        } = prefetched
        {
            if let Some(d) = diag.as_deref_mut() {
                d.is_ttpf = *is_ttpf;
                d.disk_bytes = *pf_len as u64;
                d.disk_us = *disk_us_share;
            }
            let n = copy_len.min(*pf_len);
            dst_slice[..n].copy_from_slice(&buf.buf[*rel_off..(*rel_off + n)]);
        } else if req.options & OPT_MEM_SRC != 0 {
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
            if let Some(d) = diag.as_deref_mut() {
                d.is_ttpf = !matches!(ds_file.ttpf, DsTtpfFormat::NotTtpf);
                d.disk_bytes = copy_len as u64;
            }
            if let DsTtpfFormat::PcNativeV2 { ref pack, .. } = ds_file.ttpf {
                validate_ds_request_on_v2(pack, req.offset, req.source_size as usize, dst_len, req.options)?;
            }
            let io_ev = WorkerScratch::ensure_io_event(&mut ws.io_event)?;
            let t_d = diag.is_some().then(Instant::now);
            read_exact_at_backing(&ds_file.backing, req.offset, &mut dst_slice[..copy_len], io_ev)?;
            if let (Some(d), Some(t0)) = (diag.as_deref_mut(), t_d) {
                d.disk_us = t0.elapsed().as_micros() as u64;
            }
        }
        if is_page_dest && copy_len < dst_len {
            dst_slice[copy_len..dst_len].fill(0);
        }
    }

    DS_COMPLETED_REQS.fetch_add(1, Ordering::Relaxed);
    TOTAL_READ_BYTES.fetch_add(dst_len as u64, Ordering::Relaxed);
    if is_page_dest {
        let t_pg = diag.is_some().then(Instant::now);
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
        if let (Some(d), Some(t0)) = (diag.as_deref_mut(), t_pg) {
            d.page_us = t0.elapsed().as_micros() as u64;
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
            let mut dropped_reads = 0usize;
            let mut dropped_bytes = 0u64;
            if let Some(lane) = g.lanes.get_mut(&self.id) {
                lane.closed = true;
                lane.unsubmitted.clear();
                dropped_reads = lane.reads.len();
                for (_, sr) in &lane.reads {
                    dropped_bytes = dropped_bytes.saturating_add(sr.req.destination_size as u64);
                }
                lane.reads.clear();
                lane.statuses.clear();
            }
            if dropped_reads > 0 {
                g.queued_reads = g.queued_reads.saturating_sub(dropped_reads);
                g.queued_bytes = g.queued_bytes.saturating_sub(dropped_bytes);
                let _ = g.refresh_burst();
            }
            if g.lanes.get(&self.id).is_some_and(|l| !l.running.is_empty()) {
                sched.work.notify_all();
                g.closing_waiters += 1;
                while g.lanes.get(&self.id).is_some_and(|l| !l.running.is_empty()) {
                    sched.finished.wait(&mut g);
                }
                g.closing_waiters = g.closing_waiters.saturating_sub(1);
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
    let mut blk_t0: Option<Instant> = None;
    loop {
        let Some(lane) = g.lanes.get(&id).filter(|l| !l.closed) else {
            return;
        };
        if lane.entries() + 1 < lane.capacity
            || (lane.reads.is_empty() && lane.running.is_empty())
        {
            break;
        }
        if blk_t0.is_none() && diag_ds_stream_enabled() {
            blk_t0 = Some(Instant::now());
        }
        g.push_waiters += 1;
        sched.finished.wait(&mut g);
        g.push_waiters = g.push_waiters.saturating_sub(1);
    }
    if let Some(t0) = blk_t0 {
        diag_ds_note_push_block(t0.elapsed().as_micros() as u64);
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

fn submit_locked(g: &mut Lanes, id: u64) -> bool {
    let mut next_seq = g.next_seq;
    let mut added_reads = 0usize;
    let mut added_bytes = 0u64;
    let sub_now = diag_ds_stream_enabled().then(Instant::now);
    if let Some(lane) = g.lanes.get_mut(&id) {
        for cmd in std::mem::take(&mut lane.unsubmitted) {
            let seq = next_seq;
            next_seq += 1;
            match cmd {
                Command::Read(r) => {
                    let page_vas = snapshot_page_vas(&r);
                    added_reads += 1;
                    added_bytes = added_bytes.saturating_add(r.destination_size as u64);
                    lane.reads.push_back((
                        seq,
                        SubmittedRead {
                            req: r,
                            page_vas,
                            submitted_at: sub_now,
                        },
                    ));
                }
                Command::Status(s) => lane.statuses.push_back((seq, s)),
            }
        }
        lane.flush();
    }
    g.next_seq = next_seq;
    let mut wake_io = false;
    if added_reads > 0 {
        g.queued_reads = g.queued_reads.saturating_add(added_reads);
        g.queued_bytes = g.queued_bytes.saturating_add(added_bytes);
        let entered_burst = g.refresh_burst();
        if g.io_needs_wake || entered_burst {
            g.io_needs_wake = false;
            wake_io = true;
        }
    }
    if sub_now.is_some() {
        diag_ds_note_queue_snapshot(g, None);
    }
    wake_io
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
    let wake_io = submit_locked(&mut g, id);
    let use_iocp = !sched.iocp.0.is_null();
    // Native async completion: RAGE polls `gta6_pc_ds_is_complete(arr)` (`0x04f65820`/`0x000e8960`)
    // and only unpins pages after `arr[0] != E_PENDING`. Block synchronously ONLY if caller omitted `arr`.
    if arr.is_null() {
        g.sync_waiters += 1;
        if wake_io {
            sched.wake_io_direct();
        }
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
        if !use_iocp || g.ready_count > 0 {
            let cap = current_active_worker_cap(
                sched.total_workers,
                sched.logical_cpus,
                g.sync_waiters,
                g.burst_active,
            );
            if g.active_workers < cap {
                sched.work.notify_all();
            }
        }
        drop(g);
        if wake_io {
            sched.wake_io_direct();
        }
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
        ETPF_MAX_OFFSET_4K, PC_V2_GLOBAL_LUT32, PcTexDesc, PcTexDim,
        compute_pc_v2_4kb_coarsest_layout, compute_pc_v2_bit59_levels,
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
        let lut = PC_V2_GLOBAL_LUT32;
        // tex[0]: 4KB ordinary 64x64 m=5 BC1 (coarsest-first 16384 B, compressible -> zlib codec4=8)
        let lo0 = make_etpf_lo(PcTexDim::Tex2d, 64, 64, 1, 5, 0, 71, false, false);
        let len0 = compute_pc_v2_4kb_coarsest_layout(&PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 64,
            height: 64,
            depth_or_array: 1,
            mips: 5,
            format: 71,
            samples: 1,
        })
        .unwrap()
        .total_bytes;
        // tex[1]: bit59=1 cubemap 64x64x6 m=7 BC7 (32768 [lut 8] + 65536 [lut 11] = 98304 B)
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
        let hi1 = (u1 / 4096) | (8u64 << 21) | (11u64 << 26);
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
        let mut pay1_lv1 = vec![0x66u8; 65536];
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
        let (c0_off, cnt, g6_off, u0, len0, u1, len1) = build_valid_v2_fixture(&v2_path);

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
            submitted_at: None,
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
            submitted_at: None,
        };
        assert_eq!(execute_request(&sub_hdr), Ok(()));
        assert_eq!(&hdr_dst[0..4], b"ETPF");
        assert_eq!(hdr_dst[7], ETPF_PC_NATIVE_V2_MARKER);

        // Fail-closed on BCPack flag, OOB offset, misaligned zlib offset, or wrong dst_len
        let mut bad_sub = sub_ok.req;
        bad_sub.options = OPT_BCPACK_MASK;
        assert_eq!(
            execute_request(&SubmittedRead { req: bad_sub, page_vas: None, submitted_at: None }),
            Err(ERROR_INVALID_DATA_HR)
        );
        let mut oob_sub = sub_ok.req;
        oob_sub.offset = pack.file_len;
        assert_eq!(
            execute_request(&SubmittedRead { req: oob_sub, page_vas: None, submitted_at: None }),
            Err(ERROR_HANDLE_EOF_HR)
        );
        let mut wrong_dst = sub_ok.req;
        wrong_dst.destination_size = (ch1.uncomp_len - 4096) as u32;
        assert_eq!(
            execute_request(&SubmittedRead { req: wrong_dst, page_vas: None, submitted_at: None }),
            Err(ERROR_INVALID_DATA_HR)
        );

        // 3. Default LegacyDefaultWithV2Guard also recognizes valid 0x52 as PcNativeV2
        let ds_auto_v2 = open_ds_file_with_mode(&v2_path, TtpfOpenMode::LegacyDefaultWithV2Guard)
            .expect("default mode opens valid 0x52");
        assert!(matches!(ds_auto_v2.ttpf_format(), DsTtpfFormat::PcNativeV2 { .. }));

        // 4. Default C ABI `gta6_pc_ds_open_file` runs in StrictPcV2Only mode:
        //    accepts valid `0x52` PC Native v2 and REJECTS legacy `0x50` fail-closed (ZERO fallback!).
        let mut wide_v2: Vec<u16> = v2_path.to_string_lossy().encode_utf16().collect();
        wide_v2.push(0);
        let mut v2_raw_ptr: *mut DsFile = std::ptr::null_mut();
        let hr_v2 = unsafe { gta6_pc_ds_open_file(wide_v2.as_ptr(), &mut v2_raw_ptr) };
        assert_eq!(hr_v2, S_OK);
        assert!(!v2_raw_ptr.is_null());
        unsafe { drop(Box::from_raw(v2_raw_ptr)) };

        let mut leg_bytes = std::fs::read(&v2_path).unwrap();
        let tr_off = 16 + cnt * 8;
        let c0 = c0_off as usize;
        // Convert to legacy 0x50 (strip G6T2 magic + set marker 0x50)
        leg_bytes[tr_off + 7] = ETPF_LEGACY_V1_MARKER;
        leg_bytes[c0 + 7] = ETPF_LEGACY_V1_MARKER;
        let g6_pos = c0 + g6_off;
        leg_bytes[g6_pos..g6_pos + 4].copy_from_slice(&[0u8; 4]);
        let leg_path = dir.join("legacy_0x50.ttpf");
        std::fs::write(&leg_path, &leg_bytes).unwrap();

        // Explicit legacy helper still recognizes 0x50 for diagnostic comparison
        let ds_leg = open_ds_file_with_mode(&leg_path, TtpfOpenMode::LegacyDefaultWithV2Guard)
            .expect("explicit legacy mode recognizes 0x50");
        assert!(matches!(ds_leg.ttpf_format(), DsTtpfFormat::LegacyV1_0x50));
        // Default C ABI open_file MUST reject legacy 0x50 fail-closed!
        let mut wide: Vec<u16> = leg_path.to_string_lossy().encode_utf16().collect();
        wide.push(0);
        let mut raw_ptr: *mut DsFile = std::ptr::null_mut();
        let hr = unsafe { gta6_pc_ds_open_file(wide.as_ptr(), &mut raw_ptr) };
        assert_eq!(hr, ERROR_INVALID_DATA_HR);
        assert!(raw_ptr.is_null());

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
            let lut = PC_V2_GLOBAL_LUT32;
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
            submitted_at: None,
        };
        assert_eq!(execute_request(&cz_sub), Err(ERROR_INVALID_DATA_HR));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ds_active_3d_concurrency_and_bg_affinity_policy() {
        // Pool sizing scales cleanly with bg-isolated logical cores (12T -> 6, 16T+ -> 8).
        assert_eq!(ds_pool_worker_count(2), 2);
        assert_eq!(ds_pool_worker_count(4), 4);
        assert_eq!(ds_pool_worker_count(8), 4);
        assert_eq!(ds_pool_worker_count(12), 6);
        assert_eq!(ds_pool_worker_count(16), 8);
        assert_eq!(ds_pool_worker_count(24), 8);

        // Loading/warp (!active_3d) always gets full pool across all CPU sizes.
        assert_eq!(max_active_ds_workers_eval(6, 12, false, false, None), 6);
        assert_eq!(max_active_ds_workers_eval(8, 16, false, false, None), 8);
        assert_eq!(max_active_ds_workers_eval(4, 8, false, false, None), 4);

        // Steady-state live 3D (burst_active=false) protects 1% low: <=12T -> 2, >12T -> 3.
        assert_eq!(max_active_ds_workers_eval(6, 12, true, false, None), 2);
        assert_eq!(max_active_ds_workers_eval(4, 8, true, false, None), 2);
        assert_eq!(max_active_ds_workers_eval(8, 16, true, false, None), 3);
        assert_eq!(max_active_ds_workers_eval(8, 24, true, false, None), 3);

        // Backlog burst during cutscene warps / MLO loads (burst_active=true) unlocks full pool!
        assert_eq!(max_active_ds_workers_eval(6, 12, true, true, None), 6);
        assert_eq!(max_active_ds_workers_eval(8, 16, true, true, None), 8);
        assert_eq!(max_active_ds_workers_eval(4, 8, true, true, None), 4);

        // Explicit diagnostic override respected (overrides burst too) and clamped to total workers.
        assert_eq!(max_active_ds_workers_eval(6, 12, true, true, Some(1)), 1);
        assert_eq!(max_active_ds_workers_eval(6, 12, true, false, Some(4)), 4);
        assert_eq!(max_active_ds_workers_eval(8, 16, true, false, Some(8)), 8);
        assert_eq!(max_active_ds_workers_eval(2, 4, true, false, Some(4)), 2);

        // Burst hysteresis: enters at >=64 reads or >=8 MiB, holds until <=16 reads & <=2 MiB.
        assert!(!ds_burst_next_state(false, 63, 7 * 1024 * 1024));
        assert!(ds_burst_next_state(false, 64, 0));
        assert!(ds_burst_next_state(false, 1, 8 * 1024 * 1024));
        assert!(ds_burst_next_state(true, 32, 1024 * 1024));
        assert!(ds_burst_next_state(true, 10, 3 * 1024 * 1024));
        assert!(!ds_burst_next_state(true, 16, 2 * 1024 * 1024));
        assert!(!ds_burst_next_state(true, 0, 0));

        // Global FIFO cross-lane fairness: higher class always wins; equal class picks smallest seq.
        assert_eq!(
            pick_next_lane_id_from_iter([(1, 2, Some(500)), (2, 2, Some(12)), (3, 2, Some(99))]),
            Some(2)
        );
        assert_eq!(
            pick_next_lane_id_from_iter([(1, 1, Some(1)), (2, 2, Some(999)), (3, 2, None)]),
            Some(2)
        );
        assert_eq!(
            pick_next_lane_id_from_iter([(1, 2, None), (2, 0, None)]),
            None
        );

        // Background worker affinity excludes Core 0 SMT pair (0x0003) and audio core on >=8T CPUs.
        // 6C/12T (0x0FFF): audio=highest bit 0x0800, Core 0=0x0003 -> 0x07FC (9 logical CPUs).
        assert_eq!(crate::pc_audio::bg_worker_affinity_mask(0x0FFF), 0x07FC);
        // 8C/16T (0xFFFF): audio=0x2000, Core 0=0x0003 -> 0xDFFC (13 logical CPUs).
        assert_eq!(crate::pc_audio::bg_worker_affinity_mask(0xFFFF), 0xDFFC);
        // 4C/4T (0x000F): excludes audio bit 0x0008 -> 0x0007.
        assert_eq!(crate::pc_audio::bg_worker_affinity_mask(0x000F), 0x0007);
    }

    #[test]
    fn overlapped_concurrent_reads_and_reused_inflater_parity() {
        let dir = temp_dir("overlapped_zlib");
        let path = dir.join("test_overlapped.bin");
        // Build a 1 MiB deterministic file with 32 x 32 KiB distinct blocks.
        let mut raw = vec![0u8; 32 * 32768];
        for blk in 0..32usize {
            for j in 0..32768usize {
                raw[blk * 32768 + j] = ((blk * 37 + j * 13 + (j >> 8)) & 0xFF) as u8;
            }
        }
        std::fs::write(&path, &raw).unwrap();

        let ds = Arc::new(
            open_ds_file_with_mode(&path, TtpfOpenMode::LegacyDefaultWithV2Guard)
                .expect("open overlapped DsFile"),
        );
        let raw_arc = Arc::new(raw);

        // 8 concurrent threads issuing interleaved overlapped reads against the single DsFile handle.
        let mut handles = Vec::new();
        for tid in 0..8usize {
            let ds_c = Arc::clone(&ds);
            let raw_c = Arc::clone(&raw_arc);
            handles.push(std::thread::spawn(move || {
                let mut dst = vec![0u8; 32768];
                for iter in 0..64usize {
                    let blk = (tid * 7 + iter * 5) % 32;
                    let off = (blk * 32768) as u64;
                    let sub = SubmittedRead {
                        req: DsRequest {
                            options: 0,
                            source: (&*ds_c as *const DsFile).cast(),
                            offset: off,
                            source_size: 32768,
                            destination: dst.as_mut_ptr().cast(),
                            destination_size: 32768,
                            page_offset: 0,
                            intermediate_size: 0,
                            tag: 0,
                            name: std::ptr::null(),
                        },
                        page_vas: None,
                        submitted_at: None,
                    };
                    assert_eq!(execute_request(&sub), Ok(()));
                    assert_eq!(&dst[..], &raw_c[blk * 32768..(blk + 1) * 32768]);
                }
            }));
        }
        for h in handles {
            h.join().expect("overlapped reader thread panicked");
        }

        // EOF check past file end fails cleanly with ERROR_HANDLE_EOF_HR.
        let mut eof_dst = vec![0u8; 4096];
        let eof_sub = SubmittedRead {
            req: DsRequest {
                options: 0,
                source: (&*ds as *const DsFile).cast(),
                offset: raw_arc.len() as u64,
                source_size: 4096,
                destination: eof_dst.as_mut_ptr().cast(),
                destination_size: 4096,
                page_offset: 0,
                intermediate_size: 0,
                tag: 0,
                name: std::ptr::null(),
            },
            page_vas: None,
            submitted_at: None,
        };
        assert_eq!(execute_request(&eof_sub), Err(ERROR_HANDLE_EOF_HR));

        // Reusable Inflate handles RFC 1950 + trailing padding + raw deflate + error recovery on the SAME instance.
        let mut inf = zlib_rs::Inflate::new(true, 15);
        let payload_a: Vec<u8> = (0..16384).map(|i| ((i * 29) & 0xFF) as u8).collect();
        let payload_b: Vec<u8> = (0..24576).map(|i| ((i * 53 + 7) & 0xFF) as u8).collect();
        let mut comp_a = vec![0u8; zlib_rs::compress_bound(payload_a.len()) + 512];
        let len_a = zlib_rs::compress_slice(&mut comp_a, &payload_a, zlib_rs::DeflateConfig::new(6))
            .0
            .len();
        // Keep 256 zero-padding bytes at tail (mimicking 4KB-aligned comp_span).
        let comp_a_padded = &comp_a[..len_a + 256];
        let mut out_a = vec![0u8; payload_a.len()];
        assert_eq!(inflate_exact_reused(&mut inf, &mut out_a, comp_a_padded, true), Ok(payload_a.len()));
        assert_eq!(out_a, payload_a);

        // Raw deflate (-15) stream on the exact same Inflate instance after RFC 1950!
        let mut comp_b_raw = vec![0u8; zlib_rs::compress_bound(payload_b.len())];
        let raw_cfg = zlib_rs::DeflateConfig {
            window_bits: -15,
            ..zlib_rs::DeflateConfig::new(6)
        };
        let len_b = zlib_rs::compress_slice(&mut comp_b_raw, &payload_b, raw_cfg)
            .0
            .len();
        let mut out_b = vec![0u8; payload_b.len()];
        assert!(inflate_exact_reused(&mut inf, &mut out_b, &comp_b_raw[..len_b], true).is_err());
        assert_eq!(inflate_exact_reused(&mut inf, &mut out_b, &comp_b_raw[..len_b], false), Ok(payload_b.len()));
        assert_eq!(out_b, payload_b);

        // Subsequent RFC 1950 stream after raw-deflate & error recovers cleanly.
        out_a.fill(0);
        assert_eq!(inflate_exact_reused(&mut inf, &mut out_a, &comp_a[..len_a], true), Ok(payload_a.len()));
        assert_eq!(out_a, payload_a);

        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn ds_iocp_coalesce_and_burst_hold_policies() {
        // Coalescing allows contiguous and <=4 KiB gap reads on the same file up to 256 KiB / 16 reqs.
        assert!(can_coalesce_disk_read(
            0x1000,
            4096,
            24_576,
            1,
            0x1000,
            24_576,
            20_480,
            true,
            2,
            Some(10),
        ));
        assert!(can_coalesce_disk_read(
            0x1000,
            4096,
            24_576,
            1,
            0x1000,
            24_576 + 4096,
            20_480,
            true,
            2,
            None,
        ));
        // Reject gap > 4 KiB, backward/overlapping offset, different file, non-buffered, status barrier, >256 KiB, or >=16 reqs.
        assert!(!can_coalesce_disk_read(
            0x1000,
            4096,
            24_576,
            1,
            0x1000,
            24_576 + 4097,
            20_480,
            true,
            2,
            None,
        ));
        assert!(!can_coalesce_disk_read(
            0x1000, 4096, 24_576, 1, 0x1000, 20_000, 4096, true, 2, None
        ));
        assert!(!can_coalesce_disk_read(
            0x1000, 4096, 24_576, 1, 0x2000, 24_576, 4096, true, 2, None
        ));
        assert!(!can_coalesce_disk_read(
            0x1000, 4096, 24_576, 1, 0x1000, 24_576, 4096, false, 2, None
        ));
        assert!(!can_coalesce_disk_read(
            0x1000,
            4096,
            24_576,
            1,
            0x1000,
            24_576,
            4096,
            true,
            10,
            Some(10),
        ));
        assert!(!can_coalesce_disk_read(
            0x1000,
            4096,
            4096 + DS_COALESCE_MAX_BYTES - 4096,
            4,
            0x1000,
            4096 + DS_COALESCE_MAX_BYTES - 4096,
            8192,
            true,
            5,
            None,
        ));
        assert!(!can_coalesce_disk_read(
            0x1000,
            4096,
            65_536,
            DS_COALESCE_MAX_REQS,
            0x1000,
            65_536,
            4096,
            true,
            17,
            None,
        ));

        // Adaptive Stage 1 IOCP queue depth: 32 in loading/burst/sync, 12 in quiet steady 3D.
        assert_eq!(ds_io_qd_cap_eval(false, false, 0), DS_IO_MAX_INFLIGHT_IRPS);
        assert_eq!(ds_io_qd_cap_eval(true, true, 0), DS_IO_MAX_INFLIGHT_IRPS);
        assert_eq!(ds_io_qd_cap_eval(true, false, 1), DS_IO_MAX_INFLIGHT_IRPS);
        assert_eq!(ds_io_qd_cap_eval(true, false, 0), DS_IO_STEADY_3D_IRPS);

        // Burst hold-time hysteresis: enters at >=96 reads or >=8 MiB, holds across brief dips for 120ms, then exits at <=24 reads & <=2 MiB.
        let t0 = Instant::now();
        assert_eq!(
            ds_burst_next_state_with_hold(false, 95, 7 * 1024 * 1024, t0, None),
            (false, None)
        );
        let (b1, h1) = ds_burst_next_state_with_hold(false, 96, 0, t0, None);
        assert!(b1);
        assert_eq!(h1, Some(t0 + Duration::from_millis(DS_BURST_HOLD_MS)));
        // Brief dip below exit threshold at +60ms stays in burst without extending deadline.
        let t1 = t0 + Duration::from_millis(60);
        let (b2, h2) = ds_burst_next_state_with_hold(b1, 4, 0, t1, h1);
        assert!(b2);
        assert_eq!(h2, h1);
        // Sustained backlog >24 reads at +80ms refreshes hold deadline.
        let t2 = t0 + Duration::from_millis(80);
        let (b3, h3) = ds_burst_next_state_with_hold(b2, 30, 0, t2, h2);
        assert!(b3);
        assert_eq!(h3, Some(t2 + Duration::from_millis(DS_BURST_HOLD_MS)));
        // Once past refreshed hold deadline with <=24 reads & <=2 MiB, exits cleanly.
        let t3 = t2 + Duration::from_millis(DS_BURST_HOLD_MS);
        assert_eq!(
            ds_burst_next_state_with_hold(b3, 24, 2 * 1024 * 1024, t3, h3),
            (false, None)
        );
    }

    #[test]
    fn ds_iocp_two_stage_queue_end_to_end_coalesced_zlib_direct_and_eof() {
        let dir = temp_dir("iocp_e2e");
        let path = dir.join("iocp_stream.rpf");

        // Build 24 consecutive 4 KiB-aligned zlib-compressed 32 KiB chunks + 4 raw 80 KiB blocks
        // (raw blocks >64 KiB exercise the direct-to-RAM Stage 1 zero-copy completion path).
        const N_ZLIB: usize = 24;
        const UNCOMP_SZ: usize = 32 * 1024;
        const N_RAW: usize = 4;
        const RAW_SZ: usize = 80 * 1024;

        let mut file_bytes: Vec<u8> = Vec::new();
        let mut z_meta: Vec<(u64, usize, Vec<u8>)> = Vec::with_capacity(N_ZLIB);
        let mut raw_meta: Vec<(u64, usize, Vec<u8>)> = Vec::with_capacity(N_RAW);

        for i in 0..N_ZLIB {
            let mut plain = vec![0u8; UNCOMP_SZ];
            for (j, b) in plain.iter_mut().enumerate() {
                *b = ((i * 31 + (j >> 4) * 7 + (j & 3)) & 0xFF) as u8;
            }
            let mut comp = vec![0u8; zlib_rs::compress_bound(UNCOMP_SZ)];
            let clen = zlib_rs::compress_slice(&mut comp, &plain, zlib_rs::DeflateConfig::new(1))
                .0
                .len();
            let off = file_bytes.len() as u64;
            file_bytes.extend_from_slice(&comp[..clen]);
            let pad = (4096 - (file_bytes.len() % 4096)) % 4096;
            file_bytes.resize(file_bytes.len() + pad, 0);
            z_meta.push((off, clen, plain));
        }
        for i in 0..N_RAW {
            let mut plain = vec![0u8; RAW_SZ];
            for (j, b) in plain.iter_mut().enumerate() {
                *b = ((0xA0 + i * 17 + (j * 13)) & 0xFF) as u8;
            }
            let off = file_bytes.len() as u64;
            file_bytes.extend_from_slice(&plain);
            raw_meta.push((off, RAW_SZ, plain));
        }
        std::fs::write(&path, &file_bytes).unwrap();

        let mut wide: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
        wide.push(0);
        let mut ds_file: *mut DsFile = std::ptr::null_mut();
        assert_eq!(unsafe { gta6_pc_ds_open_file(wide.as_ptr(), &mut ds_file) }, S_OK);
        assert!(!ds_file.is_null());

        let qdesc = QueueDesc {
            source_type: 0,
            capacity: 256,
            priority: 1,
            name: c"test_iocp_e2e".as_ptr(),
            unknown: 0,
        };
        let mut q: *mut DsQueue = std::ptr::null_mut();
        assert_eq!(unsafe { gta6_pc_ds_create_queue(&qdesc, &mut q) }, S_OK);
        assert!(!q.is_null());

        // Batch 1: 12 contiguous zlib chunks + 2 direct uncompressed reads behind status1.
        let mut z_out: Vec<Vec<u8>> = (0..N_ZLIB).map(|_| vec![0u8; UNCOMP_SZ]).collect();
        let mut raw_out: Vec<Vec<u8>> = (0..N_RAW).map(|_| vec![0u8; RAW_SZ]).collect();
        let st1 = gta6_pc_ds_create_status(1);
        let st2 = gta6_pc_ds_create_status(1);

        for i in 0..12 {
            let (off, clen, _) = &z_meta[i];
            let req = DsRequest {
                options: OPT_ZLIB,
                destination: z_out[i].as_mut_ptr().cast(),
                page_offset: 0,
                destination_size: UNCOMP_SZ as u32,
                source: ds_file.cast(),
                offset: *off,
                source_size: *clen as u32,
                intermediate_size: 0,
                tag: i as u64,
                name: std::ptr::null(),
            };
            unsafe { gta6_pc_ds_enqueue_read(q, &req) };
        }
        for i in 0..2 {
            let (off, rlen, _) = &raw_meta[i];
            let req = DsRequest {
                options: 0,
                destination: raw_out[i].as_mut_ptr().cast(),
                page_offset: 0,
                destination_size: *rlen as u32,
                source: ds_file.cast(),
                offset: *off,
                source_size: *rlen as u32,
                intermediate_size: 0,
                tag: (100 + i) as u64,
                name: std::ptr::null(),
            };
            unsafe { gta6_pc_ds_enqueue_read(q, &req) };
        }
        unsafe { gta6_pc_ds_submit_and_status(q, st1) };

        // Batch 2: remaining 12 contiguous zlib chunks + 2 raw reads behind status2.
        for i in 12..N_ZLIB {
            let (off, clen, _) = &z_meta[i];
            let req = DsRequest {
                options: OPT_ZLIB,
                destination: z_out[i].as_mut_ptr().cast(),
                page_offset: 0,
                destination_size: UNCOMP_SZ as u32,
                source: ds_file.cast(),
                offset: *off,
                source_size: *clen as u32,
                intermediate_size: 0,
                tag: i as u64,
                name: std::ptr::null(),
            };
            unsafe { gta6_pc_ds_enqueue_read(q, &req) };
        }
        for i in 2..N_RAW {
            let (off, rlen, _) = &raw_meta[i];
            let req = DsRequest {
                options: 0,
                destination: raw_out[i].as_mut_ptr().cast(),
                page_offset: 0,
                destination_size: *rlen as u32,
                source: ds_file.cast(),
                offset: *off,
                source_size: *rlen as u32,
                intermediate_size: 0,
                tag: (100 + i) as u64,
                name: std::ptr::null(),
            };
            unsafe { gta6_pc_ds_enqueue_read(q, &req) };
        }
        unsafe { gta6_pc_ds_submit_and_status(q, st2) };

        let deadline = Instant::now() + Duration::from_secs(10);
        while !unsafe { gta6_pc_ds_is_complete(st1) && gta6_pc_ds_is_complete(st2) } {
            assert!(Instant::now() < deadline, "IOCP 2-stage queue timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(unsafe { (*st1).entries[0].load(Ordering::Acquire) }, S_OK);
        assert_eq!(unsafe { (*st2).entries[0].load(Ordering::Acquire) }, S_OK);
        for i in 0..N_ZLIB {
            assert_eq!(z_out[i], z_meta[i].2, "zlib chunk {i} mismatch");
        }
        for i in 0..N_RAW {
            assert_eq!(raw_out[i], raw_meta[i].2, "raw block {i} mismatch");
        }

        // Batch 3: verify fallback direct `execute_request` on the SAME IOCP-associated handle does
        // NOT post bogus completion packets to IOCP (bit 0 of hEvent set!).
        let mut fb_dst = vec![0u8; RAW_SZ];
        let fb_sub = SubmittedRead {
            req: DsRequest {
                options: 0,
                destination: fb_dst.as_mut_ptr().cast(),
                page_offset: 0,
                destination_size: RAW_SZ as u32,
                source: ds_file.cast(),
                offset: raw_meta[0].0,
                source_size: RAW_SZ as u32,
                intermediate_size: 0,
                tag: 999,
                name: std::ptr::null(),
            },
            page_vas: None,
            submitted_at: None,
        };
        assert_eq!(execute_request(&fb_sub), Ok(()));
        assert_eq!(fb_dst, raw_meta[0].2);

        // Batch 4: EOF error propagates cleanly through Stage 1 IOCP into StatusArray.
        let mut eof_buf = vec![0u8; 4096];
        let st_eof = gta6_pc_ds_create_status(1);
        let eof_req = DsRequest {
            options: 0,
            destination: eof_buf.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: 4096,
            source: ds_file.cast(),
            offset: file_bytes.len() as u64,
            source_size: 4096,
            intermediate_size: 0,
            tag: 1000,
            name: std::ptr::null(),
        };
        unsafe {
            gta6_pc_ds_enqueue_read(q, &eof_req);
            gta6_pc_ds_submit_and_status(q, st_eof);
        }
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while !unsafe { gta6_pc_ds_is_complete(st_eof) } {
            assert!(Instant::now() < deadline2, "IOCP EOF status timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            unsafe { (*st_eof).entries[0].load(Ordering::Acquire) },
            ERROR_HANDLE_EOF_HR
        );

        unsafe {
            gta6_pc_ds_destroy_status(st1);
            gta6_pc_ds_destroy_status(st2);
            gta6_pc_ds_destroy_status(st_eof);
            gta6_pc_ds_destroy_queue(q);
            drop(Box::from_raw(ds_file));
        }
        assert_eq!(DS_PREFETCH_INFLIGHT_BYTES.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase3_ttpf_v2_zstd_dstorage_bit_exact_and_flags1_fail_closed() {
        use crate::pc_v2_layout::{
            G6T2_FLAGS_PC_V2, PC_V2_GLOBAL_LUT32, PcTexDesc, PcTexDim,
            compute_pc_v2_4kb_coarsest_layout, write_pc_v2_ttpf_archive_with_codec,
        };

        let desc = PcTexDesc {
            dimension: PcTexDim::Tex2d,
            width: 256,
            height: 256,
            depth_or_array: 1,
            mips: 1,
            format: 71, // BC1 -> 32768B
            samples: 1,
        };
        let lay = compute_pc_v2_4kb_coarsest_layout(&desc).unwrap();
        let lo: u64 = ((256u64 - 1) & 0x3FFF)
            | (((256u64 - 1) & 0x3FFF) << 14)
            | (1u64 << 28) // m0=1
            | ((71u64 & 0x7F) << 35) // BC1
            | (1u64 << 53) // Tex2d
            | (1u64 << 56); // 4KB non-sparse
        let hdr_u = 4096u64;
        let hi = (hdr_u / 4096) & 0x001F_FFFF;
        let mut expected = vec![0u8; lay.total_bytes];
        for (i, b) in expected.iter_mut().enumerate() {
            *b = ((i / 13).wrapping_mul(37) ^ (i % 19)) as u8;
        }
        let uncomp_total = hdr_u + lay.total_bytes as u64;

        let dir = std::env::temp_dir().join(format!(
            "gta6_p3_ds_zstd_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p_zstd = dir.join("zstd_v2.ttpf");
        let (c0_off, _cnt, g6_off) = write_pc_v2_ttpf_archive_with_codec(
            &p_zstd,
            &[(lo, hi)],
            &PC_V2_GLOBAL_LUT32,
            &[(hdr_u, expected.clone())],
            hdr_u,
            uncomp_total,
            true,
            15,
        )
        .unwrap();

        let p_zlib = dir.join("zlib_v2.ttpf");
        write_pc_v2_ttpf_archive_with_codec(
            &p_zlib,
            &[(lo, hi)],
            &PC_V2_GLOBAL_LUT32,
            &[(hdr_u, expected.clone())],
            hdr_u,
            uncomp_total,
            false,
            1,
        )
        .unwrap();

        // 1. Open and stream Zstd flags=3 pack via live IOCP DsQueue (must match bit-for-bit!)
        let ds_zstd = Box::into_raw(Box::new(open_pc_v2_ttpf_strict(&p_zstd).unwrap()));
        let ds_zlib = Box::into_raw(Box::new(open_pc_v2_ttpf_strict(&p_zlib).unwrap()));
        let (c_zstd, c_zlib) = unsafe {
            let p1 = match &(*ds_zstd).ttpf {
                DsTtpfFormat::PcNativeV2 { pack, .. } => {
                    assert!(pack.allows_zstd);
                    pack.chunks[1]
                }
                _ => panic!("expected PcNativeV2"),
            };
            let p2 = match &(*ds_zlib).ttpf {
                DsTtpfFormat::PcNativeV2 { pack, .. } => {
                    assert!(!pack.allows_zstd);
                    pack.chunks[1]
                }
                _ => panic!("expected PcNativeV2"),
            };
            (p1, p2)
        };
        assert_eq!(c_zstd.codec4, 8);
        assert_eq!(c_zlib.codec4, 8);

        let mut out_zstd = vec![0u8; expected.len()];
        let mut out_zlib = vec![0u8; expected.len()];
        let qdesc = QueueDesc {
            source_type: 0,
            capacity: 64,
            priority: 1,
            name: c"test_p3_zstd".as_ptr(),
            unknown: 0,
        };
        let mut q: *mut DsQueue = std::ptr::null_mut();
        assert_eq!(unsafe { gta6_pc_ds_create_queue(&qdesc, &mut q) }, S_OK);
        assert!(!q.is_null());
        let st = gta6_pc_ds_create_status(2);
        let r_zstd = DsRequest {
            options: OPT_ZLIB,
            destination: out_zstd.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: expected.len() as u32,
            source: ds_zstd.cast(),
            offset: c_zstd.file_off,
            source_size: c_zstd.comp_exact as u32,
            intermediate_size: 0,
            tag: 1,
            name: std::ptr::null(),
        };
        let r_zlib = DsRequest {
            options: OPT_ZLIB,
            destination: out_zlib.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: expected.len() as u32,
            source: ds_zlib.cast(),
            offset: c_zlib.file_off,
            source_size: c_zlib.comp_exact as u32,
            intermediate_size: 0,
            tag: 2,
            name: std::ptr::null(),
        };
        unsafe {
            gta6_pc_ds_enqueue_read(q, &r_zstd);
            gta6_pc_ds_enqueue_read(q, &r_zlib);
            gta6_pc_ds_submit_and_status(q, st);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !unsafe { gta6_pc_ds_is_complete(st) } {
            assert!(Instant::now() < deadline, "Phase 3 Zstd DStorage timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(unsafe { (*st).entries[0].load(Ordering::Acquire) }, 0);
        assert_eq!(out_zstd, expected);
        assert_eq!(out_zlib, expected);

        // 2. Fail-closed: flags=1 pack containing Zstd payload MUST return ERROR_INVALID_DATA_HR
        let mut tampered = std::fs::read(&p_zstd).unwrap();
        let fpos = c0_off as usize + g6_off + 12;
        tampered[fpos..fpos + 4].copy_from_slice(&G6T2_FLAGS_PC_V2.to_le_bytes());
        let p_bad = dir.join("bad_flags1_zstd.ttpf");
        std::fs::write(&p_bad, &tampered).unwrap();
        let ds_bad = Box::into_raw(Box::new(open_pc_v2_ttpf_strict(&p_bad).unwrap()));
        let mut out_bad = vec![0u8; expected.len()];
        let st_bad = gta6_pc_ds_create_status(1);
        let r_bad = DsRequest {
            options: OPT_ZLIB,
            destination: out_bad.as_mut_ptr().cast(),
            page_offset: 0,
            destination_size: expected.len() as u32,
            source: ds_bad.cast(),
            offset: c_zstd.file_off,
            source_size: c_zstd.comp_exact as u32,
            intermediate_size: 0,
            tag: 3,
            name: std::ptr::null(),
        };
        unsafe {
            gta6_pc_ds_enqueue_read(q, &r_bad);
            gta6_pc_ds_submit_and_status(q, st_bad);
        }
        let deadline2 = Instant::now() + Duration::from_secs(5);
        while !unsafe { gta6_pc_ds_is_complete(st_bad) } {
            assert!(Instant::now() < deadline2);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            unsafe { (*st_bad).entries[0].load(Ordering::Acquire) },
            ERROR_INVALID_DATA_HR
        );

        unsafe {
            gta6_pc_ds_destroy_status(st);
            gta6_pc_ds_destroy_status(st_bad);
            gta6_pc_ds_destroy_queue(q);
            drop(Box::from_raw(ds_zstd));
            drop(Box::from_raw(ds_zlib));
            drop(Box::from_raw(ds_bad));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
