//! PUBG-style contextual right-side Keybind Guide HUD (Pure Native Windows / D3D12 Renderer).
//!
//! Visual design modeled directly on PUBG PC's built-in On-Screen Key Guide (`屏幕按键指南`):
//! - **Completely frameless & transparent**: ZERO outer card box, ZERO window border, ZERO header
//!   bar, ZERO colored accent strip — every row floats directly over the 3D world.
//! - **Left-aligned column on the right edge**: compact matte dark keycap(s) (`~72%` charcoal
//!   with crisp `1px` light-gray hairline outline, 2.5px corners) on the left, followed immediately
//!   by crisp off-white action text with subtle dark halo/drop-shade for legibility over bright sky.
//! - Authentic PUBG iconography: separate `[W][A][S][D]` square keycaps, vector hollow upward
//!   Shift arrow (`⇧`), vector Spacebar bracket (`␣`), monochrome white-outlined mouse silhouettes
//!   with crisp white lit buttons, and a subtle muted `[F1] 隐藏提示` bottom row.
//!
//! Architecture (`AGENTS.md §2` pure Windows/D3D12 native renderer — zero Xbox bridge/translation):
//! - Polls `snap_platform.dll!gta6_pc_kbm_get_hud_snapshot` once per Present frame.
//!   Steady-state fast path is 2 atomics + 0 allocations + 0 CPU rasterization + 0 texture uploads.
//! - Re-rasterizes the premultiplied `RGBA8` texture ONLY when `(generation, width, height)`
//!   changes, compositing via a single `DrawInstanced(3, 1, 0, 0)` reusing `VS_UI_COMPOSITE` +
//!   `PS_UI_COMPOSITE` (~0.005 ms GPU cost, 0 VB).

use parking_lot::Mutex;
use std::ffi::c_void;
use std::sync::OnceLock;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::Foundation::SIZE;
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, ExtTextOutW,
    GdiFlush, GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HFONT, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

use crate::{device, mem_support, present, safety};

// =============================================================================
// 1. C-ABI Snapshot Mirror (exact binary match with `pc_keybind_hud.rs`)
// =============================================================================

pub const KEYBIND_HUD_ABI_VER: u32 = 1;
pub const KEYBIND_HUD_MAX_ROWS: usize = 14;
pub const VK_F1: u32 = 0x70;

const KEY_KIND_NONE: u8 = 0;
#[allow(dead_code)]
const KEY_KIND_KEY: u8 = 1;
const KEY_KIND_MOUSE_LMB: u8 = 2;
const KEY_KIND_MOUSE_RMB: u8 = 3;
const KEY_KIND_MOUSE_MMB: u8 = 4;
const KEY_KIND_MOUSE_WHEEL: u8 = 5;
const KEY_KIND_MOUSE_X1: u8 = 6;
const KEY_KIND_MOUSE_X2: u8 = 7;
const KEY_KIND_ARROW_UP: u8 = 8;
const KEY_KIND_ARROW_DOWN: u8 = 9;
const KEY_KIND_ARROW_LEFT: u8 = 10;
const KEY_KIND_ARROW_RIGHT: u8 = 11;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PcKeybindHudRowC {
    pub label_utf8: [u8; 48],
    pub key1_utf8: [u8; 16],
    pub key2_utf8: [u8; 16],
    pub key1_kind: u8,
    pub key2_kind: u8,
    pub _pad: [u8; 2],
}

impl Default for PcKeybindHudRowC {
    fn default() -> Self {
        Self {
            label_utf8: [0; 48],
            key1_utf8: [0; 16],
            key2_utf8: [0; 16],
            key1_kind: KEY_KIND_NONE,
            key2_kind: KEY_KIND_NONE,
            _pad: [0; 2],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PcKeybindHudSnapshotC {
    pub abi_version: u32,
    pub visible: u8,
    pub mode: u8,
    pub row_count: u8,
    pub _pad: u8,
    pub generation: u64,
    pub header_utf8: [u8; 48],
    pub rows: [PcKeybindHudRowC; KEYBIND_HUD_MAX_ROWS],
}

impl Default for PcKeybindHudSnapshotC {
    fn default() -> Self {
        Self {
            abi_version: KEYBIND_HUD_ABI_VER,
            visible: 0,
            mode: 0,
            row_count: 0,
            _pad: 0,
            generation: 0,
            header_utf8: [0; 48],
            rows: [PcKeybindHudRowC::default(); KEYBIND_HUD_MAX_ROWS],
        }
    }
}

fn cstr_utf8(buf: &[u8]) -> &str {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).unwrap_or("")
}

// =============================================================================
// 2. Lazy FFI Resolution to `snap_platform.dll` & Frame Polling Cache
// =============================================================================

type FnGetHudSnapshot = unsafe extern "system" fn(*mut PcKeybindHudSnapshotC, u64) -> u32;
type FnToggleHud = unsafe extern "system" fn() -> u8;

fn resolve_get_snapshot_fn() -> Option<FnGetHudSnapshot> {
    static FN: OnceLock<Option<FnGetHudSnapshot>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_kbm_get_hud_snapshot\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnGetHudSnapshot>(p))
    })
}

fn resolve_toggle_fn() -> Option<FnToggleHud> {
    static FN: OnceLock<Option<FnToggleHud>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let h = GetModuleHandleA(b"snap_platform.dll\0".as_ptr());
        if h.is_null() {
            return None;
        }
        GetProcAddress(h, b"gta6_pc_kbm_toggle_keybind_hud\0".as_ptr())
            .map(|p| std::mem::transmute::<_, FnToggleHud>(p))
    })
}

struct CachedHudSnapshot {
    last_gen: u64,
    visible: bool,
    snap: PcKeybindHudSnapshotC,
}

impl Default for CachedHudSnapshot {
    fn default() -> Self {
        Self {
            last_gen: 0,
            visible: false,
            snap: PcKeybindHudSnapshotC::default(),
        }
    }
}

static HUD_CACHE: OnceLock<Mutex<CachedHudSnapshot>> = OnceLock::new();

fn hud_cache() -> &'static Mutex<CachedHudSnapshot> {
    HUD_CACHE.get_or_init(|| Mutex::new(CachedHudSnapshot::default()))
}

#[inline]
pub fn hotkey_vk() -> u32 {
    VK_F1
}

/// Handles `F1` toggle from `WndProc` (`WM_KEYDOWN`).
/// Returns `true` if handled (swallow `VK_F1`), or `false` if Settings keybind capture is active.
pub fn toggle_from_hotkey() -> bool {
    let Some(f) = resolve_toggle_fn() else {
        return false;
    };
    let ret = unsafe { f() };
    if ret == 0xFF {
        return false;
    }
    let mut cache = hud_cache().lock();
    if ret == 0 {
        cache.visible = false;
    } else {
        cache.last_gen = 0;
    }
    true
}

/// Polls `snap_platform.dll` once per Present frame and updates the cached snapshot iff its
/// generation changed. Returns `true` iff the Keybind Guide HUD should be drawn this frame.
pub fn poll_visible() -> bool {
    let Some(f) = resolve_get_snapshot_fn() else {
        return false;
    };
    let mut cache = hud_cache().lock();
    let mut next_snap = PcKeybindHudSnapshotC::default();
    let res = unsafe { f(&mut next_snap, cache.last_gen) };
    match res {
        0 => {
            cache.visible = false;
            false
        }
        1 => {
            cache.visible = cache.snap.visible != 0 && cache.snap.row_count > 0;
            cache.visible
        }
        2 => {
            if next_snap.abi_version == KEYBIND_HUD_ABI_VER {
                cache.last_gen = next_snap.generation;
                cache.snap = next_snap;
                cache.visible = next_snap.visible != 0 && next_snap.row_count > 0;
            } else {
                cache.visible = false;
            }
            cache.visible
        }
        _ => false,
    }
}

// =============================================================================
// 3. Premultiplied RGBA8 Canvas + Analytic SDF Primitives + GDI Text Engine
// =============================================================================

#[derive(Clone, Copy)]
struct Rgba {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

impl Rgba {
    const fn new(r: u8, g: u8, b: u8, a: f32) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a,
        }
    }

    #[inline]
    const fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }
}

struct PremulCanvas {
    w: u32,
    h: u32,
    /// Premultiplied `RGBA8` (`[r*a, g*a, b*a, a]`).
    px: Vec<u8>,
}

