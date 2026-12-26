//! Offline PC DXR Geometry Sidecar Builder & Verifier (`G6RG` v1 + `pc_rt_geom_signatures.tsv`).
//!
//! Reads BLAS geometry strictly from read-only original Rockstar `.rpf` archives:
//! - Xbox `IndexFormat = 53` (`0x35` meshlet packed triangle connectivity) -> PC `DXGI_FORMAT_R16_UINT (57)`
//!   (both normal `(c0, c1, c2)` and bit-15 `Stride & 0x8000` swapped `(c2, c1, c0)` variants).
//! - Xbox `VertexFormat = 16` (`0x10` 8B `24+24+16` quantized positions with `-32B` header) ->
//!   PC `DXGI_FORMAT_R32G32B32_FLOAT (6)` (`Stride = 12`).
//!
//! Outputs indexed `.g6rg` sidecar files authenticated by `pc_rt_geom_signatures.tsv` (FIPS 180-4
//! SHA-256 over metadata + 4 MiB payload block hashes AND full-file SHA-256).
//! Zero modifications to original `.rpf` files; zero runtime Xbox geometry format decoding.

use crate::rpf9::{
    DecodedChunk, RPF9_MAGIC, Rpf9Toc, TBL_CHUNKS, TBL_ENC, TBL_FILES, TBL_RSC,
    decode_chunk_entry, parse_and_decrypt_toc, zlib_compress_if_smaller, zlib_decompress_append,
};
use crate::sha256::{Sha256, hex_encode_32, verify_self_test};
use crate::tfit2::Tfit2Context;
use anyhow::{Context, Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};

pub const G6RG_MAGIC: &[u8; 4] = b"G6RG";
pub const G6RG_VERSION: u32 = 1;
pub const G6RG_HEADER_LEN: u64 = 64;
pub const G6RG_BLOCK_SIZE: u32 = 4 * 1024 * 1024;

pub const GEOM_FLAG_HAS_VB_FLOAT3: u16 = 0x0001;
pub const GEOM_FLAG_HAS_IB_R16: u16 = 0x0002;
pub const GEOM_FLAG_HAS_IB_SWAPPED_R16: u16 = 0x0004;
pub const GEOM_FLAG_PAYLOAD_ZLIB: u16 = 0x0008;

#[derive(Debug, Clone)]
pub struct CandidateGeom {
    pub geom_sys_off: u32,
    pub vb_seg_tag: u8, // 5 = sys, 6 = gfx
    pub vb_data_off: usize,
    pub vb_byte_len: usize,
    pub pos_byte_off: usize,
    pub pos_stride: u8,
    pub pos_fmt: u8,
    pub vertex_count: u32,
    pub meshlet_seg_tag: u8, // 0 = none, 5 = sys, 6 = gfx
    pub meshlet_data_off: usize,
    pub meshlet_byte_len: usize,
    pub triangles: u32,
    pub std_ib_stride: u8, // 0 if meshlet, else 2 or 4
    pub std_ib_count: u32,
}

#[derive(Debug, Clone)]
pub struct CookedGeomBlob {
    pub geom_sys_off: u32,
    pub flags: u16,
    pub orig_pos_fmt: u8,
    pub orig_idx_fmt: u8,
    pub vertex_count: u32,
    pub index_count: u32,
    pub uncomp_len: u32,
    pub payload: Vec<u8>,
}

#[derive(Default, Debug, Clone)]
pub struct GeomAuditStats {
    pub nested_rpfs_total: usize,
    pub nested_rpfs_with_geoms: usize,
    pub rsc_total: usize,
    pub rsc_with_geoms: usize,
    pub geoms_total: usize,
    pub geoms_need_sidecar: usize,
    pub geoms_pos_fmt16: usize,
    pub geoms_pos_fmt6: usize,
    pub geoms_pos_other: usize,
    pub geoms_idx_fmt53: usize,
    pub geoms_idx_std: usize,
    pub rsc_ver_hist: FxHashMap<u32, usize>,
    pub pos_fmt_hist: FxHashMap<u8, usize>,
    pub total_vertices: u64,
    pub total_triangles: u64,
    pub raw_vb_bytes: u64,
    pub raw_ib_normal_bytes: u64,
    pub raw_ib_swapped_bytes: u64,
    pub decode_errors: usize,
    pub rsc_skipped_zero_gfx: usize,
    pub bytes_skipped_zero_gfx: u64,
}

/// Pure CPU/system RSCs (`gfx_bytes_expected == 0` AND `rsc_ver` not in drawable versions `2|3|4|18`)
/// never hold GPU vertex/index buffers. Drawable versions (`2|3|4|18`) are NEVER skipped even if `gfx == 0`.
#[inline]
pub(crate) fn is_pure_sys_non_geom_rsc(rsc_ver: u32, gfx_bytes_expected: usize) -> bool {
    gfx_bytes_expected == 0 && !matches!(rsc_ver, 2 | 3 | 4 | 18)
}

impl GeomAuditStats {
    pub fn merge(&mut self, o: &Self) {
        self.nested_rpfs_total += o.nested_rpfs_total;
        self.nested_rpfs_with_geoms += o.nested_rpfs_with_geoms;
        self.rsc_total += o.rsc_total;
        self.rsc_with_geoms += o.rsc_with_geoms;
        self.geoms_total += o.geoms_total;
        self.geoms_need_sidecar += o.geoms_need_sidecar;
        self.geoms_pos_fmt16 += o.geoms_pos_fmt16;
        self.geoms_pos_fmt6 += o.geoms_pos_fmt6;
        self.geoms_pos_other += o.geoms_pos_other;
        self.geoms_idx_fmt53 += o.geoms_idx_fmt53;
        self.geoms_idx_std += o.geoms_idx_std;
        for (&k, &v) in &o.rsc_ver_hist {
            *self.rsc_ver_hist.entry(k).or_insert(0) += v;
        }
        for (&k, &v) in &o.pos_fmt_hist {
            *self.pos_fmt_hist.entry(k).or_insert(0) += v;
        }
        self.total_vertices += o.total_vertices;
        self.total_triangles += o.total_triangles;
        self.raw_vb_bytes += o.raw_vb_bytes;
        self.raw_ib_normal_bytes += o.raw_ib_normal_bytes;
        self.raw_ib_swapped_bytes += o.raw_ib_swapped_bytes;
        self.decode_errors += o.decode_errors;
        self.rsc_skipped_zero_gfx += o.rsc_skipped_zero_gfx;
        self.bytes_skipped_zero_gfx += o.bytes_skipped_zero_gfx;
    }
}

#[derive(Default, Debug, Clone)]
pub struct CookGeomSummary {
    pub bytes_in: u64,
    pub sidecar_bytes_out: u64,
    pub raw_sidecar_bytes: u64,
    pub archives_recorded: usize,
    pub geoms_written: usize,
    pub audit: GeomAuditStats,
}

#[inline]
fn parse_rsc_ptr(ptr: u64, sys_len: usize, gfx_len: usize) -> Option<(u8, usize)> {
    if (ptr >> 32) != 0 {
        return None;
    }
    let tag = (ptr >> 28) as u8;
    let off = (ptr & 0x0FFF_FFFF) as usize;
    match tag {
        5 if off <= sys_len => Some((5, off)),
        6 if off <= gfx_len => Some((6, off)),
        _ => None,
    }
}

#[inline]
fn is_null_or_sys_ptr(ptr: u64, sys_len: usize) -> bool {
    ptr == 0 || ((ptr >> 32) == 0 && (ptr >> 28) == 5 && ((ptr & 0x0FFF_FFFF) as usize) < sys_len)
}

/// Fast `sys_seg`-only scan: detects every `grmGeometry` (`0x48` B) in `sys_seg` without needing
/// `gfx_seg` decompressed yet, so non-geometry RSCs skip `gfx_seg` decompression completely!
pub fn scan_sys_seg_candidates(sys_seg: &[u8], gfx_len: usize) -> Vec<CandidateGeom> {
    let mut out = Vec::new();
    let sys_len = sys_seg.len();
    if sys_len < 0x190 {
        return out;
    }

    let mut o = 0usize;
    while o + 0x48 <= sys_len {
        let vtbl = u64::from_le_bytes(sys_seg[o..o + 8].try_into().unwrap());
        let vb_ptr = u64::from_le_bytes(sys_seg[o + 8..o + 16].try_into().unwrap());
        if vtbl == 0 && (vb_ptr >> 32) == 0 && (vb_ptr >> 28) == 5 {
            let vb_off = (vb_ptr & 0x0FFF_FFFF) as usize;
            let ib_ptr = u64::from_le_bytes(sys_seg[o + 0x10..o + 0x18].try_into().unwrap());
            let p38 = u64::from_le_bytes(sys_seg[o + 0x38..o + 0x40].try_into().unwrap());
            let mw_ptr = u64::from_le_bytes(sys_seg[o + 0x40..o + 0x48].try_into().unwrap());

            if vb_off + 0x48 <= sys_len
                && (vb_off & 7) == 0
                && is_null_or_sys_ptr(ib_ptr, sys_len)
                && is_null_or_sys_ptr(p38, sys_len)
                && (mw_ptr == 0
                    || mw_ptr == 0x544c_534d
                    || ((mw_ptr >> 32) == 0
                        && (mw_ptr >> 28) == 5
                        && ((mw_ptr & 0x0FFF_FFFF) as usize) + 0x10 <= sys_len))
            {
                if let Some(cand) = validate_candidate_at(o, vb_off, ib_ptr, mw_ptr, sys_seg, gfx_len)
                {
                    out.push(cand);
                    o += 0x48;
                    continue;
                }
            }
        }
        o += 8;
    }
    out
}

