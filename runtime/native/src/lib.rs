//! `gta6_native.dll`: Pure Windows Native D3D12 Graphics Backend for GTA VI.
//!
//! Zero Xbox COM graphics wrappers, zero runtime VA translation tables,
//! zero UMA write-watch emulation, zero inline PM4, zero dependency on `gta6_win.dll`.

pub mod adapter;
pub mod d3d12_video;
mod big0;
mod blackbox;
mod buffer;
mod cmdlist;
mod desc_pool;
mod descriptors;
mod device;
mod diag_ar;
mod diag_desc_audit;
mod diag_gpu_audit;
mod diag_hang;
mod dxr;
mod dxr_geom_sidecar;
mod fsr;
mod g6pr;
mod image;
mod internal_shaders;
mod mem_pressure;
mod mem_stats;
mod mem_support;
pub mod mesh_pso_stream;
mod pipeline;
mod present;
mod profile;
mod pso_stream_key;
mod queue;
mod retire;
mod rg_pool;
mod rpf9_verify;
mod safety;
mod shaders;
mod smh_hair;
mod specular_aa;
mod stutter;
mod sync_ring;
mod tex_cooked;
// (tex_layout.rs deleted in R2-09 PC Native v2 cutover — 0 Xbox addrlib layout math in runtime)
mod user_mark;
mod vmem;
mod vram_ledger;

use std::ffi::c_void;

// =============================================================================
// Phase 0: Early Safety, Watchdog & Minimal Platform Helpers
// =============================================================================

/// Called from `.gta6pc` early entry trampoline before CRT startup.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_early_init(big0_meta: *mut u64) {
    prewarm::maybe_run_and_exit();
    big0::set_exe_big0_meta_ptr(big0_meta);
    if diag_desc_audit::enabled() {
        big0::set_exe_audit_cb(diag_desc_audit::on_r2_05_view_write as *const () as u64);
    }
    safety::early_init();
    if safety::adapter_is_warp() {
        safety::log_line(
            "WARP 诊断模式：已在入口 0x02215a20 停用 RAGE 内置 30 秒心跳线程；原生看门狗（present/loading/GTA6_MAX_SECONDS）照常保护",
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_check_device_removed_fast() {
    device::check_device_removed_fast();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_poll_debug_messages(force: u32) {
    present::poll_debug_messages(force != 0);
}

/// Cross-DLL Black Box exit forensics entry called by `gta6_platform.dll` on unhandled SEH,
/// Rust panic, Host RAM breaker, or Rust alloc OOM trips (always-on unless `GTA6_BLACKBOX=0`).
/// Returns `1` if BlackBox handled capture, or `0` when disabled (`GTA6_BLACKBOX=0`) so callers
/// fall back to `minidump::capture` for basic SEH dumps.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_blackbox_capture(kind: u32, exit_code: u32, exc_ptrs: *mut c_void) -> u32 {
    // Delegates to `safety::handle_platform_blackbox_capture` (keeping export line numbers stable):
    // kind 3 (`platform_ram_breaker`) and kind 4 (`rust_alloc_oom_gta6_platform`) freeze submissions
    // and release the 128 MiB OOM ballast before capture so `MiniDumpWriteDump` never races OOM.
    let ok = safety::handle_platform_blackbox_capture(
        kind,
        exit_code,
        exc_ptrs,
    );
    // Keep exact line count of original `match` block (0 line shift for downstream exports).
    let _ = (kind, exit_code);
    let _ = exc_ptrs;
    let _ = ok;
    ok
}

/// Replaces RAGE's Xbox 30-second heartbeat thread creation entry `0x02215a20` (`sysIpcCreateThread`
/// spawning `0x02215a60`):
/// - On PC (both WARP and hardware GPUs), does not spawn Xbox's fixed-30s thread (leaving `[0x06843320]`
///   at its `-1` `sysIpcThreadIdInvalid` sentinel expected by shutdown `0x022161d3`), because PC shader
///   compilation can exceed 30 s and our native PC watchdog (`safety.rs`: 3 s GPU/Present, 15 s stall,
///   180 s active PSO compile) already enforces strictly faster/smarter hang detection.
/// - Default-OFF diagnostic opt-in `GTA6_RAGE_HANG_THREAD=1` (non-WARP) spawns `0x02215a60` identically.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rage_hang_thread_create() {
    if safety::adapter_is_warp() || std::env::var("GTA6_RAGE_HANG_THREAD").as_deref() != Ok("1") {
        safety::log_line(
            "PC: 跳过创建 Xbox 30s 心跳线程 (0x02215a20 -> 0x02215a60, handle=-1; 由原生 PC 看门狗接管: gpu=3s/present=3s/loading=15s/pso=180s)",
        );
        return;
    }
    let base = unsafe {
        windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()) as usize
    };
    if base == 0 {
        return;
    }
    let create_thread: unsafe extern "C" fn(usize, usize, u32, u32, i32, u32, u32) -> isize =
        unsafe { std::mem::transmute(base + 0x01ad_0ef0) };
    let handle = unsafe { create_thread(base + 0x0221_5a60, 0, 0xa000, 0xf, -1, 0, 0) };
    unsafe {
        *((base + 0x0684_3320) as *mut isize) = handle;
    }
}

