//! Batch verification runner, per-item failure isolation, structured status/exit codes,
//! deterministic JSON reporting, and BLAKE3 fingerprint-guarded `--rerun-failed-from`.
//!
//! Keeps §7.4 precision thresholds strictly unchanged and never marks unexecuted,
//! missing-input, unsupported, or deferred items as PASS.

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::cross_uav::{
    CrossUavPermSpec, IndexTableView, LinkedPayloadView, evaluate_cross_uav_permutation,
};
use crate::mesh_contract::{classify_mesh_shader, format_ms_info_json};
use crate::metrics::{UnorderedMode, dxgi_format_bpp, evaluate_uav_slice_with_mode};
use crate::png_out::write_rgb8_png;
use crate::preflight::{
    DxbcStaticInfo, DxilStage, WARP_MAX_WAVE_SIZE, check_gs_psv0_vs_oracle,
    check_producer_osg1_to_ps_isg1, check_ps_isg1_vs_oracle, check_ps_osg1_vs_oracle,
    compute_input_fingerprint, dsv_depth_eval_format, format_isg1_layout_json,
    inspect_dxbc_static, resolve_zero_rtv_ps_mode, validate_snapshot_inputs,
};
use crate::replay::{BackendKind, DSV_OUTPUT_KEY, ReplayDevice};
use crate::snapshot::{
    CaptureSnapshot, LoadedG6dxShader, load_rect_gs_from_g6dx, load_shader_from_g6dx,
};
use crate::stream_out::{
    SO_OUTPUT_KEY, StreamOutContract, evaluate_stream_out_readback,
};

pub const TOOL_VERSION: &str = "shader_verify/0.3.0-verify";
pub const REPORT_SCHEMA_VERSION: u32 = 3;

pub const EXIT_ALL_PASS: i32 = 0;
pub const EXIT_FAIL: i32 = 1;
pub const EXIT_MISSING_INPUT: i32 = 2;
pub const EXIT_UNSUPPORTED: i32 = 3;
pub const EXIT_PENDING_COMPARE: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    Pass,
    Fail,
    MissingInput,
    UnsupportedStage,
    UnsupportedCapability,
    PendingCompare,
}

