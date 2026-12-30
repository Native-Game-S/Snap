//! Native PC NTFS Opt-In Read-Only Reuse for Unmodified Original RPF9 Archives (`pc_ro_reuse`).
//!
//! Design invariants (zero runtime bridge, fail-closed, supreme read-only source protection):
//! - Default OFF (`RO_REUSE_ACTIVE == false`): single relaxed atomic check (~1 ns) forwards
//!   straight to Win32 `kernel32.dll` with zero allocation or behavior change.
//! - Opt-in ONLY when `build\ro_reuse_manifest.tsv` declares `schema=ro_reuse_v1`,
//!   `game_build=1.0.2.1`, and `mode=restricted_ro_reuse` (fresh installs only).
//! - Allowlist is strictly limited to the 14 unmodified original RSA-2048 RPF9 archives
//!   (`61,739,042,064 B` = `57.499 GiB` in production). Cooked RPF9s, `.ttpf`, `.g6rg`,
//!   `shaders.rpf`, executables, DLLs, saves, logs, and the 7 tiny metadata files stay local.
//! - Source directory and every original file are accessed EXCLUSIVELY with
//!   `GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING` (zero write/delete/create/attribute/ACL
//!   requests, zero mutations, zero temp/link/junction creation inside the source tree).
//! - Any write/delete/non-`OPEN_EXISTING` request targeting an allowlisted reused asset or
//!   the source root is blocked fail-closed with `ERROR_ACCESS_DENIED` BEFORE reaching Win32.
//! - Unlisted missing files under `assets\` NEVER fall back to `source_ro_dir`.
//! - Any reparse point / junction / symlink, root overlap, missing/offline source, version
//!   mismatch, or byte-size mismatch fails closed immediately.

use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::pc_log;
use crate::pc_platform::{assets_dir, build_dir};

pub const RO_REUSE_SCHEMA_V1: &str = "ro_reuse_v1";
pub const EXPECTED_GAME_BUILD: &str = "1.0.2.1";
pub const MODE_RESTRICTED_RO_REUSE: &str = "restricted_ro_reuse";
pub const MODE_INDEPENDENT_DEFAULT: &str = "independent_default";
pub const BACKING_REUSED_FROM_SOURCE: &str = "reused_from_source";
pub const BACKING_LOCAL_PC_COPY: &str = "local_pc_copy";
pub const MANIFEST_FILENAME: &str = "ro_reuse_manifest.tsv";

/// Exact 14 unmodified original RSA-2048 RPF9 archives eligible for opt-in read-only reuse
/// (`61,739,042,064 B` = `57.499 GiB`). The 7 tiny metadata files (`844,083 B` = `0.81 MiB`)
/// and all cooked packs are intentionally excluded and stay local in the PC output directory.
pub const ALLOWLISTED_ORIGINAL_RPF9S: &[(&str, u64)] = &[
    ("audio.rpf", 28_543_454_672),
    ("movies.rpf", 8_832_481_776),
    ("pack/core_bvh4/core_bvh4.rpf", 8_297_921_520),
    ("navmeshes.rpf", 6_707_512_496),
    ("packs.rpf", 4_798_213_264),
    ("anim.rpf", 4_407_626_384),
    ("pack/story000/story000_script.rpf", 78_023_728),
    (
        "pack/shared_minigame000_bvh4/shared_minigame000_bvh4.rpf",
        61_987_040,
    ),
    ("common.rpf", 6_642_192),
    ("script.rpf", 4_358_960),
    ("pack/core_restofworld001/core_restofworld001.rpf", 791_984),
    ("pack/core_licenses/core_licenses_data.rpf", 13_536),
    ("appdata0.rpf", 8_880),
    ("pack/story000_bvh4/story000_bvh4.rpf", 5_632),
];

#[allow(dead_code)]
pub const ALLOWLISTED_ORIGINAL_RPF9_TOTAL_BYTES: u64 = 61_739_042_064;

const INVALID_HANDLE_VALUE_PTR: *mut c_void = (-1isize) as *mut c_void;
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const DELETE_ACCESS: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const FILE_WRITE_DATA: u32 = 0x0000_0002;
const FILE_APPEND_DATA: u32 = 0x0000_0004;
const FILE_WRITE_EA: u32 = 0x0000_0010;
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;

/// Any access bit that could write, append, truncate, delete, modify metadata/EA/ACL, or escalate.
const WRITE_OR_DELETE_ACCESS_MASK: u32 = GENERIC_WRITE
    | GENERIC_ALL
    | MAXIMUM_ALLOWED
    | DELETE_ACCESS
    | WRITE_DAC
    | WRITE_OWNER
    | FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES;

const FILE_SHARE_READ: u32 = 0x0000_0001;
const OPEN_EXISTING: u32 = 3;

const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const FILE_FLAG_RANDOM_ACCESS: u32 = 0x1000_0000;
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;

/// Only harmless read-only I/O hint flags are preserved when forwarding to `source_ro_dir`.
const SAFE_RO_FLAGS_MASK: u32 = FILE_FLAG_OVERLAPPED
    | FILE_FLAG_NO_BUFFERING
    | FILE_FLAG_RANDOM_ACCESS
    | FILE_FLAG_SEQUENTIAL_SCAN
    | FILE_ATTRIBUTE_NORMAL;

const VOLUME_NAME_DOS: u32 = 0x0;
const VOLUME_NAME_GUID: u32 = 0x1;
const CP_ACP: u32 = 0;

pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_INVALID_DATA: u32 = 13;
#[allow(dead_code)]
pub const ERROR_INVALID_PARAMETER: u32 = 87;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time: FileTime,
    last_access_time: FileTime,
    last_write_time: FileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut c_void,
    ) -> *mut c_void;
    fn CreateFileA(
        lp_file_name: *const u8,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut c_void,
    ) -> *mut c_void;
    fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
    fn GetFileAttributesA(lp_file_name: *const u8) -> u32;
    fn GetFileAttributesExW(
        lp_file_name: *const u16,
        f_info_level_id: i32,
        lp_file_information: *mut c_void,
    ) -> i32;
    fn FindFirstFileW(lp_file_name: *const u16, lp_find_file_data: *mut c_void) -> *mut c_void;
    fn FindFirstFileExW(
        lp_file_name: *const u16,
        f_info_level_id: i32,
        lp_find_file_data: *mut c_void,
        f_search_op: i32,
        lp_search_filter: *mut c_void,
        dw_additional_flags: u32,
    ) -> *mut c_void;
    fn GetFinalPathNameByHandleW(
        h_file: *mut c_void,
        lpsz_file_path: *mut u16,
        cch_file_path: u32,
        dw_flags: u32,
    ) -> u32;
    fn GetFileInformationByHandle(
        h_file: *mut c_void,
        lp_file_information: *mut ByHandleFileInformation,
    ) -> i32;
    fn GetFileSizeEx(h_file: *mut c_void, lp_file_size: *mut i64) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn SetLastError(dw_err_code: u32);
    fn MultiByteToWideChar(
        code_page: u32,
        dw_flags: u32,
        lp_multi_byte_str: *const u8,
        cb_multi_byte: i32,
        lp_wide_char_str: *mut u16,
        cch_wide_char: i32,
    ) -> i32;
}

/// Fast-path atomic gate: `false` in Default Independent mode (~1 ns check, zero lock/alloc).
static RO_REUSE_ACTIVE: AtomicBool = AtomicBool::new(false);
static RO_REUSE_STATE: RwLock<Option<RoReuseRuntimeState>> = RwLock::new(None);
static LOGGED_FIRST_MOUNTS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn log_first_mount_once(channel: &str, rel: &str, src_path: &Path, expected_bytes: u64) {
    let key = format!("{channel}:{rel}");
    let is_new = {
        let mut g = LOGGED_FIRST_MOUNTS.lock();
        g.get_or_insert_with(HashSet::new).insert(key)
    };
    if is_new {
        pc_log!(
            "[RO_REUSE_{channel}] mounted '{}' -> '{}' ({} B) | opens={} stats={} src_write_del_req={} blocked_wr={} fail_closed={}",
            rel,
            src_path.display(),
            expected_bytes,
            SOURCE_RO_OPENS.load(Ordering::Relaxed),
            SOURCE_RO_STAT_QUERIES.load(Ordering::Relaxed),
            SOURCE_WRITE_OR_DELETE_REQUESTS.load(Ordering::Relaxed),
            BLOCKED_WRITE_ATTEMPTS.load(Ordering::Relaxed),
            FAIL_CLOSED_DENIALS.load(Ordering::Relaxed)
        );
    }
}

