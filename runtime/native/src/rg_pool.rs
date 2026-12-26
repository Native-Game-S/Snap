//! Native Windows D3D12 RenderGraph Transient Aliasing Pool (`0x02473E20`).
//!
//! Replaces RAGE's Xbox 64 KiB physical page-table mapper (`0x02473E20`) with genuine PC
//! `ID3D12Heap` + `ID3D12Device10::CreatePlacedResource2` transient resource aliasing:
//! - Queries real PC `GetResourceAllocationInfo` sizes and alignments for every `sga::Image`
//!   and GPU-only `sga::Buffer` in the RenderGraph pool;
//! - Runs 2D lifetime-interval packing over `[first_pass ..= last_pass]` (non-transient or
//!   inverted lifetimes conservatively span `[0, u32::MAX]` so persistent/temporal resources
//!   never alias);
//! - Allocates three standard typed `D3D12_HEAP_TYPE_DEFAULT` `ID3D12Heap`s on both
//!   ResourceHeap Tier 1 and Tier 2 (`ALLOW_ONLY_BUFFERS`, `ALLOW_ONLY_NON_RT_DS_TEXTURES`,
//!   and `ALLOW_ONLY_RT_DS_TEXTURES`) so buffers never alias textures (preventing stale
//!   texture compression/DCC metadata from corrupting buffer accesses, which lack
//!   `D3D12_TEXTURE_BARRIER_FLAG_DISCARD`) and RT/DS textures never alias non-RT UAV/SRV
//!   textures; each heap is tracked once in `vram_ledger`;
//! - Realizes each entry directly on the heap, marks it realized via RAGE's `0x0131A2C0`,
//!   and passes the exact PC heap byte-overlap graph to RAGE's `0x0146F230` so RAGE's own
//!   RenderGraph barrier engine emits exact aliasing deactivation + `DISCARD` barriers!

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use parking_lot::Mutex;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES,
    D3D12_HEAP_FLAGS, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, ID3D12Heap,
};

use crate::big0::exe_base;
use crate::{buffer, device, image, safety};

const RVA_MARK_REALIZED: usize = 0x0131_a2c0;
const RVA_SET_ALIAS_LIST: usize = 0x0146_f230;
const RVA_POOL_VA_ARRAY: usize = 0x075e_aed0;
const RVA_POOL_SZ_ARRAY: usize = 0x075e_aed8;

/// DIAG-ONLY (`GTA6_DIAG_RG_TRACE=1`, default OFF): per-resource metadata for one-frame
/// chronological GPU-submission RenderGraph barrier tracing.
pub struct RgTraceMeta {
    pub idx: u32,
    pub bucket: u8,
    pub is_img: bool,
    pub is_rtds: bool,
    pub first_pass: u32,
    pub last_pass: u32,
    pub heap_off: u64,
    pub size: u64,
    pub fmt_dims: String,
}

static RG_TRACE_ENABLED: OnceLock<bool> = OnceLock::new();
static RG_TRACE_ACTIVE: AtomicBool = AtomicBool::new(false);
static RG_TRACE_STAGE: AtomicU32 = AtomicU32::new(0);
static RG_TRACE_FRAMES_LEFT: AtomicU32 = AtomicU32::new(0);
static RG_TRACE_MAP: OnceLock<HashMap<usize, RgTraceMeta>> = OnceLock::new();
static RG_TRACE_LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

#[inline]
pub fn rg_trace_enabled() -> bool {
    *RG_TRACE_ENABLED.get_or_init(|| {
        std::env::var("GTA6_DIAG_RG_TRACE").is_ok_and(|v| v.trim() == "1")
    })
}

#[inline]
pub fn rg_trace_active() -> bool {
    rg_trace_enabled() && RG_TRACE_ACTIVE.load(Ordering::Relaxed)
}

