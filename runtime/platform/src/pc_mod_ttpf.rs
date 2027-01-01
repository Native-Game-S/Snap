//! Universal Community-Mod `.ttpf` PC Native v2 Cache Resolver (`pc_mod_ttpf`).
//!
//! Architecture invariants (zero runtime bridge, zero detiling inside `runtime/`):
//! - Default OFF (`MOD_TTPF_RESOLVER_ACTIVE == false`): single relaxed atomic load (~1 ns)
//!   with zero allocation or I/O when 0 community mods are loaded.
//! - Strictly excludes all vanilla base-game `.ttpf` locations (`data/ttdb/`, `pack/core_*`,
//!   `pack/story*`, `pack/shared_*`, and `_mod_ttpf_v2_cache/`).
//! - Wired into BOTH `pc_ro_reuse.rs` (Win32 read-only `CreateFileW/A`, `GetFileAttributes*`,
//!   `FindFirstFile*`) and `pc_storage.rs` (`gta6_pc_ds_open_file`) so RAGE's `0x01ACD760 ->
//!   0x03bdd340` Step A (`fiDevice::OpenBulk`) and Step B (`gta6_pc_ds_open_file`) always open
//!   the exact same PC Native v2 `.ttpf` under `assets/_mod_ttpf_v2_cache/<sha256>.ttpf`.
//! - Never modifies any mod's source `.ttpf` in place (preserving mod-internal SHA-256 checks).
//! - On cache miss (e.g. runtime-generated raw Xbox `0x00` `.ttpf`), invokes the external offline
//!   `tools/rpf9_cooker.exe cook-ttpf-v2` tool (with `CREATE_NO_WINDOW`) to produce a verified
//!   `ETPF[7]=0x52 + G6T2 v2` cache entry; `runtime/` contains zero Xbox tiling/detiling code.

use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use crate::pc_log;
use crate::pc_platform::{assets_dir, build_dir};
use crate::pc_sha256::{self, Sha256};
use crate::pc_v2_layout::{
    self, ETPF_MAGIC, ETPF_PC_NATIVE_V2_MARKER, RDS5_MAGIC,
};

#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MOD_TTPF_CACHE_SUBDIR: &str = "_mod_ttpf_v2_cache";
const MAX_MEM_CACHE_ENTRIES: usize = 2048;

static MOD_TTPF_RESOLVER_ACTIVE: AtomicBool = AtomicBool::new(false);
static MOD_TTPF_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static MOD_TTPF_CACHE_MISS_COOKS: AtomicU64 = AtomicU64::new(0);
static MOD_TTPF_COOK_ERRORS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FastFileKey {
    path_lower: String,
    file_len: u64,
    mtime_100ns: u64,
    sample_sha256: [u8; 32],
}

#[derive(Debug, Clone)]
enum CachedResolution {
    PassThrough,
    CachedV2(PathBuf),
}

