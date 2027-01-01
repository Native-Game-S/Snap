//! Explicit non-default offline PC Native v2 (`.ttpf` `ETPF[7]=0x52` + `G6T2 v2`)
//! single-pack cooker and independent read-back verifier.
//!
//! Architecture & safety invariants:
//! - Uses `crate::pc_v2_layout` as the SOLE layout & validation specification (ZERO GPU/D3D12 calls,
//!   ZERO duplicate layout math, ZERO dependency on `tools/r209_audit`).
//! - Default `cook-ttpf` / `cook-all-ttpf` (`0x50`) paths remain completely untouched.
//! - Rejects non-raw-Xbox (`ETPF[7] != 0x00`) source archives fail-closed.
//! - Stages output to a temporary `.ttpf.v2_tmp` file, runs mandatory independent post-write
//!   verification BEFORE atomic rename, and cleans up `.v2_tmp` on ANY error without publishing
//!   `dst_path` or writing any checkpoint marker.
//! - Deterministic across `--threads` (output chunks and `pc_lut32` slots are emitted in strict
//!   texture-index order `0..tex_count`).

use crate::addrlib::{self, Dimension, Swizzle, Texture, TextureDesc};
use crate::bcpack;
use crate::cook_ttpf::{
    EtpfTexture, compute_4kb_packed_levels, compute_64kb_array_level_entries, decode_etpf_desc,
    gather_64kb_array_disk_to_slice_major,
};
use crate::pc_v2_layout::{
    self, ETPF_HI_LUT_MASK, ETPF_MAGIC, ETPF_MAX_OFFSET_4K, ETPF_PC_NATIVE_V2_MARKER, LayoutReject,
    PC_V2_GLOBAL_LUT32, PcLinearFootprints, PcTexDesc, PcTexDim, PcV2FourKbCoarsestLayout,
    PcV2SparseDiskLayout, RDS5_MAGIC, Rds5Chunk,
};
use crate::rpf9::zlib_decompress_exact;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};

const MAX_V2_CHUNK_UNCOMP: usize = 256 * 1024;

#[inline]
fn to_pc_dim(d: Dimension) -> PcTexDim {
    match d {
        Dimension::Tex1d => PcTexDim::Tex1d,
        Dimension::Tex2d => PcTexDim::Tex2d,
        Dimension::Tex3d => PcTexDim::Tex3d,
    }
}

#[inline]
fn from_pc_dim(d: PcTexDim) -> Dimension {
    match d {
        PcTexDim::Tex1d => Dimension::Tex1d,
        PcTexDim::Tex2d => Dimension::Tex2d,
        PcTexDim::Tex3d => Dimension::Tex3d,
    }
}

#[inline]
fn to_pc_desc(d: &TextureDesc) -> PcTexDesc {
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

pub fn staging_tmp_path(dst_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.v2_tmp", dst_path.display()))
}

pub fn staging_backup_path(dst_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.v2_bak", dst_path.display()))
}

pub fn checkpoint_tmp_path(cp_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.done.tmp", cp_path.display()))
}

#[derive(Debug, Clone)]
pub struct CookTtpfV2Summary {
    pub textures_total: usize,
    pub textures_sparse_single: usize,
    pub textures_sparse_array: usize,
    pub textures_4kb_bit59: usize,
    pub textures_4kb_linear: usize,
    pub rds5_chunks_out: usize,
    pub hdr_uncomp_len: u64,
    pub uncomp_total: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub sha256_out: String,
    pub pc_lut32: [usize; 32],
}

#[derive(Debug, Clone)]
pub struct VerifiedV2TexRow {
    pub index: usize,
    pub kind: &'static str,
    pub dim: Dimension,
    pub width: u32,
    pub height: u32,
    pub depth_or_array: u32,
    pub mips: u32,
    pub format: u32,
    pub u_off: u64,
    pub u_len: u64,
    pub levels_checked: usize,
    pub rds5_chunks_touched: usize,
    pub subs_checked: usize,
    pub valid_bytes_checked: usize,
    pub padding_bytes_checked: usize,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct VerifyTtpfV2Summary {
    pub file_bytes: u64,
    pub sha256: String,
    pub uncomp_total: u64,
    pub rds5_chunks: usize,
    pub textures_checked: usize,
    pub levels_checked: usize,
    pub subs_checked: usize,
    pub valid_bytes_checked: usize,
    pub padding_bytes_checked: usize,
    pub compared_against_orig: bool,
    pub pc_lut32: [usize; 32],
    pub rows: Vec<VerifiedV2TexRow>,
}

/// Independent ground-truth subresource bytes (`tight_bytes` = `row_bytes * rows * depth`, NO row padding).
#[derive(Debug, Clone)]
pub struct ReferenceSubresource {
    pub slice: u32,
    pub mip: u32,
    pub row_bytes: usize,
    pub rows: usize,
    pub depth: usize,
    pub tight_bytes: Vec<u8>,
}

/// Reference oracle for one texture (one entry per streaming level: `1` for 64KB/4KB-b0, `1..=4` for bit59).
#[derive(Debug, Clone)]
pub struct ReferenceTexture {
    pub desc: TextureDesc,
    pub levels: Vec<Vec<ReferenceSubresource>>,
}

fn decompress_raw_xbox_chunk_strict(
    raw: &[u8],
    ch: &Rds5Chunk,
    bc_tables: &bcpack::Tables,
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        raw.len() >= ch.comp_exact,
        "source chunk short read: raw={} < comp_exact={}",
        raw.len(),
        ch.comp_exact
    );
    let payload = &raw[..ch.comp_exact];
    match ch.codec4 {
        0 => {
            anyhow::ensure!(
                payload.len() >= ch.uncomp_len,
                "source raw chunk truncated: {} < {}",
                payload.len(),
                ch.uncomp_len
            );
            Ok(payload[..ch.uncomp_len].to_vec())
        }
        8 => {
            let out = zlib_decompress_exact(payload, ch.uncomp_len)?;
            anyhow::ensure!(
                out.len() == ch.uncomp_len,
                "source zlib chunk length mismatch: got {} != expected {}",
                out.len(),
                ch.uncomp_len
            );
            Ok(out)
        }
        bc @ (1 | 3 | 4 | 5 | 6 | 7) => {
            let mut out = vec![0u8; ch.uncomp_len];
            bcpack::decode(bc, payload, &mut out, bc_tables)
                .map_err(|e| anyhow::anyhow!("BCPack BC{bc} decode failed: {e}"))?;
            Ok(out)
        }
        other => bail!("unknown source RDS5 codec4={other}"),
    }
}

fn parse_raw_xbox_ttpf(
    path: &Path,
    bc_tables: &bcpack::Tables,
) -> Result<(u64, u64, Vec<Rds5Chunk>, Vec<u8>, Vec<EtpfTexture>)> {
    let mut f = File::open(path).with_context(|| format!("opening raw Xbox TTPF {}", path.display()))?;
    let file_len = f.metadata()?.len();
    anyhow::ensure!(file_len >= 32, "source TTPF too small: {file_len} B");

    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr)?;
    anyhow::ensure!(&hdr[0..4] == RDS5_MAGIC, "{} does not start with RDS5", path.display());
    let cnt = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    let uncomp_total = u64::from_le_bytes(hdr[8..16].try_into()?) & ((1u64 << 40) - 1);
    anyhow::ensure!(cnt >= 2 && uncomp_total > 0, "invalid RDS5 header cnt={cnt} uncomp={uncomp_total}");

    let idx_area_bytes = 16u64
        .checked_add((cnt as u64).checked_mul(8).context("idx size overflow")?)
        .context("idx_area overflow")?;
    anyhow::ensure!(
        idx_area_bytes <= file_len,
        "truncated RDS5 index table: need {idx_area_bytes} B, file_len={file_len} B"
    );

    let mut idx_raw = vec![0u8; cnt * 8];
    f.read_exact(&mut idx_raw)?;
    let mut idx = Vec::with_capacity(cnt);
    for i in 0..cnt {
        idx.push(u64::from_le_bytes(idx_raw[i * 8..(i + 1) * 8].try_into()?));
    }

    let mut chunks = Vec::with_capacity(cnt - 1);
    let mut expected_u = 0u64;
    for i in 0..cnt - 1 {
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
        anyhow::ensure!(
            file_off >= idx_area_bytes && next_off > file_off && next_off <= file_len,
            "source RDS5 chunk[{i}] out of file bounds: [{file_off:#x}..{next_off:#x}) file_len={file_len:#x}"
        );
        anyhow::ensure!(
            u0 == expected_u && u1 > u0 && u1 <= uncomp_total,
            "source RDS5 chunk[{i}] non-monotonic uncompressed bounds: [{u0:#x}..{u1:#x}) expected={expected_u:#x}"
        );
        let comp_span = (next_off - file_off) as usize;
        anyhow::ensure!(pad <= comp_span, "source RDS5 chunk[{i}] pad={pad} > comp_span={comp_span}");
        let uncomp_len = (u1 - u0) as usize;
        chunks.push(Rds5Chunk {
            file_off,
            comp_span,
            comp_exact: comp_span - pad,
            codec4,
            uncomp_off: u0,
            uncomp_len,
        });
        expected_u = u1;
    }
    anyhow::ensure!(
        expected_u == uncomp_total,
        "source RDS5 incomplete uncompressed coverage: {expected_u:#x} != {uncomp_total:#x}"
    );
    let final_end = chunks.last().map(|c| c.file_off + c.comp_span as u64).unwrap_or(0);
    anyhow::ensure!(
        final_end == file_len,
        "source RDS5 sentinel end {final_end:#x} != file_len {file_len:#x}"
    );

    let c0 = chunks[0];
    let mut raw0 = vec![0u8; c0.comp_span];
    f.seek(SeekFrom::Start(c0.file_off))?;
    f.read_exact(&mut raw0)?;
    let etpf_hdr = decompress_raw_xbox_chunk_strict(&raw0, &c0, bc_tables)?;
    anyhow::ensure!(
        etpf_hdr.len() >= 16 && &etpf_hdr[0..4] == ETPF_MAGIC,
        "{} chunk 0 is not ETPF",
        path.display()
    );
    // Strict fail-closed source marker gate: ONLY untouched raw Xbox (0x00) may be detiled into v2!
    if etpf_hdr[7] != 0x00 {
        bail!(
            "cook-ttpf-v2 refuses non-raw source {} with ETPF[7]={:#04x} (expected raw Xbox 0x00; legacy 0x50 or v2 0x52 input cannot be re-detiled)",
            path.display(),
            etpf_hdr[7]
        );
    }

    let tex_count = u32::from_le_bytes(etpf_hdr[8..12].try_into()?) as usize;
    let desc_end = 16usize
        .checked_add(tex_count.checked_mul(16).context("tex_count overflow")?)
        .context("desc_end overflow")?;
    anyhow::ensure!(
        desc_end <= etpf_hdr.len(),
        "source ETPF header truncated: need {desc_end} B, chunk0={}",
        etpf_hdr.len()
    );

    let mut textures = Vec::with_capacity(tex_count);
    for t in 0..tex_count {
        let o = 16 + t * 16;
        let lo = u64::from_le_bytes(etpf_hdr[o..o + 8].try_into()?);
        let hi = u64::from_le_bytes(etpf_hdr[o + 8..o + 16].try_into()?);
        let etex = decode_etpf_desc(t, lo, hi)
            .with_context(|| format!("decoding source ETPF tex[{t}] in {}", path.display()))?;
        textures.push(etex);
    }

    Ok((file_len, uncomp_total, chunks, etpf_hdr, textures))
}

fn read_raw_xbox_range_strict(
    f: &mut File,
    chunks: &[Rds5Chunk],
    u_start: u64,
    u_len: usize,
    bc_tables: &bcpack::Tables,
) -> Result<Vec<u8>> {
    anyhow::ensure!(u_len > 0, "cannot read zero-length texture span");
    let u_end = u_start.checked_add(u_len as u64).context("u_end overflow")?;
    let start_ci =
        chunks[1..].partition_point(|c| c.uncomp_off + c.uncomp_len as u64 <= u_start) + 1;
    let mut out = vec![0u8; u_len];
    let mut covered = 0usize;
    let mut ci = start_ci;
    while ci < chunks.len() && chunks[ci].uncomp_off < u_end {
        let c = &chunks[ci];
        let mut raw = vec![0u8; c.comp_span];
        f.seek(SeekFrom::Start(c.file_off))?;
        f.read_exact(&mut raw)?;
        let dec = decompress_raw_xbox_chunk_strict(&raw, c, bc_tables)?;
        let seg_s = u_start.max(c.uncomp_off);
        let seg_e = u_end.min(c.uncomp_off + c.uncomp_len as u64);
        if seg_e > seg_s {
            let dst_off = (seg_s - u_start) as usize;
            let src_off = (seg_s - c.uncomp_off) as usize;
            let n = (seg_e - seg_s) as usize;
            out[dst_off..dst_off + n].copy_from_slice(&dec[src_off..src_off + n]);
            covered += n;
        }
        ci += 1;
    }
    anyhow::ensure!(
        covered == u_len,
        "incomplete source RDS5 coverage for [{u_start:#x}..{u_end:#x}): covered={covered:#x} != {u_len:#x}"
    );
    Ok(out)
}

fn detile_xbox_subresources_tight(
    desc: &TextureDesc,
    xbox_tex: &Texture,
    xbox_slice_major: &[u8],
) -> Result<Vec<ReferenceSubresource>> {
    let layout = &xbox_tex.planes[0].layout;
    let fmt = addrlib::format(desc.format)
        .with_context(|| format!("unknown DXGI format {}", desc.format))?;
    let bpe = fmt.bytes as usize;
    let slices = if desc.dimension == Dimension::Tex3d {
        1
    } else {
        desc.depth_or_array.max(1)
    };
    let mips = layout.mips.len() as u32;
    let mut out = Vec::with_capacity((slices * mips) as usize);
    for s in 0..slices {
        for m in 0..mips {
            let mip = &layout.mips[m as usize];
            let row_bytes = mip.width as usize * bpe;
            let rows = mip.height as usize;
            let depth = mip.depth as usize;
            let slice_pitch = row_bytes * rows;
            let mut tight = vec![0u8; slice_pitch * depth];
            layout
                .detile(xbox_slice_major, m, s, &mut tight, row_bytes, slice_pitch)
                .map_err(|e| anyhow::anyhow!("addrlib detile s={s} m={m} failed: {e:?}"))?;
            out.push(ReferenceSubresource {
                slice: s,
                mip: m,
                row_bytes,
                rows,
                depth,
                tight_bytes: tight,
            });
        }
    }
    Ok(out)
}

fn pack_tight_into_pc_linear_padded(
    desc: &TextureDesc,
    subs: &[ReferenceSubresource],
    padded_len: Option<usize>,
) -> Result<(Vec<u8>, PcLinearFootprints, usize)> {
    let linear = pc_v2_layout::compute_pc_copyable_footprints(
        to_pc_dim(desc.dimension),
        desc.width,
        desc.height,
        desc.depth_or_array,
        desc.mips,
        desc.format,
    )
    .map_err(|e| anyhow::anyhow!("pure PC linear footprint rejected: {e}"))?;
    anyhow::ensure!(
        subs.len() == linear.subs.len(),
        "subresource count mismatch: detiled={} != pc_linear={}",
        subs.len(),
        linear.subs.len()
    );
    let min_span = pc_v2_layout::align_pc_v2_4kb_span(linear.total_bytes);
    let span_len = match padded_len {
        Some(n) => {
            anyhow::ensure!(
                n >= min_span && n % 4096 == 0,
                "padded_len {n:#x} < min_span {min_span:#x} or unaligned"
            );
            n
        }
        None => min_span,
    };
    let mut buf = vec![0u8; span_len];
    for (si, (sub, fp)) in subs.iter().zip(linear.subs.iter()).enumerate() {
        let pitch = fp.row_pitch as usize;
        let num_rows = fp.num_rows as usize;
        let row_bytes = fp.row_size_bytes as usize;
        let depth = fp.fp_depth as usize;
        anyhow::ensure!(
            sub.slice == fp.slice
                && sub.mip == fp.mip
                && sub.row_bytes == row_bytes
                && sub.rows == num_rows
                && sub.depth == depth,
            "PC linear footprint mismatch sub[{si}] (s={} m={}): detiled=({}B x {} x {}) vs spec=({}B x {} x {})",
            sub.slice,
            sub.mip,
            sub.row_bytes,
            sub.rows,
            sub.depth,
            row_bytes,
            num_rows,
            depth
        );
        let slice_pitch = pitch * num_rows;
        for z in 0..depth {
            for y in 0..num_rows {
                let src_off = (z * num_rows + y) * row_bytes;
                let dst_off = fp.offset as usize + z * slice_pitch + y * pitch;
                buf[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&sub.tight_bytes[src_off..src_off + row_bytes]);
            }
        }
    }
    Ok((buf, linear, span_len))
}

fn pack_tight_into_pc_4kb_coarsest(
    layout: &PcV2FourKbCoarsestLayout,
    subs: &[ReferenceSubresource],
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        subs.len() == layout.linear.subs.len(),
        "4KB coarsest subresource count mismatch: detiled={} != spec={}",
        subs.len(),
        layout.linear.subs.len()
    );
    let mut buf = vec![0u8; layout.total_bytes];
    for (si, (sub, fp)) in subs.iter().zip(layout.linear.subs.iter()).enumerate() {
        let pitch = fp.row_pitch as usize;
        let num_rows = fp.num_rows as usize;
        let row_bytes = fp.row_size_bytes as usize;
        let depth = fp.fp_depth as usize;
        anyhow::ensure!(
            sub.slice == 0
                && sub.mip == fp.mip
                && sub.row_bytes == row_bytes
                && sub.rows == num_rows
                && sub.depth == depth,
            "4KB coarsest sub[{si}] (s={} m={}) mismatch: detiled=({}B x {} x {}) vs spec=({}B x {} x {})",
            sub.slice,
            sub.mip,
            sub.row_bytes,
            sub.rows,
            sub.depth,
            row_bytes,
            num_rows,
            depth
        );
        let base_off = layout.mip_off[sub.mip as usize];
        let slice_pitch = pitch * num_rows;
        for z in 0..depth {
            for y in 0..num_rows {
                let src_off = (z * num_rows + y) * row_bytes;
                let dst_off = base_off + z * slice_pitch + y * pitch;
                buf[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&sub.tight_bytes[src_off..src_off + row_bytes]);
            }
        }
    }
    Ok(buf)
}

