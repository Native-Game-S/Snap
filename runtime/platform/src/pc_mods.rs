//! Native Windows in-process Mod Loader (`Mods/` specification, Schema v1 validation,
//! deterministic Kahn dependency ordering, atomic `mods_state.json` persistence,
//! SEH-guarded C ABI host, and `pe_relinker` protected-RVA denylist).
//!
//! Architecture boundaries:
//! - Hosted entirely inside `snap_platform.dll` (`snap_native.dll` remains 100% pure graphics).
//! - Zero Xbox / D3D12X / XMem / UMA forwarding or Darner compatibility bridge.
//! - Bypassed completely during `--prewarm-pso`, `--prewarm-selfcheck`, `--no-mods`, or `GTA6_NO_MODS=1`.
//! - When no mods are present, steady-state per-frame cost is a single relaxed atomic check (~1 ns)
//!   and zero state files or log folders are created.

use parking_lot::Mutex;
use std::cell::UnsafeCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{HANDLE, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_GUARD, PAGE_NOACCESS,
    VirtualQuery,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::pc_kbm_config::config_dir_path;
use crate::pc_log;
use crate::pc_platform::{assets_dir, build_dir};
use crate::pc_storage::{canonical_path_for_file, is_streaming_3d_active};

// ============================================================================
// Constants & Win32 FFI
// ============================================================================

pub const MOD_SCHEMA_VERSION: u32 = 1;
pub const MOD_ABI_VERSION: u32 = 1;
pub const MOD_ABI_VERSION_MAX: u32 = 2;
pub const MOD_STATE_SCHEMA_VERSION: u32 = 1;
pub const CURRENT_GAME_BUILD: &str = "1.0.2.1";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_JSON_DEPTH: usize = 32;
const RVA_LOCAL_PLAYER_PED_PTR: u32 = 0x0ab5_6e38;
const SLOW_MOD_START_WARN_MS: u64 = 2000;
pub const QUARANTINE_CRASH_THRESHOLD: u32 = 2;
pub const BOOT_CRASH_QUARANTINE_MS: u64 = 15_000;

const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_READ: u32 = 0x0000_0001;
const CREATE_ALWAYS: u32 = 2;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const INVALID_HANDLE_VALUE_USIZE: usize = usize::MAX;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0000_0002;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0000_0004;

const RESERVED_MOD_IDS: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9", "_staging",
    "_trash", "_disabled", "core", "snap",
];

unsafe extern "system" {
    fn LoadLibraryExW(lpLibFileName: *const u16, hFile: HANDLE, dwFlags: u32) -> HMODULE;
    fn FreeLibrary(hLibModule: HMODULE) -> i32;
    fn GetFileAttributesW(lpFileName: *const u16) -> u32;
    fn MoveFileExW(lpExistingFileName: *const u16, lpNewFileName: *const u16, dwFlags: u32)
        -> i32;
    fn VirtualProtect(
        lpAddress: *const c_void,
        dwSize: usize,
        flNewProtect: u32,
        lpflOldProtect: *mut u32,
    ) -> i32;
    fn FlushInstructionCache(hProcess: HANDLE, lpBaseAddress: *const c_void, dwSize: usize) -> i32;
    fn GetTickCount64() -> u64;
    fn CreateFileW(
        lpFileName: *const u16,
        dwDesiredAccess: u32,
        dwShareMode: u32,
        lpSecurityAttributes: *const c_void,
        dwCreationDisposition: u32,
        dwFlagsAndAttributes: u32,
        hTemplateFile: HANDLE,
    ) -> HANDLE;
    fn WriteFile(
        hFile: HANDLE,
        lpBuffer: *const u8,
        nNumberOfBytesToWrite: u32,
        lpNumberOfBytesWritten: *mut u32,
        lpOverlapped: *mut c_void,
    ) -> i32;
    fn FlushFileBuffers(hFile: HANDLE) -> i32;
    fn CloseHandle(hObject: HANDLE) -> i32;
    fn SetEnvironmentVariableW(lpName: *const u16, lpValue: *const u16) -> i32;
    fn GetModuleHandleExW(dwFlags: u32, lpModuleName: *const u16, phModule: *mut HMODULE) -> i32;
    fn GetModuleFileNameW(hModule: HMODULE, lpFilename: *mut u16, nSize: u32) -> u32;
}

// ============================================================================
// C SEH Guard FFI (`pc_mods_seh.c`)
// ============================================================================

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct SehResult {
    pub caught: u32,
    pub exception_code: u32,
    pub exception_addr: u64,
}

type SehThunk = unsafe extern "C" fn(*mut c_void);

unsafe extern "C" {
    fn gta6_mod_seh_call(thunk: SehThunk, ctx: *mut c_void, out: *mut SehResult);
    fn gta6_mod_seh_memcpy(
        dst: *mut c_void,
        src: *const c_void,
        len: usize,
        out: *mut SehResult,
    ) -> u32;
}

// ============================================================================
// C ABI Types (exact match with `mods_sdk/snap_mod_api.h`)
// ============================================================================

pub const GTA6_MOD_OK: i32 = 0;
pub const GTA6_MOD_ERR_INVALID_ARG: i32 = -1;
pub const GTA6_MOD_ERR_OUT_OF_RANGE: i32 = -2;
pub const GTA6_MOD_ERR_PROTECTED_RVA: i32 = -3;
pub const GTA6_MOD_ERR_ACCESS_FAULT: i32 = -4;
pub const GTA6_MOD_ERR_INTERNAL: i32 = -6;
pub const GTA6_MOD_ERR_UNSUPPORTED: i32 = -7;

pub type Gta6ModHandle = u64;
pub type Gta6ModTickFn = unsafe extern "C" fn(*mut c_void, f64);
pub type Gta6ModPostUpscaleFn = unsafe extern "C" fn(*mut c_void, *const c_void);
pub type Gta6ModXInputFilterFn = crate::pc_input::XInputFilterFn;
type Gta6ModGetInfoFn = unsafe extern "C" fn(*mut Gta6ModInfoV1) -> i32;
type Gta6ModStartFn = unsafe extern "C" fn(*const Gta6ModHostApiV1) -> i32;
type Gta6ModStopFn = unsafe extern "C" fn();
type Gta6ModOnWorldReadyFn = unsafe extern "C" fn();
type WsStartFn = unsafe extern "C" fn(*const u16) -> u8;
type ViseBootstrapFn = unsafe extern "C" fn(*const u16);
type SetGameImageFn = unsafe extern "C" fn(usize, usize);

#[derive(Clone, Copy)]
enum ModStartKind {
    Gta6Abi(Gta6ModStartFn),
    WsLifecycle(WsStartFn),
    ViseLifecycle(ViseBootstrapFn),
    ViceHookHost,
}

unsafe extern "C" fn noop_mod_stop() {}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Gta6ModInfoV1 {
    pub struct_size: u32,
    pub abi_version: u32,
    pub mod_id: *const c_char,
    pub name: *const c_char,
    pub version: *const c_char,
    pub author: *const c_char,
    pub flags: u32,
    pub reserved: u32,
}

#[repr(C)]
pub struct Gta6ModHostApiV1 {
    pub struct_size: u32,
    pub abi_version: u32,
    pub host_ctx: *mut c_void,
    pub game_base: usize,
    pub game_image_size: usize,
    pub game_build: *const c_char,
    pub snap_version: *const c_char,
    pub log_utf8: unsafe extern "C" fn(*mut c_void, i32, *const c_char),
    pub get_mod_dir_utf8: unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> i32,
    pub get_mod_config_dir_utf8: unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> i32,
    pub rva_read_safe: unsafe extern "C" fn(*mut c_void, u32, *mut c_void, usize) -> i32,
    pub rva_write_safe: unsafe extern "C" fn(*mut c_void, u32, *const c_void, usize) -> i32,
    pub hook_install: unsafe extern "C" fn(
        *mut c_void,
        u32,
        *mut c_void,
        *mut *mut c_void,
        *mut Gta6ModHandle,
    ) -> i32,
    pub hook_remove: unsafe extern "C" fn(*mut c_void, Gta6ModHandle) -> i32,
    pub register_tick_cb:
        unsafe extern "C" fn(*mut c_void, Option<Gta6ModTickFn>, *mut c_void, *mut Gta6ModHandle) -> i32,
    pub unregister_tick_cb: unsafe extern "C" fn(*mut c_void, Gta6ModHandle) -> i32,
    pub is_3d_world_active: unsafe extern "C" fn(*mut c_void) -> u32,
    pub get_local_ped_ptr: unsafe extern "C" fn(*mut c_void) -> usize,
    pub get_game_hwnd: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    pub is_rva_protected: unsafe extern "C" fn(*mut c_void, u32, usize) -> u32,
}

/// Extended ABI v2 Host API table (strict prefix-compatible with `Gta6ModHostApiV1`).
#[repr(C)]
pub struct Gta6ModHostApiV2 {
    pub v1: Gta6ModHostApiV1,
    pub register_post_upscale_cb: unsafe extern "C" fn(
        *mut c_void,
        Option<Gta6ModPostUpscaleFn>,
        *mut c_void,
        *mut Gta6ModHandle,
    ) -> i32,
    pub unregister_post_upscale_cb: unsafe extern "C" fn(*mut c_void, Gta6ModHandle) -> i32,
    pub register_xinput_filter_cb: unsafe extern "C" fn(
        *mut c_void,
        Option<Gta6ModXInputFilterFn>,
        *mut c_void,
        *mut Gta6ModHandle,
    ) -> i32,
    pub unregister_xinput_filter_cb: unsafe extern "C" fn(*mut c_void, Gta6ModHandle) -> i32,
}

// ============================================================================
// Protected RVA Denylist (`pe_relinker` table + PE headers + `.gta6pc`)
// ============================================================================

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtectedRvaRange {
    pub rva: u32,
    pub len: u32,
}

static PROTECTED_RVAS_PTR: AtomicUsize = AtomicUsize::new(0);
static PROTECTED_RVAS_LEN: AtomicUsize = AtomicUsize::new(0);

/// Checks if `[rva, rva + len)` overlaps any range in a sorted slice of `ProtectedRvaRange`.
/// Always treats the PE header `[0, 0x1000)` as protected.
pub fn ranges_overlap_protected(ranges: &[ProtectedRvaRange], rva: u32, len: usize) -> bool {
    if len == 0 {
        return false;
    }
    let end = (rva as u64).saturating_add(len as u64);
    if (rva as u64) < 0x1000 {
        return true;
    }
    if ranges.is_empty() {
        return false;
    }
    // Binary search for the first range whose `rva >= end`, then inspect preceding candidate(s).
    let idx = ranges.partition_point(|x| (x.rva as u64) < end);
    if idx == 0 {
        return false;
    }
    // Walk backward from `idx - 1` (usually 1 step because ranges are sorted and merged).
    let mut i = idx;
    while i > 0 {
        i -= 1;
        let r = ranges[i];
        let r_start = r.rva as u64;
        let r_end = r_start.saturating_add(r.len as u64);
        if r_end > rva as u64 && r_start < end {
            return true;
        }
        // Because ranges are merged/disjoint, once r_end <= rva no earlier range can overlap.
        if r_end <= rva as u64 {
            break;
        }
    }
    false
}

pub fn is_rva_range_protected(rva: u32, len: usize) -> bool {
    let ptr = PROTECTED_RVAS_PTR.load(Ordering::Acquire) as *const ProtectedRvaRange;
    let cnt = PROTECTED_RVAS_LEN.load(Ordering::Acquire);
    let slice = if ptr.is_null() || cnt == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, cnt) }
    };
    ranges_overlap_protected(slice, rva, len)
}

fn protected_rva_count() -> usize {
    PROTECTED_RVAS_LEN.load(Ordering::Acquire)
}

// ============================================================================
// Pure Rust RFC 8259 JSON Parser & Deterministic Pretty Serializer
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            JsonValue::Object(m) => Some(m),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            JsonValue::Array(a) => Some(a),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_i64(&self) -> Option<i64> {
        match self {
            JsonValue::Int(n) => Some(*n),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
        Self {
            bytes: stripped.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_root(mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        let val = self.parse_value(0)?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(format!("trailing bytes at offset {}", self.pos));
        }
        Ok(val)
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".to_owned());
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err("unexpected end of JSON".to_owned());
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => self.parse_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.parse_literal(b"false", JsonValue::Bool(false)),
            b'n' => self.parse_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_int(),
            _ => Err(format!("unexpected byte 0x{b:02x} at offset {}", self.pos)),
        }
    }

    fn parse_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at offset {}", self.pos))
        }
    }

    fn parse_int(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at offset {start}")),
        }
        if self.pos == digits_start {
            return Err(format!("empty number at offset {start}"));
        }
        if matches!(self.peek(), Some(b'.' | b'e' | b'E')) {
            return Err(format!("floating-point numbers are not supported at offset {start}"));
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in number".to_owned())?;
        let n = s
            .parse::<i64>()
            .map_err(|_| format!("integer out of i64 range at offset {start}"))?;
        Ok(JsonValue::Int(n))
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\uXXXX escape".to_owned());
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid UTF-8 in \\uXXXX escape".to_owned())?;
        self.pos += 4;
        u16::from_str_radix(s, 16).map_err(|_| format!("invalid hex escape \\u{s}"))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at offset {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(format!("unescaped control char 0x{b:02x} in string"));
            }
            if b == b'\\' {
                self.pos += 1;
                let Some(esc) = self.peek() else {
                    return Err("truncated escape sequence".to_owned());
                };
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let u1 = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&u1) {
                            if !self.bytes[self.pos..].starts_with(b"\\u") {
                                return Err("unpaired high surrogate".to_owned());
                            }
                            self.pos += 2;
                            let u2 = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&u2) {
                                return Err("invalid low surrogate".to_owned());
                            }
                            let cp = 0x10000
                                + (((u1 as u32 - 0xD800) << 10) | (u2 as u32 - 0xDC00));
                            let ch = char::from_u32(cp)
                                .ok_or_else(|| "invalid unicode scalar".to_owned())?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&u1) {
                            return Err("unexpected low surrogate".to_owned());
                        } else {
                            let ch = char::from_u32(u1 as u32)
                                .ok_or_else(|| "invalid unicode scalar".to_owned())?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(format!("unknown escape \\{}", esc as char)),
                }
            } else {
                let rest = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid UTF-8 in string".to_owned())?;
                let ch = rest.chars().next().ok_or_else(|| "unexpected EOF".to_owned())?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated string".to_owned())
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let v = self.parse_value(depth)?;
            items.push(v);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected ',' or ']' at offset {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let k = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' after key at offset {}", self.pos));
            }
            self.pos += 1;
            let v = self.parse_value(depth)?;
            map.insert(k, v);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(format!("expected ',' or '}}' at offset {}", self.pos)),
            }
        }
    }
}

pub fn parse_json(input: &str) -> Result<JsonValue, String> {
    JsonParser::new(input).parse_root()
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_json_indent(out: &mut String, val: &JsonValue, indent: usize) {
    match val {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Int(n) => out.push_str(&n.to_string()),
        JsonValue::Str(s) => push_json_escaped(out, s),
        JsonValue::Array(arr) => {
            if arr.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in arr.iter().enumerate() {
                for _ in 0..indent + 2 {
                    out.push(' ');
                }
                format_json_indent(out, item, indent + 2);
                if i + 1 < arr.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let len = map.len();
            for (i, (k, v)) in map.iter().enumerate() {
                for _ in 0..indent + 2 {
                    out.push(' ');
                }
                push_json_escaped(out, k);
                out.push_str(": ");
                format_json_indent(out, v, indent + 2);
                if i + 1 < len {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push('}');
        }
    }
}

pub fn serialize_json_pretty(val: &JsonValue) -> String {
    let mut out = String::with_capacity(512);
    format_json_indent(&mut out, val, 0);
    out.push('\n');
    out
}

// ============================================================================
// Pure Rust FIPS 180-4 SHA-256 (for `last_entry_sha256` audit)
// ============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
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
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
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

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let blk = self.buf;
                Self::compress(&mut self.state, &blk);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let blk: [u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.state, &blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.saturating_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            let rem = 64 - self.buf_len;
            self.update(&pad[..rem]);
        }
        let pad = [0u8; 56];
        let rem = 56 - self.buf_len;
        if rem > 0 {
            self.update(&pad[..rem]);
        }
        self.update(&bit_len.to_be_bytes());
        let mut s = String::with_capacity(64);
        for w in self.state {
            s.push_str(&format!("{w:08x}"));
        }
        s
    }
}

fn sha256_file_hex(file: &mut File) -> Result<String, String> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| format!("seek failed: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("read failed: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

// ============================================================================
// Version & Game-Build Matching
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NumericVersion {
    pub parts: [u32; 4],
    pub count: u8,
}

impl NumericVersion {
    pub fn parse_semver(s: &str) -> Option<Self> {
        let core = s.split(['-', '+']).next()?.trim();
        let segs: Vec<&str> = core.split('.').collect();
        if segs.len() != 3 {
            return None;
        }
        let mut parts = [0u32; 4];
        for (i, seg) in segs.iter().enumerate() {
            if seg.is_empty() || (seg.len() > 1 && seg.starts_with('0')) {
                return None;
            }
            parts[i] = seg.parse::<u32>().ok()?;
        }
        Some(Self { parts, count: 3 })
    }

    pub fn parse_dotted(s: &str) -> Option<Self> {
        let core = s.split(['-', '+']).next()?.trim();
        let segs: Vec<&str> = core.split('.').collect();
        if segs.is_empty() || segs.len() > 4 {
            return None;
        }
        let mut parts = [0u32; 4];
        for (i, seg) in segs.iter().enumerate() {
            if seg.is_empty() {
                return None;
            }
            parts[i] = seg.parse::<u32>().ok()?;
        }
        Some(Self {
            parts,
            count: segs.len() as u8,
        })
    }
}

/// Evaluates version/build requirement expressions such as:
/// - `"1.0.2.1"` (exact match)
/// - `"1.0.2.*"` (prefix wildcard)
/// - `">=1.0.2.1 <1.0.3.0"` or `">=1.0.0, <2.0.0"` (all clauses must hold)
pub fn version_matches_spec(current: &str, spec: &str) -> Result<bool, String> {
    let cur = NumericVersion::parse_dotted(current)
        .ok_or_else(|| format!("invalid current version '{current}'"))?;
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty version specification".to_owned());
    }
    if trimmed == "*" {
        return Ok(true);
    }
    let clauses: Vec<&str> = trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .collect();
    if clauses.is_empty() {
        return Err("empty version specification".to_owned());
    }
    for clause in clauses {
        if let Some(prefix) = clause.strip_suffix(".*") {
            let p = NumericVersion::parse_dotted(prefix)
                .ok_or_else(|| format!("invalid wildcard spec '{clause}'"))?;
            for i in 0..(p.count as usize) {
                if cur.parts[i] != p.parts[i] {
                    return Ok(false);
                }
            }
            continue;
        }
        let (op, rhs) = if let Some(r) = clause.strip_prefix(">=") {
            (">=", r)
        } else if let Some(r) = clause.strip_prefix("<=") {
            ("<=", r)
        } else if let Some(r) = clause.strip_prefix("==") {
            ("==", r)
        } else if let Some(r) = clause.strip_prefix("!=") {
            ("!=", r)
        } else if let Some(r) = clause.strip_prefix('>') {
            (">", r)
        } else if let Some(r) = clause.strip_prefix('<') {
            ("<", r)
        } else if let Some(r) = clause.strip_prefix('=') {
            ("==", r)
        } else {
            ("==", clause)
        };
        let target = NumericVersion::parse_dotted(rhs)
            .ok_or_else(|| format!("invalid version clause '{clause}'"))?;
        let ok = match op {
            ">=" => cur.parts >= target.parts,
            "<=" => cur.parts <= target.parts,
            ">" => cur.parts > target.parts,
            "<" => cur.parts < target.parts,
            "!=" => cur.parts != target.parts,
            "==" => cur.parts == target.parts,
            _ => false,
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

// ============================================================================
// Manifest Schema v1 & Validation
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModLoadStage {
    Early,
    PostInit,
    OnWorldReady,
}

impl ModLoadStage {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "early" => Some(Self::Early),
            "post_init" => Some(Self::PostInit),
            "on_world_ready" => Some(Self::OnWorldReady),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Early => "early",
            Self::PostInit => "post_init",
            Self::OnWorldReady => "on_world_ready",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModDependency {
    pub id: String,
    pub version_req: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub entry: String,
    pub api_version: u32,
    pub game_build: String,
    pub load_stage: ModLoadStage,
    pub load_order: i32,
    pub dependencies: Vec<ModDependency>,
    pub conflicts: Vec<String>,
    pub icon: Option<String>,
    pub license: Option<String>,
    pub supports_hot_stop: bool,
    pub supports_hot_unload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub code: &'static str,
    pub message: String,
}

impl ValidationError {
    fn new(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code,
            message: msg.into(),
        }
    }
}

pub fn is_valid_mod_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 64 {
        return false;
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    !RESERVED_MOD_IDS.contains(&lower.as_str())
}

fn validate_safe_text(s: &str, max_chars: usize, allow_empty: bool) -> bool {
    let count = s.chars().count();
    if (!allow_empty && count == 0) || count > max_chars {
        return false;
    }
    !s.chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r' && c != '\t')
}

/// Validates a relative path inside a mod directory (`entry` or `icon`), rejecting path traversal,
/// absolute/drive/UNC prefixes, empty segments, and control characters.
pub fn validate_relative_mod_path(rel: &str, required_ext: &str) -> Result<Vec<String>, ValidationError> {
    if rel.is_empty() || rel.len() > 240 {
        return Err(ValidationError::new(
            "ERR_ENTRY_PATH_ESCAPE",
            "relative path empty or exceeds 240 bytes",
        ));
    }
    if rel.starts_with('/')
        || rel.starts_with('\\')
        || rel.contains(':')
        || rel.chars().any(|c| c.is_control())
    {
        return Err(ValidationError::new(
            "ERR_ENTRY_PATH_ESCAPE",
            format!("illegal absolute/drive/control path '{rel}'"),
        ));
    }
    let mut segs = Vec::new();
    for seg in rel.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ValidationError::new(
                "ERR_ENTRY_PATH_ESCAPE",
                format!("path traversal or empty segment in '{rel}'"),
            ));
        }
        if seg.ends_with(' ') || seg.ends_with('.') {
            return Err(ValidationError::new(
                "ERR_ENTRY_PATH_ESCAPE",
                format!("illegal trailing dot/space segment in '{rel}'"),
            ));
        }
        segs.push(seg.to_owned());
    }
    if !rel.to_ascii_lowercase().ends_with(required_ext) {
        return Err(ValidationError::new(
            "ERR_ENTRY_PATH_ESCAPE",
            format!("path '{rel}' must end with '{required_ext}'"),
        ));
    }
    Ok(segs)
}

pub fn parse_and_validate_manifest(
    dir_name: &str,
    json_text: &str,
    current_build: &str,
) -> Result<ModManifest, ValidationError> {
    if !is_valid_mod_id(dir_name) {
        return Err(ValidationError::new(
            "ERR_ID_MISMATCH",
            format!("invalid mod directory name '{dir_name}'"),
        ));
    }
    let root = parse_json(json_text)
        .map_err(|e| ValidationError::new("ERR_MANIFEST_JSON_INVALID", e))?;
    let obj = root.as_object().ok_or_else(|| {
        ValidationError::new("ERR_MANIFEST_JSON_INVALID", "root must be a JSON object")
    })?;

    let schema_version = obj
        .get("schema_version")
        .and_then(JsonValue::as_i64)
        .ok_or_else(|| {
            ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing integer schema_version")
        })?;
    if schema_version != MOD_SCHEMA_VERSION as i64 {
        return Err(ValidationError::new(
            "ERR_SCHEMA_UNSUPPORTED",
            format!("unsupported schema_version {schema_version} (expected {MOD_SCHEMA_VERSION})"),
        ));
    }

    let id = obj
        .get("id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing string id"))?;
    if !is_valid_mod_id(id) || id != dir_name {
        return Err(ValidationError::new(
            "ERR_ID_MISMATCH",
            format!("manifest id '{id}' does not match directory '{dir_name}'"),
        ));
    }

    let name = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing string name"))?;
    if !validate_safe_text(name, 64, false) {
        return Err(ValidationError::new(
            "ERR_MANIFEST_JSON_INVALID",
            "invalid name (must be 1..=64 chars without control chars)",
        ));
    }

    let version = obj
        .get("version")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing string version")
        })?;
    if NumericVersion::parse_semver(version).is_none() {
        return Err(ValidationError::new(
            "ERR_MANIFEST_JSON_INVALID",
            format!("invalid SemVer version '{version}'"),
        ));
    }

    let author = obj
        .get("author")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing string author")
        })?;
    if !validate_safe_text(author, 64, false) {
        return Err(ValidationError::new(
            "ERR_MANIFEST_JSON_INVALID",
            "invalid author (must be 1..=64 chars)",
        ));
    }

    let description = match obj.get("description") {
        None | Some(JsonValue::Null) => String::new(),
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ValidationError::new("ERR_MANIFEST_JSON_INVALID", "description must be a string")
            })?;
            if !validate_safe_text(s, 512, true) {
                return Err(ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    "description exceeds 512 chars or contains illegal control chars",
                ));
            }
            s.to_owned()
        }
    };

    let entry = obj
        .get("entry")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing string entry"))?;
    let _ = validate_relative_mod_path(entry, ".dll")?;

    let api_version = obj
        .get("api_version")
        .and_then(JsonValue::as_i64)
        .ok_or_else(|| {
            ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing integer api_version")
        })?;
    if api_version < MOD_ABI_VERSION as i64 || api_version > MOD_ABI_VERSION_MAX as i64 {
        return Err(ValidationError::new(
            "ERR_API_VERSION_UNSUPPORTED",
            format!(
                "unsupported api_version {api_version} (expected {MOD_ABI_VERSION}..={MOD_ABI_VERSION_MAX})"
            ),
        ));
    }

    let game_build = obj
        .get("game_build")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            ValidationError::new("ERR_MANIFEST_JSON_INVALID", "missing string game_build")
        })?;
    let build_ok = version_matches_spec(current_build, game_build)
        .map_err(|e| ValidationError::new("ERR_MANIFEST_JSON_INVALID", e))?;
    if !build_ok {
        return Err(ValidationError::new(
            "ERR_GAME_BUILD_MISMATCH",
            format!("mod requires game_build '{game_build}', current is '{current_build}'"),
        ));
    }

    let load_stage = match obj.get("load_stage") {
        None | Some(JsonValue::Null) => ModLoadStage::PostInit,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ValidationError::new("ERR_MANIFEST_JSON_INVALID", "load_stage must be a string")
            })?;
            ModLoadStage::parse(s).ok_or_else(|| {
                ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    format!("invalid load_stage '{s}'"),
                )
            })?
        }
    };

    let load_order = match obj.get("load_order") {
        None | Some(JsonValue::Null) => 0,
        Some(v) => {
            let n = v.as_i64().ok_or_else(|| {
                ValidationError::new("ERR_MANIFEST_JSON_INVALID", "load_order must be an integer")
            })?;
            if !(-1000..=1000).contains(&n) {
                return Err(ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    format!("load_order {n} out of range [-1000, 1000]"),
                ));
            }
            n as i32
        }
    };

    let mut dependencies = Vec::new();
    if let Some(dep_val) = obj.get("dependencies")
        && !matches!(dep_val, JsonValue::Null)
    {
        let arr = dep_val.as_array().ok_or_else(|| {
            ValidationError::new("ERR_MANIFEST_JSON_INVALID", "dependencies must be an array")
        })?;
        for item in arr {
            let dobj = item.as_object().ok_or_else(|| {
                ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    "dependency item must be an object",
                )
            })?;
            let dep_id = dobj
                .get("id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    ValidationError::new(
                        "ERR_MANIFEST_JSON_INVALID",
                        "dependency missing string id",
                    )
                })?;
            if !is_valid_mod_id(dep_id) {
                return Err(ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    format!("invalid dependency id '{dep_id}'"),
                ));
            }
            let version_req = match dobj.get("version") {
                None | Some(JsonValue::Null) => None,
                Some(vv) => {
                    let vs = vv.as_str().ok_or_else(|| {
                        ValidationError::new(
                            "ERR_MANIFEST_JSON_INVALID",
                            "dependency version must be a string",
                        )
                    })?;
                    let _ = version_matches_spec("0.0.0", vs)
                        .map_err(|e| ValidationError::new("ERR_MANIFEST_JSON_INVALID", e))?;
                    Some(vs.to_owned())
                }
            };
            dependencies.push(ModDependency {
                id: dep_id.to_owned(),
                version_req,
            });
        }
    }

    let mut conflicts = Vec::new();
    if let Some(conf_val) = obj.get("conflicts")
        && !matches!(conf_val, JsonValue::Null)
    {
        let arr = conf_val.as_array().ok_or_else(|| {
            ValidationError::new("ERR_MANIFEST_JSON_INVALID", "conflicts must be an array")
        })?;
        for item in arr {
            let cid = item.as_str().ok_or_else(|| {
                ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    "conflict entry must be a string",
                )
            })?;
            if !is_valid_mod_id(cid) {
                return Err(ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    format!("invalid conflict id '{cid}'"),
                ));
            }
            conflicts.push(cid.to_owned());
        }
    }

    let icon = match obj.get("icon") {
        None | Some(JsonValue::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ValidationError::new("ERR_MANIFEST_JSON_INVALID", "icon must be a string")
            })?;
            let _ = validate_relative_mod_path(s, ".png")?;
            Some(s.to_owned())
        }
    };

    let license = match obj.get("license") {
        None | Some(JsonValue::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ValidationError::new("ERR_MANIFEST_JSON_INVALID", "license must be a string")
            })?;
            if !validate_safe_text(s, 64, true) {
                return Err(ValidationError::new(
                    "ERR_MANIFEST_JSON_INVALID",
                    "invalid license string",
                ));
            }
            Some(s.to_owned())
        }
    };

    let supports_hot_stop = match obj.get("supports_hot_stop") {
        None | Some(JsonValue::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            ValidationError::new(
                "ERR_MANIFEST_JSON_INVALID",
                "supports_hot_stop must be a bool",
            )
        })?,
    };
    let supports_hot_unload = match obj.get("supports_hot_unload") {
        None | Some(JsonValue::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            ValidationError::new(
                "ERR_MANIFEST_JSON_INVALID",
                "supports_hot_unload must be a bool",
            )
        })?,
    };

    Ok(ModManifest {
        schema_version: MOD_SCHEMA_VERSION,
        id: id.to_owned(),
        name: name.to_owned(),
        version: version.to_owned(),
        author: author.to_owned(),
        description,
        entry: entry.to_owned(),
        api_version: MOD_ABI_VERSION,
        game_build: game_build.to_owned(),
        load_stage,
        load_order,
        dependencies,
        conflicts,
        icon,
        license,
        supports_hot_stop,
        supports_hot_unload,
    })
}

#[derive(Debug, Clone, Default)]
struct PartialModMeta {
    name: Option<String>,
    version: Option<String>,
    author: Option<String>,
    description: Option<String>,
    license: Option<String>,
    load_stage: Option<String>,
    supports_hot_stop: bool,
}

fn extract_partial_manifest_meta(json_text: &str) -> PartialModMeta {
    let Ok(root) = parse_json(json_text) else {
        return PartialModMeta::default();
    };
    let Some(obj) = root.as_object() else {
        return PartialModMeta::default();
    };
    let get_s = |k: &str, max_chars: usize| -> Option<String> {
        let s = obj.get(k)?.as_str()?.trim();
        if s.is_empty() {
            return None;
        }
        Some(sanitize_ui_text(s, max_chars))
    };
    PartialModMeta {
        name: get_s("name", 64),
        version: get_s("version", 32),
        author: get_s("author", 48),
        description: get_s("description", 256),
        license: get_s("license", 48),
        load_stage: get_s("load_stage", 24),
        supports_hot_stop: obj
            .get("supports_hot_stop")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
    }
}

/// Sanitizes untrusted UTF-8 text from `mod.json` for safe rendering in GTA VI's CJK font:
/// - Replaces missing CJK glyphs `「` / `」` with proven `“` / `”`
/// - Strips ASCII control characters (preserving `\n` when needed via caller)
/// - Truncates cleanly on char boundaries to `max_chars`.
pub fn sanitize_ui_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars * 3));
    let mut count = 0usize;
    for ch in raw.chars() {
        if count >= max_chars {
            out.push_str("...");
            break;
        }
        let mapped = match ch {
            '「' => '“',
            '」' => '”',
            '\0' | '\r' => continue,
            '\t' | '\n' => ' ',
            c if (c as u32) < 0x20 => continue,
            c => c,
        };
        out.push(mapped);
        count += 1;
    }
    out.trim().to_owned()
}

// ============================================================================
// Filesystem Security (Reparse Points, Canonical Containment, PE64 Validation)
// ============================================================================

