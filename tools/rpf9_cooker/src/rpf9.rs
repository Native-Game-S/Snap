//! Complete RPF9 archive reader, decryptor, recursive multi-level RSC texture
//! cooker, and unencrypted PC-native RPF9 writer.

use crate::cook_geom::{
    AsyncSidecarWriter, CookGeomSummary, CookedGeomBlob, GeomAuditStats, GeomCodec,
    cook_rsc_geometries, extract_rpf_buffer_geoms, is_pure_sys_non_geom_rsc,
    scan_sys_seg_candidates,
};
use crate::cook_rsc::{CookRscStats, cook_rsc_segments_detected, detect_grc_textures};
use crate::tfit2::Tfit2Context;
use anyhow::{Context, Result, bail};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, mpsc};

pub const RPF9_MAGIC: &[u8; 4] = b"9FPR";
pub const TBL_ENC: u64 = 0x2860_30a3_58a7_89fb;
pub const TBL_FILES: u64 = 0x33f7_0dfa_f2c5_0989;
pub const TBL_RSC: u64 = 0xba18_0afb_232d_1b4b;
pub const TBL_CHUNKS: u64 = 0xe0c1_2d7a_5d48_84c5;

#[derive(Debug, Clone, Copy)]
pub struct TableInfo {
    pub col_idx: usize,
    pub count: u32,
    pub offset: u32, // relative to sec5
    pub stride: u32,
}

#[derive(Debug, Clone)]
pub struct Rpf9Toc {
    pub bytes: Vec<u8>, // full decrypted TOC [0..sz1]
    pub sz1: usize,
    pub sz2: usize,
    pub sec1: usize,
    pub sec4: usize,
    pub sec5: usize,
    pub num_entries: usize,
    pub idx_width: usize, // f2c: 1, 2, or 4 bytes per sec4 cell
    pub num_cols: usize,  // r10d - cnt_b
    pub tables: FxHashMap<u64, TableInfo>,
}

impl Rpf9Toc {
    /// Returns the row index in column `col_idx` for entry `entry_idx`, or `None` if sentinel.
    #[inline]
    pub fn cell(&self, entry_idx: usize, col_idx: usize) -> Option<usize> {
        let off = self.sec4 + (entry_idx * self.num_cols + col_idx) * self.idx_width;
        match self.idx_width {
            1 => {
                let v = self.bytes[off];
                (v != 0xFF).then_some(v as usize)
            }
            2 => {
                let v = u16::from_le_bytes(self.bytes[off..off + 2].try_into().unwrap());
                (v != 0xFFFF).then_some(v as usize)
            }
            4 => {
                let v = u32::from_le_bytes(self.bytes[off..off + 4].try_into().unwrap());
                (v != 0xFFFF_FFFF).then_some(v as usize)
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedChunk {
    pub uncomp_bytes: u32,
    pub comp_aligned: u32,
    pub comp_exact: u32,
    pub codec: u8, // 0 = raw, 3 = zlib
}

/// Exact replica of `game_scarlett_master.exe.bak` `0x0550db40`.
pub fn decode_chunk_entry(val: u64, cver: u8) -> Option<DecodedChunk> {
    match cver {
        2 => {
            let uncomp_bytes = ((val as u32) << 4) & 0x0FFF_FFF0;
            let comp_aligned = ((val >> 28) as u32) & 0x0FFF_FFF0;
            let pad_bytes = ((val >> 58) & 0xF) as u32;
            let codec = ((val >> 62) & 0x3) as u8;
            let comp_exact = comp_aligned.checked_sub(pad_bytes)?;
            Some(DecodedChunk {
                uncomp_bytes,
                comp_aligned,
                comp_exact,
                codec,
            })
        }
        3 => {
            let lo = val as u32;
            let comp_exact = 0x10000u32.checked_sub(lo >> 16)?;
            let pad_bytes = (lo >> 16) & 0xF;
            let comp_aligned = comp_exact + pad_bytes;
            let uncomp_bytes = 0x10000u32.checked_sub(lo & 0xFFFF)?;
            let codec = ((val >> 60) & 0x3) as u8;
            Some(DecodedChunk {
                uncomp_bytes,
                comp_aligned,
                comp_exact,
                codec,
            })
        }
        4 => {
            let uncomp_bytes = (val as u32) & 0x0FFF_FFFF;
            let comp_aligned = ((val >> 24) as u32) & 0x0FFF_FFF0;
            let pad_bytes = ((val >> 52) & 0xF) as u32;
            let codec = ((val >> 56) & 0x3) as u8;
            let comp_exact = comp_aligned.checked_sub(pad_bytes)?;
            Some(DecodedChunk {
                uncomp_bytes,
                comp_aligned,
                comp_exact,
                codec,
            })
        }
        _ => None,
    }
}

pub fn encode_chunk_entry_v2(uncomp_bytes: u32, comp_exact: u32, codec: u8) -> Result<(u64, u32)> {
    if uncomp_bytes % 16 != 0 || uncomp_bytes > 0x0FFF_FFF0 {
        bail!("chunk v2 uncomp_bytes {uncomp_bytes:#x} out of range");
    }
    let comp_aligned = (comp_exact + 15) & !15;
    if comp_aligned > 0x0FFF_FFF0 {
        bail!("chunk v2 comp_aligned {comp_aligned:#x} out of range");
    }
    let pad_bytes = comp_aligned - comp_exact;
    let val = ((uncomp_bytes >> 4) as u64)
        | (((comp_aligned >> 4) as u64) << 32)
        | ((pad_bytes as u64) << 58)
        | (((codec & 3) as u64) << 62);
    Ok((val, comp_aligned))
}

pub fn encode_chunk_entry_v3(uncomp_bytes: u32, comp_exact: u32, codec: u8) -> Result<(u64, u32)> {
    if uncomp_bytes == 0 || uncomp_bytes > 0x10000 {
        bail!("chunk v3 uncomp_bytes {uncomp_bytes:#x} out of range (1..=0x10000)");
    }
    if comp_exact == 0 || comp_exact > 0x10000 {
        bail!("chunk v3 comp_exact {comp_exact:#x} out of range (1..=0x10000)");
    }
    let lo_uncomp = (0x10000u32 - uncomp_bytes) & 0xFFFF;
    let lo_comp = (0x10000u32 - comp_exact) & 0xFFFF;
    let pad_bytes = lo_comp & 0xF;
    let comp_aligned = comp_exact + pad_bytes;
    let val = (lo_uncomp as u64) | ((lo_comp as u64) << 16) | (((codec & 3) as u64) << 60);
    Ok((val, comp_aligned))
}

pub fn encode_chunk_entry_v4(uncomp_bytes: u32, comp_exact: u32, codec: u8) -> Result<(u64, u32)> {
    if uncomp_bytes > 0x0FFF_FFFF {
        bail!("chunk v4 uncomp_bytes {uncomp_bytes:#x} out of range");
    }
    let comp_aligned = (comp_exact + 15) & !15;
    if comp_aligned > 0x0FFF_FFF0 {
        bail!("chunk v4 comp_aligned {comp_aligned:#x} out of range");
    }
    let pad_bytes = comp_aligned - comp_exact;
    let val = (uncomp_bytes as u64)
        | (((comp_aligned >> 4) as u64) << 28)
        | ((pad_bytes as u64) << 52)
        | (((codec & 3) as u64) << 56);
    Ok((val, comp_aligned))
}

pub fn parse_and_decrypt_toc(buf: &[u8], tfit: &Tfit2Context) -> Result<Rpf9Toc> {
    parse_toc_impl(buf, Some(tfit))
}

/// Parses an already-unencrypted PC-native RPF9 TOC (`enc != 0x09`) without requiring TFIT2 tables.
pub fn parse_unencrypted_toc(buf: &[u8]) -> Result<Rpf9Toc> {
    parse_toc_impl(buf, None)
}

fn parse_toc_impl(buf: &[u8], tfit: Option<&Tfit2Context>) -> Result<Rpf9Toc> {
    if buf.len() < 0x40 || &buf[0..4] != RPF9_MAGIC {
        bail!("not an RPF9 archive");
    }
    let sz1 = u32::from_le_bytes(buf[4..8].try_into()?) as usize;
    let sz2 = u32::from_le_bytes(buf[8..12].try_into()?) as usize;
    if sz1 > buf.len() || sz2 > sz1 || sz1 < 0x40 {
        bail!("invalid RPF9 TOC sizes sz1={sz1:#x} sz2={sz2:#x} buf={:#x}", buf.len());
    }

    let mut toc = buf[..sz1].to_vec();
    let r11b = (toc[0x2d] & 1) as usize;
    let r8d = u16::from_le_bytes(toc[0x1a..0x1c].try_into()?) as usize;
    let r9d = u32::from_le_bytes(toc[0x1c..0x20].try_into()?) as usize;
    let r10d = u16::from_le_bytes(toc[0x20..0x22].try_into()?) as usize;
    let cnt_b = u16::from_le_bytes(toc[0x22..0x24].try_into()?) as usize;
    let f24 = u32::from_le_bytes(toc[0x24..0x28].try_into()?) as usize;
    let f2c = toc[0x2c] as usize;
    let enc = toc[0x2e];
    let f30 = u32::from_le_bytes(toc[0x30..0x34].try_into()?) as usize;

    let sec1 = if r11b != 0 { (0x40 + 0xf) & !0xf } else { (0x40 + 3) & !3 };
    let align_mask = if r11b != 0 { !0xfusize } else { !7usize };
    let pad = r11b * 8 + 7;
    let sec2 = (sec1 + r8d * 8 + pad) & align_mask;
    let sec3 = (sec2 + r9d + pad) & align_mask;
    let sec4 = (sec3 + r10d * 24 + f2c - 1) & !(f2c - 1);
    let num_cols = r10d.saturating_sub(cnt_b);
    let sec5 = (sec4 + num_cols * f24 * f2c + 7) & !7;

    if enc == 0x09 {
        let tfit = tfit.context("RPF9 TOC is TFIT2-encrypted (enc=0x09) and requires --exe")?;
        let r1_len = (r8d * 8 + 0xf) & !0xf;
        let r2_len = r9d.checked_sub(f30).context("r9d < f30")?;
        let next_iv = tfit.cbc_decrypt_in_place(&mut toc[sec1..sec1 + r1_len], 0x1000_0001, tfit.iv4)?;
        let _ = tfit.cbc_decrypt_in_place(&mut toc[sec2..sec2 + r2_len], 0x1000_0001, next_iv)?;

        let mut tag1: Option<(u32, [u8; 16])> = None;
        for ti in 0..r8d {
            let tag = u32::from_le_bytes(toc[sec1 + ti * 8..sec1 + ti * 8 + 4].try_into()?);
            let toff = u32::from_le_bytes(toc[sec1 + ti * 8 + 4..sec1 + ti * 8 + 8].try_into()?) as usize;
            if (tag & 0xFFFF) == 1 {
                let alg = u32::from_le_bytes(toc[sec2 + toff..sec2 + toff + 4].try_into()?);
                let iv: [u8; 16] = toc[sec2 + toff + 6..sec2 + toff + 22].try_into()?;
                tag1 = Some((alg, iv));
                break;
            }
        }
        if let Some((alg, iv)) = tag1 {
            let s2_off = sec2 + r2_len;
            let _ = tfit.cbc_decrypt_in_place(&mut toc[s2_off..sz2], alg, iv)?;
            let _ = tfit.cbc_decrypt_in_place(&mut toc[sz2..sz1], alg, iv)?;
        }
    }

    let mut tables = FxHashMap::default();
    for i in 0..r10d {
        let to = sec3 + i * 24;
        let tid = u64::from_le_bytes(toc[to..to + 8].try_into()?);
        let count = u32::from_le_bytes(toc[to + 8..to + 12].try_into()?);
        let offset = u32::from_le_bytes(toc[to + 12..to + 16].try_into()?);
        let stride = u32::from_le_bytes(toc[to + 16..to + 20].try_into()?);
        tables.insert(
            tid,
            TableInfo {
                col_idx: i,
                count,
                offset,
                stride,
            },
        );
    }

    Ok(Rpf9Toc {
        bytes: toc,
        sz1,
        sz2,
        sec1,
        sec4,
        sec5,
        num_entries: f24,
        idx_width: f2c,
        num_cols,
        tables,
    })
}

/// Marks a decrypted TOC as permanently unencrypted PC-native.
pub fn mark_toc_unencrypted(toc: &mut Rpf9Toc) {
    toc.bytes[0x2e] = 0;
    let r8d = u16::from_le_bytes(toc.bytes[0x1a..0x1c].try_into().unwrap()) as usize;
    for ti in 0..r8d {
        let pos = toc.sec1 + ti * 8;
        let tag = u32::from_le_bytes(toc.bytes[pos..pos + 4].try_into().unwrap());
        if (tag & 0xFFFF) == 1 {
            toc.bytes[pos..pos + 4].copy_from_slice(&0u32.to_le_bytes());
        }
    }
}

/// Computes the FIPS 180-4 SHA-256 digest over the exact 4 TOC byte spans covered by
/// Rockstar's original RPF9 RSA-2048 signature (`0x028ce530 -> 0x00daed40 -> 0x01fb2380`):
/// 1. `toc[0x00 .. 0x10]`
/// 2. `toc[0x18 .. sig_off]` (`sig_off = sec2 + toff + 4` from `sec1` `tag == 6` / `tag == 2`)
/// 3. `toc[sig_off + 0x100 .. sz2]`
/// 4. `toc[sz2 .. sz1]` (when `sz1 > sz2`)
pub fn compute_rpf9_rsa_covered_sha256(toc: &[u8]) -> Result<[u8; 32]> {
    if toc.len() < 0x40 || &toc[0..4] != RPF9_MAGIC {
        bail!("invalid RPF9 magic in TOC");
    }
    let sz1 = u32::from_le_bytes(toc[4..8].try_into()?) as usize;
    let sz2 = u32::from_le_bytes(toc[8..12].try_into()?) as usize;
    if sz1 > toc.len() || sz2 > sz1 || sz2 < 0x40 {
        bail!("invalid RPF9 TOC sizes sz1={sz1:#x} sz2={sz2:#x} len={:#x}", toc.len());
    }
    let r11b = (toc[0x2d] & 1) as usize;
    let r8d = u16::from_le_bytes(toc[0x1a..0x1c].try_into()?) as usize;
    let r9d = u32::from_le_bytes(toc[0x1c..0x20].try_into()?) as usize;
    let sec1 = if r11b != 0 { (0x40 + 0xf) & !0xf } else { (0x40 + 3) & !3 };
    let align_mask = if r11b != 0 { !0xfusize } else { !7usize };
    let pad = r11b * 8 + 7;
    let sec2 = (sec1 + r8d * 8 + pad) & align_mask;

    // Match 0x028ce541 (`tag == 6` first) then 0x028ce55b (`tag == 2` fallback)
    let mut sig_off_opt: Option<usize> = None;
    for want_tag in [6u32, 2u32] {
        for ti in 0..r8d {
            let pos = sec1 + ti * 8;
            if pos + 8 > sz2 {
                bail!("sec1 out of bounds");
            }
            let tag = u32::from_le_bytes(toc[pos..pos + 4].try_into()?);
            let toff = u32::from_le_bytes(toc[pos + 4..pos + 8].try_into()?) as usize;
            if (tag & 0xFFFF) == want_tag {
                let entry_off = sec2 + toff;
                if want_tag == 6 {
                    let hash_mode = *toc.get(entry_off).context("tag 6 out of bounds")?;
                    anyhow::ensure!(
                        hash_mode == 1,
                        "unexpected RPF9 tag=6 hash_mode={hash_mode} (expected 1 = SHA-256)"
                    );
                }
                sig_off_opt = Some(entry_off + 4);
                break;
            }
        }
        if sig_off_opt.is_some() {
            break;
        }
    }

    let sig_off = sig_off_opt.context("RPF9 TOC missing RSA signature tag (6 or 2)")?;
    let sig_end = sig_off + 0x100;
    if sig_off < 0x18 || sig_end > sec2 + r9d || sig_end > sz2 {
        bail!(
            "RPF9 signature span [{sig_off:#x}..{sig_end:#x}] outside sec2/sz2 ({:#x}/{sz2:#x})",
            sec2 + r9d
        );
    }

    let mut hasher = crate::sha256::Sha256::new();
    hasher.update(&toc[0x00..0x10]);
    hasher.update(&toc[0x18..sig_off]);
    hasher.update(&toc[sig_end..sz2]);
    if sz1 > sz2 {
        hasher.update(&toc[sz2..sz1]);
    }
    Ok(hasher.finalize())
}

thread_local! {
    static TL_INFLATE: RefCell<zlib_rs::Inflate> = RefCell::new(zlib_rs::Inflate::new(true, 15));
    static TL_DEFLATE: RefCell<Option<(i32, zlib_rs::Deflate)>> = const { RefCell::new(None) };
    static TL_LIBDEFLATE: RefCell<Option<(i32, libdeflater::Compressor)>> = const { RefCell::new(None) };
    static TL_DEFLATE_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_tl_deflate<R>(level: i32, f: impl FnOnce(&mut zlib_rs::Deflate) -> R) -> R {
    TL_DEFLATE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let need_init = match slot.as_ref() {
            Some((lvl, _)) => *lvl != level,
            None => true,
        };
        if need_init {
            let config = zlib_rs::DeflateConfig {
                level,
                window_bits: 15,
                ..zlib_rs::DeflateConfig::new(level)
            };
            *slot = Some((level, zlib_rs::Deflate::new_with_config(config)));
        }
        let (_, def) = slot.as_mut().unwrap();
        def.reset();
        f(def)
    })
}

/// Decompresses a zlib stream directly into `dst`'s uninitialized spare capacity,
/// reusing the thread-local `zlib_rs::Inflate` state (zero state alloc, zero zero-fill, zero memcpy).
pub fn zlib_decompress_append(src: &[u8], expected_len: usize, dst: &mut Vec<u8>) -> Result<usize> {
    if expected_len == 0 && src.is_empty() {
        return Ok(0);
    }
    let old_len = dst.len();
    dst.reserve(expected_len);
    TL_INFLATE.with(|cell| {
        let mut inf = cell.borrow_mut();
        inf.reset(true);
        let spare = &mut dst.spare_capacity_mut()[..expected_len];
        let status = inf
            .decompress_uninit(src, spare, zlib_rs::InflateFlush::Finish)
            .map_err(|e| {
                anyhow::anyhow!(
                    "zlib inflate failed: {e:?} (src={}B, expected={}B)",
                    src.len(),
                    expected_len
                )
            })?;
        if status != zlib_rs::Status::StreamEnd {
            bail!(
                "zlib inflate incomplete: {status:?} (src={}B, expected={}B, out={}B)",
                src.len(),
                expected_len,
                inf.total_out()
            );
        }
        let got = inf.total_out() as usize;
        // SAFETY: `zlib_rs::Inflate::decompress_uninit` initialized `got` bytes in `spare[..got]`.
        unsafe {
            dst.set_len(old_len + got);
        }
        Ok(got)
    })
}

pub fn zlib_decompress_exact(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected_len);
    zlib_decompress_append(src, expected_len, &mut out)?;
    Ok(out)
}

/// Compresses `src` directly into `dst`'s uninitialized spare capacity as a standard RFC 1950
/// zlib stream. Levels `1..=9` use thread-local `zlib_rs::Deflate`; levels `10..=12` (Phase 3b
/// High-Deflate RPF9) use thread-local `libdeflater::Compressor` for optimal Huffman/LZ77 coding
/// while remaining 100% standard RFC 1950 zlib compatible with RAGE and `zlib-rs` decoders.
pub fn zlib_compress_append(src: &[u8], level: i32, dst: &mut Vec<u8>) -> Result<usize> {
    if level >= 10 {
        let clamped = level.clamp(10, 12);
        return TL_LIBDEFLATE.with(|cell| {
            let mut slot = cell.borrow_mut();
            let need_init = match slot.as_ref() {
                Some((lvl, _)) => *lvl != clamped,
                None => true,
            };
            if need_init {
                let comp_lvl = libdeflater::CompressionLvl::new(clamped)
                    .map_err(|e| anyhow::anyhow!("invalid libdeflater level {clamped}: {e:?}"))?;
                *slot = Some((clamped, libdeflater::Compressor::new(comp_lvl)));
            }
            let (_, comp) = slot.as_mut().unwrap();
            let bound = comp.zlib_compress_bound(src.len()).max(64);
            let old_len = dst.len();
            dst.resize(old_len + bound, 0);
            let got = comp
                .zlib_compress(src, &mut dst[old_len..])
                .map_err(|e| anyhow::anyhow!("libdeflater zlib_compress failed: {e:?}"))?;
            dst.truncate(old_len + got);
            Ok(got)
        });
    }
    let bound = zlib_rs::compress_bound(src.len()).max(64);
    let old_len = dst.len();
    dst.reserve(bound);
    with_tl_deflate(level, |def| {
        let status = def
            .compress_uninit(src, dst.spare_capacity_mut(), zlib_rs::DeflateFlush::Finish)
            .map_err(|e| anyhow::anyhow!("zlib deflate failed: {e:?}"))?;
        if status != zlib_rs::Status::StreamEnd {
            bail!("zlib deflate incomplete: {status:?}");
        }
        let got = def.total_out() as usize;
        // SAFETY: `zlib_rs::Deflate::compress_uninit` initialized `got` bytes in spare capacity.
        unsafe {
            dst.set_len(old_len + got);
        }
        Ok(got)
    })
}

pub fn zlib_compress(src: &[u8], level: i32) -> Result<Vec<u8>> {
    TL_DEFLATE_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.clear();
        zlib_compress_append(src, level, &mut scratch)?;
        Ok(scratch.to_vec())
    })
}

