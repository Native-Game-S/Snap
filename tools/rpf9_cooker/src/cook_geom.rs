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
pub const G6RG_VERSION_V2: u32 = 2;
pub const G6RG_HEADER_LEN: u64 = 64;
pub const G6RG_BLOCK_SIZE: u32 = 4 * 1024 * 1024;

pub const GEOM_FLAG_HAS_VB_FLOAT3: u16 = 0x0001;
pub const GEOM_FLAG_HAS_IB_R16: u16 = 0x0002;
pub const GEOM_FLAG_HAS_IB_SWAPPED_R16: u16 = 0x0004;
pub const GEOM_FLAG_PAYLOAD_ZLIB: u16 = 0x0008;
pub const GEOM_FLAG_PAYLOAD_ZSTD: u16 = 0x0010;
pub const GEOM_FLAG_DERIVE_SWAPPED_IB: u16 = 0x0020;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeomCodec {
    Raw,
    Zlib(i32),
    Zstd(i32),
}

impl GeomCodec {
    pub fn parse(codec: &str, level: i32) -> Result<Self> {
        if level <= 0 || codec.eq_ignore_ascii_case("raw") || codec.eq_ignore_ascii_case("none") {
            return Ok(Self::Raw);
        }
        if codec.eq_ignore_ascii_case("zstd") {
            return Ok(Self::Zstd(level.clamp(1, 22)));
        }
        if codec.eq_ignore_ascii_case("zlib") {
            return Ok(Self::Zlib(level.clamp(1, 9)));
        }
        bail!("unsupported geom codec '{codec}' (expected: zstd | zlib | raw)")
    }
}

