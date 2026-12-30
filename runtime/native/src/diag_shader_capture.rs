//! Default-OFF offline shader snapshot capturer (`GTA6_CAPTURE_SHADER_KEY`).
//!
//! Zero overhead when `GTA6_CAPTURE_SHADER_KEY` is unset (single relaxed `AtomicBool` branch).
//! When enabled, records GPU-side `CopyBufferRegion` / `CopyTextureRegion` readbacks right before
//! and right after the target compute shader's `Dispatch` or `ExecuteIndirect` (including 32B
//! indirect-arg slot + `t244` + `cnt_buf`), then flushes `G6CAP1` snapshots cleanly on Present
//! once the GPU fence is safely past the captured frame.

use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows_core::Interface;

use crate::{device, diag_capture_inputs, diag_foliage_ms_capture, present, safety};

static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static GFX_MESH_CAPTURE: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct TargetSpec {
    key_hex: String,
    name: String,
    /// Per table word (0..4) optional explicit relative slot indices to capture.
    explicit_slots: [Vec<u32>; 4],
    has_explicit_slots: bool,
    /// Optional selective `pool0` profile (Contract C Cascades / Contract A ShadowMask), active
    /// only when `GTA6_CAPTURE_SELECTIVE_POOL0=1`.
    selective_pool0_profile: Option<diag_capture_inputs::SelectivePool0Profile>,
    /// Optional explicit selective `pool0` allowlist (`GTA6_CAPTURE_POOL0_SLOTS`).
    explicit_pool0_slots: Vec<diag_capture_inputs::Pool0SlotReq>,
    occ_counter: std::sync::Arc<AtomicU32>,
    captured: std::sync::Arc<AtomicBool>,
}

#[derive(Clone)]
struct GfxTargetSpec {
    base: TargetSpec,
    vs_key_hex: String,
    has_rect_gs: bool,
}

struct CaptureConfig {
    out_dir: PathBuf,
    target_occurrence: u32,
    capture_count: u32,
    after_settle_sec: Option<f64>,
    skip_uav_tex_pre: bool,
    by_prog_hash: FxHashMap<u64, TargetSpec>,
    by_gfx_prog_hash: FxHashMap<u64, GfxTargetSpec>,
    capture_bindless_pool0: bool,
    selective_pool0_enabled: bool,
    foliage_ms_opt_in: bool,
    exit_when_done: bool,
}

static CONFIG: OnceLock<Option<CaptureConfig>> = OnceLock::new();

#[inline]
pub fn enabled() -> bool {
    CAPTURE_ACTIVE.load(Ordering::Relaxed)
}

#[inline]
pub fn gfx_mesh_enabled() -> bool {
    GFX_MESH_CAPTURE.load(Ordering::Relaxed)
}

pub fn init_once() {
    let cfg = CONFIG.get_or_init(|| {
        let raw_keys = std::env::var("GTA6_CAPTURE_SHADER_KEY").unwrap_or_default();
        let keys: Vec<String> = raw_keys
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 32)
            .collect();
        let raw_gfx_hashes = std::env::var("GTA6_CAPTURE_GFX_HASHES").unwrap_or_default();
        let gfx_hashes: Vec<String> = raw_gfx_hashes
            .split(',')
            .map(|s| s.trim().trim_start_matches("0x").to_ascii_lowercase())
            .filter(|s| s.len() == 16 && u64::from_str_radix(s, 16).is_ok())
            .collect();
        if keys.is_empty() && gfx_hashes.is_empty() {
            return None;
        }
        let gfx_mesh = std::env::var("GTA6_CAPTURE_GFX_MESH").is_ok_and(|v| v.trim() == "1");
        let out_dir = PathBuf::from(
            std::env::var("GTA6_CAPTURE_OUT").unwrap_or_else(|_| "build/shader_captures".into()),
        );
        let target_occurrence = std::env::var("GTA6_CAPTURE_OCCURRENCE")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(30)
            .max(1);
        let capture_count = if let Ok(v) = std::env::var("GTA6_CAPTURE_COUNT") {
            v.trim().parse::<u32>().unwrap_or(1).clamp(1, 64)
        } else if let Ok(v) = std::env::var("GTA6_CAPTURE_MAX_COUNT") {
            v.trim()
                .parse::<u32>()
                .unwrap_or(1)
                .clamp(1, diag_capture_inputs::MAX_CAPTURES_PER_KEY_HARD_CAP)
        } else {
            1
        };
        let after_settle_sec = std::env::var("GTA6_CAPTURE_AFTER_SETTLE_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0);
        let skip_uav_tex_pre =
            std::env::var("GTA6_CAPTURE_SKIP_UAV_TEX_PRE").is_ok_and(|v| v.trim() == "1");
        let capture_bindless_pool0 =
            std::env::var("GTA6_CAPTURE_BINDLESS").is_ok_and(|v| v.trim() == "1");
        let selective_pool0_enabled =
            std::env::var("GTA6_CAPTURE_SELECTIVE_POOL0").is_ok_and(|v| v.trim() == "1");
        let foliage_ms_opt_in =
            std::env::var("GTA6_CAPTURE_FOLIAGE_MS").is_ok_and(|v| v.trim() == "1");
        let explicit_pool0_map = match std::env::var("GTA6_CAPTURE_POOL0_SLOTS") {
            Ok(raw) if !raw.trim().is_empty() => {
                match diag_capture_inputs::parse_explicit_pool0_allowlist(&raw) {
                    Ok(m) => m,
                    Err(e) => {
                        safety::log_line(&format!(
                            "[SHADER_CAPTURE] WARN: invalid GTA6_CAPTURE_POOL0_SLOTS ignored: {e}"
                        ));
                        std::collections::BTreeMap::new()
                    }
                }
            }
            _ => std::collections::BTreeMap::new(),
        };
        let exit_when_done =
            std::env::var("GTA6_CAPTURE_EXIT_WHEN_DONE").is_ok_and(|v| v.trim() == "1");

        // Optional slot specs: "<key12>=0:4|1:0,1,2,3,4;<key12>=..."
        let mut slot_specs: FxHashMap<String, [Vec<u32>; 4]> = FxHashMap::default();
        if let Ok(raw_slots) = std::env::var("GTA6_CAPTURE_SLOTS") {
            for part in raw_slots.split(';') {
                let Some((kpref, body)) = part.split_once('=') else { continue };
                let mut arr: [Vec<u32>; 4] = Default::default();
                for grp in body.split('|') {
                    let Some((w_s, list_s)) = grp.split_once(':') else { continue };
                    let Ok(w) = w_s.trim().parse::<usize>() else { continue };
                    if w >= 4 {
                        continue;
                    }
                    for idx_s in list_s.split(',') {
                        if let Ok(idx) = idx_s.trim().parse::<u32>() {
                            arr[w].push(idx);
                        }
                    }
                }
                slot_specs.insert(kpref.trim().to_ascii_lowercase(), arr);
            }
        }

        let mut by_prog_hash = FxHashMap::default();
        let mut by_gfx_prog_hash = FxHashMap::default();
        for khex in &keys {
            let mut k16 = [0u8; 16];
            let mut ok = true;
            for i in 0..16 {
                if let Ok(b) = u8::from_str_radix(&khex[i * 2..i * 2 + 2], 16) {
                    k16[i] = b;
                } else {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            let Some(name) = crate::shaders::lookup_name(&k16) else {
                safety::log_line(&format!(
                    "[SHADER_CAPTURE] WARN: key {khex} not found in shaders.names.tsv"
                ));
                continue;
            };
            let explicit = slot_specs
                .get(&khex[..12])
                .or_else(|| slot_specs.get(khex))
                .cloned()
                .unwrap_or_default();
            let has_exp = explicit.iter().any(|v| !v.is_empty());
            let explicit_pool0_slots = explicit_pool0_map
                .get(&khex[..12])
                .or_else(|| explicit_pool0_map.get(khex))
                .cloned()
                .unwrap_or_default();
            let selective_pool0_profile = if selective_pool0_enabled {
                diag_capture_inputs::SelectivePool0Profile::from_key_hex(khex)
            } else {
                None
            };
            let spec = TargetSpec {
                key_hex: khex.clone(),
                name: name.to_string(),
                explicit_slots: explicit,
                has_explicit_slots: has_exp,
                selective_pool0_profile,
                explicit_pool0_slots,
                occ_counter: std::sync::Arc::new(AtomicU32::new(0)),
                captured: std::sync::Arc::new(AtomicBool::new(false)),
            };
            let comp_hashes = crate::shaders::lookup_comp_hashes_by_name(name);
            if !comp_hashes.is_empty() {
                for h in comp_hashes {
                    by_prog_hash.insert(h, spec.clone());
                    safety::log_line(&format!(
                        "[SHADER_CAPTURE] Armed CS target key={} prog_hash={h:#018x} name={name} occ={target_occurrence}",
                        &khex[..12]
                    ));
                }
                continue;
            }
            let gfx_matches = crate::shaders::lookup_gfx_hashes_by_ps_name(name);
            if !gfx_matches.is_empty() {
                for (gh, vs_short, has_rect_gs) in gfx_matches {
                    let vs_key_hex = crate::shaders::lookup_key_by_short_name(&vs_short)
                        .map(|k| {
                            let mut s = String::with_capacity(32);
                            for b in k {
                                let _ = write!(s, "{b:02x}");
                            }
                            s
                        })
                        .unwrap_or_default();
                    by_gfx_prog_hash.insert(
                        gh,
                        GfxTargetSpec {
                            base: spec.clone(),
                            vs_key_hex: vs_key_hex.clone(),
                            has_rect_gs,
                        },
                    );
                    safety::log_line(&format!(
                        "[SHADER_CAPTURE] Armed GFX PS target key={} gfx_hash={gh:#018x} vs={} rect_gs={has_rect_gs} name={name} occ={target_occurrence}",
                        &khex[..12],
                        if vs_key_hex.is_empty() { &vs_short } else { &vs_key_hex[..12] }
                    ));
                }
                continue;
            }
            safety::log_line(&format!(
                "[SHADER_CAPTURE] WARN: shader {name} ({khex}) not found in comp_names or gfx_names"
            ));
        }
        for gh_hex in &gfx_hashes {
            let Ok(gh) = u64::from_str_radix(gh_hex, 16) else { continue };
            let explicit = slot_specs
                .get(&gh_hex[..12])
                .or_else(|| slot_specs.get(gh_hex))
                .cloned()
                .unwrap_or_default();
            let has_exp = explicit.iter().any(|v| !v.is_empty());
            let name = crate::shaders::lookup_gfx_name(gh)
                .unwrap_or("gfx_prog")
                .to_string();
            let spec = TargetSpec {
                key_hex: gh_hex.clone(),
                name: name.clone(),
                explicit_slots: explicit,
                has_explicit_slots: has_exp,
                selective_pool0_profile: None,
                explicit_pool0_slots: Vec::new(),
                occ_counter: std::sync::Arc::new(AtomicU32::new(0)),
                captured: std::sync::Arc::new(AtomicBool::new(false)),
            };
            by_gfx_prog_hash.insert(
                gh,
                GfxTargetSpec {
                    base: spec,
                    vs_key_hex: String::new(),
                    has_rect_gs: false,
                },
            );
            safety::log_line(&format!(
                "[SHADER_CAPTURE] Armed direct GFX hash={gh:#018x} name={name} occ={target_occurrence} cnt={capture_count} mesh={gfx_mesh}"
            ));
        }
        if by_prog_hash.is_empty() && by_gfx_prog_hash.is_empty() {
            return None;
        }
        GFX_MESH_CAPTURE.store(gfx_mesh, Ordering::Release);
        CAPTURE_ACTIVE.store(true, Ordering::Release);
        Some(CaptureConfig {
            out_dir,
            target_occurrence,
            capture_count,
            after_settle_sec,
            skip_uav_tex_pre,
            by_prog_hash,
            by_gfx_prog_hash,
            capture_bindless_pool0,
            selective_pool0_enabled,
            foliage_ms_opt_in,
            exit_when_done,
        })
    });
    let _ = cfg;
}

#[derive(Clone, Copy)]
struct CapturedDesc {
    is_uav: bool,
    res_raw: usize,
    res_gen: u64,
    srv_desc: Option<D3D12_SHADER_RESOURCE_VIEW_DESC>,
    uav_desc: Option<D3D12_UNORDERED_ACCESS_VIEW_DESC>,
}

static NEXT_RES_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static LIVE_RES_GEN: OnceLock<RwLock<FxHashMap<usize, u64>>> = OnceLock::new();
static CPU_HANDLE_META: OnceLock<RwLock<FxHashMap<usize, CapturedDesc>>> = OnceLock::new();
static GPU_SLOT_META: OnceLock<RwLock<FxHashMap<u32, CapturedDesc>>> = OnceLock::new();
static SAMPLER_META: OnceLock<RwLock<FxHashMap<u32, D3D12_SAMPLER_DESC>>> = OnceLock::new();
static TEX_LAYOUT_META: OnceLock<RwLock<FxHashMap<usize, D3D12_BARRIER_LAYOUT>>> = OnceLock::new();
static PENDING_CAPTURES: OnceLock<Mutex<Vec<PendingCapture>>> = OnceLock::new();

fn live_res_gen() -> &'static RwLock<FxHashMap<usize, u64>> {
    LIVE_RES_GEN.get_or_init(|| RwLock::new(FxHashMap::default()))
}
fn ensure_live_res_gen(res_raw: usize) -> u64 {
    if res_raw == 0 {
        return 0;
    }
    if let Some(&g) = live_res_gen().read().get(&res_raw) {
        return g;
    }
    let mut map = live_res_gen().write();
    *map.entry(res_raw)
        .or_insert_with(|| NEXT_RES_GEN.fetch_add(1, Ordering::Relaxed))
}
fn cpu_meta() -> &'static RwLock<FxHashMap<usize, CapturedDesc>> {
    CPU_HANDLE_META.get_or_init(|| RwLock::new(FxHashMap::default()))
}
fn gpu_meta() -> &'static RwLock<FxHashMap<u32, CapturedDesc>> {
    GPU_SLOT_META.get_or_init(|| RwLock::new(FxHashMap::default()))
}
fn samp_meta() -> &'static RwLock<FxHashMap<u32, D3D12_SAMPLER_DESC>> {
    SAMPLER_META.get_or_init(|| RwLock::new(FxHashMap::default()))
}
fn tex_layouts() -> &'static RwLock<FxHashMap<usize, D3D12_BARRIER_LAYOUT>> {
    TEX_LAYOUT_META.get_or_init(|| RwLock::new(FxHashMap::default()))
}
fn pending_list() -> &'static Mutex<Vec<PendingCapture>> {
    PENDING_CAPTURES.get_or_init(|| Mutex::new(Vec::new()))
}