fn validate_candidate_at(
    geom_off: usize,
    vb_off: usize,
    ib_ptr: u64,
    mw_ptr: u64,
    sys_seg: &[u8],
    gfx_len: usize,
) -> Option<CandidateGeom> {
    let sys_len = sys_seg.len();
    let vb_vtbl = u64::from_le_bytes(sys_seg[vb_off..vb_off + 8].try_into().unwrap());
    let vb_cnt = u32::from_le_bytes(sys_seg[vb_off + 8..vb_off + 12].try_into().unwrap()) as usize;
    let vb_stride =
        (u16::from_le_bytes(sys_seg[vb_off + 0x0c..vb_off + 0x0e].try_into().unwrap()) & 0x0fff)
            as usize;
    let vb_rtype = u16::from_le_bytes(sys_seg[vb_off + 0x14..vb_off + 0x16].try_into().unwrap());
    let vb_data_ptr = u64::from_le_bytes(sys_seg[vb_off + 0x18..vb_off + 0x20].try_into().unwrap());
    let vb_res_ptr = u64::from_le_bytes(sys_seg[vb_off + 0x20..vb_off + 0x28].try_into().unwrap());
    let vb_p28 = u64::from_le_bytes(sys_seg[vb_off + 0x28..vb_off + 0x30].try_into().unwrap());
    let vb_p30 = u64::from_le_bytes(sys_seg[vb_off + 0x30..vb_off + 0x38].try_into().unwrap());
    let fvf_ptr = u64::from_le_bytes(sys_seg[vb_off + 0x40..vb_off + 0x48].try_into().unwrap());

    if vb_vtbl != 0
        || vb_res_ptr != 0
        || vb_rtype == 8
        || vb_cnt == 0
        || vb_stride == 0
        || !is_null_or_sys_ptr(vb_p28, sys_len)
        || !is_null_or_sys_ptr(vb_p30, sys_len)
        || (fvf_ptr >> 32) != 0
        || (fvf_ptr >> 28) != 5
    {
        return None;
    }

    let (vb_seg_tag, vb_data_off) = parse_rsc_ptr(vb_data_ptr, sys_len, gfx_len)?;
    let vb_seg_limit = if vb_seg_tag == 5 { sys_len } else { gfx_len };
    let vb_byte_len = vb_cnt.checked_mul(vb_stride)?;
    if vb_data_off.checked_add(vb_byte_len)? > vb_seg_limit {
        return None;
    }

    let fvf_off = (fvf_ptr & 0x0FFF_FFFF) as usize;
    if fvf_off + 0x140 > sys_len || (fvf_off & 3) != 0 {
        return None;
    }
    let pos_byte_off =
        u32::from_le_bytes(sys_seg[fvf_off..fvf_off + 4].try_into().unwrap()) as usize;
    let pos_stride = sys_seg[fvf_off + 0xd0];
    let pos_fmt = sys_seg[fvf_off + 0x104];
    let fvf_138 = u32::from_le_bytes(sys_seg[fvf_off + 0x138..fvf_off + 0x13c].try_into().unwrap());
    let vertex_count = fvf_138 >> 10;

    if vertex_count == 0
        || vertex_count > 16_777_216
        || !(4..=128).contains(&pos_stride)
        || pos_fmt == 0
    {
        return None;
    }
    let pos_bytes = (vertex_count as usize).checked_mul(pos_stride as usize)?;
    let abs_pos_off = vb_data_off.checked_add(pos_byte_off)?;
    if abs_pos_off.checked_add(pos_bytes)? > vb_seg_limit {
        return None;
    }
    if pos_fmt == 16 && (pos_stride < 8 || abs_pos_off < 32) {
        return None;
    }

    // Either meshlet wrapper (`[geom + 0x40] == 0x50xxxxxx`) OR classic `grcIndexBuffer` (`[geom + 0x10] == 0x50xxxxxx`)
    if mw_ptr != 0 && mw_ptr != 0x544c_534d {
        let mw_off = (mw_ptr & 0x0FFF_FFFF) as usize;
        let mb_ptr = u64::from_le_bytes(sys_seg[mw_off..mw_off + 8].try_into().unwrap());
        let tri_word = u32::from_le_bytes(sys_seg[mw_off + 0x0a..mw_off + 0x0e].try_into().unwrap());
        let triangles = tri_word & 0x007f_ffff;
        if (mb_ptr >> 32) != 0 || (mb_ptr >> 28) != 5 || triangles == 0 {
            return None;
        }
        let mb_off = (mb_ptr & 0x0FFF_FFFF) as usize;
        if mb_off + 0x40 > sys_len || (mb_off & 7) != 0 {
            return None;
        }
        let mb_vtbl = u64::from_le_bytes(sys_seg[mb_off..mb_off + 8].try_into().unwrap());
        let mb_cnt =
            u32::from_le_bytes(sys_seg[mb_off + 8..mb_off + 12].try_into().unwrap()) as usize;
        let mb_stride = (u16::from_le_bytes(sys_seg[mb_off + 0x0c..mb_off + 0x0e].try_into().unwrap())
            & 0x0fff) as usize;
        let mb_data_ptr =
            u64::from_le_bytes(sys_seg[mb_off + 0x18..mb_off + 0x20].try_into().unwrap());
        let mb_res_ptr =
            u64::from_le_bytes(sys_seg[mb_off + 0x20..mb_off + 0x28].try_into().unwrap());
        if mb_vtbl != 0 || mb_res_ptr != 0 || mb_cnt == 0 || mb_stride == 0 {
            return None;
        }
        let (mb_seg_tag, mb_data_off) = parse_rsc_ptr(mb_data_ptr, sys_len, gfx_len)?;
        let mb_seg_limit = if mb_seg_tag == 5 { sys_len } else { gfx_len };
        let mb_byte_len = mb_cnt.checked_mul(mb_stride)?;
        if mb_byte_len < 12 || mb_data_off.checked_add(mb_byte_len)? > mb_seg_limit {
            return None;
        }
        return Some(CandidateGeom {
            geom_sys_off: geom_off as u32,
            vb_seg_tag,
            vb_data_off,
            vb_byte_len,
            pos_byte_off,
            pos_stride,
            pos_fmt,
            vertex_count,
            meshlet_seg_tag: mb_seg_tag,
            meshlet_data_off: mb_data_off,
            meshlet_byte_len: mb_byte_len,
            triangles,
            std_ib_stride: 0,
            std_ib_count: 0,
        });
    } else if ib_ptr != 0 {
        let ib_off = (ib_ptr & 0x0FFF_FFFF) as usize;
        if ib_off + 0x40 > sys_len || (ib_off & 7) != 0 {
            return None;
        }
        let ib_vtbl = u64::from_le_bytes(sys_seg[ib_off..ib_off + 8].try_into().unwrap());
        let ib_cnt = u32::from_le_bytes(sys_seg[ib_off + 8..ib_off + 12].try_into().unwrap());
        let ib_stride =
            (u16::from_le_bytes(sys_seg[ib_off + 0x0c..ib_off + 0x0e].try_into().unwrap()) & 0x0fff)
                as u8;
        let ib_data_ptr =
            u64::from_le_bytes(sys_seg[ib_off + 0x18..ib_off + 0x20].try_into().unwrap());
        let ib_res_ptr =
            u64::from_le_bytes(sys_seg[ib_off + 0x20..ib_off + 0x28].try_into().unwrap());
        if ib_vtbl != 0
            || ib_res_ptr != 0
            || ib_cnt == 0
            || !matches!(ib_stride, 2 | 4)
        {
            return None;
        }
        let (ib_seg_tag, ib_data_off) = parse_rsc_ptr(ib_data_ptr, sys_len, gfx_len)?;
        let ib_seg_limit = if ib_seg_tag == 5 { sys_len } else { gfx_len };
        let ib_bytes = (ib_cnt as usize).checked_mul(ib_stride as usize)?;
        if ib_data_off.checked_add(ib_bytes)? > ib_seg_limit {
            return None;
        }
        return Some(CandidateGeom {
            geom_sys_off: geom_off as u32,
            vb_seg_tag,
            vb_data_off,
            vb_byte_len,
            pos_byte_off,
            pos_stride,
            pos_fmt,
            vertex_count,
            meshlet_seg_tag: 0,
            meshlet_data_off: 0,
            meshlet_byte_len: 0,
            triangles: ib_cnt / 3,
            std_ib_stride: ib_stride,
            std_ib_count: ib_cnt,
        });
    }

    None
}