fn to_wide_z(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn is_reparse_point(path: &Path) -> bool {
    let w = to_wide_z(path.as_os_str());
    let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

pub fn validate_pe64_dll_bytes(bytes: &[u8]) -> Result<(), ValidationError> {
    if bytes.len() < 0x40 {
        return Err(ValidationError::new(
            "ERR_ENTRY_NOT_PE64",
            "entry DLL smaller than DOS header",
        ));
    }
    if bytes[0] != b'M' || bytes[1] != b'Z' {
        return Err(ValidationError::new(
            "ERR_ENTRY_NOT_PE64",
            "missing MZ DOS signature",
        ));
    }
    let lfanew = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    if lfanew < 0x40 || lfanew.saturating_add(24) > bytes.len() {
        return Err(ValidationError::new(
            "ERR_ENTRY_NOT_PE64",
            "invalid PE header offset e_lfanew",
        ));
    }
    if &bytes[lfanew..lfanew + 4] != b"PE\0\0" {
        return Err(ValidationError::new(
            "ERR_ENTRY_NOT_PE64",
            "missing PE\\0\\0 signature",
        ));
    }
    let machine = u16::from_le_bytes([bytes[lfanew + 4], bytes[lfanew + 5]]);
    if machine != 0x8664 {
        return Err(ValidationError::new(
            "ERR_ENTRY_NOT_PE64",
            format!("PE machine 0x{machine:04x} is not x64 (0x8664)"),
        ));
    }
    let chars = u16::from_le_bytes([bytes[lfanew + 22], bytes[lfanew + 23]]);
    if (chars & 0x2000) == 0 {
        return Err(ValidationError::new(
            "ERR_ENTRY_NOT_PE64",
            "PE image does not have IMAGE_FILE_DLL characteristic",
        ));
    }
    Ok(())
}

fn validate_pe64_dll_file(file: &mut File) -> Result<(), ValidationError> {
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|e| ValidationError::new("ERR_ENTRY_MISSING", format!("seek failed: {e}")))?;
    let mut header = vec![0u8; 4096];
    let n = file
        .read(&mut header)
        .map_err(|e| ValidationError::new("ERR_ENTRY_MISSING", format!("read failed: {e}")))?;
    header.truncate(n);
    validate_pe64_dll_bytes(&header)
}

/// Pure-Rust static PE64 export table reader (zero `LoadLibraryExW`, zero code execution).
/// Returns `true` iff the file is a valid PE32+ x64 DLL exporting every symbol in `required`.
pub fn pe64_file_has_exports(path: &Path, required: &[&str]) -> bool {
    use std::io::Seek;
    if required.is_empty() {
        return true;
    }
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut hdr = vec![0u8; 4096];
    let Ok(n) = f.read(&mut hdr) else {
        return false;
    };
    hdr.truncate(n);
    if validate_pe64_dll_bytes(&hdr).is_err() {
        return false;
    }
    let lfanew = u32::from_le_bytes([hdr[0x3c], hdr[0x3d], hdr[0x3e], hdr[0x3f]]) as usize;
    let coff = lfanew + 4;
    if coff + 20 > hdr.len() {
        return false;
    }
    let num_sec = u16::from_le_bytes([hdr[coff + 2], hdr[coff + 3]]) as usize;
    let opt_sz = u16::from_le_bytes([hdr[coff + 16], hdr[coff + 17]]) as usize;
    let opt = coff + 20;
    if opt + 120 > hdr.len() || opt_sz < 120 {
        return false;
    }
    let magic = u16::from_le_bytes([hdr[opt], hdr[opt + 1]]);
    if magic != 0x020b {
        return false;
    }
    let exp_rva = u32::from_le_bytes([hdr[opt + 112], hdr[opt + 113], hdr[opt + 114], hdr[opt + 115]]);
    let exp_sz = u32::from_le_bytes([hdr[opt + 116], hdr[opt + 117], hdr[opt + 118], hdr[opt + 119]]);
    if exp_rva == 0 || exp_sz < 40 {
        return false;
    }

    let sec_tbl = opt + opt_sz;
    if sec_tbl + num_sec.saturating_mul(40) > hdr.len() {
        // Re-read larger header if PE has many sections.
        let need = sec_tbl + num_sec.saturating_mul(40);
        if need > 65536 || f.seek(std::io::SeekFrom::Start(0)).is_err() {
            return false;
        }
        hdr.resize(need, 0);
        if f.read_exact(&mut hdr).is_err() {
            return false;
        }
    }
    let mut secs: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(num_sec);
    for i in 0..num_sec {
        let so = sec_tbl + i * 40;
        let vs = u32::from_le_bytes([hdr[so + 8], hdr[so + 9], hdr[so + 10], hdr[so + 11]]);
        let va = u32::from_le_bytes([hdr[so + 12], hdr[so + 13], hdr[so + 14], hdr[so + 15]]);
        let rs = u32::from_le_bytes([hdr[so + 16], hdr[so + 17], hdr[so + 18], hdr[so + 19]]);
        let rp = u32::from_le_bytes([hdr[so + 20], hdr[so + 21], hdr[so + 22], hdr[so + 23]]);
        secs.push((va, vs.max(rs), rp, rs));
    }
    let rva_to_off = |rva: u32| -> Option<u64> {
        for &(va, span, rp, rs) in &secs {
            if rva >= va && rva < va.saturating_add(span) {
                let d = rva - va;
                if d < rs {
                    return Some(u64::from(rp.saturating_add(d)));
                }
            }
        }
        None
    };

    let Some(exp_off) = rva_to_off(exp_rva) else {
        return false;
    };
    let mut exp_dir = [0u8; 40];
    if f.seek(std::io::SeekFrom::Start(exp_off)).is_err() || f.read_exact(&mut exp_dir).is_err() {
        return false;
    }
    let num_names = u32::from_le_bytes([exp_dir[24], exp_dir[25], exp_dir[26], exp_dir[27]]) as usize;
    let aon_rva = u32::from_le_bytes([exp_dir[32], exp_dir[33], exp_dir[34], exp_dir[35]]);
    if num_names == 0 || num_names > 8192 {
        return false;
    }
    let Some(aon_off) = rva_to_off(aon_rva) else {
        return false;
    };
    let mut aon_buf = vec![0u8; num_names * 4];
    if f.seek(std::io::SeekFrom::Start(aon_off)).is_err() || f.read_exact(&mut aon_buf).is_err() {
        return false;
    }

    let mut found = vec![false; required.len()];
    let mut name_buf = [0u8; 64];
    for i in 0..num_names {
        let nrva = u32::from_le_bytes([
            aon_buf[i * 4],
            aon_buf[i * 4 + 1],
            aon_buf[i * 4 + 2],
            aon_buf[i * 4 + 3],
        ]);
        let Some(noff) = rva_to_off(nrva) else {
            continue;
        };
        if f.seek(std::io::SeekFrom::Start(noff)).is_err() {
            continue;
        }
        let Ok(nr) = f.read(&mut name_buf) else {
            continue;
        };
        let end = name_buf[..nr].iter().position(|&b| b == 0).unwrap_or(nr);
        if let Ok(sym) = std::str::from_utf8(&name_buf[..end]) {
            for (ri, &req) in required.iter().enumerate() {
                if sym == req {
                    found[ri] = true;
                }
            }
            if found.iter().all(|&x| x) {
                return true;
            }
        }
    }
    found.iter().all(|&x| x)
}

fn is_known_rpf9_hijacker_dll(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("WardrobeStudioArchives.dll"))
}

/// Checks whether `<vise_root>/plugins/` contains any `.asi`/`.dll` plugin exporting
/// `vise_plugin_start_early` (pure static PE export scan, zero `LoadLibraryExW`).
fn vise_dir_has_early_plugins(vise_root: &Path) -> bool {
    let plugins_dir = vise_root.join("plugins");
    if is_reparse_point(&plugins_dir) || !plugins_dir.is_dir() {
        return false;
    }
    let Ok(rd) = fs::read_dir(&plugins_dir) else {
        return false;
    };
    let mut files: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    files.sort();
    for p in files.into_iter().take(64) {
        if is_reparse_point(&p) || !p.is_file() {
            continue;
        }
        let is_bin = p
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("asi") || e.eq_ignore_ascii_case("dll"));
        if is_bin && pe64_file_has_exports(&p, &["vise_plugin_start_early"]) {
            return true;
        }
    }
    false
}

/// Fail-closed static auto-discovery for standalone native lifecycle mod folders (without `mod.json`)
/// that contain an x64 PE DLL exporting either:
/// - `ws_start` + `ws_stop`,
/// - `vise_core_bootstrap` + `vise_core_shutdown` (VISE core runtime entrypoint), or
/// - `scriptRegister` + `nativeCall` + `getGameBase` (standalone ViceHook host, ONLY when no
///   VISE core or `ws_start` host is present in the folder so sibling `.asi` plugins are never
///   double-loaded)
/// within depth <= 2, zero reparse points, canonical containment, and zero `LoadLibraryExW`.
fn discover_standalone_lifecycle_mod(
    dir_name: &str,
    mod_dir: &Path,
) -> Option<(ModManifest, PathBuf, String, &'static str)> {
    if is_reparse_point(mod_dir) {
        return None;
    }
    let mut candidates: Vec<(usize, String)> = Vec::new();
    let collect_dir = |base: &Path, rel_prefix: &str, depth: usize, out: &mut Vec<(usize, String)>| {
        let Ok(rd) = fs::read_dir(base) else {
            return;
        };
        let mut items: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
        items.sort();
        for p in items {
            if out.len() >= 48 || is_reparse_point(&p) {
                continue;
            }
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let rel = if rel_prefix.is_empty() {
                fname.to_owned()
            } else {
                format!("{rel_prefix}/{fname}")
            };
            if p.is_file() && fname.to_ascii_lowercase().ends_with(".dll") {
                out.push((depth, rel));
            } else if p.is_dir() && depth < 2 {
                let Ok(rd2) = fs::read_dir(&p) else {
                    continue;
                };
                let mut sub: Vec<PathBuf> = rd2.filter_map(|e| e.ok().map(|x| x.path())).collect();
                sub.sort();
                for p2 in sub {
                    if out.len() >= 48 || is_reparse_point(&p2) {
                        continue;
                    }
                    let Some(fn2) = p2.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let rel2 = format!("{rel}/{fn2}");
                    if p2.is_file() && fn2.to_ascii_lowercase().ends_with(".dll") {
                        out.push((depth + 1, rel2));
                    } else if p2.is_dir() && depth + 1 < 2 {
                        let Ok(rd3) = fs::read_dir(&p2) else {
                            continue;
                        };
                        let mut sub3: Vec<PathBuf> =
                            rd3.filter_map(|e| e.ok().map(|x| x.path())).collect();
                        sub3.sort();
                        for p3 in sub3 {
                            if out.len() >= 48 || is_reparse_point(&p3) {
                                continue;
                            }
                            let Some(fn3) = p3.file_name().and_then(|s| s.to_str()) else {
                                continue;
                            };
                            if p3.is_file() && fn3.to_ascii_lowercase().ends_with(".dll") {
                                out.push((depth + 2, format!("{rel2}/{fn3}")));
                            }
                        }
                    }
                }
            }
        }
    };
    collect_dir(mod_dir, "", 0, &mut candidates);
    // Prefer shallower DLLs first (e.g., top-level `vise_core.dll` before nested helper DLLs).
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut verified_candidates: Vec<(String, PathBuf, String)> = Vec::with_capacity(candidates.len());
    for (_, rel) in candidates {
        let Ok((canon_dll, sha256)) = verify_mod_entry_dll(mod_dir, &rel) else {
            continue;
        };
        if is_known_rpf9_hijacker_dll(&canon_dll) {
            pc_log!(
                "[MODS] SKIP known RPF9-hijacker '{}' in '{}' (breaks Snap PC RPF9 signature verification)",
                rel,
                dir_name
            );
            continue;
        }
        verified_candidates.push((rel, canon_dll, sha256));
    }

    // Pass 1: primary hosts (`ws_start/ws_stop` or `vise_core_bootstrap/vise_core_shutdown`).
    // Checked strictly before `ViceHook.dll` so a VISE bundle containing both `ViceHook.dll`
    // and `vise_core.dll` always selects `vise_core.dll` (ASCII 'V' < 'v').
    for (rel, canon_dll, sha256) in &verified_candidates {
        if pe64_file_has_exports(canon_dll, &["ws_start", "ws_stop"]) {
            let manifest = ModManifest {
                schema_version: MOD_SCHEMA_VERSION,
                id: dir_name.to_owned(),
                name: dir_name.to_owned(),
                version: "1.0.0".to_owned(),
                author: crate::pc_i18n::tr("第三方原生修改器", "Third-Party Native Mod").to_owned(),
                description: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!("原生 ws_start/ws_stop 生命周期模块（入口：{rel}，支持热停用）")
                } else {
                    format!("Native ws_start/ws_stop module (entry: {rel}, hot-stop supported)")
                },
                entry: rel.clone(),
                api_version: MOD_ABI_VERSION,
                game_build: CURRENT_GAME_BUILD.to_owned(),
                load_stage: ModLoadStage::PostInit,
                load_order: 0,
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                icon: None,
                license: Some(
                    crate::pc_i18n::tr("第三方许可（详见模块目录）", "Third-party (see mod folder)")
                        .to_owned(),
                ),
                supports_hot_stop: true,
                supports_hot_unload: false,
            };
            return Some((manifest, canon_dll.clone(), sha256.clone(), "ws_start/ws_stop"));
        }
        if pe64_file_has_exports(canon_dll, &["vise_core_bootstrap", "vise_core_shutdown"]) {
            let vise_root = canon_dll.parent().unwrap_or(mod_dir);
            let has_early = vise_dir_has_early_plugins(vise_root);
            let load_stage = if has_early {
                ModLoadStage::Early
            } else {
                ModLoadStage::PostInit
            };
            let manifest = ModManifest {
                schema_version: MOD_SCHEMA_VERSION,
                id: dir_name.to_owned(),
                name: dir_name.to_owned(),
                version: "1.0.0".to_owned(),
                author: crate::pc_i18n::tr("第三方 VISE 框架", "Third-Party VISE Runtime")
                    .to_owned(),
                description: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "VISE 核心生命周期入口（{rel}，阶段：{}，玩家自管 plugins/scripts，支持热停用）",
                        load_stage.as_str()
                    )
                } else {
                    format!(
                        "VISE core lifecycle entry ({rel}; stage={}, user-managed plugins/scripts, hot-stop supported)",
                        load_stage.as_str()
                    )
                },
                entry: rel.clone(),
                api_version: MOD_ABI_VERSION,
                game_build: CURRENT_GAME_BUILD.to_owned(),
                load_stage,
                load_order: 0,
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                icon: None,
                license: Some(
                    crate::pc_i18n::tr("第三方许可（详见模块目录）", "Third-party (see mod folder)")
                        .to_owned(),
                ),
                supports_hot_stop: true,
                supports_hot_unload: false,
            };
            return Some((
                manifest,
                canon_dll.clone(),
                sha256.clone(),
                if has_early {
                    "vise_core_bootstrap/vise_core_shutdown (early)"
                } else {
                    "vise_core_bootstrap/vise_core_shutdown"
                },
            ));
        }
    }

    // Pass 2: standalone ViceHook host (`scriptRegister` + `nativeCall` + `getGameBase`).
    for (rel, canon_dll, sha256) in &verified_candidates {
        if pe64_file_has_exports(canon_dll, &["scriptRegister", "nativeCall", "getGameBase"]) {
            let manifest = ModManifest {
                schema_version: MOD_SCHEMA_VERSION,
                id: dir_name.to_owned(),
                name: dir_name.to_owned(),
                version: "1.0.0".to_owned(),
                author: crate::pc_i18n::tr("第三方 ViceHook 运行时", "Third-Party ViceHook Runtime")
                    .to_owned(),
                description: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!("独立 ViceHook 宿主入口（{rel}，自动挂载同目录 .asi 插件）")
                } else {
                    format!("Standalone ViceHook host ({rel}; loads sibling .asi plugins)")
                },
                entry: rel.clone(),
                api_version: MOD_ABI_VERSION,
                game_build: CURRENT_GAME_BUILD.to_owned(),
                load_stage: ModLoadStage::PostInit,
                load_order: 0,
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                icon: None,
                license: Some(
                    crate::pc_i18n::tr("第三方许可（详见模块目录）", "Third-party (see mod folder)")
                        .to_owned(),
                ),
                supports_hot_stop: false,
                supports_hot_unload: false,
            };
            return Some((manifest, canon_dll.clone(), sha256.clone(), "ViceHook"));
        }
    }
    None
}

fn canonicalize_dir_string(dir: &Path) -> String {
    match fs::canonicalize(dir) {
        Ok(p) => {
            let s = p.to_string_lossy().into_owned();
            s.strip_prefix(r"\\?\").unwrap_or(&s).to_owned()
        }
        Err(_) => dir.to_string_lossy().into_owned(),
    }
}

/// Resolves and verifies that `<mod_dir>/<entry>` has zero reparse points along the path,
/// stays canonically inside `<mod_dir>`, is a valid x64 PE DLL, and returns `(canonical_path, sha256)`.
pub fn verify_mod_entry_dll(
    mod_dir: &Path,
    entry_rel: &str,
) -> Result<(PathBuf, String), ValidationError> {
    if is_reparse_point(mod_dir) {
        return Err(ValidationError::new(
            "ERR_ENTRY_PATH_ESCAPE",
            "mod directory is a reparse point / junction / symlink",
        ));
    }
    let segs = validate_relative_mod_path(entry_rel, ".dll")?;
    let mut cur = mod_dir.to_path_buf();
    for seg in &segs {
        cur.push(seg);
        if is_reparse_point(&cur) {
            return Err(ValidationError::new(
                "ERR_ENTRY_PATH_ESCAPE",
                format!("path component '{}' is a reparse point / symlink", cur.display()),
            ));
        }
    }
    let mut f = File::open(&cur).map_err(|e| {
        ValidationError::new(
            "ERR_ENTRY_MISSING",
            format!("cannot open entry DLL '{}': {e}", cur.display()),
        )
    })?;
    let canon_dir = canonicalize_dir_string(mod_dir);
    let canon_file = canonical_path_for_file(&f, &cur);
    let mut prefix = canon_dir.to_ascii_lowercase();
    if !prefix.ends_with('\\') {
        prefix.push('\\');
    }
    if !canon_file.to_ascii_lowercase().starts_with(&prefix) {
        return Err(ValidationError::new(
            "ERR_ENTRY_PATH_ESCAPE",
            format!("resolved entry '{canon_file}' escapes mod dir '{canon_dir}'"),
        ));
    }
    validate_pe64_dll_file(&mut f)?;
    let digest = sha256_file_hex(&mut f)
        .map_err(|e| ValidationError::new("ERR_ENTRY_MISSING", e))?;
    Ok((PathBuf::from(canon_file), digest))
}

// ============================================================================
// Deterministic Kahn Dependency Sort & Conflict Resolution
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanResult {
    pub load_order: Vec<String>,
    pub rejected: BTreeMap<String, ValidationError>,
}

/// Computes deterministic Kahn topological load order for candidate enabled mods.
/// Tie-break key: `(load_order ASC, id ASC)`.
pub fn resolve_dependency_plan(
    manifests: &BTreeMap<String, ModManifest>,
    enabled_ids: &BTreeSet<String>,
) -> PlanResult {
    let mut rejected: BTreeMap<String, ValidationError> = BTreeMap::new();
    let mut candidates: BTreeSet<String> = enabled_ids
        .iter()
        .filter(|id| manifests.contains_key(*id))
        .cloned()
        .collect();

    // Iteratively eliminate mods with missing, disabled, or version-mismatched dependencies.
    loop {
        let mut to_drop: Vec<(String, ValidationError)> = Vec::new();
        for id in &candidates {
            let m = &manifests[id];
            for dep in &m.dependencies {
                if dep.id == *id {
                    to_drop.push((
                        id.clone(),
                        ValidationError::new("ERR_DEP_CYCLE", format!("self-dependency '{id}'")),
                    ));
                    break;
                }
                let Some(dep_m) = manifests.get(&dep.id) else {
                    to_drop.push((
                        id.clone(),
                        ValidationError::new(
                            "ERR_DEP_MISSING",
                            format!("missing dependency '{}'", dep.id),
                        ),
                    ));
                    break;
                };
                if !candidates.contains(&dep.id) {
                    to_drop.push((
                        id.clone(),
                        ValidationError::new(
                            "ERR_DEP_DISABLED",
                            format!("dependency '{}' is disabled or failed validation", dep.id),
                        ),
                    ));
                    break;
                }
                if let Some(ref req) = dep.version_req {
                    match version_matches_spec(&dep_m.version, req) {
                        Ok(true) => {}
                        _ => {
                            to_drop.push((
                                id.clone(),
                                ValidationError::new(
                                    "ERR_DEP_VERSION_MISMATCH",
                                    format!(
                                        "dependency '{}' version '{}' does not satisfy '{req}'",
                                        dep.id, dep_m.version
                                    ),
                                ),
                            ));
                            break;
                        }
                    }
                }
            }
        }
        if to_drop.is_empty() {
            break;
        }
        for (id, err) in to_drop {
            candidates.remove(&id);
            rejected.entry(id).or_insert(err);
        }
    }

    // Build dependency graph: edge dep -> dependent.
    let mut in_deg: BTreeMap<String, usize> = BTreeMap::new();
    let mut edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in &candidates {
        in_deg.insert(id.clone(), 0);
    }
    for id in &candidates {
        let m = &manifests[id];
        let mut uniq_deps = BTreeSet::new();
        for dep in &m.dependencies {
            if uniq_deps.insert(dep.id.as_str()) {
                edges.entry(dep.id.clone()).or_default().push(id.clone());
                *in_deg.get_mut(id).unwrap() += 1;
            }
        }
    }

    let mut heap: BinaryHeap<Reverse<(i32, String)>> = BinaryHeap::new();
    for (id, &deg) in &in_deg {
        if deg == 0 {
            heap.push(Reverse((manifests[id].load_order, id.clone())));
        }
    }

    let mut topo_order: Vec<String> = Vec::with_capacity(candidates.len());
    while let Some(Reverse((_, id))) = heap.pop() {
        topo_order.push(id.clone());
        if let Some(children) = edges.get(&id) {
            for child in children {
                let d = in_deg.get_mut(child).unwrap();
                *d -= 1;
                if *d == 0 {
                    heap.push(Reverse((manifests[child].load_order, child.clone())));
                }
            }
        }
    }

    // Any remaining node with in_deg > 0 is in or downstream of a dependency cycle.
    for (id, &deg) in &in_deg {
        if deg > 0 {
            rejected.entry(id.clone()).or_insert_with(|| {
                ValidationError::new(
                    "ERR_DEP_CYCLE",
                    format!("dependency cycle involving '{id}'"),
                )
            });
        }
    }

    // Apply mutual conflict filter in deterministic topological order (and drop dependents of conflicted mods).
    let mut accepted_list: Vec<String> = Vec::with_capacity(topo_order.len());
    let mut accepted_set: BTreeSet<String> = BTreeSet::new();
    for id in topo_order {
        let m = &manifests[&id];
        if let Some(missing_dep) = m
            .dependencies
            .iter()
            .find(|d| !accepted_set.contains(&d.id))
        {
            rejected.insert(
                id,
                ValidationError::new(
                    "ERR_DEP_DISABLED",
                    format!("dependency '{}' was skipped due to conflict", missing_dep.id),
                ),
            );
            continue;
        }
        let conflicting = accepted_list.iter().find(|other| {
            m.conflicts.iter().any(|c| c == *other)
                || manifests[*other].conflicts.iter().any(|c| c == &id)
        });
        if let Some(other) = conflicting {
            rejected.insert(
                id,
                ValidationError::new(
                    "ERR_CONFLICT",
                    format!("conflicts with higher-priority mod '{other}'"),
                ),
            );
            continue;
        }
        accepted_set.insert(id.clone());
        accepted_list.push(id);
    }

    PlanResult {
        load_order: accepted_list,
        rejected,
    }
}

// ============================================================================
// Persistent State (`%LOCALAPPDATA%\Snap\mods_state.json`)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModStateEntry {
    pub enabled: bool,
    pub pending_delete: bool,
    pub quarantined: bool,
    pub crash_count: u32,
    pub last_game_build: String,
    pub last_version: String,
    pub last_entry_sha256: String,
    pub last_status: String,
    pub last_error_code: String,
    pub last_error_msg: String,
    pub last_load_ms: u64,
    pub updated_utc: String,
}

impl Default for ModStateEntry {
    fn default() -> Self {
        Self {
            enabled: true,
            pending_delete: false,
            quarantined: false,
            crash_count: 0,
            last_game_build: CURRENT_GAME_BUILD.to_owned(),
            last_version: String::new(),
            last_entry_sha256: String::new(),
            last_status: "discovered".to_owned(),
            last_error_code: String::new(),
            last_error_msg: String::new(),
            last_load_ms: 0,
            updated_utc: now_epoch_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModProfileState {
    pub safe_mode_notice_ack: bool,
    pub mods: BTreeMap<String, ModStateEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModsStateFile {
    pub schema_version: u32,
    pub profiles: BTreeMap<String, ModProfileState>,
}

impl Default for ModsStateFile {
    fn default() -> Self {
        Self {
            schema_version: MOD_STATE_SCHEMA_VERSION,
            profiles: BTreeMap::new(),
        }
    }
}

fn now_epoch_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("epoch:{secs}")
}

impl ModsStateFile {
    pub fn to_json_value(&self) -> JsonValue {
        let mut prof_map = BTreeMap::new();
        for (pk, pv) in &self.profiles {
            let mut mods_map = BTreeMap::new();
            for (mk, mv) in &pv.mods {
                let mut mobj = BTreeMap::new();
                mobj.insert("enabled".to_owned(), JsonValue::Bool(mv.enabled));
                mobj.insert(
                    "pending_delete".to_owned(),
                    JsonValue::Bool(mv.pending_delete),
                );
                mobj.insert("quarantined".to_owned(), JsonValue::Bool(mv.quarantined));
                mobj.insert(
                    "crash_count".to_owned(),
                    JsonValue::Int(mv.crash_count as i64),
                );
                mobj.insert(
                    "last_game_build".to_owned(),
                    JsonValue::Str(mv.last_game_build.clone()),
                );
                mobj.insert(
                    "last_version".to_owned(),
                    JsonValue::Str(mv.last_version.clone()),
                );
                mobj.insert(
                    "last_entry_sha256".to_owned(),
                    JsonValue::Str(mv.last_entry_sha256.clone()),
                );
                mobj.insert(
                    "last_status".to_owned(),
                    JsonValue::Str(mv.last_status.clone()),
                );
                mobj.insert(
                    "last_error_code".to_owned(),
                    JsonValue::Str(mv.last_error_code.clone()),
                );
                mobj.insert(
                    "last_error_msg".to_owned(),
                    JsonValue::Str(mv.last_error_msg.clone()),
                );
                mobj.insert(
                    "last_load_ms".to_owned(),
                    JsonValue::Int(mv.last_load_ms as i64),
                );
                mobj.insert(
                    "updated_utc".to_owned(),
                    JsonValue::Str(mv.updated_utc.clone()),
                );
                mods_map.insert(mk.clone(), JsonValue::Object(mobj));
            }
            let mut pobj = BTreeMap::new();
            pobj.insert(
                "safe_mode_notice_ack".to_owned(),
                JsonValue::Bool(pv.safe_mode_notice_ack),
            );
            pobj.insert("mods".to_owned(), JsonValue::Object(mods_map));
            prof_map.insert(pk.clone(), JsonValue::Object(pobj));
        }
        let mut root = BTreeMap::new();
        root.insert(
            "schema_version".to_owned(),
            JsonValue::Int(self.schema_version as i64),
        );
        root.insert("profiles".to_owned(), JsonValue::Object(prof_map));
        JsonValue::Object(root)
    }

    pub fn from_json_str(text: &str) -> Result<Self, String> {
        let root = parse_json(text)?;
        let obj = root
            .as_object()
            .ok_or_else(|| "state root must be a JSON object".to_owned())?;
        let sv = obj
            .get("schema_version")
            .and_then(JsonValue::as_i64)
            .ok_or_else(|| "missing integer schema_version".to_owned())?;
        if sv != MOD_STATE_SCHEMA_VERSION as i64 {
            return Err(format!("unsupported state schema_version {sv}"));
        }
        let profs_obj = obj
            .get("profiles")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| "missing profiles object".to_owned())?;
        let mut profiles = BTreeMap::new();
        for (pk, pv) in profs_obj {
            let pobj = pv
                .as_object()
                .ok_or_else(|| format!("profile '{pk}' must be an object"))?;
            let safe_mode_notice_ack = pobj
                .get("safe_mode_notice_ack")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            let mut mods = BTreeMap::new();
            if let Some(mval) = pobj.get("mods") {
                let mobj = mval
                    .as_object()
                    .ok_or_else(|| format!("profile '{pk}'.mods must be an object"))?;
                for (mk, mv) in mobj {
                    let eo = mv
                        .as_object()
                        .ok_or_else(|| format!("mod entry '{mk}' must be an object"))?;
                    let mut entry = ModStateEntry::default();
                    if let Some(b) = eo.get("enabled").and_then(JsonValue::as_bool) {
                        entry.enabled = b;
                    }
                    if let Some(b) = eo.get("pending_delete").and_then(JsonValue::as_bool) {
                        entry.pending_delete = b;
                    }
                    if let Some(b) = eo.get("quarantined").and_then(JsonValue::as_bool) {
                        entry.quarantined = b;
                    }
                    if let Some(n) = eo.get("crash_count").and_then(JsonValue::as_i64) {
                        entry.crash_count = n.max(0) as u32;
                    }
                    if let Some(s) = eo.get("last_game_build").and_then(JsonValue::as_str) {
                        entry.last_game_build = s.to_owned();
                    }
                    if let Some(s) = eo.get("last_version").and_then(JsonValue::as_str) {
                        entry.last_version = s.to_owned();
                    }
                    if let Some(s) = eo.get("last_entry_sha256").and_then(JsonValue::as_str) {
                        entry.last_entry_sha256 = s.to_owned();
                    }
                    if let Some(s) = eo.get("last_status").and_then(JsonValue::as_str) {
                        entry.last_status = s.to_owned();
                    }
                    if let Some(s) = eo.get("last_error_code").and_then(JsonValue::as_str) {
                        entry.last_error_code = s.to_owned();
                    }
                    if let Some(s) = eo.get("last_error_msg").and_then(JsonValue::as_str) {
                        entry.last_error_msg = s.to_owned();
                    }
                    if let Some(n) = eo.get("last_load_ms").and_then(JsonValue::as_i64) {
                        entry.last_load_ms = n.max(0) as u64;
                    }
                    if let Some(s) = eo.get("updated_utc").and_then(JsonValue::as_str) {
                        entry.updated_utc = s.to_owned();
                    }
                    mods.insert(mk.clone(), entry);
                }
            }
            profiles.insert(
                pk.clone(),
                ModProfileState {
                    safe_mode_notice_ack,
                    mods,
                },
            );
        }
        Ok(Self {
            schema_version: MOD_STATE_SCHEMA_VERSION,
            profiles,
        })
    }
}

/// One-time silent read-only migration of legacy 0.1.0-0.1.4c `%LOCALAPPDATA%` `mods_state.json`
/// into `%LOCALAPPDATA%\Snap\mods_state.json`. Never deletes or modifies the legacy source file,
/// and never overwrites an existing `Snap` state file.
pub fn migrate_legacy_mods_state_if_missing(dst_path: &Path) -> bool {
    if dst_path.exists() {
        return false;
    }
    let Some(parent) = dst_path.parent() else {
        return false;
    };
    let is_snap_dir = parent
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("Snap"));
    if !is_snap_dir {
        return false;
    }
    let Some(local_root) = parent.parent() else {
        return false;
    };
    let Some(file_name) = dst_path.file_name() else {
        return false;
    };
    let legacy_folder = ["dooms", "day"].concat();
    let legacy_path = local_root.join(legacy_folder).join(file_name);
    if !legacy_path.is_file() {
        return false;
    }
    let Ok(bytes) = fs::read(&legacy_path) else {
        return false;
    };
    if fs::create_dir_all(parent).is_err() {
        return false;
    }
    let tmp_name = format!("{}.migtmp", file_name.to_string_lossy());
    let tmp_path = parent.join(tmp_name);
    let write_ok = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)
        .and_then(|mut f| {
            f.write_all(&bytes)?;
            f.sync_all()
        });
    if write_ok.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    let src_w = to_wide_z(tmp_path.as_os_str());
    let dst_w = to_wide_z(dst_path.as_os_str());
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 && fs::rename(&tmp_path, dst_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    pc_log!(
        "[MODS] migrated legacy mods_state.json -> {}",
        dst_path.display()
    );
    true
}

/// Loads `mods_state.json`; if the file is corrupt, backs it up to `mods_state.json.corrupt.<ts>`
/// and returns a clean default state. Returns `(state, recovered_from_corrupt)`.
pub fn load_state_file_with_recovery(path: &Path) -> (ModsStateFile, bool) {
    if !path.exists() {
        let _ = migrate_legacy_mods_state_if_missing(path);
    }
    if !path.exists() {
        return (ModsStateFile::default(), false);
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            pc_log!("[MODS] failed reading {}: {e}; backing up and rebuilding", path.display());
            backup_corrupt_state(path);
            return (ModsStateFile::default(), true);
        }
    };
    match ModsStateFile::from_json_str(&text) {
        Ok(st) => (st, false),
        Err(e) => {
            pc_log!(
                "[MODS] corrupt state file {} ({e}); backing up and rebuilding",
                path.display()
            );
            backup_corrupt_state(path);
            (ModsStateFile::default(), true)
        }
    }
}

