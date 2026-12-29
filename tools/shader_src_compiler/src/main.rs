mod cache;
mod dxc_ffi;
mod g6dx;
mod manifest;
mod pc_contracts;
mod rect_gs;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::cache::{CacheInputs, DiskCache};
use crate::dxc_ffi::{DxcRuntime, compile_and_validate, init_dxc_runtime};
use crate::g6dx::{
    ENTRY_FLAG_FOLD_1D_X4, ENTRY_FLAG_IS_PS, ENTRY_FLAG_VALIDATED, G6dxOraclePak, G6dxRectGsEntry,
    G6dxWriteEntry, build_g6dx_v2, extract_dxbc_part,
};
use crate::manifest::{Manifest, ShaderEntry, StaticSamplersSpec, WavePolicy};
use crate::pc_contracts::enforce_abi_and_contract_guard;

#[derive(Parser)]
#[command(
    name = "shader_src_compiler",
    about = "Clean-room non-GPL offline HLSL shader compiler producing G6DX v2 override packs"
)]
struct Cli {
    /// Path to shaders_src/manifest.toml
    #[arg(long, default_value = "shaders_src/manifest.toml")]
    manifest: PathBuf,

    /// Read-only Oracle G6DX v2 pack (shaders.w{64,32}.dxil.pak) for inherit_oracle samplers & ABI cross-check
    #[arg(long)]
    oracle_pak: Option<PathBuf>,

    /// Output G6DX v2 override pack (e.g. assets/shaders.w64.src.pak)
    #[arg(long)]
    out_pak: Option<PathBuf>,

    /// Target host wave width (64 or 32)
    #[arg(long, default_value_t = 64)]
    wave: u32,

    /// BLAKE3 incremental cache directory
    #[arg(long, default_value = "target/shader_src_cache")]
    cache_dir: PathBuf,

    /// Directory containing dxcompiler.dll and dxil.dll (auto-discovers Windows SDK if omitted)
    #[arg(long)]
    dxc_dir: Option<PathBuf>,

    /// Only include/compile these comma-separated 32-hex keys (dev fast path)
    #[arg(long)]
    only_keys: Option<String>,

    /// Comma-separated 32-hex keys forced disabled (instant CLI rollback to Oracle)
    #[arg(long)]
    disable_source_keys: Option<String>,

    /// Comma-separated family names forced disabled (instant CLI rollback to Oracle)
    #[arg(long)]
    disable_source_family: Option<String>,

    /// Worker thread count (default: logical CPU count)
    #[arg(long)]
    threads: Option<usize>,

    /// Validate manifest, compile and check ABI without writing --out-pak
    #[arg(long, default_value_t = false)]
    check_only: bool,

    /// Optional JSON build metrics output path
    #[arg(long)]
    report_json: Option<PathBuf>,
}

struct CompiledRecord {
    entry: G6dxWriteEntry,
    key_hex: String,
    name: String,
    cache_hit: bool,
    dxil_len: usize,
    oracle_dxil_len: Option<usize>,
    rect_gs: Option<G6dxRectGsEntry>,
}

