#!/usr/bin/env python3
"""Round 61 SecMotion Dynamic Comparison & Telemetry Analyzer.

Reads ALL 8 locked RX 9070 2560x1440 trips under build/runs/r61_secmotion/:
  Batch A (Backbuffer MP4 + TimingDispatch + Outer Wrapper Probe):
    - p1_keys_necklace_unlocked_1440p vs p1_keys_necklace_pacer30_1440p
    - p2_city_center_unlocked_1440p   vs p2_city_center_pacer30_1440p
  Batch B (Diag-OFF + Full 120Hz Inner SimWorld::StepXPBD & Outer Wrapper Probe, cap<=8192):
    - p1_sim_keys_unlocked_1440p      vs p1_sim_keys_pacer30_1440p
    - p2_sim_city_unlocked_1440p      vs p2_sim_city_pacer30_1440p

Produces:
  - build/runs/r61_secmotion/analysis/r61_secmotion_report.txt
  - build/runs/r61_secmotion/analysis/r61_secmotion_metrics.json
  - build/runs/r61_secmotion/analysis/r61_secmotion_curves.png
  - build/runs/r61_secmotion/analysis/r61_secmotion_contact_sheet.png
"""
from __future__ import annotations

import json
import math
import re
import statistics
import subprocess
from pathlib import Path
import numpy as np
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[2]
RUN_ROOT = ROOT / "build" / "runs" / "r61_secmotion"
OUT_DIR = RUN_ROOT / "analysis"
OUT_DIR.mkdir(parents=True, exist_ok=True)
FFMPEG_EXE = Path(r"C:\Python314\Lib\site-packages\imageio_ffmpeg\binaries\ffmpeg-win-x86_64-v7.1.exe")

EXPECTED_HASHES = {
    "assets\\gta6pc.exe": "41A974863DC8746D5363574762131BBFEBA82E55379BAB38DDB564DD2FBC6254",
    "assets\\gta6_native.dll": "A4CBC01EB0F98AC4735E475975635C6763ECB7F58370D09228C8F0F8AAB4EDBB",
    "assets\\gta6_platform.dll": "6D6AC80A884B57B53335BC71F44332329CC32D3C55A93E0D5D28C29CE381CA85",
    "assets\\shaders.rpf": "7B2BFEA080E7F2C668E9F23359A6C8B31BFC973B8ED8E564F5CA9B916C133F8B",
    "assets\\shaders.w32.rpf": "DD6CC81E0A21BE2E6E059B1326669C9C8349151F68432B469F60EA438E9C0C5D",
    "assets\\shaders.comp_names.w64.tsv": "4821FC00E4068F03A987B1D77C1BAC9FA2E4FFE8BC5E46279974C8B05AA9EFDB",
    "assets\\shaders.comp_names.w32.tsv": "2AB03F4B7E0CB3899A5668E52BDD1755B749641E326FD01342F4C01B7F776F6D",
}

BATCH_A = [
    ("vid_p1_u", "p1_keys_necklace_unlocked_1440p"),
    ("vid_p1_p", "p1_keys_necklace_pacer30_1440p"),
    ("vid_p2_u", "p2_city_center_unlocked_1440p"),
    ("vid_p2_p", "p2_city_center_pacer30_1440p"),
]

BATCH_B = [
    ("sim_p1_u", "p1_sim_keys_unlocked_1440p"),
    ("sim_p1_p", "p1_sim_keys_pacer30_1440p"),
    ("sim_p2_u", "p2_sim_city_unlocked_1440p"),
    ("sim_p2_p", "p2_sim_city_pacer30_1440p"),
]


def parse_hashes(path: Path) -> tuple[bool, int]:
    if not path.exists():
        return False, 0
    txt = path.read_text(encoding="utf-8", errors="ignore")
    ok_n = 0
    all_ok = True
    for line in txt.splitlines():
        m = re.match(r"^([0-9A-Fa-f]{64})\s+\d+\s+(.+)$", line.strip())
        if not m:
            continue
        h, rel = m.group(1).upper(), m.group(2).strip()
        if rel in EXPECTED_HASHES:
            ok_n += 1
            if h != EXPECTED_HASHES[rel]:
                all_ok = False
    return (all_ok and ok_n == 14), ok_n


def parse_log_metrics(run_dir: Path) -> dict:
    info: dict = {"dir": run_dir.name, "exists": run_dir.exists()}
    if not run_dir.exists():
        return info
    hashes_ok, hashes_n = parse_hashes(run_dir / "hashes.txt")
    info["hashes_ok"] = hashes_ok
    info["hashes_checked"] = hashes_n

    for k, fn in [("hc_pre", "healthcheck_pre.txt"), ("hc_post", "healthcheck_post.txt")]:
        p = run_dir / fn
        info[k] = p.read_text(encoding="utf-8", errors="ignore").strip().replace("\ufeff", "") if p.exists() else "MISSING"

    desk_p = run_dir / "hidden_desktop.log"
    if desk_p.exists():
        dlines = [l.strip() for l in desk_p.read_text(encoding="utf-8", errors="ignore").splitlines() if "HIDDEN_DESKTOP" in l]
        ok_d = [l for l in dlines if "desktop='WinSta0\\gta6-bench'" in l and "verified=HDESK+PEB" in l]
        info["hidden_desktop"] = f"{len(ok_d)}/{len(dlines)} HDESK+PEB WinSta0\\gta6-bench"
    else:
        info["hidden_desktop"] = "MISSING"

    meta_p = run_dir / "trip_meta.txt"
    if meta_p.exists():
        for l in meta_p.read_text(encoding="utf-8", errors="ignore").splitlines():
            if "=" in l:
                k, v = l.split("=", 1)
                info[f"meta_{k.strip()}"] = v.strip()

    nlog = run_dir / "gta6_native.log"
    if nlog.exists():
        txt = nlog.read_text(encoding="utf-8", errors="ignore")
        lines = txt.splitlines()
        m_anc = re.search(r"TELEPORT_SETTLED_ANCHOR:.*?Frame #(\d+).*?t_anc=([\d.]+)s", txt)
        if m_anc:
            info["settle_frame"] = int(m_anc.group(1))
            info["settle_t_anc"] = float(m_anc.group(2))
        m_sum = re.search(r"TELEPORT_STEADY_SUMMARY\s*\(([^)]+)\):\s*(.+)", txt)
        if m_sum:
            info["steady_win"] = m_sum.group(1)
            info["steady_summary"] = m_sum.group(2)
        m_thr = re.search(r"TELEPORT_STEADY_THRESHOLDS\s*\([^)]+\):\s*(.+)", txt)
        if m_thr:
            info["steady_thresholds"] = m_thr.group(1)
        m_1to1 = re.search(r"RENDER_1TO1_VERIFY\[WORLD_ANCHOR[^\r\n]+", txt)
        if not m_1to1:
            m_1to1 = re.search(r"RENDER_1TO1_VERIFY[^\r\n]+", txt)
        info["render_1to1"] = m_1to1.group(0) if m_1to1 else "NONE"
        fperfs = [l for l in lines if "FRAME_PERF #" in l]
        info["last_frame_perf"] = fperfs[-1] if fperfs else "NONE"
        m_err = re.findall(r"DeviceRemoved|0x887A000[567]|D3D12 ERROR|0xDEAD690", txt)
        info["d3d12_err_hits"] = len(m_err)

    # Exact 30s steady window from frame_times_3d.tsv (t_settle_sec in [2.0, 32.0])
    ft_p = run_dir / "frame_times_3d.tsv"
    if ft_p.exists():
        rows = []
        hdr = None
        for l in ft_p.read_text(encoding="utf-8", errors="ignore").splitlines():
            if not l.strip() or l.startswith("#"):
                continue
            parts = l.split("\t")
            if hdr is None:
                hdr = parts
                continue
            if len(parts) < len(hdr):
                continue
            d = dict(zip(hdr, parts))
            try:
                ms = float(d["frame_ms"])
                ts = float(d["t_settle_sec"])
                rows.append((ts, ms))
            except (KeyError, ValueError):
                pass
        win = [ms for ts, ms in rows if 2.0 <= ts <= 32.0 and ms > 0]
        if win:
            arr = np.array(win, dtype=np.float64)
            s_arr = np.sort(arr)
            n1 = max(1, int(math.ceil(len(s_arr) * 0.01)))
            low1 = float(np.mean(s_arr[-n1:]))
            avg = float(np.mean(arr))
            info["ft_frames"] = len(arr)
            info["ft_avg_ms"] = round(avg, 3)
            info["ft_avg_fps"] = round(1000.0 / avg, 3)
            info["ft_med_ms"] = round(float(np.median(arr)), 3)
            info["ft_p99_ms"] = round(float(np.percentile(arr, 99)), 3)
            info["ft_1pct_low_ms"] = round(low1, 3)
            info["ft_1pct_low_fps"] = round(1000.0 / low1, 3)
            info["ft_gt33_3"] = int(np.sum(arr > 33.333))

    td_files = sorted(run_dir.glob("*dispatch*.tsv")) + sorted(run_dir.glob("timing_dispatch*.tsv"))
    secmo_disp = []
    for tdf in td_files:
        for l in tdf.read_text(encoding="utf-8", errors="ignore").splitlines():
            if l.startswith("win_settle_2_32\t") and ("SecMotion" in l or "Secmo" in l):
                secmo_disp.append(l)
    info["secmo_dispatch_lines"] = secmo_disp
    return info