#[inline]
pub fn note_srv_cpu(cpu_ptr: usize, res_raw: usize, desc: Option<&D3D12_SHADER_RESOURCE_VIEW_DESC>) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) || cpu_ptr == 0 {
        return;
    }
    let res_gen = ensure_live_res_gen(res_raw);
    cpu_meta().write().insert(
        cpu_ptr,
        CapturedDesc {
            is_uav: false,
            res_raw,
            res_gen,
            srv_desc: desc.copied(),
            uav_desc: None,
        },
    );
}

#[inline]
pub fn note_uav_cpu(cpu_ptr: usize, res_raw: usize, desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) || cpu_ptr == 0 {
        return;
    }
    let res_gen = ensure_live_res_gen(res_raw);
    cpu_meta().write().insert(
        cpu_ptr,
        CapturedDesc {
            is_uav: true,
            res_raw,
            res_gen,
            srv_desc: None,
            uav_desc: desc.copied(),
        },
    );
}

#[inline]
pub fn note_srv_gpu_direct(
    gpu_slot: u32,
    res_raw: usize,
    desc: Option<&D3D12_SHADER_RESOURCE_VIEW_DESC>,
) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let res_gen = ensure_live_res_gen(res_raw);
    gpu_meta().write().insert(
        gpu_slot,
        CapturedDesc {
            is_uav: false,
            res_raw,
            res_gen,
            srv_desc: desc.copied(),
            uav_desc: None,
        },
    );
}

#[inline]
pub fn note_uav_gpu_direct(
    gpu_slot: u32,
    res_raw: usize,
    desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let res_gen = ensure_live_res_gen(res_raw);
    gpu_meta().write().insert(
        gpu_slot,
        CapturedDesc {
            is_uav: true,
            res_raw,
            res_gen,
            srv_desc: None,
            uav_desc: desc.copied(),
        },
    );
}

#[inline]
pub fn note_desc_mirror(src_cpu_ptr: usize, dst_gpu_slot: u32) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let meta_opt = cpu_meta().read().get(&src_cpu_ptr).copied();
    let mut gm = gpu_meta().write();
    if let Some(m) = meta_opt {
        gm.insert(dst_gpu_slot, m);
    } else {
        gm.remove(&dst_gpu_slot);
    }
}

#[inline]
pub fn note_sampler(slot: u32, desc: &D3D12_SAMPLER_DESC) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    samp_meta().write().insert(slot, *desc);
}

#[derive(Clone, Copy)]
struct CapturedRtView {
    res_raw: usize,
    res_gen: u64,
    fmt: u32,
    mip_slice: u32,
    first_slice: u32,
}

fn rtv_meta() -> &'static RwLock<FxHashMap<usize, CapturedRtView>> {
    static M: OnceLock<RwLock<FxHashMap<usize, CapturedRtView>>> = OnceLock::new();
    M.get_or_init(|| RwLock::new(FxHashMap::default()))
}

fn dsv_meta() -> &'static RwLock<FxHashMap<usize, CapturedRtView>> {
    static M: OnceLock<RwLock<FxHashMap<usize, CapturedRtView>>> = OnceLock::new();
    M.get_or_init(|| RwLock::new(FxHashMap::default()))
}

#[inline]
pub fn note_rtv_created(
    cpu_handle: usize,
    res_raw: usize,
    desc: Option<D3D12_RENDER_TARGET_VIEW_DESC>,
) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) || cpu_handle == 0 || res_raw == 0 {
        return;
    }
    let res_gen = ensure_live_res_gen(res_raw);
    let (fmt, mip_slice, first_slice) = if let Some(d) = desc {
        let (ms, fs) = match d.ViewDimension {
            D3D12_RTV_DIMENSION_TEXTURE2DARRAY => unsafe {
                (d.Anonymous.Texture2DArray.MipSlice, d.Anonymous.Texture2DArray.FirstArraySlice)
            },
            D3D12_RTV_DIMENSION_TEXTURE3D => unsafe {
                (d.Anonymous.Texture3D.MipSlice, d.Anonymous.Texture3D.FirstWSlice)
            },
            D3D12_RTV_DIMENSION_TEXTURE2D => unsafe { (d.Anonymous.Texture2D.MipSlice, 0) },
            _ => (0, 0),
        };
        (d.Format.0 as u32, ms, fs)
    } else {
        (0, 0, 0)
    };
    rtv_meta().write().insert(
        cpu_handle,
        CapturedRtView { res_raw, res_gen, fmt, mip_slice, first_slice },
    );
}

#[inline]
pub fn note_dsv_created(
    cpu_handle: usize,
    res_raw: usize,
    desc: Option<D3D12_DEPTH_STENCIL_VIEW_DESC>,
) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) || cpu_handle == 0 || res_raw == 0 {
        return;
    }
    let res_gen = ensure_live_res_gen(res_raw);
    let (fmt, mip_slice, first_slice) = if let Some(d) = desc {
        let (ms, fs) = match d.ViewDimension {
            D3D12_DSV_DIMENSION_TEXTURE2DARRAY => unsafe {
                (d.Anonymous.Texture2DArray.MipSlice, d.Anonymous.Texture2DArray.FirstArraySlice)
            },
            D3D12_DSV_DIMENSION_TEXTURE2D => unsafe { (d.Anonymous.Texture2D.MipSlice, 0) },
            _ => (0, 0),
        };
        (d.Format.0 as u32, ms, fs)
    } else {
        (0, 0, 0)
    };
    dsv_meta().write().insert(
        cpu_handle,
        CapturedRtView { res_raw, res_gen, fmt, mip_slice, first_slice },
    );
}

#[inline]
pub fn note_tex_barrier(res_raw: usize, layout_after: D3D12_BARRIER_LAYOUT) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed)
        || res_raw == 0
        || layout_after == D3D12_BARRIER_LAYOUT_UNDEFINED
    {
        return;
    }
    tex_layouts().write().insert(res_raw, layout_after);
}

#[inline]
pub fn on_resource_retired(res_raw: usize) {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) || res_raw == 0 {
        return;
    }
    live_res_gen().write().remove(&res_raw);
    tex_layouts().write().remove(&res_raw);
}

#[inline]
fn tex_plane_count(res_fmt: u32) -> u32 {
    match res_fmt {
        // R32G8X24_TYPELESS..X32_TYPELESS_G8X24_UINT, R24G8_TYPELESS..X24_TYPELESS_G8_UINT
        19..=22 | 44..=47 => 2,
        _ => 1,
    }
}

pub struct EiCaptureArgs<'a> {
    pub arg_res: &'a ID3D12Resource,
    pub arg_off: u64,
    pub max_cnt: u32,
    pub stride: u32,
    pub cnt_res: Option<&'a ID3D12Resource>,
    pub cnt_off: u64,
}

struct CapturedSlotWork {
    heap_slot: u32,
    res_id: u32,
    is_uav: bool,
    res: ID3D12Resource,
    res_dim: u32,
    res_fmt: u32,
    view_dim: u32,
    view_fmt: u32,
    width: u64,
    height: u32,
    depth_or_array: u16,
    mip_levels: u16,
    first_elem: u64,
    num_elems: u32,
    stride: u32,
    raw_flags: u32,
    mip_slice: u32,
    first_slice: u32,
    plane_slice: u32,
    srv_swizzle: u32,
    row_pitch: u32,
    slice_pitch: u32,
    src_byte_offset: u64,
    copy_bytes: u64,
    res_flags: D3D12_RESOURCE_FLAGS,
    prior_layout: D3D12_BARRIER_LAYOUT,
    pre_rb: Option<ID3D12Resource>,
    post_rb: Option<ID3D12Resource>,
}

struct CapturedRtvWork {
    rtv_idx: u32,
    res: ID3D12Resource,
    res_fmt: u32,
    view_fmt: u32,
    width: u32,
    height: u32,
    mip_slice: u32,
    row_pitch: u32,
    copy_bytes: u64,
    res_flags: D3D12_RESOURCE_FLAGS,
    prior_layout: D3D12_BARRIER_LAYOUT,
    pre_rb: ID3D12Resource,
    post_rb: ID3D12Resource,
}

struct CapturedDsvWork {
    res: ID3D12Resource,
    res_fmt: u32,
    view_fmt: u32,
    width: u32,
    height: u32,
    mip_slice: u32,
    row_pitch: u32,
    copy_bytes: u64,
    n_planes: u32,
    res_flags: D3D12_RESOURCE_FLAGS,
    prior_layout: D3D12_BARRIER_LAYOUT,
    pre_rb: ID3D12Resource,
}

pub struct PendingCapture {
    key_hex: String,
    name: String,
    out_dir: PathBuf,
    occ: u32,
    wave: u32,
    queue_kind: u8,
    submitted_frame: u64,
    is_gfx: bool,
    vs_key_hex: String,
    has_rect_gs: bool,
    viewport: [f32; 6],
    rtvs: Vec<CapturedRtvWork>,
    dsv: Option<CapturedDsvWork>,
    is_indirect: bool,
    dispatch_xyz: [u32; 3],
    ei_arg_off: u64,
    ei_max_cnt: u32,
    ei_stride: u32,
    ei_arg_rb: Option<(ID3D12Resource, usize)>,
    ei_cnt_rb: Option<ID3D12Resource>,
    root_words: [u32; 36],
    root_srv_slots: [u8; crate::g6pr::G6PR_MAX_ROOT_SRVS],
    slots: Vec<CapturedSlotWork>,
    samplers: Vec<(u32, D3D12_SAMPLER_DESC)>,
    selective_pool0_profile: Option<diag_capture_inputs::SelectivePool0Profile>,
    pre_pool0_issues: Vec<diag_capture_inputs::CaptureInputError>,
}
unsafe impl Send for PendingCapture {}

fn extract_srv_tex_view(sd: &D3D12_SHADER_RESOURCE_VIEW_DESC) -> (u32, u32, u32, u32, u32) {
    let vd = sd.ViewDimension.0 as u32;
    let vf = sd.Format.0 as u32;
    match sd.ViewDimension {
        D3D12_SRV_DIMENSION_TEXTURE1D => {
            let t = unsafe { sd.Anonymous.Texture1D };
            (vd, vf, t.MostDetailedMip, 0, 0)
        }
        D3D12_SRV_DIMENSION_TEXTURE1DARRAY => {
            let t = unsafe { sd.Anonymous.Texture1DArray };
            (vd, vf, t.MostDetailedMip, t.FirstArraySlice, 0)
        }
        D3D12_SRV_DIMENSION_TEXTURE2D => {
            let t = unsafe { sd.Anonymous.Texture2D };
            (vd, vf, t.MostDetailedMip, 0, t.PlaneSlice)
        }
        D3D12_SRV_DIMENSION_TEXTURE2DARRAY => {
            let t = unsafe { sd.Anonymous.Texture2DArray };
            (vd, vf, t.MostDetailedMip, t.FirstArraySlice, t.PlaneSlice)
        }
        D3D12_SRV_DIMENSION_TEXTURE2DMS => (vd, vf, 0, 0, 0),
        D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY => {
            let t = unsafe { sd.Anonymous.Texture2DMSArray };
            (vd, vf, 0, t.FirstArraySlice, 0)
        }
        D3D12_SRV_DIMENSION_TEXTURE3D => {
            let t = unsafe { sd.Anonymous.Texture3D };
            (vd, vf, t.MostDetailedMip, 0, 0)
        }
        D3D12_SRV_DIMENSION_TEXTURECUBE => {
            let t = unsafe { sd.Anonymous.TextureCube };
            (vd, vf, t.MostDetailedMip, 0, 0)
        }
        D3D12_SRV_DIMENSION_TEXTURECUBEARRAY => {
            let t = unsafe { sd.Anonymous.TextureCubeArray };
            (vd, vf, t.MostDetailedMip, t.First2DArrayFace, 0)
        }
        _ => (vd, vf, 0, 0, 0),
    }
}

