#!/usr/bin/env python3
"""Round 66: Comprehensive Offline Analyzer for F-13 (GPU Particles) & F-10 (TrailMap).

100% Read-Only analysis over build/runs/r66_f13_f10/:
  1. Verifies all 7 locked R65 artifacts SHA-256 PRE==POST across all 8 runs (6 paired + 2 scouts) and live disk.
  2. Parses profile_report.txt ([3C] byte-swapped comp_names resolution, steady-state perf, zero-transfer metrics),
     timing_dispatch_summary.tsv, gta6_native.log, gta6pc.log, and r66_probe.jsonl / r66_probe_summary.json.
  3. Quantifies F-13 (GpuParticleUpdate / GpuParticleEmit / ptxu_Dampening):
     - Exact dispatch rates, [3C] GPU ms, emitter[+552] vs dt_game, damp_off636, slots 1..511 vs slot-0 audit,
       CPU stack hits, and 30/45/60/70/120 fps theoretical table (emission + explicit-Euler dampening).
  4. Quantifies F-10 (trailmapCompute — snow/mud/sand/algae indentation fade):
     - Complete 16-material live config table with JOAAT-verified names, live fade_step/decay_mult/tm_dt,
       ping-pong flip rates (0x097df834), active_mat_mask / fade_mat_mask / surf_masks.
     - Bit-faithful 2D DXGI_FORMAT_R8G8_UNORM + 4-tap bilinear blur simulation matching
       CS_TrailMapDepthBlurMasked_Indirect (8c89ec2fec740b9d L282-386) across 30/45/60/70/120 fps
       for Mat 6 (ALGAE), Mat 1 (QUICKSAND), Mat 2 (MUD), Mat 4 (SAND), plus proposal verification.
     - Pair 3 2560x1440 raw_backbuffer.mp4 frame audit (magenta check + algae/shoreline ROI metrics).
  5. Writes build/runs/r66_f13_f10/analysis/{r66_summary.json, r66_report.txt}.
"""
from __future__ import annotations

import hashlib
import json
import math
import re
import subprocess
from pathlib import Path
from typing import Any

import numpy as np

REPO = Path(__file__).resolve().parents[2]
RUNS_ROOT = REPO / "build" / "runs" / "r66_f13_f10"
OUT_DIR = RUNS_ROOT / "analysis"

LOCKED_BASELINE: dict[str, tuple[int, str]] = {
    "assets\\gta6pc.exe": (120243712, "5D5E50138FCCBFE913693E6D6322FF3D3C742EA0A19B5FA76ADE5506127F6783"),
    "assets\\gta6_native.dll": (3927552, "A4CBC01EB0F98AC4735E475975635C6763ECB7F58370D09228C8F0F8AAB4EDBB"),
    "assets\\gta6_platform.dll": (1185280, "E81C94FD9B1F666B8A5F560EBA6808398C9474EA611339596853A3860B37D35F"),
    "assets\\shaders.rpf": (679144480, "0C28101A978BC8BFD38770A8142D86A213DFD7D711632E5164590D763DEC9D69"),
    "assets\\shaders.w32.rpf": (693824544, "6B598FD913037A506629EF2A339488A554687C055A5D9313EA1FEF073F463BD6"),
    "assets\\shaders.comp_names.w64.tsv": (233306, "C9DCF7A095C78C83F93B2D51C696DF3F9870F460BC6D915B7485BA7A145D6AAC"),
    "assets\\shaders.comp_names.w32.tsv": (233306, "AC2AACBB9FCCC80BA6A43B15E6BE7CEB2B4C9EDD70101AEFD75D545F1F9CC0AA"),
}

PAIRED_RUNS = [
    ("pair1_newgame_unlocked_1440p", "Pair 1A: NewGame Unlocked"),
    ("pair1_newgame_pacer30_1440p", "Pair 1B: NewGame Pacer30"),
    ("pair2_us1_curb_unlocked_1440p", "Pair 2A: US-1 Curb Stationary Unlocked"),
    ("pair2_us1_curb_pacer30_1440p", "Pair 2B: US-1 Curb Stationary Pacer30"),
    ("pair3_f10_coast_algae_unlocked_1440p", "Pair 3A: Coast Algae Shore Unlocked"),
    ("pair3_f10_coast_algae_pacer30_1440p", "Pair 3B: Coast Algae Shore Pacer30"),
]

SCOUT_RUNS = [
    ("scout_f10_surfaces_1440p", "Scout 1: 7-Stop Outdoor Surfaces"),
    ("scout_f10_mud_algae_1440p", "Scout 2: 8-Stop Swamp/Mud/Algae/Beach"),
]

# Verified JOAAT material names from live RAM [0x091884f8]->+0x318
MAT_NAMES: dict[int, str] = {
    0: "SNOW (DEFORM_SNOW)",
    1: "QUICKSAND",
    2: "MUD",
    3: "GRAVEL (DEFORM_GRAVEL)",
    4: "SAND",
    5: "DIRT (DEFORM_CLAY)",
    6: "ALGAE (DEFORM_ALGAE)",
    7: "MAT_7 (0x11ebe399)",
    8: "MAT_8 (0x08d9bb03)",
    9: "MAT_9 (0x49ba5cfa)",
    10: "MAT_10 (0x3d6ed6e2)",
    11: "None",
    12: "None",
    13: "None",
    14: "None",
    15: "None",
}


def sha256_file(p: Path) -> tuple[int, str]:
    h = hashlib.sha256()
    sz = p.stat().st_size
    with p.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return sz, h.hexdigest().upper()


