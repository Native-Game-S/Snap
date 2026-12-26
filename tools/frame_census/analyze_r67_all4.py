#!/usr/bin/env python3
"""Round 67 Offline Analyzer for F-14, F-16, F-17 & F-18.

Pure read-only analysis of:
  - 7 locked R65 artifact hashes (current disk + every trip PRE==POST)
  - Per-trip compliance (HDESK+PEB, PRE/POST gpu_healthcheck, d3d12_errors=0, zero runtime transfers)
  - Filtered steady-state 3D frame metrics (frame_times_3d.tsv restricted to window [t_start, t_end])
  - F-14: 746/746 Ver-89 offline script audit + live native table + Pair 3 cutscene/thread parity
  - F-16: Pair 1 step-response & Pair 2/3 camera trajectory correlation + damped spring / powf tables
  - F-17: vfx_proj_decal_trail GPU dt & dispatches, PedDirt live curves & 2.0s-throttle math,
          VehicleGlass/bgGlass counts, weapon reticle explicit Euler 1-15*dt & implicit spring tables
  - F-18: Scaleform min(dt, 1/movieFPS) table & UI cycles, fwAnimDirector anim_smooth_ms vs 34.4828ms
"""
from __future__ import annotations

import hashlib
import json
import math
from pathlib import Path
import re
import statistics
import sys

REPO = Path(__file__).resolve().parents[2]
RUN_ROOT = REPO / r"build\runs\r67_f14_f16_f17_f18"
OUT_DIR = RUN_ROOT / "analysis"

EXPECTED_HASHES = {
    r"assets\gta6pc.exe": (120243712, "5D5E50138FCCBFE913693E6D6322FF3D3C742EA0A19B5FA76ADE5506127F6783"),
    r"assets\gta6_native.dll": (3927552, "A4CBC01EB0F98AC4735E475975635C6763ECB7F58370D09228C8F0F8AAB4EDBB"),
    r"assets\gta6_platform.dll": (1185280, "E81C94FD9B1F666B8A5F560EBA6808398C9474EA611339596853A3860B37D35F"),
    r"assets\shaders.rpf": (679144480, "0C28101A978BC8BFD38770A8142D86A213DFD7D711632E5164590D763DEC9D69"),
    r"assets\shaders.w32.rpf": (693824544, "6B598FD913037A506629EF2A339488A554687C055A5D9313EA1FEF073F463BD6"),
    r"assets\shaders.comp_names.w64.tsv": (233306, "C9DCF7A095C78C83F93B2D51C696DF3F9870F460BC6D915B7485BA7A145D6AAC"),
    r"assets\shaders.comp_names.w32.tsv": (233306, "AC2AACBB9FCCC80BA6A43B15E6BE7CEB2B4C9EDD70101AEFD75D545F1F9CC0AA"),
}

TRIPS = [
    ("pair1_cam_ui_anim_unlocked_1440p", "Pair1-A", "lucia_prison_cam_ui_anim", "Unlocked", (2.0, 36.0)),
    ("pair1_cam_ui_anim_pacer30_1440p", "Pair1-B", "lucia_prison_cam_ui_anim", "Pacer30", (2.0, 36.0)),
    ("pair2_drive_vfx_unlocked_1440p", "Pair2-A", "r18_lot_foot_pistol_seed", "Unlocked", (14.0, 44.0)),
    ("pair2_drive_vfx_pacer30_1440p", "Pair2-B", "r18_lot_foot_pistol_seed", "Pacer30", (14.0, 44.0)),
    ("pair3_newgame_vm_unlocked_1440p", "Pair3-A", "newgame_vm_cutscene", "Unlocked", (15.0, 45.0)),
    ("pair3_newgame_vm_pacer30_1440p", "Pair3-B", "newgame_vm_cutscene", "Pacer30", (15.0, 45.0)),
    ("pair4_free_cam_wpn_ui_unlocked_1440p", "Pair4-A", "city_center_cam_wpn_ui", "Unlocked", (2.0, 36.0)),
    ("pair4_free_cam_wpn_ui_pacer30_1440p", "Pair4-B", "city_center_cam_wpn_ui", "Pacer30", (2.0, 36.0)),
    ("pair5_us1_drive_drift_unlocked_1440p", "Pair5-A", "r18_lot_foot_noseed", "Unlocked", (15.0, 45.0)),
    ("pair5_us1_drive_drift_pacer30_1440p", "Pair5-B", "r18_lot_foot_noseed", "Pacer30", (15.0, 45.0)),
    ("pair6_city_drive_drift_unlocked_1440p", "Pair6-A", "city_drive_drift_vfx", "Unlocked", (7.0, 37.0)),
    ("pair6_city_drive_drift_pacer30_1440p", "Pair6-B", "city_drive_drift_vfx", "Pacer30", (7.0, 37.0)),
]


def sha256_file(p: Path) -> tuple[int, str]:
    h = hashlib.sha256()
    with p.open("rb") as f:
        while True:
            b = f.read(1 << 20)
            if not b:
                break
            h.update(b)
    return p.stat().st_size, h.hexdigest().upper()


def audit_disk_hashes() -> dict:
    rows = {}
    all_ok = True
    for rel, (exp_len, exp_sha) in EXPECTED_HASHES.items():
        p = REPO / rel
        if not p.exists():
            rows[rel] = {"ok": False, "reason": "missing"}
            all_ok = False
            continue
        sz, sha = sha256_file(p)
        ok = (sz == exp_len) and (sha == exp_sha)
        rows[rel] = {"ok": ok, "size": sz, "sha256": sha}
        if not ok:
            all_ok = False
    return {"all_match": all_ok, "files": rows}