/// Zero-stall CPU-visible slice read for buffers residing inside unified persistent-mapped `BIG0`.
/// Returns `None` for non-BIG0 (`DEFAULT` VRAM) buffers so capture never stalls the GPU or calls
/// `Map()` on a `DEFAULT` heap resource.
fn try_read_big0_cpu_slice(res_raw: usize, src_byte_offset: u64, copy_bytes: u64) -> Option<Vec<u8>> {
    const MAX_TABLE_CPU_PEEK: u64 = 16 * 1024 * 1024;
    if copy_bytes == 0 || copy_bytes > MAX_TABLE_CPU_PEEK {
        return None;
    }
    let b0 = crate::big0::state()?;
    let rel_off = diag_capture_inputs::resolve_big0_cpu_offset(
        res_raw,
        b0.gpu_res_raw,
        b0.gpu_res_mod4_raw,
        b0.gpu_res_mod8_raw,
        b0.gpu_total_sz,
        src_byte_offset,
        copy_bytes,
    )?;
    let cpu_addr = b0.big0_vbase.checked_add(rel_off)?;
    let mut out = vec![0u8; copy_bytes as usize];
    unsafe {
        ptr::copy_nonoverlapping(cpu_addr as *const u8, out.as_mut_ptr(), out.len());
    }
    Some(out)
}

fn slot_work_to_meta(s: &CapturedSlotWork) -> diag_capture_inputs::SlotDescriptorMeta {
    diag_capture_inputs::SlotDescriptorMeta {
        heap_slot: s.heap_slot,
        live: true,
        is_uav: s.is_uav,
        res_dim: s.res_dim,
        res_fmt: s.res_fmt,
        view_dim: s.view_dim,
        view_fmt: s.view_fmt,
        width: s.width,
        height: s.height,
        depth_or_array: s.depth_or_array,
        mip_levels: s.mip_levels,
        first_elem: s.first_elem,
        num_elems: s.num_elems,
        stride: s.stride,
        raw_flags: s.raw_flags,
        mip_slice: s.mip_slice,
        first_slice: s.first_slice,
        plane_slice: s.plane_slice,
        row_pitch: s.row_pitch,
        slice_pitch: s.slice_pitch,
        copy_bytes: s.copy_bytes,
    }
}

fn inspect_live_slot_meta(
    dev: &ID3D12Device,
    heap_slot: u32,
    gm: &FxHashMap<u32, CapturedDesc>,
    live: &FxHashMap<usize, u64>,
) -> Option<diag_capture_inputs::SlotDescriptorMeta> {
    let &desc = gm.get(&heap_slot)?;
    if desc.res_raw == 0 {
        return None;
    }
    let is_live = live.get(&desc.res_raw) == Some(&desc.res_gen);
    if !is_live {
        return Some(diag_capture_inputs::SlotDescriptorMeta {
            heap_slot,
            live: false,
            is_uav: desc.is_uav,
            res_dim: 3,
            res_fmt: 0,
            view_dim: 0,
            view_fmt: 0,
            width: 0,
            height: 0,
            depth_or_array: 0,
            mip_levels: 0,
            first_elem: 0,
            num_elems: 0,
            stride: 0,
            raw_flags: 0,
            mip_slice: 0,
            first_slice: 0,
            plane_slice: 0,
            row_pitch: 0,
            slice_pitch: 0,
            copy_bytes: 0,
        });
    }
    let res_ptr = desc.res_raw as *mut std::ffi::c_void;
    let res_ref = unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }?;
    let rdesc = unsafe { res_ref.GetDesc() };
    let res_dim = rdesc.Dimension.0 as u32;
    if res_dim == 1 {
        let (vd, vf, fe, ne, st, rf, is_raw) = if desc.is_uav {
            if let Some(ud) = desc.uav_desc {
                let b = unsafe { ud.Anonymous.Buffer };
                let ir = (b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0) != 0;
                (
                    ud.ViewDimension.0 as u32,
                    ud.Format.0 as u32,
                    b.FirstElement,
                    b.NumElements,
                    b.StructureByteStride,
                    b.Flags.0 as u32,
                    ir,
                )
            } else {
                (1, 0, 0, (rdesc.Width / 4) as u32, 0, 1, true)
            }
        } else if let Some(sd) = desc.srv_desc {
            let b = unsafe { sd.Anonymous.Buffer };
            let ir = (b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0) != 0;
            (
                sd.ViewDimension.0 as u32,
                sd.Format.0 as u32,
                b.FirstElement,
                b.NumElements,
                b.StructureByteStride,
                b.Flags.0 as u32,
                ir,
            )
        } else {
            (1, 0, 0, (rdesc.Width / 4) as u32, 0, 1, true)
        };
        let eb = buf_elem_bytes(vf, st, is_raw);
        let off = fe.saturating_mul(eb).min(rdesc.Width);
        let len = u64::from(ne.max(1))
            .saturating_mul(eb)
            .min(rdesc.Width.saturating_sub(off))
            .min(diag_capture_inputs::MAX_BUFFER_CAPTURE_BYTES);
        Some(diag_capture_inputs::SlotDescriptorMeta {
            heap_slot,
            live: true,
            is_uav: desc.is_uav,
            res_dim: 1,
            res_fmt: rdesc.Format.0 as u32,
            view_dim: vd,
            view_fmt: vf,
            width: len,
            height: 1,
            depth_or_array: 1,
            mip_levels: 1,
            first_elem: 0,
            num_elems: (len / eb).max(1) as u32,
            stride: st,
            raw_flags: rf,
            mip_slice: 0,
            first_slice: 0,
            plane_slice: 0,
            row_pitch: len as u32,
            slice_pitch: len as u32,
            copy_bytes: len,
        })
    } else {
        let (vd, vf, ms, fs, ps) = if desc.is_uav {
            if let Some(ud) = desc.uav_desc {
                match ud.ViewDimension {
                    D3D12_UAV_DIMENSION_TEXTURE3D => {
                        let t = unsafe { ud.Anonymous.Texture3D };
                        (ud.ViewDimension.0 as u32, ud.Format.0 as u32, t.MipSlice, t.FirstWSlice, 0)
                    }
                    _ => {
                        let t = unsafe { ud.Anonymous.Texture2D };
                        (ud.ViewDimension.0 as u32, ud.Format.0 as u32, t.MipSlice, 0, t.PlaneSlice)
                    }
                }
            } else {
                (4, rdesc.Format.0 as u32, 0, 0, 0)
            }
        } else if let Some(ref sd) = desc.srv_desc {
            extract_srv_tex_view(sd)
        } else {
            (4, rdesc.Format.0 as u32, 0, 0, 0)
        };
        let n_sub = if res_dim == 4 {
            u32::from(rdesc.MipLevels.max(1))
        } else {
            u32::from(rdesc.MipLevels.max(1))
                * u32::from(rdesc.DepthOrArraySize.max(1))
                * tex_plane_count(rdesc.Format.0 as u32)
        };
        let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_sub as usize];
        let mut num_rows = vec![0u32; n_sub as usize];
        let mut total_bytes = 0u64;
        unsafe {
            dev.GetCopyableFootprints(
                &rdesc,
                0,
                n_sub,
                0,
                Some(fps.as_mut_ptr()),
                Some(num_rows.as_mut_ptr()),
                None,
                Some(&mut total_bytes),
            );
        }
        let rp = fps.first().map_or(0, |f| f.Footprint.RowPitch);
        let sp = rp.saturating_mul(num_rows.first().copied().unwrap_or(0));
        Some(diag_capture_inputs::SlotDescriptorMeta {
            heap_slot,
            live: true,
            is_uav: desc.is_uav,
            res_dim,
            res_fmt: rdesc.Format.0 as u32,
            view_dim: vd,
            view_fmt: vf,
            width: rdesc.Width,
            height: rdesc.Height,
            depth_or_array: rdesc.DepthOrArraySize,
            mip_levels: rdesc.MipLevels.max(1),
            first_elem: 0,
            num_elems: 0,
            stride: 0,
            raw_flags: 0,
            mip_slice: ms,
            first_slice: fs,
            plane_slice: ps,
            row_pitch: rp,
            slice_pitch: sp,
            copy_bytes: total_bytes,
        })
    }
}

fn try_read_table_buf_cpu(
    table0_base: u32,
    rel: u32,
    label: &str,
    gm: &FxHashMap<u32, CapturedDesc>,
    live: &FxHashMap<usize, u64>,
) -> Result<Vec<u8>, diag_capture_inputs::CaptureInputError> {
    let slot = table0_base.saturating_add(rel);
    let Some(&desc) = gm.get(&slot) else {
        return Err(diag_capture_inputs::CaptureInputError::new(
            "missing_table_buffer",
            format!("table0+{rel} ({label}, heap_slot={slot}) not present in GPU descriptor meta"),
        ));
    };
    if desc.res_raw == 0 || live.get(&desc.res_raw) != Some(&desc.res_gen) {
        return Err(diag_capture_inputs::CaptureInputError::new(
            "stale_table_buffer",
            format!("table0+{rel} ({label}, heap_slot={slot}) resource retired/stale"),
        ));
    }
    if desc.is_uav {
        return Err(diag_capture_inputs::CaptureInputError::new(
            "invalid_slot_resource_kind",
            format!("table0+{rel} ({label}, heap_slot={slot}) expected SRV buffer, got UAV"),
        ));
    }
    let res_ptr = desc.res_raw as *mut std::ffi::c_void;
    let Some(res_ref) = (unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }) else {
        return Err(diag_capture_inputs::CaptureInputError::new(
            "stale_table_buffer",
            format!("table0+{rel} ({label}, heap_slot={slot}) null COM resource"),
        ));
    };
    let rdesc = unsafe { res_ref.GetDesc() };
    if rdesc.Dimension.0 as u32 != 1 {
        return Err(diag_capture_inputs::CaptureInputError::new(
            "invalid_slot_resource_kind",
            format!(
                "table0+{rel} ({label}, heap_slot={slot}) expected buffer (res_dim=1), got res_dim={}",
                rdesc.Dimension.0
            ),
        ));
    }
    let (vf, fe, ne, st, is_raw) = if let Some(sd) = desc.srv_desc {
        let b = unsafe { sd.Anonymous.Buffer };
        let ir = (b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0) != 0;
        (sd.Format.0 as u32, b.FirstElement, b.NumElements, b.StructureByteStride, ir)
    } else {
        (0, 0, (rdesc.Width / 4) as u32, 0, true)
    };
    let eb = buf_elem_bytes(vf, st, is_raw);
    let off = fe.saturating_mul(eb).min(rdesc.Width);
    let len = u64::from(ne.max(1))
        .saturating_mul(eb)
        .min(rdesc.Width.saturating_sub(off))
        .min(diag_capture_inputs::MAX_BUFFER_CAPTURE_BYTES);
    try_read_big0_cpu_slice(desc.res_raw, off, len).ok_or_else(|| {
        diag_capture_inputs::CaptureInputError::new(
            "unreadable_default_table_buffer",
            format!(
                "table0+{rel} ({label}, heap_slot={slot}, {len} B) is not in CPU-mapped BIG0 (likely DEFAULT VRAM); refusing mid-frame GPU stall or full-heap pool0 dump — pass explicit GTA6_CAPTURE_POOL0_SLOTS after discovery capture"
            ),
        )
    })
}

fn create_readback_buf(dev: &ID3D12Device, bytes: u64) -> Option<ID3D12Resource> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_READBACK,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
        MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
    };
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: bytes.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        dev.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &rd,
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut out,
        )
        .ok()?;
    }
    out
}

fn buf_elem_bytes(fmt: u32, stride: u32, is_raw: bool) -> u64 {
    if is_raw {
        return 4;
    }
    if stride > 0 {
        return u64::from(stride);
    }
    match fmt {
        2 | 3 | 4 => 16,
        5..=8 => 12,
        9..=18 => 8,
        23..=43 | 87 | 91 => 4,
        48..=59 => 2,
        60..=65 => 1,
        _ => 4,
    }
}

