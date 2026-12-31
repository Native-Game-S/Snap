//! Phase 3.2: Native Queues, Native Fences, Frame Pacing, RAGE Submit/Present
//! Direct Replacements, Native Device Entry & Linear Texture Layout Queries.
//!
//! Architecture:
//! - RAGE's queue globals (`DirectQueueRaw`, `AsyncQueue0..3`) store REAL native PC
//!   `ID3D12CommandQueue*` pointers (ZERO `XboxQueue` COM wrapper!).
//! - RAGE's fence slots (`[qwrap + 0x10]`) store REAL native PC `ID3D12Fence*` pointers
//!   (ZERO `XboxFence` COM wrapper!).
//! - `0x024821dd` (`ExecuteCommandListsX`), `0x024824c1`/`0x0248d847` (`PresentX`),
//!   `0x02482608` (`Queue::Signal`), `0x024841a6` (`GetTimestampFrequency`),
//!   `0x01d0b2b0` (`CreateFence`), `0x04fb0a90` (`CpuWaitFence`), `0x02481ca0`
//!   (`QueryRefresh`), and frame-pacing call sites call directly into this module via
//!   build-time `pe_relinker` patches.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows_core::{Interface, PCWSTR};

use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::{buffer, cmdlist, descriptors, device, present, safety, tex_cooked};

pub type HRESULT = i32;
pub const S_OK: HRESULT = 0;
pub const S_FALSE: HRESULT = 1;
pub const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;
pub const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

pub type Iid = [u8; 16];

// =============================================================================
// Lock-Free Native Queue Metadata Table (`raw ID3D12CommandQueue* -> (kind, wd_slot)`)
// =============================================================================

struct QueueMetaSlot {
    key: AtomicUsize,
    kind: AtomicU32,
    wd_slot: AtomicU32,
    last_buf_wait_fv: AtomicU64,
    last_tex_wait_fv: AtomicU64,
    last_tex_wait_seq: AtomicU64,
    last_dtex_wait_fv: AtomicU64,
    last_mtex_wait_fv: AtomicU64,
}

const MAX_QUEUES: usize = 16;
static QUEUE_META: [QueueMetaSlot; MAX_QUEUES] = [const {
    QueueMetaSlot {
        key: AtomicUsize::new(0),
        kind: AtomicU32::new(0),
        wd_slot: AtomicU32::new(u32::MAX),
        last_buf_wait_fv: AtomicU64::new(0),
        last_tex_wait_fv: AtomicU64::new(0),
        last_tex_wait_seq: AtomicU64::new(0),
        last_dtex_wait_fv: AtomicU64::new(0),
        last_mtex_wait_fv: AtomicU64::new(0),
    }
}; MAX_QUEUES];

fn register_queue_meta(raw: *mut c_void, kind: u32, wd_slot: u32) {
    let key = raw as usize;
    if key == 0 {
        return;
    }
    for slot in &QUEUE_META {
        let cur = slot.key.load(Ordering::Acquire);
        if cur == key {
            return;
        }
        if cur == 0
            && slot
                .key
                .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            slot.kind.store(kind, Ordering::Release);
            slot.wd_slot.store(wd_slot, Ordering::Release);
            return;
        }
    }
}

#[inline]
fn lookup_queue_meta_slot(raw: *mut c_void) -> (u32, u32, Option<&'static QueueMetaSlot>) {
    let key = raw as usize;
    for slot in &QUEUE_META {
        let cur = slot.key.load(Ordering::Acquire);
        if cur == key {
            return (
                slot.kind.load(Ordering::Relaxed),
                slot.wd_slot.load(Ordering::Relaxed),
                Some(slot),
            );
        }
        if cur == 0 {
            break;
        }
    }
    if let Some(g) = device::gpu() {
        if key == g.compute_queue.as_raw() as usize {
            return (2, g.compute_queue_slot, None);
        }
        if key == g.copy_queue.as_raw() as usize {
            return (3, g.copy_queue_slot, None);
        }
        if key == g.tex_copy_queue.as_raw() as usize {
            return (3, g.tex_copy_queue_slot, None);
        }
        return (0, g.direct_queue_slot, None);
    }
    (0, u32::MAX, None)
}

fn ensure_core_queues_registered() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        if let Some(g) = device::gpu() {
            register_queue_meta(g.direct_queue.as_raw(), 0, g.direct_queue_slot);
            if g.compute_queue.as_raw() != g.direct_queue.as_raw() {
                register_queue_meta(g.compute_queue.as_raw(), 2, g.compute_queue_slot);
            }
            register_queue_meta(g.copy_queue.as_raw(), 3, g.copy_queue_slot);
            register_queue_meta(g.tex_copy_queue.as_raw(), 3, g.tex_copy_queue_slot);
            register_queue_meta(g.upload_queue.as_raw(), 0, g.upload_queue_slot);
        }
    });
}

// =============================================================================
// Direct RAGE Replacements: Native Fences, Queues, Present & Frame Pacing
// =============================================================================

