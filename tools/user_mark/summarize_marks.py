#!/usr/bin/env python3
"""Offline organizer & A-B-A flicker scanner for GTA VI User Issue Marks (`GTA6_USER_MARK=1`).

Usage:
    python tools/user_mark/summarize_marks.py <session_dir_or_mark_dir>

For each `mark_*` directory found, generates:
  - `keyframes.png`          : 4x3 labeled contact sheet across the >=15s replay clip
  - `frametime_chart.png`    : 30s per-frame duration curve with PSO / stutter / tex-burst markers
  - `flicker_candidates.tsv` : A-B-A detector output (`build/detect.exe`) joined with exact game frame #s
  - `flicker_tri_*.png`      : A/B/A triplet crops for top flicker candidates (with red hit marker)
  - `summary.html`           : self-contained visual triage page
  - `summary.md`             : concise Markdown summary for issue reports

When given a session directory containing one or more `mark_*` folders, also generates `<session>/index.html`.
"""

from __future__ import annotations

import argparse
import csv
import html
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

import av
from PIL import Image, ImageDraw, ImageFont

REPO_ROOT = Path(__file__).resolve().parents[2]
DETECT_EXE = REPO_ROOT / "build" / "detect.exe"
DETECT_BUILD_PS1 = REPO_ROOT / "tools" / "bench" / "flicker" / "build.ps1"


def load_font(size: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for cand in (
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ):
        if Path(cand).is_file():
            try:
                return ImageFont.truetype(cand, size)
            except OSError:
                pass
    return ImageFont.load_default()


def ensure_detect_exe() -> Path | None:
    if DETECT_EXE.is_file():
        return DETECT_EXE
    if DETECT_BUILD_PS1.is_file():
        r = subprocess.run(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(DETECT_BUILD_PS1)],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
        )
        if r.returncode == 0 and DETECT_EXE.is_file():
            return DETECT_EXE
    return None


def read_tsv(path: Path) -> list[dict[str, str]]:
    if not path.is_file():
        return []
    with path.open("r", encoding="utf-8", errors="replace", newline="") as f:
        return list(csv.DictReader(f, delimiter="\t"))


