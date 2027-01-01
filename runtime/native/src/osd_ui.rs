//! Pure-CPU Aero smoked-glass rasterizer for the 3-tier native D3D12 Performance OSD.
//!
//! Visual style ("灵动磨砂" without real GPU backdrop blur):
//! - Sleek translucent smoked dark slate card with subtle top glass sheen, crisp 1px
//!   luminous rim, soft SDF outer shadow, 1px fading hairline dividers, zero nested boxes.
//! - Designed for minimal horizontal footprint so it hugs the top-left corner cleanly
//!   even with Frame Generation (`Nat -> Disp`) and upscaling paths active:
//!   - Compact  (精简): ~178-192 logical px wide (8.3-9.0% of 1440p width)
//!   - Standard (标准): ~194 logical px wide     (9.1% of 1440p width)
//!   - Detailed (详细): ~212 logical px wide     (9.9% of 1440p width)
//! - Includes an unobtrusive bottom hotkey hint row (`F10 开关 / Shift+F10 切档` or EN)
//!   in every tier so users never need external docs to toggle or switch modes.
//! - Pure native Win32 GDI antialiased typography (verified via `GetGlyphIndicesW`,
//!   zero external font copyright) + analytic SDF primitives + antialiased sparklines.
//! - Outputs a premultiplied `RGBA8` buffer uploaded at 4 Hz and composited in one
//!   `DrawInstanced(3, 1, 0, 0)` pass reusing `VS_UI_COMPOSITE` + `PS_UI_COMPOSITE`.

use std::cell::RefCell;
use std::ffi::c_void;

use windows_sys::Win32::Foundation::SIZE;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, ExtTextOutW, GdiFlush, GetTextExtentPoint32W, HBITMAP,
    HDC, HFONT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};

use crate::framegen::FrameGenOsdSnapshot;
use crate::osd::{FrameWindowStats, HardwareTelemetry, OsdMode};

// =============================================================================
// 1. Render Input Snapshot (pure data, 100% unit-testable without D3D12)
// =============================================================================

