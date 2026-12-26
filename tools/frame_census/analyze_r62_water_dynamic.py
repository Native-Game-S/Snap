#!/usr/bin/env python3
"""Round 62: Dynamic Telemetry + [3C] GPU Dispatch + 1440p Backbuffer Visual Analysis for F-01 ShallowWaterSim.

Analyzes both Step 1 (`step1_lanto_water_*`) and Step 2 (`step2_verify_water_*`) RX 9070 2560x1440
Unlocked vs PresentPacer 30:3d paired runs:
  1. Parses `profile_report.txt` [3C] GPU pass tables with byte-swapped `shaders.comp_names.w64.tsv`
     to measure exact dispatches/frame and dispatches/sec of every ShallowWaterSim / WaterSimMgr /
     water_interaction_foam CS at Unlocked vs 30.00 fps strictly inside the settled 30s water window.
  2. Parses `water_probe.jsonl` (120 Hz pure external ReadProcessMemory telemetry) to verify:
     - SWE 30 Hz committed step rate (`swe_30hz_seq/s`) & WaveSim 30 Hz ring rotation (`wave_ring_idx/s`)
     - Zero mod-3 mismatch between `swe_30hz_seq` and `wave_ring_idx`
     - `accum_swe` vs `accum_wave` lockstep & sawtooth range `[0, 1/30)`
     - `type == 0` disturber `30 * sqrt(dx^2 + dy^2)` vs real `|vel_xy|` exact match at both FPS
     - `enable_foam` (`[grid+0x33]`) == 0 across 100% of samples in both grids
  3. Parses `frame_times_3d.tsv` & `gta6_native.log` for AGENTS §4 metrics (30s settled window avg,
     fps, 1% low, >33.3ms frames, runtime transfer counters, hidden desktop, PRE/POST HC).
  4. Decodes `raw_backbuffer.mp4` (if present in Step 2) to measure rendered 1440p water-surface
     ripple/wake high-frequency energy, temporal frame-to-frame wave activity, and coast-down decay
     at Unlocked vs Pacer30, and renders publication-quality plots + side-by-side contact sheet:
     - `build/runs/r62_f01_water/analysis/r62_water_report.txt`
     - `build/runs/r62_f01_water/analysis/r62_water_metrics.json`
     - `build/runs/r62_f01_water/analysis/r62_water_curves.png`
     - `build/runs/r62_f01_water/analysis/r62_water_contact_sheet.png`
"""
from __future__ import annotations

import json
import math
import pathlib
import re
import statistics
import subprocess
import sys
from typing import Any

import imageio_ffmpeg
import numpy as np
from PIL import Image, ImageDraw

REPO = pathlib.Path(__file__).resolve().parents[2]
RUNS_ROOT = REPO / "build" / "runs" / "r62_f01_water"
ANALYSIS_DIR = RUNS_ROOT / "analysis"
COMP_NAMES_TSV = REPO / "assets" / "shaders.comp_names.w64.tsv"


def load_comp_names() -> dict[str, tuple[str, str]]:
    """Map both big-endian and byte-swapped 16-hex CS key -> (orig_hash, full_name)."""
    out: dict[str, tuple[str, str]] = {}
    for line in COMP_NAMES_TSV.read_text(encoding="utf-8").splitlines():
        parts = line.split("\t")
        if len(parts) >= 2:
            for idx, part in enumerate(parts):
                if re.fullmatch(r"[0-9a-fA-F]{16}", part):
                    h = part.lower()
                    rev = "".join(h[i : i + 2] for i in range(14, -1, -2))
                    name = parts[-1]
                    out[h] = (h, name)
                    out[rev] = (h, name)
                    break
    return out


def parse_frame_times(run_dir: pathlib.Path, settle_start: float = 2.0, settle_end: float | None = None) -> dict[str, Any]:
    ft = run_dir / "frame_times_3d.tsv"
    if not ft.exists():
        return {}
    rows = []
    for line in ft.read_text(encoding="utf-8").splitlines()[1:]:
        parts = line.split("\t")
        if len(parts) >= 5:
            rows.append((int(parts[0]), int(parts[1]), float(parts[2]), float(parts[3]), float(parts[4])))
    if not rows:
        return {}
    if settle_end is None:
        settle_end = rows[-1][3]
    win = [r for r in rows if settle_start <= r[3] <= settle_end]
    if not win:
        return {}
    fms = [r[4] for r in win]
    dur = win[-1][3] - win[0][3]
    avg = sum(fms) / len(fms)
    fps = (len(fms) - 1) / dur if dur > 0 else 1000.0 / avg
    s_desc = sorted(fms, reverse=True)
    n1 = max(1, int(math.ceil(len(s_desc) * 0.01)))
    low1_ms = sum(s_desc[:n1]) / n1
    gt33 = sum(1 for x in fms if x > 33.333333)
    return {
        "n_frames": len(fms),
        "t_settle_start": round(win[0][3], 3),
        "t_settle_end": round(win[-1][3], 3),
        "t_anc_start": round(win[0][2], 3),
        "t_anc_end": round(win[-1][2], 3),
        "dur_s": round(dur, 3),
        "avg_ms": round(avg, 3),
        "med_ms": round(statistics.median(fms), 3),
        "fps": round(fps, 3),
        "low1_ms": round(low1_ms, 3),
        "low1_fps": round(1000.0 / low1_ms, 2),
        "gt_33_3ms": gt33,
        "max_ms": round(max(fms), 3),
    }


