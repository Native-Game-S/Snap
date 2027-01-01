//! Single-source Native Windows D3D12 Device, Adapter, Command Queues & Core Fences.
//!
//! Phase 1.1: `gta6_native.dll` creates and owns the one and only DXGI Factory4,
//! chosen Adapter (WARP or Hardware GPU), ID3D12Device (+ Device2/5/10), core
//! CommandQueues (`DIRECT`, `UPLOAD`, `COMPUTE`, `COPY`), and core `ID3D12Fence`s.
//! Every queue is automatically registered with the 1s GPU Fence Watchdog (DRED=OFF).

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::OnceLock;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY,
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, D3D12_FENCE_FLAG_NONE, ID3D12CommandQueue, ID3D12Device,
    ID3D12Device2, ID3D12Device5, ID3D12Device10, ID3D12Fence,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter3, IDXGIFactory4};
use windows_core::{Interface, PCWSTR};

use crate::adapter::{self, AdapterCaps};
use crate::safety;

#[allow(dead_code)]
pub struct NativeGpu {
    pub factory: IDXGIFactory4,
    pub adapter: IDXGIAdapter3,
    pub device: ID3D12Device,
    pub device5: ID3D12Device5,
    pub device2: Option<ID3D12Device2>,
    pub device10: Option<ID3D12Device10>,
    pub caps: AdapterCaps,
    pub debug_enabled: bool,
    pub vram_limit_bytes: u64,
    pub direct_queue: ID3D12CommandQueue,
    pub direct_queue_slot: u32,
    pub direct_queue_lock: Mutex<()>,
    pub upload_queue: ID3D12CommandQueue,
    pub upload_queue_slot: u32,
    pub upload_queue_lock: Mutex<()>,
    pub tex_copy_queue: ID3D12CommandQueue,
    pub tex_copy_queue_slot: u32,
    pub tex_copy_queue_lock: Mutex<()>,
    pub compute_queue: ID3D12CommandQueue,
    pub compute_queue_slot: u32,
    pub compute_queue_lock: Mutex<()>,
    pub copy_queue: ID3D12CommandQueue,
    pub copy_queue_slot: u32,
    pub copy_queue_lock: Mutex<()>,
    pub main_fence: ID3D12Fence,
    pub upload_fence: ID3D12Fence,
    pub tex_copy_fence: ID3D12Fence,
    pub compute_fence: ID3D12Fence,
    pub next_compute_fv: AtomicU64,
    pub copy_fence: ID3D12Fence,
    pub next_copy_fv: AtomicU64,
}
unsafe impl Send for NativeGpu {}
unsafe impl Sync for NativeGpu {}

/// Phase 3.2: Single-source NativeGpu (BD-002 handoff struct deleted — `pc_vram.rs` eliminated).
impl NativeGpu {
    #[inline]
    pub fn lock_queue(&self, q: &ID3D12CommandQueue) -> parking_lot::MutexGuard<'_, ()> {
        let raw = q.as_raw();
        if raw == self.direct_queue.as_raw() {
            self.direct_queue_lock.lock()
        } else if raw == self.upload_queue.as_raw() {
            self.upload_queue_lock.lock()
        } else if raw == self.tex_copy_queue.as_raw() {
            self.tex_copy_queue_lock.lock()
        } else if raw == self.compute_queue.as_raw() {
            self.compute_queue_lock.lock()
        } else {
            self.copy_queue_lock.lock()
        }
    }

    #[inline]
    pub fn try_lock_queue(&self, q: &ID3D12CommandQueue) -> Option<parking_lot::MutexGuard<'_, ()>> {
        let raw = q.as_raw();
        if raw == self.direct_queue.as_raw() {
            self.direct_queue_lock.try_lock()
        } else if raw == self.upload_queue.as_raw() {
            self.upload_queue_lock.try_lock()
        } else if raw == self.tex_copy_queue.as_raw() {
            self.tex_copy_queue_lock.try_lock()
        } else if raw == self.compute_queue.as_raw() {
            self.compute_queue_lock.try_lock()
        } else {
            self.copy_queue_lock.try_lock()
        }
    }

    #[inline]
    pub fn try_lock_queue_for(
        &self,
        q: &ID3D12CommandQueue,
        timeout: std::time::Duration,
    ) -> Option<parking_lot::MutexGuard<'_, ()>> {
        let raw = q.as_raw();
        if raw == self.direct_queue.as_raw() {
            self.direct_queue_lock.try_lock_for(timeout)
        } else if raw == self.upload_queue.as_raw() {
            self.upload_queue_lock.try_lock_for(timeout)
        } else if raw == self.tex_copy_queue.as_raw() {
            self.tex_copy_queue_lock.try_lock_for(timeout)
        } else if raw == self.compute_queue.as_raw() {
            self.compute_queue_lock.try_lock_for(timeout)
        } else {
            self.copy_queue_lock.try_lock_for(timeout)
        }
    }
}

