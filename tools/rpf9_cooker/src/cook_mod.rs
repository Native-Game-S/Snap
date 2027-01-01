//! Universal offline community-mod asset cooker (`cook-mod-assets`).
//!
//! Format-driven (zero mod-specific hardcoding):
//! - Scans a mod directory recursively (skipping symlinks / NTFS reparse points).
//! - For every `.ttpf` (`RDS5 + ETPF`):
//!   - `ETPF[7] == 0x52`: already PC Native v2 (counted, untouched).
//!   - `ETPF[7] == 0x00`: untouched raw Xbox tiled pack -> computes source SHA-256 and cooks
//!     into `<cache_dir>/<sha256>.ttpf` via `cook_ttpf_v2::cook_ttpf_v2_file` (with mandatory
//!     pre-publish read-back verification and atomic publish). Source `.ttpf` files are NEVER
//!     modified in place so mod-internal SHA-256 integrity checks stay 100% intact.
//!   - `ETPF[7] == 0x50`: legacy v1 pack (counted as skipped with warning; cannot re-detile).
//! - For standalone uncompressed `RSC8` files (`.zdd`/`.zft`/`.zdr`/`.ztd`/`.ydd`/`.yft`/`.ydr`/`.ytd`):
//!   - Detects embedded Xbox tiled `grcTexture` objects (`cook_rsc::detect_grc_textures`).
//!   - When `--in-place-rsc` is set, detiles them offline via `cook_rsc::cook_rsc_segments_detected`,
//!     updates the `RSC8` graphics-segment word (`((gfx_len as u32) & !0xF) | (orig_gfx_word & 0xF)`),
//!     and atomically replaces the file via temp+rename.

use crate::bcpack;
use crate::cook_geom;
use crate::cook_rsc::{self, CookRscStats};
use crate::cook_ttpf_v2;
use crate::pc_v2_layout::{
    ETPF_LEGACY_V1_MARKER, ETPF_MAGIC, ETPF_PC_NATIVE_V2_MARKER, RDS5_MAGIC,
};
use crate::rpf9::{self, zlib_decompress_exact};
use crate::sha256::Sha256;
use crate::tfit2;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct CookModAssetsOptions {
    pub mod_dir: Option<PathBuf>,
    pub cache_dir: PathBuf,
    pub assets_dir: Option<PathBuf>,
    pub exe_path: Option<PathBuf>,
    pub mod_pack_dirs: Vec<PathBuf>,
    pub mod_rpf_dir: Option<PathBuf>,
    pub addon_pre_story000: Vec<String>,
    pub backup_dir: Option<PathBuf>,
    pub in_place_rsc: bool,
    pub zlib_level: i32,
    pub threads: usize,
}

#[derive(Debug, Default, Clone)]
pub struct CookModAssetsSummary {
    pub ttpf_total: usize,
    pub ttpf_cooked_v2: usize,
    pub ttpf_cache_hit: usize,
    pub ttpf_already_v2: usize,
    pub ttpf_legacy_v1_skipped: usize,
    pub ttpf_failed: usize,
    pub rsc_scanned: usize,
    pub rsc_with_xbox_textures: usize,
    pub rsc_cooked: usize,
    pub rsc_textures_cooked: u64,
    pub rsc_failed: usize,
    pub addon_packs_cooked: usize,
    pub root_rpfs_cooked: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RestoreVanillaSummary {
    pub restored_files: usize,
    pub removed_packs: usize,
}

impl CookModAssetsSummary {
    /// Emits a stable single-line machine-readable summary for `SnapLauncher` parsing.
    pub fn format_summary_line(&self) -> String {
        format!(
            "MOD_COOK_SUMMARY ttpf_total={} ttpf_cooked_v2={} ttpf_cache_hit={} ttpf_already_v2={} ttpf_legacy_v1_skipped={} ttpf_failed={} rsc_scanned={} rsc_with_xbox_textures={} rsc_cooked={} rsc_textures_cooked={} rsc_failed={} warnings={} addon_packs_cooked={} root_rpfs_cooked={}",
            self.ttpf_total,
            self.ttpf_cooked_v2,
            self.ttpf_cache_hit,
            self.ttpf_already_v2,
            self.ttpf_legacy_v1_skipped,
            self.ttpf_failed,
            self.rsc_scanned,
            self.rsc_with_xbox_textures,
            self.rsc_cooked,
            self.rsc_textures_cooked,
            self.rsc_failed,
            self.warnings.len(),
            self.addon_packs_cooked,
            self.root_rpfs_cooked,
        )
    }
}

pub fn joaat_lower(s: &str) -> u32 {
    let mut h: u32 = 0;
    for b in s.bytes() {
        let lb = b.to_ascii_lowercase() as u32;
        h = h.wrapping_add(lb);
        h = h.wrapping_add(h.wrapping_shl(10));
        h ^= h.wrapping_shr(6);
    }
    h = h.wrapping_add(h.wrapping_shl(3));
    h ^= h.wrapping_shr(11);
    h = h.wrapping_add(h.wrapping_shl(15));
    h
}

fn is_safe_addon_pack_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.len() >= 2
        && n.len() <= 64
        && !n.starts_with("core_")
        && !n.starts_with("story")
        && !n.starts_with("shared_")
        && !matches!(
            n.as_str(),
            "packroot" | "platform" | "common" | "update" | "memory"
        )
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Auto-detects whether an Add-on Pack provides ItemDB catalogs that must pre-boot before
/// `story000` (`data/itemdatabase/` or `changesets/*catalog*`).
pub fn detect_pre_story000_catalog(pack_dir: &Path) -> bool {
    if pack_dir.join("data").join("itemdatabase").is_dir() {
        return true;
    }
    let cs_dir = pack_dir.join("changesets");
    if let Ok(entries) = fs::read_dir(&cs_dir) {
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_ascii_lowercase();
            if name.contains("catalog") {
                return true;
            }
        }
    }
    false
}

fn backup_vanilla_file_once(
    assets_dir: &Path,
    backup_dir: &Path,
    rel_posix: &str,
    backed_up_rel: &mut BTreeSet<String>,
) -> Result<()> {
    let src = assets_dir.join(rel_posix.replace('/', std::path::MAIN_SEPARATOR_STR));
    if !src.is_file() {
        return Ok(());
    }
    let dst = backup_dir.join(rel_posix.replace('/', std::path::MAIN_SEPARATOR_STR));
    if !dst.is_file() {
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)?;
        }
        let tmp = dst.with_extension("bak.tmp");
        fs::copy(&src, &tmp).with_context(|| {
            format!("backing up {} -> {}", src.display(), tmp.display())
        })?;
        fs::rename(&tmp, &dst)?;
        println!("  [VANILLA_BACKUP] saved {}", rel_posix);
    }
    backed_up_rel.insert(rel_posix.to_owned());
    Ok(())
}

