"""Reflection-driven reader & byte-exact round-trip encoder for RAGE 9 PRD0 (0DRP) and PSIN (PSO2).

Strictly driven by the EXE-extracted `reflection_catalog.json` (NO hand-written
per-type schemas for CMapData, CMapTypes, CMloArchetypeDef, CMloInstanceDef,
CEntityDef, CExtensionDefDoor, or PSIN mission configs!).

Supports two clean layers of inspection:
  1. Pure EXE Reflection Decoding (`decode_document`):
     Decodes the root object and all reachable referenced objects/arrays/maps/
     sets/strings/bitsets/enums strictly from `reflection_catalog.json` (ignoring
     embedded `LSCH`/`p28` schemas when decoding payload fields!), while tracking
     exact byte coverage (bytes read via reflection vs padding/unreferenced bytes)
     and any structs/fields not covered by EXE reflection.
  2. Round-Trip Re-Encoding (`encode_document`):
     Serializes the decoded JSON back into binary blocks (updating `CHKS`
     checksum for PSIN) and compares byte-for-byte against the original binary,
     separately reporting:
       - `strict_payload_roundtrip`: re-encoding into zero-initialized blocks (reveals
         any non-zero struct padding bytes or unreferenced bytes in original data)
       - `full_container_roundtrip`: re-encoding decoded fields + preserving non-reflection
         container scaffolding (e.g. `LSCH`/`LENM`/`LSNS`/`LGID`, block layout, padding)
         to verify 100% lossless field round-trip and clean editability.
"""
from __future__ import annotations

import base64
import math
import struct
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional, Set, Tuple

import numpy as np

from .par_types import (
    BITSET_SUBTYPES,
    ENUM_SUBTYPES,
    PAR_MEMBER_TYPES,
    chks_hash,
)


def _align_up(v: int, a: int) -> int:
    return (v + a - 1) & ~(a - 1) if a > 1 else v


def _f32_to_json(v: float, raw_u32: int) -> Any:
    if math.isfinite(v):
        # Preserve -0.0 or exact float bits if needed via bit-check? Standard float preserves -0.0 in Python!
        return v
    return {"$f32_bits": f"0x{raw_u32:08x}"}


def _json_to_f32_bytes(v: Any) -> bytes:
    if isinstance(v, dict) and "$f32_bits" in v:
        return struct.pack("<I", int(v["$f32_bits"], 16))
    return struct.pack("<f", float(v))


def _f64_to_json(v: float, raw_u64: int) -> Any:
    if math.isfinite(v):
        return v
    return {"$f64_bits": f"0x{raw_u64:016x}"}


def _json_to_f64_bytes(v: Any) -> bytes:
    if isinstance(v, dict) and "$f64_bits" in v:
        return struct.pack("<Q", int(v["$f64_bits"], 16))
    return struct.pack("<d", float(v))


class ReflectionIndex:
    """Fast lookup index over `reflection_catalog.json` with flattened inheritance."""

    def __init__(self, catalog: Dict[str, Any]):
        self.structs: Dict[int, Dict[str, Any]] = {
            s["hash_u32"]: s for s in catalog["structs"]
        }
        self.enums: Dict[int, Dict[str, Any]] = {
            e["hash_u32"]: e for e in catalog["enums"]
        }
        self._flat_cache: Dict[int, List[Dict[str, Any]]] = {}
        self._enum_val_to_name: Dict[int, Dict[int, str]] = {}
        self._enum_val_to_hash: Dict[int, Dict[int, str]] = {}
        for eh, ed in self.enums.items():
            v2n: Dict[int, str] = {}
            v2h: Dict[int, str] = {}
            for item in ed["values"]:
                v2h[item["value"]] = item["hash"]
                if item.get("name"):
                    v2n[item["value"]] = item["name"]
            self._enum_val_to_name[eh] = v2n
            self._enum_val_to_hash[eh] = v2h

    def flattened_members(self, struct_hash: int) -> List[Dict[str, Any]]:
        cached = self._flat_cache.get(struct_hash)
        if cached is not None:
            return cached
        chain = []
        cur: Optional[int] = struct_hash
        while cur is not None:
            st = self.structs[cur]
            chain.append(st)
            cur = st["base_hash_u32"]
        chain.reverse()
        flat: List[Dict[str, Any]] = []
        for st in chain:
            flat.extend(st["members"])
        self._flat_cache[struct_hash] = flat
        return flat

    def member_size_align(self, m: Dict[str, Any]) -> Tuple[int, int]:
        sz = m.get("computed_size")
        al = m.get("computed_align")
        if sz is not None and al is not None:
            return int(sz), int(al)
        return 0, 1

    def map_pair_layout(self, map_member: Dict[str, Any]) -> Tuple[int, int, int, int]:
        """Return (key_off, val_off, pair_stride, pair_align) for an atMap/atBinaryMap/atSwissMap entry."""
        km = map_member["key"]
        vm = map_member["value"]
        ksz, kal = self.member_size_align(km)
        vsz, val = self.member_size_align(vm)
        val_off = _align_up(ksz, val)
        pair_align = max(kal, val)
        stride = _align_up(val_off + vsz, pair_align)
        return 0, val_off, stride, pair_align


@dataclass
class BlockInfo:
    slot: int           # 1-based slot index
    type_hash: int
    offset: int         # byte offset within `raw`
    size: int           # logical byte size of block


@dataclass
class ContainerView:
    kind: str                       # "0DRP" | "PSIN_PSO2" | "PSIN_PSO1_LEGACY"
    raw: bytes
    root_slot: int
    blocks: List[BlockInfo]
    # Embedded metadata (kept ONLY for auditing/schema comparison & container rebuild, NOT used to decode fields!)
    embedded_struct_hashes: List[int] = field(default_factory=list)
    embedded_struct_schemas: Dict[int, Dict[str, Any]] = field(default_factory=dict)
    sections: Dict[str, Tuple[int, int]] = field(default_factory=dict)  # tag -> (sec_start, sec_len)