thread_local! {
    static GEOM_ZSTD_CCTX: RefCell<Option<zstd_safe::CCtx<'static>>> = const { RefCell::new(None) };
    static GEOM_ZSTD_DCTX: RefCell<Option<zstd_safe::DCtx<'static>>> = const { RefCell::new(None) };
    static GEOM_ZSTD_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub fn zstd_compress_if_smaller(src: &[u8], level: i32) -> Result<Option<Vec<u8>>> {
    let bound = zstd_safe::compress_bound(src.len());
    GEOM_ZSTD_CCTX.with(|c_cell| {
        GEOM_ZSTD_SCRATCH.with(|s_cell| {
            let mut c_opt = c_cell.borrow_mut();
            let cctx = c_opt.get_or_insert_with(zstd_safe::CCtx::create);
            let mut scratch = s_cell.borrow_mut();
            if scratch.len() < bound {
                scratch.resize(bound, 0);
            }
            let clen = cctx
                .compress(&mut scratch[..bound], src, level)
                .map_err(|code| {
                    anyhow::anyhow!(
                        "zstd compress failed: {}",
                        zstd_safe::get_error_name(code)
                    )
                })?;
            if clen < src.len() {
                Ok(Some(scratch[..clen].to_vec()))
            } else {
                Ok(None)
            }
        })
    })
}

pub fn zstd_decompress_exact(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; expected_len];
    GEOM_ZSTD_DCTX.with(|d_cell| {
        let mut d_opt = d_cell.borrow_mut();
        let dctx = d_opt.get_or_insert_with(zstd_safe::DCtx::create);
        let got = dctx.decompress(&mut out, src).map_err(|code| {
            anyhow::anyhow!(
                "zstd decompress failed: {}",
                zstd_safe::get_error_name(code)
            )
        })?;
        anyhow::ensure!(
            got == expected_len,
            "zstd decompress length mismatch: got={got} != expected={expected_len}"
        );
        Ok(out)
    })
}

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
    codec: GeomCodec,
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
                } else {
                    flags |= GEOM_FLAG_DERIVE_SWAPPED_IB;
                }
            }
            let uncomp_len = total_raw as u32;
            let payload = match codec {
                GeomCodec::Zstd(lvl) if lvl > 0 => match zstd_compress_if_smaller(raw_slice, lvl) {
                    Ok(Some(comp)) => {
                        flags |= GEOM_FLAG_PAYLOAD_ZSTD;
                        comp
                    }
                    _ => raw_slice.to_vec(),
                },
                GeomCodec::Zlib(lvl) if lvl > 0 => match zlib_compress_if_smaller(raw_slice, lvl) {
                    Ok(Some(comp)) => {
                        flags |= GEOM_FLAG_PAYLOAD_ZLIB;
                        comp
                    }
                    _ => raw_slice.to_vec(),
                },
                _ => raw_slice.to_vec(),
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
    codec: GeomCodec,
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
                    codec,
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
            codec,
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
        let uses_v2 = indexed
            .iter()
            .any(|(_, r)| (r.flags & (GEOM_FLAG_PAYLOAD_ZSTD | GEOM_FLAG_DERIVE_SWAPPED_IB)) != 0);
        let out_ver = if uses_v2 {
            G6RG_VERSION_V2
        } else {
            G6RG_VERSION
        };
        let mut hdr = [0u8; 64];
        hdr[0..4].copy_from_slice(G6RG_MAGIC);
        hdr[4..8].copy_from_slice(&out_ver.to_le_bytes());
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
    codec: GeomCodec,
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
            codec,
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
                                            codec,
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
    if ver != G6RG_VERSION && ver != G6RG_VERSION_V2 {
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
        "# snap PC Native DXR Geometry Sidecar SHA-256 Manifest (filename\tsize\tmeta_sha256\tfull_sha256)"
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

#[derive(Debug, Clone)]
struct ParsedG6rgHeader {
    version: u32,
    num_archives: usize,
    num_geoms: usize,
    payload_len: u64,
    archive_table_off: u64,
    geom_index_off: u64,
    block_hashes_off: u64,
    total_file_len: u64,
}

#[derive(Debug, Clone, Copy)]
struct ParsedG6rgRecord {
    local_aid: u32,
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

fn read_g6rg_metadata(f: &mut File) -> Result<(ParsedG6rgHeader, Vec<String>, Vec<ParsedG6rgRecord>)> {
    let actual_len = f.metadata()?.len();
    anyhow::ensure!(actual_len >= G6RG_HEADER_LEN, "G6RG file too short ({actual_len}B)");
    f.seek(SeekFrom::Start(0))?;
    let mut hdr = [0u8; 64];
    f.read_exact(&mut hdr)?;
    anyhow::ensure!(&hdr[0..4] == G6RG_MAGIC, "invalid G6RG magic");
    let version = u32::from_le_bytes(hdr[4..8].try_into()?);
    anyhow::ensure!(
        version == G6RG_VERSION || version == G6RG_VERSION_V2,
        "unsupported G6RG version {version}"
    );
    let num_archives = u32::from_le_bytes(hdr[8..12].try_into()?) as usize;
    let num_geoms = u32::from_le_bytes(hdr[12..16].try_into()?) as usize;
    let payload_len = u64::from_le_bytes(hdr[16..24].try_into()?);
    let archive_table_off = u64::from_le_bytes(hdr[24..32].try_into()?);
    let geom_index_off = u64::from_le_bytes(hdr[32..40].try_into()?);
    let block_hashes_off = u64::from_le_bytes(hdr[40..48].try_into()?);
    let total_file_len = u64::from_le_bytes(hdr[56..64].try_into()?);

    let payload_end = G6RG_HEADER_LEN + payload_len;
    let geom_index_end = geom_index_off + (num_geoms as u64) * 40;
    anyhow::ensure!(
        total_file_len == actual_len
            && archive_table_off >= payload_end
            && geom_index_off >= archive_table_off
            && geom_index_end <= block_hashes_off
            && block_hashes_off <= total_file_len,
        "corrupt G6RG section bounds"
    );

    let arch_len = (geom_index_off - archive_table_off) as usize;
    let mut arch_buf = vec![0u8; arch_len];
    f.seek(SeekFrom::Start(archive_table_off))?;
    f.read_exact(&mut arch_buf)?;
    let mut archives = Vec::with_capacity(num_archives);
    let mut cur = 0usize;
    for _ in 0..num_archives {
        anyhow::ensure!(cur + 2 <= arch_len, "archive table truncated");
        let klen = u16::from_le_bytes(arch_buf[cur..cur + 2].try_into()?) as usize;
        cur += 2;
        anyhow::ensure!(cur + klen <= arch_len, "archive key truncated");
        let key = std::str::from_utf8(&arch_buf[cur..cur + klen])?.to_string();
        cur += klen;
        archives.push(key);
    }

    let mut idx_buf = vec![0u8; num_geoms * 40];
    f.seek(SeekFrom::Start(geom_index_off))?;
    f.read_exact(&mut idx_buf)?;
    let mut recs = Vec::with_capacity(num_geoms);
    for chunk in idx_buf.chunks_exact(40) {
        recs.push(ParsedG6rgRecord {
            local_aid: u32::from_le_bytes(chunk[0..4].try_into()?),
            entry_idx: u32::from_le_bytes(chunk[4..8].try_into()?),
            geom_sys_off: u32::from_le_bytes(chunk[8..12].try_into()?),
            flags: u16::from_le_bytes(chunk[12..14].try_into()?),
            orig_pos_fmt: chunk[14],
            orig_idx_fmt: chunk[15],
            vertex_count: u32::from_le_bytes(chunk[16..20].try_into()?),
            index_count: u32::from_le_bytes(chunk[20..24].try_into()?),
            data_offset: u64::from_le_bytes(chunk[24..32].try_into()?),
            comp_len: u32::from_le_bytes(chunk[32..36].try_into()?),
            uncomp_len: u32::from_le_bytes(chunk[36..40].try_into()?),
        });
    }

    Ok((
        ParsedG6rgHeader {
            version,
            num_archives,
            num_geoms,
            payload_len,
            archive_table_off,
            geom_index_off,
            block_hashes_off,
            total_file_len,
        },
        archives,
        recs,
    ))
}

fn decode_g6rg_record_payload(rec: &ParsedG6rgRecord, comp: &[u8]) -> Result<Vec<u8>> {
    let is_zlib = (rec.flags & GEOM_FLAG_PAYLOAD_ZLIB) != 0;
    let is_zstd = (rec.flags & GEOM_FLAG_PAYLOAD_ZSTD) != 0;
    anyhow::ensure!(!(is_zlib && is_zstd), "record has both ZLIB and ZSTD flags");
    let ulen = rec.uncomp_len as usize;
    if is_zstd {
        zstd_decompress_exact(comp, ulen)
    } else if is_zlib {
        let mut out = Vec::with_capacity(ulen);
        let got = zlib_decompress_append(comp, ulen, &mut out)?;
        anyhow::ensure!(got == ulen, "zlib len mismatch {got} != {ulen}");
        Ok(out)
    } else {
        anyhow::ensure!(comp.len() == ulen, "raw len mismatch {} != {ulen}", comp.len());
        Ok(comp.to_vec())
    }
}

#[inline]
fn verify_ib_swap_matches_norm(ib_norm: &[u8], ib_swap: &[u8]) -> bool {
    if ib_norm.len() != ib_swap.len() || ib_norm.len() % 6 != 0 {
        return false;
    }
    for (n6, s6) in ib_norm.chunks_exact(6).zip(ib_swap.chunks_exact(6)) {
        if s6[0] != n6[4]
            || s6[1] != n6[5]
            || s6[2] != n6[2]
            || s6[3] != n6[3]
            || s6[4] != n6[0]
            || s6[5] != n6[1]
        {
            return false;
        }
    }
    true
}

#[derive(Debug, Default, Clone)]
pub struct RecompressG6rgSummary {
    pub src_version: u32,
    pub dst_version: u32,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub raw_bytes_in: u64,
    pub raw_bytes_out: u64,
    pub archives: usize,
    pub geoms: usize,
    pub stripped_swap_count: usize,
    pub verified_samples: usize,
}

/// Losslessly recompresses an existing `.g6rg` (v1 or v2) into a compact `.g6rg` v2 file:
/// - Strips redundant on-disk `IB_SWAPPED_R16` (after verifying every triangle matches swapped `IB_NORM`)
///   and sets `GEOM_FLAG_DERIVE_SWAPPED_IB` for zero-precision-loss runtime winding generation;
/// - Compresses every record with `codec` (e.g. `GeomCodec::Zstd(19)`) using multi-threaded bounded RAM;
/// - Never overwrites `src` or an existing `dst`;
/// - Optionally verifies all 4 MiB SHA-256 block hashes and byte-exact VB/IB decode equivalence.
pub fn recompress_g6rg_file(
    src_path: &Path,
    dst_path: &Path,
    codec: GeomCodec,
    strip_swapped_ib: bool,
    threads: usize,
    verify_samples: usize,
) -> Result<RecompressG6rgSummary> {
    verify_self_test();
    if src_path == dst_path || dst_path.exists() {
        bail!(
            "refusing to overwrite existing destination {} (write to a brand-new path or .pc_tmp then atomically rename)",
            dst_path.display()
        );
    }

    let mut src_f = File::open(src_path)
        .with_context(|| format!("opening {}", src_path.display()))?;
    let (hdr, archives, recs) = read_g6rg_metadata(&mut src_f)?;
    let n_geoms = recs.len();

    // Sort a view of indices by `data_offset` for strictly sequential NVMe reads.
    let mut order: Vec<usize> = (0..n_geoms).collect();
    order.sort_unstable_by_key(|&i| recs[i].data_offset);

    let mut writer = AsyncSidecarWriter::create(dst_path)?;
    let n_workers = threads.max(1);
    let mut raw_bytes_in = 0u64;
    let mut raw_bytes_out = 0u64;
    let mut stripped_swap_count = 0usize;

    const BATCH_RECS: usize = 8192;
    const BATCH_MAX_COMP_BYTES: usize = 96 * 1024 * 1024;

    let mut cursor = 0usize;
    let mut last_pct = 0usize;
    while cursor < n_geoms {
        // Sequential read of one bounded batch of records
        let mut batch_jobs: Vec<(ParsedG6rgRecord, Vec<u8>)> = Vec::with_capacity(BATCH_RECS.min(n_geoms - cursor));
        let mut batch_bytes = 0usize;
        while cursor < n_geoms && batch_jobs.len() < BATCH_RECS {
            let r = recs[order[cursor]];
            let clen = r.comp_len as usize;
            if !batch_jobs.is_empty() && batch_bytes + clen > BATCH_MAX_COMP_BYTES {
                break;
            }
            let mut cbuf = vec![0u8; clen];
            src_f.seek(SeekFrom::Start(r.data_offset))?;
            src_f.read_exact(&mut cbuf)?;
            batch_bytes += clen;
            batch_jobs.push((r, cbuf));
            cursor += 1;
        }

        // Parallel decode + verify/strip IB_SWAP + recompress
        let batch_len = batch_jobs.len();
        let next_idx = std::sync::atomic::AtomicUsize::new(0);
        let jobs_ref = &batch_jobs;
        let archives_ref = &archives;
        let results_mtx: Mutex<Vec<Option<(String, u32, CookedGeomBlob, u64, bool)>>> =
            Mutex::new(vec![None; batch_len]);
        let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let abort = AtomicBool::new(false);

        std::thread::scope(|scope| {
            for _ in 0..n_workers.min(batch_len.max(1)) {
                scope.spawn(|| {
                    loop {
                        if abort.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= batch_len {
                            break;
                        }
                        let (r, ref cbuf) = jobs_ref[idx];
                        let step = (|| -> Result<(String, u32, CookedGeomBlob, u64, bool)> {
                            let raw = decode_g6rg_record_payload(&r, cbuf)?;
                            let has_vb = (r.flags & GEOM_FLAG_HAS_VB_FLOAT3) != 0;
                            let has_ib = (r.flags & GEOM_FLAG_HAS_IB_R16) != 0;
                            let has_disk_swap = (r.flags & GEOM_FLAG_HAS_IB_SWAPPED_R16) != 0;
                            let had_derive = (r.flags & GEOM_FLAG_DERIVE_SWAPPED_IB) != 0;
                            let vb_len = if has_vb { (r.vertex_count as usize) * 12 } else { 0 };
                            let ib_len = if has_ib { (r.index_count as usize) * 2 } else { 0 };
                            let sw_len = if has_disk_swap { (r.index_count as usize) * 2 } else { 0 };
                            anyhow::ensure!(
                                vb_len + ib_len + sw_len == raw.len(),
                                "record layout mismatch: vb={vb_len} ib={ib_len} sw={sw_len} raw={}",
                                raw.len()
                            );

                            let mut stripped = false;
                            let (out_raw, mut new_flags): (&[u8], u16) =
                                if strip_swapped_ib && has_ib && has_disk_swap {
                                    let ib_norm = &raw[vb_len..vb_len + ib_len];
                                    let ib_swap = &raw[vb_len + ib_len..vb_len + ib_len + sw_len];
                                    anyhow::ensure!(
                                        verify_ib_swap_matches_norm(ib_norm, ib_swap),
                                        "IB_SWAPPED_R16 mismatch against swapped IB_NORM for aid={} entry={} off={:#x}",
                                        r.local_aid,
                                        r.entry_idx,
                                        r.geom_sys_off
                                    );
                                    stripped = true;
                                    let mut f = r.flags
                                        & !(GEOM_FLAG_HAS_IB_SWAPPED_R16
                                            | GEOM_FLAG_PAYLOAD_ZLIB
                                            | GEOM_FLAG_PAYLOAD_ZSTD);
                                    f |= GEOM_FLAG_DERIVE_SWAPPED_IB;
                                    (&raw[..vb_len + ib_len], f)
                                } else {
                                    let mut f = r.flags
                                        & !(GEOM_FLAG_PAYLOAD_ZLIB | GEOM_FLAG_PAYLOAD_ZSTD);
                                    if strip_swapped_ib && has_ib && !has_disk_swap && had_derive {
                                        f |= GEOM_FLAG_DERIVE_SWAPPED_IB;
                                    }
                                    (&raw[..], f)
                                };

                            let payload = match codec {
                                GeomCodec::Zstd(lvl) if lvl > 0 => {
                                    match zstd_compress_if_smaller(out_raw, lvl)? {
                                        Some(c) => {
                                            new_flags |= GEOM_FLAG_PAYLOAD_ZSTD;
                                            c
                                        }
                                        None => out_raw.to_vec(),
                                    }
                                }
                                GeomCodec::Zlib(lvl) if lvl > 0 => {
                                    match zlib_compress_if_smaller(out_raw, lvl)? {
                                        Some(c) => {
                                            new_flags |= GEOM_FLAG_PAYLOAD_ZLIB;
                                            c
                                        }
                                        None => out_raw.to_vec(),
                                    }
                                }
                                _ => out_raw.to_vec(),
                            };

                            let akey = archives_ref
                                .get(r.local_aid as usize)
                                .cloned()
                                .context("local_aid out of range")?;
                            Ok((
                                akey,
                                r.entry_idx,
                                CookedGeomBlob {
                                    geom_sys_off: r.geom_sys_off,
                                    flags: new_flags,
                                    orig_pos_fmt: r.orig_pos_fmt,
                                    orig_idx_fmt: r.orig_idx_fmt,
                                    vertex_count: r.vertex_count,
                                    index_count: r.index_count,
                                    uncomp_len: out_raw.len() as u32,
                                    payload,
                                },
                                raw.len() as u64,
                                stripped,
                            ))
                        })();

                        match step {
                            Ok(val) => {
                                results_mtx.lock().unwrap()[idx] = Some(val);
                            }
                            Err(e) => {
                                abort.store(true, Ordering::Relaxed);
                                let mut eg = first_err.lock().unwrap();
                                if eg.is_none() {
                                    *eg = Some(e);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });

        if let Some(e) = first_err.into_inner().unwrap() {
            return Err(e);
        }

        let res_vec = results_mtx.into_inner().unwrap();
        let mut out_batch = Vec::with_capacity(batch_len);
        for item in res_vec {
            let (akey, eidx, blob, rin, stripped) = item.expect("missing worker result");
            raw_bytes_in += rin;
            raw_bytes_out += blob.uncomp_len as u64;
            if stripped {
                stripped_swap_count += 1;
            }
            out_batch.push((akey, eidx, blob));
        }
        writer.send_batch(out_batch)?;

        let pct = (cursor * 100) / n_geoms.max(1);
        if pct >= last_pct + 5 || cursor == n_geoms {
            last_pct = pct;
            println!(
                "@@PROGRESS step=recompress_g6rg done={cursor} total={n_geoms} ({pct}%)"
            );
            let _ = std::io::stdout().flush();
        }
    }

    let (bytes_out, n_arch, n_written) = writer.finish()?;
    anyhow::ensure!(
        n_written == n_geoms,
        "recompress count mismatch: written={n_written} != orig={n_geoms}"
    );

    let mut dst_f = File::open(dst_path)?;
    let (dst_hdr, dst_arch, dst_recs) = read_g6rg_metadata(&mut dst_f)?;
    anyhow::ensure!(dst_recs.len() == n_geoms && dst_arch.len() == n_arch);

    let mut verified_samples = 0usize;
    if verify_samples > 0 {
        let _ = compute_and_verify_g6rg_digests(dst_path)?;
        if n_geoms > 0 {
            // Map archive_key -> orig recs index or verify directly since sorted archive_keys & records match!
            anyhow::ensure!(
                dst_arch == archives,
                "archive table mismatch after recompress"
            );
            let step = (n_geoms / verify_samples).max(1);
            let mut i = 0usize;
            while i < n_geoms && verified_samples < verify_samples {
                let r_old = recs[i];
                let r_new = dst_recs[i];
                anyhow::ensure!(
                    r_old.local_aid == r_new.local_aid
                        && r_old.entry_idx == r_new.entry_idx
                        && r_old.geom_sys_off == r_new.geom_sys_off
                        && r_old.vertex_count == r_new.vertex_count
                        && r_old.index_count == r_new.index_count,
                    "record key mismatch at idx={i}"
                );
                let mut c_old = vec![0u8; r_old.comp_len as usize];
                src_f.seek(SeekFrom::Start(r_old.data_offset))?;
                src_f.read_exact(&mut c_old)?;
                let raw_old = decode_g6rg_record_payload(&r_old, &c_old)?;

                let mut c_new = vec![0u8; r_new.comp_len as usize];
                dst_f.seek(SeekFrom::Start(r_new.data_offset))?;
                dst_f.read_exact(&mut c_new)?;
                let raw_new = decode_g6rg_record_payload(&r_new, &c_new)?;

                let vb_len = if (r_old.flags & GEOM_FLAG_HAS_VB_FLOAT3) != 0 {
                    (r_old.vertex_count as usize) * 12
                } else {
                    0
                };
                let ib_len = if (r_old.flags & GEOM_FLAG_HAS_IB_R16) != 0 {
                    (r_old.index_count as usize) * 2
                } else {
                    0
                };
                let cmp_len = if strip_swapped_ib { vb_len + ib_len } else { raw_old.len() };
                anyhow::ensure!(
                    raw_new.as_slice() == &raw_old[..cmp_len],
                    "byte-exact verification failed at idx={i}"
                );
                verified_samples += 1;
                i += step;
            }
        }
    }

    Ok(RecompressG6rgSummary {
        src_version: hdr.version,
        dst_version: dst_hdr.version,
        bytes_in: hdr.total_file_len,
        bytes_out,
        raw_bytes_in,
        raw_bytes_out,
        archives: n_arch,
        geoms: n_written,
        stripped_swap_count,
        verified_samples,
    })
}

/// Native Rust decompression & compression microbenchmark on real `.g6rg` records (zero-alloc DCtx/Inflate).
pub fn bench_g6rg_file(g6rg_path: &Path, max_samples: usize, test_zstd_levels: &[i32]) -> Result<()> {
    let mut f = File::open(g6rg_path)?;
    let (hdr, _arch, recs) = read_g6rg_metadata(&mut f)?;
    let n = recs.len();
    anyhow::ensure!(n > 0, "empty g6rg");
    let step = (n / max_samples.max(1)).max(1);

    let mut sampled_recs = Vec::new();
    let mut sampled_comp = Vec::new();
    let mut sampled_stripped = Vec::new();
    let mut orig_comp_sum = 0usize;
    let mut orig_raw_sum = 0usize;
    let mut stripped_raw_sum = 0usize;

    let mut i = 0usize;
    while i < n && sampled_recs.len() < max_samples {
        let r = recs[i];
        let mut cbuf = vec![0u8; r.comp_len as usize];
        f.seek(SeekFrom::Start(r.data_offset))?;
        f.read_exact(&mut cbuf)?;
        let raw = decode_g6rg_record_payload(&r, &cbuf)?;
        let vb_len = if (r.flags & GEOM_FLAG_HAS_VB_FLOAT3) != 0 {
            (r.vertex_count as usize) * 12
        } else {
            0
        };
        let ib_len = if (r.flags & GEOM_FLAG_HAS_IB_R16) != 0 {
            (r.index_count as usize) * 2
        } else {
            0
        };
        orig_comp_sum += cbuf.len();
        orig_raw_sum += raw.len();
        stripped_raw_sum += vb_len + ib_len;
        sampled_stripped.push((raw[..vb_len + ib_len].to_vec(), vb_len, ib_len));
        sampled_recs.push(r);
        sampled_comp.push(cbuf);
        i += step;
    }

    println!(
        "=== Native Rust G6RG Bench: {} (v{}, {} geoms, sampled={}, orig_comp={:.2} MiB, orig_raw={:.2} MiB, stripped_raw={:.2} MiB) ===",
        g6rg_path.display(),
        hdr.version,
        n,
        sampled_recs.len(),
        orig_comp_sum as f64 / 1048576.0,
        orig_raw_sum as f64 / 1048576.0,
        stripped_raw_sum as f64 / 1048576.0,
    );

    // 1. Measure current on-disk format decode speed (+ swap derivation if v2)
    let mut dctx = zstd_safe::DCtx::create();
    let mut inf = zlib_rs::Inflate::new(true, 15);
    let mut raw_buf = Vec::new();
    let mut sw_buf = Vec::new();
    let mut lat_us = Vec::with_capacity(sampled_recs.len());
    let t_all = std::time::Instant::now();
    for (r, cbuf) in sampled_recs.iter().zip(sampled_comp.iter()) {
        let t0 = std::time::Instant::now();
        let ulen = r.uncomp_len as usize;
        if raw_buf.len() < ulen {
            raw_buf.resize(ulen, 0);
        }
        if (r.flags & GEOM_FLAG_PAYLOAD_ZSTD) != 0 {
            let got = dctx.decompress(&mut raw_buf[..ulen], cbuf).unwrap();
            assert_eq!(got, ulen);
        } else if (r.flags & GEOM_FLAG_PAYLOAD_ZLIB) != 0 {
            inf.reset(true);
            let _ = inf.decompress(cbuf, &mut raw_buf[..ulen], zlib_rs::InflateFlush::Finish).unwrap();
            assert_eq!(inf.total_out() as usize, ulen);
        } else {
            raw_buf[..ulen].copy_from_slice(cbuf);
        }
        if (r.flags & GEOM_FLAG_DERIVE_SWAPPED_IB) != 0 {
            let vb_len = if (r.flags & GEOM_FLAG_HAS_VB_FLOAT3) != 0 {
                (r.vertex_count as usize) * 12
            } else {
                0
            };
            let ib_len = (r.index_count as usize) * 2;
            if sw_buf.len() < ib_len {
                sw_buf.resize(ib_len, 0);
            }
            for (s6, d6) in raw_buf[vb_len..vb_len + ib_len]
                .chunks_exact(6)
                .zip(sw_buf[..ib_len].chunks_exact_mut(6))
            {
                d6[0] = s6[4]; d6[1] = s6[5];
                d6[2] = s6[2]; d6[3] = s6[3];
                d6[4] = s6[0]; d6[5] = s6[1];
            }
        }
        lat_us.push(t0.elapsed().as_nanos() as u64);
    }
    let dt_cur = t_all.elapsed().as_secs_f64();
    lat_us.sort_unstable();
    let p50 = lat_us[lat_us.len() / 2] as f64 / 1000.0;
    let p95 = lat_us[(lat_us.len() * 95) / 100] as f64 / 1000.0;
    let p99 = lat_us[(lat_us.len() * 99) / 100] as f64 / 1000.0;
    let avg = (dt_cur * 1e6) / sampled_recs.len() as f64;
    println!(
        "  [ON-DISK v{}] dec_raw={:.1} MB/s (eff_stripped={:.1} MB/s) | per-mesh avg={:.2}us p50={:.2}us p95={:.2}us p99={:.2}us",
        hdr.version,
        (orig_raw_sum as f64 / 1048576.0) / dt_cur,
        (stripped_raw_sum as f64 / 1048576.0) / dt_cur,
        avg, p50, p95, p99
    );

    if !test_zstd_levels.is_empty() {
        let mut cctx = zstd_safe::CCtx::create();
        let proj_scale = (hdr.payload_len as f64 / 1073741824.0) / (orig_comp_sum as f64 / 1073741824.0);
        println!(
            "  {:<10} | {:>9} | {:>6} | {:>10} | {:>8} | {:>9} | {:>22}",
            "Codec", "Comp MiB", "Ratio", "Proj FileG", "Enc MB/s", "Dec+SwMBs", "avg / p50 / p95 / p99"
        );
        for &lvl in test_zstd_levels {
            let t_enc = std::time::Instant::now();
            let mut comps: Vec<(bool, Vec<u8>)> = Vec::with_capacity(sampled_stripped.len());
            let mut comp_tot = 0usize;
            for (raw, _, _) in &sampled_stripped {
                let bound = zstd_safe::compress_bound(raw.len());
                let mut dst = vec![0u8; bound];
                let clen = cctx.compress(&mut dst, raw, lvl).unwrap();
                if clen < raw.len() {
                    dst.truncate(clen);
                    comp_tot += clen;
                    comps.push((true, dst));
                } else {
                    comp_tot += raw.len();
                    comps.push((false, raw.clone()));
                }
            }
            let dt_enc = t_enc.elapsed().as_secs_f64();

            // Decode + runtime IB_SWAP derivation (3 warm iterations, take best/avg)
            let mut lat = Vec::with_capacity(sampled_stripped.len());
            let t_dec = std::time::Instant::now();
            for ((is_c, cbuf), (raw, vb_len, ib_len)) in comps.iter().zip(sampled_stripped.iter()) {
                let t0 = std::time::Instant::now();
                let ulen = raw.len();
                if raw_buf.len() < ulen {
                    raw_buf.resize(ulen, 0);
                }
                if *is_c {
                    let got = dctx.decompress(&mut raw_buf[..ulen], cbuf).unwrap();
                    assert_eq!(got, ulen);
                } else {
                    raw_buf[..ulen].copy_from_slice(cbuf);
                }
                if *ib_len > 0 {
                    if sw_buf.len() < *ib_len {
                        sw_buf.resize(*ib_len, 0);
                    }
                    for (s6, d6) in raw_buf[*vb_len..*vb_len + *ib_len]
                        .chunks_exact(6)
                        .zip(sw_buf[..*ib_len].chunks_exact_mut(6))
                    {
                        d6[0] = s6[4]; d6[1] = s6[5];
                        d6[2] = s6[2]; d6[3] = s6[3];
                        d6[4] = s6[0]; d6[5] = s6[1];
                    }
                }
                lat.push(t0.elapsed().as_nanos() as u64);
            }
            let dt_dec = t_dec.elapsed().as_secs_f64();
            lat.sort_unstable();
            let proj_gib = (comp_tot as f64 / 1073741824.0) * proj_scale + 0.152;
            println!(
                "  {:<10} | {:9.2} | {:5.1}% | {:9.2}G | {:8.1} | {:9.1} | {:5.1}/{:5.1}/{:5.1}/{:5.1}us",
                format!("zstd L{lvl}"),
                comp_tot as f64 / 1048576.0,
                (comp_tot as f64 * 100.0) / stripped_raw_sum as f64,
                proj_gib,
                (stripped_raw_sum as f64 / 1048576.0) / dt_enc,
                (stripped_raw_sum as f64 / 1048576.0) / dt_dec,
                (dt_dec * 1e6) / sampled_stripped.len() as f64,
                lat[lat.len() / 2] as f64 / 1000.0,
                lat[(lat.len() * 95) / 100] as f64 / 1000.0,
                lat[(lat.len() * 99) / 100] as f64 / 1000.0,
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod g6rg_v2_tests {
    use super::*;

    #[test]
    fn recompress_v1_to_v2_zstd_strips_swap_and_verifies_exact() {
        let dir = std::env::temp_dir().join(format!("gta6_g6rg_v2_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let v1_path = dir.join("test_v1.g6rg");
        let v2_path = dir.join("test_v2.g6rg");

        // Build a genuine v1 .g6rg with VB + IB_NORM + IB_SWAP compressed via zlib L1
        let mut sw = StreamSidecarWriter::create(&v1_path).unwrap();
        for g in 0..24u32 {
            let vtx = 32 + g * 11;
            let tris = 20 + g * 7;
            let idx = tris * 3;
            let vb_len = (vtx as usize) * 12;
            let ib_len = (idx as usize) * 2;
            let mut raw = vec![0u8; vb_len + ib_len * 2];
            for (k, b) in raw[..vb_len].iter_mut().enumerate() {
                *b = ((g as usize * 17 + k * 3) & 0xFF) as u8;
            }
            for t in 0..tris as usize {
                let i0 = ((t * 3) as u16).to_le_bytes();
                let i1 = ((t * 3 + 1) as u16).to_le_bytes();
                let i2 = ((t * 3 + 2) as u16).to_le_bytes();
                let no = vb_len + t * 6;
                let so = vb_len + ib_len + t * 6;
                raw[no..no + 2].copy_from_slice(&i0);
                raw[no + 2..no + 4].copy_from_slice(&i1);
                raw[no + 4..no + 6].copy_from_slice(&i2);
                raw[so..so + 2].copy_from_slice(&i2);
                raw[so + 2..so + 4].copy_from_slice(&i1);
                raw[so + 4..so + 6].copy_from_slice(&i0);
            }
            let mut flags = GEOM_FLAG_HAS_VB_FLOAT3 | GEOM_FLAG_HAS_IB_R16 | GEOM_FLAG_HAS_IB_SWAPPED_R16;
            let payload = match zlib_compress_if_smaller(&raw, 1).unwrap() {
                Some(c) => {
                    flags |= GEOM_FLAG_PAYLOAD_ZLIB;
                    c
                }
                None => raw.clone(),
            };
            sw.append_blob(
                format!("levels.rpf@{:#x}", 0x1000 + (g / 8) * 0x1000),
                g,
                CookedGeomBlob {
                    geom_sys_off: g * 0x50,
                    flags,
                    orig_pos_fmt: 16,
                    orig_idx_fmt: 53,
                    vertex_count: vtx,
                    index_count: idx,
                    uncomp_len: raw.len() as u32,
                    payload,
                },
            )
            .unwrap();
        }
        let (_v1_len, _, _) = sw.finish().unwrap();

        let summary = recompress_g6rg_file(&v1_path, &v2_path, GeomCodec::Zstd(15), true, 4, 24).unwrap();
        assert_eq!(summary.src_version, G6RG_VERSION);
        assert_eq!(summary.dst_version, G6RG_VERSION_V2);
        assert_eq!(summary.geoms, 24);
        assert_eq!(summary.stripped_swap_count, 24);
        assert_eq!(summary.verified_samples, 24);
        assert!(summary.bytes_out < summary.bytes_in);

        // Verify manifest roundtrip works on v2
        let tsv = dir.join("sigs.tsv");
        assert_eq!(build_geom_signature_manifest(&dir, &tsv).unwrap(), 2);
        verify_sidecar_against_manifest(&v1_path, &tsv).unwrap();
        verify_sidecar_against_manifest(&v2_path, &tsv).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