/// Compresses `src` using thread-local scratch and returns `Some(comp)` ONLY when
/// `comp.len() < src.len()`, avoiding heap allocation on incompressible inputs.
pub fn zlib_compress_if_smaller(src: &[u8], level: i32) -> Result<Option<Vec<u8>>> {
    TL_DEFLATE_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.clear();
        let got = zlib_compress_append(src, level, &mut scratch)?;
        if got < src.len() {
            Ok(Some(scratch.to_vec()))
        } else {
            Ok(None)
        }
    })
}

const MAX_RECHUNK_BYTES: usize = 0x20_0000;

/// Encodes `sys_seg` and `gfx_seg` into `TBL_CHUNKS` entries strictly respecting RAGE's
/// `0x04efcaa0` 4-block physical allocation boundaries:
/// - `sys_hi = sys_seg.len() & 0x7FFF_0000`
/// - `sys_lo = sys_seg.len() - sys_hi` (`sys_seg.len() & 0x0000_FFF0`)
/// - `gfx_hi = gfx_seg.len() & 0xFFFF_0000`
/// - `gfx_lo = gfx_seg.len() - gfx_hi` (`gfx_seg.len() & 0x0000_FFF0`)
///
/// RAGE's non-paged DirectStorage streamer (`0x028c9818..0x028c98d6` -> `0x028c99ab`)
/// advances to the next physical `NativeVmem` block only at chunk boundaries (`cmp block_size, rdi`)
/// and submits each chunk's full `uncomp_bytes` contiguously to the current block pointer.
/// Therefore no chunk may ever straddle `sys_hi`, `sys_seg.len()`, or `gfx_hi`, and all sub-chunks
/// inside `sys_hi` / `gfx_hi` are `64 KiB`-aligned (`MAX_RECHUNK_BYTES = 2 MiB`).
fn encode_rsc_blocks_into_chunks(
    sys_seg: &[u8],
    gfx_seg: &[u8],
    cver: u8,
    zlib_level: i32,
    out_payload: &mut Vec<u8>,
    out_chunks: &mut Vec<u64>,
) -> Result<()> {
    let mut encode_one = |seg: &[u8]| -> Result<()> {
        let comp_len = zlib_compress_append(seg, zlib_level, out_payload)?;
        let (entry, aligned_len) = if cver == 4 {
            encode_chunk_entry_v4(seg.len() as u32, comp_len as u32, 3)?
        } else {
            encode_chunk_entry_v2(seg.len() as u32, comp_len as u32, 3)?
        };
        let pad = aligned_len as usize - comp_len;
        if pad > 0 {
            out_payload.resize(out_payload.len() + pad, 0);
        }
        out_chunks.push(entry);
        Ok(())
    };

    let sys_hi = sys_seg.len() & 0x7FFF_0000;
    let gfx_hi = gfx_seg.len() & 0xFFFF_0000;
    let blocks: [&[u8]; 4] = [
        &sys_seg[..sys_hi],
        &sys_seg[sys_hi..],
        &gfx_seg[..gfx_hi],
        &gfx_seg[gfx_hi..],
    ];

    for blk in blocks {
        let mut pos = 0usize;
        while pos < blk.len() {
            let end = (pos + MAX_RECHUNK_BYTES).min(blk.len());
            encode_one(&blk[pos..end])?;
            pos = end;
        }
    }
    Ok(())
}

fn rsc_chunks_hit_all_4_blocks(sys_len: usize, gfx_len: usize, chunks: &[DecodedChunk]) -> bool {
    let mut required = [0usize; 4];
    let mut n_req = 0usize;
    let mut cur = 0usize;
    for blk in [
        sys_len & 0x7FFF_0000,
        sys_len & 0x0000_FFF0,
        gfx_len & 0xFFFF_0000,
        gfx_len & 0x0000_FFF0,
    ] {
        if blk > 0 {
            cur += blk;
            required[n_req] = cur;
            n_req += 1;
        }
    }
    let mut hit = 0usize;
    let mut acc = 0usize;
    for dc in chunks {
        acc += dc.uncomp_bytes as usize;
        if hit < n_req && acc == required[hit] {
            hit += 1;
        }
    }
    hit == n_req && acc == cur
}

fn sys_seg_has_pc_cooked_texture(sys_seg: &[u8]) -> bool {
    sys_seg_pc_cooked_texture_info(sys_seg, 0).0
}

/// Returns `(has_any_pc_cooked_tex, has_tex_straddling_gfx_hi)` using strict structural checks.
fn sys_seg_pc_cooked_texture_info(sys_seg: &[u8], gfx_hi: usize) -> (bool, bool) {
    if sys_seg.len() < 0x50 {
        return (false, false);
    }
    let mut any = false;
    let mut straddles = false;
    let mut o = 0usize;
    while o + 0x48 <= sys_seg.len() {
        let vtbl = u64::from_le_bytes(sys_seg[o..o + 8].try_into().unwrap());
        let ptr18 = u64::from_le_bytes(sys_seg[o + 0x18..o + 0x20].try_into().unwrap());
        let ptr20 = u64::from_le_bytes(sys_seg[o + 0x20..o + 0x28].try_into().unwrap());
        if vtbl == 0 && ptr20 == 0 && (ptr18 >> 28) == 6 && (ptr18 >> 32) == 0 {
            let count = u32::from_le_bytes(sys_seg[o + 8..o + 12].try_into().unwrap()) as usize;
            let bpe = u16::from_le_bytes(sys_seg[o + 12..o + 14].try_into().unwrap()) as usize;
            let rtype = u16::from_le_bytes(sys_seg[o + 14..o + 16].try_into().unwrap());
            let ptr28 = u64::from_le_bytes(sys_seg[o + 0x28..o + 0x30].try_into().unwrap());
            let ptr30 = u64::from_le_bytes(sys_seg[o + 0x30..o + 0x38].try_into().unwrap());
            let p28_ok = ptr28 == 0
                || ((ptr28 >> 28) == 5 && (ptr28 >> 32) == 0 && ((ptr28 & 0x0FFF_FFFF) as usize) < sys_seg.len());
            let p30_ok = ptr30 == 0
                || ((ptr30 >> 28) == 5 && (ptr30 >> 32) == 0 && ((ptr30 & 0x0FFF_FFFF) as usize) < sys_seg.len());
            let tile_mode = sys_seg[o + 0x40];
            let msaa = sys_seg[o + 0x41];
            let mips = sys_seg[o + 0x42];
            let flags_c = sys_seg[o + 0x44];
            if rtype == 8
                && p28_ok
                && p30_ok
                && count > 0
                && matches!(bpe, 1 | 2 | 4 | 8 | 16)
                && tile_mode == 0
                && msaa == 0
                && (1..=15).contains(&mips)
                && (flags_c & crate::cook_rsc::PC_COOKED_LINEAR_FLAG) != 0
            {
                any = true;
                if gfx_hi > 0 {
                    let goff = (ptr18 & 0x0FFF_FFFF) as usize;
                    let gbytes = count.saturating_mul(bpe);
                    if goff < gfx_hi && goff.saturating_add(gbytes) > gfx_hi {
                        straddles = true;
                    }
                }
                o += 0x70;
                continue;
            }
        }
        o += 8;
    }
    (any, straddles)
}