#[inline]
pub fn rg_trace_lookup(res_raw: usize) -> Option<&'static RgTraceMeta> {
    RG_TRACE_MAP.get()?.get(&res_raw)
}

pub fn rg_trace_push(line: String) {
    if !rg_trace_active() {
        return;
    }
    let mtx = RG_TRACE_LOG.get_or_init(|| Mutex::new(Vec::with_capacity(16_384)));
    mtx.lock().push(line);
}

pub fn rg_trace_push_many(lines: &[String]) {
    if lines.is_empty() || !rg_trace_active() {
        return;
    }
    let mtx = RG_TRACE_LOG.get_or_init(|| Mutex::new(Vec::with_capacity(16_384)));
    let mut guard = mtx.lock();
    guard.extend(lines.iter().cloned());
}

pub fn rg_trace_on_present(frame_num: u64, t_anc: f64) {
    if !rg_trace_enabled() {
        return;
    }
    let stage = RG_TRACE_STAGE.load(Ordering::Relaxed);
    if RG_TRACE_ACTIVE.load(Ordering::Relaxed) {
        rg_trace_push(format!("PRESENT\tframe={frame_num}\tt_anc={t_anc:.3}\tstage={stage}"));
        let left = RG_TRACE_FRAMES_LEFT.fetch_sub(1, Ordering::AcqRel);
        if left <= 1 {
            RG_TRACE_ACTIVE.store(false, Ordering::Release);
            if stage == 2 {
                RG_TRACE_STAGE.store(3, Ordering::Release);
                if let Some(mtx) = RG_TRACE_LOG.get() {
                    let out_dir = std::env::var("GTA6_BUILD_DIR").unwrap_or_else(|_| "build".to_owned());
                    let path = format!("{out_dir}\\rg_barrier_trace.tsv");
                    let lines = mtx.lock();
                    let _ = std::fs::write(&path, lines.join("\n"));
                    safety::log_line(&format!(
                        "NativeRG TRACE dumped {} events -> {path}",
                        lines.len()
                    ));
                }
            }
        }
        return;
    }
    if stage == 0 && t_anc >= 20.0 {
        RG_TRACE_STAGE.store(1, Ordering::Release);
        RG_TRACE_FRAMES_LEFT.store(3, Ordering::Release);
        RG_TRACE_ACTIVE.store(true, Ordering::Release);
        rg_trace_push(format!("WINDOW_START\tstage=1\tframe={frame_num}\tt_anc={t_anc:.3}"));
    } else if stage == 1 && t_anc >= 25.0 {
        RG_TRACE_STAGE.store(2, Ordering::Release);
        RG_TRACE_FRAMES_LEFT.store(3, Ordering::Release);
        RG_TRACE_ACTIVE.store(true, Ordering::Release);
        rg_trace_push(format!("WINDOW_START\tstage=2\tframe={frame_num}\tt_anc={t_anc:.3}"));
    }
}

#[repr(C)]
pub struct RgResDesc {
    pub res: *mut u8,
    pub _unk08: u64,
    pub first_pass: u32,
    pub last_pass: u32,
}

#[repr(C)]
pub struct RgPoolEntry {
    pub desc: *mut RgResDesc,
    pub size: u32,
    pub _pad: u32,
    pub va_out: u64,
}

#[inline]
fn align_up(v: u64, a: u64) -> u64 {
    if a <= 1 {
        return v;
    }
    let m = a - 1;
    (v.saturating_add(m)) & !m
}

enum EntryPlan {
    Image(image::RgImagePlan),
    Buffer(buffer::RgBufPlan),
    FallbackCommitted { is_image: bool },
}

struct PackItem {
    entry_idx: usize,
    heap_bucket: usize, // 0=buffers, 1=non-rt/ds textures, 2=rt/ds textures
    size: u64,
    align: u64,
    first_pass: u32,
    last_pass: u32,
    heap_offset: u64,
}