#[derive(Clone, Debug, Default)]
pub struct PipelineOsdSnapshot {
    pub upscale_tag: String,
    pub res_path: String,
    pub low_latency: String,
    pub fg_fresh_pso: u64,
    pub fg: FrameGenOsdSnapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsdRectPx {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub scale_pct: u32,
}

// =============================================================================
// 2. Premultiplied RGBA8 Canvas & Analytic SDF Primitives
// =============================================================================

#[derive(Clone, Copy, Debug)]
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

pub struct PremulCanvas {
    pub w: u32,
    pub h: u32,
    /// Premultiplied `RGBA8` (`[r*a, g*a, b*a, a]`).
    pub px: Vec<u8>,
}

impl PremulCanvas {
    pub fn new(w: u32, h: u32) -> Self {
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

    /// Single-pass Aero smoked-glass card: soft outer SDF drop shadow + smooth vertical
    /// dark-slate translucent gradient + subtle top specular lift + 1px luminous border.
    fn draw_aero_card(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, s: f32) {
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = (0.5 * (x1 - x0)).max(1.0);
        let hy = (0.5 * (y1 - y0)).max(1.0);
        let r = r.min(hx).min(hy).max(0.0);
        let inv_h = 1.0 / (y1 - y0).max(1.0);
        let border_w = (1.0 * s).clamp(1.0, 1.5);
        let half_b = border_w * 0.5;
        let sh_off_y = 1.4 * s;
        let sh_decay = 0.62 / s.max(0.75);

        let pad = (6.0 * s).ceil() as i32;
        let ix0 = (x0.floor() as i32 - pad).max(0);
        let iy0 = (y0.floor() as i32 - pad).max(0);
        let ix1 = (x1.ceil() as i32 + pad).min(self.w as i32);
        let iy1 = (y1.ceil() as i32 + pad).min(self.h as i32);

        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            let ty = ((py - y0) * inv_h).clamp(0.0, 1.0);
            // Vertical dark smoked-glass body gradient + gentle top sheen lift
            let sheen = if ty < 0.30 {
                let u = 1.0 - ty / 0.30;
                u * u * (8.0 / 255.0)
            } else {
                0.0
            };
            let bg_r = (21.0 - 11.0 * ty) / 255.0 + sheen;
            let bg_g = (26.0 - 13.0 * ty) / 255.0 + sheen;
            let bg_b = (36.0 - 16.0 * ty) / 255.0 + sheen * 1.1;
            let bg_a = 0.80 + 0.07 * ty;

            // Top border catches subtle light; side/bottom stay understated
            let rim_a = if ty < 0.16 {
                0.15 + 0.13 * (1.0 - ty / 0.16)
            } else {
                0.15
            };
            let rim_col = Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: rim_a,
            };
            let body_col = Rgba {
                r: bg_r.min(1.0),
                g: bg_g.min(1.0),
                b: bg_b.min(1.0),
                a: bg_a,
            };

            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                let d = sd_rounded_box(px - cx, py - cy, hx, hy, r);

                // Soft feathered outer shadow (check card SDF `d` so zero bright gap beneath bottom edge)
                if d > -0.5 {
                    let d_sh = sd_rounded_box(px - cx, py - (cy + sh_off_y), hx, hy, r);
                    let sh_a = 0.34 * (-d_sh.max(0.0) * sh_decay).exp();
                    if sh_a > 0.004 {
                        self.blend_px(x, y, Rgba::new(0, 0, 0, sh_a), 1.0);
                    }
                }

                // Interior smoked-glass body
                let body_cov = (0.5 - d).clamp(0.0, 1.0);
                if body_cov > 0.0 {
                    self.blend_px(x, y, body_col, body_cov);
                }

                // Crisp 1px inner luminous border
                let ring_d = (d + half_b).abs() - half_b;
                let rim_cov = (0.5 - ring_d).clamp(0.0, 1.0);
                if rim_cov > 0.0 {
                    self.blend_px(x, y, rim_col, rim_cov);
                }
            }
        }
    }

    fn fill_rounded_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, col: Rgba) {
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = (0.5 * (x1 - x0)).max(0.25);
        let hy = (0.5 * (y1 - y0)).max(0.25);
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

    fn fill_rounded_rect_hgrad(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        r: f32,
        c_left: Rgba,
        c_right: Rgba,
    ) {
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = (0.5 * (x1 - x0)).max(0.25);
        let hy = (0.5 * (y1 - y0)).max(0.25);
        let r = r.min(hx).min(hy).max(0.0);
        let inv_w = 1.0 / (x1 - x0).max(1.0);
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
                    let t = ((px - x0) * inv_w).clamp(0.0, 1.0);
                    let col = Rgba {
                        r: c_left.r + (c_right.r - c_left.r) * t,
                        g: c_left.g + (c_right.g - c_left.g) * t,
                        b: c_left.b + (c_right.b - c_left.b) * t,
                        a: c_left.a + (c_right.a - c_left.a) * t,
                    };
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
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let cx = 0.5 * (x0 + x1);
        let cy = 0.5 * (y0 + y1);
        let hx = (0.5 * (x1 - x0)).max(0.25);
        let hy = (0.5 * (y1 - y0)).max(0.25);
        let r = r.min(hx).min(hy).max(0.0);
        let half_t = thickness * 0.5;
        let pad = thickness.ceil() as i32 + 1;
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

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, col: Rgba) {
        let pad = r.ceil() as i32 + 2;
        let ix0 = (cx.floor() as i32 - pad).max(0);
        let iy0 = (cy.floor() as i32 - pad).max(0);
        let ix1 = (cx.ceil() as i32 + pad).min(self.w as i32);
        let iy1 = (cy.ceil() as i32 + pad).min(self.h as i32);
        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                let d = (px - cx).hypot(py - cy) - r;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, cov);
                }
            }
        }
    }

    /// Glowing status indicator dot (soft radial halo + crisp solid core).
    fn draw_status_dot(&mut self, cx: f32, cy: f32, r: f32, col: Rgba) {
        let glow_r = r * 2.15;
        let pad = glow_r.ceil() as i32 + 1;
        let ix0 = (cx.floor() as i32 - pad).max(0);
        let iy0 = (cy.floor() as i32 - pad).max(0);
        let ix1 = (cx.ceil() as i32 + pad).min(self.w as i32);
        let iy1 = (cy.ceil() as i32 + pad).min(self.h as i32);
        for y in iy0..iy1 {
            let py = y as f32 + 0.5;
            for x in ix0..ix1 {
                let px = x as f32 + 0.5;
                let dist = (px - cx).hypot(py - cy);
                if dist < glow_r {
                    let g = (1.0 - dist / glow_r).powi(2) * 0.42;
                    if g > 0.005 {
                        self.blend_px(x, y, col.with_alpha(g), 1.0);
                    }
                }
                let core_cov = (0.5 - (dist - r)).clamp(0.0, 1.0);
                if core_cov > 0.0 {
                    self.blend_px(x, y, col, core_cov);
                }
            }
        }
    }

    /// Subtle center-weighted 1px hairline separator (fades smoothly at both ends).
    fn draw_hairline_divider(&mut self, x0: f32, x1: f32, y: f32) {
        let iy = y.round() as i32;
        if iy < 0 || iy >= self.h as i32 {
            return;
        }
        let ix0 = (x0.floor() as i32).max(0);
        let ix1 = (x1.ceil() as i32).min(self.w as i32);
        let span = (x1 - x0).max(1.0);
        for x in ix0..ix1 {
            let t = ((x as f32 + 0.5 - x0) / span).clamp(0.0, 1.0);
            let edge = (t * 6.0).min((1.0 - t) * 6.0).clamp(0.0, 1.0);
            let a = 0.13 * edge;
            if a > 0.003 {
                self.blend_px(x, iy, Rgba::new(255, 255, 255, a), 1.0);
            }
        }
    }

    fn draw_dashed_hline(&mut self, x0: f32, x1: f32, y: f32, dash: f32, gap: f32, col: Rgba) {
        let iy = y.round() as i32;
        if iy < 0 || iy >= self.h as i32 {
            return;
        }
        let period = (dash + gap).max(2.0);
        let ix0 = (x0.floor() as i32).max(0);
        let ix1 = (x1.ceil() as i32).min(self.w as i32);
        for x in ix0..ix1 {
            let pos = (x as f32 - x0).rem_euclid(period);
            if pos < dash {
                self.blend_px(x, iy, col, 1.0);
            }
        }
    }

    fn stroke_segment(&mut self, a: (f32, f32), b: (f32, f32), thickness: f32, col: Rgba) {
        let half_t = thickness * 0.5;
        let pad = thickness.ceil() as i32 + 1;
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
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

// =============================================================================
// 3. Cached Win32 GDI Vector Text Engine (Zero Font Copyright, Zero Tofu)
// =============================================================================

#[link(name = "gdi32")]
unsafe extern "system" {
    fn GetGlyphIndicesW(
        hdc: HDC,
        lpstr: *const u16,
        c: i32,
        pgi: *mut u16,
        fl: u32,
    ) -> u32;
}

const GGI_MARK_NONEXISTING_GLYPHS: u32 = 0x0001;
const GDI_ERROR_U32: u32 = 0xFFFF_FFFF;

const HERO_FONT_CHAIN: &[&str] = &["Bahnschrift", "Segoe UI", "Arial", "Tahoma"];
const UI_FONT_CHAIN: &[&str] = &["Segoe UI", "Arial", "Tahoma", "MS Shell Dlg 2"];
const MONO_FONT_CHAIN: &[&str] = &["Consolas", "Cascadia Mono", "Lucida Console", "Segoe UI"];
const CJK_MICRO_FONT_CHAIN: &[&str] = &[
    "Noto Sans SC",
    "Source Han Sans SC",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "DengXian",
    "SimHei",
];
const ASCII_PROBE: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.:/%+-<>()";
const OSD_CJK_HINT_PROBE: &str = "开关切档";

unsafe fn font_covers(hdc: HDC, font: HFONT, text: &str) -> bool {
    if font.is_null() {
        return false;
    }
    let wide: Vec<u16> = text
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
    let mut gi = vec![0xFFFFu16; wide.len()];
    unsafe {
        let prev = SelectObject(hdc, font);
        let rc = GetGlyphIndicesW(
            hdc,
            wide.as_ptr(),
            wide.len() as i32,
            gi.as_mut_ptr(),
            GGI_MARK_NONEXISTING_GLYPHS,
        );
        if !prev.is_null() {
            SelectObject(hdc, prev);
        }
        if rc == GDI_ERROR_U32 || rc as usize != wide.len() {
            return false;
        }
    }
    gi.iter().all(|&g| g != 0xFFFF)
}

#[derive(Clone, Copy)]
enum FontRole {
    Hero,
    HeroSm,
    Val,
    ValSm,
    Label,
    Micro,
    MicroCjk,
}

struct OsdTextEngine {
    scale_key: u32,
    hdc: HDC,
    dib: HBITMAP,
    old_bmp: *mut c_void,
    old_font: *mut c_void,
    bits: *mut u8,
    dib_w: u32,
    dib_h: u32,
    font_hero: HFONT,
    font_hero_sm: HFONT,
    font_val: HFONT,
    font_val_sm: HFONT,
    font_lbl: HFONT,
    font_micro: HFONT,
    font_micro_cjk: Option<HFONT>,
    arrow_glyph: &'static str,
    dot_glyph: &'static str,
    deg_glyph: &'static str,
}

impl OsdTextEngine {
    fn new(scale: f32) -> Option<Self> {
        const FW_NORMAL: i32 = 400;
        const FW_MEDIUM: i32 = 500;
        const FW_SEMIBOLD: i32 = 600;
        const FW_BOLD: i32 = 700;
        const DEFAULT_CHARSET_U32: u32 = 1;
        const OUT_TT_PRECIS_U32: u32 = 4;
        const CLIP_DEFAULT_PRECIS_U32: u32 = 0;
        const ANTIALIASED_QUALITY_U32: u32 = 4;
        const FF_SWISS_U32: u32 = 32;

        let dib_w = ((320.0 * scale).ceil() as u32).clamp(224, 768);
        let dib_h = ((48.0 * scale).ceil() as u32).clamp(32, 112);

        let make_font = |face: &str, px: f32, weight: i32| -> HFONT {
            let mut w: Vec<u16> = face.encode_utf16().collect();
            w.push(0);
            unsafe {
                CreateFontW(
                    -(px.round().max(8.0) as i32),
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
                    biHeight: -(dib_h as i32),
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

            let pick_face = |chain: &[&'static str]| -> &'static str {
                for &face in chain {
                    let hf = make_font(face, 12.0 * scale, FW_MEDIUM);
                    if !hf.is_null() {
                        let ok = font_covers(hdc, hf, ASCII_PROBE);
                        DeleteObject(hf);
                        if ok {
                            return face;
                        }
                    }
                }
                "Segoe UI"
            };

            let hero_face = pick_face(HERO_FONT_CHAIN);
            let ui_face = pick_face(UI_FONT_CHAIN);
            let mono_face = pick_face(MONO_FONT_CHAIN);

            let font_hero = make_font(hero_face, 20.5 * scale, FW_BOLD);
            let font_hero_sm = make_font(hero_face, 17.0 * scale, FW_BOLD);
            let font_val = make_font(mono_face, 11.2 * scale, FW_NORMAL);
            let font_val_sm = make_font(mono_face, 10.0 * scale, FW_NORMAL);
            let font_lbl = make_font(ui_face, 10.0 * scale, FW_SEMIBOLD);
            let font_micro = make_font(mono_face, 9.0 * scale, FW_NORMAL);
            let font_micro_cjk = CJK_MICRO_FONT_CHAIN.iter().find_map(|&face| {
                let hf = make_font(face, 9.2 * scale, FW_NORMAL);
                if hf.is_null() {
                    return None;
                }
                if font_covers(hdc, hf, OSD_CJK_HINT_PROBE) && font_covers(hdc, hf, "F10Shift+") {
                    Some(hf)
                } else {
                    DeleteObject(hf);
                    None
                }
            });

            // Verify crisp Unicode symbols with automatic ASCII fallbacks (zero tofu!).
            let arrow_glyph = if font_covers(hdc, font_val_sm, "→") && font_covers(hdc, font_lbl, "→") {
                "→"
            } else {
                "->"
            };
            let dot_glyph = if font_covers(hdc, font_val_sm, "·") && font_covers(hdc, font_val, "·")
            {
                "·"
            } else {
                "|"
            };
            let deg_glyph = if font_covers(hdc, font_val_sm, "°") && font_covers(hdc, font_val, "°")
            {
                "°"
            } else {
                "C"
            };

            let old_font = SelectObject(hdc, font_val);
            Some(Self {
                scale_key: (scale * 100.0).round() as u32,
                hdc,
                dib,
                old_bmp,
                old_font,
                bits: bits_void.cast::<u8>(),
                dib_w,
                dib_h,
                font_hero,
                font_hero_sm,
                font_val,
                font_val_sm,
                font_lbl,
                font_micro,
                font_micro_cjk,
                arrow_glyph,
                dot_glyph,
                deg_glyph,
            })
        }
    }

    #[inline]
    fn font(&self, role: FontRole) -> HFONT {
        match role {
            FontRole::Hero => self.font_hero,
            FontRole::HeroSm => self.font_hero_sm,
            FontRole::Val => self.font_val,
            FontRole::ValSm => self.font_val_sm,
            FontRole::Label => self.font_lbl,
            FontRole::Micro => self.font_micro,
            FontRole::MicroCjk => self.font_micro_cjk.unwrap_or(self.font_micro),
        }
    }

    fn measure(&self, role: FontRole, text: &str) -> (i32, i32) {
        if text.is_empty() {
            return (0, 0);
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut sz = SIZE { cx: 0, cy: 0 };
        unsafe {
            SelectObject(self.hdc, self.font(role));
            GetTextExtentPoint32W(self.hdc, wide.as_ptr(), wide.len() as i32, &mut sz);
        }
        (sz.cx, sz.cy)
    }

    fn draw_text(
        &self,
        canvas: &mut PremulCanvas,
        role: FontRole,
        text: &str,
        dst_x: i32,
        dst_y: i32,
        max_w: i32,
        col: Rgba,
    ) -> i32 {
        if text.is_empty() || max_w <= 2 {
            return 0;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        let (tw, th) = self.measure(role, text);
        let rw = (tw + 2).min(self.dib_w as i32).min(max_w);
        let rh = (th + 2).min(self.dib_h as i32);
        if rw <= 0 || rh <= 0 {
            return 0;
        }
        unsafe {
            let stride = (self.dib_w as usize) * 4;
            let clear_bytes = (rw as usize) * 4;
            for row in 0..(rh as usize) {
                std::ptr::write_bytes(self.bits.add(row * stride), 0, clear_bytes);
            }
            SelectObject(self.hdc, self.font(role));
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
        tw
    }

    fn draw_right(
        &self,
        canvas: &mut PremulCanvas,
        role: FontRole,
        text: &str,
        right_x: i32,
        dst_y: i32,
        max_w: i32,
        col: Rgba,
    ) -> i32 {
        let (tw, _) = self.measure(role, text);
        let draw_w = tw.min(max_w);
        self.draw_text(canvas, role, text, right_x - draw_w, dst_y, max_w, col);
        draw_w
    }
}

impl Drop for OsdTextEngine {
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
                self.font_hero,
                self.font_hero_sm,
                self.font_val,
                self.font_val_sm,
                self.font_lbl,
                self.font_micro,
            ] {
                if !f.is_null() {
                    DeleteObject(f);
                }
            }
            if let Some(fc) = self.font_micro_cjk {
                if !fc.is_null() {
                    DeleteObject(fc);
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

thread_local! {
    static CACHED_GDI: RefCell<Option<OsdTextEngine>> = const { RefCell::new(None) };
}

fn with_text_engine<R>(scale: f32, f: impl FnOnce(Option<&OsdTextEngine>) -> R) -> R {
    let want_key = (scale * 100.0).round() as u32;
    CACHED_GDI.with(|cell| {
        let mut guard = cell.borrow_mut();
        let need_new = guard.as_ref().is_none_or(|g| g.scale_key != want_key);
        if need_new {
            *guard = OsdTextEngine::new(scale);
        }
        f(guard.as_ref())
    })
}

// =============================================================================
// 4. Semantic Colors & Shared Micro-Widgets (Bars, Pills, Sparklines)
// =============================================================================

const COL_WHITE: Rgba = Rgba::new(244, 247, 251, 0.96);
const COL_SUB: Rgba = Rgba::new(210, 220, 232, 0.86);
const COL_MUTED: Rgba = Rgba::new(152, 166, 184, 0.78);
const COL_EMERALD: Rgba = Rgba::new(46, 229, 157, 1.0);
const COL_EMERALD_SOFT: Rgba = Rgba::new(110, 231, 183, 0.96);
const COL_AMBER: Rgba = Rgba::new(251, 191, 36, 1.0);
const COL_ROSE: Rgba = Rgba::new(251, 113, 133, 1.0);
const COL_SKY: Rgba = Rgba::new(56, 189, 248, 1.0);
const COL_SKY_SOFT: Rgba = Rgba::new(125, 211, 252, 0.95);
const COL_VIOLET: Rgba = Rgba::new(167, 139, 250, 1.0);
const COL_BLUE: Rgba = Rgba::new(96, 165, 250, 1.0);
const COL_TRACK: Rgba = Rgba::new(255, 255, 255, 0.11);

#[inline]
fn fps_health_color(avg_ms: Option<f64>) -> Rgba {
    match avg_ms {
        Some(ms) if ms <= 16.75 => COL_EMERALD,
        Some(ms) if ms <= 26.0 => COL_AMBER,
        Some(_) => COL_ROSE,
        None => COL_SKY,
    }
}

#[inline]
fn vram_bar_color(pct: f32) -> Rgba {
    if pct >= 88.0 {
        COL_ROSE
    } else if pct >= 74.0 {
        COL_AMBER
    } else {
        COL_EMERALD
    }
}

#[inline]
fn temp_color(c: i32) -> Rgba {
    if c >= 78 {
        COL_ROSE
    } else if c >= 70 {
        COL_AMBER
    } else {
        COL_EMERALD_SOFT
    }
}

fn fg_short_tag_and_mult(fg: &FrameGenOsdSnapshot) -> (&'static str, u32) {
    if fg.dlssg_shown > 0 {
        ("DLSSG", fg.dlssg_shown)
    } else if fg.xefg_shown > 0 {
        ("XeFG", fg.xefg_shown)
    } else {
        let tag = match fg.ver_major {
            4..=9 => "FG4",
            3 => "FG3",
            _ => "FG",
        };
        (tag, 2)
    }
}

fn draw_micro_bar(
    canvas: &mut PremulCanvas,
    x0: f32,
    y0: f32,
    w: f32,
    h: f32,
    pct: Option<f32>,
    c_left: Rgba,
    c_right: Option<Rgba>,
) {
    let r = h * 0.5;
    canvas.fill_rounded_rect(x0, y0, x0 + w, y0 + h, r, COL_TRACK);
    if let Some(p) = pct {
        let frac = (p / 100.0).clamp(0.0, 1.0);
        let fill_w = (w * frac).max(if frac > 0.01 { h } else { 0.0 });
        if fill_w > 0.25 {
            if let Some(cr) = c_right {
                canvas.fill_rounded_rect_hgrad(x0, y0, x0 + fill_w, y0 + h, r, c_left, cr);
            } else {
                canvas.fill_rounded_rect(x0, y0, x0 + fill_w, y0 + h, r, c_left);
            }
        }
    }
}

fn draw_pill_chip(
    canvas: &mut PremulCanvas,
    gdi: Option<&OsdTextEngine>,
    text: &str,
    right_x: Option<f32>,
    left_x: Option<f32>,
    y0: f32,
    h: f32,
    s: f32,
    bg: Rgba,
    border: Rgba,
    fg: Rgba,
) -> f32 {
    let pad_x = 5.5 * s;
    let (tw, th) = gdi
        .map(|g| g.measure(FontRole::Micro, text))
        .unwrap_or(((text.len() as i32) * (5.2 * s) as i32, (10.0 * s) as i32));
    let w = (tw as f32 + pad_x * 2.0).max(26.0 * s);
    let x0 = match (left_x, right_x) {
        (Some(lx), _) => lx,
        (None, Some(rx)) => rx - w,
        (None, None) => 0.0,
    };
    let r = h * 0.5;
    canvas.fill_rounded_rect(x0, y0, x0 + w, y0 + h, r, bg);
    canvas.stroke_rounded_rect(x0, y0, x0 + w, y0 + h, r, (0.9 * s).max(0.8), border);
    if let Some(g) = gdi {
        let tx = (x0 + (w - tw as f32) * 0.5).round() as i32;
        let ty = (y0 + (h - th as f32) * 0.5 - 0.3 * s).round() as i32;
        g.draw_text(canvas, FontRole::Micro, text, tx, ty, tw + 4, fg);
    }
    w
}

/// Renders an antialiased frame-time sparkline (optional dual GPU-busy overlay) with
/// `16.7ms` and `33.3ms` dashed reference guides, soft under-curve fill, and rose spike dots.
#[allow(clippy::too_many_arguments)]
fn draw_sparkline(
    canvas: &mut PremulCanvas,
    gdi: Option<&OsdTextEngine>,
    x0: f32,
    y0: f32,
    w: f32,
    h: f32,
    s: f32,
    frames_ms: &[f32],
    gpu_busy_ms: &[f32],
    dual: bool,
    primary_col: Rgba,
    secondary_col: Rgba,
) {
    let r = 5.0 * s;
    canvas.fill_rounded_rect(x0, y0, x0 + w, y0 + h, r, Rgba::new(4, 6, 10, 0.44));
    canvas.stroke_rounded_rect(
        x0,
        y0,
        x0 + w,
        y0 + h,
        r,
        (0.85 * s).max(0.8),
        Rgba::new(255, 255, 255, 0.08),
    );

    let pad_y = 2.5 * s;
    let plot_h = (h - pad_y * 2.0).max(8.0);
    let max_ms = 42.0f32;
    let ms_to_y = |ms: f32| -> f32 {
        let frac = (ms / max_ms).clamp(0.0, 1.0);
        y0 + h - pad_y - frac * plot_h
    };

    // 33.3ms & 16.7ms dashed reference lines
    let y33 = ms_to_y(33.33);
    let y16 = ms_to_y(16.67);
    canvas.draw_dashed_hline(
        x0 + 2.0 * s,
        x0 + w - 2.0 * s,
        y33,
        3.0 * s,
        3.0 * s,
        COL_ROSE.with_alpha(0.38),
    );
    canvas.draw_dashed_hline(
        x0 + 2.0 * s,
        x0 + w - 2.0 * s,
        y16,
        3.0 * s,
        3.0 * s,
        COL_EMERALD.with_alpha(0.30),
    );

    let n = frames_ms.len();
    if n >= 2 {
        let gx0 = x0 + 2.5 * s;
        let gw = (w - 5.0 * s).max(4.0);
        let step_x = gw / ((n - 1) as f32);

        // Soft translucent vertical fill under the primary frame-time curve
        let ix0 = gx0.ceil() as i32;
        let ix1 = (gx0 + gw).floor() as i32;
        let bot_y = (y0 + h - 1.5 * s).floor() as i32;
        for px in ix0..=ix1 {
            let fx = ((px as f32 + 0.5 - gx0) / gw).clamp(0.0, 1.0) * ((n - 1) as f32);
            let i0 = (fx.floor() as usize).min(n - 1);
            let i1 = (i0 + 1).min(n - 1);
            let frac = fx - (i0 as f32);
            let ms = frames_ms[i0] + (frames_ms[i1] - frames_ms[i0]) * frac;
            let curve_y = ms_to_y(ms);
            let iy_top = curve_y.ceil() as i32;
            let span_y = (bot_y - iy_top).max(1) as f32;
            for py in iy_top..=bot_y {
                let t = ((py - iy_top) as f32 / span_y).clamp(0.0, 1.0);
                let a = 0.22 * (1.0 - t);
                if a > 0.006 {
                    canvas.blend_px(px, py, primary_col.with_alpha(a), 1.0);
                }
            }
        }

        // Secondary GPU-busy polyline (Detailed dual-track mode)
        let line_t = (1.45 * s).clamp(1.2, 2.2);
        if dual && gpu_busy_ms.len() >= 2 {
            let gn = gpu_busy_ms.len();
            let g_step = gw / ((gn - 1) as f32);
            for i in 1..gn {
                let p0 = (gx0 + ((i - 1) as f32) * g_step, ms_to_y(gpu_busy_ms[i - 1]));
                let p1 = (gx0 + (i as f32) * g_step, ms_to_y(gpu_busy_ms[i]));
                canvas.stroke_segment(p0, p1, (1.25 * s).clamp(1.0, 1.9), secondary_col.with_alpha(0.90));
            }
        }

        // Primary total frame-time polyline
        for i in 1..n {
            let p0 = (gx0 + ((i - 1) as f32) * step_x, ms_to_y(frames_ms[i - 1]));
            let p1 = (gx0 + (i as f32) * step_x, ms_to_y(frames_ms[i]));
            canvas.stroke_segment(p0, p1, line_t, primary_col);
        }

        // Highlight >33.3ms stutter spikes with crisp coral-rose dots
        let dot_r = (2.0 * s).clamp(1.6, 3.0);
        for (i, &ms) in frames_ms.iter().enumerate() {
            if ms > 33.3 {
                let cx = gx0 + (i as f32) * step_x;
                let cy = ms_to_y(ms);
                canvas.fill_circle(cx, cy, dot_r, COL_ROSE);
            }
        }
    }

    // Subtle right-aligned guide ticks ("33" / "16.7"), kept cleanly above the 16.7ms line.
    if let Some(g) = gdi {
        let rx = (x0 + w - 3.5 * s).round() as i32;
        let (_, mh) = g.measure(FontRole::Micro, "33");
        let y33_txt = ((y33 - mh as f32 * 0.55).max(y0 + 1.0 * s)).round() as i32;
        let y16_txt = ((y16 - mh as f32 - 0.5 * s).max(y33_txt as f32 + mh as f32 * 0.82)).round() as i32;
        g.draw_right(canvas, FontRole::Micro, "33", rx, y33_txt, 24, COL_ROSE.with_alpha(0.66));
        g.draw_right(canvas, FontRole::Micro, "16.7", rx, y16_txt, 30, COL_EMERALD.with_alpha(0.64));
    }
}

// =============================================================================
// 5. Resolution Scaling & 3-Tier Narrow Aero Layout Rasterizer
// =============================================================================

/// Smooth sub-linear DPI scale:
/// - 1080p -> 1.00x
/// - 1440p -> 1.205x (crisp, never bloated like old 2x bitmap font)
/// - 2160p -> 1.57x
#[inline]
pub fn compute_osd_scale(screen_h: u32) -> f32 {
    if screen_h == 0 {
        return 1.0;
    }
    ((screen_h as f32) / 1080.0).powf(0.65).clamp(0.82, 1.75)
}

fn fmt_fps_u32(fps: Option<f64>) -> String {
    match fps {
        Some(f) if f.is_finite() => format!("{}", f.round().clamp(0.0, 9999.0) as u32),
        _ => "--".to_string(),
    }
}

fn fmt_ms_1(ms: Option<f64>) -> String {
    match ms {
        Some(m) if m.is_finite() => format!("{m:.1}"),
        _ => "--".to_string(),
    }
}

fn draw_hero_fps_row(
    canvas: &mut PremulCanvas,
    gdi: Option<&OsdTextEngine>,
    ix0: f32,
    ix1: f32,
    y0: f32,
    row_h: f32,
    s: f32,
    hero_role: FontRole,
    fs: &FrameWindowStats,
    fg: &FrameGenOsdSnapshot,
) {
    let health = fps_health_color(fs.avg_frame_ms_05s);
    let cy = y0 + row_h * 0.5;
    let dot_r = (2.7 * s).clamp(2.2, 4.5);
    canvas.draw_status_dot(ix0 + dot_r + 1.0 * s, cy, dot_r, health);

    let text_x = (ix0 + dot_r * 2.0 + 6.0 * s).round() as i32;
    let Some(g) = gdi else { return };

    if fg.active {
        let (tag, mult) = fg_short_tag_and_mult(fg);
        let nat_s = fmt_fps_u32(fs.fps_05s);
        let disp_fps = fg
            .display_fps_05s
            .or_else(|| fs.fps_05s.map(|f| f * f64::from(mult)));
        let disp_s = fmt_fps_u32(disp_fps);

        let (_, hh) = g.measure(hero_role, "88");
        let hy = (cy - hh as f32 * 0.5 - 0.5 * s).round() as i32;

        let mut cx = text_x;
        let w_nat = g.draw_text(canvas, hero_role, &nat_s, cx, hy, 56, COL_WHITE);
        cx += w_nat + (1.5 * s).round() as i32;
        let (_, ah) = g.measure(FontRole::ValSm, g.arrow_glyph);
        let ay = (cy - ah as f32 * 0.5).round() as i32;
        let w_arr = g.draw_text(canvas, FontRole::ValSm, g.arrow_glyph, cx, ay, 20, COL_MUTED);
        cx += w_arr + (1.5 * s).round() as i32;
        let _ = g.draw_text(canvas, hero_role, &disp_s, cx, hy, 64, health);

        // Right-aligned compact FG badge chip (`FG4 x2` / `DLSSG x3`)
        let badge = format!("{tag} x{mult}");
        let pill_h = (14.5 * s).round();
        let pill_y = cy - pill_h * 0.5;
        draw_pill_chip(
            canvas,
            Some(g),
            &badge,
            Some(ix1),
            None,
            pill_y,
            pill_h,
            s,
            COL_EMERALD.with_alpha(0.16),
            COL_EMERALD.with_alpha(0.36),
            COL_EMERALD_SOFT,
        );
    } else {
        let fps_s = fmt_fps_u32(fs.fps_05s);
        let (_, hh) = g.measure(hero_role, "88");
        let hy = (cy - hh as f32 * 0.5 - 0.5 * s).round() as i32;
        let w_fps = g.draw_text(canvas, hero_role, &fps_s, text_x, hy, 68, health);

        let (_, lh) = g.measure(FontRole::Label, "FPS");
        let ly = (hy + hh - lh - (1.8 * s).round() as i32).max(hy);
        g.draw_text(
            canvas,
            FontRole::Label,
            "FPS",
            text_x + w_fps + (3.0 * s).round() as i32,
            ly,
            34,
            COL_MUTED,
        );

        let ms_txt = format!("{} ms", fmt_ms_1(fs.avg_frame_ms_05s));
        let (_, vh) = g.measure(FontRole::Val, &ms_txt);
        let vy = (cy - vh as f32 * 0.5 + 0.5 * s).round() as i32;
        g.draw_right(canvas, FontRole::Val, &ms_txt, ix1.round() as i32, vy, 76, COL_WHITE);
    }
}

/// Rasterizes the narrow Aero smoked-glass OSD for the requested mode and screen dimensions.
/// Pure CPU function — zero D3D12 dependency, fully unit-testable at any resolution.
pub fn rasterize_aero_osd(
    mode: OsdMode,
    fs: &FrameWindowStats,
    hw: &HardwareTelemetry,
    pipe: &PipelineOsdSnapshot,
    screen_w: u32,
    screen_h: u32,
) -> (PremulCanvas, OsdRectPx) {
    let s = compute_osd_scale(screen_h);
    let scale_pct = (s * 100.0).round() as u32;
    if screen_w == 0 || screen_h == 0 {
        return (
            PremulCanvas::new(1, 1),
            OsdRectPx {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
                scale_pct,
            },
        );
    }

    let pad_s = (6.0 * s).round();
    let pad_x = (10.0 * s).round();
    let pad_y = match mode {
        OsdMode::Compact => (7.0 * s).round(),
        OsdMode::Standard | OsdMode::Detailed => (8.5 * s).round(),
    };

    // Ultra-narrow logical card widths (<= 10.5% of 1440p width even in Detailed!)
    let card_w_log: f32 = match mode {
        OsdMode::Compact => {
            if pipe.fg.active {
                192.0
            } else {
                178.0
            }
        }
        OsdMode::Standard => 194.0,
        OsdMode::Detailed => 212.0,
    };
    let card_w = (card_w_log * s).round();

    let has_fg_row = mode == OsdMode::Detailed && pipe.fg.active;
    let footer_h_log: f32 = 17.5;
    let card_h_log: f32 = match mode {
        OsdMode::Compact => 46.0 + footer_h_log,
        OsdMode::Standard => 182.0 + footer_h_log,
        OsdMode::Detailed => {
            if has_fg_row {
                245.0 + footer_h_log
            } else {
                231.5 + footer_h_log
            }
        }
    };
    let card_h = (card_h_log * s).round();

    let tex_w = ((card_w + pad_s * 2.0).ceil() as u32).clamp(32, screen_w);
    let tex_h = ((card_h + pad_s * 2.0).ceil() as u32).clamp(32, screen_h);

    let margin = (14.0 * s).round() as i32;
    // Anchor cleanly at top-left corner (leaves right side to Keybind HUD and bottom-left to radar).
    let card_screen_x0 = margin.min((screen_w as i32 - card_w as i32).max(0));
    let card_screen_y0 = margin.min((screen_h as i32 - card_h as i32).max(0));
    let panel_x = (card_screen_x0 - pad_s as i32).max(0);
    let panel_y = (card_screen_y0 - pad_s as i32).max(0);

    let mut canvas = PremulCanvas::new(tex_w, tex_h);
    let x0 = (card_screen_x0 - panel_x) as f32;
    let y0 = (card_screen_y0 - panel_y) as f32;
    let x1 = (x0 + card_w).min(tex_w as f32 - 1.0);
    let y1 = (y0 + card_h).min(tex_h as f32 - 1.0);

    let corner_r = match mode {
        OsdMode::Compact => 11.0 * s,
        OsdMode::Standard | OsdMode::Detailed => 10.0 * s,
    };
    canvas.draw_aero_card(x0, y0, x1, y1, corner_r, s);

    let ix0 = x0 + pad_x;
    let ix1 = x1 - pad_x;
    let inner_w = (ix1 - ix0).max(20.0);

    with_text_engine(s, |gdi| {
        let dot_sym = gdi.map_or("|", |g| g.dot_glyph);
        let deg_sym = gdi.map_or("C", |g| g.deg_glyph);

        match mode {
            OsdMode::Compact => {
                let row1_h = 19.0 * s;
                draw_hero_fps_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    y0 + pad_y - 1.0 * s,
                    row1_h,
                    s,
                    FontRole::HeroSm,
                    fs,
                    &pipe.fg,
                );

                if let Some(g) = gdi {
                    let row2_y = (y0 + pad_y + row1_h + 2.0 * s).round() as i32;
                    let low1_s = fmt_ms_1(fs.low1_ms_30s);
                    let left_txt = if pipe.fg.active {
                        format!(
                            "{}ms {dot_sym} 1%L {low1_s}",
                            fmt_ms_1(fs.avg_frame_ms_05s)
                        )
                    } else {
                        format!("1%L {low1_s}ms")
                    };
                    g.draw_text(
                        &mut canvas,
                        FontRole::ValSm,
                        &left_txt,
                        ix0.round() as i32,
                        row2_y,
                        (inner_w * 0.72) as i32,
                        COL_SUB,
                    );

                    let gt_col = if fs.gt_33_3_count_30s > 0 {
                        COL_ROSE
                    } else {
                        COL_MUTED
                    };
                    let gt_txt = format!(">33 {}", fs.gt_33_3_count_30s);
                    g.draw_right(
                        &mut canvas,
                        FontRole::ValSm,
                        &gt_txt,
                        ix1.round() as i32,
                        row2_y,
                        (inner_w * 0.36) as i32,
                        gt_col,
                    );
                }
            }

            OsdMode::Standard => {
                let mut cy = y0 + pad_y;
                let hero_h = 21.0 * s;
                draw_hero_fps_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    hero_h,
                    s,
                    FontRole::Hero,
                    fs,
                    &pipe.fg,
                );
                cy += hero_h + 2.0 * s;

                // Sub-row: 1% low & >33.3ms stutter count (plus native frame ms when FG active)
                if let Some(g) = gdi {
                    let low1_s = fmt_ms_1(fs.low1_ms_30s);
                    let left_txt = if pipe.fg.active {
                        format!(
                            "{}ms {dot_sym} 1%L {low1_s}",
                            fmt_ms_1(fs.avg_frame_ms_05s)
                        )
                    } else {
                        format!("1%L {low1_s} ms")
                    };
                    g.draw_text(
                        &mut canvas,
                        FontRole::ValSm,
                        &left_txt,
                        ix0.round() as i32,
                        cy.round() as i32,
                        (inner_w * 0.68) as i32,
                        COL_SUB,
                    );
                    let gt_col = if fs.gt_33_3_count_30s > 0 {
                        COL_ROSE
                    } else {
                        COL_MUTED
                    };
                    let gt_txt = if pipe.fg.active {
                        format!(">33 {}", fs.gt_33_3_count_30s)
                    } else {
                        format!(">33.3 {}", fs.gt_33_3_count_30s)
                    };
                    g.draw_right(
                        &mut canvas,
                        FontRole::ValSm,
                        &gt_txt,
                        ix1.round() as i32,
                        cy.round() as i32,
                        (inner_w * 0.40) as i32,
                        gt_col,
                    );
                }
                cy += 13.5 * s;

                // Live Frame-Time Sparkline
                let spark_h = 30.0 * s;
                let health = fps_health_color(fs.avg_frame_ms_05s);
                draw_sparkline(
                    &mut canvas,
                    gdi,
                    ix0,
                    cy,
                    inner_w,
                    spark_h,
                    s,
                    &fs.spark_frame_ms,
                    &fs.spark_gpu_busy_ms,
                    false,
                    health,
                    COL_EMERALD,
                );
                cy += spark_h + 6.5 * s;

                // Hairline divider
                canvas.draw_hairline_divider(ix0, ix1, cy);
                cy += 6.5 * s;

                // Narrow vertical subsystem stack (GPU, VRAM, CPU, RAM)
                let bar_h = (3.0 * s).clamp(2.5, 4.5);
                let row_step = 23.0 * s;

                // 1) GPU
                let gpu_pct_f = hw.gpu_util_pct.map(|p| p.clamp(0.0, 100.0) as f32).or_else(|| {
                    match (fs.gpu_busy_ms_05s, fs.avg_frame_ms_05s) {
                        (Some(b), Some(a)) if a > 0.1 => Some(((b / a) * 100.0).clamp(0.0, 100.0) as f32),
                        _ => None,
                    }
                });
                let gpu_val = build_gpu_standard_str(hw, fs, dot_sym, deg_sym);
                let gpu_temp_col = hw.gpu_temp_c.map(temp_color).unwrap_or(COL_WHITE);
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    bar_h,
                    s,
                    "GPU",
                    &gpu_val,
                    if hw.gpu_temp_c.is_some_and(|t| t >= 78) {
                        gpu_temp_col
                    } else {
                        COL_WHITE
                    },
                    gpu_pct_f,
                    COL_SKY,
                    None,
                );
                cy += row_step;

                // 2) VRAM
                let (vram_val, vram_pct) = match (hw.vram_used_gb, hw.vram_budget_gb) {
                    (Some(u), Some(b)) if b > 0.01 => (
                        format!("{u:.1} / {b:.1} GB"),
                        Some(((u / b) * 100.0).clamp(0.0, 100.0) as f32),
                    ),
                    _ => ("-- / -- GB".to_string(), None),
                };
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    bar_h,
                    s,
                    "VRAM",
                    &vram_val,
                    COL_WHITE,
                    vram_pct,
                    vram_bar_color(vram_pct.unwrap_or(0.0)),
                    None,
                );
                cy += row_step;

                // 3) CPU
                let (cpu_val, cpu_pct) = match hw.cpu_util_pct {
                    Some(p) => (
                        format!("{}%", p.round().clamp(0.0, 100.0) as u32),
                        Some(p.clamp(0.0, 100.0) as f32),
                    ),
                    None => ("--%".to_string(), None),
                };
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    bar_h,
                    s,
                    "CPU",
                    &cpu_val,
                    COL_WHITE,
                    cpu_pct,
                    COL_VIOLET,
                    None,
                );
                cy += row_step;

                // 4) RAM
                let (ram_val, ram_pct) = match (hw.ram_used_gb, hw.ram_total_gb) {
                    (Some(u), Some(t)) if t > 0.01 => (
                        format!("{u:.1} / {t:.1} GB"),
                        Some(((u / t) * 100.0).clamp(0.0, 100.0) as f32),
                    ),
                    _ => ("-- / -- GB".to_string(), None),
                };
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    bar_h,
                    s,
                    "RAM",
                    &ram_val,
                    COL_WHITE,
                    ram_pct,
                    COL_BLUE,
                    None,
                );
            }

            OsdMode::Detailed => {
                let mut cy = y0 + pad_y;
                let hero_h = 21.0 * s;
                draw_hero_fps_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    hero_h,
                    s,
                    FontRole::Hero,
                    fs,
                    &pipe.fg,
                );
                cy += hero_h + 2.0 * s;

                // Row 2: 1% low & 0.1% low & >33.3ms count
                if let Some(g) = gdi {
                    let low1_s = fmt_ms_1(fs.low1_ms_30s);
                    let low01_s = fmt_ms_1(fs.low01_ms_30s);
                    let left_txt = format!("1%L {low1_s} {dot_sym} 0.1% {low01_s}");
                    g.draw_text(
                        &mut canvas,
                        FontRole::ValSm,
                        &left_txt,
                        ix0.round() as i32,
                        cy.round() as i32,
                        (inner_w * 0.74) as i32,
                        COL_SUB,
                    );
                    let gt_col = if fs.gt_33_3_count_30s > 0 {
                        COL_ROSE
                    } else {
                        COL_MUTED
                    };
                    let gt_txt = format!(">33 {}", fs.gt_33_3_count_30s);
                    g.draw_right(
                        &mut canvas,
                        FontRole::ValSm,
                        &gt_txt,
                        ix1.round() as i32,
                        cy.round() as i32,
                        (inner_w * 0.30) as i32,
                        gt_col,
                    );
                }
                cy += 13.0 * s;

                // Row 3: Dual-track sparkline legend (Frame ms vs GPU Busy ms + GPU share %)
                if let Some(g) = gdi {
                    let leg_y = cy.round() as i32;
                    let swatch_y = cy + 4.8 * s;
                    canvas.fill_rounded_rect(
                        ix0,
                        swatch_y,
                        ix0 + 7.0 * s,
                        swatch_y + 2.0 * s,
                        1.0,
                        COL_SKY,
                    );
                    let frame_leg = format!("Frame {}ms", fmt_ms_1(fs.avg_frame_ms_05s));
                    g.draw_text(
                        &mut canvas,
                        FontRole::Micro,
                        &frame_leg,
                        (ix0 + 9.5 * s).round() as i32,
                        leg_y,
                        (inner_w * 0.50) as i32,
                        COL_SUB,
                    );

                    let gpu_leg = match (fs.gpu_busy_ms_05s, fs.avg_frame_ms_05s) {
                        (Some(b), Some(a)) if a > 0.1 => {
                            let share = ((b / a) * 100.0).round().clamp(0.0, 100.0) as u32;
                            format!("GPU {b:.1}ms ({share}%)")
                        }
                        (Some(b), None) => format!("GPU {b:.1}ms"),
                        _ => "GPU --ms".to_string(),
                    };
                    let gw = g.draw_right(
                        &mut canvas,
                        FontRole::Micro,
                        &gpu_leg,
                        ix1.round() as i32,
                        leg_y,
                        (inner_w * 0.52) as i32,
                        COL_EMERALD_SOFT,
                    );
                    let sx = ix1 - gw as f32 - 9.5 * s;
                    if sx > ix0 + 72.0 * s {
                        canvas.fill_rounded_rect(
                            sx,
                            swatch_y,
                            sx + 7.0 * s,
                            swatch_y + 2.0 * s,
                            1.0,
                            COL_EMERALD,
                        );
                    }
                }
                cy += 11.5 * s;

                // Dual-track Sparkline
                let spark_h = 37.0 * s;
                draw_sparkline(
                    &mut canvas,
                    gdi,
                    ix0,
                    cy,
                    inner_w,
                    spark_h,
                    s,
                    &fs.spark_frame_ms,
                    &fs.spark_gpu_busy_ms,
                    true,
                    COL_SKY,
                    COL_EMERALD,
                );
                cy += spark_h + 6.5 * s;

                // Hairline divider 1
                canvas.draw_hairline_divider(ix0, ix1, cy);
                cy += 6.0 * s;

                let bar_h = (3.0 * s).clamp(2.5, 4.5);
                let row_step = 22.5 * s;

                // 1) GPU (util % + temp + clock + power)
                let gpu_pct_f = hw.gpu_util_pct.map(|p| p.clamp(0.0, 100.0) as f32).or_else(|| {
                    match (fs.gpu_busy_ms_05s, fs.avg_frame_ms_05s) {
                        (Some(b), Some(a)) if a > 0.1 => Some(((b / a) * 100.0).clamp(0.0, 100.0) as f32),
                        _ => None,
                    }
                });
                let gpu_lbl = match hw.gpu_util_pct {
                    Some(p) => format!("GPU {}%", p.round().clamp(0.0, 100.0) as u32),
                    None => "GPU".to_string(),
                };
                let gpu_right = build_gpu_detailed_str(hw, fs, dot_sym, deg_sym);
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    bar_h,
                    s,
                    &gpu_lbl,
                    &gpu_right,
                    hw.gpu_temp_c
                        .filter(|&t| t >= 78)
                        .map(temp_color)
                        .unwrap_or(COL_WHITE),
                    gpu_pct_f,
                    COL_SKY,
                    Some(COL_EMERALD),
                );
                cy += row_step;

                // 2) VRAM (local + optional shared non-local)
                let (vram_right, vram_pct) = match (hw.vram_used_gb, hw.vram_budget_gb) {
                    (Some(u), Some(b)) if b > 0.01 => {
                        let txt = match hw.vram_shared_gb {
                            Some(sh) if sh >= 0.1 => format!("{u:.1}/{b:.1}G +{sh:.1}S"),
                            _ => format!("{u:.1} / {b:.1} GB"),
                        };
                        (txt, Some(((u / b) * 100.0).clamp(0.0, 100.0) as f32))
                    }
                    _ => ("-- / -- GB".to_string(), None),
                };
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix1,
                    cy,
                    bar_h,
                    s,
                    "VRAM",
                    &vram_right,
                    COL_WHITE,
                    vram_pct,
                    vram_bar_color(vram_pct.unwrap_or(0.0)),
                    None,
                );
                cy += row_step;

                // 3) CPU + RAM twin side-by-side compact row (saves vertical height cleanly!)
                let split_gap = 8.0 * s;
                let left_w = ((inner_w - split_gap) * 0.44).round();
                let right_x0 = ix0 + left_w + split_gap;
                let (cpu_txt, cpu_pct) = match hw.cpu_util_pct {
                    Some(p) => (
                        format!("{}%", p.round().clamp(0.0, 100.0) as u32),
                        Some(p.clamp(0.0, 100.0) as f32),
                    ),
                    None => ("--%".to_string(), None),
                };
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    ix0,
                    ix0 + left_w,
                    cy,
                    bar_h,
                    s,
                    "CPU",
                    &cpu_txt,
                    COL_WHITE,
                    cpu_pct,
                    COL_VIOLET,
                    None,
                );
                let (ram_txt, ram_pct) = match (hw.ram_used_gb, hw.ram_total_gb) {
                    (Some(u), Some(t)) if t > 0.01 => (
                        format!("{u:.1}/{t:.0}G"),
                        Some(((u / t) * 100.0).clamp(0.0, 100.0) as f32),
                    ),
                    _ => ("--/--G".to_string(), None),
                };
                draw_metric_bar_row(
                    &mut canvas,
                    gdi,
                    right_x0,
                    ix1,
                    cy,
                    bar_h,
                    s,
                    "RAM",
                    &ram_txt,
                    COL_WHITE,
                    ram_pct,
                    COL_BLUE,
                    None,
                );
                cy += row_step - 1.5 * s;

                // Hairline divider 2
                canvas.draw_hairline_divider(ix0, ix1, cy);
                cy += 6.0 * s;

                // Pipeline & Diagnostic stack (split cleanly into narrow rows!)
                let p_step = 13.5 * s;
                if let Some(g) = gdi {
                    // UPSC row
                    let up_txt = if pipe.upscale_tag.is_empty() {
                        "TAA2 100%".to_string()
                    } else {
                        pipe.upscale_tag.clone()
                    };
                    g.draw_text(
                        &mut canvas,
                        FontRole::Label,
                        "UPSC",
                        ix0.round() as i32,
                        cy.round() as i32,
                        42,
                        COL_MUTED,
                    );
                    g.draw_right(
                        &mut canvas,
                        FontRole::ValSm,
                        &up_txt,
                        ix1.round() as i32,
                        cy.round() as i32,
                        (inner_w - 38.0 * s) as i32,
                        COL_SKY_SOFT,
                    );
                    cy += p_step;

                    // RES row (dedicated row so render->output resolution NEVER bloats width)
                    let res_txt = pipe.res_path.replace("->", g.arrow_glyph);
                    g.draw_text(
                        &mut canvas,
                        FontRole::Label,
                        "RES",
                        ix0.round() as i32,
                        cy.round() as i32,
                        36,
                        COL_MUTED,
                    );
                    g.draw_right(
                        &mut canvas,
                        FontRole::ValSm,
                        &res_txt,
                        ix1.round() as i32,
                        cy.round() as i32,
                        (inner_w - 32.0 * s) as i32,
                        COL_SUB,
                    );
                    cy += p_step;

                    // Optional FG diagnostics row
                    if pipe.fg.active {
                        let fg_txt = format_fg_detail_str(&pipe.fg, dot_sym);
                        let fg_err = pipe.fg.dlssg_status != 0 || pipe.fg.xefg_status < 0;
                        g.draw_text(
                            &mut canvas,
                            FontRole::Label,
                            "FG",
                            ix0.round() as i32,
                            cy.round() as i32,
                            28,
                            COL_MUTED,
                        );
                        g.draw_right(
                            &mut canvas,
                            FontRole::ValSm,
                            &fg_txt,
                            ix1.round() as i32,
                            cy.round() as i32,
                            (inner_w - 24.0 * s) as i32,
                            if fg_err { COL_ROSE } else { COL_EMERALD_SOFT },
                        );
                        cy += p_step;
                    }
                }

                // Footer pill badges: Low-Latency (left) + PSO fresh compile counter (right)
                let pill_h = (15.0 * s).round();
                let pill_y = cy + 2.5 * s;
                let lat_active = !pipe.low_latency.is_empty()
                    && !pipe.low_latency.eq_ignore_ascii_case("off")
                    && !pipe.low_latency.eq_ignore_ascii_case("lat off");
                let lat_label = if pipe.low_latency.is_empty() {
                    "LAT Off".to_string()
                } else {
                    pipe.low_latency.clone()
                };
                draw_pill_chip(
                    &mut canvas,
                    gdi,
                    &lat_label,
                    None,
                    Some(ix0),
                    pill_y,
                    pill_h,
                    s,
                    if lat_active {
                        COL_SKY.with_alpha(0.14)
                    } else {
                        Rgba::new(255, 255, 255, 0.07)
                    },
                    if lat_active {
                        COL_SKY.with_alpha(0.32)
                    } else {
                        Rgba::new(255, 255, 255, 0.14)
                    },
                    if lat_active { COL_SKY_SOFT } else { COL_MUTED },
                );

                let pso_txt = format!("PSO {}", pipe.fg_fresh_pso);
                let pso_ok = pipe.fg_fresh_pso == 0;
                draw_pill_chip(
                    &mut canvas,
                    gdi,
                    &pso_txt,
                    Some(ix1),
                    None,
                    pill_y,
                    pill_h,
                    s,
                    if pso_ok {
                        COL_EMERALD.with_alpha(0.14)
                    } else {
                        COL_AMBER.with_alpha(0.18)
                    },
                    if pso_ok {
                        COL_EMERALD.with_alpha(0.32)
                    } else {
                        COL_AMBER.with_alpha(0.42)
                    },
                    if pso_ok { COL_EMERALD_SOFT } else { COL_AMBER },
                );
            }
        }

        // Subtle hotkey hint footer across all 3 tiers (`F10 开关` | `Shift+F10 切档`)
        let div_y = y1 - (18.5 * s).round();
        canvas.draw_hairline_divider(ix0, ix1, div_y);
        if let Some(g) = gdi {
            let use_zh = crate::overlay_is_zh_hans() && g.font_micro_cjk.is_some();
            let (role, left_hint, right_hint) = if use_zh {
                (FontRole::MicroCjk, "F10 开关", "Shift+F10 切档")
            } else {
                (FontRole::Micro, "F10 Toggle", "Shift+F10 Mode")
            };
            let hy = (div_y + 3.5 * s).round() as i32;
            let hint_col = COL_MUTED.with_alpha(0.76);
            g.draw_text(
                &mut canvas,
                role,
                left_hint,
                ix0.round() as i32,
                hy,
                (inner_w * 0.48) as i32,
                hint_col,
            );
            g.draw_right(
                &mut canvas,
                role,
                right_hint,
                ix1.round() as i32,
                hy,
                (inner_w * 0.56) as i32,
                hint_col,
            );
        }
    });

    (
        canvas,
        OsdRectPx {
            x0: panel_x,
            y0: panel_y,
            x1: panel_x + tex_w as i32,
            y1: panel_y + tex_h as i32,
            scale_pct,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_metric_bar_row(
    canvas: &mut PremulCanvas,
    gdi: Option<&OsdTextEngine>,
    x0: f32,
    x1: f32,
    y0: f32,
    bar_h: f32,
    s: f32,
    label: &str,
    value: &str,
    val_col: Rgba,
    pct: Option<f32>,
    bar_left: Rgba,
    bar_right: Option<Rgba>,
) {
    let w = (x1 - x0).max(16.0);
    if let Some(g) = gdi {
        let iy = y0.round() as i32;
        let lw = g.draw_text(
            canvas,
            FontRole::Label,
            label,
            x0.round() as i32,
            iy,
            (w * 0.45) as i32,
            COL_MUTED,
        );
        let max_vw = (w as i32 - lw - (4.0 * s) as i32).max(24);
        g.draw_right(
            canvas,
            FontRole::ValSm,
            value,
            x1.round() as i32,
            iy,
            max_vw,
            val_col,
        );
    }
    let bar_y = y0 + 13.0 * s;
    draw_micro_bar(canvas, x0, bar_y, w, bar_h, pct, bar_left, bar_right);
}

fn build_gpu_standard_str(
    hw: &HardwareTelemetry,
    fs: &FrameWindowStats,
    dot_sym: &str,
    deg_sym: &str,
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if let Some(p) = hw.gpu_util_pct {
        parts.push(format!("{}%", p.round().clamp(0.0, 100.0) as u32));
    }
    if let Some(b) = fs.gpu_busy_ms_05s {
        parts.push(format!("{b:.1}ms"));
    }
    if let Some(t) = hw.gpu_temp_c {
        if deg_sym == "°" {
            parts.push(format!("{t}°C"));
        } else {
            parts.push(format!("{t}C"));
        }
    }
    if parts.is_empty() {
        "--%".to_string()
    } else {
        parts.join(&format!(" {dot_sym} "))
    }
}

fn build_gpu_detailed_str(
    hw: &HardwareTelemetry,
    fs: &FrameWindowStats,
    dot_sym: &str,
    deg_sym: &str,
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    if let Some(t) = hw.gpu_temp_c {
        if deg_sym == "°" {
            parts.push(format!("{t}°C"));
        } else {
            parts.push(format!("{t}C"));
        }
    }
    if let Some(c) = hw.gpu_clk_mhz {
        parts.push(format!("{c}MHz"));
    }
    if let Some(p) = hw.gpu_pwr_w {
        parts.push(format!("{p}W"));
    }
    if parts.is_empty() {
        match fs.gpu_busy_ms_05s {
            Some(b) => format!("busy {b:.1}ms"),
            None => "--".to_string(),
        }
    } else {
        parts.join(&format!(" {dot_sym} "))
    }
}

fn format_fg_detail_str(fg: &FrameGenOsdSnapshot, dot_sym: &str) -> String {
    if fg.dlssg_shown > 0 {
        let avg = if fg.dlssg_shown_avg > 0.0 {
            format!("{:.2}x", fg.dlssg_shown_avg)
        } else {
            "--".to_string()
        };
        let st = if fg.dlssg_status == 0 {
            "OK".to_string()
        } else {
            format!("E{:x}", fg.dlssg_status)
        };
        format!("gen {} {dot_sym} {avg} {st}", fg.generated_frames)
    } else if fg.xefg_shown > 0 {
        let avg = if fg.xefg_shown_avg > 0.0 {
            format!("{:.2}x", fg.xefg_shown_avg)
        } else {
            "--".to_string()
        };
        let st = if fg.xefg_status == 0 {
            "OK".to_string()
        } else if fg.xefg_status > 0 {
            format!("W{}", fg.xefg_status)
        } else {
            format!("E{}", fg.xefg_status)
        };
        format!("gen {} {dot_sym} {avg} {st}", fg.generated_frames)
    } else {
        format!(
            "gen {} {dot_sym} {:.1}/{:.1}ms",
            fg.generated_frames, fg.last_dispatch_ms, fg.last_pacing_err_ms
        )
    }
}

// =============================================================================
// 6. Optional Minimal Uncompressed PNG Dumper (Tests Only, Zero External Crates)
// =============================================================================

#[cfg(test)]
pub(crate) fn write_rgba_png_test_only(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    fn adler32(data: &[u8]) -> u32 {
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in data {
            s1 = (s1 + b as u32) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        (s2 << 16) | s1
    }
    fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        let c = crc32(&out[start..]);
        out.extend_from_slice(&c.to_be_bytes());
    }

    let mut raw = Vec::with_capacity((h as usize) * (1 + (w as usize) * 4));
    for y in 0..(h as usize) {
        raw.push(0); // filter type None
        let row = &rgba[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
        raw.extend_from_slice(row);
    }

    // Stored zlib stream (RFC 1950 + stored DEFLATE blocks) — zero extra deps!
    let mut z = Vec::with_capacity(raw.len() + 64);
    z.push(0x78);
    z.push(0x01);
    let mut pos = 0usize;
    while pos < raw.len() {
        let take = (raw.len() - pos).min(65535);
        let is_last = pos + take >= raw.len();
        z.push(u8::from(is_last));
        let len = take as u16;
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(&raw[pos..pos + take]);
        pos += take;
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(z.len() + 128);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &z);
    push_chunk(&mut png, b"IEND", &[]);
    let _ = std::fs::write(path, png);
}
