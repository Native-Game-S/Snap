"""Unit & catalog integration tests for `tools.creator` offline reflection tooling."""
from __future__ import annotations

import copy
import json
import struct
import unittest
from pathlib import Path

from tools.creator.codec import (
    ReflectionDecoder,
    ReflectionEncoder,
    ReflectionIndex,
    parse_container,
    roundtrip_verify,
)
from tools.creator.par_types import (
    PAR_MEMBER_TYPES,
    chks_hash,
    compute_member_size_align,
    deobf_string,
    joaat_ci,
    joaat_cs,
    subtype_name,
)
from tools.creator.rpf9_reader import decode_chunk_entry


def _obf_string(text: str) -> bytes:
    """Inverse of EXE 0x01a41050 rolling +0x9e XOR string encoder (for test fixtures)."""
    raw = text.encode("ascii") + b"\x00"
    out = bytearray([len(raw)])
    key = 0x9E
    for b in raw:
        out.append(b ^ key)
        key = (key + 0x9E) & 0xFF
    return bytes(out)


def _make_member(
    name_or_hash: str | int,
    offset: int,
    type_id: int,
    subtype: int = 0,
    **extra,
) -> dict:
    h = joaat_cs(name_or_hash) if isinstance(name_or_hash, str) else name_or_hash
    nm = name_or_hash if isinstance(name_or_hash, str) else None
    spec = PAR_MEMBER_TYPES[type_id]
    m = {
        "index": extra.pop("index", 0),
        "hash": f"0x{h:08x}",
        "hash_u32": h,
        "name": nm,
        "offset": offset,
        "type_id": type_id,
        "type_name": spec.name,
        "subtype": subtype,
        "subtype_name": subtype_name(type_id, subtype),
    }
    m.update(extra)
    if "computed_size" not in m or "computed_align" not in m:
        sz, al = compute_member_size_align(
            type_id,
            subtype,
            fixed_len=m.get("fixed_len", 0),
            struct_size=m.get("struct_size"),
            struct_align=m.get("struct_align"),
            array_stride=m.get("stride", 0),
            array_count=m.get("fixed_count", 0),
            elem_align=m.get("elem_align", 1),
            bitset_bits=m.get("num_bits", 0),
        )
        m["computed_size"] = sz
        m["computed_align"] = al
    return m


def _build_synthetic_catalog() -> dict:
    h_base = joaat_cs("SynBase")
    h_root = joaat_cs("SynRoot")
    h_item = joaat_cs("SynItem")
    h_enum = joaat_cs("SynEnum")

    elem_u32 = _make_member(0, 0, 6, 0)
    elem_u64 = _make_member(0, 0, 32, 0)
    elem_item = _make_member(0, 0, 12, 0, struct_ref_u32=h_item, struct_size=16, struct_align=8)

    base_st = {
        "hash": f"0x{h_base:08x}",
        "hash_u32": h_base,
        "name": "SynBase",
        "size": 16,
        "alignment": 8,
        "base_hash": None,
        "base_hash_u32": None,
        "members": [
            _make_member("baseFlag", 0, 0, 0, index=0),
            _make_member("baseEnum", 8, 14, 0, enum_ref_u32=h_enum, index=1),  # 64-bit enum
        ],
    }
    item_st = {
        "hash": f"0x{h_item:08x}",
        "hash_u32": h_item,
        "name": "SynItem",
        "size": 16,
        "alignment": 8,
        "base_hash": None,
        "base_hash_u32": None,
        "members": [
            _make_member("guid", 0, 34, 0, index=0),
            _make_member("weight", 8, 7, 0, index=1),
            _make_member("bits", 12, 15, 0, num_bits=16, index=2),  # FIXED32 -> 4B
        ],
    }
    root_st = {
        "hash": f"0x{h_root:08x}",
        "hash_u32": h_root,
        "name": "SynRoot",
        "size": 128,
        "alignment": 8,
        "base_hash": f"0x{h_base:08x}",
        "base_hash_u32": h_base,
        "members": [
            _make_member("pos", 16, 40, 0, index=0),                         # VEC3F (12B)
            _make_member("ssoName", 32, 11, 3, index=1),                     # ATSTRING (16B SSO)
            _make_member("polyPtr", 48, 12, 3, struct_ref_u32=h_item, index=2),  # STRUCT/POINTER (8B)
            _make_member("arr10", 56, 13, 10, element=elem_u32, stride=4, index=3),  # ATARRAY_SUB10 (16B)
            _make_member("swissMap", 72, 16, 3, key=elem_u32, value=elem_u64, index=4),  # ATSWISSMAP (16B)
            _make_member("swissSet", 88, 38, 1, element=elem_u32, index=5),  # ATSWISSSET (16B)
            _make_member("guid128", 104, 39, 0, index=6),                    # GUID128 (16B)
            _make_member("tailArr", 120, 12, 5, struct_ref_u32=None, index=7),  # EXTERNAL_NAMED hash ref (8B)
        ],
    }
    enum_def = {
        "hash": f"0x{h_enum:08x}",
        "hash_u32": h_enum,
        "name": "SynEnum",
        "values": [
            {"hash": f"0x{joaat_cs('Alpha'):08x}", "name": "Alpha", "value": 0},
            {"hash": f"0x{joaat_cs('Beta'):08x}", "name": "Beta", "value": 42},
        ],
    }
    return {"structs": [base_st, item_st, root_st], "enums": [enum_def]}


