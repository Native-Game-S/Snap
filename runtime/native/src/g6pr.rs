//! Pure PC `G6PR` v1 Program / RootSignature (`RTS0`) section reader.
//!
//! Appended (4 KiB-aligned, with a 48-byte EOF footer) to offline-cooked
//! `assets/shaders.rpf` (`shaders.w64.rpf` / `shaders.w32.rpf`).
//! Maps RAGE PC program hashes (`[prog+0x68]` / `[cs+0x18]`) directly to
//! serialized PC `RTS0` root signature indices and 6-byte inline `root_srv_slots`
//! (`0xFF`-terminated). Zero Xbox objects, zero Xbox DXBC keys, zero translation.

#![allow(dead_code)]

pub const G6PR_MAGIC: &[u8; 4] = b"G6PR";
pub const G6PR_VERSION: u32 = 1;
pub const G6PR_FOOTER_MAGIC: &[u8; 8] = b"G6PRFT01";
pub const G6PR_FOOTER_LEN: usize = 48;
pub const G6PR_HEADER_LEN: usize = 112;
pub const G6PR_RTS0_ENTRY_LEN: usize = 16;
pub const G6PR_PROG_ENTRY_LEN: usize = 24;

pub const G6PR_FLAG_HAS_MESH: u8 = 1 << 0;
pub const G6PR_FLAG_ALLOW_IA: u8 = 1 << 1;
/// Set when `root_srv_slots[6]` (stored in entry byte `+19`, previously zero padding) is active.
pub const G6PR_FLAG_HAS_7TH_SRV: u8 = 1 << 2;
/// Set on `deferred_to_gbuffer_fill:CS_2GBufFixupAndClearTemp` (`85bcfd2711919d2831bd354e7b159631`)
/// so the native PC backend runs Deferred Geometric Specular AA right after GBuffer finalization
/// with zero hardcoded `comp_prog_hash` and zero runtime `.tsv` dependency.
pub const G6PR_FLAG_GBUF_FIXUP: u8 = 1 << 3;
pub const G6PR_MAX_ROOT_SRVS: usize = 7;

#[derive(Debug, Clone, Copy)]
pub struct G6prProgEntry {
    pub hash: u64,
    pub rts0_idx: u32,
    pub root_srv_slots: [u8; G6PR_MAX_ROOT_SRVS],
    pub flags: u8,
}

#[derive(Clone, Copy)]
pub struct G6prView<'a> {
    pub wave: u32,
    pub num_rts0: u32,
    pub num_gfx: u32,
    pub num_comp: u32,
    /// Low 64 bits of the blake3 digest of the full `G6PR` section (verified against footer).
    /// Changes whenever `shaders.rpf` is recompiled or switches wave width.
    pub section_hash_lo: u64,
    section: &'a [u8],
    rts0_tbl_off: usize,
    gfx_tbl_off: usize,
    comp_tbl_off: usize,
    t2_ps_off: usize,
    t2_ps_len: usize,
    t2_samp0: [u8; 40],
    t1_ps_off: usize,
    t1_ps_len: usize,
}

impl<'a> G6prView<'a> {
    pub fn parse_from_rpf(rpf_bytes: &'a [u8]) -> Result<Self, String> {
        if rpf_bytes.len() < G6PR_FOOTER_LEN {
            return Err("shaders.rpf too small for G6PR footer".into());
        }
        let ft = &rpf_bytes[rpf_bytes.len() - G6PR_FOOTER_LEN..];
        if &ft[40..48] != G6PR_FOOTER_MAGIC {
            return Err("shaders.rpf missing G6PR footer (cook shaders.rpf with rpf9_cooker cook-shaders)".into());
        }
        let g6pr_off = u64::from_le_bytes(ft[0..8].try_into().unwrap()) as usize;
        let g6pr_len = u64::from_le_bytes(ft[8..16].try_into().unwrap()) as usize;
        let ver = u32::from_le_bytes(ft[20..24].try_into().unwrap());
        let expected_hash_lo = u64::from_le_bytes(ft[32..40].try_into().unwrap());
        if ver != G6PR_VERSION {
            return Err(format!("unsupported G6PR footer version {ver}"));
        }
        let end = g6pr_off
            .checked_add(g6pr_len)
            .ok_or_else(|| "G6PR range overflow".to_string())?;
        if end > rpf_bytes.len() - G6PR_FOOTER_LEN {
            return Err("G6PR section out of bounds".into());
        }
        let section = &rpf_bytes[g6pr_off..end];
        let got_hash = blake3::hash(section);
        let got_hash_lo = u64::from_le_bytes(got_hash.as_bytes()[0..8].try_into().unwrap());
        if got_hash_lo != expected_hash_lo {
            return Err(format!(
                "G6PR checksum mismatch: got {got_hash_lo:#018x} expected {expected_hash_lo:#018x}"
            ));
        }
        let mut view = Self::parse_section(section)?;
        view.section_hash_lo = got_hash_lo;
        Ok(view)
    }

