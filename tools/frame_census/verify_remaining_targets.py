#!/usr/bin/env python3
"""
R58 Targeted Deep-Dive Verification Script (Read-Only):
Resolves all remaining EXE & DXIL questions for FRAME_BASED_CENSUS.md:
  1. WindNew, weathering, weatherParticle, OceanWaveSim, ShallowWaterSim,
     trailmapCompute, GpuParticleUpdate CPU dispatchers & CBV packers
  2. CPU ptxu_* vtable Update() methods (Dampening, Velocity, Age, Acceleration, Wind)
  3. Line 3.2 genuine dt_game + 30/60Hz functions (excluding 0x06159b5c sin Taylor coeff!)
  4. Line 4 CPU subsystem case-insensitive anchors (cloth, rope, camera, script VM, anim, vehicle, weapon, decal)
  5. Remaining DXIL loose ends (PS_*_Fire, DIFFRACTION, GpuParticleUpdate damping,
     vfx_proj_decal_trail, MotionBlur, water_*Temporal*, scattering_transmittance_system)
"""
from __future__ import annotations

import collections
import csv
import pathlib
import re
import struct
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from inspect_exe_subsystems import ExeAnalyzer, PC_EXE, OUT_STATIC  # type: ignore

REPO = pathlib.Path(__file__).resolve().parents[2]
DD_DIR = OUT_STATIC / "dxil_deepdive"


def joaat(s: str) -> int:
    h = 0
    for ch in s.lower().encode("ascii"):
        h = (h + ch) & 0xFFFFFFFF
        h = (h + ((h << 10) & 0xFFFFFFFF)) & 0xFFFFFFFF
        h ^= (h >> 6)
    h = (h + ((h << 3) & 0xFFFFFFFF)) & 0xFFFFFFFF
    h ^= (h >> 11)
    h = (h + ((h << 15) & 0xFFFFFFFF)) & 0xFFFFFFFF
    return h


def find_ci_strings(ex: ExeAnalyzer, needle: str, limit: int = 12) -> list[tuple[int, str]]:
    _, r_va, _, r_off, r_sz = ex.rdata_sec
    rbytes = ex.raw[r_off : r_off + r_sz]
    out = []
    pat = re.compile(re.escape(needle.encode("ascii")), re.IGNORECASE)
    for m in pat.finditer(rbytes):
        pos = m.start()
        s = pos
        while s > 0 and 0x20 <= rbytes[s - 1] < 0x7F and pos - s < 80:
            s -= 1
        e = m.end()
        while e < len(rbytes) and 0x20 <= rbytes[e] < 0x7F and e - pos < 120:
            e += 1
        if e < len(rbytes) and rbytes[e] == 0 and (s == 0 or rbytes[s - 1] == 0):
            st = rbytes[s:e].decode("ascii", errors="replace")
            out.append((r_va + s, st))
            if len(out) >= limit:
                break
    return out


def find_u32_imm(ex: ExeAnalyzer, val: int, limit: int = 10) -> list[tuple[int, int]]:
    """Find occurrences of 32-bit little-endian val in .text and return (insn_rva, func_rva)."""
    _, t_va, _, t_off, t_sz = ex.text_sec
    pat = struct.pack("<I", val)
    res = []
    pos = t_off
    end = t_off + t_sz
    while len(res) < limit:
        idx = ex.raw.find(pat, pos, end)
        if idx < 0:
            break
        rva = t_va + (idx - t_off)
        fs, _ = ex.find_func(rva)
        res.append((rva, fs))
        pos = idx + 1
    return res


def read_vtable(ex: ExeAnalyzer, vt_rva: int, n_slots: int = 24) -> list[tuple[int, int]]:
    off = ex.rva_to_off(vt_rva)
    if off is None:
        return []
    image_base = ex.pe.OPTIONAL_HEADER.ImageBase
    _, t_va, _, _, t_sz = ex.text_sec
    out = []
    for i in range(n_slots):
        ptr = struct.unpack_from("<Q", ex.raw, off + i * 8)[0]
        rva = ptr - image_base
        if t_va <= rva < t_va + t_sz:
            out.append((i, rva))
        else:
            break
    return out


