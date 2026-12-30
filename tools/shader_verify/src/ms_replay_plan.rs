//! Clean-room offline Mesh Shader + Pixel Shader (`MS + PS`, no-AS) replay input boundary
//! parser, dispatch/resource range validator, deterministic D3D12 PSO-stream & command-list
//! plan constructor, and strict failure classifier.
//!
//! Honest format & execution boundary (verified read-only against `runtime/native/src/cmdlist.rs:3511`
//! and `diag_shader_capture.rs`):
//! - Production `diag_shader_capture` currently gates `before_gfx_draw` on `if mesh == 0`, so NO
//!   production `G6CAP1` `DispatchMesh` capture exists yet.
//! - This module intentionally does NOT fabricate a production runtime capture schema. Instead,
//!   it validates a reusable offline input boundary (`G6MSPLAN1`, reusing existing `G6CAP1`
//!   primitive line formats for `root_words`, `root_srv_bin`, `slot`, `sampler`, `viewport`,
//!   `rtv`, `dsv`) against real `G6DX v2` `MS + PS` pairs (targeting Track 04's high-heat no-AS
//!   vegetation pair `fea815e9d5c0` / `f3736f057033` + `09c00fcc9019` `GBuffer 3RTV`).
//! - Even when all offline input parsing, contract/linkage validation, resource range checks,
//!   and D3D12 command plan construction succeed, real `DispatchMesh` has NOT been executed:
//!   status is strictly `UNSUPPORTED_STAGE` (`ms_dispatch_mesh_unexecuted`, `overall_pass = false`,
//!   exit code `3`), NEVER `PASS`.

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::batch::json_escape;
use crate::pool0_input::{VIEW_HEAP_LIMIT, validate_captured_slot_integrity};
use crate::preflight::{
    DxilStage, check_ms_contract_vs_oracle, check_ms_to_ps_linkage, inspect_dxbc_static,
};
use crate::snapshot::{
    CaptureSnapshot, CapturedDsv, CapturedRootSrv, CapturedRtv, CapturedSampler, CapturedSlot,
    LoadedG6dxShader, load_shader_from_g6dx,
};

/// D3D12 `DispatchMesh` hardware limit per dimension and total threadgroup product.
pub const D3D12_DISPATCH_MESH_MAX_GROUPS: u32 = 65_535;
/// Shader-visible sampler heap size in Route A (`SAMPLER_HEAP_TOTAL` in `replay.rs`).
pub const SAMPLER_HEAP_LIMIT: u32 = 2048;

/// Parsed reusable offline `MS + PS` replay input boundary (`G6MSPLAN1`).
#[derive(Debug, Clone)]
pub struct MsReplayInputBoundary {
    pub plan_name: String,
    pub oracle_pak: Option<PathBuf>,
    pub src_pak: Option<PathBuf>,
    pub ms_key: Option<String>,
    pub ps_key: Option<String>,
    pub oracle_ms_dxil: Option<PathBuf>,
    pub candidate_ms_dxil: Option<PathBuf>,
    pub ps_dxil: Option<PathBuf>,
    pub dispatch_mesh: [u32; 3],
    pub root_words: [u32; 36],
    pub root_srvs: Vec<CapturedRootSrv>,
    pub slots: Vec<CapturedSlot>,
    pub samplers: Vec<CapturedSampler>,
    pub viewport: [f32; 6],
    pub has_viewport: bool,
    pub rtvs: Vec<CapturedRtv>,
    pub dsv: Option<CapturedDsv>,
    /// Required `(table_word_idx 0..4, relative_slot)` bindings verified against `root_words[w] >> 5`.
    pub require_table_slots: Vec<(usize, u32)>,
    /// Required sampler heap slots (e.g. `[64]` for vegetation MS).
    pub require_sampler_slots: Vec<u32>,
    /// If true and `t3` is bound, verify `root_words[31]` (`ud[31]` byte bias) lies inside `t3` buffer.
    pub check_t3_ud31_bias: bool,
}

/// Deterministic offline D3D12 Root Signature plan for a no-AS `MS + PS` pipeline.
#[derive(Debug, Clone)]
pub struct MsRootSignaturePlan {
    pub root_constants_b0_dwords: u32,
    pub root_srvs_space1: Vec<u8>,
    pub ms_static_sampler_count: usize,
    pub ps_static_sampler_count: usize,
    pub flags: Vec<&'static str>,
    pub allow_ia: bool,
}

/// Deterministic offline D3D12 `D3D12_PIPELINE_STATE_STREAM_DESC` subobject plan.
#[derive(Debug, Clone)]
pub struct MsPsoStreamPlan {
    pub subobjects: Vec<&'static str>,
    pub has_as: bool,
    pub has_ia: bool,
    pub ms_bytecode_bytes: usize,
    pub ps_bytecode_bytes: usize,
    pub rtv_formats: Vec<u32>,
    pub dsv_format: u32,
}

/// Complete offline validation + D3D12 command construction result for `--plan-ms-replay`.
#[derive(Debug, Clone)]
pub struct MsReplayPlanResult {
    pub plan_name: String,
    pub ms_key: String,
    pub ps_key: String,
    /// Strictly `"FAIL"` | `"MISSING_INPUT"` | `"UNSUPPORTED_STAGE"` (NEVER `"PASS"` without real GPU/WARP execution!).
    pub status: &'static str,
    pub overall_pass: bool,
    pub dispatch_mesh_executed: bool,
    pub command_plan_ready: bool,
    pub capture_format_status: &'static str,
    pub reason_code: String,
    pub fail_reasons: Vec<String>,
    pub dispatch_mesh: [u32; 3],
    pub total_threadgroups: u64,
    pub ms_max_verts: u16,
    pub ms_max_prims: u16,
    pub ms_num_threads: [u32; 3],
    pub ms_payload_bytes: u32,
    pub ms_uses_wave_ops: bool,
    pub ms_osg1_tightly_packed: bool,
    pub ps_rtv_count: usize,
    pub root_sig_plan: Option<MsRootSignaturePlan>,
    pub pso_stream_plan: Option<MsPsoStreamPlan>,
    pub command_steps: Vec<String>,
}