/// Offline decode of Xbox `VertexFormat = 16` (`24+24+16` quantized 8B vertices + `-32B` header)
/// directly into pre-sized `dst` (`vertex_count * 12` bytes of `DXGI_FORMAT_R32G32B32_FLOAT`).
pub fn decode_xbox_vertex_fmt16_into(
    seg: &[u8],
    abs_pos_off: usize,
    pos_stride: usize,
    vertex_count: usize,
    dst: &mut [u8],
) -> Result<()> {
    if abs_pos_off < 32
        || abs_pos_off + vertex_count * pos_stride > seg.len()
        || pos_stride < 8
        || dst.len() != vertex_count * 12
    {
        bail!(
            "fmt16 vertex buffer out of bounds: off={abs_pos_off:#x} stride={pos_stride} verts={vertex_count} len={:#x}",
            seg.len()
        );
    }
    let hdr = &seg[abs_pos_off - 32..abs_pos_off];
    let ox = f32::from_bits(u32::from_le_bytes(hdr[0..4].try_into().unwrap()));
    let oy = f32::from_bits(u32::from_le_bytes(hdr[4..8].try_into().unwrap()));
    let oz = f32::from_bits(u32::from_le_bytes(hdr[8..12].try_into().unwrap()));
    let mode = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
    let sx = f32::from_bits(u32::from_le_bytes(hdr[16..20].try_into().unwrap()));
    let sy = f32::from_bits(u32::from_le_bytes(hdr[20..24].try_into().unwrap()));
    let sz = f32::from_bits(u32::from_le_bytes(hdr[24..28].try_into().unwrap()));

    let src = &seg[abs_pos_off..abs_pos_off + vertex_count * pos_stride];
    match mode {
        0 => {
            for (v, out12) in dst.chunks_exact_mut(12).enumerate() {
                let vo = v * pos_stride;
                let d0 = u32::from_le_bytes(src[vo..vo + 4].try_into().unwrap());
                let d1 = u32::from_le_bytes(src[vo + 4..vo + 8].try_into().unwrap());
                let p0 = ((d0 >> 8) as f32) * sx + ox;
                let p1 = ((((d1 & 0xFFFF) << 8) | (d0 & 0xFF)) as f32) * sy + oy;
                let p2 = ((d1 >> 16) as f32) * sz + oz;
                out12[0..4].copy_from_slice(&p2.to_le_bytes());
                out12[4..8].copy_from_slice(&p1.to_le_bytes());
                out12[8..12].copy_from_slice(&p0.to_le_bytes());
            }
        }
        1 => {
            for (v, out12) in dst.chunks_exact_mut(12).enumerate() {
                let vo = v * pos_stride;
                let d0 = u32::from_le_bytes(src[vo..vo + 4].try_into().unwrap());
                let d1 = u32::from_le_bytes(src[vo + 4..vo + 8].try_into().unwrap());
                let p0 = ((d0 >> 8) as f32) * sx + ox;
                let p1 = ((((d1 & 0xFFFF) << 8) | (d0 & 0xFF)) as f32) * sy + oy;
                let p2 = ((d1 >> 16) as f32) * sz + oz;
                out12[0..4].copy_from_slice(&p1.to_le_bytes());
                out12[4..8].copy_from_slice(&p2.to_le_bytes());
                out12[8..12].copy_from_slice(&p0.to_le_bytes());
            }
        }
        _ => {
            for (v, out12) in dst.chunks_exact_mut(12).enumerate() {
                let vo = v * pos_stride;
                let d0 = u32::from_le_bytes(src[vo..vo + 4].try_into().unwrap());
                let d1 = u32::from_le_bytes(src[vo + 4..vo + 8].try_into().unwrap());
                let p0 = ((d0 >> 8) as f32) * sx + ox;
                let p1 = ((((d1 & 0xFFFF) << 8) | (d0 & 0xFF)) as f32) * sy + oy;
                let p2 = ((d1 >> 16) as f32) * sz + oz;
                out12[0..4].copy_from_slice(&p0.to_le_bytes());
                out12[4..8].copy_from_slice(&p1.to_le_bytes());
                out12[8..12].copy_from_slice(&p2.to_le_bytes());
            }
        }
    }
    Ok(())
}

/// Offline decode of Xbox `VertexFormat = 16` (`24+24+16` quantized 8B vertices + `-32B` header)
/// into pure PC `DXGI_FORMAT_R32G32B32_FLOAT` (`12` bytes/vertex).
pub fn decode_xbox_vertex_fmt16_to_float3(
    seg: &[u8],
    abs_pos_off: usize,
    pos_stride: usize,
    vertex_count: usize,
) -> Result<Vec<u8>> {
    let mut out = vec![0u8; vertex_count * 12];
    decode_xbox_vertex_fmt16_into(seg, abs_pos_off, pos_stride, vertex_count, &mut out)?;
    Ok(out)
}

/// Offline decode of Xbox `IndexFormat = 53` (`0x35` packed meshlet connectivity)
/// directly into pre-sized `norm_dst` (`triangles * 6`) and optional `swap_dst` (`triangles * 6`).
pub fn decode_xbox_index_fmt53_into(
    packed: &[u8],
    triangles: usize,
    norm_dst: &mut [u8],
    mut swap_dst: Option<&mut [u8]>,
) -> Result<()> {
    if packed.len() < 12 {
        bail!("meshlet buffer too small ({}B)", packed.len());
    }
    let d0 = u32::from_le_bytes(packed[0..4].try_into().unwrap());
    let blocks = (d0 & 0x0001_FFFF) as usize;
    let words = u32::from_le_bytes(packed[4..8].try_into().unwrap()) as usize;
    let first = 12usize
        .checked_add(blocks.checked_mul(16).context("blocks overflow")?)
        .context("first overflow")?;
    let idx_table_off = first
        .checked_add(words.checked_mul(4).context("words overflow")?)
        .context("idx_table_off overflow")?;
    if idx_table_off > packed.len() {
        bail!(
            "meshlet header exceeds buffer: blocks={blocks} words={words} idx_table_off={idx_table_off} > len={}",
            packed.len()
        );
    }
    let idx_table = &packed[idx_table_off..];
    let idx_table_u16_len = idx_table.len() / 2;
    let tri_words = &packed[first..idx_table_off];

    let active_tris = triangles.min(words);
    if active_tris < triangles {
        norm_dst[active_tris * 6..].fill(0);
        if let Some(ref mut sd) = swap_dst {
            sd[active_tris * 6..].fill(0);
        }
    }

    let mut last_blk = usize::MAX;
    let mut base_idx = 0usize;

    if let Some(sd) = swap_dst {
        for (t, (n6, s6)) in norm_dst[..active_tris * 6]
            .chunks_exact_mut(6)
            .zip(sd[..active_tris * 6].chunks_exact_mut(6))
            .enumerate()
        {
            let tri = u32::from_le_bytes(tri_words[t * 4..t * 4 + 4].try_into().unwrap());
            let blk = (tri >> 21) as usize;
            if blk != last_blk {
                if blk >= blocks {
                    bail!("triangle {t} references block {blk} >= {blocks}");
                }
                let bo = 12 + blk * 16;
                let rec_x = u32::from_le_bytes(packed[bo..bo + 4].try_into().unwrap());
                let rec_y = u32::from_le_bytes(packed[bo + 4..bo + 8].try_into().unwrap());
                base_idx = ((((rec_x >> 14) & 1) << 16) | (rec_y & 0xFFFF)) as usize;
                last_blk = blk;
            }
            let p0 = base_idx + (tri & 0x7F) as usize;
            let p1 = base_idx + ((tri >> 7) & 0x7F) as usize;
            let p2 = base_idx + ((tri >> 14) & 0x7F) as usize;
            if p0 >= idx_table_u16_len || p1 >= idx_table_u16_len || p2 >= idx_table_u16_len {
                bail!(
                    "triangle {t} index lookup out of bounds (p0={p0}, p1={p1}, p2={p2}, len={idx_table_u16_len})"
                );
            }
            let b0 = idx_table[p0 * 2];
            let b1 = idx_table[p0 * 2 + 1];
            let b2 = idx_table[p1 * 2];
            let b3 = idx_table[p1 * 2 + 1];
            let b4 = idx_table[p2 * 2];
            let b5 = idx_table[p2 * 2 + 1];
            n6[0] = b0;
            n6[1] = b1;
            n6[2] = b2;
            n6[3] = b3;
            n6[4] = b4;
            n6[5] = b5;
            s6[0] = b4;
            s6[1] = b5;
            s6[2] = b2;
            s6[3] = b3;
            s6[4] = b0;
            s6[5] = b1;
        }
    } else {
        for (t, n6) in norm_dst[..active_tris * 6].chunks_exact_mut(6).enumerate() {
            let tri = u32::from_le_bytes(tri_words[t * 4..t * 4 + 4].try_into().unwrap());
            let blk = (tri >> 21) as usize;
            if blk != last_blk {
                if blk >= blocks {
                    bail!("triangle {t} references block {blk} >= {blocks}");
                }
                let bo = 12 + blk * 16;
                let rec_x = u32::from_le_bytes(packed[bo..bo + 4].try_into().unwrap());
                let rec_y = u32::from_le_bytes(packed[bo + 4..bo + 8].try_into().unwrap());
                base_idx = ((((rec_x >> 14) & 1) << 16) | (rec_y & 0xFFFF)) as usize;
                last_blk = blk;
            }
            let p0 = base_idx + (tri & 0x7F) as usize;
            let p1 = base_idx + ((tri >> 7) & 0x7F) as usize;
            let p2 = base_idx + ((tri >> 14) & 0x7F) as usize;
            if p0 >= idx_table_u16_len || p1 >= idx_table_u16_len || p2 >= idx_table_u16_len {
                bail!(
                    "triangle {t} index lookup out of bounds (p0={p0}, p1={p1}, p2={p2}, len={idx_table_u16_len})"
                );
            }
            n6[0] = idx_table[p0 * 2];
            n6[1] = idx_table[p0 * 2 + 1];
            n6[2] = idx_table[p1 * 2];
            n6[3] = idx_table[p1 * 2 + 1];
            n6[4] = idx_table[p2 * 2];
            n6[5] = idx_table[p2 * 2 + 1];
        }
    }

    Ok(())
}

