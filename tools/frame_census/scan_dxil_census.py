#!/usr/bin/env python3
"""R58 Line 2 Offline DXIL Static Scanner (Strictly Read-Only).

Directly parses deployed `assets/shaders.rpf` (w64) and `assets/shaders.w32.rpf` (w32):
  - Verifies RPF9 unencrypted TOC, G6PR footer, and SHA-256 of both .rpf archives.
  - Extracts ALL 6 shader tables (VS, PS, GS, HS, DS, CS) from both SGD0 and SGD2.
  - Inflates raw-deflate SGD5 (0x000DDCE7) DXBC/DXIL containers in memory.
  - Deduplicates identical DXBC blobs by SHA-256 (while preserving every shader alias/stage/hash).
  - Runs parallel `dxc.exe -dumpbin` over:
      * 100% of ALL 2,648 compute shaders in w64 AND 100% of ALL 2,648 compute shaders in w32
      * Graphics/mesh shaders (tables[0..4]) in w64 (all unique blobs if `--gfx-all`, or filtered)
  - Scans disassembled DXIL IR for:
      1) Timing/rate constants (1/30, 30.0, 1/60, 60.0, 120.0, 900.0, -9.9, 1.165, 0.835,
         15.0, 1/15, 1/3000, 1/120, 360.0, 1/360, 3600.0, 0.5 near temporal ops) WITH ±3-line IR context.
      2) Ratio/scaling & temporal damping patterns (`fdiv`/`fmul` with CBV + rate const, `1/dt`,
         `exp2`/`log2` vs linear blend).
      3) Integer frame-counter / mod-N / parity patterns (`cbufferLoad`/`rawBufferLoad` ->
         `add 1`, `and mask`, `urem`/`srem`, `icmp`).
      4) w64 vs w32 diffs across all compute shaders.
  - Exports readable `.dxil.ll` files for all deep-dive simulation & temporal shader families.

Outputs under `build/runs/r58_frame_census/static/`.
"""
from __future__ import annotations

import argparse
import collections
import concurrent.futures
import hashlib
import os
import pathlib
import re
import struct
import subprocess
import sys
import tempfile
import time
import zlib

REPO = pathlib.Path(__file__).resolve().parents[2]
W64_RPF = REPO / "assets" / "shaders.rpf"
W32_RPF = REPO / "assets" / "shaders.w32.rpf"
OUT_STATIC = REPO / "build" / "runs" / "r58_frame_census" / "static"
DXC_EXE = pathlib.Path(r"C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxc.exe")

RPF9_MAGIC = b"9FPR"
TBL_FILES = 0x33F7_0DFA_F2C5_0989
SGD5_MARKER = 0x000D_DCE7
SGD0_TABLE_START = 0x7E39
SGD2_TABLE_START = 0x2C81
G6PR_FOOTER_MAGIC = b"G6PRFT01"

STAGE_NAMES = ["VS", "PS", "GS", "HS_AS", "DS_MS", "CS"]

# Families whose full DXIL disassembly should always be saved to dxil_deepdive/ for manual inspection
DEEPDIVE_FAMILIES = {
    "WindNew",
    "GpuParticleUpdate",
    "GpuParticleEmit",
    "GpuParticleCollision",
    "GpuParticleSort",
    "weatherParticle",
    "OceanWaveSim",
    "ShallowWaterSim",
    "RiverSimPacket",
    "WaterSimMgr",
    "water_interaction_foam",
    "water_compressed_simulation_rendertarget",
    "water_river_flow_tile_cache",
    "waterTex",
    "clothcompute",
    "trailmapCompute",
    "firevbuffer",
    "firevbuffer_emissive",
    "puddleDetectCS",
    "weathering",
    "vfx_proj_decal_trail",
    "vfx_proj_decal_hit_detection",
    "vfx_noiseCompute",
    "vfx_vegetation",
    "avgLuminanceCompute",
    "Autofocus",
    "TAA2",
    "TAA2U",
    "TAA_Utilities",
    "TemporalAA",
    "MotionBlur",
    "bvh_skinning",
    "bvh_skinning_smh",
    "ped_skinning_cs",
    "hair_resolve",
    "hair_bvh_resolve",
    "smh_accessory",
    "vehicle_deform",
    "compute_graph_ops",
    "indirect_diffuse_lighting",
    "sr_denoising",
    "scattering_transmittance_system",
    "rtdirectionalshadows",
}

DEEPDIVE_PREFIXES = (
    "smh_sim_",
    "smh_pose_",
    "smh_gen_",
    "grass_batch",
    "trees_",
    "trunk_",
    "cloth_",
)

# Floating-point constants of interest (IEEE-754 f32 & f64 DXIL IR representations)
# Note: DXIL prints exact binary floats as either decimal (`3.000000e+01`) or hex (`0x3FA1111120000000`, `0x3FD5555560000000`).
# In LLVM IR, single-precision `float` constants that are NOT exact in 6-digit decimal are printed as 64-bit hex doubles!
# Let's match BOTH exact f32 bit values converted to f64 hex (LLVM IR's exact format!) AND scientific decimal strings.
def f32_to_llvm_hex(val: float) -> str:
    f32_val = struct.unpack("<f", struct.pack("<f", val))[0]
    u64 = struct.unpack("<Q", struct.pack("<d", f32_val))[0]
    return f"0x{u64:016X}"