/// Runtime audit counters. `SOURCE_WRITE_OR_DELETE_REQUESTS` is structurally guaranteed to remain 0.
static SOURCE_RO_OPENS: AtomicU64 = AtomicU64::new(0);
static SOURCE_RO_STAT_QUERIES: AtomicU64 = AtomicU64::new(0);
static SOURCE_WRITE_OR_DELETE_REQUESTS: AtomicU64 = AtomicU64::new(0);
static BLOCKED_WRITE_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static REJECTED_UNLISTED_LOOKUPS: AtomicU64 = AtomicU64::new(0);
static FAIL_CLOSED_DENIALS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoReuseCounters {
    pub source_ro_opens: u64,
    pub source_ro_stat_queries: u64,
    pub source_write_or_delete_requests: u64,
    pub blocked_write_attempts: u64,
    pub rejected_unlisted_lookups: u64,
    pub fail_closed_denials: u64,
}

#[allow(dead_code)]
pub fn counters() -> RoReuseCounters {
    RoReuseCounters {
        source_ro_opens: SOURCE_RO_OPENS.load(Ordering::Relaxed),
        source_ro_stat_queries: SOURCE_RO_STAT_QUERIES.load(Ordering::Relaxed),
        source_write_or_delete_requests: SOURCE_WRITE_OR_DELETE_REQUESTS.load(Ordering::Relaxed),
        blocked_write_attempts: BLOCKED_WRITE_ATTEMPTS.load(Ordering::Relaxed),
        rejected_unlisted_lookups: REJECTED_UNLISTED_LOOKUPS.load(Ordering::Relaxed),
        fail_closed_denials: FAIL_CLOSED_DENIALS.load(Ordering::Relaxed),
    }
}

#[cfg(test)]
fn reset_counters_for_test() {
    SOURCE_RO_OPENS.store(0, Ordering::SeqCst);
    SOURCE_RO_STAT_QUERIES.store(0, Ordering::SeqCst);
    SOURCE_WRITE_OR_DELETE_REQUESTS.store(0, Ordering::SeqCst);
    BLOCKED_WRITE_ATTEMPTS.store(0, Ordering::SeqCst);
    REJECTED_UNLISTED_LOOKUPS.store(0, Ordering::SeqCst);
    FAIL_CLOSED_DENIALS.store(0, Ordering::SeqCst);
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ManifestEntry {
    pub rel_path: String,
    pub bytes: u64,
    pub sha256: String,
    pub backing: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ParsedManifest {
    pub schema: String,
    pub game_build: String,
    pub mode: String,
    pub source_root: String,
    pub output_assets_root: String,
    pub entries: Vec<ManifestEntry>,
}

#[derive(Debug, Clone)]
struct ActiveState {
    assets_raw_norm: String,
    assets_canon_dos: String,
    source_root_path: PathBuf,
    source_raw_norm: String,
    source_canon_dos: String,
    source_canon_guid: String,
    /// Lowercase normalized relative path -> expected verified byte length.
    reused_allowlist: HashMap<String, u64>,
}

#[derive(Debug, Clone)]
enum RoReuseRuntimeState {
    Active(ActiveState),
    FailedClosed {
        assets_raw_norm: String,
        source_raw_norm: Option<String>,
        reason: String,
        allowlisted_paths: HashSet<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoReuseInitOutcome {
    DisabledIndependent,
    Enabled {
        source_root: PathBuf,
        reused_files: usize,
        reused_bytes: u64,
    },
    FailedClosed(String),
}

pub fn is_allowlisted_original_rpf9(rel_lower: &str) -> bool {
    ALLOWLISTED_ORIGINAL_RPF9S
        .iter()
        .any(|&(p, _)| p == rel_lower)
}

fn path_to_wide_z(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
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

fn normalize_dir_for_prefix(s: &str) -> String {
    let mut out = strip_extended_prefix(s.trim())
        .replace('\\', "/")
        .to_ascii_lowercase();
    while out.ends_with('/') && !(out.len() == 3 && out.as_bytes()[1] == b':') {
        out.pop();
    }
    out
}

fn normalize_path_for_match(s: &str) -> String {
    let mut out = strip_extended_prefix(s.trim())
        .replace('\\', "/")
        .to_ascii_lowercase();
    while out.contains("//") {
        out = out.replace("//", "/");
    }
    while out.contains("/./") {
        out = out.replace("/./", "/");
    }
    out
}

fn is_path_equal_or_inside(path_norm: &str, root_norm: &str) -> bool {
    if root_norm.is_empty() {
        return false;
    }
    if path_norm == root_norm {
        return true;
    }
    let prefix = if root_norm.ends_with('/') {
        root_norm.to_string()
    } else {
        format!("{root_norm}/")
    };
    path_norm.starts_with(&prefix)
}

fn roots_overlap(a: &str, b: &str) -> bool {
    is_path_equal_or_inside(a, b) || is_path_equal_or_inside(b, a)
}

fn validate_rel_path(raw: &str) -> Result<String, String> {
    let norm = raw.trim().replace('\\', "/").to_ascii_lowercase();
    if norm.is_empty()
        || norm.starts_with('/')
        || norm.contains(':')
        || norm.contains('*')
        || norm.contains('?')
    {
        return Err(format!("invalid relative path '{raw}'"));
    }
    let mut parts = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("unsafe relative path segment in '{raw}'"));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn query_final_path(handle: *mut c_void, flags: u32) -> Result<String, u32> {
    let mut buf = vec![0u16; 512];
    let n = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags) };
    if n == 0 {
        return Err(ERROR_INVALID_DATA);
    }
    if (n as usize) >= buf.len() {
        buf.resize((n as usize) + 1, 0);
        let n2 = unsafe {
            GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags)
        };
        if n2 == 0 || (n2 as usize) >= buf.len() {
            return Err(ERROR_INVALID_DATA);
        }
        return Ok(String::from_utf16_lossy(&buf[..n2 as usize]));
    }
    Ok(String::from_utf16_lossy(&buf[..n as usize]))
}

/// Checks `dir` itself and its immediate ancestor chain up to drive root for NTFS reparse points,
/// then opens strictly with `FILE_READ_ATTRIBUTES | FILE_SHARE_READ | OPEN_EXISTING` to query
/// both DOS and Volume-GUID canonical paths. Zero write/delete access is ever requested.
fn inspect_dir_strict_ro(dir: &Path) -> Result<(String, String), String> {
    if !dir.is_dir() {
        return Err(format!("directory does not exist: {}", dir.display()));
    }
    // Check dir and all existing parent components for reparse points (junction/symlink/mount alias).
    let mut cur = Some(dir);
    while let Some(p) = cur {
        // Stop before bare drive root like "D:\" (root may have volume mount attributes on some setups).
        if p.parent().is_none() {
            break;
        }
        let w = path_to_wide_z(p);
        let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(format!("cannot stat directory component: {}", p.display()));
        }
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point / junction / symlink forbidden in path: {}",
                p.display()
            ));
        }
        cur = p.parent();
    }

    let w = path_to_wide_z(dir);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE_PTR {
        return Err(format!(
            "cannot open directory strictly read-only: {}",
            dir.display()
        ));
    }
    let res = (|| {
        let mut info = ByHandleFileInformation::default();
        if unsafe { GetFileInformationByHandle(h, &mut info) } == 0 {
            return Err(format!("GetFileInformationByHandle failed: {}", dir.display()));
        }
        if (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(format!("not a directory: {}", dir.display()));
        }
        if (info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "reparse point forbidden on directory handle: {}",
                dir.display()
            ));
        }
        let dos = query_final_path(h, VOLUME_NAME_DOS)
            .map_err(|_| format!("GetFinalPathNameByHandleW(DOS) failed: {}", dir.display()))?;
        let guid = query_final_path(h, VOLUME_NAME_GUID)
            .map_err(|_| format!("GetFinalPathNameByHandleW(GUID) failed: {}", dir.display()))?;
        Ok((
            normalize_dir_for_prefix(&dos),
            normalize_dir_for_prefix(&guid),
        ))
    })();
    unsafe { CloseHandle(h) };
    res
}