fn backup_corrupt_state(path: &Path) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mods_state.json");
    let backup = path.with_file_name(format!("{file_name}.corrupt.{ts}"));
    let _ = fs::rename(path, &backup);
}

/// Atomically writes `mods_state.json` via `.tmp` -> `FlushFileBuffers` (`sync_all`) -> `MoveFileExW`.
pub fn save_state_file_atomic(path: &Path, state: &ModsStateFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all({}) failed: {e}", parent.display()))?;
    }
    let tmp_name = format!(
        "{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("mods_state.json")
    );
    let tmp_path = path.with_file_name(tmp_name);
    let json_str = serialize_json_pretty(&state.to_json_value());
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|e| format!("open tmp {} failed: {e}", tmp_path.display()))?;
        f.write_all(json_str.as_bytes())
            .map_err(|e| format!("write tmp failed: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("FlushFileBuffers(sync_all) failed: {e}"))?;
    }
    let src_w = to_wide_z(tmp_path.as_os_str());
    let dst_w = to_wide_z(path.as_os_str());
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("MoveFileExW failed: {err}"));
    }
    Ok(())
}

// ============================================================================
// Path Resolution & Safe-Mode / Prewarm Bypass
// ============================================================================

pub fn mods_dir_path() -> PathBuf {
    if let Ok(v) = std::env::var("GTA6_MODS_DIR") {
        let t = v.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let ad = assets_dir();
    if let Some(parent) = ad.parent() {
        return parent.join("Mods");
    }
    PathBuf::from("Mods")
}

pub fn mods_state_path() -> PathBuf {
    if let Ok(v) = std::env::var("GTA6_MODS_STATE_PATH") {
        let t = v.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    config_dir_path().join("mods_state.json")
}

pub fn should_bypass_mods_from_inputs(env_no_mods: Option<&str>, args: &[String]) -> Option<&'static str> {
    if env_no_mods.is_some_and(|v| v.trim() == "1") {
        return Some("GTA6_NO_MODS=1");
    }
    for arg in args {
        let a = arg.trim();
        if a.eq_ignore_ascii_case("--prewarm-pso") {
            return Some("--prewarm-pso");
        }
        if a.eq_ignore_ascii_case("--prewarm-selfcheck") {
            return Some("--prewarm-selfcheck");
        }
        if a.eq_ignore_ascii_case("--no-mods") {
            return Some("--no-mods");
        }
    }
    None
}

fn current_bypass_reason() -> Option<&'static str> {
    let env_val = std::env::var("GTA6_NO_MODS").ok();
    let args: Vec<String> = std::env::args().collect();
    should_bypass_mods_from_inputs(env_val.as_deref(), &args)
}

// ============================================================================
// Pending-Delete Safe Cleanup (runs in `early_init` BEFORE any DLL is loaded)
// ============================================================================

fn remove_dir_no_reparse(dir: &Path) -> Result<(), String> {
    if is_reparse_point(dir) {
        return Err(format!("refusing to delete reparse point {}", dir.display()));
    }
    let rd = fs::read_dir(dir).map_err(|e| format!("read_dir failed: {e}"))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("dir entry failed: {e}"))?;
        let p = entry.path();
        if is_reparse_point(&p) {
            // Remove only the reparse link itself, never traverse its target.
            let _ = fs::remove_dir(&p).or_else(|_| fs::remove_file(&p));
        } else if p.is_dir() {
            remove_dir_no_reparse(&p)?;
        } else {
            fs::remove_file(&p).map_err(|e| format!("remove_file({}) failed: {e}", p.display()))?;
        }
    }
    fs::remove_dir(dir).map_err(|e| format!("remove_dir({}) failed: {e}", dir.display()))
}

pub fn execute_pending_deletes(mods_dir: &Path, profile: &mut ModProfileState) -> Vec<String> {
    let mut deleted = Vec::new();
    let targets: Vec<String> = profile
        .mods
        .iter()
        .filter(|(_, st)| st.pending_delete)
        .map(|(id, _)| id.clone())
        .collect();
    for id in targets {
        if !is_valid_mod_id(&id) {
            pc_log!("[MODS] pending_delete refused for invalid mod id '{id}'");
            profile.mods.remove(&id);
            continue;
        }
        let target_dir = mods_dir.join(&id);
        if !target_dir.exists() {
            profile.mods.remove(&id);
            deleted.push(id);
            continue;
        }
        match remove_dir_no_reparse(&target_dir) {
            Ok(()) => {
                pc_log!("[MODS] pending_delete removed '{}'", target_dir.display());
                profile.mods.remove(&id);
                deleted.push(id);
            }
            Err(e) => {
                pc_log!(
                    "[MODS] pending_delete failed for '{}': {e}",
                    target_dir.display()
                );
            }
        }
    }
    deleted
}

// ============================================================================
// Lock-Free Loaded-Mod Address Range Table & Unhandled Crash Blame Persistence
// ============================================================================

const MAX_MOD_RANGE_SLOTS: usize = 128;

struct ModRangeSlot {
    /// 0 = empty, 1 = writing, 2 = valid
    ready: AtomicU32,
    base: AtomicUsize,
    end: AtomicUsize,
    loaded_tick_ms: AtomicU64,
    id_len: AtomicUsize,
    dll_len: AtomicUsize,
    id_bytes: UnsafeCell<[u8; 64]>,
    dll_bytes: UnsafeCell<[u8; 64]>,
}

unsafe impl Sync for ModRangeSlot {}

impl ModRangeSlot {
    const fn empty() -> Self {
        Self {
            ready: AtomicU32::new(0),
            base: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
            loaded_tick_ms: AtomicU64::new(0),
            id_len: AtomicUsize::new(0),
            dll_len: AtomicUsize::new(0),
            id_bytes: UnsafeCell::new([0u8; 64]),
            dll_bytes: UnsafeCell::new([0u8; 64]),
        }
    }
}

static MOD_RANGE_SLOTS: [ModRangeSlot; MAX_MOD_RANGE_SLOTS] =
    [const { ModRangeSlot::empty() }; MAX_MOD_RANGE_SLOTS];
static MOD_RANGE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Lock-free directory-prefix slots for attributing crashes inside child DLLs / `.asi` plugins
/// dynamically loaded by a host mod (such as `vise_core.dll` loading `Mods/<id>/plugins/*.asi`).
struct ModDirSlot {
    ready: AtomicU32, // 0 = empty, 1 = writing, 2 = published
    loaded_tick_ms: AtomicU64,
    id_len: AtomicUsize,
    dir_len: AtomicUsize,
    id_bytes: UnsafeCell<[u8; 64]>,
    dir_lower_w: UnsafeCell<[u16; 260]>,
}

unsafe impl Sync for ModDirSlot {}

impl ModDirSlot {
    const fn empty() -> Self {
        Self {
            ready: AtomicU32::new(0),
            loaded_tick_ms: AtomicU64::new(0),
            id_len: AtomicUsize::new(0),
            dir_len: AtomicUsize::new(0),
            id_bytes: UnsafeCell::new([0u8; 64]),
            dir_lower_w: UnsafeCell::new([0u16; 260]),
        }
    }
}

static MOD_DIR_SLOTS: [ModDirSlot; MAX_MOD_RANGE_SLOTS] =
    [const { ModDirSlot::empty() }; MAX_MOD_RANGE_SLOTS];
static MOD_DIR_COUNT: AtomicUsize = AtomicUsize::new(0);

struct PreallocBlameTarget {
    ready: AtomicBool,
    path_w: UnsafeCell<[u16; 520]>,
    profile_utf8: UnsafeCell<[u8; 520]>,
    profile_len: AtomicUsize,
}

unsafe impl Sync for PreallocBlameTarget {}

static BLAME_TARGET: PreallocBlameTarget = PreallocBlameTarget {
    ready: AtomicBool::new(false),
    path_w: UnsafeCell::new([0u16; 520]),
    profile_utf8: UnsafeCell::new([0u8; 520]),
    profile_len: AtomicUsize::new(0),
};

pub fn blame_path_for_state(state_path: &Path) -> PathBuf {
    let fname = state_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mods_state.json");
    state_path.with_file_name(format!("{fname}.blame"))
}

fn configure_blame_target(state_path: &Path, profile_key: &str) {
    let bpath = blame_path_for_state(state_path);
    let w = to_wide_z(bpath.as_os_str());
    let pb = profile_key.as_bytes();
    if w.len() <= 520 && pb.len() <= 520 {
        BLAME_TARGET.ready.store(false, Ordering::Release);
        unsafe {
            let dst_w = &mut *BLAME_TARGET.path_w.get();
            dst_w[..w.len()].copy_from_slice(&w);
            let dst_p = &mut *BLAME_TARGET.profile_utf8.get();
            dst_p[..pb.len()].copy_from_slice(pb);
        }
        BLAME_TARGET.profile_len.store(pb.len(), Ordering::Release);
        BLAME_TARGET.ready.store(true, Ordering::Release);
    }
}

fn image_size_from_hmodule(hmod: HMODULE) -> usize {
    let base = hmod as usize;
    if base < 0x10000 {
        return 0;
    }
    if !is_readable_committed_range(base, 0x1000) {
        return 0;
    }
    unsafe {
        let dos = base as *const u8;
        if *dos == b'M' && *dos.add(1) == b'Z' {
            let lfanew = *(dos.add(0x3c) as *const u32) as usize;
            if lfanew >= 0x40 && lfanew + 84 <= 0x1000 {
                let pe = dos.add(lfanew);
                if *pe == b'P' && *pe.add(1) == b'E' && *pe.add(2) == 0 && *pe.add(3) == 0 {
                    return *(pe.add(80) as *const u32) as usize;
                }
            }
        }
    }
    0
}

fn register_loaded_mod_range_raw(mod_id: &str, dll_name: &str, base: usize, size: usize) {
    if base == 0 || size == 0 {
        return;
    }
    let end = base.saturating_add(size);
    let now_ms = unsafe { GetTickCount64() };
    let count = MOD_RANGE_COUNT.load(Ordering::Acquire).min(MAX_MOD_RANGE_SLOTS);
    for slot in &MOD_RANGE_SLOTS[..count] {
        if slot.ready.load(Ordering::Acquire) == 2 && slot.base.load(Ordering::Relaxed) == base {
            slot.loaded_tick_ms.store(now_ms, Ordering::Release);
            return;
        }
    }
    let idx = MOD_RANGE_COUNT.fetch_add(1, Ordering::AcqRel);
    if idx >= MAX_MOD_RANGE_SLOTS {
        return;
    }
    let slot = &MOD_RANGE_SLOTS[idx];
    slot.ready.store(1, Ordering::Release);
    let id_b = mod_id.as_bytes();
    let id_n = id_b.len().min(64);
    let dll_b = dll_name.as_bytes();
    let dll_n = dll_b.len().min(64);
    unsafe {
        (&mut *slot.id_bytes.get())[..id_n].copy_from_slice(&id_b[..id_n]);
        (&mut *slot.dll_bytes.get())[..dll_n].copy_from_slice(&dll_b[..dll_n]);
    }
    slot.id_len.store(id_n, Ordering::Relaxed);
    slot.dll_len.store(dll_n, Ordering::Relaxed);
    slot.base.store(base, Ordering::Relaxed);
    slot.end.store(end, Ordering::Relaxed);
    slot.loaded_tick_ms.store(now_ms, Ordering::Relaxed);
    slot.ready.store(2, Ordering::Release);
}

fn register_loaded_mod_range(mod_id: &str, dll_path: &Path, hmod: HMODULE) {
    let sz = image_size_from_hmodule(hmod);
    if sz == 0 {
        return;
    }
    let dll_name = dll_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mod.dll");
    register_loaded_mod_range_raw(mod_id, dll_name, hmod as usize, sz);
}

fn normalize_dir_prefix_lower_w(dir: &Path) -> Option<Vec<u16>> {
    let mut s = canonicalize_dir_string(dir).replace('/', "\\");
    if s.is_empty() {
        return None;
    }
    if !s.ends_with('\\') {
        s.push('\\');
    }
    let w: Vec<u16> = s
        .encode_utf16()
        .map(|u| if (b'A' as u16..=b'Z' as u16).contains(&u) { u + 32 } else { u })
        .collect();
    if w.is_empty() || w.len() > 260 {
        return None;
    }
    Some(w)
}

fn register_loaded_mod_dir_raw(mod_id: &str, dir_lower_w: &[u16]) {
    if mod_id.is_empty() || dir_lower_w.is_empty() || dir_lower_w.len() > 260 {
        return;
    }
    let now_ms = unsafe { GetTickCount64() };
    let count = MOD_DIR_COUNT.load(Ordering::Acquire).min(MAX_MOD_RANGE_SLOTS);
    for slot in &MOD_DIR_SLOTS[..count] {
        if slot.ready.load(Ordering::Acquire) == 2 {
            let dlen = slot.dir_len.load(Ordering::Relaxed).min(260);
            let existing = unsafe { &(&*slot.dir_lower_w.get())[..dlen] };
            if existing == dir_lower_w {
                slot.loaded_tick_ms.store(now_ms, Ordering::Release);
                return;
            }
        }
    }
    let idx = MOD_DIR_COUNT.fetch_add(1, Ordering::AcqRel);
    if idx >= MAX_MOD_RANGE_SLOTS {
        return;
    }
    let slot = &MOD_DIR_SLOTS[idx];
    slot.ready.store(1, Ordering::Release);
    let id_b = mod_id.as_bytes();
    let id_n = id_b.len().min(64);
    let dir_n = dir_lower_w.len().min(260);
    unsafe {
        (&mut *slot.id_bytes.get())[..id_n].copy_from_slice(&id_b[..id_n]);
        (&mut *slot.dir_lower_w.get())[..dir_n].copy_from_slice(&dir_lower_w[..dir_n]);
    }
    slot.id_len.store(id_n, Ordering::Relaxed);
    slot.dir_len.store(dir_n, Ordering::Relaxed);
    slot.loaded_tick_ms.store(now_ms, Ordering::Relaxed);
    slot.ready.store(2, Ordering::Release);
}

fn register_loaded_mod_dir(mod_id: &str, mod_dir: &Path) {
    if let Some(w) = normalize_dir_prefix_lower_w(mod_dir) {
        register_loaded_mod_dir_raw(mod_id, &w);
    }
}

/// Pure lock-free, zero-allocation matcher checking whether a Win32 UTF-16 module path resides
/// under a normalized lowercase directory prefix (`dir_prefix_lower_w`, ending in `'\\'`).
/// On match, writes the ASCII/UTF-8-safe basename into `out_dll` and returns its byte length.
fn match_module_path_against_dir_prefix(
    mod_path_w: &[u16],
    dir_prefix_lower_w: &[u16],
    out_dll: &mut [u8; 64],
) -> Option<usize> {
    if dir_prefix_lower_w.is_empty() {
        return None;
    }
    let stripped = if mod_path_w.len() >= 4
        && mod_path_w[0] == b'\\' as u16
        && mod_path_w[1] == b'\\' as u16
        && mod_path_w[2] == b'?' as u16
        && mod_path_w[3] == b'\\' as u16
    {
        &mod_path_w[4..]
    } else {
        mod_path_w
    };
    if stripped.len() <= dir_prefix_lower_w.len() {
        return None;
    }
    for (&actual, &expected) in stripped.iter().zip(dir_prefix_lower_w.iter()) {
        let norm = if actual == b'/' as u16 {
            b'\\' as u16
        } else if (b'A' as u16..=b'Z' as u16).contains(&actual) {
            actual + 32
        } else {
            actual
        };
        if norm != expected {
            return None;
        }
    }
    let mut base_start = 0usize;
    for (i, &ch) in stripped.iter().enumerate() {
        if ch == b'\\' as u16 || ch == b'/' as u16 {
            base_start = i + 1;
        }
    }
    let base_w = &stripped[base_start..];
    if base_w.is_empty() {
        return None;
    }
    let mut n = 0usize;
    for &u in base_w {
        if n >= out_dll.len() {
            break;
        }
        out_dll[n] = if (0x20..=0x7E).contains(&u) {
            u as u8
        } else {
            b'?'
        };
        n += 1;
    }
    Some(n)
}

struct BlameMatch {
    id_buf: [u8; 64],
    id_len: usize,
    dll_buf: [u8; 64],
    dll_len: usize,
    rva: u64,
    elapsed_ms: u64,
}

fn lookup_mod_range_lockfree(pc: u64) -> Option<BlameMatch> {
    let pc_u = pc as usize;
    if pc_u < 0x10000 {
        return None;
    }
    let count = MOD_RANGE_COUNT.load(Ordering::Acquire).min(MAX_MOD_RANGE_SLOTS);
    for slot in &MOD_RANGE_SLOTS[..count] {
        if slot.ready.load(Ordering::Acquire) != 2 {
            continue;
        }
        let base = slot.base.load(Ordering::Relaxed);
        let end = slot.end.load(Ordering::Relaxed);
        if pc_u >= base && pc_u < end {
            let id_n = slot.id_len.load(Ordering::Relaxed).min(64);
            let dll_n = slot.dll_len.load(Ordering::Relaxed).min(64);
            let loaded_ms = slot.loaded_tick_ms.load(Ordering::Relaxed);
            let now_ms = unsafe { GetTickCount64() };
            let elapsed_ms = now_ms.saturating_sub(loaded_ms);
            let mut m = BlameMatch {
                id_buf: [0u8; 64],
                id_len: id_n,
                dll_buf: [0u8; 64],
                dll_len: dll_n,
                rva: (pc_u - base) as u64,
                elapsed_ms,
            };
            unsafe {
                m.id_buf[..id_n].copy_from_slice(&(&*slot.id_bytes.get())[..id_n]);
                m.dll_buf[..dll_n].copy_from_slice(&(&*slot.dll_bytes.get())[..dll_n]);
            }
            return Some(m);
        }
    }
    None
}

fn lookup_mod_dir_lockfree(pc: u64) -> Option<BlameMatch> {
    let pc_u = pc as usize;
    if pc_u < 0x10000 {
        return None;
    }
    let count = MOD_DIR_COUNT.load(Ordering::Acquire).min(MAX_MOD_RANGE_SLOTS);
    if count == 0 {
        return None;
    }
    let mut hmod: HMODULE = std::ptr::null_mut();
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            pc_u as *const u16,
            &mut hmod,
        )
    };
    if ok == 0 || hmod.is_null() {
        return None;
    }
    let mut path_w = [0u16; 520];
    let n_w = unsafe { GetModuleFileNameW(hmod, path_w.as_mut_ptr(), path_w.len() as u32) } as usize;
    if n_w == 0 || n_w >= path_w.len() {
        return None;
    }
    let mod_path = &path_w[..n_w];
    for slot in &MOD_DIR_SLOTS[..count] {
        if slot.ready.load(Ordering::Acquire) != 2 {
            continue;
        }
        let dir_n = slot.dir_len.load(Ordering::Relaxed).min(260);
        let dir_prefix = unsafe { &(&*slot.dir_lower_w.get())[..dir_n] };
        let mut dll_buf = [0u8; 64];
        if let Some(dll_n) = match_module_path_against_dir_prefix(mod_path, dir_prefix, &mut dll_buf)
        {
            let id_n = slot.id_len.load(Ordering::Relaxed).min(64);
            let loaded_ms = slot.loaded_tick_ms.load(Ordering::Relaxed);
            let now_ms = unsafe { GetTickCount64() };
            let elapsed_ms = now_ms.saturating_sub(loaded_ms);
            let mut m = BlameMatch {
                id_buf: [0u8; 64],
                id_len: id_n,
                dll_buf,
                dll_len: dll_n,
                rva: pc.saturating_sub(hmod as u64),
                elapsed_ms,
            };
            unsafe {
                m.id_buf[..id_n].copy_from_slice(&(&*slot.id_bytes.get())[..id_n]);
            }
            return Some(m);
        }
    }
    None
}

fn lookup_mod_pc_lockfree(pc: u64) -> Option<BlameMatch> {
    lookup_mod_range_lockfree(pc).or_else(|| lookup_mod_dir_lockfree(pc))
}

struct StackBufWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> StackBufWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }
    fn push_bytes(&mut self, b: &[u8]) {
        let avail = self.buf.len().saturating_sub(self.len);
        let n = b.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
    }
    fn push_u64_dec(&mut self, mut v: u64) {
        let mut tmp = [0u8; 24];
        let mut i = tmp.len();
        if v == 0 {
            self.push_bytes(b"0");
            return;
        }
        while v > 0 && i > 0 {
            i -= 1;
            tmp[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push_bytes(&tmp[i..]);
    }
    fn push_u64_hex(&mut self, v: u64, min_digits: usize) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut tmp = [b'0'; 16];
        let mut n = 0usize;
        let mut cur = v;
        loop {
            tmp[15 - n] = HEX[(cur & 0xf) as usize];
            n += 1;
            cur >>= 4;
            if cur == 0 && n >= min_digits {
                break;
            }
            if n == 16 {
                break;
            }
        }
        self.push_bytes(&tmp[16 - n..]);
    }
}

/// Lock-free, zero-heap-allocation crash blame attribution invoked from `diagnostic_crash_handler`.
/// Checks faulting RIP first, then up to 6 unwound return addresses against loaded Mod DLL ranges.
/// Writes a fixed-size blame marker file directly via Win32 `CreateFileW`/`WriteFile` for next-boot
/// auto-quarantine merge, and returns a human-readable log line if a Mod was blamed.
pub fn attribute_unhandled_crash_lockfree(
    exc_code: u32,
    rip: u64,
    stack_pcs: &[u64],
) -> Option<String> {
    let matched = lookup_mod_pc_lockfree(rip)
        .map(|m| (m, b"rip".as_slice()))
        .or_else(|| {
            stack_pcs
                .iter()
                .take(6)
                .find_map(|&pc| lookup_mod_pc_lockfree(pc).map(|m| (m, b"stack".as_slice())))
        });
    let (m, source_b) = matched?;
    let id_b = &m.id_buf[..m.id_len];
    let dll_b = &m.dll_buf[..m.dll_len];
    let rva = m.rva;
    let elapsed_ms = m.elapsed_ms;

    // Write blame file with ZERO Rust heap allocation and ZERO locks.
    if BLAME_TARGET.ready.load(Ordering::Acquire) {
        let mut out = [0u8; 1024];
        let mut w = StackBufWriter::new(&mut out);
        let prof_len = BLAME_TARGET.profile_len.load(Ordering::Acquire).min(520);
        let prof_b = unsafe { &(&*BLAME_TARGET.profile_utf8.get())[..prof_len] };
        w.push_bytes(b"schema=1\nprofile_key=");
        w.push_bytes(prof_b);
        w.push_bytes(b"\nmod_id=");
        w.push_bytes(id_b);
        w.push_bytes(b"\ndll=");
        w.push_bytes(dll_b);
        w.push_bytes(b"\nrva=0x");
        w.push_u64_hex(rva, 1);
        w.push_bytes(b"\ncode=0x");
        w.push_u64_hex(exc_code as u64, 8);
        w.push_bytes(b"\nelapsed_ms=");
        w.push_u64_dec(elapsed_ms);
        w.push_bytes(b"\nsource=");
        w.push_bytes(source_b);
        w.push_bytes(b"\n");
        let write_len = w.len;
        unsafe {
            let path_ptr = (*BLAME_TARGET.path_w.get()).as_ptr();
            let h = CreateFileW(
                path_ptr,
                GENERIC_WRITE,
                FILE_SHARE_READ,
                std::ptr::null(),
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            );
            if !h.is_null() && (h as usize) != INVALID_HANDLE_VALUE_USIZE {
                let mut written: u32 = 0;
                let _ = WriteFile(
                    h,
                    out.as_ptr(),
                    write_len as u32,
                    &mut written,
                    std::ptr::null_mut(),
                );
                let _ = FlushFileBuffers(h);
                let _ = CloseHandle(h);
            }
        }
    }

    let id_s = std::str::from_utf8(id_b).unwrap_or("?");
    let dll_s = std::str::from_utf8(dll_b).unwrap_or("?");
    let src_s = std::str::from_utf8(source_b).unwrap_or("rip");
    Some(format!(
        "[MOD_BLAME] mod={id_s} dll={dll_s}+0x{rva:x} code=0x{exc_code:08x} elapsed_ms={elapsed_ms} source={src_s}"
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashBlameRecord {
    pub profile_key: String,
    pub mod_id: String,
    pub dll: String,
    pub rva: u64,
    pub code: u32,
    pub elapsed_ms: u64,
    pub source: String,
}

pub fn parse_crash_blame_text(text: &str) -> Option<CrashBlameRecord> {
    let mut rec = CrashBlameRecord {
        profile_key: String::new(),
        mod_id: String::new(),
        dll: String::new(),
        rva: 0,
        code: 0,
        elapsed_ms: u64::MAX,
        source: "rip".to_owned(),
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "profile_key" => rec.profile_key = v.to_owned(),
            "mod_id" => rec.mod_id = v.to_owned(),
            "dll" => rec.dll = v.to_owned(),
            "rva" => {
                let hex = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).unwrap_or(v);
                rec.rva = u64::from_str_radix(hex, 16).unwrap_or(0);
            }
            "code" => {
                let hex = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).unwrap_or(v);
                rec.code = u32::from_str_radix(hex, 16).unwrap_or(0);
            }
            "elapsed_ms" => rec.elapsed_ms = v.parse::<u64>().unwrap_or(u64::MAX),
            "source" => rec.source = v.to_owned(),
            _ => {}
        }
    }
    if rec.mod_id.is_empty() || !is_valid_mod_id(&rec.mod_id) {
        return None;
    }
    Some(rec)
}

/// Merges a crash blame record into `ModsStateFile` and applies the auto-quarantine rule:
/// - `crash_count += 1`
/// - Quarantines automatically if `crash_count >= QUARANTINE_CRASH_THRESHOLD` (2)
///   OR `elapsed_ms <= BOOT_CRASH_QUARANTINE_MS` (15 s boot-loop protection).
/// Returns `(mod_id, became_quarantined)`.
pub fn apply_crash_blame_to_state(
    state_file: &mut ModsStateFile,
    fallback_profile_key: &str,
    rec: &CrashBlameRecord,
) -> (String, bool) {
    let pk = if !rec.profile_key.is_empty() {
        rec.profile_key.clone()
    } else {
        fallback_profile_key.to_owned()
    };
    let st = state_file
        .profiles
        .entry(pk)
        .or_default()
        .mods
        .entry(rec.mod_id.clone())
        .or_default();
    st.crash_count = st.crash_count.saturating_add(1);
    st.last_error_code = "ERR_MOD_UNHANDLED_CRASH".to_owned();
    st.last_error_msg = format!(
        "Unhandled 0x{:08x} at {}+0x{:x} ({}, {}ms after load)",
        rec.code, rec.dll, rec.rva, rec.source, rec.elapsed_ms
    );
    let should_quarantine =
        st.crash_count >= QUARANTINE_CRASH_THRESHOLD || rec.elapsed_ms <= BOOT_CRASH_QUARANTINE_MS;
    if should_quarantine {
        st.quarantined = true;
        st.enabled = false;
        st.last_status = "quarantined".to_owned();
    } else {
        st.last_status = "faulted".to_owned();
    }
    st.updated_utc = now_epoch_string();
    (rec.mod_id.clone(), st.quarantined)
}

/// Reads and deletes `<state_path>.blame` if present, merging attribution into `state_file`.
pub fn consume_crash_blame_file(
    state_path: &Path,
    profile_key: &str,
    state_file: &mut ModsStateFile,
) -> Option<(String, bool)> {
    let bpath = blame_path_for_state(state_path);
    if !bpath.exists() {
        return None;
    }
    let text = fs::read_to_string(&bpath).ok();
    let _ = fs::remove_file(&bpath);
    let rec = parse_crash_blame_text(text.as_deref()?)?;
    let (id, quarantined) = apply_crash_blame_to_state(state_file, profile_key, &rec);
    pc_log!(
        "[MODS] merged crash blame for '{id}': code=0x{:08x} at {}+0x{:x} elapsed={}ms quarantined={}",
        rec.code,
        rec.dll,
        rec.rva,
        rec.elapsed_ms,
        quarantined
    );
    Some((id, quarantined))
}

fn apply_seh_quarantine_policy(st: &mut ModStateEntry) -> bool {
    if st.crash_count >= QUARANTINE_CRASH_THRESHOLD {
        st.quarantined = true;
        st.enabled = false;
        st.last_status = "quarantined".to_owned();
        true
    } else {
        st.last_status = "faulted".to_owned();
        false
    }
}

// ============================================================================
// Runtime Host Context, Loader State, Management State Machine & ABI Callbacks
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModUiStatus {
    LoadedActive,
    EnabledPendingRestart,
    Disabled,
    DisabledPendingRestart,
    NotLoaded,
    PendingDelete,
    Quarantined,
    Incompatible,
    LoadFailed,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ModUiSnapshotItem {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub license: String,
    pub load_stage: String,
    pub supports_hot_stop: bool,
    pub status: ModUiStatus,
    pub enabled: bool,
    pub loaded_in_session: bool,
    pub active_in_session: bool,
    pub mapped_in_session: bool,
    pub pending_delete: bool,
    pub quarantined: bool,
    pub crash_count: u32,
    pub last_load_ms: u64,
    pub last_error_code: String,
    pub last_error_msg: String,
    pub can_enable_or_load: bool,
    pub can_disable: bool,
    pub can_uninstall: bool,
    pub can_cancel_pending_delete: bool,
}

#[derive(Debug, Clone)]
pub struct ModManagerSnapshot {
    pub bypassed: bool,
    pub bypass_reason: String,
    pub mods_dir: String,
    pub items: Vec<ModUiSnapshotItem>,
    pub pending_restart_count: usize,
    pub unloaded_new_count: usize,
}

#[derive(Debug, Clone)]
pub struct ModActionReport {
    pub ok: bool,
    pub list_changed: bool,
    pub needs_restart: bool,
    pub message_zh: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct CatalogEntry {
    id: String,
    mod_dir: PathBuf,
    manifest: Option<ModManifest>,
    partial_meta: PartialModMeta,
    dll_path: Option<PathBuf>,
    entry_sha256: Option<String>,
    scan_error: Option<ValidationError>,
    newly_discovered: bool,
}

struct ModHostContext {
    mod_id: String,
    mod_dir_utf8: String,
    mod_config_dir_utf8: String,
    log_file: Mutex<Option<File>>,
    post_upscale_handles: Mutex<Vec<u64>>,
    xinput_filter_handles: Mutex<Vec<u64>>,
}

impl ModHostContext {
    fn unregister_all_v2_callbacks(&self) {
        let pu: Vec<u64> = std::mem::take(&mut *self.post_upscale_handles.lock());
        for h in pu {
            let _ = native_unregister_post_upscale_cb(h);
        }
        let xi: Vec<u64> = std::mem::take(&mut *self.xinput_filter_handles.lock());
        for h in xi {
            let _ = crate::pc_input::unregister_xinput_filter(h);
        }
    }
}

impl Drop for ModHostContext {
    fn drop(&mut self) {
        self.unregister_all_v2_callbacks();
    }
}

struct TickEntry {
    handle: Gta6ModHandle,
    mod_id: String,
    func: Gta6ModTickFn,
    user_data: *mut c_void,
}

unsafe impl Send for TickEntry {}

fn is_incompatible_error_code(code: &str) -> bool {
    matches!(
        code,
        "ERR_GAME_BUILD_MISMATCH"
            | "ERR_API_VERSION_UNSUPPORTED"
            | "ERR_SCHEMA_UNSUPPORTED"
            | "ERR_ABI_VERSION_MISMATCH"
    )
}

fn format_status_from_scan_err(err: &ValidationError) -> &'static str {
    if is_incompatible_error_code(err.code) {
        "incompatible"
    } else {
        "load_failed"
    }
}

#[allow(dead_code)]
struct LoadedMod {
    id: String,
    manifest: ModManifest,
    dll_path: PathBuf,
    entry_sha256: String,
    module: HMODULE,
    start_kind: ModStartKind,
    stop_fn: Gta6ModStopFn,
    on_world_ready_fn: Option<Gta6ModOnWorldReadyFn>,
    active: bool,
    faulted: bool,
    // Heap-pinned host context & API table (or UTF-16 root dir for ws_start / vise_core_bootstrap mods).
    _host_ctx: Option<Box<ModHostContext>>,
    _host_api: Option<Box<Gta6ModHostApiV2>>,
    lifecycle_dir_w: Option<Vec<u16>>,
}

unsafe impl Send for LoadedMod {}

#[derive(Clone)]
struct PlannedMod {
    manifest: ModManifest,
    mod_dir: PathBuf,
    dll_path: PathBuf,
    entry_sha256: String,
}

#[allow(dead_code)]
struct ModManager {
    bypassed: bool,
    bypass_reason: String,
    safe_mode_scanned: bool,
    mods_dir: PathBuf,
    profile_key: String,
    state_path: PathBuf,
    state_file: ModsStateFile,
    catalog: BTreeMap<String, CatalogEntry>,
    planned: Vec<PlannedMod>,
    loaded: HashMap<String, LoadedMod>,
    mapped_in_session: HashSet<String>,
    tick_cbs: Vec<TickEntry>,
    next_handle: u64,
    post_init_done: bool,
    world_ready_done: bool,
}

static MOD_MGR: OnceLock<Mutex<ModManager>> = OnceLock::new();
static MODS_NEEDS_FRAME_POLL: AtomicBool = AtomicBool::new(false);
static WORLD_ACTIVE_SIGNALED: AtomicBool = AtomicBool::new(false);
static POST_INIT_CALLED: AtomicBool = AtomicBool::new(false);
static WORLD_READY_DISPATCHED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_CALLED: AtomicBool = AtomicBool::new(false);
static TICK_CB_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn enable_frame_poll_for_diag() {
    MODS_NEEDS_FRAME_POLL.store(true, Ordering::Release);
}

fn snap_version_cstr() -> &'static CStr {
    static VER: OnceLock<CString> = OnceLock::new();
    VER.get_or_init(|| {
        let raw = include_str!("../../../VERSION").trim();
        CString::new(if raw.is_empty() { "0.0.16" } else { raw })
            .unwrap_or_else(|_| CString::new("0.0.16").unwrap())
    })
    .as_c_str()
}

