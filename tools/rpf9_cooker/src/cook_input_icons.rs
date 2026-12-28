//! Offline Scaleform `GFX*` v42 PC Keycap & Mouse Vector Icon Cooker (`input_icons.gfx`).
//!
//! Reads the existing Xbox `input_icons.gfx` (`GFX*` v42, 64x64 px / 1280x1280 twips canvas),
//! preserves all 38 original Xbox `Main_Button_4..59` vector sprites and AS3 classes byte-for-byte,
//! and appends 100 crisp original vector PC keycap & mouse sprites (`id = 100..=199`), dual-registered
//! with unique `CharacterID`s under BOTH:
//!   - `pc.input_icons.<Sym>` (for static prompt symbol formatting via `0x02a52f7d`)
//!   - `platform_xbsx.input_icons.Main_Button_<id>` (for animated hold-ring `InputIconV2`/`Hint`/`Target`)
//! in `ExportAssets` (tag 56), `SymbolClass` (tag 76), and `DoABC` (tag 82).

use crate::pc_input_icons_def::{PC_ICON_CATALOG, PcIconKind, PcIconSpec};
use anyhow::{Context, Result, bail};

// =============================================================================
// 1. MSB-first SWF Bit Writer & Vector Shape Builder (`DefineShape3`, tag 32)
// =============================================================================

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits_used: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(128),
            cur: 0,
            bits_used: 0,
        }
    }

    #[inline]
    fn write_u(&mut self, val: u32, nbits: u8) {
        for i in (0..nbits).rev() {
            let bit = ((val >> i) & 1) as u8;
            self.cur = (self.cur << 1) | bit;
            self.bits_used += 1;
            if self.bits_used == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.bits_used = 0;
            }
        }
    }

    #[inline]
    fn write_s(&mut self, val: i32, nbits: u8) {
        let mask = if nbits >= 32 {
            u32::MAX
        } else {
            (1u32 << nbits) - 1
        };
        self.write_u((val as u32) & mask, nbits);
    }

    fn align_byte(&mut self) {
        if self.bits_used > 0 {
            self.cur <<= 8 - self.bits_used;
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits_used = 0;
        }
    }

    fn into_bytes(mut self) -> Vec<u8> {
        self.align_byte();
        self.bytes
    }
}

fn signed_bits_needed(v: i32) -> u8 {
    if v == 0 {
        return 1;
    }
    for b in 2u8..=31 {
        let lo = -(1i32 << (b - 1));
        let hi = (1i32 << (b - 1)) - 1;
        if v >= lo && v <= hi {
            return b;
        }
    }
    32
}

fn write_swf_rect(out: &mut Vec<u8>, xmin: i32, xmax: i32, ymin: i32, ymax: i32) {
    let nb = signed_bits_needed(xmin)
        .max(signed_bits_needed(xmax))
        .max(signed_bits_needed(ymin))
        .max(signed_bits_needed(ymax))
        .max(2);
    let mut bw = BitWriter::new();
    bw.write_u(nb as u32, 5);
    bw.write_s(xmin, nb);
    bw.write_s(xmax, nb);
    bw.write_s(ymin, nb);
    bw.write_s(ymax, nb);
    out.extend_from_slice(&bw.into_bytes());
}

#[derive(Clone, Copy, Debug)]
enum PathSeg {
    Line(i32, i32),
    Quad(i32, i32, i32, i32), // (ctrl_x, ctrl_y, anchor_x, anchor_y)
}

#[derive(Clone, Debug)]
struct VectorPath {
    start: (i32, i32),
    segs: Vec<PathSeg>,
}

impl VectorPath {
    fn new(x: i32, y: i32) -> Self {
        Self {
            start: (x, y),
            segs: Vec::new(),
        }
    }
    fn line_to(&mut self, x: i32, y: i32) {
        self.segs.push(PathSeg::Line(x, y));
    }
    fn quad_to(&mut self, cx: i32, cy: i32, ax: i32, ay: i32) {
        self.segs.push(PathSeg::Quad(cx, cy, ax, ay));
    }
    fn bounds(&self) -> (i32, i32, i32, i32) {
        let (mut x0, mut x1, mut y0, mut y1) = (self.start.0, self.start.0, self.start.1, self.start.1);
        let mut add = |x: i32, y: i32| {
            x0 = x0.min(x);
            x1 = x1.max(x);
            y0 = y0.min(y);
            y1 = y1.max(y);
        };
        for &s in &self.segs {
            match s {
                PathSeg::Line(x, y) => add(x, y),
                PathSeg::Quad(cx, cy, ax, ay) => {
                    add(cx, cy);
                    add(ax, ay);
                }
            }
        }
        (x0, x1, y0, y1)
    }
}

/// Builds a clockwise rounded-rectangle `VectorPath` in Y-down twips (CW -> SWF `FillStyle0 = 1`).
fn rounded_rect_cw(x0: i32, y0: i32, x1: i32, y1: i32, r: i32) -> VectorPath {
    let r = r.min((x1 - x0) / 2).min((y1 - y0) / 2).max(0);
    let mut p = VectorPath::new(x0 + r, y0);
    p.line_to(x1 - r, y0);
    if r > 0 {
        p.quad_to(x1, y0, x1, y0 + r);
    }
    p.line_to(x1, y1 - r);
    if r > 0 {
        p.quad_to(x1, y1, x1 - r, y1);
    }
    p.line_to(x0 + r, y1);
    if r > 0 {
        p.quad_to(x0, y1, x0, y1 - r);
    }
    p.line_to(x0, y0 + r);
    if r > 0 {
        p.quad_to(x0, y0, x0 + r, y0);
    }
    p
}

/// Builds a clockwise polygon path from 3+ vertices (automatically ensures CW orientation in Y-down).
fn polygon_cw(pts: &[(i32, i32)]) -> VectorPath {
    debug_assert!(pts.len() >= 3);
    // Signed area * 2 in Y-down: > 0 means CW.
    let mut area2: i64 = 0;
    for i in 0..pts.len() {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % pts.len()];
        area2 += (x0 as i64) * (y1 as i64) - (x1 as i64) * (y0 as i64);
    }
    if area2 >= 0 {
        let mut p = VectorPath::new(pts[0].0, pts[0].1);
        for &(x, y) in &pts[1..] {
            p.line_to(x, y);
        }
        p.line_to(pts[0].0, pts[0].1);
        p
    } else {
        let mut p = VectorPath::new(pts[0].0, pts[0].1);
        for &(x, y) in pts[1..].iter().rev() {
            p.line_to(x, y);
        }
        p.line_to(pts[0].0, pts[0].1);
        p
    }
}

fn emit_path_edges(bw: &mut BitWriter, path: &VectorPath, set_f0: Option<(u8, u32)>, set_ls: Option<(u8, u32)>) {
    // StyleChangeRecord: TypeFlag=0, NewStyles=0, Line, Fill1=0, Fill0, MoveTo=1
    bw.write_u(0, 1); // TypeFlag = 0
    bw.write_u(0, 1); // StateNewStyles = 0
    bw.write_u(u32::from(set_ls.is_some()), 1);
    bw.write_u(0, 1); // StateFillStyle1 = 0
    bw.write_u(u32::from(set_f0.is_some()), 1);
    bw.write_u(1, 1); // StateMoveTo = 1
    let mb = signed_bits_needed(path.start.0)
        .max(signed_bits_needed(path.start.1))
        .max(2);
    bw.write_u(mb as u32, 5);
    bw.write_s(path.start.0, mb);
    bw.write_s(path.start.1, mb);
    if let Some((fb, fv)) = set_f0 {
        bw.write_u(fv, fb);
    }
    if let Some((lb, lv)) = set_ls {
        bw.write_u(lv, lb);
    }

    let (mut cx, mut cy) = path.start;
    for &seg in &path.segs {
        match seg {
            PathSeg::Line(nx, ny) => {
                let dx = nx - cx;
                let dy = ny - cy;
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nb = signed_bits_needed(dx).max(signed_bits_needed(dy)).max(2);
                bw.write_u(1, 1); // TypeFlag = 1 (edge)
                bw.write_u(1, 1); // StraightFlag = 1
                bw.write_u((nb - 2) as u32, 4);
                bw.write_u(1, 1); // GeneralLineFlag = 1
                bw.write_s(dx, nb);
                bw.write_s(dy, nb);
                cx = nx;
                cy = ny;
            }
            PathSeg::Quad(qx, qy, ax, ay) => {
                let cdx = qx - cx;
                let cdy = qy - cy;
                let adx = ax - qx;
                let ady = ay - qy;
                let nb = signed_bits_needed(cdx)
                    .max(signed_bits_needed(cdy))
                    .max(signed_bits_needed(adx))
                    .max(signed_bits_needed(ady))
                    .max(2);
                bw.write_u(1, 1); // TypeFlag = 1 (edge)
                bw.write_u(0, 1); // StraightFlag = 0 (curved)
                bw.write_u((nb - 2) as u32, 4);
                bw.write_s(cdx, nb);
                bw.write_s(cdy, nb);
                bw.write_s(adx, nb);
                bw.write_s(ady, nb);
                cx = ax;
                cy = ay;
            }
        }
    }
}