def scan_clip_keyframes_and_flicker(
    mark_dir: Path,
    pts_rows: list[dict[str, str]],
    mark_t_sec: float,
    min_score: int = 80,
    max_triplets: int = 6,
) -> dict[str, Any]:
    clip_path = mark_dir / "clip.mp4"
    result: dict[str, Any] = {
        "decoded_frames": 0,
        "width": 0,
        "height": 0,
        "keyframes_png": None,
        "candidates": [],
        "triplets": [],
        "frame_continuity": None,
    }
    if not clip_path.is_file():
        return result

    # Check game frame number continuity from frames_pts.tsv
    if pts_rows:
        fnums = [int(r["frame"]) for r in pts_rows]
        gaps = []
        for a, b in zip(fnums, fnums[1:]):
            if b != a + 1:
                gaps.append((a, b, b - a - 1))
        result["frame_continuity"] = {
            "first_frame": fnums[0],
            "last_frame": fnums[-1],
            "count": len(fnums),
            "gaps": gaps,
        }

    # Pass 1: single linear decode -> build 160x90 blocks.rgba for build/detect.exe AND pick 12 keyframes
    blocks_path = mark_dir / "_blocks_tmp.rgba"
    total_expected = len(pts_rows)
    if total_expected <= 0:
        with av.open(str(clip_path)) as c0:
            total_expected = c0.streams.video[0].frames or 0

    kf_count = 12
    if total_expected >= kf_count:
        kf_indices = {int(round(i * (total_expected - 1) / (kf_count - 1))) for i in range(kf_count)}
    else:
        kf_indices = set(range(max(total_expected, 1)))

    kf_thumbs: list[tuple[int, Image.Image]] = []
    width, height = 0, 0
    decoded = 0

    with av.open(str(clip_path)) as src, blocks_path.open("wb") as raw:
        stream = src.streams.video[0]
        stream.thread_type = "AUTO"
        for i, frame in enumerate(src.decode(stream)):
            if decoded == 0:
                width, height = frame.width, frame.height
            small = frame.reformat(160, 90, "rgba", interpolation="AREA")
            raw.write(small.to_ndarray().tobytes())
            if i in kf_indices or (total_expected == 0 and i % 60 == 0):
                kf_thumbs.append((i, frame.to_image().resize((426, 240), Image.Resampling.LANCZOS)))
            decoded += 1

    result["decoded_frames"] = decoded
    result["width"] = width
    result["height"] = height

    # Save 4x3 labeled keyframe contact sheet
    if kf_thumbs:
        kf_thumbs = kf_thumbs[:12]
        cols, rows_n = 4, (len(kf_thumbs) + 3) // 4
        tw, th, pad, hdr = 426, 240, 8, 22
        sheet = Image.new("RGB", (cols * (tw + pad) + pad, rows_n * (th + hdr + pad) + pad), (18, 20, 24))
        draw = ImageDraw.Draw(sheet)
        font = load_font(13)
        for idx, (ci, img) in enumerate(kf_thumbs):
            r, c = divmod(idx, cols)
            x0 = pad + c * (tw + pad)
            y0 = pad + r * (th + hdr + pad)
            label = f"clip #{ci}"
            if ci < len(pts_rows):
                pr = pts_rows[ci]
                rel = float(pr["t_sec"]) - mark_t_sec
                label = f"clip #{ci} | f#{pr['frame']} | {rel:+.2f}s | {float(pr['dt_ms']):.1f}ms"
            draw.rectangle([x0, y0, x0 + tw, y0 + hdr], fill=(32, 36, 44))
            draw.text((x0 + 6, y0 + 4), label, fill=(225, 232, 240), font=font)
            sheet.paste(img, (x0, y0 + hdr))
        kf_path = mark_dir / "keyframes.png"
        sheet.save(kf_path, compress_level=4)
        result["keyframes_png"] = kf_path.name

    # Pass 2: run existing A-B-A detector (`tools/bench/flicker/detect.rs` -> `build/detect.exe`)
    det_exe = ensure_detect_exe()
    candidates: list[dict[str, Any]] = []
    if det_exe is not None and decoded >= 3:
        proc = subprocess.run(
            [str(det_exe), str(blocks_path)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        if proc.returncode == 0:
            lines = proc.stdout.splitlines()
            if len(lines) >= 2:
                reader = csv.DictReader(lines, delimiter="\t")
                for row in reader:
                    score = int(row["score"])
                    tint = int(row["tint"])
                    novel = int(row["novel"])
                    if score >= min_score or tint >= 2:
                        ci = int(row["index"])
                        pr = pts_rows[ci] if ci < len(pts_rows) else None
                        candidates.append(
                            {
                                "clip_idx": ci,
                                "frame": int(pr["frame"]) if pr else -1,
                                "t_sec": float(pr["t_sec"]) if pr else 0.0,
                                "rel_sec": (float(pr["t_sec"]) - mark_t_sec) if pr else 0.0,
                                "score": score,
                                "count": int(row["count"]),
                                "peak": int(row["peak"]),
                                "total": int(row["total"]),
                                "motion": int(row["motion"]),
                                "tint": tint,
                                "novel": novel,
                                "x": int(row["x"]),
                                "y": int(row["y"]),
                            }
                        )
    try:
        blocks_path.unlink(missing_ok=True)
    except OSError:
        pass

    # Write flicker_candidates.tsv sorted by high-confidence novel/tint first, then score desc
    candidates.sort(key=lambda d: (d["novel"] > 0 or d["tint"] >= 2 or d["score"] >= 500, d["novel"], d["score"], d["tint"]), reverse=True)
    cand_tsv = mark_dir / "flicker_candidates.tsv"
    with cand_tsv.open("w", encoding="utf-8", newline="") as f:
        w = csv.writer(f, delimiter="\t")
        w.writerow(["clip_idx", "frame", "t_sec", "rel_sec", "score", "count", "peak", "total", "motion", "tint", "novel", "blk_x", "blk_y"])
        for c in candidates:
            w.writerow([
                c["clip_idx"], c["frame"], f"{c['t_sec']:.4f}", f"{c['rel_sec']:+.3f}",
                c["score"], c["count"], c["peak"], c["total"], c["motion"], c["tint"], c["novel"], c["x"], c["y"],
            ])
    result["candidates"] = candidates

    # Pass 3: extract A / B / A triplet strips for top non-overlapping candidates
    picked: list[dict[str, Any]] = []
    for c in candidates:
        if any(abs(c["clip_idx"] - p["clip_idx"]) <= 2 for p in picked):
            continue
        if 1 <= c["clip_idx"] <= decoded - 2:
            picked.append(c)
        if len(picked) >= max_triplets:
            break

    if picked:
        wanted_indices: set[int] = set()
        for c in picked:
            ci = c["clip_idx"]
            wanted_indices.update((ci - 1, ci, ci + 1))
        grabbed: dict[int, Image.Image] = {}
        with av.open(str(clip_path)) as src:
            stream = src.streams.video[0]
            stream.thread_type = "AUTO"
            max_need = max(wanted_indices)
            for i, frame in enumerate(src.decode(stream)):
                if i in wanted_indices:
                    grabbed[i] = frame.to_image()
                if i >= max_need:
                    break

        font = load_font(14)
        for c in picked:
            ci = c["clip_idx"]
            if not all((k in grabbed) for k in (ci - 1, ci, ci + 1)):
                continue
            pw, ph, hdr = 640, 360, 26
            tri = Image.new("RGB", (pw * 3, ph + hdr), (16, 18, 22))
            draw = ImageDraw.Draw(tri)
            for slot, k in enumerate((ci - 1, ci, ci + 1)):
                im = grabbed[k].resize((pw, ph), Image.Resampling.LANCZOS)
                x0 = slot * pw
                tri.paste(im, (x0, hdr))
                tag = ["A (prev)", "B (CANDIDATE)", "A (next)"][slot]
                gf = pts_rows[k]["frame"] if k < len(pts_rows) else "?"
                rel = (float(pts_rows[k]["t_sec"]) - mark_t_sec) if k < len(pts_rows) else 0.0
                col = (255, 110, 110) if slot == 1 else (210, 220, 232)
                draw.text((x0 + 8, 5), f"{tag} | clip #{k} f#{gf} ({rel:+.3f}s)", fill=col, font=font)
                if slot == 1:
                    # Highlight detected 160x90 grid coordinate on B panel
                    bx = x0 + int((c["x"] + 0.5) * pw / 160.0)
                    by = hdr + int((c["y"] + 0.5) * ph / 90.0)
                    r_box = 22
                    draw.rectangle([bx - r_box, by - r_box, bx + r_box, by + r_box], outline=(255, 64, 64), width=3)
            out_name = f"flicker_tri_c{ci:04d}_f{c['frame']}.png"
            tri.save(mark_dir / out_name, compress_level=4)
            c["triplet_png"] = out_name
            result["triplets"].append(c)

    return result


def render_frametime_chart(
    mark_dir: Path,
    tel_rows: list[dict[str, str]],
    mark_t_sec: float,
) -> tuple[str | None, list[dict[str, Any]], dict[str, float]]:
    events: list[dict[str, Any]] = []
    stats: dict[str, float] = {}
    if not tel_rows:
        return None, events, stats

    xs: list[float] = []
    ys: list[float] = []
    pso_marks: list[tuple[float, float]] = []
    tex_marks: list[tuple[float, float]] = []
    stutter_marks: list[tuple[float, float]] = []

    prev_mode = None
    for r in tel_rows:
        t = float(r["t_sec"])
        rel = t - mark_t_sec
        ms = float(r["frame_ms"])
        xs.append(rel)
        ys.append(ms)

        frame = int(r["frame"])
        mode = r["mode"]
        pso_cnt = int(r["pso_fresh_cnt"])
        pso_ms = float(r["pso_fresh_ms"])
        new_ck = int(r["new_cooked"])
        new_im = int(r["new_img"])
        rt_kb = float(r["rt_rd_kb"])

        if prev_mode is not None and mode != prev_mode:
            events.append({
                "rel_sec": rel, "frame": frame, "kind": "MODE",
                "detail": f"{prev_mode} -> {mode}", "frame_ms": ms,
            })
        prev_mode = mode

        if pso_cnt > 0:
            pso_marks.append((rel, ms))
            events.append({
                "rel_sec": rel, "frame": frame, "kind": "PSO_FRESH",
                "detail": f"{pso_cnt} fresh PSO(s), {pso_ms:.1f} ms", "frame_ms": ms,
            })
        if ms > 50.0:
            stutter_marks.append((rel, ms))
            events.append({
                "rel_sec": rel, "frame": frame, "kind": "STUTTER>50ms",
                "detail": f"{ms:.2f} ms (new_tex={new_ck}+{new_im}, pso={pso_cnt}, rt_rd={rt_kb:.0f} KB)", "frame_ms": ms,
            })
        elif new_ck >= 100 or new_im >= 25 or rt_kb >= 8192.0:
            tex_marks.append((rel, ms))
            events.append({
                "rel_sec": rel, "frame": frame, "kind": "TEX_BURST",
                "detail": f"new_cooked={new_ck}, new_img={new_im}, rt_rd={rt_kb:.0f} KB", "frame_ms": ms,
            })

    valid_ms = [v for v in ys if v > 0.01]
    if valid_ms:
        s = sorted(valid_ms)
        n = len(s)
        stats = {
            "count": float(n),
            "avg_ms": sum(s) / n,
            "med_ms": s[n // 2],
            "p99_ms": s[min(n - 1, int(n * 0.99))],
            "max_ms": s[-1],
            "gt50": float(sum(1 for v in s if v > 50.0)),
        }

    # Draw crisp chart using PIL (no matplotlib dependency)
    W, H = 1280, 360
    ml, mr, mt, mb = 64, 24, 34, 42
    pw, ph = W - ml - mr, H - mt - mb
    img = Image.new("RGB", (W, H), (17, 20, 26))
    draw = ImageDraw.Draw(img)
    f_sm = load_font(12)
    f_md = load_font(14)

    x_min = min(xs[0], -30.0)
    x_max = max(xs[-1], 0.2)
    y_max = max(60.0, min(250.0, max(ys) * 1.12))

    def px(x: float) -> int:
        return ml + int((x - x_min) / max(x_max - x_min, 0.1) * pw)

    def py(y: float) -> int:
        yc = min(max(y, 0.0), y_max)
        return mt + ph - int((yc / y_max) * ph)

    # Plot frame & grid lines
    draw.rectangle([ml, mt, ml + pw, mt + ph], fill=(22, 26, 34), outline=(56, 64, 80))
    for gy, col, lbl in (
        (16.67, (45, 92, 68), "16.7ms (60fps)"),
        (33.33, (112, 92, 42), "33.3ms (30fps)"),
        (50.0, (145, 52, 52), "50.0ms stutter"),
    ):
        if gy <= y_max:
            y = py(gy)
            draw.line([ml, y, ml + pw, y], fill=col, width=1)
            draw.text((ml + 6, y - 14), lbl, fill=col, font=f_sm)

    for sec in range(int(x_min // 5) * 5, 1, 5):
        if x_min <= sec <= x_max:
            x = px(float(sec))
            draw.line([x, mt, x, mt + ph], fill=(34, 40, 52), width=1)
            draw.text((x - 14, mt + ph + 8), f"{sec:+d}s", fill=(160, 172, 190), font=f_sm)

    # Mark line (t = 0.0s)
    xm = px(0.0)
    draw.line([xm, mt, xm, mt + ph], fill=(80, 210, 255), width=2)
    draw.text((xm - 44, mt + 4), "MARK", fill=(80, 210, 255), font=f_sm)

    # Y ticks
    for frac in (0.0, 0.25, 0.5, 0.75, 1.0):
        val = y_max * frac
        y = py(val)
        draw.text((8, y - 7), f"{val:5.1f}", fill=(160, 172, 190), font=f_sm)

    # Frame-time polyline
    pts = [(px(x), py(y)) for x, y in zip(xs, ys)]
    if len(pts) >= 2:
        draw.line(pts, fill=(96, 178, 255), width=2)

    # Event markers
    for rx, ry in tex_marks:
        x, y = px(rx), py(ry)
        draw.ellipse([x - 3, y - 3, x + 3, y + 3], fill=(70, 220, 200))
    for rx, ry in pso_marks:
        x = px(rx)
        draw.line([x, mt, x, mt + ph], fill=(245, 180, 50), width=2)
    for rx, ry in stutter_marks:
        x, y = px(rx), py(ry)
        draw.ellipse([x - 4, y - 4, x + 4, y + 4], fill=(255, 78, 78))

    title = (
        f"30s Frame Time | avg={stats.get('avg_ms', 0):.2f}ms  med={stats.get('med_ms', 0):.2f}ms  "
        f"p99={stats.get('p99_ms', 0):.2f}ms  max={stats.get('max_ms', 0):.2f}ms  >50ms={int(stats.get('gt50', 0))}"
    )
    draw.text((ml, 8), title, fill=(232, 238, 246), font=f_md)
    draw.text((W - 355, 10), "Red=Stutter>50ms  Amber=PSO  Cyan=TexBurst", fill=(180, 190, 205), font=f_sm)

    chart_path = mark_dir / "frametime_chart.png"
    img.save(chart_path, compress_level=4)
    return chart_path.name, events, stats


def summarize_one_mark(mark_dir: Path) -> dict[str, Any]:
    meta_path = mark_dir / "mark.json"
    meta: dict[str, Any] = json.loads(meta_path.read_text(encoding="utf-8")) if meta_path.is_file() else {}
    tp_path = mark_dir / "teleport.txt"
    teleport = tp_path.read_text(encoding="utf-8").strip() if tp_path.is_file() else meta.get("teleport", "")

    pts_rows = read_tsv(mark_dir / "frames_pts.tsv")
    tel_rows = read_tsv(mark_dir / "telemetry_30s.tsv")
    mark_t_sec = float(meta.get("t_sec", float(tel_rows[-1]["t_sec"]) if tel_rows else 0.0))

    clip_info = scan_clip_keyframes_and_flicker(mark_dir, pts_rows, mark_t_sec)
    chart_name, events, ft_stats = render_frametime_chart(mark_dir, tel_rows, mark_t_sec)

    # Mark frame duration from telemetry
    mark_frame = int(meta.get("frame", -1))
    mark_frame_ms = None
    for r in reversed(tel_rows):
        if int(r["frame"]) == mark_frame:
            mark_frame_ms = float(r["frame_ms"])
            break

    w = meta.get("world", {})
    cands = clip_info["candidates"]
    cont = clip_info["frame_continuity"]
    gap_cnt = len(cont["gaps"]) if cont else 0

    # Write concise Markdown summary
    md_lines = [
        f"# Issue Mark #{meta.get('mark_index', '?')} (`{mark_dir.name}`)",
        "",
        f"- **Frame / Time**: Frame `#{mark_frame}` (wf `#{meta.get('wf', '?')}`), `t_sec={mark_t_sec:.3f}s`, `t_anc={meta.get('t_anc', -1):.3f}s`, Mode=`{meta.get('mode', '?')}`",
        f"- **Marked Frame Duration**: `{mark_frame_ms:.2f} ms`" if mark_frame_ms is not None else "- **Marked Frame Duration**: N/A",
        f"- **Replay Clip**: `{clip_info['decoded_frames']}` frames (`{meta.get('clip_span_sec', 0):.2f}s`, `{meta.get('clip_mp4_bytes', 0)/(1024*1024):.2f} MiB`, `{clip_info['width']}x{clip_info['height']}`, gaps=`{gap_cnt}`, dropped_3d=`{meta.get('dropped_3d', 0)}`)",
        f"- **Telemetry Window**: `{len(tel_rows)}` frames (`{meta.get('telemetry_span_sec', 0):.2f}s`), avg=`{ft_stats.get('avg_ms', 0):.2f} ms`, p99=`{ft_stats.get('p99_ms', 0):.2f} ms`, max=`{ft_stats.get('max_ms', 0):.2f} ms`, `>50ms={int(ft_stats.get('gt50', 0))}`",
        f"- **Teleport Preset**: `{teleport}`",
        f"- **World State**: ped=`{w.get('ped')}` heading=`{w.get('ped_heading_deg')}`, cam_hp=`({w.get('cam_heading_deg')}, {w.get('cam_pitch_deg')})`, clock=`{w.get('clock')}`, weather=`{w.get('weather_prev')}->{w.get('weather_next')}`",
        "",
        f"## A-B-A Flicker Candidates (`{len(cands)}` hits, score >= 80 or tint >= 2)",
    ]
    if cands:
        md_lines.append("| clip_idx | frame | rel_sec | score | count | peak | novel | tint | blk (x,y) |")
        md_lines.append("|---:|---:|---:|---:|---:|---:|---:|---:|---|")
        for c in cands[:15]:
            md_lines.append(
                f"| {c['clip_idx']} | {c['frame']} | {c['rel_sec']:+.3f}s | {c['score']} | {c['count']} | {c['peak']} | {c['novel']} | {c['tint']} | ({c['x']},{c['y']}) |"
            )
    else:
        md_lines.append("No A-B-A single-frame flicker candidates detected above threshold.")

    md_lines.append("")
    md_lines.append(f"## Events in 30s Telemetry Window (`{len(events)}` events)")
    if events:
        md_lines.append("| rel_sec | frame | kind | frame_ms | detail |")
        md_lines.append("|---:|---:|---|---:|---|")
        for ev in events[:40]:
            md_lines.append(f"| {ev['rel_sec']:+.2f}s | {ev['frame']} | {ev['kind']} | {ev['frame_ms']:.2f} | {ev['detail']} |")
    else:
        md_lines.append("No PSO fresh compiles, >50ms stutters, or large texture bursts in the 30s window.")

    (mark_dir / "summary.md").write_text("\n".join(md_lines) + "\n", encoding="utf-8")

    # Write self-contained HTML summary page
    ev_rows_html = "\n".join(
        f"<tr><td>{ev['rel_sec']:+.2f}s</td><td>#{ev['frame']}</td><td><span class='badge {html.escape(ev['kind'])}'>{html.escape(ev['kind'])}</span></td><td>{ev['frame_ms']:.2f} ms</td><td>{html.escape(ev['detail'])}</td></tr>"
        for ev in events[:60]
    ) or "<tr><td colspan='5' class='muted'>30s 回溯窗口内无前台 PSO 现编、&gt;50 ms 卡顿或大规模贴图突发。</td></tr>"

    cand_rows_html = "\n".join(
        f"<tr><td>{c['clip_idx']}</td><td>#{c['frame']}</td><td>{c['rel_sec']:+.3f}s</td><td><b>{c['score']}</b></td><td>{c['count']}</td><td>{c['peak']}</td><td>{c['novel']}</td><td>{c['tint']}</td><td>({c['x']},{c['y']})</td></tr>"
        for c in cands[:25]
    ) or "<tr><td colspan='9' class='muted'>未检出高于阈值 (score &ge; 80 或 tint &ge; 2) 的单帧 A-B-A 闪烁候选。</td></tr>"

    triplet_imgs_html = "\n".join(
        f"<div class='tri'><div class='cap'>Candidate clip #{c['clip_idx']} / game frame #{c['frame']} ({c['rel_sec']:+.3f}s) — score={c['score']}, peak={c['peak']}, novel={c['novel']}, blk=({c['x']},{c['y']})</div><img src='{html.escape(c['triplet_png'])}' alt='triplet'></div>"
        for c in clip_info["triplets"]
    )

    frame_png_html = (
        "<img src='frame.png' alt='Marked Frame' class='hero'>"
        if (mark_dir / "frame.png").is_file()
        else "<p class='muted'>(frame.png unavailable)</p>"
    )
    clip_html = (
        "<video controls preload='metadata' class='hero' src='clip.mp4'></video>"
        if (mark_dir / "clip.mp4").is_file()
        else "<p class='muted'>(clip.mp4 unavailable — e.g. WARP mode)</p>"
    )
    kf_html = (
        f"<img src='{html.escape(clip_info['keyframes_png'])}' alt='Keyframes' class='hero'>"
        if clip_info["keyframes_png"]
        else "<p class='muted'>(no keyframes)</p>"
    )
    chart_html = (
        f"<img src='{html.escape(chart_name)}' alt='Frame Time Chart' class='hero'>"
        if chart_name
        else "<p class='muted'>(no telemetry)</p>"
    )

    page = f"""<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<title>GTA VI Issue Mark #{meta.get('mark_index', '?')} ({html.escape(mark_dir.name)})</title>
<style>
  body {{ font-family: "Segoe UI", system-ui, sans-serif; background: #101318; color: #e6ecf5; margin: 0; padding: 24px; }}
  h1, h2 {{ margin: 0 0 12px; font-weight: 600; }}
  h2 {{ margin-top: 28px; border-bottom: 1px solid #262e3d; padding-bottom: 6px; font-size: 18px; }}
  .grid {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(220px, 1fr)); gap: 12px; margin: 14px 0; }}
  .card {{ background: #181d26; border: 1px solid #283142; border-radius: 8px; padding: 12px 14px; }}
  .k {{ font-size: 12px; color: #90a0b8; }}
  .v {{ font-size: 17px; font-weight: 600; margin-top: 4px; }}
  .tp {{ background: #141922; border: 1px solid #2e425e; border-radius: 6px; padding: 10px 12px; font-family: Consolas, monospace; font-size: 13px; color: #7cd4ff; word-break: break-all; }}
  .hero {{ width: 100%; max-width: 1440px; border-radius: 6px; border: 1px solid #2a3344; display: block; margin-top: 8px; }}
  .split {{ display: grid; grid-template-columns: 1fr 1fr; gap: 16px; }}
  @media (max-width: 1100px) {{ .split {{ grid-template-columns: 1fr; }} }}
  table {{ width: 100%; border-collapse: collapse; margin-top: 8px; font-size: 13px; background: #161b23; }}
  th, td {{ border: 1px solid #262e3d; padding: 6px 8px; text-align: left; }}
  th {{ background: #1e2532; color: #b9c7db; }}
  .muted {{ color: #8c9ab0; }}
  .badge {{ padding: 2px 6px; border-radius: 4px; font-size: 11px; font-weight: 600; }}
  .PSO_FRESH {{ background: #5a3e0a; color: #ffd166; }}
  .STUTTER\\>50ms {{ background: #5c1922; color: #ff8b94; }}
  .TEX_BURST {{ background: #0f3f44; color: #72efdd; }}
  .MODE {{ background: #26334d; color: #9ec5fe; }}
  .tri {{ margin-top: 12px; }}
  .tri .cap {{ font-size: 13px; color: #ffd166; margin-bottom: 4px; font-family: Consolas, monospace; }}
  .tri img {{ width: 100%; max-width: 1440px; border: 1px solid #3c2a2e; border-radius: 6px; }}
</style>
</head>
<body>
  <h1>GTA VI 手玩问题标记 #{meta.get('mark_index', '?')} — <code>{html.escape(mark_dir.name)}</code></h1>
  <div class="grid">
    <div class="card"><div class="k">标记帧 / 模式</div><div class="v">#{mark_frame} ({html.escape(str(meta.get('mode', '?')))})</div></div>
    <div class="card"><div class="k">按键当帧耗时</div><div class="v">{f"{mark_frame_ms:.2f} ms" if mark_frame_ms is not None else "N/A"}</div></div>
    <div class="card"><div class="k">回溯片段</div><div class="v">{clip_info['decoded_frames']} 帧 / {meta.get('clip_span_sec', 0):.2f}s (缺帧={gap_cnt}, 3D丢帧={meta.get('dropped_3d', 0)})</div></div>
    <div class="card"><div class="k">30s 帧耗时 (均值 / P99 / 最大)</div><div class="v">{ft_stats.get('avg_ms', 0):.2f} / {ft_stats.get('p99_ms', 0):.2f} / {ft_stats.get('max_ms', 0):.2f} ms</div></div>
    <div class="card"><div class="k">A-B-A 闪烁候选</div><div class="v">{len(cands)} 处</div></div>
  </div>

  <h2>一键复现传送预设 (<code>GTA6_TELEPORT</code>)</h2>
  <div class="tp">{html.escape(teleport)}</div>

  <div class="split">
    <div><h2>按键当帧无损截图 (<code>frame.png</code>)</h2>{frame_png_html}</div>
    <div><h2>回溯视频 (<code>clip.mp4</code>, {clip_info['width']}x{clip_info['height']})</h2>{clip_html}</div>
  </div>

  <h2>回溯关键帧拼图 (<code>keyframes.png</code>)</h2>
  {kf_html}

  <h2>前 30 秒帧耗时曲线 (<code>frametime_chart.png</code>)</h2>
  {chart_html}

  <h2>A-B-A 单帧闪烁扫描结果 (<code>tools/bench/flicker/detect.rs</code>)</h2>
  <table>
    <thead><tr><th>clip_idx</th><th>游戏帧号</th><th>相对标记时刻</th><th>score</th><th>count</th><th>peak</th><th>novel</th><th>tint</th><th>网格(160x90)</th></tr></thead>
    <tbody>{cand_rows_html}</tbody>
  </table>
  {triplet_imgs_html}

  <h2>30 秒窗口事件列表 (PSO 现编 / &gt;50 ms 卡顿 / 贴图突发 / 模式切换)</h2>
  <table>
    <thead><tr><th>相对时刻</th><th>游戏帧号</th><th>类型</th><th>当帧耗时</th><th>详情</th></tr></thead>
    <tbody>{ev_rows_html}</tbody>
  </table>
</body>
</html>
"""
    (mark_dir / "summary.html").write_text(page, encoding="utf-8")

    return {
        "dir": mark_dir.name,
        "mark_index": meta.get("mark_index", "?"),
        "frame": mark_frame,
        "mode": meta.get("mode", "?"),
        "mark_frame_ms": mark_frame_ms,
        "clip_frames": clip_info["decoded_frames"],
        "clip_span_sec": meta.get("clip_span_sec", 0.0),
        "gaps": gap_cnt,
        "dropped": meta.get("dropped_3d", meta.get("dropped_total", 0)),
        "flicker_hits": len(cands),
        "events": len(events),
        "teleport": teleport,
    }


def write_session_index(session_dir: Path, rows: list[dict[str, Any]]) -> Path:
    def fmt_ms(v: float | None) -> str:
        return f"{v:.2f} ms" if v is not None else "N/A"

    items = "\n".join(
        f"<tr><td><a href='{html.escape(r['dir'])}/summary.html'>{html.escape(r['dir'])}</a></td>"
        f"<td>#{r['frame']}</td><td>{html.escape(str(r['mode']))}</td>"
        f"<td>{fmt_ms(r['mark_frame_ms'])}</td>"
        f"<td>{r['clip_frames']}f / {r['clip_span_sec']:.2f}s (gaps={r['gaps']})</td>"
        f"<td>{r['flicker_hits']}</td><td>{r['events']}</td>"
        f"<td><code>{html.escape(r['teleport'])}</code></td></tr>"
        for r in rows
    )
    html_doc = f"""<!doctype html>
<html lang="zh-CN">
<head><meta charset="utf-8"><title>GTA VI Session Marks - {html.escape(session_dir.name)}</title>
<style>
  body {{ font-family: "Segoe UI", system-ui, sans-serif; background: #101318; color: #e6ecf5; padding: 24px; }}
  table {{ width: 100%; border-collapse: collapse; font-size: 13px; background: #161b23; }}
  th, td {{ border: 1px solid #262e3d; padding: 8px; text-align: left; }}
  th {{ background: #1e2532; }}
  a {{ color: #7cd4ff; }}
  code {{ font-size: 12px; color: #b8e1ff; }}
</style></head>
<body>
  <h1>GTA VI 游玩会话标记总览 — <code>{html.escape(session_dir.name)}</code> ({len(rows)} 个标记)</h1>
  <table>
    <thead><tr><th>标记目录</th><th>帧号</th><th>模式</th><th>当帧耗时</th><th>回溯片段</th><th>闪烁候选</th><th>事件数</th><th>传送预设</th></tr></thead>
    <tbody>{items}</tbody>
  </table>
</body></html>
"""
    idx_path = session_dir / "index.html"
    idx_path.write_text(html_doc, encoding="utf-8")
    return idx_path


def main() -> int:
    ap = argparse.ArgumentParser(description="Summarize GTA VI User Issue Marks + run A-B-A flicker scan.")
    ap.add_argument("target", type=Path, help="Session directory (containing mark_*) or a single mark_* directory.")
    args = ap.parse_args()

    target = args.target.resolve()
    if not target.is_dir():
        print(f"ERROR: directory not found: {target}", file=sys.stderr)
        return 1

    if (target / "mark.json").is_file() or (target / "telemetry_30s.tsv").is_file():
        marks = [target]
        is_session = False
    else:
        marks = sorted([p for p in target.iterdir() if p.is_dir() and p.name.startswith("mark_")])
        is_session = True

    if not marks:
        print(f"No mark_* directories found under {target}")
        return 0

    rows = []
    for m in marks:
        info = summarize_one_mark(m)
        rows.append(info)
        print(
            f"[OK] {m.name}: frame=#{info['frame']} mode={info['mode']} "
            f"clip={info['clip_frames']}f/{info['clip_span_sec']:.2f}s(gaps={info['gaps']},drop={info['dropped']}) "
            f"flicker_hits={info['flicker_hits']} events={info['events']} -> {m / 'summary.html'}"
        )

    if is_session:
        idx = write_session_index(target, rows)
        print(f"[SESSION INDEX] {idx}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