impl MsReplayPlanResult {
    pub fn exit_code(&self) -> i32 {
        match self.status {
            "FAIL" => 1,
            "MISSING_INPUT" => 2,
            _ => 3, // UNSUPPORTED_STAGE (honest unexecuted boundary)
        }
    }

    pub fn to_json(&self) -> Result<String> {
        let mut js = String::new();
        writeln!(&mut js, "{{")?;
        writeln!(&mut js, "  \"plan_name\": \"{}\",", json_escape(&self.plan_name))?;
        writeln!(&mut js, "  \"ms_key\": \"{}\",", json_escape(&self.ms_key))?;
        writeln!(&mut js, "  \"ps_key\": \"{}\",", json_escape(&self.ps_key))?;
        writeln!(&mut js, "  \"status\": \"{}\",", self.status)?;
        writeln!(&mut js, "  \"overall_pass\": {},", self.overall_pass)?;
        writeln!(
            &mut js,
            "  \"dispatch_mesh_executed\": {},",
            self.dispatch_mesh_executed
        )?;
        writeln!(&mut js, "  \"command_plan_ready\": {},", self.command_plan_ready)?;
        writeln!(
            &mut js,
            "  \"capture_format_status\": \"{}\",",
            json_escape(self.capture_format_status)
        )?;
        writeln!(&mut js, "  \"reason_code\": \"{}\",", json_escape(&self.reason_code))?;
        writeln!(
            &mut js,
            "  \"dispatch_mesh\": [{}, {}, {}],",
            self.dispatch_mesh[0], self.dispatch_mesh[1], self.dispatch_mesh[2]
        )?;
        writeln!(&mut js, "  \"total_threadgroups\": {},", self.total_threadgroups)?;
        writeln!(
            &mut js,
            "  \"ms_contract\": {{\"payload_bytes\": {}, \"max_verts\": {}, \"max_prims\": {}, \"num_threads\": [{}, {}, {}], \"uses_wave_ops\": {}, \"osg1_tightly_packed\": {}, \"ps_rtv_count\": {}}},",
            self.ms_payload_bytes,
            self.ms_max_verts,
            self.ms_max_prims,
            self.ms_num_threads[0],
            self.ms_num_threads[1],
            self.ms_num_threads[2],
            self.ms_uses_wave_ops,
            self.ms_osg1_tightly_packed,
            self.ps_rtv_count
        )?;
        if let Some(ref rs) = self.root_sig_plan {
            let srvs: Vec<String> = rs.root_srvs_space1.iter().map(|s| s.to_string()).collect();
            let flgs: Vec<String> = rs.flags.iter().map(|f| format!("\"{f}\"")).collect();
            writeln!(
                &mut js,
                "  \"root_signature_plan\": {{\"b0_dwords\": {}, \"root_srvs_space1\": [{}], \"ms_static_samplers\": {}, \"ps_static_samplers\": {}, \"allow_ia\": {}, \"flags\": [{}]}},",
                rs.root_constants_b0_dwords,
                srvs.join(", "),
                rs.ms_static_sampler_count,
                rs.ps_static_sampler_count,
                rs.allow_ia,
                flgs.join(", ")
            )?;
        } else {
            writeln!(&mut js, "  \"root_signature_plan\": null,")?;
        }
        if let Some(ref ps) = self.pso_stream_plan {
            let subs: Vec<String> = ps.subobjects.iter().map(|s| format!("\"{s}\"")).collect();
            let fmts: Vec<String> = ps.rtv_formats.iter().map(|f| f.to_string()).collect();
            writeln!(
                &mut js,
                "  \"pso_stream_plan\": {{\"subobjects\": [{}], \"has_as\": {}, \"has_ia\": {}, \"ms_bytes\": {}, \"ps_bytes\": {}, \"rtv_formats\": [{}], \"dsv_format\": {}}},",
                subs.join(", "),
                ps.has_as,
                ps.has_ia,
                ps.ms_bytecode_bytes,
                ps.ps_bytecode_bytes,
                fmts.join(", "),
                ps.dsv_format
            )?;
        } else {
            writeln!(&mut js, "  \"pso_stream_plan\": null,")?;
        }
        let steps: Vec<String> = self
            .command_steps
            .iter()
            .map(|s| format!("\"{}\"", json_escape(s)))
            .collect();
        writeln!(&mut js, "  \"command_steps\": [{}],", steps.join(", "))?;
        let errs: Vec<String> = self
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", json_escape(r)))
            .collect();
        writeln!(&mut js, "  \"fail_reasons\": [{}]", errs.join(", "))?;
        writeln!(&mut js, "}}")?;
        Ok(js)
    }
}

fn load_standalone_dxil_meta(path: &Path) -> Result<LoadedG6dxShader> {
    let dxil = std::fs::read(path)
        .with_context(|| format!("reading standalone DXIL {}", path.display()))?;
    let info = inspect_dxbc_static(&dxil)?;
    let stage = match info.stage {
        DxilStage::Vertex => 0,
        DxilStage::Pixel => 1,
        DxilStage::Compute => 2,
        DxilStage::Mesh => 3,
        DxilStage::Geometry => 4,
        _ => 255,
    };
    Ok(LoadedG6dxShader {
        wave: if info.required_wave_size() > 0 {
            info.required_wave_size()
        } else {
            64
        },
        stage,
        flags: 0,
        user_data_dwords: 36,
        static_samplers: Vec::new(),
        root_srvs: Vec::new(),
        dxil,
    })
}