pub fn check_device_removed(hr: i32, ctx: &str) {
    let Some(g) = gpu() else { return };
    let removed = unsafe { g.device.GetDeviceRemovedReason() };
    let is_fatal_hr = matches!(hr as u32, 0x887A_0005 | 0x887A_0006 | 0x887A_0007);
    if removed.is_err() || is_fatal_hr {
        crate::present::poll_debug_messages(true);
        let code = removed.err().map_or(hr, |e| e.code().0);
        safety::trip_device_removed(code, ctx);
    }
}

pub fn check_device_removed_fast() {
    let Some(Some(g)) = NATIVE_GPU.get() else { return };
    let removed = unsafe { g.device.GetDeviceRemovedReason() };
    if let Err(e) = removed {
        crate::present::poll_debug_messages(true);
        safety::trip_device_removed(e.code().0, "device_removed_poll");
    }
}

/// Signals the dedicated per-queue watchdog fence (`wd_slot`) — which for the primary Direct queue
/// (`Q_DIRECT_0`) IS `g.main_fence` itself (single kernel `Signal`, zero duplicate fence!).
/// Caller MUST already hold `g.lock_queue(nq)`.
pub fn signal_queue_fence_locked(
    g: &NativeGpu,
    nq: &ID3D12CommandQueue,
    kind: u32,
    wd_slot: u32,
) -> (u32, u64) {
    let wv = if wd_slot != u32::MAX {
        safety::on_queue_execute(wd_slot)
    } else {
        0
    };
    if kind == 0 && nq.as_raw() == g.direct_queue.as_raw() && wv != 0 {
        note_queue_submit_fv(0, wv);
    }
    (wd_slot, wv)
}

/// Signals the dedicated per-queue watchdog fence (`wd_slot`) under `g.lock_queue(nq)`.
/// Returns `(wd_slot, wd_fv)` so `cmdlist` and `mem_support` track EACH queue independently.
pub fn signal_queue_fence_on(nq: &ID3D12CommandQueue, kind: u32, wd_slot: u32) -> (u32, u64) {
    let Some(g) = gpu() else { return (u32::MAX, 0) };
    let _ql = g.lock_queue(nq);
    signal_queue_fence_locked(g, nq, kind, wd_slot)
}

pub fn signal_main_fence() -> u64 {
    let Some(g) = gpu() else { return 0 };
    let (_, wv) = signal_queue_fence_on(&g.direct_queue, 0, g.direct_queue_slot);
    wv
}

static NATIVE_GPU: OnceLock<Option<NativeGpu>> = OnceLock::new();

fn queue_desc(ty: D3D12_COMMAND_LIST_TYPE) -> D3D12_COMMAND_QUEUE_DESC {
    D3D12_COMMAND_QUEUE_DESC {
        Type: ty,
        Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
        Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
        NodeMask: 0,
    }
}