def _build_synthetic_blocks(cat: dict) -> tuple[list[tuple[int, bytes]], int]:
    """Build deterministic binary payload blocks for SynRoot (slot 1..5)."""
    h_root = joaat_cs("SynRoot")
    h_item = joaat_cs("SynItem")

    # Block 1 (slot 1): SynRoot (128B)
    b1 = bytearray(128)
    b1[0] = 1  # baseFlag = True
    struct.pack_into("<q", b1, 8, 42)  # baseEnum = Beta (42)
    struct.pack_into("<3f", b1, 16, 1.5, -2.25, 3.75)  # pos
    # ATSTRING SSO: "hello" (len 5, tag 0x80 | 5)
    b1[32:37] = b"hello"
    b1[47] = 0x80 | 5
    # polyPtr -> slot 2, delta 0
    struct.pack_into("<Q", b1, 48, 2)
    # arr10 -> slot 3, delta 0, count=3, cap=3
    struct.pack_into("<IIQ", b1, 56, 3, 3, 3)
    # swissMap -> slot 4, delta 0, ngroups=1, nused=2
    struct.pack_into("<IIQ", b1, 72, 1, 2, 4)
    # swissSet -> slot 5, delta 0, ngroups=1, nused=1
    struct.pack_into("<IIQ", b1, 88, 1, 1, 5)
    # guid128
    b1[104:120] = bytes(range(16))
    # tailArr = non-block external hash/reference (STRUCT sub=5)
    struct.pack_into("<Q", b1, 120, 0x00000000679698DC)

    # Block 2 (slot 2): SynItem (16B)
    b2 = bytearray(16)
    struct.pack_into("<QfI", b2, 0, 0x0123456789ABCDEF, 9.5, 0x0000A5A5)

    # Block 3 (slot 3): u32[3] (12B)
    b3 = struct.pack("<3I", 100, 200, 300)

    # Block 4 (slot 4): SwissMap 1 group: ctrl[16] + Pair(u32, pad4, u64)[16] = 16 + 16*16 = 272B
    b4 = bytearray(16 + 16 * 16)
    b4[0:16] = bytes([0x80] * 16)
    b4[2] = 0x11
    b4[9] = 0x5A
    struct.pack_into("<IIQ", b4, 16 + 2 * 16, 0xAABBCCDD, 0, 0x1122334455667788)
    struct.pack_into("<IIQ", b4, 16 + 9 * 16, 0x12345678, 0, 0xFEDCBA9876543210)

    # Block 5 (slot 5): SwissSet 1 group: ctrl[16] + u32[16] = 16 + 64 = 80B
    b5 = bytearray(16 + 16 * 4)
    b5[0:16] = bytes([0x80] * 16)
    b5[4] = 0x33
    struct.pack_into("<I", b5, 16 + 4 * 4, 0xCAFEBABE)

    blocks = [
        (h_root, bytes(b1)),
        (h_item, bytes(b2)),
        (6, bytes(b3)),
        (0x100, bytes(b4)),
        (0x101, bytes(b5)),
    ]
    return blocks, 1


