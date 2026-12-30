//! Clean-room shared Vertex Shader (VS) & Geometry Shader (GS) Stream-Out (`SOSetTargets`)
//! contract derivation, static `OSG1`/`PSV0` validation, and typed per-vertex readback comparator.
//!
//! Unlocks independent verification for BOTH `VS (1,209 unique)` and `GS (8 unique, incl.
//! 3 unique GS_VoxelizeGeneric / 195 keys)` = `1,217` unique shaders (`needs_hw = false`).
//!
//! Readback wire format (`SO_OUTPUT_KEY = 0xFFFF_FFF1`):
//!   `[0..8]`  = little-endian `u64` GPU `BufferFilledSizeLocation` (exact emitted byte count)
//!   `[8..]`   = raw interleaved Stream-Out vertex buffer bytes (`stride = vertex_stride_bytes`)

use anyhow::{Context, Result, ensure};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::batch::json_escape;
use crate::metrics::{DiffSample, EvalReport};
use crate::preflight::{DxilStage, SigElement, inspect_dxbc_static};

/// Reserved output map key for Stream-Out readback (`[8B filled_size_u64 || vertex_payload]`).
pub const SO_OUTPUT_KEY: u32 = 0xFFFF_FFF1;

/// D3D12 Stream-Out hard spec limits.
pub const D3D12_SO_MAX_STRIDE_BYTES: usize = 2048;
pub const D3D12_SO_MAX_COMPONENTS_PER_STREAM: usize = 128;

/// One contiguous `D3D12_SO_DECLARATION_ENTRY` derived from DXBC `OSG1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamOutEntry {
    pub stream: u32,
    pub semantic_name: String,
    pub semantic_index: u32,
    pub start_component: u8,
    pub component_count: u8,
    pub output_slot: u8,
    /// DXBC component type: `1 = u32`, `2 = i32`, `3 = f32`.
    pub comp_type: u32,
    pub register: u32,
    pub byte_offset_in_vertex: usize,
}

/// Shared VS/GS Stream-Out contract derived deterministically from a shader's `OSG1` chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamOutContract {
    pub stage: DxilStage,
    pub target_stream: u32,
    pub entries: Vec<StreamOutEntry>,
    pub vertex_stride_bytes: usize,
    pub total_scalar_components: usize,
}

impl StreamOutContract {
    /// Derives a canonical interleaved slot-0 `D3D12_STREAM_OUTPUT_DESC` layout from `OSG1`.
    pub fn from_osg1(stage: DxilStage, osg1: &[SigElement], target_stream: u32) -> Result<Self> {
        ensure!(
            matches!(stage, DxilStage::Vertex | DxilStage::Geometry),
            "Stream-Out contract applies only to VS/GS, got {}",
            stage.as_str()
        );
        ensure!(target_stream <= 3, "invalid SO stream index {} (must be 0..=3)", target_stream);

        // Collect streamable elements for target_stream, sorted canonically by (register, lowest_bit)
        let mut filtered: Vec<&SigElement> = osg1
            .iter()
            .filter(|e| e.stream == target_stream && e.register != u32::MAX && (e.mask & 0x0F) != 0)
            .collect();
        filtered.sort_by_key(|e| (e.register, (e.mask & 0x0F).trailing_zeros(), e.semantic_index));

        let mut entries = Vec::new();
        let mut byte_offset = 0usize;
        let mut total_components = 0usize;

        for elem in filtered {
            let m = elem.mask & 0x0F;
            // Split mask into maximal contiguous component runs (compliant with D3D12_SO_DECLARATION_ENTRY)
            let mut bit = 0u8;
            while bit < 4 {
                if (m & (1u8 << bit)) == 0 {
                    bit += 1;
                    continue;
                }
                let start = bit;
                let mut count = 0u8;
                while bit < 4 && (m & (1u8 << bit)) != 0 {
                    count += 1;
                    bit += 1;
                }
                entries.push(StreamOutEntry {
                    stream: target_stream,
                    semantic_name: elem.semantic_name.clone(),
                    semantic_index: elem.semantic_index,
                    start_component: start,
                    component_count: count,
                    output_slot: 0,
                    comp_type: elem.comp_type,
                    register: elem.register,
                    byte_offset_in_vertex: byte_offset,
                });
                byte_offset += usize::from(count) * 4;
                total_components += usize::from(count);
            }
        }

        ensure!(
            !entries.is_empty(),
            "{} OSG1 declares 0 streamable output elements on stream {}",
            stage.as_str(),
            target_stream
        );
        ensure!(
            total_components <= D3D12_SO_MAX_COMPONENTS_PER_STREAM,
            "{} SO scalar component count {} exceeds D3D12 limit {}",
            stage.as_str(),
            total_components,
            D3D12_SO_MAX_COMPONENTS_PER_STREAM
        );
        ensure!(
            byte_offset <= D3D12_SO_MAX_STRIDE_BYTES,
            "{} SO vertex stride {} exceeds D3D12 limit {}",
            stage.as_str(),
            byte_offset,
            D3D12_SO_MAX_STRIDE_BYTES
        );

        Ok(Self {
            stage,
            target_stream,
            entries,
            vertex_stride_bytes: byte_offset,
            total_scalar_components: total_components,
        })
    }

