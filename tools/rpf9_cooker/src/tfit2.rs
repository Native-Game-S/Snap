//! Offline RPF9 TFIT2 TOC decryptor.
//!
//! Reads the whitebox tables directly from the user's local `game_scarlett_master.exe.bak`
//! so zero proprietary key material is checked into source code.

use anyhow::{Context, Result, bail};
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const IMAGE_BASE: u64 = 0x14000_0000;
const INIT_TABLES_RVA: u32 = 0x0603_6f30;
const ROUND_TABLES_RVA: u32 = 0x0603_7f30;
const KEY_DIR_RVA: u32 = 0x066e_5900;
const IV4_RVA: u32 = 0x062f_d470;
const TFIT2_DEC_MAGIC: u32 = 0x4e3b_9b8e;

pub struct Tfit2Key {
    pub rk: [u32; 60],
    pub end_tables: [[u8; 256]; 16],
}

pub struct Tfit2Context {
    pub init_tables: [[u8; 256]; 16],
    pub round_tables: [[u32; 256]; 16],
    pub keys: FxHashMap<u32, Tfit2Key>,
    pub iv4: [u8; 16],
}

struct PeSection {
    vaddr: u32,
    vsize: u32,
    raw_ptr: u32,
    raw_size: u32,
}

fn rva_to_file_offset(sections: &[PeSection], rva: u32) -> Option<u64> {
    for s in sections {
        let span = s.vsize.max(s.raw_size);
        if rva >= s.vaddr && rva < s.vaddr + span {
            let delta = rva - s.vaddr;
            if delta < s.raw_size {
                return Some((s.raw_ptr + delta) as u64);
            }
        }
    }
    None
}

fn read_rva(f: &mut File, sections: &[PeSection], rva: u32, buf: &mut [u8]) -> Result<()> {
    let off = rva_to_file_offset(sections, rva)
        .with_context(|| format!("RVA {rva:#x} not mapped in PE"))?;
    f.seek(SeekFrom::Start(off))?;
    f.read_exact(buf)?;
    Ok(())
}

impl Tfit2Context {
    pub fn load_from_exe(exe_path: &Path) -> Result<Self> {
        let mut f = File::open(exe_path)
            .with_context(|| format!("opening {}", exe_path.display()))?;

        // Parse PE sections (minimal, zero external crate needed)
        let mut dos = [0u8; 0x40];
        f.read_exact(&mut dos)?;
        if &dos[0..2] != b"MZ" {
            bail!("not a PE file: {}", exe_path.display());
        }
        let pe_off = u32::from_le_bytes(dos[0x3c..0x40].try_into()?) as u64;
        f.seek(SeekFrom::Start(pe_off))?;
        let mut coff = [0u8; 24];
        f.read_exact(&mut coff)?;
        if &coff[0..4] != b"PE\0\0" {
            bail!("bad PE signature");
        }
        let num_sections = u16::from_le_bytes(coff[6..8].try_into()?) as usize;
        let opt_size = u16::from_le_bytes(coff[20..22].try_into()?) as u64;
        f.seek(SeekFrom::Start(pe_off + 24 + opt_size))?;

        let mut sections = Vec::with_capacity(num_sections);
        let mut shdr = [0u8; 40];
        for _ in 0..num_sections {
            f.read_exact(&mut shdr)?;
            sections.push(PeSection {
                vsize: u32::from_le_bytes(shdr[8..12].try_into()?),
                vaddr: u32::from_le_bytes(shdr[12..16].try_into()?),
                raw_size: u32::from_le_bytes(shdr[16..20].try_into()?),
                raw_ptr: u32::from_le_bytes(shdr[20..24].try_into()?),
            });
        }

        let mut init_raw = vec![0u8; 16 * 256];
        read_rva(&mut f, &sections, INIT_TABLES_RVA, &mut init_raw)?;
        let mut init_tables = [[0u8; 256]; 16];
        for i in 0..16 {
            init_tables[i].copy_from_slice(&init_raw[i * 256..(i + 1) * 256]);
        }

        let mut round_raw = vec![0u8; 16 * 256 * 4];
        read_rva(&mut f, &sections, ROUND_TABLES_RVA, &mut round_raw)?;
        let mut round_tables = [[0u32; 256]; 16];
        for i in 0..16 {
            for j in 0..256 {
                let o = (i * 256 + j) * 4;
                round_tables[i][j] = u32::from_le_bytes(round_raw[o..o + 4].try_into()?);
            }
        }

        let mut iv4 = [0u8; 16];
        read_rva(&mut f, &sections, IV4_RVA, &mut iv4)?;

        let mut dir_raw = vec![0u8; 24 * 24];
        read_rva(&mut f, &sections, KEY_DIR_RVA, &mut dir_raw)?;
        let mut keys = FxHashMap::default();
        let mut kb = vec![0u8; 0x10f4];
        for i in 0..24 {
            let o = i * 24;
            let a = u64::from_le_bytes(dir_raw[o..o + 8].try_into()?);
            let va = u64::from_le_bytes(dir_raw[o + 8..o + 16].try_into()?);
            let sz = u64::from_le_bytes(dir_raw[o + 16..o + 24].try_into()?);
            let key_id = (a >> 32) as u32;
            let mode_tag = ((a >> 24) & 0xff) as u8;
            if mode_tag == 2 && sz == 0x10f4 && va > IMAGE_BASE {
                let rva = (va - IMAGE_BASE) as u32;
                read_rva(&mut f, &sections, rva, &mut kb)?;
                let magic = u32::from_le_bytes(kb[0..4].try_into()?);
                if magic != TFIT2_DEC_MAGIC {
                    continue;
                }
                let mut rk = [0u32; 60];
                for r in 0..60 {
                    let ro = 4 + r * 4;
                    rk[r] = u32::from_le_bytes(kb[ro..ro + 4].try_into()?);
                }
                let mut end_tables = [[0u8; 256]; 16];
                for t in 0..16 {
                    let eo = 4 + 0xf0 + t * 256;
                    end_tables[t].copy_from_slice(&kb[eo..eo + 256]);
                }
                keys.insert(key_id, Tfit2Key { rk, end_tables });
            }
        }

        if !keys.contains_key(&0x1000_0001) {
            bail!("TFIT2 header key 0x10000001 missing from exe");
        }

        Ok(Self {
            init_tables,
            round_tables,
            keys,
            iv4,
        })
    }