/// Offline decode of Xbox `IndexFormat = 53` (`0x35` packed meshlet connectivity)
/// into pure PC `DXGI_FORMAT_R16_UINT` (`normal` `(c0, c1, c2)` and `swapped` `(c2, c1, c0)`).
pub fn decode_xbox_index_fmt53_to_r16(
    packed: &[u8],
    triangles: usize,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut norm = vec![0u8; triangles * 6];
    let mut swap = vec![0u8; triangles * 6];
    decode_xbox_index_fmt53_into(packed, triangles, &mut norm, Some(&mut swap))?;
    Ok((norm, swap))
}

thread_local! {
    static GEOM_RAW_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub fn cook_rsc_geometries(
    rsc_ver: u32,
    cands: &[CandidateGeom],
    sys_seg: &[u8],
    gfx_seg: &[u8],
    zlib_level: i32,
    include_swapped_ib: bool,
    do_compress: bool,
    stats: &mut GeomAuditStats,
) -> Vec<CookedGeomBlob> {
    let mut blobs = Vec::new();
    if cands.is_empty() {
        return blobs;
    }
    stats.rsc_with_geoms += 1;
    *stats.rsc_ver_hist.entry(rsc_ver).or_insert(0) += 1;

    GEOM_RAW_SCRATCH.with(|cell| {
        let mut raw = cell.borrow_mut();

        for c in cands {
            stats.geoms_total += 1;
            *stats.pos_fmt_hist.entry(c.pos_fmt).or_insert(0) += 1;
            match c.pos_fmt {
                16 => stats.geoms_pos_fmt16 += 1,
                6 => stats.geoms_pos_fmt6 += 1,
                _ => stats.geoms_pos_other += 1,
            }
            let has_meshlet = c.meshlet_seg_tag != 0;
            if has_meshlet {
                stats.geoms_idx_fmt53 += 1;
            } else {
                stats.geoms_idx_std += 1;
            }
            stats.total_vertices += c.vertex_count as u64;
            stats.total_triangles += c.triangles as u64;

            let need_vb = c.pos_fmt == 16;
            let need_ib = has_meshlet;
            if !need_vb && !need_ib {
                continue;
            }
            stats.geoms_need_sidecar += 1;

            let vb_len = if need_vb {
                (c.vertex_count as usize) * 12
            } else {
                0
            };
            let ib_len = if need_ib {
                (c.triangles as usize) * 6
            } else {
                0
            };
            let swap_len = if need_ib && include_swapped_ib {
                ib_len
            } else {
                0
            };
            let total_raw = vb_len + ib_len + swap_len;

            if raw.len() < total_raw {
                raw.resize(total_raw, 0);
            }
            let raw_slice = &mut raw[..total_raw];

            if need_vb {
                let vb_seg = if c.vb_seg_tag == 5 { sys_seg } else { gfx_seg };
                if decode_xbox_vertex_fmt16_into(
                    vb_seg,
                    c.vb_data_off + c.pos_byte_off,
                    c.pos_stride as usize,
                    c.vertex_count as usize,
                    &mut raw_slice[..vb_len],
                )
                .is_err()
                {
                    stats.decode_errors += 1;
                    continue;
                }
            }

            if need_ib {
                let mb_seg = if c.meshlet_seg_tag == 5 { sys_seg } else { gfx_seg };
                if c.meshlet_data_off + c.meshlet_byte_len > mb_seg.len() {
                    stats.decode_errors += 1;
                    continue;
                }
                let slice = &mb_seg[c.meshlet_data_off..c.meshlet_data_off + c.meshlet_byte_len];
                let (norm_dst, swap_dst) = if include_swapped_ib {
                    let (n, s) = raw_slice[vb_len..].split_at_mut(ib_len);
                    (n, Some(s))
                } else {
                    (&mut raw_slice[vb_len..vb_len + ib_len], None)
                };
                if decode_xbox_index_fmt53_into(slice, c.triangles as usize, norm_dst, swap_dst)
                    .is_err()
                {
                    stats.decode_errors += 1;
                    continue;
                }
            }

            stats.raw_vb_bytes += vb_len as u64;
            stats.raw_ib_normal_bytes += ib_len as u64;
            if include_swapped_ib {
                stats.raw_ib_swapped_bytes += swap_len as u64;
            }

            if !do_compress {
                continue;
            }

            let mut flags = 0u16;
            if need_vb {
                flags |= GEOM_FLAG_HAS_VB_FLOAT3;
            }
            if need_ib {
                flags |= GEOM_FLAG_HAS_IB_R16;
                if include_swapped_ib {
                    flags |= GEOM_FLAG_HAS_IB_SWAPPED_R16;
                }
            }
            let uncomp_len = total_raw as u32;
            let payload = if zlib_level > 0 {
                match zlib_compress_if_smaller(raw_slice, zlib_level) {
                    Ok(Some(comp)) => {
                        flags |= GEOM_FLAG_PAYLOAD_ZLIB;
                        comp
                    }
                    _ => raw_slice.to_vec(),
                }
            } else {
                raw_slice.to_vec()
            };

            blobs.push(CookedGeomBlob {
                geom_sys_off: c.geom_sys_off,
                flags,
                orig_pos_fmt: c.pos_fmt,
                orig_idx_fmt: if need_ib { 53 } else { c.std_ib_stride },
                vertex_count: c.vertex_count,
                index_count: if need_ib {
                    c.triangles * 3
                } else {
                    c.std_ib_count
                },
                uncomp_len,
                payload,
            });
        }
    });

    blobs
}

/// Processes one nested/leaf RPF9 buffer in memory (`archive_key`, e.g. `"levels.rpf@0x1001ca7000"`).
pub fn extract_rpf_buffer_geoms(
    src: &[u8],
    assets_sub_toc: Option<&Rpf9Toc>,
    archive_key: &str,
    tfit: &Tfit2Context,
    zlib_level: i32,
    include_swapped_ib: bool,
    do_compress: bool,
    only_keys: Option<&FxHashSet<String>>,
    out_entries: &mut Vec<(String, u32, CookedGeomBlob)>,
    stats: &mut GeomAuditStats,
) -> Result<()> {
    if src.len() < 0x40 || &src[0..4] != RPF9_MAGIC {
        return Ok(());
    }
    let toc = parse_and_decrypt_toc(src, tfit)?;
    let files_tbl = toc.tables.get(&TBL_FILES).copied();
    let rsc_tbl = toc.tables.get(&TBL_RSC).copied();
    let ch_tbl = toc.tables.get(&TBL_CHUNKS).copied();
    let enc_tbl = toc.tables.get(&TBL_ENC).copied();

    // 1. Recurse into nested sub-RPFs if present
    if let Some(ft) = files_tbl {
        let mut file_is_enc = vec![false; ft.count as usize];
        if let Some(et) = enc_tbl {
            for e in 0..toc.num_entries {
                if toc.cell(e, et.col_idx).is_some()
                    && let Some(fi) = toc.cell(e, ft.col_idx)
                    && fi < file_is_enc.len()
                {
                    file_is_enc[fi] = true;
                }
            }
        }
        let assets_ft = assets_sub_toc.and_then(|at| at.tables.get(&TBL_FILES).copied());
        for fi in 0..ft.count as usize {
            if file_is_enc[fi] {
                continue;
            }
            let fo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[fo + 8..fo + 16].try_into()?);
            let flags = q0 >> 40;
            let orig_off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
            let orig_len = ((q1 * 16) as usize).min(src.len().saturating_sub(orig_off));
            if flags == 0 && orig_len >= 0x40 && &src[orig_off..orig_off + 4] == RPF9_MAGIC {
                let runtime_off = if let (Some(at), Some(aft)) = (assets_sub_toc, assets_ft)
                    && fi < aft.count as usize
                {
                    let afo = at.sec5 + aft.offset as usize + fi * aft.stride as usize;
                    let aq0 = u64::from_le_bytes(at.bytes[afo..afo + 8].try_into()?);
                    (aq0 & 0x00FF_FFFF_FFFF) * 16
                } else {
                    orig_off as u64
                };
                let child_key = format!("{archive_key}@{runtime_off:#x}");
                extract_rpf_buffer_geoms(
                    &src[orig_off..orig_off + orig_len],
                    None,
                    &child_key,
                    tfit,
                    zlib_level,
                    include_swapped_ib,
                    do_compress,
                    only_keys,
                    out_entries,
                    stats,
                )?;
            }
        }
    }

    let (Some(rt), Some(ct)) = (rsc_tbl, ch_tbl) else {
        return Ok(());
    };
    if let Some(filter) = only_keys
        && !filter.contains(archive_key)
    {
        return Ok(());
    }

    stats.nested_rpfs_total += 1;
    let mut rsc_is_enc = vec![false; rt.count as usize];
    if let Some(et) = enc_tbl {
        for e in 0..toc.num_entries {
            if toc.cell(e, et.col_idx).is_some()
                && let Some(ri) = toc.cell(e, rt.col_idx)
                && ri < rsc_is_enc.len()
            {
                rsc_is_enc[ri] = true;
            }
        }
    }

    let geoms_before = stats.geoms_need_sidecar;
    let mut raw_stream: Vec<u8> = Vec::new();
    let mut chunks: Vec<DecodedChunk> = Vec::new();

    for entry_idx in 0..toc.num_entries {
        let Some(ri) = toc.cell(entry_idx, rt.col_idx) else {
            continue;
        };
        let Some(ci) = toc.cell(entry_idx, ct.col_idx) else {
            continue;
        };
        if ri >= rt.count as usize || ci >= ct.count as usize || rsc_is_enc[ri] {
            continue;
        }
        stats.rsc_total += 1;

        let ro = toc.sec5 + rt.offset as usize + ri * rt.stride as usize;
        let sys_word = u32::from_le_bytes(toc.bytes[ro..ro + 4].try_into()?);
        let gfx_word = u32::from_le_bytes(toc.bytes[ro + 4..ro + 8].try_into()?);
        let ondisk16 = u32::from_le_bytes(toc.bytes[ro + 8..ro + 12].try_into()?) as usize;
        let r_off16 = u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into()?) as usize;
        let rsc_ver = u32::from_le_bytes(toc.bytes[ro + 16..ro + 20].try_into()?);

        let sys_bytes_expected = (sys_word & !0xF) as usize;
        let gfx_bytes_expected = (gfx_word & !0xF) as usize;
        let disk_start = r_off16 * 16;
        let disk_len = ondisk16 * 16;
        // Skip only non-drawable pure CPU/System RSCs (gfx==0 AND rsc_ver not in 2|3|4|18);
        // drawable versions are still scanned even if gfx==0 so sys-resident buffers cannot be missed.
        if is_pure_sys_non_geom_rsc(rsc_ver, gfx_bytes_expected) {
            stats.rsc_skipped_zero_gfx += 1;
            stats.bytes_skipped_zero_gfx += sys_bytes_expected as u64;
            continue;
        }
        if sys_bytes_expected < 0x190 || disk_start + disk_len > src.len() {
            continue;
        }

        let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
        let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
        let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into()?) as usize;
        let c_unk = u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into()?);
        let cver = (c_unk >> 8) as u8;
        if n_ch == 0 || !matches!(cver, 2 | 3 | 4) {
            continue;
        }

        chunks.clear();
        chunks.reserve(n_ch);
        let mut all_ok = true;
        for k in 0..n_ch {
            let cpos = co + c_rel + k * 8;
            if cpos + 8 > toc.bytes.len() {
                all_ok = false;
                break;
            }
            let val = u64::from_le_bytes(toc.bytes[cpos..cpos + 8].try_into()?);
            match decode_chunk_entry(val, cver) {
                Some(dc) if dc.codec == 0 || dc.codec == 3 => chunks.push(dc),
                _ => {
                    all_ok = false;
                    break;
                }
            }
        }
        if !all_ok {
            continue;
        }

        // Phase 1: decompress `sys_seg` ONLY to check if this RSC contains any `grmGeometry`!
        raw_stream.clear();
        raw_stream.reserve(sys_bytes_expected);
        let mut cur_disk = disk_start + 0x10;
        let mut chunk_idx = 0usize;
        let mut decomp_ok = true;
        while chunk_idx < n_ch && raw_stream.len() < sys_bytes_expected {
            let dc = chunks[chunk_idx];
            if cur_disk + dc.comp_aligned as usize > src.len() {
                decomp_ok = false;
                break;
            }
            let slice = &src[cur_disk..cur_disk + dc.comp_exact as usize];
            match dc.codec {
                0 => raw_stream.extend_from_slice(slice),
                3 => {
                    if zlib_decompress_append(slice, dc.uncomp_bytes as usize, &mut raw_stream)
                        .is_err()
                    {
                        decomp_ok = false;
                        break;
                    }
                }
                _ => {
                    decomp_ok = false;
                    break;
                }
            }
            cur_disk += dc.comp_aligned as usize;
            chunk_idx += 1;
        }
        if !decomp_ok || raw_stream.len() < sys_bytes_expected {
            continue;
        }

        let cands = scan_sys_seg_candidates(&raw_stream[..sys_bytes_expected], gfx_bytes_expected);
        if cands.is_empty() {
            continue;
        }

        // Phase 2: `grmGeometry` found -> decompress remaining `gfx_seg` chunks!
        raw_stream.reserve(gfx_bytes_expected);
        let total_expected = sys_bytes_expected + gfx_bytes_expected;
        while chunk_idx < n_ch && raw_stream.len() < total_expected {
            let dc = chunks[chunk_idx];
            if cur_disk + dc.comp_aligned as usize > src.len() {
                decomp_ok = false;
                break;
            }
            let slice = &src[cur_disk..cur_disk + dc.comp_exact as usize];
            match dc.codec {
                0 => raw_stream.extend_from_slice(slice),
                3 => {
                    if zlib_decompress_append(slice, dc.uncomp_bytes as usize, &mut raw_stream)
                        .is_err()
                    {
                        decomp_ok = false;
                        break;
                    }
                }
                _ => {
                    decomp_ok = false;
                    break;
                }
            }
            cur_disk += dc.comp_aligned as usize;
            chunk_idx += 1;
        }
        if !decomp_ok || raw_stream.len() < total_expected {
            continue;
        }

        let sys_seg = &raw_stream[..sys_bytes_expected];
        let gfx_seg = &raw_stream[sys_bytes_expected..total_expected];
        let blobs = cook_rsc_geometries(
            rsc_ver,
            &cands,
            sys_seg,
            gfx_seg,
            zlib_level,
            include_swapped_ib,
            do_compress,
            stats,
        );
        for b in blobs {
            out_entries.push((archive_key.to_string(), entry_idx as u32, b));
        }
    }

    if stats.geoms_need_sidecar > geoms_before {
        stats.nested_rpfs_with_geoms += 1;
    }
    Ok(())
}

