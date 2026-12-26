#!/usr/bin/env python3
"""
Round 59 (F-15) Offline GPU Graphics/Mesh/Compute Shader Audit (Strictly Read-Only):
Extracts from assets/shaders.rpf (w64) ALL shaders matching cable/rope/cloth/secmo,
disassembles representative VS/DS_MS/GS/CS shaders (all cable:*, rope_standard:*, cloth*:*,
plus sample *secmo* VS/MS), and verifies:
  1) Whether ANY non-CS shader performs stateful UAV writes or 30/60 Hz time integration.
  2) How cable:MSTS_* and rope_standard VS/MS consume CPU parameters/buffers.
  3) How *secmo* VS/MS consume the Dual-Quaternion buffer (same 16-byte fp16 DQ format as ped_skinning_cs?).

Writes to build/runs/r59_f15_cloth/static/f15_gfx_shaders.txt.
"""
from __future__ import annotations

import re
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "frame_census"))
from scan_dxil_census import W64_RPF, DXC_EXE, extract_rpf_shaders, unpack_shader_payload  # type: ignore

OUT_DIR = ROOT / "build" / "runs" / "r59_f15_cloth" / "static"
OUT_DIR.mkdir(parents=True, exist_ok=True)
OUT_FILE = OUT_DIR / "f15_gfx_shaders.txt"


def disasm_one(dxbc: bytes, td: Path, tag: str) -> str:
    fp = td / f"{tag}.dxbc"
    fp.write_bytes(dxbc)
    cp = subprocess.run(
        [str(DXC_EXE), "-dumpbin", str(fp)],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
    )
    fp.unlink(missing_ok=True)
    return cp.stdout if cp.returncode == 0 else f"[ERR rc={cp.returncode}]"


def main() -> None:
    lines: list[str] = []
    def w(s: str = "") -> None:
        lines.append(s)

    print("[F15 GFX] Parsing assets/shaders.rpf ...")
    sha, g6pr, recs = extract_rpf_shaders(W64_RPF)
    w(f"RPF SHA-256: {sha}  total_records={len(recs)}")

    kw = re.compile(r"cloth|rope|cable|secmo|ribbon|flag|banner|verlet|jiggle", re.I)
    matched = [r for r in recs if kw.search(r["name"])]
    by_stage = Counter(r["stage"] for r in matched)
    by_fam = Counter(r["name"].split(":")[0] for r in matched)
    w(f"Matched {len(matched)} shader records across stages: {dict(by_stage)}")
    w(f"Families ({len(by_fam)}):")
    for fam, cnt in by_fam.most_common(60):
        stages = sorted({r["stage"] for r in matched if r["name"].split(":")[0] == fam})
        w(f"  {fam:50s} count={cnt:4d} stages={stages}")

    # Pick unique blobs to disassemble:
    # 1. ALL non-PS cable:* and rope*:* and cloth*:* (up to 40)
    # 2. Sample *secmo* VS and DS_MS (up to 15)
    targets = []
    seen_hash = set()
    for r in matched:
        if r["stage"] == "PS":
            continue
        fam = r["name"].split(":")[0].lower()
        h = r["inline_hash"]
        if h in seen_hash:
            continue
        if fam in ("cable", "rope_standard", "clothcompute") or "rope" in fam or "cable" in fam or "cloth" in fam:
            seen_hash.add(h)
            targets.append(r)
    secmo_added = 0
    for r in matched:
        if r["stage"] in ("VS", "DS_MS", "HS_AS") and "secmo" in r["name"].lower():
            h = r["inline_hash"]
            if h not in seen_hash:
                seen_hash.add(h)
                targets.append(r)
                secmo_added += 1
                if secmo_added >= 12:
                    break

    w(f"\nDisassembling {len(targets)} unique non-PS F-15 shader blobs ...")
    with tempfile.TemporaryDirectory(prefix="f15_gfx_") as td_s:
        td = Path(td_s)
        for idx, r in enumerate(targets):
            dxbc = unpack_shader_payload(r["payload"])
            ll = disasm_one(dxbc, td, f"s{idx}")
            ll_lines = ll.splitlines()
            uav_st = [l.strip() for l in ll_lines if "BufferStore" in l or "textureStore" in l or "atomicBinOp" in l]
            trig = [l.strip() for l in ll_lines if any(k in l for k in ("; Sin(", "; Cos(", "; Exp(", "; Log("))]
            f16 = [l.strip() for l in ll_lines if "legacyF16ToF32" in l]
            const30 = [l.strip() for l in ll_lines if any(k in l for k in ("3.000000e+01", "6.000000e+01", "3.333333e-02", "1.666667e-02", "0x3FA11111", "0x3F911111"))]
            cb_n = sum(1 for l in ll_lines if "cbufferLoad" in l)
            ld_n = sum(1 for l in ll_lines if "rawBufferLoad" in l or "bufferLoad" in l)
            w(f"  [{r['stage']:5s}] {r['name']} (hash={r['inline_hash']:016x}, lines={len(ll_lines)}): CB={cb_n} LD={ld_n} UAV_ST={len(uav_st)} trig/exp={len(trig)} f16={len(f16)} c30={len(const30)}")
            for s in uav_st[:3]:
                w(f"      UAV_ST: {s}")
            for s in const30[:4]:
                w(f"      C30:    {s}")
            for s in trig[:4]:
                w(f"      TRIG:   {s}")

            # Dump full DXIL for 1 cable:MSTS_VS_PNTri and 1 rope_standard VS/MS into static/
            if r["name"].startswith("cable:MSTS_VS_PNTri_403d") or (r["name"].startswith("rope_standard:") and r["stage"] in ("VS", "DS_MS") and idx < 20):
                safe = re.sub(r"[^A-Za-z0-9_.-]+", "_", f"{r['stage']}_{r['name']}")
                (OUT_DIR / f"{safe}.ll").write_text(ll, encoding="utf-8")

    OUT_FILE.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"[F15 GFX] Wrote {OUT_FILE} ({len(lines)} lines)")


if __name__ == "__main__":
    main()
