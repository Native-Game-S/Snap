//! Opt-in (default-OFF) input-only tile partition & dual-reference equivalence verifier
//! exclusively scoped to `24126c14dc7619b082ef571296038890`
//! (`water_shading:CS_TransmissionVolumetrics_Tiled_ff333313_Wrapped`).
//!
//! # Scientific & Anti-Cheat Guarantees
//! 1. **Pure-input tile classification**: Every 8x8 dispatched tile and 3D froxel cell `(fx, fy)`
//!    is classified strictly from legal `G6CAP1` pre-dispatch inputs (`ei_args.bin`, `root_words`,
//!    `t1+2` tile list, `t1+23` `water_cb`, `t0+76` `water_glob_cb`, `t1+12` water surface depth,
//!    `t1+9` scene depth, and `sampler 0`). Neither candidate output nor oracle output is ever read
//!    during classification.
//! 2. **Raw full-domain disagreement is NEVER overwritten**: Full-domain `oracle_orig` vs `candidate`
//!    is always evaluated under the unchanged §7.4 `evaluate_uav_slice_with_mode` gate and reported
//!    separately as `raw_full_domain_vs_oracle`.
//! 3. **Unchanged §7.4 precision gates, ZERO skipped pixels**:
//!    - `Interior` (+ `DeadDispatched` + `Undispatched`) cells are evaluated strictly against
//!      original Oracle under unchanged §7.4 rules.
//!    - `Edge` cells (`gidx0_alive == false && any_other_lane_alive == true`, where original Oracle
//!      reads uninitialized `@lds[0..1]`) are reported along TWO axes:
//!      (a) `edge_vs_oracle` (diagnostic diff vs original Oracle), and
//!      (b) `edge_vs_det_ref` (strict §7.4 diff vs an independent deterministic reference).
//!    - `Unknown` cells (non-finite input depths, overlapping tiles, non-aligned froxel straddles,
//!      out-of-bounds froxels, or incomplete masks) NEVER pass.
//! 4. **Candidate output is FORBIDDEN as deterministic reference**, and `det_ref` is cross-checked
//!    against `oracle_orig` on all `Interior + Undispatched` cells to catch reverse misclassification
//!    or altered interior semantics.
//! 5. **Honest `BLOCKED` status**: Whenever real candidate output or independent deterministic
//!    reference output is missing, verdict stays `BLOCKED` (`overall_pass = false`, exit code `2`)
//!    with exact minimal `missing_fields`.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::batch::{EXIT_ALL_PASS, EXIT_FAIL, EXIT_MISSING_INPUT};
use crate::metrics::{
    DiffSample, EvalReport, UnorderedMode, dxgi_format_bpp, evaluate_uav_slice_with_mode,
    f16_to_f32,
};
use crate::snapshot::{CaptureSnapshot, CapturedSlot};

pub const WATER_SHADER_KEY: &str = "24126c14dc7619b082ef571296038890";
pub const WATER_SHADER_NAME: &str = "water_shading:CS_TransmissionVolumetrics_Tiled_ff333313_Wrapped";

// Offsets inside the descriptor tables of `24126c14dc7619b082ef571296038890`
// verified directly from `2412_ora_w64.ll` and real `step3b4_*` captures:
// - t0 = root_words[0] >> 5
//   - t0 + 76: water_glob_cb (ByteAddressBuffer), offset +464 = float2 frox_grid_dims
// - t1 = root_words[1] >> 5
//   - t1 +  2: tile_list (Buffer<uint>), packed (px0 | (py0 << 16))
//   - t1 +  9: Texture2D scene depth (R channel)
//   - t1 + 12: Texture2D water surface depth (R channel)
//   - t1 + 16: RWTexture3D froxel uav1 (R11G11B10_FLOAT, fmt=26)
//   - t1 + 17: RWTexture3D froxel uav2 (R10G10B10A2_UNORM, fmt=24)
//   - t1 + 23: water_cb (ByteAddressBuffer), offset +16 = float4(rt_w, rt_h, inv_w, inv_h)
const T0_WATER_GLOB_CB_OFF: u32 = 76;
const T1_TILE_LIST_OFF: u32 = 2;
const T1_TEX9_DEPTH_OFF: u32 = 9;
const T1_TEX12_WATER_DEPTH_OFF: u32 = 12;
const T1_UAV1_FROX_OFF: u32 = 16;
const T1_UAV2_FROX_OFF: u32 = 17;
const T1_WATER_CB_OFF: u32 = 23;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FroxelCellClass {
    Undispatched,
    Interior,
    DeadDispatched,
    Edge,
    Unknown,
}