impl MsReplayInputBoundary {
    pub fn load(manifest_path: &Path) -> Result<Self> {
        let base = manifest_path.parent().unwrap_or_else(|| Path::new("."));
        let resolve = |raw: &str| -> Option<PathBuf> {
            let s = raw.trim();
            if s.is_empty() || s == "-" {
                None
            } else {
                let p = PathBuf::from(s);
                Some(if p.is_absolute() { p } else { base.join(p) })
            }
        };
        let text = std::fs::read_to_string(manifest_path)
            .with_context(|| format!("reading MS replay plan manifest {}", manifest_path.display()))?;

        let mut plan_name = manifest_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("ms_replay_plan")
            .to_string();
        let mut oracle_pak = None;
        let mut src_pak = None;
        let mut ms_key = None;
        let mut ps_key = None;
        let mut oracle_ms_dxil = None;
        let mut candidate_ms_dxil = None;
        let mut ps_dxil = None;
        let mut dispatch_mesh = [0u32; 3];
        let mut root_words = [0u32; 36];
        let mut root_srvs = Vec::new();
        let mut slots = Vec::new();
        let mut samplers = Vec::new();
        let mut viewport = [0.0f32; 6];
        let mut has_viewport = false;
        let mut rtvs = Vec::new();
        let mut dsv = None;
        let mut require_table_slots = Vec::new();
        let mut require_sampler_slots = Vec::new();
        let mut check_t3_ud31_bias = false;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let val = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "name" => plan_name = val.to_string(),
                "oracle_pak" => oracle_pak = resolve(val),
                "src_pak" => src_pak = resolve(val),
                "ms_key" => {
                    if !val.is_empty() && val != "-" {
                        ms_key = Some(val.to_ascii_lowercase());
                    }
                }
                "ps_key" => {
                    if !val.is_empty() && val != "-" {
                        ps_key = Some(val.to_ascii_lowercase());
                    }
                }
                "oracle_ms_dxil" => oracle_ms_dxil = resolve(val),
                "candidate_ms_dxil" => candidate_ms_dxil = resolve(val),
                "ps_dxil" => ps_dxil = resolve(val),
                "dispatch_mesh" => {
                    let p: Vec<u32> = val
                        .split(',')
                        .map(|x| x.trim().parse::<u32>())
                        .collect::<std::result::Result<_, _>>()
                        .with_context(|| format!("invalid dispatch_mesh {:?}", val))?;
                    ensure!(p.len() == 3, "dispatch_mesh requires gx,gy,gz");
                    dispatch_mesh = [p[0], p[1], p[2]];
                }
                "root_words" => {
                    let p: Vec<u32> = val
                        .split(',')
                        .map(|x| x.trim().parse::<u32>())
                        .collect::<std::result::Result<_, _>>()
                        .with_context(|| format!("invalid root_words {:?}", val))?;
                    ensure!(p.len() == 36, "root_words requires 36 u32 values");
                    root_words.copy_from_slice(&p);
                }
                "root_srv_bin" => {
                    let p: Vec<&str> = val.split(',').map(str::trim).collect();
                    ensure!(p.len() == 3, "root_srv_bin requires slot,file,byte_bias");
                    root_srvs.push(CapturedRootSrv {
                        slot: p[0].parse()?,
                        data_file: resolve(p[1])
                            .ok_or_else(|| anyhow!("root_srv_bin missing file path"))?,
                        byte_bias: p[2].parse()?,
                    });
                }
                "viewport" => {
                    let p: Vec<f32> = val
                        .split(',')
                        .map(|x| x.trim().parse::<f32>())
                        .collect::<std::result::Result<_, _>>()?;
                    ensure!(p.len() == 6, "viewport requires 6 floats");
                    viewport.copy_from_slice(&p);
                    has_viewport = true;
                }
                "rtv" => {
                    let p: Vec<&str> = val.split(',').map(str::trim).collect();
                    ensure!(p.len() == 9, "rtv requires 9 fields (G6CAP1 syntax)");
                    rtvs.push(CapturedRtv {
                        rtv_idx: p[0].parse()?,
                        res_fmt: p[1].parse()?,
                        view_fmt: p[2].parse()?,
                        width: p[3].parse()?,
                        height: p[4].parse()?,
                        mip_slice: p[5].parse()?,
                        row_pitch: p[6].parse()?,
                        pre_file: resolve(p[7]).unwrap_or_else(|| base.join(p[7])),
                        post_file: resolve(p[8]).unwrap_or_else(|| base.join(p[8])),
                    });
                }
                "dsv" => {
                    let p: Vec<&str> = val.split(',').map(str::trim).collect();
                    ensure!(
                        p.len() == 8 || p.len() == 9 || p.len() == 10,
                        "dsv requires 8..=10 fields (G6CAP1 syntax)"
                    );
                    let post_file = if p.len() >= 9 { resolve(p[8]) } else { None };
                    dsv = Some(CapturedDsv {
                        res_fmt: p[0].parse()?,
                        view_fmt: p[1].parse()?,
                        width: p[2].parse()?,
                        height: p[3].parse()?,
                        mip_slice: p[4].parse()?,
                        row_pitch: p[5].parse()?,
                        n_planes: p[6].parse()?,
                        pre_file: resolve(p[7]).unwrap_or_else(|| base.join(p[7])),
                        post_file,
                    });
                }
                "sampler" => {
                    let p: Vec<&str> = val.split(',').map(str::trim).collect();
                    ensure!(p.len() == 14, "sampler requires 14 fields (G6CAP1 syntax)");
                    samplers.push(CapturedSampler {
                        slot: p[0].parse()?,
                        filter: p[1].parse()?,
                        addr_u: p[2].parse()?,
                        addr_v: p[3].parse()?,
                        addr_w: p[4].parse()?,
                        mip_lod_bias: f32::from_bits(p[5].parse()?),
                        max_anisotropy: p[6].parse()?,
                        comparison: p[7].parse()?,
                        border_color: [
                            f32::from_bits(p[8].parse()?),
                            f32::from_bits(p[9].parse()?),
                            f32::from_bits(p[10].parse()?),
                            f32::from_bits(p[11].parse()?),
                        ],
                        min_lod: f32::from_bits(p[12].parse()?),
                        max_lod: f32::from_bits(p[13].parse()?),
                    });
                }
                "slot" => {
                    let p: Vec<&str> = val.split(',').map(str::trim).collect();
                    ensure!(
                        p.len() == 21 || p.len() == 22 || p.len() == 23,
                        "slot requires 21..=23 fields (G6CAP1 syntax)"
                    );
                    let post_file = resolve(p[20]);
                    let srv_swizzle = if p.len() >= 22 && !p[21].is_empty() {
                        p[21].parse()?
                    } else {
                        0x1688u32
                    };
                    let res_id = if p.len() >= 23 && !p[22].is_empty() {
                        p[22].parse()?
                    } else {
                        0u32
                    };
                    slots.push(CapturedSlot {
                        heap_slot: p[0].parse()?,
                        is_uav: p[1] == "1",
                        res_dim: p[2].parse()?,
                        res_fmt: p[3].parse()?,
                        view_dim: p[4].parse()?,
                        view_fmt: p[5].parse()?,
                        width: p[6].parse()?,
                        height: p[7].parse()?,
                        depth_or_array: p[8].parse()?,
                        mip_levels: p[9].parse()?,
                        first_elem: p[10].parse()?,
                        num_elems: p[11].parse()?,
                        stride: p[12].parse()?,
                        raw_flags: p[13].parse()?,
                        mip_slice: p[14].parse()?,
                        first_slice: p[15].parse()?,
                        plane_slice: p[16].parse()?,
                        srv_swizzle,
                        res_id,
                        row_pitch: p[17].parse()?,
                        slice_pitch: p[18].parse()?,
                        pre_file: resolve(p[19]).unwrap_or_else(|| base.join(p[19])),
                        post_file,
                    });
                }
                "require_table_slots" => {
                    // Syntax: 0:28+147,1:5+8,2:0 (table_word_idx:rel1+rel2,...)
                    for grp in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        let Some((w_s, rels_s)) = grp.split_once(':') else {
                            bail!("invalid require_table_slots entry {:?}", grp);
                        };
                        let w: usize = w_s.trim().parse()?;
                        ensure!(w < 4, "table word index {} out of range 0..4", w);
                        for r_s in rels_s.split('+').map(str::trim).filter(|s| !s.is_empty()) {
                            let rel: u32 = r_s.parse()?;
                            require_table_slots.push((w, rel));
                        }
                    }
                }
                "require_sampler_slots" => {
                    for s_s in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        require_sampler_slots.push(s_s.parse()?);
                    }
                }
                "check_t3_ud31_bias" => {
                    check_t3_ud31_bias =
                        matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                }
                _ => {}
            }
        }

        Ok(Self {
            plan_name,
            oracle_pak,
            src_pak,
            ms_key,
            ps_key,
            oracle_ms_dxil,
            candidate_ms_dxil,
            ps_dxil,
            dispatch_mesh,
            root_words,
            root_srvs,
            slots,
            samplers,
            viewport,
            has_viewport,
            rtvs,
            dsv,
            require_table_slots,
            require_sampler_slots,
            check_t3_ud31_bias,
        })
    }
}