#[derive(Debug, Clone, Copy)]
pub struct FusedGeomConfig {
    pub codec: GeomCodec,
    pub include_swapped_ib: bool,
}

pub struct FusedGeomTarget<'a> {
    pub dst_g6rg: &'a Path,
    pub top_key: String,
    pub config: FusedGeomConfig,
}

#[derive(Debug, Default)]
pub struct FusedCookSummary {
    pub rpf: CookArchiveSummary,
    pub geom: Option<CookGeomSummary>,
}

/// Recursively cooks any RPF9 buffer in memory:
/// - Handles pure RSC archives, pure file archives, mixed `TBL_FILES + TBL_RSC` archives,
///   and arbitrary-depth nested `9FPR` archives using exact `sec4` row-major index mapping!
/// - Preserves any payload-encrypted archives verbatim (still decrypting TOC only if safe).
pub fn cook_nested_rpf_buffer(
    src: &[u8],
    tfit: &Tfit2Context,
    zlib_level: i32,
    stats: &mut CookRscStats,
) -> Result<(Vec<u8>, usize)> {
    cook_nested_rpf_buffer_ex(src, tfit, zlib_level, false, stats)
}

pub fn cook_nested_rpf_buffer_ex(
    src: &[u8],
    tfit: &Tfit2Context,
    zlib_level: i32,
    repack_cooked_only: bool,
    stats: &mut CookRscStats,
) -> Result<(Vec<u8>, usize)> {
    let mut dummy_geom = Vec::new();
    let mut dummy_gstats = GeomAuditStats::default();
    let (opt, mods) = cook_nested_rpf_buffer_fused(
        src,
        tfit,
        zlib_level,
        repack_cooked_only,
        None,
        "",
        1,
        stats,
        &mut dummy_geom,
        &mut dummy_gstats,
    )?;
    match opt {
        Some(v) => Ok((v, mods)),
        None => Ok((src.to_vec(), 0)),
    }
}