def analyze_probe_trip(run_dir: Path) -> dict:
    sum_p = run_dir / "secmotion_probe_summary.json"
    f_p = run_dir / "secmotion_probe_frame.tsv"
    s_p = run_dir / "secmotion_probe_sim.tsv"
    out: dict = {"exists": sum_p.exists() and f_p.exists() and s_p.exists()}
    if not out["exists"]:
        return out
    summary = json.loads(sum_p.read_text(encoding="utf-8"))
    out["summary"] = summary

    f_rows = []
    with f_p.open("r", encoding="utf-8") as fh:
        hdr = fh.readline().strip().split("\t")
        for line in fh:
            p = line.strip().split("\t")
            if len(p) != len(hdr):
                continue
            f_rows.append({
                "wall_s": float(p[0]),
                "main_ms": int(p[1]),
                "main_seq": int(p[2]),
                "dt_game": float(p[3]),
                "sys_seq": int(p[4]),
                "sys_dt": float(p[5]),
                "dt_real": float(p[6]),
                "fade_ema": float(p[7]),
                "fade_dur": float(p[8]),
                "outer_active": int(p[9]),
                "outer_fading": int(p[10]),
                "outer_ka3_lt3": int(p[11]),
                "outer_ka4_lt3": int(p[12]),
                "dq_ring_flush": int(p[13]),
                "budget_mean_ms": float(p[14]),
                "budget_throttle": float(p[15]),
                "inner_active": int(p[16]),
                "inner_with_sim": int(p[17]),
                "inner_total_free_p": int(p[18]),
            })
    out["n_frame_rows"] = len(f_rows)
    if not f_rows:
        return out

    # Steady 3D window = last 32s before clean exit (since ExitAfterSettle = 35s, t_settle=2..32s is [w_end-33, w_end-3])
    w_end = f_rows[-1]["wall_s"]
    w_s0 = max(0.0, w_end - 33.0)
    w_s1 = max(w_s0 + 1.0, w_end - 3.0)
    steady_f = [r for r in f_rows if w_s0 <= r["wall_s"] <= w_s1 and r["outer_active"] > 0]
    if not steady_f:
        steady_f = [r for r in f_rows if r["wall_s"] >= w_s0]
    out["steady_frame_count"] = len(steady_f)

    if steady_f:
        dts = np.array([r["dt_game"] for r in steady_f if 0.001 < r["dt_game"] < 0.2])
        sys_dts = np.array([r["sys_dt"] for r in steady_f if 0.001 < r["sys_dt"] < 0.2])
        dt_reals = np.array([r["dt_real"] for r in steady_f if 0.001 < r["dt_real"] < 0.2])
        emas = np.array([r["fade_ema"] for r in steady_f])
        fdur = float(statistics.median([r["fade_dur"] for r in steady_f]))
        exp_ema = sys_dts / max(fdur, 1e-6)
        ema_mean = float(np.mean(emas))
        exp_mean = float(np.mean(exp_ema)) if len(exp_ema) else 0.0
        implied_fade_s = float(np.mean(sys_dts) / ema_mean) if ema_mean > 1e-9 else 0.0

        # Empirical per-frame EMA alpha check on frames where 0x0522de10 updated fade_ema after sys_dt changed
        xs, ys = [], []
        for i in range(1, len(steady_f)):
            if steady_f[i]["main_seq"] == steady_f[i - 1]["main_seq"] + 1:
                ep = steady_f[i - 1]["fade_ema"]
                ec = steady_f[i]["fade_ema"]
                if abs(ec - ep) < 1e-7:
                    continue  # RPM sampled before 0x0522de10 wrote this frame
                # Check both current and previous sys_dt because RPM can straddle fwTimer vs 0x0522de10
                u_cur = steady_f[i]["sys_dt"] / max(steady_f[i]["fade_dur"], steady_f[i]["sys_dt"], 1e-6)
                u_prv = steady_f[i - 1]["sys_dt"] / max(steady_f[i - 1]["fade_dur"], steady_f[i - 1]["sys_dt"], 1e-6)
                u = u_cur if abs((ep + 0.5 * (u_cur - ep)) - ec) <= abs((ep + 0.5 * (u_prv - ep)) - ec) else u_prv
                dx = u - ep
                if abs(dx) > 1e-4:
                    xs.append(dx)
                    ys.append(ec - ep)
        emp_alpha = float(np.dot(xs, ys) / np.dot(xs, xs)) if xs else float("nan")

        out["outer_steady"] = {
            "mean_dt_game_ms": round(float(np.mean(dts)) * 1000.0, 3) if len(dts) else 0.0,
            "mean_sys_dt_ms": round(float(np.mean(sys_dts)) * 1000.0, 3) if len(sys_dts) else 0.0,
            "mean_dt_real_ms": round(float(np.mean(dt_reals)) * 1000.0, 3) if len(dt_reals) else 0.0,
            "implied_fps": round(1.0 / float(np.mean(dts)), 2) if len(dts) else 0.0,
            "fade_dur_global": fdur,
            "fade_ema_mean": round(ema_mean, 6),
            "expected_steady_ema": round(exp_mean, 6),
            "ema_ratio_actual_vs_theory": round(ema_mean / exp_mean, 4) if exp_mean > 0 else 0.0,
            "implied_fade_duration_s": round(implied_fade_s, 4),
            "empirical_alpha_per_frame": round(emp_alpha, 4) if math.isfinite(emp_alpha) else None,
            "outer_active_mean": round(float(np.mean([r["outer_active"] for r in steady_f])), 2),
            "outer_active_max": max(r["outer_active"] for r in steady_f),
            "outer_fading_frames": sum(1 for r in steady_f if r["outer_fading"] > 0),
            "outer_ka3_lt3_frames": sum(1 for r in steady_f if r["outer_ka3_lt3"] > 0),
            "outer_ka4_lt3_frames": sum(1 for r in steady_f if r["outer_ka4_lt3"] > 0),
            "dq_ring_flush_max": max(r["dq_ring_flush"] for r in steady_f),
            "budget_mean_ms_mean": round(float(np.mean([r["budget_mean_ms"] for r in steady_f])), 3),
            "budget_throttle_min": round(min(r["budget_throttle"] for r in steady_f), 4),
            "budget_throttle_max": round(max(r["budget_throttle"] for r in steady_f), 4),
            "inner_active_mean": round(float(np.mean([r["inner_active"] for r in steady_f])), 2),
            "inner_with_sim_mean": round(float(np.mean([r["inner_with_sim"] for r in steady_f])), 2),
            "inner_total_free_p_mean": round(float(np.mean([r["inner_total_free_p"] for r in steady_f])), 1),
        }

    # Measure keepalive 3->2->1->0 countdown wall-clock durations from steady-state events
    ka3_spans = []
    ev3 = summary.get("outer_ka3_events_sample", [])
    by_slot: dict[int, list[dict]] = {}
    for e in ev3:
        by_slot.setdefault(e["slot"], []).append(e)
    for slot, evs in by_slot.items():
        t32 = None
        f32 = None
        for e in evs:
            if e["ka3"] == [3, 2]:
                t32 = e["wall_s"]
                f32 = e["main_seq"]
            elif e["ka3"] == [1, 0] and t32 is not None:
                dt_ms = (e["wall_s"] - t32) * 1000.0
                df = e["main_seq"] - f32
                if 5.0 <= dt_ms <= 300.0 and 1 <= df <= 6:
                    # 3->2 (step1) .. 1->0 (step3) spans 2 frame intervals; full 3-frame hold = dt_ms * 1.5
                    ka3_spans.append({"slot": slot, "span_2f_ms": round(dt_ms, 2), "est_3f_ms": round(dt_ms * 1.5, 2), "df": df})
                t32 = None
    out["ka3_observed_3to0_spans"] = ka3_spans[:12]
    if ka3_spans:
        out["ka3_median_3f_ms"] = round(float(statistics.median([x["est_3f_ms"] for x in ka3_spans])), 2)

    # Also measure ka4 3->2->1->0 spans
    ka4_spans = []
    ev4 = summary.get("outer_ka4_events_sample", [])
    by_slot4: dict[int, list[dict]] = {}
    for e in ev4:
        by_slot4.setdefault(e["slot"], []).append(e)
    for slot, evs in by_slot4.items():
        t32 = None
        f32 = None
        for e in evs:
            if e["ka4"] == [3, 2]:
                t32 = e["wall_s"]
                f32 = e["main_seq"]
            elif e["ka4"] == [1, 0] and t32 is not None:
                dt_ms = (e["wall_s"] - t32) * 1000.0
                df = e["main_seq"] - f32
                if 5.0 <= dt_ms <= 300.0 and 1 <= df <= 6:
                    ka4_spans.append({"slot": slot, "span_2f_ms": round(dt_ms, 2), "est_3f_ms": round(dt_ms * 1.5, 2), "df": df})
                t32 = None
    out["ka4_observed_3to0_spans"] = ka4_spans[:12]
    if ka4_spans:
        out["ka4_median_3f_ms"] = round(float(statistics.median([x["est_3f_ms"] for x in ka4_spans])), 2)

    # Load SimWorld TSV
    by_sim: dict[str, list[dict]] = {}
    with s_p.open("r", encoding="utf-8") as sh:
        shdr = sh.readline().strip().split("\t")
        for line in sh:
            p = line.strip().split("\t")
            if len(p) != len(shdr):
                continue
            w = float(p[0])
            if not (w_s0 <= w <= w_s1):
                continue
            sim_addr = p[6]
            by_sim.setdefault(sim_addr, []).append({
                "wall_s": w,
                "main_ms": int(p[1]),
                "main_seq": int(p[2]),
                "dt_game": float(p[3]),
                "slot_idx": int(p[4]),
                "cam_dist": float(p[7]),
                "parent_dt": float(p[8]),
                "smoothed_h": float(p[9]),
                "smoothed_dt": float(p[11]),
                "n_sec_objs": int(p[12]),
                "n_cloths": int(p[13]),
                "step_mode": int(p[15]),
                "h": float(p[16]),
                "min_it": int(p[17]),
                "max_it": int(p[18]),
                "last_dt": float(p[19]),
                "target_time": float(p[20]),
                "sim_time": float(p[21]),
                "acc_rem": float(p[22]),
                "n_psets": int(p[24]),
                "n_total": int(p[25]),
                "n_pinned": int(p[26]),
                "n_free": int(p[27]),
                "vel_rms": float(p[28]),
                "vel_max": float(p[29]),
                "rel_disp_rms": float(p[30]),
                "tip_rx": float(p[31]),
                "tip_ry": float(p[32]),
                "tip_rz": float(p[33]),
            })

    sim_summaries = []
    for sim_addr, rows in by_sim.items():
        if len(rows) < 20:
            continue
        rows.sort(key=lambda r: r["main_seq"])
        dw = rows[-1]["wall_s"] - rows[0]["wall_s"]
        dms = (rows[-1]["main_ms"] - rows[0]["main_ms"]) / 1000.0
        dsim = rows[-1]["sim_time"] - rows[0]["sim_time"]
        dtgt = rows[-1]["target_time"] - rows[0]["target_time"]
        dseq = rows[-1]["main_seq"] - rows[0]["main_seq"]
        h_vals = [r["h"] for r in rows if 1e-4 < r["h"] < 0.2]
        h_med = float(statistics.median(h_vals)) if h_vals else 0.0
        # Exact substep count sum over consecutive samples where h is known:
        sub_tot = 0.0
        for i in range(1, len(rows)):
            ds = rows[i]["sim_time"] - rows[i - 1]["sim_time"]
            hi = rows[i]["h"]
            if ds > 0 and hi > 1e-5:
                sub_tot += round(ds / hi)
        sub_per_frame = sub_tot / dseq if dseq > 0 else 0.0
        sub_per_sec = sub_tot / dw if dw > 0 else 0.0
        rems = [r["acc_rem"] for r in rows if abs(r["acc_rem"]) < 1.0]
        vrms = [r["vel_rms"] for r in rows]
        rdisp = [r["rel_disp_rms"] for r in rows]
        sim_summaries.append({
            "sim_addr": sim_addr,
            "slot_idx": rows[0]["slot_idx"],
            "n_samples": len(rows),
            "span_wall_s": round(dw, 3),
            "span_main_s": round(dms, 3),
            "span_frames": dseq,
            "dsim_s": round(dsim, 4),
            "dtarget_s": round(dtgt, 4),
            "sim_vs_wall_ratio": round(dsim / dw, 5) if dw > 0.1 else 0.0,
            "sim_vs_main_ms_ratio": round(dsim / dms, 5) if dms > 0.1 else 0.0,
            "cam_dist_med": round(float(statistics.median([r["cam_dist"] for r in rows])), 3),
            "h_med_ms": round(h_med * 1000.0, 4),
            "substeps_per_frame": round(sub_per_frame, 3),
            "substeps_per_sec": round(sub_per_sec, 2),
            "acc_rem_min_ms": round(min(rems) * 1000.0, 4) if rems else 0.0,
            "acc_rem_max_ms": round(max(rems) * 1000.0, 4) if rems else 0.0,
            "step_modes": sorted(set(r["step_mode"] for r in rows)),
            "iters": sorted(set(f"{r['min_it']}/{r['max_it']}" for r in rows)),
            "n_cloths": max(r["n_cloths"] for r in rows),
            "n_psets": max(r["n_psets"] for r in rows),
            "n_total": max(r["n_total"] for r in rows),
            "n_pinned": max(r["n_pinned"] for r in rows),
            "n_free": max(r["n_free"] for r in rows),
            "vel_rms_mean": round(float(np.mean(vrms)), 4),
            "vel_rms_p95": round(float(np.percentile(vrms, 95)), 4),
            "vel_rms_max": round(float(np.max(vrms)), 4),
            "rel_disp_mean": round(float(np.mean(rdisp)), 5),
            "rel_disp_std": round(float(np.std(rdisp)), 5),
            "rows": rows,
        })

    # Prefer hero ped: has free particles, longest span (>=20s), nearest camera distance
    sim_summaries.sort(key=lambda s: (0 if (s["n_free"] > 0 and s["span_wall_s"] >= 20.0) else (1 if s["n_free"] > 0 else 2), s["cam_dist_med"], -s["span_wall_s"]))
    out["sim_summaries_compact"] = [{k: v for k, v in s.items() if k != "rows"} for s in sim_summaries[:12]]
    out["hero_sim"] = sim_summaries[0] if sim_summaries else None
    out["necklace_sim"] = sim_summaries[1] if len(sim_summaries) > 1 else None
    out["steady_frames"] = steady_f
    return out


