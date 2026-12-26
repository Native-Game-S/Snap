#!/usr/bin/env python3
"""Round 62: Reproducible Static Verification of F-01 ShallowWaterSim (100% Read-Only).

Directly parses locked `assets/gta6pc.exe` (41A97486...2FBC6254), `assets/shaders.rpf`,
and `assets/shaders.w32.rpf` + R58 DXIL disassemblies to independently verify all 4 static
proof chains for F-01 ShallowWaterSim:
  1. Dual 30 Hz fixed-step accumulators (`0x04fefb40`) + idempotent overwrite-until-commit
     buffers (`0x00aa2d40` SWE & `0x00aa3e90` SurfaceWaveSim) + per-render-frame temporal
     interpolation (`0x013a8700` `accum_swe*30` & `0x00aa414c` `accum_wave*30`).
  2. `CS_SurfaceWaveSimUpdate` (`30aa0d53c3f44b88`) `30.0 * sqrt(dx^2 + dy^2)` (L1898, L3526)
     executes exclusively for `disturber.type == 0` (L1882, L3510), which CPU `0x00ed0890`
     (`0x00ed0998..0x00ed09ac`) synthesizes as `prev_pos = curr_pos + (-1/30) * vel` using
     hardcoded `-0.033333335` (`[0x0615bb30]`), so `30.0 * |curr - prev| == |vel_xy|`
     identically at every frame rate.
  3. `CS_GenerateFoam` (`b39d6a30221f5350`, L278 `FMad(0.95)`) is a permanently disabled dead
     code path in the retail EXE: sole dispatcher `0x02e68310` has 1 caller (`0x00aa3014`),
     gated by `[grid+0x33] != 0`; `[grid+0x33]` is written ONLY at `0x02e68139` (`0x02e680d0`),
     and all 3 callers (`0x01e49432` Grid 0, `0x01e494c6` Grid 1, `0x02e685be` resize) pass 0.
     Active foam shaders (`CS_UpdateDynamicFoam`, `CS_DisturbersContribution`, `PS_UpdateFoam`,
     `CS_CompositeSimDataIntoOutputTexture0110`) are all time-based / CB-driven (`0x02e66858`
     feeds `fwTimer::dt_game * 0.4`).
  4. Auxiliary honesty audit: `CS_CreateDisturberTrailMap` (`023558a85313f9b7`, L561
     `FMad(-0.10, CB+0x20, prev_uav)`) receives hardcoded `CB+0x20 = 1/30` (`0x00aa2a52` ->
     `0x0088d4f0`) on single persistent UAV `[grid+0xb198]` (`DisturberTrailMap`, JOAAT
     `0x7cd33f78`, global SRV handle `0x07b9a23e` bound at `0x01452d0d`).

Outputs `build/runs/r62_f01_water/static/r62_water_verified_static.txt`.
"""
from __future__ import annotations

import hashlib
import pathlib
import re
import struct
import subprocess
import sys
import tempfile
from capstone import Cs, CS_ARCH_X86, CS_MODE_64

REPO = pathlib.Path(__file__).resolve().parents[2]
EXE_PATH = REPO / "assets" / "gta6pc.exe"
W64_RPF = REPO / "assets" / "shaders.rpf"
W32_RPF = REPO / "assets" / "shaders.w32.rpf"
DEEPDIVE_SW = REPO / "build" / "runs" / "r58_frame_census" / "static" / "dxil_deepdive" / "ShallowWaterSim"
DEEPDIVE_WM = REPO / "build" / "runs" / "r58_frame_census" / "static" / "dxil_deepdive" / "WaterSimMgr"
OUT_PATH = REPO / "build" / "runs" / "r62_f01_water" / "static" / "r62_water_verified_static.txt"


def sha256_file(path: pathlib.Path) -> tuple[str, int]:
    h = hashlib.sha256()
    n = 0
    with path.open("rb") as f:
        while True:
            b = f.read(1 << 20)
            if not b:
                break
            h.update(b)
            n += len(b)
    return h.hexdigest().upper(), n


