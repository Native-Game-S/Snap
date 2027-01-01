//! Clean-room offline input recording, same-invocation consistency validation, and
//! 06-compatible (`G6MSPLAN1` / `G6CAP1`-primitive) serialization for ONE no-AS vegetation
//! `MS + PS` pair (Track 06 §8.1 / §9B).
//!
//! Target pair (strictly limited to this single pair):
//! - MS: `fea815e9d5c02b2e6ea411d06b48078d` (`MS_VS_PropFoliageDeferred_7cf79608_Wrapped`)
//! - PS: `09c00fcc9019e2f0aa281a9bff3c9e32` (`PS_PropFoliageDeferredTo_GBuffer_33e09f97_Wrapped`)
//!
//! Strict honesty & scope boundaries:
//! - Reuses ONLY existing `G6CAP1` line formats and 06's existing `G6MSPLAN1` offline replay
//!   boundary format; does NOT invent a new production runtime MS capture schema.
//! - Enforces that `dispatch_mesh`, `root_words`, `t3,space1` root SRV, descriptor-table slots,
//!   samplers, viewport, 3-RTVs, and DSV all originate from the EXACT SAME invocation (`invocation_id`).
//! - Refuses to serialize plan-only / parameter-only records as captured snapshots
//!   (`FoliageMsCaptureState::PlanOnlyNotCaptured` -> `Err("plan_only_not_captured")`).
//! - Refuses to fabricate `DispatchMesh(1,1,1)` when `dispatch_mesh` is unavailable because
//!   `tools/pe_relinker/src/main.rs` (`mesh_bind_0x555e778`) does not currently forward `ESI`
//!   into `gta6_native_bind_graphics` (unwired boundary documented explicitly; EXE/cmdlist ABI
//!   is NOT modified here).
//! - Default-OFF; zero effect on normal rendering paths or non-capture resource lifetimes.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use crate::diag_capture_inputs::{
    CaptureGateDecision, CaptureInputError, G6Cap1SamplerRecord, SlotDescriptorMeta,
    dxgi_format_footprint, evaluate_capture_gate, format_g6cap1_slot_line,
    validate_slot_meta_and_byte_len,
};

/// Single no-AS vegetation MS target key (06 §8.1 / §9B).
pub const TARGET_FOLIAGE_MS_KEY: &str = "fea815e9d5c02b2e6ea411d06b48078d";
/// Paired 3-RTV GBuffer PS key (06 §8.1 / §9B).
pub const TARGET_FOLIAGE_PS_KEY: &str = "09c00fcc9019e2f0aa281a9bff3c9e32";
/// D3D12 hardware limit on per-axis and total `DispatchMesh` threadgroups.
pub const D3D12_DISPATCH_MESH_MAX_GROUPS: u32 = 65_535;
/// Route A shader-visible sampler heap size.
pub const SAMPLER_HEAP_LIMIT: u32 = 2048;
/// Required 3-RTV GBuffer target count for `09c00fcc9019`.
pub const REQUIRED_GBUFFER_RTV_COUNT: usize = 3;
/// Required `(table_word_idx, relative_slot)` bindings for `fea815e9d5c0` (`06` §8.2).
pub const REQUIRED_FOLIAGE_TABLE_SLOTS: &[(usize, u32)] = &[(0, 28), (0, 147), (1, 8), (2, 0)];
/// Required sampler heap slots for `fea815e9d5c0` (`06` §8.2).
pub const REQUIRED_FOLIAGE_SAMPLER_SLOTS: &[u32] = &[64];

/// Distinguishes a real GPU-readback invocation from a parameter-only plan.
/// Only `LiveGpuReadbackCompleted` may be serialized by the capture producer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum FoliageMsCaptureState {
    /// Parameters/plan only (no real GPU readback buffers) — MUST NEVER be serialized as captured!
    PlanOnlyNotCaptured,
    /// Real GPU readback buffers recorded and completed for the exact `invocation_id`.
    LiveGpuReadbackCompleted { invocation_id: u64 },
}