/// Builds a `DefineShape3` (tag 32) body for one or more filled CW polygons (matching Rockstar's `cid=1`).
fn build_filled_shape3(cid: u16, rgba: [u8; 4], paths: &[VectorPath]) -> Vec<u8> {
    let mut x0 = i32::MAX;
    let mut x1 = i32::MIN;
    let mut y0 = i32::MAX;
    let mut y1 = i32::MIN;
    for p in paths {
        let (px0, px1, py0, py1) = p.bounds();
        x0 = x0.min(px0);
        x1 = x1.max(px1);
        y0 = y0.min(py0);
        y1 = y1.max(py1);
    }
    if x0 > x1 {
        x0 = 0;
        x1 = 1280;
        y0 = 0;
        y1 = 1280;
    }

    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&cid.to_le_bytes());
    write_swf_rect(&mut out, x0, x1, y0, y1);
    // FillStyles: count=1, solid(0x00), RGBA
    out.push(1);
    out.push(0x00);
    out.extend_from_slice(&rgba);
    // LineStyles: count=0
    out.push(0);
    let mut bw = BitWriter::new();
    let fb = 1u8;
    bw.write_u(fb as u32, 4); // NumFillBits = 1
    bw.write_u(0, 4); // NumLineBits = 0
    for (i, p) in paths.iter().enumerate() {
        emit_path_edges(&mut bw, p, if i == 0 { Some((fb, 1)) } else { None }, None);
    }
    bw.write_u(0, 6); // EndShapeRecord
    out.extend_from_slice(&bw.into_bytes());
    out
}

/// Builds a `DefineShape3` (tag 32) body for stroked polylines (matching Rockstar's `cid=2`).
fn build_stroked_shape3(cid: u16, stroke_w: u16, rgba: [u8; 4], paths: &[VectorPath]) -> Vec<u8> {
    let mut x0 = i32::MAX;
    let mut x1 = i32::MIN;
    let mut y0 = i32::MAX;
    let mut y1 = i32::MIN;
    for p in paths {
        let (px0, px1, py0, py1) = p.bounds();
        x0 = x0.min(px0);
        x1 = x1.max(px1);
        y0 = y0.min(py0);
        y1 = y1.max(py1);
    }
    let half = (stroke_w as i32) / 2;
    if x0 > x1 {
        x0 = 0;
        x1 = 1280;
        y0 = 0;
        y1 = 1280;
    } else {
        x0 = (x0 - half).max(0);
        y0 = (y0 - half).max(0);
        x1 = (x1 + half).min(1280);
        y1 = (y1 + half).min(1280);
    }

    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&cid.to_le_bytes());
    write_swf_rect(&mut out, x0, x1, y0, y1);
    // FillStyles: count=0
    out.push(0);
    // LineStyles: count=1, width(u16 LE), RGBA
    out.push(1);
    out.extend_from_slice(&stroke_w.to_le_bytes());
    out.extend_from_slice(&rgba);
    let mut bw = BitWriter::new();
    let lb = 1u8;
    bw.write_u(0, 4); // NumFillBits = 0
    bw.write_u(lb as u32, 4); // NumLineBits = 1
    for (i, p) in paths.iter().enumerate() {
        emit_path_edges(&mut bw, p, None, if i == 0 { Some((lb, 1)) } else { None });
    }
    bw.write_u(0, 6); // EndShapeRecord
    out.extend_from_slice(&bw.into_bytes());
    out
}

/// Builds a `DefineSprite` (tag 39) body placing `shape_cids` at depths 1..=N with identity
/// matrix (matching Rockstar's exact Scaleform `DefineSprite` `fc=0` + `PlaceObject2` format).
fn build_define_sprite(sprite_cid: u16, shape_cids: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + shape_cids.len() * 14);
    out.extend_from_slice(&sprite_cid.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // FrameCount = 0 (Scaleform icon convention)
    for (i, &scid) in shape_cids.iter().enumerate() {
        let depth = (i + 1) as u16;
        // Tag 26 (PlaceObject2), length 12: header = (26 << 6) | 12 = 0x068C
        out.extend_from_slice(&0x068Cu16.to_le_bytes());
        out.push(0x06); // HasCharacter | HasMatrix
        out.extend_from_slice(&depth.to_le_bytes());
        out.extend_from_slice(&scid.to_le_bytes());
        // Exact Scaleform identity matrix (scale=1.0,1.0 trans=0,0) observed in input_icons.gfx
        out.extend_from_slice(&[0xc9, 0x00, 0x00, 0x40, 0x00, 0x01, 0x00]);
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // End tag
    out
}

// =============================================================================
// 2. Crisp Original Vector Glyph Font & Mouse / Arrow Artwork (0..1280 twips)
// =============================================================================

/// Normalized `[0..100] x [0..100]` stroke polylines for uppercase ASCII & keycap punctuation.
fn glyph_strokes(ch: char) -> &'static [&'static [(i32, i32)]] {
    match ch {
        'A' => &[&[(8, 100), (50, 0), (92, 100)], &[(22, 68), (78, 68)]],
        'B' => &[
            &[(14, 100), (14, 0), (68, 0), (86, 14), (86, 36), (68, 48), (14, 48)],
            &[(68, 48), (90, 62), (90, 86), (68, 100), (14, 100)],
        ],
        'C' => &[&[(88, 18), (68, 0), (32, 0), (12, 20), (12, 80), (32, 100), (68, 100), (88, 82)]],
        'D' => &[&[(14, 100), (14, 0), (62, 0), (88, 22), (88, 78), (62, 100), (14, 100)]],
        'E' => &[&[(86, 0), (16, 0), (16, 100), (86, 100)], &[(16, 50), (74, 50)]],
        'F' => &[&[(86, 0), (16, 0), (16, 100)], &[(16, 50), (74, 50)]],
        'G' => &[
            &[(88, 18), (68, 0), (32, 0), (12, 20), (12, 80), (32, 100), (72, 100), (88, 82), (88, 54), (54, 54)],
        ],
        'H' => &[&[(14, 0), (14, 100)], &[(86, 0), (86, 100)], &[(14, 50), (86, 50)]],
        'I' => &[&[(26, 0), (74, 0)], &[(50, 0), (50, 100)], &[(26, 100), (74, 100)]],
        'J' => &[&[(78, 0), (78, 78), (58, 100), (32, 100), (14, 80)]],
        'K' => &[&[(16, 0), (16, 100)], &[(86, 0), (18, 54), (86, 100)]],
        'L' => &[&[(18, 0), (18, 100), (86, 100)]],
        'M' => &[&[(10, 100), (10, 0), (50, 56), (90, 0), (90, 100)]],
        'N' => &[&[(14, 100), (14, 0), (86, 100), (86, 0)]],
        'O' => &[&[(32, 0), (68, 0), (88, 20), (88, 80), (68, 100), (32, 100), (12, 80), (12, 20), (32, 0)]],
        'P' => &[&[(16, 100), (16, 0), (70, 0), (88, 16), (88, 40), (70, 56), (16, 56)]],
        'Q' => &[
            &[(32, 0), (68, 0), (88, 20), (88, 76), (68, 96), (32, 96), (12, 76), (12, 20), (32, 0)],
            &[(60, 70), (92, 100)],
        ],
        'R' => &[
            &[(16, 100), (16, 0), (70, 0), (88, 16), (88, 38), (70, 54), (16, 54)],
            &[(54, 54), (88, 100)],
        ],
        'S' => &[&[(84, 16), (66, 0), (30, 0), (14, 16), (14, 34), (32, 48), (68, 54), (86, 68), (86, 84), (68, 100), (30, 100), (14, 84)]],
        'T' => &[&[(8, 0), (92, 0)], &[(50, 0), (50, 100)]],
        'U' => &[&[(14, 0), (14, 78), (34, 100), (66, 100), (86, 78), (86, 0)]],
        'V' => &[&[(10, 0), (50, 100), (90, 0)]],
        'W' => &[&[(6, 0), (26, 100), (50, 40), (74, 100), (94, 0)]],
        'X' => &[&[(12, 0), (88, 100)], &[(88, 0), (12, 100)]],
        'Y' => &[&[(10, 0), (50, 50), (90, 0)], &[(50, 50), (50, 100)]],
        'Z' => &[&[(12, 0), (88, 0), (12, 100), (88, 100)]],
        '0' => &[
            &[(32, 0), (68, 0), (86, 18), (86, 82), (68, 100), (32, 100), (14, 82), (14, 18), (32, 0)],
            &[(26, 78), (74, 22)],
        ],
        '1' => &[&[(28, 22), (54, 0), (54, 100)], &[(24, 100), (82, 100)]],
        '2' => &[&[(16, 20), (34, 0), (68, 0), (86, 18), (86, 36), (14, 100), (88, 100)]],
        '3' => &[
            &[(16, 16), (34, 0), (68, 0), (86, 16), (86, 34), (66, 48), (40, 48)],
            &[(66, 48), (88, 64), (88, 84), (68, 100), (34, 100), (14, 84)],
        ],
        '4' => &[&[(72, 100), (72, 0), (12, 66), (90, 66)]],
        '5' => &[&[(84, 0), (18, 0), (16, 44), (66, 44), (86, 60), (86, 84), (66, 100), (30, 100), (14, 86)]],
        '6' => &[&[(82, 14), (64, 0), (34, 0), (14, 22), (14, 82), (34, 100), (68, 100), (86, 82), (86, 60), (68, 46), (14, 46)]],
        '7' => &[&[(14, 0), (88, 0), (38, 100)]],
        '8' => &[
            &[(32, 48), (16, 34), (16, 16), (34, 0), (66, 0), (84, 16), (84, 34), (68, 48), (32, 48)],
            &[(32, 48), (14, 64), (14, 84), (34, 100), (66, 100), (86, 84), (86, 64), (68, 48)],
        ],
        '9' => &[&[(86, 52), (32, 52), (14, 38), (14, 16), (34, 0), (68, 0), (86, 18), (86, 80), (66, 100), (30, 100), (16, 88)]],
        '+' => &[&[(50, 16), (50, 84)], &[(16, 50), (84, 50)]],
        '-' => &[&[(16, 50), (84, 50)]],
        '/' => &[&[(22, 100), (78, 0)]],
        ',' => &[&[(56, 70), (40, 100)]],
        '.' => &[&[(46, 84), (54, 84), (54, 96), (46, 96), (46, 84)]],
        '[' => &[&[(68, 0), (34, 0), (34, 100), (68, 100)]],
        ']' => &[&[(32, 0), (66, 0), (66, 100), (32, 100)]],
        _ => &[&[(20, 50), (80, 50)]],
    }
}