impl FroxelCellClass {
    pub fn parse_mask_label(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "undispatched" => Some(FroxelCellClass::Undispatched),
            "interior" => Some(FroxelCellClass::Interior),
            "dead_dispatched" | "dead" => Some(FroxelCellClass::DeadDispatched),
            "edge" => Some(FroxelCellClass::Edge),
            "unknown" => Some(FroxelCellClass::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WaterTileClassification {
    pub grid_w: u32,
    pub grid_h: u32,
    pub mode_zero: bool,
    pub dispatched_tiles: u32,
    pub interior_tiles: u32,
    pub edge_tiles: u32,
    pub dead_dispatched_tiles: u32,
    pub unknown_tiles: u32,
    pub interior_cells: usize,
    pub dead_dispatched_cells: usize,
    pub edge_cells: usize,
    pub undispatched_cells: usize,
    pub unknown_cells: usize,
    pub overlap_cells: usize,
    pub straddle_tiles: usize,
    pub oob_froxel_tiles: usize,
    pub abnormal_input_tiles: usize,
    pub rt_dims: [f32; 4],
    pub frox_grid_dims: [f32; 2],
    pub tex12_dims: [u32; 2],
    pub tex12_fmt: u32,
    pub tex9_dims: [u32; 2],
    pub tex9_fmt: u32,
    pub sampler0_addr_uv: [u32; 2],
    pub cell_classes: Vec<FroxelCellClass>,
    pub sample_edge_coords: Vec<[u32; 2]>,
    pub sample_unknown_coords: Vec<[u32; 2]>,
    pub missing_fields: Vec<String>,
    pub diagnostic_errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PartitionMetricSummary {
    pub domain: String,
    pub passed: bool,
    pub cell_count: usize,
    pub total_elements: usize,
    pub mae: f64,
    pub signed_me: f64,
    pub max_abs_err: f64,
    pub ulp_p999: u32,
    pub ulp_max: u32,
    pub ulp_zero_pct: f64,
    pub psnr_db: f64,
    pub ev4_psnr_db: f64,
    pub ev6_psnr_db: f64,
    pub dark_black_dots: usize,
    pub nan_inf_count: usize,
    pub preexisting_nan_inf_count: usize,
    pub bit_mismatches: usize,
    pub fail_reasons: Vec<String>,
    pub top_diffs: Vec<DiffSample>,
}

impl PartitionMetricSummary {
    fn from_eval(rep: EvalReport, cell_count: usize, top_diffs: Vec<DiffSample>) -> Self {
        Self {
            domain: rep.domain,
            passed: rep.passed,
            cell_count,
            total_elements: rep.total_elements,
            mae: rep.mae,
            signed_me: rep.signed_me,
            max_abs_err: rep.max_abs_err,
            ulp_p999: rep.ulp_p999,
            ulp_max: rep.ulp_max,
            ulp_zero_pct: rep.ulp_zero_pct,
            psnr_db: rep.psnr_db,
            ev4_psnr_db: rep.ev4_psnr_db,
            ev6_psnr_db: rep.ev6_psnr_db,
            dark_black_dots: rep.dark_black_dots,
            nan_inf_count: rep.nan_inf_count,
            preexisting_nan_inf_count: rep.preexisting_nan_inf_count,
            bit_mismatches: rep.bit_mismatches,
            fail_reasons: rep.fail_reasons,
            top_diffs,
        }
    }

    fn trivial_empty(domain: &str) -> Self {
        Self {
            domain: domain.to_string(),
            passed: true,
            cell_count: 0,
            total_elements: 0,
            mae: 0.0,
            signed_me: 0.0,
            max_abs_err: 0.0,
            ulp_p999: 0,
            ulp_max: 0,
            ulp_zero_pct: 100.0,
            psnr_db: 999.0,
            ev4_psnr_db: 999.0,
            ev6_psnr_db: 999.0,
            dark_black_dots: 0,
            nan_inf_count: 0,
            preexisting_nan_inf_count: 0,
            bit_mismatches: 0,
            fail_reasons: Vec::new(),
            top_diffs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WaterUavPartitionResult {
    pub uav_name: String,
    pub heap_slot: u32,
    pub dxgi_fmt: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub row_pitch: u32,
    pub slice_pitch: u32,
    pub oracle_present: bool,
    pub candidate_present: bool,
    pub det_ref_present: bool,
    pub raw_full_domain_vs_oracle: Option<PartitionMetricSummary>,
    pub interior_vs_oracle: Option<PartitionMetricSummary>,
    pub edge_vs_oracle: Option<PartitionMetricSummary>,
    pub edge_vs_det_ref: Option<PartitionMetricSummary>,
    pub interior_oracle_vs_det_ref: Option<PartitionMetricSummary>,
    pub undispatched_mismatch_cells: usize,
    pub unknown_cell_count: usize,
    pub missing_fields: Vec<String>,
    pub fail_reasons: Vec<String>,
    pub top_diffs: Vec<DiffSample>,
}

#[derive(Debug, Clone)]
pub struct WaterEdgePartitionReport {
    pub case_name: String,
    pub shader_key: String,
    pub shader_name: String,
    pub status: String,
    pub reason_code: String,
    pub overall_pass: bool,
    pub partitioned_dual_ref_pass: bool,
    pub raw_full_domain_pass: Option<bool>,
    pub raw_full_domain_preserved: bool,
    pub real_hw_equivalence_proven: bool,
    pub det_ref_source: String,
    pub external_mask_checked: bool,
    pub mask_interior_labeled_as_edge: usize,
    pub mask_edge_labeled_as_interior: usize,
    pub mask_other_mismatches: usize,
    pub mask_overlap_entries: usize,
    pub mask_missing_cells: usize,
    pub classification: Option<WaterTileClassification>,
    pub uav_results: Vec<WaterUavPartitionResult>,
    pub missing_fields: Vec<String>,
    pub fail_reasons: Vec<String>,
    pub top_diffs: Vec<DiffSample>,
}

impl WaterEdgePartitionReport {
    pub fn exit_code(&self) -> i32 {
        if self.status == "BLOCKED" {
            EXIT_MISSING_INPUT
        } else if self.overall_pass {
            EXIT_ALL_PASS
        } else {
            EXIT_FAIL
        }
    }

    pub fn to_json(&self) -> String {
        let mut s = String::with_capacity(4096);
        s.push_str("{\n");
        s.push_str("  \"mode\": \"water_edge_partition_opt_in_default_off\",\n");
        s.push_str(&format!("  \"case_name\": \"{}\",\n", esc_json(&self.case_name)));
        s.push_str(&format!("  \"shader_key\": \"{}\",\n", esc_json(&self.shader_key)));
        s.push_str(&format!("  \"shader_name\": \"{}\",\n", esc_json(&self.shader_name)));
        s.push_str(&format!("  \"status\": \"{}\",\n", esc_json(&self.status)));
        s.push_str(&format!("  \"reason_code\": \"{}\",\n", esc_json(&self.reason_code)));
        s.push_str(&format!("  \"overall_pass\": {},\n", self.overall_pass));
        s.push_str(&format!(
            "  \"partitioned_dual_ref_pass\": {},\n",
            self.partitioned_dual_ref_pass
        ));
        match self.raw_full_domain_pass {
            Some(v) => s.push_str(&format!("  \"raw_full_domain_pass\": {v},\n")),
            None => s.push_str("  \"raw_full_domain_pass\": null,\n"),
        }
        s.push_str(&format!(
            "  \"raw_full_domain_preserved\": {},\n",
            self.raw_full_domain_preserved
        ));
        s.push_str(&format!(
            "  \"real_hw_equivalence_proven\": {},\n",
            self.real_hw_equivalence_proven
        ));
        s.push_str(&format!(
            "  \"det_ref_source\": \"{}\",\n",
            esc_json(&self.det_ref_source)
        ));
        s.push_str(&format!(
            "  \"external_mask_audit\": {{\"checked\": {}, \"interior_labeled_as_edge\": {}, \"edge_labeled_as_interior\": {}, \"other_mismatches\": {}, \"overlap_entries\": {}, \"missing_cells\": {}}},\n",
            self.external_mask_checked,
            self.mask_interior_labeled_as_edge,
            self.mask_edge_labeled_as_interior,
            self.mask_other_mismatches,
            self.mask_overlap_entries,
            self.mask_missing_cells
        ));

        if let Some(c) = &self.classification {
            s.push_str("  \"classification\": {\n");
            s.push_str("    \"source\": \"g6cap1_pre_dispatch_inputs_only\",\n");
            s.push_str(&format!("    \"grid_dims\": [{}, {}],\n", c.grid_w, c.grid_h));
            s.push_str(&format!("    \"mode_zero\": {},\n", c.mode_zero));
            s.push_str(&format!("    \"dispatched_tiles\": {},\n", c.dispatched_tiles));
            s.push_str(&format!("    \"interior_tiles\": {},\n", c.interior_tiles));
            s.push_str(&format!("    \"edge_tiles\": {},\n", c.edge_tiles));
            s.push_str(&format!(
                "    \"dead_dispatched_tiles\": {},\n",
                c.dead_dispatched_tiles
            ));
            s.push_str(&format!("    \"unknown_tiles\": {},\n", c.unknown_tiles));
            s.push_str(&format!("    \"interior_cells\": {},\n", c.interior_cells));
            s.push_str(&format!(
                "    \"dead_dispatched_cells\": {},\n",
                c.dead_dispatched_cells
            ));
            s.push_str(&format!("    \"edge_cells\": {},\n", c.edge_cells));
            s.push_str(&format!(
                "    \"undispatched_cells\": {},\n",
                c.undispatched_cells
            ));
            s.push_str(&format!("    \"unknown_cells\": {},\n", c.unknown_cells));
            s.push_str(&format!("    \"overlap_cells\": {},\n", c.overlap_cells));
            s.push_str(&format!("    \"straddle_tiles\": {},\n", c.straddle_tiles));
            s.push_str(&format!("    \"oob_froxel_tiles\": {},\n", c.oob_froxel_tiles));
            s.push_str(&format!(
                "    \"abnormal_input_tiles\": {},\n",
                c.abnormal_input_tiles
            ));
            s.push_str(&format!(
                "    \"rt_dims\": [{}, {}, {}, {}],\n",
                fmt_json_f32(c.rt_dims[0]),
                fmt_json_f32(c.rt_dims[1]),
                fmt_json_f32(c.rt_dims[2]),
                fmt_json_f32(c.rt_dims[3])
            ));
            s.push_str(&format!(
                "    \"frox_grid_dims\": [{}, {}],\n",
                fmt_json_f32(c.frox_grid_dims[0]),
                fmt_json_f32(c.frox_grid_dims[1])
            ));
            s.push_str(&format!(
                "    \"tex12\": {{\"width\": {}, \"height\": {}, \"format\": {}}},\n",
                c.tex12_dims[0], c.tex12_dims[1], c.tex12_fmt
            ));
            s.push_str(&format!(
                "    \"tex9\": {{\"width\": {}, \"height\": {}, \"format\": {}}},\n",
                c.tex9_dims[0], c.tex9_dims[1], c.tex9_fmt
            ));
            s.push_str(&format!(
                "    \"sampler0_addr_uv\": [{}, {}],\n",
                c.sampler0_addr_uv[0], c.sampler0_addr_uv[1]
            ));
            s.push_str("    \"sample_edge_coords\": [");
            for (i, xy) in c.sample_edge_coords.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                s.push_str(&format!("[{}, {}]", xy[0], xy[1]));
            }
            s.push_str("],\n");
            s.push_str("    \"sample_unknown_coords\": [");
            for (i, xy) in c.sample_unknown_coords.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                s.push_str(&format!("[{}, {}]", xy[0], xy[1]));
            }
            s.push_str("]\n");
            s.push_str("  },\n");
        } else {
            s.push_str("  \"classification\": null,\n");
        }

        s.push_str("  \"uav_results\": [\n");
        for (idx, u) in self.uav_results.iter().enumerate() {
            s.push_str("    {\n");
            s.push_str(&format!("      \"uav_name\": \"{}\",\n", esc_json(&u.uav_name)));
            s.push_str(&format!("      \"heap_slot\": {},\n", u.heap_slot));
            s.push_str(&format!("      \"dxgi_fmt\": {},\n", u.dxgi_fmt));
            s.push_str(&format!(
                "      \"dims\": [{}, {}, {}],\n",
                u.width, u.height, u.depth
            ));
            s.push_str(&format!(
                "      \"pitches\": [{}, {}],\n",
                u.row_pitch, u.slice_pitch
            ));
            s.push_str(&format!(
                "      \"inputs_present\": {{\"oracle\": {}, \"candidate\": {}, \"det_ref\": {}}},\n",
                u.oracle_present, u.candidate_present, u.det_ref_present
            ));
            s.push_str(&format!(
                "      \"undispatched_mismatch_cells\": {},\n",
                u.undispatched_mismatch_cells
            ));
            s.push_str(&format!(
                "      \"unknown_cell_count\": {},\n",
                u.unknown_cell_count
            ));
            s.push_str(&format!(
                "      \"raw_full_domain_vs_oracle\": {},\n",
                fmt_opt_metric(&u.raw_full_domain_vs_oracle)
            ));
            s.push_str(&format!(
                "      \"interior_vs_oracle\": {},\n",
                fmt_opt_metric(&u.interior_vs_oracle)
            ));
            s.push_str(&format!(
                "      \"edge_vs_oracle\": {},\n",
                fmt_opt_metric(&u.edge_vs_oracle)
            ));
            s.push_str(&format!(
                "      \"edge_vs_det_ref\": {},\n",
                fmt_opt_metric(&u.edge_vs_det_ref)
            ));
            s.push_str(&format!(
                "      \"interior_oracle_vs_det_ref\": {},\n",
                fmt_opt_metric(&u.interior_oracle_vs_det_ref)
            ));
            s.push_str(&format!(
                "      \"missing_fields\": {},\n",
                fmt_str_array(&u.missing_fields)
            ));
            s.push_str(&format!(
                "      \"fail_reasons\": {}\n",
                fmt_str_array(&u.fail_reasons)
            ));
            s.push_str("    }");
            if idx + 1 < self.uav_results.len() {
                s.push(',');
            }
            s.push('\n');
        }
        s.push_str("  ],\n");
        s.push_str(&format!(
            "  \"missing_fields\": {},\n",
            fmt_str_array(&self.missing_fields)
        ));
        s.push_str(&format!(
            "  \"fail_reasons\": {}\n",
            fmt_str_array(&self.fail_reasons)
        ));
        s.push_str("}\n");
        s
    }
}

fn esc_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn fmt_json_f32(v: f32) -> String {
    if v.is_finite() {
        format!("{v}")
    } else {
        "null".to_string()
    }
}

fn fmt_json_f64(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.6e}")
    } else {
        "null".to_string()
    }
}

fn fmt_str_array(items: &[String]) -> String {
    let mut s = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push('"');
        s.push_str(&esc_json(item));
        s.push('"');
    }
    s.push(']');
    s
}

fn fmt_opt_metric(m: &Option<PartitionMetricSummary>) -> String {
    match m {
        None => "null".to_string(),
        Some(r) => format!(
            "{{\"domain\": \"{}\", \"passed\": {}, \"cell_count\": {}, \"total_elements\": {}, \"mae\": {}, \"signed_me\": {}, \"max_abs_err\": {}, \"ulp_p999\": {}, \"ulp_max\": {}, \"ulp_zero_pct\": {:.4}, \"psnr_db\": {:.2}, \"ev4_psnr_db\": {:.2}, \"ev6_psnr_db\": {:.2}, \"dark_black_dots\": {}, \"nan_inf_count\": {}, \"preexisting_nan_inf_count\": {}, \"bit_mismatches\": {}, \"fail_reasons\": {}}}",
            esc_json(&r.domain),
            r.passed,
            r.cell_count,
            r.total_elements,
            fmt_json_f64(r.mae),
            fmt_json_f64(r.signed_me),
            fmt_json_f64(r.max_abs_err),
            r.ulp_p999,
            r.ulp_max,
            r.ulp_zero_pct,
            r.psnr_db,
            r.ev4_psnr_db,
            r.ev6_psnr_db,
            r.dark_black_dots,
            r.nan_inf_count,
            r.preexisting_nan_inf_count,
            r.bit_mismatches,
            fmt_str_array(&r.fail_reasons),
        ),
    }
}

fn address_coord(c: i64, dim: i64, addr_mode: u32) -> Option<usize> {
    if dim <= 0 {
        return None;
    }
    match addr_mode {
        // D3D12_TEXTURE_ADDRESS_MODE_WRAP = 1
        1 => Some(c.rem_euclid(dim) as usize),
        // D3D12_TEXTURE_ADDRESS_MODE_MIRROR = 2
        2 => {
            let p = 2 * dim;
            let m = c.rem_euclid(p);
            let idx = if m < dim { m } else { p - 1 - m };
            Some(idx as usize)
        }
        // D3D12_TEXTURE_ADDRESS_MODE_CLAMP = 3
        3 => Some(c.clamp(0, dim - 1) as usize),
        // D3D12_TEXTURE_ADDRESS_MODE_BORDER = 4
        4 => {
            if c < 0 || c >= dim {
                None
            } else {
                Some(c as usize)
            }
        }
        // D3D12_TEXTURE_ADDRESS_MODE_MIRROR_ONCE = 5
        5 => {
            let a = if c < 0 { -c - 1 } else { c };
            Some(a.clamp(0, dim - 1) as usize)
        }
        // Default safe clamp for unknown address mode values
        _ => Some(c.clamp(0, dim - 1) as usize),
    }
}

fn sample_tex2d_r(
    buf: &[u8],
    w: u32,
    h: u32,
    row_pitch: u32,
    fmt: u32,
    x: i64,
    y: i64,
    addr_u: u32,
    addr_v: u32,
    border_r: f32,
) -> Result<f32> {
    let Some(ix) = address_coord(x, w as i64, addr_u) else {
        return Ok(border_r);
    };
    let Some(iy) = address_coord(y, h as i64, addr_v) else {
        return Ok(border_r);
    };
    let bpp = dxgi_format_bpp(fmt);
    let pitch = (row_pitch as usize).max((w as usize).saturating_mul(bpp));
    let off = iy.saturating_mul(pitch).saturating_add(ix.saturating_mul(bpp));
    if off.saturating_add(bpp) > buf.len() {
        bail!(
            "texture sample OOB: fmt={fmt} ({ix},{iy}) off={off} bpp={bpp} len={}",
            buf.len()
        );
    }
    match fmt {
        // R32_TYPELESS / D32_FLOAT / R32_FLOAT
        39 | 40 | 41 => Ok(f32::from_le_bytes(buf[off..off + 4].try_into().unwrap())),
        // R16_FLOAT
        54 => Ok(f16_to_f32(u16::from_le_bytes(
            buf[off..off + 2].try_into().unwrap(),
        ))),
        // R8G8B8A8_UNORM / SRGB / R8_UNORM
        28 | 29 | 61 => Ok((buf[off] as f32) / 255.0),
        // R16_UNORM / R16G16_UNORM / R16G16B16A16_UNORM
        11 | 35 | 56 => {
            let v = u16::from_le_bytes(buf[off..off + 2].try_into().unwrap());
            Ok((v as f32) / 65535.0)
        }
        other => bail!("unsupported water classifier depth texture DXGI_FORMAT={other}"),
    }
}

fn gather_tex2d_r(
    buf: &[u8],
    w: u32,
    h: u32,
    row_pitch: u32,
    fmt: u32,
    u: f32,
    v: f32,
    addr_u: u32,
    addr_v: u32,
    border_r: f32,
) -> Result<[f32; 4]> {
    let i = ((u as f64) * (w as f64) - 0.5).floor() as i64;
    let j = ((v as f64) * (h as f64) - 0.5).floor() as i64;
    Ok([
        sample_tex2d_r(buf, w, h, row_pitch, fmt, i, j + 1, addr_u, addr_v, border_r)?,
        sample_tex2d_r(buf, w, h, row_pitch, fmt, i + 1, j + 1, addr_u, addr_v, border_r)?,
        sample_tex2d_r(buf, w, h, row_pitch, fmt, i + 1, j, addr_u, addr_v, border_r)?,
        sample_tex2d_r(buf, w, h, row_pitch, fmt, i, j, addr_u, addr_v, border_r)?,
    ])
}

fn find_slot(snap: &CaptureSnapshot, heap_slot: u32) -> Option<&CapturedSlot> {
    snap.slots.iter().find(|s| s.heap_slot == heap_slot)
}

fn find_sampler0(snap: &CaptureSnapshot) -> (u32, u32, f32) {
    if let Some(s0) = snap.samplers.iter().find(|s| s.slot == 0) {
        (s0.addr_u, s0.addr_v, s0.border_color[0])
    } else {
        // Safe default: D3D12_TEXTURE_ADDRESS_MODE_CLAMP (3)
        (3, 3, 0.0)
    }
}

/// Stage A: Pure input-only tile/froxel classifier for `24126c14dc7619b082ef571296038890`.
/// Reads ONLY legal `G6CAP1` pre-dispatch inputs; NEVER inspects candidate or oracle outputs.
pub fn classify_water_tiles_from_snapshot(
    snap: &CaptureSnapshot,
    grid_w_override: Option<u32>,
    grid_h_override: Option<u32>,
) -> Result<WaterTileClassification> {
    let t0 = snap.root_words[0] >> 5;
    let t1 = snap.root_words[1] >> 5;
    let mode_zero = snap.root_words[10] == 0;
    let (addr_u, addr_v, border_r) = find_sampler0(snap);

    let mut missing_fields = Vec::new();
    let mut diagnostic_errors = Vec::new();

    // 1. Dispatched tile count (`ei_args.bin` u32[0] if indirect, else dispatch_xyz[0])
    let n_tiles = if snap.is_indirect {
        match &snap.ei_arg_file {
            Some(p) if p.exists() => {
                let bytes = std::fs::read(p)
                    .with_context(|| format!("reading ei_args {}", p.display()))?;
                let off = snap.ei_arg_off as usize;
                if off.saturating_add(12) > bytes.len() {
                    missing_fields.push(format!(
                        "ei_args_truncated(need>={},got={})",
                        off + 12,
                        bytes.len()
                    ));
                    0u32
                } else {
                    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
                }
            }
            _ => {
                missing_fields.push("ei_arg_file (ExecuteIndirect tile count)".to_string());
                0u32
            }
        }
    } else {
        snap.dispatch_xyz[0]
    };

    // 2. Locate required input slots strictly from pre-dispatch descriptor table offsets
    let s_tiles = find_slot(snap, t1 + T1_TILE_LIST_OFF);
    let s_wcb = find_slot(snap, t1 + T1_WATER_CB_OFF);
    let s_gcb = find_slot(snap, t0 + T0_WATER_GLOB_CB_OFF);
    let s_tex12 = find_slot(snap, t1 + T1_TEX12_WATER_DEPTH_OFF);
    let s_tex9 = find_slot(snap, t1 + T1_TEX9_DEPTH_OFF);

    if s_tiles.is_none() {
        missing_fields.push(format!("slot t1+2 (heap_slot={}) tile_list", t1 + T1_TILE_LIST_OFF));
    }
    if s_wcb.is_none() {
        missing_fields.push(format!("slot t1+23 (heap_slot={}) water_cb", t1 + T1_WATER_CB_OFF));
    }
    if s_gcb.is_none() {
        missing_fields.push(format!(
            "slot t0+76 (heap_slot={}) water_glob_cb",
            t0 + T0_WATER_GLOB_CB_OFF
        ));
    }
    if s_tex12.is_none() {
        missing_fields.push(format!(
            "slot t1+12 (heap_slot={}) water_surface_depth",
            t1 + T1_TEX12_WATER_DEPTH_OFF
        ));
    }
    if s_tex9.is_none() {
        missing_fields.push(format!(
            "slot t1+9 (heap_slot={}) scene_depth",
            t1 + T1_TEX9_DEPTH_OFF
        ));
    }

    let read_pre = |slot: &CapturedSlot, label: &str, mf: &mut Vec<String>| -> Option<Vec<u8>> {
        if !slot.pre_file.exists() {
            mf.push(format!("{label} pre_file missing ({})", slot.pre_file.display()));
            return None;
        }
        match std::fs::read(&slot.pre_file) {
            Ok(b) => Some(b),
            Err(e) => {
                mf.push(format!("{label} pre_file unreadable: {e}"));
                None
            }
        }
    };

    let tile_bytes = s_tiles.and_then(|s| read_pre(s, "t1+2 tile_list", &mut missing_fields));
    let wcb_bytes = s_wcb.and_then(|s| read_pre(s, "t1+23 water_cb", &mut missing_fields));
    let gcb_bytes = s_gcb.and_then(|s| read_pre(s, "t0+76 water_glob_cb", &mut missing_fields));
    let tex12_bytes = s_tex12.and_then(|s| read_pre(s, "t1+12 water_depth", &mut missing_fields));
    let tex9_bytes = s_tex9.and_then(|s| read_pre(s, "t1+9 scene_depth", &mut missing_fields));

    // Determine froxel grid size from override or UAV1/UAV2 descriptor or gcb
    let (uav_default_w, uav_default_h) = find_slot(snap, t1 + T1_UAV1_FROX_OFF)
        .or_else(|| find_slot(snap, t1 + T1_UAV2_FROX_OFF))
        .map(|s| (s.width as u32, s.height))
        .unwrap_or((0, 0));

    if !missing_fields.is_empty() {
        let gw = grid_w_override.unwrap_or(uav_default_w);
        let gh = grid_h_override.unwrap_or(uav_default_h);
        return Ok(WaterTileClassification {
            grid_w: gw,
            grid_h: gh,
            mode_zero,
            dispatched_tiles: n_tiles,
            interior_tiles: 0,
            edge_tiles: 0,
            dead_dispatched_tiles: 0,
            unknown_tiles: 0,
            interior_cells: 0,
            dead_dispatched_cells: 0,
            edge_cells: 0,
            undispatched_cells: 0,
            unknown_cells: 0,
            overlap_cells: 0,
            straddle_tiles: 0,
            oob_froxel_tiles: 0,
            abnormal_input_tiles: 0,
            rt_dims: [0.0; 4],
            frox_grid_dims: [0.0; 2],
            tex12_dims: [0, 0],
            tex12_fmt: 0,
            tex9_dims: [0, 0],
            tex9_fmt: 0,
            sampler0_addr_uv: [addr_u, addr_v],
            cell_classes: Vec::new(),
            sample_edge_coords: Vec::new(),
            sample_unknown_coords: Vec::new(),
            missing_fields,
            diagnostic_errors,
        });
    }

    let tile_bytes = tile_bytes.unwrap();
    let wcb_bytes = wcb_bytes.unwrap();
    let gcb_bytes = gcb_bytes.unwrap();
    let tex12_bytes = tex12_bytes.unwrap();
    let tex9_bytes = tex9_bytes.unwrap();
    let s_tex12 = s_tex12.unwrap();
    let s_tex9 = s_tex9.unwrap();

    if wcb_bytes.len() < 32 {
        missing_fields.push(format!("t1+23 water_cb too small: {} < 32", wcb_bytes.len()));
    }
    if gcb_bytes.len() < 472 {
        missing_fields.push(format!(
            "t0+76 water_glob_cb too small: {} < 472",
            gcb_bytes.len()
        ));
    }
    if tile_bytes.len() < (n_tiles as usize).saturating_mul(4) {
        missing_fields.push(format!(
            "t1+2 tile_list truncated: need {} bytes for {} tiles, got {}",
            (n_tiles as usize).saturating_mul(4),
            n_tiles,
            tile_bytes.len()
        ));
    }
    if !missing_fields.is_empty() {
        let gw = grid_w_override.unwrap_or(uav_default_w);
        let gh = grid_h_override.unwrap_or(uav_default_h);
        return Ok(WaterTileClassification {
            grid_w: gw,
            grid_h: gh,
            mode_zero,
            dispatched_tiles: n_tiles,
            interior_tiles: 0,
            edge_tiles: 0,
            dead_dispatched_tiles: 0,
            unknown_tiles: 0,
            interior_cells: 0,
            dead_dispatched_cells: 0,
            edge_cells: 0,
            undispatched_cells: 0,
            unknown_cells: 0,
            overlap_cells: 0,
            straddle_tiles: 0,
            oob_froxel_tiles: 0,
            abnormal_input_tiles: 0,
            rt_dims: [0.0; 4],
            frox_grid_dims: [0.0; 2],
            tex12_dims: [s_tex12.width as u32, s_tex12.height],
            tex12_fmt: s_tex12.view_fmt,
            tex9_dims: [s_tex9.width as u32, s_tex9.height],
            tex9_fmt: s_tex9.view_fmt,
            sampler0_addr_uv: [addr_u, addr_v],
            cell_classes: Vec::new(),
            sample_edge_coords: Vec::new(),
            sample_unknown_coords: Vec::new(),
            missing_fields,
            diagnostic_errors,
        });
    }

    let rt_dims = [
        f32::from_le_bytes(wcb_bytes[16..20].try_into().unwrap()),
        f32::from_le_bytes(wcb_bytes[20..24].try_into().unwrap()),
        f32::from_le_bytes(wcb_bytes[24..28].try_into().unwrap()),
        f32::from_le_bytes(wcb_bytes[28..32].try_into().unwrap()),
    ];
    let frox_grid_dims = [
        f32::from_le_bytes(gcb_bytes[464..468].try_into().unwrap()),
        f32::from_le_bytes(gcb_bytes[468..472].try_into().unwrap()),
    ];

    let grid_w = grid_w_override.unwrap_or_else(|| {
        if uav_default_w > 0 {
            uav_default_w
        } else if frox_grid_dims[0].is_finite() && frox_grid_dims[0] > 0.0 {
            frox_grid_dims[0].ceil() as u32
        } else {
            0
        }
    });
    let grid_h = grid_h_override.unwrap_or_else(|| {
        if uav_default_h > 0 {
            uav_default_h
        } else if frox_grid_dims[1].is_finite() && frox_grid_dims[1] > 0.0 {
            frox_grid_dims[1].ceil() as u32
        } else {
            0
        }
    });

    if grid_w == 0 || grid_h == 0 {
        missing_fields.push("froxel_grid_dims (grid_w or grid_h is 0)".to_string());
        return Ok(WaterTileClassification {
            grid_w,
            grid_h,
            mode_zero,
            dispatched_tiles: n_tiles,
            interior_tiles: 0,
            edge_tiles: 0,
            dead_dispatched_tiles: 0,
            unknown_tiles: 0,
            interior_cells: 0,
            dead_dispatched_cells: 0,
            edge_cells: 0,
            undispatched_cells: 0,
            unknown_cells: 0,
            overlap_cells: 0,
            straddle_tiles: 0,
            oob_froxel_tiles: 0,
            abnormal_input_tiles: 0,
            rt_dims,
            frox_grid_dims,
            tex12_dims: [s_tex12.width as u32, s_tex12.height],
            tex12_fmt: s_tex12.view_fmt,
            tex9_dims: [s_tex9.width as u32, s_tex9.height],
            tex9_fmt: s_tex9.view_fmt,
            sampler0_addr_uv: [addr_u, addr_v],
            cell_classes: Vec::new(),
            sample_edge_coords: Vec::new(),
            sample_unknown_coords: Vec::new(),
            missing_fields,
            diagnostic_errors,
        });
    }

    let total_cells = (grid_w as usize).saturating_mul(grid_h as usize);
    let mut cell_classes = vec![FroxelCellClass::Undispatched; total_cells];
    let mut cell_owners: Vec<Option<u32>> = vec![None; total_cells];

    // Check CB constants for NaN/Inf or non-positive dims
    let cb_bad = !rt_dims.iter().all(|v| v.is_finite() && *v > 0.0)
        || !frox_grid_dims.iter().all(|v| v.is_finite() && *v > 0.0);
    if cb_bad {
        diagnostic_errors.push(format!(
            "abnormal_input_cb_dims: rt_dims={rt_dims:?} frox_grid_dims={frox_grid_dims:?}"
        ));
        for c in &mut cell_classes {
            *c = FroxelCellClass::Unknown;
        }
        return Ok(WaterTileClassification {
            grid_w,
            grid_h,
            mode_zero,
            dispatched_tiles: n_tiles,
            interior_tiles: 0,
            edge_tiles: 0,
            dead_dispatched_tiles: 0,
            unknown_tiles: n_tiles,
            interior_cells: 0,
            dead_dispatched_cells: 0,
            edge_cells: 0,
            undispatched_cells: 0,
            unknown_cells: total_cells,
            overlap_cells: 0,
            straddle_tiles: 0,
            oob_froxel_tiles: 0,
            abnormal_input_tiles: n_tiles as usize,
            rt_dims,
            frox_grid_dims,
            tex12_dims: [s_tex12.width as u32, s_tex12.height],
            tex12_fmt: s_tex12.view_fmt,
            tex9_dims: [s_tex9.width as u32, s_tex9.height],
            tex9_fmt: s_tex9.view_fmt,
            sampler0_addr_uv: [addr_u, addr_v],
            cell_classes,
            sample_edge_coords: Vec::new(),
            sample_unknown_coords: vec![[0, 0]],
            missing_fields,
            diagnostic_errors,
        });
    }

    let rt_w_u32 = rt_dims[0] as u32;
    let rt_h_u32 = rt_dims[1] as u32;
    let inv_w = rt_dims[2];
    let inv_h = rt_dims[3];
    let fg_w = frox_grid_dims[0];
    let fg_h = frox_grid_dims[1];

    let w12 = s_tex12.width as u32;
    let h12 = s_tex12.height;
    let rp12 = s_tex12.row_pitch;
    let fmt12 = s_tex12.view_fmt;
    let w9 = s_tex9.width as u32;
    let h9 = s_tex9.height;
    let rp9 = s_tex9.row_pitch;
    let fmt9 = s_tex9.view_fmt;

    let mut interior_tiles = 0u32;
    let mut edge_tiles = 0u32;
    let mut dead_dispatched_tiles = 0u32;
    let mut unknown_tiles = 0u32;
    let mut overlap_cells = 0usize;
    let mut straddle_tiles = 0usize;
    let mut oob_froxel_tiles = 0usize;
    let mut abnormal_input_tiles = 0usize;
    let mut overlap_seen: BTreeSet<(u32, u32)> = BTreeSet::new();

    for ti in 0..n_tiles {
        let off = (ti as usize) * 4;
        let tp = u32::from_le_bytes(tile_bytes[off..off + 4].try_into().unwrap());
        let px0 = tp & 0xFFFF;
        let py0 = (tp >> 16) & 0xFFFF;

        let mut gidx0_alive = false;
        let mut any_other_alive = false;
        let mut tile_abnormal = false;
        let mut tile_oob_frox = false;
        let mut touched_froxels: BTreeSet<(u32, u32)> = BTreeSet::new();

        for ly in 0..8u32 {
            for lx in 0..8u32 {
                let px = px0.saturating_add(lx);
                let py = py0.saturating_add(ly);
                // Exact match to `2412_ora_w64.ll:115-121`:
                // `%41 = icmp ule i32 %34, %39; %42 = icmp ule i32 %35, %40; br %43, %4005`
                if px >= rt_w_u32 || py >= rt_h_u32 {
                    continue;
                }
                let u = ((px as f32) + 0.5) * inv_w;
                let v = ((py as f32) + 0.5) * inv_h;
                let g12 = match gather_tex2d_r(
                    &tex12_bytes,
                    w12,
                    h12,
                    rp12,
                    fmt12,
                    u,
                    v,
                    addr_u,
                    addr_v,
                    border_r,
                ) {
                    Ok(g) => g,
                    Err(e) => {
                        tile_abnormal = true;
                        if diagnostic_errors.len() < 16 {
                            diagnostic_errors.push(format!("tile={ti} tex12 gather error: {e}"));
                        }
                        break;
                    }
                };
                let g9 = match gather_tex2d_r(
                    &tex9_bytes,
                    w9,
                    h9,
                    rp9,
                    fmt9,
                    u,
                    v,
                    addr_u,
                    addr_v,
                    border_r,
                ) {
                    Ok(g) => g,
                    Err(e) => {
                        tile_abnormal = true;
                        if diagnostic_errors.len() < 16 {
                            diagnostic_errors.push(format!("tile={ti} tex9 gather error: {e}"));
                        }
                        break;
                    }
                };
                if g12.iter().chain(g9.iter()).any(|x| !x.is_finite()) {
                    tile_abnormal = true;
                    if diagnostic_errors.len() < 16 {
                        diagnostic_errors.push(format!(
                            "tile={ti} px=({px},{py}) non-finite depth sample g12={g12:?} g9={g9:?}"
                        ));
                    }
                }
                // Compute froxel cell (exact match to `2412_ora_w64.ll:735-738` & `2656-2663`)
                let fxf = fg_w * u;
                let fyf = fg_h * v;
                if !fxf.is_finite() || !fyf.is_finite() || fxf < 0.0 || fyf < 0.0 {
                    tile_oob_frox = true;
                } else {
                    let fx = fxf as u32;
                    let fy = fyf as u32;
                    if fx >= grid_w || fy >= grid_h {
                        tile_oob_frox = true;
                    } else {
                        touched_froxels.insert((fx, fy));
                    }
                }

                if tile_abnormal {
                    continue;
                }
                let max12 = g12[0].max(g12[1]).max(g12[2]).max(g12[3]);
                let max9 = g9[0].max(g9[1]).max(g9[2]).max(g9[3]);
                // Exact match to `2412_ora_w64.ll:170-195, 228-261`
                let flag94 = max12 > max9;
                let mode_pass = if mode_zero { flag94 } else { !flag94 };
                let gsel = if flag94 { g12 } else { g9 };
                let any_nz = gsel.iter().any(|&x| x != 0.0);
                let alive = mode_pass && any_nz;
                if lx == 0 && ly == 0 {
                    gidx0_alive = alive;
                } else if alive {
                    any_other_alive = true;
                }
            }
            if tile_abnormal {
                break;
            }
        }

        // If all 64 lanes were outside rt_dims, check anchor froxel for OOB reporting
        if touched_froxels.is_empty() && !tile_oob_frox {
            let fxf = fg_w * ((px0 as f32) + 0.5) * inv_w;
            let fyf = fg_h * ((py0 as f32) + 0.5) * inv_h;
            if !fxf.is_finite()
                || !fyf.is_finite()
                || fxf < 0.0
                || fyf < 0.0
                || (fxf as u32) >= grid_w
                || (fyf as u32) >= grid_h
            {
                tile_oob_frox = true;
            } else {
                touched_froxels.insert((fxf as u32, fyf as u32));
            }
        }

        let tile_straddles = touched_froxels.len() > 1;
        if tile_abnormal {
            abnormal_input_tiles += 1;
        }
        if tile_oob_frox {
            oob_froxel_tiles += 1;
            if diagnostic_errors.len() < 16 {
                diagnostic_errors.push(format!(
                    "tile={ti} origin=({px0},{py0}) maps outside froxel grid {grid_w}x{grid_h}"
                ));
            }
        }
        if tile_straddles {
            straddle_tiles += 1;
            if diagnostic_errors.len() < 16 {
                diagnostic_errors.push(format!(
                    "tile={ti} origin=({px0},{py0}) straddles {} froxel cells {:?}",
                    touched_froxels.len(),
                    touched_froxels
                ));
            }
        }

        let tile_class = if tile_abnormal || tile_oob_frox || tile_straddles {
            unknown_tiles += 1;
            FroxelCellClass::Unknown
        } else if gidx0_alive {
            interior_tiles += 1;
            FroxelCellClass::Interior
        } else if any_other_alive {
            edge_tiles += 1;
            FroxelCellClass::Edge
        } else {
            dead_dispatched_tiles += 1;
            FroxelCellClass::DeadDispatched
        };

        for &(fx, fy) in &touched_froxels {
            let idx = (fy as usize) * (grid_w as usize) + (fx as usize);
            if let Some(prev_ti) = cell_owners[idx] {
                if overlap_seen.insert((fx, fy)) {
                    overlap_cells += 1;
                    if diagnostic_errors.len() < 16 {
                        diagnostic_errors.push(format!(
                            "froxel overlap at ({fx},{fy}): tile {prev_ti} and tile {ti}"
                        ));
                    }
                }
                cell_classes[idx] = FroxelCellClass::Unknown;
            } else {
                cell_owners[idx] = Some(ti);
                cell_classes[idx] = tile_class;
            }
        }
    }

    let mut interior_cells = 0usize;
    let mut dead_dispatched_cells = 0usize;
    let mut edge_cells = 0usize;
    let mut undispatched_cells = 0usize;
    let mut unknown_cells = 0usize;
    let mut sample_edge_coords = Vec::new();
    let mut sample_unknown_coords = Vec::new();

    for fy in 0..grid_h {
        for fx in 0..grid_w {
            let cls = cell_classes[(fy as usize) * (grid_w as usize) + (fx as usize)];
            match cls {
                FroxelCellClass::Interior => interior_cells += 1,
                FroxelCellClass::DeadDispatched => dead_dispatched_cells += 1,
                FroxelCellClass::Edge => {
                    edge_cells += 1;
                    if sample_edge_coords.len() < 16 {
                        sample_edge_coords.push([fx, fy]);
                    }
                }
                FroxelCellClass::Undispatched => undispatched_cells += 1,
                FroxelCellClass::Unknown => {
                    unknown_cells += 1;
                    if sample_unknown_coords.len() < 16 {
                        sample_unknown_coords.push([fx, fy]);
                    }
                }
            }
        }
    }

    Ok(WaterTileClassification {
        grid_w,
        grid_h,
        mode_zero,
        dispatched_tiles: n_tiles,
        interior_tiles,
        edge_tiles,
        dead_dispatched_tiles,
        unknown_tiles,
        interior_cells,
        dead_dispatched_cells,
        edge_cells,
        undispatched_cells,
        unknown_cells,
        overlap_cells,
        straddle_tiles,
        oob_froxel_tiles,
        abnormal_input_tiles,
        rt_dims,
        frox_grid_dims,
        tex12_dims: [w12, h12],
        tex12_fmt: fmt12,
        tex9_dims: [w9, h9],
        tex9_fmt: fmt9,
        sampler0_addr_uv: [addr_u, addr_v],
        cell_classes,
        sample_edge_coords,
        sample_unknown_coords,
        missing_fields,
        diagnostic_errors,
    })
}

/// Repacks selected `(fx, fy)` cells across all `z in 0..depth` into a dense tightly-packed
/// buffer `(selected_cells * bpp)` per row x `depth` rows, and evaluates under the UNCHANGED §7.4
/// `evaluate_uav_slice_with_mode` gate, then remaps `top_diffs` back to real `(fx, fy, z)`.
fn eval_partition_subset(
    ref_bytes: &[u8],
    cand_bytes: &[u8],
    dxgi_fmt: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
    slice_pitch: u32,
    selected_xy: &[(u32, u32)],
) -> Result<PartitionMetricSummary> {
    if selected_xy.is_empty() || depth == 0 {
        return Ok(PartitionMetricSummary::trivial_empty(&format!(
            "EmptySubset(fmt={dxgi_fmt})"
        )));
    }
    let bpp = dxgi_format_bpp(dxgi_fmt);
    let pitch = (row_pitch as usize).max((width as usize) * bpp);
    let sp = if slice_pitch as usize >= pitch * (height as usize) {
        slice_pitch as usize
    } else {
        pitch * (height as usize)
    };
    let need_bytes = (depth as usize).saturating_mul(sp);
    if ref_bytes.len() < need_bytes || cand_bytes.len() < need_bytes {
        bail!(
            "UAV buffer truncated: need>={} bytes (w={} h={} d={} rp={} sp={}), ref={} cand={}",
            need_bytes,
            width,
            height,
            depth,
            pitch,
            sp,
            ref_bytes.len(),
            cand_bytes.len()
        );
    }

    let n_xy = selected_xy.len();
    let d_usize = depth as usize;
    let dense_row_bytes = n_xy * bpp;
    let mut ref_pack = vec![0u8; dense_row_bytes * d_usize];
    let mut cand_pack = vec![0u8; dense_row_bytes * d_usize];

    for z in 0..d_usize {
        let z_src = z * sp;
        let z_dst = z * dense_row_bytes;
        for (i, &(fx, fy)) in selected_xy.iter().enumerate() {
            let src_off = z_src + (fy as usize) * pitch + (fx as usize) * bpp;
            let dst_off = z_dst + i * bpp;
            ref_pack[dst_off..dst_off + bpp].copy_from_slice(&ref_bytes[src_off..src_off + bpp]);
            cand_pack[dst_off..dst_off + bpp].copy_from_slice(&cand_bytes[src_off..src_off + bpp]);
        }
    }

    let (rep, _) = evaluate_uav_slice_with_mode(
        &ref_pack,
        &cand_pack,
        dxgi_fmt,
        n_xy as u32,
        depth,
        dense_row_bytes as u32,
        1,
        &UnorderedMode::Ordered,
    )?;

    let mapped_diffs: Vec<DiffSample> = rep
        .top_diffs
        .iter()
        .map(|ds| {
            let idx = (ds.x as usize).min(n_xy.saturating_sub(1));
            let (fx, fy) = selected_xy[idx];
            DiffSample {
                x: fx,
                y: fy,
                z: ds.y,
                score: ds.score,
                detail: ds.detail.clone(),
            }
        })
        .collect();

    Ok(PartitionMetricSummary::from_eval(rep, n_xy, mapped_diffs))
}

/// Evaluates full 3D UAV under unchanged §7.4 `evaluate_uav_slice_with_mode`, handling arbitrary `slice_pitch`.
fn eval_full_3d_uav(
    ref_bytes: &[u8],
    cand_bytes: &[u8],
    dxgi_fmt: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
    slice_pitch: u32,
) -> Result<PartitionMetricSummary> {
    let bpp = dxgi_format_bpp(dxgi_fmt);
    let pitch = (row_pitch as usize).max((width as usize) * bpp);
    let tightly_packed_sp = pitch * (height as usize);
    let sp = if slice_pitch as usize >= tightly_packed_sp {
        slice_pitch as usize
    } else {
        tightly_packed_sp
    };
    let need_bytes = (depth as usize).saturating_mul(sp);
    if ref_bytes.len() < need_bytes || cand_bytes.len() < need_bytes {
        bail!(
            "full 3D UAV buffer truncated: need>={need_bytes}, ref={} cand={}",
            ref_bytes.len(),
            cand_bytes.len()
        );
    }

    let (rep, _) = if sp == tightly_packed_sp && ref_bytes.len() == need_bytes && cand_bytes.len() == need_bytes {
        evaluate_uav_slice_with_mode(
            ref_bytes,
            cand_bytes,
            dxgi_fmt,
            width,
            height,
            pitch as u32,
            depth,
            &UnorderedMode::Ordered,
        )?
    } else {
        let mut r_dense = vec![0u8; tightly_packed_sp * (depth as usize)];
        let mut c_dense = vec![0u8; tightly_packed_sp * (depth as usize)];
        for z in 0..(depth as usize) {
            let src = z * sp;
            let dst = z * tightly_packed_sp;
            r_dense[dst..dst + tightly_packed_sp]
                .copy_from_slice(&ref_bytes[src..src + tightly_packed_sp]);
            c_dense[dst..dst + tightly_packed_sp]
                .copy_from_slice(&cand_bytes[src..src + tightly_packed_sp]);
        }
        evaluate_uav_slice_with_mode(
            &r_dense,
            &c_dense,
            dxgi_fmt,
            width,
            height,
            pitch as u32,
            depth,
            &UnorderedMode::Ordered,
        )?
    };
    let diffs = rep.top_diffs.clone();
    Ok(PartitionMetricSummary::from_eval(
        rep,
        (width as usize) * (height as usize),
        diffs,
    ))
}

fn count_mismatched_cells(
    ref_bytes: &[u8],
    cand_bytes: &[u8],
    dxgi_fmt: u32,
    width: u32,
    height: u32,
    depth: u32,
    row_pitch: u32,
    slice_pitch: u32,
    cells: &[(u32, u32)],
) -> usize {
    let bpp = dxgi_format_bpp(dxgi_fmt);
    let pitch = (row_pitch as usize).max((width as usize) * bpp);
    let sp = if slice_pitch as usize >= pitch * (height as usize) {
        slice_pitch as usize
    } else {
        pitch * (height as usize)
    };
    let mut bad = 0usize;
    for &(fx, fy) in cells {
        let mut cell_bad = false;
        for z in 0..(depth as usize) {
            let off = z * sp + (fy as usize) * pitch + (fx as usize) * bpp;
            if off + bpp > ref_bytes.len() || off + bpp > cand_bytes.len() {
                cell_bad = true;
                break;
            }
            if ref_bytes[off..off + bpp] != cand_bytes[off..off + bpp] {
                cell_bad = true;
                break;
            }
        }
        if cell_bad {
            bad += 1;
        }
    }
    bad
}

#[derive(Debug, Clone)]
pub struct WaterUavEvalSpec {
    pub uav_name: String,
    pub heap_slot: u32,
    pub dxgi_fmt: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub row_pitch: u32,
    pub slice_pitch: u32,
    pub oracle_file: Option<PathBuf>,
    pub cand_file: Option<PathBuf>,
    pub det_ref_file: Option<PathBuf>,
}

/// Evaluates one 3D water froxel UAV across raw full-domain, interior, edge-vs-oracle,
/// edge-vs-det-ref, and interior-oracle-vs-det-ref.
pub fn evaluate_water_uav_partition(
    cls: &WaterTileClassification,
    spec: &WaterUavEvalSpec,
    det_ref_source: &str,
) -> Result<WaterUavPartitionResult> {
    let mut missing_fields = Vec::new();
    let mut fail_reasons = Vec::new();
    let mut top_diffs = Vec::new();

    if spec.width != cls.grid_w || spec.height != cls.grid_h {
        fail_reasons.push(format!(
            "uav {} dims {}x{} do not match classifier froxel grid {}x{}",
            spec.uav_name, spec.width, spec.height, cls.grid_w, cls.grid_h
        ));
    }

    // Anti-cheat guard: Candidate output is STRICTLY FORBIDDEN as independent deterministic ref!
    if det_ref_source.trim().eq_ignore_ascii_case("candidate") {
        fail_reasons.push(format!(
            "candidate_as_reference_forbidden: uav={} det_ref_source='candidate' is strictly prohibited",
            spec.uav_name
        ));
    }
    if let (Some(cf), Some(df)) = (&spec.cand_file, &spec.det_ref_file) {
        let same_path = match (std::fs::canonicalize(cf), std::fs::canonicalize(df)) {
            (Ok(a), Ok(b)) => a == b,
            _ => cf == df,
        };
        if same_path {
            fail_reasons.push(format!(
                "candidate_as_reference_forbidden: uav={} det_ref_file aliases candidate_file ({})",
                spec.uav_name,
                df.display()
            ));
        }
    }

    let load_opt = |opt: &Option<PathBuf>, field: &str, mf: &mut Vec<String>| -> Option<Vec<u8>> {
        match opt {
            None => {
                mf.push(format!("{}.{field}", spec.uav_name));
                None
            }
            Some(p) if !p.exists() => {
                mf.push(format!("{}.{field} (missing file: {})", spec.uav_name, p.display()));
                None
            }
            Some(p) => match std::fs::read(p) {
                Ok(b) => Some(b),
                Err(e) => {
                    mf.push(format!("{}.{field} (unreadable: {e})", spec.uav_name));
                    None
                }
            },
        }
    };

    let ora_bytes = load_opt(&spec.oracle_file, "oracle_file", &mut missing_fields);
    let cand_bytes = load_opt(&spec.cand_file, "candidate_file", &mut missing_fields);
    let det_bytes = load_opt(&spec.det_ref_file, "independent_det_ref_file", &mut missing_fields);

    let mut interior_and_untouched_xy = Vec::new();
    let mut undispatched_xy = Vec::new();
    let mut edge_xy = Vec::new();
    let mut unknown_count = 0usize;

    if spec.width == cls.grid_w && spec.height == cls.grid_h && cls.cell_classes.len() == (cls.grid_w as usize) * (cls.grid_h as usize) {
        for fy in 0..cls.grid_h {
            for fx in 0..cls.grid_w {
                let c = cls.cell_classes[(fy as usize) * (cls.grid_w as usize) + (fx as usize)];
                match c {
                    FroxelCellClass::Interior | FroxelCellClass::DeadDispatched => {
                        interior_and_untouched_xy.push((fx, fy));
                    }
                    FroxelCellClass::Undispatched => {
                        interior_and_untouched_xy.push((fx, fy));
                        undispatched_xy.push((fx, fy));
                    }
                    FroxelCellClass::Edge => {
                        edge_xy.push((fx, fy));
                    }
                    FroxelCellClass::Unknown => {
                        unknown_count += 1;
                    }
                }
            }
        }
    }

    let mut raw_full_domain_vs_oracle = None;
    let mut interior_vs_oracle = None;
    let mut edge_vs_oracle = None;
    let mut edge_vs_det_ref = None;
    let mut interior_oracle_vs_det_ref = None;
    let mut undispatched_mismatch_cells = 0usize;

    if let (Some(ora), Some(cand)) = (&ora_bytes, &cand_bytes) {
        if spec.width == cls.grid_w && spec.height == cls.grid_h {
            // 1. Raw full-domain Oracle vs Candidate (NEVER overwritten!)
            let raw = eval_full_3d_uav(
                ora,
                cand,
                spec.dxgi_fmt,
                spec.width,
                spec.height,
                spec.depth,
                spec.row_pitch,
                spec.slice_pitch,
            )?;
            raw_full_domain_vs_oracle = Some(raw);

            // 2. Interior + DeadDispatched + Undispatched strictly vs original Oracle
            let int_res = eval_partition_subset(
                ora,
                cand,
                spec.dxgi_fmt,
                spec.width,
                spec.height,
                spec.depth,
                spec.row_pitch,
                spec.slice_pitch,
                &interior_and_untouched_xy,
            )?;
            undispatched_mismatch_cells = count_mismatched_cells(
                ora,
                cand,
                spec.dxgi_fmt,
                spec.width,
                spec.height,
                spec.depth,
                spec.row_pitch,
                spec.slice_pitch,
                &undispatched_xy,
            );
            if !int_res.passed {
                fail_reasons.push(format!(
                    "water_interior_mismatch({}): {}",
                    spec.uav_name,
                    int_res.fail_reasons.join("; ")
                ));
                for d in int_res.top_diffs.iter().take(8) {
                    if top_diffs.len() < 16 {
                        top_diffs.push(DiffSample {
                            x: d.x,
                            y: d.y,
                            z: d.z,
                            score: d.score,
                            detail: format!("[{}:interior_vs_oracle] {}", spec.uav_name, d.detail),
                        });
                    }
                }
            }
            if undispatched_mismatch_cells > 0 {
                fail_reasons.push(format!(
                    "water_undispatched_modified({}): {} undispatched froxel cells differed from oracle",
                    spec.uav_name, undispatched_mismatch_cells
                ));
            }
            interior_vs_oracle = Some(int_res);

            // 3. Edge diagnostic vs original Oracle (informational UB documentation; never overwrites raw)
            let eo_res = eval_partition_subset(
                ora,
                cand,
                spec.dxgi_fmt,
                spec.width,
                spec.height,
                spec.depth,
                spec.row_pitch,
                spec.slice_pitch,
                &edge_xy,
            )?;
            edge_vs_oracle = Some(eo_res);

            // 4. Edge strictly vs independent deterministic reference + interior consistency check
            if let Some(det) = &det_bytes {
                // 4a. Reverse-misclassification / ref-integrity check: det_ref MUST match oracle_orig on Interior!
                let io_det = eval_partition_subset(
                    ora,
                    det,
                    spec.dxgi_fmt,
                    spec.width,
                    spec.height,
                    spec.depth,
                    spec.row_pitch,
                    spec.slice_pitch,
                    &interior_and_untouched_xy,
                )?;
                if !io_det.passed {
                    fail_reasons.push(format!(
                        "water_reverse_misclassification_or_det_ref_interior_mismatch({}): det_ref disagrees with oracle_orig on Interior/Undispatched ({})",
                        spec.uav_name,
                        io_det.fail_reasons.join("; ")
                    ));
                    for d in io_det.top_diffs.iter().take(8) {
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: d.x,
                                y: d.y,
                                z: d.z,
                                score: d.score,
                                detail: format!(
                                    "[{}:interior_oracle_vs_det_ref] {}",
                                    spec.uav_name, d.detail
                                ),
                            });
                        }
                    }
                }
                interior_oracle_vs_det_ref = Some(io_det);

                // 4b. Edge strict §7.4 comparison: det_ref vs candidate
                let ed_res = eval_partition_subset(
                    det,
                    cand,
                    spec.dxgi_fmt,
                    spec.width,
                    spec.height,
                    spec.depth,
                    spec.row_pitch,
                    spec.slice_pitch,
                    &edge_xy,
                )?;
                if !ed_res.passed {
                    fail_reasons.push(format!(
                        "water_edge_det_ref_mismatch({}): {}",
                        spec.uav_name,
                        ed_res.fail_reasons.join("; ")
                    ));
                    for d in ed_res.top_diffs.iter().take(8) {
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: d.x,
                                y: d.y,
                                z: d.z,
                                score: d.score,
                                detail: format!("[{}:edge_vs_det_ref] {}", spec.uav_name, d.detail),
                            });
                        }
                    }
                }
                edge_vs_det_ref = Some(ed_res);
            }
        }
    }

    if unknown_count > 0 {
        fail_reasons.push(format!(
            "water_unknown_region_unverified({}): {} froxel cells classified Unknown (never waived)",
            spec.uav_name, unknown_count
        ));
    }

    Ok(WaterUavPartitionResult {
        uav_name: spec.uav_name.clone(),
        heap_slot: spec.heap_slot,
        dxgi_fmt: spec.dxgi_fmt,
        width: spec.width,
        height: spec.height,
        depth: spec.depth,
        row_pitch: spec.row_pitch,
        slice_pitch: spec.slice_pitch,
        oracle_present: ora_bytes.is_some(),
        candidate_present: cand_bytes.is_some(),
        det_ref_present: det_bytes.is_some(),
        raw_full_domain_vs_oracle,
        interior_vs_oracle,
        edge_vs_oracle,
        edge_vs_det_ref,
        interior_oracle_vs_det_ref,
        undispatched_mismatch_cells,
        unknown_cell_count: unknown_count,
        missing_fields,
        fail_reasons,
        top_diffs,
    })
}

