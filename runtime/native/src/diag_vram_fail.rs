//! Default-OFF VRAM Allocation, Sparse Tile, Null-SRV & RTAS Rejection Diagnostic (`GTA6_DIAG_VRAM_FAIL=1`).
//!
//! Strictly opt-in via environment variable `GTA6_DIAG_VRAM_FAIL=1` (default OFF: single cached
//! `OnceLock<bool>` check when disabled, zero allocations, zero locks, zero overhead).
//!
//! Captures previously silent failure / pressure-eviction sites that can leave textures black or
//! drop RTAS geometry under tight VRAM (e.g., 8 GB cards) or streaming races:
//!   - `alloc_sparse_tiles` returning `None` (unmapped sparse tiles sample as `(0,0,0,0)`)
//!   - `sparse_mip_avail_short`: sparse mip skipped because CPU pages weren't committed (`mip_avail < need_b`)
//!   - `sparse_srv_unmapped_m0`: sparse SRV written with `req_first_mip` still unmapped
//!   - `create_placed_tex_heap_64m` / `create_sparse_tile_heap` / `create_placed_buf_heap_64m` `CreateHeap` failures
//!   - `img_write_srv` null-SRV paths split into `placeholder` (`!can_materialize`) vs `mat_fail` (real failure)
//!   - `gta6_native_rtas_budget_ok` rejecting BLAS builds/keeps under `DXGI_OVER_BUDGET`
//!   - `RewriteMipRange` high-mip sparse tile evictions (`req_first_mip > 0`)

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
};

const FIRST_LOG_LIMIT: u64 = 16;

static SPARSE_TILE_ALLOC_FAIL: AtomicU64 = AtomicU64::new(0);
static SPARSE_MIP_AVAIL_SHORT: AtomicU64 = AtomicU64::new(0);
static SPARSE_SRV_UNMAPPED_M0: AtomicU64 = AtomicU64::new(0);
static PLACED_TEX_HEAP_FAIL: AtomicU64 = AtomicU64::new(0);
static SPARSE_TILE_HEAP_FAIL: AtomicU64 = AtomicU64::new(0);
static PLACED_BUF_HEAP_FAIL: AtomicU64 = AtomicU64::new(0);
static NULL_SRV_PLACEHOLDER: AtomicU64 = AtomicU64::new(0);
static NULL_SRV_MAT_FAIL: AtomicU64 = AtomicU64::new(0);
static RTAS_BUDGET_REJECT_NEW: AtomicU64 = AtomicU64::new(0);
static RTAS_BUDGET_REJECT_EXIST: AtomicU64 = AtomicU64::new(0);
static SPARSE_MIP_EVICT_EVENTS: AtomicU64 = AtomicU64::new(0);
static SPARSE_MIP_EVICT_TILES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("GTA6_DIAG_VRAM_FAIL").is_ok_and(|v| v.trim() == "1"))
}

fn query_local_vram_mb() -> (f64, f64) {
    if let Some(g) = crate::device::gpu() {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe { g.adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info) }
            .is_ok()
        {
            return (
                info.CurrentUsage as f64 / (1024.0 * 1024.0),
                info.Budget as f64 / (1024.0 * 1024.0),
            );
        }
    }
    (0.0, 0.0)
}

#[inline]
pub fn on_sparse_tile_alloc_fail(
    kind: &'static str,
    width: u32,
    height: u32,
    format: u32,
    sub: u32,
    need_tiles: u32,
) {
    if !enabled() {
        return;
    }
    let n = SPARSE_TILE_ALLOC_FAIL.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] sparse_tile_alloc_fail #{n} ({kind}) tex={width}x{height} fmt={format} sub={sub} need_tiles={need_tiles} dxgi_local={cur_mb:.1}/{bud_mb:.1}M"
        ));
    }
}

#[inline]
pub fn on_sparse_mip_avail_short(
    kind: &'static str,
    width: u32,
    height: u32,
    format: u32,
    mip: u32,
    avail: usize,
    need: usize,
) {
    if !enabled() {
        return;
    }
    let n = SPARSE_MIP_AVAIL_SHORT.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] sparse_mip_avail_short #{n} ({kind}) tex={width}x{height} fmt={format} mip={mip} avail={avail}/{need} dxgi_local={cur_mb:.1}/{bud_mb:.1}M"
        ));
    }
}

#[inline]
pub fn on_sparse_srv_unmapped_m0(
    width: u32,
    height: u32,
    format: u32,
    req_first_mip: u32,
    is_rewrite: bool,
    src_cpu_addr: u64,
    dest: u64,
) {
    if !enabled() {
        return;
    }
    let n = SPARSE_SRV_UNMAPPED_M0.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] sparse_srv_unmapped_m0 #{n} tex={width}x{height} fmt={format} req_m0={req_first_mip} rw={is_rewrite} src={src_cpu_addr:#x} dest={dest:#x} dxgi_local={cur_mb:.1}/{bud_mb:.1}M"
        ));
    }
}