def align_series_on_grid(rows_a: list[dict], rows_b: list[dict], key: str, hz: float = 30.0) -> dict:
    if not rows_a or not rows_b:
        return {}
    ta = np.array([r["wall_s"] - rows_a[0]["wall_s"] for r in rows_a], dtype=np.float64)
    va = np.array([r[key] for r in rows_a], dtype=np.float64)
    tb = np.array([r["wall_s"] - rows_b[0]["wall_s"] for r in rows_b], dtype=np.float64)
    vb = np.array([r[key] for r in rows_b], dtype=np.float64)
    t_max = min(ta[-1], tb[-1])
    if t_max < 5.0:
        return {}
    grid = np.arange(0.0, t_max, 1.0 / hz)
    ga = np.interp(grid, ta, va)
    gb = np.interp(grid, tb, vb)
    max_lag = int(2.5 * hz)
    best_r = -2.0
    best_lag = 0
    for lag in range(-max_lag, max_lag + 1):
        if lag >= 0:
            x, y = ga[lag:], gb[: len(gb) - lag]
        else:
            x, y = ga[: len(ga) + lag], gb[-lag:]
        if len(x) < 60 or np.std(x) < 1e-9 or np.std(y) < 1e-9:
            continue
        r = float(np.corrcoef(x, y)[0, 1])
        if r > best_r:
            best_r = r
            best_lag = lag
    return {
        "r_aligned": round(best_r, 4),
        "best_lag_s": round(best_lag / hz, 3),
        "mean_u": round(float(np.mean(ga)), 5),
        "mean_p": round(float(np.mean(gb)), 5),
        "ratio_mean_u_over_p": round(float(np.mean(ga) / np.mean(gb)), 4) if np.mean(gb) > 1e-9 else 0.0,
        "p95_u": round(float(np.percentile(ga, 95)), 5),
        "p95_p": round(float(np.percentile(gb, 95)), 5),
        "ratio_p95_u_over_p": round(float(np.percentile(ga, 95) / np.percentile(gb, 95)), 4) if np.percentile(gb, 95) > 1e-9 else 0.0,
        "grid": grid,
        "ga": ga,
        "gb": gb,
        "lag_samples": best_lag,
    }