/// Returns a strictly spec-compliant `(Sync, Access)` pair for a texture `D3D12_BARRIER_LAYOUT`.
/// Never emits `D3D12_BARRIER_ACCESS_COMMON` on non-COMMON layouts, nor Direct-only sync/access
/// bits on Compute command lists (`on_compute_cl == true`).
fn sync_access_for_tex_layout(
    layout: D3D12_BARRIER_LAYOUT,
    res_flags: D3D12_RESOURCE_FLAGS,
    on_compute_cl: bool,
) -> (D3D12_BARRIER_SYNC, D3D12_BARRIER_ACCESS) {
    let allow_rt = (res_flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0) != 0;
    let allow_uav = (res_flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0) != 0;
    let allow_ds = (res_flags.0 & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL.0) != 0;
    let deny_srv = (res_flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0) != 0;
    let shading_sync = if on_compute_cl {
        D3D12_BARRIER_SYNC_COMPUTE_SHADING
    } else {
        D3D12_BARRIER_SYNC_ALL_SHADING
    };
    match layout {
        D3D12_BARRIER_LAYOUT_COMMON
        | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COMMON
        | D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COMMON
        | D3D12_BARRIER_LAYOUT_PRESENT => (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_ACCESS_COMMON),
        D3D12_BARRIER_LAYOUT_GENERIC_READ
        | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_GENERIC_READ
        | D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_GENERIC_READ => {
            if !deny_srv {
                (
                    D3D12_BARRIER_SYNC(shading_sync.0 | D3D12_BARRIER_SYNC_COPY.0),
                    D3D12_BARRIER_ACCESS(
                        D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0
                            | D3D12_BARRIER_ACCESS_COPY_SOURCE.0,
                    ),
                )
            } else {
                (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE)
            }
        }
        D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS
        | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_UNORDERED_ACCESS
        | D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_UNORDERED_ACCESS
            if allow_uav =>
        {
            (shading_sync, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS)
        }
        D3D12_BARRIER_LAYOUT_SHADER_RESOURCE
        | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_SHADER_RESOURCE
        | D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_SHADER_RESOURCE
            if !deny_srv =>
        {
            (shading_sync, D3D12_BARRIER_ACCESS_SHADER_RESOURCE)
        }
        D3D12_BARRIER_LAYOUT_RENDER_TARGET if allow_rt && !on_compute_cl => (
            D3D12_BARRIER_SYNC_RENDER_TARGET,
            D3D12_BARRIER_ACCESS_RENDER_TARGET,
        ),
        D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE if allow_ds && !on_compute_cl => (
            D3D12_BARRIER_SYNC_DEPTH_STENCIL,
            D3D12_BARRIER_ACCESS(
                D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0
                    | D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0,
            ),
        ),
        D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ if allow_ds && !on_compute_cl => (
            D3D12_BARRIER_SYNC_DEPTH_STENCIL,
            D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ,
        ),
        D3D12_BARRIER_LAYOUT_COPY_SOURCE
        | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_SOURCE
        | D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_SOURCE => {
            (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE)
        }
        D3D12_BARRIER_LAYOUT_COPY_DEST
        | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST
        | D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_DEST => {
            (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_DEST)
        }
        D3D12_BARRIER_LAYOUT_RESOLVE_SOURCE if !on_compute_cl => (
            D3D12_BARRIER_SYNC_RESOLVE,
            D3D12_BARRIER_ACCESS_RESOLVE_SOURCE,
        ),
        D3D12_BARRIER_LAYOUT_RESOLVE_DEST if !on_compute_cl => (
            D3D12_BARRIER_SYNC_RESOLVE,
            D3D12_BARRIER_ACCESS_RESOLVE_DEST,
        ),
        D3D12_BARRIER_LAYOUT_SHADING_RATE_SOURCE if !on_compute_cl => (
            D3D12_BARRIER_SYNC_ALL_SHADING,
            D3D12_BARRIER_ACCESS_SHADING_RATE_SOURCE,
        ),
        _ => (D3D12_BARRIER_SYNC_NONE, D3D12_BARRIER_ACCESS_NO_ACCESS),
    }
}

fn is_already_copy_source_layout(lay: D3D12_BARRIER_LAYOUT) -> bool {
    matches!(
        lay,
        D3D12_BARRIER_LAYOUT_COPY_SOURCE
            | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_SOURCE
            | D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_SOURCE
    )
}

fn emit_copy_barriers(
    cl7: &ID3D12GraphicsCommandList7,
    queue_kind: u8,
    slots: &[CapturedSlotWork],
    only_uavs: bool,
    to_copy_source: bool,
) {
    let on_compute_cl = queue_kind == 2;
    // D3D12 Enhanced Barriers prohibit `ACCESS_COMMON` in GLOBAL barriers; use explicit legal
    // buffer/compute access bits valid on both Direct and Compute command lists.
    let buf_access = D3D12_BARRIER_ACCESS(
        D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0
            | D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0
            | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0
            | D3D12_BARRIER_ACCESS_INDIRECT_ARGUMENT.0
            | D3D12_BARRIER_ACCESS_COPY_DEST.0
            | D3D12_BARRIER_ACCESS_COPY_SOURCE.0,
    );
    let glob = D3D12_GLOBAL_BARRIER {
        SyncBefore: if to_copy_source {
            D3D12_BARRIER_SYNC_ALL
        } else {
            D3D12_BARRIER_SYNC_COPY
        },
        SyncAfter: if to_copy_source {
            D3D12_BARRIER_SYNC_COPY
        } else {
            D3D12_BARRIER_SYNC_ALL
        },
        AccessBefore: if to_copy_source {
            buf_access
        } else {
            D3D12_BARRIER_ACCESS_COPY_SOURCE
        },
        AccessAfter: if to_copy_source {
            D3D12_BARRIER_ACCESS_COPY_SOURCE
        } else {
            buf_access
        },
    };
    let copy_src_lay = if on_compute_cl {
        D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_COPY_SOURCE
    } else {
        D3D12_BARRIER_LAYOUT_COPY_SOURCE
    };
    let mut tex_bars: Vec<D3D12_TEXTURE_BARRIER> = Vec::new();
    let mut seen_res: BTreeSet<usize> = BTreeSet::new();
    for s in slots {
        if only_uavs && !s.is_uav {
            continue;
        }
        if !only_uavs && s.pre_rb.is_none() {
            continue;
        }
        if s.res_dim == 1 {
            continue;
        }
        if is_already_copy_source_layout(s.prior_layout) {
            continue;
        }
        let raw = s.res.as_raw() as usize;
        if !seen_res.insert(raw) {
            continue;
        }
        let (prior_sync, prior_acc) =
            sync_access_for_tex_layout(s.prior_layout, s.res_flags, on_compute_cl);
        let (lb, la, sb, sa, ab, aa) = if to_copy_source {
            (
                s.prior_layout,
                copy_src_lay,
                prior_sync,
                D3D12_BARRIER_SYNC_COPY,
                prior_acc,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            )
        } else {
            (
                copy_src_lay,
                s.prior_layout,
                D3D12_BARRIER_SYNC_COPY,
                prior_sync,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                prior_acc,
            )
        };
        tex_bars.push(D3D12_TEXTURE_BARRIER {
            SyncBefore: sb,
            SyncAfter: sa,
            AccessBefore: ab,
            AccessAfter: aa,
            LayoutBefore: lb,
            LayoutAfter: la,
            pResource: std::mem::ManuallyDrop::new(Some(s.res.clone())),
            Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                IndexOrFirstMipLevel: 0xFFFF_FFFF,
                NumMipLevels: 0,
                FirstArraySlice: 0,
                NumArraySlices: 0,
                FirstPlane: 0,
                NumPlanes: 0,
            },
            Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
        });
    }
    let mut groups = vec![D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_GLOBAL,
        NumBarriers: 1,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pGlobalBarriers: &glob,
        },
    }];
    if !tex_bars.is_empty() {
        groups.push(D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: tex_bars.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pTextureBarriers: tex_bars.as_ptr(),
            },
        });
    }
    unsafe { cl7.Barrier(&groups) };
    for tb in tex_bars {
        drop(std::mem::ManuallyDrop::into_inner(tb.pResource));
    }
}

