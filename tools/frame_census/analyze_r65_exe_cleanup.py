import os
#!/usr/bin/env python3
"""Round 65 (F-05 / F-06 / F-07 / F-09 EXE Targeted Cleanup)
Quantitative BEFORE vs AFTER Analysis (RX 9070 2560x1440 + Regression Frame + 30-120 fps Equivalence).

Outputs under `build/runs/r65_exe_cleanup/analysis/`:
  - r65_summary.json: full structured metrics for all 8 paired RX 9070 trips + regression frame + equivalence tables
  - r65_report.txt: concise human-readable verification report
"""
from __future__ import annotations

import json
import math
import pathlib
import re
import statistics
from typing import Any

import numpy as np
from PIL import Image

REPO = pathlib.Path(__file__).resolve().parents[2]
RUN_ROOT = REPO / "build" / "runs" / "r65_exe_cleanup"
OUT_DIR = RUN_ROOT / "analysis"

XBOX_REF = pathlib.Path(
    os.environ.get("GTA6_XBOX_REF_IMG", "")
)
R64_REF = REPO / "build" / "runs" / "r64_f03_windnew" / "after_newgame_reg_1440p" / "captures" / "out_f16160_t51.0s.png"

TRIPS = [
    ("before_newgame_unlocked_1440p", "newgame"),
    ("before_newgame_pacer30_1440p",  "newgame"),
    ("after_newgame_unlocked_1440p",  "newgame"),
    ("after_newgame_pacer30_1440p",   "newgame"),
    ("before_drive_unlocked_1440p",   "drive"),
    ("before_drive_pacer30_1440p",    "drive"),
    ("after_drive_unlocked_1440p",    "drive"),
    ("after_drive_pacer30_1440p",     "drive"),
]


def parse_profile_report(path: pathlib.Path) -> dict[str, Any]:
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
    for key, pat in [
        ("copy_buf_b_f",  r"Runtime CopyBufferRegion B/frame:\s*([\d.]+)\s*B"),
        ("shader_comp_f", r"Runtime shader compiles / frame\s*:\s*([\d.]+)"),
        ("dyncbv_bsrv_f", r"Dynamic CBV \+ BoundedSRV / frame:\s*([\d.]+)"),
        ("tex_reup_f",    r"Texture re-uploads \(reup\)/frame\s*:\s*([\d.]+)"),
        ("ring_b_f",      r"Transient ring bytes & wraps\s*:\s*([\d.]+)\s*B/f"),
    ]:
        m = re.search(pat, txt)
        if m:
            out[key] = float(m.group(1))
    return out


def parse_frame_times(path: pathlib.Path, mode: str) -> dict[str, Any]:
    if not path.exists():
        return {}
    all_ms: list[float] = []
    win_ms: list[float] = []
    w0, w1 = (15.0, 45.0) if mode == "newgame" else (15.0, 45.0)
    t_col = 2 if mode == "newgame" else 3
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines()[1:]:
        parts = line.split("\t")
        if len(parts) < 5:
            continue
        try:
            t_val = float(parts[t_col])
            ms = float(parts[4])
        except ValueError:
            continue
        all_ms.append(ms)
        if w0 <= t_val <= w1:
            win_ms.append(ms)
    arr = win_ms if len(win_ms) >= 30 else all_ms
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