#[derive(Debug, Clone)]
pub struct FoliageRootSrvBlob {
    pub source_invocation_id: u64,
    pub slot: u8,
    pub gpu_va_aligned: u64,
    pub byte_bias: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct FoliageSlotBlob {
    pub source_invocation_id: u64,
    pub meta: SlotDescriptorMeta,
    pub srv_swizzle: u32,
    pub res_id: u32,
    pub pre_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct FoliageSamplerBlob {
    pub source_invocation_id: u64,
    pub desc: G6Cap1SamplerRecord,
}

#[derive(Debug, Clone)]
pub struct FoliageRtvBlob {
    pub source_invocation_id: u64,
    pub rtv_idx: u32,
    pub res_fmt: u32,
    pub view_fmt: u32,
    pub width: u32,
    pub height: u32,
    pub mip_slice: u32,
    pub row_pitch: u32,
    pub pre_bytes: Vec<u8>,
    pub post_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct FoliageDsvBlob {
    pub source_invocation_id: u64,
    pub res_fmt: u32,
    pub view_fmt: u32,
    pub width: u32,
    pub height: u32,
    pub mip_slice: u32,
    pub row_pitch: u32,
    pub n_planes: u32,
    pub pre_bytes: Vec<u8>,
}

/// Complete single-invocation capture record for the `fea815e9d5c0 + 09c00fcc9019` pair.
#[derive(Debug, Clone)]
pub struct FoliageMsInvocationRecord {
    pub plan_name: String,
    pub invocation_id: u64,
    pub gfx_prog_hash: u64,
    pub ms_key_hex: String,
    pub ps_key_hex: String,
    pub capture_state: FoliageMsCaptureState,
    /// Actual `DispatchMesh(gx, gy, gz)` arguments from this invocation.
    /// `None` indicates the runtime hook did not supply `DispatchMesh` arguments (must fail, never fabricate!).
    pub dispatch_mesh: Option<[u32; 3]>,
    pub root_words: [u32; 36],
    pub t3_root_srv: Option<FoliageRootSrvBlob>,
    pub viewport: [f32; 6],
    pub rtvs: Vec<FoliageRtvBlob>,
    pub dsv: Option<FoliageDsvBlob>,
    pub slots: Vec<FoliageSlotBlob>,
    pub samplers: Vec<FoliageSamplerBlob>,
}

/// Returns true iff `(ms_key_hex, ps_key_hex)` matches the single authorized 06 §9B vegetation pair.
#[inline]
pub fn is_authorized_foliage_ms_pair(ms_key_hex: &str, ps_key_hex: &str) -> bool {
    ms_key_hex.trim().eq_ignore_ascii_case(TARGET_FOLIAGE_MS_KEY)
        && ps_key_hex.trim().eq_ignore_ascii_case(TARGET_FOLIAGE_PS_KEY)
}

/// Evaluates whether the foliage MS diagnostic path should run (strict default-OFF + count limit).
#[inline]
pub fn evaluate_foliage_ms_capture_gate(
    diag_enabled: bool,
    foliage_ms_opt_in: bool,
    ms_key_hex: &str,
    ps_key_hex: &str,
    occurrence_1based: u32,
    target_occurrence: u32,
    captured_so_far: u32,
    max_captures: u32,
) -> CaptureGateDecision {
    if !diag_enabled || !foliage_ms_opt_in {
        return CaptureGateDecision::Disabled;
    }
    let matched = is_authorized_foliage_ms_pair(ms_key_hex, ps_key_hex);
    evaluate_capture_gate(
        true,
        matched,
        occurrence_1based,
        target_occurrence,
        captured_so_far,
        max_captures,
    )
}

fn min_2d_surface_bytes(res_fmt: u32, width: u32, height: u32, row_pitch: u32) -> u64 {
    let (is_bc, bpp) = dxgi_format_footprint(res_fmt);
    let rows = if is_bc {
        u64::from(height).div_ceil(4).max(1)
    } else {
        u64::from(height).max(1)
    };
    let w_units = if is_bc {
        u64::from(width).div_ceil(4).max(1)
    } else {
        u64::from(width).max(1)
    };
    let min_last_row = if bpp > 0 { w_units.saturating_mul(bpp) } else { 1 };
    if row_pitch > 0 {
        rows.saturating_sub(1)
            .saturating_mul(u64::from(row_pitch))
            .saturating_add(min_last_row)
    } else {
        rows.saturating_mul(min_last_row)
    }
}

/// Validates every invariant of a single-invocation vegetation `MS + PS` capture record.
///
/// Enforces:
/// 1. Strict pair match (`fea815e9d5c0` + `09c00fcc9019`).
/// 2. Live readback state (`PlanOnlyNotCaptured` is strictly rejected).
/// 3. Same-invocation correlation across `invocation_id`, `t3`, all slots, samplers, RTVs, and DSV.
/// 4. Real `dispatch_mesh` presence and D3D12 `<= 65,535` hardware bounds (never fabricates `[1,1,1]`).
/// 5. `t3,space1` root SRV presence, 16B alignment, `byte_bias == root_words[31]`, non-empty bounds.
/// 6. Finite viewport, 3-RTV GBuffer dimensions & non-truncated `pre`/`post` buffers, DSV bounds.
/// 7. Slot deduplication, full integrity checks, required table slots `0:28+147,1:8,2:0`, sampler `64`.
pub fn validate_foliage_ms_invocation(
    rec: &FoliageMsInvocationRecord,
) -> Result<[u32; 3], CaptureInputError> {
    if !is_authorized_foliage_ms_pair(&rec.ms_key_hex, &rec.ps_key_hex) {
        return Err(CaptureInputError::new(
            "unmatched_foliage_ms_pair",
            format!(
                "only single 06 §9B pair ({TARGET_FOLIAGE_MS_KEY} + {TARGET_FOLIAGE_PS_KEY}) is permitted, got ({}, {})",
                rec.ms_key_hex, rec.ps_key_hex
            ),
        ));
    }

    match rec.capture_state {
        FoliageMsCaptureState::PlanOnlyNotCaptured => {
            return Err(CaptureInputError::new(
                "plan_only_not_captured",
                "refusing to write parameter-only plan as captured MS+PS snapshot (requires LiveGpuReadbackCompleted)",
            ));
        }
        FoliageMsCaptureState::LiveGpuReadbackCompleted { invocation_id } => {
            if rec.invocation_id == 0 || invocation_id != rec.invocation_id {
                return Err(CaptureInputError::new(
                    "mismatched_invocation_id",
                    format!(
                        "capture_state invocation_id={invocation_id} does not match record invocation_id={}",
                        rec.invocation_id
                    ),
                ));
            }
        }
    }

    let Some(dm) = rec.dispatch_mesh else {
        return Err(CaptureInputError::new(
            "unwired_dispatch_mesh_args",
            "DispatchMesh(gx,gy,gz) args unavailable (pe_relinker mesh_bind_0x555e778 does not forward ESI to gta6_native_bind_graphics); refusing to fabricate [1,1,1]",
        ));
    };
    if dm[0] == 0 || dm[1] == 0 || dm[2] == 0 {
        return Err(CaptureInputError::new(
            "invalid_dispatch_mesh_dims",
            format!("DispatchMesh dimensions must be non-zero, got {dm:?}"),
        ));
    }
    let total_groups = u64::from(dm[0])
        .saturating_mul(u64::from(dm[1]))
        .saturating_mul(u64::from(dm[2]));
    if dm[0] > D3D12_DISPATCH_MESH_MAX_GROUPS
        || dm[1] > D3D12_DISPATCH_MESH_MAX_GROUPS
        || dm[2] > D3D12_DISPATCH_MESH_MAX_GROUPS
        || total_groups > u64::from(D3D12_DISPATCH_MESH_MAX_GROUPS)
    {
        return Err(CaptureInputError::new(
            "dispatch_mesh_limit_exceeded",
            format!(
                "DispatchMesh {dm:?} (total={total_groups}) exceeds D3D12 max {D3D12_DISPATCH_MESH_MAX_GROUPS}"
            ),
        ));
    }

    // Validate t3,space1 Root SRV
    let Some(ref t3) = rec.t3_root_srv else {
        return Err(CaptureInputError::new(
            "ms_missing_root_srv",
            "vegetation MS fea815e9d5c0 requires bound root SRV t3 (space1) from the same invocation",
        ));
    };
    if t3.source_invocation_id != rec.invocation_id {
        return Err(CaptureInputError::new(
            "mismatched_invocation_id",
            format!(
                "t3 root SRV source_invocation_id={} != record invocation_id={}",
                t3.source_invocation_id, rec.invocation_id
            ),
        ));
    }
    if t3.slot != 3 {
        return Err(CaptureInputError::new(
            "invalid_root_srv_slot",
            format!("expected root SRV slot 3 (t3,space1), got slot {}", t3.slot),
        ));
    }
    if t3.gpu_va_aligned == 0 || (t3.gpu_va_aligned & 15) != 0 {
        return Err(CaptureInputError::new(
            "invalid_root_srv_va",
            format!("t3 gpu_va_aligned={:#x} must be non-zero and 16-byte aligned", t3.gpu_va_aligned),
        ));
    }
    if t3.byte_bias != rec.root_words[31] {
        return Err(CaptureInputError::new(
            "t3_bias_mismatch",
            format!(
                "t3 byte_bias={} != root_words[31] (ud[31])={}",
                t3.byte_bias, rec.root_words[31]
            ),
        ));
    }
    if t3.data.is_empty() || (t3.byte_bias as usize) >= t3.data.len() {
        return Err(CaptureInputError::new(
            "incomplete_root_srv_data",
            format!(
                "t3 data len={} B invalid for byte_bias={}",
                t3.data.len(),
                t3.byte_bias
            ),
        ));
    }

    // Validate viewport
    if !rec.viewport.iter().all(|v| v.is_finite())
        || rec.viewport[2] <= 0.0
        || rec.viewport[3] <= 0.0
        || rec.viewport[4] < 0.0
        || rec.viewport[5] > 1.0
        || rec.viewport[4] > rec.viewport[5]
    {
        return Err(CaptureInputError::new(
            "invalid_viewport",
            format!("invalid viewport {:?}", rec.viewport),
        ));
    }

    // Validate 3-RTV GBuffer outputs (same invocation + exact dimensions + non-truncated pre/post)
    if rec.rtvs.len() != REQUIRED_GBUFFER_RTV_COUNT {
        return Err(CaptureInputError::new(
            "ms_rtv_count_mismatch",
            format!(
                "vegetation GBuffer PS requires {REQUIRED_GBUFFER_RTV_COUNT} RTVs, got {}",
                rec.rtvs.len()
            ),
        ));
    }
    let (rt_w, rt_h) = (rec.rtvs[0].width, rec.rtvs[0].height);
    if rt_w == 0 || rt_h == 0 {
        return Err(CaptureInputError::new(
            "invalid_rtv_dimensions",
            format!("RTV0 has zero dimensions {rt_w}x{rt_h}"),
        ));
    }
    let mut seen_rtv: BTreeSet<u32> = BTreeSet::new();
    for r in &rec.rtvs {
        if r.source_invocation_id != rec.invocation_id {
            return Err(CaptureInputError::new(
                "mismatched_invocation_id",
                format!(
                    "rtv[{}] source_invocation_id={} != record invocation_id={}",
                    r.rtv_idx, r.source_invocation_id, rec.invocation_id
                ),
            ));
        }
        if !seen_rtv.insert(r.rtv_idx) || r.rtv_idx >= REQUIRED_GBUFFER_RTV_COUNT as u32 {
            return Err(CaptureInputError::new(
                "invalid_rtv_index",
                format!("duplicate or out-of-range rtv_idx={}", r.rtv_idx),
            ));
        }
        if r.width != rt_w || r.height != rt_h {
            return Err(CaptureInputError::new(
                "rtv_dimension_mismatch",
                format!(
                    "rtv[{}] dims {}x{} != rtv[0] dims {rt_w}x{rt_h}",
                    r.rtv_idx, r.width, r.height
                ),
            ));
        }
        let min_b = min_2d_surface_bytes(r.res_fmt, r.width, r.height, r.row_pitch);
        if (r.pre_bytes.len() as u64) < min_b || (r.post_bytes.len() as u64) < min_b {
            return Err(CaptureInputError::new(
                "incomplete_rtv_bytes",
                format!(
                    "rtv[{}] pre={} B / post={} B < min {} B (fmt={} {}x{} row_pitch={})",
                    r.rtv_idx,
                    r.pre_bytes.len(),
                    r.post_bytes.len(),
                    min_b,
                    r.res_fmt,
                    r.width,
                    r.height,
                    r.row_pitch
                ),
            ));
        }
    }

    // Validate optional DSV
    if let Some(ref d) = rec.dsv {
        if d.source_invocation_id != rec.invocation_id {
            return Err(CaptureInputError::new(
                "mismatched_invocation_id",
                format!(
                    "dsv source_invocation_id={} != record invocation_id={}",
                    d.source_invocation_id, rec.invocation_id
                ),
            ));
        }
        if d.width != rt_w || d.height != rt_h || d.n_planes == 0 {
            return Err(CaptureInputError::new(
                "invalid_dsv_dimensions",
                format!(
                    "dsv {}x{} planes={} incompatible with RTV {rt_w}x{rt_h}",
                    d.width, d.height, d.n_planes
                ),
            ));
        }
        let min_d = min_2d_surface_bytes(d.res_fmt, d.width, d.height, d.row_pitch);
        if (d.pre_bytes.len() as u64) < min_d {
            return Err(CaptureInputError::new(
                "incomplete_dsv_bytes",
                format!("dsv pre={} B < min {} B", d.pre_bytes.len(), min_d),
            ));
        }
    }

    // Validate descriptor-table slots (same invocation + no duplicates + full integrity + required slots)
    let mut seen_slots: BTreeSet<u32> = BTreeSet::new();
    for s in &rec.slots {
        if s.source_invocation_id != rec.invocation_id {
            return Err(CaptureInputError::new(
                "mismatched_invocation_id",
                format!(
                    "slot {} source_invocation_id={} != record invocation_id={}",
                    s.meta.heap_slot, s.source_invocation_id, rec.invocation_id
                ),
            ));
        }
        if !seen_slots.insert(s.meta.heap_slot) {
            return Err(CaptureInputError::new(
                "duplicate_heap_slot",
                format!("duplicate heap_slot {} in foliage MS capture", s.meta.heap_slot),
            ));
        }
        validate_slot_meta_and_byte_len(&s.meta, s.pre_bytes.len() as u64)?;
    }
    for &(w, rel) in REQUIRED_FOLIAGE_TABLE_SLOTS {
        let base_bytes = rec.root_words[w];
        if base_bytes == 0 {
            return Err(CaptureInputError::new(
                "ms_missing_table_slot",
                format!("root_words[{w}] is 0; required table slot {w}:{rel} cannot resolve"),
            ));
        }
        let want = (base_bytes >> 5).saturating_add(rel);
        if !seen_slots.contains(&want) {
            return Err(CaptureInputError::new(
                "ms_missing_table_slot",
                format!("missing required foliage MS table slot {w}:{rel} (heap_slot={want})"),
            ));
        }
    }

    // Validate samplers (same invocation + range < 2048 + no duplicates + required slot 64)
    let mut seen_samps: BTreeSet<u32> = BTreeSet::new();
    for s in &rec.samplers {
        if s.source_invocation_id != rec.invocation_id {
            return Err(CaptureInputError::new(
                "mismatched_invocation_id",
                format!(
                    "sampler {} source_invocation_id={} != record invocation_id={}",
                    s.desc.slot, s.source_invocation_id, rec.invocation_id
                ),
            ));
        }
        if s.desc.slot >= SAMPLER_HEAP_LIMIT {
            return Err(CaptureInputError::new(
                "invalid_sampler_slot",
                format!("sampler slot {} >= {SAMPLER_HEAP_LIMIT}", s.desc.slot),
            ));
        }
        if !seen_samps.insert(s.desc.slot) {
            return Err(CaptureInputError::new(
                "duplicate_sampler_slot",
                format!("duplicate sampler slot {}", s.desc.slot),
            ));
        }
    }
    for &req_s in REQUIRED_FOLIAGE_SAMPLER_SLOTS {
        if !seen_samps.contains(&req_s) {
            return Err(CaptureInputError::new(
                "ms_missing_sampler_slot",
                format!("missing required vegetation MS sampler slot {req_s}"),
            ));
        }
    }

    Ok(dm)
}

/// Serializes a validated, same-invocation live-readback `FoliageMsInvocationRecord` into
/// 06's existing reusable offline boundary format (`G6MSPLAN1`, using existing `G6CAP1` primitive
/// lines — zero invented production capture format).
///
/// Strictly rejects `PlanOnlyNotCaptured`, missing `dispatch_mesh`, mismatched `invocation_id`,
/// missing required resources, or truncated buffers BEFORE creating any files.
#[allow(dead_code)]
pub fn write_foliage_ms_offline_boundary(
    out_dir: &Path,
    oracle_pak_path: &Path,
    rec: &FoliageMsInvocationRecord,
) -> Result<std::path::PathBuf, CaptureInputError> {
    let dm = validate_foliage_ms_invocation(rec)?;
    std::fs::create_dir_all(out_dir).map_err(|e| {
        CaptureInputError::new(
            "io_error",
            format!("create_dir_all({}): {e}", out_dir.display()),
        )
    })?;

    let t3 = rec.t3_root_srv.as_ref().unwrap();
    let t3_name = "root_srv_t3.bin";
    std::fs::write(out_dir.join(t3_name), &t3.data)
        .map_err(|e| CaptureInputError::new("io_error", format!("write {t3_name}: {e}")))?;

    let mut man = String::with_capacity(4096);
    let _ = writeln!(man, "# G6MSPLAN1");
    let _ = writeln!(
        man,
        "# producer=diag_foliage_ms_capture invocation_id={} gfx_prog_hash={:#018x} format=reuses_06_G6MSPLAN1",
        rec.invocation_id, rec.gfx_prog_hash
    );
    let _ = writeln!(man, "name={}", rec.plan_name);
    let _ = writeln!(man, "oracle_pak={}", oracle_pak_path.display());
    let _ = writeln!(man, "ms_key={}", rec.ms_key_hex.to_ascii_lowercase());
    let _ = writeln!(man, "ps_key={}", rec.ps_key_hex.to_ascii_lowercase());
    let _ = writeln!(man, "dispatch_mesh={},{},{}", dm[0], dm[1], dm[2]);
    let rw: Vec<String> = rec.root_words.iter().map(|w| w.to_string()).collect();
    let _ = writeln!(man, "root_words={}", rw.join(","));
    let _ = writeln!(man, "root_srv_bin={},{},{}", t3.slot, t3_name, t3.byte_bias);
    let _ = writeln!(man, "check_t3_ud31_bias=1");
    let _ = writeln!(
        man,
        "viewport={},{},{},{},{},{}",
        rec.viewport[0],
        rec.viewport[1],
        rec.viewport[2],
        rec.viewport[3],
        rec.viewport[4],
        rec.viewport[5]
    );

    let mut rtvs_sorted = rec.rtvs.clone();
    rtvs_sorted.sort_by_key(|r| r.rtv_idx);
    for r in &rtvs_sorted {
        let pre_n = format!("rtv_{}_pre.bin", r.rtv_idx);
        let post_n = format!("rtv_{}_post.bin", r.rtv_idx);
        std::fs::write(out_dir.join(&pre_n), &r.pre_bytes)
            .map_err(|e| CaptureInputError::new("io_error", format!("write {pre_n}: {e}")))?;
        std::fs::write(out_dir.join(&post_n), &r.post_bytes)
            .map_err(|e| CaptureInputError::new("io_error", format!("write {post_n}: {e}")))?;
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
            pre_n,
            post_n
        );
    }

    if let Some(ref d) = rec.dsv {
        let dsv_n = "dsv_pre.bin";
        std::fs::write(out_dir.join(dsv_n), &d.pre_bytes)
            .map_err(|e| CaptureInputError::new("io_error", format!("write {dsv_n}: {e}")))?;
        let _ = writeln!(
            man,
            "dsv={},{},{},{},{},{},{},{}",
            d.res_fmt, d.view_fmt, d.width, d.height, d.mip_slice, d.row_pitch, d.n_planes, dsv_n
        );
    }

    for s in &rec.samplers {
        let d = &s.desc;
        let _ = writeln!(
            man,
            "sampler={},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            d.slot,
            d.filter,
            d.addr_u,
            d.addr_v,
            d.addr_w,
            d.mip_lod_bias_bits,
            d.max_anisotropy,
            d.comparison,
            d.border_bits[0],
            d.border_bits[1],
            d.border_bits[2],
            d.border_bits[3],
            d.min_lod_bits,
            d.max_lod_bits
        );
    }

    for s in &rec.slots {
        let pre_n = format!("slot_{}_pre.bin", s.meta.heap_slot);
        std::fs::write(out_dir.join(&pre_n), &s.pre_bytes)
            .map_err(|e| CaptureInputError::new("io_error", format!("write {pre_n}: {e}")))?;
        let line = format_g6cap1_slot_line(&s.meta, &pre_n, "-", s.srv_swizzle, s.res_id);
        let _ = writeln!(man, "{line}");
    }

    let _ = writeln!(man, "require_table_slots=0:28+147,1:8,2:0");
    let _ = writeln!(man, "require_sampler_slots=64");

    let plan_path = out_dir.join("ms_replay_boundary.txt");
    std::fs::write(&plan_path, man.as_bytes())
        .map_err(|e| CaptureInputError::new("io_error", format!("write boundary manifest: {e}")))?;
    Ok(plan_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag_capture_inputs::{VIEW_DIM_BUFFER, VIEW_DIM_TEX2D};

    fn resolve_shader_verify_exe() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("GTA6_SHADER_VERIFY_EXE") {
            let pb = std::path::PathBuf::from(p);
            if pb.is_file() {
                return pb;
            }
        }
        let ws = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        for rel in [
            "target/release/shader_verify.exe",
            "target/debug/shader_verify.exe",
        ] {
            let cand = ws.join(rel);
            if cand.is_file() {
                return cand;
            }
        }
        ws.join("target/release/shader_verify.exe")
    }

    fn resolve_readonly_w64_pak() -> std::path::PathBuf {
        let ws = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("shaders.w64.dxil.pak");
        if ws.is_file() {
            return ws;
        }
        ws
    }

    fn own_run_dir(sub: &str) -> std::path::PathBuf {
        let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("build")
            .join("hlsl_capture_runs")
            .join(sub);
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn run_fixed_06_verifier(args: &[&str]) -> (i32, String) {
        let exe = resolve_shader_verify_exe();
        let out = std::process::Command::new(&exe)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("invoke shader_verify.exe at {}: {e}", exe.display()));
        let code = out.status.code().unwrap_or(-1);
        let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
        combined.push_str(&String::from_utf8_lossy(&out.stderr));
        (code, combined)
    }

    fn mk_valid_foliage_record(inv_id: u64) -> FoliageMsInvocationRecord {
        let mut root_words = [0u32; 36];
        root_words[0] = 100u32 << 5; // table0_base = 100 -> +28=128, +147=247
        root_words[1] = 20u32 << 5;  // table1_base = 20  -> +8=28
        root_words[2] = 300u32 << 5; // table2_base = 300 -> +0=300
        root_words[31] = 0;          // ud[31] = t3 byte_bias = 0

        let mk_cbv = |slot: u32, rid: u32| FoliageSlotBlob {
            source_invocation_id: inv_id,
            meta: SlotDescriptorMeta {
                heap_slot: slot,
                live: true,
                is_uav: false,
                res_dim: 1,
                res_fmt: 0,
                view_dim: VIEW_DIM_BUFFER,
                view_fmt: 39,
                width: 512,
                height: 1,
                depth_or_array: 1,
                mip_levels: 1,
                first_elem: 0,
                num_elems: 128,
                stride: 0,
                raw_flags: 1,
                mip_slice: 0,
                first_slice: 0,
                plane_slice: 0,
                row_pitch: 512,
                slice_pitch: 512,
                copy_bytes: 512,
            },
            srv_swizzle: 5768,
            res_id: rid,
            pre_bytes: vec![0x11u8; 512],
        };

        let terrain_tex = FoliageSlotBlob {
            source_invocation_id: inv_id,
            meta: SlotDescriptorMeta {
                heap_slot: 247,
                live: true,
                is_uav: false,
                res_dim: 3,
                res_fmt: 41,
                view_dim: VIEW_DIM_TEX2D,
                view_fmt: 41,
                width: 4,
                height: 4,
                depth_or_array: 1,
                mip_levels: 1,
                first_elem: 0,
                num_elems: 0,
                stride: 0,
                raw_flags: 0,
                mip_slice: 0,
                first_slice: 0,
                plane_slice: 0,
                row_pitch: 256,
                slice_pitch: 1024,
                copy_bytes: 1024,
            },
            srv_swizzle: 5768,
            res_id: 2,
            pre_bytes: vec![0x22u8; 1024],
        };

        let mk_rtv = |idx: u32, fmt: u32| FoliageRtvBlob {
            source_invocation_id: inv_id,
            rtv_idx: idx,
            res_fmt: fmt,
            view_fmt: fmt,
            width: 4,
            height: 4,
            mip_slice: 0,
            row_pitch: 256,
            pre_bytes: vec![0x33u8; 1024],
            post_bytes: vec![0x44u8; 1024],
        };

        FoliageMsInvocationRecord {
            plan_name: "fea815e9d5c0_plus_09c00fcc9019_own_sample".to_string(),
            invocation_id: inv_id,
            gfx_prog_hash: 0x126aa6d55750abd4,
            ms_key_hex: TARGET_FOLIAGE_MS_KEY.to_string(),
            ps_key_hex: TARGET_FOLIAGE_PS_KEY.to_string(),
            capture_state: FoliageMsCaptureState::LiveGpuReadbackCompleted {
                invocation_id: inv_id,
            },
            dispatch_mesh: Some([4, 1, 1]),
            root_words,
            t3_root_srv: Some(FoliageRootSrvBlob {
                source_invocation_id: inv_id,
                slot: 3,
                gpu_va_aligned: 0x0001_0000_0000_1000,
                byte_bias: 0,
                data: vec![0x55u8; 256],
            }),
            viewport: [0.0, 0.0, 4.0, 4.0, 0.0, 1.0],
            rtvs: vec![mk_rtv(0, 28), mk_rtv(1, 28), mk_rtv(2, 34)],
            dsv: Some(FoliageDsvBlob {
                source_invocation_id: inv_id,
                res_fmt: 39,
                view_fmt: 40,
                width: 4,
                height: 4,
                mip_slice: 0,
                row_pitch: 256,
                n_planes: 1,
                pre_bytes: vec![0x66u8; 1024],
            }),
            slots: vec![mk_cbv(128, 1), terrain_tex, mk_cbv(28, 3), mk_cbv(300, 4)],
            samplers: vec![FoliageSamplerBlob {
                source_invocation_id: inv_id,
                desc: G6Cap1SamplerRecord {
                    slot: 64,
                    filter: 21,
                    addr_u: 3,
                    addr_v: 3,
                    addr_w: 3,
                    mip_lod_bias_bits: 0,
                    max_anisotropy: 1,
                    comparison: 1,
                    border_bits: [0; 4],
                    min_lod_bits: 0,
                    max_lod_bits: 1094713344,
                },
            }],
        }
    }

    #[test]
    fn foliage_ms_disabled_and_count_limit_gate() {
        assert_eq!(
            evaluate_foliage_ms_capture_gate(
                false,
                true,
                TARGET_FOLIAGE_MS_KEY,
                TARGET_FOLIAGE_PS_KEY,
                30,
                30,
                0,
                1
            ),
            CaptureGateDecision::Disabled
        );
        assert_eq!(
            evaluate_foliage_ms_capture_gate(
                true,
                false,
                TARGET_FOLIAGE_MS_KEY,
                TARGET_FOLIAGE_PS_KEY,
                30,
                30,
                0,
                1
            ),
            CaptureGateDecision::Disabled
        );
        assert_eq!(
            evaluate_foliage_ms_capture_gate(
                true,
                true,
                TARGET_FOLIAGE_MS_KEY,
                "02d5916289fd556b25665d8a47eb2b38",
                30,
                30,
                0,
                1
            ),
            CaptureGateDecision::UnmatchedKey
        );
        assert_eq!(
            evaluate_foliage_ms_capture_gate(
                true,
                true,
                TARGET_FOLIAGE_MS_KEY,
                TARGET_FOLIAGE_PS_KEY,
                30,
                30,
                0,
                1
            ),
            CaptureGateDecision::Capture { capture_index: 1 }
        );
        assert_eq!(
            evaluate_foliage_ms_capture_gate(
                true,
                true,
                TARGET_FOLIAGE_MS_KEY,
                TARGET_FOLIAGE_PS_KEY,
                31,
                30,
                1,
                1
            ),
            CaptureGateDecision::CountLimitReached
        );
    }

    #[test]
    fn foliage_ms_producer_rejects_plan_only_mismatched_call_unwired_dispatch_and_bad_inputs() {
        let base = mk_valid_foliage_record(42);
        assert_eq!(validate_foliage_ms_invocation(&base).unwrap(), [4, 1, 1]);

        // 1) Plan-only MUST NEVER be written as captured
        let mut plan_only = base.clone();
        plan_only.capture_state = FoliageMsCaptureState::PlanOnlyNotCaptured;
        assert_eq!(
            validate_foliage_ms_invocation(&plan_only).unwrap_err().code,
            "plan_only_not_captured"
        );

        // 2) Unwired DispatchMesh(gx,gy,gz) MUST NOT fabricate [1,1,1]
        let mut no_dm = base.clone();
        no_dm.dispatch_mesh = None;
        assert_eq!(
            validate_foliage_ms_invocation(&no_dm).unwrap_err().code,
            "unwired_dispatch_mesh_args"
        );

        // 3) Same-call enforcement: t3 from another invocation -> mismatched_invocation_id
        let mut cross_t3 = base.clone();
        cross_t3.t3_root_srv.as_mut().unwrap().source_invocation_id = 99;
        assert_eq!(
            validate_foliage_ms_invocation(&cross_t3).unwrap_err().code,
            "mismatched_invocation_id"
        );

        // 4) Same-call enforcement: RTV from another invocation -> mismatched_invocation_id
        let mut cross_rtv = base.clone();
        cross_rtv.rtvs[1].source_invocation_id = 77;
        assert_eq!(
            validate_foliage_ms_invocation(&cross_rtv).unwrap_err().code,
            "mismatched_invocation_id"
        );

        // 5) t3 byte_bias != root_words[31] -> t3_bias_mismatch
        let mut bad_bias = base.clone();
        bad_bias.root_words[31] = 8;
        assert_eq!(
            validate_foliage_ms_invocation(&bad_bias).unwrap_err().code,
            "t3_bias_mismatch"
        );

        // 6) DispatchMesh > 65535 -> dispatch_mesh_limit_exceeded
        let mut oob_dm = base.clone();
        oob_dm.dispatch_mesh = Some([300, 300, 1]);
        assert_eq!(
            validate_foliage_ms_invocation(&oob_dm).unwrap_err().code,
            "dispatch_mesh_limit_exceeded"
        );

        // 7) Truncated RTV pre_bytes -> incomplete_rtv_bytes
        let mut trunc_rtv = base.clone();
        trunc_rtv.rtvs[0].pre_bytes.truncate(128);
        assert_eq!(
            validate_foliage_ms_invocation(&trunc_rtv).unwrap_err().code,
            "incomplete_rtv_bytes"
        );

        // 8) Missing required sampler 64 -> ms_missing_sampler_slot
        let mut no_samp = base.clone();
        no_samp.samplers.clear();
        assert_eq!(
            validate_foliage_ms_invocation(&no_samp).unwrap_err().code,
            "ms_missing_sampler_slot"
        );

        // 9) Missing required table slot 0:147 (slot 247) -> ms_missing_table_slot
        let mut no_247 = base.clone();
        no_247.slots.retain(|s| s.meta.heap_slot != 247);
        assert_eq!(
            validate_foliage_ms_invocation(&no_247).unwrap_err().code,
            "ms_missing_table_slot"
        );
    }

    #[test]
    fn roundtrip_foliage_ms_ps_to_fixed_06_receiver() {
        let verifier = resolve_shader_verify_exe();
        assert!(
            verifier.is_file(),
            "shader_verify.exe missing at {} (build `-p shader_verify` first)",
            verifier.display()
        );
        let pak_path = resolve_readonly_w64_pak();
        assert!(
            pak_path.is_file(),
            "read-only w64 pak missing at {}",
            pak_path.display()
        );

        let root = own_run_dir("item2_foliage_ms");
        let rec = mk_valid_foliage_record(101);
        let pak = pak_path.as_path();

        // 1) Positive round-trip -> fixed 06 --plan-ms-replay returns exit 3
        //    (UNSUPPORTED_STAGE / ms_dispatch_mesh_unexecuted, command_plan_ready=true, overall_pass=false!)
        let ok_dir = root.join("ok_foliage");
        let plan_ok = write_foliage_ms_offline_boundary(&ok_dir, pak, &rec).unwrap();
        let j_ok = root.join("ok_foliage.json");
        let (c_ok, l_ok) = run_fixed_06_verifier(&[
            "--plan-ms-replay",
            plan_ok.to_str().unwrap(),
            "--json-out",
            j_ok.to_str().unwrap(),
        ]);
        assert_eq!(c_ok, 3, "Positive foliage MS boundary must return UNSUPPORTED_STAGE (exit 3): {l_ok}");
        let jtxt = std::fs::read_to_string(&j_ok).unwrap();
        assert!(jtxt.contains("\"status\": \"UNSUPPORTED_STAGE\""), "{jtxt}");
        assert!(jtxt.contains("\"reason_code\": \"ms_dispatch_mesh_unexecuted\""), "{jtxt}");
        assert!(jtxt.contains("\"command_plan_ready\": true"), "{jtxt}");
        assert!(jtxt.contains("\"dispatch_mesh_executed\": false"), "{jtxt}");
        assert!(jtxt.contains("\"overall_pass\": false"), "{jtxt}");

        let ok_manifest = std::fs::read_to_string(&plan_ok).unwrap();

        // Helper to test mutated serialized manifests against fixed 06 receiver
        let run_mut = |tag: &str, new_text: String, expect_exit: i32, expect_reason: &str| {
            let mpath = ok_dir.join(format!("{tag}.txt"));
            let jpath = root.join(format!("{tag}.json"));
            std::fs::write(&mpath, new_text).unwrap();
            let (code, log) = run_fixed_06_verifier(&[
                "--plan-ms-replay",
                mpath.to_str().unwrap(),
                "--json-out",
                jpath.to_str().unwrap(),
            ]);
            assert_eq!(code, expect_exit, "{tag} expected exit {expect_exit}, got {code}: {log}");
            let jt = std::fs::read_to_string(&jpath).unwrap();
            assert!(
                jt.contains(expect_reason),
                "{tag} expected reason {expect_reason}, got:\n{jt}"
            );
        };

        // 2) Negative: remove t3 root_srv_bin -> exit 2 ms_missing_root_srv
        let no_t3: String = ok_manifest
            .lines()
            .filter(|l| !l.starts_with("root_srv_bin="))
            .collect::<Vec<_>>()
            .join("\n");
        run_mut("neg_no_t3", no_t3, 2, "ms_missing_root_srv");

        // 3) Negative: dispatch_mesh exceeds 65535 -> exit 1 ms_dispatch_limit_exceeded
        run_mut(
            "neg_dm_oob",
            ok_manifest.replace("dispatch_mesh=4,1,1", "dispatch_mesh=300,300,1"),
            1,
            "ms_dispatch_limit_exceeded",
        );

        // 4) Negative: drop rtv=2 (only 2 RTVs for 3-RTV PS) -> exit 1 ms_rtv_count_mismatch
        let two_rtvs: String = ok_manifest
            .lines()
            .filter(|l| !l.starts_with("rtv=2,"))
            .collect::<Vec<_>>()
            .join("\n");
        run_mut("neg_2rtv", two_rtvs, 1, "ms_rtv_count_mismatch");

        // 5) Negative: drop required table slot 247 -> exit 2 ms_missing_table_slot
        let no_247: String = ok_manifest
            .lines()
            .filter(|l| !l.starts_with("slot=247,"))
            .collect::<Vec<_>>()
            .join("\n");
        run_mut("neg_no_247", no_247, 2, "ms_missing_table_slot");

        // 6) Negative: drop required sampler 64 -> exit 2 ms_missing_sampler_slot
        let no_s64: String = ok_manifest
            .lines()
            .filter(|l| !l.starts_with("sampler=64,"))
            .collect::<Vec<_>>()
            .join("\n");
        run_mut("neg_no_s64", no_s64, 2, "ms_missing_sampler_slot");

        // 7) Negative: mismatched PS (02d59162...) -> exit 1 ms_ps_linkage_mismatch
        run_mut(
            "neg_bad_ps",
            ok_manifest.replace(TARGET_FOLIAGE_PS_KEY, "02d5916289fd556b25665d8a47eb2b38"),
            1,
            "ms_ps_linkage_mismatch",
        );

        // 8) Negative: truncated texture slot_247_pre.bin -> exit 2 incomplete_slot_pre_file
        let tr_dir = root.join("neg_trunc_247");
        let plan_tr = write_foliage_ms_offline_boundary(&tr_dir, pak, &rec).unwrap();
        std::fs::write(tr_dir.join("slot_247_pre.bin"), vec![0x99u8; 64]).unwrap();
        let j_tr = root.join("neg_trunc_247.json");
        let (c_tr, l_tr) = run_fixed_06_verifier(&[
            "--plan-ms-replay",
            plan_tr.to_str().unwrap(),
            "--json-out",
            j_tr.to_str().unwrap(),
        ]);
        assert_eq!(c_tr, 2, "Truncated slot_247 must fail as MISSING_INPUT: {l_tr}");
        assert!(
            std::fs::read_to_string(&j_tr)
                .unwrap()
                .contains("incomplete_slot_pre_file")
        );
    }
}
