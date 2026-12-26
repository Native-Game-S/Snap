//! Offline PC-Linear RPF9 Texture Sidecar Builder (`rpf_textures_pc.pak` / `G6TX`).
//!
//! Enables **100% HC-1 Compliance (ZERO signature/decryption/integrity bypass)**:
//! - All original Rockstar `.rpf` archives stay 100% UNMODIFIED (passing genuine RSA-2048,
//!   TFIT2 decryption, and TOC integrity verification with ZERO binary patches to the EXE!).
//! - Every swizzled `grcTexture` across all `.rpf` archives (and arbitrarily nested RPFs)
//!   is detiled ONCE offline into exact PC D3D12 `GetCopyableFootprints` linear layout
//!   (`256B` row pitch, `512B` subresource placement align), zlib-1 compressed, deduplicated
//!   by 128-bit `blake3` fingerprint, and written to a single sorted-index pack file.

use crate::addrlib::Dimension;
use crate::cook_rsc::{compute_pc_linear_layout, detect_grc_textures, detile_texture_to_pc_linear};
use crate::rpf9::{
    RPF9_MAGIC, TBL_CHUNKS, TBL_FILES, TBL_RSC, decode_chunk_entry, parse_and_decrypt_toc,
    zlib_compress, zlib_decompress_exact,
};
use crate::tfit2::Tfit2Context;
use anyhow::{Context, Result};
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const G6TX_MAGIC: &[u8; 4] = b"G6TX";
pub const G6TX_VERSION: u32 = 2;

#[derive(Clone, Copy, Debug)]
pub struct SidecarIndexEntry {
    pub key: [u8; 16],
    pub data_offset: u64,
    pub comp_len: u32,
    pub uncomp_len: u32,
    pub flags: u32, // 1 = zlib, 0 = raw
}

/// Deterministic 128-bit fingerprint shared identically with `runtime/gta6_win/src/pc_vram.rs`.
pub fn compute_xbox_tex_key(
    d3d_dim: u32, // 2=Tex1d, 3=Tex2d, 4=Tex3d
    width: u32,
    height: u32,
    depth_or_array: u16,
    mips: u16,
    format: u32,
    swizzle: u8,
    xbox_buf: &[u8],
) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    h.update(&d3d_dim.to_le_bytes());
    h.update(&width.to_le_bytes());
    h.update(&height.to_le_bytes());
    h.update(&depth_or_array.to_le_bytes());
    h.update(&mips.to_le_bytes());
    h.update(&format.to_le_bytes());
    h.update(&[swizzle]);
    h.update(&(xbox_buf.len() as u64).to_le_bytes());
    h.update(xbox_buf);
    let out = h.finalize();
    let mut key = [0u8; 16];
    key.copy_from_slice(&out.as_bytes()[..16]);
    key
}

/// Deterministic 128-bit fast sample fingerprint (8 × 512B strided = 4 KiB) matching `pc_vram.rs`.
pub fn compute_xbox_tex_fast_key(
    d3d_dim: u32,
    width: u32,
    height: u32,
    depth_or_array: u16,
    mips: u16,
    format: u32,
    swizzle: u8,
    xbox_buf: &[u8],
) -> Option<[u8; 16]> {
    let mut h = blake3::Hasher::new();
    h.update(&d3d_dim.to_le_bytes());
    h.update(&width.to_le_bytes());
    h.update(&height.to_le_bytes());
    h.update(&depth_or_array.to_le_bytes());
    h.update(&mips.to_le_bytes());
    h.update(&format.to_le_bytes());
    h.update(&[swizzle]);
    h.update(&(xbox_buf.len() as u64).to_le_bytes());
    let mut any_nz = false;
    if xbox_buf.len() <= 4096 {
        any_nz = xbox_buf.iter().any(|&b| b != 0);
        if !any_nz {
            return None;
        }
        h.update(xbox_buf);
    } else {
        let last_off = xbox_buf.len() - 512;
        for i in 0..8usize {
            let off = (last_off * i) / 7;
            let s = &xbox_buf[off..off + 512];
            if !any_nz && s.iter().any(|&b| b != 0) {
                any_nz = true;
            }
            h.update(s);
        }
        if !any_nz {
            return None;
        }
    }
    let out = h.finalize();
    let mut key = [0u8; 16];
    key.copy_from_slice(&out.as_bytes()[..16]);
    Some(key)
}

#[derive(Default)]
pub struct SidecarSummary {
    pub rpfs_scanned: usize,
    pub nested_rpfs_scanned: usize,
    pub textures_found: u64,
    pub textures_unique: u64,
    pub textures_deduped: u64,
    pub textures_skipped: u64,
    pub raw_pc_bytes: u64,
    pub pak_bytes: u64,
}

struct PakWriter {
    writer: BufWriter<File>,
    cursor: u64,
    seen: FxHashMap<[u8; 16], SidecarIndexEntry>,
    summary: SidecarSummary,
}

impl PakWriter {
    fn create(dst: &Path) -> Result<Self> {
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = File::create(dst).with_context(|| format!("creating {}", dst.display()))?;
        f.write_all(&[0u8; 32])?; // placeholder header
        Ok(Self {
            writer: BufWriter::with_capacity(4 * 1024 * 1024, f),
            cursor: 32,
            seen: FxHashMap::default(),
            summary: SidecarSummary::default(),
        })
    }