fn pack_tight_into_pc_sparse_disk(
    disk_layout: &PcV2SparseDiskLayout,
    subs: &[ReferenceSubresource],
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        subs.len() == disk_layout.linear.subs.len(),
        "sparse subresource count mismatch: detiled={} != spec={}",
        subs.len(),
        disk_layout.linear.subs.len()
    );
    let mut pc_slice_major = vec![0u8; disk_layout.total_bytes];
    for (si, sub) in subs.iter().enumerate() {
        let fp = disk_layout.linear.slice0_sub(sub.mip);
        let pitch = fp.row_pitch as usize;
        let num_rows = fp.num_rows as usize;
        let row_bytes = fp.row_size_bytes as usize;
        let depth = fp.fp_depth as usize;
        anyhow::ensure!(
            sub.row_bytes == row_bytes && sub.rows == num_rows && sub.depth == depth,
            "sparse sub[{si}] (s={} m={}) mismatch: detiled=({}B x {} x {}) vs spec=({}B x {} x {})",
            sub.slice,
            sub.mip,
            sub.row_bytes,
            sub.rows,
            sub.depth,
            row_bytes,
            num_rows,
            depth
        );
        let base_off = (sub.slice as usize) * disk_layout.slice_bytes
            + disk_layout.mip_off_in_slice[sub.mip as usize];
        let slice_pitch = pitch * num_rows;
        for z in 0..depth {
            for y in 0..num_rows {
                let src_off = (z * num_rows + y) * row_bytes;
                let dst_off = base_off + z * slice_pitch + y * pitch;
                pc_slice_major[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&sub.tight_bytes[src_off..src_off + row_bytes]);
            }
        }
    }
    pc_v2_layout::scatter_sparse_slice_major_to_disk(disk_layout, &pc_slice_major)
        .map_err(|e| anyhow::anyhow!("scatter_sparse_slice_major_to_disk failed: {e}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CookedTexKind {
    SparseSingle,
    SparseArray,
    Bit59Packed4kb,
    Linear4kb,
}

struct CookedV2TexPayload {
    payload: Vec<u8>,
}

fn cook_one_texture_to_v2(
    etex: &EtpfTexture,
    xbox_disk: &[u8],
) -> Result<CookedV2TexPayload> {
    if etex.desc.swizzle == Swizzle::SW_64KB_D {
        let xbox_mem = if let Some(arr_entries) = compute_64kb_array_level_entries(etex)? {
            gather_64kb_array_disk_to_slice_major(etex, &arr_entries, xbox_disk)?
        } else {
            xbox_disk.to_vec()
        };
        let subs = detile_xbox_subresources_tight(&etex.desc, &etex.xbox_tex, &xbox_mem)?;
        let disk_layout =
            pc_v2_layout::compute_pc_v2_sparse_disk_layout(&to_pc_desc(&etex.desc), etex.lo)
            .map_err(|e| {
                anyhow::anyhow!(
                    "tex[{}] ({}x{}x{} m={} fmt={}) pure PC v2 sparse layout rejected: {e}",
                    etex.index,
                    etex.desc.width,
                    etex.desc.height,
                    etex.desc.depth_or_array,
                    etex.desc.mips,
                    etex.desc.format
                )
            })?;
        let payload = pack_tight_into_pc_sparse_disk(&disk_layout, &subs)?;
        Ok(CookedV2TexPayload { payload })
    } else if let Some(levels) = compute_4kb_packed_levels(etex)? {
        let mut payload = Vec::new();
        for lv in &levels {
            let xbox_sz = lv.xbox_tex.size as usize;
            anyhow::ensure!(
                lv.rel_off + xbox_sz <= xbox_disk.len(),
                "tex[{}] bit59 level[{}] exceeds source disk span",
                etex.index,
                lv.level_idx
            );
            let src_slice = &xbox_disk[lv.rel_off..lv.rel_off + xbox_sz];
            let subs = detile_xbox_subresources_tight(&lv.desc, &lv.xbox_tex, src_slice)?;
            let linear = pc_v2_layout::compute_pc_copyable_footprints(
                to_pc_dim(lv.desc.dimension),
                lv.desc.width,
                lv.desc.height,
                lv.desc.depth_or_array,
                lv.desc.mips,
                lv.desc.format,
            )
            .map_err(|e| anyhow::anyhow!("tex[{}] bit59 level[{}] footprint rejected: {e}", etex.index, lv.level_idx))?;
            let min_span = pc_v2_layout::align_pc_v2_4kb_span(linear.total_bytes);
            let (_, lv_disk_len) = pc_v2_layout::pc_v2_bit59_lut_ceil(min_span)
                .map_err(|e| anyhow::anyhow!("tex[{}] bit59 level[{}] LUT ceil failed: {e}", etex.index, lv.level_idx))?;
            let (lv_buf, _, _) = pack_tight_into_pc_linear_padded(&lv.desc, &subs, Some(lv_disk_len))?;
            payload.extend_from_slice(&lv_buf);
        }
        Ok(CookedV2TexPayload { payload })
    } else {
        let subs = detile_xbox_subresources_tight(&etex.desc, &etex.xbox_tex, xbox_disk)?;
        let layout = pc_v2_layout::compute_pc_v2_4kb_coarsest_layout(&to_pc_desc(&etex.desc))
            .map_err(|e| anyhow::anyhow!("tex[{}] pure PC 4KB coarsest layout rejected: {e}", etex.index))?;
        let payload = pack_tight_into_pc_4kb_coarsest(&layout, &subs)?;
        Ok(CookedV2TexPayload { payload })
    }
}

/// Cooks one untouched raw Xbox `.ttpf` (`ETPF[7]=0x00`) into a PC Native v2 `.ttpf`
/// (`ETPF[7]=0x52` + `G6T2 v2` + `pc_lut32` + level-aligned RDS5 chunks).
///
/// Writes to a staging `.ttpf.v2_tmp` file first, runs full independent read-back verification
/// BEFORE atomic rename into `dst_path`, and deletes `.v2_tmp` on ANY error so failed runs never
/// publish artifacts or checkpoints.
pub fn cook_ttpf_v2_file(
    src_path: &Path,
    dst_path: &Path,
    bc_tables: &bcpack::Tables,
    zlib_level: i32,
    threads: usize,
) -> Result<CookTtpfV2Summary> {
    cook_ttpf_v2_file_with_hooks(src_path, dst_path, None, bc_tables, zlib_level, threads, None, None)
}

/// Cooks one untouched raw Xbox `.ttpf` (`ETPF[7]=0x00`) into a PC Native v2 `.ttpf` with
/// fail-closed consistent artifact + checkpoint publication.
///
/// If `checkpoint = Some((cp_path, token))`:
/// - Validates non-empty token and non-directory target paths BEFORE cooking;
/// - Stages and flushes BOTH `<dst>.v2_tmp` (verified by `verify_ttpf_v2_file`) AND `<cp>.done.tmp`
///   BEFORE touching `dst_path`;
/// - On checkpoint publish failure (even after `<dst>` rename), rolls back `dst_path` (restoring
///   any pre-existing `dst_path` from `<dst>.v2_bak` or removing a newly published `dst_path`) and
///   removes all temporary files so command failure NEVER leaves an uncheckpointed artifact.
pub fn cook_ttpf_v2_file_with_checkpoint(
    src_path: &Path,
    dst_path: &Path,
    checkpoint: Option<(&Path, &str)>,
    bc_tables: &bcpack::Tables,
    zlib_level: i32,
    threads: usize,
) -> Result<CookTtpfV2Summary> {
    cook_ttpf_v2_file_with_hooks(
        src_path,
        dst_path,
        checkpoint,
        bc_tables,
        zlib_level,
        threads,
        None,
        None,
    )
}

/// Fast O(1) structural check for an already-cooked PC Native v2 `.ttpf` archive
/// (`ETPF[7] == 0x52` + `G6T2 v2` + `flags == 1` + exact file length == RDS5 sentinel).
/// Mirrors `tools/installer/Program.cs::IsValidCookedTtpfFile` without reading full payloads.
pub fn is_valid_cooked_ttpf_v2_header(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    let file_len = meta.len();
    if file_len < 256 {
        return false;
    }
    let mut hdr = [0u8; 16];
    if f.read_exact(&mut hdr).is_err() || &hdr[0..4] != RDS5_MAGIC {
        return false;
    }
    let cnt = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as u64;
    if !(2..=16_777_216).contains(&cnt) {
        return false;
    }
    let uncomp_total = u64::from_le_bytes(hdr[8..16].try_into().unwrap()) & ((1u64 << 40) - 1);
    if uncomp_total == 0 || uncomp_total % 4096 != 0 {
        return false;
    }
    let idx_area_end = 16u64 + cnt * 8 + 16;
    let expected_c0_off = (idx_area_end + 255) & !255;
    if file_len <= expected_c0_off {
        return false;
    }
    let mut idx01 = [0u8; 16];
    if f.read_exact(&mut idx01).is_err() {
        return false;
    }
    let q0 = u64::from_le_bytes(idx01[0..8].try_into().unwrap());
    let q1 = u64::from_le_bytes(idx01[8..16].try_into().unwrap());
    let c0_off = (q0 & 0x03FF_FFFF) * 256;
    let c0_codec4 = (q0 >> 26) & 0xF;
    let c0_uncomp_len = if cnt == 2 {
        uncomp_total
    } else {
        ((q1 >> 30) & 0x3F_FFFF) * 4096
    };
    if c0_off != expected_c0_off || c0_codec4 != 0 || c0_uncomp_len < 16 + 16 + 128 {
        return false;
    }
    let sentinel_off = 16 + (cnt - 1) * 8;
    if f.seek(SeekFrom::Start(sentinel_off)).is_err() {
        return false;
    }
    let mut tail24 = [0u8; 24];
    if f.read_exact(&mut tail24).is_err() {
        return false;
    }
    let sentinel = u64::from_le_bytes(tail24[0..8].try_into().unwrap());
    let sentinel_end = (sentinel & 0x03FF_FFFF) * 256;
    let sentinel_u = ((sentinel >> 30) & 0x3F_FFFF) * 4096;
    if sentinel_end <= c0_off || file_len != sentinel_end || sentinel_u != uncomp_total {
        return false;
    }
    let trailer16 = &tail24[8..24];
    if &trailer16[0..4] != ETPF_MAGIC || trailer16[7] != ETPF_PC_NATIVE_V2_MARKER {
        return false;
    }
    if f.seek(SeekFrom::Start(c0_off)).is_err() {
        return false;
    }
    let mut c0_head16 = [0u8; 16];
    if f.read_exact(&mut c0_head16).is_err() || c0_head16 != trailer16 {
        return false;
    }
    let tex_count = u32::from_le_bytes(c0_head16[8..12].try_into().unwrap()) as usize;
    let Some(g6_rel) = pc_v2_layout::g6t2_block_offset(c0_uncomp_len as usize, tex_count) else {
        return false;
    };
    if f.seek(SeekFrom::Start(c0_off + g6_rel as u64)).is_err() {
        return false;
    }
    let mut g6_hdr = [0u8; 16];
    if f.read_exact(&mut g6_hdr).is_err() {
        return false;
    }
    if &g6_hdr[0..4] != pc_v2_layout::G6T2_MAGIC {
        return false;
    }
    let g6_ver = u32::from_le_bytes(g6_hdr[4..8].try_into().unwrap());
    let g6_tex_cnt = u32::from_le_bytes(g6_hdr[8..12].try_into().unwrap()) as usize;
    let g6_flags = u32::from_le_bytes(g6_hdr[12..16].try_into().unwrap());
    g6_ver == pc_v2_layout::G6T2_VERSION
        && g6_tex_cnt == tex_count
        && pc_v2_layout::is_valid_g6t2_flags(g6_flags)
}

/// Fast batch variant of `cook_ttpf_v2_file_with_checkpoint`: streams with bounded 512 MiB RAM,
/// runs strict `open_and_validate_pc_v2_ttpf` pre-publish verification (header/G6T2/LUT/all
/// descriptors/zero gaps/overlaps/exact sentinel size) without re-decoding Xbox BCPack a second time,
/// and atomically publishes `.ttpf` + optional checkpoint.
pub fn cook_ttpf_v2_file_with_checkpoint_fast(
    src_path: &Path,
    dst_path: &Path,
    checkpoint: Option<(&Path, &str)>,
    bc_tables: &bcpack::Tables,
    zlib_level: i32,
    threads: usize,
) -> Result<CookTtpfV2Summary> {
    cook_ttpf_v2_file_core(
        src_path,
        dst_path,
        checkpoint,
        bc_tables,
        false,
        zlib_level,
        threads,
        false,
        None,
        None,
    )
}

/// Phase 3 (Scheme A-3): cooks one raw Xbox `.ttpf` directly into PC Native v2 `.ttpf` with
/// selectable chunk codec (`use_zstd = true` writes `G6T2.flags = 3` Zstd chunks; `false` writes
/// legacy `flags = 1` zlib chunks).
#[allow(clippy::too_many_arguments)]
pub fn cook_ttpf_v2_file_with_codec(
    src_path: &Path,
    dst_path: &Path,
    checkpoint: Option<(&Path, &str)>,
    bc_tables: &bcpack::Tables,
    use_zstd: bool,
    level: i32,
    threads: usize,
    deep_orig_verify: bool,
) -> Result<CookTtpfV2Summary> {
    cook_ttpf_v2_file_core(
        src_path,
        dst_path,
        checkpoint,
        bc_tables,
        use_zstd,
        level,
        threads,
        deep_orig_verify,
        None,
        None,
    )
}

/// Summary of lossless PC Native v2 `.ttpf` chunk recompression (`zlib -> Zstd L15` or vice versa).
#[derive(Debug, Clone)]
pub struct RecompressTtpfV2Summary {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub chunks_total: usize,
    pub chunks_compressed: usize,
    pub chunks_raw: usize,
    pub uncomp_total: u64,
}

/// Losslessly recompresses an already-cooked PC Native v2 `.ttpf` archive (no Xbox originals needed!)
/// into `G6T2.flags = 3` (Zstd) or `flags = 1` (zlib) with bounded memory, parallel workers,
/// 100% per-chunk in-memory roundtrip verification, post-write `open_and_validate_pc_v2_ttpf`, and
/// atomic staging/publish (safe for in-place `src_path == dst_path`).
pub fn recompress_ttpf_v2_file(
    src_path: &Path,
    dst_path: &Path,
    use_zstd: bool,
    level: i32,
    threads: usize,
) -> Result<RecompressTtpfV2Summary> {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Condvar, Mutex};

    let parsed = pc_v2_layout::open_and_validate_pc_v2_ttpf(src_path)
        .map_err(|e| anyhow::anyhow!("source {} failed PC v2 validation: {e}", src_path.display()))?;
    let bytes_in = parsed.file_len;
    let cnt = parsed.chunks.len() + 1; // chunk 0 + data chunks + sentinel
    let c0 = parsed.chunks[0];
    anyhow::ensure!(c0.codec4 == 0, "chunk 0 must be uncompressed (codec4=0)");

    // Read chunk 0 verbatim and ONLY update `G6T2.flags` (bit 1 = Zstd capability).
    let mut src_f = File::open(src_path)?;
    let mut etpf_hdr = vec![0u8; c0.uncomp_len];
    src_f.seek(SeekFrom::Start(c0.file_off))?;
    src_f.read_exact(&mut etpf_hdr)?;
    let tex_count = u32::from_le_bytes(etpf_hdr[8..12].try_into().unwrap()) as usize;
    let g6_off = pc_v2_layout::g6t2_block_offset(etpf_hdr.len(), tex_count)
        .context("missing G6T2 offset in chunk 0")?;
    let new_flags = if use_zstd {
        pc_v2_layout::G6T2_FLAGS_PC_V2 | pc_v2_layout::G6T2_FLAGS_PC_V2_ZSTD
    } else {
        pc_v2_layout::G6T2_FLAGS_PC_V2
    };
    etpf_hdr[g6_off + 12..g6_off + 16].copy_from_slice(&new_flags.to_le_bytes());

    if let Some(parent) = dst_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = staging_tmp_path(dst_path);
    if tmp_path.exists() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    let idx_area_end = 16 + cnt * 8 + 16;
    let c0_file_off = ((idx_area_end + 255) & !255) as u64;
    let mut new_idx = vec![0u64; cnt];
    let zeros_256 = [0u8; 256];

    let data_chunks = &parsed.chunks[1..];
    let src_allows_zstd = parsed.allows_zstd;
    let mut chunks_compressed = 0usize;
    let mut chunks_raw = 0usize;
    let final_len: u64;

    {
        let out_file = File::create(&tmp_path)
            .with_context(|| format!("create {}", tmp_path.display()))?;
        let mut out_w = std::io::BufWriter::with_capacity(4 * 1024 * 1024, out_file);
        out_w.write_all(&vec![0u8; c0_file_off as usize])?;

        let c0_aligned = (etpf_hdr.len() + 255) & !255;
        let c0_pad = c0_aligned - etpf_hdr.len();
        out_w.write_all(&etpf_hdr)?;
        if c0_pad > 0 {
            out_w.write_all(&zeros_256[..c0_pad])?;
        }
        new_idx[0] = ((c0_file_off / 256) & 0x03FF_FFFF) | (((c0_pad as u64) & 0xFFF) << 52);
        let mut cursor = c0_file_off + c0_aligned as u64;

        // Batch data chunks into ~8 MiB uncompressed work units for bounded RAM & high parallelism.
        let mut batches: Vec<std::ops::Range<usize>> = Vec::new();
        let mut b_start = 0usize;
        let mut b_bytes = 0usize;
        for (i, ch) in data_chunks.iter().enumerate() {
            if b_bytes >= 8 * 1024 * 1024 && i > b_start {
                batches.push(b_start..i);
                b_start = i;
                b_bytes = 0;
            }
            b_bytes += ch.uncomp_len;
        }
        if b_start < data_chunks.len() {
            batches.push(b_start..data_chunks.len());
        }

        let n_workers = threads.max(1).min(batches.len().max(1));
        let max_inflight = n_workers * 3;

        let work_q: Arc<(Mutex<(usize, bool)>, Condvar)> =
            Arc::new((Mutex::new((0usize, false)), Condvar::new()));
        let reorder: Arc<(
            Mutex<(BTreeMap<usize, Result<Vec<(usize, u8, u64, Vec<u8>)>>>, bool)>,
            Condvar,
        )> = Arc::new((Mutex::new((BTreeMap::new(), false)), Condvar::new()));
        let budget: Arc<(Mutex<usize>, Condvar)> = Arc::new((Mutex::new(0usize), Condvar::new()));

        let write_result: Result<u64> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(n_workers);
            for _ in 0..n_workers {
                let wq = Arc::clone(&work_q);
                let ro = Arc::clone(&reorder);
                let bg = Arc::clone(&budget);
                let batches_ref = &batches;
                handles.push(scope.spawn(move || {
                    let mut rf = match File::open(src_path) {
                        Ok(f) => f,
                        Err(e) => {
                            let (lk, cv) = &*ro;
                            let mut g = lk.lock().unwrap();
                            g.0.insert(usize::MAX, Err(e.into()));
                            g.1 = true;
                            cv.notify_all();
                            return;
                        }
                    };
                    let mut raw_buf = Vec::new();
                    let mut dec_buf = Vec::new();
                    let mut chk_buf = Vec::new();
                    let mut zstd_dctx = zstd_safe::DCtx::create();
                    let mut zstd_cctx = zstd_safe::CCtx::create();
                    let mut comp_tmp = Vec::new();
                    let mut z_inf = zlib_rs::Inflate::new(true, 15);

                    loop {
                        // Backpressure on in-flight batches
                        {
                            let (blk, bcv) = &*bg;
                            let mut infl = blk.lock().unwrap();
                            while *infl >= max_inflight {
                                if ro.0.lock().unwrap().1 {
                                    return;
                                }
                                infl = bcv.wait(infl).unwrap();
                            }
                            *infl += 1;
                        }
                        let seq = {
                            let (lk, _) = &*wq;
                            let mut g = lk.lock().unwrap();
                            if g.1 || g.0 >= batches_ref.len() {
                                let (blk, bcv) = &*bg;
                                let mut infl = blk.lock().unwrap();
                                *infl = infl.saturating_sub(1);
                                bcv.notify_all();
                                break;
                            }
                            let s = g.0;
                            g.0 += 1;
                            s
                        };
                        let range = batches_ref[seq].clone();
                        let res: Result<Vec<(usize, u8, u64, Vec<u8>)>> = (|| {
                            let mut out_items = Vec::with_capacity(range.len());
                            for ci in range {
                                let ch = data_chunks[ci];
                                raw_buf.resize(ch.comp_exact, 0);
                                rf.seek(SeekFrom::Start(ch.file_off))?;
                                rf.read_exact(&mut raw_buf)?;

                                dec_buf.resize(ch.uncomp_len, 0);
                                match ch.codec4 {
                                    0 => {
                                        anyhow::ensure!(raw_buf.len() >= ch.uncomp_len);
                                        dec_buf.copy_from_slice(&raw_buf[..ch.uncomp_len]);
                                    }
                                    8 => {
                                        if src_allows_zstd
                                            && raw_buf.len() >= 4
                                            && raw_buf[0..4] == pc_v2_layout::ZSTD_MAGIC
                                        {
                                            let got = zstd_dctx
                                                .decompress(&mut dec_buf, &raw_buf)
                                                .map_err(|c| {
                                                    anyhow::anyhow!(
                                                        "src chunk {} zstd decode failed: {}",
                                                        ci + 1,
                                                        zstd_safe::get_error_name(c)
                                                    )
                                                })?;
                                            anyhow::ensure!(got == ch.uncomp_len);
                                        } else {
                                            z_inf.reset(true);
                                            let mut in_p = 0usize;
                                            let mut out_p = 0usize;
                                            loop {
                                                match z_inf.decompress(
                                                    &raw_buf[in_p..],
                                                    &mut dec_buf[out_p..],
                                                    zlib_rs::InflateFlush::NoFlush,
                                                ) {
                                                    Ok(zlib_rs::Status::StreamEnd) => break,
                                                    Ok(zlib_rs::Status::Ok) => {
                                                        let ni = z_inf.total_in() as usize;
                                                        let no = z_inf.total_out() as usize;
                                                        anyhow::ensure!(ni > in_p || no > out_p);
                                                        in_p = ni;
                                                        out_p = no;
                                                    }
                                                    other => {
                                                        anyhow::bail!(
                                                            "src chunk {} zlib decode failed: {other:?}",
                                                            ci + 1
                                                        );
                                                    }
                                                }
                                            }
                                            anyhow::ensure!(z_inf.total_out() as usize == ch.uncomp_len);
                                        }
                                    }
                                    other => anyhow::bail!("unsupported chunk codec4={other}"),
                                }

                                let (codec4, bytes) = if use_zstd {
                                    let bound = zstd_safe::compress_bound(dec_buf.len());
                                    if comp_tmp.len() < bound {
                                        comp_tmp.resize(bound, 0);
                                    }
                                    let n = zstd_cctx
                                        .compress(&mut comp_tmp[..bound], &dec_buf, level)
                                        .map_err(|c| {
                                            anyhow::anyhow!(
                                                "zstd compress failed: {}",
                                                zstd_safe::get_error_name(c)
                                            )
                                        })?;
                                    if n < dec_buf.len() {
                                        // 100% bit-exact in-memory roundtrip check on EVERY chunk!
                                        chk_buf.resize(dec_buf.len(), 0);
                                        let v = zstd_dctx
                                            .decompress(&mut chk_buf, &comp_tmp[..n])
                                            .map_err(|c| {
                                                anyhow::anyhow!(
                                                    "zstd roundtrip check failed: {}",
                                                    zstd_safe::get_error_name(c)
                                                )
                                            })?;
                                        anyhow::ensure!(
                                            v == dec_buf.len() && chk_buf == dec_buf,
                                            "zstd roundtrip mismatch at chunk {}",
                                            ci + 1
                                        );
                                        (8u8, comp_tmp[..n].to_vec())
                                    } else {
                                        (0u8, dec_buf.clone())
                                    }
                                } else {
                                    pc_v2_layout::zlib_compress_v2_chunk(&dec_buf, level)
                                        .map_err(|e| anyhow::anyhow!(e))?
                                };
                                out_items.push((ci, codec4, ch.uncomp_off, bytes));
                            }
                            Ok(out_items)
                        })();

                        let is_err = res.is_err();
                        let (lk, cv) = &*ro;
                        let mut g = lk.lock().unwrap();
                        g.0.insert(seq, res);
                        if is_err {
                            g.1 = true;
                        }
                        cv.notify_all();
                        if is_err {
                            break;
                        }
                    }
                }));
            }

            let mut next_seq = 0usize;
            while next_seq < batches.len() {
                let ready = {
                    let (lk, cv) = &*reorder;
                    let mut g = lk.lock().unwrap();
                    loop {
                        if let Some(err) = g.0.remove(&usize::MAX) {
                            break err;
                        }
                        if let Some(item) = g.0.remove(&next_seq) {
                            break item;
                        }
                        if g.1 {
                            let fk = g.0.keys().copied().find(|k| g.0[k].is_err());
                            if let Some(k) = fk {
                                break g.0.remove(&k).unwrap();
                            }
                        }
                        g = cv.wait(g).unwrap();
                    }
                };
                {
                    let (blk, bcv) = &*budget;
                    let mut infl = blk.lock().unwrap();
                    *infl = infl.saturating_sub(1);
                    bcv.notify_all();
                }
                let items = ready?;
                for (ci, codec4, u_off, bytes) in items {
                    if codec4 == 8 {
                        chunks_compressed += 1;
                    } else {
                        chunks_raw += 1;
                    }
                    let aligned = (bytes.len() + 255) & !255;
                    let pad = aligned - bytes.len();
                    out_w.write_all(&bytes)?;
                    if pad > 0 {
                        out_w.write_all(&zeros_256[..pad])?;
                    }
                    new_idx[1 + ci] = ((cursor / 256) & 0x03FF_FFFF)
                        | (((codec4 as u64) & 0xF) << 26)
                        | (((u_off / 4096) & 0x3F_FFFF) << 30)
                        | (((pad as u64) & 0xFFF) << 52);
                    cursor += aligned as u64;
                }
                next_seq += 1;
            }

            for h in handles {
                let _ = h.join();
            }
            Ok(cursor)
        });

        final_len = match write_result {
            Ok(c) => c,
            Err(e) => {
                drop(out_w);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
        };

        new_idx[cnt - 1] =
            ((final_len / 256) & 0x03FF_FFFF) | (((parsed.uncomp_total / 4096) & 0x3F_FFFF) << 30);

        out_w.flush()?;
        let mut out_f = out_w.into_inner().map_err(|e| e.into_error())?;
        let mut rds5_hdr = [0u8; 16];
        rds5_hdr[0..4].copy_from_slice(RDS5_MAGIC);
        rds5_hdr[4..8].copy_from_slice(&(cnt as u32).to_le_bytes());
        rds5_hdr[8..16].copy_from_slice(&parsed.uncomp_total.to_le_bytes());
        out_f.seek(SeekFrom::Start(0))?;
        out_f.write_all(&rds5_hdr)?;
        for &e in &new_idx {
            out_f.write_all(&e.to_le_bytes())?;
        }
        out_f.write_all(&etpf_hdr[0..16])?;
        out_f.flush()?;
        out_f.sync_all()?;
    }

    // Strict post-write structural validation on the staged `.tmp` file before atomic publish!
    let post = pc_v2_layout::open_and_validate_pc_v2_ttpf(&tmp_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        anyhow::anyhow!("post-write PC v2 validation failed for {}: {e}", tmp_path.display())
    })?;
    anyhow::ensure!(
        post.allows_zstd == use_zstd && post.file_len == final_len && post.uncomp_total == parsed.uncomp_total,
        "post-write metadata mismatch"
    );

    // Atomic replacement (works cleanly even when src_path == dst_path!)
    drop(src_f);
    if dst_path.exists() {
        let bak_path = dst_path.with_extension("ttpf.p3_bak");
        let _ = std::fs::remove_file(&bak_path);
        std::fs::rename(dst_path, &bak_path)?;
        if let Err(e) = std::fs::rename(&tmp_path, dst_path) {
            let _ = std::fs::rename(&bak_path, dst_path);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        let _ = std::fs::remove_file(&bak_path);
    } else {
        std::fs::rename(&tmp_path, dst_path)?;
    }

    Ok(RecompressTtpfV2Summary {
        bytes_in,
        bytes_out: final_len,
        chunks_total: data_chunks.len(),
        chunks_compressed,
        chunks_raw,
        uncomp_total: parsed.uncomp_total,
    })
}

