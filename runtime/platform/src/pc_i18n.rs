//! Native In-Game UI Language & Scaleform Font-Library Safety Gate (`doomsday_platform.dll`).
//!
//! Root cause of tofu/blocks (`▯▯▯▯`) on non-Chinese Windows:
//! - At startup (`game_scarlett_master.exe` RVA `0x02217550`), RAGE calls `GetUserDefaultLocaleName`
//!   (`IAT 0x06793a90`) -> `LocaleNameToLCID` (`IAT 0x06793a98`), caching the OS language JOAAT hash
//!   in `[0x071b8c74]` (with in-game override in `[0x071b8c70]` via `0x02217630`, fallback `en` =
//!   `0x08659ed8` in `0x0195fac0`).
//! - RAGE's Scaleform font loader (`0x05a7e7b0`) calls `0x05a7e800(lang_hash)` -> `0x05a7ea10` to
//!   resolve the `gfxfontlib_%s` archive in `data.rpf:510`:
//!   * `e2` `gfxfontlib_efigs` (EN/FR/DE/IT/ES/ES-MX/PT-BR/RU/PL): **0 CJK glyphs**, 95/95 ASCII.
//!   * `e3` `gfxfontlib_chinese_traditional` (zh-TW/zh-HK): TC subset (missing ~50% of SC Hanzi), 95/95 ASCII.
//!   * `e0`/`e1` `gfxfontlib_jefigs`/`japanese` (ja-JP): JIS Kanji subset (missing ~50% of SC Hanzi), 95/95 ASCII.
//!   * `e5` `gfxfontlib_korean` (ko-KR): **0 CJK glyphs**, 95/95 ASCII.
//!   * `e4` `gfxfontlib_chinese_simplified` (zh-CN/zh-SG): **5,918 SC glyphs** (`noto_sans_sc_*`), 95/95 ASCII.
//! - Scaleform NEVER queries Windows system fonts for `CText` labels; injecting Simplified Chinese
//!   into any non-SC `gfxfontlib` inevitably renders missing-glyph blocks (tofu).
//!
//! Architecture (`AGENTS.md §2` pure Windows/RAGE native platform service — zero bridge/hooks):
//! - Queries RAGE's live active language & loaded Scaleform font library suffix (`0x05a7e800`),
//!   with safe fallback to Win32 `GetUserDefaultLocaleName` before `language_sheets.zmt` loads.
//! - Enforces a strict **Scaleform Glyph-Safety Gate**: Simplified Chinese `CText` strings are ONLY
//!   emitted when RAGE has loaded `gfxfontlib_chinese_simplified`; all other 12 GTA VI languages
//!   receive pure ASCII English strings guaranteed 100% present across all 6 `data.rpf:510` libraries.
//! - Supports optional `GTA6_UI_LANG=auto|en|zh` override (for English UI testing on Chinese Windows
//!   or explicit user preference, while still honoring the Scaleform Glyph-Safety Gate).
//! - Exports `gta6_pc_ui_active_lang`, `gta6_pc_ui_overlay_lang`, and `gta6_pc_ui_set_hud_cjk_font_ok`
//!   for `doomsday_native.dll` (`present.rs`, `keybind_hud.rs`, `safety.rs`) single source of truth.

use std::ffi::{CStr, c_char, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::pc_log;

// ============================================================================
// Verified RVAs in game_scarlett_master.exe v1.0.2.1
// ============================================================================

/// `s_OverrideLanguageHash` (u32, written by `0x02217630` on in-game language change).
const RVA_LANG_OVERRIDE_HASH: usize = 0x071b_8c70;
/// `s_SystemLanguageHash` (u32, cached by `0x02217520` from `GetUserDefaultLocaleName`).
const RVA_LANG_SYSTEM_HASH: usize = 0x071b_8c74;
/// `s_LangMgrPtr` (`*const c_void`, non-null once `platform:/data/language_sheets.zmt` initializes).
const RVA_LANG_MGR_PTR: usize = 0x0744_64c0;
/// `s_LangTableCap` (u32, non-zero once language hash table at `0x07453e08` is populated;
/// guards against `0x00f1f37b` `int3` if queried before table load).
const RVA_LANG_TABLE_CAP: usize = 0x0745_3e00;
/// `GetFontLibSuffix(lang_hash: u32) -> *const c_char` (`"chinese_simplified"`, `"efigs"`, etc.).
const RVA_GET_FONTLIB_SUFFIX: usize = 0x05a7_e800;
/// `joaat("en")` fallback used in `0x0195fac0`.
const LANG_HASH_EN: u32 = 0x0865_9ed8;
/// Minimum PE `SizeOfImage` verifying the host module is `game_scarlett_master.exe` (`0x0b06d000`)
/// and never a test harness binary.
const MIN_GTA6_IMAGE_SIZE: usize = 0x0800_0000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetUserDefaultLocaleName(lp_locale_name: *mut u16, cch_locale_name: i32) -> i32;
}

