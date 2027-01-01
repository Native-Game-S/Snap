//! Build-time RPF9 TOC signature verification (`0x008ec22c` call-site replacement).
//!
//! - Offline-repacked PC RPF9 archives listed in the static build-time manifest
//!   `pc_rpf9_signatures.tsv` are verified by computing FIPS 180-4 SHA-256 on the spot over
//!   the exact 4 TOC spans covered by Rockstar's RSA-2048 signature (`0x01fb2380`):
//!     1. `toc[0x00 .. 0x10]`
//!     2. `toc[0x18 .. sig_off]`
//!     3. `toc[sig_off + 0x100 .. sz2]`
//!     4. `tail[0 .. sz1 - sz2]` (when `sz1 > sz2`)
//!   Mismatch refuses mount (`return 0`, identical to RSA verification failure) and logs an error.
//! - All unmodified original RPF9 archives (not in `pc_rpf9_signatures.tsv`) invoke the
//!   original untouched `0x028ce530` RSA-2048 verifier directly.
//! - Disassembly of `0x028ce530..0x028ce57f` and `0x00daed40..0x00daef7f` confirms zero side
//!   effects beyond returning `bool` (`al = 0` or `1`); all temporary buffers are freed via
//!   `0x04d9c130` and `TocView` / `fiPackfile` are strictly read-only.

use rustc_hash::{FxHashMap, FxHashSet};
use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
};

const RVA_ORIG_RPF9_VERIFY_RSA: usize = 0x028c_e530;
/// Sole `fiPackfile` dispatch table RVA in `game_scarlett_master.exe` v1.0.2.1 (`0x00fc2572`).
const RVA_FIPACKFILE_TABLE: usize = 0x062f_d480;
/// Sole `fiPackfileHdr` dispatch table RVA in `game_scarlett_master.exe` v1.0.2.1 (`0x00fc2257`).
pub(crate) const RVA_FIPACKFILE_HDR_TABLE: usize = 0x062f_d890;
/// `rage::strRawStreamer` (`RawStreamer`) primary `fiDevice` dispatch table RVA (`0x01dd1ae4`).
/// Its `[+0x08]` slot is its secondary `fiCollection` dispatch table (`0x0631_d1e0`), NOT an
/// `fiPackfileHdr*`.
const RVA_RAW_STREAMER_TABLE: usize = 0x0631_cdd0;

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

pub(crate) struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    #[inline]
    pub(crate) fn new() -> Self {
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

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        self.total_bytes += data.len() as u64;
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let blk = self.buf;
            compress_block(&mut self.state, &blk);
            self.buf_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let blk: &[u8; 64] = data[..64].try_into().unwrap();
            compress_block(&mut self.state, blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let blk = self.buf;
            compress_block(&mut self.state, &blk);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.buf;
        compress_block(&mut self.state, &blk);

        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

#[inline]
fn compress_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K256[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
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

pub(crate) fn hex_encode_32(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = Vec::with_capacity(64);
    for &b in digest {
        s.push(HEX[(b >> 4) as usize]);
        s.push(HEX[(b & 0xF) as usize]);
    }
    String::from_utf8(s).unwrap()
}

pub(crate) fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

static PC_MANIFEST_OK_CNT: AtomicU64 = AtomicU64::new(0);
static PC_MANIFEST_FAIL_CNT: AtomicU64 = AtomicU64::new(0);
static ORIG_RSA_OK_CNT: AtomicU64 = AtomicU64::new(0);
static ORIG_RSA_FAIL_CNT: AtomicU64 = AtomicU64::new(0);

fn candidate_manifest_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(assets_dir) = std::env::var("GTA6_ASSETS_DIR") {
        let trimmed = assets_dir.trim();
        if !trimmed.is_empty() {
            out.push(Path::new(trimmed).join("pc_rpf9_signatures.tsv"));
        }
    }
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(dir) = exe_path.parent()
    {
        out.push(dir.join("pc_rpf9_signatures.tsv"));
        if let Some(parent) = dir.parent() {
            out.push(parent.join("assets").join("pc_rpf9_signatures.tsv"));
            out.push(parent.join("build").join("pc_rpf9_signatures.tsv"));
        }
    }
    out.push(PathBuf::from(r"assets\pc_rpf9_signatures.tsv"));
    out.push(PathBuf::from(r"build\pc_rpf9_signatures.tsv"));
    out
}

fn manifest() -> &'static FxHashMap<String, [u8; 32]> {
    static MANIFEST: OnceLock<FxHashMap<String, [u8; 32]>> = OnceLock::new();
    MANIFEST.get_or_init(|| {
        // FIPS 180-4 SHA-256 self-test
        let mut st = Sha256::new();
        st.update(b"abc");
        assert_eq!(
            hex_encode_32(&st.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "NativeRpf9Verify SHA-256 self-test failed"
        );

        let mut map = FxHashMap::default();
        for path in candidate_manifest_paths() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    if let Some((k, hex_str)) = trimmed.split_once('\t')
                        && let Some(digest) = hex_decode_32(hex_str.trim())
                    {
                        map.insert(k.trim().to_ascii_lowercase(), digest);
                    }
                }
                crate::safety::log_line(&format!(
                    "NativeRpf9Verify: loaded {} build-time PC RPF9 SHA-256 signatures from {} (original archives -> untouched 0x028ce530 RSA-2048)",
                    map.len(),
                    path.display()
                ));
                return map;
            }
        }
        crate::safety::log_line(
            "WARN: NativeRpf9Verify could not find pc_rpf9_signatures.tsv — all RPF9 archives will require original 0x028ce530 RSA-2048!",
        );
        map
    })
}