impl ItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::MissingInput => "MISSING_INPUT",
            Self::UnsupportedStage => "UNSUPPORTED_STAGE",
            Self::UnsupportedCapability => "UNSUPPORTED_CAPABILITY",
            Self::PendingCompare => "PENDING_COMPARE",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "PASS" => Some(Self::Pass),
            "FAIL" => Some(Self::Fail),
            "MISSING_INPUT" => Some(Self::MissingInput),
            "UNSUPPORTED_STAGE" => Some(Self::UnsupportedStage),
            "UNSUPPORTED_CAPABILITY" => Some(Self::UnsupportedCapability),
            "PENDING_COMPARE" => Some(Self::PendingCompare),
            _ => None,
        }
    }

    pub fn is_pass(self) -> bool {
        matches!(self, Self::Pass)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UavTargetRef {
    Idx(usize),
    Slot(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnorderedSpecKind {
    SortedMultiset {
        stride: usize,
    },
    CounterBounded {
        stride: usize,
        counter_ref: UavTargetRef,
        counter_byte_off: usize,
        base_byte_offset: usize,
    },
    BucketedMultiset {
        stride: usize,
        bucket_elems: usize,
    },
    GroupPrefixAlloc {
        group_elems: usize,
        counter_ref: UavTargetRef,
        counter_byte_off: usize,
    },
}

pub fn parse_uav_target_ref(s: &str) -> Result<UavTargetRef> {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("uav") {
        Ok(UavTargetRef::Idx(rest.parse()?))
    } else {
        Ok(UavTargetRef::Slot(t.parse()?))
    }
}

fn parse_stride_token(tok: &str) -> Result<usize> {
    let t = tok.trim();
    let stride = match t {
        "u32" => 4,
        "u64" | "u32x2" => 8,
        "u32x3" => 12,
        "u32x4" => 16,
        _ if t.starts_with("stride:") => t["stride:".len()..].trim().parse()?,
        _ => bail!(
            "invalid unordered stride token {:?} (expected u32|u64|u32x2|u32x3|u32x4|stride:B)",
            t
        ),
    };
    ensure!(stride >= 1, "unordered stride must be >= 1");
    Ok(stride)
}

pub fn parse_uav_unordered_spec(spec: &str) -> Result<(UavTargetRef, UnorderedSpecKind)> {
    let Some((lhs, rhs)) = spec.split_once('=') else {
        bail!(
            "invalid --uav-unordered {:?} (expected uavN=<mode> or SLOT=<mode>)",
            spec
        );
    };
    let target = parse_uav_target_ref(lhs)?;
    let parts: Vec<&str> = rhs.trim().split('@').collect();
    ensure!(!parts.is_empty(), "empty --uav-unordered rhs in {:?}", spec);
    if let Some(gp_s) = parts[0].trim().strip_prefix("group_prefix:") {
        let group_elems: usize = gp_s.trim().parse()?;
        ensure!(group_elems >= 1, "group_prefix size must be >= 1");
        ensure!(
            parts.len() == 2,
            "group_prefix requires @cnt:uavM+BYTE_OFF in {:?}",
            spec
        );
        let Some(cnt_part) = parts[1].strip_prefix("cnt:") else {
            bail!("group_prefix requires @cnt:uavM+BYTE_OFF in {:?}", spec);
        };
        let Some((cref_s, off_s)) = cnt_part.split_once('+') else {
            bail!(
                "invalid @cnt clause {:?} (expected @cnt:uavM+BYTE_OFF)",
                parts[1]
            );
        };
        let counter_ref = parse_uav_target_ref(cref_s)?;
        let counter_byte_off: usize = off_s.trim().parse()?;
        return Ok((
            target,
            UnorderedSpecKind::GroupPrefixAlloc {
                group_elems,
                counter_ref,
                counter_byte_off,
            },
        ));
    }
    let stride = parse_stride_token(parts[0])?;
    if parts.len() == 1 {
        return Ok((target, UnorderedSpecKind::SortedMultiset { stride }));
    }
    if let Some(cnt_part) = parts[1].strip_prefix("cnt:") {
        let Some((cref_s, off_s)) = cnt_part.split_once('+') else {
            bail!(
                "invalid @cnt clause {:?} (expected @cnt:uavM+BYTE_OFF)",
                parts[1]
            );
        };
        let counter_ref = parse_uav_target_ref(cref_s)?;
        let counter_byte_off: usize = off_s.trim().parse()?;
        let mut base_byte_offset = 0usize;
        for extra in &parts[2..] {
            if let Some(b_s) = extra.strip_prefix("base:") {
                base_byte_offset = b_s.trim().parse()?;
            } else {
                bail!(
                    "unexpected extra clause {:?} in --uav-unordered {:?}",
                    extra,
                    spec
                );
            }
        }
        return Ok((
            target,
            UnorderedSpecKind::CounterBounded {
                stride,
                counter_ref,
                counter_byte_off,
                base_byte_offset,
            },
        ));
    }
    if let Some(be_s) = parts[1].strip_prefix("bucket_elems:") {
        ensure!(
            parts.len() == 2,
            "unexpected extra clauses after @bucket_elems in {:?}",
            spec
        );
        let bucket_elems: usize = be_s.trim().parse()?;
        ensure!(bucket_elems >= 1, "bucket_elems must be >= 1");
        return Ok((
            target,
            UnorderedSpecKind::BucketedMultiset {
                stride,
                bucket_elems,
            },
        ));
    }
    bail!(
        "unrecognized --uav-unordered modifier {:?} in {:?}",
        parts[1],
        spec
    );
}

fn read_u32_at(buf: &[u8], byte_off: usize, label: &str) -> Result<usize> {
    ensure!(
        byte_off.saturating_add(4) <= buf.len(),
        "{} counter byte_off {} + 4 exceeds buffer length {}",
        label,
        byte_off,
        buf.len()
    );
    Ok(u32::from_le_bytes(buf[byte_off..byte_off + 4].try_into().unwrap()) as usize)
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

pub fn sanitize_filename(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// One verification item in a batch (or synthesized from single-shot CLI).
#[derive(Debug, Clone)]
pub struct BatchItemSpec {
    pub item_id: String,
    pub unique_id: Option<String>,
    pub family: Option<String>,
    pub key: Option<String>,
    pub snapshot: Option<PathBuf>,
    pub oracle_pak: Option<PathBuf>,
    pub oracle_dxil: Option<PathBuf>,
    pub src_pak: Option<PathBuf>,
    pub candidate_dxil: Option<PathBuf>,
    pub vs_dxil: Option<PathBuf>,
    pub ps_dxil: Option<PathBuf>,
    pub uav_unordered: Vec<String>,
    pub uav_cross_perm: Vec<String>,
    pub uav_formats: Vec<String>,
    pub oracle_live_post: bool,
    pub unordered_u32: bool,
    pub gfx_depth_func: Option<u32>,
    pub out_dir: Option<PathBuf>,
    pub dump_top_diffs: usize,
}

#[derive(Debug, Clone)]
pub struct BatchRunConfig {
    pub backend_tag: String,
    pub report_dir: Option<PathBuf>,
    pub bench_iters: u32,
    pub d3d12_debug: bool,
    pub preflight_only: bool,
    pub rerun_failed_from: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ItemOutcome {
    pub item_id: String,
    pub unique_id: String,
    pub family: String,
    pub key: String,
    pub name: String,
    pub stage: String,
    pub wave: u32,
    pub status: ItemStatus,
    pub reason_code: String,
    pub detail: String,
    pub needs_hw: bool,
    pub backend: String,
    pub adapter: String,
    pub execution_mode: String,
    pub input_fingerprint: String,
    pub reused_pass: bool,
    pub stale_invalidated: bool,
    pub invalidation_reason: String,
    pub is_gfx: bool,
    pub is_indirect: bool,
    pub oracle_gpu_ms: Option<f64>,
    pub cand_gpu_ms: Option<f64>,
    pub duration_ms: f64,
    pub isg1_tightly_packed: bool,
    pub isg1_layout_json: String,
    pub ps_output_mode: String,
    pub so_layout_json: String,
    pub ms_info_json: String,
    pub oracle_req_wave: u32,
    pub cand_req_wave: u32,
    pub report_path: Option<PathBuf>,
    pub uav_json_rows: Vec<String>,
    pub failing_targets: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BatchSummary {
    pub tool_version: String,
    pub schema_version: u32,
    pub backend: String,
    pub execution_mode: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub missing_input: usize,
    pub unsupported_stage: usize,
    pub unsupported_capability: usize,
    pub pending_compare: usize,
    pub reused_passes: usize,
    pub stale_invalidated: usize,
    pub exit_code: i32,
    pub duration_ms: f64,
    pub items: Vec<ItemOutcome>,
}

impl BatchSummary {
    pub fn compute_exit_code(&self) -> i32 {
        if self.total == 0 || self.failed > 0 {
            EXIT_FAIL
        } else if self.missing_input > 0 {
            EXIT_MISSING_INPUT
        } else if self.unsupported_stage > 0 || self.unsupported_capability > 0 {
            EXIT_UNSUPPORTED
        } else if self.pending_compare > 0 {
            EXIT_PENDING_COMPARE
        } else if self.passed == self.total {
            EXIT_ALL_PASS
        } else {
            EXIT_FAIL
        }
    }

    pub fn to_json(&self) -> Result<String> {
        let mut js = String::new();
        writeln!(&mut js, "{{")?;
        writeln!(&mut js, "  \"tool_version\": \"{}\",", json_escape(&self.tool_version))?;
        writeln!(&mut js, "  \"schema_version\": {},", self.schema_version)?;
        writeln!(&mut js, "  \"backend\": \"{}\",", json_escape(&self.backend))?;
        writeln!(&mut js, "  \"execution_mode\": \"{}\",", json_escape(&self.execution_mode))?;
        writeln!(&mut js, "  \"exit_code\": {},", self.exit_code)?;
        writeln!(&mut js, "  \"overall_pass\": {},", self.exit_code == EXIT_ALL_PASS)?;
        writeln!(&mut js, "  \"duration_ms\": {:.3},", self.duration_ms)?;
        writeln!(
            &mut js,
            "  \"counts\": {{\"total\": {}, \"passed\": {}, \"failed\": {}, \"missing_input\": {}, \"unsupported_stage\": {}, \"unsupported_capability\": {}, \"pending_compare\": {}, \"reused_passes\": {}, \"stale_invalidated\": {}}},",
            self.total,
            self.passed,
            self.failed,
            self.missing_input,
            self.unsupported_stage,
            self.unsupported_capability,
            self.pending_compare,
            self.reused_passes,
            self.stale_invalidated
        )?;
        writeln!(&mut js, "  \"items\": [")?;
        for (idx, it) in self.items.iter().enumerate() {
            let comma = if idx + 1 < self.items.len() { "," } else { "" };
            let rpath = it
                .report_path
                .as_ref()
                .map(|p| format!("\"{}\"", json_escape(&p.display().to_string())))
                .unwrap_or_else(|| "null".to_string());
            let ora_ms = it
                .oracle_gpu_ms
                .map(|v| format!("{:.5}", v))
                .unwrap_or_else(|| "null".to_string());
            let cnd_ms = it
                .cand_gpu_ms
                .map(|v| format!("{:.5}", v))
                .unwrap_or_else(|| "null".to_string());
            let ft_json: Vec<String> = it
                .failing_targets
                .iter()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .collect();
            // Emit one deterministic JSON line per item so downstream tools AND `--rerun-failed-from`
            // can parse every record cleanly without external JSON dependencies.
            writeln!(
                &mut js,
                "    {{\"item_id\": \"{}\", \"unique_id\": \"{}\", \"family\": \"{}\", \"key\": \"{}\", \"name\": \"{}\", \"stage\": \"{}\", \"wave\": {}, \"status\": \"{}\", \"overall_pass\": {}, \"reason_code\": \"{}\", \"detail\": \"{}\", \"needs_hw\": {}, \"backend\": \"{}\", \"adapter\": \"{}\", \"execution_mode\": \"{}\", \"tool_version\": \"{}\", \"schema_version\": {}, \"input_fingerprint\": \"{}\", \"reused_pass\": {}, \"stale_invalidated\": {}, \"invalidation_reason\": \"{}\", \"oracle_req_wave\": {}, \"cand_req_wave\": {}, \"isg1_tightly_packed\": {}, \"oracle_gpu_ms\": {}, \"cand_gpu_ms\": {}, \"duration_ms\": {:.3}, \"failing_targets\": [{}], \"report_path\": {}}}{}",
                json_escape(&it.item_id),
                json_escape(&it.unique_id),
                json_escape(&it.family),
                json_escape(&it.key),
                json_escape(&it.name),
                json_escape(&it.stage),
                it.wave,
                it.status.as_str(),
                it.status.is_pass(),
                json_escape(&it.reason_code),
                json_escape(&it.detail),
                it.needs_hw,
                json_escape(&it.backend),
                json_escape(&it.adapter),
                json_escape(&it.execution_mode),
                json_escape(&self.tool_version),
                self.schema_version,
                json_escape(&it.input_fingerprint),
                it.reused_pass,
                it.stale_invalidated,
                json_escape(&it.invalidation_reason),
                it.oracle_req_wave,
                it.cand_req_wave,
                it.isg1_tightly_packed,
                ora_ms,
                cnd_ms,
                it.duration_ms,
                ft_json.join(", "),
                rpath,
                comma
            )?;
        }
        writeln!(&mut js, "  ]")?;
        writeln!(&mut js, "}}")?;
        Ok(js)
    }
}

pub fn write_item_report_json(path: &Path, it: &ItemOutcome) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut js = String::new();
    writeln!(&mut js, "{{")?;
    writeln!(&mut js, "  \"tool_version\": \"{}\",", json_escape(TOOL_VERSION))?;
    writeln!(&mut js, "  \"schema_version\": {},", REPORT_SCHEMA_VERSION)?;
    writeln!(&mut js, "  \"item_id\": \"{}\",", json_escape(&it.item_id))?;
    writeln!(&mut js, "  \"unique_id\": \"{}\",", json_escape(&it.unique_id))?;
    writeln!(&mut js, "  \"family\": \"{}\",", json_escape(&it.family))?;
    writeln!(&mut js, "  \"key\": \"{}\",", json_escape(&it.key))?;
    writeln!(&mut js, "  \"name\": \"{}\",", json_escape(&it.name))?;
    writeln!(&mut js, "  \"stage\": \"{}\",", json_escape(&it.stage))?;
    writeln!(&mut js, "  \"wave\": {},", it.wave)?;
    writeln!(&mut js, "  \"backend\": \"{}\",", json_escape(&it.backend))?;
    writeln!(&mut js, "  \"adapter\": \"{}\",", json_escape(&it.adapter))?;
    writeln!(&mut js, "  \"execution_mode\": \"{}\",", json_escape(&it.execution_mode))?;
    writeln!(&mut js, "  \"status\": \"{}\",", it.status.as_str())?;
    writeln!(&mut js, "  \"reason_code\": \"{}\",", json_escape(&it.reason_code))?;
    writeln!(&mut js, "  \"detail\": \"{}\",", json_escape(&it.detail))?;
    writeln!(&mut js, "  \"needs_hw\": {},", it.needs_hw)?;
    writeln!(&mut js, "  \"input_fingerprint\": \"{}\",", json_escape(&it.input_fingerprint))?;
    writeln!(&mut js, "  \"reused_pass\": {},", it.reused_pass)?;
    writeln!(&mut js, "  \"stale_invalidated\": {},", it.stale_invalidated)?;
    writeln!(
        &mut js,
        "  \"invalidation_reason\": \"{}\",",
        json_escape(&it.invalidation_reason)
    )?;
    writeln!(&mut js, "  \"is_gfx\": {},", it.is_gfx)?;
    writeln!(&mut js, "  \"is_indirect\": {},", it.is_indirect)?;
    writeln!(
        &mut js,
        "  \"preflight\": {{\"oracle_req_wave\": {}, \"cand_req_wave\": {}, \"ps_output_mode\": \"{}\", \"isg1_tightly_packed\": {}, \"isg1_layout\": {}, \"so_layout\": {}, \"ms_info\": {}}},",
        it.oracle_req_wave,
        it.cand_req_wave,
        json_escape(&it.ps_output_mode),
        it.isg1_tightly_packed,
        it.isg1_layout_json,
        it.so_layout_json,
        it.ms_info_json
    )?;
    if let Some(om) = it.oracle_gpu_ms {
        writeln!(&mut js, "  \"oracle_gpu_ms\": {:.5},", om)?;
    }
    if let Some(cm) = it.cand_gpu_ms {
        writeln!(&mut js, "  \"cand_gpu_ms\": {:.5},", cm)?;
    }
    writeln!(&mut js, "  \"overall_pass\": {},", it.status.is_pass())?;
    writeln!(&mut js, "  \"uavs\": [")?;
    writeln!(&mut js, "{}", it.uav_json_rows.join(",\n"))?;
    writeln!(&mut js, "  ]")?;
    writeln!(&mut js, "}}")?;
    std::fs::write(path, js)?;
    Ok(())
}

/// Abstract execution backend so production D3D12 (WARP/HW), no-device preflight deferral,
/// and pure-CPU unit-test fixture replay share the exact same batch runner & §7.4 gate.
pub struct ReplayOutputs {
    pub adapter_name: String,
    pub execution_mode: String,
    pub oracle_outputs: BTreeMap<u32, Vec<u8>>,
    pub cand_outputs: BTreeMap<u32, Vec<u8>>,
    pub oracle_gpu_ms: Option<f64>,
    pub cand_gpu_ms: Option<f64>,
}

pub enum ReplayExecOutcome {
    Executed(ReplayOutputs),
    DeferredNoDevice {
        reason_code: &'static str,
        detail: String,
    },
}

pub trait ReplayExecutor {
    fn expected_execution_mode(&self) -> &str;
    fn backend_tag(&self) -> &str;
    fn is_warp(&self) -> bool;
    #[allow(clippy::too_many_arguments)]
    fn execute_item(
        &mut self,
        item: &BatchItemSpec,
        snap: &CaptureSnapshot,
        oracle_sh: &LoadedG6dxShader,
        cand_sh: &LoadedG6dxShader,
        vs_sh: Option<&LoadedG6dxShader>,
        gs_dxil: Option<&[u8]>,
        bench_iters: u32,
    ) -> Result<ReplayExecOutcome>;
}

/// Pure offline executor (`--backend none` or `--preflight-only`): never touches D3D12 or WARP.
pub struct NoDeviceExecutor {
    pub backend_tag: String,
}

impl ReplayExecutor for NoDeviceExecutor {
    fn expected_execution_mode(&self) -> &str {
        "offline_preflight_only"
    }

    fn backend_tag(&self) -> &str {
        &self.backend_tag
    }

    fn is_warp(&self) -> bool {
        self.backend_tag.eq_ignore_ascii_case("warp")
    }

    fn execute_item(
        &mut self,
        _item: &BatchItemSpec,
        _snap: &CaptureSnapshot,
        _oracle_sh: &LoadedG6dxShader,
        _cand_sh: &LoadedG6dxShader,
        _vs_sh: Option<&LoadedG6dxShader>,
        _gs_dxil: Option<&[u8]>,
        _bench_iters: u32,
    ) -> Result<ReplayExecOutcome> {
        Ok(ReplayExecOutcome::DeferredNoDevice {
            reason_code: "preflight_only_no_exec",
            detail: "preflight passed; behavior comparison deferred (no execution device requested/available)"
                .to_string(),
        })
    }
}

/// Production D3D12 executor that lazily creates a single `ReplayDevice` only if at least one
/// batch item passes preflight and requires live execution.
pub struct LazyD3d12Executor {
    pub backend: BackendKind,
    pub backend_tag: String,
    pub adapter_substr: Option<String>,
    pub adapter_device_id: Option<u32>,
    pub d3d12_debug: bool,
    pub allow_no_device_defer: bool,
    device: Option<ReplayDevice>,
    device_init_deferred: Option<String>,
}

impl LazyD3d12Executor {
    pub fn new(
        backend: BackendKind,
        backend_tag: String,
        adapter_substr: Option<String>,
        adapter_device_id: Option<u32>,
        d3d12_debug: bool,
        allow_no_device_defer: bool,
    ) -> Self {
        Self {
            backend,
            backend_tag,
            adapter_substr,
            adapter_device_id,
            d3d12_debug,
            allow_no_device_defer,
            device: None,
            device_init_deferred: None,
        }
    }

    fn ensure_device(&mut self) -> Result<Option<&mut ReplayDevice>> {
        if self.device.is_some() {
            return Ok(self.device.as_mut());
        }
        if self.device_init_deferred.is_some() {
            return Ok(None);
        }
        match ReplayDevice::create(
            self.backend,
            self.adapter_substr.as_deref(),
            self.adapter_device_id,
            self.d3d12_debug,
        ) {
            Ok(dev) => {
                self.device = Some(dev);
                Ok(self.device.as_mut())
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if self.allow_no_device_defer
                    && matches!(self.backend, BackendKind::Hardware)
                    && (msg.contains("no hardware DXGI adapter")
                        || msg.contains("CreateDXGIFactory2")
                        || msg.contains("D3D12CreateDevice"))
                {
                    self.device_init_deferred = Some(msg);
                    Ok(None)
                } else {
                    Err(err)
                }
            }
        }
    }
}

impl ReplayExecutor for LazyD3d12Executor {
    fn expected_execution_mode(&self) -> &str {
        match self.backend {
            BackendKind::Warp => "d3d12_warp",
            BackendKind::Hardware => "d3d12_hw",
        }
    }

    fn backend_tag(&self) -> &str {
        &self.backend_tag
    }

    fn is_warp(&self) -> bool {
        matches!(self.backend, BackendKind::Warp)
    }

    fn execute_item(
        &mut self,
        item: &BatchItemSpec,
        snap: &CaptureSnapshot,
        oracle_sh: &LoadedG6dxShader,
        cand_sh: &LoadedG6dxShader,
        vs_sh: Option<&LoadedG6dxShader>,
        gs_dxil: Option<&[u8]>,
        bench_iters: u32,
    ) -> Result<ReplayExecOutcome> {
        let exec_mode = self.expected_execution_mode().to_string();
        let Some(dev) = self.ensure_device()? else {
            return Ok(ReplayExecOutcome::DeferredNoDevice {
                reason_code: "no_matching_hw_adapter",
                detail: self
                    .device_init_deferred
                    .clone()
                    .unwrap_or_else(|| "no hardware DXGI adapter available".to_string()),
            });
        };
        let adapter_name = dev.adapter_name.clone();
        let (oracle_outputs, oracle_gpu_ms, cand_outputs, cand_gpu_ms) = if snap.is_stream_out {
            let ora_info = inspect_dxbc_static(&oracle_sh.dxil)?;
            let contract = StreamOutContract::from_osg1(ora_info.stage, &ora_info.osg1, snap.so_stream)?;
            let (o_map, o_ms) = if item.oracle_live_post {
                let mut m = BTreeMap::new();
                if let Some(sp) = &snap.so_post_file {
                    m.insert(SO_OUTPUT_KEY, std::fs::read(sp)?);
                }
                (m, None)
            } else if ora_info.stage == DxilStage::Geometry {
                let vs = vs_sh.ok_or_else(|| anyhow!("GS Stream-Out replay requires paired VS shader"))?;
                dev.replay_stream_out(snap, vs, Some(oracle_sh), &contract, bench_iters)?
            } else {
                dev.replay_stream_out(snap, oracle_sh, None, &contract, bench_iters)?
            };
            let (c_map, c_ms) = if ora_info.stage == DxilStage::Geometry {
                let vs = vs_sh.ok_or_else(|| anyhow!("GS Stream-Out replay requires paired VS shader"))?;
                dev.replay_stream_out(snap, vs, Some(cand_sh), &contract, bench_iters)?
            } else {
                dev.replay_stream_out(snap, cand_sh, None, &contract, bench_iters)?
            };
            (o_map, o_ms, c_map, c_ms)
        } else if snap.is_gfx {
            let vs = vs_sh.ok_or_else(|| anyhow!("GFX replay requires VS shader"))?;
            let ps_has_depth = inspect_dxbc_static(&oracle_sh.dxil)
                .map(|i| i.has_depth_output)
                .unwrap_or(false);
            let dsv_write = snap.dsv_is_write_target(ps_has_depth);
            let (o_map, o_ms) = if item.oracle_live_post {
                let mut m = BTreeMap::new();
                for rtv in &snap.rtvs {
                    m.insert(rtv.rtv_idx, std::fs::read(&rtv.post_file)?);
                }
                if dsv_write {
                    if let Some(dsv) = &snap.dsv {
                        if let Some(dp) = &dsv.post_file {
                            m.insert(DSV_OUTPUT_KEY, std::fs::read(dp)?);
                        }
                    }
                }
                for slot in snap.slots.iter().filter(|s| s.is_uav) {
                    if let Some(post_p) = &slot.post_file {
                        m.insert(slot.heap_slot, std::fs::read(post_p)?);
                    }
                }
                (m, None)
            } else {
                dev.replay_graphics(
                    snap,
                    vs,
                    gs_dxil,
                    oracle_sh,
                    ps_has_depth,
                    item.gfx_depth_func,
                    bench_iters,
                )?
            };
            let (c_map, c_ms) = dev.replay_graphics(
                snap,
                vs,
                gs_dxil,
                cand_sh,
                ps_has_depth,
                item.gfx_depth_func,
                bench_iters,
            )?;
            (o_map, o_ms, c_map, c_ms)
        } else {
            let (o_map, o_ms) = if item.oracle_live_post {
                let mut m = BTreeMap::new();
                for slot in snap.slots.iter().filter(|s| s.is_uav) {
                    if let Some(post_p) = &slot.post_file {
                        m.insert(slot.heap_slot, std::fs::read(post_p)?);
                    }
                }
                (m, None)
            } else {
                dev.replay_compute(snap, oracle_sh, bench_iters)?
            };
            let (c_map, c_ms) = dev.replay_compute(snap, cand_sh, bench_iters)?;
            (o_map, o_ms, c_map, c_ms)
        };
        Ok(ReplayExecOutcome::Executed(ReplayOutputs {
            adapter_name,
            execution_mode: exec_mode,
            oracle_outputs,
            cand_outputs,
            oracle_gpu_ms,
            cand_gpu_ms,
        }))
    }
}

/// Previous summary record parsed cleanly from `batch_summary.json` for `--rerun-failed-from`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PrevItemRecord {
    pub item_id: String,
    pub unique_id: String,
    pub family: String,
    pub key: String,
    pub name: String,
    pub stage: String,
    pub wave: u32,
    pub status: ItemStatus,
    pub adapter: String,
    pub execution_mode: String,
    pub tool_version: String,
    pub schema_version: u32,
    pub input_fingerprint: String,
    pub report_path: Option<PathBuf>,
}

fn extract_json_str_field(line: &str, field: &str) -> Option<String> {
    let pat = format!("\"{}\": \"", field);
    let start = line.find(&pat)? + pat.len();
    let bytes = line.as_bytes();
    let mut out = String::new();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                other => out.push(other as char),
            }
            i += 2;
        } else if b == b'"' {
            return Some(out);
        } else {
            // Preserve UTF-8 multi-byte characters cleanly by slicing chars from `line[i..]`
            let ch = line[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

fn extract_json_u32_field(line: &str, field: &str) -> Option<u32> {
    let pat = format!("\"{}\": ", field);
    let start = line.find(&pat)? + pat.len();
    let rest = &line[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

pub fn load_prev_batch_records(path: &Path) -> Result<BTreeMap<String, PrevItemRecord>> {
    let txt = std::fs::read_to_string(path)
        .with_context(|| format!("reading --rerun-failed-from summary {}", path.display()))?;
    let mut map = BTreeMap::new();
    for raw in txt.lines() {
        let line = raw.trim();
        if !line.starts_with("{\"item_id\":") {
            continue;
        }
        let Some(item_id) = extract_json_str_field(line, "item_id") else {
            continue;
        };
        let Some(status_s) = extract_json_str_field(line, "status") else {
            continue;
        };
        let Some(status) = ItemStatus::from_str(&status_s) else {
            continue;
        };
        let report_path = extract_json_str_field(line, "report_path").map(PathBuf::from);
        let rec = PrevItemRecord {
            item_id: item_id.clone(),
            unique_id: extract_json_str_field(line, "unique_id").unwrap_or_default(),
            family: extract_json_str_field(line, "family").unwrap_or_default(),
            key: extract_json_str_field(line, "key").unwrap_or_default(),
            name: extract_json_str_field(line, "name").unwrap_or_default(),
            stage: extract_json_str_field(line, "stage").unwrap_or_default(),
            wave: extract_json_u32_field(line, "wave").unwrap_or(64),
            status,
            adapter: extract_json_str_field(line, "adapter").unwrap_or_default(),
            execution_mode: extract_json_str_field(line, "execution_mode").unwrap_or_default(),
            tool_version: extract_json_str_field(line, "tool_version").unwrap_or_default(),
            schema_version: extract_json_u32_field(line, "schema_version").unwrap_or(0),
            input_fingerprint: extract_json_str_field(line, "input_fingerprint").unwrap_or_default(),
            report_path,
        };
        map.insert(item_id, rec);
    }
    Ok(map)
}

fn resolve_rel_path(base_dir: &Path, raw: &str) -> Option<PathBuf> {
    let t = raw.trim();
    if t.is_empty() || t == "-" {
        return None;
    }
    let p = PathBuf::from(t);
    if p.is_absolute() || p.exists() {
        Some(p)
    } else {
        Some(base_dir.join(p))
    }
}

fn parse_bool_cell(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn parse_semi_list(s: &str) -> Vec<String> {
    s.split(';')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty() && *x != "-")
        .map(|x| x.to_string())
        .collect()
}

/// Parses a TSV batch manifest file (header-driven, `#` comments allowed) and applies CLI defaults.
#[allow(clippy::too_many_arguments)]
pub fn parse_batch_tsv(
    tsv_path: &Path,
    default_oracle_pak: Option<&Path>,
    default_src_pak: Option<&Path>,
    default_uav_unordered: &[String],
    default_uav_cross_perm: &[String],
    default_uav_formats: &[String],
    default_oracle_live_post: bool,
    default_unordered_u32: bool,
    default_gfx_depth_func: Option<u32>,
    default_dump_top_diffs: usize,
) -> Result<Vec<BatchItemSpec>> {
    let text = std::fs::read_to_string(tsv_path)
        .with_context(|| format!("reading batch TSV {}", tsv_path.display()))?;
    let base_dir = tsv_path.parent().unwrap_or_else(|| Path::new("."));
    let mut header_idx: Option<BTreeMap<String, usize>> = None;
    let mut items = Vec::new();
    let mut seen_ids = BTreeSet::new();

    for (line_no, raw) in text.lines().enumerate() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if header_idx.is_none() {
            if cols.first().map(|s| s.trim()) == Some("item_id") {
                let mut m = BTreeMap::new();
                for (i, name) in cols.iter().enumerate() {
                    m.insert(name.trim().to_ascii_lowercase(), i);
                }
                header_idx = Some(m);
                continue;
            } else {
                // Default positional header if caller omitted header row
                let mut m = BTreeMap::new();
                for (i, name) in [
                    "item_id",
                    "key",
                    "snapshot",
                    "oracle_pak",
                    "src_pak",
                    "candidate_dxil",
                    "uav_unordered",
                    "uav_formats",
                    "oracle_live_post",
                    "gfx_depth_func",
                ]
                .iter()
                .enumerate()
                {
                    m.insert((*name).to_string(), i);
                }
                header_idx = Some(m);
            }
        }
        let hm = header_idx.as_ref().unwrap();
        let get = |name: &str| -> &str {
            hm.get(name)
                .and_then(|&i| cols.get(i))
                .map(|s| s.trim())
                .unwrap_or("")
        };
        let item_id = get("item_id").to_string();
        ensure!(
            !item_id.is_empty(),
            "batch TSV line {} has empty item_id",
            line_no + 1
        );
        ensure!(
            seen_ids.insert(item_id.clone()),
            "batch TSV line {} has duplicate item_id {:?}",
            line_no + 1,
            item_id
        );

        let key = {
            let k = get("key");
            if k.is_empty() || k == "-" {
                None
            } else {
                Some(k.to_ascii_lowercase())
            }
        };
        let unique_id = {
            let u = get("unique_id");
            if u.is_empty() || u == "-" {
                None
            } else {
                Some(u.to_string())
            }
        };
        let family = {
            let f = get("family");
            if f.is_empty() || f == "-" {
                None
            } else {
                Some(f.to_string())
            }
        };
        let snapshot = resolve_rel_path(base_dir, get("snapshot"));
        let oracle_pak = resolve_rel_path(base_dir, get("oracle_pak"))
            .or_else(|| default_oracle_pak.map(Path::to_path_buf));
        let oracle_dxil = resolve_rel_path(base_dir, get("oracle_dxil"));
        let src_pak = resolve_rel_path(base_dir, get("src_pak"))
            .or_else(|| default_src_pak.map(Path::to_path_buf));
        let candidate_dxil = resolve_rel_path(base_dir, get("candidate_dxil"));
        let vs_dxil = resolve_rel_path(base_dir, get("vs_dxil"));
        let ps_dxil = resolve_rel_path(base_dir, get("ps_dxil"));
        let out_dir = resolve_rel_path(base_dir, get("out_dir"));

        let mut uav_unordered = default_uav_unordered.to_vec();
        uav_unordered.extend(parse_semi_list(get("uav_unordered")));

        let mut uav_cross_perm = default_uav_cross_perm.to_vec();
        uav_cross_perm.extend(parse_semi_list(get("uav_cross_perm")));

        let mut uav_formats = default_uav_formats.to_vec();
        uav_formats.extend(parse_semi_list(get("uav_formats")));

        let olp_cell = get("oracle_live_post");
        let oracle_live_post = if olp_cell.is_empty() || olp_cell == "-" {
            default_oracle_live_post
        } else {
            parse_bool_cell(olp_cell)
        };
        let uu32_cell = get("unordered_u32");
        let unordered_u32 = if uu32_cell.is_empty() || uu32_cell == "-" {
            default_unordered_u32
        } else {
            parse_bool_cell(uu32_cell)
        };
        let df_cell = get("gfx_depth_func");
        let gfx_depth_func = if df_cell.is_empty() || df_cell == "-" {
            default_gfx_depth_func
        } else {
            Some(df_cell.parse().with_context(|| {
                format!("invalid gfx_depth_func {:?} on line {}", df_cell, line_no + 1)
            })?)
        };

        items.push(BatchItemSpec {
            item_id,
            unique_id,
            family,
            key,
            snapshot,
            oracle_pak,
            oracle_dxil,
            src_pak,
            candidate_dxil,
            vs_dxil,
            ps_dxil,
            uav_unordered,
            uav_cross_perm,
            uav_formats,
            oracle_live_post,
            unordered_u32,
            gfx_depth_func,
            out_dir,
            dump_top_diffs: default_dump_top_diffs,
        });
    }
    Ok(items)
}

fn load_standalone_dxil(path: &Path) -> Result<LoadedG6dxShader> {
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

fn make_base_outcome(item: &BatchItemSpec, cfg: &BatchRunConfig, exec_mode: &str) -> ItemOutcome {
    ItemOutcome {
        item_id: item.item_id.clone(),
        unique_id: item.unique_id.clone().unwrap_or_default(),
        family: item.family.clone().unwrap_or_default(),
        key: item.key.clone().unwrap_or_default(),
        name: String::new(),
        stage: String::new(),
        wave: 0,
        status: ItemStatus::Fail,
        reason_code: String::new(),
        detail: String::new(),
        needs_hw: false,
        backend: cfg.backend_tag.clone(),
        adapter: String::new(),
        execution_mode: exec_mode.to_string(),
        input_fingerprint: String::new(),
        reused_pass: false,
        stale_invalidated: false,
        invalidation_reason: String::new(),
        is_gfx: false,
        is_indirect: false,
        oracle_gpu_ms: None,
        cand_gpu_ms: None,
        duration_ms: 0.0,
        isg1_tightly_packed: false,
        isg1_layout_json: "[]".to_string(),
        ps_output_mode: "n/a".to_string(),
        so_layout_json: "null".to_string(),
        ms_info_json: "null".to_string(),
        oracle_req_wave: 0,
        cand_req_wave: 0,
        report_path: None,
        uav_json_rows: Vec::new(),
        failing_targets: Vec::new(),
    }
}

fn finalize_item_report(
    out: &mut ItemOutcome,
    report_dir: Option<&Path>,
    explicit_json_out: Option<&Path>,
) {
    let target = if let Some(p) = explicit_json_out {
        Some(p.to_path_buf())
    } else {
        report_dir.map(|d| d.join(format!("{}.json", sanitize_filename(&out.item_id))))
    };
    if let Some(p) = target {
        if write_item_report_json(&p, out).is_ok() {
            out.report_path = Some(p);
        }
    }
}

/// Evaluates one item with full failure isolation: never panics or aborts sibling batch items.
pub fn run_single_item(
    item: &BatchItemSpec,
    cfg: &BatchRunConfig,
    exec: &mut dyn ReplayExecutor,
    prev_records: &BTreeMap<String, PrevItemRecord>,
    explicit_json_out: Option<&Path>,
) -> ItemOutcome {
    let t0 = Instant::now();
    let mut out = make_base_outcome(item, cfg, exec.expected_execution_mode());

    // 1. Validate per-item CLI/TSV format & unordered specs early (reject bad syntax deterministically)
    let mut uav_fmt_by_idx: BTreeMap<usize, u32> = BTreeMap::new();
    let mut uav_fmt_by_slot: BTreeMap<u32, u32> = BTreeMap::new();
    for spec in &item.uav_formats {
        let Some((lhs, rhs)) = spec.split_once('=') else {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "invalid_format_spec".to_string();
            out.detail = format!("invalid --uav-format {:?} (expected uavN=FMT or SLOT=FMT)", spec);
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        };
        let Ok(fmt) = rhs.trim().parse::<u32>() else {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "invalid_format_spec".to_string();
            out.detail = format!("invalid DXGI_FORMAT integer in {:?}", spec);
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        };
        if let Some(rest) = lhs.trim().strip_prefix("uav") {
            match rest.parse::<usize>() {
                Ok(i) => {
                    uav_fmt_by_idx.insert(i, fmt);
                }
                Err(_) => {
                    out.status = ItemStatus::MissingInput;
                    out.reason_code = "invalid_format_spec".to_string();
                    out.detail = format!("invalid UAV index in {:?}", spec);
                    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                    return out;
                }
            }
        } else {
            match lhs.trim().parse::<u32>() {
                Ok(s) => {
                    uav_fmt_by_slot.insert(s, fmt);
                }
                Err(_) => {
                    out.status = ItemStatus::MissingInput;
                    out.reason_code = "invalid_format_spec".to_string();
                    out.detail = format!("invalid slot number in {:?}", spec);
                    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                    return out;
                }
            }
        }
    }

    let mut uav_unord_by_idx: BTreeMap<usize, UnorderedSpecKind> = BTreeMap::new();
    let mut uav_unord_by_slot: BTreeMap<u32, UnorderedSpecKind> = BTreeMap::new();
    for spec in &item.uav_unordered {
        match parse_uav_unordered_spec(spec) {
            Ok((UavTargetRef::Idx(i), kind)) => {
                uav_unord_by_idx.insert(i, kind);
            }
            Ok((UavTargetRef::Slot(s), kind)) => {
                uav_unord_by_slot.insert(s, kind);
            }
            Err(e) => {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "invalid_unordered_spec".to_string();
                out.detail = format!("{e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    }

    let mut cross_perm_specs: Vec<CrossUavPermSpec> = Vec::with_capacity(item.uav_cross_perm.len());
    for raw_spec in &item.uav_cross_perm {
        match CrossUavPermSpec::parse(raw_spec) {
            Ok(sp) => cross_perm_specs.push(sp),
            Err(e) => {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "invalid_cross_uav_spec".to_string();
                out.detail = format!("{e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    }

    // 2. Try loading snapshot (if supplied) so we can resolve `key` from snapshot manifest when omitted
    let mut snap_opt: Option<CaptureSnapshot> = None;
    let mut snap_load_err: Option<(&'static str, String)> = None;
    if let Some(sp) = &item.snapshot {
        if !sp.is_dir() {
            snap_load_err = Some((
                "missing_snapshot_dir",
                format!("snapshot directory does not exist: {}", sp.display()),
            ));
        } else if !sp.join("manifest.txt").is_file() {
            snap_load_err = Some((
                "missing_manifest",
                format!("snapshot manifest.txt missing in {}", sp.display()),
            ));
        } else {
            match CaptureSnapshot::load(sp) {
                Ok(s) => {
                    out.name = s.name.clone();
                    out.is_gfx = s.is_gfx;
                    out.is_indirect = s.is_indirect;
                    snap_opt = Some(s);
                }
                Err(e) => {
                    snap_load_err = Some(("invalid_manifest", format!("{e:#}")));
                }
            }
        }
    }

    let key_hex = item
        .key
        .clone()
        .or_else(|| snap_opt.as_ref().map(|s| s.key_hex.clone()))
        .unwrap_or_default();
    out.key = key_hex.clone();

    // 3. Load Oracle shader (either from standalone --oracle-dxil or G6DX --oracle-pak + key)
    let oracle_sh = if let Some(odx) = &item.oracle_dxil {
        if !odx.is_file() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_oracle_dxil".to_string();
            out.detail = format!("oracle_dxil file missing: {}", odx.display());
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        match load_standalone_dxil(odx) {
            Ok(s) => s,
            Err(e) => {
                out.status = ItemStatus::Fail;
                out.reason_code = "invalid_oracle_dxbc".to_string();
                out.detail = format!("{e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    } else if let Some(opak) = &item.oracle_pak {
        if !opak.is_file() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_oracle_pak".to_string();
            out.detail = format!("oracle_pak file missing: {}", opak.display());
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        if key_hex.is_empty() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_key".to_string();
            out.detail = "shader key not specified in batch item or snapshot manifest".to_string();
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        match load_shader_from_g6dx(opak, &key_hex) {
            Ok(s) => s,
            Err(e) => {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "key_not_found_in_oracle".to_string();
                out.detail = format!("{e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    } else {
        out.status = ItemStatus::MissingInput;
        out.reason_code = "missing_oracle_source".to_string();
        out.detail = "must supply either oracle_pak or oracle_dxil".to_string();
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    };
    out.wave = oracle_sh.wave;

    // 4. Load Candidate shader (either --candidate-dxil or --src-pak + key)
    let cand_sh = if let Some(cdx) = &item.candidate_dxil {
        if !cdx.is_file() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_candidate_dxil".to_string();
            out.detail = format!("candidate_dxil file missing: {}", cdx.display());
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        match std::fs::read(cdx) {
            Ok(bytes) => {
                let mut cloned = oracle_sh.clone();
                cloned.dxil = bytes;
                cloned
            }
            Err(e) => {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "missing_candidate_dxil".to_string();
                out.detail = format!("failed reading {}: {e}", cdx.display());
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    } else if let Some(spak) = &item.src_pak {
        if !spak.is_file() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_src_pak".to_string();
            out.detail = format!("src_pak file missing: {}", spak.display());
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        if key_hex.is_empty() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_key".to_string();
            out.detail = "shader key required to look up candidate in src_pak".to_string();
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        match load_shader_from_g6dx(spak, &key_hex) {
            Ok(s) => s,
            Err(e) => {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "key_not_found_in_candidate".to_string();
                out.detail = format!("{e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    } else {
        out.status = ItemStatus::MissingInput;
        out.reason_code = "missing_candidate_source".to_string();
        out.detail = "must supply either src_pak or candidate_dxil".to_string();
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    };

    // 5. Offline DXBC static inspection (pure CPU)
    let ora_info = match inspect_dxbc_static(&oracle_sh.dxil) {
        Ok(i) => i,
        Err(e) => {
            out.status = ItemStatus::Fail;
            out.reason_code = "invalid_oracle_dxbc".to_string();
            out.detail = format!("{e:#}");
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    };
    let cand_info = match inspect_dxbc_static(&cand_sh.dxil) {
        Ok(i) => i,
        Err(e) => {
            out.status = ItemStatus::Fail;
            out.reason_code = "invalid_candidate_dxbc".to_string();
            out.detail = format!("{e:#}");
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    };

    if out.unique_id.is_empty() {
        out.unique_id = format!("ora:{}", ora_info.dxil_blake3_16);
    }
    out.stage = ora_info.stage.as_str().to_string();
    out.oracle_req_wave = ora_info.required_wave_size();
    out.cand_req_wave = cand_info.required_wave_size();
    out.isg1_tightly_packed = ora_info.isg1_tightly_packed || cand_info.isg1_tightly_packed;
    out.isg1_layout_json = format_isg1_layout_json(&ora_info);
    out.ps_output_mode = ora_info.ps_output_mode_tag().to_string();

    // 6. Static contract checks: catch genuine mismatches BEFORE blaming missing snapshot or device!
    if ora_info.stage != cand_info.stage {
        out.status = ItemStatus::Fail;
        out.reason_code = "stage_mismatch".to_string();
        out.detail = format!(
            "oracle stage {} != candidate stage {}",
            ora_info.stage.as_str(),
            cand_info.stage.as_str()
        );
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    }

    if ora_info.stage == DxilStage::Pixel {
        let mut sig_errs = check_ps_isg1_vs_oracle(&ora_info, &cand_info);
        sig_errs.extend(check_ps_osg1_vs_oracle(&ora_info, &cand_info));
        if !sig_errs.is_empty() {
            out.status = ItemStatus::Fail;
            out.reason_code = if sig_errs.iter().any(|s| s.contains("ISG1")) {
                "ps_isg1_packing_mismatch".to_string()
            } else {
                "ps_osg1_mismatch".to_string()
            };
            out.detail = sig_errs.join("; ");
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    }

    let mut so_contract_opt: Option<StreamOutContract> = None;
    if matches!(ora_info.stage, DxilStage::Vertex | DxilStage::Geometry) {
        let target_stream = snap_opt.as_ref().map_or(0, |s| s.so_stream);
        let ora_so = match StreamOutContract::from_osg1(ora_info.stage, &ora_info.osg1, target_stream) {
            Ok(c) => c,
            Err(e) => {
                out.status = ItemStatus::Fail;
                out.reason_code = "so_osg1_contract_invalid".to_string();
                out.detail = format!("oracle SO contract error: {e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        };
        let cand_so = match StreamOutContract::from_osg1(cand_info.stage, &cand_info.osg1, target_stream) {
            Ok(c) => c,
            Err(e) => {
                out.status = ItemStatus::Fail;
                out.reason_code = "so_osg1_contract_invalid".to_string();
                out.detail = format!("candidate SO contract error: {e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        };
        let mut so_errs = ora_so.check_compatibility(&cand_so);
        if ora_info.stage == DxilStage::Geometry {
            let gs_errs = check_gs_psv0_vs_oracle(&ora_info, &cand_info);
            if !gs_errs.is_empty() {
                out.status = ItemStatus::Fail;
                out.reason_code = "gs_psv0_contract_mismatch".to_string();
                out.detail = gs_errs.join("; ");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
        if !so_errs.is_empty() {
            out.status = ItemStatus::Fail;
            out.reason_code = "so_osg1_contract_mismatch".to_string();
            out.detail = so_errs.drain(..).collect::<Vec<_>>().join("; ");
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        out.so_layout_json = ora_so.to_layout_json();
        so_contract_opt = Some(ora_so);
    }

    // 7. Classify stage replay support cleanly (distinguishing replay interface gaps from NEEDS_HW!)
    match ora_info.stage {
        DxilStage::Compute | DxilStage::Pixel | DxilStage::Vertex | DxilStage::Geometry => {}
        DxilStage::Mesh => {
            let ps_info_opt = if let Some(ps_path) = &item.ps_dxil {
                if !ps_path.is_file() {
                    out.status = ItemStatus::MissingInput;
                    out.reason_code = "missing_ps_dxil".to_string();
                    out.detail = format!("ps_dxil not found: {}", ps_path.display());
                    out.ms_info_json = format_ms_info_json(&ora_info, "missing_ps_dxil", false);
                    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                    return out;
                }
                match std::fs::read(ps_path)
                    .map_err(anyhow::Error::from)
                    .and_then(|b| inspect_dxbc_static(&b))
                {
                    Ok(pi) => Some(pi),
                    Err(e) => {
                        out.status = ItemStatus::Fail;
                        out.reason_code = "invalid_ps_dxbc".to_string();
                        out.detail = format!("{e:#}");
                        out.ms_info_json = format_ms_info_json(&ora_info, "invalid_ps_dxbc", false);
                        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                        return out;
                    }
                }
            } else {
                None
            };
            let decision = classify_mesh_shader(
                &ora_info,
                &cand_info,
                ps_info_opt.as_ref(),
                exec.is_warp(),
                item.oracle_live_post,
            );
            out.ms_info_json = format_ms_info_json(
                &ora_info,
                decision.replay_capability,
                decision.contract_ready,
            );
            out.status = match decision.status_tag {
                "FAIL" => ItemStatus::Fail,
                "UNSUPPORTED_CAPABILITY" => ItemStatus::UnsupportedCapability,
                _ => ItemStatus::UnsupportedStage,
            };
            out.reason_code = decision.reason_code.to_string();
            out.needs_hw = decision.needs_hw;
            out.detail = decision.detail;
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        other => {
            out.status = ItemStatus::UnsupportedStage;
            out.reason_code = "stage_replay_unsupported".to_string();
            out.needs_hw = false;
            out.detail = format!("shader stage {} replay not implemented in shader_verify", other.as_str());
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    }

    // 8. Check backend capability (WARP WaveSize limit & Raytracing Tier 1.1 TLAS replay)
    if exec.is_warp() {
        let cand_too_wide = cand_info.required_wave_size() > WARP_MAX_WAVE_SIZE;
        let ora_too_wide =
            !item.oracle_live_post && ora_info.required_wave_size() > WARP_MAX_WAVE_SIZE;
        if cand_too_wide || ora_too_wide {
            out.status = ItemStatus::UnsupportedCapability;
            out.reason_code = "warp_wavesize_unsupported".to_string();
            out.needs_hw = true;
            out.detail = format!(
                "WARP supports max WaveSize={}, but shader requires oracle_wave={} cand_wave={} (oracle_live_post={}); requires hardware GPU or wave-agnostic candidate + --oracle-live-post",
                WARP_MAX_WAVE_SIZE,
                ora_info.required_wave_size(),
                cand_info.required_wave_size(),
                item.oracle_live_post
            );
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    }
    if ora_info.uses_raytracing_tier_1_1() || cand_info.uses_raytracing_tier_1_1() {
        out.status = ItemStatus::UnsupportedCapability;
        out.reason_code = "rayquery_tlas_replay_unsupported".to_string();
        out.needs_hw = true;
        out.detail =
            "shader uses SFI0 Raytracing_Tier_1_1 (RayQuery/TLAS); offline TLAS replay is not supported"
                .to_string();
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    }

    // 9. Validate optional standalone VS linkage even before snapshot check (catches tightly-packed VS->PS mismatch offline!)
    let mut vs_sh_opt: Option<LoadedG6dxShader> = None;
    let mut vs_info_opt: Option<DxbcStaticInfo> = None;
    if let Some(vs_p) = &item.vs_dxil {
        if !vs_p.is_file() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_vs_dxil".to_string();
            out.detail = format!("vs_dxil file missing: {}", vs_p.display());
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        match load_standalone_dxil(vs_p).and_then(|sh| Ok((inspect_dxbc_static(&sh.dxil)?, sh))) {
            Ok((vi, sh)) => {
                if ora_info.stage == DxilStage::Pixel {
                    let link_errs = check_producer_osg1_to_ps_isg1("VS", &vi, &cand_info);
                    if !link_errs.is_empty() {
                        out.status = ItemStatus::Fail;
                        out.reason_code = "ps_vs_linkage_mismatch".to_string();
                        out.detail = link_errs.join("; ");
                        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                        return out;
                    }
                } else if ora_info.stage == DxilStage::Geometry {
                    let link_errs = check_producer_osg1_to_ps_isg1("VS", &vi, &cand_info);
                    if !link_errs.is_empty() {
                        out.status = ItemStatus::Fail;
                        out.reason_code = "gs_vs_linkage_mismatch".to_string();
                        out.detail = link_errs.join("; ");
                        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                        return out;
                    }
                }
                vs_info_opt = Some(vi);
                vs_sh_opt = Some(sh);
            }
            Err(e) => {
                out.status = ItemStatus::Fail;
                out.reason_code = "invalid_vs_dxbc".to_string();
                out.detail = format!("{e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    }

    // 10. Require valid snapshot & validate snapshot files + boundaries
    if let Some((rc, det)) = snap_load_err {
        out.status = ItemStatus::MissingInput;
        out.reason_code = rc.to_string();
        out.detail = det;
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    }
    let Some(snap) = snap_opt else {
        out.status = ItemStatus::MissingInput;
        out.reason_code = "missing_snapshot".to_string();
        out.detail = "snapshot directory not provided for runnable CS/PS/VS/GS item".to_string();
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    };

    let stage_snap_ok = match ora_info.stage {
        DxilStage::Pixel => snap.is_gfx,
        DxilStage::Compute => !snap.is_gfx && !snap.is_stream_out,
        DxilStage::Vertex => snap.is_stream_out && snap.so_stage_kind == "vs_so",
        DxilStage::Geometry => snap.is_stream_out && snap.so_stage_kind == "gs_so",
        _ => false,
    };
    if !stage_snap_ok {
        out.status = ItemStatus::MissingInput;
        out.reason_code = "snapshot_stage_mismatch".to_string();
        out.detail = format!(
            "shader stage is {} but snapshot dispatch_kind is {}",
            ora_info.stage.as_str(),
            if snap.is_stream_out {
                snap.so_stage_kind.as_str()
            } else if snap.is_gfx {
                "gfx"
            } else {
                "compute"
            }
        );
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    }

    if let Err((rc, det)) = validate_snapshot_inputs(&snap, item.oracle_live_post, ora_info.has_depth_output) {
        out.status = ItemStatus::MissingInput;
        out.reason_code = rc.to_string();
        out.detail = det;
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    }

    if ora_info.stage == DxilStage::Pixel {
        if ora_info.rtv_output_count == 0 {
            if !snap.rtvs.is_empty() {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "snapshot_rtv_mismatch_for_zero_rtv_ps".to_string();
                out.detail = format!(
                    "0-RTV PS paired with snapshot declaring {} RTV(s)",
                    snap.rtvs.len()
                );
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
            match resolve_zero_rtv_ps_mode(&ora_info, &snap) {
                Ok(mode) => {
                    out.ps_output_mode =
                        format!("{}:{}", ora_info.ps_output_mode_tag(), mode.as_str());
                }
                Err((rc, det)) => {
                    out.status = ItemStatus::MissingInput;
                    out.reason_code = rc.to_string();
                    out.detail = det;
                    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                    return out;
                }
            }
        } else if snap.rtvs.is_empty() {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "missing_rtv_for_ps".to_string();
            out.detail = format!(
                "PS declares {} SV_Target output(s) in OSG1, but snapshot has 0 RTVs",
                ora_info.rtv_output_count
            );
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    }

    // Load GFX VS + optional rect_gs and verify VS/GS OSG1 -> PS ISG1 linkage
    let mut gs_dxil_opt: Option<Vec<u8>> = None;
    if snap.is_gfx {
        if vs_sh_opt.is_none() {
            let Some(opak) = &item.oracle_pak else {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "missing_vs_source".to_string();
                out.detail = "GFX snapshot requires oracle_pak (for vs_key) or explicit vs_dxil".to_string();
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            };
            match load_shader_from_g6dx(opak, &snap.vs_key_hex) {
                Ok(vsh) => {
                    match inspect_dxbc_static(&vsh.dxil) {
                        Ok(vi) => {
                            vs_info_opt = Some(vi);
                            vs_sh_opt = Some(vsh);
                        }
                        Err(e) => {
                            out.status = ItemStatus::Fail;
                            out.reason_code = "invalid_vs_dxbc".to_string();
                            out.detail = format!("{e:#}");
                            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                            return out;
                        }
                    }
                }
                Err(e) => {
                    out.status = ItemStatus::MissingInput;
                    out.reason_code = "missing_vs_in_oracle".to_string();
                    out.detail = format!("{e:#}");
                    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                    return out;
                }
            }
        }
        if snap.has_rect_gs {
            let Some(opak) = &item.oracle_pak else {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "missing_rect_gs".to_string();
                out.detail = "has_rect_gs=1 requires oracle_pak containing rect_gs table".to_string();
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            };
            let vsh = vs_sh_opt.as_ref().unwrap();
            match load_rect_gs_from_g6dx(opak, &vsh.dxil) {
                Ok(gb) => {
                    if let Ok(gi) = inspect_dxbc_static(&gb) {
                        let link_errs = check_producer_osg1_to_ps_isg1("GS_RectList", &gi, &cand_info);
                        if !link_errs.is_empty() {
                            out.status = ItemStatus::Fail;
                            out.reason_code = "ps_vs_linkage_mismatch".to_string();
                            out.detail = link_errs.join("; ");
                            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                            return out;
                        }
                    }
                    gs_dxil_opt = Some(gb);
                }
                Err(e) => {
                    out.status = ItemStatus::MissingInput;
                    out.reason_code = "missing_rect_gs".to_string();
                    out.detail = format!("{e:#}");
                    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                    return out;
                }
            }
        } else if let Some(vi) = &vs_info_opt {
            let link_errs = check_producer_osg1_to_ps_isg1("VS", vi, &cand_info);
            if !link_errs.is_empty() {
                out.status = ItemStatus::Fail;
                out.reason_code = "ps_vs_linkage_mismatch".to_string();
                out.detail = link_errs.join("; ");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    }

    // Load paired upstream VS for GS Stream-Out and verify VS.OSG1 -> GS.ISG1 linkage
    if snap.is_stream_out && ora_info.stage == DxilStage::Geometry {
        if vs_sh_opt.is_none() {
            if snap.vs_key_hex.is_empty() {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "missing_vs_for_gs_so".to_string();
                out.detail = "GS Stream-Out requires paired --vs-dxil or manifest vs_key + oracle_pak"
                    .to_string();
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
            let Some(opak) = &item.oracle_pak else {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "missing_vs_source".to_string();
                out.detail = "GS Stream-Out manifest vs_key requires oracle_pak or explicit vs_dxil"
                    .to_string();
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            };
            match load_shader_from_g6dx(opak, &snap.vs_key_hex) {
                Ok(vsh) => match inspect_dxbc_static(&vsh.dxil) {
                    Ok(vi) => {
                        vs_info_opt = Some(vi);
                        vs_sh_opt = Some(vsh);
                    }
                    Err(e) => {
                        out.status = ItemStatus::Fail;
                        out.reason_code = "invalid_vs_dxbc".to_string();
                        out.detail = format!("{e:#}");
                        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                        return out;
                    }
                },
                Err(e) => {
                    out.status = ItemStatus::MissingInput;
                    out.reason_code = "missing_vs_in_oracle".to_string();
                    out.detail = format!("{e:#}");
                    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                    return out;
                }
            }
        }
        if let Some(vi) = &vs_info_opt {
            let link_errs = check_producer_osg1_to_ps_isg1("VS", vi, &cand_info);
            if !link_errs.is_empty() {
                out.status = ItemStatus::Fail;
                out.reason_code = "gs_vs_linkage_mismatch".to_string();
                out.detail = link_errs.join("; ");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    }

    // Build target list and verify all --uav-unordered target references exist in snapshot
    struct EvalTarget {
        idx: usize,
        id: u32,
        label_prefix: &'static str,
        eval_fmt: u32,
        width: u32,
        height: u32,
        row_pitch: u32,
        depth: u32,
        post_file: Option<PathBuf>,
        unordered_spec: Option<UnorderedSpecKind>,
    }
    let targets: Vec<EvalTarget> = if snap.is_stream_out {
        vec![EvalTarget {
            idx: 0,
            id: SO_OUTPUT_KEY,
            label_prefix: "so",
            eval_fmt: 0,
            width: 1,
            height: 1,
            row_pitch: 0,
            depth: 1,
            post_file: snap.so_post_file.clone(),
            unordered_spec: None,
        }]
    } else if snap.is_gfx {
        let mut v: Vec<EvalTarget> = snap
            .rtvs
            .iter()
            .enumerate()
            .map(|(i, rtv)| EvalTarget {
                idx: i,
                id: rtv.rtv_idx,
                label_prefix: "rtv",
                eval_fmt: uav_fmt_by_slot
                    .get(&rtv.rtv_idx)
                    .or_else(|| uav_fmt_by_idx.get(&i))
                    .copied()
                    .unwrap_or(rtv.view_fmt),
                width: rtv.width,
                height: rtv.height,
                row_pitch: rtv.row_pitch,
                depth: 1,
                post_file: Some(rtv.post_file.clone()),
                unordered_spec: uav_unord_by_slot
                    .get(&rtv.rtv_idx)
                    .or_else(|| uav_unord_by_idx.get(&i))
                    .cloned(),
            })
            .collect();
        if snap.dsv_is_write_target(ora_info.has_depth_output) {
            if let Some(dsv) = &snap.dsv {
                let d_idx = v.len();
                let default_fmt = dsv_depth_eval_format(dsv.view_fmt, dsv.res_fmt);
                v.push(EvalTarget {
                    idx: d_idx,
                    id: DSV_OUTPUT_KEY,
                    label_prefix: "dsv",
                    eval_fmt: uav_fmt_by_slot
                        .get(&DSV_OUTPUT_KEY)
                        .or_else(|| uav_fmt_by_idx.get(&d_idx))
                        .copied()
                        .unwrap_or(default_fmt),
                    width: dsv.width,
                    height: dsv.height,
                    row_pitch: dsv.row_pitch,
                    depth: 1,
                    post_file: dsv.post_file.clone(),
                    unordered_spec: None,
                });
            }
        }
        for slot in snap.slots.iter().filter(|s| s.is_uav) {
            let u_idx = v.len();
            v.push(EvalTarget {
                idx: u_idx,
                id: slot.heap_slot,
                label_prefix: "slot",
                eval_fmt: uav_fmt_by_slot
                    .get(&slot.heap_slot)
                    .or_else(|| uav_fmt_by_idx.get(&u_idx))
                    .copied()
                    .unwrap_or(slot.view_fmt),
                width: slot.width as u32,
                height: slot.height,
                row_pitch: slot.row_pitch,
                depth: if slot.res_dim == 4 {
                    u32::from(slot.depth_or_array)
                } else {
                    1
                },
                post_file: slot.post_file.clone(),
                unordered_spec: uav_unord_by_slot
                    .get(&slot.heap_slot)
                    .or_else(|| uav_unord_by_idx.get(&u_idx))
                    .cloned(),
            });
        }
        v
    } else {
        snap.slots
            .iter()
            .filter(|s| s.is_uav)
            .enumerate()
            .map(|(uav_idx, slot)| EvalTarget {
                idx: uav_idx,
                id: slot.heap_slot,
                label_prefix: "slot",
                eval_fmt: uav_fmt_by_slot
                    .get(&slot.heap_slot)
                    .or_else(|| uav_fmt_by_idx.get(&uav_idx))
                    .copied()
                    .unwrap_or(slot.view_fmt),
                width: slot.width as u32,
                height: slot.height,
                row_pitch: slot.row_pitch,
                depth: if slot.res_dim == 4 {
                    u32::from(slot.depth_or_array)
                } else {
                    1
                },
                post_file: slot.post_file.clone(),
                unordered_spec: uav_unord_by_slot
                    .get(&slot.heap_slot)
                    .or_else(|| uav_unord_by_idx.get(&uav_idx))
                    .cloned(),
            })
            .collect()
    };

    for &idx in uav_unord_by_idx.keys() {
        if !targets.iter().any(|t| t.idx == idx) {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "invalid_unordered_spec".to_string();
            out.detail = format!(
                "--uav-unordered uav{} does not exist in snapshot (count={})",
                idx,
                targets.len()
            );
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    }
    for &slot in uav_unord_by_slot.keys() {
        if !targets.iter().any(|t| t.id == slot) {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "invalid_unordered_spec".to_string();
            out.detail = format!("--uav-unordered slot {} does not exist in snapshot", slot);
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    }

    // Validate cross-UAV indirect-index permutation target refs & required capture inputs (e.g., pool0 atlas)
    let target_ref_exists = |r: UavTargetRef| -> bool {
        match r {
            UavTargetRef::Idx(i) => targets.iter().any(|t| t.idx == i),
            UavTargetRef::Slot(s) => targets.iter().any(|t| t.id == s),
        }
    };
    for xspec in &cross_perm_specs {
        if let Err((rc, det)) = xspec.check_snapshot_capture_completeness(&snap) {
            out.status = ItemStatus::MissingInput;
            out.reason_code = rc.to_string();
            out.detail = det;
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        if !target_ref_exists(xspec.index_target) {
            out.status = ItemStatus::MissingInput;
            out.reason_code = "invalid_cross_uav_spec".to_string();
            out.detail = format!(
                "--uav-cross-perm '{}' index target {:?} not found in snapshot",
                xspec.group_name, xspec.index_target
            );
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        if let Some((cref, _)) = xspec.counter {
            if !target_ref_exists(cref) {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "invalid_cross_uav_spec".to_string();
                out.detail = format!(
                    "--uav-cross-perm '{}' counter target {:?} not found in snapshot",
                    xspec.group_name, cref
                );
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
        for ps in &xspec.payloads {
            if !target_ref_exists(ps.target) {
                out.status = ItemStatus::MissingInput;
                out.reason_code = "invalid_cross_uav_spec".to_string();
                out.detail = format!(
                    "--uav-cross-perm '{}' payload target {:?} not found in snapshot",
                    xspec.group_name, ps.target
                );
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        }
    }

    // 11. Compute full deterministic BLAKE3 input fingerprint
    match compute_input_fingerprint(
        TOOL_VERSION,
        REPORT_SCHEMA_VERSION,
        exec.backend_tag(),
        &key_hex,
        &oracle_sh,
        &cand_sh,
        vs_sh_opt.as_ref().map(|v| v.dxil.as_slice()),
        gs_dxil_opt.as_deref(),
        Some(&snap),
        &item.uav_unordered,
        &item.uav_cross_perm,
        &item.uav_formats,
        item.oracle_live_post,
        item.unordered_u32,
        item.gfx_depth_func,
        cfg.d3d12_debug,
    ) {
        Ok(fp) => out.input_fingerprint = fp,
        Err(e) => {
            out.status = ItemStatus::Fail;
            out.reason_code = "fingerprint_error".to_string();
            out.detail = format!("{e:#}");
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    }

    // 12. Strict `--rerun-failed-from` reuse gate: ONLY reuse a previous PASS if fingerprint,
    // tool_version, schema_version, and execution_mode ALL match identically!
    if let Some(prev) = prev_records.get(&item.item_id) {
        if prev.status == ItemStatus::Pass {
            if prev.tool_version != TOOL_VERSION {
                out.stale_invalidated = true;
                out.invalidation_reason = "stale_tool_version".to_string();
            } else if prev.schema_version != REPORT_SCHEMA_VERSION {
                out.stale_invalidated = true;
                out.invalidation_reason = "stale_schema_version".to_string();
            } else if prev.execution_mode != exec.expected_execution_mode() {
                out.stale_invalidated = true;
                out.invalidation_reason = "stale_execution_mode".to_string();
            } else if prev.input_fingerprint != out.input_fingerprint {
                out.stale_invalidated = true;
                out.invalidation_reason = "stale_fingerprint_mismatch".to_string();
            } else {
                // Valid, un-stale PASS — preserve previous result without redundant GPU work!
                out.status = ItemStatus::Pass;
                out.reason_code = "reused_valid_pass".to_string();
                out.detail = "reused verified PASS with exact BLAKE3 input_fingerprint match".to_string();
                out.adapter = prev.adapter.clone();
                out.reused_pass = true;
                out.report_path = prev.report_path.clone();
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                // Copy/refresh report in current report_dir if requested and missing
                if let Some(rdir) = cfg.report_dir.as_deref() {
                    let dst = rdir.join(format!("{}.json", sanitize_filename(&out.item_id)));
                    if let Some(src) = &prev.report_path {
                        if src.is_file() && *src != dst {
                            let _ = std::fs::create_dir_all(rdir);
                            if std::fs::copy(src, &dst).is_ok() {
                                out.report_path = Some(dst);
                            }
                        } else if !dst.is_file() {
                            finalize_item_report(&mut out, Some(rdir), explicit_json_out);
                        }
                    } else {
                        finalize_item_report(&mut out, Some(rdir), explicit_json_out);
                    }
                }
                return out;
            }
        }
    }

    // 13. Preflight-only short-circuit -> PENDING_COMPARE (NEVER PASS!)
    if cfg.preflight_only {
        out.status = ItemStatus::PendingCompare;
        out.reason_code = "preflight_only_no_exec".to_string();
        out.detail =
            "preflight passed; behavior comparison not executed (--preflight-only / --backend none)"
                .to_string();
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    }

    // 14. Execute via ReplayExecutor (isolated: runtime error marks THIS item Fail, never aborts batch)
    let exec_res = match exec.execute_item(
        item,
        &snap,
        &oracle_sh,
        &cand_sh,
        vs_sh_opt.as_ref(),
        gs_dxil_opt.as_deref(),
        cfg.bench_iters,
    ) {
        Ok(ReplayExecOutcome::DeferredNoDevice {
            reason_code,
            detail,
        }) => {
            out.status = ItemStatus::PendingCompare;
            out.reason_code = reason_code.to_string();
            out.detail = detail;
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
        Ok(ReplayExecOutcome::Executed(ro)) => ro,
        Err(e) => {
            let msg = format!("{e:#}");
            out.status = ItemStatus::Fail;
            out.reason_code = if msg.contains("D3D12 Debug Layer") {
                "d3d12_debug_error".to_string()
            } else {
                "runtime_replay_error".to_string()
            };
            out.detail = msg;
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        }
    };

    out.adapter = exec_res.adapter_name.clone();
    out.execution_mode = exec_res.execution_mode.clone();
    out.oracle_gpu_ms = exec_res.oracle_gpu_ms;
    out.cand_gpu_ms = exec_res.cand_gpu_ms;

    if let (Some(om), Some(cm)) = (exec_res.oracle_gpu_ms, exec_res.cand_gpu_ms) {
        let delta_pct = if om > 0.0 { (cm - om) / om * 100.0 } else { 0.0 };
        let k12 = &key_hex[..key_hex.len().min(12)];
        println!(
            "[shader_verify] GPU_BENCH key={} wave={} adapter='{}' iters={} | oracle_ms={:.4} cand_ms={:.4} delta={:+.2}%",
            k12, oracle_sh.wave, out.adapter, cfg.bench_iters, om, cm, delta_pct
        );
    }

    // 15. Evaluate every target strictly using §7.4 gates (zero relaxation!)
    let mut live_posts: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
    // 15b. Stream-Out typed vertex readback evaluation (VS & GS shared path)
    if snap.is_stream_out {
        let Some(ref contract) = so_contract_opt else {
            out.status = ItemStatus::Fail;
            out.reason_code = "so_osg1_contract_invalid".to_string();
            out.detail = "missing derived StreamOutContract for Stream-Out snapshot".to_string();
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        };
        let (Some(ob), Some(cb)) = (
            exec_res.oracle_outputs.get(&SO_OUTPUT_KEY),
            exec_res.cand_outputs.get(&SO_OUTPUT_KEY),
        ) else {
            out.status = ItemStatus::Fail;
            out.reason_code = "missing_so_output".to_string();
            out.detail = "executor did not return SO_OUTPUT_KEY readback bytes".to_string();
            out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
            finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
            return out;
        };
        let so_res = match evaluate_stream_out_readback(contract, ob, cb, true, true) {
            Ok(r) => r,
            Err(e) => {
                out.status = ItemStatus::Fail;
                out.reason_code = "so_eval_error".to_string();
                out.detail = format!("{e:#}");
                out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
                finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
                return out;
            }
        };
        let rep = so_res.to_eval_report();
        let reasons_json: Vec<String> = rep
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", json_escape(r)))
            .collect();
        out.uav_json_rows.push(format!(
            "    {{\"heap_slot\": {}, \"domain\": \"{}\", \"passed\": {}, \"mae\": {:.6e}, \"signed_me\": {:.6e}, \"max_abs_err\": {:.6e}, \"dark_smape_p999\": 0.000000, \"dark_smape_max\": 0.000000, \"ulp_p999\": 0, \"ulp_max\": 0, \"ulp_zero_pct\": {:.4}, \"psnr_db\": {:.2}, \"ev4_psnr_db\": 999.00, \"ev6_psnr_db\": 999.00, \"ev4_max_de\": 0.000, \"ev6_max_de\": 0.000, \"nan_inf\": {}, \"preexisting_nan_inf\": {}, \"dark_black_dots\": 0, \"bit_mismatches\": {}, \"live_oracle_sanity\": \"stream_out\", \"fail_reasons\": [{}]}}",
            SO_OUTPUT_KEY,
            json_escape(&rep.domain),
            rep.passed,
            rep.mae,
            rep.signed_me,
            rep.max_abs_err,
            rep.ulp_zero_pct,
            rep.psnr_db,
            rep.nan_inf_count,
            rep.preexisting_nan_inf_count,
            rep.bit_mismatches,
            reasons_json.join(", ")
        ));
        if so_res.missing_input {
            out.status = ItemStatus::MissingInput;
            out.reason_code = so_res.reason_code;
            out.detail = so_res.fail_reasons.join(" | ");
        } else if so_res.passed {
            out.status = ItemStatus::Pass;
            out.reason_code = "ok".to_string();
            out.detail = format!(
                "{} Stream-Out passed: {} vertices ({}B, stride={}B, float_comps={}, int_comps={})",
                so_res.stage,
                so_res.vertices_compared,
                so_res.oracle_filled_bytes,
                so_res.vertex_stride_bytes,
                so_res.float_components_compared,
                so_res.int_components_compared
            );
        } else {
            out.status = ItemStatus::Fail;
            out.reason_code = so_res.reason_code;
            out.failing_targets.push("so=0".to_string());
            out.detail = so_res.fail_reasons.join(" | ");
        }
        out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
        finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
        return out;
    }

    for t in &targets {
        if let Some(post_p) = &t.post_file {
            if let Ok(bytes) = std::fs::read(post_p) {
                live_posts.insert(t.id, bytes);
            }
        }
    }

    let resolve_ref_id = |r: UavTargetRef| -> Result<u32> {
        match r {
            UavTargetRef::Idx(i) => targets
                .iter()
                .find(|t| t.idx == i)
                .map(|t| t.id)
                .ok_or_else(|| anyhow!("counter ref uav{} not found in snapshot", i)),
            UavTargetRef::Slot(s) => targets
                .iter()
                .find(|t| t.id == s)
                .map(|t| t.id)
                .ok_or_else(|| anyhow!("counter ref slot {} not found in snapshot", s)),
        }
    };

    let resolve_mode = |t: &EvalTarget,
                        a_map: &BTreeMap<u32, Vec<u8>>,
                        b_map: &BTreeMap<u32, Vec<u8>>|
     -> Result<UnorderedMode> {
        if let Some(spec) = &t.unordered_spec {
            match *spec {
                UnorderedSpecKind::SortedMultiset { stride } => {
                    Ok(UnorderedMode::SortedMultiset { stride })
                }
                UnorderedSpecKind::CounterBounded {
                    stride,
                    counter_ref,
                    counter_byte_off,
                    base_byte_offset,
                } => {
                    let cid = resolve_ref_id(counter_ref)?;
                    let abuf = a_map
                        .get(&cid)
                        .ok_or_else(|| anyhow!("counter UAV id={} missing from oracle map", cid))?;
                    let bbuf = b_map
                        .get(&cid)
                        .ok_or_else(|| anyhow!("counter UAV id={} missing from cand map", cid))?;
                    let oracle_count = read_u32_at(abuf, counter_byte_off, "oracle")?;
                    let cand_count = read_u32_at(bbuf, counter_byte_off, "cand")?;
                    Ok(UnorderedMode::CounterBounded {
                        stride,
                        oracle_count,
                        cand_count,
                        base_byte_offset,
                    })
                }
                UnorderedSpecKind::BucketedMultiset {
                    stride,
                    bucket_elems,
                } => Ok(UnorderedMode::BucketedMultiset {
                    stride,
                    bucket_elems,
                }),
                UnorderedSpecKind::GroupPrefixAlloc {
                    group_elems,
                    counter_ref,
                    counter_byte_off,
                } => {
                    let cid = resolve_ref_id(counter_ref)?;
                    let abuf = a_map
                        .get(&cid)
                        .ok_or_else(|| anyhow!("counter UAV id={} missing from oracle map", cid))?;
                    let bbuf = b_map
                        .get(&cid)
                        .ok_or_else(|| anyhow!("counter UAV id={} missing from cand map", cid))?;
                    let oracle_total = read_u32_at(abuf, counter_byte_off, "oracle")?;
                    let cand_total = read_u32_at(bbuf, counter_byte_off, "cand")?;
                    Ok(UnorderedMode::GroupPrefixAlloc {
                        group_elems,
                        oracle_total,
                        cand_total,
                    })
                }
            }
        } else if item.unordered_u32
            && matches!(
                crate::metrics::classify_dxgi_format(t.eval_fmt),
                crate::metrics::MetricDomain::IntegerBits
            )
        {
            Ok(UnorderedMode::SortedMultiset { stride: 4 })
        } else {
            Ok(UnorderedMode::Ordered)
        }
    };

    let mut evaluated_count = 0usize;
    let mut all_targets_pass = true;
    let mut all_fail_notes = Vec::new();
    let mut cross_missing_input = false;
    let mut cross_covered_ids: BTreeSet<u32> = BTreeSet::new();

    // 15a. Evaluate cross-UAV indirect-index permutation groups jointly BEFORE per-UAV checks
    // (member index + linked payload UAVs are verified together as a bijection, NEVER independently sorted!)
    let resolve_target = |r: UavTargetRef| -> Result<&EvalTarget> {
        match r {
            UavTargetRef::Idx(i) => targets
                .iter()
                .find(|t| t.idx == i)
                .ok_or_else(|| anyhow!("cross-UAV ref uav{} not found in snapshot", i)),
            UavTargetRef::Slot(s) => targets
                .iter()
                .find(|t| t.id == s)
                .ok_or_else(|| anyhow!("cross-UAV ref slot {} not found in snapshot", s)),
        }
    };
    for xspec in &cross_perm_specs {
        let idx_t = match resolve_target(xspec.index_target) {
            Ok(t) => t,
            Err(e) => {
                all_targets_pass = false;
                all_fail_notes.push(format!("cross_uav {}: {e:#}", xspec.group_name));
                continue;
            }
        };
        cross_covered_ids.insert(idx_t.id);
        let mut payload_targets = Vec::with_capacity(xspec.payloads.len());
        let mut resolve_ok = true;
        for ps in &xspec.payloads {
            match resolve_target(ps.target) {
                Ok(pt) => {
                    cross_covered_ids.insert(pt.id);
                    payload_targets.push((ps, pt));
                }
                Err(e) => {
                    all_targets_pass = false;
                    all_fail_notes.push(format!("cross_uav {}: {e:#}", xspec.group_name));
                    resolve_ok = false;
                    break;
                }
            }
        }
        if !resolve_ok {
            continue;
        }
        let (Some(idx_ora), Some(idx_cand)) = (
            exec_res.oracle_outputs.get(&idx_t.id),
            exec_res.cand_outputs.get(&idx_t.id),
        ) else {
            all_targets_pass = false;
            out.failing_targets.push(format!("cross_uav={}", xspec.group_name));
            all_fail_notes.push(format!(
                "cross_uav {}: missing index output for {}={}",
                xspec.group_name, idx_t.label_prefix, idx_t.id
            ));
            continue;
        };
        let counter_vals = if let Some((cref, coff)) = xspec.counter {
            let ct = match resolve_target(cref) {
                Ok(t) => t,
                Err(e) => {
                    all_targets_pass = false;
                    all_fail_notes.push(format!("cross_uav {}: {e:#}", xspec.group_name));
                    continue;
                }
            };
            let (Some(cob), Some(ccb)) = (
                exec_res.oracle_outputs.get(&ct.id),
                exec_res.cand_outputs.get(&ct.id),
            ) else {
                all_targets_pass = false;
                all_fail_notes.push(format!(
                    "cross_uav {}: missing counter output for {}={}",
                    xspec.group_name, ct.label_prefix, ct.id
                ));
                continue;
            };
            match (
                read_u32_at(cob, coff, "oracle_cross_cnt"),
                read_u32_at(ccb, coff, "cand_cross_cnt"),
            ) {
                (Ok(vo), Ok(vc)) => Some((vo as u32, vc as u32)),
                (Err(e), _) | (_, Err(e)) => {
                    all_targets_pass = false;
                    all_fail_notes.push(format!("cross_uav {}: {e:#}", xspec.group_name));
                    continue;
                }
            }
        } else {
            None
        };

        let idx_elem_bytes = dxgi_format_bpp(idx_t.eval_fmt).clamp(2, 4);
        let idx_view = IndexTableView {
            label: format!("{}={}", idx_t.label_prefix, idx_t.id),
            oracle: idx_ora,
            cand: idx_cand,
            width: idx_t.width,
            height: idx_t.height,
            row_pitch: idx_t.row_pitch,
            elem_bytes: idx_elem_bytes,
        };
        let mut pviews = Vec::with_capacity(payload_targets.len());
        let mut missing_pbuf = false;
        for (ps, pt) in &payload_targets {
            let (Some(pob), Some(pcb)) = (
                exec_res.oracle_outputs.get(&pt.id),
                exec_res.cand_outputs.get(&pt.id),
            ) else {
                all_targets_pass = false;
                out.failing_targets.push(format!("{}={}", pt.label_prefix, pt.id));
                all_fail_notes.push(format!(
                    "cross_uav {}: missing payload output for {}={}",
                    xspec.group_name, pt.label_prefix, pt.id
                ));
                missing_pbuf = true;
                break;
            };
            pviews.push(LinkedPayloadView {
                label: format!("{}={}", pt.label_prefix, pt.id),
                oracle: pob,
                cand: pcb,
                width: pt.width,
                height: pt.height,
                row_pitch: pt.row_pitch,
                bpp: dxgi_format_bpp(ps.eval_fmt.unwrap_or(pt.eval_fmt)),
                layout: ps.layout.clone(),
                eval_fmt: ps.eval_fmt,
            });
        }
        if missing_pbuf {
            continue;
        }
        evaluated_count += 1 + payload_targets.len();
        let xres = match evaluate_cross_uav_permutation(xspec, &idx_view, counter_vals, &pviews) {
            Ok(r) => r,
            Err(e) => {
                all_targets_pass = false;
                out.failing_targets.push(format!("cross_uav={}", xspec.group_name));
                all_fail_notes.push(format!("cross_uav {}: {e:#}", xspec.group_name));
                continue;
            }
        };
        if xres.missing_input {
            cross_missing_input = true;
            all_targets_pass = false;
            out.failing_targets.push(format!("cross_uav={}", xspec.group_name));
            all_fail_notes.push(format!(
                "cross_uav {}: {}",
                xspec.group_name,
                xres.fail_reasons.join("; ")
            ));
        } else if !xres.passed {
            all_targets_pass = false;
            out.failing_targets.push(format!("cross_uav={}", xspec.group_name));
            all_fail_notes.push(format!(
                "cross_uav {} ({}): {}",
                xspec.group_name,
                xres.reason_code,
                xres.fail_reasons.join("; ")
            ));
        }
        let rep = xres.to_eval_report(&format!("idx={}+{}payloads", idx_t.id, payload_targets.len()));
        let reasons_json: Vec<String> = rep
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", json_escape(r)))
            .collect();
        out.uav_json_rows.push(format!(
            "    {{\"heap_slot\": {}, \"domain\": \"{}\", \"passed\": {}, \"mae\": {:.6e}, \"signed_me\": 0.000000e0, \"max_abs_err\": {:.6e}, \"dark_smape_p999\": 0.000000, \"dark_smape_max\": 0.000000, \"ulp_p999\": 0, \"ulp_max\": {}, \"ulp_zero_pct\": {:.4}, \"psnr_db\": {:.2}, \"ev4_psnr_db\": {:.2}, \"ev6_psnr_db\": {:.2}, \"ev4_max_de\": 0.000, \"ev6_max_de\": 0.000, \"nan_inf\": 0, \"preexisting_nan_inf\": 0, \"dark_black_dots\": 0, \"bit_mismatches\": {}, \"live_oracle_sanity\": \"cross_uav_joint\", \"fail_reasons\": [{}]}}",
            idx_t.id,
            json_escape(&rep.domain),
            rep.passed,
            rep.mae,
            rep.max_abs_err,
            rep.ulp_max,
            rep.ulp_zero_pct,
            rep.psnr_db,
            rep.ev4_psnr_db,
            rep.ev6_psnr_db,
            rep.bit_mismatches,
            reasons_json.join(", ")
        ));
    }

    for t in &targets {
        if cross_covered_ids.contains(&t.id) {
            continue;
        }
        let Some(ob) = exec_res.oracle_outputs.get(&t.id) else {
            all_targets_pass = false;
            out.failing_targets.push(format!("{}={}", t.label_prefix, t.id));
            all_fail_notes.push(format!("missing oracle output for {}={}", t.label_prefix, t.id));
            continue;
        };
        let Some(cb) = exec_res.cand_outputs.get(&t.id) else {
            all_targets_pass = false;
            out.failing_targets.push(format!("{}={}", t.label_prefix, t.id));
            all_fail_notes.push(format!("missing candidate output for {}={}", t.label_prefix, t.id));
            continue;
        };
        evaluated_count += 1;

        let mut live_sanity_note = String::from("n/a");
        if let Some(live_post) = live_posts.get(&t.id) {
            if live_post.len() == ob.len() {
                if let Ok(sanity_mode) = resolve_mode(t, &live_posts, &exec_res.oracle_outputs) {
                    if let Ok((srep, _)) = evaluate_uav_slice_with_mode(
                        live_post,
                        ob,
                        t.eval_fmt,
                        t.width,
                        t.height,
                        t.row_pitch,
                        t.depth,
                        &sanity_mode,
                    ) {
                        live_sanity_note = format!(
                            "pass={} mae={:.3e} max_abs={:.3e}",
                            srep.passed, srep.mae, srep.max_abs_err
                        );
                    }
                }
            }
        }

        let eval_mode = match resolve_mode(t, &exec_res.oracle_outputs, &exec_res.cand_outputs) {
            Ok(m) => m,
            Err(e) => {
                all_targets_pass = false;
                out.failing_targets.push(format!("{}={}", t.label_prefix, t.id));
                all_fail_notes.push(format!("{}={}: {e:#}", t.label_prefix, t.id));
                continue;
            }
        };
        let (rep, imgs) = match evaluate_uav_slice_with_mode(
            ob,
            cb,
            t.eval_fmt,
            t.width,
            t.height,
            t.row_pitch,
            t.depth,
            &eval_mode,
        ) {
            Ok(r) => r,
            Err(e) => {
                all_targets_pass = false;
                out.failing_targets.push(format!("{}={}", t.label_prefix, t.id));
                all_fail_notes.push(format!("{}={}: {e:#}", t.label_prefix, t.id));
                continue;
            }
        };

        if !rep.passed {
            all_targets_pass = false;
            out.failing_targets.push(format!("{}={}", t.label_prefix, t.id));
            all_fail_notes.push(format!(
                "{}={}: {}",
                t.label_prefix,
                t.id,
                rep.fail_reasons.join("; ")
            ));
        }

        if let (Some(od), Some(im)) = (&item.out_dir, &imgs) {
            let amp_p = od.join(format!("{}_{}_diff_amp.png", t.label_prefix, t.id));
            let ev4_p = od.join(format!("{}_{}_ev4_diff.png", t.label_prefix, t.id));
            let _ = write_rgb8_png(&amp_p, im.width, im.height, &im.amp_diff_rgb);
            let _ = write_rgb8_png(&ev4_p, im.width, im.height, &im.ev4_diff_rgb);
        }

        let k12 = &key_hex[..key_hex.len().min(12)];
        println!(
            "[shader_verify] key={} wave={} backend={}({}) {}={} {} => {} | MAE={:.3e} |ME|={:.3e} max_abs={:.3e} smape99.9={:.4}% ulp99.9={} ulp_max={} ev4_psnr={:.2}dB ev6_psnr={:.2}dB de4={:.2} nan={} pre_nan={} black={} | live_oracle_sanity=({})",
            k12,
            oracle_sh.wave,
            cfg.backend_tag,
            out.adapter,
            if t.label_prefix == "rtv" {
                "rtv_idx"
            } else if t.label_prefix == "dsv" {
                "dsv_target"
            } else {
                "uav_slot"
            },
            t.id,
            rep.domain,
            if rep.passed { "PASS" } else { "FAIL" },
            rep.mae,
            rep.signed_me.abs(),
            rep.max_abs_err,
            rep.dark_smape_p999 * 100.0,
            rep.ulp_p999,
            rep.ulp_max,
            rep.ev4_psnr_db,
            rep.ev6_psnr_db,
            rep.ev4_max_de,
            rep.nan_inf_count,
            rep.preexisting_nan_inf_count,
            rep.dark_black_dots,
            live_sanity_note
        );
        if !rep.fail_reasons.is_empty() {
            println!("  FAIL REASONS: {}", rep.fail_reasons.join("; "));
            if item.dump_top_diffs > 0 {
                for d in rep.top_diffs.iter().take(item.dump_top_diffs) {
                    println!("    DIFF ({},{},{}) {}", d.x, d.y, d.z, d.detail);
                }
            }
        }
        let reasons_json: Vec<String> = rep
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", json_escape(r)))
            .collect();
        out.uav_json_rows.push(format!(
            "    {{\"heap_slot\": {}, \"domain\": \"{}\", \"passed\": {}, \"mae\": {:.6e}, \"signed_me\": {:.6e}, \"max_abs_err\": {:.6e}, \"dark_smape_p999\": {:.6}, \"dark_smape_max\": {:.6}, \"ulp_p999\": {}, \"ulp_max\": {}, \"ulp_zero_pct\": {:.4}, \"psnr_db\": {:.2}, \"ev4_psnr_db\": {:.2}, \"ev6_psnr_db\": {:.2}, \"ev4_max_de\": {:.3}, \"ev6_max_de\": {:.3}, \"nan_inf\": {}, \"preexisting_nan_inf\": {}, \"dark_black_dots\": {}, \"bit_mismatches\": {}, \"live_oracle_sanity\": \"{}\", \"fail_reasons\": [{}]}}",
            t.id,
            json_escape(&rep.domain),
            rep.passed,
            rep.mae,
            rep.signed_me,
            rep.max_abs_err,
            rep.dark_smape_p999,
            rep.dark_smape_max,
            rep.ulp_p999,
            rep.ulp_max,
            rep.ulp_zero_pct,
            rep.psnr_db,
            rep.ev4_psnr_db,
            rep.ev6_psnr_db,
            rep.ev4_max_de,
            rep.ev6_max_de,
            rep.nan_inf_count,
            rep.preexisting_nan_inf_count,
            rep.dark_black_dots,
            rep.bit_mismatches,
            json_escape(&live_sanity_note),
            reasons_json.join(", ")
        ));
    }

    if cross_missing_input {
        out.status = ItemStatus::MissingInput;
        out.reason_code = "missing_cross_uav_input".to_string();
        out.detail = all_fail_notes.join(" | ");
    } else if evaluated_count == 0 {
        out.status = ItemStatus::Fail;
        out.reason_code = "zero_targets_evaluated".to_string();
        out.detail = "0 output targets were evaluated (cannot mark PASS)".to_string();
    } else if all_targets_pass {
        out.status = ItemStatus::Pass;
        out.reason_code = "ok".to_string();
        out.detail = format!("all {} target(s) passed strict §7.4 gates", evaluated_count);
    } else {
        out.status = ItemStatus::Fail;
        out.reason_code = "metric_mismatch".to_string();
        out.detail = all_fail_notes.join(" | ");
    }

    out.duration_ms = t0.elapsed().as_secs_f64() * 1000.0;
    finalize_item_report(&mut out, cfg.report_dir.as_deref(), explicit_json_out);
    out
}

/// Runs a full batch of items with per-item failure isolation and deterministic summary output.
pub fn run_batch(
    items: &[BatchItemSpec],
    cfg: &BatchRunConfig,
    exec: &mut dyn ReplayExecutor,
) -> Result<BatchSummary> {
    let t0 = Instant::now();
    let prev_records = if let Some(prev_path) = &cfg.rerun_failed_from {
        load_prev_batch_records(prev_path)?
    } else {
        BTreeMap::new()
    };

    if let Some(rdir) = &cfg.report_dir {
        std::fs::create_dir_all(rdir)?;
    }

    let mut outcomes = Vec::with_capacity(items.len());
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut missing_input = 0usize;
    let mut unsupported_stage = 0usize;
    let mut unsupported_capability = 0usize;
    let mut pending_compare = 0usize;
    let mut reused_passes = 0usize;
    let mut stale_invalidated = 0usize;

    for item in items {
        let out = run_single_item(item, cfg, exec, &prev_records, None);
        match out.status {
            ItemStatus::Pass => passed += 1,
            ItemStatus::Fail => failed += 1,
            ItemStatus::MissingInput => missing_input += 1,
            ItemStatus::UnsupportedStage => unsupported_stage += 1,
            ItemStatus::UnsupportedCapability => unsupported_capability += 1,
            ItemStatus::PendingCompare => pending_compare += 1,
        }
        if out.reused_pass {
            reused_passes += 1;
        }
        if out.stale_invalidated {
            stale_invalidated += 1;
        }
        outcomes.push(out);
    }

    let mut summary = BatchSummary {
        tool_version: TOOL_VERSION.to_string(),
        schema_version: REPORT_SCHEMA_VERSION,
        backend: cfg.backend_tag.clone(),
        execution_mode: exec.expected_execution_mode().to_string(),
        total: items.len(),
        passed,
        failed,
        missing_input,
        unsupported_stage,
        unsupported_capability,
        pending_compare,
        reused_passes,
        stale_invalidated,
        exit_code: EXIT_FAIL,
        duration_ms: t0.elapsed().as_secs_f64() * 1000.0,
        items: outcomes,
    };
    summary.exit_code = summary.compute_exit_code();
    Ok(summary)
}