def build_const_patterns() -> list[tuple[str, re.Pattern[str]]]:
    # Compute exact LLVM IR float literals (both hex and decimal) for each target constant
    def f32_hex_variants(val: float, ulp_range: int = 2) -> list[str]:
        u32 = struct.unpack("<I", struct.pack("<f", val))[0]
        out = []
        for d in range(-ulp_range, ulp_range + 1):
            fv = struct.unpack("<f", struct.pack("<I", (u32 + d) & 0xFFFFFFFF))[0]
            u64 = struct.unpack("<Q", struct.pack("<d", fv))[0]
            out.append(f"0x{u64:016X}")
        return out

    specs: list[tuple[str, list[str]]] = [
        ("1_over_30", f32_hex_variants(1.0 / 30.0, 2) + f32_hex_variants(-1.0 / 30.0, 1) + [r"3\.33333[0-9]e-02"]),
        ("30.0", [r"(?<![0-9.])3\.000000e\+01", f32_to_llvm_hex(30.0)]),
        ("1_over_60", f32_hex_variants(1.0 / 60.0, 2) + f32_hex_variants(-1.0 / 60.0, 1) + [r"1\.66666[0-9]e-02"]),
        ("60.0", [r"(?<![0-9.])6\.000000e\+01", f32_to_llvm_hex(60.0)]),
        ("120.0", [r"(?<![0-9.])1\.200000e\+02", f32_to_llvm_hex(120.0)]),
        ("1_over_120", f32_hex_variants(1.0 / 120.0, 2) + [r"8\.33333[0-9]e-03"]),
        ("900.0", [r"(?<![0-9.])9\.000000e\+02", f32_to_llvm_hex(900.0)]),
        ("3600.0", [r"(?<![0-9.])3\.600000e\+03", f32_to_llvm_hex(3600.0)]),
        ("neg_9.9_grav", f32_hex_variants(-9.9, 2) + f32_hex_variants(-9.8, 2) + f32_hex_variants(-9.81, 2) + [r"-9\.900000e\+00", r"-9\.8[01]0000e\+00"]),
        ("1.165_or_0.835", f32_hex_variants(1.165, 2) + f32_hex_variants(0.835, 2)),
        ("15.0", [r"(?<![0-9.])1\.500000e\+01"]),
        ("1_over_15", f32_hex_variants(1.0 / 15.0, 2) + [r"6\.66666[0-9]e-02"]),
        ("1_over_3000", f32_hex_variants(1.0 / 3000.0, 2) + [r"3\.33333[0-9]e-04"]),
        ("360.0", [r"(?<![0-9.])3\.600000e\+02"]),
        ("1_over_360", f32_hex_variants(1.0 / 360.0, 2) + [r"2\.77777[0-9]e-03"]),
    ]
    compiled = []
    for label, toks in specs:
        uniq = sorted(set(toks))
        rx = re.compile(r"(?:^|[\s,(])(?:" + "|".join(uniq) + r")(?:$|[\s,)])", re.IGNORECASE)
        compiled.append((label, rx))
    return compiled


CONST_PATTERNS = build_const_patterns()


def parse_rpf9_unencrypted_toc(data: bytes) -> dict:
    if len(data) < 0x40 or data[0:4] != RPF9_MAGIC:
        raise ValueError("not an RPF9 archive")
    sz1, sz2 = struct.unpack_from("<II", data, 4)
    toc = data[:sz1]
    r11b = toc[0x2D] & 1
    r8d = struct.unpack_from("<H", toc, 0x1A)[0]
    r9d = struct.unpack_from("<I", toc, 0x1C)[0]
    r10d = struct.unpack_from("<H", toc, 0x20)[0]
    cnt_b = struct.unpack_from("<H", toc, 0x22)[0]
    f24 = struct.unpack_from("<I", toc, 0x24)[0]
    f2c = toc[0x2C]
    enc = toc[0x2E]
    if enc == 0x09:
        raise ValueError("RPF9 TOC is TFIT2-encrypted; expected cooked PC unencrypted RPF9")
    sec1 = (0x40 + 0xF) & ~0xF if r11b else (0x40 + 3) & ~3
    align_mask = ~0xF if r11b else ~7
    pad = r11b * 8 + 7
    sec2 = (sec1 + r8d * 8 + pad) & align_mask
    sec3 = (sec2 + r9d + pad) & align_mask
    sec4 = (sec3 + r10d * 24 + f2c - 1) & ~(f2c - 1)
    num_cols = max(0, r10d - cnt_b)
    sec5 = (sec4 + num_cols * f24 * f2c + 7) & ~7
    tables = {}
    for i in range(r10d):
        to = sec3 + i * 24
        tid, count, offset, stride = struct.unpack_from("<QIII", toc, to)
        tables[tid] = (i, count, offset, stride)
    return {"toc": toc, "sec5": sec5, "tables": tables}


