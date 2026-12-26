//! Offline cooked `shaders.w{wave}.rpf` + `G6PR` reader for `tools/pso_prewarm` v6.
//!
//! Reads PC SM 6.6 DXIL shaders, baked `GS_RectList_*` geometry shaders, and serialized PC `RTS0`
//! root signatures straight from cooked `assets/shaders.rpf` (`w64`) / `assets/shaders.w32.rpf`
//! (`w32`). The untouched original Xbox `shaders.rpf` and `game_scarlett_master.exe.bak` are opened
//! strictly read-only solely to map legacy 16-byte manifest keys to table positions.

use anyhow::{Context, Result, bail, ensure};
use rustc_hash::{FxHashMap, FxHashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12RootSignature};

#[path = "../../../runtime/native/src/g6pr.rs"]
pub mod g6pr;
#[path = "../../rpf9_cooker/src/cityhash.rs"]
pub mod cityhash;

const SGD5_MARKER: u32 = 0x000D_DCE7;
const TBL_FILES: u64 = 0x33f7_0dfa_f2c5_0989;
const ORIG_SGD0_OFF: u64 = 0x9000;
const ORIG_SGD0_LEN: usize = 0x1027_df13;
const ORIG_SGD2_OFF: u64 = 0x1028_7000;
const ORIG_SGD2_LEN: usize = 0x2f_1a2b;
const SGD0_TABLE_START: usize = 0x7e39;
const SGD2_TABLE_START: usize = 0x2c81;
const SH1_FILE_OFF: usize = 0x0688_cd10;
const SH1_LEN: usize = 0x38c4;
const SH2_FILE_OFF: usize = 0x0689_0630;
const SH2_LEN: usize = 0x0f7c;

pub struct CookedEntry {
    pub orig_key: [u8; 16],
    pub pc_hash: u64,
    pub dxil_blake3: [u8; 16],
    pub dxil: Vec<u8>,
    pub name: String,
    pub stage_hint: u8,
    pub rect_gs: Option<(u64, Vec<u8>)>,
}

pub struct CookedShaderStore {
    pub wave: u32,
    pub num_rts0: u32,
    pub num_gfx_progs: u32,
    pub num_comp_progs: u32,
    by_orig_key: FxHashMap<[u8; 16], Vec<usize>>,
    by_dxil_blake3: FxHashMap<[u8; 16], Vec<usize>>,
    pub entries: Vec<CookedEntry>,
    pub comp_indices: Vec<usize>,
    pub names: FxHashMap<[u8; 16], String>,
    cooked_rpf_bytes: Vec<u8>,
    rts0_cache: Vec<Mutex<Option<ID3D12RootSignature>>>,
}

unsafe impl Send for CookedShaderStore {}
unsafe impl Sync for CookedShaderStore {}

fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32> {
    ensure!(*pos + 4 <= buf.len(), "EOF reading u32 @ {:#x}", *pos);
    let v = u32::from_le_bytes(buf[*pos..*pos + 4].try_into()?);
    *pos += 4;
    Ok(v)
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64> {
    ensure!(*pos + 8 <= buf.len(), "EOF reading u64 @ {:#x}", *pos);
    let v = u64::from_le_bytes(buf[*pos..*pos + 8].try_into()?);
    *pos += 8;
    Ok(v)
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = pos.checked_add(n).context("offset overflow")?;
    ensure!(end <= buf.len(), "EOF reading {n}B @ {:#x}", *pos);
    let s = &buf[*pos..end];
    *pos = end;
    Ok(s)
}

fn inflate_raw_deflate(packed: &[u8], unpacked_size: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; unpacked_size];
    let cfg = zlib_rs::InflateConfig { window_bits: -15 };
    let (slice, rc) = zlib_rs::decompress_slice(&mut out, packed, cfg);
    ensure!(rc == zlib_rs::ReturnCode::Ok && slice.len() == unpacked_size, "inflate failed: {rc:?}");
    Ok(out)
}