fn parse_csv_set(opt: &Option<String>) -> BTreeSet<String> {
    opt.as_deref()
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn compile_manifest(
    manifest_path: &Path,
    oracle_pak_path: Option<&Path>,
    wave: u32,
    cache_dir: &Path,
    dxc_dir: Option<&Path>,
    only_keys: &BTreeSet<String>,
    disabled_keys: &BTreeSet<String>,
    disabled_families: &BTreeSet<String>,
    threads: usize,
) -> Result<(Vec<CompiledRecord>, f64)> {
    let t0 = Instant::now();
    ensure!(matches!(wave, 32 | 64), "--wave must be 64 or 32, got {}", wave);

    let manifest = Manifest::load(manifest_path)?;
    let manifest_dir = manifest_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let repo_root = manifest_dir
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let oracle = match oracle_pak_path {
        Some(p) => {
            let o = G6dxOraclePak::load(p)?;
            ensure!(
                o.wave == wave,
                "Oracle pack wave={} does not match requested --wave={}",
                o.wave,
                wave
            );
            Some(o)
        }
        None => None,
    };

    // Filter active shaders
    let active: Vec<&ShaderEntry> = manifest
        .shaders
        .iter()
        .filter(|s| {
            if !manifest.is_shader_active(s) {
                return false;
            }
            if disabled_keys.contains(&s.key_hex) || disabled_families.contains(&s.family.to_ascii_lowercase()) {
                return false;
            }
            if !only_keys.is_empty() && !only_keys.contains(&s.key_hex) {
                return false;
            }
            match s.wave_policy {
                WavePolicy::AutoWave64_32
                | WavePolicy::Wave64ExplicitW32Agnostic
                | WavePolicy::NoWaveDefine => true,
                WavePolicy::Wave64Only => wave == 64,
                WavePolicy::Wave32Only => wave == 32,
            }
        })
        .collect();

    if active.is_empty() {
        return Ok((Vec::new(), t0.elapsed().as_secs_f64() * 1000.0));
    }

    let rt: &'static DxcRuntime = init_dxc_runtime(dxc_dir)?;
    let cache = DiskCache::new(cache_dir)?;

    let mut base_include_dirs: Vec<PathBuf> = Vec::new();
    for inc in &manifest.compiler.extra_include_dirs {
        let p = PathBuf::from(inc);
        if p.is_absolute() {
            base_include_dirs.push(p);
        } else {
            let from_repo = repo_root.join(&p);
            if from_repo.is_dir() {
                base_include_dirs.push(from_repo);
            } else {
                base_include_dirs.push(manifest_dir.join(&p));
            }
        }
    }

    let next_idx = AtomicUsize::new(0);
    let results: Mutex<Vec<Result<CompiledRecord>>> = Mutex::new(Vec::with_capacity(active.len()));
    let n_workers = threads.max(1).min(active.len());

    std::thread::scope(|scope| {
        for _ in 0..n_workers {
            scope.spawn(|| {
                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= active.len() {
                        break;
                    }
                    let s = active[i];
                    let res = compile_one(
                        s,
                        &manifest,
                        &manifest_dir,
                        &base_include_dirs,
                        oracle.as_ref(),
                        wave,
                        rt,
                        &cache,
                    );
                    results.lock().push(res);
                }
            });
        }
    });

    let mut records = Vec::with_capacity(active.len());
    for r in results.into_inner() {
        records.push(r?);
    }
    records.sort_by_key(|r| r.entry.key);
    Ok((records, t0.elapsed().as_secs_f64() * 1000.0))
}

