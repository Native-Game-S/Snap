//! Pure Windows Native Platform Services for Async Task Queue, Local Profile & Disk Saves.
//!
//! Linked directly at build time by `tools/pe_relinker` (zero `xgameruntime.dll` dynamic load,
//! zero `QueryApiImpl` / `InitializeApiImpl*`, zero fake COM objects or vtables).
//! Implements local save storage under `build\saves\`, async task queue callback
//! dispatch, and local PC player/system configuration.

#![allow(non_snake_case)]

use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, OsStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[repr(C)]
struct OsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        lp_directory_name: *const u16,
        lp_free_bytes_available_to_caller: *mut u64,
        lp_total_number_of_bytes: *mut u64,
        lp_total_number_of_free_bytes: *mut u64,
    ) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(lp_version_information: *mut OsVersionInfoW) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetUserNameA(lp_buffer: *mut u8, pcb_buffer: *mut u32) -> i32;
}

fn query_disk_space(path: &std::path::Path) -> Option<(u64, u64, u64)> {
    let wide: Vec<u16> = OsStr::new(path).encode_wide().chain(std::iter::once(0)).collect();
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok != 0 { Some((avail, total, free)) } else { None }
}

fn dir_used_bytes(dir: &std::path::Path) -> u64 {
    let mut sum = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            if let Ok(meta) = ent.metadata() {
                if meta.is_file() {
                    sum = sum.saturating_add(meta.len());
                } else if meta.is_dir() {
                    sum = sum.saturating_add(dir_used_bytes(&ent.path()));
                }
            }
        }
    }
    sum
}

use crate::pc_log;

pub type HRESULT = i32;
const S_OK: HRESULT = 0;
const E_PENDING: HRESULT = 0x8000_000A_u32 as i32;
const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
const E_NOT_SUFFICIENT_BUFFER: HRESULT = 0x8007_007A_u32 as i32;
const NOT_SUPPORTED: HRESULT = 0x8007_0032_u32 as i32;
const USER_NOT_FOUND: HRESULT = 0x8924_5104_u32 as i32;
const NET_UNREACHABLE: HRESULT = 0x8007_04CF_u32 as i32;

fn put<T>(out: *mut T, val: T) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    unsafe { out.write(val) };
    S_OK
}

fn put_str(s: &str, size: usize, buf: *mut u8, used: *mut usize) -> HRESULT {
    let need = s.len() + 1;
    if buf.is_null() || size < need {
        return E_NOT_SUFFICIENT_BUFFER;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(s.as_ptr(), buf, s.len());
        *buf.add(s.len()) = 0;
        if !used.is_null() {
            *used = need;
        }
    }
    S_OK
}

fn next_token() -> u64 {
    static TOK: AtomicU64 = AtomicU64::new(1);
    TOK.fetch_add(1, Ordering::Relaxed)
}

// =============================================================================
// 1. Native Async Task Queue & Async Block Services
// =============================================================================

#[repr(C)]
pub struct AsyncBlock {
    pub queue: *mut TaskQueue,
    pub context: *mut c_void,
    pub callback: Option<extern "system" fn(*mut AsyncBlock)>,
    pub internal: [u8; 32], // [0..4]=hr, [8..16]=result_size, [16]=done
}

#[repr(C)]
pub struct ProviderData {
    pub async_block: *mut AsyncBlock,
    pub buffer_size: usize,
    pub buffer: *mut c_void,
    pub context: *mut c_void,
}

type TaskCallback = extern "system" fn(*mut c_void, bool);
type ProviderFn = extern "system" fn(u32, *const ProviderData) -> HRESULT;

struct TaskItem {
    cb: usize,
    ctx: usize,
}
impl TaskItem {
    fn run(self, canceled: bool) {
        let f: TaskCallback = unsafe { std::mem::transmute(self.cb) };
        f(self.ctx as *mut c_void, canceled);
    }
}

struct PortQueue {
    mode: u32, // 0=Manual, 1=ThreadPool, 2=Serialized, 3=Immediate
    items: Mutex<VecDeque<TaskItem>>,
    cv: Condvar,
}

pub struct TaskQueue {
    refs: AtomicU64,
    work: Arc<PortQueue>,
    comp: Arc<PortQueue>,
    terminated: AtomicBool,
}

static PROCESS_QUEUE: OnceLock<usize> = OnceLock::new();
static ASYNC_RESULTS: OnceLock<Mutex<HashMap<usize, (HRESULT, Vec<u8>)>>> = OnceLock::new();

fn async_results() -> &'static Mutex<HashMap<usize, (HRESULT, Vec<u8>)>> {
    ASYNC_RESULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn process_queue() -> *mut TaskQueue {
    *PROCESS_QUEUE.get_or_init(|| {
        let q = Box::into_raw(Box::new(TaskQueue {
            refs: AtomicU64::new(1),
            work: Arc::new(PortQueue {
                mode: 1,
                items: Mutex::new(VecDeque::new()),
                cv: Condvar::new(),
            }),
            comp: Arc::new(PortQueue {
                mode: 1,
                items: Mutex::new(VecDeque::new()),
                cv: Condvar::new(),
            }),
            terminated: AtomicBool::new(false),
        }));
        q as usize
    }) as *mut TaskQueue
}