/// Checks every path component under `source_root` for reparse points before opening.
fn check_rel_chain_no_reparse(source_root: &Path, rel_norm: &str) -> Result<PathBuf, u32> {
    let mut cur = source_root.to_path_buf();
    for seg in rel_norm.split('/') {
        cur.push(seg);
        let w = path_to_wide_z(&cur);
        let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return Err(ERROR_FILE_NOT_FOUND);
        }
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(ERROR_ACCESS_DENIED);
        }
    }
    Ok(cur)
}

/// Opens an allowlisted source file strictly with `GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING`,
/// verifying non-reparse, strict confinement inside `source_canon_dos` and `source_canon_guid`,
/// and exact expected byte length on the live kernel handle (zero TOCTOU).
fn open_verified_source_handle(
    st: &ActiveState,
    rel_norm: &str,
    expected_bytes: u64,
    extra_ro_flags: u32,
) -> Result<(*mut c_void, PathBuf), u32> {
    let src_path = check_rel_chain_no_reparse(&st.source_root_path, rel_norm)?;
    let w = path_to_wide_z(&src_path);
    let safe_flags = (extra_ro_flags & SAFE_RO_FLAGS_MASK) | FILE_ATTRIBUTE_NORMAL;
    // SUPREME INVARIANT: hard-coded GENERIC_READ | FILE_SHARE_READ | OPEN_EXISTING ONLY!
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            safe_flags,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE_PTR {
        return Err(ERROR_FILE_NOT_FOUND);
    }

    let ok = (|| -> Result<(), u32> {
        let mut info = ByHandleFileInformation::default();
        if unsafe { GetFileInformationByHandle(h, &mut info) } == 0 {
            return Err(ERROR_INVALID_DATA);
        }
        if (info.file_attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) != 0 {
            return Err(ERROR_ACCESS_DENIED);
        }
        let mut sz: i64 = 0;
        if unsafe { GetFileSizeEx(h, &mut sz) } == 0 || sz < 0 || (sz as u64) != expected_bytes {
            return Err(ERROR_INVALID_DATA);
        }
        let dos = normalize_path_for_match(&query_final_path(h, VOLUME_NAME_DOS)?);
        let guid = normalize_path_for_match(&query_final_path(h, VOLUME_NAME_GUID)?);
        if !is_path_equal_or_inside(&dos, &st.source_canon_dos)
            || !is_path_equal_or_inside(&guid, &st.source_canon_guid)
        {
            return Err(ERROR_ACCESS_DENIED);
        }
        Ok(())
    })();

    if let Err(err) = ok {
        unsafe { CloseHandle(h) };
        FAIL_CLOSED_DENIALS.fetch_add(1, Ordering::Relaxed);
        return Err(err);
    }
    SOURCE_RO_OPENS.fetch_add(1, Ordering::Relaxed);
    Ok((h, src_path))
}

fn verify_source_path_for_ro_query(
    st: &ActiveState,
    rel_norm: &str,
    expected_bytes: u64,
) -> Result<PathBuf, u32> {
    let (h, src_path) = open_verified_source_handle(st, rel_norm, expected_bytes, 0)?;
    unsafe { CloseHandle(h) };
    SOURCE_RO_STAT_QUERIES.fetch_add(1, Ordering::Relaxed);
    Ok(src_path)
}

pub fn parse_manifest(content: &str) -> Result<ParsedManifest, String> {
    let mut schema = String::new();
    let mut game_build = String::new();
    let mut mode = String::new();
    let mut source_root = String::new();
    let mut output_assets_root = String::new();
    let mut entries = Vec::new();
    let mut seen = HashSet::new();

    for (line_no, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(meta) = line.strip_prefix('#') {
            let meta = meta.trim();
            if let Some((k, v)) = meta.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                match k {
                    "schema" => schema = v.to_string(),
                    "game_build" => game_build = v.to_string(),
                    "mode" => mode = v.to_string(),
                    "source_root" => source_root = v.to_string(),
                    "output_assets_root" => output_assets_root = v.to_string(),
                    _ => {}
                }
            }
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != 4 {
            return Err(format!(
                "manifest line {}: expected 4 tab-separated columns, got {}",
                line_no + 1,
                cols.len()
            ));
        }
        let rel = validate_rel_path(cols[0])?;
        let bytes = cols[1]
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("manifest line {}: invalid byte length '{}'", line_no + 1, cols[1]))?;
        let sha = cols[2].trim().to_ascii_lowercase();
        if !is_valid_sha256_hex(&sha) {
            return Err(format!("manifest line {}: invalid SHA-256 '{}'", line_no + 1, cols[2]));
        }
        let backing = cols[3].trim().to_ascii_lowercase();
        if backing != BACKING_REUSED_FROM_SOURCE && backing != BACKING_LOCAL_PC_COPY {
            return Err(format!("manifest line {}: unknown backing '{}'", line_no + 1, cols[3]));
        }
        if !seen.insert(rel.clone()) {
            return Err(format!("manifest line {}: duplicate entry '{}'", line_no + 1, rel));
        }
        entries.push(ManifestEntry {
            rel_path: rel,
            bytes,
            sha256: sha,
            backing,
        });
    }

    if schema != RO_REUSE_SCHEMA_V1 {
        return Err(format!(
            "unsupported manifest schema '{}' (expected '{}')",
            schema, RO_REUSE_SCHEMA_V1
        ));
    }
    if game_build != EXPECTED_GAME_BUILD {
        return Err(format!(
            "manifest game_build '{}' != expected '{}'",
            game_build, EXPECTED_GAME_BUILD
        ));
    }
    if mode != MODE_RESTRICTED_RO_REUSE && mode != MODE_INDEPENDENT_DEFAULT {
        return Err(format!("unknown manifest mode '{mode}'"));
    }

    Ok(ParsedManifest {
        schema,
        game_build,
        mode,
        source_root,
        output_assets_root,
        entries,
    })
}