fn unpack_payload(payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() >= 12 && u32::from_le_bytes(payload[0..4].try_into()?) == SGD5_MARKER {
        let n2 = u32::from_le_bytes(payload[4..8].try_into()?) as usize;
        let unp = u32::from_le_bytes(payload[8..12].try_into()?) as usize;
        ensure!(n2 == payload.len(), "SGD5 payload length mismatch");
        inflate_raw_deflate(&payload[12..], unp)
    } else if payload.len() >= 32 && &payload[0..4] == b"DXBC" {
        Ok(payload.to_vec())
    } else {
        bail!("unknown shader payload magic");
    }
}

struct RawTableRec {
    name: String,
    payload: Vec<u8>,
    hash: u64,
    meta_0x90: [u8; 0x90],
    extra: Vec<u8>,
}

fn parse_tables(buf: &[u8], pos: &mut usize, has_inline_hash: bool) -> Result<[Vec<RawTableRec>; 6]> {
    let mut tables: [Vec<RawTableRec>; 6] = Default::default();
    for ti in 0..6 {
        let cnt = read_u32(buf, pos)? as usize;
        let mut items = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            let nl = read_bytes(buf, pos, 1)?[0] as usize;
            let name_raw = read_bytes(buf, pos, nl)?;
            let name = String::from_utf8_lossy(name_raw.strip_suffix(b"\0").unwrap_or(name_raw)).into_owned();
            let ver = read_bytes(buf, pos, 1)?[0];
            ensure!(ver < 0x43, "unsupported shader ver={ver:#x}");
            let sz = read_u32(buf, pos)? as usize;
            let payload = read_bytes(buf, pos, sz)?.to_vec();
            let hash = if has_inline_hash { read_u64(buf, pos)? } else { 0 };
            let mut meta_0x90 = [0u8; 0x90];
            meta_0x90.copy_from_slice(read_bytes(buf, pos, 0x90)?);
            let xlen = read_u32(buf, pos)? as usize;
            let extra = read_bytes(buf, pos, xlen)?.to_vec();
            items.push(RawTableRec {
                name,
                payload,
                hash,
                meta_0x90,
                extra,
            });
        }
        tables[ti] = items;
    }
    Ok(tables)
}

fn parse_rect_gs_links(buf: &[u8], pos: &mut usize, cooked_t2: &[RawTableRec]) -> Result<FxHashMap<u32, u32>> {
    let mut vs_to_gs: FxHashMap<u32, u32> = FxHashMap::default();
    let neff = read_u32(buf, pos)? as usize;
    for _ in 0..neff {
        let nl = read_bytes(buf, pos, 1)?[0] as usize;
        let _ = read_bytes(buf, pos, nl)?;
        let _ = read_u32(buf, pos)?;
        let mut etabs: [Vec<u32>; 6] = Default::default();
        for ti in 0..6 {
            let c = read_u32(buf, pos)? as usize;
            let mut arr = Vec::with_capacity(c);
            for _ in 0..c {
                arr.push(read_u32(buf, pos)?);
            }
            etabs[ti] = arr;
        }
        read_bytes(buf, pos, 0x48 + 8)?;
        for stride in [0x10usize, 0x18, 0x44, 0x24, 4] {
            let n = read_u32(buf, pos)? as usize;
            read_bytes(buf, pos, n * stride)?;
        }
        let n_pass = read_u32(buf, pos)? as usize;
        for _ in 0..n_pass {
            let p = read_bytes(buf, pos, 0x18)?;
            if p[5] == 0 && p[0] != 0 && p[2] != 0 {
                let vs_g = etabs[0][(p[0] - 1) as usize];
                let gs_g = etabs[2][(p[2] - 1) as usize];
                if cooked_t2.get(gs_g as usize).is_some_and(|r| r.name.starts_with("GS_RectList_")) {
                    vs_to_gs.insert(vs_g, gs_g);
                }
            }
        }
        let n_pe = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_pe * 4)?;
        let n_s1 = read_u32(buf, pos)?;
        if n_s1 != 0x8000_0000 { read_bytes(buf, pos, n_s1 as usize)?; }
        let n_s2 = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_s2)?;
        let n_s3 = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_s3)?;
        let pf = read_u32(buf, pos)?;
        for _ in 0..(pf & 0x00FF_FFFF) {
            let sp = read_u32(buf, pos)?;
            read_bytes(buf, pos, if sp == 0x8000_0000 { 4 } else { sp as usize })?;
        }
        let n_end = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_end)?;
    }
    Ok(vs_to_gs)
}

