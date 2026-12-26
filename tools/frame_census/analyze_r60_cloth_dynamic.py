#!/usr/bin/env python3
"""Quantitative BEFORE vs AFTER dynamic analysis & PIL plotting for R60 F-15 phVerletCloth / ropeInstance fix.

Reads 120 Hz read-only external probe TSVs from:
  build/runs/r60_f15_cloth_fix/{before,after}_{unlocked,pacer30}_1440p/cloth_probe.tsv
and generates:
  build/runs/r60_f15_cloth_fix/analysis/r60_dynamic_report.txt
  build/runs/r60_f15_cloth_fix/analysis/r60_dynamic_metrics.json
  build/runs/r60_f15_cloth_fix/analysis/r60_before_after_ropes.png
"""
import csv
import json
import math
import sys
from collections import defaultdict
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

REPO = Path(__file__).resolve().parents[2]
RUN_ROOT = REPO / "build" / "runs" / "r60_f15_cloth_fix"
OUT_DIR = RUN_ROOT / "analysis"

RUNS = [
    ("before_unlocked", "before_unlocked_1440p", False),
    ("before_pacer30", "before_pacer30_1440p", False),
    ("after_unlocked", "after_unlocked_1440p", True),
    ("after_pacer30", "after_pacer30_1440p", True),
]

# Leonida Keys Marina Tiki-Bar overhead multi-chain ropes (string lights / bunting)
MARINA_TARGETS = [
    ("Rope #1 (nv=26, nc=2, wind=0.05)", 26, 2, (-2524.0, -5721.0, 4.5), "vq1_z", ("vq1_z", "vq3_z")),
    ("Rope #2 (nv=50, nc=2, wind=0.02)", 50, 2, (-2525.5, -5711.3, 4.6), "vq3_z", ("vq1_z", "vq3_z")),
    ("Rope #3 (nv=71, nc=3, wind=0.02)", 71, 3, (-2535.8, -5712.9, 4.6), "vq3_z", ("vq1_z", "vmid_z", "vq3_z")),
]


def load_probe(tsv_path: Path):
    inst_frames = defaultdict(dict)
    nan_inf_count = 0
    with open(tsv_path, "r", encoding="utf-8") as f:
        r = csv.DictReader(f, delimiter="\t")
        for row in r:
            seq = int(row["main_seq"])
            ptr = row["inst_ptr"]
            if seq == 0 or ptr == "0" or not ptr:
                continue
            if seq in inst_frames[ptr]:
                continue
            vals = {
                k: int(row[k])
                for k in ("n_verts", "n_edges", "n_chains", "n_attach", "sleep_ec", "b1b8")
            }
            for k in (
                "prev_dt", "wind_c0", "grav_c8", "d_air_cc", "buoy_d0",
                "v0_x", "v0_y", "v0_z", "vq1_x", "vq1_y", "vq1_z",
                "vmid_x", "vmid_y", "vmid_z", "vq3_x", "vq3_y", "vq3_z",
                "vtip_x", "vtip_y", "vtip_z", "aabb_min_z",
            ):
                v = float(row[k])
                if not math.isfinite(v):
                    nan_inf_count += 1
                vals[k] = v
            vals["wall_s"] = float(row["wall_s"])
            vals["main_ms"] = int(row["main_ms"])
            vals["main_seq"] = seq
            vals["dt_game"] = float(row["dt_game"])
            vals["pool_dt_step"] = float(row["pool_dt_step"])
            vals["pool_dt_game"] = float(row["pool_dt_game"])
            vals["vt_rva"] = row["vt_rva"]
            inst_frames[ptr][seq] = vals
    inst_series = {ptr: [fmap[s] for s in sorted(fmap)] for ptr, fmap in inst_frames.items()}
    return inst_series, nan_inf_count


def match_rope(inst_series, nv, nc, v0_target):
    best_ptr, best_d = None, 1e9
    for ptr, rows in inst_series.items():
        if not rows:
            continue
        r0 = rows[0]
        if r0["n_verts"] != nv or r0["n_chains"] != nc:
            continue
        d = math.dist((r0["v0_x"], r0["v0_y"], r0["v0_z"]), v0_target)
        if d < best_d:
            best_d = d
            best_ptr = ptr
    if best_ptr is None or best_d > 2.0:
        return None, None
    return best_ptr, inst_series[best_ptr]


