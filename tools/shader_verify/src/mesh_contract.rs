//! Clean-room Mesh Shader (`MS`) independent replay capability triage, `PSV0`/`OSG1`/`PSG1`
//! contract verification, `MS -> PS` signature linkage, and minimal CPU meshlet output comparator.
//!
//! Full-library audit (`0.1.3b` / `shaders.w64.dxil.pak`):
//! - `4,747` unique `MS` (`9,282` raw entries, incl. vegetation `GBuffer 3RTV` MS).
//! - 100% have `PayloadSizeInBytes == 0` (ZERO Amplification Shaders), `WaveSize == 0`,
//!   `PSG1 len == 0`, `Raytracing_Tier_1_1 == false`, `OutputTopology == 2` (triangle),
//!   `NumThreads == (128, 1, 1)`, `MaxOutputVertices in {96, 128}`, `MaxOutputPrimitives == 128`.
//! - Live D3D12 `DispatchMesh` replay + `G6CAP1` meshlet capture is NOT yet wired in `replay.rs`;
//!   this module provides:
//!   1. Honest capability triage (`ms_contract_mismatch`, `ms_ps_linkage_mismatch`,
//!      `ms_as_payload_replay_unsupported`, `rayquery_tlas_replay_unsupported`,
//!      `warp_wavesize_unsupported`, and `ms_dispatch_mesh_unsupported` with `contract_ready=true`);
//!   2. Deterministic binary readback wire contract (`G6MS`) and CPU equivalence comparator
//!      (`--verify-mesh-fixture <manifest.txt>`) covering `SetMeshOutputCounts` bounds,
//!      OOB primitive vertex index checks, `SV_CullPrimitive` cull-mask agreement, exact
//!      topology index agreement, and typed §7.4 `R32Float` + bit-exact `u32`/`i32`
//!      vertex (`OSG1`) & primitive (`PSG1`) attribute verification.

use anyhow::{Context, Result, bail, ensure};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::batch::json_escape;
use crate::metrics::DiffSample;
use crate::preflight::{
    DxbcStaticInfo, DxilStage, MeshStaticInfo, SigElement, WARP_MAX_WAVE_SIZE,
    check_ms_contract_vs_oracle, check_ms_to_ps_linkage, inspect_dxbc_static,
};

/// Magic header for deterministic offline Mesh Shader output readback buffers.
pub const MESHLET_BIN_MAGIC: &[u8; 4] = b"G6MS";
/// Flag bit 0: per-primitive `SV_CullPrimitive` mask (`prim_count` bytes, 0=alive, non-zero=culled).
pub const MESHLET_FLAG_HAS_CULL_MASK: u32 = 1 << 0;
/// Flag bit 1: per-primitive attribute payload (`PSG1`, `prim_count * prim_stride_bytes` bytes).
pub const MESHLET_FLAG_HAS_PRIM_ATTRS: u32 = 1 << 1;

/// Replay capability classification for a Mesh Shader pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshCapabilityDecision {
    pub status_tag: &'static str, // "FAIL" | "UNSUPPORTED_STAGE" | "UNSUPPORTED_CAPABILITY"
    pub reason_code: &'static str,
    pub needs_hw: bool,
    pub replay_capability: &'static str,
    pub contract_ready: bool,
    pub detail: String,
}

/// Classifies an Oracle/Candidate Mesh Shader pair offline without touching any D3D12 device.
///
/// Order of checks ensures genuine static contract or `MS -> PS` linkage failures are always
/// caught as `FAIL` BEFORE reporting pending `DispatchMesh` replay support!
pub fn classify_mesh_shader(
    ora: &DxbcStaticInfo,
    cand: &DxbcStaticInfo,
    ps_opt: Option<&DxbcStaticInfo>,
    is_warp: bool,
    oracle_live_post: bool,
) -> MeshCapabilityDecision {
    let contract_errs = check_ms_contract_vs_oracle(ora, cand);
    if !contract_errs.is_empty() {
        return MeshCapabilityDecision {
            status_tag: "FAIL",
            reason_code: "ms_contract_mismatch",
            needs_hw: false,
            replay_capability: "static_contract_failed",
            contract_ready: false,
            detail: contract_errs.join("; "),
        };
    }

    if let Some(ps) = ps_opt {
        let link_errs = check_ms_to_ps_linkage(cand, ps);
        if !link_errs.is_empty() {
            return MeshCapabilityDecision {
                status_tag: "FAIL",
                reason_code: "ms_ps_linkage_mismatch",
                needs_hw: false,
                replay_capability: "ms_ps_linkage_failed",
                contract_ready: false,
                detail: link_errs.join("; "),
            };
        }
    }

    let payload_bytes = ora
        .ms_info
        .map_or(0, |m| m.payload_size_bytes)
        .max(cand.ms_info.map_or(0, |m| m.payload_size_bytes));
    if payload_bytes > 0 {
        return MeshCapabilityDecision {
            status_tag: "UNSUPPORTED_STAGE",
            reason_code: "ms_as_payload_replay_unsupported",
            needs_hw: false,
            replay_capability: "requires_amplification_shader_payload",
            contract_ready: false,
            detail: format!(
                "Mesh Shader declares AS payload_size_bytes={payload_bytes} > 0 (Amplification Shader payload replay not supported)"
            ),
        };
    }

    if ora.uses_raytracing_tier_1_1() || cand.uses_raytracing_tier_1_1() {
        return MeshCapabilityDecision {
            status_tag: "UNSUPPORTED_CAPABILITY",
            reason_code: "rayquery_tlas_replay_unsupported",
            needs_hw: true,
            replay_capability: "requires_raytracing_tlas_hw",
            contract_ready: false,
            detail: "Mesh Shader uses Raytracing Tier 1.1 (SFI0_RAYTRACING_TIER_1_1); TLAS replay requires hardware GPU"
                .to_string(),
        };
    }

    if is_warp {
        let cand_too_wide = cand.required_wave_size() > WARP_MAX_WAVE_SIZE;
        let ora_too_wide = !oracle_live_post && ora.required_wave_size() > WARP_MAX_WAVE_SIZE;
        if cand_too_wide || ora_too_wide {
            return MeshCapabilityDecision {
                status_tag: "UNSUPPORTED_CAPABILITY",
                reason_code: "warp_wavesize_unsupported",
                needs_hw: true,
                replay_capability: "requires_hw_wave_size",
                contract_ready: true,
                detail: format!(
                    "WARP supports max WaveSize={}, but MS requires oracle_wave={} cand_wave={}",
                    WARP_MAX_WAVE_SIZE,
                    ora.required_wave_size(),
                    cand.required_wave_size()
                ),
            };
        }
    }

    let ms_summary = ora
        .ms_info
        .map(|m| {
            format!(
                "topo={} max_v={} max_p={} threads={}x{}x{} payload=0B wave_ops={}",
                m.output_topology_str(),
                m.max_output_vertices,
                m.max_output_primitives,
                m.num_threads[0],
                m.num_threads[1],
                m.num_threads[2],
                ora.uses_wave_ops()
            )
        })
        .unwrap_or_else(|| "psv0=absent".to_string());

    MeshCapabilityDecision {
        status_tag: "UNSUPPORTED_STAGE",
        reason_code: "ms_dispatch_mesh_unsupported",
        needs_hw: false,
        replay_capability: "standalone_dispatch_mesh_no_as",
        contract_ready: true,
        detail: format!(
            "Mesh Shader static contract verified ({ms_summary}), but live D3D12 MeshPsoStream + DispatchMesh replay & G6CAP1 meshlet capture are pending; use --verify-mesh-fixture for offline meshlet output verification"
        ),
    }
}