fn enqueue_port(q: *mut TaskQueue, port_id: u32, ctx: *mut c_void, cb: TaskCallback) -> HRESULT {
    let q = if q.is_null() { process_queue() } else { q };
    let tq = unsafe { &*q };
    if tq.terminated.load(Ordering::Acquire) {
        return E_INVALIDARG;
    }
    let port = if port_id == 0 { &tq.work } else { &tq.comp };
    let item = TaskItem {
        cb: cb as usize,
        ctx: ctx as usize,
    };
    match port.mode {
        3 => item.run(false),
        1 | 2 => {
            let _ = std::thread::Builder::new()
                .name("pc-xtask".into())
                .spawn(move || item.run(false));
        }
        _ => {
            port.items.lock().push_back(item);
            port.cv.notify_one();
        }
    }
    S_OK
}

fn finish_async_with_size(
    block: *mut AsyncBlock,
    hr: HRESULT,
    result_size: usize,
    payload: Vec<u8>,
) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    if !payload.is_empty() || result_size == 0 {
        async_results().lock().insert(block as usize, (hr, payload));
    }
    unsafe {
        let b = &mut *block;
        *(b.internal.as_mut_ptr() as *mut i32) = hr;
        *(b.internal.as_mut_ptr().add(8) as *mut usize) = result_size;
        b.internal[16] = 1;
        if let Some(_cb) = b.callback {
            let b_addr = block as usize;
            let q = b.queue;
            extern "system" fn run_comp(ctx: *mut c_void, _canceled: bool) {
                let b = ctx.cast::<AsyncBlock>();
                if let Some(cb) = unsafe { (*b).callback } {
                    cb(b);
                }
            }
            let _ = enqueue_port(q, 1, b_addr as *mut c_void, run_comp);
        }
    }
    S_OK
}

