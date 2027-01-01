//! Offline `G6OV` v1 `.pc_ovl` Read-Only Extent Overlay builder & verifier.
//!
//! Converts an already-cooked PC RPF9 archive (e.g. `levels.rpf` or `story000.rpf`) into a
//! compact `.pc_ovl` delta file backed read-only by the matching unmodified Xbox 1.0.2.1 archive:
//! - Preserves the EXACT virtual byte space `[0 .. cooked_file_size)` bit-for-bit!
//! - Every candidate `Base` span is verified byte-for-byte against the original Xbox archive
//!   (opened strictly read-only, ZERO modifications to the original archive).
//! - Any modified sub-RPF9, modified non-RPF entry (e.g. `input_icons.gfx`), top-level TOC,
//!   or non-zero alignment gap is stored verbatim in the `.pc_ovl` Delta region.
//! - Pure zero alignment padding gaps become `Zero` extents (0 bytes on disk).
//! - Writes atomically via `<out>.ovl_tmp` + independent read-back verification before rename.

use crate::pc_ovl_format::{
    EXTENT_SRC_BASE, EXTENT_SRC_DELTA, EXTENT_SRC_ZERO, ExtentRecord, OvlSha256,
    coalesce_extents, compute_ovl_layout, encode_ovl_metadata_prefix, ovl_hex_decode_32,
    ovl_hex_encode_32, parse_and_validate_pc_ovl_handle,
};
use crate::rpf9::{Rpf9Toc, TBL_FILES, TBL_RSC, parse_and_decrypt_toc, parse_unencrypted_toc};
use crate::tfit2::Tfit2Context;
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Instant;

const IO_CHUNK: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ShrinkOverlaySummary {
    pub rel_path: String,
    pub virtual_size: u64,
    pub base_file_size: u64,
    pub delta_file_size: u64,
    pub base_mapped_bytes: u64,
    pub delta_payload_bytes: u64,
    pub zero_bytes: u64,
    pub extent_count: usize,
    pub matched_items: usize,
    pub modified_items: usize,
    pub verified_samples: usize,
    pub elapsed_s: f64,
}

#[derive(Debug, Clone, Copy)]
struct TopSpan {
    cooked_off: u64,
    cooked_len: u64,
    orig_cand: Option<(u64, u64)>,
}

fn read_top_toc_buf(f: &mut File, file_len: u64) -> Result<Vec<u8>> {
    if file_len < 0x40 {
        bail!("RPF9 file too small ({file_len} B)");
    }
    f.seek(SeekFrom::Start(0))?;
    let mut hdr = [0u8; 0x40];
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != b"9FPR" {
        bail!("not an RPF9 archive (magic {:?})", &hdr[0..4]);
    }
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as u64;
    if sz1 < 0x40 || sz1 > file_len || sz1 > 512 * 1024 * 1024 {
        bail!("invalid RPF9 TOC sz1={sz1:#x} (file_len={file_len:#x})");
    }
    let mut toc_buf = vec![0u8; sz1 as usize];
    toc_buf[0..0x40].copy_from_slice(&hdr);
    if sz1 > 0x40 {
        f.read_exact(&mut toc_buf[0x40..])?;
    }
    Ok(toc_buf)
}

fn extract_top_level_entries(toc: &Rpf9Toc, file_len: u64) -> (Vec<(u64, u64)>, Vec<(u64, u64)>) {
    let mut files = Vec::new();
    if let Some(ft) = toc.tables.get(&TBL_FILES) {
        files.reserve(ft.count as usize);
        for fi in 0..ft.count as usize {
            let fo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[fo..fo + 8].try_into().unwrap());
            let q1 = u64::from_le_bytes(toc.bytes[fo + 8..fo + 16].try_into().unwrap());
            let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let len = (q1 * 16).min(file_len.saturating_sub(off));
            files.push((off, len));
        }
    }
    let mut rscs = Vec::new();
    if let Some(rt) = toc.tables.get(&TBL_RSC) {
        rscs.reserve(rt.count as usize);
        for ri in 0..rt.count as usize {
            let ro = toc.sec5 + rt.offset as usize + ri * rt.stride as usize;
            let ondisk16 = u32::from_le_bytes(toc.bytes[ro + 8..ro + 12].try_into().unwrap()) as u64;
            let r_off16 = u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into().unwrap()) as u64;
            let off = r_off16 * 16;
            let len = (ondisk16 * 16).min(file_len.saturating_sub(off));
            rscs.push((off, len));
        }
    }
    (files, rscs)
}