    pub fn parse_section(section: &'a [u8]) -> Result<Self, String> {
        if section.len() < G6PR_HEADER_LEN || &section[0..4] != G6PR_MAGIC {
            return Err("invalid G6PR section magic/header".into());
        }
        let ver = u32::from_le_bytes(section[4..8].try_into().unwrap());
        if ver != G6PR_VERSION {
            return Err(format!("unsupported G6PR version {ver}"));
        }
        let wave = u32::from_le_bytes(section[8..12].try_into().unwrap());
        let num_rts0 = u32::from_le_bytes(section[12..16].try_into().unwrap());
        let num_gfx = u32::from_le_bytes(section[16..20].try_into().unwrap());
        let num_comp = u32::from_le_bytes(section[20..24].try_into().unwrap());
        let rts0_tbl_off = u64::from_le_bytes(section[24..32].try_into().unwrap()) as usize;
        let gfx_tbl_off = u64::from_le_bytes(section[32..40].try_into().unwrap()) as usize;
        let comp_tbl_off = u64::from_le_bytes(section[40..48].try_into().unwrap()) as usize;
        let t2_ps_off = u64::from_le_bytes(section[48..56].try_into().unwrap()) as usize;
        let t2_ps_len = u32::from_le_bytes(section[56..60].try_into().unwrap()) as usize;
        let t1_ps_len = u32::from_le_bytes(section[60..64].try_into().unwrap()) as usize;
        let mut t2_samp0 = [0u8; 40];
        t2_samp0.copy_from_slice(&section[64..104]);
        let t1_ps_off = u64::from_le_bytes(section[104..112].try_into().unwrap()) as usize;

        let rts0_end = rts0_tbl_off
            .checked_add((num_rts0 as usize).checked_mul(G6PR_RTS0_ENTRY_LEN).ok_or("rts0 size overflow")?)
            .ok_or("rts0 end overflow")?;
        let gfx_end = gfx_tbl_off
            .checked_add((num_gfx as usize).checked_mul(G6PR_PROG_ENTRY_LEN).ok_or("gfx size overflow")?)
            .ok_or("gfx end overflow")?;
        let comp_end = comp_tbl_off
            .checked_add((num_comp as usize).checked_mul(G6PR_PROG_ENTRY_LEN).ok_or("comp size overflow")?)
            .ok_or("comp end overflow")?;
        let t2_end = t2_ps_off.checked_add(t2_ps_len).ok_or("t2_ps end overflow")?;
        let t1_end = t1_ps_off.checked_add(t1_ps_len).ok_or("t1_ps end overflow")?;
        if rts0_end > section.len()
            || gfx_end > section.len()
            || comp_end > section.len()
            || t2_end > section.len()
            || t1_end > section.len()
        {
            return Err("truncated G6PR tables".into());
        }

        let section_hash_lo = u64::from_le_bytes(
            blake3::hash(section).as_bytes()[0..8].try_into().unwrap(),
        );
        Ok(Self {
            wave,
            num_rts0,
            num_gfx,
            num_comp,
            section_hash_lo,
            section,
            rts0_tbl_off,
            gfx_tbl_off,
            comp_tbl_off,
            t2_ps_off,
            t2_ps_len,
            t2_samp0,
            t1_ps_off,
            t1_ps_len,
        })
    }

