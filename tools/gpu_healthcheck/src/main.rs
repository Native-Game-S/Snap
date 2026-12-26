//! Minimal D3D12 hardware GPU healthcheck (Step ② safety gate before EVERY real-GPU run):
//! 1. Enumerate first hardware (non-WARP) DXGI adapter.
//! 2. Create ID3D12Device, DIRECT CommandQueue, CommandAllocator, GraphicsCommandList, Fence.
//! 3. Close empty command list, submit via ExecuteCommandLists, Signal(fence, 1), wait <= 100ms.
//! 4. Verify WAIT_OBJECT_0, completed_value >= 1, GetDeviceRemovedReason == S_OK, elapsed <= 100ms.
//! Exits 0 on PASS, non-zero on FAIL (and also uses a hard 500ms self-kill watchdog thread so
//! even a wedged driver inside D3D12CreateDevice cannot hang the healthcheck itself).

use std::ffi::c_void;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    D3D12CreateDevice, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory4,
};
use windows_core::Interface;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, TerminateProcess, WaitForSingleObject,
};

unsafe extern "system" {
    fn CreateEventW(
        attrs: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
}

const DEFAULT_TIMEOUT_MS: u64 = 100;
const HARD_SELF_KILL_MS: u64 = 1500;

/// Microsoft D3D12 Agility SDK 1.621.0 exports (`tools/gpu_healthcheck.exe` / `target/release/` -> `..\d3d12\D3D12Core.dll`).
#[cfg(not(test))]
mod agility_sdk_exports {
    #[repr(transparent)]
    pub struct AgilitySdkPath(*const u8);
    unsafe impl Sync for AgilitySdkPath {}

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKVersion: u32 = 621;

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKPath: AgilitySdkPath = AgilitySdkPath(c"..\\d3d12\\".as_ptr().cast());

    #[unsafe(link_section = ".drectve")]
    #[used]
    static D3D12_AGILITY_EXPORTS: [u8; 56] =
        *b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";
}

fn run_check(timeout_ms: u64) -> Result<(String, f64, f64), String> {
    let t_total = Instant::now();
    let factory: IDXGIFactory4 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1 failed: {e:?}"))?;

    let mut chosen: Option<(IDXGIAdapter1, String)> = None;
    for idx in 0u32..16 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(idx) }) else {
            break;
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            continue;
        }
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..end]);
        chosen = Some((adapter, name));
        break;
    }

    let (adapter, name) =
        chosen.ok_or_else(|| "No hardware (non-WARP) DXGI adapter found".to_string())?;

    let mut dev_opt: Option<ID3D12Device> = None;
    unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt) }
        .map_err(|e| format!("D3D12CreateDevice('{name}') failed: {e:?}"))?;
    let device = dev_opt.ok_or_else(|| "D3D12CreateDevice returned null".to_string())?;

    if let Err(e) = unsafe { device.GetDeviceRemovedReason() } {
        return Err(format!(
            "Device already removed right after creation: {e:?}"
        ));
    }

    let qdesc = D3D12_COMMAND_QUEUE_DESC {
        Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
        ..Default::default()
    };
    let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&qdesc) }
        .map_err(|e| format!("CreateCommandQueue failed: {e:?}"))?;
    let alloc: ID3D12CommandAllocator =
        unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }
            .map_err(|e| format!("CreateCommandAllocator failed: {e:?}"))?;
    let list: ID3D12GraphicsCommandList =
        unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .map_err(|e| format!("CreateCommandList failed: {e:?}"))?;
    unsafe { list.Close() }.map_err(|e| format!("CommandList::Close failed: {e:?}"))?;
    let cl: ID3D12CommandList = list
        .cast()
        .map_err(|e| format!("CommandList cast failed: {e:?}"))?;

    let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
        .map_err(|e| format!("CreateFence failed: {e:?}"))?;
    let ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if ev.is_null() {
        return Err("CreateEventW failed".to_string());
    }

    let t_submit = Instant::now();
    unsafe {
        queue.ExecuteCommandLists(&[Some(cl)]);
    }
    if let Err(e) = unsafe { queue.Signal(&fence, 1) } {
        unsafe { CloseHandle(ev) };
        return Err(format!("CommandQueue::Signal failed: {e:?}"));
    }
    if let Err(e) = unsafe { fence.SetEventOnCompletion(1, HANDLE(ev)) } {
        unsafe { CloseHandle(ev) };
        return Err(format!("Fence::SetEventOnCompletion failed: {e:?}"));
    }

    let wait_res = unsafe { WaitForSingleObject(ev, timeout_ms as u32) };
    let submit_ms = t_submit.elapsed().as_secs_f64() * 1000.0;
    unsafe { CloseHandle(ev) };

    let completed = unsafe { fence.GetCompletedValue() };
    let rem_res = unsafe { device.GetDeviceRemovedReason() };
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    if wait_res != WAIT_OBJECT_0 {
        return Err(format!(
            "Fence wait failed/timed out (wait_res={wait_res:#x}, submit_ms={submit_ms:.2}ms, limit={timeout_ms}ms, completed={completed}, dev_removed={rem_res:?})"
        ));
    }
    if completed < 1 || completed == u64::MAX {
        return Err(format!(
            "Invalid completed fence value={completed} (dev_removed={rem_res:?})"
        ));
    }
    if let Err(e) = rem_res {
        return Err(format!("GetDeviceRemovedReason failed after submit: {e:?}"));
    }
    if submit_ms > timeout_ms as f64 {
        return Err(format!(
            "Empty CL submit+fence exceeded budget: {submit_ms:.2}ms > {timeout_ms}ms"
        ));
    }
    Ok((name, submit_ms, total_ms))
}

fn main() -> ExitCode {
    let timeout_ms = std::env::args()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_MS);

    // Independent hard self-kill timer so even a kernel-wedged D3D12CreateDevice cannot hang forever.
    let kill_ms = HARD_SELF_KILL_MS.max(timeout_ms.saturating_add(1000));
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(kill_ms));
        eprintln!(
            "GPU_HEALTHCHECK FAIL: hard self-kill timeout after {kill_ms}ms (driver wedged in D3D12/DXGI call)"
        );
        unsafe { TerminateProcess(GetCurrentProcess(), 2) };
    });

    match run_check(timeout_ms) {
        Ok((name, submit_ms, total_ms)) => {
            println!(
                "GPU_HEALTHCHECK PASS: adapter='{name}' submit_wait={submit_ms:.2}ms (limit={timeout_ms}ms) total={total_ms:.2}ms"
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("GPU_HEALTHCHECK FAIL: {err}");
            ExitCode::from(1)
        }
    }
}