/// Formats structured `preflight.ms_info` JSON for single-item & batch reports.
pub fn format_ms_info_json(
    info: &DxbcStaticInfo,
    replay_capability: &str,
    contract_ready: bool,
) -> String {
    let m = info.ms_info.unwrap_or(MeshStaticInfo {
        group_shared_bytes: 0,
        payload_size_bytes: 0,
        max_output_vertices: 0,
        max_output_primitives: 0,
        output_topology: 0,
        num_threads: [0, 0, 0],
        sig_prim_vectors: 0,
    });
    format!(
        "{{\"payload_bytes\":{},\"max_verts\":{},\"max_prims\":{},\"topology\":\"{}\",\"num_threads\":[{},{},{}],\"group_shared_bytes\":{},\"uses_wave_ops\":{},\"osg1_count\":{},\"psg1_count\":{},\"osg1_tightly_packed\":{},\"replay_capability\":\"{}\",\"contract_ready\":{}}}",
        m.payload_size_bytes,
        m.max_output_vertices,
        m.max_output_primitives,
        m.output_topology_str(),
        m.num_threads[0],
        m.num_threads[1],
        m.num_threads[2],
        m.group_shared_bytes,
        info.uses_wave_ops(),
        info.osg1.len(),
        info.psg1.len(),
        info.osg1_tightly_packed,
        json_escape(replay_capability),
        contract_ready
    )
}

/// One typed attribute inside a Mesh Shader vertex (`OSG1`) or primitive (`PSG1`) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshletAttrSpec {
    pub semantic_name: String,
    pub semantic_index: u32,
    pub component_count: u8, // 1..=4
    pub comp_type: u32,      // 1=u32, 2=i32, 3=f32
    pub byte_offset: usize,
}

impl MeshletAttrSpec {
    pub fn comp_type_str(&self) -> &'static str {
        match self.comp_type {
            1 => "u32",
            2 => "i32",
            3 => "f32",
            _ => "raw",
        }
    }
}

/// Complete meshlet output contract (derived from DXBC `PSV0`/`OSG1`/`PSG1` or fixture manifest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshletContract {
    pub max_output_vertices: u32,
    pub max_output_primitives: u32,
    pub output_topology: u8, // 1=line (2 verts/prim), 2=triangle (3 verts/prim)
    pub vertex_attrs: Vec<MeshletAttrSpec>,
    pub vertex_stride_bytes: usize,
    pub prim_attrs: Vec<MeshletAttrSpec>,
    pub prim_stride_bytes: usize,
}

impl MeshletContract {
    pub fn verts_per_prim(&self) -> usize {
        match self.output_topology {
            1 => 2,
            2 => 3,
            _ => 0,
        }
    }