fn strip_dir_prefix_ci(path_norm: &str, dir_raw: &str) -> Option<String> {
    let mut ad = dir_raw
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(dir_raw.trim())
        .replace('\\', "/")
        .to_ascii_lowercase();
    while ad.ends_with('/') {
        ad.pop();
    }
    if ad.is_empty() {
        return None;
    }
    if path_norm == ad {
        return Some(String::new());
    }
    let with_slash = format!("{ad}/");
    path_norm
        .strip_prefix(&with_slash)
        .map(|rest| rest.to_string())
}

fn is_valid_addon_pack_scheme(scheme: &str) -> bool {
    if scheme.len() < 2 {
        return false;
    }
    if matches!(
        scheme,
        "packroot" | "platform" | "common" | "update" | "memory"
    ) {
        return false;
    }
    scheme
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn cached_pack_subdirs(assets_prefix: Option<&str>) -> &'static FxHashSet<String> {
    static PACK_SUBDIRS: OnceLock<FxHashSet<String>> = OnceLock::new();
    PACK_SUBDIRS.get_or_init(|| {
        let mut set = FxHashSet::default();
        if let Some(root) = assets_prefix {
            let pack_dir = Path::new(root).join("pack");
            if let Ok(entries) = std::fs::read_dir(&pack_dir) {
                for ent in entries.flatten() {
                    if ent.file_type().is_ok_and(|ft| ft.is_dir()) {
                        let name = ent.file_name().to_string_lossy().to_ascii_lowercase();
                        if is_valid_addon_pack_scheme(&name) {
                            set.insert(name);
                        }
                    }
                }
            }
        }
        set
    })
}

fn normalize_root_rel_path_with_roots(
    raw: &str,
    assets_prefix: Option<&str>,
    source_ro_prefix: Option<&str>,
) -> String {
    normalize_root_rel_path_with_roots_and_packs(raw, assets_prefix, source_ro_prefix, None)
}