def parse_log_meta(run_dir: pathlib.Path) -> dict[str, Any]:
    meta: dict[str, Any] = {}
    nlog = run_dir / "gta6_native.log"
    if nlog.exists():
        txt = nlog.read_text(encoding="utf-8", errors="replace")
        m_set = re.search(r"TELEPORT_SETTLED_ANCHOR: Frame #(\d+) wf=#(\d+) t_anc=([0-9.]+)s", txt)
        if m_set:
            meta["settle_frame"] = int(m_set.group(1))
            meta["settle_t_anc"] = float(m_set.group(3))
        m_res = re.search(r"RENDER_1TO1_VERIFY\[.*?\]: ([^\r\n]+)", txt)
        if m_res:
            meta["render_1to1"] = m_res.group(1)[:120]
        fp_lines = [l for l in txt.splitlines() if "FRAME_PERF" in l]
        if fp_lines:
            meta["last_frame_perf"] = fp_lines[-1].strip()
        m_prof = re.search(r"PROFILE REPORT WRITTEN -> .*?\((\d+) bytes, ([0-9.]+) ms/f = ([0-9.]+) fps", txt)
        if m_prof:
            meta["prof_avg_ms"] = float(m_prof.group(2))
            meta["prof_fps"] = float(m_prof.group(3))
        m_win = re.search(r"Entered 3D steady-state window.*?t_anc=([0-9.]+)s, target=([0-9.]+)\.\.([0-9.]+)s", txt)
        if m_win:
            meta["prof_start_t_anc"] = float(m_win.group(1))
            meta["prof_target"] = f"{m_win.group(2)}..{m_win.group(3)}s"
        m_comp = re.search(r"Completed 3D steady-state window.*?t_anc=([0-9.]+)s, frames=(\d+)", txt)
        if m_comp:
            meta["prof_end_t_anc"] = float(m_comp.group(1))
            meta["prof_frames"] = int(m_comp.group(2))
        meta["d3d12_err"] = txt.count("D3D12 ERROR") + txt.count("DeviceRemoved")
    dlog = run_dir / "hidden_desktop.log"
    if dlog.exists():
        meta["hidden_desktop"] = [l.strip() for l in dlog.read_text(encoding="utf-8", errors="replace").splitlines() if "HIDDEN_DESKTOP" in l]
    return meta


def parse_profile_3c(run_dir: pathlib.Path, comp_map: dict[str, tuple[str, str]]) -> dict[str, Any]:
    pr = run_dir / "profile_report.txt"
    if not pr.exists():
        return {}
    txt = pr.read_text(encoding="utf-8", errors="replace")
    m_hdr = re.search(r"Window frames=(\d+)\s*\|\s*Avg=([0-9.]+) ms/f", txt)
    win_frames = int(m_hdr.group(1)) if m_hdr else 0
    avg_ms = float(m_hdr.group(2)) if m_hdr else 0.0
    fps = 1000.0 / avg_ms if avg_ms > 0 else 0.0

    water_passes: dict[str, dict[str, Any]] = {}
    all_cs_count = 0
    resolved_cs_count = 0
    in_3c = False
    for line in txt.splitlines():
        if "[3C]" in line:
            in_3c = True
            continue
        if in_3c and line.strip().startswith("["):
            in_3c = False
        if not in_3c:
            continue
        m = re.match(r"\s*(\d+)\s*\|\s*(\S+)\s*\|\s*(CS:\s*<unnamed:([0-9a-f]{16})>)\s*\|\s*([0-9.]+)\s*\|\s*([0-9.]+)%\s*\|\s*([0-9.]+)%\s*\|\s*([0-9.]+)", line)
        if m:
            all_cs_count += 1
            key_le = m.group(4)
            ms_f = float(m.group(5))
            disp_f = float(m.group(8))
            if key_le in comp_map:
                resolved_cs_count += 1
                orig_h, full_name = comp_map[key_le]
                if any(k in full_name.lower() for k in ("shallowwatersim", "watersimmgr", "water_interaction_foam", "oceanwavesim", "watertex", "water_shading")):
                    water_passes[full_name] = {
                        "cityhash": orig_h,
                        "queue": m.group(2),
                        "ms_per_frame": ms_f,
                        "disp_per_frame": disp_f,
                        "disp_per_sec": round(disp_f * fps, 2),
                    }
    return {
        "win_frames": win_frames,
        "avg_ms": avg_ms,
        "fps": round(fps, 3),
        "cs_total_in_3c": all_cs_count,
        "cs_resolved_in_3c": resolved_cs_count,
        "water_passes": water_passes,
    }