def parse_container(raw: bytes, sys_size: Optional[int] = None) -> ContainerView:
    """Parse outer container header of either 0DRP (v73/v74) or PSIN (PSO2/PSO1)."""
    if len(raw) >= 0x58 and raw[0x10:0x14] == b"0DRP":
        eff_sys = len(raw) if sys_size is None or sys_size == 0 else sys_size

        def _rsc_ptr(ptr: int) -> int:
            seg = ptr >> 28
            off = ptr & 0xFFFFFFF
            if seg == 6:
                return eff_sys + off
            return off

        root_slot = struct.unpack_from("<I", raw, 0x20)[0]
        p28, _p30, p38, _p40 = struct.unpack_from("<QQQQ", raw, 0x28)
        n_st, _n_en, n_bl, _n_ex = struct.unpack_from("<HHHH", raw, 0x48)
        bl_off = _rsc_ptr(p38)
        blocks: List[BlockInfo] = []
        for j in range(n_bl):
            bt, bsz, baddr = struct.unpack_from("<IIQ", raw, bl_off + j * 16)
            blocks.append(BlockInfo(j + 1, bt, _rsc_ptr(baddr), bsz))
        emb_hashes: List[int] = []
        emb_schemas: Dict[int, Dict[str, Any]] = {}
        if p28 and n_st:
            st_off = _rsc_ptr(p28)
            for i in range(n_st):
                sh, _u4, _flg, _u12, mptr, sz, mcnt_hi = struct.unpack_from("<IIIIQII", raw, st_off + i * 32)
                mcnt = mcnt_hi >> 16
                emb_hashes.append(sh)
                mo = _rsc_ptr(mptr)
                mems = [struct.unpack_from("<4I", raw, mo + k * 16) for k in range(mcnt)]
                emb_schemas[sh] = {"size": sz, "members": mems}
        return ContainerView("0DRP", raw, root_slot, blocks, emb_hashes, emb_schemas)

    if len(raw) >= 16 and raw[:4] == b"PSIN":
        pos = 0
        secs: Dict[str, Tuple[int, int]] = {}
        while pos + 8 <= len(raw):
            tag = raw[pos : pos + 4].decode("latin1")
            slen = int.from_bytes(raw[pos + 4 : pos + 8], "big")
            if slen < 8 or pos + slen > len(raw):
                break
            secs[tag] = (pos, slen)
            pos += slen
        if "LRSC" not in secs:
            return ContainerView("PSIN_PSO1_LEGACY", raw, 0, [], sections=secs)
        lr_start, _lr_len = secs["LRSC"]
        lr = raw[lr_start + 8 : lr_start + 88]
        root_slot = struct.unpack_from("<I", lr, 0x10)[0]
        n_st, _n_en, n_bl, _n_ex = struct.unpack_from("<HHHH", lr, 0x38)
        cur = _align_up(8 + n_bl * 16, 16)
        blocks = []
        for j in range(n_bl):
            bt, bsz = struct.unpack_from("<II", raw, 8 + j * 16)
            blocks.append(BlockInfo(j + 1, bt, cur, bsz))
            cur += _align_up(bsz, 16)
        emb_hashes = []
        emb_schemas = {}
        if "LSCH" in secs and n_st:
            ls_start, ls_len = secs["LSCH"]
            ls = raw[ls_start + 8 : ls_start + ls_len]
            mpos = n_st * 32
            for i in range(n_st):
                sh, _u4, _flg, _u12, _p0, _p1, sz, mcnt_hi = struct.unpack_from("<8I", ls, i * 32)
                mcnt = mcnt_hi >> 16
                emb_hashes.append(sh)
                mems = [struct.unpack_from("<4I", ls, mpos + k * 16) for k in range(mcnt)]
                emb_schemas[sh] = {"size": sz, "members": mems}
                mpos += mcnt * 16
        return ContainerView("PSIN_PSO2", raw, root_slot, blocks, emb_hashes, emb_schemas, secs)

    raise ValueError(f"Unrecognized container magic: {raw[:20]!r}")