/// Internal variant allowing failure-injection tests to verify fail-closed staging/no-publish
/// atomicity when post-write verification or checkpoint publication fails.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cook_ttpf_v2_file_with_hooks(
    src_path: &Path,
    dst_path: &Path,
    checkpoint: Option<(&Path, &str)>,
    bc_tables: &bcpack::Tables,
    zlib_level: i32,
    threads: usize,
    extra_post_verify: Option<&dyn Fn(&Path) -> Result<()>>,
    extra_pre_cp_publish: Option<&dyn Fn(&Path) -> Result<()>>,
) -> Result<CookTtpfV2Summary> {
    cook_ttpf_v2_file_core(
        src_path,
        dst_path,
        checkpoint,
        bc_tables,
        false,
        zlib_level,
        threads,
        true,
        extra_post_verify,
        extra_pre_cp_publish,
    )
}

struct TexV2Plan {
    src_chunk_range: std::ops::Range<usize>,
    src_span_bytes: usize,
    out_u_off: u64,
    out_chunk_start: usize,
    out_chunk_count: usize,
    expected_payload_len: usize,
    level_chunk_spans: Vec<(usize, usize)>,
}

#[allow(clippy::too_many_arguments)]
fn cook_ttpf_v2_file_core(
    src_path: &Path,
    dst_path: &Path,
    checkpoint: Option<(&Path, &str)>,
    bc_tables: &bcpack::Tables,
    use_zstd: bool,
    zlib_level: i32,
    threads: usize,
    deep_orig_verify: bool,
    extra_post_verify: Option<&dyn Fn(&Path) -> Result<()>>,
    extra_pre_cp_publish: Option<&dyn Fn(&Path) -> Result<()>>,
) -> Result<CookTtpfV2Summary> {
    anyhow::ensure!(
        !dst_path.is_dir(),
        "destination path {} is a directory",
        dst_path.display()
    );
    let validated_cp: Option<(&Path, &str)> = match checkpoint {
        Some((cp_path, raw_tok)) => {
            let tok = raw_tok.trim_start_matches('\u{feff}').trim();
            anyhow::ensure!(
                !tok.is_empty(),
                "--checkpoint-token must be non-empty when --checkpoint-file is set"
            );
            anyhow::ensure!(
                !cp_path.is_dir(),
                "checkpoint path {} is an existing directory",
                cp_path.display()
            );
            Some((cp_path, tok))
        }
        None => None,
    };

    let (bytes_in, _src_uncomp_total, src_chunks, orig_etpf_hdr, src_textures) =
        parse_raw_xbox_ttpf(src_path, bc_tables)?;
    let tex_count = src_textures.len();
    let desc_end = 16usize
        .checked_add(tex_count.checked_mul(16).context("tex_count overflow")?)
        .context("desc_end overflow")?;
    // Preserve 100% of original Xbox chunk 0 (including `etpf_hdr[12..16]` and RAGE's texture-hash
    // & string metadata tables immediately following `desc_end`), placing the 144-byte `G6T2 v2`
    // block in the trailing zero padding `[hdr_uncomp_len - 144 .. hdr_uncomp_len)` (growing by
    // 4 KiB only if fewer than 144 trailing zero bytes exist after the last non-zero metadata byte).
    let last_nz = orig_etpf_hdr
        .iter()
        .rposition(|&b| b != 0)
        .map_or(desc_end, |i| i + 1)
        .max(desc_end);
    let min_hdr_len = orig_etpf_hdr
        .len()
        .max(last_nz + pc_v2_layout::G6T2_BLOCK_LEN);
    let hdr_uncomp_len = ((min_hdr_len + 4095) & !4095) as u64;

    // Pass 0 (pure metadata, <5 ms, zero pixel reads): deterministically compute exact v2
    // descriptors, `uncomp_off`, level-aligned output chunk spans, and total chunk count using
    // the single global `PC_V2_GLOBAL_LUT32` shared with `snap.exe` (`.rdata 0x065352f0`).
    let pc_lut32 = PC_V2_GLOBAL_LUT32;
    let mut cur_uncomp = hdr_uncomp_len;
    let mut tex_descs: Vec<(u64, u64)> = Vec::with_capacity(tex_count);
    let mut plans: Vec<TexV2Plan> = Vec::with_capacity(tex_count);
    let mut total_data_chunks = 0usize;

    let mut textures_sparse_single = 0usize;
    let mut textures_sparse_array = 0usize;
    let mut textures_4kb_bit59 = 0usize;
    let mut textures_4kb_linear = 0usize;

    for (ti, etex) in src_textures.iter().enumerate() {
        let src_span_bytes = etex.disk_span_bytes()? as usize;
        anyhow::ensure!(src_span_bytes > 0, "tex[{ti}] zero-length source span");
        let src_u_end = etex
            .uncomp_off
            .checked_add(src_span_bytes as u64)
            .context("src u_end overflow")?;
        let ch_start = src_chunks[1..]
            .partition_point(|c| c.uncomp_off + c.uncomp_len as u64 <= etex.uncomp_off)
            + 1;
        let mut ch_end = ch_start;
        while ch_end < src_chunks.len() && src_chunks[ch_end].uncomp_off < src_u_end {
            ch_end += 1;
        }
        anyhow::ensure!(
            ch_end > ch_start,
            "tex[{ti}] source range [{:#x}..{:#x}) has no covering RDS5 chunks",
            etex.uncomp_off,
            src_u_end
        );

        let (kind, v2_lo, mut v2_hi, payload_len, mut spans) =
            if etex.desc.swizzle == Swizzle::SW_64KB_D {
                let disk_layout = pc_v2_layout::compute_pc_v2_sparse_disk_layout(
                    &to_pc_desc(&etex.desc),
                    etex.lo,
                )
                .map_err(|e| {
                    anyhow::anyhow!(
                        "tex[{ti}] ({}x{}x{} m={} fmt={}) pure PC v2 sparse layout rejected: {e}",
                        etex.desc.width,
                        etex.desc.height,
                        etex.desc.depth_or_array,
                        etex.desc.mips,
                        etex.desc.format
                    )
                })?;
                let spans = pc_v2_layout::sparse_level_chunk_spans(&disk_layout).map_err(|e| {
                    anyhow::anyhow!("tex[{ti}] sparse_level_chunk_spans failed: {e}")
                })?;
                let k = if disk_layout.slices > 1 {
                    CookedTexKind::SparseArray
                } else {
                    CookedTexKind::SparseSingle
                };
                (k, etex.lo, etex.hi, disk_layout.total_bytes, spans)
            } else if let Some(levels) = compute_4kb_packed_levels(etex)? {
                let mut spans = Vec::with_capacity(levels.len());
                let mut rel_off = 0usize;
                let mut v2_hi = etex.hi & !ETPF_HI_LUT_MASK;
                for (k, lv) in levels.iter().enumerate() {
                    let linear = pc_v2_layout::compute_pc_copyable_footprints(
                        to_pc_dim(lv.desc.dimension),
                        lv.desc.width,
                        lv.desc.height,
                        lv.desc.depth_or_array,
                        lv.desc.mips,
                        lv.desc.format,
                    )
                    .map_err(|e| anyhow::anyhow!("tex[{ti}] bit59 level[{k}] footprint rejected: {e}"))?;
                    let min_span = pc_v2_layout::align_pc_v2_4kb_span(linear.total_bytes);
                    let (lut_idx, lv_disk_len) = pc_v2_layout::pc_v2_bit59_lut_ceil(min_span)
                        .map_err(|e| {
                            anyhow::anyhow!("tex[{ti}] bit59 level[{k}] LUT ceil failed: {e}")
                        })?;
                    v2_hi |= ((lut_idx as u64) & 0x1F) << (21 + 5 * k);
                    spans.push((rel_off, lv_disk_len));
                    rel_off += lv_disk_len;
                }
                (CookedTexKind::Bit59Packed4kb, etex.lo, v2_hi, rel_off, spans)
            } else {
                let layout = pc_v2_layout::compute_pc_v2_4kb_coarsest_layout(&to_pc_desc(&etex.desc))
                    .map_err(|e| anyhow::anyhow!("tex[{ti}] pure PC 4KB coarsest layout rejected: {e}"))?;
                let (v2_lo, v2_hi, spans) = if (etex.hi & ETPF_HI_LUT_MASK) != 0 {
                    let (stream_lvs, hi_lut_bits) =
                        pc_v2_layout::plan_pc_v2_4kb_streaming_levels(&layout, etex.lo, &pc_lut32)
                            .map_err(|e| {
                                anyhow::anyhow!("tex[{ti}] Cat D 4KB streaming level plan rejected: {e}")
                            })?;
                    let (new_lo, hi_base_off_bits) = pc_v2_layout::compute_pc_v2_4kb_pool1_meta(
                        layout.total_bytes,
                        etex.lo,
                        stream_lvs.len(),
                    );
                    let new_hi = (etex.hi
                        & !(ETPF_HI_LUT_MASK | pc_v2_layout::ETPF_HI_BASE_OFF_4K_MASK))
                        | hi_lut_bits
                        | hi_base_off_bits;
                    let lv_spans: Vec<(usize, usize)> = stream_lvs
                        .iter()
                        .map(|lv| (lv.rel_off, lv.disk_len))
                        .collect();
                    (new_lo, new_hi, lv_spans)
                } else {
                    (
                        etex.lo,
                        etex.hi & !pc_v2_layout::ETPF_HI_BASE_OFF_4K_MASK,
                        vec![(0, layout.total_bytes)],
                    )
                };
                (
                    CookedTexKind::Linear4kb,
                    v2_lo,
                    v2_hi,
                    layout.total_bytes,
                    spans,
                )
            };

        match kind {
            CookedTexKind::SparseSingle => textures_sparse_single += 1,
            CookedTexKind::SparseArray => textures_sparse_array += 1,
            CookedTexKind::Bit59Packed4kb => textures_4kb_bit59 += 1,
            CookedTexKind::Linear4kb => textures_4kb_linear += 1,
        }

        anyhow::ensure!(
            cur_uncomp % 4096 == 0,
            "internal alignment bug: cur_uncomp={cur_uncomp:#x} not 4 KiB aligned"
        );
        let u_off_4k = cur_uncomp / 4096;
        if u_off_4k > ETPF_MAX_OFFSET_4K {
            return Err(anyhow::anyhow!(
                "tex[{ti}] {}",
                LayoutReject::EtpfOffsetOverflow { off_4k: u_off_4k }
            ));
        }
        v2_hi = (v2_hi & !ETPF_MAX_OFFSET_4K) | u_off_4k;

        spans.sort_by_key(|&(off, _)| off);
        pc_v2_layout::validate_disjoint_full_coverage(&spans, payload_len)
            .map_err(|e| anyhow::anyhow!("tex[{ti}] level chunk span validation failed: {e}"))?;
        let mut out_chunk_count = 0usize;
        for &(rel_off, len) in &spans {
            anyhow::ensure!(
                rel_off % 4096 == 0 && len % 4096 == 0,
                "tex[{ti}] level span [{rel_off:#x}..+{len:#x}) is not 4 KiB aligned"
            );
            out_chunk_count += len.div_ceil(MAX_V2_CHUNK_UNCOMP);
        }

        tex_descs.push((v2_lo, v2_hi));
        plans.push(TexV2Plan {
            src_chunk_range: ch_start..ch_end,
            src_span_bytes,
            out_u_off: cur_uncomp,
            out_chunk_start: total_data_chunks,
            out_chunk_count,
            expected_payload_len: payload_len,
            level_chunk_spans: spans,
        });
        total_data_chunks += out_chunk_count;
        cur_uncomp = cur_uncomp
            .checked_add(payload_len as u64)
            .context("uncomp_total overflow")?;
    }
    let uncomp_total = cur_uncomp;

    // Build chunk 0 ETPF (preserving original `[12..16]` + RAGE hash/metadata tail) + G6T2 v2 at tail
    let g6_off = pc_v2_layout::g6t2_block_offset(hdr_uncomp_len as usize, tex_count)
        .context("hdr_uncomp_len too small for ETPF + G6T2")?;
    anyhow::ensure!(
        g6_off >= last_nz,
        "G6T2 block [{g6_off:#x}..+{:#x}) would overlap source chunk-0 metadata ending at {last_nz:#x}",
        pc_v2_layout::G6T2_BLOCK_LEN
    );
    let mut etpf_hdr = vec![0u8; hdr_uncomp_len as usize];
    etpf_hdr[..orig_etpf_hdr.len()].copy_from_slice(&orig_etpf_hdr);
    etpf_hdr[0..4].copy_from_slice(ETPF_MAGIC);
    etpf_hdr[4..8].copy_from_slice(&[0x7a, 0x02, 0x00, ETPF_PC_NATIVE_V2_MARKER]);
    etpf_hdr[8..12].copy_from_slice(&(tex_count as u32).to_le_bytes());
    // Note: `etpf_hdr[12..16]` and `etpf_hdr[desc_end..last_nz]` remain verbatim from `orig_etpf_hdr`!
    for (i, &(lo, hi)) in tex_descs.iter().enumerate() {
        let o = 16 + i * 16;
        etpf_hdr[o..o + 8].copy_from_slice(&lo.to_le_bytes());
        etpf_hdr[o + 8..o + 16].copy_from_slice(&hi.to_le_bytes());
    }
    etpf_hdr[g6_off..g6_off + 4].copy_from_slice(pc_v2_layout::G6T2_MAGIC);
    etpf_hdr[g6_off + 4..g6_off + 8].copy_from_slice(&pc_v2_layout::G6T2_VERSION.to_le_bytes());
    etpf_hdr[g6_off + 8..g6_off + 12].copy_from_slice(&(tex_count as u32).to_le_bytes());
    let g6_flags = if use_zstd {
        pc_v2_layout::G6T2_FLAGS_PC_V2 | pc_v2_layout::G6T2_FLAGS_PC_V2_ZSTD
    } else {
        pc_v2_layout::G6T2_FLAGS_PC_V2
    };
    etpf_hdr[g6_off + 12..g6_off + 16].copy_from_slice(&g6_flags.to_le_bytes());
    for (i, &sz) in pc_lut32.iter().enumerate() {
        etpf_hdr[g6_off + 16 + i * 4..g6_off + 20 + i * 4]
            .copy_from_slice(&(sz as u32).to_le_bytes());
    }

    // Stage to temporary file in destination directory; never touch `dst_path` until verified!
    if let Some(parent) = dst_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = staging_tmp_path(dst_path);
    if tmp_path.exists() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    let write_and_verify_res: Result<(u64, String, usize)> = (|| {
        let cnt = 1 + total_data_chunks + 1;
        let idx_area_end = 16 + cnt * 8 + 16;
        let c0_file_off = ((idx_area_end + 255) & !255) as u64;

        let out_raw = File::create(&tmp_path)
            .with_context(|| format!("creating {}", tmp_path.display()))?;
        let mut out_writer = BufWriter::with_capacity(16 * 1024 * 1024, out_raw);
        let zeros_256 = [0u8; 256];
        out_writer.write_all(&vec![0u8; c0_file_off as usize])?;

        let mut new_idx = vec![0u64; cnt];
        let c0_aligned = (etpf_hdr.len() + 255) & !255;
        let c0_pad = c0_aligned - etpf_hdr.len();
        out_writer.write_all(&etpf_hdr)?;
        if c0_pad > 0 {
            out_writer.write_all(&zeros_256[..c0_pad])?;
        }
        new_idx[0] = ((c0_file_off / 256) & 0x03FF_FFFF) | (((c0_pad as u64) & 0xFFF) << 52);
        let mut cursor = c0_file_off + c0_aligned as u64;

        // Build micro-batches of consecutive textures (~16 textures or ~4 MiB) for 3-stage
        // bounded-memory streaming (Coalesced Reader -> Parallel Workers -> 16 MiB Ordered Writer).
        let mut batch_ranges: Vec<std::ops::Range<usize>> = Vec::new();
        let mut t_pos = 0usize;
        while t_pos < tex_count {
            let mut cur = t_pos;
            let mut approx = 0usize;
            while cur < tex_count && (cur - t_pos) < 16 {
                let need = plans[cur].src_span_bytes + plans[cur].expected_payload_len;
                if cur > t_pos && approx + need > 4 * 1024 * 1024 {
                    break;
                }
                approx += need;
                cur += 1;
            }
            batch_ranges.push(t_pos..cur);
            t_pos = cur;
        }

        if !batch_ranges.is_empty() {
            struct RawTexBatch {
                seq: usize,
                tex_range: std::ops::Range<usize>,
                // Unique source chunks needed by `tex_range`: `(chunk_idx, raw_bytes)` sorted by chunk_idx
                raw_chunks: Vec<(usize, Vec<u8>)>,
                charge: u64,
            }
            struct CookedV2Batch {
                // `(out_chunk_idx, codec4, u_off, bytes)` in strict ascending `out_chunk_idx` order
                out_chunks: Vec<(usize, u8, u64, Vec<u8>)>,
                charge: u64,
            }

            const MAX_INFLIGHT_BYTES: u64 = 512 * 1024 * 1024;
            let n_workers = threads.max(1).min(batch_ranges.len());
            let budget = Arc::new((Mutex::new(0u64), Condvar::new()));
            let (job_tx, job_rx) = mpsc::sync_channel::<Result<RawTexBatch>>(n_workers * 3);
            let job_rx = Arc::new(Mutex::new(job_rx));
            let reorder: Arc<(Mutex<(BTreeMap<usize, Result<CookedV2Batch>>, bool)>, Condvar)> =
                Arc::new((Mutex::new((BTreeMap::new(), false)), Condvar::new()));

            let src_file = File::open(src_path)?;
            let mut src_reader = BufReader::with_capacity(4 * 1024 * 1024, src_file);
            let mut reader_pos = src_reader.stream_position()?;

            let pipe_res: Result<()> = std::thread::scope(|scope| {
                let r_budget = Arc::clone(&budget);
                let r_ro = Arc::clone(&reorder);
                let chunks_ref = &src_chunks;
                let plans_ref = &plans;
                let ranges_ref = &batch_ranges;

                // Stage 1: Sequential coalesced reader thread
                let reader_h = scope.spawn(move || {
                    for (seq, tr) in ranges_ref.iter().enumerate() {
                        if r_ro.0.lock().unwrap().1 {
                            break;
                        }
                        // Collect deduplicated sorted source chunk indices for this micro-batch
                        let mut need_cis: Vec<usize> = Vec::new();
                        let mut est_bytes = 0usize;
                        for ti in tr.clone() {
                            est_bytes += plans_ref[ti].expected_payload_len;
                            for ci in plans_ref[ti].src_chunk_range.clone() {
                                need_cis.push(ci);
                            }
                        }
                        need_cis.sort_unstable();
                        need_cis.dedup();
                        for &ci in &need_cis {
                            est_bytes += chunks_ref[ci].comp_span + chunks_ref[ci].uncomp_len;
                        }
                        let charge = (est_bytes as u64).max(4096);
                        {
                            let (lk, cv) = &*r_budget;
                            let mut inflight = lk.lock().unwrap();
                            while *inflight > 0 && *inflight + charge > MAX_INFLIGHT_BYTES {
                                if r_ro.0.lock().unwrap().1 {
                                    return;
                                }
                                inflight = cv.wait(inflight).unwrap();
                            }
                            *inflight += charge;
                        }

                        let mut raw_chunks = Vec::with_capacity(need_cis.len());
                        let mut read_err: Option<anyhow::Error> = None;
                        for ci in need_cis {
                            let c = &chunks_ref[ci];
                            let mut buf = vec![0u8; c.comp_span];
                            let res = (|| -> std::io::Result<()> {
                                if reader_pos != c.file_off {
                                    src_reader.seek(SeekFrom::Start(c.file_off))?;
                                    reader_pos = c.file_off;
                                }
                                src_reader.read_exact(&mut buf)?;
                                reader_pos += c.comp_span as u64;
                                Ok(())
                            })();
                            match res {
                                Ok(()) => raw_chunks.push((ci, buf)),
                                Err(e) => {
                                    read_err = Some(anyhow::anyhow!(
                                        "reading TTPF v2 source chunk[{ci}] off={:#x} len={}: {e}",
                                        c.file_off,
                                        c.comp_span
                                    ));
                                    break;
                                }
                            }
                        }

                        if let Some(e) = read_err {
                            let _ = job_tx.send(Err(e));
                            break;
                        }
                        if job_tx
                            .send(Ok(RawTexBatch {
                                seq,
                                tex_range: tr.clone(),
                                raw_chunks,
                                charge,
                            }))
                            .is_err()
                        {
                            break;
                        }
                    }
                    drop(job_tx);
                });

                // Stage 2: Parallel worker pool (BCPack decode + Xbox detile + PC v2 pack + Zlib compress)
                let texs_ref = &src_textures;
                let mut workers = Vec::with_capacity(n_workers);
                for _ in 0..n_workers {
                    let rx = Arc::clone(&job_rx);
                    let ro = Arc::clone(&reorder);
                    workers.push(scope.spawn(move || {
                        loop {
                            let msg = {
                                let g = rx.lock().unwrap();
                                g.recv()
                            };
                            let Ok(item) = msg else { break };
                            if ro.0.lock().unwrap().1 {
                                break;
                            }
                            match item {
                                Ok(batch) => {
                                    let seq = batch.seq;
                                    let charge = batch.charge;
                                    let res = (|| -> Result<CookedV2Batch> {
                                        // Decompress each unique source chunk in this batch ONCE
                                        let mut dec_chunks: Vec<(usize, Vec<u8>)> =
                                            Vec::with_capacity(batch.raw_chunks.len());
                                        for (ci, raw) in &batch.raw_chunks {
                                            let dec = decompress_raw_xbox_chunk_strict(
                                                raw,
                                                &chunks_ref[*ci],
                                                bc_tables,
                                            )?;
                                            dec_chunks.push((*ci, dec));
                                        }
                                        let mut total_out_chunks = 0usize;
                                        for ti in batch.tex_range.clone() {
                                            total_out_chunks += plans_ref[ti].out_chunk_count;
                                        }
                                        let mut out_chunks = Vec::with_capacity(total_out_chunks);
                                        for ti in batch.tex_range {
                                            let etex = &texs_ref[ti];
                                            let plan = &plans_ref[ti];
                                            let u_start = etex.uncomp_off;
                                            let u_len = plan.src_span_bytes;
                                            let u_end = u_start + u_len as u64;
                                            let mut xbox_disk = vec![0u8; u_len];
                                            let mut covered = 0usize;
                                            for ci in plan.src_chunk_range.clone() {
                                                let c = &chunks_ref[ci];
                                                let pos = dec_chunks
                                                    .binary_search_by_key(&ci, |&(id, _)| id)
                                                    .expect("source chunk missing from batch");
                                                let dec = &dec_chunks[pos].1;
                                                let seg_s = u_start.max(c.uncomp_off);
                                                let seg_e =
                                                    u_end.min(c.uncomp_off + c.uncomp_len as u64);
                                                if seg_e > seg_s {
                                                    let dst_off = (seg_s - u_start) as usize;
                                                    let src_off = (seg_s - c.uncomp_off) as usize;
                                                    let n = (seg_e - seg_s) as usize;
                                                    xbox_disk[dst_off..dst_off + n]
                                                        .copy_from_slice(&dec[src_off..src_off + n]);
                                                    covered += n;
                                                }
                                            }
                                            anyhow::ensure!(
                                                covered == u_len,
                                                "incomplete source RDS5 coverage for tex[{ti}]"
                                            );
                                            let cooked = cook_one_texture_to_v2(etex, &xbox_disk)?;
                                            anyhow::ensure!(
                                                cooked.payload.len() == plan.expected_payload_len,
                                                "tex[{ti}] payload len {} != planned {}",
                                                cooked.payload.len(),
                                                plan.expected_payload_len
                                            );
                                            let mut out_ci = plan.out_chunk_start;
                                            for &(rel_off, len) in &plan.level_chunk_spans {
                                                let mut pos = 0usize;
                                                while pos < len {
                                                    let take = (len - pos).min(MAX_V2_CHUNK_UNCOMP);
                                                    let seg = &cooked.payload
                                                        [rel_off + pos..rel_off + pos + take];
                                                    let (codec4, bytes) =
                                                        pc_v2_layout::compress_v2_chunk(
                                                            seg, use_zstd, zlib_level,
                                                        )
                                                        .map_err(|e| anyhow::anyhow!(e))?;
                                                    out_chunks.push((
                                                        out_ci,
                                                        codec4,
                                                        plan.out_u_off + (rel_off + pos) as u64,
                                                        bytes,
                                                    ));
                                                    out_ci += 1;
                                                    pos += take;
                                                }
                                            }
                                            anyhow::ensure!(
                                                out_ci == plan.out_chunk_start + plan.out_chunk_count,
                                                "tex[{ti}] output chunk count mismatch"
                                            );
                                        }
                                        Ok(CookedV2Batch { out_chunks, charge })
                                    })();
                                    let is_err = res.is_err();
                                    let (lk, cv) = &*ro;
                                    let mut g = lk.lock().unwrap();
                                    g.0.insert(seq, res);
                                    if is_err {
                                        g.1 = true;
                                    }
                                    cv.notify_all();
                                    if is_err {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    let (lk, cv) = &*ro;
                                    let mut g = lk.lock().unwrap();
                                    g.0.insert(usize::MAX, Err(e));
                                    g.1 = true;
                                    cv.notify_all();
                                    break;
                                }
                            }
                        }
                    }));
                }

                // Stage 3: Ordered writer on main thread
                let mut write_res: Result<()> = Ok(());
                let mut next_seq = 0usize;
                let mut expected_ci = 0usize;
                while next_seq < ranges_ref.len() {
                    let ready = {
                        let (lk, cv) = &*reorder;
                        let mut g = lk.lock().unwrap();
                        loop {
                            if let Some(err_item) = g.0.remove(&usize::MAX) {
                                break err_item;
                            }
                            if let Some(item) = g.0.remove(&next_seq) {
                                break item;
                            }
                            if g.1 {
                                let first_err = g
                                    .0
                                    .keys()
                                    .copied()
                                    .find(|k| g.0[k].is_err())
                                    .and_then(|k| g.0.remove(&k));
                                if let Some(e) = first_err {
                                    break e;
                                }
                            }
                            g = cv.wait(g).unwrap();
                        }
                    };
                    match ready {
                        Ok(cb) => {
                            let release_charge = cb.charge;
                            for (ci, codec4, u_off, bytes) in cb.out_chunks {
                                anyhow::ensure!(
                                    ci == expected_ci,
                                    "out-of-order v2 chunk {ci} != expected {expected_ci}"
                                );
                                let aligned = (bytes.len() + 255) & !255;
                                let pad = aligned - bytes.len();
                                if let Err(e) = out_writer.write_all(&bytes) {
                                    write_res = Err(e.into());
                                    break;
                                }
                                if pad > 0
                                    && let Err(e) = out_writer.write_all(&zeros_256[..pad])
                                {
                                    write_res = Err(e.into());
                                    break;
                                }
                                new_idx[1 + ci] = ((cursor / 256) & 0x03FF_FFFF)
                                    | (((codec4 as u64) & 0xF) << 26)
                                    | (((u_off / 4096) & 0x3F_FFFF) << 30)
                                    | (((pad as u64) & 0xFFF) << 52);
                                cursor += aligned as u64;
                                expected_ci += 1;
                            }
                            {
                                let (lk, cv) = &*budget;
                                let mut inflight = lk.lock().unwrap();
                                *inflight = inflight.saturating_sub(release_charge);
                                cv.notify_all();
                            }
                            if write_res.is_err() {
                                reorder.0.lock().unwrap().1 = true;
                                budget.1.notify_all();
                                break;
                            }
                            next_seq += 1;
                        }
                        Err(e) => {
                            write_res = Err(e);
                            reorder.0.lock().unwrap().1 = true;
                            budget.1.notify_all();
                            break;
                        }
                    }
                }
                if write_res.is_ok() && expected_ci != total_data_chunks {
                    write_res = Err(anyhow::anyhow!(
                        "wrote {expected_ci} chunks != planned {total_data_chunks}"
                    ));
                }

                let _ = reader_h.join();
                for w in workers {
                    let _ = w.join();
                }
                write_res
            });
            pipe_res?;
        }

        new_idx[cnt - 1] =
            ((cursor / 256) & 0x03FF_FFFF) | (((uncomp_total / 4096) & 0x3F_FFFF) << 30);

        let mut rds5_hdr = [0u8; 16];
        rds5_hdr[0..4].copy_from_slice(RDS5_MAGIC);
        rds5_hdr[4..8].copy_from_slice(&(cnt as u32).to_le_bytes());
        rds5_hdr[8..16].copy_from_slice(&uncomp_total.to_le_bytes());
        out_writer.flush()?;
        let mut out_f = out_writer.into_inner().map_err(|e| e.into_error())?;
        out_f.seek(SeekFrom::Start(0))?;
        out_f.write_all(&rds5_hdr)?;
        for &e in &new_idx {
            out_f.write_all(&e.to_le_bytes())?;
        }
        out_f.write_all(&etpf_hdr[0..16])?;
        out_f.flush()?;
        out_f.sync_all()?;
        drop(out_f);

        // Mandatory pre-publish independent verification
        if deep_orig_verify {
            let _ = verify_ttpf_v2_file(&tmp_path, Some(src_path), bc_tables)?;
        } else {
            let parsed = pc_v2_layout::open_and_validate_pc_v2_ttpf(&tmp_path)
                .map_err(|e| anyhow::anyhow!("pre-publish PC v2 validation failed: {e}"))?;
            anyhow::ensure!(
                parsed.etpf_descs.len() == tex_count && parsed.uncomp_total == uncomp_total,
                "pre-publish PC v2 metadata mismatch"
            );
        }
        if let Some(hook) = extra_post_verify {
            hook(&tmp_path)?;
        }

        let (bytes_out, sha256_out) = if deep_orig_verify {
            pc_v2_layout::compute_file_sha256_and_len(&tmp_path).map_err(|e| anyhow::anyhow!(e))?
        } else {
            (std::fs::metadata(&tmp_path)?.len(), String::new())
        };
        Ok((bytes_out, sha256_out, cnt - 1))
    })();

    let (bytes_out, sha256_out, rds5_chunks_out) = match write_and_verify_res {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
    };

    // Stage and durably flush checkpoint temp file BEFORE touching `dst_path`.
    let cp_staged: Option<(&Path, PathBuf)> = match validated_cp {
        Some((cp_path, tok)) => {
            let cp_tmp = checkpoint_tmp_path(cp_path);
            let stage_cp_res: Result<()> = (|| {
                if cp_path.is_dir() {
                    bail!("checkpoint path {} is a directory", cp_path.display());
                }
                if let Some(parent) = cp_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent).with_context(|| {
                            format!("creating checkpoint parent dir {}", parent.display())
                        })?;
                    }
                }
                if cp_tmp.exists() {
                    let _ = std::fs::remove_file(&cp_tmp);
                }
                {
                    let mut cf = File::create(&cp_tmp).with_context(|| {
                        format!("creating staged checkpoint {}", cp_tmp.display())
                    })?;
                    cf.write_all(tok.as_bytes()).with_context(|| {
                        format!("writing staged checkpoint {}", cp_tmp.display())
                    })?;
                    cf.sync_all().with_context(|| {
                        format!("flushing staged checkpoint {}", cp_tmp.display())
                    })?;
                }
                let readback = std::fs::read_to_string(&cp_tmp).with_context(|| {
                    format!("reading back staged checkpoint {}", cp_tmp.display())
                })?;
                anyhow::ensure!(
                    readback == tok,
                    "staged checkpoint readback mismatch for {}",
                    cp_tmp.display()
                );
                Ok(())
            })();
            if let Err(e) = stage_cp_res {
                let _ = std::fs::remove_file(&cp_tmp);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
            Some((cp_path, cp_tmp))
        }
        None => None,
    };

    // Flush staged v2 archive to disk before publish (Windows FlushFileBuffers requires write access).
    if let Err(e) = std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp_path)
        .and_then(|f| f.sync_all())
    {
        let _ = std::fs::remove_file(&tmp_path);
        if let Some((_, ref cp_tmp)) = cp_staged {
            let _ = std::fs::remove_file(cp_tmp);
        }
        return Err(e).with_context(|| format!("syncing staged {}", tmp_path.display()));
    }

    // Back up any pre-existing `dst_path` in the same directory so checkpoint publish failure
    // can atomically roll back `dst_path` to its exact pre-call state.
    let bak_path = staging_backup_path(dst_path);
    let mut moved_prev_to_bak = false;
    if dst_path.exists() {
        if bak_path.exists() {
            let _ = std::fs::remove_file(&bak_path);
        }
        if let Err(e) = std::fs::rename(dst_path, &bak_path) {
            let _ = std::fs::remove_file(&tmp_path);
            if let Some((_, ref cp_tmp)) = cp_staged {
                let _ = std::fs::remove_file(cp_tmp);
            }
            return Err(e).with_context(|| {
                format!(
                    "backing up previous {} -> {} before publish",
                    dst_path.display(),
                    bak_path.display()
                )
            });
        }
        moved_prev_to_bak = true;
    }

    if let Err(e) = std::fs::rename(&tmp_path, dst_path) {
        let _ = std::fs::remove_file(&tmp_path);
        if moved_prev_to_bak {
            let _ = std::fs::rename(&bak_path, dst_path);
        }
        if let Some((_, ref cp_tmp)) = cp_staged {
            let _ = std::fs::remove_file(cp_tmp);
        }
        return Err(e).with_context(|| {
            format!(
                "publishing staged PC v2 {} -> {}",
                tmp_path.display(),
                dst_path.display()
            )
        });
    }

    if let Some((cp_path, cp_tmp)) = cp_staged {
        let publish_cp_res: Result<()> = (|| {
            if let Some(hook) = extra_pre_cp_publish {
                hook(cp_path)?;
            }
            if cp_path.exists() {
                std::fs::remove_file(cp_path).with_context(|| {
                    format!("removing previous checkpoint {}", cp_path.display())
                })?;
            }
            std::fs::rename(&cp_tmp, cp_path).with_context(|| {
                format!(
                    "publishing staged checkpoint {} -> {}",
                    cp_tmp.display(),
                    cp_path.display()
                )
            })?;
            Ok(())
        })();
        if let Err(e) = publish_cp_res {
            // Roll back published `dst_path` so failed command NEVER leaves an uncheckpointed artifact.
            let _ = std::fs::remove_file(&cp_tmp);
            let _ = std::fs::remove_file(dst_path);
            if moved_prev_to_bak {
                let _ = std::fs::rename(&bak_path, dst_path);
            }
            return Err(e);
        }
    }

    if moved_prev_to_bak {
        let _ = std::fs::remove_file(&bak_path);
    }

    Ok(CookTtpfV2Summary {
        textures_total: tex_count,
        textures_sparse_single,
        textures_sparse_array,
        textures_4kb_bit59,
        textures_4kb_linear,
        rds5_chunks_out,
        hdr_uncomp_len,
        uncomp_total,
        bytes_in,
        bytes_out,
        sha256_out,
        pc_lut32,
    })
}