def dump_func_short(ex: ExeAnalyzer, rva: int, label: str, max_insns: int = 120) -> list[str]:
    s, e, lines, info = ex.disasm_func(rva, max_insns=max_insns)
    callers = ex.find_rip_xrefs(s, max_hits=6)
    c_funcs = sorted({hex(ex.find_func(c)[0]) for c in callers})
    res = [
        f"\n--- {label} @ 0x{s:08x}..0x{e:08x} (sz={e-s}) callers={c_funcs} ---",
        f"  fwtimer={[(hex(a), n, m, op) for a, n, m, op in info['fwtimer'][:10]]}",
        f"  floats={[(hex(a), round(v, 6)) for a, _, v, _ in info['floats'][:16]]}",
        f"  strs={[x[1] for x in info['strs'][:8]]}",
    ]
    res.extend(lines[:max_insns])
    return res


def main() -> None:
    print("[R58 VERIFY] Loading assets/gta6pc.exe ...")
    ex = ExeAnalyzer(PC_EXE)
    out: list[str] = []

    def sec(title: str) -> None:
        out.append("\n" + "=" * 84)
        out.append(title)
        out.append("=" * 84)

    # ------------------------------------------------------------------
    # 1. Global-xref tracing for WindNew, weathering, weatherParticle,
    #    OceanWaveSim, GpuParticleUpdate
    # ------------------------------------------------------------------
    sec("1. CPU DISPATCHERS & CBV PACKERS (Global Xref Tracing)")

    # 1a. WindNew globals: 0x09ff00f0 (main WindNew obj), 0x09ff82c0 (secondary), 0x09ff82e0 (wind params), 0x0a01ad60 (CBV)
    out.append("\n### 1a. WindNew xrefs ###")
    for g_rva, g_name in [
        (0x09FF00F0, "WindNew_obj"),
        (0x09FF82C0, "WindNew_secondary_ptr"),
        (0x09FF00CC, "WindNew_09ff00cc"),
        (0x09FF82E0, "WindNew_params_09ff82e0"),
        (0x0A01AD60, "WindNew_cbv_0a01ad60"),
    ]:
        xrs = ex.find_rip_xrefs(g_rva, max_hits=30)
        fn_map = collections.defaultdict(list)
        for xr in xrs:
            fs, fe = ex.find_func(xr)
            fn_map[(fs, fe)].append(xr)
        out.append(f"  Global {g_name} (0x{g_rva:08x}): {len(fn_map)} funcs")
        for (fs, fe), hits in sorted(fn_map.items()):
            _, _, _, fi = ex.disasm_func(fs, max_insns=1)
            fwt = [x[1] for x in fi["fwtimer"]]
            fls = [round(v, 5) for _, _, v, _ in fi["floats"][:8]]
            out.append(f"    func 0x{fs:08x} (sz={fe-fs:4d}) hits={len(hits)} fwtimer={fwt[:5]} floats={fls}")

    # Disassemble any WindNew func that reads fwtimer or is large simulation dispatcher
    wind_funcs_seen = set()
    for g_rva in (0x09FF00F0, 0x09FF82C0, 0x09FF00CC, 0x09FF82E0):
        for xr in ex.find_rip_xrefs(g_rva, max_hits=30):
            fs, fe = ex.find_func(xr)
            if fs in wind_funcs_seen or fs in (0x0236DD60, 0x023700B0, 0x004E7310, 0x001F50B0):
                continue
            wind_funcs_seen.add(fs)
            _, _, _, fi = ex.disasm_func(fs, max_insns=1)
            if fi["fwtimer"] or (fe - fs) >= 350:
                out.extend(dump_func_short(ex, fs, f"WindNew_xref_0x{fs:08x}", max_insns=130))

    # 1b. weathering globals: 0x0876f238 (shader), 0x0876f240 (tech0), 0x0876f241 (tech1)
    out.append("\n### 1b. weathering xrefs ###")
    wth_funcs = set()
    for g_rva, g_name in [(0x0876F238, "weathering_shader"), (0x0876F240, "weathering_tech0"), (0x0876F241, "weathering_tech1")]:
        for xr in ex.find_rip_xrefs(g_rva, max_hits=20):
            fs, fe = ex.find_func(xr)
            out.append(f"  {g_name} xref @ 0x{xr:08x} in func 0x{fs:08x} (sz={fe-fs})")
            if fs != 0x00CC7900:
                wth_funcs.add(fs)
    for fs in sorted(wth_funcs)[:6]:
        out.extend(dump_func_short(ex, fs, f"weathering_user_0x{fs:08x}", max_insns=140))

    # 1c. weatherParticle globals: 0x09e6efd0 (shader), 0x09e6efd8 (tech0)
    out.append("\n### 1c. weatherParticle xrefs ###")
    wp_funcs = set()
    for g_rva, g_name in [(0x09E6EFD0, "weatherParticle_shader"), (0x09E6EFD8, "weatherParticle_tech0")]:
        for xr in ex.find_rip_xrefs(g_rva, max_hits=20):
            fs, fe = ex.find_func(xr)
            out.append(f"  {g_name} xref @ 0x{xr:08x} in func 0x{fs:08x} (sz={fe-fs})")
            if fs != 0x015EE090:
                wp_funcs.add(fs)
    for fs in sorted(wp_funcs)[:6]:
        out.extend(dump_func_short(ex, fs, f"weatherParticle_user_0x{fs:08x}", max_insns=140))

    # 1d. OceanWaveSim: 0x01fe2d90, 0x008d0e60 (caller of 0x01fe49b0 parity gate), 0x02e77730 (caller of 0x01fe3990)
    out.append("\n### 1d. OceanWaveSim dispatchers & parity gate caller ###")
    for rva, lbl in [
        (0x01FE2D90, "OceanWaveSim_init_01fe2d90"),
        (0x008D0E60, "OceanWaveSim_parity_caller_008d0e60"),
        (0x008D1CB0, "OceanWaveSim_parity_cond_008d1cb0"),
        (0x02E77730, "OceanWaveSim_01fe3990_caller_02e77730"),
    ]:
        out.extend(dump_func_short(ex, rva, lbl, max_insns=120))

    # 1e. ShallowWaterSim, trailmapCompute, WaterSimMgr, water_interaction_foam, GpuParticleUpdate
    out.append("\n### 1e. Case-insensitive strings & JOAAT hashes for Water / Trail / GpuParticle ###")
    for s in [
        "shallowwatersim", "surfacewavesim", "watersimmgr", "trailmapcompute",
        "water_interaction_foam", "vfx_proj_decal_trail", "gpuparticleupdate",
        "scattering_transmittance", "motionblur", "water_combined_reflections",
    ]:
        hits = find_ci_strings(ex, s, limit=8)
        jh = joaat(s)
        jh_hits = find_u32_imm(ex, jh, limit=6)
        out.append(f"  '{s}': ci_strs={[(hex(a), st) for a, st in hits]} | joaat=0x{jh:08x} imm_hits={[(hex(a), hex(f)) for a, f in jh_hits]}")
        for a, st in hits[:3]:
            for xr in ex.find_rip_xrefs(a, max_hits=6):
                fs, fe = ex.find_func(xr)
                _, _, _, fi = ex.disasm_func(fs, max_insns=1)
                out.append(f"    str xref 0x{xr:08x} in 0x{fs:08x} (sz={fe-fs}) fwtimer={[x[1] for x in fi['fwtimer'][:4]]}")

    # Also inspect 0x01af3ba0 (loads GpuParticleUpdate/Emit/Sort/Collision) & 0x0041bb90 (vfx_proj_decal_trail)
    out.extend(dump_func_short(ex, 0x01AF3BA0, "GpuParticle_loader_01af3ba0", max_insns=90))
    out.extend(dump_func_short(ex, 0x0041BB90, "vfx_proj_decal_loader_0041bb90", max_insns=90))

    # Also check JOAAT hashes of specific compute technique names!
    for tech in [
        "CS_SurfaceWaveSimUpdate", "CS_GenerateFoam", "CS_AdvectionStep",
        "CS_TrailMapBlitBlurCombineFade_indirect", "CS_ApplyAeroWakesToWindField",
        "CS_ProjectionIteration", "CS_AdvectStep", "CS_Accumulate",
        "CS_UpdateParticles", "CS_Update", "CS_UpdateDecals",
    ]:
        jh = joaat(tech)
        jh_hits = find_u32_imm(ex, jh, limit=6)
        if jh_hits:
            out.append(f"  TECH '{tech}' joaat=0x{jh:08x} -> {[(hex(a), hex(f)) for a, f in jh_hits]}")

    # ------------------------------------------------------------------
    # 2. CPU ptxu_* vtables & Update() methods
    # ------------------------------------------------------------------
    sec("2. CPU PARTICLE BEHAVIORS (ptxu_*) VTABLE UPDATE METHODS")
    # Find vtable for ptxu_Velocity too by scanning near 0x04ad1370..0x04ad2200 or string "ptxu_"
    ptxu_strs = find_ci_strings(ex, "ptxu_", limit=30)
    out.append(f"Found {len(ptxu_strs)} ptxu_* strings: {[s for _, s in ptxu_strs]}")

    vtables = [
        ("ptxu_Dampening", 0x066D1DF0),
        ("ptxu_Age", 0x066D1A20),
        ("ptxu_Acceleration", 0x066D18E0),
        ("ptxu_Wind", 0x06306B10),
    ]
    for name, vt_rva in vtables:
        slots = read_vtable(ex, vt_rva, n_slots=24)
        out.append(f"\n### VTable {name} @ 0x{vt_rva:08x} ({len(slots)} slots) ###")
        for idx, fn in slots:
            s, e, _, fi = ex.disasm_func(fn, max_insns=1)
            sz = e - s
            fls = [round(v, 5) for _, _, v, _ in fi["floats"][:6]]
            fwt = [x[1] for x in fi["fwtimer"][:3]]
            out.append(f"  slot[{idx:2d}] = 0x{fn:08x} (sz={sz:4d}) fwtimer={fwt} floats={fls}")
            # Disassemble interesting update slots (sz >= 120 and has floats or is slot 8..18)
            if sz >= 120 and idx >= 5:
                out.extend(dump_func_short(ex, fn, f"{name}::vslot_{idx}", max_insns=110))

    # ------------------------------------------------------------------
    # 3. Line 3.2: ALL dt_game + 30/60Hz functions EXCLUDING 0x06159b5c (sin Taylor 1/5!)
    # ------------------------------------------------------------------
    sec("3. LINE 3.2 GENUINE dt_game + 30/60Hz FUNCTIONS (excluding 0x06159b5c sin 1/5!)")
    dt_tsv = OUT_STATIC / "exe_dt_game_readers.tsv"
    pure_sin_only = 0
    real_dt30 = []
    with dt_tsv.open(encoding="utf-8") as f:
        for r in csv.DictReader(f, delimiter="\t"):
            fc = r.get("nearby_30hz_fconsts", "").strip()
            if not fc:
                continue
            parts = [p.strip() for p in fc.split(";") if p.strip()]
            non_sin = [p for p in parts if not p.startswith("0x06159b5c=")]
            if not non_sin:
                pure_sin_only += 1
            else:
                real_dt30.append((r, non_sin))
    out.append(f"Total dt_game + nearby_30hz_fconsts rows: {pure_sin_only + len(real_dt30)}")
    out.append(f"  Excluded as pure 0x06159b5c=0.00833208 (1/5! Taylor sin coeff): {pure_sin_only}")
    out.append(f"  Remaining genuine 30/60Hz fconst + dt_game functions: {len(real_dt30)}")
    for r, non_sin in real_dt30[:45]:
        rva = int(r["func_rva"], 16)
        s, e, lines, info = ex.disasm_func(rva, max_insns=300)
        # Find exact instructions using dt_game and 30/60Hz constants
        key_lines = []
        for l in lines:
            if any(k in l for k in ("dt_game", "inv_dt", "f32=30 ", "f32=60 ", "f32=0.03333", "f32=0.01666", "f32=0.00833", "f32=15 ", "f32=120 ", "f32=-30 ", "f32=-0.03333")):
                key_lines.append(l.strip())
        out.append(f"\n  0x{rva:08x} (sz={r['func_sz']}, r54={r['r54_verified']}, dt_use={r['dt_usage']}, fconsts={non_sin}, strs={r['strings'][:40]})")
        for kl in key_lines[:10]:
            out.append(f"    {kl}")

    # ------------------------------------------------------------------
    # 4. Line 4 CPU Subsystems: Case-insensitive string search + key checks
    # ------------------------------------------------------------------
    sec("4. LINE 4 CPU SUBSYSTEMS (Cloth/Rope, Camera, Script VM, Anim, Vehicle, Weapon, Decal, UI)")
    sub_queries = [
        ("Cloth/Rope", ["verletCloth", "clothController", "ropeManager", "clothManager", "phVerlet", "envCloth", "charCloth"]),
        ("Camera", ["camThirdPerson", "camFollow", "camSpring", "camDamped", "camFrame", "camManager", "camBaseCamera", "CameraShake", "camShake"]),
        ("ScriptVM", ["scrThread", "scrProgram", "rage::scrThread", "script.rpf", "WAIT(", "GtaThread"]),
        ("Anim", ["fwAnimDirector", "crClip", "mvNetwork", "crSkeleton", "TaskMotion", "CAnim"]),
        ("Vehicle/Weapon", ["CVehicle", "CWeapon", "CWheel", "skidmark", "tireTrack", "decalManager", "vfxDecal", "CProjectile", "CRecoil"]),
        ("Weather/Water/UI", ["CWeather", "CWater", "WaterSimulation", "CScaleform", "CHud", "CMinimap"]),
    ]
    for grp, pats in sub_queries:
        out.append(f"\n### {grp} ###")
        for pat in pats:
            hits = find_ci_strings(ex, pat, limit=6)
            if hits:
                out.append(f"  '{pat}' -> {[(hex(a), st[:65]) for a, st in hits[:5]]}")
                for a, st in hits[:2]:
                    xrs = ex.find_rip_xrefs(a, max_hits=4)
                    for xr in xrs[:2]:
                        fs, fe = ex.find_func(xr)
                        _, _, _, fi = ex.disasm_func(fs, max_insns=1)
                        out.append(f"    xref 0x{xr:08x} in 0x{fs:08x} (sz={fe-fs}) fwtimer={[x[1] for x in fi['fwtimer'][:4]]} floats={[round(v,4) for _,_,v,_ in fi['floats'][:6]]}")

    # ------------------------------------------------------------------
    # 5. Remaining DXIL Loose Ends (direct inspection of extracted .ll & const hits)
    # ------------------------------------------------------------------
    sec("5. REMAINING DXIL LOOSE ENDS")
    # 5a. Check GpuParticleUpdate damping / drag in CS_UpdateParticles
    gpu_ptx_ll = list((DD_DIR / "GpuParticleUpdate").glob("*CS_UpdateParticles*.ll")) if (DD_DIR / "GpuParticleUpdate").exists() else []
    if gpu_ptx_ll:
        txt = gpu_ptx_ll[0].read_text(encoding="utf-8", errors="replace").splitlines()
        out.append(f"\n### 5a. {gpu_ptx_ll[0].name} ({len(txt)} lines) — exp2/log2/pow/damping check ###")
        hits = []
        for idx, l in enumerate(txt, 1):
            if any(k in l for k in ("dx.op.unary.f32(i32 21", "dx.op.unary.f32(i32 23", "fdiv float", "0x3FE", "0x3FD", "0x3FF", "9.800000", "3.000000e+01", "6.000000e+01")):
                if "dx.op.unary.f32(i32 21" in l or "dx.op.unary.f32(i32 23" in l or "3.000000e+01" in l or "6.000000e+01" in l or "9.8" in l:
                    hits.append(f"  L{idx}: {l.strip()[:160]}")
        out.append(f"  exp2/log2/30/60/9.8 matches: {len(hits)}")
        out.extend(hits[:35])

    # 5b. Check vfx_proj_decal_trail full body
    for sub_name, glob_pat in [
        ("vfx_proj_decal_trail", "*Trail*.ll"),
        ("MotionBlur", "*.ll"),
        ("water_combined_reflections", "*Temporal*.ll"),
        ("water_shading", "*Temporal*.ll"),
        ("scattering_transmittance_system", "*.ll"),
        ("trailmapCompute", "*.ll"),
        ("ShallowWaterSim", "*Foam*.ll"),
        ("ShallowWaterSim", "*SurfaceWave*.ll"),
    ]:
        d = DD_DIR / sub_name
        if not d.exists():
            out.append(f"\n### 5b. {sub_name}: dir not in dxil_deepdive ###")
            continue
        files = sorted(d.glob(glob_pat))
        out.append(f"\n### 5b. {sub_name} ({glob_pat}) -> {len(files)} files ###")
        for fp in files[:6]:
            lines = fp.read_text(encoding="utf-8", errors="replace").splitlines()
            # Summarize key temporal/const/exp/cbv ops
            interesting = []
            for idx, l in enumerate(lines, 1):
                ls = l.strip()
                if any(k in ls for k in ("dx.op.unary.f32(i32 21", "dx.op.unary.f32(i32 23", "cbufferLoad", "0x3FE", "0x3FD", "3.000000e+01", "6.000000e+01", "3.33333", "1.66666", "and i32", "urem i32")):
                    interesting.append(f"    L{idx}: {ls[:150]}")
            out.append(f"  File: {fp.name} ({len(lines)} lines, {len(interesting)} interesting lines)")
            for il in interesting[:22]:
                out.append(il)

    # 5c. Check PS_*_Fire (30.0) and TL_PS_PBR_*_DIFFRACTION (1_over_30) from dxil_const_hits_w64.tsv
    out.append("\n### 5c. PS_*_Fire (30.0) & TL_PS_PBR_*_DIFFRACTION (1_over_30) sample hits ###")
    ch_tsv = OUT_STATIC / "dxil_const_hits_w64.tsv"
    if ch_tsv.exists():
        fire_n = 0
        diff_n = 0
        with ch_tsv.open(encoding="utf-8") as f:
            for r in csv.DictReader(f, delimiter="\t"):
                nm = r["shader_name"]
                if "Fire" in nm and r["const_label"] == "30.0" and fire_n < 8:
                    out.append(f"  [FIRE] {nm} L{r['line']}: {r['insn'][:140]} | ctx={r['context'][:200]}")
                    fire_n += 1
                elif "DIFFRACTION" in nm and r["const_label"] == "1_over_30" and diff_n < 8:
                    out.append(f"  [DIFFR] {nm} L{r['line']}: {r['insn'][:140]} | ctx={r['context'][:200]}")
                    diff_n += 1

    rep = OUT_STATIC / "verify_remaining_targets.txt"
    rep.write_text("\n".join(out) + "\n", encoding="utf-8")
    print(f"[R58 VERIFY] Wrote {rep} ({len(out)} lines)")


if __name__ == "__main__":
    main()