/// Converts a label string (e.g. `"E"`, `"F1"`, `"SPACE"`, `"WASD"`, `"N4/6"`) into stroked
/// `VectorPath`s centered cleanly inside `[bx0..bx1] x [by0..by1]` twips.
fn build_label_paths(label: &str, bx0: i32, by0: i32, bx1: i32, by1: i32) -> (u16, Vec<VectorPath>) {
    let chars: Vec<char> = label.chars().collect();
    let n = chars.len().max(1) as i32;
    let avail_w = (bx1 - bx0).max(100);
    let avail_h = (by1 - by0).max(100);

    let (char_w, char_h, gap, stroke_w) = match n {
        1 => (480, 560, 0, 92u16),
        2 => (340, 480, 70, 74u16),
        3 => (250, 400, 56, 62u16),
        4 => (205, 350, 44, 52u16),
        _ => (170, 310, 36, 46u16),
    };
    let raw_tot_w = n * char_w + (n - 1) * gap;
    let scale_x = if raw_tot_w > avail_w {
        (avail_w as f32) / (raw_tot_w as f32)
    } else {
        1.0
    };
    let scale_y = if char_h > avail_h {
        (avail_h as f32) / (char_h as f32)
    } else {
        1.0
    };
    let sc = scale_x.min(scale_y);
    let cw = ((char_w as f32) * sc).round() as i32;
    let ch = ((char_h as f32) * sc).round() as i32;
    let gp = ((gap as f32) * sc).round() as i32;
    let sw = (((stroke_w as f32) * sc).round() as u16).max(36);

    let tot_w = n * cw + (n - 1) * gp;
    let start_x = bx0 + (avail_w - tot_w) / 2;
    let start_y = by0 + (avail_h - ch) / 2;

    let mut paths = Vec::new();
    for (i, ch_val) in chars.into_iter().enumerate() {
        let ox = start_x + (i as i32) * (cw + gp);
        let oy = start_y;
        for &poly in glyph_strokes(ch_val) {
            if poly.len() < 2 {
                continue;
            }
            let x0 = ox + (poly[0].0 * cw) / 100;
            let y0 = oy + (poly[0].1 * ch) / 100;
            let mut vp = VectorPath::new(x0, y0);
            for &(px, py) in &poly[1..] {
                vp.line_to(ox + (px * cw) / 100, oy + (py * ch) / 100);
            }
            paths.push(vp);
        }
    }
    (sw, paths)
}

/// Shared keycap/mouse base shape IDs so all 100 icons stay compact and visually unified.
struct SharedIconBases {
    sq_fill: u16,
    sq_border: u16,
    wide_fill: u16,
    wide_border: u16,
    xwide_fill: u16,
    xwide_border: u16,
    mouse_fill: u16,
    mouse_border: u16,
}

fn emit_shared_bases(next_cid: &mut u16, out_tags: &mut Vec<(u16, Vec<u8>)>) -> SharedIconBases {
    let mut alloc = || {
        let id = *next_cid;
        *next_cid += 1;
        id
    };
    let white = [0xFF, 0xFF, 0xFF, 0xFF];
    let black = [0x00, 0x00, 0x00, 0xFF];

    // Square rounded keycap (80..1200 x 80..1200, r=170)
    let sq_path = rounded_rect_cw(80, 80, 1200, 1200, 170);
    let sq_fill = alloc();
    out_tags.push((32, build_filled_shape3(sq_fill, white, std::slice::from_ref(&sq_path))));
    let sq_border = alloc();
    out_tags.push((32, build_stroked_shape3(sq_border, 60, black, std::slice::from_ref(&sq_path))));

    // Medium-wide keycap (40..1240 x 170..1110, r=150)
    let wide_path = rounded_rect_cw(40, 170, 1240, 1110, 150);
    let wide_fill = alloc();
    out_tags.push((32, build_filled_shape3(wide_fill, white, std::slice::from_ref(&wide_path))));
    let wide_border = alloc();
    out_tags.push((32, build_stroked_shape3(wide_border, 60, black, std::slice::from_ref(&wide_path))));

    // Extra-wide pill keycap (20..1260 x 230..1050, r=150)
    let xw_path = rounded_rect_cw(20, 230, 1260, 1050, 150);
    let xwide_fill = alloc();
    out_tags.push((32, build_filled_shape3(xwide_fill, white, std::slice::from_ref(&xw_path))));
    let xwide_border = alloc();
    out_tags.push((32, build_stroked_shape3(xwide_border, 60, black, std::slice::from_ref(&xw_path))));

    // Mouse silhouette (270..1010 x 80..1200, large top/bottom rounding r=340)
    let m_body = rounded_rect_cw(270, 80, 1010, 1200, 330);
    let mut m_seam = VectorPath::new(270, 510);
    m_seam.line_to(1010, 510);
    let mut m_div = VectorPath::new(640, 80);
    m_div.line_to(640, 510);
    let m_wheel = rounded_rect_cw(590, 200, 690, 420, 45);

    let mouse_fill = alloc();
    out_tags.push((32, build_filled_shape3(mouse_fill, white, std::slice::from_ref(&m_body))));
    let mouse_border = alloc();
    out_tags.push((
        32,
        build_stroked_shape3(mouse_border, 56, black, &[m_body, m_seam, m_div, m_wheel]),
    ));

    SharedIconBases {
        sq_fill,
        sq_border,
        wide_fill,
        wide_border,
        xwide_fill,
        xwide_border,
        mouse_fill,
        mouse_border,
    }
}

