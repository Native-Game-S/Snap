#!/usr/bin/env python3
"""R58 Line 3 & Line 4 Targeted EXE Disassembly & Subsystem Auditor (Strictly Read-Only).

Disassembles and audits exact `assets/gta6pc.exe` functions for:
  A. GPU-sim CPU dispatchers & CBV packers:
     - WindNew (`0x0236dd60` init -> singletons `0x09ff00f0`/`0x09ff82c0` -> `0x001f50b0`/`0x023700b0`/`0x004e7310`)
     - GpuParticleUpdate / Emit (`0x01af3ba0` -> `0x04acf8d0`, `0x04f244f0`, `0x04fd7840`, `0x0524c0b0`)
     - CPU particle behaviors `ptxu_*` (`ptxu_Dampening` `0x04ad31c0`, `ptxu_Velocity` `0x04ad1370`,
       `ptxu_Age` `0x04ad3bf0`, `ptxu_Acceleration` `0x04ad3ec0`, `ptxu_Wind` `0x0297f7f0`)
     - ShallowWaterSim & OceanWaveSim (`0x01fe2d90` init, `0x01fe49b0` parity gate, ShallowWaterSim string/singleton xrefs)
     - weathering (`0x00cc7900`), trailmapCompute (string/singleton xrefs), weatherParticle (`0x015ee090`)
  B. Line 3.1 Top EXE frame-counter gates (`exe_frame_counters.tsv`) with 1-hop callers & nearby strings:
     - Separates real gameplay/visual/sim cadence gates from ring-buffer / frame-resource / LRU / timeout infrastructure.
  C. Line 3.2 `dt_game` readers that ALSO reference 30 Hz / 60 Hz `.rdata` constants (`122` functions):
     - Classifies each pattern (`dt * 30`, `dt / (1/30)`, `clamp(dt, 0, 1/30)`, `pow(..., dt*30)`, `lerp`, etc.)
       and searches 1-2 hop callers/strings for subsystem attribution.
  D. Line 4 CPU subsystems:
     - Camera smoothing/lerp, CPU cloth/ropes (`cloth`, `rope`, `verlet`), anim blend/events,
       script VM `WAIT` opcode (`scrThread`), vehicle/weapon/recoil/decal/UI anchors.
"""
from __future__ import annotations

import bisect
import collections
import csv
import pathlib
import re
import struct
import numpy as np
import pefile
from capstone import Cs, CS_ARCH_X86, CS_MODE_64

REPO = pathlib.Path(__file__).resolve().parents[2]
PC_EXE = REPO / "assets" / "gta6pc.exe"
OUT_STATIC = REPO / "build" / "runs" / "r58_frame_census" / "static"