    fn add_texture(&mut self, key: [u8; 16], pc_linear: &[u8], comp_bytes: &[u8], is_zlib: bool) -> Result<()> {
        self.summary.textures_found += 1;
        if self.seen.contains_key(&key) {
            self.summary.textures_deduped += 1;
            return Ok(());
        }
        let payload = if is_zlib { comp_bytes } else { pc_linear };
        let data_offset = self.cursor;
        self.writer.write_all(payload)?;
        self.cursor += payload.len() as u64;
        self.summary.textures_unique += 1;
        self.summary.raw_pc_bytes += pc_linear.len() as u64;
        self.seen.insert(
            key,
            SidecarIndexEntry {
                key,
                data_offset,
                comp_len: payload.len() as u32,
                uncomp_len: pc_linear.len() as u32,
                flags: u32::from(is_zlib),
            },
        );
        Ok(())
    }

    fn finish(mut self) -> Result<SidecarSummary> {
        let mut entries: Vec<SidecarIndexEntry> = self.seen.into_values().collect();
        entries.sort_unstable_by_key(|e| e.key);
        let index_offset = self.cursor;
        for e in &entries {
            self.writer.write_all(&e.key)?;
            self.writer.write_all(&e.data_offset.to_le_bytes())?;
            self.writer.write_all(&e.comp_len.to_le_bytes())?;
            self.writer.write_all(&e.uncomp_len.to_le_bytes())?;
            self.writer.write_all(&e.flags.to_le_bytes())?;
            self.writer.write_all(&0u32.to_le_bytes())?;
        }
        let index_bytes = (entries.len() * 40) as u64;
        self.cursor += index_bytes;
        let mut f = self.writer.into_inner()?;
        f.seek(SeekFrom::Start(0))?;
        let mut hdr = [0u8; 32];
        hdr[0..4].copy_from_slice(G6TX_MAGIC);
        hdr[4..8].copy_from_slice(&G6TX_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        hdr[16..24].copy_from_slice(&index_offset.to_le_bytes());
        hdr[24..32].copy_from_slice(&index_bytes.to_le_bytes());
        f.write_all(&hdr)?;
        f.flush()?;
        self.summary.pak_bytes = self.cursor;
        Ok(self.summary)
    }
}

struct CookedItem {
    key: [u8; 16],
    pc_linear: Vec<u8>,
    comp: Vec<u8>,
    is_zlib: bool,
}

fn extract_from_nested_rpf(
    src: &[u8],
    tfit: &Tfit2Context,
    zlib_level: i32,
    out: &mut Vec<CookedItem>,
    nested_count: &mut usize,
    skipped: &mut u64,
) -> Result<()> {
    if src.len() < 0x40 || &src[0..4] != RPF9_MAGIC {
        return Ok(());
    }
    *nested_count += 1;
    let Ok(toc) = parse_and_decrypt_toc(src, tfit) else {
        return Ok(());
    };

    // Recurse into nested sub-RPFs if this archive has a FILES table
    if let Some(ft) = toc.tables.get(&TBL_FILES).copied() {
        for i in 0..ft.count as usize {
            let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into().unwrap());
            let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into().unwrap());
            let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
            let len = (q1 * 16) as usize;
            if (q0 >> 40) == 0 && len >= 0x40 && off + len <= src.len() && &src[off..off + 4] == RPF9_MAGIC {
                extract_from_nested_rpf(&src[off..off + len], tfit, zlib_level, out, nested_count, skipped)?;
            }
        }
    }

    let (Some(rt), Some(ct)) = (toc.tables.get(&TBL_RSC).copied(), toc.tables.get(&TBL_CHUNKS).copied()) else {
        return Ok(());
    };

    for entry_idx in 0..toc.num_entries {
        let Some(ri) = toc.cell(entry_idx, rt.col_idx) else {
            continue;
        };
        let Some(ci) = toc.cell(entry_idx, ct.col_idx) else {
            continue;
        };
        let ro = toc.sec5 + rt.offset as usize + ri * rt.stride as usize;
        let sys_word = u32::from_le_bytes(toc.bytes[ro..ro + 4].try_into().unwrap());
        let gfx_word = u32::from_le_bytes(toc.bytes[ro + 4..ro + 8].try_into().unwrap());
        let off16 = u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into().unwrap()) as usize;
        let sys_bytes = (sys_word & !0xF) as usize;
        let gfx_bytes = (gfx_word & !0xF) as usize;
        if gfx_bytes == 0 || sys_bytes < 0x50 {
            continue;
        }
        let disk_start = off16 * 16;
        if disk_start + 0x10 > src.len() {
            continue;
        }

        let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
        let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into().unwrap()) as usize;
        let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into().unwrap()) as usize;
        let cver = (u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into().unwrap()) >> 8) as u8;
        if n_ch == 0 || !matches!(cver, 2 | 4) {
            continue;
        }

        let mut chunks = Vec::with_capacity(n_ch);
        let mut ok = true;
        for k in 0..n_ch {
            let cpos = co + c_rel + k * 8;
            if cpos + 8 > toc.bytes.len() {
                ok = false;
                break;
            }
            let val = u64::from_le_bytes(toc.bytes[cpos..cpos + 8].try_into().unwrap());
            match decode_chunk_entry(val, cver) {
                Some(dc) if dc.codec == 0 || dc.codec == 3 => chunks.push(dc),
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }

        // Decompress System segment first to reject non-texture resources quickly
        let mut raw = Vec::with_capacity(sys_bytes);
        let mut cur = disk_start + 0x10;
        let mut ci_k = 0usize;
        while ci_k < n_ch && raw.len() < sys_bytes {
            let dc = chunks[ci_k];
            if cur + dc.comp_aligned as usize > src.len() {
                ok = false;
                break;
            }
            let s = &src[cur..cur + dc.comp_exact as usize];
            match dc.codec {
                0 => raw.extend_from_slice(s),
                3 => match zlib_decompress_exact(s, dc.uncomp_bytes as usize) {
                    Ok(v) => raw.extend_from_slice(&v),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                },
                _ => {
                    ok = false;
                    break;
                }
            }
            cur += dc.comp_aligned as usize;
            ci_k += 1;
        }
        if !ok || raw.len() < sys_bytes {
            continue;
        }

        let detected = detect_grc_textures(&raw[..sys_bytes], gfx_bytes);
        if detected.is_empty() {
            continue;
        }

        // Decompress Graphics segment chunks
        raw.reserve(gfx_bytes);
        while ci_k < n_ch {
            let dc = chunks[ci_k];
            if cur + dc.comp_aligned as usize > src.len() {
                ok = false;
                break;
            }
            let s = &src[cur..cur + dc.comp_exact as usize];
            match dc.codec {
                0 => raw.extend_from_slice(s),
                3 => match zlib_decompress_exact(s, dc.uncomp_bytes as usize) {
                    Ok(v) => raw.extend_from_slice(&v),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                },
                _ => {
                    ok = false;
                    break;
                }
            }
            cur += dc.comp_aligned as usize;
            ci_k += 1;
        }
        if !ok || raw.len() < sys_bytes + gfx_bytes {
            continue;
        }

        let gfx_seg = &raw[sys_bytes..sys_bytes + gfx_bytes];
        for tex in &detected {
            let Some(pc_layout) = compute_pc_linear_layout(&tex.desc) else {
                *skipped += 1;
                continue;
            };
            let xbox_slice = &gfx_seg[tex.gfx_offset..tex.gfx_offset + tex.xbox_size];
            let Some(pc_linear) = detile_texture_to_pc_linear(tex, xbox_slice, &pc_layout) else {
                *skipped += 1;
                continue;
            };
            let d3d_dim = match tex.desc.dimension {
                Dimension::Tex1d => 2u32,
                Dimension::Tex2d => 3u32,
                Dimension::Tex3d => 4u32,
            };
            let key = compute_xbox_tex_key(
                d3d_dim,
                tex.desc.width,
                tex.desc.height,
                tex.desc.depth_or_array as u16,
                tex.desc.mips as u16,
                tex.desc.format,
                tex.desc.swizzle.0 as u8,
                xbox_slice,
            );
            let (comp, is_zlib) = match zlib_compress(&pc_linear, zlib_level) {
                Ok(c) if c.len() + 64 < pc_linear.len() => (c, true),
                _ => (Vec::new(), false),
            };
            out.push(CookedItem {
                key,
                pc_linear,
                comp,
                is_zlib,
            });
        }
    }
    Ok(())
}

