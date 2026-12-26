import csv
import math
import sys
import numpy as np


def analyze_tsv(tsv_path: str, t0: float, t1: float, label: str, use_settle: bool = False) -> dict:
    rows = []
    with open(tsv_path, "r", encoding="utf-8") as f:
        rd = csv.DictReader(f, delimiter="\t")
        for r in rd:
            if use_settle:
                raw = (r.get("t_settle_sec") or "").strip()
                if raw == "":
                    continue
                t = float(raw)
            else:
                t = float(r["t_anc_sec"])
            ms = float(r["frame_ms"])
            fr = int(r["frame"])
            if t0 <= t <= t1:
                rows.append((fr, t, ms))
    if not rows:
        return {"label": label, "n": 0}

    dts = np.array([r[2] for r in rows], dtype=np.float64)
    n = len(dts)
    sum_ms = float(dts.sum())
    mean_ms = float(dts.mean())
    fps = 1000.0 / mean_ms if mean_ms > 0 else 0.0
    p50 = float(np.percentile(dts, 50))
    p90 = float(np.percentile(dts, 90))
    p99 = float(np.percentile(dts, 99))
    min_ms = float(dts.min())
    max_ms = float(dts.max())

    desc_sorted = np.sort(dts)[::-1]
    k1 = max(1, min(n, math.ceil(n * 0.01)))
    k01 = max(1, min(n, math.ceil(n * 0.001)))
    low1_ms = float(desc_sorted[:k1].mean())
    low01_ms = float(desc_sorted[:k01].mean())

    thresholds = [16.7, 20.0, 25.0, 33.3, 50.0]
    gt = {}
    for th in thresholds:
        c = int((dts > th).sum())
        gt[th] = (c, 100.0 * c / n)

    at_or_below_16_7 = int((dts <= 16.7).sum())
    near_60cap = int(((dts >= 16.3) & (dts <= 17.0)).sum())

    res = {
        "label": label,
        "tsv": tsv_path,
        "t0": rows[0][1],
        "t1": rows[-1][1],
        "f0": rows[0][0],
        "f1": rows[-1][0],
        "n": n,
        "sum_ms": sum_ms,
        "mean_ms": mean_ms,
        "fps": fps,
        "min_ms": min_ms,
        "p50": p50,
        "p90": p90,
        "p99": p99,
        "k1": k1,
        "low1_ms": low1_ms,
        "low1_fps": 1000.0 / low1_ms,
        "k01": k01,
        "low01_ms": low01_ms,
        "low01_fps": 1000.0 / low01_ms,
        "max_ms": max_ms,
        "gt": gt,
        "le_16_7": (at_or_below_16_7, 100.0 * at_or_below_16_7 / n),
        "near_60cap_16_3_to_17_0": (near_60cap, 100.0 * near_60cap / n),
    }
    return res


def print_res(r: dict) -> None:
    print(f"=== {r['label']} ({r.get('f0')}..{r.get('f1')}, t={r.get('t0'):.3f}..{r.get('t1'):.3f}s, n={r['n']}) ===")
    print(
        f"  mean={r['mean_ms']:.2f} ms ({r['fps']:.2f} fps) | min={r['min_ms']:.2f} | p50={r['p50']:.2f} | p90={r['p90']:.2f} | p99={r['p99']:.2f}"
    )
    print(
        f"  1% low (worst {r['k1']}f)={r['low1_ms']:.2f} ms ({r['low1_fps']:.2f} fps) | 0.1% low (worst {r['k01']}f)={r['low01_ms']:.2f} ms ({r['low01_fps']:.2f} fps) | max={r['max_ms']:.2f} ms"
    )
    for th, (c, pct) in r["gt"].items():
        print(f"  > {th:4.1f} ms : {c:4d} / {r['n']} ({pct:5.2f}%)")
    c_le, p_le = r["le_16_7"]
    c_cap, p_cap = r["near_60cap_16_3_to_17_0"]
    print(f"  <= 16.7 ms: {c_le:4d} / {r['n']} ({p_le:5.2f}%) | in [16.3..17.0]ms band: {c_cap:4d} ({p_cap:5.2f}%)")


if __name__ == "__main__":
    use_settle = "--settle" in sys.argv[1:]
    argv = [a for a in sys.argv[1:] if a != "--settle"]
    if len(argv) < 3:
        print(
            "usage: analyze_frame_times.py <frame_times_3d.tsv> <t0> <t1> [label] [--settle]",
            file=sys.stderr,
        )
        sys.exit(2)
    p = argv[0]
    t0 = float(argv[1])
    t1 = float(argv[2])
    lbl = argv[3] if len(argv) > 3 else p
    print_res(analyze_tsv(p, t0, t1, lbl, use_settle=use_settle))