/// Replaces `0x01d0b2b0` (`sga::CreateFence`): returns a REAL native `ID3D12Fence*` directly.
pub extern "C" fn fence_create_rage() -> *mut c_void {
    let Some(g) = device::gpu() else {
        return std::ptr::null_mut();
    };
    match unsafe { g.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
        Ok(f) => f.into_raw(),
        Err(e) => {
            safety::log_line(&format!("WARN: Native CreateFence failed: {e:?}"));
            std::ptr::null_mut()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FenceWaitStep {
    Complete,
    DeviceRemoved,
    SubmissionFrozen,
    KeepWaiting,
}

#[inline]
fn eval_fence_wait_step(cur: u64, want: u64, submission_frozen: bool) -> FenceWaitStep {
    if cur == u64::MAX {
        FenceWaitStep::DeviceRemoved
    } else if cur >= want {
        FenceWaitStep::Complete
    } else if submission_frozen {
        FenceWaitStep::SubmissionFrozen
    } else {
        FenceWaitStep::KeepWaiting
    }
}

/// Replaces `0x04fb0a90` (`sga::CpuWaitFenceInner(fence_raw, val56, spin_flag)`).
/// Both `0x04fb0a50` and `0x04fb0910` call this with a REAL native `ID3D12Fence*`.
/// Waits until the GPU fence reaches `val`, a real `DeviceRemoved` (`u64::MAX`/TDR) occurs,
/// or submission is frozen by shutdown/watchdog — never returns early on a fixed timeout
/// while GPU work is still pending.
pub extern "C" fn fence_wait_rage(fence_raw: *mut c_void, val_encoded: u64, _spin_flag: u32) {
    if fence_raw.is_null() {
        return;
    }
    let val = val_encoded & 0x00FF_FFFF_FFFF_FFFF;
    if val == 0 {
        return;
    }
    let Some(fence) = (unsafe { <ID3D12Fence as Interface>::from_raw_borrowed(&fence_raw) }) else {
        return;
    };
    let done = unsafe { fence.GetCompletedValue() };
    if done == u64::MAX {
        device::check_device_removed(0x887A_0005_u32 as i32, "fence_wait_rage");
        return;
    }
    if done >= val {
        crate::stutter::deep_note_fence_call(false);
        crate::profile::lowframe_note_fence_wait(false);
        return;
    }
    crate::stutter::deep_note_fence_call(true);
    crate::stutter::deep_event(
        crate::stutter::DEV_FENCE_WAIT_IN,
        ((fence_raw as usize as u64) & 0xffff_ffff) | ((done & 0xffff_ffff) << 32),
        val,
    );
    let _thr_st = crate::sync_ring::ScopedThreadState::enter(
        crate::sync_ring::THR_CPU_FENCE_WAIT_RAGE,
        fence_raw,
        val,
        0,
    );
    let t_wait = crate::stutter::io_tex_enabled().then(Instant::now);
    crate::profile::lowframe_note_fence_wait(true);
    let ev = device::thread_local_fence_event();
    if ev.is_null() {
        crate::profile::lowframe_note_fence_wait(false);
        return;
    }
    const WAIT_SLICE_MS: u32 = 3000;
    unsafe {
        let mut attempt: u64 = 0;
        loop {
            attempt = attempt.saturating_add(1);
            device::reset_win_event(ev);
            let cur_pre = fence.GetCompletedValue();
            match eval_fence_wait_step(cur_pre, val, safety::is_submission_frozen()) {
                FenceWaitStep::DeviceRemoved => {
                    crate::profile::lowframe_note_fence_wait(false);
                    device::check_device_removed(0x887A_0005_u32 as i32, "fence_wait_rage");
                    return;
                }
                FenceWaitStep::Complete | FenceWaitStep::SubmissionFrozen => break,
                FenceWaitStep::KeepWaiting => {}
            }
            if let Err(err) = fence.SetEventOnCompletion(val, HANDLE(ev)) {
                let cur_err = fence.GetCompletedValue();
                match eval_fence_wait_step(cur_err, val, safety::is_submission_frozen()) {
                    FenceWaitStep::DeviceRemoved => {
                        crate::profile::lowframe_note_fence_wait(false);
                        device::check_device_removed(
                            err.code().0,
                            "fence_wait_rage_set_event",
                        );
                        return;
                    }
                    FenceWaitStep::Complete | FenceWaitStep::SubmissionFrozen => break,
                    FenceWaitStep::KeepWaiting => {
                        if attempt == 1 || attempt % 50 == 0 {
                            safety::log_line(&format!(
                                "WARN: fence_wait_rage SetEventOnCompletion failed ({err:?}, want={val}, cur={cur_err}); retrying"
                            ));
                        }
                        device::check_device_removed_fast();
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        continue;
                    }
                }
            }
            let wait_res = WaitForSingleObject(ev, WAIT_SLICE_MS);
            let cur = fence.GetCompletedValue();
            match eval_fence_wait_step(cur, val, safety::is_submission_frozen()) {
                FenceWaitStep::DeviceRemoved => {
                    crate::profile::lowframe_note_fence_wait(false);
                    device::check_device_removed(0x887A_0006_u32 as i32, "fence_wait_rage_timeout");
                    return;
                }
                FenceWaitStep::Complete | FenceWaitStep::SubmissionFrozen => break,
                FenceWaitStep::KeepWaiting => {
                    if wait_res != 0 && (attempt == 3 || (attempt > 3 && (attempt - 3) % 5 == 0)) {
                        let elapsed_s = attempt.saturating_mul((WAIT_SLICE_MS / 1000) as u64);
                        safety::log_line(&format!(
                            "WARN: fence_wait_rage still waiting after {elapsed_s}s (want={val}, cur={cur})"
                        ));
                        device::check_device_removed_fast();
                    }
                }
            }
        }
    }
    crate::profile::lowframe_note_fence_wait(false);
    if let Some(t0) = t_wait {
        let wus = t0.elapsed().as_micros() as u64;
        crate::stutter::deep_event(crate::stutter::DEV_FENCE_WAIT_OUT, wus, val);
        crate::stutter::note_cpu_fence_wait_tagged(crate::stutter::FENCE_SRC_RAGE, wus);
    }
}

static COMPLETED_WAITS_ELIDED: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn completed_waits_elided() -> u64 {
    COMPLETED_WAITS_ELIDED.load(Ordering::Relaxed)
}

#[inline]
fn diag_no_wait_elide() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("GTA6_DIAG_NO_WAIT_ELIDE").is_ok_and(|v| v.trim() == "1"))
}

/// Pure helper deciding whether a GPU queue `Wait(fence, val)` can be elided because `fence`
/// has already reached `val` on the GPU (disabled under D3D12 Debug Layer so validation tracks
/// every cross-queue sync edge).
#[inline]
fn can_elide_completed_wait(done: u64, val: u64, debug_layer: bool) -> bool {
    !debug_layer && !diag_no_wait_elide() && done != u64::MAX && done >= val
}

/// Replaces `call [rax + 0x118]` (`ExecuteCommandListsX`) at `0x024821dd` inside `0x02481e90`.
pub extern "C" fn queue_exec_rage(
    queue_raw: *mut c_void,
    count: u32,
    lists: *const *mut c_void,
    _token: u64,
    _flags: u32,
) {
    // Watchdog shutdown: never submit new work after the queue has been frozen.
    if safety::is_submission_frozen() {
        return;
    }
    let _bb_exec = crate::blackbox::ScopedThreadOp::enter(
        crate::blackbox::OP_EXEC_CMDLIST,
        "queue_exec_rage",
        1,
    );
    assert!(count != 0 && !lists.is_null(), "0x24821dd: queue={queue_raw:p} count={count} lists={lists:p}");
    crate::sync_ring::note_submission_thread();
    ensure_core_queues_registered();
    let g = device::gpu().expect("0x24821dd: no GPU");
    let nq = unsafe { ID3D12CommandQueue::from_raw_borrowed(&queue_raw) }
        .expect("0x24821dd: null queue");
    let (kind, wd_slot, qmeta) = lookup_queue_meta_slot(queue_raw);
    crate::streamline::note_render_submit(kind);
    crate::xess::note_render_submit(kind);
    let slice = unsafe { std::slice::from_raw_parts(lists, count as usize) };

    // GPU-side synchronization for native Buffer / Image / Cooked texture DMA uploads.
    // Deduplicate per-queue `Wait(f, fv)` (in-order D3D12 queues need at most one Wait per fv).
    let (mut buf_fp, mut buf_fv) = (std::ptr::null_mut(), 0u64);
    let buf_ok = {
        let _st = crate::sync_ring::ScopedThreadState::enter(
            crate::sync_ring::THR_SUB_EXEC_WAIT_BUF,
            std::ptr::null_mut(),
            0,
            wd_slot as u64,
        );
        buffer::pending_upload_fence(&mut buf_fp, &mut buf_fv)
    };
    let need_tex_seq = slice
        .iter()
        .map(|&p| cmdlist::cl_needed_tex_seq(p).unwrap_or_else(tex_cooked::current_recorded_seq))
        .max()
        .unwrap_or(0);
    let (mut tex_fp, mut tex_fv) = (std::ptr::null_mut(), 0u64);
    let tex_ok = if need_tex_seq == 0
        || qmeta.is_some_and(|m| m.last_tex_wait_seq.load(Ordering::Acquire) >= need_tex_seq)
    {
        0
    } else {
        let _st = crate::sync_ring::ScopedThreadState::enter(
            crate::sync_ring::THR_SUB_EXEC_WAIT_TEX,
            std::ptr::null_mut(),
            0,
            wd_slot as u64,
        );
        tex_cooked::pending_async_fence_for_seq(need_tex_seq, &mut tex_fp, &mut tex_fv)
    };
    let (mut dtex_fp, mut dtex_fv) = (std::ptr::null_mut(), 0u64);
    let dtex_ok = tex_cooked::pending_direct_tex_fence(&mut dtex_fp, &mut dtex_fv);

    if crate::profile::trace_mode() {
        crate::stutter::note_sub_exec_qpc(crate::present::qpc_now_raw());
    }
    crate::profile::lowframe_note_sub_exec();
    crate::stutter::note_sub_tid();
    crate::diag_desc_audit::note_sub_tid();
    crate::stutter::deep_event(crate::stutter::DEV_SUB_EXEC, kind as u64, count as u64);
    let t0 = Instant::now();
    safety::note_exec_cl();
    let dbg_layer = safety::debug_layer_enabled();
    let (mtex_ok, mtex_fp, mtex_fv) = tex_cooked::flush_pending_mapped_tex_direct_if_any(g);
    let (submitted, sig_slot, sig_fv) = {
        let _st = crate::sync_ring::ScopedThreadState::enter(
            crate::sync_ring::THR_SUB_EXEC_SUBMIT,
            std::ptr::null_mut(),
            count as u64,
            wd_slot as u64,
        );
        let _ql = g.lock_queue(nq);
        let audit_on = crate::diag_gpu_audit::enabled();
        let (mut w_buf, mut w_tex, mut w_dtex) = (false, false, false);
        if mtex_ok != 0
            && !(kind == 0 && wd_slot == g.direct_queue_slot)
            && qmeta.map_or(true, |m| m.last_mtex_wait_fv.load(Ordering::Acquire) < mtex_fv)
        {
            let f = unsafe { ID3D12Fence::from_raw_borrowed(&mtex_fp) }.unwrap_or_else(|| {
                panic!("pending mapped tex upload without fence: queue={queue_raw:p} value={mtex_fv}")
            });
            let done = unsafe { f.GetCompletedValue() };
            if can_elide_completed_wait(done, mtex_fv, dbg_layer) {
                COMPLETED_WAITS_ELIDED.fetch_add(1, Ordering::Relaxed);
            } else {
                unsafe { nq.Wait(f, mtex_fv) }.unwrap_or_else(|e| {
                    panic!(
                        "mapped tex upload Wait: queue={queue_raw:p} fence={mtex_fp:p} value={mtex_fv} hr={:?}",
                        e.code()
                    )
                });
            }
            if let Some(m) = qmeta {
                m.last_mtex_wait_fv.fetch_max(mtex_fv, Ordering::AcqRel);
            }
        }
        if buf_ok != 0 && qmeta.map_or(true, |m| m.last_buf_wait_fv.load(Ordering::Acquire) < buf_fv) {
            let f = unsafe { ID3D12Fence::from_raw_borrowed(&buf_fp) }.unwrap_or_else(|| {
                panic!("pending buf upload without fence: queue={queue_raw:p} value={buf_fv}")
            });
            let done = unsafe { f.GetCompletedValue() };
            if can_elide_completed_wait(done, buf_fv, dbg_layer) {
                COMPLETED_WAITS_ELIDED.fetch_add(1, Ordering::Relaxed);
                if audit_on {
                    crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, false, true);
                }
            } else {
                if audit_on && done != u64::MAX && done >= buf_fv {
                    crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, false, true);
                }
                w_buf = true;
                unsafe { nq.Wait(f, buf_fv) }.unwrap_or_else(|e| {
                    panic!(
                        "buf upload Wait: queue={queue_raw:p} fence={buf_fp:p} value={buf_fv} hr={:?}",
                        e.code()
                    )
                });
                if wd_slot != u32::MAX {
                    crate::sync_ring::record(
                        wd_slot as usize,
                        crate::sync_ring::OP_WAIT,
                        crate::sync_ring::TAG_EXEC_WAIT_BUF,
                        buf_fp,
                        buf_fv,
                        0,
                    );
                }
            }
            if let Some(m) = qmeta {
                m.last_buf_wait_fv.fetch_max(buf_fv, Ordering::AcqRel);
            }
        }
        if tex_ok != 0 && qmeta.map_or(true, |m| m.last_tex_wait_fv.load(Ordering::Acquire) < tex_fv) {
            let f = unsafe { ID3D12Fence::from_raw_borrowed(&tex_fp) }.unwrap_or_else(|| {
                panic!("pending tex upload without fence: queue={queue_raw:p} value={tex_fv}")
            });
            let done = unsafe { f.GetCompletedValue() };
            if can_elide_completed_wait(done, tex_fv, dbg_layer) {
                COMPLETED_WAITS_ELIDED.fetch_add(1, Ordering::Relaxed);
                if audit_on {
                    crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, false, true);
                }
            } else {
                if audit_on && done != u64::MAX && done >= tex_fv {
                    crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, false, true);
                }
                w_tex = true;
                unsafe { nq.Wait(f, tex_fv) }.unwrap_or_else(|e| {
                    panic!(
                        "tex upload Wait: queue={queue_raw:p} fence={tex_fp:p} value={tex_fv} hr={:?}",
                        e.code()
                    )
                });
                if wd_slot != u32::MAX {
                    crate::sync_ring::record(
                        wd_slot as usize,
                        crate::sync_ring::OP_WAIT,
                        crate::sync_ring::TAG_EXEC_WAIT_TEX,
                        tex_fp,
                        tex_fv,
                        0,
                    );
                }
            }
            if let Some(m) = qmeta {
                m.last_tex_wait_fv.fetch_max(tex_fv, Ordering::AcqRel);
                m.last_tex_wait_seq.fetch_max(need_tex_seq, Ordering::AcqRel);
            }
        } else if need_tex_seq > 0 {
            if let Some(m) = qmeta {
                m.last_tex_wait_seq.fetch_max(need_tex_seq, Ordering::AcqRel);
            }
        }
        if dtex_ok != 0 && qmeta.map_or(true, |m| m.last_dtex_wait_fv.load(Ordering::Acquire) < dtex_fv) {
            let f = unsafe { ID3D12Fence::from_raw_borrowed(&dtex_fp) }.unwrap_or_else(|| {
                panic!("pending direct tex upload without fence: queue={queue_raw:p} value={dtex_fv}")
            });
            let done = unsafe { f.GetCompletedValue() };
            if can_elide_completed_wait(done, dtex_fv, dbg_layer) {
                COMPLETED_WAITS_ELIDED.fetch_add(1, Ordering::Relaxed);
                if audit_on {
                    crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, false, true);
                }
            } else {
                if audit_on && done != u64::MAX && done >= dtex_fv {
                    crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, false, true);
                }
                w_dtex = true;
                unsafe { nq.Wait(f, dtex_fv) }.unwrap_or_else(|e| {
                    panic!(
                        "direct tex upload Wait: queue={queue_raw:p} fence={dtex_fp:p} value={dtex_fv} hr={:?}",
                        e.code()
                    )
                });
            }
            if let Some(m) = qmeta {
                m.last_dtex_wait_fv.fetch_max(dtex_fv, Ordering::AcqRel);
            }
        }
        let audit_batch = if audit_on {
            let (bid, wmask) =
                crate::diag_gpu_audit::note_exec_batch_begin(wd_slot, slice.len(), w_buf, w_tex, w_dtex);
            (bid, wd_slot as u8, wmask)
        } else {
            (0, 0, 0)
        };
        let (sub, last_sh64) =
            cmdlist::execute_batch_on_queue(nq.as_raw(), slice.as_ptr(), slice.len() as u32, audit_batch);
        if sub {
            if wd_slot != u32::MAX {
                crate::sync_ring::record(
                    wd_slot as usize,
                    crate::sync_ring::OP_EXEC,
                    crate::sync_ring::TAG_EXEC_BATCH,
                    std::ptr::null_mut(),
                    last_sh64,
                    slice.len().min(u16::MAX as usize) as u16,
                );
            }
            let (ss, sf) = if kind == 0
                && wd_slot == g.direct_queue_slot
                && present::WORLD_FRAME_COUNT.load(Ordering::Relaxed) >= 4
                && !dbg_layer
            {
                (wd_slot, safety::note_deferred_queue_execute(wd_slot))
            } else {
                device::signal_queue_fence_locked(g, nq, kind, wd_slot)
            };
            (true, ss, sf)
        } else {
            (false, u32::MAX, 0)
        }
    };
    let ecl_us = t0.elapsed().as_micros() as u64;
    present::perf_add_exec_cl(ecl_us);
    crate::stutter::note_exec_cl(ecl_us);
    if dbg_layer {
        present::poll_debug_messages(false);
    }
    if submitted {
        crate::profile::note_d3d_exec_cl();
        for &l in slice {
            cmdlist::mark_list_submitted(l, sig_slot, sig_fv);
        }
    }
}

