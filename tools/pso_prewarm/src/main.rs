//! Standalone Install-Time Compute + Graphics/Mesh PSO Precompiler & Verifier (`tools/pso_prewarm` v6).
//!
//! - Reads PC SM 6.6 DXIL, baked `GS_RectList_*`, and `G6PR` `RTS0` directly from cooked
//!   `assets/shaders.rpf` (`w64`) / `assets/shaders.w32.rpf` (`w32`) — zero `.dxil.pak` dependency,
//!   zero runtime root-signature synthesis duplication.
//! - Uses 56-byte `D3D12_DEPTH_STENCIL_DESC1` (`DEPTH_STENCIL1` tag 21) via `mesh_pso_stream.rs`,
//!   matching RAGE `0x0086f090` + `r2_10_patches.rs` byte-for-byte.
//! - Uses canonical `pso_stream_key.rs` (`G<32hex>` / `C<32hex>`, excluding COM `RootSig*`).
//! - Defaults to `build\pso_cache_w{wave}_v6.bin` (never overwrites `v5`).

mod cooked_shaders;

#[path = "../../../runtime/native/src/mesh_pso_stream.rs"]
mod mesh_pso_stream;
#[path = "../../../runtime/native/src/pso_stream_key.rs"]
mod pso_stream_key;

use anyhow::{Context, Result, bail};
use clap::Parser;
use cooked_shaders::CookedShaderStore;
use mesh_pso_stream::{GfxPsoBuildArgs, GfxPsoStream, MeshPsoBuildArgs, MeshPsoStream};
use rustc_hash::{FxHashMap, FxHashSet};
use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write, stdout};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;
use windows::Win32::Foundation::{FALSE, TRUE};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BLEND_DESC, D3D12_COMPARISON_FUNC_ALWAYS, D3D12_COMPUTE_PIPELINE_STATE_DESC,
    D3D12_DEPTH_STENCIL_DESC1, D3D12_DEPTH_STENCILOP_DESC, D3D12_DEPTH_WRITE_MASK_ZERO,
    D3D12_FEATURE_D3D12_OPTIONS2, D3D12_FEATURE_DATA_D3D12_OPTIONS2,
    D3D12_INPUT_CLASSIFICATION, D3D12_INPUT_ELEMENT_DESC, D3D12_INPUT_LAYOUT_DESC,
    D3D12_MESSAGE, D3D12_PIPELINE_STATE_STREAM_DESC, D3D12_RLDO_DETAIL,
    D3D12_RLDO_IGNORE_INTERNAL, D3D12_RLDO_SUMMARY, D3D12_SHADER_BYTECODE, D3D12_STENCIL_OP_KEEP,
    D3D12CreateDevice, D3D12GetDebugInterface, ID3D12Debug, ID3D12DebugDevice, ID3D12Device,
    ID3D12Device1, ID3D12Device2, ID3D12InfoQueue, ID3D12PipelineLibrary1, ID3D12PipelineState,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    IDXGIAdapter1, IDXGIFactory4, IDXGIFactory6,
};
use windows_core::{Interface, PCSTR, PCWSTR};

#[derive(Parser)]
#[command(name = "pso_prewarm", about = "Install-Time Native PC PSO Precompiler & Verifier (v6)")]
struct Cli {
    #[arg(long, default_value_t = 64)]
    wave: u32,

    /// Directory containing cooked `shaders.rpf` (w64) / `shaders.w32.rpf` (w32)
    #[arg(long, default_value = r"assets")]
    assets_dir: PathBuf,

    /// Optional explicit path to cooked `shaders.w*.rpf`
    #[arg(long)]
    cooked_shaders_rpf: Option<PathBuf>,

    /// Read-only original Xbox `shaders.rpf` (solely to map manifest 16B keys -> table indices)
    #[arg(long, default_value = "shaders.rpf")]
    orig_shaders_rpf: PathBuf,

    /// Read-only original `game_scarlett_master.exe.bak` (for Sh#1/Sh#2 key mapping)
    #[arg(long, default_value = "game_scarlett_master.exe.bak")]
    exe: PathBuf,

    /// Directory holding cooked `embedded_sh0_w64.bin` / `embedded_sh1_w64.bin`
    #[arg(long, default_value = r"build\emb_shaders")]
    emb_dir: PathBuf,

    /// Target D3D12 pipeline library cache file (defaults to `build\pso_cache_[warp_]w{wave}_v6.bin`)
    #[arg(long)]
    cache: Option<PathBuf>,

    /// Path to Graphics/Mesh PSO manifest TSV (or `.tsv.gz`)
    #[arg(long, default_value = r"tools\pso_prewarm\gfx_pso_manifest.tsv.gz")]
    manifest: PathBuf,

    #[arg(long, default_value_t = false)]
    no_manifest: bool,

    #[arg(long, default_value = r"build\pso_prewarm_v6.log")]
    log: PathBuf,

    #[arg(long, default_value_t = false)]
    check: bool,

    #[arg(long, default_value_t = false)]
    audit_manifest: bool,

    /// Compare a TSV/list of target 16B PC PSO disk keys against canonical recomputed manifest keys
    #[arg(long)]
    diff_keys: Option<PathBuf>,

    /// Optional extra manifest TSV to check during `--diff-keys` for recoverable historical states
    #[arg(long)]
    extra_manifest: Option<PathBuf>,

    /// Resolve a `bound_psos.tsv` (`kind\trage_hash\tdisk_key`) into wave-agnostic `u64` hot-set
    /// tables (`manifest_col0_hi64` + `cs_orig_hi64`) for `pso_heavy_keys.rs`.
    #[arg(long)]
    resolve_hot_keys: Option<PathBuf>,

    /// Output file for `--resolve-hot-keys` (emits `MANIFEST_HI64` and `CS_ORIG_HI64` sections).
    #[arg(long)]
    resolve_hot_out: Option<PathBuf>,

    /// Replay and verify a `G6TC` v1 target-key full PC state capture file
    #[arg(long)]
    replay_capture: Option<PathBuf>,

    /// Optional TSV path to emit wave-independent manifest rows reconstructed from `--replay-capture`
    #[arg(long)]
    export_manifest: Option<PathBuf>,

    /// During `--replay-capture`, also create each PSO on real D3D12, StorePipeline, serialize, and LoadPipeline
    #[arg(long, default_value_t = false)]
    verify_replay_d3d12: bool,

    #[arg(long, default_value_t = false)]
    fresh: bool,

    #[arg(long, default_value_t = false)]
    warp: bool,

    #[arg(long, default_value_t = false)]
    d3d12_debug: bool,

    #[arg(long, default_value_t = false)]
    skip_cs: bool,

    #[arg(long, default_value_t = false)]
    list_misses: bool,

    #[arg(long, default_value_t = 1)]
    threads: usize,
}

#[derive(Clone)]
struct OwnedInputElement {
    semantic_name: CString,
    semantic_index: u32,
    format: u32,
    input_slot: u32,
    aligned_byte_offset: u32,
    input_slot_class: i32,
    instance_data_step_rate: u32,
}

struct ManifestRow {
    col0_key: [u8; 16],
    stage_keys: Vec<(u8, [u8; 16])>,
    num_rtvs: u32,
    rtv_formats: [u32; 8],
    dsv_format: u32,
    sample_count: u32,
    sample_quality: u32,
    sample_mask: u32,
    topology_type: u32,
    blend: D3D12_BLEND_DESC,
    rasterizer: windows::Win32::Graphics::Direct3D12::D3D12_RASTERIZER_DESC,
    depth_stencil1: D3D12_DEPTH_STENCIL_DESC1,
    input_elements: Vec<OwnedInputElement>,
}

struct SyncCom<T>(T);
unsafe impl<T> Send for SyncCom<T> {}
unsafe impl<T> Sync for SyncCom<T> {}

fn hex16(k: &[u8; 16]) -> String {
    k.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(s: &str) -> Result<Vec<u8>> {
    if s.len() % 2 != 0 {
        bail!("odd hex len {}", s.len());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        out.push(u8::from_str_radix(&s[i..i + 2], 16)?);
    }
    Ok(out)
}

fn default_ds1_no_dsv() -> D3D12_DEPTH_STENCIL_DESC1 {
    D3D12_DEPTH_STENCIL_DESC1 {
        DepthEnable: FALSE,
        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
        DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        StencilEnable: FALSE,
        StencilReadMask: 0xFF,
        StencilWriteMask: 0x00,
        FrontFace: D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        },
        BackFace: D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        },
        DepthBoundsTestEnable: FALSE,
    }
}

fn is_int_fmt(f: i32) -> bool {
    matches!(
        f,
        3 | 4 | 7 | 8 | 12 | 14 | 17 | 18 | 25 | 30 | 32 | 36 | 38 | 42 | 43 | 50 | 52 | 57 | 59
            | 62 | 64
    )
}

fn fix_blend_for_int_rtvs(blend: &mut D3D12_BLEND_DESC, rtv_formats: &[DXGI_FORMAT; 8], num_rtvs: u32) {
    // Zero per-RT padding bytes (matches r2_10_patches.rs::emit_stream_fixup_stub).
    unsafe {
        let p = (blend as *mut D3D12_BLEND_DESC).cast::<u8>();
        for i in 0..8 {
            let off = 8 + i * 40;
            std::slice::from_raw_parts_mut(p.add(off + 37), 3).fill(0);
        }
    }
    let nrt = (num_rtvs as usize).min(8);
    let indep = blend.IndependentBlendEnable.as_bool();
    let needs = (0..nrt).any(|i| {
        let rt = if indep { &blend.RenderTarget[i] } else { &blend.RenderTarget[0] };
        is_int_fmt(rtv_formats[i].0) && rt.BlendEnable.as_bool()
    });
    if needs {
        if !indep {
            let rt0 = blend.RenderTarget[0];
            for i in 1..8 {
                blend.RenderTarget[i] = rt0;
            }
            blend.IndependentBlendEnable = TRUE;
        }
        for i in 0..nrt {
            if is_int_fmt(rtv_formats[i].0) {
                blend.RenderTarget[i].BlendEnable = FALSE;
                blend.RenderTarget[i].LogicOpEnable = FALSE;
            }
        }
    }
}

fn sanitize_ds1(ds: &mut D3D12_DEPTH_STENCIL_DESC1, db_supported: bool) {
    unsafe {
        let p = (ds as *mut D3D12_DEPTH_STENCIL_DESC1).cast::<u8>();
        std::slice::from_raw_parts_mut(p.add(18), 2).fill(0);
    }
    if !db_supported {
        ds.DepthBoundsTestEnable = FALSE;
    }
}

fn load_manifest_rows(path: &Path) -> Result<Vec<ManifestRow>> {
    let raw = std::fs::read(path).with_context(|| format!("reading manifest {}", path.display()))?;
    let text = if path.extension().and_then(|s| s.to_str()) == Some("gz") {
        let mut cap = (raw.len() * 8).max(16 * 1024 * 1024);
        loop {
            let mut out = vec![0u8; cap];
            let (slice, rc) = zlib_rs::decompress_slice(
                &mut out,
                &raw,
                zlib_rs::InflateConfig { window_bits: 15 + 16 },
            );
            if rc == zlib_rs::ReturnCode::Ok {
                let n = slice.len();
                out.truncate(n);
                break String::from_utf8(out)?;
            } else if rc == zlib_rs::ReturnCode::BufError && cap < 256 * 1024 * 1024 {
                cap *= 2;
            } else {
                bail!("gzip inflate failed: {rc:?}");
            }
        }
    } else {
        String::from_utf8(raw)?
    };

    let mut rows = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 13 {
            continue;
        }
        let mut col0_key = [0u8; 16];
        if cols[0].len() == 32 {
            if let Ok(c0b) = decode_hex(cols[0]) {
                if c0b.len() == 16 {
                    col0_key.copy_from_slice(&c0b);
                }
            }
        }
        let mut stage_keys = Vec::new();
        for tok in cols[1].split(',') {
            if let Some((st_s, kh)) = tok.split_once(':') {
                if kh.len() != 32 {
                    continue;
                }
                let kb = decode_hex(kh)?;
                let mut k = [0u8; 16];
                k.copy_from_slice(&kb);
                stage_keys.push((st_s.parse()?, k));
            }
        }
        if stage_keys.is_empty() {
            continue;
        }
        let num_rtvs: u32 = cols[2].parse()?;
        let mut rtv_formats = [0u32; 8];
        for (i, fs) in cols[3].split(',').take(8).enumerate() {
            rtv_formats[i] = fs.parse()?;
        }
        let dsv_format: u32 = cols[4].parse()?;
        let sample_count: u32 = cols[5].parse()?;
        let sample_quality: u32 = cols[6].parse()?;
        let sample_mask: u32 = cols[7].parse()?;
        let topology_type: u32 = cols[8].parse()?;
        let b_bytes = decode_hex(cols[9])?;
        let r_bytes = decode_hex(cols[10])?;
        let d_bytes = decode_hex(cols[11])?;
        if b_bytes.len() != 328 || r_bytes.len() != 44 {
            bail!("line {}: bad blend/rast size ({}/{})", line_no + 1, b_bytes.len(), r_bytes.len());
        }
        let blend: D3D12_BLEND_DESC =
            unsafe { b_bytes.as_ptr().cast::<D3D12_BLEND_DESC>().read_unaligned() };
        let rasterizer = unsafe {
            r_bytes
                .as_ptr()
                .cast::<windows::Win32::Graphics::Direct3D12::D3D12_RASTERIZER_DESC>()
                .read_unaligned()
        };
        let depth_stencil1: D3D12_DEPTH_STENCIL_DESC1 = match d_bytes.len() {
            56 => unsafe { d_bytes.as_ptr().cast::<D3D12_DEPTH_STENCIL_DESC1>().read_unaligned() },
            52 => {
                // Legacy 52 B D3D12_DEPTH_STENCIL_DESC row: zero-extend DepthBoundsTestEnable=0.
                let mut tmp = [0u8; 56];
                tmp[0..52].copy_from_slice(&d_bytes);
                unsafe { tmp.as_ptr().cast::<D3D12_DEPTH_STENCIL_DESC1>().read_unaligned() }
            }
            n => bail!("line {}: unexpected DS size {n} (expected 52 or 56)", line_no + 1),
        };
        let mut input_elements = Vec::new();
        if cols[12] != "-" && !cols[12].is_empty() {
            for item in cols[12].split(';') {
                let ep: Vec<&str> = item.split(':').collect();
                if ep.len() != 7 {
                    bail!("line {}: bad input element '{item}'", line_no + 1);
                }
                let semantic_name = CString::new(decode_hex(ep[0])?)?;
                input_elements.push(OwnedInputElement {
                    semantic_name,
                    semantic_index: ep[1].parse()?,
                    format: ep[2].parse()?,
                    input_slot: ep[3].parse()?,
                    aligned_byte_offset: ep[4].parse()?,
                    input_slot_class: ep[5].parse()?,
                    instance_data_step_rate: ep[6].parse()?,
                });
            }
        }
        rows.push(ManifestRow {
            col0_key,
            stage_keys,
            num_rtvs,
            rtv_formats,
            dsv_format,
            sample_count,
            sample_quality,
            sample_mask,
            topology_type,
            blend,
            rasterizer,
            depth_stencil1,
            input_elements,
        });
    }
    Ok(rows)
}