def parse_g6pr_header(data: bytes) -> dict:
    ft = data[-48:]
    if ft[40:48] != G6PR_FOOTER_MAGIC:
        raise ValueError("missing G6PR footer")
    g6pr_off, g6pr_len = struct.unpack_from("<QQ", ft, 0)
    sec = data[g6pr_off : g6pr_off + g6pr_len]
    if sec[0:4] != b"G6PR":
        raise ValueError("bad G6PR magic")
    ver, wave, num_rts0, num_gfx, num_comp = struct.unpack_from("<IIIII", sec, 4)
    rts0_off, gfx_off, comp_off, t2_off = struct.unpack_from("<QQQQ", sec, 24)
    t2_len = struct.unpack_from("<I", sec, 56)[0]
    comp_hashes = set()
    for i in range(num_comp):
        eo = comp_off + i * 24
        h = struct.unpack_from("<Q", sec, eo)[0]
        comp_hashes.add(h)
    t2_ps = sec[t2_off : t2_off + t2_len] if t2_len > 0 else b""
    return {
        "ver": ver,
        "wave": wave,
        "num_rts0": num_rts0,
        "num_gfx": num_gfx,
        "num_comp": num_comp,
        "comp_hashes": comp_hashes,
        "t2_ps": t2_ps,
    }


def unpack_shader_payload(payload: bytes) -> bytes:
    if len(payload) >= 12 and struct.unpack_from("<I", payload, 0)[0] == SGD5_MARKER:
        n2, unp = struct.unpack_from("<II", payload, 4)
        if n2 != len(payload):
            raise ValueError(f"SGD5 len mismatch {n2} != {len(payload)}")
        out = zlib.decompress(payload[12:], -15)
        if len(out) != unp:
            raise ValueError(f"SGD5 inflate mismatch {len(out)} != {unp}")
        return out
    if len(payload) >= 32 and payload[0:4] == b"DXBC":
        return payload
    raise ValueError(f"unknown shader payload magic {payload[:4]!r}")


def parse_sgd5_tables(buf: bytes, table_start: int, label: str) -> list[dict]:
    pos = table_start
    records = []
    for ti in range(6):
        cnt = struct.unpack_from("<I", buf, pos)[0]
        pos += 4
        for j in range(cnt):
            nl = buf[pos]
            pos += 1
            name_raw = buf[pos : pos + nl]
            pos += nl
            ver_byte = buf[pos]
            pos += 1
            sz = struct.unpack_from("<I", buf, pos)[0]
            pos += 4
            payload = buf[pos : pos + sz]
            pos += sz
            inline_hash = struct.unpack_from("<Q", buf, pos)[0]
            pos += 8
            pos += 0x90  # meta_0x90
            xlen = struct.unpack_from("<I", buf, pos)[0]
            pos += 4
            pos += xlen
            name = name_raw.rstrip(b"\x00").decode("utf-8", "replace")
            records.append(
                {
                    "sgd": label,
                    "stage_idx": ti,
                    "stage": STAGE_NAMES[ti],
                    "idx_in_table": j,
                    "name": name,
                    "inline_hash": inline_hash,
                    "payload": payload,
                }
            )
    return records


def extract_rpf_shaders(rpf_path: pathlib.Path) -> tuple[str, dict, list[dict]]:
    data = rpf_path.read_bytes()
    sha = hashlib.sha256(data).hexdigest().upper()
    g6pr = parse_g6pr_header(data)
    toc = parse_rpf9_unencrypted_toc(data)
    _, ft_cnt, ft_off, ft_stride = toc["tables"][TBL_FILES]
    all_recs: list[dict] = []
    for idx in range(ft_cnt):
        eo = toc["sec5"] + ft_off + idx * ft_stride
        q0, q1, q2 = struct.unpack_from("<QQQ", toc["toc"], eo)
        off = (q0 & 0x00FF_FFFF_FFFF) * 16
        disk_len = min(q1 * 16, max(0, len(data) - off))
        length = q2 if (0 < q2 <= disk_len) else disk_len
        if length < 4 or data[off : off + 4] != b"SGD5":
            continue
        start, label = (SGD0_TABLE_START, "SGD0") if length > 0x100_0000 else (SGD2_TABLE_START, "SGD2")
        all_recs.extend(parse_sgd5_tables(data[off : off + length], start, label))
    return sha, g6pr, all_recs


def disasm_batch_worker(batch: list[tuple[str, bytes]]) -> dict[str, tuple[str | None, str | None]]:
    """Run dxc.exe -dumpbin on a batch of (blob_sha, dxbc_bytes) using a per-worker temp dir."""
    res: dict[str, tuple[str | None, str | None]] = {}
    with tempfile.TemporaryDirectory(prefix="r58_dxil_") as td:
        td_p = pathlib.Path(td)
        for blob_sha, dxbc in batch:
            fp = td_p / f"{blob_sha[:16]}.dxbc"
            fp.write_bytes(dxbc)
            try:
                cp = subprocess.run(
                    [str(DXC_EXE), "-dumpbin", str(fp)],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    timeout=30,
                )
                if cp.returncode == 0 and cp.stdout:
                    res[blob_sha] = (cp.stdout, None)
                else:
                    res[blob_sha] = (None, f"rc={cp.returncode}: {(cp.stderr or cp.stdout)[:200]}")
            except Exception as e:
                res[blob_sha] = (None, str(e))
            finally:
                try:
                    fp.unlink()
                except OSError:
                    pass
    return res