struct ExternalMaskAudit {
    checked: bool,
    interior_labeled_as_edge: usize,
    edge_labeled_as_interior: usize,
    other_mismatches: usize,
    overlap_entries: usize,
    missing_cells: usize,
    missing_fields: Vec<String>,
    fail_reasons: Vec<String>,
}

fn audit_external_mask(
    path: &Path,
    cls: &WaterTileClassification,
) -> Result<ExternalMaskAudit> {
    if !path.exists() {
        return Ok(ExternalMaskAudit {
            checked: false,
            interior_labeled_as_edge: 0,
            edge_labeled_as_interior: 0,
            other_mismatches: 0,
            overlap_entries: 0,
            missing_cells: (cls.grid_w as usize) * (cls.grid_h as usize),
            missing_fields: vec![format!("external_mask_file (missing: {})", path.display())],
            fail_reasons: Vec::new(),
        });
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading external_mask_file {}", path.display()))?;
    let text = text.trim_start_matches('\u{FEFF}');
    let mut seen: BTreeMap<(u32, u32), FroxelCellClass> = BTreeMap::new();
    let mut overlap_entries = 0usize;
    let mut fail_reasons = Vec::new();
    let mut missing_fields = Vec::new();

    for (ln_no, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(',').map(|s| s.trim()).collect();
        if parts.len() != 3 {
            missing_fields.push(format!(
                "external_mask_line_{}: expected 'fx,fy,class', got '{}'",
                ln_no + 1,
                line
            ));
            continue;
        }
        let Ok(fx) = parts[0].parse::<u32>() else {
            missing_fields.push(format!("external_mask_line_{}: invalid fx '{}'", ln_no + 1, parts[0]));
            continue;
        };
        let Ok(fy) = parts[1].parse::<u32>() else {
            missing_fields.push(format!("external_mask_line_{}: invalid fy '{}'", ln_no + 1, parts[1]));
            continue;
        };
        let Some(lbl) = FroxelCellClass::parse_mask_label(parts[2]) else {
            missing_fields.push(format!(
                "external_mask_line_{}: unknown class '{}'",
                ln_no + 1,
                parts[2]
            ));
            continue;
        };
        if fx >= cls.grid_w || fy >= cls.grid_h {
            fail_reasons.push(format!(
                "external_mask_oob: ({fx},{fy}) outside {}x{}",
                cls.grid_w, cls.grid_h
            ));
            continue;
        }
        if seen.insert((fx, fy), lbl).is_some() {
            overlap_entries += 1;
        }
    }

    let total_cells = (cls.grid_w as usize) * (cls.grid_h as usize);
    let missing_cells = total_cells.saturating_sub(seen.len());
    if overlap_entries > 0 {
        fail_reasons.push(format!(
            "water_tile_overlap_detected: external_mask has {overlap_entries} duplicate coordinates"
        ));
    }
    if missing_cells > 0 {
        missing_fields.push(format!(
            "water_incomplete_partition_mask: covers {}/{total_cells} cells ({missing_cells} missing)",
            seen.len()
        ));
    }

    let mut interior_labeled_as_edge = 0usize;
    let mut edge_labeled_as_interior = 0usize;
    let mut other_mismatches = 0usize;

    for (&(fx, fy), &mask_cls) in &seen {
        let true_cls = cls.cell_classes[(fy as usize) * (cls.grid_w as usize) + (fx as usize)];
        if mask_cls != true_cls {
            match (true_cls, mask_cls) {
                (FroxelCellClass::Interior | FroxelCellClass::DeadDispatched | FroxelCellClass::Undispatched, FroxelCellClass::Edge) => {
                    interior_labeled_as_edge += 1;
                }
                (FroxelCellClass::Edge, FroxelCellClass::Interior | FroxelCellClass::DeadDispatched | FroxelCellClass::Undispatched) => {
                    edge_labeled_as_interior += 1;
                }
                _ => {
                    other_mismatches += 1;
                }
            }
        }
    }

    if interior_labeled_as_edge > 0 || edge_labeled_as_interior > 0 || other_mismatches > 0 {
        fail_reasons.push(format!(
            "water_reverse_misclassification_detected: external_mask disagrees with input-only classifier (interior_as_edge={interior_labeled_as_edge}, edge_as_interior={edge_labeled_as_interior}, other={other_mismatches})"
        ));
    }

    Ok(ExternalMaskAudit {
        checked: true,
        interior_labeled_as_edge,
        edge_labeled_as_interior,
        other_mismatches,
        overlap_entries,
        missing_cells,
        missing_fields,
        fail_reasons,
    })
}

fn resolve_rel(base: &Path, raw: &str) -> Option<PathBuf> {
    let t = raw.trim();
    if t.is_empty() || t == "-" || t.eq_ignore_ascii_case("none") {
        return None;
    }
    let p = PathBuf::from(t);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(base.join(p))
    }
}