/// Validates an offline `MS + PS` replay boundary and constructs the deterministic D3D12
/// `MeshPsoStream` + `DispatchMesh` command plan (pure CPU, zero D3D12 device).
///
/// Guarantees:
/// - Invalid contract / linkage / dispatch / RTV / viewport errors -> `FAIL` (exit 1)
/// - Missing files / root SRV / table slot / sampler / slot range / truncated pre_file -> `MISSING_INPUT` (exit 2)
/// - Valid boundary & command plan -> `UNSUPPORTED_STAGE` (`ms_dispatch_mesh_unexecuted`, `overall_pass=false`, exit 3)
pub fn validate_and_build_ms_replay_plan(input: &MsReplayInputBoundary) -> MsReplayPlanResult {
    let mut res = MsReplayPlanResult {
        plan_name: input.plan_name.clone(),
        ms_key: input.ms_key.clone().unwrap_or_default(),
        ps_key: input.ps_key.clone().unwrap_or_default(),
        status: "UNSUPPORTED_STAGE",
        overall_pass: false,
        dispatch_mesh_executed: false,
        command_plan_ready: false,
        capture_format_status: "reusable_offline_boundary_no_prod_ms_capture",
        reason_code: "ms_dispatch_mesh_unexecuted".to_string(),
        fail_reasons: Vec::new(),
        dispatch_mesh: input.dispatch_mesh,
        total_threadgroups: u64::from(input.dispatch_mesh[0])
            .saturating_mul(u64::from(input.dispatch_mesh[1]))
            .saturating_mul(u64::from(input.dispatch_mesh[2])),
        ms_max_verts: 0,
        ms_max_prims: 0,
        ms_num_threads: [0, 0, 0],
        ms_payload_bytes: 0,
        ms_uses_wave_ops: false,
        ms_osg1_tightly_packed: false,
        ps_rtv_count: 0,
        root_sig_plan: None,
        pso_stream_plan: None,
        command_steps: Vec::new(),
    };

    let fail = |r: &mut MsReplayPlanResult, status: &'static str, rc: &str, msg: String| {
        r.status = status;
        r.reason_code = rc.to_string();
        r.fail_reasons.push(msg);
        r.overall_pass = false;
        r.command_plan_ready = false;
    };

    // 1. Load Oracle MS, Candidate MS, and Paired PS
    let ora_ms = if let Some(ref p) = input.oracle_ms_dxil {
        if !p.is_file() {
            fail(&mut res, "MISSING_INPUT", "missing_oracle_ms_dxil", format!("oracle_ms_dxil not found: {}", p.display()));
            return res;
        }
        match load_standalone_dxil_meta(p) {
            Ok(s) => s,
            Err(e) => {
                fail(&mut res, "FAIL", "invalid_oracle_dxbc", format!("{e:#}"));
                return res;
            }
        }
    } else if let (Some(pak), Some(k)) = (&input.oracle_pak, &input.ms_key) {
        if !pak.is_file() {
            fail(&mut res, "MISSING_INPUT", "missing_oracle_pak", format!("oracle_pak not found: {}", pak.display()));
            return res;
        }
        match load_shader_from_g6dx(pak, k) {
            Ok(s) => s,
            Err(e) => {
                fail(&mut res, "MISSING_INPUT", "key_not_found_in_oracle", format!("{e:#}"));
                return res;
            }
        }
    } else {
        fail(&mut res, "MISSING_INPUT", "missing_oracle_ms_source", "requires oracle_ms_dxil or oracle_pak + ms_key".to_string());
        return res;
    };

    let cand_ms = if let Some(ref p) = input.candidate_ms_dxil {
        if !p.is_file() {
            fail(&mut res, "MISSING_INPUT", "missing_candidate_ms_dxil", format!("candidate_ms_dxil not found: {}", p.display()));
            return res;
        }
        match load_standalone_dxil_meta(p) {
            Ok(mut s) => {
                // Inherit root_srvs & static_samplers from Oracle G6DX metadata when standalone DXIL is used
                if s.root_srvs.is_empty() {
                    s.root_srvs = ora_ms.root_srvs.clone();
                }
                if s.static_samplers.is_empty() {
                    s.static_samplers = ora_ms.static_samplers.clone();
                }
                s
            }
            Err(e) => {
                fail(&mut res, "FAIL", "invalid_candidate_dxbc", format!("{e:#}"));
                return res;
            }
        }
    } else if let (Some(pak), Some(k)) = (&input.src_pak, &input.ms_key) {
        if !pak.is_file() {
            fail(&mut res, "MISSING_INPUT", "missing_src_pak", format!("src_pak not found: {}", pak.display()));
            return res;
        }
        match load_shader_from_g6dx(pak, k) {
            Ok(s) => s,
            Err(e) => {
                fail(&mut res, "MISSING_INPUT", "key_not_found_in_candidate", format!("{e:#}"));
                return res;
            }
        }
    } else {
        ora_ms.clone()
    };

    let paired_ps = if let Some(ref p) = input.ps_dxil {
        if !p.is_file() {
            fail(&mut res, "MISSING_INPUT", "missing_ps_dxil", format!("ps_dxil not found: {}", p.display()));
            return res;
        }
        match load_standalone_dxil_meta(p) {
            Ok(s) => s,
            Err(e) => {
                fail(&mut res, "FAIL", "invalid_ps_dxbc", format!("{e:#}"));
                return res;
            }
        }
    } else if let (Some(pak), Some(k)) = (&input.oracle_pak, &input.ps_key) {
        if !pak.is_file() {
            fail(&mut res, "MISSING_INPUT", "missing_oracle_pak", format!("oracle_pak not found: {}", pak.display()));
            return res;
        }
        match load_shader_from_g6dx(pak, k) {
            Ok(s) => s,
            Err(e) => {
                fail(&mut res, "MISSING_INPUT", "key_not_found_in_oracle", format!("{e:#}"));
                return res;
            }
        }
    } else {
        fail(&mut res, "MISSING_INPUT", "missing_paired_ps_source", "MS + PS replay plan requires ps_dxil or oracle_pak + ps_key".to_string());
        return res;
    };

    // 2. Inspect DXBC statically & enforce MS contract + MS->PS linkage
    let ora_info = match inspect_dxbc_static(&ora_ms.dxil) {
        Ok(i) => i,
        Err(e) => {
            fail(&mut res, "FAIL", "invalid_oracle_dxbc", format!("{e:#}"));
            return res;
        }
    };
    let cand_info = match inspect_dxbc_static(&cand_ms.dxil) {
        Ok(i) => i,
        Err(e) => {
            fail(&mut res, "FAIL", "invalid_candidate_dxbc", format!("{e:#}"));
            return res;
        }
    };
    let ps_info = match inspect_dxbc_static(&paired_ps.dxil) {
        Ok(i) => i,
        Err(e) => {
            fail(&mut res, "FAIL", "invalid_ps_dxbc", format!("{e:#}"));
            return res;
        }
    };

    if ora_info.stage != DxilStage::Mesh || cand_info.stage != DxilStage::Mesh {
        fail(
            &mut res,
            "FAIL",
            "ms_stage_invalid",
            format!(
                "expected MS stage for oracle/candidate, got oracle={} cand={}",
                ora_info.stage.as_str(),
                cand_info.stage.as_str()
            ),
        );
        return res;
    }
    if ps_info.stage != DxilStage::Pixel {
        fail(
            &mut res,
            "FAIL",
            "ps_stage_invalid",
            format!("expected PS stage for paired downstream shader, got {}", ps_info.stage.as_str()),
        );
        return res;
    }

    res.ms_uses_wave_ops = ora_info.uses_wave_ops() || cand_info.uses_wave_ops();
    res.ms_osg1_tightly_packed = ora_info.osg1_tightly_packed;
    res.ps_rtv_count = ps_info.rtv_output_count;
    if let Some(m) = ora_info.ms_info {
        res.ms_payload_bytes = m.payload_size_bytes;
        res.ms_max_verts = m.max_output_vertices;
        res.ms_max_prims = m.max_output_primitives;
        res.ms_num_threads = m.num_threads;
    }

    let c_errs = check_ms_contract_vs_oracle(&ora_info, &cand_info);
    if !c_errs.is_empty() {
        fail(&mut res, "FAIL", "ms_contract_mismatch", c_errs.join("; "));
        return res;
    }
    let payload_bytes = res.ms_payload_bytes;
    if payload_bytes > 0 {
        fail(
            &mut res,
            "UNSUPPORTED_STAGE",
            "ms_as_payload_replay_unsupported",
            format!("MS requires AS payload_size_bytes={payload_bytes} > 0 (no-AS replay boundary only)"),
        );
        return res;
    }
    let Some(ms_meta) = ora_info.ms_info else {
        fail(&mut res, "FAIL", "ms_psv0_hw_limit_violation", "MS DXBC missing PSV0 MeshStaticInfo".to_string());
        return res;
    };
    let tg_threads = u64::from(ms_meta.num_threads[0])
        .saturating_mul(u64::from(ms_meta.num_threads[1]))
        .saturating_mul(u64::from(ms_meta.num_threads[2]));
    if ms_meta.max_output_vertices == 0
        || ms_meta.max_output_vertices > 256
        || ms_meta.max_output_primitives == 0
        || ms_meta.max_output_primitives > 256
        || tg_threads == 0
        || tg_threads > 128
        || !matches!(ms_meta.output_topology, 1 | 2)
    {
        fail(
            &mut res,
            "FAIL",
            "ms_psv0_hw_limit_violation",
            format!(
                "MS PSV0 exceeds D3D12 limits: max_v={} max_p={} threads={:?} (prod={}) topo={}",
                ms_meta.max_output_vertices,
                ms_meta.max_output_primitives,
                ms_meta.num_threads,
                tg_threads,
                ms_meta.output_topology
            ),
        );
        return res;
    }

    let link_errs = check_ms_to_ps_linkage(&cand_info, &ps_info);
    if !link_errs.is_empty() {
        fail(&mut res, "FAIL", "ms_ps_linkage_mismatch", link_errs.join("; "));
        return res;
    }

    // 3. DispatchMesh threadgroup parameter bounds (D3D12 spec: each dim in 1..=65535 & X*Y*Z <= 65535)
    let [gx, gy, gz] = input.dispatch_mesh;
    if gx == 0 || gy == 0 || gz == 0 {
        fail(
            &mut res,
            "FAIL",
            "ms_invalid_dispatch_dims",
            format!("DispatchMesh threadgroup dimensions contain 0: {:?}", input.dispatch_mesh),
        );
        return res;
    }
    let total_tg = res.total_threadgroups;
    if gx > D3D12_DISPATCH_MESH_MAX_GROUPS
        || gy > D3D12_DISPATCH_MESH_MAX_GROUPS
        || gz > D3D12_DISPATCH_MESH_MAX_GROUPS
        || total_tg > u64::from(D3D12_DISPATCH_MESH_MAX_GROUPS)
    {
        fail(
            &mut res,
            "FAIL",
            "ms_dispatch_limit_exceeded",
            format!(
                "DispatchMesh({gx},{gy},{gz}) total={total_tg} exceeds D3D12 limit {}",
                D3D12_DISPATCH_MESH_MAX_GROUPS
            ),
        );
        return res;
    }

    // 4. Render targets (e.g., 3-RTV GBuffer + DSV) & viewport range checks
    if input.rtvs.len() != ps_info.rtv_output_count {
        fail(
            &mut res,
            "FAIL",
            "ms_rtv_count_mismatch",
            format!(
                "paired PS declares {} SV_Target output(s) in OSG1, but replay boundary provides {} RTV(s)",
                ps_info.rtv_output_count,
                input.rtvs.len()
            ),
        );
        return res;
    }
    let mut seen_rtv_idx = BTreeSet::new();
    let mut rt_dims: Option<(u32, u32)> = None;
    for rtv in &input.rtvs {
        if rtv.rtv_idx >= 8 || !seen_rtv_idx.insert(rtv.rtv_idx) {
            fail(
                &mut res,
                "FAIL",
                "ms_rtv_count_mismatch",
                format!("invalid or duplicate rtv_idx={}", rtv.rtv_idx),
            );
            return res;
        }
        if rtv.width == 0 || rtv.height == 0 {
            fail(
                &mut res,
                "FAIL",
                "ms_rtv_dimension_mismatch",
                format!("RTV {} has zero dimensions {}x{}", rtv.rtv_idx, rtv.width, rtv.height),
            );
            return res;
        }
        if let Some((w0, h0)) = rt_dims {
            if (rtv.width, rtv.height) != (w0, h0) {
                fail(
                    &mut res,
                    "FAIL",
                    "ms_rtv_dimension_mismatch",
                    format!(
                        "RTV {} dimensions {}x{} mismatch RTV0 {}x{}",
                        rtv.rtv_idx, rtv.width, rtv.height, w0, h0
                    ),
                );
                return res;
            }
        } else {
            rt_dims = Some((rtv.width, rtv.height));
        }
        if !rtv.pre_file.is_file() {
            fail(
                &mut res,
                "MISSING_INPUT",
                "missing_pre_file",
                format!("RTV {} pre_file missing: {}", rtv.rtv_idx, rtv.pre_file.display()),
            );
            return res;
        }
        if std::fs::metadata(&rtv.pre_file).map(|m| m.len()).unwrap_or(0) == 0 {
            fail(
                &mut res,
                "MISSING_INPUT",
                "incomplete_slot_pre_file",
                format!("RTV {} pre_file is 0 bytes: {}", rtv.rtv_idx, rtv.pre_file.display()),
            );
            return res;
        }
    }
    if let Some(ref dsv) = input.dsv {
        if dsv.width == 0 || dsv.height == 0 {
            fail(
                &mut res,
                "FAIL",
                "ms_dsv_dimension_mismatch",
                format!("DSV has zero dimensions {}x{}", dsv.width, dsv.height),
            );
            return res;
        }
        if let Some((rw, rh)) = rt_dims {
            if (dsv.width, dsv.height) != (rw, rh) {
                fail(
                    &mut res,
                    "FAIL",
                    "ms_dsv_dimension_mismatch",
                    format!("DSV dimensions {}x{} mismatch RTV {}x{}", dsv.width, dsv.height, rw, rh),
                );
                return res;
            }
        }
        if !dsv.pre_file.is_file() {
            fail(
                &mut res,
                "MISSING_INPUT",
                "missing_pre_file",
                format!("DSV pre_file missing: {}", dsv.pre_file.display()),
            );
            return res;
        }
        if std::fs::metadata(&dsv.pre_file).map(|m| m.len()).unwrap_or(0) == 0 {
            fail(
                &mut res,
                "MISSING_INPUT",
                "incomplete_slot_pre_file",
                format!("DSV pre_file is 0 bytes: {}", dsv.pre_file.display()),
            );
            return res;
        }
    }
    if !input.has_viewport {
        fail(
            &mut res,
            "MISSING_INPUT",
            "ms_missing_viewport",
            "MS + PS replay boundary requires explicit viewport=x,y,w,h,minD,maxD".to_string(),
        );
        return res;
    }
    let [vx, vy, vw, vh, vmin, vmax] = input.viewport;
    if !vx.is_finite()
        || !vy.is_finite()
        || !vw.is_finite()
        || !vh.is_finite()
        || vw <= 0.0
        || vh <= 0.0
        || vmin < 0.0
        || vmax > 1.0
        || vmin > vmax
    {
        fail(
            &mut res,
            "FAIL",
            "ms_invalid_viewport",
            format!("invalid viewport [{vx}, {vy}, {vw}, {vh}, {vmin}, {vmax}]"),
        );
        return res;
    }
    if let Some((rw, rh)) = rt_dims {
        if vx < 0.0 || vy < 0.0 || (vx + vw) > (rw as f32) + 0.01 || (vy + vh) > (rh as f32) + 0.01 {
            fail(
                &mut res,
                "FAIL",
                "ms_invalid_viewport",
                format!(
                    "viewport ({vx},{vy},{vw}x{vh}) exceeds RTV bounds ({rw}x{rh})"
                ),
            );
            return res;
        }
    }

    // 5. Root SRV completeness & byte range validation (critical: foliage MS t3,space1 meshlet stream!)
    let mut needed_root_srvs: Vec<u8> = Vec::new();
    for &reg in ora_ms
        .root_srvs
        .iter()
        .chain(cand_ms.root_srvs.iter())
        .chain(paired_ps.root_srvs.iter())
    {
        if !needed_root_srvs.contains(&reg) {
            needed_root_srvs.push(reg);
        }
    }
    // Also include any explicitly supplied root_srvs in the boundary if shaders came from standalone DXIL without G6DX header
    for r in &input.root_srvs {
        if !needed_root_srvs.contains(&r.slot) {
            needed_root_srvs.push(r.slot);
        }
    }
    for &reg in &needed_root_srvs {
        let Some(bound) = input.root_srvs.iter().find(|r| r.slot == reg) else {
            fail(
                &mut res,
                "MISSING_INPUT",
                "ms_missing_root_srv",
                format!("MS/PS root signature requires root SRV t{reg},space1, but root_srv_bin for slot {reg} is absent"),
            );
            return res;
        };
        if !bound.data_file.is_file() {
            fail(
                &mut res,
                "MISSING_INPUT",
                "missing_root_srv_file",
                format!("root SRV t{reg} file missing: {}", bound.data_file.display()),
            );
            return res;
        }
        let len = std::fs::metadata(&bound.data_file).map(|m| m.len()).unwrap_or(0);
        if len == 0 || u64::from(bound.byte_bias) >= len {
            fail(
                &mut res,
                "MISSING_INPUT",
                "ms_root_srv_range_oob",
                format!(
                    "root SRV t{reg} byte_bias={} out of range for file len={} B ({})",
                    bound.byte_bias,
                    len,
                    bound.data_file.display()
                ),
            );
            return res;
        }
        if reg == 3 && input.check_t3_ud31_bias {
            let ud31 = u64::from(input.root_words[31]);
            if ud31 >= len {
                fail(
                    &mut res,
                    "MISSING_INPUT",
                    "ms_root_srv_range_oob",
                    format!(
                        "root_words[31] t3 meshlet stream bias={} >= t3 buffer len={} B",
                        ud31, len
                    ),
                );
                return res;
            }
        }
    }

    // 6. Descriptor heap slot integrity + required table0/1/2 slots + sampler heap range checks
    let synthetic_snap = CaptureSnapshot {
        dir: PathBuf::new(),
        key_hex: res.ms_key.clone(),
        name: input.plan_name.clone(),
        wave: ora_ms.wave,
        is_gfx: true,
        vs_key_hex: String::new(),
        has_rect_gs: false,
        viewport: input.viewport,
        rtvs: input.rtvs.clone(),
        dsv: input.dsv.clone(),
        dsv_write_override: None,
        is_stream_out: false,
        so_stage_kind: String::new(),
        so_vertex_count: 0,
        so_topology: String::new(),
        so_input_vb_file: None,
        so_input_stride: 0,
        so_max_output_bytes: 0,
        so_stream: 0,
        so_post_file: None,
        is_indirect: false,
        dispatch_xyz: input.dispatch_mesh,
        ei_arg_off: 0,
        ei_max_cnt: 0,
        ei_stride: 0,
        ei_arg_file: None,
        ei_has_cnt: false,
        ei_cnt_u32: 0,
        root_words: input.root_words,
        root_srv_slots: [0xFF; 7],
        root_srvs: input.root_srvs.clone(),
        samplers: input.samplers.clone(),
        slots: input.slots.clone(),
    };
    if let Err((rc, det)) = validate_captured_slot_integrity(&synthetic_snap) {
        fail(&mut res, "MISSING_INPUT", rc, det);
        return res;
    }

    let slot_set: BTreeSet<u32> = input.slots.iter().map(|s| s.heap_slot).collect();
    for &(tw, rel) in &input.require_table_slots {
        let base_slot = input.root_words[tw] >> 5;
        let target = base_slot.saturating_add(rel);
        if target >= VIEW_HEAP_LIMIT || !slot_set.contains(&target) {
            fail(
                &mut res,
                "MISSING_INPUT",
                "ms_missing_table_slot",
                format!(
                    "required table{tw}+{rel} -> heap_slot={target} (root_words[{tw}]={}) absent or OOB in descriptor slots",
                    input.root_words[tw]
                ),
            );
            return res;
        }
    }

    let mut seen_samplers = BTreeSet::new();
    for smp in &input.samplers {
        if smp.slot >= SAMPLER_HEAP_LIMIT {
            fail(
                &mut res,
                "MISSING_INPUT",
                "ms_invalid_sampler_slot",
                format!("sampler slot {} exceeds SAMPLER_HEAP_LIMIT ({SAMPLER_HEAP_LIMIT})", smp.slot),
            );
            return res;
        }
        if !seen_samplers.insert(smp.slot) {
            fail(
                &mut res,
                "MISSING_INPUT",
                "ms_invalid_sampler_slot",
                format!("duplicate sampler heap slot {}", smp.slot),
            );
            return res;
        }
    }
    for &req_smp in &input.require_sampler_slots {
        if req_smp >= SAMPLER_HEAP_LIMIT {
            fail(
                &mut res,
                "MISSING_INPUT",
                "ms_invalid_sampler_slot",
                format!("required sampler slot {req_smp} >= {SAMPLER_HEAP_LIMIT}"),
            );
            return res;
        }
        if !seen_samplers.contains(&req_smp) {
            fail(
                &mut res,
                "MISSING_INPUT",
                "ms_missing_sampler_slot",
                format!("required SamplerDescriptorHeap[{req_smp}] absent from boundary inputs"),
            );
            return res;
        }
    }

    // 7. Construct deterministic offline D3D12 Root Signature, MeshPsoStream, and Command List plan
    let root_sig_plan = MsRootSignaturePlan {
        root_constants_b0_dwords: 36,
        root_srvs_space1: needed_root_srvs.clone(),
        ms_static_sampler_count: ora_ms.static_samplers.len(),
        ps_static_sampler_count: paired_ps.static_samplers.len(),
        flags: vec![
            "D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED",
            "D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED",
        ],
        allow_ia: false,
    };

    let mut rtv_sorted: Vec<&CapturedRtv> = input.rtvs.iter().collect();
    rtv_sorted.sort_by_key(|r| r.rtv_idx);
    let rtv_formats: Vec<u32> = rtv_sorted.iter().map(|r| r.view_fmt).collect();
    let dsv_format = input.dsv.as_ref().map_or(0, |d| d.view_fmt);

    let pso_stream_plan = MsPsoStreamPlan {
        subobjects: vec![
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC",
            "D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK",
        ],
        has_as: false,
        has_ia: false,
        ms_bytecode_bytes: cand_ms.dxil.len(),
        ps_bytecode_bytes: paired_ps.dxil.len(),
        rtv_formats: rtv_formats.clone(),
        dsv_format,
    };

    let mut steps = Vec::new();
    steps.push(format!(
        "1. CreateDescriptorHeaps(view={}, sampler={}) + PopulateTypedNulls",
        VIEW_HEAP_LIMIT + 32,
        SAMPLER_HEAP_LIMIT
    ));
    steps.push(format!(
        "2. UploadSlots(count={}, root_srvs={:?}, samplers={}, rtvs={}, dsv={}) + PreDrawBarriers",
        input.slots.len(),
        needed_root_srvs,
        input.samplers.len(),
        rtv_sorted.len(),
        u8::from(input.dsv.is_some())
    ));
    steps.push("3. SetDescriptorHeaps + SetGraphicsRootSignature(no-IA) + SetPipelineState(MeshPsoStream no-AS)".to_string());
    steps.push(format!(
        "4. SetGraphicsRoot32BitConstants(param=0, b0:36) + SetGraphicsRootShaderResourceView({:?})",
        needed_root_srvs
            .iter()
            .enumerate()
            .map(|(i, r)| format!("param{}=t{r},space1", i + 1))
            .collect::<Vec<_>>()
    ));
    steps.push(format!(
        "5. RSSetViewports({vx},{vy},{vw}x{vh}) + RSSetScissorRects + OMSetRenderTargets(num_rtvs={}, dsv={})",
        rtv_sorted.len(),
        u8::from(input.dsv.is_some())
    ));
    steps.push(format!(
        "6. ID3D12GraphicsCommandList6::DispatchMesh({gx}, {gy}, {gz}) [UNEXECUTED_OFFLINE]"
    ));
    steps.push(format!(
        "7. PostDrawBarriers(RTV->COPY_SOURCE) + CopyTextureRegionReadback(rtvs={:?})",
        rtv_sorted.iter().map(|r| r.rtv_idx).collect::<Vec<_>>()
    ));

    res.root_sig_plan = Some(root_sig_plan);
    res.pso_stream_plan = Some(pso_stream_plan);
    res.command_steps = steps;
    res.command_plan_ready = true;
    // STRICT HONESTY: Offline planning/validation success NEVER equals DispatchMesh execution PASS!
    res.status = "UNSUPPORTED_STAGE";
    res.overall_pass = false;
    res.dispatch_mesh_executed = false;
    res.reason_code = "ms_dispatch_mesh_unexecuted".to_string();
    res.fail_reasons.push(
        "offline MS+PS input validation, linkage, and D3D12 DispatchMesh command plan succeeded, \
         but real DispatchMesh execution and production runtime MS capture are NOT yet run (never PASS)"
            .to_string(),
    );
    res
}