fn normalize_root_rel_path_with_roots_and_packs(
    raw: &str,
    assets_prefix: Option<&str>,
    source_ro_prefix: Option<&str>,
    pack_subdirs: Option<&FxHashSet<String>>,
) -> String {
    let trimmed = raw.trim();
    let stripped_ext = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\"))
        .unwrap_or(trimmed);
    let mut s = stripped_ext.replace('\\', "/").to_ascii_lowercase();
    let mut stripped_root = false;
    if let Some(assets_dir) = assets_prefix {
        if let Some(rel) = strip_dir_prefix_ci(&s, assets_dir) {
            s = rel;
            stripped_root = true;
        }
    }
    if !stripped_root {
        if let Some(source_ro_dir) = source_ro_prefix {
            if let Some(rel) = strip_dir_prefix_ci(&s, source_ro_dir) {
                s = rel;
            }
        }
    }
    if let Some((scheme, rest)) = s.split_once(":/") {
        if scheme == "packroot" {
            s = rest.to_string();
        } else if let Some(pack_dir) = scheme.strip_suffix("_gc")
            && !pack_dir.is_empty()
            && !pack_dir.contains('/')
        {
            s = format!("pack/{pack_dir}/{}", rest.trim_start_matches('/'));
        } else if is_valid_addon_pack_scheme(scheme)
            && pack_subdirs.is_some_and(|dirs| dirs.contains(scheme))
        {
            s = format!("pack/{scheme}/{}", rest.trim_start_matches('/'));
        } else if let Some(idx) = s.find("/assets/") {
            s = s[idx + "/assets/".len()..].to_string();
        }
    } else if let Some(rest) = s.strip_prefix("packroot:") {
        s = rest.to_string();
    } else if let Some((scheme, rest)) = s.split_once(':')
        && is_valid_addon_pack_scheme(scheme)
        && pack_subdirs.is_some_and(|dirs| dirs.contains(scheme))
    {
        s = format!("pack/{scheme}/{}", rest.trim_start_matches('/'));
    } else if let Some(idx) = s.find("/assets/") {
        s = s[idx + "/assets/".len()..].to_string();
    }
    while s.contains("/./") {
        s = s.replace("/./", "/");
    }
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest.to_string();
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest.to_string();
        } else {
            break;
        }
    }
    s
}

fn normalize_root_rel_path(raw: &str) -> String {
    let assets_prefix = std::env::var("GTA6_ASSETS_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()))
        });
    let source_ro_prefix = std::env::var("GTA6_SOURCE_RO_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let pack_dirs = cached_pack_subdirs(assets_prefix.as_deref());
    normalize_root_rel_path_with_roots_and_packs(
        raw,
        assets_prefix.as_deref(),
        source_ro_prefix.as_deref(),
        Some(pack_dirs),
    )
}

fn is_readable_range(ptr: *const u8, len: usize) -> bool {
    let addr = ptr as usize;
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cur = addr;
    while cur < end {
        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        let ret = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if ret == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        let prot = mbi.Protect;
        if (prot & PAGE_GUARD) != 0 || (prot & PAGE_NOACCESS) != 0 || prot == 0 {
            return false;
        }
        let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if region_end <= cur {
            return false;
        }
        cur = region_end;
    }
    true
}

/// Extracts and validates the `fiPackfileHdr*` stored at `[fiPackfile + 0x08]`.
///
/// Rejects non-packfile `fiDevice*` instances (notably `rage::strRawStreamer`, whose `[+0x08]` is
/// its secondary `fiCollection` dispatch table `0x0631_d1e0`, and any custom mod `fiDevice` whose
/// `[+0x08]` is not a genuine `fiPackfileHdr`).
unsafe fn extract_packfile_hdr_with_base(pf: *const u8, base: usize) -> Option<*const u8> {
    let pf_addr = pf as usize;
    if pf_addr < 0x10000 || (pf_addr & 7) != 0 {
        return None;
    }
    let expected_hdr_tbl = base.wrapping_add(RVA_FIPACKFILE_HDR_TABLE);
    let fast_pf = if base != 0 {
        let pf_tbl = unsafe { *(pf as *const usize) };
        if pf_tbl == base.wrapping_add(RVA_RAW_STREAMER_TABLE) {
            return None;
        }
        pf_tbl == base.wrapping_add(RVA_FIPACKFILE_TABLE)
    } else {
        false
    };

    let hdr = unsafe { *(pf.add(0x08) as *const *const u8) };
    let hdr_addr = hdr as usize;
    if hdr_addr < 0x10000 || (hdr_addr & 7) != 0 {
        return None;
    }
    if !fast_pf && !is_readable_range(hdr, 0x60) {
        return None;
    }
    if base != 0 {
        let hdr_tbl = unsafe { *(hdr as *const usize) };
        if hdr_tbl != expected_hdr_tbl {
            return None;
        }
    }
    Some(hdr)
}

