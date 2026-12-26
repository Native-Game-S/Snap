#!/usr/bin/env python3
"""R58 Line 1 Analyzer: Merge Trip 1/2/3 timing_dispatch_summary.tsv + frame stats + B_prof [3C].

Strictly read-only over build/runs/r58_frame_census/* and assets/shaders.comp_names.w64.tsv.
Outputs:
  - build/runs/r58_frame_census/line1_merged_dispatches.tsv
  - build/runs/r58_frame_census/line1_bprof_all_cs.tsv
  - build/runs/r58_frame_census/line1_summary.txt
"""
from __future__ import annotations

import collections
import math
import pathlib
import re
import statistics
import sys

REPO = pathlib.Path(__file__).resolve().parents[2]
RUN_ROOT = REPO / "build" / "runs" / "r58_frame_census"
COMP_NAMES_W64 = REPO / "assets" / "shaders.comp_names.w64.tsv"
B_PROF_PATH = REPO / "build" / "runs" / "r56_closeout" / "B_prof_1440p" / "profile_report.txt"

TRIPS = [
    ("t1", "t1_ow_unlocked_1440p"),
    ("t2", "t2_ow_pacer30_1440p"),
    ("t3", "t3_dense_fx_1440p"),
]


def load_comp_names(path: pathlib.Path) -> tuple[dict[str, tuple[str, str]], dict[str, list[str]]]:
    hash_to_entry: dict[str, tuple[str, str]] = {}
    name_to_hashes: dict[str, list[str]] = collections.defaultdict(list)
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line or line.startswith("#") or line.startswith("comp_prog_hash_hex"):
            continue
        h, st, name = line.split("\t")
        hl = h.lower()
        hash_to_entry[hl] = (st, name)
        name_to_hashes[name].append(hl)
        for part in name.split("|"):
            if part != name:
                name_to_hashes[part].append(hl)
    return hash_to_entry, name_to_hashes


def parse_kv_tsv(path: pathlib.Path) -> dict[str, str]:
    out: dict[str, str] = {}
    if not path.exists():
        return out
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line or line.startswith("#") or line.startswith("key\t"):
            continue
        parts = line.split("\t", 1)
        if len(parts) == 2:
            out[parts[0]] = parts[1]
    return out


def parse_dispatch_tsv(path: pathlib.Path) -> tuple[dict[str, str], dict[str, dict[str, str]]]:
    meta: dict[str, str] = {}
    rows: dict[str, dict[str, str]] = {}
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    if not lines:
        return meta, rows
    if lines[0].startswith("#"):
        for tok in lines[0][1:].strip().split("\t"):
            if "=" in tok:
                k, v = tok.split("=", 1)
                meta[k.strip()] = v.strip()
    header: list[str] = []
    for line in lines[1:]:
        if not line or line.startswith("#"):
            continue
        cols = line.split("\t")
        if not header:
            header = cols
            continue
        rec = dict(zip(header, cols))
        if rec.get("scope", "").startswith("win_settle_"):
            rows[rec["shader"]] = rec
    return meta, rows


def compute_frame_stats_from_hair_frames(path: pathlib.Path) -> dict[str, float]:
    """Compute exact steady-window frame stats from hair_frames.tsv (which matches win_settle_2_32)."""
    if not path.exists():
        return {}
    ms_list: list[float] = []
    dt_list: list[float] = []
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    if len(lines) < 2:
        return {}
    hdr = lines[0].split("\t")
    idx_ms = hdr.index("frame_ms")
    idx_dt = hdr.index("dt_game")
    for line in lines[1:]:
        if not line or line.startswith("#"):
            continue
        cols = line.split("\t")
        if len(cols) <= max(idx_ms, idx_dt):
            continue
        ms_list.append(float(cols[idx_ms]))
        dt_list.append(float(cols[idx_dt]))
    if not ms_list:
        return {}
    n = len(ms_list)
    avg_ms = sum(ms_list) / n
    med_ms = statistics.median(ms_list)
    srt = sorted(ms_list)
    p99_ms = srt[min(n - 1, int(math.ceil(n * 0.99)) - 1)]
    top1_cnt = max(1, int(round(n * 0.01)))
    one_pct_low_ms = sum(srt[-top1_cnt:]) / top1_cnt
    over_33 = sum(1 for x in ms_list if x > 33.3)
    avg_dt_ms = (sum(dt_list) / len(dt_list)) * 1000.0
    return {
        "n": float(n),
        "avg_ms": avg_ms,
        "avg_fps": 1000.0 / avg_ms if avg_ms > 0 else 0.0,
        "med_ms": med_ms,
        "p99_ms": p99_ms,
        "low1_ms": one_pct_low_ms,
        "low1_fps": 1000.0 / one_pct_low_ms if one_pct_low_ms > 0 else 0.0,
        "over_33_3": float(over_33),
        "avg_dt_ms": avg_dt_ms,
    }