/// Native RAGE SubmissionThread (`0x02482217`) handler for `NODE_TYPE_NATIVE_SIGNAL` (`4`) and
/// `NODE_TYPE_NATIVE_WAIT` (`5`): issues real `ID3D12CommandQueue::Signal` / `Wait` directly on
/// `queue_raw` using the real PC `ID3D12Fence*` stored at `[node + 0x10]` and value at `[node + 0x18]`.
pub extern "C" fn queue_sync_node_rage(queue_raw: *mut c_void, node: *const u8) {
    // The watchdog has stopped ALL submissions; no further D3D calls are permitted.
    if safety::is_submission_frozen() {
        return;
    }
    assert!(!node.is_null(), "0x2482217: null node on queue={queue_raw:p}");
    crate::sync_ring::note_submission_thread();
    let g = device::gpu().expect("0x2482217: no GPU");
    let nq = unsafe { ID3D12CommandQueue::from_raw_borrowed(&queue_raw) }
        .unwrap_or_else(|| panic!("0x2482217: null queue for node={node:p}"));
    let ty = unsafe { *node };
    let fence_raw = unsafe { *(node.add(0x10) as *const *mut c_void) };
    let val = unsafe { *(node.add(0x18) as *const u64) };
    assert!(val != 0, "0x2482217: node={node:p} type={ty} fence={fence_raw:p} value=0");
    let fence = unsafe { ID3D12Fence::from_raw_borrowed(&fence_raw) }
        .unwrap_or_else(|| panic!("0x2482217: node={node:p} type={ty} null fence value={val}"));
    let (_, wd_slot, _) = lookup_queue_meta_slot(queue_raw);
    let _thr_st = crate::sync_ring::ScopedThreadState::enter(
        crate::sync_ring::THR_SUB_SYNC_NODE,
        fence_raw,
        val,
        ((wd_slot as u64) << 8) | (ty as u64),
    );
    let _ql = g.lock_queue(nq);
    if ty == cmdlist::NODE_TYPE_NATIVE_WAIT {
        let done = unsafe { fence.GetCompletedValue() };
        if can_elide_completed_wait(done, val, safety::debug_layer_enabled()) {
            COMPLETED_WAITS_ELIDED.fetch_add(1, Ordering::Relaxed);
            if crate::diag_gpu_audit::enabled() {
                let is_upepoch = crate::sync_ring::is_upload_epoch_fence(fence_raw);
                crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, is_upepoch, false);
            }
            return;
        }
        if crate::diag_gpu_audit::enabled() && done != u64::MAX && done >= val {
            let is_upepoch = crate::sync_ring::is_upload_epoch_fence(fence_raw);
            crate::diag_gpu_audit::note_wait_already_done(wd_slot == 0, is_upepoch, false);
        }
    }
    let (result, counter) = match ty {
        cmdlist::NODE_TYPE_NATIVE_SIGNAL => (unsafe { nq.Signal(fence, val) }, &cmdlist::WV_FENCE_SIGNALS),
        cmdlist::NODE_TYPE_NATIVE_WAIT => (unsafe { nq.Wait(fence, val) }, &cmdlist::WV_FENCE_WAITS),
        _ => panic!("0x2482217: node={node:p} invalid type={ty}"),
    };
    result.unwrap_or_else(|e| panic!(
        "0x2482217: queue={queue_raw:p} node={node:p} type={ty} fence={fence_raw:p} value={val} hr={:?}", e.code()
    ));
    if wd_slot != u32::MAX {
        let is_sig = ty == cmdlist::NODE_TYPE_NATIVE_SIGNAL;
        let is_upepoch = !is_sig && crate::sync_ring::is_upload_epoch_fence(fence_raw);
        if crate::diag_gpu_audit::enabled() {
            crate::diag_gpu_audit::note_sync_node(wd_slot, is_sig, is_upepoch);
        }
        let (op, tag) = if is_sig {
            (crate::sync_ring::OP_SIGNAL, crate::sync_ring::TAG_RAGE_SYNC_SIGNAL)
        } else if is_upepoch {
            (crate::sync_ring::OP_WAIT, crate::sync_ring::TAG_UPLOAD_EPOCH_WAIT)
        } else {
            (crate::sync_ring::OP_WAIT, crate::sync_ring::TAG_RAGE_SYNC_WAIT)
        };
        crate::sync_ring::record(wd_slot as usize, op, tag, fence_raw, val, ty as u16);
    }
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Direct PC Present entry (`0x024824ab` & `0x0248d83c`): receives pointers to RAGE's
/// native scene `ID3D12Resource*` and optional 4K UI `ID3D12Resource*` (`0x05eb2590`).
pub extern "C" fn present_rage(
    pp_scene: *const *mut c_void,
    pp_ui: *const *mut c_void,
) -> HRESULT {
    let res_raw = if !pp_scene.is_null() {
        unsafe { *pp_scene }
    } else {
        std::ptr::null_mut()
    };
    let ui_raw = if !pp_ui.is_null() {
        unsafe { *pp_ui }
    } else {
        std::ptr::null_mut()
    };
    let src_opt = if !res_raw.is_null() {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_raw) }.cloned()
    } else {
        None
    };
    let ui_opt = if !ui_raw.is_null() && ui_raw != res_raw {
        unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&ui_raw) }.cloned()
    } else {
        None
    };
    present::present_resource(src_opt.as_ref(), ui_opt.as_ref());
    S_OK
}

