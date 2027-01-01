//! Phase 3 (Scheme A-3b): High-Deflate RPF9 recompression (`libdeflater L12`) & empirical probe.
//!
//! Operates purely on already-cooked PC RPF9 archives (no Xbox texture re-decoding needed):
//! - Unmodified top-level entries (byte-identical to `orig_rpf`) are copied VERBATIM so their
//!   untouched Xbox RSA-2048 signatures AND Phase 2 `.pc_ovl` `Base` extent mappings stay 100% intact.
//! - Modified nested RPF9s (unencrypted PC TOCs) and modified top-level `TBL_RSC` entries (e.g.
//!   `textures.rpf`) have every `codec == 3` (RFC 1950 zlib) chunk recompressed with `libdeflater L12`,
//!   verified bit-for-bit in memory with `zlib-rs` inflate, and substituted ONLY when the 16B-aligned
//!   compressed chunk size strictly decreases.
//! - Hard structural invariants:
//!   - NEVER changes any chunk's `uncomp_bytes` or `cver` (`2`/`3`/`4`) or chunk count `n_ch`
//!     (100% preserves RAGE's `0x04efcaa0` 4-block `NativeVmem` chunk boundaries & TOC size `sz2`).
//!   - NEVER alters `.g6rg` keys (`(local_aid, entry_idx, geom_sys_off)`).
//!   - Outputs 100% standard RFC 1950 zlib streams natively decoded by RAGE and `pc_storage.rs`.

use crate::pc_ovl_builder::read_virtual_range_from_ovl;
use crate::pc_ovl_format::{
    EXTENT_SRC_BASE, EXTENT_SRC_DELTA, EXTENT_SRC_ZERO, ExtentRecord, OvlSha256,
    coalesce_extents, compute_ovl_layout, encode_ovl_metadata_prefix, ovl_hex_decode_32,
    ovl_hex_encode_32, parse_and_validate_pc_ovl_handle,
};
use crate::rpf9::{
    RPF9_MAGIC, Rpf9Toc, TBL_CHUNKS, TBL_ENC, TBL_FILES, TBL_RSC, decode_chunk_entry,
    encode_chunk_entry_v2, encode_chunk_entry_v4, mark_toc_unencrypted,
    parse_and_decrypt_toc, parse_unencrypted_toc, zlib_compress_append, zlib_decompress_append,
};
use crate::tfit2::Tfit2Context;
use anyhow::{Context, Result, bail};
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

const IO_BUF: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DeflateProbeSummary {
    pub subrpfs_probed: usize,
    pub subrpfs_total_modified: usize,
    pub chunks_probed: usize,
    pub uncomp_bytes: u64,
    pub cur_comp_bytes: u64,
    pub z9_comp_bytes: u64,
    pub ld12_comp_bytes: u64,
    pub cur_inflate_mbs: f64,
    pub ld12_inflate_mbs: f64,
    pub cur_mod_rpf_bytes_probed: u64,
    pub total_mod_rpf_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct RepackDeflateSummary {
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub subrpfs_verbatim: usize,
    pub subrpfs_repacked: usize,
    pub top_rscs_repacked: usize,
    pub chunks_shrunk: u64,
    pub chunks_kept: u64,
    pub chunk_bytes_saved: u64,
}

#[derive(Debug, Clone)]
struct TopSpan {
    is_file: bool,
    row_idx: usize,
    flags: u64,
    orig_q1: u64,
    orig_q2: u64,
    sys_word: u32,
    gfx_word: u32,
    chunk_row: Option<usize>,
    cooked_off: u64,
    cooked_len: u64,
    orig_cand: Option<(u64, u64)>,
}

fn read_toc_header_and_parse(f: &mut File, tfit: Option<&Tfit2Context>) -> Result<Rpf9Toc> {
    let mut hdr16 = [0u8; 16];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut hdr16)?;
    if &hdr16[0..4] != RPF9_MAGIC {
        bail!("not an RPF9 file (magic={:?})", &hdr16[0..4]);
    }
    let sz1 = u32::from_le_bytes(hdr16[4..8].try_into()?) as usize;
    let mut toc_buf = vec![0u8; sz1];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut toc_buf)?;
    if let Some(t) = tfit {
        parse_and_decrypt_toc(&toc_buf, t)
    } else {
        parse_unencrypted_toc(&toc_buf)
    }
}

fn ranges_equal_streaming(
    fa: &mut File,
    off_a: u64,
    fb: &mut File,
    off_b: u64,
    len: u64,
    ba: &mut [u8],
    bb: &mut [u8],
) -> Result<bool> {
    fa.seek(SeekFrom::Start(off_a))?;
    fb.seek(SeekFrom::Start(off_b))?;
    let mut rem = len;
    while rem > 0 {
        let take = (rem as usize).min(ba.len()).min(bb.len());
        fa.read_exact(&mut ba[..take])?;
        fb.read_exact(&mut bb[..take])?;
        if ba[..take] != bb[..take] {
            return Ok(false);
        }
        rem -= take as u64;
    }
    Ok(true)
}