impl PremulCanvas {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            px: vec![0u8; (w as usize) * (h as usize) * 4],
        }
    }

    #[inline]
    fn blend_px(&mut self, x: i32, y: i32, col: Rgba, cov: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let sa = (col.a * cov).clamp(0.0, 1.0);
        if sa <= 1e-4 {
            return;
        }
        let idx = ((y as usize) * (self.w as usize) + (x as usize)) * 4;
        let inv = 1.0 - sa;
        let dr = self.px[idx] as f32 / 255.0;
        let dg = self.px[idx + 1] as f32 / 255.0;
        let db = self.px[idx + 2] as f32 / 255.0;
        let da = self.px[idx + 3] as f32 / 255.0;

        let out_r = (col.r * sa + dr * inv).clamp(0.0, 1.0);
        let out_g = (col.g * sa + dg * inv).clamp(0.0, 1.0);
        let out_b = (col.b * sa + db * inv).clamp(0.0, 1.0);
        let out_a = (sa + da * inv).clamp(0.0, 1.0);

        self.px[idx] = (out_r * 255.0 + 0.5) as u8;
        self.px[idx + 1] = (out_g * 255.0 + 0.5) as u8;
        self.px[idx + 2] = (out_b * 255.0 + 0.5) as u8;
        self.px[idx + 3] = (out_a * 255.0 + 0.5) as u8;
    }

    fn fill_rounded_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, col: Rgba) {
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = (0.5 * (x1 - x0)).max(0.5);
        let hy = (0.5 * (y1 - y0)).max(0.5);
        let r = r.min(hx).min(hy).max(0.0);
        let ix0 = (x0.floor() as i32 - 1).max(0);
        let iy0 = (y0.floor() as i32 - 1).max(0);
        let ix1 = (x1.ceil() as i32 + 1).min(self.w as i32);
        let iy1 = (y1.ceil() as i32 + 1).min(self.h as i32);
        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                let d = sd_rounded_box(px - cx, py - cy, hx, hy, r);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, cov);
                }
            }
        }
    }

    fn stroke_rounded_rect(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        r: f32,
        thickness: f32,
        col: Rgba,
    ) {
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = (0.5 * (x1 - x0)).max(0.5);
        let hy = (0.5 * (y1 - y0)).max(0.5);
        let r = r.min(hx).min(hy).max(0.0);
        let half_t = thickness * 0.5;
        let pad = thickness.ceil() as i32 + 2;
        let ix0 = (x0.floor() as i32 - pad).max(0);
        let iy0 = (y0.floor() as i32 - pad).max(0);
        let ix1 = (x1.ceil() as i32 + pad).min(self.w as i32);
        let iy1 = (y1.ceil() as i32 + pad).min(self.h as i32);
        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                let d = sd_rounded_box(px - cx, py - cy, hx, hy, r);
                let ring_d = (d + half_t).abs() - half_t;
                let cov = (0.5 - ring_d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, cov);
                }
            }
        }
    }

    fn stroke_segment(&mut self, a: (f32, f32), b: (f32, f32), thickness: f32, col: Rgba) {
        let half_t = thickness * 0.5;
        let pad = thickness.ceil() as i32 + 2;
        let ix0 = (a.0.min(b.0).floor() as i32 - pad).max(0);
        let iy0 = (a.1.min(b.1).floor() as i32 - pad).max(0);
        let ix1 = (a.0.max(b.0).ceil() as i32 + pad).min(self.w as i32);
        let iy1 = (a.1.max(b.1).ceil() as i32 + pad).min(self.h as i32);
        let ba = (b.0 - a.0, b.1 - a.1);
        let ba_len2 = (ba.0 * ba.0 + ba.1 * ba.1).max(1e-6);
        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                let pa = (px - a.0, py - a.1);
                let h = ((pa.0 * ba.0 + pa.1 * ba.1) / ba_len2).clamp(0.0, 1.0);
                let d = (pa.0 - ba.0 * h).hypot(pa.1 - ba.1 * h) - half_t;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, cov);
                }
            }
        }
    }

    fn fill_triangle(&mut self, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), col: Rgba) {
        let min_x = p0.0.min(p1.0).min(p2.0);
        let max_x = p0.0.max(p1.0).max(p2.0);
        let min_y = p0.1.min(p1.1).min(p2.1);
        let max_y = p0.1.max(p1.1).max(p2.1);
        let ix0 = (min_x.floor() as i32 - 1).max(0);
        let iy0 = (min_y.floor() as i32 - 1).max(0);
        let ix1 = (max_x.ceil() as i32 + 1).min(self.w as i32);
        let iy1 = (max_y.ceil() as i32 + 1).min(self.h as i32);
        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                let d = sd_triangle((px, py), p0, p1, p2);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, cov);
                }
            }
        }
    }
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline]
fn sd_triangle(p: (f32, f32), p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) -> f32 {
    let e0 = (p1.0 - p0.0, p1.1 - p0.1);
    let e1 = (p2.0 - p1.0, p2.1 - p1.1);
    let e2 = (p0.0 - p2.0, p0.1 - p2.1);

    let v0 = (p.0 - p0.0, p.1 - p0.1);
    let v1 = (p.0 - p1.0, p.1 - p1.1);
    let v2 = (p.0 - p2.0, p.1 - p2.1);

    let pq = |v: (f32, f32), e: (f32, f32)| -> (f32, f32) {
        let denom = (e.0 * e.0 + e.1 * e.1).max(1e-6);
        let t = ((v.0 * e.0 + v.1 * e.1) / denom).clamp(0.0, 1.0);
        (v.0 - e.0 * t, v.1 - e.1 * t)
    };
    let pq0 = pq(v0, e0);
    let pq1 = pq(v1, e1);
    let pq2 = pq(v2, e2);

    let s = (e0.0 * e2.1 - e0.1 * e2.0).signum();
    let d0 = (pq0.0 * pq0.0 + pq0.1 * pq0.1, s * (v0.0 * e0.1 - v0.1 * e0.0));
    let d1 = (pq1.0 * pq1.0 + pq1.1 * pq1.1, s * (v1.0 * e1.1 - v1.1 * e1.0));
    let d2 = (pq2.0 * pq2.0 + pq2.1 * pq2.1, s * (v2.0 * e2.1 - v2.1 * e2.0));
    let d_sq = d0.0.min(d1.0).min(d2.0);
    let d_side = d0.1.min(d1.1).min(d2.1);
    -d_sq.sqrt() * d_side.signum()
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn GetGlyphIndicesW(
        hdc: HDC,
        lpstr: *const u16,
        c: i32,
        pgi: *mut u16,
        fl: u32,
    ) -> u32;
    fn AddFontResourceExW(name: *const u16, fl: u32, res: *mut c_void) -> i32;
}

const GGI_MARK_NONEXISTING_GLYPHS: u32 = 0x0001;
const FR_PRIVATE: u32 = 0x0010;
const GDI_ERROR_U32: u32 = 0xFFFF_FFFF;

/// Latin font preference chain (pre-installed on 100% of Windows 10/11 SKUs globally).
const LATIN_FONT_CHAIN: &[&str] = &["Segoe UI", "Arial", "Tahoma", "MS Shell Dlg 2"];

/// CJK font preference chain: process-private bundled SIL OFL font first (if dropped in
/// `assets/fonts/NotoSansSC-UI.ttf` or `GTA6_HUD_FONT_PATH`), then installed Windows CJK faces.
const CJK_FONT_CHAIN: &[&str] = &[
    "Noto Sans SC",
    "Source Han Sans SC",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "DengXian",
    "SimHei",
    "SimSun",
    "Yu Gothic UI",
    "Malgun Gothic",
];

const LATIN_GLYPH_PROBE: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789/+-";
const CJK_GLYPH_PROBE: &str = "步行操作移动瞄准开火切换武器滚轮隐藏提示性能监控档";

/// Attempts once to privately register an optional redistributable SIL OFL font (`FR_PRIVATE`,
/// zero OS modification, zero registry writes, auto-unloaded on process exit).
fn try_load_private_hud_font_once() -> Option<String> {
    static LOADED: OnceLock<Option<String>> = OnceLock::new();
    LOADED
        .get_or_init(|| {
            let mut candidates: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(p) = std::env::var("GTA6_HUD_FONT_PATH") {
                let t = p.trim();
                if !t.is_empty() {
                    candidates.push(std::path::PathBuf::from(t));
                }
            }
            if let Ok(exe) = std::env::current_exe()
                && let Some(dir) = exe.parent()
            {
                for rel in [
                    "fonts\\NotoSansSC-UI.ttf",
                    "fonts\\NotoSansSC-Regular.ttf",
                    "fonts\\NotoSansSC-Medium.ttf",
                    "assets\\fonts\\NotoSansSC-UI.ttf",
                    "NotoSansSC-UI.ttf",
                ] {
                    candidates.push(dir.join(rel));
                }
            }
            for path in candidates {
                if !path.is_file() {
                    continue;
                }
                let mut w: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().collect();
                w.push(0);
                let added = unsafe { AddFontResourceExW(w.as_ptr(), FR_PRIVATE, std::ptr::null_mut()) };
                if added > 0 {
                    safety::log_line(&format!(
                        "KEYBIND_HUD: privately loaded bundled font '{}' (faces={added}, FR_PRIVATE)",
                        path.display()
                    ));
                    return Some(path.display().to_string());
                }
            }
            None
        })
        .clone()
}