/// Active display language for our PC-injected native UI & overlays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum UiLang {
    /// Pure printable ASCII English — 100% glyph-covered in all 6 `data.rpf:510` Scaleform font
    /// libraries (`efigs`, `chinese_simplified`, `chinese_traditional`, `japanese`, `jefigs`,
    /// `korean`) as well as Win32 `Segoe UI` / `Arial`.
    En = 0,
    /// Simplified Chinese — ONLY emitted to Scaleform when `gfxfontlib_chinese_simplified`
    /// (`data.rpf:510:e4`, `noto_sans_sc_regular/bold`) is loaded, and to Keybind HUD when a
    /// verified CJK font (private bundled TTF or installed Windows CJK font) is present.
    ZhHans = 1,
}

impl UiLang {
    #[inline]
    pub fn is_zh(self) -> bool {
        self == Self::ZhHans
    }

    #[inline]
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Optional env override parsed once from `GTA6_UI_LANG` (`auto` | `en` | `zh` | `zh-cn`).
fn env_lang_override() -> Option<UiLang> {
    static OVR: OnceLock<Option<UiLang>> = OnceLock::new();
    *OVR.get_or_init(|| {
        let raw = std::env::var("GTA6_UI_LANG").ok()?;
        parse_lang_override_tag(&raw)
    })
}

/// Pure parser for `GTA6_UI_LANG` override values.
pub fn parse_lang_override_tag(raw: &str) -> Option<UiLang> {
    let t = raw.trim().to_ascii_lowercase();
    match t.as_str() {
        "" | "auto" | "system" => None,
        "en" | "en-us" | "en-gb" | "english" | "latin" => Some(UiLang::En),
        "zh" | "zh-cn" | "zh-sg" | "zh-hans" | "zh-hans-cn" | "sc" | "chs" | "chinese" => {
            Some(UiLang::ZhHans)
        }
        // Any explicit non-SC language tag (including zh-tw / ja / ko / de / fr / ...) -> English.
        _ => Some(UiLang::En),
    }
}

/// Pure BCP-47 locale classifier matching RAGE's Simplified Chinese font-library selection.
///
/// Only Simplified Chinese locales (`zh-CN`, `zh-SG`, `zh-Hans*`) load
/// `gfxfontlib_chinese_simplified` (`data.rpf:510:e4`). Traditional Chinese (`zh-TW`, `zh-HK`,
/// `zh-MO`, `zh-Hant*`) loads `gfxfontlib_chinese_traditional` (`e3`), which lacks ~50% of
/// Simplified Chinese characters, so it returns `false` (safe English fallback).
pub fn is_zh_hans_locale_tag(tag: &str) -> bool {
    let norm = tag.trim().to_ascii_lowercase().replace('_', "-");
    if norm == "zh" || norm == "zh-cn" || norm == "zh-sg" || norm == "zh-hans" {
        return true;
    }
    if norm.starts_with("zh-hans-") || norm.starts_with("zh-cn-") || norm.starts_with("zh-sg-") {
        return true;
    }
    false
}

/// Pure classifier for RAGE Scaleform `gfxfontlib_%s` suffix returned by `0x05a7e800`.
pub fn is_sc_font_lib_suffix(suffix: &str) -> bool {
    suffix.trim().eq_ignore_ascii_case("chinese_simplified")
}

/// Pure deterministic resolver for Scaleform `CText` language with **Glyph-Safety Gate**.
///
/// Invariant: if RAGE's active Scaleform font library suffix is known and is NOT
/// `"chinese_simplified"` (e.g. `"efigs"`, `"chinese_traditional"`, `"japanese"`, `"korean"`),
/// Simplified Chinese is NEVER returned — even if `env_override == Some(UiLang::ZhHans)` —
/// because those font libraries lack Simplified Chinese glyphs and would render tofu blocks.
pub fn resolve_scaleform_lang(
    env_override: Option<UiLang>,
    rage_font_lib_suffix: Option<&str>,
    os_locale_tag: Option<&str>,
) -> UiLang {
    let sc_font_loaded = match rage_font_lib_suffix {
        Some(suf) => is_sc_font_lib_suffix(suf),
        None => os_locale_tag.is_some_and(is_zh_hans_locale_tag),
    };
    match env_override {
        Some(UiLang::En) => UiLang::En,
        Some(UiLang::ZhHans) => {
            if sc_font_loaded {
                UiLang::ZhHans
            } else {
                // Safety gate: never feed SC CJK codepoints into EFIGS / TC / JP / KR Scaleform fonts.
                UiLang::En
            }
        }
        None => {
            if sc_font_loaded {
                UiLang::ZhHans
            } else {
                UiLang::En
            }
        }
    }
}

/// Pure deterministic resolver for self-drawn native overlays (Keybind Guide HUD & window title).
///
/// Unlike Scaleform, Keybind HUD can render CJK via bundled/system fonts as long as
/// `hud_cjk_font_available` is true; if Windows lacks every CJK font and no bundled TTF is
/// loaded, this forces `UiLang::En` so the HUD never renders tofu blocks either.
pub fn resolve_overlay_lang(
    env_override: Option<UiLang>,
    rage_font_lib_suffix: Option<&str>,
    os_locale_tag: Option<&str>,
    hud_cjk_font_available: bool,
) -> UiLang {
    if !hud_cjk_font_available {
        return UiLang::En;
    }
    match env_override {
        Some(lang) => lang,
        None => resolve_scaleform_lang(None, rage_font_lib_suffix, os_locale_tag),
    }
}

/// Queries Win32 `GetUserDefaultLocaleName` (matching `game_scarlett_master.exe` `0x0221757e`).
pub fn query_os_user_locale() -> Option<String> {
    let mut buf = [0u16; 85]; // LOCALE_NAME_MAX_LENGTH
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 1 {
        return None;
    }
    let slice = &buf[..(len as usize - 1)];
    Some(String::from_utf16_lossy(slice))
}

/// Returns `exe_base` ONLY if the host module is actually `game_scarlett_master.exe`
/// (`SizeOfImage >= MIN_GTA6_IMAGE_SIZE`); returns `0` in unit tests and standalone tools.
fn verified_gta6_exe_base() -> usize {
    static BASE: OnceLock<usize> = OnceLock::new();
    *BASE.get_or_init(|| unsafe {
        let h = GetModuleHandleW(std::ptr::null()) as usize;
        if h == 0 {
            return 0;
        }
        let base = h as *const u8;
        // Verify DOS header ("MZ") and PE header ("PE\0\0") + OptionalHeader.SizeOfImage.
        if *(base as *const u16) != 0x5A4D {
            return 0;
        }
        let pe_off = *(base.add(0x3C) as *const u32) as usize;
        if pe_off == 0 || pe_off > 0x4000 {
            return 0;
        }
        if *(base.add(pe_off) as *const u32) != 0x0000_4550 {
            return 0;
        }
        let opt_magic = *(base.add(pe_off + 24) as *const u16);
        if opt_magic != 0x020B {
            // PE32+ (x64) required
            return 0;
        }
        let size_of_image = *(base.add(pe_off + 24 + 56) as *const u32) as usize;
        if size_of_image < MIN_GTA6_IMAGE_SIZE {
            return 0;
        }
        h
    })
}

/// Queries RAGE's live loaded Scaleform `gfxfontlib_%s` suffix (`"chinese_simplified"`, `"efigs"`,
/// `"chinese_traditional"`, `"japanese"`, `"korean"`, etc.) if `language_sheets.zmt` is loaded.
fn query_rage_font_lib_suffix() -> Option<&'static str> {
    let base = verified_gta6_exe_base();
    if base == 0 {
        return None;
    }
    unsafe {
        let mgr_ptr = *(base.wrapping_add(RVA_LANG_MGR_PTR) as *const *const c_void);
        let tbl_cap = *(base.wrapping_add(RVA_LANG_TABLE_CAP) as *const u32);
        if mgr_ptr.is_null() || tbl_cap == 0 {
            return None;
        }
        let ovr_hash = *(base.wrapping_add(RVA_LANG_OVERRIDE_HASH) as *const u32);
        let sys_hash = *(base.wrapping_add(RVA_LANG_SYSTEM_HASH) as *const u32);
        let lang_hash = if ovr_hash != 0 {
            ovr_hash
        } else if sys_hash != 0 {
            sys_hash
        } else {
            LANG_HASH_EN
        };
        type FnGetFontLib = unsafe extern "C" fn(u32) -> *const c_char;
        let get_font_lib: FnGetFontLib = std::mem::transmute(base + RVA_GET_FONTLIB_SUFFIX);
        let ptr = get_font_lib(lang_hash);
        if ptr.is_null() {
            return Some("efigs");
        }
        match CStr::from_ptr(ptr).to_str() {
            Ok(s) if !s.is_empty() => Some(s),
            _ => Some("efigs"),
        }
    }
}

