#!/usr/bin/env python3
"""R58 Line 3 & Line 4 Offline EXE Static Scanner (Strictly Read-Only).

Scans deployed `assets/gta6pc.exe` (and verifies SHA-256) using PE `.pdata` exact function
boundaries + vectorized numpy RIP-relative xref discovery + Capstone x86-64 disassembly:
  - 3.1 Frame counters / mod-N cadence gates across all 9 `fwTimer` domain `seq` fields
        (`domain+0x04`) plus render frame mirrors `[0x0abce29c]` and `[0x0abce2d8]`.
        Automatically tags mod-N / parity / frame-delta patterns and attaches nearby `.rdata`
        strings + 1-hop caller context so subsystem attribution is grounded in binary evidence.
  - 3.2 `dt_game` (`0x0abbef4c`), `inv_dt` (`0x0abbef54`), `dt_ms` (`0x0abbef50`) readers:
        Maps every read to its exact `.pdata` function, classifies how the loaded `dt` is used
        (multiply / divide / compare-clamp / sub-timer / store-pass / unused-or-indirect),
        and flags functions that ALSO load 30 Hz / 60 Hz float constants (1/30, 30.0, 1/60, 60.0)
        or belong to target subsystems (camera, particles, wind, cloth/ropes, foot IK/SecMotion,
        vehicles, AI/traffic, weapons/recoil/shake, UI/menu, script VM, trails/decals/weather).
  - 3.3 Subsystem string / RTTI anchor map + `.rdata` 30 Hz constant xref scan for target
        subsystems (Line 4 CPU-side emitters, anim events/blend, script VM `WAIT`, cloth/ropes,
        trails/decals/rain/weather).

Outputs TSVs and disassembly excerpts into `build/runs/r58_frame_census/static/`.
"""
from __future__ import annotations

import bisect
import collections
import hashlib
import pathlib
import re
import struct
import sys
import time
import numpy as np
import pefile
from capstone import Cs, CS_ARCH_X86, CS_MODE_64

REPO = pathlib.Path(__file__).resolve().parents[2]
PC_EXE = REPO / "assets" / "gta6pc.exe"
OUT_STATIC = REPO / "build" / "runs" / "r58_frame_census" / "static"

# Known R54-verified fwTimer 9 domains (stride 0x1C: +0x00 ms, +0x04 seq, +0x08 prev_ms, +0x0c dt_sec, +0x10 dt_ms, +0x14 inv_dt, +0x18 rem)
FWTIMER_DOMAINS = [
    ("main_game", 0x0ABBEF40),
    ("sys_realtime", 0x0A943788),
    ("dom_ab5d010", 0x0AB5D010),
    ("dom_74fa558", 0x074FA558),
    ("dom_a943768", 0x0A943768),
    ("dom_856c6b4", 0x0856C6B4),
    ("dom_a958358", 0x0A958358),
    ("dom_a958380", 0x0A958380),
    ("dom_ab73138", 0x0AB73138),
]

FRAME_COUNTER_TARGETS = [
    (f"seq:{name}", base + 0x04) for name, base in FWTIMER_DOMAINS
] + [
    ("render_frame_abce29c", 0x0ABCE29C),
    ("render_frame_abce2d8", 0x0ABCE2D8),
]

# R54-verified physics/collision/anim chains (recorded separately as ALREADY_VERIFIED_R54)
R54_VERIFIED_FUNCS = {
    0x0390DFC3, 0x00AC6A20, 0x006CB9D0, 0x0444E191, 0x00DE2503, 0x004B07D0,
    0x01C78FA0, 0x00014D50,
}

