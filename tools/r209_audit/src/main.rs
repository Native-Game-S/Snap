//! Standalone R2-09 PC Native Texture Layout Audit (`audit-all`) and
//! Isolated Multi-Category v2 Sample Re-Cook + Real D3D12 GPU Verification (`sample-v2`).
//!
//! Strictly read-only on `xbox_clean_1021_view/` and `assets/`. Reuses `bcpack.rs`
//! and `addrlib.rs` read-only via `#[path]` without modifying `tools/rpf9_cooker/`.

#![allow(dead_code)]

#[path = "../../rpf9_cooker/src/addrlib.rs"]
pub mod addrlib;
#[path = "../../rpf9_cooker/src/bcpack/mod.rs"]
pub mod bcpack;
#[path = "../../rpf9_cooker/src/pc_v2_layout.rs"]
pub mod pc_v2_layout;
#[cfg(test)]
#[path = "../../rpf9_cooker/src/sha256.rs"]
pub mod sha256;
mod v2_sample;

use addrlib::{Dimension, Swizzle, Texture, TextureDesc};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_DEBUG_DEVICE_GPU_BASED_VALIDATION_SETTINGS,
    D3D12_DEBUG_DEVICE_PARAMETER_GPU_BASED_VALIDATION_SETTINGS,
    D3D12_GPU_BASED_VALIDATION_SHADER_PATCH_MODE_NONE, D3D12_MESSAGE,
    D3D12_MESSAGE_SEVERITY_ERROR, D3D12_PACKED_MIP_INFO, D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE1D, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_DIMENSION_TEXTURE3D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON,
    D3D12_SUBRESOURCE_TILING, D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE,
    D3D12_TEXTURE_LAYOUT_UNKNOWN, D3D12_TILE_SHAPE, D3D12CreateDevice, D3D12GetDebugInterface,
    ID3D12Debug, ID3D12Debug1, ID3D12DebugDevice, ID3D12DebugDevice1, ID3D12Device,
    ID3D12InfoQueue, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory4,
};
use windows_core::Interface;

pub use pc_v2_layout::{
    ETPF_LEGACY_V1_MARKER, ETPF_MAGIC, ETPF_PC_NATIVE_V2_MARKER, G6T2_MAGIC, PcTexDesc, PcTexDim,
    RDS5_MAGIC, Rds5Chunk, TTPF_4KB_LEVEL_SIZE_LUT,
};

/// Microsoft D3D12 Agility SDK 1.621.0 exports (`tools/r209_audit.exe` / `target/release/` -> `..\d3d12\D3D12Core.dll`).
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

#[inline]
pub fn to_pc_dim(d: Dimension) -> PcTexDim {
    match d {
        Dimension::Tex1d => PcTexDim::Tex1d,
        Dimension::Tex2d => PcTexDim::Tex2d,
        Dimension::Tex3d => PcTexDim::Tex3d,
    }
}

#[inline]
pub fn from_pc_dim(d: PcTexDim) -> Dimension {
    match d {
        PcTexDim::Tex1d => Dimension::Tex1d,
        PcTexDim::Tex2d => Dimension::Tex2d,
        PcTexDim::Tex3d => Dimension::Tex3d,
    }
}

#[inline]
pub fn to_pc_desc(d: &TextureDesc) -> PcTexDesc {
    PcTexDesc {
        dimension: to_pc_dim(d.dimension),
        width: d.width,
        height: d.height,
        depth_or_array: d.depth_or_array,
        mips: d.mips,
        format: d.format,
        samples: d.samples,
    }
}

#[inline]
pub fn from_pc_desc(d: &PcTexDesc) -> TextureDesc {
    TextureDesc {
        dimension: from_pc_dim(d.dimension),
        width: d.width,
        height: d.height,
        depth_or_array: d.depth_or_array,
        mips: d.mips,
        format: d.format,
        samples: d.samples,
        swizzle: Swizzle::LINEAR,
    }
}

#[derive(Parser)]
#[command(name = "r209_audit")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Audit all 57 source .ttpf packs against real D3D12 GetCopyableFootprints / GetResourceTiling / GetResourceAllocationInfo
    AuditAll {
        /// Source view root containing data/ttdb and pack (e.g. <xbox-clean-view>)
        #[arg(long)]
        src_root: PathBuf,
        /// Output directory for TSV/summary reports
        #[arg(long)]
        out_dir: PathBuf,
        /// Output filename tag (e.g. rx9070 or warp)
        #[arg(long)]
        tag: String,
        /// Use WARP software adapter instead of hardware GPU
        #[arg(long, default_value_t = false)]
        warp: bool,
        /// Enable D3D12 Debug Layer
        #[arg(long, default_value_t = false)]
        d3d12_debug: bool,
    },
    /// Build isolated multi-category PC Native v2 sample .ttpf and verify via real D3D12 GPU upload/readback & rejection tests
    SampleV2 {
        /// Source view root containing original Xbox .ttpf packs
        #[arg(long)]
        src_root: PathBuf,
        /// Existing legacy 0x50 assets root (read-only, used ONLY to test legacy 0x50 rejection!)
        #[arg(long)]
        legacy_assets_root: PathBuf,
        /// Isolated output directory (e.g. build/runs/r45_r209/sample_v2)
        #[arg(long)]
        out_dir: PathBuf,
        /// Tag for log/report (e.g. warp_dbg_gbv or rx9070)
        #[arg(long)]
        tag: String,
        /// Use WARP software adapter
        #[arg(long, default_value_t = false)]
        warp: bool,
        /// Enable D3D12 Debug Layer
        #[arg(long, default_value_t = false)]
        d3d12_debug: bool,
        /// Enable GPU-Based Validation (use with --warp --d3d12-debug)
        #[arg(long, default_value_t = false)]
        gbv: bool,
        /// Reuse already-cooked sample_pc_v2.ttpf instead of recooking
        #[arg(long, default_value_t = false)]
        reuse_cooked: bool,
    },
}

#[derive(Debug, Clone)]
pub struct EtpfTexture {
    pub index: usize,
    pub lo: u64,
    pub hi: u64,
    pub desc: TextureDesc,
    pub dim_bits: u8,
    pub m0: u32,
    pub m1: u32,
    pub is_64kb_d: bool,
    pub bit59: bool,
    pub has_lut: bool,
    pub uncomp_off: u64,
    pub xbox_tex: Texture,
}

#[derive(Debug, Clone)]
pub struct Packed4kbLevel {
    pub level_idx: usize,
    pub mip_shift: u32,
    pub rel_off: usize,
    pub disk_len: usize,
    pub desc: TextureDesc,
    pub xbox_tex: Texture,
}

pub fn zlib_decompress_exact(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; expected_len];
    let config = zlib_rs::InflateConfig { window_bits: 15 };
    let (slice, rc) = zlib_rs::decompress_slice(&mut out, src, config);
    if rc != zlib_rs::ReturnCode::Ok {
        bail!("zlib inflate failed: {rc:?} (src={}B, expected={}B)", src.len(), expected_len);
    }
    let got = slice.len();
    out.truncate(got);
    Ok(out)
}

pub fn zlib_compress(src: &[u8], level: i32) -> Result<Vec<u8>> {
    let bound = zlib_rs::compress_bound(src.len());
    let mut out = vec![0u8; bound];
    let config = zlib_rs::DeflateConfig {
        level,
        window_bits: 15,
        ..zlib_rs::DeflateConfig::new(level)
    };
    let (slice, rc) = zlib_rs::compress_slice(&mut out, src, config);
    if rc != zlib_rs::ReturnCode::Ok {
        bail!("zlib deflate failed: {rc:?}");
    }
    let len = slice.len();
    out.truncate(len);
    Ok(out)
}

pub fn decompress_rds5_chunk(src: &[u8], ch: &Rds5Chunk, bc_tables: &bcpack::Tables) -> Result<Vec<u8>> {
    let payload = &src[..ch.comp_exact];
    match ch.codec4 {
        0 => {
            let mut v = vec![0u8; ch.uncomp_len];
            let n = payload.len().min(v.len());
            v[..n].copy_from_slice(&payload[..n]);
            Ok(v)
        }
        8 => zlib_decompress_exact(payload, ch.uncomp_len),
        bc @ (1 | 3 | 4 | 5 | 6 | 7) => {
            let mut out = vec![0u8; ch.uncomp_len];
            bcpack::decode(bc, payload, &mut out, bc_tables)
                .map_err(|e| anyhow::anyhow!("BCPack BC{bc} decode failed: {e}"))?;
            Ok(out)
        }
        other => bail!("unknown RDS5 codec4={other}"),
    }
}