static MEM_CACHE: OnceLock<RwLock<HashMap<FastFileKey, CachedResolution>>> = OnceLock::new();
static SHA_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
static LOGGED_RESOLVES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn mem_cache() -> &'static RwLock<HashMap<FastFileKey, CachedResolution>> {
    MEM_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn lock_for_sha256(sha256: &str) -> Arc<Mutex<()>> {
    let map = SHA_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = map.lock();
    if g.len() > 512 {
        g.retain(|_, v| Arc::strong_count(v) > 1);
    }
    Arc::clone(
        g.entry(sha256.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn log_once(key: &str, msg: &str) {
    let set = LOGGED_RESOLVES.get_or_init(|| Mutex::new(HashSet::new()));
    let is_new = set.lock().insert(key.to_owned());
    if is_new {
        pc_log!("{msg}");
    }
}

#[inline]
pub fn is_active() -> bool {
    MOD_TTPF_RESOLVER_ACTIVE.load(Ordering::Relaxed)
}

pub fn set_active(active: bool) {
    let prev = MOD_TTPF_RESOLVER_ACTIVE.swap(active, Ordering::Release);
    if prev != active {
        pc_log!(
            "[MOD_TTPF] resolver {} (hits={} cooks={} errors={})",
            if active { "ENABLED" } else { "DISABLED" },
            MOD_TTPF_CACHE_HITS.load(Ordering::Relaxed),
            MOD_TTPF_CACHE_MISS_COOKS.load(Ordering::Relaxed),
            MOD_TTPF_COOK_ERRORS.load(Ordering::Relaxed),
        );
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModTtpfStats {
    pub cache_hits: u64,
    pub cache_miss_cooks: u64,
    pub cook_errors: u64,
}

#[allow(dead_code)]
pub fn stats() -> ModTtpfStats {
    ModTtpfStats {
        cache_hits: MOD_TTPF_CACHE_HITS.load(Ordering::Relaxed),
        cache_miss_cooks: MOD_TTPF_CACHE_MISS_COOKS.load(Ordering::Relaxed),
        cook_errors: MOD_TTPF_COOK_ERRORS.load(Ordering::Relaxed),
    }
}

fn strip_extended_prefix(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        rest
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest
    } else {
        s
    }
}

fn normalize_path_lower(s: &str) -> String {
    let mut out = strip_extended_prefix(s.trim())
        .replace('\\', "/")
        .to_ascii_lowercase();
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    while out.ends_with('/') && !(out.len() == 3 && out.as_bytes()[1] == b':') {
        out.pop();
    }
    out
}

fn has_ttpf_ext_no_wildcards(raw: &str) -> bool {
    let t = raw.trim();
    if t.len() < 6 || t.contains('*') || t.contains('?') {
        return false;
    }
    let bytes = t.as_bytes();
    let n = bytes.len();
    bytes[n - 5] == b'.'
        && bytes[n - 4].eq_ignore_ascii_case(&b't')
        && bytes[n - 3].eq_ignore_ascii_case(&b't')
        && bytes[n - 2].eq_ignore_ascii_case(&b'p')
        && bytes[n - 1].eq_ignore_ascii_case(&b'f')
}

/// Returns `true` when `path` resides inside a vanilla base-game `.ttpf` subtree or inside
/// our own `_mod_ttpf_v2_cache/` directory. Vanilla base-game packs MUST NEVER pass through
/// the mod cache resolver.
pub fn is_vanilla_base_ttpf_path(path: &Path, assets_root: &Path) -> bool {
    let p_norm = normalize_path_lower(&path.to_string_lossy());
    let a_norm = normalize_path_lower(&assets_root.to_string_lossy());
    if a_norm.is_empty() {
        return false;
    }
    let prefix = if a_norm.ends_with('/') {
        a_norm
    } else {
        format!("{a_norm}/")
    };
    let Some(rel) = p_norm.strip_prefix(&prefix) else {
        return false;
    };
    let rel = rel.trim_start_matches("./");
    rel.starts_with("data/ttdb/")
        || rel.starts_with("pack/core_")
        || rel.starts_with("pack/story")
        || rel.starts_with("pack/shared_")
        || rel.starts_with("_mod_ttpf_v2_cache/")
}

fn resolve_abs_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    let s = abs.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        abs
    }
}

fn compute_sample_sha256(f: &mut File, file_len: u64) -> Result<[u8; 32], std::io::Error> {
    const SLICE: usize = 4096;
    let mut hasher = Sha256::new();
    hasher.update(&file_len.to_le_bytes());
    let mut buf = [0u8; SLICE];

    let offsets: [u64; 3] = if file_len <= (SLICE as u64) * 3 {
        [0, u64::MAX, u64::MAX]
    } else {
        [
            0,
            (file_len / 2).saturating_sub((SLICE / 2) as u64),
            file_len.saturating_sub(SLICE as u64),
        ]
    };

    if offsets[1] == u64::MAX {
        f.seek(SeekFrom::Start(0))?;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        for off in offsets {
            f.seek(SeekFrom::Start(off))?;
            let mut read_tot = 0usize;
            while read_tot < SLICE {
                let n = f.read(&mut buf[read_tot..])?;
                if n == 0 {
                    break;
                }
                read_tot += n;
            }
            hasher.update(&buf[..read_tot]);
        }
    }
    Ok(hasher.finalize())
}

fn probe_ttpf_marker_loose_file(f: &mut File, file_len: u64) -> Option<u8> {
    if file_len < 32 {
        return None;
    }
    if f.seek(SeekFrom::Start(0)).is_err() {
        return None;
    }
    let mut hdr = [0u8; 16];
    if f.read_exact(&mut hdr).is_err() || &hdr[0..4] != RDS5_MAGIC {
        return None;
    }
    let cnt = u32::from_le_bytes(hdr[4..8].try_into().ok()?) as usize;
    let uncomp_total = u64::from_le_bytes(hdr[8..16].try_into().ok()?) & ((1u64 << 40) - 1);
    if cnt < 2 || uncomp_total == 0 {
        return None;
    }
    let idx_area_bytes = 16u64.checked_add((cnt as u64).checked_mul(8)?)?;
    if idx_area_bytes > file_len {
        return None;
    }
    let mut idx01 = [0u8; 16];
    if f.read_exact(&mut idx01).is_err() {
        return None;
    }
    let q0 = u64::from_le_bytes(idx01[0..8].try_into().ok()?);
    let q1 = u64::from_le_bytes(idx01[8..16].try_into().ok()?);
    let file_off = (q0 & 0x03FF_FFFF) * 256;
    let next_off = (q1 & 0x03FF_FFFF) * 256;
    let codec4 = ((q0 >> 26) & 0xF) as u8;
    let u0 = ((q0 >> 30) & 0x3F_FFFF) * 4096;
    let u1 = if cnt == 2 {
        uncomp_total
    } else {
        ((q1 >> 30) & 0x3F_FFFF) * 4096
    };
    let pad = ((q0 >> 52) & 0xFFF) as usize;
    if file_off < idx_area_bytes || next_off <= file_off || next_off > file_len || u1 <= u0 {
        return None;
    }
    let comp_span = (next_off - file_off) as usize;
    if pad > comp_span {
        return None;
    }
    let comp_exact = comp_span - pad;
    let uncomp_len = (u1 - u0) as usize;
    if uncomp_len < 16 || uncomp_len > 64 * 1024 * 1024 {
        return None;
    }
    let mut raw0 = vec![0u8; comp_exact];
    if f.seek(SeekFrom::Start(file_off)).is_err() || f.read_exact(&mut raw0).is_err() {
        return None;
    }
    let etpf_hdr = match codec4 {
        0 => {
            if raw0.len() < 16 {
                return None;
            }
            raw0
        }
        8 => {
            let mut out = vec![0u8; uncomp_len];
            let cfg = zlib_rs::InflateConfig { window_bits: 15 };
            let (slice, rc) = zlib_rs::decompress_slice(&mut out, &raw0, cfg);
            if rc != zlib_rs::ReturnCode::Ok || slice.len() != uncomp_len {
                return None;
            }
            out
        }
        _ => return None,
    };
    if etpf_hdr.len() >= 16 && &etpf_hdr[0..4] == ETPF_MAGIC {
        Some(etpf_hdr[7])
    } else {
        None
    }
}

fn sha256_open_file_hex(f: &mut File) -> Result<String, std::io::Error> {
    f.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(pc_sha256::hex_encode_32(&hasher.finalize()))
}

fn is_valid_v2_cached_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    matches!(
        pc_v2_layout::probe_ttpf_marker_from_handle(&mut f),
        Ok(Some(ETPF_PC_NATIVE_V2_MARKER))
    )
}

pub fn locate_rpf9_cooker(assets_root: &Path, build_root: &Path) -> Option<PathBuf> {
    if let Ok(env_p) = std::env::var("GTA6_RPF9_COOKER") {
        let p = PathBuf::from(env_p.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(8);
    if let Some(p) = build_root.parent() {
        candidates.push(p.join("tools").join("rpf9_cooker.exe"));
        candidates.push(p.join("target").join("release").join("rpf9_cooker.exe"));
    }
    if let Some(p) = assets_root.parent() {
        candidates.push(p.join("tools").join("rpf9_cooker.exe"));
        candidates.push(p.join("target").join("release").join("rpf9_cooker.exe"));
    }
    candidates.push(build_root.join("rpf9_cooker.exe"));
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            candidates.push(exe_dir.join("rpf9_cooker.exe"));
            if let Some(root) = exe_dir.parent() {
                candidates.push(root.join("tools").join("rpf9_cooker.exe"));
                candidates.push(root.join("target").join("release").join("rpf9_cooker.exe"));
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn store_mem_cache(key: FastFileKey, val: CachedResolution) {
    let mut g = mem_cache().write();
    if g.len() >= MAX_MEM_CACHE_ENTRIES {
        g.clear();
    }
    g.insert(key, val);
}

fn resolve_mod_ttpf_with_roots(
    path: &Path,
    assets_root: &Path,
    build_root: &Path,
    cooker_override: Option<&Path>,
) -> Option<PathBuf> {
    let raw_s = path.to_string_lossy();
    if !has_ttpf_ext_no_wildcards(&raw_s) {
        return None;
    }
    let abs_path = resolve_abs_path(path);
    if is_vanilla_base_ttpf_path(&abs_path, assets_root) {
        return None;
    }
    let meta = fs::metadata(&abs_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file_len = meta.len();
    if file_len < 32 {
        return None;
    }
    #[cfg(windows)]
    let mtime_100ns = meta.last_write_time();
    #[cfg(not(windows))]
    let mtime_100ns = 0u64;

    let mut f = File::open(&abs_path).ok()?;
    let sample_sha256 = compute_sample_sha256(&mut f, file_len).ok()?;
    let key = FastFileKey {
        path_lower: normalize_path_lower(&abs_path.to_string_lossy()),
        file_len,
        mtime_100ns,
        sample_sha256,
    };

    if let Some(hit) = mem_cache().read().get(&key).cloned() {
        match hit {
            CachedResolution::PassThrough => return None,
            CachedResolution::CachedV2(p) if p.is_file() => return Some(p),
            CachedResolution::CachedV2(_) => {}
        }
    }

    let marker = probe_ttpf_marker_loose_file(&mut f, file_len);
    match marker {
        Some(ETPF_PC_NATIVE_V2_MARKER) => {
            store_mem_cache(key, CachedResolution::PassThrough);
            return None;
        }
        Some(0x00) => {}
        _ => {
            store_mem_cache(key, CachedResolution::PassThrough);
            return None;
        }
    }

    let sha256 = sha256_open_file_hex(&mut f).ok()?;
    drop(f);

    let cache_dir = std::env::var("GTA6_MOD_TTPF_CACHE_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| assets_root.join(MOD_TTPF_CACHE_SUBDIR));
    let dst = cache_dir.join(format!("{sha256}.ttpf"));

    let sha_lock = lock_for_sha256(&sha256);
    let _sha_guard = sha_lock.lock();

    if dst.is_file() && is_valid_v2_cached_file(&dst) {
        MOD_TTPF_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
        store_mem_cache(key, CachedResolution::CachedV2(dst.clone()));
        log_once(
            &format!("hit:{sha256}"),
            &format!(
                "[MOD_TTPF] cache hit '{}' -> '{}' (sha256={}..)",
                abs_path.display(),
                dst.display(),
                &sha256[..12]
            ),
        );
        return Some(dst);
    }

    let cooker = cooker_override
        .map(Path::to_path_buf)
        .or_else(|| locate_rpf9_cooker(assets_root, build_root));
    let Some(cooker_exe) = cooker else {
        MOD_TTPF_COOK_ERRORS.fetch_add(1, Ordering::Relaxed);
        pc_log!(
            "ERROR: [MOD_TTPF] cache miss for '{}' (sha256={}..) and rpf9_cooker.exe not found (pre-cook via SnapLauncher or tools/rpf9_cooker.exe cook-mod-assets)",
            abs_path.display(),
            &sha256[..12]
        );
        return None;
    };

    if let Err(e) = fs::create_dir_all(&cache_dir) {
        MOD_TTPF_COOK_ERRORS.fetch_add(1, Ordering::Relaxed);
        pc_log!(
            "ERROR: [MOD_TTPF] failed creating cache dir '{}': {e}",
            cache_dir.display()
        );
        return None;
    }

    let t0 = Instant::now();
    pc_log!(
        "[MOD_TTPF] cache miss -> invoking offline cooker '{}' for '{}' ({} B, sha256={}..)",
        cooker_exe.display(),
        abs_path.display(),
        file_len,
        &sha256[..12]
    );
    let mut cmd = Command::new(&cooker_exe);
    cmd.arg("cook-ttpf-v2")
        .arg(&abs_path)
        .arg(&dst)
        .arg("--level")
        .arg("1")
        .arg("--threads")
        .arg("4");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    match cmd.output() {
        Ok(out) if out.status.success() && is_valid_v2_cached_file(&dst) => {
            let ms = t0.elapsed().as_millis();
            MOD_TTPF_CACHE_MISS_COOKS.fetch_add(1, Ordering::Relaxed);
            store_mem_cache(key, CachedResolution::CachedV2(dst.clone()));
            pc_log!(
                "[MOD_TTPF] cooked PC Native v2 cache entry '{}' in {} ms (sha256={}..)",
                dst.display(),
                ms,
                &sha256[..12]
            );
            Some(dst)
        }
        Ok(out) => {
            MOD_TTPF_COOK_ERRORS.fetch_add(1, Ordering::Relaxed);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            pc_log!(
                "ERROR: [MOD_TTPF] rpf9_cooker cook-ttpf-v2 failed for '{}' (code={:?}) stderr='{}' stdout='{}'",
                abs_path.display(),
                out.status.code(),
                stderr.trim(),
                stdout.trim()
            );
            None
        }
        Err(e) => {
            MOD_TTPF_COOK_ERRORS.fetch_add(1, Ordering::Relaxed);
            pc_log!(
                "ERROR: [MOD_TTPF] failed spawning '{}': {e}",
                cooker_exe.display()
            );
            None
        }
    }
}

/// Resolves a read-only open/stat of a non-vanilla Mod raw-Xbox (`0x00`) `.ttpf` to its
/// SHA-256-indexed PC Native v2 (`0x52 + G6T2 v2`) cache file under `assets/_mod_ttpf_v2_cache/`.
///
/// Returns `None` immediately when:
/// - 0 community mods are active (`!is_active()`),
/// - `path` is not a `.ttpf` or contains wildcards,
/// - `path` is a vanilla base-game `.ttpf` (`data/ttdb/`, `pack/core_*`, `pack/story*`, `pack/shared_*`),
/// - the file is already PC Native v2 (`0x52`), or not a valid `0x00` RDS5+ETPF archive.
pub fn resolve_mod_ttpf_for_read(path: &Path) -> Option<PathBuf> {
    if !is_active() {
        return None;
    }
    let raw_s = path.to_string_lossy();
    if !has_ttpf_ext_no_wildcards(&raw_s) {
        return None;
    }
    let assets_root = assets_dir();
    let build_root = build_dir();
    resolve_mod_ttpf_with_roots(path, &assets_root, &build_root, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn make_temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "snap_mod_ttpf_ut_{}_{}_{label}",
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_minimal_ttpf(path: &Path, marker: u8, payload_byte: u8) {
        let mut c0 = vec![0u8; 4096];
        c0[0..4].copy_from_slice(ETPF_MAGIC);
        c0[4..6].copy_from_slice(&0x027au16.to_le_bytes());
        c0[7] = marker;
        c0[8..12].copy_from_slice(&0u32.to_le_bytes());
        let mut c1 = vec![payload_byte; 4096];
        c1[0] = payload_byte ^ 0xFF;

        let cnt = 3u32;
        let uncomp_total = 8192u64;
        let c0_off = 256u64;
        let c1_off = c0_off + 4096;
        let end_off = c1_off + 4096;
        let q0 = (c0_off / 256) | (0u64 << 26) | (0u64 << 30);
        let q1 = (c1_off / 256) | (0u64 << 26) | (1u64 << 30);
        let q2 = (end_off / 256) | (2u64 << 30);

        let mut out = vec![0u8; end_off as usize];
        out[0..4].copy_from_slice(RDS5_MAGIC);
        out[4..8].copy_from_slice(&cnt.to_le_bytes());
        out[8..16].copy_from_slice(&uncomp_total.to_le_bytes());
        out[16..24].copy_from_slice(&q0.to_le_bytes());
        out[24..32].copy_from_slice(&q1.to_le_bytes());
        out[32..40].copy_from_slice(&q2.to_le_bytes());
        out[40..56].copy_from_slice(&c0[0..16]);
        out[c0_off as usize..c0_off as usize + 4096].copy_from_slice(&c0);
        out[c1_off as usize..end_off as usize].copy_from_slice(&c1);
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, out).unwrap();
    }

    #[test]
    fn test_vanilla_base_paths_strictly_excluded() {
        let assets = Path::new(r"D:\Snap\assets");
        assert!(is_vanilla_base_ttpf_path(
            Path::new(r"D:\Snap\assets\data\ttdb\common.ttpf"),
            assets
        ));
        assert!(is_vanilla_base_ttpf_path(
            Path::new(r"D:\Snap\assets\pack\core_world\tex.ttpf"),
            assets
        ));
        assert!(is_vanilla_base_ttpf_path(
            Path::new(r"D:\Snap\assets\pack\story000\story000.ttpf"),
            assets
        ));
        assert!(is_vanilla_base_ttpf_path(
            Path::new(r"D:\Snap\assets\pack\shared_peds\ped.ttpf"),
            assets
        ));
        assert!(is_vanilla_base_ttpf_path(
            Path::new(r"D:\Snap\assets\_mod_ttpf_v2_cache\abc.ttpf"),
            assets
        ));
        // Non-vanilla mod locations MUST NOT be excluded
        assert!(!is_vanilla_base_ttpf_path(
            Path::new(r"D:\Snap\Mods\PlanckianLilt\LocalExtensions\data\ws_base.ttpf"),
            assets
        ));
        assert!(!is_vanilla_base_ttpf_path(
            Path::new(r"D:\Snap\assets\mods\custom.ttpf"),
            assets
        ));
        assert!(!is_vanilla_base_ttpf_path(
            Path::new(r"C:\Users\u\AppData\Local\Temp\ws_fibre_v6.ttpf"),
            assets
        ));
    }

    #[test]
    fn test_cache_hit_and_content_change_invalidation() {
        let root = make_temp_dir("cache_hit");
        let assets = root.join("assets");
        let build = root.join("build");
        let cache_dir = assets.join(MOD_TTPF_CACHE_SUBDIR);
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&build).unwrap();

        let mod_ttpf = root.join("Mods").join("sample").join("dyn.ttpf");
        write_minimal_ttpf(&mod_ttpf, 0x00, 0x11);
        let mut f1 = File::open(&mod_ttpf).unwrap();
        let sha1 = sha256_open_file_hex(&mut f1).unwrap();
        let cached1 = cache_dir.join(format!("{sha1}.ttpf"));
        write_minimal_ttpf(&cached1, ETPF_PC_NATIVE_V2_MARKER, 0x22);

        // Pre-populated cache hit resolves directly without spawning any cooker
        let res1 = resolve_mod_ttpf_with_roots(&mod_ttpf, &assets, &build, None);
        assert_eq!(res1.as_deref(), Some(cached1.as_path()));

        // Already-v2 file passes through untouched (returns None)
        let already_v2 = root.join("Mods").join("sample").join("already_v2.ttpf");
        write_minimal_ttpf(&already_v2, ETPF_PC_NATIVE_V2_MARKER, 0x33);
        assert_eq!(
            resolve_mod_ttpf_with_roots(&already_v2, &assets, &build, None),
            None
        );

        // Overwrite mod_ttpf in-place with SAME file length (different payload byte) -> must invalidate MEM_CACHE!
        write_minimal_ttpf(&mod_ttpf, 0x00, 0x44);
        let mut f2 = File::open(&mod_ttpf).unwrap();
        let sha2 = sha256_open_file_hex(&mut f2).unwrap();
        assert_ne!(sha1, sha2);
        let cached2 = cache_dir.join(format!("{sha2}.ttpf"));
        write_minimal_ttpf(&cached2, ETPF_PC_NATIVE_V2_MARKER, 0x55);

        let res2 = resolve_mod_ttpf_with_roots(&mod_ttpf, &assets, &build, None);
        assert_eq!(res2.as_deref(), Some(cached2.as_path()));

        // Vanilla path under assets/data/ttdb/ NEVER redirects even if 0x00 and cache entry exists
        let vanilla = assets.join("data").join("ttdb").join("base.ttpf");
        write_minimal_ttpf(&vanilla, 0x00, 0x44);
        assert_eq!(
            resolve_mod_ttpf_with_roots(&vanilla, &assets, &build, None),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_inactive_gate_short_circuits() {
        let prev = is_active();
        set_active(false);
        assert_eq!(
            resolve_mod_ttpf_for_read(Path::new(r"C:\nonexistent\mod.ttpf")),
            None
        );
        set_active(prev);
    }
}
