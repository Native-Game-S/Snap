//! Pure, self-contained `G6OV` v1 Read-Only Extent Overlay format (`*.rpf.pc_ovl`).
//!
//! Shared single source of truth used by `tools/rpf9_cooker` (offline overlay builder/verifier)
//! and `runtime/platform` (`pc_ro_reuse.rs` Win32 sync/async RO file APIs + `pc_storage.rs`
//! Stage 1 IOCP async NVMe streaming).
//!
//! Design invariants (zero runtime bridge, fail-closed, bit-for-bit virtual equivalence):
//! 1. Virtual byte space `[0 .. virtual_size)` is 100% bit-for-bit identical to the full cooked
//!    PC RPF9, keeping `pc_rpf9_signatures.tsv` SHA-256, unmodified sub-RPF9 `0x028ce530`
//!    RSA-2048, and `.g6rg` `archive@offset` keys completely unchanged.
//! 2. Every extent in `extent_table` is strictly sorted, non-empty, contiguous, and covers
//!    `[0 .. virtual_size)` with zero gaps and zero overlaps.
//! 3. `metadata_sha256` authenticates header `[0x00..0x58] || rel_path || extent_table` using
//!    FIPS 180-4 SHA-256, preventing silent truncation or corrupted extent tables.
//! 4. `Base` extents reference ONLY the matching unmodified original Xbox 1.0.2.1 archive opened
//!    strictly with `GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

pub const G6OV_MAGIC: &[u8; 4] = b"G6OV";
pub const G6OV_VERSION: u32 = 1;
pub const G6OV_HEADER_LEN: usize = 128;
pub const EXTENT_RECORD_LEN: usize = 32;

pub const EXTENT_SRC_ZERO: u32 = 0;
pub const EXTENT_SRC_BASE: u32 = 1;
pub const EXTENT_SRC_DELTA: u32 = 2;

/// Cooked PC RPF9 archives eligible for opt-in `.pc_ovl` read-only extent overlay backing.
/// (`textures.rpf` is 100% modified and intentionally excluded.)
pub const OVERLAID_COOKED_RPF9S: &[&str] = &[
    "levels.rpf",
    "pack/story000/story000.rpf",
    "pack/core_restofworld/core_restofworld.rpf",
    "pack/shared_minigame000/shared_minigame000.rpf",
    "data.rpf",
    "pack/story000_restofworld/story000_restofworld.rpf",
];

pub fn is_allowlisted_overlaid_rpf9(rel_lower: &str) -> bool {
    OVERLAID_COOKED_RPF9S.iter().any(|&p| p == rel_lower)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ExtentRecord {
    pub virt_off: u64,
    pub len: u64,
    pub phys_off: u64,
    pub source: u32,
    pub reserved: u32,
}

const _: () = assert!(std::mem::size_of::<ExtentRecord>() == EXTENT_RECORD_LEN);

#[derive(Debug, Clone)]
pub struct ParsedPcOvl {
    pub rel_path: String,
    pub virtual_size: u64,
    pub base_expected_size: u64,
    pub base_sha256: [u8; 32],
    pub extent_table_off: u64,
    pub delta_data_off: u64,
    pub delta_file_size: u64,
    pub metadata_sha256: [u8; 32],
    pub extents: Box<[ExtentRecord]>,
}

impl ParsedPcOvl {
    /// Binary-searches the extent covering `virt_off` (`O(log N)`, ~10-12 comparisons on `levels.rpf`).
    #[inline]
    pub fn find_extent(&self, virt_off: u64) -> Option<&ExtentRecord> {
        if virt_off >= self.virtual_size || self.extents.is_empty() {
            return None;
        }
        let pos = self.extents.partition_point(|e| e.virt_off <= virt_off);
        let idx = pos.checked_sub(1)?;
        let ext = &self.extents[idx];
        if virt_off < ext.virt_off.saturating_add(ext.len) {
            Some(ext)
        } else {
            None
        }
    }

    /// Returns the starting extent index for `virt_off`, or `None` if out of range.
    #[inline]
    pub fn find_extent_index(&self, virt_off: u64) -> Option<usize> {
        if virt_off >= self.virtual_size || self.extents.is_empty() {
            return None;
        }
        let pos = self.extents.partition_point(|e| e.virt_off <= virt_off);
        let idx = pos.checked_sub(1)?;
        let ext = &self.extents[idx];
        (virt_off < ext.virt_off.saturating_add(ext.len)).then_some(idx)
    }
}

// =============================================================================
// Compact Self-Contained FIPS 180-4 SHA-256 (zero external crate deps)
// =============================================================================

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub struct OvlSha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl OvlSha256 {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let blk = self.buf;
            compress_sha256_block(&mut self.state, &blk);
            self.buf_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let blk: &[u8; 64] = data[..64].try_into().unwrap();
            compress_sha256_block(&mut self.state, blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let blk = self.buf;
            compress_sha256_block(&mut self.state, &blk);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.buf;
        compress_sha256_block(&mut self.state, &blk);
        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

#[inline]
fn compress_sha256_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub fn ovl_hex_encode_32(d: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(64);
    for &b in d {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0xF) as usize]);
    }
    String::from_utf8(out).unwrap()
}

