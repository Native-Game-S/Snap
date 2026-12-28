use anyhow::{Context, Result, ensure};
use std::path::Path;

pub const G6DX_MAGIC: &[u8; 4] = b"G6DX";
pub const G6DX_VERSION: u32 = 2;
pub const G6DX_VIEW_HEAP_LIMIT: u32 = 997_920;

pub const ENTRY_FLAG_VALIDATED: u8 = 0x04;
pub const ENTRY_FLAG_FOLD_1D_X4: u8 = 0x08;
pub const ENTRY_FLAG_IS_PS: u8 = 0x10;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct G6dxOracleMeta {
    pub key: [u8; 16],
    pub stage: u8,
    pub flags: u8,
    pub user_data_dwords: u16,
    pub static_samplers: Vec<[u8; 40]>,
    pub root_cbvs: Vec<u8>,
    pub root_srvs: Vec<u8>,
    pub root_uavs: Vec<u8>,
    pub dxil_len: usize,
}

#[derive(Debug, Clone, Copy)]
struct IndexRow {
    key: [u8; 16],
    off: u64,
    len: u32,
    stage: u8,
    flags: u8,
    user_data_dwords: u16,
}

pub struct G6dxOraclePak {
    data: Vec<u8>,
    pub wave: u32,
    index: Vec<IndexRow>,
}

impl G6dxOraclePak {
    pub fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path)
            .with_context(|| format!("reading Oracle G6DX pack {}", path.display()))?;
        ensure!(
            data.len() >= 32 && &data[0..4] == G6DX_MAGIC,
            "invalid G6DX magic in {}",
            path.display()
        );
        let ver = u32::from_le_bytes(data[4..8].try_into()?);
        ensure!(ver == G6DX_VERSION, "unsupported G6DX version {}", ver);
        let count = u32::from_le_bytes(data[8..12].try_into()?) as usize;
        let flags = u32::from_le_bytes(data[12..16].try_into()?);
        ensure!(
            flags & 2 != 0,
            "Oracle G6DX pack {} missing validated flag (flags={:#x})",
            path.display(),
            flags
        );
        let target = u32::from_le_bytes(data[28..32].try_into()?);
        let wave = target >> 24;
        ensure!(matches!(wave, 32 | 64), "unexpected Oracle wave={}", wave);
        ensure!(32 + count * 32 <= data.len(), "truncated G6DX index");

        let mut index = Vec::with_capacity(count);
        for i in 0..count {
            let o = 32 + i * 32;
            index.push(IndexRow {
                key: data[o..o + 16].try_into()?,
                off: u64::from_le_bytes(data[o + 16..o + 24].try_into()?),
                len: u32::from_le_bytes(data[o + 24..o + 28].try_into()?),
                stage: data[o + 28],
                flags: data[o + 29],
                user_data_dwords: u16::from_le_bytes(data[o + 30..o + 32].try_into()?),
            });
        }
        Ok(Self { data, wave, index })
    }

    pub fn lookup_meta(&self, key: &[u8; 16]) -> Option<G6dxOracleMeta> {
        let idx = self.index.binary_search_by_key(key, |r| r.key).ok()?;
        let row = self.index[idx];
        let start = row.off as usize;
        let end = start.checked_add(row.len as usize)?;
        let blob = self.data.get(start..end)?;
        if blob.len() < 12 {
            return None;
        }
        let n_samp = u16::from_le_bytes(blob[2..4].try_into().ok()?) as usize;
        let n_cbv = blob[4] as usize;
        let n_srv = blob[5] as usize;
        let n_uav = blob[6] as usize;
        let dxil_len = u32::from_le_bytes(blob[8..12].try_into().ok()?) as usize;

        let mut cur = 12usize;
        let mut static_samplers = Vec::with_capacity(n_samp);
        for _ in 0..n_samp {
            let mut raw40 = [0u8; 40];
            raw40.copy_from_slice(blob.get(cur..cur + 40)?);
            static_samplers.push(raw40);
            cur += 40;
        }
        let root_cbvs = blob.get(cur..cur + n_cbv)?.to_vec();
        cur += n_cbv;
        let root_srvs = blob.get(cur..cur + n_srv)?.to_vec();
        cur += n_srv;
        let root_uavs = blob.get(cur..cur + n_uav)?.to_vec();
        cur += n_uav;
        cur = (cur + 3) & !3;
        if cur + dxil_len > blob.len() {
            return None;
        }
        Some(G6dxOracleMeta {
            key: row.key,
            stage: row.stage,
            flags: row.flags,
            user_data_dwords: row.user_data_dwords,
            static_samplers,
            root_cbvs,
            root_srvs,
            root_uavs,
            dxil_len,
        })
    }

    pub fn entry_count(&self) -> usize {
        self.index.len()
    }
}