fn primary_image_base_and_size() -> (usize, usize) {
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if base == 0 {
        return (0, 0);
    }
    let size = unsafe {
        let dos = base as *const u8;
        if *dos == b'M' && *dos.add(1) == b'Z' {
            let lfanew = *(dos.add(0x3c) as *const u32) as usize;
            if lfanew >= 0x40 && lfanew < 0x1000 {
                let pe = dos.add(lfanew);
                if *pe == b'P' && *pe.add(1) == b'E' && *pe.add(2) == 0 && *pe.add(3) == 0 {
                    // OptionalHeader.SizeOfImage is at PE + 24 + 56 = PE + 80
                    *(pe.add(80) as *const u32) as usize
                } else {
                    0
                }
            } else {
                0
            }
        } else {
            0
        }
    };
    (base, size)
}

fn is_readable_committed_range(addr: usize, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let mut cur = addr;
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    while cur < end {
        let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let sz = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if sz == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        if (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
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

fn write_mod_log(ctx: &ModHostContext, level: i32, msg: &str) {
    let lvl = match level {
        0 => "DEBUG",
        1 => "INFO",
        2 => "WARN",
        3 => "ERROR",
        _ => "INFO",
    };
    pc_log!("[MOD:{}] [{lvl}] {msg}", ctx.mod_id);
    let mut fg = ctx.log_file.lock();
    if fg.is_none() {
        let dir = build_dir().join("mods_logs");
        let _ = fs::create_dir_all(&dir);
        if let Ok(f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{}.log", ctx.mod_id)))
        {
            *fg = Some(f);
        }
    }
    if let Some(ref mut f) = *fg {
        let _ = writeln!(f, "[{lvl}] {msg}");
        let _ = f.flush();
    }
}

fn copy_utf8_to_c_buf(src: &str, out_buf: *mut c_char, out_cap: usize) -> i32 {
    if out_buf.is_null() || out_cap == 0 {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let bytes = src.as_bytes();
    if bytes.len() + 1 > out_cap {
        return GTA6_MOD_ERR_OUT_OF_RANGE;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf as *mut u8, bytes.len());
        *(out_buf as *mut u8).add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

unsafe extern "C" fn host_log_utf8(host_ctx: *mut c_void, level: i32, msg: *const c_char) {
    if host_ctx.is_null() || msg.is_null() {
        return;
    }
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    let text = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
    write_mod_log(ctx, level, &text);
}

unsafe extern "C" fn host_get_mod_dir_utf8(
    host_ctx: *mut c_void,
    out_buf: *mut c_char,
    out_cap: usize,
) -> i32 {
    if host_ctx.is_null() {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    copy_utf8_to_c_buf(&ctx.mod_dir_utf8, out_buf, out_cap)
}

unsafe extern "C" fn host_get_mod_config_dir_utf8(
    host_ctx: *mut c_void,
    out_buf: *mut c_char,
    out_cap: usize,
) -> i32 {
    if host_ctx.is_null() {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    let _ = fs::create_dir_all(&ctx.mod_config_dir_utf8);
    copy_utf8_to_c_buf(&ctx.mod_config_dir_utf8, out_buf, out_cap)
}

unsafe extern "C" fn host_rva_read_safe(
    _host_ctx: *mut c_void,
    rva: u32,
    out_buf: *mut c_void,
    len: usize,
) -> i32 {
    if len == 0 {
        return GTA6_MOD_OK;
    }
    if out_buf.is_null() {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let (base, img_size) = primary_image_base_and_size();
    let Some(end_rva) = (rva as usize).checked_add(len) else {
        return GTA6_MOD_ERR_OUT_OF_RANGE;
    };
    if base == 0 || img_size == 0 || end_rva > img_size {
        return GTA6_MOD_ERR_OUT_OF_RANGE;
    }
    let src_addr = base.saturating_add(rva as usize);
    if !is_readable_committed_range(src_addr, len) {
        return GTA6_MOD_ERR_ACCESS_FAULT;
    }
    let mut seh = SehResult::default();
    let ok = unsafe { gta6_mod_seh_memcpy(out_buf, src_addr as *const c_void, len, &mut seh) };
    if ok != 0 && seh.caught == 0 {
        GTA6_MOD_OK
    } else {
        GTA6_MOD_ERR_ACCESS_FAULT
    }
}

unsafe extern "C" fn host_rva_write_safe(
    host_ctx: *mut c_void,
    rva: u32,
    data: *const c_void,
    len: usize,
) -> i32 {
    if len == 0 {
        return GTA6_MOD_OK;
    }
    if host_ctx.is_null() || data.is_null() {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let (base, img_size) = primary_image_base_and_size();
    let Some(end_rva) = (rva as usize).checked_add(len) else {
        return GTA6_MOD_ERR_OUT_OF_RANGE;
    };
    if base == 0 || img_size == 0 || end_rva > img_size {
        return GTA6_MOD_ERR_OUT_OF_RANGE;
    }
    if is_rva_range_protected(rva, len) {
        let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
        write_mod_log(
            ctx,
            2,
            &format!("rva_write_safe BLOCKED protected RVA 0x{rva:08x} len={len}"),
        );
        return GTA6_MOD_ERR_PROTECTED_RVA;
    }
    let dst_addr = base.saturating_add(rva as usize);
    if !is_readable_committed_range(dst_addr, len) {
        return GTA6_MOD_ERR_ACCESS_FAULT;
    }
    let mut old_prot: u32 = 0;
    let vp_ok = unsafe {
        VirtualProtect(
            dst_addr as *const c_void,
            len,
            PAGE_EXECUTE_READWRITE,
            &mut old_prot,
        )
    };
    if vp_ok == 0 {
        return GTA6_MOD_ERR_ACCESS_FAULT;
    }
    let mut seh = SehResult::default();
    let ok = unsafe { gta6_mod_seh_memcpy(dst_addr as *mut c_void, data, len, &mut seh) };
    let mut dummy: u32 = 0;
    unsafe {
        let _ = VirtualProtect(dst_addr as *const c_void, len, old_prot, &mut dummy);
        let _ = FlushInstructionCache(GetCurrentProcess(), dst_addr as *const c_void, len);
    }
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    if ok != 0 && seh.caught == 0 {
        write_mod_log(
            ctx,
            1,
            &format!("rva_write_safe rva=0x{rva:08x} len={len} OK"),
        );
        GTA6_MOD_OK
    } else {
        write_mod_log(
            ctx,
            3,
            &format!(
                "rva_write_safe rva=0x{rva:08x} len={len} SEH=0x{:08x}",
                seh.exception_code
            ),
        );
        GTA6_MOD_ERR_ACCESS_FAULT
    }
}

unsafe extern "C" fn host_hook_install(
    host_ctx: *mut c_void,
    rva: u32,
    detour_fn: *mut c_void,
    out_orig: *mut *mut c_void,
    out_handle: *mut Gta6ModHandle,
) -> i32 {
    if host_ctx.is_null() || detour_fn.is_null() || out_orig.is_null() || out_handle.is_null() {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    if is_rva_range_protected(rva, 16) {
        return GTA6_MOD_ERR_PROTECTED_RVA;
    }
    GTA6_MOD_ERR_UNSUPPORTED
}

unsafe extern "C" fn host_hook_remove(_host_ctx: *mut c_void, _handle: Gta6ModHandle) -> i32 {
    GTA6_MOD_ERR_UNSUPPORTED
}

unsafe extern "C" fn host_register_tick_cb(
    host_ctx: *mut c_void,
    fn_opt: Option<Gta6ModTickFn>,
    user_data: *mut c_void,
    out_handle: *mut Gta6ModHandle,
) -> i32 {
    let (Some(func), false, false) = (fn_opt, host_ctx.is_null(), out_handle.is_null()) else {
        return GTA6_MOD_ERR_INVALID_ARG;
    };
    let Some(mgr_lock) = MOD_MGR.get() else {
        return GTA6_MOD_ERR_INTERNAL;
    };
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    let mut mgr = mgr_lock.lock();
    mgr.next_handle = mgr.next_handle.saturating_add(1).max(1);
    let h = mgr.next_handle;
    mgr.tick_cbs.push(TickEntry {
        handle: h,
        mod_id: ctx.mod_id.clone(),
        func,
        user_data,
    });
    TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
    MODS_NEEDS_FRAME_POLL.store(true, Ordering::Release);
    unsafe {
        *out_handle = h;
    }
    GTA6_MOD_OK
}

unsafe extern "C" fn host_unregister_tick_cb(
    host_ctx: *mut c_void,
    handle: Gta6ModHandle,
) -> i32 {
    if host_ctx.is_null() || handle == 0 {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let Some(mgr_lock) = MOD_MGR.get() else {
        return GTA6_MOD_ERR_INTERNAL;
    };
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    let mut mgr = mgr_lock.lock();
    let before = mgr.tick_cbs.len();
    mgr.tick_cbs
        .retain(|e| !(e.handle == handle && e.mod_id == ctx.mod_id));
    TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
    if mgr.tick_cbs.is_empty() && WORLD_READY_DISPATCHED.load(Ordering::Acquire) {
        MODS_NEEDS_FRAME_POLL.store(false, Ordering::Release);
    }
    if mgr.tick_cbs.len() < before {
        GTA6_MOD_OK
    } else {
        GTA6_MOD_ERR_INVALID_ARG
    }
}

unsafe extern "C" fn host_is_3d_world_active(_host_ctx: *mut c_void) -> u32 {
    u32::from(is_streaming_3d_active())
}

fn read_local_ped_ptr_safe() -> usize {
    let mut ptr: usize = 0;
    let rc = unsafe {
        host_rva_read_safe(
            std::ptr::null_mut(),
            RVA_LOCAL_PLAYER_PED_PTR,
            (&mut ptr as *mut usize).cast(),
            std::mem::size_of::<usize>(),
        )
    };
    if rc == GTA6_MOD_OK { ptr } else { 0 }
}

unsafe extern "C" fn host_get_local_ped_ptr(_host_ctx: *mut c_void) -> usize {
    read_local_ped_ptr_safe()
}

unsafe extern "C" fn host_get_game_hwnd(_host_ctx: *mut c_void) -> *mut c_void {
    crate::pc_kbm::registered_hwnd()
}

unsafe extern "C" fn host_is_rva_protected(
    _host_ctx: *mut c_void,
    rva: u32,
    len: usize,
) -> u32 {
    u32::from(is_rva_range_protected(rva, len))
}

fn native_register_post_upscale_cb(
    cb: Option<Gta6ModPostUpscaleFn>,
    user_data: *mut c_void,
    out_handle: *mut u64,
) -> i32 {
    type FnReg = unsafe extern "C" fn(Option<Gta6ModPostUpscaleFn>, *mut c_void, *mut u64) -> i32;
    let wide = to_wide_z(OsStr::new("snap_native.dll"));
    let h = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if h.is_null() {
        return GTA6_MOD_ERR_UNSUPPORTED;
    }
    let Some(p) = (unsafe { GetProcAddress(h, b"gta6_native_register_post_upscale_cb\0".as_ptr()) }) else {
        return GTA6_MOD_ERR_UNSUPPORTED;
    };
    let f: FnReg = unsafe { std::mem::transmute(p) };
    unsafe { f(cb, user_data, out_handle) }
}

fn native_unregister_post_upscale_cb(handle: u64) -> i32 {
    type FnUnreg = unsafe extern "C" fn(u64) -> i32;
    let wide = to_wide_z(OsStr::new("snap_native.dll"));
    let h = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if h.is_null() {
        return GTA6_MOD_ERR_UNSUPPORTED;
    }
    let Some(p) = (unsafe { GetProcAddress(h, b"gta6_native_unregister_post_upscale_cb\0".as_ptr()) }) else {
        return GTA6_MOD_ERR_UNSUPPORTED;
    };
    let f: FnUnreg = unsafe { std::mem::transmute(p) };
    unsafe { f(handle) }
}

unsafe extern "C" fn host_register_post_upscale_cb(
    host_ctx: *mut c_void,
    fn_opt: Option<Gta6ModPostUpscaleFn>,
    user_data: *mut c_void,
    out_handle: *mut Gta6ModHandle,
) -> i32 {
    if host_ctx.is_null() || fn_opt.is_none() || out_handle.is_null() {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let mut handle: u64 = 0;
    let rc = native_register_post_upscale_cb(fn_opt, user_data, &mut handle);
    if rc == GTA6_MOD_OK && handle != 0 {
        let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
        ctx.post_upscale_handles.lock().push(handle);
        unsafe { *out_handle = handle };
    }
    rc
}

unsafe extern "C" fn host_unregister_post_upscale_cb(
    host_ctx: *mut c_void,
    handle: Gta6ModHandle,
) -> i32 {
    if host_ctx.is_null() || handle == 0 {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    let mut handles = ctx.post_upscale_handles.lock();
    let before = handles.len();
    handles.retain(|&h| h != handle);
    drop(handles);
    if before == 0 {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    native_unregister_post_upscale_cb(handle)
}

unsafe extern "C" fn host_register_xinput_filter_cb(
    host_ctx: *mut c_void,
    fn_opt: Option<Gta6ModXInputFilterFn>,
    user_data: *mut c_void,
    out_handle: *mut Gta6ModHandle,
) -> i32 {
    if host_ctx.is_null() || fn_opt.is_none() || out_handle.is_null() {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let mut handle: u64 = 0;
    let rc = crate::pc_input::register_xinput_filter(fn_opt, user_data, &mut handle);
    if rc == GTA6_MOD_OK && handle != 0 {
        let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
        ctx.xinput_filter_handles.lock().push(handle);
        unsafe { *out_handle = handle };
    }
    rc
}

unsafe extern "C" fn host_unregister_xinput_filter_cb(
    host_ctx: *mut c_void,
    handle: Gta6ModHandle,
) -> i32 {
    if host_ctx.is_null() || handle == 0 {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    let ctx = unsafe { &*(host_ctx as *const ModHostContext) };
    let mut handles = ctx.xinput_filter_handles.lock();
    let before = handles.len();
    handles.retain(|&h| h != handle);
    drop(handles);
    if before == 0 {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    crate::pc_input::unregister_xinput_filter(handle)
}

// ============================================================================
// SEH-Guarded Invocation Helpers
// ============================================================================

struct GetInfoCallCtx {
    func: Gta6ModGetInfoFn,
    info: Gta6ModInfoV1,
    rc: i32,
}

unsafe extern "C" fn thunk_get_info(p: *mut c_void) {
    let c = unsafe { &mut *(p as *mut GetInfoCallCtx) };
    c.rc = unsafe { (c.func)(&mut c.info) };
}

struct StartCallCtx {
    func: Gta6ModStartFn,
    api: *const Gta6ModHostApiV1,
    rc: i32,
}

unsafe extern "C" fn thunk_start(p: *mut c_void) {
    let c = unsafe { &mut *(p as *mut StartCallCtx) };
    c.rc = unsafe { (c.func)(c.api) };
}

struct VoidCallCtx {
    func: unsafe extern "C" fn(),
}

unsafe extern "C" fn thunk_void(p: *mut c_void) {
    let c = unsafe { &*(p as *const VoidCallCtx) };
    unsafe { (c.func)() };
}

struct TickCallCtx {
    func: Gta6ModTickFn,
    user_data: *mut c_void,
    dt: f64,
}

unsafe extern "C" fn thunk_tick(p: *mut c_void) {
    let c = unsafe { &*(p as *const TickCallCtx) };
    unsafe { (c.func)(c.user_data, c.dt) };
}

fn call_mod_get_info_seh(func: Gta6ModGetInfoFn) -> Result<(i32, Gta6ModInfoV1), SehResult> {
    let mut ctx = GetInfoCallCtx {
        func,
        info: Gta6ModInfoV1 {
            struct_size: 0,
            abi_version: 0,
            mod_id: std::ptr::null(),
            name: std::ptr::null(),
            version: std::ptr::null(),
            author: std::ptr::null(),
            flags: 0,
            reserved: 0,
        },
        rc: GTA6_MOD_ERR_INTERNAL,
    };
    let mut seh = SehResult::default();
    unsafe {
        gta6_mod_seh_call(thunk_get_info, (&mut ctx as *mut GetInfoCallCtx).cast(), &mut seh);
    }
    if seh.caught != 0 {
        Err(seh)
    } else {
        Ok((ctx.rc, ctx.info))
    }
}

fn call_mod_start_seh(func: Gta6ModStartFn, api: *const Gta6ModHostApiV1) -> Result<i32, SehResult> {
    let mut ctx = StartCallCtx {
        func,
        api,
        rc: GTA6_MOD_ERR_INTERNAL,
    };
    let mut seh = SehResult::default();
    unsafe {
        gta6_mod_seh_call(thunk_start, (&mut ctx as *mut StartCallCtx).cast(), &mut seh);
    }
    if seh.caught != 0 {
        Err(seh)
    } else {
        Ok(ctx.rc)
    }
}

struct WsStartCallCtx {
    func: WsStartFn,
    data_dir_w: *const u16,
    rc: u8,
}

unsafe extern "C" fn thunk_ws_start(p: *mut c_void) {
    let c = unsafe { &mut *(p as *mut WsStartCallCtx) };
    c.rc = unsafe { (c.func)(c.data_dir_w) };
}

fn call_ws_start_seh(func: WsStartFn, data_dir_w: *const u16) -> Result<u8, SehResult> {
    let mut ctx = WsStartCallCtx {
        func,
        data_dir_w,
        rc: 0,
    };
    let mut seh = SehResult::default();
    unsafe {
        gta6_mod_seh_call(
            thunk_ws_start,
            (&mut ctx as *mut WsStartCallCtx).cast(),
            &mut seh,
        );
    }
    if seh.caught != 0 {
        Err(seh)
    } else {
        Ok(ctx.rc)
    }
}

struct ViseBootstrapCallCtx {
    func: ViseBootstrapFn,
    root_dir_w: *const u16,
}

unsafe extern "C" fn thunk_vise_bootstrap(p: *mut c_void) {
    let c = unsafe { &mut *(p as *mut ViseBootstrapCallCtx) };
    unsafe { (c.func)(c.root_dir_w) };
}

fn call_vise_bootstrap_seh(
    func: ViseBootstrapFn,
    root_dir_w: *const u16,
) -> Result<(), SehResult> {
    let mut ctx = ViseBootstrapCallCtx { func, root_dir_w };
    let mut seh = SehResult::default();
    unsafe {
        gta6_mod_seh_call(
            thunk_vise_bootstrap,
            (&mut ctx as *mut ViseBootstrapCallCtx).cast(),
            &mut seh,
        );
    }
    if seh.caught != 0 { Err(seh) } else { Ok(()) }
}

struct SetGameImageCallCtx {
    func: SetGameImageFn,
    base: usize,
    size: usize,
}

unsafe extern "C" fn thunk_set_game_image(p: *mut c_void) {
    let c = unsafe { &mut *(p as *mut SetGameImageCallCtx) };
    unsafe { (c.func)(c.base, c.size) };
}

fn call_set_game_image_seh(
    func: SetGameImageFn,
    base: usize,
    size: usize,
) -> Result<(), SehResult> {
    let mut ctx = SetGameImageCallCtx { func, base, size };
    let mut seh = SehResult::default();
    unsafe {
        gta6_mod_seh_call(
            thunk_set_game_image,
            (&mut ctx as *mut SetGameImageCallCtx).cast(),
            &mut seh,
        );
    }
    if seh.caught != 0 { Err(seh) } else { Ok(()) }
}

fn set_vise_no_proxy_bootstrap_env() {
    let k = to_wide_z(OsStr::new("VISE_XINPUT_NO_BOOTSTRAP"));
    let v = to_wide_z(OsStr::new("1"));
    unsafe {
        let _ = SetEnvironmentVariableW(k.as_ptr(), v.as_ptr());
    }
}

fn set_env_if_unset(name: &str, value: &str) {
    if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
        return;
    }
    let k = to_wide_z(OsStr::new(name));
    let v = to_wide_z(OsStr::new(value));
    unsafe {
        let _ = SetEnvironmentVariableW(k.as_ptr(), v.as_ptr());
    }
}

fn ensure_vise_game_dir_env() {
    let ad = assets_dir().to_string_lossy().into_owned();
    if !ad.is_empty() {
        set_env_if_unset("VISE_GAME_DIR", &ad);
    }
}

fn sync_mod_compat_guards(any_active: bool) {
    crate::pc_mod_ttpf::set_active(any_active);
    crate::pc_kbm::set_community_mod_overlay_guard(any_active);
}

fn call_mod_void_seh(func: unsafe extern "C" fn()) -> Result<(), SehResult> {
    let mut ctx = VoidCallCtx { func };
    let mut seh = SehResult::default();
    unsafe {
        gta6_mod_seh_call(thunk_void, (&mut ctx as *mut VoidCallCtx).cast(), &mut seh);
    }
    if seh.caught != 0 { Err(seh) } else { Ok(()) }
}

fn call_mod_tick_seh(func: Gta6ModTickFn, user_data: *mut c_void, dt: f64) -> Result<(), SehResult> {
    let mut ctx = TickCallCtx { func, user_data, dt };
    let mut seh = SehResult::default();
    unsafe {
        gta6_mod_seh_call(thunk_tick, (&mut ctx as *mut TickCallCtx).cast(), &mut seh);
    }
    if seh.caught != 0 { Err(seh) } else { Ok(()) }
}

// ============================================================================
// Core Scan & Load Implementation
// ============================================================================

fn load_single_mod(
    plan: &PlannedMod,
    state_entry: &mut ModStateEntry,
) -> (Result<LoadedMod, ValidationError>, bool) {
    let t0 = Instant::now();
    if is_known_rpf9_hijacker_dll(&plan.dll_path) {
        return (
            Err(ValidationError::new(
                "ERR_CONFLICT_RPF9_HIJACKER",
                "WardrobeStudioArchives.dll hijacks base-game RPF9 opens and breaks Snap PC RPF9 signature verification",
            )),
            false,
        );
    }
    // Enable the universal Mod `.ttpf` PC Native v2 cache resolver and overlay KBM guard
    // BEFORE any mod entrypoint runs (so early mounts during bootstrap resolve seamlessly).
    sync_mod_compat_guards(true);
    // If loading a VISE core DLL directly from Mods/<id>/, disable VISE's xinput1_4 proxy
    // bootstrap and publish VISE_GAME_DIR BEFORE LoadLibraryExW so an unused xinput1_4.dll
    // cannot spawn a duplicate bootstrap thread and VISE plugins locate `data/ttdb`.
    if pe64_file_has_exports(
        &plan.dll_path,
        &["vise_core_bootstrap", "vise_core_shutdown"],
    ) {
        set_vise_no_proxy_bootstrap_env();
        ensure_vise_game_dir_env();
        if plan
            .dll_path
            .parent()
            .is_some_and(|p| p.join("xinput1_4.dll").is_file())
        {
            pc_log!(
                "[MODS] info: '{}' contains unused xinput1_4.dll proxy; Snap invokes vise_core_bootstrap directly (set VISE_XINPUT_NO_BOOTSTRAP=1)",
                plan.manifest.id
            );
        }
    } else if pe64_file_has_exports(
        &plan.dll_path,
        &["scriptRegister", "nativeCall", "getGameBase"],
    ) {
        ensure_vise_game_dir_env();
    }
    let dll_w = to_wide_z(plan.dll_path.as_os_str());
    let hmod = unsafe {
        LoadLibraryExW(
            dll_w.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    };
    if hmod.is_null() {
        let err = std::io::Error::last_os_error();
        return (
            Err(ValidationError::new(
                "ERR_LOAD_LIBRARY_FAILED",
                format!("LoadLibraryExW failed: {err}"),
            )),
            false,
        );
    }

    let get_info_raw = unsafe { GetProcAddress(hmod, b"Gta6ModGetInfo\0".as_ptr()) };
    let start_raw = unsafe { GetProcAddress(hmod, b"Gta6ModStart\0".as_ptr()) };
    let stop_raw = unsafe { GetProcAddress(hmod, b"Gta6ModStop\0".as_ptr()) };
    let world_ready_raw = unsafe { GetProcAddress(hmod, b"Gta6ModOnWorldReady\0".as_ptr()) };

    // Native standalone lifecycle export pairs when primary Snap Mod SDK exports are absent:
    // 1. `ws_start(LPCWSTR data_dir) -> u8` + `ws_stop()`
    // 2. `vise_core_bootstrap(LPCWSTR root_dir)` + `vise_core_shutdown()` (VISE core runtime)
    // Zero compatibility bridge: direct in-process invocation under SEH with full crash attribution.
    if get_info_raw.is_none() && start_raw.is_none() && stop_raw.is_none() {
        let ws_start_raw = unsafe { GetProcAddress(hmod, b"ws_start\0".as_ptr()) };
        let ws_stop_raw = unsafe { GetProcAddress(hmod, b"ws_stop\0".as_ptr()) };
        if let (Some(ws_st_p), Some(ws_sp_p)) = (ws_start_raw, ws_stop_raw) {
            register_loaded_mod_range(&plan.manifest.id, &plan.dll_path, hmod);
            register_loaded_mod_dir(&plan.manifest.id, &plan.mod_dir);
            let ws_start_fn: WsStartFn = unsafe { std::mem::transmute(ws_st_p) };
            let ws_stop_fn: Gta6ModStopFn = unsafe { std::mem::transmute(ws_sp_p) };
            let data_dir = plan
                .dll_path
                .parent()
                .map(|p| canonicalize_dir_string(p))
                .unwrap_or_else(|| canonicalize_dir_string(&plan.mod_dir));
            let data_dir_w = to_wide_z(OsStr::new(&data_dir));
            match call_ws_start_seh(ws_start_fn, data_dir_w.as_ptr()) {
                Ok(rc) if rc != 0 => {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    state_entry.last_status = "loaded_active".to_owned();
                    state_entry.last_error_code.clear();
                    state_entry.last_error_msg.clear();
                    state_entry.last_load_ms = elapsed_ms;
                    state_entry.last_version = plan.manifest.version.clone();
                    state_entry.last_game_build = CURRENT_GAME_BUILD.to_owned();
                    state_entry.last_entry_sha256 = plan.entry_sha256.clone();
                    state_entry.updated_utc = now_epoch_string();
                    pc_log!(
                        "[MODS] loaded '{}' via native ws_start/ws_stop (data_dir='{}', {} ms, sha256={}..)",
                        plan.manifest.id,
                        data_dir,
                        elapsed_ms,
                        &plan.entry_sha256[..12.min(plan.entry_sha256.len())]
                    );
                    let mut m = plan.manifest.clone();
                    m.supports_hot_stop = true;
                    return (
                        Ok(LoadedMod {
                            id: plan.manifest.id.clone(),
                            manifest: m,
                            dll_path: plan.dll_path.clone(),
                            entry_sha256: plan.entry_sha256.clone(),
                            module: hmod,
                            start_kind: ModStartKind::WsLifecycle(ws_start_fn),
                            stop_fn: ws_stop_fn,
                            on_world_ready_fn: None,
                            active: true,
                            faulted: false,
                            _host_ctx: None,
                            _host_api: None,
                            lifecycle_dir_w: Some(data_dir_w),
                        }),
                        true,
                    );
                }
                Ok(_) => {
                    return (
                        Err(ValidationError::new(
                            "ERR_START_FAILED",
                            "ws_start returned 0 (module refused to start for this process/build)",
                        )),
                        true,
                    );
                }
                Err(seh) => {
                    state_entry.crash_count = state_entry.crash_count.saturating_add(1);
                    return (
                        Err(ValidationError::new(
                            "ERR_MOD_FAULTED_START",
                            format!(
                                "SEH 0x{:08x} at 0x{:x} in ws_start (isolated; host continues)",
                                seh.exception_code, seh.exception_addr
                            ),
                        )),
                        true,
                    );
                }
            }
        }

        let vise_boot_raw = unsafe { GetProcAddress(hmod, b"vise_core_bootstrap\0".as_ptr()) };
        let vise_stop_raw = unsafe { GetProcAddress(hmod, b"vise_core_shutdown\0".as_ptr()) };
        if let (Some(vb_p), Some(vs_p)) = (vise_boot_raw, vise_stop_raw) {
            register_loaded_mod_range(&plan.manifest.id, &plan.dll_path, hmod);
            register_loaded_mod_dir(&plan.manifest.id, &plan.mod_dir);
            if let Some(parent) = plan.dll_path.parent() {
                register_loaded_mod_dir(&plan.manifest.id, parent);
            }
            let vise_boot_fn: ViseBootstrapFn = unsafe { std::mem::transmute(vb_p) };
            let vise_stop_fn: Gta6ModStopFn = unsafe { std::mem::transmute(vs_p) };
            let root_dir = plan
                .dll_path
                .parent()
                .map(|p| canonicalize_dir_string(p))
                .unwrap_or_else(|| canonicalize_dir_string(&plan.mod_dir));
            // Non-blocking diagnostic hints only (never alters or blocks user-installed plugins).
            let root_path = Path::new(&root_dir);
            if root_path.join("plugins").join("vise-mnk.asi").is_file() {
                pc_log!(
                    "[MODS] info: '{}' has plugins/vise-mnk.asi (may overlap with Snap native KBM)",
                    plan.manifest.id
                );
            }
            if root_path.join("plugins").join("vise-vfs.asi").is_file() {
                pc_log!(
                    "[MODS] info: '{}' has plugins/vise-vfs.asi (Snap uses offline-cooked PC assets without Xbox DirectStorage COM)",
                    plan.manifest.id
                );
            }
            let root_dir_w = to_wide_z(OsStr::new(&root_dir));
            let (game_base, game_image_size) = primary_image_base_and_size();
            if game_base != 0 && game_image_size != 0 {
                if let Some(set_img_raw) =
                    unsafe { GetProcAddress(hmod, b"vise_core_set_game_image\0".as_ptr()) }
                {
                    let set_img_fn: SetGameImageFn = unsafe { std::mem::transmute(set_img_raw) };
                    match call_set_game_image_seh(set_img_fn, game_base, game_image_size) {
                        Ok(()) => pc_log!(
                            "[MODS] '{}' vise_core_set_game_image(base={game_base:#x}, size={game_image_size:#x}) OK",
                            plan.manifest.id
                        ),
                        Err(seh) => pc_log!(
                            "[MODS] WARN: '{}' vise_core_set_game_image SEH=0x{:08x} at 0x{:x}",
                            plan.manifest.id,
                            seh.exception_code,
                            seh.exception_addr
                        ),
                    }
                }
            }
            match call_vise_bootstrap_seh(vise_boot_fn, root_dir_w.as_ptr()) {
                Ok(()) => {
                    let elapsed_ms = t0.elapsed().as_millis() as u64;
                    if elapsed_ms > SLOW_MOD_START_WARN_MS {
                        pc_log!(
                            "[MODS] WARN: '{}' vise_core_bootstrap took {} ms (budget {} ms)",
                            plan.manifest.id,
                            elapsed_ms,
                            SLOW_MOD_START_WARN_MS
                        );
                    }
                    state_entry.last_status = "loaded_active".to_owned();
                    state_entry.last_error_code.clear();
                    state_entry.last_error_msg.clear();
                    state_entry.last_load_ms = elapsed_ms;
                    state_entry.last_version = plan.manifest.version.clone();
                    state_entry.last_game_build = CURRENT_GAME_BUILD.to_owned();
                    state_entry.last_entry_sha256 = plan.entry_sha256.clone();
                    state_entry.updated_utc = now_epoch_string();
                    pc_log!(
                        "[MODS] loaded '{}' via native VISE core lifecycle (root_dir='{}', {} ms, sha256={}..)",
                        plan.manifest.id,
                        root_dir,
                        elapsed_ms,
                        &plan.entry_sha256[..12.min(plan.entry_sha256.len())]
                    );
                    let mut m = plan.manifest.clone();
                    m.supports_hot_stop = true;
                    return (
                        Ok(LoadedMod {
                            id: plan.manifest.id.clone(),
                            manifest: m,
                            dll_path: plan.dll_path.clone(),
                            entry_sha256: plan.entry_sha256.clone(),
                            module: hmod,
                            start_kind: ModStartKind::ViseLifecycle(vise_boot_fn),
                            stop_fn: vise_stop_fn,
                            on_world_ready_fn: None,
                            active: true,
                            faulted: false,
                            _host_ctx: None,
                            _host_api: None,
                            lifecycle_dir_w: Some(root_dir_w),
                        }),
                        true,
                    );
                }
                Err(seh) => {
                    state_entry.crash_count = state_entry.crash_count.saturating_add(1);
                    return (
                        Err(ValidationError::new(
                            "ERR_MOD_FAULTED_START",
                            format!(
                                "SEH 0x{:08x} at 0x{:x} in vise_core_bootstrap (isolated; host continues)",
                                seh.exception_code, seh.exception_addr
                            ),
                        )),
                        true,
                    );
                }
            }
        }

        // 3. Standalone ViceHook host (`scriptRegister` + `nativeCall` + `getGameBase`)
        let vh_reg = unsafe { GetProcAddress(hmod, b"scriptRegister\0".as_ptr()) };
        let vh_call = unsafe { GetProcAddress(hmod, b"nativeCall\0".as_ptr()) };
        let vh_base = unsafe { GetProcAddress(hmod, b"getGameBase\0".as_ptr()) };
        if vh_reg.is_some() && vh_call.is_some() && vh_base.is_some() {
            register_loaded_mod_range(&plan.manifest.id, &plan.dll_path, hmod);
            register_loaded_mod_dir(&plan.manifest.id, &plan.mod_dir);
            if let Some(parent) = plan.dll_path.parent() {
                register_loaded_mod_dir(&plan.manifest.id, parent);
            }
            let (game_base, game_image_size) = primary_image_base_and_size();
            if game_base != 0 && game_image_size != 0 {
                if let Some(set_img_raw) =
                    unsafe { GetProcAddress(hmod, b"gameImageSet\0".as_ptr()) }
                {
                    let set_img_fn: SetGameImageFn = unsafe { std::mem::transmute(set_img_raw) };
                    match call_set_game_image_seh(set_img_fn, game_base, game_image_size) {
                        Ok(()) => pc_log!(
                            "[MODS] '{}' ViceHook gameImageSet(base={game_base:#x}, size={game_image_size:#x}) OK",
                            plan.manifest.id
                        ),
                        Err(seh) => pc_log!(
                            "[MODS] WARN: '{}' ViceHook gameImageSet SEH=0x{:08x} at 0x{:x}",
                            plan.manifest.id,
                            seh.exception_code,
                            seh.exception_addr
                        ),
                    }
                }
            }
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            state_entry.last_status = "loaded_active".to_owned();
            state_entry.last_error_code.clear();
            state_entry.last_error_msg.clear();
            state_entry.last_load_ms = elapsed_ms;
            state_entry.last_version = plan.manifest.version.clone();
            state_entry.last_game_build = CURRENT_GAME_BUILD.to_owned();
            state_entry.last_entry_sha256 = plan.entry_sha256.clone();
            state_entry.updated_utc = now_epoch_string();
            pc_log!(
                "[MODS] loaded '{}' via standalone ViceHook host ({} ms, sha256={}..)",
                plan.manifest.id,
                elapsed_ms,
                &plan.entry_sha256[..12.min(plan.entry_sha256.len())]
            );
            let mut m = plan.manifest.clone();
            m.supports_hot_stop = false;
            return (
                Ok(LoadedMod {
                    id: plan.manifest.id.clone(),
                    manifest: m,
                    dll_path: plan.dll_path.clone(),
                    entry_sha256: plan.entry_sha256.clone(),
                    module: hmod,
                    start_kind: ModStartKind::ViceHookHost,
                    stop_fn: noop_mod_stop,
                    on_world_ready_fn: None,
                    active: true,
                    faulted: false,
                    _host_ctx: None,
                    _host_api: None,
                    lifecycle_dir_w: None,
                }),
                true,
            );
        }
    }

    let (Some(gi_p), Some(st_p), Some(sp_p)) = (get_info_raw, start_raw, stop_raw) else {
        // Safe to unload immediately because zero mod code beyond DllMain has executed.
        unsafe {
            let _ = FreeLibrary(hmod);
        }
        return (
            Err(ValidationError::new(
                "ERR_MISSING_EXPORT",
                "missing required export(s): Gta6ModGetInfo/Start/Stop, ws_start/ws_stop, or vise_core_bootstrap/vise_core_shutdown",
            )),
            false,
        );
    };

    // Register module address range and mod directory BEFORE calling any mod code so any
    // unhandled crash (including from child DLLs or threads spawned inside Gta6ModStart) is
    // immediately attributable.
    register_loaded_mod_range(&plan.manifest.id, &plan.dll_path, hmod);
    register_loaded_mod_dir(&plan.manifest.id, &plan.mod_dir);

    let get_info_fn: Gta6ModGetInfoFn = unsafe { std::mem::transmute(gi_p) };
    let start_fn: Gta6ModStartFn = unsafe { std::mem::transmute(st_p) };
    let stop_fn: Gta6ModStopFn = unsafe { std::mem::transmute(sp_p) };
    let on_world_ready_fn: Option<Gta6ModOnWorldReadyFn> =
        world_ready_raw.map(|p| unsafe { std::mem::transmute(p) });

    let (gi_rc, info) = match call_mod_get_info_seh(get_info_fn) {
        Ok(r) => r,
        Err(seh) => {
            state_entry.crash_count = state_entry.crash_count.saturating_add(1);
            return (
                Err(ValidationError::new(
                    "ERR_MOD_FAULTED_GET_INFO",
                    format!(
                        "SEH 0x{:08x} at 0x{:x} in Gta6ModGetInfo",
                        seh.exception_code, seh.exception_addr
                    ),
                )),
                true,
            );
        }
    };
    if gi_rc != GTA6_MOD_OK {
        return (
            Err(ValidationError::new(
                "ERR_GET_INFO_FAILED",
                format!("Gta6ModGetInfo returned {gi_rc}"),
            )),
            true,
        );
    }
    if (info.struct_size as usize) < std::mem::size_of::<Gta6ModInfoV1>()
        || info.abi_version < MOD_ABI_VERSION
        || info.abi_version > MOD_ABI_VERSION_MAX
    {
        return (
            Err(ValidationError::new(
                "ERR_ABI_MISMATCH",
                format!(
                    "Gta6ModInfoV1 size={} abi={} incompatible (supported {MOD_ABI_VERSION}..={MOD_ABI_VERSION_MAX})",
                    info.struct_size, info.abi_version
                ),
            )),
            true,
        );
    }
    if info.mod_id.is_null() {
        return (
            Err(ValidationError::new(
                "ERR_ID_MISMATCH",
                "Gta6ModInfoV1.mod_id is NULL",
            )),
            true,
        );
    }
    let abi_id = unsafe { CStr::from_ptr(info.mod_id) }.to_string_lossy();
    if abi_id != plan.manifest.id {
        return (
            Err(ValidationError::new(
                "ERR_ID_MISMATCH",
                format!(
                    "Gta6ModInfoV1.mod_id '{abi_id}' != manifest id '{}'",
                    plan.manifest.id
                ),
            )),
            true,
        );
    }

    let mut host_ctx = Box::new(ModHostContext {
        mod_id: plan.manifest.id.clone(),
        mod_dir_utf8: plan.mod_dir.to_string_lossy().into_owned(),
        mod_config_dir_utf8: plan.mod_dir.join("config").to_string_lossy().into_owned(),
        log_file: Mutex::new(None),
        post_upscale_handles: Mutex::new(Vec::new()),
        xinput_filter_handles: Mutex::new(Vec::new()),
    });
    let host_ctx_ptr: *mut c_void = (&mut *host_ctx as *mut ModHostContext).cast();

    let (game_base, game_image_size) = primary_image_base_and_size();
    // Echo the mod's declared `info.abi_version` (1 or 2) so existing v1 mods checking
    // `host->abi_version == 1` stay 100% compatible, while always populating the full V2 table
    // (`struct_size = sizeof(Gta6ModHostApiV2)`) for both v2 mods and `GTA6_MOD_HOST_AS_V2`.
    let host_api = Box::new(Gta6ModHostApiV2 {
        v1: Gta6ModHostApiV1 {
            struct_size: std::mem::size_of::<Gta6ModHostApiV2>() as u32,
            abi_version: info.abi_version,
            host_ctx: host_ctx_ptr,
            game_base,
            game_image_size,
            game_build: c"1.0.2.1".as_ptr(),
            snap_version: snap_version_cstr().as_ptr(),
            log_utf8: host_log_utf8,
            get_mod_dir_utf8: host_get_mod_dir_utf8,
            get_mod_config_dir_utf8: host_get_mod_config_dir_utf8,
            rva_read_safe: host_rva_read_safe,
            rva_write_safe: host_rva_write_safe,
            hook_install: host_hook_install,
            hook_remove: host_hook_remove,
            register_tick_cb: host_register_tick_cb,
            unregister_tick_cb: host_unregister_tick_cb,
            is_3d_world_active: host_is_3d_world_active,
            get_local_ped_ptr: host_get_local_ped_ptr,
            get_game_hwnd: host_get_game_hwnd,
            is_rva_protected: host_is_rva_protected,
        },
        register_post_upscale_cb: host_register_post_upscale_cb,
        unregister_post_upscale_cb: host_unregister_post_upscale_cb,
        register_xinput_filter_cb: host_register_xinput_filter_cb,
        unregister_xinput_filter_cb: host_unregister_xinput_filter_cb,
    });
    let api_ptr: *const Gta6ModHostApiV1 = &host_api.v1;

    match call_mod_start_seh(start_fn, api_ptr) {
        Ok(rc) if rc == GTA6_MOD_OK => {
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            if elapsed_ms > SLOW_MOD_START_WARN_MS {
                pc_log!(
                    "[MODS] WARN: mod '{}' took {} ms to start (> {} ms)",
                    plan.manifest.id,
                    elapsed_ms,
                    SLOW_MOD_START_WARN_MS
                );
            }
            state_entry.last_status = "loaded_active".to_owned();
            state_entry.last_error_code.clear();
            state_entry.last_error_msg.clear();
            state_entry.last_load_ms = elapsed_ms;
            state_entry.last_version = plan.manifest.version.clone();
            state_entry.last_game_build = CURRENT_GAME_BUILD.to_owned();
            state_entry.last_entry_sha256 = plan.entry_sha256.clone();
            state_entry.updated_utc = now_epoch_string();
            pc_log!(
                "[MODS] loaded '{}' v{} by {} (stage={}, {} ms, sha256={}..)",
                plan.manifest.id,
                plan.manifest.version,
                plan.manifest.author,
                plan.manifest.load_stage.as_str(),
                elapsed_ms,
                &plan.entry_sha256[..12.min(plan.entry_sha256.len())]
            );
            (
                Ok(LoadedMod {
                    id: plan.manifest.id.clone(),
                    manifest: plan.manifest.clone(),
                    dll_path: plan.dll_path.clone(),
                    entry_sha256: plan.entry_sha256.clone(),
                    module: hmod,
                    start_kind: ModStartKind::Gta6Abi(start_fn),
                    stop_fn,
                    on_world_ready_fn,
                    active: true,
                    faulted: false,
                    _host_ctx: Some(host_ctx),
                    _host_api: Some(host_api),
                    lifecycle_dir_w: None,
                }),
                true,
            )
        }
        Ok(rc) => (
            Err(ValidationError::new(
                "ERR_START_FAILED",
                format!("Gta6ModStart returned error {rc}"),
            )),
            true,
        ),
        Err(seh) => {
            state_entry.crash_count = state_entry.crash_count.saturating_add(1);
            // Do NOT call FreeLibrary after a fault inside Gta6ModStart to avoid loader-lock/UAF cascade.
            (
                Err(ValidationError::new(
                    "ERR_MOD_FAULTED_START",
                    format!(
                        "SEH 0x{:08x} at 0x{:x} in Gta6ModStart (isolated; host continues)",
                        seh.exception_code, seh.exception_addr
                    ),
                )),
                true,
            )
        }
    }
}

struct DiskScanResult {
    discovered_dirs: usize,
    catalog: BTreeMap<String, CatalogEntry>,
    valid_manifests: BTreeMap<String, ModManifest>,
    verified_entries: HashMap<String, (PathBuf, PathBuf, String)>,
    scan_errors: BTreeMap<String, ValidationError>,
}

fn scan_mods_directory_on_disk(mods_dir: &Path) -> DiskScanResult {
    let mut catalog: BTreeMap<String, CatalogEntry> = BTreeMap::new();
    let mut valid_manifests: BTreeMap<String, ModManifest> = BTreeMap::new();
    let mut verified_entries: HashMap<String, (PathBuf, PathBuf, String)> = HashMap::new();
    let mut scan_errors: BTreeMap<String, ValidationError> = BTreeMap::new();
    let mut discovered_dirs = 0usize;

    let Ok(rd) = fs::read_dir(mods_dir) else {
        return DiskScanResult {
            discovered_dirs,
            catalog,
            valid_manifests,
            verified_entries,
            scan_errors,
        };
    };

    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for path in entries {
        let Some(name_os) = path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().into_owned();
        if path.is_file() {
            if name.to_ascii_lowercase().ends_with(".dll") {
                pc_log!(
                    "[MODS] WARN: ignoring loose DLL '{}' in Mods root (must be inside Mods/<id>/ with mod.json)",
                    name
                );
            }
            continue;
        }
        if !path.is_dir() || name.starts_with('_') {
            continue;
        }
        discovered_dirs += 1;
        let mut insert_err = |id: String, dir: PathBuf, pmeta: PartialModMeta, err: ValidationError| {
            pc_log!("[MODS] SKIP '{id}': {} ({})", err.code, err.message);
            scan_errors.insert(id.clone(), err.clone());
            catalog.insert(
                id.clone(),
                CatalogEntry {
                    id,
                    mod_dir: dir,
                    manifest: None,
                    partial_meta: pmeta,
                    dll_path: None,
                    entry_sha256: None,
                    scan_error: Some(err),
                    newly_discovered: false,
                },
            );
        };

        if !is_valid_mod_id(&name) {
            insert_err(
                name.clone(),
                path,
                PartialModMeta::default(),
                ValidationError::new("ERR_ID_MISMATCH", format!("invalid mod folder name '{name}'")),
            );
            continue;
        }
        if is_reparse_point(&path) {
            insert_err(
                name,
                path,
                PartialModMeta::default(),
                ValidationError::new(
                    "ERR_ENTRY_PATH_ESCAPE",
                    "mod folder is a reparse point / junction / symlink",
                ),
            );
            continue;
        }
        let manifest_path = path.join("mod.json");
        if is_reparse_point(&manifest_path) {
            insert_err(
                name,
                path,
                PartialModMeta::default(),
                ValidationError::new(
                    "ERR_ENTRY_PATH_ESCAPE",
                    "mod.json is a reparse point / symlink",
                ),
            );
            continue;
        }
        let meta = match fs::metadata(&manifest_path) {
            Ok(m) if m.is_file() => m,
            _ => {
                if let Some((standalone_manifest, canon_dll, sha256, kind_label)) =
                    discover_standalone_lifecycle_mod(&name, &path)
                {
                    pc_log!(
                        "[MODS] discovered standalone {kind_label} mod '{}' (entry='{}')",
                        name,
                        standalone_manifest.entry
                    );
                    verified_entries.insert(
                        name.clone(),
                        (path.clone(), canon_dll.clone(), sha256.clone()),
                    );
                    valid_manifests.insert(name.clone(), standalone_manifest.clone());
                    catalog.insert(
                        name.clone(),
                        CatalogEntry {
                            id: name,
                            mod_dir: path,
                            manifest: Some(standalone_manifest),
                            partial_meta: PartialModMeta::default(),
                            dll_path: Some(canon_dll),
                            entry_sha256: Some(sha256),
                            scan_error: None,
                            newly_discovered: false,
                        },
                    );
                    continue;
                }
                insert_err(
                    name,
                    path,
                    PartialModMeta::default(),
                    ValidationError::new("ERR_MANIFEST_MISSING", "missing mod.json"),
                );
                continue;
            }
        };
        if meta.len() > MAX_MANIFEST_BYTES {
            insert_err(
                name,
                path,
                PartialModMeta::default(),
                ValidationError::new(
                    "ERR_MANIFEST_TOO_LARGE",
                    format!("mod.json exceeds {} bytes", MAX_MANIFEST_BYTES),
                ),
            );
            continue;
        }
        let json_text = match fs::read_to_string(&manifest_path) {
            Ok(s) => s,
            Err(e) => {
                insert_err(
                    name,
                    path,
                    PartialModMeta::default(),
                    ValidationError::new(
                        "ERR_MANIFEST_JSON_INVALID",
                        format!("cannot read UTF-8 mod.json: {e}"),
                    ),
                );
                continue;
            }
        };
        let partial_meta = extract_partial_manifest_meta(&json_text);
        let manifest = match parse_and_validate_manifest(&name, &json_text, CURRENT_GAME_BUILD) {
            Ok(m) => m,
            Err(err) => {
                insert_err(name, path, partial_meta, err);
                continue;
            }
        };
        match verify_mod_entry_dll(&path, &manifest.entry) {
            Ok((canon_dll, sha256)) => {
                verified_entries.insert(
                    name.clone(),
                    (path.clone(), canon_dll.clone(), sha256.clone()),
                );
                valid_manifests.insert(name.clone(), manifest.clone());
                catalog.insert(
                    name.clone(),
                    CatalogEntry {
                        id: name,
                        mod_dir: path,
                        manifest: Some(manifest),
                        partial_meta,
                        dll_path: Some(canon_dll),
                        entry_sha256: Some(sha256),
                        scan_error: None,
                        newly_discovered: false,
                    },
                );
            }
            Err(err) => {
                insert_err(name, path, partial_meta, err);
            }
        }
    }

    DiskScanResult {
        discovered_dirs,
        catalog,
        valid_manifests,
        verified_entries,
        scan_errors,
    }
}

/// Phase 1/2 boot scan invoked by `gta6_pc_early_init`.
/// Merges any prior crash blame, executes `pending_delete` cleanup, and validates manifests ONLY
/// (zero `LoadLibraryExW` here).
pub fn early_init() {
    let bypass = current_bypass_reason();
    let mods_dir = mods_dir_path();
    let state_path = mods_state_path();

    if let Some(reason) = bypass {
        pc_log!("[MODS] bypassed ({reason}): 0 scan, 0 DLL loaded");
        let _ = MOD_MGR.set(Mutex::new(ModManager {
            bypassed: true,
            bypass_reason: reason.to_owned(),
            safe_mode_scanned: false,
            mods_dir,
            profile_key: String::new(),
            state_path,
            state_file: ModsStateFile::default(),
            catalog: BTreeMap::new(),
            planned: Vec::new(),
            loaded: HashMap::new(),
            mapped_in_session: HashSet::new(),
            tick_cbs: Vec::new(),
            next_handle: 0,
            post_init_done: true,
            world_ready_done: true,
        }));
        return;
    }

    pc_log!(
        "[MODS] early_init: mods_dir={} state={} protected_rvas={}",
        mods_dir.display(),
        state_path.display(),
        protected_rva_count()
    );

    let mods_dir_exists = mods_dir.is_dir();
    let profile_key = canonicalize_dir_string(&mods_dir);
    configure_blame_target(&state_path, &profile_key);

    let (mut state_file, recovered_corrupt) = load_state_file_with_recovery(&state_path);
    let mut state_dirty = recovered_corrupt;

    // 0. Merge any lock-free unhandled crash blame written by diagnostic_crash_handler on prior crash.
    if consume_crash_blame_file(&state_path, &profile_key, &mut state_file).is_some() {
        state_dirty = true;
    }

    // 1. Clean pending_delete entries before anything is loaded.
    if let Some(prof) = state_file.profiles.get_mut(&profile_key) {
        let deleted = execute_pending_deletes(&mods_dir, prof);
        if !deleted.is_empty() {
            state_dirty = true;
        }
    }

    if !mods_dir_exists {
        if state_dirty {
            let _ = save_state_file_atomic(&state_path, &state_file);
        }
        pc_log!(
            "[MODS] Mods directory absent ({}); 0 mods discovered",
            mods_dir.display()
        );
        let _ = MOD_MGR.set(Mutex::new(ModManager {
            bypassed: false,
            bypass_reason: String::new(),
            safe_mode_scanned: false,
            mods_dir,
            profile_key,
            state_path,
            state_file,
            catalog: BTreeMap::new(),
            planned: Vec::new(),
            loaded: HashMap::new(),
            mapped_in_session: HashSet::new(),
            tick_cbs: Vec::new(),
            next_handle: 0,
            post_init_done: false,
            world_ready_done: false,
        }));
        return;
    }

    let mut scan = scan_mods_directory_on_disk(&mods_dir);
    let mut planned = Vec::new();
    if scan.discovered_dirs > 0 || state_dirty {
        let prof = state_file.profiles.entry(profile_key.clone()).or_default();
        for (id, err) in &scan.scan_errors {
            let st = prof.mods.entry(id.clone()).or_default();
            st.last_status = format_status_from_scan_err(err).to_owned();
            st.last_error_code = err.code.to_owned();
            st.last_error_msg = err.message.clone();
            st.updated_utc = now_epoch_string();
            state_dirty = true;
        }
        let mut enabled_ids = BTreeSet::new();
        for (id, m) in &scan.valid_manifests {
            let st = prof.mods.entry(id.clone()).or_default();
            st.last_version = m.version.clone();
            st.last_game_build = CURRENT_GAME_BUILD.to_owned();
            if st.quarantined {
                st.last_status = "quarantined".to_owned();
                pc_log!("[MODS] SKIP '{id}': quarantined (crash_count={})", st.crash_count);
            } else if !st.enabled {
                st.last_status = "disabled".to_owned();
                st.last_error_code.clear();
                st.last_error_msg.clear();
            } else {
                enabled_ids.insert(id.clone());
            }
            state_dirty = true;
        }

        let plan_res = resolve_dependency_plan(&scan.valid_manifests, &enabled_ids);
        for (id, err) in &plan_res.rejected {
            pc_log!("[MODS] SKIP '{id}': {} ({})", err.code, err.message);
            if let Some(cat) = scan.catalog.get_mut(id) {
                cat.scan_error = Some(err.clone());
            }
            let st = prof.mods.entry(id.clone()).or_default();
            st.last_status = "load_failed".to_owned();
            st.last_error_code = err.code.to_owned();
            st.last_error_msg = err.message.clone();
            st.updated_utc = now_epoch_string();
        }
        for id in plan_res.load_order {
            if let (Some(manifest), Some((mod_dir, dll_path, entry_sha256))) =
                (scan.valid_manifests.get(&id), scan.verified_entries.remove(&id))
            {
                planned.push(PlannedMod {
                    manifest: manifest.clone(),
                    mod_dir,
                    dll_path,
                    entry_sha256,
                });
            }
        }
        if state_dirty
            && let Err(e) = save_state_file_atomic(&state_path, &state_file)
        {
            pc_log!("[MODS] WARN: failed saving {}: {e}", state_path.display());
        }
    }

    let plan_count = planned.len();
    if plan_count > 0 {
        MODS_NEEDS_FRAME_POLL.store(true, Ordering::Release);
    }
    pc_log!(
        "[MODS] early_init scan done: dirs={} planned={plan_count} errors={}",
        scan.discovered_dirs,
        scan.scan_errors.len()
    );

    let _ = MOD_MGR.set(Mutex::new(ModManager {
        bypassed: false,
        bypass_reason: String::new(),
        safe_mode_scanned: false,
        mods_dir,
        profile_key,
        state_path,
        state_file,
        catalog: scan.catalog,
        planned,
        loaded: HashMap::new(),
        mapped_in_session: HashSet::new(),
        tick_cbs: Vec::new(),
        next_handle: 0,
        post_init_done: false,
        world_ready_done: false,
    }));

    if plan_count > 0 {
        load_planned_for_stages(&[ModLoadStage::Early], "early_init");
    }
}

fn load_planned_for_stages(stages: &[ModLoadStage], phase_label: &str) {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return;
    };
    let to_load: Vec<PlannedMod> = {
        let mgr = mgr_lock.lock();
        if mgr.bypassed || mgr.planned.is_empty() {
            return;
        }
        mgr.planned
            .iter()
            .filter(|p| {
                stages.contains(&p.manifest.load_stage) && !mgr.loaded.contains_key(&p.manifest.id)
            })
            .cloned()
            .collect()
    };
    if to_load.is_empty() {
        return;
    }

    let mut ok_cnt = 0usize;
    let mut fail_cnt = 0usize;
    for plan in &to_load {
        let mut st_copy = {
            let mut mgr = mgr_lock.lock();
            let pk = mgr.profile_key.clone();
            mgr.state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry(plan.manifest.id.clone())
                .or_default()
                .clone()
        };
        // Load & call Gta6ModStart OUTSIDE the manager mutex so mod can call register_tick_cb!
        let (res, mapped) = load_single_mod(plan, &mut st_copy);
        match res {
            Ok(loaded) => {
                ok_cnt += 1;
                let mut mgr = mgr_lock.lock();
                if mapped {
                    mgr.mapped_in_session.insert(plan.manifest.id.clone());
                }
                let pk = mgr.profile_key.clone();
                mgr.state_file
                    .profiles
                    .entry(pk)
                    .or_default()
                    .mods
                    .insert(plan.manifest.id.clone(), st_copy);
                mgr.loaded.insert(loaded.id.clone(), loaded);
            }
            Err(err) => {
                fail_cnt += 1;
                pc_log!(
                    "[MODS] FAIL ({phase_label}) '{}': {} ({})",
                    plan.manifest.id,
                    err.code,
                    err.message
                );
                if err.code.starts_with("ERR_MOD_FAULTED") {
                    let q = apply_seh_quarantine_policy(&mut st_copy);
                    if q {
                        pc_log!(
                            "[MODS] AUTO-QUARANTINE '{}': consecutive faults={}",
                            plan.manifest.id,
                            st_copy.crash_count
                        );
                    }
                } else {
                    st_copy.last_status = "load_failed".to_owned();
                }
                st_copy.last_error_code = err.code.to_owned();
                st_copy.last_error_msg = err.message.clone();
                st_copy.updated_utc = now_epoch_string();
                let mut mgr = mgr_lock.lock();
                if mapped {
                    mgr.mapped_in_session.insert(plan.manifest.id.clone());
                }
                mgr.tick_cbs.retain(|e| e.mod_id != plan.manifest.id);
                TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
                let pk = mgr.profile_key.clone();
                mgr.state_file
                    .profiles
                    .entry(pk)
                    .or_default()
                    .mods
                    .insert(plan.manifest.id.clone(), st_copy);
            }
        }
    }

    let mgr = mgr_lock.lock();
    let any_active = mgr.loaded.values().any(|m| m.active && !m.faulted);
    sync_mod_compat_guards(any_active);
    let _ = save_state_file_atomic(&mgr.state_path, &mgr.state_file);
    pc_log!("[MODS] {phase_label} complete: loaded={ok_cnt} failed={fail_cnt}");
}

fn dispatch_world_ready_once(local_ped: usize) {
    if WORLD_READY_DISPATCHED.swap(true, Ordering::AcqRel) {
        return;
    }
    load_planned_for_stages(&[ModLoadStage::OnWorldReady], "on_world_ready");
    let Some(mgr_lock) = MOD_MGR.get() else {
        return;
    };
    let targets: Vec<(String, Gta6ModOnWorldReadyFn)> = {
        let mut mgr = mgr_lock.lock();
        mgr.world_ready_done = true;
        if mgr.bypassed {
            return;
        }
        mgr.loaded
            .values()
            .filter(|m| m.active && !m.faulted)
            .filter_map(|m| m.on_world_ready_fn.map(|f| (m.id.clone(), f)))
            .collect()
    };

    let mut notified = 0usize;
    let mut faulted = 0usize;
    for (id, func) in targets {
        match call_mod_void_seh(func) {
            Ok(()) => {
                notified += 1;
            }
            Err(seh) => {
                faulted += 1;
                pc_log!(
                    "[MODS] FAULT in '{id}'::Gta6ModOnWorldReady SEH=0x{:08x} at 0x{:x} (isolated)",
                    seh.exception_code,
                    seh.exception_addr
                );
                mark_mod_faulted(&id, "ERR_MOD_FAULTED_WORLD_READY", seh);
            }
        }
    }

    let mgr = mgr_lock.lock();
    if mgr.tick_cbs.is_empty() && !crate::pc_phone_probe::is_enabled() {
        MODS_NEEDS_FRAME_POLL.store(false, Ordering::Release);
    }
    pc_log!(
        "[MODS] on_world_ready dispatched: notified={notified} faulted={faulted} local_ped={local_ped:#x}"
    );
}

fn mark_mod_faulted(mod_id: &str, code: &str, seh: SehResult) {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return;
    };
    let mut mgr = mgr_lock.lock();
    if let Some(m) = mgr.loaded.get_mut(mod_id) {
        m.active = false;
        m.faulted = true;
        if let Some(ctx) = &m._host_ctx {
            ctx.unregister_all_v2_callbacks();
        }
    }
    mgr.tick_cbs.retain(|e| e.mod_id != mod_id);
    TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
    let pk = mgr.profile_key.clone();
    let st = mgr
        .state_file
        .profiles
        .entry(pk)
        .or_default()
        .mods
        .entry(mod_id.to_owned())
        .or_default();
    st.crash_count = st.crash_count.saturating_add(1);
    let q = apply_seh_quarantine_policy(st);
    st.last_error_code = code.to_owned();
    st.last_error_msg = format!(
        "SEH 0x{:08x} at 0x{:x}",
        seh.exception_code, seh.exception_addr
    );
    st.updated_utc = now_epoch_string();
    if q {
        pc_log!(
            "[MODS] AUTO-QUARANTINE '{mod_id}': consecutive faults={}",
            st.crash_count
        );
    }
    let _ = save_state_file_atomic(&mgr.state_path, &mgr.state_file);
}

#[allow(dead_code)]
pub fn stop_mod_in_session(mod_id: &str) -> Result<(), &'static str> {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return Err("mod manager not initialized");
    };
    let stop_fn = {
        let mut mgr = mgr_lock.lock();
        mgr.tick_cbs.retain(|e| e.mod_id != mod_id);
        TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
        if mgr.tick_cbs.is_empty()
            && WORLD_READY_DISPATCHED.load(Ordering::Acquire)
            && !crate::pc_phone_probe::is_enabled()
        {
            MODS_NEEDS_FRAME_POLL.store(false, Ordering::Release);
        }
        let Some(m) = mgr.loaded.get_mut(mod_id) else {
            return Err("mod not loaded");
        };
        if !m.active {
            return Ok(());
        }
        m.active = false;
        if let Some(ctx) = &m._host_ctx {
            ctx.unregister_all_v2_callbacks();
        }
        m.stop_fn
    };
    if let Err(seh) = call_mod_void_seh(stop_fn) {
        mark_mod_faulted(mod_id, "ERR_MOD_FAULTED_STOP", seh);
        return Err("mod faulted during Gta6ModStop");
    }
    // Intentionally keep DLL mapped (no FreeLibrary) to avoid dangling-thread / UAF hazards.
    Ok(())
}

// ============================================================================
// Phase 2 Management Backend State Machine (UI-facing & Unit-testable)
// ============================================================================

impl ModManager {
    fn ensure_safe_mode_catalog_loaded(&mut self) {
        if !self.bypassed || self.safe_mode_scanned {
            return;
        }
        // Never scan during --prewarm-pso / --prewarm-selfcheck.
        if self.bypass_reason.contains("prewarm") {
            return;
        }
        self.safe_mode_scanned = true;
        self.profile_key = canonicalize_dir_string(&self.mods_dir);
        let (st_file, _) = load_state_file_with_recovery(&self.state_path);
        self.state_file = st_file;
        if self.mods_dir.is_dir() {
            let scan = scan_mods_directory_on_disk(&self.mods_dir);
            self.catalog = scan.catalog;
        }
    }

    fn compute_item_status(
        &self,
        id: &str,
        cat: &CatalogEntry,
        st_opt: Option<&ModStateEntry>,
    ) -> ModUiStatus {
        let st_pending = st_opt.is_some_and(|s| s.pending_delete);
        if st_pending {
            return ModUiStatus::PendingDelete;
        }
        let st_quarantined = st_opt.is_some_and(|s| s.quarantined);
        if st_quarantined {
            return ModUiStatus::Quarantined;
        }
        if let Some(err) = &cat.scan_error {
            if is_incompatible_error_code(err.code) {
                return ModUiStatus::Incompatible;
            }
            return ModUiStatus::LoadFailed;
        }
        if let Some(st) = st_opt {
            if st.last_status == "incompatible" || is_incompatible_error_code(&st.last_error_code) {
                return ModUiStatus::Incompatible;
            }
        }
        if let Some(loaded) = self.loaded.get(id) {
            if loaded.faulted {
                return ModUiStatus::LoadFailed;
            }
            let enabled = st_opt.map_or(true, |s| s.enabled);
            if loaded.active {
                return if enabled {
                    ModUiStatus::LoadedActive
                } else {
                    ModUiStatus::DisabledPendingRestart
                };
            } else {
                return if enabled {
                    ModUiStatus::EnabledPendingRestart
                } else {
                    ModUiStatus::Disabled
                };
            }
        }
        if cat.newly_discovered && st_opt.is_none() {
            return ModUiStatus::NotLoaded;
        }
        if let Some(st) = st_opt {
            if st.last_status == "not_loaded" {
                return ModUiStatus::NotLoaded;
            }
            if st.last_status == "faulted" || st.last_status == "load_failed" {
                return ModUiStatus::LoadFailed;
            }
            if !st.enabled {
                return ModUiStatus::Disabled;
            }
            return ModUiStatus::EnabledPendingRestart;
        }
        ModUiStatus::NotLoaded
    }

    fn snapshot_inner(&mut self) -> ModManagerSnapshot {
        self.ensure_safe_mode_catalog_loaded();
        let prof = self.state_file.profiles.get(&self.profile_key);
        let mut items = Vec::with_capacity(self.catalog.len());
        let mut pending_restart_count = 0usize;
        let mut unloaded_new_count = 0usize;

        for (id, cat) in &self.catalog {
            let st_opt = prof.and_then(|p| p.mods.get(id));
            let status = self.compute_item_status(id, cat, st_opt);
            if matches!(
                status,
                ModUiStatus::EnabledPendingRestart
                    | ModUiStatus::DisabledPendingRestart
                    | ModUiStatus::PendingDelete
            ) {
                pending_restart_count += 1;
            }
            if status == ModUiStatus::NotLoaded {
                unloaded_new_count += 1;
            }

            let loaded_opt = self.loaded.get(id);
            let mapped = self.mapped_in_session.contains(id) || loaded_opt.is_some();
            let loaded_in_session = loaded_opt.is_some();
            let active_in_session = loaded_opt.is_some_and(|m| m.active);
            let enabled = st_opt.map_or(false, |s| s.enabled);
            let pending_delete = st_opt.is_some_and(|s| s.pending_delete);
            let quarantined = st_opt.is_some_and(|s| s.quarantined);
            let crash_count = st_opt.map_or(0, |s| s.crash_count);
            let last_load_ms = st_opt.map_or(0, |s| s.last_load_ms);

            let zh = crate::pc_i18n::active_ui_lang().is_zh();
            let (name, version, author, description, license, load_stage, supports_hot_stop) =
                if let Some(m) = &cat.manifest {
                    (
                        sanitize_ui_text(&m.name, 48),
                        sanitize_ui_text(&m.version, 24),
                        sanitize_ui_text(&m.author, 32),
                        sanitize_ui_text(&m.description, 220),
                        sanitize_ui_text(
                            m.license
                                .as_deref()
                                .unwrap_or(if zh { "未声明" } else { "Unspecified" }),
                            32,
                        ),
                        m.load_stage.as_str().to_owned(),
                        m.supports_hot_stop,
                    )
                } else {
                    (
                        cat.partial_meta
                            .name
                            .clone()
                            .unwrap_or_else(|| sanitize_ui_text(id, 48)),
                        cat.partial_meta
                            .version
                            .clone()
                            .unwrap_or_else(|| (if zh { "未知" } else { "Unknown" }).to_owned()),
                        cat.partial_meta
                            .author
                            .clone()
                            .unwrap_or_else(|| (if zh { "未知" } else { "Unknown" }).to_owned()),
                        cat.partial_meta.description.clone().unwrap_or_else(|| {
                            (if zh {
                                "无简介或清单校验未通过。"
                            } else {
                                "No description or manifest validation failed."
                            })
                            .to_owned()
                        }),
                        cat.partial_meta
                            .license
                            .clone()
                            .unwrap_or_else(|| (if zh { "未声明" } else { "Unspecified" }).to_owned()),
                        cat.partial_meta
                            .load_stage
                            .clone()
                            .unwrap_or_else(|| "post_init".to_owned()),
                        cat.partial_meta.supports_hot_stop,
                    )
                };

            let (last_error_code, last_error_msg) = if let Some(err) = &cat.scan_error {
                (err.code.to_owned(), sanitize_ui_text(&err.message, 180))
            } else if let Some(st) = st_opt {
                (
                    st.last_error_code.clone(),
                    sanitize_ui_text(&st.last_error_msg, 180),
                )
            } else {
                (String::new(), String::new())
            };

            let can_enable_or_load = !matches!(
                status,
                ModUiStatus::LoadedActive
                    | ModUiStatus::EnabledPendingRestart
                    | ModUiStatus::Incompatible
            );
            let can_disable = matches!(
                status,
                ModUiStatus::LoadedActive | ModUiStatus::EnabledPendingRestart
            );
            let can_uninstall = !pending_delete;
            let can_cancel_pending_delete = pending_delete;

            items.push(ModUiSnapshotItem {
                id: id.clone(),
                name,
                version,
                author,
                description,
                license,
                load_stage,
                supports_hot_stop,
                status,
                enabled,
                loaded_in_session,
                active_in_session,
                mapped_in_session: mapped,
                pending_delete,
                quarantined,
                crash_count,
                last_load_ms,
                last_error_code,
                last_error_msg,
                can_enable_or_load,
                can_disable,
                can_uninstall,
                can_cancel_pending_delete,
            });
        }

        ModManagerSnapshot {
            bypassed: self.bypassed,
            bypass_reason: self.bypass_reason.clone(),
            mods_dir: self.mods_dir.to_string_lossy().into_owned(),
            items,
            pending_restart_count,
            unloaded_new_count,
        }
    }

    fn refresh_scan_inner(&mut self) -> ModActionReport {
        self.ensure_safe_mode_catalog_loaded();
        let prev_ids: Vec<String> = self.catalog.keys().cloned().collect();
        let mut new_count = 0usize;
        let mut removed_count = 0usize;

        if !self.mods_dir.is_dir() {
            // Directory absent: keep only loaded/mapped entries if any, remove dead disk entries.
            let mapped = &self.mapped_in_session;
            let before = self.catalog.len();
            self.catalog.retain(|id, _| mapped.contains(id));
            removed_count = before.saturating_sub(self.catalog.len());
            let new_ids: Vec<String> = self.catalog.keys().cloned().collect();
            return ModActionReport {
                ok: true,
                list_changed: prev_ids != new_ids,
                needs_restart: false,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "刷新完成：未找到 Mods 目录（{}），移除 {removed_count} 项。",
                        self.mods_dir.display()
                    )
                } else {
                    format!(
                        "Refresh complete: Mods folder not found ({}), removed {removed_count}.",
                        self.mods_dir.display()
                    )
                },
            };
        }

        let mut scan = scan_mods_directory_on_disk(&self.mods_dir);
        let prof = self
            .state_file
            .profiles
            .entry(self.profile_key.clone())
            .or_default();

        // Mark newly discovered folders (not previously in catalog or state) as `NotLoaded`.
        for (id, entry) in &mut scan.catalog {
            let had_state = prof.mods.contains_key(id);
            let is_loaded = self.loaded.contains_key(id) || self.mapped_in_session.contains(id);
            if let Some(err) = &entry.scan_error {
                let st = prof.mods.entry(id.clone()).or_default();
                st.last_status = format_status_from_scan_err(err).to_owned();
                st.last_error_code = err.code.to_owned();
                st.last_error_msg = err.message.clone();
                st.updated_utc = now_epoch_string();
            } else if !is_loaded && !had_state {
                entry.newly_discovered = true;
                new_count += 1;
                let mut st = ModStateEntry::default();
                st.enabled = false;
                st.last_status = "not_loaded".to_owned();
                if let Some(m) = &entry.manifest {
                    st.last_version = m.version.clone();
                }
                if let Some(sha) = &entry.entry_sha256 {
                    st.last_entry_sha256 = sha.clone();
                }
                prof.mods.insert(id.clone(), st);
            } else if let Some(st) = prof.mods.get_mut(id) {
                // If a previously broken manifest/DLL was fixed on disk, clear stale scan error.
                if !st.quarantined
                    && !st.pending_delete
                    && !is_loaded
                    && (st.last_status == "load_failed" || st.last_status == "incompatible")
                {
                    st.last_status = if st.enabled {
                        "not_loaded".to_owned()
                    } else {
                        "disabled".to_owned()
                    };
                    st.last_error_code.clear();
                    st.last_error_msg.clear();
                    st.updated_utc = now_epoch_string();
                }
            }
        }

        // Clean removed disk entries (only when NOT mapped/loaded in this session).
        let on_disk: HashSet<String> = scan.catalog.keys().cloned().collect();
        for old_id in &prev_ids {
            if !on_disk.contains(old_id) {
                if self.mapped_in_session.contains(old_id) || self.loaded.contains_key(old_id) {
                    if let Some(existing) = self.catalog.get(old_id).cloned() {
                        scan.catalog.insert(old_id.clone(), existing);
                    }
                } else {
                    prof.mods.remove(old_id);
                    removed_count += 1;
                }
            }
        }

        self.catalog = scan.catalog;
        let _ = save_state_file_atomic(&self.state_path, &self.state_file);

        let new_ids: Vec<String> = self.catalog.keys().cloned().collect();
        let total = self.catalog.len();
        let errs = scan.scan_errors.len();
        pc_log!(
            "[MODS] refresh_scan: total={total} new={new_count} removed={removed_count} errors={errs}"
        );
        ModActionReport {
            ok: true,
            list_changed: prev_ids != new_ids,
            needs_restart: false,
            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                format!(
                    "已刷新 Mods 目录：共 {total} 项（新发现 {new_count} 项，移除 {removed_count} 项，异常 {errs} 项）。"
                )
            } else {
                format!(
                    "Refreshed Mods folder: {total} total ({new_count} new, {removed_count} removed, {errs} errors)."
                )
            },
        }
    }

    fn persist_state(&self) {
        if let Err(e) = save_state_file_atomic(&self.state_path, &self.state_file) {
            pc_log!("[MODS] WARN: failed saving {}: {e}", self.state_path.display());
        }
    }
}

fn validate_single_mod_deps_conflicts(
    catalog: &BTreeMap<String, CatalogEntry>,
    prof: Option<&ModProfileState>,
    loaded: &HashMap<String, LoadedMod>,
    target_id: &str,
) -> Result<(), ValidationError> {
    let mut valid_manifests: BTreeMap<String, ModManifest> = BTreeMap::new();
    let mut enabled_ids: BTreeSet<String> = BTreeSet::new();
    for (id, cat) in catalog {
        if let Some(m) = &cat.manifest {
            valid_manifests.insert(id.clone(), m.clone());
            let is_on = id == target_id
                || loaded.get(id).is_some_and(|l| l.active && !l.faulted)
                || prof
                    .and_then(|p| p.mods.get(id))
                    .is_some_and(|s| s.enabled && !s.quarantined && !s.pending_delete);
            if is_on {
                enabled_ids.insert(id.clone());
            }
        }
    }
    let plan = resolve_dependency_plan(&valid_manifests, &enabled_ids);
    if let Some(err) = plan.rejected.get(target_id) {
        return Err(err.clone());
    }
    Ok(())
}

pub fn snapshot_for_ui() -> ModManagerSnapshot {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModManagerSnapshot {
            bypassed: false,
            bypass_reason: String::new(),
            mods_dir: mods_dir_path().to_string_lossy().into_owned(),
            items: Vec::new(),
            pending_restart_count: 0,
            unloaded_new_count: 0,
        };
    };
    mgr_lock.lock().snapshot_inner()
}

/// Fast read-only status query for the native Phone `"Mod"` tile notification badge
/// (`_notificationVisible`). Performs zero disk I/O and never creates `mods_state.json`.
pub fn has_error_or_quarantined_for_ui() -> bool {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return false;
    };
    let mgr = mgr_lock.lock();
    if mgr.bypassed {
        return false;
    }
    let prof = mgr.state_file.profiles.get(&mgr.profile_key);
    for (id, cat) in &mgr.catalog {
        if cat.scan_error.is_some() {
            return true;
        }
        if let Some(st) = prof.and_then(|p| p.mods.get(id)) {
            if st.quarantined || st.last_status == "load_failed" {
                return true;
            }
        }
        if mgr.loaded.get(id).is_some_and(|l| l.faulted) {
            return true;
        }
    }
    false
}

pub fn refresh_mods_for_ui() -> ModActionReport {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr("Mod 管理器尚未初始化。", "Mod Manager is not initialized.").to_owned(),
        };
    };
    mgr_lock.lock().refresh_scan_inner()
}

/// Global "装载" action: refreshes `Mods/` and immediately loads all newly discovered / `NotLoaded`
/// valid non-`early` mods (in Kahn dependency order). Does NOT do ZIP import (Phase 4).
pub fn load_new_mods_for_ui() -> ModActionReport {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr("Mod 管理器尚未初始化。", "Mod Manager is not initialized.").to_owned(),
        };
    };
    let refresh_rep = mgr_lock.lock().refresh_scan_inner();

    let (bypassed, candidates): (bool, Vec<String>) = {
        let mut mgr = mgr_lock.lock();
        let snap = mgr.snapshot_inner();
        let mut valid_manifests = BTreeMap::new();
        let mut target_ids = BTreeSet::new();
        for item in &snap.items {
            if item.status == ModUiStatus::NotLoaded {
                if let Some(cat) = mgr.catalog.get(&item.id)
                    && let Some(m) = &cat.manifest
                {
                    valid_manifests.insert(item.id.clone(), m.clone());
                    target_ids.insert(item.id.clone());
                }
            }
        }
        // Include already-active mods so dependency checks see satisfied dependencies.
        for (id, cat) in &mgr.catalog {
            if !valid_manifests.contains_key(id)
                && let Some(m) = &cat.manifest
                && mgr.loaded.get(id).is_some_and(|l| l.active && !l.faulted)
            {
                valid_manifests.insert(id.clone(), m.clone());
                target_ids.insert(id.clone());
            }
        }
        let plan = resolve_dependency_plan(&valid_manifests, &target_ids);
        let ordered_new: Vec<String> = plan
            .load_order
            .into_iter()
            .filter(|id| {
                snap.items
                    .iter()
                    .any(|it| it.id == *id && it.status == ModUiStatus::NotLoaded)
            })
            .collect();
        (mgr.bypassed, ordered_new)
    };

    if candidates.is_empty() {
        return ModActionReport {
            ok: true,
            list_changed: refresh_rep.list_changed,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr(
                "已刷新扫描，当前没有待装载的新 Mod。",
                "Scan complete. No new mods waiting to load.",
            )
            .to_owned(),
        };
    }

    let mut loaded_now = 0usize;
    let mut need_restart = 0usize;
    let mut failed = 0usize;
    for id in &candidates {
        let rep = enable_or_load_mod_for_ui(id);
        if rep.ok {
            if rep.needs_restart {
                need_restart += 1;
            } else {
                loaded_now += 1;
            }
        } else {
            failed += 1;
        }
    }
    let zh = crate::pc_i18n::active_ui_lang().is_zh();
    let msg = if bypassed {
        if zh {
            format!(
                "安全模式已记录 {need_restart} 项新 Mod 为开启（重启后非安全模式生效）。"
            )
        } else {
            format!(
                "Safe Mode: marked {need_restart} new mod(s) enabled (will load on next normal launch)."
            )
        }
    } else if zh {
        format!(
            "装载完成：立即生效 {loaded_now} 项，需重启生效 {need_restart} 项，失败 {failed} 项。"
        )
    } else {
        format!(
            "Load complete: {loaded_now} active now, {need_restart} pending restart, {failed} failed."
        )
    };
    ModActionReport {
        ok: failed == 0,
        list_changed: refresh_rep.list_changed,
        needs_restart: need_restart > 0,
        message_zh: msg,
    }
}

/// Hybrid immediate Enable / Load / Unquarantine / Cancel-PendingDelete action.
pub fn enable_or_load_mod_for_ui(mod_id: &str) -> ModActionReport {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr("Mod 管理器尚未初始化。", "Mod Manager is not initialized.").to_owned(),
        };
    };
    enable_or_load_mod_on(mgr_lock, mod_id)
}

fn enable_or_load_mod_on(mgr_lock: &Mutex<ModManager>, mod_id: &str) -> ModActionReport {

    enum EnablePlan {
        Done(ModActionReport),
        HotRestart {
            start_kind: ModStartKind,
            api_ptr: usize,
            lifecycle_dir_ptr: usize,
            world_ready_fn: Option<Gta6ModOnWorldReadyFn>,
            dispatch_wr: bool,
        },
        FreshLoad {
            plan: PlannedMod,
            st_copy: ModStateEntry,
            dispatch_wr: bool,
        },
    }

    let plan = {
        let mut mgr = mgr_lock.lock();
        mgr.ensure_safe_mode_catalog_loaded();
        let Some(cat) = mgr.catalog.get(mod_id).cloned() else {
            return ModActionReport {
                ok: false,
                list_changed: false,
                needs_restart: false,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!("未找到 Mod “{mod_id}”。")
                } else {
                    format!("Mod \"{mod_id}\" not found.")
                },
            };
        };

        // Re-validate on disk if it previously had a scan error (user may have fixed mod.json).
        let mut cat = cat;
        if cat.manifest.is_none() || cat.scan_error.is_some() {
            let manifest_path = cat.mod_dir.join("mod.json");
            if let Ok(json_text) = fs::read_to_string(&manifest_path) {
                cat.partial_meta = extract_partial_manifest_meta(&json_text);
                match parse_and_validate_manifest(mod_id, &json_text, CURRENT_GAME_BUILD) {
                    Ok(m) => match verify_mod_entry_dll(&cat.mod_dir, &m.entry) {
                        Ok((dll_p, sha)) => {
                            cat.manifest = Some(m);
                            cat.dll_path = Some(dll_p);
                            cat.entry_sha256 = Some(sha);
                            cat.scan_error = None;
                            mgr.catalog.insert(mod_id.to_owned(), cat.clone());
                        }
                        Err(e) => {
                            cat.scan_error = Some(e.clone());
                            mgr.catalog.insert(mod_id.to_owned(), cat.clone());
                            return ModActionReport {
                                ok: false,
                                list_changed: false,
                                needs_restart: false,
                                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                                    format!(
                                        "无法装载 “{mod_id}”：{} ({})",
                                        e.code,
                                        sanitize_ui_text(&e.message, 100)
                                    )
                                } else {
                                    format!(
                                        "Cannot load \"{mod_id}\": {} ({})",
                                        e.code,
                                        sanitize_ui_text(&e.message, 100)
                                    )
                                },
                            };
                        }
                    },
                    Err(e) => {
                        cat.scan_error = Some(e.clone());
                        mgr.catalog.insert(mod_id.to_owned(), cat.clone());
                        return ModActionReport {
                            ok: false,
                            list_changed: false,
                            needs_restart: false,
                            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                                format!(
                                    "无法装载 “{mod_id}”：{} ({})",
                                    e.code,
                                    sanitize_ui_text(&e.message, 100)
                                )
                            } else {
                                format!(
                                    "Cannot load \"{mod_id}\": {} ({})",
                                    e.code,
                                    sanitize_ui_text(&e.message, 100)
                                )
                            },
                        };
                    }
                }
            } else if let Some((standalone_m, dll_p, sha, _kind)) =
                discover_standalone_lifecycle_mod(mod_id, &cat.mod_dir)
            {
                cat.manifest = Some(standalone_m);
                cat.dll_path = Some(dll_p);
                cat.entry_sha256 = Some(sha);
                cat.scan_error = None;
                mgr.catalog.insert(mod_id.to_owned(), cat.clone());
            } else {
                return ModActionReport {
                    ok: false,
                    list_changed: false,
                    needs_restart: false,
                    message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                        format!("无法读取 “{mod_id}” 的 mod.json。")
                    } else {
                        format!("Failed to read mod.json for \"{mod_id}\".")
                    },
                };
            }
        }

        let Some(manifest) = cat.manifest.clone() else {
            return ModActionReport {
                ok: false,
                list_changed: false,
                needs_restart: false,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!("“{mod_id}” 清单无效，无法开启。")
                } else {
                    format!("\"{mod_id}\" has an invalid manifest and cannot be enabled.")
                },
            };
        };

        let pk = mgr.profile_key.clone();
        let prof_ref = mgr.state_file.profiles.get(&pk);
        if let Err(dep_err) =
            validate_single_mod_deps_conflicts(&mgr.catalog, prof_ref, &mgr.loaded, mod_id)
        {
            let st = mgr
                .state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry(mod_id.to_owned())
                .or_default();
            st.last_status = "load_failed".to_owned();
            st.last_error_code = dep_err.code.to_owned();
            st.last_error_msg = dep_err.message.clone();
            st.updated_utc = now_epoch_string();
            mgr.persist_state();
            return ModActionReport {
                ok: false,
                list_changed: false,
                needs_restart: false,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "依赖/冲突校验未通过：{} ({})",
                        dep_err.code,
                        sanitize_ui_text(&dep_err.message, 100)
                    )
                } else {
                    format!(
                        "Dependency/conflict check failed: {} ({})",
                        dep_err.code,
                        sanitize_ui_text(&dep_err.message, 100)
                    )
                },
            };
        }

        let was_quarantined = mgr
            .state_file
            .profiles
            .get(&pk)
            .and_then(|p| p.mods.get(mod_id))
            .is_some_and(|s| s.quarantined);
        let was_pending_delete = mgr
            .state_file
            .profiles
            .get(&pk)
            .and_then(|p| p.mods.get(mod_id))
            .is_some_and(|s| s.pending_delete);

        // Clear quarantine / pending_delete / newly_discovered when user explicitly enables.
        if let Some(c) = mgr.catalog.get_mut(mod_id) {
            c.newly_discovered = false;
        }
        {
            let st = mgr
                .state_file
                .profiles
                .entry(pk.clone())
                .or_default()
                .mods
                .entry(mod_id.to_owned())
                .or_default();
            st.enabled = true;
            st.pending_delete = false;
            if st.quarantined {
                st.quarantined = false;
                st.crash_count = 0;
                st.last_error_code.clear();
                st.last_error_msg.clear();
            }
            st.last_version = manifest.version.clone();
            st.last_game_build = CURRENT_GAME_BUILD.to_owned();
            st.updated_utc = now_epoch_string();
        }

        if mgr.bypassed {
            let st = mgr
                .state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry(mod_id.to_owned())
                .or_default();
            st.last_status = "enabled_pending_restart".to_owned();
            mgr.persist_state();
            EnablePlan::Done(ModActionReport {
                ok: true,
                list_changed: false,
                needs_restart: true,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "安全模式下已将 “{}” 标为开启，将在下次正常启动时加载。",
                        sanitize_ui_text(&manifest.name, 32)
                    )
                } else {
                    format!(
                        "Safe Mode: marked \"{}\" enabled (will load on next normal launch).",
                        sanitize_ui_text(&manifest.name, 32)
                    )
                },
            })
        } else if let Some(loaded) = mgr.loaded.get(mod_id) {
            if loaded.active && !loaded.faulted {
                let st = mgr
                    .state_file
                    .profiles
                    .entry(pk)
                    .or_default()
                    .mods
                    .entry(mod_id.to_owned())
                    .or_default();
                st.last_status = "loaded_active".to_owned();
                mgr.persist_state();
                let zh = crate::pc_i18n::active_ui_lang().is_zh();
                let mname = sanitize_ui_text(&manifest.name, 32);
                let msg = if was_pending_delete {
                    if zh {
                        format!("已取消 “{mname}” 的待卸载标记并恢复开启。")
                    } else {
                        format!("Cancelled pending uninstall for \"{mname}\" and restored enabled state.")
                    }
                } else if zh {
                    format!("“{mname}” 已处于开启运行状态。")
                } else {
                    format!("\"{mname}\" is already active.")
                };
                EnablePlan::Done(ModActionReport {
                    ok: true,
                    list_changed: false,
                    needs_restart: false,
                    message_zh: msg,
                })
            } else if !loaded.faulted && loaded.manifest.supports_hot_stop {
                EnablePlan::HotRestart {
                    start_kind: loaded.start_kind,
                    api_ptr: loaded
                        ._host_api
                        .as_deref()
                        .map_or(0, |p| (&p.v1 as *const Gta6ModHostApiV1) as usize),
                    lifecycle_dir_ptr: loaded
                        .lifecycle_dir_w
                        .as_ref()
                        .map_or(0, |v| v.as_ptr() as usize),
                    world_ready_fn: loaded.on_world_ready_fn,
                    dispatch_wr: WORLD_READY_DISPATCHED.load(Ordering::Acquire),
                }
            } else {
                let st = mgr
                    .state_file
                    .profiles
                    .entry(pk)
                    .or_default()
                    .mods
                    .entry(mod_id.to_owned())
                    .or_default();
                st.last_status = "enabled_pending_restart".to_owned();
                mgr.persist_state();
                EnablePlan::Done(ModActionReport {
                    ok: true,
                    list_changed: false,
                    needs_restart: true,
                    message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                        format!(
                            "已开启 “{}”（需重启游戏生效）。",
                            sanitize_ui_text(&manifest.name, 32)
                        )
                    } else {
                        format!(
                            "Enabled \"{}\" (restart required).",
                            sanitize_ui_text(&manifest.name, 32)
                        )
                    },
                })
            }
        } else if manifest.load_stage == ModLoadStage::Early {
            let st = mgr
                .state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry(mod_id.to_owned())
                .or_default();
            st.last_status = "enabled_pending_restart".to_owned();
            mgr.persist_state();
            EnablePlan::Done(ModActionReport {
                ok: true,
                list_changed: false,
                needs_restart: true,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "已开启早期加载 Mod “{}”（load_stage=early，需重启游戏生效）。",
                        sanitize_ui_text(&manifest.name, 32)
                    )
                } else {
                    format!(
                        "Enabled early-load mod \"{}\" (load_stage=early, restart required).",
                        sanitize_ui_text(&manifest.name, 32)
                    )
                },
            })
        } else if manifest.load_stage == ModLoadStage::OnWorldReady
            && !WORLD_ACTIVE_SIGNALED.load(Ordering::Acquire)
        {
            // Schedule for automatic load when entering 3D world.
            if let (Some(dll_path), Some(entry_sha256)) = (cat.dll_path, cat.entry_sha256) {
                if !mgr.planned.iter().any(|p| p.manifest.id == mod_id) {
                    mgr.planned.push(PlannedMod {
                        manifest: manifest.clone(),
                        mod_dir: cat.mod_dir,
                        dll_path,
                        entry_sha256,
                    });
                }
                MODS_NEEDS_FRAME_POLL.store(true, Ordering::Release);
            }
            let st = mgr
                .state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry(mod_id.to_owned())
                .or_default();
            st.last_status = "enabled_pending_restart".to_owned();
            mgr.persist_state();
            EnablePlan::Done(ModActionReport {
                ok: true,
                list_changed: false,
                needs_restart: false,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "已开启 “{}”，将在进入 3D 世界时自动装载。",
                        sanitize_ui_text(&manifest.name, 32)
                    )
                } else {
                    format!(
                        "Enabled \"{}\"; will load automatically upon entering the 3D world.",
                        sanitize_ui_text(&manifest.name, 32)
                    )
                },
            })
        } else {
            let (Some(dll_path), Some(entry_sha256)) = (cat.dll_path, cat.entry_sha256) else {
                return ModActionReport {
                    ok: false,
                    list_changed: false,
                    needs_restart: false,
                    message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                        format!("“{mod_id}” 入口 DLL 校验未就绪，请先刷新扫描。")
                    } else {
                        format!("Entry DLL validation for \"{mod_id}\" is not ready; please refresh scan first.")
                    },
                };
            };
            let st_copy = mgr
                .state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry(mod_id.to_owned())
                .or_default()
                .clone();
            if was_quarantined {
                pc_log!("[MODS] unquarantine + retry load '{mod_id}'");
            }
            EnablePlan::FreshLoad {
                plan: PlannedMod {
                    manifest,
                    mod_dir: cat.mod_dir,
                    dll_path,
                    entry_sha256,
                },
                st_copy,
                dispatch_wr: WORLD_READY_DISPATCHED.load(Ordering::Acquire),
            }
        }
    };

    match plan {
        EnablePlan::Done(rep) => rep,
        EnablePlan::HotRestart {
            start_kind,
            api_ptr,
            lifecycle_dir_ptr,
            world_ready_fn,
            dispatch_wr,
        } => {
            let res: Result<i32, SehResult> = match start_kind {
                ModStartKind::Gta6Abi(start_fn) => {
                    call_mod_start_seh(start_fn, api_ptr as *const Gta6ModHostApiV1)
                }
                ModStartKind::WsLifecycle(ws_start_fn) => {
                    call_ws_start_seh(ws_start_fn, lifecycle_dir_ptr as *const u16)
                        .map(|rc| if rc != 0 { GTA6_MOD_OK } else { GTA6_MOD_ERR_INTERNAL })
                }
                ModStartKind::ViseLifecycle(vise_boot_fn) => {
                    sync_mod_compat_guards(true);
                    call_vise_bootstrap_seh(vise_boot_fn, lifecycle_dir_ptr as *const u16)
                        .map(|()| GTA6_MOD_OK)
                }
                ModStartKind::ViceHookHost => Ok(GTA6_MOD_OK),
            };
            match res {
                Ok(GTA6_MOD_OK) => {
                    let mod_name = {
                        let mut mgr = mgr_lock.lock();
                        let name = mgr
                            .loaded
                            .get_mut(mod_id)
                            .map(|m| {
                                m.active = true;
                                m.faulted = false;
                                sanitize_ui_text(&m.manifest.name, 32)
                            })
                            .unwrap_or_else(|| mod_id.to_owned());
                        let pk = mgr.profile_key.clone();
                        let st = mgr
                            .state_file
                            .profiles
                            .entry(pk)
                            .or_default()
                            .mods
                            .entry(mod_id.to_owned())
                            .or_default();
                        st.enabled = true;
                        st.last_status = "loaded_active".to_owned();
                        st.last_error_code.clear();
                        st.last_error_msg.clear();
                        st.updated_utc = now_epoch_string();
                        mgr.persist_state();
                        name
                    };
                    if dispatch_wr
                        && let Some(wr_fn) = world_ready_fn
                        && let Err(seh) = call_mod_void_seh(wr_fn)
                    {
                        mark_mod_faulted(mod_id, "ERR_MOD_FAULTED_WORLD_READY", seh);
                        return ModActionReport {
                            ok: false,
                            list_changed: false,
                            needs_restart: false,
                            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                                format!(
                                    "“{mod_name}” 在 Gta6ModOnWorldReady 触发异常并已被隔离。"
                                )
                            } else {
                                format!(
                                    "\"{mod_name}\" faulted in Gta6ModOnWorldReady and was quarantined."
                                )
                            },
                        };
                    }
                    pc_log!("[MODS] hot-restarted '{mod_id}' cleanly");
                    ModActionReport {
                        ok: true,
                        list_changed: false,
                        needs_restart: false,
                        message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                            format!("已立即重新开启 “{mod_name}”。")
                        } else {
                            format!("Re-enabled \"{mod_name}\" immediately.")
                        },
                    }
                }
                Ok(rc) => {
                    let mut mgr = mgr_lock.lock();
                    let pk = mgr.profile_key.clone();
                    let st = mgr
                        .state_file
                        .profiles
                        .entry(pk)
                        .or_default()
                        .mods
                        .entry(mod_id.to_owned())
                        .or_default();
                    st.last_status = "load_failed".to_owned();
                    st.last_error_code = "ERR_START_FAILED".to_owned();
                    st.last_error_msg = format!("Gta6ModStart returned {rc}");
                    st.updated_utc = now_epoch_string();
                    mgr.persist_state();
                    ModActionReport {
                        ok: false,
                        list_changed: false,
                        needs_restart: false,
                        message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                            format!("重启 “{mod_id}” 失败（Gta6ModStart 返回 {rc}）。")
                        } else {
                            format!("Failed to restart \"{mod_id}\" (Gta6ModStart returned {rc}).")
                        },
                    }
                }
                Err(seh) => {
                    mark_mod_faulted(mod_id, "ERR_MOD_FAULTED_START", seh);
                    ModActionReport {
                        ok: false,
                        list_changed: false,
                        needs_restart: false,
                        message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                            format!(
                                "“{mod_id}” 启动触发异常 0x{:08x}，已安全隔离。",
                                seh.exception_code
                            )
                        } else {
                            format!(
                                "\"{mod_id}\" faulted on start (0x{:08x}) and was safely quarantined.",
                                seh.exception_code
                            )
                        },
                    }
                }
            }
        }
        EnablePlan::FreshLoad {
            plan,
            mut st_copy,
            dispatch_wr,
        } => {
            let (res, mapped) = load_single_mod(&plan, &mut st_copy);
            match res {
                Ok(loaded) => {
                    let wr_fn = loaded.on_world_ready_fn;
                    let mod_name = sanitize_ui_text(&loaded.manifest.name, 32);
                    {
                        let mut mgr = mgr_lock.lock();
                        if mapped {
                            mgr.mapped_in_session.insert(mod_id.to_owned());
                        }
                        let pk = mgr.profile_key.clone();
                        mgr.state_file
                            .profiles
                            .entry(pk)
                            .or_default()
                            .mods
                            .insert(mod_id.to_owned(), st_copy);
                        mgr.loaded.insert(loaded.id.clone(), loaded);
                        mgr.persist_state();
                    }
                    if dispatch_wr
                        && let Some(f) = wr_fn
                        && let Err(seh) = call_mod_void_seh(f)
                    {
                        mark_mod_faulted(mod_id, "ERR_MOD_FAULTED_WORLD_READY", seh);
                        return ModActionReport {
                            ok: false,
                            list_changed: false,
                            needs_restart: false,
                            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                                format!(
                                    "“{mod_name}” 在 3D 就绪回调触发异常 0x{:08x}，已隔离。",
                                    seh.exception_code
                                )
                            } else {
                                format!(
                                    "\"{mod_name}\" faulted in world-ready callback (0x{:08x}) and was quarantined.",
                                    seh.exception_code
                                )
                            },
                        };
                    }
                    ModActionReport {
                        ok: true,
                        list_changed: false,
                        needs_restart: false,
                        message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                            format!("已立即装载并开启 “{mod_name}”。")
                        } else {
                            format!("Loaded and enabled \"{mod_name}\" immediately.")
                        },
                    }
                }
                Err(err) => {
                    let quarantined = if err.code.starts_with("ERR_MOD_FAULTED") {
                        apply_seh_quarantine_policy(&mut st_copy)
                    } else {
                        st_copy.last_status = "load_failed".to_owned();
                        false
                    };
                    st_copy.last_error_code = err.code.to_owned();
                    st_copy.last_error_msg = err.message.clone();
                    st_copy.updated_utc = now_epoch_string();
                    let crashes = st_copy.crash_count;
                    {
                        let mut mgr = mgr_lock.lock();
                        if mapped {
                            mgr.mapped_in_session.insert(mod_id.to_owned());
                        }
                        mgr.tick_cbs.retain(|e| e.mod_id != mod_id);
                        TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
                        let pk = mgr.profile_key.clone();
                        mgr.state_file
                            .profiles
                            .entry(pk)
                            .or_default()
                            .mods
                            .insert(mod_id.to_owned(), st_copy);
                        mgr.persist_state();
                    }
                    let zh = crate::pc_i18n::active_ui_lang().is_zh();
                    let msg = if quarantined {
                        pc_log!("[MODS] AUTO-QUARANTINE '{mod_id}': consecutive faults={crashes}");
                        if zh {
                            format!(
                                "“{mod_id}” 连续崩溃 {crashes} 次（{}），已自动隔离保护！",
                                err.code
                            )
                        } else {
                            format!(
                                "\"{mod_id}\" crashed {crashes} times in a row ({}) and was auto-quarantined!",
                                err.code
                            )
                        }
                    } else if zh {
                        format!(
                            "装载 “{mod_id}” 失败：{} ({})",
                            err.code,
                            sanitize_ui_text(&err.message, 90)
                        )
                    } else {
                        format!(
                            "Failed to load \"{mod_id}\": {} ({})",
                            err.code,
                            sanitize_ui_text(&err.message, 90)
                        )
                    };
                    ModActionReport {
                        ok: false,
                        list_changed: false,
                        needs_restart: false,
                        message_zh: msg,
                    }
                }
            }
        }
    }
}