fn parse_uav_line(base: &Path, val: &str) -> Result<WaterUavEvalSpec> {
    let mut parts = val.split(',');
    let uav_name = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("empty uav spec"))?
        .to_string();
    let mut heap_slot = 0u32;
    let mut dxgi_fmt = 26u32;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut depth = 1u32;
    let mut row_pitch = 0u32;
    let mut slice_pitch = 0u32;
    let mut oracle_file = None;
    let mut cand_file = None;
    let mut det_ref_file = None;

    for tok in parts {
        let Some((k, v)) = tok.split_once('=') else {
            bail!("invalid uav token '{tok}' (expected key=value)");
        };
        let k = k.trim();
        let v = v.trim();
        match k {
            "slot" | "heap_slot" => heap_slot = v.parse()?,
            "fmt" | "dxgi_fmt" => dxgi_fmt = v.parse()?,
            "w" | "width" => width = v.parse()?,
            "h" | "height" => height = v.parse()?,
            "d" | "depth" => depth = v.parse()?,
            "row_pitch" | "rp" => row_pitch = v.parse()?,
            "slice_pitch" | "sp" => slice_pitch = v.parse()?,
            "oracle" | "oracle_file" => oracle_file = resolve_rel(base, v),
            "cand" | "candidate" | "cand_file" => cand_file = resolve_rel(base, v),
            "det_ref" | "det_ref_file" => det_ref_file = resolve_rel(base, v),
            other => bail!("unknown uav key '{other}'"),
        }
    }

    Ok(WaterUavEvalSpec {
        uav_name,
        heap_slot,
        dxgi_fmt,
        width,
        height,
        depth,
        row_pitch,
        slice_pitch,
        oracle_file,
        cand_file,
        det_ref_file,
    })
}