def _pack_synthetic_psin_pso2(blocks: list[tuple[int, bytes]], root_slot: int) -> bytes:
    """Wrap payload blocks into a valid PSIN PSO2 container with LRSC and CHKS."""
    n_bl = len(blocks)
    # PSIN section: 8B header + n_bl*16B block table (aligned to 16) + 16B-aligned blocks
    hdr_len = (8 + n_bl * 16 + 15) & ~15
    psin = bytearray(hdr_len)
    psin[0:4] = b"PSIN"
    for j, (bt, bdata) in enumerate(blocks):
        struct.pack_into("<IIQ", psin, 8 + j * 16, bt, len(bdata), 0)
        psin.extend(bdata)
        pad = (-len(bdata)) & 15
        psin.extend(b"\x00" * pad)
    struct.pack_into(">I", psin, 4, len(psin))

    # LRSC section (8B sec hdr + 80B payload)
    lrsc = bytearray(88)
    lrsc[0:4] = b"LRSC"
    struct.pack_into(">I", lrsc, 4, 88)
    lrsc[8:12] = b"0DRP"
    struct.pack_into("<I", lrsc, 8 + 0x10, root_slot)
    struct.pack_into("<HHHH", lrsc, 8 + 0x38, 0, 0, n_bl, 0)

    # CHKS section (20B)
    chks = bytearray(20)
    chks[0:4] = b"CHKS"
    struct.pack_into(">I", chks, 4, 20)
    chks[16:20] = b"zppp"

    full = bytearray(psin + lrsc + chks)
    cs = len(full) - 20
    h = chks_hash(bytes(full))
    struct.pack_into(">II", full, cs + 8, len(full), h)
    return bytes(full)


def _pack_synthetic_0drp(blocks: list[tuple[int, bytes]], root_slot: int) -> tuple[bytes, int]:
    """Wrap payload blocks into a valid 0DRP RSC container with block 5 in Graphics segment (0x6xxxxxxx)."""
    n_bl = len(blocks)
    # System segment: 0x60 header + block table + blocks 0..3
    bl_tbl_off = 0x60
    cur = (bl_tbl_off + n_bl * 16 + 15) & ~15
    sys_buf = bytearray(cur)
    sys_buf[0x10:0x14] = b"0DRP"
    struct.pack_into("<I", sys_buf, 0x20, root_slot)
    struct.pack_into("<Q", sys_buf, 0x38, 0x50000000 | bl_tbl_off)
    struct.pack_into("<HHHH", sys_buf, 0x48, 0, 0, n_bl, 0)

    gfx_buf = bytearray()
    for j, (bt, bdata) in enumerate(blocks):
        if j == n_bl - 1:
            # Place last block in RSC Graphics segment (0x6xxxxxxx) to test dual-segment pointer resolution!
            goff = len(gfx_buf)
            gfx_buf.extend(bdata)
            gfx_buf.extend(b"\x00" * ((-len(bdata)) & 15))
            struct.pack_into("<IIQ", sys_buf, bl_tbl_off + j * 16, bt, len(bdata), 0x60000000 | goff)
        else:
            soff = len(sys_buf)
            sys_buf.extend(bdata)
            sys_buf.extend(b"\x00" * ((-len(bdata)) & 15))
            struct.pack_into("<IIQ", sys_buf, bl_tbl_off + j * 16, bt, len(bdata), 0x50000000 | soff)

    sys_sz = len(sys_buf)
    return bytes(sys_buf + gfx_buf), sys_sz


class TestParTypes(unittest.TestCase):
    def test_joaat_known_hashes(self) -> None:
        self.assertEqual(joaat_cs("flags"), 0x67D26872)
        self.assertEqual(joaat_cs("id"), 0x1B60404D)
        self.assertEqual(joaat_cs("rotation"), 0x77DD4010)
        self.assertEqual(joaat_cs("InitialLockedState"), 0x33290396)
        self.assertEqual(joaat_cs("InitialFrozenState"), 0xDF7F7BB5)
        self.assertEqual(joaat_cs("InitialOpenRatio"), 0x347BF0F8)
        self.assertEqual(joaat_cs("startsLocked"), 0xBF01E4BB)
        self.assertEqual(joaat_ci("FLAGS"), joaat_cs("flags"))
        self.assertNotEqual(joaat_cs("FLAGS"), joaat_cs("flags"))

    def test_deobf_string(self) -> None:
        for sample in ("Low", "rage__fwSettingsData", "Mode5o2", ""):
            enc = _obf_string(sample)
            self.assertEqual(deobf_string(enc, 0), sample)
        self.assertIsNone(deobf_string(b"", 0))
        self.assertIsNone(deobf_string(b"\x10abc", 0))

    def test_chks_hash_signed_bytes(self) -> None:
        # Byte 0x80 must be sign-extended (-128), NOT +128!
        h = chks_hash(b"\x80", seed=0)
        # Manual signed Jenkins step for sb = -128:
        x = (-128) & 0xFFFFFFFF
        x = (x + (x << 10)) & 0xFFFFFFFF
        x ^= x >> 6
        x = (x + (x << 3)) & 0xFFFFFFFF
        x ^= x >> 11
        x = (x + (x << 15)) & 0xFFFFFFFF
        self.assertEqual(h, x)

    def test_type_table_completeness_and_sizes(self) -> None:
        self.assertEqual(len(PAR_MEMBER_TYPES), 41)
        self.assertEqual(set(PAR_MEMBER_TYPES.keys()), set(range(41)))
        # GTA VI 64-bit enum subtype 0 = 8B; 1/2/3 = 4/2/1B
        self.assertEqual(compute_member_size_align(14, 0), (8, 8))
        self.assertEqual(compute_member_size_align(14, 1), (4, 4))
        self.assertEqual(compute_member_size_align(14, 2), (2, 2))
        self.assertEqual(compute_member_size_align(14, 3), (1, 1))
        # Strings, maps, sets, guids, vec3f
        self.assertEqual(compute_member_size_align(11, 3), (16, 8))
        self.assertEqual(compute_member_size_align(11, 14), (8, 8))
        self.assertEqual(compute_member_size_align(16, 1), (24, 8))
        self.assertEqual(compute_member_size_align(16, 2), (16, 8))
        self.assertEqual(compute_member_size_align(16, 3), (16, 8))
        self.assertEqual(compute_member_size_align(38, 1), (16, 8))
        self.assertEqual(compute_member_size_align(34, 0), (8, 8))
        self.assertEqual(compute_member_size_align(39, 0), (16, 4))
        self.assertEqual(compute_member_size_align(40, 0), (12, 4))