/// Same as `cook_nested_rpf_buffer_ex`, returning `None` when unmodified (zero clone/memcmp)
/// and optionally extracting DXR geometry sidecar blobs in the same single decompression pass.
#[allow(clippy::too_many_arguments)]
fn cook_nested_rpf_buffer_fused(
    src: &[u8],
    tfit: &Tfit2Context,
    zlib_level: i32,
    repack_cooked_only: bool,
    geom_cfg: Option<FusedGeomConfig>,
    rel_suffix: &str,
    inner_threads: usize,
    stats: &mut CookRscStats,
    geom_out: &mut Vec<(String, u32, CookedGeomBlob)>,
    geom_stats: &mut GeomAuditStats,
) -> Result<(Option<Vec<u8>>, usize)> {
    let mut toc = parse_and_decrypt_toc(src, tfit)?;
    mark_toc_unencrypted(&mut toc);

    let rsc_tbl = toc.tables.get(&TBL_RSC).copied();
    let files_tbl = toc.tables.get(&TBL_FILES).copied();
    let ch_tbl = toc.tables.get(&TBL_CHUNKS).copied();
    let enc_tbl = toc.tables.get(&TBL_ENC).copied();

    if rsc_tbl.is_none() && files_tbl.is_none() {
        if toc.bytes.as_slice() != &src[..toc.sz1] {
            let mut out = src.to_vec();
            out[..toc.sz1].copy_from_slice(&toc.bytes);
            return Ok((Some(out), 0));
        }
        return Ok((None, 0));
    }

    // Build per-row payload encryption flags from `sec4` (`TBL_ENC`) so mixed archives like
    // `data.rpf` (`TBL_FILES + TBL_RSC + TBL_ENC`) preserve encrypted entries verbatim while
    // recursively cooking all unencrypted nested `9FPR`s and `TBL_RSC` textures!
    let mut file_is_enc: Vec<bool> = files_tbl.map_or_else(Vec::new, |ft| vec![false; ft.count as usize]);
    let mut rsc_is_enc: Vec<bool> = rsc_tbl.map_or_else(Vec::new, |rt| vec![false; rt.count as usize]);
    if let Some(et) = enc_tbl {
        for e in 0..toc.num_entries {
            if toc.cell(e, et.col_idx).is_some() {
                if let Some(ft) = files_tbl
                    && let Some(fi) = toc.cell(e, ft.col_idx)
                    && fi < file_is_enc.len()
                {
                    file_is_enc[fi] = true;
                }
                if let Some(rt) = rsc_tbl
                    && let Some(ri) = toc.cell(e, rt.col_idx)
                    && ri < rsc_is_enc.len()
                {
                    rsc_is_enc[ri] = true;
                }
            }
        }
    }

    // Build exact rsc_row -> chunk_row and file_row -> chunk_row maps from sec4
    let mut file_to_chunk: Vec<Option<usize>> = if let Some(ft) = files_tbl {
        vec![None; ft.count as usize]
    } else {
        Vec::new()
    };
    if let (Some(ft), Some(ct)) = (files_tbl, ch_tbl) {
        for e in 0..toc.num_entries {
            if let (Some(fi), Some(ci)) = (toc.cell(e, ft.col_idx), toc.cell(e, ct.col_idx)) {
                if fi < file_to_chunk.len() && ci < ct.count as usize {
                    file_to_chunk[fi] = Some(ci);
                }
            }
        }
    }
    let mut rsc_to_chunk: Vec<Option<usize>> = if let Some(rt) = rsc_tbl {
        vec![None; rt.count as usize]
    } else {
        Vec::new()
    };
    let mut rsc_to_entries: Vec<Vec<(u32, usize)>> = if geom_cfg.is_some() {
        if let Some(rt) = rsc_tbl {
            vec![Vec::new(); rt.count as usize]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    if let (Some(rt), Some(ct)) = (rsc_tbl, ch_tbl) {
        for e in 0..toc.num_entries {
            if let (Some(ri), Some(ci)) = (toc.cell(e, rt.col_idx), toc.cell(e, ct.col_idx)) {
                if ri < rsc_to_chunk.len() && ci < ct.count as usize {
                    rsc_to_chunk[ri] = Some(ci);
                    if geom_cfg.is_some() && !rsc_is_enc[ri] {
                        rsc_to_entries[ri].push((e as u32, ci));
                    }
                }
            }
        }
    }

    enum PayloadItem {
        File {
            file_row: usize,
            chunk_row: Option<usize>,
            flags: u64,
            orig_off: usize,
            orig_len: usize,
            orig_q1: u64,
            orig_q2: u64,
            new_chunks: Vec<u64>,
            new_uncomp_q2: Option<u64>,
            replacement: Option<Vec<u8>>, // Some(...) if nested 9FPR or input_icons.gfx was cooked
        },
        Rsc {
            rsc_row: usize,
            chunk_row: Option<usize>,
            orig_off: usize,
            orig_ondisk16: usize,
            new_sys_word: u32,
            new_gfx_word: u32,
            new_chunks: Vec<u64>,
            replacement: Option<Vec<u8>>,
        },
    }

    let mut all_items: Vec<PayloadItem> = Vec::with_capacity(
        files_tbl.map_or(0, |f| f.count as usize) + rsc_tbl.map_or(0, |r| r.count as usize),
    );
    let mut any_modified = false;
    let mut need_toc_grow = false;
    let mut mod_count = 0usize;

    // 1. Inspect TBL_FILES entries (recurse into any nested 9FPR!)
    if let Some(ft) = files_tbl {
        for fi in 0..ft.count as usize {
            let fo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[fo + 8..fo + 16].try_into()?);
            let q2 = u64::from_le_bytes(toc.bytes[fo + 16..fo + 24].try_into()?);
            let flags = q0 >> 40;
            let orig_off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
            let orig_len = ((q1 * 16) as usize).min(src.len().saturating_sub(orig_off));

            let mut replacement = None;
            let mut new_chunks: Vec<u64> = Vec::new();
            let mut new_uncomp_q2: Option<u64> = None;
            let file_ci = file_to_chunk.get(fi).copied().flatten();
            if !file_is_enc[fi]
                && flags == 0
                && orig_len >= 0x40
                && &src[orig_off..orig_off + 4] == RPF9_MAGIC
            {
                let child_suffix = if geom_cfg.is_some() {
                    format!("{rel_suffix}@{orig_off:#x}")
                } else {
                    String::new()
                };
                let (cooked_opt, sub_mods) = cook_nested_rpf_buffer_fused(
                    &src[orig_off..orig_off + orig_len],
                    tfit,
                    zlib_level,
                    repack_cooked_only,
                    geom_cfg,
                    &child_suffix,
                    1,
                    stats,
                    geom_out,
                    geom_stats,
                )?;
                if let Some(cooked_sub) = cooked_opt {
                    any_modified = true;
                    mod_count += sub_mods;
                    replacement = Some(cooked_sub);
                }
            } else if !file_is_enc[fi]
                && !repack_cooked_only
                && orig_len > 0
                && orig_len < 512 * 1024
                && let (Some(ct), Some(ci)) = (ch_tbl, file_ci)
            {
                if let Some((rep_payload, rep_chunks, rep_uncomp_len, grew)) =
                    try_cook_chunked_file_pc_assets(
                        &toc,
                        ct,
                        ci,
                        src,
                        orig_off,
                        orig_len,
                        zlib_level,
                        true,
                        true,
                        true,
                    )?
                {
                    any_modified = true;
                    need_toc_grow |= grew;
                    mod_count += 1;
                    replacement = Some(rep_payload);
                    new_chunks = rep_chunks;
                    new_uncomp_q2 = Some(rep_uncomp_len);
                }
            }
            all_items.push(PayloadItem::File {
                file_row: fi,
                chunk_row: file_ci,
                flags,
                orig_off,
                orig_len,
                orig_q1: q1,
                orig_q2: q2,
                new_chunks,
                new_uncomp_q2,
                replacement,
            });
        }
    }

    // 2. Inspect TBL_RSC entries (parallelized across inner_threads when sub-RPF is large)
    if let Some(rt) = rsc_tbl {
        let rt_count = rt.count as usize;
        let geoms_before = geom_stats.geoms_need_sidecar;
        if geom_cfg.is_some() && ch_tbl.is_some() {
            geom_stats.nested_rpfs_total += 1;
        }

        let process_rsc_range = |range: std::ops::Range<usize>| -> Result<(
            Vec<PayloadItem>,
            bool,
            bool,
            usize,
            CookRscStats,
            Vec<(u32, CookedGeomBlob)>,
            GeomAuditStats,
        )> {
            let mut local_items = Vec::with_capacity(range.len());
            let mut local_mod = false;
            let mut local_grow = false;
            let mut local_mod_cnt = 0usize;
            let mut local_rsc_st = CookRscStats::default();
            let mut local_geoms: Vec<(u32, CookedGeomBlob)> = Vec::new();
            let mut local_gst = GeomAuditStats::default();
            let mut raw_stream: Vec<u8> = Vec::new();
            let mut chunks: Vec<DecodedChunk> = Vec::new();

            for ri in range {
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
                let ci_opt = rsc_to_chunk[ri];

                let mut item = PayloadItem::Rsc {
                    rsc_row: ri,
                    chunk_row: ci_opt,
                    orig_off: disk_start,
                    orig_ondisk16: ondisk16,
                    new_sys_word: sys_word,
                    new_gfx_word: gfx_word,
                    new_chunks: Vec::new(),
                    replacement: None,
                };

                let geom_entries = if geom_cfg.is_some() {
                    rsc_to_entries[ri].as_slice()
                } else {
                    &[]
                };
                if geom_cfg.is_some() && ch_tbl.is_some() {
                    local_gst.rsc_total += geom_entries.len();
                }

                let (Some(ct), Some(ci)) = (ch_tbl, ci_opt) else {
                    local_items.push(item);
                    continue;
                };
                if rsc_is_enc[ri] || disk_start + disk_len > src.len() {
                    local_items.push(item);
                    continue;
                }
                let skip_zero_gfx_geom = is_pure_sys_non_geom_rsc(rsc_ver, gfx_bytes_expected);
                if geom_cfg.is_some() && !geom_entries.is_empty() && skip_zero_gfx_geom {
                    local_gst.rsc_skipped_zero_gfx += geom_entries.len();
                    local_gst.bytes_skipped_zero_gfx +=
                        (sys_bytes_expected as u64) * (geom_entries.len() as u64);
                }
                if gfx_bytes_expected == 0 && (geom_cfg.is_none() || skip_zero_gfx_geom) {
                    local_items.push(item);
                    continue;
                }

                let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
                let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
                let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into()?) as usize;
                let c_unk = u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into()?);
                let cver = (c_unk >> 8) as u8;

                let allow_tex = gfx_bytes_expected > 0 && matches!(cver, 2 | 4);
                let allow_geom = geom_cfg.is_some()
                    && !geom_entries.is_empty()
                    && !skip_zero_gfx_geom
                    && sys_bytes_expected >= 0x190
                    && matches!(cver, 2 | 3 | 4);
                if n_ch == 0 || (!allow_tex && !allow_geom) {
                    local_items.push(item);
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
                    local_items.push(item);
                    continue;
                }
                let gfx_hi_cur = gfx_bytes_expected & 0xFFFF_0000;
                let gfx_lo_cur = gfx_bytes_expected & 0x0000_FFF0;
                let chunks_already_4blk =
                    rsc_chunks_hit_all_4_blocks(sys_bytes_expected, gfx_bytes_expected, &chunks);
                if !allow_geom
                    && repack_cooked_only
                    && chunks_already_4blk
                    && !(gfx_hi_cur > 0 && gfx_lo_cur > 0)
                {
                    local_items.push(item);
                    continue;
                }

                // Decompress System segment ONCE into reusable `raw_stream`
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
                    local_items.push(item);
                    continue;
                }

                let sys_slice = &raw_stream[..sys_bytes_expected];
                let mut need_pad_gfx_64k = false;
                let mut detected_tex = Vec::new();
                let mut want_tex_cook = false;
                if allow_tex {
                    if repack_cooked_only {
                        let has_two_gfx_blocks = gfx_hi_cur > 0 && gfx_lo_cur > 0;
                        let has_pc_tex = sys_seg_has_pc_cooked_texture(sys_slice);
                        if has_pc_tex && (!chunks_already_4blk || has_two_gfx_blocks) {
                            need_pad_gfx_64k = has_two_gfx_blocks;
                            want_tex_cook = true;
                        }
                    } else {
                        detected_tex = detect_grc_textures(sys_slice, gfx_bytes_expected);
                        want_tex_cook = !detected_tex.is_empty();
                    }
                }

                let geom_cands = if allow_geom {
                    scan_sys_seg_candidates(sys_slice, gfx_bytes_expected)
                } else {
                    Vec::new()
                };
                let want_geom_cook = !geom_cands.is_empty();

                if !want_tex_cook && !want_geom_cook {
                    local_items.push(item);
                    continue;
                }

                // Decompress Graphics segment chunks ONCE
                raw_stream.reserve(gfx_bytes_expected);
                while chunk_idx < n_ch {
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

                if !decomp_ok || raw_stream.len() < sys_bytes_expected + gfx_bytes_expected {
                    local_items.push(item);
                    continue;
                }

                // 2a. Extract geometry from ORIGINAL untouched Xbox `sys_seg` & `gfx_seg` BEFORE texture cooking!
                if want_geom_cook && let Some(gcfg) = geom_cfg {
                    let orig_sys = &raw_stream[..sys_bytes_expected];
                    let orig_gfx =
                        &raw_stream[sys_bytes_expected..sys_bytes_expected + gfx_bytes_expected];
                    for &(eidx, _) in geom_entries {
                        let blobs = cook_rsc_geometries(
                            rsc_ver,
                            &geom_cands,
                            orig_sys,
                            orig_gfx,
                            gcfg.codec,
                            gcfg.include_swapped_ib,
                            true,
                            &mut local_gst,
                        );
                        for b in blobs {
                            local_geoms.push((eidx, b));
                        }
                    }
                }

                if !want_tex_cook {
                    local_items.push(item);
                    continue;
                }

                // 2b. Cook Xbox textures to PC linear & re-encode 4-block chunks
                let mut sys_seg = raw_stream[..sys_bytes_expected].to_vec();
                let mut gfx_seg =
                    raw_stream[sys_bytes_expected..sys_bytes_expected + gfx_bytes_expected]
                        .to_vec();

                if repack_cooked_only {
                    if need_pad_gfx_64k {
                        let aligned_64k = (gfx_seg.len() + 0xFFFF) & !0xFFFF;
                        gfx_seg.resize(aligned_64k, 0);
                    }
                } else if !cook_rsc_segments_detected(
                    rsc_ver,
                    detected_tex,
                    &mut sys_seg,
                    &mut gfx_seg,
                    &mut local_rsc_st,
                ) {
                    local_items.push(item);
                    continue;
                }

                let mut payload = Vec::with_capacity(disk_len.max(64));
                payload.extend_from_slice(&src[disk_start..disk_start + 0x10]);
                let mut new_chunks = Vec::with_capacity(n_ch + 2);
                encode_rsc_blocks_into_chunks(
                    &sys_seg,
                    &gfx_seg,
                    cver,
                    zlib_level,
                    &mut payload,
                    &mut new_chunks,
                )?;

                if new_chunks.len() > n_ch {
                    local_grow = true;
                }

                let new_gfx_word = ((gfx_seg.len() as u32) & !0xF) | (gfx_word & 0xF);
                local_mod = true;
                local_mod_cnt += 1;
                if let PayloadItem::Rsc {
                    new_gfx_word: ng,
                    new_chunks: nc,
                    replacement: rep,
                    ..
                } = &mut item
                {
                    *ng = new_gfx_word;
                    *nc = new_chunks;
                    *rep = Some(payload);
                }
                local_items.push(item);
            }

            Ok((
                local_items,
                local_mod,
                local_grow,
                local_mod_cnt,
                local_rsc_st,
                local_geoms,
                local_gst,
            ))
        };

        let mut all_local_geoms: Vec<(u32, CookedGeomBlob)> = Vec::new();
        let eff_inner = inner_threads.max(1).min(rt_count.max(1));
        if eff_inner > 1 && rt_count >= 64 {
            let chunk_sz = rt_count.div_ceil(eff_inner);
            let parts: Vec<Result<_>> = std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(eff_inner);
                let mut start = 0usize;
                while start < rt_count {
                    let end = (start + chunk_sz).min(rt_count);
                    let f = &process_rsc_range;
                    handles.push(s.spawn(move || f(start..end)));
                    start = end;
                }
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for part in parts {
                let (items, lmod, lgrow, lcnt, lrst, lgeoms, lgst) = part?;
                all_items.extend(items);
                any_modified |= lmod;
                need_toc_grow |= lgrow;
                mod_count += lcnt;
                stats.textures_found += lrst.textures_found;
                stats.textures_cooked += lrst.textures_cooked;
                stats.textures_skipped_unsupported += lrst.textures_skipped_unsupported;
                stats.xbox_bytes_in += lrst.xbox_bytes_in;
                stats.pc_bytes_out += lrst.pc_bytes_out;
                geom_stats.merge(&lgst);
                all_local_geoms.extend(lgeoms);
            }
        } else {
            let (items, lmod, lgrow, lcnt, lrst, lgeoms, lgst) = process_rsc_range(0..rt_count)?;
            all_items.extend(items);
            any_modified |= lmod;
            need_toc_grow |= lgrow;
            mod_count += lcnt;
            stats.textures_found += lrst.textures_found;
            stats.textures_cooked += lrst.textures_cooked;
            stats.textures_skipped_unsupported += lrst.textures_skipped_unsupported;
            stats.xbox_bytes_in += lrst.xbox_bytes_in;
            stats.pc_bytes_out += lrst.pc_bytes_out;
            geom_stats.merge(&lgst);
            all_local_geoms = lgeoms;
        }

        if geom_cfg.is_some() && ch_tbl.is_some() {
            if !all_local_geoms.is_empty() {
                // Preserve exact `entry_idx` ascending order (matching standalone `cook_geom.rs`!)
                all_local_geoms.sort_by_key(|(eidx, _)| *eidx);
                for (eidx, blob) in all_local_geoms {
                    geom_out.push((rel_suffix.to_string(), eidx, blob));
                }
            }
            if geom_stats.geoms_need_sidecar > geoms_before {
                geom_stats.nested_rpfs_with_geoms += 1;
            }
        }
    }

    if !any_modified {
        return Ok((None, 0));
    }

    // Update chunk descriptors in TOC (growing sz2 if any resource exceeded its original n_ch)
    if let Some(ct) = ch_tbl {
        if need_toc_grow {
            let hash_tail = toc.bytes[toc.sz2..toc.sz1].to_vec();
            let mut new_body = toc.bytes[..toc.sz2].to_vec();
            for item in &all_items {
                let upd = match item {
                    PayloadItem::Rsc {
                        chunk_row: Some(ci),
                        new_chunks,
                        replacement: Some(_),
                        ..
                    }
                    | PayloadItem::File {
                        chunk_row: Some(ci),
                        new_chunks,
                        replacement: Some(_),
                        ..
                    } if !new_chunks.is_empty() => Some((*ci, new_chunks)),
                    _ => None,
                };
                if let Some((ci, new_chunks)) = upd {
                    let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
                    let orig_n_ch =
                        u16::from_le_bytes(new_body[co + 4..co + 6].try_into()?) as usize;
                    if new_chunks.len() <= orig_n_ch {
                        let c_rel = u32::from_le_bytes(new_body[co..co + 4].try_into()?) as usize;
                        new_body[co + 4..co + 6]
                            .copy_from_slice(&(new_chunks.len() as u16).to_le_bytes());
                        for (k, &val) in new_chunks.iter().enumerate() {
                            new_body[co + c_rel + k * 8..co + c_rel + (k + 1) * 8]
                                .copy_from_slice(&val.to_le_bytes());
                        }
                    } else {
                        let new_arr_pos = (new_body.len() + 7) & !7;
                        new_body.resize(new_arr_pos, 0);
                        for &val in new_chunks {
                            new_body.extend_from_slice(&val.to_le_bytes());
                        }
                        let new_rel = (new_arr_pos - co) as u32;
                        new_body[co..co + 4].copy_from_slice(&new_rel.to_le_bytes());
                        new_body[co + 4..co + 6]
                            .copy_from_slice(&(new_chunks.len() as u16).to_le_bytes());
                    }
                }
            }
            let new_sz2 = (new_body.len() + 15) & !15;
            new_body.resize(new_sz2, 0);
            let new_sz1 = new_sz2 + hash_tail.len();
            new_body.extend_from_slice(&hash_tail);
            new_body[4..8].copy_from_slice(&(new_sz1 as u32).to_le_bytes());
            new_body[8..12].copy_from_slice(&(new_sz2 as u32).to_le_bytes());
            toc.bytes = new_body;
            toc.sz1 = new_sz1;
            toc.sz2 = new_sz2;
        } else {
            for item in &all_items {
                let upd = match item {
                    PayloadItem::Rsc {
                        chunk_row: Some(ci),
                        new_chunks,
                        replacement: Some(_),
                        ..
                    }
                    | PayloadItem::File {
                        chunk_row: Some(ci),
                        new_chunks,
                        replacement: Some(_),
                        ..
                    } if !new_chunks.is_empty() => Some((*ci, new_chunks)),
                    _ => None,
                };
                if let Some((ci, new_chunks)) = upd {
                    let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
                    let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
                    toc.bytes[co + 4..co + 6]
                        .copy_from_slice(&(new_chunks.len() as u16).to_le_bytes());
                    for (k, &val) in new_chunks.iter().enumerate() {
                        toc.bytes[co + c_rel + k * 8..co + c_rel + (k + 1) * 8]
                            .copy_from_slice(&val.to_le_bytes());
                    }
                }
            }
        }
    }

    // Re-emit all payload items sequentially (4 KiB aligned) and patch BOTH TBL_FILES and TBL_RSC!
    let mut out = Vec::with_capacity(src.len());
    out.extend_from_slice(&toc.bytes);

    for item in &all_items {
        let new_off = (out.len() + 0xFFF) & !0xFFF;
        out.resize(new_off, 0);
        match item {
            PayloadItem::File {
                file_row,
                flags,
                orig_off,
                orig_len,
                orig_q1,
                orig_q2,
                new_uncomp_q2,
                replacement,
                ..
            } => {
                let (new_q1, new_q2) = if let Some(rep) = replacement {
                    out.extend_from_slice(rep);
                    (
                        (rep.len() as u64) / 16,
                        new_uncomp_q2.unwrap_or(rep.len() as u64),
                    )
                } else {
                    out.extend_from_slice(&src[*orig_off..*orig_off + *orig_len]);
                    (*orig_q1, *orig_q2)
                };
                let ft = files_tbl.unwrap();
                let fo = toc.sec5 + ft.offset as usize + *file_row * ft.stride as usize;
                let new_q0 = (*flags << 40) | (((new_off / 16) as u64) & 0x00FF_FFFF_FFFF);
                out[fo..fo + 8].copy_from_slice(&new_q0.to_le_bytes());
                out[fo + 8..fo + 16].copy_from_slice(&new_q1.to_le_bytes());
                out[fo + 16..fo + 24].copy_from_slice(&new_q2.to_le_bytes());
            }
            PayloadItem::Rsc {
                rsc_row,
                orig_off,
                orig_ondisk16,
                new_sys_word,
                new_gfx_word,
                replacement,
                ..
            } => {
                let new_ondisk16 = if let Some(rep) = replacement {
                    out.extend_from_slice(rep);
                    (rep.len() / 16) as u32
                } else {
                    let end = (*orig_off + *orig_ondisk16 * 16).min(src.len());
                    out.extend_from_slice(&src[*orig_off..end]);
                    *orig_ondisk16 as u32
                };
                let rt = rsc_tbl.unwrap();
                let ro = toc.sec5 + rt.offset as usize + *rsc_row * rt.stride as usize;
                out[ro..ro + 4].copy_from_slice(&new_sys_word.to_le_bytes());
                out[ro + 4..ro + 8].copy_from_slice(&new_gfx_word.to_le_bytes());
                out[ro + 8..ro + 12].copy_from_slice(&new_ondisk16.to_le_bytes());
                out[ro + 12..ro + 16].copy_from_slice(&((new_off / 16) as u32).to_le_bytes());
            }
        }
    }

    let final_len = (out.len() + 15) & !15;
    out.resize(final_len, 0);
    Ok((Some(out), mod_count))
}

