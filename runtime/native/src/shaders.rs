//! R2-10: Minimal shader diagnostic name lookup + hardware wave selection.
//!
//! All shaders are now loaded natively by RAGE directly from offline-cooked PC `assets/shaders.rpf`
//! (0 runtime `shaders.w*.dxil.pak` mapping, 0 runtime DXBC digest lookup, 0 RectList GS lookup).
//! Only `shaders.names.tsv` (human-readable diagnostic names for logs/profiler) and `selected_wave()`
//! remain here.

use rustc_hash::FxHashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static NAME_MAP: OnceLock<FxHashMap<[u8; 16], Box<str>>> = OnceLock::new();
static COMP_NAME_MAP: OnceLock<FxHashMap<u64, Box<str>>> = OnceLock::new();
static SHADERS_NAMES_RAM_BYTES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn cpu_ram_breakdown() -> (u64, u64, u64, u64) {
    (0, 0, 0, SHADERS_NAMES_RAM_BYTES.load(Ordering::Relaxed))
}

fn shader_names() -> &'static FxHashMap<[u8; 16], Box<str>> {
    NAME_MAP.get_or_init(|| {
        let mut map = FxHashMap::default();
        let mut str_bytes = 0u64;
        let path = assets_dir().join("shaders.names.tsv");
        if let Ok(txt) = std::fs::read_to_string(path) {
            for line in txt.lines() {
                let mut parts = line.splitn(3, '\t');
                let Some(khex) = parts.next() else { continue };
                let _stage = parts.next();
                let Some(name) = parts.next() else { continue };
                if khex.len() == 32 {
                    let mut k = [0u8; 16];
                    let mut ok = true;
                    for i in 0..16 {
                        if let Ok(b) = u8::from_str_radix(&khex[i * 2..i * 2 + 2], 16) {
                            k[i] = b;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        str_bytes += name.len() as u64;
                        map.insert(k, name.into());
                    }
                }
            }
        }
        let approx = str_bytes
            + (map.capacity() as u64) * (std::mem::size_of::<([u8; 16], Box<str>)>() as u64 + 1);
        SHADERS_NAMES_RAM_BYTES.store(approx, Ordering::Relaxed);
        map
    })
}

fn comp_shader_names() -> &'static FxHashMap<u64, Box<str>> {
    COMP_NAME_MAP.get_or_init(|| {
        let mut map = FxHashMap::default();
        let wave = SELECTED_WAVE.get().copied().unwrap_or(64);
        let fname = format!("shaders.comp_names.w{wave}.tsv");
        let path = assets_dir().join(&fname);
        if let Ok(txt) = std::fs::read_to_string(path) {
            for line in txt.lines() {
                if line.starts_with('#') || line.starts_with("comp_prog_hash") {
                    continue;
                }
                let mut parts = line.splitn(3, '\t');
                let Some(hhex) = parts.next() else { continue };
                let _status = parts.next();
                let Some(name) = parts.next() else { continue };
                if let Ok(h) = u64::from_str_radix(hhex.trim(), 16) {
                    map.insert(h, name.trim().into());
                }
            }
        }
        map
    })
}

pub fn lookup_name(key: &[u8; 16]) -> Option<&'static str> {
    if let Some(s) = shader_names().get(key) {
        return Some(&**s);
    }
    if key[8..] == [0u8; 8] {
        let h = u64::from_le_bytes(key[0..8].try_into().ok()?);
        if let Some(s) = comp_shader_names().get(&h) {
            return Some(&**s);
        }
    }
    None
}

pub fn format_key_and_name(stage: u8, key: &[u8; 16]) -> String {
    let st = match stage {
        0 => "VS",
        1 => "PS",
        2 => "CS",
        3 => "MS",
        4 => "GS",
        5 => "HS",
        6 => "DS",
        7 => "AS",
        _ => "SH",
    };
    let mut kh = String::with_capacity(32);
    for &b in key {
        use std::fmt::Write as _;
        let _ = write!(kh, "{b:02x}");
    }
    if let Some(name) = lookup_name(key) {
        format!("{st}:{kh}({name})")
    } else {
        format!("{st}:{kh}")
    }
}

pub(crate) fn assets_dir() -> PathBuf {
    if let Ok(v) = std::env::var("GTA6_ASSETS_DIR") {
        return PathBuf::from(v);
    }
    PathBuf::from(r"assets")
}

static SELECTED_WAVE: OnceLock<u32> = OnceLock::new();

pub(crate) fn set_selected_wave(wave: u32) {
    let _ = SELECTED_WAVE.set(wave);
}

pub fn selected_wave() -> u32 {
    *SELECTED_WAVE.get_or_init(|| {
        let c = &crate::device::gpu()
            .expect("shader selection requires a D3D12 device")
            .caps;
        c.wave()
    })
}