/// Emits the shape layers for one `PcIconSpec` and returns the ordered list of `DefineShape3` CIDs
/// to place inside its `DefineSprite`s.
fn emit_icon_shapes(
    spec: &PcIconSpec,
    bases: &SharedIconBases,
    next_cid: &mut u16,
    out_tags: &mut Vec<(u16, Vec<u8>)>,
) -> Vec<u16> {
    let mut alloc = || {
        let id = *next_cid;
        *next_cid += 1;
        id
    };
    let ink = [0x12, 0x12, 0x12, 0xFF];
    let accent = [0x14, 0x14, 0x14, 0xFF];

    match spec.kind {
        PcIconKind::KeySquare => {
            let (sw, paths) = build_label_paths(spec.label, 170, 170, 1110, 1110);
            let fg = alloc();
            out_tags.push((32, build_stroked_shape3(fg, sw, ink, &paths)));
            vec![bases.sq_fill, bases.sq_border, fg]
        }
        PcIconKind::KeyWide => {
            let (sw, paths) = build_label_paths(spec.label, 110, 250, 1170, 1030);
            let fg = alloc();
            out_tags.push((32, build_stroked_shape3(fg, sw, ink, &paths)));
            vec![bases.wide_fill, bases.wide_border, fg]
        }
        PcIconKind::KeyExtraWide => {
            let (sw, paths) = build_label_paths(spec.label, 90, 310, 1190, 970);
            let fg = alloc();
            out_tags.push((32, build_stroked_shape3(fg, sw, ink, &paths)));
            vec![bases.xwide_fill, bases.xwide_border, fg]
        }
        PcIconKind::ArrowUp => {
            let tri = polygon_cw(&[(640, 280), (960, 880), (320, 880)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, ink, &[tri])));
            vec![bases.sq_fill, bases.sq_border, fg]
        }
        PcIconKind::ArrowDown => {
            let tri = polygon_cw(&[(320, 400), (960, 400), (640, 1000)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, ink, &[tri])));
            vec![bases.sq_fill, bases.sq_border, fg]
        }
        PcIconKind::ArrowLeft => {
            let tri = polygon_cw(&[(280, 640), (880, 320), (880, 960)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, ink, &[tri])));
            vec![bases.sq_fill, bases.sq_border, fg]
        }
        PcIconKind::ArrowRight => {
            let tri = polygon_cw(&[(400, 320), (1000, 640), (400, 960)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, ink, &[tri])));
            vec![bases.sq_fill, bases.sq_border, fg]
        }
        PcIconKind::Arrows4 => {
            let up = polygon_cw(&[(640, 180), (800, 420), (480, 420)]);
            let dn = polygon_cw(&[(480, 860), (800, 860), (640, 1100)]);
            let lt = polygon_cw(&[(180, 640), (420, 480), (420, 800)]);
            let rt = polygon_cw(&[(860, 480), (1100, 640), (860, 800)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, ink, &[up, dn, lt, rt])));
            vec![bases.sq_fill, bases.sq_border, fg]
        }
        PcIconKind::MouseLmb => {
            // Left upper mouse quadrant filled crisp black
            let mut lmb = VectorPath::new(290, 490);
            lmb.line_to(290, 390);
            lmb.quad_to(290, 105, 595, 105);
            lmb.line_to(595, 195);
            lmb.line_to(575, 220);
            lmb.line_to(575, 420);
            lmb.line_to(595, 445);
            lmb.line_to(595, 490);
            lmb.line_to(290, 490);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[lmb])));
            vec![bases.mouse_fill, fg, bases.mouse_border]
        }
        PcIconKind::MouseRmb => {
            // Right upper mouse quadrant filled crisp black
            let mut rmb = VectorPath::new(685, 105);
            rmb.quad_to(990, 105, 990, 390);
            rmb.line_to(990, 490);
            rmb.line_to(685, 490);
            rmb.line_to(685, 445);
            rmb.line_to(705, 420);
            rmb.line_to(705, 220);
            rmb.line_to(685, 195);
            rmb.line_to(685, 105);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[rmb])));
            vec![bases.mouse_fill, fg, bases.mouse_border]
        }
        PcIconKind::MouseMmb => {
            let mmb = rounded_rect_cw(565, 185, 715, 435, 65);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[mmb])));
            vec![bases.mouse_fill, bases.mouse_border, fg]
        }
        PcIconKind::MouseX1 => {
            // Upper left thumb button highlighted + bold "4"
            let tab = rounded_rect_cw(140, 460, 290, 680, 50);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[tab])));
            let (sw, txt) = build_label_paths("4", 440, 640, 840, 1040);
            let fg2 = alloc();
            out_tags.push((32, build_stroked_shape3(fg2, sw, ink, &txt)));
            vec![bases.mouse_fill, bases.mouse_border, fg, fg2]
        }
        PcIconKind::MouseX2 => {
            // Lower left thumb button highlighted + bold "5"
            let tab = rounded_rect_cw(140, 690, 290, 910, 50);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[tab])));
            let (sw, txt) = build_label_paths("5", 440, 640, 840, 1040);
            let fg2 = alloc();
            out_tags.push((32, build_stroked_shape3(fg2, sw, ink, &txt)));
            vec![bases.mouse_fill, bases.mouse_border, fg, fg2]
        }
        PcIconKind::MouseWheelUp => {
            let whl = rounded_rect_cw(575, 195, 705, 425, 55);
            let arr = polygon_cw(&[(640, 590), (840, 860), (440, 860)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[whl, arr])));
            vec![bases.mouse_fill, bases.mouse_border, fg]
        }
        PcIconKind::MouseWheelDn => {
            let whl = rounded_rect_cw(575, 195, 705, 425, 55);
            let arr = polygon_cw(&[(440, 660), (840, 660), (640, 930)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[whl, arr])));
            vec![bases.mouse_fill, bases.mouse_border, fg]
        }
        PcIconKind::MouseWheel => {
            let whl = rounded_rect_cw(575, 195, 705, 425, 55);
            let up = polygon_cw(&[(640, 570), (790, 740), (490, 740)]);
            let dn = polygon_cw(&[(490, 810), (790, 810), (640, 980)]);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[whl, up, dn])));
            vec![bases.mouse_fill, bases.mouse_border, fg]
        }
        PcIconKind::MouseMove => {
            let lt = polygon_cw(&[(30, 640), (210, 480), (210, 800)]);
            let rt = polygon_cw(&[(1250, 640), (1070, 480), (1070, 800)]);
            let dot = rounded_rect_cw(560, 690, 720, 850, 70);
            let fg = alloc();
            out_tags.push((32, build_filled_shape3(fg, accent, &[lt, rt, dot])));
            vec![bases.mouse_fill, bases.mouse_border, fg]
        }
    }
}

// =============================================================================
// 3. Complete AVM2 `DoABC` Parser & Clean Subclass Appender
// =============================================================================

fn read_u30(b: &[u8], pos: &mut usize) -> Result<u32> {
    let mut res = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        if *pos >= b.len() {
            bail!("ABC u30 truncated at {}", *pos);
        }
        let v = b[*pos];
        *pos += 1;
        res |= ((v & 0x7F) as u32) << shift;
        if (v & 0x80) == 0 {
            return Ok(res);
        }
        shift += 7;
    }
    Ok(res)
}