#[allow(clippy::too_many_arguments)]
fn compile_one(
    s: &ShaderEntry,
    manifest: &Manifest,
    manifest_dir: &Path,
    base_include_dirs: &[PathBuf],
    oracle: Option<&G6dxOraclePak>,
    wave: u32,
    rt: &DxcRuntime,
    cache: &DiskCache,
) -> Result<CompiledRecord> {
    let src_path = manifest_dir.join(&s.source);
    let source_bytes = std::fs::read(&src_path)
        .with_context(|| format!("reading HLSL source {} for {}", src_path.display(), s.key_hex))?;

    let mut include_dirs = Vec::with_capacity(base_include_dirs.len() + 1);
    if let Some(parent) = src_path.parent() {
        include_dirs.push(parent.to_path_buf());
    }
    include_dirs.extend_from_slice(base_include_dirs);

    let mut flags = manifest.compiler.default_flags.clone();
    flags.extend_from_slice(&s.extra_flags);

    let mut defines = s.defines.clone();
    if !matches!(s.wave_policy, WavePolicy::NoWaveDefine) {
        defines.push(format!("RAGE_HOST_WAVE={}", wave));
    }

    let cache_inp = CacheInputs {
        entry_id: &s.key_hex,
        source_bytes: &source_bytes,
        entry: &s.entry,
        profile: &s.profile,
        defines: &defines,
        flags: &flags,
        wave,
        dxcompiler_hash: &rt.dxcompiler_hash,
        dxil_hash: &rt.dxil_hash,
    };

    let (dxil, disasm, cache_hit) = if let Some(hit) = cache.try_get(&cache_inp) {
        (hit.dxil, hit.disassembly, true)
    } else {
        let compiled = compile_and_validate(
            rt,
            &s.source,
            &source_bytes,
            &include_dirs,
            &s.entry,
            &s.profile,
            &flags,
            &defines,
        )?;
        cache.put(&cache_inp, &compiled.includes, &compiled.dxil, &compiled.disassembly)?;
        (compiled.dxil, compiled.disassembly, false)
    };

    let oracle_meta = oracle.and_then(|o| o.lookup_meta(&s.key));
    let static_samplers = match &s.static_samplers {
        StaticSamplersSpec::None => Vec::new(),
        StaticSamplersSpec::ExplicitHex(v) => v.clone(),
        StaticSamplersSpec::InheritOracle => {
            let om = oracle_meta.as_ref().with_context(|| {
                format!(
                    "shader {} sets static_samplers = \"inherit_oracle\" but --oracle-pak was not provided or key missing",
                    s.key_hex
                )
            })?;
            om.static_samplers.clone()
        }
    };

    // Compile-time ABI & 121-rule PC semantic guard
    enforce_abi_and_contract_guard(s, wave, static_samplers.len(), &disasm, oracle_meta.as_ref())?;

    // If this is a VS override (stage == 0), dynamically generate & compile its rect_list_gs from new OSG1
    let mut rect_gs_out = None;
    if s.stage == 0 {
        if let Some(osg1) = extract_dxbc_part(&dxil, b"OSG1") {
            let elems = rect_gs::parse_osg1(osg1)?;
            if elems.iter().any(|e| e.semantic_name.eq_ignore_ascii_case("SV_Position")) {
                let gs_hlsl = rect_gs::generate_rect_list_gs_hlsl(&elems)?;
                let gs_compiled = compile_and_validate(
                    rt,
                    &format!("rect_gs_{}.hlsl", s.key_hex),
                    gs_hlsl.as_bytes(),
                    &[],
                    "main",
                    "gs_6_6",
                    &manifest.compiler.default_flags,
                    &[],
                )?;
                let osg1_key: [u8; 16] = blake3::hash(osg1).as_bytes()[0..16].try_into()?;
                rect_gs_out = Some(G6dxRectGsEntry {
                    osg1_key,
                    gs_dxil: gs_compiled.dxil,
                });
            }
        }
    }

    let mut entry_flags = ENTRY_FLAG_VALIDATED;
    if s.flags_override.fold_1d_x4 {
        entry_flags |= ENTRY_FLAG_FOLD_1D_X4;
    }
    if s.stage == 1 {
        entry_flags |= ENTRY_FLAG_IS_PS;
    }

    let dxil_len = dxil.len();
    let oracle_dxil_len = oracle_meta.as_ref().map(|m| m.dxil_len);
    Ok(CompiledRecord {
        entry: G6dxWriteEntry {
            key: s.key,
            stage: s.stage,
            flags: entry_flags,
            user_data_dwords: s.user_data_dwords,
            static_samplers,
            root_cbvs: s.root_cbvs.clone(),
            root_srvs: s.root_srvs.clone(),
            root_uavs: s.root_uavs.clone(),
            dxil,
        },
        key_hex: s.key_hex.clone(),
        name: s.name.clone(),
        cache_hit,
        dxil_len,
        oracle_dxil_len,
        rect_gs: rect_gs_out,
    })
}

