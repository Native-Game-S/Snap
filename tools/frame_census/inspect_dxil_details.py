#!/usr/bin/env python3
"""R58 Line 2 Targeted DXIL Deep-Dive Inspector (Strictly Read-Only).

Inspects specific DXIL .ll files already disassembled in `dxil_deepdive/` to:
  1. Verify exact meaning of non-packing 30/60/1_over_30/1_over_60 const hits
     (rtdirectionalshadows, WaterSimMgr, ShallowWaterSim, GpuParticleEmit, etc.).
  2. Trace `dt` dataflow and velocity/drag/damping/gravity/fade arithmetic in:
     - GpuParticleUpdate:CS_UpdateParticles & CS_UpdateAttachMeshParticles
     - weatherParticle:CS_Update & CS_UpdateDecals
     - ShallowWaterSim:CS_GenerateFoam & other ShallowWaterSim kernels
     - TAA2, TAA_Utilities, sr_denoising, indirect_diffuse_lighting, MotionBlur,
       scattering_transmittance_system, firevbuffer, puddleDetectCS, hair_resolve, smh_gen_*.
"""
from __future__ import annotations

import pathlib
import re

DD = pathlib.Path(__file__).resolve().parents[2] / "build/runs/r58_frame_census/static/dxil_deepdive"
OUT = pathlib.Path(r"<repo>\build\runs\r58_frame_census\static\dxil_deepdive_report.txt")


def find_ll(fam: str, substr: str) -> pathlib.Path | None:
    d = DD / fam
    if not d.exists():
        return None
    for p in sorted(d.glob("*.ll")):
        if substr in p.name:
            return p
    return None


def dump_ctx(lines: list[str], idx: int, before: int = 8, after: int = 8) -> str:
    lo = max(0, idx - before)
    hi = min(len(lines), idx + after + 1)
    return "\n".join(f"    L{i+1:5d}: {lines[i]}" for i in range(lo, hi))


