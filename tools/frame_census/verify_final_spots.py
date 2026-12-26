#!/usr/bin/env python3
"""
R58 Final Surgical Spot-Check (Read-Only, <10s, zero full-.text scans):
Directly disassembles exact target RVAs discovered in verify_remaining_targets.py:
  1. ShallowWaterSim (0x02e779c0, 0x05c408a0, 0x05d15850, 0x02e78890) & WaterSimMgr (0x01e49230)
  2. trailmapCompute (0x00ccb860)
  3. weathering CBV & dispatch (0x0202df20, 0x0202e180, 0x0359ded0, 0x03561180)
  4. weatherParticle CBV & dispatch (0x011a8c00, 0x033a1470)
  5. WindNew dispatch & smoothing (0x001f4640, 0x00978be0, 0x050d7cd0)
  6. ptxu_Dampening Update (0x055a43b0 full) & ptxu_Age Update (0x0524cff0 full)
  7. Line 3.2 top genuine dt_game + 30/60Hz functions (0x002d1a50, 0x00361fd0, 0x0056d9a0,
     0x00605a10, 0x00836e30, 0x009e5ce0, 0x00b74dd0, 0x02371b40, 0x0257f820, 0x02d2e2b0,
     0x03284140, 0x0380c710, 0x01853940, 0x018e53e0, 0x01991060, 0x02076910, 0x02548340)
  8. Remaining DXIL checks: GpuParticleUpdate damping/velocity, vfx_proj_decal_trail
     CS_UpdateProjDecalTrails, scattering_transmittance_system temporal/TimeSliced,
     water_combined_reflections & water_shading temporal shaders.
"""
from __future__ import annotations

import pathlib
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from inspect_exe_subsystems import ExeAnalyzer, PC_EXE, OUT_STATIC  # type: ignore

DD_DIR = OUT_STATIC / "dxil_deepdive"


def dump_fn(ex: ExeAnalyzer, rva: int, label: str, max_insns: int = 160, filter_window: bool = False) -> list[str]:
    s, e, lines, info = ex.disasm_func(rva, max_insns=max_insns if not filter_window else 1200)
    out = [
        f"\n--- {label} @ 0x{s:08x}..0x{e:08x} (sz={e-s}) ---",
        f"  fwtimer={[(hex(a), n, m, op) for a, n, m, op in info['fwtimer'][:12]]}",
        f"  floats={[(hex(a), round(v, 6)) for a, _, v, _ in info['floats'][:18]]}",
        f"  strs={[x[1] for x in info['strs'][:8]]}",
    ]
    if not filter_window:
        out.extend(lines[:max_insns])
    else:
        key_addrs = (
            {a for a, _, _, _ in info["fwtimer"]}
            | {a for a, _, v, _ in info["floats"] if abs(v) in (15, 30, 60, 120, 900) or 0.008 <= abs(v) <= 0.07}
        )
        kept = []
        for l in lines:
            try:
                addr = int(l.strip().split(":")[0], 16)
            except Exception:
                continue
            if any(-24 <= addr - ka <= 40 for ka in key_addrs):
                kept.append(l)
        out.extend(kept[:90])
    return out


