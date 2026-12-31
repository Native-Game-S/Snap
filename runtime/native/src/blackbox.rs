//! Always-on, zero-alloc-hotpath Black Box crash & exit forensics:
//! 1. Lock-free active worker-thread operation tracker (`ScopedThreadOp`, 128 slots, seqlock, 0 heap alloc).
//! 2. One-shot startup environment snapshot (`build/env_snapshot-YYYYMMDD-HHMMSS-{pid}.txt`).
//! 3. Pre-created dedicated 512 KiB dumper thread (`gta6-blackbox-dumper`) with bounded timeout and
//!    two-stage disk flush (`build/blackbox_exit-YYYYMMDD-HHMMSS-{pid}.txt` + `build/crash-YYYYMMDD-HHMMSS-{pid}.dmp`):
//!    - Triggering thread uses <256 B stack & zero heap/loader locks (survives `0xC00000FD` stack overflow);
//!    - Stage 1 flushes lock-free crash facts (`[FaultingException]` raw regs, `[GameState]` player coords +
//!      last teleport target/age, `[ActiveWorkerThreads]`, `[QueueFences]`) BEFORE Toolhelp / `MiniDumpWriteDump`;
//!    - Stage 2 writes `MiniDumpWriteDump` (attributed to `trigger_tid`) + resolved module+RVA stacks for ALL
//!      threads + DRED, then overwrites the report as `COMPLETE`;
//!    - Bounded wait (`GTA6_BLACKBOX_TIMEOUT_MS`, default 4000 ms): if `MiniDumpWriteDump` hangs on a held
//!      heap/loader lock, the triggering thread still proceeds to `TerminateProcess` with Stage 1 preserved.
//! 4. Strict separation between fatal exits (`EXIT_CAPTURED`, one-shot) and non-fatal snapshots
//!    (`blackbox_panic-*` from `std::panic::set_hook` / `catch_unwind`, `blackbox_oom-*` from Job IOCP),
//!    so caught panics and non-fatal OOM notifications NEVER consume the fatal crash capture slot.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::mem::MaybeUninit;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{FreeLibrary, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_POINTERS};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleA, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32,
    LoadLibraryExW,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::adapter::AdapterCaps;
use crate::safety;

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(
        hkey: usize,
        lp_sub_key: *const u16,
        ul_options: u32,
        sam_desired: u32,
        phk_result: *mut usize,
    ) -> i32;
    fn RegQueryValueExW(
        hkey: usize,
        lp_value_name: *const u16,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> i32;
    fn RegCloseKey(hkey: usize) -> i32;
}