fn update_backup_manifest(backup_dir: &Path, new_rels: &BTreeSet<String>) -> Result<()> {
    if new_rels.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(backup_dir)?;
    let manifest_path = backup_dir.join("manifest.tsv");
    let mut merged: BTreeSet<String> = BTreeSet::new();
    if let Ok(existing) = fs::read_to_string(&manifest_path) {
        for line in existing.lines() {
            let t = line.trim();
            if !t.is_empty() && !t.starts_with('#') {
                merged.insert(t.replace('\\', "/"));
            }
        }
    }
    for r in new_rels {
        merged.insert(r.replace('\\', "/"));
    }
    let tmp = backup_dir.join("manifest.tsv.tmp");
    {
        let mut f = File::create(&tmp)?;
        writeln!(f, "# snap Vanilla Assets Backup Manifest (relative to assets/)")?;
        for r in &merged {
            writeln!(f, "{r}")?;
        }
        f.sync_all()?;
    }
    if manifest_path.exists() {
        let _ = fs::remove_file(&manifest_path);
    }
    fs::rename(&tmp, &manifest_path)?;
    Ok(())
}

fn merge_addon_packs_tsv(
    assets_dir: &Path,
    new_packs: &BTreeMap<String, (bool, String)>,
) -> Result<()> {
    if new_packs.is_empty() {
        return Ok(());
    }
    let path = assets_dir.join("pc_addon_packs.tsv");
    let mut merged: BTreeMap<String, (u32, bool, String)> = BTreeMap::new();
    if let Ok(existing) = fs::read_to_string(&path) {
        for line in existing.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with("pack_name\t") {
                continue;
            }
            let cols: Vec<&str> = t.split('\t').collect();
            if cols.is_empty() {
                continue;
            }
            let name = cols[0].trim().to_ascii_lowercase();
            if !is_safe_addon_pack_name(&name) {
                continue;
            }
            let hash = joaat_lower(&name);
            let pre = cols
                .get(2)
                .map(|s| matches!(s.trim(), "1" | "true" | "TRUE"))
                .unwrap_or(false);
            let tag = cols.get(3).map(|s| s.trim().to_owned()).unwrap_or_default();
            merged.insert(name, (hash, pre, tag));
        }
    }
    for (name, (pre, tag)) in new_packs {
        let lower = name.to_ascii_lowercase();
        if is_safe_addon_pack_name(&lower) {
            merged.insert(lower.clone(), (joaat_lower(&lower), *pre, tag.clone()));
        }
    }
    let tmp = assets_dir.join("pc_addon_packs.tsv.tmp");
    {
        let mut f = File::create(&tmp)?;
        writeln!(f, "# snap PC Generic Add-on Pack Manifest")?;
        writeln!(f, "pack_name\tpack_hash_hex\tpre_story000_catalog\tsource_tag")?;
        for (name, (hash, pre, tag)) in &merged {
            writeln!(
                f,
                "{name}\t{hash:#010x}\t{}\t{tag}",
                if *pre { 1 } else { 0 }
            )?;
        }
        f.sync_all()?;
    }
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn resolve_tfit_exe(opts: &CookModAssetsOptions, assets_dir: &Path) -> Result<PathBuf> {
    if let Some(p) = opts.exe_path.as_ref() {
        if p.is_file() {
            return Ok(p.clone());
        }
    }
    let mut cands = vec![
        assets_dir.join("snap.exe"),
        assets_dir.join("game_scarlett_master.exe"),
        assets_dir.join("game_scarlett_master.exe.bak"),
    ];
    if let Some(parent) = assets_dir.parent() {
        cands.push(parent.join("build").join("snap.exe"));
        cands.push(parent.join("snap.exe"));
    }
    for cand in cands {
        if cand.is_file() {
            return Ok(cand);
        }
    }
    anyhow::bail!(
        "Add-on Pack / RPF9 cooking requires --exe (or snap.exe / game_scarlett_master.exe inside {})",
        assets_dir.display()
    );
}

fn scan_single_mod_root_for_addons_and_rpfs(
    root: &Path,
    pack_dirs: &mut Vec<PathBuf>,
    rpf_override_dirs: &mut Vec<PathBuf>,
) {
    let auto_pack_root = root.join("pack");
    if auto_pack_root.is_dir() && !is_reparse_or_symlink(&auto_pack_root) {
        if let Ok(entries) = fs::read_dir(&auto_pack_root) {
            let mut sub: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            sub.sort();
            for p in sub {
                if p.is_dir() && !is_reparse_or_symlink(&p) {
                    if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                        if is_safe_addon_pack_name(name) && !pack_dirs.contains(&p) {
                            pack_dirs.push(p);
                        }
                    }
                }
            }
        }
    }
    for cand in [root.join("rpf"), root.join("mods").join("rpf")] {
        if cand.is_dir() && !is_reparse_or_symlink(&cand) && !rpf_override_dirs.contains(&cand) {
            rpf_override_dirs.push(cand);
        }
    }
}

fn atomic_replace_file(tmp_src: &Path, dst: &Path) -> Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    if dst.exists() {
        fs::remove_file(dst).with_context(|| format!("removing old {}", dst.display()))?;
    }
    fs::rename(tmp_src, dst).with_context(|| {
        format!("publishing {} -> {}", tmp_src.display(), dst.display())
    })?;
    Ok(())
}

fn cook_addon_pack_dir_recursive(
    src_root: &Path,
    src_cur: &Path,
    dst_root: &Path,
    tfit: &tfit2::Tfit2Context,
    bc_tables: &bcpack::Tables,
    zlib_level: i32,
    threads: usize,
) -> Result<(usize, usize)> {
    let mut rpfs_cooked = 0usize;
    let mut ttpfs_cooked = 0usize;
    if is_reparse_or_symlink(src_cur) {
        return Ok((0, 0));
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(src_cur)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    entries.sort();
    for p in entries {
        if is_reparse_or_symlink(&p) {
            continue;
        }
        let rel = p.strip_prefix(src_root)?;
        let dst = dst_root.join(rel);
        if p.is_dir() {
            fs::create_dir_all(&dst)?;
            let (r, t) = cook_addon_pack_dir_recursive(
                src_root,
                &p,
                dst_root,
                tfit,
                bc_tables,
                zlib_level,
                threads,
            )?;
            rpfs_cooked += r;
            ttpfs_cooked += t;
        } else if p.is_file() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "ttpf" {
                match probe_ttpf_marker_loose(&p)? {
                    Some(ETPF_PC_NATIVE_V2_MARKER) => {
                        fs::copy(&p, &dst)?;
                    }
                    Some(0x00) => {
                        cook_ttpf_v2::cook_ttpf_v2_file(&p, &dst, bc_tables, zlib_level, threads)?;
                        ttpfs_cooked += 1;
                    }
                    other => {
                        anyhow::bail!(
                            "unsupported .ttpf marker ({other:?}) in add-on pack file {}",
                            p.display()
                        );
                    }
                }
            } else if ext == "rpf" {
                rpf9::cook_top_level_rpf_fused(&p, &dst, None, tfit, zlib_level, threads, false)?;
                rpfs_cooked += 1;
            } else {
                fs::copy(&p, &dst)?;
            }
        }
    }
    Ok((rpfs_cooked, ttpfs_cooked))
}