fn read_top_toc(path: &Path, tfit: &Tfit2Context) -> Result<Rpf9Toc> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hdr = [0u8; 0x40];
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != RPF9_MAGIC {
        bail!("{} is not an RPF9 archive", path.display());
    }
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    f.seek(SeekFrom::Start(0))?;
    let mut toc_raw = vec![0u8; sz1];
    f.read_exact(&mut toc_raw)?;
    parse_and_decrypt_toc(&toc_raw, tfit)
}

struct PendingRecord {
    archive_key: String,
    entry_idx: u32,
    geom_sys_off: u32,
    flags: u16,
    orig_pos_fmt: u8,
    orig_idx_fmt: u8,
    vertex_count: u32,
    index_count: u32,
    data_offset: u64,
    comp_len: u32,
    uncomp_len: u32,
}

struct StreamSidecarWriter {
    writer: BufWriter<File>,
    payload_cursor: u64,
    block_buf: Vec<u8>,
    block_hashes: Vec<[u8; 32]>,
    records: Vec<PendingRecord>,
}

impl StreamSidecarWriter {
    fn create(dst: &Path) -> Result<Self> {
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = File::create(dst).with_context(|| format!("creating {}", dst.display()))?;
        f.write_all(&[0u8; G6RG_HEADER_LEN as usize])?;
        Ok(Self {
            writer: BufWriter::with_capacity(16 * 1024 * 1024, f),
            payload_cursor: 0,
            block_buf: Vec::with_capacity(G6RG_BLOCK_SIZE as usize),
            block_hashes: Vec::new(),
            records: Vec::new(),
        })
    }

    fn append_blob(&mut self, archive_key: String, entry_idx: u32, blob: CookedGeomBlob) -> Result<()> {
        let data_offset = G6RG_HEADER_LEN + self.payload_cursor;
        let comp_len = blob.payload.len() as u32;
        self.writer.write_all(&blob.payload)?;
        self.payload_cursor += blob.payload.len() as u64;

        let mut rem = blob.payload.as_slice();
        let bsz = G6RG_BLOCK_SIZE as usize;
        while !rem.is_empty() {
            if self.block_buf.is_empty() && rem.len() >= bsz {
                self.block_hashes.push(Sha256::digest(&rem[..bsz]));
                rem = &rem[bsz..];
                continue;
            }
            let space = bsz - self.block_buf.len();
            let take = space.min(rem.len());
            self.block_buf.extend_from_slice(&rem[..take]);
            rem = &rem[take..];
            if self.block_buf.len() == bsz {
                self.block_hashes.push(Sha256::digest(&self.block_buf));
                self.block_buf.clear();
            }
        }

        self.records.push(PendingRecord {
            archive_key,
            entry_idx,
            geom_sys_off: blob.geom_sys_off,
            flags: blob.flags,
            orig_pos_fmt: blob.orig_pos_fmt,
            orig_idx_fmt: blob.orig_idx_fmt,
            vertex_count: blob.vertex_count,
            index_count: blob.index_count,
            data_offset,
            comp_len,
            uncomp_len: blob.uncomp_len,
        });
        Ok(())
    }

