import os
import re
import glob
import json
import sys
import argparse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from verify_teleport_3x import build_preset_sheet

ap = argparse.ArgumentParser(
    description="Build the 4-per-preset teleport acceptance contact sheets (reads <base-runs>/acc_<preset>_r{1,2,3})."
)
ap.add_argument("--base-runs", required=True, help="Root directory holding the acc_<preset>_r<N> run directories")
ap.add_argument("--rep-dir", required=True, help="Output directory for the contact sheets and teleport_acceptance_summary.json")
_args = ap.parse_args()

base_runs = _args.base_runs
rep_dir = _args.rep_dir
os.makedirs(rep_dir, exist_ok=True)


def classify_spawn(px, py):
    if abs(px - (-2347.4)) < 1.5 and abs(py - (-5534.0)) < 1.5:
        return "BATHROOM"
    if abs(px - (-2353.66)) < 1.5 and abs(py - (-5527.43)) < 1.5:
        return "TV"
    if abs(px - (-2352.0)) < 2.0 and abs(py - (-5520.5)) < 2.5:
        return "TERRARIUM"
    return f"({px:.1f},{py:.1f})"


presets = [
    ("living_room", "01_teleport_living_room.jpg"),
    ("bathroom_mirror", "02_teleport_bathroom_mirror.jpg"),
    ("keys_stop_corner", "03_teleport_keys_stop_corner.jpg"),
    ("city_center", "04_teleport_city_center.jpg"),
]

all_res = []
for preset, jpg_name in presets:
    paths = []
    labels = []
    runs_meta = []
    for i in (1, 2, 3):
        rdir = os.path.join(base_runs, f"acc_{preset}_r{i}")
        caps = sorted(glob.glob(os.path.join(rdir, "captures", "out_f*.png")))
        assert len(caps) >= 1, f"Missing capture in {rdir}"
        cap_p = caps[0]
        plat_p = os.path.join(rdir, "gta6pc.log")
        txt = open(plat_p, "r", encoding="utf-8", errors="replace").read()
        m_iss = re.search(
            r"\[TELEPORT_ISSUED\].*?from_ped=\(([-0-9.]+),([-0-9.]+),([-0-9.]+)\)", txt
        )
        m_set = re.search(
            r"\[TELEPORT_SETTLED\] preset='([^']+)' timeout=(\w+) t_anc=([0-9.]+)s warp_wait=([0-9.]+)s post_place=([0-9.]+)s ds_last=\(([^)]+)\) ped=\(([-0-9.]+), ([-0-9.]+), ([-0-9.]+), h=([-0-9.]+)deg\) cam=\(([-0-9.]+), ([-0-9.]+), ([-0-9.]+), h=([-0-9.]+)deg, p=([-0-9.]+)deg, fov=([-0-9.]+)deg\) clock=([0-9:]+)\(paused=(\d+)\) weather=\(([^)]+)\)",
            txt,
        )
        assert m_set, f"Missing TELEPORT_SETTLED in {plat_p}"
        fx, fy, fz = (
            (float(m_iss.group(1)), float(m_iss.group(2)), float(m_iss.group(3)))
            if m_iss
            else (0.0, 0.0, 0.0)
        )
        sp_tag = classify_spawn(fx, fy)
        t_anc = float(m_set.group(3))
        timeout = m_set.group(2)
        px, py, pz = float(m_set.group(7)), float(m_set.group(8)), float(m_set.group(9))
        ch, cp = float(m_set.group(14)), float(m_set.group(15))
        lbl = f"Run #{i} (出生:{sp_tag}) t_anc={t_anc:.1f}s | ped=({px:.2f},{py:.2f},{pz:.2f}) h={ch:.1f}° p={cp:.1f}°"
        paths.append(cap_p)
        labels.append(lbl)
        runs_meta.append(
            {
                "run": f"acc_{preset}_r{i}",
                "from_spawn": sp_tag,
                "from_ped": [fx, fy, fz],
                "timeout": timeout,
                "settle_t_anc": t_anc,
                "warp_wait_s": float(m_set.group(4)),
                "post_place_s": float(m_set.group(5)),
                "ds_last": m_set.group(6),
                "ped": [px, py, pz, float(m_set.group(10))],
                "cam": [
                    float(m_set.group(11)),
                    float(m_set.group(12)),
                    float(m_set.group(13)),
                    ch,
                    cp,
                ],
                "clock": m_set.group(17),
                "weather": m_set.group(19),
                "capture": cap_p,
            }
        )
    out_jpg = os.path.join(rep_dir, jpg_name)
    sheet_info = build_preset_sheet(preset, paths, labels, out_jpg)
    sheet_info["runs"] = runs_meta
    all_res.append(sheet_info)
    print(
        f"[{preset}] {out_jpg} ({sheet_info['size_kb']} KB) | timeout={[r['timeout'] for r in runs_meta]} | spawns={[r['from_spawn'] for r in runs_meta]} | mean_MAD={sheet_info['mean_mad_255']}/255 ({sheet_info['mean_mad_pct']}%)"
    )

with open(
    os.path.join(rep_dir, "teleport_acceptance_summary.json"), "w", encoding="utf-8"
) as f:
    json.dump(all_res, f, ensure_ascii=False, indent=2)