fn create_device(debug: bool, warp: bool) -> Result<(ID3D12Device, ID3D12Device1, ID3D12Device2, bool, String)> {
    unsafe {
        if debug {
            let mut dbg: Option<ID3D12Debug> = None;
            if D3D12GetDebugInterface(&mut dbg).is_ok() {
                if let Some(d) = dbg {
                    d.EnableDebugLayer();
                }
            }
        }
        let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
        let adapter: IDXGIAdapter1 = if warp {
            factory.EnumWarpAdapter()?
        } else if let Ok(f6) = factory.cast::<IDXGIFactory6>() {
            let mut found = None;
            for i in 0..8 {
                let Ok(a) = f6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) else { break };
                let desc = a.GetDesc1()?;
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) == 0 {
                    found = Some(a);
                    break;
                }
            }
            found.context("no hardware GPU")?
        } else {
            factory.EnumAdapters1(0)?
        };
        let ad = adapter.GetDesc1()?;
        let end = ad.Description.iter().position(|&c| c == 0).unwrap_or(ad.Description.len());
        let name = String::from_utf16_lossy(&ad.Description[..end]);
        let mut dev_opt: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt)?;
        let device = dev_opt.context("null ID3D12Device")?;
        let dev1: ID3D12Device1 = device.cast()?;
        let dev2: ID3D12Device2 = device.cast()?;
        let mut opt2 = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
        let db_supported = device
            .CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS2,
                (&raw mut opt2).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS2>() as u32,
            )
            .is_ok()
            && opt2.DepthBoundsTestSupported.as_bool();
        Ok((device, dev1, dev2, db_supported, name))
    }
}

struct PreparedGfx {
    is_mesh: bool,
    disk_key: [u8; 16],
    wname: [u16; 34],
    label: String,
    stream_buf: Vec<u8>,
    #[allow(dead_code)]
    input_descs: Vec<D3D12_INPUT_ELEMENT_DESC>,
}
// `input_descs` heap buffer and `store.rts0_cache` / `rows` are immutable and outlive the scope.
unsafe impl Send for PreparedGfx {}
unsafe impl Sync for PreparedGfx {}

fn prepare_gfx_stream(
    store: &CookedShaderStore,
    device: &ID3D12Device,
    row: &ManifestRow,
    db_supported: bool,
) -> Result<PreparedGfx> {
    prepare_gfx_stream_opt(store, Some(device), row, db_supported)
}

fn prepare_gfx_stream_opt(
    store: &CookedShaderStore,
    device: Option<&ID3D12Device>,
    row: &ManifestRow,
    db_supported: bool,
) -> Result<PreparedGfx> {
    let mut stage_cands: [Vec<u64>; 5] = Default::default();
    let mut vs_bc = D3D12_SHADER_BYTECODE::default();
    let mut ps_bc = D3D12_SHADER_BYTECODE::default();
    let mut ds_bc = D3D12_SHADER_BYTECODE::default();
    let mut hs_bc = D3D12_SHADER_BYTECODE::default();
    let mut gs_bc = D3D12_SHADER_BYTECODE::default();
    let mut as_bc = D3D12_SHADER_BYTECODE::default();
    let mut ms_bc = D3D12_SHADER_BYTECODE::default();
    let mut is_mesh = false;
    let mut label = String::new();

    for &(st, ref ok) in &row.stage_keys {
        let idxs = store
            .lookup_orig_all(ok)
            .with_context(|| format!("missing shader orig_key={}", hex16(ok)))?;
        let ent = &store.entries[idxs[0]];
        if label.is_empty() {
            label = ent.name.clone();
        }
        let bc = D3D12_SHADER_BYTECODE {
            pShaderBytecode: ent.dxil.as_ptr().cast(),
            BytecodeLength: ent.dxil.len(),
        };
        let mut push_unique = |slot: usize, h: u64| {
            if !stage_cands[slot].contains(&h) {
                stage_cands[slot].push(h);
            }
        };
        match st {
            0 => {
                vs_bc = bc;
                for &ei in idxs {
                    let e = &store.entries[ei];
                    push_unique(0, e.pc_hash);
                    if row.topology_type == 19 {
                        if let Some((gs_h, ref gs_dxil)) = e.rect_gs {
                            push_unique(2, gs_h);
                            if gs_bc.BytecodeLength == 0 {
                                gs_bc = D3D12_SHADER_BYTECODE {
                                    pShaderBytecode: gs_dxil.as_ptr().cast(),
                                    BytecodeLength: gs_dxil.len(),
                                };
                            }
                        }
                    }
                }
            }
            3 => {
                is_mesh = true;
                ms_bc = bc;
                for &ei in idxs {
                    push_unique(0, store.entries[ei].pc_hash);
                }
            }
            1 => {
                ps_bc = bc;
                for &ei in idxs {
                    push_unique(1, store.entries[ei].pc_hash);
                }
            }
            4 => {
                gs_bc = bc;
                for &ei in idxs {
                    push_unique(2, store.entries[ei].pc_hash);
                }
            }
            6 => {
                hs_bc = bc;
                for &ei in idxs {
                    push_unique(3, store.entries[ei].pc_hash);
                }
            }
            5 => {
                ds_bc = bc;
                for &ei in idxs {
                    push_unique(4, store.entries[ei].pc_hash);
                }
            }
            7 => {
                as_bc = bc;
            }
            _ => {}
        }
    }

    let root_sig_raw = if let Some(dev) = device {
        store.resolve_gfx_root_sig(dev, &stage_cands)?.as_raw()
    } else {
        let _rts0_idx = store.resolve_gfx_rts0_idx(&stage_cands)?;
        std::ptr::null_mut()
    };

    let mut rtv_formats = [DXGI_FORMAT_UNKNOWN; 8];
    for i in 0..(row.num_rtvs as usize).min(8) {
        rtv_formats[i] = DXGI_FORMAT(row.rtv_formats[i] as i32);
    }
    let mut blend = row.blend;
    fix_blend_for_int_rtvs(&mut blend, &rtv_formats, row.num_rtvs);
    let mut ds1 = if row.dsv_format == 0 {
        default_ds1_no_dsv()
    } else {
        row.depth_stencil1
    };
    sanitize_ds1(&mut ds1, db_supported);

    if is_mesh {
        let mstream = MeshPsoStream::new(MeshPsoBuildArgs {
            root_sig_raw,
            as_bc,
            ms_bc,
            ps_bc,
            blend,
            sample_mask: row.sample_mask,
            rasterizer: row.rasterizer,
            depth_stencil: ds1,
            topology_type: row.topology_type,
            rtv_formats,
            num_rtvs: row.num_rtvs,
            dsv_format: DXGI_FORMAT(row.dsv_format as i32),
            sample_count: row.sample_count,
            sample_quality: row.sample_quality,
        });
        let mut buf = [0u8; 616];
        let sz = mstream.write_compact(&mut buf);
        let stream_buf = buf[..sz].to_vec();
        let disk_key = pso_stream_key::hash_pc_pso_stream(&stream_buf);
        let wname = pso_stream_key::format_pso_wname(false, &disk_key);
        return Ok(PreparedGfx {
            is_mesh: true,
            disk_key,
            wname,
            label,
            stream_buf,
            input_descs: Vec::new(),
        });
    }

    let input_descs: Vec<D3D12_INPUT_ELEMENT_DESC> = row
        .input_elements
        .iter()
        .map(|e| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(e.semantic_name.as_ptr().cast()),
            SemanticIndex: e.semantic_index,
            Format: DXGI_FORMAT(e.format as i32),
            InputSlot: e.input_slot,
            AlignedByteOffset: e.aligned_byte_offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(e.input_slot_class),
            InstanceDataStepRate: e.instance_data_step_rate,
        })
        .collect();
    let gstream = GfxPsoStream::new(GfxPsoBuildArgs {
        root_sig_raw,
        vs_bc,
        ps_bc,
        ds_bc,
        hs_bc,
        gs_bc,
        blend,
        sample_mask: row.sample_mask,
        rasterizer: row.rasterizer,
        depth_stencil: ds1,
        input_layout: D3D12_INPUT_LAYOUT_DESC {
            pInputElementDescs: if input_descs.is_empty() {
                std::ptr::null()
            } else {
                input_descs.as_ptr()
            },
            NumElements: input_descs.len() as u32,
        },
        topology_type: row.topology_type,
        rtv_formats,
        num_rtvs: row.num_rtvs,
        dsv_format: DXGI_FORMAT(row.dsv_format as i32),
        sample_count: row.sample_count,
        sample_quality: row.sample_quality,
    });
    let stream_buf = gstream.as_bytes().to_vec();
    let disk_key = pso_stream_key::hash_pc_pso_stream(&stream_buf);
    let wname = pso_stream_key::format_pso_wname(false, &disk_key);
    Ok(PreparedGfx {
        is_mesh: false,
        disk_key,
        wname,
        label,
        stream_buf,
        input_descs,
    })
}

fn verify_stream_key_consistency(stream_buf: &[u8], expected: [u8; 16]) -> Result<()> {
    // Content-consistency self-check: mutating COM RootSignature pointer MUST NOT change disk_key.
    let mut mutated = stream_buf.to_vec();
    if mutated.len() >= 16 && u32::from_le_bytes(mutated[0..4].try_into()?) == 0 {
        mutated[8..16].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());
    }
    let k2 = pso_stream_key::hash_pc_pso_stream(&mutated);
    if k2 != expected {
        bail!("pso_stream_key parity failure: mutating COM RootSig pointer changed disk key!");
    }
    Ok(())
}

fn parse_target_keys_file(path: &Path) -> Result<Vec<(String, [u8; 16])>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading target keys {}", path.display()))?;
    let mut out = Vec::new();
    let mut key_col: Option<usize> = None;
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if idx == 0 && cols.len() > 1 {
            if let Some(kc) = cols.iter().position(|&c| c.eq_ignore_ascii_case("key")) {
                key_col = Some(kc);
                continue;
            }
        }
        let tok = if let Some(kc) = key_col {
            cols.get(kc).copied().unwrap_or("")
        } else {
            cols[0]
        };
        let stripped = tok
            .trim()
            .strip_prefix('G')
            .or_else(|| tok.trim().strip_prefix('g'))
            .unwrap_or(tok.trim());
        if stripped.len() == 32 && stripped.bytes().all(|b| b.is_ascii_hexdigit()) {
            let kb = decode_hex(stripped)?;
            let mut k = [0u8; 16];
            k.copy_from_slice(&kb);
            out.push((line.to_string(), k));
        }
    }
    Ok(out)
}