/// Restores original PC-cooked vanilla files from `_vanilla_backup/` and removes imported
/// Add-on Packs recorded in `assets/pc_addon_packs.tsv`.
pub fn restore_vanilla_assets(
    assets_dir: &Path,
    backup_dir_opt: Option<&Path>,
) -> Result<RestoreVanillaSummary> {
    let backup_dir = backup_dir_opt
        .map(Path::to_path_buf)
        .unwrap_or_else(|| assets_dir.join("_vanilla_backup"));
    let mut summary = RestoreVanillaSummary::default();

    // 1. Remove imported Add-on Packs listed in `assets/pc_addon_packs.tsv`
    let addon_tsv_path = assets_dir.join("pc_addon_packs.tsv");
    if let Ok(tsv) = fs::read_to_string(&addon_tsv_path) {
        for line in tsv.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with("pack_name\t") {
                continue;
            }
            if let Some(name_raw) = t.split('\t').next() {
                let name = name_raw.trim().to_ascii_lowercase();
                if is_safe_addon_pack_name(&name) {
                    let pack_path = assets_dir.join("pack").join(&name);
                    if pack_path.is_dir() && !is_reparse_or_symlink(&pack_path) {
                        fs::remove_dir_all(&pack_path).with_context(|| {
                            format!("removing add-on pack {}", pack_path.display())
                        })?;
                        summary.removed_packs += 1;
                        println!("  [RESTORE] removed add-on pack pack/{name}");
                    }
                }
            }
        }
        let _ = fs::remove_file(&addon_tsv_path);
    }

    // 2. Restore backed-up vanilla files recorded in `_vanilla_backup/manifest.tsv`
    let manifest_path = backup_dir.join("manifest.tsv");
    if manifest_path.is_file() {
        let text = fs::read_to_string(&manifest_path)?;
        for line in text.lines() {
            let rel = line.trim().replace('\\', "/");
            if rel.is_empty() || rel.starts_with('#') || rel.contains("..") || rel.starts_with('/') {
                continue;
            }
            let rel_os = rel.replace('/', std::path::MAIN_SEPARATOR_STR);
            let bak_src = backup_dir.join(&rel_os);
            let dst = assets_dir.join(&rel_os);
            if bak_src.is_file() {
                if let Some(p) = dst.parent() {
                    fs::create_dir_all(p)?;
                }
                let tmp = dst.with_extension("restore.tmp");
                fs::copy(&bak_src, &tmp)?;
                atomic_replace_file(&tmp, &dst)?;
                summary.restored_files += 1;
                println!("  [RESTORE] restored {rel}");
            }
        }
        let _ = fs::remove_dir_all(&backup_dir);
    }
    Ok(summary)
}

fn is_reparse_or_symlink(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn is_standalone_rsc_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| {
            e.eq_ignore_ascii_case("zdd")
                || e.eq_ignore_ascii_case("zft")
                || e.eq_ignore_ascii_case("zdr")
                || e.eq_ignore_ascii_case("ztd")
                || e.eq_ignore_ascii_case("ydd")
                || e.eq_ignore_ascii_case("yft")
                || e.eq_ignore_ascii_case("ydr")
                || e.eq_ignore_ascii_case("ytd")
        })
}

fn walk_mod_dir(
    dir: &Path,
    ttpfs: &mut Vec<PathBuf>,
    rscs: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    if is_reparse_or_symlink(dir) {
        warnings.push(format!("skipped reparse/symlink directory: {}", dir.display()));
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading mod directory {}", dir.display()))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    entries.sort();

    for path in entries {
        if is_reparse_or_symlink(&path) {
            warnings.push(format!("skipped reparse/symlink entry: {}", path.display()));
            continue;
        }
        if path.is_dir() {
            walk_mod_dir(&path, ttpfs, rscs, warnings)?;
            continue;
        }
        if !path.is_file() {
            continue;
        }
        if let Some(fname) = path.file_name().and_then(|s| s.to_str()) {
            if fname.eq_ignore_ascii_case("vise-mnk.asi") {
                warnings.push(format!(
                    "advisory: '{}' overlaps with Snap native KBM; disable or rename it if mouse/keyboard double-input occurs",
                    path.display()
                ));
            } else if fname.eq_ignore_ascii_case("WardrobeStudioArchives.dll") {
                warnings.push(format!(
                    "advisory: '{}' hijacks base-game RPF9 opens and breaks Snap PC RPF9 signature verification; Snap will skip loading it",
                    path.display()
                ));
            }
        }
        if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ttpf"))
        {
            ttpfs.push(path);
        } else if is_standalone_rsc_ext(&path) {
            rscs.push(path);
        }
    }
    Ok(())
}

/// Probes the `ETPF[7]` marker byte from an RDS5+ETPF `.ttpf` file by decompressing chunk 0
/// (supports both standard files with a 16B ETPF trailer and custom mod packs without a trailer).
pub fn probe_ttpf_marker_loose(path: &Path) -> Result<Option<u8>> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let file_len = f.metadata()?.len();
    if file_len < 32 {
        return Ok(None);
    }
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != RDS5_MAGIC {
        return Ok(None);
    }
    let cnt = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    let uncomp_total = u64::from_le_bytes(hdr[8..16].try_into()?) & ((1u64 << 40) - 1);
    if cnt < 2 || uncomp_total == 0 {
        return Ok(None);
    }
    let idx_area_bytes = 16u64
        .checked_add((cnt as u64).checked_mul(8).context("idx overflow")?)
        .context("idx_area overflow")?;
    if idx_area_bytes > file_len {
        return Ok(None);
    }
    let mut idx01 = [0u8; 16];
    f.read_exact(&mut idx01)?;
    let q0 = u64::from_le_bytes(idx01[0..8].try_into()?);
    let q1 = u64::from_le_bytes(idx01[8..16].try_into()?);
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
        return Ok(None);
    }
    let comp_span = (next_off - file_off) as usize;
    if pad > comp_span {
        return Ok(None);
    }
    let comp_exact = comp_span - pad;
    let uncomp_len = (u1 - u0) as usize;
    if uncomp_len < 16 || uncomp_len > 64 * 1024 * 1024 {
        return Ok(None);
    }
    let mut raw0 = vec![0u8; comp_exact];
    f.seek(SeekFrom::Start(file_off))?;
    f.read_exact(&mut raw0)?;
    let etpf_hdr = match codec4 {
        0 => {
            if raw0.len() < 16 {
                return Ok(None);
            }
            raw0
        }
        8 => zlib_decompress_exact(&raw0, uncomp_len)?,
        _ => return Ok(None),
    };
    if etpf_hdr.len() >= 16 && &etpf_hdr[0..4] == ETPF_MAGIC {
        Ok(Some(etpf_hdr[7]))
    } else {
        Ok(None)
    }
}