fn finish_async_block(block: *mut AsyncBlock, hr: HRESULT, payload: Vec<u8>) -> HRESULT {
    let len = payload.len();
    finish_async_with_size(block, hr, len, payload)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xa_get_status(b: *mut AsyncBlock, wait: u8) -> HRESULT {
    if b.is_null() {
        return E_INVALIDARG;
    }
    if wait != 0 {
        for _ in 0..200 {
            if unsafe { (*b).internal[16] } != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    if unsafe { (*b).internal[16] } == 0 {
        E_PENDING
    } else {
        unsafe { *(b.cast::<u8>().add(24) as *const i32) }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xa_get_result_size(b: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    if b.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let sz = unsafe { *((*b).internal.as_ptr().add(8) as *const usize) };
    unsafe { *out = sz };
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xa_run(
    b: *mut AsyncBlock,
    work: Option<extern "system" fn(*mut AsyncBlock) -> HRESULT>,
) -> HRESULT {
    let Some(w) = work else {
        return E_INVALIDARG;
    };
    let hr = w(b);
    finish_async_block(b, hr, Vec::new())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xa_begin(
    b: *mut AsyncBlock,
    ctx: *mut c_void,
    _id: *const c_void,
    _name: *const u8,
    prov: Option<ProviderFn>,
) -> HRESULT {
    let Some(p) = prov else {
        return E_INVALIDARG;
    };
    let pd = ProviderData {
        async_block: b,
        buffer_size: 0,
        buffer: std::ptr::null_mut(),
        context: ctx,
    };
    let hr = p(0, &pd);
    if hr >= 0 {
        let _ = p(1, &pd);
    }
    hr
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xa_complete(b: *mut AsyncBlock, hr: HRESULT, sz: usize) {
    let _ = finish_async_block(b, hr, vec![0u8; sz]);
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xa_get_result(
    b: *mut AsyncBlock,
    _id: *const c_void,
    buf_sz: usize,
    buf: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    if b.is_null() {
        return E_INVALIDARG;
    }
    let map = async_results().lock();
    let Some((hr, data)) = map.get(&(b as usize)) else {
        return E_INVALIDARG;
    };
    if !buf.is_null() && !data.is_empty() {
        if buf_sz < data.len() {
            return E_NOT_SUFFICIENT_BUFFER;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), buf.cast::<u8>(), data.len());
        }
    }
    if !used.is_null() {
        unsafe { *used = data.len() };
    }
    *hr
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_create(
    work_mode: u32,
    comp_mode: u32,
    out: *mut *mut TaskQueue,
) -> HRESULT {
    let q = Box::into_raw(Box::new(TaskQueue {
        refs: AtomicU64::new(1),
        work: Arc::new(PortQueue {
            mode: work_mode,
            items: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }),
        comp: Arc::new(PortQueue {
            mode: comp_mode,
            items: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }),
        terminated: AtomicBool::new(false),
    }));
    put(out, q)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_create_composite(
    work_port: *mut c_void,
    comp_port: *mut c_void,
    out: *mut *mut TaskQueue,
) -> HRESULT {
    if work_port.is_null() || comp_port.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let work = unsafe {
        Arc::increment_strong_count(work_port.cast::<PortQueue>());
        Arc::from_raw(work_port.cast::<PortQueue>())
    };
    let comp = unsafe {
        Arc::increment_strong_count(comp_port.cast::<PortQueue>());
        Arc::from_raw(comp_port.cast::<PortQueue>())
    };
    let q = Box::into_raw(Box::new(TaskQueue {
        refs: AtomicU64::new(1),
        work,
        comp,
        terminated: AtomicBool::new(false),
    }));
    put(out, q)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_get_port(
    q: *mut TaskQueue,
    port_id: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let q = if q.is_null() { process_queue() } else { q };
    let tq = unsafe { &*q };
    let ptr = if port_id == 0 {
        Arc::as_ptr(&tq.work)
    } else {
        Arc::as_ptr(&tq.comp)
    };
    put(out, ptr.cast_mut().cast())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_dup(q: *mut TaskQueue, out: *mut *mut TaskQueue) -> HRESULT {
    if !q.is_null() {
        unsafe { (*q).refs.fetch_add(1, Ordering::Relaxed) };
    }
    put(out, q)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_dispatch(
    q: *mut TaskQueue,
    port_id: u32,
    timeout_ms: u32,
) -> bool {
    let q = if q.is_null() { process_queue() } else { q };
    let tq = unsafe { &*q };
    let port = if port_id == 0 { &tq.work } else { &tq.comp };
    let mut g = port.items.lock();
    if g.is_empty() && timeout_ms > 0 {
        let wait = Duration::from_millis((timeout_ms as u64).min(50));
        port.cv.wait_for(&mut g, wait);
    }
    if let Some(item) = g.pop_front() {
        drop(g);
        item.run(false);
        true
    } else {
        false
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_close(q: *mut TaskQueue) {
    if q.is_null() || q == process_queue() {
        return;
    }
    if unsafe { (*q).refs.fetch_sub(1, Ordering::AcqRel) } == 1 {
        drop(unsafe { Box::from_raw(q) });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_submit_delayed(
    q: *mut TaskQueue,
    port_id: u32,
    _delay_ms: u32,
    ctx: *mut c_void,
    cb: Option<TaskCallback>,
) -> HRESULT {
    match cb {
        Some(f) => enqueue_port(q, port_id, ctx, f),
        None => E_INVALIDARG,
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_terminate(
    q: *mut TaskQueue,
    _wait: u8,
    ctx: *mut c_void,
    cb: Option<extern "system" fn(*mut c_void)>,
) -> HRESULT {
    if !q.is_null() {
        unsafe { (*q).terminated.store(true, Ordering::Release) };
    }
    if let Some(f) = cb {
        f(ctx);
    }
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xq_get_proc(out: *mut *mut TaskQueue) -> bool {
    if !out.is_null() {
        unsafe { *out = process_queue() };
    }
    true
}

// =============================================================================
// 2. Local Offline PC User Profile
// =============================================================================

static OFFLINE_USER: u64 = 0x5553_4552;
const OFFLINE_XUID: u64 = 0x0009_0000_0000_0001;

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_dup(h: *const c_void, out: *mut *const c_void) -> HRESULT {
    put(out, h)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_cmp(a: *const c_void, b: *const c_void) -> i32 {
    if a == b { 0 } else { 1 }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_add_async(_opts: u32, block: *mut AsyncBlock) -> HRESULT {
    let ptr = (&raw const OFFLINE_USER as usize).to_le_bytes().to_vec();
    finish_async_block(block, S_OK, ptr)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_add_res(
    _block: *mut AsyncBlock,
    out: *mut *const c_void,
) -> HRESULT {
    put(out, (&raw const OFFLINE_USER).cast())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_local_id(_: *const c_void, out: *mut u64) -> HRESULT {
    put(out, 1)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_find_local(id: u64, out: *mut *const c_void) -> HRESULT {
    if id == 1 {
        put(out, (&raw const OFFLINE_USER).cast())
    } else {
        USER_NOT_FOUND
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_id(_: *const c_void, out: *mut u64) -> HRESULT {
    put(out, OFFLINE_XUID)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_find_id(id: u64, out: *mut *const c_void) -> HRESULT {
    if id == OFFLINE_XUID {
        put(out, (&raw const OFFLINE_USER).cast())
    } else {
        USER_NOT_FOUND
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_guest(_: *const c_void, out: *mut bool) -> HRESULT {
    put(out, false)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_state(_: *const c_void, out: *mut u32) -> HRESULT {
    put(out, 0)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_gamertag(
    _: *const c_void,
    _: u32,
    sz: usize,
    buf: *mut u8,
    used: *mut usize,
) -> HRESULT {
    static WIN_USER: OnceLock<String> = OnceLock::new();
    let name = WIN_USER.get_or_init(|| {
        let mut raw = [0u8; 256];
        let mut len = raw.len() as u32;
        if unsafe { GetUserNameA(raw.as_mut_ptr(), &mut len) } != 0 && len > 1 {
            let n = ((len - 1) as usize).min(raw.len() - 1);
            if let Ok(s) = std::str::from_utf8(&raw[..n]) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
        std::env::var("USERNAME").unwrap_or_else(|_| "User".to_string())
    });
    put_str(name, sz, buf, used)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_age(_: *const c_void, out: *mut u32) -> HRESULT {
    put(out, 3)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_priv(
    _: *const c_void,
    _: u32,
    _: u32,
    has: *mut bool,
    reason: *mut u32,
) -> HRESULT {
    if !has.is_null() {
        unsafe { *has = true };
    }
    if !reason.is_null() {
        unsafe { *reason = 0 };
    }
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_res_priv_async(
    _: *const c_void,
    _: u32,
    _: u32,
    b: *mut AsyncBlock,
) -> HRESULT {
    finish_async_block(b, S_OK, Vec::new())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_tok_async(
    _: *const c_void,
    _: u32,
    _: *const c_char,
    _: *const c_char,
    _: usize,
    _: *const c_void,
    _: usize,
    _: *const u8,
    b: *mut AsyncBlock,
) -> HRESULT {
    finish_async_block(b, NOT_SUPPORTED, Vec::new())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_tok_sz(_: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    put(out, 0)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xu_reg(
    _: *const c_void,
    _: *mut c_void,
    _: *const c_void,
    tok: *mut u64,
) -> HRESULT {
    put(tok, next_token())
}

// =============================================================================
// 3. System Info, Title Config, Package, Offline Network & Local Storage Path
// =============================================================================

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xs_console(sz: usize, buf: *mut u8, u: *mut usize) -> HRESULT {
    put_str("00000000000000000000000000000000000001", sz, buf, u)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xs_sandbox(sz: usize, buf: *mut u8, u: *mut usize) -> HRESULT {
    put_str("RETAIL", sz, buf, u)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xs_devid(sz: usize, buf: *mut u8, u: *mut usize) -> HRESULT {
    put_str("R1RBNiBOYXRpdmUgV2luZG93cyBQQyBQb3J0ISE=", sz, buf, u)
}

#[repr(C)]
pub struct AnalyticsInfo {
    os: [u16; 4],
    host_os: [u16; 4],
    family: [u8; 64],
    form: [u8; 64],
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xs_analytics(out: *mut AnalyticsInfo) -> *mut AnalyticsInfo {
    static REAL_OS: OnceLock<[u16; 4]> = OnceLock::new();
    let os_ver = *REAL_OS.get_or_init(|| {
        let mut vi = OsVersionInfoW {
            dw_os_version_info_size: std::mem::size_of::<OsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        if unsafe { RtlGetVersion(&mut vi) } == 0 && vi.dw_major_version > 0 {
            [
                vi.dw_major_version as u16,
                vi.dw_minor_version as u16,
                vi.dw_build_number as u16,
                0,
            ]
        } else {
            [10, 0, 0, 0]
        }
    });
    if !out.is_null() {
        unsafe {
            std::ptr::write_bytes(out.cast::<u8>(), 0, std::mem::size_of::<AnalyticsInfo>());
            let o = &mut *out;
            o.os = os_ver;
            o.host_os = os_ver;
            let fam = b"Windows.Desktop\0";
            let frm = b"Desktop PC\0";
            o.family[..fam.len()].copy_from_slice(fam);
            o.form[..frm.len()].copy_from_slice(frm);
        }
    }
    out
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xg_title_id(out: *mut u32) -> HRESULT {
    put(out, 0x7952_987A)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xg_feat(f: u32) -> bool {
    f != 17 && f != 21
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConnectivityHint {
    level: u32,
    cost: u32,
    iface: u32,
    init: bool,
    approaching: bool,
    over: bool,
    roaming: bool,
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xn_udp(out: *mut u16) -> HRESULT {
    put(out, 3074)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xn_udp_async(b: *mut AsyncBlock) -> HRESULT {
    finish_async_block(b, S_OK, 3074u16.to_le_bytes().to_vec())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xn_udp_res(_: *mut AsyncBlock, out: *mut u16) -> HRESULT {
    put(out, 3074)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xn_sec_async(_: *const c_char, b: *mut AsyncBlock) -> HRESULT {
    finish_async_block(b, NET_UNREACHABLE, Vec::new())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xn_sec_sz(_: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    put(out, 0)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xn_hint(out: *mut ConnectivityHint) -> HRESULT {
    put(
        out,
        ConnectivityHint {
            level: 1,
            cost: 0,
            iface: 0,
            init: true,
            approaching: false,
            over: false,
            roaming: false,
        },
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xp_id(sz: usize, buf: *mut u8) -> HRESULT {
    put_str("7952987A", sz, buf, std::ptr::null_mut())
}

static PKG_MON: u8 = 0;

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xp_create_mon(
    _: *const c_char,
    _: u32,
    _: *const c_void,
    _: u32,
    _: *const c_void,
    out: *mut *const c_void,
) -> HRESULT {
    put(out, (&raw const PKG_MON).cast())
}

#[repr(C)]
pub struct PkgProgress {
    total: u64,
    installed: u64,
    launch: u64,
    launchable: bool,
    completed: bool,
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xp_progress(_: *const c_void, out: *mut PkgProgress) {
    static ASSETS_BYTES: OnceLock<u64> = OnceLock::new();
    let total = *ASSETS_BYTES.get_or_init(|| {
        let dir = crate::pc_platform::assets_dir();
        let mut sum = 0u64;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for ent in rd.flatten() {
                if let Ok(m) = ent.metadata() {
                    if m.is_file() {
                        sum = sum.saturating_add(m.len());
                    }
                }
            }
        }
        sum
    });
    let _ = put(
        out,
        PkgProgress {
            total,
            installed: total,
            launch: total,
            launchable: true,
            completed: true,
        },
    );
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_xp_avail(
    _: *const c_char,
    _: u32,
    _: *const c_void,
    out: *mut u32,
) -> HRESULT {
    put(out, 0)
}

fn save_root_str() -> String {
    let p = crate::pc_platform::build_dir().join("saves");
    let _ = std::fs::create_dir_all(&p);
    format!("{}\\", p.display())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_pls_path(sz: usize, buf: *mut u8, used: *mut usize) -> HRESULT {
    put_str(&save_root_str(), sz, buf, used)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_pls_space(out: *mut [u64; 4]) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let dir = crate::pc_platform::build_dir().join("saves");
    let _ = std::fs::create_dir_all(&dir);
    let Some((avail, total, free)) = query_disk_space(&dir) else {
        return E_INVALIDARG;
    };
    let used = dir_used_bytes(&dir);
    unsafe { *out = [avail, free, used, total] };
    S_OK
}

// =============================================================================
// 4. Local PC Disk Save Storage (`build\saves\xgamesave\`)
// =============================================================================

const E_GS_PROVIDED_BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
const E_GS_BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

pub struct GsProvider {
    root: std::path::PathBuf,
}

pub struct GsContainer {
    dir: std::path::PathBuf,
    name: String,
    in_memory_f9: bool,
}

pub struct GsUpdate {
    dir: std::path::PathBuf,
    display_name: Option<String>,
    writes: Vec<(String, Vec<u8>)>,
    deletes: Vec<String>,
    in_memory_f9: bool,
}

// =============================================================================
// Default-OFF F9 In-Memory Save Capture Gate (ZERO disk writes to SARC0000..15)
// =============================================================================

struct F9RamCaptureState {
    armed: bool,
    save_data: Option<Vec<u8>>,
    save_hdr: Option<Vec<u8>>,
}

static F9_RAM_CAPTURE: OnceLock<Mutex<F9RamCaptureState>> = OnceLock::new();
static F9_RAM_CAPTURE_ARMED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn f9_ram_capture_state() -> &'static Mutex<F9RamCaptureState> {
    F9_RAM_CAPTURE.get_or_init(|| {
        Mutex::new(F9RamCaptureState {
            armed: false,
            save_data: None,
            save_hdr: None,
        })
    })
}

pub(crate) fn f9_arm_ram_capture() {
    let mut st = f9_ram_capture_state().lock();
    st.armed = true;
    st.save_data = None;
    st.save_hdr = None;
    F9_RAM_CAPTURE_ARMED.store(true, Ordering::Release);
}

pub(crate) fn f9_disarm_ram_capture() {
    F9_RAM_CAPTURE_ARMED.store(false, Ordering::Release);
    let mut st = f9_ram_capture_state().lock();
    st.armed = false;
    st.save_data = None;
    st.save_hdr = None;
}

pub(crate) fn f9_take_ram_capture() -> Option<(Vec<u8>, Vec<u8>)> {
    F9_RAM_CAPTURE_ARMED.store(false, Ordering::Release);
    let mut st = f9_ram_capture_state().lock();
    st.armed = false;
    let data = st.save_data.take()?;
    let hdr = st.save_hdr.take()?;
    Some((data, hdr))
}

#[inline]
fn f9_is_ram_capture_armed() -> bool {
    F9_RAM_CAPTURE_ARMED.load(Ordering::Acquire)
}

#[repr(C)]
pub struct XGameSaveContainerInfo {
    name: *const c_char,
    display_name: *const c_char,
    blob_count: u32,
    _pad: u32,
    total_size: u64,
    last_modified_time: i64,
    needs_sync: bool,
    _pad2: [u8; 7],
}
const _: () = assert!(std::mem::size_of::<XGameSaveContainerInfo>() == 48);

#[repr(C)]
pub struct XGameSaveBlobInfo {
    name: *const c_char,
    size: u32,
    _pad: u32,
}
const _: () = assert!(std::mem::size_of::<XGameSaveBlobInfo>() == 16);

#[repr(C)]
pub struct XGameSaveBlob {
    info: XGameSaveBlobInfo,
    data: *mut u8,
}
const _: () = assert!(std::mem::size_of::<XGameSaveBlob>() == 24);

static GS_READ_CACHE: OnceLock<Mutex<HashMap<usize, Vec<(String, Vec<u8>)>>>> = OnceLock::new();
fn gs_read_cache() -> &'static Mutex<HashMap<usize, Vec<(String, Vec<u8>)>>> {
    GS_READ_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn gs_sanitize(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect::<String>()
        .replace("..", "__")
}

unsafe fn cstr_opt(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

fn gs_root_dir() -> std::path::PathBuf {
    if let Some(staged) = crate::diag_f9_replay::staged_save_dir() {
        let _ = std::fs::create_dir_all(staged);
        return staged.clone();
    }
    let p = std::env::var("GTA6_SAVE_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::pc_platform::build_dir().join("saves").join("xgamesave"));
    let _ = std::fs::create_dir_all(&p);
    p
}

fn gs_container_stats(dir: &std::path::Path) -> (String, u32, u64, i64) {
    let display = std::fs::read_to_string(dir.join(".display_name"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let mut count = 0u32;
    let mut total = 0u64;
    let mut latest = 0i64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if fname.starts_with('.') {
                continue;
            }
            if let Ok(meta) = ent.metadata() {
                if meta.is_file() {
                    count += 1;
                    total += meta.len();
                    if let Ok(mod_t) = meta.modified() {
                        if let Ok(d) = mod_t.duration_since(std::time::UNIX_EPOCH) {
                            latest = latest.max(d.as_secs() as i64);
                        }
                    }
                }
            }
        }
    }
    (display, count, total, latest)
}

fn gs_read_blobs_from_disk(
    dir: &std::path::Path,
    blob_names: *const *const c_char,
    count_in: u32,
) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let mut out = Vec::new();
    if !blob_names.is_null() && count_in > 0 {
        for i in 0..(count_in as usize) {
            let p = unsafe { *blob_names.add(i) };
            let Some(name) = (unsafe { cstr_opt(p) }) else {
                continue;
            };
            let path = dir.join(gs_sanitize(&name));
            match std::fs::read(&path) {
                Ok(bytes) => out.push((name, bytes)),
                Err(_) => return Err(E_GS_BLOB_NOT_FOUND),
            }
        }
    } else if let Ok(rd) = std::fs::read_dir(dir) {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if fname.starts_with('.') {
                continue;
            }
            if let Ok(bytes) = std::fs::read(ent.path()) {
                out.push((fname, bytes));
            }
        }
    }
    if out.is_empty() {
        return Err(E_GS_BLOB_NOT_FOUND);
    }
    Ok(out)
}

fn gs_packed_size(blobs: &[(String, Vec<u8>)]) -> usize {
    let hdrs = blobs.len() * std::mem::size_of::<XGameSaveBlob>();
    let payload: usize = blobs.iter().map(|(n, d)| n.len() + 1 + d.len()).sum();
    hdrs + payload
}

fn gs_pack_into_buffer(
    blobs: &[(String, Vec<u8>)],
    blobs_size: usize,
    blob_data: *mut XGameSaveBlob,
    count_out: *mut u32,
) -> HRESULT {
    if blob_data.is_null() || count_out.is_null() {
        return E_INVALIDARG;
    }
    let needed = gs_packed_size(blobs);
    if blobs_size < needed {
        return E_GS_PROVIDED_BUFFER_TOO_SMALL;
    }
    let base = blob_data.cast::<u8>();
    let mut cursor = blobs.len() * std::mem::size_of::<XGameSaveBlob>();
    for (i, (name, bytes)) in blobs.iter().enumerate() {
        unsafe {
            let name_ptr = base.add(cursor);
            std::ptr::copy_nonoverlapping(name.as_ptr(), name_ptr, name.len());
            *name_ptr.add(name.len()) = 0;
            cursor += name.len() + 1;

            let data_ptr = base.add(cursor);
            if !bytes.is_empty() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), data_ptr, bytes.len());
            }
            cursor += bytes.len();

            blob_data.add(i).write(XGameSaveBlob {
                info: XGameSaveBlobInfo {
                    name: name_ptr.cast::<c_char>(),
                    size: bytes.len() as u32,
                    _pad: 0,
                },
                data: data_ptr,
            });
        }
    }
    unsafe { *count_out = blobs.len() as u32 };
    S_OK
}

fn gs_commit_update(u: &mut GsUpdate) -> HRESULT {
    if u.in_memory_f9 {
        let mut st = f9_ram_capture_state().lock();
        if st.armed {
            for (name, bytes) in u.writes.drain(..) {
                if name == "Save Game Data" {
                    st.save_data = Some(bytes);
                } else if name == "Save Game Header" {
                    st.save_hdr = Some(bytes);
                }
            }
        } else {
            u.writes.clear();
        }
        u.deletes.clear();
        return S_OK;
    }
    if let Err(e) = std::fs::create_dir_all(&u.dir) {
        pc_log!("PC Save commit mkdir failed ({}): {e}", u.dir.display());
        return E_INVALIDARG;
    }
    if let Some(ref dn) = u.display_name {
        let _ = std::fs::write(u.dir.join(".display_name"), dn.as_bytes());
    }
    for del in u.deletes.drain(..) {
        let _ = std::fs::remove_file(u.dir.join(gs_sanitize(&del)));
    }
    for (name, bytes) in u.writes.drain(..) {
        let path = u.dir.join(gs_sanitize(&name));
        let tmp = u.dir.join(format!(".tmp_{}", gs_sanitize(&name)));
        if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &path)) {
            pc_log!("PC Save write failed ({}): {e}", path.display());
            return E_INVALIDARG;
        }
        pc_log!(
            "PC Save wrote {}/{} ({} bytes)",
            u.dir.file_name().unwrap_or_default().to_string_lossy(),
            name,
            bytes.len()
        );
    }
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_init_async(
    _user: *const c_void,
    _scid: *const c_char,
    _sync_on_demand: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let root = gs_root_dir();
    pc_log!("PC Save provider initialized -> {}", root.display());
    let ptr = Box::into_raw(Box::new(GsProvider { root })) as usize;
    finish_async_block(block, S_OK, ptr.to_le_bytes().to_vec())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_init_result(
    block: *mut AsyncBlock,
    out: *mut *mut GsProvider,
) -> HRESULT {
    let mut map = async_results().lock();
    let Some((hr, data)) = map.remove(&(block as usize)) else {
        return E_INVALIDARG;
    };
    if hr < 0 || data.len() < 8 {
        return hr;
    }
    let ptr = usize::from_le_bytes(data[..8].try_into().unwrap()) as *mut GsProvider;
    put(out, ptr)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_close_provider(prov: *mut GsProvider) {
    if !prov.is_null() {
        drop(unsafe { Box::from_raw(prov) });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_quota_async(
    prov: *mut GsProvider,
    block: *mut AsyncBlock,
) -> HRESULT {
    if prov.is_null() {
        return finish_async_block(block, E_INVALIDARG, Vec::new());
    }
    let root = unsafe { &(*prov).root };
    let (hr, payload) = match query_disk_space(root) {
        Some((avail, _, _)) => {
            // RAGE caller 0x028d28a3 (`mov eax, dword ptr [rsp + 0x28]; mov [rdi + 0x7e8], eax`)
            // and 0x028d2aa3 (`sub eax, dword ptr [rdi + 0x758]`) narrow the 64-bit quota to
            // signed 32-bit int32. Clamp real GetDiskFreeSpaceExW free bytes to i32::MAX so
            // large PC drives (>2 GiB free) do not wrap negative and trigger fake out-of-space dialogs.
            let quota = avail.min(i32::MAX as u64) as i64;
            (S_OK, quota.to_le_bytes().to_vec())
        }
        None => (E_INVALIDARG, Vec::new()),
    };
    finish_async_block(block, hr, payload)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_quota_result(block: *mut AsyncBlock, out: *mut i64) -> HRESULT {
    if block.is_null() || out.is_null() {
        return E_INVALIDARG;
    }
    let Some((hr, data)) = async_results().lock().remove(&(block as usize)) else {
        return E_INVALIDARG;
    };
    if hr < 0 || data.len() < 8 {
        return if hr < 0 { hr } else { E_INVALIDARG };
    }
    let quota = i64::from_le_bytes(data[..8].try_into().unwrap());
    put(out, quota)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_del_container_async(
    prov: *mut GsProvider,
    name: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    if prov.is_null() {
        return finish_async_block(block, E_INVALIDARG, Vec::new());
    }
    let Some(n) = (unsafe { cstr_opt(name) }) else {
        return finish_async_block(block, E_INVALIDARG, Vec::new());
    };
    if n == "SARC0000" && f9_is_ram_capture_armed() {
        return finish_async_block(block, S_OK, Vec::new());
    }
    let dir = unsafe { &(*prov).root }.join(gs_sanitize(&n));
    let hr = if dir.exists() {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {
                pc_log!("PC Save delete container({n})");
                S_OK
            }
            Err(e) => {
                pc_log!("PC Save delete container({n}) failed: {e}");
                E_INVALIDARG
            }
        }
    } else {
        S_OK
    };
    finish_async_block(block, hr, Vec::new())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_del_container_result(block: *mut AsyncBlock) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    match async_results().lock().remove(&(block as usize)) {
        Some((hr, _)) => hr,
        None => E_INVALIDARG,
    }
}

type GsContainerCb = extern "system" fn(*const XGameSaveContainerInfo, *mut c_void) -> bool;
type GsBlobCb = extern "system" fn(*const XGameSaveBlobInfo, *mut c_void) -> bool;

fn gs_enum_containers_impl(
    prov: *mut GsProvider,
    prefix: Option<String>,
    ctx: *mut c_void,
    cb: Option<GsContainerCb>,
) -> HRESULT {
    if prov.is_null() {
        return E_INVALIDARG;
    }
    let Some(cb_fn) = cb else {
        return E_INVALIDARG;
    };
    let root = unsafe { &(*prov).root };
    let Ok(rd) = std::fs::read_dir(root) else {
        return S_OK;
    };
    for ent in rd.flatten() {
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if let Some(ref pfx) = prefix {
            if !pfx.is_empty() && !name.starts_with(pfx.as_str()) {
                continue;
            }
        }
        let (display, blob_count, total_size, last_mod) = gs_container_stats(&ent.path());
        if blob_count == 0 {
            continue;
        }
        let Ok(c_name) = std::ffi::CString::new(name) else {
            continue;
        };
        let Ok(c_disp) = std::ffi::CString::new(display) else {
            continue;
        };
        let info = XGameSaveContainerInfo {
            name: c_name.as_ptr(),
            display_name: c_disp.as_ptr(),
            blob_count,
            _pad: 0,
            total_size,
            last_modified_time: last_mod,
            needs_sync: false,
            _pad2: [0; 7],
        };
        if !cb_fn(&info, ctx) {
            break;
        }
    }
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_enum_containers_by_name(
    prov: *mut GsProvider,
    prefix: *const c_char,
    ctx: *mut c_void,
    cb: Option<GsContainerCb>,
) -> HRESULT {
    gs_enum_containers_impl(prov, unsafe { cstr_opt(prefix) }, ctx, cb)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_enum_containers(
    prov: *mut GsProvider,
    ctx: *mut c_void,
    cb: Option<GsContainerCb>,
) -> HRESULT {
    gs_enum_containers_impl(prov, None, ctx, cb)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_create_container(
    prov: *mut GsProvider,
    name: *const c_char,
    out: *mut *mut GsContainer,
) -> HRESULT {
    if prov.is_null() {
        return E_INVALIDARG;
    }
    let Some(n) = (unsafe { cstr_opt(name) }) else {
        return E_INVALIDARG;
    };
    let dir = unsafe { &(*prov).root }.join(gs_sanitize(&n));
    let in_memory_f9 = n == "SARC0000" && f9_is_ram_capture_armed();
    put(
        out,
        Box::into_raw(Box::new(GsContainer {
            dir,
            name: n,
            in_memory_f9,
        })),
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_close_container(cont: *mut GsContainer) {
    if !cont.is_null() {
        drop(unsafe { Box::from_raw(cont) });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_enum_blobs_by_name(
    cont: *mut GsContainer,
    prefix: *const c_char,
    ctx: *mut c_void,
    cb: Option<GsBlobCb>,
) -> HRESULT {
    if cont.is_null() {
        return E_INVALIDARG;
    }
    let Some(cb_fn) = cb else {
        return E_INVALIDARG;
    };
    let pfx_opt = unsafe { cstr_opt(prefix) };
    let dir = unsafe { &(*cont).dir };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return S_OK;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name().to_string_lossy().into_owned();
        if fname.starts_with('.') {
            continue;
        }
        if let Some(ref pfx) = pfx_opt {
            if !pfx.is_empty() && !fname.starts_with(pfx.as_str()) {
                continue;
            }
        }
        let Ok(meta) = ent.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(c_name) = std::ffi::CString::new(fname) else {
            continue;
        };
        let info = XGameSaveBlobInfo {
            name: c_name.as_ptr(),
            size: meta.len() as u32,
            _pad: 0,
        };
        if !cb_fn(&info, ctx) {
            break;
        }
    }
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_read_blob_sync(
    cont: *mut GsContainer,
    blob_names: *const *const c_char,
    count_of_blobs: *mut u32,
    blobs_size: usize,
    blob_data: *mut XGameSaveBlob,
) -> HRESULT {
    if cont.is_null() || count_of_blobs.is_null() {
        return E_INVALIDARG;
    }
    let count_in = unsafe { *count_of_blobs };
    let dir = unsafe { &(*cont).dir };
    match gs_read_blobs_from_disk(dir, blob_names, count_in) {
        Ok(blobs) => gs_pack_into_buffer(&blobs, blobs_size, blob_data, count_of_blobs),
        Err(hr) => {
            unsafe { *count_of_blobs = 0 };
            hr
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_read_blob_async(
    cont: *mut GsContainer,
    blob_names: *const *const c_char,
    count_of_blobs: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    if cont.is_null() || block.is_null() {
        return E_INVALIDARG;
    }
    let dir = unsafe { &(*cont).dir };
    match gs_read_blobs_from_disk(dir, blob_names, count_of_blobs) {
        Ok(blobs) => {
            let sz = gs_packed_size(&blobs);
            gs_read_cache().lock().insert(block as usize, blobs);
            finish_async_with_size(block, S_OK, sz, Vec::new())
        }
        Err(hr) => finish_async_with_size(block, hr, 0, Vec::new()),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_read_blob_result(
    block: *mut AsyncBlock,
    blobs_size: usize,
    blob_data: *mut XGameSaveBlob,
    count_of_blobs: *mut u32,
) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    let Some(blobs) = gs_read_cache().lock().remove(&(block as usize)) else {
        if !count_of_blobs.is_null() {
            unsafe { *count_of_blobs = 0 };
        }
        return E_GS_BLOB_NOT_FOUND;
    };
    gs_pack_into_buffer(&blobs, blobs_size, blob_data, count_of_blobs)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_create_update(
    cont: *mut GsContainer,
    display_name: *const c_char,
    out: *mut *mut GsUpdate,
) -> HRESULT {
    if cont.is_null() {
        return E_INVALIDARG;
    }
    let c = unsafe { &*cont };
    let dn = unsafe { cstr_opt(display_name) }.or_else(|| Some(c.name.clone()));
    let u = Box::new(GsUpdate {
        dir: c.dir.clone(),
        display_name: dn,
        writes: Vec::new(),
        deletes: Vec::new(),
        in_memory_f9: c.in_memory_f9,
    });
    put(out, Box::into_raw(u))
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_close_update(upd: *mut GsUpdate) {
    if !upd.is_null() {
        drop(unsafe { Box::from_raw(upd) });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_submit_blob_write(
    upd: *mut GsUpdate,
    name: *const c_char,
    data: *const u8,
    size: usize,
) -> HRESULT {
    if upd.is_null() {
        return E_INVALIDARG;
    }
    let Some(n) = (unsafe { cstr_opt(name) }) else {
        return E_INVALIDARG;
    };
    let bytes = if data.is_null() || size == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(data, size) }.to_vec()
    };
    unsafe { (*upd).writes.push((n, bytes)) };
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_submit_update_async(
    upd: *mut GsUpdate,
    block: *mut AsyncBlock,
) -> HRESULT {
    if upd.is_null() {
        return E_INVALIDARG;
    }
    let hr = gs_commit_update(unsafe { &mut *upd });
    finish_async_block(block, hr, Vec::new())
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_gs_submit_update_result(block: *mut AsyncBlock) -> HRESULT {
    if block.is_null() {
        return E_INVALIDARG;
    }
    match async_results().lock().remove(&(block as usize)) {
        Some((hr, _)) => hr,
        None => E_INVALIDARG,
    }
}