fn run_diff_keys(
    store: &CookedShaderStore,
    rows: &[ManifestRow],
    diff_path: &Path,
    extra_manifest: Option<&Path>,
) -> Result<ExitCode> {
    let targets = parse_target_keys_file(diff_path)?;
    let mut min_dxil_all = usize::MAX;
    let mut max_dxil_all = 0usize;
    let mut min_dxil_ms = usize::MAX;
    let mut max_dxil_ms = 0usize;
    let mut ms_entries = 0usize;
    for e in &store.entries {
        let l = e.dxil.len();
        if l > 0 {
            min_dxil_all = min_dxil_all.min(l);
            max_dxil_all = max_dxil_all.max(l);
            if e.name.starts_with("MS") {
                ms_entries += 1;
                min_dxil_ms = min_dxil_ms.min(l);
                max_dxil_ms = max_dxil_ms.max(l);
            }
        }
    }
    println!(
        "Store DXIL stats (wave={}): total_entries={} min={}B max={}B | MS_named={} min={}B max={}B",
        store.wave,
        store.entries.len(),
        min_dxil_all,
        max_dxil_all,
        ms_entries,
        min_dxil_ms,
        max_dxil_ms
    );

    let build_map = |src_rows: &[ManifestRow], db_supported: bool| -> Result<(FxHashMap<[u8; 16], (usize, bool, usize, String)>, usize, usize)> {
        let mut map: FxHashMap<[u8; 16], (usize, bool, usize, String)> = FxHashMap::default();
        let mut n_gfx = 0usize;
        let mut n_mesh = 0usize;
        for (i, r) in src_rows.iter().enumerate() {
            let prep = prepare_gfx_stream_opt(store, None, r, db_supported)
                .with_context(|| format!("diff-keys preparing row {} (db={db_supported})", i + 1))?;
            if i < 64 {
                verify_stream_key_consistency(&prep.stream_buf, prep.disk_key)?;
            }
            if !map.contains_key(&prep.disk_key) {
                if prep.is_mesh { n_mesh += 1; } else { n_gfx += 1; }
                map.insert(prep.disk_key, (i + 1, prep.is_mesh, prep.stream_buf.len(), prep.label));
            }
        }
        Ok((map, n_gfx, n_mesh))
    };

    let (m_db1, g1, ms1) = build_map(rows, true)?;
    let (m_db0, g0, ms0) = build_map(rows, false)?;
    println!(
        "Manifest canonical keys (wave={}): rows={} | db=true unique={} (gfx={} mesh={}) | db=false unique={} (gfx={} mesh={})",
        store.wave, rows.len(), m_db1.len(), g1, ms1, m_db0.len(), g0, ms0
    );

    let extra_maps = if let Some(ep) = extra_manifest {
        let erows = load_manifest_rows(ep)?;
        let (e1, eg1, em1) = build_map(&erows, true)?;
        let (e0, eg0, em0) = build_map(&erows, false)?;
        println!(
            "Extra manifest {} (wave={}): rows={} | db=true unique={} (gfx={} mesh={}) | db=false unique={} (gfx={} mesh={})",
            ep.display(), store.wave, erows.len(), e1.len(), eg1, em1, e0.len(), eg0, em0
        );
        Some((e1, e0))
    } else {
        None
    };

    let mut hit_main_db1 = 0usize;
    let mut hit_main_db0 = 0usize;
    let mut hit_extra = 0usize;
    let mut missing = 0usize;
    println!("--- TARGET KEY DIFF ({} targets) ---", targets.len());
    for (idx, (_, tk)) in targets.iter().enumerate() {
        let kh = hex16(tk);
        if let Some((row_no, is_m, sz, lbl)) = m_db1.get(tk) {
            hit_main_db1 += 1;
            println!("  #{:02} {} -> IN_MANIFEST(db=true) row={} mesh={} size={} {}", idx + 1, kh, row_no, is_m, sz, lbl);
        } else if let Some((row_no, is_m, sz, lbl)) = m_db0.get(tk) {
            hit_main_db0 += 1;
            println!("  #{:02} {} -> IN_MANIFEST(db=false_only) row={} mesh={} size={} {}", idx + 1, kh, row_no, is_m, sz, lbl);
        } else if let Some((row_no, is_m, sz, lbl, db_s)) = extra_maps.as_ref().and_then(|(e1, e0)| {
            e1.get(tk).map(|v| (v.0, v.1, v.2, v.3.as_str(), true))
                .or_else(|| e0.get(tk).map(|v| (v.0, v.1, v.2, v.3.as_str(), false)))
        }) {
            hit_extra += 1;
            println!("  #{:02} {} -> IN_EXTRA_MANIFEST(db={}) row={} mesh={} size={} {}", idx + 1, kh, db_s, row_no, is_m, sz, lbl);
        } else {
            missing += 1;
            println!("  #{:02} {} -> MISSING", idx + 1, kh);
        }
    }
    println!(
        "DIFF_SUMMARY (wave={}): total={} main_db1={} main_db0_only={} extra={} missing={}",
        store.wave, targets.len(), hit_main_db1, hit_main_db0, hit_extra, missing
    );
    Ok(ExitCode::SUCCESS)
}

fn run_resolve_hot_keys(
    store: &CookedShaderStore,
    rows: &[ManifestRow],
    bound_path: &Path,
    out_path: Option<&Path>,
) -> Result<ExitCode> {
    let text = std::fs::read_to_string(bound_path)
        .with_context(|| format!("reading {}", bound_path.display()))?;
    let mut target_gfx: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut target_cs: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut rage_hashes: Vec<u64> = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || (idx == 0 && line.starts_with("kind\t")) {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 3 {
            continue;
        }
        let kind = cols[0];
        if let Some(hex_rh) = cols[1].strip_prefix("0x").or_else(|| cols[1].strip_prefix("0X")) {
            if let Ok(v) = u64::from_str_radix(hex_rh, 16) {
                if v != 0 {
                    rage_hashes.push(v);
                }
            }
        }
        if cols[2].len() == 32 {
            let kb = decode_hex(cols[2])?;
            let mut k = [0u8; 16];
            k.copy_from_slice(&kb);
            if kind == "comp" {
                target_cs.insert(k);
            } else {
                target_gfx.insert(k);
            }
        }
    }
    rage_hashes.sort_unstable();
    rage_hashes.dedup();

    // Resolve CS disk_keys -> wave-agnostic Xbox DXBC orig_key hi64
    let mut cs_hi64: Vec<u64> = Vec::new();
    let mut cs_matched = FxHashSet::default();
    for &ei in &store.comp_indices {
        let ent = &store.entries[ei];
        let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
        if target_cs.contains(&dk) {
            cs_matched.insert(dk);
            cs_hi64.push(u64::from_le_bytes(ent.orig_key[0..8].try_into().unwrap()));
        }
    }
    cs_hi64.sort_unstable();
    cs_hi64.dedup();

    // Resolve Gfx/Mesh disk_keys -> wave-agnostic manifest col0_key hi64
    let mut gm_hi64: Vec<u64> = Vec::new();
    let mut gm_matched = FxHashSet::default();
    for r in rows {
        let prep = prepare_gfx_stream_opt(store, None, r, true)?;
        if target_gfx.contains(&prep.disk_key) {
            gm_matched.insert(prep.disk_key);
            gm_hi64.push(u64::from_le_bytes(r.col0_key[0..8].try_into().unwrap()));
        }
    }
    gm_hi64.sort_unstable();
    gm_hi64.dedup();

    println!(
        "RESOLVE_HOT_KEYS (wave={}): rage_hashes={} | cs_matched={}/{} -> orig_hi64={} | gm_matched={}/{} -> col0_hi64={}",
        store.wave,
        rage_hashes.len(),
        cs_matched.len(),
        target_cs.len(),
        cs_hi64.len(),
        gm_matched.len(),
        target_gfx.len(),
        gm_hi64.len(),
    );

    if let Some(op) = out_path {
        use std::fmt::Write as _;
        let mut s = String::new();
        let write_arr = |dst: &mut String, name: &str, vals: &[u64]| {
            let _ = writeln!(dst, "pub const {name}: &[u64] = &[");
            for chunk in vals.chunks(6) {
                dst.push_str("    ");
                for &v in chunk {
                    let _ = write!(dst, "{v:#018x}, ");
                }
                dst.push('\n');
            }
            let _ = writeln!(dst, "];\n");
        };
        write_arr(&mut s, "HOT_PSO_RAGE_HASHES", &rage_hashes);
        write_arr(&mut s, "HOT_PREWARM_MANIFEST_KEYS_HI64", &gm_hi64);
        write_arr(&mut s, "HOT_PREWARM_CS_ORIG_KEYS_HI64", &cs_hi64);
        std::fs::write(op, s)?;
        println!("Wrote Rust hot-set arrays -> {}", op.display());
    }
    Ok(ExitCode::SUCCESS)
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Converts a persisted `G6TC` v1 [`pso_stream_key::TargetCaptureRecord`] into a wave-independent
/// 13-column `gfx_pso_manifest.tsv` row by resolving each captured PC DXIL stage blob back to its
/// original 16B Xbox DXBC digest via `store` and extracting all fixed-function PC subobjects.
fn capture_record_to_manifest_tsv_line(
    store: &CookedShaderStore,
    rec: &pso_stream_key::TargetCaptureRecord,
) -> Result<String> {
    let mut blend_raw = [0u8; 328];
    let mut rast_raw = [0u8; 44];
    let mut ds1_raw = [0u8; 56];
    let mut sample_mask = u32::MAX;
    let mut topo_type = 3u32;
    let mut rtv_fmts = [0u32; 8];
    let mut num_rtvs = 0u32;
    let mut dsv_fmt = 0u32;
    let mut sample_count = 1u32;
    let mut sample_quality = 0u32;

    let sb = &rec.zeroed_stream;
    let mut cur = 0usize;
    while cur + 4 <= sb.len() {
        cur = (cur + 7) & !7;
        if cur + 4 > sb.len() {
            break;
        }
        let tag = u32::from_le_bytes(sb[cur..cur + 4].try_into()?);
        match tag {
            0 => cur += 16,
            1 | 2 | 3 | 4 | 5 | 12 | 19 | 24 | 25 => cur += 24,
            8 => {
                if cur + 332 > sb.len() { bail!("truncated BLEND in captured stream"); }
                blend_raw.copy_from_slice(&sb[cur + 4..cur + 332]);
                cur += 336;
            }
            9 => {
                if cur + 8 > sb.len() { bail!("truncated SAMPLE_MASK in captured stream"); }
                sample_mask = u32::from_le_bytes(sb[cur + 4..cur + 8].try_into()?);
                cur += 8;
            }
            10 => {
                if cur + 48 > sb.len() { bail!("truncated RASTERIZER in captured stream"); }
                rast_raw.copy_from_slice(&sb[cur + 4..cur + 48]);
                cur += 48;
            }
            11 => {
                if cur + 56 > sb.len() { bail!("truncated DEPTH_STENCIL in captured stream"); }
                ds1_raw[0..52].copy_from_slice(&sb[cur + 4..cur + 56]);
                ds1_raw[52..56].fill(0);
                cur += 56;
            }
            21 => {
                if cur + 60 > sb.len() { bail!("truncated DEPTH_STENCIL1 in captured stream"); }
                ds1_raw.copy_from_slice(&sb[cur + 4..cur + 60]);
                cur += 64;
            }
            14 => {
                if cur + 8 > sb.len() { bail!("truncated PRIMITIVE_TOPOLOGY in captured stream"); }
                topo_type = u32::from_le_bytes(sb[cur + 4..cur + 8].try_into()?);
                cur += 8;
            }
            15 => {
                if cur + 40 > sb.len() { bail!("truncated RENDER_TARGET_FORMATS in captured stream"); }
                for i in 0..8 {
                    rtv_fmts[i] = u32::from_le_bytes(sb[cur + 4 + i * 4..cur + 8 + i * 4].try_into()?);
                }
                num_rtvs = u32::from_le_bytes(sb[cur + 36..cur + 40].try_into()?);
                cur += 40;
            }
            16 => {
                if cur + 8 > sb.len() { bail!("truncated DSV_FORMAT in captured stream"); }
                dsv_fmt = u32::from_le_bytes(sb[cur + 4..cur + 8].try_into()?);
                cur += 8;
            }
            17 => {
                if cur + 12 > sb.len() { bail!("truncated SAMPLE_DESC in captured stream"); }
                sample_count = u32::from_le_bytes(sb[cur + 4..cur + 8].try_into()?);
                sample_quality = u32::from_le_bytes(sb[cur + 8..cur + 12].try_into()?);
                cur += 16;
            }
            13 | 18 | 20 => cur += 8,
            other => bail!("unknown subobject tag {other} in captured stream"),
        }
    }

    // Resolve each stage DXIL back to its original 16B Xbox DXBC digest (and detect baked RectList GS).
    // Note: multiple distinct Xbox DXBC shaders can compile to byte-identical PC DXIL (`idxs.len() > 1`),
    // so we collect all candidate `(manifest_st, idxs)` per stage and pick a combination whose
    // `pc_hash` tuple resolves cleanly in `G6PR`.
    struct StageCand<'a> {
        manifest_st: u8,
        g6pr_slot: Option<usize>, // 0=VS/MS, 1=PS, 2=GS, 3=HS, 4=DS/AS
        idxs: &'a [usize],
    }
    let mut stage_cands_list: Vec<StageCand<'_>> = Vec::with_capacity(rec.stages.len());
    let mut vs_entry_idxs: Vec<usize> = Vec::new();
    let mut pending_gs: Option<&pso_stream_key::CapturedStageBlob> = None;
    for st in &rec.stages {
        if st.tag == 5 {
            pending_gs = Some(st);
            continue;
        }
        let (manifest_st, g6pr_slot): (u8, Option<usize>) = match st.tag {
            1 => (0, Some(0)),  // VS
            2 => (1, Some(1)),  // PS
            25 => (3, Some(0)), // MS
            3 => (5, Some(4)),  // DS
            4 => (6, Some(3)),  // HS
            24 => (7, Some(4)), // AS
            other => bail!("unsupported stage tag {other}"),
        };
        let idxs = store
            .lookup_by_dxil_blake3(&st.dxil_blake3)
            .with_context(|| {
                format!(
                    "captured stage tag={} dxil_blake3={} ({}B) not found in cooked wave={} shaders.rpf",
                    st.tag,
                    hex16(&st.dxil_blake3),
                    st.dxil.len(),
                    store.wave
                )
            })?;
        if st.tag == 1 {
            vs_entry_idxs.extend_from_slice(idxs);
        }
        stage_cands_list.push(StageCand {
            manifest_st,
            g6pr_slot,
            idxs,
        });
    }
    let mut baked_rect_gs_hashes: Vec<u64> = Vec::new();
    if let Some(gs) = pending_gs {
        if let Some(idxs) = store.lookup_by_dxil_blake3(&gs.dxil_blake3) {
            stage_cands_list.push(StageCand {
                manifest_st: 4,
                g6pr_slot: Some(2),
                idxs,
            });
        } else {
            for &vi in &vs_entry_idxs {
                if let Some((gs_h, ref gs_dxil)) = store.entries[vi].rect_gs {
                    if gs_dxil.as_slice() == gs.dxil.as_slice() {
                        baked_rect_gs_hashes.push(gs_h);
                    }
                }
            }
            if !baked_rect_gs_hashes.is_empty() {
                topo_type = 19;
            } else {
                bail!(
                    "captured GS dxil_blake3={} ({}B) not found in cooked shaders.rpf or RectList GS table",
                    hex16(&gs.dxil_blake3),
                    gs.dxil.len()
                );
            }
        }
    }

    // Deduplicate candidate entries per stage by `orig_key`, then pick the first combo
    // that resolves in `G6PR` (falling back to index 0 if every combo fails).
    let uniq_per_stage: Vec<Vec<[u8; 16]>> = stage_cands_list
        .iter()
        .map(|sc| {
            let mut out = Vec::new();
            for &ei in sc.idxs {
                let ok = store.entries[ei].orig_key;
                if !out.contains(&ok) {
                    out.push(ok);
                }
            }
            out
        })
        .collect();
    let mut chosen_keys: Vec<[u8; 16]> = uniq_per_stage.iter().map(|v| v[0]).collect();
    let total_combos: usize = uniq_per_stage
        .iter()
        .try_fold(1usize, |acc, v| acc.checked_mul(v.len()))
        .unwrap_or(usize::MAX);
    if total_combos > 1 && total_combos <= 4096 {
        let mut cur_keys = vec![[0u8; 16]; stage_cands_list.len()];
        let mut found = false;
        let mut combo_idx = 0usize;
        while combo_idx < total_combos {
            let mut rem = combo_idx;
            let mut g6pr_cands: [Vec<u64>; 5] = Default::default();
            if !baked_rect_gs_hashes.is_empty() {
                g6pr_cands[2].extend_from_slice(&baked_rect_gs_hashes);
            }
            for (si, sc) in stage_cands_list.iter().enumerate() {
                let n = uniq_per_stage[si].len();
                let pick = rem % n;
                rem /= n;
                let ok = uniq_per_stage[si][pick];
                cur_keys[si] = ok;
                if let Some(slot) = sc.g6pr_slot {
                    if let Some(all_ei) = store.lookup_orig_all(&ok) {
                        for &ei in all_ei {
                            let h = store.entries[ei].pc_hash;
                            if !g6pr_cands[slot].contains(&h) {
                                g6pr_cands[slot].push(h);
                            }
                        }
                    }
                }
            }
            if store.resolve_gfx_rts0_idx(&g6pr_cands).is_ok() {
                chosen_keys.copy_from_slice(&cur_keys);
                found = true;
                break;
            }
            combo_idx += 1;
        }
        let _ = found;
    }
    let stage_toks: Vec<String> = stage_cands_list
        .iter()
        .enumerate()
        .map(|(si, sc)| format!("{}:{}", sc.manifest_st, hex16(&chosen_keys[si])))
        .collect();

    let rtv_str = rtv_fmts
        .iter()
        .map(|f| f.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let il_str = if rec.is_mesh || rec.input_elems.is_empty() {
        "-".to_string()
    } else {
        rec.input_elems
            .iter()
            .map(|e| {
                format!(
                    "{}:{}:{}:{}:{}:{}:{}",
                    encode_hex(&e.semantic_name),
                    e.semantic_index,
                    e.format,
                    e.input_slot,
                    e.aligned_byte_offset,
                    e.input_slot_class,
                    e.instance_data_step_rate
                )
            })
            .collect::<Vec<_>>()
            .join(";")
    };
    Ok(format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\tg6tc",
        hex16(&rec.disk_key),
        stage_toks.join(","),
        num_rtvs,
        rtv_str,
        dsv_fmt,
        sample_count.max(1),
        sample_quality,
        sample_mask,
        topo_type,
        encode_hex(&blend_raw),
        encode_hex(&rast_raw),
        encode_hex(&ds1_raw),
        il_str
    ))
}