    fn finish(mut self) -> Result<(u64, usize, usize)> {
        if !self.block_buf.is_empty() {
            self.block_hashes.push(Sha256::digest(&self.block_buf));
            self.block_buf.clear();
        }

        // Collect unique sorted archive keys -> archive_id (0..num_archives)
        let mut unique_keys: Vec<String> = self
            .records
            .iter()
            .map(|r| r.archive_key.clone())
            .collect::<FxHashSet<_>>()
            .into_iter()
            .collect();
        unique_keys.sort();
        let key_to_id: FxHashMap<String, u32> = unique_keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i as u32))
            .collect();

        let mut indexed: Vec<(u32, PendingRecord)> = self
            .records
            .into_iter()
            .map(|r| {
                let aid = key_to_id[&r.archive_key];
                (aid, r)
            })
            .collect();
        indexed.sort_by_key(|(aid, r)| (*aid, r.entry_idx, r.geom_sys_off));

        let mut cursor = G6RG_HEADER_LEN + self.payload_cursor;
        let align8 = (8 - (cursor & 7)) & 7;
        if align8 > 0 {
            self.writer.write_all(&[0u8; 8][..align8 as usize])?;
            cursor += align8;
        }

        let archive_table_off = cursor;
        for k in &unique_keys {
            let kb = k.as_bytes();
            anyhow::ensure!(kb.len() <= u16::MAX as usize, "archive_key too long");
            self.writer.write_all(&(kb.len() as u16).to_le_bytes())?;
            self.writer.write_all(kb)?;
            cursor += 2 + kb.len() as u64;
        }
        let align8_2 = (8 - (cursor & 7)) & 7;
        if align8_2 > 0 {
            self.writer.write_all(&[0u8; 8][..align8_2 as usize])?;
            cursor += align8_2;
        }

        let geom_index_off = cursor;
        let num_geoms = indexed.len();
        for (aid, r) in &indexed {
            self.writer.write_all(&aid.to_le_bytes())?;
            self.writer.write_all(&r.entry_idx.to_le_bytes())?;
            self.writer.write_all(&r.geom_sys_off.to_le_bytes())?;
            self.writer.write_all(&r.flags.to_le_bytes())?;
            self.writer.write_all(&[r.orig_pos_fmt, r.orig_idx_fmt])?;
            self.writer.write_all(&r.vertex_count.to_le_bytes())?;
            self.writer.write_all(&r.index_count.to_le_bytes())?;
            self.writer.write_all(&r.data_offset.to_le_bytes())?;
            self.writer.write_all(&r.comp_len.to_le_bytes())?;
            self.writer.write_all(&r.uncomp_len.to_le_bytes())?;
            cursor += 40;
        }

        let block_hashes_off = cursor;
        for bh in &self.block_hashes {
            self.writer.write_all(bh)?;
            cursor += 32;
        }

        let total_file_len = cursor;
        self.writer.flush()?;
        let mut f = self.writer.into_inner()?;
        f.seek(SeekFrom::Start(0))?;
        let mut hdr = [0u8; 64];
        hdr[0..4].copy_from_slice(G6RG_MAGIC);
        hdr[4..8].copy_from_slice(&G6RG_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&(unique_keys.len() as u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&(num_geoms as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&self.payload_cursor.to_le_bytes());
        hdr[24..32].copy_from_slice(&archive_table_off.to_le_bytes());
        hdr[32..40].copy_from_slice(&geom_index_off.to_le_bytes());
        hdr[40..48].copy_from_slice(&block_hashes_off.to_le_bytes());
        hdr[48..52].copy_from_slice(&(self.block_hashes.len() as u32).to_le_bytes());
        hdr[52..56].copy_from_slice(&G6RG_BLOCK_SIZE.to_le_bytes());
        hdr[56..64].copy_from_slice(&total_file_len.to_le_bytes());
        f.write_all(&hdr)?;
        f.flush()?;

        Ok((total_file_len, unique_keys.len(), num_geoms))
    }
}

/// Dedicated background G6RG sidecar writer + SHA-NI block hasher thread.
pub(crate) struct AsyncSidecarWriter {
    tx: Option<mpsc::SyncSender<Vec<(String, u32, CookedGeomBlob)>>>,
    handle: Option<std::thread::JoinHandle<Result<(u64, usize, usize)>>>,
}

impl AsyncSidecarWriter {
    pub(crate) fn create(dst: &Path) -> Result<Self> {
        let mut inner = StreamSidecarWriter::create(dst)?;
        let (tx, rx) = mpsc::sync_channel::<Vec<(String, u32, CookedGeomBlob)>>(16);
        let handle = std::thread::spawn(move || -> Result<(u64, usize, usize)> {
            while let Ok(batch) = rx.recv() {
                for (ak, eidx, blob) in batch {
                    inner.append_blob(ak, eidx, blob)?;
                }
            }
            inner.finish()
        });
        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    pub(crate) fn send_batch(&mut self, batch: Vec<(String, u32, CookedGeomBlob)>) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        if let Some(ref tx) = self.tx {
            if tx.send(batch).is_err() {
                // Background writer exited early due to an I/O error; surface it now.
                self.tx = None;
                if let Some(h) = self.handle.take() {
                    let _ = h.join().unwrap()?;
                }
                bail!("AsyncSidecarWriter channel closed unexpectedly");
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<(u64, usize, usize)> {
        self.tx = None;
        if let Some(h) = self.handle.take() {
            h.join().unwrap()
        } else {
            bail!("AsyncSidecarWriter already finished")
        }
    }
}

/// Streams a top-level `.rpf` archive from read-only `orig_rpf_path`, matching runtime sub-archive
/// offsets against `assets_rpf_path` (if repacked), and either audits (`dst_g6rg == None`) or writes
/// an authenticated `G6RG` v1 sidecar file.
pub fn cook_or_audit_top_rpf_geoms(
    orig_rpf_path: &Path,
    assets_rpf_path: Option<&Path>,
    canonical_top_key: &str,
    dst_g6rg: Option<&Path>,
    tfit: &Tfit2Context,
    zlib_level: i32,
    threads: usize,
    include_swapped_ib: bool,
    only_keys: Option<&FxHashSet<String>>,
    max_sub_rpfs: Option<usize>,
) -> Result<CookGeomSummary> {
    verify_self_test();
    let top_key = canonical_top_key.trim().replace('\\', "/").to_ascii_lowercase();
    let mut src_file = File::open(orig_rpf_path)
        .with_context(|| format!("opening {}", orig_rpf_path.display()))?;
    let src_len = src_file.metadata()?.len();
    let toc = read_top_toc(orig_rpf_path, tfit)?;
    let assets_toc = match assets_rpf_path {
        Some(ap) if ap.exists() => read_top_toc(ap, tfit).ok(),
        _ => None,
    };

    let do_compress = dst_g6rg.is_some();
    let mut summary = CookGeomSummary {
        bytes_in: src_len,
        ..Default::default()
    };

    let mut writer_opt = match dst_g6rg {
        Some(p) => Some(AsyncSidecarWriter::create(p)?),
        None => None,
    };

    // Case A: Top-level archive directly has RSCs or no FILES table
    if toc.tables.get(&TBL_FILES).is_none() || toc.tables.contains_key(&TBL_RSC) {
        println!("@@PROGRESS step=geom done=0 total=1");
        let _ = std::io::stdout().flush();
        let mut all = Vec::with_capacity(src_len as usize);
        src_file.seek(SeekFrom::Start(0))?;
        src_file.read_to_end(&mut all)?;
        let mut out_entries = Vec::new();
        extract_rpf_buffer_geoms(
            &all,
            assets_toc.as_ref(),
            &top_key,
            tfit,
            zlib_level,
            include_swapped_ib,
            do_compress,
            only_keys,
            &mut out_entries,
            &mut summary.audit,
        )?;
        if let Some(w) = writer_opt.as_mut() {
            for (_, _, blob) in &out_entries {
                summary.raw_sidecar_bytes += blob.uncomp_len as u64;
            }
            w.send_batch(out_entries)?;
        }
        println!("@@PROGRESS step=geom done=1 total=1");
        let _ = std::io::stdout().flush();
    } else {
        // Case B: Container of sub-RPFs (`levels.rpf`, `packs.rpf`, `story000.rpf`, etc.)
        let ft = toc.tables.get(&TBL_FILES).copied().unwrap();
        let n_files = ft.count as usize;
        let mut top_file_is_enc = vec![false; n_files];
        if let Some(et) = toc.tables.get(&TBL_ENC).copied() {
            for e in 0..toc.num_entries {
                if toc.cell(e, et.col_idx).is_some()
                    && let Some(fi) = toc.cell(e, ft.col_idx)
                    && fi < n_files
                {
                    top_file_is_enc[fi] = true;
                }
            }
        }

        let assets_ft = assets_toc
            .as_ref()
            .and_then(|at| at.tables.get(&TBL_FILES).copied());

        #[derive(Clone)]
        struct SubJob {
            orig_off: u64,
            disk_len: u64,
            child_key: String,
        }

        let mut jobs = Vec::new();
        let mut bytes_sampled = 0u64;
        for fi in 0..n_files {
            if top_file_is_enc[fi] {
                continue;
            }
            let eo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
            let flags = q0 >> 40;
            let orig_off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let disk_len = q1 * 16;
            if flags != 0 || disk_len < 0x40 {
                continue;
            }
            let runtime_off = if let (Some(at), Some(aft)) = (assets_toc.as_ref(), assets_ft)
                && fi < aft.count as usize
            {
                let aeo = at.sec5 + aft.offset as usize + fi * aft.stride as usize;
                let aq0 = u64::from_le_bytes(at.bytes[aeo..aeo + 8].try_into()?);
                (aq0 & 0x00FF_FFFF_FFFF) * 16
            } else {
                orig_off
            };
            let child_key = format!("{top_key}@{runtime_off:#x}");
            if let Some(filter) = only_keys {
                let prefix = format!("{child_key}@");
                if !filter.contains(&child_key) && !filter.iter().any(|k| k.starts_with(&prefix)) {
                    continue;
                }
            }
            jobs.push(SubJob {
                orig_off,
                disk_len,
                child_key,
            });
            bytes_sampled += disk_len;
            if let Some(limit) = max_sub_rpfs
                && jobs.len() >= limit
            {
                break;
            }
        }
        if max_sub_rpfs.is_some() || only_keys.is_some() {
            summary.bytes_in = bytes_sampled;
        }

        let n_workers = threads.max(1);
        let total_jobs = jobs.len().max(1);
        println!("@@PROGRESS step=geom done=0 total={total_jobs}");
        let _ = std::io::stdout().flush();

        const MAX_INFLIGHT_BYTES: u64 = 1536 * 1024 * 1024;
        let budget = Arc::new((Mutex::new(0u64), Condvar::new()));
        let (job_tx, job_rx) = mpsc::sync_channel::<Result<(usize, SubJob, Vec<u8>, u64)>>(n_workers * 2);
        let job_rx = Arc::new(Mutex::new(job_rx));
        let reorder: Arc<(
            Mutex<(
                BTreeMap<usize, Result<(Vec<(String, u32, CookedGeomBlob)>, GeomAuditStats, u64)>>,
                bool,
            )>,
            Condvar,
        )> = Arc::new((Mutex::new((BTreeMap::new(), false)), Condvar::new()));

        let pipe_res: Result<()> = std::thread::scope(|scope| {
            let reader_budget = Arc::clone(&budget);
            let reader_ro = Arc::clone(&reorder);
            let jobs_ref = &jobs;
            let reader_h = scope.spawn(move || {
                for (seq, j) in jobs_ref.iter().enumerate() {
                    if reader_ro.0.lock().unwrap().1 {
                        break;
                    }
                    let read_len = j.disk_len.min(src_len.saturating_sub(j.orig_off)) as usize;
                    let charge = (read_len as u64).max(4096);
                    {
                        let (lk, cv) = &*reader_budget;
                        let mut inflight = lk.lock().unwrap();
                        while *inflight > 0 && *inflight + charge > MAX_INFLIGHT_BYTES {
                            if reader_ro.0.lock().unwrap().1 {
                                return;
                            }
                            inflight = cv.wait(inflight).unwrap();
                        }
                        *inflight += charge;
                    }
                    let mut buf = vec![0u8; read_len];
                    let r = src_file
                        .seek(SeekFrom::Start(j.orig_off))
                        .and_then(|_| src_file.read_exact(&mut buf));
                    match r {
                        Ok(()) => {
                            if job_tx.send(Ok((seq, j.clone(), buf, charge))).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = job_tx.send(Err(anyhow::anyhow!(
                                "reading sub-RPF {} off={:#x} len={read_len}: {err}",
                                j.child_key,
                                j.orig_off
                            )));
                            break;
                        }
                    }
                }
                drop(job_tx);
            });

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
                            Ok((seq, j, buf, charge)) => {
                                let res = (|| -> Result<_> {
                                    let mut st = GeomAuditStats::default();
                                    let mut entries = Vec::new();
                                    if buf.len() >= 0x40 && &buf[0..4] == RPF9_MAGIC {
                                        extract_rpf_buffer_geoms(
                                            &buf,
                                            None,
                                            &j.child_key,
                                            tfit,
                                            zlib_level,
                                            include_swapped_ib,
                                            do_compress,
                                            only_keys,
                                            &mut entries,
                                            &mut st,
                                        )?;
                                    }
                                    Ok((entries, st, charge))
                                })();
                                let (lk, cv) = &*ro;
                                let mut g = lk.lock().unwrap();
                                if res.is_err() {
                                    g.1 = true;
                                }
                                g.0.insert(seq, res);
                                cv.notify_all();
                            }
                            Err(err) => {
                                let (lk, cv) = &*ro;
                                let mut g = lk.lock().unwrap();
                                g.1 = true;
                                g.0.insert(usize::MAX, Err(err));
                                cv.notify_all();
                                break;
                            }
                        }
                    }
                }));
            }