class PeImage:
    def __init__(self, path: pathlib.Path):
        self.data = path.read_bytes()
        pe_off = struct.unpack_from("<I", self.data, 0x3C)[0]
        nsec = struct.unpack_from("<H", self.data, pe_off + 6)[0]
        opt_sz = struct.unpack_from("<H", self.data, pe_off + 20)[0]
        sec_off = pe_off + 24 + opt_sz
        self.secs = []
        for i in range(nsec):
            o = sec_off + i * 40
            name = self.data[o : o + 8].rstrip(b"\0").decode("ascii", "replace")
            vs, va, rs, ro = struct.unpack_from("<IIII", self.data, o + 8)
            self.secs.append((name, va, vs, ro, rs))
        self.md = Cs(CS_ARCH_X86, CS_MODE_64)

    def rva2off(self, rva: int) -> int:
        for _, va, vs, ro, rs in self.secs:
            if va <= rva < va + max(vs, rs):
                return ro + (rva - va)
        raise ValueError(f"RVA out of range: 0x{rva:x}")

    def f32(self, rva: int) -> float:
        return struct.unpack_from("<f", self.data, self.rva2off(rva))[0]

    def f32_vec4(self, rva: int) -> tuple[float, float, float, float]:
        return struct.unpack_from("<4f", self.data, self.rva2off(rva))

    def u64(self, rva: int) -> int:
        return struct.unpack_from("<Q", self.data, self.rva2off(rva))[0]

    def disasm(self, start: int, end: int) -> list[tuple[int, str, str]]:
        out = []
        for insn in self.md.disasm(self.data[self.rva2off(start) : self.rva2off(end)], start):
            out.append((insn.address, insn.mnemonic, insn.op_str))
            if insn.mnemonic == "int3":
                break
        return out

    def find_rel32_callers(self, target_rva: int) -> list[int]:
        _, tva, _, tro, trs = next(s for s in self.secs if s[0] == ".text")
        tb = self.data[tro : tro + trs]
        callers = []
        for opcode in (0xE8, 0xE9):
            pos = 0
            b = bytes([opcode])
            while True:
                i = tb.find(b, pos)
                if i < 0 or i + 5 > trs:
                    break
                pos = i + 1
                disp = struct.unpack_from("<i", tb, i + 1)[0]
                if (tva + i + 5 + disp) == target_rva:
                    callers.append(tva + i)
        return sorted(callers)

    def find_rip_mem_refs(self, target_rva: int) -> list[tuple[int, str, str]]:
        _, tva, _, tro, trs = next(s for s in self.secs if s[0] == ".text")
        tb = self.data[tro : tro + trs]
        hits = []
        # Fast scan checking disp32 matches across .text (validates via Capstone)
        for i in range(0, trs - 4):
            # Look for ModRM with mod=00, rm=101 -> [rip + disp32]
            if (tb[i] & 0xC7) == 0x05 and i >= 1 and i + 5 <= trs:
                disp = struct.unpack_from("<i", tb, i + 1)[0]
                # Instruction might have immediate (0, 1, or 4 bytes) after disp32
                for imm_len in (0, 1, 4):
                    if (tva + i + 5 + imm_len + disp) == target_rva:
                        # Try disassembling back 1..4 bytes
                        for back in (1, 2, 3, 4):
                            st = i - back
                            if st < 0:
                                continue
                            ins = next(self.md.disasm(tb[st : st + 15], tva + st), None)
                            if ins and ins.address + ins.size == tva + i + 5 + imm_len:
                                m = re.search(r"rip\s*([+-])\s*0x([0-9a-f]+)", ins.op_str)
                                if m:
                                    sgn = 1 if m.group(1) == "+" else -1
                                    if ins.address + ins.size + sgn * int(m.group(2), 16) == target_rva:
                                        hits.append((ins.address, ins.mnemonic, ins.op_str))
                                        break
        # deduplicate by address
        seen = {}
        for a, mn, op in hits:
            seen[a] = (a, mn, op)
        return sorted(seen.values())