# Subsystem classification keywords applied to strings referenced inside a function (or its RTTI)
SUBSYSTEM_RULES = [
    ("hair_smh", ("smh_", "strandmesh", "hair_resolve", "hairsim")),
    ("wind", ("windnew", "windfield", "wind_field", "aerowake", "cwind", "windmgr", "windsim")),
    ("particle_vfx", ("gpuparticle", "ptfx", "ptx", "vfx_", "particle", "emitter", "weatherparticle", "firevbuffer", "trailmap", "decal", "tiremark", "tyremark", "puddle", "raindrop", "weathering")),
    ("water_ocean", ("oceanwave", "shallowwater", "riversim", "watersim", "water_tess", "water_interaction", "buoyancy")),
    ("cloth_rope", ("cloth", "verlet", "rope", "ribbon", "ccloth", "envcloth", "charcloth", "physicscloth")),
    ("camera", ("cam", "ccam", "followcam", "thirdperson", "firstperson", "cinematic", "shake", "spring", "autofocus", "dof")),
    ("anim_ik_secmo", ("secmo", "secmotion", "footik", "ik_", "ragdoll", "cranim", "clip", "blend", "move_network", "animevent", "expression", "skinning")),
    ("vehicle", ("vehicle", "cvehicle", "wheel", "suspension", "tyre", "tire", "transmission", "handling", "exhaust", "drift", "skid")),
    ("weapon_combat", ("weapon", "recoil", "reticle", "spread", "ballistic", "projectile", "muzzle", "bullet")),
    ("script_vm", ("scrthread", "scrmgr", "script", "opcode", "wait(", "native_", "rage::scr")),
    ("ai_traffic", ("ped", "population", "traffic", "scenario", "navmesh", "dispatch", "ai_", "task", "pathfind")),
    ("ui_hud_menu", ("scaleform", "hud", "minimap", "menu", "frontend", "pausemenu", "ui_", "subtitle", "blip")),
    ("render_temporal", ("taa", "temporal", "avgluminance", "exposure", "luminance", "motionblur", "bloom", "denois", "gi_", "probe", "scattering", "volumetric", "shadow", "cull")),
    ("streaming_pool_sys", ("stream", "rpf", "directstorage", "pool", "allocator", "gc", "evict", "cache", "fence", "swapchain", "ring", "telemetry", "debug", "assert", "profile")),
]