#[inline]
fn rg_image_bucket(is_rt_or_ds: bool) -> usize {
    if is_rt_or_ds { 2 } else { 1 }
}

#[inline]
fn rg_heap_flags_for(bucket: usize) -> D3D12_HEAP_FLAGS {
    match bucket {
        0 => D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        1 => D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
        _ => D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES,
    }
}

fn mark_res_realized(res: *mut u8) {
    if res.is_null() {
        return;
    }
    let node = unsafe { *(res.add(0x30) as *const *mut u8) };
    if node.is_null() {
        return;
    }
    unsafe {
        let mark_fn: extern "C" fn(*mut u8) = std::mem::transmute(exe_base() + RVA_MARK_REALIZED);
        mark_fn(node);
    }
}

fn set_res_alias_list(res: *mut u8, aliases: &[*mut u8]) {
    if res.is_null() {
        return;
    }
    unsafe {
        let set_fn: extern "C" fn(*mut u8, u32, *const *mut u8) =
            std::mem::transmute(exe_base() + RVA_SET_ALIAS_LIST);
        set_fn(res, aliases.len() as u32, aliases.as_ptr());
    }
}

fn pack_bucket(items: &mut [PackItem]) -> (u64, u64) {
    if items.is_empty() {
        return (0, 65_536);
    }
    // Sort by size descending, then longer lifetime descending (2D strip packing FFD).
    items.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| {
                let la = a.last_pass.saturating_sub(a.first_pass);
                let lb = b.last_pass.saturating_sub(b.first_pass);
                lb.cmp(&la)
            })
            .then_with(|| a.entry_idx.cmp(&b.entry_idx))
    });

    let mut placed: Vec<(u64, u64, u32, u32)> = Vec::with_capacity(items.len());
    let mut forbidden: Vec<(u64, u64)> = Vec::with_capacity(items.len());
    let mut peak_bytes = 0u64;
    let mut max_align = 65_536u64;

    for it in items.iter_mut() {
        max_align = max_align.max(it.align);
        forbidden.clear();
        for &(poff, pend, pf, pl) in &placed {
            if pf <= it.last_pass && it.first_pass <= pl {
                forbidden.push((poff, pend));
            }
        }
        forbidden.sort_unstable_by_key(|r| r.0);

        let mut cand = 0u64;
        for &(fa, fb) in &forbidden {
            if cand.saturating_add(it.size) <= fa {
                break;
            }
            if fb > cand {
                cand = align_up(fb, it.align);
            }
        }
        it.heap_offset = cand;
        let end = cand.saturating_add(it.size);
        placed.push((cand, end, it.first_pass, it.last_pass));
        if end > peak_bytes {
            peak_bytes = end;
        }
    }

    (align_up(peak_bytes, 65_536), max_align)
}

fn create_rg_heap(
    g: &device::NativeGpu,
    size_bytes: u64,
    alignment: u64,
    flags: D3D12_HEAP_FLAGS,
) -> Option<Arc<ID3D12Heap>> {
    if size_bytes == 0 {
        return None;
    }
    let align = alignment.max(65_536);
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: align_up(size_bytes, align),
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        },
        Alignment: align,
        Flags: flags,
    };
    let mut heap_opt: Option<ID3D12Heap> = None;
    let hr = unsafe { g.device.CreateHeap(&desc, &mut heap_opt) };
    if let Err(ref e) = hr {
        safety::log_line(&format!(
            "WARN: NativeRG CreateHeap failed (sz={:.1} MiB align={alignment} flags={:#x}): {e:?}",
            desc.SizeInBytes as f64 / (1024.0 * 1024.0),
            flags.0
        ));
        return None;
    }
    let heap = heap_opt?;
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_heap(&heap, crate::vram_ledger::Cat::ImgRtDsUav);
    }
    Some(Arc::new(heap))
}

