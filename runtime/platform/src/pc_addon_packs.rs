//! Generic Native Add-on Pack Boot Order & ItemDB Catalog Priority (`pc_addon_packs`).
//!
//! Replaces third-party runtime archive hijackers (e.g. `WardrobeStudioArchives.dll`'s
//! `NtCreateFile` hook, `0x008EC200` RSA bypass, and runtime MinHook) with a pure,
//! manifest-driven native PC mechanism:
//! - Offline `rpf9_cooker cook-mod-assets` cooks Add-on `pack/<name>/` archives & `.ttpf` packs
//!   into PC Native v2, signs them into `pc_rpf9_signatures.tsv`, and records pack metadata in
//!   `assets/pc_addon_packs.tsv`.
//! - At `gta6_pc_early_init`, this module reads `assets/pc_addon_packs.tsv`. When absent or empty
//!   (all vanilla / 0-addon sessions), `HAS_PRE_STORY000_ADDONS == false` so both build-time
//!   hooks (`0x02756D90` `CContentPackMgr::RunGroup` and `0x058A5DF0` `ItemDB::SetCatalogActive`)
//!   execute a single relaxed atomic load (~1 ns) and tail-call the untouched original function.
//! - Zero hardcoded mod names, zero runtime MinHook, zero bridge markers.

use parking_lot::Mutex;
use std::collections::HashSet;
use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;

use crate::pc_log;
use crate::pc_platform::assets_dir;

/// `joaat("story000")`
pub const STORY000_PACK_HASH: u32 = 0x5B5E_EFFE;
/// `joaat("GROUP_STARTUP")`
pub const GROUP_STARTUP_HASH: u32 = 0x5BF6_578F;
/// `joaat("GROUP_DEFAULT")`
pub const GROUP_DEFAULT_HASH: u32 = 0x22AD_50C6;
/// `joaat("ROOT")` for RAGE's `%MACRO%` expander (`0x0555cb80` / `0x05ba5810`).
pub const ROOT_MACRO_HASH: u32 = 0xC090_AFAD;

const RVA_PATH_MACRO_INSERT: usize = 0x05BA_5810;
const RVA_G_ROOT_PATH: usize = 0x0745_30B0;

pub type RunGroupOrigFn = unsafe extern "C" fn(*mut c_void, u32, *const u32) -> u8;
pub type SetCatalogOrigFn = unsafe extern "C" fn(*mut u8, *const u8) -> u8;
pub type RegisterPathMacrosOrigFn = unsafe extern "C" fn();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddonPackEntry {
    pub pack_name: String,
    pub pack_hash: u32,
    pub pre_story000_catalog: bool,
    pub source_tag: String,
}

#[derive(Default)]
struct AddonPackState {
    pre_story000: Vec<AddonPackEntry>,
    pre_story000_names: HashSet<String>,
}

static HAS_PRE_STORY000_ADDONS: AtomicBool = AtomicBool::new(false);
static PRE_BOOT_DISPATCHED: AtomicBool = AtomicBool::new(false);
static ADDON_STATE: OnceLock<AddonPackState> = OnceLock::new();
static LOGGED_PRESERVES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Standard RAGE Jenkins one-at-a-time lowercase hash (`joaat`).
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

fn is_safe_pack_name(name: &str) -> bool {
    name.len() >= 2
        && name.len() <= 64
        && !matches!(
            name,
            "packroot" | "platform" | "common" | "update" | "memory" | "story000"
        )
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Parses `pc_addon_packs.tsv` lines (`pack_name \t pack_hash_hex \t pre_story000_catalog \t source_tag`).
/// When `assets_root` is `Some`, filters strictly to packs whose `assets/pack/<pack_name>/`
/// directory actually exists on disk.
pub fn parse_addon_packs_tsv(tsv: &str, assets_root: Option<&Path>) -> Vec<AddonPackEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in tsv.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("pack_name\t") {
            continue;
        }
        let cols: Vec<&str> = t.split('\t').collect();
        if cols.is_empty() {
            continue;
        }
        let name_lower = cols[0].trim().to_ascii_lowercase();
        if !is_safe_pack_name(&name_lower) || !seen.insert(name_lower.clone()) {
            continue;
        }
        if let Some(root) = assets_root {
            if !root.join("pack").join(&name_lower).is_dir() {
                continue;
            }
        }
        let computed = joaat_lower(&name_lower);
        let pack_hash = cols
            .get(1)
            .and_then(|s| {
                let s = s.trim();
                let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
                if hex.is_empty() {
                    None
                } else {
                    u32::from_str_radix(hex, 16).ok()
                }
            })
            .unwrap_or(computed);
        let pre_story000_catalog = cols
            .get(2)
            .map(|s| matches!(s.trim(), "1" | "true" | "yes" | "TRUE"))
            .unwrap_or(false);
        let source_tag = cols
            .get(3)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        out.push(AddonPackEntry {
            pack_name: name_lower,
            pack_hash,
            pre_story000_catalog,
            source_tag,
        });
    }
    out
}

