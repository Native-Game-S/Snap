import os
#!/usr/bin/env python3
"""Round 68 (P2 Tail Closure: F-10, F-17, F-01, F-15, F-04 + F-14 Static Audit)
Comprehensive Read-Only Quantitative Analyzer.

Reads build/runs/r68_p2_tail/ (all 10 RX 9070 2560x1440 trips + static dumps + WARP gate)
and outputs build/runs/r68_p2_tail/analysis/{r68_summary.json, r68_report.txt}.
"""
from __future__ import annotations

import json
import math
import pathlib
import re
import statistics
import subprocess
from typing import Any

import numpy as np
from PIL import Image

REPO = pathlib.Path(__file__).resolve().parents[2]
RUN_ROOT = REPO / "build" / "runs" / "r68_p2_tail"
OUT_DIR = RUN_ROOT / "analysis"

XBOX_REF = pathlib.Path(
    os.environ.get("GTA6_XBOX_REF_IMG", "")
)
R65_UNLOCKED_REF = REPO / "build" / "runs" / "r65_exe_cleanup" / "after_newgame_unlocked_1440p" / "captures" / "out_f16857_t51.0s.png"
R65_PACER30_REF = REPO / "build" / "runs" / "r65_exe_cleanup" / "after_newgame_pacer30_1440p" / "captures" / "out_f15193_t51.0s.png"

ALL_TRIPS = [
    "pair1_f10_coast_algae_unlocked_1440p",
    "pair1_f10_coast_algae_pacer30_1440p",
    "pair2_f01_f04_water_unlocked_1440p",
    "pair2_f01_f04_water_pacer30_1440p",
    "pair3_f15_city_unlocked_1440p",
    "pair3_f15_city_pacer30_1440p",
    "perf_newgame_unlocked_1440p",
    "perf_newgame_pacer30_1440p",
    "perf_city_walk_unlocked_1440p",
    "perf_drive_unlocked_1440p",
]


def load_comp_names(path: pathlib.Path) -> dict[str, str]:
    """Load comp_names TSV (both raw hash and byte-swapped u64 hash for [3C] lookup)."""
    m: dict[str, str] = {}
    if not path.exists():
        return m
    for ln in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not ln or ln.startswith("#"):
            continue
        parts = ln.split("\t")
        if len(parts) >= 3:
            h = parts[0].strip().lower()
            name = parts[2].strip()
            m[h] = name
            if len(h) == 16:
                b = bytes.fromhex(h)[::-1].hex()
                m[b] = name
    return m