class PeScanner:
    def __init__(self, path: pathlib.Path) -> None:
        self.path = path
        self.raw = path.read_bytes()
        self.sha256 = hashlib.sha256(self.raw).hexdigest().upper()
        self.pe = pefile.PE(data=self.raw, fast_load=True)
        self.sections: list[tuple[str, int, int, int, int, int]] = []
        for s in self.pe.sections:
            nm = s.Name.rstrip(b"\x00").decode("ascii", "replace")
            self.sections.append((nm, s.VirtualAddress, max(s.Misc_VirtualSize, s.SizeOfRawData), s.PointerToRawData, s.SizeOfRawData, s.Characteristics))
        self.md = Cs(CS_ARCH_X86, CS_MODE_64)
        self.md.detail = False
        # Parse `.pdata` RUNTIME_FUNCTION table for exact function boundaries
        self.func_starts: list[int] = []
        self.func_ends: list[int] = []
        self._load_pdata()
        # Cache `.text` buffer & info
        for nm, va, vsz, roff, rsz, ch in self.sections:
            if nm == ".text":
                self.text_va = va
                self.text_roff = roff
                self.text_rsz = rsz
                self.text_buf = self.raw[roff : roff + rsz]
                break
        # Prebuild numpy int32 disp views for instant batch RIP-relative scanning
        self._disp_views: list[tuple[int, np.ndarray, np.ndarray]] = []
        n = len(self.text_buf)
        for align in range(4):
            end = ((n - align) // 4) * 4 + align
            if end - align >= 4:
                disps = np.frombuffer(self.text_buf[align:end], dtype=np.int32).astype(np.int64)
                pos = np.arange(align, end, 4, dtype=np.int64)
                self._disp_views.append((align, pos, disps))

    def _load_pdata(self) -> None:
        for nm, va, vsz, roff, rsz, ch in self.sections:
            if nm == ".pdata":
                buf = self.raw[roff : roff + rsz]
                entries = []
                for off in range(0, len(buf) - 11, 12):
                    beg, end, _ = struct.unpack_from("<III", buf, off)
                    if beg == 0 and end == 0:
                        break
                    if end > beg:
                        entries.append((beg, end))
                entries.sort()
                self.func_starts = [e[0] for e in entries]
                self.func_ends = [e[1] for e in entries]
                break

    def func_bounds(self, rva: int) -> tuple[int, int]:
        idx = bisect.bisect_right(self.func_starts, rva) - 1
        if idx >= 0 and self.func_starts[idx] <= rva < self.func_ends[idx]:
            return self.func_starts[idx], self.func_ends[idx]
        return rva & ~0xF, (rva & ~0xF) + 0x200

    def rva_to_off(self, rva: int) -> int | None:
        for _, va, _, roff, rsz, _ in self.sections:
            if va <= rva < va + rsz:
                return roff + (rva - va)
        return None

    def section_of(self, rva: int) -> str:
        for nm, va, vsz, _, _, _ in self.sections:
            if va <= rva < va + vsz:
                return nm
        return "?"

    def read_rva(self, rva: int, sz: int) -> bytes | None:
        off = self.rva_to_off(rva)
        if off is None or off + sz > len(self.raw):
            return None
        return self.raw[off : off + sz]

    def read_cstr(self, rva: int, maxlen: int = 96) -> str | None:
        b = self.read_rva(rva, maxlen)
        if not b:
            return None
        z = b.find(b"\x00")
        if z != -1:
            b = b[:z]
        if len(b) < 3:
            return None
        try:
            s = b.decode("ascii")
            if all(32 <= ord(c) < 127 for c in s):
                return s
        except Exception:
            pass
        return None

    def read_f32(self, rva: int) -> float | None:
        b = self.read_rva(rva, 4)
        return struct.unpack("<f", b)[0] if b else None

    def read_u32(self, rva: int) -> int | None:
        b = self.read_rva(rva, 4)
        return struct.unpack("<I", b)[0] if b else None

    def find_rip_xrefs_exact(self, target_set: set[int]) -> dict[int, list[tuple[int, str, str]]]:
        """Fast vectorized RIP-relative xref finder for an arbitrary set of exact RVAs."""
        out: dict[int, list[tuple[int, str, str]]] = {t: [] for t in target_set}
        if not target_set:
            return out
        min_t = min(target_set)
        max_t = max(target_set)
        sorted_targets = np.array(sorted(target_set), dtype=np.int64)
        va = self.text_va
        buf = self.text_buf
        n = len(buf)
        rip_rx = re.compile(r"\[rip ([+-]) (0x[0-9a-fA-F]+|\d+)\]")
        seen_insn: set[tuple[int, int]] = set()

        for _, pos, disps in self._disp_views:
            for tail in (0, 1, 4):
                targets = va + pos + 4 + tail + disps
                mask = (targets >= min_t) & (targets <= max_t)
                idxs = np.nonzero(mask)[0]
                if len(idxs) == 0:
                    continue
                cand_t = targets[idxs]
                # Exact set membership via searchsorted
                ins_pos = np.searchsorted(sorted_targets, cand_t)
                in_bounds = ins_pos < len(sorted_targets)
                valid = np.zeros(len(idxs), dtype=bool)
                valid[in_bounds] = sorted_targets[ins_pos[in_bounds]] == cand_t[in_bounds]
                for h_i in idxs[valid]:
                    t = int(targets[h_i])
                    disp_off = int(pos[h_i])
                    win_start = max(0, disp_off - 11)
                    win_end = min(n, disp_off + 4 + tail + 4)
                    for back in range(disp_off - win_start, 0, -1):
                        start_off = disp_off - back
                        insns = list(self.md.disasm(buf[start_off:win_end], va + start_off, count=1))
                        if not insns:
                            continue
                        ins = insns[0]
                        if ins.address + ins.size == va + disp_off + 4 + tail:
                            m = rip_rx.search(ins.op_str)
                            if m:
                                sgn = 1 if m.group(1) == "+" else -1
                                d = int(m.group(2), 0)
                                if ins.address + ins.size + sgn * d == t:
                                    key = (ins.address, t)
                                    if key not in seen_insn:
                                        seen_insn.add(key)
                                        out[t].append((ins.address, ins.mnemonic, ins.op_str))
                                    break
        for t in out:
            out[t].sort()
        return out

    def find_direct_callers(self, func_set: set[int]) -> dict[int, list[int]]:
        """Find direct `E8 rel32` callers in `.text` for each function in func_set."""
        out: dict[int, list[int]] = {f: [] for f in func_set}
        if not func_set:
            return out
        va = self.text_va
        buf = self.text_buf
        arr = np.frombuffer(buf, dtype=np.uint8)
        e8_pos = np.nonzero(arr[:-4] == 0xE8)[0]
        # Read 4 bytes after each 0xE8
        disps = np.frombuffer(
            b"".join(buf[p + 1 : p + 5] for p in e8_pos) if len(e8_pos) < 1 else buf,
            dtype=np.uint8,
        )
        # Fast vectorized extraction without copying 90MB
        b0 = arr[e8_pos + 1].astype(np.int64)
        b1 = arr[e8_pos + 2].astype(np.int64) << 8
        b2 = arr[e8_pos + 3].astype(np.int64) << 16
        b3 = arr[e8_pos + 4].astype(np.int64) << 24
        rel = b0 | b1 | b2 | b3
        rel = np.where(rel >= 0x80000000, rel - 0x100000000, rel)
        targets = va + e8_pos + 5 + rel
        sorted_f = np.array(sorted(func_set), dtype=np.int64)
        ins_pos = np.searchsorted(sorted_f, targets)
        in_b = ins_pos < len(sorted_f)
        valid = np.zeros(len(e8_pos), dtype=bool)
        valid[in_b] = sorted_f[ins_pos[in_b]] == targets[in_b]
        for idx in np.nonzero(valid)[0]:
            call_rva = int(va + e8_pos[idx])
            tgt = int(targets[idx])
            cf_beg, _ = self.func_bounds(call_rva)
            out[tgt].append(cf_beg)
        for f in out:
            out[f] = sorted(set(out[f]))
        return out

    def inspect_function_context(self, f_beg: int, f_end: int, focus_rva: int) -> dict[str, object]:
        """Disassemble function (bounded to <=4KB around focus for huge functions) and collect
        referenced strings, float constants, and instruction patterns near focus_rva."""
        span_beg = f_beg
        span_end = min(f_end, f_beg + 8192)
        if focus_rva >= span_end:
            span_beg = max(f_beg, focus_rva - 2048)
            span_end = min(f_end, focus_rva + 2048)
        data = self.read_rva(span_beg, span_end - span_beg)
        if not data:
            return {"strings": [], "fconsts": [], "window_insns": [], "tags": set()}
        rip_rx = re.compile(r"\[rip ([+-]) (0x[0-9a-fA-F]+|\d+)\]")
        insns = list(self.md.disasm(data, span_beg))
        strings: list[str] = []
        fconsts: list[tuple[int, float]] = []
        focus_idx = -1
        for i, ins in enumerate(insns):
            if ins.address == focus_rva:
                focus_idx = i
            m = rip_rx.search(ins.op_str)
            if m:
                sgn = 1 if m.group(1) == "+" else -1
                d = int(m.group(2), 0)
                t = ins.address + ins.size + sgn * d
                sec = self.section_of(t)
                if sec == ".rdata":
                    cs = self.read_cstr(t)
                    if cs:
                        strings.append(cs)
                    else:
                        fv = self.read_f32(t)
                        if fv is not None and any(abs(fv - c) < max(1e-5, abs(c) * 1e-4) for c in (1/30, -1/30, 30.0, 1/60, 60.0, 120.0, 1/120, 15.0, 1/15, 900.0, -9.8, -9.81, -9.9)):
                            fconsts.append((t, fv))
        win_insns = []
        tags: set[str] = set()
        if focus_idx >= 0:
            lo = max(0, focus_idx - 3)
            hi = min(len(insns), focus_idx + 18)
            focus_ins = insns[focus_idx]
            # Extract destination register of the focus load
            dst_reg = focus_ins.op_str.split(",")[0].strip() if "," in focus_ins.op_str else ""
            for j in range(lo, hi):
                ins = insns[j]
                win_insns.append(f"0x{ins.address:08x}: {ins.mnemonic} {ins.op_str}")
                if j > focus_idx:
                    mn = ins.mnemonic
                    op = ins.op_str
                    # Cadence / mod-N checks
                    if mn in ("and", "test") and re.search(r",\s*(?:0x)?(?:1|3|7|f|1f|3f|7f|ff|2|4|8|10|15|31|63)\b", op, re.I):
                        tags.add(f"MOD_MASK:{mn} {op}")
                    if mn in ("div", "idiv"):
                        tags.add("INT_DIV")
                    if mn == "cmp" and re.search(r",\s*(?:0x)?[0-9a-f]+\b", op, re.I):
                        tags.add(f"CMP:{op}")
                    if mn in ("sub", "add") and dst_reg and (dst_reg in op or dst_reg[1:] in op):
                        tags.add(f"ARITH:{mn}")
                    # Float dt usage
                    if dst_reg and (dst_reg in op):
                        if any(k in mn for k in ("mulss", "mulsd", "mulps", "fmadd", "fmsub")):
                            tags.add("DT_MUL")
                        elif any(k in mn for k in ("divss", "divsd", "divps", "rcpss")):
                            tags.add("DT_DIV")
                        elif any(k in mn for k in ("comiss", "ucomiss", "maxss", "minss")):
                            tags.add("DT_CMP_CLAMP")
                        elif any(k in mn for k in ("subss", "addss")):
                            tags.add("DT_ADD_SUB")
                        elif mn in ("movss", "vmovss") and op.startswith("[") or ("ptr [" in op.split(",")[0]):
                            tags.add("DT_STORE")
        return {
            "strings": sorted(set(strings))[:12],
            "fconsts": fconsts[:8],
            "window_insns": win_insns,
            "tags": tags,
        }


def guess_subsystem(strings: list[str]) -> str:
    joined = " ".join(strings).lower()
    if not joined:
        return "unknown_no_str"
    hits = []
    for sub, kws in SUBSYSTEM_RULES:
        if any(k in joined for k in kws):
            hits.append(sub)
    return "+".join(hits[:3]) if hits else "other_str"


def main() -> int:
    t0 = time.time()
    OUT_STATIC.mkdir(parents=True, exist_ok=True)
    print(f"[R58 LINE3] Loading {PC_EXE} ...")
    pe = PeScanner(PC_EXE)
    print(f"  EXE SHA-256={pe.sha256} | .pdata functions={len(pe.func_starts)} | .text={pe.text_rsz/1e6:.2f} MB")

    # ------------------------------------------------------------------
    # 3.1 Frame counters across all 9 fwTimer seq fields + render mirrors
    # ------------------------------------------------------------------
    fc_targets = {rva for _, rva in FRAME_COUNTER_TARGETS}
    fc_names = {rva: nm for nm, rva in FRAME_COUNTER_TARGETS}
    print(f"[R58 LINE3.1] Scanning RIP-relative xrefs to {len(fc_targets)} frame-counter globals...")
    fc_xrefs = pe.find_rip_xrefs_exact(fc_targets)

    fc_rows = []
    fc_funcs: set[int] = set()
    for nm, rva in FRAME_COUNTER_TARGETS:
        for ins_rva, mn, op in fc_xrefs[rva]:
            fb, fe = pe.func_bounds(ins_rva)
            fc_funcs.add(fb)
            ctx = pe.inspect_function_context(fb, fe, ins_rva)
            sub = guess_subsystem(ctx["strings"])
            mod_tags = sorted(t for t in ctx["tags"] if t.startswith(("MOD_MASK", "INT_DIV", "CMP:", "ARITH:")))
            is_write = op.split(",")[0].strip().startswith(("dword ptr [rip", "qword ptr [rip", "[rip")) or mn in ("inc", "dec", "xadd", "lock")
            fc_rows.append(
                (
                    nm,
                    f"0x{rva:08x}",
                    f"0x{ins_rva:08x}",
                    f"0x{fb:08x}",
                    fe - fb,
                    "W" if is_write else "R",
                    f"{mn} {op}",
                    sub,
                    "|".join(mod_tags[:4]),
                    "|".join(ctx["strings"][:4]),
                    " ; ".join(ctx["window_insns"][3:10]),
                )
            )

    with (OUT_STATIC / "exe_frame_counters.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("counter_name\ttarget_rva\tinsn_rva\tfunc_rva\tfunc_sz\trw\tinsn\tsubsystem_guess\tgate_tags\tstrings\tpost_insns\n")
        for row in fc_rows:
            f.write("\t".join(str(x).replace("\t", " ") for x in row) + "\n")
    print(f"  3.1 total frame-counter xrefs={len(fc_rows)} across {len(fc_funcs)} unique functions -> exe_frame_counters.tsv")

    # ------------------------------------------------------------------
    # 3.2 dt_game (0x0abbef4c) + inv_dt (0x0abbef54) + dt_ms (0x0abbef50)
    # ------------------------------------------------------------------
    dt_targets = {0x0ABBEF4C: "dt_game", 0x0ABBEF54: "inv_dt_game", 0x0ABBEF50: "dt_ms_game"}
    print(f"[R58 LINE3.2] Scanning RIP-relative xrefs to dt_game / inv_dt / dt_ms ...")
    dt_xrefs = pe.find_rip_xrefs_exact(set(dt_targets.keys()))

    dt_func_map: dict[int, list[tuple[str, int, str, str]]] = collections.defaultdict(list)
    for rva, nm in dt_targets.items():
        for ins_rva, mn, op in dt_xrefs[rva]:
            fb, _ = pe.func_bounds(ins_rva)
            dt_func_map[fb].append((nm, ins_rva, mn, op))

    dt_rows = []
    dt_sub_counts = collections.Counter()
    dt_usage_counts = collections.Counter()
    dt_30hz_const_funcs = []

    for fb in sorted(dt_func_map.keys()):
        _, fe = pe.func_bounds(fb)
        refs = dt_func_map[fb]
        r54_done = int(fb in R54_VERIFIED_FUNCS)
        all_strs: set[str] = set()
        all_tags: set[str] = set()
        all_fc: list[str] = []
        for nm, ins_rva, mn, op in refs:
            ctx = pe.inspect_function_context(fb, fe, ins_rva)
            all_strs.update(ctx["strings"])
            all_tags.update(t for t in ctx["tags"] if t.startswith("DT_"))
            for crva, cv in ctx["fconsts"]:
                all_fc.append(f"0x{crva:08x}={cv:.6g}")
        sub = guess_subsystem(sorted(all_strs))
        dt_sub_counts[sub] += 1
        usage = "|".join(sorted(all_tags)) if all_tags else "NO_LOCAL_MUL_CHECK"
        dt_usage_counts[usage] += 1
        fc_str = "|".join(sorted(set(all_fc))[:6])
        if fc_str:
            dt_30hz_const_funcs.append((fb, sub, usage, fc_str, sorted(all_strs)[:4]))
        dt_rows.append(
            (
                f"0x{fb:08x}",
                fe - fb,
                r54_done,
                len(refs),
                ",".join(sorted(set(x[0] for x in refs))),
                sub,
                usage,
                fc_str,
                "|".join(sorted(all_strs)[:5]),
            )
        )

    with (OUT_STATIC / "exe_dt_game_readers.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("func_rva\tfunc_sz\tr54_verified\tn_refs\tfields\tsubsystem_guess\tdt_usage\tnearby_30hz_fconsts\tstrings\n")
        for row in dt_rows:
            f.write("\t".join(str(x).replace("\t", " ") for x in row) + "\n")
    print(f"  3.2 total dt_game/inv_dt/dt_ms functions={len(dt_rows)} (with 30Hz/60Hz nearby fconsts={len(dt_30hz_const_funcs)}) -> exe_dt_game_readers.tsv")

    # ------------------------------------------------------------------
    # 3.3 Target subsystem string anchors + .rdata 1/30 & 30.0 float constants
    # ------------------------------------------------------------------
    print("[R58 LINE3.3] Scanning .rdata for subsystem strings & 1/30 (0x3d088889) / 30.0 (0x41f00000) constants...")
    rdata_info = next(s for s in pe.sections if s[0] == ".rdata")
    _, rd_va, _, rd_roff, rd_rsz, _ = rdata_info
    rd_buf = pe.raw[rd_roff : rd_roff + rd_rsz]

    # Key subsystem string patterns for Line 3/4 CPU audit
    str_patterns = [
        b"WindNew",
        b"GpuParticle",
        b"weatherParticle",
        b"OceanWaveSim",
        b"ShallowWaterSim",
        b"RiverSimPacket",
        b"WaterSimMgr",
        b"clothcompute",
        b"trailmapCompute",
        b"avgLuminanceCompute",
        b"Autofocus",
        b"TAA2",
        b"firevbuffer",
        b"puddleDetectCS",
        b"vfx_proj_decal",
        b"CCloth",
        b"clothController",
        b"verlet",
        b"crAnim",
        b"scrThread",
        b"WAIT",
        b"camFollow",
        b"camThirdPerson",
        b"camShake",
        b"FootIK",
        b"SecMotion",
        b"CWheel",
        b"Suspension",
        b"CWeapon",
        b"Recoil",
        b"ptxEffectInst",
        b"ptxEmitterInst",
        b"ptfxManager",
        b"CWeather",
        b"decalManager",
        b"tireMark",
        b"skidMark",
    ]
    str_rvas: dict[int, str] = {}
    for pat in str_patterns:
        start = 0
        found_for_pat = 0
        while found_for_pat < 25:
            idx = rd_buf.find(pat, start)
            if idx == -1:
                break
            # Walk back to C-string start (max 48 bytes)
            s0 = idx
            while s0 > 0 and (idx - s0) < 48 and 32 <= rd_buf[s0 - 1] < 127:
                s0 -= 1
            s1 = idx + len(pat)
            while s1 < len(rd_buf) and (s1 - s0) < 96 and 32 <= rd_buf[s1] < 127:
                s1 += 1
            if s1 < len(rd_buf) and rd_buf[s1] == 0:
                s_txt = rd_buf[s0:s1].decode("ascii", "replace")
                rva = rd_va + s0
                if rva not in str_rvas:
                    str_rvas[rva] = s_txt
                    found_for_pat += 1
            start = idx + len(pat)

    # Also locate exact 0x3d088889 (1/30f), 0x3c888889 (1/60f), 0x41f00000 (30.0f) in 4-byte aligned .rdata
    rd_u32 = np.frombuffer(rd_buf[: (len(rd_buf) // 4) * 4], dtype=np.uint32)
    f30_rvas: dict[int, str] = {}
    for val, lbl in [(0x3D088889, "f32_1_over_30"), (0x3D088888, "f32_1_over_30_m1"), (0x41F00000, "f32_30.0"), (0x3C888889, "f32_1_over_60"), (0x42700000, "f32_60.0")]:
        hits = np.nonzero(rd_u32 == val)[0]
        for h in hits[:120]:
            f30_rvas[rd_va + int(h) * 4] = lbl

    str_xrefs = pe.find_rip_xrefs_exact(set(str_rvas.keys()))
    f30_xrefs = pe.find_rip_xrefs_exact(set(f30_rvas.keys()))

    anchor_rows = []
    for rva, stxt in sorted(str_rvas.items()):
        refs = str_xrefs.get(rva, [])
        if not refs:
            continue
        funcs = sorted(set(pe.func_bounds(ir)[0] for ir, _, _ in refs))
        for fb in funcs[:10]:
            _, fe = pe.func_bounds(fb)
            uses_dt = int(fb in dt_func_map)
            uses_fc = int(fb in fc_funcs)
            anchor_rows.append((stxt, f"0x{rva:08x}", f"0x{fb:08x}", fe - fb, uses_dt, uses_fc, len(refs)))

    with (OUT_STATIC / "exe_subsystem_anchors.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("string\tstr_rva\tfunc_rva\tfunc_sz\treads_dt_game\treads_frame_seq\tn_str_refs\n")
        for row in anchor_rows:
            f.write("\t".join(str(x).replace("\t", " ") for x in row) + "\n")

    f30_rows = []
    f30_func_map: dict[int, list[tuple[str, int, str, str]]] = collections.defaultdict(list)
    for rva, lbl in f30_rvas.items():
        for ir, mn, op in f30_xrefs.get(rva, []):
            fb, _ = pe.func_bounds(ir)
            f30_func_map[fb].append((lbl, ir, mn, op))

    for fb in sorted(f30_func_map.keys()):
        _, fe = pe.func_bounds(fb)
        refs = f30_func_map[fb]
        lbls = sorted(set(x[0] for x in refs))
        ctx = pe.inspect_function_context(fb, fe, refs[0][1])
        sub = guess_subsystem(ctx["strings"])
        f30_rows.append(
            (
                f"0x{fb:08x}",
                fe - fb,
                int(fb in dt_func_map),
                int(fb in fc_funcs),
                ",".join(lbls),
                sub,
                f"{refs[0][2]} {refs[0][3]}",
                "|".join(ctx["strings"][:5]),
            )
        )

    with (OUT_STATIC / "exe_30hz_fconst_xrefs.tsv").open("w", encoding="utf-8", newline="\n") as f:
        f.write("func_rva\tfunc_sz\treads_dt_game\treads_frame_seq\tconst_labels\tsubsystem_guess\tsample_insn\tstrings\n")
        for row in f30_rows:
            f.write("\t".join(str(x).replace("\t", " ") for x in row) + "\n")

    # Summary
    sum_lines = [
        "=== R58 LINE 3/4 EXE STATIC CENSUS SUMMARY ===",
        f"elapsed_sec={time.time()-t0:.1f}",
        f"exe={PC_EXE} sha256={pe.sha256} pdata_funcs={len(pe.func_starts)}",
        f"3.1 frame_counter xrefs={len(fc_rows)} unique_funcs={len(fc_funcs)}",
        f"3.2 dt_game/inv_dt/dt_ms functions={len(dt_rows)} (with 30Hz/60Hz nearby fconsts={len(dt_30hz_const_funcs)})",
        f"3.3 subsystem string anchors={len(anchor_rows)} | 30Hz/60Hz .rdata fconst functions={len(f30_rows)}",
        "\n--- 3.1 Frame counter xrefs by counter ---",
    ]
    for nm, rva in FRAME_COUNTER_TARGETS:
        c = len(fc_xrefs[rva])
        mod_c = sum(1 for r in fc_rows if r[0] == nm and r[8])
        sum_lines.append(f"  {nm:24s} (0x{rva:08x}): total={c:4d}, with_mod/cmp/arith_tags={mod_c:4d}")
    sum_lines.append("\n--- 3.1 Frame counter functions by subsystem_guess ---")
    sub_fc = collections.Counter(r[7] for r in fc_rows)
    for k, v in sub_fc.most_common(30):
        sum_lines.append(f"  {v:4d}  {k}")
    sum_lines.append("\n--- 3.2 dt_game functions by subsystem_guess ---")
    for k, v in dt_sub_counts.most_common(30):
        sum_lines.append(f"  {v:4d}  {k}")
    sum_lines.append("\n--- 3.2 dt_game functions by local dt_usage ---")
    for k, v in dt_usage_counts.most_common(20):
        sum_lines.append(f"  {v:4d}  {k}")
    sum_lines.append("\n--- 3.2 dt_game functions ALSO referencing 30Hz/60Hz fconsts (top 40) ---")
    for fb, sub, usage, fcs, strs in dt_30hz_const_funcs[:40]:
        sum_lines.append(f"  0x{fb:08x} [{sub:24s}] usage={usage:24s} consts={fcs} strs={strs}")

    (OUT_STATIC / "exe_census_summary.txt").write_text("\n".join(sum_lines) + "\n", encoding="utf-8")
    print("\n".join(sum_lines[:75]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