pub fn sha256_file_hex_and_len(path: &Path) -> Result<(String, u64)> {
    let mut f = File::open(path).with_context(|| format!("hashing {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((hex, total))
}

fn update_cache_index_tsv(
    cache_dir: &Path,
    new_rows: &BTreeMap<String, (u64, u64, String)>,
) -> Result<()> {
    if new_rows.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(cache_dir)?;
    let idx_path = cache_dir.join("index.tsv");
    let mut merged: BTreeMap<String, (u64, u64, String)> = BTreeMap::new();
    if let Ok(existing) = fs::read_to_string(&idx_path) {
        for line in existing.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("sha256\t") {
                continue;
            }
            let parts: Vec<&str> = trimmed.split('\t').collect();
            if parts.len() >= 4 && parts[0].len() == 64 {
                if let (Ok(sb), Ok(db)) = (parts[1].parse::<u64>(), parts[2].parse::<u64>()) {
                    merged.insert(parts[0].to_owned(), (sb, db, parts[3].to_owned()));
                }
            }
        }
    }
    for (k, v) in new_rows {
        merged.insert(k.clone(), v.clone());
    }
    let tmp_path = cache_dir.join("index.tsv.tmp");
    {
        let mut f = File::create(&tmp_path)?;
        writeln!(f, "sha256\tsrc_bytes\tdst_bytes\trel_path")?;
        for (sha, (sb, db, rel)) in &merged {
            writeln!(f, "{sha}\t{sb}\t{db}\t{rel}")?;
        }
        f.sync_all()?;
    }
    if idx_path.exists() {
        let _ = fs::remove_file(&idx_path);
    }
    fs::rename(&tmp_path, &idx_path)?;
    Ok(())
}

/// Inspects a standalone uncompressed `RSC8` file and optionally cooks embedded Xbox tiled
/// textures in place (atomically via temp+rename).
///
/// Returns `(is_uncompressed_rsc8, xbox_textures_detected, textures_cooked)`.
pub fn inspect_or_cook_standalone_rsc8(path: &Path, in_place: bool) -> Result<(bool, usize, u64)> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() < 16 || &bytes[0..4] != b"RSC8" {
        return Ok((false, 0, 0));
    }
    let ver_u32 = u32::from_le_bytes(bytes[4..8].try_into()?);
    let sys_word = u32::from_le_bytes(bytes[8..12].try_into()?);
    let gfx_word = u32::from_le_bytes(bytes[12..16].try_into()?);
    let sys_len = (sys_word & !0xFu32) as usize;
    let gfx_len = (gfx_word & !0xFu32) as usize;
    let Some(expected_total) = 16usize
        .checked_add(sys_len)
        .and_then(|v| v.checked_add(gfx_len))
    else {
        return Ok((false, 0, 0));
    };
    if expected_total != bytes.len() {
        // Compressed or non-flat RSC8 container; leave untouched.
        return Ok((false, 0, 0));
    }

    let rsc_ver = ver_u32 & 0xFF;
    let mut sys_seg = bytes[16..16 + sys_len].to_vec();
    let mut gfx_seg = bytes[16 + sys_len..expected_total].to_vec();
    let detected = cook_rsc::detect_grc_textures(&sys_seg, gfx_seg.len());
    let det_count = detected.len();
    if det_count == 0 || !in_place {
        return Ok((true, det_count, 0));
    }

    let mut stats = CookRscStats::default();
    let modified = cook_rsc::cook_rsc_segments_detected(
        rsc_ver,
        detected,
        &mut sys_seg,
        &mut gfx_seg,
        &mut stats,
    );
    if !modified || stats.textures_cooked == 0 {
        return Ok((true, det_count, 0));
    }

    let new_gfx_word = ((gfx_seg.len() as u32) & !0xFu32) | (gfx_word & 0xFu32);
    let mut out = Vec::with_capacity(16 + sys_seg.len() + gfx_seg.len());
    out.extend_from_slice(b"RSC8");
    out.extend_from_slice(&ver_u32.to_le_bytes());
    out.extend_from_slice(&sys_word.to_le_bytes());
    out.extend_from_slice(&new_gfx_word.to_le_bytes());
    out.extend_from_slice(&sys_seg);
    out.extend_from_slice(&gfx_seg);

    let tmp_path = PathBuf::from(format!("{}.pc_rsc_tmp", path.display()));
    {
        let mut f = File::create(&tmp_path)
            .with_context(|| format!("creating temp {}", tmp_path.display()))?;
        f.write_all(&out)?;
        f.sync_all()?;
    }
    let bak_path = PathBuf::from(format!("{}.pc_rsc_bak", path.display()));
    if bak_path.exists() {
        let _ = fs::remove_file(&bak_path);
    }
    fs::rename(path, &bak_path)?;
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::rename(&bak_path, path);
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("publishing cooked RSC8 {}", path.display()));
    }
    let _ = fs::remove_file(&bak_path);
    Ok((true, det_count, stats.textures_cooked))
}