fn collect_rpfs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            collect_rpfs(&p, out)?;
        } else if p
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("rpf"))
        {
            out.push(p);
        }
    }
    Ok(())
}

pub fn build_sidecar_pack(
    src_root: &Path,
    dst_pak: &Path,
    tfit: &Tfit2Context,
    zlib_level: i32,
    threads: usize,
) -> Result<SidecarSummary> {
    let mut rpfs = Vec::new();
    collect_rpfs(src_root, &mut rpfs)?;
    rpfs.sort();

    let pak = Mutex::new(PakWriter::create(dst_pak)?);

    for rpf_path in &rpfs {
        let rel = rpf_path.strip_prefix(src_root).unwrap_or(rpf_path);
        let mut f = File::open(rpf_path)?;
        let flen = f.metadata()?.len();
        if flen < 0x40 {
            continue;
        }
        let mut hdr = [0u8; 0x40];
        f.read_exact(&mut hdr)?;
        if &hdr[0..4] != RPF9_MAGIC {
            continue;
        }
        let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
        f.seek(SeekFrom::Start(0))?;
        let mut toc_raw = vec![0u8; sz1];
        f.read_exact(&mut toc_raw)?;
        let Ok(toc) = parse_and_decrypt_toc(&toc_raw, tfit) else {
            continue;
        };

        let before_unique = pak.lock().summary.textures_unique;
        pak.lock().summary.rpfs_scanned += 1;

        let Some(ft) = toc.tables.get(&TBL_FILES).copied() else {
            let mut all = Vec::with_capacity(flen as usize);
            f.seek(SeekFrom::Start(0))?;
            f.read_to_end(&mut all)?;
            let mut items = Vec::new();
            let mut nested = 0usize;
            let mut skipped = 0u64;
            extract_from_nested_rpf(&all, tfit, zlib_level, &mut items, &mut nested, &mut skipped)?;
            let mut pw = pak.lock();
            pw.summary.nested_rpfs_scanned += nested;
            pw.summary.textures_skipped += skipped;
            for it in items {
                pw.add_texture(it.key, &it.pc_linear, &it.comp, it.is_zlib)?;
            }
            continue;
        };

        // Collect all nested RPF spans from this top-level RPF
        let mut nested_spans: Vec<(u64, u64)> = Vec::new();
        for i in 0..ft.count as usize {
            let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
            let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let len = q1 * 16;
            if (q0 >> 40) == 0 && len >= 0x40 && off + len <= flen {
                nested_spans.push((off, len));
            }
        }
        if nested_spans.is_empty() {
            continue;
        }

        // Stream in bounded 256 MiB batches across `threads` worker threads
        let batch_cap = threads.max(1) * 2;
        let mut cursor = 0usize;
        while cursor < nested_spans.len() {
            let mut batch: Vec<Vec<u8>> = Vec::new();
            let mut ram = 0u64;
            while cursor < nested_spans.len() && batch.len() < batch_cap {
                let (off, len) = nested_spans[cursor];
                if !batch.is_empty() && ram + len > 256 * 1024 * 1024 {
                    break;
                }
                f.seek(SeekFrom::Start(off))?;
                let mut magic = [0u8; 4];
                f.read_exact(&mut magic)?;
                cursor += 1;
                if &magic != RPF9_MAGIC {
                    continue;
                }
                let mut buf = vec![0u8; len as usize];
                buf[0..4].copy_from_slice(&magic);
                f.read_exact(&mut buf[4..])?;
                ram += len;
                batch.push(buf);
            }
            if batch.is_empty() {
                continue;
            }
            let results: Vec<(Vec<CookedItem>, usize, u64)> = std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(batch.len());
                for buf in batch {
                    handles.push(s.spawn(move || {
                        let mut items = Vec::new();
                        let mut nested = 0usize;
                        let mut skipped = 0u64;
                        let _ = extract_from_nested_rpf(
                            &buf,
                            tfit,
                            zlib_level,
                            &mut items,
                            &mut nested,
                            &mut skipped,
                        );
                        (items, nested, skipped)
                    }));
                }
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let mut pw = pak.lock();
            for (items, nested, skipped) in results {
                pw.summary.nested_rpfs_scanned += nested;
                pw.summary.textures_skipped += skipped;
                for it in items {
                    pw.add_texture(it.key, &it.pc_linear, &it.comp, it.is_zlib)?;
                }
            }
        }

        let after_unique = pak.lock().summary.textures_unique;
        let added = after_unique - before_unique;
        if added > 0 {
            println!(
                "  Sidecar {:45} +{:6} unique textures (total={})",
                rel.display(),
                added,
                after_unique
            );
        }
    }

    pak.into_inner().finish()
}

