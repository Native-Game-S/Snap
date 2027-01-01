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
// 4. Local PC Disk Save Storage (Unified 7952987A Versioned Container Format)
// =============================================================================

const E_GS_PROVIDED_BUFFER_TOO_SMALL: HRESULT = 0x8083_0007_u32 as i32;
const E_GS_BLOB_NOT_FOUND: HRESULT = 0x8083_0008_u32 as i32;

pub struct GsProvider {
    root: std::path::PathBuf,
}

pub struct GsContainer {
    root: std::path::PathBuf,
    name: String,
    in_memory_f9: bool,
}

pub struct GsUpdate {
    root: std::path::PathBuf,
    container_name: String,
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

pub(crate) fn gs_root_dir() -> std::path::PathBuf {
    gs_root_dir_7952()
}

fn gs_read_blobs_for_container(
    cont: &GsContainer,
    blob_names: *const *const c_char,
    count_in: u32,
) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    gs_read_blobs_7952(&cont.root, &cont.name, blob_names, count_in)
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
    gs_commit_update_7952(u)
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
    let hr = gs_delete_container_7952(unsafe { &(*prov).root }, &n);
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
    let entries = gs_collect_containers_7952(root, prefix.as_deref());
    for (name, display, blob_count, total_size, last_mod) in entries {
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
    let root = unsafe { &(*prov).root }.clone();
    let in_memory_f9 = n == "SARC0000" && f9_is_ram_capture_armed();
    put(
        out,
        Box::into_raw(Box::new(GsContainer {
            root,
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
    let c = unsafe { &*cont };
    for (bname, bsize) in gs_list_blobs_7952(&c.root, &c.name, pfx_opt.as_deref()) {
        let Ok(c_name) = std::ffi::CString::new(bname) else {
            continue;
        };
        let info = XGameSaveBlobInfo {
            name: c_name.as_ptr(),
            size: bsize,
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
    let c = unsafe { &*cont };
    match gs_read_blobs_for_container(c, blob_names, count_in) {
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
    let c = unsafe { &*cont };
    match gs_read_blobs_for_container(c, blob_names, count_of_blobs) {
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
        root: c.root.clone(),
        container_name: c.name.clone(),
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

// =============================================================================
// 5. Unified 7952987A Atomic Versioned Save Storage Engine (Clean-Room Native)
// =============================================================================

const GS_7952_TITLE_ID: &str = "7952987A";
const GS_7952_USER_SUB: &str = "0009000000000001";
const GS_7952_SCID_SUB: &str = "00000000-0000-0000-0000-00007952987a";

static GS_IO_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
fn gs_io_lock() -> &'static Mutex<()> {
    GS_IO_LOCK.get_or_init(|| Mutex::new(()))
}

#[inline]
pub(crate) fn gs_fnv1a_64(name: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in name.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

pub(crate) fn gs_7952_container_folder_name(name: &str) -> String {
    let mut safe = String::with_capacity(name.len());
    for &b in name.as_bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            safe.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut safe, "%{b:02X}");
        }
    }
    if safe.len() > 100 {
        safe.truncate(100);
    }
    format!("{safe}~{:016x}", gs_fnv1a_64(name))
}

fn gs_7952_encode_manifest(name: &str, display: &str, blobs: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    let eff_disp = if display.is_empty() { name } else { display };
    for s in [name, eff_disp]
        .into_iter()
        .chain(blobs.iter().map(String::as_str))
    {
        let bs = s.as_bytes();
        out.extend_from_slice(&(bs.len() as u32).to_le_bytes());
        out.extend_from_slice(bs);
    }
    out
}

fn gs_7952_parse_manifest(bytes: &[u8]) -> Option<(String, String, Vec<String>)> {
    let mut off = 0usize;
    let mut items = Vec::new();
    while off < bytes.len() {
        if off + 4 > bytes.len() {
            return None;
        }
        let len = u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?) as usize;
        off += 4;
        if len > 4096 || off + len > bytes.len() {
            return None;
        }
        let s = std::str::from_utf8(&bytes[off..off + len]).ok()?.to_owned();
        off += len;
        items.push(s);
        if items.len() > 512 {
            return None;
        }
    }
    if items.len() < 2 || items[0].is_empty() {
        return None;
    }
    let name = items.remove(0);
    let mut display = items.remove(0);
    if display.is_empty() {
        display = name.clone();
    }
    Some((name, display, items))
}

fn gs_parse_version_dir_num(name: &str) -> Option<u64> {
    let rest = name
        .strip_prefix('v')
        .or_else(|| name.strip_prefix('V'))?;
    if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok().filter(|&v| v >= 1)
}

fn gs_is_tilde_hashed_dir_name(name: &str) -> bool {
    let Some((_, hex)) = name.rsplit_once('~') else {
        return false;
    };
    hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

struct GsVersion7952 {
    dir: std::path::PathBuf,
    name: String,
    display: String,
    blobs: Vec<String>,
}

fn gs_find_latest_version_7952(cdir: &std::path::Path) -> Option<GsVersion7952> {
    let rd = std::fs::read_dir(cdir).ok()?;
    let mut committed = Vec::new();
    for ent in rd.flatten() {
        let fname = ent.file_name().to_string_lossy().into_owned();
        let Ok(ft) = ent.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        if let Some(vnum) = gs_parse_version_dir_num(&fname) {
            committed.push((vnum, ent.path()));
        } else if fname.ends_with(".new") {
            let _ = std::fs::remove_dir_all(ent.path());
        }
    }
    committed.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    for (_vnum, vdir) in committed {
        let Ok(man_bytes) = std::fs::read(vdir.join("manifest")) else {
            continue;
        };
        let Some((name, display, blobs)) = gs_7952_parse_manifest(&man_bytes) else {
            continue;
        };
        let complete = (0..blobs.len()).all(|i| vdir.join(i.to_string()).is_file());
        if !complete {
            continue;
        }
        return Some(GsVersion7952 {
            dir: vdir,
            name,
            display,
            blobs,
        });
    }
    None
}

fn gs_prune_older_versions_7952(cdir: &std::path::Path, keep_ver: u64) {
    let Ok(rd) = std::fs::read_dir(cdir) else {
        return;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name().to_string_lossy().into_owned();
        if let Some(vnum) = gs_parse_version_dir_num(&fname) {
            if vnum < keep_ver {
                let _ = std::fs::remove_dir_all(ent.path());
            }
        }
    }
}

fn gs_dir_contains_tilde_containers(dir: &std::path::Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for ent in rd.flatten() {
        if ent.file_type().is_ok_and(|t| t.is_dir()) {
            let name = ent.file_name().to_string_lossy().into_owned();
            if gs_is_tilde_hashed_dir_name(&name) {
                return true;
            }
        }
    }
    false
}

fn gs_dir_contains_legacy_plain_containers(dir: &std::path::Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for ent in rd.flatten() {
        if !ent.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let sub = ent.path();
        if sub.join("Save Game Data").is_file() || sub.join("Save Game Header").is_file() {
            return true;
        }
    }
    false
}

fn gs_append_7952_container_tail(base: &std::path::Path) -> std::path::PathBuf {
    base.join(GS_7952_TITLE_ID)
        .join("saves")
        .join(GS_7952_USER_SUB)
        .join(GS_7952_SCID_SUB)
}

/// Resolves any user-provided save directory (other launcher root, `data\7952987A`,
/// `7952987A`, `saves`, `0009000000000001`, `00000000-0000-0000-0000-00007952987a`,
/// direct container folder, or legacy plain `xgamesave` folder) into the active
/// container root directory.
pub(crate) fn gs_resolve_save_root_7952(raw: &std::path::Path) -> std::path::PathBuf {
    let leaf = raw
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    if leaf == GS_7952_SCID_SUB {
        return raw.to_path_buf();
    }
    if leaf == GS_7952_USER_SUB {
        return raw.join(GS_7952_SCID_SUB);
    }
    let direct_scid = raw.join(GS_7952_SCID_SUB);
    if direct_scid.is_dir() {
        return direct_scid;
    }
    let direct_user_scid = raw.join(GS_7952_USER_SUB).join(GS_7952_SCID_SUB);
    if direct_user_scid.is_dir() {
        return direct_user_scid;
    }
    if leaf == "7952987a" {
        return raw
            .join("saves")
            .join(GS_7952_USER_SUB)
            .join(GS_7952_SCID_SUB);
    }
    let saves_user = raw.join("saves").join(GS_7952_USER_SUB);
    if saves_user.is_dir() {
        return saves_user.join(GS_7952_SCID_SUB);
    }
    for sub in [
        raw.join(GS_7952_TITLE_ID),
        raw.join("data").join(GS_7952_TITLE_ID),
        raw.join("saves").join(GS_7952_TITLE_ID),
        raw.join("app").join("saves").join(GS_7952_TITLE_ID),
        raw.join("build").join("saves").join(GS_7952_TITLE_ID),
    ] {
        if sub.is_dir() {
            return sub
                .join("saves")
                .join(GS_7952_USER_SUB)
                .join(GS_7952_SCID_SUB);
        }
    }
    if gs_dir_contains_tilde_containers(raw) || gs_dir_contains_legacy_plain_containers(raw) {
        return raw.to_path_buf();
    }
    if leaf == "xgamesave" {
        return raw.to_path_buf();
    }
    // Brand-new or empty shared directory: initialize standard 7952987A hierarchy
    gs_append_7952_container_tail(raw)
}

fn gs_migrate_legacy_xgamesave_if_needed(target_root: &std::path::Path, legacy_xgs: &std::path::Path) {
    if !legacy_xgs.is_dir() {
        return;
    }
    if gs_dir_contains_tilde_containers(target_root) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(legacy_xgs) else {
        return;
    };
    let mut migrated = 0usize;
    for ent in rd.flatten() {
        if !ent.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let cname = ent.file_name().to_string_lossy().into_owned();
        if cname.starts_with('.') {
            continue;
        }
        let cpath = ent.path();
        let display = std::fs::read_to_string(cpath.join(".display_name"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| cname.clone());
        let mut blobs = Vec::new();
        if let Ok(brd) = std::fs::read_dir(&cpath) {
            for bent in brd.flatten() {
                if !bent.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let bname = bent.file_name().to_string_lossy().into_owned();
                if bname.starts_with('.') {
                    continue;
                }
                if let Ok(bytes) = std::fs::read(bent.path()) {
                    blobs.push((bname, bytes));
                }
            }
        }
        if blobs.is_empty() {
            continue;
        }
        blobs.sort_by(|a, b| a.0.cmp(&b.0));
        if gs_write_new_version_7952(target_root, &cname, &display, &blobs).is_ok() {
            migrated += 1;
        }
    }
    if migrated > 0 {
        pc_log!(
            "PC Save auto-migrated {} legacy xgamesave container(s) -> {}",
            migrated,
            target_root.display()
        );
    }
}

fn gs_root_dir_7952() -> std::path::PathBuf {
    if let Some(staged) = crate::diag_f9_replay::staged_save_dir() {
        let _ = std::fs::create_dir_all(staged);
        return staged.clone();
    }
    if let Ok(raw) = std::env::var("GTA6_SAVE_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let resolved = gs_resolve_save_root_7952(std::path::Path::new(trimmed));
            let _ = std::fs::create_dir_all(&resolved);
            return resolved;
        }
    }
    let saves_base = crate::pc_platform::build_dir().join("saves");
    let default_root = gs_append_7952_container_tail(&saves_base);
    let _ = std::fs::create_dir_all(&default_root);
    let _g = gs_io_lock().lock();
    gs_migrate_legacy_xgamesave_if_needed(&default_root, &saves_base.join("xgamesave"));
    default_root
}

fn gs_write_new_version_7952(
    root: &std::path::Path,
    container_name: &str,
    display_name: &str,
    blobs: &[(String, Vec<u8>)],
) -> std::io::Result<u64> {
    let cdir = root.join(gs_7952_container_folder_name(container_name));
    std::fs::create_dir_all(&cdir)?;
    let mut prev_highest = 0u64;
    if let Ok(rd) = std::fs::read_dir(&cdir) {
        for ent in rd.flatten() {
            if let Some(vnum) = gs_parse_version_dir_num(&ent.file_name().to_string_lossy()) {
                prev_highest = prev_highest.max(vnum);
            }
        }
    }
    let next_ver = prev_highest + 1;
    let stage = cdir.join(format!("v{next_ver}.new"));
    let final_dir = cdir.join(format!("v{next_ver}"));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)?;

    let blob_names: Vec<String> = blobs.iter().map(|(n, _)| n.clone()).collect();
    let man_bytes = gs_7952_encode_manifest(container_name, display_name, &blob_names);
    std::fs::write(stage.join("manifest"), &man_bytes)?;
    for (i, (_, bytes)) in blobs.iter().enumerate() {
        std::fs::write(stage.join(i.to_string()), bytes)?;
    }
    std::fs::rename(&stage, &final_dir)?;
    gs_prune_older_versions_7952(&cdir, next_ver);
    Ok(next_ver)
}

fn gs_read_legacy_plain_container_blobs(
    legacy_dir: &std::path::Path,
) -> Option<(String, Vec<(String, Vec<u8>)>)> {
    if !legacy_dir.is_dir() {
        return None;
    }
    let display = std::fs::read_to_string(legacy_dir.join(".display_name"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            legacy_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let mut blobs = Vec::new();
    let rd = std::fs::read_dir(legacy_dir).ok()?;
    for ent in rd.flatten() {
        let fname = ent.file_name().to_string_lossy().into_owned();
        if fname.starts_with('.') {
            continue;
        }
        if ent.file_type().is_ok_and(|t| t.is_file()) {
            if let Ok(bytes) = std::fs::read(ent.path()) {
                blobs.push((fname, bytes));
            }
        }
    }
    if blobs.is_empty() {
        return None;
    }
    Some((display, blobs))
}

fn gs_collect_containers_7952(
    root: &std::path::Path,
    prefix: Option<&str>,
) -> Vec<(String, String, u32, u64, i64)> {
    let _g = gs_io_lock().lock();
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_lower = std::collections::HashSet::<String>::new();
    let mut legacy_dirs = Vec::new();

    for ent in rd.flatten() {
        if !ent.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let fname = ent.file_name().to_string_lossy().into_owned();
        if fname.starts_with('.') {
            continue;
        }
        let path = ent.path();
        if let Some(ver) = gs_find_latest_version_7952(&path) {
            if ver.blobs.is_empty() {
                continue;
            }
            if let Some(pfx) = prefix {
                if !pfx.is_empty() && !ver.name.starts_with(pfx) {
                    continue;
                }
            }
            let mut total = 0u64;
            let mut latest = 0i64;
            for i in 0..ver.blobs.len() {
                if let Ok(meta) = std::fs::metadata(ver.dir.join(i.to_string())) {
                    total += meta.len();
                    if let Ok(mt) = meta.modified() {
                        if let Ok(d) = mt.duration_since(std::time::UNIX_EPOCH) {
                            latest = latest.max(d.as_secs() as i64);
                        }
                    }
                }
            }
            seen_lower.insert(ver.name.to_ascii_lowercase());
            out.push((ver.name, ver.display, ver.blobs.len() as u32, total, latest));
        } else if !gs_is_tilde_hashed_dir_name(&fname) {
            legacy_dirs.push((fname, path));
        }
    }

    // Fallback: also enumerate any legacy plain containers not yet in 7952987A (e.g. F9 replay / bench)
    for (fname, path) in legacy_dirs {
        if seen_lower.contains(&fname.to_ascii_lowercase()) {
            continue;
        }
        if let Some(pfx) = prefix {
            if !pfx.is_empty() && !fname.starts_with(pfx) {
                continue;
            }
        }
        let display = std::fs::read_to_string(path.join(".display_name"))
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fname.clone());
        let mut count = 0u32;
        let mut total = 0u64;
        let mut latest = 0i64;
        if let Ok(brd) = std::fs::read_dir(&path) {
            for bent in brd.flatten() {
                let bn = bent.file_name().to_string_lossy().into_owned();
                if bn.starts_with('.') {
                    continue;
                }
                if let Ok(meta) = bent.metadata() {
                    if meta.is_file() {
                        count += 1;
                        total += meta.len();
                        if let Ok(mt) = meta.modified() {
                            if let Ok(d) = mt.duration_since(std::time::UNIX_EPOCH) {
                                latest = latest.max(d.as_secs() as i64);
                            }
                        }
                    }
                }
            }
        }
        if count > 0 {
            out.push((fname, display, count, total, latest));
        }
    }
    out
}

fn gs_list_blobs_7952(
    root: &std::path::Path,
    container_name: &str,
    prefix: Option<&str>,
) -> Vec<(String, u32)> {
    let _g = gs_io_lock().lock();
    let cdir = root.join(gs_7952_container_folder_name(container_name));
    if let Some(ver) = gs_find_latest_version_7952(&cdir) {
        let mut out = Vec::new();
        for (i, bname) in ver.blobs.iter().enumerate() {
            if let Some(pfx) = prefix {
                if !pfx.is_empty() && !bname.starts_with(pfx) {
                    continue;
                }
            }
            if let Ok(meta) = std::fs::metadata(ver.dir.join(i.to_string())) {
                out.push((bname.clone(), meta.len() as u32));
            }
        }
        return out;
    }
    // Fallback for legacy plain container (e.g. F9 replay staged dir)
    let legacy = root.join(gs_sanitize(container_name));
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&legacy) {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if fname.starts_with('.') {
                continue;
            }
            if let Some(pfx) = prefix {
                if !pfx.is_empty() && !fname.starts_with(pfx) {
                    continue;
                }
            }
            if let Ok(meta) = ent.metadata() {
                if meta.is_file() {
                    out.push((fname, meta.len() as u32));
                }
            }
        }
    }
    out
}

fn gs_read_blobs_7952(
    root: &std::path::Path,
    container_name: &str,
    blob_names: *const *const c_char,
    count_in: u32,
) -> Result<Vec<(String, Vec<u8>)>, HRESULT> {
    let _g = gs_io_lock().lock();
    let cdir = root.join(gs_7952_container_folder_name(container_name));
    let mut requested = Vec::new();
    if !blob_names.is_null() && count_in > 0 {
        for i in 0..(count_in as usize) {
            let p = unsafe { *blob_names.add(i) };
            if let Some(name) = unsafe { cstr_opt(p) } {
                requested.push(name);
            }
        }
    }

    if let Some(ver) = gs_find_latest_version_7952(&cdir) {
        let mut out = Vec::new();
        if !requested.is_empty() {
            for req in requested {
                let idx = ver
                    .blobs
                    .iter()
                    .position(|b| b == &req || b.eq_ignore_ascii_case(&req));
                let Some(i) = idx else {
                    return Err(E_GS_BLOB_NOT_FOUND);
                };
                match std::fs::read(ver.dir.join(i.to_string())) {
                    Ok(bytes) => out.push((req, bytes)),
                    Err(_) => return Err(E_GS_BLOB_NOT_FOUND),
                }
            }
        } else {
            for (i, bname) in ver.blobs.iter().enumerate() {
                if let Ok(bytes) = std::fs::read(ver.dir.join(i.to_string())) {
                    out.push((bname.clone(), bytes));
                }
            }
        }
        return if out.is_empty() {
            Err(E_GS_BLOB_NOT_FOUND)
        } else {
            Ok(out)
        };
    }

    // Legacy plain container fallback (F9 replay / bench temp dir)
    let legacy = root.join(gs_sanitize(container_name));
    let mut out = Vec::new();
    if !requested.is_empty() {
        for req in requested {
            let path = legacy.join(gs_sanitize(&req));
            match std::fs::read(&path) {
                Ok(bytes) => out.push((req, bytes)),
                Err(_) => return Err(E_GS_BLOB_NOT_FOUND),
            }
        }
    } else if let Ok(rd) = std::fs::read_dir(&legacy) {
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
        Err(E_GS_BLOB_NOT_FOUND)
    } else {
        Ok(out)
    }
}

fn gs_commit_update_7952(u: &mut GsUpdate) -> HRESULT {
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

    let _g = gs_io_lock().lock();
    let cdir = u.root.join(gs_7952_container_folder_name(&u.container_name));
    let mut blob_map = std::collections::BTreeMap::<String, Vec<u8>>::new();
    let mut prev_display = u.container_name.clone();

    if let Some(ver) = gs_find_latest_version_7952(&cdir) {
        prev_display = ver.display;
        for (i, bname) in ver.blobs.iter().enumerate() {
            if let Ok(bytes) = std::fs::read(ver.dir.join(i.to_string())) {
                blob_map.insert(bname.clone(), bytes);
            }
        }
    } else if let Some((ldisp, lblobs)) =
        gs_read_legacy_plain_container_blobs(&u.root.join(gs_sanitize(&u.container_name)))
    {
        prev_display = ldisp;
        for (bn, bytes) in lblobs {
            blob_map.insert(bn, bytes);
        }
    }

    for del in u.deletes.drain(..) {
        blob_map.remove(&del);
    }
    for (name, bytes) in u.writes.drain(..) {
        blob_map.insert(name, bytes);
    }

    let display = u
        .display_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&prev_display)
        .to_owned();
    let blobs_vec: Vec<(String, Vec<u8>)> = blob_map.into_iter().collect();
    let total_bytes: usize = blobs_vec.iter().map(|(_, b)| b.len()).sum();

    match gs_write_new_version_7952(&u.root, &u.container_name, &display, &blobs_vec) {
        Ok(ver_num) => {
            pc_log!(
                "PC Save wrote 7952987A {}/v{} ({} blobs, {} bytes)",
                u.container_name,
                ver_num,
                blobs_vec.len(),
                total_bytes
            );
            S_OK
        }
        Err(e) => {
            pc_log!(
                "PC Save 7952987A commit failed ({}): {e}",
                u.container_name
            );
            E_INVALIDARG
        }
    }
}

fn gs_delete_container_7952(root: &std::path::Path, name: &str) -> HRESULT {
    let _g = gs_io_lock().lock();
    let mut hr = S_OK;
    for dir in [
        root.join(gs_7952_container_folder_name(name)),
        root.join(gs_sanitize(name)),
    ] {
        if dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                pc_log!("PC Save delete container({name}) failed ({}): {e}", dir.display());
                hr = E_INVALIDARG;
            } else {
                pc_log!("PC Save delete container({name}) -> {}", dir.display());
            }
        }
    }
    hr
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gs_7952_fnv1a_container_hashes_match_ecosystem_standard() {
        assert_eq!(
            gs_7952_container_folder_name("SARC0000"),
            "SARC0000~f3a9b4e1a0576c96"
        );
        assert_eq!(
            gs_7952_container_folder_name("Player"),
            "Player~333dc56ddffd8ea0"
        );
        assert_eq!(
            gs_7952_container_folder_name("SettingsProfileSettings"),
            "SettingsProfileSettings~0b4e25fca06268d0"
        );
    }

    #[test]
    fn gs_7952_manifest_roundtrip_and_atomic_v1_v2_commit_read_delete() {
        let root = std::env::temp_dir().join(format!(
            "snap_gs7952_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let dat1 = vec![0x11u8; 2048];
        let hdr1 = vec![0x22u8; 296];
        let dat2 = vec![0x33u8; 4096];

        // Commit v1
        let mut u1 = GsUpdate {
            root: root.clone(),
            container_name: "SARC0000".to_owned(),
            display_name: Some("Slot 0".to_owned()),
            writes: vec![
                ("Save Game Data".to_owned(), dat1.clone()),
                ("Save Game Header".to_owned(), hdr1.clone()),
            ],
            deletes: Vec::new(),
            in_memory_f9: false,
        };
        assert_eq!(gs_commit_update_7952(&mut u1), S_OK);
        let cdir = root.join("SARC0000~f3a9b4e1a0576c96");
        assert!(cdir.join("v1").join("manifest").is_file());
        assert!(cdir.join("v1").join("0").is_file());
        assert!(cdir.join("v1").join("1").is_file());

        // Commit v2 updating only Save Game Data (Save Game Header preserved, v1 pruned)
        let mut u2 = GsUpdate {
            root: root.clone(),
            container_name: "SARC0000".to_owned(),
            display_name: None,
            writes: vec![("Save Game Data".to_owned(), dat2.clone())],
            deletes: Vec::new(),
            in_memory_f9: false,
        };
        assert_eq!(gs_commit_update_7952(&mut u2), S_OK);
        assert!(cdir.join("v2").join("manifest").is_file());
        assert!(!cdir.join("v1").exists());

        let conts = gs_collect_containers_7952(&root, Some("SARC"));
        assert_eq!(conts.len(), 1);
        assert_eq!(conts[0].0, "SARC0000");
        assert_eq!(conts[0].1, "Slot 0");
        assert_eq!(conts[0].2, 2);

        let blobs = gs_read_blobs_7952(&root, "SARC0000", std::ptr::null(), 0).unwrap();
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[0], ("Save Game Data".to_owned(), dat2));
        assert_eq!(blobs[1], ("Save Game Header".to_owned(), hdr1));

        assert_eq!(gs_delete_container_7952(&root, "SARC0000"), S_OK);
        assert!(!cdir.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gs_7952_auto_migrates_legacy_xgamesave_and_resolves_any_launcher_root() {
        let base = std::env::temp_dir().join(format!(
            "snap_gs7952_mig_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let legacy_xgs = base.join("xgamesave");
        std::fs::create_dir_all(legacy_xgs.join("SARC0015")).unwrap();
        std::fs::write(legacy_xgs.join("SARC0015").join("Save Game Data"), b"LEGACY_SAVE").unwrap();
        std::fs::write(legacy_xgs.join("SARC0015").join("Save Game Header"), vec![0xAAu8; 296]).unwrap();

        let target_7952 = gs_append_7952_container_tail(&base);
        std::fs::create_dir_all(&target_7952).unwrap();
        gs_migrate_legacy_xgamesave_if_needed(&target_7952, &legacy_xgs);

        // Migrated into 7952987A AND original legacy xgamesave left intact
        assert!(legacy_xgs.join("SARC0015").join("Save Game Data").is_file());
        let blobs = gs_read_blobs_7952(&target_7952, "SARC0015", std::ptr::null(), 0).unwrap();
        assert_eq!(blobs[0].1, b"LEGACY_SAVE");

        // Resolve from any ancestor depth (base -> 7952987A -> saves -> 0009... -> 0000...7952987a)
        assert_eq!(gs_resolve_save_root_7952(&base), target_7952);
        assert_eq!(gs_resolve_save_root_7952(&base.join("7952987A")), target_7952);
        assert_eq!(gs_resolve_save_root_7952(&target_7952), target_7952);

        let _ = std::fs::remove_dir_all(&base);
    }
}
