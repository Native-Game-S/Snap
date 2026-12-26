#!/usr/bin/env python3
"""Round 63 (F-02 weathering:CS_Accumulate) Offline & Live Dynamic Quantitative Analysis.

Produces:
  1. Exact D3D12 IEEE-754 f32 UNORM8 128x128 simulation across 30/60/120/240 fps
     (BEFORE hard -1/255 + fixed CB decay vs AFTER stochastic blue-noise rounding + d30^(30*dt)):
       - Pure drying half-life t50, t10, t_all_zero, sticking@1/255 check
       - Active-rain 3Hz/4Hz stamp steady-state wetness invariance
       - Pause (dt=0 -> d_eff=1.0) exact 0-drift verification across 1,000 frames
  2. Live RX 9070 2560x1440 4-run telemetry & profiler audit
     (before/after x unlocked/pacer30): fps, 1% low, >33.3ms (from frame_times_3d.tsv col 4),
     runtime transfers (all 0), live dt (probe key "dt"), rain/wet_fade/wet_t1/t2,
     effective CB+48 & CB+152.
  3. Live RawMp4 (1280x720 downscaled from 2560x1440, 1:1 unique game frames, dropped=0)
     wall-clock aligned to `frame_times_3d.tsv` `t_settle_sec` covering BOTH active rain
     (`t_settle in [1..9]s`) AND post-rain drying (`t_settle in [10..32]s`), magenta=0 check,
     plus 2x2 visual contact sheets (`contact_sheet_t{05,12,25}s.png`) and curve plot
     (`r63_weathering_curves.png`).
  4. NewGame 2560x1440 steady-state & fixed regression frame ("是为了我妈才偷的" t51.0s)
     PSNR / MAE / magenta check vs Xbox Series X reference and R60 baseline.

Outputs under `build/runs/r63_f02_weathering/analysis/`.
"""
from __future__ import annotations
import os

import json
import math
import pathlib
import re
import struct
import subprocess
from typing import Any

import numpy as np
from PIL import Image, ImageDraw

REPO = pathlib.Path(__file__).resolve().parents[2]
RUN_ROOT = REPO / "build" / "runs" / "r63_f02_weathering"
OUT_DIR = RUN_ROOT / "analysis"
XBOX_REF = pathlib.Path(
    os.environ.get("GTA6_XBOX_REF_IMG", "")
)
R60_REF = (
    REPO
    / "build"
    / "runs"
    / "r60_f15_cloth_fix"
    / "after_newgame_reg_1440p"
    / "captures"
    / "out_f16735_t51.0s.png"
)

# Static open-asphalt wet road ROIs in 1280x720 downscaled MP4 space (exact 0.5x of 2560x1440)
ROAD_ROIS_720 = {
    "road_fg_left": (90, 460, 590, 690),
    "road_fg_right": (960, 460, 1250, 690),
    "road_mid_cones": (160, 370, 560, 460),
}


def wang32(h: int) -> int:
    h &= 0xFFFFFFFF
    h ^= h >> 16
    h = (h * 0x7FEB352D) & 0xFFFFFFFF
    h ^= h >> 15
    h = (h * 0x846CA68B) & 0xFFFFFFFF
    h ^= h >> 16
    return h


def f32_bits(x: float) -> int:
    return struct.unpack("<I", struct.pack("<f", x))[0]