unsafe extern "system" {
    fn RtlCaptureContext(context_record: *mut c_void);
    fn RtlLookupFunctionEntry(
        control_pc: u64,
        image_base: *mut u64,
        history_table: *mut c_void,
    ) -> *const c_void;
    fn RtlVirtualUnwind(
        handler_type: u32,
        image_base: u64,
        control_pc: u64,
        function_entry: *const c_void,
        context_record: *mut c_void,
        handler_data: *mut *mut c_void,
        establisher_frame: *mut u64,
        context_pointers: *mut c_void,
    ) -> *mut c_void;
    fn GetCurrentProcessId() -> u32;
    fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> HANDLE;
    fn Thread32First(h_snapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
    fn Thread32Next(h_snapshot: HANDLE, lpte: *mut ThreadEntry32) -> i32;
    fn Module32FirstW(h_snapshot: HANDLE, lpme: *mut ModuleEntry32W) -> i32;
    fn Module32NextW(h_snapshot: HANDLE, lpme: *mut ModuleEntry32W) -> i32;
    fn OpenThread(dw_desired_access: u32, b_inherit_handle: i32, dw_thread_id: u32) -> HANDLE;
    fn SuspendThread(h_thread: HANDLE) -> u32;
    fn ResumeThread(h_thread: HANDLE) -> u32;
    fn GetThreadContext(h_thread: HANDLE, lp_context: *mut c_void) -> i32;
    fn CloseHandle(h_object: HANDLE) -> i32;
    fn CreateEventW(
        lp_event_attributes: *const c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> HANDLE;
    fn SetEvent(h_event: HANDLE) -> i32;
    fn ResetEvent(h_event: HANDLE) -> i32;
    fn WaitForSingleObject(h_handle: HANDLE, dw_milliseconds: u32) -> u32;
}

const WAIT_TIMEOUT: u32 = 0x0000_0102;
const INFINITE: u32 = 0xFFFF_FFFF;

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

#[repr(C)]
struct ThreadEntry32 {
    dw_size: u32,
    cnt_usage: u32,
    th32_thread_id: u32,
    th32_owner_process_id: u32,
    tp_base_pri: i32,
    tp_delta_pri: i32,
    dw_flags: u32,
}

#[repr(C)]
struct ModuleEntry32W {
    dw_size: u32,
    th32_module_id: u32,
    th32_process_id: u32,
    glblcnt_usage: u32,
    proccnt_usage: u32,
    mod_base_addr: *mut u8,
    mod_base_size: u32,
    h_module: *mut c_void,
    sz_module: [u16; 256],
    sz_exe_path: [u16; 260],
}

#[repr(C, align(16))]
struct AlignedContext(CONTEXT);

/// Matches `BlackboxTeleportState` exported by `gta6_platform.dll!gta6_pc_blackbox_teleport_state`.
#[repr(C)]
#[derive(Clone, Copy)]
struct PlatformTeleportState {
    has_teleport: u8,
    phase: u8,
    _pad: [u8; 2],
    preset_len: u32,
    target_x: f32,
    target_y: f32,
    target_z: f32,
    issued_age_ms: i64,
    settled_age_ms: i64,
    preset_name: [u8; 64],
}

impl Default for PlatformTeleportState {
    fn default() -> Self {
        Self {
            has_teleport: 0,
            phase: 0,
            _pad: [0; 2],
            preset_len: 0,
            target_x: 0.0,
            target_y: 0.0,
            target_z: 0.0,
            issued_age_ms: -1,
            settled_age_ms: -1,
            preset_name: [0; 64],
        }
    }
}

type FnGetTeleportState = unsafe extern "C" fn(*mut PlatformTeleportState) -> u32;
static FN_GET_TP_STATE: OnceLock<Option<FnGetTeleportState>> = OnceLock::new();

fn resolve_tp_state_fn() -> Option<FnGetTeleportState> {
    *FN_GET_TP_STATE.get_or_init(|| unsafe {
        let hm = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if hm.is_null() {
            return None;
        }
        GetProcAddress(hm, b"gta6_pc_blackbox_teleport_state\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnGetTeleportState>(p))
    })
}

static EXIT_CAPTURED: AtomicBool = AtomicBool::new(false);
static EXIT_CAPTURE_DONE: AtomicBool = AtomicBool::new(false);
static PREWARM_MODE: AtomicBool = AtomicBool::new(false);
static SELFCHECK_MODE: AtomicBool = AtomicBool::new(false);
static NONFATAL_PANIC_COUNT: AtomicU32 = AtomicU32::new(0);
static NONFATAL_OOM_COUNT: AtomicU32 = AtomicU32::new(0);

pub fn set_prewarm_mode(v: bool) {
    PREWARM_MODE.store(v, Ordering::Release);
}

#[inline]
pub fn is_prewarm_mode() -> bool {
    PREWARM_MODE.load(Ordering::Acquire)
}

pub fn set_selfcheck_mode(v: bool) {
    SELFCHECK_MODE.store(v, Ordering::Release);
}

#[inline]
pub fn is_selfcheck_mode() -> bool {
    SELFCHECK_MODE.load(Ordering::Acquire)
}

/// Default ON unless `GTA6_BLACKBOX=0` (for explicit A/B overhead measurement).
#[inline]
pub fn enabled() -> bool {
    static EN: OnceLock<bool> = OnceLock::new();
    *EN.get_or_init(|| !std::env::var("GTA6_BLACKBOX").is_ok_and(|v| v.trim() == "0"))
}

fn blackbox_timeout_ms() -> u32 {
    static MS: OnceLock<u32> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("GTA6_BLACKBOX_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|v| v.clamp(500, 30_000))
            .unwrap_or(4_000)
    })
}

fn diag_hang_dump_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("GTA6_DIAG_BLACKBOX_HANG_DUMP_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

// =============================================================================
// 1. Lock-Free Active Worker-Thread Operation Table (128 slots, seqlock, 0 alloc)
// =============================================================================

pub const OP_NONE: u16 = 0;
pub const OP_LOAD_CS: u16 = 1;
pub const OP_LOAD_GFX: u16 = 2;
pub const OP_LOAD_MESH: u16 = 3;
pub const OP_CREATE_CS: u16 = 4;
pub const OP_CREATE_GFX: u16 = 5;
pub const OP_CREATE_MESH: u16 = 6;
pub const OP_CREATE_PLIB: u16 = 7;
pub const OP_STORE_PSO: u16 = 8;
pub const OP_SERIALIZE_PLIB: u16 = 9;
pub const OP_PRESENT: u16 = 10;
pub const OP_WAIT_QUEUE: u16 = 11;
pub const OP_DECOMP: u16 = 12;
pub const OP_BUILD_RTAS: u16 = 13;
pub const OP_TEX_COOKED_UPLOAD: u16 = 14;
pub const OP_SPARSE_UPDATE: u16 = 15;
pub const OP_VMEM_COMMIT: u16 = 16;
pub const OP_VMEM_UNMAP: u16 = 17;
pub const OP_EXEC_CMDLIST: u16 = 19;
pub const OP_DIAG_INJECT: u16 = 21;

pub fn op_name(op: u16) -> &'static str {
    match op {
        OP_LOAD_CS => "LoadComputePipeline",
        OP_LOAD_GFX => "LoadGraphicsPipeline",
        OP_LOAD_MESH => "LoadPipeline(mesh)",
        OP_CREATE_CS => "CreateComputePipelineState",
        OP_CREATE_GFX => "CreateGraphicsPipelineState",
        OP_CREATE_MESH => "CreatePipelineState(mesh)",
        OP_CREATE_PLIB => "CreatePipelineLibrary",
        OP_STORE_PSO => "StorePipeline",
        OP_SERIALIZE_PLIB => "SerializePipelineLibrary",
        OP_PRESENT => "SwapChain::Present",
        OP_WAIT_QUEUE => "WaitQueueSlot",
        OP_DECOMP => "CpuDecomp",
        OP_BUILD_RTAS => "BuildRaytracingAccelerationStructure",
        OP_TEX_COOKED_UPLOAD => "TexCookedUpload",
        OP_SPARSE_UPDATE => "SparseTexUpdate",
        OP_VMEM_COMMIT => "VmemCommit",
        OP_VMEM_UNMAP => "VmemUnmap",
        OP_EXEC_CMDLIST => "ExecuteCommandLists",
        OP_DIAG_INJECT => "DiagInjectWait",
        _ => "Idle",
    }
}

const MAX_ACTIVITY_SLOTS: usize = 128;
const DETAIL_CAP: usize = 96;

struct ThreadActivitySlot {
    tid: AtomicU32, // 0 = unoccupied
    seq: AtomicU64, // odd = writer updating, even = stable
    active: AtomicU8,
    op: AtomicU16,
    detail_len: AtomicU16,
    concurrency: AtomicU32,
    start_us: AtomicU64,
    detail: UnsafeCell<[u8; DETAIL_CAP]>,
}
unsafe impl Sync for ThreadActivitySlot {}

impl ThreadActivitySlot {
    const fn new() -> Self {
        Self {
            tid: AtomicU32::new(0),
            seq: AtomicU64::new(0),
            active: AtomicU8::new(0),
            op: AtomicU16::new(OP_NONE),
            detail_len: AtomicU16::new(0),
            concurrency: AtomicU32::new(0),
            start_us: AtomicU64::new(0),
            detail: UnsafeCell::new([0u8; DETAIL_CAP]),
        }
    }

    #[inline]
    fn write_state(&self, active: u8, op: u16, start_us: u64, conc: u32, detail: &[u8]) {
        let s = self.seq.load(Ordering::Relaxed);
        let odd = s.wrapping_add(1) | 1;
        self.seq.store(odd, Ordering::Release);
        let n = detail.len().min(DETAIL_CAP);
        if n > 0 {
            unsafe {
                let dst = &mut *self.detail.get();
                dst[..n].copy_from_slice(&detail[..n]);
            }
        }
        self.detail_len.store(n as u16, Ordering::Relaxed);
        self.op.store(op, Ordering::Relaxed);
        self.concurrency.store(conc, Ordering::Relaxed);
        self.start_us.store(start_us, Ordering::Relaxed);
        self.active.store(active, Ordering::Relaxed);
        self.seq.store(odd.wrapping_add(1), Ordering::Release);
    }

    fn read_snapshot(&self) -> Option<(u32, u16, u64, u32, String)> {
        let tid = self.tid.load(Ordering::Acquire);
        if tid == 0 || self.active.load(Ordering::Acquire) == 0 {
            return None;
        }
        for _ in 0..4 {
            let s1 = self.seq.load(Ordering::Acquire);
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let act = self.active.load(Ordering::Relaxed);
            if act == 0 {
                return None;
            }
            let op = self.op.load(Ordering::Relaxed);
            let start_us = self.start_us.load(Ordering::Relaxed);
            let conc = self.concurrency.load(Ordering::Relaxed);
            let dlen = (self.detail_len.load(Ordering::Relaxed) as usize).min(DETAIL_CAP);
            let mut copy = [0u8; DETAIL_CAP];
            if dlen > 0 {
                unsafe {
                    let src = &*self.detail.get();
                    copy[..dlen].copy_from_slice(&src[..dlen]);
                }
            }
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 == s2 {
                let txt = String::from_utf8_lossy(&copy[..dlen]).into_owned();
                return Some((tid, op, start_us, conc, txt));
            }
        }
        None
    }
}

static ACTIVITY_SLOTS: [ThreadActivitySlot; MAX_ACTIVITY_SLOTS] =
    [const { ThreadActivitySlot::new() }; MAX_ACTIVITY_SLOTS];

struct TlsSlotRegistration(Option<usize>);

impl Drop for TlsSlotRegistration {
    fn drop(&mut self) {
        if let Some(idx) = self.0 {
            let slot = &ACTIVITY_SLOTS[idx];
            slot.write_state(0, OP_NONE, 0, 0, &[]);
            slot.tid.store(0, Ordering::Release);
        }
    }
}

thread_local! {
    static TLS_ACTIVITY_SLOT: TlsSlotRegistration = {
        let tid = unsafe { GetCurrentThreadId() }.max(1);
        let mut claimed = None;
        for (i, slot) in ACTIVITY_SLOTS.iter().enumerate() {
            if slot.tid.compare_exchange(0, tid, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                claimed = Some(i);
                break;
            }
        }
        TlsSlotRegistration(claimed)
    };
}

/// Zero-heap-allocation RAII worker-thread activity guard.
pub struct ScopedThreadOp {
    slot_idx: Option<usize>,
    prev_active: u8,
    prev_op: u16,
    prev_start_us: u64,
    prev_conc: u32,
    prev_detail_len: usize,
    prev_detail: MaybeUninit<[u8; DETAIL_CAP]>,
}

impl ScopedThreadOp {
    #[inline(always)]
    fn disabled() -> Self {
        Self {
            slot_idx: None,
            prev_active: 0,
            prev_op: OP_NONE,
            prev_start_us: 0,
            prev_conc: 0,
            prev_detail_len: 0,
            prev_detail: MaybeUninit::uninit(),
        }
    }

    #[inline]
    pub fn enter(op: u16, detail: &str, concurrency: u32) -> Self {
        Self::enter_bytes(op, detail.as_bytes(), concurrency)
    }

    /// Formats `detail` via `f` ONLY when `GTA6_BLACKBOX != 0`, avoiding all formatting overhead
    /// when BlackBox is disabled.
    #[inline]
    pub fn enter_fmt<F>(op: u16, concurrency: u32, f: F) -> Self
    where
        F: FnOnce(&mut crate::mem_stats::StackTextBuf<64>),
    {
        if !enabled() {
            return Self::disabled();
        }
        let mut sb = crate::mem_stats::StackTextBuf::<64>::new();
        f(&mut sb);
        Self::enter_bytes(op, sb.as_bytes(), concurrency)
    }

    #[inline]
    pub fn enter_bytes(op: u16, detail: &[u8], concurrency: u32) -> Self {
        if !enabled() {
            return Self::disabled();
        }
        let slot_idx = TLS_ACTIVITY_SLOT.try_with(|r| r.0).ok().flatten();
        let mut prev_active = 0u8;
        let mut prev_op = OP_NONE;
        let mut prev_start_us = 0u64;
        let mut prev_conc = 0u32;
        let mut prev_detail_len = 0usize;
        let mut prev_detail = MaybeUninit::<[u8; DETAIL_CAP]>::uninit();

        if let Some(idx) = slot_idx {
            let slot = &ACTIVITY_SLOTS[idx];
            prev_active = slot.active.load(Ordering::Relaxed);
            if prev_active != 0 {
                prev_op = slot.op.load(Ordering::Relaxed);
                prev_start_us = slot.start_us.load(Ordering::Relaxed);
                prev_conc = slot.concurrency.load(Ordering::Relaxed);
                prev_detail_len = (slot.detail_len.load(Ordering::Relaxed) as usize).min(DETAIL_CAP);
                if prev_detail_len > 0 {
                    unsafe {
                        let src = &*slot.detail.get();
                        std::ptr::copy_nonoverlapping(
                            src.as_ptr(),
                            prev_detail.as_mut_ptr().cast::<u8>(),
                            prev_detail_len,
                        );
                    }
                }
            }
            let now_us = safety::elapsed_us();
            slot.write_state(1, op, now_us, concurrency, detail);
        }

        Self {
            slot_idx,
            prev_active,
            prev_op,
            prev_start_us,
            prev_conc,
            prev_detail_len,
            prev_detail,
        }
    }
}

impl Drop for ScopedThreadOp {
    #[inline]
    fn drop(&mut self) {
        if let Some(idx) = self.slot_idx {
            let slot = &ACTIVITY_SLOTS[idx];
            if self.prev_active != 0 {
                let slice = unsafe {
                    std::slice::from_raw_parts(
                        self.prev_detail.as_ptr().cast::<u8>(),
                        self.prev_detail_len,
                    )
                };
                slot.write_state(
                    1,
                    self.prev_op,
                    self.prev_start_us,
                    self.prev_conc,
                    slice,
                );
            } else {
                slot.write_state(0, OP_NONE, 0, 0, &[]);
            }
        }
    }
}

fn snapshot_active_threads() -> Vec<(u32, u16, u64, u32, String)> {
    let mut out = Vec::with_capacity(16);
    for slot in &ACTIVITY_SLOTS {
        if let Some(s) = slot.read_snapshot() {
            out.push(s);
        }
    }
    out
}

pub fn format_active_threads_from(snaps: &[(u32, u16, u64, u32, String)], now_us: u64) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if snaps.is_empty() {
        out.push_str("  <no tracked worker ops currently active>\n");
        return out;
    }
    for (tid, op, start_us, conc, detail) in snaps {
        let dur_ms = now_us.saturating_sub(*start_us) as f64 / 1000.0;
        let _ = writeln!(
            out,
            "  tid={tid} op={} elapsed_ms={dur_ms:.1} conc={conc} detail=\"{detail}\"",
            op_name(*op),
        );
    }
    out
}

// =============================================================================
// 2. Crash-Time Read-Only Game State (Player Coords + Last Teleport, 0/frame)
// =============================================================================

// Verified RAGE v1.0.2.1 RVAs (same as `diag_teleport.rs`)
const RVA_LOCAL_PLAYER_PED_PTR: usize = 0x0ab5_6e38;
const RVA_LOAD_SCENE_ACTIVE_BYTE: usize = 0x09dd_7d4d;
const RVA_CLOCK_HOURS_U32: usize = 0x0ab5_cdd0;
const RVA_CLOCK_MINUTES_U32: usize = 0x0ab5_cdd4;
const RVA_CLOCK_SECONDS_U32: usize = 0x0ab5_cdd8;

/// Reads game world state strictly at crash time using `VirtualQuery`-guarded memory reads and
/// pure Rust position unpacking (exact match of `0x04dc3790`: `sec_xy * 32.0 + local_xy`), with
/// ZERO calls into `gta6pc.exe` and ZERO per-frame overhead.
fn format_game_state_on_crash() -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(512);
    let base = crate::big0::exe_base();
    let t_anc = crate::present::secs_since_world_anchor();
    match t_anc {
        Some(s) => {
            let _ = writeln!(out, "  WorldAnchor     : t_anc={s:.2}s (in 3D)");
        }
        None => {
            let _ = writeln!(out, "  WorldAnchor     : none (menu/loading)");
        }
    }

    // Read local player ped position & heading safely
    let mut got_pos = false;
    if base >= 0x10000 && is_committed_readable((base + RVA_LOCAL_PLAYER_PED_PTR) as u64, 8) {
        let ped = unsafe { *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const u64) };
        if ped >= 0x10000 && is_committed_readable(ped + 0x44, 0x3c) {
            let mut packed = [0u8; 16];
            unsafe {
                std::ptr::copy_nonoverlapping((ped + 0x70) as *const u8, packed.as_mut_ptr(), 16);
            }
            let x_local = f32::from_le_bytes(packed[0..4].try_into().unwrap());
            let y_local = f32::from_le_bytes(packed[4..8].try_into().unwrap());
            let flat_z = f32::from_le_bytes(packed[8..12].try_into().unwrap());
            let sec_x = i16::from_le_bytes(packed[12..14].try_into().unwrap()) as f32;
            let sec_y = i16::from_le_bytes(packed[14..16].try_into().unwrap()) as f32;
            let flat_x = sec_x * 32.0 + x_local;
            let flat_y = sec_y * 32.0 + y_local;
            let ry = unsafe { *((ped + 0x44) as *const f32) };
            let fy = unsafe { *((ped + 0x54) as *const f32) };
            let hdg = ry.atan2(fy).to_degrees();
            if flat_x.is_finite() && flat_y.is_finite() && flat_z.is_finite() {
                let _ = writeln!(
                    out,
                    "  PlayerPos       : <{flat_x:.3}, {flat_y:.3}, {flat_z:.3}> heading={hdg:.2}deg (ped={ped:#x})"
                );
                got_pos = true;
            }
        }
    }
    if !got_pos {
        let _ = writeln!(out, "  PlayerPos       : 无 (ped=NULL or not in 3D)");
    }

    if base >= 0x10000 && is_committed_readable((base + RVA_CLOCK_HOURS_U32) as u64, 12) {
        let hh = unsafe { *((base + RVA_CLOCK_HOURS_U32) as *const u32) };
        let mm = unsafe { *((base + RVA_CLOCK_MINUTES_U32) as *const u32) };
        let ss = unsafe { *((base + RVA_CLOCK_SECONDS_U32) as *const u32) };
        let ls = if is_committed_readable((base + RVA_LOAD_SCENE_ACTIVE_BYTE) as u64, 1) {
            unsafe { *((base + RVA_LOAD_SCENE_ACTIVE_BYTE) as *const u8) }
        } else {
            0
        };
        let _ = writeln!(
            out,
            "  GameClock/Load  : {:02}:{:02}:{:02} | load_scene_active={ls}",
            hh.min(99),
            mm.min(99),
            ss.min(99)
        );
    }

    // Lock-free read of most recent teleport / load preset from `gta6_platform.dll`
    let mut tp_printed = false;
    if let Some(get_tp) = resolve_tp_state_fn() {
        let mut tp = PlatformTeleportState::default();
        if unsafe { get_tp(&mut tp) } != 0 && tp.has_teleport != 0 {
            let nlen = (tp.preset_len as usize).min(tp.preset_name.len());
            let name = String::from_utf8_lossy(&tp.preset_name[..nlen]);
            let phase_str = match tp.phase {
                1 => "WaitWorldReady",
                2 => "Warping",
                3 => "WaitStreamingSettle",
                4 => "Settled",
                5 => "Failed",
                _ => "None",
            };
            let issued_str = if tp.issued_age_ms >= 0 {
                format!("{:.2}s ago", tp.issued_age_ms as f64 / 1000.0)
            } else {
                "not_issued".to_string()
            };
            let settled_str = if tp.settled_age_ms >= 0 {
                format!("{:.2}s ago", tp.settled_age_ms as f64 / 1000.0)
            } else {
                "not_settled".to_string()
            };
            let _ = writeln!(
                out,
                "  LastTeleport    : preset='{name}' target=({:.3}, {:.3}, {:.3}) phase={phase_str} issued={issued_str} settled={settled_str}",
                tp.target_x, tp.target_y, tp.target_z
            );
            tp_printed = true;
        }
    }
    if !tp_printed {
        let _ = writeln!(out, "  LastTeleport    : 无 (no teleport preset active)");
    }
    out
}