/// Reported by `doomsday_native.dll::keybind_hud` after `GetGlyphIndicesW` verifies CJK font
/// coverage (1 = verified CJK font available, 0 = no CJK font on this Windows machine).
static HUD_CJK_FONT_OK: AtomicBool = AtomicBool::new(true);

/// One-shot diagnostic log latch for initial language/font detection.
static LOGGED_INIT: AtomicBool = AtomicBool::new(false);
static LOGGED_GATE_DOWNGRADE: AtomicBool = AtomicBool::new(false);

/// Unit-test language override (0 = none, 1 = force En, 2 = force ZhHans).
#[cfg(test)]
static TEST_LANG_OVR: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
pub fn set_test_lang_override(lang: Option<UiLang>) {
    let v = match lang {
        None => 0,
        Some(UiLang::En) => 1,
        Some(UiLang::ZhHans) => 2,
    };
    TEST_LANG_OVR.store(v, Ordering::SeqCst);
}

#[cfg(test)]
pub fn with_test_lang<R>(lang: UiLang, f: impl FnOnce() -> R) -> R {
    use parking_lot::Mutex;
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _g = LOCK.get_or_init(|| Mutex::new(())).lock();
    set_test_lang_override(Some(lang));
    let out = f();
    set_test_lang_override(None);
    out
}