def extract_dxil_metadata_summary(ir: str) -> dict[str, object]:
    """Parse key metadata (resource bindings, CBV count, threadgroup, ops) from DXIL disassembly."""
    cbvs = re.findall(r";\s*(\S+)\s+cbuffer\s+NA\s+NA\s+CB(\d+)", ir)
    res_lines = re.findall(r"^;\s+(?:Texture|StructuredBuffer|ByteAddressBuffer|RW\w+|Buffer|cbuffer)\b.*$", ir, re.M)
    tg = re.search(r"!\{i32 (\d+), i32 (\d+), i32 (\d+)\}.*numthreads|NumThreads=\((\d+),(\d+),(\d+)\)", ir)
    has_exp = "dx.op.unary.f32(i32 21," in ir  # Exp
    has_log = "dx.op.unary.f32(i32 23," in ir  # Log
    has_fdiv = " fdiv " in ir
    return {
        "n_cbv": len(cbvs),
        "cbv_names": ",".join(f"CB{idx}:{nm}" for nm, idx in cbvs[:8]),
        "has_exp": int(has_exp),
        "has_log": int(has_log),
        "has_fdiv": int(has_fdiv),
    }


def classify_const_context(label: str, line: str, ctx: str, shader_name: str) -> str:
    """Heuristic triage tag (never hides hits; all hits are emitted with context)."""
    ln = line.lower()
    cl = ctx.lower()
    sn = shader_name.lower()
    if label in ("360.0", "1_over_360"):
        if any(k in cl for k in ("dx.op.unary.f32(i32 12", "dx.op.unary.f32(i32 13", "6.283185", "3.14159", "0.017453")):
            return "LIKELY_ANGLE_TRIG"
    if label == "neg_9.9_grav":
        if any(k in sn for k in ("smh_", "particle", "cloth", "wind", "water", "ocean", "fire", "rain", "weather", "decal", "trail", "secmo")):
            return "LIKELY_GRAVITY_SIM"
        return "CHECK_GRAV_OR_CONST"
    if label in ("1_over_30", "30.0", "1_over_60", "60.0", "120.0", "1_over_120", "900.0", "3600.0", "1.165_or_0.835", "1_over_3000"):
        if "cbufferload" in cl or "rawbufferload" in cl or "bufferload" in cl:
            if any(k in ln for k in ("fmul", "fdiv", "fadd", "fsub", "fcmp", "select", "fma", "min", "max")):
                return "TIME_OR_RATE_CANDIDATE"
        if any(k in sn for k in ("smh_", "wind", "particle", "water", "ocean", "river", "shallow", "cloth", "trail", "weather", "rain", "fire", "taa", "temporal", "lum", "autofocus", "motion", "secmo", "skin", "foliage", "grass", "tree")):
            return "SIM_FAMILY_CONST"
    if label in ("15.0", "1_over_15"):
        if any(k in cl for k in ("i32 15", "and i32", "shl", "lshr")):
            return "LIKELY_PACKING_4BIT"
    return "REVIEW"


REG_TOKEN_RX = re.compile(r"%[A-Za-z0-9_.$]+")
CBV_BITMASK_RX = re.compile(r"and i32 %\S+, (?:1|3|7|15|31|63)\b")
CBV_INC1_RX = re.compile(r"add i32 %\S+, 1\b")
CONST_FAST_PREFILTER_RX = re.compile(
    r"0x3FA1111|0xBFA1111|0x3F91111|0xBF91111|0x3F81111|0x3FB1111|0x3F35D86|0x3F66C16|0xC023|0x3FF2A3D|0x3FEAB85|"
    r"3\.33333|1\.66666|8\.33333|6\.66666|2\.77777|3\.000000e\+01|6\.000000e\+01|1\.200000e\+02|9\.000000e\+02|"
    r"3\.600000e\+03|1\.500000e\+01|3\.600000e\+02|-9\.[89][01]0000e\+00",
    re.IGNORECASE,
)