def parse_native_and_safety(run_dir: pathlib.Path) -> dict[str, Any]:
    out: dict[str, Any] = {}
    nlog = run_dir / "gta6_native.log"
    if nlog.exists():
        txt = nlog.read_text(encoding="utf-8", errors="replace")
        m_1to1 = re.search(r"RENDER_1TO1_VERIFY[^\n]*", txt)
        if m_1to1:
            out["render_1to1"] = m_1to1.group(0).strip()
        err_vals = [int(x) for x in re.findall(r"d3d12_errors=(\d+)", txt)]
        if err_vals:
            out["d3d12_err"] = max(err_vals)
        m_cold = re.search(r"fg_cold_ok=\(gfx=(\d+) mesh=(\d+) comp=(\d+)\)", txt)
        if m_cold:
            out["fg_fresh_pso"] = sum(int(m_cold.group(i)) for i in (1, 2, 3))
        fp_lines = re.findall(r"FRAME_PERF #[^\n]*", txt)
        if fp_lines:
            out["last_frame_perf"] = fp_lines[-1].strip()
        out["has_device_removed"] = bool(re.search(r"DeviceRemoved|0x887A000[567]", txt, re.I))
        out["has_watchdog_kill"] = bool(re.search(r"hard_watchdog|WATCHDOG.*stalled", txt, re.I))
    # Hidden desktop log
    hd_log = run_dir / "hidden_desktop.log"
    if hd_log.exists():
        hlines = [l for l in hd_log.read_text(encoding="utf-8", errors="replace").splitlines() if l.strip()]
        ok = sum(1 for l in hlines if "desktop='WinSta0\\gta6-bench'" in l and "verified=HDESK+PEB" in l)
        out["hidden_desktop_verified"] = f"{ok}/{len(hlines)}"
    # Healthchecks
    for tag, fname in [("hc_pre_ms", "healthcheck_pre.txt"), ("hc_post_ms", "healthcheck_post.txt")]:
        hf = run_dir / fname
        if hf.exists():
            ht = hf.read_text(encoding="utf-8", errors="replace")
            m_hc = re.search(r"PASS:[^\n]*submit_wait=([\d.]+)ms", ht)
            if m_hc:
                out[tag] = float(m_hc.group(1))
    # Hashes PRE == POST check
    hfile = run_dir / "hashes.txt"
    if hfile.exists():
        ht = hfile.read_text(encoding="utf-8", errors="replace")
        parts = ht.split("# POST")
        if len(parts) == 2:
            pre_map = dict(re.findall(r"^([0-9A-F]{64})\s+\d+\s+(.+)$", parts[0], re.M))
            post_map = dict(re.findall(r"^([0-9A-F]{64})\s+\d+\s+(.+)$", parts[1], re.M))
            out["hashes_pre_post_match"] = (pre_map == post_map and len(pre_map) == 7)
            out["exe_sha256"] = pre_map.get("assets\\gta6pc.exe", "")
    return out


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
    return {
        "a": p_a.name,
        "b": p_b.name,
        "size": list(a.size),
        "psnr_db": round(psnr, 3),
        "mae": round(mae, 3),
        "magenta_pixels": mag,
    }


def find_t51_capture(run_dir: pathlib.Path) -> pathlib.Path | None:
    caps = sorted((run_dir / "captures").glob("out_*_t51*.png"))
    if caps:
        return caps[-1]
    caps = sorted((run_dir / "captures").glob("out_*.png"))
    return caps[-1] if caps else None