pub fn decode_etpf_desc(index: usize, lo: u64, hi: u64) -> Option<EtpfTexture> {
    let width = ((lo & 0x3FFF) as u32) + 1;
    let height = (((lo >> 14) & 0x3FFF) as u32) + 1;
    let m0 = ((lo >> 28) & 0xF) as u32;
    let m1 = ((lo >> 32) & 0x7) as u32;
    let mips = (m0 + m1).max(1);
    let dxgi_format = ((lo >> 35) & 0x7F) as u32;
    let depth_or_array = (((lo >> 42) & 0x7FF) as u32) + 1;
    let dim_bits = ((lo >> 53) & 0x3) as u8;
    let is_64kb_d = ((lo >> 56) & 0x7) == 0 && (hi & 0x0018_0000_0000_0000) == 0;
    let bit59 = ((lo >> 59) & 1) != 0;
    let has_lut = (hi & 0x0007_FFFF_FFE0_0000) != 0;
    let swizzle = if is_64kb_d {
        Swizzle::SW_64KB_D
    } else {
        Swizzle::SW_4KB_S
    };
    let dimension = match dim_bits {
        0 => Dimension::Tex1d,
        1 | 2 => Dimension::Tex2d,
        3 => Dimension::Tex3d,
        _ => return None,
    };
    let uncomp_off = (hi & 0x001F_FFFF) * 4096;
    let desc = TextureDesc {
        dimension,
        width,
        height,
        depth_or_array,
        mips,
        format: dxgi_format,
        samples: 1,
        swizzle,
    };
    let xbox_tex = Texture::new(&desc).ok()?;
    Some(EtpfTexture {
        index,
        lo,
        hi,
        desc,
        dim_bits,
        m0,
        m1,
        is_64kb_d,
        bit59,
        has_lut,
        uncomp_off,
        xbox_tex,
    })
}

pub fn compute_4kb_packed_levels(etex: &EtpfTexture) -> Result<Option<Vec<Packed4kbLevel>>> {
    if etex.is_64kb_d || !etex.bit59 || !etex.has_lut {
        return Ok(None);
    }
    let entry_count = (etex.m1 + u32::from(etex.m0 > 0)) as usize;
    anyhow::ensure!(
        (1..=4).contains(&entry_count),
        "ETPF tex[{}] invalid bit59 entry_count={entry_count}",
        etex.index
    );
    let mut levels = Vec::with_capacity(entry_count);
    let mut rel_off = 0usize;
    for k in 0..entry_count {
        let lut_idx = ((etex.hi >> (21 + 5 * k)) & 0x1F) as usize;
        let disk_len = TTPF_4KB_LEVEL_SIZE_LUT[lut_idx];
        anyhow::ensure!(disk_len > 0, "ETPF tex[{}] bit59 level[{k}] zero LUT size", etex.index);
        let mip_shift = (entry_count - 1 - k) as u32;
        let sh_desc = TextureDesc {
            dimension: etex.desc.dimension,
            width: (etex.desc.width >> mip_shift).max(1),
            height: (etex.desc.height >> mip_shift).max(1),
            depth_or_array: etex.desc.depth_or_array,
            mips: etex.desc.mips - mip_shift,
            format: etex.desc.format,
            samples: 1,
            swizzle: etex.desc.swizzle,
        };
        let sh_tex = Texture::new(&sh_desc)
            .map_err(|e| anyhow::anyhow!("addrlib failed on bit59 shifted desc: {e:?}"))?;
        levels.push(Packed4kbLevel {
            level_idx: k,
            mip_shift,
            rel_off,
            disk_len,
            desc: sh_desc,
            xbox_tex: sh_tex,
        });
        rel_off += disk_len;
    }
    Ok(Some(levels))
}

pub fn compute_64kb_array_level_entries(etex: &EtpfTexture) -> Result<Option<Vec<(usize, usize)>>> {
    if !etex.is_64kb_d || etex.desc.dimension == Dimension::Tex3d || etex.desc.depth_or_array <= 1 {
        return Ok(None);
    }
    let layout = &etex.xbox_tex.planes[0].layout;
    let mips = layout.mips.len() as u32;
    let slice_size = layout.slice_size as usize;
    let bpe = layout.desc.element_bytes as usize;
    let num_std = layout.first_tail_mip.min(mips);
    let num_packed = mips.saturating_sub(num_std);
    let mut entries: Vec<(usize, usize)> = Vec::with_capacity((num_std as usize) + 1);
    for mip in 0..num_std {
        let m = &layout.mips[mip as usize];
        entries.push((m.offset as usize, (m.pitch as usize) * (m.rows as usize) * bpe));
    }
    if num_packed > 0 {
        let tail_bytes = if num_std == 0 {
            slice_size
        } else {
            layout.mips[(num_std - 1) as usize].offset as usize
        };
        entries.push((0usize, tail_bytes));
    }
    let m1 = etex.m1 as usize;
    let mut cl = num_std as usize;
    while m1 < cl {
        let dl = cl - 1;
        entries[dl] = (entries[cl].0, entries[dl].1 + entries[cl].1);
        cl = dl;
    }
    let entry_count = m1 + usize::from((etex.lo & 0xFFFF_FFFF) >= 0x1000_0000);
    anyhow::ensure!(entry_count > 0 && entry_count <= entries.len());
    entries.truncate(entry_count);
    Ok(Some(entries))
}

pub fn parse_rds5_header_and_etpf(
    path: &Path,
    bc_tables: &bcpack::Tables,
) -> Result<(u64, u64, Vec<Rds5Chunk>, Vec<u8>, Vec<EtpfTexture>)> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let file_len = f.metadata()?.len();
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != RDS5_MAGIC {
        bail!("{} does not start with RDS5", path.display());
    }
    let cnt = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    let hdr_q1 = u64::from_le_bytes(hdr[8..16].try_into()?);
    let uncomp_total = hdr_q1 & ((1u64 << 40) - 1);

    let mut idx_raw = vec![0u8; cnt * 8 + 16];
    f.read_exact(&mut idx_raw)?;
    let mut idx = Vec::with_capacity(cnt);
    for i in 0..cnt {
        idx.push(u64::from_le_bytes(idx_raw[i * 8..(i + 1) * 8].try_into()?));
    }
    let mut chunks = Vec::with_capacity(cnt.saturating_sub(1));
    for i in 0..cnt.saturating_sub(1) {
        let q0 = idx[i];
        let q1 = idx[i + 1];
        let file_off = (q0 & 0x03FF_FFFF) * 256;
        let next_off = (q1 & 0x03FF_FFFF) * 256;
        let codec4 = ((q0 >> 26) & 0xF) as u8;
        let u0 = ((q0 >> 30) & 0x3F_FFFF) * 4096;
        let u1 = if i + 1 == cnt - 1 {
            uncomp_total
        } else {
            ((q1 >> 30) & 0x3F_FFFF) * 4096
        };
        let pad = ((q0 >> 52) & 0xFFF) as usize;
        let comp_span = next_off.checked_sub(file_off).context("chunk off > next")? as usize;
        let comp_exact = comp_span.checked_sub(pad).unwrap_or(comp_span);
        let uncomp_len = u1.checked_sub(u0).context("chunk u0 > u1")? as usize;
        chunks.push(Rds5Chunk {
            file_off,
            comp_span,
            comp_exact,
            codec4,
            uncomp_off: u0,
            uncomp_len,
        });
    }
    anyhow::ensure!(!chunks.is_empty(), "empty RDS5");
    let c0 = chunks[0];
    let mut etpf_raw = vec![0u8; c0.comp_span];
    f.seek(SeekFrom::Start(c0.file_off))?;
    f.read_exact(&mut etpf_raw)?;
    let etpf_hdr = decompress_rds5_chunk(&etpf_raw, &c0, bc_tables)?;
    if etpf_hdr.len() < 16 || &etpf_hdr[0..4] != ETPF_MAGIC {
        bail!("{} chunk 0 is not ETPF", path.display());
    }
    let tex_count = u32::from_le_bytes(etpf_hdr[8..12].try_into()?) as usize;
    let mut textures = Vec::with_capacity(tex_count);
    for t in 0..tex_count {
        let o = 16 + t * 16;
        let lo = u64::from_le_bytes(etpf_hdr[o..o + 8].try_into()?);
        let hi = u64::from_le_bytes(etpf_hdr[o + 8..o + 16].try_into()?);
        let etex = decode_etpf_desc(t, lo, hi)
            .with_context(|| format!("decode_etpf_desc tex[{t}] in {}", path.display()))?;
        textures.push(etex);
    }
    Ok((file_len, uncomp_total, chunks, etpf_hdr, textures))
}