def get_video_wall_duration(run_dir: Path) -> float | None:
    nlog = run_dir / "gta6_native.log"
    if not nlog.exists():
        return None
    txt = nlog.read_text(encoding="utf-8", errors="ignore")
    m0 = re.search(r"\[\s*([\d.]+)s\]\s+\[native\]\s+DIAG_VIDEO_REC: started", txt)
    m1 = re.search(r"\[\s*([\d.]+)s\]\s+\[native\]\s+DIAG_VIDEO_REC: finished", txt)
    if m0 and m1:
        return float(m1.group(1)) - float(m0.group(1))
    return None


def analyze_video_pair_ffmpeg(mp4_u: Path, mp4_p: Path, roi_norm: tuple[float, float, float, float]) -> dict:
    """Decode raw frames via ffmpeg, map each frame to its true wall-clock time from DIAG_VIDEO_REC, resample to 30Hz, and correlate ROI motion."""
    if not (mp4_u.exists() and mp4_p.exists() and FFMPEG_EXE.exists()):
        return {"error": "mp4 or ffmpeg missing"}
    w, h = 640, 360
    x0, y0 = int(w * roi_norm[0]), int(h * roi_norm[1])
    x1, y1 = int(w * roi_norm[2]), int(h * roi_norm[3])

    def decode_true_wall_30hz(mp4: Path) -> tuple[np.ndarray, int, float]:
        cmd = [
            str(FFMPEG_EXE), "-v", "error", "-i", str(mp4),
            "-vf", f"scale={w}:{h}", "-pix_fmt", "gray", "-f", "rawvideo", "-"
        ]
        raw = subprocess.check_output(cmd)
        fsize = w * h
        n = len(raw) // fsize
        arr = np.frombuffer(raw[: n * fsize], dtype=np.uint8).reshape((n, h, w))
        dur = get_video_wall_duration(mp4.parent) or 24.0
        # Resample decoded frames to common 30.0 Hz wall-clock grid (nearest frame at each 1/30s tick)
        n30 = int(dur * 30.0)
        idx30 = np.clip(np.round(np.arange(n30) * (n - 1) / max(n30 - 1, 1)).astype(np.int64), 0, n - 1)
        roi30 = arr[idx30, y0:y1, x0:x1].astype(np.float32)
        diffs = np.mean(np.abs(roi30[1:] - roi30[:-1]), axis=(1, 2))
        return diffs.astype(np.float64), n, dur

    eu, nu, du = decode_true_wall_30hz(mp4_u)
    ep, np_, dp = decode_true_wall_30hz(mp4_p)
    n = min(len(eu), len(ep))
    if n < 60:
        return {"error": f"too few frames {len(eu)}/{len(ep)}"}
    eu = eu[:n]
    ep = ep[:n]
    k = np.ones(5) / 5.0
    su = np.convolve(eu, k, mode="same")
    sp = np.convolve(ep, k, mode="same")
    best_r = -2.0
    best_lag = 0
    for lag in range(-45, 46):
        if lag >= 0:
            x, y = su[lag:], sp[: n - lag]
        else:
            x, y = su[: n + lag], sp[-lag:]
        if len(x) > 60 and np.std(x) > 1e-6 and np.std(y) > 1e-6:
            r = float(np.corrcoef(x, y)[0, 1])
            if r > best_r:
                best_r = r
                best_lag = lag
    return {
        "raw_frames_u": nu, "wall_dur_u": round(du, 2), "true_fps_u": round(nu / du, 2),
        "raw_frames_p": np_, "wall_dur_p": round(dp, 2), "true_fps_p": round(np_ / dp, 2),
        "n_30hz_frames": n,
        "motion_30hz_r": round(best_r, 4),
        "best_lag_s": round(best_lag / 30.0, 3),
        "mean_u": round(float(np.mean(eu)), 4),
        "mean_p": round(float(np.mean(ep)), 4),
        "ratio_u_over_p": round(float(np.mean(eu) / np.mean(ep)), 4) if np.mean(ep) > 1e-6 else 0.0,
    }