/// Replaces `call [rax + 0x80]` (Xbox `Queue::Signal`) at `0x02482608` inside `0x02481e90`.
pub extern "C" fn queue_signal_rage(
    queue_raw: *mut c_void,
    fence_raw: *mut c_void,
    value: u64,
) -> HRESULT {
    if queue_raw.is_null() || fence_raw.is_null() {
        return E_INVALIDARG;
    }
    let Some(g) = device::gpu() else {
        return S_OK;
    };
    let (Some(nq), Some(nf)) = (unsafe {
        (
            <ID3D12CommandQueue as Interface>::from_raw_borrowed(&queue_raw),
            <ID3D12Fence as Interface>::from_raw_borrowed(&fence_raw),
        )
    }) else {
        return E_INVALIDARG;
    };
    let (_, wd_slot, _) = lookup_queue_meta_slot(queue_raw);
    let _thr_st = crate::sync_ring::ScopedThreadState::enter(
        crate::sync_ring::THR_SUB_QUEUE_SIGNAL,
        fence_raw,
        value,
        wd_slot as u64,
    );
    let _ql = g.lock_queue(nq);
    match unsafe { nq.Signal(nf, value) } {
        Ok(()) => {
            if wd_slot != u32::MAX {
                crate::sync_ring::record(
                    wd_slot as usize,
                    crate::sync_ring::OP_SIGNAL,
                    crate::sync_ring::TAG_RAGE_QUEUE_SIGNAL,
                    fence_raw,
                    value,
                    0,
                );
            }
            S_OK
        }
        Err(e) => {
            device::check_device_removed(e.code().0, "queue_signal_rage");
            e.code().0
        }
    }
}