def parse_hashes_txt(p: Path) -> dict:
    if not p.exists():
        return {"exists": False, "all_match": False}
    text = p.read_text(encoding="utf-8-sig", errors="replace")
    sections = {"PRE": {}, "POST": {}}
    cur = None
    for line in text.splitlines():
        s = line.strip()
        if s == "# PRE":
            cur = "PRE"
            continue
        if s == "# POST":
            cur = "POST"
            continue
        if not s or s.startswith("#") or cur is None:
            continue
        parts = s.split()
        if len(parts) >= 3:
            sha, sz_s, rel = parts[0].upper(), parts[1], " ".join(parts[2:])
            sections[cur][rel] = (int(sz_s), sha)
    ok = True
    for sec in ("PRE", "POST"):
        for rel, exp in EXPECTED_HASHES.items():
            if sections[sec].get(rel) != exp:
                ok = False
    return {
        "exists": True,
        "all_match": ok,
        "pre_count": len(sections["PRE"]),
        "post_count": len(sections["POST"]),
    }


def parse_frame_times_tsv(tsv_path: Path, t_lo: float, t_hi: float) -> dict | None:
    if not tsv_path.exists():
        return None
    dts: list[float] = []
    raw_n = 0
    for line in tsv_path.read_text(encoding="utf-8", errors="replace").splitlines():
        s = line.strip()
        if not s or s.startswith("#") or s.startswith("frame"):
            continue
        cols = s.split("\t")
        if len(cols) < 5:
            continue
        try:
            t_anc = float(cols[2])
            dt_ms = float(cols[4])
        except ValueError:
            continue
        raw_n += 1
        if t_lo <= t_anc <= t_hi and 0.1 < dt_ms < 5000.0:
            dts.append(dt_ms)
    if not dts:
        return {"raw_rows": raw_n, "filtered_frames": 0}
    n = len(dts)
    avg_ms = sum(dts) / n
    fps = 1000.0 / avg_ms
    s_desc = sorted(dts, reverse=True)
    k1 = max(1, math.ceil(0.01 * n))
    p1_low_ms = sum(s_desc[:k1]) / k1
    p1_low_fps = 1000.0 / p1_low_ms
    gt33 = sum(1 for x in dts if x > 33.3)
    return {
        "raw_rows": raw_n,
        "filtered_frames": n,
        "avg_ms": round(avg_ms, 2),
        "fps": round(fps, 2),
        "p1_low_ms": round(p1_low_ms, 2),
        "p1_low_fps": round(p1_low_fps, 2),
        "p1_low_ratio": round(p1_low_ms / avg_ms, 3),
        "gt_33_3ms_frames": gt33,
        "max_ms": round(s_desc[0], 2),
    }


def parse_profile_report(p: Path) -> dict:
    if not p.exists():
        return {"exists": False}
    txt = p.read_text(encoding="utf-8", errors="replace")
    out: dict = {"exists": True}
    m = re.search(r"Steady-State 3D:\s*([0-9.]+)\s*ms/frame\s*\(([0-9.]+)\s*fps\)\s*\|\s*1% low\(top \d+\)=([0-9.]+)\s*ms\s*\(([0-9.]+)\s*fps\).*max_1f=([0-9.]+)\s*ms", txt)
    if m:
        out["prof_avg_ms"] = float(m.group(1))
        out["prof_fps"] = float(m.group(2))
        out["prof_p1_low_ms"] = float(m.group(3))
        out["prof_p1_low_fps"] = float(m.group(4))
        out["prof_max_ms"] = float(m.group(5))
    m_w = re.search(r"Window\s*:\s*t_anc=([0-9.]+)s\.\.([0-9.]+)s\s*\|\s*Frames #\d+\.\.#\d+\s*\((\d+)\s*frames", txt)
    if m_w:
        out["window_t_lo"] = float(m_w.group(1))
        out["window_t_hi"] = float(m_w.group(2))
        out["window_frames"] = int(m_w.group(3))
    for key, pat in [
        ("big0_copy_mib_f", r"Runtime CopyBufferRegion B/frame:\s*[0-9.]+\s*B\s*=\s*([0-9.]+)\s*MiB/f"),
        ("upring_mib_f", r"Transient ring bytes & wraps\s*:\s*[0-9.]+\s*B/f\s*\(([0-9.]+)\s*MiB/f\)"),
        ("dyncbv_f", r"Dynamic CBV \+ BoundedSRV / frame:\s*([0-9.]+)"),
        ("reup_f", r"Texture re-uploads \(reup\)/frame\s*:\s*([0-9.]+)"),
        ("new_desc_f", r"New Descriptors Created \(R7 metric\):\s*([0-9.]+)/f"),
        ("fg_fresh_pso", r"Foreground fresh PSO compiles in 3D window:\s*(\d+)"),
    ]:
        mm = re.search(pat, txt)
        if mm:
            out[key] = float(mm.group(1)) if "." in mm.group(1) else int(mm.group(1))
    # Extract [3C] / shader dispatch hits for proj_decal_trail / 5d104a4f520ef8e2 / trail
    decal_rows = []
    for line in txt.splitlines():
        if any(tok in line for tok in ("5d104a4f520ef8e2", "vfx_proj_decal", "ProjDecalTrail", "decal_trail", "trailmap")):
            decal_rows.append(line.strip())
    out["decal_trail_dispatch_lines"] = decal_rows[:20]
    return out


