#!/usr/bin/env python3
"""Round 59 F-15 Dynamic Analysis (Strictly Read-Only):
Analyzes all RX 9070 2560x1440 paired runs in build/runs/r59_f15_cloth/:
  1. Steady-window perf, transport metrics, hidden desktop, healthcheck, locked SHA-256 parity.
  2. bvh_skinning:*SecMotion* / WindNew / smh_* dispatch counts & fps scaling index.
  3. Sub-pixel overhead power Cable vertical sway tracking & FFT frequency/amplitude/velocity
     on 1:1 native 1440p crop videos (p3_keys_video_unlocked vs p3_keys_video_pacer30, t=0..12s).
  4. Character SecMotion (Jason t-shirt/pants) & roof tarp motion energy, impulse response,
     and post-stop settling time on full backbuffer videos (t=0..24s).
  5. Side-by-side PNG contact sheet + summary report in build/runs/r59_f15_cloth/analysis/.
"""
from __future__ import annotations

import csv
import json
import math
import re
import subprocess
import sys
from pathlib import Path
import numpy as np
from PIL import Image, ImageDraw
import imageio_ffmpeg

ROOT = Path(__file__).resolve().parents[2]
RUN_ROOT = ROOT / "build" / "runs" / "r59_f15_cloth"
OUT_DIR = RUN_ROOT / "analysis"
OUT_DIR.mkdir(parents=True, exist_ok=True)
FFMPEG = imageio_ffmpeg.get_ffmpeg_exe()

RUNS = [
    "p1_keys_static_unlocked_1440p",
    "p1_keys_static_pacer30_1440p",
    "p2_coast_move_unlocked_1440p",
    "p2_coast_move_pacer30_1440p",
    "p3_keys_video_unlocked_1440p",
    "p3_keys_video_pacer30_1440p",
]