def main() -> None:
    print("[R58 FINAL SPOTS] Loading assets/gta6pc.exe ...")
    ex = ExeAnalyzer(PC_EXE)
    out: list[str] = []

    def sec(t: str) -> None:
        out.append("\n" + "=" * 84)
        out.append(t)
        out.append("=" * 84)

    sec("1. ShallowWaterSim & WaterSimMgr")
    for rva, lbl in [
        (0x02E779C0, "ShallowWaterSim_joaat_02e779c0"),
        (0x05C408A0, "ShallowWaterSim_joaat_05c408a0"),
        (0x05D15850, "ShallowWaterSim_joaat_05d15850"),
        (0x02E78890, "ShallowWaterSim_nearby_dt_02e78890"),
        (0x01E49230, "WaterSimMgr_joaat_01e49230"),
    ]:
        out.extend(dump_fn(ex, rva, lbl, max_insns=130))

    sec("2. trailmapCompute")
    out.extend(dump_fn(ex, 0x00CCB860, "trailmapCompute_joaat_00ccb860", max_insns=160))

    sec("3. weathering CBV & Dispatch")
    for rva, lbl in [
        (0x0202DF20, "weathering_cbv_0202df20"),
        (0x0202E180, "weathering_cbv_0202e180"),
        (0x0359DED0, "weathering_0359ded0"),
        (0x03561180, "weathering_caller_03561180"),
    ]:
        out.extend(dump_fn(ex, rva, lbl, max_insns=130))

    sec("4. weatherParticle CBV & Dispatch")
    for rva, lbl in [
        (0x011A8C00, "weatherParticle_caller_011a8c00"),
        (0x033A1470, "weatherParticle_tech0_033a1470"),
    ]:
        out.extend(dump_fn(ex, rva, lbl, max_insns=130))

    sec("5. WindNew Dispatch & Smoothing")
    for rva, lbl in [
        (0x001F4640, "WindNew_caller_001f4640"),
        (0x00978BE0, "WindNew_00978be0"),
        (0x050D7CD0, "WindNew_cbv_user_050d7cd0"),
    ]:
        out.extend(dump_fn(ex, rva, lbl, max_insns=130))

    sec("6. ptxu_Dampening & ptxu_Age full Update")
    out.extend(dump_fn(ex, 0x055A43B0, "ptxu_Dampening_vslot7_055a43b0", max_insns=260))
    out.extend(dump_fn(ex, 0x0524CFF0, "ptxu_Age_vslot7_0524cff0", max_insns=120))

    sec("7. Line 3.2 Top Genuine dt_game + 30/60Hz Functions")
    for rva in [
        0x002D1A50, 0x00361FD0, 0x0056D9A0, 0x00605A10, 0x00836E30, 0x009E5CE0,
        0x00B74DD0, 0x02371B40, 0x0257F820, 0x02D2E2B0, 0x03284140, 0x0380C710,
        0x01853940, 0x018E53E0, 0x01991060, 0x02076910, 0x02548340,
    ]:
        out.extend(dump_fn(ex, rva, f"dt30_0x{rva:08x}", filter_window=True))

    sec("8. Remaining DXIL Checks (GpuParticleUpdate damping, vfx_proj_decal_trail, temporal water/clouds)")
    # 8a. GpuParticleUpdate CS_UpdateParticles: check lines around every %192 (dt) use & check if velocity is damped!
    gpu_ptx = list((DD_DIR / "GpuParticleUpdate").glob("*CS_UpdateParticles*.ll"))
    if gpu_ptx:
        ll = gpu_ptx[0].read_text(encoding="utf-8", errors="replace").splitlines()
        out.append(f"\n### 8a. {gpu_ptx[0].name}: velocity & %192 (dt) contexts ###")
        for idx, l in enumerate(ll, 1):
            if "%192" in l and any(op in l for op in ("fmul", "FMad", "fsub", "fadd", "fdiv")):
                ctx = " | ".join(x.strip()[:90] for x in ll[max(0, idx - 2) : min(len(ll), idx + 3)])
                out.append(f"  L{idx:5d}: {ctx}")
        # Check for exp2/pow/Exp/Log opcodes anywhere in CS_UpdateParticles
        exps = [(i, l.strip()) for i, l in enumerate(ll, 1) if "; Exp(" in l or "; Log(" in l]
        out.append(f"  Exp/Log calls in CS_UpdateParticles: {len(exps)}")
        for i, l in exps[:15]:
            out.append(f"    L{i}: {l[:140]}")

    # 8b. Check ALL files in vfx_proj_decal_trail, water_combined_reflections, water_shading, scattering_transmittance_system (*Temporal*/*TimeSliced*)
    for fam in ("vfx_proj_decal_trail", "water_combined_reflections", "water_shading", "scattering_transmittance_system", "trailmapCompute"):
        d = DD_DIR / fam
        if not d.exists():
            out.append(f"\n### 8b. {fam}: NOT in dxil_deepdive ###")
            continue
        all_f = sorted(d.glob("*.ll"))
        out.append(f"\n### 8b. {fam}: {len(all_f)} .ll files ###")
        for fp in all_f:
            nm = fp.name
            if any(k in nm for k in ("Update", "Temporal", "TimeSliced", "Fade", "Accum", "Blur", "Combine", "Resolve", "Cloud")):
                txt = fp.read_text(encoding="utf-8", errors="replace").splitlines()
                has_exp = sum(1 for l in txt if "; Exp(" in l)
                has_log = sum(1 for l in txt if "; Log(" in l)
                consts_09 = [f"L{i}:{l.strip()[:110]}" for i, l in enumerate(txt, 1) if any(h in l for h in ("0x3FEE", "0x3FED", "0x3FEC", "0x3FEB", "0x3FA99999", "0x3FB99999", "0xBF701010", "3.000000e+01", "6.000000e+01"))]
                out.append(f"  {nm} (lines={len(txt)}, exp={has_exp}, log={has_log}, blend_consts={len(consts_09)})")
                for c in consts_09[:6]:
                    out.append(f"    {c}")

    # 8c. Check trailmapCompute CS_TrailMapBlitBlurCombineFade_indirect around Exp (L300..340) and L540..600!
    tm = list((DD_DIR / "trailmapCompute").glob("*BlitBlurCombineFade*.ll"))
    if tm:
        txt = tm[0].read_text(encoding="utf-8", errors="replace").splitlines()
        out.append(f"\n### 8c. {tm[0].name} L295..345 (Exp fade?) & L550..600 ###")
        for i in range(295, min(345, len(txt) + 1)):
            out.append(f"  L{i:4d}: {txt[i-1]}")
        out.append("  ---")
        for i in range(550, min(600, len(txt) + 1)):
            out.append(f"  L{i:4d}: {txt[i-1]}")

    rep = OUT_STATIC / "verify_final_spots.txt"
    rep.write_text("\n".join(out) + "\n", encoding="utf-8")
    print(f"[R58 FINAL SPOTS] Wrote {rep} ({len(out)} lines)")


if __name__ == "__main__":
    main()