def parse_compliance(run_dir: Path) -> dict:
    hd_path = run_dir / "hidden_desktop.log"
    hd_txt = hd_path.read_text(encoding="utf-8", errors="replace") if hd_path.exists() else ""
    hd_lines = [l for l in hd_txt.splitlines() if "verified=HDESK+PEB" in l and "desktop='WinSta0\\gta6-bench'" in l]
    hc_pre = (run_dir / "healthcheck_pre.txt").read_text(encoding="utf-8", errors="replace") if (run_dir / "healthcheck_pre.txt").exists() else ""
    hc_post = (run_dir / "healthcheck_post.txt").read_text(encoding="utf-8", errors="replace") if (run_dir / "healthcheck_post.txt").exists() else ""
    nlog = (run_dir / "gta6_native.log").read_text(encoding="utf-8", errors="replace") if (run_dir / "gta6_native.log").exists() else ""
    d3d_err_vals = [int(x) for x in re.findall(r"d3d12_errors=(\d+)", nlog)]
    d3d_err_max = max(d3d_err_vals) if d3d_err_vals else -1
    r1to1 = "output=2560x1440 3d_render=2560x1440" in nlog
    # Extract WORLD_ANCHOR or TELEPORT_SETTLED elapsed timestamps
    m_anc = re.search(r"\[\s*([0-9.]+)s\].*WORLD_ANCHOR:", nlog)
    m_tp = re.search(r"\[\s*([0-9.]+)s\].*\[TELEPORT_SETTLED\]", nlog)
    return {
        "hidden_desktop_verified_count": len(hd_lines),
        "hc_pre_pass": "GPU_HEALTHCHECK PASS" in hc_pre,
        "hc_post_pass": "GPU_HEALTHCHECK PASS" in hc_post,
        "d3d12_errors_max": d3d_err_max,
        "render_1to1_1440p": r1to1,
        "world_anchor_sec": float(m_anc.group(1)) if m_anc else None,
        "teleport_settled_sec": float(m_tp.group(1)) if m_tp else None,
    }


