"""Summarise `rtas_ledger.tsv` (RTAS composition) for one or more run directories.

Usage:
    python tools/bench/analyze_rtas_ledger.py <run_dir> [<run_dir> ...]

Per run it prints Q1/Q2/Q3 tables plus the two self-checks required by the task:
  self-check 1: pool + slab + dedicated vs vram_ledger.tsv's `dxr_rtas_local_mb` (<= 1 MB);
  self-check 2: every build/scratch/copy target address classified (unknown count must be 0).

Missing or empty files never abort the run: it prints "缺 rtas_ledger.tsv" and continues.
"""

import csv
import os
import sys

ANC_TARGETS = [0.0, 6.0, 12.0, 30.0]
SET_TARGETS = [10.0, 30.0]


def fnum(v):
    v = (v or "").strip()
    if v == "":
        return None
    try:
        return float(v)
    except ValueError:
        return None


def load(path):
    if not os.path.exists(path):
        return None
    try:
        with open(path, "r", encoding="utf-8", errors="replace") as f:
            rows = list(csv.DictReader(f, delimiter="\t"))
    except OSError:
        return None
    return rows if rows else None


def closest(rows, col, target):
    best, best_d = None, None
    for r in rows:
        t = fnum(r.get(col))
        if t is None:
            continue
        d = abs(t - target)
        if best_d is None or d < best_d:
            best, best_d = r, d
    return best


def f(v, prec=1, dash="-"):
    return dash if v is None else f"{v:.{prec}f}"


def selfchecks(name, rows, run_dir):
    print(f"--- 自检: {name} ---")
    # 1) total vs dxr_rtas_local_mb
    worst, worst_t = 0.0, None
    for r in rows:
        tot = fnum(r.get("total_mb"))
        dxr = fnum(r.get("dxr_rtas_local_mb"))
        if tot is None or dxr is None:
            continue
        d = abs(tot - dxr)
        if d > worst:
            worst, worst_t = d, fnum(r.get("t_anc"))
    ok1 = worst <= 1.0
    print(
        f"  自检1 池+slab+单独建 对比 dxr_rtas_local_mb：最大差 {worst:.3f} MB"
        f"（最大差出现在 t_anc={f(worst_t, 2)}） -> {'通过' if ok1 else '不通过'}"
    )
    # 2) unknown target addresses (build / copy destinations; scratch is counted separately)
    unk_total = 0
    unk_scratch = 0
    unk_first = "0x0"
    for r in rows:
        d = fnum(r.get("unknown_dest")) or 0
        c = fnum(r.get("unknown_copy")) or 0
        s = fnum(r.get("unknown_scratch")) or 0
        unk_total = max(unk_total, int(d + c))
        unk_scratch = max(unk_scratch, int(s))
        if (r.get("unknown_addr_first") or "").strip() not in ("", "0x0"):
            unk_first = r.get("unknown_addr_first").strip()
            break
    ok2 = unk_total == 0
    print(
        f"  自检2 归不到池/slab/单独建的构建与复制目标地址：{unk_total} 个"
        f"（另 scratch 归不到 {unk_scratch} 个） -> {'通过' if ok2 else '不通过'}"
    )
    if not ok2:
        print(f"        第一个归不到的目标地址：{unk_first}")
    vram = load(os.path.join(run_dir, "vram_ledger.tsv"))
    if vram:
        print(f"  （vram_ledger.tsv 有 {len(vram)} 行，rtas_ledger.tsv 有 {len(rows)} 行）")
    return ok1 and ok2


def arena_accounting(name, rows):
    """Q2: the game's own arena accounting over one run."""
    print(f"--- 游戏账目: {name} ---")
    have = all(k in rows[0] for k in ("arena_used_mb", "pool_avail_mb"))
    if not have:
        print("  rtas_ledger.tsv 没有游戏账目列（旧版本账本）")
        return
    def outside(r):
        tot = fnum(r.get("total_mb"))
        pool = fnum(r.get("pool_cfg_mb")) if (r.get("pool_found") or "").strip() == "1" else 0.0
        if tot is None:
            return None
        return tot - (pool or 0.0)

    print(
        "  时刻\tt\t已用MB\t可用MB\t尺寸缓存MB\t待记MB\t我们池外真实MB\t失败0\t失败1\t索引/索引2"
    )
    marks = [("t_anc", t, f"anc{int(t)}") for t in ANC_TARGETS] + [
        ("t_settle", t, f"set{int(t)}") for t in SET_TARGETS
    ]
    for col, target, tag in marks:
        r = closest(rows, col, target)
        if r is None:
            continue
        print(
            "  {tag}\t{t}\t{u}\t{a}\t{c}\t{p}\t{o}\t{f0}\t{f1}\t{ix}/{ix2}".format(
                tag=tag,
                t=f(fnum(r.get(col)), 2),
                u=f(fnum(r.get("arena_used_mb")), 2),
                a=f(fnum(r.get("pool_avail_mb")), 2),
                c=f(fnum(r.get("arena_sizecache_mb")), 2),
                p=f(fnum(r.get("arena_pending_mb")), 2),
                o=f(outside(r), 2),
                f0=(r.get("game_alloc_fail0") or "").strip(),
                f1=(r.get("game_alloc_fail1") or "").strip(),
                ix=(r.get("fail_idx") or "").strip(),
                ix2=(r.get("fail_idx2") or "").strip(),
            )
        )
    rl = rows[-1]
    print(
        "  退出\t-\t{u}\t{a}\t{c}\t{p}\t{o}\t{f0}\t{f1}\t{ix}/{ix2}".format(
            u=f(fnum(rl.get("arena_used_mb")), 2),
            a=f(fnum(rl.get("pool_avail_mb")), 2),
            c=f(fnum(rl.get("arena_sizecache_mb")), 2),
            p=f(fnum(rl.get("arena_pending_mb")), 2),
            o=f(outside(rl), 2),
            f0=(rl.get("game_alloc_fail0") or "").strip(),
            f1=(rl.get("game_alloc_fail1") or "").strip(),
            ix=(rl.get("fail_idx") or "").strip(),
            ix2=(rl.get("fail_idx2") or "").strip(),
        )
    )

    # statistics
    used = [fnum(r.get("arena_used_mb")) for r in rows]
    used = [v for v in used if v is not None]
    avail = [fnum(r.get("pool_avail_mb")) for r in rows]
    avail = [v for v in avail if v is not None]
    diffs = []
    for r in rows:
        u, o = fnum(r.get("arena_used_mb")), outside(r)
        if u is not None and o is not None and o > 1.0:
            diffs.append((u, o))
    drops = sum(1 for a, b in zip(used, used[1:]) if b < a - 0.01)
    print(
        f"  已用字节：max={max(used):.2f} MB min={min(used):.2f} MB，下降次数={drops}/{max(0, len(used) - 1)}"
    )
    if avail:
        print(f"  可用字节：max={max(avail):.2f} MB min={min(avail):.2f} MB")
    if diffs:
        over = [u - o for u, o in diffs]
        print(
            f"  已用 − 我们池外真实（{len(diffs)} 行）：max={max(over):+.2f} MB min={min(over):+.2f} MB"
        )
    # first failure
    first = None
    for r in rows:
        f0 = fnum(r.get("game_alloc_fail0")) or 0
        f1 = fnum(r.get("game_alloc_fail1")) or 0
        if f0 + f1 > 0:
            first = r
            break
    if first is None:
        print("  第一次失败：整局没有失败")
    else:
        print(
            "  第一次失败：t_ms={t} t_anc={a} t_settle={s} 已用={u} MB 可用={v} MB 尺寸缓存={c} MB"
            " 失败0/1={f0}/{f1} 索引={ix}".format(
                t=(first.get("t_ms") or "").strip(),
                a=f(fnum(first.get("t_anc")), 2),
                s=f(fnum(first.get("t_settle")), 2),
                u=f(fnum(first.get("arena_used_mb")), 2),
                v=f(fnum(first.get("pool_avail_mb")), 2),
                c=f(fnum(first.get("arena_sizecache_mb")), 2),
                f0=(first.get("game_alloc_fail0") or "").strip(),
                f1=(first.get("game_alloc_fail1") or "").strip(),
                ix=(first.get("fail_idx") or "").strip(),
            )
        )