def parse_profile_report(path: pathlib.Path, comp_map: dict[str, str]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    if not path.exists():
        return out
    txt = path.read_text(encoding="utf-8", errors="replace")
    m_win = re.search(
        r"Window\s*:\s*t_anc=([\d.]+)s\.\.([\d.]+)s\s*\|\s*Frames #(\d+)\.\.#(\d+)\s*\((\d+) frames",
        txt,
    )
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
    m_gt = re.search(r">33\.3\s*ms[^:]*:\s*(\d+)", txt)
    if m_gt:
        out["gt33_frames"] = int(m_gt.group(1))

    # Transfers
    for key, pat in [
        ("copy_buf_mb_f", r"CopyBufferRegion\s*B/frame:\s*[\d.]+\s*B\s*=\s*([\d.]+)\s*MiB/f"),
        ("upring_mb_f", r"Transient ring bytes & wraps\s*:\s*[\d.]+\s*B/f\s*\(([\d.]+)\s*MiB/f\)"),
        ("reup_f", r"Texture re-uploads \(reup\)/frame\s*:\s*([\d.]+)"),
        ("dyncbv_f", r"Dynamic CBV \+ BoundedSRV / frame:\s*([\d.]+)"),
        ("new_desc_f", r"New Descriptors Created \(R7 metric\):\s*([\d.]+)/f"),
        ("fg_fresh_pso", r"Foreground fresh PSO compiles in 3D window:\s*(\d+)"),
    ]:
        mm = re.search(pat, txt)
        if mm:
            out[key] = float(mm.group(1))

    # [3C] Compute shaders table (format: # | Queue | CS: <unnamed:HEX16> | ms/frame | %Frame | %GPUSum | Draws|Disp/f)
    cs_rows: dict[str, dict[str, Any]] = {}
    in_3c = False
    for ln in txt.splitlines():
        if "[3C]" in ln:
            in_3c = True
            continue
        if in_3c and ln.startswith("["):
            in_3c = False
        if in_3c:
            mm = re.search(
                r"CS:\s*(?:<unnamed:([0-9a-fA-F]{16})>|([^\|]+?))\s*\|\s*([\d.]+)\s*\|\s*[\d.]+%\s*\|\s*[\d.]+%\s*\|\s*([\d.]+)",
                ln,
            )
            if mm:
                hx = (mm.group(1) or "").lower()
                raw_nm = (mm.group(2) or "").strip()
                ms_f = float(mm.group(3))
                cnt_f = float(mm.group(4))
                nm = comp_map.get(hx, raw_nm or f"0x{hx}") if hx else raw_nm
                if nm in cs_rows:
                    cs_rows[nm]["ms_f"] = round(cs_rows[nm]["ms_f"] + ms_f, 4)
                    cs_rows[nm]["dispatches_f"] = round(cs_rows[nm]["dispatches_f"] + cnt_f, 3)
                else:
                    cs_rows[nm] = {"hash": hx, "ms_f": ms_f, "dispatches_f": cnt_f}
    out["cs_3c"] = cs_rows
    return out


def parse_frame_times(path: pathlib.Path, win_t_anc: list[float] | None) -> dict[str, Any]:
    out: dict[str, Any] = {}
    if not path.exists():
        return out
    rows = []
    for ln in path.read_text(encoding="utf-8", errors="replace").splitlines()[1:]:
        parts = ln.split("\t")
        if len(parts) < 5:
            continue
        try:
            t_anc = float(parts[2])
            dt_ms = float(parts[4])
            rows.append((t_anc, dt_ms))
        except ValueError:
            continue
    if win_t_anc:
        w = [dt for t, dt in rows if win_t_anc[0] <= t <= win_t_anc[1]]
    else:
        w = [dt for _, dt in rows]
    if w:
        ws = sorted(w)
        n = len(ws)
        top1 = max(1, int(math.ceil(n * 0.01)))
        p1_low = sum(ws[-top1:]) / top1
        out["ft_n"] = n
        out["ft_avg_ms"] = round(sum(ws) / n, 3)
        out["ft_fps"] = round(1000.0 / (sum(ws) / n), 2)
        out["ft_med_ms"] = round(statistics.median(ws), 3)
        out["ft_p1_low_ms"] = round(p1_low, 3)
        out["ft_gt33"] = sum(1 for x in ws if x > 33.3)
        out["ft_max_ms"] = round(ws[-1], 3)
    return out


def parse_native_and_desk(run_dir: pathlib.Path) -> dict[str, Any]:
    res: dict[str, Any] = {}
    nlog = run_dir / "gta6_native.log"
    if nlog.exists():
        txt = nlog.read_text(encoding="utf-8", errors="replace")
        res["render_1to1"] = bool(re.search(r"RENDER_1TO1_VERIFY.*2560x1440", txt))
        errs = re.findall(r"d3d12_errors=(\d+)", txt)
        res["d3d12_errors_max"] = max((int(e) for e in errs), default=0)
        res["device_removed"] = "DeviceRemoved" in txt or "0x887A0005" in txt
        # Extract last FRAME_PERF line transfer fields
        fperfs = re.findall(r"FRAME_PERF #.*", txt)
        if fperfs:
            last = fperfs[-1]
            res["last_frame_perf"] = last
            for k, p in [
                ("reup", r"reup=\((\d+)/"),
                ("desc_dc", r"dc=(\d+)/"),
                ("big0_cp", r"big0_cp=\(([\d.]+)M/f"),
                ("fresh_gfx", r"fg_fresh_pso=\(gfx=(\d+)/"),
            ]:
                mm = re.search(p, last)
                if mm:
                    res[k] = float(mm.group(1))
    dlog = run_dir / "hidden_desktop.log"
    if dlog.exists():
        dtxt = dlog.read_text(encoding="utf-8", errors="replace")
        res["hidden_desktop_verified"] = len(re.findall(r"desktop='WinSta0\\gta6-bench'.*verified=HDESK\+PEB", dtxt))
    for tag in ("healthcheck_pre.txt", "healthcheck_post.txt"):
        hp = run_dir / tag
        if hp.exists():
            ht = hp.read_text(encoding="utf-8", errors="replace")
            mm = re.search(r"GPU_HEALTHCHECK PASS:.*submit_wait=([\d.]+)ms", ht)
            res[tag.replace(".txt", "_ms")] = float(mm.group(1)) if mm else None
    hp = run_dir / "hashes.txt"
    if hp.exists():
        ht = hp.read_text(encoding="utf-8", errors="replace")
        parts = ht.split("# POST")
        if len(parts) == 2:
            pre_h = re.findall(r"^([0-9A-F]{64})\s+\d+\s+(\S+)", parts[0], re.M)
            post_h = re.findall(r"^([0-9A-F]{64})\s+\d+\s+(\S+)", parts[1], re.M)
            res["hashes_match"] = (pre_h == post_h and len(pre_h) >= 7)
    return res


def check_image_pair(img_a: pathlib.Path, img_b: pathlib.Path) -> dict[str, Any]:
    a = np.asarray(Image.open(img_a).convert("RGB"), dtype=np.float32)
    b = Image.open(img_b).convert("RGB")
    if b.size != (a.shape[1], a.shape[0]):
        b = b.resize((a.shape[1], a.shape[0]), Image.Resampling.BILINEAR)
    bb = np.asarray(b, dtype=np.float32)
    mse = float(np.mean((a - bb) ** 2))
    mae = float(np.mean(np.abs(a - bb)))
    psnr = 99.0 if mse < 1e-12 else 10.0 * math.log10((255.0 ** 2) / mse)
    # Magenta corruption check (R>220, G<40, B>220)
    mag = int(np.sum((a[:, :, 0] > 220) & (a[:, :, 1] < 40) & (a[:, :, 2] > 220)))
    return {"psnr_db": round(psnr, 3), "mae": round(mae, 3), "magenta_pixels": mag, "a": img_a.name, "b": img_b.name}


def analyze_f10_probe(run_dir: pathlib.Path) -> dict[str, Any]:
    jp = run_dir / "probe.jsonl"
    if not jp.exists():
        return {}
    tm_dts = []
    m6_decays, m6_exp_errs = [], []
    m1_decays, m1_exp_errs = [], []
    m2_decays, m2_exp_errs = [], []
    non_fade_lt1_count = 0
    fade_mask_active_samples = 0
    for ln in jp.read_text(encoding="utf-8", errors="replace").splitlines():
        if not ln.strip():
            continue
        try:
            row = json.loads(ln)
        except Exception:
            continue
        tm_dt = row.get("tm_dt")
        f10 = row.get("f10")
        if tm_dt is None or not isinstance(f10, dict) or not (0.001 < tm_dt < 0.2):
            continue
        dec = f10.get("decays_lt1", {})
        if not dec:
            continue
        tm_dts.append(tm_dt)
        if f10.get("fade_mask") not in (None, "0x00000000"):
            fade_mask_active_samples += 1
        for k, v in dec.items():
            if k not in ("1", "2", "6"):
                non_fade_lt1_count += 1
        if "6" in dec:
            m6_decays.append(dec["6"])
            m6_exp_errs.append(abs(dec["6"] - math.exp(-tm_dt / 1.666666)))
        if "1" in dec:
            m1_decays.append(dec["1"])
            m1_exp_errs.append(abs(dec["1"] - math.exp(-tm_dt / 60.0)))
        if "2" in dec:
            m2_decays.append(dec["2"])
            m2_exp_errs.append(abs(dec["2"] - math.exp(-tm_dt / 300.0)))
    res: dict[str, Any] = {
        "samples": len(tm_dts),
        "fade_mask_active_samples": fade_mask_active_samples,
        "non_fade_13mats_lt1_count": non_fade_lt1_count,
    }
    if tm_dts:
        dt_med = statistics.median(tm_dts)
        res["tm_dt_med_ms"] = round(dt_med * 1000.0, 3)
        res["expected_m6_at_dt_med"] = round(math.exp(-dt_med / 1.666666), 6)
        res["expected_m1_at_dt_med"] = round(math.exp(-dt_med / 60.0), 6)
        res["expected_m2_at_dt_med"] = round(math.exp(-dt_med / 300.0), 6)
    if m6_decays:
        res["m6_decay_med"] = round(statistics.median(m6_decays), 6)
        res["m6_decay_med_err"] = round(statistics.median(m6_exp_errs), 6)
    if m1_decays:
        res["m1_decay_med"] = round(statistics.median(m1_decays), 6)
        res["m1_decay_med_err"] = round(statistics.median(m1_exp_errs), 6)
    if m2_decays:
        res["m2_decay_med"] = round(statistics.median(m2_decays), 6)
        res["m2_decay_med_err"] = round(statistics.median(m2_exp_errs), 6)
    # Also check blur4 from summary mat table if present
    sp = run_dir / "probe_summary.json"
    if sp.exists():
        sd = json.loads(sp.read_text(encoding="utf-8"))
        mt = sd.get("f10", {}).get("live_gpu_mat_table_last")
        if mt and len(mt) > 6:
            res["m6_blur4_last"] = mt[6].get("off3c_blur4")
            res["m6_decay_last"] = mt[6].get("off08_decay")
            res["m1_decay_last"] = mt[1].get("off08_decay")
            res["m2_decay_last"] = mt[2].get("off08_decay")
    return res


def analyze_water_probe(run_dir: pathlib.Path) -> dict[str, Any]:
    sp = run_dir / "probe_summary.json"
    if sp.exists():
        return json.loads(sp.read_text(encoding="utf-8"))
    return {}


def analyze_secmotion_probe(run_dir: pathlib.Path) -> dict[str, Any]:
    fp = run_dir / "secmotion_probe_frame.tsv"
    sp = run_dir / "probe_summary.json"
    res: dict[str, Any] = {}
    if fp.exists():
        rows = []
        for ln in fp.read_text(encoding="utf-8", errors="replace").splitlines()[1:]:
            p = ln.split("\t")
            if len(p) >= 9:
                try:
                    rows.append((float(p[0]), int(p[2]), float(p[5]), float(p[7])))
                except ValueError:
                    continue
        # Steady window: last 30s
        if rows:
            t_end = rows[-1][0]
            st = [r for r in rows if r[0] >= t_end - 30.0 and r[2] > 0.001]
            if st:
                dts = [r[2] for r in st]
                emas = [r[3] for r in st if r[3] > 1e-6]
                res["steady_samples"] = len(st)
                res["sys_dt_med_ms"] = round(statistics.median(dts) * 1000.0, 3)
                if emas:
                    ema_med = statistics.median(emas)
                    dt_med = statistics.median(dts)
                    res["fade_ema_med"] = round(ema_med, 6)
                    res["steady_fade_dur_s"] = round(dt_med / ema_med, 4)
                    # Estimate empirical alpha from frame-to-frame steps where main_seq advanced by 1
                    xs, ys = [], []
                    for a, b in zip(st, st[1:]):
                        if b[1] == a[1] + 1:
                            sample = b[2] / max(0.5, b[2])
                            dx = sample - a[3]
                            dy = b[3] - a[3]
                            if abs(dx) > 1e-5:
                                xs.append(dx)
                                ys.append(dy)
                    if len(xs) >= 10:
                        num = sum(x * y for x, y in zip(xs, ys))
                        den = sum(x * x for x in xs)
                        if den > 0:
                            res["emp_alpha"] = round(num / den, 4)
                            res["expected_alpha"] = round(1.0 - 2.0 ** (-30.0 * dt_med), 4)
                            res["alpha_reg_n"] = len(xs)
    if sp.exists():
        sd = json.loads(sp.read_text(encoding="utf-8"))
        res["max_outer_active"] = sd.get("max_outer_active")
        res["max_inner_with_sim"] = sd.get("max_inner_with_sim")
        # Build per-seq sys_dt lookup for +1st-frame-dt true set-to-zero wall-clock
        dt_by_seq: dict[int, float] = {}
        if fp.exists():
            for ln in fp.read_text(encoding="utf-8", errors="replace").splitlines()[1:]:
                p = ln.split("\t")
                if len(p) >= 6:
                    try:
                        dt_by_seq[int(p[2])] = float(p[5])
                    except ValueError:
                        pass
        # Measure wall-clock duration of ka3 / ka4 countdowns from reset (198) -> 0
        for ev_key, out_key in [("outer_ka3_events_sample", "ka3"), ("outer_ka4_events_sample", "ka4")]:
            evs = sd.get(ev_key, [])
            res[f"{out_key}_total_events"] = sd.get(f"outer_{out_key}_event_count", 0)
            res[f"{out_key}_val3_count"] = sum(1 for e in evs if e[out_key][0] == 3 or e[out_key][1] == 3)
            by_slot: dict[int, list[tuple[float, int, int, int]]] = {}
            for e in evs:
                by_slot.setdefault(e["slot"], []).append((e["wall_s"], e["main_seq"], e[out_key][0], e[out_key][1]))
            durs_1stdec_ms, durs_set2zero_ms = [], []
            max_seen = 0
            for slot, seq in by_slot.items():
                t0, seq0 = None, None
                for t, ms, prev_v, cur_v in seq:
                    max_seen = max(max_seen, prev_v, cur_v)
                    if prev_v == 198 and cur_v < 198:
                        t0, seq0 = t, ms
                    elif cur_v == 0 and t0 is not None:
                        dt_ms = (t - t0) * 1000.0
                        if 10.0 <= dt_ms <= 250.0:
                            durs_1stdec_ms.append(dt_ms)
                            dt1_ms = dt_by_seq.get(seq0, res.get("sys_dt_med_ms", 33.33) / 1000.0) * 1000.0
                            durs_set2zero_ms.append(dt_ms + dt1_ms)
                        t0, seq0 = None, None
                    elif cur_v == 198:
                        t0, seq0 = None, None
            res[f"{out_key}_max_val_seen"] = max_seen
            res[f"{out_key}_countdown_n"] = len(durs_1stdec_ms)
            if durs_1stdec_ms:
                res[f"{out_key}_1stdec_to_0_med_ms"] = round(statistics.median(durs_1stdec_ms), 2)
                res[f"{out_key}_set_to_0_med_ms"] = round(statistics.median(durs_set2zero_ms), 2)
                res[f"{out_key}_set_to_0_p10_p90_ms"] = [
                    round(float(np.percentile(durs_set2zero_ms, 10)), 2),
                    round(float(np.percentile(durs_set2zero_ms, 90)), 2),
                ]
    return res


def main():
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    comp_map = load_comp_names(REPO / "assets" / "shaders.comp_names.w64.tsv")

    summary: dict[str, Any] = {"trips": {}, "regression_frames": {}}
    lines = ["=== Round 68 (P2 Tail Closure) Quantitative Report ===", ""]

    for name in ALL_TRIPS:
        rdir = RUN_ROOT / name
        if not rdir.exists():
            continue
        prof = parse_profile_report(rdir / "profile_report.txt", comp_map)
        ft = parse_frame_times(rdir / "frame_times_3d.tsv", prof.get("win_t_anc"))
        nat = parse_native_and_desk(rdir)
        entry: dict[str, Any] = {"profile": prof, "frame_times": ft, "native": nat}
        if name.startswith("pair1_f10"):
            entry["f10_probe"] = analyze_f10_probe(rdir)
        elif name.startswith("pair2_f01_f04"):
            entry["water_probe"] = analyze_water_probe(rdir)
        elif name.startswith("pair3_f15"):
            entry["secmotion_probe"] = analyze_secmotion_probe(rdir)
        elif name.startswith("perf_newgame"):
            sp = rdir / "probe_summary.json"
            if sp.exists():
                entry["r67_probe_summary"] = json.loads(sp.read_text(encoding="utf-8"))
            caps = sorted((rdir / "captures").glob("out_*t51.0s.png")) if (rdir / "captures").exists() else []
            if caps:
                cap = caps[0]
                if XBOX_REF.exists():
                    summary["regression_frames"][f"{name}_vs_xbox"] = check_image_pair(cap, XBOX_REF)
                ref65 = R65_PACER30_REF if "pacer30" in name else R65_UNLOCKED_REF
                if ref65.exists():
                    summary["regression_frames"][f"{name}_vs_r65"] = check_image_pair(cap, ref65)

        summary["trips"][name] = entry
        avg_ms = prof.get("avg_ms", ft.get("ft_avg_ms"))
        avg_fps = prof.get("avg_fps", ft.get("ft_fps"))
        p1_ms = prof.get("p1_low_ms", ft.get("ft_p1_low_ms"))
        gt33 = prof.get("gt33_frames", ft.get("ft_gt33"))
        lines.append(
            f"[{name}] {avg_ms} ms/f ({avg_fps} fps) | 1%low={p1_ms} ms | >33.3={gt33} | "
            f"1:1={nat.get('render_1to1')} | err={nat.get('d3d12_errors_max')} | "
            f"HC={nat.get('healthcheck_pre_ms')}/{nat.get('healthcheck_post_ms')}ms | "
            f"desk={nat.get('hidden_desktop_verified')} | hash={nat.get('hashes_match')}"
        )
        # Key shader dispatches for F-10 / F-01 / F-04
        cs3 = prof.get("cs_3c", {})
        for cs_nm, info in cs3.items():
            if any(k in cs_nm for k in ("TrailMapDepthBlur", "CreateDisturberTrailMap", "SurfaceWaveSimUpdate", "Ocean", "FFT", "GenerateFoam", "WaterSimMgr", "DynamicFoam")):
                fps_est = avg_fps or 0.0
                rate_s = info["dispatches_f"] * fps_est
                lines.append(f"    [3C] {cs_nm}: {info['dispatches_f']:.3f}/f ({rate_s:.2f}/s)  {info['ms_f']:.4f} ms/f")
        for subk in ("f10_probe", "secmotion_probe"):
            if subk in entry and entry[subk]:
                lines.append(f"    [{subk}] {json.dumps(entry[subk])}")

    if summary["regression_frames"]:
        lines.append("\n=== Regression Frame ('为了我妈才偷的' t51.0s) ===")
        for k, v in summary["regression_frames"].items():
            lines.append(f"  {k}: PSNR={v['psnr_db']} dB | MAE={v['mae']} | magenta={v['magenta_pixels']} ({v['a']} vs {v['b']})")

    (OUT_DIR / "r68_summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    (OUT_DIR / "r68_report.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))