class ReflectionDecoder:
    """Decodes 0DRP or PSIN_PSO2 strictly using `ReflectionIndex` (EXE ParCodeGen)."""

    def __init__(self, ridx: ReflectionIndex, view: ContainerView):
        self.ridx = ridx
        self.view = view
        self.raw = view.raw
        self.block_by_slot: Dict[int, BlockInfo] = {b.slot: b for b in view.blocks}
        # Byte-level coverage mask across every block!
        self.covered: Dict[int, bytearray] = {b.slot: bytearray(b.size) for b in view.blocks}
        self.missing_structs: Set[int] = set()
        self.unsupported_members: List[Tuple[str, int, int]] = []
        self.decoded_instances: int = 0
        self.decoded_fields: int = 0

    def _mark(self, slot: int, delta: int, length: int) -> None:
        cov = self.covered[slot]
        end = min(len(cov), delta + length)
        if delta >= 0 and end > delta:
            cov[delta:end] = b"\x01" * (end - delta)

    def _resolve_ref(self, ref_u64: int) -> Optional[Tuple[BlockInfo, int]]:
        if ref_u64 == 0:
            return None
        slot = ref_u64 & 0xFFFFF
        delta = ref_u64 >> 20
        blk = self.block_by_slot.get(slot)
        if blk is None or delta > blk.size:
            return None
        return blk, delta

    def decode_root(self) -> Dict[str, Any]:
        blk = self.block_by_slot.get(self.view.root_slot)
        if blk is None:
            raise ValueError(f"Root slot {self.view.root_slot} missing")
        root_obj = self._decode_struct(blk.type_hash, blk.slot, 0)
        return {
            "$container": self.view.kind,
            "$root_slot": self.view.root_slot,
            "$root_type": f"0x{blk.type_hash:08x}",
            "root": root_obj,
        }

    def _decode_struct(self, shash: int, slot: int, delta: int) -> Dict[str, Any]:
        blk = self.block_by_slot[slot]
        st = self.ridx.structs.get(shash)
        if st is None:
            self.missing_structs.add(shash)
            # Fallback: opaque raw slice of remaining block or embedded size
            emb = self.view.embedded_struct_schemas.get(shash)
            sz = emb["size"] if emb else (blk.size - delta)
            return {
                "$type": f"0x{shash:08x}",
                "$slot": slot,
                "$delta": delta,
                "$missing_in_exe_reflection": True,
                "$raw_b64": base64.b64encode(self.raw[blk.offset + delta : blk.offset + delta + sz]).decode("ascii"),
            }
        self.decoded_instances += 1
        fields_out: Dict[str, Any] = {}
        for m in self.ridx.flattened_members(shash):
            key = m["name"] if m.get("name") else m["hash"]
            if key in fields_out:
                key = f"{key}@0x{m['offset']:x}"
            fields_out[key] = self._decode_member(m, slot, delta + m["offset"])
            self.decoded_fields += 1
        return {
            "$type": f"0x{shash:08x}",
            "$slot": slot,
            "$delta": delta,
            "fields": fields_out,
        }

    def _decode_member(self, m: Dict[str, Any], slot: int, delta: int) -> Any:
        blk = self.block_by_slot[slot]
        off = blk.offset + delta
        tid = m["type_id"]
        sub = m["subtype"]
        b = self.raw

        # --- Kind 0: Simple primitives ---
        if tid == 0:  # BOOL
            self._mark(slot, delta, 1)
            v = b[off]
            return bool(v) if v in (0, 1) else {"$u8": v}
        if tid == 1:  # CHAR (i8)
            self._mark(slot, delta, 1)
            return struct.unpack_from("<b", b, off)[0]
        if tid == 2:  # UCHAR (u8)
            self._mark(slot, delta, 1)
            return b[off]
        if tid == 3:  # SHORT (i16)
            self._mark(slot, delta, 2)
            return struct.unpack_from("<h", b, off)[0]
        if tid == 4:  # USHORT (u16)
            self._mark(slot, delta, 2)
            return struct.unpack_from("<H", b, off)[0]
        if tid == 5:  # INT (i32)
            self._mark(slot, delta, 4)
            return struct.unpack_from("<i", b, off)[0]
        if tid == 6:  # UINT (u32)
            self._mark(slot, delta, 4)
            return struct.unpack_from("<I", b, off)[0]
        if tid == 7:  # FLOAT (f32)
            self._mark(slot, delta, 4)
            v, = struct.unpack_from("<f", b, off)
            u, = struct.unpack_from("<I", b, off)
            return _f32_to_json(v, u)
        if tid in (25, 26):  # SCALARV / BOOLV (16B)
            self._mark(slot, delta, 16)
            return list(struct.unpack_from("<4I", b, off))
        if tid in (28, 31):  # PTRDIFFT / INT64
            self._mark(slot, delta, 8)
            return struct.unpack_from("<q", b, off)[0]
        if tid in (29, 32):  # SIZET / UINT64
            self._mark(slot, delta, 8)
            return struct.unpack_from("<Q", b, off)[0]
        if tid == 30:  # FLOAT16 (raw u16 for bit-exact round-trip)
            self._mark(slot, delta, 2)
            return {"$f16_u16": struct.unpack_from("<H", b, off)[0]}
        if tid == 33:  # DOUBLE
            self._mark(slot, delta, 8)
            v, = struct.unpack_from("<d", b, off)
            u, = struct.unpack_from("<Q", b, off)
            return _f64_to_json(v, u)

        # --- Kind 1: Vectors ---
        if tid in (8, 35):  # VECTOR2 / VEC2F (8B)
            self._mark(slot, delta, 8)
            fs = struct.unpack_from("<2f", b, off)
            us = struct.unpack_from("<2I", b, off)
            return [_f32_to_json(fs[i], us[i]) for i in range(2)]
        if tid == 40:  # VEC3F (12B)
            self._mark(slot, delta, 12)
            fs = struct.unpack_from("<3f", b, off)
            us = struct.unpack_from("<3I", b, off)
            return [_f32_to_json(fs[i], us[i]) for i in range(3)]
        if tid in (9, 10, 19, 20, 21, 27, 36, 37):  # 16B SIMD vectors (preserve all 4 lanes for lossless round-trip!)
            self._mark(slot, delta, 16)
            if tid == 27:
                return list(struct.unpack_from("<4I", b, off))
            fs = struct.unpack_from("<4f", b, off)
            us = struct.unpack_from("<4I", b, off)
            return [_f32_to_json(fs[i], us[i]) for i in range(4)]

        # --- Kind 8: Matrices ---
        if tid == 22:  # MAT33V (48B = 12 floats)
            self._mark(slot, delta, 48)
            fs = struct.unpack_from("<12f", b, off)
            us = struct.unpack_from("<12I", b, off)
            return [_f32_to_json(fs[i], us[i]) for i in range(12)]
        if tid in (17, 18, 23, 24):  # 64B = 16 floats
            self._mark(slot, delta, 64)
            fs = struct.unpack_from("<16f", b, off)
            us = struct.unpack_from("<16I", b, off)
            return [_f32_to_json(fs[i], us[i]) for i in range(16)]

        # --- Kind 9: GUIDs ---
        if tid == 34:  # GUID64 (8B)
            self._mark(slot, delta, 8)
            return f"0x{struct.unpack_from('<Q', b, off)[0]:016x}"
        if tid == 39:  # GUID128 (16B)
            self._mark(slot, delta, 16)
            return b[off : off + 16].hex()

        # --- Kind 2: Strings ---
        if tid == 11:
            if sub == 0:  # MEMBER char[fixed_len]
                flen = m.get("fixed_len", 0)
                self._mark(slot, delta, flen)
                raw_s = b[off : off + flen]
                nul = raw_s.find(b"\0")
                txt = raw_s[:nul].decode("utf-8", errors="replace") if nul != -1 else raw_s.decode("utf-8", errors="replace")
                return {"$str_fixed": txt, "$raw_hex": raw_s.hex()}
            if sub == 4:  # WIDE_MEMBER
                flen = m.get("fixed_len", 0) * 2
                self._mark(slot, delta, flen)
                return {"$wstr_hex": b[off : off + flen].hex()}
            if sub in (1, 2, 5):  # POINTER / CONST_STRING / WIDE_POINTER (8B prd_ref)
                self._mark(slot, delta, 8)
                ref = struct.unpack_from("<Q", b, off)[0]
                if ref == 0:
                    return None
                res = self._resolve_ref(ref)
                if res is None:
                    return {"$ext_ref": f"0x{ref:016x}"}
                tblk, tdelta = res
                if sub == 5:
                    end = tblk.offset + tblk.size
                    p = tblk.offset + tdelta
                    while p + 2 <= end and b[p : p + 2] != b"\x00\x00":
                        p += 2
                    nbytes = min(end - (tblk.offset + tdelta), (p - (tblk.offset + tdelta)) + 2)
                    self._mark(tblk.slot, tdelta, nbytes)
                    return {"$ref": ref, "$wstr_hex": b[tblk.offset + tdelta : tblk.offset + tdelta + nbytes].hex()}
                end = tblk.offset + tblk.size
                nul = b.find(b"\0", tblk.offset + tdelta, end)
                if nul == -1:
                    nul = end
                nbytes = (nul - (tblk.offset + tdelta)) + (1 if nul < end else 0)
                self._mark(tblk.slot, tdelta, nbytes)
                return {"$ref": ref, "$str": b[tblk.offset + tdelta : nul].decode("utf-8", errors="replace")}
            if sub in (3, 6):  # ATSTRING / ATWIDESTRING (16B, RAGE 9 SSO!)
                self._mark(slot, delta, 16)
                tag = b[off + 15]
                if tag & 0x80:  # SSO inline string!
                    slen = tag & 0x7F
                    if sub == 3:
                        txt = b[off : off + min(slen, 15)].decode("utf-8", errors="replace")
                        return {"$sso": True, "$len": slen, "$str": txt, "$tail_hex": b[off + min(slen, 15) : off + 15].hex()}
                    return {"$sso": True, "$raw_hex": b[off : off + 16].hex()}
                ref = struct.unpack_from("<Q", b, off)[0]
                slen, scap, spad = struct.unpack_from("<HHI", b, off + 8)
                res = self._resolve_ref(ref)
                if res is None:
                    return {"$sso": False, "$ref": ref, "$len": slen, "$cap": scap, "$pad": spad, "$str": ""}
                tblk, tdelta = res
                nbytes = slen * (2 if sub == 6 else 1)
                self._mark(tblk.slot, tdelta, nbytes)
                raw_s = b[tblk.offset + tdelta : tblk.offset + tdelta + nbytes]
                if sub == 3:
                    txt = raw_s.rstrip(b"\0").decode("utf-8", errors="replace")
                    return {"$sso": False, "$ref": ref, "$len": slen, "$cap": scap, "$pad": spad, "$str": txt, "$raw_hex": raw_s.hex()}
                return {"$sso": False, "$ref": ref, "$len": slen, "$cap": scap, "$pad": spad, "$raw_hex": raw_s.hex()}
            if sub in (7, 8, 9, 10, 11, 12):  # 32-bit hash string
                self._mark(slot, delta, 4)
                return f"0x{struct.unpack_from('<I', b, off)[0]:08x}"
            if sub == 13:  # 16-bit string handle
                self._mark(slot, delta, 2)
                return struct.unpack_from("<H", b, off)[0]
            if sub in (14, 15):  # 64-bit hash string
                self._mark(slot, delta, 8)
                return f"0x{struct.unpack_from('<Q', b, off)[0]:016x}"

        # --- Kind 5: Enum ---
        if tid == 14:
            entry = ENUM_SUBTYPES.get(sub)
            if entry is not None:
                _, esz = entry
                self._mark(slot, delta, esz)
                fmt = {1: "<b", 2: "<h", 4: "<i", 8: "<q"}[esz]
                val = struct.unpack_from(fmt, b, off)[0]
                eh = m.get("enum_ref_u32")
                if eh is not None and eh in self.ridx.enums:
                    nm = self.ridx._enum_val_to_name[eh].get(val)
                    vh = self.ridx._enum_val_to_hash[eh].get(val)
                    return {"$enum": val, "$name": nm, "$hash": vh}
                return val

        # --- Kind 6: Bitset ---
        if tid == 15:
            if sub == 3:  # ATBITSET (16B: prd_ref + u16 words + u16 cap + u32 pad)
                self._mark(slot, delta, 16)
                ref = struct.unpack_from("<Q", b, off)[0]
                cnt, cap, pad = struct.unpack_from("<HHI", b, off + 8)
                words: List[int] = []
                res = self._resolve_ref(ref)
                if res is not None and cnt > 0:
                    tblk, tdelta = res
                    self._mark(tblk.slot, tdelta, cnt * 4)
                    words = list(struct.unpack_from(f"<{cnt}I", b, tblk.offset + tdelta))
                return {"$atbitset": words, "$ref": ref, "$count": cnt, "$cap": cap, "$pad": pad}
            entry = BITSET_SUBTYPES.get(sub)
            if entry is not None:
                _, bpb, bsz = entry
                assert bpb is not None
                nbits = m.get("num_bits", 0)
                nblk = (nbits + bpb - 1) // bpb
                self._mark(slot, delta, nblk * bsz)
                fmt = {1: "B", 2: "H", 4: "I", 8: "Q"}[bsz]
                return list(struct.unpack_from(f"<{nblk}{fmt}", b, off))

        # --- Kind 3: Struct (embedded or pointer) ---
        if tid == 12:
            if sub == 0:
                ref_h = m.get("struct_ref_u32")
                if ref_h is not None:
                    return self._decode_struct(ref_h, slot, delta)
            elif 1 <= sub <= 6:
                self._mark(slot, delta, 8)
                ref = struct.unpack_from("<Q", b, off)[0]
                if ref == 0:
                    return None
                res = self._resolve_ref(ref)
                if res is None:
                    # External named/hashed pointer (e.g. STRUCT sub=1/2/5) or unmapped handle
                    return {"$ext_ref": f"0x{ref:016x}"}
                tblk, tdelta = res
                # Concrete runtime type comes from the target block's type_hash (polymorphism!)
                return {"$ptr_ref": ref, "value": self._decode_struct(tblk.type_hash, tblk.slot, tdelta)}

        # --- Kind 4: Array ---
        if tid == 13:
            em = m.get("element")
            stride = m.get("stride", 0)
            if em is not None:
                if sub in (0, 5, 12):  # ATARRAY (16B: ref, u16 count, u16 cap, u32 pad)
                    self._mark(slot, delta, 16)
                    ref = struct.unpack_from("<Q", b, off)[0]
                    cnt, cap, pad = struct.unpack_from("<HHI", b, off + 8)
                    items = self._decode_array_items(em, stride, ref, cnt)
                    return {"$arr": items, "$ref": ref, "$count": cnt, "$cap": cap, "$pad": pad}
                if sub == 10:  # ATARRAY_SUB10 (16B: u32 count, u32 cap, u64 ref)
                    self._mark(slot, delta, 16)
                    cnt, cap, ref = struct.unpack_from("<IIQ", b, off)
                    items = self._decode_array_items(em, stride, ref, cnt)
                    return {"$arr10": items, "$ref": ref, "$count": cnt, "$cap": cap}
                if sub in (2, 4):  # ATRANGEARRAY / MEMBER fixed inline
                    fcnt = m.get("fixed_count", 0)
                    items = [self._decode_member(em, slot, delta + i * stride) for i in range(fcnt)]
                    return items
                if sub == 1:  # ATFIXEDARRAY: inline elements[fixed_count] + u32 count at end
                    fcnt = m.get("fixed_count", 0)
                    total_sz, _ = self.ridx.member_size_align(m)
                    cnt_off = fcnt * stride
                    self._mark(slot, delta + cnt_off, 4)
                    cnt = struct.unpack_from("<I", b, off + cnt_off)[0]
                    items = [self._decode_member(em, slot, delta + i * stride) for i in range(fcnt)]
                    return {"$fixed_arr": items, "$count": cnt, "$total_sz": total_sz}
                if sub == 11:  # ATFIXEDARRAY_64: u32 count, u32 cap, then inline elements[fixed_count]
                    fcnt = m.get("fixed_count", 0)
                    self._mark(slot, delta, 8)
                    cnt, cap = struct.unpack_from("<II", b, off)
                    items = [self._decode_member(em, slot, delta + 8 + i * stride) for i in range(fcnt)]
                    return {"$fixed_arr64": items, "$count": cnt, "$cap": cap}
                if sub in (3, 6, 7, 8):  # RAW POINTER array (8B prd_ref; count external or block-sized)
                    self._mark(slot, delta, 8)
                    ref = struct.unpack_from("<Q", b, off)[0]
                    res = self._resolve_ref(ref)
                    if res is None:
                        return {"$raw_arr_ref": 0, "items": []}
                    tblk, tdelta = res
                    # Without sibling count field link, infer max elements from target block remaining bytes
                    cnt = (tblk.size - tdelta) // stride if stride > 0 else 0
                    items = self._decode_array_items(em, stride, ref, cnt)
                    return {"$raw_arr_ref": ref, "$inferred_count": cnt, "items": items}

        # --- Kind 7: Map ---
        if tid == 16:
            km, vm = m.get("key"), m.get("value")
            if km is not None and vm is not None:
                koff, voff, pstride, palign = self.ridx.map_pair_layout(m)
                if sub in (0, 1):  # 24B: u64 header (sorted/flags), u64 ref, u16 cnt, u16 cap, u32 pad
                    self._mark(slot, delta, 24)
                    hdr, ref = struct.unpack_from("<QQ", b, off)
                    cnt, cap, pad = struct.unpack_from("<HHI", b, off + 16)
                    entries = self._decode_map_entries(km, vm, koff, voff, pstride, ref, cnt)
                    return {"$map24": entries, "$hdr": hdr, "$ref": ref, "$count": cnt, "$cap": cap, "$pad": pad}
                if sub == 2:  # 16B flat-array hash map: u32 num_slots, u32 num_used, u64 ref -> Pair[num_slots]
                    self._mark(slot, delta, 16)
                    nslots, nused, ref = struct.unpack_from("<IIQ", b, off)
                    entries = self._decode_map_entries(km, vm, koff, voff, pstride, ref, nslots)
                    return {"$map_flat16": entries, "$ref": ref, "$slots": nslots, "$used": nused}
                if sub == 3:  # 16B SwissTable 16-way hash map: u32 num_groups, u32 num_used, u64 ref
                    self._mark(slot, delta, 16)
                    ngroups, nused, ref = struct.unpack_from("<IIQ", b, off)
                    groups = self._decode_swiss_map_groups(km, vm, koff, voff, pstride, palign, ref, ngroups)
                    return {"$swiss_map": groups, "$ref": ref, "$groups": ngroups, "$used": nused}

        # --- Kind 10: Set ---
        if tid == 38:
            em = m.get("element")
            if em is not None:
                esz, eal = self.ridx.member_size_align(em)
                if sub == 0:  # 16B flat-array hash set
                    self._mark(slot, delta, 16)
                    nslots, nused, ref = struct.unpack_from("<IIQ", b, off)
                    items = self._decode_array_items(em, esz, ref, nslots)
                    return {"$set_flat16": items, "$ref": ref, "$slots": nslots, "$used": nused}
                if sub == 1:  # 16B SwissTable 16-way hash set
                    self._mark(slot, delta, 16)
                    ngroups, nused, ref = struct.unpack_from("<IIQ", b, off)
                    groups = self._decode_swiss_set_groups(em, esz, eal, ref, ngroups)
                    return {"$swiss_set": groups, "$ref": ref, "$groups": ngroups, "$used": nused}

        # Fallback: record unsupported type/subtype
        csz, _ = self.ridx.member_size_align(m)
        self.unsupported_members.append((m["hash"], tid, sub))
        if csz > 0:
            self._mark(slot, delta, csz)
            return {"$unsupported_hex": b[off : off + csz].hex(), "$type_id": tid, "$sub": sub}
        return {"$unsupported": True, "$type_id": tid, "$sub": sub}

    def _decode_array_items(self, em: Dict[str, Any], stride: int, ref: int, cnt: int) -> List[Any]:
        if cnt == 0 or ref == 0:
            return []
        res = self._resolve_ref(ref)
        if res is None:
            return []
        tblk, tdelta = res
        return [self._decode_member(em, tblk.slot, tdelta + i * stride) for i in range(cnt)]

    def _decode_map_entries(
        self, km: Dict[str, Any], vm: Dict[str, Any], koff: int, voff: int, pstride: int, ref: int, cnt: int
    ) -> List[Dict[str, Any]]:
        if cnt == 0 or ref == 0:
            return []
        res = self._resolve_ref(ref)
        if res is None:
            return []
        tblk, tdelta = res
        # Check if the target block has a slightly larger/aligned stride (sanity check!)
        out = []
        for i in range(cnt):
            base = tdelta + i * pstride
            out.append({
                "key": self._decode_member(km, tblk.slot, base + koff),
                "value": self._decode_member(vm, tblk.slot, base + voff),
            })
        return out

    def _decode_swiss_map_groups(
        self, km: Dict[str, Any], vm: Dict[str, Any], koff: int, voff: int, pstride: int, palign: int, ref: int, ngroups: int
    ) -> List[Dict[str, Any]]:
        if ngroups == 0 or ref == 0:
            return []
        res = self._resolve_ref(ref)
        if res is None:
            return []
        tblk, tdelta = res
        pairs_off = _align_up(16, palign)
        group_size = _align_up(pairs_off + 16 * pstride, max(16, palign))
        out = []
        for g in range(ngroups):
            gbase = tdelta + g * group_size
            self._mark(tblk.slot, gbase, 16)
            ctrl = list(self.raw[tblk.offset + gbase : tblk.offset + gbase + 16])
            slots = {}
            for s in range(16):
                if (ctrl[s] & 0x80) == 0:
                    ebase = gbase + pairs_off + s * pstride
                    slots[str(s)] = {
                        "key": self._decode_member(km, tblk.slot, ebase + koff),
                        "value": self._decode_member(vm, tblk.slot, ebase + voff),
                    }
            out.append({"ctrl": ctrl, "slots": slots})
        return out

    def _decode_swiss_set_groups(
        self, em: Dict[str, Any], esz: int, eal: int, ref: int, ngroups: int
    ) -> List[Dict[str, Any]]:
        if ngroups == 0 or ref == 0:
            return []
        res = self._resolve_ref(ref)
        if res is None:
            return []
        tblk, tdelta = res
        elems_off = _align_up(16, eal)
        group_size = _align_up(elems_off + 16 * esz, max(16, eal))
        out = []
        for g in range(ngroups):
            gbase = tdelta + g * group_size
            self._mark(tblk.slot, gbase, 16)
            ctrl = list(self.raw[tblk.offset + gbase : tblk.offset + gbase + 16])
            slots = {}
            for s in range(16):
                if (ctrl[s] & 0x80) == 0:
                    slots[str(s)] = self._decode_member(em, tblk.slot, gbase + elems_off + s * esz)
            out.append({"ctrl": ctrl, "slots": slots})
        return out

    def coverage_stats(self) -> Dict[str, Any]:
        total_block_bytes = sum(b.size for b in self.view.blocks)
        covered_bytes = 0
        uncovered_nonzero_bytes = 0
        uncovered_zero_bytes = 0
        for b in self.view.blocks:
            if b.size == 0:
                continue
            cov_arr = np.frombuffer(self.covered[b.slot], dtype=np.uint8)
            raw_arr = np.frombuffer(self.raw, dtype=np.uint8, count=b.size, offset=b.offset)
            c_cnt = int(np.count_nonzero(cov_arr))
            covered_bytes += c_cnt
            uncov_mask = (cov_arr == 0)
            nz_uncov = int(np.count_nonzero(raw_arr[uncov_mask]))
            uncovered_nonzero_bytes += nz_uncov
            uncovered_zero_bytes += (b.size - c_cnt) - nz_uncov
        return {
            "blocks_total": len(self.view.blocks),
            "block_bytes_total": total_block_bytes,
            "covered_bytes": covered_bytes,
            "covered_pct": round(100.0 * covered_bytes / max(1, total_block_bytes), 3),
            "uncovered_zero_bytes": uncovered_zero_bytes,
            "uncovered_nonzero_bytes": uncovered_nonzero_bytes,
            "decoded_instances": self.decoded_instances,
            "decoded_fields": self.decoded_fields,
            "missing_structs": sorted(f"0x{h:08x}" for h in self.missing_structs),
            "unsupported_members_count": len(self.unsupported_members),
        }