// =============================================================================
// 3. Deadlock-Free Module Snapshot & x64 Stack Unwinder
// =============================================================================

struct ModInfo {
    base: u64,
    end: u64,
    name: String,
}

fn snapshot_modules() -> Vec<ModInfo> {
    const TH32CS_SNAPMODULE: u32 = 0x0000_0008;
    const TH32CS_SNAPMODULE32: u32 = 0x0000_0010;
    let pid = unsafe { GetCurrentProcessId() };
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
    if snap.is_null() || snap as isize == -1 {
        return Vec::new();
    }
    let mut mods = Vec::with_capacity(128);
    let mut me: ModuleEntry32W = unsafe { std::mem::zeroed() };
    me.dw_size = std::mem::size_of::<ModuleEntry32W>() as u32;
    if unsafe { Module32FirstW(snap, &mut me) } != 0 {
        loop {
            let base = me.mod_base_addr as u64;
            let end = base.saturating_add(me.mod_base_size as u64);
            let n = me.sz_module.iter().position(|&c| c == 0).unwrap_or(me.sz_module.len());
            let name = String::from_utf16_lossy(&me.sz_module[..n]);
            mods.push(ModInfo { base, end, name });
            if unsafe { Module32NextW(snap, &mut me) } == 0 {
                break;
            }
        }
    }
    unsafe { CloseHandle(snap) };
    mods.sort_by_key(|m| m.base);
    mods
}

fn resolve_mod_addr(mods: &[ModInfo], addr: u64) -> String {
    if addr < 0x10000 {
        return format!("{addr:#x}");
    }
    let idx = mods.partition_point(|m| m.base <= addr);
    if idx > 0 {
        let m = &mods[idx - 1];
        if addr < m.end {
            return format!("{}+{:#x}", m.name, addr - m.base);
        }
    }
    format!("{addr:#x}")
}

#[inline]
fn is_committed_readable(addr: u64, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let r = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if r == 0 || mbi.State != MEM_COMMIT || (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
        return false;
    }
    let end = (mbi.BaseAddress as u64).saturating_add(mbi.RegionSize as u64);
    addr.saturating_add(len as u64) <= end
}

#[inline]
fn ctx_gpr(c: &CONTEXT, reg_idx: u8) -> u64 {
    match reg_idx {
        0 => c.Rax,
        1 => c.Rcx,
        2 => c.Rdx,
        3 => c.Rbx,
        4 => c.Rsp,
        5 => c.Rbp,
        6 => c.Rsi,
        7 => c.Rdi,
        8 => c.R8,
        9 => c.R9,
        10 => c.R10,
        11 => c.R11,
        12 => c.R12,
        13 => c.R13,
        14 => c.R14,
        15 => c.R15,
        _ => 0,
    }
}