/// Checks via Win32 `GetGlyphIndicesW(..., GGI_MARK_NONEXISTING_GLYPHS)` whether `font`
/// genuinely contains glyphs for EVERY non-whitespace character in `probe` (zero `0xFFFF` tofu).
unsafe fn font_covers_all_glyphs(hdc: HDC, font: HFONT, probe: &str) -> bool {
    if font.is_null() {
        return false;
    }
    let wide: Vec<u16> = probe
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| {
            let mut b = [0u16; 2];
            c.encode_utf16(&mut b).to_vec()
        })
        .collect();
    if wide.is_empty() {
        return true;
    }
    let mut indices = vec![0xFFFFu16; wide.len()];
    unsafe {
        let prev = SelectObject(hdc, font);
        let rc = GetGlyphIndicesW(
            hdc,
            wide.as_ptr(),
            wide.len() as i32,
            indices.as_mut_ptr(),
            GGI_MARK_NONEXISTING_GLYPHS,
        );
        if !prev.is_null() {
            SelectObject(hdc, prev);
        }
        if rc == GDI_ERROR_U32 || rc as usize != wide.len() {
            return false;
        }
    }
    indices.iter().all(|&gi| gi != 0xFFFF)
}

/// Offscreen Win32 GDI grayscale text engine with explicit Latin/CJK fallback chains and
/// `GetGlyphIndicesW` glyph-coverage verification (RAII cleanup, zero GDI handle leaks).
struct GdiTextEngine {
    hdc: HDC,
    dib: HBITMAP,
    old_bmp: *mut c_void,
    bits: *mut u8,
    dib_w: u32,
    dib_h: u32,
    font_label_en: HFONT,
    font_hint_en: HFONT,
    font_label_cjk: HFONT,
    font_hint_cjk: HFONT,
    font_key_ascii: HFONT,
    font_key_ascii_sm: HFONT,
    font_key_cjk: HFONT,
    cjk_font_verified: bool,
    #[allow(dead_code)]
    latin_face: &'static str,
    #[allow(dead_code)]
    cjk_face: Option<&'static str>,
    old_font: *mut c_void,
}

impl GdiTextEngine {
    fn new(scale: f32) -> Option<Self> {
        let _ = try_load_private_hud_font_once();

        const FW_MEDIUM: i32 = 500;
        const FW_SEMIBOLD: i32 = 600;
        const FW_BOLD: i32 = 700;
        const DEFAULT_CHARSET_U32: u32 = 1;
        const OUT_TT_PRECIS_U32: u32 = 4;
        const CLIP_DEFAULT_PRECIS_U32: u32 = 0;
        const ANTIALIASED_QUALITY_U32: u32 = 4;
        const FF_SWISS_U32: u32 = 32;

        let dib_w = ((400.0 * scale).ceil() as u32).clamp(256, 896);
        let dib_h = ((64.0 * scale).ceil() as u32).clamp(40, 128);

        let make_font = |face: &str, px: f32, weight: i32| -> HFONT {
            let mut w: Vec<u16> = face.encode_utf16().collect();
            w.push(0);
            unsafe {
                CreateFontW(
                    -(px.round().max(9.0) as i32),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET_U32,
                    OUT_TT_PRECIS_U32,
                    CLIP_DEFAULT_PRECIS_U32,
                    ANTIALIASED_QUALITY_U32,
                    FF_SWISS_U32,
                    w.as_ptr(),
                )
            }
        };

        unsafe {
            let hdc = CreateCompatibleDC(std::ptr::null_mut());
            if hdc.is_null() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: dib_w as i32,
                    biHeight: -(dib_h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed()],
            };
            let mut bits_void: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(
                hdc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_void,
                std::ptr::null_mut(),
                0,
            );
            if dib.is_null() || bits_void.is_null() {
                DeleteDC(hdc);
                return None;
            }
            let old_bmp = SelectObject(hdc, dib);
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, 0x00FF_FFFF);

            let pick_verified_face = |chain: &[&'static str], probe: &str| -> Option<&'static str> {
                for &face in chain {
                    let hf = make_font(face, 14.0 * scale, FW_MEDIUM);
                    if !hf.is_null() {
                        let ok = font_covers_all_glyphs(hdc, hf, probe);
                        DeleteObject(hf);
                        if ok {
                            return Some(face);
                        }
                    }
                }
                None
            };

            let latin_face = pick_verified_face(LATIN_FONT_CHAIN, LATIN_GLYPH_PROBE)
                .unwrap_or("Segoe UI");
            let cjk_face = pick_verified_face(CJK_FONT_CHAIN, CJK_GLYPH_PROBE);
            let cjk_font_verified = cjk_face.is_some();
            crate::notify_platform_hud_cjk_font_ok(cjk_font_verified);
            {
                static LOGGED_FACES: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !LOGGED_FACES.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    safety::log_line(&format!(
                        "KEYBIND_HUD: verified GDI faces latin='{}' cjk={:?} cjk_verified={}",
                        latin_face, cjk_face, cjk_font_verified
                    ));
                }
            }

            let effective_cjk_face = cjk_face.unwrap_or(latin_face);

            let font_label_en = make_font(latin_face, 15.0 * scale, FW_SEMIBOLD);
            let font_hint_en = make_font(latin_face, 13.5 * scale, FW_MEDIUM);
            let font_label_cjk = make_font(effective_cjk_face, 15.0 * scale, FW_MEDIUM);
            let font_hint_cjk = make_font(effective_cjk_face, 13.5 * scale, FW_MEDIUM);
            let font_key_ascii = make_font(latin_face, 13.0 * scale, FW_BOLD);
            let font_key_ascii_sm = make_font(latin_face, 10.5 * scale, FW_BOLD);
            let font_key_cjk = make_font(effective_cjk_face, 11.5 * scale, FW_SEMIBOLD);