/// Replaces `call [rax + 0x90]` (Xbox `Queue::GetTimestampFrequency`) at `0x024841a6`.
pub extern "C" fn queue_ts_freq_rage(queue_raw: *mut c_void, out_freq: *mut u64) -> HRESULT {
    if queue_raw.is_null() || out_freq.is_null() {
        return E_INVALIDARG;
    }
    let Some(nq) = (unsafe { <ID3D12CommandQueue as Interface>::from_raw_borrowed(&queue_raw) })
    else {
        return E_INVALIDARG;
    };
    match unsafe { nq.GetTimestampFrequency() } {
        Ok(freq) => {
            unsafe { *out_freq = freq };
            S_OK
        }
        Err(e) => e.code().0,
    }
}

/// Default-OFF diagnostic (`GTA6_DIAG_CONSOLE30_TIMING=1`): reports console-equivalent 60/1 Hz
/// (`is_120=0`) in `query_refresh_rage` and writes `+0x660 = 30` in `apply_settings_rage` so RAGE
/// recomputes `[0x06849844] = 1/30` at `0x022435ea` for console-equivalent 30 fps A/C comparisons.
#[inline]
fn diag_console30_timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("GTA6_DIAG_CONSOLE30_TIMING").is_ok_and(|v| v.trim() == "1")
    })
}