def load_jsonl(p: Path) -> list[dict]:
    if not p.exists():
        return []
    rows = []
    with p.open("r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                pass
    return rows


def unwrap_deg(vals: list[float]) -> list[float]:
    if not vals:
        return []
    out = [vals[0]]
    for v in vals[1:]:
        d = v - out[-1]
        while d > 180.0:
            d -= 360.0
        while d < -180.0:
            d += 360.0
        out.append(out[-1] + d)
    return out


def interp_series(xs: list[float], ys: list[float], grid: list[float]) -> list[float]:
    if len(xs) < 2:
        return [0.0] * len(grid)
    out = []
    j = 0
    n = len(xs)
    for g in grid:
        while j + 1 < n and xs[j + 1] < g:
            j += 1
        if j + 1 >= n:
            out.append(ys[-1])
        elif g <= xs[0]:
            out.append(ys[0])
        else:
            x0, x1 = xs[j], xs[j + 1]
            t = (g - x0) / (x1 - x0) if x1 > x0 else 0.0
            out.append(ys[j] + t * (ys[j + 1] - ys[j]))
    return out


def pearson_r(a: list[float], b: list[float]) -> float | None:
    if len(a) < 3 or len(a) != len(b):
        return None
    ma = sum(a) / len(a)
    mb = sum(b) / len(b)
    num = sum((x - ma) * (y - mb) for x, y in zip(a, b))
    da = math.sqrt(sum((x - ma) ** 2 for x in a))
    db = math.sqrt(sum((y - mb) ** 2 for y in b))
    if da < 1e-12 or db < 1e-12:
        return None
    return num / (da * db)


def analyze_pair4_steps(rows_u: list[dict], rows_p: list[dict]) -> dict:
    """Exact onset-aligned RSR (^2.5s) and RSL (^28.5s) step-response A/B on Pair 4 city_center."""
    def extract_rsr_rsl(rows: list[dict]):
        i_tp = next(
            (i for i, r in enumerate(rows)
             if r.get("f16", {}).get("yaw") is not None
             and abs(r["f16"]["yaw"] - 178.0) < 0.05
             and abs((r["f16"].get("pitch") or 0.0) - 1.0) < 0.05),
            None,
        )
        if i_tp is None:
            return None
        on1 = next((i for i in range(i_tp, len(rows)) if abs(rows[i]["f16"]["yaw"] - 178.0) >= 0.05), None)
        if on1 is None:
            return None
        ms_on = rows[on1]["main_ms"]
        t_settle = rows[on1]["t"] - 2.50
        pts1 = []
        seen = set()
        for r in rows[max(0, on1 - 3):]:
            dms = r["main_ms"] - ms_on
            if dms > 3600:
                break
            if dms in seen:
                continue
            seen.add(dms)
            dy = r["f16"]["yaw"] - 178.0
            while dy > 180.0:
                dy -= 360.0
            while dy < -180.0:
                dy += 360.0
            pts1.append((float(dms), float(dy)))
        # Second step (RSL around ^28.5s): find onset where yaw increases >= 0.05 deg from ^28.2s baseline
        i_pre2 = next((i for i, r in enumerate(rows) if r["t"] - t_settle >= 28.2), None)
        pts2 = []
        if i_pre2 is not None:
            y_base = rows[i_pre2]["f16"]["yaw"]
            on2 = next(
                (i for i in range(i_pre2, len(rows))
                 if ((rows[i]["f16"]["yaw"] - y_base + 540.0) % 360.0 - 180.0) >= 0.05),
                None,
            )
            if on2 is not None:
                ms2 = rows[on2]["main_ms"]
                seen2 = set()
                for r in rows[max(0, on2 - 3):]:
                    dms = r["main_ms"] - ms2
                    if dms > 3600:
                        break
                    if dms in seen2:
                        continue
                    seen2.add(dms)
                    dy = (r["f16"]["yaw"] - y_base + 540.0) % 360.0 - 180.0
                    pts2.append((float(dms), float(dy)))
        return pts1, pts2

    ru = extract_rsr_rsl(rows_u)
    rp = extract_rsr_rsl(rows_p)
    if not ru or not rp:
        return {}

    def cmp_step(pu, pp):
        if len(pu) < 10 or len(pp) < 10:
            return {}
        def one(pts):
            final_y = statistics.median([y for ms, y in pts if 2000 <= ms <= 3400])
            settle_ms = max((ms for ms, y in pts if ms >= 0 and abs(y - final_y) > 0.25), default=0.0)
            # Steady slew rate over [250..1250ms]
            s_lo = next((p for p in pts if p[0] >= 250.0), pts[0])
            s_hi = next((p for p in pts if p[0] >= 1250.0), pts[-1])
            steady_dps = abs(s_hi[1] - s_lo[1]) / ((s_hi[0] - s_lo[0]) * 0.001) if s_hi[0] > s_lo[0] else 0.0
            return final_y, settle_ms, steady_dps

        fu, su_ms, dpu = one(pu)
        fp, sp_ms, dpp = one(pp)
        hi = min(pu[-1][0], pp[-1][0], 3200.0)
        grid = [k * 20.0 for k in range(int(hi // 20.0) + 1)]
        yu = interp_series([x[0] for x in pu], [x[1] for x in pu], grid)
        yp = interp_series([x[0] for x in pp], [x[1] for x in pp], grid)
        rv = pearson_r(yu, yp)
        mae = sum(abs(a - b) for a, b in zip(yu, yp)) / len(grid) if grid else None
        mx = max(abs(a - b) for a, b in zip(yu, yp)) if grid else None
        return {
            "unlocked_total_yaw_deg": round(fu, 3),
            "pacer30_total_yaw_deg": round(fp, 3),
            "yaw_ratio_u_over_p": round(fu / fp, 4) if abs(fp) > 1.0 else None,
            "unlocked_steady_dps": round(dpu, 2),
            "pacer30_steady_dps": round(dpp, 2),
            "unlocked_settle_ms": round(su_ms, 1),
            "pacer30_settle_ms": round(sp_ms, 1),
            "pearson_r": round(rv, 6) if rv is not None else None,
            "mae_deg": round(mae, 3) if mae is not None else None,
            "max_err_deg": round(mx, 3) if mx is not None else None,
        }

    return {
        "rsr_right_pan_1500ms": cmp_step(ru[0], rp[0]),
        "rsl_left_pan_1500ms": cmp_step(ru[1], rp[1]),
    }


def compute_pair3_png_parity() -> dict:
    try:
        from PIL import Image
        import numpy as np
        pa = sorted((RUN_ROOT / "pair3_newgame_vm_unlocked_1440p" / "captures").glob("out_*.png"))
        pb = sorted((RUN_ROOT / "pair3_newgame_vm_pacer30_1440p" / "captures").glob("out_*.png"))
        if not pa or not pb:
            return {"valid": False}
        a = np.asarray(Image.open(pa[0]), dtype=np.float32)
        b = np.asarray(Image.open(pb[0]), dtype=np.float32)
        mae = float(np.abs(a - b).mean())
        mse = float(((a - b) ** 2).mean())
        psnr = 20.0 * math.log10(255.0 / math.sqrt(mse)) if mse > 0 else 999.0
        return {
            "valid": True,
            "unlocked_png": pa[0].name,
            "pacer30_png": pb[0].name,
            "shape": list(a.shape),
            "mae_u8": round(mae, 3),
            "psnr_db": round(psnr, 2),
        }
    except Exception as exc:
        return {"valid": False, "error": str(exc)}


def analyze_cam_step_pair(rows_u: list[dict], rows_p: list[dict], t_anc_u: float | None, t_anc_p: float | None) -> dict:
    """Compare Unlocked vs Pacer30 camera yaw/pitch trajectories on Pair 1 (step-response) or Pair 2/3."""
    def extract_series(rows, t0):
        pts = []
        seen_ms = set()
        for r in rows:
            if t0 is not None and r["t"] < t0:
                continue
            y = r.get("f16", {}).get("yaw")
            p = r.get("f16", {}).get("pitch")
            ms = r.get("main_ms")
            if y is None or p is None or ms is None:
                continue
            if ms in seen_ms:
                continue
            seen_ms.add(ms)
            pts.append((r["t"] - (t0 or 0.0), float(ms), float(y), float(p)))
        if not pts:
            return None
        ms0 = pts[0][1]
        ts = [x[0] for x in pts]
        rel_ms = [x[1] - ms0 for x in pts]
        yaws = unwrap_deg([x[2] for x in pts])
        yaws = [y - yaws[0] for y in yaws]
        pitches = [x[3] for x in pts]
        return {"ts": ts, "rel_ms": rel_ms, "yaw": yaws, "pitch": pitches}

    su = extract_series(rows_u, t_anc_u)
    sp = extract_series(rows_p, t_anc_p)
    if not su or not sp:
        return {"valid": False}

    # Analyze first step pan (wall t in [2.0, 6.5]s relative to settle/anchor)
    def step_metrics(s, w_lo=2.0, w_hi=6.5):
        idxs = [i for i, t in enumerate(s["ts"]) if w_lo <= t <= w_hi]
        if len(idxs) < 10:
            return None
        ts = [s["ts"][i] for i in idxs]
        ms = [s["rel_ms"][i] for i in idxs]
        yw = [s["yaw"][i] - s["yaw"][idxs[0]] for i in idxs]
        # Detect onset (|yaw| >= 1.0 deg)
        onset_i = next((k for k, v in enumerate(yw) if abs(v) >= 1.0), None)
        if onset_i is None:
            return {"active": False, "max_abs_yaw": round(max(abs(v) for v in yw), 3)}
        # Instantaneous angular speeds (deg/s) over ~50ms spans
        speeds = []
        for k in range(len(ts) - 1):
            dt = (ms[k + 1] - ms[k]) * 0.001
            if dt >= 0.01:
                speeds.append((ts[k], ms[k], abs(yw[k + 1] - yw[k]) / dt))
        peak_dps = max((x[2] for x in speeds), default=0.0)
        final_y = statistics.median(yw[-max(5, len(yw) // 6):])
        # Settling time from onset to within 0.5 deg of final_y
        settle_ms = None
        for k in range(len(yw) - 1, onset_i, -1):
            if abs(yw[k] - final_y) > 0.5:
                if k + 1 < len(ms):
                    settle_ms = ms[k + 1] - ms[onset_i]
                break
        # Coast after release (peak speed drop below 50% -> within 0.5 deg of final)
        last_fast = max((k for k, (_, _, sp_v) in enumerate(speeds) if sp_v >= 0.5 * peak_dps), default=onset_i)
        coast_ms = (ms[onset_i] + settle_ms - speeds[last_fast][1]) if (settle_ms is not None and last_fast < len(speeds)) else None
        return {
            "active": True,
            "onset_t_rel": round(ts[onset_i], 3),
            "total_yaw_deg": round(final_y, 2),
            "peak_deg_per_s": round(peak_dps, 2),
            "onset_to_settle_ms": round(settle_ms, 1) if settle_ms is not None else None,
            "release_coast_ms": round(coast_ms, 1) if coast_ms is not None else None,
            "rel_ms_from_onset": [m - ms[onset_i] for m in ms[onset_i:]],
            "yaw_from_onset": [v for v in yw[onset_i:]],
        }

    st_u = step_metrics(su, 2.0, 6.5)
    st_p = step_metrics(sp, 2.0, 6.5)
    step_cmp = {}
    if st_u and st_p and st_u.get("active") and st_p.get("active"):
        hi = min(st_u["rel_ms_from_onset"][-1], st_p["rel_ms_from_onset"][-1], 3200.0)
        grid = [k * 20.0 for k in range(int(hi // 20.0) + 1)]
        yu = interp_series(st_u["rel_ms_from_onset"], st_u["yaw_from_onset"], grid)
        yp = interp_series(st_p["rel_ms_from_onset"], st_p["yaw_from_onset"], grid)
        r_val = pearson_r(yu, yp)
        mae = sum(abs(a - b) for a, b in zip(yu, yp)) / len(grid) if grid else None
        step_cmp = {
            "unlocked_total_yaw_deg": st_u["total_yaw_deg"],
            "pacer30_total_yaw_deg": st_p["total_yaw_deg"],
            "yaw_ratio_u_over_p": round(st_u["total_yaw_deg"] / st_p["total_yaw_deg"], 4) if abs(st_p["total_yaw_deg"]) > 1.0 else None,
            "unlocked_peak_dps": st_u["peak_deg_per_s"],
            "pacer30_peak_dps": st_p["peak_deg_per_s"],
            "unlocked_settle_ms": st_u["onset_to_settle_ms"],
            "pacer30_settle_ms": st_p["onset_to_settle_ms"],
            "unlocked_coast_ms": st_u["release_coast_ms"],
            "pacer30_coast_ms": st_p["release_coast_ms"],
            "pearson_r_step": round(r_val, 5) if r_val is not None else None,
            "mae_deg_step": round(mae, 3) if mae is not None else None,
        }

    # Whole-window alignment on main_ms (0..25000ms)
    hi_all = min(su["rel_ms"][-1], sp["rel_ms"][-1], 28000.0)
    grid_all = [k * 50.0 for k in range(int(hi_all // 50.0) + 1)]
    yu_all = interp_series(su["rel_ms"], su["yaw"], grid_all)
    yp_all = interp_series(sp["rel_ms"], sp["yaw"], grid_all)
    pu_all = interp_series(su["rel_ms"], su["pitch"], grid_all)
    pp_all = interp_series(sp["rel_ms"], sp["pitch"], grid_all)
    r_yaw = pearson_r(yu_all, yp_all)
    r_pitch = pearson_r(pu_all, pp_all)
    mae_yaw = sum(abs(a - b) for a, b in zip(yu_all, yp_all)) / len(grid_all) if grid_all else None
    mae_pitch = sum(abs(a - b) for a, b in zip(pu_all, pp_all)) / len(grid_all) if grid_all else None

    return {
        "valid": True,
        "window_span_ms": round(hi_all, 1),
        "whole_window_yaw_pearson_r": round(r_yaw, 5) if r_yaw is not None else None,
        "whole_window_yaw_mae_deg": round(mae_yaw, 3) if mae_yaw is not None else None,
        "whole_window_pitch_pearson_r": round(r_pitch, 5) if r_pitch is not None else None,
        "whole_window_pitch_mae_deg": round(mae_pitch, 3) if mae_pitch is not None else None,
        "step_response_2_6s": step_cmp,
    }


def analyze_peddirt_pair(rows_u: list[dict], rows_p: list[dict]) -> dict:
    """Compare live PedDirt (+0xd8) vs main_ms between Unlocked & Pacer30."""
    def extract(rows):
        pts = []
        seen = set()
        for r in rows:
            ms = r.get("main_ms")
            d = r.get("f17", {}).get("pd_dirt")
            if ms is None or d is None or ms in seen or ms < 5000:
                continue
            seen.add(ms)
            pts.append((float(ms), float(d)))
        return pts

    pu, pp = extract(rows_u), extract(rows_p)
    if len(pu) < 20 or len(pp) < 20:
        return {"valid": False}
    lo = max(pu[0][0], pp[0][0])
    hi = min(pu[-1][0], pp[-1][0])
    if hi <= lo + 2000:
        return {"valid": False}
    grid = [lo + k * 100.0 for k in range(int((hi - lo) // 100.0) + 1)]
    yu = interp_series([x[0] for x in pu], [x[1] for x in pu], grid)
    yp = interp_series([x[0] for x in pp], [x[1] for x in pp], grid)
    r_v = pearson_r(yu, yp)
    mae = sum(abs(a - b) for a, b in zip(yu, yp)) / len(grid)
    return {
        "valid": True,
        "main_ms_range": [round(lo, 0), round(hi, 0)],
        "pearson_r": round(r_v, 5) if r_v is not None else None,
        "mae": round(mae, 5),
        "unlocked_mean": round(sum(yu) / len(yu), 5),
        "pacer30_mean": round(sum(yp) / len(yp), 5),
    }


def compute_theoretical_tables() -> dict:
    fps_list = [30, 45, 60, 70, 120]

    # 1) F-16 camDampedSpring (0x04a200e0) implicit critically-damped spring:
    #    f = 1 + 2*dt*w; det = f + dt^2*w^2; x' = (x*f + v*dt)/det; v' = (v - dt*w^2*x)/det
    def sim_implicit_crit_spring(w: float, fps: float):
        dt = 1.0 / fps
        x, v = 1.0, 0.0
        t50 = t90 = None
        f = 1.0 + 2.0 * dt * w
        det = f + (dt * w) ** 2
        for k in range(1, int(fps * 5.0) + 1):
            xn = (x * f + v * dt) / det
            vn = (v - dt * w * w * x) / det
            x, v = xn, vn
            t_ms = k * dt * 1000.0
            if t50 is None and x <= 0.5:
                t50 = t_ms
            if t90 is None and x <= 0.1:
                t90 = t_ms
                break
        return round(t50 or 0.0, 2), round(t90 or 0.0, 2)

    # Analytical critically damped spring: (1 + w*t)*exp(-w*t) = 0.5 -> w*t=1.67835, =0.1 -> w*t=3.88972
    f16_spring = {}
    for w in (10.0, 20.0):
        t50_a = round(1.67834699 / w * 1000.0, 2)
        t90_a = round(3.88972017 / w * 1000.0, 2)
        rows = []
        for fps in fps_list:
            t50, t90 = sim_implicit_crit_spring(w, fps)
            rows.append({
                "fps": fps, "dt_ms": round(1000.0 / fps, 2),
                "t50_ms": t50, "t50_vs_cont": round(t50 / t50_a, 3),
                "t90_ms": t90, "t90_vs_cont": round(t90 / t90_a, 3),
            })
        f16_spring[f"omega_{int(w)}"] = {"analytic_t50_ms": t50_a, "analytic_t90_ms": t90_a, "rows": rows}

    # 2) F-17 Reticle recentering (0x00b19260): explicit Euler err' = err * max(0, 1 - 15*dt)
    f17_reticle = []
    t50_cont = math.log(2.0) / 15.0 * 1000.0
    t90_cont = math.log(10.0) / 15.0 * 1000.0
    for fps in fps_list:
        dt = 1.0 / fps
        r = max(0.0, 1.0 - 15.0 * dt)
        # Continuous equivalent half-life / 90%-decay time
        t50 = (math.log(0.5) / math.log(r) * dt * 1000.0) if 0 < r < 1 else dt * 1000.0
        t90 = (math.log(0.1) / math.log(r) * dt * 1000.0) if 0 < r < 1 else dt * 1000.0
        f17_reticle.append({
            "fps": fps, "dt_ms": round(dt * 1000.0, 2),
            "step_retain": round(r, 4),
            "t50_ms": round(t50, 2), "t50_ratio_vs_30": round(t50 / (math.log(0.5) / math.log(0.5) * (1.0 / 30.0) * 1000.0), 3),
            "t90_ms": round(t90, 2), "t90_ratio_vs_30": round(t90 / (math.log(0.1) / math.log(0.5) * (1.0 / 30.0) * 1000.0), 3),
        })

    # 3) F-17 PedDirtUpdate (0x02969620) 2.0s-throttled branch ([rax+0x2f0]!=0 or [rax+0x300][i]!=0):
    #    accumulates bucket_dt until >= 2.0s, resets accum=0, passes ONLY single-tick xmm6 = bucket_dt to Lerp/WetDry!
    #    For immediate-bucket peds (bucket_dt = dt_game): effective applied dt per 2.0s = dt_game -> rate ~ 1/FPS!
    f17_peddirt_throttled = []
    for fps in fps_list:
        dt = 1.0 / fps
        applied_per_2s = dt
        eff_rate_frac = applied_per_2s / 2.0
        f17_peddirt_throttled.append({
            "fps": fps, "dt_ms": round(dt * 1000.0, 2),
            "applied_dt_per_2s_ms": round(applied_per_2s * 1000.0, 2),
            "effective_speed_vs_intended": round(eff_rate_frac, 5),
            "relative_vs_30fps": round(30.0 / fps, 3),
        })

    # 4) F-18 Scaleform Movie::Advance (0x00590c90): clamped_dt = min(dt, 1 / movieFPS)
    f18_scaleform = []
    for fps in fps_list:
        dt = 1.0 / fps
        spd_30 = min(dt, 1.0 / 30.0) * fps
        spd_60 = min(dt, 1.0 / 60.0) * fps
        f18_scaleform.append({
            "fps": fps, "dt_ms": round(dt * 1000.0, 2),
            "swf_30fps_speed": round(spd_30, 4),
            "swf_60fps_speed": round(spd_60, 4),
        })

    return {
        "f16_cam_damped_spring_implicit": f16_spring,
        "f16_cam_powf_damp": "exact powf(d, dt_game) -> 1.000x at all FPS (0.00% drift)",
        "f17_reticle_explicit_euler_15": {
            "analytic_t50_ms": round(t50_cont, 2),
            "analytic_t90_ms": round(t90_cont, 2),
            "rows": f17_reticle,
        },
        "f17_peddirt_2s_throttled_branch": f17_peddirt_throttled,
        "f18_scaleform_movie_advance": f18_scaleform,
    }


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    disk_audit = audit_disk_hashes()

    trips_out = {}
    runs_all_hash_ok = True
    raw_jsonl_cache = {}
    for run_name, tag, route, mode, (t_lo, t_hi) in TRIPS:
        rdir = RUN_ROOT / run_name
        if not rdir.exists():
            trips_out[run_name] = {"exists": False}
            runs_all_hash_ok = False
            continue
        h_audit = parse_hashes_txt(rdir / "hashes.txt")
        if not h_audit["all_match"]:
            runs_all_hash_ok = False
        comp = parse_compliance(rdir)
        prof = parse_profile_report(rdir / "profile_report.txt")
        # Prefer profiler's exact window bounds if present
        w_lo = prof.get("window_t_lo", t_lo)
        w_hi = prof.get("window_t_hi", t_hi)
        ft = parse_frame_times_tsv(rdir / "frame_times_3d.tsv", w_lo, w_hi)
        psum_path = rdir / "r67_probe_summary.json"
        psum = json.loads(psum_path.read_text(encoding="utf-8")) if psum_path.exists() else {}
        if "f14_native_table" in psum and isinstance(psum["f14_native_table"], dict):
            nt = psum["f14_native_table"]
            psum_compact = {k: v for k, v in psum.items() if k != "f14_native_table"}
            psum_compact["f14_native_table_meta"] = {
                k: v for k, v in nt.items() if k != "table_handlers"
            }
        else:
            psum_compact = psum
        raw_jsonl_cache[run_name] = load_jsonl(rdir / "r67_probe.jsonl")
        trips_out[run_name] = {
            "exists": True,
            "tag": tag,
            "route": route,
            "mode": mode,
            "hashes": h_audit,
            "compliance": comp,
            "frame_times_filtered": ft,
            "profile": prof,
            "probe": psum_compact,
        }

    # Pairwise A/B comparisons
    pair_analyses = {}
    for pid, u_name, p_name, anchor_key in [
        ("pair1_cam_ui_anim", "pair1_cam_ui_anim_unlocked_1440p", "pair1_cam_ui_anim_pacer30_1440p", "teleport_settled_sec"),
        ("pair2_drive_vfx", "pair2_drive_vfx_unlocked_1440p", "pair2_drive_vfx_pacer30_1440p", "teleport_settled_sec"),
        ("pair3_newgame_vm", "pair3_newgame_vm_unlocked_1440p", "pair3_newgame_vm_pacer30_1440p", "world_anchor_sec"),
        ("pair4_free_cam_wpn_ui", "pair4_free_cam_wpn_ui_unlocked_1440p", "pair4_free_cam_wpn_ui_pacer30_1440p", "teleport_settled_sec"),
        ("pair5_us1_drive_drift", "pair5_us1_drive_drift_unlocked_1440p", "pair5_us1_drive_drift_pacer30_1440p", "teleport_settled_sec"),
        ("pair6_city_drive_drift", "pair6_city_drive_drift_unlocked_1440p", "pair6_city_drive_drift_pacer30_1440p", "teleport_settled_sec"),
    ]:
        tu = trips_out.get(u_name, {})
        tp = trips_out.get(p_name, {})
        if not tu.get("exists") or not tp.get("exists"):
            continue
        t0_u = tu["compliance"].get(anchor_key)
        t0_p = tp["compliance"].get(anchor_key)
        cam_ab = analyze_cam_step_pair(raw_jsonl_cache[u_name], raw_jsonl_cache[p_name], t0_u, t0_p)
        if pid == "pair4_free_cam_wpn_ui":
            cam_ab["exact_step_responses"] = analyze_pair4_steps(raw_jsonl_cache[u_name], raw_jsonl_cache[p_name])
        pd_ab = analyze_peddirt_pair(raw_jsonl_cache[u_name], raw_jsonl_cache[p_name])
        fps_u = (tu.get("frame_times_filtered") or {}).get("fps") or tu.get("profile", {}).get("prof_fps")
        fps_p = (tp.get("frame_times_filtered") or {}).get("fps") or tp.get("profile", {}).get("prof_fps")
        entry = {
            "unlocked_fps": fps_u,
            "pacer30_fps": fps_p,
            "fps_ratio": round(fps_u / fps_p, 3) if (fps_u and fps_p) else None,
            "f16_camera_ab": cam_ab,
            "f17_peddirt_ab": pd_ab,
        }
        if pid == "pair3_newgame_vm":
            entry["regression_png_parity"] = compute_pair3_png_parity()
        pair_analyses[pid] = entry

    # Load offline script inventory + live stack snapshot
    inv_path = OUT_DIR / "r67_scripts_inventory.json"
    inv = json.loads(inv_path.read_text(encoding="utf-8")) if inv_path.exists() else {}
    snap_path = OUT_DIR / "r67_live_native_table_snapshot.json"
    snap = json.loads(snap_path.read_text(encoding="utf-8")) if snap_path.exists() else {}

    f14_summary = {
        "scripts_total": inv.get("scripts_total"),
        "scripts_decoded_exact": inv.get("scripts_decoded_exact"),
        "total_code_bytes": inv.get("total_code_bytes"),
        "total_instructions": inv.get("total_instructions"),
        "enter_functions_total": inv.get("enter_functions_total"),
        "op138_total_sites": inv.get("op138_invoke_native_total_sites"),
        "op138_unique_targets": inv.get("op138_unique_targets"),
        "op139_total_sites": inv.get("op139_direct_native_total_sites"),
        "op139_unique_offsets": inv.get("op139_unique_offsets"),
        "op139_pdata_matches": inv.get("op139_exact_pdata_start_matches"),
        "live_op138_handlers_dumped": (snap.get("f14_native_table") or {}).get("total_handlers"),
        "live_op138_namespaces": (snap.get("f14_native_table") or {}).get("namespaces_populated"),
        "live_stack_hits_snapshot": snap.get("watch_hits_incl", {}),
    }

    summary = {
        "disk_hashes_all_match": disk_audit["all_match"],
        "runs_hashes_all_match": runs_all_hash_ok,
        "disk_hashes": disk_audit,
        "trips": trips_out,
        "pairs": pair_analyses,
        "f14_scripts_audit": f14_summary,
        "theoretical_tables": compute_theoretical_tables(),
    }

    out_json = OUT_DIR / "r67_summary.json"
    out_json.write_text(json.dumps(summary, indent=2), encoding="utf-8")

    # Human-readable text report
    lines = []
    lines.append("=" * 80)
    lines.append("ROUND 67 (F-14 / F-16 / F-17 / F-18) QUANTITATIVE ANALYSIS REPORT")
    lines.append("=" * 80)
    lines.append(f"Disk 7-artifact hashes match R65: {disk_audit['all_match']}")
    lines.append(f"All {len(TRIPS)} trips PRE==POST==R65     : {runs_all_hash_ok}")
    lines.append("")
    lines.append("--- PER-TRIP COMPLIANCE & STEADY-STATE 3D METRICS ---")
    for run_name, tag, route, mode, _ in TRIPS:
        t = trips_out.get(run_name, {})
        if not t.get("exists"):
            lines.append(f"  {tag:8s} ({run_name}): MISSING")
            continue
        ft = t.get("frame_times_filtered") or {}
        pr = t.get("profile") or {}
        cp = t.get("compliance") or {}
        pb = t.get("probe") or {}
        lines.append(
            f"  {tag:8s} [{mode:8s}] {route:24s} | "
            f"avg={ft.get('avg_ms')}ms ({ft.get('fps')} fps) 1%low={ft.get('p1_low_ms')}ms ({ft.get('p1_low_fps')} fps, {ft.get('p1_low_ratio')}x) >33.3ms={ft.get('gt_33_3ms_frames')} n={ft.get('filtered_frames')} | "
            f"HD={cp.get('hidden_desktop_verified_count')} HC={cp.get('hc_pre_pass')}/{cp.get('hc_post_pass')} err={cp.get('d3d12_errors_max')} 1:1={cp.get('render_1to1_1440p')} hash={t['hashes']['all_match']}"
        )
        lines.append(
            f"           bridge: big0={pr.get('big0_copy_mib_f')} upring={pr.get('upring_mib_f')} reup={pr.get('reup_f')} dyncbv={pr.get('dyncbv_f')} new_desc={pr.get('new_desc_f')}/f fg_pso={pr.get('fg_fresh_pso')}"
        )
        f14 = pb.get("f14") or {}
        f16 = pb.get("f16") or {}
        f17 = pb.get("f17") or {}
        f18 = pb.get("f18") or {}
        lines.append(
            f"           F14: thr_p50={(f14.get('thr_cnt') or {}).get('p50')} act_p50={(f14.get('act_id_cnt') or {}).get('p50')}/max={(f14.get('act_id_cnt') or {}).get('max')} | "
            f"F16: fov_p50={(f16.get('fov') or {}).get('p50')} dir={(f16.get('dir_cnt') or {}).get('p50')} shk_max={(f16.get('shake_cnt') or {}).get('max')}"
        )
        lines.append(
            f"           F17: decal_dt_p50={(f17.get('decal_gpu_dt') or {}).get('p50')} diff_p50={(f17.get('decal_dt_minus_game') or {}).get('p50')} live_max={(f17.get('decal_live_cnt') or {}).get('max')} trails_max={(f17.get('decal_active_trails') or {}).get('max')} "
            f"vglass={(f17.get('veh_glass_cnt') or {}).get('max')} bgglass={(f17.get('bg_glass_cnt') or {}).get('max')} ret_acc_max={(f17.get('reticle_acc') or {}).get('max')} pd_cnt_p50={(f17.get('peddirt_active_cnt') or {}).get('p50')} pd_dirt_p50={(f17.get('peddirt_dirt_0xd8') or {}).get('p50')}"
        )
        lines.append(
            f"           F18: anim_cnt_p50={(f18.get('anim_dir_cnt') or {}).get('p50')} anim_smooth_ms_p50={(f18.get('anim_smooth_ms') or {}).get('p50')}/max={(f18.get('anim_smooth_ms') or {}).get('max')} gt34.48ms={f18.get('anim_gt_34_4828ms_samples')}"
        )
        if pr.get("decal_trail_dispatch_lines"):
            for dl in pr["decal_trail_dispatch_lines"][:4]:
                lines.append(f"           [3C] {dl}")

    lines.append("")
    lines.append("--- PAIRWISE A/B ANALYSES ---")
    for pid, pval in pair_analyses.items():
        lines.append(f"  {pid}: Unlocked={pval['unlocked_fps']} fps vs Pacer30={pval['pacer30_fps']} fps (ratio={pval['fps_ratio']}x)")
        lines.append(f"    F-16 Camera A/B : {json.dumps(pval['f16_camera_ab'])}")
        lines.append(f"    F-17 PedDirt A/B: {json.dumps(pval['f17_peddirt_ab'])}")
        if "regression_png_parity" in pval:
            lines.append(f"    Regression PNG  : {json.dumps(pval['regression_png_parity'])}")

    lines.append("")
    lines.append("--- F-14 OFFLINE 746-SCRIPT AUDIT ---")
    lines.append(json.dumps(f14_summary, indent=2))

    lines.append("")
    lines.append("--- THEORETICAL 30/45/60/70/120 FPS TABLES ---")
    lines.append(json.dumps(summary["theoretical_tables"], indent=2))

    out_txt = OUT_DIR / "r67_report.txt"
    out_txt.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"[analyze_r67] Wrote {out_json} & {out_txt}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