def audit_videos_and_captures() -> dict[str, Any]:
    import imageio_ffmpeg
    ffmpeg = imageio_ffmpeg.get_ffmpeg_exe()
    res: dict[str, Any] = {"mp4": {}, "captures_magenta": {}}

    for trip, box in [
        ("pair1_f10_coast_algae_unlocked_1440p", (180, 340, 120, 520)),
        ("pair1_f10_coast_algae_pacer30_1440p",  (180, 340, 120, 520)),
        ("pair2_f01_f04_water_unlocked_1440p",   (140, 340, 80, 560)),
        ("pair2_f01_f04_water_pacer30_1440p",    (140, 340, 80, 560)),
    ]:
        mp4 = RUN_ROOT / trip / "raw_backbuffer.mp4"
        if not mp4.exists():
            continue
        cmd = [ffmpeg, "-v", "error", "-i", str(mp4), "-vf", "scale=640:360", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"]
        raw = subprocess.check_output(cmd)
        n = len(raw) // (640 * 360 * 3)
        arr = np.frombuffer(raw[: n * 640 * 360 * 3], dtype=np.uint8).reshape(n, 360, 640, 3)
        # Align to uniform 10 Hz real wall-clock grid using frame_times_3d.tsv if available
        mag_frames = int(np.sum(np.any((arr[:, :, :, 0] > 220) & (arr[:, :, :, 1] < 40) & (arr[:, :, :, 2] > 220), axis=(1, 2))))
        # Resample linearly to 300 uniform time indices across the clip (same wall-clock span!)
        idxs = np.linspace(0, max(0, n - 1), min(300, n)).astype(int)
        sub = arr[idxs]
        y0, y1, x0, x1 = box
        roi = sub[:, y0:y1, x0:x1, :].astype(np.float32)
        lum = 0.299 * roi[:, :, :, 0] + 0.587 * roi[:, :, :, 1] + 0.114 * roi[:, :, :, 2]
        gx = np.abs(np.diff(lum, axis=2)).mean(axis=(1, 2))
        gy = np.abs(np.diff(lum, axis=1)).mean(axis=(1, 2))
        grad = float(np.mean(gx + gy))
        tdiff = float(np.mean(np.abs(np.diff(lum, axis=0)))) if len(sub) > 1 else 0.0
        bright = float(np.mean(lum > 200.0) * 100.0)
        res["mp4"][trip] = {
            "total_frames": n,
            "magenta_frames": mag_frames,
            "roi_grad": round(grad, 4),
            "roi_tdiff_10hz": round(tdiff, 4),
            "roi_bright_pct": round(bright, 4),
        }

    for trip in ALL_TRIPS:
        cdir = RUN_ROOT / trip / "captures"
        if not cdir.exists():
            continue
        pngs = sorted(cdir.glob("*.png"))
        tot_mag = 0
        for p in pngs:
            a = np.asarray(Image.open(p).convert("RGB"), dtype=np.uint8)
            tot_mag += int(np.sum((a[:, :, 0] > 220) & (a[:, :, 1] < 40) & (a[:, :, 2] > 220)))
        res["captures_magenta"][trip] = {"pngs": len(pngs), "magenta_pixels": tot_mag}

    (OUT_DIR / "r68_video_audit.json").write_text(json.dumps(res, indent=2), encoding="utf-8")
    return res


if __name__ == "__main__":
    main()
    v = audit_videos_and_captures()
    print("\n=== Video & Capture Audit ===")
    for k, val in v["mp4"].items():
        print(f"  MP4 {k}: {val}")
    if "pair2_f01_f04_water_unlocked_1440p" in v["mp4"] and "pair2_f01_f04_water_pacer30_1440p" in v["mp4"]:
        wu = v["mp4"]["pair2_f01_f04_water_unlocked_1440p"]
        wp = v["mp4"]["pair2_f01_f04_water_pacer30_1440p"]
        print(f"  Water U/P30: grad={wu['roi_grad']/wp['roi_grad']:.4f}x | tdiff={wu['roi_tdiff_10hz']/wp['roi_tdiff_10hz']:.4f}x | bright={wu['roi_bright_pct']/max(wp['roi_bright_pct'],1e-6):.4f}x")
    for k, val in v["captures_magenta"].items():
        print(f"  CAP {k}: {val}")