/// Initializes native Add-on Pack metadata from `assets/pc_addon_packs.tsv` during `early_init`.
pub fn early_init() {
    let root = assets_dir();
    let manifest_path = root.join("pc_addon_packs.tsv");
    let Ok(tsv) = std::fs::read_to_string(&manifest_path) else {
        HAS_PRE_STORY000_ADDONS.store(false, Ordering::Release);
        return;
    };
    let entries = parse_addon_packs_tsv(&tsv, Some(&root));
    let mut state = AddonPackState::default();
    for e in entries {
        if e.pre_story000_catalog {
            state.pre_story000_names.insert(e.pack_name.clone());
            state.pre_story000.push(e);
        }
    }
    let count = state.pre_story000.len();
    let names: Vec<String> = state
        .pre_story000
        .iter()
        .map(|e| format!("{}({:#010x})", e.pack_name, e.pack_hash))
        .collect();
    let _ = ADDON_STATE.set(state);
    HAS_PRE_STORY000_ADDONS.store(count > 0, Ordering::Release);
    if count > 0 {
        pc_log!(
            "[ADDON_PACK] loaded {} pre-story000 catalog pack(s) from {}: [{}]",
            count,
            manifest_path.display(),
            names.join(", ")
        );
    }
}

/// Extracts `(pack_scheme_lower, itemdatabase_rel_lower)` from an ItemDB catalog path like
/// `wardrobe000:/data/itemdatabase/catalog_sp.meta` or `story000:\data\itemdatabase\catalog_sp`.
fn split_itemdb_catalog_path(raw: &str) -> Option<(String, String)> {
    let norm = raw.trim().replace('\\', "/").to_ascii_lowercase();
    let (scheme, rest) = norm.split_once(":/")?;
    let rel = rest.trim_start_matches('/');
    let sub = rel.strip_prefix("data/itemdatabase/")?;
    if scheme.is_empty() || sub.is_empty() {
        return None;
    }
    Some((scheme.to_owned(), sub.to_owned()))
}

/// Returns `true` when an already-active registered Add-on Pack ItemDB catalog must be preserved
/// against a late asynchronous `story000:/data/itemdatabase/<same_rel>` load.
pub fn should_preserve_addon_catalog(
    active_path: &str,
    incoming_path: &str,
    pre_story000_packs: &HashSet<String>,
) -> bool {
    let Some((act_scheme, act_rel)) = split_itemdb_catalog_path(active_path) else {
        return false;
    };
    if !pre_story000_packs.contains(&act_scheme) {
        return false;
    }
    let Some((inc_scheme, inc_rel)) = split_itemdb_catalog_path(incoming_path) else {
        return false;
    };
    inc_scheme == "story000" && inc_rel == act_rel
}

/// Safely reads RAGE's inline `CatalogDesc` length-prefixed string (`u16 len` at `off_len`,
/// ASCII/UTF-8 bytes at `off_len + 2`, max length `max_len`).
unsafe fn read_catalog_desc_str<'a>(base: *const u8, off_len: usize, max_len: usize) -> Option<&'a str> {
    if base.is_null() {
        return None;
    }
    let len = unsafe { *(base.add(off_len) as *const u16) } as usize;
    if len == 0 || len > max_len {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(base.add(off_len + 2), len) };
    let nul_pos = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..nul_pos]).ok()
}

fn log_preserve_once(active: &str, incoming: &str) {
    let set = LOGGED_PRESERVES.get_or_init(|| Mutex::new(HashSet::new()));
    let key = format!("{active}|{incoming}");
    if set.lock().insert(key) {
        pc_log!("[ADDON_PACK] preserved active catalog '{active}' over late '{incoming}'");
    }
}