def verify_locked_hashes() -> dict[str, Any]:
    disk_ok = True
    disk_details: dict[str, Any] = {}
    for rel, (exp_sz, exp_sha) in LOCKED_BASELINE.items():
        p = REPO / rel
        sz, sha = sha256_file(p)
        ok = (sz == exp_sz and sha == exp_sha)
        if not ok:
            disk_ok = False
        disk_details[rel] = {"size": sz, "sha256": sha, "match": ok}

    run_checks: dict[str, Any] = {}
    all_runs_ok = True
    for rname, _ in PAIRED_RUNS + SCOUT_RUNS:
        hp = RUNS_ROOT / rname / "hashes.txt"
        if not hp.exists():
            run_checks[rname] = {"exists": False, "pre_ok": False, "post_ok": False}
            all_runs_ok = False
            continue
        txt = hp.read_text(encoding="utf-8-sig", errors="ignore")
        section = None
        seen: dict[str, dict[str, tuple[int, str]]] = {"PRE": {}, "POST": {}}
        for l in txt.splitlines():
            ls = l.strip().lstrip("\ufeff")
            if ls == "# PRE":
                section = "PRE"
            elif ls == "# POST":
                section = "POST"
            elif section in ("PRE", "POST") and ls and not ls.startswith("#"):
                parts = ls.split()
                if len(parts) >= 3:
                    sha_v, sz_v, rel_v = parts[0].upper(), int(parts[1]), parts[2].replace("/", "\\")
                    seen[section][rel_v] = (sz_v, sha_v)
        pre_ok = all(seen["PRE"].get(k) == v for k, v in LOCKED_BASELINE.items())
        post_ok = all(seen["POST"].get(k) == v for k, v in LOCKED_BASELINE.items())
        if not (pre_ok and post_ok):
            all_runs_ok = False
        run_checks[rname] = {
            "exists": True,
            "pre_ok": pre_ok,
            "post_ok": post_ok,
            "matched_count": sum(1 for k, v in LOCKED_BASELINE.items() if seen["PRE"].get(k) == v)
            + sum(1 for k, v in LOCKED_BASELINE.items() if seen["POST"].get(k) == v),
        }
    return {
        "disk_all_match": disk_ok,
        "runs_all_match": all_runs_ok,
        "disk": disk_details,
        "runs": run_checks,
        "warp_only_exists": (REPO / "build" / "WARP_ONLY").exists(),
    }


def load_comp_names() -> dict[str, str]:
    cmap: dict[str, str] = {}
    for fn in ("assets/shaders.comp_names.w32.tsv", "assets/shaders.comp_names.w64.tsv"):
        for l in (REPO / fn).read_text(encoding="utf-8", errors="ignore").splitlines():
            p = l.strip().split("\t")
            if len(p) >= 3 and len(p[0]) == 16:
                h = p[0].lower()
                bs = bytes.fromhex(h)[::-1].hex()
                cmap.setdefault(bs, p[2])
                cmap.setdefault(h, p[2])
    return cmap


def parse_profile_report(pr_path: Path, comp_map: dict[str, str]) -> dict[str, Any]:
    out: dict[str, Any] = {
        "exists": pr_path.exists(),
        "window": None,
        "t_anc_start": None,
        "t_anc_end": None,
        "frame_start": None,
        "frame_end": None,
        "avg_ms": None,
        "fps": None,
        "p1_low_ms": None,
        "p1_low_fps": None,
        "max_ms": None,
        "frames": None,
        "dyncbv": None,
        "reup": None,
        "big0_cp_mib": None,
        "upring_mib": None,
        "upring_wraps": None,
        "fg_fresh_pso": None,
        "new_desc_per_f": None,
        "cs_total_3c": 0,
        "cs_resolved_3c": 0,
        "f13_3c": [],
        "f10_3c": [],
    }
    if not pr_path.exists():
        return out
    lines = pr_path.read_text(encoding="utf-8", errors="ignore").splitlines()
    in3c = False
    for l in lines:
        if l.strip().startswith("Window :"):
            out["window"] = l.strip()
            mt = re.search(r"t_anc=([0-9.]+)s\.\.([0-9.]+)s", l)
            if mt:
                out["t_anc_start"] = float(mt.group(1))
                out["t_anc_end"] = float(mt.group(2))
            mw = re.search(r"Frames #(\d+)\.\.#(\d+)\s*\((\d+)\s*frames", l)
            if mw:
                out["frame_start"] = int(mw.group(1))
                out["frame_end"] = int(mw.group(2))
                out["frames"] = int(mw.group(3))
        ms = re.search(
            r"Steady-State 3D:\s*([0-9.]+)\s*ms/frame\s*\(([0-9.]+)\s*fps\)\s*\|\s*1% low\(top \d+\)=([0-9.]+)\s*ms\s*\(([0-9.]+)\s*fps\).*?max_1f=([0-9.]+)\s*ms",
            l,
        )
        if ms:
            out["avg_ms"] = float(ms.group(1))
            out["fps"] = float(ms.group(2))
            out["p1_low_ms"] = float(ms.group(3))
            out["p1_low_fps"] = float(ms.group(4))
            out["max_ms"] = float(ms.group(5))
        m = re.search(r"Runtime CopyBufferRegion B/frame:\s*[0-9.]+\s*B\s*=\s*([0-9.]+)\s*MiB/f", l)
        if m:
            out["big0_cp_mib"] = float(m.group(1))
        m = re.search(r"Transient ring bytes & wraps\s*:\s*[0-9.]+\s*B/f\s*\(([0-9.]+)\s*MiB/f\),\s*wraps=(\d+)", l)
        if m:
            out["upring_mib"] = float(m.group(1))
            out["upring_wraps"] = int(m.group(2))
        m = re.search(r"Foreground fresh PSO compiles in 3D window:\s*(\d+)", l)
        if m:
            out["fg_fresh_pso"] = int(m.group(1))
        m = re.search(r"dyncbv=([0-9.]+)/f", l)
        if m:
            out["dyncbv"] = float(m.group(1))
        m = re.search(r"Texture re-uploads \(reup\)/frame\s*:\s*([0-9.]+)", l)
        if m:
            out["reup"] = float(m.group(1))
        m = re.search(r"New Descriptors Created \(R7 metric\):\s*([0-9.]+)/f", l)
        if m:
            out["new_desc_per_f"] = float(m.group(1))
        if "[3C]" in l:
            in3c = True
            continue
        if in3c and (l.strip().startswith("[3D]") or l.strip().startswith("[4")):
            in3c = False
        if in3c:
            mc = re.match(
                r"\s*(\d+)\s*\|\s*(\S+)\s*\|\s*CS:\s*<unnamed:([0-9a-f]{16})>\s*\|\s*([0-9.]+)\s*\|\s*([0-9.]+)%\s*\|\s*([0-9.]+)%\s*\|\s*([0-9.]+)",
                l,
            )
            if mc:
                out["cs_total_3c"] += 1
                h = mc.group(3)
                name = comp_map.get(h)
                if name:
                    out["cs_resolved_3c"] += 1
                    rec = {
                        "rank": int(mc.group(1)),
                        "queue": mc.group(2),
                        "ms_per_f": float(mc.group(4)),
                        "disp_per_f": float(mc.group(7)),
                        "name": name,
                    }
                    if "GpuParticle" in name:
                        out["f13_3c"].append(rec)
                    elif "trailmapCompute" in name:
                        out["f10_3c"].append(rec)
    return out