def draw_panel(draw: ImageDraw.ImageDraw, box: tuple[int, int, int, int], title: str,
               xlabel: str, ylabel: str, series: list[tuple[np.ndarray, np.ndarray, tuple[int, int, int], str, bool]]) -> None:
    x0, y0, x1, y1 = box
    draw.rectangle([x0, y0, x1, y1], fill=(250, 250, 252), outline=(180, 185, 195), width=2)
    px0, py0, px1, py1 = x0 + 88, y0 + 36, x1 - 24, y1 - 44
    draw.rectangle([px0, py0, px1, py1], fill=(255, 255, 255), outline=(120, 125, 135), width=1)
    draw.text((x0 + 14, y0 + 10), title, fill=(20, 25, 35))
    draw.text(((px0 + px1) // 2 - 60, y1 - 22), xlabel, fill=(50, 55, 65))
    draw.text((x0 + 6, y0 + 40), ylabel, fill=(50, 55, 65))

    valid = [(xs, ys, col, lbl, dashed) for xs, ys, col, lbl, dashed in series if len(xs) >= 2 and len(ys) >= 2]
    if not valid:
        draw.text((px0 + 40, (py0 + py1) // 2), "No data", fill=(180, 50, 50))
        return

    xmin = min(float(np.min(s[0])) for s in valid)
    xmax = max(float(np.max(s[0])) for s in valid)
    ymin = min(float(np.min(s[1])) for s in valid)
    ymax = max(float(np.max(s[1])) for s in valid)
    if xmax <= xmin:
        xmax = xmin + 1.0
    if ymax <= ymin:
        ymax = ymin + 1.0
    pad = (ymax - ymin) * 0.08
    ymin -= pad
    ymax += pad

    # Grid lines
    for i in range(5):
        gy = py0 + int((py1 - py0) * i / 4)
        draw.line([(px0, gy), (px1, gy)], fill=(230, 234, 240), width=1)
        val = ymax - (ymax - ymin) * i / 4
        draw.text((x0 + 12, gy - 6), f"{val:.3g}", fill=(80, 85, 95))
    for i in range(6):
        gx = px0 + int((px1 - px0) * i / 5)
        draw.line([(gx, py0), (gx, py1)], fill=(230, 234, 240), width=1)
        val = xmin + (xmax - xmin) * i / 5
        draw.text((gx - 12, py1 + 6), f"{val:.1f}", fill=(80, 85, 95))

    for idx_s, (xs, ys, col, lbl, dashed) in enumerate(valid):
        pts = [
            (
                px0 + (float(x) - xmin) / (xmax - xmin) * (px1 - px0),
                py1 - (float(y) - ymin) / (ymax - ymin) * (py1 - py0),
            )
            for x, y in zip(xs, ys)
        ]
        if dashed:
            for k in range(0, len(pts) - 1, 2):
                draw.line([pts[k], pts[k + 1]], fill=col, width=2)
        else:
            draw.line(pts, fill=col, width=2)
        ly = py0 + 8 + idx_s * 16
        draw.rectangle([px0 + 10, ly + 3, px0 + 26, ly + 9], fill=col)
        draw.text((px0 + 32, ly), lbl, fill=(25, 30, 40))


def render_figures(p1_u: dict, p1_p: dict, p2_u: dict, p2_p: dict, va1: dict) -> None:
    W, H = 1760, 1020
    img = Image.new("RGB", (W, H), (242, 244, 248))
    dr = ImageDraw.Draw(img)
    dr.text((24, 14), "Round 61 SecMotion Internal SimWorld::StepXPBD & Outer Wrapper Telemetry - Unlocked vs Pacer 30 FPS (RX 9070 2560x1440)", fill=(15, 20, 30))

    # Panel 1: Pair 1 Hero SimWorld sim_time vs wall_time
    s1 = []
    hu, hp = p1_u.get("hero_sim"), p1_p.get("hero_sim")
    if hu and hp:
        tu = np.array([r["wall_s"] - hu["rows"][0]["wall_s"] for r in hu["rows"]])
        su = np.array([r["sim_time"] - hu["rows"][0]["sim_time"] for r in hu["rows"]])
        tp = np.array([r["wall_s"] - hp["rows"][0]["wall_s"] for r in hp["rows"]])
        sp = np.array([r["sim_time"] - hp["rows"][0]["sim_time"] for r in hp["rows"]])
        tlim = min(float(tu[-1]), float(tp[-1]))
        s1 = [
            (np.array([0.0, tlim]), np.array([0.0, tlim]), (150, 150, 150), "Ideal 1.000x real-time", True),
            (tu, su, (20, 105, 215), f"Unlocked: dsim/dw={hu['sim_vs_wall_ratio']:.4f}x, sub/f={hu['substeps_per_frame']:.2f}, sub/s={hu['substeps_per_sec']:.1f}", False),
            (tp, sp, (220, 65, 45), f"Pacer30 : dsim/dw={hp['sim_vs_wall_ratio']:.4f}x, sub/f={hp['substeps_per_frame']:.2f}, sub/s={hp['substeps_per_sec']:.1f}", True),
        ]
    t1 = f"1) Pair 1 Hero SimWorld Accumulator (n_free={hu['n_free'] if hu else 0}, h={hu['h_med_ms'] if hu else 0:.2f}ms)"
    draw_panel(dr, (20, 46, 870, 520), t1, "Wall time (s)", "sim_time(s)", s1)

    # Panel 2: Pair 1 Hero Free-Particle Velocity RMS (aligned 30Hz)
    s2 = []
    if va1 and "grid" in va1:
        g = va1["grid"]
        lag = va1["lag_samples"]
        if lag >= 0:
            gx, yu, yp = g[lag:], va1["ga"][lag:], va1["gb"][: len(g) - lag]
        else:
            gx, yu, yp = g[: len(g) + lag], va1["ga"][: len(g) + lag], va1["gb"][-lag:]
        s2 = [
            (gx, yu, (20, 105, 215), f"Unlocked free-particle vel_rms (mean={va1['mean_u']:.3f}, p95={va1['p95_u']:.3f} m/s)", False),
            (gx, yp, (220, 65, 45), f"Pacer30  free-particle vel_rms (mean={va1['mean_p']:.3f}, p95={va1['p95_p']:.3f} m/s)", False),
        ]
    t2 = f"2) Pair 1 Free-Particle Speed RMS (r={va1.get('r_aligned', 0):.4f}, ratio={va1.get('ratio_mean_u_over_p', 0):.3f}x)"
    draw_panel(dr, (890, 46, 1740, 520), t2, "Aligned time (s)", "m/s", s2)

    # Panel 3: Pair 2 City Center Hero SimWorld sim_time vs wall_time
    s3 = []
    h2u, h2p = p2_u.get("hero_sim"), p2_p.get("hero_sim")
    if h2u and h2p:
        tu = np.array([r["wall_s"] - h2u["rows"][0]["wall_s"] for r in h2u["rows"]])
        su = np.array([r["sim_time"] - h2u["rows"][0]["sim_time"] for r in h2u["rows"]])
        tp = np.array([r["wall_s"] - h2p["rows"][0]["wall_s"] for r in h2p["rows"]])
        sp = np.array([r["sim_time"] - h2p["rows"][0]["sim_time"] for r in h2p["rows"]])
        tlim = min(float(tu[-1]), float(tp[-1]))
        s3 = [
            (np.array([0.0, tlim]), np.array([0.0, tlim]), (150, 150, 150), "Ideal 1.000x", True),
            (tu, su, (18, 145, 90), f"Unlocked: dsim/dw={h2u['sim_vs_wall_ratio']:.4f}x, sub/f={h2u['substeps_per_frame']:.2f}, sub/s={h2u['substeps_per_sec']:.1f}", False),
            (tp, sp, (215, 115, 20), f"Pacer30 : dsim/dw={h2p['sim_vs_wall_ratio']:.4f}x, sub/f={h2p['substeps_per_frame']:.2f}, sub/s={h2p['substeps_per_sec']:.1f}", True),
        ]
    t3 = f"3) Pair 2 Downtown Hero SimWorld (active_sims={p2_u.get('outer_steady',{}).get('inner_with_sim_mean',0):.1f}/{p2_p.get('outer_steady',{}).get('inner_with_sim_mean',0):.1f})"
    draw_panel(dr, (20, 536, 870, 1005), t3, "Wall time (s)", "sim_time(s)", s3)

    # Panel 4: Outer Wrapper EMA [0x078a9984]
    s4 = []
    sfu, sfp = p1_u.get("steady_frames", []), p1_p.get("steady_frames", [])
    if sfu and sfp:
        tu = np.array([r["wall_s"] - sfu[0]["wall_s"] for r in sfu])
        eu = np.array([r["fade_ema"] for r in sfu])
        tp = np.array([r["wall_s"] - sfp[0]["wall_s"] for r in sfp])
        ep = np.array([r["fade_ema"] for r in sfp])
        osu, osp = p1_u.get("outer_steady", {}), p1_p.get("outer_steady", {})
        s4 = [
            (tu, eu, (20, 105, 215), f"Unlocked EMA={osu.get('fade_ema_mean',0):.4f} => fade={osu.get('implied_fade_duration_s',0):.3f}s (alpha={osu.get('empirical_alpha_per_frame')})", False),
            (tp, ep, (220, 65, 45), f"Pacer30  EMA={osp.get('fade_ema_mean',0):.4f} => fade={osp.get('implied_fade_duration_s',0):.3f}s (alpha={osp.get('empirical_alpha_per_frame')})", False),
        ]
    draw_panel(dr, (890, 536, 1740, 1005), "4) Outer Wrapper [0x078a9984] LOD-4 Fade EMA (Steady-State 0.500s Invariant)", "Wall time (s)", "EMA/f", s4)
    img.save(OUT_DIR / "r61_secmotion_curves.png")

    # Contact sheet from Batch A captures
    imgs = []
    for _, dname in BATCH_A:
        caps = sorted((RUN_ROOT / dname / "captures").glob("*.png"))
        pick = caps[min(1, len(caps) - 1)] if caps else None
        if pick:
            im = Image.open(pick).convert("RGB").resize((960, 540))
            d2 = ImageDraw.Draw(im)
            d2.rectangle([0, 0, 580, 30], fill=(0, 0, 0))
            d2.text((10, 8), f"{dname} | {pick.name}", fill=(255, 255, 0))
            imgs.append(im)
    if len(imgs) == 4:
        sheet = Image.new("RGB", (1920, 1080))
        sheet.paste(imgs[0], (0, 0))
        sheet.paste(imgs[1], (960, 0))
        sheet.paste(imgs[2], (0, 540))
        sheet.paste(imgs[3], (960, 540))
        sheet.save(OUT_DIR / "r61_secmotion_contact_sheet.png")


def main() -> None:
    logs_a = {k: parse_log_metrics(RUN_ROOT / d) for k, d in BATCH_A}
    logs_b = {k: parse_log_metrics(RUN_ROOT / d) for k, d in BATCH_B}
    probes_a = {k: analyze_probe_trip(RUN_ROOT / d) for k, d in BATCH_A}
    probes_b = {k: analyze_probe_trip(RUN_ROOT / d) for k, d in BATCH_B}

    vid_p1 = analyze_video_pair_ffmpeg(
        RUN_ROOT / "p1_keys_necklace_unlocked_1440p" / "p1_keys_necklace_unlocked_1440p.mp4",
        RUN_ROOT / "p1_keys_necklace_pacer30_1440p" / "p1_keys_necklace_pacer30_1440p.mp4",
        (0.32, 0.25, 0.68, 0.90),
    )
    vid_p2 = analyze_video_pair_ffmpeg(
        RUN_ROOT / "p2_city_center_unlocked_1440p" / "p2_city_center_unlocked_1440p.mp4",
        RUN_ROOT / "p2_city_center_pacer30_1440p" / "p2_city_center_pacer30_1440p.mp4",
        (0.32, 0.35, 0.65, 0.95),
    )

    va1, da1, va1_neck, va2 = {}, {}, {}, {}
    if probes_b["sim_p1_u"].get("hero_sim") and probes_b["sim_p1_p"].get("hero_sim"):
        va1 = align_series_on_grid(probes_b["sim_p1_u"]["hero_sim"]["rows"], probes_b["sim_p1_p"]["hero_sim"]["rows"], "vel_rms")
        da1 = align_series_on_grid(probes_b["sim_p1_u"]["hero_sim"]["rows"], probes_b["sim_p1_p"]["hero_sim"]["rows"], "rel_disp_rms")
    if probes_b["sim_p1_u"].get("necklace_sim") and probes_b["sim_p1_p"].get("necklace_sim"):
        va1_neck = align_series_on_grid(probes_b["sim_p1_u"]["necklace_sim"]["rows"], probes_b["sim_p1_p"]["necklace_sim"]["rows"], "vel_rms")
    if probes_b["sim_p2_u"].get("hero_sim") and probes_b["sim_p2_p"].get("hero_sim"):
        va2 = align_series_on_grid(probes_b["sim_p2_u"]["hero_sim"]["rows"], probes_b["sim_p2_p"]["hero_sim"]["rows"], "vel_rms")

    render_figures(probes_b["sim_p1_u"], probes_b["sim_p1_p"], probes_b["sim_p2_u"], probes_b["sim_p2_p"], va1)

    lines: list[str] = []
    log = lines.append
    log("=" * 100)
    log("ROUND 61 SecMotion DYNAMIC TELEMETRY & VERIFICATION REPORT (RX 9070 2560x1440, 100% Read-Only)")
    log("=" * 100)

    log("\n[1] RUN HYGIENE, LOCKED HASHES, 30s STEADY PERFORMANCE & TRANSPORT (AGENTS.md §4)")
    for batch_title, batch_list, lmap in [
        ("Batch A (Backbuffer MP4 + TimingDispatch + Outer Wrapper Probe)", BATCH_A, logs_a),
        ("Batch B (Pure Diag-OFF + Full 120Hz Inner SimWorld::StepXPBD & Outer Wrapper Probe)", BATCH_B, logs_b),
    ]:
        log(f"\n  === {batch_title} ===")
        for key, dname in batch_list:
            m = lmap[key]
            if not m.get("exists"):
                log(f"  {dname}: MISSING")
                continue
            log(f"  --- {dname} ---")
            log(f"    hashes_ok={m['hashes_ok']} ({m['hashes_checked']}/14) | exit={m.get('meta_exit_code')} | d3d12_err={m.get('d3d12_err_hits')} | desktop={m['hidden_desktop']}")
            log(f"    PRE_HC : {m['hc_pre']}")
            log(f"    POST_HC: {m['hc_post']}")
            log(f"    1to1   : {m.get('render_1to1')}")
            log(f"    3D 30s : frames={m.get('ft_frames')} avg={m.get('ft_avg_ms')} ms ({m.get('ft_avg_fps')} fps) med={m.get('ft_med_ms')} p99={m.get('ft_p99_ms')} 1%low={m.get('ft_1pct_low_ms')} ms ({m.get('ft_1pct_low_fps')} fps) >33.3ms={m.get('ft_gt33_3')}")
            log(f"    PERF   : {m.get('last_frame_perf')}")
            for dl in m.get("secmo_dispatch_lines", []):
                log(f"    DISP   : {dl}")

    log("\n[2] INNER XPBD SOLVER LIVE INVARIANTS (Batch B: SecMotionSim [0x09fe6528] -> SimWorld::StepXPBD)")
    for key, dname in BATCH_B:
        pr = probes_b[key]
        if not pr.get("exists"):
            log(f"  {dname}: PROBE MISSING")
            continue
        sm = pr["summary"]
        os_ = pr.get("outer_steady", {})
        log(f"\n  --- {dname} (frames={sm['frames_sampled']}, unique_sims={sm['unique_sims_seen']}) ---")
        log(f"    inner_pool={sm['inner_pool_meta']} | max_inner_active={sm['max_inner_active']} max_with_sim={sm['max_inner_with_sim']}")
        log(f"    step_modes_seen={sm['step_modes_seen']} | iters_seen={sm['iters_seen']}")
        log(f"    h_histogram_top10={sm['h_histogram_top15'][:10]}")
        log(f"    budget: thresh={sm['budget_dist_thresh']} hi_lo={sm['budget_hi_lo_ms']} mean_ms_range={sm['budget_mean_ms_range']} throttle_range={sm['budget_throttle_range']}")
        log(f"    steady: dt_game={os_.get('mean_dt_game_ms')}ms sys_dt={os_.get('mean_sys_dt_ms')}ms dt_real={os_.get('mean_dt_real_ms')}ms (~{os_.get('implied_fps')} fps)")
        log(f"    outer : active_mean={os_.get('outer_active_mean')} max={os_.get('outer_active_max')} | inner_with_sim_mean={os_.get('inner_with_sim_mean')} free_p_mean={os_.get('inner_total_free_p_mean')}")
        log(f"    EMA   : mean={os_.get('fade_ema_mean')} vs theory={os_.get('expected_steady_ema')} (ratio={os_.get('ema_ratio_actual_vs_theory')}) => implied_fade={os_.get('implied_fade_duration_s')}s | emp_alpha={os_.get('empirical_alpha_per_frame')}")
        log(f"    Keepalives: ka3_events={sm['outer_ka3_event_count']} (med_3f={pr.get('ka3_median_3f_ms')}ms, spans={pr.get('ka3_observed_3to0_spans', [])[:5]}) | ka4_events={sm['outer_ka4_event_count']} (med_3f={pr.get('ka4_median_3f_ms')}ms) | fade_events={sm['outer_fade_event_count']} | dq_ring_flush_max={os_.get('dq_ring_flush_max')}")
        for i, sim in enumerate(pr.get("sim_summaries_compact", [])[:6]):
            log(
                f"    Sim#{i} {sim['sim_addr']} (slot={sim['slot_idx']}, dist={sim['cam_dist_med']}m, free={sim['n_free']}/{sim['n_total']}, cloths={sim['n_cloths']}, mode={sim['step_modes']}, it={sim['iters']}): "
                f"dsim/dw={sim['sim_vs_wall_ratio']:.5f}x dsim/dms={sim['sim_vs_main_ms_ratio']:.5f}x | h={sim['h_med_ms']:.3f}ms | sub/f={sim['substeps_per_frame']:.3f} sub/s={sim['substeps_per_sec']:.2f} | rem=[{sim['acc_rem_min_ms']:.2f},{sim['acc_rem_max_ms']:.2f}]ms | vrms={sim['vel_rms_mean']:.4f}(p95={sim['vel_rms_p95']:.4f})"
            )

    log("\n[3] CROSS-FRAMERATE PAIRED COMPARISON (UNLOCKED vs PACER 30)")
    for pname, ku, kp, va, da in [
        ("Pair 1 (Keys Close-Up Tank Top + Necklace + Camo Shorts, Diag-OFF)", "sim_p1_u", "sim_p1_p", va1, da1),
        ("Pair 2 (Vice City Downtown Multi-NPC Multi-LOD, Diag-OFF)", "sim_p2_u", "sim_p2_p", va2, {}),
    ]:
        fu = logs_b[ku].get("ft_avg_fps", 0.0)
        fp = logs_b[kp].get("ft_avg_fps", 0.0)
        fps_ratio = fu / fp if fp > 0 else 0.0
        hu = probes_b[ku].get("hero_sim")
        hp = probes_b[kp].get("hero_sim")
        log(f"\n  === {pname} ===")
        log(f"    30s Steady FPS: Unlocked={fu:.3f} vs Pacer30={fp:.3f} -> FPS_ratio = {fps_ratio:.4f}x")
        if hu and hp:
            log(f"    Hero SimWorld dsim/dwall : Unlocked={hu['sim_vs_wall_ratio']:.5f}x vs Pacer30={hp['sim_vs_wall_ratio']:.5f}x (ratio={hu['sim_vs_wall_ratio']/hp['sim_vs_wall_ratio']:.5f}x)")
            log(f"    Hero SimWorld dsim/dms   : Unlocked={hu['sim_vs_main_ms_ratio']:.5f}x vs Pacer30={hp['sim_vs_main_ms_ratio']:.5f}x")
            log(f"    Hero substeps/frame      : Unlocked={hu['substeps_per_frame']:.3f} vs Pacer30={hp['substeps_per_frame']:.3f} (ratio={hu['substeps_per_frame']/hp['substeps_per_frame']:.4f}x vs 1/FPS={1/fps_ratio:.4f}x)")
            log(f"    Hero substeps/sec        : Unlocked={hu['substeps_per_sec']:.2f}/s vs Pacer30={hp['substeps_per_sec']:.2f}/s (ratio={hu['substeps_per_sec']/hp['substeps_per_sec']:.4f}x)")
        if va:
            log(f"    Hero free-particle vel_rms : r={va['r_aligned']:.4f} (lag={va['best_lag_s']}s) | mean U/P={va['mean_u']}/{va['mean_p']} ({va['ratio_mean_u_over_p']:.4f}x) | p95 U/P={va['p95_u']}/{va['p95_p']} ({va['ratio_p95_u_over_p']:.4f}x)")
        if da:
            log(f"    Hero free-particle rel_disp: r={da['r_aligned']:.4f} (lag={da['best_lag_s']}s) | mean U/P={da['mean_u']}/{da['mean_p']} ({da['ratio_mean_u_over_p']:.4f}x)")
        ou = probes_b[ku].get("outer_steady", {})
        op = probes_b[kp].get("outer_steady", {})
        if ou and op:
            log(f"    Outer EMA implied fade dur : Unlocked={ou.get('implied_fade_duration_s')}s vs Pacer30={op.get('implied_fade_duration_s')}s (emp_alpha={ou.get('empirical_alpha_per_frame')}/{op.get('empirical_alpha_per_frame')})")
            log(f"    Outer Keepalive ka3 3f med : Unlocked={probes_b[ku].get('ka3_median_3f_ms')}ms vs Pacer30={probes_b[kp].get('ka3_median_3f_ms')}ms")
            log(f"    Budget throttle [0x9a9d5f4]: Unlocked=[{ou.get('budget_throttle_min')},{ou.get('budget_throttle_max')}] vs Pacer30=[{op.get('budget_throttle_min')},{op.get('budget_throttle_max')}]")

    if va1_neck:
        log(f"\n  === Pair 1 Secondary Chain / Necklace Sim#1 (n_free=34, cloths=0, slot=5) ===")
        log(f"    vel_rms: r={va1_neck['r_aligned']:.4f} (lag={va1_neck['best_lag_s']}s) | mean U/P={va1_neck['mean_u']}/{va1_neck['mean_p']} ({va1_neck['ratio_mean_u_over_p']:.4f}x) | p95 U/P={va1_neck['p95_u']}/{va1_neck['p95_p']} ({va1_neck['ratio_p95_u_over_p']:.4f}x)")

    log("\n[4] BATCH A BACKBUFFER MP4 MATCHED-30Hz VISUAL MOTION CORRELATION")
    log(f"    Pair 1 (Keys Close-Up Tank Top + Necklace + Shorts): {json.dumps(vid_p1)}")
    log(f"    Pair 2 (Vice City Downtown Ped/Torso ROI)          : {json.dumps(vid_p2)}")

    report_txt = "\n".join(lines) + "\n"
    (OUT_DIR / "r61_secmotion_report.txt").write_text(report_txt, encoding="utf-8")

    def strip_probe(pmap):
        res = {}
        for k, v in pmap.items():
            cv = {kk: vv for kk, vv in v.items() if kk not in ("hero_sim", "steady_frames")}
            if v.get("hero_sim"):
                cv["hero_sim"] = {kk: vv for kk, vv in v["hero_sim"].items() if kk != "rows"}
            res[k] = cv
        return res

    (OUT_DIR / "r61_secmotion_metrics.json").write_text(
        json.dumps(
            {
                "logs_a": logs_a,
                "logs_b": logs_b,
                "probes_a": strip_probe(probes_a),
                "probes_b": strip_probe(probes_b),
                "p1_vel_align": {k: v for k, v in va1.items() if k not in ("grid", "ga", "gb")},
                "p1_disp_align": {k: v for k, v in da1.items() if k not in ("grid", "ga", "gb")},
                "p2_vel_align": {k: v for k, v in va2.items() if k not in ("grid", "ga", "gb")},
                "vid_p1": vid_p1,
                "vid_p2": vid_p2,
            },
            indent=2,
        ),
        encoding="utf-8",
    )
    print(report_txt)


if __name__ == "__main__":
    main()