pub fn collect_ttpf_files(src_root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for sub in ["data\\ttdb", "pack"] {
        let base = src_root.join(sub);
        if !base.exists() {
            bail!("missing expected TTPF root subdir: {}", base.display());
        }
        walk_ttpf(&base, src_root, &mut out)?;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn walk_ttpf(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for ent in std::fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let ent = ent?;
        let p = ent.path();
        let meta = std::fs::metadata(&p)?; // follows junctions/symlinks!
        if meta.is_dir() {
            walk_ttpf(&p, root, out)?;
        } else if p.extension().and_then(|s| s.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("ttpf")) {
            let rel = p.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            out.push((rel, p));
        }
    }
    Ok(())
}

/// Verified D3D12 device creation bundle (proves actual runtime activation of Debug Layer, GBV, and InfoQueue).
pub struct D3d12DeviceInfo {
    pub device: ID3D12Device,
    pub adapter_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub is_software: bool,
    pub debug_requested: bool,
    pub debug_active: bool,
    pub gbv_requested: bool,
    pub gbv_active: bool,
    pub gbv_patch_mode: i32,
    pub gbv_max_msgs_per_cl: u32,
    pub info_queue_verified: bool,
}

#[derive(Debug, Clone)]
pub struct InfoQueueDrain {
    pub errors: Vec<String>,
    pub total_stored: u64,
    pub allowed_stored: u64,
    pub discarded: u64,
}

pub fn create_d3d12_device(warp: bool, debug: bool, gbv: bool) -> Result<D3d12DeviceInfo> {
    if gbv && !debug {
        bail!("--gbv requires --d3d12-debug so InfoQueue error collection is guaranteed active");
    }
    unsafe {
        if debug {
            let mut dbg: Option<ID3D12Debug> = None;
            D3D12GetDebugInterface(&mut dbg).context(
                "D3D12GetDebugInterface failed despite --d3d12-debug (D3D12 SDK Layers / Graphics Tools unavailable)",
            )?;
            let d = dbg.context("D3D12GetDebugInterface returned null despite --d3d12-debug")?;
            d.EnableDebugLayer();
            if gbv {
                let d1: ID3D12Debug1 = d
                    .cast()
                    .context("ID3D12Debug1 unavailable despite --gbv")?;
                d1.SetEnableGPUBasedValidation(true);
            }
        }
        let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
        let (adapter, name, vendor_id, device_id, is_software): (IDXGIAdapter1, String, u32, u32, bool) = if warp {
            let a: IDXGIAdapter1 = factory.EnumWarpAdapter()?;
            let desc = a.GetDesc1()?;
            let n = String::from_utf16_lossy(
                &desc.Description[..desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len())],
            );
            let sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            anyhow::ensure!(sw, "WARP requested but adapter '{n}' does not have DXGI_ADAPTER_FLAG_SOFTWARE");
            (a, n, desc.VendorId, desc.DeviceId, sw)
        } else {
            let mut chosen = None;
            let mut idx = 0u32;
            while let Ok(a) = factory.EnumAdapters1(idx) {
                idx += 1;
                let desc = a.GetDesc1()?;
                let sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                if sw {
                    continue;
                }
                let n = String::from_utf16_lossy(
                    &desc.Description[..desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len())],
                );
                chosen = Some((a, n, desc.VendorId, desc.DeviceId, sw));
                break;
            }
            chosen.context("no hardware DXGI adapter found")?
        };
        let mut dev_opt: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt)?;
        let device = dev_opt.context("D3D12CreateDevice returned null")?;

        let mut debug_active = false;
        let mut gbv_active = false;
        let mut gbv_patch_mode = 0i32;
        let mut gbv_max_msgs_per_cl = 0u32;
        let mut info_queue_verified = false;

        if debug {
            // 1. Prove D3D12 SDK Layers actually wrapped this ID3D12Device:
            let _dbg_dev: ID3D12DebugDevice = device
                .cast()
                .context("ID3D12DebugDevice query failed: Debug Layer is NOT active on created ID3D12Device")?;
            debug_active = true;

            // 2. Prove ID3D12InfoQueue is live, has generous capacity, and round-trips messages cleanly:
            let iq: ID3D12InfoQueue = device
                .cast()
                .context("ID3D12InfoQueue query failed despite --d3d12-debug")?;
            iq.SetMessageCountLimit(65536)
                .context("ID3D12InfoQueue::SetMessageCountLimit failed")?;
            iq.ClearStoredMessages();
            const PROBE: &str = "R209_INFOQUEUE_SELF_TEST";
            // Probe with ERROR severity (default storage filter drops INFO, while ERROR must always pass!).
            iq.AddApplicationMessage(
                D3D12_MESSAGE_SEVERITY_ERROR,
                windows_core::s!("R209_INFOQUEUE_SELF_TEST"),
            )
            .context("ID3D12InfoQueue::AddApplicationMessage self-test failed")?;
            let allowed = iq.GetNumStoredMessagesAllowedByRetrievalFilter();
            let mut probe_seen = false;
            for i in 0..allowed {
                let mut sz = 0usize;
                if iq.GetMessage(i, None, &mut sz).is_ok() && sz > 0 {
                    let mut buf = vec![0u8; sz];
                    let ptr = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
                    if iq.GetMessage(i, Some(ptr), &mut sz).is_ok() {
                        let msg = &*ptr;
                        if msg.Severity == D3D12_MESSAGE_SEVERITY_ERROR && !msg.pDescription.is_null() {
                            let text = std::ffi::CStr::from_ptr(msg.pDescription as *const i8)
                                .to_string_lossy();
                            if text.contains(PROBE) {
                                probe_seen = true;
                            }
                        }
                    }
                }
            }
            iq.ClearStoredMessages();
            anyhow::ensure!(
                probe_seen,
                "ID3D12InfoQueue self-test failed: application probe message was not retrieved (filtered or muted)"
            );
            info_queue_verified = true;

            // 3. When GBV requested, prove GPU-Based Validation is ACTUALLY enabled on this device!
            if gbv {
                let dbg_dev1: ID3D12DebugDevice1 = device
                    .cast()
                    .context("ID3D12DebugDevice1 unavailable to verify GBV state")?;
                let mut gbv_cfg = D3D12_DEBUG_DEVICE_GPU_BASED_VALIDATION_SETTINGS::default();
                dbg_dev1
                    .GetDebugParameter(
                        D3D12_DEBUG_DEVICE_PARAMETER_GPU_BASED_VALIDATION_SETTINGS,
                        (&mut gbv_cfg as *mut D3D12_DEBUG_DEVICE_GPU_BASED_VALIDATION_SETTINGS)
                            .cast(),
                        std::mem::size_of::<D3D12_DEBUG_DEVICE_GPU_BASED_VALIDATION_SETTINGS>()
                            as u32,
                    )
                    .context(
                        "ID3D12DebugDevice1::GetDebugParameter(GPU_BASED_VALIDATION_SETTINGS) failed: GBV is NOT active on device",
                    )?;
                gbv_patch_mode = gbv_cfg.DefaultShaderPatchMode.0;
                gbv_max_msgs_per_cl = gbv_cfg.MaxMessagesPerCommandList;
                anyhow::ensure!(
                    gbv_cfg.DefaultShaderPatchMode != D3D12_GPU_BASED_VALIDATION_SHADER_PATCH_MODE_NONE
                        && gbv_cfg.MaxMessagesPerCommandList > 0,
                    "GBV verification failed on device: DefaultShaderPatchMode={}, MaxMessagesPerCommandList={}",
                    gbv_patch_mode,
                    gbv_max_msgs_per_cl
                );
                gbv_active = true;
            }
        }

        Ok(D3d12DeviceInfo {
            device,
            adapter_name: name,
            vendor_id,
            device_id,
            is_software,
            debug_requested: debug,
            debug_active,
            gbv_requested: gbv,
            gbv_active,
            gbv_patch_mode,
            gbv_max_msgs_per_cl,
            info_queue_verified,
        })
    }
}