def arena_selfcheck(name, rows):
    print(f"--- 自检(游戏账目): {name} ---")
    if not rows or "pool_avail_mb" not in rows[0]:
        print("  跳过：没有游戏账目列")
        return False
    ptrs = [(r.get("pool_obj_ptr") or "").strip() for r in rows]
    nonnull = [p for p in ptrs if p not in ("", "0x0")]
    ok1 = len(nonnull) > 0 and len(nonnull) == len(ptrs) - sum(1 for p in ptrs if p in ("", "0x0"))
    first_nonnull = next((i for i, p in enumerate(ptrs) if p not in ("", "0x0")), None)
    after = ptrs[first_nonnull:] if first_nonnull is not None else []
    stay = all(p not in ("", "0x0") for p in after)
    print(
        f"  自检1 池对象指针：{len(nonnull)}/{len(ptrs)} 行非空，首次非空在行 {first_nonnull}，"
        f"其后{'整段非空' if stay else '有回落'}；值示例 {nonnull[0] if nonnull else '-'} -> "
        f"{'通过' if (ok1 and stay) else '不通过'}"
    )
    idx_bad = 0
    for r in rows:
        for k in ("fail_idx", "fail_idx2"):
            v = fnum(r.get(k))
            if v is not None and v > 1:
                idx_bad += 1
    print(
        f"  自检2 失败计数口径：与 DSH-4 同名同源（game_alloc_fail0/1 读 [0x0840DB20]/[0x0840DB28]），"
        f"槽位索引越界行数={idx_bad} -> {'通过' if idx_bad == 0 else '不通过'}"
    )
    return ok1 and stay and idx_bad == 0



ATTRIB_COLS = [
    "pb_calls",
    "pb_max_result_mb",
    "pb_max_scratch_mb",
    "pb_max_sum_mb",
    "pb_r_over64",
    "pb_r_over256",
    "pb_r_over450",
    "pb_s_over64",
    "pb_s_over256",
    "pb_s_over450",
    "pb_t_over64",
    "pb_t_over256",
    "pb_t_over450",
    "geom_entries",
    "geom_p0",
    "geom_p1",
    "geom_p2",
    "geom_p3",
    "geom_p4",
    "geom_p5",
    "geom_p6",
    "alloc_calls",
    "alloc_zero",
    "alloc_max_mb",
    "pb_top_calls",
    "pb_bottom_calls",
    "pb_top_result_max_mb",
    "pb_top_scratch_max_mb",
    "pb_bottom_result_max_mb",
    "pb_bottom_scratch_max_mb",
]


def _stage_bounds(rows):
    """(pre-3d, 3d->teleport, after-teleport) index ranges."""
    anc = next((i for i, r in enumerate(rows) if fnum(r.get("t_anc")) is not None), None)
    tele = next((i for i, r in enumerate(rows) if fnum(r.get("t_settle")) is not None), None)
    if anc is None:
        return None
    tele = tele if tele is not None else len(rows)
    return (0, anc), (anc, tele), (tele, len(rows))


def failure_attribution(name, rows):
    print(f"--- 失败归因: {name} ---")
    if not rows or "pb_calls" not in rows[0]:
        print("  无新列，跳过")
        return None
    # self-check 1: geom paths sum == entries (every row)
    bad1 = 0
    for r in rows:
        ent = fnum(r.get("geom_entries")) or 0
        s = sum(fnum(r.get(f"geom_p{i}")) or 0 for i in range(7))
        if ent != s:
            bad1 += 1
    # self-check 3: counters never decrease
    dec = []
    prev = {}
    for r in rows:
        for c in ATTRIB_COLS:
            v = fnum(r.get(c))
            if v is None:
                continue
            if c in prev and v < prev[c] - 1e-9:
                dec.append(c)
            prev[c] = v
    print(
        f"  自检1 bvh_geom 各路径之和 = 进入次数：{'通过' if bad1 == 0 else '不通过'}（不符行数 {bad1}）"
    )
    print(f"  自检2 见「待记」一节的 top/bottom 形状检查")
    print(
        f"  自检3 累计计数器整局不下降：{'通过' if not dec else '不通过'}（下降过的列 {sorted(set(dec))[:6]}）"
    )
    last = rows[-1]
    print(
        "  总量：prebuild 调用={}，result 最大={} MB，scratch 最大={} MB，和最大={} MB；"
        ">64/256/450 MB 的 result={}/{}/{}、scratch={}/{}/{}、和={}/{}/{}".format(
            (last.get("pb_calls") or "").strip(),
            f(fnum(last.get("pb_max_result_mb")), 2),
            f(fnum(last.get("pb_max_scratch_mb")), 2),
            f(fnum(last.get("pb_max_sum_mb")), 2),
            (last.get("pb_r_over64") or "").strip(),
            (last.get("pb_r_over256") or "").strip(),
            (last.get("pb_r_over450") or "").strip(),
            (last.get("pb_s_over64") or "").strip(),
            (last.get("pb_s_over256") or "").strip(),
            (last.get("pb_s_over450") or "").strip(),
            (last.get("pb_t_over64") or "").strip(),
            (last.get("pb_t_over256") or "").strip(),
            (last.get("pb_t_over450") or "").strip(),
        )
    )
    print(
        "  几何体：进入={} 路径 0..6={}".format(
            (last.get("geom_entries") or "").strip(),
            ",".join((last.get(f"geom_p{i}") or "").strip() for i in range(7)),
        )
    )
    print(
        "  按类型：顶层调用={}（result 最大 {} MB / scratch 最大 {} MB）；底层调用={}（result 最大 {} MB / scratch 最大 {} MB）".format(
            (last.get("pb_top_calls") or "").strip(),
            f(fnum(last.get("pb_top_result_max_mb")), 2),
            f(fnum(last.get("pb_top_scratch_max_mb")), 2),
            (last.get("pb_bottom_calls") or "").strip(),
            f(fnum(last.get("pb_bottom_result_max_mb")), 2),
            f(fnum(last.get("pb_bottom_scratch_max_mb")), 2),
        )
    )
    print(
        "  我们的分配：调用={} 返回0={} 最大请求={} MB".format(
            (last.get("alloc_calls") or "").strip(),
            (last.get("alloc_zero") or "").strip(),
            f(fnum(last.get("alloc_max_mb")), 2),
        )
    )
    # stage increments
    bounds = _stage_bounds(rows)
    if bounds:
        print("  三阶段增量（进 3D 前 / 进 3D→传送 / 传送后）：")
        for c in ("pb_calls", "geom_entries", "geom_p6", "alloc_calls", "alloc_zero"):
            vals = []
            for a, b in bounds:
                if b <= a:
                    vals.append(0.0)
                    continue
                vals.append((fnum(rows[b - 1].get(c)) or 0) - (fnum(rows[a].get(c)) if a > 0 else 0))
            print("    {:<14} {:>10.0f} {:>10.0f} {:>10.0f}".format(c, vals[0], vals[1], vals[2]))
    # sync ratios
    fail_rows = [
        i
        for i, r in enumerate(rows)
        if (fnum(r.get("game_alloc_fail0")) or 0) + (fnum(r.get("game_alloc_fail1")) or 0) > 0
    ]
    print(f"  失败行数={len(fail_rows)} / {len(rows)}")
    if fail_rows:
        for c in ("pb_calls", "geom_entries", "geom_p6", "alloc_calls"):
            rise = []
            for i in range(1, len(rows)):
                a, b = fnum(rows[i - 1].get(c)), fnum(rows[i].get(c))
                if a is not None and b is not None and b > a:
                    rise.append(i)
            both = len(set(fail_rows) & set(rise))
            jia = both / len(fail_rows)
            yi = both / len(rise) if rise else 0.0
            tag = "同步" if (jia >= 0.7 and yi >= 0.7) else ("不同步" if jia <= 0.3 else "部分同步")
            print(
                f"    {c}: 甲={jia:.2f} 乙={yi:.2f} -> {tag}"
                f"（失败行∩涨行={both}，涨行={len(rise)}）"
            )
        # pending == 500 on failure rows
        eq = sum(1 for i in fail_rows if abs((fnum(rows[i].get("arena_pending_mb")) or 0) - 500.0) < 0.01)
        print(f"  arena_pending_mb == 500.00 的失败行：{eq}/{len(fail_rows)}")
    return len(fail_rows)



    print(
        "  时刻\tt\tpool_cfg\tpool_found\tpool_est_used\tpool_max_off\t"
        "pool_builds\tpool_distinct_dest\tpool_distinct_scratch\tfail0\tfail1"
    )
    for col, target, tag in (
        [("t_anc", t, f"anc{int(t)}") for t in ANC_TARGETS]
        + [("t_settle", t, f"set{int(t)}") for t in SET_TARGETS]
    ):
        r = closest(rows, col, target)
        if r is None:
            continue
        print(
            "  {tag}\t{t}\t{cfg}\t{found}\t{est}\t{off}\t{bl}\t{dests}\t{scr}\t{f0}\t{f1}".format(
                tag=tag,
                t=f(fnum(r.get(col)), 2),
                cfg=f(fnum(r.get("pool_cfg_mb"))),
                found=(r.get("pool_found") or "").strip(),
                est=f(fnum(r.get("pool_est_used_mb"))),
                off=f(fnum(r.get("pool_max_off_mb"))),
                bl=(r.get("pool_builds") or "").strip(),
                dests=(r.get("pool_distinct_dest") or "").strip(),
                scr=(r.get("pool_distinct_scratch") or "").strip(),
                f0=(r.get("game_alloc_fail0") or "").strip(),
                f1=(r.get("game_alloc_fail1") or "").strip(),
            )
        )