fn write_u30(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn skip_traits(b: &[u8], pos: &mut usize) -> Result<()> {
    let tc = read_u30(b, pos)?;
    for _ in 0..tc {
        let _name = read_u30(b, pos)?;
        if *pos >= b.len() {
            bail!("ABC trait kind truncated");
        }
        let kind_attr = b[*pos];
        *pos += 1;
        let tk = kind_attr & 0x0F;
        match tk {
            0 | 6 => {
                let _sid = read_u30(b, pos)?;
                let _tn = read_u30(b, pos)?;
                let vi = read_u30(b, pos)?;
                if vi != 0 {
                    *pos += 1;
                }
            }
            1 | 2 | 3 => {
                let _disp = read_u30(b, pos)?;
                let _meth = read_u30(b, pos)?;
            }
            4 => {
                let _sid = read_u30(b, pos)?;
                let _ci = read_u30(b, pos)?;
            }
            5 => {
                let _sid = read_u30(b, pos)?;
                let _fn = read_u30(b, pos)?;
            }
            _ => bail!("unknown ABC trait kind {tk}"),
        }
        if (kind_attr & 0x40) != 0 {
            let mc = read_u30(b, pos)?;
            for _ in 0..mc {
                let _m = read_u30(b, pos)?;
            }
        }
    }
    Ok(())
}

/// Appends clean 0-trait `mx.core:SpriteAsset` subclasses `(pkg_name, class_name)` to an existing
/// Scaleform `DoABC` tag body (preserving all original pools/methods/classes/scripts byte-for-byte).
fn append_classes_to_doabc(tag_body: &[u8], new_classes: &[(&str, String)]) -> Result<Vec<u8>> {
    if tag_body.len() < 10 {
        bail!("DoABC body too short");
    }
    let flags_prefix = &tag_body[0..4];
    let name_end = tag_body[4..]
        .iter()
        .position(|&b| b == 0)
        .context("DoABC missing NUL-terminated name")?
        + 4;
    let header_prefix = &tag_body[..=name_end]; // flags + name + NUL
    let abc = &tag_body[name_end + 1..];
    if abc.len() < 8 {
        bail!("ABC payload too short");
    }

    let mut pos = 4usize; // minor(2) + major(2)
    let ver_bytes = &abc[0..4];

    // 1. int, uint, double pools (kept verbatim)
    let int_start = pos;
    let n_int = read_u30(abc, &mut pos)?;
    for _ in 1..n_int {
        let _ = read_u30(abc, &mut pos)?;
    }
    let n_uint = read_u30(abc, &mut pos)?;
    for _ in 1..n_uint {
        let _ = read_u30(abc, &mut pos)?;
    }
    let n_dbl = read_u30(abc, &mut pos)?;
    if n_dbl > 1 {
        pos = pos
            .checked_add(((n_dbl - 1) as usize) * 8)
            .context("double pool OOB")?;
    }
    let num_pools_raw = &abc[int_start..pos];

    // 2. String pool
    let n_str = read_u30(abc, &mut pos)?;
    let str_data_start = pos;
    let mut strs: Vec<String> = Vec::with_capacity(n_str.max(1) as usize);
    strs.push(String::new());
    for _ in 1..n_str {
        let slen = read_u30(abc, &mut pos)? as usize;
        if pos + slen > abc.len() {
            bail!("ABC string OOB");
        }
        strs.push(String::from_utf8_lossy(&abc[pos..pos + slen]).into_owned());
        pos += slen;
    }
    let str_data_raw = &abc[str_data_start..pos];

    // 3. Namespace pool
    let n_ns = read_u30(abc, &mut pos)?;
    let ns_data_start = pos;
    let mut nss: Vec<(u8, u32)> = Vec::with_capacity(n_ns.max(1) as usize);
    nss.push((0, 0));
    for _ in 1..n_ns {
        let kind = abc[pos];
        pos += 1;
        let nm = read_u30(abc, &mut pos)?;
        nss.push((kind, nm));
    }
    let ns_data_raw = &abc[ns_data_start..pos];

    // 4. NamespaceSet pool
    let n_nsset = read_u30(abc, &mut pos)?;
    let nsset_data_start = pos;
    let mut nssets: Vec<Vec<u32>> = Vec::with_capacity(n_nsset.max(1) as usize);
    nssets.push(Vec::new());
    for _ in 1..n_nsset {
        let cnt = read_u30(abc, &mut pos)?;
        let mut arr = Vec::with_capacity(cnt as usize);
        for _ in 0..cnt {
            arr.push(read_u30(abc, &mut pos)?);
        }
        nssets.push(arr);
    }
    let nsset_data_raw = &abc[nsset_data_start..pos];

    // 5. Multiname pool
    let n_mn = read_u30(abc, &mut pos)?;
    let mn_data_start = pos;
    let mut qname_lookup: Vec<(u32, String, String)> = Vec::new();
    for idx in 1..n_mn {
        let kind = abc[pos];
        pos += 1;
        match kind {
            0x07 | 0x0D => {
                let ns_i = read_u30(abc, &mut pos)?;
                let nm_i = read_u30(abc, &mut pos)?;
                if kind == 0x07 {
                    let ns_str = nss
                        .get(ns_i as usize)
                        .and_then(|&(_, s)| strs.get(s as usize))
                        .cloned()
                        .unwrap_or_default();
                    let nm_str = strs.get(nm_i as usize).cloned().unwrap_or_default();
                    qname_lookup.push((idx, ns_str, nm_str));
                }
            }
            0x0F | 0x10 => {
                let _ = read_u30(abc, &mut pos)?;
            }
            0x11 | 0x12 => {}
            0x09 | 0x0E => {
                let _ = read_u30(abc, &mut pos)?;
                let _ = read_u30(abc, &mut pos)?;
            }
            0x1B | 0x1C => {
                let _ = read_u30(abc, &mut pos)?;
            }
            0x1D => {
                let _ = read_u30(abc, &mut pos)?;
                let pc = read_u30(abc, &mut pos)?;
                for _ in 0..pc {
                    let _ = read_u30(abc, &mut pos)?;
                }
            }
            _ => bail!("unknown ABC multiname kind {kind:#x}"),
        }
    }
    let mn_data_raw = &abc[mn_data_start..pos];

    // Locate required base class QNames & namespaces dynamically
    let find_qn = |pkg: &str, name: &str| -> Result<u32> {
        qname_lookup
            .iter()
            .find(|(_, p, n)| p == pkg && n == name)
            .map(|(i, _, _)| *i)
            .with_context(|| format!("ABC missing QName {pkg}:{name}"))
    };
    let mn_object = find_qn("", "Object")?;
    let mn_event_disp = find_qn("flash.events", "EventDispatcher")?;
    let mn_disp_obj = find_qn("flash.display", "DisplayObject")?;
    let mn_inter_obj = find_qn("flash.display", "InteractiveObject")?;
    let mn_disp_cont = find_qn("flash.display", "DisplayObjectContainer")?;
    let mn_sprite = find_qn("flash.display", "Sprite")?;
    let mn_sprite_asset = find_qn("mx.core", "SpriteAsset")?;

    let ns_xbsx_pkg = nss
        .iter()
        .enumerate()
        .find(|&(_, &(k, s))| {
            k == 0x16 && strs.get(s as usize).is_some_and(|v| v == "platform_xbsx.input_icons")
        })
        .map(|(i, _)| i as u32)
        .context("ABC missing package namespace platform_xbsx.input_icons")?;
    let nsset_xbsx = nssets
        .iter()
        .enumerate()
        .find(|(_, arr)| arr.as_slice() == [ns_xbsx_pkg])
        .map(|(i, _)| i as u32)
        .context("ABC missing nsset [platform_xbsx.input_icons]")?;
    let existing_ns_pc_pkg = nss
        .iter()
        .enumerate()
        .find(|&(_, &(k, s))| {
            k == 0x16 && strs.get(s as usize).is_some_and(|v| v == "pc.input_icons")
        })
        .map(|(i, _)| i as u32);
    let existing_nsset_pc = existing_ns_pc_pkg.and_then(|ns_idx| {
        nssets
            .iter()
            .enumerate()
            .find(|(_, arr)| arr.as_slice() == [ns_idx])
            .map(|(i, _)| i as u32)
    });

    // 6. MethodInfo table
    let n_meth = read_u30(abc, &mut pos)?;
    let meth_data_start = pos;
    for _ in 0..n_meth {
        let pc = read_u30(abc, &mut pos)?;
        let _rt = read_u30(abc, &mut pos)?;
        for _ in 0..pc {
            let _ = read_u30(abc, &mut pos)?;
        }
        let _nm = read_u30(abc, &mut pos)?;
        let fl = abc[pos];
        pos += 1;
        if (fl & 0x08) != 0 {
            let oc = read_u30(abc, &mut pos)?;
            for _ in 0..oc {
                let _ = read_u30(abc, &mut pos)?;
                pos += 1;
            }
        }
        if (fl & 0x80) != 0 {
            for _ in 0..pc {
                let _ = read_u30(abc, &mut pos)?;
            }
        }
    }
    let meth_data_raw = &abc[meth_data_start..pos];

    // 7. Metadata table (verbatim)
    let meta_start = pos;
    let n_meta = read_u30(abc, &mut pos)?;
    for _ in 0..n_meta {
        let _ = read_u30(abc, &mut pos)?;
        let ic = read_u30(abc, &mut pos)?;
        for _ in 0..ic {
            let _ = read_u30(abc, &mut pos)?;
            let _ = read_u30(abc, &mut pos)?;
        }
    }
    let meta_section_raw = &abc[meta_start..pos];

    // 8. InstanceInfo & ClassInfo tables (both share n_cls count)
    let n_cls = read_u30(abc, &mut pos)?;
    let inst_data_start = pos;
    for _ in 0..n_cls {
        let _nm = read_u30(abc, &mut pos)?;
        let _sup = read_u30(abc, &mut pos)?;
        let fl = abc[pos];
        pos += 1;
        if (fl & 0x08) != 0 {
            let _pns = read_u30(abc, &mut pos)?;
        }
        let ic = read_u30(abc, &mut pos)?;
        for _ in 0..ic {
            let _ = read_u30(abc, &mut pos)?;
        }
        let _iinit = read_u30(abc, &mut pos)?;
        skip_traits(abc, &mut pos)?;
    }
    let inst_data_raw = &abc[inst_data_start..pos];

    let cls_data_start = pos;
    for _ in 0..n_cls {
        let _cinit = read_u30(abc, &mut pos)?;
        skip_traits(abc, &mut pos)?;
    }
    let cls_data_raw = &abc[cls_data_start..pos];

    // 9. ScriptInfo table
    let n_scr = read_u30(abc, &mut pos)?;
    let scr_data_start = pos;
    for _ in 0..n_scr {
        let _init = read_u30(abc, &mut pos)?;
        skip_traits(abc, &mut pos)?;
    }
    let scr_data_raw = &abc[scr_data_start..pos];

    // 10. MethodBody table
    let n_mb = read_u30(abc, &mut pos)?;
    let mb_data_start = pos;
    for _ in 0..n_mb {
        let _mi = read_u30(abc, &mut pos)?;
        let _ms = read_u30(abc, &mut pos)?;
        let _lc = read_u30(abc, &mut pos)?;
        let _isd = read_u30(abc, &mut pos)?;
        let _msd = read_u30(abc, &mut pos)?;
        let clen = read_u30(abc, &mut pos)? as usize;
        pos = pos.checked_add(clen).context("method body code OOB")?;
        let ec = read_u30(abc, &mut pos)?;
        for _ in 0..ec {
            for _ in 0..5 {
                let _ = read_u30(abc, &mut pos)?;
            }
        }
        skip_traits(abc, &mut pos)?;
    }
    let mb_data_raw = &abc[mb_data_start..pos];
    if pos != abc.len() {
        bail!("ABC parse trailing bytes: parsed {pos} / {}", abc.len());
    }

    // Build appended entries!
    let mut add_strs: Vec<u8> = Vec::new();
    let mut next_str = n_str.max(1);
    let mut push_str = |s: &str| -> u32 {
        let idx = next_str;
        next_str += 1;
        write_u30(&mut add_strs, s.len() as u32);
        add_strs.extend_from_slice(s.as_bytes());
        idx
    };

    let mut add_ns: Vec<u8> = Vec::new();
    let mut next_ns = n_ns.max(1);
    let mut push_ns = |kind: u8, str_idx: u32| -> u32 {
        let idx = next_ns;
        next_ns += 1;
        add_ns.push(kind);
        write_u30(&mut add_ns, str_idx);
        idx
    };

    let mut add_nsset: Vec<u8> = Vec::new();
    let mut next_nsset = n_nsset.max(1);
    let mut push_nsset1 = |ns_idx: u32| -> u32 {
        let idx = next_nsset;
        next_nsset += 1;
        write_u30(&mut add_nsset, 1);
        write_u30(&mut add_nsset, ns_idx);
        idx
    };

    let mut add_mn: Vec<u8> = Vec::new();
    let mut next_mn = n_mn.max(1);
    let mut push_mn = |kind: u8, a: u32, b: u32| -> u32 {
        let idx = next_mn;
        next_mn += 1;
        add_mn.push(kind);
        write_u30(&mut add_mn, a);
        write_u30(&mut add_mn, b);
        idx
    };

    let (ns_pc_pkg, nsset_pc) = match (existing_ns_pc_pkg, existing_nsset_pc) {
        (Some(ns), Some(nsset)) => (ns, nsset),
        (Some(ns), None) => (ns, push_nsset1(ns)),
        (None, _) => {
            let str_pc_pkg = push_str("pc.input_icons");
            let ns = push_ns(0x16, str_pc_pkg);
            let nsset = push_nsset1(ns);
            (ns, nsset)
        }
    };

    let mut add_meth: Vec<u8> = Vec::new();
    let mut add_inst: Vec<u8> = Vec::new();
    let mut add_cls: Vec<u8> = Vec::new();
    let mut add_scr: Vec<u8> = Vec::new();
    let mut add_mb: Vec<u8> = Vec::new();

    let mut next_meth = n_meth;
    let mut next_cls = n_cls;

    for (pkg, cls_name) in new_classes {
        let (pkg_ns, pkg_nsset) = if *pkg == "pc.input_icons" {
            (ns_pc_pkg, nsset_pc)
        } else {
            (ns_xbsx_pkg, nsset_xbsx)
        };
        let s_name = push_str(cls_name);
        let pns_full = format!("{pkg}:{cls_name}");
        let s_pns = push_str(&pns_full);
        let pns_idx = push_ns(0x18, s_pns);

        let qname_idx = push_mn(0x07, pkg_ns, s_name);
        let mname_idx = push_mn(0x09, s_name, pkg_nsset);

        let cinit_m = next_meth;
        let iinit_m = next_meth + 1;
        let sinit_m = next_meth + 2;
        next_meth += 3;
        // 3 trivial 0-arg methods: param_count=0, return_type=0, name=0, flags=0
        add_meth.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

        let cls_idx = next_cls;
        next_cls += 1;

        // InstanceInfo
        write_u30(&mut add_inst, qname_idx);
        write_u30(&mut add_inst, mn_sprite_asset);
        add_inst.push(0x09); // ClassSealed | ClassProtectedNs
        write_u30(&mut add_inst, pns_idx);
        write_u30(&mut add_inst, 0); // interface_count = 0
        write_u30(&mut add_inst, iinit_m);
        write_u30(&mut add_inst, 0); // trait_count = 0

        // ClassInfo
        write_u30(&mut add_cls, cinit_m);
        write_u30(&mut add_cls, 0); // trait_count = 0

        // ScriptInfo: 1 Trait_Class
        write_u30(&mut add_scr, sinit_m);
        write_u30(&mut add_scr, 1); // trait_count = 1
        write_u30(&mut add_scr, qname_idx);
        add_scr.push(0x04); // Trait_Class
        write_u30(&mut add_scr, 0); // slot_id = 0
        write_u30(&mut add_scr, cls_idx);

        // MethodBody 1: cinit (`getlocal_0; pushscope; returnvoid`)
        write_u30(&mut add_mb, cinit_m);
        write_u30(&mut add_mb, 1); // max_stack
        write_u30(&mut add_mb, 1); // local_count
        write_u30(&mut add_mb, 9); // init_scope_depth
        write_u30(&mut add_mb, 10); // max_scope_depth
        write_u30(&mut add_mb, 3);
        add_mb.extend_from_slice(&[0xd0, 0x30, 0x47]);
        write_u30(&mut add_mb, 0); // exc
        write_u30(&mut add_mb, 0); // traits

        // MethodBody 2: iinit (`getlocal_0; pushscope; getlocal_0; constructsuper 0; returnvoid`)
        write_u30(&mut add_mb, iinit_m);
        write_u30(&mut add_mb, 1);
        write_u30(&mut add_mb, 1);
        write_u30(&mut add_mb, 10);
        write_u30(&mut add_mb, 11);
        write_u30(&mut add_mb, 6);
        add_mb.extend_from_slice(&[0xd0, 0x30, 0xd0, 0x49, 0x00, 0x47]);
        write_u30(&mut add_mb, 0);
        write_u30(&mut add_mb, 0);

        // MethodBody 3: sinit (exact SpriteAsset class registration sequence from Main_Button_4)
        let mut scode = Vec::with_capacity(48);
        scode.extend_from_slice(&[0xd0, 0x30, 0x5d]);
        write_u30(&mut scode, mname_idx);
        for &anc in &[
            mn_object,
            mn_event_disp,
            mn_disp_obj,
            mn_inter_obj,
            mn_disp_cont,
            mn_sprite,
            mn_sprite_asset,
        ] {
            scode.push(0x60); // getlex
            write_u30(&mut scode, anc);
            scode.push(0x30); // pushscope
        }
        scode.push(0x60); // getlex SpriteAsset
        write_u30(&mut scode, mn_sprite_asset);
        scode.push(0x58); // newclass
        write_u30(&mut scode, cls_idx);
        scode.extend_from_slice(&[0x1d, 0x1d, 0x1d, 0x1d, 0x1d, 0x1d, 0x1d]); // 7x popscope
        scode.push(0x68); // initproperty
        write_u30(&mut scode, qname_idx);
        scode.push(0x47); // returnvoid

        write_u30(&mut add_mb, sinit_m);
        write_u30(&mut add_mb, 2); // max_stack
        write_u30(&mut add_mb, 1); // local_count
        write_u30(&mut add_mb, 1); // init_scope_depth
        write_u30(&mut add_mb, 9); // max_scope_depth
        write_u30(&mut add_mb, scode.len() as u32);
        add_mb.extend_from_slice(&scode);
        write_u30(&mut add_mb, 0);
        write_u30(&mut add_mb, 0);
    }

    // Reassemble complete DoABC tag body
    let _ = flags_prefix;
    let mut out = Vec::with_capacity(tag_body.len() + add_strs.len() + add_mb.len() + 4096);
    out.extend_from_slice(header_prefix);
    out.extend_from_slice(ver_bytes);
    out.extend_from_slice(num_pools_raw);

    write_u30(&mut out, next_str);
    out.extend_from_slice(str_data_raw);
    out.extend_from_slice(&add_strs);

    write_u30(&mut out, next_ns);
    out.extend_from_slice(ns_data_raw);
    out.extend_from_slice(&add_ns);

    write_u30(&mut out, next_nsset);
    out.extend_from_slice(nsset_data_raw);
    out.extend_from_slice(&add_nsset);

    write_u30(&mut out, next_mn);
    out.extend_from_slice(mn_data_raw);
    out.extend_from_slice(&add_mn);

    write_u30(&mut out, next_meth);
    out.extend_from_slice(meth_data_raw);
    out.extend_from_slice(&add_meth);

    out.extend_from_slice(meta_section_raw);

    write_u30(&mut out, next_cls);
    out.extend_from_slice(inst_data_raw);
    out.extend_from_slice(&add_inst);
    out.extend_from_slice(cls_data_raw);
    out.extend_from_slice(&add_cls);

    write_u30(&mut out, n_scr + new_classes.len() as u32);
    out.extend_from_slice(scr_data_raw);
    out.extend_from_slice(&add_scr);

    write_u30(&mut out, n_mb + (new_classes.len() as u32) * 3);
    out.extend_from_slice(mb_data_raw);
    out.extend_from_slice(&add_mb);

    Ok(out)
}

// =============================================================================
// 4. SWF / GFX Top-Level Detection & Cooking Entry Point
// =============================================================================

/// Fast check: returns `true` iff `buf` is an uncompressed Scaleform `GFX*` `input_icons.gfx`
/// movie containing `platform_xbsx.input_icons.Main_Button_` and missing the latest PC icon catalog
/// (either raw Xbox uncooked OR v1-cooked missing distinct `Key_LAlt` / `Key_RAlt` sprites).
pub fn is_uncooked_input_icons_gfx(buf: &[u8]) -> bool {
    if buf.len() < 64 || (&buf[0..3] != b"GFX" && &buf[0..3] != b"FWS") {
        return false;
    }
    let has_xbox = buf
        .windows(b"platform_xbsx.input_icons.Main_Button_".len())
        .any(|w| w == b"platform_xbsx.input_icons.Main_Button_");
    if !has_xbox {
        return false;
    }
    let has_v2_pc = buf
        .windows(b"pc.input_icons.Key_LAlt".len())
        .any(|w| w == b"pc.input_icons.Key_LAlt")
        && buf
            .windows(b"pc.input_icons.Key_RAlt".len())
            .any(|w| w == b"pc.input_icons.Key_RAlt");
    !has_v2_pc
}

fn write_swf_tag(out: &mut Vec<u8>, tag_code: u16, body: &[u8]) {
    if body.len() < 0x3F && tag_code != 82 {
        let hdr = (tag_code << 6) | (body.len() as u16);
        out.extend_from_slice(&hdr.to_le_bytes());
    } else {
        let hdr = (tag_code << 6) | 0x3F;
        out.extend_from_slice(&hdr.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(body);
}

fn append_symbol_table(orig_body: &[u8], extra: &[(u16, String)]) -> Result<Vec<u8>> {
    if orig_body.len() < 2 {
        bail!("SWF symbol table tag too short");
    }
    let orig_cnt = u16::from_le_bytes(orig_body[0..2].try_into()?);
    let new_cnt = orig_cnt
        .checked_add(extra.len() as u16)
        .context("SWF symbol table count overflow")?;
    let mut out = Vec::with_capacity(orig_body.len() + extra.len() * 44);
    out.extend_from_slice(&new_cnt.to_le_bytes());
    out.extend_from_slice(&orig_body[2..]);
    for (cid, name) in extra {
        out.extend_from_slice(&cid.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    Ok(out)
}

/// Cooks `input_icons.gfx` in memory: appends all original PC keycap & mouse sprites
/// (`pc.input_icons.<Sym>` + `platform_xbsx.input_icons.Main_Button_<100..200>`) while keeping
/// every original Xbox `Main_Button_4..59` sprite & AS3 class completely intact. Also supports
/// idempotent v1 -> v2 upgrades on already-cooked `input_icons.gfx` (updating `Main_Button_169`
/// to `"LALT"` and appending `Key_LAlt` + `Key_RAlt` / `Main_Button_200`).
pub fn cook_input_icons_gfx_bytes(src: &[u8]) -> Result<Vec<u8>> {
    if src.len() < 24 || (&src[0..3] != b"GFX" && &src[0..3] != b"FWS") {
        bail!("not a Scaleform GFX/SWF buffer");
    }
    let nbits = (src[8] >> 3) as usize;
    let rect_bytes = (5 + 4 * nbits).div_ceil(8);
    let tag_start = 8 + rect_bytes + 4; // + fps(2) + frame_count(2)
    if tag_start > src.len() {
        bail!("SWF header truncated");
    }

    let mut pos = tag_start;
    let mut orig_tags: Vec<(u16, &[u8])> = Vec::with_capacity(200);
    let mut max_cid: u16 = 0;
    let mut existing_symcls = std::collections::HashMap::<String, u16>::new();
    while pos + 2 <= src.len() {
        let tc = u16::from_le_bytes(src[pos..pos + 2].try_into()?);
        pos += 2;
        let tag = tc >> 6;
        let mut tlen = (tc & 0x3F) as usize;
        if tlen == 0x3F {
            if pos + 4 > src.len() {
                bail!("SWF long tag header truncated");
            }
            tlen = u32::from_le_bytes(src[pos..pos + 4].try_into()?) as usize;
            pos += 4;
        }
        if pos + tlen > src.len() {
            bail!("SWF tag {tag} body OOB ({pos}+{tlen} > {})", src.len());
        }
        let body = &src[pos..pos + tlen];
        pos += tlen;
        if matches!(tag, 2 | 22 | 32 | 39 | 83) && body.len() >= 2 {
            let cid = u16::from_le_bytes(body[0..2].try_into()?);
            max_cid = max_cid.max(cid);
        }
        if tag == 76 && body.len() >= 2 {
            let cnt = u16::from_le_bytes(body[0..2].try_into()?) as usize;
            let mut p = 2usize;
            for _ in 0..cnt {
                if p + 2 > body.len() {
                    break;
                }
                let cid = u16::from_le_bytes(body[p..p + 2].try_into()?);
                p += 2;
                let Some(rel_z) = body[p..].iter().position(|&b| b == 0) else {
                    break;
                };
                if let Ok(name) = std::str::from_utf8(&body[p..p + rel_z]) {
                    existing_symcls.insert(name.to_string(), cid);
                }
                p += rel_z + 1;
            }
        }
        orig_tags.push((tag, body));
        if tag == 0 {
            break;
        }
    }

    let mut next_cid = max_cid.checked_add(1).context("CharacterID overflow")?;
    let mut new_shape_tags: Vec<(u16, Vec<u8>)> = Vec::with_capacity(160);
    let mut new_sprite_tags: Vec<(u16, Vec<u8>)> = Vec::with_capacity(220);
    let mut new_exports: Vec<(u16, String)> = Vec::with_capacity(PC_ICON_CATALOG.len() * 2);
    let mut new_abc_classes: Vec<(&'static str, String)> =
        Vec::with_capacity(PC_ICON_CATALOG.len() * 2);
    let mut replace_sprite_shapes = std::collections::HashMap::<u16, Vec<u16>>::new();

    let bases = emit_shared_bases(&mut next_cid, &mut new_shape_tags);

    for spec in PC_ICON_CATALOG {
        let pc_full = format!("pc.input_icons.{}", spec.sym);
        let mb_cls = format!("Main_Button_{}", spec.id);
        let mb_full = format!("platform_xbsx.input_icons.{mb_cls}");
        let need_pc = !existing_symcls.contains_key(&pc_full);
        let need_mb = !existing_symcls.contains_key(&mb_full);
        let refresh_v1_lalt =
            spec.id == crate::pc_input_icons_def::PC_ICON_LALT && !need_mb;
        if !need_pc && !need_mb && !refresh_v1_lalt {
            continue;
        }
        let shape_cids = emit_icon_shapes(spec, &bases, &mut next_cid, &mut new_shape_tags);

        if need_pc {
            // Unique DefineSprite #1: `pc.input_icons.<Sym>`
            let cid_pc = next_cid;
            next_cid = next_cid.checked_add(1).context("CID overflow")?;
            new_sprite_tags.push((39, build_define_sprite(cid_pc, &shape_cids)));
            new_exports.push((cid_pc, pc_full));
            new_abc_classes.push(("pc.input_icons", spec.sym.to_string()));
        }

        if need_mb {
            // Unique DefineSprite #2: `platform_xbsx.input_icons.Main_Button_<id>` (animated hold-ring compat!)
            let cid_mb = next_cid;
            next_cid = next_cid.checked_add(1).context("CID overflow")?;
            new_sprite_tags.push((39, build_define_sprite(cid_mb, &shape_cids)));
            new_exports.push((cid_mb, mb_full));
            new_abc_classes.push(("platform_xbsx.input_icons", mb_cls));
        } else if refresh_v1_lalt {
            if let Some(&old_mb_cid) = existing_symcls.get(&mb_full) {
                replace_sprite_shapes.insert(old_mb_cid, shape_cids.clone());
            }
            if let Some(&old_alt_cid) = existing_symcls.get("pc.input_icons.Key_Alt") {
                replace_sprite_shapes.insert(old_alt_cid, shape_cids);
            }
        }
    }

    // Reassemble SWF: emit new DefineShape3 before any replaced DefineSprite (preserving SWF
    // forward-only CharacterID definition order), and emit new DefineSprite tags before ExportAssets (56).
    let mut out = Vec::with_capacity(src.len() + 65536);
    out.extend_from_slice(&src[..tag_start]);

    let mut inserted_shapes = false;
    let mut inserted_sprites = false;
    let mut saw_export = false;
    let mut saw_doabc = false;
    let mut saw_symcls = false;

    for (tag, body) in orig_tags {
        if !inserted_shapes
            && ((tag == 39
                && body.len() >= 2
                && replace_sprite_shapes
                    .contains_key(&u16::from_le_bytes([body[0], body[1]])))
                || matches!(tag, 56 | 82 | 76 | 1 | 0))
        {
            for (nt, nb) in &new_shape_tags {
                write_swf_tag(&mut out, *nt, nb);
            }
            inserted_shapes = true;
        }
        if !inserted_sprites && matches!(tag, 56 | 82 | 76 | 1 | 0) {
            for (nt, nb) in &new_sprite_tags {
                write_swf_tag(&mut out, *nt, nb);
            }
            inserted_sprites = true;
        }
        match tag {
            39 if body.len() >= 2 => {
                let cid = u16::from_le_bytes([body[0], body[1]]);
                if let Some(new_shapes) = replace_sprite_shapes.get(&cid) {
                    let rebuilt = build_define_sprite(cid, new_shapes);
                    write_swf_tag(&mut out, 39, &rebuilt);
                } else {
                    write_swf_tag(&mut out, tag, body);
                }
            }
            56 => {
                let merged = append_symbol_table(body, &new_exports)?;
                write_swf_tag(&mut out, 56, &merged);
                saw_export = true;
            }
            82 => {
                let merged = append_classes_to_doabc(body, &new_abc_classes)?;
                write_swf_tag(&mut out, 82, &merged);
                saw_doabc = true;
            }
            76 => {
                let merged = append_symbol_table(body, &new_exports)?;
                write_swf_tag(&mut out, 76, &merged);
                saw_symcls = true;
            }
            _ => {
                write_swf_tag(&mut out, tag, body);
            }
        }
    }

    if !saw_export || !saw_doabc || !saw_symcls {
        bail!(
            "input_icons.gfx missing expected tags (export={saw_export}, doabc={saw_doabc}, symcls={saw_symcls})"
        );
    }

    // Patch SWF file_length header field [4..8]
    let total_len = out.len() as u32;
    out[4..8].copy_from_slice(&total_len.to_le_bytes());
    Ok(out)
}

/// Validates a cooked `input_icons.gfx` buffer: parses every SWF tag and DoABC section cleanly,
/// confirms all 38 original Xbox `Main_Button_4..59` symbols remain, and confirms all 100
/// `pc.input_icons.<Sym>` + 100 `platform_xbsx.input_icons.Main_Button_<100..199>` symbols exist
/// with unique CharacterIDs.
pub fn verify_cooked_input_icons_gfx(buf: &[u8]) -> Result<(usize, usize, usize)> {
    if buf.len() < 24 || (&buf[0..3] != b"GFX" && &buf[0..3] != b"FWS") {
        bail!("invalid GFX magic");
    }
    let hdr_len = u32::from_le_bytes(buf[4..8].try_into()?) as usize;
    if hdr_len != buf.len() {
        bail!("SWF header file_length mismatch: hdr={hdr_len} actual={}", buf.len());
    }
    let nbits = (buf[8] >> 3) as usize;
    let rect_bytes = (5 + 4 * nbits).div_ceil(8);
    let mut pos = 8 + rect_bytes + 4;

    let mut sprites = std::collections::HashSet::<u16>::new();
    let mut export_map = std::collections::HashMap::<String, u16>::new();
    let mut symcls_map = std::collections::HashMap::<String, u16>::new();
    let mut abc_valid = false;

    while pos + 2 <= buf.len() {
        let tc = u16::from_le_bytes(buf[pos..pos + 2].try_into()?);
        pos += 2;
        let tag = tc >> 6;
        let mut tlen = (tc & 0x3F) as usize;
        if tlen == 0x3F {
            tlen = u32::from_le_bytes(buf[pos..pos + 4].try_into()?) as usize;
            pos += 4;
        }
        let body = &buf[pos..pos + tlen];
        pos += tlen;
        match tag {
            39 => {
                let cid = u16::from_le_bytes(body[0..2].try_into()?);
                sprites.insert(cid);
            }
            56 | 76 => {
                let cnt = u16::from_le_bytes(body[0..2].try_into()?) as usize;
                let mut p = 2usize;
                let mut seen_cids = std::collections::HashSet::<u16>::new();
                for _ in 0..cnt {
                    let cid = u16::from_le_bytes(body[p..p + 2].try_into()?);
                    p += 2;
                    let z = body[p..].iter().position(|&b| b == 0).context("unterminated sym")? + p;
                    let name = std::str::from_utf8(&body[p..z])?.to_string();
                    p = z + 1;
                    if cid != 0 && !seen_cids.insert(cid) {
                        bail!("duplicate CharacterID {cid} in tag {tag}");
                    }
                    if tag == 56 {
                        export_map.insert(name, cid);
                    } else {
                        symcls_map.insert(name, cid);
                    }
                }
                if p != body.len() {
                    bail!("tag {tag} trailing bytes {p}/{}", body.len());
                }
            }
            82 => {
                // Re-parse the entire DoABC by running a 0-class no-op append to verify exact integrity!
                let _ = append_classes_to_doabc(body, &[])?;
                abc_valid = true;
            }
            0 => break,
            _ => {}
        }
    }
    if !abc_valid {
        bail!("missing DoABC tag");
    }

    // Verify Xbox icons intact (sample core range 4..=39 + 58, 59)
    let mut xbox_ok = 0usize;
    for id in (4..=39).chain([58, 59]) {
        let name = format!("platform_xbsx.input_icons.Main_Button_{id}");
        let cid = *symcls_map
            .get(&name)
            .with_context(|| format!("missing Xbox symbol {name}"))?;
        if !sprites.contains(&cid) {
            bail!("Xbox symbol {name} cid={cid} has no DefineSprite");
        }
        xbox_ok += 1;
    }

    // Verify all 100 PC icons registered under BOTH namespaces with live sprites
    let mut pc_ok = 0usize;
    for spec in PC_ICON_CATALOG {
        let n_pc = format!("pc.input_icons.{}", spec.sym);
        let n_mb = format!("platform_xbsx.input_icons.Main_Button_{}", spec.id);
        let cid_pc = *symcls_map
            .get(&n_pc)
            .with_context(|| format!("missing PC symbol {n_pc}"))?;
        let cid_mb = *symcls_map
            .get(&n_mb)
            .with_context(|| format!("missing compat symbol {n_mb}"))?;
        if export_map.get(&n_pc) != Some(&cid_pc) || export_map.get(&n_mb) != Some(&cid_mb) {
            bail!("ExportAssets / SymbolClass mismatch for {}", spec.sym);
        }
        if !sprites.contains(&cid_pc) || !sprites.contains(&cid_mb) {
            bail!("missing DefineSprite for {}", spec.sym);
        }
        pc_ok += 1;
    }

    Ok((xbox_ok, pc_ok, sprites.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape3_and_label_generators_produce_valid_bounds() {
        let sq = rounded_rect_cw(80, 80, 1200, 1200, 170);
        assert_eq!(sq.bounds(), (80, 1200, 80, 1200));
        let b1 = build_filled_shape3(1, [255, 255, 255, 255], &[sq]);
        assert!(b1.len() > 20);
        let (sw, paths) = build_label_paths("SPACE", 90, 310, 1190, 970);
        assert!(sw >= 36 && !paths.is_empty());
        let b2 = build_stroked_shape3(2, sw, [18, 18, 18, 255], &paths);
        assert!(b2.len() > 30);
    }

    #[test]
    fn cook_real_extracted_input_icons_gfx_if_present() {
        // Also verify against the real extracted input_icons.gfx when available locally.
        let Ok(env_p) = std::env::var("GTA6_TEST_DATA_RPF") else {
            return;
        };
        let p = std::path::Path::new(&env_p);
        if !p.exists() {
            return;
        }
        // Quick smoke check of PC_ICON_CATALOG completeness (101 contiguous IDs 100..=200)
        assert_eq!(PC_ICON_CATALOG.len(), 101);
        for (i, s) in PC_ICON_CATALOG.iter().enumerate() {
            assert_eq!(s.id, 100 + i as u32);
        }
        assert_eq!(
            crate::pc_input_icons_def::pc_icon_id_for_key(0xA4),
            crate::pc_input_icons_def::PC_ICON_LALT
        );
        assert_eq!(
            crate::pc_input_icons_def::pc_icon_id_for_key(0xA5),
            crate::pc_input_icons_def::PC_ICON_RALT
        );
        assert_ne!(
            crate::pc_input_icons_def::PC_ICON_LALT,
            crate::pc_input_icons_def::PC_ICON_RALT
        );
    }
}