#[inline]
pub fn on_placed_tex_heap_fail(hr: i32, bytes: u64) {
    if !enabled() {
        return;
    }
    let n = PLACED_TEX_HEAP_FAIL.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] placed_tex_heap_fail #{n} hr={hr:#010x} bytes={bytes} dxgi_local={cur_mb:.1}/{bud_mb:.1}M"
        ));
    }
}

#[inline]
pub fn on_sparse_tile_heap_fail(hr: i32, cap_tiles: u32, bytes: u64) {
    if !enabled() {
        return;
    }
    let n = SPARSE_TILE_HEAP_FAIL.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] sparse_tile_heap_fail #{n} hr={hr:#010x} cap_tiles={cap_tiles} bytes={bytes} dxgi_local={cur_mb:.1}/{bud_mb:.1}M"
        ));
    }
}

#[inline]
pub fn on_placed_buf_heap_fail(hr: i32, bytes: u64) {
    if !enabled() {
        return;
    }
    let n = PLACED_BUF_HEAP_FAIL.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] placed_buf_heap_fail #{n} hr={hr:#010x} bytes={bytes} dxgi_local={cur_mb:.1}/{bud_mb:.1}M"
        ));
    }
}

#[inline]
pub fn on_null_srv_fallback(
    can_materialize: bool,
    img_ptr: usize,
    dim: u32,
    fmt: u32,
    is_rewrite: bool,
    sz_08: u32,
    src_cpu_addr: u64,
    dest: u64,
) {
    if !enabled() {
        return;
    }
    if !can_materialize {
        NULL_SRV_PLACEHOLDER.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let n = NULL_SRV_MAT_FAIL.fetch_add(1, Ordering::Relaxed) + 1;
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] null_srv_mat_fail #{n} img={img_ptr:#x} dim={dim} fmt={fmt} rw={is_rewrite} sz08={sz_08:#x} src={src_cpu_addr:#x} dest={dest:#x} dxgi_local={cur_mb:.1}/{bud_mb:.1}M"
        ));
    }
}

#[inline]
pub fn on_rtas_budget_reject(existing: bool, pressure: bool, live_bytes: u64, need_bytes: u32) {
    if !enabled() {
        return;
    }
    let n = if existing {
        RTAS_BUDGET_REJECT_EXIST.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        RTAS_BUDGET_REJECT_NEW.fetch_add(1, Ordering::Relaxed) + 1
    };
    if n <= FIRST_LOG_LIMIT {
        let (cur_mb, bud_mb) = query_local_vram_mb();
        crate::safety::log_line(&format!(
            "[DIAG_VRAM_FAIL] rtas_budget_reject(existing={existing}) #{n} over_budget={pressure} live={:.1}M need={need_bytes}B dxgi_local={cur_mb:.1}/{bud_mb:.1}M",
            live_bytes as f64 / (1024.0 * 1024.0)
        ));
    }
}

#[inline]
pub fn on_sparse_mip_evict(tiles: u64) {
    if !enabled() {
        return;
    }
    SPARSE_MIP_EVICT_EVENTS.fetch_add(1, Ordering::Relaxed);
    SPARSE_MIP_EVICT_TILES.fetch_add(tiles, Ordering::Relaxed);
}

pub fn flush_summary(reason: &str) {
    if !enabled() {
        return;
    }
    let (cur_mb, bud_mb) = query_local_vram_mb();
    crate::safety::log_line(&format!(
        "[DIAG_VRAM_FAIL_SUMMARY] reason={reason} sparse_tile_alloc_fail={} sparse_mip_avail_short={} sparse_srv_unmapped_m0={} placed_tex_heap_fail={} sparse_tile_heap_fail={} placed_buf_heap_fail={} null_srv=(placeholder={},mat_fail={}) rtas_reject=(new={},exist={}) sparse_mip_evict=(events={},tiles={}) dxgi_local={cur_mb:.1}/{bud_mb:.1}M",
        SPARSE_TILE_ALLOC_FAIL.load(Ordering::Relaxed),
        SPARSE_MIP_AVAIL_SHORT.load(Ordering::Relaxed),
        SPARSE_SRV_UNMAPPED_M0.load(Ordering::Relaxed),
        PLACED_TEX_HEAP_FAIL.load(Ordering::Relaxed),
        SPARSE_TILE_HEAP_FAIL.load(Ordering::Relaxed),
        PLACED_BUF_HEAP_FAIL.load(Ordering::Relaxed),
        NULL_SRV_PLACEHOLDER.load(Ordering::Relaxed),
        NULL_SRV_MAT_FAIL.load(Ordering::Relaxed),
        RTAS_BUDGET_REJECT_NEW.load(Ordering::Relaxed),
        RTAS_BUDGET_REJECT_EXIST.load(Ordering::Relaxed),
        SPARSE_MIP_EVICT_EVENTS.load(Ordering::Relaxed),
        SPARSE_MIP_EVICT_TILES.load(Ordering::Relaxed),
    ));
}