pub fn cook_mod_assets(
    opts: &CookModAssetsOptions,
    bc_tables: &bcpack::Tables,
) -> Result<CookModAssetsSummary> {
    let mut summary = CookModAssetsSummary::default();

    // 1. Loose Mod `.ttpf` SHA-256 PC Native v2 cache + standalone `RSC8` detiling (when `mod_dir` is given)
    if let Some(mod_dir) = opts.mod_dir.as_deref() {
        anyhow::ensure!(
            mod_dir.is_dir(),
            "mod directory does not exist: {}",
            mod_dir.display()
        );
        fs::create_dir_all(&opts.cache_dir)
            .with_context(|| format!("creating cache dir {}", opts.cache_dir.display()))?;

        let mut ttpfs = Vec::new();
        let mut rscs = Vec::new();
        walk_mod_dir(mod_dir, &mut ttpfs, &mut rscs, &mut summary.warnings)?;

        let mut index_updates: BTreeMap<String, (u64, u64, String)> = BTreeMap::new();
        for src in &ttpfs {
            summary.ttpf_total += 1;
            let rel = src
                .strip_prefix(mod_dir)
                .unwrap_or(src)
                .to_string_lossy()
                .replace('\\', "/");
            match probe_ttpf_marker_loose(src) {
                Ok(Some(ETPF_PC_NATIVE_V2_MARKER)) => {
                    summary.ttpf_already_v2 += 1;
                    println!("  [TTPF_V2] already PC v2: {rel}");
                }
                Ok(Some(ETPF_LEGACY_V1_MARKER)) => {
                    summary.ttpf_legacy_v1_skipped += 1;
                    let msg = format!("skipped legacy 0x50 .ttpf (cannot re-detile): {rel}");
                    println!("  [WARN] {msg}");
                    summary.warnings.push(msg);
                }
                Ok(Some(0x00)) => {
                    let (sha256, src_bytes) = match sha256_file_hex_and_len(src) {
                        Ok(v) => v,
                        Err(e) => {
                            summary.ttpf_failed += 1;
                            println!("  [FAIL] hashing {rel}: {e}");
                            continue;
                        }
                    };
                    let dst = opts.cache_dir.join(format!("{sha256}.ttpf"));
                    if dst.is_file() && cook_ttpf_v2::is_valid_cooked_ttpf_v2_header(&dst) {
                        let dst_bytes = fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
                        summary.ttpf_cache_hit += 1;
                        index_updates.insert(sha256.clone(), (src_bytes, dst_bytes, rel.clone()));
                        println!(
                            "  [CACHE_HIT] {rel} -> {}..ttpf ({dst_bytes} B)",
                            &sha256[..12]
                        );
                        continue;
                    }
                    match cook_ttpf_v2::cook_ttpf_v2_file(
                        src,
                        &dst,
                        bc_tables,
                        opts.zlib_level,
                        opts.threads,
                    ) {
                        Ok(st) => {
                            summary.ttpf_cooked_v2 += 1;
                            index_updates
                                .insert(sha256.clone(), (src_bytes, st.bytes_out, rel.clone()));
                            println!(
                                "  [COOKED_V2] {rel} -> {}..ttpf (tex={}, {} B -> {} B)",
                                &sha256[..12],
                                st.textures_total,
                                st.bytes_in,
                                st.bytes_out
                            );
                        }
                        Err(e) => {
                            summary.ttpf_failed += 1;
                            println!("  [FAIL] cooking {rel}: {e}");
                        }
                    }
                }
                Ok(other) => {
                    summary.ttpf_failed += 1;
                    println!("  [FAIL] unsupported/non-ETPF .ttpf {rel} (marker={other:?})");
                }
                Err(e) => {
                    summary.ttpf_failed += 1;
                    println!("  [FAIL] probing {rel}: {e}");
                }
            }
        }

        if let Err(e) = update_cache_index_tsv(&opts.cache_dir, &index_updates) {
            summary
                .warnings
                .push(format!("failed updating index.tsv: {e}"));
        }

        for rsc_path in &rscs {
            let rel = rsc_path
                .strip_prefix(mod_dir)
                .unwrap_or(rsc_path)
                .to_string_lossy()
                .replace('\\', "/");
            match inspect_or_cook_standalone_rsc8(rsc_path, opts.in_place_rsc) {
                Ok((false, _, _)) => {}
                Ok((true, det, cooked)) => {
                    summary.rsc_scanned += 1;
                    if det > 0 {
                        summary.rsc_with_xbox_textures += 1;
                        if cooked > 0 {
                            summary.rsc_cooked += 1;
                            summary.rsc_textures_cooked += cooked;
                            println!(
                                "  [RSC8_COOKED] {rel}: detiled {cooked}/{det} embedded Xbox texture(s)"
                            );
                        } else if !opts.in_place_rsc {
                            println!(
                                "  [RSC8_DETECTED] {rel}: {det} embedded Xbox texture(s) (pass --in-place-rsc to cook)"
                            );
                        }
                    }
                }
                Err(e) => {
                    summary.rsc_failed += 1;
                    println!("  [FAIL] RSC8 {rel}: {e}");
                }
            }
        }
    }

    // 2. Generic Add-on Pack (`pack/<addon>/`) & modified root RPF9 (`data.rpf`/`common.rpf`/`script.rpf`)
    //    offline PC cooking with automatic `_vanilla_backup/` protection & signature rebuild.
    if let Some(assets_dir) = opts.assets_dir.as_deref() {
        let mut pack_dirs: Vec<PathBuf> = opts.mod_pack_dirs.clone();
        let mut rpf_override_dirs: Vec<PathBuf> = Vec::new();
        if let Some(d) = opts.mod_rpf_dir.as_ref() {
            rpf_override_dirs.push(d.clone());
        }
        if let Some(mod_dir) = opts.mod_dir.as_deref() {
            scan_single_mod_root_for_addons_and_rpfs(mod_dir, &mut pack_dirs, &mut rpf_override_dirs);
            // Also scan one level down (`Mods/<ModName>/pack/<addon>` and `Mods/<ModName>/rpf`)
            // so "Convert All Mods" on the top-level `Mods/` folder discovers every installed mod.
            if let Ok(entries) = fs::read_dir(mod_dir) {
                let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                children.sort();
                for child in children {
                    if !child.is_dir() || is_reparse_or_symlink(&child) {
                        continue;
                    }
                    let Some(name) = child.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if name.starts_with('_')
                        || name.eq_ignore_ascii_case("pack")
                        || name.eq_ignore_ascii_case("rpf")
                    {
                        continue;
                    }
                    scan_single_mod_root_for_addons_and_rpfs(
                        &child,
                        &mut pack_dirs,
                        &mut rpf_override_dirs,
                    );
                }
            }
        }

        let mut root_rpf_overrides: BTreeMap<String, PathBuf> = BTreeMap::new();
        for dir in &rpf_override_dirs {
            if let Ok(entries) = fs::read_dir(dir) {
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.is_file()
                        && !is_reparse_or_symlink(&p)
                        && p.extension()
                            .and_then(|s| s.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("rpf"))
                    {
                        if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                            root_rpf_overrides.insert(fname.to_ascii_lowercase(), p);
                        }
                    }
                }
            }
        }

        if !pack_dirs.is_empty() || !root_rpf_overrides.is_empty() {
            let exe_path = resolve_tfit_exe(opts, assets_dir)?;
            let tfit = tfit2::Tfit2Context::load_from_exe(&exe_path)?;
            let backup_dir = opts
                .backup_dir
                .clone()
                .unwrap_or_else(|| assets_dir.join("_vanilla_backup"));
            let mut backed_up_rels = BTreeSet::new();
            let explicit_pre: BTreeSet<String> = opts
                .addon_pre_story000
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .collect();

            // Always back up signature manifests before updating them
            backup_vanilla_file_once(
                assets_dir,
                &backup_dir,
                "pc_rpf9_signatures.tsv",
                &mut backed_up_rels,
            )?;
            backup_vanilla_file_once(
                assets_dir,
                &backup_dir,
                "pc_rt_geom_signatures.tsv",
                &mut backed_up_rels,
            )?;

            let source_tag = opts
                .mod_dir
                .as_deref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("addon_mod")
                .to_owned();

            // 2a. Cook each Add-on Pack into `<assets_dir>/pack/<pack_name>/`
            let mut new_addon_manifest: BTreeMap<String, (bool, String)> = BTreeMap::new();
            for pack_src in &pack_dirs {
                let pack_name = pack_src
                    .file_name()
                    .and_then(|s| s.to_str())
                    .context("invalid add-on pack dir name")?
                    .to_ascii_lowercase();
                anyhow::ensure!(
                    is_safe_addon_pack_name(&pack_name),
                    "refusing unsafe/vanilla pack name '{pack_name}'"
                );
                let dst_pack = assets_dir.join("pack").join(&pack_name);
                let stage_pack = assets_dir.join("pack").join(format!(".{pack_name}.cook_tmp"));
                if stage_pack.exists() {
                    let _ = fs::remove_dir_all(&stage_pack);
                }
                fs::create_dir_all(&stage_pack)?;
                let (r_cnt, t_cnt) = cook_addon_pack_dir_recursive(
                    pack_src,
                    pack_src,
                    &stage_pack,
                    &tfit,
                    bc_tables,
                    opts.zlib_level,
                    opts.threads,
                )?;
                if dst_pack.exists() {
                    fs::remove_dir_all(&dst_pack)?;
                }
                fs::rename(&stage_pack, &dst_pack)?;
                let pre_story =
                    explicit_pre.contains(&pack_name) || detect_pre_story000_catalog(&dst_pack);
                new_addon_manifest.insert(pack_name.clone(), (pre_story, source_tag.clone()));
                summary.addon_packs_cooked += 1;
                println!(
                    "  [ADDON_PACK_COOKED] pack/{pack_name} (rpfs={r_cnt}, ttpfs_v2={t_cnt}, pre_story000={pre_story})"
                );
            }

            // 2b. Cook modified root RPF9 overrides (`data.rpf` + `data.g6rg` + icons + UI prefabs; `common.rpf`/`script.rpf`)
            let tmp_work = assets_dir.join(".mod_rpf_cook_tmp");
            if tmp_work.exists() {
                let _ = fs::remove_dir_all(&tmp_work);
            }
            if !root_rpf_overrides.is_empty() {
                fs::create_dir_all(&tmp_work)?;
            }
            let mut geom_manifest_dirty = false;
            for (rpf_name, src_rpf) in &root_rpf_overrides {
                backup_vanilla_file_once(assets_dir, &backup_dir, rpf_name, &mut backed_up_rels)?;
                if rpf_name == "data.rpf" {
                    backup_vanilla_file_once(
                        assets_dir,
                        &backup_dir,
                        "pc_rt_geom/data.g6rg",
                        &mut backed_up_rels,
                    )?;
                    let step1 = tmp_work.join("data_step1.rpf");
                    let step2 = tmp_work.join("data_step2.rpf");
                    let step3 = tmp_work.join("data_final.rpf");
                    let g6rg_tmp = tmp_work.join("data.g6rg.tmp");
                    let geom_target = rpf9::FusedGeomTarget {
                        dst_g6rg: &g6rg_tmp,
                        top_key: "data.rpf".to_owned(),
                        config: rpf9::FusedGeomConfig {
                            codec: crate::cook_geom::GeomCodec::parse("zlib", opts.zlib_level)?,
                            include_swapped_ib: true,
                        },
                    };
                    rpf9::cook_top_level_rpf_fused(
                        src_rpf,
                        &step1,
                        Some(geom_target),
                        &tfit,
                        opts.zlib_level,
                        opts.threads,
                        false,
                    )?;
                    // `cook_top_level_rpf_fused` already fuses `input_icons` v2 and
                    // `pc_ui_prefabs` in-pass for `data.rpf`; verify directly and only run
                    // standalone passes if an override left either uncooked.
                    let mut final_data = step1;
                    if rpf9::verify_input_icons_in_rpf(&final_data).is_err() {
                        rpf9::cook_input_icons_in_rpf(&final_data, &step2, 3)?;
                        rpf9::verify_input_icons_in_rpf(&step2)?;
                        let _ = fs::remove_file(&final_data);
                        final_data = step2;
                    }
                    if rpf9::verify_pc_ui_prefabs_in_rpf(&final_data, Some(&exe_path)).is_err() {
                        rpf9::cook_pc_ui_prefabs_in_rpf(&final_data, &step3, &exe_path, 3)?;
                        rpf9::verify_pc_ui_prefabs_in_rpf(&step3, Some(&exe_path))?;
                        let _ = fs::remove_file(&final_data);
                        final_data = step3;
                    }

                    atomic_replace_file(&final_data, &assets_dir.join("data.rpf"))?;
                    atomic_replace_file(
                        &g6rg_tmp,
                        &assets_dir.join("pc_rt_geom").join("data.g6rg"),
                    )?;
                    geom_manifest_dirty = true;
                    summary.root_rpfs_cooked += 1;
                    println!(
                        "  [ROOT_RPF_COOKED] data.rpf (+ data.g6rg + input_icons v2 + pc_ui_prefabs verified)"
                    );
                } else {
                    let out_tmp = tmp_work.join(format!("{rpf_name}.tmp"));
                    rpf9::cook_top_level_rpf_fused(
                        src_rpf,
                        &out_tmp,
                        None,
                        &tfit,
                        opts.zlib_level,
                        opts.threads,
                        false,
                    )?;
                    let dlclist_rewrites = rpf9::cook_dlclist_paths_in_rpf_in_place(
                        &out_tmp,
                        Some(&tfit),
                        opts.zlib_level,
                    )?;
                    atomic_replace_file(&out_tmp, &assets_dir.join(rpf_name))?;
                    summary.root_rpfs_cooked += 1;
                    if dlclist_rewrites > 0 {
                        println!(
                            "  [ROOT_RPF_COOKED] {rpf_name} (dlclist_pc_root_rewrites={dlclist_rewrites})"
                        );
                    } else {
                        println!("  [ROOT_RPF_COOKED] {rpf_name}");
                    }
                }
            }
            if tmp_work.exists() {
                let _ = fs::remove_dir_all(&tmp_work);
            }

            update_backup_manifest(&backup_dir, &backed_up_rels)?;
            merge_addon_packs_tsv(assets_dir, &new_addon_manifest)?;

            if geom_manifest_dirty {
                let sidecar_dir = assets_dir.join("pc_rt_geom");
                if sidecar_dir.is_dir() {
                    let n_geom = cook_geom::build_geom_signature_manifest(
                        &sidecar_dir,
                        &assets_dir.join("pc_rt_geom_signatures.tsv"),
                    )?;
                    println!("  [SIGN_GEOM] rebuilt pc_rt_geom_signatures.tsv ({n_geom} sidecars)");
                }
            }
            let (sig_total, top_pc, nested_pc, _, _) = crate::build_signature_manifest_for_assets(
                assets_dir,
                &assets_dir.join("pc_rpf9_signatures.tsv"),
                &tfit,
            )?;
            println!(
                "  [SIGN_RPF9] rebuilt pc_rpf9_signatures.tsv (entries={sig_total}, top_pc={top_pc}, nested_pc={nested_pc})"
            );
        }
    }

    for w in &summary.warnings {
        println!("  [MOD_COOK_WARN] {w}");
    }
    println!("{}", summary.format_summary_line());
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addrlib::{Dimension, Swizzle, Texture, TextureDesc};
    use crate::pc_v2_layout::{ETPF_MAGIC, RDS5_MAGIC};

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpf9_cooker_cook_mod_{}_{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Builds a minimal valid raw Xbox (`ETPF[7]=0x00`) `.ttpf` containing 1 small 4KB linear texture
    /// (64x64 BC7, 1 mip, SW_4KB_S -> standard Xbox tiled 4 KiB layout).
    fn build_synthetic_raw_xbox_ttpf(dst: &Path) {
        let w = 64u32;
        let h = 64u32;
        let fmt = 98u32; // DXGI_FORMAT_BC7_UNORM
        let desc = TextureDesc {
            dimension: Dimension::Tex2d,
            width: w,
            height: h,
            depth_or_array: 1,
            mips: 1,
            format: fmt,
            samples: 1,
            swizzle: Swizzle::SW_4KB_S,
        };
        let tex = Texture::new(&desc).expect("addrlib texture");
        let xbox_bytes_len = ((tex.size as usize) + 4095) & !4095;
        let mut payload = vec![0u8; xbox_bytes_len];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 37) ^ 0x5A) as u8;
        }

        // Encode ETPF descriptor (`cook_ttpf::decode_etpf_desc` compatible):
        // lo: [0..14]=w-1, [14..28]=h-1, [28..32]=m0=1, [32..35]=m1=0, [35..42]=fmt, [42..53]=depth_or_array-1=0,
        //     [53..55]=dim(1=2D), [56..59]=sw=1 (4KB), [59]=0 (not bit59)
        // hi: [0..21]=u_off_4k = 1 (4096 B), [21..41]=0 (no LUT)
        let lo: u64 = ((w as u64 - 1) & 0x3FFF)
            | (((h as u64 - 1) & 0x3FFF) << 14)
            | (1u64 << 28)
            | ((fmt as u64) << 35)
            | (1u64 << 53)
            | (1u64 << 56);
        let hi: u64 = 1u64;

        let mut c0 = vec![0u8; 4096];
        c0[0..4].copy_from_slice(ETPF_MAGIC);
        c0[4..6].copy_from_slice(&0x027au16.to_le_bytes());
        c0[6] = 0;
        c0[7] = 0x00; // raw Xbox marker
        c0[8..12].copy_from_slice(&1u32.to_le_bytes());
        c0[16..24].copy_from_slice(&lo.to_le_bytes());
        c0[24..32].copy_from_slice(&hi.to_le_bytes());

        // RDS5 layout: 16B hdr + 3*8B idx (c0, c1, sentinel) + 16B trailer -> padded to 256B
        let cnt = 3u32;
        let uncomp_total = (4096 + xbox_bytes_len) as u64;
        let c0_off = 256u64;
        let c1_off = c0_off + 4096;
        let end_off = c1_off + xbox_bytes_len as u64;

        let q0 = (c0_off / 256) | (0u64 << 26) | (0u64 << 30);
        let q1 = (c1_off / 256) | (0u64 << 26) | (1u64 << 30);
        let q2 = (end_off / 256) | ((uncomp_total / 4096) << 30);

        let mut out = vec![0u8; end_off as usize];
        out[0..4].copy_from_slice(RDS5_MAGIC);
        out[4..8].copy_from_slice(&cnt.to_le_bytes());
        out[8..16].copy_from_slice(&uncomp_total.to_le_bytes());
        out[16..24].copy_from_slice(&q0.to_le_bytes());
        out[24..32].copy_from_slice(&q1.to_le_bytes());
        out[32..40].copy_from_slice(&q2.to_le_bytes());
        out[40..56].copy_from_slice(&c0[0..16]);
        out[c0_off as usize..c0_off as usize + 4096].copy_from_slice(&c0);
        out[c1_off as usize..end_off as usize].copy_from_slice(&payload);

        if let Some(p) = dst.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(dst, out).unwrap();
    }

    fn build_synthetic_standalone_rsc8(dst: &Path) {
        let desc = TextureDesc {
            dimension: Dimension::Tex2d,
            width: 64,
            height: 64,
            depth_or_array: 1,
            mips: 1,
            format: 98, // BC7_UNORM (bpe=16)
            samples: 1,
            swizzle: Swizzle::SW_4KB_S,
        };
        let xbox_tex = Texture::new(&desc).unwrap();
        let xbox_size = xbox_tex.size as usize;
        let bpe = 16u16;
        let count = (xbox_size / bpe as usize) as u32;

        let mut sys_seg = vec![0u8; 0x100];
        // grcTexture at offset 0x00 inside sys_seg
        sys_seg[0x08..0x0c].copy_from_slice(&count.to_le_bytes());
        sys_seg[0x0c..0x0e].copy_from_slice(&bpe.to_le_bytes());
        sys_seg[0x0e..0x10].copy_from_slice(&8u16.to_le_bytes()); // rtype = 8
        sys_seg[0x18..0x20].copy_from_slice(&0x6000_0000u64.to_le_bytes());
        sys_seg[0x38..0x3a].copy_from_slice(&64u16.to_le_bytes());
        sys_seg[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        sys_seg[0x3c..0x3e].copy_from_slice(&1u16.to_le_bytes());
        sys_seg[0x3e] = 1; // 2D
        sys_seg[0x3f] = 98; // BC7
        sys_seg[0x40] = Swizzle::SW_4KB_S.0 as u8;
        sys_seg[0x41] = 0; // msaa
        sys_seg[0x42] = 1; // mips
        sys_seg[0x44] = 0; // flags_c (not PC cooked)

        let gfx_len = (xbox_size + 0xFFF) & !0xFFF;
        let mut gfx_seg = vec![0xABu8; gfx_len];
        for (i, b) in gfx_seg.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(13);
        }

        let mut out = Vec::with_capacity(16 + sys_seg.len() + gfx_seg.len());
        out.extend_from_slice(b"RSC8");
        out.extend_from_slice(&5u32.to_le_bytes()); // ver = 5 (#td)
        out.extend_from_slice(&(sys_seg.len() as u32).to_le_bytes());
        out.extend_from_slice(&(gfx_seg.len() as u32).to_le_bytes());
        out.extend_from_slice(&sys_seg);
        out.extend_from_slice(&gfx_seg);
        fs::write(dst, out).unwrap();
    }

    #[test]
    fn test_cook_mod_assets_ttpf_cache_and_rsc8_idempotent() {
        let root = make_temp_dir("e2e");
        let mod_dir = root.join("mod_sample");
        let cache_dir = root.join("_mod_ttpf_v2_cache");
        fs::create_dir_all(mod_dir.join("plugins")).unwrap();

        let src_ttpf = mod_dir.join("tex").join("sample_mod.ttpf");
        build_synthetic_raw_xbox_ttpf(&src_ttpf);
        let (orig_sha, orig_len) = sha256_file_hex_and_len(&src_ttpf).unwrap();

        let src_rsc = mod_dir.join("model_sample.zft");
        build_synthetic_standalone_rsc8(&src_rsc);

        // Advisory file check
        fs::write(mod_dir.join("plugins").join("vise-mnk.asi"), b"stub").unwrap();

        let tables = bcpack::Tables::builtin().unwrap();
        let opts = CookModAssetsOptions {
            mod_dir: Some(mod_dir.clone()),
            cache_dir: cache_dir.clone(),
            assets_dir: None,
            exe_path: None,
            mod_pack_dirs: Vec::new(),
            mod_rpf_dir: None,
            addon_pre_story000: Vec::new(),
            backup_dir: None,
            in_place_rsc: true,
            zlib_level: 1,
            threads: 2,
        };

        // Pass 1: cooks .ttpf into cache without mutating source, cooks standalone RSC8 in place.
        let s1 = cook_mod_assets(&opts, &tables).unwrap();
        assert_eq!(s1.ttpf_total, 1);
        assert_eq!(s1.ttpf_cooked_v2, 1);
        assert_eq!(s1.ttpf_cache_hit, 0);
        assert_eq!(s1.ttpf_failed, 0);
        assert_eq!(s1.rsc_scanned, 1);
        assert_eq!(s1.rsc_with_xbox_textures, 1);
        assert_eq!(s1.rsc_cooked, 1);
        assert_eq!(s1.rsc_textures_cooked, 1);
        assert!(s1.warnings.iter().any(|w| w.contains("vise-mnk.asi")));

        // Verify source .ttpf was NEVER mutated!
        let (after_sha, after_len) = sha256_file_hex_and_len(&src_ttpf).unwrap();
        assert_eq!(after_sha, orig_sha);
        assert_eq!(after_len, orig_len);

        // Verify cached v2 .ttpf exists, is valid v2, and index.tsv contains it.
        let cached = cache_dir.join(format!("{orig_sha}.ttpf"));
        assert!(cook_ttpf_v2::is_valid_cooked_ttpf_v2_header(&cached));
        assert_eq!(
            probe_ttpf_marker_loose(&cached).unwrap(),
            Some(ETPF_PC_NATIVE_V2_MARKER)
        );
        let idx_txt = fs::read_to_string(cache_dir.join("index.tsv")).unwrap();
        assert!(idx_txt.contains(&orig_sha));

        // Pass 2: idempotent — .ttpf is a cache hit, RSC8 has 0 remaining Xbox textures.
        let s2 = cook_mod_assets(&opts, &tables).unwrap();
        assert_eq!(s2.ttpf_total, 1);
        assert_eq!(s2.ttpf_cooked_v2, 0);
        assert_eq!(s2.ttpf_cache_hit, 1);
        assert_eq!(s2.rsc_scanned, 1);
        assert_eq!(s2.rsc_with_xbox_textures, 0);
        assert_eq!(s2.rsc_cooked, 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_addon_pack_detection_backup_and_lossless_restore() {
        let root = make_temp_dir("addon_restore");
        let assets = root.join("assets");
        let backup = assets.join("_vanilla_backup");
        fs::create_dir_all(assets.join("pc_rt_geom")).unwrap();
        fs::create_dir_all(assets.join("pack").join("story000")).unwrap();

        // Seed vanilla files
        let orig_data = b"VANILLA_DATA_RPF_BYTES_001";
        let orig_sigs = b"# vanilla sigs\ndata.rpf\t1111\n";
        let orig_g6rg = b"VANILLA_DATA_G6RG_BYTES";
        fs::write(assets.join("data.rpf"), orig_data).unwrap();
        fs::write(assets.join("pc_rpf9_signatures.tsv"), orig_sigs).unwrap();
        fs::write(assets.join("pc_rt_geom").join("data.g6rg"), orig_g6rg).unwrap();

        // Verify pre_story000 auto-detection
        let addon_dir = assets.join("pack").join("wardrobe000");
        fs::create_dir_all(addon_dir.join("data").join("itemdatabase")).unwrap();
        assert!(detect_pre_story000_catalog(&addon_dir));
        assert_eq!(joaat_lower("wardrobe000"), 0xCCFC_931A);

        // Simulate backup once, then overwrite vanilla files twice (backup MUST stay original!)
        let mut backed = BTreeSet::new();
        backup_vanilla_file_once(&assets, &backup, "data.rpf", &mut backed).unwrap();
        backup_vanilla_file_once(&assets, &backup, "pc_rpf9_signatures.tsv", &mut backed).unwrap();
        backup_vanilla_file_once(&assets, &backup, "pc_rt_geom/data.g6rg", &mut backed).unwrap();
        update_backup_manifest(&backup, &backed).unwrap();

        fs::write(assets.join("data.rpf"), b"MODIFIED_DATA_V1").unwrap();
        backup_vanilla_file_once(&assets, &backup, "data.rpf", &mut backed).unwrap();
        fs::write(assets.join("data.rpf"), b"MODIFIED_DATA_V2").unwrap();
        fs::write(assets.join("pc_rpf9_signatures.tsv"), b"MODIFIED_SIGS").unwrap();
        fs::write(assets.join("pc_rt_geom").join("data.g6rg"), b"MODIFIED_G6RG").unwrap();

        // Write pc_addon_packs.tsv
        let mut packs = BTreeMap::new();
        packs.insert("wardrobe000".to_string(), (true, "LO_test".to_string()));
        merge_addon_packs_tsv(&assets, &packs).unwrap();
        let tsv = fs::read_to_string(assets.join("pc_addon_packs.tsv")).unwrap();
        assert!(tsv.contains("wardrobe000\t0xccfc931a\t1\tLO_test"));

        // Restore vanilla assets -> byte-for-byte original + addon pack removed + story000 untouched
        let res = restore_vanilla_assets(&assets, None).unwrap();
        assert_eq!(res.restored_files, 3);
        assert_eq!(res.removed_packs, 1);
        assert_eq!(fs::read(assets.join("data.rpf")).unwrap(), orig_data);
        assert_eq!(
            fs::read(assets.join("pc_rpf9_signatures.tsv")).unwrap(),
            orig_sigs
        );
        assert_eq!(
            fs::read(assets.join("pc_rt_geom").join("data.g6rg")).unwrap(),
            orig_g6rg
        );
        assert!(!addon_dir.exists());
        assert!(!assets.join("pc_addon_packs.tsv").exists());
        assert!(!backup.exists());
        assert!(assets.join("pack").join("story000").is_dir());

        let _ = fs::remove_dir_all(&root);
    }
}