    /// Validates that Candidate's Stream-Out contract matches Oracle's exact layout & types.
    pub fn check_compatibility(&self, cand: &Self) -> Vec<String> {
        let mut errs = Vec::new();
        if self.stage != cand.stage {
            errs.push(format!(
                "SO stage mismatch: oracle={} cand={}",
                self.stage.as_str(),
                cand.stage.as_str()
            ));
        }
        if self.target_stream != cand.target_stream {
            errs.push(format!(
                "SO target_stream mismatch: oracle={} cand={}",
                self.target_stream, cand.target_stream
            ));
        }
        if self.vertex_stride_bytes != cand.vertex_stride_bytes {
            errs.push(format!(
                "SO vertex_stride mismatch: oracle={}B cand={}B",
                self.vertex_stride_bytes, cand.vertex_stride_bytes
            ));
        }
        if self.entries.len() != cand.entries.len() {
            errs.push(format!(
                "SO declaration entry count mismatch: oracle={} cand={}",
                self.entries.len(),
                cand.entries.len()
            ));
        }
        for (i, (oe, ce)) in self.entries.iter().zip(cand.entries.iter()).enumerate() {
            if !oe.semantic_name.eq_ignore_ascii_case(&ce.semantic_name)
                || oe.semantic_index != ce.semantic_index
                || oe.start_component != ce.start_component
                || oe.component_count != ce.component_count
                || oe.comp_type != ce.comp_type
                || oe.register != ce.register
            {
                errs.push(format!(
                    "SO entry[{}] mismatch: oracle={}{}[reg={} start={} cnt={} type={}] != cand={}{}[reg={} start={} cnt={} type={}]",
                    i,
                    oe.semantic_name,
                    oe.semantic_index,
                    oe.register,
                    oe.start_component,
                    oe.component_count,
                    oe.comp_type,
                    ce.semantic_name,
                    ce.semantic_index,
                    ce.register,
                    ce.start_component,
                    ce.component_count,
                    ce.comp_type
                ));
            }
        }
        errs
    }

    pub fn to_layout_json(&self) -> String {
        let rows: Vec<String> = self
            .entries
            .iter()
            .map(|e| {
                format!(
                    "{{\"semantic\":\"{}\",\"index\":{},\"reg\":{},\"start\":{},\"count\":{},\"comp_type\":{},\"byte_off\":{}}}",
                    json_escape(&e.semantic_name),
                    e.semantic_index,
                    e.register,
                    e.start_component,
                    e.component_count,
                    e.comp_type,
                    e.byte_offset_in_vertex
                )
            })
            .collect();
        format!(
            "{{\"stage\":\"{}\",\"stream\":{},\"stride\":{},\"entries\":[{}]}}",
            self.stage.as_str(),
            self.target_stream,
            self.vertex_stride_bytes,
            rows.join(",")
        )
    }
}