fn extract_fast_keys_from_nested_rpf(
    src: &[u8],
    tfit: &Tfit2Context,
    out: &mut Vec<([u8; 16], Option<[u8; 16]>)>,
) {
    if src.len() < 0x40 || &src[0..4] != RPF9_MAGIC {
        return;
    }
    let Ok(toc) = parse_and_decrypt_toc(src, tfit) else {
        return;
    };
    if let Some(ft) = toc.tables.get(&TBL_FILES).copied() {
        for i in 0..ft.count as usize {
            let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into().unwrap());
            let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into().unwrap());
            let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
            let len = (q1 * 16) as usize;
            if (q0 >> 40) == 0 && len >= 0x40 && off + len <= src.len() && &src[off..off + 4] == RPF9_MAGIC {
                extract_fast_keys_from_nested_rpf(&src[off..off + len], tfit, out);
            }
        }
    }
    let (Some(rt), Some(ct)) = (toc.tables.get(&TBL_RSC).copied(), toc.tables.get(&TBL_CHUNKS).copied()) else {
        return;
    };
    for entry_idx in 0..toc.num_entries {
        let (Some(ri), Some(ci)) = (toc.cell(entry_idx, rt.col_idx), toc.cell(entry_idx, ct.col_idx)) else {
            continue;
        };
        let ro = toc.sec5 + rt.offset as usize + ri * rt.stride as usize;
        let sys_word = u32::from_le_bytes(toc.bytes[ro..ro + 4].try_into().unwrap());
        let gfx_word = u32::from_le_bytes(toc.bytes[ro + 4..ro + 8].try_into().unwrap());
        let off16 = u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into().unwrap()) as usize;
        let sys_bytes = (sys_word & !0xF) as usize;
        let gfx_bytes = (gfx_word & !0xF) as usize;
        if gfx_bytes == 0 || sys_bytes < 0x50 {
            continue;
        }
        let disk_start = off16 * 16;
        if disk_start + 0x10 > src.len() {
            continue;
        }
        let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
        let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into().unwrap()) as usize;
        let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into().unwrap()) as usize;
        let cver = (u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into().unwrap()) >> 8) as u8;
        if n_ch == 0 || !matches!(cver, 2 | 4) {
            continue;
        }
        let mut chunks = Vec::with_capacity(n_ch);
        let mut ok = true;
        for k in 0..n_ch {
            let cpos = co + c_rel + k * 8;
            if cpos + 8 > toc.bytes.len() {
                ok = false;
                break;
            }
            let val = u64::from_le_bytes(toc.bytes[cpos..cpos + 8].try_into().unwrap());
            match decode_chunk_entry(val, cver) {
                Some(dc) if dc.codec == 0 || dc.codec == 3 => chunks.push(dc),
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let mut raw = Vec::with_capacity(sys_bytes);
        let mut cur = disk_start + 0x10;
        let mut ci_k = 0usize;
        while ci_k < n_ch && raw.len() < sys_bytes {
            let dc = chunks[ci_k];
            if cur + dc.comp_aligned as usize > src.len() {
                ok = false;
                break;
            }
            let s = &src[cur..cur + dc.comp_exact as usize];
            match dc.codec {
                0 => raw.extend_from_slice(s),
                3 => match zlib_decompress_exact(s, dc.uncomp_bytes as usize) {
                    Ok(v) => raw.extend_from_slice(&v),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                },
                _ => {
                    ok = false;
                    break;
                }
            }
            cur += dc.comp_aligned as usize;
            ci_k += 1;
        }
        if !ok || raw.len() < sys_bytes {
            continue;
        }
        let detected = detect_grc_textures(&raw[..sys_bytes], gfx_bytes);
        if detected.is_empty() {
            continue;
        }
        raw.reserve(gfx_bytes);
        while ci_k < n_ch {
            let dc = chunks[ci_k];
            if cur + dc.comp_aligned as usize > src.len() {
                ok = false;
                break;
            }
            let s = &src[cur..cur + dc.comp_exact as usize];
            match dc.codec {
                0 => raw.extend_from_slice(s),
                3 => match zlib_decompress_exact(s, dc.uncomp_bytes as usize) {
                    Ok(v) => raw.extend_from_slice(&v),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                },
                _ => {
                    ok = false;
                    break;
                }
            }
            cur += dc.comp_aligned as usize;
            ci_k += 1;
        }
        if !ok || raw.len() < sys_bytes + gfx_bytes {
            continue;
        }
        let gfx_seg = &raw[sys_bytes..sys_bytes + gfx_bytes];
        for tex in &detected {
            let xbox_slice = &gfx_seg[tex.gfx_offset..tex.gfx_offset + tex.xbox_size];
            let d3d_dim = match tex.desc.dimension {
                Dimension::Tex1d => 2u32,
                Dimension::Tex2d => 3u32,
                Dimension::Tex3d => 4u32,
            };
            let full_key = compute_xbox_tex_key(
                d3d_dim,
                tex.desc.width,
                tex.desc.height,
                tex.desc.depth_or_array as u16,
                tex.desc.mips as u16,
                tex.desc.format,
                tex.desc.swizzle.0 as u8,
                xbox_slice,
            );
            let fast_key = compute_xbox_tex_fast_key(
                d3d_dim,
                tex.desc.width,
                tex.desc.height,
                tex.desc.depth_or_array as u16,
                tex.desc.mips as u16,
                tex.desc.format,
                tex.desc.swizzle.0 as u8,
                xbox_slice,
            );
            out.push((full_key, fast_key));
        }
    }
}