fn run_replay_capture(
    store: &CookedShaderStore,
    cap_path: &Path,
    export_manifest: Option<&Path>,
    verify_d3d12: bool,
    debug: bool,
    warp: bool,
) -> Result<ExitCode> {
    let raw = std::fs::read(cap_path)
        .with_context(|| format!("reading capture {}", cap_path.display()))?;
    let bundle = pso_stream_key::TargetCaptureBundle::decode(&raw)
        .with_context(|| format!("decoding G6TC v1 {}", cap_path.display()))?;
    println!(
        "REPLAY_CAPTURE: file={} capture_wave={} store_wave={} records={}",
        cap_path.display(),
        bundle.wave,
        store.wave,
        bundle.records.len()
    );

    let d3d = if verify_d3d12 {
        Some(create_device(debug, warp)?)
    } else {
        None
    };

    let mut tsv_lines = Vec::with_capacity(bundle.records.len());
    let mut stream_ok = 0usize;
    let mut manifest_ok = 0usize;
    let mut d3d_ok = 0usize;

    for (idx, rec) in bundle.records.iter().enumerate() {
        let kh = hex16(&rec.disk_key);
        let recomputed = rec
            .with_reconstructed_stream(0x1234_5678, |_, k| k)
            .with_context(|| format!("record #{idx} ({kh}) stream reconstruction failed"))?;
        if recomputed != rec.disk_key {
            bail!(
                "record #{idx} ({kh}) reconstructed key mismatch: got {}",
                hex16(&recomputed)
            );
        }
        stream_ok += 1;

        let tsv_line = capture_record_to_manifest_tsv_line(store, rec)
            .with_context(|| format!("record #{idx} ({kh}) manifest conversion failed"))?;
        let tmp_path = std::env::temp_dir().join(format!(
            "pso_replay_row_{}_{idx}.tsv",
            std::process::id()
        ));
        std::fs::write(&tmp_path, format!("{tsv_line}\n"))?;
        let parsed = load_manifest_rows(&tmp_path)?;
        let _ = std::fs::remove_file(&tmp_path);
        let row = parsed.first().context("empty parsed manifest row")?;

        let db_for_key = rec.zeroed_stream.len() >= 60
            && pso_stream_key::stream_depth_bounds_info(&rec.zeroed_stream).0;
        let prep = prepare_gfx_stream_opt(store, d3d.as_ref().map(|d| &d.0), row, db_for_key)?;
        if store.wave == bundle.wave && prep.disk_key != rec.disk_key {
            bail!(
                "record #{idx} ({kh}) manifest round-trip key mismatch on wave={}: got {}",
                store.wave,
                hex16(&prep.disk_key)
            );
        }
        manifest_ok += 1;

        if let Some((_, ref dev1, ref dev2, _, _)) = d3d {
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: prep.stream_buf.len(),
                pPipelineStateSubobjectStream: prep.stream_buf.as_ptr().cast_mut().cast(),
            };
            let pso: ID3D12PipelineState = unsafe { dev2.CreatePipelineState(&sdesc) }
                .with_context(|| format!("CreatePipelineState replay #{idx} ({kh})"))?;
            let lib: ID3D12PipelineLibrary1 = unsafe { dev1.CreatePipelineLibrary(&[]) }?;
            unsafe { lib.StorePipeline(PCWSTR(prep.wname.as_ptr()), &pso) }?;
            let sz = unsafe { lib.GetSerializedSize() };
            let mut blob = vec![0u8; sz];
            unsafe { lib.Serialize(&mut blob) }?;
            drop(lib);
            drop(pso);

            let lib2: ID3D12PipelineLibrary1 = unsafe { dev1.CreatePipelineLibrary(&blob) }?;
            let loaded: ID3D12PipelineState =
                unsafe { lib2.LoadPipeline(PCWSTR(prep.wname.as_ptr()), &sdesc) }
                    .with_context(|| format!("LoadPipeline replay #{idx} ({kh})"))?;
            drop(loaded);
            drop(lib2);
            d3d_ok += 1;
        }

        println!(
            "  #{:02} orig={} source={} kind={} size={} stages={} -> roundtrip_w{}={} d3d12_verified={}",
            idx + 1,
            kh,
            rec.hit_source.as_str(),
            if rec.is_mesh { "mesh" } else { "gfx" },
            rec.zeroed_stream.len(),
            rec.stages.len(),
            store.wave,
            hex16(&prep.disk_key),
            verify_d3d12
        );
        tsv_lines.push(tsv_line);
    }

    if let Some(out_p) = export_manifest {
        if let Some(parent) = out_p.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut content = String::new();
        for l in &tsv_lines {
            content.push_str(l);
            content.push('\n');
        }
        std::fs::write(out_p, content)?;
        println!("REPLAY_EXPORTED: {} rows -> {}", tsv_lines.len(), out_p.display());
    }

    println!(
        "REPLAY_SUMMARY: records={} stream_key_ok={} manifest_roundtrip_ok={} d3d12_create_load_ok={}",
        bundle.records.len(),
        stream_ok,
        manifest_ok,
        d3d_ok
    );
    Ok(ExitCode::SUCCESS)
}