def parse_water_probe(run_dir: pathlib.Path, settle_wall_offset: float = 0.0) -> dict[str, Any]:
    jp = run_dir / "water_probe.jsonl"
    if not jp.exists():
        return {}
    recs = []
    with jp.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                recs.append(json.loads(line))
    if not recs:
        return {}

    # Detect settled water region: active_mask != 0 and near.dist_cnt > 0 or wave_grid == [1024, 1024]
    # Better: find when near.wave_orig stops jumping by >50m (teleport complete), then take +2.0s onward
    jump_idx = 0
    for i in range(1, len(recs)):
        o0 = recs[i - 1]["far"]["wave_orig"][:2]
        o1 = recs[i]["far"]["wave_orig"][:2]
        if math.hypot(o1[0] - o0[0], o1[1] - o0[1]) > 50.0:
            jump_idx = i
    t_tp = recs[jump_idx]["t"] if jump_idx > 0 else recs[0]["t"]
    settled = [r for r in recs[jump_idx:] if r["t"] >= t_tp + 2.0 and r["active_mask"] != 0]
    if len(settled) < 10:
        settled = [r for r in recs if r["active_mask"] != 0]
    if len(settled) < 2:
        return {}

    dt_wall = settled[-1]["t"] - settled[0]["t"]
    dt_ms = (settled[-1]["main_ms"] - settled[0]["main_ms"]) / 1000.0
    dseq = settled[-1]["main_seq"] - settled[0]["main_seq"]
    fps_probe = dseq / dt_ms if dt_ms > 0 else 0.0

    # Grid 0 (near, 256x256 SWE) and Grid 1 (far, 512x512 SWE + 1024x1024 SurfaceWaveSim)
    g1_swe_steps = settled[-1]["far"]["swe_30hz_seq"] - settled[0]["far"]["swe_30hz_seq"]
    g0_swe_steps = settled[-1]["near"]["swe_30hz_seq"] - settled[0]["near"]["swe_30hz_seq"]
    g1_swe_pp = settled[-1]["far"]["swe_pingpong"] - settled[0]["far"]["swe_pingpong"]
    g0_swe_pp = settled[-1]["near"]["swe_pingpong"] - settled[0]["near"]["swe_pingpong"]

    # Track wave_ring_idx rotations via (prev - cur) % 3 and check lockstep with swe_30hz_seq
    wave_rot = 0
    mod3_mismatch = 0
    max_acc_diff = 0.0
    foam_nonzero = 0
    skip_nonzero = 0

    type0_pairs = []  # (30*dxy, spd_xy, spd_xyz)
    acc_series_t = []
    acc_series_w = []
    swe_step_series = []
    ring_series = []
    t_base = settled[0]["t"]

    # Base mod3 offset between swe_30hz_seq and wave_ring_idx
    base_sum_mod3 = (settled[0]["far"]["swe_30hz_seq"] + settled[0]["far"]["wave_ring_idx"]) % 3
    for idx, r in enumerate(settled):
        fn = r["near"]
        ff = r["far"]
        if fn["enable_foam"] != 0 or ff["enable_foam"] != 0:
            foam_nonzero += 1
        if r["skip_flags"][2] != 0:
            skip_nonzero += 1
        max_acc_diff = max(max_acc_diff, abs(ff["accum_swe"] - ff["accum_wave"]))
        if (ff["swe_30hz_seq"] + ff["wave_ring_idx"]) % 3 != base_sum_mod3:
            mod3_mismatch += 1
        if idx > 0:
            prev_ring = settled[idx - 1]["far"]["wave_ring_idx"]
            cur_ring = ff["wave_ring_idx"]
            if cur_ring != prev_ring:
                wave_rot += (prev_ring - cur_ring) % 3
        acc_series_t.append(r["t"] - t_base)
        acc_series_w.append(ff["accum_wave"])
        swe_step_series.append(ff["swe_30hz_seq"] - settled[0]["far"]["swe_30hz_seq"])
        ring_series.append(ff["wave_ring_idx"])

        for d in ff["disturbers"]:
            if d["type"] == 0:
                vx, vy, vz = d["vel_xyz"]
                spd_xy = math.hypot(vx, vy)
                if spd_xy > 0.15 and d["dxy"] > 1e-4:
                    est30 = 30.0 * d["dxy"]
                    type0_pairs.append((est30, spd_xy, d["spd_xyz"], est30 / spd_xy))

    ratios = [p[3] for p in type0_pairs]
    return {
        "n_samples": len(settled),
        "dur_wall_s": round(dt_wall, 3),
        "dur_game_s": round(dt_ms, 3),
        "d_main_seq": dseq,
        "fps_probe": round(fps_probe, 3),
        "g0_grid": settled[0]["near"]["grid"],
        "g1_grid": settled[0]["far"]["grid"],
        "g1_wave_grid": settled[0]["far"]["wave_grid"],
        "g0_swe_30hz_steps": g0_swe_steps,
        "g1_swe_30hz_steps": g1_swe_steps,
        "g1_swe_30hz_per_sec": round(g1_swe_steps / dt_ms, 4) if dt_ms > 0 else 0.0,
        "g1_wave_ring_rotations": wave_rot,
        "g1_wave_ring_per_sec": round(wave_rot / dt_ms, 4) if dt_ms > 0 else 0.0,
        "g0_swe_pp_per_frame": round(g0_swe_pp / max(dseq, 1), 3),
        "g1_swe_pp_per_frame": round(g1_swe_pp / max(dseq, 1), 3),
        "mod3_mismatch": mod3_mismatch,
        "max_accum_diff": round(max_acc_diff, 7),
        "enable_foam_nonzero_samples": foam_nonzero,
        "skip_flag_nonzero_samples": skip_nonzero,
        "type0_moving_samples": len(type0_pairs),
        "type0_ratio_median": round(statistics.median(ratios), 5) if ratios else None,
        "type0_ratio_mean": round(sum(ratios) / len(ratios), 5) if ratios else None,
        "type0_ratio_p05": round(float(np.percentile(ratios, 5)), 5) if ratios else None,
        "type0_ratio_p95": round(float(np.percentile(ratios, 95)), 5) if ratios else None,
        "type0_max_abs_err": round(max(abs(p[0] - p[1]) for p in type0_pairs), 5) if type0_pairs else None,
        "series": {
            "t": acc_series_t,
            "accum_wave": acc_series_w,
            "swe_steps": swe_step_series,
            "wave_ring": ring_series,
            "type0_est30": [p[0] for p in type0_pairs],
            "type0_spd_xy": [p[1] for p in type0_pairs],
        },
    }