def fit_damped_cosine(t: np.ndarray, y: np.ndarray, t_lo: float, t_hi: float):
    mf = (t >= t_lo) & (t <= t_hi)
    ts, ys = t[mf], y[mf]
    ss_tot = float(np.sum((ys - np.mean(ys)) ** 2))
    if len(ts) < 12 or ss_tot < 1e-9:
        return None, None, None

    def solve_lin(om, lam):
        env = np.exp(-lam * ts)
        X = np.column_stack([np.ones_like(ts), env * np.cos(om * ts), env * np.sin(om * ts)])
        coef, _, _, _ = np.linalg.lstsq(X, ys, rcond=None)
        return float(np.sum((ys - X @ coef) ** 2))

    best = (1e18, 5.0, 1.5)
    for T_try in np.linspace(0.32, 1.90, 75):
        om = 2.0 * math.pi / T_try
        for lam in np.linspace(0.35, 5.80, 55):
            err = solve_lin(om, lam)
            if err < best[0]:
                best = (err, om, lam)
    _, om_b, lam_b = best
    for sc in (0.06, 0.015, 0.004):
        for om in np.linspace(om_b * (1 - sc), om_b * (1 + sc), 25):
            for lam in np.linspace(max(0.05, lam_b * (1 - sc)), lam_b * (1 + sc), 25):
                err = solve_lin(om, lam)
                if err < best[0]:
                    best = (err, om, lam)
        _, om_b, lam_b = best
    r2 = 1.0 - best[0] / ss_tot
    return float(2.0 * math.pi / om_b), float(math.log(2.0) / lam_b), float(r2)