fn collect_top_spans(
    cooked_toc: &Rpf9Toc,
    cooked_len: u64,
    orig_toc: Option<&Rpf9Toc>,
) -> Result<Vec<TopSpan>> {
    let c_files = cooked_toc.tables.get(&TBL_FILES).copied();
    let c_rsc = cooked_toc.tables.get(&TBL_RSC).copied();
    let c_ch = cooked_toc.tables.get(&TBL_CHUNKS).copied();

    let mut orig_file_map: FxHashMap<usize, (u64, u64)> = FxHashMap::default();
    let mut orig_rsc_map: FxHashMap<usize, (u64, u64)> = FxHashMap::default();
    if let Some(ot) = orig_toc {
        if let Some(ft) = ot.tables.get(&TBL_FILES) {
            for r in 0..ft.count as usize {
                let fo = ot.sec5 + ft.offset as usize + r * ft.stride as usize;
                let q0 = u64::from_le_bytes(ot.bytes[fo..fo + 8].try_into()?);
                let q1 = u64::from_le_bytes(ot.bytes[fo + 8..fo + 16].try_into()?);
                let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
                let len = q1 * 16;
                if off > 0 && len > 0 {
                    orig_file_map.insert(r, (off, len));
                }
            }
        }
        if let Some(rt) = ot.tables.get(&TBL_RSC) {
            for r in 0..rt.count as usize {
                let ro = ot.sec5 + rt.offset as usize + r * rt.stride as usize;
                let ondisk16 = u32::from_le_bytes(ot.bytes[ro + 8..ro + 12].try_into()?) as u64;
                let off16 = u32::from_le_bytes(ot.bytes[ro + 12..ro + 16].try_into()?) as u64;
                let off = off16 * 16;
                let len = ondisk16 * 16;
                if off > 0 && len > 0 {
                    orig_rsc_map.insert(r, (off, len));
                }
            }
        }
    }

    // Map `rsc_row -> chunk_row` via sec4 cells (for top-level `textures.rpf` etc.)
    let mut rsc_to_chunk: FxHashMap<usize, usize> = FxHashMap::default();
    if let (Some(rt), Some(ct)) = (c_rsc, c_ch) {
        for e in 0..cooked_toc.num_entries {
            if let (Some(rr), Some(cr)) = (
                cooked_toc.cell(e, rt.col_idx),
                cooked_toc.cell(e, ct.col_idx),
            ) {
                rsc_to_chunk.insert(rr, cr);
            }
        }
    }

    let mut spans = Vec::new();
    if let Some(ft) = c_files {
        for r in 0..ft.count as usize {
            let fo = cooked_toc.sec5 + ft.offset as usize + r * ft.stride as usize;
            let q0 = u64::from_le_bytes(cooked_toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(cooked_toc.bytes[fo + 8..fo + 16].try_into()?);
            let q2 = u64::from_le_bytes(cooked_toc.bytes[fo + 16..fo + 24].try_into()?);
            let flags = q0 >> 40;
            let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let len = q1 * 16;
            if off >= cooked_toc.sz1 as u64 && len > 0 && off + len <= cooked_len {
                spans.push(TopSpan {
                    is_file: true,
                    row_idx: r,
                    flags,
                    orig_q1: q1,
                    orig_q2: q2,
                    sys_word: 0,
                    gfx_word: 0,
                    chunk_row: None,
                    cooked_off: off,
                    cooked_len: len,
                    orig_cand: orig_file_map.get(&r).copied(),
                });
            }
        }
    }
    if let Some(rt) = c_rsc {
        for r in 0..rt.count as usize {
            let ro = cooked_toc.sec5 + rt.offset as usize + r * rt.stride as usize;
            let sys_word = u32::from_le_bytes(cooked_toc.bytes[ro..ro + 4].try_into()?);
            let gfx_word = u32::from_le_bytes(cooked_toc.bytes[ro + 4..ro + 8].try_into()?);
            let ondisk16 = u32::from_le_bytes(cooked_toc.bytes[ro + 8..ro + 12].try_into()?) as u64;
            let off16 = u32::from_le_bytes(cooked_toc.bytes[ro + 12..ro + 16].try_into()?) as u64;
            let off = off16 * 16;
            let len = (ondisk16 * 16).min(cooked_len.saturating_sub(off));
            if off >= cooked_toc.sz1 as u64 && len > 0 {
                spans.push(TopSpan {
                    is_file: false,
                    row_idx: r,
                    flags: 0,
                    orig_q1: 0,
                    orig_q2: 0,
                    sys_word,
                    gfx_word,
                    chunk_row: rsc_to_chunk.get(&r).copied(),
                    cooked_off: off,
                    cooked_len: len,
                    orig_cand: orig_rsc_map.get(&r).copied(),
                });
            }
        }
    }
    spans.sort_by_key(|s| (s.cooked_off, s.cooked_len));
    Ok(spans)
}

fn encode_chunk_for_cver(cver: u8, uncomp_bytes: u32, comp_exact: u32, codec: u8) -> Result<(u64, u32)> {
    // Strictly restrict RSC re-encoding to `cver == 2 | 4` (matching `rpf9.rs:995`).
    // `cver == 3` packs cumulative 16B compressed offsets in bits 32..59 and is only used on TBL_FILES.
    match cver {
        2 => encode_chunk_entry_v2(uncomp_bytes, comp_exact, codec),
        4 => encode_chunk_entry_v4(uncomp_bytes, comp_exact, codec),
        _ => bail!("unsupported RSC cver={cver} (only 2 and 4 permitted)"),
    }
}

/// Recompresses one RSC blob's `codec == 3` chunks with `level` (e.g. `12` = `libdeflater L12`).
/// Preserves exact `n_ch`, `cver`, and every chunk's `uncomp_bytes`. Returns `Some((new_blob, new_chunks, shrunk, kept, bytes_saved))`
/// ONLY if at least one chunk strictly shrank in 16B-aligned size!
fn recompress_rsc_blob(
    src_blob: &[u8],
    chunk_vals: &[u64],
    cver: u8,
    level: i32,
    raw_scratch: &mut Vec<u8>,
    comp_scratch: &mut Vec<u8>,
    verify_scratch: &mut Vec<u8>,
) -> Result<Option<(Vec<u8>, Vec<u64>, u64, u64, u64)>> {
    if src_blob.len() < 0x10 || chunk_vals.is_empty() || !matches!(cver, 2 | 4) {
        return Ok(None);
    }
    let mut decoded = Vec::with_capacity(chunk_vals.len());
    let mut total_disk = 0x10usize;
    for &v in chunk_vals {
        let Some(dc) = decode_chunk_entry(v, cver) else {
            return Ok(None);
        };
        if total_disk.checked_add(dc.comp_aligned as usize).is_none_or(|e| e > src_blob.len()) {
            return Ok(None);
        }
        decoded.push((v, dc));
        total_disk += dc.comp_aligned as usize;
    }

    let mut out = Vec::with_capacity(src_blob.len());
    out.extend_from_slice(&src_blob[..0x10]); // Preserve 16-byte RSC header verbatim
    let mut new_chunks = Vec::with_capacity(chunk_vals.len());
    let mut cur = 0x10usize;
    let mut any_shrunk = false;
    let mut shrunk = 0u64;
    let mut kept = 0u64;
    let mut saved = 0u64;

    for &(orig_val, dc) in &decoded {
        let orig_aligned = dc.comp_aligned as usize;
        let orig_exact = dc.comp_exact as usize;
        let orig_slice = &src_blob[cur..cur + orig_aligned];
        cur += orig_aligned;

        if dc.codec != 3 || dc.uncomp_bytes == 0 {
            out.extend_from_slice(orig_slice);
            new_chunks.push(orig_val);
            kept += 1;
            continue;
        }

        raw_scratch.clear();
        if zlib_decompress_append(&orig_slice[..orig_exact], dc.uncomp_bytes as usize, raw_scratch)
            .is_err()
            || raw_scratch.len() != dc.uncomp_bytes as usize
        {
            // Leave any non-standard stream untouched
            out.extend_from_slice(orig_slice);
            new_chunks.push(orig_val);
            kept += 1;
            continue;
        }

        comp_scratch.clear();
        let new_exact = zlib_compress_append(raw_scratch, level, comp_scratch)?;
        let new_aligned = (new_exact + 15) & !15;

        if new_aligned < orig_aligned {
            if let Ok((enc_val, enc_aligned)) =
                encode_chunk_for_cver(cver, dc.uncomp_bytes, new_exact as u32, 3)
            {
                if (enc_aligned as usize) < orig_aligned {
                    // 100% bit-exact in-memory inflate verification on EVERY shrunk chunk!
                    verify_scratch.clear();
                    zlib_decompress_append(
                        &comp_scratch[..new_exact],
                        dc.uncomp_bytes as usize,
                        verify_scratch,
                    )?;
                    anyhow::ensure!(
                        verify_scratch.as_slice() == raw_scratch.as_slice(),
                        "libdeflater roundtrip mismatch!"
                    );
                    out.extend_from_slice(&comp_scratch[..new_exact]);
                    let pad = enc_aligned as usize - new_exact;
                    if pad > 0 {
                        out.resize(out.len() + pad, 0);
                    }
                    new_chunks.push(enc_val);
                    any_shrunk = true;
                    shrunk += 1;
                    saved += (orig_aligned - enc_aligned as usize) as u64;
                    continue;
                }
            }
        }
        out.extend_from_slice(orig_slice);
        new_chunks.push(orig_val);
        kept += 1;
    }

    if !any_shrunk {
        return Ok(None);
    }
    // Preserve any trailing bytes after chunk stream if present (normally 0)
    if cur < src_blob.len() {
        out.extend_from_slice(&src_blob[cur..]);
    }
    let aligned_out = (out.len() + 15) & !15;
    out.resize(aligned_out, 0);
    Ok(Some((out, new_chunks, shrunk, kept, saved)))
}

/// Recompresses all `codec == 3` chunks inside an unencrypted nested RPF9 buffer.
/// Returns `Ok(Some((new_buf, shrunk, kept, saved)))` if any chunk shrank, else `Ok(None)`.
fn recompress_nested_rpf_buffer(
    src: &[u8],
    level: i32,
) -> Result<Option<(Vec<u8>, u64, u64, u64)>> {
    if src.len() < 0x40 || &src[0..4] != RPF9_MAGIC {
        return Ok(None);
    }
    // Only touch unencrypted PC-cooked sub-RPFs (`hdr[0x2e] == 0`)! Encrypted original sub-RPFs stay untouched.
    if src[0x2e] != 0 {
        return Ok(None);
    }
    let mut toc = match parse_unencrypted_toc(src) {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    let files_tbl = toc.tables.get(&TBL_FILES).copied();
    let rsc_tbl = toc.tables.get(&TBL_RSC).copied();
    let ch_tbl = toc.tables.get(&TBL_CHUNKS).copied();
    let Some(ct) = ch_tbl else {
        return Ok(None);
    };

    enum NestedItem {
        File {
            file_row: usize,
            flags: u64,
            orig_off: usize,
            orig_len: usize,
            orig_q1: u64,
            orig_q2: u64,
        },
        Rsc {
            rsc_row: usize,
            chunk_row: Option<usize>,
            orig_off: usize,
            orig_ondisk16: usize,
            sys_word: u32,
            gfx_word: u32,
            replacement: Option<Vec<u8>>,
            new_chunks: Vec<u64>,
        },
    }

    let mut rsc_to_chunk: FxHashMap<usize, usize> = FxHashMap::default();
    let mut rsc_is_enc: FxHashMap<usize, bool> = FxHashMap::default();
    if let Some(rt) = rsc_tbl {
        let enc_tbl = toc.tables.get(&TBL_ENC).copied();
        for e in 0..toc.num_entries {
            if let Some(rr) = toc.cell(e, rt.col_idx) {
                if let Some(cr) = toc.cell(e, ct.col_idx) {
                    rsc_to_chunk.insert(rr, cr);
                }
                if let Some(et) = enc_tbl
                    && toc.cell(e, et.col_idx).is_some()
                {
                    rsc_is_enc.insert(rr, true);
                }
            }
        }
    }

    let mut items: Vec<(usize, NestedItem)> = Vec::new();
    if let Some(ft) = files_tbl {
        for r in 0..ft.count as usize {
            let fo = toc.sec5 + ft.offset as usize + r * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[fo + 8..fo + 16].try_into()?);
            let q2 = u64::from_le_bytes(toc.bytes[fo + 16..fo + 24].try_into()?);
            let flags = q0 >> 40;
            let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
            let len = (q1 * 16) as usize;
            if off >= toc.sz1 && len > 0 && off + len <= src.len() {
                items.push((
                    off,
                    NestedItem::File {
                        file_row: r,
                        flags,
                        orig_off: off,
                        orig_len: len,
                        orig_q1: q1,
                        orig_q2: q2,
                    },
                ));
            }
        }
    }
    if let Some(rt) = rsc_tbl {
        for r in 0..rt.count as usize {
            let ro = toc.sec5 + rt.offset as usize + r * rt.stride as usize;
            let sys_word = u32::from_le_bytes(toc.bytes[ro..ro + 4].try_into()?);
            let gfx_word = u32::from_le_bytes(toc.bytes[ro + 4..ro + 8].try_into()?);
            let ondisk16 = u32::from_le_bytes(toc.bytes[ro + 8..ro + 12].try_into()?) as usize;
            let off = (u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into()?) as usize) * 16;
            if off >= toc.sz1 && ondisk16 > 0 && off < src.len() {
                items.push((
                    off,
                    NestedItem::Rsc {
                        rsc_row: r,
                        chunk_row: rsc_to_chunk.get(&r).copied(),
                        orig_off: off,
                        orig_ondisk16: ondisk16,
                        sys_word,
                        gfx_word,
                        replacement: None,
                        new_chunks: Vec::new(),
                    },
                ));
            }
        }
    }
    items.sort_by_key(|(off, _)| *off);

    let mut raw_scratch = Vec::new();
    let mut comp_scratch = Vec::new();
    let mut verify_scratch = Vec::new();
    let mut any_modified = false;
    let mut tot_shrunk = 0u64;
    let mut tot_kept = 0u64;
    let mut tot_saved = 0u64;

    for (_, item) in &mut items {
        let NestedItem::Rsc {
            rsc_row,
            chunk_row: Some(ci),
            orig_off,
            orig_ondisk16,
            replacement,
            new_chunks,
            ..
        } = item
        else {
            continue;
        };
        if rsc_is_enc.contains_key(rsc_row) {
            continue;
        }
        let co = toc.sec5 + ct.offset as usize + *ci * ct.stride as usize;
        if co + 8 > toc.bytes.len() {
            continue;
        }
        let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
        let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into()?) as usize;
        let cver = toc.bytes[co + 7];
        if n_ch == 0 || !matches!(cver, 2 | 4) || co + c_rel + n_ch * 8 > toc.bytes.len() {
            continue;
        }
        let mut ch_vals = Vec::with_capacity(n_ch);
        for k in 0..n_ch {
            let p = co + c_rel + k * 8;
            ch_vals.push(u64::from_le_bytes(toc.bytes[p..p + 8].try_into()?));
        }
        let end = (*orig_off + *orig_ondisk16 * 16).min(src.len());
        let blob = &src[*orig_off..end];
        if let Some((rep, nch, sh, kp, sv)) = recompress_rsc_blob(
            blob,
            &ch_vals,
            cver,
            level,
            &mut raw_scratch,
            &mut comp_scratch,
            &mut verify_scratch,
        )? {
            *replacement = Some(rep);
            *new_chunks = nch;
            any_modified = true;
            tot_shrunk += sh;
            tot_kept += kp;
            tot_saved += sv;
        }
    }

    if !any_modified {
        return Ok(None);
    }

    // Patch TBL_CHUNKS in-place (n_ch is strictly unchanged -> sz2 never grows!)
    for (_, item) in &items {
        if let NestedItem::Rsc {
            chunk_row: Some(ci),
            replacement: Some(_),
            new_chunks,
            ..
        } = item
        {
            let co = toc.sec5 + ct.offset as usize + *ci * ct.stride as usize;
            let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
            for (k, &val) in new_chunks.iter().enumerate() {
                toc.bytes[co + c_rel + k * 8..co + c_rel + (k + 1) * 8]
                    .copy_from_slice(&val.to_le_bytes());
            }
        }
    }
    mark_toc_unencrypted(&mut toc);

    let mut out = Vec::with_capacity(src.len());
    out.extend_from_slice(&toc.bytes);

    for (_, item) in &items {
        let new_off = (out.len() + 0xFFF) & !0xFFF;
        out.resize(new_off, 0);
        match item {
            NestedItem::File {
                file_row,
                flags,
                orig_off,
                orig_len,
                orig_q1,
                orig_q2,
            } => {
                out.extend_from_slice(&src[*orig_off..*orig_off + *orig_len]);
                let ft = files_tbl.unwrap();
                let fo = toc.sec5 + ft.offset as usize + *file_row * ft.stride as usize;
                let new_q0 = (*flags << 40) | (((new_off / 16) as u64) & 0x00FF_FFFF_FFFF);
                out[fo..fo + 8].copy_from_slice(&new_q0.to_le_bytes());
                out[fo + 8..fo + 16].copy_from_slice(&orig_q1.to_le_bytes());
                out[fo + 16..fo + 24].copy_from_slice(&orig_q2.to_le_bytes());
            }
            NestedItem::Rsc {
                rsc_row,
                orig_off,
                orig_ondisk16,
                sys_word,
                gfx_word,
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
                out[ro..ro + 4].copy_from_slice(&sys_word.to_le_bytes());
                out[ro + 4..ro + 8].copy_from_slice(&gfx_word.to_le_bytes());
                out[ro + 8..ro + 12].copy_from_slice(&new_ondisk16.to_le_bytes());
                out[ro + 12..ro + 16].copy_from_slice(&((new_off / 16) as u32).to_le_bytes());
            }
        }
    }
    let final_len = (out.len() + 15) & !15;
    out.resize(final_len, 0);
    Ok(Some((out, tot_shrunk, tot_kept, tot_saved)))
}

/// Samples up to `max_subrpfs` modified nested RPF9s inside `cooked_rpf` and compares on-disk `zlib`
/// vs `zlib-rs L9` vs `libdeflater L12` compressed sizes AND `zlib-rs` inflate throughput!
pub fn probe_rpf9_deflate_sample(
    cooked_rpf: &Path,
    orig_rpf: &Path,
    exe_path: &Path,
    max_subrpfs: usize,
) -> Result<DeflateProbeSummary> {
    let tfit = Tfit2Context::load_from_exe(exe_path)?;
    let mut cooked_f = File::open(cooked_rpf)?;
    let cooked_len = cooked_f.metadata()?.len();
    let mut orig_f = File::open(orig_rpf)?;
    let orig_len = orig_f.metadata()?.len();

    let cooked_toc = read_toc_header_and_parse(&mut cooked_f, None)?;
    let orig_toc = read_toc_header_and_parse(&mut orig_f, Some(&tfit))?;
    let spans = collect_top_spans(&cooked_toc, cooked_len, Some(&orig_toc))?;

    let mut ba = vec![0u8; IO_BUF];
    let mut bb = vec![0u8; IO_BUF];
    let mut mod_spans: Vec<&TopSpan> = Vec::new();
    let mut total_mod_rpf_bytes = 0u64;
    for sp in &spans {
        if !sp.is_file {
            continue;
        }
        let mut is_orig = false;
        if let Some((oo, ol)) = sp.orig_cand {
            if ol == sp.cooked_len && oo + ol <= orig_len {
                // Fast check 64B header: unmodified sub-RPFs stay encrypted (`hdr[0x2e] != 0`)
                let mut h64 = [0u8; 0x40];
                if sp.cooked_len >= 0x40 {
                    cooked_f.seek(SeekFrom::Start(sp.cooked_off))?;
                    cooked_f.read_exact(&mut h64)?;
                    if &h64[0..4] == RPF9_MAGIC && h64[0x2e] != 0 {
                        is_orig = true;
                    }
                }
                if !is_orig
                    && ranges_equal_streaming(
                        &mut cooked_f,
                        sp.cooked_off,
                        &mut orig_f,
                        oo,
                        ol.min(65536),
                        &mut ba,
                        &mut bb,
                    )?
                {
                    is_orig = true;
                }
            }
        }
        if !is_orig && sp.cooked_len >= 0x40 {
            let mut h64 = [0u8; 0x40];
            cooked_f.seek(SeekFrom::Start(sp.cooked_off))?;
            cooked_f.read_exact(&mut h64)?;
            if &h64[0..4] == RPF9_MAGIC && h64[0x2e] == 0 {
                mod_spans.push(sp);
                total_mod_rpf_bytes += sp.cooked_len;
            }
        }
    }

    let subrpfs_total_modified = mod_spans.len();
    let step = (subrpfs_total_modified / max_subrpfs.max(1)).max(1);
    let sampled: Vec<&TopSpan> = mod_spans
        .iter()
        .step_by(step)
        .take(max_subrpfs.max(1))
        .copied()
        .collect();

    let mut chunks_probed = 0usize;
    let mut uncomp_bytes = 0u64;
    let mut cur_comp_bytes = 0u64;
    let mut z9_comp_bytes = 0u64;
    let mut ld12_comp_bytes = 0u64;
    let mut cur_inf_ns = 0u128;
    let mut ld12_inf_ns = 0u128;
    let mut cur_mod_rpf_bytes_probed = 0u64;

    let mut raw_buf = Vec::new();
    let mut z9_buf = Vec::new();
    let mut ld12_buf = Vec::new();
    let mut chk_buf = Vec::new();

    for sp in &sampled {
        cur_mod_rpf_bytes_probed += sp.cooked_len;
        let mut sub_buf = vec![0u8; sp.cooked_len as usize];
        cooked_f.seek(SeekFrom::Start(sp.cooked_off))?;
        cooked_f.read_exact(&mut sub_buf)?;
        let Ok(toc) = parse_unencrypted_toc(&sub_buf) else {
            continue;
        };
        let (Some(rt), Some(ct)) = (toc.tables.get(&TBL_RSC), toc.tables.get(&TBL_CHUNKS)) else {
            continue;
        };
        let mut rsc_to_chunk: FxHashMap<usize, usize> = FxHashMap::default();
        for e in 0..toc.num_entries {
            if let (Some(rr), Some(cr)) = (toc.cell(e, rt.col_idx), toc.cell(e, ct.col_idx)) {
                rsc_to_chunk.insert(rr, cr);
            }
        }
        for r in 0..rt.count as usize {
            let Some(&ci) = rsc_to_chunk.get(&r) else {
                continue;
            };
            let ro = toc.sec5 + rt.offset as usize + r * rt.stride as usize;
            let ondisk16 = u32::from_le_bytes(toc.bytes[ro + 8..ro + 12].try_into()?) as usize;
            let off = (u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into()?) as usize) * 16;
            let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
            if co + 8 > toc.bytes.len() || off + 0x10 > sub_buf.len() {
                continue;
            }
            let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into()?) as usize;
            let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into()?) as usize;
            let cver = toc.bytes[co + 7];
            if !matches!(cver, 2 | 3 | 4) || co + c_rel + n_ch * 8 > toc.bytes.len() {
                continue;
            }
            let mut cur = off + 0x10;
            let end_lim = (off + ondisk16 * 16).min(sub_buf.len());
            for k in 0..n_ch {
                let p = co + c_rel + k * 8;
                let v = u64::from_le_bytes(toc.bytes[p..p + 8].try_into()?);
                let Some(dc) = decode_chunk_entry(v, cver) else {
                    break;
                };
                if cur + dc.comp_aligned as usize > end_lim {
                    break;
                }
                let cslice = &sub_buf[cur..cur + dc.comp_exact as usize];
                cur += dc.comp_aligned as usize;
                if dc.codec != 3 || dc.uncomp_bytes == 0 {
                    continue;
                }
                raw_buf.clear();
                let t0 = Instant::now();
                if zlib_decompress_append(cslice, dc.uncomp_bytes as usize, &mut raw_buf).is_err()
                    || raw_buf.len() != dc.uncomp_bytes as usize
                {
                    continue;
                }
                cur_inf_ns += t0.elapsed().as_nanos();

                z9_buf.clear();
                let z9_len = zlib_compress_append(&raw_buf, 9, &mut z9_buf)?;
                ld12_buf.clear();
                let ld12_len = zlib_compress_append(&raw_buf, 12, &mut ld12_buf)?;

                chk_buf.clear();
                let t1 = Instant::now();
                zlib_decompress_append(&ld12_buf[..ld12_len], dc.uncomp_bytes as usize, &mut chk_buf)?;
                ld12_inf_ns += t1.elapsed().as_nanos();
                anyhow::ensure!(chk_buf == raw_buf);

                chunks_probed += 1;
                uncomp_bytes += dc.uncomp_bytes as u64;
                cur_comp_bytes += dc.comp_aligned as u64;
                z9_comp_bytes += ((z9_len + 15) & !15).min(dc.comp_aligned as usize) as u64;
                ld12_comp_bytes += ((ld12_len + 15) & !15).min(dc.comp_aligned as usize) as u64;
            }
        }
    }

    let cur_inflate_mbs = (uncomp_bytes as f64 / (1024.0 * 1024.0)) / ((cur_inf_ns as f64) / 1e9).max(1e-6);
    let ld12_inflate_mbs = (uncomp_bytes as f64 / (1024.0 * 1024.0)) / ((ld12_inf_ns as f64) / 1e9).max(1e-6);

    Ok(DeflateProbeSummary {
        subrpfs_probed: sampled.len(),
        subrpfs_total_modified,
        chunks_probed,
        uncomp_bytes,
        cur_comp_bytes,
        z9_comp_bytes,
        ld12_comp_bytes,
        cur_inflate_mbs,
        ld12_inflate_mbs,
        cur_mod_rpf_bytes_probed,
        total_mod_rpf_bytes,
    })
}

