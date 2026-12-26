#!/usr/bin/env python3
"""Round 64 (F-03 WindNew AeroWake dt Injection & Projection Iteration Time-Basing)
Offline & Live RX 9070 2560x1440 Quantitative Dynamic Analysis.

Produces under `build/runs/r64_f03_windnew/analysis/`:
  - r64_summary.json: full structured metrics for all 4 paired US-1 curb runs + NewGame regression
  - r64_windnew_curves.png: BEFORE vs AFTER 4-panel time-series & summary curves
  - contact_sheet_t08s.png, contact_sheet_t18s.png, contact_sheet_t28s.png: 2x2 BEFORE/AFTER visual comparison
"""
from __future__ import annotations
import os

import json
import math
import pathlib
import re
import statistics
import subprocess
from typing import Any

import numpy as np
from PIL import Image, ImageDraw

REPO = pathlib.Path(__file__).resolve().parents[2]
RUN_ROOT = REPO / "build" / "runs" / "r64_f03_windnew"
OUT_DIR = RUN_ROOT / "analysis"

XBOX_REF = pathlib.Path(
    os.environ.get("GTA6_XBOX_REF_IMG", "")
)
R60_REF = REPO / "build" / "runs" / "r60_f15_cloth_fix" / "after_newgame_reg_1440p" / "captures" / "out_f16735_t51.0s.png"
R63_REF_DIR = REPO / "build" / "runs" / "r63_f02_weathering" / "after_newgame_reg_1440p" / "captures"

# Roadside foliage ROIs in 1280x720 downscaled RawMp4 space (exact 0.5x of 2560x1440):
#   - red_tree_right: bright red flowering tree right next to US-1 intersection (x=1150..1280, y=50..320)
#   - roadside_palms_left: palms & bushes across US-1 lanes (x=140..520, y=210..345)
FOLIAGE_ROIS_720 = {
    "red_tree_right": (1150, 50, 1280, 320),
    "roadside_palms": (140, 210, 520, 345),
}


def parse_profile_report(path: pathlib.Path) -> dict[str, Any]:
    out: dict[str, Any] = {}
    if not path.exists():
        return out
    txt = path.read_text(encoding="utf-8", errors="replace")
    m_win = re.search(r"Window\s*:\s*t_anc=([\d.]+)s\.\.([\d.]+)s\s*\|\s*Frames #(\d+)\.\.#(\d+)\s*\((\d+) frames", txt)
    if m_win:
        out["win_t_anc"] = [float(m_win.group(1)), float(m_win.group(2))]
        out["win_frames"] = int(m_win.group(5))
    m_st = re.search(
        r"Steady-State 3D:\s*([\d.]+)\s*ms/frame\s*\(([\d.]+)\s*fps\)\s*\|\s*1% low[^=]*=([\d.]+)\s*ms\s*\(([\d.]+)\s*fps\)\s*\|\s*0\.1% low=([\d.]+)\s*ms\s*\|\s*max_1f=([\d.]+)\s*ms",
        txt,
    )
    if m_st:
        out["avg_ms"] = float(m_st.group(1))
        out["avg_fps"] = float(m_st.group(2))
        out["p1_low_ms"] = float(m_st.group(3))
        out["p1_low_fps"] = float(m_st.group(4))
        out["p01_low_ms"] = float(m_st.group(5))
        out["max_1f_ms"] = float(m_st.group(6))
    for key, pat in [
        ("copy_buf_b_f", r"Runtime CopyBufferRegion B/frame:\s*([\d.]+)\s*B"),
        ("shader_comp_f", r"Runtime shader compiles / frame\s*:\s*([\d.]+)"),
        ("dyncbv_bsrv_f", r"Dynamic CBV \+ BoundedSRV / frame:\s*([\d.]+)"),
        ("tex_reup_f", r"Texture re-uploads \(reup\)/frame\s*:\s*([\d.]+)"),
        ("ring_b_f", r"Transient ring bytes & wraps\s*:\s*([\d.]+)\s*B/f"),
    ]:
        m = re.search(pat, txt)
        if m:
            out[key] = float(m.group(1))
    # Extract [3C] GPU timing of CS_ProjectionIteration (program hash 134f82680dbd1016 on Q_COMP)
    m_proj = re.search(r"134f82680dbd1016>\s*\|\s*([\d.]+)\s*\|\s*([\d.]+)%\s*\|\s*([\d.]+)%\s*\|\s*([\d.]+)", txt)
    if m_proj:
        out["proj_iter_gpu_ms_f"] = float(m_proj.group(1))
        out["proj_iter_gpu_disp_f"] = float(m_proj.group(4))
    return out