/// Standalone CLI entry point for `--verify-water-edge-partition <G6WATEREDGE1 manifest>`.
pub fn run_standalone_water_edge_manifest(manifest_path: &Path) -> Result<WaterEdgePartitionReport> {
    let base_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading water edge manifest {}", manifest_path.display()))?;
    let text = text.trim_start_matches('\u{FEFF}');

    let mut case_name = manifest_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("water_edge_case")
        .to_string();
    let mut shader_key = WATER_SHADER_KEY.to_string();
    let mut snapshot_dir: Option<PathBuf> = None;
    let mut det_ref_source = "unspecified".to_string();
    let mut external_mask_file: Option<PathBuf> = None;
    let mut auto_uavs = false;
    let mut uav1_oracle_ov: Option<PathBuf> = None;
    let mut uav1_cand_ov: Option<PathBuf> = None;
    let mut uav1_det_ov: Option<PathBuf> = None;
    let mut uav2_oracle_ov: Option<PathBuf> = None;
    let mut uav2_cand_ov: Option<PathBuf> = None;
    let mut uav2_det_ov: Option<PathBuf> = None;
    let mut uav_specs: Vec<WaterUavEvalSpec> = Vec::new();
    let mut grid_w_ov: Option<u32> = None;
    let mut grid_h_ov: Option<u32> = None;
    let mut header_seen = false;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line == "# G6WATEREDGE1" {
            header_seen = true;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            bail!("invalid line in {}: '{}'", manifest_path.display(), line);
        };
        let k = k.trim();
        let v = v.trim();
        match k {
            "name" | "case_name" => case_name = v.to_string(),
            "shader_key" | "key" => shader_key = v.to_ascii_lowercase(),
            "snapshot_dir" => snapshot_dir = resolve_rel(base_dir, v),
            "det_ref_source" => det_ref_source = v.to_string(),
            "external_mask_file" => external_mask_file = resolve_rel(base_dir, v),
            "auto_uavs" => auto_uavs = v == "1" || v.eq_ignore_ascii_case("true"),
            "grid_w" => grid_w_ov = Some(v.parse()?),
            "grid_h" => grid_h_ov = Some(v.parse()?),
            "uav1_oracle" => uav1_oracle_ov = resolve_rel(base_dir, v),
            "uav1_cand" => uav1_cand_ov = resolve_rel(base_dir, v),
            "uav1_det_ref" => uav1_det_ov = resolve_rel(base_dir, v),
            "uav2_oracle" => uav2_oracle_ov = resolve_rel(base_dir, v),
            "uav2_cand" => uav2_cand_ov = resolve_rel(base_dir, v),
            "uav2_det_ref" => uav2_det_ov = resolve_rel(base_dir, v),
            "uav" => uav_specs.push(parse_uav_line(base_dir, v)?),
            other => bail!("unknown key '{other}' in G6WATEREDGE1 manifest"),
        }
    }
    if !header_seen {
        bail!(
            "{} missing '# G6WATEREDGE1' header",
            manifest_path.display()
        );
    }

    // Scope guard: strictly bound to 24126c14dc7619b082ef571296038890!
    if shader_key != WATER_SHADER_KEY {
        return Ok(WaterEdgePartitionReport {
            case_name,
            shader_key: shader_key.clone(),
            shader_name: WATER_SHADER_NAME.to_string(),
            status: "FAIL".to_string(),
            reason_code: "water_edge_partition_wrong_shader_key".to_string(),
            overall_pass: false,
            partitioned_dual_ref_pass: false,
            raw_full_domain_pass: None,
            raw_full_domain_preserved: true,
            real_hw_equivalence_proven: false,
            det_ref_source,
            external_mask_checked: false,
            mask_interior_labeled_as_edge: 0,
            mask_edge_labeled_as_interior: 0,
            mask_other_mismatches: 0,
            mask_overlap_entries: 0,
            mask_missing_cells: 0,
            classification: None,
            uav_results: Vec::new(),
            missing_fields: Vec::new(),
            fail_reasons: vec![format!(
                "water_edge_partition_wrong_shader_key: mode is exclusively scoped to {WATER_SHADER_KEY}, got {shader_key}"
            )],
            top_diffs: Vec::new(),
        });
    }

    let Some(snap_dir) = snapshot_dir else {
        return Ok(WaterEdgePartitionReport {
            case_name,
            shader_key,
            shader_name: WATER_SHADER_NAME.to_string(),
            status: "BLOCKED".to_string(),
            reason_code: "missing_water_classifier_input".to_string(),
            overall_pass: false,
            partitioned_dual_ref_pass: false,
            raw_full_domain_pass: None,
            raw_full_domain_preserved: true,
            real_hw_equivalence_proven: false,
            det_ref_source,
            external_mask_checked: false,
            mask_interior_labeled_as_edge: 0,
            mask_edge_labeled_as_interior: 0,
            mask_other_mismatches: 0,
            mask_overlap_entries: 0,
            mask_missing_cells: 0,
            classification: None,
            uav_results: Vec::new(),
            missing_fields: vec!["snapshot_dir (G6CAP1 pre-dispatch inputs)".to_string()],
            fail_reasons: Vec::new(),
            top_diffs: Vec::new(),
        });
    };

    if !snap_dir.join("manifest.txt").exists() {
        return Ok(WaterEdgePartitionReport {
            case_name,
            shader_key,
            shader_name: WATER_SHADER_NAME.to_string(),
            status: "BLOCKED".to_string(),
            reason_code: "missing_water_classifier_input".to_string(),
            overall_pass: false,
            partitioned_dual_ref_pass: false,
            raw_full_domain_pass: None,
            raw_full_domain_preserved: true,
            real_hw_equivalence_proven: false,
            det_ref_source,
            external_mask_checked: false,
            mask_interior_labeled_as_edge: 0,
            mask_edge_labeled_as_interior: 0,
            mask_other_mismatches: 0,
            mask_overlap_entries: 0,
            mask_missing_cells: 0,
            classification: None,
            uav_results: Vec::new(),
            missing_fields: vec![format!(
                "snapshot_dir/manifest.txt missing ({})",
                snap_dir.display()
            )],
            fail_reasons: Vec::new(),
            top_diffs: Vec::new(),
        });
    }

    let snap = CaptureSnapshot::load(&snap_dir)?;
    if !snap.key_hex.eq_ignore_ascii_case(WATER_SHADER_KEY) {
        return Ok(WaterEdgePartitionReport {
            case_name,
            shader_key: snap.key_hex.clone(),
            shader_name: snap.name.clone(),
            status: "FAIL".to_string(),
            reason_code: "water_edge_partition_wrong_shader_key".to_string(),
            overall_pass: false,
            partitioned_dual_ref_pass: false,
            raw_full_domain_pass: None,
            raw_full_domain_preserved: true,
            real_hw_equivalence_proven: false,
            det_ref_source,
            external_mask_checked: false,
            mask_interior_labeled_as_edge: 0,
            mask_edge_labeled_as_interior: 0,
            mask_other_mismatches: 0,
            mask_overlap_entries: 0,
            mask_missing_cells: 0,
            classification: None,
            uav_results: Vec::new(),
            missing_fields: Vec::new(),
            fail_reasons: vec![format!(
                "snapshot key {} does not match {WATER_SHADER_KEY}",
                snap.key_hex
            )],
            top_diffs: Vec::new(),
        });
    }

    // Auto-populate uav1 (t1+16) & uav2 (t1+17) when requested and no explicit uav lines given
    if auto_uavs && uav_specs.is_empty() {
        let t1 = snap.root_words[1] >> 5;
        for (off, uname, o_ov, c_ov, d_ov) in [
            (
                T1_UAV1_FROX_OFF,
                "uav1_frox_r11g11b10",
                uav1_oracle_ov.clone(),
                uav1_cand_ov.clone(),
                uav1_det_ov.clone(),
            ),
            (
                T1_UAV2_FROX_OFF,
                "uav2_frox_r10g10b10a2",
                uav2_oracle_ov.clone(),
                uav2_cand_ov.clone(),
                uav2_det_ov.clone(),
            ),
        ] {
            if let Some(s) = find_slot(&snap, t1 + off) {
                uav_specs.push(WaterUavEvalSpec {
                    uav_name: uname.to_string(),
                    heap_slot: s.heap_slot,
                    dxgi_fmt: s.view_fmt,
                    width: s.width as u32,
                    height: s.height,
                    depth: s.depth_or_array as u32,
                    row_pitch: s.row_pitch,
                    slice_pitch: s.slice_pitch,
                    oracle_file: o_ov.or_else(|| s.post_file.clone()),
                    cand_file: c_ov,
                    det_ref_file: d_ov,
                });
            }
        }
    }

    let gw_hint = grid_w_ov.or_else(|| uav_specs.first().map(|u| u.width));
    let gh_hint = grid_h_ov.or_else(|| uav_specs.first().map(|u| u.height));
    let cls = classify_water_tiles_from_snapshot(&snap, gw_hint, gh_hint)?;

    let mut missing_fields = cls.missing_fields.clone();
    let mut fail_reasons = Vec::new();
    let mut top_diffs = Vec::new();

    if !cls.missing_fields.is_empty() {
        return Ok(WaterEdgePartitionReport {
            case_name,
            shader_key,
            shader_name: WATER_SHADER_NAME.to_string(),
            status: "BLOCKED".to_string(),
            reason_code: "missing_water_classifier_input".to_string(),
            overall_pass: false,
            partitioned_dual_ref_pass: false,
            raw_full_domain_pass: None,
            raw_full_domain_preserved: true,
            real_hw_equivalence_proven: false,
            det_ref_source,
            external_mask_checked: false,
            mask_interior_labeled_as_edge: 0,
            mask_edge_labeled_as_interior: 0,
            mask_other_mismatches: 0,
            mask_overlap_entries: 0,
            mask_missing_cells: 0,
            classification: Some(cls),
            uav_results: Vec::new(),
            missing_fields,
            fail_reasons,
            top_diffs,
        });
    }

    // Structural input classification failure checks (overlap, straddle, abnormal NaN/Inf, OOB)
    if cls.overlap_cells > 0 {
        fail_reasons.push(format!(
            "water_tile_overlap_detected: {} overlapping froxel cells",
            cls.overlap_cells
        ));
    }
    if cls.straddle_tiles > 0 {
        fail_reasons.push(format!(
            "water_non_aligned_froxel_straddle: {} tiles straddle >1 froxel cell",
            cls.straddle_tiles
        ));
    }
    if cls.abnormal_input_tiles > 0 {
        fail_reasons.push(format!(
            "water_abnormal_input_numeric: {} tiles had NaN/Inf input depth or CB dims",
            cls.abnormal_input_tiles
        ));
    }
    if cls.oob_froxel_tiles > 0 {
        fail_reasons.push(format!(
            "water_oob_froxel_tile: {} tiles mapped outside froxel grid {}x{}",
            cls.oob_froxel_tiles, cls.grid_w, cls.grid_h
        ));
    }
    for de in &cls.diagnostic_errors {
        fail_reasons.push(de.clone());
    }

    // Optional external mask audit against input-only classifier
    let mut external_mask_checked = false;
    let mut mask_interior_labeled_as_edge = 0usize;
    let mut mask_edge_labeled_as_interior = 0usize;
    let mut mask_other_mismatches = 0usize;
    let mut mask_overlap_entries = 0usize;
    let mut mask_missing_cells = 0usize;
    if let Some(mpath) = &external_mask_file {
        let ma = audit_external_mask(mpath, &cls)?;
        external_mask_checked = ma.checked;
        mask_interior_labeled_as_edge = ma.interior_labeled_as_edge;
        mask_edge_labeled_as_interior = ma.edge_labeled_as_interior;
        mask_other_mismatches = ma.other_mismatches;
        mask_overlap_entries = ma.overlap_entries;
        mask_missing_cells = ma.missing_cells;
        missing_fields.extend(ma.missing_fields);
        fail_reasons.extend(ma.fail_reasons);
    }

    if uav_specs.is_empty() {
        missing_fields.push("uav_targets (specify auto_uavs=1 or uav=... lines)".to_string());
    }

    let mut uav_results = Vec::with_capacity(uav_specs.len());
    for spec in &uav_specs {
        let ures = evaluate_water_uav_partition(&cls, spec, &det_ref_source)?;
        missing_fields.extend(ures.missing_fields.clone());
        fail_reasons.extend(ures.fail_reasons.clone());
        for d in &ures.top_diffs {
            if top_diffs.len() < 16 {
                top_diffs.push(d.clone());
            }
        }
        uav_results.push(ures);
    }

    // Compute raw_full_domain_pass strictly from raw_full_domain_vs_oracle (NEVER overwritten!)
    let raw_full_domain_pass = if uav_results.is_empty()
        || uav_results
            .iter()
            .any(|u| u.raw_full_domain_vs_oracle.is_none())
    {
        None
    } else {
        Some(
            uav_results
                .iter()
                .all(|u| u.raw_full_domain_vs_oracle.as_ref().is_some_and(|r| r.passed)),
        )
    };

    // Priority order of verdict:
    // 1. Any explicit hard FAIL reason (anti-cheat, overlap, straddle, abnormal numeric,
    //    reverse misclassification, interior mismatch, edge det_ref mismatch) -> FAIL (exit 1)
    // 2. Otherwise, any missing required field (missing candidate, missing det_ref, incomplete mask)
    //    -> BLOCKED (exit 2, overall_pass = false)
    // 3. Otherwise -> PASS_PARTITIONED_DUAL_REF (exit 0, overall_pass = true, while keeping raw_full_domain_pass truthful!)
    let (status, reason_code, overall_pass) = if !fail_reasons.is_empty() {
        let rc = pick_primary_fail_reason(&fail_reasons);
        ("FAIL".to_string(), rc, false)
    } else if !missing_fields.is_empty() {
        let rc = pick_primary_missing_reason(&missing_fields);
        ("BLOCKED".to_string(), rc, false)
    } else {
        (
            "PASS_PARTITIONED_DUAL_REF".to_string(),
            "partitioned_dual_ref_strict_pass".to_string(),
            true,
        )
    };

    Ok(WaterEdgePartitionReport {
        case_name,
        shader_key,
        shader_name: WATER_SHADER_NAME.to_string(),
        status,
        reason_code,
        overall_pass,
        partitioned_dual_ref_pass: overall_pass,
        raw_full_domain_pass,
        raw_full_domain_preserved: true,
        real_hw_equivalence_proven: false,
        det_ref_source,
        external_mask_checked,
        mask_interior_labeled_as_edge,
        mask_edge_labeled_as_interior,
        mask_other_mismatches,
        mask_overlap_entries,
        mask_missing_cells,
        classification: Some(cls),
        uav_results,
        missing_fields,
        fail_reasons,
        top_diffs,
    })
}