#[derive(Debug, Default)]
pub struct CookArchiveSummary {
    pub nested_rpfs_total: usize,
    pub nested_rpfs_modified: usize,
    pub resources_modified: usize,
    pub raw_files_copied: usize,
    pub rsc_stats: CookRscStats,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// Cooks an entire top-level RPF9 archive streaming in bounded RAM with 3-stage pipeline.
pub fn cook_top_level_rpf(
    src_path: &Path,
    dst_path: &Path,
    tfit: &Tfit2Context,
    zlib_level: i32,
    threads: usize,
) -> Result<CookArchiveSummary> {
    cook_top_level_rpf_ex(src_path, dst_path, tfit, zlib_level, threads, false)
}

pub fn cook_top_level_rpf_ex(
    src_path: &Path,
    dst_path: &Path,
    tfit: &Tfit2Context,
    zlib_level: i32,
    threads: usize,
    repack_cooked_only: bool,
) -> Result<CookArchiveSummary> {
    let fused = cook_top_level_rpf_fused(
        src_path,
        dst_path,
        None,
        tfit,
        zlib_level,
        threads,
        repack_cooked_only,
    )?;
    Ok(fused.rpf)
}

/// Streaming 3-stage top-level RPF9 cooker (Reader -> persistent Worker Pool -> 16 MiB BufWriter)
/// with optional single-pass fused DXR geometry sidecar (`.g6rg`) generation.
pub fn cook_top_level_rpf_fused(
    src_path: &Path,
    dst_path: &Path,
    geom_target: Option<FusedGeomTarget<'_>>,
    tfit: &Tfit2Context,
    zlib_level: i32,
    threads: usize,
    repack_cooked_only: bool,
) -> Result<FusedCookSummary> {
    if src_path == dst_path || dst_path.exists() {
        bail!(
            "refusing to overwrite existing destination {} in-place (protects NTFS hardlinks to read-only originals; cook to a brand-new .pc_tmp file, unlink destination, then rename)",
            dst_path.display()
        );
    }
    let mut src_file = File::open(src_path)
        .with_context(|| format!("opening {}", src_path.display()))?;
    let src_len = src_file.metadata()?.len();

    let mut hdr = [0u8; 0x40];
    src_file.read_exact(&mut hdr)?;
    if &hdr[0..4] != RPF9_MAGIC {
        bail!("{} is not an RPF9 archive", src_path.display());
    }
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    src_file.seek(SeekFrom::Start(0))?;
    let mut toc_raw = vec![0u8; sz1];
    src_file.read_exact(&mut toc_raw)?;

    let mut toc = parse_and_decrypt_toc(&toc_raw, tfit)?;
    mark_toc_unencrypted(&mut toc);

    let mut summary = CookArchiveSummary {
        bytes_in: src_len,
        ..Default::default()
    };

    // Case A: Top-level archive directly has RSCs or no FILES table (e.g. `data.rpf`)
    if toc.tables.get(&TBL_FILES).is_none() || toc.tables.contains_key(&TBL_RSC) {
        println!("@@PROGRESS step=rpf done=0 total=1");
        let _ = std::io::stdout().flush();
        let mut all = Vec::with_capacity(src_len as usize);
        src_file.seek(SeekFrom::Start(0))?;
        src_file.read_to_end(&mut all)?;
        let mut dummy_geom = Vec::new();
        let mut dummy_gstats = GeomAuditStats::default();
        let (cooked_opt, mods) = cook_nested_rpf_buffer_fused(
            &all,
            tfit,
            zlib_level,
            repack_cooked_only,
            None,
            "",
            threads.max(1),
            &mut summary.rsc_stats,
            &mut dummy_geom,
            &mut dummy_gstats,
        )?;
        let mut cooked = cooked_opt.unwrap_or_else(|| all.clone());
        if mods == 0 && cooked.len() >= toc.sz1 {
            cooked[..toc.sz1].copy_from_slice(&toc.bytes);
        }
        summary.resources_modified = mods;
        summary.bytes_out = cooked.len() as u64;
        if let Some(parent) = dst_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(dst_path, &cooked)?;

        let geom_summary = if let Some(gt) = geom_target {
            crate::sha256::verify_self_test();
            let top_key = gt.top_key.trim().replace('\\', "/").to_ascii_lowercase();
            let cooked_toc = parse_and_decrypt_toc(&cooked, tfit).ok();
            let mut gsum = CookGeomSummary {
                bytes_in: src_len,
                ..Default::default()
            };
            let mut out_entries = Vec::new();
            extract_rpf_buffer_geoms(
                &all,
                cooked_toc.as_ref(),
                &top_key,
                tfit,
                gt.config.codec,
                gt.config.include_swapped_ib,
                true,
                None,
                &mut out_entries,
                &mut gsum.audit,
            )?;
            let mut sw = AsyncSidecarWriter::create(gt.dst_g6rg)?;
            for (_, _, b) in &out_entries {
                gsum.raw_sidecar_bytes += b.uncomp_len as u64;
            }
            if !out_entries.is_empty() {
                sw.send_batch(out_entries)?;
            }
            let (total_len, n_arch, n_geoms) = sw.finish()?;
            gsum.sidecar_bytes_out = total_len;
            gsum.archives_recorded = n_arch;
            gsum.geoms_written = n_geoms;
            Some(gsum)
        } else {
            None
        };

        println!("@@PROGRESS step=rpf done=1 total=1");
        let _ = std::io::stdout().flush();
        return Ok(FusedCookSummary {
            rpf: summary,
            geom: geom_summary,
        });
    }

    // Case B: Top-level container of sub-RPFs (`levels.rpf`, `story000.rpf`, `textures.rpf`, etc.)
    let files_tbl = toc.tables.get(&TBL_FILES).copied().unwrap();
    let n_files = files_tbl.count as usize;
    let mut top_file_is_enc = vec![false; n_files];
    if let Some(et) = toc.tables.get(&TBL_ENC).copied() {
        for e in 0..toc.num_entries {
            if toc.cell(e, et.col_idx).is_some()
                && let Some(fi) = toc.cell(e, files_tbl.col_idx)
                && fi < n_files
            {
                top_file_is_enc[fi] = true;
            }
        }
    }

    #[derive(Clone, Copy)]
    struct FileEntry {
        idx: usize,
        flags: u64,
        orig_off: u64,
        orig_q1: u64,
        orig_q2: u64,
        disk_len: u64,
    }

    let mut entries = Vec::with_capacity(n_files);
    for i in 0..n_files {
        let eo = toc.sec5 + files_tbl.offset as usize + i * files_tbl.stride as usize;
        let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
        let q2 = u64::from_le_bytes(toc.bytes[eo + 16..eo + 24].try_into()?);
        let orig_off = (q0 & 0x00FF_FFFF_FFFF) * 16;
        let flags = q0 >> 40;
        let disk_len = q1 * 16;
        entries.push(FileEntry {
            idx: i,
            flags,
            orig_off,
            orig_q1: q1,
            orig_q2: q2,
            disk_len,
        });
    }

    if let Some(parent) = dst_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let dst_raw_file = File::create(dst_path)
        .with_context(|| format!("creating {}", dst_path.display()))?;
    let mut dst_writer = BufWriter::with_capacity(16 * 1024 * 1024, dst_raw_file);
    dst_writer.write_all(&toc.bytes)?;
    let mut out_cursor = toc.bytes.len() as u64;

    let (geom_cfg, geom_top_key, mut geom_writer_opt, mut geom_summary_opt) =
        if let Some(gt) = geom_target {
            crate::sha256::verify_self_test();
            let tk = gt.top_key.trim().replace('\\', "/").to_ascii_lowercase();
            let sw = AsyncSidecarWriter::create(gt.dst_g6rg)?;
            let gs = CookGeomSummary {
                bytes_in: src_len,
                ..Default::default()
            };
            (Some(gt.config), tk, Some(sw), Some(gs))
        } else {
            (None, String::new(), None, None)
        };

    let n_workers = threads.max(1);
    let total_entries = entries.len().max(1);
    println!("@@PROGRESS step=rpf done=0 total={total_entries}");
    let _ = std::io::stdout().flush();

    // Deadlock-free bounded byte budget covering all in-flight entries (Reader -> Workers -> Reorder -> Writer)
    const MAX_INFLIGHT_BYTES: u64 = 1536 * 1024 * 1024;
    let budget = Arc::new((Mutex::new(0u64), Condvar::new()));

    struct CookedEntry {
        e: FileEntry,
        buf: Vec<u8>,
        budget_charge: u64,
        is_nested: bool,
        mods: usize,
        st: CookRscStats,
        geom_blobs: Vec<(String, u32, CookedGeomBlob)>,
        geom_st: GeomAuditStats,
    }

    let (job_tx, job_rx) = mpsc::sync_channel::<Result<(usize, FileEntry, Vec<u8>, bool, u64)>>(n_workers * 2);
    let job_rx = Arc::new(Mutex::new(job_rx));
    let reorder: Arc<(Mutex<(BTreeMap<usize, Result<CookedEntry>>, bool)>, Condvar)> =
        Arc::new((Mutex::new((BTreeMap::new(), false)), Condvar::new()));

    let pipeline_res: Result<()> = std::thread::scope(|scope| {
        // Stage 1: Sequential Reader thread
        let reader_budget = Arc::clone(&budget);
        let reader_reorder = Arc::clone(&reorder);
        let entries_ref = &entries;
        let enc_ref = &top_file_is_enc;
        let reader_handle = scope.spawn(move || {
            for (seq, &e) in entries_ref.iter().enumerate() {
                // Check early abort
                if reader_reorder.0.lock().unwrap().1 {
                    break;
                }
                let read_len = e.disk_len.min(src_len.saturating_sub(e.orig_off)) as usize;
                let charge = (read_len as u64).max(4096);
                {
                    let (lk, cv) = &*reader_budget;
                    let mut inflight = lk.lock().unwrap();
                    while *inflight > 0 && *inflight + charge > MAX_INFLIGHT_BYTES {
                        if reader_reorder.0.lock().unwrap().1 {
                            return;
                        }
                        inflight = cv.wait(inflight).unwrap();
                    }
                    *inflight += charge;
                }
                let mut buf = vec![0u8; read_len];
                let read_res = src_file
                    .seek(SeekFrom::Start(e.orig_off))
                    .and_then(|_| src_file.read_exact(&mut buf));
                match read_res {
                    Ok(()) => {
                        let is_nested = !enc_ref[e.idx]
                            && e.flags == 0
                            && buf.len() >= 0x40
                            && &buf[0..4] == RPF9_MAGIC;
                        if job_tx.send(Ok((seq, e, buf, is_nested, charge))).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = job_tx.send(Err(anyhow::anyhow!(
                            "reading entry {} off={:#x} len={read_len}: {err}",
                            e.idx,
                            e.orig_off
                        )));
                        break;
                    }
                }
            }
            drop(job_tx);
        });

        // Stage 2: Persistent Worker Pool
        let mut worker_handles = Vec::with_capacity(n_workers);
        for _ in 0..n_workers {
            let rx = Arc::clone(&job_rx);
            let ro = Arc::clone(&reorder);
            worker_handles.push(scope.spawn(move || {
                loop {
                    let msg = {
                        let guard = rx.lock().unwrap();
                        guard.recv()
                    };
                    let Ok(item) = msg else { break };
                    if ro.0.lock().unwrap().1 {
                        break;
                    }
                    let (seq, cooked_res) = match item {
                        Ok((seq, e, buf, is_nested, charge)) => {
                            let res = (|| -> Result<CookedEntry> {
                                let mut st = CookRscStats::default();
                                let mut geom_blobs = Vec::new();
                                let mut geom_st = GeomAuditStats::default();
                                if is_nested {
                                    let inner_t = if buf.len() >= 96 * 1024 * 1024 && n_workers >= 4 {
                                        4.min(n_workers)
                                    } else {
                                        1
                                    };
                                    let (cooked_opt, mods) = cook_nested_rpf_buffer_fused(
                                        &buf,
                                        tfit,
                                        zlib_level,
                                        repack_cooked_only,
                                        geom_cfg,
                                        "",
                                        inner_t,
                                        &mut st,
                                        &mut geom_blobs,
                                        &mut geom_st,
                                    )?;
                                    let out_buf = cooked_opt.unwrap_or(buf);
                                    Ok(CookedEntry {
                                        e,
                                        buf: out_buf,
                                        budget_charge: charge,
                                        is_nested: true,
                                        mods,
                                        st,
                                        geom_blobs,
                                        geom_st,
                                    })
                                } else {
                                    Ok(CookedEntry {
                                        e,
                                        buf,
                                        budget_charge: charge,
                                        is_nested: false,
                                        mods: 0,
                                        st,
                                        geom_blobs,
                                        geom_st,
                                    })
                                }
                            })();
                            (seq, res)
                        }
                        Err(err) => {
                            let (lk, cv) = &*ro;
                            let mut g = lk.lock().unwrap();
                            g.1 = true;
                            g.0.insert(usize::MAX, Err(err));
                            cv.notify_all();
                            break;
                        }
                    };
                    let (lk, cv) = &*ro;
                    let mut g = lk.lock().unwrap();
                    let failed = cooked_res.is_err();
                    g.0.insert(seq, cooked_res);
                    if failed {
                        g.1 = true;
                    }
                    cv.notify_all();
                }
            }));
        }

        // Stage 3: Ordered Writer (main thread)
        let zeros_4k = [0u8; 4096];
        let mut next_seq = 0usize;
        let mut last_report = 0usize;
        let mut write_err: Option<anyhow::Error> = None;

        while next_seq < entries.len() {
            let cooked_res = {
                let (lk, cv) = &*reorder;
                let mut g = lk.lock().unwrap();
                loop {
                    if let Some(item) = g.0.remove(&next_seq) {
                        break item;
                    }
                    if let Some(err_item) = g.0.remove(&usize::MAX) {
                        break err_item;
                    }
                    g = cv.wait(g).unwrap();
                }
            };

            let cooked = match cooked_res {
                Ok(c) => c,
                Err(err) => {
                    write_err = Some(err);
                    reorder.0.lock().unwrap().1 = true;
                    budget.1.notify_all();
                    break;
                }
            };

            let write_step = (|| -> Result<()> {
                let aligned = (out_cursor + 0xFFF) & !0xFFF;
                if aligned > out_cursor {
                    let pad = (aligned - out_cursor) as usize;
                    dst_writer.write_all(&zeros_4k[..pad])?;
                    out_cursor = aligned;
                }
                let runtime_off = out_cursor;
                let new_off16 = runtime_off / 16;
                dst_writer.write_all(&cooked.buf)?;
                out_cursor += cooked.buf.len() as u64;

                let (new_q1, new_q2) = if cooked.is_nested {
                    summary.nested_rpfs_total += 1;
                    if cooked.mods > 0 {
                        summary.nested_rpfs_modified += 1;
                    }
                    summary.resources_modified += cooked.mods;
                    summary.rsc_stats.textures_found += cooked.st.textures_found;
                    summary.rsc_stats.textures_cooked += cooked.st.textures_cooked;
                    summary.rsc_stats.textures_skipped_unsupported +=
                        cooked.st.textures_skipped_unsupported;
                    summary.rsc_stats.xbox_bytes_in += cooked.st.xbox_bytes_in;
                    summary.rsc_stats.pc_bytes_out += cooked.st.pc_bytes_out;
                    ((cooked.buf.len() as u64) / 16, cooked.buf.len() as u64)
                } else {
                    summary.raw_files_copied += 1;
                    (cooked.e.orig_q1, cooked.e.orig_q2)
                };

                let new_q0 = (cooked.e.flags << 40) | (new_off16 & 0x00FF_FFFF_FFFF);
                let eo = toc.sec5
                    + files_tbl.offset as usize
                    + cooked.e.idx * files_tbl.stride as usize;
                toc.bytes[eo..eo + 8].copy_from_slice(&new_q0.to_le_bytes());
                toc.bytes[eo + 8..eo + 16].copy_from_slice(&new_q1.to_le_bytes());
                toc.bytes[eo + 16..eo + 24].copy_from_slice(&new_q2.to_le_bytes());

                // Forward fused geometry blobs with exact resolved `top_key@runtime_off`!
                if let (Some(gsum), Some(gw)) =
                    (geom_summary_opt.as_mut(), geom_writer_opt.as_mut())
                {
                    gsum.audit.merge(&cooked.geom_st);
                    if !cooked.geom_blobs.is_empty() {
                        let base_key = format!("{geom_top_key}@{runtime_off:#x}");
                        let mut resolved = Vec::with_capacity(cooked.geom_blobs.len());
                        for (suffix, eidx, blob) in cooked.geom_blobs {
                            gsum.raw_sidecar_bytes += blob.uncomp_len as u64;
                            let full_key = if suffix.is_empty() {
                                base_key.clone()
                            } else {
                                format!("{base_key}{suffix}")
                            };
                            resolved.push((full_key, eidx, blob));
                        }
                        gw.send_batch(resolved)?;
                    }
                }
                Ok(())
            })();

            // Drop cooked buffer and release byte budget BEFORE moving to next entry
            let charge = cooked.budget_charge;
            drop(cooked.buf);
            {
                let (lk, cv) = &*budget;
                let mut inflight = lk.lock().unwrap();
                *inflight = inflight.saturating_sub(charge);
                cv.notify_all();
            }

            if let Err(err) = write_step {
                write_err = Some(err);
                reorder.0.lock().unwrap().1 = true;
                budget.1.notify_all();
                break;
            }

            next_seq += 1;
            if next_seq - last_report >= 8 || next_seq == entries.len() {
                last_report = next_seq;
                println!("@@PROGRESS step=rpf done={next_seq} total={total_entries}");
                let _ = std::io::stdout().flush();
            }
        }

        // Wait for reader and workers to exit cleanly
        budget.1.notify_all();
        let _ = reader_handle.join();
        for h in worker_handles {
            let _ = h.join();
        }
        if let Some(err) = write_err {
            return Err(err);
        }
        Ok(())
    });

    pipeline_res?;

    dst_writer.flush()?;
    let mut dst_file = dst_writer.into_inner()?;
    dst_file.seek(SeekFrom::Start(0))?;
    dst_file.write_all(&toc.bytes)?;
    dst_file.flush()?;
    println!("@@PROGRESS step=rpf done={total_entries} total={total_entries}");
    let _ = std::io::stdout().flush();
    summary.bytes_out = out_cursor;

    if let (Some(gw), Some(gsum)) = (geom_writer_opt, geom_summary_opt.as_mut()) {
        let (total_len, n_arch, n_geoms) = gw.finish()?;
        gsum.sidecar_bytes_out = total_len;
        gsum.archives_recorded = n_arch;
        gsum.geoms_written = n_geoms;
    }

    Ok(FusedCookSummary {
        rpf: summary,
        geom: geom_summary_opt,
    })
}

/// Re-chunks an uncompressed buffer into RPF9 `cver == 3` 64 KiB chunks.
fn rechunk_cver3_payload(
    cooked: &[u8],
    orig_n_ch: usize,
    zlib_level: i32,
) -> Result<(Vec<u8>, Vec<u64>, u64, bool)> {
    let mut payload = Vec::with_capacity(cooked.len());
    let mut new_chunks = Vec::with_capacity(cooked.len().div_ceil(0x10000));
    let mut pos = 0usize;
    while pos < cooked.len() {
        let end = (pos + 0x10000).min(cooked.len());
        let seg = &cooked[pos..end];
        let start_len = payload.len();
        let comp_len = zlib_compress_append(seg, zlib_level.max(1), &mut payload)?;
        let (entry, aligned_len, actual_written) =
            if comp_len > 0 && comp_len <= 0x10000 && comp_len < seg.len() {
                let (e, al) = encode_chunk_entry_v3(seg.len() as u32, comp_len as u32, 3)?;
                (e, al as usize, comp_len)
            } else {
                payload.truncate(start_len);
                payload.extend_from_slice(seg);
                let (e, al) = encode_chunk_entry_v3(seg.len() as u32, seg.len() as u32, 0)?;
                (e, al as usize, seg.len())
            };
        let pad = aligned_len - actual_written;
        if pad > 0 {
            payload.resize(payload.len() + pad, 0);
        }
        new_chunks.push(entry);
        pos = end;
    }
    let aligned_total = (payload.len() + 15) & !15;
    payload.resize(aligned_total, 0);
    let grew = new_chunks.len() > orig_n_ch;
    Ok((payload, new_chunks, cooked.len() as u64, grew))
}

/// Offline PC path cooker for `dlclist.xml` (`<SMandatoryPacksData>`):
/// rewrites legacy Xbox drive-rooted `<Path>G:/...</Path>` or `<Path>G:\...</Path>`
/// entries into portable native PC `%ROOT%...` paths (resolved natively by RAGE's
/// `0x0555cb80` macro expander using `g_RootPath` registered via `0x05ba5810`).
/// Returns `Some(rewritten_utf8_bytes)` iff at least one `<Path>` tag was rewritten.
pub fn cook_dlclist_xbox_paths(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 32
        || !raw
            .windows(b"SMandatoryPacksData".len())
            .any(|w| w == b"SMandatoryPacksData")
    {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    let mut out = String::with_capacity(text.len() + 32);
    let mut cursor = 0usize;
    let mut changed = false;

    while let Some(rel_open) = text[cursor..].find("<Path>") {
        let open_end = cursor + rel_open + "<Path>".len();
        out.push_str(&text[cursor..open_end]);
        let Some(rel_close) = text[open_end..].find("</Path>") else {
            out.push_str(&text[open_end..]);
            cursor = text.len();
            break;
        };
        let close_start = open_end + rel_close;
        let inner = &text[open_end..close_start];
        let trimmed = inner.trim();
        let bytes = trimmed.as_bytes();
        let is_xbox_g_root = bytes.len() >= 3
            && (bytes[0] == b'G' || bytes[0] == b'g')
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\');
        if is_xbox_g_root {
            let rest = trimmed[2..]
                .trim_start_matches(['/', '\\'])
                .replace('\\', "/");
            out.push_str("%ROOT%");
            out.push_str(&rest);
            changed = true;
        } else {
            out.push_str(inner);
        }
        out.push_str("</Path>");
        cursor = close_start + "</Path>".len();
    }

    if !changed {
        return None;
    }
    out.push_str(&text[cursor..]);
    Some(out.into_bytes())
}

/// Checks whether a chunked `TBL_FILES` entry (`cver == 3`) is an uncooked `input_icons.gfx`,
/// one of our target PC Settings UI `RBF0` prefabs, or a `dlclist.xml` with Xbox `G:/` paths,
/// cooking and re-chunking it if so.
#[allow(clippy::too_many_arguments)]
fn try_cook_chunked_file_pc_assets(
    toc: &Rpf9Toc,
    ct: TableInfo,
    ci: usize,
    src: &[u8],
    orig_off: usize,
    orig_len: usize,
    zlib_level: i32,
    cook_icons: bool,
    cook_ui_prefabs: bool,
    cook_dlclist_paths: bool,
) -> Result<Option<(Vec<u8>, Vec<u64>, u64, bool)>> {
    let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
    if co + 8 > toc.bytes.len() {
        return Ok(None);
    }
    let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
    let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into()?) as usize;
    let c_unk = u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into()?);
    let cver = (c_unk >> 8) as u8;
    if n_ch == 0 || cver != 3 || orig_off + orig_len > src.len() {
        return Ok(None);
    }