/// Hybrid immediate Disable action:
/// - If loaded & active & `supports_hot_stop`: calls `Gta6ModStop()` + unregisters callbacks immediately
///   (WITHOUT calling `FreeLibrary`).
/// - If loaded & active & `!supports_hot_stop`: marks `enabled = false` + `DisabledPendingRestart`.
/// - Otherwise: marks `enabled = false` + `Disabled`.
pub fn disable_mod_for_ui(mod_id: &str) -> ModActionReport {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr("Mod 管理器尚未初始化。", "Mod Manager is not initialized.").to_owned(),
        };
    };
    disable_mod_on(mgr_lock, mod_id)
}

fn disable_mod_on(mgr_lock: &Mutex<ModManager>, mod_id: &str) -> ModActionReport {

    let (mod_name, hot_stop_fn, needs_restart) = {
        let mut mgr = mgr_lock.lock();
        mgr.ensure_safe_mode_catalog_loaded();
        let mod_name = mgr
            .catalog
            .get(mod_id)
            .and_then(|c| c.manifest.as_ref().map(|m| sanitize_ui_text(&m.name, 32)))
            .unwrap_or_else(|| sanitize_ui_text(mod_id, 32));

        let mut hot_stop: Option<Gta6ModStopFn> = None;
        let mut restart_needed = false;
        if let Some(m) = mgr.loaded.get_mut(mod_id) {
            if m.active {
                if m.manifest.supports_hot_stop {
                    m.active = false;
                    if let Some(ctx) = &m._host_ctx {
                        ctx.unregister_all_v2_callbacks();
                    }
                    hot_stop = Some(m.stop_fn);
                } else {
                    restart_needed = true;
                }
            }
        }
        if hot_stop.is_some() {
            mgr.tick_cbs.retain(|e| e.mod_id != mod_id);
            TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
            if mgr.tick_cbs.is_empty()
                && WORLD_READY_DISPATCHED.load(Ordering::Acquire)
                && !crate::pc_phone_probe::is_enabled()
            {
                MODS_NEEDS_FRAME_POLL.store(false, Ordering::Release);
            }
        }
        mgr.planned.retain(|p| p.manifest.id != mod_id);

        let pk = mgr.profile_key.clone();
        let st = mgr
            .state_file
            .profiles
            .entry(pk)
            .or_default()
            .mods
            .entry(mod_id.to_owned())
            .or_default();
        st.enabled = false;
        if !st.pending_delete && !st.quarantined {
            st.last_status = if restart_needed {
                "disabled_pending_restart".to_owned()
            } else {
                "disabled".to_owned()
            };
        }
        st.updated_utc = now_epoch_string();
        mgr.persist_state();
        (mod_name, hot_stop, restart_needed)
    };

    if let Some(stop_fn) = hot_stop_fn {
        if let Err(seh) = call_mod_void_seh(stop_fn) {
            mark_mod_faulted(mod_id, "ERR_MOD_FAULTED_STOP", seh);
            return ModActionReport {
                ok: false,
                list_changed: false,
                needs_restart: true,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "关闭 “{mod_name}” 时停用回调触发异常 0x{:08x}，已禁用并记录故障。",
                        seh.exception_code
                    )
                } else {
                    format!(
                        "Stop callback faulted (0x{:08x}) while disabling \"{mod_name}\"; disabled and logged.",
                        seh.exception_code
                    )
                },
            };
        }
        pc_log!("[MODS] disabled '{mod_id}' via immediate hot-stop (no FreeLibrary)");
        return ModActionReport {
            ok: true,
            list_changed: false,
            needs_restart: false,
            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                format!(
                    "已立即关闭并停用 “{mod_name}”（DLL 映像保持安全驻留至退出）。"
                )
            } else {
                format!(
                    "Disabled and stopped \"{mod_name}\" immediately (DLL stays mapped safely until exit)."
                )
            },
        };
    }

    if needs_restart {
        pc_log!("[MODS] disabled '{mod_id}' (supports_hot_stop=false -> restart required)");
        ModActionReport {
            ok: true,
            list_changed: false,
            needs_restart: true,
            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                format!(
                    "已关闭 “{mod_name}”（不支持热停用，下次重启游戏后生效）。"
                )
            } else {
                format!(
                    "Disabled \"{mod_name}\" (hot-stop unsupported; takes effect after restart)."
                )
            },
        }
    } else {
        pc_log!("[MODS] disabled '{mod_id}' (not active in session)");
        ModActionReport {
            ok: true,
            list_changed: false,
            needs_restart: false,
            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                format!("已关闭 “{mod_name}”。")
            } else {
                format!("Disabled \"{mod_name}\".")
            },
        }
    }
}