/// Standalone CLI entry for `--plan-ms-replay <manifest.txt>`.
pub fn run_standalone_ms_replay_plan(manifest_path: &Path) -> Result<MsReplayPlanResult> {
    if !manifest_path.is_file() {
        return Ok(MsReplayPlanResult {
            plan_name: "ms_replay_plan".to_string(),
            ms_key: String::new(),
            ps_key: String::new(),
            status: "MISSING_INPUT",
            overall_pass: false,
            dispatch_mesh_executed: false,
            command_plan_ready: false,
            capture_format_status: "reusable_offline_boundary_no_prod_ms_capture",
            reason_code: "missing_manifest".to_string(),
            fail_reasons: vec![format!("MS replay plan manifest missing: {}", manifest_path.display())],
            dispatch_mesh: [0, 0, 0],
            total_threadgroups: 0,
            ms_max_verts: 0,
            ms_max_prims: 0,
            ms_num_threads: [0, 0, 0],
            ms_payload_bytes: 0,
            ms_uses_wave_ops: false,
            ms_osg1_tightly_packed: false,
            ps_rtv_count: 0,
            root_sig_plan: None,
            pso_stream_plan: None,
            command_steps: Vec::new(),
        });
    }
    let boundary = MsReplayInputBoundary::load(manifest_path)?;
    Ok(validate_and_build_ms_replay_plan(&boundary))
}