/// Checks that every RDS5 chunk intersecting `[req_start .. req_end)` lies strictly within it
/// (zero cross-level or cross-texture chunk straddling).
fn assert_level_chunks_strictly_contained(
    tex_idx: usize,
    level_label: &str,
    req_start: u64,
    req_end: u64,
    chunk_indices: &[usize],
    chunk_ranges: &[(u64, u64)],
) -> Result<()> {
    anyhow::ensure!(
        !chunk_indices.is_empty(),
        "tex[{tex_idx}] {level_label}: read touched 0 RDS5 chunks"
    );
    let mut cursor = req_start;
    for (&ci, &(cs, ce)) in chunk_indices.iter().zip(chunk_ranges.iter()) {
        anyhow::ensure!(
            cs >= req_start && ce <= req_end,
            "tex[{tex_idx}] {level_label}: RDS5 chunk[{ci}] [{cs:#x}..{ce:#x}) straddles level bounds [{req_start:#x}..{req_end:#x})"
        );
        anyhow::ensure!(
            cs == cursor,
            "tex[{tex_idx}] {level_label}: RDS5 chunk[{ci}] gap/overlap cs={cs:#x} != cursor={cursor:#x}"
        );
        cursor = ce;
    }
    anyhow::ensure!(
        cursor == req_end,
        "tex[{tex_idx}] {level_label}: RDS5 chunks ended at {cursor:#x} != req_end {req_end:#x}"
    );
    Ok(())
}

