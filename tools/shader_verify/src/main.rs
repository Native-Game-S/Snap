mod batch;
mod cross_uav;
mod mesh_contract;
mod metrics;
mod ms_replay_plan;
mod png_out;
mod pool0_input;
mod preflight;
mod replay;
mod snapshot;
mod stream_out;
mod water_edge_partition;

use anyhow::{Result, bail};
use clap::Parser;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::batch::{
    BatchItemSpec, BatchRunConfig, EXIT_ALL_PASS, EXIT_FAIL, EXIT_MISSING_INPUT,
    EXIT_PENDING_COMPARE, EXIT_UNSUPPORTED, ItemStatus, LazyD3d12Executor, NoDeviceExecutor,
    REPORT_SCHEMA_VERSION, ReplayExecutor, TOOL_VERSION, parse_batch_tsv, run_batch,
    run_single_item,
};
use crate::replay::BackendKind;

#[cfg(not(test))]
mod agility_sdk_exports {
    #[repr(transparent)]
    pub struct AgilitySdkPath(*const u8);
    unsafe impl Sync for AgilitySdkPath {}

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKVersion: u32 = 621;

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKPath: AgilitySdkPath = AgilitySdkPath(c"..\\d3d12\\".as_ptr().cast());

    #[unsafe(link_section = ".drectve")]
    #[used]
    static D3D12_AGILITY_EXPORTS: [u8; 56] =
        *b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";
}

#[derive(Parser)]
#[command(
    name = "shader_verify",
    version = TOOL_VERSION,
    about = "Offline D3D12 WARP/HW shader equivalence verifier (§7.4 layered precision gates + batch failure isolation)"
)]
struct Cli {
    /// Captured 3D snapshot directory (containing manifest.txt + slot_*.bin)
    #[arg(long)]
    snapshot: Option<PathBuf>,

    /// Oracle G6DX v2 pack (shaders.w{64,32}.dxil.pak); also serves as batch default
    #[arg(long)]
    oracle_pak: Option<PathBuf>,

    /// Optional standalone Oracle DXIL file (alternative to --oracle-pak + --key)
    #[arg(long)]
    oracle_dxil: Option<PathBuf>,

    /// Run built-in WARP + D3D12 Debug Layer Enhanced Barriers capture/readback self-test and exit
    #[arg(long, default_value_t = false)]
    self_test_barriers: bool,

    /// Print tool version, schema version, supported stages, exit code table, and exit 0
    #[arg(long, default_value_t = false)]
    print_tool_info: bool,

    /// Candidate clean-room G6DX v2 pack (shaders.w{64,32}.src.pak); also serves as batch default
    #[arg(long)]
    src_pak: Option<PathBuf>,

    /// Optional standalone candidate DXIL file (inherits root_srvs/samplers from oracle)
    #[arg(long)]
    candidate_dxil: Option<PathBuf>,

    /// Optional standalone Vertex Shader DXIL for offline VS.OSG1 -> PS/GS.ISG1 linkage validation
    #[arg(long)]
    vs_dxil: Option<PathBuf>,

    /// Optional standalone Pixel Shader DXIL for offline MS.OSG1/PSG1 -> PS.ISG1 linkage validation
    #[arg(long)]
    ps_dxil: Option<PathBuf>,

    /// Override 32-hex shader key (defaults to snapshot manifest key)
    #[arg(long)]
    key: Option<String>,

    /// Backend: warp, hw, or none (offline preflight only; runnable items become PENDING_COMPARE)
    #[arg(long, default_value = "warp")]
    backend: String,

    /// Run offline preflight checks only (never initializes WARP/HW; runnable items become PENDING_COMPARE)
    #[arg(long, default_value_t = false)]
    preflight_only: bool,

    /// On --backend hw, degrade runnable items to PENDING_COMPARE (exit 4) when no matching HW adapter is present
    #[arg(long, default_value_t = false)]
    allow_no_device_defer: bool,

    /// Batch manifest TSV path for multi-item isolated verification
    #[arg(long)]
    batch: Option<PathBuf>,

    /// Output batch summary JSON path (used with --batch)
    #[arg(long)]
    batch_out: Option<PathBuf>,

    /// Output directory for per-item isolated JSON reports (used with --batch)
    #[arg(long)]
    report_dir: Option<PathBuf>,

    /// Previous batch_summary.json: reuse ONLY valid PASS items whose BLAKE3 input_fingerprint,
    /// tool_version, schema_version, and execution_mode all match identically; re-run all others
    #[arg(long)]
    rerun_failed_from: Option<PathBuf>,

    /// Optional hardware adapter substring filter (e.g. "9070" or "Radeon")
    #[arg(long)]
    adapter_substr: Option<String>,

    /// Optional hardware PCI device ID filter in hex (e.g. "7550" for RX 9070 or "13c0" for RDNA2)
    #[arg(long)]
    adapter_device_id: Option<String>,

    /// Use captured live hardware Oracle post_file instead of replaying Oracle DXIL
    /// (needed only on WARP when Oracle DXIL declares WaveSize > 4 while Candidate is wave-agnostic)
    #[arg(long, default_value_t = false)]
    oracle_live_post: bool,

    /// Output directory for diff PNGs (amplified + EV+4 sRGB diff)
    #[arg(long)]
    out_dir: Option<PathBuf>,

    /// Output JSON report path (single-shot mode)
    #[arg(long)]
    json_out: Option<PathBuf>,

    /// Enable D3D12 Debug Layer and fail if any CORRUPTION/ERROR messages occur
    #[arg(long, default_value_t = false)]
    d3d12_debug: bool,

    /// Treat integer UAV buffers as unordered u32 sets (sort before compare)
    #[arg(long, default_value_t = false)]
    unordered_u32: bool,

    /// Per-UAV unordered atomic-append sorted-set comparator (affects ONLY named UAVs; all others stay strictly ordered).
    /// Forms:
    ///   uavN=u32 | uavN=u64 | uavN=u32x2 | uavN=u32x3 | uavN=u32x4 | uavN=stride:B | SLOT=stride:B
    ///   uavN=stride:B@cnt:uavM+BYTE_OFF[@base:BASE_OFF]
    ///   uavN=stride:B@bucket_elems:E
    ///   uavN=group_prefix:G@cnt:uavM+BYTE_OFF
    #[arg(long = "uav-unordered")]
    uav_unordered: Vec<String>,

    /// Cross-UAV indirect-index permutation equivalence group (jointly validates index UAV + linked payload UAVs).
    /// Example (`b690`/`ee48`):
    ///   idx=uav5,id_base=256,cnt=uav0+0,payload=uav3:atlas2d:4x8,payload=uav4:atlas2d:4x8,require_pool0=1
    #[arg(long = "uav-cross-perm")]
    uav_cross_perm: Vec<String>,

    /// Standalone pure-CPU cross-UAV indirect-index fixture verifier manifest (`G6CROSSUAV1`)
    #[arg(long = "verify-cross-uav")]
    verify_cross_uav: Option<PathBuf>,

    /// Standalone pure-CPU VS/GS Stream-Out fixture verifier manifest (`G6STREAMOUT1`)
    #[arg(long = "verify-stream-out")]
    verify_stream_out: Option<PathBuf>,

    /// Standalone pure-CPU Mesh Shader meshlet output fixture verifier manifest (`G6MESHFIX1`)
    #[arg(long = "verify-mesh-fixture")]
    verify_mesh_fixture: Option<PathBuf>,

    /// Standalone pure-CPU MS + PS offline replay boundary validator & D3D12 DispatchMesh command planner (`G6MSPLAN1`)
    #[arg(long = "plan-ms-replay")]
    plan_ms_replay: Option<PathBuf>,

    /// Opt-in (default-OFF) standalone pure-CPU water edge tile partition & dual-ref verifier (`G6WATEREDGE1`),
    /// exclusively scoped to `24126c14dc7619b082ef571296038890`
    #[arg(long = "verify-water-edge-partition")]
    verify_water_edge_partition: Option<PathBuf>,

    /// Print top-N mismatched coordinates/values for failing UAVs
    #[arg(long, default_value_t = 0)]
    dump_top_diffs: usize,

    /// Override evaluation DXGI_FORMAT for packed-float UAVs (e.g. `uav4=67` for R9G9B9E5 stored in R32_UINT)
    #[arg(long = "uav-format")]
    uav_formats: Vec<String>,

    /// Optional GPU timestamp benchmark iterations (median ms of Oracle vs Candidate after warmup)
    #[arg(long, default_value_t = 0)]
    bench_iters: u32,

    /// Optional GFX PSO DepthFunc override (1=NEVER, 2=LESS, 3=EQUAL, 4=LEQUAL, 5=GREATER, 6=NEQUAL, 7=GEQUAL, 8=ALWAYS)
    #[arg(long)]
    gfx_depth_func: Option<u32>,
}

fn build_executor(cli: &Cli) -> Result<(Box<dyn ReplayExecutor>, String, bool)> {
    let backend_lower = cli.backend.to_ascii_lowercase();
    let preflight_only = cli.preflight_only || backend_lower == "none" || backend_lower == "offline";
    if preflight_only {
        let tag = match backend_lower.as_str() {
            "warp" => "warp".to_string(),
            "hw" | "hardware" => "hw".to_string(),
            "none" | "offline" => "none".to_string(),
            other => bail!("invalid --backend {:?} (expected warp|hw|none)", other),
        };
        return Ok((
            Box::new(NoDeviceExecutor {
                backend_tag: tag.clone(),
            }),
            tag,
            true,
        ));
    }

    let (kind, tag) = match backend_lower.as_str() {
        "warp" => (BackendKind::Warp, "warp".to_string()),
        "hw" | "hardware" => (BackendKind::Hardware, "hw".to_string()),
        other => bail!("invalid --backend {:?} (expected warp|hw|none)", other),
    };
    let dev_id = cli
        .adapter_device_id
        .as_deref()
        .map(|s| {
            let clean = s.trim().trim_start_matches("0x").trim_start_matches("0X");
            u32::from_str_radix(clean, 16)
        })
        .transpose()?;
    Ok((
        Box::new(LazyD3d12Executor::new(
            kind,
            tag.clone(),
            cli.adapter_substr.clone(),
            dev_id,
            cli.d3d12_debug,
            cli.allow_no_device_defer,
        )),
        tag,
        false,
    ))
}

fn status_to_single_exit(status: ItemStatus) -> i32 {
    match status {
        ItemStatus::Pass => EXIT_ALL_PASS,
        ItemStatus::Fail => EXIT_FAIL,
        ItemStatus::MissingInput => EXIT_MISSING_INPUT,
        ItemStatus::UnsupportedStage | ItemStatus::UnsupportedCapability => EXIT_UNSUPPORTED,
        ItemStatus::PendingCompare => EXIT_PENDING_COMPARE,
    }
}