/// Stack-only x64 unwinder (ZERO heap allocation, ZERO loader-lock calls — safe to run while a
/// sibling thread is suspended!). Includes `vzeroupper; ret` Clang epilog handling and stack-bounds
/// guards so corrupted frames never fault.
unsafe fn unwind_ctx_raw(orig: &CONTEXT, out_pcs: &mut [u64]) -> usize {
    let mut uctx = AlignedContext(unsafe { std::ptr::read(orig) });
    let init_rsp = uctx.0.Rsp;
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let got = unsafe {
        VirtualQuery(
            init_rsp as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if got == 0 || mbi.State != MEM_COMMIT {
        if uctx.0.Rip >= 0x10000 && !out_pcs.is_empty() {
            out_pcs[0] = uctx.0.Rip;
            return 1;
        }
        return 0;
    }
    let stack_lo = mbi.BaseAddress as u64;
    let stack_hi = stack_lo.saturating_add(mbi.RegionSize as u64);
    let mut count = 0usize;
    let mut saw_raw_pop = false;

    for depth in 0..out_pcs.len() {
        let pc = uctx.0.Rip;
        if pc < 0x10000 {
            break;
        }
        out_pcs[count] = pc;
        count += 1;

        let mut img_base = 0u64;
        let f_entry = unsafe { RtlLookupFunctionEntry(pc, &mut img_base, std::ptr::null_mut()) };
        let old_rsp = uctx.0.Rsp;
        if old_rsp < stack_lo
            || old_rsp + 16 > stack_hi
            || (old_rsp & 7) != 0
            || !is_committed_readable(old_rsp, 16)
        {
            break;
        }

        if is_committed_readable(pc, 32) {
            let b = unsafe { std::slice::from_raw_parts(pc as *const u8, 32) };
            let (mut i, mut d, mut stepped) = (0usize, 0u64, false);
            for _ in 0..12 {
                if i + 4 <= 32 && b[i..i + 4] == [0xC5, 0xF8, 0x77, 0xC3] {
                    let sp = old_rsp.saturating_add(d);
                    if sp + 8 <= stack_hi {
                        uctx.0.Rip = unsafe { *(sp as *const u64) };
                        uctx.0.Rsp = sp + 8;
                        stepped = true;
                    }
                    break;
                }
                if i + 4 <= 32 && b[i..i + 3] == [0x48, 0x83, 0xC4] {
                    d = d.saturating_add(b[i + 3] as i8 as i64 as u64);
                    i += 4;
                } else if i + 7 <= 32 && b[i..i + 3] == [0x48, 0x81, 0xC4] {
                    d = d.saturating_add(
                        i32::from_le_bytes([b[i + 3], b[i + 4], b[i + 5], b[i + 6]]) as i64 as u64,
                    );
                    i += 7;
                } else if i < 32 && (0x58..=0x5F).contains(&b[i]) {
                    d += 8;
                    i += 1;
                } else if i + 2 <= 32
                    && (b[i] == 0x41 || b[i] == 0x49)
                    && (0x58..=0x5F).contains(&b[i + 1])
                {
                    d += 8;
                    i += 2;
                } else {
                    break;
                }
            }
            if stepped {
                continue;
            }
        }

        if f_entry.is_null() {
            uctx.0.Rip = unsafe { *(old_rsp as *const u64) };
            uctx.0.Rsp = old_rsp + 8;
            saw_raw_pop = true;
        } else {
            let begin_rva = unsafe { *(f_entry as *const u32) };
            let unwind_rva = unsafe { *((f_entry as *const u32).add(2)) } & !1;
            if unwind_rva != 0 && is_committed_readable(img_base + unwind_rva as u64, 4) {
                let uptr = (img_base + unwind_rva as u64) as *const u8;
                let prolog_sz = unsafe { *uptr.add(1) } as u64;
                let code_cnt = unsafe { *uptr.add(2) } as usize;
                let frame_byte = unsafe { *uptr.add(3) };
                let frame_reg = frame_byte & 0x0F;
                if frame_reg != 0 {
                    if saw_raw_pop {
                        break;
                    }
                    let fp_val = ctx_gpr(&uctx.0, frame_reg);
                    let frame_off = ((frame_byte >> 4) as u64) * 16;
                    let est_rsp = fp_val.wrapping_sub(frame_off);
                    if (fp_val & 7) != 0
                        || fp_val < stack_lo
                        || fp_val > stack_hi
                        || est_rsp < stack_lo
                        || est_rsp + 16 > stack_hi
                    {
                        break;
                    }
                } else if pc.saturating_sub(img_base + begin_rva as u64) >= prolog_sz
                    && is_committed_readable(uptr as u64 + 4, code_cnt * 2)
                {
                    let codes = unsafe { uptr.add(4) as *const u16 };
                    let mut total = 0u64;
                    let mut idx = 0usize;
                    while idx < code_cnt {
                        let raw = unsafe { *codes.add(idx) };
                        let op = ((raw >> 8) & 0x0F) as u8;
                        let info = ((raw >> 12) & 0x0F) as u64;
                        match op {
                            0 => {
                                total = total.saturating_add(8);
                                idx += 1;
                            }
                            1 if info == 0 && idx + 1 < code_cnt => {
                                total = total
                                    .saturating_add((unsafe { *codes.add(idx + 1) } as u64) * 8);
                                idx += 2;
                            }
                            1 if info == 1 && idx + 2 < code_cnt => {
                                total = total.saturating_add(
                                    (unsafe { *codes.add(idx + 1) } as u64)
                                        | ((unsafe { *codes.add(idx + 2) } as u64) << 16),
                                );
                                idx += 3;
                            }
                            2 => {
                                total = total.saturating_add(info * 8 + 8);
                                idx += 1;
                            }
                            4 | 8 => idx += 2,
                            5 | 9 => idx += 3,
                            10 => {
                                total = total.saturating_add(if info == 0 { 40 } else { 48 });
                                idx += 1;
                            }
                            _ => idx += 1,
                        }
                    }
                    if old_rsp.saturating_add(total).saturating_add(8) > stack_hi {
                        break;
                    }
                }
            }
            let mut hdata: *mut c_void = std::ptr::null_mut();
            let mut est_frame = 0u64;
            unsafe {
                RtlVirtualUnwind(
                    0,
                    img_base,
                    pc,
                    f_entry,
                    (&mut uctx.0 as *mut CONTEXT).cast(),
                    &mut hdata,
                    &mut est_frame,
                    std::ptr::null_mut(),
                );
            }
            if uctx.0.Rsp <= old_rsp && depth > 0 {
                break;
            }
            if uctx.0.Rsp > stack_hi {
                break;
            }
        }
    }
    count
}

fn format_exception_section(mods: &[ModInfo], exc_ptrs: *mut c_void, include_stack: bool) -> String {
    use std::fmt::Write as _;
    if exc_ptrs.is_null() {
        return "  <no SEH EXCEPTION_POINTERS (non-SEH exit: panic / watchdog / DeviceRemoved / OOM)>\n"
            .to_string();
    }
    let mut out = String::with_capacity(1024);
    unsafe {
        let ep = exc_ptrs as *const EXCEPTION_POINTERS;
        let rec = (*ep).ExceptionRecord;
        let ctx = (*ep).ContextRecord;
        if rec.is_null() || ctx.is_null() {
            return "  <null ExceptionRecord or ContextRecord>\n".to_string();
        }
        let code = (*rec).ExceptionCode as u32;
        let addr = (*rec).ExceptionAddress as u64;
        let rip = (*ctx).Rip;
        let loc_addr = if mods.is_empty() {
            format!("{addr:#018x}")
        } else {
            format!("{} ({addr:#018x})", resolve_mod_addr(mods, addr))
        };
        let loc_rip = if mods.is_empty() {
            format!("{rip:#018x}")
        } else {
            format!("{} ({rip:#018x})", resolve_mod_addr(mods, rip))
        };
        let av = if code == 0xC000_0005 && (*rec).NumberParameters >= 2 {
            let rw = match (*rec).ExceptionInformation[0] {
                0 => "READ",
                1 => "WRITE",
                8 => "DEP_EXEC",
                _ => "ACCESS",
            };
            format!(" ({rw} target={:#018x})", (*rec).ExceptionInformation[1])
        } else if code == 0xC000_00FD {
            " (STACK_OVERFLOW)".to_string()
        } else {
            String::new()
        };
        let _ = writeln!(out, "  ExceptionCode   : {code:#010x}{av}");
        let _ = writeln!(out, "  ExceptionAddress: {loc_addr}");
        let _ = writeln!(out, "  FaultingRIP     : {loc_rip}");
        let _ = writeln!(
            out,
            "  Registers       : RSP={:#018x} RBP={:#018x} RAX={:#018x} RBX={:#018x}",
            (*ctx).Rsp, (*ctx).Rbp, (*ctx).Rax, (*ctx).Rbx
        );
        let _ = writeln!(
            out,
            "                    RCX={:#018x} RDX={:#018x} RSI={:#018x} RDI={:#018x}",
            (*ctx).Rcx, (*ctx).Rdx, (*ctx).Rsi, (*ctx).Rdi
        );
        let _ = writeln!(
            out,
            "                    R8 ={:#018x} R9 ={:#018x} R10={:#018x} R11={:#018x}",
            (*ctx).R8, (*ctx).R9, (*ctx).R10, (*ctx).R11
        );
        let _ = writeln!(
            out,
            "                    R12={:#018x} R13={:#018x} R14={:#018x} R15={:#018x}",
            (*ctx).R12, (*ctx).R13, (*ctx).R14, (*ctx).R15
        );
        if is_committed_readable(rip, 16) {
            let mut ib = [0u8; 16];
            std::ptr::copy_nonoverlapping(rip as *const u8, ib.as_mut_ptr(), 16);
            let _ = writeln!(out, "  RIP Bytes       : {:02x?}", ib);
        }
        if include_stack {
            let mut pcs = [0u64; 32];
            let n = unwind_ctx_raw(&*ctx, &mut pcs);
            let _ = writeln!(out, "  FaultingStack ({n} frames):");
            for (i, &pc) in pcs[..n].iter().enumerate() {
                let _ = writeln!(out, "    #{i:02} {}", resolve_mod_addr(mods, pc));
            }
        }
    }
    out
}

fn capture_all_thread_stacks(
    mods: &[ModInfo],
    trigger_tid: u32,
    self_tid: u32,
    exc_ptrs: *mut c_void,
    active_ops: &[(u32, u16, u64, u32, String)],
    now_us: u64,
) -> String {
    use std::fmt::Write as _;
    let pid = unsafe { GetCurrentProcessId() };
    let mut tids = Vec::with_capacity(96);
    let snap = unsafe { CreateToolhelp32Snapshot(0x0000_0004, 0) };
    if !snap.is_null() && snap as isize != -1 {
        let mut te = ThreadEntry32 {
            dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
            cnt_usage: 0,
            th32_thread_id: 0,
            th32_owner_process_id: 0,
            tp_base_pri: 0,
            tp_delta_pri: 0,
            dw_flags: 0,
        };
        if unsafe { Thread32First(snap, &mut te) } != 0 {
            loop {
                if te.th32_owner_process_id == pid {
                    tids.push(te.th32_thread_id);
                }
                if unsafe { Thread32Next(snap, &mut te) } == 0 {
                    break;
                }
            }
        }
        unsafe { CloseHandle(snap) };
    }
    if !tids.contains(&trigger_tid) {
        tids.insert(0, trigger_tid);
    }

    let mut out = String::with_capacity(8192);
    let _ = writeln!(out, "  TotalThreads={}", tids.len());
    for tid in tids {
        let mut pcs = [0u64; 24];
        let n = if tid == trigger_tid
            && !exc_ptrs.is_null()
            && unsafe { !(*(exc_ptrs as *const EXCEPTION_POINTERS)).ContextRecord.is_null() }
        {
            unsafe {
                let ctx = (*(exc_ptrs as *const EXCEPTION_POINTERS)).ContextRecord;
                unwind_ctx_raw(&*ctx, &mut pcs)
            }
        } else if tid == self_tid {
            unsafe {
                let mut c: AlignedContext = std::mem::zeroed();
                RtlCaptureContext((&mut c.0 as *mut CONTEXT).cast());
                unwind_ctx_raw(&c.0, &mut pcs)
            }
        } else {
            // THREAD_SUSPEND_RESUME (0x02) | THREAD_GET_CONTEXT (0x08) | THREAD_QUERY_INFORMATION (0x40)
            let h = unsafe { OpenThread(0x004A, 0, tid) };
            if h.is_null() {
                0
            } else {
                let mut got_n = 0usize;
                if unsafe { SuspendThread(h) } != u32::MAX {
                    let mut tctx: AlignedContext = unsafe { std::mem::zeroed() };
                    tctx.0.ContextFlags = 0x0010_0003; // CONTEXT_AMD64 | CONTROL | INTEGER
                    if unsafe { GetThreadContext(h, (&mut tctx.0 as *mut CONTEXT).cast()) } != 0 {
                        // Zero heap alloc & zero loader-lock calls while thread is suspended!
                        got_n = unsafe { unwind_ctx_raw(&tctx.0, &mut pcs) };
                    }
                    unsafe { ResumeThread(h) };
                }
                unsafe { CloseHandle(h) };
                got_n
            }
        };

        let marker = if tid == trigger_tid { "*" } else { " " };
        let op_tag = active_ops
            .iter()
            .find(|(t, _, _, _, _)| *t == tid)
            .map(|(_, op, start_us, conc, detail)| {
                let ms = now_us.saturating_sub(*start_us) as f64 / 1000.0;
                format!(" [op={} {ms:.1}ms c={conc} \"{detail}\"]", op_name(*op))
            })
            .unwrap_or_default();

        let _ = write!(out, "  {marker}tid={tid:5}{op_tag}: ");
        if n == 0 {
            let _ = writeln!(out, "<no frames>");
        } else {
            for (i, &pc) in pcs[..n].iter().enumerate() {
                if i > 0 {
                    out.push_str(" <- ");
                }
                out.push_str(&resolve_mod_addr(mods, pc));
            }
            out.push('\n');
        }
    }
    out
}

// =============================================================================
// 4. One-Shot Startup Environment Snapshot (`build/env_snapshot-YYYYMMDD-HHMMSS-{pid}.txt`)
// =============================================================================

fn format_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn system_time_to_unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CacheDirStats {
    pub exists: bool,
    pub file_count: u64,
    pub total_bytes: u64,
    pub oldest_utc: Option<u64>,
    pub newest_utc: Option<u64>,
    pub top_files: Vec<(u64, String, u64)>,
}

pub(crate) fn vendor_shader_cache_dirs_from(
    local_app: &Path,
    vendor_id: u32,
    is_warp: bool,
) -> Vec<PathBuf> {
    if local_app.as_os_str().is_empty() {
        return Vec::new();
    }
    let mut dirs = Vec::with_capacity(4);
    if !is_warp && vendor_id == 0x10de {
        dirs.push(local_app.join("NVIDIA").join("DXCache"));
        if let Some(app_data) = local_app.parent() {
            dirs.push(
                app_data
                    .join("LocalLow")
                    .join("NVIDIA")
                    .join("PerDriverVersion")
                    .join("DXCache"),
            );
        }
        dirs.push(local_app.join("NVIDIA").join("GLCache"));
        let nv_legacy = local_app.join("NVIDIA Corporation").join("NV_Cache");
        if nv_legacy.exists() {
            dirs.push(nv_legacy);
        }
        dirs.push(local_app.join("D3DSCache"));
    } else if !is_warp && vendor_id == 0x1002 {
        dirs.push(local_app.join("AMD").join("DxcCache"));
        dirs.push(local_app.join("AMD").join("DxCache"));
        dirs.push(local_app.join("D3DSCache"));
    } else if !is_warp && vendor_id == 0x8086 {
        dirs.push(local_app.join("Intel").join("ShaderCache"));
        dirs.push(local_app.join("D3DSCache"));
    } else {
        dirs.push(local_app.join("D3DSCache"));
    }
    dirs
}

pub(crate) fn vendor_shader_cache_dirs(vendor_id: u32, is_warp: bool) -> Vec<PathBuf> {
    let local_app = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default();
    vendor_shader_cache_dirs_from(&local_app, vendor_id, is_warp)
}

pub(crate) fn scan_cache_dir_stats(dir: &Path) -> CacheDirStats {
    if !dir.exists() {
        return CacheDirStats::default();
    }
    let mut stats = CacheDirStats {
        exists: true,
        ..Default::default()
    };
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(meta) = ent.metadata() else { continue };
            if meta.is_dir() {
                stack.push(p);
                continue;
            }
            let sz = meta.len();
            let mt = meta.modified().map(system_time_to_unix).unwrap_or(0);
            stats.file_count += 1;
            stats.total_bytes = stats.total_bytes.saturating_add(sz);
            if mt > 0 {
                stats.oldest_utc = Some(stats.oldest_utc.map_or(mt, |o| o.min(mt)));
                stats.newest_utc = Some(stats.newest_utc.map_or(mt, |n| n.max(mt)));
            }
            if stats.top_files.len() < 3 || sz > stats.top_files.last().map_or(0, |x| x.0) {
                let rel = p
                    .strip_prefix(dir)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .into_owned();
                stats.top_files.push((sz, rel, mt));
                stats.top_files.sort_by(|a, b| b.0.cmp(&a.0));
                stats.top_files.truncate(3);
            }
        }
    }
    stats
}