def parse_run_metrics(name: str) -> dict:
    d = RUN_ROOT / name
    info: dict = {"name": name, "exists": d.exists()}
    if not d.exists():
        return info

    # Hidden desktop
    hd = (d / "hidden_desktop.log").read_text(encoding="utf-8", errors="replace") if (d / "hidden_desktop.log").exists() else ""
    hd_lines = [ln for ln in hd.splitlines() if "[HIDDEN_DESKTOP]" in ln]
    info["hd_count"] = len(hd_lines)
    info["hd_all_verified"] = bool(hd_lines) and all("verified=HDESK+PEB" in ln and "desktop='WinSta0\\gta6-bench'" in ln for ln in hd_lines)

    # Healthcheck
    for k in ("pre", "post"):
        p = d / f"healthcheck_{k}.txt"
        txt = p.read_text(encoding="utf-8", errors="replace").strip() if p.exists() else ""
        info[f"hc_{k}"] = txt

    # Hashes PRE == POST == baseline (format-agnostic: compare 7 sha256 sets)
    base_h = (RUN_ROOT / "hashes.txt").read_text(encoding="utf-8", errors="replace") if (RUN_ROOT / "hashes.txt").exists() else ""
    base_sha = sorted(set(re.findall(r"[0-9A-Fa-f]{64}", base_h)))
    h_txt = (d / "hashes.txt").read_text(encoding="utf-8", errors="replace") if (d / "hashes.txt").exists() else ""
    run_sha_all = [x.upper() for x in re.findall(r"[0-9A-Fa-f]{64}", h_txt)]
    base_up = [x.upper() for x in base_sha]
    info["hashes_match_baseline"] = (
        len(base_up) == 7
        and len(run_sha_all) == 14
        and sorted(set(run_sha_all[:7])) == base_up
        and sorted(set(run_sha_all[7:])) == base_up
    )

    # Native log
    log_txt = (d / "gta6_native.log").read_text(encoding="utf-8", errors="replace") if (d / "gta6_native.log").exists() else ""
    m_st = re.search(
        r"TELEPORT_STEADY_SUMMARY.*?frames=(\d+).*?sum=([\d.]+)ms\s+avg=([\d.]+)ms/f\s+\(([\d.]+)fps\)\s+med=([\d.]+)ms\s+p90=([\d.]+)ms\s+p99=([\d.]+)ms\s+1%_low\[worst_\d+\]=([\d.]+)ms\s+\(([\d.]+)fps\).*?max=([\d.]+)ms",
        log_txt,
    )
    if m_st:
        info["steady_frames"] = int(m_st.group(1))
        info["steady_sum_ms"] = float(m_st.group(2))
        info["avg_ms"] = float(m_st.group(3))
        info["avg_fps"] = float(m_st.group(4))
        info["med_ms"] = float(m_st.group(5))
        info["p90_ms"] = float(m_st.group(6))
        info["p99_ms"] = float(m_st.group(7))
        info["low1_ms"] = float(m_st.group(8))
        info["low1_fps"] = float(m_st.group(9))
        info["max_ms"] = float(m_st.group(10))

    m_th = re.search(r"TELEPORT_STEADY_THRESHOLDS.*?>33\.3ms=(\d+)\(([\d.]+)%\)", log_txt)
    if m_th:
        info["gt_33_3ms"] = int(m_th.group(1))
        info["gt_33_3ms_pct"] = float(m_th.group(2))

    m_1to1 = re.search(r"RENDER_1TO1_VERIFY\[SETTLE_AUTO_EXIT[^\]]*\]:\s*(.*)", log_txt)
    info["render_1to1"] = m_1to1.group(1).strip() if m_1to1 else ""
    info["d3d12_err"] = len(re.findall(r"D3D12 ERROR|DeviceRemoved|0x887A000[567]", log_txt))

    # Last steady FRAME_PERF line
    fp_lines = re.findall(r"FRAME_PERF #\d+.*", log_txt)
    info["last_frame_perf"] = fp_lines[-1] if fp_lines else ""

    # Video recorder log lines
    info["video_logs"] = [ln.strip() for ln in log_txt.splitlines() if "DIAG_VIDEO_REC" in ln]

    # timing_dispatch_summary.tsv
    disp_p = d / "timing_dispatch_summary.tsv"
    if disp_p.exists():
        lines = disp_p.read_text(encoding="utf-8", errors="replace").splitlines()
        info["disp_header"] = lines[0] if lines else ""
        win_rows = {}
        if len(lines) > 2:
            hdr = lines[1].split("\t")
            for ln in lines[2:]:
                cols = ln.split("\t")
                if len(cols) >= len(hdr) and cols[0] == "win_settle_2_32":
                    row = dict(zip(hdr, cols))
                    win_rows[row["shader"]] = {
                        "total": int(row["total_count"]),
                        "per_frame": float(row["per_frame"]),
                        "per_sec": float(row["per_sec"]),
                        "avg_gx": float(row["avg_gx"]),
                    }
        info["win_dispatches"] = win_rows

    # timing_frames.tsv dt_game ratio check
    tf_p = d / "timing_frames.tsv"
    if tf_p.exists():
        # Check steady window dt_f / dt_game if present
        with open(tf_p, "r", encoding="utf-8", errors="replace") as f:
            hdr_line = ""
            for ln in f:
                if not ln.startswith("#"):
                    hdr_line = ln.strip()
                    break
            info["timing_frames_hdr"] = hdr_line

    return info


def probe_video_wh(mp4: Path) -> tuple[int, int]:
    cmd = [FFMPEG, "-hide_banner", "-i", str(mp4)]
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    m = re.search(r"Video:.*?,\s*(\d+)x(\d+)", p.stderr)
    if not m:
        raise RuntimeError(f"Cannot probe {mp4}: {p.stderr[-400:]}")
    return int(m.group(1)), int(m.group(2))


def decode_video_rgb(mp4: Path, w: int, h: int, max_frames: int | None = None) -> np.ndarray:
    cmd = [
        FFMPEG, "-hide_banner", "-loglevel", "error",
        "-i", str(mp4),
        "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
    ]
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if p.returncode != 0:
        raise RuntimeError(f"ffmpeg decode failed for {mp4}: {p.stderr.decode('utf-8','ignore')}")
    frame_bytes = w * h * 3
    n = len(p.stdout) // frame_bytes
    if max_frames is not None:
        n = min(n, max_frames)
    arr = np.frombuffer(p.stdout[: n * frame_bytes], dtype=np.uint8).reshape(n, h, w, 3)
    return arr


