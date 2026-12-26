import os
import re
import sys
import json
from PIL import Image, ImageDraw, ImageFont


def load_font(size: int):
    for p in [
        r"C:\Windows\Fonts\msyhbd.ttc",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
    ]:
        if os.path.exists(p):
            try:
                return ImageFont.truetype(p, size)
            except Exception:
                pass
    return ImageFont.load_default()


def parse_frame_t(path: str):
    base = os.path.basename(path)
    m = re.search(r"out_f(\d+)_t([0-9.]+)s\.png", base)
    if m:
        return int(m.group(1)), float(m.group(2))
    return 0, 0.0


def parse_cam_samples(plat_log: str):
    samples = []
    if not plat_log or not os.path.exists(plat_log):
        return samples
    pat = re.compile(
        r"\[(?:PRINT_POS|TELEPORT_SETTLED)\].*?t_anc=([0-9.]+)s.*?cam=\(\s*([-0-9.]+),\s*([-0-9.]+),\s*([-0-9.]+)"
    )
    with open(plat_log, "r", encoding="utf-8", errors="replace") as f:
        for line in f:
            m = pat.search(line)
            if m:
                samples.append(
                    (
                        float(m.group(1)),
                        float(m.group(2)),
                        float(m.group(3)),
                        float(m.group(4)),
                    )
                )
    return samples


def lookup_cam(samples, t_anc: float):
    if not samples:
        return None
    best = min(samples, key=lambda s: abs(s[0] - t_anc))
    return (best[1], best[2], best[3])


def build_contact_sheet(
    title: str, sub: str, cap_dir: str, w0: float, w1: float, out_jpg: str, plat_log: str = ""
):
    files = sorted(
        [
            os.path.join(cap_dir, f)
            for f in os.listdir(cap_dir)
            if f.startswith("out_f") and f.endswith(".png")
        ],
        key=lambda p: parse_frame_t(p)[0],
    )
    assert len(files) >= 2, f"Not enough captures in {cap_dir}"
    cam_samples = parse_cam_samples(plat_log)

    cols = 3 if len(files) <= 9 else 4
    rows = (len(files) + cols - 1) // cols
    pad = 10
    cell_w = (2550 - pad * (cols + 1)) // cols
    cell_h = int(round(cell_w * 9.0 / 16.0))
    hdr_h = 80
    lbl_h = 36
    tot_w = pad + cols * (cell_w + pad)
    tot_h = hdr_h + rows * (cell_h + lbl_h + pad) + pad

    canvas = Image.new("RGB", (tot_w, tot_h), (18, 20, 25))
    draw = ImageDraw.Draw(canvas)
    f_title = load_font(22)
    f_sub = load_font(17)
    f_lbl = load_font(15)

    draw.text((16, 12), title, fill=(242, 246, 252), font=f_title)
    draw.text((16, 44), sub, fill=(192, 210, 232), font=f_sub)

    items_meta = []
    for idx, p in enumerate(files):
        fnum, t_anc = parse_frame_t(p)
        if t_anc < w0:
            role = "窗口前"
            bg = (48, 62, 84)
        elif t_anc <= w1 + 0.35:
            role = "窗口内"
            bg = (24, 66, 42)
        else:
            role = "窗口后"
            bg = (68, 52, 28)
        r = idx // cols
        c = idx % cols
        x0 = pad + c * (cell_w + pad)
        y0 = hdr_h + r * (cell_h + lbl_h + pad)
        draw.rectangle([x0, y0, x0 + cell_w, y0 + lbl_h], fill=bg)
        cam_xyz = lookup_cam(cam_samples, t_anc)
        if cam_xyz is not None:
            cap_lbl = f"#{idx + 1}[{role}] f{fnum:05d} t_anc={t_anc:.1f}s | cam=({cam_xyz[0]:.1f},{cam_xyz[1]:.1f},{cam_xyz[2]:.1f})"
        else:
            cap_lbl = f"#{idx + 1} [{role}] Frame #{fnum:05d} | t_anc={t_anc:.1f}s"
        draw.text((x0 + 8, y0 + 7), cap_lbl, fill=(248, 250, 252), font=f_lbl)
        im = Image.open(p).convert("RGB").resize((cell_w, cell_h), Image.Resampling.LANCZOS)
        canvas.paste(im, (x0, y0 + lbl_h))
        items_meta.append(
            {
                "file": os.path.basename(p),
                "frame": fnum,
                "t_anc": t_anc,
                "role": role,
                "cam": cam_xyz,
            }
        )

    os.makedirs(os.path.dirname(out_jpg), exist_ok=True)
    for q in [86, 80, 74, 68, 62]:
        canvas.save(out_jpg, "JPEG", quality=q, optimize=True)
        if os.path.getsize(out_jpg) < 1950 * 1024:
            break

    return {
        "out_jpg": out_jpg,
        "size_kb": round(os.path.getsize(out_jpg) / 1024.0, 1),
        "count": len(files),
        "items": items_meta,
    }


if __name__ == "__main__":
    cfg = json.loads(sys.argv[1])
    res = build_contact_sheet(
        cfg["title"],
        cfg["sub"],
        cfg["cap_dir"],
        cfg["w0"],
        cfg["w1"],
        cfg["out_jpg"],
        cfg.get("plat_log", ""),
    )
    print(json.dumps(res, ensure_ascii=False))
