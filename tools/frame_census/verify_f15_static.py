#!/usr/bin/env python3
"""Round 59 F-15 Consolidated Read-Only Static Verifier (tools/frame_census/verify_f15_static.py).
Reproduces every Round 59 EXE attribution with >=2 independent signals (zero-miss function-start
verified xrefs, exact instruction disassembly, .rdata float values, vtables, and debunked decoys).
Outputs: build/runs/r59_f15_cloth/static/f15_verified_summary.txt
"""
from __future__ import annotations

import re
import sys
from pathlib import Path
import numpy as np

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "frame_census"))
from inspect_exe_subsystems import ExeAnalyzer, PC_EXE  # type: ignore

OUT_PATH = ROOT / "build" / "runs" / "r59_f15_cloth" / "static" / "f15_verified_summary.txt"
ex = ExeAnalyzer(PC_EXE)

FW_NAMES = {
    0x0ABBEF40: "fwTimer::main_ms",
    0x0ABBEF44: "fwTimer::main_seq",
    0x0ABBEF4C: "fwTimer::dt_game",
    0x0ABBEF54: "fwTimer::inv_dt",
    0x0A94378C: "fwTimer::sys_seq",
    0x0A943794: "fwTimer::sys_dt",
    0x0ABCE278: "g_render_dt_game",
}
RIP_RX = re.compile(r"\[rip ([+-]) 0x([0-9a-f]+)\]")
VIEWS = []
for rem in range(4):
    n = ((len(ex.t_bytes) - rem) // 4) * 4
    v = np.frombuffer(ex.t_bytes[rem : rem + n], dtype="<i4")
    idx = np.arange(len(v), dtype=np.int64) * 4 + rem
    VIEWS.append((idx, v.astype(np.int64) + idx + 4))


def find_xrefs_exact(target_rva: int) -> list[tuple[int, int, str]]:
    base_t = target_rva - ex.t_va
    cands: set[int] = set()
    for idx, lhs in VIEWS:
        m = (lhs == base_t) | (lhs + 1 == base_t) | (lhs + 2 == base_t) | (lhs + 4 == base_t)
        for p in idx[m]:
            fs, _ = ex.find_func(ex.t_va + int(p))
            cands.add(fs)
    hits = []
    for fs in sorted(cands):
        _, fe = ex.find_func(fs)
        off = ex.rva_to_off(fs)
        if off is None:
            continue
        for ins in ex.cs.disasm(ex.raw[off : off + (fe - fs)], fs):
            ok = False
            m = RIP_RX.search(ins.op_str)
            if m:
                d = int(m.group(2), 16)
                if ins.address + ins.size + (d if m.group(1) == "+" else -d) == target_rva:
                    ok = True
            elif ins.mnemonic in ("call", "jmp") and ins.op_str == f"0x{target_rva:x}":
                ok = True
            if ok:
                hits.append((fs, ins.address, f"{ins.mnemonic:<10s} {ins.op_str}"))
    return hits


def dump_insns(rva_start: int, rva_end: int) -> list[str]:
    fs, fe = ex.find_func(rva_start)
    off = ex.rva_to_off(fs)
    out = []
    for ins in ex.cs.disasm(ex.raw[off : off + (fe - fs)], fs):
        if ins.address < rva_start:
            continue
        if ins.address >= rva_end:
            break
        t = f"  0x{ins.address:08x}: {ins.mnemonic:<10s} {ins.op_str}"
        m = RIP_RX.search(ins.op_str)
        if m:
            d = int(m.group(2), 16)
            tgt = ins.address + ins.size + (d if m.group(1) == "+" else -d)
            if tgt in FW_NAMES:
                t += f"  ; {FW_NAMES[tgt]} (0x{tgt:08x})"
            elif 0x05FC0000 <= tgt < 0x06900000:
                s = ex.read_cstr(tgt)
                if s:
                    t += f'  ; STR "{s[:60]}" (0x{tgt:08x})'
                else:
                    fv = ex.read_f32(tgt)
                    if fv is not None and abs(fv) < 1e9:
                        t += f"  ; f32={fv:.7g} (0x{tgt:08x})"
        out.append(t)
    return out


def main() -> None:
    lines: list[str] = []
    log = lines.append

    log("=" * 92)
    log("ROUND 59 F-15 VERIFIED STATIC SUMMARY (assets/gta6pc.exe)")
    log("=" * 92)

    log("\n[1] phVerletCloth / ropeInstance: HARDCODED 1/30 s STEP PER RENDER FRAME (Grade C + B)")
    for nm, tgt in [
        ("phVerlet_SetDt_thunk (0x03d75470)", 0x03D75470),
        ("phVerlet_Worker_thunk (0x03d75720)", 0x03D75720),
        ("phVerlet_SetDt_caller (0x02e7d400)", 0x02E7D400),
    ]:
        xr = find_xrefs_exact(tgt)
        log(f"  xrefs {nm}: {[(hex(a), hex(b), c) for a, b, c in xr]}")

    snippets = [
        ("1A. Frame-graph SetDt thunk (0x03d75470..0x03d75488) reads fwTimer::dt_game", 0x03D75470, 0x03D75488),
        ("1B. phVerlet_SetDt (0x0476cc10..0x0476cc24) HARDCODES [rcx+0x10]=0x3d088889 (1/30 s)!", 0x0476CC10, 0x0476CC24),
        ("1C. phVerlet_Worker (0x053c00a9..0x053c00c5) passes &vec(1/30) as rdx, dt_game as xmm2", 0x053C00A9, 0x053C00C5),
        ("1D. phVerletCloth::Update (0x00779364..0x0077938a) -> VerletIntegrate(rcx, rdx=&1/30, r8=&dt_game)", 0x00779364, 0x0077938A),
        ("1E. phVerletCloth::Update (0x007794d7..0x00779516) -> SolveConstraints & vslot[3] with rdx=&1/30!", 0x007794D7, 0x00779516),
        ("1F. VerletIntegrate arg binding (0x0476ccb3..0x0476ccc2): rbx=rdx (&1/30), r14=r8 (&dt_game)", 0x0476CCB3, 0x0476CCC2),
        ("1G. VerletIntegrate gravity = g * (*rbx)^2 (0x0476cd7a..0x0476cd82, 0x0476cdcc..0x0476ce06)", 0x0476CDCC, 0x0476CE06),
        ("1H. VerletIntegrate unscaled per-step wind drag + air/water damping (0x0476d5a0..0x0476d5cb)", 0x0476D5A0, 0x0476D5CB),
        ("1I. SolveConstraints 30Hz stiffness ramp 0.35 + 0.65*clamp(30*dt,0,1) (0x0507cd80..0x0507ce30)", 0x0507CD80, 0x0507CE30),
        ("1J. ropeInstance 90-frame sleep counter [rdi+0xec] < 0x5a (0x053c01e6..0x053c0209)", 0x053C01E6, 0x053C0209),
    ]
    for title, s, e in snippets:
        log(f"\n  --- {title} ---")
        lines.extend(dump_insns(s, e))

    log("\n[2] SecMotion: FRAME-GRAPH + PRE-TICK (3-FRAME COUNTDOWN & EMA) + GPU UPLOAD")
    for nm, tgt in [
        ("SecMo_Tick (0x027c02c0)", 0x027C02C0),
        ("SecMo_DQUpload (0x027c03c0)", 0x027C03C0),
        ("SecMo_DQ_slot_alloc (0x027b0380)", 0x027B0380),
        ("SecMo_DQ_cpu_buf (0x078a99b8)", 0x078A99B8),
    ]:
        xr = find_xrefs_exact(tgt)
        log(f"  xrefs {nm}: {[(hex(a), hex(b), c) for a, b, c in xr]}")

    for title, s, e in [
        ("2A. SecMo_PreTick (0x0522de55..0x0522de85): unscaled alpha=0.5 EMA on fwTimer::sys_dt", 0x0522DE55, 0x0522DE85),
        ("2B. SecMo_Dispatch (0x027bfb6c..0x027bfb7f): sets 3-frame keep-alive [rcx+0x3a3]=3", 0x027BFB6C, 0x027BFB7F),
        ("2C. SecMo_BindGPU (0x052156d0..0x052156f4): binds GPU buffer [0x078a99c0] for bvh_skinning", 0x052156D0, 0x052156F4),
    ]:
        log(f"\n  --- {title} ---")
        lines.extend(dump_insns(s, e))

    log("\n[3] Cable: GLOBAL CB SLOT 0x37 (55 = 1760>>5) BINDING")
    for title, s, e in [
        ("3A. Cable_Setup (0x0570a1c7..0x0570a1df): binds global CB slot 0x37 (55)", 0x0570A1C7, 0x0570A1DF),
    ]:
        log(f"\n  --- {title} ---")
        lines.extend(dump_insns(s, e))

    log("\n[4] DEBUNKED DECOYS (COUNTEREXAMPLES)")
    for title, s, e in [
        ("4A. environmentCloth JOAAT 0x2a88135b (0x05412779..0x054127a9): calls audio global [0x09e50dc0]", 0x05412779, 0x054127A9),
    ]:
        log(f"\n  --- {title} ---")
        lines.extend(dump_insns(s, e))

    OUT_PATH.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"Wrote {len(lines)} lines to {OUT_PATH}")


if __name__ == "__main__":
    main()