    let mut raw = Vec::new();
    let mut cur = orig_off;
    for k in 0..n_ch {
        let cpos = co + c_rel + k * 8;
        if cpos + 8 > toc.bytes.len() {
            return Ok(None);
        }
        let val = u64::from_le_bytes(toc.bytes[cpos..cpos + 8].try_into()?);
        let Some(dc) = decode_chunk_entry(val, cver) else {
            return Ok(None);
        };
        if cur + dc.comp_aligned as usize > src.len() {
            return Ok(None);
        }
        let slice = &src[cur..cur + dc.comp_exact as usize];
        match dc.codec {
            0 => raw.extend_from_slice(slice),
            3 => {
                if zlib_decompress_append(slice, dc.uncomp_bytes as usize, &mut raw).is_err() {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
        cur += dc.comp_aligned as usize;
    }

    if cook_icons && crate::cook_input_icons::is_uncooked_input_icons_gfx(&raw) {
        let cooked = crate::cook_input_icons::cook_input_icons_gfx_bytes(&raw)?;
        let (xbox_ok, pc_ok, sprites) =
            crate::cook_input_icons::verify_cooked_input_icons_gfx(&cooked)?;
        println!(
            "  [input_icons] cooked GFX {}B -> {}B (xbox={xbox_ok}, pc={pc_ok}, sprites={sprites})",
            raw.len(),
            cooked.len()
        );
        return Ok(Some(rechunk_cver3_payload(&cooked, n_ch, zlib_level)?));
    }

    if cook_ui_prefabs && crate::cook_pc_ui_prefabs::is_uncooked_pc_ui_prefab(&raw).is_some() {
        let (kind, cooked) = crate::cook_pc_ui_prefabs::cook_pc_ui_prefab_bytes(&raw)?;
        println!(
            "  [pc_ui_prefabs] cooked {} {}B -> {}B",
            kind.prefab_id(),
            raw.len(),
            cooked.len()
        );
        return Ok(Some(rechunk_cver3_payload(&cooked, n_ch, zlib_level)?));
    }

    if cook_dlclist_paths
        && let Some(cooked) = cook_dlclist_xbox_paths(&raw)
    {
        println!(
            "  [dlclist] cooked Xbox G:/ paths -> %ROOT% ({}B -> {}B)",
            raw.len(),
            cooked.len()
        );
        return Ok(Some(rechunk_cver3_payload(&cooked, n_ch, zlib_level)?));
    }

    Ok(None)
}

fn cook_pc_assets_in_rpf_buffer(
    src: &[u8],
    tfit: Option<&Tfit2Context>,
    zlib_level: i32,
    cook_icons: bool,
    cook_ui_prefabs: bool,
    cook_dlclist_paths: bool,
) -> Result<(Option<Vec<u8>>, usize)> {
    if src.len() < 0x40 || &src[0..4] != RPF9_MAGIC {
        return Ok((None, 0));
    }
    let mut toc = if src[0x2e] == 0 {
        parse_unencrypted_toc(src)?
    } else if let Some(tf) = tfit {
        let mut t = parse_and_decrypt_toc(src, tf)?;
        mark_toc_unencrypted(&mut t);
        t
    } else {
        return Ok((None, 0));
    };
    let files_tbl = toc.tables.get(&TBL_FILES).copied();
    let rsc_tbl = toc.tables.get(&TBL_RSC).copied();
    let ch_tbl = toc.tables.get(&TBL_CHUNKS).copied();

    let mut file_is_enc = vec![false; files_tbl.map_or(0, |f| f.count as usize)];
    if let (Some(et), Some(ft)) = (toc.tables.get(&TBL_ENC).copied(), files_tbl) {
        for e in 0..toc.num_entries {
            if toc.cell(e, et.col_idx).is_some()
                && let Some(fi) = toc.cell(e, ft.col_idx)
                && fi < file_is_enc.len()
            {
                file_is_enc[fi] = true;
            }
        }
    }
    let mut file_to_chunk = vec![None; files_tbl.map_or(0, |f| f.count as usize)];
    if let (Some(ft), Some(ct)) = (files_tbl, ch_tbl) {
        for e in 0..toc.num_entries {
            if let (Some(fi), Some(ci)) = (toc.cell(e, ft.col_idx), toc.cell(e, ct.col_idx))
                && fi < file_to_chunk.len()
                && ci < ct.count as usize
            {
                file_to_chunk[fi] = Some(ci);
            }
        }
    }

    enum FastItem {
        File {
            file_row: usize,
            chunk_row: Option<usize>,
            flags: u64,
            orig_off: usize,
            orig_len: usize,
            orig_q1: u64,
            orig_q2: u64,
            new_chunks: Vec<u64>,
            new_uncomp_q2: Option<u64>,
            replacement: Option<Vec<u8>>,
        },
        Rsc {
            rsc_row: usize,
            orig_off: usize,
            orig_ondisk16: usize,
        },
    }

    let mut items = Vec::with_capacity(
        files_tbl.map_or(0, |f| f.count as usize) + rsc_tbl.map_or(0, |r| r.count as usize),
    );
    let mut any_mod = false;
    let mut need_toc_grow = false;
    let mut cooked_cnt = 0usize;

    if let Some(ft) = files_tbl {
        for fi in 0..ft.count as usize {
            let fo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[fo + 8..fo + 16].try_into()?);
            let q2 = u64::from_le_bytes(toc.bytes[fo + 16..fo + 24].try_into()?);
            let flags = q0 >> 40;
            let orig_off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
            let orig_len = ((q1 * 16) as usize).min(src.len().saturating_sub(orig_off));
            let file_ci = file_to_chunk[fi];

            let mut replacement = None;
            let mut new_chunks = Vec::new();
            let mut new_uncomp_q2 = None;

            if !file_is_enc[fi]
                && flags == 0
                && orig_len >= 0x40
                && &src[orig_off..orig_off + 4] == RPF9_MAGIC
            {
                let (sub_opt, sub_cnt) = cook_pc_assets_in_rpf_buffer(
                    &src[orig_off..orig_off + orig_len],
                    tfit,
                    zlib_level,
                    cook_icons,
                    cook_ui_prefabs,
                    cook_dlclist_paths,
                )?;
                if let Some(sub_buf) = sub_opt {
                    any_mod = true;
                    cooked_cnt += sub_cnt;
                    replacement = Some(sub_buf);
                }
            } else if !file_is_enc[fi]
                && orig_len > 0
                && orig_len < 512 * 1024
                && let (Some(ct), Some(ci)) = (ch_tbl, file_ci)
            {
                if let Some((rep_payload, rep_chunks, rep_uncomp_len, grew)) =
                    try_cook_chunked_file_pc_assets(
                        &toc,
                        ct,
                        ci,
                        src,
                        orig_off,
                        orig_len,
                        zlib_level,
                        cook_icons,
                        cook_ui_prefabs,
                        cook_dlclist_paths,
                    )?
                {
                    any_mod = true;
                    need_toc_grow |= grew;
                    cooked_cnt += 1;
                    replacement = Some(rep_payload);
                    new_chunks = rep_chunks;
                    new_uncomp_q2 = Some(rep_uncomp_len);
                }
            } else if cook_dlclist_paths
                && !file_is_enc[fi]
                && flags == 0
                && file_ci.is_none()
                && orig_len > 0
                && orig_len < 512 * 1024
            {
                let raw_end = (q2 as usize).min(orig_len);
                if let Some(mut cooked) =
                    cook_dlclist_xbox_paths(&src[orig_off..orig_off + raw_end])
                {
                    let uncomp_len = cooked.len() as u64;
                    let aligned_len = (cooked.len() + 15) & !15;
                    cooked.resize(aligned_len, 0);
                    println!(
                        "  [dlclist] cooked raw Xbox G:/ paths -> %ROOT% ({raw_end}B -> {uncomp_len}B)"
                    );
                    any_mod = true;
                    cooked_cnt += 1;
                    replacement = Some(cooked);
                    new_uncomp_q2 = Some(uncomp_len);
                }
            }
            items.push(FastItem::File {
                file_row: fi,
                chunk_row: file_ci,
                flags,
                orig_off,
                orig_len,
                orig_q1: q1,
                orig_q2: q2,
                new_chunks,
                new_uncomp_q2,
                replacement,
            });
        }
    }

    if let Some(rt) = rsc_tbl {
        for ri in 0..rt.count as usize {
            let ro = toc.sec5 + rt.offset as usize + ri * rt.stride as usize;
            let ondisk16 = u32::from_le_bytes(toc.bytes[ro + 8..ro + 12].try_into()?) as usize;
            let r_off16 = u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into()?) as usize;
            items.push(FastItem::Rsc {
                rsc_row: ri,
                orig_off: r_off16 * 16,
                orig_ondisk16: ondisk16,
            });
        }
    }

    if !any_mod {
        return Ok((None, 0));
    }

    if let Some(ct) = ch_tbl {
        if need_toc_grow {
            let hash_tail = toc.bytes[toc.sz2..toc.sz1].to_vec();
            let mut new_body = toc.bytes[..toc.sz2].to_vec();
            for item in &items {
                if let FastItem::File {
                    chunk_row: Some(ci),
                    new_chunks,
                    replacement: Some(_),
                    ..
                } = item
                    && !new_chunks.is_empty()
                {
                    let co = toc.sec5 + ct.offset as usize + *ci * ct.stride as usize;
                    let orig_n_ch =
                        u16::from_le_bytes(new_body[co + 4..co + 6].try_into()?) as usize;
                    if new_chunks.len() <= orig_n_ch {
                        let c_rel = u32::from_le_bytes(new_body[co..co + 4].try_into()?) as usize;
                        new_body[co + 4..co + 6]
                            .copy_from_slice(&(new_chunks.len() as u16).to_le_bytes());
                        for (k, &val) in new_chunks.iter().enumerate() {
                            new_body[co + c_rel + k * 8..co + c_rel + (k + 1) * 8]
                                .copy_from_slice(&val.to_le_bytes());
                        }
                    } else {
                        let new_arr_pos = (new_body.len() + 7) & !7;
                        new_body.resize(new_arr_pos, 0);
                        for &val in new_chunks {
                            new_body.extend_from_slice(&val.to_le_bytes());
                        }
                        let new_rel = (new_arr_pos - co) as u32;
                        new_body[co..co + 4].copy_from_slice(&new_rel.to_le_bytes());
                        new_body[co + 4..co + 6]
                            .copy_from_slice(&(new_chunks.len() as u16).to_le_bytes());
                    }
                }
            }
            let new_sz2 = (new_body.len() + 15) & !15;
            new_body.resize(new_sz2, 0);
            let new_sz1 = new_sz2 + hash_tail.len();
            new_body.extend_from_slice(&hash_tail);
            new_body[4..8].copy_from_slice(&(new_sz1 as u32).to_le_bytes());
            new_body[8..12].copy_from_slice(&(new_sz2 as u32).to_le_bytes());
            toc.bytes = new_body;
            toc.sz1 = new_sz1;
            toc.sz2 = new_sz2;
        } else {
            for item in &items {
                if let FastItem::File {
                    chunk_row: Some(ci),
                    new_chunks,
                    replacement: Some(_),
                    ..
                } = item
                    && !new_chunks.is_empty()
                {
                    let co = toc.sec5 + ct.offset as usize + *ci * ct.stride as usize;
                    let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
                    toc.bytes[co + 4..co + 6]
                        .copy_from_slice(&(new_chunks.len() as u16).to_le_bytes());
                    for (k, &val) in new_chunks.iter().enumerate() {
                        toc.bytes[co + c_rel + k * 8..co + c_rel + (k + 1) * 8]
                            .copy_from_slice(&val.to_le_bytes());
                    }
                }
            }
        }
    }

    // Fast offset-preserving path for outer container archives (e.g. `data.rpf`) where TOC size
    // did not grow and only nested sub-RPF(s) changed: keep every untouched file/RSC at its EXACT
    // original byte offset (preserving all `.g6rg` DXR geometry sidecar `@0x...` keys such as
    // `data.rpf@0x1544d000` and all unchanged sub-RPF signatures!), overwriting in-place if the
    // modified entry fits or relocating ONLY the grown entry to 4 KiB-aligned EOF.
    let can_preserve_offsets = !need_toc_grow
        && items.iter().all(|it| match it {
            FastItem::File { new_chunks, .. } => new_chunks.is_empty(),
            FastItem::Rsc { .. } => true,
        });

    if can_preserve_offsets {
        let mut out = src.to_vec();
        out[..toc.sz1].copy_from_slice(&toc.bytes);
        let ft = files_tbl.unwrap();
        for item in &items {
            if let FastItem::File {
                file_row,
                flags,
                orig_off,
                orig_len,
                new_uncomp_q2,
                replacement: Some(rep),
                ..
            } = item
            {
                let new_off = if rep.len() <= *orig_len && *orig_off + *orig_len <= out.len() {
                    out[*orig_off..*orig_off + rep.len()].copy_from_slice(rep);
                    out[*orig_off + rep.len()..*orig_off + *orig_len].fill(0);
                    *orig_off
                } else {
                    if *orig_off + *orig_len <= out.len() {
                        out[*orig_off..*orig_off + *orig_len].fill(0);
                    }
                    let aligned_eof = (out.len() + 0xFFF) & !0xFFF;
                    out.resize(aligned_eof, 0);
                    out.extend_from_slice(rep);
                    aligned_eof
                };
                let new_q0 = (*flags << 40) | (((new_off / 16) as u64) & 0x00FF_FFFF_FFFF);
                let new_q1 = (rep.len() as u64) / 16;
                let new_q2 = new_uncomp_q2.unwrap_or(rep.len() as u64);
                let fo = toc.sec5 + ft.offset as usize + *file_row * ft.stride as usize;
                out[fo..fo + 8].copy_from_slice(&new_q0.to_le_bytes());
                out[fo + 8..fo + 16].copy_from_slice(&new_q1.to_le_bytes());
                out[fo + 16..fo + 24].copy_from_slice(&new_q2.to_le_bytes());
            }
        }
        let final_len = (out.len() + 15) & !15;
        out.resize(final_len, 0);
        return Ok((Some(out), cooked_cnt));
    }

    let mut out = Vec::with_capacity(src.len() + 65536);
    out.extend_from_slice(&toc.bytes);

    for item in &items {
        let new_off = (out.len() + 0xFFF) & !0xFFF;
        out.resize(new_off, 0);
        match item {
            FastItem::File {
                file_row,
                flags,
                orig_off,
                orig_len,
                orig_q1,
                orig_q2,
                new_uncomp_q2,
                replacement,
                ..
            } => {
                let (new_q1, new_q2) = if let Some(rep) = replacement {
                    out.extend_from_slice(rep);
                    (
                        (rep.len() as u64) / 16,
                        new_uncomp_q2.unwrap_or(rep.len() as u64),
                    )
                } else {
                    out.extend_from_slice(&src[*orig_off..*orig_off + *orig_len]);
                    (*orig_q1, *orig_q2)
                };
                let ft = files_tbl.unwrap();
                let fo = toc.sec5 + ft.offset as usize + *file_row * ft.stride as usize;
                let new_q0 = (*flags << 40) | (((new_off / 16) as u64) & 0x00FF_FFFF_FFFF);
                out[fo..fo + 8].copy_from_slice(&new_q0.to_le_bytes());
                out[fo + 8..fo + 16].copy_from_slice(&new_q1.to_le_bytes());
                out[fo + 16..fo + 24].copy_from_slice(&new_q2.to_le_bytes());
            }
            FastItem::Rsc {
                rsc_row,
                orig_off,
                orig_ondisk16,
            } => {
                let end = (*orig_off + *orig_ondisk16 * 16).min(src.len());
                out.extend_from_slice(&src[*orig_off..end]);
                let rt = rsc_tbl.unwrap();
                let ro = toc.sec5 + rt.offset as usize + *rsc_row * rt.stride as usize;
                out[ro + 12..ro + 16].copy_from_slice(&((new_off / 16) as u32).to_le_bytes());
            }
        }
    }

    let final_len = (out.len() + 15) & !15;
    out.resize(final_len, 0);
    Ok((Some(out), cooked_cnt))
}

/// Fast standalone cooker: embeds all 100 PC keycap & mouse icons into `input_icons.gfx` inside
/// an already-cooked PC `data.rpf` without touching `src_path` or re-cooking any textures/RSCs.
pub fn cook_input_icons_in_rpf(src_path: &Path, dst_path: &Path, zlib_level: i32) -> Result<usize> {
    if src_path == dst_path {
        bail!("refusing to overwrite src_path in-place ({})", src_path.display());
    }
    let src = std::fs::read(src_path)
        .with_context(|| format!("reading {}", src_path.display()))?;
    let (cooked_opt, cnt) = cook_pc_assets_in_rpf_buffer(&src, None, zlib_level, true, false, false)?;
    let Some(cooked) = cooked_opt else {
        bail!(
            "no uncooked input_icons.gfx found in {} (already cooked or wrong archive)",
            src_path.display()
        );
    };
    if let Some(parent) = dst_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dst_path.with_extension("rpf.pc_tmp");
    std::fs::write(&tmp, &cooked).with_context(|| format!("writing {}", tmp.display()))?;
    if dst_path.exists() {
        std::fs::remove_file(dst_path)?;
    }
    std::fs::rename(&tmp, dst_path)?;
    // Independent readback verification on the written file!
    let _ = verify_input_icons_in_rpf(dst_path)?;
    Ok(cnt)
}

/// Fast standalone cooker: transforms the 4 Settings UI `RBF0` prefabs (`settings_list_item_stepper`,
/// `_stepper_raw_text`, `_stepper_language`, `settings_list_item_value_link`) inside an already-cooked
/// PC `data.rpf` using offset-preserving container update (zero `.g6rg` sidecar offset drift).
pub fn cook_pc_ui_prefabs_in_rpf(
    src_path: &Path,
    dst_path: &Path,
    exe_path: &Path,
    zlib_level: i32,
) -> Result<usize> {
    if src_path == dst_path {
        bail!("refusing to overwrite src_path in-place ({})", src_path.display());
    }
    let tfit = Tfit2Context::load_from_exe(exe_path)?;
    let src = std::fs::read(src_path)
        .with_context(|| format!("reading {}", src_path.display()))?;
    let (cooked_opt, cnt) =
        cook_pc_assets_in_rpf_buffer(&src, Some(&tfit), zlib_level, false, true, false)?;
    let Some(cooked) = cooked_opt else {
        bail!(
            "no uncooked PC Settings UI prefabs found in {} (already cooked or wrong archive)",
            src_path.display()
        );
    };
    if let Some(parent) = dst_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dst_path.with_extension("rpf.pc_ui_tmp");
    std::fs::write(&tmp, &cooked).with_context(|| format!("writing {}", tmp.display()))?;
    if dst_path.exists() {
        std::fs::remove_file(dst_path)?;
    }
    std::fs::rename(&tmp, dst_path)?;
    let verified = verify_pc_ui_prefabs_in_rpf(dst_path, Some(exe_path))?;
    if verified < 4 {
        bail!("expected 4 verified PC Settings UI prefabs, found {verified}");
    }
    Ok(cnt)
}

/// Offline cooker pass: rewrites any Xbox `G:/` or `G:\` `<Path>` entries inside
/// `SMandatoryPacksData` (`dlclist.xml`) within an already-cooked PC RPF9 archive into
/// portable native `%ROOT%...` paths. Returns the number of rewritten XML entries (`0` if none).
pub fn cook_dlclist_paths_in_rpf_in_place(
    rpf_path: &Path,
    tfit: Option<&Tfit2Context>,
    zlib_level: i32,
) -> Result<usize> {
    let src = std::fs::read(rpf_path)
        .with_context(|| format!("reading {}", rpf_path.display()))?;
    let (cooked_opt, cnt) =
        cook_pc_assets_in_rpf_buffer(&src, tfit, zlib_level, false, false, true)?;
    let Some(cooked) = cooked_opt else {
        return Ok(0);
    };
    let tmp = rpf_path.with_extension("rpf.dlclist_tmp");
    std::fs::write(&tmp, &cooked).with_context(|| format!("writing {}", tmp.display()))?;
    if rpf_path.exists() {
        std::fs::remove_file(rpf_path)?;
    }
    std::fs::rename(&tmp, rpf_path)?;
    Ok(cnt)
}

fn find_and_verify_pc_ui_prefabs_in_buffer(
    buf: &[u8],
    tfit: Option<&Tfit2Context>,
    counts: &mut [usize; 4],
) -> Result<()> {
    if buf.len() < 0x40 || &buf[0..4] != RPF9_MAGIC {
        return Ok(());
    }
    let toc = if buf[0x2e] == 0 {
        parse_unencrypted_toc(buf)?
    } else if let Some(tf) = tfit {
        parse_and_decrypt_toc(buf, tf)?
    } else {
        return Ok(());
    };
    let Some(ft) = toc.tables.get(&TBL_FILES).copied() else {
        return Ok(());
    };
    let ch_tbl = toc.tables.get(&TBL_CHUNKS).copied();
    let enc_tbl = toc.tables.get(&TBL_ENC).copied();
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
    let mut file_to_chunk = vec![None; ft.count as usize];
    if let Some(ct) = ch_tbl {
        for e in 0..toc.num_entries {
            if let (Some(fi), Some(ci)) = (toc.cell(e, ft.col_idx), toc.cell(e, ct.col_idx))
                && fi < file_to_chunk.len()
                && ci < ct.count as usize
            {
                file_to_chunk[fi] = Some(ci);
            }
        }
    }
    for fi in 0..ft.count as usize {
        if file_is_enc[fi] {
            continue;
        }
        let fo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
        let q0 = u64::from_le_bytes(toc.bytes[fo..fo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[fo + 8..fo + 16].try_into()?);
        let flags = q0 >> 40;
        let orig_off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
        let orig_len = ((q1 * 16) as usize).min(buf.len().saturating_sub(orig_off));
        if flags == 0 && orig_len >= 0x40 && &buf[orig_off..orig_off + 4] == RPF9_MAGIC {
            find_and_verify_pc_ui_prefabs_in_buffer(
                &buf[orig_off..orig_off + orig_len],
                tfit,
                counts,
            )?;
        } else if orig_len > 0
            && orig_len < 512 * 1024
            && let (Some(ct), Some(ci)) = (ch_tbl, file_to_chunk[fi])
        {
            let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
            let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
            let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into()?) as usize;
            let c_unk = u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into()?);
            let cver = (c_unk >> 8) as u8;
            if n_ch == 0 || cver != 3 {
                continue;
            }
            let mut raw = Vec::new();
            let mut cur = orig_off;
            let mut ok = true;
            for k in 0..n_ch {
                let val = u64::from_le_bytes(
                    toc.bytes[co + c_rel + k * 8..co + c_rel + (k + 1) * 8].try_into()?,
                );
                let Some(dc) = decode_chunk_entry(val, cver) else {
                    ok = false;
                    break;
                };
                if cur + dc.comp_aligned as usize > buf.len() {
                    ok = false;
                    break;
                }
                let slice = &buf[cur..cur + dc.comp_exact as usize];
                match dc.codec {
                    0 => raw.extend_from_slice(slice),
                    3 => {
                        if zlib_decompress_append(slice, dc.uncomp_bytes as usize, &mut raw)
                            .is_err()
                        {
                            ok = false;
                            break;
                        }
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
                cur += dc.comp_aligned as usize;
            }
            if ok
                && let Some(kind) = crate::cook_pc_ui_prefabs::detect_target_prefab_kind(&raw)
            {
                use crate::cook_pc_ui_prefabs::TargetPrefabKind;
                match kind {
                    TargetPrefabKind::Stepper => {
                        crate::cook_pc_ui_prefabs::verify_cooked_stepper_bytes(&raw)?;
                        counts[0] += 1;
                    }
                    TargetPrefabKind::StepperRaw => {
                        crate::cook_pc_ui_prefabs::verify_cooked_stepper_bytes(&raw)?;
                        counts[1] += 1;
                    }
                    TargetPrefabKind::StepperLang => {
                        crate::cook_pc_ui_prefabs::verify_cooked_stepper_bytes(&raw)?;
                        counts[2] += 1;
                    }
                    TargetPrefabKind::ValueLink => {
                        crate::cook_pc_ui_prefabs::verify_cooked_value_link_bytes(&raw)?;
                        counts[3] += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn verify_pc_ui_prefabs_in_rpf(rpf_path: &Path, exe_path: Option<&Path>) -> Result<usize> {
    let tfit = match exe_path {
        Some(p) if p.exists() => Some(Tfit2Context::load_from_exe(p)?),
        _ => None,
    };
    let data = std::fs::read(rpf_path)
        .with_context(|| format!("reading {}", rpf_path.display()))?;
    let mut counts = [0usize; 4];
    find_and_verify_pc_ui_prefabs_in_buffer(&data, tfit.as_ref(), &mut counts)?;
    if counts.iter().any(|&c| c == 0) {
        bail!(
            "missing cooked PC Settings UI prefab(s) in {}: counts(stepper,raw,lang,value_link)={counts:?}",
            rpf_path.display()
        );
    }
    Ok(counts.iter().sum())
}

fn find_and_verify_input_icons_in_buffer(buf: &[u8]) -> Result<Option<(usize, usize, usize)>> {
    if buf.len() < 0x40 || &buf[0..4] != RPF9_MAGIC || buf[0x2e] != 0 {
        return Ok(None);
    }
    let toc = parse_unencrypted_toc(buf)?;
    let Some(ft) = toc.tables.get(&TBL_FILES).copied() else {
        return Ok(None);
    };
    let ch_tbl = toc.tables.get(&TBL_CHUNKS).copied();
    let mut file_to_chunk = vec![None; ft.count as usize];
    if let Some(ct) = ch_tbl {
        for e in 0..toc.num_entries {
            if let (Some(fi), Some(ci)) = (toc.cell(e, ft.col_idx), toc.cell(e, ct.col_idx))
                && fi < file_to_chunk.len()
                && ci < ct.count as usize
            {
                file_to_chunk[fi] = Some(ci);
            }
        }
    }
    for fi in 0..ft.count as usize {
        let fo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
        let q0 = u64::from_le_bytes(toc.bytes[fo..fo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[fo + 8..fo + 16].try_into()?);
        let flags = q0 >> 40;
        let orig_off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
        let orig_len = ((q1 * 16) as usize).min(buf.len().saturating_sub(orig_off));
        if flags == 0 && orig_len >= 0x40 && &buf[orig_off..orig_off + 4] == RPF9_MAGIC {
            if let Some(res) = find_and_verify_input_icons_in_buffer(&buf[orig_off..orig_off + orig_len])? {
                return Ok(Some(res));
            }
        } else if orig_len > 0 && orig_len < 512 * 1024 && let (Some(ct), Some(ci)) = (ch_tbl, file_to_chunk[fi]) {
            let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
            let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
            let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into()?) as usize;
            let c_unk = u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into()?);
            let cver = (c_unk >> 8) as u8;
            if n_ch == 0 || cver != 3 {
                continue;
            }
            let mut raw = Vec::new();
            let mut cur = orig_off;
            let mut ok = true;
            for k in 0..n_ch {
                let val = u64::from_le_bytes(toc.bytes[co + c_rel + k * 8..co + c_rel + (k + 1) * 8].try_into()?);
                let Some(dc) = decode_chunk_entry(val, cver) else {
                    ok = false;
                    break;
                };
                if cur + dc.comp_aligned as usize > buf.len() {
                    ok = false;
                    break;
                }
                let slice = &buf[cur..cur + dc.comp_exact as usize];
                match dc.codec {
                    0 => raw.extend_from_slice(slice),
                    3 => {
                        if zlib_decompress_append(slice, dc.uncomp_bytes as usize, &mut raw).is_err() {
                            ok = false;
                            break;
                        }
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
                cur += dc.comp_aligned as usize;
            }
            if ok
                && raw.len() >= 64
                && (&raw[0..3] == b"GFX" || &raw[0..3] == b"FWS")
                && raw
                    .windows(b"platform_xbsx.input_icons.Main_Button_".len())
                    .any(|w| w == b"platform_xbsx.input_icons.Main_Button_")
            {
                return Ok(Some(crate::cook_input_icons::verify_cooked_input_icons_gfx(&raw)?));
            }
        }
    }
    Ok(None)
}

pub fn verify_input_icons_in_rpf(rpf_path: &Path) -> Result<(usize, usize, usize)> {
    let data = std::fs::read(rpf_path)
        .with_context(|| format!("reading {}", rpf_path.display()))?;
    find_and_verify_input_icons_in_buffer(&data)?
        .with_context(|| format!("input_icons.gfx not found in {}", rpf_path.display()))
}

#[cfg(test)]
mod cver3_tests {
    use super::*;

    #[test]
    fn encode_decode_chunk_v3_bit_exact() {
        // Exact real input_icons.gfx chunk descriptor from data.rpf/FILE[513]/fi=2:
        // uncomp = 28148 (0x6df4), comp_exact = 9644 (0x25ac), codec = 3 => 0x30000000da54920c
        let (val, aligned) = encode_chunk_entry_v3(0x6df4, 0x25ac, 3).unwrap();
        assert_eq!(val, 0x3000_0000_da54_920c);
        assert_eq!(aligned, 0x25b0);
        let dec = decode_chunk_entry(val, 3).unwrap();
        assert_eq!(dec.uncomp_bytes, 0x6df4);
        assert_eq!(dec.comp_exact, 0x25ac);
        assert_eq!(dec.comp_aligned, 0x25b0);
        assert_eq!(dec.codec, 3);

        // Full 64 KiB boundary (0x10000)
        let (val64, al64) = encode_chunk_entry_v3(0x10000, 0x8001, 3).unwrap();
        let dec64 = decode_chunk_entry(val64, 3).unwrap();
        assert_eq!(dec64.uncomp_bytes, 0x10000);
        assert_eq!(dec64.comp_exact, 0x8001);
        assert_eq!(dec64.comp_aligned, al64);
        assert_eq!(al64 % 16, 0);
    }

    #[test]
    fn cook_dlclist_xbox_paths_rewrites_g_drive_to_portable_root_macro() {
        let xbox_xml = br#"<?xml version="1.0" encoding="UTF-8"?>

<SMandatoryPacksData>
	<Packs>
		<Item>
			<Path>G:/pack/wardrobe000</Path>
			<Type>PT_FOLDER</Type>
		</Item>
		<Item>
			<Path>g:\pack\custom_cars</Path>
			<Type>PT_FOLDER</Type>
		</Item>
		<Item>
			<Path>%ROOT%pack/already_native</Path>
			<Type>PT_FOLDER</Type>
		</Item>
	</Packs>
</SMandatoryPacksData>
"#;
        let cooked = cook_dlclist_xbox_paths(xbox_xml).expect("should rewrite G:/ and g:\\");
        let cooked_str = std::str::from_utf8(&cooked).unwrap();
        assert!(cooked_str.contains("<Path>%ROOT%pack/wardrobe000</Path>"));
        assert!(cooked_str.contains("<Path>%ROOT%pack/custom_cars</Path>"));
        assert!(cooked_str.contains("<Path>%ROOT%pack/already_native</Path>"));
        assert!(!cooked_str.contains("G:/"));
        assert!(!cooked_str.contains("g:\\"));
        // Idempotent: re-running returns None.
        assert!(cook_dlclist_xbox_paths(&cooked).is_none());
        // Non-dlclist XML is untouched.
        assert!(cook_dlclist_xbox_paths(b"<Other><Path>G:/foo</Path></Other>").is_none());
    }
}