def analyze_col(rows, col: str, is_after: bool):
    tw = np.array([r["wall_s"] for r in rows], dtype=np.float64)
    tg = np.array([r["main_ms"] / 1000.0 for r in rows], dtype=np.float64)
    tw = tw - tw[0]
    tg = tg - tg[0]
    z = np.array([r[col] for r in rows], dtype=np.float64)
    dt = np.array([r["dt_game"] for r in rows], dtype=np.float64)
    ec = np.array([r["sleep_ec"] for r in rows], dtype=np.int64)

    m_osc = tg <= 3.5
    m_post = tg >= 6.0
    osc_fps = float(1.0 / np.mean(dt[m_osc]))
    post_fps = float(1.0 / np.mean(dt[m_post]))
    z_eq = float(np.median(z[m_post]))
    y = z - z_eq

    # Full-transient damped-cosine fit (t = 0.05..3.5s, includes initial release + Peak #1..4)
    T_full, th_full, r2_full = fit_damped_cosine(tg, y, 0.05, 3.50)

    # All extrema starting from Peak #1 (t >= 0.08s, |y| > 0.005m)
    exts = []
    for i in range(1, len(y) - 1):
        if tg[i] > 4.2:
            break
        if tg[i] < 0.08:
            continue
        if y[i] >= y[i - 1] and y[i] > y[i + 1] and y[i] > 0.005:
            exts.append((float(tg[i]), float(y[i]), "+"))
        elif y[i] <= y[i - 1] and y[i] < y[i + 1] and y[i] < -0.005:
            exts.append((float(tg[i]), float(y[i]), "-"))
    cl = []
    for ex in exts:
        if not cl or cl[-1][2] != ex[2]:
            cl.append(ex)
        elif abs(ex[1]) > abs(cl[-1][1]):
            cl[-1] = ex

    T_dir = None
    th_dir = None
    if len(cl) >= 2:
        hps = [cl[i + 1][0] - cl[i][0] for i in range(min(3, len(cl) - 1))]
        T_dir = float(2.0 * np.mean(hps))
    sig_ext = [e for e in cl[:5] if abs(e[1]) >= 0.010]
    if len(sig_ext) < 3:
        sig_ext = cl[:3]
    if len(sig_ext) >= 3:
        te = np.array([e[0] for e in sig_ext])
        le = np.log(np.array([abs(e[1]) for e in sig_ext]))
        slope, _ = np.polyfit(te, le, 1)
        if slope < -1e-4:
            th_dir = float(-math.log(2.0) / slope)

    # Sleep timing
    th3 = (3 << 16) if is_after else 3
    th90 = (90 << 16) if is_after else 90
    i_start = 0
    idx_gt0 = np.where(ec > 0)[0]
    if len(idx_gt0) > 0 and idx_gt0[0] > 0:
        i_start = int(idx_gt0[0] - 1)
    idx3 = np.where(ec >= th3)[0]
    idx90 = np.where(ec >= th90)[0]
    t3_game = float(tg[idx3[0]] - tg[i_start]) if len(idx3) > 0 else None
    t90_wall = float(tw[idx90[0]] - tw[i_start]) if len(idx90) > 0 else None
    t90_game = float(tg[idx90[0]] - tg[i_start]) if len(idx90) > 0 else None
    f90 = int(rows[idx90[0]]["main_seq"] - rows[i_start]["main_seq"]) if len(idx90) > 0 else None

    # Max distance from v0 (explosion / sanity check)
    v0 = (rows[0]["v0_x"], rows[0]["v0_y"], rows[0]["v0_z"])
    max_d = 0.0
    for r in rows:
        for pfx in ("vq1", "vmid", "vq3", "vtip"):
            d = math.dist((r[f"{pfx}_x"], r[f"{pfx}_y"], r[f"{pfx}_z"]), v0)
            if d > max_d:
                max_d = d

    return {
        "col": col,
        "n_frames": len(rows),
        "osc_fps": osc_fps,
        "post_fps": post_fps,
        "z0": float(z[0]),
        "z_eq": z_eq,
        "init_offset_cm": float((z[0] - z_eq) * 100.0),
        "post_sway_p2p_cm": float((np.max(z[m_post]) - np.min(z[m_post])) * 100.0),
        "post_sway_rms_cm": float(np.std(z[m_post]) * 100.0),
        "T_full_s": T_full,
        "th_full_s": th_full,
        "r2_full": r2_full,
        "T_dir_s": T_dir,
        "th_dir_s": th_dir,
        "t3_game_s": t3_game,
        "t90_wall_s": t90_wall,
        "t90_game_s": t90_game,
        "f90_frames": f90,
        "max_sleep_ec": int(np.max(ec)),
        "max_dist_v0_m": max_d,
        "extrema": [(round(a, 3), round(b * 100.0, 2)) for a, b, _ in cl[:5]],
        "_tg": tg,
        "_y_cm": y * 100.0,
        "_ec": ec,
    }


def load_font(size: int, bold: bool = False):
    candidates = [
        r"C:\Windows\Fonts\segoeuib.ttf" if bold else r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arialbd.ttf" if bold else r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\consolab.ttf" if bold else r"C:\Windows\Fonts\consola.ttf",
    ]
    for c in candidates:
        if Path(c).exists():
            return ImageFont.truetype(c, size)
    return ImageFont.load_default()


def draw_dashed_polyline(draw: ImageDraw.ImageDraw, pts, color, width=3, dash_px=12, gap_px=7):
    if len(pts) < 2:
        return
    carry = 0.0
    drawing = True
    for i in range(len(pts) - 1):
        x0, y0 = pts[i]
        x1, y1 = pts[i + 1]
        seg_len = math.hypot(x1 - x0, y1 - y0)
        if seg_len < 1e-6:
            continue
        pos = 0.0
        while pos < seg_len:
            limit = (dash_px if drawing else gap_px) - carry
            step = min(limit, seg_len - pos)
            t0 = pos / seg_len
            t1 = (pos + step) / seg_len
            if drawing:
                draw.line(
                    [(x0 + (x1 - x0) * t0, y0 + (y1 - y0) * t0),
                     (x0 + (x1 - x0) * t1, y0 + (y1 - y0) * t1)],
                    fill=color, width=width,
                )
            pos += step
            carry += step
            cur_lim = dash_px if drawing else gap_px
            if carry >= cur_lim - 1e-6:
                carry = 0.0
                drawing = not drawing