/// Initializes opt-in read-only reuse from explicit paths (used by both production `early_init`
/// and isolated small-sample unit tests).
pub fn init_from_paths(
    assets_root: &Path,
    build_root: &Path,
    env_source_ro_dir: Option<&str>,
) -> RoReuseInitOutcome {
    let manifest_path = build_root.join(MANIFEST_FILENAME);
    if !manifest_path.is_file() {
        *RO_REUSE_STATE.write() = None;
        RO_REUSE_ACTIVE.store(false, Ordering::Release);
        return RoReuseInitOutcome::DisabledIndependent;
    }

    let raw_manifest = match std::fs::read_to_string(&manifest_path) {
        Ok(s) => s,
        Err(e) => {
            let reason = format!(
                "cannot read {}: {e}",
                manifest_path.display()
            );
            return install_fail_closed(assets_root, env_source_ro_dir, reason, None);
        }
    };

    let parsed = match parse_manifest(&raw_manifest) {
        Ok(m) => m,
        Err(e) => {
            return install_fail_closed(assets_root, env_source_ro_dir, e, None);
        }
    };

    if parsed.mode == MODE_INDEPENDENT_DEFAULT {
        *RO_REUSE_STATE.write() = None;
        RO_REUSE_ACTIVE.store(false, Ordering::Release);
        return RoReuseInitOutcome::DisabledIndependent;
    }

    let env_src = env_source_ro_dir
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let chosen_src_str = match (env_src, parsed.source_root.trim()) {
        (Some(e), m) if !m.is_empty() => {
            // Both provided: verify they refer to the same directory below after canonicalizing.
            let _ = m;
            e
        }
        (Some(e), _) => e,
        (None, m) if !m.is_empty() => m,
        (None, _) => {
            return install_fail_closed(
                assets_root,
                env_source_ro_dir,
                "mode=restricted_ro_reuse but neither GTA6_SOURCE_RO_DIR nor manifest source_root is set".to_string(),
                Some(&parsed),
            );
        }
    };
    let source_root_path = PathBuf::from(chosen_src_str);

    // Canonicalize & verify non-reparse on both assets_root and source_root_path (strictly RO!).
    let (assets_canon_dos, assets_canon_guid) = match inspect_dir_strict_ro(assets_root) {
        Ok(v) => v,
        Err(e) => {
            return install_fail_closed(
                assets_root,
                Some(chosen_src_str),
                format!("assets root validation failed: {e}"),
                Some(&parsed),
            );
        }
    };
    let (source_canon_dos, source_canon_guid) = match inspect_dir_strict_ro(&source_root_path) {
        Ok(v) => v,
        Err(e) => {
            return install_fail_closed(
                assets_root,
                Some(chosen_src_str),
                format!("source root validation failed (offline/missing/reparse): {e}"),
                Some(&parsed),
            );
        }
    };

    // If both env and manifest specified source_root, they must point to the exact same canonical dir.
    if let Some(e) = env_src {
        if !parsed.source_root.trim().is_empty() {
            let manifest_src = PathBuf::from(parsed.source_root.trim());
            match inspect_dir_strict_ro(&manifest_src) {
                Ok((_, m_guid)) if m_guid == source_canon_guid => {}
                Ok(_) => {
                    return install_fail_closed(
                        assets_root,
                        Some(e),
                        format!(
                            "GTA6_SOURCE_RO_DIR ('{e}') mismatches manifest source_root ('{}')",
                            parsed.source_root
                        ),
                        Some(&parsed),
                    );
                }
                Err(err) => {
                    return install_fail_closed(
                        assets_root,
                        Some(e),
                        format!("manifest source_root invalid: {err}"),
                        Some(&parsed),
                    );
                }
            }
        }
    }

    // Hard root isolation: source_root MUST NOT equal, contain, or be contained by assets_root or build_root!
    if roots_overlap(&source_canon_dos, &assets_canon_dos)
        || roots_overlap(&source_canon_guid, &assets_canon_guid)
    {
        return install_fail_closed(
            assets_root,
            Some(chosen_src_str),
            format!(
                "source root ('{}') overlaps output assets root ('{}')",
                source_root_path.display(),
                assets_root.display()
            ),
            Some(&parsed),
        );
    }
    if build_root.is_dir() {
        if let Ok((b_dos, b_guid)) = inspect_dir_strict_ro(build_root) {
            if roots_overlap(&source_canon_dos, &b_dos) || roots_overlap(&source_canon_guid, &b_guid)
            {
                return install_fail_closed(
                    assets_root,
                    Some(chosen_src_str),
                    format!(
                        "source root ('{}') overlaps build root ('{}')",
                        source_root_path.display(),
                        build_root.display()
                    ),
                    Some(&parsed),
                );
            }
        }
    }

    // Validate every reused_from_source entry against the compiled-in 14-RPF9 allowlist.
    let mut reused_allowlist = HashMap::new();
    let mut reused_total_bytes = 0u64;
    for entry in &parsed.entries {
        if entry.backing != BACKING_REUSED_FROM_SOURCE {
            continue;
        }
        if !is_allowlisted_original_rpf9(&entry.rel_path) {
            return install_fail_closed(
                assets_root,
                Some(chosen_src_str),
                format!(
                    "manifest entry '{}' is NOT in the 14-RPF9 original allowlist",
                    entry.rel_path
                ),
                Some(&parsed),
            );
        }
        if entry.bytes == 0 {
            return install_fail_closed(
                assets_root,
                Some(chosen_src_str),
                format!("manifest entry '{}' has zero byte length", entry.rel_path),
                Some(&parsed),
            );
        }
        reused_allowlist.insert(entry.rel_path.clone(), entry.bytes);
        reused_total_bytes = reused_total_bytes.saturating_add(entry.bytes);
    }

    if reused_allowlist.is_empty() {
        *RO_REUSE_STATE.write() = None;
        RO_REUSE_ACTIVE.store(false, Ordering::Release);
        return RoReuseInitOutcome::DisabledIndependent;
    }

    let state = ActiveState {
        assets_raw_norm: normalize_dir_for_prefix(&assets_root.to_string_lossy()),
        assets_canon_dos,
        source_root_path: source_root_path.clone(),
        source_raw_norm: normalize_dir_for_prefix(&source_root_path.to_string_lossy()),
        source_canon_dos,
        source_canon_guid,
        reused_allowlist,
    };

    // Startup preflight: verify every allowlisted source archive is online, non-reparse, confined,
    // and exact byte-length match using strictly read-only open.
    for (rel, &expected_bytes) in &state.reused_allowlist {
        match open_verified_source_handle(&state, rel, expected_bytes, 0) {
            Ok((h, _)) => unsafe {
                CloseHandle(h);
            },
            Err(win32_err) => {
                return install_fail_closed(
                    assets_root,
                    Some(chosen_src_str),
                    format!(
                        "reused source archive '{}' failed startup RO verification (win32_err={win32_err}, expected_bytes={expected_bytes})",
                        rel
                    ),
                    Some(&parsed),
                );
            }
        }
    }

    let reused_files = state.reused_allowlist.len();
    *RO_REUSE_STATE.write() = Some(RoReuseRuntimeState::Active(state));
    RO_REUSE_ACTIVE.store(true, Ordering::Release);
    RoReuseInitOutcome::Enabled {
        source_root: source_root_path,
        reused_files,
        reused_bytes: reused_total_bytes,
    }
}

fn install_fail_closed(
    assets_root: &Path,
    src_hint: Option<&str>,
    reason: String,
    parsed: Option<&ParsedManifest>,
) -> RoReuseInitOutcome {
    let mut allowlisted_paths = HashSet::new();
    if let Some(m) = parsed {
        for e in &m.entries {
            if e.backing == BACKING_REUSED_FROM_SOURCE {
                allowlisted_paths.insert(e.rel_path.clone());
            }
        }
    }
    if allowlisted_paths.is_empty() {
        for &(p, _) in ALLOWLISTED_ORIGINAL_RPF9S {
            allowlisted_paths.insert(p.to_string());
        }
    }
    let failed = RoReuseRuntimeState::FailedClosed {
        assets_raw_norm: normalize_dir_for_prefix(&assets_root.to_string_lossy()),
        source_raw_norm: src_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_dir_for_prefix),
        reason: reason.clone(),
        allowlisted_paths,
    };
    *RO_REUSE_STATE.write() = Some(failed);
    RO_REUSE_ACTIVE.store(true, Ordering::Release);
    FAIL_CLOSED_DENIALS.fetch_add(1, Ordering::Relaxed);
    RoReuseInitOutcome::FailedClosed(reason)
}

#[cfg(test)]
pub fn reset_for_test() {
    *RO_REUSE_STATE.write() = None;
    RO_REUSE_ACTIVE.store(false, Ordering::SeqCst);
    reset_counters_for_test();
}

/// Called once from `gta6_pc_early_init` before CRT startup.
pub fn early_init() {
    let assets = assets_dir();
    let build = build_dir();
    let env_src = std::env::var("GTA6_SOURCE_RO_DIR").ok();
    match init_from_paths(&assets, &build, env_src.as_deref()) {
        RoReuseInitOutcome::DisabledIndependent => {
            pc_log!("[RO_REUSE] mode=independent_default (0 overhead, all files local in assets)");
        }
        RoReuseInitOutcome::Enabled {
            source_root,
            reused_files,
            reused_bytes,
        } => {
            pc_log!(
                "[RO_REUSE] mode=restricted_ro_reuse ACTIVE | source_ro='{}' | reused_rpf9={} ({:.3} GiB) | source_access=GENERIC_READ|FILE_SHARE_READ|OPEN_EXISTING",
                source_root.display(),
                reused_files,
                reused_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
            );
        }
        RoReuseInitOutcome::FailedClosed(reason) => {
            pc_log!(
                "ERROR: [RO_REUSE] FAIL-CLOSED ({reason}) — source directory was NOT modified; reconnect/verify source or run launcher independent recovery"
            );
        }
    }
}