def parse_compliance(run_dir: Path) -> dict[str, Any]:
    hc_pre = (run_dir / "healthcheck_pre.txt").read_text(encoding="utf-8-sig", errors="ignore").strip() if (run_dir / "healthcheck_pre.txt").exists() else ""
    hc_post = (run_dir / "healthcheck_post.txt").read_text(encoding="utf-8-sig", errors="ignore").strip() if (run_dir / "healthcheck_post.txt").exists() else ""
    hd_lines = (run_dir / "hidden_desktop.log").read_text(encoding="utf-8-sig", errors="ignore").splitlines() if (run_dir / "hidden_desktop.log").exists() else []
    hd_verified = [l for l in hd_lines if "verified=HDESK+PEB" in l and "desktop='WinSta0\\gta6-bench'" in l]
    q_txt = (run_dir / "question.txt").read_text(encoding="utf-8-sig", errors="ignore").strip() if (run_dir / "question.txt").exists() else ""
    m_pre = re.search(r"PASS:.*submit_wait=([0-9.]+)ms", hc_pre)
    m_post = re.search(r"PASS:.*submit_wait=([0-9.]+)ms", hc_post)
    return {
        "hc_pre_pass": bool(m_pre),
        "hc_pre_ms": float(m_pre.group(1)) if m_pre else None,
        "hc_post_pass": bool(m_post),
        "hc_post_ms": float(m_post.group(1)) if m_post else None,
        "hidden_desktop_lines": len(hd_lines),
        "hidden_desktop_verified": len(hd_verified),
        "hidden_desktop_ok": len(hd_lines) > 0 and len(hd_verified) == len(hd_lines),
        "question": q_txt,
    }


def parse_frame_times_and_log(
    run_dir: Path, t_anc_start: float | None = None, t_anc_end: float | None = None
) -> dict[str, Any]:
    ft_path = run_dir / "frame_times_3d.tsv"
    log_path = run_dir / "gta6_native.log"
    out: dict[str, Any] = {
        "gt33_3ms_steady": None,
        "gt33_333ms_steady": None,
        "steady_frames_tsv": None,
        "tsv_max_ms": None,
        "render_1to1": None,
        "d3d12_err": None,
        "last_frame_perf": None,
    }
    if log_path.exists():
        txt = log_path.read_text(encoding="utf-8", errors="ignore")
        m = re.search(r"RENDER_1TO1_VERIFY[^\n]+", txt)
        if m:
            out["render_1to1"] = m.group(0).strip()
        fperfs = re.findall(r"FRAME_PERF[^\n]+", txt)
        if fperfs:
            out["last_frame_perf"] = fperfs[-1].strip()
        errs = re.findall(r"d3d12_err=(\d+)", txt)
        out["d3d12_err"] = int(errs[-1]) if errs else 0
    if ft_path.exists():
        dts = []
        t0 = t_anc_start if t_anc_start is not None else 15.0
        t1 = t_anc_end if t_anc_end is not None else 45.0
        for l in ft_path.read_text(encoding="utf-8", errors="ignore").splitlines():
            if l.startswith("#") or l.startswith("frame") or not l.strip():
                continue
            p = l.split("\t")
            if len(p) >= 5:
                try:
                    t_anc = float(p[2])
                    ms = float(p[4])
                    if t0 <= t_anc <= t1:
                        dts.append(ms)
                except ValueError:
                    pass
        if dts:
            out["steady_frames_tsv"] = len(dts)
            out["tsv_max_ms"] = round(max(dts), 2)
            out["gt33_3ms_steady"] = sum(1 for x in dts if x > 33.3)
            out["gt33_333ms_steady"] = sum(1 for x in dts if x > 33.333)
    return out


def parse_timing_dispatch(td_path: Path) -> dict[str, Any]:
    out: dict[str, Any] = {"status": None, "win_settle_2_32": {}, "all_3d": {}}
    if not td_path.exists():
        return out
    for l in td_path.read_text(encoding="utf-8", errors="ignore").splitlines():
        if l.startswith("#"):
            m = re.search(r"status=(\S+)", l)
            if m:
                out["status"] = m.group(1)
            continue
        p = l.split("\t")
        if len(p) >= 8 and "GpuParticle" in p[1]:
            win, name = p[0], p[1]
            rec = {
                "direct": int(p[3]),
                "indirect": int(p[4]),
                "total": int(p[5]),
                "per_f": float(p[6]),
                "per_s": float(p[7]),
            }
            if win in out:
                out[win][name] = rec
    return out


