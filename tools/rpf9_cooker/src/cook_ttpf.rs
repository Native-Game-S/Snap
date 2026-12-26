//! Offline TTPF (`RDS5` + `ETPF`) Tiled Texture Database cooker.
//!
//! Decodes ALL Xbox DirectStorage BCPack (`codec4 in 1..=7`) and Zlib (`codec4 == 8`)
//! chunks in `.ttpf` archives, detiles every Xbox RDNA2 `SW_4KB_S` (`5`) / `SW_64KB_D` (`10`,
//! selected via `0x051fb89c..0x051fb8b6` `flags_0c |= 0x10` -> `0x04eccb1e..0x04eccb81` `0x10a`)
//! texture ONCE offline into in-place per-mip PC linear layout (preserving exact `ETPF` offsets,
//! `0x04ed31e0` / `0x043c4850` multi-slice level-entry-major ordering, and `RDS5` streaming
//! mip-split boundaries), and re-packs as pure Zlib PC-linear `.ttpf`.
//!
//! Zero runtime BCPack decoding, zero runtime RDNA2 detiling, zero UMA emulation.

use crate::addrlib::{self, Dimension, Swizzle, Texture, TextureDesc};
use crate::bcpack;
use crate::rpf9::{zlib_compress_if_smaller, zlib_decompress_append};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, mpsc};

pub use crate::pc_v2_layout::{
    ETPF_MAGIC, RDS5_MAGIC, Rds5Chunk, TTPF_4KB_LEVEL_SIZE_LUT,
};
/// Marker stored in ETPF header byte 7 (`ver` high byte, unused on Xbox where `ver == 0x0000027a`).
pub const ETPF_PC_LINEAR_MARKER: u8 = crate::pc_v2_layout::ETPF_LEGACY_V1_MARKER; // 'P' (0x50)

#[derive(Debug, Clone)]
pub struct EtpfTexture {
    pub index: usize,
    pub lo: u64,
    pub hi: u64,
    pub desc: TextureDesc,
    pub uncomp_off: u64,
    pub xbox_tex: Texture,
}

/// Decodes a 16-byte `ETPF` texture descriptor (`lo, hi`) using exact `0x051fb7c7` + `0x04ecc940` bitfields:
/// - `0x051fb801..0x051fb83f`: `dil = (((lo >> 56) & 7) == 0) && ((hi & 0x0018_0000_0000_0000) == 0)`
/// - `0x051fb89c..0x051fb8b6`: sets `flags_0c |= (dil << 4)` (`0x10` for 64KB `.ttpf`)
/// - `0x04eccb1e..0x04eccb81` & `0x00c4b20b..0x00c4b213`: `(flags_0c & 0x10) != 0` -> `0x10a` (`Swizzle::SW_64KB_D`)
pub fn decode_etpf_desc(index: usize, lo: u64, hi: u64) -> Option<EtpfTexture> {
    let width = ((lo & 0x3FFF) as u32) + 1;
    let height = (((lo >> 14) & 0x3FFF) as u32) + 1;
    let mips = (((lo >> 28) & 0xF) as u32) + (((lo >> 32) & 0x7) as u32);
    let dxgi_format = ((lo >> 35) & 0x7F) as u32;
    let depth_or_array = (((lo >> 42) & 0x7FF) as u32) + 1;
    let dim_bits = ((lo >> 53) & 0x3) as u8;
    let is_64kb_d = ((lo >> 56) & 0x7) == 0 && (hi & 0x0018_0000_0000_0000) == 0;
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
        mips: mips.max(1),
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
        uncomp_off,
        xbox_tex,
    })
}

/// One self-contained mip-shifted `SW_4KB_S` array/cubemap streaming level stored back-to-back
/// in `.ttpf` when `ETPF` descriptor `lo` bit 59 (`0x051fb9fd: bt [E+4], 0x1b`) is set.
#[derive(Debug, Clone)]
pub struct Packed4kbLevel {
    pub level_idx: usize,
    pub mip_shift: u32,
    pub rel_off: usize,
    pub disk_len: usize,
    pub desc: TextureDesc,
    pub xbox_tex: Texture,
}