pub(crate) fn format_cache_dir_deltas(
    dirs: &[PathBuf],
    before: &[CacheDirStats],
    after: &[CacheDirStats],
) -> String {
    let mut parts = Vec::with_capacity(dirs.len());
    for ((dir, b), a) in dirs.iter().zip(before.iter()).zip(after.iter()) {
        let dir_s = dir.to_string_lossy();
        let label = if dir_s.contains("PerDriverVersion") {
            "NV_PerDriver_DXCache"
        } else {
            dir.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("cache")
        };
        if !b.exists && !a.exists {
            parts.push(format!("{label}:<missing>"));
            continue;
        }
        let b_mb = b.total_bytes as f64 / (1024.0 * 1024.0);
        let a_mb = a.total_bytes as f64 / (1024.0 * 1024.0);
        let d_mb = (a.total_bytes as i128 - b.total_bytes as i128) as f64 / (1024.0 * 1024.0);
        let d_files = a.file_count as i64 - b.file_count as i64;
        parts.push(format!(
            "{label}:{b_mb:.2}M({}f)->{a_mb:.2}M({}f)[{d_mb:+.2}M,{d_files:+}f]",
            b.file_count, a.file_count
        ));
    }
    if parts.is_empty() {
        "<none>".to_string()
    } else {
        parts.join("; ")
    }
}

struct DriverCacheBaseline {
    dirs: Vec<PathBuf>,
    before: Vec<CacheDirStats>,
}

static DRIVER_CACHE_BASELINE: OnceLock<DriverCacheBaseline> = OnceLock::new();

/// Captures the boot-time driver shader cache directory sizes (`D3DSCache`/`DXCache`/`DxcCache`)
/// once right after device creation so `PSO_CACHE_AUDIT` can report exact process-lifetime deltas.
pub(crate) fn record_driver_cache_baseline(vendor_id: u32, is_warp: bool) {
    let _ = DRIVER_CACHE_BASELINE.get_or_init(|| {
        let dirs = vendor_shader_cache_dirs(vendor_id, is_warp);
        let before = dirs.iter().map(|d| scan_cache_dir_stats(d)).collect();
        DriverCacheBaseline { dirs, before }
    });
}

/// Rescans the baseline driver shader cache directories and formats the delta since boot.
/// Intended ONLY for lifecycle checkpoints (`WORLD_ANCHOR`, exit, post-release) — never per frame.
pub(crate) fn sample_driver_cache_delta_since_boot() -> Option<String> {
    let base = DRIVER_CACHE_BASELINE.get()?;
    let after: Vec<CacheDirStats> = base.dirs.iter().map(|d| scan_cache_dir_stats(d)).collect();
    Some(format_cache_dir_deltas(&base.dirs, &base.before, &after))
}

pub(crate) fn format_cache_dir_stats(dir: &Path, stats: &CacheDirStats) -> String {
    use std::fmt::Write as _;
    if !stats.exists {
        return format!("  {} : <missing>\n", dir.display());
    }
    let mut out = String::new();
    let old_s = stats
        .oldest_utc
        .map_or_else(|| "<none>".to_string(), format_unix_utc);
    let new_s = stats
        .newest_utc
        .map_or_else(|| "<none>".to_string(), format_unix_utc);
    let _ = writeln!(
        out,
        "  {} : files={} total_bytes={} ({:.2} MiB) oldest={old_s} newest={new_s}",
        dir.display(),
        stats.file_count,
        stats.total_bytes,
        stats.total_bytes as f64 / (1024.0 * 1024.0),
    );
    for (sz, rel, mt) in &stats.top_files {
        let _ = writeln!(
            out,
            "    top: {rel} ({:.2} MiB, mtime={})",
            *sz as f64 / (1024.0 * 1024.0),
            if *mt > 0 {
                format_unix_utc(*mt)
            } else {
                "<unknown>".into()
            },
        );
    }
    out
}

fn reg_read_bytes_hklm(subkey: &str, value_name: &str) -> Option<(u32, Vec<u8>)> {
    const HKEY_LOCAL_MACHINE: usize = 0x8000_0002;
    const KEY_READ: u32 = 0x20019;
    let sub_w: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
    let val_w: Vec<u16> = value_name.encode_utf16().chain(Some(0)).collect();
    let mut hkey: usize = 0;
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_w.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return None;
    }
    let mut ty: u32 = 0;
    let mut buf = [0u8; 64];
    let mut cb = buf.len() as u32;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr(),
            &mut cb,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc == 0 {
        Some((ty, buf[..(cb as usize).min(buf.len())].to_vec()))
    } else {
        None
    }
}

#[repr(C)]
struct NvDrsSettingV1 {
    raw: [u8; 12320],
}

impl NvDrsSettingV1 {
    const VER1: u32 = 0x10000 | 12320;

    fn new(id: u32) -> Self {
        let mut s = Self { raw: [0u8; 12320] };
        s.raw[0..4].copy_from_slice(&Self::VER1.to_le_bytes());
        s.raw[4100..4104].copy_from_slice(&id.to_le_bytes());
        s
    }

    fn setting_type(&self) -> u32 {
        u32::from_le_bytes(self.raw[4104..4108].try_into().unwrap())
    }

    fn setting_location(&self) -> u32 {
        u32::from_le_bytes(self.raw[4108..4112].try_into().unwrap())
    }

    fn is_current_predefined(&self) -> u32 {
        u32::from_le_bytes(self.raw[4112..4116].try_into().unwrap())
    }

    fn u32_predefined(&self) -> u32 {
        u32::from_le_bytes(self.raw[4120..4124].try_into().unwrap())
    }

    fn u32_value(&self) -> u32 {
        u32::from_le_bytes(self.raw[8220..8224].try_into().unwrap())
    }
}

fn decode_nvidia_cache_size(v: u32) -> String {
    match v {
        0 => "0 (Driver Default / 0 MB)".to_string(),
        0xFFFF_FFFF => "0xFFFFFFFF (Unlimited)".to_string(),
        _ => format!("{v} MB ({:.2} GiB, {v:#010x})", v as f64 / 1024.0),
    }
}

/// READ-ONLY NVIDIA NVAPI DRS query for Shader Disk Cache cap/enable settings.
/// Strictly read-only (never modifies or saves DRS profiles); only called on NVIDIA hardware
/// adapters (`vendor_id == 0x10de && !is_warp`); all failures are recorded silently.
fn query_nvidia_cache_limit_readonly() -> String {
    use std::fmt::Write as _;

    type FnQuery = unsafe extern "C" fn(u32) -> *const c_void;
    type FnInit = unsafe extern "C" fn() -> i32;
    type FnCreate = unsafe extern "C" fn(*mut *mut c_void) -> i32;
    type FnSession = unsafe extern "C" fn(*mut c_void) -> i32;
    type FnBaseProf = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
    type FnFindProf = unsafe extern "C" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32;
    type FnGetSet = unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut NvDrsSettingV1) -> i32;

    let dll_w: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
    let hm = unsafe {
        LoadLibraryExW(
            dll_w.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if hm.is_null() {
        return "  nvapi64.dll: not loaded (unavailable)\n".to_string();
    }
    let mut out = String::new();
    unsafe {
        let Some(qi_ptr) = GetProcAddress(hm, b"nvapi_QueryInterface\0".as_ptr()) else {
            FreeLibrary(hm);
            return "  nvapi64.dll: missing nvapi_QueryInterface\n".to_string();
        };
        let qi: FnQuery = std::mem::transmute(qi_ptr);
        macro_rules! nv {
            ($id:expr, $ty:ty) => {{
                let p = qi($id);
                if p.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<*const c_void, $ty>(p))
                }
            }};
        }
        let (
            Some(init),
            Some(create),
            Some(load),
            Some(destroy),
            Some(get_base),
            Some(find),
            Some(get_set),
        ) = (
            nv!(0x0150_e828, FnInit),
            nv!(0x0694_d52e, FnCreate),
            nv!(0x375d_bd6b, FnSession),
            nv!(0xdad9_cff8, FnSession),
            nv!(0xda84_66a0, FnBaseProf),
            nv!(0x7e4a_9a0b, FnFindProf),
            nv!(0x73bf_8338, FnGetSet),
        ) else {
            FreeLibrary(hm);
            return "  nvapi64.dll: missing DRS query entry points\n".to_string();
        };
        let st = init();
        if st != 0 {
            FreeLibrary(hm);
            return format!("  nvapi64.dll: NvAPI_Initialize status={st}\n");
        }
        let mut sess: *mut c_void = std::ptr::null_mut();
        let st = create(&mut sess);
        if st != 0 || sess.is_null() {
            FreeLibrary(hm);
            return format!("  nvapi64.dll: DRS_CreateSession status={st}\n");
        }
        let lst = load(sess);
        if lst != 0 {
            let _ = destroy(sess);
            FreeLibrary(hm);
            return format!("  nvapi64.dll: DRS_LoadSettings status={lst}\n");
        }

        let dump_profile = |out: &mut String, label: &str, prof: *mut c_void| {
            let _ = writeln!(out, "  profile={label} (read-only):");
            for &(sid, sname) in &[
                (0x00AC_8497u32, "PS_SHADERDISKCACHE_MAX_SIZE"),
                (0x0019_8FFFu32, "PS_SHADERDISKCACHE"),
                (0x001A_BC0Fu32, "SHADER_HEAP"),
            ] {
                let mut s = NvDrsSettingV1::new(sid);
                let rc = get_set(sess, prof, sid, &mut s);
                if rc == 0 {
                    let val = s.u32_value();
                    let extra = if sid == 0x00AC_8497 {
                        format!(" [{}]", decode_nvidia_cache_size(val))
                    } else if sid == 0x0019_8FFF {
                        format!(" [{}]", if val == 0 { "Off" } else { "On" })
                    } else {
                        String::new()
                    };
                    let _ = writeln!(
                        out,
                        "    {sname} ({sid:#010x}) = {val:#010x} (type={} loc={} predef={} predef_val={:#010x}){extra}",
                        s.setting_type(),
                        s.setting_location(),
                        s.is_current_predefined(),
                        s.u32_predefined(),
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "    {sname} ({sid:#010x}) = <driver-default / unset> (status={rc})"
                    );
                }
            }
        };

        let mut base_prof: *mut c_void = std::ptr::null_mut();
        let bst = get_base(sess, &mut base_prof);
        if bst == 0 && !base_prof.is_null() {
            dump_profile(&mut out, "GlobalBaseProfile", base_prof);
        } else {
            let _ = writeln!(out, "  profile=GlobalBaseProfile: GetBaseProfile status={bst}");
        }

        for profile_name in ["snap", "snap.exe"] {
            let mut pname = [0u16; 2048];
            for (i, ch) in profile_name.encode_utf16().take(2047).enumerate() {
                pname[i] = ch;
            }
            let mut app_prof: *mut c_void = std::ptr::null_mut();
            let fst = find(sess, pname.as_ptr(), &mut app_prof);
            if fst == 0 && !app_prof.is_null() {
                dump_profile(&mut out, profile_name, app_prof);
            } else {
                let _ = writeln!(out, "  profile='{profile_name}': FindProfile status={fst}");
            }
        }

        let _ = destroy(sess);
        FreeLibrary(hm);
    }
    out
}

