import os
import sys
import json
import numpy as np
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


# Static architectural / wall / road / building ROI boxes (2560x1440 space: (x0, y0, x1, y1))
# Chosen on rigid static geometry (walls, ceiling beams, cabinets, buildings, road curb/signs)
# while excluding moving vehicles/pedestrians, TV video screen, and HUD corner.
PRESET_STATIC_ROIS = {
    "living_room": [
        ("天花板木梁与吊扇后墙", (420, 20, 2240, 420)),
        ("右侧厨房橱柜与吧台柱", (1680, 320, 2400, 900)),
    ],
    "bathroom_mirror": [
        ("左侧墙面与藤架", (30, 80, 650, 1320)),
        ("右侧瓷砖墙与镜框外墙", (1420, 120, 2360, 1320)),
    ],
    "keys_stop_corner": [
        ("左侧街角房屋立面与STOP路牌", (40, 560, 880, 830)),
        ("右侧近处静态碎石路肩与草坡", (1480, 980, 2460, 1380)),
    ],
    "city_center": [
        ("左侧大楼立面与空中连廊", (60, 40, 2080, 540)),
        ("右侧大楼立面与近处静态地面", (2100, 120, 2520, 760)),
    ],
}


def compute_roi_diff(img_a: np.ndarray, img_b: np.ndarray, rois):
    diffs = []
    sq_diffs = []
    tot_px = 0
    for _label, (x0, y0, x1, y1) in rois:
        a = img_a[y0:y1, x0:x1, :].astype(np.float32)
        b = img_b[y0:y1, x0:x1, :].astype(np.float32)
        d = np.abs(a - b)
        diffs.append(float(d.sum()))
        sq_diffs.append(float((d * d).sum()))
        tot_px += d.size
    mad_255 = sum(diffs) / max(1, tot_px)
    rmse_255 = float(np.sqrt(sum(sq_diffs) / max(1, tot_px)))
    return {
        "channels_evaluated": tot_px,
        "pixels_evaluated": tot_px // 3,
        "mad_255": round(mad_255, 3),
        "mad_pct": round(mad_255 * 100.0 / 255.0, 3),
        "rmse_255": round(rmse_255, 3),
    }


def build_preset_sheet(preset: str, img_paths, labels, out_jpg: str):
    assert len(img_paths) == 3, "Expected 3 consecutive run screenshots"
    rois = PRESET_STATIC_ROIS.get(
        preset, [("上方静态建筑/墙面区", (120, 80, 2440, 620))]
    )
    arrs = [np.array(Image.open(p).convert("RGB")) for p in img_paths]
    d12 = compute_roi_diff(arrs[0], arrs[1], rois)
    d23 = compute_roi_diff(arrs[1], arrs[2], rois)
    d13 = compute_roi_diff(arrs[0], arrs[2], rois)
    mean_mad = round((d12["mad_255"] + d23["mad_255"] + d13["mad_255"]) / 3.0, 3)
    mean_pct = round((d12["mad_pct"] + d23["mad_pct"] + d13["mad_pct"]) / 3.0, 3)

    # 3-panel horizontal composite: 3 * 836 + 4 * 12 = 2556 px (<= 2560 px)
    cell_w = 836
    cell_h = 470
    pad = 12
    hdr_h = 84
    lbl_h = 36
    tot_w = pad + 3 * (cell_w + pad)
    tot_h = hdr_h + lbl_h + cell_h + pad

    canvas = Image.new("RGB", (tot_w, tot_h), (18, 20, 25))
    draw = ImageDraw.Draw(canvas)
    f_title = load_font(22)
    f_sub = load_font(17)
    f_lbl = load_font(17)

    roi_desc = " + ".join(f"{nm}[{x0}..{x1},{y0}..{y1}]" for nm, (x0, y0, x1, y1) in rois)
    draw.text(
        (16, 12),
        f"传送验收 [{preset}] 连续 3 次启动流送稳定后同一时刻截图 | 静止区平均像素差 MAD={mean_mad}/255 ({mean_pct}%)",
        fill=(242, 246, 252),
        font=f_title,
    )
    draw.text(
        (16, 46),
        f"静止区={roi_desc} | Run1-2 MAD={d12['mad_255']}({d12['mad_pct']}%) | Run2-3 MAD={d23['mad_255']}({d23['mad_pct']}%) | Run1-3 MAD={d13['mad_255']}({d13['mad_pct']}%)",
        fill=(192, 208, 228),
        font=f_sub,
    )

    sx = cell_w / 2560.0
    sy = cell_h / 1440.0
    for idx in range(3):
        x0 = pad + idx * (cell_w + pad)
        y0 = hdr_h
        draw.rectangle([x0, y0, x0 + cell_w, y0 + lbl_h], fill=(32, 54, 72))
        draw.text((x0 + 8, y0 + 7), labels[idx], fill=(248, 250, 252), font=f_lbl)
        im = Image.fromarray(arrs[idx]).resize((cell_w, cell_h), Image.Resampling.LANCZOS)
        d_im = ImageDraw.Draw(im)
        for _nm, (rx0, ry0, rx1, ry1) in rois:
            d_im.rectangle(
                [int(rx0 * sx), int(ry0 * sy), int(rx1 * sx), int(ry1 * sy)],
                outline=(80, 230, 120),
                width=2,
            )
        canvas.paste(im, (x0, y0 + lbl_h))

    os.makedirs(os.path.dirname(out_jpg), exist_ok=True)
    for q in [88, 82, 76, 70]:
        canvas.save(out_jpg, "JPEG", quality=q, optimize=True)
        if os.path.getsize(out_jpg) < 1950 * 1024:
            break

    return {
        "preset": preset,
        "out_jpg": out_jpg,
        "size_kb": round(os.path.getsize(out_jpg) / 1024.0, 1),
        "rois": rois,
        "d12": d12,
        "d23": d23,
        "d13": d13,
        "mean_mad_255": mean_mad,
        "mean_mad_pct": mean_pct,
    }


if __name__ == "__main__":
    cfg = json.loads(sys.argv[1])
    res = build_preset_sheet(cfg["preset"], cfg["paths"], cfg["labels"], cfg["out_jpg"])
    print(json.dumps(res, ensure_ascii=False))