class TestRpf9ChunkDecoder(unittest.TestCase):
    def test_decode_chunk_versions(self) -> None:
        # cver=4: uncomp=0x1000, comp_exact=0x805, codec=3
        val4 = (3 << 62) | (0x805 << 28) | 0x1000
        self.assertEqual(decode_chunk_entry(val4, 4), (0x1000, 0x810, 0x805, 3))
        # cver=2: uncomp=0x2000 (>>4 = 0x200), comp_aligned=0x1000 (>>4 = 0x100), pad=5, codec=0
        val2 = (0 << 62) | (5 << 58) | (0x100 << 32) | 0x200
        self.assertEqual(decode_chunk_entry(val2, 2), (0x2000, 0x1000, 0x0FFB, 0))
        self.assertIsNone(decode_chunk_entry(0, 99))


class TestReflectionCodecSynthetic(unittest.TestCase):
    def setUp(self) -> None:
        self.cat = _build_synthetic_catalog()
        self.ridx = ReflectionIndex(self.cat)
        self.blocks, self.root_slot = _build_synthetic_blocks(self.cat)

    def test_psin_pso2_roundtrip_and_mutation(self) -> None:
        raw = _pack_synthetic_psin_pso2(self.blocks, self.root_slot)
        res = roundtrip_verify(self.ridx, raw)
        self.assertEqual(res["kind"], "PSIN_PSO2")
        self.assertTrue(res["supported"])
        self.assertTrue(res["strict_zero_init_exact"])
        self.assertTrue(res["full_preserve_pad_exact"])
        self.assertEqual(res["diff_covered_bytes"], 0)
        self.assertEqual(res["diff_uncovered_pad_bytes"], 0)

        rf = res["doc"]["root"]["fields"]
        self.assertIs(rf["baseFlag"], True)
        self.assertEqual(rf["baseEnum"]["$name"], "Beta")
        self.assertEqual(rf["baseEnum"]["$enum"], 42)
        self.assertEqual(rf["pos"], [1.5, -2.25, 3.75])
        self.assertEqual(rf["ssoName"]["$str"], "hello")
        self.assertEqual(rf["polyPtr"]["value"]["fields"]["guid"], "0x0123456789abcdef")
        self.assertEqual(rf["arr10"]["$arr10"], [100, 200, 300])
        self.assertEqual(rf["swissMap"]["$swiss_map"][0]["slots"]["2"]["value"], 0x1122334455667788)
        self.assertEqual(rf["swissSet"]["$swiss_set"][0]["slots"]["4"], 0xCAFEBABE)
        self.assertEqual(rf["tailArr"], {"$ext_ref": "0x00000000679698dc"})

        # Mutation test: flip baseFlag & change polyPtr.weight -> verify exact bytes + CHKS update
        mut_doc = copy.deepcopy(res["doc"])
        mut_doc["root"]["fields"]["baseFlag"] = False
        mut_doc["root"]["fields"]["polyPtr"]["value"]["fields"]["weight"] = 12.75
        view = parse_container(raw)
        mut_raw = ReflectionEncoder(self.ridx, view, zero_init_blocks=False).encode_root(mut_doc)
        cs = len(mut_raw) - 20
        payload_diffs = [i for i in range(cs) if mut_raw[i] != raw[i]]
        self.assertGreaterEqual(len(payload_diffs), 2)
        self.assertLessEqual(len(payload_diffs), 5)
        # Verify CHKS recomputed validly
        chk_buf = bytearray(mut_raw)
        stored_len, stored_hash = struct.unpack_from(">II", chk_buf, cs + 8)
        chk_buf[cs + 8 : cs + 16] = b"\x00" * 8
        self.assertEqual(stored_len, len(mut_raw))
        self.assertEqual(stored_hash, chks_hash(bytes(chk_buf)))
        # Re-decode mutated PSIN
        re_doc = ReflectionDecoder(self.ridx, parse_container(mut_raw)).decode_root()
        self.assertIs(re_doc["root"]["fields"]["baseFlag"], False)
        self.assertAlmostEqual(re_doc["root"]["fields"]["polyPtr"]["value"]["fields"]["weight"], 12.75)

    def test_0drp_dual_segment_roundtrip(self) -> None:
        raw, sys_sz = _pack_synthetic_0drp(self.blocks, self.root_slot)
        res = roundtrip_verify(self.ridx, raw, sys_size=sys_sz)
        self.assertEqual(res["kind"], "0DRP")
        self.assertTrue(res["supported"])
        self.assertTrue(res["strict_zero_init_exact"])
        self.assertTrue(res["full_preserve_pad_exact"])
        # Verify block 5 (located in RSC 0x6xxxxxxx Graphics segment!) decoded properly
        self.assertEqual(res["doc"]["root"]["fields"]["swissSet"]["$swiss_set"][0]["slots"]["4"], 0xCAFEBABE)

    def test_legacy_pso1_detection(self) -> None:
        fake_pso1 = b"PSIN\x00\x00\x00\x10\x00\x00\x00\x00\x00\x00\x00\x00PMAP\x00\x00\x00\x08"
        res = roundtrip_verify(self.ridx, fake_pso1)
        self.assertEqual(res["kind"], "PSIN_PSO1_LEGACY")
        self.assertFalse(res["supported"])
        self.assertEqual(res["reason"], "legacy_pso1_big_endian_pmap")