/// Reconstructs the canonical archive relative path (`data.rpf`, `textures.rpf@0x18e000`, etc.)
/// from `caller_packfile` (`fiPackfile*`, `[fiPackfile + 0x08]` = `fiPackfileHdr*`), walking
/// RAGE's parent packfile device chain (`+0x1d0` `IsCollection`, `+0x1e0` `GetCollection`,
/// `[hdr + 0x20]` `byte_offset_in_parent`, `[hdr + 0x38]` RAGE SSO path string).
///
/// Safely returns `None` when passed a non-`fiPackfile` `fiDevice*` (such as `strRawStreamer`
/// streaming loose mod RSC8 files), and stops the parent walk cleanly if a parent device is not an
/// `fiPackfile`.
pub(crate) unsafe fn resolve_canonical_archive_key(caller_packfile: *const u8) -> Option<String> {
    unsafe { resolve_canonical_archive_key_with_base(caller_packfile, crate::big0::exe_base()) }
}

unsafe fn resolve_canonical_archive_key_with_base(
    caller_packfile: *const u8,
    base: usize,
) -> Option<String> {
    let mut cur_hdr = unsafe { extract_packfile_hdr_with_base(caller_packfile, base) }?;

    type IsCollectionFn = unsafe extern "C" fn(*const u8) -> u8;
    type GetCollectionFn = unsafe extern "C" fn(*const u8) -> *const u8;

    let mut nested_offsets: Vec<u64> = Vec::new();
    for _depth in 0..8 {
        let parent_dev = unsafe { *(cur_hdr.add(0x10) as *const *const u8) };
        let byte_off = unsafe { *(cur_hdr.add(0x20) as *const u64) };
        if !parent_dev.is_null() {
            let tbl = unsafe { *(parent_dev as *const *const usize) };
            if !tbl.is_null() {
                let is_col: IsCollectionFn = unsafe { std::mem::transmute(*tbl.add(0x1d0 / 8)) };
                if unsafe { is_col(parent_dev) } != 0 {
                    let get_col: GetCollectionFn =
                        unsafe { std::mem::transmute(*tbl.add(0x1e0 / 8)) };
                    let parent_pf = unsafe { get_col(parent_dev) };
                    let Some(next_hdr) =
                        (unsafe { extract_packfile_hdr_with_base(parent_pf, base) })
                    else {
                        // Parent device is a non-RPF9 collection (e.g. `strRawStreamer` or a
                        // custom mod `fiDevice`); stop walking parents and resolve `cur_hdr`'s own
                        // path string directly.
                        break;
                    };
                    nested_offsets.push(byte_off);
                    cur_hdr = next_hdr;
                    continue;
                }
            }
        }
        break;
    }

    let sso_flag = unsafe { *(cur_hdr.add(0x47) as *const i8) };
    let cstr_ptr = if sso_flag < 0 {
        unsafe { cur_hdr.add(0x38) as *const i8 }
    } else {
        unsafe { *(cur_hdr.add(0x38) as *const *const i8) }
    };
    if cstr_ptr.is_null() {
        return None;
    }
    let raw_str = unsafe { CStr::from_ptr(cstr_ptr) }.to_str().ok()?;
    let mut key = normalize_root_rel_path(raw_str);
    for &off in nested_offsets.iter().rev() {
        key.push_str(&format!("@{off:#x}"));
    }
    Some(key)
}