/// Uninstall action (caller UI MUST require explicit user confirmation first!):
/// - If active in session: invokes `Gta6ModStop()` & removes tick callbacks first.
/// - If NOT mapped in this session: safely deletes `Mods/<id>/` immediately and removes state entry.
/// - If mapped in this session: sets `pending_delete = true, enabled = false` for pre-CRT deletion on next boot.
pub fn uninstall_mod_for_ui(mod_id: &str) -> ModActionReport {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr("Mod 管理器尚未初始化。", "Mod Manager is not initialized.").to_owned(),
        };
    };
    uninstall_mod_on(mgr_lock, mod_id)
}

fn uninstall_mod_on(mgr_lock: &Mutex<ModManager>, mod_id: &str) -> ModActionReport {
    if !is_valid_mod_id(mod_id) {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                format!("拒绝卸载非法 Mod ID “{mod_id}”。")
            } else {
                format!("Refused to uninstall invalid Mod ID \"{mod_id}\".")
            },
        };
    }

    // Step 1: stop active mod outside mutex if running.
    let (mod_name, stop_fn_opt, is_mapped, mod_dir) = {
        let mut mgr = mgr_lock.lock();
        mgr.ensure_safe_mode_catalog_loaded();
        let mod_name = mgr
            .catalog
            .get(mod_id)
            .and_then(|c| {
                c.manifest
                    .as_ref()
                    .map(|m| sanitize_ui_text(&m.name, 32))
                    .or_else(|| c.partial_meta.name.clone())
            })
            .unwrap_or_else(|| sanitize_ui_text(mod_id, 32));
        let mod_dir = mgr
            .catalog
            .get(mod_id)
            .map(|c| c.mod_dir.clone())
            .unwrap_or_else(|| mgr.mods_dir.join(mod_id));

        let mut stop_fn_opt = None;
        if let Some(m) = mgr.loaded.get_mut(mod_id) {
            if m.active && m.manifest.supports_hot_stop {
                m.active = false;
                stop_fn_opt = Some(m.stop_fn);
            }
        }
        mgr.tick_cbs.retain(|e| e.mod_id != mod_id);
        TICK_CB_COUNT.store(mgr.tick_cbs.len() as u64, Ordering::Release);
        mgr.planned.retain(|p| p.manifest.id != mod_id);
        let is_mapped = mgr.mapped_in_session.contains(mod_id) || mgr.loaded.contains_key(mod_id);
        (mod_name, stop_fn_opt, is_mapped, mod_dir)
    };

    if let Some(stop_fn) = stop_fn_opt {
        if let Err(seh) = call_mod_void_seh(stop_fn) {
            mark_mod_faulted(mod_id, "ERR_MOD_FAULTED_STOP", seh);
        }
    }

    let mut mgr = mgr_lock.lock();
    let pk = mgr.profile_key.clone();
    if is_mapped {
        let st = mgr
            .state_file
            .profiles
            .entry(pk)
            .or_default()
            .mods
            .entry(mod_id.to_owned())
            .or_default();
        st.enabled = false;
        st.pending_delete = true;
        st.last_status = "pending_delete".to_owned();
        st.updated_utc = now_epoch_string();
        mgr.persist_state();
        pc_log!("[MODS] uninstall '{mod_id}': DLL mapped -> marked pending_delete=true");
        return ModActionReport {
            ok: true,
            list_changed: false,
            needs_restart: true,
            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                format!(
                    "已停用 “{mod_name}” 并标记待卸载，将在下次启动游戏前自动删除目录。"
                )
            } else {
                format!(
                    "Stopped \"{mod_name}\" and scheduled folder deletion before next launch."
                )
            },
        };
    }

    // Not mapped in this session: verify mod_dir is directly inside mods_dir and delete safely!
    let expected_dir = mgr.mods_dir.join(mod_id);
    if mod_dir != expected_dir {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                format!("路径安全校验失败，拒绝删除 “{mod_name}”。")
            } else {
                format!("Path safety check failed; refused to delete \"{mod_name}\".")
            },
        };
    }
    if mod_dir.exists() {
        if let Err(e) = remove_dir_no_reparse(&mod_dir) {
            pc_log!(
                "[MODS] uninstall immediate delete failed for '{}': {e}",
                mod_dir.display()
            );
            // Fall back to pending_delete if file is externally locked.
            let st = mgr
                .state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry(mod_id.to_owned())
                .or_default();
            st.enabled = false;
            st.pending_delete = true;
            st.last_status = "pending_delete".to_owned();
            st.updated_utc = now_epoch_string();
            mgr.persist_state();
            return ModActionReport {
                ok: true,
                list_changed: false,
                needs_restart: true,
                message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
                    format!(
                        "“{mod_name}” 目录正被占用，已改为下次启动前自动删除。"
                    )
                } else {
                    format!(
                        "\"{mod_name}\" folder is in use; scheduled automatic deletion before next launch."
                    )
                },
            };
        }
    }
    mgr.catalog.remove(mod_id);
    if let Some(prof) = mgr.state_file.profiles.get_mut(&pk) {
        prof.mods.remove(mod_id);
    }
    mgr.persist_state();
    pc_log!("[MODS] uninstall '{mod_id}': immediately deleted '{}'", mod_dir.display());
    ModActionReport {
        ok: true,
        list_changed: true,
        needs_restart: false,
        message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
            format!("已立即卸载并删除 “{mod_name}”。")
        } else {
            format!("Uninstalled and deleted \"{mod_name}\" immediately.")
        },
    }
}