pub fn drain_info_queue_errors(
    device: &ID3D12Device,
    debug_requested: bool,
) -> Result<InfoQueueDrain> {
    if !debug_requested {
        return Ok(InfoQueueDrain {
            errors: Vec::new(),
            total_stored: 0,
            allowed_stored: 0,
            discarded: 0,
        });
    }
    let iq: ID3D12InfoQueue = device
        .cast()
        .context("ID3D12InfoQueue unavailable during drain despite --d3d12-debug")?;
    let mut errs = Vec::new();
    let (total_stored, allowed_stored, discarded) = unsafe {
        let total = iq.GetNumStoredMessages();
        let allowed = iq.GetNumStoredMessagesAllowedByRetrievalFilter();
        let disc = iq.GetNumMessagesDiscardedByMessageCountLimit();
        for i in 0..allowed {
            let mut sz = 0usize;
            if iq.GetMessage(i, None, &mut sz).is_ok() && sz > 0 {
                let mut buf = vec![0u8; sz];
                let ptr = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
                if iq.GetMessage(i, Some(ptr), &mut sz).is_ok() {
                    let msg = &*ptr;
                    // Severity: 0=CORRUPTION, 1=ERROR, 2=WARNING
                    if msg.Severity.0 <= 1 {
                        let text = if !msg.pDescription.is_null() {
                            std::ffi::CStr::from_ptr(msg.pDescription as *const i8)
                                .to_string_lossy()
                                .into_owned()
                        } else {
                            String::new()
                        };
                        errs.push(format!("sev={} id={} {}", msg.Severity.0, msg.ID.0, text));
                    }
                }
            }
        }
        iq.ClearStoredMessages();
        (total, allowed, disc)
    };
    anyhow::ensure!(
        discarded == 0,
        "ID3D12InfoQueue discarded {discarded} messages due to queue limit (incomplete error capture)"
    );
    anyhow::ensure!(
        allowed_stored == total_stored,
        "ID3D12InfoQueue retrieval filter hid {} of {} messages (incomplete error capture)",
        total_stored.saturating_sub(allowed_stored),
        total_stored
    );
    Ok(InfoQueueDrain {
        errors: errs,
        total_stored,
        allowed_stored,
        discarded,
    })
}

pub fn make_d3d12_desc(
    dim: Dimension,
    width: u32,
    height: u32,
    depth_or_array: u32,
    mips: u32,
    format: u32,
    reserved_64kb: bool,
) -> D3D12_RESOURCE_DESC {
    let fmt_info = addrlib::format(format);
    let is_bc = fmt_info.is_some_and(|f| f.block > 1);
    let (w, h) = match dim {
        Dimension::Tex1d => (width.max(1), 1),
        Dimension::Tex2d | Dimension::Tex3d => {
            if is_bc {
                ((width.max(1) + 3) & !3, (height.max(1) + 3) & !3)
            } else {
                (width.max(1), height.max(1))
            }
        }
    };
    D3D12_RESOURCE_DESC {
        Dimension: match dim {
            Dimension::Tex1d => D3D12_RESOURCE_DIMENSION_TEXTURE1D,
            Dimension::Tex2d => D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Dimension::Tex3d => D3D12_RESOURCE_DIMENSION_TEXTURE3D,
        },
        Alignment: 0,
        Width: w as u64,
        Height: h,
        DepthOrArraySize: depth_or_array.max(1) as u16,
        MipLevels: mips.max(1) as u16,
        Format: DXGI_FORMAT(format as i32),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: if reserved_64kb {
            D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE
        } else {
            D3D12_TEXTURE_LAYOUT_UNKNOWN
        },
        Flags: D3D12_RESOURCE_FLAG_NONE,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ShapeKey {
    dim: u8, // 1, 2, 3
    width: u32,
    height: u32,
    depth_or_array: u32,
    mips: u32,
    format: u32,
    is_64kb_d: bool,
    bit59: bool,
}

#[derive(Debug, Clone)]
pub struct D3d12ShapeInfo {
    /// Pure deterministic D3D12 `GetCopyableFootprints` spec (cross-checked fail-closed against live GPU).
    pub linear: pc_v2_layout::PcLinearFootprints,
    pub alloc_size: u64,
    pub alloc_align: u64,
    /// Pure adapter-independent PC Native v2 64 KiB sparse disk layout (`Some` iff `is_64kb_d`).
    pub sparse_disk: Option<pc_v2_layout::PcV2SparseDiskLayout>,
    /// Live adapter `GetResourceTiling` (1-slice query for arrays per D3D12 Tier 2/3 id=597).
    /// Governs ONLY VRAM residency — NEVER feeds back into `sparse_disk`!
    pub live_tiling: Option<pc_v2_layout::LiveGpuTiling>,
    /// Live-vs-canonical compatibility report (`Some` iff `is_64kb_d`).
    pub live_compat: Option<pc_v2_layout::LiveGpuCompatReport>,
    /// Diagnostic flag: disk tail pages > live GPU packed_tiles (purely observational, never alters disk).
    pub packed_exceeds_live_tiles: bool,
}

pub fn query_d3d12_shape_info(
    device: &ID3D12Device,
    dim: Dimension,
    width: u32,
    height: u32,
    depth_or_array: u32,
    mips: u32,
    format: u32,
    is_64kb_d: bool,
) -> Result<D3d12ShapeInfo> {
    // 1. Pure adapter-independent PC D3D12 linear footprint spec (ZERO GPU input).
    let linear = pc_v2_layout::compute_pc_copyable_footprints(
        to_pc_dim(dim),
        width,
        height,
        depth_or_array,
        mips,
        format,
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "pure PC copyable footprint rejected ({dim:?} {width}x{height}x{depth_or_array} m={mips} fmt={format}): {e}"
        )
    })?;

    // 2. Cross-check live D3D12 GetCopyableFootprints against pure spec (fail-closed on any mismatch).
    let total_subs = linear.subs.len();
    let desc_unk = make_d3d12_desc(dim, width, height, depth_or_array, mips, format, false);
    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); total_subs];
    let mut nrows = vec![0u32; total_subs];
    let mut rsz = vec![0u64; total_subs];
    let mut live_total_bytes = 0u64;
    unsafe {
        device.GetCopyableFootprints(
            &desc_unk,
            0,
            total_subs as u32,
            0,
            Some(fps.as_mut_ptr()),
            Some(nrows.as_mut_ptr()),
            Some(rsz.as_mut_ptr()),
            Some(&mut live_total_bytes),
        );
    }
    let live_offsets: Vec<u64> = fps.iter().map(|f| f.Offset).collect();
    let live_row_pitches: Vec<u32> = fps.iter().map(|f| f.Footprint.RowPitch).collect();
    pc_v2_layout::validate_live_copyable_footprints(
        &linear,
        &live_offsets,
        &live_row_pitches,
        &nrows,
        &rsz,
        live_total_bytes,
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "live D3D12 GetCopyableFootprints disagreed with pure PC spec ({dim:?} {width}x{height}x{depth_or_array} m={mips} fmt={format}): {e}"
        )
    })?;

    // VRAM allocation info (strictly observational / VRAM pool sizing; NEVER written into `.ttpf`).
    let alloc = unsafe { device.GetResourceAllocationInfo(0, std::slice::from_ref(&desc_unk)) };

    let mut sparse_disk = None;
    let mut live_tiling = None;
    let mut live_compat = None;
    let mut packed_exceeds_live_tiles = false;

    if is_64kb_d {
        // 3. Pure adapter-independent PC v2 sparse disk layout (ZERO GPU input, NO silent clamping).
        let desc_pod = PcTexDesc {
            dimension: to_pc_dim(dim),
            width,
            height,
            depth_or_array,
            mips,
            format,
            samples: 1,
        };
        let shape_lo = ((mips as u64) & 0xF) << 28; // m0 = mips, m1 = 0 for shape-level canonical check
        let disk = pc_v2_layout::compute_pc_v2_sparse_disk_layout(&desc_pod, shape_lo).map_err(|e| {
            anyhow::anyhow!(
                "pure PC v2 sparse disk layout rejected ({dim:?} {width}x{height}x{depth_or_array} m={mips} fmt={format}): {e}"
            )
        })?;

        // 4. Query live adapter GetResourceTiling (1-slice query for arrays per D3D12 Tier 2/3 id=597).
        //    ONLY governs VRAM residency; NEVER feeds back into `disk`!
        let q_depth_or_arr = if dim == Dimension::Tex3d {
            depth_or_array.max(1)
        } else {
            1
        };
        let m_cnt = mips.max(1) as usize;
        let desc_res = make_d3d12_desc(dim, width, height, q_depth_or_arr, mips, format, true);
        let mut res_opt: Option<ID3D12Resource> = None;
        let hr = unsafe {
            device.CreateReservedResource(&desc_res, D3D12_RESOURCE_STATE_COMMON, None, &mut res_opt)
        };
        let mut live = pc_v2_layout::LiveGpuTiling {
            reserved_ok: false,
            num_tiles_total: 0,
            num_std_mips: 0,
            num_packed_mips: 0,
            packed_tiles: 0,
            start_tile_packed: 0,
            tile_w: 0,
            tile_h: 0,
            tile_d: 0,
            std_w_tiles: Vec::new(),
            std_h_tiles: Vec::new(),
            std_d_tiles: Vec::new(),
            std_start_tile: Vec::new(),
        };
        if hr.is_ok() {
            if let Some(res) = res_opt {
                let mut num_tiles_total = 0u32;
                let mut packed = D3D12_PACKED_MIP_INFO::default();
                let mut tshape = D3D12_TILE_SHAPE::default();
                let mut num_subs_t = m_cnt as u32;
                let mut sub_tilings = vec![D3D12_SUBRESOURCE_TILING::default(); m_cnt];
                unsafe {
                    device.GetResourceTiling(
                        &res,
                        Some(&mut num_tiles_total),
                        Some(&mut packed),
                        Some(&mut tshape),
                        Some(&mut num_subs_t),
                        0,
                        sub_tilings.as_mut_ptr(),
                    );
                }
                live.reserved_ok = true;
                live.num_tiles_total = num_tiles_total;
                live.num_std_mips = packed.NumStandardMips as u32;
                live.num_packed_mips = packed.NumPackedMips as u32;
                live.packed_tiles = packed.NumTilesForPackedMips;
                live.start_tile_packed = packed.StartTileIndexInOverallResource;
                live.tile_w = tshape.WidthInTexels;
                live.tile_h = tshape.HeightInTexels;
                live.tile_d = tshape.DepthInTexels;

                let raw_nstd = (packed.NumStandardMips as usize).min(m_cnt);
                for st in &sub_tilings[..raw_nstd] {
                    live.std_w_tiles.push(st.WidthInTiles);
                    live.std_h_tiles.push(st.HeightInTiles as u32);
                    live.std_d_tiles.push(st.DepthInTiles as u32);
                    live.std_start_tile.push(st.StartTileIndexInOverallResource);
                }
            }
        }

        // Fail-closed cross-check: live tile_shape and common std mip grids MUST match D3D12 spec.
        let compat = pc_v2_layout::validate_live_gpu_compat(&disk, &live).map_err(|e| {
            anyhow::anyhow!(
                "live GPU tiling failed compatibility check ({dim:?} {width}x{height}x{depth_or_array} m={mips} fmt={format}): {e}"
            )
        })?;
        packed_exceeds_live_tiles = disk.canon_num_packed > 0
            && live.num_packed_mips > 0
            && disk.pc_packed_pages_64k > live.packed_tiles;

        sparse_disk = Some(disk);
        live_tiling = Some(live);
        live_compat = Some(compat);
    }

    Ok(D3d12ShapeInfo {
        linear,
        alloc_size: alloc.SizeInBytes,
        alloc_align: alloc.Alignment,
        sparse_disk,
        live_tiling,
        live_compat,
        packed_exceeds_live_tiles,
    })
}