fn copy_slot_to_rb(
    dev: &ID3D12Device,
    cl: &ID3D12GraphicsCommandList,
    s: &CapturedSlotWork,
    rb: &ID3D12Resource,
) {
    if s.res_dim == 1 {
        unsafe {
            cl.CopyBufferRegion(rb, 0, &s.res, s.src_byte_offset, s.copy_bytes);
        }
    } else {
        let rdesc = unsafe { s.res.GetDesc() };
        let (first_sub, n_sub) = if s.is_uav && s.mip_levels == 1 {
            (s.mip_slice, 1u32)
        } else if s.res_dim == 4 {
            (0u32, u32::from(s.mip_levels.max(1)))
        } else {
            (
                0u32,
                u32::from(s.mip_levels.max(1))
                    * u32::from(s.depth_or_array.max(1))
                    * tex_plane_count(s.res_fmt),
            )
        };
        let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_sub as usize];
        unsafe {
            dev.GetCopyableFootprints(
                &rdesc,
                first_sub,
                n_sub,
                0,
                Some(fps.as_mut_ptr()),
                None,
                None,
                None,
            );
        }
        for i in 0..n_sub as usize {
            let dst = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fps[i] },
            };
            let src = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(s.res.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: first_sub + (i as u32),
                },
            };
            unsafe { cl.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
            drop(std::mem::ManuallyDrop::into_inner(dst.pResource));
            drop(std::mem::ManuallyDrop::into_inner(src.pResource));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn before_compute_dispatch(
    cl: &ID3D12GraphicsCommandList,
    cl7: Option<&ID3D12GraphicsCommandList7>,
    queue_kind: u8,
    comp_prog_hash: u64,
    root_words: &[u32; 36],
    root_srv_slots: &[u8; crate::g6pr::G6PR_MAX_ROOT_SRVS],
    table_counts: &[u32; 4],
    dispatch_xyz: [u32; 3],
    ei: Option<EiCaptureArgs<'_>>,
) -> Option<PendingCapture> {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) || !present::world_anchor_reached() {
        return None;
    }
    let cfg = CONFIG.get()?.as_ref()?;
    if let Some(min_settle) = cfg.after_settle_sec {
        if !present::secs_since_teleport_settled().is_some_and(|s| s >= min_settle) {
            return None;
        }
    }
    let spec = cfg.by_prog_hash.get(&comp_prog_hash)?;
    if spec.captured.load(Ordering::Relaxed) {
        return None;
    }
    let occ = spec.occ_counter.fetch_add(1, Ordering::Relaxed) + 1;
    let end_occ = cfg
        .target_occurrence
        .saturating_add(cfg.capture_count)
        .saturating_sub(1);
    if occ == 1 {
        safety::log_line(&format!(
            "[SHADER_CAPTURE] First hit key={} name={} q={queue_kind} cl7={} indirect={} xyz={dispatch_xyz:?} occ_range={}..={}",
            &spec.key_hex[..12],
            spec.name,
            cl7.is_some(),
            ei.is_some(),
            cfg.target_occurrence,
            end_occ
        ));
    }
    if occ < cfg.target_occurrence || occ > end_occ {
        return None;
    }
    if occ >= end_occ && spec.captured.swap(true, Ordering::AcqRel) {
        return None;
    }
    let Some(cl7) = cl7 else {
        safety::log_line(&format!(
            "[SHADER_CAPTURE] WARN: cl7=None, cannot capture key={} q={queue_kind}",
            &spec.key_hex[..12]
        ));
        return None;
    };
    let g = device::gpu()?;

    // Collect target heap slots across table words 0..4
    let mut want_slots: BTreeSet<u32> = BTreeSet::new();
    for w in 0..4 {
        let base_bytes = root_words[w];
        if base_bytes == 0 && !spec.has_explicit_slots {
            continue;
        }
        let base_slot = base_bytes >> 5;
        if spec.has_explicit_slots {
            for &rel in &spec.explicit_slots[w] {
                want_slots.insert(base_slot.saturating_add(rel));
            }
        } else {
            let cnt = table_counts[w].min(256);
            for rel in 0..cnt {
                want_slots.insert(base_slot.saturating_add(rel));
            }
        }
    }
    let gm = gpu_meta().read();
    let live = live_res_gen().read();
    let tl = tex_layouts().read();

    let mut pre_pool0_issues: Vec<diag_capture_inputs::CaptureInputError> = Vec::new();
    let selective_active =
        cfg.selective_pool0_enabled && (spec.selective_pool0_profile.is_some() || !spec.explicit_pool0_slots.is_empty());
    if selective_active {
        let table0_base = root_words[0] >> 5;
        let mut reqs: Vec<diag_capture_inputs::Pool0SlotReq> = Vec::new();
        let mut profile_tag = "explicit_pool0";
        if let Some(prof) = spec.selective_pool0_profile {
            profile_tag = prof.as_str();
            if table0_base == 0 {
                pre_pool0_issues.push(diag_capture_inputs::CaptureInputError::new(
                    "missing_table0_base",
                    "root_words[0] (table0 base) is 0; cannot resolve selective pool0 slots",
                ));
            } else {
                match prof {
                    diag_capture_inputs::SelectivePool0Profile::CascadesSingleSlot => {
                        match try_read_table_buf_cpu(table0_base, 68, "cascades_params", &gm, &live) {
                            Ok(t68) => match diag_capture_inputs::resolve_cascades_pool0_from_table0_68(&t68) {
                                Ok(diag_capture_inputs::CascadesPool0Resolution::DisabledTypedNull) => {
                                    safety::log_line(&format!(
                                        "[SHADER_CAPTURE] SELECTIVE_POOL0 key={} profile={profile_tag} slot=0 (contact shadow disabled -> Typed NULL)",
                                        &spec.key_hex[..12]
                                    ));
                                }
                                Ok(diag_capture_inputs::CascadesPool0Resolution::SingleSlot(r)) => {
                                    reqs.push(r);
                                }
                                Err(e) => pre_pool0_issues.push(e),
                            },
                            Err(e) => pre_pool0_issues.push(e),
                        }
                    }
                    diag_capture_inputs::SelectivePool0Profile::SMaskAtlas => {
                        let r_cas = try_read_table_buf_cpu(table0_base, 0, "caster_table", &gm, &live);
                        let r_lgt = try_read_table_buf_cpu(table0_base, 27, "light_table", &gm, &live);
                        let r_prm = try_read_table_buf_cpu(table0_base, 178, "shadow_params", &gm, &live);
                        match (r_cas, r_lgt, r_prm) {
                            (Ok(cas), Ok(lgt), Ok(prm)) => {
                                match diag_capture_inputs::resolve_smask_pool0_from_tables(&cas, &lgt, &prm) {
                                    Ok(plan) => reqs.extend(plan.required_slots),
                                    Err(e) => pre_pool0_issues.push(e),
                                }
                            }
                            (a, b, c) => {
                                if let Err(e) = a {
                                    pre_pool0_issues.push(e);
                                }
                                if let Err(e) = b {
                                    pre_pool0_issues.push(e);
                                }
                                if let Err(e) = c {
                                    pre_pool0_issues.push(e);
                                }
                            }
                        }
                    }
                }
            }
        }
        // Only fall back to explicit allowlist if caller provided one (never full-heap scan!)
        if reqs.is_empty() && !spec.explicit_pool0_slots.is_empty() {
            reqs.extend(spec.explicit_pool0_slots.iter().cloned());
        }
        if !reqs.is_empty() {
            let report = diag_capture_inputs::filter_and_validate_pool0_requests(
                profile_tag,
                &reqs,
                |slot| inspect_live_slot_meta(&g.device, slot, &gm, &live),
            );
            for slot in &report.accepted_slots {
                want_slots.insert(*slot);
            }
            if !report.issues.is_empty() {
                for err in &report.issues {
                    safety::log_line(&format!(
                        "[SHADER_CAPTURE] SELECTIVE_POOL0 ISSUE key={} profile={profile_tag} {err}",
                        &spec.key_hex[..12]
                    ));
                }
                pre_pool0_issues.extend(report.issues);
            } else {
                safety::log_line(&format!(
                    "[SHADER_CAPTURE] SELECTIVE_POOL0 key={} profile={profile_tag} selected {} pool0 slot(s)",
                    &spec.key_hex[..12],
                    report.accepted_slots.len()
                ));
            }
        } else if !pre_pool0_issues.is_empty() {
            for err in &pre_pool0_issues {
                safety::log_line(&format!(
                    "[SHADER_CAPTURE] SELECTIVE_POOL0 ISSUE key={} profile={profile_tag} {err}",
                    &spec.key_hex[..12]
                ));
            }
        }
    } else if cfg.capture_bindless_pool0 {
        for &s in gm.keys() {
            if s < diag_capture_inputs::POOL0_SLOT_LIMIT {
                want_slots.insert(s);
            }
        }
    }

    // Pre-scan textures sharing the same live `ID3D12Resource` pointer so aliased multi-mip/SRV+UAV
    // views preserve the full underlying texture dimensions and mip chain.
    let mut tex_needs_full_chain: FxHashMap<usize, bool> = FxHashMap::default();
    let mut tex_first_mip: FxHashMap<usize, Option<u32>> = FxHashMap::default();
    for &heap_slot in &want_slots {
        let Some(&desc) = gm.get(&heap_slot) else { continue };
        if desc.res_raw == 0 || live.get(&desc.res_raw) != Some(&desc.res_gen) {
            continue;
        }
        if !desc.is_uav {
            tex_needs_full_chain.insert(desc.res_raw, true);
        } else {
            let ms = desc.uav_desc.map_or(0, |ud| match ud.ViewDimension {
                D3D12_UAV_DIMENSION_TEXTURE3D => unsafe { ud.Anonymous.Texture3D.MipSlice },
                _ => unsafe { ud.Anonymous.Texture2D.MipSlice },
            });
            let entry = tex_first_mip.entry(desc.res_raw).or_insert(Some(ms));
            if *entry != Some(ms) {
                tex_needs_full_chain.insert(desc.res_raw, true);
            }
        }
    }

    let mut next_res_id = 1u32;
    let mut tex_res_ids: FxHashMap<usize, u32> = FxHashMap::default();
    let mut buf_res_ids: FxHashMap<(usize, u64, u64), u32> = FxHashMap::default();

    let mut work: Vec<CapturedSlotWork> = Vec::new();
    for heap_slot in want_slots {
        let Some(&desc) = gm.get(&heap_slot) else { continue };
        if desc.res_raw == 0 || live.get(&desc.res_raw) != Some(&desc.res_gen) {
            continue;
        }
        let res_ptr = desc.res_raw as *mut std::ffi::c_void;
        let Some(res_ref) = (unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }) else {
            continue;
        };
        let res = res_ref.clone();
        let rdesc = unsafe { res.GetDesc() };
        let res_dim = rdesc.Dimension.0 as u32;

        let (
            view_dim,
            view_fmt,
            first_elem,
            num_elems,
            stride,
            raw_flags,
            mip_slice,
            first_slice,
            plane_slice,
            src_byte_offset,
            copy_bytes,
            row_pitch,
            slice_pitch,
        ) = if res_dim == 1 {
            // Buffer: clamp copy to the exact view slice (prevents dumping 256 MiB BIG0 for a 256 B CBV!)
            let (vd, vf, fe, ne, st, rf, is_raw) = if desc.is_uav {
                if let Some(ud) = desc.uav_desc {
                    let b = unsafe { ud.Anonymous.Buffer };
                    let ir = (b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0) != 0;
                    (
                        ud.ViewDimension.0 as u32,
                        ud.Format.0 as u32,
                        b.FirstElement,
                        b.NumElements,
                        b.StructureByteStride,
                        b.Flags.0 as u32,
                        ir,
                    )
                } else {
                    (1, 0, 0, (rdesc.Width / 4) as u32, 0, 1, true)
                }
            } else if let Some(sd) = desc.srv_desc {
                let b = unsafe { sd.Anonymous.Buffer };
                let ir = (b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0) != 0;
                (
                    sd.ViewDimension.0 as u32,
                    sd.Format.0 as u32,
                    b.FirstElement,
                    b.NumElements,
                    b.StructureByteStride,
                    b.Flags.0 as u32,
                    ir,
                )
            } else {
                (1, 0, 0, (rdesc.Width / 4) as u32, 0, 1, true)
            };
            let eb = buf_elem_bytes(vf, st, is_raw);
            let off = fe.saturating_mul(eb).min(rdesc.Width);
            let len = u64::from(ne.max(1))
                .saturating_mul(eb)
                .min(rdesc.Width.saturating_sub(off))
                .min(64 * 1024 * 1024); // safety cap 64 MiB
            if len == 0 {
                continue;
            }
            // Note: saved buffer starts at `src_byte_offset`, so replay uses `first_elem = 0`!
            (vd, vf, 0u64, (len / eb).max(1) as u32, st, rf, 0, 0, 0, off, len, len as u32, len as u32)
        } else {
            // Texture 1D / 2D / 3D
            let (vd, vf, ms, fs, ps) = if desc.is_uav {
                if let Some(ud) = desc.uav_desc {
                    match ud.ViewDimension {
                        D3D12_UAV_DIMENSION_TEXTURE3D => {
                            let t = unsafe { ud.Anonymous.Texture3D };
                            (ud.ViewDimension.0 as u32, ud.Format.0 as u32, t.MipSlice, t.FirstWSlice, 0)
                        }
                        _ => {
                            let t = unsafe { ud.Anonymous.Texture2D };
                            (ud.ViewDimension.0 as u32, ud.Format.0 as u32, t.MipSlice, 0, t.PlaneSlice)
                        }
                    }
                } else {
                    (4, rdesc.Format.0 as u32, 0, 0, 0)
                }
            } else if let Some(ref sd) = desc.srv_desc {
                extract_srv_tex_view(sd)
            } else {
                (4, rdesc.Format.0 as u32, 0, 0, 0)
            };
            let full_chain = !desc.is_uav || tex_needs_full_chain.get(&desc.res_raw).copied().unwrap_or(false);
            let (first_sub, n_sub) = if !full_chain {
                (ms, 1u32)
            } else if res_dim == 4 {
                (0u32, u32::from(rdesc.MipLevels.max(1)))
            } else {
                (
                    0u32,
                    u32::from(rdesc.MipLevels.max(1))
                        * u32::from(rdesc.DepthOrArraySize.max(1))
                        * tex_plane_count(rdesc.Format.0 as u32),
                )
            };
            let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_sub as usize];
            let mut num_rows = vec![0u32; n_sub as usize];
            let mut row_sz = vec![0u64; n_sub as usize];
            let mut total_bytes = 0u64;
            unsafe {
                g.device.GetCopyableFootprints(
                    &rdesc,
                    first_sub,
                    n_sub,
                    0,
                    Some(fps.as_mut_ptr()),
                    Some(num_rows.as_mut_ptr()),
                    Some(row_sz.as_mut_ptr()),
                    Some(&mut total_bytes),
                );
            }
            if total_bytes == 0 || total_bytes > 128 * 1024 * 1024 {
                continue;
            }
            let rp = fps[0].Footprint.RowPitch;
            let sp = rp.saturating_mul(num_rows[0]);
            (vd, vf, 0, 0, 0, 0, ms, fs, ps, 0, total_bytes, rp, sp)
        };

        let skip_pre = cfg.skip_uav_tex_pre && desc.is_uav && res_dim != 1;
        let pre_rb = if skip_pre {
            None
        } else {
            let Some(rb) = create_readback_buf(&g.device, copy_bytes) else { continue };
            Some(rb)
        };
        let post_rb = if desc.is_uav {
            create_readback_buf(&g.device, copy_bytes)
        } else {
            None
        };
        let default_layout = if queue_kind == 2 {
            if desc.is_uav {
                D3D12_BARRIER_LAYOUT_COMPUTE_QUEUE_UNORDERED_ACCESS
            } else {
                D3D12_BARRIER_LAYOUT_COMMON
            }
        } else if desc.is_uav {
            D3D12_BARRIER_LAYOUT_UNORDERED_ACCESS
        } else {
            D3D12_BARRIER_LAYOUT_COMMON
        };
        let raw_prior = tl
            .get(&desc.res_raw)
            .copied()
            .filter(|&l| l != D3D12_BARRIER_LAYOUT_UNDEFINED)
            .unwrap_or(default_layout);
        let prior_layout = if queue_kind == 2
            && matches!(
                raw_prior,
                D3D12_BARRIER_LAYOUT_RENDER_TARGET
                    | D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ
                    | D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE
                    | D3D12_BARRIER_LAYOUT_SHADER_RESOURCE
                    | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COMMON
                    | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_GENERIC_READ
                    | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_UNORDERED_ACCESS
                    | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_SHADER_RESOURCE
                    | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_SOURCE
                    | D3D12_BARRIER_LAYOUT_DIRECT_QUEUE_COPY_DEST
                    | D3D12_BARRIER_LAYOUT_PRESENT
            ) {
            default_layout
        } else {
            raw_prior
        };

        let tex_full_chain = res_dim != 1
            && (!desc.is_uav || tex_needs_full_chain.get(&desc.res_raw).copied().unwrap_or(false));
        let cap_mips = if res_dim == 1 || !tex_full_chain { 1 } else { rdesc.MipLevels.max(1) };
        let (cap_w, cap_h, cap_d) = if res_dim == 1 {
            (copy_bytes, 1u32, 1u16)
        } else if !tex_full_chain && mip_slice > 0 {
            let sh = mip_slice.min(16);
            (
                (rdesc.Width >> sh).max(1),
                (rdesc.Height >> sh).max(1),
                if res_dim == 4 { (rdesc.DepthOrArraySize >> sh).max(1) } else { rdesc.DepthOrArraySize },
            )
        } else {
            (rdesc.Width, rdesc.Height, rdesc.DepthOrArraySize)
        };
        let res_id = if res_dim == 1 {
            *buf_res_ids.entry((desc.res_raw, src_byte_offset, copy_bytes)).or_insert_with(|| {
                let id = next_res_id;
                next_res_id += 1;
                id
            })
        } else {
            *tex_res_ids.entry(desc.res_raw).or_insert_with(|| {
                let id = next_res_id;
                next_res_id += 1;
                id
            })
        };
        let srv_swizzle = if !desc.is_uav {
            desc.srv_desc
                .map(|sd| sd.Shader4ComponentMapping)
                .unwrap_or(D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING)
        } else {
            D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING
        };
        work.push(CapturedSlotWork {
            heap_slot,
            res_id,
            is_uav: desc.is_uav,
            res,
            res_dim,
            res_fmt: rdesc.Format.0 as u32,
            view_dim,
            view_fmt,
            width: cap_w,
            height: cap_h,
            depth_or_array: cap_d,
            mip_levels: cap_mips,
            first_elem,
            num_elems,
            stride,
            raw_flags,
            mip_slice,
            first_slice,
            plane_slice,
            srv_swizzle,
            row_pitch,
            slice_pitch,
            src_byte_offset,
            copy_bytes,
            res_flags: rdesc.Flags,
            prior_layout,
            pre_rb,
            post_rb,
        });
    }
    drop(tl);
    drop(live);
    drop(gm);

    // Pre-dispatch barriers & copies
    emit_copy_barriers(cl7, queue_kind, &work, false, true);
    for s in &work {
        if let Some(ref pre_rb) = s.pre_rb {
            copy_slot_to_rb(&g.device, cl, s, pre_rb);
        }
    }

    // Capture ExecuteIndirect 32B arg slot (+ optional 4B count buffer)
    let mut is_indirect = false;
    let mut ei_arg_off = 0u64;
    let mut ei_max_cnt = 1u32;
    let mut ei_stride = 12u32;
    let mut ei_arg_rb = None;
    let mut ei_cnt_rb = None;
    if let Some(e) = ei {
        is_indirect = true;
        ei_arg_off = e.arg_off;
        ei_max_cnt = e.max_cnt;
        ei_stride = e.stride;
        let slot_base = e.arg_off & !0x1F;
        let arg_copy_bytes = ((e.arg_off & 0x1F) + u64::from(e.max_cnt) * u64::from(e.stride))
            .max(32)
            .min(65536);
        if let Some(rb) = create_readback_buf(&g.device, arg_copy_bytes) {
            unsafe { cl.CopyBufferRegion(&rb, 0, e.arg_res, slot_base, arg_copy_bytes) };
            ei_arg_rb = Some((rb, arg_copy_bytes as usize));
        }
        if let Some(cr) = e.cnt_res {
            if let Some(rb) = create_readback_buf(&g.device, 4) {
                unsafe { cl.CopyBufferRegion(&rb, 0, cr, e.cnt_off, 4) };
                ei_cnt_rb = Some(rb);
            }
        }
    }

    // Restore textures back to prior layouts so Oracle shader sees identical state
    emit_copy_barriers(cl7, queue_kind, &work, false, false);

    let samplers: Vec<(u32, D3D12_SAMPLER_DESC)> =
        samp_meta().read().iter().map(|(&k, &v)| (k, v)).collect();

    safety::log_line(&format!(
        "[SHADER_CAPTURE] Recorded pre-dispatch for {} ({}) occ={occ} q={queue_kind} indirect={is_indirect} slots={} uavs={}",
        &spec.key_hex[..12],
        spec.name,
        work.len(),
        work.iter().filter(|w| w.is_uav).count()
    ));

    let cap_dir = if cfg.capture_count > 1 {
        cfg.out_dir
            .join(format!("{}_occ{:04}", &spec.key_hex[..12], occ))
    } else {
        cfg.out_dir.join(&spec.key_hex[..12])
    };
    Some(PendingCapture {
        key_hex: spec.key_hex.clone(),
        name: spec.name.clone(),
        out_dir: cap_dir,
        occ,
        wave: crate::shaders::selected_wave(),
        queue_kind,
        submitted_frame: present::current_frame(),
        is_gfx: false,
        vs_key_hex: String::new(),
        has_rect_gs: false,
        viewport: [0.0; 6],
        rtvs: Vec::new(),
        dsv: None,
        is_indirect,
        dispatch_xyz,
        ei_arg_off,
        ei_max_cnt,
        ei_stride,
        ei_arg_rb,
        ei_cnt_rb,
        root_words: *root_words,
        root_srv_slots: *root_srv_slots,
        slots: work,
        samplers,
        selective_pool0_profile: spec.selective_pool0_profile,
        pre_pool0_issues,
    })
}