            let old_font = SelectObject(hdc, font_label_en);
            Some(Self {
                hdc,
                dib,
                old_bmp,
                bits: bits_void.cast::<u8>(),
                dib_w,
                dib_h,
                font_label_en,
                font_hint_en,
                font_label_cjk,
                font_hint_cjk,
                font_key_ascii,
                font_key_ascii_sm,
                font_key_cjk,
                cjk_font_verified,
                latin_face,
                cjk_face,
                old_font,
            })
        }
    }

    #[inline]
    fn font_for_label(&self, text: &str) -> HFONT {
        if text.is_ascii() {
            self.font_label_en
        } else {
            self.font_label_cjk
        }
    }

    #[inline]
    fn font_for_hint(&self, text: &str) -> HFONT {
        if text.is_ascii() {
            self.font_hint_en
        } else {
            self.font_hint_cjk
        }
    }

    fn measure(&self, font: HFONT, text: &str) -> (i32, i32) {
        if text.is_empty() {
            return (0, 0);
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE { cx: 0, cy: 0 };
        unsafe {
            SelectObject(self.hdc, font);
            GetTextExtentPoint32W(self.hdc, wide.as_ptr(), wide.len() as i32, &mut sz);
        }
        (sz.cx, sz.cy)
    }

    /// Draws antialiased text with a subtle multi-tap dark readability halo so frameless
    /// floating text stays effortlessly legible over bright sky, concrete, or dark interiors.
    fn draw_text_halo(
        &self,
        canvas: &mut PremulCanvas,
        font: HFONT,
        text: &str,
        dst_x: i32,
        dst_y: i32,
        max_w: i32,
        col: Rgba,
        halo_alpha: f32,
    ) {
        if text.is_empty() || max_w <= 2 {
            return;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let (tw, th) = self.measure(font, text);
        let rw = (tw + 3).min(self.dib_w as i32).min(max_w);
        let rh = (th + 2).min(self.dib_h as i32);
        if rw <= 0 || rh <= 0 {
            return;
        }
        unsafe {
            let stride = (self.dib_w as usize) * 4;
            let clear_bytes = (rw as usize) * 4;
            for row in 0..(rh as usize) {
                std::ptr::write_bytes(self.bits.add(row * stride), 0, clear_bytes);
            }
            SelectObject(self.hdc, font);
            ExtTextOutW(
                self.hdc,
                0,
                0,
                0,
                std::ptr::null(),
                wide.as_ptr(),
                wide.len() as u32,
                std::ptr::null(),
            );
            GdiFlush();

            if halo_alpha > 0.01 {
                // Soft 1px dark rim + subtle bottom-right drop shade (zero hard outline, pure PUBG crispness)
                let rim_col = Rgba::new(0, 0, 0, halo_alpha * 0.42);
                let drop_col = Rgba::new(0, 0, 0, halo_alpha * 0.82);
                for y in 0..rh {
                    let row_ptr = self.bits.add((y as usize) * stride);
                    for x in 0..rw {
                        let cov_u8 = *row_ptr.add((x as usize) * 4 + 2);
                        if cov_u8 != 0 {
                            let cov = cov_u8 as f32 / 255.0;
                            canvas.blend_px(dst_x + x - 1, dst_y + y, rim_col, cov);
                            canvas.blend_px(dst_x + x + 1, dst_y + y, rim_col, cov);
                            canvas.blend_px(dst_x + x, dst_y + y - 1, rim_col, cov);
                            canvas.blend_px(dst_x + x, dst_y + y + 1, drop_col, cov);
                            canvas.blend_px(dst_x + x + 1, dst_y + y + 1, drop_col, cov * 0.75);
                        }
                    }
                }
            }
            for y in 0..rh {
                let row_ptr = self.bits.add((y as usize) * stride);
                for x in 0..rw {
                    let cov_u8 = *row_ptr.add((x as usize) * 4 + 2);
                    if cov_u8 != 0 {
                        let cov = cov_u8 as f32 / 255.0;
                        canvas.blend_px(dst_x + x, dst_y + y, col, cov);
                    }
                }
            }
        }
    }
}

impl Drop for GdiTextEngine {
    fn drop(&mut self) {
        unsafe {
            if !self.hdc.is_null() {
                if !self.old_font.is_null() {
                    SelectObject(self.hdc, self.old_font);
                }
                if !self.old_bmp.is_null() {
                    SelectObject(self.hdc, self.old_bmp);
                }
            }
            for f in [
                self.font_label_en,
                self.font_hint_en,
                self.font_label_cjk,
                self.font_hint_cjk,
                self.font_key_ascii,
                self.font_key_ascii_sm,
                self.font_key_cjk,
            ] {
                if !f.is_null() {
                    DeleteObject(f);
                }
            }
            if !self.dib.is_null() {
                DeleteObject(self.dib);
            }
            if !self.hdc.is_null() {
                DeleteDC(self.hdc);
            }
        }
    }
}

// =============================================================================
// 4. Authentic Frameless PUBG PC On-Screen Key Guide Renderer
// =============================================================================

fn compute_canvas_layout(screen_w: u32, screen_h: u32) -> (f32, u32, u32, i32, i32) {
    let sh = (screen_h as f32 / 1440.0).clamp(0.68, 1.80);
    let s = sh * 1.34;
    let tex_w = ((316.0 * s).round() as u32).max(260);
    let tex_h = ((532.0 * s).round() as u32).max(450);
    let margin_r = (24.0 * sh).round() as i32;
    let panel_x = (screen_w as i32 - tex_w as i32 - margin_r).max(0);
    // Right middle-lower region (above bottom-right prompts, well below top-right wanted/cash)
    let top_min = (180.0 * sh).round() as i32;
    let bot_margin = (170.0 * sh).round() as i32;
    let ideal_y = ((screen_h as f32 * 0.52) - (tex_h as f32 * 0.50)).round() as i32;
    let max_y = (screen_h as i32 - tex_h as i32 - bot_margin).max(0);
    let panel_y = ideal_y.clamp(top_min.min(max_y), max_y);
    (s, tex_w, tex_h, panel_x, panel_y)
}

fn select_keycap_font(gdi: &GdiTextEngine, text: &str) -> HFONT {
    if !text.is_ascii() {
        gdi.font_key_cjk
    } else if text.len() >= 3 {
        gdi.font_key_ascii_sm
    } else {
        gdi.font_key_ascii
    }
}

fn draw_pubg_keycap_box(
    canvas: &mut PremulCanvas,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    s: f32,
    alpha_scale: f32,
) {
    let r = (2.4 * s).max(1.5);
    // Subtle dark matte fill (exact PUBG PC dark charcoal keycap look)
    canvas.fill_rounded_rect(x0, y0, x1, y1, r, Rgba::new(12, 13, 16, 0.74 * alpha_scale));
    // Crisp thin light-gray 1px outline
    canvas.stroke_rounded_rect(
        x0,
        y0,
        x1,
        y1,
        r,
        (1.0 * s).max(1.0),
        Rgba::new(226, 230, 236, 0.50 * alpha_scale),
    );
}

/// Draws PUBG's iconic hollow upward Shift arrow (`⇧`) centered inside the keycap.
fn draw_shift_glyph(canvas: &mut PremulCanvas, cx: f32, cy: f32, s: f32, col: Rgba) {
    let t = (1.35 * s).max(1.1);
    let top = (cx, cy - 5.2 * s);
    let left_wing = (cx - 5.2 * s, cy + 0.2 * s);
    let right_wing = (cx + 5.2 * s, cy + 0.2 * s);
    let left_in = (cx - 2.4 * s, cy + 0.2 * s);
    let right_in = (cx + 2.4 * s, cy + 0.2 * s);
    let left_bot = (cx - 2.4 * s, cy + 4.8 * s);
    let right_bot = (cx + 2.4 * s, cy + 4.8 * s);

    canvas.stroke_segment(top, left_wing, t, col);
    canvas.stroke_segment(top, right_wing, t, col);
    canvas.stroke_segment(left_wing, left_in, t, col);
    canvas.stroke_segment(right_wing, right_in, t, col);
    canvas.stroke_segment(left_in, left_bot, t, col);
    canvas.stroke_segment(right_in, right_bot, t, col);
    canvas.stroke_segment(left_bot, right_bot, t, col);
}

/// Draws PUBG's iconic Spacebar bracket glyph (`␣`) centered inside the keycap.
fn draw_space_glyph(canvas: &mut PremulCanvas, cx: f32, cy: f32, s: f32, col: Rgba) {
    let t = (1.5 * s).max(1.2);
    let hw = 6.5 * s;
    let y_top = cy - 1.2 * s;
    let y_bot = cy + 3.0 * s;
    canvas.stroke_segment((cx - hw, y_top), (cx - hw, y_bot), t, col);
    canvas.stroke_segment((cx - hw, y_bot), (cx + hw, y_bot), t, col);
    canvas.stroke_segment((cx + hw, y_bot), (cx + hw, y_top), t, col);
}

/// Monochrome native PUBG mouse silhouette (matte dark body, crisp white outline, solid white lit button).
fn draw_pubg_mouse_icon(
    canvas: &mut PremulCanvas,
    cx: f32,
    cy: f32,
    w: f32,
    h: f32,
    kind: u8,
    s: f32,
) {
    let hx = w * 0.5;
    let hy = h * 0.5;
    let r = (hx * 0.92).min(hy * 0.72);
    let split_y = cy - hy * 0.08;
    let wheel_hx = (1.5 * s).max(1.1);
    let wheel_hy = (3.2 * s).max(2.3);
    let wheel_cy = cy - hy * 0.42;

    let lit_col = Rgba::new(252, 253, 255, 0.96);
    let body_bg = Rgba::new(12, 13, 16, 0.74);
    let rim_col = Rgba::new(238, 242, 248, 0.90);
    let div_col = Rgba::new(220, 226, 236, 0.58);

    let pad = (2.0 * s).ceil() as i32 + 2;
    let ix0 = ((cx - hx).floor() as i32 - pad).max(0);
    let iy0 = ((cy - hy).floor() as i32 - pad).max(0);
    let ix1 = ((cx + hx).ceil() as i32 + pad).min(canvas.w as i32);
    let iy1 = ((cy + hy).ceil() as i32 + pad).min(canvas.h as i32);
    let border_w = (1.2 * s).max(1.0);

    for y in iy0..iy1 {
        let py = y as f32 + 0.5;
        for x in ix0..ix1 {
            let px = x as f32 + 0.5;
            let d = sd_rounded_box(px - cx, py - cy, hx, hy, r);
            let inside = (0.5 - d).clamp(0.0, 1.0);
            if inside <= 0.0 {
                continue;
            }
            canvas.blend_px(x, y, body_bg, inside);

            let inner_cov = (0.5 - (d + border_w * 0.85)).clamp(0.0, 1.0);
            if inner_cov > 0.0 {
                if kind == KEY_KIND_MOUSE_LMB && px < cx - 0.5 * s && py < split_y - 0.3 * s {
                    canvas.blend_px(x, y, lit_col, inner_cov);
                } else if kind == KEY_KIND_MOUSE_RMB && px > cx + 0.5 * s && py < split_y - 0.3 * s {
                    canvas.blend_px(x, y, lit_col, inner_cov);
                }

                let dh = (py - split_y).abs() - 0.45 * s;
                let h_cov = (0.5 - dh).clamp(0.0, 1.0) * inner_cov;
                if h_cov > 0.0 {
                    canvas.blend_px(x, y, div_col, h_cov);
                }
                if py < split_y {
                    let dv = (px - cx).abs() - 0.45 * s;
                    let v_cov = (0.5 - dv).clamp(0.0, 1.0) * inner_cov;
                    if v_cov > 0.0 {
                        canvas.blend_px(x, y, div_col, v_cov);
                    }
                }
            }

            let ring_d = (d + border_w * 0.5).abs() - border_w * 0.5;
            let rim_cov = (0.5 - ring_d).clamp(0.0, 1.0);
            if rim_cov > 0.0 {
                canvas.blend_px(x, y, rim_col, rim_cov);
            }
        }
    }

    // Center scroll wheel pill (bright white when MMB or Wheel)
    let wheel_active = kind == KEY_KIND_MOUSE_MMB || kind == KEY_KIND_MOUSE_WHEEL;
    let wheel_col = if wheel_active {
        lit_col
    } else {
        Rgba::new(220, 226, 236, 0.72)
    };
    canvas.fill_rounded_rect(
        cx - wheel_hx,
        wheel_cy - wheel_hy,
        cx + wheel_hx,
        wheel_cy + wheel_hy,
        wheel_hx,
        wheel_col,
    );

    // Subtle up/down scroll chevrons on mouse wheel icon
    if kind == KEY_KIND_MOUSE_WHEEL {
        let a = 2.4 * s;
        canvas.fill_triangle(
            (cx, cy - hy - 3.0 * s),
            (cx + a, cy - hy - 0.4 * s),
            (cx - a, cy - hy - 0.4 * s),
            lit_col,
        );
        canvas.fill_triangle(
            (cx, cy + hy + 3.0 * s),
            (cx - a, cy + hy + 0.4 * s),
            (cx + a, cy + hy + 0.4 * s),
            lit_col,
        );
    }

    // Side thumb button highlight for M4 / M5
    if kind == KEY_KIND_MOUSE_X1 || kind == KEY_KIND_MOUSE_X2 {
        let nub_y = if kind == KEY_KIND_MOUSE_X1 {
            cy - hy * 0.05
        } else {
            cy + hy * 0.28
        };
        canvas.fill_rounded_rect(
            cx - hx - 2.3 * s,
            nub_y - 2.5 * s,
            cx - hx + 0.8 * s,
            nub_y + 2.5 * s,
            1.0 * s,
            lit_col,
        );
    }
}

fn measure_single_badge_w(gdi: Option<&GdiTextEngine>, kind: u8, text: &str, s: f32) -> f32 {
    let sq = (24.0 * s).round();
    match kind {
        KEY_KIND_NONE => 0.0,
        KEY_KIND_ARROW_UP | KEY_KIND_ARROW_DOWN | KEY_KIND_ARROW_LEFT | KEY_KIND_ARROW_RIGHT => sq,
        KEY_KIND_MOUSE_LMB | KEY_KIND_MOUSE_RMB | KEY_KIND_MOUSE_MMB | KEY_KIND_MOUSE_WHEEL => {
            (18.0 * s).round()
        }
        KEY_KIND_MOUSE_X1 | KEY_KIND_MOUSE_X2 => {
            let tag = if kind == KEY_KIND_MOUSE_X1 { "M4" } else { "M5" };
            let tw = gdi.map_or(16.0 * s, |g| g.measure(g.font_key_ascii_sm, tag).0 as f32);
            (18.0 * s + 4.0 * s + tw + 8.0 * s).round()
        }
        _ => {
            if text == "WASD" {
                let gap = (3.5 * s).round();
                sq * 4.0 + gap * 3.0
            } else if text == "SHIFT" {
                (30.0 * s).round()
            } else if text == "SPACE" {
                (34.0 * s).round()
            } else {
                let tw = gdi.map_or((text.len().max(1) as f32) * 8.0 * s, |g| {
                    g.measure(select_keycap_font(g, text), text).0 as f32
                });
                (tw + 10.0 * s).max(sq).round()
            }
        }
    }
}

fn draw_pubg_badge(
    canvas: &mut PremulCanvas,
    gdi: Option<&GdiTextEngine>,
    kind: u8,
    text: &str,
    x0: f32,
    y0: f32,
    h: f32,
    s: f32,
    alpha_scale: f32,
) -> f32 {
    let w = measure_single_badge_w(gdi, kind, text, s);
    if w <= 0.0 {
        return 0.0;
    }
    let x1 = x0 + w;
    let y1 = y0 + h;
    let cx = 0.5 * (x0 + x1);
    let cy = 0.5 * (y0 + y1);
    let fg = Rgba::new(244, 246, 250, 0.96 * alpha_scale);

    match kind {
        KEY_KIND_NONE => {}
        KEY_KIND_MOUSE_LMB | KEY_KIND_MOUSE_RMB | KEY_KIND_MOUSE_MMB | KEY_KIND_MOUSE_WHEEL => {
            draw_pubg_mouse_icon(canvas, cx, cy, 16.0 * s, 22.0 * s, kind, s);
        }
        KEY_KIND_MOUSE_X1 | KEY_KIND_MOUSE_X2 => {
            draw_pubg_mouse_icon(canvas, x0 + 9.0 * s, cy, 14.5 * s, 20.5 * s, kind, s);
            let tag = if kind == KEY_KIND_MOUSE_X1 { "M4" } else { "M5" };
            let bx0 = x0 + 19.0 * s;
            draw_pubg_keycap_box(canvas, bx0, y0, x1, y1, s, alpha_scale);
            if let Some(g) = gdi {
                let (tw, th) = g.measure(g.font_key_ascii_sm, tag);
                g.draw_text_halo(
                    canvas,
                    g.font_key_ascii_sm,
                    tag,
                    (0.5 * (bx0 + x1) - tw as f32 * 0.5).round() as i32,
                    (cy - th as f32 * 0.5 - 0.5 * s).round() as i32,
                    tw + 4,
                    fg,
                    0.0,
                );
            }
        }
        KEY_KIND_ARROW_UP | KEY_KIND_ARROW_DOWN | KEY_KIND_ARROW_LEFT | KEY_KIND_ARROW_RIGHT => {
            draw_pubg_keycap_box(canvas, x0, y0, x1, y1, s, alpha_scale);
            let a = 4.2 * s;
            let tri = match kind {
                KEY_KIND_ARROW_UP => (
                    (cx, cy - a * 0.92),
                    (cx + a * 1.02, cy + a * 0.76),
                    (cx - a * 1.02, cy + a * 0.76),
                ),
                KEY_KIND_ARROW_DOWN => (
                    (cx, cy + a * 0.92),
                    (cx - a * 1.02, cy - a * 0.76),
                    (cx + a * 1.02, cy - a * 0.76),
                ),
                KEY_KIND_ARROW_LEFT => (
                    (cx - a * 0.92, cy),
                    (cx + a * 0.76, cy - a * 1.02),
                    (cx + a * 0.76, cy + a * 1.02),
                ),
                _ => (
                    (cx + a * 0.92, cy),
                    (cx - a * 0.76, cy + a * 1.02),
                    (cx - a * 0.76, cy - a * 1.02),
                ),
            };
            canvas.fill_triangle(tri.0, tri.1, tri.2, fg);
        }
        _ => {
            if text == "WASD" {
                // Authentic PUBG 4 separate square keycaps: [W] [A] [S] [D]
                let sq = (24.0 * s).round();
                let gap = (3.5 * s).round();
                for (idx_k, ch) in ["W", "A", "S", "D"].into_iter().enumerate() {
                    let kx0 = x0 + (idx_k as f32) * (sq + gap);
                    draw_pubg_keycap_box(canvas, kx0, y0, kx0 + sq, y1, s, alpha_scale);
                    if let Some(g) = gdi {
                        let (tw, th) = g.measure(g.font_key_ascii, ch);
                        g.draw_text_halo(
                            canvas,
                            g.font_key_ascii,
                            ch,
                            (kx0 + (sq - tw as f32) * 0.5).round() as i32,
                            (cy - th as f32 * 0.5 - 0.5 * s).round() as i32,
                            tw + 4,
                            fg,
                            0.0,
                        );
                    }
                }
            } else if text == "SHIFT" {
                draw_pubg_keycap_box(canvas, x0, y0, x1, y1, s, alpha_scale);
                draw_shift_glyph(canvas, cx, cy, s, fg);
            } else if text == "SPACE" {
                draw_pubg_keycap_box(canvas, x0, y0, x1, y1, s, alpha_scale);
                draw_space_glyph(canvas, cx, cy, s, fg);
            } else {
                draw_pubg_keycap_box(canvas, x0, y0, x1, y1, s, alpha_scale);
                if let Some(g) = gdi {
                    let font = select_keycap_font(g, text);
                    let (tw, th) = g.measure(font, text);
                    g.draw_text_halo(
                        canvas,
                        font,
                        text,
                        (cx - tw as f32 * 0.5).round() as i32,
                        (cy - th as f32 * 0.5 - 0.5 * s).round() as i32,
                        (w as i32 - 2).max(8),
                        fg,
                        0.0,
                    );
                }
            }
        }
    }
    w
}

fn rasterize_keybind_hud(
    snap: &PcKeybindHudSnapshotC,
    screen_w: u32,
    screen_h: u32,
) -> (PremulCanvas, i32, i32) {
    let (s, tex_w, tex_h, panel_x, panel_y) = compute_canvas_layout(screen_w, screen_h);
    let mut canvas = PremulCanvas::new(tex_w, tex_h);
    let row_cnt = (snap.row_count as usize).min(KEYBIND_HUD_MAX_ROWS);
    if row_cnt == 0 {
        return (canvas, panel_x, panel_y);
    }

    let gdi = GdiTextEngine::new(s);
    let badge_h = (24.0 * s).round();
    let row_step = (31.0 * s).round();
    let footer_extra_gap = (6.0 * s).round();
    let total_h = (row_cnt as f32) * row_step + footer_extra_gap + 2.0 * row_step;

    // Anchor rows left-aligned along a clean vertical edge, vertically centered in the transparent canvas.
    // ZERO outer card box, ZERO background fill, ZERO border, ZERO header bar!
    let left_x = (6.0 * s).round();
    let start_y = ((tex_h as f32 - total_h) * 0.5).floor().max(6.0);
    let key_gap = (4.0 * s).round();
    let text_gap = (10.0 * s).round();
    let label_col = Rgba::new(245, 247, 250, 0.94);

    for i in 0..row_cnt {
        let row = &snap.rows[i];
        let ry0 = start_y + (i as f32) * row_step;
        let rcy = ry0 + badge_h * 0.5;
        let label = cstr_utf8(&row.label_utf8);
        let k1_str = cstr_utf8(&row.key1_utf8);
        let k2_str = cstr_utf8(&row.key2_utf8);

        let mut cur_x = left_x;
        if row.key1_kind != KEY_KIND_NONE {
            let w1 = draw_pubg_badge(
                &mut canvas,
                gdi.as_ref(),
                row.key1_kind,
                k1_str,
                cur_x,
                ry0,
                badge_h,
                s,
                1.0,
            );
            cur_x += w1;
        }
        if row.key2_kind != KEY_KIND_NONE {
            cur_x += key_gap;
            let w2 = draw_pubg_badge(
                &mut canvas,
                gdi.as_ref(),
                row.key2_kind,
                k2_str,
                cur_x,
                ry0,
                badge_h,
                s,
                1.0,
            );
            cur_x += w2;
        }

        if let Some(ref g) = gdi {
            let font = g.font_for_label(label);
            let (_, lh) = g.measure(font, label);
            let tx = (cur_x + text_gap).round() as i32;
            let ty = (rcy - lh as f32 * 0.5 - 0.5 * s).round() as i32;
            let max_w = (tex_w as i32 - tx - 4).max(20);
            g.draw_text_halo(&mut canvas, font, label, tx, ty, max_w, label_col, 0.92);
        }
    }

    // Subtle muted bottom utility hint rows: `[F10] 性能监控 (Shift+F10切档)` + `[F1] 隐藏提示`
    let snap_is_cjk = !cstr_utf8(&snap.header_utf8).is_ascii()
        || (0..row_cnt).any(|i| !cstr_utf8(&snap.rows[i].label_utf8).is_ascii());

    let f10_y0 = start_y + (row_cnt as f32) * row_step + footer_extra_gap;
    let f10_cy = f10_y0 + badge_h * 0.5;
    let f10_w = draw_pubg_badge(
        &mut canvas,
        gdi.as_ref(),
        KEY_KIND_KEY,
        "F10",
        left_x,
        f10_y0,
        badge_h,
        s,
        0.72,
    );
    if let Some(ref g) = gdi {
        let osd_hint = if snap_is_cjk && g.cjk_font_verified {
            "性能监控 (Shift+F10切档)"
        } else {
            "Perf OSD (Shift+F10)"
        };
        let hfont = g.font_for_hint(osd_hint);
        let (_, hh) = g.measure(hfont, osd_hint);
        let tx = (left_x + f10_w + text_gap).round() as i32;
        let ty = (f10_cy - hh as f32 * 0.5 - 0.5 * s).round() as i32;
        let max_w = (tex_w as i32 - tx - 4).max(20);
        g.draw_text_halo(
            &mut canvas,
            hfont,
            osd_hint,
            tx,
            ty,
            max_w,
            label_col.with_alpha(0.72),
            0.78,
        );
    }

    let fy0 = f10_y0 + row_step;
    let fcy = fy0 + badge_h * 0.5;
    let fw = draw_pubg_badge(
        &mut canvas,
        gdi.as_ref(),
        KEY_KIND_KEY,
        "F1",
        left_x,
        fy0,
        badge_h,
        s,
        0.72,
    );
    if let Some(ref g) = gdi {
        let hint = if snap_is_cjk && g.cjk_font_verified {
            "隐藏提示"
        } else {
            "Hide Hints"
        };
        let hfont = g.font_for_hint(hint);
        let (_, hh) = g.measure(hfont, hint);
        let tx = (left_x + fw + text_gap).round() as i32;
        let ty = (fcy - hh as f32 * 0.5 - 0.5 * s).round() as i32;
        let max_w = (tex_w as i32 - tx - 4).max(20);
        g.draw_text_halo(
            &mut canvas,
            hfont,
            hint,
            tx,
            ty,
            max_w,
            label_col.with_alpha(0.72),
            0.78,
        );
    }

    (canvas, panel_x, panel_y)
}

// =============================================================================
// 5. Native D3D12 Overlay Resource & Draw Path (Reusing `VS/PS_UI_COMPOSITE`)
// =============================================================================

struct KeybindHudGpuOverlay {
    root_sig: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    pso_format: DXGI_FORMAT,
    srv_heap: ID3D12DescriptorHeap,
    srv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    srv_gpu: D3D12_GPU_DESCRIPTOR_HANDLE,
    _rtv_heap: ID3D12DescriptorHeap,
    rtv_cpu: [D3D12_CPU_DESCRIPTOR_HANDLE; 3],
    rtv_raw_ptrs: [usize; 3],
    tex: ID3D12Resource,
    tex_w: u32,
    tex_h: u32,
    tex_fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    tex_initialized: bool,
    upload: [ID3D12Resource; 3],
    upload_ptr: [*mut u8; 3],
    retired: Vec<(u64, ID3D12Resource)>,
    frame_seq: u64,
    last_snap_gen: u64,
    last_screen_dims: (u32, u32),
    panel_x: i32,
    panel_y: i32,
}

unsafe impl Send for KeybindHudGpuOverlay {}

static GPU_OVERLAY: Mutex<Option<KeybindHudGpuOverlay>> = Mutex::new(None);

fn create_hud_pso(
    dev: &ID3D12Device,
    root_sig: &ID3D12RootSignature,
    rtv_fmt: DXGI_FORMAT,
) -> Option<ID3D12PipelineState> {
    unsafe {
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let mut rtv_fmts = [DXGI_FORMAT_UNKNOWN; 8];
        rtv_fmts[0] = rtv_fmt;
        let pso_desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(root_sig.clone())),
            VS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: crate::internal_shaders::VS_UI_COMPOSITE.as_ptr().cast(),
                BytecodeLength: crate::internal_shaders::VS_UI_COMPOSITE.len(),
            },
            PS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: crate::internal_shaders::PS_UI_COMPOSITE.as_ptr().cast(),
                BytecodeLength: crate::internal_shaders::PS_UI_COMPOSITE.len(),
            },
            BlendState: blend,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: rtv_fmts,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let pso_res = dev.CreateGraphicsPipelineState::<ID3D12PipelineState>(&pso_desc);
        std::mem::ManuallyDrop::drop(&mut { pso_desc }.pRootSignature);
        let pso = pso_res.ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_pso(&pso);
        }
        Some(pso)
    }
}