def render_pil_figure(all_metrics, out_png: Path):
    W, H = 2200, 1760
    img = Image.new("RGB", (W, H), (250, 251, 253))
    draw = ImageDraw.Draw(img)

    f_title = load_font(28, bold=True)
    f_sub = load_font(18, bold=False)
    f_panel = load_font(19, bold=True)
    f_axis = load_font(15, bold=False)
    f_leg = load_font(16, bold=False)

    draw.text(
        (W // 2, 24),
        "R60 F-15 phVerletCloth / ropeInstance: BEFORE (Locked 1/30s) vs AFTER (Time-Based + XPBD)",
        fill=(20, 24, 34), font=f_title, anchor="mt",
    )
    draw.text(
        (W // 2, 62),
        "RX 9070 2560x1440 Live Marina Ropes (Leonida Keys Tiki-Bar Bunting)  —  Unlocked (~53 fps) vs PresentPacer 30:3d (30.0 fps)",
        fill=(70, 78, 92), font=f_sub, anchor="mt",
    )

    margin_l, margin_r = 95, 45
    margin_t, margin_b = 112, 55
    gap_x, gap_y = 95, 72
    pw = (W - margin_l - margin_r - gap_x) // 2
    ph = (H - margin_t - margin_b - 3 * gap_y) // 4

    C_P30 = (26, 102, 184)      # blue
    C_BEF_U = (214, 48, 49)     # red
    C_AFT_U = (22, 148, 72)     # green
    C_GRID = (222, 226, 234)
    C_ZERO = (150, 158, 172)
    C_AXIS = (55, 62, 74)

    def draw_panel_frame(px, py, title, x_max, y_min, y_max, y_ticks, ylabel, xlabel=None):
        draw.rectangle([px, py, px + pw, py + ph], fill=(255, 255, 255), outline=(170, 178, 192), width=2)
        draw.text((px + 6, py - 27), title, fill=(24, 28, 38), font=f_panel)
        # X grid
        for xv in [0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0]:
            if xv > x_max + 1e-6:
                continue
            gx = px + int(round((xv / x_max) * pw))
            draw.line([(gx, py), (gx, py + ph)], fill=C_GRID, width=1)
            draw.text((gx, py + ph + 6), f"{xv:.1f}s", fill=C_AXIS, font=f_axis, anchor="mt")
        # Y grid
        for yv in y_ticks:
            gy = py + ph - int(round(((yv - y_min) / (y_max - y_min)) * ph))
            col = C_ZERO if abs(yv) < 1e-6 else C_GRID
            w = 2 if abs(yv) < 1e-6 else 1
            draw.line([(px, gy), (px + pw, gy)], fill=col, width=w)
            draw.text((px - 10, gy), f"{yv:g}", fill=C_AXIS, font=f_axis, anchor="rm")
        draw.text((px - 68, py + ph // 2), ylabel, fill=C_AXIS, font=f_axis, anchor="mm")
        if xlabel:
            draw.text((px + pw // 2, py + ph + 32), xlabel, fill=C_AXIS, font=f_axis, anchor="mt")

    def map_pts(px, py, ts, ys, x_max, y_min, y_max):
        pts = []
        for t, y in zip(ts, ys):
            if t < 0 or t > x_max:
                continue
            xx = px + (t / x_max) * pw
            yy = py + ph - ((y - y_min) / (y_max - y_min)) * ph
            yy = max(py + 1, min(py + ph - 1, yy))
            pts.append((xx, yy))
        return pts

    y_specs = [
        (-16.0, 10.0, [-15, -10, -5, 0, 5, 10]),
        (-32.0, 20.0, [-30, -20, -10, 0, 10, 20]),
        (-22.0, 12.0, [-20, -10, 0, 10]),
    ]

    for r_i, (label, _, _, _, prim_col, _) in enumerate(MARINA_TARGETS):
        y_min, y_max, y_ticks = y_specs[r_i]
        for c_i, (ph_lbl, ku, kp, u_col) in enumerate([
            ("BEFORE (EXE F2B73590)", "before_unlocked", "before_pacer30", C_BEF_U),
            ("AFTER (EXE 41A97486)", "after_unlocked", "after_pacer30", C_AFT_U),
        ]):
            px = margin_l + c_i * (pw + gap_x)
            py = margin_t + r_i * (ph + gap_y)
            mu = all_metrics[ku]["ropes"][label][prim_col]
            mp = all_metrics[kp]["ropes"][label][prim_col]
            tr = mu["T_full_s"] / mp["T_full_s"]
            hr = mu["th_full_s"] / mp["th_full_s"]
            dz = (mu["z_eq"] - mp["z_eq"]) * 1000.0
            title = f"{ph_lbl} — {label}  |  T_U/T_P={tr:.3f}x  t1/2_U/P={hr:.3f}x  dz_eq={dz:+.1f}mm"
            draw_panel_frame(px, py, title, 4.0, y_min, y_max, y_ticks, "cm")

            pts_p = map_pts(px, py, mp["_tg"], mp["_y_cm"], 4.0, y_min, y_max)
            pts_u = map_pts(px, py, mu["_tg"], mu["_y_cm"], 4.0, y_min, y_max)
            draw.line(pts_p, fill=C_P30, width=4)
            draw_dashed_polyline(draw, pts_u, u_col, width=3, dash_px=13, gap_px=6)

            # Legend box (bottom-right)
            lx, ly = px + pw - 505, py + ph - 74
            draw.rectangle([lx, ly, px + pw - 10, py + ph - 10], fill=(255, 255, 255), outline=(190, 196, 208), width=1)
            draw.line([(lx + 12, ly + 18), (lx + 44, ly + 18)], fill=C_P30, width=4)
            draw.text((lx + 52, ly + 9), f"Pacer30 ({mp['osc_fps']:.1f} fps): T={mp['T_full_s']:.3f}s, t1/2={mp['th_full_s']:.3f}s", fill=(30, 35, 45), font=f_leg)
            draw_dashed_polyline(draw, [(lx + 12, ly + 44), (lx + 44, ly + 44)], u_col, width=3, dash_px=9, gap_px=4)
            draw.text((lx + 52, ly + 35), f"Unlocked ({mu['osc_fps']:.1f} fps): T={mu['T_full_s']:.3f}s, t1/2={mu['th_full_s']:.3f}s", fill=(30, 35, 45), font=f_leg)

    # Row 4: Sleep grace ramp [+0xec]
    lbl0, _, _, _, col0, _ = MARINA_TARGETS[0]
    for c_i, (ph_lbl, ku, kp, denom, u_col) in enumerate([
        ("BEFORE — Sleep Grace [+0xec] (90 frames)", "before_unlocked", "before_pacer30", 90.0, C_BEF_U),
        ("AFTER — Sleep Grace [+0xec] (Q16.16 = 3.00s Wall-Clock)", "after_unlocked", "after_pacer30", float(90 << 16), C_AFT_U),
    ]):
        px = margin_l + c_i * (pw + gap_x)
        py = margin_t + 3 * (ph + gap_y)
        mu = all_metrics[ku]["ropes"][lbl0][col0]
        mp = all_metrics[kp]["ropes"][lbl0][col0]
        draw_panel_frame(px, py, ph_lbl, 4.0, 0.0, 3.3, [0, 1, 2, 3], "eq_s", xlabel="Time since rope spawn (s)")

        # Target 3.00s vertical & horizontal dashed reference
        tx3 = px + int(round((3.0 / 4.0) * pw))
        ty3 = py + ph - int(round((3.0 / 3.3) * ph))
        draw_dashed_polyline(draw, [(tx3, py), (tx3, py + ph)], (120, 128, 142), width=2, dash_px=6, gap_px=6)
        draw_dashed_polyline(draw, [(px, ty3), (px + pw, ty3)], (120, 128, 142), width=2, dash_px=6, gap_px=6)

        pts_p = map_pts(px, py, mp["_tg"], (mp["_ec"] / denom) * 3.0, 4.0, 0.0, 3.3)
        pts_u = map_pts(px, py, mu["_tg"], (mu["_ec"] / denom) * 3.0, 4.0, 0.0, 3.3)
        draw.line(pts_p, fill=C_P30, width=4)
        draw_dashed_polyline(draw, pts_u, u_col, width=3, dash_px=13, gap_px=6)

        lx, ly = px + pw - 445, py + ph - 74
        draw.rectangle([lx, ly, px + pw - 10, py + ph - 10], fill=(255, 255, 255), outline=(190, 196, 208), width=1)
        draw.line([(lx + 12, ly + 18), (lx + 44, ly + 18)], fill=C_P30, width=4)
        draw.text((lx + 52, ly + 9), f"Pacer30: t90 = {mp['t90_game_s']:.3f}s ({mp['f90_frames']} frames)", fill=(30, 35, 45), font=f_leg)
        draw_dashed_polyline(draw, [(lx + 12, ly + 44), (lx + 44, ly + 44)], u_col, width=3, dash_px=9, gap_px=4)
        draw.text((lx + 52, ly + 35), f"Unlocked: t90 = {mu['t90_game_s']:.3f}s ({mu['f90_frames']} frames)", fill=(30, 35, 45), font=f_leg)

    img.save(out_png)


def main():
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    loaded = {}
    all_metrics = {}
    lines = []
    lines.append("=" * 108)
    lines.append("R60 F-15 phVerletCloth / ropeInstance BEFORE vs AFTER Dynamic Verification Report")
    lines.append("=" * 108)

    for key, dirname, is_after in RUNS:
        tsv = RUN_ROOT / dirname / "cloth_probe.tsv"
        inst_series, nan_inf = load_probe(tsv)
        loaded[key] = (inst_series, is_after)

        gt_28 = 0
        sub_k_all = defaultdict(int)
        sub_examples = []
        pool_dts = []
        for ptr, rows in inst_series.items():
            for r in rows:
                pdt, prv = r["pool_dt_step"], r["prev_dt"]
                if pdt > 0:
                    pool_dts.append(pdt)
                if pdt > (1.0 / 28.0) + 1e-6:
                    gt_28 += 1
                if pdt > 1e-5 and prv > 1e-5:
                    ratio = pdt / prv
                    k_est = int(round(ratio))
                    if abs(ratio - k_est) < 0.08 and 1 <= k_est <= 4:
                        sub_k_all[k_est] += 1
                        if k_est >= 2 and len(sub_examples) < 5:
                            sub_examples.append(
                                f"seq={r['main_seq']} dt_game={r['dt_game']:.5f} pool_dt={pdt:.5f} prev_dt={prv:.5f} k={k_est}"
                            )

        lines.append(f"\n[{key}] dir={dirname} unique_insts={len(inst_series)} nan_inf={nan_inf}")
        lines.append(
            f"  pool_dt_step: min={min(pool_dts):.6f}s med={np.median(pool_dts):.6f}s max={max(pool_dts):.6f}s | "
            f"inst_frames_dt>1/28s={gt_28} | k_hist={dict(sorted(sub_k_all.items()))}"
        )
        if sub_examples:
            lines.append("  substep k>=2 live samples: " + " ; ".join(sub_examples))

        all_metrics[key] = {
            "unique_insts": len(inst_series),
            "nan_inf": nan_inf,
            "inst_frames_dt_gt_1_28": gt_28,
            "k_hist": dict(sorted(sub_k_all.items())),
            "ropes": {},
        }
        for label, nv, nc, v0_t, prim_col, cols in MARINA_TARGETS:
            ptr, rows = match_rope(inst_series, nv, nc, v0_t)
            all_metrics[key]["ropes"][label] = {}
            for col in cols:
                m = analyze_col(rows, col, is_after)
                all_metrics[key]["ropes"][label][col] = m
            mp = all_metrics[key]["ropes"][label][prim_col]
            lines.append(
                f"  {label} ptr={ptr} prim={prim_col} osc_fps={mp['osc_fps']:.2f} post_fps={mp['post_fps']:.2f} "
                f"T_full={mp['T_full_s']:.4f}s (R2={mp['r2_full']:.4f}, T_dir={mp['T_dir_s']:.4f}s) "
                f"t1/2_full={mp['th_full_s']:.4f}s (t1/2_dir={mp['th_dir_s']:.4f}s) "
                f"z_eq={mp['z_eq']:.4f}m t90={mp['t90_game_s']:.3f}s({mp['f90_frames']}f) max_d={mp['max_dist_v0_m']:.2f}m"
            )

    lines.append("\n" + "=" * 108)
    lines.append("PAIRED RATIO SUMMARY — ALL 7 MOVING PROBE VERTICES (Full t=0.05..3.50s NLS & Direct Peak #1 Extrema)")
    lines.append("=" * 108)
    lines.append(
        f"{'Rope & Vertex':38s} | {'Phase':7s} | {'T_U/T_P (Full)':19s} | {'t1/2_U/P (Full)':19s} | "
        f"{'T_dir':7s} | {'th_dir':7s} | {'t90 U/P':13s} | {'dz_eq':7s}"
    )
    lines.append("-" * 128)
    for label, _, _, _, _, cols in MARINA_TARGETS:
        for col in cols:
            short = f"{label.split('(')[0].strip()} {col}"
            for ph, ku, kp in [
                ("BEFORE", "before_unlocked", "before_pacer30"),
                ("AFTER", "after_unlocked", "after_pacer30"),
                ("A30/B30", "after_pacer30", "before_pacer30"),
            ]:
                mu = all_metrics[ku]["ropes"][label][col]
                mp = all_metrics[kp]["ropes"][label][col]
                td = (mu["T_dir_s"] / mp["T_dir_s"]) if (mu["T_dir_s"] and mp["T_dir_s"]) else float("nan")
                hd = (mu["th_dir_s"] / mp["th_dir_s"]) if (mu["th_dir_s"] and mp["th_dir_s"]) else float("nan")
                lines.append(
                    f"{short:38s} | {ph:7s} | {mu['T_full_s']/mp['T_full_s']:.4f}x ({mu['T_full_s']:.3f}/{mp['T_full_s']:.3f}) | "
                    f"{mu['th_full_s']/mp['th_full_s']:.4f}x ({mu['th_full_s']:.3f}/{mp['th_full_s']:.3f}) | "
                    f"{td:6.3f}x | {hd:6.3f}x | {mu['t90_game_s']:5.3f}/{mp['t90_game_s']:5.3f}s | {(mu['z_eq']-mp['z_eq'])*1000:+5.1f}mm"
                )
            lines.append("-" * 128)

    # All-instance sleep check
    lines.append("\nALL-INSTANCE SLEEP WALL-CLOCK CHECK (including 59-72 fps spawn ropes):")
    for key, _, is_after in RUNS:
        inst_series, _ = loaded[key]
        th90 = (90 << 16) if is_after else 90
        recs = []
        for ptr, rows in inst_series.items():
            ec = np.array([r["sleep_ec"] for r in rows])
            tg = np.array([r["main_ms"] / 1000.0 for r in rows])
            dt = np.array([r["dt_game"] for r in rows])
            idx0 = np.where(ec > 0)[0]
            idx90 = np.where(ec >= th90)[0]
            if len(idx0) > 0 and idx0[0] > 0 and len(idx90) > 0:
                i0, i1 = int(idx0[0] - 1), int(idx90[0])
                recs.append((rows[0]["n_verts"], float(1.0 / np.mean(dt[i0:i1+1])), float(tg[i1] - tg[i0]), int(rows[i1]["main_seq"] - rows[i0]["main_seq"])))
        vals = [x[2] for x in recs]
        lines.append(
            f"  [{key:16s}] n={len(recs)} t90_game: min={min(vals):.3f}s med={np.median(vals):.3f}s max={max(vals):.3f}s | "
            + ", ".join(f"nv{nv}@{fps:.0f}fps:{t:.3f}s({fr}f)" for nv, fps, t, fr in recs)
        )

    rep = "\n".join(lines) + "\n"
    (OUT_DIR / "r60_dynamic_report.txt").write_text(rep, encoding="utf-8")
    sys.stdout.write(rep)

    # Save clean JSON
    clean = {}
    for k, v in all_metrics.items():
        clean[k] = {rk: rv for rk, rv in v.items() if rk != "ropes"}
        clean[k]["ropes"] = {
            rl: {
                c: {mk: mv for mk, mv in cm.items() if not mk.startswith("_")}
                for c, cm in rm.items()
            }
            for rl, rm in v["ropes"].items()
        }
    (OUT_DIR / "r60_dynamic_metrics.json").write_text(json.dumps(clean, indent=2), encoding="utf-8")

    out_png = OUT_DIR / "r60_before_after_ropes.png"
    render_pil_figure(all_metrics, out_png)
    print(f"Saved PIL figure: {out_png} ({out_png.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