fn emit_rt_dsv_barriers(
    cl7: &ID3D12GraphicsCommandList7,
    rtvs: &[CapturedRtvWork],
    dsv: Option<&CapturedDsvWork>,
    to_copy_source: bool,
) {
    let mut tex_bars: Vec<D3D12_TEXTURE_BARRIER> = Vec::new();
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    for r in rtvs {
        if !seen.insert(r.res.as_raw() as usize) {
            continue;
        }
        let (prior_sync, prior_acc) =
            sync_access_for_tex_layout(r.prior_layout, r.res_flags, false);
        let (lb, la, sb, sa, ab, aa) = if to_copy_source {
            (
                r.prior_layout,
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                prior_sync,
                D3D12_BARRIER_SYNC_COPY,
                prior_acc,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
            )
        } else {
            (
                D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                r.prior_layout,
                D3D12_BARRIER_SYNC_COPY,
                prior_sync,
                D3D12_BARRIER_ACCESS_COPY_SOURCE,
                prior_acc,
            )
        };
        tex_bars.push(D3D12_TEXTURE_BARRIER {
            SyncBefore: sb,
            SyncAfter: sa,
            AccessBefore: ab,
            AccessAfter: aa,
            LayoutBefore: lb,
            LayoutAfter: la,
            pResource: std::mem::ManuallyDrop::new(Some(r.res.clone())),
            Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                IndexOrFirstMipLevel: 0xFFFF_FFFF,
                NumMipLevels: 0,
                FirstArraySlice: 0,
                NumArraySlices: 0,
                FirstPlane: 0,
                NumPlanes: 0,
            },
            Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
        });
    }
    if let Some(d) = dsv {
        if seen.insert(d.res.as_raw() as usize) {
            let (prior_sync, prior_acc) =
                sync_access_for_tex_layout(d.prior_layout, d.res_flags, false);
            let (lb, la, sb, sa, ab, aa) = if to_copy_source {
                (
                    d.prior_layout,
                    D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                    prior_sync,
                    D3D12_BARRIER_SYNC_COPY,
                    prior_acc,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                )
            } else {
                (
                    D3D12_BARRIER_LAYOUT_COPY_SOURCE,
                    d.prior_layout,
                    D3D12_BARRIER_SYNC_COPY,
                    prior_sync,
                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    prior_acc,
                )
            };
            tex_bars.push(D3D12_TEXTURE_BARRIER {
                SyncBefore: sb,
                SyncAfter: sa,
                AccessBefore: ab,
                AccessAfter: aa,
                LayoutBefore: lb,
                LayoutAfter: la,
                pResource: std::mem::ManuallyDrop::new(Some(d.res.clone())),
                Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE {
                    IndexOrFirstMipLevel: 0xFFFF_FFFF,
                    NumMipLevels: 0,
                    FirstArraySlice: 0,
                    NumArraySlices: 0,
                    FirstPlane: 0,
                    NumPlanes: 0,
                },
                Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
            });
        }
    }
    if !tex_bars.is_empty() {
        let grp = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_TEXTURE,
            NumBarriers: tex_bars.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 {
                pTextureBarriers: tex_bars.as_ptr(),
            },
        };
        unsafe { cl7.Barrier(&[grp]) };
        for tb in tex_bars {
            drop(std::mem::ManuallyDrop::into_inner(tb.pResource));
        }
    }
}