fn ranges_equal_streaming(
    fa: &mut File,
    off_a: u64,
    fb: &mut File,
    off_b: u64,
    len: u64,
    buf_a: &mut [u8],
    buf_b: &mut [u8],
) -> Result<bool> {
    fa.seek(SeekFrom::Start(off_a))?;
    fb.seek(SeekFrom::Start(off_b))?;
    let mut rem = len;
    while rem > 0 {
        let n = (rem as usize).min(buf_a.len()).min(buf_b.len());
        fa.read_exact(&mut buf_a[..n])?;
        fb.read_exact(&mut buf_b[..n])?;
        if buf_a[..n] != buf_b[..n] {
            return Ok(false);
        }
        rem -= n as u64;
    }
    Ok(true)
}

fn range_is_all_zero(f: &mut File, off: u64, len: u64, buf: &mut [u8]) -> Result<bool> {
    f.seek(SeekFrom::Start(off))?;
    let mut rem = len;
    while rem > 0 {
        let n = (rem as usize).min(buf.len());
        f.read_exact(&mut buf[..n])?;
        if buf[..n].iter().any(|&b| b != 0) {
            return Ok(false);
        }
        rem -= n as u64;
    }
    Ok(true)
}

fn sha256_file_streaming(f: &mut File) -> Result<[u8; 32]> {
    f.seek(SeekFrom::Start(0))?;
    let mut sha = OvlSha256::new();
    let mut buf = vec![0u8; IO_CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    Ok(sha.finalize())
}

fn copy_range_streaming(
    src: &mut File,
    off: u64,
    len: u64,
    dst: &mut BufWriter<File>,
    buf: &mut [u8],
) -> Result<()> {
    src.seek(SeekFrom::Start(off))?;
    let mut rem = len;
    while rem > 0 {
        let n = (rem as usize).min(buf.len());
        src.read_exact(&mut buf[..n])?;
        dst.write_all(&buf[..n])?;
        rem -= n as u64;
    }
    Ok(())
}

/// Reads `[virt_off .. virt_off + dst.len())` from a parsed `G6OV` overlay using `base` + `delta`.
pub fn read_virtual_range_from_ovl(
    ovl: &crate::pc_ovl_format::ParsedPcOvl,
    base: &mut File,
    delta: &mut File,
    mut virt_off: u64,
    mut dst: &mut [u8],
) -> Result<()> {
    anyhow::ensure!(
        virt_off
            .checked_add(dst.len() as u64)
            .is_some_and(|e| e <= ovl.virtual_size),
        "virtual read [{virt_off:#x}..+{:#x}) exceeds virtual_size {:#x}",
        dst.len(),
        ovl.virtual_size
    );
    while !dst.is_empty() {
        let ext = ovl
            .find_extent(virt_off)
            .with_context(|| format!("missing extent at virt_off={virt_off:#x}"))?;
        let in_ext = virt_off - ext.virt_off;
        let take = ((ext.len - in_ext) as usize).min(dst.len());
        match ext.source {
            EXTENT_SRC_ZERO => {
                dst[..take].fill(0);
            }
            EXTENT_SRC_BASE => {
                base.seek(SeekFrom::Start(ext.phys_off + in_ext))?;
                base.read_exact(&mut dst[..take])?;
            }
            EXTENT_SRC_DELTA => {
                delta.seek(SeekFrom::Start(ext.phys_off + in_ext))?;
                delta.read_exact(&mut dst[..take])?;
            }
            other => bail!("invalid extent source {other}"),
        }
        virt_off += take as u64;
        dst = &mut dst[take..];
    }
    Ok(())
}

/// Independently verifies a `.pc_ovl` file against `orig_path` and (optionally) byte-verifies
/// `verify_samples` virtual slices (plus start/TOC/end boundaries) against `cooked_path`.
pub fn verify_pc_ovl_file(
    ovl_path: &Path,
    orig_path: &Path,
    cooked_path: Option<&Path>,
    verify_samples: usize,
) -> Result<(crate::pc_ovl_format::ParsedPcOvl, usize)> {
    let mut delta_f =
        File::open(ovl_path).with_context(|| format!("open {}", ovl_path.display()))?;
    let ovl = parse_and_validate_pc_ovl_handle(&mut delta_f)
        .map_err(|e| anyhow::anyhow!("validate {} failed: {e}", ovl_path.display()))?;
    let mut base_f =
        File::open(orig_path).with_context(|| format!("open base {}", orig_path.display()))?;
    let base_len = base_f.metadata()?.len();
    anyhow::ensure!(
        base_len == ovl.base_expected_size,
        "base size mismatch for {}: actual={base_len} != expected={}",
        orig_path.display(),
        ovl.base_expected_size
    );

    let mut checked = 0usize;
    if let Some(cp) = cooked_path {
        let mut cooked_f =
            File::open(cp).with_context(|| format!("open cooked {}", cp.display()))?;
        let cooked_len = cooked_f.metadata()?.len();
        anyhow::ensure!(
            cooked_len == ovl.virtual_size,
            "cooked size mismatch: actual={cooked_len} != ovl virtual_size={}",
            ovl.virtual_size
        );

        let mut check_slice = |off: u64, len: usize| -> Result<()> {
            if off >= ovl.virtual_size || len == 0 {
                return Ok(());
            }
            let take = ((ovl.virtual_size - off) as usize).min(len);
            let mut a = vec![0u8; take];
            let mut b = vec![0u8; take];
            read_virtual_range_from_ovl(&ovl, &mut base_f, &mut delta_f, off, &mut a)?;
            cooked_f.seek(SeekFrom::Start(off))?;
            cooked_f.read_exact(&mut b)?;
            anyhow::ensure!(
                a == b,
                "virtual byte mismatch at off={off:#x} len={take}!"
            );
            checked += 1;
            Ok(())
        };

        // 1. Always verify full top-level header + first 64 KiB + last 64 KiB
        check_slice(0, 65536)?;
        if ovl.virtual_size > 65536 {
            check_slice(ovl.virtual_size - 65536, 65536)?;
        }

        // 2. Verify extent boundary crossings & uniform random samples across all extents
        let n_ext = ovl.extents.len();
        let step = (n_ext / verify_samples.max(1)).max(1);
        for i in (0..n_ext).step_by(step) {
            let ext = ovl.extents[i];
            // Check crossing into this extent (if virt_off >= 128)
            let start = ext.virt_off.saturating_sub(128);
            check_slice(start, 4096)?;
            // Check middle of extent
            if ext.len > 8192 {
                check_slice(ext.virt_off + ext.len / 2, 4096)?;
            }
        }
    }

    Ok((ovl, checked))
}

/// Converts `<cooked_path>` into a lossless `G6OV` v1 `.pc_ovl` file backed read-only by `<orig_path>`.
#[allow(clippy::too_many_arguments)]
pub fn shrink_rpf9_to_overlay(
    cooked_path: &Path,
    orig_path: &Path,
    out_ovl_path: &Path,
    rel_path: &str,
    exe_path: &Path,
    base_sha256_hex: Option<&str>,
    verify_samples: usize,
) -> Result<ShrinkOverlaySummary> {
    let t0 = Instant::now();
    let rel_norm = rel_path.trim().replace('\\', "/").to_ascii_lowercase();
    let mut cooked_f =
        File::open(cooked_path).with_context(|| format!("open cooked {}", cooked_path.display()))?;
    let mut orig_f =
        File::open(orig_path).with_context(|| format!("open orig {}", orig_path.display()))?;

    let cooked_len = cooked_f.metadata()?.len();
    let orig_len = orig_f.metadata()?.len();

    let tfit = Tfit2Context::load_from_exe(exe_path)?;
    let cooked_toc_buf = read_top_toc_buf(&mut cooked_f, cooked_len)?;
    let cooked_toc = parse_unencrypted_toc(&cooked_toc_buf)
        .or_else(|_| parse_and_decrypt_toc(&cooked_toc_buf, &tfit))
        .context("parse cooked top-level RPF9 TOC")?;

    let orig_toc_buf = read_top_toc_buf(&mut orig_f, orig_len)?;
    let orig_toc = parse_and_decrypt_toc(&orig_toc_buf, &tfit)
        .context("parse/decrypt original top-level RPF9 TOC")?;

    let (c_files, c_rscs) = extract_top_level_entries(&cooked_toc, cooked_len);
    let (o_files, o_rscs) = extract_top_level_entries(&orig_toc, orig_len);

    // Pair cooked items with original items by matching table row index
    let mut spans: Vec<TopSpan> = Vec::with_capacity(c_files.len() + c_rscs.len());
    for (fi, &(coff, clen)) in c_files.iter().enumerate() {
        if clen == 0 || coff < cooked_toc.sz1 as u64 {
            continue;
        }
        let orig_cand = o_files.get(fi).copied().filter(|&(_, olen)| olen == clen);
        spans.push(TopSpan {
            cooked_off: coff,
            cooked_len: clen,
            orig_cand,
        });
    }
    for (ri, &(coff, clen)) in c_rscs.iter().enumerate() {
        if clen == 0 || coff < cooked_toc.sz1 as u64 {
            continue;
        }
        let orig_cand = o_rscs.get(ri).copied().filter(|&(_, olen)| olen == clen);
        spans.push(TopSpan {
            cooked_off: coff,
            cooked_len: clen,
            orig_cand,
        });
    }
    spans.sort_unstable_by_key(|s| (s.cooked_off, std::cmp::Reverse(s.cooked_len)));

    // Deduplicate identical spans; drop any partial overlap (falls back safely to Delta)
    let mut clean_spans: Vec<TopSpan> = Vec::with_capacity(spans.len());
    for sp in spans {
        if let Some(last) = clean_spans.last_mut() {
            let last_end = last.cooked_off + last.cooked_len;
            if sp.cooked_off == last.cooked_off && sp.cooked_len == last.cooked_len {
                continue;
            }
            if sp.cooked_off < last_end {
                // Overlapping cooked entries -> force merged Delta for safety
                let merged_end = last_end.max(sp.cooked_off + sp.cooked_len);
                last.cooked_len = merged_end - last.cooked_off;
                last.orig_cand = None;
                continue;
            }
        }
        clean_spans.push(sp);
    }

    let base_sha256: [u8; 32] = if let Some(h) = base_sha256_hex {
        ovl_hex_decode_32(h).with_context(|| format!("invalid --base-sha256 '{h}'"))?
    } else {
        sha256_file_streaming(&mut orig_f)?
    };

    // Classify every byte of [0 .. cooked_len) into Zero / Base (byte-verified!) / Delta
    let mut buf_a = vec![0u8; IO_CHUNK];
    let mut buf_b = vec![0u8; IO_CHUNK];
    let mut raw_extents: Vec<ExtentRecord> = Vec::with_capacity(clean_spans.len() * 2 + 4);
    let mut matched_items = 0usize;
    let mut modified_items = 0usize;

    let push_gap = |cooked_f: &mut File,
                    buf: &mut [u8],
                    out: &mut Vec<ExtentRecord>,
                    start: u64,
                    end: u64|
     -> Result<()> {
        if end <= start {
            return Ok(());
        }
        let len = end - start;
        if range_is_all_zero(cooked_f, start, len, buf)? {
            out.push(ExtentRecord {
                virt_off: start,
                len,
                phys_off: 0,
                source: EXTENT_SRC_ZERO,
                reserved: 0,
            });
        } else {
            out.push(ExtentRecord {
                virt_off: start,
                len,
                phys_off: 0, // assigned after coalescing
                source: EXTENT_SRC_DELTA,
                reserved: 0,
            });
        }
        Ok(())
    };

    // Top-level TOC [0 .. sz1) is always Delta (unencrypted PC TOC with SHA-256 manifest)
    let toc_end = cooked_toc.sz1 as u64;
    raw_extents.push(ExtentRecord {
        virt_off: 0,
        len: toc_end,
        phys_off: 0,
        source: EXTENT_SRC_DELTA,
        reserved: 0,
    });
    let mut cursor = toc_end;

    for (idx, sp) in clean_spans.iter().enumerate() {
        if sp.cooked_off > cursor {
            push_gap(&mut cooked_f, &mut buf_a, &mut raw_extents, cursor, sp.cooked_off)?;
        }
        let mut is_base = false;
        if let Some((o_off, o_len)) = sp.orig_cand {
            if o_len == sp.cooked_len
                && o_off.checked_add(o_len).is_some_and(|e| e <= orig_len)
                && ranges_equal_streaming(
                    &mut cooked_f,
                    sp.cooked_off,
                    &mut orig_f,
                    o_off,
                    sp.cooked_len,
                    &mut buf_a,
                    &mut buf_b,
                )?
            {
                raw_extents.push(ExtentRecord {
                    virt_off: sp.cooked_off,
                    len: sp.cooked_len,
                    phys_off: o_off,
                    source: EXTENT_SRC_BASE,
                    reserved: 0,
                });
                is_base = true;
                matched_items += 1;
            }
        }
        if !is_base {
            raw_extents.push(ExtentRecord {
                virt_off: sp.cooked_off,
                len: sp.cooked_len,
                phys_off: 0,
                source: EXTENT_SRC_DELTA,
                reserved: 0,
            });
            modified_items += 1;
        }
        cursor = sp.cooked_off + sp.cooked_len;
        if (idx + 1) % 500 == 0 || idx + 1 == clean_spans.len() {
            println!(
                "  [shrink-ovl {rel_norm}] scanned {}/{} items (matched_base={matched_items}, delta={modified_items})",
                idx + 1,
                clean_spans.len()
            );
        }
    }
    if cursor < cooked_len {
        push_gap(&mut cooked_f, &mut buf_a, &mut raw_extents, cursor, cooked_len)?;
    }

    // Merge consecutive Delta spans BEFORE assigning delta phys_off so Delta data is maximally contiguous!
    let mut pre_merged: Vec<ExtentRecord> = Vec::with_capacity(raw_extents.len());
    for ext in raw_extents {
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
    let mut extents = coalesce_extents(pre_merged);
    let (_, delta_data_off) = compute_ovl_layout(rel_norm.len(), extents.len());

    // Assign sequential delta physical offsets (16B-aligned inside delta region for clean NVMe alignment)
    let mut delta_cursor = delta_data_off;
    let mut base_mapped_bytes = 0u64;
    let mut delta_payload_bytes = 0u64;
    let mut zero_bytes = 0u64;
    for ext in &mut extents {
        match ext.source {
            EXTENT_SRC_ZERO => zero_bytes += ext.len,
            EXTENT_SRC_BASE => base_mapped_bytes += ext.len,
            EXTENT_SRC_DELTA => {
                ext.phys_off = delta_cursor;
                delta_cursor += ext.len;
                delta_payload_bytes += ext.len;
            }
            _ => unreachable!(),
        }
    }
    let delta_file_size = delta_cursor;

    let prefix = encode_ovl_metadata_prefix(
        &rel_norm,
        cooked_len,
        orig_len,
        base_sha256,
        &extents,
        delta_file_size,
    )
    .map_err(|e| anyhow::anyhow!("encode_ovl_metadata_prefix: {e}"))?;

    if let Some(parent) = out_ovl_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = out_ovl_path.with_extension("pc_ovl.tmp");
    let write_res = (|| -> Result<()> {
        let out_f = File::create(&tmp_path)
            .with_context(|| format!("create {}", tmp_path.display()))?;
        let mut w = BufWriter::with_capacity(IO_CHUNK, out_f);
        w.write_all(&prefix)?;
        for ext in &extents {
            if ext.source == EXTENT_SRC_DELTA {
                copy_range_streaming(&mut cooked_f, ext.virt_off, ext.len, &mut w, &mut buf_a)?;
            }
        }
        w.flush()?;
        w.into_inner()?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Independent read-back + sample byte-exact verification BEFORE atomic publish!
    let (_parsed, verified) =
        match verify_pc_ovl_file(&tmp_path, orig_path, Some(cooked_path), verify_samples) {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
        };

    if out_ovl_path.exists() {
        let _ = std::fs::remove_file(out_ovl_path);
    }
    std::fs::rename(&tmp_path, out_ovl_path)
        .with_context(|| format!("rename {} -> {}", tmp_path.display(), out_ovl_path.display()))?;

    let elapsed_s = t0.elapsed().as_secs_f64();
    println!(
        "SHRINK_RPF9_OVL DONE in {elapsed_s:.2}s: {rel_norm} | virt={:.3} GiB -> delta={:.3} GiB (saved {:.3} GiB / -{:.1}%) | base_mapped={:.3} GiB zero={:.3} MiB extents={} (base_items={matched_items}, mod_items={modified_items}) verified={verified} base_sha256={}",
        cooked_len as f64 / (1024.0 * 1024.0 * 1024.0),
        delta_file_size as f64 / (1024.0 * 1024.0 * 1024.0),
        (cooked_len.saturating_sub(delta_file_size)) as f64 / (1024.0 * 1024.0 * 1024.0),
        100.0 * (cooked_len.saturating_sub(delta_file_size) as f64) / (cooked_len.max(1) as f64),
        base_mapped_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        zero_bytes as f64 / (1024.0 * 1024.0),
        extents.len(),
        ovl_hex_encode_32(&base_sha256),
    );

    Ok(ShrinkOverlaySummary {
        rel_path: rel_norm,
        virtual_size: cooked_len,
        base_file_size: orig_len,
        delta_file_size,
        base_mapped_bytes,
        delta_payload_bytes,
        zero_bytes,
        extent_count: extents.len(),
        matched_items,
        modified_items,
        verified_samples: verified,
        elapsed_s,
    })
}

/// Phase 4: Losslessly expands a `G6OV` v1 `.pc_ovl` back into a standalone self-contained RPF9
/// file by streaming `Base` (strict read-only `orig_path`), `Delta` (`ovl_path`), and `Zero`
/// extents atomically via `<out>.expand_tmp` + verification. Enables 1-click revert from RO-reuse
/// overlay mode back to 100% independent PC mode with zero re-cooking.
pub fn expand_pc_ovl_to_rpf9(
    ovl_path: &Path,
    orig_path: &Path,
    out_rpf_path: &Path,
    verify_samples: usize,
) -> Result<u64> {
    let t0 = Instant::now();
    let mut delta_f =
        File::open(ovl_path).with_context(|| format!("open ovl {}", ovl_path.display()))?;
    let ovl = parse_and_validate_pc_ovl_handle(&mut delta_f)
        .map_err(|e| anyhow::anyhow!("validate {} failed: {e}", ovl_path.display()))?;
    let mut base_f =
        File::open(orig_path).with_context(|| format!("open orig {}", orig_path.display()))?;
    let base_len = base_f.metadata()?.len();
    anyhow::ensure!(
        base_len == ovl.base_expected_size,
        "orig base size mismatch for {}: actual={base_len} != expected={}",
        orig_path.display(),
        ovl.base_expected_size
    );

    if let Some(parent) = out_rpf_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = out_rpf_path.with_extension("rpf.expand_tmp");
    let mut io_buf = vec![0u8; IO_CHUNK];
    let zeros = vec![0u8; IO_CHUNK];

    let write_res = (|| -> Result<()> {
        let out_f = File::create(&tmp_path)
            .with_context(|| format!("create {}", tmp_path.display()))?;
        let mut w = BufWriter::with_capacity(IO_CHUNK, out_f);
        let mut written = 0u64;
        for ext in ovl.extents.iter() {
            anyhow::ensure!(
                ext.virt_off == written,
                "extent discontinuity: virt_off={:#x} != written={written:#x}",
                ext.virt_off
            );
            match ext.source {
                EXTENT_SRC_ZERO => {
                    let mut rem = ext.len;
                    while rem > 0 {
                        let take = (rem as usize).min(zeros.len());
                        w.write_all(&zeros[..take])?;
                        rem -= take as u64;
                    }
                }
                EXTENT_SRC_BASE => {
                    copy_range_streaming(&mut base_f, ext.phys_off, ext.len, &mut w, &mut io_buf)?;
                }
                EXTENT_SRC_DELTA => {
                    copy_range_streaming(&mut delta_f, ext.phys_off, ext.len, &mut w, &mut io_buf)?;
                }
                other => bail!("invalid extent source {other}"),
            }
            written += ext.len;
        }
        anyhow::ensure!(
            written == ovl.virtual_size,
            "expanded byte count {written} != virtual_size {}",
            ovl.virtual_size
        );
        w.flush()?;
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Verify expanded file matches `.pc_ovl` virtual view BEFORE atomic publish!
    let (_parsed, checked) =
        match verify_pc_ovl_file(ovl_path, orig_path, Some(&tmp_path), verify_samples) {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
        };

    if out_rpf_path.exists() {
        let bak = out_rpf_path.with_extension("rpf.expand_bak");
        let _ = std::fs::remove_file(&bak);
        std::fs::rename(out_rpf_path, &bak)?;
        if let Err(e) = std::fs::rename(&tmp_path, out_rpf_path) {
            let _ = std::fs::rename(&bak, out_rpf_path);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }
        let _ = std::fs::remove_file(&bak);
    } else {
        std::fs::rename(&tmp_path, out_rpf_path)?;
    }

    println!(
        "EXPAND_PC_OVL DONE in {:.2}s: {} -> {} ({:.3} GiB, verified={checked} slices)",
        t0.elapsed().as_secs_f64(),
        ovl_path.display(),
        out_rpf_path.display(),
        ovl.virtual_size as f64 / (1024.0 * 1024.0 * 1024.0),
    );
    Ok(ovl.virtual_size)
}