fn create_tex_and_uploads(
    g: &device::NativeGpu,
    srv_cpu: D3D12_CPU_DESCRIPTOR_HANDLE,
    tex_w: u32,
    tex_h: u32,
) -> Option<(
    ID3D12Resource,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    [ID3D12Resource; 3],
    [*mut u8; 3],
)> {
    let dev = &g.device;
    unsafe {
        let tex_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: tex_w as u64,
            Height: tex_h,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let def_hp = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut tex_opt: Option<ID3D12Resource> = None;
        dev.CreateCommittedResource(
            &def_hp,
            D3D12_HEAP_FLAG_NONE,
            &tex_desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut tex_opt,
        )
        .ok()?;
        let tex = tex_opt?;
        if g.debug_enabled {
            let w: Vec<u16> = "PC_KeybindHud_RGBA8\0".encode_utf16().collect();
            let _ = tex.SetName(PCWSTR(w.as_ptr()));
        }
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_resource(dev, &tex, crate::vram_ledger::Cat::Diag);
        }

        let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut up_bytes = 0u64;
        dev.GetCopyableFootprints(
            &tex_desc,
            0,
            1,
            0,
            Some(&mut fp),
            None,
            None,
            Some(&mut up_bytes),
        );

        let srv_desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    ..Default::default()
                },
            },
        };
        dev.CreateShaderResourceView(&tex, Some(&srv_desc), srv_cpu);

        let mut ups: Vec<ID3D12Resource> = Vec::with_capacity(3);
        let mut ptrs = [std::ptr::null_mut::<u8>(); 3];
        for i in 0..3 {
            let buf = mem_support::create_buffer_raw(
                dev,
                up_bytes,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )?;
            let mut p: *mut c_void = std::ptr::null_mut();
            buf.Map(0, None, Some(&mut p)).ok()?;
            ptrs[i] = p.cast::<u8>();
            if crate::vram_ledger::enabled() {
                crate::vram_ledger::track_resource(dev, &buf, crate::vram_ledger::Cat::Diag);
            }
            ups.push(buf);
        }
        let upload: [ID3D12Resource; 3] = ups.try_into().ok()?;
        Some((tex, fp, upload, ptrs))
    }
}