fn write_report_json(
    path: &Path,
    wave: u32,
    elapsed_ms: f64,
    records: &[CompiledRecord],
) -> Result<()> {
    let mut s = String::new();
    let hits = records.iter().filter(|r| r.cache_hit).count();
    let misses = records.len() - hits;
    use std::fmt::Write;
    writeln!(&mut s, "{{")?;
    writeln!(&mut s, "  \"wave\": {},", wave)?;
    writeln!(&mut s, "  \"elapsed_ms\": {:.2},", elapsed_ms)?;
    writeln!(&mut s, "  \"shader_count\": {},", records.len())?;
    writeln!(&mut s, "  \"cache_hits\": {},", hits)?;
    writeln!(&mut s, "  \"cache_misses\": {},", misses)?;
    writeln!(&mut s, "  \"shaders\": [")?;
    for (idx, r) in records.iter().enumerate() {
        let comma = if idx + 1 < records.len() { "," } else { "" };
        let ora = match r.oracle_dxil_len {
            Some(v) => v.to_string(),
            None => "null".to_string(),
        };
        writeln!(
            &mut s,
            "    {{\"key\": \"{}\", \"name\": \"{}\", \"dxil_bytes\": {}, \"oracle_dxil_bytes\": {}, \"cache_hit\": {}}}{}",
            r.key_hex,
            r.name.replace('"', "\\\""),
            r.dxil_len,
            ora,
            r.cache_hit,
            comma
        )?;
    }
    writeln!(&mut s, "  ]")?;
    writeln!(&mut s, "}}")?;
    if let Some(p) = path.parent() {
        if !p.as_os_str().is_empty() {
            std::fs::create_dir_all(p)?;
        }
    }
    std::fs::write(path, s)?;
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let only_keys = parse_csv_set(&cli.only_keys);
    let disabled_keys = parse_csv_set(&cli.disable_source_keys);
    let disabled_families = parse_csv_set(&cli.disable_source_family);
    let threads = cli.threads.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    });

    let (records, elapsed_ms) = compile_manifest(
        &cli.manifest,
        cli.oracle_pak.as_deref(),
        cli.wave,
        &cli.cache_dir,
        cli.dxc_dir.as_deref(),
        &only_keys,
        &disabled_keys,
        &disabled_families,
        threads,
    )?;

    let hits = records.iter().filter(|r| r.cache_hit).count();
    let compiled = records.len() - hits;

    if let Some(report) = &cli.report_json {
        write_report_json(report, cli.wave, elapsed_ms, &records)?;
    }

    if !cli.check_only {
        if let Some(out_pak) = &cli.out_pak {
            let mut entries = Vec::with_capacity(records.len());
            let mut rect_gs = Vec::new();
            for r in &records {
                entries.push(r.entry.clone());
                if let Some(rg) = &r.rect_gs {
                    rect_gs.push(rg.clone());
                }
            }
            let bytes = build_g6dx_v2(cli.wave, entries, rect_gs)?;
            if let Some(parent) = out_pak.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let tmp = out_pak.with_extension("pak.tmp");
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, out_pak)?;
            println!(
                "[shader_src_compiler] w{} wrote {} ({} shaders, {} rect_gs, {} bytes) | compiled={} cached={} | {:.1} ms",
                cli.wave,
                out_pak.display(),
                records.len(),
                records.iter().filter(|r| r.rect_gs.is_some()).count(),
                bytes.len(),
                compiled,
                hits,
                elapsed_ms
            );
        }
    } else {
        println!(
            "[shader_src_compiler] w{} check-only PASS ({} shaders) | compiled={} cached={} | {:.1} ms",
            cli.wave,
            records.len(),
            compiled,
            hits,
            elapsed_ms
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pc_contracts::{KNOWN_PC_CONTRACTS, PcContract, expected_contract_for_key};

    fn repo_include_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("shaders_src")
            .join("include")
    }

    #[test]
    fn contracts_table_has_exact_143_unique_entries() {
        assert_eq!(KNOWN_PC_CONTRACTS.len(), 143);
        let mut uniq = BTreeSet::new();
        for &(k, _) in KNOWN_PC_CONTRACTS {
            assert_eq!(k.len(), 32, "invalid key len {}", k);
            assert!(uniq.insert(k), "duplicate contract key {}", k);
        }
        assert_eq!(
            expected_contract_for_key("cdbeec94723fcd7ae005918501ad65db"),
            Some(PcContract::EiFoldConsumerModeA)
        );
        assert_eq!(
            expected_contract_for_key("f75c3d454a44e1f94debb9a70ca62527"),
            Some(PcContract::EiFoldConsumerModeA)
        );
        assert_eq!(
            expected_contract_for_key("bbb12270190f4bdefebd9347e44a10b8"),
            Some(PcContract::EiFoldConsumerModeB)
        );
        assert_eq!(
            expected_contract_for_key("225f079ecfd85fb63e9b0454508f198d"),
            Some(PcContract::EiFoldProducerModeB)
        );
        assert_eq!(
            expected_contract_for_key("aeafbb31c67774f6624689cd4d4fc337"),
            None
        );
    }

    #[test]
    fn empty_manifest_emits_valid_empty_g6dx_v2() {
        let dir = std::env::temp_dir().join("g6_src_test_empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mpath = dir.join("manifest.toml");
        std::fs::write(
            &mpath,
            "schema_version = 1\n[compiler]\nextra_include_dirs = []\n[families.f1]\nenabled = true\n",
        )
        .unwrap();
        let (recs, _) = compile_manifest(
            &mpath,
            None,
            64,
            &dir.join("cache"),
            None,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
            2,
        )
        .unwrap();
        assert!(recs.is_empty());
        let pak = build_g6dx_v2(64, vec![], vec![]).unwrap();
        let pak_path = dir.join("empty.src.pak");
        std::fs::write(&pak_path, &pak).unwrap();
        let loaded = G6dxOraclePak::load(&pak_path).unwrap();
        assert_eq!(loaded.wave, 64);
        assert_eq!(loaded.entry_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_dxc_compile_cache_hit_transitive_include_and_abi_guard() {
        let dir = std::env::temp_dir().join("g6_src_test_dxc_full");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let inc_dir = repo_include_dir();

        // Write a helper include to verify transitive include cache invalidation
        let helper_path = dir.join("src").join("helper.hlsli");
        std::fs::write(&helper_path, "static const uint kHelperVal = 7u;\n").unwrap();

        let cs_ok = r#"
#define RAGE_USE_EI_ARGS_T244
#include "rage_abi.hlsli"
#include "rage_wave.hlsli"
#include "helper.hlsli"
RAGE_DECLARE_WAVE64_SCRATCH(s_w64, 1);
[numthreads(8, 4, 1)]
RAGE_CS_WAVESIZE
void CS_Test(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID, uint gidx : SV_GroupIndex) {
    uint lgid = rage_unfold_1d_gid(gid);
    if (rage_ei_tail_should_exit(lgid, 0u)) return;
    RWByteAddressBuffer dst = rage_raw_uav(g_rage_table_base_bytes.x, 0u);
    uint m = 0u;
    RAGE_WAVE64_BITOR(m, s_w64, lgid + kHelperVal + gtid.x, gidx >> 6, gidx & 63u);
    if (gidx == 0u) dst.Store(0u, m);
}
"#;
        std::fs::write(dir.join("src").join("test_cs.hlsl"), cs_ok).unwrap();

        let mtext = format!(
            r#"
schema_version = 1
[compiler]
extra_include_dirs = ["{}"]
default_flags = ["-O3", "-HV", "2021", "-enable-16bit-types", "-WX"]
[families.rtgi]
enabled = true
tier = "L1"
owner_subsystem = "rtgi"
[[shaders]]
key = "f75c3d454a44e1f94debb9a70ca62527"
name = "test_fg"
family = "rtgi"
enabled = true
source = "src/test_cs.hlsl"
entry = "CS_Test"
stage = "CS"
profile = "cs_6_6"
defines = []
user_data_dwords = 4
root_srvs = [244]
static_samplers = "none"
flags_override = {{ fold_1d_x4 = true }}
pc_semantic_contract = "ei_fold_consumer_mode_a"
wave_policy = "auto_wave64_32"
"#,
            inc_dir.to_string_lossy().replace('\\', "/")
        );
        let mpath = dir.join("manifest.toml");
        std::fs::write(&mpath, &mtext).unwrap();
        let cache = dir.join("cache");

        // 1. Cold compile w64 + w32
        let (r64_1, _) = compile_manifest(&mpath, None, 64, &cache, None, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new(), 2).unwrap();
        assert_eq!(r64_1.len(), 1);
        assert!(!r64_1[0].cache_hit);
        assert!(g6dx::is_dxbc_signed(&r64_1[0].entry.dxil));
        assert_eq!(r64_1[0].entry.flags & ENTRY_FLAG_FOLD_1D_X4, ENTRY_FLAG_FOLD_1D_X4);

        let (r32_1, _) = compile_manifest(&mpath, None, 32, &cache, None, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new(), 2).unwrap();
        assert_eq!(r32_1.len(), 1);
        assert!(!r32_1[0].cache_hit);
        assert_ne!(r64_1[0].entry.dxil, r32_1[0].entry.dxil);

        // 2. Warm cache hit (<1s)
        let (r64_2, ms_hit) = compile_manifest(&mpath, None, 64, &cache, None, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new(), 2).unwrap();
        assert!(r64_2[0].cache_hit, "expected BLAKE3 cache hit");
        assert!(ms_hit < 1000.0, "cache hit took {:.1} ms", ms_hit);

        // 3. Edit transitive #include helper.hlsli -> MUST invalidate cache and recompile (<1s)
        std::fs::write(&helper_path, "static const uint kHelperVal = 42u;\n").unwrap();
        let (r64_3, ms_inc) = compile_manifest(&mpath, None, 64, &cache, None, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new(), 2).unwrap();
        assert!(!r64_3[0].cache_hit, "expected cache miss after editing transitive #include");
        assert_ne!(r64_3[0].entry.dxil, r64_1[0].entry.dxil);
        assert!(ms_inc < 1000.0, "single shader incremental rebuild took {:.1} ms", ms_inc);

        // 4. Disable via CLI rollback -> 0 entries emitted
        let mut dis = BTreeSet::new();
        dis.insert("f75c3d454a44e1f94debb9a70ca62527".to_string());
        let (r_dis, _) = compile_manifest(&mpath, None, 64, &cache, None, &BTreeSet::new(), &dis, &BTreeSet::new(), 2).unwrap();
        assert!(r_dis.is_empty());

        // 5. ABI Guard MUST reject wrong pc_semantic_contract ("none" for 121-rule key)
        let bad_manifest = mtext.replace("ei_fold_consumer_mode_a", "none");
        let bad_path = dir.join("bad_manifest.toml");
        std::fs::write(&bad_path, bad_manifest).unwrap();
        let err = compile_manifest(&bad_path, None, 64, &cache, None, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new(), 2);
        assert!(err.is_err(), "ABI guard must reject wrong contract for f75c3d45");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rect_gs_osg1_parser_and_hlsl_codegen_compile() {
        let rt = init_dxc_runtime(None).unwrap();
        // Compile a minimal VS to obtain real DXBC OSG1 bytes, then generate & compile its rect_list GS!
        let vs_src = r#"
struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
    nointerpolation uint id : TEXCOORD1;
};
VsOut main(uint vid : SV_VertexID) {
    VsOut o;
    o.pos = float4(float(vid), 0.0, 0.0, 1.0);
    o.uv = float2(float(vid), 1.0);
    o.id = vid;
    return o;
}
"#;
        let flags = vec!["-O3".into(), "-HV".into(), "2021".into(), "-WX".into()];
        let vs = compile_and_validate(rt, "test_vs.hlsl", vs_src.as_bytes(), &[], "main", "vs_6_6", &flags, &[]).unwrap();
        let osg1 = extract_dxbc_part(&vs.dxil, b"OSG1").expect("VS must emit OSG1");
        let elems = rect_gs::parse_osg1(osg1).unwrap();
        assert_eq!(elems.len(), 3);
        let gs_hlsl = rect_gs::generate_rect_list_gs_hlsl(&elems).unwrap();
        let gs = compile_and_validate(rt, "gen_rect_gs.hlsl", gs_hlsl.as_bytes(), &[], "main", "gs_6_6", &flags, &[]).unwrap();
        assert!(g6dx::is_dxbc_signed(&gs.dxil));
    }

    #[test]
    fn wave64_explicit_w32_agnostic_enforces_w64_wavesize_and_w32_none() {
        let dir = std::env::temp_dir().join("shader_src_compiler_test_w64exp_w32agn");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let inc_dir = repo_include_dir();

        let cs_src = r#"
#include "rage_abi.hlsli"
#include "rage_wave.hlsli"
RAGE_CS_WAVESIZE_64_ONLY
[numthreads(8, 8, 1)]
void CS_TestW64(uint3 dtid : SV_DispatchThreadID) {
    RWByteAddressBuffer dst = rage_raw_uav(g_rage_table_base_bytes.x, 0u);
    dst.Store(dtid.x * 4u, dtid.y);
}
"#;
        std::fs::write(dir.join("src").join("test_w64.hlsl"), cs_src).unwrap();
        let mtext = format!(
            r#"
schema_version = 1
[compiler]
extra_include_dirs = ["{}"]
default_flags = ["-O3", "-HV", "2021", "-enable-16bit-types", "-WX"]
[families.test_fam]
enabled = true
tier = "L1"
owner_subsystem = "test"
[[shaders]]
key = "4791687e3a14d4cfaa7fa167cfcf4213"
name = "test_disocc"
family = "test_fam"
enabled = true
source = "src/test_w64.hlsl"
entry = "CS_TestW64"
stage = "CS"
profile = "cs_6_6"
defines = []
user_data_dwords = 4
static_samplers = "none"
flags_override = {{ fold_1d_x4 = false }}
pc_semantic_contract = "none"
wave_policy = "wave64_explicit_w32_agnostic"
"#,
            inc_dir.to_string_lossy().replace('\\', "/")
        );
        let mpath = dir.join("manifest.toml");
        std::fs::write(&mpath, &mtext).unwrap();
        let cache = dir.join("cache");

        let (r64, _) = compile_manifest(&mpath, None, 64, &cache, None, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new(), 1).unwrap();
        let (r32, _) = compile_manifest(&mpath, None, 32, &cache, None, &BTreeSet::new(), &BTreeSet::new(), &BTreeSet::new(), 1).unwrap();
        assert_eq!(r64.len(), 1);
        assert_eq!(r32.len(), 1);
        assert_ne!(r64[0].entry.dxil, r32[0].entry.dxil);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