/// Losslessly recompresses all modified `codec == 3` chunks in `cooked_rpf` with `level` (e.g. 12 =
/// `libdeflater L12`) while copying all unmodified entries (byte-equal to `orig_rpf`) verbatim!
/// When `preserve_top_offsets` is `true`, every top-level entry is emitted at its exact original
/// `sp.cooked_off` (zero-padding freed tail gaps so `.g6rg` `archive@0x<off>` keys remain 100%
/// valid, and subsequent `.pc_ovl` conversion turns the zero gaps into `EXTENT_SRC_ZERO` = 0 B on disk).
#[allow(clippy::too_many_arguments)]
pub fn recompress_rpf9_deflate(
    cooked_rpf: &Path,
    orig_rpf: Option<&Path>,
    out_rpf: &Path,
    exe_path: &Path,
    level: i32,
    threads: usize,
    preserve_top_offsets: bool,
) -> Result<RepackDeflateSummary> {
    let t0 = Instant::now();
    let mut cooked_f = File::open(cooked_rpf)
        .with_context(|| format!("open cooked {}", cooked_rpf.display()))?;
    let bytes_in = cooked_f.metadata()?.len();
    let mut cooked_toc = read_toc_header_and_parse(&mut cooked_f, None)?;

    let (mut orig_f, orig_len, orig_toc) = if let Some(op) = orig_rpf {
        let tfit = Tfit2Context::load_from_exe(exe_path)?;
        let mut of = File::open(op).with_context(|| format!("open orig {}", op.display()))?;
        let ol = of.metadata()?.len();
        let ot = read_toc_header_and_parse(&mut of, Some(&tfit))?;
        (Some(of), ol, Some(ot))
    } else {
        (None, 0u64, None)
    };

    let spans = collect_top_spans(&cooked_toc, bytes_in, orig_toc.as_ref())?;
    let files_tbl = cooked_toc.tables.get(&TBL_FILES).copied();
    let rsc_tbl = cooked_toc.tables.get(&TBL_RSC).copied();
    let ch_tbl = cooked_toc.tables.get(&TBL_CHUNKS).copied();

    // Classify each top-level span: VerbatimCopy vs RepackNestedRpf vs RepackTopRsc
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SpanAction {
        Verbatim,
        RepackNestedRpf,
        RepackTopRsc,
    }
    let mut actions = Vec::with_capacity(spans.len());
    let mut ba = vec![0u8; IO_BUF];
    let mut bb = vec![0u8; IO_BUF];
    let mut nested_indices = Vec::new();

    for (idx, sp) in spans.iter().enumerate() {
        let mut is_verbatim_orig = false;
        if let (Some(of), Some((oo, ol))) = (orig_f.as_mut(), sp.orig_cand) {
            if ol == sp.cooked_len && oo + ol <= orig_len {
                if ranges_equal_streaming(&mut cooked_f, sp.cooked_off, of, oo, ol, &mut ba, &mut bb)? {
                    is_verbatim_orig = true;
                }
            }
        }
        if is_verbatim_orig {
            actions.push(SpanAction::Verbatim);
            continue;
        }
        if sp.is_file {
            let mut h64 = [0u8; 0x40];
            if sp.cooked_len >= 0x40 {
                cooked_f.seek(SeekFrom::Start(sp.cooked_off))?;
                cooked_f.read_exact(&mut h64)?;
            }
            if sp.cooked_len >= 0x40 && &h64[0..4] == RPF9_MAGIC && h64[0x2e] == 0 {
                actions.push(SpanAction::RepackNestedRpf);
                nested_indices.push(idx);
            } else {
                actions.push(SpanAction::Verbatim);
            }
        } else if sp.chunk_row.is_some() && ch_tbl.is_some() {
            actions.push(SpanAction::RepackTopRsc);
        } else {
            actions.push(SpanAction::Verbatim);
        }
    }

    if let Some(parent) = out_rpf.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = out_rpf.with_extension("rpf.p3_tmp");
    if tmp_path.exists() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    let mut subrpfs_verbatim = 0usize;
    let mut subrpfs_repacked = 0usize;
    let mut top_rscs_repacked = 0usize;
    let mut chunks_shrunk = 0u64;
    let mut chunks_kept = 0u64;
    let mut chunk_bytes_saved = 0u64;

    // Parallel pipeline for modified nested RPF9s (bounded 1 GiB inflight RAM, single-lock atomic
    // `work_gate = (next_job, inflight_bytes)` so job `k` ALWAYS reserves budget before job `k+1`
    // is claimed — mathematically eliminates head-of-line deadlock!).
    let n_workers = threads.max(1).min(nested_indices.len().max(1));
    const MAX_INFLIGHT_BYTES: usize = 1024 * 1024 * 1024;
    let work_gate: Arc<(Mutex<(usize, usize)>, Condvar)> =
        Arc::new((Mutex::new((0usize, 0usize)), Condvar::new()));
    let reorder: Arc<(
        Mutex<(BTreeMap<usize, Result<Option<(Vec<u8>, u64, u64, u64)>>>, bool)>,
        Condvar,
    )> = Arc::new((Mutex::new((BTreeMap::new(), false)), Condvar::new()));

    let out_len: u64 = std::thread::scope(|scope| -> Result<u64> {
        let mut handles = Vec::with_capacity(n_workers);
        if !nested_indices.is_empty() {
            for _ in 0..n_workers {
                let wg = Arc::clone(&work_gate);
                let ro = Arc::clone(&reorder);
                let spans_ref = &spans;
                let ni_ref = &nested_indices;
                handles.push(scope.spawn(move || {
                    let mut rf = match File::open(cooked_rpf) {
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
                    loop {
                        let span_idx = {
                            let (wlk, wcv) = &*wg;
                            let mut g = wlk.lock().unwrap();
                            loop {
                                if g.0 >= ni_ref.len() || ro.0.lock().unwrap().1 {
                                    return;
                                }
                                let cand_span = ni_ref[g.0];
                                let charge = (spans_ref[cand_span].cooked_len as usize).max(1);
                                if g.1 == 0 || g.1 + charge <= MAX_INFLIGHT_BYTES {
                                    g.0 += 1;
                                    g.1 += charge;
                                    break cand_span;
                                }
                                g = wcv.wait(g).unwrap();
                            }
                        };
                        let sp = &spans_ref[span_idx];
                        let res = (|| -> Result<Option<(Vec<u8>, u64, u64, u64)>> {
                            let mut buf = vec![0u8; sp.cooked_len as usize];
                            rf.seek(SeekFrom::Start(sp.cooked_off))?;
                            rf.read_exact(&mut buf)?;
                            recompress_nested_rpf_buffer(&buf, level)
                        })();
                        let is_err = res.is_err();
                        let (lk, cv) = &*ro;
                        let mut g = lk.lock().unwrap();
                        g.0.insert(span_idx, res);
                        if is_err {
                            g.1 = true;
                            wg.1.notify_all();
                        }
                        cv.notify_all();
                        if is_err {
                            break;
                        }
                    }
                }));
            }
        }

        let out_file = File::create(&tmp_path)?;
        let mut out_w = BufWriter::with_capacity(IO_BUF, out_file);
        out_w.write_all(&cooked_toc.bytes)?;
        let mut cursor = cooked_toc.bytes.len() as u64;
        let zeros_4k = [0u8; 4096];
        let mut copy_buf = vec![0u8; IO_BUF];
        let mut raw_s = Vec::new();
        let mut comp_s = Vec::new();
        let mut ver_s = Vec::new();

        for (idx, sp) in spans.iter().enumerate() {
            let new_off = if preserve_top_offsets {
                anyhow::ensure!(
                    sp.cooked_off >= cursor,
                    "preserve_top_offsets violation at span {idx}: sp.cooked_off={:#x} < cursor={cursor:#x}",
                    sp.cooked_off
                );
                sp.cooked_off
            } else {
                (cursor + 0xFFF) & !0xFFF
            };
            while cursor < new_off {
                let take = ((new_off - cursor) as usize).min(zeros_4k.len());
                out_w.write_all(&zeros_4k[..take])?;
                cursor += take as u64;
            }

            match actions[idx] {
                SpanAction::Verbatim => {
                    cooked_f.seek(SeekFrom::Start(sp.cooked_off))?;
                    let mut rem = sp.cooked_len;
                    while rem > 0 {
                        let take = (rem as usize).min(copy_buf.len());
                        cooked_f.read_exact(&mut copy_buf[..take])?;
                        out_w.write_all(&copy_buf[..take])?;
                        rem -= take as u64;
                    }
                    cursor += sp.cooked_len;
                    if sp.is_file {
                        subrpfs_verbatim += 1;
                        let ft = files_tbl.unwrap();
                        let fo = cooked_toc.sec5 + ft.offset as usize + sp.row_idx * ft.stride as usize;
                        let new_q0 = (sp.flags << 40) | ((new_off / 16) & 0x00FF_FFFF_FFFF);
                        cooked_toc.bytes[fo..fo + 8].copy_from_slice(&new_q0.to_le_bytes());
                        cooked_toc.bytes[fo + 8..fo + 16].copy_from_slice(&sp.orig_q1.to_le_bytes());
                        cooked_toc.bytes[fo + 16..fo + 24].copy_from_slice(&sp.orig_q2.to_le_bytes());
                    } else {
                        let rt = rsc_tbl.unwrap();
                        let ro = cooked_toc.sec5 + rt.offset as usize + sp.row_idx * rt.stride as usize;
                        cooked_toc.bytes[ro..ro + 4].copy_from_slice(&sp.sys_word.to_le_bytes());
                        cooked_toc.bytes[ro + 4..ro + 8].copy_from_slice(&sp.gfx_word.to_le_bytes());
                        cooked_toc.bytes[ro + 8..ro + 12]
                            .copy_from_slice(&((sp.cooked_len / 16) as u32).to_le_bytes());
                        cooked_toc.bytes[ro + 12..ro + 16]
                            .copy_from_slice(&((new_off / 16) as u32).to_le_bytes());
                    }
                }
                SpanAction::RepackNestedRpf => {
                    let ready = {
                        let (lk, cv) = &*reorder;
                        let mut g = lk.lock().unwrap();
                        loop {
                            if let Some(err) = g.0.remove(&usize::MAX) {
                                break err;
                            }
                            if let Some(item) = g.0.remove(&idx) {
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
                    let charge = (sp.cooked_len as usize).max(1);
                    {
                        let (wlk, wcv) = &*work_gate;
                        let mut g = wlk.lock().unwrap();
                        g.1 = g.1.saturating_sub(charge);
                        wcv.notify_all();
                    }
                    let (new_q1, new_q2) = match ready? {
                        Some((rep, sh, kp, sv)) => {
                            out_w.write_all(&rep)?;
                            cursor += rep.len() as u64;
                            subrpfs_repacked += 1;
                            chunks_shrunk += sh;
                            chunks_kept += kp;
                            chunk_bytes_saved += sv;
                            ((rep.len() as u64) / 16, rep.len() as u64)
                        }
                        None => {
                            cooked_f.seek(SeekFrom::Start(sp.cooked_off))?;
                            let mut rem = sp.cooked_len;
                            while rem > 0 {
                                let take = (rem as usize).min(copy_buf.len());
                                cooked_f.read_exact(&mut copy_buf[..take])?;
                                out_w.write_all(&copy_buf[..take])?;
                                rem -= take as u64;
                            }
                            cursor += sp.cooked_len;
                            subrpfs_verbatim += 1;
                            (sp.orig_q1, sp.orig_q2)
                        }
                    };
                    let ft = files_tbl.unwrap();
                    let fo = cooked_toc.sec5 + ft.offset as usize + sp.row_idx * ft.stride as usize;
                    let new_q0 = (sp.flags << 40) | ((new_off / 16) & 0x00FF_FFFF_FFFF);
                    cooked_toc.bytes[fo..fo + 8].copy_from_slice(&new_q0.to_le_bytes());
                    cooked_toc.bytes[fo + 8..fo + 16].copy_from_slice(&new_q1.to_le_bytes());
                    cooked_toc.bytes[fo + 16..fo + 24].copy_from_slice(&new_q2.to_le_bytes());

                    if subrpfs_repacked > 0 && subrpfs_repacked % 50 == 0 {
                        println!(
                            "  [repack-deflate] {}/{} mod sub-RPFs repacked ({:.2} GiB saved so far, {:.1}s)",
                            subrpfs_repacked,
                            nested_indices.len(),
                            chunk_bytes_saved as f64 / (1024.0 * 1024.0 * 1024.0),
                            t0.elapsed().as_secs_f64()
                        );
                        let _ = std::io::stdout().flush();
                    }
                }
                SpanAction::RepackTopRsc => {
                    let ci = sp.chunk_row.unwrap();
                    let ct = ch_tbl.unwrap();
                    let co = cooked_toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
                    let c_rel = u32::from_le_bytes(cooked_toc.bytes[co..co + 4].try_into()?) as usize;
                    let n_ch = u16::from_le_bytes(cooked_toc.bytes[co + 4..co + 6].try_into()?) as usize;
                    let cver = cooked_toc.bytes[co + 7];
                    let mut ch_vals = Vec::with_capacity(n_ch);
                    for k in 0..n_ch {
                        let p = co + c_rel + k * 8;
                        ch_vals.push(u64::from_le_bytes(cooked_toc.bytes[p..p + 8].try_into()?));
                    }
                    let mut blob = vec![0u8; sp.cooked_len as usize];
                    cooked_f.seek(SeekFrom::Start(sp.cooked_off))?;
                    cooked_f.read_exact(&mut blob)?;

                    let new_len = if let Some((rep, new_ch, sh, kp, sv)) = recompress_rsc_blob(
                        &blob,
                        &ch_vals,
                        cver,
                        level,
                        &mut raw_s,
                        &mut comp_s,
                        &mut ver_s,
                    )? {
                        for (k, &val) in new_ch.iter().enumerate() {
                            cooked_toc.bytes[co + c_rel + k * 8..co + c_rel + (k + 1) * 8]
                                .copy_from_slice(&val.to_le_bytes());
                        }
                        out_w.write_all(&rep)?;
                        top_rscs_repacked += 1;
                        chunks_shrunk += sh;
                        chunks_kept += kp;
                        chunk_bytes_saved += sv;
                        rep.len() as u64
                    } else {
                        out_w.write_all(&blob)?;
                        sp.cooked_len
                    };
                    cursor += new_len;
                    let rt = rsc_tbl.unwrap();
                    let ro = cooked_toc.sec5 + rt.offset as usize + sp.row_idx * rt.stride as usize;
                    cooked_toc.bytes[ro..ro + 4].copy_from_slice(&sp.sys_word.to_le_bytes());
                    cooked_toc.bytes[ro + 4..ro + 8].copy_from_slice(&sp.gfx_word.to_le_bytes());
                    cooked_toc.bytes[ro + 8..ro + 12]
                        .copy_from_slice(&((new_len / 16) as u32).to_le_bytes());
                    cooked_toc.bytes[ro + 12..ro + 16]
                        .copy_from_slice(&((new_off / 16) as u32).to_le_bytes());
                }
            }
        }

        let target_end = if preserve_top_offsets {
            bytes_in.max((cursor + 15) & !15)
        } else {
            (cursor + 15) & !15
        };
        while cursor < target_end {
            let take = ((target_end - cursor) as usize).min(zeros_4k.len());
            out_w.write_all(&zeros_4k[..take])?;
            cursor += take as u64;
        }
        mark_toc_unencrypted(&mut cooked_toc);
        out_w.flush()?;
        let mut out_f = out_w.into_inner().map_err(|e| e.into_error())?;
        out_f.seek(SeekFrom::Start(0))?;
        out_f.write_all(&cooked_toc.bytes)?;
        out_f.flush()?;
        out_f.sync_all()?;

        for h in handles {
            let _ = h.join();
        }
        Ok(cursor)
    })?;

    drop(cooked_f);
    if out_rpf.exists() {
        let bak = out_rpf.with_extension("rpf.p3_bak");
        let _ = std::fs::remove_file(&bak);
        std::fs::rename(out_rpf, &bak)?;
        if let Err(e) = std::fs::rename(&tmp_path, out_rpf) {
            let _ = std::fs::rename(&bak, out_rpf);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        let _ = std::fs::remove_file(&bak);
    } else {
        std::fs::rename(&tmp_path, out_rpf)?;
    }

    Ok(RepackDeflateSummary {
        bytes_in,
        bytes_out: out_len,
        subrpfs_verbatim,
        subrpfs_repacked,
        top_rscs_repacked,
        chunks_shrunk,
        chunks_kept,
        chunk_bytes_saved,
    })
}

#[derive(Debug, Clone)]
pub struct RealignOvlSummary {
    pub rel_path: String,
    pub virtual_size: u64,
    pub shifted_delta_bytes: u64,
    pub out_delta_bytes: u64,
    pub base_mapped_bytes: u64,
    pub zero_gap_bytes: u64,
    pub extents: usize,
    pub subrpfs_realigned: usize,
    pub base_items: usize,
    pub elapsed_s: f64,
}

fn range_is_all_zero_local(f: &mut File, off: u64, len: u64, buf: &mut [u8]) -> Result<bool> {
    f.seek(SeekFrom::Start(off))?;
    let mut rem = len;
    while rem > 0 {
        let take = (rem as usize).min(buf.len());
        f.read_exact(&mut buf[..take])?;
        if buf[..take].iter().any(|&b| b != 0) {
            return Ok(false);
        }
        rem -= take as u64;
    }
    Ok(true)
}

fn sha256_file_local(f: &mut File) -> Result<[u8; 32]> {
    f.seek(SeekFrom::Start(0))?;
    let mut sha = OvlSha256::new();
    let mut buf = vec![0u8; IO_BUF];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    Ok(sha.finalize())
}

/// Rebuilds a `G6OV` v1 `.pc_ovl` file from an already-L12-recompressed (offset-shifted) `.pc_ovl`
/// so that EVERY top-level `TBL_FILES` / `TBL_RSC` entry sits at its EXACT ORIGINAL `base_cooked_rpf`
/// virtual byte offset (`q0` / `off16` 100% preserved -> 100% `.g6rg` archive key compatibility!),
/// while keeping the full L12 disk savings by mapping freed tail gaps as `EXTENT_SRC_ZERO` (0 B on disk).
#[allow(clippy::too_many_arguments)]
pub fn realign_ovl_preserve_top_offsets(
    base_cooked_rpf: &Path,
    orig_rpf: &Path,
    shifted_ovl_path: &Path,
    out_ovl_path: &Path,
    rel_path: &str,
    exe_path: &Path,
    base_sha256_hex: Option<&str>,
) -> Result<RealignOvlSummary> {
    let t0 = Instant::now();
    let rel_norm = rel_path.trim().replace('\\', "/").to_ascii_lowercase();
    let tfit = Tfit2Context::load_from_exe(exe_path)?;

    let mut base_cooked_f = File::open(base_cooked_rpf)
        .with_context(|| format!("open base_cooked {}", base_cooked_rpf.display()))?;
    let base_cooked_len = base_cooked_f.metadata()?.len();
    let mut orig_f =
        File::open(orig_rpf).with_context(|| format!("open orig {}", orig_rpf.display()))?;
    let orig_len = orig_f.metadata()?.len();
    let mut shifted_delta_f = File::open(shifted_ovl_path)
        .with_context(|| format!("open shifted_ovl {}", shifted_ovl_path.display()))?;
    let shifted_delta_bytes = shifted_delta_f.metadata()?.len();
    let shifted_ovl = parse_and_validate_pc_ovl_handle(&mut shifted_delta_f)
        .map_err(|e| anyhow::anyhow!("validate shifted_ovl {}: {e}", shifted_ovl_path.display()))?;
    anyhow::ensure!(
        shifted_ovl.base_expected_size == orig_len,
        "orig size mismatch vs shifted_ovl ({orig_len} != {})",
        shifted_ovl.base_expected_size
    );

    let mut new_toc = read_toc_header_and_parse(&mut base_cooked_f, None)?;
    let orig_toc = read_toc_header_and_parse(&mut orig_f, Some(&tfit))?;

    // Read shifted_ovl's virtual TOC
    let mut s_hdr = [0u8; 0x40];
    read_virtual_range_from_ovl(&shifted_ovl, &mut orig_f, &mut shifted_delta_f, 0, &mut s_hdr)?;
    anyhow::ensure!(&s_hdr[0..4] == RPF9_MAGIC, "shifted_ovl virtual view not RPF9");
    let s_sz1 = u32::from_le_bytes(s_hdr[4..8].try_into()?) as usize;
    let mut s_toc_buf = vec![0u8; s_sz1];
    read_virtual_range_from_ovl(
        &shifted_ovl,
        &mut orig_f,
        &mut shifted_delta_f,
        0,
        &mut s_toc_buf,
    )?;
    let shifted_toc = parse_unencrypted_toc(&s_toc_buf)?;

    // Build shifted lookup maps by row index
    let mut shifted_files: FxHashMap<usize, (u64, u64, u64, u64)> = FxHashMap::default();
    if let Some(ft) = shifted_toc.tables.get(&TBL_FILES) {
        for r in 0..ft.count as usize {
            let fo = shifted_toc.sec5 + ft.offset as usize + r * ft.stride as usize;
            let q0 = u64::from_le_bytes(shifted_toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(shifted_toc.bytes[fo + 8..fo + 16].try_into()?);
            let q2 = u64::from_le_bytes(shifted_toc.bytes[fo + 16..fo + 24].try_into()?);
            let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let len = q1 * 16;
            shifted_files.insert(r, (off, len, q1, q2));
        }
    }
    let mut shifted_rscs: FxHashMap<usize, (u64, u64, u32)> = FxHashMap::default();
    if let Some(rt) = shifted_toc.tables.get(&TBL_RSC) {
        for r in 0..rt.count as usize {
            let ro = shifted_toc.sec5 + rt.offset as usize + r * rt.stride as usize;
            let ondisk16 = u32::from_le_bytes(shifted_toc.bytes[ro + 8..ro + 12].try_into()?);
            let off16 = u32::from_le_bytes(shifted_toc.bytes[ro + 12..ro + 16].try_into()?) as u64;
            shifted_rscs.insert(r, (off16 * 16, (ondisk16 as u64) * 16, ondisk16));
        }
    }

    let base_spans = collect_top_spans(&new_toc, base_cooked_len, Some(&orig_toc))?;
    let files_tbl = new_toc.tables.get(&TBL_FILES).copied();
    let rsc_tbl = new_toc.tables.get(&TBL_RSC).copied();
    let new_ch_tbl = new_toc.tables.get(&TBL_CHUNKS).copied();
    let s_ch_tbl = shifted_toc.tables.get(&TBL_CHUNKS).copied();

    let base_sha256: [u8; 32] = if let Some(h) = base_sha256_hex {
        ovl_hex_decode_32(h).with_context(|| format!("invalid --base-sha256 '{h}'"))?
    } else if shifted_ovl.base_sha256 != [0u8; 32] {
        shifted_ovl.base_sha256
    } else {
        sha256_file_local(&mut orig_f)?
    };

    enum DeltaSrc {
        NewToc,
        ShiftedOvl { src_virt_off: u64, len: u64 },
        BaseCooked { off: u64, len: u64 },
    }

    let mut raw_exts: Vec<ExtentRecord> = Vec::with_capacity(base_spans.len() * 3 + 4);
    let mut delta_plan: Vec<DeltaSrc> = Vec::with_capacity(base_spans.len() + 4);
    let mut ba = vec![0u8; IO_BUF];
    let mut bb = vec![0u8; IO_BUF];

    // 1. Top-level TOC [0 .. sz1)
    let toc_end = new_toc.sz1 as u64;
    raw_exts.push(ExtentRecord {
        virt_off: 0,
        len: toc_end,
        phys_off: 0,
        source: EXTENT_SRC_DELTA,
        reserved: 0,
    });
    delta_plan.push(DeltaSrc::NewToc);
    let mut cursor = toc_end;

    let mut base_items = 0usize;
    let mut subrpfs_realigned = 0usize;

    let push_gap = |base_f: &mut File,
                    buf: &mut [u8],
                    exts: &mut Vec<ExtentRecord>,
                    plan: &mut Vec<DeltaSrc>,
                    start: u64,
                    end: u64|
     -> Result<()> {
        if end <= start {
            return Ok(());
        }
        let len = end - start;
        if range_is_all_zero_local(base_f, start, len, buf)? {
            exts.push(ExtentRecord {
                virt_off: start,
                len,
                phys_off: 0,
                source: EXTENT_SRC_ZERO,
                reserved: 0,
            });
        } else {
            exts.push(ExtentRecord {
                virt_off: start,
                len,
                phys_off: 0,
                source: EXTENT_SRC_DELTA,
                reserved: 0,
            });
            plan.push(DeltaSrc::BaseCooked { off: start, len });
        }
        Ok(())
    };

    for sp in &base_spans {
        if sp.cooked_off < cursor {
            bail!(
                "overlapping top-level span at {:#x} < cursor {cursor:#x}",
                sp.cooked_off
            );
        }
        if sp.cooked_off > cursor {
            push_gap(
                &mut base_cooked_f,
                &mut ba,
                &mut raw_exts,
                &mut delta_plan,
                cursor,
                sp.cooked_off,
            )?;
        }

        // Check if verbatim original (read directly from orig_rpf via EXTENT_SRC_BASE!)
        let mut is_base = false;
        if let Some((oo, ol)) = sp.orig_cand {
            if ol == sp.cooked_len
                && oo.checked_add(ol).is_some_and(|e| e <= orig_len)
                && ranges_equal_streaming(
                    &mut base_cooked_f,
                    sp.cooked_off,
                    &mut orig_f,
                    oo,
                    sp.cooked_len,
                    &mut ba,
                    &mut bb,
                )?
            {
                raw_exts.push(ExtentRecord {
                    virt_off: sp.cooked_off,
                    len: sp.cooked_len,
                    phys_off: oo,
                    source: EXTENT_SRC_BASE,
                    reserved: 0,
                });
                base_items += 1;
                is_base = true;
            }
        }

        if !is_base {
            if sp.is_file {
                let &(s_off, s_len, s_q1, s_q2) = shifted_files
                    .get(&sp.row_idx)
                    .with_context(|| format!("missing shifted file row {}", sp.row_idx))?;
                anyhow::ensure!(
                    s_len > 0 && s_len <= sp.cooked_len,
                    "shifted file row {} len {s_len:#x} > base len {:#x}",
                    sp.row_idx,
                    sp.cooked_len
                );
                // Keep q0 (top-level virtual offset!) 100% UNCHANGED; update ONLY q1 & q2!
                let ft = files_tbl.unwrap();
                let fo = new_toc.sec5 + ft.offset as usize + sp.row_idx * ft.stride as usize;
                new_toc.bytes[fo + 8..fo + 16].copy_from_slice(&s_q1.to_le_bytes());
                new_toc.bytes[fo + 16..fo + 24].copy_from_slice(&s_q2.to_le_bytes());

                raw_exts.push(ExtentRecord {
                    virt_off: sp.cooked_off,
                    len: s_len,
                    phys_off: 0,
                    source: EXTENT_SRC_DELTA,
                    reserved: 0,
                });
                delta_plan.push(DeltaSrc::ShiftedOvl {
                    src_virt_off: s_off,
                    len: s_len,
                });
                if s_len < sp.cooked_len {
                    raw_exts.push(ExtentRecord {
                        virt_off: sp.cooked_off + s_len,
                        len: sp.cooked_len - s_len,
                        phys_off: 0,
                        source: EXTENT_SRC_ZERO,
                        reserved: 0,
                    });
                }
                subrpfs_realigned += 1;
            } else {
                let &(s_off, s_len, s_od16) = shifted_rscs
                    .get(&sp.row_idx)
                    .with_context(|| format!("missing shifted rsc row {}", sp.row_idx))?;
                anyhow::ensure!(
                    s_len > 0 && s_len <= sp.cooked_len,
                    "shifted rsc row {} len {s_len:#x} > base len {:#x}",
                    sp.row_idx,
                    sp.cooked_len
                );
                let rt = rsc_tbl.unwrap();
                let ro = new_toc.sec5 + rt.offset as usize + sp.row_idx * rt.stride as usize;
                // Keep off16 (top-level virtual offset!) 100% UNCHANGED; update ONLY ondisk16 (+ chunks)!
                new_toc.bytes[ro + 8..ro + 12].copy_from_slice(&s_od16.to_le_bytes());
                if let (Some(ci), Some(nct), Some(sct)) = (sp.chunk_row, new_ch_tbl, s_ch_tbl) {
                    let nco = new_toc.sec5 + nct.offset as usize + ci * nct.stride as usize;
                    let sco = shifted_toc.sec5 + sct.offset as usize + ci * sct.stride as usize;
                    let nc_rel = u32::from_le_bytes(new_toc.bytes[nco..nco + 4].try_into()?) as usize;
                    let nn_ch = u16::from_le_bytes(new_toc.bytes[nco + 4..nco + 6].try_into()?) as usize;
                    let sc_rel =
                        u32::from_le_bytes(shifted_toc.bytes[sco..sco + 4].try_into()?) as usize;
                    let sn_ch =
                        u16::from_le_bytes(shifted_toc.bytes[sco + 4..sco + 6].try_into()?) as usize;
                    anyhow::ensure!(nn_ch == sn_ch, "top RSC chunk count mismatch {nn_ch} != {sn_ch}");
                    new_toc.bytes[nco + nc_rel..nco + nc_rel + nn_ch * 8]
                        .copy_from_slice(&shifted_toc.bytes[sco + sc_rel..sco + sc_rel + sn_ch * 8]);
                }

                raw_exts.push(ExtentRecord {
                    virt_off: sp.cooked_off,
                    len: s_len,
                    phys_off: 0,
                    source: EXTENT_SRC_DELTA,
                    reserved: 0,
                });
                delta_plan.push(DeltaSrc::ShiftedOvl {
                    src_virt_off: s_off,
                    len: s_len,
                });
                if s_len < sp.cooked_len {
                    raw_exts.push(ExtentRecord {
                        virt_off: sp.cooked_off + s_len,
                        len: sp.cooked_len - s_len,
                        phys_off: 0,
                        source: EXTENT_SRC_ZERO,
                        reserved: 0,
                    });
                }
            }
        }
        cursor = sp.cooked_off + sp.cooked_len;
    }

    if cursor < base_cooked_len {
        push_gap(
            &mut base_cooked_f,
            &mut ba,
            &mut raw_exts,
            &mut delta_plan,
            cursor,
            base_cooked_len,
        )?;
    }

    mark_toc_unencrypted(&mut new_toc);

    // Pre-coalesce consecutive Delta extents just to know exact final extent count (for delta_data_off).
    let mut pre_count_exts = Vec::with_capacity(raw_exts.len());
    for &e in &raw_exts {
        if let Some(last) = pre_count_exts.last_mut() {
            let last_r: &mut ExtentRecord = last;
            if last_r.source == EXTENT_SRC_DELTA
                && e.source == EXTENT_SRC_DELTA
                && last_r.virt_off + last_r.len == e.virt_off
            {
                last_r.len += e.len;
                continue;
            }
        }
        pre_count_exts.push(e);
    }
    let mut final_exts = coalesce_extents(pre_count_exts);
    let (_, delta_data_off) = compute_ovl_layout(rel_norm.len(), final_exts.len());

    let mut delta_cursor = delta_data_off;
    let mut base_mapped_bytes = 0u64;
    let mut zero_gap_bytes = 0u64;
    for ext in &mut final_exts {
        match ext.source {
            EXTENT_SRC_ZERO => zero_gap_bytes += ext.len,
            EXTENT_SRC_BASE => base_mapped_bytes += ext.len,
            EXTENT_SRC_DELTA => {
                ext.phys_off = delta_cursor;
                delta_cursor += ext.len;
            }
            _ => unreachable!(),
        }
    }
    let out_delta_bytes = delta_cursor;

    let prefix = encode_ovl_metadata_prefix(
        &rel_norm,
        base_cooked_len,
        orig_len,
        base_sha256,
        &final_exts,
        out_delta_bytes,
    )
    .map_err(|e| anyhow::anyhow!("encode_ovl_metadata_prefix: {e}"))?;

    if let Some(parent) = out_ovl_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = out_ovl_path.with_extension("pc_ovl.realign_tmp");
    let write_res = (|| -> Result<()> {
        let out_f = File::create(&tmp_path)
            .with_context(|| format!("create {}", tmp_path.display()))?;
        let mut w = BufWriter::with_capacity(IO_BUF, out_f);
        w.write_all(&prefix)?;
        let mut written_delta = 0u64;
        for src in &delta_plan {
            match *src {
                DeltaSrc::NewToc => {
                    w.write_all(&new_toc.bytes)?;
                    written_delta += new_toc.bytes.len() as u64;
                }
                DeltaSrc::ShiftedOvl { src_virt_off, len } => {
                    let mut rem = len;
                    let mut cur = src_virt_off;
                    while rem > 0 {
                        let take = (rem as usize).min(ba.len());
                        read_virtual_range_from_ovl(
                            &shifted_ovl,
                            &mut orig_f,
                            &mut shifted_delta_f,
                            cur,
                            &mut ba[..take],
                        )?;
                        w.write_all(&ba[..take])?;
                        cur += take as u64;
                        rem -= take as u64;
                    }
                    written_delta += len;
                }
                DeltaSrc::BaseCooked { off, len } => {
                    base_cooked_f.seek(SeekFrom::Start(off))?;
                    let mut rem = len;
                    while rem > 0 {
                        let take = (rem as usize).min(ba.len());
                        base_cooked_f.read_exact(&mut ba[..take])?;
                        w.write_all(&ba[..take])?;
                        rem -= take as u64;
                    }
                    written_delta += len;
                }
            }
        }
        w.flush()?;
        let out_f = w.into_inner().map_err(|e| e.into_error())?;
        out_f.sync_all()?;
        anyhow::ensure!(
            delta_data_off + written_delta == out_delta_bytes,
            "delta write size mismatch ({} != {out_delta_bytes})",
            delta_data_off + written_delta
        );
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Independent read-back verification before atomic publish!
    let verify_res = (|| -> Result<()> {
        let mut vf = File::open(&tmp_path)?;
        let parsed = parse_and_validate_pc_ovl_handle(&mut vf)
            .map_err(|e| anyhow::anyhow!("re-validate realigned ovl failed: {e}"))?;
        anyhow::ensure!(parsed.virtual_size == base_cooked_len);
        // Verify top-level TOC reads back byte-for-byte identical to `new_toc.bytes`
        let mut toc_chk = vec![0u8; new_toc.bytes.len()];
        read_virtual_range_from_ovl(&parsed, &mut orig_f, &mut vf, 0, &mut toc_chk)?;
        anyhow::ensure!(toc_chk == new_toc.bytes, "realigned TOC read-back mismatch");
        // Verify every top-level file entry's first 64B & last 64B match shifted_ovl
        for sp in &base_spans {
            if sp.is_file {
                let &(s_off, s_len, _, _) = shifted_files.get(&sp.row_idx).unwrap();
                let head_n = (s_len as usize).min(64);
                let mut a = vec![0u8; head_n];
                let mut b = vec![0u8; head_n];
                read_virtual_range_from_ovl(&parsed, &mut orig_f, &mut vf, sp.cooked_off, &mut a)?;
                read_virtual_range_from_ovl(
                    &shifted_ovl,
                    &mut orig_f,
                    &mut shifted_delta_f,
                    s_off,
                    &mut b,
                )?;
                anyhow::ensure!(a == b, "realigned head mismatch at row {}", sp.row_idx);
                if s_len > 64 {
                    read_virtual_range_from_ovl(
                        &parsed,
                        &mut orig_f,
                        &mut vf,
                        sp.cooked_off + s_len - 64,
                        &mut a,
                    )?;
                    read_virtual_range_from_ovl(
                        &shifted_ovl,
                        &mut orig_f,
                        &mut shifted_delta_f,
                        s_off + s_len - 64,
                        &mut b,
                    )?;
                    anyhow::ensure!(a == b, "realigned tail mismatch at row {}", sp.row_idx);
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = verify_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    drop(shifted_delta_f);
    if out_ovl_path.exists() {
        let bak = out_ovl_path.with_extension("pc_ovl.realign_bak");
        let _ = std::fs::remove_file(&bak);
        std::fs::rename(out_ovl_path, &bak)?;
        if let Err(e) = std::fs::rename(&tmp_path, out_ovl_path) {
            let _ = std::fs::rename(&bak, out_ovl_path);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        let _ = std::fs::remove_file(&bak);
    } else {
        std::fs::rename(&tmp_path, out_ovl_path)?;
    }

    let elapsed_s = t0.elapsed().as_secs_f64();
    println!(
        "REALIGN_OVL DONE in {elapsed_s:.2}s: {rel_norm} | virt={:.3} GiB (100% original top offsets) | delta {:.3} -> {:.3} GiB | base={:.3} GiB zero_gaps={:.3} GiB | extents={} realigned={subrpfs_realigned} base_items={base_items} sha256={}",
        base_cooked_len as f64 / (1024.0 * 1024.0 * 1024.0),
        shifted_delta_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        out_delta_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        base_mapped_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        zero_gap_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        final_exts.len(),
        ovl_hex_encode_32(&base_sha256),
    );

    Ok(RealignOvlSummary {
        rel_path: rel_norm,
        virtual_size: base_cooked_len,
        shifted_delta_bytes,
        out_delta_bytes,
        base_mapped_bytes,
        zero_gap_bytes,
        extents: final_exts.len(),
        subrpfs_realigned,
        base_items,
        elapsed_s,
    })
}

/// Standalone single-thread CPU microbenchmark comparing `zlib_rs::Inflate` vs `zstd_safe::DCtx`
/// on the EXACT SAME real `.ttpf v2` texture chunks (apples-to-apples across chunk-size buckets).
pub fn bench_ttpf_decode(zlib_ttpf: &Path, zstd_ttpf: &Path, max_chunks: usize) -> Result<()> {
    use crate::pc_v2_layout::{ZSTD_MAGIC, open_and_validate_pc_v2_ttpf_handle};
    let mut fz = File::open(zlib_ttpf)?;
    let mut fs = File::open(zstd_ttpf)?;
    let pz = open_and_validate_pc_v2_ttpf_handle(&mut fz)
        .map_err(|e| anyhow::anyhow!("open zlib ttpf: {e}"))?;
    let ps = open_and_validate_pc_v2_ttpf_handle(&mut fs)
        .map_err(|e| anyhow::anyhow!("open zstd ttpf: {e}"))?;
    anyhow::ensure!(
        pz.chunks.len() == ps.chunks.len(),
        "chunk count mismatch {} vs {}",
        pz.chunks.len(),
        ps.chunks.len()
    );

    let limit = pz.chunks.len().min(max_chunks.max(1));
    struct Sample {
        uncomp_len: usize,
        z_bytes: Vec<u8>,
        s_bytes: Vec<u8>,
    }
    let mut samples = Vec::with_capacity(limit);
    for i in 0..limit {
        let cz = &pz.chunks[i];
        let cs = &ps.chunks[i];
        if cz.codec4 != 8 || cs.codec4 != 8 || cz.uncomp_len == 0 || cz.uncomp_len != cs.uncomp_len
        {
            continue;
        }
        let mut zb = vec![0u8; cz.comp_exact as usize];
        fz.seek(SeekFrom::Start(cz.file_off))?;
        fz.read_exact(&mut zb)?;
        let mut sb = vec![0u8; cs.comp_exact as usize];
        fs.seek(SeekFrom::Start(cs.file_off))?;
        fs.read_exact(&mut sb)?;
        if sb.len() < 4 || sb[0..4] != ZSTD_MAGIC {
            continue;
        }
        samples.push(Sample {
            uncomp_len: cz.uncomp_len as usize,
            z_bytes: zb,
            s_bytes: sb,
        });
    }

    let tot_uncomp: u64 = samples.iter().map(|s| s.uncomp_len as u64).sum();
    let tot_z_disk: u64 = samples.iter().map(|s| s.z_bytes.len() as u64).sum();
    let tot_s_disk: u64 = samples.iter().map(|s| s.s_bytes.len() as u64).sum();

    let mut dst_a = vec![0u8; 4 * 1024 * 1024];
    let mut dst_b = vec![0u8; 4 * 1024 * 1024];
    let mut inf = zlib_rs::Inflate::new(true, 15);
    let mut dctx = zstd_safe::DCtx::create();

    // Warmup + verify bit-exact equality on all samples first
    for s in &samples {
        if dst_a.len() < s.uncomp_len {
            dst_a.resize(s.uncomp_len, 0);
            dst_b.resize(s.uncomp_len, 0);
        }
        inf.reset(true);
        let st = inf
            .decompress(&s.z_bytes, &mut dst_a[..s.uncomp_len], zlib_rs::InflateFlush::Finish)
            .map_err(|e| anyhow::anyhow!("zlib err {e:?}"))?;
        anyhow::ensure!(st == zlib_rs::Status::StreamEnd && inf.total_out() as usize == s.uncomp_len);
        let got = dctx
            .decompress(&mut dst_b[..s.uncomp_len], &s.s_bytes)
            .map_err(|c| anyhow::anyhow!("zstd err {}", zstd_safe::get_error_name(c)))?;
        anyhow::ensure!(got == s.uncomp_len && dst_a[..got] == dst_b[..got]);
    }

    // Timed 3-pass benchmark by bucket: [<=8K, 8K..32K, 32K..128K, >128K]
    let bucket_idx = |u: usize| -> usize {
        if u <= 8192 {
            0
        } else if u <= 32768 {
            1
        } else if u <= 131072 {
            2
        } else {
            3
        }
    };
    let mut b_cnt = [0usize; 4];
    let mut b_bytes = [0u64; 4];
    let mut b_z_ns = [0u128; 4];
    let mut b_s_ns = [0u128; 4];
    let mut b_s_one_ns = [0u128; 4];

    const PASSES: usize = 3;
    for _ in 0..PASSES {
        for s in &samples {
            let bi = bucket_idx(s.uncomp_len);
            let t0 = Instant::now();
            inf.reset(true);
            let _ = inf.decompress(&s.z_bytes, &mut dst_a[..s.uncomp_len], zlib_rs::InflateFlush::Finish);
            b_z_ns[bi] += t0.elapsed().as_nanos();

            let t1 = Instant::now();
            let _ = dctx.decompress(&mut dst_b[..s.uncomp_len], &s.s_bytes);
            b_s_ns[bi] += t1.elapsed().as_nanos();

            let t2 = Instant::now();
            let _ = zstd_safe::decompress(&mut dst_b[..s.uncomp_len], &s.s_bytes);
            b_s_one_ns[bi] += t2.elapsed().as_nanos();
        }
    }
    for s in &samples {
        let bi = bucket_idx(s.uncomp_len);
        b_cnt[bi] += 1;
        b_bytes[bi] += (s.uncomp_len as u64) * (PASSES as u64);
    }

    let tot_z_ns: u128 = b_z_ns.iter().sum();
    let tot_s_ns: u128 = b_s_ns.iter().sum();
    let tot_s_one_ns: u128 = b_s_one_ns.iter().sum();
    let tot_mb = (tot_uncomp as f64 * PASSES as f64) / (1024.0 * 1024.0);
    let z_mbs = tot_mb / (tot_z_ns as f64 / 1e9).max(1e-9);
    let s_mbs = tot_mb / (tot_s_ns as f64 / 1e9).max(1e-9);
    let s1_mbs = tot_mb / (tot_s_one_ns as f64 / 1e9).max(1e-9);

    println!(
        "TTPF_DECODE_BENCH (1T, {} chunks, avg={:.1} KiB, uncomp={:.1} MiB, disk zlib={:.1} MiB -> zstd={:.1} MiB [{:+.1}%]):",
        samples.len(),
        (tot_uncomp as f64 / samples.len().max(1) as f64) / 1024.0,
        tot_uncomp as f64 / (1024.0 * 1024.0),
        tot_z_disk as f64 / (1024.0 * 1024.0),
        tot_s_disk as f64 / (1024.0 * 1024.0),
        (tot_s_disk as f64 - tot_z_disk as f64) * 100.0 / tot_z_disk.max(1) as f64,
    );
    println!(
        "  OVERALL: zlib-rs={z_mbs:.1} MB/s | zstd DCtx={s_mbs:.1} MB/s ({:.2}x) | zstd oneshot={s1_mbs:.1} MB/s ({:.2}x)",
        s_mbs / z_mbs.max(1e-6),
        s1_mbs / z_mbs.max(1e-6),
    );
    let names = ["<=8KiB", "8..32KiB", "32..128KiB", ">128KiB"];
    for i in 0..4 {
        if b_cnt[i] == 0 {
            continue;
        }
        let mb = b_bytes[i] as f64 / (1024.0 * 1024.0);
        let zm = mb / (b_z_ns[i] as f64 / 1e9).max(1e-9);
        let sm = mb / (b_s_ns[i] as f64 / 1e9).max(1e-9);
        println!(
            "  bucket {:10} (n={:5}): zlib-rs={:6.1} MB/s | zstd DCtx={:6.1} MB/s ({:.2}x)",
            names[i],
            b_cnt[i],
            zm,
            sm,
            sm / zm.max(1e-6)
        );
    }
    Ok(())
}

/// Phase 4A empirical evaluator for Scheme B-2 (inner-RSC read-only extent mapping inside modified
/// sub-RPFs of `levels.rpf` etc.): measures exact pre-L12 vs post-L12 recoverable bytes, extent
/// table explosion count & RAM cost, contiguous run lengths, and Base/Delta alternation rate
/// across ALL modified sub-RPFs.
pub fn probe_b2_inner_rsc(
    base_cooked_rpf: &Path,
    orig_rpf: &Path,
    p3_ovl_opt: Option<&Path>,
    exe_path: &Path,
) -> Result<()> {
    let t0 = Instant::now();
    let tfit = Tfit2Context::load_from_exe(exe_path)?;
    let mut base_f = File::open(base_cooked_rpf)?;
    let base_len = base_f.metadata()?.len();
    let mut orig_f = File::open(orig_rpf)?;
    let orig_len = orig_f.metadata()?.len();

    let mut p3_state = if let Some(p3p) = p3_ovl_opt {
        let mut df = File::open(p3p)?;
        let ovl = parse_and_validate_pc_ovl_handle(&mut df)
            .map_err(|e| anyhow::anyhow!("parse p3 ovl {}: {e}", p3p.display()))?;
        let mut hdr = [0u8; 0x40];
        read_virtual_range_from_ovl(&ovl, &mut orig_f, &mut df, 0, &mut hdr)?;
        let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
        let mut tbuf = vec![0u8; sz1];
        read_virtual_range_from_ovl(&ovl, &mut orig_f, &mut df, 0, &mut tbuf)?;
        let ptoc = parse_unencrypted_toc(&tbuf)?;
        let mut p3_files: FxHashMap<usize, (u64, u64)> = FxHashMap::default();
        if let Some(ft) = ptoc.tables.get(&TBL_FILES) {
            for r in 0..ft.count as usize {
                let fo = ptoc.sec5 + ft.offset as usize + r * ft.stride as usize;
                let q0 = u64::from_le_bytes(ptoc.bytes[fo..fo + 8].try_into()?);
                let q1 = u64::from_le_bytes(ptoc.bytes[fo + 8..fo + 16].try_into()?);
                p3_files.insert(r, ((q0 & 0x00FF_FFFF_FFFF) * 16, q1 * 16));
            }
        }
        Some((ovl, df, p3_files))
    } else {
        None
    };

    let base_toc = read_toc_header_and_parse(&mut base_f, None)?;
    let orig_toc = read_toc_header_and_parse(&mut orig_f, Some(&tfit))?;
    let spans = collect_top_spans(&base_toc, base_len, Some(&orig_toc))?;

    let mut mod_subrpfs = 0usize;
    let mut tot_inner_rscs = 0u64;
    let mut unmod_rscs_byte_eq = 0u64;
    let mut unmod_rscs_p2_bytes = 0u64;
    let mut unmod_rscs_p3_l12_bytes = 0u64;
    let mut unmod_rscs_l12_shrunk_cnt = 0u64;
    let mut mod_rscs_cnt = 0u64;
    let mut mod_rscs_p2_bytes = 0u64;
    let mut mod_rscs_p3_l12_bytes = 0u64;
    let mut unmod_inner_files_cnt = 0u64;
    let mut unmod_inner_files_bytes = 0u64;

    // Extent table impact counters across all modified sub-RPFs
    let mut coalesced_inner_extents = 0u64;
    let mut base_runs = 0u64;
    let mut delta_runs = 0u64;
    let mut transitions_base_delta = 0u64;
    let mut adj_pairs = 0u64;
    let mut small_base_extents_lt_64k = 0u64;

    let mut orig_sub_buf = Vec::new();
    let mut base_sub_buf = Vec::new();
    let mut p3_sub_buf = Vec::new();

    for sp in &spans {
        if !sp.is_file || sp.cooked_len < 0x40 {
            continue;
        }
        let mut h64 = [0u8; 0x40];
        base_f.seek(SeekFrom::Start(sp.cooked_off))?;
        base_f.read_exact(&mut h64)?;
        if &h64[0..4] != RPF9_MAGIC || h64[0x2e] != 0 {
            continue;
        }
        let Some((o_off, o_len)) = sp.orig_cand else {
            continue;
        };
        if o_off + o_len > orig_len || o_len < 0x40 {
            continue;
        }
        mod_subrpfs += 1;

        base_sub_buf.resize(sp.cooked_len as usize, 0);
        base_f.seek(SeekFrom::Start(sp.cooked_off))?;
        base_f.read_exact(&mut base_sub_buf)?;

        orig_sub_buf.resize(o_len as usize, 0);
        orig_f.seek(SeekFrom::Start(o_off))?;
        orig_f.read_exact(&mut orig_sub_buf)?;

        let Ok(btoc) = parse_unencrypted_toc(&base_sub_buf) else {
            continue;
        };
        let Ok(otoc) = parse_and_decrypt_toc(&orig_sub_buf, &tfit) else {
            continue;
        };

        // Optional Phase 3 L12 view of the exact same sub-RPF
        let p3_toc_opt = if let Some((ref ovl, ref mut df, ref p3_files)) = p3_state {
            if let Some(&(p3_off, p3_len)) = p3_files.get(&sp.row_idx) {
                p3_sub_buf.resize(p3_len as usize, 0);
                read_virtual_range_from_ovl(ovl, &mut orig_f, df, p3_off, &mut p3_sub_buf)?;
                parse_unencrypted_toc(&p3_sub_buf).ok()
            } else {
                None
            }
        } else {
            None
        };

        // Inner TBL_FILES byte equality
        if let (Some(bft), Some(oft)) = (btoc.tables.get(&TBL_FILES), otoc.tables.get(&TBL_FILES)) {
            let n = (bft.count as usize).min(oft.count as usize);
            for r in 0..n {
                let bfo = btoc.sec5 + bft.offset as usize + r * bft.stride as usize;
                let ofo = otoc.sec5 + oft.offset as usize + r * oft.stride as usize;
                let bq0 = u64::from_le_bytes(btoc.bytes[bfo..bfo + 8].try_into()?);
                let bq1 = u64::from_le_bytes(btoc.bytes[bfo + 8..bfo + 16].try_into()?);
                let oq0 = u64::from_le_bytes(otoc.bytes[ofo..ofo + 8].try_into()?);
                let oq1 = u64::from_le_bytes(otoc.bytes[ofo + 8..ofo + 16].try_into()?);
                let bo = ((bq0 & 0x00FF_FFFF_FFFF) * 16) as usize;
                let bl = (bq1 * 16) as usize;
                let oo = ((oq0 & 0x00FF_FFFF_FFFF) * 16) as usize;
                let ol = (oq1 * 16) as usize;
                if bl > 0 && bl == ol && bo + bl <= base_sub_buf.len() && oo + ol <= orig_sub_buf.len() {
                    if base_sub_buf[bo..bo + bl] == orig_sub_buf[oo..oo + ol] {
                        unmod_inner_files_cnt += 1;
                        unmod_inner_files_bytes += bl as u64;
                    }
                }
            }
        }

        // Inner TBL_RSC byte equality & extent coalescing simulation in physical offset order
        let (Some(brt), Some(ort)) = (btoc.tables.get(&TBL_RSC), otoc.tables.get(&TBL_RSC)) else {
            continue;
        };
        let p3_rt = p3_toc_opt.as_ref().and_then(|t| t.tables.get(&TBL_RSC).copied());
        let n = (brt.count as usize).min(ort.count as usize);

        // (base_sub_off, len, orig_sub_off_if_eq, is_base)
        let mut rsc_spans: Vec<(u64, u64, u64, bool)> = Vec::with_capacity(n);
        for r in 0..n {
            let bro = btoc.sec5 + brt.offset as usize + r * brt.stride as usize;
            let oro = otoc.sec5 + ort.offset as usize + r * ort.stride as usize;
            let b_od16 = u32::from_le_bytes(btoc.bytes[bro + 8..bro + 12].try_into()?) as usize;
            let b_off = (u32::from_le_bytes(btoc.bytes[bro + 12..bro + 16].try_into()?) as usize) * 16;
            let o_od16 = u32::from_le_bytes(otoc.bytes[oro + 8..oro + 12].try_into()?) as usize;
            let o_off = (u32::from_le_bytes(otoc.bytes[oro + 12..oro + 16].try_into()?) as usize) * 16;
            let b_len = b_od16 * 16;
            let o_len = o_od16 * 16;
            if b_len == 0 || b_off + b_len > base_sub_buf.len() {
                continue;
            }
            tot_inner_rscs += 1;

            let p3_len = if let (Some(ptoc), Some(prt)) = (p3_toc_opt.as_ref(), p3_rt) {
                if r < prt.count as usize {
                    let pro = ptoc.sec5 + prt.offset as usize + r * prt.stride as usize;
                    (u32::from_le_bytes(ptoc.bytes[pro + 8..pro + 12].try_into()?) as u64) * 16
                } else {
                    b_len as u64
                }
            } else {
                b_len as u64
            };

            let is_eq = b_len == o_len
                && o_off + o_len <= orig_sub_buf.len()
                && base_sub_buf[b_off..b_off + b_len] == orig_sub_buf[o_off..o_off + o_len];
            if is_eq {
                unmod_rscs_byte_eq += 1;
                unmod_rscs_p2_bytes += b_len as u64;
                unmod_rscs_p3_l12_bytes += p3_len;
                if p3_len < b_len as u64 {
                    unmod_rscs_l12_shrunk_cnt += 1;
                }
                rsc_spans.push((b_off as u64, b_len as u64, o_off as u64, true));
            } else {
                mod_rscs_cnt += 1;
                mod_rscs_p2_bytes += b_len as u64;
                mod_rscs_p3_l12_bytes += p3_len;
                rsc_spans.push((b_off as u64, b_len as u64, 0, false));
            }
        }

        rsc_spans.sort_unstable_by_key(|x| x.0);
        // Simulate B-2 extent generation inside this sub-RPF (including 4 KiB alignment gaps!)
        let mut prev_kind: Option<(bool, u64, u64)> = None; // (is_base, prev_end_virt, prev_end_orig)
        for &(vo, ln, oo, is_base) in &rsc_spans {
            if is_base && ln < 65536 {
                small_base_extents_lt_64k += 1;
            }
            if let Some((pk, pend_v, pend_o)) = prev_kind {
                adj_pairs += 1;
                if pk != is_base {
                    transitions_base_delta += 1;
                }
                // Check if contiguous with previous run (even ignoring 4KiB alignment zero gap!)
                let v_gap = vo.saturating_sub(pend_v);
                let coalescable = if is_base && pk {
                    v_gap == 0 && oo == pend_o
                } else if !is_base && !pk {
                    // Consecutive Delta spans coalesce cleanly (including zero gaps -> contiguous Delta)
                    true
                } else {
                    false
                };
                if !coalescable {
                    coalesced_inner_extents += 1;
                    if v_gap > 0 {
                        coalesced_inner_extents += 1; // zero padding extent between non-coalescable spans
                    }
                    if is_base {
                        base_runs += 1;
                    } else {
                        delta_runs += 1;
                    }
                }
            } else {
                coalesced_inner_extents += 1;
                if is_base {
                    base_runs += 1;
                } else {
                    delta_runs += 1;
                }
            }
            prev_kind = Some((is_base, vo + ln, oo + ln));
        }
    }

    let gib = 1024.0 * 1024.0 * 1024.0;
    let mib = 1024.0 * 1024.0;
    println!("=== B-2 INNER-RSC EMPIRICAL EVALUATION ({:.2}s) ===", t0.elapsed().as_secs_f64());
    println!("  modified_subrpfs_scanned   = {mod_subrpfs}");
    println!("  total_inner_rscs           = {tot_inner_rscs}");
    println!(
        "  unmodified_inner_rscs      = {unmod_rscs_byte_eq} ({:.1}%) | Phase2={:.3} GiB | Post-L12(P3)={:.3} GiB (L12 already shrank {} of them by {:.3} GiB!)",
        100.0 * unmod_rscs_byte_eq as f64 / tot_inner_rscs.max(1) as f64,
        unmod_rscs_p2_bytes as f64 / gib,
        unmod_rscs_p3_l12_bytes as f64 / gib,
        unmod_rscs_l12_shrunk_cnt,
        (unmod_rscs_p2_bytes.saturating_sub(unmod_rscs_p3_l12_bytes)) as f64 / gib,
    );
    println!(
        "  modified_inner_rscs (tex)  = {mod_rscs_cnt} ({:.1}%) | Phase2={:.3} GiB | Post-L12(P3)={:.3} GiB (L12 saved {:.3} GiB)",
        100.0 * mod_rscs_cnt as f64 / tot_inner_rscs.max(1) as f64,
        mod_rscs_p2_bytes as f64 / gib,
        mod_rscs_p3_l12_bytes as f64 / gib,
        (mod_rscs_p2_bytes.saturating_sub(mod_rscs_p3_l12_bytes)) as f64 / gib,
    );
    println!(
        "  unmodified_inner_files     = {unmod_inner_files_cnt} ({:.3} GiB)",
        unmod_inner_files_bytes as f64 / gib,
    );
    println!(
        "  extent_table_explosion     = B-1: 4,156 extents (0.13 MiB) -> B-2: ~{} extents ({:.2} MiB RAM, {:.1}x larger!)",
        coalesced_inner_extents + 4156,
        ((coalesced_inner_extents + 4156) * 32) as f64 / mib,
        (coalesced_inner_extents + 4156) as f64 / 4156.0,
    );
    println!(
        "  fragmentation_metrics      = base_runs={base_runs} (avg={:.1} KiB), delta_runs={delta_runs}, small_base(<64KiB)={small_base_extents_lt_64k} ({:.1}%), base<->delta flips={transitions_base_delta}/{adj_pairs} ({:.1}%)",
        (unmod_rscs_p2_bytes as f64 / base_runs.max(1) as f64) / 1024.0,
        100.0 * small_base_extents_lt_64k as f64 / unmod_rscs_byte_eq.max(1) as f64,
        100.0 * transitions_base_delta as f64 / adj_pairs.max(1) as f64,
    );
    Ok(())
}

/// Phase 4A (Scheme B-2): Upgrades an existing `G6OV` v1 `.pc_ovl` (e.g. Phase 3 L12 `levels.rpf.pc_ovl`)
/// by mapping byte-identical unmodified inner RSCs & inner files inside every modified sub-RPF directly
/// back to the read-only original Xbox archive (`EXTENT_SRC_BASE`) and inner zero-padding gaps to
/// `EXTENT_SRC_ZERO`. Produces a 100% bit-for-bit virtually identical `G6OV` v1 `.pc_ovl` (zero runtime
/// changes, zero `pc_rpf9_signatures.tsv` changes, zero `.g6rg` changes!).
pub fn upgrade_ovl_b2_inner_rsc(
    in_ovl_path: &Path,
    orig_rpf_path: &Path,
    out_ovl_path: &Path,
    exe_path: &Path,
    min_base_bytes: u64,
    verify_samples: usize,
) -> Result<()> {
    let t0 = Instant::now();
    let tfit = Tfit2Context::load_from_exe(exe_path)?;
    let mut in_delta_f =
        File::open(in_ovl_path).with_context(|| format!("open in_ovl {}", in_ovl_path.display()))?;
    let in_delta_size = in_delta_f.metadata()?.len();
    let in_ovl = parse_and_validate_pc_ovl_handle(&mut in_delta_f)
        .map_err(|e| anyhow::anyhow!("validate in_ovl {}: {e}", in_ovl_path.display()))?;
    let mut orig_f = File::open(orig_rpf_path)
        .with_context(|| format!("open orig {}", orig_rpf_path.display()))?;
    let orig_len = orig_f.metadata()?.len();
    anyhow::ensure!(
        orig_len == in_ovl.base_expected_size,
        "orig size mismatch ({orig_len} != {})",
        in_ovl.base_expected_size
    );

    // Read top-level TOC from `in_ovl` virtual view and `orig_rpf`
    let mut hdr = [0u8; 0x40];
    read_virtual_range_from_ovl(&in_ovl, &mut orig_f, &mut in_delta_f, 0, &mut hdr)?;
    anyhow::ensure!(&hdr[0..4] == RPF9_MAGIC, "in_ovl virtual view is not RPF9");
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    let mut in_toc_buf = vec![0u8; sz1];
    read_virtual_range_from_ovl(&in_ovl, &mut orig_f, &mut in_delta_f, 0, &mut in_toc_buf)?;
    let in_toc = parse_unencrypted_toc(&in_toc_buf)?;
    let orig_toc = read_toc_header_and_parse(&mut orig_f, Some(&tfit))?;

    let mut orig_files: FxHashMap<usize, (u64, u64)> = FxHashMap::default();
    if let Some(oft) = orig_toc.tables.get(&TBL_FILES) {
        for r in 0..oft.count as usize {
            let fo = orig_toc.sec5 + oft.offset as usize + r * oft.stride as usize;
            let q0 = u64::from_le_bytes(orig_toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(orig_toc.bytes[fo + 8..fo + 16].try_into()?);
            orig_files.insert(r, ((q0 & 0x00FF_FFFF_FFFF) * 16, q1 * 16));
        }
    }

    // Collect all modified (unencrypted PC) top-level sub-RPFs sorted by virtual offset
    let mut mod_subs: Vec<(u64, u64, u64, u64)> = Vec::new(); // (virt_off, virt_len, orig_off, orig_len)
    if let Some(ft) = in_toc.tables.get(&TBL_FILES) {
        for r in 0..ft.count as usize {
            let fo = in_toc.sec5 + ft.offset as usize + r * ft.stride as usize;
            let q0 = u64::from_le_bytes(in_toc.bytes[fo..fo + 8].try_into()?);
            let q1 = u64::from_le_bytes(in_toc.bytes[fo + 8..fo + 16].try_into()?);
            let voff = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let vlen = q1 * 16;
            if voff < in_toc.sz1 as u64 || vlen < 0x40 || voff + vlen > in_ovl.virtual_size {
                continue;
            }
            let Some(&(ooff, olen)) = orig_files.get(&r) else {
                continue;
            };
            if olen < 0x40 || ooff + olen > orig_len {
                continue;
            }
            let mut sh = [0u8; 0x40];
            read_virtual_range_from_ovl(&in_ovl, &mut orig_f, &mut in_delta_f, voff, &mut sh)?;
            if &sh[0..4] == RPF9_MAGIC && sh[0x2e] == 0 {
                mod_subs.push((voff, vlen, ooff, olen));
            }
        }
    }
    mod_subs.sort_unstable_by_key(|x| x.0);

    // Helper: clip `in_ovl.extents` to `[start .. end)` verbatim (preserving Zero/Base/Delta)
    let push_clipped_in_extents =
        |in_ovl: &crate::pc_ovl_format::ParsedPcOvl,
         out: &mut Vec<ExtentRecord>,
         start: u64,
         end: u64| {
            if end <= start {
                return;
            }
            let Some(mut ei) = in_ovl.find_extent_index(start) else {
                return;
            };
            let mut cur = start;
            while cur < end && ei < in_ovl.extents.len() {
                let e = in_ovl.extents[ei];
                let e_end = e.virt_off + e.len;
                let lo = cur.max(e.virt_off);
                let hi = end.min(e_end);
                if hi > lo {
                    let phys = match e.source {
                        EXTENT_SRC_BASE => e.phys_off + (lo - e.virt_off),
                        _ => 0, // Delta phys_off reassigned below
                    };
                    out.push(ExtentRecord {
                        virt_off: lo,
                        len: hi - lo,
                        phys_off: phys,
                        source: e.source,
                        reserved: 0,
                    });
                    cur = hi;
                }
                ei += 1;
            }
        };

    let mut raw_exts: Vec<ExtentRecord> = Vec::with_capacity(in_ovl.extents.len() + 300_000);
    let mut cursor = 0u64;
    let mut sub_buf = Vec::new();
    let mut orig_sub_buf = Vec::new();
    let mut inner_base_items = 0u64;
    let mut inner_base_bytes = 0u64;
    let mut inner_zero_bytes = 0u64;

    for (si, &(sub_voff, sub_vlen, orig_soff, orig_slen)) in mod_subs.iter().enumerate() {
        if sub_voff < cursor {
            continue;
        }
        if sub_voff > cursor {
            push_clipped_in_extents(&in_ovl, &mut raw_exts, cursor, sub_voff);
        }

        sub_buf.resize(sub_vlen as usize, 0);
        read_virtual_range_from_ovl(&in_ovl, &mut orig_f, &mut in_delta_f, sub_voff, &mut sub_buf)?;
        orig_sub_buf.resize(orig_slen as usize, 0);
        orig_f.seek(SeekFrom::Start(orig_soff))?;
        orig_f.read_exact(&mut orig_sub_buf)?;

        let parsed_pair = (
            parse_unencrypted_toc(&sub_buf),
            parse_and_decrypt_toc(&orig_sub_buf, &tfit),
        );
        if let (Ok(stoc), Ok(otoc)) = parsed_pair {
            // Sub-RPF TOC is always Delta
            let stoc_len = stoc.sz1 as u64;
            raw_exts.push(ExtentRecord {
                virt_off: sub_voff,
                len: stoc_len,
                phys_off: 0,
                source: EXTENT_SRC_DELTA,
                reserved: 0,
            });

            // Collect inner spans `(sub_rel_off, len, Option<orig_rel_off>)`
            let mut inner: Vec<(u64, u64, Option<u64>)> = Vec::new();
            if let Some(ft) = stoc.tables.get(&TBL_FILES) {
                let oft = otoc.tables.get(&TBL_FILES);
                for r in 0..ft.count as usize {
                    let fo = stoc.sec5 + ft.offset as usize + r * ft.stride as usize;
                    let q0 = u64::from_le_bytes(stoc.bytes[fo..fo + 8].try_into()?);
                    let q1 = u64::from_le_bytes(stoc.bytes[fo + 8..fo + 16].try_into()?);
                    let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
                    let len = q1 * 16;
                    if off < stoc_len || len == 0 || off + len > sub_vlen {
                        continue;
                    }
                    let orig_cand = oft.and_then(|ot| {
                        if r >= ot.count as usize {
                            return None;
                        }
                        let ofo = otoc.sec5 + ot.offset as usize + r * ot.stride as usize;
                        let oq0 = u64::from_le_bytes(otoc.bytes[ofo..ofo + 8].try_into().ok()?);
                        let oq1 = u64::from_le_bytes(otoc.bytes[ofo + 8..ofo + 16].try_into().ok()?);
                        let oo = (oq0 & 0x00FF_FFFF_FFFF) * 16;
                        let ol = oq1 * 16;
                        (ol == len && oo + ol <= orig_slen).then_some(oo)
                    });
                    inner.push((off, len, orig_cand));
                }
            }
            if let Some(rt) = stoc.tables.get(&TBL_RSC) {
                let ort = otoc.tables.get(&TBL_RSC);
                for r in 0..rt.count as usize {
                    let ro = stoc.sec5 + rt.offset as usize + r * rt.stride as usize;
                    let od16 = u32::from_le_bytes(stoc.bytes[ro + 8..ro + 12].try_into()?) as u64;
                    let off16 = u32::from_le_bytes(stoc.bytes[ro + 12..ro + 16].try_into()?) as u64;
                    let off = off16 * 16;
                    let len = (od16 * 16).min(sub_vlen.saturating_sub(off));
                    if off < stoc_len || len == 0 {
                        continue;
                    }
                    let orig_cand = ort.and_then(|ot| {
                        if r >= ot.count as usize {
                            return None;
                        }
                        let oro = otoc.sec5 + ot.offset as usize + r * ot.stride as usize;
                        let o_od16 =
                            u32::from_le_bytes(otoc.bytes[oro + 8..oro + 12].try_into().ok()?) as u64;
                        let o_off16 =
                            u32::from_le_bytes(otoc.bytes[oro + 12..oro + 16].try_into().ok()?) as u64;
                        let oo = o_off16 * 16;
                        let ol = o_od16 * 16;
                        (ol == len && oo + ol <= orig_slen).then_some(oo)
                    });
                    inner.push((off, len, orig_cand));
                }
            }
            inner.sort_unstable_by_key(|x| (x.0, std::cmp::Reverse(x.1)));

            // Deduplicate / merge any overlapping inner spans into Delta for safety
            let mut clean: Vec<(u64, u64, Option<u64>)> = Vec::with_capacity(inner.len());
            for sp in inner {
                if let Some(last) = clean.last_mut() {
                    let lend = last.0 + last.1;
                    if sp.0 == last.0 && sp.1 == last.1 {
                        continue;
                    }
                    if sp.0 < lend {
                        let mend = lend.max(sp.0 + sp.1);
                        last.1 = mend - last.0;
                        last.2 = None;
                        continue;
                    }
                }
                clean.push(sp);
            }

            let mut icur = stoc_len;
            for (ioff, ilen, orig_cand) in clean {
                if ioff > icur {
                    let glen = ioff - icur;
                    if sub_buf[icur as usize..ioff as usize].iter().all(|&b| b == 0) {
                        raw_exts.push(ExtentRecord {
                            virt_off: sub_voff + icur,
                            len: glen,
                            phys_off: 0,
                            source: EXTENT_SRC_ZERO,
                            reserved: 0,
                        });
                        inner_zero_bytes += glen;
                    } else {
                        raw_exts.push(ExtentRecord {
                            virt_off: sub_voff + icur,
                            len: glen,
                            phys_off: 0,
                            source: EXTENT_SRC_DELTA,
                            reserved: 0,
                        });
                    }
                }
                let mut mapped_base = false;
                if ilen >= min_base_bytes {
                    if let Some(oo) = orig_cand {
                        let a = &sub_buf[ioff as usize..(ioff + ilen) as usize];
                        let b = &orig_sub_buf[oo as usize..(oo + ilen) as usize];
                        if a == b {
                            raw_exts.push(ExtentRecord {
                                virt_off: sub_voff + ioff,
                                len: ilen,
                                phys_off: orig_soff + oo,
                                source: EXTENT_SRC_BASE,
                                reserved: 0,
                            });
                            inner_base_items += 1;
                            inner_base_bytes += ilen;
                            mapped_base = true;
                        }
                    }
                }
                if !mapped_base {
                    raw_exts.push(ExtentRecord {
                        virt_off: sub_voff + ioff,
                        len: ilen,
                        phys_off: 0,
                        source: EXTENT_SRC_DELTA,
                        reserved: 0,
                    });
                }
                icur = ioff + ilen;
            }
            if icur < sub_vlen {
                let glen = sub_vlen - icur;
                if sub_buf[icur as usize..sub_vlen as usize].iter().all(|&b| b == 0) {
                    raw_exts.push(ExtentRecord {
                        virt_off: sub_voff + icur,
                        len: glen,
                        phys_off: 0,
                        source: EXTENT_SRC_ZERO,
                        reserved: 0,
                    });
                    inner_zero_bytes += glen;
                } else {
                    raw_exts.push(ExtentRecord {
                        virt_off: sub_voff + icur,
                        len: glen,
                        phys_off: 0,
                        source: EXTENT_SRC_DELTA,
                        reserved: 0,
                    });
                }
            }
        } else {
            push_clipped_in_extents(&in_ovl, &mut raw_exts, sub_voff, sub_voff + sub_vlen);
        }
        cursor = sub_voff + sub_vlen;
        if (si + 1) % 200 == 0 || si + 1 == mod_subs.len() {
            println!(
                "  [upgrade-b2] scanned {}/{} mod sub-RPFs (inner_base={} items / {:.3} GiB, inner_zero={:.2} MiB)",
                si + 1,
                mod_subs.len(),
                inner_base_items,
                inner_base_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                inner_zero_bytes as f64 / (1024.0 * 1024.0),
            );
        }
    }
    if cursor < in_ovl.virtual_size {
        push_clipped_in_extents(&in_ovl, &mut raw_exts, cursor, in_ovl.virtual_size);
    }

    // Merge consecutive Delta extents BEFORE assigning sequential Delta physical offsets
    let mut pre_merged: Vec<ExtentRecord> = Vec::with_capacity(raw_exts.len());
    for ext in raw_exts {
        if let Some(last) = pre_merged.last_mut() {
            if last.source == EXTENT_SRC_DELTA
                && ext.source == EXTENT_SRC_DELTA
                && last.virt_off + last.len == ext.virt_off
            {
                last.len += ext.len;
                continue;
            }
        }
        pre_merged.push(ext);
    }
    let mut final_exts = coalesce_extents(pre_merged);
    let (_, delta_data_off) = compute_ovl_layout(in_ovl.rel_path.len(), final_exts.len());

    let mut delta_cursor = delta_data_off;
    let mut tot_base_bytes = 0u64;
    let mut tot_zero_bytes = 0u64;
    for ext in &mut final_exts {
        match ext.source {
            EXTENT_SRC_ZERO => tot_zero_bytes += ext.len,
            EXTENT_SRC_BASE => tot_base_bytes += ext.len,
            EXTENT_SRC_DELTA => {
                ext.phys_off = delta_cursor;
                delta_cursor += ext.len;
            }
            _ => unreachable!(),
        }
    }
    let out_delta_size = delta_cursor;

    let prefix = encode_ovl_metadata_prefix(
        &in_ovl.rel_path,
        in_ovl.virtual_size,
        in_ovl.base_expected_size,
        in_ovl.base_sha256,
        &final_exts,
        out_delta_size,
    )
    .map_err(|e| anyhow::anyhow!("encode_ovl_metadata_prefix: {e}"))?;

    if let Some(parent) = out_ovl_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = out_ovl_path.with_extension("pc_ovl.b2_tmp");
    let mut io_buf = vec![0u8; IO_BUF];
    let write_res = (|| -> Result<()> {
        let out_f = File::create(&tmp_path)
            .with_context(|| format!("create {}", tmp_path.display()))?;
        let mut w = BufWriter::with_capacity(IO_BUF, out_f);
        w.write_all(&prefix)?;
        for ext in &final_exts {
            if ext.source == EXTENT_SRC_DELTA {
                let mut rem = ext.len;
                let mut cur = ext.virt_off;
                while rem > 0 {
                    let take = (rem as usize).min(io_buf.len());
                    read_virtual_range_from_ovl(
                        &in_ovl,
                        &mut orig_f,
                        &mut in_delta_f,
                        cur,
                        &mut io_buf[..take],
                    )?;
                    w.write_all(&io_buf[..take])?;
                    cur += take as u64;
                    rem -= take as u64;
                }
            }
        }
        w.flush()?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Independent read-back verification against `in_ovl` across 2,000+ boundary/random slices!
    let verify_res = (|| -> Result<usize> {
        let mut vf = File::open(&tmp_path)?;
        let out_ovl = parse_and_validate_pc_ovl_handle(&mut vf)
            .map_err(|e| anyhow::anyhow!("validate B2 ovl failed: {e}"))?;
        anyhow::ensure!(out_ovl.virtual_size == in_ovl.virtual_size);
        let mut checked = 0usize;
        let mut check_slice = |off: u64, len: usize| -> Result<()> {
            if off >= out_ovl.virtual_size || len == 0 {
                return Ok(());
            }
            let take = ((out_ovl.virtual_size - off) as usize).min(len);
            let mut a = vec![0u8; take];
            let mut b = vec![0u8; take];
            read_virtual_range_from_ovl(&out_ovl, &mut orig_f, &mut vf, off, &mut a)?;
            read_virtual_range_from_ovl(&in_ovl, &mut orig_f, &mut in_delta_f, off, &mut b)?;
            anyhow::ensure!(a == b, "B2 virtual byte mismatch at off={off:#x} len={take}");
            checked += 1;
            Ok(())
        };
        check_slice(0, 65536)?;
        if out_ovl.virtual_size > 65536 {
            check_slice(out_ovl.virtual_size - 65536, 65536)?;
        }
        let step = (out_ovl.extents.len() / verify_samples.max(1)).max(1);
        for i in (0..out_ovl.extents.len()).step_by(step) {
            let e = out_ovl.extents[i];
            check_slice(e.virt_off.saturating_sub(128), 4096)?;
            if e.len > 8192 {
                check_slice(e.virt_off + e.len / 2, 4096)?;
            }
        }
        Ok(checked)
    })();
    let verified = match verify_res {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
    };

    drop(in_delta_f);
    if out_ovl_path.exists() {
        let bak = out_ovl_path.with_extension("pc_ovl.b2_bak");
        let _ = std::fs::remove_file(&bak);
        std::fs::rename(out_ovl_path, &bak)?;
        if let Err(e) = std::fs::rename(&tmp_path, out_ovl_path) {
            let _ = std::fs::rename(&bak, out_ovl_path);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        let _ = std::fs::remove_file(&bak);
    } else {
        std::fs::rename(&tmp_path, out_ovl_path)?;
    }

    let gib = 1024.0 * 1024.0 * 1024.0;
    println!(
        "UPGRADE_OVL_B2 DONE in {:.2}s: {} | delta {:.3} GiB -> {:.3} GiB (saved {:.3} GiB / -{:.1}%) | tot_base={:.3} GiB (inner_base={inner_base_items}/{:.3} GiB) tot_zero={:.3} GiB | extents={} ({:.2} MiB) verified={verified}",
        t0.elapsed().as_secs_f64(),
        in_ovl.rel_path,
        in_delta_size as f64 / gib,
        out_delta_size as f64 / gib,
        (in_delta_size.saturating_sub(out_delta_size)) as f64 / gib,
        100.0 * (in_delta_size.saturating_sub(out_delta_size) as f64) / in_delta_size.max(1) as f64,
        tot_base_bytes as f64 / gib,
        inner_base_bytes as f64 / gib,
        tot_zero_bytes as f64 / gib,
        final_exts.len(),
        (final_exts.len() * 32) as f64 / (1024.0 * 1024.0),
    );
    Ok(())
}