/// Builds companion `rpf_textures_fast.idx` (`G6FI` v1: 4 KiB strided sample -> `pak_idx`)
/// matched against an existing `rpf_textures_pc.pak` (`G6TX` v2) without detiling or recompressing!
pub fn build_fast_index(
    src_root: &Path,
    pak_path: &Path,
    dst_idx: &Path,
    tfit: &Tfit2Context,
    threads: usize,
) -> Result<(usize, usize, usize, usize)> {
    // 1. Load existing `rpf_textures_pc.pak` sorted full-key index (`full_key -> pak_idx`)
    let mut pf = File::open(pak_path).with_context(|| format!("opening {}", pak_path.display()))?;
    let mut phdr = [0u8; 32];
    pf.read_exact(&mut phdr)?;
    anyhow::ensure!(&phdr[0..4] == G6TX_MAGIC, "invalid G6TX magic");
    let pver = u32::from_le_bytes(phdr[4..8].try_into()?);
    let pak_count = u32::from_le_bytes(phdr[8..12].try_into()?) as usize;
    let index_off = u64::from_le_bytes(phdr[16..24].try_into()?);
    let index_bytes = u64::from_le_bytes(phdr[24..32].try_into()?) as usize;
    let stride = if pver >= 2 { 40usize } else { 32usize };
    anyhow::ensure!(index_bytes >= pak_count * stride, "truncated G6TX index");
    pf.seek(SeekFrom::Start(index_off))?;
    let mut raw_idx = vec![0u8; pak_count * stride];
    pf.read_exact(&mut raw_idx)?;
    let mut full_to_pak: FxHashMap<[u8; 16], u32> = FxHashMap::with_capacity_and_hasher(pak_count, Default::default());
    for i in 0..pak_count {
        let mut k = [0u8; 16];
        k.copy_from_slice(&raw_idx[i * stride..i * stride + 16]);
        full_to_pak.insert(k, i as u32);
    }
    println!(
        "Loaded {} full keys from {} (v{}); scanning source RPFs with {} threads...",
        pak_count,
        pak_path.display(),
        pver,
        threads
    );

    let mut rpfs = Vec::new();
    collect_rpfs(src_root, &mut rpfs)?;
    rpfs.sort();

    let mut fast_map: FxHashMap<[u8; 16], u32> = FxHashMap::with_capacity_and_hasher(pak_count, Default::default());
    let mut matched_pak: Vec<bool> = vec![false; pak_count];
    let mut zero_sample = 0usize;
    let mut collisions = 0usize;

    fn absorb_pairs(
        pairs: Vec<([u8; 16], Option<[u8; 16]>)>,
        full_to_pak: &FxHashMap<[u8; 16], u32>,
        fast_map: &mut FxHashMap<[u8; 16], u32>,
        matched_pak: &mut [bool],
        zero_sample: &mut usize,
        collisions: &mut usize,
    ) {
        for (full_k, fast_opt) in pairs {
            let Some(&pak_idx) = full_to_pak.get(&full_k) else {
                continue;
            };
            let Some(fk) = fast_opt else {
                *zero_sample += 1;
                continue;
            };
            matched_pak[pak_idx as usize] = true;
            match fast_map.get_mut(&fk) {
                None => {
                    fast_map.insert(fk, pak_idx);
                }
                Some(existing) => {
                    if *existing != pak_idx && *existing != u32::MAX {
                        *existing = u32::MAX;
                        *collisions += 1;
                    }
                }
            }
        }
    }

    for rpf_path in &rpfs {
        let rel = rpf_path.strip_prefix(src_root).unwrap_or(rpf_path);
        let mut f = File::open(rpf_path)?;
        let flen = f.metadata()?.len();
        if flen < 0x40 {
            continue;
        }
        let mut hdr = [0u8; 0x40];
        f.read_exact(&mut hdr)?;
        if &hdr[0..4] != RPF9_MAGIC {
            continue;
        }
        let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
        f.seek(SeekFrom::Start(0))?;
        let mut toc_raw = vec![0u8; sz1];
        f.read_exact(&mut toc_raw)?;
        let Ok(toc) = parse_and_decrypt_toc(&toc_raw, tfit) else {
            continue;
        };

        let before = fast_map.len();
        let Some(ft) = toc.tables.get(&TBL_FILES).copied() else {
            let mut all = Vec::with_capacity(flen as usize);
            f.seek(SeekFrom::Start(0))?;
            f.read_to_end(&mut all)?;
            let mut pairs = Vec::new();
            extract_fast_keys_from_nested_rpf(&all, tfit, &mut pairs);
            absorb_pairs(pairs, &full_to_pak, &mut fast_map, &mut matched_pak, &mut zero_sample, &mut collisions);
            continue;
        };

        let mut nested_spans: Vec<(u64, u64)> = Vec::new();
        for i in 0..ft.count as usize {
            let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
            let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let len = q1 * 16;
            if (q0 >> 40) == 0 && len >= 0x40 && off + len <= flen {
                nested_spans.push((off, len));
            }
        }
        if nested_spans.is_empty() {
            continue;
        }
        let batch_cap = threads.max(1) * 2;
        let mut cursor = 0usize;
        while cursor < nested_spans.len() {
            let mut batch: Vec<Vec<u8>> = Vec::new();
            let mut ram = 0u64;
            while cursor < nested_spans.len() && batch.len() < batch_cap {
                let (off, len) = nested_spans[cursor];
                if !batch.is_empty() && ram + len > 192 * 1024 * 1024 {
                    break;
                }
                f.seek(SeekFrom::Start(off))?;
                let mut magic = [0u8; 4];
                f.read_exact(&mut magic)?;
                cursor += 1;
                if &magic != RPF9_MAGIC {
                    continue;
                }
                let mut buf = vec![0u8; len as usize];
                buf[0..4].copy_from_slice(&magic);
                f.read_exact(&mut buf[4..])?;
                ram += len;
                batch.push(buf);
            }
            if batch.is_empty() {
                continue;
            }
            let results: Vec<Vec<([u8; 16], Option<[u8; 16]>)>> = std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(batch.len());
                for buf in batch {
                    handles.push(s.spawn(move || {
                        let mut pairs = Vec::new();
                        extract_fast_keys_from_nested_rpf(&buf, tfit, &mut pairs);
                        pairs
                    }));
                }
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            for pairs in results {
                absorb_pairs(pairs, &full_to_pak, &mut fast_map, &mut matched_pak, &mut zero_sample, &mut collisions);
            }
        }
        let added = fast_map.len().saturating_sub(before);
        if added > 0 {
            println!("  FastIdx {:45} +{:6} keys (total={})", rel.display(), added, fast_map.len());
        }
    }

    let mut entries: Vec<([u8; 16], u32)> = fast_map.into_iter().collect();
    entries.sort_unstable_by_key(|(k, _)| *k);
    if let Some(p) = dst_idx.parent() {
        std::fs::create_dir_all(p)?;
    }
    let out_f = File::create(dst_idx).with_context(|| format!("creating {}", dst_idx.display()))?;
    let mut w = BufWriter::with_capacity(2 * 1024 * 1024, out_f);
    w.write_all(b"G6FI")?;
    w.write_all(&1u32.to_le_bytes())?;
    w.write_all(&(entries.len() as u32).to_le_bytes())?;
    w.write_all(&(pak_count as u32).to_le_bytes())?;
    for (fk, pi) in &entries {
        w.write_all(fk)?;
        w.write_all(&pi.to_le_bytes())?;
    }
    w.flush()?;
    let matched_cnt = matched_pak.into_iter().filter(|&b| b).count();
    Ok((pak_count, entries.len(), matched_cnt, collisions))
}