def parse_frame_times(path: pathlib.Path, win_start: float = 2.0, win_end: float = 32.0) -> dict[str, Any]:
    if not path.exists():
        return {}
    all_ms = []
    win_ms = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines()[1:]:
        parts = line.split("\t")
        if len(parts) < 5:
            continue
        try:
            t_settle = float(parts[3])
            ms = float(parts[4])
        except ValueError:
            continue
        all_ms.append(ms)
        if win_start <= t_settle <= win_end:
            win_ms.append(ms)
    arr = win_ms if win_ms else all_ms
    if not arr:
        return {}
    s = sorted(arr)
    n1 = max(1, len(s) // 100)
    return {
        "n_frames": len(arr),
        "avg_ms": round(statistics.mean(arr), 3),
        "avg_fps": round(1000.0 / statistics.mean(arr), 2),
        "p1_low_ms": round(statistics.mean(s[-n1:]), 3),
        "gt_33_3ms": sum(1 for v in arr if v > 33.3),
    }


def parse_timing_dispatch(path: pathlib.Path) -> dict[str, Any]:
    out: dict[str, Any] = {}
    if not path.exists():
        return out
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if line.startswith("#"):
            m_fps = re.search(r"actual_avg_fps=([\d.]+)", line)
            if m_fps:
                out["window_fps"] = float(m_fps.group(1))
            continue
        parts = line.split("\t")
        if len(parts) < 9 or not parts[0].startswith("win_"):
            continue
        name = parts[1]
        if "WindNew:" in name:
            short = name.split("WindNew:", 1)[1].split("_")[0] + "_" + name.split("WindNew:", 1)[1].split("_")[1]
            out[name] = {
                "count": int(parts[3]),
                "per_frame": float(parts[6]),
                "per_sec": float(parts[7]),
            }
    return out


def analyze_wind_probe(run_dir: pathlib.Path, settle_window_sec: float = 30.0) -> dict[str, Any]:
    jsonl = run_dir / "wind_probe.jsonl"
    if not jsonl.exists():
        return {}
    rows = [json.loads(l) for l in jsonl.read_text(encoding="utf-8").splitlines() if l.strip()]
    # Identify teleport settle time from gta6pc.log so probe aligns exactly with t_settle = [2.0 .. 32.0]s!
    settle_t_abs = None
    pc_log = run_dir / "gta6pc.log"
    if pc_log.exists():
        m = re.search(r"\[\s*([\d.]+)s\]\s*\[TELEPORT_SETTLED\]", pc_log.read_text(encoding="utf-8", errors="replace"))
        if m:
            # Find matching probe wall-clock offset: last row t corresponds roughly to ExitAfterSettle (34.0s after settle)
            pass
    # Even more reliable: detect when g0.orig jumps to [-2469..-2465, -5910..-5905] (the US-1 curb grid origin)!
    act_rows = [r for r in rows if r.get("g0") and r["g0"].get("dt_this", 0) > 0 and r["g0"].get("field")]
    if not act_rows:
        return {}
    t_end = act_rows[-1]["t"]
    # Steady measurement window: ExitAfterSettle=34.0, ProfAfterSettle=2.0:30.0 => [t_end - 32.0, t_end - 2.0]
    t_w0 = t_end - 32.0
    t_w1 = t_end - 2.0
    win = [r for r in act_rows if t_w0 <= r["t"] <= t_w1]
    if len(win) < 50:
        win = act_rows

    out: dict[str, Any] = {
        "total_active_samples": len(act_rows),
        "window_samples": len(win),
        "t_window": [round(t_w0, 2), round(t_w1, 2)],
        "modes_in_win": sorted({r.get("mode") for r in win}),
    }
    for g in ["g0", "g1"]:
        sub = [r for r in win if r.get(g) and r[g].get("field") and r[g].get("dt_this", 0) > 0]
        if not sub:
            continue
        em = [r[g]["field"]["exc_max"] for r in sub]
        ep = [r[g]["field"]["exc_p99"] for r in sub]
        er = [r[g]["field"]["exc_rms"] for r in sub]
        dv = [r[g]["field"]["div_rms"] for r in sub]
        dm = [r[g]["field"]["div_max"] for r in sub]
        p50s = [r[g]["field"]["p50"] for r in sub]
        wk = [r[g]["wakes"] for r in sub]
        dt = [r[g]["dt_this"] for r in sub]
        dp = [r[g]["dt_prev"] for r in sub]
        nan_cnt = sum(1 for v in em + dv if not math.isfinite(v))
        p95 = lambda xs: sorted(xs)[int(0.95 * (len(xs) - 1))]
        # Wake-present subset (wakes >= 1)
        wk_sub = [r for r in sub if r[g]["wakes"] > 0]
        wk_em = [r[g]["field"]["exc_max"] for r in wk_sub] if wk_sub else [0.0]
        wk_ep = [r[g]["field"]["exc_p99"] for r in wk_sub] if wk_sub else [0.0]
        wk_dv = [r[g]["field"]["div_rms"] for r in wk_sub] if wk_sub else [0.0]
        # Time-series bucketed every 1.0s over the 30s window for plotting
        ts_t, ts_exc_max, ts_exc_p99, ts_div_rms, ts_wakes = [], [], [], [], []
        for s_idx in range(30):
            b0 = t_w0 + s_idx
            b1 = b0 + 1.0
            bs = [r for r in sub if b0 <= r["t"] < b1]
            if bs:
                ts_t.append(s_idx + 2.5)
                ts_exc_max.append(round(statistics.mean(r[g]["field"]["exc_max"] for r in bs), 4))
                ts_exc_p99.append(round(statistics.mean(r[g]["field"]["exc_p99"] for r in bs), 4))
                ts_div_rms.append(round(statistics.mean(r[g]["field"]["div_rms"] for r in bs), 5))
                ts_wakes.append(round(statistics.mean(r[g]["wakes"] for r in bs), 2))
        out[g] = {
            "n": len(sub),
            "dx": sub[-1][g]["dx"],
            "dims": sub[-1][g]["dims"],
            "orig_last": sub[-1][g]["orig"],
            "dt_this_med_ms": round(statistics.median(dt) * 1000.0, 3),
            "dt_prev_med_ms": round(statistics.median(dp) * 1000.0, 3),
            "wakes_mean": round(statistics.mean(wk), 2),
            "wakes_med": round(statistics.median(wk), 1),
            "wakes_max": max(wk),
            "p50_med": round(statistics.median(p50s), 3),
            "exc_max_mean": round(statistics.mean(em), 3),
            "exc_max_p50": round(statistics.median(em), 3),
            "exc_max_p95": round(p95(em), 3),
            "exc_max_peak": round(max(em), 3),
            "exc_p99_mean": round(statistics.mean(ep), 3),
            "exc_p99_p95": round(p95(ep), 3),
            "exc_rms_mean": round(statistics.mean(er), 3),
            "div_rms_mean": round(statistics.mean(dv), 4),
            "div_rms_p95": round(p95(dv), 4),
            "div_max_p95": round(p95(dm), 3),
            "div_max_peak": round(max(dm), 3),
            "wake_pos_exc_max_mean": round(statistics.mean(wk_em), 3),
            "wake_pos_exc_p99_mean": round(statistics.mean(wk_ep), 3),
            "wake_pos_div_rms_mean": round(statistics.mean(wk_dv), 4),
            "nan_count": nan_cnt,
            "ts": {
                "t_settle": ts_t,
                "exc_max": ts_exc_max,
                "exc_p99": ts_exc_p99,
                "div_rms": ts_div_rms,
                "wakes": ts_wakes,
            },
        }
    return out


def analyze_raw_mp4(mp4_path: pathlib.Path) -> dict[str, Any]:
    if not mp4_path.exists():
        return {}
    import imageio_ffmpeg
    ffmpeg = imageio_ffmpeg.get_ffmpeg_exe()
    cmd = [
        ffmpeg, "-v", "error", "-i", str(mp4_path),
        "-vf", "scale=1280:720", "-f", "rawvideo", "-pix_fmt", "rgb24", "-",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE)
    assert proc.stdout is not None
    frame_bytes = 1280 * 720 * 3
    prev_rois: dict[str, np.ndarray] = {}
    motion: dict[str, list[float]] = {k: [] for k in FOLIAGE_ROIS_720}
    magenta_px = 0
    n_frames = 0
    while True:
        buf = proc.stdout.read(frame_bytes)
        if len(buf) < frame_bytes:
            break
        arr = np.frombuffer(buf, dtype=np.uint8).reshape((720, 1280, 3))
        if n_frames % 5 == 0:
            magenta_px += int(np.count_nonzero((arr[:, :, 0] > 220) & (arr[:, :, 1] < 40) & (arr[:, :, 2] > 220)))
        for k, (x0, y0, x1, y1) in FOLIAGE_ROIS_720.items():
            patch = arr[y0:y1, x0:x1].astype(np.float32)
            if k in prev_rois:
                motion[k].append(float(np.abs(patch - prev_rois[k]).mean()))
            prev_rois[k] = patch
        n_frames += 1
    proc.wait()
    res: dict[str, Any] = {"mp4_frames": n_frames, "magenta_pixels_sampled": magenta_px}
    for k, vals in motion.items():
        if vals:
            res[f"{k}_mad_mean"] = round(statistics.mean(vals), 3)
            res[f"{k}_mad_p95"] = round(sorted(vals)[int(0.95 * (len(vals) - 1))], 3)
    return res


def compare_images(p_a: pathlib.Path, p_b: pathlib.Path) -> dict[str, Any]:
    a = Image.open(p_a).convert("RGB")
    b = Image.open(p_b).convert("RGB")
    if a.size != b.size:
        b = b.resize(a.size, Image.Resampling.BICUBIC)
    aa = np.asarray(a, dtype=np.float32)
    bb = np.asarray(b, dtype=np.float32)
    mae = float(np.abs(aa - bb).mean())
    mse = float(((aa - bb) ** 2).mean())
    psnr = 99.0 if mse < 1e-12 else float(10.0 * math.log10((255.0 ** 2) / mse))
    mag = int(np.count_nonzero((aa[:, :, 0] > 220) & (aa[:, :, 1] < 40) & (aa[:, :, 2] > 220)))
    return {"size": list(a.size), "psnr_db": round(psnr, 3), "mae": round(mae, 3), "magenta_pixels": mag}


def make_contact_sheets(runs: dict[str, pathlib.Path], out_dir: pathlib.Path) -> list[str]:
    sheets = []
    # Match capture index 0 (t_settle=8s), 1 (18s), 2 (28s)
    labels = [
        ("before_unlocked", "BEFORE Unlocked (R63)"),
        ("before_pacer30", "BEFORE Pacer30 (30 fps Anchor)"),
        ("after_unlocked", "AFTER Unlocked (R64 F-03)"),
        ("after_pacer30", "AFTER Pacer30 (30 fps Anchor)"),
    ]
    for idx, ttag in [(0, "t08s"), (1, "t18s"), (2, "t28s")]:
        tiles = []
        ok = True
        for key, title in labels:
            caps = sorted((runs[key] / "captures").glob("out_*.png"))
            if len(caps) <= idx:
                ok = False
                break
            im = Image.open(caps[idx]).convert("RGB").resize((1280, 720), Image.Resampling.LANCZOS)
            dr = ImageDraw.Draw(im)
            dr.rectangle([0, 0, 560, 34], fill=(0, 0, 0))
            dr.text((12, 9), f"{title} | {caps[idx].name}", fill=(255, 255, 255))
            tiles.append(im)
        if not ok:
            continue
        sheet = Image.new("RGB", (2560, 1440))
        sheet.paste(tiles[0], (0, 0))
        sheet.paste(tiles[1], (1280, 0))
        sheet.paste(tiles[2], (0, 720))
        sheet.paste(tiles[3], (1280, 720))
        p = out_dir / f"contact_sheet_{ttag}.png"
        sheet.save(p)
        sheets.append(str(p))
    return sheets


def save_curve_plot(report: dict[str, Any], out_path: pathlib.Path) -> None:
    from PIL import Image, ImageDraw, ImageFont

    W, H = 1600, 1000
    img = Image.new("RGB", (W, H), (250, 250, 252))
    draw = ImageDraw.Draw(img)
    try:
        font = ImageFont.truetype("C:/Windows/Fonts/consola.ttf", 14)
        font_b = ImageFont.truetype("C:/Windows/Fonts/consolab.ttf", 16)
        font_t = ImageFont.truetype("C:/Windows/Fonts/consolab.ttf", 20)
    except Exception:
        font = font_b = font_t = ImageFont.load_default()

    draw.text((24, 14), "R64 F-03 WindNew — RX 9070 2560x1440 US-1 Highway Curb (BEFORE vs AFTER)", fill=(20, 20, 25), font=font_t)

    styles = [
        ("before_unlocked", (214, 39, 40),  "BEFORE Unlocked"),
        ("before_pacer30",  (255, 127, 14), "BEFORE Pacer30 (30fps)"),
        ("after_unlocked",  (31, 119, 180), "AFTER Unlocked (R64)"),
        ("after_pacer30",   (44, 160, 44),  "AFTER Pacer30 (30fps)"),
    ]
    runs = report["runs"]

    def draw_ts_panel(px: int, py: int, pw: int, ph: int, title: str, field: str, ylabel: str) -> None:
        pad_l, pad_r, pad_t, pad_b = 70, 20, 40, 44
        x0, y0, x1, y1 = px + pad_l, py + pad_t, px + pw - pad_r, py + ph - pad_b
        draw.rectangle([px, py, px + pw, py + ph], fill=(255, 255, 255), outline=(210, 214, 220))
        draw.text((px + 14, py + 10), title, fill=(25, 25, 30), font=font_b)
        draw.rectangle([x0, y0, x1, y1], outline=(160, 165, 175))

        vals = []
        for k, _, _ in styles:
            ts = runs.get(k, {}).get("wind_probe", {}).get("g0", {}).get("ts")
            if ts and ts.get(field):
                vals.extend(ts[field])
        ymax = max(vals) * 1.12 if vals else 1.0
        if ymax <= 0:
            ymax = 1.0

        # Grid lines + Y labels
        for i in range(5):
            frac = i / 4.0
            yy = int(y1 - frac * (y1 - y0))
            draw.line([(x0, yy), (x1, yy)], fill=(235, 238, 242), width=1)
            val = frac * ymax
            lbl = f"{val:.3f}" if ymax < 0.5 else f"{val:.1f}"
            draw.text((px + 8, yy - 7), lbl, fill=(90, 95, 105), font=font)
        # X labels (2..32s)
        for sec in (2, 8, 14, 20, 26, 32):
            xx = int(x0 + ((sec - 2.0) / 30.0) * (x1 - x0))
            draw.line([(xx, y0), (xx, y1)], fill=(240, 242, 246), width=1)
            draw.text((xx - 12, y1 + 6), f"{sec}s", fill=(90, 95, 105), font=font)
        draw.text((x0 + (x1 - x0) // 2 - 45, y1 + 24), "t_settle (s)", fill=(70, 75, 85), font=font)
        draw.text((x1 - 110, py + 12), ylabel, fill=(90, 95, 105), font=font)

        # Series polylines
        for k, col, _ in styles:
            ts = runs.get(k, {}).get("wind_probe", {}).get("g0", {}).get("ts")
            if not ts or not ts.get("t_settle"):
                continue
            pts = []
            for t, v in zip(ts["t_settle"], ts[field]):
                xx = x0 + max(0.0, min(1.0, (t - 2.0) / 30.0)) * (x1 - x0)
                yy = y1 - max(0.0, min(1.0, v / ymax)) * (y1 - y0)
                pts.append((xx, yy))
            if len(pts) >= 2:
                draw.line(pts, fill=col, width=3)

        # Legend
        lx, ly = x0 + 10, y0 + 8
        for _, col, lbl in styles:
            draw.line([(lx, ly + 7), (lx + 22, ly + 7)], fill=col, width=3)
            draw.text((lx + 28, ly), lbl, fill=(35, 35, 40), font=font)
            ly += 18

    draw_ts_panel(20, 56, 770, 445, "Grid 0 (dx=1m) Wake Speed Excess Max (m/s)", "exc_max", "m/s")
    draw_ts_panel(810, 56, 770, 445, "Grid 0 (dx=1m) Wake Speed Excess p99 (m/s)", "exc_p99", "m/s")
    draw_ts_panel(20, 520, 770, 445, "Grid 0 (dx=1m) 3D Velocity Divergence RMS (1/s)", "div_rms", "1/s")

    # Panel 4: Summary grouped bar chart
    px, py, pw, ph = 810, 520, 770, 445
    pad_l, pad_r, pad_t, pad_b = 70, 20, 40, 58
    x0, y0, x1, y1 = px + pad_l, py + pad_t, px + pw - pad_r, py + ph - pad_b
    draw.rectangle([px, py, px + pw, py + ph], fill=(255, 255, 255), outline=(210, 214, 220))
    draw.text((px + 14, py + 10), "Summary: g0 Wake Excess & Projection Dispatches/Frame", fill=(25, 25, 30), font=font_b)
    draw.rectangle([x0, y0, x1, y1], outline=(160, 165, 175))

    keys = ["before_unlocked", "before_pacer30", "after_unlocked", "after_pacer30"]
    short_lbls = ["BEF Unl", "BEF 30", "AFT Unl", "AFT 30"]
    v_exc = [runs.get(k, {}).get("wind_probe", {}).get("g0", {}).get("exc_max_mean", 0.0) for k in keys]
    v_p99 = [runs.get(k, {}).get("wind_probe", {}).get("g0", {}).get("exc_p99_mean", 0.0) for k in keys]
    v_prj = [runs.get(k, {}).get("dispatch", {}).get("WindNew:CS_ProjectionIteration_51f8fc6e_Wrapped", {}).get("per_frame", 0.0) for k in keys]
    ymax = max(v_exc + v_p99 + v_prj + [10.0]) * 1.18
    for i in range(5):
        frac = i / 4.0
        yy = int(y1 - frac * (y1 - y0))
        draw.line([(x0, yy), (x1, yy)], fill=(235, 238, 242), width=1)
        draw.text((px + 12, yy - 7), f"{frac * ymax:.1f}", fill=(90, 95, 105), font=font)

    bar_cols = [(31, 119, 180), (44, 160, 44), (255, 127, 14)]
    bar_lbls = ["g0 exc_max mean (m/s)", "g0 exc_p99 mean (m/s)", "ProjIter disp/frame"]
    grp_w = (x1 - x0) / 4.0
    bw = int(grp_w * 0.24)
    for gi, sl in enumerate(short_lbls):
        gx = x0 + (gi + 0.5) * grp_w
        vals_g = [v_exc[gi], v_p99[gi], v_prj[gi]]
        for bi, (val, col) in enumerate(zip(vals_g, bar_cols)):
            bx0 = int(gx + (bi - 1.5) * bw)
            bx1 = bx0 + bw - 4
            by = int(y1 - (val / ymax) * (y1 - y0))
            draw.rectangle([bx0, by, bx1, y1], fill=col)
            draw.text((bx0 + 2, by - 16), f"{val:.2f}", fill=(30, 30, 35), font=font)
        draw.text((int(gx) - 30, y1 + 8), sl, fill=(40, 40, 45), font=font_b)

    lx = x0 + 10
    for col, lbl in zip(bar_cols, bar_lbls):
        draw.rectangle([lx, y1 + 34, lx + 14, y1 + 48], fill=col)
        draw.text((lx + 20, y1 + 33), lbl, fill=(35, 35, 40), font=font)
        lx += 220

    img.save(out_path)


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    run_dirs = {
        "before_unlocked": RUN_ROOT / "before_us1_curb_unlocked_1440p",
        "before_pacer30":  RUN_ROOT / "before_us1_curb_pacer30_1440p",
        "after_unlocked":  RUN_ROOT / "after_us1_curb_unlocked_1440p",
        "after_pacer30":   RUN_ROOT / "after_us1_curb_pacer30_1440p",
    }
    report: dict[str, Any] = {"runs": {}}
    for key, rdir in run_dirs.items():
        if not rdir.exists():
            continue
        print(f"Analyzing {key} ({rdir.name})...")
        report["runs"][key] = {
            "dir": str(rdir),
            "profile": parse_profile_report(rdir / "profile_report.txt"),
            "frame_times": parse_frame_times(rdir / "frame_times_3d.tsv", 2.0, 32.0),
            "dispatch": parse_timing_dispatch(rdir / "timing_dispatch_summary.tsv"),
            "wind_probe": analyze_wind_probe(rdir),
            "video": analyze_raw_mp4(rdir / "raw_backbuffer.mp4"),
        }

    # NewGame regression frame audit
    ng_dir = RUN_ROOT / "after_newgame_reg_1440p"
    if ng_dir.exists():
        ng: dict[str, Any] = {
            "profile": parse_profile_report(ng_dir / "profile_report.txt"),
            "frame_times": parse_frame_times(ng_dir / "frame_times_3d.tsv", -999.0, 999.0),
        }
        caps = sorted((ng_dir / "captures").glob("out_*.png"))
        if caps:
            cap_p = caps[-1]
            ng["capture"] = str(cap_p)
            if XBOX_REF.exists():
                ng["vs_xbox_ref"] = compare_images(cap_p, XBOX_REF)
            if R60_REF.exists():
                ng["vs_r60_ref"] = compare_images(cap_p, R60_REF)
            r63_caps = sorted(R63_REF_DIR.glob("out_*.png")) if R63_REF_DIR.exists() else []
            if r63_caps:
                ng["vs_r63_ref"] = compare_images(cap_p, r63_caps[-1])
        report["newgame_reg"] = ng

    if all(d.exists() for d in run_dirs.values()):
        report["contact_sheets"] = make_contact_sheets(run_dirs, OUT_DIR)
        save_curve_plot(report, OUT_DIR / "r64_windnew_curves.png")

    (OUT_DIR / "r64_summary.json").write_text(json.dumps(report, indent=2), encoding="utf-8")

    # Print compact console summary
    print("\n================ R64 F-03 DYNAMIC SUMMARY ================")
    for key in ["before_unlocked", "before_pacer30", "after_unlocked", "after_pacer30"]:
        r = report["runs"].get(key)
        if not r:
            continue
        p = r["profile"]
        ft = r["frame_times"]
        g0 = r["wind_probe"].get("g0", {})
        g1 = r["wind_probe"].get("g1", {})
        dp_wake = r["dispatch"].get("WindNew:CS_ApplyAeroWakesToWindField_c3811a3f_Wrapped", {})
        dp_proj = r["dispatch"].get("WindNew:CS_ProjectionIteration_51f8fc6e_Wrapped", {})
        vid = r["video"]
        print(
            f"{key:16s} | {p.get('avg_ms')}ms ({p.get('avg_fps')}fps) 1%low={p.get('p1_low_ms')}ms >33.3={ft.get('gt_33_3ms')} "
            f"| Proj={dp_proj.get('per_frame')}/f ({dp_proj.get('per_sec')}/s, gpu={p.get('proj_iter_gpu_ms_f')}ms/f) "
            f"| g0: w={g0.get('wakes_mean')} exc_max={g0.get('exc_max_mean')}(p95={g0.get('exc_max_p95')}) exc_p99={g0.get('exc_p99_mean')} div={g0.get('div_rms_mean')} nan={g0.get('nan_count')} "
            f"| g1: exc_max={g1.get('exc_max_mean')} exc_p99={g1.get('exc_p99_mean')} div={g1.get('div_rms_mean')} "
            f"| mag={vid.get('magenta_pixels_sampled')}"
        )
    if "newgame_reg" in report:
        ng = report["newgame_reg"]
        p = ng["profile"]
        print(
            f"\nNewGame 1440p Reg | {p.get('avg_ms')}ms ({p.get('avg_fps')}fps) 1%low={p.get('p1_low_ms')}ms "
            f"| vs_xbox={ng.get('vs_xbox_ref')} | vs_r63={ng.get('vs_r63_ref')}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