fn pick_primary_fail_reason(reasons: &[String]) -> String {
    let ordered = [
        "candidate_as_reference_forbidden",
        "water_reverse_misclassification_detected",
        "water_reverse_misclassification_or_det_ref_interior_mismatch",
        "water_tile_overlap_detected",
        "water_non_aligned_froxel_straddle",
        "water_abnormal_input_numeric",
        "water_oob_froxel_tile",
        "water_interior_mismatch",
        "water_undispatched_modified",
        "water_edge_det_ref_mismatch",
        "water_unknown_region_unverified",
    ];
    for key in ordered {
        if reasons.iter().any(|r| r.contains(key)) {
            return key.to_string();
        }
    }
    "water_edge_partition_fail".to_string()
}

fn pick_primary_missing_reason(missing: &[String]) -> String {
    if missing.iter().any(|m| m.contains("water_incomplete_partition_mask")) {
        "water_incomplete_partition_mask".to_string()
    } else if missing.iter().any(|m| m.contains("independent_det_ref_file")) {
        "missing_independent_deterministic_ref".to_string()
    } else if missing.iter().any(|m| m.contains("candidate_file") || m.contains("oracle_file")) {
        "missing_water_output_input".to_string()
    } else {
        "missing_water_classifier_input".to_string()
    }
}