pub fn audit_sidecar_rpf(rpf_path: &Path, tfit: &Tfit2Context) -> Result<()> {
    let mut f = File::open(rpf_path)?;
    let flen = f.metadata()?.len();
    let mut hdr = [0u8; 0x40];
    f.read_exact(&mut hdr)?;
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    f.seek(SeekFrom::Start(0))?;
    let mut toc_raw = vec![0u8; sz1];
    f.read_exact(&mut toc_raw)?;
    let toc = parse_and_decrypt_toc(&toc_raw, tfit)?;
    println!(
        "=== AuditSidecar {} (len={:.1} MB, has_files={}, has_rsc={}, has_enc={}) ===",
        rpf_path.display(),
        flen as f64 / 1e6,
        toc.tables.contains_key(&TBL_FILES),
        toc.tables.contains_key(&TBL_RSC),
        toc.tables.contains_key(&crate::rpf9::TBL_ENC),
    );
    let mut cver_hist: FxHashMap<u8, u64> = FxHashMap::default();
    let mut codec_hist: FxHashMap<u8, u64> = FxHashMap::default();
    let mut enc_rpfs = 0u64;
    let mut comp_files = 0u64;
    let mut det_total = 0u64;
    let mut match_2k = 0u64;
    let mut near_2k = 0u64;

    fn scan_rpf(
        src: &[u8],
        tfit: &Tfit2Context,
        cver_hist: &mut FxHashMap<u8, u64>,
        codec_hist: &mut FxHashMap<u8, u64>,
        enc_rpfs: &mut u64,
        comp_files: &mut u64,
        det_total: &mut u64,
        match_2k: &mut u64,
        near_2k: &mut u64,
    ) {
        if src.len() < 0x40 || &src[0..4] != RPF9_MAGIC {
            return;
        }
        let Ok(toc) = parse_and_decrypt_toc(src, tfit) else {
            return;
        };
        if toc.tables.contains_key(&crate::rpf9::TBL_ENC) {
            *enc_rpfs += 1;
        }
        if let Some(ft) = toc.tables.get(&TBL_FILES).copied() {
            for i in 0..ft.count as usize {
                let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
                let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into().unwrap());
                let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into().unwrap());
                let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
                let len = (q1 * 16) as usize;
                if (q0 >> 40) != 0 {
                    *comp_files += 1;
                    continue;
                }
                if len >= 0x40 && off + len <= src.len() && &src[off..off + 4] == RPF9_MAGIC {
                    scan_rpf(&src[off..off + len], tfit, cver_hist, codec_hist, enc_rpfs, comp_files, det_total, match_2k, near_2k);
                }
            }
        }
        let (Some(rt), Some(ct)) = (toc.tables.get(&TBL_RSC).copied(), toc.tables.get(&TBL_CHUNKS).copied()) else {
            return;
        };
        for entry_idx in 0..toc.num_entries {
            let (Some(ri), Some(ci)) = (toc.cell(entry_idx, rt.col_idx), toc.cell(entry_idx, ct.col_idx)) else {
                continue;
            };
            let ro = toc.sec5 + rt.offset as usize + ri * rt.stride as usize;
            let sys_bytes = (u32::from_le_bytes(toc.bytes[ro..ro + 4].try_into().unwrap()) & !0xF) as usize;
            let gfx_bytes = (u32::from_le_bytes(toc.bytes[ro + 4..ro + 8].try_into().unwrap()) & !0xF) as usize;
            let off16 = u32::from_le_bytes(toc.bytes[ro + 12..ro + 16].try_into().unwrap()) as usize;
            if gfx_bytes == 0 || sys_bytes < 0x50 {
                continue;
            }
            let co = toc.sec5 + ct.offset as usize + ci * ct.stride as usize;
            let c_rel = u32::from_le_bytes(toc.bytes[co..co + 4].try_into().unwrap()) as usize;
            let n_ch = u16::from_le_bytes(toc.bytes[co + 4..co + 6].try_into().unwrap()) as usize;
            let cver = (u16::from_le_bytes(toc.bytes[co + 6..co + 8].try_into().unwrap()) >> 8) as u8;
            *cver_hist.entry(cver).or_default() += 1;
            if n_ch == 0 {
                continue;
            }
            let mut chunks = Vec::with_capacity(n_ch);
            let mut ok = true;
            for k in 0..n_ch {
                let cpos = co + c_rel + k * 8;
                if cpos + 8 > toc.bytes.len() { ok = false; break; }
                let val = u64::from_le_bytes(toc.bytes[cpos..cpos + 8].try_into().unwrap());
                if let Some(dc) = decode_chunk_entry(val, cver) {
                    *codec_hist.entry(dc.codec).or_default() += 1;
                    if dc.codec == 0 || dc.codec == 3 { chunks.push(dc); } else { ok = false; break; }
                } else { ok = false; break; }
            }
            if !ok || !matches!(cver, 2 | 4) { continue; }
            let mut raw = Vec::with_capacity(sys_bytes);
            let mut cur = off16 * 16 + 0x10;
            let mut ci_k = 0usize;
            while ci_k < n_ch && raw.len() < sys_bytes {
                let dc = chunks[ci_k];
                if cur + dc.comp_aligned as usize > src.len() { ok = false; break; }
                let s = &src[cur..cur + dc.comp_exact as usize];
                if dc.codec == 0 { raw.extend_from_slice(s); }
                else if let Ok(v) = zlib_decompress_exact(s, dc.uncomp_bytes as usize) { raw.extend_from_slice(&v); }
                else { ok = false; break; }
                cur += dc.comp_aligned as usize;
                ci_k += 1;
            }
            if !ok || raw.len() < sys_bytes { continue; }
            let det = detect_grc_textures(&raw[..sys_bytes], gfx_bytes);
            *det_total += det.len() as u64;
            for t in &det {
                if (t.desc.width == 2048 && t.desc.height == 1024) || (t.desc.width == 512 && t.desc.height == 256) {
                    *match_2k += 1;
                    if *match_2k <= 12 {
                        println!("  DETECTED: {:?} {}x{} d={} mips={} fmt={} swz={:?} sz={} name={:?}",
                            t.desc.dimension, t.desc.width, t.desc.height, t.desc.depth_or_array, t.desc.mips, t.desc.format, t.desc.swizzle, t.xbox_size, t.name);
                    }
                }
            }
            // Also check raw sys_seg for ANY 2048x1024 fmt=98 header that failed detect_grc_textures!
            let mut o = 0usize;
            while o + 0x48 <= sys_bytes {
                let w = u16::from_le_bytes(raw[o + 0x38..o + 0x3a].try_into().unwrap());
                let h = u16::from_le_bytes(raw[o + 0x3a..o + 0x3c].try_into().unwrap());
                let fmt = raw[o + 0x3f];
                let rtype = u16::from_le_bytes(raw[o + 14..o + 16].try_into().unwrap());
                if w == 2048 && h == 1024 && fmt == 98 && rtype == 8 {
                    let already = det.iter().any(|t| t.sys_offset == o);
                    if !already {
                        *near_2k += 1;
                        if *near_2k <= 12 {
                            let vtbl = u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
                            let cnt = u32::from_le_bytes(raw[o + 8..o + 12].try_into().unwrap());
                            let bpe = u16::from_le_bytes(raw[o + 12..o + 14].try_into().unwrap());
                            let ptr18 = u64::from_le_bytes(raw[o + 0x18..o + 0x20].try_into().unwrap());
                            let ptr20 = u64::from_le_bytes(raw[o + 0x20..o + 0x28].try_into().unwrap());
                            let d = u16::from_le_bytes(raw[o + 0x3c..o + 0x3e].try_into().unwrap());
                            let dim = raw[o + 0x3e];
                            let tm = raw[o + 0x40];
                            let msaa = raw[o + 0x41];
                            let mips = raw[o + 0x42];
                            let fc = raw[o + 0x44];
                            println!("  NEAR-MISS 2048x1024 fmt=98: o={o:#x} vtbl={vtbl:#x} cnt={cnt} bpe={bpe} ptr18={ptr18:#x} ptr20={ptr20:#x} d={d} dim={dim} tm={tm} msaa={msaa} mips={mips} fc={fc:#x} gfx_bytes={gfx_bytes}");
                        }
                    }
                }
                o += 8;
            }
        }
    }

    if let Some(ft) = toc.tables.get(&TBL_FILES).copied() {
        for i in 0..ft.count as usize {
            let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
            let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let len = q1 * 16;
            if (q0 >> 40) != 0 { comp_files += 1; continue; }
            if len < 0x40 || off + len > flen { continue; }
            f.seek(SeekFrom::Start(off))?;
            let mut magic = [0u8; 4];
            f.read_exact(&mut magic)?;
            if &magic != RPF9_MAGIC { continue; }
            let mut buf = vec![0u8; len as usize];
            buf[0..4].copy_from_slice(&magic);
            f.read_exact(&mut buf[4..])?;
            scan_rpf(&buf, tfit, &mut cver_hist, &mut codec_hist, &mut enc_rpfs, &mut comp_files, &mut det_total, &mut match_2k, &mut near_2k);
        }
    }
    println!("  Summary: cver={cver_hist:?} codec={codec_hist:?} enc_rpfs={enc_rpfs} comp_files={comp_files} det_total={det_total} match_2k={match_2k} near_2k={near_2k}");
    Ok(())
}