pub fn ovl_hex_decode_32(s: &str) -> Option<[u8; 32]> {
    let bytes = s.trim().as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = match bytes[i * 2] {
            b'0'..=b'9' => bytes[i * 2] - b'0',
            b'a'..=b'f' => bytes[i * 2] - b'a' + 10,
            b'A'..=b'F' => bytes[i * 2] - b'A' + 10,
            _ => return None,
        };
        let lo = match bytes[i * 2 + 1] {
            b'0'..=b'9' => bytes[i * 2 + 1] - b'0',
            b'a'..=b'f' => bytes[i * 2 + 1] - b'a' + 10,
            b'A'..=b'F' => bytes[i * 2 + 1] - b'A' + 10,
            _ => return None,
        };
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

/// Coalesces adjacent contiguous extents with identical `source` and contiguous `phys_off`
/// (or consecutive `Zero` extents).
pub fn coalesce_extents(raw: Vec<ExtentRecord>) -> Vec<ExtentRecord> {
    let mut out: Vec<ExtentRecord> = Vec::with_capacity(raw.len());
    for ext in raw {
        if ext.len == 0 {
            continue;
        }
        if let Some(last) = out.last_mut() {
            let virt_contig = last.virt_off.checked_add(last.len) == Some(ext.virt_off);
            if virt_contig && last.source == ext.source {
                let phys_contig = match ext.source {
                    EXTENT_SRC_ZERO => true,
                    EXTENT_SRC_BASE | EXTENT_SRC_DELTA => {
                        last.phys_off.checked_add(last.len) == Some(ext.phys_off)
                    }
                    _ => false,
                };
                if phys_contig {
                    last.len = last.len.saturating_add(ext.len);
                    continue;
                }
            }
        }
        out.push(ext);
    }
    out
}

/// Computes aligned `(extent_table_off, delta_data_off)` for a `G6OV` v1 file.
pub fn compute_ovl_layout(rel_path_len: usize, extent_count: usize) -> (u64, u64) {
    let extent_table_off = ((G6OV_HEADER_LEN + rel_path_len + 7) & !7) as u64;
    let table_end = extent_table_off + (extent_count as u64) * (EXTENT_RECORD_LEN as u64);
    let delta_data_off = (table_end + 4095) & !4095;
    (extent_table_off, delta_data_off)
}

/// Encodes the full 4096B-aligned `G6OV` v1 metadata prefix (`header || rel_path || pad || extent_table || pad`)
/// ready to write at offset `0` of `.pc_ovl`.
pub fn encode_ovl_metadata_prefix(
    rel_path: &str,
    virtual_size: u64,
    base_expected_size: u64,
    base_sha256: [u8; 32],
    extents: &[ExtentRecord],
    delta_file_size: u64,
) -> Result<Vec<u8>, String> {
    let rel_bytes = rel_path.as_bytes();
    if rel_bytes.is_empty() || rel_bytes.len() > 1024 {
        return Err(format!("invalid rel_path length {}", rel_bytes.len()));
    }
    if extents.is_empty() || extents.len() > 4_000_000 {
        return Err(format!("invalid extent_count {}", extents.len()));
    }
    let (extent_table_off, delta_data_off) = compute_ovl_layout(rel_bytes.len(), extents.len());
    if delta_file_size < delta_data_off {
        return Err(format!(
            "delta_file_size {delta_file_size} < delta_data_off {delta_data_off}"
        ));
    }

    let mut hdr = [0u8; G6OV_HEADER_LEN];
    hdr[0x00..0x04].copy_from_slice(G6OV_MAGIC);
    hdr[0x04..0x08].copy_from_slice(&G6OV_VERSION.to_le_bytes());
    hdr[0x08..0x0C].copy_from_slice(&(extents.len() as u32).to_le_bytes());
    hdr[0x0C..0x10].copy_from_slice(&(rel_bytes.len() as u32).to_le_bytes());
    hdr[0x10..0x18].copy_from_slice(&virtual_size.to_le_bytes());
    hdr[0x18..0x20].copy_from_slice(&base_expected_size.to_le_bytes());
    hdr[0x20..0x40].copy_from_slice(&base_sha256);
    hdr[0x40..0x48].copy_from_slice(&extent_table_off.to_le_bytes());
    hdr[0x48..0x50].copy_from_slice(&delta_data_off.to_le_bytes());
    hdr[0x50..0x58].copy_from_slice(&delta_file_size.to_le_bytes());

    let mut tbl = Vec::with_capacity(extents.len() * EXTENT_RECORD_LEN);
    for e in extents {
        tbl.extend_from_slice(&e.virt_off.to_le_bytes());
        tbl.extend_from_slice(&e.len.to_le_bytes());
        tbl.extend_from_slice(&e.phys_off.to_le_bytes());
        tbl.extend_from_slice(&e.source.to_le_bytes());
        tbl.extend_from_slice(&e.reserved.to_le_bytes());
    }

    let mut sha = OvlSha256::new();
    sha.update(&hdr[0x00..0x58]);
    sha.update(rel_bytes);
    sha.update(&tbl);
    let meta_digest = sha.finalize();
    hdr[0x58..0x78].copy_from_slice(&meta_digest);

    let mut out = vec![0u8; delta_data_off as usize];
    out[0..G6OV_HEADER_LEN].copy_from_slice(&hdr);
    out[G6OV_HEADER_LEN..G6OV_HEADER_LEN + rel_bytes.len()].copy_from_slice(rel_bytes);
    let toff = extent_table_off as usize;
    out[toff..toff + tbl.len()].copy_from_slice(&tbl);
    Ok(out)
}

/// Strictly parses and validates a `G6OV` v1 `.pc_ovl` file handle (fail-closed on any violation).
pub fn parse_and_validate_pc_ovl_handle(f: &mut File) -> Result<ParsedPcOvl, String> {
    let actual_file_size = f
        .metadata()
        .map_err(|e| format!("stat .pc_ovl failed: {e}"))?
        .len();
    if actual_file_size < G6OV_HEADER_LEN as u64 {
        return Err(format!(".pc_ovl too small ({actual_file_size} B)"));
    }
    f.seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek .pc_ovl failed: {e}"))?;
    let mut hdr = [0u8; G6OV_HEADER_LEN];
    f.read_exact(&mut hdr)
        .map_err(|e| format!("read .pc_ovl header failed: {e}"))?;

    if &hdr[0x00..0x04] != G6OV_MAGIC {
        return Err("invalid G6OV magic".to_string());
    }
    let version = u32::from_le_bytes(hdr[0x04..0x08].try_into().unwrap());
    if version != G6OV_VERSION {
        return Err(format!("unsupported G6OV version {version}"));
    }
    let extent_count = u32::from_le_bytes(hdr[0x08..0x0C].try_into().unwrap()) as usize;
    let rel_path_len = u32::from_le_bytes(hdr[0x0C..0x10].try_into().unwrap()) as usize;
    let virtual_size = u64::from_le_bytes(hdr[0x10..0x18].try_into().unwrap());
    let base_expected_size = u64::from_le_bytes(hdr[0x18..0x20].try_into().unwrap());
    let mut base_sha256 = [0u8; 32];
    base_sha256.copy_from_slice(&hdr[0x20..0x40]);
    let extent_table_off = u64::from_le_bytes(hdr[0x40..0x48].try_into().unwrap());
    let delta_data_off = u64::from_le_bytes(hdr[0x48..0x50].try_into().unwrap());
    let delta_file_size = u64::from_le_bytes(hdr[0x50..0x58].try_into().unwrap());
    let mut metadata_sha256 = [0u8; 32];
    metadata_sha256.copy_from_slice(&hdr[0x58..0x78]);
    let reserved = u64::from_le_bytes(hdr[0x78..0x80].try_into().unwrap());

    if reserved != 0 {
        return Err(format!("non-zero G6OV reserved field {reserved:#x}"));
    }
    if extent_count == 0 || extent_count > 4_000_000 {
        return Err(format!("invalid G6OV extent_count {extent_count}"));
    }
    if rel_path_len == 0 || rel_path_len > 1024 {
        return Err(format!("invalid G6OV rel_path_len {rel_path_len}"));
    }
    if virtual_size == 0 || base_expected_size == 0 {
        return Err("zero G6OV virtual_size or base_expected_size".to_string());
    }
    if delta_file_size != actual_file_size {
        return Err(format!(
            "G6OV delta_file_size mismatch: header={delta_file_size}, actual={actual_file_size}"
        ));
    }
    let (exp_tbl_off, exp_delta_off) = compute_ovl_layout(rel_path_len, extent_count);
    if extent_table_off != exp_tbl_off || delta_data_off != exp_delta_off {
        return Err(format!(
            "G6OV layout offset mismatch: tbl={extent_table_off}/{exp_tbl_off}, delta={delta_data_off}/{exp_delta_off}"
        ));
    }
    if delta_data_off > actual_file_size {
        return Err(format!(
            "G6OV delta_data_off {delta_data_off} > file size {actual_file_size}"
        ));
    }

    let mut rel_buf = vec![0u8; rel_path_len];
    f.read_exact(&mut rel_buf)
        .map_err(|e| format!("read G6OV rel_path failed: {e}"))?;
    let rel_path = String::from_utf8(rel_buf.clone())
        .map_err(|_| "invalid UTF-8 in G6OV rel_path".to_string())?;

    let tbl_bytes_len = extent_count
        .checked_mul(EXTENT_RECORD_LEN)
        .ok_or_else(|| "extent table size overflow".to_string())?;
    f.seek(SeekFrom::Start(extent_table_off))
        .map_err(|e| format!("seek G6OV extent table failed: {e}"))?;
    let mut tbl_raw = vec![0u8; tbl_bytes_len];
    f.read_exact(&mut tbl_raw)
        .map_err(|e| format!("read G6OV extent table failed: {e}"))?;

    // Verify metadata SHA-256 BEFORE trusting any extent record
    let mut sha = OvlSha256::new();
    sha.update(&hdr[0x00..0x58]);
    sha.update(&rel_buf);
    sha.update(&tbl_raw);
    let actual_meta = sha.finalize();
    if actual_meta != metadata_sha256 {
        return Err(format!(
            "G6OV metadata SHA-256 mismatch: expected {}, got {}",
            ovl_hex_encode_32(&metadata_sha256),
            ovl_hex_encode_32(&actual_meta)
        ));
    }

    // Parse and validate every extent: strict full coverage [0..virtual_size) & physical bounds
    let mut extents = Vec::with_capacity(extent_count);
    let mut cursor = 0u64;
    for i in 0..extent_count {
        let o = i * EXTENT_RECORD_LEN;
        let virt_off = u64::from_le_bytes(tbl_raw[o..o + 8].try_into().unwrap());
        let len = u64::from_le_bytes(tbl_raw[o + 8..o + 16].try_into().unwrap());
        let phys_off = u64::from_le_bytes(tbl_raw[o + 16..o + 24].try_into().unwrap());
        let source = u32::from_le_bytes(tbl_raw[o + 24..o + 28].try_into().unwrap());
        let ext_res = u32::from_le_bytes(tbl_raw[o + 28..o + 32].try_into().unwrap());

        if ext_res != 0 {
            return Err(format!("extent[{i}] non-zero reserved {ext_res:#x}"));
        }
        if len == 0 {
            return Err(format!("extent[{i}] has zero length"));
        }
        if virt_off != cursor {
            return Err(format!(
                "extent[{i}] gap/overlap: virt_off={virt_off:#x} != expected {cursor:#x}"
            ));
        }
        let virt_end = virt_off
            .checked_add(len)
            .ok_or_else(|| format!("extent[{i}] virtual end overflow"))?;
        match source {
            EXTENT_SRC_ZERO => {
                if phys_off != 0 {
                    return Err(format!("extent[{i}] Zero source with non-zero phys_off {phys_off:#x}"));
                }
            }
            EXTENT_SRC_BASE => {
                let pend = phys_off
                    .checked_add(len)
                    .ok_or_else(|| format!("extent[{i}] Base phys_end overflow"))?;
                if pend > base_expected_size {
                    return Err(format!(
                        "extent[{i}] Base range [{phys_off:#x}..{pend:#x}) exceeds base_expected_size {base_expected_size:#x}"
                    ));
                }
            }
            EXTENT_SRC_DELTA => {
                let pend = phys_off
                    .checked_add(len)
                    .ok_or_else(|| format!("extent[{i}] Delta phys_end overflow"))?;
                if phys_off < delta_data_off || pend > delta_file_size {
                    return Err(format!(
                        "extent[{i}] Delta range [{phys_off:#x}..{pend:#x}) outside [{delta_data_off:#x}..{delta_file_size:#x})"
                    ));
                }
            }
            other => {
                return Err(format!("extent[{i}] invalid source {other}"));
            }
        }
        extents.push(ExtentRecord {
            virt_off,
            len,
            phys_off,
            source,
            reserved: 0,
        });
        cursor = virt_end;
    }

    if cursor != virtual_size {
        return Err(format!(
            "G6OV coverage end {cursor:#x} != virtual_size {virtual_size:#x}"
        ));
    }

    Ok(ParsedPcOvl {
        rel_path,
        virtual_size,
        base_expected_size,
        base_sha256,
        extent_table_off,
        delta_data_off,
        delta_file_size,
        metadata_sha256,
        extents: extents.into_boxed_slice(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn g6ov_roundtrip_lookup_coalesce_and_tamper_reject() {
        let mut sha = OvlSha256::new();
        sha.update(b"abc");
        assert_eq!(
            ovl_hex_encode_32(&sha.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let raw_extents = vec![
            ExtentRecord { virt_off: 0, len: 512, phys_off: 4096, source: EXTENT_SRC_DELTA, reserved: 0 },
            ExtentRecord { virt_off: 512, len: 512, phys_off: 4608, source: EXTENT_SRC_DELTA, reserved: 0 },
            ExtentRecord { virt_off: 1024, len: 256, phys_off: 0, source: EXTENT_SRC_ZERO, reserved: 0 },
            ExtentRecord { virt_off: 1280, len: 256, phys_off: 0, source: EXTENT_SRC_ZERO, reserved: 0 },
            ExtentRecord { virt_off: 1536, len: 1024, phys_off: 8192, source: EXTENT_SRC_BASE, reserved: 0 },
            ExtentRecord { virt_off: 2560, len: 1024, phys_off: 9216, source: EXTENT_SRC_BASE, reserved: 0 },
        ];
        let coalesced = coalesce_extents(raw_extents);
        assert_eq!(coalesced.len(), 3);
        assert_eq!(coalesced[0].len, 1024);
        assert_eq!(coalesced[1].len, 512);
        assert_eq!(coalesced[2].len, 2048);

        let rel = "pack/story000/story000.rpf";
        let (_, delta_off) = compute_ovl_layout(rel.len(), coalesced.len());
        assert_eq!(delta_off, 4096);
        let delta_file_size = delta_off + 1024;
        let base_sha = [0xABu8; 32];
        let prefix = encode_ovl_metadata_prefix(rel, 3584, 65536, base_sha, &coalesced, delta_file_size).unwrap();

        let tmp = std::env::temp_dir().join(format!("test_g6ov_{}.pc_ovl", std::process::id()));
        {
            let mut f = File::create(&tmp).unwrap();
            f.write_all(&prefix).unwrap();
            f.write_all(&vec![0x5Au8; 1024]).unwrap();
        }

        let mut rf = File::open(&tmp).unwrap();
        let parsed = parse_and_validate_pc_ovl_handle(&mut rf).unwrap();
        assert_eq!(parsed.rel_path, rel);
        assert_eq!(parsed.virtual_size, 3584);
        assert_eq!(parsed.extents.len(), 3);
        assert_eq!(parsed.find_extent(0).unwrap().source, EXTENT_SRC_DELTA);
        assert_eq!(parsed.find_extent(1023).unwrap().source, EXTENT_SRC_DELTA);
        assert_eq!(parsed.find_extent(1024).unwrap().source, EXTENT_SRC_ZERO);
        assert_eq!(parsed.find_extent(1536).unwrap().source, EXTENT_SRC_BASE);
        assert_eq!(parsed.find_extent(3583).unwrap().source, EXTENT_SRC_BASE);
        assert!(parsed.find_extent(3584).is_none());

        // Tamper 1 byte in extent table -> must fail closed on metadata_sha256!
        let mut bytes = std::fs::read(&tmp).unwrap();
        let toff = parsed.extent_table_off as usize;
        bytes[toff + 16] ^= 0x01;
        std::fs::write(&tmp, &bytes).unwrap();
        let mut rf2 = File::open(&tmp).unwrap();
        assert!(parse_and_validate_pc_ovl_handle(&mut rf2).is_err());

        let _ = std::fs::remove_file(&tmp);
    }
}