def run_offline_unorm8_sim() -> dict[str, Any]:
    """Exact D3D12 IEEE-754 f32 UNORM8 simulation comparing BEFORE vs AFTER across 30/60/120/240 fps."""
    N = 128
    ys, xs = np.meshgrid(np.arange(N, dtype=np.float32), np.arange(N, dtype=np.float32), indexing="ij")
    dot = np.float32(0.06711056) * xs + np.float32(0.00583715) * ys
    dot = dot - np.floor(dot)
    ign = np.float32(52.9829189) * dot
    ign = (ign - np.floor(ign)).astype(np.float32)

    c255 = np.float32(255.0)
    inv255 = np.float32(1.0) / c255
    neg_inv255 = np.float32(-1.0) / c255

    # Per D3D12 Functional Spec §3.2.3.4: UNORM8 -> float32 is exact IEEE-754 float32(c) / 255.0f.
    def unorm8_load(grid: np.ndarray) -> np.ndarray:
        return grid.astype(np.float32) / c255

    def step_before(grid: np.ndarray, d30: float) -> np.ndarray:
        prev = unorm8_load(grid)
        v = np.minimum(prev * np.float32(d30), prev + neg_inv255)
        v = np.clip(v, np.float32(0.0), np.float32(1.0))
        return np.floor(v * c255 + np.float32(0.5)).astype(np.uint8)

    def step_after(grid: np.ndarray, d_eff: float, t_sec: float, salt: int = 0x9E3779B9) -> np.ndarray:
        prev = unorm8_load(grid)
        h = wang32(((salt ^ f32_bits(t_sec)) * 0x9E3779B1) & 0xFFFFFFFF)
        phi = np.float32((h >> 8) * (1.0 / 16777216.0))
        u = ign + phi
        u = u - np.floor(u)
        clamped = np.clip(prev * np.float32(d_eff), np.float32(0.0), np.float32(1.0))
        scaled = clamped * c255
        k = np.floor(scaled)
        frac = scaled - k
        step = np.where(u < frac, np.float32(1.0), np.float32(0.0))
        out = (k + step) * inv255
        return np.floor(out * c255 + np.float32(0.5)).astype(np.uint8)

    results: dict[str, Any] = {"pure_decay": {}, "active_rain_ss": {}, "pause_check": {}}

    for label, d30, max_sec in [("ch12_d080", 0.80, 3.0), ("ch34_d097", 0.97, 15.0)]:
        exact_t50 = math.log(0.5) / (30.0 * math.log(d30))
        exact_t10 = math.log(0.1) / (30.0 * math.log(d30))
        block: dict[str, Any] = {
            "d30": d30,
            "exact_t50_s": round(exact_t50, 4),
            "exact_t10_s": round(exact_t10, 4),
        }
        for mode in ("before", "after"):
            block[mode] = {}
            for fps in (30, 60, 120, 240):
                dt = 1.0 / fps
                d_eff = d30 ** (30.0 * dt)
                grid = np.full((N, N), 255, dtype=np.uint8)
                t_sec = 42.0
                t50 = t10 = t0 = None
                curve = [(0.0, 1.0)]
                n_steps = int(round(max_sec * fps))
                sample_every = max(1, fps // 30)
                for s in range(1, n_steps + 1):
                    t_sec += dt
                    grid = step_before(grid, d30) if mode == "before" else step_after(grid, d_eff, t_sec)
                    mean = float(grid.mean()) / 255.0
                    el = s * dt
                    if t50 is None and mean <= 0.5:
                        t50 = el
                    if t10 is None and mean <= 0.1:
                        t10 = el
                    if t0 is None and int(grid.max()) == 0:
                        t0 = el
                    if s % sample_every == 0:
                        curve.append((round(el, 4), round(mean, 5)))
                block[mode][str(fps)] = {
                    "t50_s": round(t50, 4) if t50 is not None else None,
                    "t10_s": round(t10, 4) if t10 is not None else None,
                    "t_all_zero_s": round(t0, 4) if t0 is not None else None,
                    "final_mean": round(float(grid.mean()) / 255.0, 6),
                    "final_stick1_frac": round(float((grid == 1).mean()), 6),
                    "final_nonzero_frac": round(float((grid > 0).mean()), 6),
                    "curve_sample": curve[:: max(1, len(curve) // 60)],
                }
        results["pure_decay"][label] = block

    rng = np.random.default_rng(20261221)
    stamp_bank = [(rng.random((N, N)) < 0.08).astype(np.uint8) * 255 for _ in range(64)]
    for label, d30, stamp_hz in [("rain_ch12_4hz_d080", 0.80, 4.0), ("rain_ch34_3hz_d097", 0.97, 3.0)]:
        block = {"d30": d30, "stamp_hz": stamp_hz, "before": {}, "after": {}}
        for mode in ("before", "after"):
            for fps in (30, 60, 120, 240):
                dt = 1.0 / fps
                d_eff = d30 ** (30.0 * dt)
                grid = np.zeros((N, N), dtype=np.uint8)
                t_sec = 100.0
                last_tick = -1
                means_ss = []
                for s in range(1, int(round(8.0 * fps)) + 1):
                    t_sec += dt
                    el = s * dt
                    grid = step_before(grid, d30) if mode == "before" else step_after(grid, d_eff, t_sec)
                    tick = int(math.floor(el * stamp_hz))
                    if tick != last_tick:
                        last_tick = tick
                        grid = np.maximum(grid, stamp_bank[tick % 64])
                    if el >= 3.0:
                        means_ss.append(float(grid.mean()) / 255.0)
                block[mode][str(fps)] = round(float(np.mean(means_ss)), 5)
        results["active_rain_ss"][label] = block

    grid0 = (np.arange(N * N, dtype=np.uint32) % 256).astype(np.uint8).reshape((N, N))
    grid_cur = grid0.copy()
    for s in range(1000):
        grid_cur = step_after(grid_cur, 1.0, 50.0 + s * 0.016)
    results["pause_check"] = {
        "frames": 1000,
        "drifted_texels": int(np.count_nonzero(grid_cur != grid0)),
        "total_texels": int(grid0.size),
    }
    return results


def parse_profile_report(path: pathlib.Path) -> dict[str, Any]:
    if not path.exists():
        return {"missing": True}
    txt = path.read_text(encoding="utf-8", errors="replace")
    out: dict[str, Any] = {}
    m = re.search(
        r"Steady-State 3D:\s*([\d.]+)\s*ms/frame\s*\(([\d.]+)\s*fps\)\s*\|\s*1% low\(top \d+\)=([\d.]+)\s*ms\s*\(([\d.]+)\s*fps\).*?max_1f=([\d.]+)\s*ms",
        txt,
    )
    if m:
        out["avg_ms"] = float(m.group(1))
        out["avg_fps"] = float(m.group(2))
        out["p1_low_ms"] = float(m.group(3))
        out["p1_low_fps"] = float(m.group(4))
        out["max_1f_ms"] = float(m.group(5))
    m_cp = re.search(r"Runtime CopyBufferRegion B/frame:\s*([\d.]+)\s*B", txt)
    if m_cp:
        out["copy_buf_b_per_f"] = float(m_cp.group(1))
    m_reup = re.search(r"Texture re-uploads \(reup\)/frame\s*:\s*([\d.]+)", txt)
    if m_reup:
        out["reup_per_f"] = float(m_reup.group(1))
    m_dyn = re.search(r"Dynamic CBV \+ BoundedSRV / frame:\s*([\d.]+)", txt)
    if m_dyn:
        out["dyncbv_per_f"] = float(m_dyn.group(1))
    for line in txt.splitlines():
        if any(k in line for k in ("CS_Accumulate", "7412b4ea41188744", "0f8c835e4cfb6cef")):
            out.setdefault("cs_accumulate_lines", []).append(line.strip())
    # Exact >33.3ms count in profile window from frame_times_3d.tsv col 4 (frame_ms)
    ft = path.parent / "frame_times_3d.tsv"
    if ft.exists():
        mw = re.search(r"Frames #(\d+)\.\.#(\d+)", txt)
        if mw:
            f0, f1 = int(mw.group(1)), int(mw.group(2))
            vals = []
            for line in ft.read_text(errors="replace").splitlines():
                if not line or line.startswith("#") or line.startswith("frame"):
                    continue
                parts = line.split("\t")
                if len(parts) >= 5:
                    try:
                        fn = int(parts[0])
                        ms = float(parts[4])
                        if f0 <= fn <= f1:
                            vals.append(ms)
                    except ValueError:
                        pass
            if vals:
                out["window_frames_tsv"] = len(vals)
                out["gt_33_3ms"] = sum(1 for v in vals if v > 33.3333)
    return out


def parse_probe_run(run_dir: pathlib.Path, is_after: bool) -> dict[str, Any]:
    sp = run_dir / "weather_probe_summary.json"
    jp = run_dir / "weather_probe.jsonl"
    out: dict[str, Any] = {}
    if sp.exists():
        s = json.loads(sp.read_text(encoding="utf-8"))
        for k in (
            "samples",
            "dispatched_true",
            "is_raining_true",
            "cb48_unique_values",
            "cb152_unique_values",
            "cb52_unique_values",
            "rain_range",
            "wet_fade_range",
            "wet_t1_range",
            "wet_t2_range",
        ):
            out[k] = s.get(k)
    if jp.exists():
        rows = [json.loads(l) for l in jp.read_text(encoding="utf-8").splitlines() if l.strip()]
        rain_rows = [r for r in rows if r.get("rain", 0.0) > 0.1]
        dts = [r["dt"] for r in rain_rows if r.get("dt", 0.0) > 0.0]
        if dts:
            arr = np.array(dts, dtype=np.float64)
            med_dt = float(np.median(arr))
            out["rain_dt_med_ms"] = round(med_dt * 1000.0, 3)
            out["rain_fps_from_dt"] = round(1.0 / med_dt, 2)
            out["eff_cb48_med"] = round(0.97 ** (30.0 * med_dt), 6) if is_after else 0.97
            out["eff_cb152_med"] = round(0.80 ** (30.0 * med_dt), 6) if is_after else 0.80
        pclog = run_dir / "gta6pc.log"
        if pclog.exists():
            for line in pclog.read_text(errors="replace").splitlines():
                if "DIAG_WEATHER_SWITCH" in line or "TELEPORT_SETTLED" in line:
                    out.setdefault("events", []).append(line.strip())
    for fn in ("healthcheck_pre.txt", "healthcheck_post.txt"):
        p = run_dir / fn
        if p.exists():
            out[fn[:-4]] = p.read_text(errors="replace").strip().splitlines()[-1]
    nlog = run_dir / "gta6_native.log"
    if nlog.exists():
        txt = nlog.read_text(errors="replace")
        errs = [int(x) for x in re.findall(r"d3d12_errors=(\d+)", txt)]
        out["max_d3d12_errors"] = max(errs) if errs else 0
    return out


def get_ffmpeg_exe() -> str:
    import imageio_ffmpeg
    return imageio_ffmpeg.get_ffmpeg_exe()


def load_post_settle_times(run_dir: pathlib.Path) -> list[float]:
    ft = run_dir / "frame_times_3d.tsv"
    times: list[float] = []
    for line in ft.read_text(errors="replace").splitlines():
        if not line or line.startswith("#") or line.startswith("frame"):
            continue
        parts = line.split("\t")
        if len(parts) >= 5:
            try:
                ts = float(parts[3])
                if ts >= 0.0:
                    times.append(ts)
            except ValueError:
                pass
    return times


def analyze_mp4_wallclock(run_dir: pathlib.Path) -> dict[str, Any]:
    """Decode ALL 1:1 unique 1280x720 frames of raw_backbuffer.mp4 and align by exact wall-clock t_settle_sec."""
    mp4_path = run_dir / "raw_backbuffer.mp4"
    post_times = load_post_settle_times(run_dir)
    ffmpeg = get_ffmpeg_exe()
    W, H = 1280, 720
    cmd = [
        ffmpeg,
        "-i",
        str(mp4_path),
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-loglevel",
        "error",
        "-",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE)
    frame_bytes = W * H * 3
    frames_at_grid: dict[int, tuple[float, np.ndarray]] = {}  # half-sec bin (0..65) -> (t_settle, frame)
    snapshots: dict[int, np.ndarray] = {}
    magenta_total = 0
    total_frames = 0
    assert proc.stdout is not None
    while True:
        buf = proc.stdout.read(frame_bytes)
        if len(buf) < frame_bytes:
            break
        t_s = post_times[total_frames] if total_frames < len(post_times) else (total_frames / 30.0)
        arr = np.frombuffer(buf, dtype=np.uint8).reshape((H, W, 3))
        if total_frames % 5 == 0:
            magenta_total += int(
                np.count_nonzero((arr[:, :, 0] > 220) & (arr[:, :, 1] < 40) & (arr[:, :, 2] > 220))
            )
        # Keep closest frame to every 0.5s wall-clock grid point (t = 0.0, 0.5, 1.0, ..., 32.5s)
        b = int(round(t_s * 2.0))
        if 0 <= b <= 65:
            tgt = b * 0.5
            if b not in frames_at_grid or abs(t_s - tgt) < abs(frames_at_grid[b][0] - tgt):
                frames_at_grid[b] = (t_s, arr.copy())
        for snap_s in (5, 12, 25):
            if snap_s not in snapshots and abs(t_s - snap_s) < 0.05:
                snapshots[snap_s] = arr.copy()
        total_frames += 1
    proc.wait()

    # Compute wall-clock-aligned 0.5s-step ROI metrics (apples-to-apples dt=0.5s across 30fps and 56fps!)
    series: list[dict[str, Any]] = []
    prev_luma: dict[str, np.ndarray] = {}
    for b in sorted(frames_at_grid.keys()):
        t_s, arr = frames_at_grid[b]
        row: dict[str, Any] = {"grid_s": round(b * 0.5, 1), "t_settle_s": round(t_s, 3)}
        for rname, (x0, y0, x1, y1) in ROAD_ROIS_720.items():
            patch = arr[y0:y1, x0:x1, :].astype(np.float32)
            luma = 0.2126 * patch[:, :, 0] + 0.7152 * patch[:, :, 1] + 0.0722 * patch[:, :, 2]
            gx = float(np.abs(luma[:, 1:] - luma[:, :-1]).mean())
            gy = float(np.abs(luma[1:, :] - luma[:-1, :]).mean())
            tdiff = float(np.abs(luma - prev_luma[rname]).mean()) if rname in prev_luma else 0.0
            prev_luma[rname] = luma
            row[f"{rname}_luma"] = round(float(luma.mean()), 3)
            row[f"{rname}_p95"] = round(float(np.percentile(luma, 95)), 3)
            row[f"{rname}_grad"] = round(0.5 * (gx + gy), 3)
            row[f"{rname}_tdiff"] = round(tdiff, 3)
        series.append(row)

    def avg_range(t0: float, t1: float, key: str) -> float:
        vals = [r[key] for r in series if t0 <= r["grid_s"] <= t1]
        return round(float(np.mean(vals)), 4) if vals else 0.0

    summary = {
        "total_unique_frames": total_frames,
        "wall_span_s": round(post_times[min(total_frames, len(post_times)) - 1], 2) if post_times else 0.0,
        "grid_points": len(series),
        "magenta_pixels_sampled": magenta_total,
        "rain_fg_left_luma": avg_range(1.5, 9.5, "road_fg_left_luma"),
        "rain_fg_left_p95": avg_range(1.5, 9.5, "road_fg_left_p95"),
        "rain_fg_left_grad": avg_range(1.5, 9.5, "road_fg_left_grad"),
        "rain_fg_left_tdiff_0p5s": avg_range(1.5, 9.5, "road_fg_left_tdiff"),
        "dry_early_fg_left_luma": avg_range(11.0, 17.0, "road_fg_left_luma"),
        "dry_early_fg_left_grad": avg_range(11.0, 17.0, "road_fg_left_grad"),
        "dry_early_fg_left_tdiff_0p5s": avg_range(11.0, 17.0, "road_fg_left_tdiff"),
        "dry_late_fg_left_luma": avg_range(22.0, 31.0, "road_fg_left_luma"),
        "dry_late_fg_left_grad": avg_range(22.0, 31.0, "road_fg_left_grad"),
        "dry_late_fg_left_tdiff_0p5s": avg_range(22.0, 31.0, "road_fg_left_tdiff"),
        "rain_fg_right_grad": avg_range(1.5, 9.5, "road_fg_right_grad"),
        "rain_fg_right_tdiff_0p5s": avg_range(1.5, 9.5, "road_fg_right_tdiff"),
        "dry_late_fg_right_grad": avg_range(22.0, 31.0, "road_fg_right_grad"),
        "series": series,
    }
    return {"summary": summary, "snapshots": snapshots}


def compare_images(img_a: pathlib.Path, img_b: pathlib.Path) -> dict[str, Any]:
    a = Image.open(img_a).convert("RGB")
    b = Image.open(img_b).convert("RGB")
    if a.size != b.size:
        b = b.resize(a.size, Image.Resampling.BICUBIC)
    aa = np.asarray(a, dtype=np.float32)
    bb = np.asarray(b, dtype=np.float32)
    diff = np.abs(aa - bb)
    mae = float(diff.mean())
    mse = float(((aa - bb) ** 2).mean())
    psnr = 99.0 if mse < 1e-12 else float(10.0 * math.log10((255.0 ** 2) / mse))
    mag_a = int(np.count_nonzero((aa[:, :, 0] > 220) & (aa[:, :, 1] < 40) & (aa[:, :, 2] > 220)))
    return {"size": list(a.size), "psnr_db": round(psnr, 3), "mae": round(mae, 3), "magenta_pixels": mag_a}


def save_contact_sheet(snaps_by_run: dict[str, dict[int, np.ndarray]], sec: int, out_path: pathlib.Path) -> None:
    order = [
        ("before_rain_dry_unlocked_1440p", "BEFORE Unlocked (56.2 fps)"),
        ("before_rain_dry_pacer30_1440p", "BEFORE Pacer30 (30.0 fps)"),
        ("after_rain_dry_unlocked_1440p", "AFTER Unlocked (56.8 fps)"),
        ("after_rain_dry_pacer30_1440p", "AFTER Pacer30 (30.0 fps)"),
    ]
    cw, ch = 1280, 720
    canvas = Image.new("RGB", (cw * 2, ch * 2), (16, 16, 16))
    draw = ImageDraw.Draw(canvas)
    for idx, (rname, label) in enumerate(order):
        frame = snaps_by_run.get(rname, {}).get(sec)
        if frame is None:
            continue
        im = Image.fromarray(frame)
        ox = (idx % 2) * cw
        oy = (idx // 2) * ch
        canvas.paste(im, (ox, oy))
        draw.rectangle([ox + 8, oy + 8, ox + 460, oy + 42], fill=(0, 0, 0))
        draw.text((ox + 16, oy + 16), f"{label} @ t_settle={sec}s", fill=(255, 255, 128))
    canvas.save(out_path)


def save_curve_plot(report: dict[str, Any], out_path: pathlib.Path) -> None:
    try:
        import matplotlib
        matplotlib.use("Agg")
        import matplotlib.pyplot as plt
    except Exception:
        return

    fig, axes = plt.subplots(2, 2, figsize=(13, 9), dpi=130)
    sim = report["offline_unorm8_sim"]["pure_decay"]
    colors = {"30": "#1f77b4", "60": "#ff7f0e", "120": "#2ca02c", "240": "#d62728"}

    # Panel 1: Ch3/Ch4 (d30=0.97) BEFORE vs AFTER
    ax = axes[0, 0]
    for fps in ("30", "60", "120", "240"):
        pts_b = sim["ch34_d097"]["before"][fps]["curve_sample"]
        pts_a = sim["ch34_d097"]["after"][fps]["curve_sample"]
        ax.plot([p[0] for p in pts_b], [p[1] for p in pts_b], "--", color=colors[fps], alpha=0.55, label=f"BEFORE {fps}fps")
        ax.plot([p[0] for p in pts_a], [p[1] for p in pts_a], "-", color=colors[fps], lw=2.0, label=f"AFTER {fps}fps")
    ax.set_title("Ch3/Ch4 (CB+48=0.97) Pure UNORM8 Decay: BEFORE (dashed) vs AFTER (solid)")
    ax.set_xlabel("Wall-clock time (s)")
    ax.set_ylabel("Mean wetness (UNORM8)")
    ax.set_xlim(0, 6.0)
    ax.grid(True, alpha=0.3)
    ax.legend(fontsize=7, ncol=2)

    # Panel 2: Ch1/Ch2 (d30=0.80) BEFORE vs AFTER
    ax = axes[0, 1]
    for fps in ("30", "60", "120", "240"):
        pts_b = sim["ch12_d080"]["before"][fps]["curve_sample"]
        pts_a = sim["ch12_d080"]["after"][fps]["curve_sample"]
        ax.plot([p[0] for p in pts_b], [p[1] for p in pts_b], "--", color=colors[fps], alpha=0.55, label=f"BEFORE {fps}fps")
        ax.plot([p[0] for p in pts_a], [p[1] for p in pts_a], "-", color=colors[fps], lw=2.0, label=f"AFTER {fps}fps")
    ax.set_title("Ch1/Ch2 (CB+152=0.80) Pure UNORM8 Decay: BEFORE (dashed) vs AFTER (solid)")
    ax.set_xlabel("Wall-clock time (s)")
    ax.set_ylabel("Mean wetness (UNORM8)")
    ax.set_xlim(0, 1.2)
    ax.grid(True, alpha=0.3)
    ax.legend(fontsize=7, ncol=2)

    # Panel 3: Active Rain Steady-State Equilibrium bar chart
    ax = axes[1, 0]
    ss = report["offline_unorm8_sim"]["active_rain_ss"]["rain_ch34_3hz_d097"]
    xs = np.arange(4)
    fps_l = ["30", "60", "120", "240"]
    ax.bar(xs - 0.18, [ss["before"][f] for f in fps_l], 0.34, label="BEFORE (fixed 0.97 & -1/255)", color="#d62728", alpha=0.75)
    ax.bar(xs + 0.18, [ss["after"][f] for f in fps_l], 0.34, label="AFTER (exp CB + IGN stoch)", color="#2ca02c", alpha=0.85)
    ax.set_xticks(xs)
    ax.set_xticklabels([f"{f} fps" for f in fps_l])
    ax.set_ylabel("Active-Rain Equilibrium Mean")
    ax.set_title("Active Rain 3 Hz Stamp Equilibrium (Ch3/Ch4, d30=0.97)")
    ax.grid(True, axis="y", alpha=0.3)
    ax.legend(fontsize=8)

    # Panel 4: Live RX 9070 1440p wet asphalt temporal shimmer (0.5s wall-clock step)
    ax = axes[1, 1]
    styles = [
        ("before_rain_dry_unlocked_1440p", "BEFORE Unlocked (56.2 fps)", "--", "#d62728"),
        ("before_rain_dry_pacer30_1440p", "BEFORE Pacer30 (30.0 fps)", "--", "#1f77b4"),
        ("after_rain_dry_unlocked_1440p", "AFTER Unlocked (56.8 fps)", "-", "#2ca02c"),
        ("after_rain_dry_pacer30_1440p", "AFTER Pacer30 (30.0 fps)", "-", "#9467bd"),
    ]
    for rname, lbl, ls, col in styles:
        ser = report["live_runs"].get(rname, {}).get("video", {}).get("series", [])
        if ser:
            ax.plot([r["grid_s"] for r in ser], [r["road_fg_left_tdiff"] for r in ser], ls, color=col, lw=1.6, label=lbl)
    ax.axvline(10.0, color="black", ls=":", lw=1.2, label="THUNDERSTORM->SUNNY @ 10s")
    ax.set_title("RX 9070 1440p Wet-Asphalt ROI 0.5s Temporal Diff (Rain -> Dry)")
    ax.set_xlabel("t_settle (s)")
    ax.set_ylabel("Mean |ΔLuma| (0.5s step)")
    ax.grid(True, alpha=0.3)
    ax.legend(fontsize=7)

    plt.tight_layout()
    plt.savefig(out_path)
    plt.close(fig)


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    report: dict[str, Any] = {}

    print("[1/4] Running exact D3D12 IEEE-754 f32 UNORM8 128x128 simulation (30/60/120/240 fps)...")
    report["offline_unorm8_sim"] = run_offline_unorm8_sim()

    print("[2/4] Parsing RX 9070 4-run profiler & 120 Hz RPM probe telemetry...")
    runs = [
        ("before_rain_dry_unlocked_1440p", False),
        ("before_rain_dry_pacer30_1440p", False),
        ("after_rain_dry_unlocked_1440p", True),
        ("after_rain_dry_pacer30_1440p", True),
    ]
    report["live_runs"] = {}
    snaps_by_run: dict[str, dict[int, np.ndarray]] = {}
    for rname, is_after in runs:
        rdir = RUN_ROOT / rname
        if not rdir.exists():
            continue
        prof = parse_profile_report(rdir / "profile_report.txt")
        probe = parse_probe_run(rdir, is_after)
        vid = {}
        if (rdir / "raw_backbuffer.mp4").exists():
            print(f"[3/4] Wall-clock aligning {rname}/raw_backbuffer.mp4 (1280x720)...")
            res = analyze_mp4_wallclock(rdir)
            vid = res["summary"]
            snaps_by_run[rname] = res["snapshots"]
        report["live_runs"][rname] = {"profile": prof, "probe": probe, "video": vid}

    for sec in (5, 12, 25):
        if len(snaps_by_run) >= 4:
            save_contact_sheet(snaps_by_run, sec, OUT_DIR / f"contact_sheet_t{sec:02d}s.png")

    print("[4/4] Auditing NewGame 2560x1440 steady-state & fixed regression frame (t51.0s)...")
    ng_dir = RUN_ROOT / "after_newgame_reg_1440p"
    if ng_dir.exists():
        ng_prof = parse_profile_report(ng_dir / "profile_report.txt")
        caps = sorted((ng_dir / "captures").glob("*.png")) if (ng_dir / "captures").exists() else []
        ng_out: dict[str, Any] = {"profile": ng_prof, "captures": [str(c) for c in caps]}
        if caps:
            cap_p = caps[-1]
            if XBOX_REF.exists():
                ng_out["vs_xbox_ref"] = compare_images(cap_p, XBOX_REF)
            if R60_REF.exists():
                ng_out["vs_r60_ref"] = compare_images(cap_p, R60_REF)
        report["newgame_reg"] = ng_out

    save_curve_plot(report, OUT_DIR / "r63_weathering_curves.png")
    out_json = OUT_DIR / "r63_weathering_report.json"
    out_json.write_text(json.dumps(report, indent=2, ensure_ascii=False), encoding="utf-8")

    # Print crisp console summary
    print("\n" + "=" * 78)
    print("R63 F-02 WEATHERING QUANTITATIVE SUMMARY (WALL-CLOCK ALIGNED)")
    print("=" * 78)
    sim = report["offline_unorm8_sim"]
    for ch_key, ch_data in sim["pure_decay"].items():
        print(f"\n[Offline UNORM8 Pure Decay: {ch_key} (d30={ch_data['d30']}, exact t50={ch_data['exact_t50_s']}s, t10={ch_data['exact_t10_s']}s)]")
        for mode in ("before", "after"):
            row = " | ".join(
                f"{fps}fps: t50={ch_data[mode][str(fps)]['t50_s']}s t10={ch_data[mode][str(fps)]['t10_s']}s t0={ch_data[mode][str(fps)]['t_all_zero_s']}s stick1={ch_data[mode][str(fps)]['final_stick1_frac']}"
                for fps in (30, 60, 120, 240)
            )
            print(f"  {mode.upper():6s}: {row}")
    print("\n[Offline Active Rain Steady-State Wetness Mean (30/60/120/240 fps)]")
    for rk, rv in sim["active_rain_ss"].items():
        b = " / ".join(f"{fps}:{rv['before'][str(fps)]:.4f}" for fps in (30, 60, 120, 240))
        a = " / ".join(f"{fps}:{rv['after'][str(fps)]:.4f}" for fps in (30, 60, 120, 240))
        print(f"  {rk}: BEFORE=[{b}]  AFTER=[{a}]")
    print(f"  Pause dt=0 drift (D3D12 exact m/255): {sim['pause_check']}")

    print("\n[Live RX 9070 2560x1440 Runs]")
    for rname, rdata in report["live_runs"].items():
        p = rdata["profile"]
        pr = rdata["probe"]
        v = rdata["video"]
        print(
            f"  {rname:32s}: {p.get('avg_ms')}ms ({p.get('avg_fps')}fps) 1%low={p.get('p1_low_ms')}ms >33.3={p.get('gt_33_3ms')} "
            f"| rain_dt={pr.get('rain_dt_med_ms')}ms effCB48={pr.get('eff_cb48_med')} effCB152={pr.get('eff_cb152_med')} "
            f"| frames={v.get('total_unique_frames')}({v.get('wall_span_s')}s) "
            f"rain_td0.5={v.get('rain_fg_left_tdiff_0p5s')} dryE_td0.5={v.get('dry_early_fg_left_tdiff_0p5s')} dryL_td0.5={v.get('dry_late_fg_left_tdiff_0p5s')} "
            f"rain_grad={v.get('rain_fg_left_grad')} dryL_grad={v.get('dry_late_fg_left_grad')} "
            f"| mag={v.get('magenta_pixels_sampled')} d3d12_err={pr.get('max_d3d12_errors')}"
        )
    if "newgame_reg" in report:
        ng = report["newgame_reg"]
        p = ng["profile"]
        print(
            f"\n[NewGame 1440p Reg]: {p.get('avg_ms')}ms ({p.get('avg_fps')}fps) 1%low={p.get('p1_low_ms')}ms >33.3={p.get('gt_33_3ms')} "
            f"| vs_xbox={ng.get('vs_xbox_ref')} | vs_r60={ng.get('vs_r60_ref')}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
