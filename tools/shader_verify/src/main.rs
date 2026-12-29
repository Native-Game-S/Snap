mod metrics;
mod png_out;
mod replay;
mod snapshot;

use anyhow::{Result, bail, ensure};
use clap::Parser;
use std::fmt::Write as _;
use std::path::PathBuf;

use crate::metrics::{UnorderedMode, evaluate_uav_slice_with_mode};
use crate::png_out::write_rgb8_png;
use crate::replay::{BackendKind, ReplayDevice};
use crate::snapshot::{CaptureSnapshot, load_rect_gs_from_g6dx, load_shader_from_g6dx};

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
    about = "Offline D3D12 WARP/HW shader equivalence verifier (§7.4 layered precision gates)"
)]
struct Cli {
    /// Captured 3D snapshot directory (containing manifest.txt + slot_*.bin)
    #[arg(long)]
    snapshot: Option<PathBuf>,

    /// Oracle G6DX v2 pack (shaders.w{64,32}.dxil.pak)
    #[arg(long)]
    oracle_pak: Option<PathBuf>,

    /// Run built-in WARP + D3D12 Debug Layer Enhanced Barriers capture/readback self-test and exit
    #[arg(long, default_value_t = false)]
    self_test_barriers: bool,

    /// Candidate clean-room G6DX v2 pack (shaders.w{64,32}.src.pak)
    #[arg(long)]
    src_pak: Option<PathBuf>,

    /// Optional standalone candidate DXIL file (inherits root_srvs/samplers from oracle)
    #[arg(long)]
    candidate_dxil: Option<PathBuf>,

    /// Override 32-hex shader key (defaults to snapshot manifest key)
    #[arg(long)]
    key: Option<String>,

    /// Backend: warp or hw
    #[arg(long, default_value = "warp")]
    backend: String,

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