/// Packs `(filled_size_bytes, vertex_payload)` into the canonical `SO_OUTPUT_KEY` wire blob.
pub fn pack_stream_out_readback(filled_size_bytes: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&filled_size_bytes.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Structured evaluation report for Stream-Out vertex buffer comparison.
#[derive(Debug, Clone)]
pub struct StreamOutEvalResult {
    pub stage: String,
    pub passed: bool,
    pub missing_input: bool,
    pub reason_code: String,
    pub fail_reasons: Vec<String>,
    pub vertex_stride_bytes: usize,
    pub oracle_filled_bytes: u64,
    pub cand_filled_bytes: u64,
    pub vertices_compared: usize,
    pub float_components_compared: usize,
    pub int_components_compared: usize,
    pub nan_inf_count: usize,
    pub preexisting_nan_inf_count: usize,
    pub int_bit_mismatches: usize,
    pub mae: f64,
    pub signed_me: f64,
    pub max_abs_err: f64,
    pub max_rel_err_gt1: f64,
    pub untouched_tail_mismatches: usize,
    pub top_diffs: Vec<DiffSample>,
}

impl StreamOutEvalResult {
    pub fn to_eval_report(&self) -> EvalReport {
        EvalReport {
            domain: format!(
                "StreamOut(stage={},stride={}B,verts={},filled={}/{})",
                self.stage,
                self.vertex_stride_bytes,
                self.vertices_compared,
                self.oracle_filled_bytes,
                self.cand_filled_bytes
            ),
            passed: self.passed,
            fail_reasons: self.fail_reasons.clone(),
            total_elements: self.vertices_compared,
            total_channels: self.float_components_compared + self.int_components_compared,
            nan_inf_count: self.nan_inf_count,
            preexisting_nan_inf_count: self.preexisting_nan_inf_count,
            dark_black_dots: 0,
            mae: self.mae,
            signed_me: self.signed_me,
            max_abs_err: self.max_abs_err,
            max_rel_err_gt1: self.max_rel_err_gt1,
            dark_smape_p999: 0.0,
            dark_smape_max: 0.0,
            ulp_p999: 0,
            ulp_max: 0,
            ulp_zero_pct: if self.passed { 100.0 } else { 0.0 },
            ulp_gt1_pct: 0.0,
            mean_ulp_signed: 0.0,
            psnr_db: if self.passed { 999.0 } else { 0.0 },
            ev4_psnr_db: 999.0,
            ev6_psnr_db: 999.0,
            ev4_max_de: 0.0,
            ev6_max_de: 0.0,
            bit_mismatches: self.int_bit_mismatches + self.untouched_tail_mismatches,
            top_diffs: self.top_diffs.clone(),
        }
    }

    pub fn to_json(&self) -> String {
        let mut js = String::new();
        let _ = writeln!(&mut js, "{{");
        let _ = writeln!(&mut js, "  \"stage\": \"{}\",", json_escape(&self.stage));
        let _ = writeln!(
            &mut js,
            "  \"status\": \"{}\",",
            if self.missing_input {
                "MISSING_INPUT"
            } else if self.passed {
                "PASS"
            } else {
                "FAIL"
            }
        );
        let _ = writeln!(&mut js, "  \"overall_pass\": {},", self.passed);
        let _ = writeln!(&mut js, "  \"reason_code\": \"{}\",", json_escape(&self.reason_code));
        let _ = writeln!(&mut js, "  \"vertex_stride_bytes\": {},", self.vertex_stride_bytes);
        let _ = writeln!(&mut js, "  \"oracle_filled_bytes\": {},", self.oracle_filled_bytes);
        let _ = writeln!(&mut js, "  \"cand_filled_bytes\": {},", self.cand_filled_bytes);
        let _ = writeln!(&mut js, "  \"vertices_compared\": {},", self.vertices_compared);
        let _ = writeln!(&mut js, "  \"int_bit_mismatches\": {},", self.int_bit_mismatches);
        let _ = writeln!(&mut js, "  \"nan_inf_count\": {},", self.nan_inf_count);
        let _ = writeln!(&mut js, "  \"mae\": {:.6e},", self.mae);
        let _ = writeln!(&mut js, "  \"max_abs_err\": {:.6e},", self.max_abs_err);
        let _ = writeln!(&mut js, "  \"max_rel_err_gt1\": {:.6e},", self.max_rel_err_gt1);
        let _ = writeln!(&mut js, "  \"untouched_tail_mismatches\": {},", self.untouched_tail_mismatches);
        let reasons: Vec<String> = self
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", json_escape(r)))
            .collect();
        let _ = writeln!(&mut js, "  \"fail_reasons\": [{}]", reasons.join(", "));
        let _ = writeln!(&mut js, "}}");
        js
    }
}

/// Evaluates Oracle vs Candidate Stream-Out readbacks (`[8B filled_size_u64 || raw_vb_bytes]`)
/// against a shared `StreamOutContract` using strict §7.4 float gates (`comp_type == 3`) and
/// strict bit-exact integer checks (`comp_type == 1 | 2`).
pub fn evaluate_stream_out_readback(
    contract: &StreamOutContract,
    oracle_blob: &[u8],
    cand_blob: &[u8],
    require_non_empty: bool,
    check_untouched_tail: bool,
) -> Result<StreamOutEvalResult> {
    let mut res = StreamOutEvalResult {
        stage: contract.stage.as_str().to_string(),
        passed: false,
        missing_input: false,
        reason_code: "ok".to_string(),
        fail_reasons: Vec::new(),
        vertex_stride_bytes: contract.vertex_stride_bytes,
        oracle_filled_bytes: 0,
        cand_filled_bytes: 0,
        vertices_compared: 0,
        float_components_compared: 0,
        int_components_compared: 0,
        nan_inf_count: 0,
        preexisting_nan_inf_count: 0,
        int_bit_mismatches: 0,
        mae: 0.0,
        signed_me: 0.0,
        max_abs_err: 0.0,
        max_rel_err_gt1: 0.0,
        untouched_tail_mismatches: 0,
        top_diffs: Vec::new(),
    };

    if oracle_blob.len() < 8 || cand_blob.len() < 8 {
        res.missing_input = true;
        res.reason_code = "truncated_so_readback".to_string();
        res.fail_reasons.push(format!(
            "SO readback blob too short (<8B filled-size header): ora={} cand={}",
            oracle_blob.len(),
            cand_blob.len()
        ));
        return Ok(res);
    }

    let ora_filled = u64::from_le_bytes(oracle_blob[0..8].try_into().unwrap());
    let cand_filled = u64::from_le_bytes(cand_blob[0..8].try_into().unwrap());
    let ora_payload = &oracle_blob[8..];
    let cand_payload = &cand_blob[8..];
    res.oracle_filled_bytes = ora_filled;
    res.cand_filled_bytes = cand_filled;

    if ora_filled != cand_filled {
        res.reason_code = "so_filled_size_mismatch".to_string();
        res.fail_reasons.push(format!(
            "SO BufferFilledSize mismatch: oracle={}B cand={}B (stride={}B)",
            ora_filled, cand_filled, contract.vertex_stride_bytes
        ));
    }
    if (ora_filled as usize) > ora_payload.len() || (cand_filled as usize) > cand_payload.len() {
        res.reason_code = "so_buffer_overflow_or_truncated".to_string();
        res.fail_reasons.push(format!(
            "SO BufferFilledSize exceeds readback buffer: ora={}/{}B cand={}/{}B",
            ora_filled,
            ora_payload.len(),
            cand_filled,
            cand_payload.len()
        ));
        return Ok(res);
    }
    let stride = contract.vertex_stride_bytes;
    if (ora_filled as usize) % stride != 0 || (cand_filled as usize) % stride != 0 {
        res.reason_code = "so_stride_alignment_error".to_string();
        res.fail_reasons.push(format!(
            "SO BufferFilledSize not a multiple of vertex stride {}B: ora={}B cand={}B",
            stride, ora_filled, cand_filled
        ));
        return Ok(res);
    }
    if require_non_empty && ora_filled == 0 && cand_filled == 0 {
        res.reason_code = "so_zero_vertices_emitted".to_string();
        res.fail_reasons
            .push("SO emitted 0 vertices (refusing vacuous PASS on empty draw)".to_string());
        return Ok(res);
    }

    let common_bytes = (ora_filled.min(cand_filled) as usize).min(ora_payload.len()).min(cand_payload.len());
    let num_verts = common_bytes / stride;
    res.vertices_compared = num_verts;

    let mut sum_abs = 0.0f64;
    let mut sum_signed = 0.0f64;
    let mut max_abs = 0.0f64;
    let mut max_abs_le1 = 0.0f64;
    let mut max_rel_gt1 = 0.0f64;
    let mut finite_f = 0usize;

    for v in 0..num_verts {
        let v_off = v * stride;
        for entry in &contract.entries {
            let e_off = v_off + entry.byte_offset_in_vertex;
            for c in 0..usize::from(entry.component_count) {
                let off = e_off + c * 4;
                let ob = &ora_payload[off..off + 4];
                let cb = &cand_payload[off..off + 4];
                if entry.comp_type == 3 {
                    res.float_components_compared += 1;
                    let a = f32::from_le_bytes(ob.try_into().unwrap());
                    let b = f32::from_le_bytes(cb.try_into().unwrap());
                    if !a.is_finite() || !b.is_finite() {
                        if !a.is_finite() && !b.is_finite() && a.to_bits() == b.to_bits() {
                            res.preexisting_nan_inf_count += 1;
                        } else {
                            res.nan_inf_count += 1;
                            if res.top_diffs.len() < 16 {
                                res.top_diffs.push(DiffSample {
                                    x: v as u32,
                                    y: entry.register,
                                    z: (entry.start_component + c as u8) as u32,
                                    score: 1e9,
                                    detail: format!(
                                        "v={} {}{}.c{} non-finite ora={:?} cand={:?}",
                                        v,
                                        entry.semantic_name,
                                        entry.semantic_index,
                                        entry.start_component + c as u8,
                                        a,
                                        b
                                    ),
                                });
                            }
                        }
                        continue;
                    }
                    finite_f += 1;
                    let diff = (b as f64) - (a as f64);
                    let ad = diff.abs();
                    sum_abs += ad;
                    sum_signed += diff;
                    if ad > max_abs {
                        max_abs = ad;
                    }
                    let mag = a.abs().max(b.abs()) as f64;
                    if mag > 1.0 {
                        let rel = ad / mag;
                        if rel > max_rel_gt1 {
                            max_rel_gt1 = rel;
                        }
                    } else if ad > max_abs_le1 {
                        max_abs_le1 = ad;
                    }
                    if ad >= 1e-4 && res.top_diffs.len() < 16 {
                        res.top_diffs.push(DiffSample {
                            x: v as u32,
                            y: entry.register,
                            z: (entry.start_component + c as u8) as u32,
                            score: ad,
                            detail: format!(
                                "v={} {}{}.c{} ora={:.6} cand={:.6} err={:.3e}",
                                v,
                                entry.semantic_name,
                                entry.semantic_index,
                                entry.start_component + c as u8,
                                a,
                                b,
                                ad
                            ),
                        });
                    }
                } else {
                    res.int_components_compared += 1;
                    if ob != cb {
                        res.int_bit_mismatches += 1;
                        if res.top_diffs.len() < 16 {
                            let ov = u32::from_le_bytes(ob.try_into().unwrap());
                            let cv = u32::from_le_bytes(cb.try_into().unwrap());
                            res.top_diffs.push(DiffSample {
                                x: v as u32,
                                y: entry.register,
                                z: (entry.start_component + c as u8) as u32,
                                score: 100.0,
                                detail: format!(
                                    "v={} {}{}.c{} int ora=0x{:08X} cand=0x{:08X}",
                                    v,
                                    entry.semantic_name,
                                    entry.semantic_index,
                                    entry.start_component + c as u8,
                                    ov,
                                    cv
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    if finite_f > 0 {
        res.mae = sum_abs / (finite_f as f64);
        res.signed_me = sum_signed / (finite_f as f64);
        res.max_abs_err = max_abs;
        res.max_rel_err_gt1 = max_rel_gt1;
    }

    // Strict §7.4 float + integer gates
    if res.nan_inf_count > 0 {
        res.fail_reasons
            .push(format!("SO nan_inf_count={} (must be 0)", res.nan_inf_count));
    }
    if res.int_bit_mismatches > 0 {
        res.fail_reasons.push(format!(
            "SO integer_bit_mismatches={} (must be 0)",
            res.int_bit_mismatches
        ));
    }
    if finite_f > 0 {
        if res.mae >= 1e-4 {
            res.fail_reasons.push(format!("SO R32F MAE={:.3e} >= 1e-4", res.mae));
        }
        if max_abs_le1 >= 1e-3 || max_rel_gt1 >= 1e-3 {
            res.fail_reasons.push(format!(
                "SO R32F max_abs_le1={max_abs_le1:.3e} / max_rel_gt1={max_rel_gt1:.3e} >= 1e-3"
            ));
        }
        if res.signed_me.abs() >= 1e-5 {
            res.fail_reasons
                .push(format!("SO R32F |ME|={:.3e} >= 1e-5", res.signed_me.abs()));
        }
    }

    if check_untouched_tail && ora_filled == cand_filled && ora_payload.len() == cand_payload.len() {
        let start = ora_filled as usize;
        for i in start..ora_payload.len() {
            if ora_payload[i] != cand_payload[i] {
                res.untouched_tail_mismatches += 1;
                if res.top_diffs.len() < 16 {
                    res.top_diffs.push(DiffSample {
                        x: i as u32,
                        y: 0,
                        z: 0,
                        score: 1.0,
                        detail: format!(
                            "SO untouched tail byte {} ora=0x{:02X} cand=0x{:02X}",
                            i, ora_payload[i], cand_payload[i]
                        ),
                    });
                }
            }
        }
        if res.untouched_tail_mismatches > 0 {
            res.fail_reasons.push(format!(
                "SO untouched_tail_mismatches={} (must be 0)",
                res.untouched_tail_mismatches
            ));
        }
    }

    res.passed = res.fail_reasons.is_empty();
    if !res.passed && res.reason_code == "ok" {
        res.reason_code = if res.nan_inf_count > 0 {
            "so_nan_inf"
        } else if res.int_bit_mismatches > 0 {
            "so_integer_mismatch"
        } else if res.untouched_tail_mismatches > 0 {
            "so_untouched_tail_mismatch"
        } else {
            "so_attribute_mismatch"
        }
        .to_string();
    }
    Ok(res)
}

/// Standalone pure-CPU Stream-Out fixture verifier (`--verify-stream-out <manifest.txt>`).
///
/// Manifest format (`G6STREAMOUT1`):
/// ```text
/// # G6STREAMOUT1
/// oracle_dxil=gs_ora.dxil
/// candidate_dxil=gs_cand.dxil
/// stream=0
/// require_non_empty=1
/// check_tail=1
/// oracle_so_bin=so_ora.bin
/// candidate_so_bin=so_cand.bin
/// ```
pub fn run_standalone_stream_out_manifest(manifest_path: &Path) -> Result<StreamOutEvalResult> {
    let mk_miss = |rc: &str, det: String| StreamOutEvalResult {
        stage: "VS/GS".to_string(),
        passed: false,
        missing_input: true,
        reason_code: rc.to_string(),
        fail_reasons: vec![det],
        vertex_stride_bytes: 0,
        oracle_filled_bytes: 0,
        cand_filled_bytes: 0,
        vertices_compared: 0,
        float_components_compared: 0,
        int_components_compared: 0,
        nan_inf_count: 0,
        preexisting_nan_inf_count: 0,
        int_bit_mismatches: 0,
        mae: 0.0,
        signed_me: 0.0,
        max_abs_err: 0.0,
        max_rel_err_gt1: 0.0,
        untouched_tail_mismatches: 0,
        top_diffs: Vec::new(),
    };
    if !manifest_path.is_file() {
        return Ok(mk_miss(
            "missing_manifest",
            format!("Stream-Out manifest missing: {}", manifest_path.display()),
        ));
    }
    let base = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let resolve = |raw: &str| -> PathBuf {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute() { p } else { base.join(p) }
    };
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading Stream-Out manifest {}", manifest_path.display()))?;

    let mut ora_dxil_p: Option<PathBuf> = None;
    let mut cand_dxil_p: Option<PathBuf> = None;
    let mut stream = 0u32;
    let mut require_non_empty = true;
    let mut check_tail = true;
    let mut ora_so_p: Option<PathBuf> = None;
    let mut cand_so_p: Option<PathBuf> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let val = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "oracle_dxil" => ora_dxil_p = Some(resolve(val)),
            "candidate_dxil" => cand_dxil_p = Some(resolve(val)),
            "stream" => stream = val.parse()?,
            "require_non_empty" => {
                require_non_empty = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
            }
            "check_tail" => {
                check_tail = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
            }
            "oracle_so_bin" => ora_so_p = Some(resolve(val)),
            "candidate_so_bin" => cand_so_p = Some(resolve(val)),
            _ => {}
        }
    }

    let (Some(odp), Some(cdp)) = (ora_dxil_p, cand_dxil_p) else {
        return Ok(mk_miss(
            "missing_shader_dxil",
            "Stream-Out manifest requires oracle_dxil and candidate_dxil".to_string(),
        ));
    };
    if !odp.is_file() || !cdp.is_file() {
        return Ok(mk_miss(
            "missing_shader_dxil",
            format!("DXIL missing: ora={} cand={}", odp.display(), cdp.display()),
        ));
    }
    let ora_info = inspect_dxbc_static(&std::fs::read(&odp)?)?;
    let cand_info = inspect_dxbc_static(&std::fs::read(&cdp)?)?;
    let ora_contract = StreamOutContract::from_osg1(ora_info.stage, &ora_info.osg1, stream)?;
    let cand_contract = StreamOutContract::from_osg1(cand_info.stage, &cand_info.osg1, stream)?;
    let compat_errs = ora_contract.check_compatibility(&cand_contract);
    if !compat_errs.is_empty() {
        return Ok(StreamOutEvalResult {
            stage: ora_info.stage.as_str().to_string(),
            passed: false,
            missing_input: false,
            reason_code: "so_osg1_contract_mismatch".to_string(),
            fail_reasons: compat_errs,
            vertex_stride_bytes: ora_contract.vertex_stride_bytes,
            oracle_filled_bytes: 0,
            cand_filled_bytes: 0,
            vertices_compared: 0,
            float_components_compared: 0,
            int_components_compared: 0,
            nan_inf_count: 0,
            preexisting_nan_inf_count: 0,
            int_bit_mismatches: 0,
            mae: 0.0,
            signed_me: 0.0,
            max_abs_err: 0.0,
            max_rel_err_gt1: 0.0,
            untouched_tail_mismatches: 0,
            top_diffs: Vec::new(),
        });
    }
    let (Some(osp), Some(csp)) = (ora_so_p, cand_so_p) else {
        return Ok(mk_miss(
            "missing_so_readback_bin",
            "Stream-Out manifest requires oracle_so_bin and candidate_so_bin".to_string(),
        ));
    };
    if !osp.is_file() || !csp.is_file() {
        return Ok(mk_miss(
            "missing_so_readback_bin",
            format!("SO readback bin missing: ora={} cand={}", osp.display(), csp.display()),
        ));
    }
    let ora_so = std::fs::read(&osp)?;
    let cand_so = std::fs::read(&csp)?;
    evaluate_stream_out_readback(&ora_contract, &ora_so, &cand_so, require_non_empty, check_tail)
}