class ExeAnalyzer:
    def __init__(self, path: pathlib.Path) -> None:
        self.raw = path.read_bytes()
        self.pe = pefile.PE(data=self.raw, fast_load=True)
        self.pe.parse_data_directories(
            directories=[pefile.DIRECTORY_ENTRY["IMAGE_DIRECTORY_ENTRY_EXCEPTION"]]
        )
        self.sections = []
        for s in self.pe.sections:
            self.sections.append((
                s.Name.rstrip(b"\x00").decode("ascii", "ignore"),
                s.VirtualAddress,
                s.Misc_VirtualSize,
                s.PointerToRawData,
                s.SizeOfRawData,
            ))
        self.text_sec = [s for s in self.sections if s[0] == ".text"][0]
        self.rdata_sec = [s for s in self.sections if s[0] == ".rdata"][0]

        # Parse .pdata functions
        pdata = [s for s in self.sections if s[0] == ".pdata"][0]
        pbytes = self.raw[pdata[3] : pdata[3] + pdata[4]]
        arr = np.frombuffer(pbytes, dtype="<u4").reshape(-1, 3)
        mask = (arr[:, 0] > 0) & (arr[:, 1] > arr[:, 0])
        arr = arr[mask]
        order = np.argsort(arr[:, 0])
        arr = arr[order]
        self.fn_starts = arr[:, 0].tolist()
        self.fn_ends = arr[:, 1].tolist()

        # Precompute E8 call targets & RIP-rel targets in .text for fast xref lookup
        _, t_va, _, t_off, t_sz = self.text_sec
        self.t_va = t_va
        self.t_bytes = self.raw[t_off : t_off + t_sz]
        tb = np.frombuffer(self.t_bytes, dtype=np.uint8)
        # All 4-byte disp32
        self.disp32_at = None
        self.cs = Cs(CS_ARCH_X86, CS_MODE_64)
        self.cs.detail = False

        # Build fast CALL (0xE8) target -> caller_rvas map? Only on demand via numpy!
        self.tb_np = tb

    def rva_to_off(self, rva: int) -> int | None:
        for _, va, vsz, off, rsz in self.sections:
            if va <= rva < va + max(vsz, rsz):
                rel = rva - va
                if rel < rsz:
                    return off + rel
        return None

    def find_func(self, rva: int) -> tuple[int, int]:
        idx = bisect.bisect_right(self.fn_starts, rva) - 1
        if 0 <= idx < len(self.fn_starts) and self.fn_starts[idx] <= rva < self.fn_ends[idx]:
            return self.fn_starts[idx], self.fn_ends[idx]
        return rva, rva + 0x100

    def read_cstr(self, rva: int, maxlen: int = 120) -> str | None:
        off = self.rva_to_off(rva)
        if off is None:
            return None
        chunk = self.raw[off : off + maxlen]
        nul = chunk.find(b"\x00")
        if nul >= 3:
            s = chunk[:nul]
            if all(32 <= b < 127 for b in s):
                return s.decode("ascii")
        return None

    def read_f32(self, rva: int) -> float | None:
        off = self.rva_to_off(rva)
        if off is None or off + 4 > len(self.raw):
            return None
        return struct.unpack_from("<f", self.raw, off)[0]

    def find_strings_matching(self, rx_bytes: bytes, limit: int = 30) -> list[tuple[int, str]]:
        _, r_va, _, r_off, r_sz = self.rdata_sec
        rbytes = self.raw[r_off : r_off + r_sz]
        res = []
        for m in re.finditer(rx_bytes, rbytes):
            # Walk back to start of NUL-terminated string
            pos = m.start()
            s0 = pos
            while s0 > 0 and 32 <= rbytes[s0 - 1] < 127 and (pos - s0) < 120:
                s0 -= 1
            s1 = m.end()
            while s1 < len(rbytes) and 32 <= rbytes[s1] < 127 and (s1 - s0) < 160:
                s1 += 1
            if s1 < len(rbytes) and rbytes[s1] == 0:
                s = rbytes[s0:s1].decode("ascii", "ignore")
                res.append((r_va + s0, s))
                if len(res) >= limit:
                    break
        return res

    def find_rip_xrefs(self, target_rva: int, max_hits: int = 50) -> list[int]:
        """Find instruction sites in .text referencing target_rva via 32-bit RIP-relative displacement."""
        # For a disp32 at offset i in .text, next_rip = t_va + i + 4 + extra (extra in 0..4, usually 0)
        # Fast scan across all 4 byte alignments using strided int32 views
        hits: list[int] = []
        base_target = target_rva - self.t_va
        for rem in range(4):
            view = np.frombuffer(self.t_bytes[rem : ((len(self.t_bytes) - rem) // 4) * 4 + rem], dtype="<i4")
            idx = np.arange(len(view), dtype=np.int64) * 4 + rem
            # Match next_rip = idx + 4 + extra, extra in (0, 1, 4)
            lhs = view.astype(np.int64) + idx + 4
            m = (lhs == base_target) | (lhs + 1 == base_target) | (lhs + 4 == base_target)
            for p in idx[m]:
                site = self.t_va + int(p)
                # Confirm by disassembling a tiny window [site-7 .. site+8]
                fn_s, fn_e = self.find_func(site)
                w_lo = max(fn_s, site - 10)
                off_lo = self.rva_to_off(w_lo)
                if off_lo is None:
                    continue
                for ins in self.cs.disasm(self.raw[off_lo : off_lo + 26], w_lo):
                    if ins.address <= site < ins.address + ins.size:
                        if f"0x{target_rva:x}" in ins.op_str or f"rip + 0x{(target_rva - (ins.address + ins.size)) & 0xffffffff:x}" in ins.op_str:
                            hits.append(ins.address)
                        else:
                            # Check signed rip offset directly
                            rel = target_rva - (ins.address + ins.size)
                            if (rel >= 0 and f"[rip + 0x{rel:x}]" in ins.op_str) or (rel < 0 and f"[rip - 0x{-rel:x}]" in ins.op_str):
                                hits.append(ins.address)
                            elif ins.mnemonic in ("call", "jmp") and ins.op_str == f"0x{target_rva:x}":
                                hits.append(ins.address)
                        break
                if len(hits) >= max_hits:
                    return sorted(set(hits))
        return sorted(set(hits))

    def disasm_func(self, fn_rva: int, max_insns: int = 220) -> tuple[int, int, list[str], dict]:
        s, e = self.find_func(fn_rva)
        off = self.rva_to_off(s)
        if off is None:
            return s, e, [], {}
        code = self.raw[off : off + min(e - s, 12000)]
        lines = []
        info = {"strs": [], "floats": [], "globals": [], "calls": [], "fwtimer": []}
        fw_names = {
            0x0ABBEF40: "fwTimer::main_ms",
            0x0ABBEF44: "fwTimer::main_seq",
            0x0ABBEF48: "fwTimer::main_prev_ms",
            0x0ABBEF4C: "fwTimer::dt_game",
            0x0ABBEF50: "fwTimer::dt_ms",
            0x0ABBEF54: "fwTimer::inv_dt",
            0x0A943788: "fwTimer::sys_ms",
            0x0A94378C: "fwTimer::sys_seq",
            0x0A943794: "fwTimer::sys_dt",
            0x0AB5D014: "fwTimer::ab5d010_seq",
            0x0AB5D01C: "fwTimer::ab5d010_dt",
            0x0ABCE29C: "render_frame_abce29c",
            0x0ABCE2D8: "render_frame_abce2d8",
        }
        rip_rx = re.compile(r"\[rip ([+-]) 0x([0-9a-f]+)\]")
        for i, ins in enumerate(self.cs.disasm(code, s)):
            ann = ""
            m = rip_rx.search(ins.op_str)
            if m:
                delta = int(m.group(2), 16)
                tgt = ins.address + ins.size + (delta if m.group(1) == "+" else -delta)
                if tgt in fw_names:
                    ann = f"  ; {fw_names[tgt]} (0x{tgt:08x})"
                    info["fwtimer"].append((ins.address, fw_names[tgt], ins.mnemonic, ins.op_str))
                else:
                    st = self.read_cstr(tgt)
                    if st:
                        ann = f'  ; STR "{st[:70]}" (0x{tgt:08x})'
                        info["strs"].append((tgt, st[:70]))
                    elif ins.mnemonic.endswith(("ss", "ps", "sd", "pd")) or "xmm" in ins.op_str:
                        fv = self.read_f32(tgt)
                        if fv is not None and abs(fv) < 1e9:
                            ann = f"  ; f32={fv:.7g} (0x{tgt:08x})"
                            info["floats"].append((ins.address, tgt, fv, ins.mnemonic))
                    else:
                        ann = f"  ; [0x{tgt:08x}]"
                        info["globals"].append((ins.address, tgt, ins.mnemonic))
            elif ins.mnemonic == "call" and ins.op_str.startswith("0x"):
                ct = int(ins.op_str, 16)
                info["calls"].append((ins.address, ct))
            if i < max_insns:
                lines.append(f"  0x{ins.address:08x}: {ins.mnemonic:10s} {ins.op_str}{ann}")
        return s, e, lines, info


def main() -> None:
    print("[R58 EXE AUDIT] Loading assets/gta6pc.exe ...")
    ex = ExeAnalyzer(PC_EXE)
    out: list[str] = []

    def sec(t: str) -> None:
        out.append("\n" + "=" * 80)
        out.append(t)
        out.append("=" * 80)

    # ------------------------------------------------------------------
    # PART A: GPU-sim CPU dispatchers & CBV packers + CPU ptxu_*
    # ------------------------------------------------------------------
    sec("PART A1: WindNew CPU dispatchers & CBV packers")
    for rva, label in [
        (0x0236DD60, "WindNew_init"),
        (0x001F50B0, "WindNew_update_1"),
        (0x023700B0, "WindNew_update_2"),
        (0x004E7310, "WindNew_update_3"),
    ]:
        s, e, lines, info = ex.disasm_func(rva, max_insns=130)
        callers = ex.find_rip_xrefs(s, max_hits=10)
        out.append(f"\n--- {label} @ 0x{s:08x}..0x{e:08x} (sz={e-s}) callers={[hex(ex.find_func(c)[0]) for c in callers]} ---")
        out.append(f"  fwtimer={info['fwtimer'][:8]} floats={[(hex(a), round(v,6)) for a,_,v,_ in info['floats'][:12]]} strs={[x[1] for x in info['strs'][:8]]}")
        out.extend(lines[:90])

    sec("PART A2: OceanWaveSim & ShallowWaterSim & weathering & trailmapCompute & weatherParticle")
    # Find string anchors for ShallowWaterSim, trailmapCompute, weathering, WaterSimMgr, CS_SurfaceWaveSimUpdate, CS_GenerateFoam
    for pat in [b"ShallowWaterSim", b"SurfaceWaveSim", b"CS_GenerateFoam", b"trailmapCompute", b"weathering", b"weatherParticle", b"WaterSimMgr", b"CS_Accumulate"]:
        ms = ex.find_strings_matching(pat, limit=8)
        out.append(f"\nString search {pat.decode()}: {[(hex(a), s) for a, s in ms]}")
        for a, st in ms[:3]:
            xrefs = ex.find_rip_xrefs(a, max_hits=8)
            for xr in xrefs[:4]:
                fs, fe = ex.find_func(xr)
                _, _, _, finfo = ex.disasm_func(fs, max_insns=1)
                out.append(f"  xref 0x{xr:08x} in func 0x{fs:08x} (sz={fe-fs}) fwtimer={finfo['fwtimer'][:4]} floats={[(round(v,5)) for _,_,v,_ in finfo['floats'][:8]]}")

    for rva, label in [
        (0x01FE49B0, "OceanWaveSim_parity_gate"),
        (0x01FE3990, "OceanWaveSim_01fe3990"),
        (0x00CC7900, "weathering_00cc7900"),
        (0x015EE090, "weatherParticle_init"),
    ]:
        s, e, lines, info = ex.disasm_func(rva, max_insns=100)
        callers = ex.find_rip_xrefs(s, max_hits=8)
        out.append(f"\n--- {label} @ 0x{s:08x}..0x{e:08x} (sz={e-s}) callers={[hex(ex.find_func(c)[0]) for c in callers]} ---")
        out.append(f"  fwtimer={info['fwtimer'][:8]} floats={[(hex(a), round(v,6)) for a,_,v,_ in info['floats'][:10]]}")
        out.extend(lines[:80])

    sec("PART A3: CPU Particle Behaviors (ptxu_*) & GpuParticleUpdate CPU dispatcher")
    for rva, label in [
        (0x04AD31C0, "ptxu_Dampening"),
        (0x04AD1370, "ptxu_Velocity"),
        (0x04AD3BF0, "ptxu_Age"),
        (0x04AD3EC0, "ptxu_Acceleration"),
        (0x0297F7F0, "ptxu_Wind"),
        (0x04ACF8D0, "GpuParticle_reader_04acf8d0"),
        (0x04FD7840, "GpuParticle_reader_04fd7840"),
    ]:
        s, e, lines, info = ex.disasm_func(rva, max_insns=110)
        out.append(f"\n--- {label} @ 0x{s:08x}..0x{e:08x} (sz={e-s}) ---")
        out.append(f"  fwtimer={info['fwtimer'][:6]} floats={[(hex(a), round(v,6)) for a,_,v,_ in info['floats'][:12]]} strs={[x[1] for x in info['strs'][:6]]}")
        out.extend(lines[:95])

    # ------------------------------------------------------------------
    # PART B: Line 3.1 Top EXE Frame-Counter Gates (with callers & context)
    # ------------------------------------------------------------------
    sec("PART B: Line 3.1 Top EXE Frame-Counter Gates + Caller Attribution")
    fc_targets = [
        0x05902910, 0x025E1600, 0x031B23C0, 0x04A71E70, 0x02788E80, 0x01636520,
        0x013070E0, 0x0518CDF0, 0x04EE4610, 0x03B69740, 0x00087AE0, 0x03CA1BE0,
        0x031C9A80, 0x008861D0, 0x04EC12D0, 0x04EC1490, 0x01DEFD60, 0x04E6CF90,
    ]
    # Also load all 7 INT_DIV functions from exe_frame_counters.tsv
    fc_tsv = OUT_STATIC / "exe_frame_counters.tsv"
    if fc_tsv.exists():
        with fc_tsv.open(encoding="utf-8") as f:
            for r in csv.DictReader(f, delimiter="\t"):
                if "INT_DIV" in r.get("tags", ""):
                    rv = int(r["func_rva"], 16)
                    if rv not in fc_targets:
                        fc_targets.append(rv)

    for rva in fc_targets:
        s, e, lines, info = ex.disasm_func(rva, max_insns=70)
        callers = ex.find_rip_xrefs(s, max_hits=6)
        caller_strs = []
        for c in callers[:4]:
            cf, _ = ex.find_func(c)
            _, _, _, ci = ex.disasm_func(cf, max_insns=1)
            caller_strs.append(f"0x{cf:08x}(strs={[x[1][:30] for x in ci['strs'][:3]]})")
        out.append(f"\n[FC] 0x{s:08x}..0x{e:08x} (sz={e-s}) fwtimer={[(hex(a),n,m,op) for a,n,m,op in info['fwtimer'][:4]]}")
        out.append(f"     strs={[x[1] for x in info['strs'][:5]]} floats={[round(v,5) for _,_,v,_ in info['floats'][:6]]}")
        out.append(f"     callers={caller_strs}")
        # Print only instructions around fwtimer read(s)
        fw_addrs = {a for a, _, _, _ in info["fwtimer"]}
        for idx, l in enumerate(lines):
            addr = int(l.strip().split(":")[0], 16)
            if any(-32 <= addr - fa <= 48 for fa in fw_addrs):
                out.append("  " + l)

    # ------------------------------------------------------------------
    # PART C: Line 3.2 Sample of dt_game + 30Hz/60Hz fconst functions
    # ------------------------------------------------------------------
    sec("PART C: Line 3.2 dt_game + 30Hz/60Hz fconst functions (pattern classification)")
    dt_tsv = OUT_STATIC / "exe_dt_game_readers.tsv"
    dt_30hz_rows = []
    if dt_tsv.exists():
        with dt_tsv.open(encoding="utf-8") as f:
            for r in csv.DictReader(f, delimiter="\t"):
                if r.get("fconsts_30_60"):
                    dt_30hz_rows.append(r)
    out.append(f"Total dt_game + 30Hz/60Hz functions: {len(dt_30hz_rows)}")
    # Inspect first 35 functions that use 30.0 / 60.0 / 0.0333333 / 0.0166667 (skipping pure 0.00833208 if noise, check what 0.00833208 is first!)
    out.append("\nChecking what 0x06159b5c (0.00833208) is in 0x0012d160 and 0x002d0b80:")
    for rva in (0x0012D160, 0x002D0B80, 0x004748D0, 0x00605A10, 0x00616830, 0x00836E30, 0x00A055F0, 0x00B26C80, 0x00B94F70, 0x00F06460, 0x013D0A50):
        s, e, lines, info = ex.disasm_func(rva, max_insns=100)
        callers = ex.find_rip_xrefs(s, max_hits=5)
        out.append(f"\n[DT30] 0x{s:08x} (sz={e-s}) callers={[hex(ex.find_func(c)[0]) for c in callers]} strs={[x[1] for x in info['strs'][:4]]}")
        out.append(f"       floats={[(hex(a), round(v,6)) for a,_,v,_ in info['floats'][:12]]}")
        key_addrs = {a for a, _, _, _ in info["fwtimer"]} | {a for a, _, v, _ in info["floats"] if abs(v) in (15, 30, 60) or 0.008 <= abs(v) <= 0.07}
        for l in lines:
            addr = int(l.strip().split(":")[0], 16)
            if any(-20 <= addr - ka <= 36 for ka in key_addrs):
                out.append("  " + l)

    # ------------------------------------------------------------------
    # PART D: Line 4 CPU Subsystem Anchors (Cloth/Rope, Camera, Script VM WAIT, Anim, Vehicle/Weapon)
    # ------------------------------------------------------------------
    sec("PART D: Line 4 CPU Subsystem String Anchors (Cloth/Rope, Camera, Script VM, Anim, Vehicle, Weapon)")
    for pat in [
        b"clothController", b"verletCloth", b"ropeManager", b"phVerletCloth", b"CCloth", b"clothManager",
        b"camThirdPerson", b"camFollow", b"camFrame", b"camSpring", b"CBaseCamera",
        b"scrThread", b"WAIT", b"op_WAIT", b"fwAnimDirector", b"crClip", b"CVehicle", b"CWeapon",
        b"ptxManager", b"ptfxManager", b"decalManager", b"tireTrack", b"skidmark",
    ]:
        ms = ex.find_strings_matching(pat, limit=6)
        if ms:
            out.append(f"  {pat.decode():20s} -> {[(hex(a), s[:60]) for a, s in ms[:5]]}")

    rep = OUT_STATIC / "exe_subsystems_audit.txt"
    rep.write_text("\n".join(out), encoding="utf-8")
    print(f"Wrote {rep} ({len(out)} lines)")


if __name__ == "__main__":
    main()
