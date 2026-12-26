"""Deterministic offline extractor for GTA VI (v1.0.2.1) ParCodeGen reflection metadata.

Reads the original Xbox Series executable strictly in read-only mode (`rb`),
locates all ParCodeGen structure builders (`0x00c884b0`, `0x01737990`) and
enum registrations (`0x006d14d0`), decodes structure layouts, inheritance chains
(`0x004284e0`), runtime-patched nested structure pointers, and embedded obfuscated
string names (`0x01a41050`), and emits a canonical deterministic JSON catalog.

Usage:
    python -m tools.creator.extract_reflection \
        --exe <xbox-orig-dir>/game_scarlett_master.exe \
        --out build/runs/r_creator_p0/reflection_catalog.json
"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import struct
import time
from collections import Counter
from pathlib import Path
from typing import Any, Dict, List, Optional, Set, Tuple

import numpy as np
import pefile
from capstone import CS_ARCH_X86, CS_MODE_64, Cs

from .par_types import (
    CLASS_KIND_NAMES,
    PAR_MEMBER_TYPES,
    compute_member_size_align,
    deobf_string,
    joaat_cs,
    subtype_name,
)

# Verified RVAs in game_scarlett_master.exe (SHA-256 e95020b2...)
RVA_BUILD_STRUCT_1 = 0x00C884B0
RVA_BUILD_STRUCT_2 = 0x01737990
RVA_SET_FACTORIES = 0x003AA8F0
RVA_SET_BASE_CLASS = 0x004284E0
RVA_REGISTER_ENUM = 0x006D14D0
RVA_TYPE_TABLE = 0x066DE9D0
TYPE_TABLE_COUNT = 41

GPRS = frozenset({
    "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rbp",
    "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15",
})


class PeImage:
    """Read-only PE32+ image helper with raw-section vs BSS distinction."""

    def __init__(self, exe_path: Path):
        self.path = exe_path
        self.data = exe_path.read_bytes()
        self.sha256 = hashlib.sha256(self.data).hexdigest()
        pe = pefile.PE(data=self.data, fast_load=True)
        self.image_base = pe.OPTIONAL_HEADER.ImageBase
        self.sections: List[Tuple[str, int, int, int, int]] = [
            (
                s.Name.rstrip(b"\0").decode("ascii", errors="replace"),
                s.VirtualAddress,
                s.Misc_VirtualSize,
                s.PointerToRawData,
                s.SizeOfRawData,
            )
            for s in pe.sections
        ]
        self.text_sec = next(s for s in self.sections if s[0] == ".text")
        self.pdata_sec = next(s for s in self.sections if s[0] == ".pdata")
        self.pdata_ranges = self._load_pdata()
        self.pdata_begins = np.array([b for b, _ in self.pdata_ranges], dtype=np.uint64)

    def _load_pdata(self) -> List[Tuple[int, int]]:
        _, _, vsz, rptr, _ = self.pdata_sec
        out: List[Tuple[int, int]] = []
        for i in range(vsz // 12):
            b, e, _ = struct.unpack_from("<III", self.data, rptr + i * 12)
            if b == 0 and e == 0:
                break
            out.append((b, e))
        out.sort()
        return out

    def rva_to_file(self, rva: int) -> Optional[int]:
        for _, va, _, rptr, rsz in self.sections:
            if va <= rva < va + rsz:
                return rptr + (rva - va)
        return None

    def is_bss(self, rva: int) -> bool:
        for _, va, vsz, _, rsz in self.sections:
            if va + rsz <= rva < va + vsz:
                return True
        return False

    def va_to_rva(self, va: int) -> Optional[int]:
        if va < self.image_base:
            return None
        rva = va - self.image_base
        if self.rva_to_file(rva) is not None or self.is_bss(rva):
            return rva
        return None

    def find_pdata_func(self, rva: int) -> Optional[Tuple[int, int]]:
        idx = int(np.searchsorted(self.pdata_begins, rva, side="right")) - 1
        if 0 <= idx < len(self.pdata_ranges):
            b, e = self.pdata_ranges[idx]
            if b <= rva < e:
                return (b, e)
        return None

    def follow_jmp_thunks(self, rva: int, max_hops: int = 8) -> int:
        for _ in range(max_hops):
            off = self.rva_to_file(rva)
            if off is None:
                return rva
            if self.data[off] == 0xE9:
                disp = struct.unpack_from("<i", self.data, off + 1)[0]
                rva = rva + 5 + disp
            else:
                break
        return rva

    def verify_type_table(self) -> None:
        """Cross-check our hardcoded 41-entry PAR_MEMBER_TYPES against EXE 0x066de9d0."""
        off = self.rva_to_file(RVA_TYPE_TABLE)
        assert off is not None, "Type table RVA not mapped"
        for tid in range(TYPE_TABLE_COUNT):
            b0, b1, b2 = self.data[off + tid * 3 : off + tid * 3 + 3]
            spec = PAR_MEMBER_TYPES[tid]
            assert (b0, b1, b2) == (spec.fixed_size, spec.fixed_align, spec.class_kind), (
                f"Type table mismatch at {tid}: EXE={(b0, b1, b2)} vs spec={spec}"
            )


def _scan_direct_branches(img: PeImage, targets: Set[int]) -> Dict[int, List[int]]:
    _, t_va, _, t_rptr, t_rsz = img.text_sec
    tb = img.data[t_rptr : t_rptr + t_rsz]
    u8 = np.frombuffer(tb, dtype=np.uint8)
    e8 = np.nonzero((u8[:-5] == 0xE8) | (u8[:-5] == 0xE9))[0]
    disp = (
        u8[e8 + 1].astype(np.int32)
        | (u8[e8 + 2].astype(np.int32) << 8)
        | (u8[e8 + 3].astype(np.int32) << 16)
        | (u8[e8 + 4].astype(np.int32) << 24)
    ).astype(np.int64)
    tgts = t_va + e8 + 5 + disp
    res: Dict[int, List[int]] = {}
    for t in targets:
        hits = e8[tgts == t]
        res[t] = [int(t_va + h) for h in hits]
    return res


def _parse_rip_mem(op_str: str, ins_addr: int, ins_size: int) -> Optional[int]:
    if "[rip +" in op_str:
        val = int(op_str.split("[rip +", 1)[1].split("]", 1)[0].strip(), 16)
        return ins_addr + ins_size + val
    if "[rip -" in op_str:
        val = int(op_str.split("[rip -", 1)[1].split("]", 1)[0].strip(), 16)
        return ins_addr + ins_size - val
    return None


def _find_lea_rcx_backwards(img: PeImage, call_rva: int, lo_rva: int) -> Optional[int]:
    co = img.rva_to_file(call_rva)
    lo_o = img.rva_to_file(lo_rva)
    if co is None or lo_o is None:
        return None
    pos = co - 7
    while pos >= lo_o:
        if img.data[pos : pos + 3] == b"\x48\x8d\x0d":
            disp = struct.unpack_from("<i", img.data, pos + 3)[0]
            rva = (call_rva - (co - pos)) + 7 + disp
            if img.rva_to_file(rva) is not None:
                return rva
        pos -= 1
    return None


def _build_exe_string_hash_map(img: PeImage) -> Dict[int, str]:
    """Scan ASCII identifier-like strings in EXE .rdata/.data to measure exact hash matches.

    Note: Kept strictly separate from native embedded ParCodeGen names! Only exact
    case-sensitive `joaat_cs` matches on clean identifier strings are recorded, and
    collisions are excluded (marked ambiguous rather than guessed).
    """
    ident_re = re.compile(rb"[A-Za-z_][A-Za-z0-9_:.]{1,127}")
    hash_to_strs: Dict[int, Set[str]] = {}
    for sname, _, _, rptr, rsz in img.sections:
        if sname not in (".rdata", ".data"):
            continue
        blob = img.data[rptr : rptr + rsz]
        # Extract NUL-terminated ASCII strings only (avoid random mid-binary byte slices)
        for m in re.finditer(rb"(?:^|\x00)([A-Za-z_][A-Za-z0-9_]{1,95})\x00", blob):
            s = m.group(1).decode("ascii")
            h = joaat_cs(s)
            hash_to_strs.setdefault(h, set()).add(s)
            # Also handle rage::ClassName -> rage__ClassName / ClassName
        for m in re.finditer(rb"(?:^|\x00)([A-Za-z_][A-Za-z0-9_]*::[A-Za-z0-9_:]{1,95})\x00", blob):
            s = m.group(1).decode("ascii")
            for cand in (s, s.replace("::", "__"), s.split("::")[-1]):
                h = joaat_cs(cand)
                hash_to_strs.setdefault(h, set()).add(cand)
    # Keep only unambiguous single-candidate matches
    return {h: next(iter(ss)) for h, ss in hash_to_strs.items() if len(ss) == 1}


def _decode_struct_flags(packed_meta: int, dir_flags: int) -> Dict[str, Any]:
    """Decode parStructure packed_meta (EXE 0x00c884dd & 0x00c887a7..0x00c8886b)."""
    version_major = packed_meta & 0x7F
    align_pow2 = (packed_meta >> 7) & 0x7
    alignment = 1 << align_pow2
    bit10 = (packed_meta >> 10) & 1
    bit11 = (packed_meta >> 11) & 1
    bit13 = (packed_meta >> 13) & 1
    bit14 = (packed_meta >> 14) & 1
    bit15 = (packed_meta >> 15) & 1
    rt_flags = (
        bit10
        | ((dir_flags & 1) << 1)
        | (bit11 << 2)
        | (0x20 if bit14 else 0)
        | (0x80 if bit13 else 0)
        | (0x100 if bit14 else 0)
        | (0x200 if bit15 else 0)
    )
    return {
        "version_major": version_major,
        "version_minor": 0,
        "alignment": alignment,
        "packed_meta": packed_meta,
        "runtime_flags": rt_flags,
        "dir_flags": dir_flags,
        "has_embedded_names": bool(dir_flags & 4),
        "has_extra_attr_ptr": bool(dir_flags & 2),
    }


def _parse_member_desc(
    img: PeImage,
    mrva: int,
    patches: Dict[int, int],
    fn_to_hash: Dict[int, int],
    enum_rva_to_hash: Dict[int, int],
    extra_enum_rvas: Set[int],
    unresolved_reasons: Counter,
    name: Optional[str] = None,
    offset: Optional[int] = None,
    depth: int = 0,
) -> Dict[str, Any]:
    mo = img.rva_to_file(mrva)
    if mo is None:
        unresolved_reasons["member_rva_unmapped"] += 1
        return {"rva": f"0x{mrva:08x}", "error": "unmapped"}

    mhash = struct.unpack_from("<I", img.data, mo + 0x18)[0]
    mtype = img.data[mo + 0x1C]
    msub = img.data[mo + 0x1D]
    flags1 = struct.unpack_from("<H", img.data, mo + 0x1E)[0]
    flags2 = struct.unpack_from("<H", img.data, mo + 0x20)[0]

    spec = PAR_MEMBER_TYPES.get(mtype)
    if spec is None:
        unresolved_reasons[f"unknown_member_type_{mtype}"] += 1

    rec: Dict[str, Any] = {
        "rva": f"0x{mrva:08x}",
        "hash": f"0x{mhash:08x}",
        "hash_u32": mhash,
        "name": name,
        "type_id": mtype,
        "type_name": spec.name if spec else f"UNKNOWN_{mtype}",
        "class_kind": CLASS_KIND_NAMES.get(spec.class_kind, "unknown") if spec else "unknown",
        "subtype": msub,
        "subtype_name": subtype_name(mtype, msub),
        "flags1": flags1,
        "flags2": flags2,
    }
    if offset is not None:
        rec["offset"] = offset

    if mtype == 11:  # STRING
        if msub in (0, 4):
            rec["fixed_len"] = struct.unpack_from("<I", img.data, mo + 0x24)[0]
    elif mtype == 12:  # STRUCT
        static_va = struct.unpack_from("<Q", img.data, mo + 0x24)[0]
        patched_fn = patches.get(mrva + 0x24)
        if patched_fn is not None:
            th = fn_to_hash.get(patched_fn)
            if th is not None:
                rec["struct_ref_hash"] = f"0x{th:08x}"
                rec["struct_ref_u32"] = th
            else:
                unresolved_reasons["struct_patch_fn_not_found"] += 1
                rec["struct_ref_unresolved_fn"] = f"0x{patched_fn:08x}"
        elif static_va != 0:
            unresolved_reasons["struct_static_va_unexpected"] += 1
            rec["struct_ref_static_va"] = f"0x{static_va:x}"
        else:
            # Polymorphic / untyped pointer (expected for subtype 5 / 1)
            rec["struct_ref_hash"] = None
            if msub == 0:
                unresolved_reasons["embedded_struct_null_ref"] += 1
    elif mtype == 13:  # ARRAY
        stride = struct.unpack_from("<Q", img.data, mo + 0x24)[0]
        fixed_cnt = struct.unpack_from("<I", img.data, mo + 0x2C)[0]
        elem_va = struct.unpack_from("<Q", img.data, mo + 0x30)[0]
        rec["stride"] = stride
        rec["fixed_count"] = fixed_cnt
        elem_rva = img.va_to_rva(elem_va) if elem_va else None
        if elem_rva is not None and depth < 8:
            rec["element"] = _parse_member_desc(
                img, elem_rva, patches, fn_to_hash, enum_rva_to_hash,
                extra_enum_rvas, unresolved_reasons, depth=depth + 1
            )
        else:
            unresolved_reasons["array_missing_element"] += 1
    elif mtype == 14:  # ENUM
        eva = struct.unpack_from("<Q", img.data, mo + 0x2C)[0]
        erva = img.va_to_rva(eva) if eva else None
        if erva is not None:
            if erva not in enum_rva_to_hash:
                extra_enum_rvas.add(erva)
                eo = img.rva_to_file(erva)
                eh = struct.unpack_from("<I", img.data, eo + 0x18)[0] if eo is not None else 0
            else:
                eh = enum_rva_to_hash[erva]
            rec["enum_ref_hash"] = f"0x{eh:08x}"
            rec["enum_ref_u32"] = eh
        else:
            rec["enum_ref_hash"] = None
            unresolved_reasons["enum_member_null_ref"] += 1
    elif mtype == 15:  # BITSET
        eva = struct.unpack_from("<Q", img.data, mo + 0x2C)[0]
        nbits = struct.unpack_from("<H", img.data, mo + 0x34)[0]
        rec["num_bits"] = nbits
        erva = img.va_to_rva(eva) if eva else None
        if erva is not None:
            if erva not in enum_rva_to_hash:
                extra_enum_rvas.add(erva)
                eo = img.rva_to_file(erva)
                eh = struct.unpack_from("<I", img.data, eo + 0x18)[0] if eo is not None else 0
            else:
                eh = enum_rva_to_hash[erva]
            rec["enum_ref_hash"] = f"0x{eh:08x}"
            rec["enum_ref_u32"] = eh
        else:
            rec["enum_ref_hash"] = None
    elif mtype == 16:  # MAP
        kva = struct.unpack_from("<Q", img.data, mo + 0x34)[0]
        vva = struct.unpack_from("<Q", img.data, mo + 0x3C)[0]
        krva = img.va_to_rva(kva) if kva else None
        vrva = img.va_to_rva(vva) if vva else None
        if krva is not None and depth < 8:
            rec["key"] = _parse_member_desc(
                img, krva, patches, fn_to_hash, enum_rva_to_hash,
                extra_enum_rvas, unresolved_reasons, depth=depth + 1
            )
        else:
            unresolved_reasons["map_missing_key"] += 1
        if vrva is not None and depth < 8:
            rec["value"] = _parse_member_desc(
                img, vrva, patches, fn_to_hash, enum_rva_to_hash,
                extra_enum_rvas, unresolved_reasons, depth=depth + 1
            )
        else:
            unresolved_reasons["map_missing_value"] += 1
    elif mtype == 38:  # SET
        eva = struct.unpack_from("<Q", img.data, mo + 0x34)[0]
        erva = img.va_to_rva(eva) if eva else None
        if erva is not None and depth < 8:
            rec["element"] = _parse_member_desc(
                img, erva, patches, fn_to_hash, enum_rva_to_hash,
                extra_enum_rvas, unresolved_reasons, depth=depth + 1
            )
        else:
            unresolved_reasons["set_missing_element"] += 1

    return rec


def _parse_enum_data(img: PeImage, erva: int, registered: bool, exe_str_map: Dict[int, str]) -> Dict[str, Any]:
    eo = img.rva_to_file(erva)
    assert eo is not None, f"Enum RVA 0x{erva:08x} unmapped"
    vals_va, names_va, _unk10, ehash, ecount, eflags = struct.unpack_from("<QQQIHH", img.data, eo)
    vo = img.rva_to_file(vals_va - img.image_base) if vals_va else None
    no = img.rva_to_file(names_va - img.image_base) if names_va else None
    values = []
    embedded_names_count = 0
    for i in range(ecount):
        vh, vv = struct.unpack_from("<Iq", img.data, vo + i * 12)
        vname = None
        vname_src = None
        if no is not None:
            sp_va = struct.unpack_from("<Q", img.data, no + i * 8)[0]
            if sp_va:
                sp_off = img.rva_to_file(sp_va - img.image_base)
                if sp_off is not None:
                    vname = deobf_string(img.data, sp_off)
                    if vname is not None:
                        vname_src = "exe_embedded"
                        embedded_names_count += 1
        if vname is None and vh in exe_str_map:
            vname = exe_str_map[vh]
            vname_src = "exe_string_hash"
        values.append({
            "hash": f"0x{vh:08x}",
            "hash_u32": vh,
            "value": vv,
            "name": vname,
            "name_source": vname_src,
        })
    ename = exe_str_map.get(ehash)
    return {
        "hash": f"0x{ehash:08x}",
        "hash_u32": ehash,
        "rva": f"0x{erva:08x}",
        "name": ename,
        "name_source": "exe_string_hash" if ename else None,
        "flags": eflags,
        "registered_via_thunk": registered,
        "has_embedded_names": names_va != 0,
        "embedded_value_names_count": embedded_names_count,
        "value_count": ecount,
        "values": values,
    }


def extract_catalog(exe_path: Path, include_exe_string_matches: bool = True) -> Dict[str, Any]:
    """Extract the complete ParCodeGen reflection catalog from the original EXE."""
    t0 = time.perf_counter()
    img = PeImage(exe_path)
    img.verify_type_table()

    exe_str_map = _build_exe_string_hash_map(img) if include_exe_string_matches else {}

    branches = _scan_direct_branches(
        img, {RVA_BUILD_STRUCT_1, RVA_BUILD_STRUCT_2, RVA_REGISTER_ENUM}
    )
    struct_calls = (
        [(rva, 1) for rva in branches[RVA_BUILD_STRUCT_1]]
        + [(rva, 2) for rva in branches[RVA_BUILD_STRUCT_2]]
    )
    enum_calls = branches[RVA_REGISTER_ENUM]

    md = Cs(CS_ARCH_X86, CS_MODE_64)

    # Pass 1: locate every registered parEnumData
    enum_rvas: Set[int] = set()
    enum_call_failures = 0
    for crva in enum_calls:
        co = img.rva_to_file(crva)
        if co is not None and img.data[co - 7 : co - 4] == b"\x48\x8d\x0d":
            disp = struct.unpack_from("<i", img.data, co - 4)[0]
            erva = crva + disp
            if img.rva_to_file(erva) is not None:
                enum_rvas.add(erva)
                continue
        enum_call_failures += 1

    enum_rva_to_hash: Dict[int, int] = {}
    for erva in sorted(enum_rvas):
        eo = img.rva_to_file(erva)
        assert eo is not None
        enum_rva_to_hash[erva] = struct.unpack_from("<I", img.data, eo + 0x18)[0]

    # Pass 2: locate every parStructureStaticData, its GetStruct function, base class, and patches
    fn_to_static: Dict[int, int] = {}
    fn_to_hash: Dict[int, int] = {}
    raw_structs: Dict[int, Tuple[int, int, Optional[int], Dict[int, int]]] = {}
    struct_call_failures: List[str] = []

    for crva, bkind in struct_calls:
        fn = img.find_pdata_func(crva)
        if fn is not None:
            fn_start, fn_end = fn
        else:
            fn_start = max(img.text_sec[1], crva - 32)
            fn_end = crva + 5
        srva = _find_lea_rcx_backwards(img, crva, fn_start)
        if srva is None:
            struct_call_failures.append(f"0x{crva:08x}")
            continue

        so = img.rva_to_file(srva)
        assert so is not None
        shash = struct.unpack_from("<I", img.data, so + 0x10)[0]

        if fn is not None:
            real_fn_start = fn_start
        else:
            co = img.rva_to_file(crva)
            assert co is not None
            real_fn_start = fn_start
            for delta in range(7, 32):
                p = co - delta
                if img.data[p : p + 3] == b"\x48\x8b\x05":
                    d = struct.unpack_from("<i", img.data, p + 3)[0]
                    if (crva - delta) + 7 + d == srva:
                        real_fn_start = crva - delta
                        break

        fn_to_static[real_fn_start] = srva
        fn_to_hash[real_fn_start] = shash

        base_fn: Optional[int] = None
        patches: Dict[int, int] = {}
        if fn is not None:
            off = img.rva_to_file(fn_start)
            assert off is not None
            reg_src: Dict[str, int] = {}
            for ins in md.disasm(img.data[off : off + (fn_end - fn_start)], fn_start):
                m = ins.mnemonic
                op = ins.op_str
                if m == "call" and op.startswith("0x"):
                    ct = int(op, 16)
                    if ct == RVA_SET_BASE_CLASS:
                        base_fn = reg_src.get("rdx") or reg_src.get("rax")
                    elif ct not in (RVA_BUILD_STRUCT_1, RVA_BUILD_STRUCT_2, RVA_SET_FACTORIES):
                        reg_src["rax"] = img.follow_jmp_thunks(ct)
                elif m == "mov":
                    parts = [p.strip() for p in op.split(",")]
                    if len(parts) == 2:
                        dst, src = parts
                        if src in reg_src:
                            if dst.startswith("qword ptr [rip"):
                                ptgt = _parse_rip_mem(dst, ins.address, ins.size)
                                if ptgt is not None:
                                    patches[ptgt] = reg_src[src]
                            elif dst in GPRS:
                                reg_src[dst] = reg_src[src]
                        elif dst in reg_src:
                            del reg_src[dst]

        raw_structs[srva] = (bkind, real_fn_start, base_fn, patches)

    # Pass 3: decode all structures and members
    extra_enum_rvas: Set[int] = set()
    unresolved_reasons: Counter = Counter()
    member_type_hist: Counter = Counter()
    structs_out: List[Dict[str, Any]] = []

    stats_embedded_struct_names = 0
    stats_hash_matched_struct_names = 0
    stats_total_fields = 0
    stats_embedded_field_names = 0
    stats_hash_matched_field_names = 0
    stats_resolvable_field_types = 0
    stats_base_resolved = 0
    stats_base_unresolved = 0
    stats_bss_empty_dirs = 0
    stats_nonzero_version_structs = 0

    for srva in sorted(raw_structs.keys()):
        bkind, fn_start, base_fn, patches = raw_structs[srva]
        so = img.rva_to_file(srva)
        assert so is not None
        dir_va, shash, ssize, smeta = struct.unpack_from("<QIIH", img.data, so + 8)
        dir_rva = img.va_to_rva(dir_va) if dir_va else None
        assert dir_rva is not None, f"Bad dir_va 0x{dir_va:x} at static 0x{srva:08x}"

        sname: Optional[str] = None
        sname_src: Optional[str] = None
        member_names: List[Optional[str]] = []

        if img.is_bss(dir_rva):
            dflags = 0
            nmem = 0
            stats_bss_empty_dirs += 1
        else:
            do = img.rva_to_file(dir_rva)
            assert do is not None
            dflags = img.data[do]
            nmem = struct.unpack_from("<H", img.data, do + 1)[0]
            if dflags & 4:
                name_base = do + 3 + nmem * 2 + (8 if (dflags & 2) else 0)
                sn_va = struct.unpack_from("<Q", img.data, name_base)[0]
                sn_off = img.rva_to_file(sn_va - img.image_base) if sn_va else None
                if sn_off is not None:
                    sname = deobf_string(img.data, sn_off)
                    if sname is not None:
                        sname_src = "exe_embedded"
                        stats_embedded_struct_names += 1
                for j in range(nmem):
                    mn_va = struct.unpack_from("<Q", img.data, name_base + 8 + j * 8)[0]
                    mn_off = img.rva_to_file(mn_va - img.image_base) if mn_va else None
                    mn = deobf_string(img.data, mn_off) if mn_off is not None else None
                    member_names.append(mn)

        if sname is None and shash in exe_str_map:
            sname = exe_str_map[shash]
            sname_src = "exe_string_hash"
            stats_hash_matched_struct_names += 1

        meta = _decode_struct_flags(smeta, dflags)
        if meta["version_major"] != 0:
            stats_nonzero_version_structs += 1

        base_hash_u32: Optional[int] = None
        if base_fn is not None:
            bh = fn_to_hash.get(base_fn)
            if bh is not None:
                base_hash_u32 = bh
                stats_base_resolved += 1
            else:
                stats_base_unresolved += 1
                unresolved_reasons["base_class_fn_not_found"] += 1

        members_out: List[Dict[str, Any]] = []
        if nmem > 0:
            do = img.rva_to_file(dir_rva)
            assert do is not None
            for j in range(nmem):
                moff = struct.unpack_from("<I", img.data, so + 0x1A + j * 4)[0]
                rel = struct.unpack_from("<H", img.data, do + 3 + j * 2)[0]
                mrva = dir_rva + rel
                emb_name = member_names[j] if j < len(member_names) else None
                mrec = _parse_member_desc(
                    img, mrva, patches, fn_to_hash, enum_rva_to_hash,
                    extra_enum_rvas, unresolved_reasons, name=emb_name, offset=moff
                )
                mrec["index"] = j
                if emb_name is not None:
                    mrec["name_source"] = "exe_embedded"
                    stats_embedded_field_names += 1
                elif mrec["hash_u32"] in exe_str_map:
                    mrec["name"] = exe_str_map[mrec["hash_u32"]]
                    mrec["name_source"] = "exe_string_hash"
                    stats_hash_matched_field_names += 1
                else:
                    mrec["name_source"] = None

                stats_total_fields += 1
                member_type_hist[mrec["type_id"]] += 1
                if mrec["type_id"] in PAR_MEMBER_TYPES and "error" not in mrec:
                    stats_resolvable_field_types += 1
                members_out.append(mrec)

        structs_out.append({
            "hash": f"0x{shash:08x}",
            "hash_u32": shash,
            "name": sname,
            "name_source": sname_src,
            "static_rva": f"0x{srva:08x}",
            "dir_rva": f"0x{dir_rva:08x}",
            "get_struct_rva": f"0x{fn_start:08x}",
            "builder_kind": bkind,
            "size": ssize,
            "alignment": meta["alignment"],
            "version_major": meta["version_major"],
            "version_minor": meta["version_minor"],
            "packed_meta": f"0x{smeta:04x}",
            "runtime_flags": f"0x{meta['runtime_flags']:04x}",
            "dir_flags": dflags,
            "has_embedded_names": meta["has_embedded_names"],
            "has_extra_attr_ptr": meta["has_extra_attr_ptr"],
            "base_hash": f"0x{base_hash_u32:08x}" if base_hash_u32 is not None else None,
            "base_hash_u32": base_hash_u32,
            "member_count": nmem,
            "members": members_out,
        })

    # Pass 4: compute member sizes/alignments now that all struct sizes/alignments are known
    struct_by_hash = {s["hash_u32"]: s for s in structs_out}

    def _fill_member_sizes(m: Dict[str, Any]) -> Tuple[Optional[int], Optional[int]]:
        tid = m["type_id"]
        sub = m["subtype"]
        st_sz = st_al = None
        if tid == 12 and sub == 0 and m.get("struct_ref_u32") in struct_by_hash:
            ref = struct_by_hash[m["struct_ref_u32"]]
            st_sz, st_al = ref["size"], ref["alignment"]
        elem_al = 1
        if "element" in m:
            _, ea = _fill_member_sizes(m["element"])
            if ea:
                elem_al = ea
        if "key" in m:
            _fill_member_sizes(m["key"])
        if "value" in m:
            _fill_member_sizes(m["value"])
        sz, al = compute_member_size_align(
            tid,
            sub,
            fixed_len=m.get("fixed_len", 0),
            struct_size=st_sz,
            struct_align=st_al,
            array_stride=m.get("stride", 0),
            array_count=m.get("fixed_count", 0),
            elem_align=elem_al,
            bitset_bits=m.get("num_bits", 0),
        )
        m["computed_size"] = sz
        m["computed_align"] = al
        return sz, al

    for s in structs_out:
        for m in s["members"]:
            _fill_member_sizes(m)

    # Sort structs deterministically by hash_u32
    structs_out.sort(key=lambda x: (x["hash_u32"], x["static_rva"]))

    # Pass 5: build complete enum catalog (registered + member-referenced)
    all_enum_rvas = sorted(enum_rvas | extra_enum_rvas)
    enums_out = [
        _parse_enum_data(img, erva, erva in enum_rvas, exe_str_map)
        for erva in all_enum_rvas
    ]
    enums_out.sort(key=lambda x: (x["hash_u32"], x["rva"]))

    total_enum_values = sum(e["value_count"] for e in enums_out)
    embedded_enum_value_names = sum(e["embedded_value_names_count"] for e in enums_out)
    hash_matched_enum_value_names = sum(
        1 for e in enums_out for v in e["values"] if v["name_source"] == "exe_string_hash"
    )
    elapsed = time.perf_counter() - t0

    n_structs = len(structs_out)
    summary = {
        "exe_path": str(exe_path),
        "exe_sha256": img.sha256,
        "exe_image_base": f"0x{img.image_base:x}",
        "extract_seconds": round(elapsed, 3),
        "structs_total": n_structs,
        "structs_builder1": len(branches[RVA_BUILD_STRUCT_1]),
        "structs_builder2": len(branches[RVA_BUILD_STRUCT_2]),
        "structs_call_failures": len(struct_call_failures),
        "structs_bss_empty_dir": stats_bss_empty_dirs,
        "structs_with_base_class": stats_base_resolved,
        "structs_base_unresolved": stats_base_unresolved,
        "structs_nonzero_version": stats_nonzero_version_structs,
        "structs_embedded_names": stats_embedded_struct_names,
        "structs_embedded_names_pct": round(100.0 * stats_embedded_struct_names / max(1, n_structs), 4),
        "structs_exe_string_hash_matches": stats_hash_matched_struct_names,
        "structs_exe_string_hash_matches_pct": round(100.0 * stats_hash_matched_struct_names / max(1, n_structs), 4),
        "fields_total": stats_total_fields,
        "fields_embedded_names": stats_embedded_field_names,
        "fields_embedded_names_pct": round(100.0 * stats_embedded_field_names / max(1, stats_total_fields), 4),
        "fields_exe_string_hash_matches": stats_hash_matched_field_names,
        "fields_exe_string_hash_matches_pct": round(100.0 * stats_hash_matched_field_names / max(1, stats_total_fields), 4),
        "fields_type_resolvable": stats_resolvable_field_types,
        "fields_type_resolvable_pct": round(100.0 * stats_resolvable_field_types / max(1, stats_total_fields), 4),
        "enums_total": len(enums_out),
        "enums_registered_via_thunk": len(enum_rvas),
        "enums_extra_member_referenced": len(extra_enum_rvas),
        "enums_call_failures": enum_call_failures,
        "enums_with_embedded_names": sum(1 for e in enums_out if e["has_embedded_names"]),
        "enum_values_total": total_enum_values,
        "enum_values_embedded_names": embedded_enum_value_names,
        "enum_values_exe_string_hash_matches": hash_matched_enum_value_names,
        "unresolved_reasons": dict(sorted(unresolved_reasons.items())),
        "member_type_histogram": {
            f"{k:02d}_{PAR_MEMBER_TYPES[k].name if k in PAR_MEMBER_TYPES else 'UNK'}": v
            for k, v in sorted(member_type_hist.items())
        },
    }

    return {
        "schema_version": 1,
        "summary": summary,
        "structs": structs_out,
        "enums": enums_out,
    }


def write_catalog_json(catalog: Dict[str, Any], out_path: Path, strip_timing: bool = True) -> str:
    """Write deterministic canonical JSON (excluding wall-clock timing if strip_timing=True)."""
    out_path.parent.mkdir(parents=True, exist_ok=True)
    payload = catalog
    if strip_timing:
        payload = dict(catalog)
        s = dict(catalog["summary"])
        s.pop("extract_seconds", None)
        payload["summary"] = s
    text = json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
    raw = text.encode("utf-8")
    out_path.write_bytes(raw)
    return hashlib.sha256(raw).hexdigest()


def main() -> None:
    ap = argparse.ArgumentParser(description="Extract GTA VI ParCodeGen reflection metadata from original EXE.")
    ap.add_argument("--exe", type=Path, required=True, help="Path to read-only game_scarlett_master.exe")
    ap.add_argument("--out", type=Path, required=True, help="Output JSON catalog path")
    ap.add_argument("--no-exe-string-match", action="store_true", help="Disable EXE .rdata/.data string hash matching")
    args = ap.parse_args()

    cat = extract_catalog(args.exe, include_exe_string_matches=not args.no_exe_string_match)
    digest = write_catalog_json(cat, args.out, strip_timing=True)
    s = cat["summary"]
    print(f"[extract_reflection] wrote {args.out} sha256={digest}")
    print(
        f"  structs={s['structs_total']} (base={s['structs_with_base_class']}, "
        f"emb_names={s['structs_embedded_names']} [{s['structs_embedded_names_pct']}%], "
        f"str_match={s['structs_exe_string_hash_matches']} [{s['structs_exe_string_hash_matches_pct']}%])"
    )
    print(
        f"  fields={s['fields_total']} (type_ok={s['fields_type_resolvable']} [{s['fields_type_resolvable_pct']}%], "
        f"emb_names={s['fields_embedded_names']} [{s['fields_embedded_names_pct']}%], "
        f"str_match={s['fields_exe_string_hash_matches']} [{s['fields_exe_string_hash_matches_pct']}%])"
    )
    print(
        f"  enums={s['enums_total']} (reg={s['enums_registered_via_thunk']}, extra={s['enums_extra_member_referenced']}, "
        f"vals={s['enum_values_total']}, emb_val_names={s['enum_values_embedded_names']}, "
        f"str_match_val_names={s['enum_values_exe_string_hash_matches']})"
    )
    print(f"  unresolved={s['unresolved_reasons']} elapsed={s['extract_seconds']}s")


if __name__ == "__main__":
    main()
