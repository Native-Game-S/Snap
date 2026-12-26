"""Summarise `GTA6_VRAM_LEDGER=1` output for one or more run directories.

Usage:
    python tools/bench/analyze_vram_ledger.py <run_dir> [<run_dir> ...]

Per run: table A (closest rows to t_anc 0/6/12 and t_settle 10/30), table B (per-category growth
from t_anc 0 to 12), table C (top groups from the set30 snapshot, else exit). With more than one
run it also prints one summary row per run.

Run directories come from `run_teleport_run.ps1 -VramLedger 1`: they contain `vram_ledger.tsv`,
`vram_top_items.tsv`, `vram_top_groups.tsv`, `gta6pc.log` and `gta6_native.log`.
"""

import csv
import os
import re
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from tally_ar_ab import spawn_of  # noqa: E402  (single source of truth for the spawn label)

CATS = [
    "big0_buf",
    "big0_heap",
    "buf_slab",
    "buf_ded",
    "desc_null_backing",
    "diag",
    "dxr_rtas",
    "img_rt_ds_uav",
    "img_default",
    "img_companion",
    "img_init",
    "img_readback",
    "memsup_buf",
    "warp_prewarm",
    "tex_upload",
    "tex_placed_heap",
    "tex_tile_heap",
    "tex_committed",
    "desc_heap",
    "swapchain",
    "pso",
    "unknown_heap",
]

ANC_TARGETS = [0.0, 6.0, 12.0]
SET_TARGETS = [10.0, 30.0]


def read_text(path):
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            return f.read()
    except OSError:
        return ""


def fnum(v):
    v = (v or "").strip()
    if v == "":
        return None
    try:
        return float(v)
    except ValueError:
        return None


def load_rows(run_dir):
    path = os.path.join(run_dir, "vram_ledger.tsv")
    if not os.path.exists(path):
        print("缺 vram_ledger.tsv")
        return None
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            rows = list(csv.DictReader(f, delimiter="\t"))
    except OSError:
        print("缺 vram_ledger.tsv")
        return None
    if not rows:
        print("缺 vram_ledger.tsv")
        return None
    return rows


def closest_row(rows, col, target):
    best = None
    best_d = None
    for r in rows:
        t = fnum(r.get(col))
        if t is None:
            continue
        d = abs(t - target)
        if best_d is None or d < best_d:
            best, best_d = r, d
    return best


def fmt(v, prec=1, dash="-"):
    return dash if v is None else f"{v:.{prec}f}"


def table_a(name, rows):
    print(f"--- 表 A: {name} 关键时刻（各取最接近的一行） ---")
    moments = [("t_anc", t, f"anc{int(t)}") for t in ANC_TARGETS]
    moments += [("t_settle", t, f"set{int(t)}") for t in SET_TARGETS]
    sel = []
    for col, target, tag in moments:
        r = closest_row(rows, col, target)
        if r is None:
            continue
        sel.append((tag, target, r))
    if not sel:
        print("   （没有任何 t_anc / t_settle 采样）")
        return
    big_cats = []
    for c in CATS:
        mx = 0.0
        for r in rows:
            v = fnum(r.get(f"{c}_local_mb"))
            if v is not None and v > mx:
                mx = v
        if mx >= 50.0:
            big_cats.append(c)
    header = ["时刻", "实际t", "dxgi_local", "budget", "ledger_local", "unattributed"] + big_cats + ["pso_live"]
    print("  " + "\t".join(header))
    for tag, target, r in sel:
        line = [
            tag,
            f"{fnum(r.get('t_anc' if tag.startswith('anc') else 't_settle')) or 0:.2f}",
            fmt(fnum(r.get("dxgi_local_mb"))),
            fmt(fnum(r.get("dxgi_budget_mb"))),
            fmt(fnum(r.get("ledger_local_mb"))),
            fmt(fnum(r.get("unattributed_local_mb"))),
        ]
        line += [fmt(fnum(r.get(f"{c}_local_mb"))) for c in big_cats]
        line.append(r.get("pso_live", "-").strip() or "-")
        print("  " + "\t".join(line))


def table_b(name, rows, top=15):
    r0 = closest_row(rows, "t_anc", 0.0)
    r12 = closest_row(rows, "t_anc", 12.0)
    if r0 is None or r12 is None:
        print(f"--- 表 B: {name} （缺少 t_anc 0 或 12 的采样） ---")
        return
    print(f"--- 表 B: {name} t_anc 0→12 秒各类别增长（>0 才列，按增长量降序） ---")
    growth = []
    for c in CATS:
        a = fnum(r0.get(f"{c}_local_mb")) or 0.0
        b = fnum(r12.get(f"{c}_local_mb")) or 0.0
        growth.append((c, b - a))
    growth.sort(key=lambda kv: kv[1], reverse=True)
    tot = 0.0
    shown = 0
    for c, g in growth:
        if g <= 0.0:
            continue
        print(f"  {c:<18} +{g:8.1f} MB")
        tot += g
        shown += 1
        if shown >= top:
            break
    print(f"  {'合计':<18} +{tot:8.1f} MB")
    a = fnum(r0.get("ledger_local_mb")) or 0.0
    b = fnum(r12.get("ledger_local_mb")) or 0.0
    da = fnum(r0.get("dxgi_local_mb"))
    db = fnum(r12.get("dxgi_local_mb"))
    print(f"  ledger_local {a:.1f} → {b:.1f} MB；dxgi_local {fmt(da)} → {fmt(db)} MB")