fn cached_os_locale() -> Option<&'static str> {
    static OS_LOC: OnceLock<Option<String>> = OnceLock::new();
    OS_LOC.get_or_init(query_os_user_locale).as_deref()
}

/// Returns the live UI language for RAGE Scaleform `CText` strings (Settings, Mods, Monitor names).
/// Guaranteed to NEVER return `UiLang::ZhHans` when RAGE loaded a non-SC Scaleform font library.
pub fn active_ui_lang() -> UiLang {
    #[cfg(test)]
    {
        match TEST_LANG_OVR.load(Ordering::SeqCst) {
            1 => return UiLang::En,
            2 => return UiLang::ZhHans,
            _ => {}
        }
    }
    let env_ovr = env_lang_override();
    let rage_suf = query_rage_font_lib_suffix();
    let os_loc = cached_os_locale();
    let lang = resolve_scaleform_lang(env_ovr, rage_suf, os_loc);

    if env_ovr == Some(UiLang::ZhHans)
        && lang == UiLang::En
        && !LOGGED_GATE_DOWNGRADE.swap(true, Ordering::AcqRel)
    {
        pc_log!(
            "[UI_I18N] GTA6_UI_LANG=zh requested, but RAGE active Scaleform font library is {:?} (os_locale={:?}) which lacks Simplified Chinese glyphs -> enforcing English for Scaleform CText to prevent tofu blocks",
            rage_suf.unwrap_or("unknown"),
            os_loc.unwrap_or("unknown")
        );
    }
    if rage_suf.is_some() && !LOGGED_INIT.swap(true, Ordering::AcqRel) {
        pc_log!(
            "[UI_I18N] Scaleform language resolved: ui_lang={:?} rage_font_lib={:?} os_locale={:?} env_override={:?}",
            lang,
            rage_suf.unwrap_or("uninitialized"),
            os_loc.unwrap_or("unknown"),
            env_ovr
        );
    }
    lang
}

/// Returns the live language for self-drawn native overlays (Keybind Guide HUD & window title).
pub fn active_overlay_lang() -> UiLang {
    #[cfg(test)]
    {
        match TEST_LANG_OVR.load(Ordering::SeqCst) {
            1 => return UiLang::En,
            2 => return UiLang::ZhHans,
            _ => {}
        }
    }
    let env_ovr = env_lang_override();
    let rage_suf = query_rage_font_lib_suffix();
    let os_loc = cached_os_locale();
    let cjk_ok = HUD_CJK_FONT_OK.load(Ordering::Acquire);
    resolve_overlay_lang(env_ovr, rage_suf, os_loc, cjk_ok)
}