fn run_audit_all(
    src_root: &Path,
    out_dir: &Path,
    tag: &str,
    warp: bool,
    d3d12_debug: bool,
) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let dev_info = create_d3d12_device(warp, d3d12_debug, false)?;
    let device = dev_info.device;
    let adapter_name = dev_info.adapter_name;
    println!(
        "R2-09 AUDIT-ALL adapter='{}' (ven={:#06x} dev={:#06x} software={}) warp={warp} debug_req={} debug_active={} info_queue_verified={}",
        adapter_name,
        dev_info.vendor_id,
        dev_info.device_id,
        dev_info.is_software,
        dev_info.debug_requested,
        dev_info.debug_active,
        dev_info.info_queue_verified
    );

    let bc_tables = bcpack::Tables::builtin()?;
    let files = collect_ttpf_files(src_root)?;
    println!("Found {} .ttpf files under {}", files.len(), src_root.display());
    anyhow::ensure!(files.len() == 57, "expected 57 .ttpf files, found {}", files.len());

    struct PackRec {
        rel: String,
        src_disk_bytes: u64,
        src_uncomp_total: u64,
        etpf_hdr_bytes: u64,
        tex_count: usize,
        n_64kb: usize,
        n_4kb_b0: usize,
        n_4kb_b59: usize,
        n_arrays: usize,
        n_3d: usize,
        n_1d: usize,
        xbox_tex_bytes: u64,
        pc_v2_tex_bytes: u64,
        pc_v2_uncomp_total: u64,
        max_etpf_off_4k: u64,
    }

    let mut shape_cache: FxHashMap<ShapeKey, D3d12ShapeInfo> = FxHashMap::default();
    let mut shape_counts: FxHashMap<ShapeKey, usize> = FxHashMap::default();
    let mut shape_xbox_sample: FxHashMap<ShapeKey, (u32, u32, u32, u64)> = FxHashMap::default(); // (num_std, slice_tiles, total_tiles, xbox_size)

    let mut fmt_hist: BTreeMap<u32, usize> = BTreeMap::new();
    let mut dim_hist: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut bit59_pc_level_sizes: BTreeMap<usize, usize> = BTreeMap::new();
    let mut bit59_missing_from_xbox_lut: BTreeMap<usize, usize> = BTreeMap::new();
    let mut bit59_pc_gt_xbox_cnt = 0usize;
    let mut bit59_xbox_total_bytes = 0u64;
    let mut bit59_pc_total_bytes = 0u64;

    let mut total_textures = 0usize;
    let mut total_64kb = 0usize;
    let mut total_4kb_b0 = 0usize;
    let mut total_4kb_b59 = 0usize;
    let mut total_arrays = 0usize;
    let mut total_64kb_arrays = 0usize;
    let mut total_narrow_mip_tex = 0usize;
    let mut total_narrow_mips = 0usize;
    let mut total_non_block_aligned = 0usize;
    let mut total_reserved_fail = 0usize;
    let mut total_packed_exceeds_d3d = 0usize;
    let mut total_std_exceeds_d3d = 0usize;

    // Boundary violation counters (zero silent overflow!)
    let mut viol_slots_ge7 = 0usize;
    let mut viol_w_gt255 = 0usize;
    let mut viol_h_gt255 = 0usize;
    let mut viol_packed_t_gt255 = 0usize;
    let mut viol_start_gt4095 = 0usize;
    let mut viol_mipt_gt4095 = 0usize;
    let mut viol_tps_gt4095 = 0usize;
    let mut viol_tot_gt65535 = 0usize;
    let mut viol_etpf_21bit_packs = 0usize;
    let mut max_w = 0u32;
    let mut max_h = 0u32;
    let mut max_arr = 0u32;
    let mut max_mips = 0u32;
    let mut max_slots_needed = 0u32;
    let mut max_w_tiles_all = 0u32;
    let mut max_h_tiles_all = 0u32;
    let mut max_packed_tiles_all = 0u32;
    let mut max_start_tile_all = 0u32;
    let mut max_tps_all = 0u32;
    let mut max_total_tiles_all = 0u32;

    // Xbox vs D3D12 tiling differences (num_std, packed_tiles, slice_tiles)
    let mut diff_num_std_shapes = 0usize;
    let mut diff_num_std_tex = 0usize;
    let mut diff_slice_tiles_shapes = 0usize;
    let mut diff_slice_tiles_tex = 0usize;
    let mut diff_m1_gt_d3d_std = 0usize;
    let mut diff_m1_gt_d3d_std_examples: Vec<String> = Vec::new();
    let mut slots_ge7_examples: Vec<String> = Vec::new();

    let mut packs: Vec<PackRec> = Vec::with_capacity(files.len());
    let mut grand_src_disk = 0u64;
    let mut grand_src_uncomp = 0u64;
    let mut grand_xbox_tex = 0u64;
    let mut grand_pc_v2_tex = 0u64;
    let mut grand_pc_v2_uncomp = 0u64;
    let mut max_pc_v2_pack: (u64, String) = (0, String::new());

    for (rel, path) in &files {
        let (file_len, uncomp_total, chunks, etpf_hdr, textures) =
            parse_rds5_header_and_etpf(path, &bc_tables)?;
        let c0_uncomp_len = chunks[0].uncomp_len as u64;
        // Reserve 4 KiB-aligned header size (incl. optional 256B G6T2 footer)
        let v2_hdr_len = ((etpf_hdr.len() as u64 + 256 + 4095) & !4095).max(c0_uncomp_len);

        let mut p_64kb = 0usize;
        let mut p_4kb_b0 = 0usize;
        let mut p_4kb_b59 = 0usize;
        let mut p_arr = 0usize;
        let mut p_3d = 0usize;
        let mut p_1d = 0usize;
        let mut p_xbox_bytes = 0u64;
        let mut p_pc_v2_bytes = 0u64;
        let mut cur_v2_off = v2_hdr_len;
        let mut max_off_4k = 0u64;

        for etex in &textures {
            total_textures += 1;
            *fmt_hist.entry(etex.desc.format).or_insert(0) += 1;
            let dim_str = match etex.desc.dimension {
                Dimension::Tex1d => {
                    p_1d += 1;
                    "1D"
                }
                Dimension::Tex2d => "2D",
                Dimension::Tex3d => {
                    p_3d += 1;
                    "3D"
                }
            };
            *dim_hist.entry(dim_str).or_insert(0) += 1;
            max_w = max_w.max(etex.desc.width);
            max_h = max_h.max(etex.desc.height);
            max_arr = max_arr.max(etex.desc.depth_or_array);
            max_mips = max_mips.max(etex.desc.mips);

            let slices = if etex.desc.dimension == Dimension::Tex3d {
                1
            } else {
                etex.desc.depth_or_array
            };
            if slices > 1 {
                p_arr += 1;
                total_arrays += 1;
                if etex.is_64kb_d {
                    total_64kb_arrays += 1;
                }
            }
            if let Some(fi) = addrlib::format(etex.desc.format) {
                if fi.block > 1
                    && etex.desc.dimension != Dimension::Tex1d
                    && ((etex.desc.width & 3) != 0 || (etex.desc.height & 3) != 0)
                {
                    total_non_block_aligned += 1;
                }
                let mut has_narrow = false;
                for m in 0..etex.desc.mips {
                    let mw = (etex.desc.width >> m).max(1).div_ceil(fi.block);
                    if mw * fi.bytes < 256 {
                        has_narrow = true;
                        total_narrow_mips += 1;
                    }
                }
                if has_narrow {
                    total_narrow_mip_tex += 1;
                }
            }

            let skey = ShapeKey {
                dim: match etex.desc.dimension {
                    Dimension::Tex1d => 1,
                    Dimension::Tex2d => 2,
                    Dimension::Tex3d => 3,
                },
                width: etex.desc.width,
                height: etex.desc.height,
                depth_or_array: etex.desc.depth_or_array,
                mips: etex.desc.mips,
                format: etex.desc.format,
                is_64kb_d: etex.is_64kb_d,
                bit59: etex.bit59 && etex.has_lut,
            };
            *shape_counts.entry(skey).or_insert(0) += 1;

            if !shape_cache.contains_key(&skey) {
                let queried = query_d3d12_shape_info(
                    &device,
                    etex.desc.dimension,
                    etex.desc.width,
                    etex.desc.height,
                    etex.desc.depth_or_array,
                    etex.desc.mips,
                    etex.desc.format,
                    etex.is_64kb_d,
                )?;
                shape_cache.insert(skey, queried);
            }
            let sinfo = &shape_cache[&skey];

            if etex.is_64kb_d {
                let p0 = &etex.xbox_tex.planes[0].layout;
                let xb_std = p0.first_tail_mip.min(etex.desc.mips);
                let xb_st = if etex.desc.dimension == Dimension::Tex3d {
                    p0.size.div_ceil(65536) as u32
                } else {
                    p0.slice_size.div_ceil(65536) as u32
                };
                shape_xbox_sample
                    .entry(skey)
                    .or_insert((xb_std, xb_st, xb_st * slices, etex.xbox_tex.size));
            } else {
                shape_xbox_sample
                    .entry(skey)
                    .or_insert((0, 0, 0, etex.xbox_tex.size));
            }

            // Compute Xbox span vs adapter-independent PC Native v2 span (fail-closed on EVERY texture!)
            let (xbox_span, pc_v2_span, align_v2) = if etex.is_64kb_d {
                p_64kb += 1;
                total_64kb += 1;
                let disk = sinfo
                    .sparse_disk
                    .as_ref()
                    .context("missing pure PC v2 sparse disk layout")?;
                let live = sinfo
                    .live_tiling
                    .as_ref()
                    .context("missing live GPU tiling")?;
                if !live.reserved_ok {
                    total_reserved_fail += 1;
                }
                if sinfo.packed_exceeds_live_tiles {
                    total_packed_exceeds_d3d += 1;
                }
                if disk.std_mip_exceeds_tile_grid {
                    total_std_exceeds_d3d += 1;
                }
                if disk.slots_needed >= 7 {
                    viol_slots_ge7 += 1;
                    if slots_ge7_examples.len() < 10 {
                        slots_ge7_examples.push(format!(
                            "{rel} tex[{}] {}x{}x{} m={} fmt={} canon_std={} canon_packed={} slots={}",
                            etex.index, etex.desc.width, etex.desc.height, etex.desc.depth_or_array,
                            etex.desc.mips, etex.desc.format, disk.canon_num_std, disk.canon_num_packed, disk.slots_needed
                        ));
                    }
                }
                if disk.max_w_tiles > 255 { viol_w_gt255 += 1; }
                if disk.max_h_tiles > 255 { viol_h_gt255 += 1; }
                if disk.pc_packed_pages_64k > 255 { viol_packed_t_gt255 += 1; }
                if disk.max_start_tile > 4095 { viol_start_gt4095 += 1; }
                if disk.max_mip_pages > 4095 { viol_mipt_gt4095 += 1; }
                if disk.pc_slice_pages_64k > 4095 { viol_tps_gt4095 += 1; }
                if disk.pc_total_pages_64k > 65535 { viol_tot_gt65535 += 1; }
                // Validate per-texture ETPF m0/m1 and level-entry disk coverage fail-closed!
                if let Err(e) =
                    pc_v2_layout::compute_pc_v2_sparse_disk_layout(&to_pc_desc(&etex.desc), etex.lo)
                {
                    if etex.m1 > disk.canon_num_std {
                        diff_m1_gt_d3d_std += 1;
                        if diff_m1_gt_d3d_std_examples.len() < 10 {
                            diff_m1_gt_d3d_std_examples.push(format!(
                                "{rel} tex[{}] {}x{}x{} m0={} m1={} fmt={} canon_std={} live_std={} xb_std={} err={e}",
                                etex.index, etex.desc.width, etex.desc.height, etex.desc.depth_or_array,
                                etex.m0, etex.m1, etex.desc.format, disk.canon_num_std, live.num_std_mips,
                                etex.xbox_tex.planes[0].layout.first_tail_mip
                            ));
                        }
                    } else {
                        bail!("{rel} tex[{}] sparse disk layout rejected: {e}", etex.index);
                    }
                }

                max_slots_needed = max_slots_needed.max(disk.slots_needed);
                max_w_tiles_all = max_w_tiles_all.max(disk.max_w_tiles);
                max_h_tiles_all = max_h_tiles_all.max(disk.max_h_tiles);
                max_packed_tiles_all = max_packed_tiles_all.max(disk.pc_packed_pages_64k);
                max_start_tile_all = max_start_tile_all.max(disk.max_start_tile);
                max_tps_all = max_tps_all.max(disk.pc_slice_pages_64k);
                max_total_tiles_all = max_total_tiles_all.max(disk.pc_total_pages_64k);

                (etex.xbox_tex.size, disk.total_bytes as u64, 4096u64)
            } else if let Some(levels) = compute_4kb_packed_levels(etex)? {
                p_4kb_b59 += 1;
                total_4kb_b59 += 1;
                let xb_sum: u64 = levels.iter().map(|l| l.disk_len as u64).sum();
                let mut pc_sum = 0u64;
                for lv in &levels {
                    let sh_fp = pc_v2_layout::compute_pc_copyable_footprints(
                        to_pc_dim(lv.desc.dimension),
                        lv.desc.width,
                        lv.desc.height,
                        lv.desc.depth_or_array,
                        lv.desc.mips,
                        lv.desc.format,
                    )
                    .map_err(|e| anyhow::anyhow!("bit59 shifted pure footprint rejected: {e}"))?;
                    let sh_desc = make_d3d12_desc(
                        lv.desc.dimension,
                        lv.desc.width,
                        lv.desc.height,
                        lv.desc.depth_or_array,
                        lv.desc.mips,
                        lv.desc.format,
                        false,
                    );
                    let sh_subs = sh_fp.subs.len() as u32;
                    let mut sh_tot = 0u64;
                    unsafe {
                        device.GetCopyableFootprints(&sh_desc, 0, sh_subs, 0, None, None, None, Some(&mut sh_tot));
                    }
                    anyhow::ensure!(
                        sh_tot == sh_fp.total_bytes,
                        "bit59 live GetCopyableFootprints ({sh_tot}) != pure PC spec ({})",
                        sh_fp.total_bytes
                    );
                    let lv_pc = pc_v2_layout::align_pc_v2_4kb_span(sh_fp.total_bytes);
                    *bit59_pc_level_sizes.entry(lv_pc).or_insert(0) += 1;
                    if !TTPF_4KB_LEVEL_SIZE_LUT.contains(&lv_pc) {
                        *bit59_missing_from_xbox_lut.entry(lv_pc).or_insert(0) += 1;
                    }
                    if lv_pc > lv.disk_len {
                        bit59_pc_gt_xbox_cnt += 1;
                    }
                    pc_sum += lv_pc as u64;
                }
                bit59_xbox_total_bytes += xb_sum;
                bit59_pc_total_bytes += pc_sum;
                (xb_sum, pc_sum, 4096u64)
            } else {
                p_4kb_b0 += 1;
                total_4kb_b0 += 1;
                let pc_sz = pc_v2_layout::align_pc_v2_4kb_span(sinfo.linear.total_bytes) as u64;
                (etex.xbox_tex.size, pc_sz, 4096u64)
            };

            cur_v2_off = (cur_v2_off + align_v2 - 1) & !(align_v2 - 1);
            max_off_4k = max_off_4k.max(cur_v2_off / 4096);
            cur_v2_off += pc_v2_span;
            p_xbox_bytes += xbox_span;
            p_pc_v2_bytes += pc_v2_span;
        }

        if max_off_4k > 0x001F_FFFF {
            viol_etpf_21bit_packs += 1;
        }
        if cur_v2_off > max_pc_v2_pack.0 {
            max_pc_v2_pack = (cur_v2_off, rel.clone());
        }
        grand_src_disk += file_len;
        grand_src_uncomp += uncomp_total;
        grand_xbox_tex += p_xbox_bytes;
        grand_pc_v2_tex += p_pc_v2_bytes;
        grand_pc_v2_uncomp += cur_v2_off;

        packs.push(PackRec {
            rel: rel.clone(),
            src_disk_bytes: file_len,
            src_uncomp_total: uncomp_total,
            etpf_hdr_bytes: v2_hdr_len,
            tex_count: textures.len(),
            n_64kb: p_64kb,
            n_4kb_b0: p_4kb_b0,
            n_4kb_b59: p_4kb_b59,
            n_arrays: p_arr,
            n_3d: p_3d,
            n_1d: p_1d,
            xbox_tex_bytes: p_xbox_bytes,
            pc_v2_tex_bytes: p_pc_v2_bytes,
            pc_v2_uncomp_total: cur_v2_off,
            max_etpf_off_4k: max_off_4k,
        });
    }

    // Write deduplicated shapes TSV & count Xbox vs Canonical PC v2 & Live D3D12 diffs
    let mut raw_ne_canon_shapes = 0usize;
    let mut raw_ne_canon_tex = 0usize;
    let mut live_lt_canon_shapes = 0usize;
    let mut live_lt_canon_tex = 0usize;
    let mut live_lt_canon_single_tex = 0usize;
    let mut live_lt_canon_array_tex = 0usize;
    let mut live_eq_canon_shapes = 0usize;
    let mut live_eq_canon_tex = 0usize;
    let mut live_gt_canon_shapes = 0usize;
    let mut live_gt_canon_tex = 0usize;
    let shapes_path = out_dir.join(format!("audit_shapes_{tag}.tsv"));
    let mut sf = File::create(&shapes_path)?;
    writeln!(
        sf,
        "dim\tw\th\td_or_arr\tmips\tfmt\tis_64kb\tbit59\tcount\tcopyable_bytes\talloc_size\talloc_align\treserved_ok\traw_d3d_tiles\traw_d3d_std\traw_d3d_packed\traw_d3d_packed_t\ttile_w\ttile_h\ttile_d\tcanon_std\tcanon_packed\traw_eq_canon\tpc_packed_bytes\tpc_packed_t\tpc_slice_t\tpc_total_t\tpacked_gt_d3d\tstd_gt_d3d\txb_std\txb_slice_t\txb_size\tslots_needed\tmax_wt\tmax_ht\tmax_start_t"
    )?;
    let mut sorted_keys: Vec<ShapeKey> = shape_cache.keys().copied().collect();
    sorted_keys.sort();
    for sk in &sorted_keys {
        let si = &shape_cache[sk];
        let cnt = shape_counts[sk];
        let (xb_std, xb_st, _xb_tot, xb_sz) = shape_xbox_sample[sk];
        if let (Some(disk), Some(live), Some(compat)) =
            (si.sparse_disk.as_ref(), si.live_tiling.as_ref(), si.live_compat.as_ref())
        {
            if !compat.raw_d3d_matches_canon {
                raw_ne_canon_shapes += 1;
                raw_ne_canon_tex += cnt;
            }
            match compat.relation {
                pc_v2_layout::LiveVsCanonRelation::LiveLtCanon => {
                    live_lt_canon_shapes += 1;
                    live_lt_canon_tex += cnt;
                    if disk.slices > 1 {
                        live_lt_canon_array_tex += cnt;
                    } else {
                        live_lt_canon_single_tex += cnt;
                    }
                }
                pc_v2_layout::LiveVsCanonRelation::LiveEqCanon => {
                    live_eq_canon_shapes += 1;
                    live_eq_canon_tex += cnt;
                }
                pc_v2_layout::LiveVsCanonRelation::LiveGtCanon => {
                    live_gt_canon_shapes += 1;
                    live_gt_canon_tex += cnt;
                }
            }
            if disk.canon_num_std != xb_std {
                diff_num_std_shapes += 1;
                diff_num_std_tex += cnt;
            }
            if disk.pc_slice_pages_64k != xb_st {
                diff_slice_tiles_shapes += 1;
                diff_slice_tiles_tex += cnt;
            }
            writeln!(
                sf,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                sk.dim, sk.width, sk.height, sk.depth_or_array, sk.mips, sk.format,
                u8::from(sk.is_64kb_d), u8::from(sk.bit59), cnt,
                si.linear.total_bytes, si.alloc_size, si.alloc_align, u8::from(live.reserved_ok),
                live.num_tiles_total, live.num_std_mips, live.num_packed_mips, live.packed_tiles,
                disk.tile_shape.0, disk.tile_shape.1, disk.tile_shape.2,
                disk.canon_num_std, disk.canon_num_packed, u8::from(compat.raw_d3d_matches_canon),
                disk.pc_packed_linear_bytes, disk.pc_packed_pages_64k, disk.pc_slice_pages_64k, disk.pc_total_pages_64k,
                u8::from(si.packed_exceeds_live_tiles), u8::from(disk.std_mip_exceeds_tile_grid),
                xb_std, xb_st, xb_sz, disk.slots_needed, disk.max_w_tiles, disk.max_h_tiles, disk.max_start_tile
            )?;
        } else {
            writeln!(
                sf,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t{}\t{}\t{}\t0\t0\t0\t0",
                sk.dim, sk.width, sk.height, sk.depth_or_array, sk.mips, sk.format,
                u8::from(sk.is_64kb_d), u8::from(sk.bit59), cnt,
                si.linear.total_bytes, si.alloc_size, si.alloc_align,
                xb_std, xb_st, xb_sz
            )?;
        }
    }

    // Write per-pack TSV
    let packs_path = out_dir.join(format!("audit_packs_{tag}.tsv"));
    let mut pf = File::create(&packs_path)?;
    writeln!(
        pf,
        "pack\tsrc_disk_bytes\tsrc_uncomp_total\tv2_hdr_bytes\ttex_count\tn_64kb\tn_4kb_b0\tn_4kb_b59\tn_arrays\tn_3d\tn_1d\txbox_tex_bytes\tpc_v2_tex_bytes\tpc_v2_uncomp_total\tdelta_bytes\tmax_etpf_off_4k\tetpf_21bit_ok"
    )?;
    for p in &packs {
        let delta = p.pc_v2_uncomp_total as i128 - p.src_uncomp_total as i128;
        writeln!(
            pf,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            p.rel, p.src_disk_bytes, p.src_uncomp_total, p.etpf_hdr_bytes, p.tex_count,
            p.n_64kb, p.n_4kb_b0, p.n_4kb_b59, p.n_arrays, p.n_3d, p.n_1d,
            p.xbox_tex_bytes, p.pc_v2_tex_bytes, p.pc_v2_uncomp_total, delta,
            p.max_etpf_off_4k, u8::from(p.max_etpf_off_4k <= 0x001F_FFFF)
        )?;
    }

    let iq_drain = drain_info_queue_errors(&device, d3d12_debug)?;
    let dbg_errs = iq_drain.errors;

    // Build human-readable summary
    let mut sum = String::new();
    use std::fmt::Write as _;
    writeln!(sum, "=== R2-09 FULL 57-PACK REAL D3D12 AUDIT ({tag}) ===")?;
    writeln!(
        sum,
        "Adapter: '{}' (ven={:#06x}, dev={:#06x}, software={}, warp={warp}, debug_req={}, debug_active={}, info_queue_verified={}, iq_stored={}, iq_discarded={}, debug_errors={})",
        adapter_name,
        dev_info.vendor_id,
        dev_info.device_id,
        dev_info.is_software,
        dev_info.debug_requested,
        dev_info.debug_active,
        dev_info.info_queue_verified,
        iq_drain.total_stored,
        iq_drain.discarded,
        dbg_errs.len()
    )?;
    writeln!(sum, "Packs audited: {} | Total textures: {} | Unique shapes: {}", packs.len(), total_textures, shape_cache.len())?;
    writeln!(sum, "Class breakdown: 64KB_sparse={total_64kb} (arrays={total_64kb_arrays}), 4KB_bit59_0={total_4kb_b0}, 4KB_bit59_1={total_4kb_b59}, total_arrays={total_arrays}")?;
    writeln!(sum, "Dimensions: {:?}", dim_hist)?;
    writeln!(sum, "DXGI formats ({} distinct): {:?}", fmt_hist.len(), fmt_hist)?;
    writeln!(sum, "Narrow mips (<256B/row): {total_narrow_mip_tex} textures ({total_narrow_mips} subresources) | Non-4px-aligned BC: {total_non_block_aligned}")?;
    writeln!(sum, "Max shape bounds: max_w={max_w}, max_h={max_h}, max_arr={max_arr}, max_mips={max_mips}")?;
    writeln!(sum, "Uncompressed totals:")?;
    writeln!(sum, "  Source 57 disk:      {} B ({:.3} GiB)", grand_src_disk, grand_src_disk as f64 / (1024.0 * 1024.0 * 1024.0))?;
    writeln!(sum, "  Source 57 uncomp:    {} B ({:.3} GiB)", grand_src_uncomp, grand_src_uncomp as f64 / (1024.0 * 1024.0 * 1024.0))?;
    writeln!(sum, "  Xbox addrlib sum:    {} B ({:.3} GiB)", grand_xbox_tex, grand_xbox_tex as f64 / (1024.0 * 1024.0 * 1024.0))?;
    writeln!(sum, "  PC Native v2 sum:    {} B ({:.3} GiB)  (delta vs Xbox tex: {:+} B / {:+.3} MiB)",
        grand_pc_v2_tex, grand_pc_v2_tex as f64 / (1024.0 * 1024.0 * 1024.0),
        grand_pc_v2_tex as i128 - grand_xbox_tex as i128,
        (grand_pc_v2_tex as f64 - grand_xbox_tex as f64) / (1024.0 * 1024.0))?;
    writeln!(sum, "  PC Native v2 total:  {} B ({:.3} GiB)  (delta vs src uncomp: {:+} B / {:+.3} MiB)",
        grand_pc_v2_uncomp, grand_pc_v2_uncomp as f64 / (1024.0 * 1024.0 * 1024.0),
        grand_pc_v2_uncomp as i128 - grand_src_uncomp as i128,
        (grand_pc_v2_uncomp as f64 - grand_src_uncomp as f64) / (1024.0 * 1024.0))?;
    writeln!(sum, "  Largest PC v2 pack:  {} -> {} B ({:.3} GiB, ETPF 21-bit limit = 8.000 GiB)",
        max_pc_v2_pack.1, max_pc_v2_pack.0, max_pc_v2_pack.0 as f64 / (1024.0 * 1024.0 * 1024.0))?;
    writeln!(sum, "D3D12 ReservedResource & Tiling Audit (64KB sparse = {total_64kb}):")?;
    writeln!(sum, "  Disk layout source:                               PURE pc_v2_layout (0 live GPU feedback)")?;
    writeln!(sum, "  CreateReservedResource failures (1-slice query):  {total_reserved_fail}")?;
    writeln!(sum, "  Live GetResourceTiling != Canonical D3D12 64KB:   {raw_ne_canon_shapes} shapes ({raw_ne_canon_tex} textures)")?;
    writeln!(sum, "    - live_std <  canon_std (hw tail +extra mips):  {live_lt_canon_shapes} shapes ({live_lt_canon_tex} tex: single={live_lt_canon_single_tex}, array={live_lt_canon_array_tex})")?;
    writeln!(sum, "    - live_std == canon_std:                        {live_eq_canon_shapes} shapes ({live_eq_canon_tex} tex)")?;
    writeln!(sum, "    - live_std >  canon_std (e.g. WARP packed=0):   {live_gt_canon_shapes} shapes ({live_gt_canon_tex} tex)")?;
    writeln!(sum, "  Disk packed pages > Live GPU packed_tiles (obs):  {total_packed_exceeds_d3d}")?;
    writeln!(sum, "  Disk std mip linear > Spec tile grid (obs):       {total_std_exceeds_d3d}")?;
    writeln!(sum, "  Xbox vs Canonical PC v2 num_std_mips differs:     {diff_num_std_shapes} shapes ({diff_num_std_tex} textures)")?;
    writeln!(sum, "  Xbox vs Canonical PC v2 slice_tiles differs:      {diff_slice_tiles_shapes} shapes ({diff_slice_tiles_tex} textures)")?;
    writeln!(sum, "  ETPF m1 > Canonical PC v2 num_std_mips:           {diff_m1_gt_d3d_std} textures")?;
    for ex in &diff_m1_gt_d3d_std_examples {
        writeln!(sum, "    m1>std EX: {ex}")?;
    }
    writeln!(sum, "Hard Boundary Checks (0x003441f0 32B SparseTilingInfo + 0x051fbc35/3f u16 4KiB + ETPF 21-bit):")?;
    writeln!(sum, "  slots_needed >= 7 (int3 at 0x051fbd71): {viol_slots_ge7}  (max={max_slots_needed})")?;
    for ex in &slots_ge7_examples {
        writeln!(sum, "    slots>=7 EX: {ex}")?;
    }
    writeln!(sum, "  w_tiles > 255 (u8):                     {viol_w_gt255}  (max={max_w_tiles_all})")?;
    writeln!(sum, "  h_tiles > 255 (u8):                     {viol_h_gt255}  (max={max_h_tiles_all})")?;
    writeln!(sum, "  packed_tiles > 255 (u8):                {viol_packed_t_gt255}  (max={max_packed_tiles_all})")?;
    writeln!(sum, "  start_tile > 4095 (u16 <<4 at +0x18):   {viol_start_gt4095}  (max={max_start_tile_all})")?;
    writeln!(sum, "  mip_tiles > 4095 (u16 <<4 at +0x20):    {viol_mipt_gt4095}")?;
    writeln!(sum, "  slice_tiles > 4095 (u16 <<4 at +0x2a):  {viol_tps_gt4095}  (max={max_tps_all})")?;
    writeln!(sum, "  total_tiles > 65535 (u16 at +0x16):     {viol_tot_gt65535}  (max={max_total_tiles_all})")?;
    writeln!(sum, "  ETPF 21-bit 4KiB offset overflow packs: {viol_etpf_21bit_packs} / 57")?;
    writeln!(sum, "bit59=1 Packed 4KB Multi-LOD Cubemap Audit ({total_4kb_b59} textures):")?;
    writeln!(sum, "  Xbox total={bit59_xbox_total_bytes} B, PC v2 total={bit59_pc_total_bytes} B, levels where pc>xbox={bit59_pc_gt_xbox_cnt}")?;
    writeln!(sum, "  Distinct PC v2 level sizes ({}): {:?}", bit59_pc_level_sizes.len(), bit59_pc_level_sizes)?;
    writeln!(sum, "  PC level sizes NOT in Xbox 0x065352f0 LUT ({}): {:?}", bit59_missing_from_xbox_lut.len(), bit59_missing_from_xbox_lut)?;
    if !dbg_errs.is_empty() {
        writeln!(sum, "D3D12 DEBUG ERRORS ({}):", dbg_errs.len())?;
        for e in dbg_errs.iter().take(20) {
            writeln!(sum, "  {e}")?;
        }
    }

    let sum_path = out_dir.join(format!("audit_summary_{tag}.txt"));
    std::fs::write(&sum_path, &sum)?;
    print!("{sum}");
    anyhow::ensure!(dbg_errs.is_empty(), "D3D12 Debug errors during audit-all: {}", dbg_errs.len());
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::AuditAll {
            src_root,
            out_dir,
            tag,
            warp,
            d3d12_debug,
        } => run_audit_all(&src_root, &out_dir, &tag, warp, d3d12_debug),
        Cmd::SampleV2 {
            src_root,
            legacy_assets_root,
            out_dir,
            tag,
            warp,
            d3d12_debug,
            gbv,
            reuse_cooked,
        } => v2_sample::run_sample_v2(
            &src_root,
            &legacy_assets_root,
            &out_dir,
            &tag,
            warp,
            d3d12_debug,
            gbv,
            reuse_cooked,
        ),
    }
}