/// Replaces `0x02481ca0` (display refresh probe): queries actual Windows monitor refresh rate via
/// `EnumDisplaySettingsW(NULL, ENUM_CURRENT_SETTINGS, &dm)` and writes it into RAGE globals
/// (`exe+0x0760e660 = is_120hz`, `exe+0x0a9438d4 = (hz, 1)`).
pub extern "C" fn query_refresh_rage() {
    let base = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
    if base == 0 {
        return;
    }
    let (hz, is_120): (u32, u8) = if diag_console30_timing() {
        safety::log_line(
            "DIAG_CONSOLE30_TIMING: forcing query_refresh_rage -> 60/1 Hz (high_refresh=0)",
        );
        (60, 0)
    } else {
        let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        let hz: u32 = if unsafe {
            EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut dm)
        } != 0
            && dm.dmDisplayFrequency >= 24
        {
            dm.dmDisplayFrequency
        } else {
            60
        };
        let is_120: u8 = u8::from(hz >= 120);
        safety::log_line(&format!(
            "Native query_refresh_rage (EnumDisplaySettingsW): {hz}/1 Hz (high_refresh={is_120})"
        ));
        (hz, is_120)
    };
    unsafe {
        *((base + 0x0760_e660) as *mut u8) = is_120;
        *((base + 0x0a94_38d4) as *mut u64) = (1u64 << 32) | (hz as u64);
    }
}

/// Boot single-source guard: during RAGE's post-SwapChain-RT sync call (`0x01eb9b23`, `flag == 0`
/// on frame 0), if live SwapChain dims (`SC_DIM` at `exe+0x075e6fe0/fe4`) already exist and differ
/// from `req`, keep `CSettings` aligned with `live_sc` so `0x007b4d80/dc0` targets and `ENG_RENDER`
/// targets can never split across two resolutions.
fn resolve_apply_settings_dims(
    req: (u32, u32),
    live_sc: Option<(u32, u32)>,
    flag: u32,
    cur_frame: u64,
) -> ((u32, u32), bool) {
    if flag == 0 && cur_frame == 0 {
        if let Some(sc) = live_sc {
            if sc != req {
                return (sc, true);
            }
        }
    }
    (req, false)
}