            let mut next_seq = 0usize;
            let mut last_report = 0usize;
            let mut err_out: Option<anyhow::Error> = None;

            while next_seq < jobs.len() {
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
                match res {
                    Ok((entries, st, charge)) => {
                        summary.audit.merge(&st);
                        if let Some(w) = writer_opt.as_mut() {
                            for (_, _, b) in &entries {
                                summary.raw_sidecar_bytes += b.uncomp_len as u64;
                            }
                            if let Err(e) = w.send_batch(entries) {
                                err_out = Some(e);
                                reorder.0.lock().unwrap().1 = true;
                                budget.1.notify_all();
                                break;
                            }
                        }
                        {
                            let (lk, cv) = &*budget;
                            let mut inflight = lk.lock().unwrap();
                            *inflight = inflight.saturating_sub(charge);
                            cv.notify_all();
                        }
                        next_seq += 1;
                        if next_seq - last_report >= 8 || next_seq == jobs.len() {
                            last_report = next_seq;
                            println!("@@PROGRESS step=geom done={next_seq} total={total_jobs}");
                            let _ = std::io::stdout().flush();
                        }
                    }
                    Err(e) => {
                        err_out = Some(e);
                        reorder.0.lock().unwrap().1 = true;
                        budget.1.notify_all();
                        break;
                    }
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
        println!("@@PROGRESS step=geom done={total_jobs} total={total_jobs}");
        let _ = std::io::stdout().flush();
    }

    if let Some(w) = writer_opt {
        let (total_len, n_arch, n_geoms) = w.finish()?;
        summary.sidecar_bytes_out = total_len;
        summary.archives_recorded = n_arch;
        summary.geoms_written = n_geoms;
    }

    Ok(summary)
}

/// Computes `(total_file_len, meta_sha256, full_file_sha256)` of a `.g6rg` sidecar file and
/// verifies every 4 MiB payload block hash against the embedded block-hash table.
pub fn compute_and_verify_g6rg_digests(path: &Path) -> Result<(u64, [u8; 32], [u8; 32])> {
    compute_and_verify_g6rg_digests_ex(path, None)
}

pub fn compute_and_verify_g6rg_digests_ex(
    path: &Path,
    expected_meta: Option<[u8; 32]>,
) -> Result<(u64, [u8; 32], [u8; 32])> {
    verify_self_test();
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let actual_len = f.metadata()?.len();
    if actual_len < G6RG_HEADER_LEN {
        bail!("sidecar {} too small ({actual_len}B)", path.display());
    }
    let mut hdr = [0u8; 64];
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != G6RG_MAGIC {
        bail!("invalid G6RG magic in {}", path.display());
    }
    let ver = u32::from_le_bytes(hdr[4..8].try_into()?);
    if ver != G6RG_VERSION {
        bail!("unsupported G6RG version {ver}");
    }
    let payload_len = u64::from_le_bytes(hdr[16..24].try_into()?);
    let archive_table_off = u64::from_le_bytes(hdr[24..32].try_into()?);
    let block_hashes_off = u64::from_le_bytes(hdr[40..48].try_into()?);
    let num_blocks = u32::from_le_bytes(hdr[48..52].try_into()?) as usize;
    let block_size = u32::from_le_bytes(hdr[52..56].try_into()?) as usize;
    let total_file_len = u64::from_le_bytes(hdr[56..64].try_into()?);

    if total_file_len != actual_len
        || archive_table_off < G6RG_HEADER_LEN + payload_len
        || block_hashes_off > total_file_len
        || block_hashes_off + (num_blocks as u64) * 32 != total_file_len
        || block_size == 0
    {
        bail!("corrupt G6RG header bounds in {}", path.display());
    }

    let expected_blocks = if payload_len == 0 {
        0
    } else {
        payload_len.div_ceil(block_size as u64) as usize
    };
    if num_blocks != expected_blocks {
        bail!("G6RG num_blocks mismatch ({num_blocks} vs expected {expected_blocks})");
    }

    // Read tail `[archive_table_off .. total_file_len)` to compute `meta_sha256` and check blocks
    let tail_len = (total_file_len - archive_table_off) as usize;
    let mut tail = vec![0u8; tail_len];
    f.seek(SeekFrom::Start(archive_table_off))?;
    f.read_exact(&mut tail)?;

    let mut meta_h = Sha256::new();
    meta_h.update(&hdr);
    meta_h.update(&tail);
    let meta_sha256 = meta_h.finalize();
    if let Some(exp_m) = expected_meta
        && meta_sha256 != exp_m
    {
        bail!(
            "sidecar '{}' meta SHA-256 mismatch (expected {}, got {}) — REFUSING!",
            path.display(),
            hex_encode_32(&exp_m),
            hex_encode_32(&meta_sha256)
        );
    }

    let bh_rel = (block_hashes_off - archive_table_off) as usize;
    let block_table = &tail[bh_rel..bh_rel + num_blocks * 32];

    let mut full_h = Sha256::new();
    full_h.update(&hdr);
    f.seek(SeekFrom::Start(G6RG_HEADER_LEN))?;

    let pad_len = (archive_table_off - (G6RG_HEADER_LEN + payload_len)) as usize;
    let mut pad_bytes = vec![0u8; pad_len];

    // Pipelined sequential reader + main-thread SHA-NI `full_h` + parallel SHA-NI 4 MiB block-hash verifiers
    if num_blocks <= 2 {
        let mut buf = vec![0u8; block_size];
        let mut rem_payload = payload_len;
        let mut blk_idx = 0usize;
        while rem_payload > 0 {
            let take = (block_size as u64).min(rem_payload) as usize;
            f.read_exact(&mut buf[..take])?;
            full_h.update(&buf[..take]);
            let got = Sha256::digest(&buf[..take]);
            let exp = &block_table[blk_idx * 32..(blk_idx + 1) * 32];
            if got.as_slice() != exp {
                bail!(
                    "G6RG payload block #{blk_idx} SHA-256 mismatch in {}",
                    path.display()
                );
            }
            rem_payload -= take as u64;
            blk_idx += 1;
        }
        if pad_len > 0 {
            f.read_exact(&mut pad_bytes)?;
        }
    } else {
        let n_verifiers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 4);
        let pool_size = (n_verifiers * 3 + 4).min(num_blocks);

        let (free_tx, free_rx) = mpsc::channel::<Vec<u8>>();
        for _ in 0..pool_size {
            let _ = free_tx.send(vec![0u8; block_size]);
        }
        let (read_tx, read_rx) = mpsc::sync_channel::<Result<(usize, Vec<u8>, usize)>>(pool_size);
        let (verify_tx, verify_rx) = mpsc::sync_channel::<(usize, Vec<u8>, usize)>(pool_size);
        let verify_rx = Arc::new(Mutex::new(verify_rx));
        let failed_flag = Arc::new(AtomicBool::new(false));
        let first_err: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
        let pad_out: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

        std::thread::scope(|scope| {
            // Sequential Reader thread (strictly sequential I/O — optimal for both NVMe and HDD)
            let r_abort = Arc::clone(&failed_flag);
            let r_pad = Arc::clone(&pad_out);
            let reader_h = scope.spawn(move || {
                let mut rem = payload_len;
                let mut blk_idx = 0usize;
                while rem > 0 {
                    if r_abort.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(mut buf) = free_rx.recv() else { break };
                    let take = (block_size as u64).min(rem) as usize;
                    if let Err(e) = f.read_exact(&mut buf[..take]) {
                        let _ = read_tx.send(Err(anyhow::anyhow!(
                            "reading block #{blk_idx} of {}: {e}",
                            path.display()
                        )));
                        break;
                    }
                    if read_tx.send(Ok((blk_idx, buf, take))).is_err() {
                        break;
                    }
                    rem -= take as u64;
                    blk_idx += 1;
                }
                if rem == 0 && pad_len > 0 && !r_abort.load(Ordering::Relaxed) {
                    let mut p = vec![0u8; pad_len];
                    if let Err(e) = f.read_exact(&mut p) {
                        let _ = read_tx.send(Err(anyhow::anyhow!(
                            "reading tail padding of {}: {e}",
                            path.display()
                        )));
                    } else {
                        *r_pad.lock().unwrap() = p;
                    }
                }
                drop(read_tx);
            });

            // Parallel SHA-NI block-hash verify workers
            let mut vh = Vec::with_capacity(n_verifiers);
            for _ in 0..n_verifiers {
                let vrx = Arc::clone(&verify_rx);
                let ftx = free_tx.clone();
                let fabort = Arc::clone(&failed_flag);
                let ferr = Arc::clone(&first_err);
                vh.push(scope.spawn(move || {
                    loop {
                        let msg = {
                            let g = vrx.lock().unwrap();
                            g.recv()
                        };
                        let Ok((blk_idx, buf, take)) = msg else { break };
                        if !fabort.load(Ordering::Relaxed) {
                            let got = Sha256::digest(&buf[..take]);
                            let exp = &block_table[blk_idx * 32..(blk_idx + 1) * 32];
                            if got.as_slice() != exp {
                                fabort.store(true, Ordering::Relaxed);
                                let mut eg = ferr.lock().unwrap();
                                if eg.is_none() {
                                    *eg = Some(anyhow::anyhow!(
                                        "G6RG payload block #{blk_idx} SHA-256 mismatch in {}",
                                        path.display()
                                    ));
                                }
                            }
                        }
                        let _ = ftx.send(buf);
                    }
                }));
            }
            drop(free_tx);

            // Main thread updates sequential full-file SHA-256 (SHA-NI) then hands block to verify pool
            while let Ok(item) = read_rx.recv() {
                match item {
                    Ok((blk_idx, buf, take)) => {
                        if !failed_flag.load(Ordering::Relaxed) {
                            full_h.update(&buf[..take]);
                        }
                        if verify_tx.send((blk_idx, buf, take)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        failed_flag.store(true, Ordering::Relaxed);
                        let mut eg = first_err.lock().unwrap();
                        if eg.is_none() {
                            *eg = Some(e);
                        }
                        break;
                    }
                }
            }
            drop(verify_tx);

            let _ = reader_h.join();
            for h in vh {
                let _ = h.join();
            }
        });

        if let Some(e) = first_err.lock().unwrap().take() {
            return Err(e);
        }
        if pad_len > 0 {
            pad_bytes = pad_out.lock().unwrap().clone();
        }
    }

    if pad_len > 0 {
        full_h.update(&pad_bytes);
    }
    full_h.update(&tail);
    let full_sha256 = full_h.finalize();

    Ok((total_file_len, meta_sha256, full_sha256))
}

pub fn build_geom_signature_manifest(sidecar_dir: &Path, out_tsv: &Path) -> Result<usize> {
    let mut files: Vec<PathBuf> = Vec::new();
    if sidecar_dir.exists() {
        for entry in std::fs::read_dir(sidecar_dir)? {
            let p = entry?.path();
            if p.extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("g6rg"))
            {
                files.push(p);
            }
        }
    }
    files.sort();