/// Verifies every valid row byte (against optional `expected`) AND asserts zeroed row padding
/// for one subresource stored inside `buf` starting at `base_off`.
fn verify_subresource_in_buf(
    tex_idx: usize,
    level_idx: usize,
    slice: u32,
    mip: u32,
    buf: &[u8],
    base_off: usize,
    row_pitch: usize,
    row_size: usize,
    num_rows: usize,
    depth: usize,
    expected: Option<&ReferenceSubresource>,
) -> Result<(usize, usize)> {
    let slice_pitch = row_pitch * num_rows;
    let total_rows = num_rows * depth;
    let exact_end = base_off + (total_rows - 1) * row_pitch + row_size;
    anyhow::ensure!(
        exact_end <= buf.len(),
        "tex[{tex_idx}] lv[{level_idx}] s={slice} m={mip}: subresource end {exact_end:#x} > buf_len {:#x}",
        buf.len()
    );
    if let Some(exp) = expected {
        anyhow::ensure!(
            exp.slice == slice
                && exp.mip == mip
                && exp.row_bytes == row_size
                && exp.rows == num_rows
                && exp.depth == depth,
            "tex[{tex_idx}] lv[{level_idx}] s={slice} m={mip}: reference shape ({}B x {} x {}) != v2 ({row_size}B x {num_rows} x {depth})",
            exp.row_bytes,
            exp.rows,
            exp.depth
        );
    }

    let mut valid_checked = 0usize;
    let mut pad_checked = 0usize;
    for z in 0..depth {
        for y in 0..num_rows {
            let row_off = base_off + z * slice_pitch + y * row_pitch;
            let got = &buf[row_off..row_off + row_size];
            if let Some(exp) = expected {
                let exp_off = (z * num_rows + y) * row_size;
                let exp_row = &exp.tight_bytes[exp_off..exp_off + row_size];
                if got != exp_row {
                    let first_diff = got
                        .iter()
                        .zip(exp_row.iter())
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    bail!(
                        "PAYLOAD MISMATCH tex[{tex_idx}] lv[{level_idx}] s={slice} m={mip} z={z} y={y} x_byte={first_diff}: got={:#04x} exp={:#04x}",
                        got[first_diff],
                        exp_row[first_diff]
                    );
                }
            }
            valid_checked += row_size;

            // Check trailing row padding bytes within the subresource span are strictly zero
            let is_last_row = z + 1 == depth && y + 1 == num_rows;
            if !is_last_row && row_pitch > row_size {
                let pad_slice = &buf[row_off + row_size..row_off + row_pitch];
                if let Some(pos) = pad_slice.iter().position(|&b| b != 0) {
                    bail!(
                        "NON-ZERO ROW PADDING tex[{tex_idx}] lv[{level_idx}] s={slice} m={mip} z={z} y={y} pad_off={pos}: {:#04x}",
                        pad_slice[pos]
                    );
                }
                pad_checked += pad_slice.len();
            }
        }
    }
    Ok((valid_checked, pad_checked))
}

/// Independent reader/verifier for a PC Native v2 `.ttpf` archive on disk.
///
/// Re-opens `v2_path` fresh via `pc_v2_layout::open_and_validate_pc_v2_ttpf` (ZERO writer state,
/// ZERO `addrlib` for PC v2 layout parsing), checks every header/G6T2/LUT/offset/page/alignment/
/// interval/level-aligned-RDS5-chunk invariant, decompresses every level on demand via
/// `pc_v2_layout::read_v2_range_traced`, verifies zero row padding, and when `orig_xbox_path` is
/// supplied compares EVERY texture/level/slice/mip/z/row valid payload byte-for-byte against
/// independent `addrlib::detile` of the untouched source archive.
pub fn verify_ttpf_v2_file(
    v2_path: &Path,
    orig_xbox_path: Option<&Path>,
    bc_tables: &bcpack::Tables,
) -> Result<VerifyTtpfV2Summary> {
    let orig_refs: Option<Vec<ReferenceTexture>> = if let Some(orig_p) = orig_xbox_path {
        let (_in_len, _in_u, orig_chunks, _orig_hdr, orig_texs) =
            parse_raw_xbox_ttpf(orig_p, bc_tables)?;
        let mut orig_f = File::open(orig_p)?;
        let mut refs = Vec::with_capacity(orig_texs.len());
        for etex in &orig_texs {
            let span = etex.disk_span_bytes()? as usize;
            let xbox_disk = read_raw_xbox_range_strict(
                &mut orig_f,
                &orig_chunks,
                etex.uncomp_off,
                span,
                bc_tables,
            )?;
            if etex.desc.swizzle == Swizzle::SW_64KB_D {
                let xbox_mem = if let Some(arr_entries) = compute_64kb_array_level_entries(etex)? {
                    gather_64kb_array_disk_to_slice_major(etex, &arr_entries, &xbox_disk)?
                } else {
                    xbox_disk
                };
                let subs = detile_xbox_subresources_tight(&etex.desc, &etex.xbox_tex, &xbox_mem)?;
                refs.push(ReferenceTexture {
                    desc: etex.desc,
                    levels: vec![subs],
                });
            } else if let Some(levels) = compute_4kb_packed_levels(etex)? {
                let mut lv_subs = Vec::with_capacity(levels.len());
                for lv in &levels {
                    let src_slice = &xbox_disk[lv.rel_off..lv.rel_off + lv.xbox_tex.size as usize];
                    lv_subs.push(detile_xbox_subresources_tight(&lv.desc, &lv.xbox_tex, src_slice)?);
                }
                refs.push(ReferenceTexture {
                    desc: etex.desc,
                    levels: lv_subs,
                });
            } else {
                let subs = detile_xbox_subresources_tight(&etex.desc, &etex.xbox_tex, &xbox_disk)?;
                refs.push(ReferenceTexture {
                    desc: etex.desc,
                    levels: vec![subs],
                });
            }
        }
        Some(refs)
    } else {
        None
    };

    verify_ttpf_v2_against_references(v2_path, orig_refs.as_deref())
}