pub fn cancel_pending_delete_for_ui(mod_id: &str) -> ModActionReport {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr("Mod 管理器尚未初始化。", "Mod Manager is not initialized.").to_owned(),
        };
    };
    cancel_pending_delete_on(mgr_lock, mod_id)
}

fn cancel_pending_delete_on(mgr_lock: &Mutex<ModManager>, mod_id: &str) -> ModActionReport {
    let mut mgr = mgr_lock.lock();
    let mod_name = mgr
        .catalog
        .get(mod_id)
        .and_then(|c| c.manifest.as_ref().map(|m| sanitize_ui_text(&m.name, 32)))
        .unwrap_or_else(|| sanitize_ui_text(mod_id, 32));
    let active = mgr.loaded.get(mod_id).is_some_and(|m| m.active);
    let pk = mgr.profile_key.clone();
    let st = mgr
        .state_file
        .profiles
        .entry(pk)
        .or_default()
        .mods
        .entry(mod_id.to_owned())
        .or_default();
    st.pending_delete = false;
    st.last_status = if active {
        "disabled_pending_restart".to_owned()
    } else {
        "disabled".to_owned()
    };
    st.updated_utc = now_epoch_string();
    mgr.persist_state();
    pc_log!("[MODS] cancelled pending_delete for '{mod_id}'");
    ModActionReport {
        ok: true,
        list_changed: false,
        needs_restart: false,
        message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
            format!("已取消 “{mod_name}” 的待卸载标记。")
        } else {
            format!("Cancelled pending uninstall for \"{mod_name}\".")
        },
    }
}

pub fn unquarantine_mod_for_ui(mod_id: &str, also_enable: bool) -> ModActionReport {
    let Some(mgr_lock) = MOD_MGR.get() else {
        return ModActionReport {
            ok: false,
            list_changed: false,
            needs_restart: false,
            message_zh: crate::pc_i18n::tr("Mod 管理器尚未初始化。", "Mod Manager is not initialized.").to_owned(),
        };
    };
    unquarantine_mod_on(mgr_lock, mod_id, also_enable)
}

fn unquarantine_mod_on(
    mgr_lock: &Mutex<ModManager>,
    mod_id: &str,
    also_enable: bool,
) -> ModActionReport {
    if also_enable {
        return enable_or_load_mod_on(mgr_lock, mod_id);
    }
    let mut mgr = mgr_lock.lock();
    let pk = mgr.profile_key.clone();
    let st = mgr
        .state_file
        .profiles
        .entry(pk)
        .or_default()
        .mods
        .entry(mod_id.to_owned())
        .or_default();
    st.quarantined = false;
    st.crash_count = 0;
    st.enabled = false;
    st.last_status = "disabled".to_owned();
    st.last_error_code.clear();
    st.last_error_msg.clear();
    st.updated_utc = now_epoch_string();
    mgr.persist_state();
    pc_log!("[MODS] unquarantined '{mod_id}' (left disabled)");
    ModActionReport {
        ok: true,
        list_changed: false,
        needs_restart: false,
        message_zh: if crate::pc_i18n::active_ui_lang().is_zh() {
            format!("已解除 “{mod_id}” 的崩溃隔离（当前为已关闭状态）。")
        } else {
            format!("Cleared crash quarantine for \"{mod_id}\" (currently disabled).")
        },
    }
}

// ============================================================================
// Native Exported Entrypoints (`gta6_platform.def`)
// ============================================================================

/// Called from `snap.exe` `.gta6pc` entry trampoline BEFORE `gta6_pc_early_init`.
/// Registers the sorted, merged table of `pe_relinker`-protected RVA spans.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_mods_register_protected_rvas(
    ptr: *const ProtectedRvaRange,
    count: u32,
) {
    if ptr.is_null() || count == 0 {
        return;
    }
    PROTECTED_RVAS_PTR.store(ptr as usize, Ordering::Release);
    PROTECTED_RVAS_LEN.store(count as usize, Ordering::Release);
}

/// Edge-triggered notification from `snap_native.dll` after the first `Present` completes
/// (title screen / D3D12 device / Win32 window / `fwui` singletons ready).
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_mods_on_post_init() {
    if POST_INIT_CALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(mgr_lock) = MOD_MGR.get() else {
        return;
    };
    {
        let mut mgr = mgr_lock.lock();
        if mgr.bypassed || mgr.post_init_done {
            return;
        }
        mgr.post_init_done = true;
        if mgr.planned.is_empty() {
            return;
        }
    }
    load_planned_for_stages(&[ModLoadStage::Early, ModLoadStage::PostInit], "post_init");
}

/// Edge-triggered notification from `snap_native.dll` when 3D world rendering becomes active.
/// Dispatches `Gta6ModOnWorldReady` once the local player ped pointer (`0x0ab56e38`) is non-null.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_mods_on_world_ready() {
    WORLD_ACTIVE_SIGNALED.store(true, Ordering::Release);
    if WORLD_READY_DISPATCHED.load(Ordering::Acquire) {
        return;
    }
    let Some(mgr_lock) = MOD_MGR.get() else {
        return;
    };
    {
        let mgr = mgr_lock.lock();
        if mgr.bypassed || (mgr.planned.is_empty() && mgr.loaded.is_empty()) {
            WORLD_READY_DISPATCHED.store(true, Ordering::Release);
            return;
        }
    }
    let ped = read_local_ped_ptr_safe();
    if ped != 0 {
        dispatch_world_ready_once(ped);
    } else {
        MODS_NEEDS_FRAME_POLL.store(true, Ordering::Release);
    }
}

/// Cleanly stops all active loaded mods (`Gta6ModStop`, `ws_stop`, or `vise_core_shutdown`)
/// under SEH outside the OS Loader Lock, WITHOUT calling `FreeLibrary`.
fn shutdown_mods_on(mgr_lock: &Mutex<ModManager>) -> usize {
    let targets: Vec<(String, Gta6ModStopFn)> = {
        let mut mgr = mgr_lock.lock();
        if mgr.bypassed || mgr.loaded.is_empty() {
            return 0;
        }
        mgr.tick_cbs.clear();
        TICK_CB_COUNT.store(0, Ordering::Release);
        MODS_NEEDS_FRAME_POLL.store(false, Ordering::Release);
        mgr.loaded
            .values_mut()
            .filter(|m| m.active && !m.faulted)
            .map(|m| {
                m.active = false;
                if let Some(ctx) = &m._host_ctx {
                    ctx.unregister_all_v2_callbacks();
                }
                (m.id.clone(), m.stop_fn)
            })
            .collect()
    };
    let mut stopped = 0usize;
    for (id, stop_fn) in targets {
        match call_mod_void_seh(stop_fn) {
            Ok(()) => {
                stopped += 1;
                pc_log!("[MODS] clean shutdown stopped '{id}'");
            }
            Err(seh) => {
                pc_log!(
                    "[MODS] FAULT during clean shutdown of '{id}': SEH=0x{:08x} at 0x{:x}",
                    seh.exception_code,
                    seh.exception_addr
                );
            }
        }
    }
    stopped
}

/// Clean process-exit notification from `snap_native.dll` before `ExitProcess(0)`.
/// One-shot and zero-cost when no mods are loaded.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_mods_on_shutdown() {
    if SHUTDOWN_CALLED.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::pc_bink_audio::shutdown_movie_audio();
    if let Some(mgr_lock) = MOD_MGR.get() {
        let _ = shutdown_mods_on(mgr_lock);
    }
    sync_mod_compat_guards(false);
}