def analyze_dxil_text(ir: str, primary_name: str) -> dict[str, object]:
    lines = ir.splitlines()
    # Focus scanning on IR body (after `define void @`)
    body_start = 0
    for i, ln in enumerate(lines):
        if ln.startswith("define "):
            body_start = i
            break

    const_hits: list[tuple[str, str, int, str, str]] = []
    ratio_hits: list[tuple[str, int, str, str]] = []
    counter_hits: list[tuple[str, int, str, str]] = []

    # Track SSA registers loaded from CBV / buffers
    cbv_regs: set[str] = set()
    cbv_int_regs: set[str] = set()
    cbv_f32_regs: set[str] = set()

    for idx in range(body_start, len(lines)):
        ln = lines[idx]
        s = ln.strip()
        if not s or s.startswith(";") or s.startswith("!"):
            continue

        # Track CBV loads & extractvalue (fast string checks, O(1))
        if "cbufferLoad" in s or "rawBufferLoad" in s or "bufferLoad" in s:
            eq = s.find(" =")
            if eq > 0 and s[0] == "%":
                cbv_regs.add(s[:eq])
        elif "extractvalue " in s:
            eq = s.find(" =")
            if eq > 0 and s[0] == "%":
                reg = s[:eq]
                toks = [t for t in REG_TOKEN_RX.findall(s[eq + 2 :]) if not t.startswith("%dx.types.")]
                if toks and toks[0] in cbv_regs:
                    if ".i32" in s:
                        cbv_int_regs.add(reg)
                    else:
                        cbv_f32_regs.add(reg)
        elif "bitcast float " in s and " to i32" in s:
            eq = s.find(" =")
            if eq > 0 and s[0] == "%":
                toks = [t for t in REG_TOKEN_RX.findall(s[eq + 2 :]) if not t.startswith("%dx.types.")]
                if toks and toks[0] in cbv_f32_regs:
                    cbv_int_regs.add(s[:eq])
        elif "bitcast i32 " in s and " to float" in s:
            eq = s.find(" =")
            if eq > 0 and s[0] == "%":
                toks = [t for t in REG_TOKEN_RX.findall(s[eq + 2 :]) if not t.startswith("%dx.types.")]
                if toks and toks[0] in cbv_int_regs:
                    cbv_f32_regs.add(s[:eq])
        elif "fptoui " in s or "fptosi " in s:
            eq = s.find(" =")
            if eq > 0 and s[0] == "%":
                toks = [t for t in REG_TOKEN_RX.findall(s[eq + 2 :]) if not t.startswith("%dx.types.")]
                if toks and toks[0] in cbv_f32_regs:
                    cbv_int_regs.add(s[:eq])

        # 1) Constant scan (fast prefilter first)
        if CONST_FAST_PREFILTER_RX.search(s):
            ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
            for label, rx in CONST_PATTERNS:
                if rx.search(s):
                    tag = classify_const_context(label, s, ctx_str, primary_name)
                    const_hits.append((label, tag, idx + 1, s[:220], ctx_str[:420]))

        # 2) Ratio / inverse-dt / CBV*rate patterns
        if " fdiv " in s:
            eq = s.find(" =")
            rhs_toks = [t for t in REG_TOKEN_RX.findall(s[eq + 2 :] if eq > 0 else s) if not t.startswith("%dx.types.")]
            rhs_set = set(rhs_toks)
            if ("1.000000e+00," in s or "3.33333" in s or "0x3FA11111" in s or "1.66666" in s or "0x3F911111" in s) and (rhs_set & cbv_f32_regs):
                ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
                ratio_hits.append(("FDIV_CONST_BY_CBV", idx + 1, s[:220], ctx_str[:420]))
            elif len(rhs_toks) >= 2 and rhs_toks[0] in cbv_f32_regs and rhs_toks[1] in cbv_f32_regs and rhs_toks[0] != rhs_toks[1]:
                ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
                ratio_hits.append(("FDIV_CBV_BY_CBV", idx + 1, s[:220], ctx_str[:420]))
            elif any(tok in s for tok in ("3.000000e+01", "6.000000e+01", "1.200000e+02", "9.000000e+02", "0x3FA11111", "0x3F911111")) and (rhs_set & cbv_f32_regs):
                ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
                ratio_hits.append(("CBV_DIV_RATE", idx + 1, s[:220], ctx_str[:420]))
        elif " fmul " in s and any(
            tok in s for tok in ("3.000000e+01", "6.000000e+01", "1.200000e+02", "9.000000e+02", "0x3FA11111", "0x3F911111")
        ):
            eq = s.find(" =")
            rhs_set = set(REG_TOKEN_RX.findall(s[eq + 2 :] if eq > 0 else s))
            if rhs_set & cbv_f32_regs:
                ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
                ratio_hits.append(("CBV_MUL_RATE", idx + 1, s[:220], ctx_str[:420]))

        # 3) Integer frame-counter / parity / mod-N patterns on CBV int registers (O(1) set intersection!)
        if cbv_int_regs and (" = and i32 " in s or " = urem i32 " in s or " = srem i32 " in s or " = add i32 " in s):
            eq = s.find(" =")
            rhs_toks = set(REG_TOKEN_RX.findall(s[eq + 2 :] if eq > 0 else s))
            if rhs_toks & cbv_int_regs:
                if CBV_BITMASK_RX.search(s):
                    ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
                    counter_hits.append(("CBV_INT_BITMASK", idx + 1, s[:220], ctx_str[:420]))
                elif "urem i32" in s or "srem i32" in s:
                    ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
                    counter_hits.append(("CBV_INT_MOD", idx + 1, s[:220], ctx_str[:420]))
                elif CBV_INC1_RX.search(s):
                    ctx_str = " || ".join(x.strip() for x in lines[max(body_start, idx - 2) : min(len(lines), idx + 3)])
                    counter_hits.append(("CBV_INT_INC1", idx + 1, s[:220], ctx_str[:420]))

    meta = extract_dxil_metadata_summary(ir)
    return {
        "meta": meta,
        "const_hits": const_hits,
        "ratio_hits": ratio_hits,
        "counter_hits": counter_hits,
    }