class ReflectionEncoder:
    """Re-encodes a decoded JSON document back into binary blocks strictly via ReflectionIndex."""

    def __init__(self, ridx: ReflectionIndex, view: ContainerView, *, zero_init_blocks: bool = True):
        self.ridx = ridx
        self.view = view
        self.block_by_slot: Dict[int, BlockInfo] = {b.slot: b for b in view.blocks}
        if zero_init_blocks:
            self.block_bufs: Dict[int, bytearray] = {b.slot: bytearray(b.size) for b in view.blocks}
        else:
            self.block_bufs = {
                b.slot: bytearray(view.raw[b.offset : b.offset + b.size]) for b in view.blocks
            }

    def encode_root(self, doc: Dict[str, Any]) -> bytes:
        root = doc["root"]
        self._encode_struct(root)
        # Reassemble full container bytes
        out = bytearray(self.view.raw)
        for b in self.view.blocks:
            out[b.offset : b.offset + b.size] = self.block_bufs[b.slot]
        if self.view.kind == "PSIN_PSO2" and "CHKS" in self.view.sections:
            cs, cl = self.view.sections["CHKS"]
            # Recompute CHKS from scratch matching EXE 0x0408371e..0x04083754!
            out[cs + 8 : cs + 16] = b"\x00" * 8
            new_h = chks_hash(bytes(out))
            struct.pack_into(">II", out, cs + 8, len(out), new_h)
        return bytes(out)

    def _encode_struct(self, obj: Dict[str, Any]) -> None:
        shash = int(obj["$type"], 16)
        slot = obj["$slot"]
        delta = obj["$delta"]
        buf = self.block_bufs[slot]
        if obj.get("$missing_in_exe_reflection"):
            raw_b = base64.b64decode(obj["$raw_b64"])
            buf[delta : delta + len(raw_b)] = raw_b
            return
        fields = obj["fields"]
        seen_keys: Set[str] = set()
        for m in self.ridx.flattened_members(shash):
            key = m["name"] if m.get("name") else m["hash"]
            if key in seen_keys:
                key = f"{key}@0x{m['offset']:x}"
            seen_keys.add(key)
            self._encode_member(m, slot, delta + m["offset"], fields[key])

    def _encode_member(self, m: Dict[str, Any], slot: int, delta: int, val: Any) -> None:
        buf = self.block_bufs[slot]
        tid = m["type_id"]
        sub = m["subtype"]

        if isinstance(val, dict) and "$unsupported_hex" in val:
            raw_b = bytes.fromhex(val["$unsupported_hex"])
            buf[delta : delta + len(raw_b)] = raw_b
            return

        if tid == 0:
            buf[delta] = val["$u8"] if isinstance(val, dict) else (1 if val else 0)
            return
        if tid == 1:
            struct.pack_into("<b", buf, delta, val)
            return
        if tid == 2:
            buf[delta] = val
            return
        if tid == 3:
            struct.pack_into("<h", buf, delta, val)
            return
        if tid == 4:
            struct.pack_into("<H", buf, delta, val)
            return
        if tid == 5:
            struct.pack_into("<i", buf, delta, val)
            return
        if tid == 6:
            struct.pack_into("<I", buf, delta, val)
            return
        if tid == 7:
            buf[delta : delta + 4] = _json_to_f32_bytes(val)
            return
        if tid in (25, 26):
            struct.pack_into("<4I", buf, delta, *val)
            return
        if tid in (28, 31):
            struct.pack_into("<q", buf, delta, val)
            return
        if tid in (29, 32):
            struct.pack_into("<Q", buf, delta, val)
            return
        if tid == 30:
            struct.pack_into("<H", buf, delta, val["$f16_u16"])
            return
        if tid == 33:
            buf[delta : delta + 8] = _json_to_f64_bytes(val)
            return

        if tid in (8, 35):
            for i in range(2):
                buf[delta + i * 4 : delta + (i + 1) * 4] = _json_to_f32_bytes(val[i])
            return
        if tid == 40:
            for i in range(3):
                buf[delta + i * 4 : delta + (i + 1) * 4] = _json_to_f32_bytes(val[i])
            return
        if tid in (9, 10, 19, 20, 21, 27, 36, 37):
            if tid == 27:
                struct.pack_into("<4I", buf, delta, *val)
            else:
                for i in range(4):
                    buf[delta + i * 4 : delta + (i + 1) * 4] = _json_to_f32_bytes(val[i])
            return

        if tid == 22:
            for i in range(12):
                buf[delta + i * 4 : delta + (i + 1) * 4] = _json_to_f32_bytes(val[i])
            return
        if tid in (17, 18, 23, 24):
            for i in range(16):
                buf[delta + i * 4 : delta + (i + 1) * 4] = _json_to_f32_bytes(val[i])
            return

        if tid == 34:
            struct.pack_into("<Q", buf, delta, int(val, 16))
            return
        if tid == 39:
            buf[delta : delta + 16] = bytes.fromhex(val)
            return

        if tid == 11:  # STRING
            if sub == 0:
                raw_b = bytes.fromhex(val["$raw_hex"])
                buf[delta : delta + len(raw_b)] = raw_b
                return
            if sub == 4:
                raw_b = bytes.fromhex(val["$wstr_hex"])
                buf[delta : delta + len(raw_b)] = raw_b
                return
            if sub in (1, 2, 5):
                if val is None:
                    struct.pack_into("<Q", buf, delta, 0)
                    return
                if "$ext_ref" in val:
                    struct.pack_into("<Q", buf, delta, int(val["$ext_ref"], 16))
                    return
                ref = val["$ref"]
                struct.pack_into("<Q", buf, delta, ref)
                tslot, tdelta = ref & 0xFFFFF, ref >> 20
                tbuf = self.block_bufs[tslot]
                if sub == 5:
                    raw_b = bytes.fromhex(val["$wstr_hex"])
                else:
                    raw_b = val["$str"].encode("utf-8") + b"\x00"
                    raw_b = raw_b[: len(tbuf) - tdelta]
                tbuf[tdelta : tdelta + len(raw_b)] = raw_b
                return
            if sub in (3, 6):
                if val["$sso"]:
                    if sub == 3:
                        sb = val["$str"].encode("utf-8")
                        tail = bytes.fromhex(val["$tail_hex"])
                        buf[delta : delta + len(sb)] = sb
                        buf[delta + len(sb) : delta + 15] = tail
                        buf[delta + 15] = 0x80 | (val["$len"] & 0x7F)
                    else:
                        buf[delta : delta + 16] = bytes.fromhex(val["$raw_hex"])
                    return
                ref = val["$ref"]
                struct.pack_into("<QHHI", buf, delta, ref, val["$len"], val["$cap"], val["$pad"])
                if ref != 0 and "$raw_hex" in val:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    raw_b = bytes.fromhex(val["$raw_hex"])
                    self.block_bufs[tslot][tdelta : tdelta + len(raw_b)] = raw_b
                return
            if sub in (7, 8, 9, 10, 11, 12):
                struct.pack_into("<I", buf, delta, int(val, 16))
                return
            if sub == 13:
                struct.pack_into("<H", buf, delta, val)
                return
            if sub in (14, 15):
                struct.pack_into("<Q", buf, delta, int(val, 16))
                return

        if tid == 14:  # ENUM
            _, esz = ENUM_SUBTYPES[sub]
            iv = val["$enum"] if isinstance(val, dict) else val
            fmt = {1: "<b", 2: "<h", 4: "<i", 8: "<q"}[esz]
            struct.pack_into(fmt, buf, delta, iv)
            return

        if tid == 15:  # BITSET
            if sub == 3:
                ref = val["$ref"]
                struct.pack_into("<QHHI", buf, delta, ref, val["$count"], val["$cap"], val["$pad"])
                if ref != 0 and val["$atbitset"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    tbuf = self.block_bufs[tslot]
                    struct.pack_into(f"<{len(val['$atbitset'])}I", tbuf, tdelta, *val["$atbitset"])
                return
            _, _, bsz = BITSET_SUBTYPES[sub]
            fmt = {1: "B", 2: "H", 4: "I", 8: "Q"}[bsz]
            struct.pack_into(f"<{len(val)}{fmt}", buf, delta, *val)
            return

        if tid == 12:  # STRUCT
            if sub == 0:
                self._encode_struct(val)
                return
            if 1 <= sub <= 6:
                if val is None:
                    struct.pack_into("<Q", buf, delta, 0)
                    return
                if "$ext_ref" in val:
                    struct.pack_into("<Q", buf, delta, int(val["$ext_ref"], 16))
                    return
                struct.pack_into("<Q", buf, delta, val["$ptr_ref"])
                self._encode_struct(val["value"])
                return

        if tid == 13:  # ARRAY
            em = m["element"]
            stride = m["stride"]
            if sub in (0, 5, 12):
                ref = val["$ref"]
                struct.pack_into("<QHHI", buf, delta, ref, val["$count"], val["$cap"], val["$pad"])
                if ref != 0 and val["$arr"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    for i, item in enumerate(val["$arr"]):
                        self._encode_member(em, tslot, tdelta + i * stride, item)
                return
            if sub == 10:
                ref = val["$ref"]
                struct.pack_into("<IIQ", buf, delta, val["$count"], val["$cap"], ref)
                if ref != 0 and val["$arr10"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    for i, item in enumerate(val["$arr10"]):
                        self._encode_member(em, tslot, tdelta + i * stride, item)
                return
            if sub in (2, 4):
                for i, item in enumerate(val):
                    self._encode_member(em, slot, delta + i * stride, item)
                return
            if sub == 1:
                fcnt = m["fixed_count"]
                for i, item in enumerate(val["$fixed_arr"]):
                    self._encode_member(em, slot, delta + i * stride, item)
                struct.pack_into("<I", buf, delta + fcnt * stride, val["$count"])
                return
            if sub == 11:
                struct.pack_into("<II", buf, delta, val["$count"], val["$cap"])
                for i, item in enumerate(val["$fixed_arr64"]):
                    self._encode_member(em, slot, delta + 8 + i * stride, item)
                return
            if sub in (3, 6, 7, 8):
                ref = val["$raw_arr_ref"]
                struct.pack_into("<Q", buf, delta, ref)
                if ref != 0 and val["items"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    for i, item in enumerate(val["items"]):
                        self._encode_member(em, tslot, tdelta + i * stride, item)
                return

        if tid == 16:  # MAP
            km, vm = m["key"], m["value"]
            koff, voff, pstride, palign = self.ridx.map_pair_layout(m)
            if sub in (0, 1):
                ref = val["$ref"]
                struct.pack_into("<QQHHI", buf, delta, val["$hdr"], ref, val["$count"], val["$cap"], val["$pad"])
                if ref != 0 and val["$map24"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    for i, ent in enumerate(val["$map24"]):
                        base = tdelta + i * pstride
                        self._encode_member(km, tslot, base + koff, ent["key"])
                        self._encode_member(vm, tslot, base + voff, ent["value"])
                return
            if sub == 2:
                ref = val["$ref"]
                struct.pack_into("<IIQ", buf, delta, val["$slots"], val["$used"], ref)
                if ref != 0 and val["$map_flat16"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    for i, ent in enumerate(val["$map_flat16"]):
                        base = tdelta + i * pstride
                        self._encode_member(km, tslot, base + koff, ent["key"])
                        self._encode_member(vm, tslot, base + voff, ent["value"])
                return
            if sub == 3:
                ref = val["$ref"]
                struct.pack_into("<IIQ", buf, delta, val["$groups"], val["$used"], ref)
                if ref != 0 and val["$swiss_map"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    pairs_off = _align_up(16, palign)
                    group_size = _align_up(pairs_off + 16 * pstride, max(16, palign))
                    tbuf = self.block_bufs[tslot]
                    for g, grp in enumerate(val["$swiss_map"]):
                        gbase = tdelta + g * group_size
                        tbuf[gbase : gbase + 16] = bytes(grp["ctrl"])
                        for sk, ent in grp["slots"].items():
                            ebase = gbase + pairs_off + int(sk) * pstride
                            self._encode_member(km, tslot, ebase + koff, ent["key"])
                            self._encode_member(vm, tslot, ebase + voff, ent["value"])
                return

        if tid == 38:  # SET
            em = m["element"]
            esz, eal = self.ridx.member_size_align(em)
            if sub == 0:
                ref = val["$ref"]
                struct.pack_into("<IIQ", buf, delta, val["$slots"], val["$used"], ref)
                if ref != 0 and val["$set_flat16"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    for i, item in enumerate(val["$set_flat16"]):
                        self._encode_member(em, tslot, tdelta + i * esz, item)
                return
            if sub == 1:
                ref = val["$ref"]
                struct.pack_into("<IIQ", buf, delta, val["$groups"], val["$used"], ref)
                if ref != 0 and val["$swiss_set"]:
                    tslot, tdelta = ref & 0xFFFFF, ref >> 20
                    elems_off = _align_up(16, eal)
                    group_size = _align_up(elems_off + 16 * esz, max(16, eal))
                    tbuf = self.block_bufs[tslot]
                    for g, grp in enumerate(val["$swiss_set"]):
                        gbase = tdelta + g * group_size
                        tbuf[gbase : gbase + 16] = bytes(grp["ctrl"])
                        for sk, item in grp["slots"].items():
                            self._encode_member(em, tslot, gbase + elems_off + int(sk) * esz, item)
                return


def roundtrip_verify(ridx: ReflectionIndex, raw: bytes, sys_size: Optional[int] = None) -> Dict[str, Any]:
    """Decode strictly via EXE reflection, re-encode both zero-init and template-init, and measure byte parity."""
    view = parse_container(raw, sys_size=sys_size)
    if view.kind == "PSIN_PSO1_LEGACY":
        return {
            "kind": view.kind,
            "supported": False,
            "reason": "legacy_pso1_big_endian_pmap",
            "byte_len": len(raw),
        }

    dec = ReflectionDecoder(ridx, view)
    doc = dec.decode_root()
    cov = dec.coverage_stats()

    # 1. Strict zero-init round-trip (starts from all-zero blocks, writes ONLY reflection-decoded fields)
    enc_zero = ReflectionEncoder(ridx, view, zero_init_blocks=True)
    re_zero = enc_zero.encode_root(doc)
    strict_exact = (re_zero == raw)

    # Categorize any byte diffs in zero-init round-trip using vectorized numpy comparison!
    diff_covered = 0
    diff_uncovered_pad = 0
    diff_outside_blocks = 0
    first_diffs = []
    if strict_exact:
        # Mathematically, if zero-init re-encoding matches `raw` byte-for-byte,
        # preserving original bytes on untouched padding produces the exact same bytes!
        full_exact = True
    else:
        in_block_cov = bytearray(len(raw))
        in_block_any = bytearray(len(raw))
        for b in view.blocks:
            in_block_any[b.offset : b.offset + b.size] = b"\x01" * b.size
            in_block_cov[b.offset : b.offset + b.size] = dec.covered[b.slot]
        a_orig = np.frombuffer(raw, dtype=np.uint8)
        a_re = np.frombuffer(re_zero, dtype=np.uint8)
        diff_idxs = np.flatnonzero(a_orig != a_re)
        for idx_np in diff_idxs:
            idx = int(idx_np)
            if in_block_cov[idx]:
                diff_covered += 1
            elif in_block_any[idx]:
                diff_uncovered_pad += 1
            else:
                diff_outside_blocks += 1
            if len(first_diffs) < 8:
                first_diffs.append({
                    "off": f"0x{idx:x}",
                    "orig": f"0x{raw[idx]:02x}",
                    "reenc": f"0x{re_zero[idx]:02x}",
                    "covered": bool(in_block_cov[idx]),
                    "in_block": bool(in_block_any[idx]),
                })
        # 2. Full container round-trip (preserves untouched padding/unreferenced bytes, re-encodes all decoded fields + CHKS)
        enc_full = ReflectionEncoder(ridx, view, zero_init_blocks=False)
        re_full = enc_full.encode_root(doc)
        full_exact = (re_full == raw)

    return {
        "kind": view.kind,
        "supported": True,
        "root_type": doc["$root_type"],
        "byte_len": len(raw),
        "strict_zero_init_exact": strict_exact,
        "full_preserve_pad_exact": full_exact,
        "diff_covered_bytes": diff_covered,
        "diff_uncovered_pad_bytes": diff_uncovered_pad,
        "diff_outside_blocks_bytes": diff_outside_blocks,
        "first_diffs": first_diffs,
        "coverage": cov,
        "doc": doc,
    }