    pub fn topology_str(&self) -> &'static str {
        match self.output_topology {
            1 => "line",
            2 => "triangle",
            _ => "unknown",
        }
    }

    pub fn from_attrs(
        max_output_vertices: u32,
        max_output_primitives: u32,
        output_topology: u8,
        vertex_defs: &[(String, u32, u8, u32)],
        prim_defs: &[(String, u32, u8, u32)],
    ) -> Result<Self> {
        ensure!(
            matches!(output_topology, 1 | 2),
            "unsupported MS output_topology={} (expected 1=line or 2=triangle)",
            output_topology
        );
        ensure!(
            max_output_vertices > 0 && max_output_vertices <= 256,
            "invalid MS max_output_vertices={} (must be 1..=256)",
            max_output_vertices
        );
        ensure!(
            max_output_primitives > 0 && max_output_primitives <= 256,
            "invalid MS max_output_primitives={} (must be 1..=256)",
            max_output_primitives
        );
        let build_list = |defs: &[(String, u32, u8, u32)]| -> Result<(Vec<MeshletAttrSpec>, usize)> {
            let mut out = Vec::with_capacity(defs.len());
            let mut off = 0usize;
            for (name, idx, cnt, ctype) in defs {
                ensure!(
                    (1..=4).contains(cnt),
                    "invalid component count {} for {}{}",
                    cnt,
                    name,
                    idx
                );
                out.push(MeshletAttrSpec {
                    semantic_name: name.clone(),
                    semantic_index: *idx,
                    component_count: *cnt,
                    comp_type: *ctype,
                    byte_offset: off,
                });
                off += (*cnt as usize) * 4;
            }
            Ok((out, off))
        };
        let (vertex_attrs, vertex_stride_bytes) = build_list(vertex_defs)?;
        let (prim_attrs, prim_stride_bytes) = build_list(prim_defs)?;
        ensure!(
            vertex_stride_bytes > 0,
            "MeshletContract must declare at least one vertex attribute"
        );
        Ok(Self {
            max_output_vertices,
            max_output_primitives,
            output_topology,
            vertex_attrs,
            vertex_stride_bytes,
            prim_attrs,
            prim_stride_bytes,
        })
    }

    /// Derives a `MeshletContract` directly from a real DXBC Mesh Shader (`PSV0` + `OSG1` + `PSG1`).
    pub fn from_dxbc(info: &DxbcStaticInfo) -> Result<Self> {
        ensure!(
            info.stage == DxilStage::Mesh,
            "expected Mesh Shader (MS) DXBC, got {}",
            info.stage.as_str()
        );
        let ms = info
            .ms_info
            .ok_or_else(|| anyhow::anyhow!("MS DXBC missing PSV0 MeshStaticInfo"))?;
        let sig_to_defs = |sigs: &[SigElement], skip_cull: bool| -> Vec<(String, u32, u8, u32)> {
            let mut sorted: Vec<&SigElement> = sigs.iter().collect();
            sorted.sort_by_key(|e| (e.register, e.mask.trailing_zeros()));
            let mut defs = Vec::new();
            for e in sorted {
                if skip_cull && e.semantic_name.eq_ignore_ascii_case("SV_CullPrimitive") {
                    continue;
                }
                let cnt = (e.mask & 0x0F).count_ones() as u8;
                if cnt == 0 {
                    continue;
                }
                defs.push((e.semantic_name.clone(), e.semantic_index, cnt, e.comp_type));
            }
            defs
        };
        let vdefs = sig_to_defs(&info.osg1, false);
        let pdefs = sig_to_defs(&info.psg1, true);
        Self::from_attrs(
            ms.max_output_vertices as u32,
            ms.max_output_primitives as u32,
            ms.output_topology,
            &vdefs,
            &pdefs,
        )
    }
}

/// Packs a deterministic `G6MS` meshlet output binary buffer for clean-room fixtures & tests.
#[allow(dead_code)]
pub fn pack_meshlet_output(
    vert_count: u32,
    prim_count: u32,
    vertex_bytes: &[u8],
    prim_indices: &[u32],
    cull_mask: Option<&[u8]>,
    prim_attr_bytes: Option<&[u8]>,
) -> Vec<u8> {
    let mut flags = 0u32;
    if cull_mask.is_some() {
        flags |= MESHLET_FLAG_HAS_CULL_MASK;
    }
    if prim_attr_bytes.is_some() {
        flags |= MESHLET_FLAG_HAS_PRIM_ATTRS;
    }
    let mut out = Vec::with_capacity(
        16 + vertex_bytes.len()
            + prim_indices.len() * 4
            + cull_mask.map_or(0, |c| c.len())
            + prim_attr_bytes.map_or(0, |p| p.len()),
    );
    out.extend_from_slice(MESHLET_BIN_MAGIC);
    out.extend_from_slice(&vert_count.to_le_bytes());
    out.extend_from_slice(&prim_count.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(vertex_bytes);
    for &idx in prim_indices {
        out.extend_from_slice(&idx.to_le_bytes());
    }
    if let Some(cm) = cull_mask {
        out.extend_from_slice(cm);
    }
    if let Some(pa) = prim_attr_bytes {
        out.extend_from_slice(pa);
    }
    out
}

#[derive(Debug)]
struct ParsedMeshletOutput<'a> {
    vert_count: u32,
    prim_count: u32,
    vertex_bytes: &'a [u8],
    prim_indices: Vec<u32>,
    cull_mask: Option<&'a [u8]>,
    prim_attr_bytes: Option<&'a [u8]>,
}

fn parse_meshlet_output<'a>(
    contract: &MeshletContract,
    raw: &'a [u8],
    label: &str,
) -> std::result::Result<ParsedMeshletOutput<'a>, (&'static str, String)> {
    if raw.len() < 16 {
        return Err((
            "meshlet_header_invalid",
            format!("{label} meshlet buffer too short ({} B < 16 B)", raw.len()),
        ));
    }
    if &raw[0..4] != MESHLET_BIN_MAGIC {
        return Err((
            "meshlet_header_invalid",
            format!("{label} meshlet buffer has invalid magic (expected G6MS)"),
        ));
    }
    let vert_count = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    let prim_count = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    let flags = u32::from_le_bytes(raw[12..16].try_into().unwrap());

    if vert_count > contract.max_output_vertices || prim_count > contract.max_output_primitives {
        return Err((
            "meshlet_output_count_overflow",
            format!(
                "{label} SetMeshOutputCounts overflow: verts={}/{} prims={}/{}",
                vert_count, contract.max_output_vertices, prim_count, contract.max_output_primitives
            ),
        ));
    }

    let vpp = contract.verts_per_prim();
    let v_len = (vert_count as usize) * contract.vertex_stride_bytes;
    let idx_count = (prim_count as usize) * vpp;
    let idx_len = idx_count * 4;
    let has_cull = (flags & MESHLET_FLAG_HAS_CULL_MASK) != 0;
    let has_pattr = (flags & MESHLET_FLAG_HAS_PRIM_ATTRS) != 0;
    let cull_len = if has_cull { prim_count as usize } else { 0 };
    let pattr_len = if has_pattr {
        (prim_count as usize) * contract.prim_stride_bytes
    } else {
        0
    };
    let expected = 16 + v_len + idx_len + cull_len + pattr_len;
    if raw.len() != expected {
        return Err((
            "meshlet_buffer_truncated",
            format!(
                "{label} meshlet buffer size {} B != expected {} B (verts={}, prims={}, v_stride={}, p_stride={}, flags=0x{:x})",
                raw.len(),
                expected,
                vert_count,
                prim_count,
                contract.vertex_stride_bytes,
                contract.prim_stride_bytes,
                flags
            ),
        ));
    }

    let mut cur = 16usize;
    let vertex_bytes = &raw[cur..cur + v_len];
    cur += v_len;

    let mut prim_indices = Vec::with_capacity(idx_count);
    for i in 0..idx_count {
        let o = cur + i * 4;
        prim_indices.push(u32::from_le_bytes(raw[o..o + 4].try_into().unwrap()));
    }
    cur += idx_len;

    let cull_mask = if has_cull {
        let s = &raw[cur..cur + cull_len];
        cur += cull_len;
        Some(s)
    } else {
        None
    };

    let prim_attr_bytes = if has_pattr {
        Some(&raw[cur..cur + pattr_len])
    } else {
        None
    };

    Ok(ParsedMeshletOutput {
        vert_count,
        prim_count,
        vertex_bytes,
        prim_indices,
        cull_mask,
        prim_attr_bytes,
    })
}