def main() -> None:
    out: list[str] = []

    def sec(title: str) -> None:
        out.append("\n" + "=" * 78)
        out.append(title)
        out.append("=" * 78)

    # 1. rtdirectionalshadows 1_over_60
    sec("1. rtdirectionalshadows 1_over_60 (0x3F91111120000000)")
    p = find_ll("rtdirectionalshadows", "CS_RTShadowTrace32TemporalHQ_0c84ea88")
    if p:
        lines = p.read_text(encoding="utf-8").splitlines()
        out.append(f"File: {p.name} ({len(lines)} lines)")
        hits = [i for i, l in enumerate(lines) if "3F911111" in l]
        out.append(f"Total 1/60 hits: {len(hits)}")
        for h in hits[:2]:
            out.append(dump_ctx(lines, h, 10, 10))
            out.append("    ---")

    # 2. WaterSimMgr 60.0 & ShallowWaterSim 30.0
    sec("2. WaterSimMgr 60.0 & ShallowWaterSim 30.0 / neg_9.8")
    for fam, sub, pat in [
        ("WaterSimMgr", "CS_CompositeSimDataIntoOutputTexture0001", "6.000000e+01"),
        ("ShallowWaterSim", "", "3.000000e+01"),
        ("GpuParticleEmit", "WaterSim", "6.000000e+01"),
    ]:
        d = DD / fam
        if not d.exists():
            continue
        for f in sorted(d.glob("*.ll")):
            if sub and sub not in f.name:
                continue
            lines = f.read_text(encoding="utf-8").splitlines()
            hits = [i for i, l in enumerate(lines) if pat in l]
            if hits:
                out.append(f"File: {f.name} ({len(hits)} hits of {pat})")
                out.append(dump_ctx(lines, hits[0], 10, 8))
                break

    # 3. GpuParticleUpdate:CS_UpdateParticles — trace dt (%154/%175/%192) & rawBufferStore / velocity updates
    sec("3. GpuParticleUpdate:CS_UpdateParticles velocity / damping / gravity / dt trace")
    p = find_ll("GpuParticleUpdate", "CS_UpdateParticles_")
    if p:
        lines = p.read_text(encoding="utf-8").splitlines()
        out.append(f"File: {p.name} ({len(lines)} lines)")
        # Find where particle vel (%123,%125,%127 from offset+24) and pos (%68,%70,%72 from offset+0) are stored back
        stores = [i for i, l in enumerate(lines) if "rawBufferStore" in l]
        out.append(f"Total rawBufferStore calls: {len(stores)}")
        for st in stores:
            out.append(f"  STORE L{st+1}: {lines[st].strip()}")
        # Find all uses of %192 (dt * timescale) and %154 (dt) and %175
        for reg in ("%192", "%154", "%175", "%123", "%125", "%127"):
            rx = re.compile(rf"(?<!\d){re.escape(reg)}(?!\d)")
            uses = [i for i, l in enumerate(lines) if rx.search(l)]
            out.append(f"\n  Uses of {reg} ({len(uses)} total):")
            for u in uses[:25]:
                out.append(f"    L{u+1:5d}: {lines[u].strip()}")
        # Check for any pow/exp/log/damp/lerp/mul-by-const < 1.0 near velocity stores
        out.append("\n  Context around final particle state stores (last 10 stores):")
        for st in stores[-10:]:
            out.append(dump_ctx(lines, st, 8, 2))
            out.append("    ---")

    # 4. weatherParticle:CS_Update — trace %50 (dt) and velocity stores
    sec("4. weatherParticle:CS_Update dt (%50) & velocity/damping/gravity trace")
    p = find_ll("weatherParticle", "CS_Update_451f6e08")
    if p:
        lines = p.read_text(encoding="utf-8").splitlines()
        out.append(f"File: {p.name} ({len(lines)} lines)")
        rx50 = re.compile(r"(?<!\d)%50(?!\d)")
        uses50 = [i for i, l in enumerate(lines) if rx50.search(l)]
        out.append(f"  Uses of %50 (dt): {len(uses50)}")
        for u in uses50:
            out.append(f"    L{u+1:5d}: {lines[u].strip()}")
        # Look for all constants like 0.9x or gravity or fdiv or rawBufferStore
        stores = [i for i, l in enumerate(lines) if "rawBufferStore" in l]
        out.append(f"  rawBufferStore calls: {len(stores)}")
        for st in stores:
            out.append(f"    L{st+1:5d}: {lines[st].strip()}")
        # Check label 942..1295 where wind/drag/vel update occurs
        out.append("\n  Lines 930..1000 (wind/drag/vel):")
        for i in range(929, min(1000, len(lines))):
            out.append(f"    L{i+1:5d}: {lines[i]}")

    # 5. Temporal rendering filters (TAA2, TAA_Utilities, sr_denoising, indirect_diffuse_lighting, MotionBlur, scattering_transmittance_system)
    sec("5. Temporal Rendering Filters & PostFX (blend weights, history caps, frame counters)")
    targets = [
        ("TAA2", "CS_TAA2_Resolve_"),
        ("TAA_Utilities", "CS_SceneColorTemporalResolveDualOutput"),
        ("sr_denoising", "CS_TemporalResolve1_"),
        ("sr_denoising", "CS_TemporalResolve2_Opaque_FrameStatistics"),
        ("indirect_diffuse_lighting", "CS_ScreenProbes_TemporalResolve_a911b49c"),
        ("indirect_diffuse_lighting", "CS_TemporalResolve_67f9cf5d"),
        ("indirect_diffuse_lighting", "CS_SVGF_Temporal_"),
        ("MotionBlur", "CS_MotionBlur"),
        ("scattering_transmittance_system", "Temporal"),
        ("scattering_transmittance_system", "TimeSliced"),
        ("firevbuffer", "CS_EntityFireResolve"),
        ("puddleDetectCS", "PuddleDetectCS"),
        ("hair_resolve", "CS_ResolveToGBufferTiled_0_"),
        ("smh_gen_129", "CS_InterpolateStrands"),
    ]
    for fam, sub in targets:
        d = DD / fam
        if not d.exists():
            out.append(f"  [MISSING DIR] {fam}")
            continue
        matches = [f for f in sorted(d.glob("*.ll")) if sub in f.name]
        if not matches:
            matches = sorted(d.glob("*.ll"))[:2]
        for f in matches[:2]:
            lines = f.read_text(encoding="utf-8").splitlines()
            # Summarize: texture loads/stores, CBV/rawBufferLoad offsets, small float blend constants (0.01..0.99), exp/log, bitmasks on ints
            n_exp = sum(1 for l in lines if "; Exp(" in l)
            n_log = sum(1 for l in lines if "; Log(" in l)
            n_tstore = sum(1 for l in lines if "textureStore" in l)
            n_rstore = sum(1 for l in lines if "rawBufferStore" in l)
            # Find interesting literal floats in fmul/FMad/FMin/FMax (e.g. 0.05, 0.9, 0.95, 16.0, 32.0, 64.0, 0.0625, 0.1)
            blend_lits = []
            for idx, l in enumerate(lines):
                if any(k in l for k in (
                    "0x3FA99999", "0x3FB99999", "0x3FC99999", "0x3FECCCCCC", "0x3FEE6666", "0x3FE99999",
                    "5.000000e-02", "1.000000e-01", "2.000000e-01", "9.000000e-01", "9.500000e-01",
                    "6.250000e-02", "3.125000e-02", "1.600000e+01", "3.200000e+01", "6.400000e+01",
                    "1.250000e-01", "2.500000e-01",
                )):
                    if "FMad" in l or "fmul" in l or "FMin" in l or "FMax" in l or "fdiv" in l or "fcmp" in l:
                        blend_lits.append(f"L{idx+1}: {l.strip()[:140]}")
            out.append(f"\n  FILE: {fam}/{f.name} (lines={len(lines)}, exp={n_exp}, log={n_log}, texStore={n_tstore}, rawStore={n_rstore})")
            for bl in blend_lits[:12]:
                out.append(f"    {bl}")

    OUT.write_text("\n".join(out), encoding="utf-8")
    print(f"Wrote {OUT} ({len(out)} lines)")


if __name__ == "__main__":
    main()