/// Core independent read-back verifier accepting an optional caller-provided reference oracle
/// (e.g. pre-tiled synthetic fixture ground truth OR independent raw-Xbox decode).
pub fn verify_ttpf_v2_against_references(
    v2_path: &Path,
    references: Option<&[ReferenceTexture]>,
) -> Result<VerifyTtpfV2Summary> {
    let (file_bytes, sha256) = pc_v2_layout::compute_file_sha256_and_len(v2_path)
        .map_err(|e| anyhow::anyhow!(e))?;
    let parsed = pc_v2_layout::open_and_validate_pc_v2_ttpf(v2_path)
        .map_err(|e| anyhow::anyhow!("PC v2 validation rejected {}: {e}", v2_path.display()))?;

    if let Some(refs) = references {
        anyhow::ensure!(
            parsed.etpf_descs.len() == refs.len(),
            "texture count mismatch: v2={} vs ref={}",
            parsed.etpf_descs.len(),
            refs.len()
        );
    }

    let mut v2_file = File::open(v2_path)
        .with_context(|| format!("opening {} for verification", v2_path.display()))?;
    let mut rows = Vec::with_capacity(parsed.etpf_descs.len());
    let mut total_levels = 0usize;
    let mut total_subs = 0usize;
    let mut total_valid = 0usize;
    let mut total_pad = 0usize;

    for (ti, &(lo, hi)) in parsed.etpf_descs.iter().enumerate() {
        let (desc, is_64kb_d, bit59, u_off) = pc_v2_layout::decode_etpf_desc_pure(lo, hi)
            .map_err(|e| anyhow::anyhow!("tex[{ti}] decode_etpf_desc_pure failed: {e}"))?;
        let (span_s, span_e) = parsed.tex_uncomp_spans[ti];
        anyhow::ensure!(
            span_s == u_off && u_off % 4096 == 0,
            "tex[{ti}] unaligned/mismatched span start: u_off={u_off:#x} span_s={span_s:#x}"
        );
        let u_len = span_e - span_s;

        if let Some(refs) = references {
            let rdesc = &refs[ti].desc;
            anyhow::ensure!(
                from_pc_dim(desc.dimension) == rdesc.dimension
                    && desc.width == rdesc.width
                    && desc.height == rdesc.height
                    && desc.depth_or_array == rdesc.depth_or_array
                    && desc.mips == rdesc.mips
                    && desc.format == rdesc.format,
                "tex[{ti}] descriptor mismatch: v2={desc:?} vs ref={rdesc:?}"
            );
        }

        let mut tex_levels = 0usize;
        let mut tex_chunks = 0usize;
        let mut tex_subs = 0usize;
        let mut tex_valid = 0usize;
        let mut tex_pad = 0usize;
        let (kind, detail): (&'static str, String) = if is_64kb_d {
            let disk = pc_v2_layout::compute_pc_v2_sparse_disk_layout(&desc, lo)
                .map_err(|e| anyhow::anyhow!("tex[{ti}] sparse layout failed: {e}"))?;
            anyhow::ensure!(
                u_len == disk.total_bytes as u64 && u_len % 65536 == 0,
                "tex[{ti}] sparse span {u_len:#x} != expected {:#x}",
                disk.total_bytes
            );
            let ref_subs = references.map(|r| &r[ti].levels[0]);

            if disk.slices > 1 {
                for ent in &disk.disk_entries {
                    let lv_s = u_off + ent.disk_rel_off as u64;
                    let lv_e = lv_s + ent.disk_total_bytes as u64;
                    anyhow::ensure!(
                        ent.off_in_slice % 65536 == 0
                            && ent.part_bytes_per_slice % 65536 == 0
                            && ent.disk_rel_off % 65536 == 0,
                        "tex[{ti}] array entry[{}] not 64 KiB aligned",
                        ent.entry_idx
                    );
                    let tr = pc_v2_layout::read_v2_range_from_handle(
                        &mut v2_file,
                        &parsed.chunks,
                        lv_s,
                        ent.disk_total_bytes,
                    )
                    .map_err(|e| anyhow::anyhow!("tex[{ti}] array entry[{}] read failed: {e}", ent.entry_idx))?;
                    assert_level_chunks_strictly_contained(
                        ti,
                        &format!("array_entry[{}]", ent.entry_idx),
                        lv_s,
                        lv_e,
                        &tr.rds5_chunk_indices,
                        &tr.rds5_chunk_uncomp_ranges,
                    )?;
                    tex_levels += 1;
                    tex_chunks += tr.rds5_chunk_indices.len();

                    for s in 0..disk.slices {
                        let s_base = (s as usize) * ent.part_bytes_per_slice;
                        for m in ent.mip_start..ent.mip_end {
                            let rel_m = disk.mip_off_in_slice[m as usize]
                                .checked_sub(ent.off_in_slice)
                                .context("array mip precedes entry off_in_slice")?;
                            if m < disk.canon_num_std {
                                anyhow::ensure!(rel_m % 65536 == 0, "tex[{ti}] std mip {m} not 64 KiB aligned");
                            } else {
                                anyhow::ensure!(rel_m % 512 == 0, "tex[{ti}] tail mip {m} not 512B aligned");
                            }
                            let fp = disk.linear.slice0_sub(m);
                            anyhow::ensure!(fp.row_pitch % 256 == 0, "row_pitch not 256B aligned");
                            let exp_sub = ref_subs.map(|v| &v[(s * disk.mips + m) as usize]);
                            let (vb, pb) = verify_subresource_in_buf(
                                ti,
                                ent.entry_idx,
                                s,
                                m,
                                &tr.data,
                                s_base + rel_m,
                                fp.row_pitch as usize,
                                fp.row_size_bytes as usize,
                                fp.num_rows as usize,
                                fp.fp_depth as usize,
                                exp_sub,
                            )?;
                            tex_subs += 1;
                            tex_valid += vb;
                            tex_pad += pb;
                        }
                    }
                }
                (
                    "sparse_64kb_array",
                    format!(
                        "canon_std={} packed={} slice_p64k={} total_p64k={} entries={}",
                        disk.canon_num_std,
                        disk.canon_num_packed,
                        disk.pc_slice_pages_64k,
                        disk.pc_total_pages_64k,
                        disk.disk_entries.len()
                    ),
                )
            } else {
                for slot in &disk.canon_slots {
                    let lv_s = u_off + slot.off_in_slice as u64;
                    let lv_e = lv_s + slot.bytes_per_slice as u64;
                    anyhow::ensure!(
                        slot.off_in_slice % 65536 == 0 && slot.bytes_per_slice % 65536 == 0,
                        "tex[{ti}] slot[{}] not 64 KiB aligned",
                        slot.slot_idx
                    );
                    let tr = pc_v2_layout::read_v2_range_from_handle(
                        &mut v2_file,
                        &parsed.chunks,
                        lv_s,
                        slot.bytes_per_slice,
                    )
                    .map_err(|e| anyhow::anyhow!("tex[{ti}] slot[{}] read failed: {e}", slot.slot_idx))?;
                    assert_level_chunks_strictly_contained(
                        ti,
                        &format!("sparse_slot[{}]", slot.slot_idx),
                        lv_s,
                        lv_e,
                        &tr.rds5_chunk_indices,
                        &tr.rds5_chunk_uncomp_ranges,
                    )?;
                    tex_levels += 1;
                    tex_chunks += tr.rds5_chunk_indices.len();

                    for m in slot.mip_start..slot.mip_end {
                        let rel_m = disk.mip_off_in_slice[m as usize]
                            .checked_sub(slot.off_in_slice)
                            .context("mip precedes owning slot")?;
                        if m < disk.canon_num_std {
                            anyhow::ensure!(rel_m == 0, "tex[{ti}] std mip {m} expected rel_m=0");
                        } else {
                            anyhow::ensure!(rel_m % 512 == 0, "tex[{ti}] tail mip {m} not 512B aligned");
                        }
                        let fp = disk.linear.slice0_sub(m);
                        anyhow::ensure!(fp.row_pitch % 256 == 0, "row_pitch not 256B aligned");
                        let exp_sub = ref_subs.map(|v| &v[m as usize]);
                        let (vb, pb) = verify_subresource_in_buf(
                            ti,
                            slot.slot_idx,
                            0,
                            m,
                            &tr.data,
                            rel_m,
                            fp.row_pitch as usize,
                            fp.row_size_bytes as usize,
                            fp.num_rows as usize,
                            fp.fp_depth as usize,
                            exp_sub,
                        )?;
                        tex_subs += 1;
                        tex_valid += vb;
                        tex_pad += pb;
                    }
                }
                (
                    "sparse_64kb_single",
                    format!(
                        "canon_std={} packed={} packed_p64k={} slice_p64k={} slots={}",
                        disk.canon_num_std,
                        disk.canon_num_packed,
                        disk.pc_packed_pages_64k,
                        disk.pc_slice_pages_64k,
                        disk.canon_slots.len()
                    ),
                )
            }
        } else if bit59 {
            let (levels, tot_len) =
                pc_v2_layout::compute_pc_v2_bit59_levels(&desc, lo, hi, &parsed.pc_lut32)
                    .map_err(|e| anyhow::anyhow!("tex[{ti}] bit59 layout failed: {e}"))?;
            anyhow::ensure!(
                u_len == tot_len as u64,
                "tex[{ti}] bit59 span {u_len:#x} != expected {tot_len:#x}"
            );
            if let Some(refs) = references {
                anyhow::ensure!(
                    refs[ti].levels.len() == levels.len(),
                    "tex[{ti}] bit59 level count mismatch: v2={} vs ref={}",
                    levels.len(),
                    refs[ti].levels.len()
                );
            }
            let mut lut_summary = Vec::with_capacity(levels.len());
            for lv in &levels {
                let lv_s = u_off + lv.rel_off as u64;
                let lv_e = lv_s + lv.disk_len as u64;
                anyhow::ensure!(
                    lv.rel_off % 4096 == 0 && lv.disk_len % 4096 == 0,
                    "tex[{ti}] bit59 level[{}] not 4 KiB aligned",
                    lv.level_idx
                );
                if lv.disk_len >= 0x18001 {
                    anyhow::ensure!(
                        lv.disk_len % 65536 == 0,
                        "tex[{ti}] bit59 level[{}] >= 0x18001 not 64 KiB aligned",
                        lv.level_idx
                    );
                }
                let tr = pc_v2_layout::read_v2_range_from_handle(
                    &mut v2_file,
                    &parsed.chunks,
                    lv_s,
                    lv.disk_len,
                )
                .map_err(|e| anyhow::anyhow!("tex[{ti}] bit59 level[{}] read failed: {e}", lv.level_idx))?;
                assert_level_chunks_strictly_contained(
                    ti,
                    &format!("bit59_lv[{}]", lv.level_idx),
                    lv_s,
                    lv_e,
                    &tr.rds5_chunk_indices,
                    &tr.rds5_chunk_uncomp_ranges,
                )?;
                tex_levels += 1;
                tex_chunks += tr.rds5_chunk_indices.len();
                lut_summary.push(format!("lut[{}]={}", lv.lut_idx, lv.disk_len));

                let ref_lv = references.map(|r| &r[ti].levels[lv.level_idx]);
                for (si, fp) in lv.linear.subs.iter().enumerate() {
                    anyhow::ensure!(fp.offset % 512 == 0, "sub offset not 512B aligned");
                    anyhow::ensure!(fp.row_pitch % 256 == 0, "row_pitch not 256B aligned");
                    let exp_sub = ref_lv.map(|v| &v[si]);
                    let (vb, pb) = verify_subresource_in_buf(
                        ti,
                        lv.level_idx,
                        fp.slice,
                        fp.mip,
                        &tr.data,
                        fp.offset as usize,
                        fp.row_pitch as usize,
                        fp.row_size_bytes as usize,
                        fp.num_rows as usize,
                        fp.fp_depth as usize,
                        exp_sub,
                    )?;
                    tex_subs += 1;
                    tex_valid += vb;
                    tex_pad += pb;
                }
                // Trailing 4 KiB / 64 KiB alignment padding after `linear.total_bytes` must be zero
                let tail_pad = &tr.data[lv.linear.total_bytes as usize..];
                if let Some(pos) = tail_pad.iter().position(|&b| b != 0) {
                    bail!(
                        "NON-ZERO LEVEL TAIL PADDING tex[{ti}] bit59 lv[{}] off={pos}: {:#04x}",
                        lv.level_idx,
                        tail_pad[pos]
                    );
                }
                tex_pad += tail_pad.len();
            }
            ("bit59_4kb_packed", format!("levels=[{}]", lut_summary.join(",")))
        } else {
            let layout = pc_v2_layout::compute_pc_v2_4kb_coarsest_layout(&desc)
                .map_err(|e| anyhow::anyhow!("tex[{ti}] 4KB coarsest layout failed: {e}"))?;
            let exp_len = layout.total_bytes;
            anyhow::ensure!(
                u_len == exp_len as u64,
                "tex[{ti}] 4KB span {u_len:#x} != expected {exp_len:#x}"
            );
            let ref_subs = references.map(|r| &r[ti].levels[0]);
            if (hi & ETPF_HI_LUT_MASK) != 0 {
                let levels = pc_v2_layout::compute_pc_v2_4kb_streaming_levels(
                    &layout,
                    lo,
                    hi,
                    &parsed.pc_lut32,
                )
                .map_err(|e| anyhow::anyhow!("tex[{ti}] Cat D 4KB streaming levels failed: {e}"))?;
                let mut lut_summary = Vec::with_capacity(levels.len());
                for lv in &levels {
                    let lv_s = u_off + lv.rel_off as u64;
                    let lv_e = lv_s + lv.disk_len as u64;
                    anyhow::ensure!(
                        lv.rel_off % 4096 == 0 && lv.disk_len % 4096 == 0,
                        "tex[{ti}] Cat D level[{}] not 4 KiB aligned",
                        lv.level_idx
                    );
                    let tr = pc_v2_layout::read_v2_range_from_handle(
                        &mut v2_file,
                        &parsed.chunks,
                        lv_s,
                        lv.disk_len,
                    )
                    .map_err(|e| anyhow::anyhow!("tex[{ti}] Cat D lv[{}] read failed: {e}", lv.level_idx))?;
                    assert_level_chunks_strictly_contained(
                        ti,
                        &format!("cat_d_4kb_lv[{}]", lv.level_idx),
                        lv_s,
                        lv_e,
                        &tr.rds5_chunk_indices,
                        &tr.rds5_chunk_uncomp_ranges,
                    )?;
                    tex_levels += 1;
                    tex_chunks += tr.rds5_chunk_indices.len();
                    lut_summary.push(format!("lut[{}]={}", lv.lut_idx, lv.disk_len));

                    // Verify every mip inside this level AND zero gaps/tails
                    let mut mip_spans: Vec<(usize, usize)> = Vec::new();
                    for m in lv.mip_start..lv.mip_end {
                        let rel_m = layout.mip_off[m as usize]
                            .checked_sub(lv.rel_off)
                            .context("Cat D mip precedes level rel_off")?;
                        let fp = &layout.linear.subs[m as usize];
                        anyhow::ensure!(rel_m % 512 == 0, "Cat D sub offset not 512B aligned");
                        anyhow::ensure!(fp.row_pitch % 256 == 0, "row_pitch not 256B aligned");
                        let exp_sub = ref_subs.map(|v| &v[m as usize]);
                        let (vb, pb) = verify_subresource_in_buf(
                            ti,
                            lv.level_idx,
                            0,
                            m,
                            &tr.data,
                            rel_m,
                            fp.row_pitch as usize,
                            fp.row_size_bytes as usize,
                            fp.num_rows as usize,
                            fp.fp_depth as usize,
                            exp_sub,
                        )?;
                        tex_subs += 1;
                        tex_valid += vb;
                        tex_pad += pb;
                        mip_spans.push((rel_m, rel_m + fp.sub_exact_bytes as usize));
                    }
                    mip_spans.sort_by_key(|&(s, _)| s);
                    let mut pad_cur = 0usize;
                    for (ms, me) in mip_spans {
                        if ms > pad_cur {
                            let gap = &tr.data[pad_cur..ms];
                            if let Some(pos) = gap.iter().position(|&b| b != 0) {
                                bail!("NON-ZERO CAT-D GAP PADDING tex[{ti}] lv[{}] off={}: {:#04x}", lv.level_idx, pad_cur + pos, gap[pos]);
                            }
                            tex_pad += gap.len();
                        }
                        pad_cur = me;
                    }
                    if pad_cur < tr.data.len() {
                        let tail = &tr.data[pad_cur..];
                        if let Some(pos) = tail.iter().position(|&b| b != 0) {
                            bail!("NON-ZERO CAT-D TAIL PADDING tex[{ti}] lv[{}] off={}: {:#04x}", lv.level_idx, pad_cur + pos, tail[pos]);
                        }
                        tex_pad += tail.len();
                    }
                }
                ("stream_4kb_2d", format!("levels=[{}]", lut_summary.join(",")))
            } else {
                let tr = pc_v2_layout::read_v2_range_from_handle(
                    &mut v2_file,
                    &parsed.chunks,
                    u_off,
                    exp_len,
                )
                .map_err(|e| anyhow::anyhow!("tex[{ti}] 4KB read failed: {e}"))?;
                assert_level_chunks_strictly_contained(
                    ti,
                    "linear_4kb",
                    u_off,
                    u_off + exp_len as u64,
                    &tr.rds5_chunk_indices,
                    &tr.rds5_chunk_uncomp_ranges,
                )?;
                tex_levels += 1;
                tex_chunks += tr.rds5_chunk_indices.len();

                let mut mip_spans: Vec<(usize, usize)> = Vec::with_capacity(desc.mips as usize);
                for (m, fp) in layout.linear.subs.iter().enumerate() {
                    let rel_m = layout.mip_off[m];
                    anyhow::ensure!(rel_m % 512 == 0, "sub offset not 512B aligned");
                    anyhow::ensure!(fp.row_pitch % 256 == 0, "row_pitch not 256B aligned");
                    let exp_sub = ref_subs.map(|v| &v[m]);
                    let (vb, pb) = verify_subresource_in_buf(
                        ti,
                        0,
                        fp.slice,
                        fp.mip,
                        &tr.data,
                        rel_m,
                        fp.row_pitch as usize,
                        fp.row_size_bytes as usize,
                        fp.num_rows as usize,
                        fp.fp_depth as usize,
                        exp_sub,
                    )?;
                    tex_subs += 1;
                    tex_valid += vb;
                    tex_pad += pb;
                    mip_spans.push((rel_m, rel_m + fp.sub_exact_bytes as usize));
                }
                mip_spans.sort_by_key(|&(s, _)| s);
                let mut pad_cur = 0usize;
                for (ms, me) in mip_spans {
                    if ms > pad_cur {
                        let gap = &tr.data[pad_cur..ms];
                        if let Some(pos) = gap.iter().position(|&b| b != 0) {
                            bail!("NON-ZERO 4KB GAP PADDING tex[{ti}] off={}: {:#04x}", pad_cur + pos, gap[pos]);
                        }
                        tex_pad += gap.len();
                    }
                    pad_cur = me;
                }
                if pad_cur < tr.data.len() {
                    let tail_pad = &tr.data[pad_cur..];
                    if let Some(pos) = tail_pad.iter().position(|&b| b != 0) {
                        bail!(
                            "NON-ZERO 4KB TAIL PADDING tex[{ti}] off={}: {:#04x}",
                            pad_cur + pos,
                            tail_pad[pos]
                        );
                    }
                    tex_pad += tail_pad.len();
                }
                let narrow_cnt = layout.linear.subs.iter().filter(|s| s.row_size_bytes < 256).count();
                (
                    if desc.dimension == PcTexDim::Tex3d {
                        "linear_4kb_3d"
                    } else {
                        "linear_4kb_2d"
                    },
                    format!("coarsest_span={}B narrow_subs={narrow_cnt}", exp_len),
                )
            }
        };

        total_levels += tex_levels;
        total_subs += tex_subs;
        total_valid += tex_valid;
        total_pad += tex_pad;
        rows.push(VerifiedV2TexRow {
            index: ti,
            kind,
            dim: from_pc_dim(desc.dimension),
            width: desc.width,
            height: desc.height,
            depth_or_array: desc.depth_or_array,
            mips: desc.mips,
            format: desc.format,
            u_off,
            u_len,
            levels_checked: tex_levels,
            rds5_chunks_touched: tex_chunks,
            subs_checked: tex_subs,
            valid_bytes_checked: tex_valid,
            padding_bytes_checked: tex_pad,
            detail,
        });
    }

    Ok(VerifyTtpfV2Summary {
        file_bytes,
        sha256,
        uncomp_total: parsed.uncomp_total,
        rds5_chunks: parsed.chunks.len(),
        textures_checked: rows.len(),
        levels_checked: total_levels,
        subs_checked: total_subs,
        valid_bytes_checked: total_valid,
        padding_bytes_checked: total_pad,
        compared_against_orig: references.is_some(),
        pc_lut32: parsed.pc_lut32,
        rows,
    })
}