/// Hashes the exact 4 `TocView` byte spans covered by `0x028ce530 -> 0x00daed40 -> 0x01fb2380`.
unsafe fn compute_toc_view_sha256(toc_view: *const u8) -> Result<[u8; 32], &'static str> {
    if toc_view.is_null() {
        return Err("TocView is null");
    }
    let mode = unsafe { *(toc_view as *const u32) };
    if mode >= 2 {
        return Err("TocView mode >= 2");
    }
    let toc_base = unsafe { *(toc_view.add(0x08) as *const *const u8) };
    if toc_base.is_null() {
        return Err("TocView toc_base is null");
    }
    let tail_ptr = unsafe { *(toc_view.add(0x38) as *const *const u8) };

    let hdr = unsafe { std::slice::from_raw_parts(toc_base, 0x40) };
    if &hdr[0..4] != b"9FPR" {
        return Err("invalid 9FPR magic");
    }
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    let sz2 = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
    if sz2 < 0x40 || sz2 > sz1 || sz1 > 256 * 1024 * 1024 {
        return Err("invalid TOC sz1/sz2 bounds");
    }

    let head = unsafe { std::slice::from_raw_parts(toc_base, sz2) };
    let r11b = (head[0x2d] & 1) as usize;
    let r8d = u16::from_le_bytes(head[0x1a..0x1c].try_into().unwrap()) as usize;
    let r9d = u32::from_le_bytes(head[0x1c..0x20].try_into().unwrap()) as usize;
    let sec1 = if r11b != 0 { (0x40 + 0xf) & !0xf } else { (0x40 + 3) & !3 };
    let align_mask = if r11b != 0 { !0xfusize } else { !7usize };
    let pad = r11b * 8 + 7;
    let sec2 = (sec1 + r8d * 8 + pad) & align_mask;
    if sec1 + r8d * 8 > sz2 || sec2 + r9d > sz2 {
        return Err("sec1/sec2 out of sz2 bounds");
    }

    let mut sig_off_opt: Option<usize> = None;
    for want_tag in [6u32, 2u32] {
        for ti in 0..r8d {
            let pos = sec1 + ti * 8;
            let tag = u32::from_le_bytes(head[pos..pos + 4].try_into().unwrap());
            let toff = u32::from_le_bytes(head[pos + 4..pos + 8].try_into().unwrap()) as usize;
            if (tag & 0xFFFF) == want_tag {
                let entry_off = sec2 + toff;
                if entry_off + 4 > sec2 + r9d {
                    return Err("signature tag offset out of sec2 bounds");
                }
                if want_tag == 6 && head[entry_off] != 1 {
                    return Err("unsupported tag=6 hash_mode (expected 1 = SHA-256)");
                }
                sig_off_opt = Some(entry_off + 4);
                break;
            }
        }
        if sig_off_opt.is_some() {
            break;
        }
    }

    let sig_off = sig_off_opt.ok_or("missing RSA signature tag (6 or 2)")?;
    let sig_end = sig_off + 0x100;
    if sig_off < 0x18 || sig_end > sec2 + r9d || sig_end > sz2 {
        return Err("signature 256B block outside sec2/sz2");
    }

    let mut hasher = Sha256::new();
    hasher.update(&head[0x00..0x10]);
    hasher.update(&head[0x18..sig_off]);
    hasher.update(&head[sig_end..sz2]);
    if sz1 > sz2 {
        if tail_ptr.is_null() {
            return Err("TocView tail_ptr is null when sz1 > sz2");
        }
        let tail = unsafe { std::slice::from_raw_parts(tail_ptr, sz1 - sz2) };
        hasher.update(tail);
    }
    Ok(hasher.finalize())
}