    /// Output JSON report path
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
    #[arg(long = "uav-unordered")]
    uav_unordered: Vec<String>,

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum UavTargetRef {
    Idx(usize),
    Slot(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnorderedSpecKind {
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

fn parse_uav_target_ref(s: &str) -> Result<UavTargetRef> {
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
        _ => bail!("invalid unordered stride token {:?} (expected u32|u64|u32x2|u32x3|u32x4|stride:B)", t),
    };
    ensure!(stride >= 1, "unordered stride must be >= 1");
    Ok(stride)
}

fn parse_uav_unordered_spec(spec: &str) -> Result<(UavTargetRef, UnorderedSpecKind)> {
    let Some((lhs, rhs)) = spec.split_once('=') else {
        bail!("invalid --uav-unordered {:?} (expected uavN=<mode> or SLOT=<mode>)", spec);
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
            bail!("invalid @cnt clause {:?} (expected @cnt:uavM+BYTE_OFF)", parts[1]);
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
            bail!("invalid @cnt clause {:?} (expected @cnt:uavM+BYTE_OFF)", parts[1]);
        };
        let counter_ref = parse_uav_target_ref(cref_s)?;
        let counter_byte_off: usize = off_s.trim().parse()?;
        let mut base_byte_offset = 0usize;
        for extra in &parts[2..] {
            if let Some(b_s) = extra.strip_prefix("base:") {
                base_byte_offset = b_s.trim().parse()?;
            } else {
                bail!("unexpected extra clause {:?} in --uav-unordered {:?}", extra, spec);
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
        ensure!(parts.len() == 2, "unexpected extra clauses after @bucket_elems in {:?}", spec);
        let bucket_elems: usize = be_s.trim().parse()?;
        ensure!(bucket_elems >= 1, "bucket_elems must be >= 1");
        return Ok((target, UnorderedSpecKind::BucketedMultiset { stride, bucket_elems }));
    }
    bail!("unrecognized --uav-unordered modifier {:?} in {:?}", parts[1], spec);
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.self_test_barriers {
        crate::replay::run_warp_debug_barrier_selftest()?;
        println!("[shader_verify] SELF_TEST_BARRIERS: PASS (WARP + D3D12 Debug Layer, 0 errors, non-zero readback verified)");
        return Ok(());
    }
    let snapshot_path = cli
        .snapshot
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("--snapshot is required"))?;
    let oracle_pak_path = cli
        .oracle_pak
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("--oracle-pak is required"))?;
    let snap = CaptureSnapshot::load(snapshot_path)?;
    let key_hex = cli.key.as_deref().unwrap_or(&snap.key_hex);
    ensure!(!key_hex.is_empty(), "shader key not specified in CLI or snapshot manifest");

    let oracle_sh = load_shader_from_g6dx(oracle_pak_path, key_hex)?;
    let cand_sh = if let Some(sp) = &cli.src_pak {
        load_shader_from_g6dx(sp, key_hex)?
    } else if let Some(dx_path) = &cli.candidate_dxil {
        let mut cloned = oracle_sh.clone();
        cloned.dxil = std::fs::read(dx_path)?;
        cloned
    } else {
        bail!("must supply either --src-pak or --candidate-dxil");
    };

    let backend = match cli.backend.to_ascii_lowercase().as_str() {
        "warp" => BackendKind::Warp,
        "hw" | "hardware" => BackendKind::Hardware,
        other => bail!("invalid --backend {:?} (expected warp|hw)", other),
    };

    let dev_id = cli
        .adapter_device_id
        .as_deref()
        .map(|s| {
            let clean = s.trim().trim_start_matches("0x").trim_start_matches("0X");
            u32::from_str_radix(clean, 16)
        })
        .transpose()?;
    let mut dev = ReplayDevice::create(
        backend,
        cli.adapter_substr.as_deref(),
        dev_id,
        cli.d3d12_debug,
    )?;
    let (oracle_uavs, oracle_gpu_ms, cand_uavs, cand_gpu_ms) = if snap.is_gfx {
        ensure!(!snap.vs_key_hex.is_empty(), "GFX snapshot missing vs_key");
        let vs_sh = load_shader_from_g6dx(oracle_pak_path, &snap.vs_key_hex)?;
        let gs_dxil = if snap.has_rect_gs {
            Some(load_rect_gs_from_g6dx(oracle_pak_path, &vs_sh.dxil)?)
        } else {
            None
        };
        let (o_map, o_ms) = if cli.oracle_live_post {
            let mut m = std::collections::BTreeMap::new();
            for rtv in &snap.rtvs {
                m.insert(rtv.rtv_idx, std::fs::read(&rtv.post_file)?);
            }
            (m, None)
        } else {
            dev.replay_graphics(
                &snap,
                &vs_sh,
                gs_dxil.as_deref(),
                &oracle_sh,
                cli.gfx_depth_func,
                cli.bench_iters,
            )?
        };
        let (c_map, c_ms) = dev.replay_graphics(
            &snap,
            &vs_sh,
            gs_dxil.as_deref(),
            &cand_sh,
            cli.gfx_depth_func,
            cli.bench_iters,
        )?;
        (o_map, o_ms, c_map, c_ms)
    } else {
        let (o_map, o_ms) = if cli.oracle_live_post {
            let mut m = std::collections::BTreeMap::new();
            for slot in snap.slots.iter().filter(|s| s.is_uav) {
                if let Some(post_p) = &slot.post_file {
                    m.insert(slot.heap_slot, std::fs::read(post_p)?);
                }
            }
            (m, None)
        } else {
            dev.replay_compute(&snap, &oracle_sh, cli.bench_iters)?
        };
        let (c_map, c_ms) = dev.replay_compute(&snap, &cand_sh, cli.bench_iters)?;
        (o_map, o_ms, c_map, c_ms)
    };
    if let (Some(om), Some(cm)) = (oracle_gpu_ms, cand_gpu_ms) {
        let delta_pct = if om > 0.0 { (cm - om) / om * 100.0 } else { 0.0 };
        println!(
            "[shader_verify] GPU_BENCH key={} wave={} adapter='{}' iters={} | oracle_ms={:.4} cand_ms={:.4} delta={:+.2}%",
            &key_hex[..12],
            oracle_sh.wave,
            dev.adapter_name,
            cli.bench_iters,
            om,
            cm,
            delta_pct
        );
    }

    let mut uav_fmt_by_idx: std::collections::BTreeMap<usize, u32> = std::collections::BTreeMap::new();
    let mut uav_fmt_by_slot: std::collections::BTreeMap<u32, u32> = std::collections::BTreeMap::new();
    for spec in &cli.uav_formats {
        let Some((lhs, rhs)) = spec.split_once('=') else {
            bail!("invalid --uav-format {:?} (expected uavN=FMT or SLOT=FMT)", spec);
        };
        let fmt: u32 = rhs.trim().parse()?;
        if let Some(rest) = lhs.trim().strip_prefix("uav") {
            uav_fmt_by_idx.insert(rest.parse()?, fmt);
        } else {
            uav_fmt_by_slot.insert(lhs.trim().parse()?, fmt);
        }
    }

    let mut uav_unord_by_idx: std::collections::BTreeMap<usize, UnorderedSpecKind> =
        std::collections::BTreeMap::new();
    let mut uav_unord_by_slot: std::collections::BTreeMap<u32, UnorderedSpecKind> =
        std::collections::BTreeMap::new();
    for spec in &cli.uav_unordered {
        let (tref, kind) = parse_uav_unordered_spec(spec)?;
        match tref {
            UavTargetRef::Idx(i) => {
                uav_unord_by_idx.insert(i, kind);
            }
            UavTargetRef::Slot(s) => {
                uav_unord_by_slot.insert(s, kind);
            }
        }
    }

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
    let targets: Vec<EvalTarget> = if snap.is_gfx {
        snap.rtvs
            .iter()
            .enumerate()
            .map(|(i, rtv)| {
                let eval_fmt = uav_fmt_by_slot
                    .get(&rtv.rtv_idx)
                    .or_else(|| uav_fmt_by_idx.get(&i))
                    .copied()
                    .unwrap_or(rtv.view_fmt);
                let unordered_spec = uav_unord_by_slot
                    .get(&rtv.rtv_idx)
                    .or_else(|| uav_unord_by_idx.get(&i))
                    .cloned();
                EvalTarget {
                    idx: i,
                    id: rtv.rtv_idx,
                    label_prefix: "rtv",
                    eval_fmt,
                    width: rtv.width,
                    height: rtv.height,
                    row_pitch: rtv.row_pitch,
                    depth: 1,
                    post_file: Some(rtv.post_file.clone()),
                    unordered_spec,
                }
            })
            .collect()
    } else {
        snap.slots
            .iter()
            .filter(|s| s.is_uav)
            .enumerate()
            .map(|(uav_idx, slot)| {
                let eval_fmt = uav_fmt_by_slot
                    .get(&slot.heap_slot)
                    .or_else(|| uav_fmt_by_idx.get(&uav_idx))
                    .copied()
                    .unwrap_or(slot.view_fmt);
                let unordered_spec = uav_unord_by_slot
                    .get(&slot.heap_slot)
                    .or_else(|| uav_unord_by_idx.get(&uav_idx))
                    .cloned();
                EvalTarget {
                    idx: uav_idx,
                    id: slot.heap_slot,
                    label_prefix: "slot",
                    eval_fmt,
                    width: slot.width as u32,
                    height: slot.height,
                    row_pitch: slot.row_pitch,
                    depth: if slot.res_dim == 4 { u32::from(slot.depth_or_array) } else { 1 },
                    post_file: slot.post_file.clone(),
                    unordered_spec,
                }
            })
            .collect()
    };

    // Reject typos: every --uav-unordered target must match an existing UAV/RTV in the snapshot.
    for &idx in uav_unord_by_idx.keys() {
        ensure!(
            targets.iter().any(|t| t.idx == idx),
            "--uav-unordered uav{} does not exist in snapshot (count={})",
            idx,
            targets.len()
        );
    }
    for &slot in uav_unord_by_slot.keys() {
        ensure!(
            targets.iter().any(|t| t.id == slot),
            "--uav-unordered slot {} does not exist in snapshot",
            slot
        );
    }

    // Preload live post files so counter-bounded unordered sanity checks can read counter UAVs.
    let mut live_posts: std::collections::BTreeMap<u32, Vec<u8>> = std::collections::BTreeMap::new();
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
                .ok_or_else(|| anyhow::anyhow!("counter ref uav{} not found in snapshot", i)),
            UavTargetRef::Slot(s) => targets
                .iter()
                .find(|t| t.id == s)
                .map(|t| t.id)
                .ok_or_else(|| anyhow::anyhow!("counter ref slot {} not found in snapshot", s)),
        }
    };