fn query_amd_cache_limit_readonly() -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut found = false;
    for idx in 0..8u32 {
        let key = format!(
            r"SYSTEM\CurrentControlSet\Control\Class\{{4d36e968-e325-11ce-bfc1-08002be10318}}\{idx:04}\UMD"
        );
        if let Some((ty, bytes)) = reg_read_bytes_hklm(&key, "ShaderCache") {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let _ = writeln!(
                out,
                "  HKLM\\...\\{idx:04}\\UMD\\ShaderCache = 0x{hex} (reg_type={ty})"
            );
            found = true;
            break;
        }
    }
    if !found {
        out.push_str("  AMD ShaderCache registry key: <not found / driver-default>\n");
    }
    out.push_str("  AMD DxcCache size cap: driver-managed (no fixed user MB limit exposed)\n");
    out
}

fn current_exe_info() -> (String, u64, u32) {
    let mut wbuf = [0u16; 520];
    let n = unsafe { GetModuleFileNameW(std::ptr::null_mut(), wbuf.as_mut_ptr(), wbuf.len() as u32) } as usize;
    let path = if n > 0 && n <= wbuf.len() {
        String::from_utf16_lossy(&wbuf[..n])
    } else {
        "<unknown>".to_string()
    };
    let mut file_size = 0u64;
    let mut pe_ts = 0u32;
    if let Ok(mut f) = File::open(&path) {
        use std::io::{Read, Seek, SeekFrom};
        if let Ok(md) = f.metadata() {
            file_size = md.len();
        }
        let mut dos = [0u8; 64];
        if f.read_exact(&mut dos).is_ok() && &dos[0..2] == b"MZ" {
            let pe_off = u32::from_le_bytes(dos[60..64].try_into().unwrap()) as u64;
            let mut pe_hdr = [0u8; 16];
            if f.seek(SeekFrom::Start(pe_off)).is_ok()
                && f.read_exact(&mut pe_hdr).is_ok()
                && &pe_hdr[0..4] == b"PE\0\0"
            {
                pe_ts = u32::from_le_bytes(pe_hdr[8..12].try_into().unwrap());
            }
        }
    }
    (path, file_size, pe_ts)
}

pub fn write_env_snapshot(caps: &AdapterCaps) {
    if !enabled() {
        return;
    }
    static WRITTEN: OnceLock<()> = OnceLock::new();
    WRITTEN.get_or_init(|| {
        use std::fmt::Write as _;
        let mut s = String::with_capacity(2048);
        let now_utc = format_unix_utc(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        );
        let ts_tag = safety::local_timestamp_tag();
        let (exe_path, exe_size, pe_ts) = current_exe_info();
        let pid = std::process::id();
        let mut os_info = RtlOsVersionInfoW {
            dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        let os_ok = unsafe { RtlGetVersion(&mut os_info) } == 0;
        let d = caps.driver;
        let drv_ver = format!(
            "{}.{}.{}.{}",
            d >> 48,
            (d >> 32) & 0xffff,
            (d >> 16) & 0xffff,
            d & 0xffff
        );
        let mode_label = if is_selfcheck_mode() {
            "prewarm-selfcheck (--prewarm-selfcheck)"
        } else if is_prewarm_mode() {
            "prewarm (--prewarm-pso)"
        } else {
            "game"
        };
        let _ = writeln!(s, "=== snap BlackBox Environment Snapshot ===");
        let _ = writeln!(s, "Mode        : {mode_label}");
        let _ = writeln!(s, "CapturedUtc : {now_utc}");
        let _ = writeln!(s, "PID         : {pid}");
        let _ = writeln!(s, "ExePath     : {exe_path}");
        let _ = writeln!(s, "ExeSize     : {exe_size} bytes (PE TimeDateStamp={pe_ts:#010x})");
        let _ = writeln!(s, "{}", crate::adapter::format_d3d12_core_summary());
        if os_ok {
            let _ = writeln!(
                s,
                "OS          : Windows {}.{}.{}",
                os_info.dw_major_version, os_info.dw_minor_version, os_info.dw_build_number
            );
        }
        let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
            let gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
            let _ = writeln!(
                s,
                "SystemRAM   : total={:.2} GiB avail={:.2} GiB | PageFile={:.2}/{:.2} GiB",
                gib(ms.ullTotalPhys),
                gib(ms.ullAvailPhys),
                gib(ms.ullAvailPageFile),
                gib(ms.ullTotalPageFile),
            );
        }
        let eff_vendor = caps.effective_vendor_id();
        let _ = writeln!(
            s,
            "Adapter     : '{}' (Vendor={:#06x}, EffectiveVendor={:#06x}, Device={:#06x}, WARP={}, Driver={drv_ver}, Wave={})",
            caps.name, caps.vendor_id, eff_vendor, caps.device_id, caps.is_warp, caps.wave()
        );
        let third_party = crate::adapter::format_third_party_interference_lines(caps);
        if !third_party.is_empty() {
            for line in third_party.lines() {
                let _ = writeln!(s, "ThirdParty  : {line}");
            }
        }
        let _ = writeln!(s, "Config      : {}", safety::format_effective_config());

        // Driver shader cache directories & app v6 pipeline library size/mtime
        let _ = writeln!(s);
        let _ = writeln!(s, "[DriverShaderCacheDirs]");
        let cache_dirs = vendor_shader_cache_dirs(eff_vendor, caps.is_warp);
        if cache_dirs.is_empty() {
            let _ = writeln!(s, "  <LOCALAPPDATA unset>");
        } else {
            let mut before_stats = Vec::with_capacity(cache_dirs.len());
            for dir in &cache_dirs {
                let stats = scan_cache_dir_stats(dir);
                s.push_str(&format_cache_dir_stats(dir, &stats));
                before_stats.push(stats);
            }
            let _ = DRIVER_CACHE_BASELINE.set(DriverCacheBaseline {
                dirs: cache_dirs,
                before: before_stats,
            });
        }
        let plib_path = crate::pipeline::pso_cache_path_for(caps.is_warp, caps.wave());
        if let Ok(meta) = std::fs::metadata(&plib_path) {
            let mt = meta.modified().map(system_time_to_unix).unwrap_or(0);
            let _ = writeln!(
                s,
                "  app_pso_cache: {} ({} bytes / {:.2} MiB, mtime={})",
                plib_path.display(),
                meta.len(),
                meta.len() as f64 / (1024.0 * 1024.0),
                if mt > 0 {
                    format_unix_utc(mt)
                } else {
                    "<unknown>".into()
                },
            );
        } else {
            let _ = writeln!(s, "  app_pso_cache: {} (<missing>)", plib_path.display());
        }

        // Read-only driver shader cache cap (NVAPI only on NVIDIA hardware adapters)
        let _ = writeln!(s);
        let _ = writeln!(s, "[DriverShaderCacheLimit (Read-Only)]");
        if !caps.is_warp && eff_vendor == 0x10de {
            s.push_str(&query_nvidia_cache_limit_readonly());
        } else if !caps.is_warp && eff_vendor == 0x1002 {
            s.push_str(&query_amd_cache_limit_readonly());
        } else {
            let _ = writeln!(s, "  <N/A for WARP or non-NVIDIA/AMD adapter>");
        }

        let snap_prefix = if is_selfcheck_mode() {
            "env_snapshot_selfcheck"
        } else if is_prewarm_mode() {
            "env_snapshot_prewarm"
        } else {
            "env_snapshot"
        };
        let path = safety::build_dir().join(format!("{snap_prefix}-{ts_tag}-{pid}.txt"));
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let _ = std::fs::write(&path, s.as_bytes());
    });
}

// =============================================================================
// 5. Pre-Created Dedicated Dumper Thread + Two-Stage Timeout-Safe Forensics
// =============================================================================

#[repr(C)]
#[derive(Clone, Copy)]
struct DumpRequest {
    reason_buf: [u8; 160],
    reason_len: usize,
    prefix_buf: [u8; 32],
    prefix_len: usize,
    exit_code: u32,
    trigger_tid: u32,
    allow_com: bool,
    write_minidump: bool,
    is_fatal: bool,
    exc_ptrs: usize,
}

impl DumpRequest {
    const fn empty() -> Self {
        Self {
            reason_buf: [0; 160],
            reason_len: 0,
            prefix_buf: [0; 32],
            prefix_len: 0,
            exit_code: 0,
            trigger_tid: 0,
            allow_com: false,
            write_minidump: false,
            is_fatal: false,
            exc_ptrs: 0,
        }
    }
}