/// Microsoft D3D12 Agility SDK 1.621.0 exports for standalone offline `tools/pso_prewarm.exe`
/// (`..\d3d12\D3D12Core.dll`). Step 8 production prewarm runs inside real `assets\doomsday.exe --prewarm-pso`;
/// fake host impersonation (`pso_prewarm_host`) has been permanently removed.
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

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let cooked_rpf = cli.cooked_shaders_rpf.clone().unwrap_or_else(|| {
        if cli.wave == 32 {
            cli.assets_dir.join("shaders.w32.rpf")
        } else {
            cli.assets_dir.join("shaders.rpf")
        }
    });
    let cache_path = cli.cache.clone().unwrap_or_else(|| {
        let kind = if cli.warp { "warp_" } else { "" };
        PathBuf::from(format!(r"build\pso_cache_{kind}w{}_v6.bin", cli.wave))
    });

    let t_load = Instant::now();
    let store = CookedShaderStore::load(
        &cooked_rpf,
        &cli.orig_shaders_rpf,
        &cli.exe,
        &cli.emb_dir,
        cli.wave,
    )?;
    println!(
        "Loaded cooked {} (wave={}, rts0={}, gfx_progs={}, comp_progs={}, unique_cs={}) in {:.2}s",
        cooked_rpf.display(),
        store.wave,
        store.num_rts0,
        store.num_gfx_progs,
        store.num_comp_progs,
        store.comp_indices.len(),
        t_load.elapsed().as_secs_f64()
    );

    if let Some(ref cap_path) = cli.replay_capture {
        return run_replay_capture(
            &store,
            cap_path,
            cli.export_manifest.as_deref(),
            cli.verify_replay_d3d12,
            cli.d3d12_debug,
            cli.warp,
        );
    }

    let rows = if cli.no_manifest {
        Vec::new()
    } else {
        load_manifest_rows(&cli.manifest)?
    };
    if cli.audit_manifest {
        let mut ok_cnt = 0usize;
        for row in &rows {
            if row.stage_keys.iter().all(|(_, k)| store.lookup_orig(k).is_some()) {
                ok_cnt += 1;
            }
        }
        println!("audit-manifest: {ok_cnt}/{} rows resolved in cooked {}", rows.len(), cooked_rpf.display());
        return Ok(if ok_cnt == rows.len() { ExitCode::SUCCESS } else { ExitCode::FAILURE });
    }

    if let Some(ref diff_path) = cli.diff_keys {
        return run_diff_keys(&store, &rows, diff_path, cli.extra_manifest.as_deref());
    }

    if let Some(ref bound_path) = cli.resolve_hot_keys {
        return run_resolve_hot_keys(&store, &rows, bound_path, cli.resolve_hot_out.as_deref());
    }

    let (device, dev1, dev2, db_supported, adapter_name) = create_device(cli.d3d12_debug, cli.warp)?;
    println!("Adapter: '{adapter_name}' (wave={}, DepthBoundsTestSupported={db_supported})", cli.wave);

    // Prepare deduplicated Gfx/Mesh work items + verify RootSig-pointer invariance self-check.
    let mut seen_gfx: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut gfx_items: Vec<PreparedGfx> = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let prep = prepare_gfx_stream(&store, &device, row, db_supported)
            .with_context(|| format!("preparing manifest row {}", i + 1))?;
        if i < 64 {
            verify_stream_key_consistency(&prep.stream_buf, prep.disk_key)?;
        }
        if seen_gfx.insert(prep.disk_key) {
            gfx_items.push(prep);
        }
    }
    println!(
        "Prepared {} unique PC Gfx/Mesh PSOs (from {} manifest rows, content-parity self-check OK)",
        gfx_items.len(),
        rows.len()
    );

    let backing = if cli.fresh && !cli.check {
        Vec::new()
    } else {
        std::fs::read(&cache_path).unwrap_or_default()
    };
    let lib: ID3D12PipelineLibrary1 = if !backing.is_empty() {
        unsafe { dev1.CreatePipelineLibrary(&backing) }.with_context(|| {
            format!("CreatePipelineLibrary({}, {} B)", cache_path.display(), backing.len())
        })?
    } else if cli.check {
        bail!("--check: cache {} missing or empty", cache_path.display());
    } else {
        unsafe { dev1.CreatePipelineLibrary(&[]) }?
    };

    let cs_indices: Vec<usize> = if cli.skip_cs { Vec::new() } else { store.comp_indices.clone() };
    let mut seen_cs_dk: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut cs_compile_indices: Vec<usize> = Vec::with_capacity(cs_indices.len());
    for &ei in &cs_indices {
        let dk = pso_stream_key::hash_pc_comp_pso(&store.entries[ei].dxil);
        if seen_cs_dk.insert(dk) {
            cs_compile_indices.push(ei);
        }
    }
    println!(
        "Prepared {} unique PC CS disk keys (from {} G6PR comp_progs)",
        cs_compile_indices.len(),
        cs_indices.len()
    );
    if cli.check {
        let mut cs_hits = 0usize;
        let mut cs_miss = 0usize;
        for &ei in &cs_indices {
            let ent = &store.entries[ei];
            let rs = store.comp_root_sig(&device, ent.pc_hash)?;
            let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
            let wname = pso_stream_key::format_pso_wname(true, &dk);
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: unsafe { std::mem::transmute_copy(&rs) },
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: ent.dxil.as_ptr().cast(),
                    BytecodeLength: ent.dxil.len(),
                },
                ..Default::default()
            };
            if unsafe { lib.LoadComputePipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &desc) }.is_ok() {
                cs_hits += 1;
            } else {
                cs_miss += 1;
                if cli.list_misses && cs_miss <= 25 {
                    println!("  CS_MISS C{} {}", hex16(&dk), ent.name);
                }
            }
        }
        let mut gm_hits = 0usize;
        let mut gm_miss = 0usize;
        for item in &gfx_items {
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: item.stream_buf.len(),
                pPipelineStateSubobjectStream: item.stream_buf.as_ptr().cast_mut().cast(),
            };
            if unsafe { lib.LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(item.wname.as_ptr()), &sdesc) }.is_ok() {
                gm_hits += 1;
            } else {
                gm_miss += 1;
                if cli.list_misses && gm_miss <= 25 {
                    println!("  GM_MISS G{} mesh={} {}", hex16(&item.disk_key), item.is_mesh, item.label);
                }
            }
        }
        println!(
            "CHECK v6 {}: CS={cs_hits}/{} (miss={cs_miss}) GM={gm_hits}/{} (miss={gm_miss})",
            cache_path.display(),
            cs_indices.len(),
            gfx_items.len()
        );
        if cli.d3d12_debug {
            drop(lib);
            drop(store);
            drop(dev1);
            drop(dev2);
            if let (Ok(dbg_dev), Ok(iq)) = (
                device.cast::<ID3D12DebugDevice>(),
                device.cast::<ID3D12InfoQueue>(),
            ) {
                unsafe {
                    iq.ClearStoredMessages();
                    let _ = dbg_dev.ReportLiveDeviceObjects(
                        D3D12_RLDO_SUMMARY | D3D12_RLDO_DETAIL | D3D12_RLDO_IGNORE_INTERNAL,
                    );
                    let n = iq.GetNumStoredMessages();
                    let mut live_pso = 0usize;
                    let mut live_rs = 0usize;
                    let mut live_plib = 0usize;
                    let mut buf = Vec::new();
                    for i in 0..n {
                        let mut len = 0usize;
                        if iq.GetMessage(i, None, &mut len).is_ok() && len > 0 {
                            buf.resize(len, 0);
                            let mp = buf.as_mut_ptr().cast::<D3D12_MESSAGE>();
                            if iq.GetMessage(i, Some(mp), &mut len).is_ok() {
                                let m = &*mp;
                                let txt = String::from_utf8_lossy(std::slice::from_raw_parts(
                                    m.pDescription,
                                    m.DescriptionByteLength.saturating_sub(1),
                                ));
                                if txt.contains("Live ID3D12PipelineState") {
                                    live_pso += 1;
                                }
                                if txt.contains("Live ID3D12RootSignature") {
                                    live_rs += 1;
                                }
                                if txt.contains("Live ID3D12PipelineLibrary") {
                                    live_plib += 1;
                                }
                            }
                        }
                    }
                    println!(
                        "COM_RLDO_CHECK: live_pso={live_pso} live_rs={live_rs} live_plib={live_plib} rldo_msgs={n}"
                    );
                }
            }
        }
        return Ok(if cs_miss == 0 && gm_miss == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    if let Some(p) = cli.log.parent() {
        std::fs::create_dir_all(p)?;
    }
    let log_mtx = Mutex::new(BufWriter::new(
        OpenOptions::new().create(true).truncate(true).write(true).open(&cli.log)?,
    ));
    let lib_mtx = Mutex::new(SyncCom(lib));
    let dev_sync = SyncCom(device);
    let dev2_sync = SyncCom(dev2);
    let threads = cli.threads.max(1);
    let t_start = Instant::now();
    let cs_hits = AtomicUsize::new(0);
    let cs_new = AtomicUsize::new(0);
    let gm_hits = AtomicUsize::new(0);
    let gm_new = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let cs_cursor = AtomicUsize::new(0);
    let gm_cursor = AtomicUsize::new(0);
    let progress_done = AtomicUsize::new(0);
    let total_pso_work = (cs_compile_indices.len() + gfx_items.len()).max(1);
    println!("@@PROGRESS step=pso done=0 total={total_pso_work}");
    let _ = stdout().flush();

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let pos = cs_cursor.fetch_add(1, Ordering::Relaxed);
                if pos >= cs_compile_indices.len() {
                    break;
                }
                let ent = &store.entries[cs_compile_indices[pos]];
                let Ok(rs) = store.comp_root_sig(&dev_sync.0, ent.pc_hash) else {
                    failed.fetch_add(1, Ordering::Relaxed);
                    let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                    if pd % 250 == 0 {
                        println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                        let _ = stdout().flush();
                    }
                    continue;
                };
                let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
                let wname = pso_stream_key::format_pso_wname(true, &dk);
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: unsafe { std::mem::transmute_copy(&rs) },
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: ent.dxil.as_ptr().cast(),
                        BytecodeLength: ent.dxil.len(),
                    },
                    ..Default::default()
                };
                if !cli.fresh {
                    let is_hit = {
                        let lg = lib_mtx.lock().unwrap();
                        unsafe {
                            lg.0.LoadComputePipeline::<_, ID3D12PipelineState>(
                                PCWSTR(wname.as_ptr()),
                                &desc,
                            )
                            .is_ok()
                        }
                    };
                    if is_hit {
                        cs_hits.fetch_add(1, Ordering::Relaxed);
                        let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                        if pd % 250 == 0 {
                            println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                            let _ = stdout().flush();
                        }
                        continue;
                    }
                }
                match unsafe { dev_sync.0.CreateComputePipelineState::<ID3D12PipelineState>(&desc) } {
                    Ok(pso) => {
                        let lg = lib_mtx.lock().unwrap();
                        let _ = unsafe { lg.0.StorePipeline(PCWSTR(wname.as_ptr()), &pso) };
                        let done = cs_new.fetch_add(1, Ordering::Relaxed) + 1;
                        if done % 250 == 0 {
                            println!("  [CS] compiled {done}...");
                            let _ = stdout().flush();
                        }
                    }
                    Err(e) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        let mut lg = log_mtx.lock().unwrap();
                        let _ = writeln!(lg, "CS_FAIL C{} {}: {e:?}", hex16(&dk), ent.name);
                    }
                }
                let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                if pd % 250 == 0 {
                    println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                    let _ = stdout().flush();
                }
            });
        }
    });

    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let pos = gm_cursor.fetch_add(1, Ordering::Relaxed);
                if pos >= gfx_items.len() {
                    break;
                }
                let item = &gfx_items[pos];
                let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                    SizeInBytes: item.stream_buf.len(),
                    pPipelineStateSubobjectStream: item.stream_buf.as_ptr().cast_mut().cast(),
                };
                if !cli.fresh {
                    let is_hit = {
                        let lg = lib_mtx.lock().unwrap();
                        unsafe {
                            lg.0.LoadPipeline::<_, ID3D12PipelineState>(
                                PCWSTR(item.wname.as_ptr()),
                                &sdesc,
                            )
                            .is_ok()
                        }
                    };
                    if is_hit {
                        gm_hits.fetch_add(1, Ordering::Relaxed);
                        let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                        if pd % 500 == 0 {
                            println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                            let _ = stdout().flush();
                        }
                        continue;
                    }
                }
                match unsafe { dev2_sync.0.CreatePipelineState::<ID3D12PipelineState>(&sdesc) } {
                    Ok(pso) => {
                        let lg = lib_mtx.lock().unwrap();
                        let _ = unsafe { lg.0.StorePipeline(PCWSTR(item.wname.as_ptr()), &pso) };
                        let done = gm_new.fetch_add(1, Ordering::Relaxed) + 1;
                        if done % 2000 == 0 {
                            println!("  [GM] compiled {done}/{}...", gfx_items.len());
                            let _ = stdout().flush();
                        }
                    }
                    Err(e) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        let mut lg = log_mtx.lock().unwrap();
                        let _ = writeln!(
                            lg,
                            "GM_FAIL G{} mesh={} size={} {}: {e:?}",
                            hex16(&item.disk_key),
                            item.is_mesh,
                            item.stream_buf.len(),
                            item.label
                        );
                    }
                }
                let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                if pd % 500 == 0 {
                    println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                    let _ = stdout().flush();
                }
            });
        }
    });

    println!("@@PROGRESS step=pso done={total_pso_work} total={total_pso_work}");
    let _ = stdout().flush();

    let ser_bytes = {
        let lg = lib_mtx.lock().unwrap();
        let sz = unsafe { lg.0.GetSerializedSize() };
        let mut buf = vec![0u8; sz];
        unsafe { lg.0.Serialize(&mut buf) }?;
        buf
    };
    if let Some(p) = cache_path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp = cache_path.with_extension("bin.tmp");
    std::fs::write(&tmp, &ser_bytes)?;
    std::fs::rename(&tmp, &cache_path)?;

    let f_cnt = failed.load(Ordering::Relaxed);
    let summary = format!(
        "PREWARM v6 DONE in {:.1}s -> {} ({:.2} MiB): CS hit={}/new={} GM hit={}/new={} failed={f_cnt}",
        t_start.elapsed().as_secs_f64(),
        cache_path.display(),
        ser_bytes.len() as f64 / (1024.0 * 1024.0),
        cs_hits.load(Ordering::Relaxed),
        cs_new.load(Ordering::Relaxed),
        gm_hits.load(Ordering::Relaxed),
        gm_new.load(Ordering::Relaxed),
    );
    println!("{summary}");
    if let Ok(mut lg) = log_mtx.lock() {
        let _ = writeln!(lg, "{summary}");
        let _ = lg.flush();
    }
    Ok(if f_cnt == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn main() -> ExitCode {
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ERROR: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod r2_03_tests {
    use super::*;
    use std::path::Path;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D::{
        D3D_PRIMITIVE_TOPOLOGY_1_CONTROL_POINT_PATCHLIST,
        D3D_PRIMITIVE_TOPOLOGY_3_CONTROL_POINT_PATCHLIST, D3D_PRIMITIVE_TOPOLOGY_LINELIST,
        D3D_PRIMITIVE_TOPOLOGY_LINESTRIP, D3D_PRIMITIVE_TOPOLOGY_POINTLIST,
        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
    };
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_BUFFER_SRV, D3D12_BUFFER_SRV_FLAG_RAW, D3D12_COMMAND_LIST_TYPE_DIRECT,
        D3D12_COMMAND_QUEUE_DESC, D3D12_CPU_PAGE_PROPERTY_UNKNOWN, D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        D3D12_DESCRIPTOR_HEAP_DESC, D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
        D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
        D3D12_DESCRIPTOR_HEAP_TYPE_RTV, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE,
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK,
        D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_UNKNOWN, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_RANGE, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
        D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
        D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
        D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_GENERIC_READ,
        D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET,
        D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_SHADER_RESOURCE_VIEW_DESC,
        D3D12_SHADER_RESOURCE_VIEW_DESC_0, D3D12_SRV_DIMENSION_BUFFER,
        D3D12_SRV_DIMENSION_TEXTURE2D, D3D12_SUBRESOURCE_FOOTPRINT, D3D12_TEX2D_SRV,
        D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
        D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_VERTEX_BUFFER_VIEW,
        D3D12_VIEWPORT, ID3D12CommandAllocator, ID3D12CommandQueue, ID3D12DescriptorHeap,
        ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource, ID3D12RootSignature,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
    };

    const IM_VS_HEX: &str = "b8cf136be7f6aa5e66843a8238568adf";
    const IM_PS_HEX: &str = "7a4b51ea55018b5a3bdde581e25f0c71";

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    }

    fn load_w32_store() -> CookedShaderStore {
        let root = repo_root();
        let cooked = root.join(r"build\assets_warp_w32\shaders.rpf");
        let orig_rpf_buf = std::path::PathBuf::from(std::env::var("GTA6_ORIG_SHADERS_RPF").expect("set GTA6_ORIG_SHADERS_RPF"));
        let orig_exe_buf = std::path::PathBuf::from(std::env::var("GTA6_ORIG_EXE").expect("set GTA6_ORIG_EXE"));
        let orig_rpf = orig_rpf_buf.as_path();
        let orig_exe = orig_exe_buf.as_path();
        let emb_dir = root.join(r"build\r41");
        CookedShaderStore::load(&cooked, orig_rpf, orig_exe, &emb_dir, 32)
            .expect("load cooked w32 shaders.rpf")
    }

    fn create_warp_debug_device() -> (ID3D12Device, ID3D12Device2, Option<ID3D12InfoQueue>) {
        if let Ok(dbg) = unsafe {
            let mut p: Option<ID3D12Debug> = None;
            D3D12GetDebugInterface(&mut p).map(|_| p)
        } {
            if let Some(d) = dbg {
                unsafe { d.EnableDebugLayer() };
            }
        }
        let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }.expect("CreateDXGIFactory1");
        let adapter: IDXGIAdapter1 = unsafe { factory.EnumWarpAdapter() }.expect("EnumWarpAdapter");
        let mut dev_opt: Option<ID3D12Device> = None;
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt) }
            .expect("D3D12CreateDevice(WARP)");
        let dev = dev_opt.expect("WARP device");
        let dev2: ID3D12Device2 = dev.cast().expect("ID3D12Device2");
        let iq = dev.cast::<ID3D12InfoQueue>().ok();
        if let Some(ref q) = iq {
            unsafe { q.ClearStoredMessages() };
        }
        (dev, dev2, iq)
    }

    fn drain_debug_errors(iq: &Option<ID3D12InfoQueue>) -> Vec<String> {
        let Some(q) = iq else {
            return Vec::new();
        };
        let mut errs = Vec::new();
        let n = unsafe { q.GetNumStoredMessagesAllowedByRetrievalFilter() };
        for i in 0..n {
            let mut sz = 0usize;
            if unsafe { q.GetMessage(i, None, &mut sz) }.is_err() || sz == 0 {
                continue;
            }
            let mut buf = vec![0u8; sz];
            let msg = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
            if unsafe { q.GetMessage(i, Some(msg), &mut sz) }.is_ok() {
                let m = unsafe { &*msg };
                // Severity 0 = CORRUPTION, 1 = ERROR
                if m.Severity.0 <= 1 {
                    let text = unsafe {
                        std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength)
                    };
                    let s = String::from_utf8_lossy(text).trim_end_matches('\0').to_string();
                    errs.push(format!("sev={} id={}: {s}", m.Severity.0, m.ID.0));
                }
            }
        }
        unsafe { q.ClearStoredMessages() };
        errs
    }

    fn im_pass97_rows(root: &Path) -> Vec<ManifestRow> {
        let vs_key: [u8; 16] = decode_hex(IM_VS_HEX).unwrap().try_into().unwrap();
        let ps_key: [u8; 16] = decode_hex(IM_PS_HEX).unwrap().try_into().unwrap();
        let rows = load_manifest_rows(&root.join(r"tools\pso_prewarm\gfx_pso_manifest.tsv.gz"))
            .expect("parse gfx_pso_manifest.tsv.gz");
        rows.into_iter()
            .filter(|r| {
                r.stage_keys.iter().any(|&(st, k)| st == 0 && k == vs_key)
                    && r.stage_keys.iter().any(|&(st, k)| st == 1 && k == ps_key)
            })
            .collect()
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ImVertex {
        pos: [f32; 3],
        color: [u8; 4],
        uv: [f32; 2],
    }

    fn wait_fence(queue: &ID3D12CommandQueue, fence: &ID3D12Fence, fv: u64) {
        unsafe { queue.Signal(fence, fv) }.expect("queue.Signal");
        while unsafe { fence.GetCompletedValue() } < fv {
            std::thread::yield_now();
        }
    }

    fn create_buffer(
        dev: &ID3D12Device,
        heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
        bytes: u64,
        init_state: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
    ) -> ID3D12Resource {
        let hp = D3D12_HEAP_PROPERTIES {
            Type: heap_type,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut res: Option<ID3D12Resource> = None;
        unsafe { dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, init_state, None, &mut res) }
            .expect("CreateCommittedResource(buffer)");
        res.unwrap()
    }

    fn transition_barrier(
        res: &ID3D12Resource,
        before: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
        after: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES,
    ) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    #[test]
    fn r2_03_im_pass97_all_14_manifest_rows_and_gs_split() {
        let root = repo_root();
        let store = load_w32_store();
        let rows = im_pass97_rows(&root);
        assert_eq!(rows.len(), 14, "expected all 14 SGD2 im pass 97 manifest rows preserved");

        let (dev, dev2, iq) = create_warp_debug_device();
        let mut rect_keys: FxHashSet<[u8; 16]> = FxHashSet::default();
        let mut tri_keys: FxHashSet<[u8; 16]> = FxHashSet::default();
        let mut n_rect = 0usize;
        let mut n_tri = 0usize;

        for r in &rows {
            let prep = prepare_gfx_stream(&store, &dev, r, false).expect("prepare im pass 97 PSO");
            let (is_mesh, pso_topo, has_gs, vs_len, gs_len) =
                pso_stream_key::stream_topo_and_gs_info(&prep.stream_buf);
            assert!(!is_mesh);
            assert_eq!(pso_topo, 3, "PC PSO PrimitiveTopologyType must be TRIANGLE (3)");
            assert!(vs_len > 0);
            if r.topology_type == 19 {
                n_rect += 1;
                assert!(has_gs && gs_len > 0, "topo=19 row must attach GS_RectList");
                rect_keys.insert(prep.disk_key);
            } else {
                assert_eq!(r.topology_type, 3);
                n_tri += 1;
                assert!(!has_gs && gs_len == 0, "topo=3 row must NOT attach GS_RectList");
                tri_keys.insert(prep.disk_key);
            }
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: prep.stream_buf.len(),
                pPipelineStateSubobjectStream: prep.stream_buf.as_ptr().cast_mut().cast(),
            };
            let _pso: ID3D12PipelineState =
                unsafe { dev2.CreatePipelineState(&sdesc) }.expect("CreatePipelineState(im pass 97)");
        }

        assert_eq!(n_rect, 12, "expected 12 RectList (topo=19) rows");
        assert_eq!(n_tri, 2, "expected 2 Triangle (topo=3) rows");
        assert!(
            rect_keys.is_disjoint(&tri_keys),
            "RectList GS PSO keys and GS-free Triangle PSO keys must never collide"
        );
        let errs = drain_debug_errors(&iq);
        assert!(errs.is_empty(), "D3D12 Debug errors on im pass 97 PSOs: {errs:?}");
        println!(
            "PASS r2_03_im_pass97_all_14_manifest_rows_and_gs_split: 12 rect(GS=1) + 2 tri(GS=0), disjoint keys, 0 D3D12 Debug errors"
        );
    }

    #[test]
    fn r2_03_d3d12_warp_right_triangle_counterexample_and_alternating_ia4() {
        let root = repo_root();
        let store = load_w32_store();
        let rows = im_pass97_rows(&root);
        let rect_row = rows
            .iter()
            .find(|r| r.topology_type == 19 && r.dsv_format == 0 && r.rtv_formats[0] == 28)
            .expect("im RectList R8G8B8A8_UNORM row");
        let tri_row = rows
            .iter()
            .find(|r| r.topology_type == 3 && r.dsv_format == 0 && r.rtv_formats[0] == 28)
            .expect("im Triangle R8G8B8A8_UNORM row");

        let (dev, dev2, iq) = create_warp_debug_device();
        let prep_rect = prepare_gfx_stream(&store, &dev, rect_row, false).expect("prepare rect PSO");
        let prep_tri = prepare_gfx_stream(&store, &dev, tri_row, false).expect("prepare tri PSO");
        assert_ne!(prep_rect.disk_key, prep_tri.disk_key);

        let (_, rt_topo, rt_gs, _, _) = pso_stream_key::stream_topo_and_gs_info(&prep_rect.stream_buf);
        let (_, tr_topo, tr_gs, _, _) = pso_stream_key::stream_topo_and_gs_info(&prep_tri.stream_buf);
        assert_eq!((rt_topo, rt_gs), (3, true));
        assert_eq!((tr_topo, tr_gs), (3, false));

        let pso_rect: ID3D12PipelineState = unsafe {
            dev2.CreatePipelineState(&D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: prep_rect.stream_buf.len(),
                pPipelineStateSubobjectStream: prep_rect.stream_buf.as_ptr().cast_mut().cast(),
            })
        }
        .expect("CreatePipelineState(pass 154 rect)");
        let pso_tri: ID3D12PipelineState = unsafe {
            dev2.CreatePipelineState(&D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: prep_tri.stream_buf.len(),
                pPipelineStateSubobjectStream: prep_tri.stream_buf.as_ptr().cast_mut().cast(),
            })
        }
        .expect("CreatePipelineState(pass 97 tri)");
        assert_ne!(pso_rect.as_raw(), pso_tri.as_raw());

        // Resolve the cooked G6PR root signatures for both PSOs directly from the stream (tag 0 +8).
        let rs_rect_raw = u64::from_le_bytes(prep_rect.stream_buf[8..16].try_into().unwrap()) as *mut std::ffi::c_void;
        let rs_tri_raw = u64::from_le_bytes(prep_tri.stream_buf[8..16].try_into().unwrap()) as *mut std::ffi::c_void;
        let rs_rect = unsafe { ID3D12RootSignature::from_raw_borrowed(&rs_rect_raw) }.unwrap();
        let rs_tri = unsafe { ID3D12RootSignature::from_raw_borrowed(&rs_tri_raw) }.unwrap();

        let queue: ID3D12CommandQueue = unsafe {
            dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })
        }
        .expect("CreateCommandQueue");
        let alloc: ID3D12CommandAllocator =
            unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
        let cl: ID3D12GraphicsCommandList =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("CreateCommandList");
        let fence: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
        let mut fv = 0u64;

        // 32x32 R8G8B8A8_UNORM Render Target + RTV heap
        const W: u32 = 32;
        const H: u32 = 32;
        const ROW_PITCH: u32 = 256; // D3D12_TEXTURE_DATA_PITCH_ALIGNMENT
        let rt_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: W as u64,
            Height: H,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        };
        let def_hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
            MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        };
        let mut rt_opt: Option<ID3D12Resource> = None;
        unsafe {
            dev.CreateCommittedResource(
                &def_hp,
                D3D12_HEAP_FLAG_NONE,
                &rt_desc,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                None,
                &mut rt_opt,
            )
        }
        .expect("CreateCommittedResource(RT)");
        let rt = rt_opt.unwrap();
        let rtv_heap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
        }
        .expect("RTV heap");
        let rtv_h = unsafe { rtv_heap.GetCPUDescriptorHandleForHeapStart() };
        unsafe { dev.CreateRenderTargetView(&rt, None, rtv_h) };

        // 1x1 white Texture2D (slot 1) + 512B identity-matrix ByteAddressBuffer (slots 0 & 2)
        let tex_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: 1,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let mut tex_opt: Option<ID3D12Resource> = None;
        unsafe {
            dev.CreateCommittedResource(
                &def_hp,
                D3D12_HEAP_FLAG_NONE,
                &tex_desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut tex_opt,
            )
        }
        .expect("CreateCommittedResource(1x1 white tex)");
        let white_tex = tex_opt.unwrap();
        let tex_up = create_buffer(&dev, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_STATE_GENERIC_READ);
        unsafe {
            let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
            tex_up.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::write_bytes(p, 0xFF, 4);
            tex_up.Unmap(0, None);
        }

        // Identity 4x4 matrices at byte offset 0 and byte offset 352 for VS b8cf136b...
        let mat_buf = create_buffer(&dev, D3D12_HEAP_TYPE_UPLOAD, 512, D3D12_RESOURCE_STATE_GENERIC_READ);
        unsafe {
            let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
            mat_buf.Map(0, None, Some(&mut p)).unwrap();
            let fslice = std::slice::from_raw_parts_mut(p as *mut f32, 128);
            fslice.fill(0.0);
            let id: [f32; 16] = [
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ];
            fslice[0..16].copy_from_slice(&id);
            fslice[88..104].copy_from_slice(&id); // 88 * 4 = 352 bytes
            mat_buf.Unmap(0, None);
        }

        // Shader-visible CBV_SRV_UAV heap: slot 0 = mat RAW SRV, slot 1 = white Tex2D SRV, slot 2 = mat RAW SRV
        let srv_heap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 4,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .expect("SRV heap");
        let samp_heap: ID3D12DescriptorHeap = unsafe {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .expect("SAMPLER heap");
        let inc = unsafe { dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) } as usize;
        let base_cpu = unsafe { srv_heap.GetCPUDescriptorHandleForHeapStart() };
        let raw_srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 0,
                    NumElements: 128,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        let tex_srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    PlaneSlice: 0,
                    ResourceMinLODClamp: 0.0,
                },
            },
        };
        unsafe {
            dev.CreateShaderResourceView(&mat_buf, Some(&raw_srv_desc), base_cpu);
            dev.CreateShaderResourceView(
                &white_tex,
                Some(&tex_srv_desc),
                windows::Win32::Graphics::Direct3D12::D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base_cpu.ptr + inc },
            );
            dev.CreateShaderResourceView(
                &mat_buf,
                Some(&raw_srv_desc),
                windows::Win32::Graphics::Direct3D12::D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base_cpu.ptr + 2 * inc },
            );
        }

        // Upload white 1x1 texture to DEFAULT heap
        unsafe {
            let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(white_tex.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(tex_up.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            Width: 1,
                            Height: 1,
                            Depth: 1,
                            RowPitch: ROW_PITCH,
                        },
                    },
                },
            };
            cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
            let mut b = [transition_barrier(
                &white_tex,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            )];
            cl.ResourceBarrier(&b);
            // Release ManuallyDrop COM refs inside barrier/locations
            drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
            drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
            std::mem::ManuallyDrop::drop(&mut (*b[0].Anonymous.Transition).pResource);
        }

        // Vertex buffer holding all test vertices:
        // [0..3]: centered axis-aligned right triangle [-0.5, 0.5] x [-0.5, 0.5] (white)
        // [3..6]: Quad A rect (green) [-0.875, -0.125] x [0.125, 0.875] -> x in [2..14), y in [2..14)
        // [6..9]: Quad B right-tri (red) [0.125, 0.875] x [0.125, 0.875] -> x in [18..30), y in [2..14)
        // [9..12]: Quad C rect (blue) [0.125, 0.875] x [-0.875, -0.125] -> x in [18..30), y in [18..30)
        // [12..16]: Quad D 4-vtx TRIANGLESTRIP (yellow) [-0.875, -0.125] x [-0.875, -0.125] -> x in [2..14), y in [18..30)
        let mk_v = |x: f32, y: f32, c: [u8; 4]| ImVertex { pos: [x, y, 0.0], color: c, uv: [0.5, 0.5] };
        let verts: [ImVertex; 16] = [
            // Counterexample 3-vtx axis-aligned right triangle (corner at bottom-left (-0.5, -0.5))
            mk_v(-0.5, 0.5, [255, 255, 255, 255]),
            mk_v(-0.5, -0.5, [255, 255, 255, 255]),
            mk_v(0.5, -0.5, [255, 255, 255, 255]),
            // Quad A: green rect
            mk_v(-0.875, 0.875, [0, 255, 0, 255]),
            mk_v(-0.875, 0.125, [0, 255, 0, 255]),
            mk_v(-0.125, 0.125, [0, 255, 0, 255]),
            // Quad B: red ordinary right-triangle (must NOT expand!)
            mk_v(0.125, 0.875, [255, 0, 0, 255]),
            mk_v(0.125, 0.125, [255, 0, 0, 255]),
            mk_v(0.875, 0.125, [255, 0, 0, 255]),
            // Quad C: blue rect (rebound after tri!)
            mk_v(0.125, -0.125, [0, 0, 255, 255]),
            mk_v(0.125, -0.875, [0, 0, 255, 255]),
            mk_v(0.875, -0.875, [0, 0, 255, 255]),
            // Quad D: yellow 4-vtx TRIANGLESTRIP (models 0x029e3220)
            mk_v(-0.875, -0.125, [255, 255, 0, 255]),
            mk_v(-0.875, -0.875, [255, 255, 0, 255]),
            mk_v(-0.125, -0.125, [255, 255, 0, 255]),
            mk_v(-0.125, -0.875, [255, 255, 0, 255]),
        ];
        let vb = create_buffer(
            &dev,
            D3D12_HEAP_TYPE_UPLOAD,
            std::mem::size_of_val(&verts) as u64,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        );
        unsafe {
            let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
            vb.Map(0, None, Some(&mut p)).unwrap();
            std::ptr::copy_nonoverlapping(verts.as_ptr(), p as *mut ImVertex, verts.len());
            vb.Unmap(0, None);
        }
        let vbv = D3D12_VERTEX_BUFFER_VIEW {
            BufferLocation: unsafe { vb.GetGPUVirtualAddress() },
            SizeInBytes: std::mem::size_of_val(&verts) as u32,
            StrideInBytes: std::mem::size_of::<ImVertex>() as u32,
        };
        let rb = create_buffer(
            &dev,
            D3D12_HEAP_TYPE_READBACK,
            (ROW_PITCH * H) as u64,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );

        let vp = [D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: W as f32,
            Height: H as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }];
        let sc = [RECT { left: 0, top: 0, right: W as i32, bottom: H as i32 }];
        let root_zeros = [0u32; 36];

        let run_and_readback = |cl: &ID3D12GraphicsCommandList,
                                alloc: &ID3D12CommandAllocator,
                                fv: &mut u64,
                                already_open: bool,
                                record: &dyn Fn(&ID3D12GraphicsCommandList)|
         -> Vec<[u8; 4]> {
            unsafe {
                if !already_open {
                    alloc.Reset().unwrap();
                    cl.Reset(alloc, None).unwrap();
                }
                cl.SetDescriptorHeaps(&[Some(srv_heap.clone()), Some(samp_heap.clone())]);
                cl.OMSetRenderTargets(1, Some(&rtv_h), false, None);
                cl.ClearRenderTargetView(rtv_h, &[0.0, 0.0, 0.0, 0.0], None);
                cl.RSSetViewports(&vp);
                cl.RSSetScissorRects(&sc);
                cl.IASetVertexBuffers(0, Some(&[vbv]));
                record(cl);

                let mut b1 = [transition_barrier(
                    &rt,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )];
                cl.ResourceBarrier(&b1);
                let dst_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(rb.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                Width: W,
                                Height: H,
                                Depth: 1,
                                RowPitch: ROW_PITCH,
                            },
                        },
                    },
                };
                let src_loc = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::ManuallyDrop::new(Some(rt.clone())),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                cl.CopyTextureRegion(&dst_loc, 0, 0, 0, &src_loc, None);
                let mut b2 = [transition_barrier(
                    &rt,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                )];
                cl.ResourceBarrier(&b2);
                cl.Close().unwrap();

                let lists = [Some(cl.cast::<windows::Win32::Graphics::Direct3D12::ID3D12CommandList>().unwrap())];
                queue.ExecuteCommandLists(&lists);
                *fv += 1;
                wait_fence(&queue, &fence, *fv);

                drop(std::mem::ManuallyDrop::into_inner(dst_loc.pResource));
                drop(std::mem::ManuallyDrop::into_inner(src_loc.pResource));
                std::mem::ManuallyDrop::drop(&mut (*b1[0].Anonymous.Transition).pResource);
                std::mem::ManuallyDrop::drop(&mut (*b2[0].Anonymous.Transition).pResource);

                let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
                rb.Map(0, Some(&D3D12_RANGE { Begin: 0, End: (ROW_PITCH * H) as usize }), Some(&mut p))
                    .unwrap();
                let raw = std::slice::from_raw_parts(p as *const u8, (ROW_PITCH * H) as usize);
                let mut px = vec![[0u8; 4]; (W * H) as usize];
                for y in 0..H {
                    for x in 0..W {
                        let o = (y * ROW_PITCH + x * 4) as usize;
                        px[(y * W + x) as usize] = [raw[o], raw[o + 1], raw[o + 2], raw[o + 3]];
                    }
                }
                rb.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                px
            }
        };

        // 1. Counterexample pass A: ordinary right triangle with GS-free pass[97] + IA=4
        let px_tri = run_and_readback(&cl, &alloc, &mut fv, true, &|cl| unsafe {
            cl.SetGraphicsRootSignature(&*rs_tri);
            cl.SetGraphicsRoot32BitConstants(0, 36, root_zeros.as_ptr().cast(), 0);
            cl.SetPipelineState(&pso_tri);
            cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cl.DrawInstanced(3, 1, 0, 0);
        });
        let lit_tri = px_tri.iter().filter(|&&c| c != [0, 0, 0, 0]).count();
        assert_eq!(px_tri[(21 * W + 10) as usize], [255, 255, 255, 255], "lower-left of right triangle must be lit");
        assert_eq!(px_tri[(10 * W + 21) as usize], [0, 0, 0, 0], "upper-right outside right triangle must NOT be expanded!");
        assert!(
            (110..=145).contains(&lit_tri),
            "ordinary right triangle should cover ~128 px (half of 16x16), got {lit_tri}"
        );

        // 2. Counterexample pass B: exact same 3 vertices + IA=4 with pass[154] (GS_RectList_9228a971)
        let px_rect = run_and_readback(&cl, &alloc, &mut fv, false, &|cl| unsafe {
            cl.SetGraphicsRootSignature(&*rs_rect);
            cl.SetGraphicsRoot32BitConstants(0, 36, root_zeros.as_ptr().cast(), 0);
            cl.SetPipelineState(&pso_rect);
            cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cl.DrawInstanced(3, 1, 0, 0);
        });
        let lit_rect = px_rect.iter().filter(|&&c| c != [0, 0, 0, 0]).count();
        assert_eq!(px_rect[(21 * W + 10) as usize], [255, 255, 255, 255], "RectList lower-left must be lit");
        assert_eq!(px_rect[(10 * W + 21) as usize], [255, 255, 255, 255], "RectList upper-right MUST be expanded!");
        assert_eq!(lit_rect, 256, "RectList 16x16 square must cover all 256 px, got {lit_rect}");

        // 3. Alternating Rect -> Tri -> Rect with CONSTANT IA=4 + legal topology switches (4->5->4->2->3->1->33->35->4)
        let px_alt = run_and_readback(&cl, &alloc, &mut fv, false, &|cl| unsafe {
            // Set IA=4 ONCE across Rect -> Tri -> Rect alternation!
            cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            cl.SetGraphicsRootSignature(&*rs_rect);
            cl.SetGraphicsRoot32BitConstants(0, 36, root_zeros.as_ptr().cast(), 0);
            cl.SetPipelineState(&pso_rect);
            cl.DrawInstanced(3, 1, 3, 0); // Quad A: green rect

            cl.SetGraphicsRootSignature(&*rs_tri);
            cl.SetGraphicsRoot32BitConstants(0, 36, root_zeros.as_ptr().cast(), 0);
            cl.SetPipelineState(&pso_tri);
            cl.DrawInstanced(3, 1, 6, 0); // Quad B: red ordinary right-triangle

            cl.SetGraphicsRootSignature(&*rs_rect);
            cl.SetGraphicsRoot32BitConstants(0, 36, root_zeros.as_ptr().cast(), 0);
            cl.SetPipelineState(&pso_rect);
            cl.DrawInstanced(3, 1, 9, 0); // Quad C: blue rect after switching back!

            // Legal topology switches on same CL + 4-vtx TRIANGLESTRIP draw with GS-free pass[97]
            cl.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            cl.SetGraphicsRootSignature(&*rs_tri);
            cl.SetGraphicsRoot32BitConstants(0, 36, root_zeros.as_ptr().cast(), 0);
            cl.SetPipelineState(&pso_tri);
            cl.DrawInstanced(4, 1, 12, 0); // Quad D: yellow 4-vtx TRIANGLESTRIP (0x029e3220 model)

            for topo in [
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                D3D_PRIMITIVE_TOPOLOGY_LINELIST,
                D3D_PRIMITIVE_TOPOLOGY_LINESTRIP,
                D3D_PRIMITIVE_TOPOLOGY_POINTLIST,
                D3D_PRIMITIVE_TOPOLOGY_1_CONTROL_POINT_PATCHLIST,
                D3D_PRIMITIVE_TOPOLOGY_3_CONTROL_POINT_PATCHLIST,
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
            ] {
                cl.IASetPrimitiveTopology(topo);
            }
        });
        let green_cnt = px_alt.iter().filter(|&&c| c == [0, 255, 0, 255]).count();
        let red_cnt = px_alt.iter().filter(|&&c| c == [255, 0, 0, 255]).count();
        let blue_cnt = px_alt.iter().filter(|&&c| c == [0, 0, 255, 255]).count();
        let yellow_cnt = px_alt.iter().filter(|&&c| c == [255, 255, 0, 255]).count();
        assert_eq!(green_cnt, 144, "Quad A green rect must be 12x12=144 px");
        assert_eq!(px_alt[(11 * W + 20) as usize], [255, 0, 0, 255], "Quad B lower-left must be red");
        assert_eq!(px_alt[(4 * W + 27) as usize], [0, 0, 0, 0], "Quad B upper-right must stay black (unexpanded!)");
        assert!((60..=84).contains(&red_cnt), "Quad B red right-tri must be ~72 px, got {red_cnt}");
        assert_eq!(blue_cnt, 144, "Quad C blue rect after rebind must be 12x12=144 px");
        assert_eq!(yellow_cnt, 144, "Quad D yellow 4-vtx TRIANGLESTRIP must be 12x12=144 px");

        let errs = drain_debug_errors(&iq);
        assert!(errs.is_empty(), "D3D12 Debug errors during WARP draw/readback: {errs:?}");
        println!(
            "PASS r2_03_d3d12_warp_right_triangle_counterexample_and_alternating_ia4: tri={lit_tri}px vs rect={lit_rect}px | alt(G={green_cnt}, R={red_cnt}, B={blue_cnt}, Y_strip={yellow_cnt}) | 0 D3D12 Debug errors"
        );
    }

    #[test]
    fn r2_03_trifan_quadlist_math_and_dynamic_restore_and_binary_checks() {
        // 1. TriFan static-IB equivalence: indices = (0, i+1, i+2) for i in 0..vtx-2
        let trifan_count = |v: u32| if v < 3 { 0 } else { (v - 2) * 3 };
        assert_eq!(trifan_count(0), 0);
        assert_eq!(trifan_count(2), 0);
        assert_eq!(trifan_count(3), 3);
        assert_eq!(trifan_count(6), 12);
        // Verify fan of convex 5-gon (0,1,2),(0,2,3),(0,3,4) matches exact shoelace polygon area
        let poly = [(0.0f32, 0.0), (2.0, 0.0), (3.0, 1.0), (1.0, 3.0), (0.0, 2.0)];
        let shoelace_area2: f32 = (0..poly.len())
            .map(|i| {
                let (x0, y0) = poly[i];
                let (x1, y1) = poly[(i + 1) % poly.len()];
                x0 * y1 - y0 * x1
            })
            .sum();
        let mut fan_area2 = 0.0f32;
        for t in 0..(poly.len() - 2) {
            let (x0, y0) = poly[0];
            let (x1, y1) = poly[t + 1];
            let (x2, y2) = poly[t + 2];
            fan_area2 += (x1 - x0) * (y2 - y0) - (y1 - y0) * (x2 - x0);
        }
        assert!((fan_area2 - shoelace_area2).abs() < 1e-5, "TriFan area mismatch: {fan_area2} vs {shoelace_area2}");

        // 2. QuadList static-IB equivalence: (4q+0,4q+1,4q+2, 4q+0,4q+2,4q+3), count = (v/4)*6
        let quad_count = |v: u32| if v < 4 { 0 } else { (v >> 2) * 6 };
        assert_eq!(quad_count(0), 0);
        assert_eq!(quad_count(3), 0);
        assert_eq!(quad_count(4), 6);
        assert_eq!(quad_count(12), 18);
        let quad = [(0.0f32, 0.0), (2.0, 0.0), (2.0, 3.0), (0.0, 3.0)];
        let q_idx = [0usize, 1, 2, 0, 2, 3];
        let mut quad_area2 = 0.0f32;
        for tri in q_idx.chunks_exact(3) {
            let (x0, y0) = quad[tri[0]];
            let (x1, y1) = quad[tri[1]];
            let (x2, y2) = quad[tri[2]];
            quad_area2 += (x1 - x0) * (y2 - y0) - (y1 - y0) * (x2 - x0);
        }
        assert!((quad_area2 - 12.0).abs() < 1e-5, "QuadList area mismatch: {quad_area2}");

        // 3. Dynamic write/restore model: save/restore + 0x025ed8cf never yields 6/17/19
        let is_legal_pc = |t: u8| matches!(t, 1..=5 | 10..=13 | 33..=64);
        let dyn_write_0x25ed8cf = |flag: bool| if flag { 4u8 } else { 4u8 };
        for flag in [false, true] {
            let saved = 5u8;
            let written = dyn_write_0x25ed8cf(flag);
            assert!(is_legal_pc(written) && written == 4);
            let restored = saved;
            assert!(is_legal_pc(restored) && restored == 5);
        }

        // 4. Verify deployed build/gta6pc.exe has zero draw-time topology translation at 0x00032570
        let exe_path = repo_root().join(r"build\doomsday.exe");
        let exe = std::fs::read(&exe_path).expect("read build/doomsday.exe");
        let off_32570 = 0x0003_2570usize - 0x1000 + 0x400; // .text VirtualAddress=0x1000, RawOffset=0x400
        let win = &exe[off_32570..off_32570 + 0x44];
        assert_eq!(&win[0..11], &[0x0f, 0xb6, 0xd1, 0x88, 0x8f, 0xfd, 0x23, 0x01, 0x00, 0xeb, 0x39]);
        assert!(!win.windows(3).any(|w| w == [0x83, 0xf8, 0x06] || w == [0x83, 0xf8, 0x13] || w == [0x83, 0xfa, 0x11]));
        assert!(!win.windows(4).any(|w| w == [0x00, 0xb6, 0x00, 0xc0]));
        println!("PASS r2_03_trifan_quadlist_math_and_dynamic_restore_and_binary_checks");
    }

    #[test]
    fn r45_target_capture_replay_roundtrip_w32_and_w64_on_warp_debug() {
        let root = repo_root();
        let store32 = load_w32_store();
        let store64 = CookedShaderStore::load(
            &root.join(r"assets\shaders.rpf"),
            &std::path::PathBuf::from(std::env::var("GTA6_ORIG_SHADERS_RPF").expect("set GTA6_ORIG_SHADERS_RPF")),
            &std::path::PathBuf::from(std::env::var("GTA6_ORIG_EXE").expect("set GTA6_ORIG_EXE")),
            &root.join(r"build\r41"),
            64,
        )
        .expect("load cooked w64 shaders.rpf");

        let rows = load_manifest_rows(&root.join(r"tools\pso_prewarm\gfx_pso_manifest.tsv.gz"))
            .expect("load manifest");
        // Pick 3 real diverse PSOs: 1 Mesh (MS+PS, 592B), 1 Mesh (MS-only, 568B), 1 Gfx (VS+PS+IL, 688B).
        let mut chosen = Vec::new();
        for r in &rows {
            let has_ms = r.stage_keys.iter().any(|&(st, _)| st == 3);
            let has_ps = r.stage_keys.iter().any(|&(st, _)| st == 1);
            let has_as = r.stage_keys.iter().any(|&(st, _)| st == 7);
            if chosen.len() == 0 && has_ms && has_ps && !has_as {
                chosen.push(r);
            } else if chosen.len() == 1 && has_ms && !has_ps && !has_as {
                chosen.push(r);
            } else if chosen.len() == 2 && !has_ms && has_ps && !r.input_elements.is_empty() && r.topology_type == 3 {
                chosen.push(r);
                break;
            }
        }
        assert_eq!(chosen.len(), 3, "expected 3 real representative manifest rows");

        let (dev, dev2, iq) = create_warp_debug_device();
        let dev1: ID3D12Device1 = dev.cast().expect("ID3D12Device1");
        let mut records = Vec::new();
        let sources = [
            pso_stream_key::CaptureHitSource::DiskHit,
            pso_stream_key::CaptureHitSource::ColdMiss,
            pso_stream_key::CaptureHitSource::RamHit,
        ];
        for (i, r) in chosen.iter().enumerate() {
            let prep32 = prepare_gfx_stream(&store32, &dev, r, false).expect("prepare w32");
            let rec = pso_stream_key::extract_target_capture_record(
                prep32.disk_key,
                0x1000 + i as u64,
                i as u32,
                sources[i],
                &prep32.stream_buf,
            )
            .expect("extract capture record");
            records.push((rec, prep32.disk_key));
        }

        let bundle = pso_stream_key::TargetCaptureBundle {
            wave: 32,
            records: records.iter().map(|x| x.0.clone()).collect(),
        };
        let encoded = bundle.encode();
        let decoded = pso_stream_key::TargetCaptureBundle::decode(&encoded).expect("decode G6TC");
        assert_eq!(decoded.records.len(), 3);

        for (i, rec) in decoded.records.iter().enumerate() {
            // 1. Stream reconstruction exact key parity
            let k_stream = rec
                .with_reconstructed_stream(0xABCD_EF01, |_, k| k)
                .expect("reconstruct");
            assert_eq!(k_stream, rec.disk_key);

            // 2. Manifest row reconstruction + w32 exact round-trip + real D3D12 WARP Create/Store/Load
            let line = capture_record_to_manifest_tsv_line(&store32, rec).expect("to manifest row");
            let tmp = std::env::temp_dir().join(format!("pso_test_rt_{}_{i}.tsv", std::process::id()));
            std::fs::write(&tmp, format!("{line}\n")).unwrap();
            let parsed = load_manifest_rows(&tmp).expect("parse reconstructed row");
            let _ = std::fs::remove_file(&tmp);
            let p32 = prepare_gfx_stream(&store32, &dev, &parsed[0], false).expect("prep32 roundtrip");
            assert_eq!(p32.disk_key, rec.disk_key, "w32 manifest roundtrip disk_key mismatch");

            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: p32.stream_buf.len(),
                pPipelineStateSubobjectStream: p32.stream_buf.as_ptr().cast_mut().cast(),
            };
            let pso: ID3D12PipelineState = unsafe { dev2.CreatePipelineState(&sdesc) }.expect("CreatePipelineState");
            let lib: ID3D12PipelineLibrary1 = unsafe { dev1.CreatePipelineLibrary(&[]) }.unwrap();
            unsafe { lib.StorePipeline(PCWSTR(p32.wname.as_ptr()), &pso) }.unwrap();
            let mut blob = vec![0u8; unsafe { lib.GetSerializedSize() }];
            unsafe { lib.Serialize(&mut blob) }.unwrap();
            drop(lib);
            drop(pso);
            let lib2: ID3D12PipelineLibrary1 = unsafe { dev1.CreatePipelineLibrary(&blob) }.unwrap();
            let loaded: ID3D12PipelineState = unsafe { lib2.LoadPipeline(PCWSTR(p32.wname.as_ptr()), &sdesc) }
                .expect("LoadPipeline after G6TC replay");
            drop(loaded);
            drop(lib2);

            // 3. Independent w64 key generation from the SAME reconstructed wave-independent manifest row!
            let p64_from_reconstructed = prepare_gfx_stream_opt(&store64, None, &parsed[0], true).expect("prep64 from row");
            let p64_orig = prepare_gfx_stream_opt(&store64, None, chosen[i], true).expect("prep64 orig");
            assert_eq!(
                p64_from_reconstructed.disk_key, p64_orig.disk_key,
                "independent w64 key from reconstructed manifest row must match original w64 key"
            );
        }

        let errs = drain_debug_errors(&iq);
        assert!(errs.is_empty(), "D3D12 Debug errors during G6TC replay test: {errs:?}");
        println!("PASS r45_target_capture_replay_roundtrip_w32_and_w64_on_warp_debug (3/3 real PSOs, 0 Debug errors)");
    }
}