/// Convenience selector for static bilingual strings (Scaleform `CText`).
#[inline]
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if active_ui_lang().is_zh() { zh } else { en }
}

/// Convenience selector given an explicit `UiLang`.
#[inline]
pub fn tr_lang(lang: UiLang, zh: &'static str, en: &'static str) -> &'static str {
    if lang.is_zh() { zh } else { en }
}

/// Re-localizes a DXGI monitor label (`"显示器 1 (2560x1440)"` / `"主显示器 (2560x1440)"` /
/// `"Display 1 (2560x1440)"` / `"Primary Display (2560x1440)"`) to match `lang`, ensuring
/// zero CJK leakage into EFIGS Scaleform even if DXGI enumerated outputs before a language flip.
pub fn localize_monitor_name(raw: &str, idx: u32, lang: UiLang) -> String {
    let trimmed = raw.split(" DISPLAY").next().unwrap_or(raw).trim();
    if lang.is_zh() {
        if let Some(rest) = trimmed.strip_prefix("Primary Display") {
            return format!("主显示器{rest}");
        }
        if let Some(rest) = trimmed.strip_prefix("Display ") {
            return format!("显示器 {rest}");
        }
        if trimmed.is_empty() {
            return format!("显示器 {}", idx + 1);
        }
        trimmed.to_string()
    } else {
        if let Some(rest) = trimmed.strip_prefix("主显示器") {
            return format!("Primary Display{rest}");
        }
        if let Some(rest) = trimmed.strip_prefix("显示器 ") {
            return format!("Display {rest}");
        }
        if let Some(rest) = trimmed.strip_prefix("显示器") {
            return format!("Display {}", rest.trim());
        }
        if trimmed.is_empty() {
            return format!("Display {}", idx + 1);
        }
        // Strip any stray non-ASCII from unexpected OEM EDID/OS strings in EFIGS mode.
        let ascii: String = trimmed
            .chars()
            .filter(|c| c.is_ascii() && !c.is_ascii_control())
            .collect();
        let ascii = ascii.trim();
        if ascii.is_empty() {
            format!("Display {}", idx + 1)
        } else {
            ascii.to_string()
        }
    }
}

// ============================================================================
// Exported C-ABI Entry Points for `doomsday_native.dll` (`gta6_platform.def`)
// ============================================================================

/// Returns `1` if Scaleform UI is currently Simplified Chinese, `0` for English.
#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_ui_active_lang() -> u8 {
    active_ui_lang().as_u8()
}

/// Returns `1` if self-drawn native overlays (Keybind HUD / window title) should use
/// Simplified Chinese, `0` for English.
#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_ui_overlay_lang() -> u8 {
    active_overlay_lang().as_u8()
}