/// Wraps all 4 call sites of `0x01d70c40` (`frame_settings_mgr_apply(mgr, settings, flag)`):
/// applies ONLY PC display settings (`settings + 0x654` width, `settings + 0x658` height,
/// `settings + 0x660` 60 Hz, `settings + 0x594` `scalingMode = 0` `1:1`, and when `(w, h) != (3840, 2160)`
/// RAGE's native sub-4K 4K-UI canvas `+0x638 = 1`, `+0x63c = 3840`, `+0x640 = 2160` read by `0x05eb2590`)
/// while leaving all console graphics/raytracing `CSettings` fields completely untouched.
pub extern "C" fn apply_settings_rage(mgr: *mut c_void, settings: *mut u8, flag: u32) {
    let base = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
    if base == 0 {
        return;
    }
    if !settings.is_null() {
        let req_dims = present::display_size();
        let live_sc = present::read_engine_swapchain_dims();
        let ((w, h), synced_to_sc) =
            resolve_apply_settings_dims(req_dims, live_sc, flag, present::current_frame());
        if synced_to_sc {
            present::set_live_display_size(w, h);
            safety::log_line(&format!(
                "WARN: [DisplayRes] boot SwapChain RT ({w}x{h}) != display_size ({}x{}); syncing CSettings to SwapChain RT to prevent RenderGraph split",
                req_dims.0, req_dims.1
            ));
        }
        let fps_cap: u32 = if diag_console30_timing() {
            30
        } else if let Some(cap) = crate::pc_settings::fps_cap_override() {
            if cap == 0 { 60 } else { cap }
        } else {
            60
        };
        unsafe {
            // Capture & log full 117-field Series X `CSettings_ORIG` before ANY PC modification.
            crate::pc_settings::capture_and_dump_csettings_orig_117(settings);
            let orig_gi = *(settings.add(0x4a8) as *const i32);
            let orig_spec = *(settings.add(0x4c4) as *const i32);
            let orig_bvh = *(settings.add(0x4f8) as *const i32);
            let orig_lod = *(settings.add(0x524) as *const f32);
            let orig_rt_dir = *(settings.add(0x588) as *const i32);
            let orig_rt_loc = *(settings.add(0x58c) as *const i32);
            let orig_rt_lod = *settings.add(0x590);
            let orig_rt_dyn = *settings.add(0x591);
            let orig_water_ssr = *settings.add(0x5f8);
            let orig_mip_bias = *(settings.add(0x620) as *const f32);
            let orig_ui_flag = *settings.add(0x638);
            let orig_ui_w = *(settings.add(0x63c) as *const u32);
            let orig_ui_h = *(settings.add(0x640) as *const u32);
            let old_w = *(settings.add(0x654) as *const u32);
            let old_h = *(settings.add(0x658) as *const u32);
            let old_fps = *(settings.add(0x660) as *const u32);
            let old_sm = *(settings.add(0x594) as *const i32);
            let new_sm = crate::fsr::csettings_scaling_mode();
            *(settings.add(0x594) as *mut i32) = new_sm;
            *(settings.add(0x654) as *mut u32) = w;
            *(settings.add(0x658) as *mut u32) = h;
            *(settings.add(0x660) as *mut u32) = fps_cap;
            let (new_ui_flag, new_ui_w, new_ui_h) =
                if (w, h) != (3840, 2160) || crate::framegen::want_4k_ui_split() {
                    (1u8, 3840u32, 2160u32)
                } else {
                    (0u8, 0u32, 0u32)
                };
            *settings.add(0x638) = new_ui_flag;
            *(settings.add(0x63c) as *mut u32) = new_ui_w;
            *(settings.add(0x640) as *mut u32) = new_ui_h;
            // Apply ONLY verified-active per-item overrides from `settings.json` v2 / test env
            // (0 writes when no user config / no override is present -> 100% Series X default parity).
            let _gfx_applied = crate::pc_settings::apply_active_graphics_to_csettings(mgr, settings);
            static LOGGED: AtomicU32 = AtomicU32::new(0);
            if LOGGED.fetch_add(1, Ordering::Relaxed) < 4 {
                safety::log_line(&format!(
                    "Native CSettings_ORIG (untouched graphics): 0x4a8(gi)={orig_gi} 0x4c4(spec)={orig_spec} 0x4f8(bvh)={orig_bvh} 0x524(lod)={orig_lod:.3} 0x588(rt_dir)={orig_rt_dir} 0x58c(rt_loc)={orig_rt_loc} 0x590(rt_lod)={orig_rt_lod} 0x591(rt_dyn)={orig_rt_dyn} 0x5f8(water_ssr)={orig_water_ssr} 0x620(mip_bias)={orig_mip_bias:.3} | ui=(flag={orig_ui_flag} {orig_ui_w}x{orig_ui_h}) disp=(w={old_w} h={old_h} fps={old_fps} sm={old_sm})"
                ));
                safety::log_line(&format!(
                    "Native ApplySettings: resolution set to {w}x{h} @ {fps_cap}Hz, scalingMode={new_sm}, ui_canvas=(flag={new_ui_flag} {new_ui_w}x{new_ui_h}) (was {old_w}x{old_h}, old_scalingMode={old_sm}, flag={flag})"
                ));
            }
        }
    }
    let orig: unsafe extern "C" fn(*mut c_void, *mut u8, u32) =
        unsafe { std::mem::transmute(base + 0x01d7_0c40) };
    unsafe { orig(mgr, settings, flag) };
}

// =============================================================================
// Direct Native Device Entry & Replacement Exports (zero Xbox device wrapper, zero d3d12_xs.dll!)
// =============================================================================

static DIRECT_Q_CREATED: AtomicU32 = AtomicU32::new(0);
static COMPUTE_Q_CREATED: AtomicU32 = AtomicU32::new(0);
static COPY_Q_CREATED: AtomicU32 = AtomicU32::new(0);

/// Replaces `call D3D12XboxCreateDevice` (`0x024785b7`) inside `sga::Device::Init`.
/// Initializes `device::gpu()` and writes a REAL PC `ID3D12Device*` directly to `*out`!
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_native_create_device(
    _adapter: *const c_void,
    parameters: *const u32,
    iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    if parameters.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }
    let ver = unsafe { *parameters };
    let Some(g) = device::gpu() else {
        safety::log_line("FATAL: Failed to initialize native D3D12 GPU device");
        return E_OUTOFMEMORY;
    };
    ensure_core_queues_registered();
    if out.is_null() {
        return S_FALSE;
    }
    let raw = g.device.clone().into_raw();
    safety::log_line(&format!(
        "Native gta6_native_create_device (real PC ID3D12Device*, zero Xbox device wrapper): ver={ver:#x} raw={raw:p}"
    ));
    unsafe { *out = raw };
    S_OK
}

/// Returns a REAL native `ID3D12CommandQueue*` directly from a standard Windows
/// `D3D12_COMMAND_QUEUE_DESC`.
#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_dev_create_queue(
    _: *mut c_void,
    desc: *const D3D12_COMMAND_QUEUE_DESC,
    _iid: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    let Some(&d) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if out.is_null() {
        return E_INVALIDARG;
    }
    let kind = d.Type.0 as u32;
    ensure_core_queues_registered();
    let Some(g) = device::gpu() else {
        return E_OUTOFMEMORY;
    };
    let serialize = safety::diag_serialize_compute();
    let (d3d_ty, nth, primary, primary_slot) = match kind {
        2 if !serialize => (
            D3D12_COMMAND_LIST_TYPE_COMPUTE,
            COMPUTE_Q_CREATED.fetch_add(1, Ordering::Relaxed),
            &g.compute_queue,
            g.compute_queue_slot,
        ),
        2 => (
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            0,
            &g.direct_queue,
            g.direct_queue_slot,
        ),
        3 => (
            D3D12_COMMAND_LIST_TYPE_COPY,
            COPY_Q_CREATED.fetch_add(1, Ordering::Relaxed),
            &g.copy_queue,
            g.copy_queue_slot,
        ),
        _ => (
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            DIRECT_Q_CREATED.fetch_add(1, Ordering::Relaxed),
            &g.direct_queue,
            g.direct_queue_slot,
        ),
    };
    let (q, wd_slot) = if nth == 0 {
        (primary.clone(), primary_slot)
    } else {
        let qd = D3D12_COMMAND_QUEUE_DESC {
            Type: d3d_ty,
            Priority: d.Priority,
            Flags: d.Flags,
            NodeMask: d.NodeMask,
        };
        if let Ok(cq) = unsafe { g.device.CreateCommandQueue::<ID3D12CommandQueue>(&qd) } {
            let prefix = match kind {
                2 => "Q_COMPUTE",
                3 => "Q_COPY",
                _ => "Q_DIRECT",
            };
            let label = format!("{prefix}_{nth}");
            if g.debug_enabled || safety::dred_enabled() || crate::diag_hang::enabled() {
                let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
                let _ = unsafe { cq.SetName(PCWSTR(wide.as_ptr())) };
            }
            let s = safety::register_queue(&label, cq.clone());
            (cq, s)
        } else {
            (primary.clone(), primary_slot)
        }
    };
    let raw = q.into_raw();
    register_queue_meta(raw, kind, wd_slot);
    safety::log_line(&format!(
        "Native CreateCommandQueue(type={kind}, priority={}, flags={:#x}) -> raw={raw:p} nth={nth} wd={wd_slot}",
        d.Priority, d.Flags.0
    ));
    unsafe { *out = raw };
    S_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_dev_create_alloc(
    dev: *mut c_void,
    kind: u32,
    _: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    cmdlist::create_allocator(dev, kind, out)
}