struct DumpReqCell(UnsafeCell<DumpRequest>);
unsafe impl Sync for DumpReqCell {}

static DUMP_REQ: DumpReqCell = DumpReqCell(UnsafeCell::new(DumpRequest::empty()));
static DUMP_SLOT_BUSY: AtomicBool = AtomicBool::new(false);
static DUMPER_TID: AtomicU32 = AtomicU32::new(0);
static DUMP_REQ_EVENT: AtomicU64 = AtomicU64::new(0);
static DUMP_DONE_EVENT: AtomicU64 = AtomicU64::new(0);
static CACHED_BUILD_DIR: OnceLock<PathBuf> = OnceLock::new();
static DUMPER_INIT: OnceLock<()> = OnceLock::new();

/// Spawns the pre-allocated 512 KiB `gta6-blackbox-dumper` worker thread and pre-creates Win32
/// synchronization events at startup so crash capture works even on `0xC00000FD` stack overflow
/// and enforces a strict bounded timeout if `MiniDumpWriteDump` hangs on a held heap/loader lock.
pub fn init_dumper_thread() {
    DUMPER_INIT.get_or_init(|| {
        let _ = CACHED_BUILD_DIR.set(safety::build_dir());
        let _ = resolve_tp_state_fn();
        let _ = blackbox_timeout_ms();
        let _ = diag_hang_dump_ms();
        let req_ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        let done_ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if req_ev.is_null() || done_ev.is_null() {
            return;
        }
        DUMP_REQ_EVENT.store(req_ev as u64, Ordering::Release);
        DUMP_DONE_EVENT.store(done_ev as u64, Ordering::Release);
        let req_addr = req_ev as usize;
        let done_addr = done_ev as usize;
        let _ = std::thread::Builder::new()
            .name("gta6-blackbox-dumper".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let my_tid = unsafe { GetCurrentThreadId() };
                DUMPER_TID.store(my_tid, Ordering::Release);
                let h_req = req_addr as HANDLE;
                let h_done = done_addr as HANDLE;
                loop {
                    let w = unsafe { WaitForSingleObject(h_req, INFINITE) };
                    if w != 0 {
                        continue;
                    }
                    let req = unsafe { *DUMP_REQ.0.get() };
                    execute_dump_request(&req, my_tid);
                    if req.is_fatal {
                        EXIT_CAPTURE_DONE.store(true, Ordering::Release);
                    }
                    DUMP_SLOT_BUSY.store(false, Ordering::Release);
                    unsafe {
                        let _ = SetEvent(h_done);
                    }
                }
            });
    });
}

fn write_report_file_sync(path: &PathBuf, content: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
    {
        let _ = f.write_all(content.as_bytes());
        let _ = f.flush();
        let _ = f.sync_data();
    }
}

fn execute_dump_request(req: &DumpRequest, self_tid: u32) {
    use std::fmt::Write as _;
    let reason = std::str::from_utf8(&req.reason_buf[..req.reason_len]).unwrap_or("unknown");
    let prefix = std::str::from_utf8(&req.prefix_buf[..req.prefix_len]).unwrap_or("blackbox_exit");
    let exc_ptrs = req.exc_ptrs as *mut c_void;
    let pid = std::process::id();
    let ts_tag = safety::local_timestamp_tag();
    let now_us = safety::elapsed_us();
    let t_sec = now_us as f64 / 1_000_000.0;
    let last_f = safety::last_present_frame();
    let (ws, pws, cm, pcm) = safety::process_memory_mib();
    let host_mem_line = {
        let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
            let gib = |b: u64| b as f64 / (1024.0 * 1024.0 * 1024.0);
            Some(format!(
                "avail_phys={:.2}/{:.2} GiB ({}% load) | avail_pagefile={:.2}/{:.2} GiB",
                gib(ms.ullAvailPhys),
                gib(ms.ullTotalPhys),
                ms.dwMemoryLoad,
                gib(ms.ullAvailPageFile),
                gib(ms.ullTotalPageFile),
            ))
        } else {
            None
        }
    };
    let bdir = CACHED_BUILD_DIR
        .get()
        .cloned()
        .unwrap_or_else(safety::build_dir);
    let _ = std::fs::create_dir_all(&bdir);
    let out_path = bdir.join(format!("{prefix}-{ts_tag}-{pid}.txt"));

    // --- STAGE 1 (Lock-free & pre-Toolhelp / pre-MiniDumpWriteDump) ---
    // Flush critical crash facts FIRST so even if `MiniDumpWriteDump` hangs on a held heap or
    // loader lock and the caller times out, all essential forensics are already safely on disk.
    let active_snaps = snapshot_active_threads();
    let active_threads = format_active_threads_from(&active_snaps, now_us);
    let game_state = format_game_state_on_crash();
    let queues = safety::format_queues_for_blackbox(req.allow_com);
    let pso_audit = crate::pipeline::format_pso_cache_audit_for_blackbox(reason);
    let third_party_env = crate::device::try_gpu()
        .map(|g| crate::adapter::format_third_party_interference_lines(&g.caps))
        .unwrap_or_default();
    let exc_stage1 = format_exception_section(&[], exc_ptrs, false);

    let mut stage1 = String::with_capacity(4096);
    let _ = writeln!(stage1, "=== snap BLACKBOX EXIT REPORT ===");
    let _ = writeln!(stage1, "Stage           : PARTIAL (pre-minidump; updating to COMPLETE...)");
    let _ = writeln!(stage1, "Reason          : {reason}");
    let _ = writeln!(
        stage1,
        "ExitCode        : {:#010x} ({})",
        req.exit_code, req.exit_code as i32
    );
    let _ = writeln!(stage1, "FatalExit       : {}", req.is_fatal);
    let _ = writeln!(stage1, "Timestamp       : {ts_tag}");
    let _ = writeln!(stage1, "PID             : {pid}");
    let _ = writeln!(stage1, "TriggerTID      : {}", req.trigger_tid);
    let _ = writeln!(stage1, "ElapsedSec      : {t_sec:.3}s");
    let _ = writeln!(stage1, "LastPresentFrame: #{last_f}");
    let _ = writeln!(
        stage1,
        "Memory          : ws={ws:.1}M peak_ws={pws:.1}M commit={cm:.1}M peak_commit={pcm:.1}M"
    );
    if let Some(ref hm) = host_mem_line {
        let _ = writeln!(stage1, "HostMemory      : {hm}");
    }
    if !third_party_env.is_empty() {
        for line in third_party_env.lines() {
            let _ = writeln!(stage1, "ThirdParty      : {line}");
        }
    }
    let _ = writeln!(stage1);
    let _ = writeln!(stage1, "[GameState]");
    stage1.push_str(&game_state);
    let _ = writeln!(stage1);
    let _ = writeln!(stage1, "[FaultingException]");
    stage1.push_str(&exc_stage1);
    let _ = writeln!(stage1);
    let _ = writeln!(stage1, "[ActiveWorkerThreads]");
    stage1.push_str(&active_threads);
    let _ = writeln!(stage1);
    let _ = writeln!(stage1, "[QueueFences]");
    stage1.push_str(&queues);
    let _ = writeln!(stage1);
    let _ = writeln!(stage1, "[PsoCacheAudit]");
    stage1.push_str(&pso_audit);
    write_report_file_sync(&out_path, &stage1);

    // Optional diagnostic fault injection (default OFF): simulate a hung MiniDumpWriteDump
    // AFTER Stage-1 flush to verify bounded timeout + forced termination + Stage-1 survival.
    let hang_ms = diag_hang_dump_ms();
    if hang_ms > 0 {
        safety::log_fatal_for_diag(&format!(
            "DIAG: GTA6_DIAG_BLACKBOX_HANG_DUMP_MS={hang_ms} -> sleeping inside dumper thread after Stage-1 flush ('{}')",
            out_path.display()
        ));
        std::thread::sleep(std::time::Duration::from_millis(hang_ms));
    }

    // --- STAGE 2 (Heavy dump, Toolhelp module snapshot, all-thread stacks, DRED) ---
    if req.is_fatal {
        // Release untouched 128 MiB commit ballast so `MiniDumpWriteDump` succeeds even at 100%
        // Job ProcessMemoryLimit exhaustion.
        safety::release_oom_ballast();
    }

    let mods = snapshot_modules();
    let dump_res: Option<(PathBuf, u64)> = if req.write_minidump {
        let dmp_name = if req.is_fatal {
            format!("crash-{ts_tag}-{pid}.dmp")
        } else {
            format!("crash-panic-{ts_tag}-{pid}.dmp")
        };
        let dmp_path = bdir.join(dmp_name);
        unsafe { safety::capture_minidump_to_path(&dmp_path, req.trigger_tid, exc_ptrs) }
    } else {
        None
    };

    let exc_section = format_exception_section(&mods, exc_ptrs, true);
    let all_stacks =
        capture_all_thread_stacks(&mods, req.trigger_tid, self_tid, exc_ptrs, &active_snaps, now_us);
    let dred = if !safety::dred_enabled() {
        "  DRED disabled (GTA6_DRED != 1)\n".to_string()
    } else if !req.allow_com {
        "  DRED skipped (allow_com=false to prevent driver lock deadlock)\n".to_string()
    } else {
        safety::format_dred_for_blackbox()
    };

    let mut report = String::with_capacity(16384);
    let _ = writeln!(report, "=== snap BLACKBOX EXIT REPORT ===");
    let _ = writeln!(report, "Stage           : COMPLETE");
    let _ = writeln!(report, "Reason          : {reason}");
    let _ = writeln!(
        report,
        "ExitCode        : {:#010x} ({})",
        req.exit_code, req.exit_code as i32
    );
    let _ = writeln!(report, "FatalExit       : {}", req.is_fatal);
    let _ = writeln!(report, "Timestamp       : {ts_tag}");
    let _ = writeln!(report, "PID             : {pid}");
    let _ = writeln!(report, "TriggerTID      : {}", req.trigger_tid);
    let _ = writeln!(report, "ElapsedSec      : {t_sec:.3}s");
    let _ = writeln!(report, "LastPresentFrame: #{last_f}");
    let _ = writeln!(
        report,
        "Memory          : ws={ws:.1}M peak_ws={pws:.1}M commit={cm:.1}M peak_commit={pcm:.1}M"
    );
    if let Some(ref hm) = host_mem_line {
        let _ = writeln!(report, "HostMemory      : {hm}");
    }
    if !third_party_env.is_empty() {
        for line in third_party_env.lines() {
            let _ = writeln!(report, "ThirdParty      : {line}");
        }
    }
    match &dump_res {
        Some((p, sz)) => {
            let _ = writeln!(
                report,
                "Minidump        : {} ({sz} bytes, flags=0x1020)",
                p.display()
            );
        }
        None => {
            let _ = writeln!(report, "Minidump        : <skipped or disabled>");
        }
    }
    let _ = writeln!(report);
    let _ = writeln!(report, "[GameState]");
    report.push_str(&game_state);
    let _ = writeln!(report);
    let _ = writeln!(report, "[FaultingException]");
    report.push_str(&exc_section);
    let _ = writeln!(report);
    let _ = writeln!(report, "[ActiveWorkerThreads]");
    report.push_str(&active_threads);
    let _ = writeln!(report);
    let _ = writeln!(report, "[AllThreadStacks]");
    report.push_str(&all_stacks);
    let _ = writeln!(report);
    let _ = writeln!(report, "[QueueFences]");
    report.push_str(&queues);
    let _ = writeln!(report);
    let _ = writeln!(report, "[PsoCacheAudit]");
    report.push_str(&pso_audit);
    let _ = writeln!(report);
    let _ = writeln!(report, "[DRED]");
    report.push_str(&dred);

    write_report_file_sync(&out_path, &report);

    safety::log_fatal_for_diag(&format!(
        "BLACKBOX_CAPTURED fatal={} reason={reason} exit={:#010x} file='{}'",
        req.is_fatal,
        req.exit_code,
        out_path.display()
    ));
    for line in game_state.lines() {
        safety::log_fatal_for_diag(&format!("  BLACKBOX_GAME:{line}"));
    }
    for line in exc_section.lines().take(12) {
        safety::log_fatal_for_diag(&format!("  BLACKBOX_EXC:{line}"));
    }
    for line in active_threads.lines() {
        safety::log_fatal_for_diag(&format!("  BLACKBOX_WORKER:{line}"));
    }
    for line in pso_audit.lines() {
        safety::log_fatal_for_diag(&format!("  BLACKBOX_PSO:{line}"));
    }
}