/// Build-time wrapper for `CContentPackMgr::RunGroup` (`0x02756D90`).
///
/// When `assets/pc_addon_packs.tsv` declares `pre_story000_catalog=1` Add-on Packs, executes
/// `GROUP_STARTUP (0x5BF6578F)` and `GROUP_DEFAULT (0x22AD50C6)` on those packs immediately
/// before the first `story000 (0x5B5EEFFE)` `GROUP_DEFAULT` run.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_addon_run_group(
    mgr: *mut c_void,
    pack_hash: u32,
    group_hash_ptr: *const u32,
    orig_fn: RunGroupOrigFn,
) -> u8 {
    if !HAS_PRE_STORY000_ADDONS.load(Ordering::Relaxed) {
        return unsafe { orig_fn(mgr, pack_hash, group_hash_ptr) };
    }
    if pack_hash == STORY000_PACK_HASH && !group_hash_ptr.is_null() {
        let group_hash = unsafe { *group_hash_ptr };
        if group_hash == GROUP_DEFAULT_HASH && !PRE_BOOT_DISPATCHED.swap(true, Ordering::AcqRel) {
            if let Some(st) = ADDON_STATE.get() {
                for entry in &st.pre_story000 {
                    let g_startup = GROUP_STARTUP_HASH;
                    let g_default = GROUP_DEFAULT_HASH;
                    let ok_s = unsafe { orig_fn(mgr, entry.pack_hash, &g_startup) };
                    let ok_d = unsafe { orig_fn(mgr, entry.pack_hash, &g_default) };
                    pc_log!(
                        "[ADDON_PACK] pre-boot pack='{}' ({:#010x}) startup={} default={}",
                        entry.pack_name,
                        entry.pack_hash,
                        ok_s,
                        ok_d
                    );
                }
            }
        }
    }
    unsafe { orig_fn(mgr, pack_hash, group_hash_ptr) }
}

/// Build-time wrapper for `ItemDB::SetCatalogActive` (`0x058A5DF0`).
///
/// Verified disassembly (`0x058A5DF0` + `0x01B79280`):
/// - `slot + 0x30` = active `CatalogDesc` (`[slot + 0x40]` u16 len, `[slot + 0x42]` path str)
/// - `slot + 0xC50` = active catalog object pointer (`0` if empty)
/// - `load + 0x10` = incoming `CatalogDesc` (`[load + 0x20]` u16 len, `[load + 0x22]` path str)
/// - `load + 0xC24` bit 0 / `load + 0xC25` != 0 = override / take-away bypass flags
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_addon_itemdb_set_catalog(
    slot: *mut u8,
    load: *const u8,
    orig_fn: SetCatalogOrigFn,
) -> u8 {
    if !HAS_PRE_STORY000_ADDONS.load(Ordering::Relaxed) {
        return unsafe { orig_fn(slot, load) };
    }
    if !slot.is_null() && !load.is_null() {
        let take_away = unsafe { *load.add(0xC25) != 0 || (*load.add(0xC24) & 1) != 0 };
        let active_ptr = unsafe { *(slot.add(0xC50) as *const usize) };
        if !take_away && active_ptr != 0 {
            if let Some(st) = ADDON_STATE.get() {
                if let (Some(active_path), Some(incoming_path)) = (
                    unsafe { read_catalog_desc_str(slot, 0x40, 0x7FF) },
                    unsafe { read_catalog_desc_str(load, 0x20, 0x7FF) },
                ) {
                    if should_preserve_addon_catalog(
                        active_path,
                        incoming_path,
                        &st.pre_story000_names,
                    ) {
                        log_preserve_once(active_path, incoming_path);
                        return 1;
                    }
                }
            }
        }
    }
    unsafe { orig_fn(slot, load) }
}