fn run_cli(cli: Cli) -> Result<i32> {
    if cli.print_tool_info {
        println!(
            "{{\"tool_version\":\"{}\",\"schema_version\":{},\"supported_replay_stages\":[\"CS\",\"PS(>=1 RTV)\",\"PS(0 RTV: DSV-only/UAV-only)\",\"VS(Stream-Out)\",\"GS(Stream-Out)\"],\"offline_contract_and_fixture_verifiers\":[\"cross_uav_indirect_perm\",\"selective_pool0_receiver\",\"stream_out_readback\",\"mesh_shader_contract_and_fixture\",\"ms_replay_plan_boundary\",\"water_edge_partition_diff\"],\"unsupported_replay_stages\":[\"MS(live DispatchMesh)\",\"HS\",\"DS\",\"AS\"],\"exit_codes\":{{\"all_pass\":{},\"fail\":{},\"missing_input\":{},\"unsupported\":{},\"pending_compare\":{}}}}}",
            TOOL_VERSION,
            REPORT_SCHEMA_VERSION,
            EXIT_ALL_PASS,
            EXIT_FAIL,
            EXIT_MISSING_INPUT,
            EXIT_UNSUPPORTED,
            EXIT_PENDING_COMPARE
        );
        return Ok(EXIT_ALL_PASS);
    }

    if cli.self_test_barriers {
        crate::replay::run_warp_debug_barrier_selftest()?;
        println!("[shader_verify] SELF_TEST_BARRIERS: PASS (WARP + D3D12 Debug Layer, 0 errors, non-zero readback verified)");
        return Ok(EXIT_ALL_PASS);
    }

    if let Some(xmanifest) = &cli.verify_cross_uav {
        let xres = crate::cross_uav::run_standalone_cross_uav_manifest(xmanifest)?;
        if let Some(jp) = &cli.json_out {
            if let Some(parent) = jp.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(jp, xres.to_json())?;
        }
        let status = if xres.missing_input {
            "MISSING_INPUT"
        } else if xres.passed {
            "PASS"
        } else {
            "FAIL"
        };
        println!(
            "[shader_verify] CROSS_UAV_VERIFY group={} status={} reason={} | tiles={} inline={} alloc={}/{} permuted={} oob={} dup={} dangling={} missing_tile={} payload_tile_mm={} payload_byte_mm={} tail_mm={}",
            xres.group_name,
            status,
            xres.reason_code,
            xres.logical_tiles_total,
            xres.inline_tiles,
            xres.allocated_tiles_oracle,
            xres.allocated_tiles_cand,
            xres.permuted_tiles,
            xres.oob_indices,
            xres.duplicate_ids,
            xres.dangling_ids,
            xres.missing_tile_allocations,
            xres.payload_tile_mismatches,
            xres.payload_byte_mismatches,
            xres.untouched_tail_mismatches
        );
        for r in &xres.fail_reasons {
            eprintln!("  DETAIL: {r}");
        }
        if cli.dump_top_diffs > 0 {
            for d in xres.top_diffs.iter().take(cli.dump_top_diffs) {
                eprintln!("  DIFF ({},{},{}) {}", d.x, d.y, d.z, d.detail);
            }
        }
        return Ok(if xres.missing_input {
            EXIT_MISSING_INPUT
        } else if xres.passed {
            EXIT_ALL_PASS
        } else {
            EXIT_FAIL
        });
    }

    if let Some(so_manifest) = &cli.verify_stream_out {
        let sres = crate::stream_out::run_standalone_stream_out_manifest(so_manifest)?;
        if let Some(jp) = &cli.json_out {
            if let Some(parent) = jp.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(jp, sres.to_json())?;
        }
        let status = if sres.missing_input {
            "MISSING_INPUT"
        } else if sres.passed {
            "PASS"
        } else {
            "FAIL"
        };
        println!(
            "[shader_verify] STREAM_OUT_VERIFY stage={} status={} reason={} | stride={}B filled={}/{} verts={} f_comps={} i_comps={} int_mm={} nan={} mae={:.3e} max_abs={:.3e} tail_mm={}",
            sres.stage,
            status,
            sres.reason_code,
            sres.vertex_stride_bytes,
            sres.oracle_filled_bytes,
            sres.cand_filled_bytes,
            sres.vertices_compared,
            sres.float_components_compared,
            sres.int_components_compared,
            sres.int_bit_mismatches,
            sres.nan_inf_count,
            sres.mae,
            sres.max_abs_err,
            sres.untouched_tail_mismatches
        );
        for r in &sres.fail_reasons {
            eprintln!("  DETAIL: {r}");
        }
        if cli.dump_top_diffs > 0 {
            for d in sres.top_diffs.iter().take(cli.dump_top_diffs) {
                eprintln!("  DIFF ({},{},{}) {}", d.x, d.y, d.z, d.detail);
            }
        }
        return Ok(if sres.missing_input {
            EXIT_MISSING_INPUT
        } else if sres.passed {
            EXIT_ALL_PASS
        } else {
            EXIT_FAIL
        });
    }

    if let Some(m_manifest) = &cli.verify_mesh_fixture {
        let mres = crate::mesh_contract::run_standalone_mesh_fixture_manifest(m_manifest)?;
        if let Some(jp) = &cli.json_out {
            if let Some(parent) = jp.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(jp, mres.to_json()?)?;
        }
        let status = if mres.missing_input {
            "MISSING_INPUT"
        } else if mres.passed {
            "PASS"
        } else {
            "FAIL"
        };
        println!(
            "[shader_verify] MESH_FIXTURE_VERIFY fixture={} status={} reason={} | topo={} verts={}/{} prims={}/{} alive={} culled={} oob={} cull_mm={} topo_mm={} int_mm={} nan={} mae={:.3e} max_abs={:.3e}",
            mres.fixture_name,
            status,
            mres.reason_code,
            mres.topology,
            mres.oracle_verts,
            mres.cand_verts,
            mres.oracle_prims,
            mres.cand_prims,
            mres.alive_prims,
            mres.culled_prims,
            mres.oob_prim_indices,
            mres.cull_mask_mismatches,
            mres.topology_mismatches,
            mres.int_bit_mismatches,
            mres.nan_inf_count,
            mres.mae,
            mres.max_abs_err
        );
        for r in &mres.fail_reasons {
            eprintln!("  DETAIL: {r}");
        }
        if cli.dump_top_diffs > 0 {
            for d in mres.top_diffs.iter().take(cli.dump_top_diffs) {
                eprintln!("  DIFF ({},{},{}) {}", d.x, d.y, d.z, d.detail);
            }
        }
        return Ok(if mres.missing_input {
            EXIT_MISSING_INPUT
        } else if mres.passed {
            EXIT_ALL_PASS
        } else {
            EXIT_FAIL
        });
    }

    if let Some(p_manifest) = &cli.plan_ms_replay {
        let pres = crate::ms_replay_plan::run_standalone_ms_replay_plan(p_manifest)?;
        if let Some(jp) = &cli.json_out {
            if let Some(parent) = jp.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(jp, pres.to_json()?)?;
        }
        println!(
            "[shader_verify] MS_REPLAY_PLAN plan={} status={} reason={} plan_ready={} executed={} | dispatch={:?} (total={}) ms=({}v/{}p/{:?},payload={}B,wave_ops={}) ps_rtvs={} steps={}",
            pres.plan_name,
            pres.status,
            pres.reason_code,
            pres.command_plan_ready,
            pres.dispatch_mesh_executed,
            pres.dispatch_mesh,
            pres.total_threadgroups,
            pres.ms_max_verts,
            pres.ms_max_prims,
            pres.ms_num_threads,
            pres.ms_payload_bytes,
            pres.ms_uses_wave_ops,
            pres.ps_rtv_count,
            pres.command_steps.len()
        );
        for r in &pres.fail_reasons {
            eprintln!("  DETAIL: {r}");
        }
        return Ok(pres.exit_code());
    }

    if let Some(w_manifest) = &cli.verify_water_edge_partition {
        let wres = crate::water_edge_partition::run_standalone_water_edge_manifest(w_manifest)?;
        if let Some(jp) = &cli.json_out {
            if let Some(parent) = jp.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(jp, wres.to_json())?;
        }
        let (disp, int_t, edge_t, dead_t, unk_t, ov_c, str_t) = match &wres.classification {
            Some(c) => (
                c.dispatched_tiles,
                c.interior_tiles,
                c.edge_tiles,
                c.dead_dispatched_tiles,
                c.unknown_tiles,
                c.overlap_cells,
                c.straddle_tiles,
            ),
            None => (0, 0, 0, 0, 0, 0, 0),
        };
        println!(
            "[shader_verify] WATER_EDGE_PARTITION case={} key={} status={} reason={} overall_pass={} raw_full_pass={:?} | tiles={} (interior={} edge={} dead={} unknown={} overlap={} straddle={}) uavs={} missing={}",
            wres.case_name,
            wres.shader_key,
            wres.status,
            wres.reason_code,
            wres.overall_pass,
            wres.raw_full_domain_pass,
            disp,
            int_t,
            edge_t,
            dead_t,
            unk_t,
            ov_c,
            str_t,
            wres.uav_results.len(),
            wres.missing_fields.len()
        );
        for m in &wres.missing_fields {
            eprintln!("  MISSING: {m}");
        }
        for r in &wres.fail_reasons {
            eprintln!("  DETAIL: {r}");
        }
        if cli.dump_top_diffs > 0 {
            for d in wres.top_diffs.iter().take(cli.dump_top_diffs) {
                eprintln!("  DIFF ({},{},{}) {}", d.x, d.y, d.z, d.detail);
            }
        }
        return Ok(wres.exit_code());
    }

    let (mut exec, backend_tag, preflight_only) = build_executor(&cli)?;

    if let Some(batch_path) = &cli.batch {
        let items = parse_batch_tsv(
            batch_path,
            cli.oracle_pak.as_deref(),
            cli.src_pak.as_deref(),
            &cli.uav_unordered,
            &cli.uav_cross_perm,
            &cli.uav_formats,
            cli.oracle_live_post,
            cli.unordered_u32,
            cli.gfx_depth_func,
            cli.dump_top_diffs,
        )?;
        let cfg = BatchRunConfig {
            backend_tag,
            report_dir: cli.report_dir.clone(),
            bench_iters: cli.bench_iters,
            d3d12_debug: cli.d3d12_debug,
            preflight_only,
            rerun_failed_from: cli.rerun_failed_from.clone(),
        };
        let summary = run_batch(&items, &cfg, exec.as_mut())?;
        let summary_json = summary.to_json()?;
        if let Some(bp) = &cli.batch_out {
            if let Some(parent) = bp.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(bp, &summary_json)?;
        }
        println!(
            "[shader_verify] BATCH_SUMMARY version={} backend={} mode={} exit={} | total={} pass={} fail={} missing={} unsup_stage={} unsup_cap={} pending={} reused_pass={} stale_invalidated={} elapsed={:.1}ms",
            summary.tool_version,
            summary.backend,
            summary.execution_mode,
            summary.exit_code,
            summary.total,
            summary.passed,
            summary.failed,
            summary.missing_input,
            summary.unsupported_stage,
            summary.unsupported_capability,
            summary.pending_compare,
            summary.reused_passes,
            summary.stale_invalidated,
            summary.duration_ms
        );
        for it in &summary.items {
            if !it.status.is_pass() {
                println!(
                    "  [{}] item={} unique={} stage={} reason={} needs_hw={} | {}",
                    it.status.as_str(),
                    it.item_id,
                    it.unique_id,
                    it.stage,
                    it.reason_code,
                    it.needs_hw,
                    it.detail
                );
            }
        }
        return Ok(summary.exit_code);
    }

    // Single-shot mode (100% backward-compatible CLI, now enriched with offline preflight & structured status)
    let item_id = cli
        .key
        .as_deref()
        .map(|k| k[..k.len().min(12)].to_string())
        .or_else(|| {
            cli.snapshot
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "single".to_string());

    let spec = BatchItemSpec {
        item_id,
        unique_id: None,
        family: None,
        key: cli.key.clone(),
        snapshot: cli.snapshot.clone(),
        oracle_pak: cli.oracle_pak.clone(),
        oracle_dxil: cli.oracle_dxil.clone(),
        src_pak: cli.src_pak.clone(),
        candidate_dxil: cli.candidate_dxil.clone(),
        vs_dxil: cli.vs_dxil.clone(),
        ps_dxil: cli.ps_dxil.clone(),
        uav_unordered: cli.uav_unordered.clone(),
        uav_cross_perm: cli.uav_cross_perm.clone(),
        uav_formats: cli.uav_formats.clone(),
        oracle_live_post: cli.oracle_live_post,
        unordered_u32: cli.unordered_u32,
        gfx_depth_func: cli.gfx_depth_func,
        out_dir: cli.out_dir.clone(),
        dump_top_diffs: cli.dump_top_diffs,
    };
    let cfg = BatchRunConfig {
        backend_tag,
        report_dir: None,
        bench_iters: cli.bench_iters,
        d3d12_debug: cli.d3d12_debug,
        preflight_only,
        rerun_failed_from: None,
    };
    let prev = BTreeMap::new();
    let out = run_single_item(&spec, &cfg, exec.as_mut(), &prev, cli.json_out.as_deref());
    if !out.status.is_pass() {
        eprintln!(
            "[shader_verify] {} item={} key={} stage={} reason={} needs_hw={}: {}",
            out.status.as_str(),
            out.item_id,
            out.key,
            out.stage,
            out.reason_code,
            out.needs_hw,
            out.detail
        );
    }
    Ok(status_to_single_exit(out.status))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run_cli(cli) {
        Ok(code) => ExitCode::from((code & 0xFF) as u8),
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::from(EXIT_FAIL as u8)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::batch::{
        BatchItemSpec, BatchRunConfig, EXIT_ALL_PASS, EXIT_FAIL, EXIT_MISSING_INPUT,
        EXIT_PENDING_COMPARE, EXIT_UNSUPPORTED, ItemStatus, NoDeviceExecutor, ReplayExecOutcome,
        ReplayExecutor, ReplayOutputs, UavTargetRef, UnorderedSpecKind, parse_batch_tsv,
        parse_uav_unordered_spec, run_batch,
    };
    use crate::metrics::evaluate_uav_slice;
    use crate::png_out::encode_rgb8_png;
    use crate::preflight::{SFI0_RAYTRACING_TIER_1_1, SFI0_RESOURCE_DESCRIPTOR_HEAP};
    use crate::snapshot::{CaptureSnapshot, LoadedG6dxShader};
    use clap::Parser;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    #[test]
    fn r32f_catches_dark_black_dot_and_smape_regression() {
        // 16x16 R32F dark HDR radiance around 0.005: a single black-dot (0.0) MUST fail §7.4 gate!
        let mut ora = vec![0u8; 16 * 16 * 4];
        for i in 0..256 {
            let v = 0.005f32 + (i as f32) * 1e-4;
            ora[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut cand_ok = ora.clone();
        // Tiny 1e-7 perturbation passes cleanly
        let v0 = 0.0050001f32;
        cand_ok[0..4].copy_from_slice(&v0.to_le_bytes());
        let (rep_ok, imgs) = evaluate_uav_slice(&ora, &cand_ok, 41, 16, 16, 64, 1, false).unwrap();
        assert!(rep_ok.passed, "expected pass, got {:?}", rep_ok.fail_reasons);
        let im = imgs.unwrap();
        let png = encode_rgb8_png(im.width, im.height, &im.ev4_diff_rgb).unwrap();
        assert_eq!(&png[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

        // Black dot (0.0 where oracle is 0.005) MUST FAIL
        let mut cand_bad = ora.clone();
        cand_bad[0..4].copy_from_slice(&0.0f32.to_le_bytes());
        let (rep_bad, _) = evaluate_uav_slice(&ora, &cand_bad, 41, 16, 16, 64, 1, false).unwrap();
        assert!(!rep_bad.passed);
        assert_eq!(rep_bad.dark_black_dots, 1);
    }

    #[test]
    fn r16f_and_r11g11b10f_and_unorm8_and_int_gates() {
        // R16F 1-ULP passes, 3-ULP fails
        let mut ora16 = vec![0u8; 64 * 2];
        for i in 0..64 {
            let h: u16 = 0x3C00 + (i as u16); // ~1.0 + i ULP
            ora16[i * 2..i * 2 + 2].copy_from_slice(&h.to_le_bytes());
        }
        let mut cand16_1ulp = ora16.clone();
        cand16_1ulp[0..2].copy_from_slice(&0x3C01u16.to_le_bytes());
        let (r1, _) = evaluate_uav_slice(&ora16, &cand16_1ulp, 54, 8, 8, 16, 1, false).unwrap();
        assert!(r1.passed, "1-ULP R16F should pass: {:?}", r1.fail_reasons);

        let mut cand16_3ulp = ora16.clone();
        cand16_3ulp[0..2].copy_from_slice(&0x3C03u16.to_le_bytes());
        let (r3, _) = evaluate_uav_slice(&ora16, &cand16_3ulp, 54, 8, 8, 16, 1, false).unwrap();
        assert!(!r3.passed, "3-ULP R16F must fail");

        // Integer 0-mismatch + unordered u32
        let a: Vec<u8> = [3u32, 1, 2, 4].iter().flat_map(|x| x.to_le_bytes()).collect();
        let b: Vec<u8> = [4u32, 2, 1, 3].iter().flat_map(|x| x.to_le_bytes()).collect();
        let (ri_ord, _) = evaluate_uav_slice(&a, &b, 42, 4, 1, 16, 1, false).unwrap();
        assert!(!ri_ord.passed);
        let (ri_unord, _) = evaluate_uav_slice(&a, &b, 42, 4, 1, 16, 1, true).unwrap();
        assert!(ri_unord.passed);

        // Pre-existing identical RenderGraph NaN in R11G11B10F must NOT false-fail,
        // while a NEW Candidate NaN where Oracle is finite MUST hard-fail!
        let mut ora_rg = vec![0u8; 4 * 4];
        let nan_px: u32 = 0x7FF;
        let one_px: u32 = 0x3C0;
        ora_rg[0..4].copy_from_slice(&nan_px.to_le_bytes());
        for i in 1..4 {
            ora_rg[i * 4..i * 4 + 4].copy_from_slice(&one_px.to_le_bytes());
        }
        let cand_rg_same = ora_rg.clone();
        let (r_same, _) = evaluate_uav_slice(&ora_rg, &cand_rg_same, 26, 2, 2, 8, 1, false).unwrap();
        assert!(r_same.passed, "identical pre-existing NaN should pass: {:?}", r_same.fail_reasons);
        assert_eq!(r_same.nan_inf_count, 0);
        assert_eq!(r_same.preexisting_nan_inf_count, 1);
        assert!(r_same.ev4_psnr_db.is_finite());

        let mut cand_rg_new_nan = ora_rg.clone();
        cand_rg_new_nan[4..8].copy_from_slice(&nan_px.to_le_bytes());
        let (r_new, _) = evaluate_uav_slice(&ora_rg, &cand_rg_new_nan, 26, 2, 2, 8, 1, false).unwrap();
        assert!(!r_new.passed);
        assert_eq!(r_new.nan_inf_count, 1);
    }

    #[test]
    fn r32f_catches_le1_zero_oracle_glitch_and_gt1_rel_err() {
        let ora = vec![0u8; 16 * 16 * 4];
        let mut cand = ora.clone();
        cand[0..4].copy_from_slice(&0.05f32.to_le_bytes());
        let (rep, _) = evaluate_uav_slice(&ora, &cand, 41, 16, 16, 64, 1, false).unwrap();
        assert!(!rep.passed, "a=0.0, b=0.05 in |v|<=1.0 R32F MUST fail");
        assert!(
            rep.fail_reasons.iter().any(|r| r.contains("max_abs_le1")),
            "expected max_abs_le1 failure, got {:?}",
            rep.fail_reasons
        );

        let mut ora_hi = vec![0u8; 16 * 16 * 4];
        for i in 0..256 {
            ora_hi[i * 4..i * 4 + 4].copy_from_slice(&10.0f32.to_le_bytes());
        }
        let mut cand_hi = ora_hi.clone();
        cand_hi[0..4].copy_from_slice(&10.05f32.to_le_bytes());
        let (rep_hi, _) = evaluate_uav_slice(&ora_hi, &cand_hi, 41, 16, 16, 64, 1, false).unwrap();
        assert!(!rep_hi.passed);
        assert!(
            rep_hi.fail_reasons.iter().any(|r| r.contains("max_rel_gt1")),
            "expected max_rel_gt1 failure, got {:?}",
            rep_hi.fail_reasons
        );
    }

    #[test]
    fn snapshot_parses_res_id_and_backcompat_21_22_23_fields() {
        let dir = std::env::temp_dir().join("shader_verify_res_id_test");
        let _ = std::fs::create_dir_all(&dir);
        let manifest = "\
# G6CAP1
key=ff325958a4135c8645dedc534e1c2f3c
name=test_alias
wave=64
dispatch_kind=direct
dispatch_xyz=1,1,1
root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0
root_srv_slots=255,255,255,255,255,255
slot=100,1,3,42,4,42,64,64,1,1,0,0,0,0,0,0,0,256,16384,a.bin,a_post.bin
slot=101,1,3,42,4,42,64,64,1,1,0,0,0,0,0,0,0,256,16384,b.bin,b_post.bin,5768
slot=102,1,3,42,4,42,64,64,1,1,0,0,0,0,0,0,0,256,16384,c.bin,c_post.bin,5768,7
slot=103,1,3,42,4,42,64,64,1,1,0,0,0,0,0,0,0,256,16384,d.bin,d_post.bin,5768,7
";
        std::fs::write(dir.join("manifest.txt"), manifest).unwrap();
        let snap = CaptureSnapshot::load(&dir).unwrap();
        assert_eq!(snap.slots.len(), 4);
        assert_eq!(snap.slots[0].res_id, 0);
        assert_eq!(snap.slots[1].res_id, 0);
        assert_eq!(snap.slots[2].res_id, 7);
        assert_eq!(snap.slots[3].res_id, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_parses_gfx_rtv_dsv_manifest() {
        let dir = std::env::temp_dir().join("shader_verify_gfx_manifest_test");
        let _ = std::fs::create_dir_all(&dir);
        let manifest = "\
# G6CAP1
key=8a7ac03824fea3eca7a6075a6cc7afd8
name=TL_PS_NoDir_PBR_MATERIAL_STANDARD_42ad1e50_Wrapped
wave=64
dispatch_kind=gfx
vs_key=8386ec5b47a3b2de493092397987b35d
has_rect_gs=1
viewport=0,0,2560,1440,0,1
dispatch_xyz=1,1,1
root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0
root_srv_slots=255,255,255,255,255,255
rtv=0,10,10,2560,1440,0,20480,rtv_0_pre.bin,rtv_0_post.bin
rtv=1,42,42,2560,1440,0,10240,rtv_1_pre.bin,rtv_1_post.bin
dsv=44,45,2560,1440,0,10240,2,dsv_pre.bin
";
        std::fs::write(dir.join("manifest.txt"), manifest).unwrap();
        let snap = CaptureSnapshot::load(&dir).unwrap();
        assert!(snap.is_gfx);
        assert!(snap.has_rect_gs);
        assert_eq!(snap.vs_key_hex, "8386ec5b47a3b2de493092397987b35d");
        assert_eq!(snap.viewport, [0.0, 0.0, 2560.0, 1440.0, 0.0, 1.0]);
        assert_eq!(snap.rtvs.len(), 2);
        assert_eq!(snap.rtvs[0].view_fmt, 10);
        assert_eq!(snap.rtvs[1].view_fmt, 42);
        let dsv = snap.dsv.as_ref().unwrap();
        assert_eq!(dsv.res_fmt, 44);
        assert_eq!(dsv.view_fmt, 45);
        assert_eq!(dsv.n_planes, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unordered_sorted_multiset_strides_pass_on_permutation_fail_on_diff() {
        use crate::metrics::{UnorderedMode, evaluate_uav_slice_with_mode};

        let r0: [u32; 3] = [0x11223344, 0xAAAA0001, 0];
        let r1: [u32; 3] = [0x55667788, 0xBBBB0002, 0];
        let r2: [u32; 3] = [0x99AABBCC, 0xCCCC0003, 0];
        let r3: [u32; 3] = [0x11223344, 0xAAAA0001, 0];
        let pack12 = |recs: &[[u32; 3]]| -> Vec<u8> {
            recs.iter()
                .flat_map(|r| r.iter().flat_map(|w| w.to_le_bytes()))
                .collect()
        };
        let ora = pack12(&[r0, r1, r2, r3]);
        let perm = pack12(&[r2, r3, r0, r1]);
        let diff_bit = pack12(&[r2, r3, [0x11223345, 0xAAAA0001, 0], r1]);
        let diff_mult = pack12(&[r2, r2, r0, r1]);

        let (ro, _) =
            evaluate_uav_slice_with_mode(&ora, &perm, 0, 48, 1, 48, 1, &UnorderedMode::Ordered)
                .unwrap();
        assert!(!ro.passed, "ordered mode must fail on permuted records");

        let m12 = UnorderedMode::SortedMultiset { stride: 12 };
        let (rp, _) = evaluate_uav_slice_with_mode(&ora, &perm, 0, 48, 1, 48, 1, &m12).unwrap();
        assert!(rp.passed, "permuted identical multiset must pass: {:?}", rp.fail_reasons);
        assert_eq!(rp.bit_mismatches, 0);

        let (rb, _) = evaluate_uav_slice_with_mode(&ora, &diff_bit, 0, 48, 1, 48, 1, &m12).unwrap();
        assert!(!rb.passed, "single-bit difference must fail");
        assert!(rb.bit_mismatches > 0);

        let (rm, _) = evaluate_uav_slice_with_mode(&ora, &diff_mult, 0, 48, 1, 48, 1, &m12).unwrap();
        assert!(!rm.passed, "multiplicity mismatch must fail");

        let pack8 = |recs: &[[u32; 2]]| -> Vec<u8> {
            recs.iter()
                .flat_map(|r| r.iter().flat_map(|w| w.to_le_bytes()))
                .collect()
        };
        let o8 = pack8(&[[10, 20], [30, 40], [50, 60]]);
        let p8 = pack8(&[[50, 60], [10, 20], [30, 40]]);
        let d8 = pack8(&[[50, 60], [10, 21], [30, 40]]);
        let m8 = UnorderedMode::SortedMultiset { stride: 8 };
        assert!(evaluate_uav_slice_with_mode(&o8, &p8, 41, 6, 1, 24, 1, &m8).unwrap().0.passed);
        assert!(!evaluate_uav_slice_with_mode(&o8, &d8, 41, 6, 1, 24, 1, &m8).unwrap().0.passed);
    }

    #[test]
    fn unordered_counter_bounded_checks_count_active_set_and_ordered_tail() {
        use crate::metrics::{UnorderedMode, evaluate_uav_slice_with_mode};

        let mut ora = vec![0xDEu8, 0xAD, 0xBE, 0xEF];
        for rec in [[1u32, 100], [2, 200], [3, 300], [0xDEAD, 0xBEEF], [0xCAFE, 0xBABE]] {
            for w in rec {
                ora.extend_from_slice(&w.to_le_bytes());
            }
        }
        let mut cand_ok = vec![0xDEu8, 0xAD, 0xBE, 0xEF];
        for rec in [[3u32, 300], [1, 100], [2, 200], [0xDEAD, 0xBEEF], [0xCAFE, 0xBABE]] {
            for w in rec {
                cand_ok.extend_from_slice(&w.to_le_bytes());
            }
        }
        let m_ok = UnorderedMode::CounterBounded {
            stride: 8,
            oracle_count: 3,
            cand_count: 3,
            base_byte_offset: 4,
        };
        let (r_ok, _) = evaluate_uav_slice_with_mode(&ora, &cand_ok, 0, 44, 1, 44, 1, &m_ok).unwrap();
        assert!(r_ok.passed, "expected counter-bounded pass: {:?}", r_ok.fail_reasons);

        let m_cnt_bad = UnorderedMode::CounterBounded {
            stride: 8,
            oracle_count: 3,
            cand_count: 2,
            base_byte_offset: 4,
        };
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_ok, 0, 44, 1, 44, 1, &m_cnt_bad).unwrap().0.passed);

        let mut cand_tail_bad = cand_ok.clone();
        cand_tail_bad[4 + 3 * 8] ^= 0x01;
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_tail_bad, 0, 44, 1, 44, 1, &m_ok).unwrap().0.passed);

        let mut cand_hdr_bad = cand_ok.clone();
        cand_hdr_bad[0] ^= 0xFF;
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_hdr_bad, 0, 44, 1, 44, 1, &m_ok).unwrap().0.passed);
    }

    #[test]
    fn unordered_bucketed_multiset_allows_intra_bucket_rejects_cross_bucket() {
        use crate::metrics::{UnorderedMode, evaluate_uav_slice_with_mode};

        let pack4 = |xs: &[u32]| -> Vec<u8> { xs.iter().flat_map(|x| x.to_le_bytes()).collect() };
        let ora = pack4(&[10, 20, 30, 40, 50, 60]);
        let intra = pack4(&[30, 10, 20, 60, 40, 50]);
        let cross = pack4(&[10, 20, 40, 30, 50, 60]);
        let mb = UnorderedMode::BucketedMultiset {
            stride: 4,
            bucket_elems: 3,
        };
        assert!(evaluate_uav_slice_with_mode(&ora, &intra, 42, 6, 1, 24, 1, &mb).unwrap().0.passed);
        assert!(!evaluate_uav_slice_with_mode(&ora, &cross, 42, 6, 1, 24, 1, &mb).unwrap().0.passed);
    }

    #[test]
    fn parse_uav_unordered_spec_valid_and_invalid() {
        assert_eq!(
            parse_uav_unordered_spec("uav2=u32x3").unwrap(),
            (UavTargetRef::Idx(2), UnorderedSpecKind::SortedMultiset { stride: 12 })
        );
        assert_eq!(
            parse_uav_unordered_spec("105=stride:12@cnt:uav0+16").unwrap(),
            (
                UavTargetRef::Slot(105),
                UnorderedSpecKind::CounterBounded {
                    stride: 12,
                    counter_ref: UavTargetRef::Idx(0),
                    counter_byte_off: 16,
                    base_byte_offset: 0,
                }
            )
        );
        assert_eq!(
            parse_uav_unordered_spec("uav3=stride:8@cnt:uav0+20@base:16").unwrap(),
            (
                UavTargetRef::Idx(3),
                UnorderedSpecKind::CounterBounded {
                    stride: 8,
                    counter_ref: UavTargetRef::Idx(0),
                    counter_byte_off: 20,
                    base_byte_offset: 16,
                }
            )
        );
        assert_eq!(
            parse_uav_unordered_spec("uav1=u32@bucket_elems:256").unwrap(),
            (
                UavTargetRef::Idx(1),
                UnorderedSpecKind::BucketedMultiset {
                    stride: 4,
                    bucket_elems: 256,
                }
            )
        );
        assert_eq!(
            parse_uav_unordered_spec("uav3=group_prefix:64@cnt:uav0+4").unwrap(),
            (
                UavTargetRef::Idx(3),
                UnorderedSpecKind::GroupPrefixAlloc {
                    group_elems: 64,
                    counter_ref: UavTargetRef::Idx(0),
                    counter_byte_off: 4,
                }
            )
        );
        assert!(parse_uav_unordered_spec("uav1=stride:0").is_err());
        assert!(parse_uav_unordered_spec("uav1=badmode").is_err());
        assert!(parse_uav_unordered_spec("no_equals_sign").is_err());
    }

    #[test]
    fn unordered_group_prefix_alloc_checks_deltas_spans_and_overlaps() {
        use crate::metrics::{UnorderedMode, evaluate_uav_slice_with_mode};

        let pack4 = |vals: &[u32]| -> Vec<u8> {
            vals.iter().flat_map(|v| v.to_le_bytes()).collect()
        };
        let ora = pack4(&[
            0, 2, 2, 5,
            6, 6, 6, 6,
            6, 10, 11, 11,
        ]);
        let cand_ok = pack4(&[
            7, 9, 9, 12,
            13, 13, 13, 13,
            0, 4, 5, 5,
        ]);
        let mode_ok = UnorderedMode::GroupPrefixAlloc {
            group_elems: 4,
            oracle_total: 13,
            cand_total: 13,
        };
        assert!(evaluate_uav_slice_with_mode(&ora, &cand_ok, 42, 12, 1, 48, 1, &mode_ok).unwrap().0.passed);

        let bad_delta = pack4(&[7, 10, 9, 12, 13, 13, 13, 13, 0, 4, 5, 5]);
        assert!(!evaluate_uav_slice_with_mode(&ora, &bad_delta, 42, 12, 1, 48, 1, &mode_ok).unwrap().0.passed);

        let bad_overlap = pack4(&[4, 6, 6, 9, 13, 13, 13, 13, 0, 4, 5, 5]);
        assert!(!evaluate_uav_slice_with_mode(&ora, &bad_overlap, 42, 12, 1, 48, 1, &mode_ok).unwrap().0.passed);

        let mode_bad_tot = UnorderedMode::GroupPrefixAlloc {
            group_elems: 4,
            oracle_total: 13,
            cand_total: 12,
        };
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_ok, 42, 12, 1, 48, 1, &mode_bad_tot).unwrap().0.passed);
    }

    // =========================================================================
    // Pure-CPU minimal auto-regression harness (ZERO WARP / ZERO GPU)
    // =========================================================================

    /// Builds a clean-room minimal DXBC container containing DXIL + PSV0 + SFI0 + ISG1 + OSG1 chunks.
    fn make_synthetic_dxbc(
        dxil_kind: u16,
        min_wave: u32,
        max_wave: u32,
        sfi0: u64,
        isg_elems: &[(&str, u32, u32, u32, u8, u8)], // (name, idx, sys_val, reg, mask, rw_mask)
        osg_elems: &[(&str, u32, u32, u32, u8, u8)],
        salt: u32,
    ) -> Vec<u8> {
        let mut parts: Vec<([u8; 4], Vec<u8>)> = Vec::new();

        // DXIL header (24 bytes min) + 4B salt so tests can deterministically mutate candidate DXIL
        let mut dxil = vec![0u8; 28];
        let ver: u32 = ((dxil_kind as u32) << 16) | (6 << 4) | 6;
        dxil[0..4].copy_from_slice(&ver.to_le_bytes());
        dxil[24..28].copy_from_slice(&salt.to_le_bytes());
        parts.push((*b"DXIL", dxil));

        // PSV0 (4B info_sz + 24B PSVRuntimeInfo0)
        let mut psv0 = vec![0u8; 28];
        psv0[0..4].copy_from_slice(&24u32.to_le_bytes());
        psv0[20..24].copy_from_slice(&min_wave.to_le_bytes());
        psv0[24..28].copy_from_slice(&max_wave.to_le_bytes());
        parts.push((*b"PSV0", psv0));

        // SFI0 (8 bytes)
        parts.push((*b"SFI0", sfi0.to_le_bytes().to_vec()));

        let build_sig = |elems: &[(&str, u32, u32, u32, u8, u8)]| -> Vec<u8> {
            let mut buf = Vec::new();
            let header_end = 8 + elems.len() * 32;
            buf.extend_from_slice(&(elems.len() as u32).to_le_bytes());
            buf.extend_from_slice(&8u32.to_le_bytes());
            let mut str_pool = Vec::new();
            for &(name, sem_idx, sys_val, reg, mask, rw_mask) in elems {
                let noff = (header_end + str_pool.len()) as u32;
                str_pool.extend_from_slice(name.as_bytes());
                str_pool.push(0);
                buf.extend_from_slice(&0u32.to_le_bytes()); // stream
                buf.extend_from_slice(&noff.to_le_bytes());
                buf.extend_from_slice(&sem_idx.to_le_bytes());
                buf.extend_from_slice(&sys_val.to_le_bytes());
                buf.extend_from_slice(&3u32.to_le_bytes()); // float32 comp_type
                buf.extend_from_slice(&reg.to_le_bytes());
                let mrw = u32::from(mask) | (u32::from(rw_mask) << 8);
                buf.extend_from_slice(&mrw.to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes()); // min_prec
            }
            buf.extend_from_slice(&str_pool);
            while buf.len() % 4 != 0 {
                buf.push(0);
            }
            buf
        };
        if !isg_elems.is_empty() {
            parts.push((*b"ISG1", build_sig(isg_elems)));
        }
        if !osg_elems.is_empty() {
            parts.push((*b"OSG1", build_sig(osg_elems)));
        }

        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 16]); // digest placeholder
        out.extend_from_slice(&1u32.to_le_bytes()); // version
        out.extend_from_slice(&0u32.to_le_bytes()); // total_sz patched below
        out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        let off_table_pos = out.len();
        out.resize(off_table_pos + parts.len() * 4, 0);
        for (i, (tag, body)) in parts.iter().enumerate() {
            let po = out.len() as u32;
            out[off_table_pos + i * 4..off_table_pos + i * 4 + 4].copy_from_slice(&po.to_le_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
        }
        let total = out.len() as u32;
        out[24..28].copy_from_slice(&total.to_le_bytes());
        out
    }

    fn write_cs_fixture_snapshot(dir: &Path, key_hex: &str, name: &str, fmt: u32, w: u32, h: u32, pre_bytes: &[u8]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("uav0_pre.bin"), pre_bytes).unwrap();
        let bpp = crate::metrics::dxgi_format_bpp(fmt) as u32;
        let pitch = w * bpp;
        let spitch = pitch * h;
        let res_dim = if h > 1 { 3 } else { 1 };
        let view_dim = if h > 1 { 4 } else { 1 };
        let manifest = format!(
            "# G6CAP1\nkey={key_hex}\nname={name}\nwave=64\ndispatch_kind=direct\ndispatch_xyz=1,1,1\n\
             root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
             root_srv_slots=255,255,255,255,255,255\n\
             slot=100,1,{res_dim},{fmt},{view_dim},{fmt},{w},{h},1,1,0,{w},4,0,0,0,0,{pitch},{spitch},uav0_pre.bin,-\n"
        );
        std::fs::write(dir.join("manifest.txt"), manifest).unwrap();
    }

    struct FixtureReplayExecutor {
        backend_tag: String,
        exec_mode: String,
        warp_mode: bool,
        outputs_by_item: BTreeMap<String, (BTreeMap<u32, Vec<u8>>, BTreeMap<u32, Vec<u8>>)>,
        exec_counts: BTreeMap<String, usize>,
    }

    impl ReplayExecutor for FixtureReplayExecutor {
        fn expected_execution_mode(&self) -> &str {
            &self.exec_mode
        }
        fn backend_tag(&self) -> &str {
            &self.backend_tag
        }
        fn is_warp(&self) -> bool {
            self.warp_mode
        }
        fn execute_item(
            &mut self,
            item: &BatchItemSpec,
            _snap: &CaptureSnapshot,
            _oracle_sh: &LoadedG6dxShader,
            _cand_sh: &LoadedG6dxShader,
            _vs_sh: Option<&LoadedG6dxShader>,
            _gs_dxil: Option<&[u8]>,
            _bench_iters: u32,
        ) -> anyhow::Result<ReplayExecOutcome> {
            *self.exec_counts.entry(item.item_id.clone()).or_insert(0) += 1;
            let (ora, cnd) = self
                .outputs_by_item
                .get(&item.item_id)
                .ok_or_else(|| anyhow::anyhow!("fixture missing outputs for {}", item.item_id))?
                .clone();
            Ok(ReplayExecOutcome::Executed(ReplayOutputs {
                adapter_name: "CPU-Fixture-Executor".to_string(),
                execution_mode: self.exec_mode.clone(),
                oracle_outputs: ora,
                cand_outputs: cnd,
                oracle_gpu_ms: Some(0.100),
                cand_gpu_ms: Some(0.080),
            }))
        }
    }

    fn temp_case_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("shader_verify_b6pre_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn batch_regression_mixed_isolation_and_error_catching() {
        let root = temp_case_dir("mixed");
        let rep_dir = root.join("reports");

        // Shared R32F 8x8 reference buffer (dark HDR radiance)
        let mut r32_ora = vec![0u8; 8 * 8 * 4];
        for i in 0..64 {
            let v = 0.005f32 + (i as f32) * 1e-4;
            r32_ora[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let mut r32_blackdot = r32_ora.clone();
        r32_blackdot[0..4].copy_from_slice(&0.0f32.to_le_bytes()); // intentional black dot -> MUST FAIL

        // Unordered u32x2 multiset buffers (wrong multiplicity -> MUST FAIL)
        let u32_ora: Vec<u8> = [10u32, 1, 10, 1, 20, 2].iter().flat_map(|x| x.to_le_bytes()).collect();
        let u32_bad_mult: Vec<u8> = [20u32, 2, 20, 2, 10, 1].iter().flat_map(|x| x.to_le_bytes()).collect();

        // Synthetic DXBC files
        let cs_ok_ora = root.join("cs_ok_ora.dxil");
        let cs_ok_cnd = root.join("cs_ok_cnd.dxil");
        std::fs::write(&cs_ok_ora, make_synthetic_dxbc(5, 0, 0, SFI0_RESOURCE_DESCRIPTOR_HEAP, &[], &[], 1)).unwrap();
        std::fs::write(&cs_ok_cnd, make_synthetic_dxbc(5, 0, 0, SFI0_RESOURCE_DESCRIPTOR_HEAP, &[], &[], 2)).unwrap();

        let cs_w64 = root.join("cs_w64.dxil");
        std::fs::write(&cs_w64, make_synthetic_dxbc(5, 64, 64, SFI0_RESOURCE_DESCRIPTOR_HEAP, &[], &[], 3)).unwrap();

        let gs_vox = root.join("gs_vox.dxil");
        std::fs::write(
            &gs_vox,
            make_synthetic_dxbc(
                2,
                0,
                0,
                SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &[("SV_Position", 0, 1, 0, 0xF, 0xF), ("TEXCOORD", 0, 0, 1, 0x3, 0x3)],
                &[("SV_Position", 0, 1, 0, 0xF, 0x0), ("TEXCOORD", 0, 0, 1, 0x1, 0x0)],
                4,
            ),
        )
        .unwrap();

        let ms_unsup = root.join("ms_unsup.dxil");
        std::fs::write(
            &ms_unsup,
            make_synthetic_dxbc(13, 0, 0, SFI0_RESOURCE_DESCRIPTOR_HEAP, &[], &[], 9),
        )
        .unwrap();

        // Tightly-packed PS Oracle (reg=2 packs TEXCOORD0.xy + TEXCOORD9.z) vs broken Candidate (moves TEXCOORD9 to reg=3!)
        let ps_tight_ora = root.join("ps_tight_ora.dxil");
        let ps_tight_bad = root.join("ps_tight_bad.dxil");
        std::fs::write(
            &ps_tight_ora,
            make_synthetic_dxbc(
                0,
                0,
                0,
                SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x3),
                    ("TEXCOORD", 0, 0, 2, 0x3, 0x3),
                    ("TEXCOORD", 9, 0, 2, 0x4, 0x4),
                ],
                &[("SV_Target", 0, 64, 0, 0xF, 0x0)],
                5,
            ),
        )
        .unwrap();
        std::fs::write(
            &ps_tight_bad,
            make_synthetic_dxbc(
                0,
                0,
                0,
                SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x3),
                    ("TEXCOORD", 0, 0, 2, 0x3, 0x3),
                    ("TEXCOORD", 9, 0, 3, 0x1, 0x1), // drifted register!
                ],
                &[("SV_Target", 0, 64, 0, 0xF, 0x0)],
                6,
            ),
        )
        .unwrap();

        let snap_ok = root.join("snap_ok");
        write_cs_fixture_snapshot(&snap_ok, "11111111111111111111111111111111", "CS_Ok", 41, 8, 8, &r32_ora);
        let snap_bad = root.join("snap_bad");
        write_cs_fixture_snapshot(&snap_bad, "22222222222222222222222222222222", "CS_BadDot", 41, 8, 8, &r32_ora);
        let snap_unord = root.join("snap_unord");
        write_cs_fixture_snapshot(&snap_unord, "33333333333333333333333333333333", "CS_BadMult", 42, 6, 1, &u32_ora);
        let snap_missing_pre = root.join("snap_missing_pre");
        write_cs_fixture_snapshot(&snap_missing_pre, "44444444444444444444444444444444", "CS_MissingPre", 41, 8, 8, &r32_ora);
        std::fs::remove_file(snap_missing_pre.join("uav0_pre.bin")).unwrap();

        let mk = |id: &str, key: &str, snap: Option<PathBuf>, ora: &Path, cnd: &Path, unord: Vec<String>| BatchItemSpec {
            item_id: id.to_string(),
            unique_id: Some(format!("uniq_{id}")),
            family: Some("test_fam".to_string()),
            key: Some(key.to_string()),
            snapshot: snap,
            oracle_pak: None,
            oracle_dxil: Some(ora.to_path_buf()),
            src_pak: None,
            candidate_dxil: Some(cnd.to_path_buf()),
            vs_dxil: None,
            ps_dxil: None,
            uav_unordered: unord,
            uav_cross_perm: vec![],
            uav_formats: Vec::new(),
            oracle_live_post: false,
            unordered_u32: false,
            gfx_depth_func: None,
            out_dir: None,
            dump_top_diffs: 0,
        };

        let items = vec![
            mk("ok_cs_r32f", "11111111111111111111111111111111", Some(snap_ok), &cs_ok_ora, &cs_ok_cnd, vec![]),
            mk("bad_cs_blackdot", "22222222222222222222222222222222", Some(snap_bad), &cs_ok_ora, &cs_ok_cnd, vec![]),
            mk("bad_cs_unord_mult", "33333333333333333333333333333333", Some(snap_unord), &cs_ok_ora, &cs_ok_cnd, vec!["uav0=u32x2".to_string()]),
            mk("bad_ps_tight_pack", "55555555555555555555555555555555", None, &ps_tight_ora, &ps_tight_bad, vec![]),
            mk("missing_pre_cs", "44444444444444444444444444444444", Some(snap_missing_pre), &cs_ok_ora, &cs_ok_cnd, vec![]),
            mk("gs_vox_nosnap", "66666666666666666666666666666666", None, &gs_vox, &gs_vox, vec![]),
            mk("unsup_ms_stage", "88888888888888888888888888888888", None, &ms_unsup, &ms_unsup, vec![]),
            mk("unsup_warp_w64", "77777777777777777777777777777777", None, &cs_w64, &cs_w64, vec![]),
        ];

        let mut outputs = BTreeMap::new();
        outputs.insert("ok_cs_r32f".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())])));
        outputs.insert("bad_cs_blackdot".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_blackdot)])));
        outputs.insert("bad_cs_unord_mult".to_string(), (BTreeMap::from([(100, u32_ora.clone())]), BTreeMap::from([(100, u32_bad_mult)])));

        let mut exec = FixtureReplayExecutor {
            backend_tag: "warp".to_string(),
            exec_mode: "test_fixture_warp".to_string(),
            warp_mode: true,
            outputs_by_item: outputs,
            exec_counts: BTreeMap::new(),
        };
        let cfg = BatchRunConfig {
            backend_tag: "warp".to_string(),
            report_dir: Some(rep_dir.clone()),
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: false,
            rerun_failed_from: None,
        };

        let sum = run_batch(&items, &cfg, &mut exec).unwrap();
        assert_eq!(sum.total, 8);
        assert_eq!(sum.passed, 1, "only ok_cs_r32f may pass");
        assert_eq!(sum.failed, 3, "blackdot + unord_mult + tight_pack must fail");
        assert_eq!(sum.missing_input, 2, "missing_pre_cs + gs_vox_nosnap (GS now supported via SO!)");
        assert_eq!(sum.unsupported_stage, 1);
        assert_eq!(sum.unsupported_capability, 1);
        assert_eq!(sum.exit_code, EXIT_FAIL, "mixed batch with errors MUST block");

        let by_id: BTreeMap<_, _> = sum.items.iter().map(|i| (i.item_id.as_str(), i)).collect();
        assert_eq!(by_id["ok_cs_r32f"].status, ItemStatus::Pass);
        assert!(rep_dir.join("ok_cs_r32f.json").is_file(), "PASS item report must be preserved!");
        let ok_json = std::fs::read_to_string(rep_dir.join("ok_cs_r32f.json")).unwrap();
        assert!(ok_json.contains("\"overall_pass\": true"));

        assert_eq!(by_id["bad_cs_blackdot"].status, ItemStatus::Fail);
        assert_eq!(by_id["bad_cs_blackdot"].reason_code, "metric_mismatch");
        assert_eq!(by_id["bad_cs_blackdot"].unique_id, "uniq_bad_cs_blackdot");
        assert_eq!(by_id["bad_cs_blackdot"].failing_targets, vec!["slot=100"]);

        assert_eq!(by_id["bad_cs_unord_mult"].status, ItemStatus::Fail);
        assert_eq!(by_id["bad_ps_tight_pack"].status, ItemStatus::Fail);
        assert_eq!(by_id["bad_ps_tight_pack"].reason_code, "ps_isg1_packing_mismatch");

        assert_eq!(by_id["missing_pre_cs"].status, ItemStatus::MissingInput);
        assert_eq!(by_id["missing_pre_cs"].reason_code, "missing_pre_file");

        assert_eq!(by_id["gs_vox_nosnap"].status, ItemStatus::MissingInput);
        assert_eq!(by_id["gs_vox_nosnap"].reason_code, "missing_snapshot");
        assert!(!by_id["gs_vox_nosnap"].needs_hw);

        assert_eq!(by_id["unsup_ms_stage"].status, ItemStatus::UnsupportedStage);
        assert!(!by_id["unsup_ms_stage"].needs_hw);

        assert_eq!(by_id["unsup_warp_w64"].status, ItemStatus::UnsupportedCapability);
        assert_eq!(by_id["unsup_warp_w64"].reason_code, "warp_wavesize_unsupported");
        assert!(by_id["unsup_warp_w64"].needs_hw);

        // Verify summary JSON serializes cleanly
        let sjson = sum.to_json().unwrap();
        assert!(sjson.contains("\"exit_code\": 1"));
        assert!(sjson.contains("\"overall_pass\": false"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_regression_deterministic_rerun_and_stale_pass_invalidation() {
        let root = temp_case_dir("stale_rerun");
        let rep_dir = root.join("reports");
        let sum1_path = root.join("run1_summary.json");
        let sum3_path = root.join("run3_summary.json");

        let mut r32_ora = vec![0u8; 8 * 8 * 4];
        for i in 0..64 {
            r32_ora[i * 4..i * 4 + 4].copy_from_slice(&(0.01f32 + i as f32 * 1e-4).to_le_bytes());
        }
        let mut r32_bad = r32_ora.clone();
        r32_bad[0..4].copy_from_slice(&0.0f32.to_le_bytes());

        let ora_a = root.join("ora_a.dxil");
        let cnd_a = root.join("cnd_a.dxil");
        let ora_b = root.join("ora_b.dxil");
        let cnd_b = root.join("cnd_b.dxil");
        std::fs::write(&ora_a, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 10)).unwrap();
        std::fs::write(&cnd_a, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 11)).unwrap();
        std::fs::write(&ora_b, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 20)).unwrap();
        std::fs::write(&cnd_b, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 21)).unwrap();

        let snap_a = root.join("snap_a");
        let snap_b = root.join("snap_b");
        write_cs_fixture_snapshot(&snap_a, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "CS_A", 41, 8, 8, &r32_ora);
        write_cs_fixture_snapshot(&snap_b, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "CS_B", 41, 8, 8, &r32_ora);

        let items = vec![
            BatchItemSpec {
                item_id: "item_a".to_string(),
                unique_id: Some("uniq_a".to_string()),
                family: None,
                key: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
                snapshot: Some(snap_a.clone()),
                oracle_pak: None,
                oracle_dxil: Some(ora_a.clone()),
                src_pak: None,
                candidate_dxil: Some(cnd_a.clone()),
                vs_dxil: None,
                ps_dxil: None,
                uav_unordered: vec![],
                uav_cross_perm: vec![],
                uav_formats: vec![],
                oracle_live_post: false,
                unordered_u32: false,
                gfx_depth_func: None,
                out_dir: None,
                dump_top_diffs: 0,
            },
            BatchItemSpec {
                item_id: "item_b".to_string(),
                unique_id: Some("uniq_b".to_string()),
                family: None,
                key: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
                snapshot: Some(snap_b.clone()),
                oracle_pak: None,
                oracle_dxil: Some(ora_b.clone()),
                src_pak: None,
                candidate_dxil: Some(cnd_b.clone()),
                vs_dxil: None,
                ps_dxil: None,
                uav_unordered: vec![],
                uav_cross_perm: vec![],
                uav_formats: vec![],
                oracle_live_post: false,
                unordered_u32: false,
                gfx_depth_func: None,
                out_dir: None,
                dump_top_diffs: 0,
            },
        ];

        // Run 1: item_a PASS, item_b FAIL
        let mut exec1 = FixtureReplayExecutor {
            backend_tag: "hw".to_string(),
            exec_mode: "test_fixture_hw".to_string(),
            warp_mode: false,
            outputs_by_item: BTreeMap::from([
                ("item_a".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
                ("item_b".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_bad.clone())]))),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let cfg1 = BatchRunConfig {
            backend_tag: "hw".to_string(),
            report_dir: Some(rep_dir.clone()),
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: false,
            rerun_failed_from: None,
        };
        let s1 = run_batch(&items, &cfg1, &mut exec1).unwrap();
        assert_eq!(s1.exit_code, EXIT_FAIL);
        assert_eq!(s1.passed, 1);
        assert_eq!(s1.failed, 1);
        std::fs::write(&sum1_path, s1.to_json().unwrap()).unwrap();

        // Run 2: Deterministic full re-run with identical inputs -> identical fingerprints & statuses
        let s2 = run_batch(&items, &cfg1, &mut exec1).unwrap();
        assert_eq!(s2.items[0].input_fingerprint, s1.items[0].input_fingerprint);
        assert_eq!(s2.items[1].input_fingerprint, s1.items[1].input_fingerprint);
        assert_eq!(s2.exit_code, s1.exit_code);

        // Run 3: Fix item_b, leave item_a unchanged, use `--rerun-failed-from run1_summary.json`
        std::fs::write(&cnd_b, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 22)).unwrap();
        let mut exec3 = FixtureReplayExecutor {
            backend_tag: "hw".to_string(),
            exec_mode: "test_fixture_hw".to_string(),
            warp_mode: false,
            outputs_by_item: BTreeMap::from([
                ("item_a".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
                ("item_b".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let cfg3 = BatchRunConfig {
            rerun_failed_from: Some(sum1_path.clone()),
            ..cfg1.clone()
        };
        let s3 = run_batch(&items, &cfg3, &mut exec3).unwrap();
        assert_eq!(s3.exit_code, EXIT_ALL_PASS);
        assert_eq!(s3.passed, 2);
        assert_eq!(s3.reused_passes, 1);
        assert!(s3.items[0].reused_pass, "unchanged PASS item_a should be reused");
        assert_eq!(exec3.exec_counts.get("item_a").copied().unwrap_or(0), 0, "reused PASS must skip redundant execution");
        assert_eq!(exec3.exec_counts.get("item_b").copied().unwrap_or(0), 1, "previously failed item_b must re-execute");
        std::fs::write(&sum3_path, s3.to_json().unwrap()).unwrap();

        // Run 4: Mutate previously-PASS item_a's candidate DXIL -> MUST INVALIDATE stale PASS and catch new error!
        std::fs::write(&cnd_a, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 999)).unwrap();
        let mut exec4 = FixtureReplayExecutor {
            backend_tag: "hw".to_string(),
            exec_mode: "test_fixture_hw".to_string(),
            warp_mode: false,
            outputs_by_item: BTreeMap::from([
                ("item_a".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_bad.clone())]))),
                ("item_b".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let cfg4 = BatchRunConfig {
            rerun_failed_from: Some(sum3_path.clone()),
            ..cfg1.clone()
        };
        let s4 = run_batch(&items, &cfg4, &mut exec4).unwrap();
        assert_eq!(s4.exit_code, EXIT_FAIL, "stale PASS MUST NOT hide a broken changed candidate!");
        assert_eq!(s4.stale_invalidated, 1);
        assert!(!s4.items[0].reused_pass);
        assert!(s4.items[0].stale_invalidated);
        assert_eq!(s4.items[0].invalidation_reason, "stale_fingerprint_mismatch");
        assert_eq!(s4.items[0].status, ItemStatus::Fail);
        assert_eq!(exec4.exec_counts.get("item_a").copied().unwrap_or(0), 1);
        // Unchanged item_b stays validly reused PASS and NOT lost!
        assert!(s4.items[1].reused_pass);
        assert_eq!(s4.items[1].status, ItemStatus::Pass);

        // Run 5: Mutate snapshot pre_file of unchanged item_b -> MUST ALSO invalidate stale PASS!
        let mut mutated_pre = r32_ora.clone();
        mutated_pre[0] ^= 0xFF;
        std::fs::write(snap_b.join("uav0_pre.bin"), &mutated_pre).unwrap();
        let mut exec5 = FixtureReplayExecutor {
            backend_tag: "hw".to_string(),
            exec_mode: "test_fixture_hw".to_string(),
            warp_mode: false,
            outputs_by_item: BTreeMap::from([
                ("item_a".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
                ("item_b".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let s5 = run_batch(&items, &cfg4, &mut exec5).unwrap();
        assert!(s5.items[1].stale_invalidated);
        assert_eq!(s5.items[1].invalidation_reason, "stale_fingerprint_mismatch");
        assert_eq!(exec5.exec_counts.get("item_b").copied().unwrap_or(0), 1);

        // Run 6: Execution mode mismatch (e.g. upgrading warp -> hw) MUST invalidate stale PASS!
        let mut exec6 = FixtureReplayExecutor {
            backend_tag: "hw".to_string(),
            exec_mode: "d3d12_hw".to_string(),
            warp_mode: false,
            outputs_by_item: BTreeMap::from([
                ("item_a".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
                ("item_b".to_string(), (BTreeMap::from([(100, r32_ora.clone())]), BTreeMap::from([(100, r32_ora.clone())]))),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let s6 = run_batch(&items, &cfg4, &mut exec6).unwrap();
        assert!(s6.items[0].stale_invalidated);
        assert_eq!(s6.items[0].invalidation_reason, "stale_execution_mode");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_regression_exit_codes_no_device_degradation_and_boundaries() {
        let root = temp_case_dir("exit_codes");
        let r32 = vec![0x3Fu8; 8 * 8 * 4];
        let cs_ok = root.join("cs_ok.dxil");
        let ps_0rtv = root.join("ps_0rtv.dxil");
        let ms_sh = root.join("ms_sh.dxil");
        let cs_rt = root.join("cs_rt.dxil");
        std::fs::write(&cs_ok, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 1)).unwrap();
        std::fs::write(
            &ps_0rtv,
            make_synthetic_dxbc(0, 0, 0, 0, &[("SV_Position", 0, 1, 0, 0xF, 0x3)], &[("SV_Depth", 0, 65, u32::MAX, 0x1, 0x0)], 2),
        )
        .unwrap();
        std::fs::write(&ms_sh, make_synthetic_dxbc(13, 0, 0, 0, &[], &[], 3)).unwrap();
        std::fs::write(&cs_rt, make_synthetic_dxbc(5, 0, 0, SFI0_RAYTRACING_TIER_1_1, &[], &[], 4)).unwrap();

        let snap_ok = root.join("snap_ok");
        write_cs_fixture_snapshot(&snap_ok, "11111111111111111111111111111111", "CS_Ok", 41, 8, 8, &r32);

        // Synthetic boundary error: 0-byte pre_file -> MISSING_INPUT (invalid_snapshot_boundary)
        let snap_zero_buf = root.join("snap_zero");
        write_cs_fixture_snapshot(&snap_zero_buf, "22222222222222222222222222222222", "CS_ZeroBuf", 41, 8, 8, &[]);

        let mk = |id: &str, snap: Option<PathBuf>, sh: &Path| BatchItemSpec {
            item_id: id.to_string(),
            unique_id: None,
            family: None,
            key: Some("11111111111111111111111111111111".to_string()),
            snapshot: snap,
            oracle_pak: None,
            oracle_dxil: Some(sh.to_path_buf()),
            src_pak: None,
            candidate_dxil: Some(sh.to_path_buf()),
            vs_dxil: None,
            ps_dxil: None,
            uav_unordered: vec![],
            uav_cross_perm: vec![],
            uav_formats: vec![],
            oracle_live_post: false,
            unordered_u32: false,
            gfx_depth_func: None,
            out_dir: None,
            dump_top_diffs: 0,
        };

        let mut no_dev = NoDeviceExecutor { backend_tag: "none".to_string() };
        let cfg_none = BatchRunConfig {
            backend_tag: "none".to_string(),
            report_dir: None,
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: true,
            rerun_failed_from: None,
        };

        // 1. Valid runnable item with no device -> PENDING_COMPARE, EXIT_PENDING_COMPARE (4), NEVER 0!
        let s_pend = run_batch(&[mk("runnable", Some(snap_ok.clone()), &cs_ok)], &cfg_none, &mut no_dev).unwrap();
        assert_eq!(s_pend.pending_compare, 1);
        assert_eq!(s_pend.passed, 0);
        assert_eq!(s_pend.exit_code, EXIT_PENDING_COMPARE);

        // 2. Unsupported stages/capabilities (MS, RayQuery) -> EXIT_UNSUPPORTED (3), NEVER 0!
        //    0-RTV PS is now supported, so missing snapshot on 0-RTV PS classifies as MISSING_INPUT!
        let s_unsup = run_batch(
            &[
                mk("ms_item", None, &ms_sh),
                mk("cs_rayquery", Some(snap_ok.clone()), &cs_rt),
            ],
            &cfg_none,
            &mut no_dev,
        )
        .unwrap();
        assert_eq!(s_unsup.unsupported_stage, 1);
        assert_eq!(s_unsup.unsupported_capability, 1);
        assert_eq!(s_unsup.items[0].reason_code, "ms_dispatch_mesh_unsupported");
        assert_eq!(s_unsup.items[1].reason_code, "rayquery_tlas_replay_unsupported");
        assert_eq!(s_unsup.exit_code, EXIT_UNSUPPORTED);

        let s_ps0_nosnap = run_batch(&[mk("ps_copydepth_0rtv", None, &ps_0rtv)], &cfg_none, &mut no_dev).unwrap();
        assert_eq!(s_ps0_nosnap.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_ps0_nosnap.items[0].reason_code, "missing_snapshot");
        assert_eq!(s_ps0_nosnap.exit_code, EXIT_MISSING_INPUT);

        // 3. Zero-byte synthetic input boundary -> MISSING_INPUT, EXIT_MISSING_INPUT (2), NEVER 0!
        let s_miss = run_batch(
            &[mk("zero_buf", Some(snap_zero_buf), &cs_ok), mk("runnable", Some(snap_ok), &cs_ok)],
            &cfg_none,
            &mut no_dev,
        )
        .unwrap();
        assert_eq!(s_miss.missing_input, 1);
        assert_eq!(s_miss.items[0].reason_code, "invalid_snapshot_boundary");
        assert_eq!(s_miss.exit_code, EXIT_MISSING_INPUT);

        // 4. Empty batch -> EXIT_FAIL (1), NEVER 0!
        let s_empty = run_batch(&[], &cfg_none, &mut no_dev).unwrap();
        assert_eq!(s_empty.exit_code, EXIT_FAIL);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn batch_regression_tightly_packed_vs_to_ps_linkage_and_tsv_cli_compat() {
        let root = temp_case_dir("vs_ps_tsv");

        // Tightly-packed PS (reg=2 has TEXCOORD0.xy + TEXCOORD9.z + SV_IsFrontFace.w)
        let ps_p = root.join("ps_tight.dxil");
        std::fs::write(
            &ps_p,
            make_synthetic_dxbc(
                0,
                0,
                0,
                0,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x3),
                    ("TEXCOORD", 0, 0, 2, 0x3, 0x3),
                    ("TEXCOORD", 9, 0, 2, 0x4, 0x4),
                    ("SV_IsFrontFace", 0, 9, 2, 0x8, 0x8),
                ],
                &[("SV_Target", 0, 64, 0, 0xF, 0x0)],
                1,
            ),
        )
        .unwrap();

        // Matching packed VS (supplies reg=0 SV_Position, reg=2 TEXCOORD0.xy + TEXCOORD9.z; does NOT need SV_IsFrontFace)
        let vs_good = root.join("vs_good.dxil");
        std::fs::write(
            &vs_good,
            make_synthetic_dxbc(
                1,
                0,
                0,
                0,
                &[],
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x0),
                    ("TEXCOORD", 0, 0, 2, 0x3, 0x0),
                    ("TEXCOORD", 9, 0, 2, 0x4, 0x0),
                ],
                2,
            ),
        )
        .unwrap();

        // Naive unpacked synthetic VS (puts TEXCOORD9 at reg=3 instead of reg=2.z!)
        let vs_bad = root.join("vs_bad.dxil");
        std::fs::write(
            &vs_bad,
            make_synthetic_dxbc(
                1,
                0,
                0,
                0,
                &[],
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x0),
                    ("TEXCOORD", 0, 0, 2, 0x3, 0x0),
                    ("TEXCOORD", 9, 0, 3, 0x1, 0x0),
                ],
                3,
            ),
        )
        .unwrap();

        // Minimal GFX snapshot
        let gsnap = root.join("gfx_snap");
        std::fs::create_dir_all(&gsnap).unwrap();
        std::fs::write(gsnap.join("rtv0_pre.bin"), vec![0u8; 4 * 4 * 8]).unwrap();
        std::fs::write(gsnap.join("rtv0_post.bin"), vec![0u8; 4 * 4 * 8]).unwrap();
        std::fs::write(
            gsnap.join("manifest.txt"),
            "# G6CAP1\nkey=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nname=PS_Tight\nwave=64\n\
             dispatch_kind=gfx\nvs_key=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\nhas_rect_gs=0\n\
             viewport=0,0,4,4,0,1\ndispatch_xyz=1,1,1\n\
             root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
             root_srv_slots=255,255,255,255,255,255\n\
             rtv=0,10,10,4,4,0,32,rtv0_pre.bin,rtv0_post.bin\n",
        )
        .unwrap();

        let tsv_p = root.join("batch.tsv");
        std::fs::write(
            &tsv_p,
            "# comment line\n\
             item_id\tunique_id\tfamily\tkey\tsnapshot\toracle_dxil\tcandidate_dxil\tvs_dxil\tuav_formats\n\
             ps_good_link\tuniq_ps1\tps_tight\taaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\tgfx_snap\tps_tight.dxil\tps_tight.dxil\tvs_good.dxil\t-\n\
             ps_bad_link\tuniq_ps2\tps_tight\taaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\tgfx_snap\tps_tight.dxil\tps_tight.dxil\tvs_bad.dxil\t-\n",
        )
        .unwrap();

        let items = parse_batch_tsv(&tsv_p, None, None, &[], &[], &[], false, false, None, 0).unwrap();
        assert_eq!(items.len(), 2);

        let mut no_dev = NoDeviceExecutor { backend_tag: "none".to_string() };
        let cfg = BatchRunConfig {
            backend_tag: "none".to_string(),
            report_dir: None,
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: true,
            rerun_failed_from: None,
        };
        let sum = run_batch(&items, &cfg, &mut no_dev).unwrap();
        assert_eq!(sum.items[0].status, ItemStatus::PendingCompare, "valid tight VS->PS linkage passes preflight");
        assert!(sum.items[0].isg1_tightly_packed);
        assert_eq!(sum.items[1].status, ItemStatus::Fail, "broken synthetic VS packing MUST be caught as FAIL");
        assert_eq!(sum.items[1].reason_code, "ps_vs_linkage_mismatch");
        assert_eq!(sum.exit_code, EXIT_FAIL);

        // Reject duplicate item_id in batch TSV
        let dup_tsv = root.join("dup.tsv");
        std::fs::write(&dup_tsv, "item_id\tkey\na\t11\na\t22\n").unwrap();
        assert!(parse_batch_tsv(&dup_tsv, None, None, &[], &[], &[], false, false, None, 0).is_err());

        // Single-shot CLI backward compatibility parse check
        let parsed = super::Cli::try_parse_from([
            "shader_verify",
            "--snapshot", "snap_dir",
            "--oracle-pak", "ora.pak",
            "--src-pak", "src.pak",
            "--key", "2b53ca687fa9a5e868fc6003627bc60e",
            "--backend", "hw",
            "--adapter-device-id", "7550",
            "--uav-unordered", "uav1=u32@cnt:uav0+0",
            "--uav-format", "uav2=67",
            "--bench-iters", "40",
            "--json-out", "out.json",
        ])
        .unwrap();
        assert_eq!(parsed.backend, "hw");
        assert_eq!(parsed.bench_iters, 40);
        assert_eq!(parsed.uav_unordered, vec!["uav1=u32@cnt:uav0+0"]);
        assert_eq!(parsed.uav_formats, vec!["uav2=67"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    // =========================================================================
    // Item 1: Cross-UAV Indirect-Index Permutation Equivalence (b690/ee48)
    // =========================================================================

    /// Helper: builds a clean-room `b690`/`ee48`-shaped 2D atlas fixture:
    /// - `uav5`: 4x4 R32_UINT index table (`id_base = 256`; values `< 256` are inline constants)
    /// - `uav3` & `uav4`: 16x16 R8_UINT tiled atlases (tile_w=4, tile_h=8 -> 4 tiles/row x 2 rows = 8 tile capacity)
    /// - `uav0`: 16-byte counter buffer (`uav0[0]` = allocated valid tile count)
    fn build_b690_style_atlas_fixture(
        logical_map: &[(usize, usize, u32)], // (x, y, raw_val_in_uav5)
        uav3_tiles: &[(usize, [u8; 32])],    // (physical_tile_id, 4x8 payload)
        uav4_tiles: &[(usize, [u8; 32])],    // (physical_tile_id, 4x8 payload)
        counter_u32: u32,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        // uav0: 16 bytes (counter at +0)
        let mut uav0 = vec![0u8; 16];
        uav0[0..4].copy_from_slice(&counter_u32.to_le_bytes());

        // uav5: 4x4 u32 (row_pitch = 16)
        let mut uav5 = vec![0u8; 4 * 4 * 4];
        for &(x, y, val) in logical_map {
            let off = (y * 4 + x) * 4;
            uav5[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }

        let write_atlas = |tiles: &[(usize, [u8; 32])]| -> Vec<u8> {
            let mut buf = vec![0xA5u8; 16 * 16]; // sentinel untouched pattern
            for &(pid, data) in tiles {
                let trow = pid / 4;
                let tcol = pid % 4;
                let x0 = tcol * 4;
                let y0 = trow * 8;
                for dy in 0..8 {
                    let dst = (y0 + dy) * 16 + x0;
                    buf[dst..dst + 4].copy_from_slice(&data[dy * 4..dy * 4 + 4]);
                }
            }
            buf
        };
        let uav3 = write_atlas(uav3_tiles);
        let uav4 = write_atlas(uav4_tiles);
        (uav0, uav5, uav3, uav4)
    }

    #[test]
    fn cross_uav_indirect_permutation_positive_and_all_negative_interceptions() {
        use crate::cross_uav::{
            CrossUavPermSpec, IndexTableView, LinkedPayloadView, PayloadLayoutSpec,
            evaluate_cross_uav_permutation,
        };

        let spec = CrossUavPermSpec::parse(
            "name=b690_tiles,idx=uav5,id_base=256,cnt=uav0+0,payload=uav3:atlas2d:4x8,payload=uav4:atlas2d:4x8,require_pool0=1",
        )
        .unwrap();
        assert_eq!(spec.id_base, 256);
        assert!(spec.require_pool0);
        assert_eq!(spec.payloads.len(), 2);

        // Distinct 4x8 tile payloads for logical tiles A=(1,0), B=(2,1), C=(0,3); inline constants at other coords
        let mut p3_a = [0u8; 32];
        let mut p3_b = [0u8; 32];
        let mut p3_c = [0u8; 32];
        let mut p4_a = [0u8; 32];
        let mut p4_b = [0u8; 32];
        let mut p4_c = [0u8; 32];
        for i in 0..32 {
            p3_a[i] = 0x10 + (i as u8);
            p3_b[i] = 0x40 + (i as u8);
            p3_c[i] = 0x70 + (i as u8);
            p4_a[i] = 0x20 + (i as u8);
            p4_b[i] = 0x50 + (i as u8);
            p4_c[i] = 0x80 + (i as u8);
        }

        // Oracle assigns: A -> pid 0 (256), B -> pid 1 (257), C -> pid 2 (258), inline(3,3) = 255
        let (_, ora_u5, ora_u3, ora_u4) = build_b690_style_atlas_fixture(
            &[(1, 0, 256), (2, 1, 257), (0, 3, 258), (3, 3, 255)],
            &[(0, p3_a), (1, p3_b), (2, p3_c)],
            &[(0, p4_a), (1, p4_b), (2, p4_c)],
            3,
        );

        let run_eval = |c_u5: &[u8], c_u3: &[u8], c_u4: &[u8], c_cnt: u32| {
            let idx_v = IndexTableView {
                label: "uav5".to_string(),
                oracle: &ora_u5,
                cand: c_u5,
                width: 4,
                height: 4,
                row_pitch: 16,
                elem_bytes: 4,
            };
            let pviews = vec![
                LinkedPayloadView {
                    label: "uav3".to_string(),
                    oracle: &ora_u3,
                    cand: c_u3,
                    width: 16,
                    height: 16,
                    row_pitch: 16,
                    bpp: 1,
                    layout: PayloadLayoutSpec::Atlas2D {
                        tile_w: 4,
                        tile_h: 8,
                        tiles_per_row: 4,
                    },
                    eval_fmt: None,
                },
                LinkedPayloadView {
                    label: "uav4".to_string(),
                    oracle: &ora_u4,
                    cand: c_u4,
                    width: 16,
                    height: 16,
                    row_pitch: 16,
                    bpp: 1,
                    layout: PayloadLayoutSpec::Atlas2D {
                        tile_w: 4,
                        tile_h: 8,
                        tiles_per_row: 4,
                    },
                    eval_fmt: None,
                },
            ];
            evaluate_cross_uav_permutation(&spec, &idx_v, Some((3, c_cnt)), &pviews).unwrap()
        };

        // Case 1: Identical -> PASS
        let r_id = run_eval(&ora_u5, &ora_u3, &ora_u4, 3);
        assert!(r_id.passed, "identical must pass: {:?}", r_id.fail_reasons);
        assert_eq!(r_id.permuted_tiles, 0);

        // Case 2: Legal cyclic ID permutation (A->2, B->0, C->1) in lockstep across uav5, uav3, uav4 -> PASS
        let (_, perm_u5, perm_u3, perm_u4) = build_b690_style_atlas_fixture(
            &[(1, 0, 258), (2, 1, 256), (0, 3, 257), (3, 3, 255)],
            &[(2, p3_a), (0, p3_b), (1, p3_c)],
            &[(2, p4_a), (0, p4_b), (1, p4_c)],
            3,
        );
        let r_perm = run_eval(&perm_u5, &perm_u3, &perm_u4, 3);
        assert!(r_perm.passed, "legal cross-UAV permutation must pass: {:?}", r_perm.fail_reasons);
        assert_eq!(r_perm.permuted_tiles, 3);
        assert_eq!(r_perm.allocated_tiles_oracle, 3);
        assert_eq!(r_perm.allocated_tiles_cand, 3);

        // Case 3: Cross-swapped / misbound payload (uav3 matches uav5 permutation, uav4 stays unpermuted!)
        // NOTE: Sorting uav3 and uav4 independently would FALSELY pass this; joint verifier MUST FAIL!
        let r_misbind = run_eval(&perm_u5, &perm_u3, &ora_u4, 3);
        assert!(!r_misbind.passed, "cross-swapped uav4 payload MUST fail!");
        assert_eq!(r_misbind.reason_code, "linked_payload_mismatch");
        assert_eq!(r_misbind.payload_tile_mismatches, 3);
        assert!(
            r_misbind.fail_reasons.iter().any(|s| s.contains("uav4")),
            "expected uav4 named in fail_reasons: {:?}",
            r_misbind.fail_reasons
        );

        // Case 4: OOB index (pid = 9 >= capacity 8) -> MUST FAIL
        let (_, oob_u5, _, _) = build_b690_style_atlas_fixture(
            &[(1, 0, 256 + 9), (2, 1, 256), (0, 3, 257), (3, 3, 255)],
            &[(0, p3_b), (1, p3_c)],
            &[(0, p4_b), (1, p4_c)],
            3,
        );
        let r_oob = run_eval(&oob_u5, &perm_u3, &perm_u4, 3);
        assert!(!r_oob.passed);
        assert_eq!(r_oob.reason_code, "oob_indirect_index");
        assert!(r_oob.oob_indices >= 1);

        // Case 5: Dangling index (counter = 4 while only 3 logical tiles allocated, OR sparse gap id 0,1,3) -> MUST FAIL
        let r_dang_cnt = run_eval(&perm_u5, &perm_u3, &perm_u4, 4);
        assert!(!r_dang_cnt.passed);
        assert!(r_dang_cnt.dangling_ids >= 1);

        let (_, gap_u5, gap_u3, gap_u4) = build_b690_style_atlas_fixture(
            &[(1, 0, 256), (2, 1, 257), (0, 3, 259), (3, 3, 255)], // pid=3 leaves pid=2 dangling!
            &[(0, p3_a), (1, p3_b), (3, p3_c)],
            &[(0, p4_a), (1, p4_b), (3, p4_c)],
            3,
        );
        let r_gap = run_eval(&gap_u5, &gap_u3, &gap_u4, 3);
        assert!(!r_gap.passed);
        assert!(r_gap.oob_indices >= 1 && r_gap.dangling_ids >= 1);

        // Case 6: Duplicate ID (two logical tiles point to same pid=0) -> MUST FAIL
        let (_, dup_u5, _, _) = build_b690_style_atlas_fixture(
            &[(1, 0, 256), (2, 1, 256), (0, 3, 257), (3, 3, 255)],
            &[(0, p3_b), (1, p3_c)],
            &[(0, p4_b), (1, p4_c)],
            3,
        );
        let r_dup = run_eval(&dup_u5, &perm_u3, &perm_u4, 3);
        assert!(!r_dup.passed);
        assert_eq!(r_dup.reason_code, "duplicate_indirect_id");
        assert!(r_dup.duplicate_ids >= 1);

        // Case 7: Missing logical tile (tile C=(0,3) dropped to inline constant 0) -> MUST FAIL
        let (_, miss_u5, miss_u3, miss_u4) = build_b690_style_atlas_fixture(
            &[(1, 0, 257), (2, 1, 256), (0, 3, 0), (3, 3, 255)],
            &[(1, p3_a), (0, p3_b)],
            &[(1, p4_a), (0, p4_b)],
            2,
        );
        let r_miss = run_eval(&miss_u5, &miss_u3, &miss_u4, 2);
        assert!(!r_miss.passed);
        assert_eq!(r_miss.missing_tile_allocations, 1);

        // Case 8: Single-byte payload mismatch inside permuted tile -> MUST FAIL
        let mut bad_byte_u3 = perm_u3.clone();
        bad_byte_u3[0] ^= 0x01; // flip 1 bit inside pid=0 (logical tile B)
        let r_1byte = run_eval(&perm_u5, &bad_byte_u3, &perm_u4, 3);
        assert!(!r_1byte.passed);
        assert_eq!(r_1byte.reason_code, "linked_payload_mismatch");
        assert_eq!(r_1byte.payload_tile_mismatches, 1);
        assert_eq!(r_1byte.payload_byte_mismatches, 1);

        // Case 9: Inline constant mismatch at non-allocated tile (3,3) -> MUST FAIL
        let mut bad_inline_u5 = perm_u5.clone();
        let off_33 = (3 * 4 + 3) * 4;
        bad_inline_u5[off_33..off_33 + 4].copy_from_slice(&254u32.to_le_bytes());
        let r_inl = run_eval(&bad_inline_u5, &perm_u3, &perm_u4, 3);
        assert!(!r_inl.passed);
        assert_eq!(r_inl.reason_code, "inline_value_mismatch");
        assert_eq!(r_inl.inline_mismatches, 1);

        // Case 10: Stray corruption in untouched unallocated tail tile (pid=5) -> MUST FAIL
        let mut bad_tail_u4 = perm_u4.clone();
        let tail_off = 8 * 16 + 4; // trow=1, tcol=1 -> pid=5
        bad_tail_u4[tail_off] ^= 0xFF;
        let r_tail = run_eval(&perm_u5, &perm_u3, &bad_tail_u4, 3);
        assert!(!r_tail.passed);
        assert_eq!(r_tail.reason_code, "untouched_tail_mismatch");
        assert_eq!(r_tail.untouched_tail_mismatches, 1);
    }

    #[test]
    fn cross_uav_batch_and_standalone_missing_pool0_never_passes() {
        use crate::cross_uav::run_standalone_cross_uav_manifest;

        let root = temp_case_dir("cross_uav_pool0");

        let mut p3_a = [0u8; 32];
        let mut p3_b = [0u8; 32];
        let mut p4_a = [0u8; 32];
        let mut p4_b = [0u8; 32];
        for i in 0..32 {
            p3_a[i] = 0x11 + i as u8;
            p3_b[i] = 0x66 + i as u8;
            p4_a[i] = 0x33 + i as u8;
            p4_b[i] = 0x99 + i as u8;
        }
        let (ora_u0, ora_u5, ora_u3, ora_u4) = build_b690_style_atlas_fixture(
            &[(0, 0, 256), (2, 2, 257), (3, 1, 255)],
            &[(0, p3_a), (1, p3_b)],
            &[(0, p4_a), (1, p4_b)],
            2,
        );
        let (cnd_u0, cnd_u5, cnd_u3, cnd_u4) = build_b690_style_atlas_fixture(
            &[(0, 0, 257), (2, 2, 256), (3, 1, 255)],
            &[(1, p3_a), (0, p3_b)],
            &[(1, p4_a), (0, p4_b)],
            2,
        );

        // 1. Standalone manifest with require_pool0=1 & pool0_atlas_present=0 -> MUST return MISSING_INPUT (never PASS!)
        std::fs::write(root.join("u0_ora.bin"), &ora_u0).unwrap();
        std::fs::write(root.join("u0_cnd.bin"), &cnd_u0).unwrap();
        std::fs::write(root.join("u5_ora.bin"), &ora_u5).unwrap();
        std::fs::write(root.join("u5_cnd.bin"), &cnd_u5).unwrap();
        std::fs::write(root.join("u3_ora.bin"), &ora_u3).unwrap();
        std::fs::write(root.join("u3_cnd.bin"), &cnd_u3).unwrap();
        std::fs::write(root.join("u4_ora.bin"), &ora_u4).unwrap();
        std::fs::write(root.join("u4_cnd.bin"), &cnd_u4).unwrap();

        let mk_manifest = |pool0_flag: u8, u4_cnd_name: &str| {
            format!(
                "# G6CROSSUAV1\ngroup=b690_fixture\nid_base=256\nsentinel=none\n\
                 require_pool0=1\npool0_atlas_present={pool0_flag}\ndense=1\ncheck_tail=1\n\
                 counter=u0_ora.bin,u0_cnd.bin,0\n\
                 index=uav5,4,4,16,4,u5_ora.bin,u5_cnd.bin\n\
                 payload=uav3,atlas2d,4,8,4,16,16,16,1,none,u3_ora.bin,u3_cnd.bin\n\
                 payload=uav4,atlas2d,4,8,4,16,16,16,1,none,u4_ora.bin,{u4_cnd_name}\n"
            )
        };
        let man_no_pool0 = root.join("no_pool0.txt");
        std::fs::write(&man_no_pool0, mk_manifest(0, "u4_cnd.bin")).unwrap();
        let res_no_pool0 = run_standalone_cross_uav_manifest(&man_no_pool0).unwrap();
        assert!(!res_no_pool0.passed);
        assert!(res_no_pool0.missing_input);
        assert_eq!(res_no_pool0.reason_code, "missing_pool0_bindless_atlas");

        let man_ok = root.join("ok_perm.txt");
        std::fs::write(&man_ok, mk_manifest(1, "u4_cnd.bin")).unwrap();
        let res_ok = run_standalone_cross_uav_manifest(&man_ok).unwrap();
        assert!(res_ok.passed, "expected PASS on complete pool0 + legal perm: {:?}", res_ok.fail_reasons);
        assert_eq!(res_ok.permuted_tiles, 2);

        let man_misbind = root.join("misbind.txt");
        std::fs::write(&man_misbind, mk_manifest(1, "u4_ora.bin")).unwrap();
        let res_misbind = run_standalone_cross_uav_manifest(&man_misbind).unwrap();
        assert!(!res_misbind.passed);
        assert!(!res_misbind.missing_input);
        assert_eq!(res_misbind.reason_code, "linked_payload_mismatch");

        // 2. Full batch integration: snapshot WITHOUT pool0 (<327680) MUST block as MISSING_INPUT (exit 2),
        //    while snapshot WITH pool0 SRV + legal cross-UAV permutation PASSES (exit 0)!
        let cs_dx = root.join("b690_cs.dxil");
        std::fs::write(&cs_dx, make_synthetic_dxbc(5, 0, 0, SFI0_RESOURCE_DESCRIPTOR_HEAP, &[], &[], 77)).unwrap();

        let write_b690_snap = |dir: &Path, include_pool0: bool| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("u0_pre.bin"), vec![0u8; 16]).unwrap();
            std::fs::write(dir.join("u3_pre.bin"), vec![0xA5u8; 256]).unwrap();
            std::fs::write(dir.join("u4_pre.bin"), vec![0xA5u8; 256]).unwrap();
            std::fs::write(dir.join("u5_pre.bin"), vec![0u8; 64]).unwrap();
            let mut m = String::from(
                "# G6CAP1\nkey=b690dcdb564a9e2589e317b5f33c6962\nname=CS_GenerateShadowMasks_Fixture\n\
                 wave=64\ndispatch_kind=direct\ndispatch_xyz=4,4,1\n\
                 root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
                 root_srv_slots=255,255,255,255,255,255\n",
            );
            if include_pool0 {
                std::fs::write(dir.join("pool0_shadow_atlas.bin"), vec![1u8; 64]).unwrap();
                m.push_str("slot=4096,0,3,41,4,41,4,4,1,1,0,0,0,0,0,0,0,16,64,pool0_shadow_atlas.bin,-,5768,1\n");
            }
            m.push_str(
                "slot=627666,1,1,0,1,42,16,1,1,1,0,4,0,0,0,0,0,16,16,u0_pre.bin,-,5768,2\n\
                 slot=627671,1,3,62,4,62,16,16,1,1,0,0,0,0,0,0,0,16,256,u3_pre.bin,-,5768,3\n\
                 slot=627672,1,3,62,4,62,16,16,1,1,0,0,0,0,0,0,0,16,256,u4_pre.bin,-,5768,4\n\
                 slot=627673,1,3,42,4,42,4,4,1,1,0,0,0,0,0,0,0,16,64,u5_pre.bin,-,5768,5\n",
            );
            std::fs::write(dir.join("manifest.txt"), m).unwrap();
        };

        let snap_no_pool0 = root.join("snap_no_pool0");
        let snap_with_pool0 = root.join("snap_with_pool0");
        write_b690_snap(&snap_no_pool0, false);
        write_b690_snap(&snap_with_pool0, true);

        let xspec = "name=b690,idx=uav3,id_base=256,cnt=uav0+0,payload=uav1:atlas2d:4x8,payload=uav2:atlas2d:4x8,require_pool0=1".to_string();
        let mk_item = |id: &str, snap: PathBuf| BatchItemSpec {
            item_id: id.to_string(),
            unique_id: Some(format!("uniq_{id}")),
            family: Some("shadowmask".to_string()),
            key: Some("b690dcdb564a9e2589e317b5f33c6962".to_string()),
            snapshot: Some(snap),
            oracle_pak: None,
            oracle_dxil: Some(cs_dx.clone()),
            src_pak: None,
            candidate_dxil: Some(cs_dx.clone()),
            vs_dxil: None,
            ps_dxil: None,
            uav_unordered: vec![],
            uav_cross_perm: vec![xspec.clone()],
            uav_formats: vec![],
            oracle_live_post: false,
            unordered_u32: false,
            gfx_depth_func: None,
            out_dir: None,
            dump_top_diffs: 0,
        };

        let ora_map = BTreeMap::from([
            (627666, ora_u0.clone()),
            (627671, ora_u3.clone()),
            (627672, ora_u4.clone()),
            (627673, ora_u5.clone()),
        ]);
        let cnd_map = BTreeMap::from([
            (627666, cnd_u0.clone()),
            (627671, cnd_u3.clone()),
            (627672, cnd_u4.clone()),
            (627673, cnd_u5.clone()),
        ]);
        let mut exec = FixtureReplayExecutor {
            backend_tag: "hw".to_string(),
            exec_mode: "test_fixture_hw".to_string(),
            warp_mode: false,
            outputs_by_item: BTreeMap::from([
                ("b690_with_pool0".to_string(), (ora_map.clone(), cnd_map.clone())),
                ("b690_no_pool0".to_string(), (ora_map, cnd_map)),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let cfg = BatchRunConfig {
            backend_tag: "hw".to_string(),
            report_dir: None,
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: false,
            rerun_failed_from: None,
        };

        let s_miss = run_batch(&[mk_item("b690_no_pool0", snap_no_pool0)], &cfg, &mut exec).unwrap();
        assert_eq!(s_miss.exit_code, EXIT_MISSING_INPUT);
        assert_eq!(s_miss.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_miss.items[0].reason_code, "missing_pool0_bindless_atlas");
        assert_eq!(exec.exec_counts.get("b690_no_pool0").copied().unwrap_or(0), 0);

        let s_pass = run_batch(&[mk_item("b690_with_pool0", snap_with_pool0)], &cfg, &mut exec).unwrap();
        assert_eq!(s_pass.exit_code, EXIT_ALL_PASS);
        assert_eq!(s_pass.items[0].status, ItemStatus::Pass);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cross_uav_linear_stride_with_sentinel_and_float_payload_gate() {
        use crate::cross_uav::{
            CrossUavPermSpec, IndexTableView, LinkedPayloadView, PayloadLayoutSpec,
            evaluate_cross_uav_permutation,
        };

        let spec = CrossUavPermSpec::parse(
            "name=linear_tiles,idx=uav5,id_base=0,sentinel=0xFFFFFFFF,cnt=uav0+0,payload=uav3:stride:8:fmt=41,payload=uav4:stride:4",
        )
        .unwrap();
        assert_eq!(spec.sentinel, Some(u32::MAX));
        assert_eq!(spec.id_base, 0);

        let pack_u32 = |xs: &[u32]| -> Vec<u8> { xs.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let pack_f32 = |xs: &[f32]| -> Vec<u8> { xs.iter().flat_map(|v| v.to_le_bytes()).collect() };

        // 4 logical tiles: tile0=sentinel, tile1->pid0, tile2->pid1, tile3=sentinel
        let ora_idx = pack_u32(&[u32::MAX, 0, 1, u32::MAX]);
        let perm_idx = pack_u32(&[u32::MAX, 1, 0, u32::MAX]);
        let ora_p3 = pack_f32(&[0.25, 0.50, 0.75, 1.00, 0.0, 0.0]); // 3 slots of 2xf32 (slot 2 untouched)
        let perm_p3_ok = pack_f32(&[0.75, 1.00, 0.2500001, 0.50, 0.0, 0.0]); // tiny float eps passes §7.4
        let perm_p3_bad = pack_f32(&[0.75, 1.00, 0.0, 0.50, 0.0, 0.0]); // dark black dot 0.25 -> 0.0 FAILS!
        let ora_p4 = pack_u32(&[0xAAAA, 0xBBBB, 0]);
        let perm_p4 = pack_u32(&[0xBBBB, 0xAAAA, 0]);

        let eval = |cidx: &[u8], cp3: &[u8], cp4: &[u8]| {
            let iv = IndexTableView {
                label: "uav5".to_string(),
                oracle: &ora_idx,
                cand: cidx,
                width: 4,
                height: 1,
                row_pitch: 16,
                elem_bytes: 4,
            };
            let pv = vec![
                LinkedPayloadView {
                    label: "uav3".to_string(),
                    oracle: &ora_p3,
                    cand: cp3,
                    width: 1,
                    height: 1,
                    row_pitch: 0,
                    bpp: 4,
                    layout: PayloadLayoutSpec::LinearStride {
                        stride_bytes: 8,
                        base_byte_offset: 0,
                    },
                    eval_fmt: Some(41),
                },
                LinkedPayloadView {
                    label: "uav4".to_string(),
                    oracle: &ora_p4,
                    cand: cp4,
                    width: 1,
                    height: 1,
                    row_pitch: 0,
                    bpp: 4,
                    layout: PayloadLayoutSpec::LinearStride {
                        stride_bytes: 4,
                        base_byte_offset: 0,
                    },
                    eval_fmt: None,
                },
            ];
            evaluate_cross_uav_permutation(&spec, &iv, Some((2, 2)), &pv).unwrap()
        };

        let r_ok = eval(&perm_idx, &perm_p3_ok, &perm_p4);
        assert!(r_ok.passed, "legal 1D permutation + float eps should pass: {:?}", r_ok.fail_reasons);
        assert_eq!(r_ok.permuted_tiles, 2);

        let r_bad_f = eval(&perm_idx, &perm_p3_bad, &perm_p4);
        assert!(!r_bad_f.passed, "float black-dot payload error must fail");
        assert_eq!(r_bad_f.reason_code, "linked_payload_mismatch");

        let r_bad_swap = eval(&perm_idx, &perm_p3_ok, &ora_p4);
        assert!(!r_bad_swap.passed, "cross-swapped uav4 linear payload must fail");
        assert_eq!(r_bad_swap.reason_code, "linked_payload_mismatch");
    }

    // =========================================================================
    // Item 2: 0-RTV PS (DSV-only & UAV-only) Preflight, Contract & Regression
    // =========================================================================

    #[test]
    fn zero_rtv_ps_dsv_only_and_uav_only_positive_negative_and_unrun_defer() {
        use crate::replay::DSV_OUTPUT_KEY;

        let root = temp_case_dir("zero_rtv_ps");
        let rep_dir = root.join("reports");

        // Upstream synthetic VS matching SV_Position + TEXCOORD0.xy
        let vs_p = root.join("vs_pass.dxil");
        std::fs::write(
            &vs_p,
            make_synthetic_dxbc(
                1,
                0,
                0,
                0,
                &[],
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x0),
                    ("TEXCOORD", 0, 0, 1, 0x3, 0x0),
                ],
                1,
            ),
        )
        .unwrap();

        // 1) Explicit SV_Depth 0-RTV PS (e.g. PS_copyDepth)
        let ps_copy_depth = root.join("ps_copy_depth.dxil");
        std::fs::write(
            &ps_copy_depth,
            make_synthetic_dxbc(
                0,
                0,
                0,
                SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x3),
                    ("TEXCOORD", 0, 0, 1, 0x3, 0x3),
                ],
                &[("SV_Depth", 0, 65, u32::MAX, 0x1, 0x0)],
                2,
            ),
        )
        .unwrap();

        // 2) 0-RTV PS with no SV_Depth (covers BOTH PS_CascadeShadows_fade fixed-depth DSV-only AND PS_VoxelizeVisiblity UAV-only)
        let ps_uav_or_fade = root.join("ps_zero_rtv_uav_or_fade.dxil");
        std::fs::write(
            &ps_uav_or_fade,
            make_synthetic_dxbc(
                0,
                0,
                0,
                SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x3),
                    ("TEXCOORD", 0, 0, 1, 0x3, 0x3),
                ],
                &[],
                3,
            ),
        )
        .unwrap();

        // Build clean-room 4x4 R32F depth buffer (reverse-Z depth values around 0.25..0.85)
        let mut depth_ora = vec![0u8; 4 * 4 * 4];
        for i in 0..16 {
            let d = 0.25f32 + (i as f32) * 0.03;
            depth_ora[i * 4..i * 4 + 4].copy_from_slice(&d.to_le_bytes());
        }
        let mut depth_bad = depth_ora.clone();
        depth_bad[0..4].copy_from_slice(&0.0f32.to_le_bytes()); // dropped depth pixel -> MUST FAIL!

        // Build clean-room 4x4 R32_UINT voxel UAV buffer
        let uav_ora: Vec<u8> = (1u32..=16).flat_map(|v| (v * 0x101).to_le_bytes()).collect();
        let mut uav_bad = uav_ora.clone();
        uav_bad[12..16].copy_from_slice(&0xDEADBEEFu32.to_le_bytes());

        // Snapshot A: DSV-only (PS_copyDepth & PS_CascadeShadows_fade)
        let snap_dsv = root.join("snap_dsv_only");
        std::fs::create_dir_all(&snap_dsv).unwrap();
        std::fs::write(snap_dsv.join("dsv_pre.bin"), &depth_ora).unwrap();
        std::fs::write(snap_dsv.join("dsv_post.bin"), &depth_ora).unwrap();
        std::fs::write(
            snap_dsv.join("manifest.txt"),
            "# G6CAP1\nkey=11111111111111111111111111111111\nname=PS_copyDepth\nwave=64\n\
             dispatch_kind=gfx\nvs_key=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nhas_rect_gs=0\n\
             viewport=0,0,4,4,0,1\ndispatch_xyz=1,1,1\n\
             root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
             root_srv_slots=255,255,255,255,255,255\n\
             dsv=39,40,4,4,0,16,1,dsv_pre.bin,dsv_post.bin\n",
        )
        .unwrap();

        // Snapshot B: UAV-only (PS_VoxelizeVisiblity)
        let snap_uav = root.join("snap_uav_only");
        std::fs::create_dir_all(&snap_uav).unwrap();
        std::fs::write(snap_uav.join("uav_pre.bin"), &uav_ora).unwrap();
        std::fs::write(
            snap_uav.join("manifest.txt"),
            "# G6CAP1\nkey=22222222222222222222222222222222\nname=PS_VoxelizeVisiblity\nwave=64\n\
             dispatch_kind=gfx\nvs_key=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nhas_rect_gs=0\n\
             viewport=0,0,4,4,0,1\ndispatch_xyz=1,1,1\n\
             root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
             root_srv_slots=255,255,255,255,255,255\n\
             slot=500,1,3,42,4,42,4,4,1,1,0,0,0,0,0,0,0,16,64,uav_pre.bin,-\n",
        )
        .unwrap();

        // Snapshot C: Invalid 0-RTV snapshot with NEITHER DSV NOR UAV -> MUST return MISSING_INPUT!
        let snap_empty_0rtv = root.join("snap_empty_0rtv");
        std::fs::create_dir_all(&snap_empty_0rtv).unwrap();
        std::fs::write(
            snap_empty_0rtv.join("manifest.txt"),
            "# G6CAP1\nkey=33333333333333333333333333333333\nname=PS_NoOut\nwave=64\n\
             dispatch_kind=gfx\nvs_key=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nhas_rect_gs=0\n\
             viewport=0,0,4,4,0,1\ndispatch_xyz=1,1,1\n\
             root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
             root_srv_slots=255,255,255,255,255,255\n",
        )
        .unwrap();

        let mk = |id: &str, snap: &Path, ps: &Path, live_post: bool| BatchItemSpec {
            item_id: id.to_string(),
            unique_id: Some(format!("uniq_{id}")),
            family: Some("zero_rtv_ps".to_string()),
            key: Some("11111111111111111111111111111111".to_string()),
            snapshot: Some(snap.to_path_buf()),
            oracle_pak: None,
            oracle_dxil: Some(ps.to_path_buf()),
            src_pak: None,
            candidate_dxil: Some(ps.to_path_buf()),
            vs_dxil: Some(vs_p.clone()),
            ps_dxil: None,
            uav_unordered: vec![],
            uav_cross_perm: vec![],
            uav_formats: vec![],
            oracle_live_post: live_post,
            unordered_u32: false,
            gfx_depth_func: None,
            out_dir: None,
            dump_top_diffs: 0,
        };

        // Part 1: Offline preflight-only (no GPU/WARP) MUST mark valid DSV-only & UAV-only as PENDING_COMPARE (NEVER PASS!),
        //         and missing DSV / missing outputs / missing post_file as MISSING_INPUT!
        let mut no_dev = NoDeviceExecutor { backend_tag: "none".to_string() };
        let cfg_pf = BatchRunConfig {
            backend_tag: "none".to_string(),
            report_dir: Some(rep_dir.clone()),
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: true,
            rerun_failed_from: None,
        };
        let pf_items = vec![
            mk("pf_dsv_explicit", &snap_dsv, &ps_copy_depth, false),
            mk("pf_dsv_fade", &snap_dsv, &ps_uav_or_fade, false),
            mk("pf_uav_only", &snap_uav, &ps_uav_or_fade, false),
            mk("pf_depth_missing_dsv", &snap_uav, &ps_copy_depth, false), // SV_Depth PS given UAV-only snap!
            mk("pf_empty_0rtv", &snap_empty_0rtv, &ps_uav_or_fade, false),
            mk("pf_uav_missing_post", &snap_uav, &ps_uav_or_fade, true), // --oracle-live-post without slot post_file!
        ];
        let s_pf = run_batch(&pf_items, &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_pf.passed, 0, "preflight-only must NEVER mark PASS");
        assert_eq!(s_pf.pending_compare, 3);
        assert_eq!(s_pf.missing_input, 3);
        assert_eq!(s_pf.exit_code, EXIT_MISSING_INPUT);
        let by_pf: BTreeMap<_, _> = s_pf.items.iter().map(|i| (i.item_id.as_str(), i)).collect();
        assert_eq!(by_pf["pf_dsv_explicit"].status, ItemStatus::PendingCompare);
        assert_eq!(by_pf["pf_dsv_explicit"].ps_output_mode, "zero_rtv_dsv_explicit:dsv_only");
        assert_eq!(by_pf["pf_dsv_fade"].status, ItemStatus::PendingCompare);
        assert_eq!(by_pf["pf_dsv_fade"].ps_output_mode, "zero_rtv_uav_or_fixed_depth:dsv_only");
        assert_eq!(by_pf["pf_uav_only"].status, ItemStatus::PendingCompare);
        assert_eq!(by_pf["pf_uav_only"].ps_output_mode, "zero_rtv_uav_or_fixed_depth:uav_only");
        assert_eq!(by_pf["pf_depth_missing_dsv"].status, ItemStatus::MissingInput);
        assert_eq!(by_pf["pf_depth_missing_dsv"].reason_code, "missing_dsv_for_depth_ps");
        assert_eq!(by_pf["pf_empty_0rtv"].status, ItemStatus::MissingInput);
        assert_eq!(by_pf["pf_empty_0rtv"].reason_code, "missing_zero_rtv_outputs");
        assert_eq!(by_pf["pf_uav_missing_post"].status, ItemStatus::MissingInput);
        assert_eq!(by_pf["pf_uav_missing_post"].reason_code, "missing_post_file");

        // Part 2: CPU fixture execution verifying BOTH DSV-only & UAV-only PASS on match and FAIL on single-pixel drift!
        let mut exec = FixtureReplayExecutor {
            backend_tag: "hw".to_string(),
            exec_mode: "test_fixture_hw".to_string(),
            warp_mode: false,
            outputs_by_item: BTreeMap::from([
                (
                    "dsv_pass".to_string(),
                    (
                        BTreeMap::from([(DSV_OUTPUT_KEY, depth_ora.clone())]),
                        BTreeMap::from([(DSV_OUTPUT_KEY, depth_ora.clone())]),
                    ),
                ),
                (
                    "dsv_fail".to_string(),
                    (
                        BTreeMap::from([(DSV_OUTPUT_KEY, depth_ora.clone())]),
                        BTreeMap::from([(DSV_OUTPUT_KEY, depth_bad)]),
                    ),
                ),
                (
                    "uav_pass".to_string(),
                    (
                        BTreeMap::from([(500, uav_ora.clone())]),
                        BTreeMap::from([(500, uav_ora.clone())]),
                    ),
                ),
                (
                    "uav_fail".to_string(),
                    (
                        BTreeMap::from([(500, uav_ora.clone())]),
                        BTreeMap::from([(500, uav_bad)]),
                    ),
                ),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let cfg_run = BatchRunConfig {
            backend_tag: "hw".to_string(),
            report_dir: Some(rep_dir),
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: false,
            rerun_failed_from: None,
        };
        let run_items = vec![
            mk("dsv_pass", &snap_dsv, &ps_copy_depth, false),
            mk("dsv_fail", &snap_dsv, &ps_copy_depth, false),
            mk("uav_pass", &snap_uav, &ps_uav_or_fade, false),
            mk("uav_fail", &snap_uav, &ps_uav_or_fade, false),
        ];
        let s_run = run_batch(&run_items, &cfg_run, &mut exec).unwrap();
        assert_eq!(s_run.passed, 2);
        assert_eq!(s_run.failed, 2);
        assert_eq!(s_run.exit_code, EXIT_FAIL);
        let by_r: BTreeMap<_, _> = s_run.items.iter().map(|i| (i.item_id.as_str(), i)).collect();
        assert_eq!(by_r["dsv_pass"].status, ItemStatus::Pass);
        assert_eq!(by_r["dsv_fail"].status, ItemStatus::Fail);
        assert_eq!(by_r["dsv_fail"].reason_code, "metric_mismatch");
        assert_eq!(by_r["uav_pass"].status, ItemStatus::Pass);
        assert_eq!(by_r["uav_fail"].status, ItemStatus::Fail);
        assert_eq!(by_r["uav_fail"].reason_code, "metric_mismatch");

        let _ = std::fs::remove_dir_all(&root);
    }

    // =========================================================================
    // Item 3: Shared VS / GS Stream-Out Contract & Readback Verification
    // =========================================================================

    /// Helper: builds a synthetic DXBC with explicit `comp_type` per signature element and optional GS PSV0 fields.
    fn make_typed_dxbc(
        dxil_kind: u16,
        gs_psv: Option<(u32, u32, u32, u16)>, // (in_prim, out_topo, stream_mask, max_verts)
        isg_elems: &[(&str, u32, u32, u32, u32, u8, u8)], // (name, idx, sv, comp_type, reg, mask, rw_mask)
        osg_elems: &[(&str, u32, u32, u32, u32, u8, u8)],
        salt: u32,
    ) -> Vec<u8> {
        let mut parts: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        let mut dxil = vec![0u8; 28];
        let ver: u32 = ((dxil_kind as u32) << 16) | (6 << 4) | 6;
        dxil[0..4].copy_from_slice(&ver.to_le_bytes());
        dxil[24..28].copy_from_slice(&salt.to_le_bytes());
        parts.push((*b"DXIL", dxil));

        let mut psv0 = vec![0u8; 52];
        psv0[0..4].copy_from_slice(&48u32.to_le_bytes());
        psv0[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        psv0[28] = dxil_kind as u8;
        if let Some((ip, ot, sm, mv)) = gs_psv {
            psv0[4..8].copy_from_slice(&ip.to_le_bytes());
            psv0[8..12].copy_from_slice(&ot.to_le_bytes());
            psv0[12..16].copy_from_slice(&sm.to_le_bytes());
            psv0[30..32].copy_from_slice(&mv.to_le_bytes());
        }
        parts.push((*b"PSV0", psv0));
        parts.push((*b"SFI0", SFI0_RESOURCE_DESCRIPTOR_HEAP.to_le_bytes().to_vec()));

        let build_sig = |elems: &[(&str, u32, u32, u32, u32, u8, u8)]| -> Vec<u8> {
            let mut buf = Vec::new();
            let header_end = 8 + elems.len() * 32;
            buf.extend_from_slice(&(elems.len() as u32).to_le_bytes());
            buf.extend_from_slice(&8u32.to_le_bytes());
            let mut str_pool = Vec::new();
            for &(name, sem_idx, sys_val, ctype, reg, mask, rw_mask) in elems {
                let noff = (header_end + str_pool.len()) as u32;
                str_pool.extend_from_slice(name.as_bytes());
                str_pool.push(0);
                buf.extend_from_slice(&0u32.to_le_bytes());
                buf.extend_from_slice(&noff.to_le_bytes());
                buf.extend_from_slice(&sem_idx.to_le_bytes());
                buf.extend_from_slice(&sys_val.to_le_bytes());
                buf.extend_from_slice(&ctype.to_le_bytes());
                buf.extend_from_slice(&reg.to_le_bytes());
                let mrw = u32::from(mask) | (u32::from(rw_mask) << 8);
                buf.extend_from_slice(&mrw.to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes());
            }
            buf.extend_from_slice(&str_pool);
            while buf.len() % 4 != 0 {
                buf.push(0);
            }
            buf
        };
        if !isg_elems.is_empty() {
            parts.push((*b"ISG1", build_sig(isg_elems)));
        }
        if !osg_elems.is_empty() {
            parts.push((*b"OSG1", build_sig(osg_elems)));
        }

        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        let off_pos = out.len();
        out.resize(off_pos + parts.len() * 4, 0);
        for (i, (tag, body)) in parts.iter().enumerate() {
            let po = out.len() as u32;
            out[off_pos + i * 4..off_pos + i * 4 + 4].copy_from_slice(&po.to_le_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
        }
        let total = out.len() as u32;
        out[24..28].copy_from_slice(&total.to_le_bytes());
        out
    }

    #[test]
    fn vs_and_gs_shared_stream_out_contract_readback_positive_and_negative() {
        use crate::preflight::{DxilStage, inspect_dxbc_static};
        use crate::stream_out::{
            SO_OUTPUT_KEY, StreamOutContract, evaluate_stream_out_readback,
            pack_stream_out_readback, run_standalone_stream_out_manifest,
        };

        let root = temp_case_dir("vs_gs_so");

        // 1) Real GS_VoxelizeGeneric-shaped GS (mixed f32 + u32 OSG1: SV_Position.xyzw + TEXCOORD0.x[u32] + TEXCOORD1.xy[f32])
        //    Stride = (4 + 1 + 2) * 4 = 28 bytes/vertex
        let gs_ora_bytes = make_typed_dxbc(
            2,
            Some((3, 5, 1, 3)),
            &[("SV_Position", 0, 1, 3, 0, 0xF, 0x7), ("TEXCOORD", 0, 0, 3, 1, 0x3, 0x3)],
            &[
                ("SV_Position", 0, 1, 3, 0, 0xF, 0x0),
                ("TEXCOORD", 0, 0, 1, 1, 0x1, 0x0), // u32!
                ("TEXCOORD", 1, 0, 3, 2, 0x3, 0x0), // f32x2!
            ],
            1,
        );
        let gs_cnd_ok_bytes = make_typed_dxbc(
            2,
            Some((3, 5, 1, 3)),
            &[("SV_Position", 0, 1, 3, 0, 0xF, 0x7), ("TEXCOORD", 0, 0, 3, 1, 0x3, 0x3)],
            &[
                ("SV_Position", 0, 1, 3, 0, 0xF, 0x0),
                ("TEXCOORD", 0, 0, 1, 1, 0x1, 0x0),
                ("TEXCOORD", 1, 0, 3, 2, 0x3, 0x0),
            ],
            2,
        );
        // Broken GS candidate A: changes TEXCOORD0 comp_type u32 -> f32 (SO contract mismatch!)
        let gs_cnd_bad_osg = make_typed_dxbc(
            2,
            Some((3, 5, 1, 3)),
            &[("SV_Position", 0, 1, 3, 0, 0xF, 0x7), ("TEXCOORD", 0, 0, 3, 1, 0x3, 0x3)],
            &[
                ("SV_Position", 0, 1, 3, 0, 0xF, 0x0),
                ("TEXCOORD", 0, 0, 3, 1, 0x1, 0x0), // drifted comp_type!
                ("TEXCOORD", 1, 0, 3, 2, 0x3, 0x0),
            ],
            3,
        );
        // Broken GS candidate B: changes PSV0 max_vertex_count 3 -> 6 (GS PSV0 contract mismatch!)
        let gs_cnd_bad_psv = make_typed_dxbc(
            2,
            Some((3, 5, 1, 6)),
            &[("SV_Position", 0, 1, 3, 0, 0xF, 0x7), ("TEXCOORD", 0, 0, 3, 1, 0x3, 0x3)],
            &[
                ("SV_Position", 0, 1, 3, 0, 0xF, 0x0),
                ("TEXCOORD", 0, 0, 1, 1, 0x1, 0x0),
                ("TEXCOORD", 1, 0, 3, 2, 0x3, 0x0),
            ],
            4,
        );
        // Matching upstream VS for GS (and standalone VS Stream-Out test; includes non-contiguous mask 0b1011!)
        let vs_for_gs_bytes = make_typed_dxbc(
            1,
            None,
            &[("SV_VertexID", 0, 6, 1, 0, 0x1, 0x1)],
            &[
                ("SV_Position", 0, 1, 3, 0, 0xF, 0x0),
                ("TEXCOORD", 0, 0, 3, 1, 0x3, 0x0),
            ],
            5,
        );
        let vs_noncontig_bytes = make_typed_dxbc(
            1,
            None,
            &[],
            &[
                ("SV_Position", 0, 1, 3, 0, 0xF, 0x0),
                ("TEXCOORD", 0, 0, 3, 1, 0b1011, 0x0), // x,y + w -> splits into 2 contiguous SO entries!
            ],
            6,
        );

        let nc_info = inspect_dxbc_static(&vs_noncontig_bytes).unwrap();
        let nc_contract = StreamOutContract::from_osg1(DxilStage::Vertex, &nc_info.osg1, 0).unwrap();
        assert_eq!(nc_contract.entries.len(), 3, "non-contiguous mask 0b1011 must split cleanly");
        assert_eq!(nc_contract.vertex_stride_bytes, (4 + 2 + 1) * 4);

        let gs_info = inspect_dxbc_static(&gs_ora_bytes).unwrap();
        let gs_contract = StreamOutContract::from_osg1(DxilStage::Geometry, &gs_info.osg1, 0).unwrap();
        assert_eq!(gs_contract.vertex_stride_bytes, 28);
        assert_eq!(gs_contract.entries.len(), 3);

        // Build 3 emitted GS vertices (84 bytes filled + 28 bytes untouched zero tail = 112 B)
        let pack_gs_verts = |verts: &[([f32; 4], u32, [f32; 2])], tail_byte: u8| -> Vec<u8> {
            let mut raw = Vec::new();
            for &(pos, tag, uv) in verts {
                for f in pos { raw.extend_from_slice(&f.to_le_bytes()); }
                raw.extend_from_slice(&tag.to_le_bytes());
                for f in uv { raw.extend_from_slice(&f.to_le_bytes()); }
            }
            let filled = raw.len() as u64;
            raw.resize(112, tail_byte);
            pack_stream_out_readback(filled, &raw)
        };
        let v_ora = [
            ([0.1, 0.2, 0.3, 1.0], 0x1001, [0.25, 0.75]),
            ([0.4, 0.5, 0.6, 1.0], 0x1002, [0.50, 0.50]),
            ([0.7, 0.8, 0.9, 1.0], 0x1003, [0.75, 0.25]),
        ];
        let v_eps = [
            ([0.1000001, 0.2, 0.3, 1.0], 0x1001, [0.25, 0.75]),
            ([0.4, 0.5, 0.6, 1.0], 0x1002, [0.50, 0.50]),
            ([0.7, 0.8, 0.9, 1.0], 0x1003, [0.75, 0.25]),
        ];
        let v_bad_int = [
            ([0.1, 0.2, 0.3, 1.0], 0x1001, [0.25, 0.75]),
            ([0.4, 0.5, 0.6, 1.0], 0x9999, [0.50, 0.50]), // int tag mismatch!
            ([0.7, 0.8, 0.9, 1.0], 0x1003, [0.75, 0.25]),
        ];
        let v_bad_flt = [
            ([0.1, 0.2, 0.3, 1.0], 0x1001, [0.25, 0.75]),
            ([0.4, 0.5, 0.6, 1.0], 0x1002, [0.55, 0.50]), // float drift 0.05 > 1e-3!
            ([0.7, 0.8, 0.9, 1.0], 0x1003, [0.75, 0.25]),
        ];
        let so_ora = pack_gs_verts(&v_ora, 0);
        let so_ok = pack_gs_verts(&v_eps, 0);
        let so_bad_int = pack_gs_verts(&v_bad_int, 0);
        let so_bad_flt = pack_gs_verts(&v_bad_flt, 0);
        let so_bad_cnt = pack_gs_verts(&v_ora[..2], 0);
        let so_bad_tail = pack_gs_verts(&v_ora, 0xCC);
        let so_empty = pack_stream_out_readback(0, &[0u8; 112]);

        // Direct comparator checks (positive + all negative cases)
        assert!(evaluate_stream_out_readback(&gs_contract, &so_ora, &so_ok, true, true).unwrap().passed);
        let r_int = evaluate_stream_out_readback(&gs_contract, &so_ora, &so_bad_int, true, true).unwrap();
        assert!(!r_int.passed && r_int.reason_code == "so_integer_mismatch");
        let r_flt = evaluate_stream_out_readback(&gs_contract, &so_ora, &so_bad_flt, true, true).unwrap();
        assert!(!r_flt.passed && r_flt.reason_code == "so_attribute_mismatch");
        let r_cnt = evaluate_stream_out_readback(&gs_contract, &so_ora, &so_bad_cnt, true, true).unwrap();
        assert!(!r_cnt.passed && r_cnt.reason_code == "so_filled_size_mismatch");
        let r_tail = evaluate_stream_out_readback(&gs_contract, &so_ora, &so_bad_tail, true, true).unwrap();
        assert!(!r_tail.passed && r_tail.reason_code == "so_untouched_tail_mismatch");
        let r_zero = evaluate_stream_out_readback(&gs_contract, &so_empty, &so_empty, true, true).unwrap();
        assert!(!r_zero.passed && r_zero.reason_code == "so_zero_vertices_emitted");

        // Batch & standalone manifest integration for BOTH VS and GS
        let gs_ora_p = root.join("gs_ora.dxil");
        let gs_ok_p = root.join("gs_ok.dxil");
        let gs_bad_osg_p = root.join("gs_bad_osg.dxil");
        let gs_bad_psv_p = root.join("gs_bad_psv.dxil");
        let vs_p = root.join("vs_for_gs.dxil");
        std::fs::write(&gs_ora_p, &gs_ora_bytes).unwrap();
        std::fs::write(&gs_ok_p, &gs_cnd_ok_bytes).unwrap();
        std::fs::write(&gs_bad_osg_p, &gs_cnd_bad_osg).unwrap();
        std::fs::write(&gs_bad_psv_p, &gs_cnd_bad_psv).unwrap();
        std::fs::write(&vs_p, &vs_for_gs_bytes).unwrap();

        let snap_gs = root.join("snap_gs_so");
        std::fs::create_dir_all(&snap_gs).unwrap();
        std::fs::write(
            snap_gs.join("manifest.txt"),
            "# G6CAP1\nkey=11111111111111111111111111111111\nname=GS_VoxelizeGeneric\nwave=64\n\
             dispatch_kind=gs_so\nso_vertex_count=3\nso_topology=triangle\nso_max_output_bytes=256\n\
             root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
             root_srv_slots=255,255,255,255,255,255\n",
        )
        .unwrap();
        let snap_vs = root.join("snap_vs_so");
        std::fs::create_dir_all(&snap_vs).unwrap();
        std::fs::write(
            snap_vs.join("manifest.txt"),
            "# G6CAP1\nkey=22222222222222222222222222222222\nname=VS_VoxelizeGeneric\nwave=64\n\
             dispatch_kind=vs_so\nso_vertex_count=3\nso_topology=triangle\nso_max_output_bytes=256\n\
             root_words=0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
             root_srv_slots=255,255,255,255,255,255\n",
        )
        .unwrap();

        let vs_vert_bytes: Vec<u8> = [0.1f32, 0.2, 0.3, 1.0, 0.5, 0.6]
            .iter()
            .cycle()
            .take(18)
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let so_vs_ora = pack_stream_out_readback(vs_vert_bytes.len() as u64, &vs_vert_bytes);

        let mk_so = |id: &str, snap: Option<PathBuf>, ora: &Path, cnd: &Path, vs_opt: Option<PathBuf>| BatchItemSpec {
            item_id: id.to_string(),
            unique_id: Some(format!("uniq_{id}")),
            family: Some("stream_out".to_string()),
            key: Some("11111111111111111111111111111111".to_string()),
            snapshot: snap,
            oracle_pak: None,
            oracle_dxil: Some(ora.to_path_buf()),
            src_pak: None,
            candidate_dxil: Some(cnd.to_path_buf()),
            vs_dxil: vs_opt,
            ps_dxil: None,
            uav_unordered: vec![],
            uav_cross_perm: vec![],
            uav_formats: vec![],
            oracle_live_post: false,
            unordered_u32: false,
            gfx_depth_func: None,
            out_dir: None,
            dump_top_diffs: 0,
        };

        // Offline preflight-only: valid VS & GS -> PENDING_COMPARE (NEVER PASS!), bad OSG1/PSV0 -> FAIL, GS without VS -> MISSING_INPUT
        let mut no_dev = NoDeviceExecutor { backend_tag: "none".to_string() };
        let cfg_pf = BatchRunConfig {
            backend_tag: "none".to_string(),
            report_dir: None,
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: true,
            rerun_failed_from: None,
        };
        let pf_sum = run_batch(
            &[
                mk_so("vs_pf", Some(snap_vs.clone()), &vs_p, &vs_p, None),
                mk_so("gs_pf", Some(snap_gs.clone()), &gs_ora_p, &gs_ok_p, Some(vs_p.clone())),
                mk_so("gs_bad_osg", Some(snap_gs.clone()), &gs_ora_p, &gs_bad_osg_p, Some(vs_p.clone())),
                mk_so("gs_bad_psv", Some(snap_gs.clone()), &gs_ora_p, &gs_bad_psv_p, Some(vs_p.clone())),
                mk_so("gs_no_vs", Some(snap_gs.clone()), &gs_ora_p, &gs_ok_p, None),
            ],
            &cfg_pf,
            &mut no_dev,
        )
        .unwrap();
        let by_pf: BTreeMap<_, _> = pf_sum.items.iter().map(|i| (i.item_id.as_str(), i)).collect();
        assert_eq!(by_pf["vs_pf"].status, ItemStatus::PendingCompare);
        assert_eq!(by_pf["gs_pf"].status, ItemStatus::PendingCompare);
        assert_eq!(by_pf["gs_bad_osg"].status, ItemStatus::Fail);
        assert_eq!(by_pf["gs_bad_osg"].reason_code, "so_osg1_contract_mismatch");
        assert_eq!(by_pf["gs_bad_psv"].status, ItemStatus::Fail);
        assert_eq!(by_pf["gs_bad_psv"].reason_code, "gs_psv0_contract_mismatch");
        assert_eq!(by_pf["gs_no_vs"].status, ItemStatus::MissingInput);
        assert_eq!(by_pf["gs_no_vs"].reason_code, "missing_vs_for_gs_so");

        // CPU fixture replay: VS PASS + GS PASS + GS int FAIL
        let mut exec = FixtureReplayExecutor {
            backend_tag: "warp".to_string(),
            exec_mode: "test_fixture_so".to_string(),
            warp_mode: true,
            outputs_by_item: BTreeMap::from([
                ("vs_ok".to_string(), (BTreeMap::from([(SO_OUTPUT_KEY, so_vs_ora.clone())]), BTreeMap::from([(SO_OUTPUT_KEY, so_vs_ora)]))),
                ("gs_ok".to_string(), (BTreeMap::from([(SO_OUTPUT_KEY, so_ora.clone())]), BTreeMap::from([(SO_OUTPUT_KEY, so_ok.clone())]))),
                ("gs_fail".to_string(), (BTreeMap::from([(SO_OUTPUT_KEY, so_ora.clone())]), BTreeMap::from([(SO_OUTPUT_KEY, so_bad_int)]))),
            ]),
            exec_counts: BTreeMap::new(),
        };
        let cfg_run = BatchRunConfig {
            backend_tag: "warp".to_string(),
            report_dir: None,
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: false,
            rerun_failed_from: None,
        };
        let r_sum = run_batch(
            &[
                mk_so("vs_ok", Some(snap_vs), &vs_p, &vs_p, None),
                mk_so("gs_ok", Some(snap_gs.clone()), &gs_ora_p, &gs_ok_p, Some(vs_p.clone())),
                mk_so("gs_fail", Some(snap_gs), &gs_ora_p, &gs_ok_p, Some(vs_p)),
            ],
            &cfg_run,
            &mut exec,
        )
        .unwrap();
        assert_eq!(r_sum.passed, 2);
        assert_eq!(r_sum.failed, 1);
        assert_eq!(r_sum.items[0].status, ItemStatus::Pass);
        assert_eq!(r_sum.items[1].status, ItemStatus::Pass);
        assert_eq!(r_sum.items[2].status, ItemStatus::Fail);
        assert_eq!(r_sum.items[2].reason_code, "so_integer_mismatch");

        // Standalone manifest CLI verifier check
        std::fs::write(root.join("so_ora.bin"), &so_ora).unwrap();
        std::fs::write(root.join("so_ok.bin"), &so_ok).unwrap();
        let man_p = root.join("so_pass.txt");
        std::fs::write(
            &man_p,
            "# G6STREAMOUT1\noracle_dxil=gs_ora.dxil\ncandidate_dxil=gs_ok.dxil\nstream=0\n\
             require_non_empty=1\ncheck_tail=1\noracle_so_bin=so_ora.bin\ncandidate_so_bin=so_ok.bin\n",
        )
        .unwrap();
        let mres = run_standalone_stream_out_manifest(&man_p).unwrap();
        assert!(mres.passed, "standalone SO manifest should pass: {:?}", mres.fail_reasons);

        let _ = std::fs::remove_dir_all(&root);
    }

    // =========================================================================
    // Item 4: Mesh Shader (MS) Capability Classification, Contract & Foliage Fixture
    // =========================================================================

    fn make_synthetic_ms_dxbc(
        payload_bytes: u32,
        max_verts: u16,
        max_prims: u16,
        topo: u8,
        num_threads: [u32; 3],
        min_wave: u32,
        max_wave: u32,
        sfi0: u64,
        osg_elems: &[(&str, u32, u32, u32, u32, u8)], // (name, sem_idx, sys_val, comp_type, reg, mask)
        psg_elems: &[(&str, u32, u32, u32, u32, u8)],
        salt: u32,
    ) -> Vec<u8> {
        let mut parts: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        let mut dxil = vec![0u8; 28];
        let ver: u32 = (13u32 << 16) | (6 << 4) | 6; // stage=13 (MS) sm6.6
        dxil[0..4].copy_from_slice(&ver.to_le_bytes());
        dxil[24..28].copy_from_slice(&salt.to_le_bytes());
        parts.push((*b"DXIL", dxil));

        // 4B RuntimeInfoSize (48) + 48B PSVRuntimeInfo2 = 52 bytes
        let mut psv0 = vec![0u8; 52];
        psv0[0..4].copy_from_slice(&48u32.to_le_bytes());
        psv0[4..8].copy_from_slice(&1024u32.to_le_bytes()); // GroupSharedBytesUsed
        psv0[12..16].copy_from_slice(&payload_bytes.to_le_bytes());
        psv0[16..18].copy_from_slice(&max_verts.to_le_bytes());
        psv0[18..20].copy_from_slice(&max_prims.to_le_bytes());
        psv0[20..24].copy_from_slice(&min_wave.to_le_bytes());
        psv0[24..28].copy_from_slice(&max_wave.to_le_bytes());
        psv0[28] = 13; // ShaderStage = Mesh
        psv0[30] = psg_elems.len() as u8;
        psv0[31] = topo;
        psv0[40..44].copy_from_slice(&num_threads[0].to_le_bytes());
        psv0[44..48].copy_from_slice(&num_threads[1].to_le_bytes());
        psv0[48..52].copy_from_slice(&num_threads[2].to_le_bytes());
        parts.push((*b"PSV0", psv0));

        parts.push((*b"SFI0", sfi0.to_le_bytes().to_vec()));

        let build_sig = |elems: &[(&str, u32, u32, u32, u32, u8)]| -> Vec<u8> {
            let mut buf = Vec::new();
            let header_end = 8 + elems.len() * 32;
            buf.extend_from_slice(&(elems.len() as u32).to_le_bytes());
            buf.extend_from_slice(&8u32.to_le_bytes());
            let mut str_pool = Vec::new();
            for &(name, sem_idx, sys_val, comp_type, reg, mask) in elems {
                let noff = (header_end + str_pool.len()) as u32;
                str_pool.extend_from_slice(name.as_bytes());
                str_pool.push(0);
                buf.extend_from_slice(&0u32.to_le_bytes());
                buf.extend_from_slice(&noff.to_le_bytes());
                buf.extend_from_slice(&sem_idx.to_le_bytes());
                buf.extend_from_slice(&sys_val.to_le_bytes());
                buf.extend_from_slice(&comp_type.to_le_bytes());
                buf.extend_from_slice(&reg.to_le_bytes());
                buf.extend_from_slice(&u32::from(mask).to_le_bytes());
                buf.extend_from_slice(&0u32.to_le_bytes());
            }
            buf.extend_from_slice(&str_pool);
            while buf.len() % 4 != 0 {
                buf.push(0);
            }
            buf
        };
        parts.push((*b"OSG1", build_sig(osg_elems)));
        parts.push((*b"PSG1", build_sig(psg_elems)));

        let mut out = Vec::new();
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
        let off_pos = out.len();
        out.resize(off_pos + parts.len() * 4, 0);
        for (i, (tag, body)) in parts.iter().enumerate() {
            let po = out.len() as u32;
            out[off_pos + i * 4..off_pos + i * 4 + 4].copy_from_slice(&po.to_le_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
        }
        let total = out.len() as u32;
        out[24..28].copy_from_slice(&total.to_le_bytes());
        out
    }

    #[test]
    fn mesh_shader_contract_classification_and_foliage_fixture_positive_and_negative() {
        use crate::mesh_contract::{
            MeshletContract, evaluate_meshlet_output, pack_meshlet_output,
            run_standalone_mesh_fixture_manifest,
        };
        use crate::preflight::{DxilStage, SFI0_WAVE_OPS, inspect_dxbc_static};

        let root = temp_case_dir("ms_contract_foliage");
        let rep_dir = root.join("reports");

        // Tightly-packed vegetation GBuffer 3RTV MS outputs:
        //   v0 = SV_Position (f32x4)
        //   v1.xy = TEXCOORD0 (UV f32x2), v1.zw = TEXCOORD1 (wind phase f32x2) [tightly packed!]
        //   v2.xyz = NORMAL0 (f32x3), v2.w = COLOR0 (u32x1 packed foliage alpha/lod tag)
        let foliage_osg = [
            ("SV_Position", 0, 1, 3, 0, 0xF),
            ("TEXCOORD", 0, 0, 3, 1, 0x3),
            ("TEXCOORD", 1, 0, 3, 1, 0xC),
            ("NORMAL", 0, 0, 3, 2, 0x7),
            ("COLOR", 0, 0, 1, 2, 0x8),
        ];
        let foliage_psg = [
            ("SV_CullPrimitive", 0, 25, 1, u32::MAX, 0x1),
            ("TEXCOORD", 8, 0, 1, 3, 0x1), // per-prim leaf cluster id
        ];

        let ms_ora_p = root.join("ms_foliage_ora.dxil");
        let ms_cand_ok_p = root.join("ms_foliage_ok.dxil");
        let ms_bad_psv_p = root.join("ms_foliage_bad_psv.dxil");
        let ms_bad_osg_p = root.join("ms_foliage_bad_osg.dxil");
        let ms_as_p = root.join("ms_with_as_payload.dxil");
        let ms_rt_p = root.join("ms_with_rt11.dxil");
        let ms_w64_p = root.join("ms_w64.dxil");
        let ps_ok_p = root.join("ps_gbuffer_ok.dxil");
        let ps_bad_link_p = root.join("ps_gbuffer_bad_link.dxil");

        std::fs::write(
            &ms_ora_p,
            make_synthetic_ms_dxbc(
                0,
                128,
                128,
                2,
                [128, 1, 1],
                0,
                0,
                SFI0_WAVE_OPS | SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &foliage_osg,
                &foliage_psg,
                1,
            ),
        )
        .unwrap();
        std::fs::write(
            &ms_cand_ok_p,
            make_synthetic_ms_dxbc(
                0,
                128,
                128,
                2,
                [128, 1, 1],
                0,
                0,
                SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &foliage_osg,
                &foliage_psg,
                2,
            ),
        )
        .unwrap();
        std::fs::write(
            &ms_bad_psv_p,
            make_synthetic_ms_dxbc(
                0,
                96, // max_verts drift 128 -> 96!
                128,
                2,
                [128, 1, 1],
                0,
                0,
                0,
                &foliage_osg,
                &foliage_psg,
                3,
            ),
        )
        .unwrap();
        let bad_osg = [
            ("SV_Position", 0, 1, 3, 0, 0xF),
            ("TEXCOORD", 0, 0, 3, 1, 0x3),
            ("TEXCOORD", 1, 0, 3, 5, 0x3), // moved out of tightly-packed v1.zw -> v5.xy!
            ("NORMAL", 0, 0, 3, 2, 0x7),
            ("COLOR", 0, 0, 1, 2, 0x8),
        ];
        std::fs::write(
            &ms_bad_osg_p,
            make_synthetic_ms_dxbc(0, 128, 128, 2, [128, 1, 1], 0, 0, 0, &bad_osg, &foliage_psg, 4),
        )
        .unwrap();
        std::fs::write(
            &ms_as_p,
            make_synthetic_ms_dxbc(64, 128, 128, 2, [128, 1, 1], 0, 0, 0, &foliage_osg, &[], 5),
        )
        .unwrap();
        std::fs::write(
            &ms_rt_p,
            make_synthetic_ms_dxbc(
                0,
                128,
                128,
                2,
                [128, 1, 1],
                0,
                0,
                SFI0_RAYTRACING_TIER_1_1,
                &foliage_osg,
                &[],
                6,
            ),
        )
        .unwrap();
        std::fs::write(
            &ms_w64_p,
            make_synthetic_ms_dxbc(0, 128, 128, 2, [128, 1, 1], 64, 64, 0, &foliage_osg, &[], 7),
        )
        .unwrap();

        // Downstream vegetation GBuffer 3RTV PS (matching MS.OSG1+PSG1 vs mismatched register)
        std::fs::write(
            &ps_ok_p,
            make_synthetic_dxbc(
                0,
                0,
                0,
                0,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x3),
                    ("TEXCOORD", 0, 0, 1, 0x3, 0x3),
                    ("TEXCOORD", 1, 0, 1, 0xC, 0xC),
                    ("NORMAL", 0, 0, 2, 0x7, 0x7),
                    ("TEXCOORD", 8, 0, 3, 0x1, 0x1),
                ],
                &[
                    ("SV_Target", 0, 64, 0, 0xF, 0x0),
                    ("SV_Target", 1, 64, 1, 0xF, 0x0),
                    ("SV_Target", 2, 64, 2, 0xF, 0x0),
                ],
                8,
            ),
        )
        .unwrap();
        std::fs::write(
            &ps_bad_link_p,
            make_synthetic_dxbc(
                0,
                0,
                0,
                0,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0x3),
                    ("TEXCOORD", 1, 0, 4, 0x3, 0x3), // expects TEXCOORD1@v4, MS emits @v1.zw!
                ],
                &[("SV_Target", 0, 64, 0, 0xF, 0x0)],
                9,
            ),
        )
        .unwrap();

        // 1) Verify PSV0/OSG1/PSG1 parsing & capability triage in batch mode (zero GPU/WARP)
        let ora_info = inspect_dxbc_static(&std::fs::read(&ms_ora_p).unwrap()).unwrap();
        assert_eq!(ora_info.stage, DxilStage::Mesh);
        assert!(ora_info.osg1_tightly_packed);
        assert!(ora_info.uses_wave_ops());
        assert_eq!(ora_info.psg1.len(), 2);
        let msi = ora_info.ms_info.unwrap();
        assert_eq!(msi.payload_size_bytes, 0);
        assert_eq!(msi.max_output_vertices, 128);
        assert_eq!(msi.max_output_primitives, 128);
        assert_eq!(msi.output_topology, 2);
        assert_eq!(msi.num_threads, [128, 1, 1]);

        let mk_ms = |id: &str, ora: &Path, cand: &Path, ps: Option<PathBuf>| BatchItemSpec {
            item_id: id.to_string(),
            unique_id: Some(format!("uniq_{id}")),
            family: Some("foliage_ms".to_string()),
            key: Some("11111111111111111111111111111111".to_string()),
            snapshot: None,
            oracle_pak: None,
            oracle_dxil: Some(ora.to_path_buf()),
            src_pak: None,
            candidate_dxil: Some(cand.to_path_buf()),
            vs_dxil: None,
            ps_dxil: ps,
            uav_unordered: vec![],
            uav_cross_perm: vec![],
            uav_formats: vec![],
            oracle_live_post: false,
            unordered_u32: false,
            gfx_depth_func: None,
            out_dir: None,
            dump_top_diffs: 0,
        };

        let mut no_dev_warp = NoDeviceExecutor { backend_tag: "warp".to_string() };
        let cfg_pf = BatchRunConfig {
            backend_tag: "warp".to_string(),
            report_dir: Some(rep_dir.clone()),
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: true,
            rerun_failed_from: None,
        };
        let sum = run_batch(
            &[
                mk_ms("ms_standalone_ok", &ms_ora_p, &ms_cand_ok_p, Some(ps_ok_p.clone())),
                mk_ms("ms_bad_psv", &ms_ora_p, &ms_bad_psv_p, None),
                mk_ms("ms_bad_osg", &ms_ora_p, &ms_bad_osg_p, None),
                mk_ms("ms_bad_ps_link", &ms_ora_p, &ms_cand_ok_p, Some(ps_bad_link_p.clone())),
                mk_ms("ms_as_payload", &ms_as_p, &ms_as_p, None),
                mk_ms("ms_rt11", &ms_rt_p, &ms_rt_p, None),
                mk_ms("ms_warp_w64", &ms_w64_p, &ms_w64_p, None),
            ],
            &cfg_pf,
            &mut no_dev_warp,
        )
        .unwrap();
        let by: BTreeMap<_, _> = sum.items.iter().map(|i| (i.item_id.as_str(), i)).collect();
        assert_eq!(by["ms_standalone_ok"].status, ItemStatus::UnsupportedStage);
        assert_eq!(by["ms_standalone_ok"].reason_code, "ms_dispatch_mesh_unsupported");
        assert!(!by["ms_standalone_ok"].needs_hw);
        let ok_rep = std::fs::read_to_string(rep_dir.join("ms_standalone_ok.json")).unwrap();
        assert!(ok_rep.contains("\"contract_ready\":true"));
        assert!(ok_rep.contains("\"replay_capability\":\"standalone_dispatch_mesh_no_as\""));
        assert!(ok_rep.contains("\"osg1_tightly_packed\":true"));

        assert_eq!(by["ms_bad_psv"].status, ItemStatus::Fail);
        assert_eq!(by["ms_bad_psv"].reason_code, "ms_contract_mismatch");
        assert_eq!(by["ms_bad_osg"].status, ItemStatus::Fail);
        assert_eq!(by["ms_bad_osg"].reason_code, "ms_contract_mismatch");
        assert_eq!(by["ms_bad_ps_link"].status, ItemStatus::Fail);
        assert_eq!(by["ms_bad_ps_link"].reason_code, "ms_ps_linkage_mismatch");
        assert_eq!(by["ms_as_payload"].status, ItemStatus::UnsupportedStage);
        assert_eq!(by["ms_as_payload"].reason_code, "ms_as_payload_replay_unsupported");
        assert_eq!(by["ms_rt11"].status, ItemStatus::UnsupportedCapability);
        assert_eq!(by["ms_rt11"].reason_code, "rayquery_tlas_replay_unsupported");
        assert!(by["ms_rt11"].needs_hw);
        assert_eq!(by["ms_warp_w64"].status, ItemStatus::UnsupportedCapability);
        assert_eq!(by["ms_warp_w64"].reason_code, "warp_wavesize_unsupported");
        assert!(by["ms_warp_w64"].needs_hw);

        // 2) Clean-room minimal foliage leaf-card meshlet fixture (6 verts, 4 tris, 1 culled)
        let contract = MeshletContract::from_dxbc(&ora_info).unwrap();
        assert_eq!(contract.vertex_stride_bytes, 48); // 4+2+2+3+1 = 12 dwords = 48B
        assert_eq!(contract.prim_stride_bytes, 4); // TEXCOORD8 u32x1 = 4B

        let build_foliage_verts = |uv_delta: f32, tag_delta: u32| -> Vec<u8> {
            let mut b = Vec::with_capacity(6 * 48);
            for v in 0..6u32 {
                let x = (v % 3) as f32 * 0.5;
                let y = (v / 3) as f32 * 0.5;
                let z = 0.25f32;
                let w = 1.0f32;
                let u = x + if v == 0 { uv_delta } else { 0.0 };
                let vv = y;
                let wp0 = 0.125f32;
                let wp1 = 0.25f32;
                let nx = 0.0f32;
                let ny = 1.0f32;
                let nz = 0.0f32;
                let color_tag = 0x00FF_1000u32 + v + if v == 2 { tag_delta } else { 0 };
                for f in [x, y, z, w, u, vv, wp0, wp1, nx, ny, nz] {
                    b.extend_from_slice(&f.to_le_bytes());
                }
                b.extend_from_slice(&color_tag.to_le_bytes());
            }
            b
        };
        let tris: Vec<u32> = vec![
            0, 1, 3, // tri 0 alive
            1, 4, 3, // tri 1 alive
            1, 2, 4, // tri 2 alive
            2, 5, 4, // tri 3 culled back-face
        ];
        let cull = [0u8, 0, 0, 1];
        let pattrs: Vec<u8> = [10u32, 10, 11, 99]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();

        let ora_bin = pack_meshlet_output(6, 4, &build_foliage_verts(0.0, 0), &tris, Some(&cull), Some(&pattrs));
        let ok_bin = pack_meshlet_output(6, 4, &build_foliage_verts(1e-6, 0), &tris, Some(&cull), Some(&pattrs));

        let r_pass = evaluate_meshlet_output("foliage_card", &contract, &ora_bin, &ok_bin, true);
        assert!(r_pass.passed, "foliage meshlet within §7.4 eps should pass: {:?}", r_pass.fail_reasons);
        assert_eq!(r_pass.alive_prims, 3);
        assert_eq!(r_pass.culled_prims, 1);

        // Negative A: SetMeshOutputCounts overflow (vert_count=129 > max=128)
        let ovf_bin = pack_meshlet_output(129, 0, &vec![0u8; 129 * 48], &[], None, None);
        let r_ovf = evaluate_meshlet_output("foliage_ovf", &contract, &ora_bin, &ovf_bin, true);
        assert!(!r_ovf.passed);
        assert_eq!(r_ovf.reason_code, "meshlet_output_count_overflow");

        // Negative B: Empty meshlet (0 verts / 0 prims) with require_non_empty=true
        let empty_bin = pack_meshlet_output(0, 0, &[], &[], None, None);
        let r_empty = evaluate_meshlet_output("foliage_empty", &contract, &empty_bin, &empty_bin, true);
        assert!(!r_empty.passed);
        assert_eq!(r_empty.reason_code, "meshlet_empty_output");

        // Negative C: Output count mismatch (5 verts vs 6 verts)
        let v5_bin = pack_meshlet_output(5, 3, &build_foliage_verts(0.0, 0)[..5 * 48], &tris[..9], Some(&cull[..3]), Some(&pattrs[..12]));
        let r_cnt = evaluate_meshlet_output("foliage_cnt", &contract, &ora_bin, &v5_bin, true);
        assert!(!r_cnt.passed);
        assert_eq!(r_cnt.reason_code, "meshlet_output_count_mismatch");

        // Negative D: OOB primitive vertex index (index 7 >= vert_count 6)
        let mut oob_tris = tris.clone();
        oob_tris[1] = 7;
        let oob_bin = pack_meshlet_output(6, 4, &build_foliage_verts(0.0, 0), &oob_tris, Some(&cull), Some(&pattrs));
        let r_oob = evaluate_meshlet_output("foliage_oob", &contract, &ora_bin, &oob_bin, true);
        assert!(!r_oob.passed);
        assert_eq!(r_oob.reason_code, "meshlet_oob_prim_index");

        // Negative E: SV_CullPrimitive mismatch (tri 3 un-culled in candidate)
        let bad_cull = [0u8, 0, 0, 0];
        let cull_bin = pack_meshlet_output(6, 4, &build_foliage_verts(0.0, 0), &tris, Some(&bad_cull), Some(&pattrs));
        let r_cull = evaluate_meshlet_output("foliage_cull", &contract, &ora_bin, &cull_bin, true);
        assert!(!r_cull.passed);
        assert_eq!(r_cull.reason_code, "meshlet_cull_mask_mismatch");

        // Negative F: Topology swap on alive triangle (winding flip 0,3,1 vs 0,1,3)
        let mut swap_tris = tris.clone();
        swap_tris.swap(1, 2);
        let swap_bin = pack_meshlet_output(6, 4, &build_foliage_verts(0.0, 0), &swap_tris, Some(&cull), Some(&pattrs));
        let r_topo = evaluate_meshlet_output("foliage_topo", &contract, &ora_bin, &swap_bin, true);
        assert!(!r_topo.passed);
        assert_eq!(r_topo.reason_code, "meshlet_topology_mismatch");

        // Negative G: Float UV drift > §7.4 tolerance
        let bad_flt_bin = pack_meshlet_output(6, 4, &build_foliage_verts(0.05, 0), &tris, Some(&cull), Some(&pattrs));
        let r_flt = evaluate_meshlet_output("foliage_flt", &contract, &ora_bin, &bad_flt_bin, true);
        assert!(!r_flt.passed);
        assert_eq!(r_flt.reason_code, "meshlet_vertex_attr_mismatch");

        // Negative H: Integer COLOR0 1-bit flip
        let bad_int_bin = pack_meshlet_output(6, 4, &build_foliage_verts(0.0, 1), &tris, Some(&cull), Some(&pattrs));
        let r_int = evaluate_meshlet_output("foliage_int", &contract, &ora_bin, &bad_int_bin, true);
        assert!(!r_int.passed);
        assert_eq!(r_int.reason_code, "meshlet_vertex_int_mismatch");

        // Negative I: Standalone manifest with missing index pool -> MISSING_INPUT (NEVER PASS!)
        std::fs::write(root.join("ora_mesh.bin"), &ora_bin).unwrap();
        std::fs::write(root.join("ok_mesh.bin"), &ok_bin).unwrap();
        let man_ok = root.join("mesh_ok.txt");
        let man_miss = root.join("mesh_miss_pool.txt");
        std::fs::write(
            &man_ok,
            "# G6MESHFIX1\nname=foliage_card_ok\noracle_dxil=ms_foliage_ora.dxil\ncandidate_dxil=ms_foliage_ok.dxil\n\
             ps_dxil=ps_gbuffer_ok.dxil\nmeshlet_header_present=1\nvertex_pool_present=1\nindex_pool_present=1\n\
             dispatch_xyz=1,1,1\noracle_mesh_bin=ora_mesh.bin\ncandidate_mesh_bin=ok_mesh.bin\n",
        )
        .unwrap();
        std::fs::write(
            &man_miss,
            "# G6MESHFIX1\nname=foliage_card_miss\noracle_dxil=ms_foliage_ora.dxil\ncandidate_dxil=ms_foliage_ok.dxil\n\
             meshlet_header_present=1\nvertex_pool_present=1\nindex_pool_present=0\n\
             dispatch_xyz=1,1,1\noracle_mesh_bin=ora_mesh.bin\ncandidate_mesh_bin=ok_mesh.bin\n",
        )
        .unwrap();
        let m_ok = run_standalone_mesh_fixture_manifest(&man_ok).unwrap();
        assert!(m_ok.passed, "standalone foliage mesh fixture should pass: {:?}", m_ok.fail_reasons);
        let m_miss = run_standalone_mesh_fixture_manifest(&man_miss).unwrap();
        assert!(m_miss.missing_input && !m_miss.passed);
        assert_eq!(m_miss.reason_code, "missing_meshlet_capture_input");

        let _ = std::fs::remove_dir_all(&root);
    }

    // =========================================================================
    // Round 2 Item 1: Selective pool0 real-input receiver (b690/ee48) & negative rejections
    // =========================================================================

    #[test]
    fn selective_pool0_receiver_positive_and_all_negative_rejections() {
        use crate::pool0_input::{
            VIEW_DIM_TEX2D, VIEW_DIM_TEX2D_ARRAY, resolve_shadowmask_b690_pool0_requirements,
            validate_captured_slot_integrity, validate_selective_pool0_bindings,
        };
        use crate::snapshot::CaptureSnapshot;

        let root = temp_case_dir("r2_pool0_receiver");
        let cs_dx = root.join("b690_cs.dxil");
        std::fs::write(&cs_dx, make_synthetic_dxbc(5, 0, 0, 0, &[], &[], 77)).unwrap();

        // Clean-room b690-shaped G6CAP1 snapshot builder:
        // table0_base = 328080 (root_words[0] = 328080 << 5 = 10498560)
        //   table0+0   (328080): 2 casters (136 B each = 272 B):
        //     caster[0]: w0=3 (2D atlas) -> pool0 slot 1354 (Texture2D)
        //     caster[1]: w0=1 (spot/arr) -> pool0 slot 1503 (Texture2DArray, 4 slices)
        //   table0+27  (328107): 1 light (512 B) referencing caster_id=0
        //   table0+178 (328258): shadow params (544 B) with contact depth slots (10431, 10430)
        // table1 UAVs: uav0=627666 (counter 52B), uav3=627671, uav4=627672, uav5=627673
        let build_snap = |dir: &Path, extra_pool0_lines: &[String], cas_override: Option<Vec<u8>>, prm_override: Option<Vec<u8>>, custom_1503_bytes: Option<Vec<u8>>| {
            std::fs::create_dir_all(dir).unwrap();
            let mut cas = vec![0u8; 272];
            cas[0..4].copy_from_slice(&3u32.to_le_bytes()); // w0&3 == 3 -> Tex2D
            cas[4..8].copy_from_slice(&1354u32.to_le_bytes());
            cas[136..140].copy_from_slice(&1u32.to_le_bytes()); // w0&3 == 1 -> Tex2DArray
            cas[140..144].copy_from_slice(&1503u32.to_le_bytes());
            std::fs::write(dir.join("t0_0_pre.bin"), cas_override.unwrap_or(cas)).unwrap();

            let mut lgt = vec![0u8; 512];
            lgt[64..68].copy_from_slice(&(0u32 << 9).to_le_bytes()); // caster_id = 0
            std::fs::write(dir.join("t0_27_pre.bin"), &lgt).unwrap();

            let mut prm = vec![0u8; 544];
            prm[536..540].copy_from_slice(&10431u32.to_le_bytes());
            prm[540..544].copy_from_slice(&10430u32.to_le_bytes());
            std::fs::write(dir.join("t0_178_pre.bin"), prm_override.unwrap_or(prm)).unwrap();

            // Pool0 texture payloads (4x4 R32_FLOAT: row_pitch=256, 4 rows -> 3*256+16=784 B min, write 1024 B/slice)
            std::fs::write(dir.join("p0_1354_pre.bin"), &vec![0u8; 1024]).unwrap();
            std::fs::write(
                dir.join("p0_1503_pre.bin"),
                custom_1503_bytes.unwrap_or_else(|| vec![0u8; 4 * 1024]),
            )
            .unwrap();
            std::fs::write(dir.join("p0_10430_pre.bin"), &vec![0u8; 1024]).unwrap();
            std::fs::write(dir.join("p0_10431_pre.bin"), &vec![0u8; 1024]).unwrap();

            // Minimal UAVs (uav0 counter=52B, uav3/uav4 8x8 R8_UINT=64B, uav5 4x1 R32_UINT=16B)
            let mut u0 = vec![0u8; 52];
            u0[0..4].copy_from_slice(&1u32.to_le_bytes());
            std::fs::write(dir.join("u0_pre.bin"), &u0).unwrap();
            std::fs::write(dir.join("u3_pre.bin"), &vec![0x11u8; 64]).unwrap();
            std::fs::write(dir.join("u4_pre.bin"), &vec![0x22u8; 64]).unwrap();
            let u5: Vec<u8> = [0u32, 256, 255, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
            std::fs::write(dir.join("u5_pre.bin"), &u5).unwrap();

            let mut man = String::from(
                "# G6CAP1\nkey=b690dcdb564a9e2589e317b5f33c6962\nname=CS_GenerateShadowMasks_R2Test\nwave=64\n\
                 dispatch_kind=direct\ndispatch_xyz=1,1,1\n\
                 root_words=10498560,20085088,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
                 root_srv_slots=255,255,255,255,255,255,255\n\
                 slot=328080,0,1,0,1,39,272,1,1,1,0,68,0,1,0,0,0,272,272,t0_0_pre.bin,-,5768,1\n\
                 slot=328107,0,1,0,1,39,512,1,1,1,0,128,0,1,0,0,0,512,512,t0_27_pre.bin,-,5768,2\n\
                 slot=328258,0,1,0,1,39,544,1,1,1,0,136,0,1,0,0,0,544,544,t0_178_pre.bin,-,5768,3\n\
                 slot=627666,1,1,0,1,42,52,1,1,1,0,13,0,0,0,0,0,52,52,u0_pre.bin,-,5768,10\n\
                 slot=627671,1,3,62,4,62,8,8,1,1,0,0,0,0,0,0,0,8,64,u3_pre.bin,-,5768,11\n\
                 slot=627672,1,3,62,4,62,8,8,1,1,0,0,0,0,0,0,0,8,64,u4_pre.bin,-,5768,12\n\
                 slot=627673,1,3,42,4,42,4,1,1,1,0,0,0,0,0,0,0,16,16,u5_pre.bin,-,5768,13\n",
            );
            for l in extra_pool0_lines {
                man.push_str(l);
                man.push('\n');
            }
            std::fs::write(dir.join("manifest.txt"), man).unwrap();
        };

        let ok_pool0 = vec![
            "slot=1354,0,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_1354_pre.bin,-,5768,20".to_string(),
            "slot=1503,0,3,39,5,41,4,4,4,1,0,0,0,0,0,0,0,256,1024,p0_1503_pre.bin,-,5768,21".to_string(),
            "slot=10430,0,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_10430_pre.bin,-,5768,22".to_string(),
            "slot=10431,0,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_10431_pre.bin,-,5768,23".to_string(),
        ];

        // 1. Positive: all 4 selective pool0 slots present at exact original indices & matching view_dim
        let snap_ok = root.join("snap_ok");
        build_snap(&snap_ok, &ok_pool0, None, None, None);
        let parsed_ok = CaptureSnapshot::load(&snap_ok).unwrap();
        let reqs = resolve_shadowmask_b690_pool0_requirements(&parsed_ok).unwrap();
        assert_eq!(reqs.table0_base, 328080);
        assert_eq!(reqs.caster_slots.len(), 2);
        assert_eq!(reqs.contact_shadow_slots.len(), 2);
        assert_eq!(reqs.all_required.len(), 4);
        let bindings = validate_selective_pool0_bindings(&parsed_ok, &reqs.all_required, true).unwrap();
        assert_eq!(bindings.len(), 4);
        assert_eq!(
            bindings.iter().map(|b| (b.heap_slot, b.view_dim)).collect::<Vec<_>>(),
            vec![(1354, VIEW_DIM_TEX2D), (1503, VIEW_DIM_TEX2D_ARRAY), (10430, VIEW_DIM_TEX2D), (10431, VIEW_DIM_TEX2D)]
        );

        // Regression: real GTA VI `table0+0` unused placeholder caster entries (`w0 == 0`, `pool0 == 32`)
        // bind RAGE's persistent dummy `Texture2D` (`view_dim=4`), NOT `Texture2DArray`.
        let mut cas_w0_dummy = vec![0u8; 272];
        cas_w0_dummy[0..4].copy_from_slice(&0u32.to_le_bytes()); // unused caster -> dummy Tex2D
        cas_w0_dummy[4..8].copy_from_slice(&32u32.to_le_bytes());
        cas_w0_dummy[136..140].copy_from_slice(&1u32.to_le_bytes()); // active cube caster -> Tex2DArray
        cas_w0_dummy[140..144].copy_from_slice(&1503u32.to_le_bytes());
        let dummy_pool0 = vec![
            "slot=32,0,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_1354_pre.bin,-,5768,20".to_string(),
            "slot=1503,0,3,39,5,41,4,4,4,1,0,0,0,0,0,0,0,256,1024,p0_1503_pre.bin,-,5768,21".to_string(),
            "slot=10430,0,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_10430_pre.bin,-,5768,22".to_string(),
            "slot=10431,0,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_10431_pre.bin,-,5768,23".to_string(),
        ];
        let snap_dummy = root.join("snap_w0_dummy32");
        build_snap(&snap_dummy, &dummy_pool0, Some(cas_w0_dummy), None, None);
        let parsed_dummy = CaptureSnapshot::load(&snap_dummy).unwrap();
        let reqs_dummy = resolve_shadowmask_b690_pool0_requirements(&parsed_dummy).unwrap();
        let bindings_dummy = validate_selective_pool0_bindings(&parsed_dummy, &reqs_dummy.all_required, true).unwrap();
        assert_eq!(
            bindings_dummy.iter().map(|b| (b.heap_slot, b.view_dim)).collect::<Vec<_>>(),
            vec![(32, VIEW_DIM_TEX2D), (1503, VIEW_DIM_TEX2D_ARRAY), (10430, VIEW_DIM_TEX2D), (10431, VIEW_DIM_TEX2D)]
        );

        // Wire through batch preflight-only -> PENDING_COMPARE (exit 4, never PASS without execution)
        let xspec = "name=b690_r2,idx=uav3,id_base=256,cnt=uav0+0,payload=uav1:atlas2d:4x8,payload=uav2:atlas2d:4x8,pool0_profile=shadowmask_b690,strict_pool0=1".to_string();
        let mk_item = |id: &str, snap: PathBuf| BatchItemSpec {
            item_id: id.to_string(),
            unique_id: Some(format!("uniq_{id}")),
            family: Some("shadowmask".to_string()),
            key: Some("b690dcdb564a9e2589e317b5f33c6962".to_string()),
            snapshot: Some(snap),
            oracle_pak: None,
            oracle_dxil: Some(cs_dx.clone()),
            src_pak: None,
            candidate_dxil: Some(cs_dx.clone()),
            vs_dxil: None,
            ps_dxil: None,
            uav_unordered: vec![],
            uav_cross_perm: vec![xspec.clone()],
            uav_formats: vec![],
            oracle_live_post: false,
            unordered_u32: false,
            gfx_depth_func: None,
            out_dir: None,
            dump_top_diffs: 0,
        };
        let mut no_dev = NoDeviceExecutor { backend_tag: "none".to_string() };
        let cfg_pf = BatchRunConfig {
            backend_tag: "none".to_string(),
            report_dir: None,
            bench_iters: 0,
            d3d12_debug: false,
            preflight_only: true,
            rerun_failed_from: None,
        };
        let s_ok = run_batch(&[mk_item("ok", snap_ok)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_ok.items[0].status, ItemStatus::PendingCompare);
        assert_eq!(s_ok.exit_code, EXIT_PENDING_COMPARE);

        // 2. Negative (缺槽): missing slot 1503 -> MISSING_INPUT / missing_required_pool0_slot
        let snap_miss = root.join("snap_miss_slot");
        let miss_lines = vec![ok_pool0[0].clone(), ok_pool0[2].clone(), ok_pool0[3].clone()];
        build_snap(&snap_miss, &miss_lines, None, None, None);
        let s_miss = run_batch(&[mk_item("miss", snap_miss)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_miss.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_miss.items[0].reason_code, "missing_required_pool0_slot");

        // 3. Negative (错槽 - unexpected extra pool0 slot under strict_pool0=1) -> wrong_pool0_slot_binding
        let snap_extra = root.join("snap_extra_slot");
        let mut extra_lines = ok_pool0.clone();
        extra_lines.push("slot=999,0,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_1354_pre.bin,-,5768,24".to_string());
        build_snap(&snap_extra, &extra_lines, None, None, None);
        let s_extra = run_batch(&[mk_item("extra", snap_extra)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_extra.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_extra.items[0].reason_code, "wrong_pool0_slot_binding");

        // 4. Negative (错槽 - duplicate heap_slot) -> duplicate_heap_slot
        let snap_dup = root.join("snap_dup_slot");
        let mut dup_lines = ok_pool0.clone();
        dup_lines.push(ok_pool0[0].clone());
        build_snap(&snap_dup, &dup_lines, None, None, None);
        let s_dup = run_batch(&[mk_item("dup", snap_dup)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_dup.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_dup.items[0].reason_code, "duplicate_heap_slot");

        // 5. Negative (错槽 - caster points to OOB pool0 >= 327680) -> invalid_pool0_slot_index
        let snap_oob_p0 = root.join("snap_oob_p0");
        let mut cas_oob = vec![0u8; 272];
        cas_oob[0..4].copy_from_slice(&3u32.to_le_bytes());
        cas_oob[4..8].copy_from_slice(&400_000u32.to_le_bytes());
        build_snap(&snap_oob_p0, &ok_pool0, Some(cas_oob), None, None);
        let s_oob = run_batch(&[mk_item("oob_p0", snap_oob_p0)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_oob.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_oob.items[0].reason_code, "invalid_pool0_slot_index");

        // 6. Negative (错资源 - slot 1503 bound as Texture2D(4) instead of Texture2DArray(5)) -> invalid_pool0_slot_resource
        let snap_wrong_dim = root.join("snap_wrong_dim");
        let mut wd_lines = ok_pool0.clone();
        wd_lines[1] = "slot=1503,0,3,39,4,41,4,4,4,1,0,0,0,0,0,0,0,256,1024,p0_1503_pre.bin,-,5768,21".to_string();
        build_snap(&snap_wrong_dim, &wd_lines, None, None, None);
        let s_wd = run_batch(&[mk_item("wrong_dim", snap_wrong_dim)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_wd.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_wd.items[0].reason_code, "invalid_pool0_slot_resource");

        // 7. Negative (错资源 - slot 1354 bound as UAV instead of SRV) -> invalid_pool0_slot_resource
        let snap_uav_p0 = root.join("snap_uav_p0");
        let mut uav_lines = ok_pool0.clone();
        uav_lines[0] = "slot=1354,1,3,39,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,p0_1354_pre.bin,-,5768,20".to_string();
        build_snap(&snap_uav_p0, &uav_lines, None, None, None);
        let s_uav = run_batch(&[mk_item("uav_p0", snap_uav_p0)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_uav.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_uav.items[0].reason_code, "invalid_pool0_slot_resource");

        // 8. Negative (错范围 - first_slice=4 >= depth_or_array=4) -> invalid_slot_view_range
        let snap_bad_range = root.join("snap_bad_range");
        let mut br_lines = ok_pool0.clone();
        br_lines[1] = "slot=1503,0,3,39,5,41,4,4,4,1,0,0,0,0,0,4,0,256,1024,p0_1503_pre.bin,-,5768,21".to_string();
        build_snap(&snap_bad_range, &br_lines, None, None, None);
        let s_br = run_batch(&[mk_item("bad_range", snap_bad_range)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_br.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_br.items[0].reason_code, "invalid_slot_view_range");

        // 9. Negative (错范围 - TextureCube with depth_or_array=4 < 6) -> invalid_slot_view_range
        let snap_bad_cube = root.join("snap_bad_cube");
        let mut bc_lines = ok_pool0.clone();
        bc_lines[1] = "slot=1503,0,3,39,9,41,4,4,4,1,0,0,0,0,0,0,0,256,1024,p0_1503_pre.bin,-,5768,21".to_string();
        build_snap(&snap_bad_cube, &bc_lines, None, None, None);
        let parsed_bc = CaptureSnapshot::load(&snap_bad_cube).unwrap();
        let err_bc = validate_captured_slot_integrity(&parsed_bc).unwrap_err();
        assert_eq!(err_bc.0, "invalid_slot_view_range");

        // 10. Negative (资料不完整 - truncated 4-slice Texture2DArray pre_file) -> incomplete_slot_pre_file
        let snap_trunc_tex = root.join("snap_trunc_tex");
        build_snap(&snap_trunc_tex, &ok_pool0, None, None, Some(vec![0u8; 2048])); // only 2 slices instead of 4!
        let s_tt = run_batch(&[mk_item("trunc_tex", snap_trunc_tex)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_tt.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_tt.items[0].reason_code, "incomplete_slot_pre_file");

        // 11. Negative (资料不完整 - truncated table0+178 params buffer < 544 B) -> incomplete_slot_pre_file
        let snap_trunc_prm = root.join("snap_trunc_prm");
        build_snap(&snap_trunc_prm, &ok_pool0, None, Some(vec![0u8; 256]), None);
        let s_tp = run_batch(&[mk_item("trunc_prm", snap_trunc_prm)], &cfg_pf, &mut no_dev).unwrap();
        assert_eq!(s_tp.items[0].status, ItemStatus::MissingInput);
        assert_eq!(s_tp.items[0].reason_code, "incomplete_slot_pre_file");

        let _ = std::fs::remove_dir_all(&root);
    }

    // =========================================================================
    // Round 2 Item 2: High-Heat No-AS Foliage MS + 3-RTV GBuffer PS Offline Replay Plan & Rejections
    // =========================================================================

    #[test]
    fn foliage_ms_ps_replay_plan_positive_boundary_and_all_negative_rejections() {
        use crate::ms_replay_plan::{
            MsReplayInputBoundary, run_standalone_ms_replay_plan, validate_and_build_ms_replay_plan,
        };
        use crate::preflight::SFI0_WAVE_OPS;

        let root = temp_case_dir("r2_foliage_ms_plan");

        // Exact 11-element tightly-packed OSG1 matching Track 04 #1 fea815e9d5c0 / Unit 1 f3736f057033
        let foliage_osg = [
            ("SV_Position", 0, 1, 3, 0, 0xF),
            ("TEXCOORD", 0, 0, 3, 1, 0xF),
            ("TEXCOORD", 1, 0, 3, 2, 0x7),
            ("COLOR", 3, 0, 3, 2, 0x8), // tightly packed at v2.w!
            ("TEXCOORD", 11, 0, 3, 3, 0x7),
            ("TEXCOORD", 2, 0, 3, 4, 0x7),
            ("TEXCOORD", 3, 0, 3, 5, 0x7),
            ("TEXCOORD", 4, 0, 3, 6, 0x7),
            ("TEXCOORD", 5, 0, 1, 7, 0x1), // u32!
            ("COLOR", 1, 0, 3, 8, 0xF),
            ("TEXCOORD", 6, 0, 3, 9, 0xF),
        ];
        let ms_ok_p = root.join("ms_foliage.dxil");
        let ms_as_p = root.join("ms_with_as.dxil");
        let ps_3rtv_p = root.join("ps_gbuffer_3rtv.dxil");
        let ps_bad_link_p = root.join("ps_bad_link.dxil");

        std::fs::write(
            &ms_ok_p,
            make_synthetic_ms_dxbc(
                0,
                128,
                128,
                2,
                [128, 1, 1],
                0,
                0,
                SFI0_WAVE_OPS | SFI0_RESOURCE_DESCRIPTOR_HEAP,
                &foliage_osg,
                &[],
                101,
            ),
        )
        .unwrap();
        std::fs::write(
            &ms_as_p,
            make_synthetic_ms_dxbc(64, 128, 128, 2, [128, 1, 1], 0, 0, 0, &foliage_osg, &[], 102),
        )
        .unwrap();
        std::fs::write(
            &ps_3rtv_p,
            make_synthetic_dxbc(
                0,
                0,
                0,
                0,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0xB),
                    ("TEXCOORD", 0, 0, 1, 0xF, 0x3),
                    ("TEXCOORD", 1, 0, 2, 0x7, 0x7),
                    ("COLOR", 3, 0, 2, 0x8, 0x8),
                    ("TEXCOORD", 11, 0, 3, 0x7, 0x7),
                    ("TEXCOORD", 2, 0, 4, 0x7, 0x7),
                    ("TEXCOORD", 3, 0, 5, 0x7, 0x7),
                    ("TEXCOORD", 4, 0, 6, 0x7, 0x7),
                    ("TEXCOORD", 5, 0, 7, 0x1, 0x1),
                    ("COLOR", 1, 0, 8, 0xF, 0xF),
                    ("TEXCOORD", 6, 0, 9, 0xF, 0xB),
                    ("SV_IsFrontFace", 0, 9, 10, 0x1, 0x1),
                ],
                &[
                    ("SV_Target", 0, 64, 0, 0xF, 0x0),
                    ("SV_Target", 1, 64, 1, 0xF, 0x0),
                    ("SV_Target", 2, 64, 2, 0x3, 0x0),
                ],
                103,
            ),
        )
        .unwrap();
        std::fs::write(
            &ps_bad_link_p,
            make_synthetic_dxbc(
                0,
                0,
                0,
                0,
                &[
                    ("SV_Position", 0, 1, 0, 0xF, 0xF),
                    ("COLOR", 3, 0, 11, 0x1, 0x1), // wrong register v11 instead of tightly-packed v2.w!
                ],
                &[
                    ("SV_Target", 0, 64, 0, 0xF, 0x0),
                    ("SV_Target", 1, 64, 1, 0xF, 0x0),
                    ("SV_Target", 2, 64, 2, 0x3, 0x0),
                ],
                104,
            ),
        )
        .unwrap();

        // Write clean-room minimal input buffers (t3 meshlet stream, table0/1/2 slots, 3 RTVs + DSV)
        std::fs::write(root.join("t3_meshlet.bin"), &vec![0u8; 256]).unwrap();
        std::fs::write(root.join("cbv_320.bin"), &vec![0u8; 512]).unwrap();
        std::fs::write(root.join("terrain_4x4.bin"), &vec![0u8; 1024]).unwrap();
        std::fs::write(root.join("rtv_pre.bin"), &vec![0u8; 1024]).unwrap();
        std::fs::write(root.join("dsv_pre.bin"), &vec![0u8; 1024]).unwrap();

        // table0=100 (ud0=3200), table1=20 (ud1=640), table2=300 (ud2=9600), ud31=0
        let base_manifest = "# G6MSPLAN1\n\
            name=foliage_fea8_gbuffer3rtv\n\
            ms_key=fea815e9d5c02b2e6ea411d06b48078d\n\
            ps_key=09c00fcc9019e2f0aa281a9bff3c9e32\n\
            oracle_ms_dxil=ms_foliage.dxil\n\
            candidate_ms_dxil=ms_foliage.dxil\n\
            ps_dxil=ps_gbuffer_3rtv.dxil\n\
            dispatch_mesh=1,1,1\n\
            root_words=3200,640,9600,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0\n\
            root_srv_bin=3,t3_meshlet.bin,0\n\
            check_t3_ud31_bias=1\n\
            viewport=0,0,4,4,0,1\n\
            rtv=0,28,28,4,4,0,256,rtv_pre.bin,rtv_pre.bin\n\
            rtv=1,28,28,4,4,0,256,rtv_pre.bin,rtv_pre.bin\n\
            rtv=2,34,34,4,4,0,256,rtv_pre.bin,rtv_pre.bin\n\
            dsv=39,40,4,4,0,256,1,dsv_pre.bin\n\
            sampler=64,21,3,3,3,0,1,1,0,0,0,0,0,1094713344\n\
            slot=128,0,1,0,1,39,512,1,1,1,0,128,0,1,0,0,0,512,512,cbv_320.bin,-,5768,1\n\
            slot=247,0,3,41,4,41,4,4,1,1,0,0,0,0,0,0,0,256,1024,terrain_4x4.bin,-,5768,2\n\
            slot=28,0,1,0,1,39,512,1,1,1,0,128,0,1,0,0,0,512,512,cbv_320.bin,-,5768,3\n\
            slot=300,0,1,0,1,39,512,1,1,1,0,128,0,1,0,0,0,512,512,cbv_320.bin,-,5768,4\n\
            require_table_slots=0:28+147,1:8,2:0\n\
            require_sampler_slots=64\n";

        let man_ok = root.join("plan_ok.txt");
        std::fs::write(&man_ok, base_manifest).unwrap();

        // 1. Positive offline boundary: plan builds cleanly, YET NEVER PASSES (honest UNSUPPORTED_STAGE / exit 3!)
        let r_ok = run_standalone_ms_replay_plan(&man_ok).unwrap();
        assert_eq!(r_ok.status, "UNSUPPORTED_STAGE");
        assert_eq!(r_ok.reason_code, "ms_dispatch_mesh_unexecuted");
        assert!(!r_ok.overall_pass, "unexecuted DispatchMesh MUST NEVER mark overall_pass=true");
        assert!(!r_ok.dispatch_mesh_executed);
        assert!(r_ok.command_plan_ready);
        assert_eq!(r_ok.exit_code(), EXIT_UNSUPPORTED);
        assert_eq!(r_ok.ps_rtv_count, 3);
        assert!(r_ok.ms_osg1_tightly_packed);
        let rs = r_ok.root_sig_plan.as_ref().unwrap();
        assert!(!rs.allow_ia);
        assert_eq!(rs.root_srvs_space1, vec![3]);
        let pso = r_ok.pso_stream_plan.as_ref().unwrap();
        assert!(!pso.has_as && !pso.has_ia);
        assert_eq!(pso.rtv_formats, vec![28, 28, 34]);
        assert_eq!(pso.dsv_format, 40);
        assert_eq!(r_ok.command_steps.len(), 7);
        let js = r_ok.to_json().unwrap();
        assert!(js.contains("\"overall_pass\": false"));
        assert!(js.contains("\"dispatch_mesh_executed\": false"));
        assert!(js.contains("\"command_plan_ready\": true"));

        let base_b = MsReplayInputBoundary::load(&man_ok).unwrap();

        // 2. Negative: zero dispatch dim -> FAIL / ms_invalid_dispatch_dims
        let mut b_zero = base_b.clone();
        b_zero.dispatch_mesh = [0, 1, 1];
        let r_zero = validate_and_build_ms_replay_plan(&b_zero);
        assert_eq!(r_zero.status, "FAIL");
        assert_eq!(r_zero.reason_code, "ms_invalid_dispatch_dims");
        assert!(!r_zero.command_plan_ready);

        // 3. Negative: DispatchMesh product > 65535 -> FAIL / ms_dispatch_limit_exceeded
        let mut b_lim = base_b.clone();
        b_lim.dispatch_mesh = [256, 256, 2];
        let r_lim = validate_and_build_ms_replay_plan(&b_lim);
        assert_eq!(r_lim.status, "FAIL");
        assert_eq!(r_lim.reason_code, "ms_dispatch_limit_exceeded");

        // 4. Negative: AS payload > 0 -> UNSUPPORTED_STAGE / ms_as_payload_replay_unsupported
        let mut b_as = base_b.clone();
        b_as.oracle_ms_dxil = Some(ms_as_p.clone());
        b_as.candidate_ms_dxil = Some(ms_as_p);
        let r_as = validate_and_build_ms_replay_plan(&b_as);
        assert_eq!(r_as.status, "UNSUPPORTED_STAGE");
        assert_eq!(r_as.reason_code, "ms_as_payload_replay_unsupported");
        assert!(!r_as.command_plan_ready);

        // 5. Negative: MS -> PS tight-pack linkage drift -> FAIL / ms_ps_linkage_mismatch
        let mut b_link = base_b.clone();
        b_link.ps_dxil = Some(ps_bad_link_p);
        let r_link = validate_and_build_ms_replay_plan(&b_link);
        assert_eq!(r_link.status, "FAIL");
        assert_eq!(r_link.reason_code, "ms_ps_linkage_mismatch");

        // 6. Negative: 2 RTVs vs 3-RTV PS -> FAIL / ms_rtv_count_mismatch
        let mut b_rtv = base_b.clone();
        b_rtv.rtvs.pop();
        let r_rtv = validate_and_build_ms_replay_plan(&b_rtv);
        assert_eq!(r_rtv.status, "FAIL");
        assert_eq!(r_rtv.reason_code, "ms_rtv_count_mismatch");

        // 7. Negative: t3 root_srv_bin byte_bias OOB -> MISSING_INPUT / ms_root_srv_range_oob
        let mut b_t3oob = base_b.clone();
        b_t3oob.root_srvs[0].byte_bias = 512; // >= 256 B file len!
        let r_t3oob = validate_and_build_ms_replay_plan(&b_t3oob);
        assert_eq!(r_t3oob.status, "MISSING_INPUT");
        assert_eq!(r_t3oob.reason_code, "ms_root_srv_range_oob");

        // 8. Negative: root_words[31] t3 stream bias OOB -> MISSING_INPUT / ms_root_srv_range_oob
        let mut b_ud31 = base_b.clone();
        b_ud31.root_words[31] = 1024;
        let r_ud31 = validate_and_build_ms_replay_plan(&b_ud31);
        assert_eq!(r_ud31.status, "MISSING_INPUT");
        assert_eq!(r_ud31.reason_code, "ms_root_srv_range_oob");

        // 9. Negative: missing required table slot -> MISSING_INPUT / ms_missing_table_slot
        let mut b_tbl = base_b.clone();
        b_tbl.slots.retain(|s| s.heap_slot != 247);
        let r_tbl = validate_and_build_ms_replay_plan(&b_tbl);
        assert_eq!(r_tbl.status, "MISSING_INPUT");
        assert_eq!(r_tbl.reason_code, "ms_missing_table_slot");

        // 10. Negative: missing sampler[64] -> MISSING_INPUT / ms_missing_sampler_slot
        let mut b_smp = base_b.clone();
        b_smp.samplers.clear();
        let r_smp = validate_and_build_ms_replay_plan(&b_smp);
        assert_eq!(r_smp.status, "MISSING_INPUT");
        assert_eq!(r_smp.reason_code, "ms_missing_sampler_slot");

        // 11. Negative: sampler slot >= 2048 -> MISSING_INPUT / ms_invalid_sampler_slot
        let mut b_smp_oob = base_b.clone();
        b_smp_oob.samplers[0].slot = 2048;
        let r_smp_oob = validate_and_build_ms_replay_plan(&b_smp_oob);
        assert_eq!(r_smp_oob.status, "MISSING_INPUT");
        assert_eq!(r_smp_oob.reason_code, "ms_invalid_sampler_slot");

        // 12. Negative: viewport exceeds RTV bounds -> FAIL / ms_invalid_viewport
        let mut b_vp = base_b.clone();
        b_vp.viewport = [0.0, 0.0, 16.0, 4.0, 0.0, 1.0];
        let r_vp = validate_and_build_ms_replay_plan(&b_vp);
        assert_eq!(r_vp.status, "FAIL");
        assert_eq!(r_vp.reason_code, "ms_invalid_viewport");

        // 13. Negative: DSV dimensions mismatch RTV -> FAIL / ms_dsv_dimension_mismatch
        let mut b_dsv = base_b.clone();
        b_dsv.dsv.as_mut().unwrap().width = 8;
        let r_dsv = validate_and_build_ms_replay_plan(&b_dsv);
        assert_eq!(r_dsv.status, "FAIL");
        assert_eq!(r_dsv.reason_code, "ms_dsv_dimension_mismatch");

        let _ = std::fs::remove_dir_all(&root);
    }

    fn pack_r11g11b10_uniform(val_11b: u32, val_10b: u32) -> u32 {
        (val_11b & 0x7FF) | ((val_11b & 0x7FF) << 11) | ((val_10b & 0x3FF) << 22)
    }

    fn pack_unorm10a2(r10: u32, g10: u32, b10: u32, a2: u32) -> u32 {
        (r10 & 0x3FF) | ((g10 & 0x3FF) << 10) | ((b10 & 0x3FF) << 20) | ((a2 & 0x3) << 30)
    }

    fn write_u32_froxel_vol(path: &Path, w: u32, h: u32, d: u32, vals: &[u32]) {
        assert_eq!(vals.len(), (w * h * d) as usize);
        let mut bytes = Vec::with_capacity(vals.len() * 4);
        for &v in vals {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(path, bytes).unwrap();
    }

    /// Builds a clean-room 4x2x2 water fixture (`rt=32x16`, `frox=4x2`, `tex12=64x32`, `tex9=1x1`):
    /// - Interior tiles: (0,0), (1,0), (2,0) (gidx0 alive)
    /// - Edge tiles:     (3,0), (0,1)        (gidx0 dead, lane (3,4) alive -> Oracle uninit LDS UB)
    /// - DeadDispatched: (1,1)               (all 64 lanes dead)
    /// - Undispatched:   (2,1), (3,1)        (not in tile_list)
    fn build_cleanroom_water_case_dir(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "shader_verify_water_edge_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let snap_dir = root.join("snap");
        std::fs::create_dir_all(&snap_dir).unwrap();

        let tex12_w = 64u32;
        let tex12_h = 32u32;
        let mut tex12 = vec![0.0f32; (tex12_w * tex12_h) as usize];
        let set_px_water = |t: &mut [f32], px: u32, py: u32, val: f32| {
            for dy in 0..2 {
                for dx in 0..2 {
                    let x = (px * 2 + dx).min(tex12_w - 1);
                    let y = (py * 2 + dy).min(tex12_h - 1);
                    t[(y * tex12_w + x) as usize] = val;
                }
            }
        };
        // Interior tiles (0,0), (8,0), (16,0): fill full 8x8 tile (including lane (0,0))
        for &(tx, ty) in &[(0u32, 0u32), (8, 0), (16, 0)] {
            for ly in 0..8 {
                for lx in 0..8 {
                    set_px_water(&mut tex12, tx + lx, ty + ly, 0.75);
                }
            }
        }
        // Edge tiles (24,0) and (0,8): lane (0,0) = 0.0 (dead), lane (3,4) = 0.65 (alive)
        set_px_water(&mut tex12, 24 + 3, 4, 0.65);
        set_px_water(&mut tex12, 3, 8 + 4, 0.65);

        let tex9 = vec![0.0f32; 1];
        let tiles = vec![(0u16, 0u16), (8, 0), (16, 0), (24, 0), (0, 8), (8, 8)];
        crate::water_edge_partition::write_cleanroom_water_snapshot(
            &snap_dir,
            [32.0, 16.0, 1.0 / 32.0, 1.0 / 16.0],
            [4.0, 2.0],
            [4, 2, 2],
            [tex12_w, tex12_h],
            &tex12,
            [1, 1],
            &tex9,
            &tiles,
            true,
            [1, 1],
        )
        .unwrap();

        // Populate 4x2x2 UAV1 (R11G11B10_FLOAT fmt=26) and UAV2 (R10G10B10A2_UNORM fmt=24)
        // Normal value ~1.0 in R11G11B10F: 11-bit exp=15,mant=0 -> 0x3C0; 10-bit exp=15,mant=0 -> 0x1E0
        let v1_ok = pack_r11g11b10_uniform(0x3C0, 0x1E0);
        let v1_ub_zero = 0u32; // UB black dot on edge in original Oracle!
        let v2_ok = pack_unorm10a2(512, 512, 512, 3);
        let v2_ub_bad = pack_unorm10a2(0, 0, 0, 0);

        let mut u1_ora = vec![v1_ok; 4 * 2 * 2];
        let mut u1_det = vec![v1_ok; 4 * 2 * 2];
        let mut u1_cand = vec![v1_ok; 4 * 2 * 2];
        let mut u2_ora = vec![v2_ok; 4 * 2 * 2];
        let mut u2_det = vec![v2_ok; 4 * 2 * 2];
        let mut u2_cand = vec![v2_ok; 4 * 2 * 2];

        // Edge cells (3,0) and (0,1): original Oracle has UB black dots; det_ref & candidate agree strictly under §7.4
        for z in 0..2usize {
            for &(fx, fy) in &[(3usize, 0usize), (0usize, 1usize)] {
                let idx = z * 8 + fy * 4 + fx;
                u1_ora[idx] = v1_ub_zero;
                u1_det[idx] = v1_ok;
                u1_cand[idx] = v1_ok;
                u2_ora[idx] = v2_ub_bad;
                u2_det[idx] = v2_ok;
                u2_cand[idx] = v2_ok;
            }
        }
        write_u32_froxel_vol(&root.join("u1_ora.bin"), 4, 2, 2, &u1_ora);
        write_u32_froxel_vol(&root.join("u1_det.bin"), 4, 2, 2, &u1_det);
        write_u32_froxel_vol(&root.join("u1_cand.bin"), 4, 2, 2, &u1_cand);
        write_u32_froxel_vol(&root.join("u2_ora.bin"), 4, 2, 2, &u2_ora);
        write_u32_froxel_vol(&root.join("u2_det.bin"), 4, 2, 2, &u2_det);
        write_u32_froxel_vol(&root.join("u2_cand.bin"), 4, 2, 2, &u2_cand);

        (root, snap_dir)
    }

    #[test]
    fn water_edge_partition_positive_dual_ref_preserves_raw_disagreement() {
        let (root, _) = build_cleanroom_water_case_dir("pos_dual_ref");
        let manifest = root.join("case.txt");
        std::fs::write(
            &manifest,
            format!(
                "# G6WATEREDGE1\n\
                 name=cleanroom_pos_dual_ref\n\
                 shader_key={}\n\
                 snapshot_dir=snap\n\
                 det_ref_source=patched_oracle_dxil\n\
                 uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=u1_det.bin\n\
                 uav=uav2_frox,slot=217,fmt=24,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u2_ora.bin,cand=u2_cand.bin,det_ref=u2_det.bin\n",
                crate::water_edge_partition::WATER_SHADER_KEY
            ),
        )
        .unwrap();

        let rep = crate::water_edge_partition::run_standalone_water_edge_manifest(&manifest).unwrap();
        assert_eq!(rep.status, "PASS_PARTITIONED_DUAL_REF", "fail_reasons={:?}", rep.fail_reasons);
        assert!(rep.overall_pass);
        assert!(rep.partitioned_dual_ref_pass);
        assert_eq!(rep.exit_code(), EXIT_ALL_PASS);
        // Raw full-domain Oracle-vs-Candidate disagreement MUST NEVER be overwritten!
        assert!(rep.raw_full_domain_preserved);
        assert_eq!(rep.raw_full_domain_pass, Some(false));
        assert!(!rep.real_hw_equivalence_proven);

        let cls = rep.classification.as_ref().unwrap();
        assert_eq!(cls.dispatched_tiles, 6);
        assert_eq!(cls.interior_tiles, 3);
        assert_eq!(cls.edge_tiles, 2);
        assert_eq!(cls.dead_dispatched_tiles, 1);
        assert_eq!(cls.unknown_tiles, 0);
        assert_eq!(cls.undispatched_cells, 2);
        assert_eq!(cls.overlap_cells, 0);
        assert_eq!(cls.straddle_tiles, 0);
        assert_eq!(rep.uav_results.len(), 2);
        for u in &rep.uav_results {
            assert!(!u.raw_full_domain_vs_oracle.as_ref().unwrap().passed);
            assert!(u.interior_vs_oracle.as_ref().unwrap().passed);
            assert!(!u.edge_vs_oracle.as_ref().unwrap().passed);
            assert!(u.edge_vs_det_ref.as_ref().unwrap().passed);
            assert!(u.interior_oracle_vs_det_ref.as_ref().unwrap().passed);
        }
        let j = rep.to_json();
        assert!(j.contains("\"raw_full_domain_pass\": false"));
        assert!(j.contains("\"partitioned_dual_ref_pass\": true"));
        assert!(j.contains("\"real_hw_equivalence_proven\": false"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn water_edge_partition_catches_interior_bad_edge_bad_and_undispatched_bad() {
        // Case 1: Interior tile bad value -> FAIL / water_interior_mismatch
        let (root, _) = build_cleanroom_water_case_dir("neg_int_edge_undisp");
        let mut u1_bad_int = std::fs::read(root.join("u1_cand.bin")).unwrap();
        // Corrupt interior cell (1, 0, z=0) -> byte offset 4..8 = 0 (black dot)
        u1_bad_int[4..8].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(root.join("u1_cand_bad_int.bin"), &u1_bad_int).unwrap();

        let m_int = root.join("bad_int.txt");
        std::fs::write(
            &m_int,
            format!(
                "# G6WATEREDGE1\n\
                 name=bad_interior\n\
                 shader_key={}\n\
                 snapshot_dir=snap\n\
                 det_ref_source=patched_oracle_dxil\n\
                 uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand_bad_int.bin,det_ref=u1_det.bin\n",
                crate::water_edge_partition::WATER_SHADER_KEY
            ),
        )
        .unwrap();
        let r_int = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_int).unwrap();
        assert_eq!(r_int.status, "FAIL");
        assert_eq!(r_int.reason_code, "water_interior_mismatch");
        assert!(!r_int.overall_pass);
        assert_eq!(r_int.exit_code(), EXIT_FAIL);

        // Case 1b: Undispatched cell modified by candidate -> FAIL
        let mut u1_bad_undisp = std::fs::read(root.join("u1_cand.bin")).unwrap();
        // Undispatched cell (2, 1, z=0) -> idx = 1*4 + 2 = 6 -> offset 24..28
        u1_bad_undisp[24..28].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(root.join("u1_cand_bad_undisp.bin"), &u1_bad_undisp).unwrap();
        let m_und = root.join("bad_undisp.txt");
        std::fs::write(
            &m_und,
            format!(
                "# G6WATEREDGE1\n\
                 name=bad_undispatched\n\
                 shader_key={}\n\
                 snapshot_dir=snap\n\
                 det_ref_source=patched_oracle_dxil\n\
                 uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand_bad_undisp.bin,det_ref=u1_det.bin\n",
                crate::water_edge_partition::WATER_SHADER_KEY
            ),
        )
        .unwrap();
        let r_und = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_und).unwrap();
        assert_eq!(r_und.status, "FAIL");
        assert!(!r_und.overall_pass);
        assert_eq!(r_und.uav_results[0].undispatched_mismatch_cells, 1);

        // Case 2: Edge tile bad value vs deterministic ref -> FAIL / water_edge_det_ref_mismatch
        let mut u1_bad_edge = std::fs::read(root.join("u1_cand.bin")).unwrap();
        // Edge cell (3, 0, z=0) -> idx = 3 -> offset 12..16 = 0 (black dot vs det_ref=1.0)
        u1_bad_edge[12..16].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(root.join("u1_cand_bad_edge.bin"), &u1_bad_edge).unwrap();
        let m_edge = root.join("bad_edge.txt");
        std::fs::write(
            &m_edge,
            format!(
                "# G6WATEREDGE1\n\
                 name=bad_edge\n\
                 shader_key={}\n\
                 snapshot_dir=snap\n\
                 det_ref_source=patched_oracle_dxil\n\
                 uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand_bad_edge.bin,det_ref=u1_det.bin\n",
                crate::water_edge_partition::WATER_SHADER_KEY
            ),
        )
        .unwrap();
        let r_edge = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_edge).unwrap();
        assert_eq!(r_edge.status, "FAIL");
        assert_eq!(r_edge.reason_code, "water_edge_det_ref_mismatch");
        assert!(!r_edge.overall_pass);
        assert!(r_edge.uav_results[0].interior_vs_oracle.as_ref().unwrap().passed);
        assert!(!r_edge.uav_results[0].edge_vs_det_ref.as_ref().unwrap().passed);
        assert_eq!(r_edge.exit_code(), EXIT_FAIL);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn water_edge_partition_blocks_missing_ref_incomplete_mask_and_forbids_cand_ref() {
        let (root, snap_dir) = build_cleanroom_water_case_dir("neg_missing_and_anticheat");

        // Case 3: Missing independent deterministic reference -> BLOCKED (exit 2), NEVER PASS
        let m_nodet = root.join("missing_det_ref.txt");
        std::fs::write(
            &m_nodet,
            format!(
                "# G6WATEREDGE1\n\
                 name=missing_det_ref\n\
                 shader_key={}\n\
                 snapshot_dir=snap\n\
                 uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=-\n",
                crate::water_edge_partition::WATER_SHADER_KEY
            ),
        )
        .unwrap();
        let r_nodet = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_nodet).unwrap();
        assert_eq!(r_nodet.status, "BLOCKED");
        assert_eq!(r_nodet.reason_code, "missing_independent_deterministic_ref");
        assert!(!r_nodet.overall_pass);
        assert_eq!(r_nodet.raw_full_domain_pass, Some(false));
        assert_eq!(r_nodet.exit_code(), EXIT_MISSING_INPUT);
        assert!(r_nodet.missing_fields.iter().any(|s| s.contains("independent_det_ref_file")));

        // Anti-cheat 3b: Aliasing candidate as det_ref -> FAIL / candidate_as_reference_forbidden
        let m_alias = root.join("cand_as_ref.txt");
        std::fs::write(
            &m_alias,
            format!(
                "# G6WATEREDGE1\n\
                 name=cand_as_ref\n\
                 shader_key={}\n\
                 snapshot_dir=snap\n\
                 det_ref_source=patched_oracle_dxil\n\
                 uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=u1_cand.bin\n",
                crate::water_edge_partition::WATER_SHADER_KEY
            ),
        )
        .unwrap();
        let r_alias = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_alias).unwrap();
        assert_eq!(r_alias.status, "FAIL");
        assert_eq!(r_alias.reason_code, "candidate_as_reference_forbidden");
        assert!(!r_alias.overall_pass);

        // Case 4a: Incomplete external partition mask (7 of 8 cells) -> BLOCKED / water_incomplete_partition_mask
        let mask_inc = root.join("mask_incomplete.csv");
        std::fs::write(
            &mask_inc,
            "0,0,interior\n1,0,interior\n2,0,interior\n3,0,edge\n0,1,edge\n1,1,dead_dispatched\n2,1,undispatched\n",
        )
        .unwrap();
        let m_mask_inc = root.join("incomplete_mask.txt");
        std::fs::write(
            &m_mask_inc,
            format!(
                "# G6WATEREDGE1\n\
                 name=incomplete_mask\n\
                 shader_key={}\n\
                 snapshot_dir=snap\n\
                 det_ref_source=patched_oracle_dxil\n\
                 external_mask_file=mask_incomplete.csv\n\
                 uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=u1_det.bin\n",
                crate::water_edge_partition::WATER_SHADER_KEY
            ),
        )
        .unwrap();
        let r_minc = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_mask_inc).unwrap();
        assert_eq!(r_minc.status, "BLOCKED");
        assert_eq!(r_minc.reason_code, "water_incomplete_partition_mask");
        assert_eq!(r_minc.mask_missing_cells, 1);
        assert!(!r_minc.overall_pass);
        assert_eq!(r_minc.exit_code(), EXIT_MISSING_INPUT);

        // Case 4b: Missing classifier input (`t1+12` water surface depth deleted) -> BLOCKED / missing_water_classifier_input
        std::fs::remove_file(snap_dir.join("slot_212_pre.bin")).unwrap();
        let r_mcls = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_nodet).unwrap();
        assert_eq!(r_mcls.status, "BLOCKED");
        assert_eq!(r_mcls.reason_code, "missing_water_classifier_input");
        assert!(!r_mcls.overall_pass);
        assert_eq!(r_mcls.exit_code(), EXIT_MISSING_INPUT);

        // Scope guard: wrong shader key rejected immediately
        let m_wrong = root.join("wrong_key.txt");
        std::fs::write(
            &m_wrong,
            "# G6WATEREDGE1\nname=wrong_key\nshader_key=b6906896351000000000000000000000\nsnapshot_dir=snap\n",
        )
        .unwrap();
        let r_wrong = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_wrong).unwrap();
        assert_eq!(r_wrong.status, "FAIL");
        assert_eq!(r_wrong.reason_code, "water_edge_partition_wrong_shader_key");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn water_edge_partition_catches_overlap_nonmultiple_dims_nan_and_reverse_misclass() {
        // Case 5: Overlapping tiles (two dispatched tiles map to same froxel (1,0)) -> FAIL / water_tile_overlap_detected
        {
            let (root, snap_dir) = build_cleanroom_water_case_dir("neg_overlap");
            // Overwrite tile list with duplicate (8,0) tile
            let dup_tiles: Vec<(u16, u16)> = vec![(0, 0), (8, 0), (8, 0), (16, 0), (24, 0), (0, 8)];
            let mut ei = Vec::new();
            ei.extend_from_slice(&(dup_tiles.len() as u32).to_le_bytes());
            ei.extend_from_slice(&1u32.to_le_bytes());
            ei.extend_from_slice(&1u32.to_le_bytes());
            std::fs::write(snap_dir.join("ei_args.bin"), ei).unwrap();
            let mut tb = Vec::new();
            for (x, y) in dup_tiles {
                tb.extend_from_slice(&((x as u32) | ((y as u32) << 16)).to_le_bytes());
            }
            std::fs::write(snap_dir.join("slot_202_pre.bin"), tb).unwrap();

            let m = root.join("overlap.txt");
            std::fs::write(
                &m,
                format!(
                    "# G6WATEREDGE1\nname=overlap\nshader_key={}\nsnapshot_dir=snap\ndet_ref_source=patched_oracle_dxil\n\
                     uav=uav1_frox,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=u1_det.bin\n",
                    crate::water_edge_partition::WATER_SHADER_KEY
                ),
            )
            .unwrap();
            let r = crate::water_edge_partition::run_standalone_water_edge_manifest(&m).unwrap();
            assert_eq!(r.status, "FAIL");
            assert_eq!(r.reason_code, "water_tile_overlap_detected");
            assert_eq!(r.classification.as_ref().unwrap().overlap_cells, 1);
            assert_eq!(r.classification.as_ref().unwrap().unknown_cells, 1);
            assert!(!r.overall_pass);
            let _ = std::fs::remove_dir_all(&root);
        }

        // Case 6a & 6b: Non-multiple / non-integer dimensions
        {
            let root = std::env::temp_dir().join(format!(
                "shader_verify_water_edge_nonmult_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            // 6a: rt=20x12 (not divisible by 8!), odd tex12=39x23, frox_grid_dims=[2.5, 1.5], uav=3x2x1
            let snap_ok = root.join("snap_partial_ok");
            let mut tex12 = vec![0.0f32; 39 * 23];
            // Tile (0,0) full interior -> fill top-left 16x16 texels
            for y in 0..16 {
                for x in 0..16 {
                    tex12[y * 39 + x] = 0.5;
                }
            }
            // Partial boundary tile (16, 8): px in 16..20, py in 8..12 (only 4x4 in-bounds!).
            // Leave (16,8) dead and set pixel (19,11) alive -> uv = (19.5/20, 11.5/12) -> tex12 near (37..38, 21..22)
            tex12[22 * 39 + 38] = 0.8;
            tex12[21 * 39 + 38] = 0.8;
            crate::water_edge_partition::write_cleanroom_water_snapshot(
                &snap_ok,
                [20.0, 12.0, 1.0 / 20.0, 1.0 / 12.0],
                [2.5, 1.5],
                [3, 2, 1],
                [39, 23],
                &tex12,
                [1, 1],
                &[0.0],
                &[(0, 0), (16, 8)],
                true,
                [3, 3],
            )
            .unwrap();
            let v_ok = pack_r11g11b10_uniform(0x3C0, 0x1E0);
            let mut ora = vec![v_ok; 6];
            let det = vec![v_ok; 6];
            let cand = vec![v_ok; 6];
            ora[1 * 3 + 2] = 0; // UB on partial boundary edge cell (2,1)
            write_u32_froxel_vol(&root.join("p_ora.bin"), 3, 2, 1, &ora);
            write_u32_froxel_vol(&root.join("p_det.bin"), 3, 2, 1, &det);
            write_u32_froxel_vol(&root.join("p_cand.bin"), 3, 2, 1, &cand);
            let m_ok = root.join("partial_ok.txt");
            std::fs::write(
                &m_ok,
                format!(
                    "# G6WATEREDGE1\nname=partial_nonmult_ok\nshader_key={}\nsnapshot_dir=snap_partial_ok\ndet_ref_source=patched_oracle_dxil\n\
                     uav=uav1,slot=216,fmt=26,w=3,h=2,d=1,row_pitch=12,slice_pitch=24,oracle=p_ora.bin,cand=p_cand.bin,det_ref=p_det.bin\n",
                    crate::water_edge_partition::WATER_SHADER_KEY
                ),
            )
            .unwrap();
            let r_ok = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_ok).unwrap();
            assert_eq!(r_ok.status, "PASS_PARTITIONED_DUAL_REF", "fail={:?}", r_ok.fail_reasons);
            assert_eq!(r_ok.classification.as_ref().unwrap().interior_tiles, 1);
            assert_eq!(r_ok.classification.as_ref().unwrap().edge_tiles, 1);
            assert_eq!(r_ok.classification.as_ref().unwrap().sample_edge_coords, vec![[2, 1]]);
            assert_eq!(r_ok.raw_full_domain_pass, Some(false));

            // 6b: Non-integer froxel-per-tile straddle (`rt=20x12`, `frox_grid_dims=[3.0, 2.0]` -> single tile (8,0) straddles fx=1 & fx=2!)
            let snap_str = root.join("snap_straddle");
            crate::water_edge_partition::write_cleanroom_water_snapshot(
                &snap_str,
                [20.0, 12.0, 1.0 / 20.0, 1.0 / 12.0],
                [3.0, 2.0],
                [3, 2, 1],
                [39, 23],
                &tex12,
                [1, 1],
                &[0.0],
                &[(8, 0)],
                true,
                [3, 3],
            )
            .unwrap();
            let m_str = root.join("straddle.txt");
            std::fs::write(
                &m_str,
                format!(
                    "# G6WATEREDGE1\nname=nonmult_straddle\nshader_key={}\nsnapshot_dir=snap_straddle\ndet_ref_source=patched_oracle_dxil\n\
                     uav=uav1,slot=216,fmt=26,w=3,h=2,d=1,row_pitch=12,slice_pitch=24,oracle=p_ora.bin,cand=p_cand.bin,det_ref=p_det.bin\n",
                    crate::water_edge_partition::WATER_SHADER_KEY
                ),
            )
            .unwrap();
            let r_str = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_str).unwrap();
            assert_eq!(r_str.status, "FAIL");
            assert_eq!(r_str.reason_code, "water_non_aligned_froxel_straddle");
            assert!(r_str.classification.as_ref().unwrap().straddle_tiles >= 1);
            assert!(!r_str.overall_pass);

            let _ = std::fs::remove_dir_all(&root);
        }

        // Case 7a & 7b: Abnormal numeric values (NaN in input depth AND NaN in candidate edge output)
        {
            let (root, snap_dir) = build_cleanroom_water_case_dir("neg_nan_inf");
            // 7b first: NaN bit pattern (0x7FF) in candidate R11G11B10F on Edge cell (3,0,0)
            let mut u1_nan = std::fs::read(root.join("u1_cand.bin")).unwrap();
            u1_nan[12..16].copy_from_slice(&0x7FFu32.to_le_bytes());
            std::fs::write(root.join("u1_cand_nan.bin"), &u1_nan).unwrap();
            let m_cnan = root.join("cand_nan.txt");
            std::fs::write(
                &m_cnan,
                format!(
                    "# G6WATEREDGE1\nname=cand_edge_nan\nshader_key={}\nsnapshot_dir=snap\ndet_ref_source=patched_oracle_dxil\n\
                     uav=uav1,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand_nan.bin,det_ref=u1_det.bin\n",
                    crate::water_edge_partition::WATER_SHADER_KEY
                ),
            )
            .unwrap();
            let r_cnan = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_cnan).unwrap();
            assert_eq!(r_cnan.status, "FAIL");
            assert_eq!(r_cnan.reason_code, "water_edge_det_ref_mismatch");
            assert_eq!(r_cnan.uav_results[0].edge_vs_det_ref.as_ref().unwrap().nan_inf_count, 1);

            // 7a: Inject NaN into input depth tex12 on tile (8,0) (texel (16,0)) -> FAIL / water_abnormal_input_numeric
            let mut b12 = std::fs::read(snap_dir.join("slot_212_pre.bin")).unwrap();
            b12[16 * 4..16 * 4 + 4].copy_from_slice(&f32::NAN.to_le_bytes());
            std::fs::write(snap_dir.join("slot_212_pre.bin"), &b12).unwrap();
            let m_inan = root.join("input_nan.txt");
            std::fs::write(
                &m_inan,
                format!(
                    "# G6WATEREDGE1\nname=input_depth_nan\nshader_key={}\nsnapshot_dir=snap\ndet_ref_source=patched_oracle_dxil\n\
                     uav=uav1,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=u1_det.bin\n",
                    crate::water_edge_partition::WATER_SHADER_KEY
                ),
            )
            .unwrap();
            let r_inan = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_inan).unwrap();
            assert_eq!(r_inan.status, "FAIL");
            assert_eq!(r_inan.reason_code, "water_abnormal_input_numeric");
            assert_eq!(r_inan.classification.as_ref().unwrap().abnormal_input_tiles, 1);
            assert_eq!(r_inan.classification.as_ref().unwrap().unknown_cells, 1);
            assert!(!r_inan.overall_pass);

            let _ = std::fs::remove_dir_all(&root);
        }

        // Case 8a & 8b: Reverse misclassification (mask swaps Interior <-> Edge, AND det_ref disagrees on Interior)
        {
            let (root, _) = build_cleanroom_water_case_dir("neg_reverse_misclass");
            // 8a: External mask swaps (1,0) Interior -> edge AND (3,0) Edge -> interior
            let mask_rev = root.join("mask_rev.csv");
            std::fs::write(
                &mask_rev,
                "0,0,interior\n1,0,edge\n2,0,interior\n3,0,interior\n0,1,edge\n1,1,dead_dispatched\n2,1,undispatched\n3,1,undispatched\n",
            )
            .unwrap();
            let m_rev = root.join("rev_mask.txt");
            std::fs::write(
                &m_rev,
                format!(
                    "# G6WATEREDGE1\nname=reverse_misclass_mask\nshader_key={}\nsnapshot_dir=snap\ndet_ref_source=patched_oracle_dxil\n\
                     external_mask_file=mask_rev.csv\n\
                     uav=uav1,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=u1_det.bin\n",
                    crate::water_edge_partition::WATER_SHADER_KEY
                ),
            )
            .unwrap();
            let r_rev = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_rev).unwrap();
            assert_eq!(r_rev.status, "FAIL");
            assert_eq!(r_rev.reason_code, "water_reverse_misclassification_detected");
            assert_eq!(r_rev.mask_interior_labeled_as_edge, 1);
            assert_eq!(r_rev.mask_edge_labeled_as_interior, 1);
            assert!(!r_rev.overall_pass);

            // 8b: det_ref altered on Interior cell (0,0,0) -> caught by interior_oracle_vs_det_ref!
            let mut det_bad = std::fs::read(root.join("u1_det.bin")).unwrap();
            det_bad[0..4].copy_from_slice(&0u32.to_le_bytes());
            std::fs::write(root.join("u1_det_bad_int.bin"), &det_bad).unwrap();
            let m_det_bad = root.join("rev_det_int.txt");
            std::fs::write(
                &m_det_bad,
                format!(
                    "# G6WATEREDGE1\nname=det_ref_interior_drift\nshader_key={}\nsnapshot_dir=snap\ndet_ref_source=patched_oracle_dxil\n\
                     uav=uav1,slot=216,fmt=26,w=4,h=2,d=2,row_pitch=16,slice_pitch=32,oracle=u1_ora.bin,cand=u1_cand.bin,det_ref=u1_det_bad_int.bin\n",
                    crate::water_edge_partition::WATER_SHADER_KEY
                ),
            )
            .unwrap();
            let r_db = crate::water_edge_partition::run_standalone_water_edge_manifest(&m_det_bad).unwrap();
            assert_eq!(r_db.status, "FAIL");
            assert_eq!(
                r_db.reason_code,
                "water_reverse_misclassification_or_det_ref_interior_mismatch"
            );
            assert!(!r_db.overall_pass);

            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