pub unsafe fn verify_toc_or_rsa(toc_view: *const u8, caller_packfile: *const u8) -> u8 {
    let manifest_map = manifest();
    let key_opt = unsafe { resolve_canonical_archive_key(caller_packfile) };
    let key_display = key_opt.as_deref().unwrap_or("<unknown>");

    if let Some(key) = key_opt.as_deref()
        && let Some(expected) = manifest_map.get(key)
    {
        match unsafe { compute_toc_view_sha256(toc_view) } {
            Ok(actual) if &actual == expected => {
                let n = PC_MANIFEST_OK_CNT.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 16 || n % 200 == 0 || !key.contains('@') {
                    crate::safety::log_line(&format!(
                        "NativeRpf9Verify: PC manifest SHA-256 OK (#{n}) for '{key}'"
                    ));
                }
                return 1;
            }
            Ok(actual) => {
                let n = PC_MANIFEST_FAIL_CNT.fetch_add(1, Ordering::Relaxed) + 1;
                crate::safety::log_line(&format!(
                    "ERROR: RPF9 PC manifest SHA-256 verification FAILED (#{n}) for '{key}': expected {}, got {} — refusing mount!",
                    hex_encode_32(expected),
                    hex_encode_32(&actual)
                ));
                return 0;
            }
            Err(reason) => {
                let n = PC_MANIFEST_FAIL_CNT.fetch_add(1, Ordering::Relaxed) + 1;
                crate::safety::log_line(&format!(
                    "ERROR: RPF9 PC manifest SHA-256 verification FAILED (#{n}) for '{key}': {reason} — refusing mount!"
                ));
                return 0;
            }
        }
    }

    // Archive is NOT in the offline PC manifest -> execute original untouched 0x028ce530 RSA-2048!
    type OrigVerifyRsaFn = unsafe extern "C" fn(*const u8) -> u8;
    let orig_fn: OrigVerifyRsaFn =
        unsafe { std::mem::transmute(crate::big0::exe_base() + RVA_ORIG_RPF9_VERIFY_RSA) };
    let ok = unsafe { orig_fn(toc_view) };
    if ok != 0 {
        let n = ORIG_RSA_OK_CNT.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 16 || !key_display.contains('@') {
            crate::safety::log_line(&format!(
                "NativeRpf9Verify: original RSA-2048 (0x028ce530) OK (#{n}) for '{key_display}'"
            ));
        }
        1
    } else {
        let n = ORIG_RSA_FAIL_CNT.fetch_add(1, Ordering::Relaxed) + 1;
        crate::safety::log_line(&format!(
            "ERROR: RPF9 original RSA-2048 verification (0x028ce530) FAILED (#{n}) for '{key_display}' — refusing mount!"
        ));
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_both_assets_dir_and_source_ro_dir_to_identical_rpf9_keys() {
        let assets = Some(r"D:\pc_install\assets");
        let src_same = Some(r"D:\xbox_ro_source");
        let src_cross = Some(r"E:\external_ro_source\");

        assert_eq!(
            normalize_root_rel_path_with_roots(r"D:\pc_install\assets\audio.rpf", assets, src_same),
            "audio.rpf"
        );
        assert_eq!(
            normalize_root_rel_path_with_roots(r"D:\xbox_ro_source\audio.rpf", assets, src_same),
            "audio.rpf"
        );
        assert_eq!(
            normalize_root_rel_path_with_roots(
                r"\\?\E:\external_ro_source\pack\core_bvh4\core_bvh4.rpf",
                assets,
                src_cross
            ),
            "pack/core_bvh4/core_bvh4.rpf"
        );
        assert_eq!(
            normalize_root_rel_path_with_roots(
                r"E:/external_ro_source/pack/story000_bvh4/story000_bvh4.rpf",
                assets,
                src_cross
            ),
            "pack/story000_bvh4/story000_bvh4.rpf"
        );
        // Strict boundary: a sibling folder sharing a string prefix must NOT be stripped.
        assert_eq!(
            normalize_root_rel_path_with_roots(
                r"D:\xbox_ro_source_other\audio.rpf",
                assets,
                src_same
            ),
            "d:/xbox_ro_source_other/audio.rpf"
        );
    }

    #[test]
    fn resolve_canonical_archive_key_rejects_raw_streamer_and_non_packfile_devices() {
        let fake_base: usize = 0x0000_7ff6_0000_0000;

        // 1) Synthetic `strRawStreamer` layout: [+0x00] = RawStreamer primary table,
        //    [+0x08] = secondary dispatch table pointer (NOT an `fiPackfileHdr*`).
        let fake_secondary_tbl: [usize; 12] = [0x1111_1111; 12];
        let raw_streamer_obj: [usize; 4] = [
            fake_base + RVA_RAW_STREAMER_TABLE,
            fake_secondary_tbl.as_ptr() as usize,
            0,
            0,
        ];
        let res_raw = unsafe {
            resolve_canonical_archive_key_with_base(
                raw_streamer_obj.as_ptr() as *const u8,
                fake_base,
            )
        };
        assert_eq!(res_raw, None, "RawStreamer must return None without dereferencing [+0x08]");

        // 2) Synthetic custom mod `fiDevice` whose [+0x08] is a small integer (non-pointer).
        let custom_mod_dev: [usize; 4] = [fake_base + 0x0123_4560, 0x0000_0001, 0, 0];
        let res_custom_int = unsafe {
            resolve_canonical_archive_key_with_base(
                custom_mod_dev.as_ptr() as *const u8,
                fake_base,
            )
        };
        assert_eq!(res_custom_int, None, "custom fiDevice with integer [+0x08] must return None");

        // 3) Synthetic custom mod `fiDevice` whose [+0x08] points to a readable struct that does
        //    NOT carry `fiPackfileHdr`'s table pointer.
        let non_hdr_struct: [usize; 12] = [fake_base + 0x0631_d1e0; 12];
        let custom_mod_dev2: [usize; 4] = [
            fake_base + 0x0123_4560,
            non_hdr_struct.as_ptr() as usize,
            0,
            0,
        ];
        let res_custom_non_hdr = unsafe {
            resolve_canonical_archive_key_with_base(
                custom_mod_dev2.as_ptr() as *const u8,
                fake_base,
            )
        };
        assert_eq!(
            res_custom_non_hdr, None,
            "custom fiDevice with non-fiPackfileHdr [+0x08] must return None"
        );

        // 4) Genuine `fiPackfile` + `fiPackfileHdr` with inline SSO path resolves cleanly.
        #[repr(align(8))]
        struct FakeHdr([u8; 0x60]);
        let mut hdr = FakeHdr([0u8; 0x60]);
        hdr.0[0x00..0x08].copy_from_slice(&(fake_base + RVA_FIPACKFILE_HDR_TABLE).to_le_bytes());
        let name = b"data.rpf\0";
        hdr.0[0x38..0x38 + name.len()].copy_from_slice(name);
        hdr.0[0x47] = 0x80; // negative i8 => inline SSO string at +0x38
        let real_pf: [usize; 4] = [
            fake_base + RVA_FIPACKFILE_TABLE,
            hdr.0.as_ptr() as usize,
            0,
            0,
        ];
        let res_ok = unsafe {
            resolve_canonical_archive_key_with_base(real_pf.as_ptr() as *const u8, fake_base)
        };
        assert_eq!(res_ok.as_deref(), Some("data.rpf"));
    }

    #[test]
    fn normalizes_generic_non_gc_addon_pack_schemes() {
        let mut packs = FxHashSet::default();
        packs.insert("wardrobe000".to_string());
        packs.insert("my_car_pack".to_string());
        let assets = Some(r"D:\Snap\assets");

        assert_eq!(
            normalize_root_rel_path_with_roots_and_packs(
                "wardrobe000:/data/itemdatabase/catalog_sp.rpf",
                assets,
                None,
                Some(&packs)
            ),
            "pack/wardrobe000/data/itemdatabase/catalog_sp.rpf"
        );
        assert_eq!(
            normalize_root_rel_path_with_roots_and_packs(
                "my_car_pack:vehicles.rpf",
                assets,
                None,
                Some(&packs)
            ),
            "pack/my_car_pack/vehicles.rpf"
        );
        // Single-letter drive and built-in virtual schemes must NOT be rewritten
        assert_eq!(
            normalize_root_rel_path_with_roots_and_packs(
                "D:/other/audio.rpf",
                assets,
                None,
                Some(&packs)
            ),
            "d:/other/audio.rpf"
        );
        assert_eq!(
            normalize_root_rel_path_with_roots_and_packs(
                "platform:/data/foo.rpf",
                assets,
                None,
                Some(&packs)
            ),
            "platform:/data/foo.rpf"
        );
        // Unknown pack scheme not present on disk is left untouched
        assert_eq!(
            normalize_root_rel_path_with_roots_and_packs(
                "unknownpack:/data/foo.rpf",
                assets,
                None,
                Some(&packs)
            ),
            "unknownpack:/data/foo.rpf"
        );
    }
}