/// Build-time wrapper for `RegisterPathMacros` (`0x05ba57d0`, called once at `0x0274337c`).
///
/// Runs RAGE's original registration (`PLATFORM` -> `"xbsx"`) and registers the native PC
/// `%ROOT%` (`joaat_lower("ROOT") == 0xc090afad`) macro pointing to `g_RootPath` (`0x074530b0`,
/// initialized to `"<assets>/"` at `early_init`) via RAGE's own `0x05ba5810` inserter so
/// offline-cooked `%ROOT%pack/<name>` entries in `dlclist.xml` resolve natively and portably.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_register_path_macros(
    _unused0: usize,
    _unused1: usize,
    orig_fn: RegisterPathMacrosOrigFn,
) {
    unsafe { orig_fn() };
    let base = unsafe { GetModuleHandleA(std::ptr::null()) } as usize;
    if base == 0 {
        return;
    }
    let root_ptr = (base + RVA_G_ROOT_PATH) as *const c_char;
    let first_byte = unsafe { *root_ptr };
    if first_byte == 0 {
        return;
    }
    unsafe {
        let insert_fn: unsafe extern "C" fn(*const u32, *const *const c_char) =
            std::mem::transmute(base + RVA_PATH_MACRO_INSERT);
        let hash = ROOT_MACRO_HASH;
        let ptr_slot = root_ptr;
        insert_fn(&hash, &ptr_slot);
    }
    let root_display = unsafe { CStr::from_ptr(root_ptr) }.to_string_lossy();
    pc_log!(
        "[PATH_MACRO] registered native %ROOT% ({:#010x}) -> '{}'",
        ROOT_MACRO_HASH,
        root_display
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn test_joaat_hashes_match_rage9_retail() {
        assert_eq!(joaat_lower("story000"), STORY000_PACK_HASH);
        assert_eq!(joaat_lower("GROUP_STARTUP"), GROUP_STARTUP_HASH);
        assert_eq!(joaat_lower("GROUP_DEFAULT"), GROUP_DEFAULT_HASH);
        assert_eq!(joaat_lower("wardrobe000"), 0xCCFC_931A);
        assert_eq!(joaat_lower("PLATFORM"), 0x2FBE_482D);
        assert_eq!(joaat_lower("ROOT"), ROOT_MACRO_HASH);
    }

    #[test]
    fn test_parse_addon_packs_tsv_and_disk_filter() {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "snap_addon_packs_ut_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pack").join("wardrobe000")).unwrap();
        std::fs::create_dir_all(root.join("pack").join("cars001")).unwrap();

        let tsv = "\
# Snap Add-on Pack manifest
pack_name\tpack_hash_hex\tpre_story000_catalog\tsource_tag
wardrobe000\t0xccfc931a\t1\tcustom_wardrobe
cars001\t\t0\tvehicle_pack
missing_pack\t0x12345678\t1\tdeleted
story000\t0x5b5eeffe\t1\tforbidden_base
";
        let parsed = parse_addon_packs_tsv(tsv, Some(&root));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].pack_name, "wardrobe000");
        assert_eq!(parsed[0].pack_hash, 0xCCFC_931A);
        assert!(parsed[0].pre_story000_catalog);
        assert_eq!(parsed[1].pack_name, "cars001");
        assert_eq!(parsed[1].pack_hash, joaat_lower("cars001"));
        assert!(!parsed[1].pre_story000_catalog);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_should_preserve_addon_catalog_rules() {
        let mut packs = HashSet::new();
        packs.insert("wardrobe000".to_string());
        packs.insert("addon_items".to_string());

        // Same relative ItemDB catalog from late story000 -> preserve addon!
        assert!(should_preserve_addon_catalog(
            "wardrobe000:/data/itemdatabase/catalog_sp.meta",
            "story000:/data/itemdatabase/catalog_sp.meta",
            &packs
        ));
        // Mixed case and backslashes normalized identically
        assert!(should_preserve_addon_catalog(
            r"ADDON_ITEMS:\DATA\ItemDatabase\catalog_mp.meta",
            "STORY000:/data/itemdatabase/catalog_mp.meta",
            &packs
        ));
        // Different catalog file -> allow!
        assert!(!should_preserve_addon_catalog(
            "wardrobe000:/data/itemdatabase/catalog_sp.meta",
            "story000:/data/itemdatabase/catalog_mp.meta",
            &packs
        ));
        // Non-story000 newer addon pack -> allow!
        assert!(!should_preserve_addon_catalog(
            "wardrobe000:/data/itemdatabase/catalog_sp.meta",
            "addon_items:/data/itemdatabase/catalog_sp.meta",
            &packs
        ));
        // Unregistered active pack -> allow!
        assert!(!should_preserve_addon_catalog(
            "otherpack:/data/itemdatabase/catalog_sp.meta",
            "story000:/data/itemdatabase/catalog_sp.meta",
            &packs
        ));
    }
}