class TestCatalogIntegration(unittest.TestCase):
    CATALOG_PATH = Path(__file__).resolve().parents[3] / "build" / "runs" / "r_creator_p0" / "reflection_catalog.json"

    def test_extracted_catalog_invariants(self) -> None:
        if not self.CATALOG_PATH.exists():
            self.skipTest(f"Catalog artifact not generated yet: {self.CATALOG_PATH}")
        cat = json.loads(self.CATALOG_PATH.read_text(encoding="utf-8"))
        self.assertEqual(len(cat["structs"]), 19662)
        self.assertEqual(len(cat["enums"]), 3878)
        summary = cat["summary"]
        self.assertEqual(summary["fields_total"], 79222)
        self.assertEqual(summary["structs_base_unresolved"], 0)
        self.assertEqual(summary["fields_type_resolvable"], 79222)
        self.assertEqual(summary["structs_call_failures"], 0)
        self.assertEqual(summary["enums_call_failures"], 0)
        self.assertEqual(summary["unresolved_reasons"], {})

        ridx = ReflectionIndex(cat)
        # Verify key known structures exist with exact EXE-verified sizes
        self.assertEqual(ridx.structs[0xD3593FA6]["size"], 0x460)  # CMapData
        self.assertEqual(ridx.structs[0x09CC28BE]["size"], 0x250)  # CMloInstanceDef
        self.assertEqual(ridx.structs[0xD98BB561]["size"], 0x50)   # CMapTypes
        self.assertEqual(ridx.structs[0x10506455]["size"], 0x220)  # CMloArchetypeDef
        self.assertEqual(ridx.structs[0x752DC011]["size"], 0xD0)   # CExtensionDefDoor
        self.assertEqual(ridx.structs[0xF4FC446B]["size"], 0x260)  # Story PSIN root
        self.assertEqual(ridx.structs[0x519011B6]["size"], 0x180)  # Door config payload
        # Verify embedded obfuscated name recovery
        settings_structs = [s for s in cat["structs"] if s.get("name") == "rage__fwSettingsData"]
        self.assertEqual(len(settings_structs), 1)
        self.assertEqual(settings_structs[0]["version_major"], 6)


if __name__ == "__main__":
    unittest.main()