fn find_unencrypted_sgd5_entries(rpf: &[u8]) -> Result<[(usize, usize); 2]> {
    ensure!(rpf.len() >= 0x40 && &rpf[0..4] == b"9FPR", "not an RPF9 file");
    let sz1 = u32::from_le_bytes(rpf[4..8].try_into()?) as usize;
    let toc = &rpf[..sz1];
    ensure!(toc[0x2e] != 0x09, "cooked shaders.rpf TOC must be unencrypted");
    let r11b = (toc[0x2d] & 1) as usize;
    let r8d = u16::from_le_bytes(toc[0x1a..0x1c].try_into()?) as usize;
    let r9d = u32::from_le_bytes(toc[0x1c..0x20].try_into()?) as usize;
    let r10d = u16::from_le_bytes(toc[0x20..0x22].try_into()?) as usize;
    let cnt_b = u16::from_le_bytes(toc[0x22..0x24].try_into()?) as usize;
    let f24 = u32::from_le_bytes(toc[0x24..0x28].try_into()?) as usize;
    let f2c = toc[0x2c] as usize;
    let sec1 = if r11b != 0 { (0x40 + 0xf) & !0xf } else { (0x40 + 3) & !3 };
    let align_mask = if r11b != 0 { !0xfusize } else { !7usize };
    let pad = r11b * 8 + 7;
    let sec2 = (sec1 + r8d * 8 + pad) & align_mask;
    let sec3 = (sec2 + r9d + pad) & align_mask;
    let sec4 = (sec3 + r10d * 24 + f2c - 1) & !(f2c - 1);
    let num_cols = r10d.saturating_sub(cnt_b);
    let sec5 = (sec4 + num_cols * f24 * f2c + 7) & !7;
    let mut ft: Option<(u32, u32, u32)> = None;
    for i in 0..r10d {
        let to = sec3 + i * 24;
        let tid = u64::from_le_bytes(toc[to..to + 8].try_into()?);
        if tid == TBL_FILES {
            ft = Some((
                u32::from_le_bytes(toc[to + 8..to + 12].try_into()?),
                u32::from_le_bytes(toc[to + 12..to + 16].try_into()?),
                u32::from_le_bytes(toc[to + 16..to + 20].try_into()?),
            ));
            break;
        }
    }
    let (cnt, off_rel, stride) = ft.context("cooked shaders.rpf missing TBL_FILES")?;
    let mut found = Vec::new();
    for i in 0..cnt as usize {
        let eo = sec5 + off_rel as usize + i * stride as usize;
        let q0 = u64::from_le_bytes(toc[eo..eo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc[eo + 8..eo + 16].try_into()?);
        let q2 = u64::from_le_bytes(toc[eo + 16..eo + 24].try_into()?);
        let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
        let disk_len = ((q1 * 16) as usize).min(rpf.len().saturating_sub(off));
        let len = if q2 > 0 && (q2 as usize) <= disk_len { q2 as usize } else { disk_len };
        if len >= 4 && &rpf[off..off + 4] == b"SGD5" {
            found.push((off, len));
        }
    }
    ensure!(found.len() == 2, "expected 2 SGD5 blobs in cooked shaders.rpf, got {}", found.len());
    found.sort_by_key(|x| std::cmp::Reverse(x.1));
    Ok([found[0], found[1]])
}

impl CookedShaderStore {
    pub fn load(
        cooked_rpf_path: &Path,
        orig_rpf_path: &Path,
        orig_exe_path: &Path,
        emb_dir: &Path,
        want_wave: u32,
    ) -> Result<Self> {
        let cooked_rpf_bytes = std::fs::read(cooked_rpf_path)
            .with_context(|| format!("reading cooked {}", cooked_rpf_path.display()))?;
        let g6pr = g6pr::G6prView::parse_from_rpf(&cooked_rpf_bytes)
            .map_err(|e| anyhow::anyhow!("invalid G6PR in {}: {e}", cooked_rpf_path.display()))?;
        ensure!(
            g6pr.wave == want_wave,
            "cooked {} has G6PR wave={}, expected wave={want_wave}",
            cooked_rpf_path.display(),
            g6pr.wave
        );
        let [(c_sgd0_off, c_sgd0_len), (c_sgd2_off, c_sgd2_len)] =
            find_unencrypted_sgd5_entries(&cooked_rpf_bytes)?;

        let mut orig_f = File::open(orig_rpf_path)
            .with_context(|| format!("opening orig {}", orig_rpf_path.display()))?;
        let mut orig_sgd0 = vec![0u8; ORIG_SGD0_LEN];
        orig_f.seek(SeekFrom::Start(ORIG_SGD0_OFF))?;
        orig_f.read_exact(&mut orig_sgd0)?;
        let mut orig_sgd2 = vec![0u8; ORIG_SGD2_LEN];
        orig_f.seek(SeekFrom::Start(ORIG_SGD2_OFF))?;
        orig_f.read_exact(&mut orig_sgd2)?;

        let mut by_orig_key: FxHashMap<[u8; 16], Vec<usize>> = FxHashMap::default();
        let mut by_dxil_blake3: FxHashMap<[u8; 16], Vec<usize>> = FxHashMap::default();
        let mut entries: Vec<CookedEntry> = Vec::new();
        let mut comp_indices: Vec<usize> = Vec::new();
        let mut seen_comp_hash: FxHashSet<u64> = FxHashSet::default();
        let mut names: FxHashMap<[u8; 16], String> = FxHashMap::default();

        for (label, orig_buf, cooked_buf, tbl_start) in [
            ("SGD0", &orig_sgd0[..], &cooked_rpf_bytes[c_sgd0_off..c_sgd0_off + c_sgd0_len], SGD0_TABLE_START),
            ("SGD2", &orig_sgd2[..], &cooked_rpf_bytes[c_sgd2_off..c_sgd2_off + c_sgd2_len], SGD2_TABLE_START),
        ] {
            let mut op = tbl_start;
            let orig_tabs = parse_tables(orig_buf, &mut op, true)
                .with_context(|| format!("orig {label}"))?;
            let mut cp = tbl_start;
            let cooked_tabs = parse_tables(cooked_buf, &mut cp, true)
                .with_context(|| format!("cooked {label}"))?;
            let vs_to_gs = parse_rect_gs_links(cooked_buf, &mut cp, &cooked_tabs[2])
                .with_context(|| format!("cooked {label} effects"))?;

            for ti in 0..6 {
                ensure!(
                    cooked_tabs[ti].len() >= orig_tabs[ti].len(),
                    "{label} t{ti} shrunk"
                );
                for j in 0..orig_tabs[ti].len() {
                    let ob = unpack_payload(&orig_tabs[ti][j].payload)?;
                    ensure!(ob.len() >= 20 && &ob[0..4] == b"DXBC", "orig {label} t{ti}[{j}] bad DXBC");
                    let ok: [u8; 16] = ob[4..20].try_into()?;
                    names.entry(ok).or_insert_with(|| orig_tabs[ti][j].name.clone());

                    let cr = &cooked_tabs[ti][j];
                    let dxil = unpack_payload(&cr.payload)?;
                    let rect_gs = if ti == 0 {
                        if let Some(&gs_g) = vs_to_gs.get(&(j as u32)) {
                            let gr = &cooked_tabs[2][gs_g as usize];
                            Some((gr.hash, unpack_payload(&gr.payload)?))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let idx = entries.len();
                    let stage_hint = match ti { 1 => 1, 2 => 4, 5 => 2, _ => 0 };
                    let rect_gs_hash = rect_gs.as_ref().map(|x| x.0);
                    let dxil_blake3: [u8; 16] =
                        blake3::hash(&dxil).as_bytes()[0..16].try_into().unwrap();
                    entries.push(CookedEntry {
                        orig_key: ok,
                        pc_hash: cr.hash,
                        dxil_blake3,
                        dxil,
                        name: cr.name.clone(),
                        stage_hint,
                        rect_gs,
                    });
                    by_dxil_blake3.entry(dxil_blake3).or_default().push(idx);
                    let bucket = by_orig_key.entry(ok).or_default();
                    if !bucket.iter().any(|&ei| {
                        entries[ei].pc_hash == cr.hash
                            && entries[ei].rect_gs.as_ref().map(|x| x.0) == rect_gs_hash
                    }) {
                        bucket.push(idx);
                    }
                    if ti == 5 && seen_comp_hash.insert(cr.hash) {
                        comp_indices.push(idx);
                    }
                }
            }
        }

        // Load EXE-embedded Sh#1 & Sh#2 (orig vs cooked w64).
        let orig_exe = std::fs::read(orig_exe_path)
            .with_context(|| format!("reading orig exe {}", orig_exe_path.display()))?;
        for (label, off, len, cooked_name) in [
            ("Sh#1", SH1_FILE_OFF, SH1_LEN, "embedded_sh0_w64.bin"),
            ("Sh#2", SH2_FILE_OFF, SH2_LEN, "embedded_sh1_w64.bin"),
        ] {
            let ob = &orig_exe[off..off + len];
            let cb = std::fs::read(emb_dir.join(cooked_name))
                .with_context(|| format!("reading {}", emb_dir.join(cooked_name).display()))?;
            let mut op = 8usize;
            let orig_tabs = parse_tables(ob, &mut op, false)?;
            let mut cp = 8usize;
            let cooked_tabs = parse_tables(&cb, &mut cp, false)?;
            for ti in 0..6 {
                ensure!(orig_tabs[ti].len() == cooked_tabs[ti].len(), "{label} t{ti} mismatch");
                for j in 0..orig_tabs[ti].len() {
                    let od = unpack_payload(&orig_tabs[ti][j].payload)?;
                    let ok: [u8; 16] = od[4..20].try_into()?;
                    names.entry(ok).or_insert_with(|| orig_tabs[ti][j].name.clone());
                    let cr = &cooked_tabs[ti][j];
                    let pc_hash = cityhash::rage_embedded_shader_hash(&cr.payload, &cr.meta_0x90, &cr.extra);
                    let dxil = unpack_payload(&cr.payload)?;
                    let idx = entries.len();
                    let dxil_blake3: [u8; 16] =
                        blake3::hash(&dxil).as_bytes()[0..16].try_into().unwrap();
                    entries.push(CookedEntry {
                        orig_key: ok,
                        pc_hash,
                        dxil_blake3,
                        dxil,
                        name: cr.name.clone(),
                        stage_hint: if ti == 1 { 1 } else { 0 },
                        rect_gs: None,
                    });
                    by_dxil_blake3.entry(dxil_blake3).or_default().push(idx);
                    let bucket = by_orig_key.entry(ok).or_default();
                    if !bucket.iter().any(|&ei| entries[ei].pc_hash == pc_hash) {
                        bucket.push(idx);
                    }
                }
            }
        }

        let rts0_cache = (0..g6pr.num_rts0).map(|_| Mutex::new(None)).collect();
        Ok(Self {
            wave: g6pr.wave,
            num_rts0: g6pr.num_rts0,
            num_gfx_progs: g6pr.num_gfx,
            num_comp_progs: g6pr.num_comp,
            by_orig_key,
            by_dxil_blake3,
            entries,
            comp_indices,
            names,
            cooked_rpf_bytes,
            rts0_cache,
        })
    }

    pub fn lookup_orig(&self, key: &[u8; 16]) -> Option<&CookedEntry> {
        let idx = *self.by_orig_key.get(key)?.first()?;
        self.entries.get(idx)
    }

    pub fn lookup_orig_all(&self, key: &[u8; 16]) -> Option<&[usize]> {
        self.by_orig_key.get(key).map(|v| v.as_slice())
    }

    pub fn lookup_by_dxil_blake3(&self, h: &[u8; 16]) -> Option<&[usize]> {
        self.by_dxil_blake3.get(h).map(|v| v.as_slice())
    }

    pub fn get_or_create_rts0(&self, device: &ID3D12Device, rts0_idx: u32) -> Result<ID3D12RootSignature> {
        let slot = self.rts0_cache.get(rts0_idx as usize).context("rts0_idx OOB")?;
        let mut guard = slot.lock().unwrap();
        if let Some(ref rs) = *guard {
            return Ok(rs.clone());
        }
        let g6pr = g6pr::G6prView::parse_from_rpf(&self.cooked_rpf_bytes).map_err(|e| anyhow::anyhow!(e))?;
        let bytes = g6pr.rts0_bytes(rts0_idx).context("missing RTS0 bytes")?;
        let rs: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, bytes) }
            .with_context(|| format!("CreateRootSignature(rts0_idx={rts0_idx})"))?;
        *guard = Some(rs.clone());
        Ok(rs)
    }

    pub fn resolve_gfx_rts0_idx(&self, stage_cands: &[Vec<u64>; 5]) -> Result<u32> {
        let g6pr = g6pr::G6prView::parse_from_rpf(&self.cooked_rpf_bytes).map_err(|e| anyhow::anyhow!(e))?;
        let opts = |i: usize| -> Vec<Option<u64>> {
            if stage_cands[i].is_empty() {
                vec![None]
            } else {
                stage_cands[i].iter().copied().map(Some).collect()
            }
        };
        let o0 = opts(0);
        let o1 = opts(1);
        let o2 = opts(2);
        let o3 = opts(3);
        let o4 = opts(4);
        let mut first_hash = 0u64;
        for &h0 in &o0 {
            for &h1 in &o1 {
                for &h2 in &o2 {
                    for &h3 in &o3 {
                        for &h4 in &o4 {
                            let prog_hash = cityhash::rage_gfx_program_hash([h0, h1, h2, h3, h4]);
                            if first_hash == 0 {
                                first_hash = prog_hash;
                            }
                            if let Some(entry) = g6pr.lookup_gfx(prog_hash) {
                                return Ok(entry.rts0_idx);
                            }
                        }
                    }
                }
            }
        }
        bail!("G6PR missing gfx prog_hash={first_hash:#018x} (tried {}x{}x{}x{}x{} stage hash variants)",
            o0.len(), o1.len(), o2.len(), o3.len(), o4.len())
    }

    pub fn resolve_gfx_root_sig(
        &self,
        device: &ID3D12Device,
        stage_cands: &[Vec<u64>; 5],
    ) -> Result<ID3D12RootSignature> {
        let rts0_idx = self.resolve_gfx_rts0_idx(stage_cands)?;
        self.get_or_create_rts0(device, rts0_idx)
    }

    pub fn comp_root_sig(&self, device: &ID3D12Device, cs_hash: u64) -> Result<ID3D12RootSignature> {
        let g6pr = g6pr::G6prView::parse_from_rpf(&self.cooked_rpf_bytes).map_err(|e| anyhow::anyhow!(e))?;
        let entry = g6pr
            .lookup_comp(cs_hash)
            .with_context(|| format!("G6PR missing comp cs_hash={cs_hash:#018x}"))?;
        self.get_or_create_rts0(device, entry.rts0_idx)
    }
}