    #[inline]
    fn lookup_prog(section: &[u8], tbl_off: usize, count: u32, hash: u64) -> Option<G6prProgEntry> {
        let mut lo = 0usize;
        let mut hi = count as usize;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let eo = tbl_off + mid * G6PR_PROG_ENTRY_LEN;
            let h = u64::from_le_bytes(section[eo..eo + 8].try_into().unwrap());
            match h.cmp(&hash) {
                std::cmp::Ordering::Equal => {
                    let rts0_idx = u32::from_le_bytes(section[eo + 8..eo + 12].try_into().unwrap());
                    let mut root_srv_slots = [0xFFu8; G6PR_MAX_ROOT_SRVS];
                    root_srv_slots[..6].copy_from_slice(&section[eo + 12..eo + 18]);
                    let flags = section[eo + 18];
                    if (flags & G6PR_FLAG_HAS_7TH_SRV) != 0 {
                        root_srv_slots[6] = section[eo + 19];
                    }
                    return Some(G6prProgEntry {
                        hash: h,
                        rts0_idx,
                        root_srv_slots,
                        flags,
                    });
                }
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }

    #[inline]
    pub fn lookup_gfx(&self, prog_hash: u64) -> Option<G6prProgEntry> {
        Self::lookup_prog(self.section, self.gfx_tbl_off, self.num_gfx, prog_hash)
    }

    #[inline]
    pub fn lookup_comp(&self, cs_hash: u64) -> Option<G6prProgEntry> {
        Self::lookup_prog(self.section, self.comp_tbl_off, self.num_comp, cs_hash)
    }

    #[inline]
    pub fn gfx_entry(&self, idx: u32) -> Option<G6prProgEntry> {
        if idx >= self.num_gfx {
            return None;
        }
        let eo = self.gfx_tbl_off + (idx as usize) * G6PR_PROG_ENTRY_LEN;
        let hash = u64::from_le_bytes(self.section[eo..eo + 8].try_into().ok()?);
        let rts0_idx = u32::from_le_bytes(self.section[eo + 8..eo + 12].try_into().ok()?);
        let mut root_srv_slots = [0xFFu8; G6PR_MAX_ROOT_SRVS];
        root_srv_slots[..6].copy_from_slice(&self.section[eo + 12..eo + 18]);
        let flags = self.section[eo + 18];
        if (flags & G6PR_FLAG_HAS_7TH_SRV) != 0 {
            root_srv_slots[6] = self.section[eo + 19];
        }
        Some(G6prProgEntry {
            hash,
            rts0_idx,
            root_srv_slots,
            flags,
        })
    }

    #[inline]
    pub fn comp_entry(&self, idx: u32) -> Option<G6prProgEntry> {
        if idx >= self.num_comp {
            return None;
        }
        let eo = self.comp_tbl_off + (idx as usize) * G6PR_PROG_ENTRY_LEN;
        let hash = u64::from_le_bytes(self.section[eo..eo + 8].try_into().ok()?);
        let rts0_idx = u32::from_le_bytes(self.section[eo + 8..eo + 12].try_into().ok()?);
        let mut root_srv_slots = [0xFFu8; G6PR_MAX_ROOT_SRVS];
        root_srv_slots[..6].copy_from_slice(&self.section[eo + 12..eo + 18]);
        let flags = self.section[eo + 18];
        if (flags & G6PR_FLAG_HAS_7TH_SRV) != 0 {
            root_srv_slots[6] = self.section[eo + 19];
        }
        Some(G6prProgEntry {
            hash,
            rts0_idx,
            root_srv_slots,
            flags,
        })
    }

    #[inline]
    pub fn rts0_bytes(&self, rts0_idx: u32) -> Option<&'a [u8]> {
        if rts0_idx >= self.num_rts0 {
            return None;
        }
        let eo = self.rts0_tbl_off + (rts0_idx as usize) * G6PR_RTS0_ENTRY_LEN;
        let off = u64::from_le_bytes(self.section[eo..eo + 8].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(self.section[eo + 8..eo + 12].try_into().unwrap()) as usize;
        self.section.get(off..off.checked_add(len)?)
    }

    #[inline]
    pub fn t2_ps(&self) -> Option<(&'a [u8], [u8; 40])> {
        if self.t2_ps_len == 0 {
            return None;
        }
        Some((
            self.section.get(self.t2_ps_off..self.t2_ps_off + self.t2_ps_len)?,
            self.t2_samp0,
        ))
    }

    #[inline]
    pub fn t1_ps(&self) -> Option<&'a [u8]> {
        if self.t1_ps_len == 0 {
            return None;
        }
        self.section.get(self.t1_ps_off..self.t1_ps_off + self.t1_ps_len)
    }
}