// =============================================================================
// Phase 1.2: Native BIG0 5-Region Split (EXE whole-function replacements)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_init(
    sub0a_sz: u64,
    sub0b_sz: u64,
    r0_sz: u64,
    r1_sz: u64,
    r2_sz: u64,
) -> u8 {
    big0::big0_init(sub0a_sz, sub0b_sz, r0_sz, r1_sz, r2_sz)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_ring_init(orig_base: u64, block_count: u32, block_size: u32) {
    big0::big0_ring_init(orig_base, block_count, block_size);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_shutdown() {
    big0::big0_shutdown();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_release_views() {
    big0::big0_release_views();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_reset() {
    big0::big0_reset();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_align_stride(ptr: u64, stride: u64) -> u64 {
    big0::big0_align_stride(ptr, stride)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_p380_init(orig_base: u64, orig_sz: u64) {
    big0::p380_init(orig_base, orig_sz);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_p380_alloc(out_handle: *mut u64, size: u64) {
    big0::p380_alloc(out_handle, size);
}

// =============================================================================
// Phase 1.3: Native sga::Buffer, sga::QueryHeap & Fence-Gated RetireRing
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_retire_com(obj: *mut c_void) {
    retire::retire_com(obj);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_buf_init(buf: *mut u8, init_desc: *const u8) -> u8 {
    buffer::buf_init(buf, init_desc)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_buf_destroy(buf: *mut u8) {
    buffer::buf_destroy(buf);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_res_map(map_ctx: *mut u8) -> u8 {
    buffer::res_map(map_ctx)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_res_unmap(map_ctx: *mut u8) {
    buffer::res_unmap(map_ctx);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_free_mem(pool_kind: u32, ptr: u64) {
    buffer::free_mem(pool_kind, ptr);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_query_heap_init(qh: *mut u8) -> u8 {
    buffer::query_heap_init(qh)
}

// =============================================================================
// Phase 1.4a/b: Native sga::Image Lifecycle & Cooked Texture Notifications
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_rg_realize_pool(
    pool_idx: u32,
    entries: *mut rg_pool::RgPoolEntry,
    num_entries: usize,
) -> u64 {
    rg_pool::rg_realize_pool(pool_idx, entries, num_entries)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_img_init(img: *mut u8, init_desc: *const u8) -> u8 {
    image::img_init(img, init_desc)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_img_ensure(img: *mut u8) {
    image::img_ensure(img);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_img_destroy(img: *mut u8) {
    image::img_destroy(img);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_img_release_parts(parts: *const u8) {
    image::img_release_parts(parts);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_img_get_addr(img: *mut u8) -> u64 {
    image::img_get_addr(img)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_img_alloc_cpu_readback_view(
    fallback_addr: u64,
    d3d_res: *mut c_void,
) -> u64 {
    image::alloc_cpu_readback_view(fallback_addr, d3d_res)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_water_query_target_create_square(
    target_out: *mut *mut u8,
    fmt: u8,
    size: u32,
    a3: u64,
    a4: u32,
) {
    unsafe { image::water_query_target_create_square(target_out, fmt, size, a3, a4) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_readback_item_alloc_dest(item: *mut u8) {
    unsafe { image::readback_item_alloc_dest(item) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_readback_item_free_dest(item: *mut u8) {
    unsafe { image::readback_item_free_dest(item) };
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_query_sparse_tiling(img_desc: *const u8, out_info: *mut u8) -> u8 {
    image::query_sparse_tiling(img_desc, out_info)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_mapper_init(
    this: *mut u8,
    img_desc: *const u8,
    usage: u32,
    mip: u32,
    slice: u32,
) -> u8 {
    image::tex_mapper_init(this, img_desc, usage, mip, slice)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_mapper_get_offset(
    this: *const u8,
    x: u32,
    y: u32,
    z: u32,
    sample: u32,
) -> u64 {
    image::tex_mapper_get_offset(this, x, y, z, sample)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_mapper_copy_into(
    this: *const u8,
    dst_base: *mut u8,
    src_linear: *const u8,
) -> u8 {
    image::tex_mapper_copy_into(this, dst_base, src_linear)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_mapper_copy_from(
    this: *const u8,
    dst_linear: *mut u8,
    src_base: *const u8,
) -> u8 {
    image::tex_mapper_copy_from(this, dst_linear, src_base)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_fill_tex_copy_loc(
    out: *mut u8,
    view_sub: *const u16,
    mip_delta: u32,
    slice_delta: u32,
    plane_delta: u32,
    img: *const u8,
) {
    unsafe { image::fill_tex_copy_loc(out, view_sub, mip_delta, slice_delta, plane_delta, img) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_stream_alloc_info(
    img_desc: *const u8,
    usage: u32,
    out_size: *mut u32,
    out_align: *mut u32,
) -> u8 {
    image::tex_stream_alloc_info(img_desc, usage, out_size, out_align)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_upload_tex2d_plane(
    res_raw: *mut c_void,
    src_ptr: *const u8,
    src_stride: u32,
    width: u32,
    height: u32,
) -> u32 {
    image::upload_tex2d_plane(res_raw, src_ptr, src_stride, width, height)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_note_dstorage_io() {
    safety::note_dstorage_io();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_note_platform_io(kind: u32, bytes: u64, us: u64) {
    stutter::note_platform_io(kind, bytes, us);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_anchor_elapsed_ms() -> i64 {
    present::anchor_elapsed_ms()
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_notify_teleport_settled() {
    present::notify_teleport_settled();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_teleport_settled_elapsed_ms() -> i64 {
    present::teleport_settled_elapsed_ms()
}

// =============================================================================
// Phase 1.5: Native Virtual Streaming Memory (EXE replacements)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_vmem_init_phys_pool(pool_size: u64, phys_size: u64) -> u8 {
    vmem::vmem_init_phys_pool(pool_size, phys_size)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_vmem_commit_pages(queue: *mut u8) {
    vmem::vmem_commit_pages(queue);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_vmem_flush_unmap_queue() {
    vmem::vmem_flush_unmap_queue();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_vmem_is_range_pending_unmap(addr: u64, len: u64) -> u8 {
    vmem::vmem_is_range_pending_unmap(addr, len)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_vmem_read_lock() {
    vmem::read_lock_raw();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_vmem_read_unlock() {
    vmem::read_unlock_raw();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_on_va_unmap(addr: u64, bytes: u64) {
    vmem::on_va_unmap_notify(addr, bytes);
}

// =============================================================================
// Phase 2.1 / R2-10: Pure Native PC `G6PR` RootSignature & PSO Exports
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_init_prog_rs_gfx(prog: *mut u8) -> u32 {
    pipeline::init_prog_rs_gfx(prog)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_init_prog_rs_comp(prog: *mut u8) -> i32 {
    pipeline::init_prog_rs_comp(prog)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_pc_create_gfx_pso(
    stream: *const u8,
    size: usize,
    key_u64: u64,
    out_pso: *mut *mut c_void,
    rts0_idx_tagged: u32,
) -> i32 {
    pipeline::pc_create_gfx_pso(stream, size, key_u64, out_pso, rts0_idx_tagged)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_pc_create_comp_pso(
    desc: *const windows::Win32::Graphics::Direct3D12::D3D12_COMPUTE_PIPELINE_STATE_DESC,
    key_u64: u64,
    out_pso: *mut *mut c_void,
    rts0_idx_tagged: u32,
) -> i32 {
    pipeline::pc_create_comp_pso(desc, key_u64, out_pso, rts0_idx_tagged)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_depth_bounds_supported() -> u32 {
    pipeline::depth_bounds_supported()
}

// =============================================================================
// Phase 2.2: Native Descriptors, Views, Copies & Inline CBV (EXE replacements)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_create_srv_rage(
    res: *mut c_void,
    desc: *const windows::Win32::Graphics::Direct3D12::D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest: u64,
) {
    descriptors::create_srv_rage(res, desc, dest);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_create_uav_rage(
    res: *mut c_void,
    desc: *const windows::Win32::Graphics::Direct3D12::D3D12_UNORDERED_ACCESS_VIEW_DESC,
    dest: u64,
) {
    descriptors::create_uav_rage(res, desc, dest);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_create_sampler_rage(
    desc: *const windows::Win32::Graphics::Direct3D12::D3D12_SAMPLER_DESC,
    dest: u64,
) {
    descriptors::create_sampler(desc, dest);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_img_write_srv(
    img: *mut u8,
    srv_desc: *const windows::Win32::Graphics::Direct3D12::D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest: u64,
    is_mip_rewrite: u32,
) {
    image::img_write_srv(img, srv_desc, dest, is_mip_rewrite);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t1_create_depth_and_stencil(
    rg_id: u32,
    name: u64,
    existing_rt: *mut u8,
    desc: *const u8,
    clear_val: *const c_void,
    usage: u32,
) -> *mut u8 {
    unsafe { image::t1_create_depth_and_stencil(rg_id, name, existing_rt, desc, clear_val, usage) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t1_create_stencil_srv(
    t1_rt: *mut u8,
    desc: *const u8,
    existing: *mut u8,
) -> *mut u8 {
    unsafe { image::t1_create_stencil_srv(t1_rt, desc, existing) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t1_create_stencil_uav(
    t1_rt: *mut u8,
    desc: *const u8,
    existing: *mut u8,
) -> *mut u8 {
    unsafe { image::t1_create_stencil_uav(t1_rt, desc, existing) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t1_destroy_rt(t1_rt: *mut u8) {
    unsafe { image::t1_destroy_rt(t1_rt) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_copy_null_srv_rage(dst_handle: u64, null_idx: u32) {
    descriptors::copy_null_srv_rage(dst_handle, null_idx);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_create_buf_srv_res(
    res_raw: *mut c_void,
    target_gpu_va: u64,
    srv_desc: *const windows::Win32::Graphics::Direct3D12::D3D12_SHADER_RESOURCE_VIEW_DESC,
    dest: u64,
) {
    descriptors::create_buf_srv_res(res_raw, target_gpu_va, srv_desc, dest);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_subrange_alloc(
    subrange: *mut u8,
    out_handle: *mut u64,
    count: u64,
    align_bytes: u64,
) {
    descriptors::desc_subrange_alloc(subrange, out_handle, count, align_bytes);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool0_init(count: u64) {
    descriptors::pool0_init(count);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool0_alloc(out: *mut u64) {
    descriptors::pool0_alloc(out);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool0_free(handle: u64) {
    descriptors::pool0_free(handle);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool1_init() {
    descriptors::pool1_init();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool2_init() {
    descriptors::pool2_init();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool2_alloc(out: *mut u64) {
    descriptors::pool2_alloc(out);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool2_free(handle: u64) {
    descriptors::pool2_free(handle);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool3_init() {
    descriptors::pool3_init();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool3_alloc(out: *mut u64) {
    descriptors::pool3_alloc(out);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_desc_pool3_free(handle: u64) {
    descriptors::pool3_free(handle);
}

// =============================================================================
// Phase 3.1: Native Command Lists, Barriers & Cross-Queue Sync (EXE replacements)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_reset_rage(cl_ptr: *mut c_void, alloc_ptr: *mut c_void) {
    cmdlist::cl_reset_rage(cl_ptr, alloc_ptr);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_flush_barriers_gfx(cl_wrap: *mut u8) {
    cmdlist::cl_flush_barriers_rage(cl_wrap, false);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_flush_barriers_comp(cl_wrap: *mut u8) {
    cmdlist::cl_flush_barriers_rage(cl_wrap, true);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_sync_point_create(
    a0: *const u32,
    a1: u32,
    a2: u32,
) -> *mut u8 {
    cmdlist::sync_point_create_rage(a0, a1, a2)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_sync_point_release(sync_obj: *mut u8) {
    cmdlist::sync_point_release_rage(sync_obj);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_sync_point_destroy(sync_obj: *mut u8) {
    cmdlist::sync_point_destroy_rage(sync_obj);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_signal_sync_gfx(cl_wrap: *mut u8, sync_obj: *const u8) {
    cmdlist::cl_signal_sync_rage(cl_wrap, sync_obj, false);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_signal_sync_comp(cl_wrap: *mut u8, sync_obj: *const u8) {
    cmdlist::cl_signal_sync_rage(cl_wrap, sync_obj, true);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_wait_sync_gfx(cl_wrap: *mut u8, fence_raw: usize, val: u64) {
    cmdlist::cl_wait_sync_rage(cl_wrap, fence_raw, val, false);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_wait_sync_comp(cl_wrap: *mut u8, fence_raw: usize, val: u64) {
    cmdlist::cl_wait_sync_rage(cl_wrap, fence_raw, val, true);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_copy_mem_rage(gfx_ctx: *mut u8, copy_desc: *const u8) {
    cmdlist::cl_copy_mem_rage(gfx_ctx, copy_desc);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t1_pass1a_enter_barrier(
    gfx_ctx: *mut u8,
    flag: u8,
    img: *mut u8,
    subres: *const c_void,
    layout: u16,
) {
    unsafe { cmdlist::t1_pass1a_enter_barrier(gfx_ctx, flag, img, subres, layout) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t1_pass1a_exit_barrier(
    gfx_ctx: *mut u8,
    flag: u8,
    img: *mut u8,
    subres: *const c_void,
    layout: u16,
) {
    unsafe { cmdlist::t1_pass1a_exit_barrier(gfx_ctx, flag, img, subres, layout) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t1_write_material_depth_ps(
    gfx_ctx: *mut u8,
    flag: u8,
    img: *mut u8,
    subres: *const c_void,
    layout: u16,
) {
    unsafe { cmdlist::t1_write_material_depth_ps(gfx_ctx, flag, img, subres, layout) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_t2_depth_upscale_ps(
    src_img: *mut u8,
    dst_rt: *mut u8,
    gfx_ctx: *mut u8,
) {
    unsafe { cmdlist::t2_depth_upscale_ps(src_img, dst_rt, gfx_ctx) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_taa2_init_scale(taa2_obj: *mut u8) {
    unsafe { cmdlist::taa2_init_scale(taa2_obj) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_clear_rt_and_readback(
    gfx_ctx: *mut u8,
    count: u32,
    rts: *const *mut u8,
    a3: u64,
    a4: u8,
    a5: u8,
    a6: u8,
) {
    unsafe { cmdlist::clear_rt_and_readback(gfx_ctx, count, rts, a3, a4, a5, a6) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_water_set_a_dispatch_and_readback(
    a0: *mut u8,
    comp_ctx: *mut u8,
    uav_block: *const *mut u8,
    a3: *const u8,
    s0_bits: u32,
    s1_bits: u32,
    s2_bits: u32,
) {
    unsafe {
        cmdlist::water_set_a_dispatch_and_readback(
            a0, comp_ctx, uav_block, a3, s0_bits, s1_bits, s2_bits,
        )
    };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_water_set_b_clear_note(block: *const *mut u8) {
    unsafe { cmdlist::water_set_b_clear_note(block) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_water_set_b_post_write_marker(
    gfx_ctx: *mut u8,
    marker_id: u32,
) {
    unsafe { cmdlist::water_set_b_post_write_marker(gfx_ctx, marker_id) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_ocean_region_dispatch_and_readback(
    a0: *mut u8,
    comp_ctx: *mut u8,
    uav: *mut u8,
) {
    unsafe { cmdlist::ocean_region_dispatch_and_readback(a0, comp_ctx, uav) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_water_query_step(comp_ctx: *mut u8) {
    unsafe { cmdlist::water_query_step(comp_ctx) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_water_query_post_dispatch(
    item_158: *mut u8,
    a1: *const u8,
    a2: *const u8,
) {
    unsafe { cmdlist::water_query_post_dispatch(item_158, a1, a2) };
}

// =============================================================================
// Phase 3.2: Native Queues, Fences, Present & Frame Pacing (EXE replacements)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_fence_create_rage() -> *mut c_void {
    queue::fence_create_rage()
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_fence_wait_rage(
    fence_raw: *mut c_void,
    val_encoded: u64,
    spin_flag: u32,
) {
    queue::fence_wait_rage(fence_raw, val_encoded, spin_flag);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_queue_exec_rage(
    queue_raw: *mut c_void,
    count: u32,
    lists: *const *mut c_void,
    token: u64,
    flags: u32,
) {
    queue::queue_exec_rage(queue_raw, count, lists, token, flags);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_queue_sync_node(queue_raw: *mut c_void, node: *const u8) {
    queue::queue_sync_node_rage(queue_raw, node);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_present(
    pp_scene: *const *mut c_void,
    pp_ui: *const *mut c_void,
) -> i32 {
    queue::present_rage(pp_scene, pp_ui)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_queue_signal_rage(
    queue_raw: *mut c_void,
    fence_raw: *mut c_void,
    value: u64,
) -> i32 {
    queue::queue_signal_rage(queue_raw, fence_raw, value)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_queue_ts_freq_rage(
    queue_raw: *mut c_void,
    out_freq: *mut u64,
) -> i32 {
    queue::queue_ts_freq_rage(queue_raw, out_freq)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_query_refresh_rage() {
    queue::query_refresh_rage();
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_apply_settings(mgr: *mut c_void, settings: *mut u8, flag: u32) {
    queue::apply_settings_rage(mgr, settings, flag);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_enum_display_modes(adapter: *mut u8) {
    unsafe { present::enum_display_modes_rage(adapter) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_rpf9_verify_toc_or_rsa(
    toc_view: *const u8,
    caller_packfile: *const u8,
) -> u8 {
    unsafe { rpf9_verify::verify_toc_or_rsa(toc_view, caller_packfile) }
}

// =============================================================================
// Native StrandMeshHair Fixed-30 Hz Solver + C1 Display Smoother (Round 17)
// =============================================================================

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_smh_exp_damping(smh_inst: *mut u8, dt: f32) {
    unsafe { smh_hair::exp_damping(smh_inst, dt) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_smh_begin_frame(inst_count: u32) -> u32 {
    smh_hair::begin_frame(inst_count)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_smh_prep_instance(smh_inst: *mut u8, task: *mut u8) {
    unsafe { smh_hair::prep_instance(smh_inst, task) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_smh_dispatch_sim(rage_cl: *mut u8) {
    unsafe { smh_hair::dispatch_sim(rage_cl) }
}

// =============================================================================
// In-Play Issue Mark & Instant Replay Platform Diagnostics (Round 20, default OFF)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_mark_is_enabled() -> u32 {
    u32::from(user_mark::enabled())
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_mark_hotkey_vk() -> u32 {
    user_mark::hotkey_vk()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_mark_publish_world(snap: *const user_mark::UserMarkWorldC) {
    if !snap.is_null() {
        user_mark::publish_world_snapshot(unsafe { *snap });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_mark_trigger() -> u32 {
    u32::from(user_mark::request_mark())
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_mark_current_frame() -> u64 {
    user_mark::current_frame()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_sr_clear_radiance(ctx: *mut u8, mode: u32) {
    unsafe { cmdlist::sr_clear_radiance(ctx, mode) };
}

/// Main thread's per-frame sync with the render thread, called from `0x008126a2`. Applies queued
/// live settings once it returns, and times it when profiling is on.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_diag_main_sync(wait_flag: u8) -> u64 {
    let orig: extern "C" fn(u8) -> u64 =
        unsafe { std::mem::transmute(big0::exe_base() + 0x023c_f6a0) };
    let ret = if profile::enabled() {
        profile::wrap_main_sync(orig, wait_flag)
    } else {
        orig(wait_flag)
    };
    pc_settings::on_main_sync();
    // Real main-thread low-latency sleeps & simulation-start markers (0 overhead when inactive).
    streamline::on_simulation_start();
    xess::on_simulation_start();
    antilag2::on_simulation_start();
    // Must run right before fwTimer::Update (after any Reflex sleep) so injected dt is exact.
    user_mark::on_main_sync_before_fwtimer();
    ret
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_diag_rt_exec(ctx: *mut c_void) -> u64 {
    let orig: extern "C" fn(*mut c_void) -> u64 =
        unsafe { std::mem::transmute(big0::exe_base() + 0x043c_38a0) };
    if !profile::enabled() {
        return orig(ctx);
    }
    profile::wrap_rt_exec(orig, ctx)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_cl_set_pso(cl: *mut c_void, pso: *mut c_void) {
    pipeline::cl_set_pso(cl, pso);
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_osd_hotkey_vk() -> u32 {
    osd::hotkey_vk()
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_osd_toggle() -> u32 {
    u32::from(osd::toggle_visible("platform_inject"))
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_osd_cycle_mode() -> u32 {
    osd::cycle_mode("platform_inject") as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_stream_is_expired(age_ms: u16, timeout_ms: u16) -> u8 {
    mem_pressure::tex_stream_is_expired(age_ms, timeout_ms)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_stream_map3_is_expired(age_ms: u32) -> u8 {
    mem_pressure::tex_stream_map3_is_expired(age_ms)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_tex_stream_can_process(
    tex_hdr: u32,
    slot_idx: u16,
    req_batch: *const u8,
    target_band: u8,
    flush: u8,
) -> u8 {
    unsafe {
        mem_pressure::tex_stream_can_process(tex_hdr, slot_idx, req_batch, target_band, flush)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_frame_fence_tick(fence: u64) {
    unsafe { frame_ring::frame_fence_tick(fence) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_swapchain_buf_count(flag_byte: u32) -> u32 {
    unsafe { frame_ring::swapchain_buf_count(flag_byte) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_deferred_rel_init_sentinel(ptr: *mut c_void) {
    unsafe { frame_ring::deferred_rel_init_sentinel(ptr) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_breadcrumb_clear(frame_val: u32) -> *mut u8 {
    unsafe { frame_ring::breadcrumb_clear(frame_val) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_breadcrumb_query(checkpoint_val: u32) -> u32 {
    unsafe { frame_ring::breadcrumb_query(checkpoint_val) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_deferred_view_drain() {
    unsafe { frame_ring::deferred_view_drain() }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_deferred_view_write() {
    unsafe { frame_ring::deferred_view_write() }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_publish_r1r2() {
    unsafe { frame_ring::big0_publish_r1r2() }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_subpool_init_counts() {
    unsafe { frame_ring::big0_subpool_init_counts() }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_subpool_write_slots(
    subpool: u64,
    arena_base: u64,
    start_off: u64,
    stride: u64,
    count: u64,
    legacy_dst: *mut u64,
) -> u64 {
    unsafe {
        frame_ring::big0_subpool_write_slots(subpool, arena_base, start_off, stride, count, legacy_dst)
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_big0_r1r2_flip() {
    unsafe { frame_ring::big0_r1r2_flip() }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_up_uav_ring_init(
    this: *mut u8,
    a: u32,
    b: u32,
    c: u32,
    cpu_pair: *const u64,
) {
    unsafe { frame_ring::up_uav_ring_init(this, a, b, c, cpu_pair) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_dynbuf_adjust_flags(flags: u32) -> u32 {
    frame_ring::dynbuf_adjust_flags(flags)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_dynbuf_update_fence_guard() -> *const u32 {
    unsafe { frame_ring::dynbuf_update_fence_guard() }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_frame_counter_plus_lag() -> u32 {
    unsafe { frame_ring::frame_counter_plus_lag() }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_add_frame_lag(frame: u32) -> u32 {
    frame_ring::add_frame_lag(frame)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_frame_elapsed_ge_lag(stamp: u32) -> u32 {
    unsafe { frame_ring::frame_elapsed_ge_lag(stamp) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_frame_elapsed_rva_ge_lag(stamp_rva: u32) -> u64 {
    unsafe { frame_ring::frame_elapsed_rva_ge_lag(stamp_rva) }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_frame_elapsed_rva_ge_lag_signed(stamp_rva: u32) -> u32 {
    unsafe { frame_ring::frame_elapsed_rva_ge_lag_signed(stamp_rva) }
}

#[path = "../../../tools/rpf9_cooker/src/pc_v2_layout.rs"]
#[allow(dead_code)]
pub(crate) mod pc_v2_layout;
pub(crate) mod pc_v2_tex;
pub mod diag_hair_tick;
mod osd;
mod osd_ui;
mod pso_heavy_keys;
mod diag_vram_fail;
mod prewarm;
mod timer_res;
mod frame_ring;
#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_select_upscaler_mode(avail_mask: u32) -> u32 {
    fsr::select_upscaler_mode(avail_mask as u8)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_fsr_get_render_res(
    fsr_obj: *mut u8,
    out_w: *mut u32,
    out_h: *mut u32,
    display_w: u32,
    display_h: u32,
) {
    unsafe { fsr::fsr_get_render_res(fsr_obj, out_w, out_h, display_w, display_h) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_dlss_try_create(fsr_obj: *mut u8) -> u32 {
    unsafe { fsr::dlss_try_create(fsr_obj) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_upscaler_destroy_ctx(
    context: *mut *mut c_void,
    mem_cb: *const c_void,
) -> u32 {
    unsafe { fsr::upscaler_destroy_ctx(context, mem_cb) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_dlss_try_jitter(
    fsr_obj: *const u8,
    index: i32,
    out_x: *mut f32,
    out_y: *mut f32,
) -> u32 {
    unsafe { fsr::dlss_try_jitter(fsr_obj, index, out_x, out_y) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_dlss_try_dispatch(
    fsr_obj: *mut u8,
    params: *const u8,
    sga_ctx: *mut u8,
    jitter_xy: *const f32,
) -> u32 {
    unsafe { fsr::dlss_try_dispatch(fsr_obj, params, sga_ctx, jitter_xy) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_dlss_try_gpu_mem(
    fsr_obj: *const u8,
    out_bytes: *mut u64,
) -> u32 {
    unsafe { fsr::dlss_try_gpu_mem(fsr_obj, out_bytes) }
}

mod pc_settings;
mod framegen;
mod streamline;
mod rr_guides;
mod afrr;

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_afrr_is_active() -> u32 {
    afrr::is_active()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_afrr_try_dispatch(sga_ctx: *mut u8) -> u32 {
    unsafe { afrr::try_dispatch(sga_ctx) }
}

// =============================================================================
// Shared UI Language Query Helpers (`snap_platform.dll` single source of truth)
// =============================================================================

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
}

fn fallback_is_zh_hans_locale() -> bool {
    if let Ok(raw) = std::env::var("GTA6_UI_LANG") {
        let t = raw.trim().to_ascii_lowercase();
        match t.as_str() {
            "" | "auto" | "system" => {}
            "zh" | "zh-cn" | "zh-sg" | "zh-hans" | "zh-hans-cn" | "sc" | "chs" | "chinese" => {
                return true;
            }
            _ => return false,
        }
    }
    let mut buf = [0u16; 85];
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 1 {
        return false;
    }
    let norm = String::from_utf16_lossy(&buf[..(len as usize - 1)])
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-");
    norm == "zh"
        || norm == "zh-cn"
        || norm == "zh-sg"
        || norm == "zh-hans"
        || norm.starts_with("zh-hans-")
        || norm.starts_with("zh-cn-")
        || norm.starts_with("zh-sg-")
}

/// Queries `snap_platform.dll!gta6_pc_ui_active_lang` (Scaleform-safe UI language:
/// `true` ONLY when RAGE loaded `gfxfontlib_chinese_simplified`, `false` for English).
pub(crate) fn ui_is_zh_hans() -> bool {
    type FnQueryLang = unsafe extern "system" fn() -> u8;
    static FN: std::sync::OnceLock<Option<FnQueryLang>> = std::sync::OnceLock::new();
    let f = *FN.get_or_init(|| unsafe {
        let h = windows_sys::Win32::System::LibraryLoader::GetModuleHandleA(
            b"snap_platform.dll\0".as_ptr(),
        );
        if h.is_null() {
            return None;
        }
        windows_sys::Win32::System::LibraryLoader::GetProcAddress(
            h,
            b"gta6_pc_ui_active_lang\0".as_ptr(),
        )
        .map(|p| std::mem::transmute::<_, FnQueryLang>(p))
    });
    match f {
        Some(func) => unsafe { func() != 0 },
        None => fallback_is_zh_hans_locale(),
    }
}

/// Queries `snap_platform.dll!gta6_pc_ui_overlay_lang` (Keybind HUD / window title language).
pub(crate) fn overlay_is_zh_hans() -> bool {
    type FnQueryLang = unsafe extern "system" fn() -> u8;
    static FN: std::sync::OnceLock<Option<FnQueryLang>> = std::sync::OnceLock::new();
    let f = *FN.get_or_init(|| unsafe {
        let h = windows_sys::Win32::System::LibraryLoader::GetModuleHandleA(
            b"snap_platform.dll\0".as_ptr(),
        );
        if h.is_null() {
            return None;
        }
        windows_sys::Win32::System::LibraryLoader::GetProcAddress(
            h,
            b"gta6_pc_ui_overlay_lang\0".as_ptr(),
        )
        .map(|p| std::mem::transmute::<_, FnQueryLang>(p))
    });
    match f {
        Some(func) => unsafe { func() != 0 },
        None => fallback_is_zh_hans_locale(),
    }
}

/// Reports whether `keybind_hud`'s GDI/private-font engine verified CJK glyph coverage on this PC.
pub(crate) fn notify_platform_hud_cjk_font_ok(ok: bool) {
    type FnSetOk = unsafe extern "system" fn(u8);
    static FN: std::sync::OnceLock<Option<FnSetOk>> = std::sync::OnceLock::new();
    let f = *FN.get_or_init(|| unsafe {
        let h = windows_sys::Win32::System::LibraryLoader::GetModuleHandleA(
            b"snap_platform.dll\0".as_ptr(),
        );
        if h.is_null() {
            return None;
        }
        windows_sys::Win32::System::LibraryLoader::GetProcAddress(
            h,
            b"gta6_pc_ui_set_hud_cjk_font_ok\0".as_ptr(),
        )
        .map(|p| std::mem::transmute::<_, FnSetOk>(p))
    });
    if let Some(func) = f {
        unsafe { func(u8::from(ok)) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_upscaler_dispatch_hook(
    out_result: *mut c_void,
    params: *const u8,
) {
    unsafe { framegen::on_upscaler_dispatch(out_result, params) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_settings_get_flat(
    out_active: *mut pc_settings::PcSettingsFlatC,
    out_defaults: *mut pc_settings::PcSettingsFlatC,
    out_boot: *mut pc_settings::PcSettingsFlatC,
) -> u32 {
    pc_settings::c_abi_get_flat(out_active, out_defaults, out_boot)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_settings_apply_flat(
    cfg: *const pc_settings::PcSettingsFlatC,
    flags: u32,
) -> u32 {
    pc_settings::c_abi_apply_flat(cfg, flags)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_settings_display_rollback_cmd(cmd: u32) -> u32 {
    pc_settings::c_abi_display_rollback_cmd(cmd)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_settings_query_status(
    draft_opt: *const pc_settings::PcSettingsFlatC,
    out_status: *mut pc_settings::PcSettingsRuntimeStatusC,
) -> u32 {
    pc_settings::c_abi_query_status(draft_opt, out_status)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_settings_get_displays_text(
    buf: *mut u8,
    cap: usize,
) -> usize {
    pc_settings::c_abi_get_displays_text(buf, cap)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_heat_haze_check(params: *const u8) -> u8 {
    unsafe { pc_settings::heat_haze_check(params) }
}

mod keybind_hud;
mod diag_capture_inputs;
mod diag_foliage_ms_capture;
mod diag_shader_capture;
mod antilag2;
mod xess;
mod ngx;
mod post_upscale_mod;
mod sysdep;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_register_post_upscale_cb(
    cb: Option<post_upscale_mod::Gta6ModPostUpscaleFn>,
    user_data: *mut c_void,
    out_handle: *mut u64,
) -> i32 {
    post_upscale_mod::register_callback(cb, user_data, out_handle)
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_native_unregister_post_upscale_cb(handle: u64) -> i32 {
    post_upscale_mod::unregister_callback(handle)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_sysdep_signal(sched: *mut u8, desired: i32) {
    unsafe { sysdep::sysdep_signal(sched, desired) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_sysdep_wait(worker: *mut u8, sched: *mut u8) -> *mut c_void {
    unsafe { sysdep::sysdep_wait(worker, sched) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_sysdep_shutdown_wake(worker: *mut u8) {
    unsafe { sysdep::sysdep_shutdown_wake(worker) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_native_job1_drain_bucket(bucket: *mut u8) {
    unsafe { sysdep::job1_drain_bucket(bucket) }
}