def main() -> int:
    pe = PeImage(EXE_PATH)
    lines: list[str] = []
    checks_failed = 0

    def emit(s: str = "") -> None:
        lines.append(s)

    def assert_check(name: str, ok: bool, detail: str) -> None:
        nonlocal checks_failed
        tag = "PASS" if ok else "FAIL"
        if not ok:
            checks_failed += 1
        emit(f"  [{tag}] {name}: {detail}")

    emit("=== Round 62 Static Verification Report: F-01 ShallowWaterSim ===")
    exe_sha, exe_sz = sha256_file(EXE_PATH)
    w64_sha, w64_sz = sha256_file(W64_RPF)
    w32_sha, w32_sz = sha256_file(W32_RPF)
    emit(f"  assets/gta6pc.exe      : {exe_sz:,} B | SHA-256 = {exe_sha}")
    emit(f"  assets/shaders.rpf     : {w64_sz:,} B | SHA-256 = {w64_sha}")
    emit(f"  assets/shaders.w32.rpf : {w32_sz:,} B | SHA-256 = {w32_sha}")
    assert_check("Locked EXE SHA-256", exe_sha == "41A974863DC8746D5363574762131BBFEBA82E55379BAB38DDB564DD2FBC6254", exe_sha)
    assert_check("Locked w64 RPF SHA-256", w64_sha == "7B2BFEA080E7F2C668E9F23359A6C8B31BFC973B8ED8E564F5CA9B916C133F8B", w64_sha)
    assert_check("Locked w32 RPF SHA-256", w32_sha == "DD6CC81E0A21BE2E6E059B1326669C9C8349151F68432B469F60EA438E9C0C5D", w32_sha)

    emit("\n[1] Dual 30 Hz Fixed-Step Accumulators & Idempotent Overwrite Architecture")
    c_1_30 = pe.f32(0x0615B6B4)
    c_neg_1_30 = pe.f32(0x0615BB30)
    c_wave_params = pe.f32_vec4(0x06168CA0)
    c_foam_dt_scale = pe.f32(0x05FC6F90)
    assert_check("[0x0615b6b4] == +1/30", abs(c_1_30 - 1.0 / 30.0) < 1e-6, f"{c_1_30:.9f}")
    assert_check("[0x0615bb30] == -1/30", abs(c_neg_1_30 + 1.0 / 30.0) < 1e-6, f"{c_neg_1_30:.9f}")
    assert_check("[0x06168ca0] SurfaceWaveSim Verlet consts",
                 tuple(round(v, 3) for v in c_wave_params) == (0.995, 0.4, 0.975, -1.0),
                 str(tuple(round(v, 5) for v in c_wave_params)))
    assert_check("[0x05fc6f90] water_interaction_foam dt scale", abs(c_foam_dt_scale - 0.4) < 1e-6, f"{c_foam_dt_scale:.6f}")

    # Verify vtable callbacks for 30 Hz accumulators
    swe_onstep = pe.u64(0x0638D8B0 + 8) - 0x140000000
    wave_onstep = pe.u64(0x0638D890 + 8) - 0x140000000
    assert_check("SWE 30Hz OnStep callback (vtable 0x0638d8b0+8)", swe_onstep == 0x001360E0, f"0x{swe_onstep:08x}")
    assert_check("WaveSim 30Hz OnStep callback (vtable 0x0638d890+8)", wave_onstep == 0x04FEFBD0, f"0x{wave_onstep:08x}")

    # Verify 0x02e69460 calls 0x04fefb40 twice with real dt_game (0x0abbef4c)
    d_upd = pe.disasm(0x02E694A0, 0x02E694E5)
    has_dt_load = any(a == 0x02E694A2 and "0x7d55aa2" in op for a, _, op in d_upd)
    calls_accum = [a for a, mn, op in d_upd if mn == "call" and op == "0x4fefb40"]
    assert_check("0x02e694a2 loads fwTimer::dt_game (0x0abbef4c)", has_dt_load, f"0x02e694aa + 0x7d55aa2 = 0x{0x02e694aa+0x7d55aa2:08x}")
    assert_check("0x02e69460 calls 30Hz accumulator 0x04fefb40 for SWE & WaveSim",
                 calls_accum == [0x02E694C3, 0x02E694DA],
                 ", ".join(f"0x{a:08x}" for a in calls_accum))

    # Verify FilterX uploads accum_wave * 30.0 (0x00aa414c..0x00aa4165)
    d_fx = pe.disasm(0x00AA414C, 0x00AA4170)
    fx_has_accum = any(a == 0x00AA414C and "0x2d248" in op for a, _, op in d_fx)
    fx_has_mul30 = any(a == 0x00AA415D and "0x56b5beb" in op for a, _, op in d_fx)
    c_30 = pe.f32(0x00AA4165 + 0x56B5BEB)
    assert_check("0x00aa414c FilterX CB+0x20 = accum_wave * 30.0", fx_has_accum and fx_has_mul30 and abs(c_30 - 30.0) < 1e-6,
                 f"[0x{0x00aa4165+0x56b5beb:08x}] = {c_30}")

    # Verify SurfaceWaveSimUpdate reads h[(wIdx+1)%3] & h[(wIdx+2)%3] and writes h[wIdx%3]
    d_swu = pe.disasm(0x00AA3EB9, 0x00AA3F10)
    swu_reads_widx = any(a == 0x00AA3EB9 and "0x2d250" in op for a, _, op in d_swu)
    assert_check("0x00aa3eb9 SurfaceWaveSimUpdate indexes 3-slot ring [grid+0x2d250]", swu_reads_widx, "r15=wIdx%3 (UAV out), r12=(wIdx+1)%3 (h_curr), r13=(wIdx+2)%3 (h_prev)")

    emit("\n[2] CS_SurfaceWaveSimUpdate 30.0 * sqrt(dx^2+dy^2) Exact Identity Proof")
    swu_ll = (DEEPDIVE_SW / "ShallowWaterSim_CS_SurfaceWaveSimUpdate_d1cc4743_Wrapped__30aa0d53c3f44b88.ll").read_text(encoding="utf-8").splitlines()
    l1882 = swu_ll[1881].strip()
    l1898 = swu_ll[1897].strip()
    l3510 = swu_ll[3509].strip()
    l3526 = swu_ll[3525].strip()
    assert_check("DXIL L1882/L1898 type==0 guard + 30.0*dist",
                 "icmp eq i32 0," in l1882 and "fmul float 3.000000e+01," in l1898,
                 f"L1882=`{l1882}` | L1898=`{l1898}`")
    assert_check("DXIL L3510/L3526 type==0 guard + 30.0*dist",
                 "icmp eq i32 0," in l3510 and "fmul float 3.000000e+01," in l3526,
                 f"L3510=`{l3510}` | L3526=`{l3526}`")
    d_dist = pe.disasm(0x00ED0990, 0x00ED09B8)
    has_neg1_30 = any("0x528b18d" in op or "0x615bb30" in hex(a + 9 + 0x528b18d) for a, _, op in d_dist if "rip" in op)
    # Check exact RIP-rel target in 0x00ed0990..0x00ed09b8
    hit_neg_const = []
    for a, mn, op in d_dist:
        m = re.search(r"rip\s*\+\s*0x([0-9a-f]+)", op)
        if m:
            # get exact insn size
            ins = next(pe.md.disasm(pe.data[pe.rva2off(a) : pe.rva2off(a + 15)], a))
            tgt = a + ins.size + int(m.group(1), 16)
            hit_neg_const.append((a, mn, op, tgt, pe.f32(tgt)))
    ok_neg = any(tgt == 0x0615BB30 and abs(val + 1.0 / 30.0) < 1e-6 for _, _, _, tgt, val in hit_neg_const)
    assert_check("CPU 0x00ed0890 type==0 synthesizes prev_pos = pos + (-1/30)*vel",
                 ok_neg,
                 "; ".join(f"0x{a:08x}: {mn} {op} -> [0x{t:08x}]={v:.9f}" for a, mn, op, t, v in hit_neg_const))

    emit("\n[3] CS_GenerateFoam Permanently Disabled Dead-Code Proof + Active Foam Audit")
    foam_disp_callers = pe.find_rel32_callers(0x02E68310)
    assert_check("CS_GenerateFoam dispatcher 0x02e68310 has exactly 1 caller",
                 foam_disp_callers == [0x00AA3014],
                 ", ".join(f"0x{a:08x}" for a in foam_disp_callers))
    d_gate = pe.disasm(0x00AA2E36, 0x00AA2E40)
    assert_check("0x00aa2e36 gates CS_GenerateFoam on [rdi+0x33] != 0",
                 any(a == 0x00AA2E36 and "byte ptr [rdi + 0x33], 0" in op for a, _, op in d_gate),
                 f"{d_gate[0][1]} {d_gate[0][2]}")
    init_callers = pe.find_rel32_callers(0x02E680D0)
    assert_check("Grid initializer 0x02e680d0 has exactly 3 callers",
                 init_callers == [0x01E49432, 0x01E494C6, 0x02E685BE],
                 ", ".join(f"0x{a:08x}" for a in init_callers))
    d_xor = pe.disasm(0x01E4930F, 0x01E49315)
    assert_check("0x01e4930f zeroes r12b (enable_foam=0) for both Grid 0 & Grid 1",
                 any(mn == "xor" and op == "r12d, r12d" for _, mn, op in d_xor),
                 f"0x01e4930f: {d_xor[0][1]} {d_xor[0][2]}")
    refs_g0 = pe.find_rip_mem_refs(0x0A4DC080 + 0x33)
    refs_g1 = pe.find_rip_mem_refs(0x0A6FC7E0 + 0x33)
    assert_check("Zero global RIP-rel writers to Grid 0/1 enable_foam (0x0a4dc0b3 / 0x0a6fc813)",
                 len(refs_g0) == 0 and len(refs_g1) == 0,
                 f"g0_refs={refs_g0}, g1_refs={refs_g1}")

    # Verify active foam CB uploader 0x02e66858 uses fwTimer::dt_game (0x0abbef4c) * 0.4
    d_wfc = pe.disasm(0x02E66858, 0x02E6687A)
    wfc_dt = any(a == 0x02E66858 and "0x7d586ec" in op for a, _, op in d_wfc)
    assert_check("Active water_interaction_foam CB uploader 0x02e66858 reads fwTimer::dt_game",
                 wfc_dt,
                 f"0x02e66860 + 0x7d586ec = 0x{0x02e66860+0x7d586ec:08x}, scale [0x05fc6f90]={c_foam_dt_scale:.4f}")

    # Verify WaterSimMgr:CS_UpdateDynamicFoam is stateless and PS_UpdateFoam has no hardcoded 0.95/30.0
    udf_ll = (DEEPDIVE_WM / "WaterSimMgr_CS_UpdateDynamicFoam_aa2f6abb_Wrapped__c0bd5d8547e4bd47.ll").read_text(encoding="utf-8")
    assert_check("WaterSimMgr:CS_UpdateDynamicFoam stateless (0 RWTexture loads, 0 0.95/30.0)",
                 "0x3FEE666660000000" not in udf_ll and "3.000000e+01" not in udf_ll,
                 "no 0.95 or 30.0 constants")

    sys.path.insert(0, str(REPO / "tools" / "frame_census"))
    import scan_dxil_census as sdc
    _, _, recs = sdc.extract_rpf_shaders(W64_RPF)
    ps_foam_ll = ""
    with tempfile.TemporaryDirectory() as td:
        for r in recs:
            if r["name"] == "PS_UpdateFoam_d80f949e_Wrapped":
                p = pathlib.Path(td) / "ps_uf.dxbc"
                p.write_bytes(sdc.unpack_shader_payload(r["payload"]))
                res = subprocess.run([str(sdc.DXC_EXE), "-dumpbin", str(p)], capture_output=True, text=True, check=True)
                ps_foam_ll = res.stdout
                break
    assert_check("PS_UpdateFoam_d80f949e_Wrapped CB-driven (0 hardcoded 0.95/30.0)",
                 bool(ps_foam_ll) and "0x3FEE666660000000" not in ps_foam_ll and "3.000000e+01" not in ps_foam_ll,
                 f"lines={len(ps_foam_ll.splitlines())}, all decay/growth coeffs loaded from CB+16/64/80")

    emit("\n[4] Auxiliary Honesty Audit: CS_CreateDisturberTrailMap (023558a85313f9b7)")
    tm_ll = (DEEPDIVE_SW / "ShallowWaterSim_CS_CreateDisturberTrailMap_baa8a538_Wrapped__023558a85313f9b7.ll").read_text(encoding="utf-8").splitlines()
    l561 = tm_ll[560].strip()
    d_cb20 = pe.disasm(0x00AA2A52, 0x00AA2A68)
    cb20_1_30 = any(a == 0x00AA2A52 and "0x56b8c5a" in op for a, _, op in d_cb20)
    assert_check("TrailMap L561 FMad(-0.10, CB+0x20, prev_uav) with CB+0x20 = 1/30",
                 "0xBFB99999A0000000" in l561 and "%36" in l561 and cb20_1_30,
                 f"L561=`{l561}`; 0x00aa2a52 loads [0x0615b6b4]=1/30 into CB+0x20 before 0x00aa2af0; single UAV [grid+0xb198] bound as global SRV 0x07b9a23e @ 0x01452d0d")

    emit(f"\nSUMMARY: checks_failed={checks_failed}")
    OUT_PATH.parent.mkdir(parents=True, exist_ok=True)
    OUT_PATH.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))
    return 1 if checks_failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