/// Helper used by clean-room tests to build a minimal legal `G6CAP1` snapshot for `24126c14dc76`
/// without depending on any external game assets or GPU hardware.
#[cfg(test)]
pub fn write_cleanroom_water_snapshot(
    dir: &Path,
    rt_dims: [f32; 4],
    frox_grid_dims: [f32; 2],
    uav_dims: [u32; 3],
    tex12_dims: [u32; 2],
    tex12_data: &[f32],
    tex9_dims: [u32; 2],
    tex9_data: &[f32],
    tiles: &[(u16, u16)],
    mode_zero: bool,
    sampler0_addr_uv: [u32; 2],
) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let t0_base = 100u32;
    let t1_base = 200u32;
    let rw0 = t0_base << 5;
    let rw1 = t1_base << 5;
    let rw10 = if mode_zero { 0u32 } else { 1u32 };

    let mut ei_bytes = Vec::with_capacity(12);
    ei_bytes.extend_from_slice(&(tiles.len() as u32).to_le_bytes());
    ei_bytes.extend_from_slice(&1u32.to_le_bytes());
    ei_bytes.extend_from_slice(&1u32.to_le_bytes());
    std::fs::write(dir.join("ei_args.bin"), &ei_bytes)?;

    let mut tile_bytes = Vec::with_capacity(tiles.len() * 4);
    for &(px0, py0) in tiles {
        let packed = (px0 as u32) | ((py0 as u32) << 16);
        tile_bytes.extend_from_slice(&packed.to_le_bytes());
    }
    let tile_file = format!("slot_{}_pre.bin", t1_base + T1_TILE_LIST_OFF);
    std::fs::write(dir.join(&tile_file), &tile_bytes)?;

    let mut wcb = vec![0u8; 64];
    for (i, &v) in rt_dims.iter().enumerate() {
        wcb[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    let wcb_file = format!("slot_{}_pre.bin", t1_base + T1_WATER_CB_OFF);
    std::fs::write(dir.join(&wcb_file), &wcb)?;

    let mut gcb = vec![0u8; 512];
    gcb[464..468].copy_from_slice(&frox_grid_dims[0].to_le_bytes());
    gcb[468..472].copy_from_slice(&frox_grid_dims[1].to_le_bytes());
    let gcb_file = format!("slot_{}_pre.bin", t0_base + T0_WATER_GLOB_CB_OFF);
    std::fs::write(dir.join(&gcb_file), &gcb)?;

    let rp12 = tex12_dims[0] * 4;
    let mut b12 = Vec::with_capacity((tex12_dims[0] * tex12_dims[1] * 4) as usize);
    for &v in tex12_data {
        b12.extend_from_slice(&v.to_le_bytes());
    }
    let t12_file = format!("slot_{}_pre.bin", t1_base + T1_TEX12_WATER_DEPTH_OFF);
    std::fs::write(dir.join(&t12_file), &b12)?;

    let rp9 = tex9_dims[0] * 4;
    let mut b9 = Vec::with_capacity((tex9_dims[0] * tex9_dims[1] * 4) as usize);
    for &v in tex9_data {
        b9.extend_from_slice(&v.to_le_bytes());
    }
    let t9_file = format!("slot_{}_pre.bin", t1_base + T1_TEX9_DEPTH_OFF);
    std::fs::write(dir.join(&t9_file), &b9)?;

    let uav_rp = uav_dims[0] * 4;
    let uav_sp = uav_rp * uav_dims[1];
    let zero_uav = vec![0u8; (uav_sp * uav_dims[2]) as usize];
    let u1_pre = format!("slot_{}_pre.bin", t1_base + T1_UAV1_FROX_OFF);
    let u2_pre = format!("slot_{}_pre.bin", t1_base + T1_UAV2_FROX_OFF);
    std::fs::write(dir.join(&u1_pre), &zero_uav)?;
    std::fs::write(dir.join(&u2_pre), &zero_uav)?;

    let mut rw_str = String::new();
    for i in 0..36 {
        if i > 0 {
            rw_str.push(',');
        }
        let val = match i {
            0 => rw0,
            1 => rw1,
            10 => rw10,
            _ => 0,
        };
        rw_str.push_str(&val.to_string());
    }

    let manifest = format!(
        "# G6CAP1\n\
         key={WATER_SHADER_KEY}\n\
         name={WATER_SHADER_NAME}\n\
         wave=64\n\
         dispatch_kind=indirect\n\
         dispatch_xyz=1,1,1\n\
         ei_arg_off=0\n\
         ei_max_cnt=1\n\
         ei_stride=12\n\
         ei_arg_file=ei_args.bin\n\
         ei_has_cnt=0\n\
         ei_cnt_u32=0\n\
         root_words={rw_str}\n\
         root_srv_slots=255,255,255,255,255,255,255\n\
         sampler=0,21,{},{},3,0,1,1,0,0,0,0,0,1094713344\n\
         slot={},0,1,0,1,39,512,1,1,1,0,128,0,1,0,0,0,512,512,{gcb_file},-,1,1\n\
         slot={},0,1,0,1,42,{},1,1,1,0,{},0,0,0,0,0,{},{},{tile_file},-,1,2\n\
         slot={},0,3,41,4,41,{},{},1,1,0,0,0,0,0,0,0,{},{},{t9_file},-,1,3\n\
         slot={},0,3,41,4,41,{},{},1,1,0,0,0,0,0,0,0,{},{},{t12_file},-,1,4\n\
         slot={},1,4,26,8,26,{},{},{},1,0,0,0,0,0,0,0,{},{},{u1_pre},-,1,5\n\
         slot={},1,4,24,8,24,{},{},{},1,0,0,0,0,0,0,0,{},{},{u2_pre},-,1,6\n\
         slot={},0,1,0,1,39,64,1,1,1,0,16,0,1,0,0,0,64,64,{wcb_file},-,1,7\n",
        sampler0_addr_uv[0],
        sampler0_addr_uv[1],
        t0_base + T0_WATER_GLOB_CB_OFF,
        t1_base + T1_TILE_LIST_OFF,
        tile_bytes.len(),
        tiles.len(),
        tile_bytes.len(),
        tile_bytes.len(),
        t1_base + T1_TEX9_DEPTH_OFF,
        tex9_dims[0],
        tex9_dims[1],
        rp9,
        rp9 * tex9_dims[1],
        t1_base + T1_TEX12_WATER_DEPTH_OFF,
        tex12_dims[0],
        tex12_dims[1],
        rp12,
        rp12 * tex12_dims[1],
        t1_base + T1_UAV1_FROX_OFF,
        uav_dims[0],
        uav_dims[1],
        uav_dims[2],
        uav_rp,
        uav_sp,
        t1_base + T1_UAV2_FROX_OFF,
        uav_dims[0],
        uav_dims[1],
        uav_dims[2],
        uav_rp,
        uav_sp,
        t1_base + T1_WATER_CB_OFF,
    );
    std::fs::write(dir.join("manifest.txt"), manifest)?;
    Ok(())
}