/// Tiny-stack, zero-alloc handoff to the pre-created `gta6-blackbox-dumper` thread with bounded
/// timeout (`GTA6_BLACKBOX_TIMEOUT_MS`, default 4000 ms). Safe to invoke even on `0xC00000FD`
/// stack overflow.
#[inline(never)]
fn dispatch_to_dumper(
    prefix: &str,
    reason: &str,
    exit_code: u32,
    allow_com: bool,
    write_minidump: bool,
    is_fatal: bool,
    exc_ptrs: *mut c_void,
) {
    let tid = unsafe { GetCurrentThreadId() };
    let timeout = blackbox_timeout_ms();

    // Acquire dumper slot (spin/sleep briefly if a non-fatal snapshot is currently running).
    let mut acquired = false;
    for _ in 0..150 {
        if DUMP_SLOT_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            acquired = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if !acquired {
        safety::log_oom_raw_zero_alloc(
            "[native] WARN: BLACKBOX dumper slot busy (>1500ms); skipping duplicate capture\n",
        );
        if is_fatal {
            EXIT_CAPTURE_DONE.store(true, Ordering::Release);
        }
        return;
    }

    let mut req = DumpRequest::empty();
    let rb = reason.as_bytes();
    let rlen = rb.len().min(req.reason_buf.len());
    req.reason_buf[..rlen].copy_from_slice(&rb[..rlen]);
    req.reason_len = rlen;

    let pb = prefix.as_bytes();
    let plen = pb.len().min(req.prefix_buf.len());
    req.prefix_buf[..plen].copy_from_slice(&pb[..plen]);
    req.prefix_len = plen;

    req.exit_code = exit_code;
    req.trigger_tid = tid;
    req.allow_com = allow_com;
    req.write_minidump = write_minidump;
    req.is_fatal = is_fatal;
    req.exc_ptrs = exc_ptrs as usize;

    let dumper_tid = DUMPER_TID.load(Ordering::Acquire);
    let h_req = DUMP_REQ_EVENT.load(Ordering::Acquire) as HANDLE;
    let h_done = DUMP_DONE_EVENT.load(Ordering::Acquire) as HANDLE;

    if dumper_tid != 0 && dumper_tid != tid && !h_req.is_null() && !h_done.is_null() {
        unsafe {
            *DUMP_REQ.0.get() = req;
            let _ = ResetEvent(h_done);
            let _ = SetEvent(h_req);
            let w = WaitForSingleObject(h_done, timeout);
            if w == WAIT_TIMEOUT {
                safety::log_oom_raw_zero_alloc(
                    "[native] WARN: BLACKBOX_TIMEOUT waiting for dumper thread — Stage-1 partial report preserved; continuing termination!\n",
                );
                if is_fatal {
                    EXIT_CAPTURE_DONE.store(true, Ordering::Release);
                }
            }
        }
    } else {
        // Fallback only if dumper thread was not initialized yet or crashed itself.
        execute_dump_request(&req, tid);
        if is_fatal {
            EXIT_CAPTURE_DONE.store(true, Ordering::Release);
        }
        DUMP_SLOT_BUSY.store(false, Ordering::Release);
    }
}

/// Captures one-shot FATAL exit forensics (`blackbox_exit-YYYYMMDD-HHMMSS-{pid}.txt` +
/// `crash-YYYYMMDD-HHMMSS-{pid}.dmp`) on terminal exit paths (unhandled SEH, DeviceRemoved,
/// watchdogs, Host RAM breaker, fatal Rust alloc OOM).
/// Returns `true` if BlackBox handled capture; returns `false` when `GTA6_BLACKBOX=0` so SEH
/// fallback in `gta6_platform.dll` still writes a basic minidump.
pub fn capture_exit_scene(
    reason: &str,
    exit_code: u32,
    allow_com: bool,
    exc_ptrs: *mut c_void,
) -> bool {
    if !enabled() {
        return false;
    }
    if EXIT_CAPTURED.swap(true, Ordering::SeqCst) {
        // Another thread is actively capturing fatal exit forensics; wait bounded time so a
        // racing watchdog/breaker does not `TerminateProcess` mid-dump.
        let max_iters = (blackbox_timeout_ms() / 10).max(50);
        for _ in 0..max_iters {
            if EXIT_CAPTURE_DONE.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        return true;
    }
    dispatch_to_dumper(
        "blackbox_exit",
        reason,
        exit_code,
        allow_com,
        true,
        true,
        exc_ptrs,
    );
    true
}

/// Captures a NON-FATAL BlackBox snapshot (used by Rust panic hooks — which also fire for
/// `std::panic::catch_unwind` — and Job Object memory-limit notifications).
/// NEVER consumes `EXIT_CAPTURED` or `EXIT_CAPTURE_DONE`, so a later real crash always writes a
/// complete fatal `blackbox_exit-*.txt` + `crash-*.dmp`.
/// Returns `true` if BlackBox handled capture; returns `false` when `GTA6_BLACKBOX=0`.
pub fn capture_nonfatal_snapshot(
    prefix: &str,
    reason: &str,
    exit_code: u32,
    write_minidump: bool,
) -> bool {
    if !enabled() {
        return false;
    }
    if EXIT_CAPTURED.load(Ordering::Acquire) {
        // Fatal exit already underway; do not interfere.
        return true;
    }
    let counter = if prefix == "blackbox_oom" {
        &NONFATAL_OOM_COUNT
    } else {
        &NONFATAL_PANIC_COUNT
    };
    let max_n = if prefix == "blackbox_oom" { 4 } else { 2 };
    if counter.fetch_add(1, Ordering::AcqRel) >= max_n {
        return true;
    }
    dispatch_to_dumper(
        prefix,
        reason,
        exit_code,
        false,
        write_minidump,
        false,
        std::ptr::null_mut(),
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_cache_dir_stats_counts_files_bytes_and_handles_missing() {
        let missing = std::env::temp_dir().join("gta6_nvps_nonexistent_cache_dir_998877");
        let _ = std::fs::remove_dir_all(&missing);
        let ms = scan_cache_dir_stats(&missing);
        assert!(!ms.exists);
        assert_eq!(ms.file_count, 0);
        assert!(format_cache_dir_stats(&missing, &ms).contains("<missing>"));

        let root = std::env::temp_dir().join(format!(
            "gta6_nvps_cache_scan_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("a.bin"), vec![1u8; 1024]).unwrap();
        std::fs::write(sub.join("b.bin"), vec![2u8; 4096]).unwrap();
        std::fs::write(sub.join("c.bin"), vec![3u8; 2048]).unwrap();
        std::fs::write(sub.join("d.bin"), vec![4u8; 512]).unwrap();

        let st = scan_cache_dir_stats(&root);
        assert!(st.exists);
        assert_eq!(st.file_count, 4);
        assert_eq!(st.total_bytes, 1024 + 4096 + 2048 + 512);
        assert_eq!(st.top_files.len(), 3);
        assert_eq!(st.top_files[0].0, 4096);
        assert_eq!(st.top_files[1].0, 2048);
        assert_eq!(st.top_files[2].0, 1024);

        let txt = format_cache_dir_stats(&root, &st);
        assert!(txt.contains("files=4"), "got: {txt}");
        assert!(txt.contains("total_bytes=7680"), "got: {txt}");
        assert!(txt.contains("b.bin"), "got: {txt}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn vendor_cache_dirs_and_nv_drs_setting_layout_match_spec() {
        let base = PathBuf::from(r"C:\Users\Test\AppData\Local");
        let nv = vendor_shader_cache_dirs_from(&base, 0x10de, false);
        assert!(nv.iter().any(|p| p.ends_with(r"NVIDIA\DXCache")));
        assert!(nv
            .iter()
            .any(|p| p.ends_with(r"LocalLow\NVIDIA\PerDriverVersion\DXCache")));
        assert!(nv.iter().any(|p| p.ends_with("D3DSCache")));

        let amd = vendor_shader_cache_dirs_from(&base, 0x1002, false);
        assert!(amd.iter().any(|p| p.ends_with(r"AMD\DxcCache")));
        assert!(amd.iter().any(|p| p.ends_with(r"AMD\DxCache")));

        let warp = vendor_shader_cache_dirs_from(&base, 0x10de, true);
        assert_eq!(warp.len(), 1);
        assert!(warp[0].ends_with("D3DSCache"));

        assert_eq!(std::mem::size_of::<NvDrsSettingV1>(), 12320);
        let mut s = NvDrsSettingV1::new(0x00AC_8497);
        assert_eq!(
            u32::from_le_bytes(s.raw[0..4].try_into().unwrap()),
            0x0001_3020
        );
        assert_eq!(
            u32::from_le_bytes(s.raw[4100..4104].try_into().unwrap()),
            0x00AC_8497
        );
        s.raw[8220..8224].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(s.u32_value(), 4096);

        assert!(decode_nvidia_cache_size(0).contains("Driver Default"));
        assert!(decode_nvidia_cache_size(0xFFFF_FFFF).contains("Unlimited"));
        assert!(decode_nvidia_cache_size(4096).contains("4096 MB (4.00 GiB"));
        assert!(decode_nvidia_cache_size(102400).contains("102400 MB (100.00 GiB"));
    }
}