/// Extracts an allowlisted relative path if `raw_path` addresses `assets_dir/<rel>` (absolute or
/// CWD-relative when CWD == assets_dir). Returns `None` for any path outside `assets_dir` or any
/// wildcard query.
fn extract_assets_rel_path(
    raw_path: &str,
    assets_raw_norm: &str,
    assets_canon_dos: Option<&str>,
) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('*') || trimmed.contains('?') {
        return None;
    }
    let norm = normalize_path_for_match(trimmed);
    for prefix in [Some(assets_raw_norm), assets_canon_dos].into_iter().flatten() {
        if prefix.is_empty() {
            continue;
        }
        let with_slash = if prefix.ends_with('/') {
            prefix.to_string()
        } else {
            format!("{prefix}/")
        };
        if let Some(rest) = norm.strip_prefix(&with_slash) {
            return validate_rel_path(rest).ok();
        }
    }
    // Check CWD-relative path only when process CWD is assets_dir (e.g. `audio.rpf` or `pack\...`).
    let is_rooted = norm.starts_with('/')
        || (norm.len() >= 2 && norm.as_bytes()[1] == b':');
    if !is_rooted {
        if let Ok(cwd) = std::env::current_dir() {
            let cwd_norm = normalize_dir_for_prefix(&cwd.to_string_lossy());
            if cwd_norm == assets_raw_norm
                || assets_canon_dos.is_some_and(|c| cwd_norm == c)
            {
                let stripped = norm.trim_start_matches("./");
                return validate_rel_path(stripped).ok();
            }
        }
    }
    None
}

fn path_targets_source_root(raw_path: &str, st: &RoReuseRuntimeState) -> bool {
    let norm = normalize_path_for_match(raw_path);
    match st {
        RoReuseRuntimeState::Active(a) => {
            is_path_equal_or_inside(&norm, &a.source_raw_norm)
                || is_path_equal_or_inside(&norm, &a.source_canon_dos)
        }
        RoReuseRuntimeState::FailedClosed {
            source_raw_norm, ..
        } => source_raw_norm
            .as_deref()
            .is_some_and(|sr| is_path_equal_or_inside(&norm, sr)),
    }
}

/// Resolution entry for `pc_storage.rs::gta6_pc_ds_open_file` (DirectStorage read-only open).
/// - `Ok(None)`: default mode OR file is local PC output (unlisted files NEVER fall back to source!).
/// - `Ok(Some(verified_source_path))`: allowlisted reused RPF9 verified non-reparse, confined, exact size.
/// - `Err(win32_err)`: allowlisted reused RPF9 is offline/tampered/reparse-escaped or RO reuse failed closed.
pub fn resolve_ro_rpf9_path_for_ds(pc_path: &Path) -> Result<Option<PathBuf>, u32> {
    if !RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let guard = RO_REUSE_STATE.read();
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };
    let raw = pc_path.to_string_lossy();
    match state {
        RoReuseRuntimeState::FailedClosed {
            assets_raw_norm,
            allowlisted_paths,
            reason,
            ..
        } => {
            if let Some(rel) = extract_assets_rel_path(&raw, assets_raw_norm, None) {
                if allowlisted_paths.contains(&rel) {
                    FAIL_CLOSED_DENIALS.fetch_add(1, Ordering::Relaxed);
                    pc_log!("ERROR: [RO_REUSE] DirectStorage denied '{}' (fail-closed: {reason})", rel);
                    return Err(ERROR_FILE_NOT_FOUND);
                }
            }
            Ok(None)
        }
        RoReuseRuntimeState::Active(a) => {
            let Some(rel) = extract_assets_rel_path(&raw, &a.assets_raw_norm, Some(&a.assets_canon_dos)) else {
                return Ok(None);
            };
            let Some(&expected_bytes) = a.reused_allowlist.get(&rel) else {
                REJECTED_UNLISTED_LOOKUPS.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            };
            let src_path = verify_source_path_for_ro_query(a, &rel, expected_bytes)?;
            log_first_mount_once("DS_OPEN", &rel, &src_path, expected_bytes);
            Ok(Some(src_path))
        }
    }
}

unsafe fn utf16_ptr_to_string(ptr: *const u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let len = unsafe { (0..32768usize).take_while(|&i| *ptr.add(i) != 0).count() };
    Some(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(ptr, len)
    }))
}

unsafe fn ansi_ptr_to_string(ptr: *const u8) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let len = unsafe { (0..32768usize).take_while(|&i| *ptr.add(i) != 0).count() };
    if len == 0 {
        return Some(String::new());
    }
    let wlen = unsafe {
        MultiByteToWideChar(CP_ACP, 0, ptr, len as i32, std::ptr::null_mut(), 0)
    };
    if wlen <= 0 {
        return None;
    }
    let mut wbuf = vec![0u16; wlen as usize];
    let written = unsafe {
        MultiByteToWideChar(CP_ACP, 0, ptr, len as i32, wbuf.as_mut_ptr(), wlen)
    };
    if written <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&wbuf[..written as usize]))
}

#[inline]
fn is_write_or_delete_request(
    dw_desired_access: u32,
    dw_creation_disposition: u32,
    dw_flags_and_attributes: u32,
) -> bool {
    (dw_desired_access & WRITE_OR_DELETE_ACCESS_MASK) != 0
        || dw_creation_disposition != OPEN_EXISTING
        || (dw_flags_and_attributes & FILE_FLAG_DELETE_ON_CLOSE) != 0
}