    #[inline(always)]
    fn decrypt_block(&self, key: &Tfit2Key, inp: &[u8; 16]) -> [u8; 16] {
        let it = &self.init_tables;
        let rt = &self.round_tables;
        let rk = &key.rk;
        let et = &key.end_tables;

        let mut a = ((it[0][inp[0] as usize] as u32) << 24)
            ^ ((it[1][inp[1] as usize] as u32) << 16)
            ^ ((it[2][inp[2] as usize] as u32) << 8)
            ^ (it[3][inp[3] as usize] as u32)
            ^ rk[0];
        let mut b = ((it[4][inp[4] as usize] as u32) << 24)
            ^ ((it[5][inp[5] as usize] as u32) << 16)
            ^ ((it[6][inp[6] as usize] as u32) << 8)
            ^ (it[7][inp[7] as usize] as u32)
            ^ rk[1];
        let mut c = ((it[8][inp[8] as usize] as u32) << 24)
            ^ ((it[9][inp[9] as usize] as u32) << 16)
            ^ ((it[10][inp[10] as usize] as u32) << 8)
            ^ (it[11][inp[11] as usize] as u32)
            ^ rk[2];
        let mut d = ((it[12][inp[12] as usize] as u32) << 24)
            ^ ((it[13][inp[13] as usize] as u32) << 16)
            ^ ((it[14][inp[14] as usize] as u32) << 8)
            ^ (it[15][inp[15] as usize] as u32)
            ^ rk[3];

        for r in 0..13 {
            let k = 4 + r * 4;
            let na = rt[0][((a >> 24) & 0xff) as usize]
                ^ rt[7][(b & 0xff) as usize]
                ^ rt[10][((c >> 8) & 0xff) as usize]
                ^ rt[13][((d >> 16) & 0xff) as usize]
                ^ rk[k];
            let nb = rt[1][((a >> 16) & 0xff) as usize]
                ^ rt[4][((b >> 24) & 0xff) as usize]
                ^ rt[11][(c & 0xff) as usize]
                ^ rt[14][((d >> 8) & 0xff) as usize]
                ^ rk[k + 1];
            let nc = rt[2][((a >> 8) & 0xff) as usize]
                ^ rt[5][((b >> 16) & 0xff) as usize]
                ^ rt[8][((c >> 24) & 0xff) as usize]
                ^ rt[15][(d & 0xff) as usize]
                ^ rk[k + 2];
            let nd = rt[3][(a & 0xff) as usize]
                ^ rt[6][((b >> 8) & 0xff) as usize]
                ^ rt[9][((c >> 16) & 0xff) as usize]
                ^ rt[12][((d >> 24) & 0xff) as usize]
                ^ rk[k + 3];
            a = na;
            b = nb;
            c = nc;
            d = nd;
        }

        [
            et[0][((a >> 24) & 0xff) as usize],
            et[1][((d >> 16) & 0xff) as usize],
            et[2][((c >> 8) & 0xff) as usize],
            et[3][(b & 0xff) as usize],
            et[4][((b >> 24) & 0xff) as usize],
            et[5][((a >> 16) & 0xff) as usize],
            et[6][((d >> 8) & 0xff) as usize],
            et[7][(c & 0xff) as usize],
            et[8][((c >> 24) & 0xff) as usize],
            et[9][((b >> 16) & 0xff) as usize],
            et[10][((a >> 8) & 0xff) as usize],
            et[11][(d & 0xff) as usize],
            et[12][((d >> 24) & 0xff) as usize],
            et[13][((c >> 16) & 0xff) as usize],
            et[14][((b >> 8) & 0xff) as usize],
            et[15][(a & 0xff) as usize],
        ]
    }

    pub fn cbc_decrypt_in_place(
        &self,
        buf: &mut [u8],
        key_id: u32,
        iv: [u8; 16],
    ) -> Result<[u8; 16]> {
        let key = self
            .keys
            .get(&key_id)
            .with_context(|| format!("missing TFIT2 key {key_id:#x}"))?;
        let mut prev = iv;
        let blocks = buf.len() / 16;
        for i in 0..blocks {
            let slice = &mut buf[i * 16..(i + 1) * 16];
            let ct: [u8; 16] = slice.try_into().unwrap();
            let dec = self.decrypt_block(key, &ct);
            for j in 0..16 {
                slice[j] = dec[j] ^ prev[j];
            }
            prev = ct;
        }
        Ok(prev)
    }
}