/// Whole-function replacement for `0x0161d080` (`CommandAllocatorPool` item constructor).
#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_alloc_pool_item_init(
    item: *mut u8,
    dev: *mut c_void,
    kind: u32,
) -> *mut c_void {
    if item.is_null() {
        return std::ptr::null_mut();
    }
    let mut alloc: *mut c_void = std::ptr::null_mut();
    let hr = cmdlist::create_allocator(dev, kind, &mut alloc);
    if hr < 0 || alloc.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        *(item.add(0x00) as *mut *mut c_void) = alloc;
        *(item.add(0x08) as *mut u32) = 1;
        *(item.add(0x0c) as *mut u32) = 0;
        *(item.add(0x28) as *mut u32) = kind;
        *(item.add(0x2c) as *mut u32) = 0;
    }
    alloc
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_dev_create_list(
    _dev: *mut c_void,
    kind: u32,
    alloc: *mut c_void,
    _: *mut c_void,
    _: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    cmdlist::create_list(kind, alloc, out)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_dev_create_cmd_sig(
    dev: *mut c_void,
    desc: *const c_void,
    _: *mut c_void,
    _: *const Iid,
    out: *mut *mut c_void,
) -> HRESULT {
    cmdlist::create_command_signature(dev, desc.cast(), out)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_dev_desc_inc(_: *mut c_void, kind: u32) -> u32 {
    descriptors::cpu_handle_step(kind)
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_dev_create_rtv(
    _: *mut c_void,
    r: *mut c_void,
    d: *const c_void,
    dst: u64,
) {
    descriptors::create_rtv(r, d.cast(), dst);
}

#[unsafe(no_mangle)]
pub extern "system" fn gta6_native_dev_create_dsv(
    _: *mut c_void,
    r: *mut c_void,
    d: *const c_void,
    dst: u64,
) {
    descriptors::create_dsv(r, d.cast(), dst);
}

#[cfg(test)]
mod tests {
    use super::{
        can_elide_completed_wait, eval_fence_wait_step, resolve_apply_settings_dims, FenceWaitStep,
    };

    #[test]
    fn fence_wait_step_never_returns_early_while_pending_on_live_device() {
        assert_eq!(eval_fence_wait_step(5, 10, false), FenceWaitStep::KeepWaiting);
        assert_eq!(eval_fence_wait_step(9, 10, false), FenceWaitStep::KeepWaiting);
        assert_eq!(eval_fence_wait_step(10, 10, false), FenceWaitStep::Complete);
        assert_eq!(eval_fence_wait_step(11, 10, false), FenceWaitStep::Complete);
        assert_eq!(eval_fence_wait_step(u64::MAX, 10, false), FenceWaitStep::DeviceRemoved);
        assert_eq!(eval_fence_wait_step(u64::MAX, 10, true), FenceWaitStep::DeviceRemoved);
        assert_eq!(eval_fence_wait_step(5, 10, true), FenceWaitStep::SubmissionFrozen);
        assert_eq!(eval_fence_wait_step(10, 10, true), FenceWaitStep::Complete);
    }

    #[test]
    fn completed_wait_elision_honors_device_removed_and_debug_layer() {
        assert!(can_elide_completed_wait(10, 10, false));
        assert!(can_elide_completed_wait(15, 10, false));
        assert!(!can_elide_completed_wait(9, 10, false));
        assert!(!can_elide_completed_wait(u64::MAX, 10, false));
        assert!(!can_elide_completed_wait(100, 10, true));
    }

    #[test]
    fn boot_sync_keeps_csettings_aligned_with_swapchain_rt() {
        // Boot #1 (flag != 0, before SC_DIM exists): honor requested 16:10 resolution.
        assert_eq!(
            resolve_apply_settings_dims((2560, 1600), None, 2448567041, 0),
            ((2560, 1600), false)
        );
        // Boot #2 (0x01eb9b23, flag == 0, frame 0) with matching SwapChain RT: no override.
        assert_eq!(
            resolve_apply_settings_dims((2560, 1600), Some((2560, 1600)), 0, 0),
            ((2560, 1600), false)
        );
        // Boot #2 mismatch (e.g., if SwapChain RT were 2560x1440 while display_size was 2560x1600):
        // clamp CSettings to SwapChain RT to structurally prevent 1506x940 vs 1506x846 split.
        assert_eq!(
            resolve_apply_settings_dims((2560, 1600), Some((2560, 1440)), 0, 0),
            ((2560, 1440), true)
        );
        // Live runtime resolution change (frame > 0): never clamped by boot guard.
        assert_eq!(
            resolve_apply_settings_dims((1920, 1200), Some((2560, 1600)), 0, 120),
            ((1920, 1200), false)
        );
    }
}