def check_trip_safety(trip_dir: pathlib.Path) -> dict[str, str]:
    info: dict[str, str] = {}
    for tag, fname in [("pre_hc", "healthcheck_pre.txt"), ("post_hc", "healthcheck_post.txt")]:
        p = trip_dir / fname
        if p.exists():
            txt = p.read_text(encoding="utf-8", errors="replace").strip().replace("\r", "")
            last = [ln for ln in txt.splitlines() if ln.strip()][-1] if txt else "EMPTY"
            info[tag] = last
        else:
            info[tag] = "MISSING"
    dlog = trip_dir / "hidden_desktop.log"
    if dlog.exists():
        lines = [ln for ln in dlog.read_text(encoding="utf-8", errors="replace").splitlines() if "[HIDDEN_DESKTOP]" in ln]
        ok = sum(1 for ln in lines if "WinSta0\\gta6-bench" in ln)
        info["desktop"] = f"{ok}/{len(lines)} WinSta0\\gta6-bench"
    else:
        info["desktop"] = "MISSING"
    nlog = trip_dir / "gta6_native.log"
    if nlog.exists():
        txt = nlog.read_text(encoding="utf-8", errors="replace")
        fp_lines = [ln for ln in txt.splitlines() if "FRAME_PERF" in ln]
        info["last_frame_perf"] = fp_lines[-1].strip() if fp_lines else "NONE"
        err_m = re.findall(r"d3d12_errors=(\d+)", txt)
        info["d3d12_errors"] = err_m[-1] if err_m else "unknown"
    return info


def bswap64_hex(h: str) -> str:
    return bytes.fromhex(h)[::-1].hex()


def export_bprof_all_cs(hash_to_entry: dict[str, tuple[str, str]], out_tsv: pathlib.Path) -> list[dict[str, object]]:
    if not B_PROF_PATH.exists():
        return []
    txt = B_PROF_PATH.read_text(encoding="utf-8", errors="replace")
    rows: list[dict[str, object]] = []
    # Match both [3C] CS rows and GI rows
    pat = re.compile(
        r"^\s*(\d+)\s*\|\s*(Q_\w+)\s*\|\s*(?:CS:\s*<unnamed:([0-9a-f]{16})>|(GI #\d+:[^|]*?([0-9a-f]{16})[^|]*?))\s*\|\s*([0-9.]+)\s*\|\s*([0-9.]+)%\s*\|\s*([0-9.]+)%\s*\|\s*([0-9.]+)"
    )
    for line in txt.splitlines():
        m = pat.match(line)
        if not m:
            continue
        rank = int(m.group(1))
        queue = m.group(2)
        raw_h = (m.group(3) or m.group(5)).lower()
        ms = float(m.group(6))
        pct_frame = float(m.group(7))
        cnt_f = float(m.group(9))
        if raw_h in hash_to_entry:
            w64_h = raw_h
            st, name = hash_to_entry[raw_h]
        else:
            sw = bswap64_hex(raw_h)
            w64_h = sw
            st, name = hash_to_entry.get(sw, ("MISSING", "<missing>"))
        fam = name.split("|")[0].split(":", 1)[0]
        # Determine whether diag_hair_tick tracks this shader
        tracked = (
            name.startswith("smh_sim_")
            or name.startswith("smh_pose_")
            or name.startswith("hair_resolve:")
            or name.startswith("smh_gen_")
            or name.startswith("smh_strand")
            or name.startswith("WindNew:")
            or name.startswith("GpuParticleUpdate:")
            or name.startswith("clothcompute:")
            or ("SecMotion" in name)
        )
        rows.append(
            {
                "rank": rank,
                "queue": queue,
                "w64_hash": w64_h,
                "status": st,
                "family": fam,
                "shader_name": name,
                "gpu_ms_per_f": ms,
                "pct_frame": pct_frame,
                "disp_per_frame": cnt_f,
                "tracked_by_timing_dispatch": int(tracked),
            }
        )
    with out_tsv.open("w", encoding="utf-8", newline="\n") as f:
        f.write("rank\tqueue\tw64_hash\tstatus\tfamily\tshader_name\tgpu_ms_per_f\tpct_frame\tdisp_per_frame\ttracked_by_timing_dispatch\n")
        for r in rows:
            f.write(
                f"{r['rank']}\t{r['queue']}\t{r['w64_hash']}\t{r['status']}\t{r['family']}\t{r['shader_name']}\t"
                f"{r['gpu_ms_per_f']:.3f}\t{r['pct_frame']:.2f}\t{r['disp_per_frame']:.2f}\t{r['tracked_by_timing_dispatch']}\n"
            )
    return rows