    let mut lines = Vec::with_capacity(files.len() + 1);
    lines.push(
        "# doomsday PC Native DXR Geometry Sidecar SHA-256 Manifest (filename\tsize\tmeta_sha256\tfull_sha256)"
            .to_string(),
    );
    for p in &files {
        let fname = p
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid filename")?
            .to_ascii_lowercase();
        let (len, meta_h, full_h) = compute_and_verify_g6rg_digests(p)?;
        lines.push(format!(
            "{fname}\t{len}\t{}\t{}",
            hex_encode_32(&meta_h),
            hex_encode_32(&full_h)
        ));
    }
    if let Some(parent) = out_tsv.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_tsv, lines.join("\n") + "\n")?;
    Ok(files.len())
}

fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let b = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let nib = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        out[i] = (nib(b[i * 2])? << 4) | nib(b[i * 2 + 1])?;
    }
    Some(out)
}

/// Verifies a `.g6rg` sidecar against `pc_rt_geom_signatures.tsv` using the EXACT same
/// verification contract as runtime (`total_file_len` + `meta_sha256` + every 4 MiB block SHA-256
/// + `full_sha256`).
pub fn verify_sidecar_against_manifest(g6rg_path: &Path, manifest_tsv: &Path) -> Result<()> {
    verify_self_test();
    let text = std::fs::read_to_string(manifest_tsv)
        .with_context(|| format!("reading {}", manifest_tsv.display()))?;
    let mut map: FxHashMap<String, (u64, [u8; 32], [u8; 32])> = FxHashMap::default();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = t.split('\t').collect();
        if parts.len() == 4
            && let Ok(sz) = parts[1].parse::<u64>()
            && let Some(mh) = hex_decode_32(parts[2])
            && let Some(fh) = hex_decode_32(parts[3])
        {
            map.insert(parts[0].to_ascii_lowercase(), (sz, mh, fh));
        }
    }

    let fname = g6rg_path
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid sidecar filename")?
        .to_ascii_lowercase();
    let Some(&(exp_len, exp_meta, exp_full)) = map.get(&fname) else {
        bail!("sidecar '{fname}' not listed in manifest — REFUSING!");
    };

    let (got_len, got_meta, got_full) =
        compute_and_verify_g6rg_digests_ex(g6rg_path, Some(exp_meta))?;
    if got_len != exp_len {
        bail!("sidecar '{fname}' length mismatch ({got_len} != {exp_len}) — REFUSING!");
    }
    if got_meta != exp_meta {
        bail!(
            "sidecar '{fname}' meta SHA-256 mismatch (expected {}, got {}) — REFUSING!",
            hex_encode_32(&exp_meta),
            hex_encode_32(&got_meta)
        );
    }
    if got_full != exp_full {
        bail!(
            "sidecar '{fname}' full SHA-256 mismatch (expected {}, got {}) — REFUSING!",
            hex_encode_32(&exp_full),
            hex_encode_32(&got_full)
        );
    }
    Ok(())
}