fn copy_tex_subs_to_rb(
    dev: &ID3D12Device,
    cl: &ID3D12GraphicsCommandList,
    res: &ID3D12Resource,
    first_sub: u32,
    n_sub: u32,
    rb: &ID3D12Resource,
) {
    let rdesc = unsafe { res.GetDesc() };
    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_sub as usize];
    unsafe {
        dev.GetCopyableFootprints(
            &rdesc,
            first_sub,
            n_sub,
            0,
            Some(fps.as_mut_ptr()),
            None,
            None,
            None,
        );
    }
    for i in 0..n_sub as usize {
        let dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fps[i] },
        };
        let src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: first_sub + i as u32 },
        };
        unsafe { cl.CopyTextureRegion(&dst, 0, 0, 0, &src, None) };
        drop(std::mem::ManuallyDrop::into_inner(dst.pResource));
        drop(std::mem::ManuallyDrop::into_inner(src.pResource));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn before_gfx_draw(
    cl: &ID3D12GraphicsCommandList,
    cl7: Option<&ID3D12GraphicsCommandList7>,
    gfx_ctx: usize,
    gfx_prog_hash: u64,
    root_words: &[u32; 36],
    root_srv_slots: &[u8; crate::g6pr::G6PR_MAX_ROOT_SRVS],
    table_counts: &[u32; 4],
    rtv_cnt: u8,
    has_dsv: bool,
) -> Option<PendingCapture> {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) || !present::world_anchor_reached() || gfx_ctx == 0 {
        return None;
    }
    let cfg = CONFIG.get()?.as_ref()?;
    if let Some(min_settle) = cfg.after_settle_sec {
        if !present::secs_since_teleport_settled().is_some_and(|s| s >= min_settle) {
            return None;
        }
    }
    let gspec = cfg.by_gfx_prog_hash.get(&gfx_prog_hash)?;
    let spec = &gspec.base;
    if spec.captured.load(Ordering::Relaxed) {
        return None;
    }
    let occ = spec.occ_counter.fetch_add(1, Ordering::Relaxed) + 1;
    let end_occ = cfg
        .target_occurrence
        .saturating_add(cfg.capture_count)
        .saturating_sub(1);
    if occ < cfg.target_occurrence || occ > end_occ {
        return None;
    }
    if occ >= end_occ && spec.captured.swap(true, Ordering::AcqRel) {
        return None;
    }
    let cl7 = cl7?;
    let g = device::gpu()?;
    let ctx = gfx_ctx as *const u8;

    let vp = unsafe { *ctx.add(0x12338).cast::<D3D12_VIEWPORT>() };
    let viewport = [vp.TopLeftX, vp.TopLeftY, vp.Width, vp.Height, vp.MinDepth, vp.MaxDepth];

    // Collect bound RTVs from `[gfx_ctx + 0x12640 + i*8]` and DSV from `[gfx_ctx + 0x12680]`.
    let rtv_map = rtv_meta().read();
    let dsv_map = dsv_meta().read();
    let live = live_res_gen().read();
    let tl = tex_layouts().read();

    let mut rtvs: Vec<CapturedRtvWork> = Vec::new();
    let n_rtv = usize::from(rtv_cnt).min(8);
    for i in 0..n_rtv {
        let view_ptr = unsafe { *ctx.add(0x12640 + i * 8).cast::<*const u8>() };
        if view_ptr.is_null() {
            break;
        }
        let handle = unsafe { *view_ptr.add(0x20).cast::<usize>() };
        let img_ptr = unsafe { *view_ptr.add(0x08).cast::<*const u8>() };
        let res_raw = if !img_ptr.is_null() {
            unsafe { *img_ptr.add(0x20).cast::<usize>() }
        } else {
            rtv_map.get(&handle).map_or(0, |v| v.res_raw)
        };
        if res_raw == 0 {
            continue;
        }
        let res_ptr = res_raw as *mut std::ffi::c_void;
        let Some(res_ref) = (unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }) else {
            continue;
        };
        let res = res_ref.clone();
        let rdesc = unsafe { res.GetDesc() };
        let meta = rtv_map.get(&handle).copied();
        let view_fmt = meta.filter(|m| m.fmt != 0).map_or(rdesc.Format.0 as u32, |m| m.fmt);
        let mip_slice = meta.map_or(0, |m| m.mip_slice);
        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total_bytes = 0u64;
        unsafe {
            g.device.GetCopyableFootprints(
                &rdesc,
                mip_slice,
                1,
                0,
                Some(&mut fp),
                None,
                None,
                Some(&mut total_bytes),
            );
        }
        if total_bytes == 0 || total_bytes > 128 * 1024 * 1024 {
            continue;
        }
        let Some(pre_rb) = create_readback_buf(&g.device, total_bytes) else { continue };
        let Some(post_rb) = create_readback_buf(&g.device, total_bytes) else { continue };
        let prior_layout = tl
            .get(&res_raw)
            .copied()
            .filter(|&l| l != D3D12_BARRIER_LAYOUT_UNDEFINED)
            .unwrap_or(D3D12_BARRIER_LAYOUT_RENDER_TARGET);
        rtvs.push(CapturedRtvWork {
            rtv_idx: i as u32,
            res,
            res_fmt: rdesc.Format.0 as u32,
            view_fmt,
            width: (rdesc.Width as u32 >> mip_slice.min(16)).max(1),
            height: (rdesc.Height >> mip_slice.min(16)).max(1),
            mip_slice,
            row_pitch: fp.Footprint.RowPitch,
            copy_bytes: total_bytes,
            res_flags: rdesc.Flags,
            prior_layout,
            pre_rb,
            post_rb,
        });
    }

    let mut dsv: Option<CapturedDsvWork> = None;
    if has_dsv {
        let view_ptr = unsafe { *ctx.add(0x12680).cast::<*const u8>() };
        if !view_ptr.is_null() {
            let handle = unsafe { *view_ptr.add(0x20).cast::<usize>() };
            let img_ptr = unsafe { *view_ptr.add(0x08).cast::<*const u8>() };
            let res_raw = if !img_ptr.is_null() {
                unsafe { *img_ptr.add(0x20).cast::<usize>() }
            } else {
                dsv_map.get(&handle).map_or(0, |v| v.res_raw)
            };
            if res_raw != 0 {
                let res_ptr = res_raw as *mut std::ffi::c_void;
                if let Some(res_ref) = unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) } {
                    let res = res_ref.clone();
                    let rdesc = unsafe { res.GetDesc() };
                    let meta = dsv_map.get(&handle).copied();
                    let view_fmt = meta.filter(|m| m.fmt != 0).map_or(rdesc.Format.0 as u32, |m| m.fmt);
                    let mip_slice = meta.map_or(0, |m| m.mip_slice);
                    let n_planes = tex_plane_count(rdesc.Format.0 as u32);
                    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_planes as usize];
                    let mut total_bytes = 0u64;
                    unsafe {
                        g.device.GetCopyableFootprints(
                            &rdesc,
                            0,
                            n_planes,
                            0,
                            Some(fps.as_mut_ptr()),
                            None,
                            None,
                            Some(&mut total_bytes),
                        );
                    }
                    if total_bytes > 0 && total_bytes <= 128 * 1024 * 1024 {
                        if let Some(pre_rb) = create_readback_buf(&g.device, total_bytes) {
                            let prior_layout = tl
                                .get(&res_raw)
                                .copied()
                                .filter(|&l| l != D3D12_BARRIER_LAYOUT_UNDEFINED)
                                .unwrap_or(D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ);
                            dsv = Some(CapturedDsvWork {
                                res,
                                res_fmt: rdesc.Format.0 as u32,
                                view_fmt,
                                width: rdesc.Width as u32,
                                height: rdesc.Height,
                                mip_slice,
                                row_pitch: fps[0].Footprint.RowPitch,
                                copy_bytes: total_bytes,
                                n_planes,
                                res_flags: rdesc.Flags,
                                prior_layout,
                                pre_rb,
                            });
                        }
                    }
                }
            }
        }
    }
    drop(rtv_map);
    drop(dsv_map);

    // Collect bound SRV/CBV slots from gfx root_words[0..4] (exact same logic as compute).
    let mut want_slots: BTreeSet<u32> = BTreeSet::new();
    for w in 0..4 {
        let base_bytes = root_words[w];
        if base_bytes == 0 && !spec.has_explicit_slots {
            continue;
        }
        let base_slot = base_bytes >> 5;
        if spec.has_explicit_slots {
            for &rel in &spec.explicit_slots[w] {
                want_slots.insert(base_slot.saturating_add(rel));
            }
        } else {
            let cnt = table_counts[w].min(256);
            for rel in 0..cnt {
                want_slots.insert(base_slot.saturating_add(rel));
            }
        }
    }
    let gm = gpu_meta().read();
    let mut next_res_id = 1u32;
    let mut tex_res_ids: FxHashMap<usize, u32> = FxHashMap::default();
    let mut buf_res_ids: FxHashMap<(usize, u64, u64), u32> = FxHashMap::default();
    let mut work: Vec<CapturedSlotWork> = Vec::new();
    // Skip any slot aliasing an active RTV (already captured in `rtvs`) to avoid barrier overlap
    let rtv_raws: BTreeSet<usize> = rtvs.iter().map(|r| r.res.as_raw() as usize).collect();

    for heap_slot in want_slots {
        let Some(&desc) = gm.get(&heap_slot) else { continue };
        if desc.res_raw == 0
            || rtv_raws.contains(&desc.res_raw)
            || live.get(&desc.res_raw) != Some(&desc.res_gen)
        {
            continue;
        }
        let res_ptr = desc.res_raw as *mut std::ffi::c_void;
        let Some(res_ref) = (unsafe { <ID3D12Resource as Interface>::from_raw_borrowed(&res_ptr) }) else {
            continue;
        };
        let res = res_ref.clone();
        let rdesc = unsafe { res.GetDesc() };
        let res_dim = rdesc.Dimension.0 as u32;
        let (
            view_dim,
            view_fmt,
            first_elem,
            num_elems,
            stride,
            raw_flags,
            mip_slice,
            first_slice,
            plane_slice,
            src_byte_offset,
            copy_bytes,
            row_pitch,
            slice_pitch,
        ) = if res_dim == 1 {
            let (vd, vf, fe, ne, st, rf, is_raw) = if let Some(sd) = desc.srv_desc {
                let b = unsafe { sd.Anonymous.Buffer };
                let ir = (b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0) != 0;
                (
                    sd.ViewDimension.0 as u32,
                    sd.Format.0 as u32,
                    b.FirstElement,
                    b.NumElements,
                    b.StructureByteStride,
                    b.Flags.0 as u32,
                    ir,
                )
            } else {
                (1, 0, 0, (rdesc.Width / 4) as u32, 0, 1, true)
            };
            let eb = buf_elem_bytes(vf, st, is_raw);
            let off = fe.saturating_mul(eb).min(rdesc.Width);
            let len = u64::from(ne.max(1))
                .saturating_mul(eb)
                .min(rdesc.Width.saturating_sub(off))
                .min(64 * 1024 * 1024);
            if len == 0 {
                continue;
            }
            (vd, vf, 0u64, (len / eb).max(1) as u32, st, rf, 0, 0, 0, off, len, len as u32, len as u32)
        } else {
            let (vd, vf, ms, fs, ps) = if let Some(ref sd) = desc.srv_desc {
                extract_srv_tex_view(sd)
            } else {
                (4, rdesc.Format.0 as u32, 0, 0, 0)
            };
            let n_sub = if res_dim == 4 {
                u32::from(rdesc.MipLevels.max(1))
            } else {
                u32::from(rdesc.MipLevels.max(1))
                    * u32::from(rdesc.DepthOrArraySize.max(1))
                    * tex_plane_count(rdesc.Format.0 as u32)
            };
            let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n_sub as usize];
            let mut num_rows = vec![0u32; n_sub as usize];
            let mut total_bytes = 0u64;
            unsafe {
                g.device.GetCopyableFootprints(
                    &rdesc,
                    0,
                    n_sub,
                    0,
                    Some(fps.as_mut_ptr()),
                    Some(num_rows.as_mut_ptr()),
                    None,
                    Some(&mut total_bytes),
                );
            }
            if total_bytes == 0 || total_bytes > 128 * 1024 * 1024 {
                continue;
            }
            let rp = fps[0].Footprint.RowPitch;
            let sp = rp.saturating_mul(num_rows[0]);
            (vd, vf, 0, 0, 0, 0, ms, fs, ps, 0, total_bytes, rp, sp)
        };
        let Some(pre_rb) = create_readback_buf(&g.device, copy_bytes) else { continue };
        let prior_layout = tl
            .get(&desc.res_raw)
            .copied()
            .filter(|&l| l != D3D12_BARRIER_LAYOUT_UNDEFINED)
            .unwrap_or(D3D12_BARRIER_LAYOUT_COMMON);
        let res_id = if res_dim == 1 {
            *buf_res_ids.entry((desc.res_raw, src_byte_offset, copy_bytes)).or_insert_with(|| {
                let id = next_res_id;
                next_res_id += 1;
                id
            })
        } else {
            *tex_res_ids.entry(desc.res_raw).or_insert_with(|| {
                let id = next_res_id;
                next_res_id += 1;
                id
            })
        };
        let srv_swizzle = desc
            .srv_desc
            .map(|sd| sd.Shader4ComponentMapping)
            .unwrap_or(D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING);
        work.push(CapturedSlotWork {
            heap_slot,
            res_id,
            is_uav: false,
            res,
            res_dim,
            res_fmt: rdesc.Format.0 as u32,
            view_dim,
            view_fmt,
            width: if res_dim == 1 { copy_bytes } else { rdesc.Width },
            height: if res_dim == 1 { 1 } else { rdesc.Height },
            depth_or_array: if res_dim == 1 { 1 } else { rdesc.DepthOrArraySize },
            mip_levels: if res_dim == 1 { 1 } else { rdesc.MipLevels.max(1) },
            first_elem,
            num_elems,
            stride,
            raw_flags,
            mip_slice,
            first_slice,
            plane_slice,
            srv_swizzle,
            row_pitch,
            slice_pitch,
            src_byte_offset,
            copy_bytes,
            res_flags: rdesc.Flags,
            prior_layout,
            pre_rb: Some(pre_rb),
            post_rb: None,
        });
    }
    drop(tl);
    drop(live);
    drop(gm);

    // Pre-draw barriers & copies (SRVs + RTVs + optional DSV).
    // If the active DSV is also bound as an SRV in `work`, skip it in `emit_rt_dsv_barriers`
    // because `emit_copy_barriers` already transitions all subresources of `work` resources once.
    let work_raws: BTreeSet<usize> = work.iter().map(|s| s.res.as_raw() as usize).collect();
    let dsv_for_bar = dsv
        .as_ref()
        .filter(|d| !work_raws.contains(&(d.res.as_raw() as usize)));
    emit_copy_barriers(cl7, 0, &work, false, true);
    emit_rt_dsv_barriers(cl7, &rtvs, dsv_for_bar, true);
    for s in &work {
        if let Some(ref pre_rb) = s.pre_rb {
            copy_slot_to_rb(&g.device, cl, s, pre_rb);
        }
    }
    for r in &rtvs {
        copy_tex_subs_to_rb(&g.device, cl, &r.res, r.mip_slice, 1, &r.pre_rb);
    }
    if let Some(ref d) = dsv {
        copy_tex_subs_to_rb(&g.device, cl, &d.res, 0, d.n_planes, &d.pre_rb);
    }
    emit_copy_barriers(cl7, 0, &work, false, false);
    emit_rt_dsv_barriers(cl7, &rtvs, dsv_for_bar, false);

    let samplers: Vec<(u32, D3D12_SAMPLER_DESC)> =
        samp_meta().read().iter().map(|(&k, &v)| (k, v)).collect();

    safety::log_line(&format!(
        "[SHADER_CAPTURE] Recorded pre-draw GFX for {} ({}) occ={occ} slots={} rtvs={} dsv={} vp=({:.0}x{:.0})",
        &spec.key_hex[..12],
        spec.name,
        work.len(),
        rtvs.len(),
        u8::from(dsv.is_some()),
        viewport[2],
        viewport[3]
    ));

    let out_dir = if cfg.capture_count > 1 {
        cfg.out_dir.join(format!("{}_occ{:04}", &spec.key_hex[..12], occ))
    } else {
        cfg.out_dir.join(&spec.key_hex[..12])
    };
    Some(PendingCapture {
        key_hex: spec.key_hex.clone(),
        name: spec.name.clone(),
        out_dir,
        occ,
        wave: crate::shaders::selected_wave(),
        queue_kind: 0,
        submitted_frame: present::current_frame(),
        is_gfx: true,
        vs_key_hex: gspec.vs_key_hex.clone(),
        has_rect_gs: gspec.has_rect_gs,
        viewport,
        rtvs,
        dsv,
        is_indirect: false,
        dispatch_xyz: [1, 1, 1],
        ei_arg_off: 0,
        ei_max_cnt: 0,
        ei_stride: 0,
        ei_arg_rb: None,
        ei_cnt_rb: None,
        root_words: *root_words,
        root_srv_slots: *root_srv_slots,
        slots: work,
        samplers,
        selective_pool0_profile: None,
        pre_pool0_issues: Vec::new(),
    })
}

pub fn after_gfx_draw(
    cl: &ID3D12GraphicsCommandList,
    cl7: Option<&ID3D12GraphicsCommandList7>,
    pending: PendingCapture,
) {
    if let (Some(cl7), Some(g)) = (cl7, device::gpu()) {
        emit_rt_dsv_barriers(cl7, &pending.rtvs, None, true);
        for r in &pending.rtvs {
            copy_tex_subs_to_rb(&g.device, cl, &r.res, r.mip_slice, 1, &r.post_rb);
        }
        emit_rt_dsv_barriers(cl7, &pending.rtvs, None, false);
    }
    pending_list().lock().push(pending);
}

pub fn after_compute_dispatch(
    cl: &ID3D12GraphicsCommandList,
    cl7: Option<&ID3D12GraphicsCommandList7>,
    pending: PendingCapture,
) {
    if let (Some(cl7), Some(g)) = (cl7, device::gpu()) {
        emit_copy_barriers(cl7, pending.queue_kind, &pending.slots, true, true);
        for s in &pending.slots {
            if let Some(ref rb) = s.post_rb {
                copy_slot_to_rb(&g.device, cl, s, rb);
            }
        }
        emit_copy_barriers(cl7, pending.queue_kind, &pending.slots, true, false);
    }
    pending_list().lock().push(pending);
}

fn read_rb_bytes(rb: &ID3D12Resource, len: usize) -> Option<Vec<u8>> {
    let mut out = vec![0u8; len];
    unsafe {
        let mut p = ptr::null_mut();
        rb.Map(0, None, Some(&mut p)).ok()?;
        ptr::copy_nonoverlapping(p as *const u8, out.as_mut_ptr(), len);
        rb.Unmap(0, None);
    }
    Some(out)
}

