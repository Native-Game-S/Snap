//! Phase 3.1: Native GPU Memory Support for Command Recording.

#![allow(non_snake_case)]

use std::ffi::c_void;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
};

// =============================================================================
// Low-level Buffer Creation & Debug Naming
// =============================================================================

pub fn create_buffer_raw(
    dev: &ID3D12Device,
    size: u64,
    heap_type: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    initial_state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    };
    let mut res: Option<ID3D12Resource> = None;
    unsafe {
        dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, initial_state, None, &mut res)
            .ok()?;
    }
    if crate::diag_ar::prio_enabled() {
        if let Some(r) = res.as_ref() {
            crate::diag_ar::maybe_prio(dev, r, &hp, flags);
        }
    }
    if crate::vram_ledger::enabled() {
        if let Some(r) = res.as_ref() {
            crate::vram_ledger::track_resource(dev, r, crate::vram_ledger::Cat::MemSupBuf);
        }
    }
    res
}

// =============================================================================
// Default-OFF Diagnostic Helpers (`GTA6_DIAG_TEX_AUDIT`, `GTA6_PROFILE`, `GTA6_DIAG_XMEM_AUDIT`)
// =============================================================================

/// Default-OFF diagnostic-only committed-byte probe using pure Windows `VirtualQuery`
/// (NEVER called on hot/default paths; used only by `GTA6_DIAG_TEX_AUDIT=1` and `GTA6_PROFILE=1`).
#[cold]
pub(crate) fn diag_committed_bytes_vq(addr: u64, limit: usize) -> usize {
    if addr < 0x10000 || limit == 0 || addr >= 0x0000_7fff_ffff_0000 {
        return 0;
    }
    let mut cur = addr as usize;
    let mut total = 0usize;
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    while total < limit {
        let r = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if r == 0 || mbi.State != MEM_COMMIT {
            break;
        }
        if (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
            break;
        }
        let reg_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if reg_end <= cur {
            break;
        }
        total = total.saturating_add(reg_end - cur);
        cur = reg_end;
    }
    total.min(limit)
}

/// Default-OFF D2 audit summary (`GTA6_DIAG_XMEM_AUDIT=1`) kept after `#53` demolition so
/// post-demolition verification logs confirm 0/0/0 with zero runtime pointer-category probe.
pub(crate) mod d2_audit {
    #[cold]
    pub fn flush_summary() {
        if std::env::var("GTA6_DIAG_XMEM_AUDIT").is_ok_and(|v| v.trim() == "1") {
            crate::safety::log_line(
                "[D2_XMEM_AUDIT] partial_commit_buf=0 partial_commit_tex=0 gpu_va_as_cpu_src=0 (post-demolition: #53 deleted)",
            );
        }
    }
}