fn safe_read_cstr(addr: u64) -> Option<String> {
    if addr < 0x10000 || addr >= 0x0000_7fff_ffff_0000 {
        return None;
    }
    let mut mbi = windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION::default();
    let ok = unsafe {
        windows_sys::Win32::System::Memory::VirtualQuery(
            addr as *const std::ffi::c_void,
            &mut mbi,
            std::mem::size_of::<windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION>(),
        )
    };
    if ok == 0
        || mbi.State != windows_sys::Win32::System::Memory::MEM_COMMIT
        || (mbi.Protect & 0xee) == 0
    {
        return None;
    }
    let avail = (mbi.BaseAddress as usize)
        .saturating_add(mbi.RegionSize)
        .saturating_sub(addr as usize)
        .min(128);
    if avail == 0 {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(addr as *const u8, avail) };
    let len = slice.iter().position(|&b| b == 0).unwrap_or(avail);
    if len == 0 || !slice[..len].iter().all(|&b| b >= 0x20 && b < 0x7f) {
        return None;
    }
    String::from_utf8(slice[..len].to_vec()).ok()
}

fn read_res_debug_name(res: *mut u8) -> String {
    if res.is_null() {
        return String::from("<null>");
    }
    let mut raw = unsafe { *(res.add(0x30) as *const u64) } & !7u64;
    let mut guard = 0usize;
    while raw >= 0x10000 && guard < 16 {
        guard += 1;
        let node = raw as *const u64;
        let val = unsafe { *node };
        if (val & 7) == 5 {
            let p = unsafe { *node.add(1) };
            if let Some(s) = safe_read_cstr(p) {
                return s;
            }
            return format!("hash:{p:#x}");
        }
        raw = val & !7u64;
    }
    String::from("<unnamed>")
}

fn read_res_tag2_b11(res: *mut u8) -> u8 {
    if res.is_null() {
        return 0xff;
    }
    let mut raw = unsafe { *(res.add(0x30) as *const u64) } & !7u64;
    let mut guard = 0usize;
    while raw >= 0x10000 && guard < 16 {
        guard += 1;
        let node = raw as *const u64;
        let val = unsafe { *node };
        if (val & 7) == 2 {
            return unsafe { *((node as *const u8).add(0x11)) };
        }
        raw = val & !7u64;
    }
    0xff
}