#[derive(Debug, Clone)]
pub struct G6dxWriteEntry {
    pub key: [u8; 16],
    pub stage: u8,
    pub flags: u8,
    pub user_data_dwords: u16,
    pub static_samplers: Vec<[u8; 40]>,
    pub root_cbvs: Vec<u8>,
    pub root_srvs: Vec<u8>,
    pub root_uavs: Vec<u8>,
    pub dxil: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct G6dxRectGsEntry {
    pub osg1_key: [u8; 16],
    pub gs_dxil: Vec<u8>,
}

pub fn build_g6dx_v2(
    wave: u32,
    mut entries: Vec<G6dxWriteEntry>,
    mut rect_gs: Vec<G6dxRectGsEntry>,
) -> Result<Vec<u8>> {
    ensure!(matches!(wave, 32 | 64), "wave must be 32 or 64, got {}", wave);
    entries.sort_by_key(|e| e.key);
    for w in entries.windows(2) {
        ensure!(w[0].key != w[1].key, "duplicate key in G6DX output");
    }
    rect_gs.sort_by_key(|r| r.osg1_key);
    rect_gs.dedup_by_key(|r| r.osg1_key);

    // Build rect_gs subtable first: u32 count + count*(16B key + u32 rel_off + u32 len) + payloads
    let mut rgs_buf = Vec::new();
    rgs_buf.extend_from_slice(&(rect_gs.len() as u32).to_le_bytes());
    let rgs_tbl_end = 4 + rect_gs.len() * 24;
    let mut rgs_rel = (rgs_tbl_end + 15) & !15;
    let mut rgs_offsets = Vec::with_capacity(rect_gs.len());
    for r in &rect_gs {
        rgs_offsets.push((rgs_rel as u32, r.gs_dxil.len() as u32));
        rgs_rel = (rgs_rel + r.gs_dxil.len() + 15) & !15;
    }
    for (r, &(rel, len)) in rect_gs.iter().zip(rgs_offsets.iter()) {
        rgs_buf.extend_from_slice(&r.osg1_key);
        rgs_buf.extend_from_slice(&rel.to_le_bytes());
        rgs_buf.extend_from_slice(&len.to_le_bytes());
    }
    for (r, &(rel, _)) in rect_gs.iter().zip(rgs_offsets.iter()) {
        while rgs_buf.len() < rel as usize {
            rgs_buf.push(0);
        }
        rgs_buf.extend_from_slice(&r.gs_dxil);
    }

    // Serialize each shader entry payload
    let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
    for e in &entries {
        let mut p = Vec::with_capacity(12 + e.static_samplers.len() * 40 + e.dxil.len() + 16);
        p.extend_from_slice(&0u16.to_le_bytes()); // reserved
        p.extend_from_slice(&(e.static_samplers.len() as u16).to_le_bytes());
        p.push(e.root_cbvs.len() as u8);
        p.push(e.root_srvs.len() as u8);
        p.push(e.root_uavs.len() as u8);
        p.push(0u8); // pad
        p.extend_from_slice(&(e.dxil.len() as u32).to_le_bytes());
        for samp in &e.static_samplers {
            p.extend_from_slice(samp);
        }
        p.extend_from_slice(&e.root_cbvs);
        p.extend_from_slice(&e.root_srvs);
        p.extend_from_slice(&e.root_uavs);
        while (p.len() & 3) != 0 {
            p.push(0);
        }
        p.extend_from_slice(&e.dxil);
        payloads.push(p);
    }

    // Compute offsets: 32B header + count*32B index + aligned rect_gs + aligned entry payloads
    let index_end = 32usize + entries.len() * 32;
    let rect_gs_off = (index_end + 15) & !15;
    let rect_gs_len = rgs_buf.len();
    let mut cur_off = (rect_gs_off + rect_gs_len + 15) & !15;
    let mut entry_offs = Vec::with_capacity(entries.len());
    for p in &payloads {
        entry_offs.push((cur_off as u64, p.len() as u32));
        cur_off = (cur_off + p.len() + 15) & !15;
    }

    let mut out = Vec::with_capacity(cur_off);
    // 32-byte header
    let hdr_flags: u32 = 1 | 2; // bit 0 = packed, bit 1 = dxil.dll validated
    let target: u32 = G6DX_VIEW_HEAP_LIMIT | (wave << 24);
    out.extend_from_slice(G6DX_MAGIC);
    out.extend_from_slice(&G6DX_VERSION.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    out.extend_from_slice(&hdr_flags.to_le_bytes());
    out.extend_from_slice(&(rect_gs_off as u64).to_le_bytes());
    out.extend_from_slice(&(rect_gs_len as u32).to_le_bytes());
    out.extend_from_slice(&target.to_le_bytes());

    // Index rows
    for (e, &(off, len)) in entries.iter().zip(entry_offs.iter()) {
        out.extend_from_slice(&e.key);
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.push(e.stage);
        out.push(e.flags);
        out.extend_from_slice(&e.user_data_dwords.to_le_bytes());
    }

    // rect_gs subtable
    while out.len() < rect_gs_off {
        out.push(0);
    }
    out.extend_from_slice(&rgs_buf);

    // Entry payloads
    for (p, &(off, _)) in payloads.iter().zip(entry_offs.iter()) {
        while out.len() < off as usize {
            out.push(0);
        }
        out.extend_from_slice(p);
    }

    Ok(out)
}

pub fn extract_dxbc_part<'a>(dxbc: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
    if dxbc.len() < 32 || &dxbc[0..4] != b"DXBC" {
        return None;
    }
    let part_count = u32::from_le_bytes(dxbc[28..32].try_into().ok()?) as usize;
    for i in 0..part_count {
        let po = 32 + i * 4;
        if po + 4 > dxbc.len() {
            break;
        }
        let off = u32::from_le_bytes(dxbc[po..po + 4].try_into().ok()?) as usize;
        if off + 8 > dxbc.len() {
            continue;
        }
        if &dxbc[off..off + 4] == want {
            let sz = u32::from_le_bytes(dxbc[off + 4..off + 8].try_into().ok()?) as usize;
            return dxbc.get(off + 8..off + 8 + sz);
        }
    }
    None
}

pub fn is_dxbc_signed(dxbc: &[u8]) -> bool {
    if dxbc.len() < 32 || &dxbc[0..4] != b"DXBC" {
        return false;
    }
    dxbc[4..20].iter().any(|&b| b != 0)
}