def build_offline_equivalence_table() -> dict[str, Any]:
    framerates = [30.0, 45.0, 60.0, 70.0, 120.0]
    rows = []
    for fps in framerates:
        dt = 1.0 / fps
        # F-06: 0.5 s wading/orientation timer
        old_dt = min(0.1, max(1.0 / 60.0, dt))
        new_dt = min(0.1, max(1.0 / 3000.0, dt))
        f06_old_frames = math.ceil(0.5 / old_dt - 1e-9)
        f06_new_frames = math.ceil(0.5 / new_dt - 1e-9)
        f06_old_s = round(f06_old_frames * dt, 4)
        f06_new_s = round(f06_new_frames * dt, 4)

        # F-09a: 10.0 s MoVE anim blend window
        f09a_old_frames = 300
        f09a_new_frames = max(100, min(30000, int(min(10.0 / dt, 30000.0) + 0.5)))
        f09a_old_s = round(f09a_old_frames * dt, 4)
        f09a_new_s = round(f09a_new_frames * dt, 4)

        # F-09b: 3.0 s AI task state-2 timeout
        f09b_old_s = round(90 * dt, 4)
        f09b_new_s = 3.0000

        # F-09d: Priority aging divisor at t = 0.200 s (6 frames @ 30 fps -> 2^6 = 64)
        # and at t = 1.100 s (backlog overflow: 33 frames @ 30 fps -> shlx wraps to 2^1 = 2!)
        f09d_old_shift_200 = int(round(0.200 * fps)) & 31
        f09d_new_shift_200 = (min(200, 1000) * 3 + 50) // 100
        f09d_old_shift_1100 = int(round(1.100 * fps)) & 31
        f09d_new_shift_1100 = (min(1100, 1000) * 3 + 50) // 100

        rows.append({
            "fps": fps,
            "f06_0p5s_old_s": f06_old_s,
            "f06_0p5s_new_s": f06_new_s,
            "f09a_10s_old_s": f09a_old_s,
            "f09a_10s_new_s": f09a_new_s,
            "f09a_new_thresh_frames": f09a_new_frames,
            "f09b_3s_old_s": f09b_old_s,
            "f09b_3s_new_s": f09b_new_s,
            "f09d_200ms_old_div": 1 << f09d_old_shift_200,
            "f09d_200ms_new_div": 1 << f09d_new_shift_200,
            "f09d_1100ms_old_div_wrap": 1 << f09d_old_shift_1100,
            "f09d_1100ms_new_div_sat": 1 << f09d_new_shift_1100,
        })
    return {"framerates": rows}