/// Complete verification report returned by `evaluate_meshlet_output` and `--verify-mesh-fixture`.
#[derive(Debug, Clone)]
pub struct MeshFixtureEvalResult {
    pub fixture_name: String,
    pub passed: bool,
    pub missing_input: bool,
    pub reason_code: String,
    pub fail_reasons: Vec<String>,
    pub topology: String,
    pub vertex_stride_bytes: usize,
    pub prim_stride_bytes: usize,
    pub oracle_verts: u32,
    pub cand_verts: u32,
    pub oracle_prims: u32,
    pub cand_prims: u32,
    pub alive_prims: u32,
    pub culled_prims: u32,
    pub oob_prim_indices: u64,
    pub cull_mask_mismatches: u64,
    pub topology_mismatches: u64,
    pub int_bit_mismatches: u64,
    pub nan_inf_count: u64,
    pub float_components_compared: u64,
    pub mae: f64,
    pub signed_me: f64,
    pub max_abs_err: f64,
    pub max_rel_err_gt1: f64,
    pub top_diffs: Vec<DiffSample>,
}

impl MeshFixtureEvalResult {
    pub fn to_json(&self) -> Result<String> {
        let mut js = String::new();
        writeln!(&mut js, "{{")?;
        writeln!(&mut js, "  \"fixture\": \"{}\",", json_escape(&self.fixture_name))?;
        let status = if self.missing_input {
            "MISSING_INPUT"
        } else if self.passed {
            "PASS"
        } else {
            "FAIL"
        };
        writeln!(&mut js, "  \"status\": \"{status}\",")?;
        writeln!(&mut js, "  \"overall_pass\": {},", self.passed)?;
        writeln!(&mut js, "  \"reason_code\": \"{}\",", json_escape(&self.reason_code))?;
        writeln!(&mut js, "  \"topology\": \"{}\",", json_escape(&self.topology))?;
        writeln!(&mut js, "  \"vertex_stride_bytes\": {},", self.vertex_stride_bytes)?;
        writeln!(&mut js, "  \"prim_stride_bytes\": {},", self.prim_stride_bytes)?;
        writeln!(&mut js, "  \"oracle_verts\": {},", self.oracle_verts)?;
        writeln!(&mut js, "  \"cand_verts\": {},", self.cand_verts)?;
        writeln!(&mut js, "  \"oracle_prims\": {},", self.oracle_prims)?;
        writeln!(&mut js, "  \"cand_prims\": {},", self.cand_prims)?;
        writeln!(&mut js, "  \"alive_prims\": {},", self.alive_prims)?;
        writeln!(&mut js, "  \"culled_prims\": {},", self.culled_prims)?;
        writeln!(&mut js, "  \"oob_prim_indices\": {},", self.oob_prim_indices)?;
        writeln!(&mut js, "  \"cull_mask_mismatches\": {},", self.cull_mask_mismatches)?;
        writeln!(&mut js, "  \"topology_mismatches\": {},", self.topology_mismatches)?;
        writeln!(&mut js, "  \"int_bit_mismatches\": {},", self.int_bit_mismatches)?;
        writeln!(&mut js, "  \"nan_inf_count\": {},", self.nan_inf_count)?;
        writeln!(&mut js, "  \"mae\": {:.6e},", self.mae)?;
        writeln!(&mut js, "  \"max_abs_err\": {:.6e},", self.max_abs_err)?;
        writeln!(&mut js, "  \"max_rel_err_gt1\": {:.6e},", self.max_rel_err_gt1)?;
        let reasons: Vec<String> = self
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", json_escape(r)))
            .collect();
        writeln!(&mut js, "  \"fail_reasons\": [{}]", reasons.join(", "))?;
        writeln!(&mut js, "}}")?;
        Ok(js)
    }
}