/// Called by `doomsday_native.dll::keybind_hud` once `GdiTextEngine` probes font glyph coverage.
/// Passing `0` (no CJK font installed and no bundled TTF loaded) guarantees Keybind HUD switches
/// cleanly to English instead of ever drawing tofu boxes.
#[unsafe(no_mangle)]
pub extern "system" fn gta6_pc_ui_set_hud_cjk_font_ok(ok: u8) {
    let prev = HUD_CJK_FONT_OK.swap(ok != 0, Ordering::AcqRel);
    if prev != (ok != 0) {
        crate::pc_keybind_hud::bump_hud_language_generation();
        pc_log!(
            "[UI_I18N] HUD CJK font availability updated: ok={} (fallback={})",
            ok != 0,
            if ok != 0 { "allow_zh" } else { "force_en_zero_tofu" }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bcp47_zh_hans_locale_classification() {
        // Simplified Chinese -> true
        for tag in ["zh-CN", "zh_CN", "ZH-cn", "zh-SG", "zh-Hans", "zh-Hans-CN", "zh-Hans-SG", "zh"] {
            assert!(is_zh_hans_locale_tag(tag), "expected SC for {tag}");
        }
        // Non-SC (including Traditional Chinese zh-TW/HK/MO which uses TC font missing ~50% SC!) -> false
        for tag in [
            "en-US", "en-GB", "en-001", "de-DE", "fr-FR", "es-ES", "es-MX", "pt-BR",
            "it-IT", "ru-RU", "pl-PL", "ja-JP", "ko-KR", "zh-TW", "zh-HK", "zh-MO",
            "zh-Hant", "zh-Hant-TW", "zh-Hant-HK", "", "C",
        ] {
            assert!(!is_zh_hans_locale_tag(tag), "expected non-SC (EN) for {tag}");
        }
    }

    #[test]
    fn test_scaleform_font_lib_safety_gate() {
        // English Windows (efigs) -> always En, even if GTA6_UI_LANG=zh is set!
        assert_eq!(resolve_scaleform_lang(None, Some("efigs"), Some("en-US")), UiLang::En);
        assert_eq!(resolve_scaleform_lang(Some(UiLang::ZhHans), Some("efigs"), Some("en-US")), UiLang::En);
        // Traditional Chinese / Japanese / Korean Scaleform fonts -> always En (prevents SC tofu!)
        for suf in ["chinese_traditional", "japanese", "jefigs", "korean", ""] {
            assert_eq!(resolve_scaleform_lang(None, Some(suf), Some("zh-TW")), UiLang::En, "suffix={suf}");
            assert_eq!(resolve_scaleform_lang(Some(UiLang::ZhHans), Some(suf), Some("zh-CN")), UiLang::En, "suffix={suf}");
        }
        // Simplified Chinese Scaleform font -> ZhHans by default, En when forced via GTA6_UI_LANG=en
        assert_eq!(resolve_scaleform_lang(None, Some("chinese_simplified"), Some("zh-CN")), UiLang::ZhHans);
        assert_eq!(resolve_scaleform_lang(Some(UiLang::En), Some("chinese_simplified"), Some("zh-CN")), UiLang::En);
        assert_eq!(resolve_scaleform_lang(Some(UiLang::ZhHans), Some("chinese_simplified"), Some("en-US")), UiLang::ZhHans);
        // Pre-init fallback (before language_sheets.zmt loads) uses OS locale
        assert_eq!(resolve_scaleform_lang(None, None, Some("en-US")), UiLang::En);
        assert_eq!(resolve_scaleform_lang(None, None, Some("zh-CN")), UiLang::ZhHans);
        assert_eq!(resolve_scaleform_lang(None, None, Some("zh-TW")), UiLang::En);
    }

    #[test]
    fn test_overlay_lang_zero_tofu_font_guard() {
        // When CJK font is available, overlay follows RAGE or explicit override
        assert_eq!(resolve_overlay_lang(None, Some("chinese_simplified"), Some("zh-CN"), true), UiLang::ZhHans);
        assert_eq!(resolve_overlay_lang(None, Some("efigs"), Some("en-US"), true), UiLang::En);
        assert_eq!(resolve_overlay_lang(Some(UiLang::ZhHans), Some("efigs"), Some("en-US"), true), UiLang::ZhHans);
        // When NO CJK font is available on Windows (no msyh.ttc, no bundled TTF), ALWAYS En!
        assert_eq!(resolve_overlay_lang(None, Some("chinese_simplified"), Some("zh-CN"), false), UiLang::En);
        assert_eq!(resolve_overlay_lang(Some(UiLang::ZhHans), Some("chinese_simplified"), Some("zh-CN"), false), UiLang::En);
    }

    #[test]
    fn test_parse_lang_override_tags() {
        assert_eq!(parse_lang_override_tag("auto"), None);
        assert_eq!(parse_lang_override_tag(""), None);
        assert_eq!(parse_lang_override_tag("en"), Some(UiLang::En));
        assert_eq!(parse_lang_override_tag("EN-US"), Some(UiLang::En));
        assert_eq!(parse_lang_override_tag("zh"), Some(UiLang::ZhHans));
        assert_eq!(parse_lang_override_tag("zh-CN"), Some(UiLang::ZhHans));
        assert_eq!(parse_lang_override_tag("zh-TW"), Some(UiLang::En));
        assert_eq!(parse_lang_override_tag("fr-FR"), Some(UiLang::En));
    }

    #[test]
    fn test_localize_monitor_name_bilingual_and_ascii_safe() {
        assert_eq!(
            localize_monitor_name("显示器 1 (2560x1440) DISPLAY1", 0, UiLang::En),
            "Display 1 (2560x1440)"
        );
        assert_eq!(
            localize_monitor_name("主显示器 (2560x1440)", 0, UiLang::En),
            "Primary Display (2560x1440)"
        );
        assert_eq!(
            localize_monitor_name("Display 1 (2560x1440) DISPLAY1", 0, UiLang::ZhHans),
            "显示器 1 (2560x1440)"
        );
        assert_eq!(
            localize_monitor_name("Primary Display (2560x1440)", 0, UiLang::ZhHans),
            "主显示器 (2560x1440)"
        );
    }
}
