"""Summarise an AR residency-priority A/B batch produced by `run_ar_prio_ab.ps1`.

Usage:
    python tools/bench/tally_ar_ab.py <OutRoot>

Scans every run directory under <OutRoot> whose name starts with `ab`, sorted by name, and prints
one line per run plus a per-group summary. Group is `base` or `prio` (from the run-name suffix).

Per-run columns:
    run        run directory name
    group      base | prio
    spawn      TV when the SPAWN_DETECT ped x < -2350, else BATHROOM
    valid      有效: TELEPORT_SETTLED present with timeout=false, else 无效
    slow       是 + first `DIAG_AR_TRIGGER type=AR` frame/t_settle, else 否
    ar_med     median ar_gpu_ms over t_settle 2..32
    frame      mean frame_ms over t_settle 2..32
    vram       max local_usage_mb / its local_budget_mb, and max nonlocal_usage_mb
    prio       DIAG_AR_PRIO_SUMMARY applied/failed/applied_mb (prio runs only)
"""

import csv
import os
import re
import sys

import numpy as np

SETTLE_LO = 2.0
SETTLE_HI = 32.0


def fnum(v):
    v = (v or "").strip()
    if v == "":
        return None
    try:
        return float(v)
    except ValueError:
        return None


def read_text(path):
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError:
        return ""


def spawn_of(plat_txt):
    m = re.search(r"SPAWN_DETECT\][^\n]*?ped=\(\s*([-0-9.]+)", plat_txt)
    if not m:
        return "-"
    try:
        x = float(m.group(1))
    except ValueError:
        return "-"
    return "TV" if x < -2350.0 else "BATHROOM"


def is_valid(plat_txt):
    m = re.search(r"TELEPORT_SETTLED\][^\n]*?timeout=(\w+)", plat_txt)
    return bool(m) and m.group(1) == "false"


def first_ar_trigger(nat_txt):
    for line in nat_txt.splitlines():
        if "DIAG_AR_TRIGGER type=AR" in line:
            fr = re.search(r"frame=(\d+)", line)
            ts = re.search(r"t_settle=([-0-9.]+)", line)
            return (fr.group(1) if fr else "?"), (ts.group(1) if ts else "?")
    return None


def ar_stats(path):
    """(median ar_gpu_ms, max local usage, its budget, max nonlocal, rows) over the settle window."""
    gpu, loc, nl = [], [], []
    n = 0
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            for r in csv.DictReader(f, delimiter="\t"):
                ts = fnum(r.get("t_settle"))
                if ts is None or ts < SETTLE_LO or ts > SETTLE_HI:
                    continue
                n += 1
                g = fnum(r.get("ar_gpu_ms"))
                if g is not None:
                    gpu.append(g)
                lu = fnum(r.get("local_usage_mb"))
                if lu is not None:
                    loc.append((lu, fnum(r.get("local_budget_mb"))))
                nu = fnum(r.get("nonlocal_usage_mb"))
                if nu is not None:
                    nl.append(nu)
    except OSError:
        return None
    med = float(np.median(gpu)) if gpu else None
    local_max = max(loc, key=lambda t: t[0]) if loc else None
    return med, local_max, (max(nl) if nl else None), n


def frame_mean(path):
    vals = []
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            for r in csv.DictReader(f, delimiter="\t"):
                ts = fnum(r.get("t_settle_sec"))
                ms = fnum(r.get("frame_ms"))
                if ts is None or ms is None:
                    continue
                if SETTLE_LO <= ts <= SETTLE_HI:
                    vals.append(ms)
    except OSError:
        return None
    return (sum(vals) / len(vals)) if vals else None


def fmt(v, prec=4, dash="-"):
    return dash if v is None else f"{v:.{prec}f}"


def main(argv):
    if len(argv) != 1:
        print("usage: tally_ar_ab.py <OutRoot>", file=sys.stderr)
        return 2
    root = argv[0]
    names = sorted(
        d for d in os.listdir(root) if d.startswith("ab") and os.path.isdir(os.path.join(root, d))
    )
    if not names:
        print(f"no ab* run directories under {root}")
        return 1

    print(f"=== AR priority A/B tally ({root}, {len(names)} runs) ===")
    print(
        "run              group  spawn     valid  slow                          "
        "ar_med_ms  frame_ms  vram_local_max/budget  nonlocal_max  prio(applied/failed/mb)"
    )
    per_group = {"base": [], "prio": []}
    for name in names:
        d = os.path.join(root, name)
        group = "prio" if name.endswith("prio") else ("base" if name.endswith("base") else "?")
        plat = read_text(os.path.join(d, "gta6pc.log"))
        nat = read_text(os.path.join(d, "gta6_native.log"))
        spawn = spawn_of(plat)
        valid = is_valid(plat)
        trig = first_ar_trigger(nat)
        slow = f"是(f=#{trig[0]}, t_settle={trig[1]})" if trig else "否"

        st = ar_stats(os.path.join(d, "ar_trace.tsv"))
        if st is None:
            ar_med, local, nonloc, _rows = None, None, None, 0
        else:
            ar_med, local, nonloc, _rows = st
        fr = frame_mean(os.path.join(d, "frame_times_3d.tsv"))

        prio_txt = "-"
        m = re.search(r"DIAG_AR_PRIO_SUMMARY applied=(\d+) failed=(\d+) applied_mb=([0-9.]+)", nat)
        if m:
            prio_txt = f"{m.group(1)}/{m.group(2)}/{m.group(3)}"

        vram = "-"
        if local is not None:
            vram = f"{local[0]:.1f}/{fmt(local[1], 1, '?')}"

        print(
            f"{name:<16} {group:<6} {spawn:<9} {'有效' if valid else '无效':<5}  {slow:<28}"
            f"  {fmt(ar_med):<9} {fmt(fr, 2):<8}  {vram:<21}  {fmt(nonloc, 1):<12}  {prio_txt}"
        )
        per_group.setdefault(group, []).append(
            {
                "valid": valid,
                "slow": bool(trig),
                "frame": fr,
            }
        )

    print()
    print("=== 汇总 ===")
    for group in ("base", "prio"):
        rows = per_group.get(group, [])
        n_total = len(rows)
        n_valid = sum(1 for r in rows if r["valid"])
        n_slow = sum(1 for r in rows if r["valid"] and r["slow"])
        fast = [r["frame"] for r in rows if r["valid"] and not r["slow"] and r["frame"] is not None]
        avg = (sum(fast) / len(fast)) if fast else None
        print(
            f"[{group}] 总次数={n_total} 有效={n_valid} 有效里变慢={n_slow} "
            f"有效且没变慢的平均帧耗时={fmt(avg, 2)} ms (n={len(fast)})"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