/// Replaces `0x02473E20` (`rg_realize_pool(pool_idx, entries, num_entries) -> peak_bytes`).
pub extern "C" fn rg_realize_pool(
    pool_idx: u32,
    entries: *mut RgPoolEntry,
    num_entries: usize,
) -> u64 {
    let Some(g) = device::gpu() else {
        safety::log_line("FATAL: rg_realize_pool called before NativeGpu init");
        return 0;
    };
    if entries.is_null() || num_entries == 0 {
        return 65_536;
    }

    let diag_no_alias = std::env::var("GTA6_DIAG_RG_NO_ALIAS").is_ok_and(|v| v.trim() == "1");
    let diag_dump = std::env::var("GTA6_DIAG_RG_POOL").is_ok_and(|v| v.trim() == "1");
    let diag_split = std::env::var("GTA6_DIAG_RG_SPLIT")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let split_range: Option<(usize, usize)> = diag_split.as_deref().and_then(|s| {
        let rest = s.strip_prefix("range:")?;
        let (a, b) = rest.split_once(':')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    });
    let split_exclude: Option<(usize, usize)> = diag_split.as_deref().and_then(|s| {
        let rest = s.strip_prefix("exclude:")?;
        let (a, b) = rest.split_once(':')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    });
    let split_pad: Option<u32> = diag_split
        .as_deref()
        .and_then(|s| s.strip_prefix("pass_pad:")?.parse().ok());

    let hw_heap_tier = g.caps.resource_heap_tier;
    let mut plans: Vec<EntryPlan> = Vec::with_capacity(num_entries);
    let mut res_ptrs: Vec<*mut u8> = Vec::with_capacity(num_entries);
    let mut buckets: [Vec<PackItem>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut unaliased_bytes = 0u64;
    let mut fallback_count = 0usize;
    let mut img_count = 0usize;
    let mut buf_count = 0usize;
    let mut cast_enlarged_count = 0usize;

    for i in 0..num_entries {
        let entry = unsafe { &mut *entries.add(i) };
        let desc = unsafe { &*entry.desc };
        let res = desc.res;
        res_ptrs.push(res);
        if res.is_null() {
            plans.push(EntryPlan::FallbackCommitted { is_image: false });
            continue;
        }
        let mem_flags = unsafe { *(res.add(0x10) as *const u16) };
        let is_image = (mem_flags & 0x1f80) == 0x980;
        if diag_no_alias {
            plans.push(EntryPlan::FallbackCommitted { is_image });
            fallback_count += 1;
            continue;
        }
        let valid_span = desc.first_pass <= desc.last_pass
            && desc.first_pass != u32::MAX
            && desc.last_pass != u32::MAX;

        if is_image {
            if let Some(plan) = image::rg_probe_image(g, res) {
                let allow_alias = match diag_split.as_deref() {
                    Some("no_overlap") | Some("buf_only") => false,
                    Some("no_rtds") => !plan.is_rt_or_ds,
                    Some("rtds_only") => plan.is_rt_or_ds,
                    Some("no_dsv") => {
                        (plan.desc.Flags.0
                            & windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0)
                            == 0
                    }
                    Some("no_rt") => {
                        (plan.desc.Flags.0
                            & windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0)
                            == 0
                    }
                    _ => {
                        if let Some((a, b)) = split_range {
                            i >= a && i < b
                        } else if let Some((a, b)) = split_exclude {
                            !(i >= a && i < b)
                        } else {
                            true
                        }
                    }
                };
                let (fp, lp) = if plan.is_transient && valid_span && allow_alias {
                    if let Some(pad) = split_pad {
                        (desc.first_pass.saturating_sub(pad), desc.last_pass.saturating_add(pad))
                    } else {
                        (desc.first_pass, desc.last_pass)
                    }
                } else {
                    (0, u32::MAX)
                };
                // Separate Pool #0 into 3 standard D3D12 typed heaps on both Tier 1 and Tier 2:
                // - Bucket 0 (`ALLOW_ONLY_BUFFERS`): GPU buffers only (pure linear memory;
                //   buffer barriers have no `DISCARD` flag to reset texture DCC metadata);
                // - Bucket 1 (`ALLOW_ONLY_NON_RT_DS_TEXTURES`): non-RT/DS SRV/UAV textures;
                // - Bucket 2 (`ALLOW_ONLY_RT_DS_TEXTURES`): RT/DS textures.
                let bucket = rg_image_bucket(plan.is_rt_or_ds);
                if plan.cast_enlarged {
                    cast_enlarged_count += 1;
                }
                unaliased_bytes = unaliased_bytes.saturating_add(plan.size_bytes);
                buckets[bucket].push(PackItem {
                    entry_idx: i,
                    heap_bucket: bucket,
                    size: plan.size_bytes,
                    align: plan.alignment,
                    first_pass: fp,
                    last_pass: lp,
                    heap_offset: 0,
                });
                plans.push(EntryPlan::Image(plan));
                img_count += 1;
            } else {
                plans.push(EntryPlan::FallbackCommitted { is_image: true });
                fallback_count += 1;
            }
        } else if let Some(plan) = buffer::rg_probe_buffer(res) {
            let allow_alias = match diag_split.as_deref() {
                Some("no_overlap") | Some("img_only") | Some("rtds_only") => false,
                _ => {
                    if let Some((a, b)) = split_range {
                        i >= a && i < b
                    } else if let Some((a, b)) = split_exclude {
                        !(i >= a && i < b)
                    } else {
                        true
                    }
                }
            };
            let (fp, lp) = if plan.is_transient && valid_span && allow_alias {
                if let Some(pad) = split_pad {
                    (desc.first_pass.saturating_sub(pad), desc.last_pass.saturating_add(pad))
                } else {
                    (desc.first_pass, desc.last_pass)
                }
            } else {
                (0, u32::MAX)
            };
            unaliased_bytes = unaliased_bytes.saturating_add(plan.alloc_size);
            buckets[0].push(PackItem {
                entry_idx: i,
                heap_bucket: 0,
                size: plan.alloc_size,
                align: plan.alignment,
                first_pass: fp,
                last_pass: lp,
                heap_offset: 0,
            });
            plans.push(EntryPlan::Buffer(plan));
            buf_count += 1;
        } else {
            plans.push(EntryPlan::FallbackCommitted { is_image: false });
            fallback_count += 1;
        }
    }

    // Pack each typed heap bucket (0=buffers, 1=non-RT/DS textures, 2=RT/DS textures)
    // and create its backing standard D3D12 `ID3D12Heap`.
    let mut heaps: [Option<Arc<ID3D12Heap>>; 3] = [None, None, None];
    let mut total_heap_bytes = 0u64;
    for b in 0..3 {
        if buckets[b].is_empty() {
            continue;
        }
        let (peak, max_align) = pack_bucket(&mut buckets[b]);
        if let Some(h) = create_rg_heap(g, peak, max_align, rg_heap_flags_for(b)) {
            total_heap_bytes = total_heap_bytes.saturating_add(peak);
            heaps[b] = Some(h);
        }
    }

    // Map entry_idx -> (bucket, heap_offset, size) for placed entries.
    let mut placed_info: Vec<Option<(usize, u64, u64)>> = vec![None; num_entries];
    for b in 0..3 {
        if heaps[b].is_none() {
            continue;
        }
        for it in &buckets[b] {
            placed_info[it.entry_idx] = Some((it.heap_bucket, it.heap_offset, it.size));
        }
    }

    // Realize every entry (placed on heap, with automatic per-entry committed fallback).
    let mut realized_placed: Vec<Option<(usize, u64, u64)>> = vec![None; num_entries];
    let mut placed_ok_count = 0usize;
    let mut placed_fail_fallback = 0usize;

    for i in 0..num_entries {
        let res = res_ptrs[i];
        if res.is_null() {
            continue;
        }
        let entry = unsafe { &mut *entries.add(i) };
        let mut did_place = false;
        let mut out_sz = 0u64;
        let mut out_va = 0u64;

        if let Some((b, off, sz)) = placed_info[i] {
            if let Some(ref heap) = heaps[b] {
                match &plans[i] {
                    EntryPlan::Image(plan) => {
                        if image::rg_realize_placed_image(g, res, plan, heap, off) {
                            did_place = true;
                            out_sz = sz;
                            out_va = 0;
                        }
                    }
                    EntryPlan::Buffer(plan) => {
                        if let Some(gva) =
                            buffer::rg_realize_placed_buffer(g, res, plan, heap, off)
                        {
                            did_place = true;
                            out_sz = sz;
                            out_va = gva;
                        }
                    }
                    EntryPlan::FallbackCommitted { .. } => {}
                }
            }
        }

        if did_place {
            realized_placed[i] = placed_info[i];
            placed_ok_count += 1;
        } else {
            // Clean native committed fallback (identical to pre-aliasing path).
            let is_img = matches!(
                plans[i],
                EntryPlan::Image(_) | EntryPlan::FallbackCommitted { is_image: true }
            );
            if placed_info[i].is_some() {
                placed_fail_fallback += 1;
            }
            if is_img {
                let _ = image::img_init(res, std::ptr::null());
                out_va = 0;
            } else {
                let _ = buffer::buf_init(res, std::ptr::null());
                out_va = unsafe { *(res.add(0x38) as *const u64) };
            }
            out_sz = 65_536;
        }

        mark_res_realized(res);
        entry.size = out_sz.min(u32::MAX as u64) as u32;
        entry.va_out = out_va;
    }

    // Wire exact PC heap byte-range overlap lists into RAGE's RenderGraph barrier engine (`0x0146F230`).
    let mut alias_pairs_total = 0usize;
    let mut alias_buf: Vec<*mut u8> = Vec::with_capacity(64);
    let mut dump_lines: Vec<String> = if diag_dump {
        let mut v = Vec::with_capacity(num_entries + 1);
        v.push("idx\tkind\tname\tfmt_or_raw\tdims\tusage\tmflags\tb11\tfirst_pass\tlast_pass\tpc_size\talign\tbucket\theap_off\talias_cnt\taliased_sample".to_owned());
        v
    } else {
        Vec::new()
    };
    for i in 0..num_entries {
        alias_buf.clear();
        let mut alias_names: Vec<String> = Vec::new();
        if let Some((bi, off_i, sz_i)) = realized_placed[i] {
            let end_i = off_i.saturating_add(sz_i);
            for j in 0..num_entries {
                if i == j {
                    continue;
                }
                if let Some((bj, off_j, sz_j)) = realized_placed[j] {
                    if bi == bj {
                        let end_j = off_j.saturating_add(sz_j);
                        if off_i < end_j && off_j < end_i {
                            alias_buf.push(res_ptrs[j]);
                            if diag_dump && alias_names.len() < 8 {
                                alias_names.push(format!("#{j}:{}", read_res_debug_name(res_ptrs[j])));
                            }
                        }
                    }
                }
            }
        }
        alias_pairs_total += alias_buf.len();
        set_res_alias_list(res_ptrs[i], &alias_buf);

        if diag_dump {
            let entry = unsafe { &*entries.add(i) };
            let desc = unsafe { &*entry.desc };
            let res = res_ptrs[i];
            let name = read_res_debug_name(res);
            let b11 = read_res_tag2_b11(res);
            let (usage, mflags) = if !res.is_null() {
                unsafe { (*(res.add(0x0e) as *const u16), *(res.add(0x10) as *const u16)) }
            } else {
                (0, 0)
            };
            let (kind, fmt_raw, dims, pc_sz, aln) = match &plans[i] {
                EntryPlan::Image(p) => (
                    "IMG",
                    format!("fmt={}", p.desc.Format.0),
                    format!("{}x{}x{}m{}", p.desc.Width, p.desc.Height, p.desc.DepthOrArraySize, p.desc.MipLevels),
                    p.size_bytes,
                    p.alignment,
                ),
                EntryPlan::Buffer(p) => (
                    "BUF",
                    format!("raw={}", p.raw_size),
                    format!("uav={}", u8::from(p.is_uav)),
                    p.alloc_size,
                    p.alignment,
                ),
                EntryPlan::FallbackCommitted { is_image } => (
                    if *is_image { "FB_IMG" } else { "FB_BUF" },
                    String::from("-"),
                    String::from("-"),
                    0,
                    0,
                ),
            };
            let (bkt, hoff) = realized_placed[i].map_or((-1i32, 0u64), |(b, o, _)| (b as i32, o));
            dump_lines.push(format!(
                "{i}\t{kind}\t{name}\t{fmt_raw}\t{dims}\t{usage:#x}\t{mflags:#x}\t{b11:#x}\t{}\t{}\t{pc_sz}\t{aln}\t{bkt}\t{hoff:#x}\t{}\t{}",
                desc.first_pass,
                desc.last_pass,
                alias_buf.len(),
                alias_names.join(",")
            ));
        }
    }
    if diag_dump {
        let out_dir = std::env::var("GTA6_BUILD_DIR").unwrap_or_else(|_| "build".to_owned());
        let path = format!("{out_dir}\\rg_pool_{pool_idx}_dump.tsv");
        let _ = std::fs::write(&path, dump_lines.join("\n"));
        safety::log_line(&format!("NativeRG Pool #{pool_idx} dumped {} rows -> {path}", num_entries));
    }
    if rg_trace_enabled() && pool_idx == 0 {
        let mut map = HashMap::with_capacity(num_entries * 2);
        for i in 0..num_entries {
            let Some((bkt, hoff, sz)) = realized_placed[i] else { continue };
            let res = res_ptrs[i];
            if res.is_null() { continue; }
            let d3d_raw = unsafe { *(res.add(0x20) as *const usize) };
            if d3d_raw == 0 { continue; }
            let entry = unsafe { &*entries.add(i) };
            let desc = unsafe { &*entry.desc };
            let (is_img, is_rtds, fmt_dims) = match &plans[i] {
                EntryPlan::Image(p) => (
                    true,
                    p.is_rt_or_ds,
                    format!("fmt={} {}x{}x{}m{}", p.desc.Format.0, p.desc.Width, p.desc.Height, p.desc.DepthOrArraySize, p.desc.MipLevels),
                ),
                EntryPlan::Buffer(p) => (
                    false,
                    false,
                    format!("buf raw={} uav={}", p.raw_size, u8::from(p.is_uav)),
                ),
                EntryPlan::FallbackCommitted { .. } => continue,
            };
            map.insert(d3d_raw, RgTraceMeta {
                idx: i as u32,
                bucket: bkt as u8,
                is_img,
                is_rtds,
                first_pass: desc.first_pass,
                last_pass: desc.last_pass,
                heap_off: hoff,
                size: sz,
                fmt_dims,
            });
        }
        let n = map.len();
        let _ = RG_TRACE_MAP.set(map);
        safety::log_line(&format!("NativeRG TRACE registered {n} Pool #0 placed ID3D12Resource* handles"));
    }

    // Populate RAGE's pool size / base tables (`[0x075EAED8][pool_idx]`, `[0x075EAED0][pool_idx] = 0`).
    let ret_bytes = total_heap_bytes.max(65_536);
    unsafe {
        let base = exe_base();
        let sz_arr = *((base + RVA_POOL_SZ_ARRAY) as *const *mut u64);
        if !sz_arr.is_null() {
            *sz_arr.add(pool_idx as usize) = ret_bytes;
        }
        let va_arr = *((base + RVA_POOL_VA_ARRAY) as *const *mut u64);
        if !va_arr.is_null() {
            *va_arr.add(pool_idx as usize) = 0; // 0 tells teardown 0x02473816 to skip VirtualFree
        }
    }

    let saved = unaliased_bytes.saturating_sub(total_heap_bytes);
    safety::log_line(&format!(
        "NativeRG Pool #{pool_idx}: entries={num_entries} (img={img_count} buf={buf_count} placed={placed_ok_count} fb={fallback_count}+{placed_fail_fallback} cast_enlarged={cast_enlarged_count}) typed_heaps=3(hw_tier={hw_heap_tier}) unaliased={:.1} MiB -> aliased_heap={:.1} MiB (saved={:.1} MiB, alias_edges={alias_pairs_total})",
        unaliased_bytes as f64 / (1024.0 * 1024.0),
        total_heap_bytes as f64 / (1024.0 * 1024.0),
        saved as f64 / (1024.0 * 1024.0),
    ));

    ret_bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rg_typed_heap_buckets_separate_buffers_non_rtds_and_rtds() {
        assert_eq!(rg_image_bucket(false), 1);
        assert_eq!(rg_image_bucket(true), 2);
        assert_eq!(rg_heap_flags_for(0), D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS);
        assert_eq!(rg_heap_flags_for(1), D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES);
        assert_eq!(rg_heap_flags_for(2), D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES);
    }
}