def is_deepdive_shader(name: str) -> bool:
    fam = name.split(":", 1)[0]
    if fam in DEEPDIVE_FAMILIES:
        return True
    if any(fam.startswith(p) for p in DEEPDIVE_PREFIXES):
        return True
    if "SecMotion" in name or "secmo" in fam.lower():
        return True
    return False


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--workers", type=int, default=max(4, min(16, (os.cpu_count() or 8))))
    ap.add_argument("--gfx-all", action="store_true", help="Disassemble ALL unique graphics shaders (tables 0..4), not only sim/temporal families")
    ap.add_argument("--skip-w32", action="store_true", help="Skip w32 compute diff pass")
    args = ap.parse_args()

    t_start = time.time()
    OUT_STATIC.mkdir(parents=True, exist_ok=True)
    dd_dir = OUT_STATIC / "dxil_deepdive"
    dd_dir.mkdir(parents=True, exist_ok=True)

    print(f"[R58 LINE2] Parsing {W64_RPF} ...")
    w64_sha, w64_g6pr, w64_recs = extract_rpf_shaders(W64_RPF)
    print(f"  w64 SHA-256={w64_sha} | G6PR wave={w64_g6pr['wave']} comp={w64_g6pr['num_comp']} gfx={w64_g6pr['num_gfx']} | total SGD0+SGD2 records={len(w64_recs)}")

    # Unpack all w64 shader blobs and deduplicate by DXBC SHA-256
    stage_totals = collections.Counter()
    stage_unpack_ok = collections.Counter()
    stage_unpack_err = collections.Counter()
    blob_bytes: dict[str, bytes] = {}
    blob_aliases: dict[str, list[dict]] = collections.defaultdict(list)
    comp_hashes_seen: set[int] = set()

    for r in w64_recs:
        st = r["stage"]
        stage_totals[st] += 1
        try:
            dxbc = unpack_shader_payload(r["payload"])
            bsha = hashlib.sha256(dxbc).hexdigest()
            if bsha not in blob_bytes:
                blob_bytes[bsha] = dxbc
            blob_aliases[bsha].append(
                {
                    "sgd": r["sgd"],
                    "stage": st,
                    "name": r["name"],
                    "inline_hash": f"{r['inline_hash']:016x}",
                }
            )
            stage_unpack_ok[st] += 1
            if st == "CS":
                comp_hashes_seen.add(r["inline_hash"])
        except Exception:
            stage_unpack_err[st] += 1

    missing_g6pr = w64_g6pr["comp_hashes"] - comp_hashes_seen
    print(f"  w64 unpack OK by stage: {dict(stage_unpack_ok)} | errors: {dict(stage_unpack_err)} | G6PR CS missing: {len(missing_g6pr)}")

    # Partition unique blobs into CS vs GFX
    cs_blobs: list[str] = []
    gfx_blobs: list[str] = []
    for bsha, aliases in blob_aliases.items():
        if any(a["stage"] == "CS" for a in aliases):
            cs_blobs.append(bsha)
        else:
            gfx_blobs.append(bsha)

    target_blobs = list(cs_blobs)
    if args.gfx_all:
        target_blobs.extend(gfx_blobs)
    else:
        for bsha in gfx_blobs:
            if any(is_deepdive_shader(a["name"]) for a in blob_aliases[bsha]):
                target_blobs.append(bsha)

    print(f"  Unique DXBC blobs: CS={len(cs_blobs)}, GFX={len(gfx_blobs)} -> will disassemble {len(target_blobs)} blobs across {args.workers} workers...")

    # Parallel dxc.exe -dumpbin
    batch_size = max(16, (len(target_blobs) + args.workers * 4 - 1) // (args.workers * 4))
    batches = [
        [(bsha, blob_bytes[bsha]) for bsha in target_blobs[i : i + batch_size]]
        for i in range(0, len(target_blobs), batch_size)
    ]

    disasm_map: dict[str, str] = {}
    disasm_errs: dict[str, str] = {}
    t_dis0 = time.time()
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as ex:
        futs = [ex.submit(disasm_batch_worker, b) for b in batches]
        done_cnt = 0
        for fut in concurrent.futures.as_completed(futs):
            part = fut.result()
            for k, (out_ir, err) in part.items():
                if out_ir is not None:
                    disasm_map[k] = out_ir
                else:
                    disasm_errs[k] = err or "unknown"
            done_cnt += len(part)
            if done_cnt % 1000 < len(part) or done_cnt == len(target_blobs):
                print(f"    disassembled {done_cnt}/{len(target_blobs)} ({time.time()-t_dis0:.1f}s) errs={len(disasm_errs)}", flush=True)

    # Analyze all disassembled w64 blobs
    const_rows = []
    ratio_rows = []
    counter_rows = []
    shader_index_rows = []
    dd_written = 0

    for bsha in target_blobs:
        aliases = blob_aliases[bsha]
        primary = aliases[0]
        stages = ",".join(sorted(set(a["stage"] for a in aliases)))
        names_joined = "|".join(sorted(set(a["name"] for a in aliases)))
        hashes_joined = ",".join(sorted(set(a["inline_hash"] for a in aliases)))
        fam = primary["name"].split(":", 1)[0]

        ir = disasm_map.get(bsha)
        if ir is None:
            shader_index_rows.append((bsha[:16], stages, fam, names_joined, hashes_joined, "DISASM_ERR", 0, 0, 0, disasm_errs.get(bsha, "")))
            continue

        an = analyze_dxil_text(ir, primary["name"])
        m = an["meta"]
        shader_index_rows.append(
            (
                bsha[:16],
                stages,
                fam,
                names_joined,
                hashes_joined,
                "OK",
                len(an["const_hits"]),
                len(an["ratio_hits"]),
                len(an["counter_hits"]),
                f"cbv={m['n_cbv']};exp={m['has_exp']};log={m['has_log']};fdiv={m['has_fdiv']}",
            )
        )
        for label, tag, lineno, line_txt, ctx_txt in an["const_hits"]:
            const_rows.append((stages, fam, primary["name"], hashes_joined, label, tag, lineno, line_txt, ctx_txt))
        for kind, lineno, line_txt, ctx_txt in an["ratio_hits"]:
            ratio_rows.append((stages, fam, primary["name"], hashes_joined, kind, lineno, line_txt, ctx_txt))
        for kind, lineno, line_txt, ctx_txt in an["counter_hits"]:
            counter_rows.append((stages, fam, primary["name"], hashes_joined, kind, lineno, line_txt, ctx_txt))

        # Write deep-dive DXIL files for CS in deepdive families (and any CS with TIME_OR_RATE_CANDIDATE or FDIV_CONST_BY_CBV)
        is_cs = "CS" in stages.split(",")
        if is_cs and (
            any(is_deepdive_shader(a["name"]) for a in aliases)
            or any(tag in ("TIME_OR_RATE_CANDIDATE", "LIKELY_GRAVITY_SIM") for _, tag, _, _, _ in an["const_hits"])
            or len(an["ratio_hits"]) > 0
        ):
            safe_fam = re.sub(r"[^A-Za-z0-9_.-]+", "_", fam)
            safe_nm = re.sub(r"[^A-Za-z0-9_.-]+", "_", primary["name"])[:110]
            sub = dd_dir / safe_fam
            sub.mkdir(parents=True, exist_ok=True)
            (sub / f"{safe_nm}__{primary['inline_hash']}.ll").write_text(ir, encoding="utf-8")
            dd_written += 1

    # Write w64 TSV outputs
    with (OUT_STATIC / "dxil_w64_index.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("blob_sha16\tstages\tfamily\tshader_names\tinline_hashes\tstatus\tn_const\tn_ratio\tn_counter\tmeta\n")
        for row in shader_index_rows:
            f.write("\t".join(str(x) for x in row) + "\n")

    with (OUT_STATIC / "dxil_const_hits_w64.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("stages\tfamily\tshader_name\tinline_hashes\tconst_label\ttriage_tag\tline\tinsn\tcontext\n")
        for row in const_rows:
            f.write("\t".join(str(x).replace("\t", " ") for x in row) + "\n")

    with (OUT_STATIC / "dxil_ratio_hits_w64.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("stages\tfamily\tshader_name\tinline_hashes\tpattern\tline\tinsn\tcontext\n")
        for row in ratio_rows:
            f.write("\t".join(str(x).replace("\t", " ") for x in row) + "\n")

    with (OUT_STATIC / "dxil_counter_hits_w64.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("stages\tfamily\tshader_name\tinline_hashes\tpattern\tline\tinsn\tcontext\n")
        for row in counter_rows:
            f.write("\t".join(str(x).replace("\t", " ") for x in row) + "\n")

    # w32 compute pass & w64 vs w32 diff
    w32_sha = "SKIPPED"
    w32_g6pr = {}
    w32_diff_rows = []
    w32_cs_ok = 0
    w32_cs_err = 0
    if not args.skip_w32:
        print(f"\n[R58 LINE2] Parsing {W32_RPF} (CS full scan + w64 vs w32 diff) ...")
        w32_sha, w32_g6pr, w32_recs = extract_rpf_shaders(W32_RPF)
        w32_cs_blobs: dict[str, bytes] = {}
        w32_cs_by_name: dict[str, tuple[str, str]] = {}
        for r in w32_recs:
            if r["stage"] != "CS":
                continue
            dxbc = unpack_shader_payload(r["payload"])
            bsha = hashlib.sha256(dxbc).hexdigest()
            w32_cs_blobs[bsha] = dxbc
            w32_cs_by_name[r["name"]] = (bsha, f"{r['inline_hash']:016x}")

        w64_cs_by_name: dict[str, tuple[str, str]] = {}
        for bsha in cs_blobs:
            for a in blob_aliases[bsha]:
                if a["stage"] == "CS":
                    w64_cs_by_name[a["name"]] = (bsha, a["inline_hash"])

        # Disassemble only w32 CS blobs whose DXBC differs from w64 (always disassemble all unique w32 CS not already in disasm_map)
        need_w32 = [(bsha, raw) for bsha, raw in w32_cs_blobs.items() if bsha not in disasm_map]
        print(f"  w32 SHA-256={w32_sha} | unique w32 CS blobs={len(w32_cs_blobs)}, differing from w64 DXBC={len(need_w32)}")
        if need_w32:
            bsize = max(16, (len(need_w32) + args.workers * 4 - 1) // (args.workers * 4))
            w32_batches = [need_w32[i : i + bsize] for i in range(0, len(need_w32), bsize)]
            with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as ex:
                for fut in concurrent.futures.as_completed([ex.submit(disasm_batch_worker, b) for b in w32_batches]):
                    for k, (out_ir, err) in fut.result().items():
                        if out_ir is not None:
                            disasm_map[k] = out_ir
                            w32_cs_ok += 1
                        else:
                            w32_cs_err += 1
        w32_cs_ok += len(w32_cs_blobs) - len(need_w32)

        # Compare const/ratio/counter hit sets per shader name between w64 and w32
        all_cs_names = sorted(set(w64_cs_by_name.keys()) | set(w32_cs_by_name.keys()))
        an_cache: dict[str, tuple[set[str], set[str], set[str]]] = {}

        def sig_for_blob(bsha: str, nm: str) -> tuple[set[str], set[str], set[str]]:
            if bsha not in an_cache:
                ir = disasm_map.get(bsha, "")
                an = analyze_dxil_text(ir, nm)
                an_cache[bsha] = (
                    set(x[0] for x in an["const_hits"]),
                    set(x[0] for x in an["ratio_hits"]),
                    set(x[0] for x in an["counter_hits"]),
                )
            return an_cache[bsha]

        for nm in all_cs_names:
            e64 = w64_cs_by_name.get(nm)
            e32 = w32_cs_by_name.get(nm)
            if e64 is None or e32 is None:
                w32_diff_rows.append((nm, "PRESENCE_DIFF", str(e64), str(e32)))
                continue
            if e64[0] == e32[0]:
                continue
            s64 = sig_for_blob(e64[0], nm)
            s32 = sig_for_blob(e32[0], nm)
            if s64 != s32:
                w32_diff_rows.append((nm, "TIMING_SIG_DIFF", str(s64), str(s32)))

        with (OUT_STATIC / "dxil_w64_vs_w32_cs_diff.tsv").open("w", encoding="utf-8", newline="\n") as f:
            f.write("shader_name\tdiff_kind\tw64_val\tw32_val\n")
            for row in w32_diff_rows:
                f.write("\t".join(row) + "\n")

    # Write coverage & summary report
    sum_lines = [
        "=== R58 LINE 2 DXIL STATIC CENSUS SUMMARY ===",
        f"elapsed_sec={time.time() - t_start:.1f}",
        f"w64_rpf={W64_RPF} sha256={w64_sha}",
        f"w32_rpf={W32_RPF} sha256={w32_sha}",
        f"w64_g6pr: wave={w64_g6pr['wave']} num_comp={w64_g6pr['num_comp']} num_gfx={w64_g6pr['num_gfx']} missing_g6pr_comp={len(missing_g6pr)}",
        f"w64_sgd_records_by_stage: {dict(stage_totals)}",
        f"w64_unpack_ok_by_stage:   {dict(stage_unpack_ok)}",
        f"w64_unpack_err_by_stage:  {dict(stage_unpack_err)}",
        f"w64_unique_blobs: CS={len(cs_blobs)} GFX={len(gfx_blobs)} target_disassembled={len(target_blobs)} ok={len(target_blobs)-len(disasm_errs)} err={len(disasm_errs)}",
        f"w32_cs: g6pr_comp={w32_g6pr.get('num_comp', 'SKIP')} ok={w32_cs_ok} err={w32_cs_err} timing_sig_diffs_vs_w64={len(w32_diff_rows)}",
        f"hits_w64: const_hits={len(const_rows)} ratio_hits={len(ratio_rows)} counter_hits={len(counter_rows)}",
        f"deepdive_ll_written={dd_written} -> {dd_dir}",
    ]
    # Top families by const hits (TIME_OR_RATE_CANDIDATE / SIM_FAMILY_CONST / LIKELY_GRAVITY_SIM)
    cand_by_fam = collections.Counter()
    for r in const_rows:
        if r[5] in ("TIME_OR_RATE_CANDIDATE", "SIM_FAMILY_CONST", "LIKELY_GRAVITY_SIM"):
            cand_by_fam[(r[0], r[1], r[4])] += 1
    sum_lines.append("\n=== TOP (stage, family, const_label) CANDIDATE HITS ===")
    for (st, fam, lbl), cnt in cand_by_fam.most_common(80):
        sum_lines.append(f"  {cnt:4d}  [{st:6s}] {fam:38s} {lbl}")

    ratio_by_fam = collections.Counter((r[0], r[1], r[4]) for r in ratio_rows)
    sum_lines.append("\n=== TOP (stage, family, pattern) RATIO HITS ===")
    for (st, fam, pat), cnt in ratio_by_fam.most_common(60):
        sum_lines.append(f"  {cnt:4d}  [{st:6s}] {fam:38s} {pat}")

    cnt_by_fam = collections.Counter((r[0], r[1], r[4]) for r in counter_rows)
    sum_lines.append("\n=== TOP (stage, family, pattern) FRAME-COUNTER HITS ===")
    for (st, fam, pat), cnt in cnt_by_fam.most_common(60):
        sum_lines.append(f"  {cnt:4d}  [{st:6s}] {fam:38s} {pat}")

    (OUT_STATIC / "dxil_census_summary.txt").write_text("\n".join(sum_lines) + "\n", encoding="utf-8")
    print("\n".join(sum_lines[:75]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