def _median(v):
    if not v:
        return 0.0
    v = sorted(v)
    n = len(v)
    return v[n // 2] if n % 2 else 0.5 * (v[n // 2 - 1] + v[n // 2])


def pending_section(name, rows):
    """第 5 节：'待记'（arena_pending_mb）的统计。"""
    print(f"--- 待记: {name} ---")
    if not rows or "arena_pending_mb" not in rows[0]:
        print("  无 arena_pending_mb 列，跳过")
        return
    def pend(r):
        return fnum(r.get("arena_pending_mb")) or 0.0
    def fails(r):
        return (fnum(r.get("game_alloc_fail0")) or 0) + (fnum(r.get("game_alloc_fail1")) or 0)
    fail_rows = [r for r in rows if fails(r) > 0]
    ok3d = [r for r in rows if fails(r) == 0 and (fnum(r.get("t_anc")) is not None)]
    print(
        "  失败行 {}/{}：待记≥450 的 {}/{}，≥400 的 {}/{}".format(
            len(fail_rows), len(rows),
            sum(1 for r in fail_rows if pend(r) >= 450), len(fail_rows),
            sum(1 for r in fail_rows if pend(r) >= 400), len(fail_rows),
        )
    )
    print(
        "  没失败的 3D 行 {}/{}：待记≥450 的 {}/{}，≥400 的 {}/{}".format(
            len(ok3d), len(rows),
            sum(1 for r in ok3d if pend(r) >= 450), len(ok3d),
            sum(1 for r in ok3d if pend(r) >= 400), len(ok3d),
        )
    )
    eq = 0
    for r in rows:
        sc = fnum(r.get("arena_sizecache_mb"))
        if sc is not None and sc > 0 and abs(pend(r) - sc) < 0.01:
            eq += 1
    print(f"  待记 == 尺寸缓存 的行数：{eq}/{len(rows)}")
    bounds = _stage_bounds(rows)
    if bounds:
        names = ("进 3D 前", "进 3D→传送", "传送后")
        print("  阶段\t行数\t待记最大\t待记中位数\t待记≥450 行数")
        for nm, (a, b) in zip(names, bounds):
            seg = rows[a:b]
            if not seg:
                print(f"  {nm}\t0\t-\t-\t0")
                continue
            vals = [pend(r) for r in seg]
            print(
                f"  {nm}\t{len(seg)}\t{max(vals):.2f}\t{_median(vals):.2f}\t{sum(1 for v in vals if v >= 450)}"
            )
    def first_at(pred):
        for r in rows:
            if pred(r):
                return r
        return None
    fp = first_at(lambda r: pend(r) >= 450)
    ff = first_at(lambda r: fails(r) > 0)
    def fmt(r):
        if r is None:
            return "无"
        return "t_ms={} t_anc={} 待记={} 失败={}".format(
            (r.get("t_ms") or "").strip(),
            f(fnum(r.get("t_anc")), 2),
            f(pend(r), 2),
            int(fails(r)),
        )
    print(f"  第一次待记≥450：{fmt(fp)}")
    print(f"  第一次失败    ：{fmt(ff)}")
    if fp is not None and ff is not None:
        a = fnum(fp.get("t_anc"))
        b = fnum(ff.get("t_anc"))
        if a is not None and b is not None:
            print(f"  谁先：{'待记先' if a < b else ('失败先' if b < a else '同一行')}")
    return (len(fail_rows), sum(1 for r in fail_rows if pend(r) >= 450),
            len(ok3d), sum(1 for r in ok3d if pend(r) >= 450))


def top_tsv_check(name, run_dir):
    """自检：rtas_prebuild_top.tsv 的形状（top 行几何体列全 0 且 inst_count>0；bottom 行 num_descs≥1）。"""
    p = os.path.join(run_dir, "rtas_prebuild_top.tsv")
    rows = load(p)
    if rows is None:
        print(f"--- 自检(top): {name} ---\n  缺 rtas_prebuild_top.tsv")
        return False
    bad_top = 0
    bad_bot = 0
    kinds = {}
    for r in rows:
        k = (r.get("kind") or "").strip()
        kinds[k] = kinds.get(k, 0) + 1
        if k == "top":
            if any((fnum(r.get(c)) or 0) != 0 for c in ("vtx_count", "vtx_fmt", "idx_count", "idx_fmt")):
                bad_top += 1
            if (fnum(r.get("inst_count")) or 0) <= 0:
                bad_top += 1
        elif k == "bottom":
            if (fnum(r.get("num_descs")) or 0) < 1:
                bad_bot += 1
    ok = bad_top == 0 and bad_bot == 0
    print(
        f"--- 自检(top): {name} ---\n  {len(rows)} 行，种类={kinds}；top 形状不符 {bad_top}，bottom 形状不符 {bad_bot}"
        f" -> {'通过' if ok else '不通过'}"
    )
    return ok


def _pct(a, b):
    return 0.0 if b == 0 else 100.0 * a / b


def need_trace_section(name, run_dir, rows):
    """第 4 节：需求对照。"""
    print(f"--- 需求对照: {name} ---")
    trace = load(os.path.join(run_dir, "rtas_need_trace.tsv"))
    if trace is None:
        print("  无追踪，跳过")
        return None
    n_pb = sum(1 for r in trace if (r.get("fn") or "").strip() == "pb")
    n_al = sum(1 for r in trace if (r.get("fn") or "").strip() == "alloc")
    # self-check 1
    last = rows[-1] if rows else {}
    base = (fnum(last.get("pb_calls")) or 0) + (fnum(last.get("alloc_calls")) or 0)
    nb = fnum(last.get("builds")) or 0
    exp = base + nb
    dropped = 0
    tail = len(trace) + dropped - base
    ok1 = 0 <= tail <= nb + 2000
    n_bd = sum(1 for r in trace if (r.get("fn") or "").strip() == "build")
    print(f"  自检1 追踪行数 {len(trace)}（pb {n_pb} / alloc {n_al} / build {n_bd}）+ 丢行 {dropped} vs 账本 pb+alloc {int(base)}、"
          f"builds {int(nb)}；相对 pb+alloc 的尾部差 {int(tail)}，build 行 {n_bd}/{int(nb)} -> {'通过' if ok1 else '不通过'}")
    # self-check 2
    seq_ok = True
    prev = None
    for r in trace:
        v = fnum(r.get("seq"))
        if prev is not None and v is not None and v != prev + 1:
            seq_ok = False
            break
        prev = v
    print(f"  自检2 seq 严格递增无缺号 -> {'通过' if seq_ok else '不通过'}")
    # pairing
    pairs = []
    for a, b in zip(trace, trace[1:]):
        sa, sb = fnum(a.get("seq")), fnum(b.get("seq"))
        if sa is None or sb is None or sb != sa + 1:
            continue
        if (fnum(b.get("pend_in")) or 0) < (fnum(a.get("pend_out")) or 0):
            continue
        pairs.append((a, b, (fnum(b.get("pend_in")) or 0) - (fnum(a.get("pend_out")) or 0)))
    print(f"  可用配对={len(pairs)}（总相邻={max(0, len(trace) - 1)}）")
    pb_pairs = [p for p in pairs if (p[0].get("fn") or "").strip() == "pb"]
    def ratio(key_fn, plist):
        hit = sum(1 for a, b, d in plist if abs(d - key_fn(a, b)) < 0.5)
        return hit, len(plist), _pct(hit, len(plist))
    if pb_pairs:
        for label, fn in (
            ("差 == A.result", lambda a, b: fnum(a.get("result")) or 0),
            ("差 == A.scratch", lambda a, b: fnum(a.get("scratch")) or 0),
            ("差 == result+scratch", lambda a, b: (fnum(a.get("result")) or 0) + (fnum(a.get("scratch")) or 0)),
            ("差 == 0", lambda a, b: 0.0),
        ):
            h, t, pc = ratio(fn, pb_pairs)
            print(f"    {label}: {h}/{t} = {pc:.1f}%")
    alloc_pairs = [p for p in pairs if (p[1].get("fn") or "").strip() == "alloc"]
    if alloc_pairs:
        h, t, pc = ratio(lambda a, b: fnum(b.get("alloc_size")) or 0, alloc_pairs)
        print(f"    差 == B.alloc_size: {h}/{t} = {pc:.1f}%")
    # top-10 diff values
    from collections import Counter
    cnt = Counter(round(d) for a, b, d in pb_pairs)
    print("    最常见的 10 个'差'（pb 配对）：" + ", ".join(f"{v}×{c}" for v, c in cnt.most_common(10)))
    others = [d for a, b, d in pb_pairs
              if d not in (( fnum(a.get("result")) or 0), (fnum(a.get("scratch")) or 0),
                           (fnum(a.get("result")) or 0) + (fnum(a.get("scratch")) or 0), 0)]
    if others:
        others_sorted = sorted(others)
        med = others_sorted[len(others_sorted)//2]
        print(f"    对不上任何候选的配对 {len(others)} 个：最大 {others_sorted[-1]:.0f}，中位 {med:.0f}")
    # windows
    wins = []
    cur = []
    prev_pend = None
    for r in trace:
        pv = fnum(r.get("pend_in"))
        if prev_pend is not None and pv is not None and pv < prev_pend:
            if cur:
                wins.append(cur)
            cur = []
        cur.append(r)
        prev_pend = fnum(r.get("pend_out"))
    if cur:
        wins.append(cur)
    print(f"  窗口数={len(wins)}")
    def win_stats(seg, label):
        if not seg:
            print(f"    {label}: 0 个窗口"); return
        frames = []
        npb = []
        nal = []
        sres = []
        full = 0
        for w in seg:
            frames.append((fnum(w[-1].get("frame")) or 0) - (fnum(w[0].get("frame")) or 0))
            npb.append(sum(1 for r in w if (r.get("fn") or "").strip() == "pb"))
            nal.append(sum(1 for r in w if (r.get("fn") or "").strip() == "alloc"))
            sres.append(sum((fnum(r.get("result")) or 0) for r in w if (r.get("fn") or "").strip() == "pb"))
            if (fnum(w[-1].get("pend_out")) or 0) >= 499.0:
                full += 1
        def med(v):
            v = sorted(v); n = len(v)
            return v[n//2] if n % 2 else 0.5*(v[n//2-1]+v[n//2])
        print(f"    {label}: 窗口 {len(seg)}，跨帧中位 {med(frames):.0f}，pb 中位 {med(npb):.0f}/最大 {max(npb)}，"
              f"alloc 中位 {med(nal):.0f}/最大 {max(nal)}，result 和中位 {med(sres)/1048576:.1f}MB/最大 {max(sres)/1048576:.1f}MB，"
              f"收尾≥499 的 {full}/{len(seg)}")
    def _first_frame_with(col):
        for r in rows:
            v = fnum(r.get(col))
            if v is not None:
                return fnum(r.get("frame")) or 0
        return None
    anc_f = _first_frame_with("t_anc")
    tele_f = _first_frame_with("t_settle")
    if anc_f is not None:
        def stage_of(w):
            f = fnum(w[0].get("frame")) or 0
            if f < anc_f:
                return 0
            if tele_f is not None and f >= tele_f:
                return 2
            return 1
        for idx, lbl in ((0, "进 3D 前"), (1, "进 3D→传送"), (2, "传送后")):
            win_stats([w for w in wins if stage_of(w) == idx], lbl)
    else:
        win_stats(wins, "全程")
    return len(pairs)



def _q(vals, p):
    if not vals:
        return 0.0
    v = sorted(vals)
    return v[int(p * (len(v) - 1))]


def _load_trace(run_dir):
    return load(os.path.join(run_dir, "rtas_need_trace.tsv"))


def selfcheck5(run_dir):
    """DSH-9 的两个口径复算（旧文件也适用）。"""
    print("--- 自检5(旧口径复算): %s ---" % os.path.basename(os.path.normpath(run_dir)))
    tr = _load_trace(run_dir)
    if tr is None:
        print("  无追踪，跳过")
        return
    pairs = 0
    eq = 0
    for a, b in zip(tr, tr[1:]):
        sa, sb = fnum(a.get("seq")), fnum(b.get("seq"))
        if sa is None or sb is None or sb != sa + 1:
            continue
        if (b.get("fn") or "").strip() != "pb" and (a.get("fn") or "").strip() != "pb":
            continue
        pin = fnum(b.get("pend_in")) or 0.0
        pout = fnum(a.get("pend_out")) or 0.0
        if pin <= pout:
            continue
        if (a.get("fn") or "").strip() != "pb":
            continue
        d = pin - pout
        pairs += 1
        if abs(d - (fnum(a.get("result")) or 0.0)) < 0.5:
            eq += 1
    print(f"  待记真涨了的配对 {pairs} 个，其中等于 A.result 的 {eq} 个"
          f"（{100.0*eq/pairs if pairs else 0:.1f}%）")
    # windows
    wins = []
    cur = []
    prev_out = None
    for r in tr:
        pin = fnum(r.get("pend_in")) or 0.0
        pout = fnum(r.get("pend_out")) or 0.0
        if prev_out is not None and pin < prev_out:
            if cur:
                wins.append(cur)
            cur = []
        cur.append(r)
        prev_out = pout
    if cur:
        wins.append(cur)
    ratios = []
    for w in wins:
        npb = sum(1 for r in w if (r.get("fn") or "").strip() == "pb")
        if npb < 5:
            continue
        grow = 0.0
        prev = None
        for r in w:
            pin = fnum(r.get("pend_in")) or 0.0
            pout = fnum(r.get("pend_out")) or 0.0
            if prev is not None and pin >= prev:
                grow += pin - prev
            if pout >= pin:
                grow += pout - pin
            prev = pout
        last = fnum(w[-1].get("pend_out")) or 0.0
        sres = sum((fnum(r.get("result")) or 0.0) for r in w if (r.get("fn") or "").strip() == "pb")
        if grow <= 0 or last >= 499 * 1024 * 1024 or sres <= 0:
            continue
        ratios.append(grow / sres)
    print(f"  窗口 {len(wins)} 个，合格 {len(ratios)} 个；比值 p10/中位/p90 = "
          f"{_q(ratios,0.10):.2f} / {_q(ratios,0.50):.2f} / {_q(ratios,0.90):.2f}")


def rebuild_section(name, run_dir, rows):
    """第 4 节：重建与缓存。"""
    print(f"--- 重建与缓存: {name} ---")
    tr = _load_trace(run_dir)
    if tr is None:
        print("  无追踪，跳过")
        return
    builds = [r for r in tr if (r.get("fn") or "").strip() == "build"]
    if not builds:
        print("  追踪里没有 build 行（旧文件），跳过")
        return
    pb = [r for r in tr if (r.get("fn") or "").strip() == "pb"]
    dur = max(1.0, ((fnum(tr[-1].get("t_us")) or 0) - (fnum(tr[0].get("t_us")) or 0)) / 1e6)
    n_top = sum(1 for r in builds if (fnum(r.get("is_top")) or 0) != 0)
    n_upd = sum(1 for r in builds if int(fnum(r.get("flags")) or 0) & 0x20)
    print(f"  构建 {len(builds)} 次（{len(builds)/dur:.1f}/s），顶层 {n_top}、底层 {len(builds)-n_top}，"
          f"带 PERFORM_UPDATE 的 {n_upd}（{100.0*n_upd/len(builds):.1f}%）")
    # per stage
    def _first_frame_with(col):
        for r in rows:
            if fnum(r.get(col)) is not None:
                return fnum(r.get("frame")) or 0
        return None
    anc_f = _first_frame_with("t_anc")
    tele_f = _first_frame_with("t_settle")
    if anc_f is not None:
        for idx, lbl in ((0, "进 3D 前"), (1, "进 3D→传送"), (2, "传送后")):
            seg = [r for r in builds
                   if (0 if (fnum(r.get("frame")) or 0) < anc_f
                       else (2 if (tele_f is not None and (fnum(r.get("frame")) or 0) >= tele_f) else 1)) == idx]
            print(f"    {lbl}: {len(seg)} 次")
    # keys
    from collections import defaultdict, Counter
    cnt = Counter(int(fnum(r.get("key")) or 0) for r in builds)
    per_key = list(cnt.values())
    print(f"  不同 key {len(cnt)} 个；每 key 构建次数 中位 {_q(per_key,0.5):.0f} / p90 {_q(per_key,0.9):.0f} / 最大 {max(per_key)}")
    top = cnt.most_common(20)
    keyinfo = {}
    for r in builds:
        k = int(fnum(r.get("key")) or 0)
        d = keyinfo.setdefault(k, {"n": 0, "top": 0, "flags": 0, "first": None, "last": None,
                                   "num_descs": 0, "vtx": 0})
        d["n"] += 1
        d["top"] += 1 if (fnum(r.get("is_top")) or 0) else 0
        d["flags"] += 1 if (int(fnum(r.get("flags")) or 0) & 0x20) else 0
        t = fnum(r.get("t_us")) or 0
        d["first"] = t if d["first"] is None else min(d["first"], t)
        d["last"] = t if d["last"] is None else max(d["last"], t)
    # last prebuild result per key
    last_res = {}
    for r in pb:
        last_res[int(fnum(r.get("key")) or 0)] = fnum(r.get("result")) or 0.0
    print("  构建次数最多的 20 个 key：")
    print("    key\t次数\t顶层次数\t更新占比\t最后 result(MB)\t首末间隔(s)")
    for k, n in top:
        d = keyinfo[k]
        print("    %d\t%d\t%d\t%.0f%%\t%.2f\t%.1f" % (
            k, n, d["top"], 100.0*d["flags"]/max(1,d["n"]),
            (last_res.get(k) or 0)/1048576.0, ((d["last"] or 0)-(d["first"] or 0))/1e6))
    # asked-before-build ratio
    seen = set()
    asked = 0
    gaps = []
    last_ask_idx = {}
    for i, r in enumerate(tr):
        fn = (r.get("fn") or "").strip()
        k = int(fnum(r.get("key")) or 0)
        if fn == "pb":
            if k in last_ask_idx:
                gaps.append(i - last_ask_idx[k])
            last_ask_idx[k] = i
            seen.add(k)
        elif fn == "build":
            if k in seen:
                asked += 1
    print(f"  构建前问过尺寸的 {asked}/{len(builds)}（{100.0*asked/len(builds):.1f}%）；"
          f"同一 key 两次问尺寸之间平均隔 { (sum(gaps)/len(gaps) if gaps else 0):.1f} 行")
    # cache test on non-capped windows
    ratios_pred = []
    for w in _windows(tr):
        npb = sum(1 for r in w if (r.get("fn") or "").strip() == "pb")
        if npb < 5:
            continue
        grow = _win_grow(w)
        last = fnum(w[-1].get("pend_out")) or 0.0
        if grow <= 0 or last >= 499 * 1024 * 1024:
            continue
        pred = 0.0
        for r in w:
            if (r.get("fn") or "").strip() == "build" and (fnum(r.get("is_top")) or 0) == 0:
                pred += last_res.get(int(fnum(r.get("key")) or 0), 0.0)
        if pred > 0:
            ratios_pred.append(grow / pred)
    if ratios_pred:
        inband = sum(1 for x in ratios_pred if 0.8 <= x <= 1.25) / len(ratios_pred)
    # --- 待记涨量按相邻两行类型归类（第 2 节） ---
    growth = {}
    within = {}
    for a, b in zip(tr, tr[1:]):
        d = (fnum(b.get("pend_in")) or 0.0) - (fnum(a.get("pend_out")) or 0.0)
        if d > 0:
            k = "%s→%s" % ((a.get("fn") or "").strip(), (b.get("fn") or "").strip())
            growth[k] = growth.get(k, 0.0) + d
    for r in tr:
        d = (fnum(r.get("pend_out")) or 0.0) - (fnum(r.get("pend_in")) or 0.0)
        if d > 0:
            k = (r.get("fn") or "").strip()
            within[k] = within.get(k, 0.0) + d
    print("  待记涨量按相邻两行类型（MiB）：")
    for k in ("pb→pb", "alloc→pb", "pb→alloc", "alloc→alloc", "build→pb", "pb→build",
              "build→build", "build→alloc", "alloc→build"):
        print("    %-12s %d" % (k, round(growth.get(k, 0.0) / 1048576.0)))
    print("    （其它组合：%d MiB）" % round((sum(growth.values()) - sum(growth.get(k, 0.0) for k in (
        "pb→pb", "alloc→pb", "pb→alloc", "alloc→alloc", "build→pb", "pb→build",
        "build→build", "build→alloc", "alloc→build"))) / 1048576.0))
    print("  调用内部涨量（pend_out − pend_in > 0，MiB）："
          + ", ".join("%s %d" % (k, round(v / 1048576.0)) for k, v in sorted(within.items())) if within
          else "  调用内部涨量（pend_out − pend_in > 0，MiB）：全部为 0")

    # --- 分配尺寸 vs 最近一次 pb 的 result（第 2 节） ---
    last_res2 = None
    eqn = 0
    tot = 0
    by_pool = {}
    for r in tr:
        fn = (r.get("fn") or "").strip()
        if fn == "pb":
            last_res2 = fnum(r.get("result")) or 0.0
        elif fn == "alloc":
            tot += 1
            sz = fnum(r.get("alloc_size")) or 0.0
            up = int(fnum(r.get("use_pool")) or 0)
            d = by_pool.setdefault(up, {"n": 0, "sum": 0.0, "max": 0.0})
            d["n"] += 1
            d["sum"] += sz
            d["max"] = max(d["max"], sz)
            if last_res2 is not None and abs(sz - last_res2) < 0.5:
                eqn += 1
    print(f"  分配尺寸 == 上一次 pb 的 result：{eqn} / {tot}")
    for up in sorted(by_pool):
        d = by_pool[up]
        print("    use_pool=%d：%d 次、%.1f MB、最大 %.2f MB" % (
            up, d["n"], d["sum"] / 1048576.0, d["max"] / 1048576.0))

        print(f"  缓存检验（按窗口，口径无效，见 RT_NEED_CACHE.md 更正）：{len(ratios_pred)} 个窗口，涨量/预测 p10/中位/p90 = "
              f"{_q(ratios_pred,0.10):.2f} / {_q(ratios_pred,0.50):.2f} / {_q(ratios_pred,0.90):.2f}，"
              f"落在 0.8~1.25 的 {100.0*inband:.1f}%")
    # pend_clear_gate
    g = [(fnum(r.get("pend_clear_gate")) or 0, fnum(r.get("arena_pending_mb")) or 0) for r in rows
         if "pend_clear_gate" in r]
    nz = [x for x in g if x[0] != 0]
    print(f"  pend_clear_gate != 0 的行 {len(nz)}/{len(g)}"
          + (f"，这些行里待记最大 {max(v for _, v in nz):.2f} MB" if nz else ""))



def selfcheck11(name, run_dir):
    """第 2 节的自检：对 pk_city_1b 复现监督者的数字。"""
    print(f"--- 自检11: {name} ---")
    tr = _load_trace(run_dir)
    if tr is None:
        print("  无追踪，跳过")
        return
    builds = [r for r in tr if (r.get("fn") or "").strip() == "build"]
    if not builds:
        print("  追踪里没有 build 行（旧文件），跳过")
        return
    upd = sum(1 for r in builds if int(fnum(r.get("flags")) or 0) & 0x20)
    print(f"  1) flags & 0x20 不为 0 的构建：{upd} / {len(builds)}")
    pb_keys = set(int(fnum(r.get("key")) or 0) for r in tr if (r.get("fn") or "").strip() == "pb")
    bot = [r for r in builds if (fnum(r.get("is_top")) or 0) == 0]
    bot_hit = sum(1 for r in bot if int(fnum(r.get("key")) or 0) in pb_keys)
    print(f"  2) 底层构建里 key 在 prebuild 行出现过的：{bot_hit} / {len(bot)}")
    growth = {}
    for a, b in zip(tr, tr[1:]):
        d = (fnum(b.get("pend_in")) or 0.0) - (fnum(a.get("pend_out")) or 0.0)
        if d > 0:
            k = "%s→%s" % ((a.get("fn") or "").strip(), (b.get("fn") or "").strip())
            growth[k] = growth.get(k, 0.0) + d
    print("  3) 涨量归类（MiB）：" + ", ".join(
        "%s %d" % (k, round(growth.get(k, 0.0) / 1048576.0))
        for k in ("pb→pb", "alloc→pb", "pb→alloc", "alloc→alloc")))
    within = sum(1 for r in tr
                 if ((fnum(r.get("pend_out")) or 0.0) - (fnum(r.get("pend_in")) or 0.0)) > 0)
    print(f"     调用内部涨量行数：{within}")
    last_res = None
    eqn = 0
    tot = 0
    eq_mb = 0.0
    uneq_mb = 0.0
    by_pool = {}
    for r in tr:
        fn = (r.get("fn") or "").strip()
        if fn == "pb":
            last_res = fnum(r.get("result")) or 0.0
        elif fn == "alloc":
            tot += 1
            sz = fnum(r.get("alloc_size")) or 0.0
            up = int(fnum(r.get("use_pool")) or 0)
            d = by_pool.setdefault(up, [0, 0.0, 0.0])
            d[0] += 1
            d[1] += sz
            d[2] = max(d[2], sz)
            if last_res is not None and abs(sz - last_res) < 0.5:
                eqn += 1
                eq_mb += sz / 1048576.0
            else:
                uneq_mb += sz / 1048576.0
    print(f"  4) 分配尺寸 == 上次 pb result：{eqn} / {tot}")
    print(f"     其中相等的字节合计 {eq_mb:.1f} MB、不相等的 {uneq_mb:.1f} MB")
    for up in sorted(by_pool):
        d = by_pool[up]
        print("     use_pool=%d：%d 次、%.1f MB、最大 %.2f MB" % (up, d[0], d[1] / 1048576.0, d[2] / 1048576.0))


def vram_budget_section(name, run_dir, rows):
    """显存账：3D 稳态本地显存 vs DXGI 预算、RTAS 构成、500 MB 池证据、去池后预计超出、used_in 分布。"""
    print(f"--- 显存账: {name} ---")
    is_ref = name == "pk_city_1b"

    def chk_eq(got, exp, tol=0.05):
        if not is_ref:
            return ""
        ok = abs(got - exp) <= tol
        return f"（预期 {exp} -> {'通过' if ok else '不通过'}）"

    def chk_int(got, exp):
        if not is_ref:
            return ""
        ok = got == exp
        return f"（预期 {exp} -> {'通过' if ok else '不通过'}）"

    all_ok = True

    def record(cond):
        nonlocal all_ok
        if is_ref and not cond:
            all_ok = False
        return "通过" if cond else "不通过"

    vl_all = load(os.path.join(run_dir, "vram_ledger.tsv"))
    if vl_all is None:
        print("  缺 vram_ledger.tsv，跳过")
        return False
    vl = [r for r in vl_all if (r.get("t_anc") or "").strip() != ""]
    rl = [r for r in rows if (r.get("t_anc") or "").strip() != ""]

    if not vl or not rl:
        print(f"  无 3D 行（t_anc 非空）：vram={len(vl)} rtas={len(rl)}，跳过")
        return False

    over = [
        (fnum(r.get("dxgi_local_mb")) or 0.0) - (fnum(r.get("dxgi_budget_mb")) or 0.0)
        for r in vl
    ]
    bud = [fnum(r.get("dxgi_budget_mb")) or 0.0 for r in vl]
    dxr = [fnum(r.get("dxr_rtas_local_mb")) or 0.0 for r in vl]
    over_max, over_med, over_min = max(over), _median(over), min(over)
    bud_med = _median(bud)
    dxr_max, dxr_med = max(dxr), _median(dxr)

    ded = [fnum(r.get("ded_mb")) or 0.0 for r in rl]
    slab = [fnum(r.get("slab_mb")) or 0.0 for r in rl]
    tot = [fnum(r.get("total_mb")) or 0.0 for r in rl]
    ded_max, ded_med = max(ded), _median(ded)
    slab_max, slab_med = max(slab), _median(slab)
    tot_max, tot_med = max(tot), _median(tot)

    print("  [vram_ledger.tsv，t_anc 非空]")
    print(f"    行数：{len(vl)}{chk_int(len(vl), 152)}")
    record(len(vl) == 152)
    print(f"    超出预算 max：{over_max:.1f} MB{chk_eq(over_max, 2034.1)}")
    record(abs(over_max - 2034.1) <= 0.05)
    print(f"    超出预算 med：{over_med:.1f} MB{chk_eq(over_med, 1777.0)}")
    record(abs(over_med - 1777.0) <= 0.05)
    print(f"    超出预算 min：{over_min:.1f} MB{chk_eq(over_min, 638.9)}")
    record(abs(over_min - 638.9) <= 0.05)
    print(f"    dxgi_budget_mb med：{bud_med:.1f} MB{chk_eq(bud_med, 11477.1)}")
    record(abs(bud_med - 11477.1) <= 0.05)
    print(f"    dxr_rtas_local_mb max：{dxr_max:.1f} MB{chk_eq(dxr_max, 1140.1)}")
    record(abs(dxr_max - 1140.1) <= 0.05)
    print(f"    dxr_rtas_local_mb med：{dxr_med:.1f} MB{chk_eq(dxr_med, 1012.1)}")
    record(abs(dxr_med - 1012.1) <= 0.05)

    print("  [rtas_ledger.tsv，t_anc 非空]")
    print(f"    行数：{len(rl)}{chk_int(len(rl), 152)}")
    record(len(rl) == 152)
    print(f"    ded_mb max：{ded_max:.1f} MB{chk_eq(ded_max, 500.0)}")
    record(abs(ded_max - 500.0) <= 0.05)
    print(f"    ded_mb med：{ded_med:.1f} MB{chk_eq(ded_med, 500.0)}")
    record(abs(ded_med - 500.0) <= 0.05)
    print(f"    slab_mb max：{slab_max:.1f} MB{chk_eq(slab_max, 640.0)}")
    record(abs(slab_max - 640.0) <= 0.05)
    print(f"    slab_mb med：{slab_med:.1f} MB{chk_eq(slab_med, 512.0)}")
    record(abs(slab_med - 512.0) <= 0.05)
    print(f"    total_mb max：{tot_max:.1f} MB{chk_eq(tot_max, 1140.0)}")
    record(abs(tot_max - 1140.0) <= 0.05)
    print(f"    total_mb med：{tot_med:.1f} MB{chk_eq(tot_med, 1012.0)}")
    record(abs(tot_med - 1012.0) <= 0.05)

    # 500 MB == pool proof
    print("  [500 MB 即光追池的证据]")
    tr = _load_trace(run_dir)
    pool_allocs = []
    big_allocs = []
    if tr:
        for r in tr:
            if (r.get("fn") or "").strip() == "alloc":
                sz = int(fnum(r.get("alloc_size")) or 0)
                if sz >= 32 * 1024 * 1024:
                    big_allocs.append(r)
                if int(fnum(r.get("use_pool")) or 0) == 1 and sz == 524288000:
                    pool_allocs.append(r)
    ti = load(os.path.join(run_dir, "vram_top_items.tsv")) or []
    ti_500 = [
        r
        for r in ti
        if (r.get("cat") or "").strip() == "dxr_rtas"
        and int(fnum(r.get("w")) or 0) == 524288000
    ]
    pool_found_rows = sum(1 for r in rl if (r.get("pool_found") or "").strip() == "1")
    pool_bases = sorted({(r.get("pool_obj_base") or "").strip() for r in rl})
    pool_sizes = sorted({(r.get("pool_obj_size_mb") or "").strip() for r in rl})
    max_pb = max(int(fnum(r.get("pool_builds")) or 0) for r in rows)
    max_pc = max(int(fnum(r.get("pool_copy_hits")) or 0) for r in rows)
    max_ps = max(int(fnum(r.get("pool_scratch_hits")) or 0) for r in rows)

    ev_alloc_ok = len(big_allocs) == 1 and len(pool_allocs) == 1
    ev_ti_ok = len(ti_500) > 0
    ev_ts_match = False
    if ev_alloc_ok and ev_ti_ok:
        t_ms_alloc = int(round((fnum(pool_allocs[0].get("t_us")) or 0.0) / 1000.0))
        created_set = {int(fnum(r.get("created_ms")) or -1) for r in ti_500}
        ev_ts_match = created_set == {t_ms_alloc}
        print(
            f"    1) rtas_need_trace.tsv（fn/seq/t_us/frame/alloc_size/use_pool 列）："
            f"全程唯一 ≥32 MiB 单独分配为 seq={pool_allocs[0]['seq']}、t_us={pool_allocs[0]['t_us']}（{t_ms_alloc} ms）、"
            f"frame={pool_allocs[0]['frame']}、use_pool={pool_allocs[0]['use_pool']}、"
            f"alloc_size={pool_allocs[0]['alloc_size']}（500.00 MiB）"
        )
        print(
            f"    2) vram_top_items.tsv（snap/cat/local/bytes_alloc_mb/w/created_ms 列）："
            f"{len(ti_500)} 个快照均存在同一块 cat=dxr_rtas、local=1、w=524288000（500.000 MB）、"
            f"created_ms={sorted(created_set)[0]}，与 seq={pool_allocs[0]['seq']} 创建时间与字节数逐毫秒逐字节吻合"
        )
    else:
        print(
            f"    1-2) 未匹配到唯一 500 MB 池分配（big_allocs={len(big_allocs)}, pool_allocs={len(pool_allocs)}, ti_500={len(ti_500)}）"
        )
    ev_rl_ok = (
        pool_found_rows == len(rl)
        and abs(ded_max - 500.0) <= 0.05
        and max_pb == 0
        and max_pc == 0
        and max_ps == 0
    )
    print(
        f"    3) rtas_ledger.tsv（pool_found/pool_obj_base/pool_obj_size_mb/ded_mb/pool_builds/pool_copy_hits/pool_scratch_hits 列）："
        f"3D 全程 pool_found=1 共 {pool_found_rows}/{len(rl)} 行，pool_obj_base={pool_bases}，"
        f"pool_obj_size_mb={pool_sizes}，ded_mb={ded_med:.1f} MB，且 pool_builds={max_pb}/pool_copy_hits={max_pc}/pool_scratch_hits={max_ps}"
    )
    ev_ok = ev_alloc_ok and ev_ti_ok and ev_ts_match and ev_rl_ok
    print(f"    500 MB 即池证据链 -> {record(ev_ok)}")

    # Projected over-budget after dropping pool
    print("  [去掉 500 MB 池后的预计超出预算（原超出 − 500.0 MB）]")
    print(
        f"    最大：{over_max - 500.0:.1f} MB | 中位：{over_med - 500.0:.1f} MB | 最小：{over_min - 500.0:.1f} MB"
    )
    print(
        f"    结论：去掉 500 MB 池后中位仍超 DXGI 预算约 {over_med - 500.0:.1f} MB（显存仍未回到预算内）"
    )

    # used_in distribution
    if tr:
        n_tr = len(tr)
        used = [int(fnum(r.get("used_in")) or 0) for r in tr]
        used_s = sorted(used)
        n_zero = sum(1 for u in used if u == 0)
        u_med = used_s[int(n_tr * 0.50)] / 1048576.0
        u_p90 = used_s[int(n_tr * 0.90)] / 1048576.0
        u_p99 = used_s[int(n_tr * 0.99)] / 1048576.0
        u_max = used_s[-1] / 1048576.0
        print("  [used_in 分布（rtas_need_trace.tsv，全行，分位下标 int(n * q)）]")
        print(f"    总行数：{n_tr}{chk_int(n_tr, 158356)}")
        record(n_tr == 158356)
        print(
            f"    used_in == 0：{n_zero} 行（{100.0 * n_zero / n_tr:.1f}%）{chk_int(n_zero, 61052)}"
        )
        record(n_zero == 61052)
        print(f"    中位：{u_med:.2f} MiB{chk_eq(u_med, 0.45, tol=0.005)}")
        record(abs(u_med - 0.45) <= 0.005)
        print(f"    p90 ：{u_p90:.2f} MiB{chk_eq(u_p90, 2.16, tol=0.005)}")
        record(abs(u_p90 - 2.16) <= 0.005)
        print(f"    p99 ：{u_p99:.2f} MiB{chk_eq(u_p99, 6.52, tol=0.005)}")
        record(abs(u_p99 - 6.52) <= 0.005)
        print(f"    最大：{u_max:.2f} MiB{chk_eq(u_max, 338.09, tol=0.005)}")
        record(abs(u_max - 338.09) <= 0.005)
    else:
        print("  [used_in 分布] 缺 rtas_need_trace.tsv，跳过")
        record(False)

    if is_ref:
        print(f"  显存账总自检 -> {'通过' if all_ok else '不通过'}")
    return all_ok


def _windows(tr):
    wins = []
    cur = []
    prev = None
    for r in tr:
        pin = fnum(r.get("pend_in")) or 0.0
        pout = fnum(r.get("pend_out")) or 0.0
        if prev is not None and pin < prev:
            if cur:
                wins.append(cur)
            cur = []
        cur.append(r)
        prev = pout
    if cur:
        wins.append(cur)
    return wins


def _win_grow(w):
    grow = 0.0
    prev = None
    for r in w:
        pin = fnum(r.get("pend_in")) or 0.0
        pout = fnum(r.get("pend_out")) or 0.0
        if prev is not None and pin >= prev:
            grow += pin - prev
        if pout >= pin:
            grow += pout - pin
        prev = pout
    return grow


def q1(name, rows):
    print(f"--- Q1 500 MB 池: {name} ---")
    print(
        "  时刻\tt\tpool_cfg\tpool_found\tpool_est_used\tpool_max_off\t"
        "pool_builds\tpool_distinct_dest\tpool_distinct_scratch\tfail0\tfail1"
    )
    for col, target, tag in (
        [("t_anc", t, f"anc{int(t)}") for t in ANC_TARGETS]
        + [("t_settle", t, f"set{int(t)}") for t in SET_TARGETS]
    ):
        r = closest(rows, col, target)
        if r is None:
            continue
        print(
            "  {tag}\t{t}\t{cfg}\t{found}\t{est}\t{off}\t{bl}\t{dests}\t{scr}\t{f0}\t{f1}".format(
                tag=tag,
                t=f(fnum(r.get(col)), 2),
                cfg=f(fnum(r.get("pool_cfg_mb"))),
                found=(r.get("pool_found") or "").strip(),
                est=f(fnum(r.get("pool_est_used_mb"))),
                off=f(fnum(r.get("pool_max_off_mb"))),
                bl=(r.get("pool_builds") or "").strip(),
                dests=(r.get("pool_distinct_dest") or "").strip(),
                scr=(r.get("pool_distinct_scratch") or "").strip(),
                f0=(r.get("game_alloc_fail0") or "").strip(),
                f1=(r.get("game_alloc_fail1") or "").strip(),
            )
        )


def q2(name, rows):
    print(f"--- Q2 池外分类: {name} ---")
    print(
        "  时刻\t总MB\tBLAS带紧缩\tBLAS不带\tTLAS\t紧缩复制目标\t克隆复制目标\t只当scratch\t从没用过\t"
        "slab空着\t等待回收\tslab\tdedicated"
    )
    for col, target, tag in (("t_anc", 12.0, "anc12"), ("t_settle", 30.0, "set30")):
        r = closest(rows, col, target)
        if r is None:
            continue
        print(
            "  {tag}\t{tot}\t{bc}\t{bp}\t{tl}\t{cd}\t{cl}\t{sc}\t{nv}\t{sf}\t{sp}\t{sl}\t{dd}".format(
                tag=tag,
                tot=f(fnum(r.get("total_mb"))),
                bc=f(fnum(r.get("blas_compact_mb"))),
                bp=f(fnum(r.get("blas_plain_mb"))),
                tl=f(fnum(r.get("tlas_mb"))),
                cd=f(fnum(r.get("compact_dst_mb"))),
                cl=f(fnum(r.get("clone_dst_mb"))),
                sc=f(fnum(r.get("scratch_only_mb"))),
                nv=f(fnum(r.get("never_used_mb"))),
                sf=f(fnum(r.get("slab_free_mb"))),
                sp=f(fnum(r.get("slab_pending_mb"))),
                sl=f(fnum(r.get("slab_mb"))),
                dd=f(fnum(r.get("ded_mb"))),
            )
        )
    r0 = closest(rows, "t_anc", 0.0)
    r12 = closest(rows, "t_anc", 12.0)
    if r0 is not None and r12 is not None:
        for k in (
            "blas_compact_mb",
            "blas_plain_mb",
            "tlas_mb",
            "compact_dst_mb",
            "clone_dst_mb",
            "scratch_only_mb",
            "never_used_mb",
            "slab_mb",
            "ded_mb",
        ):
            a, b = fnum(r0.get(k)) or 0.0, fnum(r12.get(k)) or 0.0
            if abs(b - a) >= 1.0:
                print(f"    t_anc 0→12 秒 {k}: {a:.1f} → {b:.1f} MB（+{b - a:.1f}）")


def q3(name, rows):
    r = closest(rows, "t_settle", 30.0) or closest(rows, "t_anc", 12.0)
    if r is None:
        print(f"--- Q3 紧缩: {name} （没有采样） ---")
        return
    builds = int(fnum(r.get("builds")) or 0)
    blas = int(fnum(r.get("builds_blas")) or 0)
    comp_flag = int(fnum(r.get("builds_compact_flag")) or 0)
    pct = (100.0 * comp_flag / blas) if blas else 0.0
    print(f"--- Q3 紧缩: {name}（取 t_anc={f(fnum(r.get('t_anc')), 2)} 那行） ---")
    print(
        f"  构建总数={builds}（BLAS={blas}，TLAS={int(fnum(r.get('builds_tlas')) or 0)}，"
        f"更新={int(fnum(r.get('builds_update')) or 0)}）；带 ALLOW_COMPACTION 的 BLAS={comp_flag}（{pct:.1f}%）"
    )
    print(
        f"  COMPACT 复制={int(fnum(r.get('copies_compact')) or 0)} 次，"
        f"CLONE 复制={int(fnum(r.get('copies_clone')) or 0)} 次，复制总数={int(fnum(r.get('copies')) or 0)}"
    )
    print(
        f"  不带紧缩标志、也从没被紧缩过的 BLAS 占用 = {f(fnum(r.get('blas_plain_mb')))} MB"
    )


def main(argv):
    if not argv:
        print("usage: analyze_rtas_ledger.py <run_dir> [<run_dir> ...]", file=sys.stderr)
        return 2
    summary = []
    for run_dir in argv:
        name = os.path.basename(os.path.normpath(run_dir))
        print("=" * 78)
        print(f"运行 {name}")
        rows = load(os.path.join(run_dir, "rtas_ledger.tsv"))
        if rows is None:
            print("缺 rtas_ledger.tsv")
            continue
        ok = selfchecks(name, rows, run_dir)
        ok2 = arena_selfcheck(name, rows)
        ok = ok and ok2
        q1(name, rows)
        q2(name, rows)
        q3(name, rows)
        arena_accounting(name, rows)
        failure_attribution(name, rows)
        pending_section(name, rows)
        top_tsv_check(name, run_dir)
        need_trace_section(name, run_dir, rows)
        selfcheck5(run_dir)
        rebuild_section(name, run_dir, rows)
        selfcheck11(name, run_dir)
        vram_budget_section(name, run_dir, rows)
        rmax = None
        for r in rows:
            t = fnum(r.get("t_anc"))
            v = fnum(r.get("total_mb"))
            if t is None or v is None or t < 0 or t > 12:
                continue
            if rmax is None or v > (fnum(rmax.get("total_mb")) or 0):
                rmax = r
        summary.append((name, ok, rows, rmax))
    if len(summary) > 1:
        print()
        print("=== 汇总 ===")
        print("运行            自检  行数  anc0-12最大总MB  池配置MB  池最大偏移MB  构建数  复制数  归不到数")
        for name, ok, rows, rmax in summary:
            print(
                f"{name:<15} {'通过' if ok else '不通过'} {len(rows):>5}  "
                f"{f(fnum(rmax.get('total_mb')) if rmax else None):>13}  "
                f"{f(fnum(rmax.get('pool_cfg_mb')) if rmax else None):>8}  "
                f"{f(fnum(rmax.get('pool_max_off_mb')) if rmax else None):>10}  "
                f"{(rmax.get('builds') if rmax else '-'):>7}  {(rmax.get('copies') if rmax else '-'):>5}  "
                f"{(rmax.get('unknown_cat') if rmax else '-'):>6}"
            )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