def load_pts_tsv(pts_path: Path) -> tuple[np.ndarray, list[dict]]:
    rows = []
    ts = []
    with open(pts_path, "r", encoding="utf-8", errors="replace") as f:
        hdr = None
        for ln in f:
            if ln.startswith("#") or not ln.strip():
                continue
            cols = ln.strip().split("\t")
            if hdr is None:
                hdr = cols
                continue
            row = dict(zip(hdr, cols))
            rows.append(row)
            # Pick wall-clock relative seconds column
            for cand in ("t_rec_s", "t_rel_s", "t_settle_s", "t_wall_s", "t_anc_s", "pts_s"):
                if cand in row:
                    ts.append(float(row[cand]))
                    break
            else:
                # Fallback to 2nd or 3rd float column
                ts.append(float(cols[2]) if len(cols) > 2 else float(len(ts)) / 60.0)
    t_arr = np.array(ts, dtype=np.float64)
    if len(t_arr) > 0:
        t_arr = t_arr - t_arr[0]
    return t_arr, rows


def track_cable_subpixel(gray_frames: np.ndarray, x_range: tuple[int, int], y_range: tuple[int, int]) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Track dark thin overhead wire against bright blue sky with sub-pixel centroid accuracy.
    Returns (mean_y_per_frame, per_col_y0, per_col_amp_px).
    """
    x0, x1 = x_range
    y0, y1 = y_range
    roi = gray_frames[:, y0:y1, x0:x1].astype(np.float32)  # (N, H, W)
    N, H, W = roi.shape
    # Reference wire location from temporal mean frame
    mean_img = roi.mean(axis=0)  # (H, W)
    # Estimate local sky background per column using 85th percentile across y
    sky_bg = np.percentile(mean_img, 85, axis=0)  # (W,)
    darkness_mean = sky_bg[None, :] - mean_img  # positive where darker than sky
    # For each column, find peak darkness location (only keep columns with strong dark wire > 20 luma drop)
    peak_y = np.argmax(darkness_mean, axis=0)
    peak_val = darkness_mean[peak_y, np.arange(W)]
    valid_cols = np.where((peak_val >= 18.0) & (peak_y >= 6) & (peak_y <= H - 7))[0]
    if len(valid_cols) < 5:
        return np.zeros(N), np.array([]), np.array([])

    # Track sub-pixel centroid in a +-5 px vertical window around peak_y for each valid column
    win_half = 5
    col_traces = np.zeros((N, len(valid_cols)), dtype=np.float64)
    for ci, col in enumerate(valid_cols):
        py = int(peak_y[col])
        ys = np.arange(py - win_half, py + win_half + 1, dtype=np.float64)
        strip = roi[:, py - win_half : py + win_half + 1, col]  # (N, 11)
        # Local sky reference from top+bottom edge of strip
        bg = 0.5 * (strip[:, 0] + strip[:, -1])[:, None]
        wgt = np.maximum(0.0, bg - strip - 4.0)
        wsum = wgt.sum(axis=1)
        # Fallback to min if wsum tiny
        cy = np.where(wsum > 1e-3, (wgt * ys[None, :]).sum(axis=1) / np.maximum(wsum, 1e-6), float(py))
        col_traces[:, ci] = cy + y0

    # Aggregate median across valid columns (robust to passing birds/compression!)
    # Subtract per-column static baseline first so diagonal wires combine cleanly!
    col_base = np.median(col_traces, axis=0, keepdims=True)
    col_delta = col_traces - col_base
    wire_dy = np.median(col_delta, axis=1)
    col_ptp = np.percentile(col_delta, 98, axis=0) - np.percentile(col_delta, 2, axis=0)
    return wire_dy, valid_cols + x0, peak_y[valid_cols] + y0


def spectral_metrics(t: np.ndarray, y: np.ndarray, t_lo: float, t_hi: float, fs: float = 100.0) -> dict:
    mask = (t >= t_lo) & (t <= t_hi)
    if mask.sum() < 20:
        return {"ok": False, "n": int(mask.sum())}
    ts = t[mask]
    ys = y[mask]
    # Uniform resample for unbiased FFT comparison between 30fps and 51fps
    t_u = np.arange(ts[0], ts[-1], 1.0 / fs)
    y_u = np.interp(t_u, ts, ys)
    # Remove linear trend
    coef = np.polyfit(t_u - t_u[0], y_u, 1)
    y_dt = y_u - np.polyval(coef, t_u - t_u[0])
    # Also compute derivative on original (uninterpolated) wall-clock samples to measure true speed
    dt_orig = np.diff(ts)
    dy_orig = np.diff(ys)
    valid_dt = dt_orig > 1e-4
    vel_rms = float(np.sqrt(np.mean((dy_orig[valid_dt] / dt_orig[valid_dt]) ** 2)))
    # Smoothly filtered velocity (at 10 Hz lowpass on uniform grid) to suppress quantization noise
    # Simple moving average 0.1s window
    k = max(1, int(round(0.10 * fs)))
    y_sm = np.convolve(y_dt, np.ones(k) / k, mode="valid")
    vel_sm_rms = float(np.sqrt(np.mean((np.diff(y_sm) * fs) ** 2)))

    # Hann-windowed FFT (focus on 0.12 Hz .. 6.0 Hz physical sway band)
    win = np.hanning(len(y_dt))
    spec = np.abs(np.fft.rfft(y_dt * win)) ** 2
    freqs = np.fft.rfftfreq(len(y_dt), d=1.0 / fs)
    band = (freqs >= 0.12) & (freqs <= 6.0)
    f_b = freqs[band]
    p_b = spec[band]
    if len(p_b) > 0 and p_b.sum() > 0:
        pk_i = int(np.argmax(p_b))
        f_peak = float(f_b[pk_i])
        f_centroid = float((f_b * p_b).sum() / p_b.sum())
        # Top 3 local peaks
        top_idx = np.argsort(p_b)[::-1][:5]
        top_freqs = [(round(float(f_b[i]), 3), round(float(p_b[i] / p_b.sum()), 3)) for i in top_idx]
    else:
        f_peak, f_centroid, top_freqs = 0.0, 0.0, []

    return {
        "ok": True,
        "n_orig": int(mask.sum()),
        "dur_s": round(float(ts[-1] - ts[0]), 3),
        "rms_px": round(float(np.sqrt(np.mean(y_dt ** 2))), 4),
        "ptp_px": round(float(np.percentile(y_dt, 99) - np.percentile(y_dt, 1)), 4),
        "ptp_raw_px": round(float(y_dt.max() - y_dt.min()), 4),
        "vel_rms_px_s": round(vel_rms, 4),
        "vel_sm_rms_px_s": round(vel_sm_rms, 4),
        "f_peak_hz": round(f_peak, 4),
        "f_centroid_hz": round(f_centroid, 4),
        "top_freqs": top_freqs,
        "t_u": t_u.tolist(),
        "y_dt": y_dt.tolist(),
    }


def analyze_roi_motion_energy(gray_frames: np.ndarray, t: np.ndarray, box_norm: tuple[float, float, float, float], intervals: list[tuple[str, float, float]]) -> dict:
    """Compute wall-clock normalized motion energy (|dI/dt| luma/s) and post-stop settling metrics."""
    N, H, W = gray_frames.shape
    x0, y0, bw, bh = box_norm
    ix0, ix1 = int(x0 * W), int((x0 + bw) * W)
    iy0, iy1 = int(y0 * H), int((y0 + bh) * H)
    roi = gray_frames[:, iy0:iy1, ix0:ix1].astype(np.float32)
    # Resample to common 30 Hz wall-clock grid so 30fps vs 51fps frame-diff dt is IDENTICAL (1/30 s)!
    t_grid = np.arange(0.0, min(t[-1], 23.5), 1.0 / 30.0)
    # Nearest-neighbor frame index at each 30 Hz wall-clock instant
    idx = np.searchsorted(t, t_grid, side="left")
    idx = np.clip(idx, 0, N - 1)
    g30 = roi[idx]  # (M, h, w)
    # Frame-to-frame absolute difference at matched 33.33 ms wall-clock steps -> ZERO dt bias!
    diff30 = np.abs(np.diff(g30, axis=0)).mean(axis=(1, 2))  # (M-1,)
    t_mid = 0.5 * (t_grid[:-1] + t_grid[1:])

    res = {"box_px": [ix0, iy0, ix1, iy1], "intervals": {}}
    for label, a, b in intervals:
        m = (t_mid >= a) & (t_mid <= b)
        if m.sum() == 0:
            continue
        vals = diff30[m]
        res["intervals"][label] = {
            "mean_diff": round(float(vals.mean()), 4),
            "p90_diff": round(float(np.percentile(vals, 90)), 4),
            "max_diff": round(float(vals.max()), 4),
        }
    return res, t_mid, diff30


def main() -> None:
    report_lines = []
    def log(s: str = "") -> None:
        report_lines.append(s)
        print(s)

    log("=" * 96)
    log("ROUND 59 F-15 DYNAMIC ANALYSIS REPORT (RX 9070, 2560x1440, WinSta0\\gta6-bench)")
    log("=" * 96)

    all_m = {r: parse_run_metrics(r) for r in RUNS}

    log("\n--- 1. STEADY-WINDOW PERFORMANCE, SAFETY & TRANSPORT SUMMARY ---")
    for r in RUNS:
        m = all_m[r]
        if not m.get("exists"):
            log(f"  {r}: MISSING")
            continue
        log(f"\n  [{r}]")
        log(f"    steady={m.get('steady_frames')}f, avg={m.get('avg_ms')}ms/f ({m.get('avg_fps')}fps), med={m.get('med_ms')}ms, p99={m.get('p99_ms')}ms, 1%low={m.get('low1_ms')}ms ({m.get('low1_fps')}fps), >33.3ms={m.get('gt_33_3ms')} ({m.get('gt_33_3ms_pct')}%)")
        log(f"    hidden_desktop={m.get('hd_count')} procs verified={m.get('hd_all_verified')} | hashes_match_baseline={m.get('hashes_match_baseline')} | d3d12_err={m.get('d3d12_err')}")
        log(f"    hc_pre={m.get('hc_pre')}")
        log(f"    hc_post={m.get('hc_post')}")
        log(f"    1to1={m.get('render_1to1')[:140]}")
        log(f"    last_FRAME_PERF={m.get('last_frame_perf')}")
        if m.get("video_logs"):
            for vl in m["video_logs"]:
                log(f"    {vl}")

    log("\n--- 2. PAIRED DISPATCH SCALING (bvh_skinning:*SecMotion* / WindNew / smh_*) ---")
    pairs = [
        ("Pair 1 (Lanto Keys static)", "p1_keys_static_unlocked_1440p", "p1_keys_static_pacer30_1440p"),
        ("Pair 2 (r18_coast_walk move)", "p2_coast_move_unlocked_1440p", "p2_coast_move_pacer30_1440p"),
        ("Pair 3 (Lanto Keys video+impulse)", "p3_keys_video_unlocked_1440p", "p3_keys_video_pacer30_1440p"),
    ]
    for pname, ru, r30 in pairs:
        mu, m30 = all_m[ru], all_m[r30]
        if not (mu.get("avg_fps") and m30.get("avg_fps")):
            continue
        fps_ratio = mu["avg_fps"] / m30["avg_fps"]
        log(f"\n  [{pname}] FPS: {mu['avg_fps']:.3f} vs {m30['avg_fps']:.3f} -> ratio = {fps_ratio:.4f}x")
        du = mu.get("win_dispatches", {})
        d30 = m30.get("win_dispatches", {})
        sh_names = sorted(set(du) | set(d30))
        for sh in sh_names:
            if any(k in sh for k in ("SecMotion", "Cable", "Rope", "CS_ApplyAeroWakes", "CS_ProjectionIteration", "CS_AdvectStep")):
                u = du.get(sh, {"per_frame": 0.0, "per_sec": 0.0, "total": 0})
                p = d30.get(sh, {"per_frame": 0.0, "per_sec": 0.0, "total": 0})
                r_sec = (u["per_sec"] / p["per_sec"]) if p["per_sec"] > 0 else float("nan")
                s_idx = (r_sec / fps_ratio) if p["per_sec"] > 0 else float("nan")
                log(f"    {sh:<74s}  U={u['per_frame']:6.2f}/f ({u['per_sec']:7.2f}/s)  P30={p['per_frame']:6.2f}/f ({p['per_sec']:7.2f}/s)  ratio={r_sec:5.3f}x  idx={s_idx:5.3f}")

    # =========================================================================
    # 3. PAIR 3 VIDEO QUANTITATIVE ANALYSIS (CABLE SUB-PIXEL + SECMOTION ROI)
    # =========================================================================
    u_dir = RUN_ROOT / "p3_keys_video_unlocked_1440p"
    p_dir = RUN_ROOT / "p3_keys_video_pacer30_1440p"
    if (u_dir / "video_cable_crop.mp4").exists() and (p_dir / "video_cable_crop.mp4").exists():
        log("\n" + "=" * 96)
        log("3. SUB-PIXEL OVERHEAD POWER CABLE SWAY ANALYSIS (1:1 NATIVE 1440p CROP, t=0.0..12.0s STATIC)")
        log("=" * 96)
        tu, _ = load_pts_tsv(u_dir / "video_full.mp4.pts.tsv")
        tp, _ = load_pts_tsv(p_dir / "video_full.mp4.pts.tsv")
        cw, ch = probe_video_wh(u_dir / "video_cable_crop.mp4")
        log(f"  Crop video geometry: {cw}x{ch} | PTS counts: unlocked={len(tu)} (dur={tu[-1]:.3f}s, eff_fps={len(tu)/max(tu[-1],1e-3):.2f}), pacer30={len(tp)} (dur={tp[-1]:.3f}s, eff_fps={len(tp)/max(tp[-1],1e-3):.2f})")

        cu_rgb = decode_video_rgb(u_dir / "video_cable_crop.mp4", cw, ch)
        cp_rgb = decode_video_rgb(p_dir / "video_cable_crop.mp4", cw, ch)
        nu = min(len(tu), len(cu_rgb))
        np_ = min(len(tp), len(cp_rgb))
        tu, cu_rgb = tu[:nu], cu_rgb[:nu]
        tp, cp_rgb = tp[:np_], cp_rgb[:np_]
        cu_gray = (0.299 * cu_rgb[..., 0] + 0.587 * cu_rgb[..., 1] + 0.114 * cu_rgb[..., 2]).astype(np.float32)
        cp_gray = (0.299 * cp_rgb[..., 0] + 0.587 * cp_rgb[..., 1] + 0.114 * cp_rgb[..., 2]).astype(np.float32)

        # Save crop frame 0 with coordinate grid so we verify exact cable ROI coordinates visually!
        # Cable crop covers normalized x=[0.54, 0.88] (870px), y=[0.00, 0.34] (490px).
        # Span A (upper diagonal cable in clear sky): x_norm in [0.58..0.64] -> crop x in [100..260], y in [5..140]
        # Span B (right catenary cables between house right eave & right trees): x_norm in [0.68..0.76] -> crop x in [360..560], y in [280..410]
        # Also auto-scan static-window pixel std map to confirm which pixels actually move!
        mask_u12 = tu <= 11.8
        mask_p12 = tp <= 11.8

        # Three 100% pure clear-sky foliage-free cable boxes inside 870x490 crop (verified visually on cable_roi_overlay.png):
        spans = [
            ("Cable1_TopDiag_PureSky",     (152, 242), (8, 82)),
            ("Cable2_RightTopCatenary",    (390, 525), (320, 368)),
            ("Cable3_RightLowCatenary",    (455, 530), (355, 410)),
        ]
        cable_results = {}
        overlay_u = Image.fromarray(cu_rgb[min(10, nu - 1)].copy())
        draw_ov = ImageDraw.Draw(overlay_u)

        for sname, xr, yr in spans:
            dy_u, xs_u, ys_u = track_cable_subpixel(cu_gray[mask_u12], xr, yr)
            dy_p, xs_p, ys_p = track_cable_subpixel(cp_gray[mask_p12], xr, yr)
            mu_sp = spectral_metrics(tu[mask_u12], dy_u, 0.2, 11.6)
            mp_sp = spectral_metrics(tp[mask_p12], dy_p, 0.2, 11.6)
            cable_results[sname] = {"unlocked": mu_sp, "pacer30": mp_sp, "valid_cols_u": len(xs_u), "valid_cols_p": len(xs_p)}
            # Draw box & tracked points on overlay
            draw_ov.rectangle([xr[0], yr[0], xr[1], yr[1]], outline=(255, 255, 0), width=2)
            for xx, yy in zip(xs_u[::4], ys_u[::4]):
                draw_ov.ellipse([xx - 2, yy - 2, xx + 2, yy + 2], fill=(255, 40, 40))

            log(f"\n  [{sname}] valid_cols=(U:{len(xs_u)}, P30:{len(xs_p)})")
            if mu_sp.get("ok") and mp_sp.get("ok"):
                f_rat = mu_sp["f_peak_hz"] / mp_sp["f_peak_hz"] if mp_sp["f_peak_hz"] > 0 else float("nan")
                fc_rat = mu_sp["f_centroid_hz"] / mp_sp["f_centroid_hz"] if mp_sp["f_centroid_hz"] > 0 else float("nan")
                v_rat = mu_sp["vel_sm_rms_px_s"] / mp_sp["vel_sm_rms_px_s"] if mp_sp["vel_sm_rms_px_s"] > 0 else float("nan")
                a_rat = mu_sp["rms_px"] / mp_sp["rms_px"] if mp_sp["rms_px"] > 0 else float("nan")
                log(f"    Unlocked ({all_m['p3_keys_video_unlocked_1440p'].get('avg_fps',0):.2f}fps): rms={mu_sp['rms_px']:.4f}px, ptp98={mu_sp['ptp_px']:.4f}px, vel_sm={mu_sp['vel_sm_rms_px_s']:.4f}px/s, f_peak={mu_sp['f_peak_hz']:.3f}Hz, f_cent={mu_sp['f_centroid_hz']:.3f}Hz, top={mu_sp['top_freqs'][:3]}")
                log(f"    Pacer30  ({all_m['p3_keys_video_pacer30_1440p'].get('avg_fps',0):.2f}fps): rms={mp_sp['rms_px']:.4f}px, ptp98={mp_sp['ptp_px']:.4f}px, vel_sm={mp_sp['vel_sm_rms_px_s']:.4f}px/s, f_peak={mp_sp['f_peak_hz']:.3f}Hz, f_cent={mp_sp['f_centroid_hz']:.3f}Hz, top={mp_sp['top_freqs'][:3]}")
                log(f"    Ratios (Unlocked/30fps): amp_rms={a_rat:.3f}x | vel_sm={v_rat:.3f}x | f_peak={f_rat:.3f}x | f_centroid={fc_rat:.3f}x  (FPS ratio={all_m['p3_keys_video_unlocked_1440p'].get('avg_fps',51)/all_m['p3_keys_video_pacer30_1440p'].get('avg_fps',30):.3f}x)")

        overlay_u.save(OUT_DIR / "cable_roi_overlay.png")

        # =====================================================================
        # 4. FULL-VIDEO SECMOTION (JASON T-SHIRT/SHORTS) & TARP MOTION ANALYSIS
        # =====================================================================
        log("\n" + "=" * 96)
        log("4. FULL-VIDEO SECMOTION & ROOF TARP MOTION ENERGY (MATCHED 30 Hz WALL-CLOCK GRID)")
        log("=" * 96)
        fw, fh = probe_video_wh(u_dir / "video_full.mp4")
        fu_rgb = decode_video_rgb(u_dir / "video_full.mp4", fw, fh)
        fp_rgb = decode_video_rgb(p_dir / "video_full.mp4", fw, fh)
        nfu = min(len(tu), len(fu_rgb))
        nfp = min(len(tp), len(fp_rgb))
        fu_gray = (0.299 * fu_rgb[:nfu, ..., 0] + 0.587 * fu_rgb[:nfu, ..., 1] + 0.114 * fu_rgb[:nfu, ..., 2]).astype(np.float32)
        fp_gray = (0.299 * fp_rgb[:nfp, ..., 0] + 0.587 * fp_rgb[:nfp, ..., 1] + 0.114 * fp_rgb[:nfp, ..., 2]).astype(np.float32)

        intervals = [
            ("static_idle_0.5_11.5s", 0.5, 11.5),
            ("impulse1_LSL_12.5_13.7s", 12.5, 13.7),
            ("settle1_13.7_14.8s", 13.7, 14.8),
            ("impulse2_LSR_14.8_16.0s", 14.8, 16.0),
            ("settle2_16.0_17.2s", 16.0, 17.2),
            ("impulse3_LSU_17.2_18.4s", 17.2, 18.4),
            ("settle3_18.4_19.6s", 18.4, 19.6),
            ("impulse4_LSD_19.6_20.8s", 19.6, 20.8),
            ("settle4_20.8_23.0s", 20.8, 23.0),
        ]
        rois = [
            ("Jason_Torso_SecMotion", (0.31, 0.44, 0.18, 0.50)),
            ("House_RoofTarp_Fabric", (0.48, 0.15, 0.17, 0.10)),
            ("Full_Center_MoveBand",  (0.22, 0.35, 0.56, 0.60)),
        ]
        roi_summary = {}
        for rname, box in rois:
            eu, tmu, d30u = analyze_roi_motion_energy(fu_gray, tu[:nfu], box, intervals)
            ep, tmp, d30p = analyze_roi_motion_energy(fp_gray, tp[:nfp], box, intervals)
            roi_summary[rname] = {"unlocked": eu, "pacer30": ep}
            # Cross-correlation on matched 30Hz timeline
            L = min(len(d30u), len(d30p))
            corr_all = float(np.corrcoef(d30u[:L], d30p[:L])[0, 1]) if L > 10 else 0.0
            log(f"\n  [{rname}] box={eu['box_px']} | matched-30Hz motion-energy corr r = {corr_all:.4f}")
            for iv_name, _, _ in intervals:
                vu = eu["intervals"].get(iv_name, {})
                vp = ep["intervals"].get(iv_name, {})
                if vu and vp:
                    rat = vu["mean_diff"] / vp["mean_diff"] if vp["mean_diff"] > 1e-4 else float("nan")
                    log(f"    {iv_name:<25s}: U={vu['mean_diff']:6.3f} (p90={vu['p90_diff']:6.3f})  P30={vp['mean_diff']:6.3f} (p90={vp['p90_diff']:6.3f})  ratio={rat:5.3f}x")

        # Build side-by-side contact sheet at t = 2.0, 6.0, 13.0, 15.5, 18.0 s
        sample_ts = [2.0, 6.0, 13.0, 15.5, 18.0]
        tw, th = 640, 360
        sheet = Image.new("RGB", (tw * 2 + 20, th * len(sample_ts) + 40), (20, 20, 20))
        dr = ImageDraw.Draw(sheet)
        dr.text((10, 10), f"LEFT: Unlocked ({all_m['p3_keys_video_unlocked_1440p'].get('avg_fps',0):.2f} fps)  |  RIGHT: -PresentPacer 30:3d ({all_m['p3_keys_video_pacer30_1440p'].get('avg_fps',0):.2f} fps)", fill=(255, 255, 100))
        for ri, ts_val in enumerate(sample_ts):
            iu = int(np.clip(np.searchsorted(tu[:nfu], ts_val), 0, nfu - 1))
            ip = int(np.clip(np.searchsorted(tp[:nfp], ts_val), 0, nfp - 1))
            im_u = Image.fromarray(fu_rgb[iu]).resize((tw, th), Image.BILINEAR)
            im_p = Image.fromarray(fp_rgb[ip]).resize((tw, th), Image.BILINEAR)
            y_off = 35 + ri * th
            sheet.paste(im_u, (5, y_off))
            sheet.paste(im_p, (tw + 15, y_off))
            dr.text((12, y_off + 6), f"t={tu[iu]:.2f}s (f#{iu})", fill=(255, 255, 0))
            dr.text((tw + 22, y_off + 6), f"t={tp[ip]:.2f}s (f#{ip})", fill=(255, 255, 0))
        sheet.save(OUT_DIR / "r59_f15_contact_sheet.png")
        log(f"\n  Saved contact sheet: {OUT_DIR / 'r59_f15_contact_sheet.png'}")
        log(f"  Saved cable overlay: {OUT_DIR / 'cable_roi_overlay.png'}")

        # Save JSON summary (without bulky arrays)
        for v in cable_results.values():
            for k in ("unlocked", "pacer30"):
                v[k].pop("t_u", None)
                v[k].pop("y_dt", None)
        (OUT_DIR / "r59_dynamic_metrics.json").write_text(
            json.dumps({"runs": all_m, "cable": cable_results, "roi": roi_summary}, indent=2, default=str),
            encoding="utf-8",
        )

    (OUT_DIR / "r59_dynamic_report.txt").write_text("\n".join(report_lines) + "\n", encoding="utf-8")
    print(f"\nWrote {OUT_DIR / 'r59_dynamic_report.txt'}")


if __name__ == "__main__":
    main()