fn create_gpu_overlay(
    g: &device::NativeGpu,
    rtv_fmt: DXGI_FORMAT,
    screen_w: u32,
    screen_h: u32,
) -> Option<KeybindHudGpuOverlay> {
    let dev = &g.device;
    let (_, tex_w, tex_h, panel_x, panel_y) = compute_canvas_layout(screen_w, screen_h);
    unsafe {
        let srv_range = D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let root_param = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                    NumDescriptorRanges: 1,
                    pDescriptorRanges: &srv_range,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        };
        let static_samp = D3D12_STATIC_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
            MaxLOD: f32::MAX,
            ShaderRegister: 0,
            RegisterSpace: 0,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
            ..Default::default()
        };
        let rs_desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: 1,
            pParameters: &root_param,
            NumStaticSamplers: 1,
            pStaticSamplers: &static_samp,
            Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
        };
        let mut rs_blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&rs_desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut rs_blob, None)
            .ok()?;
        let rs_blob = rs_blob?;
        let rs_bytes = std::slice::from_raw_parts(
            rs_blob.GetBufferPointer() as *const u8,
            rs_blob.GetBufferSize(),
        );
        let root_sig: ID3D12RootSignature = dev.CreateRootSignature(0, rs_bytes).ok()?;
        let pso = create_hud_pso(dev, &root_sig, rtv_fmt)?;

        let srv_heap: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .ok()?;
        let rtv_heap: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 3,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })
            .ok()?;
        if crate::vram_ledger::enabled() {
            crate::vram_ledger::track_desc_heap(dev, &srv_heap, crate::vram_ledger::Cat::Diag);
            crate::vram_ledger::track_desc_heap(dev, &rtv_heap, crate::vram_ledger::Cat::Diag);
        }
        let srv_cpu = srv_heap.GetCPUDescriptorHandleForHeapStart();
        let srv_gpu = srv_heap.GetGPUDescriptorHandleForHeapStart();
        let rtv_inc = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let rtv_base = rtv_heap.GetCPUDescriptorHandleForHeapStart().ptr;
        let rtv_cpu = [
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_base },
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_base + rtv_inc },
            D3D12_CPU_DESCRIPTOR_HANDLE { ptr: rtv_base + 2 * rtv_inc },
        ];

        let (tex, tex_fp, upload, upload_ptr) = create_tex_and_uploads(g, srv_cpu, tex_w, tex_h)?;
        safety::log_line(&format!(
            "KEYBIND_HUD: initialized frameless PUBG-style D3D12 overlay (canvas={tex_w}x{tex_h} RGBA8, screen={screen_w}x{screen_h}, rtv_fmt={})",
            rtv_fmt.0
        ));

        Some(KeybindHudGpuOverlay {
            root_sig,
            pso,
            pso_format: rtv_fmt,
            srv_heap,
            srv_cpu,
            srv_gpu,
            _rtv_heap: rtv_heap,
            rtv_cpu,
            rtv_raw_ptrs: [0; 3],
            tex,
            tex_w,
            tex_h,
            tex_fp,
            tex_initialized: false,
            upload,
            upload_ptr,
            retired: Vec::new(),
            frame_seq: 0,
            last_snap_gen: 0,
            last_screen_dims: (screen_w, screen_h),
            panel_x,
            panel_y,
        })
    }
}