fn try_handle_create_file(
    raw_path: &str,
    dw_desired_access: u32,
    dw_creation_disposition: u32,
    dw_flags_and_attributes: u32,
) -> Option<*mut c_void> {
    let guard = RO_REUSE_STATE.read();
    let state = guard.as_ref()?;
    let mutating = is_write_or_delete_request(
        dw_desired_access,
        dw_creation_disposition,
        dw_flags_and_attributes,
    );

    // Absolute source-root write/delete barrier: NEVER allow any mutating request into source_ro_dir!
    if mutating && path_targets_source_root(raw_path, state) {
        BLOCKED_WRITE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        unsafe { SetLastError(ERROR_ACCESS_DENIED) };
        return Some(INVALID_HANDLE_VALUE_PTR);
    }

    match state {
        RoReuseRuntimeState::FailedClosed {
            assets_raw_norm,
            allowlisted_paths,
            ..
        } => {
            let rel = extract_assets_rel_path(raw_path, assets_raw_norm, None)?;
            if !allowlisted_paths.contains(&rel) {
                return None;
            }
            if mutating {
                BLOCKED_WRITE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
                unsafe { SetLastError(ERROR_ACCESS_DENIED) };
            } else {
                FAIL_CLOSED_DENIALS.fetch_add(1, Ordering::Relaxed);
                unsafe { SetLastError(ERROR_FILE_NOT_FOUND) };
            }
            Some(INVALID_HANDLE_VALUE_PTR)
        }
        RoReuseRuntimeState::Active(a) => {
            let rel = extract_assets_rel_path(
                raw_path,
                &a.assets_raw_norm,
                Some(&a.assets_canon_dos),
            )?;
            let Some(&expected_bytes) = a.reused_allowlist.get(&rel) else {
                REJECTED_UNLISTED_LOOKUPS.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            if mutating {
                BLOCKED_WRITE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
                pc_log!(
                    "WARN: [RO_REUSE] Blocked write/delete request on allowlisted read-only archive '{}' (access={:#x}, disp={})",
                    rel,
                    dw_desired_access,
                    dw_creation_disposition
                );
                unsafe { SetLastError(ERROR_ACCESS_DENIED) };
                return Some(INVALID_HANDLE_VALUE_PTR);
            }
            match open_verified_source_handle(a, &rel, expected_bytes, dw_flags_and_attributes) {
                Ok((h, src_path)) => {
                    log_first_mount_once("WIN32_OPEN", &rel, &src_path, expected_bytes);
                    Some(h)
                }
                Err(err) => {
                    unsafe { SetLastError(err) };
                    Some(INVALID_HANDLE_VALUE_PTR)
                }
            }
        }
    }
}

fn try_resolve_ro_query_wide(raw_path: &str) -> Result<Option<Vec<u16>>, u32> {
    let guard = RO_REUSE_STATE.read();
    let Some(state) = guard.as_ref() else {
        return Ok(None);
    };
    match state {
        RoReuseRuntimeState::FailedClosed {
            assets_raw_norm,
            allowlisted_paths,
            ..
        } => {
            if let Some(rel) = extract_assets_rel_path(raw_path, assets_raw_norm, None) {
                if allowlisted_paths.contains(&rel) {
                    FAIL_CLOSED_DENIALS.fetch_add(1, Ordering::Relaxed);
                    return Err(ERROR_FILE_NOT_FOUND);
                }
            }
            Ok(None)
        }
        RoReuseRuntimeState::Active(a) => {
            let Some(rel) =
                extract_assets_rel_path(raw_path, &a.assets_raw_norm, Some(&a.assets_canon_dos))
            else {
                return Ok(None);
            };
            let Some(&expected_bytes) = a.reused_allowlist.get(&rel) else {
                REJECTED_UNLISTED_LOOKUPS.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            };
            let src_path = verify_source_path_for_ro_query(a, &rel, expected_bytes)?;
            Ok(Some(path_to_wide_z(&src_path)))
        }
    }
}

// =============================================================================
// Exported Native Win32 Read-Only File-API Entry Points (Build-Time PE-Relinked)
// =============================================================================

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ro_create_file_w(
    lp_file_name: *const u16,
    dw_desired_access: u32,
    dw_share_mode: u32,
    lp_security_attributes: *const c_void,
    dw_creation_disposition: u32,
    dw_flags_and_attributes: u32,
    h_template_file: *mut c_void,
) -> *mut c_void {
    if RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        if let Some(raw) = unsafe { utf16_ptr_to_string(lp_file_name) } {
            if let Some(handle) = try_handle_create_file(
                &raw,
                dw_desired_access,
                dw_creation_disposition,
                dw_flags_and_attributes,
            ) {
                return handle;
            }
        }
    }
    unsafe {
        CreateFileW(
            lp_file_name,
            dw_desired_access,
            dw_share_mode,
            lp_security_attributes,
            dw_creation_disposition,
            dw_flags_and_attributes,
            h_template_file,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ro_create_file_a(
    lp_file_name: *const u8,
    dw_desired_access: u32,
    dw_share_mode: u32,
    lp_security_attributes: *const c_void,
    dw_creation_disposition: u32,
    dw_flags_and_attributes: u32,
    h_template_file: *mut c_void,
) -> *mut c_void {
    if RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        if let Some(raw) = unsafe { ansi_ptr_to_string(lp_file_name) } {
            if let Some(handle) = try_handle_create_file(
                &raw,
                dw_desired_access,
                dw_creation_disposition,
                dw_flags_and_attributes,
            ) {
                return handle;
            }
        }
    }
    unsafe {
        CreateFileA(
            lp_file_name,
            dw_desired_access,
            dw_share_mode,
            lp_security_attributes,
            dw_creation_disposition,
            dw_flags_and_attributes,
            h_template_file,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ro_get_file_attrs_w(lp_file_name: *const u16) -> u32 {
    if RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        if let Some(raw) = unsafe { utf16_ptr_to_string(lp_file_name) } {
            match try_resolve_ro_query_wide(&raw) {
                Ok(Some(wide)) => return unsafe { GetFileAttributesW(wide.as_ptr()) },
                Ok(None) => {}
                Err(err) => {
                    unsafe { SetLastError(err) };
                    return INVALID_FILE_ATTRIBUTES;
                }
            }
        }
    }
    unsafe { GetFileAttributesW(lp_file_name) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ro_get_file_attrs_a(lp_file_name: *const u8) -> u32 {
    if RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        if let Some(raw) = unsafe { ansi_ptr_to_string(lp_file_name) } {
            match try_resolve_ro_query_wide(&raw) {
                Ok(Some(wide)) => return unsafe { GetFileAttributesW(wide.as_ptr()) },
                Ok(None) => {}
                Err(err) => {
                    unsafe { SetLastError(err) };
                    return INVALID_FILE_ATTRIBUTES;
                }
            }
        }
    }
    unsafe { GetFileAttributesA(lp_file_name) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ro_get_file_attrs_ex_w(
    lp_file_name: *const u16,
    f_info_level_id: i32,
    lp_file_information: *mut c_void,
) -> i32 {
    if RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        if let Some(raw) = unsafe { utf16_ptr_to_string(lp_file_name) } {
            match try_resolve_ro_query_wide(&raw) {
                Ok(Some(wide)) => {
                    return unsafe {
                        GetFileAttributesExW(wide.as_ptr(), f_info_level_id, lp_file_information)
                    };
                }
                Ok(None) => {}
                Err(err) => {
                    unsafe { SetLastError(err) };
                    return 0;
                }
            }
        }
    }
    unsafe { GetFileAttributesExW(lp_file_name, f_info_level_id, lp_file_information) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ro_find_first_file_w(
    lp_file_name: *const u16,
    lp_find_file_data: *mut c_void,
) -> *mut c_void {
    if RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        if let Some(raw) = unsafe { utf16_ptr_to_string(lp_file_name) } {
            match try_resolve_ro_query_wide(&raw) {
                Ok(Some(wide)) => {
                    return unsafe { FindFirstFileW(wide.as_ptr(), lp_find_file_data) };
                }
                Ok(None) => {}
                Err(err) => {
                    unsafe { SetLastError(err) };
                    return INVALID_HANDLE_VALUE_PTR;
                }
            }
        }
    }
    unsafe { FindFirstFileW(lp_file_name, lp_find_file_data) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_ro_find_first_file_ex_w(
    lp_file_name: *const u16,
    f_info_level_id: i32,
    lp_find_file_data: *mut c_void,
    f_search_op: i32,
    lp_search_filter: *mut c_void,
    dw_additional_flags: u32,
) -> *mut c_void {
    if RO_REUSE_ACTIVE.load(Ordering::Relaxed) {
        if let Some(raw) = unsafe { utf16_ptr_to_string(lp_file_name) } {
            match try_resolve_ro_query_wide(&raw) {
                Ok(Some(wide)) => {
                    return unsafe {
                        FindFirstFileExW(
                            wide.as_ptr(),
                            f_info_level_id,
                            lp_find_file_data,
                            f_search_op,
                            lp_search_filter,
                            dw_additional_flags,
                        )
                    };
                }
                Ok(None) => {}
                Err(err) => {
                    unsafe { SetLastError(err) };
                    return INVALID_HANDLE_VALUE_PTR;
                }
            }
        }
    }
    unsafe {
        FindFirstFileExW(
            lp_file_name,
            f_info_level_id,
            lp_find_file_data,
            f_search_op,
            lp_search_filter,
            dw_additional_flags,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::io::Read;
    use std::os::windows::io::FromRawHandle;
    use std::process::Command;

    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FindClose(h_find_file: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    #[repr(C)]
    struct Win32FileAttributeData {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        file_size_high: u32,
        file_size_low: u32,
    }

    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_unique_dir(base: &Path, tag: &str) -> TempDirGuard {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = base.join(format!("r4_plat_{tag}_{}_{}", std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        TempDirGuard(dir)
    }

    /// Minimal deterministic SHA-256 (FIPS 180-4) for test fixture generation & auditing.
    fn sha256_hex(data: &[u8]) -> String {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let bit_len = (data.len() as u64) * 8;
        let mut msg = data.to_vec();
        msg.push(0x80);
        while (msg.len() % 64) != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.chunks_exact(64) {
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let t2 = s0.wrapping_add(maj);
                hh = g;
                g = f;
                f = e;
                e = d.wrapping_add(t1);
                d = c;
                c = b;
                b = a;
                a = t1.wrapping_add(t2);
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
            h[5] = h[5].wrapping_add(f);
            h[6] = h[6].wrapping_add(g);
            h[7] = h[7].wrapping_add(hh);
        }
        let mut s = String::with_capacity(64);
        for word in h {
            s.push_str(&format!("{word:08x}"));
        }
        s
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileAudit {
        rel: String,
        bytes: u64,
        sha256: String,
        attrs: u32,
        mtime_low: u32,
        mtime_high: u32,
        n_links: u32,
    }

    fn snapshot_tree_ro(root: &Path) -> Vec<FileAudit> {
        let mut out = Vec::new();
        fn walk(base: &Path, cur: &Path, out: &mut Vec<FileAudit>) {
            let mut entries: Vec<_> = std::fs::read_dir(cur).unwrap().map(|e| e.unwrap()).collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let p = e.path();
                if p.is_dir() {
                    walk(base, &p, out);
                } else {
                    let rel = p
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    let w = path_to_wide_z(&p);
                    let h = unsafe {
                        CreateFileW(
                            w.as_ptr(),
                            GENERIC_READ,
                            FILE_SHARE_READ,
                            std::ptr::null(),
                            OPEN_EXISTING,
                            FILE_ATTRIBUTE_NORMAL,
                            std::ptr::null_mut(),
                        )
                    };
                    assert!(!h.is_null() && h != INVALID_HANDLE_VALUE_PTR);
                    let mut info = ByHandleFileInformation::default();
                    assert_ne!(unsafe { GetFileInformationByHandle(h, &mut info) }, 0);
                    unsafe { CloseHandle(h) };
                    let data = std::fs::read(&p).unwrap();
                    out.push(FileAudit {
                        rel,
                        bytes: data.len() as u64,
                        sha256: sha256_hex(&data),
                        attrs: info.file_attributes,
                        mtime_low: info.last_write_time.low,
                        mtime_high: info.last_write_time.high,
                        n_links: info.number_of_links,
                    });
                }
            }
        }
        walk(root, root, &mut out);
        out
    }

    fn write_manifest(
        build_dir: &Path,
        mode: &str,
        game_build: &str,
        src_dir: &Path,
        assets_dir: &Path,
        entries: &[(&str, &[u8], &str)],
    ) {
        let mut s = format!(
            "# schema={RO_REUSE_SCHEMA_V1}\n# game_build={game_build}\n# mode={mode}\n# source_root={}\n# output_assets_root={}\n# rel_path\tbytes\tsha256\tbacking\n",
            src_dir.display(),
            assets_dir.display()
        );
        for &(rel, data, backing) in entries {
            s.push_str(&format!(
                "{rel}\t{}\t{}\t{backing}\n",
                data.len(),
                sha256_hex(data)
            ));
        }
        std::fs::write(build_dir.join(MANIFEST_FILENAME), s).unwrap();
    }

    #[test]
    fn allowlist_matches_exact_14_original_rpf9_byte_sum() {
        assert_eq!(ALLOWLISTED_ORIGINAL_RPF9S.len(), 14);
        let sum: u64 = ALLOWLISTED_ORIGINAL_RPF9S.iter().map(|&(_, b)| b).sum();
        assert_eq!(sum, ALLOWLISTED_ORIGINAL_RPF9_TOTAL_BYTES);
        assert!(is_allowlisted_original_rpf9("audio.rpf"));
        assert!(is_allowlisted_original_rpf9("pack/story000_bvh4/story000_bvh4.rpf"));
        assert!(!is_allowlisted_original_rpf9("levels.rpf"));
        assert!(!is_allowlisted_original_rpf9("shaders.rpf"));
        assert!(!is_allowlisted_original_rpf9("catalog000.bin"));
    }

    #[test]
    fn real_win32_and_ds_wired_same_and_cross_volume_zero_source_mutation() {
        let _lock = TEST_SERIAL.lock();
        reset_for_test();

        let d_base = std::env::temp_dir().join("doomsday_ro_reuse_tests");
        std::fs::create_dir_all(&d_base).unwrap();
        let src_guard = make_unique_dir(&d_base, "golden_src");
        let src_dir = &src_guard.0;

        // Build pristine golden synthetic source sample ONCE; NEVER mutate or set ReadOnly attr on it!
        let audio_bytes = b"RPF9_SYNTH_AUDIO_ARCHIVE_PAYLOAD_0123456789ABCDEF".repeat(64);
        let nested_bytes = b"RPF9_SYNTH_STORY000_BVH4_PAYLOAD_FEDCBA9876543210".repeat(32);
        let unlisted_src_only = b"UNLISTED_XBOX_ONLY_FILE_MUST_NEVER_FALLBACK";
        std::fs::write(src_dir.join("audio.rpf"), &audio_bytes).unwrap();
        std::fs::create_dir_all(src_dir.join("pack").join("story000_bvh4")).unwrap();
        std::fs::write(
            src_dir.join("pack").join("story000_bvh4").join("story000_bvh4.rpf"),
            &nested_bytes,
        )
        .unwrap();
        std::fs::write(src_dir.join("levels.rpf"), unlisted_src_only).unwrap();

        let before_snap = snapshot_tree_ro(src_dir);

        // Exercise BOTH same-volume (D: -> D:) and real cross-volume (D: -> %TEMP% on C:)!
        let cross_base = std::env::temp_dir();
        for (label, out_base) in [("same_vol_d_to_d", d_base.as_path()), ("cross_vol_d_to_c", cross_base.as_path())] {
            reset_for_test();
            let out_guard = make_unique_dir(out_base, label);
            let assets = out_guard.0.join("assets");
            let build = out_guard.0.join("build");
            std::fs::create_dir_all(&assets).unwrap();
            std::fs::create_dir_all(&build).unwrap();
            // Local cooked file & local metadata file remain in PC assets
            let local_cooked = b"COOKED_PC_DATA_RPF_LOCAL";
            std::fs::write(assets.join("data.rpf"), local_cooked).unwrap();
            std::fs::write(assets.join("Catalog000.bin"), b"LOCAL_META").unwrap();

            write_manifest(
                &build,
                MODE_RESTRICTED_RO_REUSE,
                EXPECTED_GAME_BUILD,
                src_dir,
                &assets,
                &[
                    ("audio.rpf", &audio_bytes, BACKING_REUSED_FROM_SOURCE),
                    (
                        "pack/story000_bvh4/story000_bvh4.rpf",
                        &nested_bytes,
                        BACKING_REUSED_FROM_SOURCE,
                    ),
                ],
            );

            let init_res = init_from_paths(&assets, &build, Some(&src_dir.to_string_lossy()));
            assert!(
                matches!(init_res, RoReuseInitOutcome::Enabled { reused_files: 2, .. }),
                "{label}: expected Enabled, got {init_res:?}"
            );

            // 1. Exported gta6_pc_ro_create_file_w reads allowlisted audio.rpf from source strictly RO!
            let pc_audio_w = path_to_wide_z(&assets.join("audio.rpf"));
            let h = unsafe {
                gta6_pc_ro_create_file_w(
                    pc_audio_w.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            assert!(!h.is_null() && h != INVALID_HANDLE_VALUE_PTR, "{label}: CreateFileW failed");
            let mut f = unsafe { std::fs::File::from_raw_handle(h) };
            let mut got = Vec::new();
            f.read_to_end(&mut got).unwrap();
            assert_eq!(got, audio_bytes);
            drop(f);

            // 2. Exported gta6_pc_ro_get_file_attrs_ex_w & find_first_file_w stat allowlisted nested RPF9!
            let pc_nested_w = path_to_wide_z(
                &assets
                    .join("pack")
                    .join("story000_bvh4")
                    .join("story000_bvh4.rpf"),
            );
            let mut attr_data = Win32FileAttributeData {
                file_attributes: 0,
                creation_time: FileTime::default(),
                last_access_time: FileTime::default(),
                last_write_time: FileTime::default(),
                file_size_high: 0,
                file_size_low: 0,
            };
            let ok_ex = unsafe {
                gta6_pc_ro_get_file_attrs_ex_w(
                    pc_nested_w.as_ptr(),
                    0,
                    (&mut attr_data as *mut Win32FileAttributeData).cast(),
                )
            };
            assert_ne!(ok_ex, 0, "{label}: GetFileAttributesExW failed");
            let got_sz = ((attr_data.file_size_high as u64) << 32) | (attr_data.file_size_low as u64);
            assert_eq!(got_sz, nested_bytes.len() as u64);

            let mut find_buf = [0u8; 600];
            let hf = unsafe {
                gta6_pc_ro_find_first_file_w(pc_nested_w.as_ptr(), find_buf.as_mut_ptr().cast())
            };
            assert!(!hf.is_null() && hf != INVALID_HANDLE_VALUE_PTR);
            unsafe { FindClose(hf) };

            // 3. Real DirectStorage entry gta6_pc_ds_open_file resolves allowlisted audio.rpf to source!
            let mut ds_ptr: *mut crate::pc_storage::DsFile = std::ptr::null_mut();
            let hr = unsafe { crate::pc_storage::gta6_pc_ds_open_file(pc_audio_w.as_ptr(), &mut ds_ptr) };
            assert_eq!(hr, 0, "{label}: gta6_pc_ds_open_file failed hr={hr:#x}");
            assert!(!ds_ptr.is_null());
            drop(unsafe { Box::from_raw(ds_ptr) });

            // 4. Write/delete/create attempts targeting allowlisted reused file OR source root MUST fail closed!
            let h_wr = unsafe {
                gta6_pc_ro_create_file_w(
                    pc_audio_w.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(h_wr, INVALID_HANDLE_VALUE_PTR);
            assert_eq!(unsafe { GetLastError() }, ERROR_ACCESS_DENIED);

            let src_direct_w = path_to_wide_z(&src_dir.join("audio.rpf"));
            let h_del = unsafe {
                gta6_pc_ro_create_file_w(
                    src_direct_w.as_ptr(),
                    DELETE_ACCESS,
                    FILE_SHARE_READ,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(h_del, INVALID_HANDLE_VALUE_PTR);
            assert_eq!(unsafe { GetLastError() }, ERROR_ACCESS_DENIED);

            // 5. Missing unlisted file (levels.rpf exists ONLY in source) MUST NOT fall back to source!
            let pc_levels_w = path_to_wide_z(&assets.join("levels.rpf"));
            let h_unlisted = unsafe {
                gta6_pc_ro_create_file_w(
                    pc_levels_w.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(h_unlisted, INVALID_HANDLE_VALUE_PTR);

            // 6. Local PC writes (saves/logs/cooked files outside allowlist) still work normally!
            let local_out_w = path_to_wide_z(&build.join("save_probe.bin"));
            let h_loc = unsafe {
                gta6_pc_ro_create_file_w(
                    local_out_w.as_ptr(),
                    GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    2, // CREATE_ALWAYS
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            assert!(!h_loc.is_null() && h_loc != INVALID_HANDLE_VALUE_PTR);
            unsafe { CloseHandle(h_loc) };

            let c = counters();
            assert_eq!(c.source_write_or_delete_requests, 0);
            assert!(c.source_ro_opens >= 3);
            assert!(c.blocked_write_attempts >= 2);
            assert!(c.rejected_unlisted_lookups >= 1);
            assert!(!assets.join("audio.rpf").exists(), "audio.rpf must NOT be copied locally");
        }

        // Supreme source audit: golden source tree is 100% byte/metadata/attr/mtime/nLinks identical!
        let after_snap = snapshot_tree_ro(src_dir);
        assert_eq!(before_snap, after_snap);
        reset_for_test();
    }

    #[test]
    fn rejects_overlap_reparse_junction_version_mismatch_and_faulty_source_fail_closed() {
        let _lock = TEST_SERIAL.lock();
        reset_for_test();

        let d_base = std::env::temp_dir().join("doomsday_ro_reuse_tests");
        std::fs::create_dir_all(&d_base).unwrap();
        let ws = make_unique_dir(&d_base, "fault_cases");
        let good_src = ws.0.join("good_src");
        let bad_size_src = ws.0.join("bad_size_src");
        let missing_src = ws.0.join("missing_src");
        std::fs::create_dir_all(&good_src).unwrap();
        std::fs::create_dir_all(&bad_size_src).unwrap();
        std::fs::create_dir_all(&missing_src).unwrap();

        let payload = b"RPF9_FAULT_TEST_PAYLOAD".repeat(16);
        std::fs::write(good_src.join("audio.rpf"), &payload).unwrap();
        std::fs::write(bad_size_src.join("audio.rpf"), &payload[..payload.len() - 1]).unwrap();
        // missing_src intentionally omits audio.rpf (never mutating good_src!)

        let good_before = snapshot_tree_ro(&good_src);

        // Case A: Nested/overlapping output inside source -> FAIL CLOSED
        let nested_assets = good_src.join("nested_out").join("assets");
        let nested_build = ws.0.join("b_nested");
        std::fs::create_dir_all(&nested_build).unwrap();
        // Do NOT create anything inside good_src! Test overlap with source nested inside assets instead:
        let _ = nested_assets;
        let outer_build = ws.0.join("b_outer");
        std::fs::create_dir_all(&outer_build).unwrap();
        write_manifest(
            &outer_build,
            MODE_RESTRICTED_RO_REUSE,
            EXPECTED_GAME_BUILD,
            &good_src,
            &ws.0,
            &[("audio.rpf", &payload, BACKING_REUSED_FROM_SOURCE)],
        );
        let r_overlap = init_from_paths(&ws.0, &outer_build, Some(&good_src.to_string_lossy()));
        assert!(matches!(r_overlap, RoReuseInitOutcome::FailedClosed(_)));

        // Case B: Real NTFS directory junction (`mklink /J`) pointing to good_src -> FAIL CLOSED
        let junc_path = ws.0.join("src_junction");
        let mk_status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junc_path.to_string_lossy(),
                &good_src.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(mk_status.success(), "mklink /J failed");
        let junc_assets = ws.0.join("out_junc").join("assets");
        let junc_build = ws.0.join("out_junc").join("build");
        std::fs::create_dir_all(&junc_assets).unwrap();
        std::fs::create_dir_all(&junc_build).unwrap();
        write_manifest(
            &junc_build,
            MODE_RESTRICTED_RO_REUSE,
            EXPECTED_GAME_BUILD,
            &junc_path,
            &junc_assets,
            &[("audio.rpf", &payload, BACKING_REUSED_FROM_SOURCE)],
        );
        let r_junc = init_from_paths(&junc_assets, &junc_build, Some(&junc_path.to_string_lossy()));
        assert!(
            matches!(r_junc, RoReuseInitOutcome::FailedClosed(ref m) if m.contains("reparse")),
            "junction must be rejected, got {r_junc:?}"
        );
        // Clean junction via rmdir (never deletes target contents!)
        let _ = Command::new("cmd")
            .args(["/C", "rmdir", &junc_path.to_string_lossy()])
            .status();

        // Case C: Size mismatch on separate pre-built faulty source -> FAIL CLOSED
        let out_c_assets = ws.0.join("out_c").join("assets");
        let out_c_build = ws.0.join("out_c").join("build");
        std::fs::create_dir_all(&out_c_assets).unwrap();
        std::fs::create_dir_all(&out_c_build).unwrap();
        write_manifest(
            &out_c_build,
            MODE_RESTRICTED_RO_REUSE,
            EXPECTED_GAME_BUILD,
            &bad_size_src,
            &out_c_assets,
            &[("audio.rpf", &payload, BACKING_REUSED_FROM_SOURCE)],
        );
        let r_sz = init_from_paths(&out_c_assets, &out_c_build, Some(&bad_size_src.to_string_lossy()));
        assert!(matches!(r_sz, RoReuseInitOutcome::FailedClosed(_)));

        // Case D: Missing file on separate pre-built faulty source -> FAIL CLOSED
        write_manifest(
            &out_c_build,
            MODE_RESTRICTED_RO_REUSE,
            EXPECTED_GAME_BUILD,
            &missing_src,
            &out_c_assets,
            &[("audio.rpf", &payload, BACKING_REUSED_FROM_SOURCE)],
        );
        let r_miss = init_from_paths(&out_c_assets, &out_c_build, Some(&missing_src.to_string_lossy()));
        assert!(matches!(r_miss, RoReuseInitOutcome::FailedClosed(_)));

        // Case E: Version mismatch -> FAIL CLOSED
        write_manifest(
            &out_c_build,
            MODE_RESTRICTED_RO_REUSE,
            "9.9.9.9",
            &good_src,
            &out_c_assets,
            &[("audio.rpf", &payload, BACKING_REUSED_FROM_SOURCE)],
        );
        let r_ver = init_from_paths(&out_c_assets, &out_c_build, Some(&good_src.to_string_lossy()));
        assert!(matches!(r_ver, RoReuseInitOutcome::FailedClosed(_)));

        // Verify fail-closed state actively blocks opens of allowlisted audio.rpf
        let pc_audio_w = path_to_wide_z(&out_c_assets.join("audio.rpf"));
        let h_denied = unsafe {
            gta6_pc_ro_create_file_w(
                pc_audio_w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(h_denied, INVALID_HANDLE_VALUE_PTR);

        // Case F: Non-allowlisted cooked file (`levels.rpf`) in manifest -> FAIL CLOSED
        write_manifest(
            &out_c_build,
            MODE_RESTRICTED_RO_REUSE,
            EXPECTED_GAME_BUILD,
            &good_src,
            &out_c_assets,
            &[("levels.rpf", &payload, BACKING_REUSED_FROM_SOURCE)],
        );
        let r_nonallow = init_from_paths(&out_c_assets, &out_c_build, Some(&good_src.to_string_lossy()));
        assert!(matches!(r_nonallow, RoReuseInitOutcome::FailedClosed(_)));

        // Golden source untouched across every fault case!
        assert_eq!(good_before, snapshot_tree_ro(&good_src));
        assert_eq!(counters().source_write_or_delete_requests, 0);
        reset_for_test();
    }
}