def table_c(name, run_dir):
    path = os.path.join(run_dir, "vram_top_groups.tsv")
    if not os.path.exists(path):
        print(f"--- 表 C: {name} （缺 vram_top_groups.tsv） ---")
        return
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            rows = list(csv.DictReader(f, delimiter="\t"))
    except OSError:
        print(f"--- 表 C: {name} （缺 vram_top_groups.tsv） ---")
        return
    snaps = sorted({(r.get("snap") or "").strip() for r in rows})
    use = "set30" if "set30" in snaps else ("exit" if "exit" in snaps else (snaps[-1] if snaps else ""))
    sel = [r for r in rows if (r.get("snap") or "").strip() == use]
    sel.sort(key=lambda r: fnum(r.get("total_mb")) or 0.0, reverse=True)
    print(f"--- 表 C: {name} 快照 {use} 前 20 组 ---")
    print("  cat\tdim\tw\th\tdoa\tmips\tfmt\tflags\tcount\ttotal_mb")
    for r in sel[:20]:
        print(
            "  "
            + "\t".join(
                [
                    (r.get("cat") or "").strip(),
                    (r.get("dim") or "").strip(),
                    (r.get("w") or "").strip(),
                    (r.get("h") or "").strip(),
                    (r.get("depth_or_array") or "").strip(),
                    (r.get("mips") or "").strip(),
                    (r.get("fmt") or "").strip(),
                    (r.get("res_flags") or "").strip(),
                    (r.get("count") or "").strip(),
                    fmt(fnum(r.get("total_mb")), 1),
                ]
            )
        )


def destination(plat_txt):
    m = re.search(r"\[TELEPORT_INIT\] loaded preset '([^']+)'", plat_txt)
    return m.group(1) if m else "-"


def ar_slow(nat_txt):
    return "是" if "DIAG_AR_TRIGGER type=AR" in nat_txt else "否"


def summary_row(name, run_dir, rows):
    plat = read_text(os.path.join(run_dir, "gta6pc.log"))
    nat = read_text(os.path.join(run_dir, "gta6_native.log"))
    dest = destination(plat)
    spawn = spawn_of(plat)
    slow = ar_slow(nat)
    # max dxgi_local within t_anc 0..12 (+ the ledger numbers at that same sample)
    best = None
    for r in rows:
        t = fnum(r.get("t_anc"))
        v = fnum(r.get("dxgi_local_mb"))
        if t is None or v is None or t < 0.0 or t > 12.0:
            continue
        if best is None or v > fnum(best.get("dxgi_local_mb")):
            best = r
    pso30 = "-"
    for r in rows:
        if (r.get("pso_live") or "").strip() == "":
            continue
        ts = fnum(r.get("t_settle"))
        if ts is not None and ts >= 30.0:
            pso30 = r.get("pso_live").strip()
            break
    return [
        name,
        dest,
        spawn,
        slow,
        fmt(fnum(best.get("dxgi_local_mb")) if best else None),
        fmt(fnum(best.get("dxgi_budget_mb")) if best else None),
        fmt(fnum(best.get("ledger_local_mb")) if best else None),
        fmt(fnum(best.get("unattributed_local_mb")) if best else None),
        pso30,
    ]


def main(argv):
    if not argv:
        print("usage: analyze_vram_ledger.py <run_dir> [<run_dir> ...]", file=sys.stderr)
        return 2
    summ = []
    for run_dir in argv:
        name = os.path.basename(os.path.normpath(run_dir))
        print("=" * 78)
        print(f"运行 {name}  ({run_dir})")
        rows = load_rows(run_dir)
        if rows is None:
            continue
        plat = read_text(os.path.join(run_dir, "gta6pc.log"))
        nat = read_text(os.path.join(run_dir, "gta6_native.log"))
        print(f"  目的地={destination(plat)}  出生点={spawn_of(plat)}  AR变慢={ar_slow(nat)}  采样行={len(rows)}")
        table_a(name, rows)
        table_b(name, rows)
        table_c(name, run_dir)
        summ.append(summary_row(name, run_dir, rows))
    if len(summ) > 1:
        print()
        print("=== 汇总 ===")
        print(
            "运行              目的地       出生点     AR变慢  anc0-12本地max  budget  ledger_local  unattributed  set30_pso"
        )
        for r in summ:
            print(
                f"{r[0]:<17} {r[1]:<12} {r[2]:<9} {r[3]:<5}  {r[4]:>12}  {r[5]:>7}  {r[6]:>11}  {r[7]:>11}  {r[8]:>8}"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