/// Evaluates Oracle vs Candidate `G6MS` meshlet output binaries against `MeshletContract`.
///
/// Enforces all 8 invariants: header/length, `SetMeshOutputCounts` bounds, non-empty guard,
/// vertex/prim count equality, OOB primitive vertex index checks, `SV_CullPrimitive` agreement,
/// alive-primitive exact topology match, and typed §7.4 `R32Float` + bit-exact `u32`/`i32`
/// attribute gates for vertex (`OSG1`) and primitive (`PSG1`) outputs.
pub fn evaluate_meshlet_output(
    fixture_name: &str,
    contract: &MeshletContract,
    oracle_raw: &[u8],
    cand_raw: &[u8],
    require_non_empty: bool,
) -> MeshFixtureEvalResult {
    let mut res = MeshFixtureEvalResult {
        fixture_name: fixture_name.to_string(),
        passed: false,
        missing_input: false,
        reason_code: "ok".to_string(),
        fail_reasons: Vec::new(),
        topology: contract.topology_str().to_string(),
        vertex_stride_bytes: contract.vertex_stride_bytes,
        prim_stride_bytes: contract.prim_stride_bytes,
        oracle_verts: 0,
        cand_verts: 0,
        oracle_prims: 0,
        cand_prims: 0,
        alive_prims: 0,
        culled_prims: 0,
        oob_prim_indices: 0,
        cull_mask_mismatches: 0,
        topology_mismatches: 0,
        int_bit_mismatches: 0,
        nan_inf_count: 0,
        float_components_compared: 0,
        mae: 0.0,
        signed_me: 0.0,
        max_abs_err: 0.0,
        max_rel_err_gt1: 0.0,
        top_diffs: Vec::new(),
    };

    let ora = match parse_meshlet_output(contract, oracle_raw, "oracle") {
        Ok(p) => p,
        Err((rc, det)) => {
            res.reason_code = rc.to_string();
            res.fail_reasons.push(det);
            return res;
        }
    };
    let cand = match parse_meshlet_output(contract, cand_raw, "candidate") {
        Ok(p) => p,
        Err((rc, det)) => {
            res.reason_code = rc.to_string();
            res.fail_reasons.push(det);
            return res;
        }
    };

    res.oracle_verts = ora.vert_count;
    res.cand_verts = cand.vert_count;
    res.oracle_prims = ora.prim_count;
    res.cand_prims = cand.prim_count;

    if require_non_empty
        && (ora.vert_count == 0
            || ora.prim_count == 0
            || cand.vert_count == 0
            || cand.prim_count == 0)
    {
        res.reason_code = "meshlet_empty_output".to_string();
        res.fail_reasons.push(format!(
            "Meshlet emitted 0 vertices or primitives (ora={}v/{}p cand={}v/{}p) with require_non_empty=1",
            ora.vert_count, ora.prim_count, cand.vert_count, cand.prim_count
        ));
        return res;
    }

    if ora.vert_count != cand.vert_count || ora.prim_count != cand.prim_count {
        res.reason_code = "meshlet_output_count_mismatch".to_string();
        res.fail_reasons.push(format!(
            "SetMeshOutputCounts mismatch: oracle={}v/{}p != cand={}v/{}p",
            ora.vert_count, ora.prim_count, cand.vert_count, cand.prim_count
        ));
        return res;
    }

    let vpp = contract.verts_per_prim();
    let vcnt = ora.vert_count;
    let pcnt = ora.prim_count as usize;

    // 1. Primitive cull mask & bounds & topology check
    for p in 0..pcnt {
        let ora_culled = ora.cull_mask.is_some_and(|m| m[p] != 0);
        let cand_culled = cand.cull_mask.is_some_and(|m| m[p] != 0);
        if ora_culled != cand_culled {
            res.cull_mask_mismatches += 1;
            if res.top_diffs.len() < 16 {
                res.top_diffs.push(DiffSample {
                    x: p as u32,
                    y: 0,
                    z: 0,
                    score: 1.0,
                    detail: format!(
                        "prim[{p}] SV_CullPrimitive mismatch: oracle_culled={ora_culled} cand_culled={cand_culled}"
                    ),
                });
            }
        }
        if ora_culled && cand_culled {
            res.culled_prims += 1;
            continue;
        }
        res.alive_prims += 1;

        for corner in 0..vpp {
            let oi = ora.prim_indices[p * vpp + corner];
            let ci = cand.prim_indices[p * vpp + corner];
            if oi >= vcnt || ci >= vcnt {
                res.oob_prim_indices += 1;
                if res.top_diffs.len() < 16 {
                    res.top_diffs.push(DiffSample {
                        x: p as u32,
                        y: corner as u32,
                        z: 0,
                        score: f64::INFINITY,
                        detail: format!(
                            "prim[{p}].v[{corner}] OOB vertex index: ora={oi} cand={ci} (vert_count={vcnt})"
                        ),
                    });
                }
            } else if oi != ci {
                res.topology_mismatches += 1;
                if res.top_diffs.len() < 16 {
                    res.top_diffs.push(DiffSample {
                        x: p as u32,
                        y: corner as u32,
                        z: 0,
                        score: (oi as f64 - ci as f64).abs(),
                        detail: format!(
                            "prim[{p}].v[{corner}] topology index mismatch: ora={oi} != cand={ci}"
                        ),
                    });
                }
            }
        }
    }

    // 2. Typed attribute comparison helper (shared for vertex OSG1 & primitive PSG1)
    let mut sum_abs = 0.0f64;
    let mut sum_signed = 0.0f64;
    let mut max_abs_le1 = 0.0f64;
    let mut max_rel_gt1 = 0.0f64;
    let mut max_abs_all = 0.0f64;

    let mut compare_record = |kind: &str,
                              rec_idx: usize,
                              attrs: &[MeshletAttrSpec],
                              o_rec: &[u8],
                              c_rec: &[u8]|
     -> bool {
        let mut had_err = false;
        for (a_idx, attr) in attrs.iter().enumerate() {
            for comp in 0..(attr.component_count as usize) {
                let bo = attr.byte_offset + comp * 4;
                let ob = u32::from_le_bytes(o_rec[bo..bo + 4].try_into().unwrap());
                let cb = u32::from_le_bytes(c_rec[bo..bo + 4].try_into().unwrap());
                if attr.comp_type == 3 {
                    // f32: §7.4 R32Float strict gate
                    let of = f32::from_bits(ob) as f64;
                    let cf = f32::from_bits(cb) as f64;
                    if !of.is_finite() || !cf.is_finite() {
                        if of.is_nan() && cf.is_nan() {
                            continue;
                        }
                        if of == cf {
                            continue;
                        }
                        res.nan_inf_count += 1;
                        had_err = true;
                        if res.top_diffs.len() < 16 {
                            res.top_diffs.push(DiffSample {
                                x: rec_idx as u32,
                                y: a_idx as u32,
                                z: comp as u32,
                                score: f64::INFINITY,
                                detail: format!(
                                    "{kind}[{rec_idx}].{}{}[{comp}] non-finite: ora={of} cand={cf}",
                                    attr.semantic_name, attr.semantic_index
                                ),
                            });
                        }
                        continue;
                    }
                    res.float_components_compared += 1;
                    let diff = cf - of;
                    let ad = diff.abs();
                    sum_abs += ad;
                    sum_signed += diff;
                    if ad > max_abs_all {
                        max_abs_all = ad;
                    }
                    let denom = of.abs();
                    if denom <= 1.0 {
                        if ad > max_abs_le1 {
                            max_abs_le1 = ad;
                        }
                        if ad >= 1e-3 {
                            had_err = true;
                        }
                    } else {
                        let rel = ad / denom;
                        if rel > max_rel_gt1 {
                            max_rel_gt1 = rel;
                        }
                        if rel >= 1e-3 {
                            had_err = true;
                        }
                    }
                    if ad > 1e-4 && res.top_diffs.len() < 16 {
                        res.top_diffs.push(DiffSample {
                            x: rec_idx as u32,
                            y: a_idx as u32,
                            z: comp as u32,
                            score: ad,
                            detail: format!(
                                "{kind}[{rec_idx}].{}{}[{comp}] f32 drift: ora={of:.6e} cand={cf:.6e} abs={ad:.3e}",
                                attr.semantic_name, attr.semantic_index
                            ),
                        });
                    }
                } else {
                    // u32 / i32 / raw: bit-exact 0-error gate
                    if ob != cb {
                        res.int_bit_mismatches += 1;
                        had_err = true;
                        if res.top_diffs.len() < 16 {
                            res.top_diffs.push(DiffSample {
                                x: rec_idx as u32,
                                y: a_idx as u32,
                                z: comp as u32,
                                score: 1.0,
                                detail: format!(
                                    "{kind}[{rec_idx}].{}{}[{comp}] {} bit mismatch: ora=0x{ob:08x} cand=0x{cb:08x}",
                                    attr.semantic_name,
                                    attr.semantic_index,
                                    attr.comp_type_str()
                                ),
                            });
                        }
                    }
                }
            }
        }
        had_err
    };

    // Compare all emitted vertices (OSG1)
    let vstride = contract.vertex_stride_bytes;
    for v in 0..(vcnt as usize) {
        let off = v * vstride;
        let _ = compare_record(
            "vert",
            v,
            &contract.vertex_attrs,
            &ora.vertex_bytes[off..off + vstride],
            &cand.vertex_bytes[off..off + vstride],
        );
    }

    // Compare alive primitive attributes (PSG1), if present
    let mut prim_attr_mismatch_flag = false;
    if !contract.prim_attrs.is_empty() {
        match (ora.prim_attr_bytes, cand.prim_attr_bytes) {
            (Some(opa), Some(cpa)) => {
                let pstride = contract.prim_stride_bytes;
                for p in 0..pcnt {
                    let culled = ora.cull_mask.is_some_and(|m| m[p] != 0)
                        && cand.cull_mask.is_some_and(|m| m[p] != 0);
                    if culled {
                        continue;
                    }
                    let off = p * pstride;
                    if compare_record(
                        "prim",
                        p,
                        &contract.prim_attrs,
                        &opa[off..off + pstride],
                        &cpa[off..off + pstride],
                    ) {
                        prim_attr_mismatch_flag = true;
                    }
                }
            }
            (None, None) => {}
            _ => {
                res.fail_reasons
                    .push("PSG1 primitive attribute presence mismatch between oracle and candidate".to_string());
                prim_attr_mismatch_flag = true;
            }
        }
    }

    if res.float_components_compared > 0 {
        let n = res.float_components_compared as f64;
        res.mae = sum_abs / n;
        res.signed_me = sum_signed / n;
    }
    res.max_abs_err = max_abs_all;
    res.max_rel_err_gt1 = max_rel_gt1;

    // 3. Apply strict layered failure gates
    if res.oob_prim_indices > 0 {
        res.fail_reasons.push(format!(
            "meshlet OOB primitive vertex indices={} (must be 0)",
            res.oob_prim_indices
        ));
    }
    if res.cull_mask_mismatches > 0 {
        res.fail_reasons.push(format!(
            "SV_CullPrimitive mismatch count={} (must be 0)",
            res.cull_mask_mismatches
        ));
    }
    if res.topology_mismatches > 0 {
        res.fail_reasons.push(format!(
            "meshlet topology index mismatches={} (must be 0)",
            res.topology_mismatches
        ));
    }
    if res.nan_inf_count > 0 {
        res.fail_reasons
            .push(format!("meshlet NaN/Inf count={} (must be 0)", res.nan_inf_count));
    }
    if res.int_bit_mismatches > 0 {
        res.fail_reasons.push(format!(
            "meshlet integer_bit_mismatches={} (must be 0)",
            res.int_bit_mismatches
        ));
    }
    if res.mae >= 1e-4 {
        res.fail_reasons
            .push(format!("meshlet R32F MAE={:.3e} >= 1e-4", res.mae));
    }
    if max_abs_le1 >= 1e-3 || max_rel_gt1 >= 1e-3 {
        res.fail_reasons.push(format!(
            "meshlet R32F max_abs_le1={:.3e} / max_rel_gt1={:.3e} >= 1e-3",
            max_abs_le1, max_rel_gt1
        ));
    }
    if res.signed_me.abs() >= 1e-5 {
        res.fail_reasons
            .push(format!("meshlet R32F |ME|={:.3e} >= 1e-5", res.signed_me.abs()));
    }

    if res.fail_reasons.is_empty() {
        res.passed = true;
        res.reason_code = "ok".to_string();
    } else if res.oob_prim_indices > 0 {
        res.reason_code = "meshlet_oob_prim_index".to_string();
    } else if res.cull_mask_mismatches > 0 {
        res.reason_code = "meshlet_cull_mask_mismatch".to_string();
    } else if res.topology_mismatches > 0 {
        res.reason_code = "meshlet_topology_mismatch".to_string();
    } else if prim_attr_mismatch_flag && res.int_bit_mismatches == 0 && max_abs_le1 < 1e-3 {
        res.reason_code = "meshlet_prim_attr_mismatch".to_string();
    } else if res.int_bit_mismatches > 0 {
        res.reason_code = "meshlet_vertex_int_mismatch".to_string();
    } else {
        res.reason_code = "meshlet_vertex_attr_mismatch".to_string();
    }

    res
}