def analyze_mp4_water(run_dir: pathlib.Path, settle_t_anc: float) -> dict[str, Any]:
    mp4 = run_dir / "raw_backbuffer.mp4"
    ft_path = run_dir / "frame_times_3d.tsv"
    if not mp4.exists() or not ft_path.exists():
        return {}
    ffmpeg = imageio_ffmpeg.get_ffmpeg_exe()
    W, H = 640, 360

    # Read exact settled frame timestamps from frame_times_3d.tsv (t_settle >= 0.0)
    # DIAG_VIDEO_REC begins immediately after TELEPORT_SETTLED_ANCHOR with dropped=0, capturing every rendered frame for 30.0s.
    settled_ts: list[float] = []
    for line in ft_path.read_text(encoding="utf-8").splitlines()[1:]:
        parts = line.split("\t")
        if len(parts) >= 5:
            ts = float(parts[3])
            if ts >= 0.0:
                settled_ts.append(ts)

    # Decode EVERY unique frame in raw_backbuffer.mp4 (NO container fps resampling!) at 640x360 RGB24
    cmd = [
        ffmpeg, "-v", "error", "-i", str(mp4),
        "-vsync", "0", "-vf", f"scale={W}:{H}",
        "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
    ]
    res = subprocess.run(cmd, capture_output=True, check=True)
    frame_bytes = W * H * 3
    T = len(res.stdout) // frame_bytes
    if T < 40:
        return {"error": f"too few frames: {T}"}

    arr_u8 = np.frombuffer(res.stdout[: T * frame_bytes], dtype=np.uint8).reshape((T, H, W, 3))

    # Map each decoded frame k -> exact wall-clock t_settle_sec
    if len(settled_ts) >= T:
        t_frame = np.array(settled_ts[:T], dtype=np.float64)
    else:
        dur_approx = 30.0
        t_frame = np.linspace(0.0, dur_approx, T, dtype=np.float64)

    # Subsample onto uniform 10 Hz real-time grid t_grid = 0.0, 0.1, ..., min(29.8, t_frame[-1])
    t_max = min(29.8, float(t_frame[-1]))
    t_grid = np.arange(0.0, t_max + 1e-6, 0.1)
    idx_grid = np.clip(np.searchsorted(t_frame, t_grid, side="left"), 0, T - 1)
    arr = arr_u8[idx_grid].astype(np.float32)  # (G, H, W, 3)

    # Water surface ROI around Jason's wake: flanks + rear wake (excluding HUD/sky/center torso)
    y1, y2 = int(H * 0.48), int(H * 0.88)
    roi_mask = np.zeros((H, W), dtype=bool)
    roi_mask[y1:y2, int(W * 0.12) : int(W * 0.40)] = True
    roi_mask[y1:y2, int(W * 0.60) : int(W * 0.88)] = True
    roi_mask[int(H * 0.68) : int(H * 0.92), int(W * 0.40) : int(W * 0.60)] = True

    luma = 0.2126 * arr[:, :, :, 0] + 0.7152 * arr[:, :, :, 1] + 0.0722 * arr[:, :, :, 2]

    # Spatial high-frequency ripple energy (gradient magnitude on water ROI)
    gx = np.abs(np.diff(luma, axis=2, prepend=luma[:, :, :1]))
    gy = np.abs(np.diff(luma, axis=1, prepend=luma[:, :1, :]))
    grad_mag = np.sqrt(gx * gx + gy * gy)

    # Foam / whitecap highlight fraction inside water ROI (high luma + low chroma saturation)
    cmax = arr.max(axis=3)
    cmin = arr.min(axis=3)
    sat = (cmax - cmin) / np.maximum(cmax, 1.0)
    foam_pix = (luma > 165.0) & (sat < 0.22)

    # Temporal wave motion energy (exact 0.1s real-time abs diff on water ROI!)
    tdiff = np.abs(np.diff(luma, axis=0, prepend=luma[:1]))

    grad_curve = grad_mag[:, roi_mask].mean(axis=1)
    foam_curve = foam_pix[:, roi_mask].mean(axis=1) * 100.0
    tdiff_curve = tdiff[:, roi_mask].mean(axis=1)

    # Active swimming window: t_settle in [2.5, 29.5] (100% real-time aligned!)
    # Pause-between-burst windows: [7.0, 8.0], [11.5, 12.5], [17.0, 17.5], [21.0, 22.0], [26.5, 27.5]
    act = (t_grid >= 2.5) & (t_grid <= 29.5)
    pause = ((t_grid >= 7.1) & (t_grid <= 8.0)) | ((t_grid >= 11.6) & (t_grid <= 12.5)) | ((t_grid >= 21.1) & (t_grid <= 22.0)) | ((t_grid >= 26.6) & (t_grid <= 27.5))

    # Grab 4 exact wall-clock synced keyframe thumbnails at t_settle = 5.0, 11.0, 19.0, 27.0 s
    key_t_rels = [5.0, 11.0, 19.0, 27.0]
    key_imgs: dict[float, np.ndarray] = {}
    for tr in key_t_rels:
        ki = int(np.clip(np.searchsorted(t_frame, tr, side="left"), 0, T - 1))
        key_imgs[tr] = arr_u8[ki]

    # Check for magenta / NaN corruption across ALL decoded frames
    magenta_frames = 0
    for i in range(len(arr)):
        f = arr[i]
        mag = ((f[:, :, 0] > 230) & (f[:, :, 1] < 25) & (f[:, :, 2] > 230)).mean()
        if mag > 0.005:
            magenta_frames += 1

    return {
        "raw_mp4_frames": T,
        "real_dur_s": round(float(t_frame[-1] - t_frame[0]), 3),
        "real_fps": round((T - 1) / max(float(t_frame[-1] - t_frame[0]), 1e-6), 3),
        "active_grad_mean": round(float(grad_curve[act].mean()), 4) if act.any() else None,
        "active_grad_p95": round(float(np.percentile(grad_curve[act], 95)), 4) if act.any() else None,
        "active_tdiff_mean": round(float(tdiff_curve[act].mean()), 4) if act.any() else None,
        "active_foam_pct_mean": round(float(foam_curve[act].mean()), 4) if act.any() else None,
        "pause_grad_mean": round(float(grad_curve[pause].mean()), 4) if pause.any() else None,
        "pause_foam_pct_mean": round(float(foam_curve[pause].mean()), 4) if pause.any() else None,
        "magenta_frames": magenta_frames,
        "t_rel": t_grid.tolist(),
        "grad_curve": grad_curve.tolist(),
        "tdiff_curve": tdiff_curve.tolist(),
        "foam_curve": foam_curve.tolist(),
        "key_imgs": key_imgs,
    }