def main() -> None:
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    summary: dict[str, Any] = {"trips": {}, "regression_frames": {}, "offline_equivalence": build_offline_equivalence_table()}
    lines: list[str] = ["=== Round 65 (F-05/F-06/F-07/F-09 EXE Targeted Cleanup) Quantitative Verification ===", ""]

    for name, mode in TRIPS:
        run_dir = RUN_ROOT / name
        if not run_dir.exists():
            continue
        prof = parse_profile_report(run_dir / "profile_report.txt")
        ft = parse_frame_times(run_dir / "frame_times_3d.tsv", mode)
        safe = parse_native_and_safety(run_dir)
        probe_path = run_dir / "r65_probe_summary.json"
        probe = json.loads(probe_path.read_text(encoding="utf-8")) if probe_path.exists() else {}
        summary["trips"][name] = {
            "mode": mode,
            "profile": prof,
            "frame_times": ft,
            "safety": safe,
            "probe": probe,
        }
        avg_ms = prof.get("avg_ms", ft.get("avg_ms"))
        avg_fps = prof.get("avg_fps", ft.get("avg_fps"))
        p1_ms = prof.get("p1_low_ms", ft.get("p1_low_ms"))
        max_ms = prof.get("max_1f_ms")
        gt33 = ft.get("gt_33_3ms")
        n_f = prof.get("win_frames", ft.get("n_frames"))
        f06 = probe.get("f06_comp3_dt", {})
        f07 = probe.get("f07_degrader", {})
        f09c = probe.get("f09c_swisstable", {})
        f09d = probe.get("f09d_ring", {})
        f09e = probe.get("f09e_pool", {})
        stk = probe.get("stack_sampling", {})
        hit_map = {k: v.get("incl_hits", 0) for k, v in stk.get("watched_hits", {}).items()}
        lines.append(
            f"[{name}] {avg_ms} ms/f ({avg_fps} fps, {n_f}f) | 1% low={p1_ms} ms | max={max_ms} ms | >33.3={gt33} | "
            f"d3d12_err={safe.get('d3d12_err')} | fresh_pso={safe.get('fg_fresh_pso')} | "
            f"copyB={prof.get('copy_buf_b_f')} reup={prof.get('tex_reup_f')} dyncbv={prof.get('dyncbv_bsrv_f')} ringB={prof.get('ring_b_f')} | "
            f"HC={safe.get('hc_pre_ms')}/{safe.get('hc_post_ms')}ms | HD={safe.get('hidden_desktop_verified')} | "
            f"HashOK={safe.get('hashes_pre_post_match')} | DevRem={safe.get('has_device_removed')}"
        )
        lines.append(
            f"  probe: stk_smp={stk.get('active_thread_samples')} | "
            f"F06 lt1_60={f06.get('lt_1_60_reads')}/{f06.get('total_ped_reads')} (min={f06.get('min')}, zero={f06.get('zero_dt_reads')}) | "
            f"F07 p50={f07.get('scale_p50')} (max={f07.get('scale_max')}) | F09c act_max={f09c.get('active_max')}/dseq={f09c.get('entry_dseq_max')} | "
            f"F09d depth={f09d.get('depth_max')}/ge32={f09d.get('dseq_ge32_hits')} | F09e act={f09e.get('active_max')}"
        )
        lines.append(f"  watched_hits: {hit_map}")

    lines.append("")
    lines.append("=== Regression Frame ('是为了我妈才偷的', t51.0s) Quantitative Verification ===")
    caps = {
        "before_u": find_t51_capture(RUN_ROOT / "before_newgame_unlocked_1440p"),
        "before_p": find_t51_capture(RUN_ROOT / "before_newgame_pacer30_1440p"),
        "after_u":  find_t51_capture(RUN_ROOT / "after_newgame_unlocked_1440p"),
        "after_p":  find_t51_capture(RUN_ROOT / "after_newgame_pacer30_1440p"),
    }
    pairs = [
        ("after_unlocked_vs_xbox",       caps["after_u"],  XBOX_REF),
        ("after_unlocked_vs_r64",        caps["after_u"],  R64_REF),
        ("after_unlocked_vs_before_u",   caps["after_u"],  caps["before_u"]),
        ("after_pacer30_vs_xbox",        caps["after_p"],  XBOX_REF),
        ("after_pacer30_vs_before_p",    caps["after_p"],  caps["before_p"]),
        ("after_unlocked_vs_after_p",    caps["after_u"],  caps["after_p"]),
        ("before_unlocked_vs_xbox",      caps["before_u"], XBOX_REF),
    ]
    for label, pa, pb in pairs:
        if pa and pb and pa.exists() and pb.exists():
            res = compare_images(pa, pb)
            summary["regression_frames"][label] = res
            lines.append(
                f"  {label:30s}: PSNR={res['psnr_db']:6.3f} dB | MAE={res['mae']:6.3f} | "
                f"magenta={res['magenta_pixels']} ({res['a']} vs {res['b']})"
            )

    lines.append("")
    lines.append("=== Offline 30-120 fps Behavioral Equivalence Table (BEFORE -> AFTER) ===")
    for r in summary["offline_equivalence"]["framerates"]:
        lines.append(
            f"  {r['fps']:5.1f} fps: F06(0.5s) {r['f06_0p5s_old_s']:.4f}->{r['f06_0p5s_new_s']:.4f}s | "
            f"F09a(10s) {r['f09a_10s_old_s']:.4f}->{r['f09a_10s_new_s']:.4f}s (th={r['f09a_new_thresh_frames']}) | "
            f"F09b(3s) {r['f09b_3s_old_s']:.4f}->{r['f09b_3s_new_s']:.4f}s | "
            f"F09d(0.2s div) {r['f09d_200ms_old_div']}->{r['f09d_200ms_new_div']} | "
            f"F09d(1.1s backlog) {r['f09d_1100ms_old_div_wrap']}->{r['f09d_1100ms_new_div_sat']}"
        )

    (OUT_DIR / "r65_summary.json").write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")
    report_txt = "\n".join(lines) + "\n"
    (OUT_DIR / "r65_report.txt").write_text(report_txt, encoding="utf-8")
    print(report_txt)


if __name__ == "__main__":
    main()