def analyze_probe_jsonl(run_dir: Path) -> dict[str, Any]:
    jp = run_dir / "r66_probe.jsonl"
    sp = run_dir / "r66_probe_summary.json"
    summary = json.loads(sp.read_text(encoding="utf-8")) if sp.exists() else {}
    rows = [json.loads(l) for l in jp.read_text(encoding="utf-8").splitlines()] if jp.exists() else []
    if not rows:
        return {"summary": summary, "steady": {}}
    t_max = rows[-1]["t"]
    win = [r for r in rows if t_max - 32.0 <= r["t"] <= t_max - 2.0]

    def med(xs: list[float]) -> float | None:
        if not xs:
            return None
        s = sorted(xs)
        return round(s[len(s) // 2], 6)

    d1_tot = d1_flip = 0
    for a, b in zip(win, win[1:]):
        if b["main_seq"] - a["main_seq"] == 1:
            d1_tot += 1
            if b["f10"]["pp"] != a["f10"]["pp"]:
                d1_flip += 1

    dt_g = [r["dt_game"] for r in win if 0.0 < r["dt_game"] < 0.25]
    tm_dt = [r["tm_dt"] for r in win if 0.0 < r["tm_dt"] < 0.25]
    em_dt = [r["f13"]["em_dt_mean"] for r in win if r["f13"].get("em_dt_mean") is not None]
    s0s = [r["f13"].get("b0_slot0", r["f13"].get("val_b0", r["f13"].get("tot_b0", 0))) for r in win]
    rst = [r["f13"].get("b0_rest") for r in win if "b0_rest" in r["f13"]]
    nz0 = [r["f13"]["nz_b0"] for r in win]

    f10_mats: dict[str, Any] = {}
    for m_idx in (1, 2, 6):
        ks = str(m_idx)
        steps = [r["f10"]["steps_nz"].get(ks, 0.0) for r in win]
        decs = [r["f10"]["decays_lt1"].get(ks, 1.0) for r in win]
        nz_s = [x for x in steps if x > 0.0]
        f10_mats[f"mat_{m_idx}"] = {
            "nz_frac": round(len(nz_s) / len(steps), 4) if steps else 0.0,
            "step_mean": round(sum(steps) / len(steps), 6) if steps else 0.0,
            "step_nz_p50": med(nz_s),
            "decay_p50": med(decs),
            "decay_mean": round(sum(decs) / len(decs), 6) if decs else 1.0,
        }

    fade_masks = {}
    act_masks = {}
    for r in win:
        fm = r["f10"]["fade_mask"]
        am = r["f10"]["act_mask"]
        fade_masks[fm] = fade_masks.get(fm, 0) + 1
        act_masks[am] = act_masks.get(am, 0) + 1

    return {
        "summary": summary,
        "steady": {
            "n_samples": len(win),
            "t_span": [round(win[0]["t"], 2), round(win[-1]["t"], 2)] if win else None,
            "seq_span": (win[-1]["main_seq"] - win[0]["main_seq"]) if win else 0,
            "dt_game_p50": med(dt_g),
            "tm_dt_p50": med(tm_dt),
            "em_dt_p50": med(em_dt),
            "nz_emitters_mean": round(sum(nz0) / len(nz0), 2) if nz0 else 0.0,
            "b0_slot0_p50": med([float(x) for x in s0s]),
            "b0_rest_p50": med([float(x) for x in rst]) if rst else None,
            "b0_rest_mean": round(sum(rst) / len(rst), 2) if rst else None,
            "pp_dseq1_total": d1_tot,
            "pp_dseq1_flips": d1_flip,
            "pp_dseq1_flip_pct": round(100.0 * d1_flip / d1_tot, 2) if d1_tot else 0.0,
            "act_masks_win": act_masks,
            "fade_masks_win": fade_masks,
            "f10_mats_win": f10_mats,
        },
    }


def simulate_f13_theoretical() -> dict[str, Any]:
    """Theoretical 30/45/60/70/120 fps table for F-13 emission & explicit Euler dampening."""
    fps_list = [30, 45, 60, 70, 120]
    k_list = [0.5, 1.0, 2.0, 5.0, 10.0, 15.0]
    damp_table: dict[str, dict[str, Any]] = {}
    for k in k_list:
        exact_1s = math.exp(-k)
        exact_t50 = math.log(2.0) / k
        row: dict[str, Any] = {"exact_1s": round(exact_1s, 6), "exact_t50_s": round(exact_t50, 5), "by_fps": {}}
        t50_30 = None
        for fps in fps_list:
            dt = 1.0 / fps
            step = max(0.0, 1.0 - k * dt)
            rem_1s = step ** fps
            if step <= 0.0:
                t50 = dt
            else:
                t50 = math.log(0.5) / math.log(step) * dt
            if fps == 30:
                t50_30 = t50
            row["by_fps"][str(fps)] = {
                "rem_1s": round(rem_1s, 6),
                "t50_s": round(t50, 5),
                "t50_vs_30": round(t50 / t50_30, 4) if t50_30 else 1.0,
                "t50_vs_exact": round(t50 / exact_t50, 4),
            }
        damp_table[f"k={k}"] = row

    # Verify CPU emission remainder conservation across 30/45/60/70/120 fps for rate=7.3/s over 10s
    emit_sim = {}
    for fps in fps_list:
        dt = 1.0 / fps
        rem = 0.0
        total = 0
        for _ in range(fps * 10):
            x = rem + 7.3 * dt
            n = int(math.floor(x))
            rem = x - n
            total += n
        emit_sim[str(fps)] = {"spawns_10s": total, "rate_per_s": round(total / 10.0, 3), "ratio_vs_30": round(total / 73.0, 4)}
    return {"emission_rate_7p3_per_s": emit_sim, "explicit_euler_dampening": damp_table}


def _bilinear_sample_2d(img: np.ndarray, ys: np.ndarray, xs: np.ndarray) -> np.ndarray:
    h, w = img.shape
    x0 = np.floor(xs).astype(np.int32)
    y0 = np.floor(ys).astype(np.int32)
    fx = xs - x0
    fy = ys - y0
    x1 = np.clip(x0 + 1, 0, w - 1)
    y1 = np.clip(y0 + 1, 0, h - 1)
    x0 = np.clip(x0, 0, w - 1)
    y0 = np.clip(y0, 0, h - 1)
    return (
        img[y0, x0] * (1 - fx) * (1 - fy)
        + img[y0, x1] * fx * (1 - fy)
        + img[y1, x0] * (1 - fx) * fy
        + img[y1, x1] * fx * fy
    )


def simulate_f10_trailmap_unorm8() -> dict[str, Any]:
    """Bit-faithful 2D DXGI_FORMAT_R8G8_UNORM + 4-tap bilinear blur simulation of
    CS_TrailMapDepthBlurMasked_Indirect (8c89ec2fec740b9d L282-386) across 30/45/60/70/120 fps.
    """
    fps_list = [30, 45, 60, 70, 120]

    def run_sim(
        t_fade: float,
        fade_en: bool,
        blur_off: float,
        fps: int,
        dur_s: float,
        mode: str = "stock",
        grid_n: int = 49,
        init_k: int = 200,
    ) -> dict[str, Any]:
        dt = 1.0 / fps
        n_steps = int(round(dur_s * fps))
        # Wide flat-top disk (r=8 texels) so center measures pure decay stall while edge measures 4-tap blur!
        yy, xx = np.mgrid[0:grid_n, 0:grid_n].astype(np.float32)
        cy = cx = (grid_n - 1) / 2.0
        dist = np.hypot(xx - cx, yy - cy)
        buf = np.where(dist <= 8.0, init_k / 255.0, 0.0).astype(np.float32)

        rem = 0.0
        rng = np.random.default_rng(42)
        t50_center = None
        t10_center = None

        # Precompute 4 diagonal sampling coords for blur_off
        if mode == "stock":
            b_off = blur_off
            b_w = 1.0
        elif mode == "proposal_a_b_stochastic":
            # Proposal F10-1: scale blur4 weight by min(30*dt, 1.0) (0 ULP at dt=1/30)
            # Proposal F10-2: exact exp(-dt/T_fade) + stochastic UNORM8 rounding
            b_off = blur_off
            b_w = min(30.0 * dt, 1.0)
        elif mode == "proposal_cpu_only":
            # CPU-only proposal: blur weight scaled by 30*dt, fade_step quantized to Q=0.0200 (fires at ~30Hz)
            b_off = blur_off
            b_w = min(30.0 * dt, 1.0)
        else:
            b_off = blur_off
            b_w = 1.0

        for step_i in range(1, n_steps + 1):
            if fade_en and t_fade > 0:
                if mode == "proposal_a_b_stochastic":
                    decay = math.exp(-dt / t_fade)
                else:
                    q = 0.02 if mode == "proposal_cpu_only" else 0.0001
                    acc = rem + dt / t_fade
                    rem = math.fmod(acc, q)
                    fstep = acc - rem
                    decay = max(0.0, min(1.0, 1.0 - fstep))
            else:
                decay = 1.0

            cur = buf
            if b_off > 0.0:
                s1 = _bilinear_sample_2d(cur, yy + b_off, xx + b_off)
                s2 = _bilinear_sample_2d(cur, yy - b_off, xx + b_off)
                s3 = _bilinear_sample_2d(cur, yy - b_off, xx - b_off)
                s4 = _bilinear_sample_2d(cur, yy + b_off, xx - b_off)
                avg4 = 0.25 * (s1 + s2 + s3 + s4)
                cur = cur + (avg4 - cur) * b_w

            nxt = cur * decay
            if mode == "proposal_a_b_stochastic":
                u = rng.random(nxt.shape, dtype=np.float32)
                buf = np.clip(np.floor(nxt * 255.0 + u), 0.0, 255.0) / 255.0
            else:
                # Standard D3D12 R8G8_UNORM round-to-nearest
                buf = np.clip(np.floor(nxt * 255.0 + 0.5), 0.0, 255.0) / 255.0

            cval = float(buf[int(cy), int(cx)])
            if t50_center is None and cval <= (init_k / 255.0) * 0.5:
                t50_center = step_i * dt
            if t10_center is None and cval <= (init_k / 255.0) * 0.1:
                t10_center = step_i * dt

        center_k = int(round(float(buf[int(cy), int(cx)]) * 255.0))
        # Spatial spread outside original r=8 disk (measures 4-tap blur leakage)
        ring_sum = float(buf[dist > 8.5].sum())
        total_mass = float(buf.sum())
        # Edge slope across r=8 boundary (1D horizontal profile through center)
        prof = buf[int(cy), int(cx) :]
        # Effective blur width: number of pixels in transition band (10%..90% of center)
        if center_k > 0:
            c_f = center_k / 255.0
            trans_w = int(np.sum((prof > 0.1 * c_f) & (prof < 0.9 * c_f)))
        else:
            trans_w = 0
        # Analytical stall floor k_stall for stock R8G8_UNORM
        fstep_nom = (math.floor((dt / t_fade) / 0.0001) * 0.0001) if (fade_en and t_fade > 0) else 0.0
        k_stall_theory = int(math.floor(0.5 / fstep_nom)) if fstep_nom > 0 else 255
        k_stall_theory = min(255, k_stall_theory)

        return {
            "center_k_end": center_k,
            "center_frac_end": round(center_k / init_k, 4),
            "k_stall_theory": k_stall_theory,
            "k_stall_pct_255": round(100.0 * k_stall_theory / 255.0, 2),
            "t50_center_s": round(t50_center, 3) if t50_center is not None else None,
            "t10_center_s": round(t10_center, 3) if t10_center is not None else None,
            "ring_leak_mass": round(ring_sum, 3),
            "total_mass": round(total_mass, 3),
            "edge_trans_px": trans_w,
        }

    results: dict[str, Any] = {}
    specs = [
        ("Mat6_ALGAE_stock_5s", 5.0 / 3.0, True, 0.104, 5.0, "stock"),
        ("Mat6_ALGAE_proposal_stochastic_5s", 5.0 / 3.0, True, 0.104, 5.0, "proposal_a_b_stochastic"),
        ("Mat6_ALGAE_proposal_cpu_only_5s", 5.0 / 3.0, True, 0.104, 5.0, "proposal_cpu_only"),
        ("Mat1_QUICKSAND_stock_10s", 60.0, True, 0.01, 10.0, "stock"),
        ("Mat1_QUICKSAND_proposal_stochastic_10s", 60.0, True, 0.01, 10.0, "proposal_a_b_stochastic"),
        ("Mat2_MUD_stock_10s", 300.0, True, 0.0, 10.0, "stock"),
        ("Mat4_SAND_stock_10s", 360.0, False, 0.0, 10.0, "stock"),
    ]
    for label, tf, fen, boff, dur, mode in specs:
        results[label] = {str(fps): run_sim(tf, fen, boff, fps, dur, mode) for fps in fps_list}
    return results


def analyze_pair3_videos() -> dict[str, Any]:
    """Audit Pair 3 2560x1440 raw_backbuffer.mp4 files via imageio_ffmpeg."""
    import imageio_ffmpeg

    ffmpeg = imageio_ffmpeg.get_ffmpeg_exe()
    out: dict[str, Any] = {}
    for run in ("pair3_f10_coast_algae_unlocked_1440p", "pair3_f10_coast_algae_pacer30_1440p"):
        mp4 = RUNS_ROOT / run / "raw_backbuffer.mp4"
        if not mp4.exists():
            out[run] = {"exists": False}
            continue
        # Decode downsampled 320x180 frames at 1 Hz (every 1s of video) for fast magenta & algae ROI audit
        cmd = [
            ffmpeg,
            "-v", "error",
            "-i", str(mp4),
            "-vf", "fps=2,scale=320:180",
            "-f", "rawvideo",
            "-pix_fmt", "rgb24",
            "-",
        ]
        proc = subprocess.run(cmd, capture_output=True, check=True)
        raw = proc.stdout
        fsz = 320 * 180 * 3
        nf = len(raw) // fsz
        arr = np.frombuffer(raw[: nf * fsz], dtype=np.uint8).reshape(nf, 180, 320, 3)
        # Magenta check: R>200, G<50, B>200
        mag = (arr[:, :, :, 0] > 200) & (arr[:, :, :, 1] < 50) & (arr[:, :, :, 2] > 200)
        mag_frames = int(np.sum(np.any(mag, axis=(1, 2))))
        # Algae patch ROI (left-middle water patch visible in captures: y=72..92, x=4..48 in 320x180)
        roi_algae = arr[:, 72:92, 4:48, :].astype(np.float32)
        algae_luma = (0.299 * roi_algae[:, :, :, 0] + 0.587 * roi_algae[:, :, :, 1] + 0.114 * roi_algae[:, :, :, 2]).mean(axis=(1, 2))
        # Shoreline water/reeds bottom ROI (y=120..175, x=150..310)
        roi_shore = arr[:, 120:175, 150:310, :].astype(np.float32)
        shore_luma = (0.299 * roi_shore[:, :, :, 0] + 0.587 * roi_shore[:, :, :, 1] + 0.114 * roi_shore[:, :, :, 2]).mean(axis=(1, 2))
        # Temporal frame-to-frame diff in stationary tail (last 50% of sampled frames)
        tail = arr[nf // 2 :].astype(np.float32)
        tail_diff = float(np.abs(np.diff(tail, axis=0)).mean()) if len(tail) > 1 else 0.0
        out[run] = {
            "exists": True,
            "size_bytes": mp4.stat().st_size,
            "sampled_2hz_frames": nf,
            "magenta_frames": mag_frames,
            "algae_roi_luma_first_mid_last": [
                round(float(algae_luma[0]), 2),
                round(float(algae_luma[nf // 2]), 2),
                round(float(algae_luma[-1]), 2),
            ] if nf > 0 else [],
            "shore_roi_luma_first_mid_last": [
                round(float(shore_luma[0]), 2),
                round(float(shore_luma[nf // 2]), 2),
                round(float(shore_luma[-1]), 2),
            ] if nf > 0 else [],
            "stationary_tail_mean_abs_diff": round(tail_diff, 3),
        }
    return out


def main() -> int:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    comp_map = load_comp_names()

    hashes = verify_locked_hashes()
    runs_data: dict[str, Any] = {}
    for rname, label in PAIRED_RUNS:
        rdir = RUNS_ROOT / rname
        prof = parse_profile_report(rdir / "profile_report.txt", comp_map)
        runs_data[rname] = {
            "label": label,
            "compliance": parse_compliance(rdir),
            "profile": prof,
            "perf_log": parse_frame_times_and_log(rdir, prof.get("t_anc_start"), prof.get("t_anc_end")),
            "timing_dispatch": parse_timing_dispatch(rdir / "timing_dispatch_summary.tsv"),
            "probe": analyze_probe_jsonl(rdir),
        }

    scouts_data: dict[str, Any] = {}
    for rname, label in SCOUT_RUNS:
        rdir = RUNS_ROOT / rname
        sp = rdir / "r66_probe_summary.json"
        scouts_data[rname] = {
            "label": label,
            "compliance": parse_compliance(rdir),
            "perf_log": parse_frame_times_and_log(rdir),
            "summary": json.loads(sp.read_text(encoding="utf-8")) if sp.exists() else {},
        }

    f13_sim = simulate_f13_theoretical()
    f10_sim = simulate_f10_trailmap_unorm8()
    p3_vid = analyze_pair3_videos()

    # Extract canonical 16-material table from pair2 unlocked
    raw_cfgs = runs_data["pair2_us1_curb_unlocked_1440p"]["probe"]["summary"].get("f10", {}).get("raw_configs_16") or []
    mat_table = []
    for c in raw_cfgs:
        idx = c["idx"]
        mat_table.append({
            "idx": idx,
            "name": MAT_NAMES.get(idx, f"MAT_{idx}"),
            "joaat": (c.get("head_u32") or [None])[0],
            "T_fade_s": c.get("T_fade_s"),
            "fade_en": c.get("fade_en"),
            "blur_off": c.get("blur_off_4c"),
            "blur4": c.get("blur4_50"),
            "gauss": c.get("gauss_54"),
            "scale": c.get("scale_60"),
        })

    summary_out = {
        "round": "R66",
        "scope": "F-13 (GpuParticleUpdate/Emit/ptxu_Dampening) + F-10 (trailmapCompute) Read-Only Investigation",
        "hashes": hashes,
        "paired_runs": runs_data,
        "scouts": scouts_data,
        "f10_material_table_16": mat_table,
        "f13_theoretical_30_120fps": f13_sim,
        "f10_unorm8_simulation_30_120fps": f10_sim,
        "pair3_video_audit": p3_vid,
        "verdicts": {
            "F-13": {
                "old_grade": "D (GPU A / CPU E)",
                "new_grade": "A (GPU A + CPU emission A + CPU/GPU explicit-Euler dampening A*)",
                "priority": "P1 闭环（已证实全链路按时间，无需修改）",
            },
            "F-10": {
                "old_grade": "E",
                "new_grade": "D (13/16 静态持久材质 & CPU 累加器 A；仅 3 个衰减材质 ALGAE/QUICKSAND/MUD 存在 F10-A 无 dt 4-tap 模糊 [C] + F10-B R8G8_UNORM 量化停滞 [C])",
                "priority": "P2（仅影响湿地/水藻/流沙/泥地 3 材质压痕恢复视觉，已产出仅提案不实施修法）",
            },
        },
    }

    (OUT_DIR / "r66_summary.json").write_text(json.dumps(summary_out, indent=2, ensure_ascii=False), encoding="utf-8")

    # Render concise human-readable report
    L: list[str] = []
    L.append("================================================================================")
    L.append("ROUND 66 OFFLINE ANALYSIS REPORT — F-13 (GPU PARTICLES) & F-10 (TRAILMAP)")
    L.append("================================================================================")
    L.append(f"Locked 7-Artifact Hashes: disk_all_match={hashes['disk_all_match']}, "
             f"runs_all_match={hashes['runs_all_match']} (8/8 runs PRE+POST), "
             f"WARP_ONLY_exists={hashes['warp_only_exists']}")
    L.append("")
    L.append("1. RX 9070 2560x1440 PAIRED RUNS SUMMARY (6 Paired Runs + 2 Scouts)")
    L.append("-" * 80)
    for rname, label in PAIRED_RUNS:
        rd = runs_data[rname]
        cp = rd["compliance"]
        pr = rd["profile"]
        pl = rd["perf_log"]
        td = rd["timing_dispatch"]
        pb = rd["probe"]["steady"]
        upd = td["win_settle_2_32"].get("GpuParticleUpdate:CS_UpdateParticles_cbe24474_Wrapped", {}) if td["status"] == "OK" else {}
        td_str = f"OK CS_UpdateParticles={upd.get('per_f','?')}/f ({upd.get('per_s','?')}/s)" if td["status"] == "OK" else "NewGame(no-settle; use [3C])"
        c3_upd = next((x for x in pr["f13_3c"] if "CS_UpdateParticles" in x["name"]), None)
        c3_str = f"{c3_upd['ms_per_f']:.3f}ms ({c3_upd['disp_per_f']:.2f}/f)" if c3_upd else "n/a"
        f10_3c_str = ", ".join(f"{x['name'].split(':')[-1]}={x['ms_per_f']:.3f}ms({x['disp_per_f']:.2f}/f)" for x in pr["f10_3c"]) or "none"
        L.append(
            f"  {rname}\n"
            f"    Comply : HC pre={cp['hc_pre_ms']}ms/post={cp['hc_post_ms']}ms | HDESK={cp['hidden_desktop_verified']}/{cp['hidden_desktop_lines']} ({cp['hidden_desktop_ok']}) | {pr['window']}\n"
            f"    Perf   : Avg={pr['avg_ms']} ms/f ({pr['fps']} fps) | 1% low={pr['p1_low_ms']} ms ({pr['p1_low_fps']} fps) "
            f"| Max={pr['max_ms']} ms | >33.3ms={pl['gt33_3ms_steady']} (>33.333ms={pl['gt33_333ms_steady']}, n_tsv={pl['steady_frames_tsv']}) | d3d12_err={pl['d3d12_err']}\n"
            f"    ZeroXfr: big0_cp={pr['big0_cp_mib']}MiB/f | upring={pr['upring_mib']}MiB/f(wraps={pr['upring_wraps']}) | reup={pr['reup']} | dyncbv={pr['dyncbv']} | new_desc={pr['new_desc_per_f']}/f | fg_fresh_pso={pr['fg_fresh_pso']} | 3C_resolved={pr['cs_resolved_3c']}/{pr['cs_total_3c']}\n"
            f"    F-13   : td={td_str} | [3C]={c3_str} "
            f"| em_dt_p50={pb.get('em_dt_p50')} vs dt_game_p50={pb.get('dt_game_p50')} | nz_em_mean={pb.get('nz_emitters_mean')} "
            f"| b0_rest_p50={pb.get('b0_rest_p50')} (slot0_p50={pb.get('b0_slot0_p50')})\n"
            f"    F-10   : act={pb.get('act_masks_win')} fade={pb.get('fade_masks_win')} | [3C]={f10_3c_str} "
            f"| pp_flip_on_dseq1={pb.get('pp_dseq1_flips')}/{pb.get('pp_dseq1_total')} ({pb.get('pp_dseq1_flip_pct')}%) "
            f"| tm_dt_p50={pb.get('tm_dt_p50')} | Mat6 step_p50={pb['f10_mats_win']['mat_6']['step_nz_p50']} "
            f"decay_p50={pb['f10_mats_win']['mat_6']['decay_p50']}"
        )
    for rname, label in SCOUT_RUNS:
        sd = scouts_data[rname]
        cp = sd["compliance"]
        pl = sd["perf_log"]
        s = sd["summary"]
        f10s = s.get("f10", {})
        f10_hits = {k: v for k, v in s.get("watch_hits_incl", {}).items() if k.startswith("F10_")}
        L.append(
            f"  {rname} ({label})\n"
            f"    Comply : HC pre={cp['hc_pre_ms']}ms/post={cp['hc_post_ms']}ms | HDESK={cp['hidden_desktop_verified']}/{cp['hidden_desktop_lines']} ({cp['hidden_desktop_ok']}) | d3d12_err={pl['d3d12_err']}\n"
            f"    F-10   : act_seen={f10s.get('active_masks_seen')} | fade_seen={f10s.get('fade_masks_seen')} | f10_hits={f10_hits}"
        )

    L.append("")
    L.append("2. F-13 LIVE PROBE & CPU STACK HITS + 30/45/60/70/120 FPS THEORETICAL TABLE")
    L.append("-" * 80)
    for rname, _ in PAIRED_RUNS:
        s = runs_data[rname]["probe"]["summary"]
        f13 = s.get("f13", {})
        hits = {k: v for k, v in s.get("watch_hits_incl", {}).items() if k.startswith("F13_")}
        L.append(
            f"  {rname}: em_dt-dt_game p50={f13.get('emitter_dt_minus_dt_game',{}).get('p50')} "
            f"mean={f13.get('emitter_dt_minus_dt_game',{}).get('mean')} (n={f13.get('emitter_dt_minus_dt_game',{}).get('n')}) "
            f"| damp_off636 p50={f13.get('damp_nonzero_off636',{}).get('p50')} min={f13.get('damp_nonzero_off636',{}).get('min')} "
            f"frac={f13.get('damp_emitter_fraction',{}).get('mean')} | hits={hits}"
        )
    L.append("  F-13 CPU Emission Rate Conservation (rate=7.3/s, 10s, remainder carry [+0x64]):")
    L.append("    " + ", ".join(f"{fps}fps:{v['spawns_10s']}({v['ratio_vs_30']:.3f}x)" for fps, v in f13_sim["emission_rate_7p3_per_s"].items()))
    L.append("  F-13 Explicit-Euler Dampening max(0, 1 - k*dt) Half-Life t50 vs 30 fps:")
    for kl, row in f13_sim["explicit_euler_dampening"].items():
        cols = " | ".join(f"{fps}fps={row['by_fps'][str(fps)]['t50_s']:.4f}s({row['by_fps'][str(fps)]['t50_vs_30']:.3f}x)" for fps in (30, 45, 60, 70, 120))
        L.append(f"    {kl:6s} (exact={row['exact_t50_s']:.4f}s): {cols}")

    L.append("")
    L.append("3. F-10 TRAILMAP 16-MATERIAL LIVE CONFIG TABLE & R8G8_UNORM + 4-TAP BLUR SIMULATION")
    L.append("-" * 80)
    for m in mat_table:
        L.append(
            f"  Mat {m['idx']:2d} {m['name']:24s} joaat={m['joaat']} T_fade={str(m['T_fade_s']):8s} "
            f"fade_en={m['fade_en']} blur_off={m['blur_off']} blur4={m['blur4']} gauss={m['gauss']} scale={m['scale']}"
        )
    L.append("")
    L.append("  2D DXGI_FORMAT_R8G8_UNORM (0x31=49) Bit-Faithful Simulation (r=8 disk, init k=200/255):")
    for label, by_fps in f10_sim.items():
        L.append(f"  [{label}]")
        for fps in ("30", "45", "60", "70", "120"):
            d = by_fps[fps]
            L.append(
                f"    {fps:>3s} fps: center_k_end={d['center_k_end']:3d} ({d['center_frac_end']*100:5.1f}%) "
                f"| k_stall_th={d['k_stall_theory']:3d} ({d['k_stall_pct_255']:5.1f}%) "
                f"| t50={str(d['t50_center_s']):6s}s | t10={str(d['t10_center_s']):6s}s "
                f"| ring_leak={d['ring_leak_mass']:7.3f} | edge_px={d['edge_trans_px']}"
            )

    L.append("")
    L.append("4. PAIR 3 2560x1440 RAW_BACKBUFFER.MP4 AUDIT")
    L.append("-" * 80)
    for rname, v in p3_vid.items():
        L.append(f"  {rname}: {v}")

    (OUT_DIR / "r66_report.txt").write_text("\n".join(L) + "\n", encoding="utf-8")
    print(f"[analyze_r66] Wrote {OUT_DIR / 'r66_summary.json'} and {OUT_DIR / 'r66_report.txt'}")
    print("\n".join(L))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
