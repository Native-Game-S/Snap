"""Summarise an `ar_trace.tsv` produced by the `GTA6_DIAG_AR=1` diagnostic.

Usage:
    python tools/bench/analyze_ar_trace.py <ar_trace.tsv> [--settle T0 T1]

`--settle T0 T1` keeps only rows whose `t_settle` is inside [T0, T1] (empty `t_settle` rows are
dropped). Rows are written 8 AR occurrences late, so a window can start slightly after the
corresponding frames (a few frames of lag, ~130 ms at 60 fps).

Columns of `ar_trace.tsv`:
    seq frame t_settle cpu_interval_ms ar_gpu_ms ar_tail_ms kind gx gy gz ei_max queue \\
        local_usage_mb local_budget_mb nonlocal_usage_mb
"""

import argparse
import csv
import sys
from collections import Counter

import numpy as np

COLS = [
    "seq",
    "frame",
    "t_settle",
    "cpu_interval_ms",
    "ar_gpu_ms",
    "ar_tail_ms",
    "kind",
    "gx",
    "gy",
    "gz",
    "ei_max",
    "queue",
    "local_usage_mb",
    "local_budget_mb",
    "nonlocal_usage_mb",
]


def fnum(v):
    v = (v or "").strip()
    if v == "":
        return None
    try:
        return float(v)
    except ValueError:
        return None


def stats(vals, label, unit="ms"):
    a = np.asarray(vals, dtype=np.float64)
    if a.size == 0:
        print(f"  {label:<22} n=0")
        return
    p99 = float(np.percentile(a, 99))
    print(
        f"  {label:<22} n={a.size:<6d} median={np.median(a):9.4f} {unit}"
        f" mean={a.mean():9.4f} p99={p99:9.4f} max={a.max():9.4f}"
    )


def main(argv):
    ap = argparse.ArgumentParser(description="Summarise ar_trace.tsv (GTA6_DIAG_AR=1).")
    ap.add_argument("tsv")
    ap.add_argument(
        "--settle",
        nargs=2,
        type=float,
        metavar=("T0", "T1"),
        help="only keep rows with t_settle in [T0, T1]",
    )
    args = ap.parse_args(argv)

    rows = []
    with open(args.tsv, "r", encoding="utf-8", errors="replace") as f:
        rd = csv.DictReader(f, delimiter="\t")
        missing = [c for c in COLS if c not in (rd.fieldnames or [])]
        if missing:
            print(f"ERROR: missing columns {missing} in {args.tsv}", file=sys.stderr)
            return 2
        for r in rd:
            if args.settle is not None:
                ts = fnum(r.get("t_settle"))
                if ts is None or ts < args.settle[0] or ts > args.settle[1]:
                    continue
            rows.append(r)

    gpu = [v for v in (fnum(r.get("ar_gpu_ms")) for r in rows) if v is not None]
    tail = [v for v in (fnum(r.get("ar_tail_ms")) for r in rows) if v is not None]
    both = [
        (fnum(r.get("ar_gpu_ms")), fnum(r.get("ar_tail_ms")))
        for r in rows
        if fnum(r.get("ar_gpu_ms")) is not None and fnum(r.get("ar_tail_ms")) is not None
    ]
    sums = [a + b for a, b in both]
    cpu = [v for v in (fnum(r.get("cpu_interval_ms")) for r in rows) if v is not None]
    valid = len(both)
    invalid = len(rows) - valid

    span = ""
    if rows:
        tss = [fnum(r.get("t_settle")) for r in rows]
        tss = [t for t in tss if t is not None]
        if tss:
            span = f", t_settle={min(tss):.2f}..{max(tss):.2f}s"
    sel = ""
    if args.settle is not None:
        sel = f" [--settle {args.settle[0]} {args.settle[1]}]"
    print(f"=== {args.tsv}{sel} ===")
    print(f"  行数 总={len(rows)} 有效={valid} 无效={invalid}{span}")
    stats(gpu, "ar_gpu_ms")
    stats(tail, "ar_tail_ms")
    stats(sums, "ar_gpu+ar_tail")
    stats(cpu, "cpu_interval_ms")
    over5 = sum(1 for s in sums if s > 5.0)
    print(f"  两者之和 > 5.0 ms 的行数: {over5} / {valid}")
    print("  派发组合 (kind, gx, gy, gz, ei_max) 计数:")
    combos = Counter(
        (
            (r.get("kind") or "").strip(),
            (r.get("gx") or "").strip(),
            (r.get("gy") or "").strip(),
            (r.get("gz") or "").strip(),
            (r.get("ei_max") or "").strip(),
        )
        for r in rows
    )
    if not combos:
        print("    (无)")
    for (kind, gx, gy, gz, eim), n in combos.most_common():
        print(f"    kind={kind or '-'} gx={gx or '-'} gy={gy or '-'} gz={gz or '-'} ei_max={eim or '-'} : {n} 行")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