/// Computes the back-to-back self-contained streaming levels built by `0x051fb993..0x051fba7e`
/// for `SW_4KB_S` textures with `lo` bit 59 set (all 567 `SW_4KB_S` `arr=6` cubemaps across
/// the 57 `.ttpf` archives).
///
/// In this layout (`0x051fb9fd` -> `[E+0x28]=1`, `bl=0` at `0x051fba45`), each streaming level
/// `k in 0..entry_count` is stored as a separate complete mip-shifted `SW_4KB_S` cubemap
/// (`mip_shift = entry_count - 1 - k`) at `rel_off = sum(lut_sz[0..k])`, padded with zeros to
/// `lut_sz[k]` (`align_up(size, 64 KiB)` when `size >= 0x18001` per `0x051fb95c..0x051fb97a`).
/// At runtime `0x043c4b81` streams one level directly into `ext_ptr + 0`.
pub fn compute_4kb_packed_levels(etex: &EtpfTexture) -> Result<Option<Vec<Packed4kbLevel>>> {
    if etex.desc.swizzle != Swizzle::SW_4KB_S || ((etex.lo >> 59) & 1) == 0 {
        return Ok(None);
    }
    let has_lut = (etex.hi & 0x0007_FFFF_FFE0_0000) != 0;
    if !has_lut {
        return Ok(None);
    }
    let m0 = ((etex.lo >> 28) & 0xF) as u32;
    let m1 = ((etex.lo >> 32) & 0x7) as u32;
    let entry_count = (m1 + u32::from(m0 > 0)) as usize;
    anyhow::ensure!(
        (1..=4).contains(&entry_count),
        "ETPF tex[{}] invalid bit59 4KB entry_count={entry_count} (m0={m0}, m1={m1})",
        etex.index
    );

    let mut levels = Vec::with_capacity(entry_count);
    let mut rel_off = 0usize;
    for k in 0..entry_count {
        let lut_idx = ((etex.hi >> (21 + 5 * k)) & 0x1F) as usize;
        let disk_len = TTPF_4KB_LEVEL_SIZE_LUT[lut_idx];
        anyhow::ensure!(
            disk_len > 0,
            "ETPF tex[{}] bit59 level[{k}] has zero LUT size (lut_idx={lut_idx})",
            etex.index
        );
        let mip_shift = (entry_count - 1 - k) as u32;
        anyhow::ensure!(
            mip_shift < etex.desc.mips,
            "ETPF tex[{}] bit59 level[{k}] mip_shift={mip_shift} >= mips={}",
            etex.index,
            etex.desc.mips
        );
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
        let sh_tex = Texture::new(&sh_desc).map_err(|e| {
            anyhow::anyhow!(
                "ETPF tex[{}] bit59 level[{k}] (shift={mip_shift} {}x{} m={}) addrlib failed: {e:?}",
                etex.index,
                sh_desc.width,
                sh_desc.height,
                sh_desc.mips
            )
        })?;
        let xbox_sz = sh_tex.size as usize;
        anyhow::ensure!(
            xbox_sz <= disk_len,
            "ETPF tex[{}] bit59 level[{k}] (shift={mip_shift}) xbox_sz={xbox_sz:#x} > disk_len={disk_len:#x}",
            etex.index
        );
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

impl EtpfTexture {
    /// Exact total uncompressed `.ttpf` byte span occupied by this texture on disk.
    /// For `bit59 == 1` (`SW_4KB_S` multi-LOD packed cubemaps), this is the sum of all
    /// streaming levels (`sum(lut_sz)`), which is larger than `xbox_tex.size` whenever `entry_count > 1`
    /// or 64 KiB alignment padding is present.
    pub fn disk_span_bytes(&self) -> Result<u64> {
        if let Some(levels) = compute_4kb_packed_levels(self)? {
            Ok(levels.iter().map(|l| l.disk_len as u64).sum())
        } else {
            Ok(self.xbox_tex.size)
        }
    }
}

/// Computes the per-slice `(offset_bytes, len_bytes)` level-entry table built by `0x051fbba9..0x051fbcdb`
/// + `0x003441f0` for multi-slice (`slices > 1`) 64KB in-place `.ttpf` textures.
/// Returns `Ok(None)` for single-slice or 4KB textures where disk layout is already slice-major.
pub fn compute_64kb_array_level_entries(etex: &EtpfTexture) -> Result<Option<Vec<(usize, usize)>>> {
    if etex.desc.swizzle != Swizzle::SW_64KB_D
        || etex.desc.dimension == Dimension::Tex3d
        || etex.desc.depth_or_array <= 1
    {
        return Ok(None);
    }
    let plane0 = etex
        .xbox_tex
        .planes
        .first()
        .context("ETPF texture has no plane 0")?;
    let layout = &plane0.layout;
    let mips = layout.mips.len() as u32;
    let slice_size = layout.slice_size as usize;
    let bpe = layout.desc.element_bytes as usize;
    let num_std = layout.first_tail_mip.min(mips);
    let num_packed = mips.saturating_sub(num_std);

    let mut entries: Vec<(usize, usize)> = Vec::with_capacity((num_std as usize) + 1);
    for mip in 0..num_std {
        let m = &layout.mips[mip as usize];
        let tile_bytes = (m.pitch as usize) * (m.rows as usize) * bpe;
        entries.push((m.offset as usize, tile_bytes));
    }
    if num_packed > 0 {
        let tail_bytes = if num_std == 0 {
            slice_size
        } else {
            layout.mips[(num_std - 1) as usize].offset as usize
        };
        entries.push((0usize, tail_bytes));
    }

    // `0x051fbbd4..0x051fbcdb`: merge coarsest standard entries if `m1 < num_std`
    let m1 = ((etex.lo >> 32) & 0x7) as usize;
    let mut cl = num_std as usize;
    while m1 < cl {
        let dl = cl - 1;
        entries[dl] = (entries[cl].0, entries[dl].1 + entries[cl].1);
        cl = dl;
    }
    let entry_count = m1 + usize::from((etex.lo & 0xFFFF_FFFF) >= 0x1000_0000);
    anyhow::ensure!(
        entry_count > 0 && entry_count <= entries.len(),
        "ETPF tex[{}] invalid 64KB array entry_count={} (entries={})",
        etex.index,
        entry_count,
        entries.len()
    );
    entries.truncate(entry_count);

    let sum_bytes: usize = entries.iter().map(|e| e.1).sum();
    anyhow::ensure!(
        sum_bytes == slice_size,
        "ETPF tex[{}] 64KB array entries sum {:#x} != slice_size {:#x}",
        etex.index,
        sum_bytes,
        slice_size
    );
    Ok(Some(entries))
}

/// Applies `0x04ed31e0` + `0x043c4850` (`tex_mip_commit_levels_q`) mapping from `.ttpf` disk order
/// (`level-entry-major, then slice`) into virtual memory `ext_ptr` (`slice-major, then level-entry`).
pub fn gather_64kb_array_disk_to_slice_major(
    etex: &EtpfTexture,
    entries: &[(usize, usize)],
    disk_buf: &[u8],
) -> Result<Vec<u8>> {
    let total = etex.xbox_tex.size as usize;
    anyhow::ensure!(
        disk_buf.len() >= total,
        "ETPF tex[{}] disk_buf too small: {} < {}",
        etex.index,
        disk_buf.len(),
        total
    );
    let slices = etex.desc.depth_or_array.max(1) as usize;
    let slice_size = etex.xbox_tex.planes[0].layout.slice_size as usize;
    let mut mem_buf = vec![0u8; total];
    for &(off_in_slice, part) in entries {
        let disk_entry_base = off_in_slice * slices;
        for s in 0..slices {
            let disk_off = disk_entry_base + s * part;
            let mem_off = s * slice_size + off_in_slice;
            mem_buf[mem_off..mem_off + part].copy_from_slice(&disk_buf[disk_off..disk_off + part]);
        }
    }
    Ok(mem_buf)
}

/// Inverse of [`gather_64kb_array_disk_to_slice_major`]: packs a `slice-major` PC-linear image
/// back into `.ttpf` `level-entry-major` disk chunks so unmodified `0x043c4850` places each slice
/// at its exact `s * slice_size + ...` virtual memory offset in `ext_ptr` at runtime.
pub fn scatter_64kb_array_slice_major_to_disk(
    etex: &EtpfTexture,
    entries: &[(usize, usize)],
    mem_buf: &[u8],
) -> Result<Vec<u8>> {
    let total = etex.xbox_tex.size as usize;
    anyhow::ensure!(
        mem_buf.len() >= total,
        "ETPF tex[{}] mem_buf too small: {} < {}",
        etex.index,
        mem_buf.len(),
        total
    );
    let slices = etex.desc.depth_or_array.max(1) as usize;
    let slice_size = etex.xbox_tex.planes[0].layout.slice_size as usize;
    let mut disk_buf = vec![0u8; total];
    for &(off_in_slice, part) in entries {
        let disk_entry_base = off_in_slice * slices;
        for s in 0..slices {
            let disk_off = disk_entry_base + s * part;
            let mem_off = s * slice_size + off_in_slice;
            disk_buf[disk_off..disk_off + part].copy_from_slice(&mem_buf[mem_off..mem_off + part]);
        }
    }
    Ok(disk_buf)
}

/// Detiles an entire Xbox-swizzled `ETPF` texture buffer (`xbox_buf.len() == xbox_tex.size`)
/// into an identically-sized in-place per-mip PC linear buffer:
/// - Non-tail mips (`m.tail.is_none()`): detiled at exact `s * slice_size + m.offset`
///   with tight row-major pitch `m.width * bpe` (for widths >= 256B/row, this is already
///   exact PC D3D12 256B-aligned `CopyTextureRegion` layout!).
/// - Tail mips (`first_tail_mip..mips`): detiled sequentially inside the slice's tail block
///   `[s * slice_size .. s * slice_size + tail_block_size]`, 16B aligned per mip.
///
/// Preserves EVERY `ETPF` offset and EVERY `RDS5` streaming mip-split chunk boundary!
fn detile_etpf_slice_major_linear(etex: &EtpfTexture, xbox_slice_major: &[u8]) -> Result<Vec<u8>> {
    detile_etpf_slice_major_linear_parts(etex.index, &etex.desc, &etex.xbox_tex, xbox_slice_major)
}

fn detile_etpf_slice_major_linear_parts(
    tex_index: usize,
    desc: &TextureDesc,
    xbox_tex: &Texture,
    xbox_slice_major: &[u8],
) -> Result<Vec<u8>> {
    let plane0 = xbox_tex
        .planes
        .first()
        .context("ETPF texture has no plane 0")?;
    let layout = &plane0.layout;
    let fmt = addrlib::format(desc.format).context("unknown DXGI format")?;
    let bpe = fmt.bytes as usize;
    let total = xbox_tex.size as usize;
    if xbox_slice_major.len() < total {
        bail!(
            "ETPF tex[{tex_index}] buffer too small: {} < {}",
            xbox_slice_major.len(),
            total
        );
    }

    let mut pc_buf = vec![0u8; total];
    let slices = if desc.dimension == Dimension::Tex3d {
        1
    } else {
        desc.depth_or_array.max(1)
    };
    let mips = layout.mips.len() as u32;
    let block_bytes = 1usize << layout.desc.swizzle.block_log2().unwrap_or(12);

    for s in 0..slices {
        let slice_base = (s as u64 * layout.slice_size) as usize;
        let mut tail_cursor = 0usize;
        let tail_limit = if layout.first_tail_mip < mips {
            // Available bytes before the first non-tail mip (or end of slice if all mips are in tail)
            let next_off = (0..layout.first_tail_mip)
                .map(|m| layout.mips[m as usize].offset as usize)
                .min()
                .unwrap_or(layout.slice_size as usize);
            next_off.max(block_bytes).min(layout.slice_size as usize)
        } else {
            0
        };

        for mip in 0..mips {
            let m = &layout.mips[mip as usize];
            let row_pitch = m.width as usize * bpe;
            let slice_pitch = row_pitch * m.height as usize;
            let mip_bytes = slice_pitch * m.depth as usize;

            if m.tail.is_none() {
                let dst_off = slice_base + m.offset as usize;
                if dst_off + mip_bytes > total {
                    bail!(
                        "ETPF tex[{tex_index}] non-tail mip {mip} overflow: {dst_off}+{mip_bytes} > {total}"
                    );
                }
                layout
                    .detile(
                        xbox_slice_major,
                        mip,
                        s,
                        &mut pc_buf[dst_off..dst_off + mip_bytes],
                        row_pitch,
                        slice_pitch,
                    )
                    .map_err(|e| anyhow::anyhow!("detile tex[{tex_index}] mip {mip} failed: {e:?}"))?;
            } else {
                tail_cursor = (tail_cursor + 15) & !15;
                if tail_cursor + mip_bytes > tail_limit {
                    bail!(
                        "ETPF tex[{tex_index}] tail mip {mip} ({}x{}, {mip_bytes}B) overflowed tail limit {tail_limit}B (cursor={tail_cursor})",
                        desc.width,
                        desc.height
                    );
                }
                let dst_off = slice_base + tail_cursor;
                layout
                    .detile(
                        xbox_slice_major,
                        mip,
                        s,
                        &mut pc_buf[dst_off..dst_off + mip_bytes],
                        row_pitch,
                        slice_pitch,
                    )
                    .map_err(|e| anyhow::anyhow!("detile tail tex[{tex_index}] mip {mip} failed: {e:?}"))?;
                tail_cursor += mip_bytes;
            }
        }
    }
    Ok(pc_buf)
}

/// Detiles an entire Xbox-swizzled `ETPF` texture disk buffer (`xbox_buf.len() == disk_span_bytes`)
/// into an identically-sized in-place PC linear disk buffer:
/// - For `bit59 == 1` (`SW_4KB_S` multi-LOD packed cubemaps), detiles each self-contained
///   streaming level independently at its exact `[rel_off .. rel_off + level.xbox_tex.size]`
///   using that level's shifted `TextureDesc`, preserving zero alignment padding to `disk_len`.
/// - For multi-slice (`slices > 1`) 64KB in-place textures, un-transposes `.ttpf` `level-entry-major`
///   disk chunks (`0x04ed31e0` / `0x043c4850`) into `addrlib` `slice-major` layout, detiles every
///   `(slice, mip)`, and scatters each `(level_entry, slice)` chunk back to its exact `.ttpf` disk
///   offset so `0x043c4850` streams them straight into `slice-major` PC-linear positions in `ext_ptr`.
/// - For single-slice 64KB and `bit59 == 0` 4KB textures, detiles directly in place.
pub fn detile_etpf_in_place_linear(etex: &EtpfTexture, xbox_buf: &[u8]) -> Result<Vec<u8>> {
    if let Some(levels) = compute_4kb_packed_levels(etex)? {
        let total_span: usize = levels.iter().map(|l| l.disk_len).sum();
        anyhow::ensure!(
            xbox_buf.len() >= total_span,
            "ETPF tex[{}] bit59 disk_buf too small: {} < {}",
            etex.index,
            xbox_buf.len(),
            total_span
        );
        let mut pc_buf = vec![0u8; total_span];
        for lv in &levels {
            let xbox_sz = lv.xbox_tex.size as usize;
            let src_slice = &xbox_buf[lv.rel_off..lv.rel_off + xbox_sz];
            let pc_level =
                detile_etpf_slice_major_linear_parts(etex.index, &lv.desc, &lv.xbox_tex, src_slice)?;
            pc_buf[lv.rel_off..lv.rel_off + xbox_sz].copy_from_slice(&pc_level);
        }
        Ok(pc_buf)
    } else if let Some(entries) = compute_64kb_array_level_entries(etex)? {
        let xbox_mem = gather_64kb_array_disk_to_slice_major(etex, &entries, xbox_buf)?;
        let pc_mem = detile_etpf_slice_major_linear(etex, &xbox_mem)?;
        scatter_64kb_array_slice_major_to_disk(etex, &entries, &pc_mem)
    } else {
        detile_etpf_slice_major_linear(etex, xbox_buf)
    }
}

#[derive(Debug, Default)]
pub struct CookTtpfSummary {
    pub textures_total: usize,
    pub textures_cooked: usize,
    pub chunks_total: usize,
    pub chunks_bcpack_decoded: usize,
    pub chunks_zlib: usize,
    pub chunks_raw: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

fn decompress_rds5_chunk_append(
    src: &[u8],
    ch: &Rds5Chunk,
    bc_tables: &bcpack::Tables,
    dst: &mut Vec<u8>,
) -> Result<()> {
    let payload = &src[..ch.comp_exact];
    match ch.codec4 {
        0 => {
            let old = dst.len();
            dst.resize(old + ch.uncomp_len, 0);
            let n = payload.len().min(ch.uncomp_len);
            dst[old..old + n].copy_from_slice(&payload[..n]);
            Ok(())
        }
        8 => {
            let old = dst.len();
            zlib_decompress_append(payload, ch.uncomp_len, dst)?;
            // Match `zlib_decompress_exact` exact length contract
            if dst.len() - old > ch.uncomp_len {
                dst.truncate(old + ch.uncomp_len);
            }
            Ok(())
        }
        bc @ (1 | 3 | 4 | 5 | 6 | 7) => {
            let old = dst.len();
            dst.resize(old + ch.uncomp_len, 0);
            bcpack::decode(bc, payload, &mut dst[old..old + ch.uncomp_len], bc_tables)
                .map_err(|e| anyhow::anyhow!("BCPack BC{bc} decode failed: {e}"))?;
            Ok(())
        }
        other => bail!("unknown RDS5 codec4={other}"),
    }
}

fn decompress_rds5_chunk(
    src: &[u8],
    ch: &Rds5Chunk,
    bc_tables: &bcpack::Tables,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(ch.uncomp_len);
    decompress_rds5_chunk_append(src, ch, bc_tables, &mut out)?;
    Ok(out)
}

/// Fast O(1) structural validity check for a PC-linear (`ETPF[7] == 0x50`) cooked `.ttpf` archive.
///
/// Reads only 56 bytes (16B RDS5 header, 8B chunk-0 index entry, 8B sentinel + 16B ETPF trailer,
/// and 8B chunk-0 ETPF header magic) — never reads full payloads or compares against source size.
/// Rejects missing files, empty/stub files, non-RDS5/non-ETPF stuffing, raw Xbox (`0x00`) archives,
/// and any truncated archive whose `file_len != sentinel_end`.
pub fn is_valid_cooked_ttpf_header(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let file_len = meta.len();
    if file_len < 256 {
        return false;
    }
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 16];
    if f.read_exact(&mut hdr).is_err() || &hdr[0..4] != RDS5_MAGIC {
        return false;
    }
    let cnt = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    if !(2..=16_777_216).contains(&cnt) {
        return false;
    }
    let hdr_q1 = u64::from_le_bytes([
        hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
    ]);
    let uncomp_total = hdr_q1 & ((1u64 << 40) - 1);
    if uncomp_total == 0 {
        return false;
    }
    let Some(idx_bytes) = cnt.checked_mul(8) else {
        return false;
    };
    let Some(idx_area_end) = idx_bytes.checked_add(32) else {
        return false;
    };
    let expected_c0_off = (idx_area_end + 255) & !255;
    if file_len <= expected_c0_off {
        return false;
    }
    let mut idx0_raw = [0u8; 8];
    if f.read_exact(&mut idx0_raw).is_err() {
        return false;
    }
    let idx0 = u64::from_le_bytes(idx0_raw);
    let c0_off = (idx0 & 0x03FF_FFFF) * 256;
    let c0_codec4 = (idx0 >> 26) & 0xF;
    if c0_off != expected_c0_off || c0_codec4 != 0 {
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
    let sentinel = u64::from_le_bytes([
        tail24[0], tail24[1], tail24[2], tail24[3], tail24[4], tail24[5], tail24[6], tail24[7],
    ]);
    let sentinel_end = (sentinel & 0x03FF_FFFF) * 256;
    if sentinel_end <= c0_off || file_len != sentinel_end {
        return false;
    }
    let trailer16 = &tail24[8..24];
    if &trailer16[0..4] != ETPF_MAGIC || trailer16[7] != ETPF_PC_LINEAR_MARKER {
        return false;
    }
    if f.seek(SeekFrom::Start(c0_off)).is_err() {
        return false;
    }
    let mut c0_head8 = [0u8; 8];
    if f.read_exact(&mut c0_head8).is_err() {
        return false;
    }
    c0_head8 == trailer16[0..8]
}

/// Cooks one `.ttpf` (`RDS5` + `ETPF`) archive from `src_path` to `dst_path`.
pub fn cook_ttpf_file(
    src_path: &Path,
    dst_path: &Path,
    bc_tables: &bcpack::Tables,
    zlib_level: i32,
    threads: usize,
) -> Result<CookTtpfSummary> {
    let mut src_file =
        File::open(src_path).with_context(|| format!("opening {}", src_path.display()))?;
    let file_len = src_file.metadata()?.len();

    let mut hdr = [0u8; 16];
    src_file.read_exact(&mut hdr)?;
    if &hdr[0..4] != RDS5_MAGIC {
        bail!("{} does not start with RDS5", src_path.display());
    }
    let cnt = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    let hdr_q1 = u64::from_le_bytes(hdr[8..16].try_into()?);
    let uncomp_total = hdr_q1 & ((1u64 << 40) - 1);

    let mut idx_raw = vec![0u8; cnt * 8 + 16]; // idx[0..cnt] + 16B header preview trailer!
    src_file.read_exact(&mut idx_raw)?;
    let mut idx = Vec::with_capacity(cnt);
    for i in 0..cnt {
        idx.push(u64::from_le_bytes(idx_raw[i * 8..(i + 1) * 8].try_into()?));
    }
    let mut trailer16: [u8; 16] = idx_raw[cnt * 8..cnt * 8 + 16].try_into()?;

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
        let comp_span = next_off
            .checked_sub(file_off)
            .with_context(|| format!("RDS5 chunk[{i}] off={file_off:#x} > next={next_off:#x}"))?
            as usize;
        let comp_exact = comp_span.checked_sub(pad).unwrap_or(comp_span);
        let uncomp_len = u1
            .checked_sub(u0)
            .with_context(|| format!("RDS5 chunk[{i}] u0={u0:#x} > u1={u1:#x}"))?
            as usize;
        chunks.push(Rds5Chunk {
            file_off,
            comp_span,
            comp_exact,
            codec4,
            uncomp_off: u0,
            uncomp_len,
        });
    }

    // Read chunk 0 (ETPF header)
    anyhow::ensure!(!chunks.is_empty(), "empty RDS5");
    let c0 = chunks[0];
    let mut etpf_raw = vec![0u8; c0.comp_span];
    src_file.seek(SeekFrom::Start(c0.file_off))?;
    src_file.read_exact(&mut etpf_raw)?;
    let mut etpf_hdr = decompress_rds5_chunk(&etpf_raw, &c0, bc_tables)?;
    if etpf_hdr.len() < 16 || &etpf_hdr[0..4] != ETPF_MAGIC {
        bail!("{} chunk 0 is not ETPF", src_path.display());
    }
    let tex_count = u32::from_le_bytes(etpf_hdr[8..12].try_into()?) as usize;

    // Decode all ETPF texture descriptors
    let mut textures = Vec::with_capacity(tex_count);
    for t in 0..tex_count {
        let o = 16 + t * 16;
        let lo = u64::from_le_bytes(etpf_hdr[o..o + 8].try_into()?);
        let hi = u64::from_le_bytes(etpf_hdr[o + 8..o + 16].try_into()?);
        let etex = decode_etpf_desc(t, lo, hi)
            .with_context(|| format!("decoding ETPF tex[{t}] in {}", src_path.display()))?;
        textures.push(etex);
    }

    // Mark ETPF header as PC-linear cooked!
    etpf_hdr[7] = ETPF_PC_LINEAR_MARKER;
    trailer16.copy_from_slice(&etpf_hdr[..16]);

    // Map each texture to its contiguous range of RDS5 chunks [first_ch..end_ch).
    // Sort textures by uncomp_off to scan chunks linearly in O(N)!
    let mut tex_order: Vec<usize> = (0..textures.len()).collect();
    tex_order.sort_by_key(|&t| textures[t].uncomp_off);

    // Group chunks into units (either a single texture's chunks, or any standalone non-texture chunk)
    struct WorkUnit {
        tex_idx: Option<usize>,
        chunk_range: std::ops::Range<usize>,
        tex_u_start: u64,
        tex_u_end: u64,
    }
    let mut units: Vec<WorkUnit> = Vec::with_capacity(textures.len() + 8);
    let mut cur_ch = 1usize; // chunk 0 is ETPF header
    for &t_idx in &tex_order {
        let t = &textures[t_idx];
        let u_start = t.uncomp_off;
        let u_end = u_start + t.disk_span_bytes()?;
        // Skip/copy any gap chunks before this texture
        while cur_ch < chunks.len() && chunks[cur_ch].uncomp_off + chunks[cur_ch].uncomp_len as u64 <= u_start {
            units.push(WorkUnit {
                tex_idx: None,
                chunk_range: cur_ch..cur_ch + 1,
                tex_u_start: chunks[cur_ch].uncomp_off,
                tex_u_end: chunks[cur_ch].uncomp_off + chunks[cur_ch].uncomp_len as u64,
            });
            cur_ch += 1;
        }
        let ch_start = cur_ch;
        while cur_ch < chunks.len() && chunks[cur_ch].uncomp_off < u_end {
            cur_ch += 1;
        }
        units.push(WorkUnit {
            tex_idx: Some(t_idx),
            chunk_range: ch_start..cur_ch,
            tex_u_start: u_start,
            tex_u_end: u_end,
        });
    }
    while cur_ch < chunks.len() {
        units.push(WorkUnit {
            tex_idx: None,
            chunk_range: cur_ch..cur_ch + 1,
            tex_u_start: chunks[cur_ch].uncomp_off,
            tex_u_end: chunks[cur_ch].uncomp_off + chunks[cur_ch].uncomp_len as u64,
        });
        cur_ch += 1;
    }

    // Create temporary destination file wrapped in 16 MiB BufWriter and atomically rename at completion!
    if let Some(parent) = dst_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = dst_path.with_extension("ttpf.pc_tmp");
    let dst_raw =
        File::create(&tmp_path).with_context(|| format!("creating {}", tmp_path.display()))?;
    let mut dst_writer = BufWriter::with_capacity(16 * 1024 * 1024, dst_raw);

    let idx_area_end = 16 + cnt * 8 + 16;
    let c0_out_off = ((idx_area_end + 255) & !255) as u64;
    let zeros_256 = [0u8; 256];
    dst_writer.write_all(&vec![0u8; c0_out_off as usize])?;

    let mut new_idx = vec![0u64; cnt];
    // Write chunk 0 (raw uncompressed ETPF header, 256B aligned)
    let c0_aligned = (etpf_hdr.len() + 255) & !255;
    let c0_pad = c0_aligned - etpf_hdr.len();
    dst_writer.write_all(&etpf_hdr)?;
    if c0_pad > 0 {
        dst_writer.write_all(&zeros_256[..c0_pad])?;
    }
    new_idx[0] = ((c0_out_off / 256) & 0x03FF_FFFF)
        | (0u64 << 26)
        | (0u64 << 30)
        | (((c0_pad as u64) & 0xFFF) << 52);
    let mut out_cursor = c0_out_off + c0_aligned as u64;

    let mut summary = CookTtpfSummary {
        textures_total: tex_count,
        chunks_total: chunks.len(),
        chunks_raw: 1,
        bytes_in: file_len,
        ..Default::default()
    };

    // Build micro-batches of consecutive WorkUnits (~16 units or ~4 MiB) for a 3-stage streaming
    // pipeline (Buffered Coalesced Reader -> Persistent Worker Pool -> 16 MiB Ordered BufWriter).
    struct UnitBatchRange {
        unit_start: usize,
        unit_end: usize,
    }
    let mut batch_ranges: Vec<UnitBatchRange> = Vec::new();
    let mut u_pos = 0usize;
    while u_pos < units.len() {
        let mut cur = u_pos;
        let mut approx_bytes = 0usize;
        while cur < units.len() && (cur - u_pos) < 16 {
            let wu = &units[cur];
            let need: usize = chunks[wu.chunk_range.clone()]
                .iter()
                .map(|c| c.comp_span + c.uncomp_len)
                .sum();
            if cur > u_pos && approx_bytes + need > 4 * 1024 * 1024 {
                break;
            }
            approx_bytes += need;
            cur += 1;
        }
        batch_ranges.push(UnitBatchRange {
            unit_start: u_pos,
            unit_end: cur,
        });
        u_pos = cur;
    }

    let n_workers = threads.max(1).min(batch_ranges.len().max(1));
    let total_units = units.len().max(1);
    println!("@@PROGRESS step=ttpf_file done=0 total={total_units}");
    let _ = std::io::stdout().flush();

    enum RawUnitData {
        Contiguous { base_off: u64, buf: Vec<u8> },
        PerChunk(Vec<Vec<u8>>),
    }
    impl RawUnitData {
        #[inline]
        fn slice(&self, k: usize, ch: &Rds5Chunk) -> &[u8] {
            match self {
                RawUnitData::Contiguous { base_off, buf } => {
                    let off = (ch.file_off - *base_off) as usize;
                    &buf[off..off + ch.comp_span]
                }
                RawUnitData::PerChunk(v) => &v[k],
            }
        }
    }

    struct CookedMicroBatch {
        out_chunks: Vec<(usize, u8, u64, Vec<u8>)>,
        n_tex: usize,
        n_bc: usize,
        n_zl: usize,
        n_rw: usize,
        units_done: usize,
        budget_charge: u64,
    }

    const MAX_INFLIGHT_BYTES: u64 = 512 * 1024 * 1024;
    let budget = Arc::new((Mutex::new(0u64), Condvar::new()));
    let (job_tx, job_rx) =
        mpsc::sync_channel::<Result<(usize, usize, usize, Vec<RawUnitData>, u64)>>(n_workers * 3);
    let job_rx = Arc::new(Mutex::new(job_rx));
    let reorder: Arc<(Mutex<(BTreeMap<usize, Result<CookedMicroBatch>>, bool)>, Condvar)> =
        Arc::new((Mutex::new((BTreeMap::new(), false)), Condvar::new()));

    let mut src_reader = BufReader::with_capacity(4 * 1024 * 1024, src_file);
    let mut reader_pos = src_reader.stream_position()?;

    let pipe_res: Result<()> = std::thread::scope(|scope| {
        let r_budget = Arc::clone(&budget);
        let r_ro = Arc::clone(&reorder);
        let units_ref = &units;
        let chunks_ref = &chunks;
        let ranges_ref = &batch_ranges;

        // Stage 1: Sequential Coalesced Reader thread
        let reader_h = scope.spawn(move || {
            for (seq, br) in ranges_ref.iter().enumerate() {
                if r_ro.0.lock().unwrap().1 {
                    break;
                }
                let mut total_bytes = 0usize;
                for ui in br.unit_start..br.unit_end {
                    for ci in units_ref[ui].chunk_range.clone() {
                        total_bytes += chunks_ref[ci].comp_span + chunks_ref[ci].uncomp_len;
                    }
                }
                let charge = (total_bytes as u64).max(4096);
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

                let mut raw_units = Vec::with_capacity(br.unit_end - br.unit_start);
                let mut read_err: Option<anyhow::Error> = None;
                for ui in br.unit_start..br.unit_end {
                    let wu = &units_ref[ui];
                    let cr = &chunks_ref[wu.chunk_range.clone()];
                    if cr.is_empty() {
                        raw_units.push(RawUnitData::PerChunk(Vec::new()));
                        continue;
                    }
                    // Check if chunks are contiguous on disk (always true for standard RDS5!)
                    let mut contiguous = true;
                    let mut total_span = 0usize;
                    let base_off = cr[0].file_off;
                    for c in cr {
                        if c.file_off != base_off + total_span as u64 {
                            contiguous = false;
                            break;
                        }
                        total_span += c.comp_span;
                    }
                    if contiguous {
                        let mut buf = vec![0u8; total_span];
                        let res = (|| -> std::io::Result<()> {
                            if reader_pos != base_off {
                                src_reader.seek(SeekFrom::Start(base_off))?;
                                reader_pos = base_off;
                            }
                            src_reader.read_exact(&mut buf)?;
                            reader_pos += total_span as u64;
                            Ok(())
                        })();
                        match res {
                            Ok(()) => raw_units.push(RawUnitData::Contiguous { base_off, buf }),
                            Err(e) => {
                                read_err = Some(anyhow::anyhow!(
                                    "reading TTPF span off={base_off:#x} len={total_span}: {e}"
                                ));
                                break;
                            }
                        }
                    } else {
                        let mut vecs = Vec::with_capacity(cr.len());
                        for c in cr {
                            let mut b = vec![0u8; c.comp_span];
                            let res = (|| -> std::io::Result<()> {
                                if reader_pos != c.file_off {
                                    src_reader.seek(SeekFrom::Start(c.file_off))?;
                                    reader_pos = c.file_off;
                                }
                                src_reader.read_exact(&mut b)?;
                                reader_pos += c.comp_span as u64;
                                Ok(())
                            })();
                            if let Err(e) = res {
                                read_err = Some(anyhow::anyhow!(
                                    "reading TTPF chunk off={:#x} len={}: {e}",
                                    c.file_off,
                                    c.comp_span
                                ));
                                break;
                            }
                            vecs.push(b);
                        }
                        if read_err.is_some() {
                            break;
                        }
                        raw_units.push(RawUnitData::PerChunk(vecs));
                    }
                }

                if let Some(e) = read_err {
                    let _ = job_tx.send(Err(e));
                    break;
                }
                if job_tx
                    .send(Ok((seq, br.unit_start, br.unit_end, raw_units, charge)))
                    .is_err()
                {
                    break;
                }
            }
            drop(job_tx);
        });

        // Stage 2: Persistent Worker Pool (keeps `bcpack::RECORDS_BUF` + zlib Inflate/Deflate warm!)
        let tex_ref = &textures;
        let mut workers = Vec::with_capacity(n_workers);
        for _ in 0..n_workers {
            let rx = Arc::clone(&job_rx);
            let ro = Arc::clone(&reorder);
            workers.push(scope.spawn(move || {
                let mut combined: Vec<u8> = Vec::new();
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
                        Ok((seq, u_start, u_end, raw_units, charge)) => {
                            let res = (|| -> Result<CookedMicroBatch> {
                                let mut out_chunks = Vec::new();
                                let mut n_tex = 0usize;
                                let mut n_bc = 0usize;
                                let mut n_zl = 0usize;
                                let mut n_rw = 0usize;
                                for (local_i, ui) in (u_start..u_end).enumerate() {
                                    let wu = &units_ref[ui];
                                    let ch_slice = &chunks_ref[wu.chunk_range.clone()];
                                    let ch_start = wu.chunk_range.start;
                                    let raw_data = &raw_units[local_i];

                                    for c in ch_slice {
                                        match c.codec4 {
                                            0 => n_rw += 1,
                                            8 => n_zl += 1,
                                            _ => n_bc += 1,
                                        }
                                    }

                                    if let Some(ti) = wu.tex_idx {
                                        let etex = &tex_ref[ti];
                                        let first_u =
                                            ch_slice.first().map(|c| c.uncomp_off).unwrap_or(wu.tex_u_start);
                                        let last_u = ch_slice
                                            .last()
                                            .map(|c| c.uncomp_off + c.uncomp_len as u64)
                                            .unwrap_or(wu.tex_u_end);
                                        let span_len = (last_u - first_u) as usize;
                                        combined.clear();
                                        combined.reserve(span_len);
                                        for (k, c) in ch_slice.iter().enumerate() {
                                            decompress_rds5_chunk_append(
                                                raw_data.slice(k, c),
                                                c,
                                                bc_tables,
                                                &mut combined,
                                            )?;
                                        }
                                        let rel_start = (wu.tex_u_start - first_u) as usize;
                                        let rel_end = (wu.tex_u_end - first_u) as usize;
                                        let pc_tex = detile_etpf_in_place_linear(
                                            etex,
                                            &combined[rel_start..rel_end],
                                        )?;
                                        combined[rel_start..rel_end].copy_from_slice(&pc_tex);

                                        let mut off = 0usize;
                                        for (k, c) in ch_slice.iter().enumerate() {
                                            let seg = &combined[off..off + c.uncomp_len];
                                            off += c.uncomp_len;
                                            if let Some(comp) =
                                                zlib_compress_if_smaller(seg, zlib_level)?
                                            {
                                                out_chunks.push((
                                                    ch_start + k,
                                                    8u8,
                                                    c.uncomp_off,
                                                    comp,
                                                ));
                                            } else {
                                                out_chunks.push((
                                                    ch_start + k,
                                                    0u8,
                                                    c.uncomp_off,
                                                    seg.to_vec(),
                                                ));
                                            }
                                        }
                                        n_tex += 1;
                                    } else {
                                        for (k, c) in ch_slice.iter().enumerate() {
                                            let sl = raw_data.slice(k, c);
                                            out_chunks.push((
                                                ch_start + k,
                                                c.codec4,
                                                c.uncomp_off,
                                                sl[..c.comp_exact].to_vec(),
                                            ));
                                        }
                                    }
                                }
                                Ok(CookedMicroBatch {
                                    out_chunks,
                                    n_tex,
                                    n_bc,
                                    n_zl,
                                    n_rw,
                                    units_done: u_end,
                                    budget_charge: charge,
                                })
                            })();
                            let (lk, cv) = &*ro;
                            let mut g = lk.lock().unwrap();
                            if res.is_err() {
                                g.1 = true;
                            }
                            g.0.insert(seq, res);
                            cv.notify_all();
                        }
                        Err(e) => {
                            let (lk, cv) = &*ro;
                            let mut g = lk.lock().unwrap();
                            g.1 = true;
                            g.0.insert(usize::MAX, Err(e));
                            cv.notify_all();
                            break;
                        }
                    }
                }
            }));
        }

        // Stage 3: Ordered 16 MiB BufWriter (main thread)
        let mut next_seq = 0usize;
        let mut last_report = 0usize;
        let mut err_out: Option<anyhow::Error> = None;

        while next_seq < batch_ranges.len() {
            let res = {
                let (lk, cv) = &*reorder;
                let mut g = lk.lock().unwrap();
                loop {
                    if let Some(v) = g.0.remove(&next_seq) {
                        break v;
                    }
                    if let Some(e) = g.0.remove(&usize::MAX) {
                        break e;
                    }
                    g = cv.wait(g).unwrap();
                }
            };

            let cooked = match res {
                Ok(c) => c,
                Err(e) => {
                    err_out = Some(e);
                    reorder.0.lock().unwrap().1 = true;
                    budget.1.notify_all();
                    break;
                }
            };

            let wres = (|| -> Result<()> {
                summary.textures_cooked += cooked.n_tex;
                summary.chunks_bcpack_decoded += cooked.n_bc;
                summary.chunks_zlib += cooked.n_zl;
                summary.chunks_raw += cooked.n_rw;
                for (ci, codec4, uncomp_off, data) in cooked.out_chunks {
                    let aligned = (data.len() + 255) & !255;
                    let pad = aligned - data.len();
                    let chunk_off = out_cursor;
                    dst_writer.write_all(&data)?;
                    if pad > 0 {
                        dst_writer.write_all(&zeros_256[..pad])?;
                    }
                    out_cursor += aligned as u64;
                    new_idx[ci] = ((chunk_off / 256) & 0x03FF_FFFF)
                        | (((codec4 as u64) & 0xF) << 26)
                        | (((uncomp_off / 4096) & 0x3F_FFFF) << 30)
                        | (((pad as u64) & 0xFFF) << 52);
                }
                Ok(())
            })();

            {
                let (lk, cv) = &*budget;
                let mut inflight = lk.lock().unwrap();
                *inflight = inflight.saturating_sub(cooked.budget_charge);
                cv.notify_all();
            }

            if let Err(e) = wres {
                err_out = Some(e);
                reorder.0.lock().unwrap().1 = true;
                budget.1.notify_all();
                break;
            }

            next_seq += 1;
            if cooked.units_done - last_report >= 64 || next_seq == batch_ranges.len() {
                last_report = cooked.units_done;
                println!("@@PROGRESS step=ttpf_file done={} total={total_units}", cooked.units_done);
                let _ = std::io::stdout().flush();
            }
        }

        budget.1.notify_all();
        let _ = reader_h.join();
        for h in workers {
            let _ = h.join();
        }
        if let Some(e) = err_out {
            return Err(e);
        }
        Ok(())
    });

    pipe_res?;

    // Write final sentinel index entry new_idx[cnt - 1]
    new_idx[cnt - 1] = ((out_cursor / 256) & 0x03FF_FFFF)
        | (((uncomp_total / 4096) & 0x3F_FFFF) << 30);

    // Rewrite RDS5 header + new_idx + trailer16 at offset 0!
    dst_writer.flush()?;
    let mut dst_file = dst_writer.into_inner()?;
    dst_file.seek(SeekFrom::Start(0))?;
    let mut hdr_buf = Vec::with_capacity(16 + cnt * 8 + 16);
    hdr_buf.extend_from_slice(&hdr);
    for &entry in &new_idx {
        hdr_buf.extend_from_slice(&entry.to_le_bytes());
    }
    hdr_buf.extend_from_slice(&trailer16);
    dst_file.write_all(&hdr_buf)?;
    dst_file.flush()?;
    drop(dst_file);
    if dst_path.exists() {
        let _ = std::fs::remove_file(dst_path);
    }
    std::fs::rename(&tmp_path, dst_path)
        .with_context(|| format!("renaming {} -> {}", tmp_path.display(), dst_path.display()))?;
    println!("@@PROGRESS step=ttpf_file done={total_units} total={total_units}");
    let _ = std::io::stdout().flush();
    summary.bytes_out = out_cursor;
    Ok(summary)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Verify64kbStats {
    pub files_checked: usize,
    pub single_checked: usize,
    pub single_anomalous: usize,
    pub single_recook_byte_diff: usize,
    pub single_hash_diff_vs_saved: usize,
    pub array_checked: usize,
    pub array_anomalous: usize,
    pub subresources_checked: usize,
    pub subresources_anomalous: usize,
}

fn parse_rds5_file(
    f: &mut File,
    bc_tables: &bcpack::Tables,
) -> Result<(Vec<Rds5Chunk>, Vec<u8>, Vec<EtpfTexture>)> {
    let mut hdr = [0u8; 16];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != RDS5_MAGIC {
        bail!("file does not start with RDS5");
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
        let comp_span = next_off
            .checked_sub(file_off)
            .with_context(|| format!("RDS5 chunk[{i}] off > next"))? as usize;
        let comp_exact = comp_span.checked_sub(pad).unwrap_or(comp_span);
        let uncomp_len = u1
            .checked_sub(u0)
            .with_context(|| format!("RDS5 chunk[{i}] u0 > u1"))? as usize;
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
        bail!("chunk 0 is not ETPF");
    }
    let tex_count = u32::from_le_bytes(etpf_hdr[8..12].try_into()?) as usize;
    let mut textures = Vec::with_capacity(tex_count);
    for t in 0..tex_count {
        let o = 16 + t * 16;
        let lo = u64::from_le_bytes(etpf_hdr[o..o + 8].try_into()?);
        let hi = u64::from_le_bytes(etpf_hdr[o + 8..o + 16].try_into()?);
        let etex = decode_etpf_desc(t, lo, hi)
            .with_context(|| format!("decoding ETPF tex[{t}]"))?;
        textures.push(etex);
    }
    Ok((chunks, etpf_hdr, textures))
}

fn read_texture_disk_bytes(
    f: &mut File,
    chunks: &[Rds5Chunk],
    u_start: u64,
    u_len: usize,
    bc_tables: &bcpack::Tables,
) -> Result<Vec<u8>> {
    let u_end = u_start + u_len as u64;
    // Binary search first chunk with uncomp_off + uncomp_len > u_start
    let start_ci = chunks[1..]
        .partition_point(|c| c.uncomp_off + c.uncomp_len as u64 <= u_start)
        + 1;
    let mut out = vec![0u8; u_len];
    let mut covered = 0usize;
    let mut ci = start_ci;
    while ci < chunks.len() && chunks[ci].uncomp_off < u_end {
        let c = &chunks[ci];
        let mut raw = vec![0u8; c.comp_span];
        f.seek(SeekFrom::Start(c.file_off))?;
        f.read_exact(&mut raw)?;
        let dec = decompress_rds5_chunk(&raw, c, bc_tables)?;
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
        "incomplete RDS5 coverage for u_start={u_start:#x} len={u_len:#x}: covered={covered:#x}"
    );
    Ok(out)
}

/// Offline self-check across one `.ttpf` pair (`orig_path` vs `cooked_path`) for EVERY 64KB texture:
/// - Checks every array slice and every mip level against untouched original `addrlib` `SW_64KB_D (10)` detiling
///   (including non-zero element/block count equivalence and zero unexpected zeroed segments).
/// - Optionally verifies that re-cooking every single-slice 64KB texture from `orig_path` produces
///   byte-for-byte identical output to `cooked_path`, and records/compares 256-bit `blake3` digests
///   for all single-slice 64KB textures.
pub fn verify_64kb_ttpf_pair(
    rel_key: &str,
    orig_path: &Path,
    cooked_path: &Path,
    bc_tables: &bcpack::Tables,
    check_recook_single_exact: bool,
    saved_single_hashes: Option<&rustc_hash::FxHashMap<(String, usize), (usize, [u8; 32])>>,
    out_single_hashes: Option<&parking_lot::Mutex<Vec<((String, usize), (usize, [u8; 32]))>>>,
    threads: usize,
) -> Result<Verify64kbStats> {
    let mut orig_f = File::open(orig_path)
        .with_context(|| format!("opening orig {}", orig_path.display()))?;
    let mut cook_f = File::open(cooked_path)
        .with_context(|| format!("opening cooked {}", cooked_path.display()))?;
    let (orig_chunks, _orig_hdr, orig_texs) = parse_rds5_file(&mut orig_f, bc_tables)?;
    let (cook_chunks, cook_hdr, cook_texs) = parse_rds5_file(&mut cook_f, bc_tables)?;
    anyhow::ensure!(
        cook_hdr.get(7) == Some(&ETPF_PC_LINEAR_MARKER),
        "{} is missing ETPF_PC_LINEAR_MARKER",
        cooked_path.display()
    );
    anyhow::ensure!(
        orig_texs.len() == cook_texs.len(),
        "tex_count mismatch in {}",
        rel_key
    );

    let indices_64kb: Vec<usize> = orig_texs
        .iter()
        .enumerate()
        .filter_map(|(i, t)| (t.desc.swizzle == Swizzle::SW_64KB_D).then_some(i))
        .collect();
    if indices_64kb.is_empty() {
        return Ok(Verify64kbStats {
            files_checked: 1,
            ..Default::default()
        });
    }

    let workers = threads.max(1).min(indices_64kb.len());
    let chunk_sz = indices_64kb.len().div_ceil(workers);
    let partial_res: Vec<Result<Verify64kbStats>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for slice_idx in indices_64kb.chunks(chunk_sz) {
            let orig_chunks_ref = &orig_chunks;
            let cook_chunks_ref = &cook_chunks;
            let orig_texs_ref = &orig_texs;
            let rel_s = rel_key.to_string();
            handles.push(s.spawn(move || -> Result<Verify64kbStats> {
                let mut of = File::open(orig_path)?;
                let mut cf = File::open(cooked_path)?;
                let mut st = Verify64kbStats::default();
                let mut local_hashes = Vec::new();

                for &ti in slice_idx {
                    let etex = &orig_texs_ref[ti];
                    let total = etex.xbox_tex.size as usize;
                    let orig_disk = read_texture_disk_bytes(
                        &mut of,
                        orig_chunks_ref,
                        etex.uncomp_off,
                        total,
                        bc_tables,
                    )?;
                    let cook_disk = read_texture_disk_bytes(
                        &mut cf,
                        cook_chunks_ref,
                        etex.uncomp_off,
                        total,
                        bc_tables,
                    )?;

                    let entries_opt = compute_64kb_array_level_entries(etex)?;
                    let is_array = entries_opt.is_some();
                    if is_array {
                        st.array_checked += 1;
                    } else {
                        st.single_checked += 1;
                        if check_recook_single_exact {
                            let recooked = detile_etpf_in_place_linear(etex, &orig_disk)?;
                            if recooked != cook_disk {
                                st.single_recook_byte_diff += 1;
                            }
                        }
                        let digest = *blake3::hash(&cook_disk).as_bytes();
                        if let Some(saved) = saved_single_hashes {
                            if let Some(&(slen, shash)) = saved.get(&(rel_s.clone(), ti)) {
                                if slen != cook_disk.len() || shash != digest {
                                    st.single_hash_diff_vs_saved += 1;
                                }
                            } else {
                                st.single_hash_diff_vs_saved += 1;
                            }
                        }
                        if out_single_hashes.is_some() {
                            local_hashes.push(((rel_s.clone(), ti), (cook_disk.len(), digest)));
                        }
                    }

                    // Simulate runtime virtual-memory placement into `ext_ptr` (`0x043c4850`)
                    let orig_mem = if let Some(ref entries) = entries_opt {
                        gather_64kb_array_disk_to_slice_major(etex, entries, &orig_disk)?
                    } else {
                        orig_disk
                    };
                    let cook_mem = if let Some(ref entries) = entries_opt {
                        gather_64kb_array_disk_to_slice_major(etex, entries, &cook_disk)?
                    } else {
                        cook_disk
                    };

                    // Check EVERY slice and EVERY mip level against ground-truth addrlib detiling!
                    let layout = &etex.xbox_tex.planes[0].layout;
                    let fmt = addrlib::format(etex.desc.format).context("unknown format")?;
                    let bpe = fmt.bytes as usize;
                    let slices = if etex.desc.dimension == Dimension::Tex3d {
                        1
                    } else {
                        etex.desc.depth_or_array.max(1)
                    };
                    let mips = layout.mips.len() as u32;
                    let mut tex_bad = false;

                    for sl in 0..slices {
                        let slice_base = (sl as u64 * layout.slice_size) as usize;
                        let mut tail_cursor = 0usize;
                        for mip in 0..mips {
                            st.subresources_checked += 1;
                            let m = &layout.mips[mip as usize];
                            let row_pitch = m.width as usize * bpe;
                            let slice_pitch = row_pitch * m.height as usize;
                            let mip_bytes = slice_pitch * m.depth as usize;
                            let src_off = if m.tail.is_none() {
                                slice_base + m.offset as usize
                            } else {
                                tail_cursor = (tail_cursor + 15) & !15;
                                let o = slice_base + tail_cursor;
                                tail_cursor += mip_bytes;
                                o
                            };

                            let mut expected = vec![0u8; mip_bytes];
                            layout
                                .detile(&orig_mem, mip, sl, &mut expected, row_pitch, slice_pitch)
                                .map_err(|e| anyhow::anyhow!("verify detile failed: {e:?}"))?;
                            let actual = &cook_mem[src_off..src_off + mip_bytes];

                            // Exact byte-for-byte check (which strictly implies identical non-zero block counts and zero missing blocks)
                            let nz_exp = expected.chunks(bpe).filter(|blk| blk.iter().any(|&b| b != 0)).count();
                            let nz_act = actual.chunks(bpe).filter(|blk| blk.iter().any(|&b| b != 0)).count();
                            if actual != expected.as_slice() || nz_act != nz_exp {
                                st.subresources_anomalous += 1;
                                tex_bad = true;
                            }
                        }
                    }

                    if tex_bad {
                        if is_array {
                            st.array_anomalous += 1;
                        } else {
                            st.single_anomalous += 1;
                        }
                    }
                }

                if let Some(out_mtx) = out_single_hashes
                    && !local_hashes.is_empty()
                {
                    out_mtx.lock().extend(local_hashes);
                }
                Ok(st)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let mut total_st = Verify64kbStats {
        files_checked: 1,
        ..Default::default()
    };
    for r in partial_res {
        let p = r?;
        total_st.single_checked += p.single_checked;
        total_st.single_anomalous += p.single_anomalous;
        total_st.single_recook_byte_diff += p.single_recook_byte_diff;
        total_st.single_hash_diff_vs_saved += p.single_hash_diff_vs_saved;
        total_st.array_checked += p.array_checked;
        total_st.array_anomalous += p.array_anomalous;
        total_st.subresources_checked += p.subresources_checked;
        total_st.subresources_anomalous += p.subresources_anomalous;
    }
    Ok(total_st)
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Verify4kbPackedStats {
    pub files_checked: usize,
    pub total_textures: usize,
    pub span_mismatches: usize,
    pub packed_checked: usize,
    pub packed_anomalous: usize,
    pub levels_checked: usize,
    pub levels_anomalous: usize,
    pub subresources_checked: usize,
    pub subresources_anomalous: usize,
    pub orig_pad_nonzero: usize,
}

/// Offline self-check across one `.ttpf` pair (`orig_path` vs `cooked_path`):
/// - Audits `disk_span_bytes` against actual uncompressed span for ALL textures (4KB & 64KB).
/// - Verifies EVERY `bit59 == 1` (`SW_4KB_S` multi-LOD packed cubemap) across EVERY streaming
///   level, EVERY slice (`0..5`), and EVERY mip byte-for-byte against untouched original `addrlib`
///   detiling, and verifies original alignment padding bytes are zero.
pub fn verify_4kb_packed_ttpf_pair(
    rel_key: &str,
    orig_path: &Path,
    cooked_path: &Path,
    bc_tables: &bcpack::Tables,
    threads: usize,
) -> Result<Verify4kbPackedStats> {
    let mut orig_f = File::open(orig_path)
        .with_context(|| format!("opening orig {}", orig_path.display()))?;
    let mut cook_f = File::open(cooked_path)
        .with_context(|| format!("opening cooked {}", cooked_path.display()))?;
    let (orig_chunks, _orig_hdr, orig_texs) = parse_rds5_file(&mut orig_f, bc_tables)?;
    let (cook_chunks, cook_hdr, cook_texs) = parse_rds5_file(&mut cook_f, bc_tables)?;
    anyhow::ensure!(
        cook_hdr.get(7) == Some(&ETPF_PC_LINEAR_MARKER),
        "{} is missing ETPF_PC_LINEAR_MARKER",
        cooked_path.display()
    );
    anyhow::ensure!(
        orig_texs.len() == cook_texs.len(),
        "tex_count mismatch in {}",
        rel_key
    );

    let uncomp_total = orig_chunks
        .last()
        .map(|c| c.uncomp_off + c.uncomp_len as u64)
        .unwrap_or(0);
    let mut order: Vec<usize> = (0..orig_texs.len()).collect();
    order.sort_by_key(|&i| orig_texs[i].uncomp_off);
    let mut span_mismatches = 0usize;
    for pos in 0..order.len() {
        let ti = order[pos];
        let t = &orig_texs[ti];
        let actual_span = if pos + 1 < order.len() {
            orig_texs[order[pos + 1]].uncomp_off.saturating_sub(t.uncomp_off)
        } else {
            uncomp_total.saturating_sub(t.uncomp_off)
        };
        let expected_span = t.disk_span_bytes()?;
        if expected_span > actual_span {
            span_mismatches += 1;
            eprintln!(
                "[SPAN_OVERFLOW] {rel_key} tex[{ti}] {}x{} arr={} m={} sw={:?} bit59={} expected={expected_span:#x} > actual={actual_span:#x}",
                t.desc.width, t.desc.height, t.desc.depth_or_array, t.desc.mips, t.desc.swizzle, (t.lo >> 59) & 1
            );
        } else if ((t.lo >> 59) & 1) != 0 && expected_span != actual_span {
            span_mismatches += 1;
            eprintln!(
                "[SPAN_MISMATCH] {rel_key} tex[{ti}] bit59=1 expected={expected_span:#x} != actual={actual_span:#x}",
            );
        }
    }

    let indices_packed: Vec<usize> = orig_texs
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            (t.desc.swizzle == Swizzle::SW_4KB_S && ((t.lo >> 59) & 1) != 0).then_some(i)
        })
        .collect();
    if indices_packed.is_empty() {
        return Ok(Verify4kbPackedStats {
            files_checked: 1,
            total_textures: orig_texs.len(),
            span_mismatches,
            ..Default::default()
        });
    }

    let workers = threads.max(1).min(indices_packed.len());
    let chunk_sz = indices_packed.len().div_ceil(workers);
    let partial_res: Vec<Result<Verify4kbPackedStats>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for slice_idx in indices_packed.chunks(chunk_sz) {
            let orig_chunks_ref = &orig_chunks;
            let cook_chunks_ref = &cook_chunks;
            let orig_texs_ref = &orig_texs;
            handles.push(s.spawn(move || -> Result<Verify4kbPackedStats> {
                let mut of = File::open(orig_path)?;
                let mut cf = File::open(cooked_path)?;
                let mut st = Verify4kbPackedStats::default();

                for &ti in slice_idx {
                    let etex = &orig_texs_ref[ti];
                    let levels = compute_4kb_packed_levels(etex)?
                        .with_context(|| format!("tex[{ti}] bit59=1 missing packed levels"))?;
                    let total_span: usize = levels.iter().map(|l| l.disk_len).sum();
                    let orig_disk = read_texture_disk_bytes(
                        &mut of,
                        orig_chunks_ref,
                        etex.uncomp_off,
                        total_span,
                        bc_tables,
                    )?;
                    let cook_disk = read_texture_disk_bytes(
                        &mut cf,
                        cook_chunks_ref,
                        etex.uncomp_off,
                        total_span,
                        bc_tables,
                    )?;

                    st.packed_checked += 1;
                    let fmt = addrlib::format(etex.desc.format).context("unknown format")?;
                    let bpe = fmt.bytes as usize;
                    let slices = etex.desc.depth_or_array.max(1);
                    let mut tex_bad = false;

                    for lv in &levels {
                        st.levels_checked += 1;
                        let xbox_sz = lv.xbox_tex.size as usize;
                        let orig_lv = &orig_disk[lv.rel_off..lv.rel_off + lv.disk_len];
                        let cook_lv = &cook_disk[lv.rel_off..lv.rel_off + lv.disk_len];
                        if orig_lv[xbox_sz..].iter().any(|&b| b != 0) {
                            st.orig_pad_nonzero += 1;
                        }
                        let layout = &lv.xbox_tex.planes[0].layout;
                        let mips = layout.mips.len() as u32;
                        let mut lv_bad = false;

                        for sl in 0..slices {
                            let slice_base = (sl as u64 * layout.slice_size) as usize;
                            let mut tail_cursor = 0usize;
                            for mip in 0..mips {
                                st.subresources_checked += 1;
                                let m = &layout.mips[mip as usize];
                                let row_pitch = m.width as usize * bpe;
                                let slice_pitch = row_pitch * m.height as usize;
                                let mip_bytes = slice_pitch * m.depth as usize;
                                let src_off = if m.tail.is_none() {
                                    slice_base + m.offset as usize
                                } else {
                                    tail_cursor = (tail_cursor + 15) & !15;
                                    let o = slice_base + tail_cursor;
                                    tail_cursor += mip_bytes;
                                    o
                                };
                                let mut expected = vec![0u8; mip_bytes];
                                layout
                                    .detile(&orig_lv[..xbox_sz], mip, sl, &mut expected, row_pitch, slice_pitch)
                                    .map_err(|e| anyhow::anyhow!("verify bit59 detile failed: {e:?}"))?;
                                let actual = &cook_lv[src_off..src_off + mip_bytes];
                                if actual != expected.as_slice() {
                                    st.subresources_anomalous += 1;
                                    lv_bad = true;
                                    tex_bad = true;
                                }
                            }
                        }
                        if lv_bad {
                            st.levels_anomalous += 1;
                        }
                    }
                    if tex_bad {
                        st.packed_anomalous += 1;
                    }
                }
                Ok(st)
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    let mut total_st = Verify4kbPackedStats {
        files_checked: 1,
        total_textures: orig_texs.len(),
        span_mismatches,
        ..Default::default()
    };
    for r in partial_res {
        let p = r?;
        total_st.packed_checked += p.packed_checked;
        total_st.packed_anomalous += p.packed_anomalous;
        total_st.levels_checked += p.levels_checked;
        total_st.levels_anomalous += p.levels_anomalous;
        total_st.subresources_checked += p.subresources_checked;
        total_st.subresources_anomalous += p.subresources_anomalous;
        total_st.orig_pad_nonzero += p.orig_pad_nonzero;
    }
    Ok(total_st)
}

/// Extracts the exact PC-linear subresource bytes `(width_texels, height_texels, dxgi_format, linear_bytes)`
/// for `(tex_idx, slice, mip)` as seen in virtual memory `ext_ptr` after `0x043c4850` streams `cooked_path`.
pub fn dump_cooked_ttpf_subresource(
    cooked_path: &Path,
    tex_idx: usize,
    slice: u32,
    mip: u32,
    bc_tables: &bcpack::Tables,
) -> Result<(u32, u32, u32, Vec<u8>)> {
    let mut cf = File::open(cooked_path)
        .with_context(|| format!("opening {}", cooked_path.display()))?;
    let (cook_chunks, _cook_hdr, cook_texs) = parse_rds5_file(&mut cf, bc_tables)?;
    let etex = cook_texs
        .get(tex_idx)
        .with_context(|| format!("tex_idx {} out of range ({})", tex_idx, cook_texs.len()))?;
    let total = etex.disk_span_bytes()? as usize;
    let cook_disk = read_texture_disk_bytes(&mut cf, &cook_chunks, etex.uncomp_off, total, bc_tables)?;
    let (cook_mem, layout, desc) = if let Some(levels) = compute_4kb_packed_levels(etex)? {
        let finest = levels.last().context("no packed levels")?;
        let xbox_sz = finest.xbox_tex.size as usize;
        (
            cook_disk[finest.rel_off..finest.rel_off + xbox_sz].to_vec(),
            &etex.xbox_tex.planes[0].layout,
            &etex.desc,
        )
    } else if let Some(entries) = compute_64kb_array_level_entries(etex)? {
        (
            gather_64kb_array_disk_to_slice_major(etex, &entries, &cook_disk)?,
            &etex.xbox_tex.planes[0].layout,
            &etex.desc,
        )
    } else {
        (cook_disk, &etex.xbox_tex.planes[0].layout, &etex.desc)
    };
    let fmt = addrlib::format(desc.format).context("unknown format")?;
    let bpe = fmt.bytes as usize;
    let mips = layout.mips.len() as u32;
    anyhow::ensure!(mip < mips, "mip {mip} >= {mips}");
    let slice_base = (slice as u64 * layout.slice_size) as usize;
    let mut tail_cursor = 0usize;
    let mut target_off = 0usize;
    let mut target_len = 0usize;
    for m_i in 0..=mip {
        let m = &layout.mips[m_i as usize];
        let mip_bytes = (m.width as usize) * bpe * (m.height as usize) * (m.depth as usize);
        let off = if m.tail.is_none() {
            slice_base + m.offset as usize
        } else {
            tail_cursor = (tail_cursor + 15) & !15;
            let o = slice_base + tail_cursor;
            tail_cursor += mip_bytes;
            o
        };
        if m_i == mip {
            target_off = off;
            target_len = mip_bytes;
        }
    }
    let w_tex = (desc.width >> mip).max(1);
    let h_tex = (desc.height >> mip).max(1);
    Ok((
        w_tex,
        h_tex,
        desc.format,
        cook_mem[target_off..target_off + target_len].to_vec(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bit59_4kb_packed_levels_roundtrip() {
        // Real lighting.ttpf tex[1]: 128x128 arr=6 m0=6 m1=2 fmt=98 (BC7), lut=[24576, 49152, 196608]
        let lo = 0x0b40_1712_601f_c07fu64;
        let hi = 0x0000_0007_28c0_0068u64;
        let etex = decode_etpf_desc(1, lo, hi).expect("decode_etpf_desc");
        assert_eq!(etex.desc.width, 128);
        assert_eq!(etex.desc.height, 128);
        assert_eq!(etex.desc.depth_or_array, 6);
        assert_eq!(etex.desc.mips, 8);
        assert_eq!(etex.desc.swizzle, Swizzle::SW_4KB_S);
        let levels = compute_4kb_packed_levels(&etex).unwrap().expect("bit59 levels");
        assert_eq!(levels.len(), 3);
        assert_eq!(
            levels.iter().map(|l| (l.mip_shift, l.rel_off, l.disk_len, l.xbox_tex.size as usize)).collect::<Vec<_>>(),
            vec![
                (2, 0, 24576, 24576),
                (1, 24576, 49152, 49152),
                (0, 73728, 196608, 147456),
            ]
        );
        assert_eq!(etex.disk_span_bytes().unwrap(), 270336);

        // Synthetic non-zero Xbox bytes across all 3 levels -> detile -> verify all 6 slices non-zero & padding zero
        let mut xbox_buf = vec![0u8; 270336];
        for lv in &levels {
            let sz = lv.xbox_tex.size as usize;
            for i in 0..sz {
                xbox_buf[lv.rel_off + i] = ((lv.level_idx * 37 + i * 13 + 7) & 0xFF) as u8;
            }
        }
        let pc_buf = detile_etpf_in_place_linear(&etex, &xbox_buf).unwrap();
        assert_eq!(pc_buf.len(), 270336);
        // Trailing 64 KiB alignment padding on level 2 must stay zero
        assert!(pc_buf[73728 + 147456..73728 + 196608].iter().all(|&b| b == 0));
        // Verify level 2 (128x128) slice 5 mip 0 matches direct addrlib detile of level 2
        let lv2 = &levels[2];
        let layout2 = &lv2.xbox_tex.planes[0].layout;
        let m0 = &layout2.mips[0];
        let row_pitch = m0.width as usize * 16;
        let slice_pitch = row_pitch * m0.height as usize;
        let mut expected = vec![0u8; slice_pitch];
        layout2
            .detile(&xbox_buf[lv2.rel_off..lv2.rel_off + lv2.xbox_tex.size as usize], 0, 5, &mut expected, row_pitch, slice_pitch)
            .unwrap();
        let actual_off = lv2.rel_off + (5 * layout2.slice_size as usize) + m0.offset as usize;
        assert_eq!(&pc_buf[actual_off..actual_off + slice_pitch], expected.as_slice());
    }

    #[test]
    fn test_is_valid_cooked_ttpf_header_detects_truncation_and_stuffing() {
        let dir = std::env::temp_dir().join(format!(
            "rpf9_cooker_ttpf_hdr_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Build minimal valid raw Xbox RDS5+ETPF archive (0 textures, ETPF[7] = 0x00)
        let mut raw = vec![0u8; 512];
        raw[0..4].copy_from_slice(RDS5_MAGIC);
        raw[4..8].copy_from_slice(&2u32.to_le_bytes()); // cnt = 2 (chunk 0 + sentinel)
        raw[8..16].copy_from_slice(&4096u64.to_le_bytes()); // uncomp_total = 4096
        let idx0: u64 = (256u64 / 256) | (0u64 << 26) | (0u64 << 30) | (240u64 << 52);
        let idx1: u64 = (512u64 / 256) | ((4096u64 / 4096) << 30);
        raw[16..24].copy_from_slice(&idx0.to_le_bytes());
        raw[24..32].copy_from_slice(&idx1.to_le_bytes());
        let mut etpf = [0u8; 16];
        etpf[0..4].copy_from_slice(ETPF_MAGIC);
        etpf[4..8].copy_from_slice(&0x0000_027au32.to_le_bytes());
        raw[32..48].copy_from_slice(&etpf);
        raw[256..272].copy_from_slice(&etpf);

        let src = dir.join("raw.ttpf");
        let dst = dir.join("cooked.ttpf");
        std::fs::write(&src, &raw).unwrap();
        // Raw Xbox file (marker 0x00) MUST be rejected as cooked output
        assert!(!is_valid_cooked_ttpf_header(&src));

        let tables = bcpack::Tables::builtin().unwrap();
        cook_ttpf_file(&src, &dst, &tables, 1, 1).unwrap();
        assert!(is_valid_cooked_ttpf_header(&dst));

        // 1-byte and 64-byte truncation MUST be rejected
        let cooked_bytes = std::fs::read(&dst).unwrap();
        let trunc1 = dir.join("trunc1.ttpf");
        std::fs::write(&trunc1, &cooked_bytes[..cooked_bytes.len() - 1]).unwrap();
        assert!(!is_valid_cooked_ttpf_header(&trunc1));

        let trunc64 = dir.join("trunc64.ttpf");
        std::fs::write(&trunc64, &cooked_bytes[..cooked_bytes.len() - 64]).unwrap();
        assert!(!is_valid_cooked_ttpf_header(&trunc64));

        // Empty file and >256B random stuffing MUST be rejected
        let empty = dir.join("empty.ttpf");
        std::fs::write(&empty, b"").unwrap();
        assert!(!is_valid_cooked_ttpf_header(&empty));

        let stuff = dir.join("stuff.ttpf");
        std::fs::write(&stuff, vec![0xABu8; 1024]).unwrap();
        assert!(!is_valid_cooked_ttpf_header(&stuff));

        // Missing file MUST be rejected
        assert!(!is_valid_cooked_ttpf_header(&dir.join("missing.ttpf")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