fn parse_attr_decl(spec: &str) -> Result<(String, u32, u8, u32)> {
    // Format: SEMANTIC,index,count,f32|u32|i32
    let parts: Vec<&str> = spec.split(',').map(|s| s.trim()).collect();
    ensure!(
        parts.len() == 4,
        "invalid meshlet attr spec {:?} (expected SEMANTIC,index,count,f32|u32|i32)",
        spec
    );
    let name = parts[0].to_string();
    let idx: u32 = parts[1]
        .parse()
        .with_context(|| format!("invalid attr index in {:?}", spec))?;
    let cnt: u8 = parts[2]
        .parse()
        .with_context(|| format!("invalid attr count in {:?}", spec))?;
    let ctype = match parts[3].to_ascii_lowercase().as_str() {
        "u32" | "uint" | "1" => 1u32,
        "i32" | "sint" | "int" | "2" => 2u32,
        "f32" | "float" | "3" => 3u32,
        other => bail!("unsupported attr comp_type {:?} in {:?}", other, spec),
    };
    Ok((name, idx, cnt, ctype))
}

/// Standalone offline CLI verifier for `--verify-mesh-fixture <manifest.txt>`.
///
/// Manifest keys:
/// ```text
/// name=foliage_leaf_card_demo
/// # Option A: derive contract from real MS DXBC (+ optional PS linkage check)
/// oracle_dxil=ms_ora.dxil
/// candidate_dxil=ms_cand.dxil
/// ps_dxil=ps_gbuffer.dxil
/// # Option B: clean-room synthetic contract (when no DXIL is specified)
/// max_verts=128
/// max_prims=128
/// topology=triangle
/// vattr=SV_Position,0,4,f32
/// vattr=TEXCOORD,0,2,f32
/// vattr=NORMAL,0,3,f32
/// vattr=COLOR,0,1,u32
/// # Meshlet capture completeness guards (any 0 -> MISSING_INPUT, never PASS!)
/// meshlet_header_present=1
/// vertex_pool_present=1
/// index_pool_present=1
/// dispatch_xyz=1,1,1
/// require_non_empty=1
/// oracle_mesh_bin=ora_mesh.bin
/// candidate_mesh_bin=cand_mesh.bin
/// ```
pub fn run_standalone_mesh_fixture_manifest(manifest_path: &Path) -> Result<MeshFixtureEvalResult> {
    let mk_miss = |name: &str, rc: &str, det: String| MeshFixtureEvalResult {
        fixture_name: name.to_string(),
        passed: false,
        missing_input: true,
        reason_code: rc.to_string(),
        fail_reasons: vec![det],
        topology: "unknown".to_string(),
        vertex_stride_bytes: 0,
        prim_stride_bytes: 0,
        oracle_verts: 0,
        cand_verts: 0,
        oracle_prims: 0,
        cand_prims: 0,
        alive_prims: 0,
        culled_prims: 0,
        oob_prim_indices: 0,
        cull_mask_mismatches: 0,
        topology_mismatches: 0,
        int_bit_mismatches: 0,
        nan_inf_count: 0,
        float_components_compared: 0,
        mae: 0.0,
        signed_me: 0.0,
        max_abs_err: 0.0,
        max_rel_err_gt1: 0.0,
        top_diffs: Vec::new(),
    };
    let mk_fail = |name: &str, rc: &str, errs: Vec<String>| MeshFixtureEvalResult {
        fixture_name: name.to_string(),
        passed: false,
        missing_input: false,
        reason_code: rc.to_string(),
        fail_reasons: errs,
        topology: "unknown".to_string(),
        vertex_stride_bytes: 0,
        prim_stride_bytes: 0,
        oracle_verts: 0,
        cand_verts: 0,
        oracle_prims: 0,
        cand_prims: 0,
        alive_prims: 0,
        culled_prims: 0,
        oob_prim_indices: 0,
        cull_mask_mismatches: 0,
        topology_mismatches: 0,
        int_bit_mismatches: 0,
        nan_inf_count: 0,
        float_components_compared: 0,
        mae: 0.0,
        signed_me: 0.0,
        max_abs_err: 0.0,
        max_rel_err_gt1: 0.0,
        top_diffs: Vec::new(),
    };

    if !manifest_path.is_file() {
        return Ok(mk_miss(
            "mesh_fixture",
            "missing_manifest",
            format!("Mesh fixture manifest missing: {}", manifest_path.display()),
        ));
    }
    let base = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let resolve = |raw: &str| -> PathBuf {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute() { p } else { base.join(p) }
    };
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading mesh fixture manifest {}", manifest_path.display()))?;

    let mut name = manifest_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("mesh_fixture")
        .to_string();
    let mut ora_dxil_p: Option<PathBuf> = None;
    let mut cand_dxil_p: Option<PathBuf> = None;
    let mut ps_dxil_p: Option<PathBuf> = None;
    let mut max_verts = 128u32;
    let mut max_prims = 128u32;
    let mut topo = 2u8;
    let mut vattrs: Vec<(String, u32, u8, u32)> = Vec::new();
    let mut pattrs: Vec<(String, u32, u8, u32)> = Vec::new();
    let mut meshlet_header_present = true;
    let mut vertex_pool_present = true;
    let mut index_pool_present = true;
    let mut dispatch_xyz = [1u32, 1, 1];
    let mut require_non_empty = true;
    let mut ora_bin_p: Option<PathBuf> = None;
    let mut cand_bin_p: Option<PathBuf> = None;

    let parse_bool = |v: &str| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes");

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let val = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "name" => name = val.to_string(),
            "oracle_dxil" => ora_dxil_p = Some(resolve(val)),
            "candidate_dxil" => cand_dxil_p = Some(resolve(val)),
            "ps_dxil" => ps_dxil_p = Some(resolve(val)),
            "max_verts" => max_verts = val.parse()?,
            "max_prims" => max_prims = val.parse()?,
            "topology" => {
                topo = match val.to_ascii_lowercase().as_str() {
                    "1" | "line" => 1,
                    "2" | "triangle" | "tri" => 2,
                    other => bail!("unsupported mesh topology {:?}", other),
                };
            }
            "vattr" => vattrs.push(parse_attr_decl(val)?),
            "pattr" => pattrs.push(parse_attr_decl(val)?),
            "meshlet_header_present" => meshlet_header_present = parse_bool(val),
            "vertex_pool_present" => vertex_pool_present = parse_bool(val),
            "index_pool_present" => index_pool_present = parse_bool(val),
            "dispatch_xyz" => {
                let ps: Vec<u32> = val
                    .split(',')
                    .map(|s| s.trim().parse::<u32>())
                    .collect::<std::result::Result<_, _>>()
                    .with_context(|| format!("invalid dispatch_xyz {:?}", val))?;
                ensure!(ps.len() == 3, "dispatch_xyz requires X,Y,Z");
                dispatch_xyz = [ps[0], ps[1], ps[2]];
            }
            "require_non_empty" => require_non_empty = parse_bool(val),
            "oracle_mesh_bin" => ora_bin_p = Some(resolve(val)),
            "candidate_mesh_bin" => cand_bin_p = Some(resolve(val)),
            _ => {}
        }
    }

    // 1. Derive contract (from DXIL pair if supplied, otherwise from explicit vattr/pattr)
    let contract = if ora_dxil_p.is_some() || cand_dxil_p.is_some() {
        let (Some(odp), Some(cdp)) = (ora_dxil_p, cand_dxil_p) else {
            return Ok(mk_miss(
                &name,
                "missing_shader_dxil",
                "Mesh fixture specifies only one of oracle_dxil / candidate_dxil".to_string(),
            ));
        };
        if !odp.is_file() || !cdp.is_file() {
            return Ok(mk_miss(
                &name,
                "missing_shader_dxil",
                format!("MS DXIL missing: ora={} cand={}", odp.display(), cdp.display()),
            ));
        }
        let ora_info = inspect_dxbc_static(&std::fs::read(&odp)?)?;
        let cand_info = inspect_dxbc_static(&std::fs::read(&cdp)?)?;
        let c_errs = check_ms_contract_vs_oracle(&ora_info, &cand_info);
        if !c_errs.is_empty() {
            return Ok(mk_fail(&name, "ms_contract_mismatch", c_errs));
        }
        if let Some(pp) = ps_dxil_p {
            if !pp.is_file() {
                return Ok(mk_miss(
                    &name,
                    "missing_ps_dxil",
                    format!("PS DXIL missing: {}", pp.display()),
                ));
            }
            let ps_info = inspect_dxbc_static(&std::fs::read(&pp)?)?;
            let l_errs = check_ms_to_ps_linkage(&cand_info, &ps_info);
            if !l_errs.is_empty() {
                return Ok(mk_fail(&name, "ms_ps_linkage_mismatch", l_errs));
            }
        }
        MeshletContract::from_dxbc(&ora_info)?
    } else {
        if vattrs.is_empty() {
            return Ok(mk_miss(
                &name,
                "missing_mesh_contract",
                "Mesh fixture requires either oracle_dxil+candidate_dxil or vattr= declarations"
                    .to_string(),
            ));
        }
        MeshletContract::from_attrs(max_verts, max_prims, topo, &vattrs, &pattrs)?
    };

    // 2. Enforce meshlet capture completeness BEFORE comparing outputs (missing input NEVER passes!)
    let mut missing_inputs = Vec::new();
    if !meshlet_header_present {
        missing_inputs.push("meshlet_header_present=0");
    }
    if !vertex_pool_present {
        missing_inputs.push("vertex_pool_present=0");
    }
    if !index_pool_present {
        missing_inputs.push("index_pool_present=0");
    }
    if dispatch_xyz[0] == 0 || dispatch_xyz[1] == 0 || dispatch_xyz[2] == 0 {
        missing_inputs.push("dispatch_xyz contains 0");
    }
    if !missing_inputs.is_empty() {
        return Ok(mk_miss(
            &name,
            "missing_meshlet_capture_input",
            format!(
                "Incomplete meshlet capture input ({}); refusing to pass",
                missing_inputs.join(", ")
            ),
        ));
    }

    let (Some(obp), Some(cbp)) = (ora_bin_p, cand_bin_p) else {
        return Ok(mk_miss(
            &name,
            "missing_mesh_output_bin",
            "Mesh fixture requires oracle_mesh_bin and candidate_mesh_bin".to_string(),
        ));
    };
    if !obp.is_file() || !cbp.is_file() {
        return Ok(mk_miss(
            &name,
            "missing_mesh_output_bin",
            format!(
                "Mesh output bin missing: ora={} cand={}",
                obp.display(),
                cbp.display()
            ),
        ));
    }

    let ora_raw = std::fs::read(&obp)?;
    let cand_raw = std::fs::read(&cbp)?;
    Ok(evaluate_meshlet_output(
        &name,
        &contract,
        &ora_raw,
        &cand_raw,
        require_non_empty,
    ))
}