/// See `osd::invalidate_backbuffer_views`.
pub fn invalidate_backbuffer_views() {
    if let Some(ov) = GPU_OVERLAY.lock().as_mut() {
        ov.rtv_raw_ptrs = [0; 3];
    }
}

/// Records the contextual right-side Keybind Guide HUD onto `backbuffers[idx]`.
///
/// Caller contract (`present.rs`):
/// - `backbuffers[idx]` MUST already be in `D3D12_RESOURCE_STATE_RENDER_TARGET` (layout 2).
/// - Caller transitions `backbuffers[idx]` to `PRESENT` afterwards.
pub fn record_draw(
    g: &device::NativeGpu,
    plist: &ID3D12GraphicsCommandList,
    backbuffers: &[ID3D12Resource],
    idx: usize,
    width: u32,
    height: u32,
) {
    if backbuffers.len() < 3 || idx >= 3 || width == 0 || height == 0 {
        return;
    }
    let snap = {
        let cache = hud_cache().lock();
        if !cache.visible || cache.snap.row_count == 0 {
            return;
        }
        cache.snap
    };

    let bb_desc = unsafe { backbuffers[idx].GetDesc() };
    let rtv_fmt = bb_desc.Format;

    let mut guard = GPU_OVERLAY.lock();
    if guard.is_none() {
        *guard = create_gpu_overlay(g, rtv_fmt, width, height);
    }
    let Some(ov) = guard.as_mut() else {
        return;
    };

    ov.frame_seq = ov.frame_seq.wrapping_add(1);
    let cur_seq = ov.frame_seq;
    ov.retired.retain(|(retire_at, _)| cur_seq < *retire_at);

    if ov.pso_format != rtv_fmt {
        if let Some(new_pso) = create_hud_pso(&g.device, &ov.root_sig, rtv_fmt) {
            ov.pso = new_pso;
            ov.pso_format = rtv_fmt;
        } else {
            return;
        }
    }

    let cur_ptrs = [
        backbuffers[0].as_raw() as usize,
        backbuffers[1].as_raw() as usize,
        backbuffers[2].as_raw() as usize,
    ];
    if ov.rtv_raw_ptrs != cur_ptrs {
        for i in 0..3 {
            unsafe {
                g.device
                    .CreateRenderTargetView(&backbuffers[i], None, ov.rtv_cpu[i]);
            }
        }
        ov.rtv_raw_ptrs = cur_ptrs;
    }

    let (_, want_w, want_h, _, _) = compute_canvas_layout(width, height);
    if ov.tex_w != want_w || ov.tex_h != want_h {
        if let Some((new_tex, new_fp, new_upload, new_ptrs)) =
            create_tex_and_uploads(g, ov.srv_cpu, want_w, want_h)
        {
            let retire_seq = cur_seq.wrapping_add(4);
            let old_tex = std::mem::replace(&mut ov.tex, new_tex);
            let old_ups = std::mem::replace(&mut ov.upload, new_upload);
            ov.retired.push((retire_seq, old_tex));
            for u in old_ups {
                ov.retired.push((retire_seq, u));
            }
            ov.tex_w = want_w;
            ov.tex_h = want_h;
            ov.tex_fp = new_fp;
            ov.upload_ptr = new_ptrs;
            ov.tex_initialized = false;
            ov.last_snap_gen = 0;
        }
    }

    let need_upload = !ov.tex_initialized
        || ov.last_snap_gen != snap.generation
        || ov.last_screen_dims != (width, height);
    if need_upload {
        let (canvas, px, py) = rasterize_keybind_hud(&snap, width, height);
        ov.panel_x = px;
        ov.panel_y = py;
        let row_pitch = ov.tex_fp.Footprint.RowPitch as usize;
        let src_row_bytes = (ov.tex_w as usize) * 4;
        let copy_h = (ov.tex_h as usize).min(canvas.h as usize);
        let dst_base = ov.upload_ptr[idx];
        unsafe {
            for y in 0..copy_h {
                std::ptr::copy_nonoverlapping(
                    canvas.px.as_ptr().add(y * src_row_bytes),
                    dst_base.add(y * row_pitch),
                    src_row_bytes,
                );
            }
        }
        let (before_state, before_lay) = if ov.tex_initialized {
            (D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, 6)
        } else {
            (D3D12_RESOURCE_STATE_COMMON, 0)
        };
        present::push_transition_barrier(
            plist,
            &ov.tex,
            before_state,
            D3D12_RESOURCE_STATE_COPY_DEST,
            before_lay,
            8,
        );
        unsafe {
            let dloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(ov.tex.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let sloc = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(ov.upload[idx].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: ov.tex_fp },
            };
            plist.CopyTextureRegion(&dloc, 0, 0, 0, &sloc, None);
            std::mem::ManuallyDrop::drop(&mut { dloc }.pResource);
            std::mem::ManuallyDrop::drop(&mut { sloc }.pResource);
        }
        present::push_transition_barrier(
            plist,
            &ov.tex,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
            8,
            6,
        );
        ov.tex_initialized = true;
        ov.last_snap_gen = snap.generation;
        ov.last_screen_dims = (width, height);
    }

    let vp = D3D12_VIEWPORT {
        TopLeftX: ov.panel_x as f32,
        TopLeftY: ov.panel_y as f32,
        Width: ov.tex_w as f32,
        Height: ov.tex_h as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let sc_rect = windows::Win32::Foundation::RECT {
        left: ov.panel_x.max(0),
        top: ov.panel_y.max(0),
        right: (ov.panel_x + ov.tex_w as i32).min(width as i32),
        bottom: (ov.panel_y + ov.tex_h as i32).min(height as i32),
    };

    unsafe {
        plist.SetDescriptorHeaps(&[Some(ov.srv_heap.clone())]);
        plist.SetGraphicsRootSignature(&ov.root_sig);
        plist.SetPipelineState(&ov.pso);
        plist.SetGraphicsRootDescriptorTable(0, ov.srv_gpu);
        plist.OMSetRenderTargets(1, Some(&ov.rtv_cpu[idx]), false, None);
        plist.RSSetViewports(std::slice::from_ref(&vp));
        plist.RSSetScissorRects(std::slice::from_ref(&sc_rect));
        plist.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        plist.DrawInstanced(3, 1, 0, 0);
    }
}

/// Releases cached D3D12 overlay resources cleanly on process exit.
pub fn shutdown() {
    *GPU_OVERLAY.lock() = None;
}

// =============================================================================
// 6. Unit Tests (ABI Layout, Frameless Transparency & Rasterizer Coverage)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn put_str<const N: usize>(dst: &mut [u8; N], s: &str) {
        dst.fill(0);
        let b = s.as_bytes();
        let n = b.len().min(N - 1);
        dst[..n].copy_from_slice(&b[..n]);
    }

    #[test]
    fn keybind_hud_abi_sizes_match_platform_contract() {
        assert_eq!(std::mem::size_of::<PcKeybindHudRowC>(), 84);
        assert_eq!(std::mem::size_of::<PcKeybindHudSnapshotC>(), 16 + 48 + 14 * 84);
    }

    #[test]
    fn keybind_hud_frameless_pubg_style_transparent_backdrop() {
        let mut snap = PcKeybindHudSnapshotC {
            abi_version: KEYBIND_HUD_ABI_VER,
            visible: 1,
            mode: 1,
            row_count: 6,
            _pad: 0,
            generation: 1,
            header_utf8: [0; 48],
            rows: [PcKeybindHudRowC::default(); KEYBIND_HUD_MAX_ROWS],
        };
        put_str(&mut snap.header_utf8, "步行操作");
        let spec: [(&str, u8, &str, u8, &str); 6] = [
            ("移动", KEY_KIND_KEY, "WASD", KEY_KIND_NONE, ""),
            ("瞄准 / 开火", KEY_KIND_MOUSE_RMB, "RMB", KEY_KIND_MOUSE_LMB, "LMB"),
            ("切换武器", KEY_KIND_MOUSE_WHEEL, "滚轮", KEY_KIND_NONE, ""),
            ("打开手机", KEY_KIND_ARROW_UP, "UP", KEY_KIND_NONE, ""),
            ("侧键测试", KEY_KIND_MOUSE_X1, "M4", KEY_KIND_MOUSE_X2, "M5"),
            ("冲刺 / 跳跃", KEY_KIND_KEY, "SHIFT", KEY_KIND_KEY, "SPACE"),
        ];
        for (i, (lbl, k1, s1, k2, s2)) in spec.into_iter().enumerate() {
            put_str(&mut snap.rows[i].label_utf8, lbl);
            snap.rows[i].key1_kind = k1;
            put_str(&mut snap.rows[i].key1_utf8, s1);
            snap.rows[i].key2_kind = k2;
            put_str(&mut snap.rows[i].key2_utf8, s2);
        }

        for (w, h) in [(1920u32, 1080u32), (2560, 1440), (3840, 2160)] {
            let (canvas, px, py) = rasterize_keybind_hud(&snap, w, h);
            assert!(px >= 0 && px + canvas.w as i32 <= w as i32);
            assert!(py >= 0 && py + canvas.h as i32 <= h as i32);
            // Verify corners are 100% transparent (frameless — zero outer card/box!).
            assert_eq!(canvas.px[3], 0, "top-left corner must be transparent");
            let total_px = (canvas.w as usize) * (canvas.h as usize);
            let opaque_ish = canvas.px.chunks_exact(4).filter(|p| p[3] > 20).count();
            assert!(opaque_ish > 2500, "expected rendered keycaps/labels at {w}x{h}, got {opaque_ish}");
            // Frameless overlay must keep the majority of canvas pixels transparent!
            assert!(
                opaque_ish * 2 < total_px,
                "expected frameless sparse HUD, got {opaque_ish}/{total_px} non-transparent pixels"
            );
        }
    }

    #[test]
    fn keybind_hud_gdi_glyph_coverage_verifier_and_english_rasterization() {
        let gdi = GdiTextEngine::new(1.0).expect("GdiTextEngine init");
        // Latin font (Segoe UI / Arial) MUST cover 100% of ASCII probe glyphs
        assert!(LATIN_FONT_CHAIN.contains(&gdi.latin_face), "latin_face={}", gdi.latin_face);
        assert!(
            unsafe { font_covers_all_glyphs(gdi.hdc, gdi.font_label_en, LATIN_GLYPH_PROBE) },
            "Latin font {} failed ASCII glyph probe",
            gdi.latin_face
        );
        // Critical negative verification: Latin font (Segoe UI) MUST return false on CJK probe,
        // proving GetGlyphIndicesW genuinely detects missing CJK glyphs instead of silent tofu!
        assert!(
            !unsafe { font_covers_all_glyphs(gdi.hdc, gdi.font_label_en, CJK_GLYPH_PROBE) },
            "Latin font {} falsely claimed CJK glyph coverage!",
            gdi.latin_face
        );
        // If Windows has a CJK font installed, cjk_face MUST cover 100% of CJK probe
        if let Some(cjk_face) = gdi.cjk_face {
            assert!(gdi.cjk_font_verified);
            assert!(
                unsafe { font_covers_all_glyphs(gdi.hdc, gdi.font_label_cjk, CJK_GLYPH_PROBE) },
                "CJK font {cjk_face} failed CJK glyph probe"
            );
        }

        // Rasterize English HUD snapshot across 1080p / 1440p / 4K and confirm zero overflow/clipping
        let mut snap = PcKeybindHudSnapshotC {
            abi_version: KEYBIND_HUD_ABI_VER,
            visible: 1,
            mode: 3,
            row_count: 6,
            _pad: 0,
            generation: 2,
            header_utf8: [0; 48],
            rows: [PcKeybindHudRowC::default(); KEYBIND_HUD_MAX_ROWS],
        };
        put_str(&mut snap.header_utf8, "Driving");
        let spec: [(&str, u8, &str, u8, &str); 6] = [
            ("Move", KEY_KIND_KEY, "WASD", KEY_KIND_NONE, ""),
            ("Drive-By Aim / Fire", KEY_KIND_MOUSE_RMB, "RMB", KEY_KIND_MOUSE_LMB, "LMB"),
            ("Switch Weapon", KEY_KIND_MOUSE_WHEEL, "WHEEL", KEY_KIND_NONE, ""),
            ("Throttle Up / Down", KEY_KIND_KEY, "W", KEY_KIND_KEY, "S"),
            ("Interact / Pick Up", KEY_KIND_KEY, "E", KEY_KIND_NONE, ""),
            ("Jump / Climb", KEY_KIND_KEY, "SHIFT", KEY_KIND_KEY, "SPACE"),
        ];
        for (i, (lbl, k1, s1, k2, s2)) in spec.into_iter().enumerate() {
            put_str(&mut snap.rows[i].label_utf8, lbl);
            snap.rows[i].key1_kind = k1;
            put_str(&mut snap.rows[i].key1_utf8, s1);
            snap.rows[i].key2_kind = k2;
            put_str(&mut snap.rows[i].key2_utf8, s2);
        }
        for (w, h) in [(1920u32, 1080u32), (2560, 1440), (3840, 2160)] {
            let (canvas, px, py) = rasterize_keybind_hud(&snap, w, h);
            assert!(px >= 0 && px + canvas.w as i32 <= w as i32);
            assert!(py >= 0 && py + canvas.h as i32 <= h as i32);
            assert_eq!(canvas.px[3], 0, "top-left corner must be transparent");
            let opaque_ish = canvas.px.chunks_exact(4).filter(|p| p[3] > 20).count();
            assert!(opaque_ish > 2500, "expected rendered English HUD at {w}x{h}, got {opaque_ish}");
        }
    }
}