/// Per-frame notification from `snap_native.dll` after `Present`.
/// Fast path returns immediately on a single relaxed atomic check when no mods or diag probes require polling.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_mods_on_frame_tick(delta_sec: f64) {
    if !MODS_NEEDS_FRAME_POLL.load(Ordering::Relaxed) {
        return;
    }
    if crate::pc_phone_probe::is_enabled() {
        crate::pc_phone_probe::on_frame_tick();
    }
    if WORLD_ACTIVE_SIGNALED.load(Ordering::Acquire)
        && !WORLD_READY_DISPATCHED.load(Ordering::Acquire)
    {
        let ped = read_local_ped_ptr_safe();
        if ped != 0 {
            dispatch_world_ready_once(ped);
        }
    }
    if TICK_CB_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let Some(mgr_lock) = MOD_MGR.get() else {
        return;
    };
    let cbs: Vec<(String, Gta6ModTickFn, *mut c_void)> = {
        let mgr = mgr_lock.lock();
        mgr.tick_cbs
            .iter()
            .map(|e| (e.mod_id.clone(), e.func, e.user_data))
            .collect()
    };
    for (id, func, ud) in cbs {
        if let Err(seh) = call_mod_tick_seh(func, ud, delta_sec) {
            pc_log!(
                "[MODS] FAULT in '{id}' tick callback SEH=0x{:08x} at 0x{:x} (unregistered)",
                seh.exception_code,
                seh.exception_addr
            );
            mark_mod_faulted(&id, "ERR_MOD_FAULTED_TICK", seh);
        }
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::AtomicU32;

    fn make_temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("snap_mods_ut_{pid}_{n}_{label}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn minimal_pe64_dll_bytes(machine: u16, characteristics: u16) -> Vec<u8> {
        let mut buf = vec![0u8; 256];
        buf[0] = b'M';
        buf[1] = b'Z';
        buf[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        buf[0x96..0x98].copy_from_slice(&characteristics.to_le_bytes());
        buf
    }

    fn valid_manifest_json(id: &str, order: i32, deps: &str, conflicts: &str) -> String {
        format!(
            r#"{{
                "schema_version": 1,
                "id": "{id}",
                "name": "Mod {id}",
                "version": "1.0.0",
                "author": "tester",
                "description": "unit test mod",
                "entry": "{id}.dll",
                "api_version": 1,
                "game_build": ">=1.0.2.1 <1.0.3.0",
                "load_stage": "post_init",
                "load_order": {order},
                "dependencies": {deps},
                "conflicts": {conflicts},
                "supports_hot_stop": true
            }}"#
        )
    }

    #[test]
    fn test_manifest_valid_and_invalid_cases() {
        let ok_json = valid_manifest_json("hello_world", 10, "[]", "[]");
        let m = parse_and_validate_manifest("hello_world", &ok_json, "1.0.2.1").unwrap();
        assert_eq!(m.id, "hello_world");
        assert_eq!(m.load_stage, ModLoadStage::PostInit);
        assert!(m.supports_hot_stop);

        // Bad JSON syntax & trailing garbage
        assert_eq!(
            parse_and_validate_manifest("hello_world", "{bad", "1.0.2.1")
                .unwrap_err()
                .code,
            "ERR_MANIFEST_JSON_INVALID"
        );
        assert_eq!(
            parse_and_validate_manifest("hello_world", &format!("{ok_json} garbage"), "1.0.2.1")
                .unwrap_err()
                .code,
            "ERR_MANIFEST_JSON_INVALID"
        );

        // Directory name / ID mismatch & reserved names
        assert_eq!(
            parse_and_validate_manifest("other_dir", &ok_json, "1.0.2.1")
                .unwrap_err()
                .code,
            "ERR_ID_MISMATCH"
        );
        assert!(!is_valid_mod_id("con"));
        assert!(!is_valid_mod_id("CON"));
        assert!(is_valid_mod_id("WorldSmith"));
        assert!(!is_valid_mod_id("bad space"));
        assert!(!is_valid_mod_id("_staging"));

        // Unsupported schema_version / api_version / game_build mismatch
        let bad_schema = ok_json.replace("\"schema_version\": 1", "\"schema_version\": 2");
        assert_eq!(
            parse_and_validate_manifest("hello_world", &bad_schema, "1.0.2.1")
                .unwrap_err()
                .code,
            "ERR_SCHEMA_UNSUPPORTED"
        );
        let bad_api = ok_json.replace("\"api_version\": 1", "\"api_version\": 99");
        assert_eq!(
            parse_and_validate_manifest("hello_world", &bad_api, "1.0.2.1")
                .unwrap_err()
                .code,
            "ERR_API_VERSION_UNSUPPORTED"
        );
        let bad_build = ok_json.replace(">=1.0.2.1 <1.0.3.0", "1.0.9.0");
        assert_eq!(
            parse_and_validate_manifest("hello_world", &bad_build, "1.0.2.1")
                .unwrap_err()
                .code,
            "ERR_GAME_BUILD_MISMATCH"
        );
    }

    #[test]
    fn test_path_traversal_and_pe64_validation() {
        for bad in [
            "../evil.dll",
            "sub/../../evil.dll",
            "\\abs.dll",
            "/abs.dll",
            "C:\\evil.dll",
            "not_a_dll.exe",
            "sub//a.dll",
        ] {
            assert_eq!(
                validate_relative_mod_path(bad, ".dll").unwrap_err().code,
                "ERR_ENTRY_PATH_ESCAPE",
                "expected rejection for '{bad}'"
            );
        }
        assert!(validate_relative_mod_path("bin/mod_core.dll", ".dll").is_ok());

        // PE64 DLL checks
        assert!(validate_pe64_dll_bytes(&minimal_pe64_dll_bytes(0x8664, 0x2022)).is_ok());
        assert_eq!(
            validate_pe64_dll_bytes(&minimal_pe64_dll_bytes(0x014c, 0x2022))
                .unwrap_err()
                .code,
            "ERR_ENTRY_NOT_PE64"
        );
        assert_eq!(
            validate_pe64_dll_bytes(&minimal_pe64_dll_bytes(0x8664, 0x0022))
                .unwrap_err()
                .code,
            "ERR_ENTRY_NOT_PE64"
        );
        assert_eq!(
            validate_pe64_dll_bytes(b"not a pe file").unwrap_err().code,
            "ERR_ENTRY_NOT_PE64"
        );
    }

    #[test]
    fn test_reparse_point_junction_rejected() {
        let root = make_temp_dir("reparse");
        let outside = root.join("outside_target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            outside.join("escape.dll"),
            minimal_pe64_dll_bytes(0x8664, 0x2022),
        )
        .unwrap();

        let mod_dir = root.join("mod_link");
        fs::create_dir_all(&mod_dir).unwrap();
        let sub_junc = mod_dir.join("bin");

        // Create a real Windows directory junction (does not require elevation).
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &sub_junc.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .expect("failed running cmd mklink /J");
        assert!(status.success(), "mklink /J failed");
        assert!(is_reparse_point(&sub_junc));

        let err = verify_mod_entry_dll(&mod_dir, "bin/escape.dll").unwrap_err();
        assert_eq!(err.code, "ERR_ENTRY_PATH_ESCAPE");

        // Also test junction as top-level mod dir.
        let top_junc = root.join("top_junc");
        let status2 = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &top_junc.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .expect("failed running cmd mklink /J");
        assert!(status2.success());
        let err2 = verify_mod_entry_dll(&top_junc, "escape.dll").unwrap_err();
        assert_eq!(err2.code, "ERR_ENTRY_PATH_ESCAPE");

        // Remove junctions safely before cleanup.
        let _ = fs::remove_dir(&sub_junc);
        let _ = fs::remove_dir(&top_junc);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_kahn_sort_determinism_cycles_and_conflicts() {
        let mut map = BTreeMap::new();
        for (id, order, deps, conflicts) in [
            ("mod_z", 50, "[]", "[]"),
            ("mod_a", 50, "[]", "[]"),
            ("base_lib", 100, "[]", "[]"),
            ("plugin_b", 10, r#"[{"id":"base_lib","version":">=1.0.0"}]"#, "[]"),
            ("plugin_a", 10, r#"[{"id":"base_lib"}]"#, "[]"),
            ("cyc_1", 0, r#"[{"id":"cyc_2"}]"#, "[]"),
            ("cyc_2", 0, r#"[{"id":"cyc_1"}]"#, "[]"),
            ("conf_hi", 5, "[]", r#"["conf_lo"]"#),
            ("conf_lo", 20, "[]", "[]"),
            ("conf_dep", 25, r#"[{"id":"conf_lo"}]"#, "[]"),
            ("missing_dep", 0, r#"[{"id":"does_not_exist"}]"#, "[]"),
        ] {
            let m = parse_and_validate_manifest(
                id,
                &valid_manifest_json(id, order, deps, conflicts),
                "1.0.2.1",
            )
            .unwrap();
            map.insert(id.to_owned(), m);
        }
        let enabled: BTreeSet<String> = map.keys().cloned().collect();
        let plan = resolve_dependency_plan(&map, &enabled);

        // Deterministic order:
        // conf_hi (order 5) -> mod_a (50) -> mod_z (50) -> base_lib (100) -> plugin_a (10) -> plugin_b (10)
        assert_eq!(
            plan.load_order,
            vec!["conf_hi", "mod_a", "mod_z", "base_lib", "plugin_a", "plugin_b"]
        );
        assert_eq!(plan.rejected["cyc_1"].code, "ERR_DEP_CYCLE");
        assert_eq!(plan.rejected["cyc_2"].code, "ERR_DEP_CYCLE");
        assert_eq!(plan.rejected["conf_lo"].code, "ERR_CONFLICT");
        assert_eq!(plan.rejected["conf_dep"].code, "ERR_DEP_DISABLED");
        assert_eq!(plan.rejected["missing_dep"].code, "ERR_DEP_MISSING");

        // Re-running yields byte-for-byte identical order.
        let plan2 = resolve_dependency_plan(&map, &enabled);
        assert_eq!(plan.load_order, plan2.load_order);
    }

    #[test]
    fn test_state_atomic_write_and_corrupt_recovery() {
        let root = make_temp_dir("state");
        let st_path = root.join("mods_state.json");

        let mut st = ModsStateFile::default();
        let prof = st.profiles.entry(r"D:\Snap\Mods".to_owned()).or_default();
        prof.safe_mode_notice_ack = true;
        let mut e = ModStateEntry::default();
        e.enabled = false;
        e.crash_count = 1;
        e.last_status = "disabled".to_owned();
        e.last_load_ms = 12;
        prof.mods.insert("hello_world".to_owned(), e);

        save_state_file_atomic(&st_path, &st).unwrap();
        let (loaded, recovered) = load_state_file_with_recovery(&st_path);
        assert!(!recovered);
        assert_eq!(loaded, st);

        // Corrupt the state file and verify backup + clean recovery.
        fs::write(&st_path, "{ truncated json !!!").unwrap();
        let (rebuilt, recovered2) = load_state_file_with_recovery(&st_path);
        assert!(recovered2);
        assert_eq!(rebuilt, ModsStateFile::default());
        let has_backup = fs::read_dir(&root)
            .unwrap()
            .filter_map(|x| x.ok())
            .any(|x| x.file_name().to_string_lossy().starts_with("mods_state.json.corrupt."));
        assert!(has_backup, "corrupt state backup was not created");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_pending_delete_cleanup() {
        let root = make_temp_dir("pending_del");
        let mods_dir = root.join("Mods");
        let victim = mods_dir.join("old_mod");
        let survivor = mods_dir.join("keep_mod");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("mod.json"), "{}").unwrap();
        fs::create_dir_all(&survivor).unwrap();

        let mut prof = ModProfileState::default();
        let mut del_e = ModStateEntry::default();
        del_e.pending_delete = true;
        prof.mods.insert("old_mod".to_owned(), del_e);
        prof.mods.insert("keep_mod".to_owned(), ModStateEntry::default());

        let removed = execute_pending_deletes(&mods_dir, &mut prof);
        assert_eq!(removed, vec!["old_mod"]);
        assert!(!victim.exists());
        assert!(survivor.exists());
        assert!(!prof.mods.contains_key("old_mod"));
        assert!(prof.mods.contains_key("keep_mod"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_protected_rva_denylist_binary_search() {
        let table = [
            ProtectedRvaRange { rva: 0x0, len: 0x1000 },
            ProtectedRvaRange { rva: 0x00b8_56a4, len: 5 },
            ProtectedRvaRange { rva: 0x0239_d19e, len: 5 },
            ProtectedRvaRange { rva: 0x0b00_0000, len: 0x40000 },
        ];
        assert!(ranges_overlap_protected(&table, 0x40, 4));
        assert!(ranges_overlap_protected(&table, 0x00b8_56a4, 1));
        assert!(ranges_overlap_protected(&table, 0x00b8_56a0, 5)); // overlaps tail byte 0x00b856a4
        assert!(ranges_overlap_protected(&table, 0x00b8_56a8, 4)); // overlaps last byte of 5B patch
        assert!(!ranges_overlap_protected(&table, 0x00b8_56a9, 4));
        assert!(!ranges_overlap_protected(&table, 0x0100_0000, 16));
        assert!(ranges_overlap_protected(&table, 0x0b00_1234, 8));
    }

    #[test]
    fn test_bypass_flags() {
        assert_eq!(
            should_bypass_mods_from_inputs(Some("1"), &[]),
            Some("GTA6_NO_MODS=1")
        );
        assert_eq!(
            should_bypass_mods_from_inputs(None, &["snap.exe".into(), "--prewarm-pso".into()]),
            Some("--prewarm-pso")
        );
        assert_eq!(
            should_bypass_mods_from_inputs(
                None,
                &["snap.exe".into(), "--prewarm-selfcheck".into()]
            ),
            Some("--prewarm-selfcheck")
        );
        assert_eq!(
            should_bypass_mods_from_inputs(None, &["snap.exe".into(), "--no-mods".into()]),
            Some("--no-mods")
        );
        assert_eq!(
            should_bypass_mods_from_inputs(Some("0"), &["snap.exe".into()]),
            None
        );
    }

    #[test]
    fn test_seh_guard_catches_access_violation() {
        unsafe extern "C" fn crash_now(_ctx: *mut c_void) {
            unsafe {
                let bad = std::hint::black_box(0x10usize) as *mut u32;
                std::ptr::write_volatile(bad, 0xDEAD_BEEF);
            }
        }
        let mut seh = SehResult::default();
        unsafe {
            gta6_mod_seh_call(crash_now, std::ptr::null_mut(), &mut seh);
        }
        assert_eq!(seh.caught, 1);
        assert_eq!(seh.exception_code, 0xC000_0005);
        assert_ne!(seh.exception_addr, 0);
    }

    fn write_minimal_pe64_dll_file(path: &Path) {
        let mut buf = vec![0u8; 512];
        buf[0] = b'M';
        buf[1] = b'Z';
        buf[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        buf[0x96..0x98].copy_from_slice(&0x2000u16.to_le_bytes()); // IMAGE_FILE_DLL
        fs::write(path, &buf).unwrap();
    }

    fn create_disk_mod(
        mods_dir: &Path,
        id: &str,
        name: &str,
        stage: &str,
        hot_stop: bool,
        game_build: &str,
    ) {
        let dir = mods_dir.join(id);
        fs::create_dir_all(&dir).unwrap();
        let dll_name = format!("{id}.dll");
        write_minimal_pe64_dll_file(&dir.join(&dll_name));
        let json = format!(
            r#"{{
  "schema_version": 1,
  "id": "{id}",
  "name": "{name}",
  "version": "1.2.3",
  "author": "tester",
  "description": "unit test mod 「quotes」",
  "entry": "{dll_name}",
  "api_version": 1,
  "game_build": "{game_build}",
  "load_stage": "{stage}",
  "supports_hot_stop": {hot_stop}
}}"#
        );
        fs::write(dir.join("mod.json"), json).unwrap();
    }

    fn make_test_manager(mods_dir: &Path, state_path: &Path, bypassed: bool) -> ModManager {
        let profile_key = canonicalize_dir_string(mods_dir);
        let (state_file, _) = load_state_file_with_recovery(state_path);
        let scan = if mods_dir.is_dir() && !bypassed {
            scan_mods_directory_on_disk(mods_dir)
        } else {
            DiskScanResult {
                discovered_dirs: 0,
                catalog: BTreeMap::new(),
                valid_manifests: BTreeMap::new(),
                verified_entries: HashMap::new(),
                scan_errors: BTreeMap::new(),
            }
        };
        ModManager {
            bypassed,
            bypass_reason: if bypassed {
                "--no-mods".to_owned()
            } else {
                String::new()
            },
            safe_mode_scanned: false,
            mods_dir: mods_dir.to_path_buf(),
            profile_key,
            state_path: state_path.to_path_buf(),
            state_file,
            catalog: scan.catalog,
            planned: Vec::new(),
            loaded: HashMap::new(),
            mapped_in_session: HashSet::new(),
            tick_cbs: Vec::new(),
            next_handle: 0,
            post_init_done: true,
            world_ready_done: false,
        }
    }

    #[test]
    fn test_phase2_refresh_and_version_incompatible_metadata() {
        let root = make_temp_dir("p2_refresh");
        let mods_dir = root.join("Mods");
        let state_path = root.join("mods_state.json");
        fs::create_dir_all(&mods_dir).unwrap();

        create_disk_mod(
            &mods_dir,
            "mod_incompat",
            "旧版测试 Mod",
            "post_init",
            true,
            ">=9.0.0.0",
        );

        let mut mgr = make_test_manager(&mods_dir, &state_path, false);
        let rep = mgr.refresh_scan_inner();
        assert!(rep.ok);
        let snap = mgr.snapshot_inner();
        assert_eq!(snap.items.len(), 1);
        let item = &snap.items[0];
        assert_eq!(item.id, "mod_incompat");
        assert_eq!(item.name, "旧版测试 Mod");
        assert_eq!(item.version, "1.2.3");
        assert_eq!(item.author, "tester");
        assert_eq!(item.status, ModUiStatus::Incompatible);
        assert_eq!(item.last_error_code, "ERR_GAME_BUILD_MISMATCH");
        assert!(!item.description.contains('「') && !item.description.contains('」'));

        // Drop a new valid mod into Mods/ and refresh -> discovered as NotLoaded!
        create_disk_mod(
            &mods_dir,
            "mod_fresh",
            "新放入的 Mod",
            "post_init",
            true,
            ">=1.0.2.1 <1.0.3.0",
        );
        let rep2 = mgr.refresh_scan_inner();
        assert!(rep2.ok && rep2.list_changed);
        let snap2 = mgr.snapshot_inner();
        assert_eq!(snap2.items.len(), 2);
        assert_eq!(snap2.unloaded_new_count, 1);
        let fresh = snap2.items.iter().find(|i| i.id == "mod_fresh").unwrap();
        assert_eq!(fresh.status, ModUiStatus::NotLoaded);

        // Removing the unloaded mod on disk + refresh cleans it up cleanly.
        fs::remove_dir_all(mods_dir.join("mod_fresh")).unwrap();
        let rep3 = mgr.refresh_scan_inner();
        assert!(rep3.ok && rep3.list_changed);
        let snap3 = mgr.snapshot_inner();
        assert_eq!(snap3.items.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_phase2_crash_blame_lockfree_and_auto_quarantine_and_unquarantine() {
        let root = make_temp_dir("p2_blame");
        let mods_dir = root.join("Mods");
        let state_path = root.join("mods_state.json");
        fs::create_dir_all(&mods_dir).unwrap();
        let profile_key = canonicalize_dir_string(&mods_dir);

        // Configure pre-allocated blame target and synthetic loaded-mod address range.
        configure_blame_target(&state_path, &profile_key);
        let fake_base: usize = 0x0000_7FF1_8800_0000;
        let fake_size: usize = 0x20000;
        register_loaded_mod_range_raw("mod_crashy", "mod_crashy.dll", fake_base, fake_size);

        // 1. Direct RIP match writes lock-free blame file and formats log line.
        let msg = attribute_unhandled_crash_lockfree(
            0xC000_0005,
            (fake_base + 0x1234) as u64,
            &[0x1400_0100],
        )
        .expect("RIP inside mod range must attribute blame");
        assert!(msg.contains("mod=mod_crashy"));
        assert!(msg.contains("mod_crashy.dll+0x1234"));
        assert!(msg.contains("source=rip"));
        let bpath = blame_path_for_state(&state_path);
        assert!(bpath.exists(), "blame marker file must be written");

        // 2. Next-boot consume merges blame & auto-quarantines (elapsed_ms <= 15s boot crash).
        let mut st_file = ModsStateFile::default();
        let merged = consume_crash_blame_file(&state_path, &profile_key, &mut st_file)
            .expect("blame file should merge on next boot");
        assert_eq!(merged, ("mod_crashy".to_owned(), true));
        assert!(!bpath.exists(), "blame file must be removed after merge");
        let entry = &st_file.profiles[&profile_key].mods["mod_crashy"];
        assert!(entry.quarantined);
        assert!(!entry.enabled);
        assert_eq!(entry.crash_count, 1);
        assert_eq!(entry.last_status, "quarantined");
        assert_eq!(entry.last_error_code, "ERR_MOD_UNHANDLED_CRASH");

        // 3. Consecutive non-boot crashes (elapsed > 15s) quarantine on 2nd crash.
        let mut st_file2 = ModsStateFile::default();
        let late_rec = CrashBlameRecord {
            profile_key: profile_key.clone(),
            mod_id: "mod_late".to_owned(),
            dll: "mod_late.dll".to_owned(),
            rva: 0x4560,
            code: 0xC000_001D,
            elapsed_ms: 90_000,
            source: "stack".to_owned(),
        };
        let (_, q1) = apply_crash_blame_to_state(&mut st_file2, &profile_key, &late_rec);
        assert!(!q1, "1st late crash should fault without immediate quarantine");
        assert_eq!(st_file2.profiles[&profile_key].mods["mod_late"].crash_count, 1);

        let (_, q2) = apply_crash_blame_to_state(&mut st_file2, &profile_key, &late_rec);
        assert!(q2, "2nd consecutive crash must auto-quarantine");
        let e2 = &st_file2.profiles[&profile_key].mods["mod_late"];
        assert!(e2.quarantined && !e2.enabled && e2.crash_count == 2);

        // 4. Stack-frame attribution (RIP outside mod, stack PC inside mod).
        let stack_msg = attribute_unhandled_crash_lockfree(
            0xC000_0005,
            0x0000_7FF6_0001_0000,
            &[0x0000_7FF6_0002_0000, (fake_base + 0x2220) as u64],
        )
        .expect("stack frame inside mod range must attribute blame");
        assert!(stack_msg.contains("source=stack") && stack_msg.contains("+0x2220"));
        let _ = fs::remove_file(&bpath);

        // 5. SEH consecutive quarantine policy check.
        let mut seh_st = ModStateEntry::default();
        seh_st.crash_count = 1;
        assert!(!apply_seh_quarantine_policy(&mut seh_st));
        assert_eq!(seh_st.last_status, "faulted");
        seh_st.crash_count = 2;
        assert!(apply_seh_quarantine_policy(&mut seh_st));
        assert!(seh_st.quarantined && !seh_st.enabled && seh_st.last_status == "quarantined");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_phase2_state_transitions_pending_delete_and_safe_mode() {
        let root = make_temp_dir("p2_sm");
        let mods_dir = root.join("Mods");
        let state_path = root.join("mods_state.json");
        fs::create_dir_all(&mods_dir).unwrap();
        create_disk_mod(
            &mods_dir,
            "mod_early",
            "早期测试 Mod",
            "early",
            false,
            ">=1.0.2.1 <1.0.3.0",
        );
        create_disk_mod(
            &mods_dir,
            "mod_hot",
            "热停用 Mod",
            "post_init",
            true,
            ">=1.0.2.1 <1.0.3.0",
        );

        // Safe Mode lazy-loads catalog for rescue without loading any DLL.
        let safe_mgr = Mutex::new(make_test_manager(&mods_dir, &state_path, true));
        let safe_snap = safe_mgr.lock().snapshot_inner();
        assert!(safe_snap.bypassed);
        assert_eq!(safe_snap.items.len(), 2);
        assert!(safe_mgr.lock().loaded.is_empty());
        // Enabling in safe mode marks restart required and persists without loading DLL.
        let safe_en = enable_or_load_mod_on(&safe_mgr, "mod_hot");
        assert!(safe_en.ok && safe_en.needs_restart);
        assert!(safe_mgr.lock().loaded.is_empty());

        // Normal manager: test early-stage enable -> restart required, disable -> Disabled,
        // unmapped uninstall -> immediate disk delete, mapped uninstall -> pending_delete -> cancel -> re-uninstall -> next-boot delete,
        // and quarantine -> unquarantine (left disabled).
        let mgr_lock = Mutex::new(make_test_manager(&mods_dir, &state_path, false));
        let r_early = enable_or_load_mod_on(&mgr_lock, "mod_early");
        assert!(r_early.ok && r_early.needs_restart);
        let snap0 = mgr_lock.lock().snapshot_inner();
        assert_eq!(
            snap0.items.iter().find(|i| i.id == "mod_early").unwrap().status,
            ModUiStatus::EnabledPendingRestart
        );

        let r_dis = disable_mod_on(&mgr_lock, "mod_early");
        assert!(r_dis.ok && !r_dis.needs_restart);
        let snap1 = mgr_lock.lock().snapshot_inner();
        assert_eq!(
            snap1.items.iter().find(|i| i.id == "mod_early").unwrap().status,
            ModUiStatus::Disabled
        );

        // Unmapped mod uninstall deletes directory immediately!
        let r_un_imm = uninstall_mod_on(&mgr_lock, "mod_early");
        assert!(r_un_imm.ok && r_un_imm.list_changed && !r_un_imm.needs_restart);
        assert!(!mods_dir.join("mod_early").exists());

        // Mapped mod quarantine -> unquarantine -> uninstall -> pending_delete -> cancel -> uninstall -> next-boot delete.
        {
            let mut mgr = mgr_lock.lock();
            let pk = mgr.profile_key.clone();
            mgr.mapped_in_session.insert("mod_hot".to_owned());
            let st = mgr
                .state_file
                .profiles
                .entry(pk)
                .or_default()
                .mods
                .entry("mod_hot".to_owned())
                .or_default();
            st.quarantined = true;
            st.crash_count = 2;
            st.enabled = false;
            st.last_status = "quarantined".to_owned();
        }
        assert_eq!(
            mgr_lock.lock().snapshot_inner().items.iter().find(|i| i.id == "mod_hot").unwrap().status,
            ModUiStatus::Quarantined
        );
        let r_unq = unquarantine_mod_on(&mgr_lock, "mod_hot", false);
        assert!(r_unq.ok);
        let hot_after_unq = mgr_lock
            .lock()
            .snapshot_inner()
            .items
            .into_iter()
            .find(|i| i.id == "mod_hot")
            .unwrap();
        assert_eq!(hot_after_unq.status, ModUiStatus::Disabled);
        assert_eq!(hot_after_unq.crash_count, 0);

        let r_un_map = uninstall_mod_on(&mgr_lock, "mod_hot");
        assert!(r_un_map.ok && r_un_map.needs_restart && !r_un_map.list_changed);
        assert!(mods_dir.join("mod_hot").exists(), "mapped mod must wait for next boot");
        let snap_pd = mgr_lock.lock().snapshot_inner();
        let hot_pd = snap_pd.items.iter().find(|i| i.id == "mod_hot").unwrap();
        assert_eq!(hot_pd.status, ModUiStatus::PendingDelete);
        assert!(hot_pd.can_cancel_pending_delete);
        assert!(!hot_pd.can_uninstall);
        assert_eq!(snap_pd.pending_restart_count, 1);

        let r_cancel = cancel_pending_delete_on(&mgr_lock, "mod_hot");
        assert!(r_cancel.ok);
        assert_eq!(
            mgr_lock.lock().snapshot_inner().items.iter().find(|i| i.id == "mod_hot").unwrap().status,
            ModUiStatus::Disabled
        );

        let r_un_map2 = uninstall_mod_on(&mgr_lock, "mod_hot");
        assert!(r_un_map2.ok && r_un_map2.needs_restart);

        // Next boot pending_delete removes the directory from disk!
        {
            let mut mgr = mgr_lock.lock();
            let pk = mgr.profile_key.clone();
            let prof_mut = mgr.state_file.profiles.get_mut(&pk).unwrap();
            let removed = execute_pending_deletes(&mods_dir, prof_mut);
            assert_eq!(removed, vec!["mod_hot".to_owned()]);
        }
        assert!(!mods_dir.join("mod_hot").exists());

        let _ = fs::remove_dir_all(&root);
    }

    fn build_minimal_pe64_with_exports(export_names: &[&str]) -> Vec<u8> {
        let mut buf = vec![0u8; 0x600];
        buf[0] = b'M';
        buf[1] = b'Z';
        buf[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        // PE header at 0x80
        buf[0x80..0x84].copy_from_slice(b"PE\0\0");
        buf[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes()); // Machine AMD64
        buf[0x86..0x88].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections = 1
        buf[0x94..0x96].copy_from_slice(&0xF0u16.to_le_bytes()); // SizeOfOptionalHeader
        buf[0x96..0x98].copy_from_slice(&0x2022u16.to_le_bytes()); // IMAGE_FILE_DLL
        let opt = 0x98usize;
        buf[opt..opt + 2].copy_from_slice(&0x020bu16.to_le_bytes()); // PE32+
        // Export directory at RVA 0x1000 (file off 0x200)
        if !export_names.is_empty() {
            buf[opt + 112..opt + 116].copy_from_slice(&0x1000u32.to_le_bytes());
            buf[opt + 116..opt + 120].copy_from_slice(&0x180u32.to_le_bytes());
        }
        // Section 0: .rdata va=0x1000 vs=0x400 rp=0x200 rs=0x400
        let sec = opt + 0xF0;
        buf[sec..sec + 6].copy_from_slice(b".rdata");
        buf[sec + 8..sec + 12].copy_from_slice(&0x400u32.to_le_bytes());
        buf[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        buf[sec + 16..sec + 20].copy_from_slice(&0x400u32.to_le_bytes());
        buf[sec + 20..sec + 24].copy_from_slice(&0x200u32.to_le_bytes());

        if !export_names.is_empty() {
            let exp_off = 0x200usize;
            let num = export_names.len() as u32;
            buf[exp_off + 20..exp_off + 24].copy_from_slice(&num.to_le_bytes());
            buf[exp_off + 24..exp_off + 28].copy_from_slice(&num.to_le_bytes());
            let aon_rva = 0x1040u32;
            buf[exp_off + 32..exp_off + 36].copy_from_slice(&aon_rva.to_le_bytes());
            let aon_off = 0x240usize;
            let mut str_rva = 0x1080u32;
            let mut str_off = 0x280usize;
            for (i, sym) in export_names.iter().enumerate() {
                buf[aon_off + i * 4..aon_off + i * 4 + 4].copy_from_slice(&str_rva.to_le_bytes());
                buf[str_off..str_off + sym.len()].copy_from_slice(sym.as_bytes());
                buf[str_off + sym.len()] = 0;
                let step = sym.len() + 1;
                str_rva += step as u32;
                str_off += step;
            }
        }
        buf
    }

    #[test]
    fn test_phase3_ws_lifecycle_discovery_and_seh_invocation() {
        let root = make_temp_dir("p3_ws_life");
        let mods_dir = root.join("Mods");
        let ws_dir = mods_dir.join("WorldSmith");
        let core_dir = ws_dir.join("forge");
        fs::create_dir_all(&core_dir).unwrap();

        // Non-matching watcher DLL at top level (no exports) + core DLL exporting ws_start/ws_stop.
        let watcher_path = ws_dir.join("watcher.dll");
        let core_path = core_dir.join("trainer_core.dll");
        fs::write(&watcher_path, build_minimal_pe64_with_exports(&[])).unwrap();
        fs::write(
            &core_path,
            build_minimal_pe64_with_exports(&["ws_notice", "ws_start", "ws_stop"]),
        )
        .unwrap();

        assert!(!pe64_file_has_exports(&watcher_path, &["ws_start", "ws_stop"]));
        assert!(pe64_file_has_exports(&core_path, &["ws_start", "ws_stop"]));

        // Scan Mods/ without mod.json -> automatically discovers WorldSmith/forge/trainer_core.dll!
        let scan = scan_mods_directory_on_disk(&mods_dir);
        assert_eq!(scan.discovered_dirs, 1);
        assert!(scan.scan_errors.is_empty());
        let m = scan.valid_manifests.get("WorldSmith").expect("WorldSmith discovered");
        assert_eq!(m.id, "WorldSmith");
        assert_eq!(m.entry, "forge/trainer_core.dll");
        assert_eq!(m.load_stage, ModLoadStage::PostInit);
        assert!(m.supports_hot_stop);

        // Empty folder without mod.json and without ws_start/ws_stop DLL -> fail-closed ERR_MANIFEST_MISSING!
        let empty_dir = mods_dir.join("EmptyMod");
        fs::create_dir_all(&empty_dir).unwrap();
        fs::write(empty_dir.join("random.dll"), build_minimal_pe64_with_exports(&["foo"])).unwrap();
        let scan2 = scan_mods_directory_on_disk(&mods_dir);
        assert_eq!(scan2.scan_errors["EmptyMod"].code, "ERR_MANIFEST_MISSING");

        // SEH-guarded ws_start call: success (1), refuse (0), and fault (AV caught cleanly).
        static RECEIVED_LEN: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn fake_ws_start_ok(dir_w: *const u16) -> u8 {
            if dir_w.is_null() {
                return 0;
            }
            let mut n = 0usize;
            while unsafe { *dir_w.add(n) } != 0 && n < 512 {
                n += 1;
            }
            RECEIVED_LEN.store(n as u32, Ordering::SeqCst);
            1
        }
        unsafe extern "C" fn fake_ws_start_refuse(_dir_w: *const u16) -> u8 {
            0
        }
        unsafe extern "C" fn fake_ws_start_fault(_dir_w: *const u16) -> u8 {
            unsafe {
                std::ptr::write_volatile(std::hint::black_box(0x20usize) as *mut u32, 1);
            }
            1
        }
        let w = to_wide_z(OsStr::new(r"D:\Mods\WorldSmith\forge"));
        assert_eq!(call_ws_start_seh(fake_ws_start_ok, w.as_ptr()).unwrap(), 1);
        assert_eq!(RECEIVED_LEN.load(Ordering::SeqCst), 24);
        assert_eq!(call_ws_start_seh(fake_ws_start_refuse, w.as_ptr()).unwrap(), 0);
        let seh = call_ws_start_seh(fake_ws_start_fault, w.as_ptr()).unwrap_err();
        assert_eq!(seh.caught, 1);
        assert_eq!(seh.exception_code, 0xC000_0005);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_v010_mods_state_silent_readonly_migration() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("snap_mods_mig_ut_{pid}"));
        let _ = fs::remove_dir_all(&root);
        let legacy_dir = root.join(["dooms", "day"].concat());
        let snap_dir = root.join("Snap");
        fs::create_dir_all(&legacy_dir).unwrap();

        let snap_state = snap_dir.join("mods_state.json");
        assert!(!migrate_legacy_mods_state_if_missing(&snap_state));

        let mut st = ModsStateFile::default();
        let mut prof = ModProfileState::default();
        prof.mods.insert(
            "mod_alpha".into(),
            ModStateEntry {
                enabled: true,
                last_entry_sha256: "abc123".into(),
                ..ModStateEntry::default()
            },
        );
        st.profiles.insert("d:/snap/mods".into(), prof);

        let legacy_state = legacy_dir.join("mods_state.json");
        save_state_file_atomic(&legacy_state, &st).unwrap();
        let legacy_before = fs::read(&legacy_state).unwrap();

        let (loaded, recovered) = load_state_file_with_recovery(&snap_state);
        assert!(!recovered);
        assert!(snap_state.is_file());
        assert!(loaded.profiles.contains_key("d:/snap/mods"));
        assert_eq!(
            loaded.profiles["d:/snap/mods"].mods["mod_alpha"].last_entry_sha256,
            "abc123"
        );
        assert_eq!(fs::read(&legacy_state).unwrap(), legacy_before);

        // Must never overwrite an existing Snap\mods_state.json
        let empty = ModsStateFile::default();
        save_state_file_atomic(&snap_state, &empty).unwrap();
        assert!(!migrate_legacy_mods_state_if_missing(&snap_state));
        let (reloaded, _) = load_state_file_with_recovery(&snap_state);
        assert!(reloaded.profiles.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_vise_core_discovery_ignores_proxy_and_prefers_shallow_entry() {
        let root = make_temp_dir("vise_disc");
        let mods_dir = root.join("Mods");
        let vise_dir = mods_dir.join("VISE");
        let plugins_dir = vise_dir.join("plugins");
        fs::create_dir_all(&plugins_dir).unwrap();

        // Unused xinput1_4.dll proxy (no vise_core_* exports) + top-level vise_core.dll + deeper decoy.
        fs::write(
            vise_dir.join("xinput1_4.dll"),
            build_minimal_pe64_with_exports(&["XInputGetState", "XInputSetState"]),
        )
        .unwrap();
        fs::write(
            vise_dir.join("vise_core.dll"),
            build_minimal_pe64_with_exports(&["vise_core_bootstrap", "vise_core_shutdown"]),
        )
        .unwrap();
        fs::write(
            plugins_dir.join("nested_core.dll"),
            build_minimal_pe64_with_exports(&["vise_core_bootstrap", "vise_core_shutdown"]),
        )
        .unwrap();

        let scan = scan_mods_directory_on_disk(&mods_dir);
        assert_eq!(scan.discovered_dirs, 1);
        assert!(scan.scan_errors.is_empty());
        let m = scan.valid_manifests.get("VISE").expect("VISE discovered");
        assert_eq!(m.id, "VISE");
        assert_eq!(m.entry, "vise_core.dll");
        assert_eq!(m.load_stage, ModLoadStage::PostInit);
        assert!(m.supports_hot_stop);

        // Folder with only xinput1_4.dll proxy (no vise_core.dll) must fail closed.
        let proxy_only = mods_dir.join("ProxyOnly");
        fs::create_dir_all(&proxy_only).unwrap();
        fs::write(
            proxy_only.join("xinput1_4.dll"),
            build_minimal_pe64_with_exports(&["XInputGetState"]),
        )
        .unwrap();

        // Folder with partial export (missing vise_core_shutdown) must fail closed.
        let partial = mods_dir.join("PartialVise");
        fs::create_dir_all(&partial).unwrap();
        fs::write(
            partial.join("vise_core.dll"),
            build_minimal_pe64_with_exports(&["vise_core_bootstrap"]),
        )
        .unwrap();

        let scan2 = scan_mods_directory_on_disk(&mods_dir);
        assert_eq!(scan2.scan_errors["ProxyOnly"].code, "ERR_MANIFEST_MISSING");
        assert_eq!(scan2.scan_errors["PartialVise"].code, "ERR_MANIFEST_MISSING");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_vise_core_seh_bootstrap_and_fault_isolation() {
        static GOT_LEN: AtomicU32 = AtomicU32::new(0);
        unsafe extern "C" fn fake_vise_boot_ok(root_dir_w: *const u16) {
            if root_dir_w.is_null() {
                return;
            }
            let mut n = 0usize;
            while unsafe { *root_dir_w.add(n) } != 0 && n < 512 {
                n += 1;
            }
            GOT_LEN.store(n as u32, Ordering::SeqCst);
        }
        unsafe extern "C" fn fake_vise_boot_fault(_root_dir_w: *const u16) {
            unsafe {
                std::ptr::write_volatile(std::hint::black_box(0x20usize) as *mut u32, 1);
            }
        }

        let w = to_wide_z(OsStr::new(r"D:\Snap\Mods\VISE"));
        call_vise_bootstrap_seh(fake_vise_boot_ok, w.as_ptr()).expect("bootstrap succeeds");
        assert_eq!(GOT_LEN.load(Ordering::SeqCst), 17);

        let seh = call_vise_bootstrap_seh(fake_vise_boot_fault, w.as_ptr()).unwrap_err();
        assert_eq!(seh.caught, 1);
        assert_eq!(seh.exception_code, 0xC000_0005);
    }

    #[test]
    fn test_child_dll_dir_prefix_crash_blame_matcher() {
        let prefix: Vec<u16> = r"d:\snap\mods\vise\".encode_utf16().collect();
        let mut out = [0u8; 64];

        let p1: Vec<u16> = r"D:\Snap\Mods\VISE\plugins\bad_menu.asi".encode_utf16().collect();
        let n1 = match_module_path_against_dir_prefix(&p1, &prefix, &mut out).expect("must match");
        assert_eq!(&out[..n1], b"bad_menu.asi");

        let p2: Vec<u16> = r"\\?\D:\SNAP\MODS\VISE\plugins\sub\helper.dll"
            .encode_utf16()
            .collect();
        let n2 = match_module_path_against_dir_prefix(&p2, &prefix, &mut out).expect("must match \\\\?\\");
        assert_eq!(&out[..n2], b"helper.dll");

        // Sibling folder `VISE2` must NOT match `vise\`.
        let p3: Vec<u16> = r"D:\Snap\Mods\VISE2\plugins\other.asi".encode_utf16().collect();
        assert!(match_module_path_against_dir_prefix(&p3, &prefix, &mut out).is_none());

        // System DLL outside Mods must NOT match.
        let p4: Vec<u16> = r"C:\Windows\System32\ntdll.dll".encode_utf16().collect();
        assert!(match_module_path_against_dir_prefix(&p4, &prefix, &mut out).is_none());
    }

    #[test]
    fn test_clean_shutdown_stops_active_mods_under_seh() {
        static OK_STOPS: AtomicU32 = AtomicU32::new(0);
        static INACTIVE_STOPS: AtomicU32 = AtomicU32::new(0);

        unsafe extern "C" fn fake_boot(_root: *const u16) {}
        unsafe extern "C" fn fake_stop_ok() {
            OK_STOPS.fetch_add(1, Ordering::SeqCst);
        }
        unsafe extern "C" fn fake_stop_fault() {
            unsafe {
                std::ptr::write_volatile(std::hint::black_box(0x28usize) as *mut u32, 1);
            }
        }
        unsafe extern "C" fn fake_stop_inactive() {
            INACTIVE_STOPS.fetch_add(1, Ordering::SeqCst);
        }

        let make_loaded = |id: &str, active: bool, stop_fn: Gta6ModStopFn| LoadedMod {
            id: id.to_owned(),
            manifest: ModManifest {
                schema_version: MOD_SCHEMA_VERSION,
                id: id.to_owned(),
                name: id.to_owned(),
                version: "1.0.0".to_owned(),
                author: "test".to_owned(),
                description: String::new(),
                entry: "vise_core.dll".to_owned(),
                api_version: MOD_ABI_VERSION,
                game_build: CURRENT_GAME_BUILD.to_owned(),
                load_stage: ModLoadStage::PostInit,
                load_order: 0,
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                icon: None,
                license: None,
                supports_hot_stop: true,
                supports_hot_unload: false,
            },
            dll_path: PathBuf::from("vise_core.dll"),
            entry_sha256: String::new(),
            module: std::ptr::null_mut(),
            start_kind: ModStartKind::ViseLifecycle(fake_boot),
            stop_fn,
            on_world_ready_fn: None,
            active,
            faulted: false,
            _host_ctx: None,
            _host_api: None,
            lifecycle_dir_w: Some(to_wide_z(OsStr::new(r"D:\Snap\Mods\VISE"))),
        };

        let mut loaded = HashMap::new();
        loaded.insert("vise_ok".to_owned(), make_loaded("vise_ok", true, fake_stop_ok));
        loaded.insert(
            "vise_fault".to_owned(),
            make_loaded("vise_fault", true, fake_stop_fault),
        );
        loaded.insert(
            "vise_off".to_owned(),
            make_loaded("vise_off", false, fake_stop_inactive),
        );

        let mgr = Mutex::new(ModManager {
            bypassed: false,
            bypass_reason: String::new(),
            safe_mode_scanned: false,
            mods_dir: PathBuf::new(),
            profile_key: String::new(),
            state_path: PathBuf::new(),
            state_file: ModsStateFile::default(),
            catalog: BTreeMap::new(),
            planned: Vec::new(),
            loaded,
            mapped_in_session: HashSet::new(),
            tick_cbs: Vec::new(),
            next_handle: 0,
            post_init_done: true,
            world_ready_done: false,
        });

        let stopped = shutdown_mods_on(&mgr);
        assert_eq!(stopped, 1);
        assert_eq!(OK_STOPS.load(Ordering::SeqCst), 1);
        assert_eq!(INACTIVE_STOPS.load(Ordering::SeqCst), 0);
        assert!(mgr.lock().loaded.values().all(|m| !m.active));

        // Second call must be a no-op.
        assert_eq!(shutdown_mods_on(&mgr), 0);
        assert_eq!(OK_STOPS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_vise_early_plugin_promotion_and_vicehook_priority() {
        let root = make_temp_dir("vise_early_vh");
        let mods_dir = root.join("Mods");

        // 1. VISE folder containing BOTH ViceHook.dll AND vise_core.dll AND an early plugin:
        //    MUST select vise_core.dll (never ViceHook.dll despite ASCII 'V' < 'v') AND promote
        //    load_stage to ModLoadStage::Early!
        let vise_early = mods_dir.join("ViseBundle");
        fs::create_dir_all(vise_early.join("plugins")).unwrap();
        fs::write(
            vise_early.join("ViceHook.dll"),
            build_minimal_pe64_with_exports(&["scriptRegister", "nativeCall", "getGameBase", "gameImageSet"]),
        )
        .unwrap();
        fs::write(
            vise_early.join("vise_core.dll"),
            build_minimal_pe64_with_exports(&["vise_core_bootstrap", "vise_core_shutdown"]),
        )
        .unwrap();
        fs::write(
            vise_early.join("plugins").join("early_mod.asi"),
            build_minimal_pe64_with_exports(&["vise_plugin_init", "vise_plugin_start_early"]),
        )
        .unwrap();

        // 2. Standalone ViceHook folder (no vise_core.dll) -> discovers ViceHook.dll!
        let vh_only = mods_dir.join("StandaloneVH");
        fs::create_dir_all(&vh_only).unwrap();
        fs::write(
            vh_only.join("ViceHook.dll"),
            build_minimal_pe64_with_exports(&["scriptRegister", "nativeCall", "getGameBase", "gameImageSet"]),
        )
        .unwrap();

        // 3. Known RPF9-hijacker DLL WardrobeStudioArchives.dll MUST be skipped!
        let hijacker = mods_dir.join("BadArchives");
        fs::create_dir_all(&hijacker).unwrap();
        fs::write(
            hijacker.join("WardrobeStudioArchives.dll"),
            build_minimal_pe64_with_exports(&["ws_start", "ws_stop"]),
        )
        .unwrap();

        let scan = scan_mods_directory_on_disk(&mods_dir);
        let m_vise = scan.valid_manifests.get("ViseBundle").expect("ViseBundle discovered");
        assert_eq!(m_vise.entry, "vise_core.dll");
        assert_eq!(m_vise.load_stage, ModLoadStage::Early);

        let m_vh = scan.valid_manifests.get("StandaloneVH").expect("StandaloneVH discovered");
        assert_eq!(m_vh.entry, "ViceHook.dll");
        assert_eq!(m_vh.load_stage, ModLoadStage::PostInit);
        assert!(!m_vh.supports_hot_stop);

        assert_eq!(scan.scan_errors["BadArchives"].code, "ERR_MANIFEST_MISSING");

        let _ = fs::remove_dir_all(&root);
    }
}