/// Fast multi-threaded full-pack verifier: validates RDS5/ETPF(0x52)/G6T2/pc_lut32/all descriptors/
/// zero gaps & overlaps, then verifies EVERY texture level in parallel (decompressing every RDS5
/// chunk, asserting zero cross-level straddling, 256B/512B/64KiB alignment, and zeroed row/tail padding).
pub fn verify_ttpf_v2_file_parallel(v2_path: &Path, threads: usize) -> Result<VerifyTtpfV2Summary> {
    let file_bytes = std::fs::metadata(v2_path)?.len();
    let parsed = pc_v2_layout::open_and_validate_pc_v2_ttpf(v2_path)
        .map_err(|e| anyhow::anyhow!("PC v2 validation rejected {}: {e}", v2_path.display()))?;
    let tex_count = parsed.etpf_descs.len();
    let n_workers = threads.max(1).min(tex_count.max(1));
    let per_worker = tex_count.div_ceil(n_workers);

    let worker_stats: Vec<Result<(usize, usize, usize, usize)>> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(n_workers);
        for w in 0..n_workers {
            let start = w * per_worker;
            let end = ((w + 1) * per_worker).min(tex_count);
            if start >= end {
                continue;
            }
            let parsed_ref = &parsed;
            handles.push(scope.spawn(move || -> Result<(usize, usize, usize, usize)> {
                let mut f = File::open(v2_path)?;
                let mut w_levels = 0usize;
                let mut w_subs = 0usize;
                let mut w_valid = 0usize;
                let mut w_pad = 0usize;
                for ti in start..end {
                    let (lo, hi) = parsed_ref.etpf_descs[ti];
                    let (desc, is_64kb_d, bit59, u_off) =
                        pc_v2_layout::decode_etpf_desc_pure(lo, hi)
                            .map_err(|e| anyhow::anyhow!("tex[{ti}] decode failed: {e}"))?;
                    let (span_s, span_e) = parsed_ref.tex_uncomp_spans[ti];
                    anyhow::ensure!(span_s == u_off && u_off % 4096 == 0);
                    let u_len = span_e - span_s;

                    if is_64kb_d {
                        let disk = pc_v2_layout::compute_pc_v2_sparse_disk_layout(&desc, lo)
                            .map_err(|e| anyhow::anyhow!("tex[{ti}] sparse layout: {e}"))?;
                        anyhow::ensure!(u_len == disk.total_bytes as u64 && u_len % 65536 == 0);
                        if disk.slices > 1 {
                            for ent in &disk.disk_entries {
                                let lv_s = u_off + ent.disk_rel_off as u64;
                                let lv_e = lv_s + ent.disk_total_bytes as u64;
                                let tr = pc_v2_layout::read_v2_range_from_handle(
                                    &mut f,
                                    &parsed_ref.chunks,
                                    lv_s,
                                    ent.disk_total_bytes,
                                )
                                .map_err(|e| anyhow::anyhow!("tex[{ti}] arr_ent[{}]: {e}", ent.entry_idx))?;
                                assert_level_chunks_strictly_contained(
                                    ti,
                                    "array_entry",
                                    lv_s,
                                    lv_e,
                                    &tr.rds5_chunk_indices,
                                    &tr.rds5_chunk_uncomp_ranges,
                                )?;
                                w_levels += 1;
                                for s in 0..disk.slices {
                                    let s_base = (s as usize) * ent.part_bytes_per_slice;
                                    for m in ent.mip_start..ent.mip_end {
                                        let rel_m = disk.mip_off_in_slice[m as usize] - ent.off_in_slice;
                                        let fp = disk.linear.slice0_sub(m);
                                        let (vb, pb) = verify_subresource_in_buf(
                                            ti,
                                            ent.entry_idx,
                                            s,
                                            m,
                                            &tr.data,
                                            s_base + rel_m,
                                            fp.row_pitch as usize,
                                            fp.row_size_bytes as usize,
                                            fp.num_rows as usize,
                                            fp.fp_depth as usize,
                                            None,
                                        )?;
                                        w_subs += 1;
                                        w_valid += vb;
                                        w_pad += pb;
                                    }
                                }
                            }
                        } else {
                            for slot in &disk.canon_slots {
                                let lv_s = u_off + slot.off_in_slice as u64;
                                let lv_e = lv_s + slot.bytes_per_slice as u64;
                                let tr = pc_v2_layout::read_v2_range_from_handle(
                                    &mut f,
                                    &parsed_ref.chunks,
                                    lv_s,
                                    slot.bytes_per_slice,
                                )
                                .map_err(|e| anyhow::anyhow!("tex[{ti}] slot[{}]: {e}", slot.slot_idx))?;
                                assert_level_chunks_strictly_contained(
                                    ti,
                                    "sparse_slot",
                                    lv_s,
                                    lv_e,
                                    &tr.rds5_chunk_indices,
                                    &tr.rds5_chunk_uncomp_ranges,
                                )?;
                                w_levels += 1;
                                for m in slot.mip_start..slot.mip_end {
                                    let rel_m = disk.mip_off_in_slice[m as usize] - slot.off_in_slice;
                                    let fp = disk.linear.slice0_sub(m);
                                    let (vb, pb) = verify_subresource_in_buf(
                                        ti,
                                        slot.slot_idx,
                                        0,
                                        m,
                                        &tr.data,
                                        rel_m,
                                        fp.row_pitch as usize,
                                        fp.row_size_bytes as usize,
                                        fp.num_rows as usize,
                                        fp.fp_depth as usize,
                                        None,
                                    )?;
                                    w_subs += 1;
                                    w_valid += vb;
                                    w_pad += pb;
                                }
                            }
                        }
                    } else if bit59 {
                        let (levels, tot_len) = pc_v2_layout::compute_pc_v2_bit59_levels(
                            &desc,
                            lo,
                            hi,
                            &parsed_ref.pc_lut32,
                        )
                        .map_err(|e| anyhow::anyhow!("tex[{ti}] bit59 layout: {e}"))?;
                        anyhow::ensure!(u_len == tot_len as u64);
                        for lv in &levels {
                            let lv_s = u_off + lv.rel_off as u64;
                            let lv_e = lv_s + lv.disk_len as u64;
                            let tr = pc_v2_layout::read_v2_range_from_handle(
                                &mut f,
                                &parsed_ref.chunks,
                                lv_s,
                                lv.disk_len,
                            )
                            .map_err(|e| anyhow::anyhow!("tex[{ti}] bit59 lv[{}]: {e}", lv.level_idx))?;
                            assert_level_chunks_strictly_contained(
                                ti,
                                "bit59_lv",
                                lv_s,
                                lv_e,
                                &tr.rds5_chunk_indices,
                                &tr.rds5_chunk_uncomp_ranges,
                            )?;
                            w_levels += 1;
                            for fp in &lv.linear.subs {
                                let (vb, pb) = verify_subresource_in_buf(
                                    ti,
                                    lv.level_idx,
                                    fp.slice,
                                    fp.mip,
                                    &tr.data,
                                    fp.offset as usize,
                                    fp.row_pitch as usize,
                                    fp.row_size_bytes as usize,
                                    fp.num_rows as usize,
                                    fp.fp_depth as usize,
                                    None,
                                )?;
                                w_subs += 1;
                                w_valid += vb;
                                w_pad += pb;
                            }
                            let tail_pad = &tr.data[lv.linear.total_bytes as usize..];
                            anyhow::ensure!(
                                tail_pad.iter().all(|&b| b == 0),
                                "NON-ZERO BIT59 TAIL PADDING tex[{ti}]"
                            );
                            w_pad += tail_pad.len();
                        }
                    } else {
                        let layout = pc_v2_layout::compute_pc_v2_4kb_coarsest_layout(&desc)
                            .map_err(|e| anyhow::anyhow!("tex[{ti}] 4KB coarsest layout: {e}"))?;
                        let exp_len = layout.total_bytes;
                        anyhow::ensure!(u_len == exp_len as u64);
                        if (hi & ETPF_HI_LUT_MASK) != 0 {
                            let levels = pc_v2_layout::compute_pc_v2_4kb_streaming_levels(
                                &layout,
                                lo,
                                hi,
                                &parsed_ref.pc_lut32,
                            )
                            .map_err(|e| anyhow::anyhow!("tex[{ti}] Cat D levels: {e}"))?;
                            for lv in &levels {
                                let lv_s = u_off + lv.rel_off as u64;
                                let lv_e = lv_s + lv.disk_len as u64;
                                let tr = pc_v2_layout::read_v2_range_from_handle(
                                    &mut f,
                                    &parsed_ref.chunks,
                                    lv_s,
                                    lv.disk_len,
                                )
                                .map_err(|e| anyhow::anyhow!("tex[{ti}] Cat D lv[{}]: {e}", lv.level_idx))?;
                                assert_level_chunks_strictly_contained(
                                    ti,
                                    "cat_d_4kb_lv",
                                    lv_s,
                                    lv_e,
                                    &tr.rds5_chunk_indices,
                                    &tr.rds5_chunk_uncomp_ranges,
                                )?;
                                w_levels += 1;
                                let mut mip_spans: Vec<(usize, usize)> = Vec::new();
                                for m in lv.mip_start..lv.mip_end {
                                    let rel_m = layout.mip_off[m as usize] - lv.rel_off;
                                    let fp = &layout.linear.subs[m as usize];
                                    let (vb, pb) = verify_subresource_in_buf(
                                        ti,
                                        lv.level_idx,
                                        0,
                                        m,
                                        &tr.data,
                                        rel_m,
                                        fp.row_pitch as usize,
                                        fp.row_size_bytes as usize,
                                        fp.num_rows as usize,
                                        fp.fp_depth as usize,
                                        None,
                                    )?;
                                    w_subs += 1;
                                    w_valid += vb;
                                    w_pad += pb;
                                    mip_spans.push((rel_m, rel_m + fp.sub_exact_bytes as usize));
                                }
                                mip_spans.sort_by_key(|&(s, _)| s);
                                let mut pad_cur = 0usize;
                                for (ms, me) in mip_spans {
                                    if ms > pad_cur {
                                        let gap = &tr.data[pad_cur..ms];
                                        anyhow::ensure!(
                                            gap.iter().all(|&b| b == 0),
                                            "NON-ZERO CAT-D GAP PADDING tex[{ti}]"
                                        );
                                        w_pad += gap.len();
                                    }
                                    pad_cur = me;
                                }
                                if pad_cur < tr.data.len() {
                                    let tail = &tr.data[pad_cur..];
                                    anyhow::ensure!(
                                        tail.iter().all(|&b| b == 0),
                                        "NON-ZERO CAT-D TAIL PADDING tex[{ti}]"
                                    );
                                    w_pad += tail.len();
                                }
                            }
                        } else {
                            let tr = pc_v2_layout::read_v2_range_from_handle(
                                &mut f,
                                &parsed_ref.chunks,
                                u_off,
                                exp_len,
                            )
                            .map_err(|e| anyhow::anyhow!("tex[{ti}] 4KB read: {e}"))?;
                            assert_level_chunks_strictly_contained(
                                ti,
                                "linear_4kb",
                                u_off,
                                u_off + exp_len as u64,
                                &tr.rds5_chunk_indices,
                                &tr.rds5_chunk_uncomp_ranges,
                            )?;
                            w_levels += 1;
                            let mut mip_spans: Vec<(usize, usize)> = Vec::with_capacity(desc.mips as usize);
                            for (m, fp) in layout.linear.subs.iter().enumerate() {
                                let rel_m = layout.mip_off[m];
                                let (vb, pb) = verify_subresource_in_buf(
                                    ti,
                                    0,
                                    fp.slice,
                                    fp.mip,
                                    &tr.data,
                                    rel_m,
                                    fp.row_pitch as usize,
                                    fp.row_size_bytes as usize,
                                    fp.num_rows as usize,
                                    fp.fp_depth as usize,
                                    None,
                                )?;
                                w_subs += 1;
                                w_valid += vb;
                                w_pad += pb;
                                mip_spans.push((rel_m, rel_m + fp.sub_exact_bytes as usize));
                            }
                            mip_spans.sort_by_key(|&(s, _)| s);
                            let mut pad_cur = 0usize;
                            for (ms, me) in mip_spans {
                                if ms > pad_cur {
                                    let gap = &tr.data[pad_cur..ms];
                                    anyhow::ensure!(
                                        gap.iter().all(|&b| b == 0),
                                        "NON-ZERO 4KB GAP PADDING tex[{ti}]"
                                    );
                                    w_pad += gap.len();
                                }
                                pad_cur = me;
                            }
                            if pad_cur < tr.data.len() {
                                let tail_pad = &tr.data[pad_cur..];
                                anyhow::ensure!(
                                    tail_pad.iter().all(|&b| b == 0),
                                    "NON-ZERO 4KB TAIL PADDING tex[{ti}]"
                                );
                                w_pad += tail_pad.len();
                            }
                        }
                    }
                }
                Ok((w_levels, w_subs, w_valid, w_pad))
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let mut total_levels = 0usize;
    let mut total_subs = 0usize;
    let mut total_valid = 0usize;
    let mut total_pad = 0usize;
    for res in worker_stats {
        let (l, s, v, p) = res?;
        total_levels += l;
        total_subs += s;
        total_valid += v;
        total_pad += p;
    }

    Ok(VerifyTtpfV2Summary {
        file_bytes,
        sha256: String::new(),
        uncomp_total: parsed.uncomp_total,
        rds5_chunks: parsed.chunks.len(),
        textures_checked: tex_count,
        levels_checked: total_levels,
        subs_checked: total_subs,
        valid_bytes_checked: total_valid,
        padding_bytes_checked: total_pad,
        compared_against_orig: false,
        pc_lut32: parsed.pc_lut32,
        rows: Vec::new(),
    })
}

/// Formats a human- and machine-readable verification summary report (also printed by CLI).
pub fn format_verify_v2_report(v2_path: &Path, s: &VerifyTtpfV2Summary) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "PC_V2_VERIFY_HEADER path={} bytes={} sha256={} marker={:#04x} g6t2_ver=2 uncomp_total={} rds5_chunks={} compared_orig={}",
        v2_path.display(),
        s.file_bytes,
        s.sha256,
        ETPF_PC_NATIVE_V2_MARKER,
        s.uncomp_total,
        s.rds5_chunks,
        s.compared_against_orig
    );
    let _ = writeln!(
        out,
        "PC_V2_LUT32_EXT slot29={} slot30={} slot31={}",
        s.pc_lut32[29], s.pc_lut32[30], s.pc_lut32[31]
    );
    for r in &s.rows {
        let _ = writeln!(
            out,
            "  tex[{:02}] kind={:<18} dim={:?} {}x{}x{} m={} fmt={} u_off={:#x} u_len={} levels={} chunks={} subs={} valid_bytes={} pad_zero_bytes={} {}",
            r.index,
            r.kind,
            r.dim,
            r.width,
            r.height,
            r.depth_or_array,
            r.mips,
            r.format,
            r.u_off,
            r.u_len,
            r.levels_checked,
            r.rds5_chunks_touched,
            r.subs_checked,
            r.valid_bytes_checked,
            r.padding_bytes_checked,
            r.detail
        );
    }
    let _ = writeln!(
        out,
        "PC_V2_VERIFY_PASS textures={} levels={} subs={} valid_bytes={} pad_zero_bytes={}",
        s.textures_checked,
        s.levels_checked,
        s.subs_checked,
        s.valid_bytes_checked,
        s.padding_bytes_checked
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cook_ttpf::{
        cook_ttpf_file, is_valid_cooked_ttpf_header, scatter_64kb_array_slice_major_to_disk,
    };
    use crate::pc_v2_layout::{
        ETPF_LEGACY_V1_MARKER, ETPF_MAX_OFFSET_4K, V2RejectReason, compute_file_sha256_and_len,
        open_and_validate_pc_v2_ttpf,
    };
    use crate::rpf9::zlib_compress;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Test-only deterministic synthetic raw Xbox `.ttpf` (`ETPF[7]=0x00`) builder tiled via
    /// `addrlib::Layout::tile` together with independent pre-tiled reference ground truth.
    /// NOT compiled into release `rpf9_cooker.exe`!
    fn build_synthetic_raw_xbox_fixture(
        out_raw_xbox_path: &Path,
    ) -> Result<Vec<ReferenceTexture>> {

    fn make_etpf_lo(
        dim: Dimension,
        w: u32,
        h: u32,
        d_or_arr: u32,
        m0: u32,
        m1: u32,
        fmt: u32,
        is_64kb: bool,
        bit59: bool,
    ) -> u64 {
        let dim_bits: u64 = match dim {
            Dimension::Tex1d => 0,
            Dimension::Tex2d => 1,
            Dimension::Tex3d => 3,
        };
        let mut lo = ((w - 1) as u64 & 0x3FFF)
            | ((((h - 1) as u64) & 0x3FFF) << 14)
            | (((m0 as u64) & 0xF) << 28)
            | (((m1 as u64) & 0x7) << 32)
            | (((fmt as u64) & 0x7F) << 35)
            | ((((d_or_arr - 1) as u64) & 0x7FF) << 42)
            | ((dim_bits & 0x3) << 53);
        if !is_64kb {
            lo |= 1u64 << 56;
        }
        if bit59 {
            lo |= 1u64 << 59;
        }
        lo
    }

    /// Generates unique non-zero tight payload bytes keyed by `(tex_idx, level_idx, slice, mip, z, y, x)`.
    fn synth_tight_sub(
        tex_idx: usize,
        level_idx: usize,
        slice: u32,
        mip: u32,
        row_bytes: usize,
        rows: usize,
        depth: usize,
    ) -> ReferenceSubresource {
        let mut tight = vec![0u8; row_bytes * rows * depth];
        for z in 0..depth {
            for y in 0..rows {
                let row_off = (z * rows + y) * row_bytes;
                for x in 0..row_bytes {
                    let h = (tex_idx as u32)
                        .wrapping_mul(131)
                        ^ (level_idx as u32).wrapping_mul(97)
                        ^ slice.wrapping_mul(73)
                        ^ mip.wrapping_mul(41)
                        ^ (z as u32).wrapping_mul(29)
                        ^ (y as u32).wrapping_mul(19)
                        ^ (x as u32).wrapping_mul(7)
                        ^ 0x5A;
                    let b = (h ^ (h >> 8)) as u8;
                    tight[row_off + x] = if b == 0 { 0xA5 } else { b };
                }
            }
        }
        ReferenceSubresource {
            slice,
            mip,
            row_bytes,
            rows,
            depth,
            tight_bytes: tight,
        }
    }

    fn tile_level_to_xbox(
        tex_idx: usize,
        level_idx: usize,
        desc: &TextureDesc,
        xbox_tex: &Texture,
    ) -> Result<(Vec<u8>, Vec<ReferenceSubresource>)> {
        let layout = &xbox_tex.planes[0].layout;
        let fmt = addrlib::format(desc.format).context("unknown fixture format")?;
        let bpe = fmt.bytes as usize;
        let slices = if desc.dimension == Dimension::Tex3d {
            1
        } else {
            desc.depth_or_array.max(1)
        };
        let mips = layout.mips.len() as u32;
        let mut tiled = vec![0u8; xbox_tex.size as usize];
        let mut refs = Vec::with_capacity((slices * mips) as usize);
        for s in 0..slices {
            for m in 0..mips {
                let mip = &layout.mips[m as usize];
                let row_bytes = mip.width as usize * bpe;
                let rows = mip.height as usize;
                let depth = mip.depth as usize;
                let sub = synth_tight_sub(tex_idx, level_idx, s, m, row_bytes, rows, depth);
                let slice_pitch = row_bytes * rows;
                layout
                    .tile(&mut tiled, m, s, &sub.tight_bytes, row_bytes, slice_pitch)
                    .map_err(|e| anyhow::anyhow!("addrlib::tile tex[{tex_idx}] s={s} m={m} failed: {e:?}"))?;
                refs.push(sub);
            }
        }
        Ok((tiled, refs))
    }

    // 8 distinct non-empty textures covering EVERY R2-09 category:
    //  0: 4KB Cat C ordinary non-sparse BC1 with narrow mips (<256B/row across all 7 mips)
    //  1: 4KB Cat C uncompressed RGBA8 spanning >=256B wide rows AND <256B narrow rows
    //  2: 64KB single-slice sparse BC7 (standard slots + packed tail with narrow mips)
    //  3: 64KB single-slice non-square sparse BC1 (2048x512, standard/tail boundary & narrow tail)
    //  4: 64KB multi-slice array BC1 (512x512x3 m1=1 < canon_std=2, level-entry-major slice order)
    //  5: 4KB Cat B bit59=1 3-level packed cubemap BC7 (128x128x6 m=8 -> global LUT [8,11,14])
    //  6: 4KB Cat C 3D volume texture R16F (16x16x8 m=3, depth slices + narrow rows)
    //  7: 4KB Cat D bit59=0 has_lut=1 4-level streaming BC7 (512x512 m0=5 m1=3 n4k=2 -> [8K,16K,64K,256K])
    struct Spec {
        dim: Dimension,
        w: u32,
        h: u32,
        d_or_arr: u32,
        m0: u32,
        m1: u32,
        fmt: u32,
        is_64kb: bool,
        bit59: bool,
        cat_d_xbox_luts: &'static [usize],
    }
    let specs = [
        Spec { dim: Dimension::Tex2d, w: 64, h: 64, d_or_arr: 1, m0: 7, m1: 0, fmt: 71, is_64kb: false, bit59: false, cat_d_xbox_luts: &[] },
        Spec { dim: Dimension::Tex2d, w: 128, h: 64, d_or_arr: 1, m0: 8, m1: 0, fmt: 28, is_64kb: false, bit59: false, cat_d_xbox_luts: &[] },
        Spec { dim: Dimension::Tex2d, w: 1024, h: 1024, d_or_arr: 1, m0: 8, m1: 3, fmt: 98, is_64kb: true, bit59: false, cat_d_xbox_luts: &[] },
        Spec { dim: Dimension::Tex2d, w: 2048, h: 512, d_or_arr: 1, m0: 6, m1: 3, fmt: 71, is_64kb: true, bit59: false, cat_d_xbox_luts: &[] },
        Spec { dim: Dimension::Tex2d, w: 512, h: 512, d_or_arr: 3, m0: 7, m1: 1, fmt: 71, is_64kb: true, bit59: false, cat_d_xbox_luts: &[] },
        Spec { dim: Dimension::Tex2d, w: 128, h: 128, d_or_arr: 6, m0: 6, m1: 2, fmt: 98, is_64kb: false, bit59: true, cat_d_xbox_luts: &[] },
        Spec { dim: Dimension::Tex3d, w: 16, h: 16, d_or_arr: 8, m0: 3, m1: 0, fmt: 54, is_64kb: false, bit59: false, cat_d_xbox_luts: &[] },
        Spec { dim: Dimension::Tex2d, w: 512, h: 512, d_or_arr: 1, m0: 5, m1: 3, fmt: 98, is_64kb: false, bit59: false, cat_d_xbox_luts: &[8192, 16384, 65536, 262144] },
    ];

    let tex_count = specs.len();
    let hdr_uncomp_len = ((16 + tex_count * 16 + 4095) & !4095) as u64;
    let mut cur_u = hdr_uncomp_len;
    let mut descs_out: Vec<(u64, u64)> = Vec::with_capacity(tex_count);
    let mut raw_chunks_in: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut refs_out: Vec<ReferenceTexture> = Vec::with_capacity(tex_count);

    for (ti, sp) in specs.iter().enumerate() {
        let mut lo = make_etpf_lo(
            sp.dim,
            sp.w,
            sp.h,
            sp.d_or_arr,
            sp.m0,
            sp.m1,
            sp.fmt,
            sp.is_64kb,
            sp.bit59,
        );
        if !sp.cat_d_xbox_luts.is_empty() {
            // Set realistic n4k=2 on Cat D 512x512 BC7 (matches ttdb_peds_1_3[2015])
            lo = (lo & !(7u64 << 56)) | (2u64 << 56);
        }
        let mut hi = (cur_u / 4096) & ETPF_MAX_OFFSET_4K;
        if !sp.cat_d_xbox_luts.is_empty() {
            for (k, &lv_sz) in sp.cat_d_xbox_luts.iter().enumerate() {
                let lut_idx = pc_v2_layout::TTPF_4KB_LEVEL_SIZE_LUT
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, v)| **v == lv_sz)
                    .map(|(i, _)| i)
                    .unwrap();
                hi |= ((lut_idx as u64) & 0x1F) << (21 + 5 * k);
            }
        }

        if sp.bit59 {
            let entry_count = (sp.m1 + u32::from(sp.m0 > 0)) as usize;
            let mut xbox_buf = Vec::new();
            let mut level_refs = Vec::with_capacity(entry_count);
            for k in 0..entry_count {
                let mip_shift = (entry_count - 1 - k) as u32;
                let sh_desc = TextureDesc {
                    dimension: sp.dim,
                    width: (sp.w >> mip_shift).max(1),
                    height: (sp.h >> mip_shift).max(1),
                    depth_or_array: sp.d_or_arr,
                    mips: (sp.m0 + sp.m1) - mip_shift,
                    format: sp.fmt,
                    samples: 1,
                    swizzle: Swizzle::SW_4KB_S,
                };
                let sh_tex = Texture::new(&sh_desc)
                    .map_err(|e| anyhow::anyhow!("fixture bit59 addrlib failed: {e:?}"))?;
                let xbox_sz = sh_tex.size as usize;
                let aligned_xbox = pc_v2_layout::align_pc_v2_4kb_span(xbox_sz as u64);
                let lut_idx = pc_v2_layout::TTPF_4KB_LEVEL_SIZE_LUT
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, v)| **v == aligned_xbox)
                    .map(|(i, _)| i)
                    .with_context(|| format!("fixture bit59 level[{k}] size {aligned_xbox} not in Xbox LUT"))?;
                hi |= ((lut_idx as u64) & 0x1F) << (21 + 5 * k);
                let (tiled, sub_refs) = tile_level_to_xbox(ti, k, &sh_desc, &sh_tex)?;
                let mut padded = vec![0u8; aligned_xbox];
                padded[..tiled.len()].copy_from_slice(&tiled);
                xbox_buf.extend_from_slice(&padded);
                level_refs.push(sub_refs);
            }
            let etex = decode_etpf_desc(ti, lo, hi).context("fixture decode_etpf_desc bit59")?;
            anyhow::ensure!(etex.disk_span_bytes()? as usize == xbox_buf.len());
            raw_chunks_in.push((cur_u, xbox_buf));
            cur_u += etex.disk_span_bytes()?;
            descs_out.push((lo, hi));
            refs_out.push(ReferenceTexture {
                desc: etex.desc,
                levels: level_refs,
            });
        } else {
            let etex = decode_etpf_desc(ti, lo, hi).context("fixture decode_etpf_desc")?;
            let (tiled_slice_major, sub_refs) = tile_level_to_xbox(ti, 0, &etex.desc, &etex.xbox_tex)?;
            let xbox_disk = if let Some(entries) = compute_64kb_array_level_entries(&etex)? {
                scatter_64kb_array_slice_major_to_disk(&etex, &entries, &tiled_slice_major)?
            } else {
                tiled_slice_major
            };
            anyhow::ensure!(xbox_disk.len() == etex.xbox_tex.size as usize);
            // Split large source textures into 256 KiB source chunks to exercise multi-chunk RDS5 reading
            let mut pos = 0usize;
            while pos < xbox_disk.len() {
                let take = (xbox_disk.len() - pos).min(MAX_V2_CHUNK_UNCOMP);
                raw_chunks_in.push((cur_u + pos as u64, xbox_disk[pos..pos + take].to_vec()));
                pos += take;
            }
            cur_u += xbox_disk.len() as u64;
            descs_out.push((lo, hi));
            refs_out.push(ReferenceTexture {
                desc: etex.desc,
                levels: vec![sub_refs],
            });
        }
    }

    let uncomp_total = cur_u;
    let mut etpf_hdr = vec![0u8; hdr_uncomp_len as usize];
    etpf_hdr[0..4].copy_from_slice(ETPF_MAGIC);
    etpf_hdr[4..8].copy_from_slice(&0x0000_027au32.to_le_bytes()); // raw Xbox marker 0x00!
    etpf_hdr[8..12].copy_from_slice(&(tex_count as u32).to_le_bytes());
    // Populate realistic RAGE chunk-0 extra metadata (`etpf_hdr[12..16]` + hash/name table after desc_end)
    etpf_hdr[12..16].copy_from_slice(&0x0000_0420u32.to_le_bytes());
    for (i, &(lo, hi)) in descs_out.iter().enumerate() {
        let o = 16 + i * 16;
        etpf_hdr[o..o + 8].copy_from_slice(&lo.to_le_bytes());
        etpf_hdr[o + 8..o + 16].copy_from_slice(&hi.to_le_bytes());
    }
    let desc_end = 16 + tex_count * 16;
    for j in 0..256usize {
        etpf_hdr[desc_end + j] = ((j * 37 + 0x5Au32 as usize) & 0xFF) as u8;
    }

    let cnt = 1 + raw_chunks_in.len() + 1;
    let idx_area_end = 16 + cnt * 8 + 16;
    let c0_file_off = ((idx_area_end + 255) & !255) as u64;
    if let Some(parent) = out_raw_xbox_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = File::create(out_raw_xbox_path)?;
    f.write_all(&vec![0u8; c0_file_off as usize])?;

    let mut idx = vec![0u64; cnt];
    let zeros_256 = [0u8; 256];
    let c0_aligned = (etpf_hdr.len() + 255) & !255;
    let c0_pad = c0_aligned - etpf_hdr.len();
    f.write_all(&etpf_hdr)?;
    if c0_pad > 0 {
        f.write_all(&zeros_256[..c0_pad])?;
    }
    idx[0] = ((c0_file_off / 256) & 0x03FF_FFFF) | (((c0_pad as u64) & 0xFFF) << 52);
    let mut cursor = c0_file_off + c0_aligned as u64;

    for (ci, (u_off, raw_seg)) in raw_chunks_in.iter().enumerate() {
        // Mix raw (codec4=0) on chunk 0 and zlib (codec4=8) when smaller on remaining chunks
        let comp = zlib_compress(raw_seg, 1)?;
        let (codec4, bytes): (u8, &[u8]) = if ci == 0 || comp.len() >= raw_seg.len() {
            (0, raw_seg)
        } else {
            (8, &comp)
        };
        let aligned = (bytes.len() + 255) & !255;
        let pad = aligned - bytes.len();
        f.write_all(bytes)?;
        if pad > 0 {
            f.write_all(&zeros_256[..pad])?;
        }
        idx[1 + ci] = ((cursor / 256) & 0x03FF_FFFF)
            | (((codec4 as u64) & 0xF) << 26)
            | (((*u_off / 4096) & 0x3F_FFFF) << 30)
            | (((pad as u64) & 0xFFF) << 52);
        cursor += aligned as u64;
    }
    idx[cnt - 1] = ((cursor / 256) & 0x03FF_FFFF) | (((uncomp_total / 4096) & 0x3F_FFFF) << 30);

    let mut rds5_hdr = [0u8; 16];
    rds5_hdr[0..4].copy_from_slice(RDS5_MAGIC);
    rds5_hdr[4..8].copy_from_slice(&(cnt as u32).to_le_bytes());
    rds5_hdr[8..16].copy_from_slice(&uncomp_total.to_le_bytes());
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&rds5_hdr)?;
    for &e in &idx {
        f.write_all(&e.to_le_bytes())?;
    }
    f.write_all(&etpf_hdr[0..16])?;
    f.flush()?;
    Ok(refs_out)
}

    static V2_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let id = V2_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!(
            "rpf9_cooker_v2_test_{}_{}_{}",
            std::process::id(),
            id,
            tag
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Full R52 end-to-end synthetic fixture roundtrip + determinism + independent pre-tiled oracle check:
    /// - Builds a 7-texture non-empty raw Xbox `.ttpf` (0x00) covering:
    ///   ordinary 4KB BC1 narrow mips, RGBA8 wide+narrow mips, 64KB single sparse BC7 (std+tail),
    ///   64KB non-square sparse BC1, 64KB 3-slice array BC1 (m1<canon_std slice order),
    ///   bit59=1 3-level packed cubemap BC7 (allocating pc_lut32[29]=57344), and 4KB 3D R16F.
    /// - Runs `cook_ttpf_v2_file` twice (threads=1 vs threads=4) and proves byte-for-byte SHA-256 identity.
    /// - Independently re-opens the cooked v2 archive and verifies EVERY level/slice/mip/z/row byte
    ///   directly against the ORIGINAL pre-tiled synthetic fixture ground truth AND against `--orig`.
    #[test]
    fn r52_v2_cook_roundtrip_all_categories_reproducible_and_independent_readback() {
        let dir = temp_dir("roundtrip");
        let raw_path = dir.join("fixture_raw_xbox.ttpf");
        let v2_t1 = dir.join("out_v2_t1").join("fixture_pc_v2.ttpf");
        let v2_t4 = dir.join("out_v2_t4").join("fixture_pc_v2.ttpf");

        let pre_tiled_refs = build_synthetic_raw_xbox_fixture(&raw_path).unwrap();
        assert_eq!(pre_tiled_refs.len(), 8);

        let tables = bcpack::Tables::builtin().unwrap();
        let s1 = cook_ttpf_v2_file(&raw_path, &v2_t1, &tables, 1, 1).unwrap();
        let s4 = cook_ttpf_v2_file(&raw_path, &v2_t4, &tables, 1, 4).unwrap();

        assert_eq!(s1.textures_total, 8);
        assert_eq!(s1.textures_sparse_single, 2);
        assert_eq!(s1.textures_sparse_array, 1);
        assert_eq!(s1.textures_4kb_bit59, 1);
        assert_eq!(s1.textures_4kb_linear, 4);
        assert_eq!(s1.pc_lut32, PC_V2_GLOBAL_LUT32);
        assert_eq!(s1.sha256_out, s4.sha256_out);
        assert_eq!(s1.bytes_out, s4.bytes_out);
        assert_eq!(std::fs::read(&v2_t1).unwrap(), std::fs::read(&v2_t4).unwrap());
        // No staging temporary left behind
        assert!(!staging_tmp_path(&v2_t1).exists());

        // Independent read-back directly against pre-tiled fixture ground truth (NOT writer self-check!)
        let ver_ref = verify_ttpf_v2_against_references(&v2_t1, Some(&pre_tiled_refs)).unwrap();
        assert_eq!(ver_ref.textures_checked, 8);
        assert!(ver_ref.valid_bytes_checked > 1_500_000);
        assert!(ver_ref.padding_bytes_checked > 0);
        assert_eq!(ver_ref.pc_lut32, PC_V2_GLOBAL_LUT32);
        assert_eq!(ver_ref.sha256, s1.sha256_out);
        assert_eq!(ver_ref.rows[7].kind, "stream_4kb_2d");
        assert_eq!(ver_ref.rows[7].levels_checked, 4);

        // Also verify against independent `--orig` raw Xbox decode
        let ver_orig = verify_ttpf_v2_file(&v2_t1, Some(&raw_path), &tables).unwrap();
        assert_eq!(ver_orig.valid_bytes_checked, ver_ref.valid_bytes_checked);
        assert_eq!(ver_orig.subs_checked, ver_ref.subs_checked);

        // Prove that mutating a SINGLE payload byte inside a compressed/raw chunk is caught by independent readback
        // (verified by directly checking a 1-byte flip in pre_tiled_refs fails verify_ttpf_v2_against_references)
        let mut bad_refs = pre_tiled_refs.clone();
        bad_refs[4].levels[0][10].tight_bytes[3] ^= 0x01;
        let err_payload = verify_ttpf_v2_against_references(&v2_t1, Some(&bad_refs)).unwrap_err();
        assert!(
            err_payload.to_string().contains("PAYLOAD MISMATCH tex[4]"),
            "expected payload mismatch, got: {err_payload}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Verifies ALL required fail-closed rejections on tampered/legacy/invalid v2 archives AND
    /// failure-path atomicity (failed validation NEVER publishes dst or leaves .v2_tmp).
    #[test]
    fn r52_v2_rejects_legacy_version_lut_truncation_oob_overlap_and_preserves_atomicity() {
        let dir = temp_dir("rejects");
        let raw_path = dir.join("fixture_raw_xbox.ttpf");
        let v1_path = dir.join("fixture_legacy_0x50.ttpf");
        let v2_path = dir.join("fixture_pc_v2.ttpf");

        let _ = build_synthetic_raw_xbox_fixture(&raw_path).unwrap();
        let tables = bcpack::Tables::builtin().unwrap();

        // Default 0x50 path still outputs ETPF[7]=0x50
        cook_ttpf_file(&raw_path, &v1_path, &tables, 1, 2).unwrap();
        assert!(is_valid_cooked_ttpf_header(&v1_path));

        // Explicit v2 path outputs ETPF[7]=0x52, which legacy 0x50 validator MUST NOT mistake for completed 0x50!
        cook_ttpf_v2_file(&raw_path, &v2_path, &tables, 1, 2).unwrap();
        assert!(!is_valid_cooked_ttpf_header(&v2_path));

        // 1. Legacy 0x50 rejected by v2 validator AND refused as source by cook_ttpf_v2_file
        assert_eq!(
            open_and_validate_pc_v2_ttpf(&v1_path).err(),
            Some(V2RejectReason::LegacyV1Marker0x50)
        );
        let dst_from_v1 = dir.join("must_not_publish_from_v1.ttpf");
        assert!(cook_ttpf_v2_file(&v1_path, &dst_from_v1, &tables, 1, 1).is_err());
        assert!(!dst_from_v1.exists());
        assert!(!staging_tmp_path(&dst_from_v1).exists());

        // 2. Raw Xbox 0x00 rejected by v2 validator
        assert_eq!(
            open_and_validate_pc_v2_ttpf(&raw_path).err(),
            Some(V2RejectReason::RawXboxMarker0x00)
        );

        // 3. Failure-path atomicity: injected post-write verification failure must NOT publish dst_path
        //    and must leave any pre-existing dst_path byte-for-byte untouched!
        let atomic_new = dir.join("atomic_new_must_not_exist.ttpf");
        let fail_hook = |_p: &Path| -> Result<()> { bail!("INJECTED_POST_VERIFY_FAIL") };
        assert!(
            cook_ttpf_v2_file_with_hooks(
                &raw_path,
                &atomic_new,
                None,
                &tables,
                1,
                1,
                Some(&fail_hook),
                None,
            )
            .is_err()
        );
        assert!(!atomic_new.exists());
        assert!(!staging_tmp_path(&atomic_new).exists());

        let atomic_existing = dir.join("atomic_existing_sentinel.ttpf");
        std::fs::write(&atomic_existing, b"EXISTING_SENTINEL_BYTES").unwrap();
        let (pre_len, pre_sha) = compute_file_sha256_and_len(&atomic_existing).unwrap();
        assert!(
            cook_ttpf_v2_file_with_hooks(
                &raw_path,
                &atomic_existing,
                None,
                &tables,
                1,
                1,
                Some(&fail_hook),
                None,
            )
            .is_err()
        );
        let (post_len, post_sha) = compute_file_sha256_and_len(&atomic_existing).unwrap();
        assert_eq!((pre_len, pre_sha), (post_len, post_sha));
        assert!(!staging_tmp_path(&atomic_existing).exists());

        // 3b. R53 checkpoint publish atomicity & rollback:
        // (i) Checkpoint path occupied by existing directory -> fails BEFORE touching dst (absent & existing).
        let cp_dir_collision = dir.join("cp_is_a_dir.done");
        std::fs::create_dir_all(&cp_dir_collision).unwrap();
        let cp_new_dst = dir.join("cp_dir_new.ttpf");
        assert!(
            cook_ttpf_v2_file_with_checkpoint(
                &raw_path,
                &cp_new_dst,
                Some((&cp_dir_collision, "tok_r53_dir")),
                &tables,
                1,
                1,
            )
            .is_err()
        );
        assert!(!cp_new_dst.exists());
        assert!(!staging_tmp_path(&cp_new_dst).exists());
        assert!(!checkpoint_tmp_path(&cp_dir_collision).exists());

        let cp_exist_dst = dir.join("cp_dir_existing.ttpf");
        std::fs::write(&cp_exist_dst, b"SENTINEL_CP_DIR_COLLISION").unwrap();
        let (pre_cd_len, pre_cd_sha) = compute_file_sha256_and_len(&cp_exist_dst).unwrap();
        assert!(
            cook_ttpf_v2_file_with_checkpoint(
                &raw_path,
                &cp_exist_dst,
                Some((&cp_dir_collision, "tok_r53_dir")),
                &tables,
                1,
                1,
            )
            .is_err()
        );
        assert_eq!(
            compute_file_sha256_and_len(&cp_exist_dst).unwrap(),
            (pre_cd_len, pre_cd_sha)
        );
        assert!(!staging_tmp_path(&cp_exist_dst).exists());
        assert!(!staging_backup_path(&cp_exist_dst).exists());

        // (ii) Checkpoint parent blocked by a regular file -> fails BEFORE touching dst.
        let blocking_file = dir.join("not_a_dir_file");
        std::fs::write(&blocking_file, b"BLOCKER").unwrap();
        let cp_under_file = blocking_file.join("child.done");
        let cp_parent_dst = dir.join("cp_parent_fail.ttpf");
        assert!(
            cook_ttpf_v2_file_with_checkpoint(
                &raw_path,
                &cp_parent_dst,
                Some((&cp_under_file, "tok_r53_parent")),
                &tables,
                1,
                1,
            )
            .is_err()
        );
        assert!(!cp_parent_dst.exists());
        assert!(!staging_tmp_path(&cp_parent_dst).exists());

        // (iii) Injected failure AT checkpoint publish (after dst rename) -> rolls back BOTH absent & existing dst!
        let cp_fail_hook = |_p: &Path| -> Result<()> { bail!("INJECTED_CP_PUBLISH_FAIL") };
        let rb_new_dst = dir.join("rb_new_dst.ttpf");
        let rb_new_cp = dir.join("rb_new_dst.done");
        assert!(
            cook_ttpf_v2_file_with_hooks(
                &raw_path,
                &rb_new_dst,
                Some((&rb_new_cp, "tok_rb_new")),
                &tables,
                1,
                1,
                None,
                Some(&cp_fail_hook),
            )
            .is_err()
        );
        assert!(!rb_new_dst.exists(), "newly published dst must be rolled back on cp fail");
        assert!(!rb_new_cp.exists());
        assert!(!staging_tmp_path(&rb_new_dst).exists());
        assert!(!staging_backup_path(&rb_new_dst).exists());
        assert!(!checkpoint_tmp_path(&rb_new_cp).exists());

        let rb_exist_dst = dir.join("rb_exist_dst.ttpf");
        let rb_exist_cp = dir.join("rb_exist_dst.done");
        std::fs::write(&rb_exist_dst, b"PRE_EXISTING_ROLLBACK_SENTINEL").unwrap();
        let (pre_rb_len, pre_rb_sha) = compute_file_sha256_and_len(&rb_exist_dst).unwrap();
        assert!(
            cook_ttpf_v2_file_with_hooks(
                &raw_path,
                &rb_exist_dst,
                Some((&rb_exist_cp, "tok_rb_exist")),
                &tables,
                1,
                1,
                None,
                Some(&cp_fail_hook),
            )
            .is_err()
        );
        assert_eq!(
            compute_file_sha256_and_len(&rb_exist_dst).unwrap(),
            (pre_rb_len, pre_rb_sha),
            "pre-existing dst must be restored byte-for-byte on cp fail"
        );
        assert!(!rb_exist_cp.exists());
        assert!(!staging_tmp_path(&rb_exist_dst).exists());
        assert!(!staging_backup_path(&rb_exist_dst).exists());
        assert!(!checkpoint_tmp_path(&rb_exist_cp).exists());

        // (iv) Normal checkpointed publish succeeds consistently with zero leftover temp files.
        let ok_cp_dst = dir.join("ok_cp_publish.ttpf");
        let ok_cp_file = dir.join("ok_cp_publish.done");
        cook_ttpf_v2_file_with_checkpoint(
            &raw_path,
            &ok_cp_dst,
            Some((&ok_cp_file, "tok_r53_ok")),
            &tables,
            1,
            2,
        )
        .unwrap();
        assert!(ok_cp_dst.is_file());
        assert_eq!(std::fs::read_to_string(&ok_cp_file).unwrap(), "tok_r53_ok");
        assert!(!staging_tmp_path(&ok_cp_dst).exists());
        assert!(!staging_backup_path(&ok_cp_dst).exists());
        assert!(!checkpoint_tmp_path(&ok_cp_file).exists());

        // 4. Corrupted v2 variants: bad version, bad LUT, truncation, OOB, overlap, bad marker, trailing bytes, corrupt zlib
        let parsed = open_and_validate_pc_v2_ttpf(&v2_path).unwrap();
        let valid_bytes = std::fs::read(&v2_path).unwrap();
        let cnt = parsed.chunks.len() + 1;
        let c0_off = parsed.chunks[0].file_off as usize;
        let tr_off = 16 + cnt * 8;
        let g6_off = pc_v2_layout::g6t2_block_offset(
            parsed.chunks[0].uncomp_len,
            parsed.etpf_descs.len(),
        )
        .unwrap();
        // Verify original ETPF[12..16] + RAGE hash/metadata tail survived bit-for-bit without G6T2 overlap
        assert_eq!(
            &valid_bytes[c0_off + 12..c0_off + 16],
            &0x0000_0420u32.to_le_bytes()
        );
        let desc_end = 16 + parsed.etpf_descs.len() * 16;
        assert!(g6_off >= desc_end + 256);
        for j in 0..256usize {
            assert_eq!(
                valid_bytes[c0_off + desc_end + j],
                ((j * 37 + 0x5A) & 0xFF) as u8,
                "chunk-0 RAGE metadata byte {j} corrupted"
            );
        }

        let check_corrupt = |name: &str, mutate: &dyn Fn(&mut Vec<u8>), expected: V2RejectReason| {
            let mut b = valid_bytes.clone();
            mutate(&mut b);
            let p = dir.join(format!("bad_{name}.ttpf"));
            std::fs::write(&p, &b).unwrap();
            assert_eq!(
                open_and_validate_pc_v2_ttpf(&p).err(),
                Some(expected),
                "case={name}"
            );
            assert!(verify_ttpf_v2_file(&p, None, &tables).is_err(), "verify case={name}");
        };

        check_corrupt(
            "marker_0x50",
            &|b| {
                b[tr_off + 7] = ETPF_LEGACY_V1_MARKER;
                b[c0_off + 7] = ETPF_LEGACY_V1_MARKER;
            },
            V2RejectReason::LegacyV1Marker0x50,
        );
        check_corrupt(
            "g6t2_ver_99",
            &|b| b[c0_off + g6_off + 4..c0_off + g6_off + 8].copy_from_slice(&99u32.to_le_bytes()),
            V2RejectReason::UnsupportedG6T2Version(99),
        );
        check_corrupt(
            "lut29_mismatch",
            &|b| {
                let o = c0_off + g6_off + 16 + 29 * 4;
                b[o..o + 4].copy_from_slice(&49152u32.to_le_bytes());
            },
            V2RejectReason::Bit59LutMismatch,
        );
        check_corrupt(
            "truncated_32b",
            &|b| b.truncate(b.len() - 32),
            V2RejectReason::BadChunkBounds,
        );
        check_corrupt(
            "trailing_garbage",
            &|b| b.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]),
            V2RejectReason::BadChunkBounds,
        );
        check_corrupt(
            "oob_offset",
            &|b| {
                let o = c0_off + 16 + 8;
                let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
                h = (h & !ETPF_MAX_OFFSET_4K) | ETPF_MAX_OFFSET_4K;
                b[o..o + 8].copy_from_slice(&h.to_le_bytes());
            },
            V2RejectReason::DescriptorOutOfBounds,
        );
        let tex0_off_4k = parsed.etpf_descs[0].1 & ETPF_MAX_OFFSET_4K;
        check_corrupt(
            "overlap_tex1_into_tex0",
            &|b| {
                let o = c0_off + 16 + 16 + 8;
                let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
                h = (h & !ETPF_MAX_OFFSET_4K) | tex0_off_4k;
                b[o..o + 8].copy_from_slice(&h.to_le_bytes());
            },
            V2RejectReason::OverlappingTextureRanges,
        );
        check_corrupt(
            "trailer_mismatch",
            &|b| b[tr_off + 15] ^= 0xFF,
            V2RejectReason::BadEtpfMagic,
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