/// Called once per Present frame (zero overhead when capture is disabled).
pub fn poll_flush() {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let cur_frame = present::current_frame();
    let ready: Vec<PendingCapture> = {
        let mut list = pending_list().lock();
        let mut done = Vec::new();
        let mut i = 0;
        while i < list.len() {
            if cur_frame >= list[i].submitted_frame + 4 {
                done.push(list.swap_remove(i));
            } else {
                i += 1;
            }
        }
        done
    };

    for cap in ready {
        if let Err(e) = flush_one(&cap) {
            safety::log_line(&format!(
                "[SHADER_CAPTURE] ERROR saving {}: {e}",
                cap.key_hex
            ));
        }
    }

    // Auto-disarm capture maps once all armed targets have been captured and flushed
    if let Some(Some(cfg)) = CONFIG.get() {
        let all_cs = cfg
            .by_prog_hash
            .values()
            .all(|s| s.captured.load(Ordering::Acquire));
        let all_gfx = cfg
            .by_gfx_prog_hash
            .values()
            .all(|s| s.base.captured.load(Ordering::Acquire));
        if all_cs && all_gfx && pending_list().lock().is_empty() {
            CAPTURE_ACTIVE.store(false, Ordering::Release);
            cpu_meta().write().clear();
            gpu_meta().write().clear();
            samp_meta().write().clear();
            rtv_meta().write().clear();
            dsv_meta().write().clear();
            tex_layouts().write().clear();
            live_res_gen().write().clear();
            safety::log_line(&format!(
                "[SHADER_CAPTURE] ALL_TARGETS_SAVED (exit_when_done={}) — capture disarmed",
                cfg.exit_when_done
            ));
            if cfg.exit_when_done {
                let _ = crate::pipeline::flush_disk_cache_bounded(std::time::Duration::from_secs(2));
                crate::present::log_debug_error_summary("CAPTURE_DONE_EXIT");
                crate::timer_res::shutdown("CAPTURE_DONE_EXIT", true);
                unsafe {
                    windows::Win32::System::Threading::ExitProcess(0);
                }
            }
        }
    }
}

fn flush_one(cap: &PendingCapture) -> std::io::Result<()> {
    std::fs::create_dir_all(&cap.out_dir)?;
    let mut man = String::with_capacity(4096);
    let _ = writeln!(man, "# G6CAP1");
    let _ = writeln!(man, "key={}", cap.key_hex);
    let _ = writeln!(man, "name={}", cap.name);
    let _ = writeln!(man, "occ={}", cap.occ);
    let _ = writeln!(man, "frame={}", cap.submitted_frame);
    let _ = writeln!(man, "wave={}", cap.wave);
    let _ = writeln!(
        man,
        "dispatch_kind={}",
        if cap.is_gfx {
            "gfx"
        } else if cap.is_indirect {
            "indirect"
        } else {
            "direct"
        }
    );
    if cap.is_gfx {
        let _ = writeln!(man, "vs_key={}", cap.vs_key_hex);
        let _ = writeln!(man, "has_rect_gs={}", u8::from(cap.has_rect_gs));
        let _ = writeln!(
            man,
            "viewport={},{},{},{},{},{}",
            cap.viewport[0],
            cap.viewport[1],
            cap.viewport[2],
            cap.viewport[3],
            cap.viewport[4],
            cap.viewport[5]
        );
    }
    let _ = writeln!(
        man,
        "dispatch_xyz={},{},{}",
        cap.dispatch_xyz[0], cap.dispatch_xyz[1], cap.dispatch_xyz[2]
    );
    let _ = writeln!(man, "ei_arg_off={}", cap.ei_arg_off);
    let _ = writeln!(man, "ei_max_cnt={}", cap.ei_max_cnt);
    let _ = writeln!(man, "ei_stride={}", cap.ei_stride);

    if let Some((ref rb, len)) = cap.ei_arg_rb {
        if let Some(b) = read_rb_bytes(rb, len) {
            std::fs::write(cap.out_dir.join("ei_args.bin"), &b)?;
            let _ = writeln!(man, "ei_arg_file=ei_args.bin");
        }
    }
    if let Some(ref rb) = cap.ei_cnt_rb {
        if let Some(b) = read_rb_bytes(rb, 4) {
            let cnt = u32::from_le_bytes(b[0..4].try_into().unwrap());
            let _ = writeln!(man, "ei_has_cnt=1");
            let _ = writeln!(man, "ei_cnt_u32={cnt}");
        }
    } else {
        let _ = writeln!(man, "ei_has_cnt=0");
        let _ = writeln!(man, "ei_cnt_u32=0");
    }

    let rw: Vec<String> = cap.root_words.iter().map(|w| w.to_string()).collect();
    let _ = writeln!(man, "root_words={}", rw.join(","));
    let rs: Vec<String> = cap.root_srv_slots.iter().map(|s| s.to_string()).collect();
    let _ = writeln!(man, "root_srv_slots={}", rs.join(","));

    for &(slot, d) in &cap.samplers {
        let _ = writeln!(
            man,
            "sampler={slot},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            d.Filter.0 as u32,
            d.AddressU.0 as u32,
            d.AddressV.0 as u32,
            d.AddressW.0 as u32,
            d.MipLODBias.to_bits(),
            d.MaxAnisotropy,
            d.ComparisonFunc.0 as u32,
            d.BorderColor[0].to_bits(),
            d.BorderColor[1].to_bits(),
            d.BorderColor[2].to_bits(),
            d.BorderColor[3].to_bits(),
            d.MinLOD.to_bits(),
            d.MaxLOD.to_bits(),
        );
    }

    let mut saved_uavs = 0usize;
    let mut verified_slots: std::collections::BTreeMap<
        u32,
        (diag_capture_inputs::SlotDescriptorMeta, Vec<u8>),
    > = std::collections::BTreeMap::new();
    let mut flush_issues: Vec<diag_capture_inputs::CaptureInputError> = cap.pre_pool0_issues.clone();
    for s in &cap.slots {
        let meta = slot_work_to_meta(s);
        let (pre_name, pre_bytes_opt) = if let Some(ref prb) = s.pre_rb {
            let Some(pre_bytes) = read_rb_bytes(prb, s.copy_bytes as usize) else {
                flush_issues.push(diag_capture_inputs::CaptureInputError::new(
                    "readback_map_failed",
                    format!("slot {} pre readback Map() failed; refusing to zero-pad", s.heap_slot),
                ));
                continue;
            };
            if let Err(e) =
                diag_capture_inputs::validate_slot_meta_and_byte_len(&meta, pre_bytes.len() as u64)
            {
                safety::log_line(&format!(
                    "[SHADER_CAPTURE] WARN: skipping invalid/truncated slot {} in {}: {e}",
                    s.heap_slot,
                    &cap.key_hex[..12]
                ));
                flush_issues.push(e);
                continue;
            }
            let pn = format!("slot_{}_pre.bin", s.heap_slot);
            std::fs::write(cap.out_dir.join(&pn), &pre_bytes)?;
            (pn, Some(pre_bytes))
        } else {
            ("-".to_string(), None)
        };
        let post_name = if let Some(ref prb) = s.post_rb {
            if let Some(post_bytes) = read_rb_bytes(prb, s.copy_bytes as usize) {
                let pn = format!("slot_{}_post.bin", s.heap_slot);
                std::fs::write(cap.out_dir.join(&pn), &post_bytes)?;
                saved_uavs += 1;
                pn
            } else {
                "-".to_string()
            }
        } else {
            "-".to_string()
        };
        let line = diag_capture_inputs::format_g6cap1_slot_line(
            &meta,
            &pre_name,
            &post_name,
            s.srv_swizzle,
            s.res_id,
        );
        let _ = writeln!(man, "{line}");
        if cap.selective_pool0_profile.is_some() {
            if let Some(pre_bytes) = pre_bytes_opt {
                verified_slots.insert(s.heap_slot, (meta, pre_bytes));
            }
        }
    }

    for r in &cap.rtvs {
        let pre_name = format!("rtv_{}_pre.bin", r.rtv_idx);
        let post_name = format!("rtv_{}_post.bin", r.rtv_idx);
        if let Some(pb) = read_rb_bytes(&r.pre_rb, r.copy_bytes as usize) {
            std::fs::write(cap.out_dir.join(&pre_name), &pb)?;
        }
        if let Some(qb) = read_rb_bytes(&r.post_rb, r.copy_bytes as usize) {
            std::fs::write(cap.out_dir.join(&post_name), &qb)?;
        }
        let _ = writeln!(
            man,
            "rtv={},{},{},{},{},{},{},{},{}",
            r.rtv_idx,
            r.res_fmt,
            r.view_fmt,
            r.width,
            r.height,
            r.mip_slice,
            r.row_pitch,
            pre_name,
            post_name,
        );
    }
    if let Some(ref d) = cap.dsv {
        let pre_name = "dsv_pre.bin";
        if let Some(db) = read_rb_bytes(&d.pre_rb, d.copy_bytes as usize) {
            std::fs::write(cap.out_dir.join(pre_name), &db)?;
        }
        let _ = writeln!(
            man,
            "dsv={},{},{},{},{},{},{},{}",
            d.res_fmt,
            d.view_fmt,
            d.width,
            d.height,
            d.mip_slice,
            d.row_pitch,
            d.n_planes,
            pre_name,
        );
    }

    std::fs::write(cap.out_dir.join("manifest.txt"), man.as_bytes())?;
    if let Some(prof) = cap.selective_pool0_profile {
        let mut post_rep = diag_capture_inputs::verify_captured_selective_pool0(
            prof,
            &cap.root_words,
            &verified_slots,
        );
        for err in flush_issues {
            if !post_rep.issues.contains(&err) {
                post_rep.issues.push(err);
            }
        }
        if !post_rep.issues.is_empty() {
            post_rep.status = "INCOMPLETE";
        }
        std::fs::write(
            cap.out_dir.join("capture_diagnostics.txt"),
            post_rep.format_diagnostics().as_bytes(),
        )?;
        safety::log_line(&format!(
            "[SHADER_CAPTURE] SELECTIVE_POOL0_POST key={} profile={} status={} accepted={} issues={}",
            &cap.key_hex[..12],
            post_rep.profile,
            post_rep.status,
            post_rep.accepted_slots.len(),
            post_rep.issues.len()
        ));
    }
    safety::log_line(&format!(
        "[SHADER_CAPTURE] SAVED {} (key={} slots={} uavs={saved_uavs} rtvs={} indirect={})",
        cap.out_dir.display(),
        &cap.key_hex[..12],
        cap.slots.len(),
        cap.rtvs.len(),
        cap.is_indirect
    ));
    Ok(())
}

/// Default-OFF gated diagnostic pre-check for the single 06 §9B vegetation `MS + PS` pair
/// (`fea815e9d5c0` + `09c00fcc9019`).
///
/// Intentionally NOT wired into `cmdlist.rs` / `tools/pe_relinker` yet because `mesh_bind_0x555e778`
/// does not forward `DispatchMesh(ESI, 1, 1)` into `gta6_native_bind_graphics`. Calling this with
/// `dispatch_mesh = None` cleanly logs and returns `unwired_dispatch_mesh_args` instead of
/// fabricating `[1, 1, 1]`.
#[allow(dead_code)]
pub fn validate_foliage_ms_dispatch_gate(
    ms_key_hex: &str,
    ps_key_hex: &str,
    dispatch_mesh: Option<[u32; 3]>,
    occurrence_1based: u32,
    captured_so_far: u32,
) -> Result<diag_capture_inputs::CaptureGateDecision, diag_capture_inputs::CaptureInputError> {
    if !CAPTURE_ACTIVE.load(Ordering::Relaxed) {
        return Ok(diag_capture_inputs::CaptureGateDecision::Disabled);
    }
    let Some(Some(cfg)) = CONFIG.get() else {
        return Ok(diag_capture_inputs::CaptureGateDecision::Disabled);
    };
    let decision = diag_foliage_ms_capture::evaluate_foliage_ms_capture_gate(
        true,
        cfg.foliage_ms_opt_in,
        ms_key_hex,
        ps_key_hex,
        occurrence_1based,
        cfg.target_occurrence,
        captured_so_far,
        cfg.capture_count
            .min(diag_capture_inputs::MAX_CAPTURES_PER_KEY_HARD_CAP),
    );
    if matches!(decision, diag_capture_inputs::CaptureGateDecision::Capture { .. })
        && dispatch_mesh.is_none()
    {
        let err = diag_capture_inputs::CaptureInputError::new(
            "unwired_dispatch_mesh_args",
            "mesh_bind_0x555e778 does not forward DispatchMesh(ESI,1,1) to gta6_native_bind_graphics; refusing to fabricate dispatch dims",
        );
        safety::log_line(&format!("[SHADER_CAPTURE] FOLIAGE_MS BLOCKED: {err}"));
        return Err(err);
    }
    Ok(decision)
}