fn make_queue(device: &ID3D12Device, ty: D3D12_COMMAND_LIST_TYPE) -> Option<ID3D12CommandQueue> {
    unsafe { device.CreateCommandQueue(&queue_desc(ty)).ok() }
}

/// The Direct queue the swapchain presents on. Always returns a native `ID3D12CommandQueue`.
/// Only goes through Streamline when DLSS-G was explicitly requested at boot; default is pure native.
fn make_present_queue(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    crate::streamline::create_present_queue(&queue_desc(D3D12_COMMAND_LIST_TYPE_DIRECT))
        .or_else(|| make_queue(device, D3D12_COMMAND_LIST_TYPE_DIRECT))
}

fn set_queue_name(q: &ID3D12CommandQueue, name: &str) {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = q.SetName(PCWSTR(wide.as_ptr()));
    }
}

#[inline]
pub fn try_gpu() -> Option<&'static NativeGpu> {
    NATIVE_GPU.get().and_then(|o| o.as_ref())
}

pub fn gpu() -> Option<&'static NativeGpu> {
    init_native_gpu()
}

pub fn init_native_gpu() -> Option<&'static NativeGpu> {
    NATIVE_GPU
        .get_or_init(|| {
            let is_warp = safety::adapter_is_warp();
            let dbg = safety::debug_layer_enabled();
            let gbv = safety::gbv_enabled();
            let debug_enabled = dbg || gbv;
            let created = match adapter::create_adapter_and_device(is_warp, dbg, gbv) {
                Ok(c) => c,
                Err(e) => {
                    safety::log_line(&format!("FATAL: create_adapter_and_device failed: {e}"));
                    return None;
                }
            };
            if debug_enabled {
                safety::log_line(&format!(
                    "D3D12 Debug Layer ENABLED (gbv={gbv}, DRED=OFF)"
                ));
            }
            for line in adapter::format_caps_report(&created.caps).lines() {
                safety::log_line(line);
            }
            let eff_vendor = created.caps.effective_vendor_id();
            crate::blackbox::write_env_snapshot(&created.caps);
            crate::blackbox::record_driver_cache_baseline(eff_vendor, created.caps.is_warp);
            safety::register_device(created.device.clone());
            crate::shaders::set_selected_wave(created.caps.wave());
            crate::diag_shader_capture::init_once();
            if !is_warp && !crate::blackbox::is_prewarm_mode() {
                crate::pipeline::precreate_all_rts0_deterministic(&created.device);
            }

            let vram_limit_bytes = if is_warp {
                8u64 * 1024 * 1024 * 1024
            } else {
                created
                    .caps
                    .local_budget_bytes
                    .min(15u64 * 1024 * 1024 * 1024)
            };

            let device2: Option<ID3D12Device2> = created.device.cast().ok();
            // Strict no-op (0 DLL loads, 0 proxies) when vendor upscaling/FG/latency features are OFF at boot.
            // Uses `effective_vendor_id` so third-party DXGI spoofing cannot route AMD GPUs into NV Streamline.
            crate::streamline::boot(&created.device, eff_vendor, created.caps.is_warp);
            crate::xess::boot(&created.device, eff_vendor, created.caps.is_warp);
            crate::ngx::boot(created.caps.is_warp);
            crate::antilag2::boot(&created.device, eff_vendor, created.caps.is_warp);
            let direct_queue = make_present_queue(&created.device)?;
            let upload_queue = make_queue(&created.device, D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let tex_copy_queue = make_queue(&created.device, D3D12_COMMAND_LIST_TYPE_COPY)?;
            let serialize_compute = safety::diag_serialize_compute();
            let compute_queue = if serialize_compute {
                safety::log_line(
                    "DIAG: GTA6_DIAG_SERIALIZE_COMPUTE=1 -> Compute queue aliased onto Q_DIRECT_0",
                );
                direct_queue.clone()
            } else {
                make_queue(&created.device, D3D12_COMMAND_LIST_TYPE_COMPUTE)?
            };
            let copy_queue = make_queue(&created.device, D3D12_COMMAND_LIST_TYPE_COPY)?;

            if debug_enabled || safety::dred_enabled() || crate::diag_hang::enabled() {
                set_queue_name(&direct_queue, "Q_DIRECT_0");
                set_queue_name(&upload_queue, "Q_UPLOAD");
                set_queue_name(&tex_copy_queue, "Q_TEX_COPY");
                if !serialize_compute {
                    set_queue_name(&compute_queue, "Q_COMPUTE_0");
                }
                set_queue_name(&copy_queue, "Q_COPY_0");
            }

            let main_fence: ID3D12Fence =
                unsafe { created.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
            let upload_fence: ID3D12Fence =
                unsafe { created.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
            let tex_copy_fence: ID3D12Fence =
                unsafe { created.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
            let compute_fence: ID3D12Fence =
                unsafe { created.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
            let copy_fence: ID3D12Fence =
                unsafe { created.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;

            let direct_queue_slot = safety::register_queue_with_fence(
                "Q_DIRECT_0",
                direct_queue.clone(),
                main_fence.clone(),
            );
            let upload_queue_slot = safety::register_queue_with_fence(
                "Q_UPLOAD",
                upload_queue.clone(),
                upload_fence.clone(),
            );
            let tex_copy_queue_slot = safety::register_queue_with_fence(
                "Q_TEX_COPY",
                tex_copy_queue.clone(),
                tex_copy_fence.clone(),
            );
            let compute_queue_slot = if serialize_compute {
                direct_queue_slot
            } else {
                safety::register_queue("Q_COMPUTE_0", compute_queue.clone())
            };
            let copy_queue_slot = safety::register_queue("Q_COPY_0", copy_queue.clone());

            safety::log_line(&format!(
                "NativeGpu initialized (single-source owner): vram_cap={:.2} GiB relaxed_cast={} gpu_upload_heap={} wd_slots=({},{},{},{},{})",
                vram_limit_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                created.caps.relaxed_format_casting_supported,
                created.caps.gpu_upload_heap_supported,
                direct_queue_slot,
                upload_queue_slot,
                tex_copy_queue_slot,
                compute_queue_slot,
                copy_queue_slot,
            ));

            Some(NativeGpu {
                factory: created.factory,
                adapter: created.adapter,
                device: created.device,
                device5: created.device5,
                device2,
                device10: created.device10,
                caps: created.caps,
                debug_enabled,
                vram_limit_bytes,
                direct_queue,
                direct_queue_slot,
                direct_queue_lock: Mutex::new(()),
                upload_queue,
                upload_queue_slot,
                upload_queue_lock: Mutex::new(()),
                tex_copy_queue,
                tex_copy_queue_slot,
                tex_copy_queue_lock: Mutex::new(()),
                compute_queue,
                compute_queue_slot,
                compute_queue_lock: Mutex::new(()),
                copy_queue,
                copy_queue_slot,
                copy_queue_lock: Mutex::new(()),
                main_fence,
                upload_fence,
                tex_copy_fence,
                compute_fence,
                next_compute_fv: AtomicU64::new(1),
                copy_fence,
                next_copy_fv: AtomicU64::new(1),
            })
        })
        .as_ref();
    let res = NATIVE_GPU.get().and_then(|o| o.as_ref());
    if res.is_some() && !crate::blackbox::is_prewarm_mode() {
        crate::pipeline::start_bg_prewarm_if_enabled();
    }
    res
}

static LAST_SUBMIT_DIRECT_FV: AtomicU64 = AtomicU64::new(0);
static LAST_SUBMIT_COMPUTE_FV: AtomicU64 = AtomicU64::new(0);
static LAST_SUBMIT_COPY_FV: AtomicU64 = AtomicU64::new(0);

/// Records the latest submitted fence value on queue `kind` (`0=Direct, 2=Compute, 3=Copy`).
#[inline]
pub fn note_queue_submit_fv(kind: u32, fv: u64) {
    if fv == 0 {
        return;
    }
    match kind {
        2 => {
            LAST_SUBMIT_COMPUTE_FV.fetch_max(fv, std::sync::atomic::Ordering::Release);
        }
        3 => {
            LAST_SUBMIT_COPY_FV.fetch_max(fv, std::sync::atomic::Ordering::Release);
        }
        _ => {
            LAST_SUBMIT_DIRECT_FV.fetch_max(fv, std::sync::atomic::Ordering::Release);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FenceWaitStep {
    Complete,
    DeviceRemoved,
    SubmissionFrozen,
    KeepWaiting,
}

#[inline]
pub(crate) fn eval_fence_wait_step(cur: u64, want: u64, submission_frozen: bool) -> FenceWaitStep {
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

/// Pure native D3D12 fence wait: blocks until `fence.GetCompletedValue() >= target_fv`,
/// a real `DeviceRemoved` (`u64::MAX` / TDR) occurs, or submission is frozen by
/// shutdown/watchdog. Never returns early on a fixed timeout while GPU work is pending.
///
/// Returns `true` ONLY when `fence` genuinely reached `target_fv` on the GPU.
/// Returns `false` ONLY on `DeviceRemoved` or `safety::is_submission_frozen()` — callers
/// MUST NOT reset command allocators, recycle GPU-read buffers, or map readbacks when
/// `false` is returned.
///
/// Fast path: single `GetCompletedValue()` check before touching any Win32 Event handle
/// (zero overhead when the fence has already completed).
#[must_use]
pub fn wait_fence_until_complete(
    fence: &ID3D12Fence,
    target_fv: u64,
    ev: *mut c_void,
    ctx: &str,
) -> bool {
    if target_fv == 0 {
        return true;
    }
    let done = unsafe { fence.GetCompletedValue() };
    match eval_fence_wait_step(done, target_fv, safety::is_submission_frozen()) {
        FenceWaitStep::Complete => return true,
        FenceWaitStep::DeviceRemoved => {
            check_device_removed(0x887A_0005_u32 as i32, ctx);
            return false;
        }
        FenceWaitStep::SubmissionFrozen => return false,
        FenceWaitStep::KeepWaiting => {}
    }
    let wait_ev = if !ev.is_null() {
        ev
    } else {
        thread_local_fence_event()
    };
    const WAIT_SLICE_MS: u32 = 3000;
    let mut attempt: u64 = 0;
    unsafe {
        loop {
            attempt = attempt.saturating_add(1);
            if !wait_ev.is_null() {
                reset_win_event(wait_ev);
            }
            let cur_pre = fence.GetCompletedValue();
            match eval_fence_wait_step(cur_pre, target_fv, safety::is_submission_frozen()) {
                FenceWaitStep::Complete => return true,
                FenceWaitStep::DeviceRemoved => {
                    check_device_removed(0x887A_0005_u32 as i32, ctx);
                    return false;
                }
                FenceWaitStep::SubmissionFrozen => return false,
                FenceWaitStep::KeepWaiting => {}
            }
            let wait_res: u32 = if !wait_ev.is_null() {
                if let Err(err) = fence.SetEventOnCompletion(
                    target_fv,
                    windows::Win32::Foundation::HANDLE(wait_ev),
                ) {
                    let cur_err = fence.GetCompletedValue();
                    match eval_fence_wait_step(cur_err, target_fv, safety::is_submission_frozen()) {
                        FenceWaitStep::Complete => return true,
                        FenceWaitStep::DeviceRemoved => {
                            check_device_removed(err.code().0, ctx);
                            return false;
                        }
                        FenceWaitStep::SubmissionFrozen => return false,
                        FenceWaitStep::KeepWaiting => {
                            if attempt == 1 || attempt % 50 == 0 {
                                safety::log_line(&format!(
                                    "WARN: {ctx} SetEventOnCompletion failed ({err:?}, want={target_fv}, cur={cur_err}); retrying"
                                ));
                            }
                            check_device_removed_fast();
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            continue;
                        }
                    }
                }
                windows_sys::Win32::System::Threading::WaitForSingleObject(wait_ev, WAIT_SLICE_MS)
            } else {
                // Fallback if Win32 CreateEventW fails under extreme handle pressure: poll
                // instead of returning early while GPU work is still in flight.
                std::thread::sleep(std::time::Duration::from_millis(1));
                0x0000_0102
            };
            let cur = fence.GetCompletedValue();
            match eval_fence_wait_step(cur, target_fv, safety::is_submission_frozen()) {
                FenceWaitStep::Complete => return true,
                FenceWaitStep::DeviceRemoved => {
                    check_device_removed(0x887A_0006_u32 as i32, ctx);
                    return false;
                }
                FenceWaitStep::SubmissionFrozen => return false,
                FenceWaitStep::KeepWaiting => {
                    if !wait_ev.is_null()
                        && wait_res != 0
                        && (attempt == 3 || (attempt > 3 && (attempt - 3) % 5 == 0))
                    {
                        let elapsed_s = attempt.saturating_mul((WAIT_SLICE_MS / 1000) as u64);
                        safety::log_line(&format!(
                            "WARN: {ctx} still waiting after {elapsed_s}s (want={target_fv}, cur={cur})"
                        ));
                        check_device_removed_fast();
                    } else if wait_ev.is_null() && attempt % 3000 == 0 {
                        let elapsed_s = attempt / 1000;
                        safety::log_line(&format!(
                            "WARN: {ctx} (eventless fallback) still waiting after {elapsed_s}s (want={target_fv}, cur={cur})"
                        ));
                        check_device_removed_fast();
                    }
                }
            }
        }
    }
}

/// Waits on the native queue fence (`0=Direct, 2=Compute, 3=Copy`) until `val` completes
/// (indefinite native wait; returns `false` only on `DeviceRemoved` or `is_submission_frozen()`).
#[inline]
#[allow(dead_code)]
#[must_use]
pub fn wait_queue_fence(kind: u32, val: u64) -> bool {
    wait_queue_fence_inner(kind, val, true)
}

#[must_use]
pub fn wait_queue_fence_inner(kind: u32, val: u64, record_stutter: bool) -> bool {
    if val == 0 {
        return true;
    }
    let Some(g) = gpu() else { return false };
    let (fence, ctx) = match kind {
        2 => (&g.compute_fence, "wait_queue_fence(compute)"),
        3 => (&g.copy_fence, "wait_queue_fence(copy)"),
        _ => (&g.main_fence, "wait_queue_fence(direct)"),
    };
    let done = unsafe { fence.GetCompletedValue() };
    if done == u64::MAX {
        check_device_removed(0x887A_0005_u32 as i32, ctx);
        return false;
    }
    if done >= val {
        return true;
    }
    let t_wait = (record_stutter && crate::stutter::enabled()).then(std::time::Instant::now);
    let ok = wait_fence_until_complete(fence, val, std::ptr::null_mut(), ctx);
    if let Some(t0) = t_wait {
        crate::stutter::note_cpu_fence_wait_tagged(
            crate::stutter::FENCE_SRC_QUEUE,
            t0.elapsed().as_micros() as u64,
        );
    }
    ok
}

/// Resets a Win32 Event handle before calling `ID3D12Fence::SetEventOnCompletion`, eliminating
/// stale-signaled early wakeups on reused per-thread / per-ring events.
#[inline]
pub unsafe fn reset_win_event(ev: *mut c_void) {
    unsafe extern "system" {
        fn ResetEvent(h: *mut c_void) -> i32;
    }
    if !ev.is_null() {
        unsafe {
            let _ = ResetEvent(ev);
        }
    }
}

struct CachedWinEvent(*mut c_void);
impl Drop for CachedWinEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

/// Returns a per-thread cached auto-reset Win32 Event handle for `ID3D12Fence::SetEventOnCompletion`
/// (eliminates kernel `CreateEventW`/`CloseHandle` overhead on hot fence waits).
#[inline]
pub fn thread_local_fence_event() -> *mut c_void {
    unsafe extern "system" {
        fn CreateEventW(
            attrs: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
    }
    thread_local! {
        static TL_EVENT: CachedWinEvent = CachedWinEvent(unsafe {
            CreateEventW(std::ptr::null(), 0, 0, std::ptr::null())
        });
    }
    TL_EVENT.with(|e| e.0)
}

#[cfg(test)]
mod tests {
    use super::{eval_fence_wait_step, wait_fence_until_complete, FenceWaitStep};
    use crate::safety;
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::{
        D3D12CreateDevice, D3D12_FENCE_FLAG_NONE, ID3D12Device, ID3D12Fence,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4,
    };

    struct FreezeRestore(bool);
    impl Drop for FreezeRestore {
        fn drop(&mut self) {
            let _ = safety::set_submission_frozen_for_test(self.0);
        }
    }

    #[test]
    fn fence_wait_step_state_machine() {
        assert_eq!(eval_fence_wait_step(0, 1, false), FenceWaitStep::KeepWaiting);
        assert_eq!(eval_fence_wait_step(9, 10, false), FenceWaitStep::KeepWaiting);
        assert_eq!(eval_fence_wait_step(10, 10, false), FenceWaitStep::Complete);
        assert_eq!(eval_fence_wait_step(42, 10, false), FenceWaitStep::Complete);
        assert_eq!(eval_fence_wait_step(u64::MAX, 10, false), FenceWaitStep::DeviceRemoved);
        assert_eq!(eval_fence_wait_step(u64::MAX, 10, true), FenceWaitStep::DeviceRemoved);
        assert_eq!(eval_fence_wait_step(9, 10, true), FenceWaitStep::SubmissionFrozen);
        assert_eq!(eval_fence_wait_step(10, 10, true), FenceWaitStep::Complete);
    }

    #[test]
    fn wait_fence_until_complete_waits_for_delayed_signal_and_respects_freeze() {
        let factory: IDXGIFactory4 =
            unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }.expect("DXGI factory");
        let adapter: IDXGIAdapter1 = unsafe { factory.EnumWarpAdapter() }.expect("WARP adapter");
        let mut dev: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev) }
            .expect("WARP D3D12CreateDevice");
        let dev = dev.expect("WARP device");
        let fence: ID3D12Fence =
            unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("CreateFence");

        // Zero target and already-signaled target complete immediately.
        assert!(wait_fence_until_complete(&fence, 0, std::ptr::null_mut(), "test_zero"));
        unsafe { fence.Signal(5) }.expect("Signal(5)");
        assert!(wait_fence_until_complete(&fence, 5, std::ptr::null_mut(), "test_done"));

        // Pending target waits until background thread signals target (never returns early).
        let fence_bg = fence.clone();
        let t0 = std::time::Instant::now();
        let jh = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(40));
            unsafe { fence_bg.Signal(10) }.expect("Signal(10)");
        });
        assert!(wait_fence_until_complete(&fence, 10, std::ptr::null_mut(), "test_delayed"));
        let elapsed = t0.elapsed();
        jh.join().expect("signal thread");
        assert!(
            elapsed >= std::time::Duration::from_millis(25),
            "returned too early before signal: {elapsed:?}"
        );
        assert_eq!(unsafe { fence.GetCompletedValue() }, 10);

        // Frozen submission returns false cleanly without hanging or claiming completion.
        let _fg = FreezeRestore(safety::set_submission_frozen_for_test(true));
        assert!(!wait_fence_until_complete(&fence, 999, std::ptr::null_mut(), "test_frozen"));
    }
}