    let resolve_mode = |t: &EvalTarget,
                        a_map: &std::collections::BTreeMap<u32, Vec<u8>>,
                        b_map: &std::collections::BTreeMap<u32, Vec<u8>>|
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
                    let abuf = a_map.get(&cid).ok_or_else(|| {
                        anyhow::anyhow!("counter UAV id={} missing from oracle/lhs map", cid)
                    })?;
                    let bbuf = b_map.get(&cid).ok_or_else(|| {
                        anyhow::anyhow!("counter UAV id={} missing from cand/rhs map", cid)
                    })?;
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
                    let abuf = a_map.get(&cid).ok_or_else(|| {
                        anyhow::anyhow!("counter UAV id={} missing from oracle/lhs map", cid)
                    })?;
                    let bbuf = b_map.get(&cid).ok_or_else(|| {
                        anyhow::anyhow!("counter UAV id={} missing from cand/rhs map", cid)
                    })?;
                    let oracle_total = read_u32_at(abuf, counter_byte_off, "oracle")?;
                    let cand_total = read_u32_at(bbuf, counter_byte_off, "cand")?;
                    Ok(UnorderedMode::GroupPrefixAlloc {
                        group_elems,
                        oracle_total,
                        cand_total,
                    })
                }
            }
        } else if cli.unordered_u32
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

    let mut overall_pass = true;
    let mut json_rows = Vec::new();
    for t in &targets {
        let Some(ob) = oracle_uavs.get(&t.id) else { continue };
        let Some(cb) = cand_uavs.get(&t.id) else { continue };

        // Optional live-capture sanity check: Oracle_replay vs live post_file
        let mut live_sanity_note = String::from("n/a");
        if let Some(live_post) = live_posts.get(&t.id) {
            if live_post.len() == ob.len() {
                let sanity_mode = resolve_mode(t, &live_posts, &oracle_uavs)?;
                let (srep, _) = evaluate_uav_slice_with_mode(
                    live_post,
                    ob,
                    t.eval_fmt,
                    t.width,
                    t.height,
                    t.row_pitch,
                    t.depth,
                    &sanity_mode,
                )?;
                live_sanity_note = format!(
                    "pass={} mae={:.3e} max_abs={:.3e}",
                    srep.passed, srep.mae, srep.max_abs_err
                );
            }
        }

        let eval_mode = resolve_mode(t, &oracle_uavs, &cand_uavs)?;
        let (rep, imgs) = evaluate_uav_slice_with_mode(
            ob,
            cb,
            t.eval_fmt,
            t.width,
            t.height,
            t.row_pitch,
            t.depth,
            &eval_mode,
        )?;
        if !rep.passed {
            overall_pass = false;
        }
        if let (Some(od), Some(im)) = (&cli.out_dir, &imgs) {
            let amp_p = od.join(format!("{}_{}_diff_amp.png", t.label_prefix, t.id));
            let ev4_p = od.join(format!("{}_{}_ev4_diff.png", t.label_prefix, t.id));
            write_rgb8_png(&amp_p, im.width, im.height, &im.amp_diff_rgb)?;
            write_rgb8_png(&ev4_p, im.width, im.height, &im.ev4_diff_rgb)?;
        }
        println!(
            "[shader_verify] key={} wave={} backend={}({}) {}={} {} => {} | MAE={:.3e} |ME|={:.3e} max_abs={:.3e} smape99.9={:.4}% ulp99.9={} ulp_max={} ev4_psnr={:.2}dB ev6_psnr={:.2}dB de4={:.2} nan={} pre_nan={} black={} | live_oracle_sanity=({})",
            &key_hex[..12],
            oracle_sh.wave,
            cli.backend,
            dev.adapter_name,
            if snap.is_gfx { "rtv_idx" } else { "uav_slot" },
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
            if cli.dump_top_diffs > 0 {
                for d in rep.top_diffs.iter().take(cli.dump_top_diffs) {
                    println!("    DIFF ({},{},{}) {}", d.x, d.y, d.z, d.detail);
                }
            }
        }
        let reasons_json: Vec<String> = rep
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", r.replace('"', "\\\"")))
            .collect();
        json_rows.push(format!(
            "    {{\"heap_slot\": {}, \"domain\": \"{}\", \"passed\": {}, \"mae\": {:.6e}, \"signed_me\": {:.6e}, \"max_abs_err\": {:.6e}, \"dark_smape_p999\": {:.6}, \"dark_smape_max\": {:.6}, \"ulp_p999\": {}, \"ulp_max\": {}, \"ulp_zero_pct\": {:.4}, \"psnr_db\": {:.2}, \"ev4_psnr_db\": {:.2}, \"ev6_psnr_db\": {:.2}, \"ev4_max_de\": {:.3}, \"ev6_max_de\": {:.3}, \"nan_inf\": {}, \"preexisting_nan_inf\": {}, \"dark_black_dots\": {}, \"bit_mismatches\": {}, \"live_oracle_sanity\": \"{}\", \"fail_reasons\": [{}]}}",
            t.id,
            rep.domain,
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
            live_sanity_note.replace('"', "\\\""),
            reasons_json.join(", ")
        ));
    }

    if let Some(jp) = &cli.json_out {
        if let Some(parent) = jp.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut js = String::new();
        writeln!(&mut js, "{{")?;
        writeln!(&mut js, "  \"key\": \"{}\",", key_hex)?;
        writeln!(&mut js, "  \"name\": \"{}\",", snap.name.replace('"', "\\\""))?;
        writeln!(&mut js, "  \"wave\": {},", oracle_sh.wave)?;
        writeln!(&mut js, "  \"backend\": \"{}\",", cli.backend)?;
        writeln!(&mut js, "  \"adapter\": \"{}\",", dev.adapter_name.replace('"', "\\\""))?;
        writeln!(&mut js, "  \"is_gfx\": {},", snap.is_gfx)?;
        writeln!(&mut js, "  \"is_indirect\": {},", snap.is_indirect)?;
        if let Some(om) = oracle_gpu_ms {
            writeln!(&mut js, "  \"oracle_gpu_ms\": {:.5},", om)?;
        }
        if let Some(cm) = cand_gpu_ms {
            writeln!(&mut js, "  \"cand_gpu_ms\": {:.5},", cm)?;
        }
        writeln!(&mut js, "  \"overall_pass\": {},", overall_pass)?;
        writeln!(&mut js, "  \"uavs\": [")?;
        writeln!(&mut js, "{}", json_rows.join(",\n"))?;
        writeln!(&mut js, "  ]")?;
        writeln!(&mut js, "}}")?;
        std::fs::write(jp, js)?;
    }

    ensure!(overall_pass, "shader_verify FAILED for {}", key_hex);
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::metrics::evaluate_uav_slice;
    use crate::png_out::encode_rgb8_png;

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
        // pixel 0: R=NaN (0x7FF), G=0, B=0; pixels 1..3: finite 1.0 (0x3C0 in R)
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
        // Entire R32F image has |v| <= 1.0 (all 0.0) except pixel 0 in Candidate = 0.05.
        // Previously `max_abs >= 1e-3 && max_rel_gt1 >= 1e-3` missed this because max_rel_gt1 == 0!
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

        // Also check |v| > 1.0 relative error >= 1e-3 fails even when max_abs_le1 == 0.
        let mut ora_hi = vec![0u8; 16 * 16 * 4];
        for i in 0..256 {
            ora_hi[i * 4..i * 4 + 4].copy_from_slice(&10.0f32.to_le_bytes());
        }
        let mut cand_hi = ora_hi.clone();
        cand_hi[0..4].copy_from_slice(&10.05f32.to_le_bytes()); // rel = 0.005 >= 1e-3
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
        let snap = crate::snapshot::CaptureSnapshot::load(&dir).unwrap();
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
        let snap = crate::snapshot::CaptureSnapshot::load(&dir).unwrap();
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

        // 12-byte structured records (e.g. shadowmask 3x u32 append list)
        let r0: [u32; 3] = [0x11223344, 0xAAAA0001, 0];
        let r1: [u32; 3] = [0x55667788, 0xBBBB0002, 0];
        let r2: [u32; 3] = [0x99AABBCC, 0xCCCC0003, 0];
        let r3: [u32; 3] = [0x11223344, 0xAAAA0001, 0]; // intentional duplicate
        let pack12 = |recs: &[[u32; 3]]| -> Vec<u8> {
            recs.iter()
                .flat_map(|r| r.iter().flat_map(|w| w.to_le_bytes()))
                .collect()
        };
        let ora = pack12(&[r0, r1, r2, r3]);
        let perm = pack12(&[r2, r3, r0, r1]);
        let diff_bit = pack12(&[r2, r3, [0x11223345, 0xAAAA0001, 0], r1]);
        let diff_mult = pack12(&[r2, r2, r0, r1]); // same unique set {r0,r1,r2}, wrong multiplicity!

        // Strictly ordered mode MUST reject permutation
        let (ro, _) =
            evaluate_uav_slice_with_mode(&ora, &perm, 0, 48, 1, 48, 1, &UnorderedMode::Ordered)
                .unwrap();
        assert!(!ro.passed, "ordered mode must fail on permuted records");

        // Unordered stride=12 MUST accept exact multiset permutation
        let m12 = UnorderedMode::SortedMultiset { stride: 12 };
        let (rp, _) = evaluate_uav_slice_with_mode(&ora, &perm, 0, 48, 1, 48, 1, &m12).unwrap();
        assert!(rp.passed, "permuted identical multiset must pass: {:?}", rp.fail_reasons);
        assert_eq!(rp.bit_mismatches, 0);

        // Single-bit flip in any record MUST fail
        let (rb, _) = evaluate_uav_slice_with_mode(&ora, &diff_bit, 0, 48, 1, 48, 1, &m12).unwrap();
        assert!(!rb.passed, "single-bit difference must fail");
        assert!(rb.bit_mismatches > 0);

        // Multiplicity mismatch ([r0,r0,r1,r2] vs [r0,r1,r2,r2]) MUST fail
        let (rm, _) = evaluate_uav_slice_with_mode(&ora, &diff_mult, 0, 48, 1, 48, 1, &m12).unwrap();
        assert!(!rm.passed, "multiplicity mismatch must fail");

        // Also test stride=8 records (shadowmask 2x u32 append list) even when view_fmt=41 (R32F bitcast)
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

        // 4-byte header + 3 active 8-byte records + 2 untouched 8-byte tail records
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

        // Counter mismatch MUST fail
        let m_cnt_bad = UnorderedMode::CounterBounded {
            stride: 8,
            oracle_count: 3,
            cand_count: 2,
            base_byte_offset: 4,
        };
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_ok, 0, 44, 1, 44, 1, &m_cnt_bad).unwrap().0.passed);

        // Stray write into untouched tail beyond active_count MUST fail
        let mut cand_tail_bad = cand_ok.clone();
        cand_tail_bad[4 + 3 * 8] ^= 0x01;
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_tail_bad, 0, 44, 1, 44, 1, &m_ok).unwrap().0.passed);

        // Header prefix mismatch MUST fail
        let mut cand_hdr_bad = cand_ok.clone();
        cand_hdr_bad[0] ^= 0xFF;
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_hdr_bad, 0, 44, 1, 44, 1, &m_ok).unwrap().0.passed);
    }

    #[test]
    fn unordered_bucketed_multiset_allows_intra_bucket_rejects_cross_bucket() {
        use crate::metrics::{UnorderedMode, evaluate_uav_slice_with_mode};

        let pack4 = |xs: &[u32]| -> Vec<u8> { xs.iter().flat_map(|x| x.to_le_bytes()).collect() };
        // 2 buckets of 3 u32 elements each: [10,20,30] | [40,50,60]
        let ora = pack4(&[10, 20, 30, 40, 50, 60]);
        let intra = pack4(&[30, 10, 20, 60, 40, 50]); // permuted within each bucket -> PASS
        let cross = pack4(&[10, 20, 40, 30, 50, 60]); // 30 & 40 swapped across buckets -> FAIL
        let mb = UnorderedMode::BucketedMultiset {
            stride: 4,
            bucket_elems: 3,
        };
        assert!(evaluate_uav_slice_with_mode(&ora, &intra, 42, 6, 1, 24, 1, &mb).unwrap().0.passed);
        assert!(!evaluate_uav_slice_with_mode(&ora, &cross, 42, 6, 1, 24, 1, &mb).unwrap().0.passed);
    }

    #[test]
    fn parse_uav_unordered_spec_valid_and_invalid() {
        use super::{UavTargetRef, UnorderedSpecKind, parse_uav_unordered_spec};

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
        // 3 groups of 4 elements:
        // Group 0 counts [2, 0, 3, 1] (total 6)
        // Group 1 counts [0, 0, 0, 0] (total 0)
        // Group 2 counts [4, 1, 0, 2] (total 7) -> grand total = 13
        // Oracle order: G0@0, G1@6, G2@6
        let ora = pack4(&[
            0, 2, 2, 5, // G0 base=0
            6, 6, 6, 6, // G1 base=6 (empty)
            6, 10, 11, 11, // G2 base=6
        ]);
        // Candidate order: G2@0, G0@7, G1@13 -> valid permutation => PASS
        let cand_ok = pack4(&[
            7, 9, 9, 12, // G0 base=7
            13, 13, 13, 13, // G1 base=13 (empty)
            0, 4, 5, 5, // G2 base=0
        ]);
        let mode_ok = UnorderedMode::GroupPrefixAlloc {
            group_elems: 4,
            oracle_total: 13,
            cand_total: 13,
        };
        assert!(evaluate_uav_slice_with_mode(&ora, &cand_ok, 42, 12, 1, 48, 1, &mode_ok).unwrap().0.passed);

        // Wrong intra-group delta (lane 1 in G0) -> FAIL
        let bad_delta = pack4(&[7, 10, 9, 12, 13, 13, 13, 13, 0, 4, 5, 5]);
        assert!(!evaluate_uav_slice_with_mode(&ora, &bad_delta, 42, 12, 1, 48, 1, &mode_ok).unwrap().0.passed);

        // Overlapping non-empty group bases (G0@4 overlaps G2@0..7) -> FAIL
        let bad_overlap = pack4(&[4, 6, 6, 9, 13, 13, 13, 13, 0, 4, 5, 5]);
        assert!(!evaluate_uav_slice_with_mode(&ora, &bad_overlap, 42, 12, 1, 48, 1, &mode_ok).unwrap().0.passed);

        // Total mismatch -> FAIL
        let mode_bad_tot = UnorderedMode::GroupPrefixAlloc {
            group_elems: 4,
            oracle_total: 13,
            cand_total: 12,
        };
        assert!(!evaluate_uav_slice_with_mode(&ora, &cand_ok, 42, 12, 1, 48, 1, &mode_bad_tot).unwrap().0.passed);
    }
}