def main() -> int:
    hash_to_entry, name_to_hashes = load_comp_names(COMP_NAMES_W64)

    trip_meta: dict[str, dict[str, str]] = {}
    trip_rows: dict[str, dict[str, dict[str, str]]] = {}
    trip_stats: dict[str, dict[str, float]] = {}
    trip_safe: dict[str, dict[str, str]] = {}
    trip_win: dict[str, dict[str, str]] = {}

    all_shaders: set[str] = set()
    for tag, dname in TRIPS:
        tdir = RUN_ROOT / dname
        disp_p = tdir / "timing_dispatch_summary.tsv"
        if not disp_p.exists():
            print(f"ERROR: missing {disp_p}", file=sys.stderr)
            return 2
        m, r = parse_dispatch_tsv(disp_p)
        trip_meta[tag] = m
        trip_rows[tag] = r
        trip_stats[tag] = compute_frame_stats_from_hair_frames(tdir / "hair_frames.tsv")
        trip_safe[tag] = check_trip_safety(tdir)
        trip_win[tag] = parse_kv_tsv(tdir / "hair_window_summary.tsv")
        all_shaders.update(r.keys())

    fps_t1 = float(trip_meta["t1"].get("actual_avg_fps", "0"))
    fps_t2 = float(trip_meta["t2"].get("actual_avg_fps", "0"))
    fps_t3 = float(trip_meta["t3"].get("actual_avg_fps", "0"))
    fps_ratio_12 = fps_t1 / fps_t2 if fps_t2 > 0 else 0.0

    merged_out = RUN_ROOT / "line1_merged_dispatches.tsv"
    summary_out = RUN_ROOT / "line1_summary.txt"
    bprof_out = RUN_ROOT / "line1_bprof_all_cs.tsv"

    bprof_rows = export_bprof_all_cs(hash_to_entry, bprof_out)

    merged_records: list[dict[str, object]] = []
    for sh in sorted(all_shaders):
        r1 = trip_rows["t1"].get(sh)
        r2 = trip_rows["t2"].get(sh)
        r3 = trip_rows["t3"].get(sh)
        fam = sh.split(":", 1)[0]
        cat = (r1 or r2 or r3)["category"]
        hashes = ",".join(sorted(set(name_to_hashes.get(sh, [])))) or "UNKNOWN"

        def fval(rec: dict[str, str] | None, col: str) -> float:
            return float(rec[col]) if rec and col in rec else 0.0

        def ival(rec: dict[str, str] | None, col: str) -> int:
            return int(rec[col]) if rec and col in rec else 0

        pf1, ps1 = fval(r1, "per_frame"), fval(r1, "per_sec")
        pf2, ps2 = fval(r2, "per_frame"), fval(r2, "per_sec")
        pf3, ps3 = fval(r3, "per_frame"), fval(r3, "per_sec")
        ps_ratio_12 = (ps1 / ps2) if (ps2 > 1e-6 and ps1 > 0) else float("nan")
        fps_scale_idx = (ps_ratio_12 / fps_ratio_12) if (not math.isnan(ps_ratio_12) and fps_ratio_12 > 0) else float("nan")

        # Classification of empirical cadence from T1 vs T2
        if r1 is None and r2 is None:
            cadence = "T3_ONLY"
        elif r2 is None or ps2 < 0.05:
            cadence = "RARE_OR_EVENT"
        elif 0.88 <= fps_scale_idx <= 1.12:
            cadence = "PER_RENDER_FRAME"
        elif abs(ps_ratio_12 - 1.0) <= 0.12:
            cadence = "FIXED_WALL_HZ"
        else:
            cadence = "MIXED_OR_SCENE_DEP"

        flagged = int(max(pf1, pf2, pf3) >= 0.05 or max(ps1, ps2, ps3) >= 1.0)

        merged_records.append(
            {
                "family": fam,
                "shader": sh,
                "w64_hash": hashes,
                "category": cat,
                "flagged": flagged,
                "cadence_t1_vs_t2": cadence,
                "t1_direct": ival(r1, "direct_count"),
                "t1_indirect": ival(r1, "indirect_count"),
                "t1_per_frame": pf1,
                "t1_per_sec": ps1,
                "t2_per_frame": pf2,
                "t2_per_sec": ps2,
                "t3_per_frame": pf3,
                "t3_per_sec": ps3,
                "per_sec_ratio_t1_t2": ps_ratio_12,
                "fps_scaling_index": fps_scale_idx,
                "t1_dt_sub_avg": fval(r1, "dt_sub_avg"),
                "t1_dt_sub_nz": ival(r1, "dt_sub_nz_cnt"),
                "t3_dt_sub_avg": fval(r3, "dt_sub_avg"),
                "t3_dt_sub_nz": ival(r3, "dt_sub_nz_cnt"),
                "t1_iters_avg": fval(r1, "iters_avg"),
                "t1_avg_gx": fval(r1, "avg_gx"),
                "t3_avg_gx": fval(r3, "avg_gx"),
            }
        )

    cols = list(merged_records[0].keys()) if merged_records else []
    with merged_out.open("w", encoding="utf-8", newline="\n") as f:
        f.write(
            f"# fps_t1={fps_t1:.3f}\tfps_t2={fps_t2:.3f}\tfps_t3={fps_t3:.3f}\tfps_ratio_t1_t2={fps_ratio_12:.4f}\ttotal_unique_shaders={len(merged_records)}\n"
        )
        f.write("\t".join(cols) + "\n")
        for rec in merged_records:
            vals = []
            for c in cols:
                v = rec[c]
                if isinstance(v, float):
                    vals.append("NaN" if math.isnan(v) else f"{v:.4f}")
                else:
                    vals.append(str(v))
            f.write("\t".join(vals) + "\n")

    # Build human-readable summary
    out_lines: list[str] = []
    out_lines.append("=== R58 LINE 1 SUMMARY ===")
    for tag, dname in TRIPS:
        m = trip_meta[tag]
        st = trip_stats[tag]
        sf = trip_safe[tag]
        w = trip_win[tag]
        out_lines.append(
            f"[{tag}] {dname}: status={m.get('status')} win={m.get('win_sec')}s frames={m.get('win_frames')} "
            f"avg_ms={m.get('avg_frame_ms')} actual_avg_fps={m.get('actual_avg_fps')} "
            f"med={st.get('med_ms',0):.2f}ms p99={st.get('p99_ms',0):.2f}ms 1%low={st.get('low1_ms',0):.2f}ms({st.get('low1_fps',0):.2f}fps) "
            f">33.3ms={int(st.get('over_33_3',0))} avg_dt={st.get('avg_dt_ms',0):.2f}ms "
            f"win_shaders={w.get('win_unique_shaders_matched')} conflict_disp={w.get('conflict_key_dispatches')} missing={w.get('missing_key_dispatches')} "
            f"desktop={sf.get('desktop')} d3d12_err={sf.get('d3d12_errors')}"
        )
        out_lines.append(f"      PRE_HC: {sf.get('pre_hc')}")
        out_lines.append(f"      POST_HC: {sf.get('post_hc')}")
        out_lines.append(f"      FRAME_PERF: {sf.get('last_frame_perf')}")

    out_lines.append(f"\nFPS ratio T1/T2 = {fps_t1:.3f} / {fps_t2:.3f} = {fps_ratio_12:.4f}x")
    out_lines.append(f"Total unique shaders matched across T1/T2/T3: {len(merged_records)} (flagged >=0.05/f or >=1/s: {sum(r['flagged'] for r in merged_records)})")

    # Group by family
    by_fam: dict[str, list[dict[str, object]]] = collections.defaultdict(list)
    for rec in merged_records:
        by_fam[str(rec["family"])].append(rec)

    out_lines.append("\n=== BY FAMILY (T1 vs T2 vs T3) ===")
    for fam in sorted(by_fam.keys()):
        recs = by_fam[fam]
        t1_pf = sum(float(r["t1_per_frame"]) for r in recs)
        t2_pf = sum(float(r["t2_per_frame"]) for r in recs)
        t3_pf = sum(float(r["t3_per_frame"]) for r in recs)
        t1_ps = sum(float(r["t1_per_sec"]) for r in recs)
        t2_ps = sum(float(r["t2_per_sec"]) for r in recs)
        t3_ps = sum(float(r["t3_per_sec"]) for r in recs)
        r12 = (t1_ps / t2_ps) if t2_ps > 1e-6 else float("nan")
        idx = (r12 / fps_ratio_12) if (not math.isnan(r12) and fps_ratio_12 > 0) else float("nan")
        out_lines.append(
            f"  {fam:24s} n_sh={len(recs):2d} | T1={t1_pf:7.2f}/f ({t1_ps:8.1f}/s) | T2={t2_pf:7.2f}/f ({t2_ps:8.1f}/s) | "
            f"T3={t3_pf:7.2f}/f ({t3_ps:8.1f}/s) | ps_T1/T2={r12:5.2f}x | scale_idx={idx:5.2f}"
        )

    out_lines.append("\n=== FLAGGED SHADERS DETAIL ===")
    for r in merged_records:
        if not r["flagged"]:
            continue
        ps_r = "NaN" if math.isnan(float(r["per_sec_ratio_t1_t2"])) else f"{float(r['per_sec_ratio_t1_t2']):5.2f}x"
        sc_i = "NaN" if math.isnan(float(r["fps_scaling_index"])) else f"{float(r['fps_scaling_index']):4.2f}"
        out_lines.append(
            f"  [{r['cadence_t1_vs_t2']:16s}] {r['shader']:72s} "
            f"T1={float(r['t1_per_frame']):6.3f}/f({float(r['t1_per_sec']):7.1f}/s) "
            f"T2={float(r['t2_per_frame']):6.3f}/f({float(r['t2_per_sec']):7.1f}/s) "
            f"T3={float(r['t3_per_frame']):6.3f}/f({float(r['t3_per_sec']):7.1f}/s) "
            f"T1/T2={ps_r} idx={sc_i}"
        )

    # Also summarize B_prof non-tracked active compute families
    if bprof_rows:
        out_lines.append(f"\n=== R56 B_prof_1440p [3C] ALL ACTIVE COMPUTE FAMILIES (Total={len(bprof_rows)} rows, NonSim untracked by diag_hair_tick={sum(1 for r in bprof_rows if not r['tracked_by_timing_dispatch'])}) ===")
        bfam = collections.defaultdict(list)
        for r in bprof_rows:
            bfam[str(r["family"])].append(r)
        for fam, rows in sorted(bfam.items(), key=lambda kv: -sum(float(x["gpu_ms_per_f"]) for x in kv[1])):
            tot_ms = sum(float(x["gpu_ms_per_f"]) for x in rows)
            tot_df = sum(float(x["disp_per_frame"]) for x in rows)
            tr = sum(int(x["tracked_by_timing_dispatch"]) for x in rows)
            out_lines.append(f"  {fam:38s} rows={len(rows):2d} tracked={tr:2d} disp/f={tot_df:7.2f} gpu_ms={tot_ms:6.3f}")

    summary_out.write_text("\n".join(out_lines) + "\n", encoding="utf-8")
    print("\n".join(out_lines[:100]))
    print(f"\nWrote:\n  {merged_out}\n  {bprof_out}\n  {summary_out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