def draw_panel(
    draw: ImageDraw.ImageDraw,
    box: tuple[int, int, int, int],
    title: str,
    xlabel: str,
    ylabel: str,
    series: list[tuple[list[float], list[float], tuple[int, int, int], str, str]],
    xlim: tuple[float, float] | None = None,
    ylim: tuple[float, float] | None = None,
    vspan: tuple[float, float] | None = None,
) -> None:
    x0, y0, x1, y1 = box
    draw.rectangle([x0, y0, x1, y1], fill=(24, 27, 34), outline=(70, 76, 90), width=1)
    draw.text((x0 + 12, y0 + 8), title, fill=(235, 240, 248))
    px0, py0, px1, py1 = x0 + 58, y0 + 34, x1 - 18, y1 - 36
    draw.rectangle([px0, py0, px1, py1], fill=(16, 18, 24), outline=(85, 92, 108), width=1)

    all_x = [v for xs, _, _, _, _ in series for v in xs]
    all_y = [v for _, ys, _, _, _ in series for v in ys]
    if not all_x or not all_y:
        return
    xmin, xmax = xlim if xlim else (min(all_x), max(all_x))
    ymin, ymax = ylim if ylim else (min(all_y), max(all_y))
    if xmax <= xmin:
        xmax = xmin + 1.0
    if ymax <= ymin:
        ymax = ymin + 1.0
    ypad = (ymax - ymin) * 0.08
    ymin_p, ymax_p = max(0.0, ymin - ypad) if ymin >= 0 else ymin - ypad, ymax + ypad

    def tx(v: float) -> float:
        return px0 + (v - xmin) / (xmax - xmin) * (px1 - px0)

    def ty(v: float) -> float:
        return py1 - (v - ymin_p) / (ymax_p - ymin_p) * (py1 - py0)

    if vspan:
        sx0 = max(px0, min(px1, tx(vspan[0])))
        sx1 = max(px0, min(px1, tx(vspan[1])))
        if sx1 > sx0:
            draw.rectangle([sx0, py0 + 1, sx1, py1 - 1], fill=(35, 40, 52))

    # Grid lines & ticks
    for k in range(5):
        fv = ymin_p + (ymax_p - ymin_p) * k / 4.0
        yy = ty(fv)
        draw.line([(px0, yy), (px1, yy)], fill=(40, 44, 54), width=1)
        draw.text((x0 + 6, yy - 6), f"{fv:.2g}", fill=(170, 178, 192))
        xv = xmin + (xmax - xmin) * k / 4.0
        xx = tx(xv)
        draw.line([(xx, py0), (xx, py1)], fill=(40, 44, 54), width=1)
        draw.text((xx - 12, py1 + 4), f"{xv:.1f}", fill=(170, 178, 192))

    draw.text(((px0 + px1) // 2 - 40, y1 - 18), xlabel, fill=(185, 192, 206))
    draw.text((x0 + 6, y0 + 22), ylabel, fill=(160, 170, 185))

    for idx_s, (xs, ys, col, label, mode) in enumerate(series):
        pts = [(tx(x), ty(y)) for x, y in zip(xs, ys) if xmin <= x <= xmax]
        if mode == "scatter":
            for px, py in pts:
                draw.ellipse([px - 2, py - 2, px + 2, py + 2], fill=col)
        elif len(pts) >= 2:
            if mode == "dashed":
                for i in range(0, len(pts) - 1, 2):
                    draw.line([pts[i], pts[i + 1]], fill=col, width=2)
            else:
                draw.line(pts, fill=col, width=2)
        # Legend entry top-left inside plot
        ly = py0 + 8 + idx_s * 16
        draw.rectangle([px0 + 8, ly + 2, px0 + 20, ly + 10], fill=col)
        draw.text((px0 + 26, ly), label, fill=(230, 235, 242))


def make_plots(u_probe: dict, p_probe: dict, u_vid: dict, p_vid: dict, u_3c: dict, p_3c: dict) -> None:
    ANALYSIS_DIR.mkdir(parents=True, exist_ok=True)

    # 1. Curves figure (4 panels via PIL)
    W_c, H_c = 1600, 960
    img = Image.new("RGB", (W_c, H_c), (14, 16, 22))
    draw = ImageDraw.Draw(img)
    draw.text(
        (24, 12),
        f"Round 62 F-01 ShallowWaterSim: RX 9070 2560x1440 Unlocked ({u_3c.get('fps', 0):.1f} fps) vs PresentPacer 30:3d ({p_3c.get('fps', 0):.1f} fps)",
        fill=(245, 248, 255),
    )

    col_u = (80, 190, 255)
    col_p = (255, 115, 95)
    col_ref = (180, 220, 140)

    # Panel A: Committed 30 Hz steps vs wall time
    draw_panel(
        draw, (20, 42, 790, 490),
        "A. Committed 30 Hz Steps vs Settled Time (SWE & WaveSim Lockstep)",
        "Settled Time (s)", "Steps",
        [
            (u_probe["series"]["t"], u_probe["series"]["swe_steps"], col_u,
             f"Unlocked ({u_probe['fps_probe']:.1f} fps): {u_probe['g1_swe_30hz_per_sec']:.2f} steps/s", "line"),
            (p_probe["series"]["t"], p_probe["series"]["swe_steps"], col_p,
             f"Pacer30 ({p_probe['fps_probe']:.1f} fps): {p_probe['g1_swe_30hz_per_sec']:.2f} steps/s", "dashed"),
        ],
    )

    # Panel B: Disturber type==0 identity: 30*|curr-prev| vs real |vel_xy|
    lim = max(max(u_probe["series"]["type0_spd_xy"] or [1.0]), max(p_probe["series"]["type0_spd_xy"] or [1.0])) * 1.05
    draw_panel(
        draw, (810, 42, 1580, 490),
        "B. Disturber type==0 Identity: 30*|curr-prev| vs Real |vel_xy|",
        "Real CPU |vel_xy| (m/s)", "30*dxy",
        [
            ([0.0, lim], [0.0, lim], col_ref, "Exact y = x identity", "line"),
            (u_probe["series"]["type0_spd_xy"][::3], u_probe["series"]["type0_est30"][::3], col_u,
             f"Unlocked (med={u_probe['type0_ratio_median']:.4f}, n={u_probe['type0_moving_samples']})", "scatter"),
            (p_probe["series"]["type0_spd_xy"][::3], p_probe["series"]["type0_est30"][::3], col_p,
             f"Pacer30 (med={p_probe['type0_ratio_median']:.4f}, n={p_probe['type0_moving_samples']})", "scatter"),
        ],
        xlim=(0.0, lim), ylim=(0.0, lim),
    )

    # Panel C: Rendered 1440p Water ROI Spatial Ripple Energy
    if u_vid and p_vid and "t_rel" in u_vid and "t_rel" in p_vid:
        draw_panel(
            draw, (20, 505, 790, 945),
            "C. Rendered 1440p Water ROI Spatial Ripple Gradient Energy",
            "Time Since Settle (s)", "Grad",
            [
                (u_vid["t_rel"], u_vid["grad_curve"], col_u, f"Unlocked (active mean={u_vid['active_grad_mean']:.2f})", "line"),
                (p_vid["t_rel"], p_vid["grad_curve"], col_p, f"Pacer30 (active mean={p_vid['active_grad_mean']:.2f})", "line"),
            ],
            xlim=(0.0, 30.0), vspan=(26.5, 27.5),
        )
        draw_panel(
            draw, (810, 505, 1580, 945),
            "D. Rendered 1440p Water ROI Bright Wake/Foam Pixels (%)",
            "Time Since Settle (s)", "Foam %",
            [
                (u_vid["t_rel"], u_vid["foam_curve"], col_u, f"Unlocked (active mean={u_vid['active_foam_pct_mean']:.2f}%)", "line"),
                (p_vid["t_rel"], p_vid["foam_curve"], col_p, f"Pacer30 (active mean={p_vid['active_foam_pct_mean']:.2f}%)", "line"),
            ],
            xlim=(0.0, 30.0), vspan=(26.5, 27.5),
        )

    img.save(ANALYSIS_DIR / "r62_water_curves.png")

    # 2. Side-by-side contact sheet (4 timestamps: Unlocked top row vs Pacer30 bottom row)
    if u_vid.get("key_imgs") and p_vid.get("key_imgs"):
        ts = sorted(set(u_vid["key_imgs"].keys()) & set(p_vid["key_imgs"].keys()))
        if ts:
            tw, th = 640, 360
            pad = 8
            hdr_h = 34
            canvas = Image.new("RGB", (len(ts) * tw + (len(ts) + 1) * pad, 2 * th + 3 * pad + 2 * hdr_h), (18, 20, 26))
            draw_cs = ImageDraw.Draw(canvas)
            for col, t in enumerate(ts):
                x0 = pad + col * (tw + pad)
                im_u = Image.fromarray(u_vid["key_imgs"][t]).resize((tw, th), Image.Resampling.LANCZOS)
                canvas.paste(im_u, (x0, pad + hdr_h))
                draw_cs.text((x0 + 6, pad + 8), f"Unlocked ({u_3c.get('fps', 0):.1f} fps) | t_settle=+{t:.1f}s", fill=(120, 210, 255))
                y1 = 2 * pad + hdr_h + th
                im_p = Image.fromarray(p_vid["key_imgs"][t]).resize((tw, th), Image.Resampling.LANCZOS)
                canvas.paste(im_p, (x0, y1 + hdr_h))
                draw_cs.text((x0 + 6, y1 + 8), f"Pacer30 ({p_3c.get('fps', 0):.1f} fps) | t_settle=+{t:.1f}s", fill=(255, 165, 130))
            canvas.save(ANALYSIS_DIR / "r62_water_contact_sheet.png")


def main() -> int:
    ANALYSIS_DIR.mkdir(parents=True, exist_ok=True)
    comp_map = load_comp_names()

    runs = [
        "step1_lanto_water_unlocked_1440p",
        "step1_lanto_water_pacer30_1440p",
        "step2_verify_water_unlocked_1440p",
        "step2_verify_water_pacer30_1440p",
    ]
    data: dict[str, Any] = {}
    for rn in runs:
        rd = RUNS_ROOT / rn
        if not rd.exists():
            continue
        meta = parse_log_meta(rd)
        ft = parse_frame_times(rd, settle_start=2.0)
        p3c = parse_profile_3c(rd, comp_map)
        probe = parse_water_probe(rd)
        vid = analyze_mp4_water(rd, meta.get("settle_t_anc", 22.0)) if (rd / "raw_backbuffer.mp4").exists() else {}
        data[rn] = {"meta": meta, "frame_times": ft, "profile_3c": p3c, "probe": probe, "video": vid}

    # Build plots using Step 2 (or fallback to Step 1 if Step 2 missing)
    u_key = "step2_verify_water_unlocked_1440p" if "step2_verify_water_unlocked_1440p" in data else "step1_lanto_water_unlocked_1440p"
    p_key = "step2_verify_water_pacer30_1440p" if "step2_verify_water_pacer30_1440p" in data else "step1_lanto_water_pacer30_1440p"
    make_plots(
        data[u_key]["probe"], data[p_key]["probe"],
        data[u_key]["video"], data[p_key]["video"],
        data[u_key]["profile_3c"], data[p_key]["profile_3c"],
    )

    # Summarize text report
    lines = ["=== Round 62 Dynamic Verification Report: F-01 ShallowWaterSim (RX 9070 2560x1440) ==="]
    for rn, d in data.items():
        ft = d["frame_times"]
        m = d["meta"]
        pr = d["probe"]
        p3c = d["profile_3c"]
        v = d["video"]
        lines.append(f"\n--- {rn} ---")
        lines.append(f"  FrameTimes (settled): {ft}")
        lines.append(f"  ProfileWindow: target={m.get('prof_target')} actual={m.get('prof_start_t_anc')}..{m.get('prof_end_t_anc')}s frames={m.get('prof_frames')} avg={m.get('prof_avg_ms')}ms ({m.get('prof_fps')} fps) | d3d12_err={m.get('d3d12_err')}")
        lines.append(f"  Render1to1: {m.get('render_1to1')}")
        lines.append(f"  HiddenDesktop: {m.get('hidden_desktop')}")
        lines.append(f"  LastFramePerf: {m.get('last_frame_perf')}")
        if pr:
            lines.append(
                f"  RPM Probe: dur={pr['dur_game_s']}s fps={pr['fps_probe']} | "
                f"SWE_30Hz={pr['g1_swe_30hz_per_sec']}/s ({pr['g1_swe_30hz_steps']}) | "
                f"WaveRing={pr['g1_wave_ring_per_sec']}/s ({pr['g1_wave_ring_rotations']}) | "
                f"mod3_mismatch={pr['mod3_mismatch']} | max|accS-accW|={pr['max_accum_diff']} | "
                f"enable_foam_nz={pr['enable_foam_nonzero_samples']} | "
                f"type0(n={pr['type0_moving_samples']}): 30*dxy/|vel_xy| med={pr['type0_ratio_median']} [p05={pr['type0_ratio_p05']}, p95={pr['type0_ratio_p95']}] max_err={pr['type0_max_abs_err']}"
            )
        if p3c:
            lines.append(f"  [3C] CS resolved={p3c['cs_resolved_in_3c']}/{p3c['cs_total_in_3c']} @ {p3c['fps']} fps:")
            for cname, info in sorted(p3c["water_passes"].items()):
                lines.append(f"    {cname:78s} {info['disp_per_frame']:6.2f}/f ({info['disp_per_sec']:6.1f}/s) {info['ms_per_frame']:.3f} ms/f")
        if v and "active_grad_mean" in v:
            lines.append(
                f"  1440p Video ROI (frames={v['raw_mp4_frames']}, real_dur={v['real_dur_s']}s, real_fps={v['real_fps']}): "
                f"active_grad={v['active_grad_mean']} (p95={v['active_grad_p95']}) | "
                f"active_tdiff(0.1s)={v['active_tdiff_mean']} | active_foam={v['active_foam_pct_mean']}% | "
                f"pause_grad={v['pause_grad_mean']} | pause_foam={v['pause_foam_pct_mean']}% | magenta_frames={v['magenta_frames']}"
            )

    # Head-to-head Step 2 ratios
    u2, p2 = data.get(u_key), data.get(p_key)
    if u2 and p2:
        lines.append(f"\n=== Paired Comparison ({u_key} vs {p_key}) ===")
        fps_ratio = u2["frame_times"]["fps"] / p2["frame_times"]["fps"]
        swe_ratio = u2["probe"]["g1_swe_30hz_per_sec"] / p2["probe"]["g1_swe_30hz_per_sec"]
        wav_ratio = u2["probe"]["g1_wave_ring_per_sec"] / p2["probe"]["g1_wave_ring_per_sec"]
        lines.append(f"  FPS ratio (Unlocked / Pacer30)            : {u2['frame_times']['fps']:.3f} / {p2['frame_times']['fps']:.3f} = {fps_ratio:.4f}x")
        lines.append(f"  SWE 30Hz step rate ratio                  : {u2['probe']['g1_swe_30hz_per_sec']:.3f} / {p2['probe']['g1_swe_30hz_per_sec']:.3f} = {swe_ratio:.4f}x")
        lines.append(f"  SurfaceWaveSim 30Hz ring rotation ratio   : {u2['probe']['g1_wave_ring_per_sec']:.3f} / {p2['probe']['g1_wave_ring_per_sec']:.3f} = {wav_ratio:.4f}x")
        if u2["video"].get("active_grad_mean") and p2["video"].get("active_grad_mean"):
            gr_r = u2["video"]["active_grad_mean"] / p2["video"]["active_grad_mean"]
            td_r = u2["video"]["active_tdiff_mean"] / p2["video"]["active_tdiff_mean"]
            fm_r = u2["video"]["active_foam_pct_mean"] / max(p2["video"]["active_foam_pct_mean"], 1e-6)
            lines.append(f"  Rendered 1440p Ripple Grad ratio (U/P30)  : {u2['video']['active_grad_mean']:.4f} / {p2['video']['active_grad_mean']:.4f} = {gr_r:.4f}x")
            lines.append(f"  Rendered 1440p Wave Motion Diff ratio     : {u2['video']['active_tdiff_mean']:.4f} / {p2['video']['active_tdiff_mean']:.4f} = {td_r:.4f}x")
            lines.append(f"  Rendered 1440p Wake/Foam ROI ratio        : {u2['video']['active_foam_pct_mean']:.4f}% / {p2['video']['active_foam_pct_mean']:.4f}% = {fm_r:.4f}x")
        # Compare [3C] dispatches/f & dispatches/s for shared water passes
        u_wp = u2["profile_3c"].get("water_passes", {})
        p_wp = p2["profile_3c"].get("water_passes", {})
        all_names = sorted(set(u_wp.keys()) | set(p_wp.keys()))
        if all_names:
            lines.append("  [3C] Settled Water CS Dispatches (Unlocked vs Pacer30):")
            for nm in all_names:
                ui = u_wp.get(nm)
                pi = p_wp.get(nm)
                u_s = f"{ui['disp_per_frame']:5.2f}/f ({ui['disp_per_sec']:5.1f}/s)" if ui else "   absent       "
                p_s = f"{pi['disp_per_frame']:5.2f}/f ({pi['disp_per_sec']:5.1f}/s)" if pi else "   absent       "
                ratio_s = f"{ui['disp_per_sec']/pi['disp_per_sec']:.2f}x/s" if (ui and pi and pi['disp_per_sec'] > 0) else "—"
                lines.append(f"    {nm:78s} U={u_s} | P30={p_s} | {ratio_s}")

    # Strip large arrays before dumping JSON
    json_out = {}
    for rn, d in data.items():
        json_out[rn] = {
            "meta": d["meta"],
            "frame_times": d["frame_times"],
            "profile_3c": d["profile_3c"],
            "probe": {k: v for k, v in d["probe"].items() if k != "series"},
            "video": {k: v for k, v in d["video"].items() if k not in ("t_rel", "grad_curve", "tdiff_curve", "foam_curve", "key_imgs")},
        }
    (ANALYSIS_DIR / "r62_water_metrics.json").write_text(json.dumps(json_out, indent=2), encoding="utf-8")
    (ANALYSIS_DIR / "r62_water_report.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
