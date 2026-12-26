"""EXE-verified RAGE 9 (v1.0.2.1) ParCodeGen type tables, hashing, and string deobfuscation.

All constants and layout formulas in this module were verified directly against the
read-only original executable (`game_scarlett_master.exe`, SHA-256 e95020b2...):
  - Member type table (41 entries x 3 bytes): RVA 0x066de9d0
  - Member factory jump table (12 kinds):     RVA 0x067621fc / 0x00deee40
  - Structure builders:                       RVA 0x00c884b0 (v1), 0x01737990 (v2)
  - BuildStructureFromStaticData:             RVA 0x00c88700
  - SetBaseClass:                             RVA 0x004284e0
  - RegisterEnum thunk:                       RVA 0x006d14d0 -> 0x0110b880
  - String deobfuscator:                      RVA 0x01a41050 (rolling +0x9e XOR)
  - CHKS checksum:                            RVA 0x04dd1900 / 0x04dd1920 (signed-byte JOAAT, seed 0x3fac7125)
"""
from __future__ import annotations

from dataclasses import dataclass
from typing import Dict, Optional, Tuple


# ---------------------------------------------------------------------------
# Hashing and string deobfuscation
# ---------------------------------------------------------------------------

def joaat_cs(text: str) -> int:
    """Case-sensitive Jenkins one-at-a-time hash (atLiteralStringHash / ParCodeGen)."""
    h = 0
    for b in text.encode("utf-8"):
        h = (h + b) & 0xFFFFFFFF
        h = (h + (h << 10)) & 0xFFFFFFFF
        h ^= h >> 6
    h = (h + (h << 3)) & 0xFFFFFFFF
    h ^= h >> 11
    h = (h + (h << 15)) & 0xFFFFFFFF
    return h


def joaat_ci(text: str) -> int:
    """Case-insensitive Jenkins one-at-a-time hash (lowercase ASCII)."""
    return joaat_cs(text.lower())


def chks_hash(data: bytes, seed: int = 0x3FAC7125) -> int:
    """Signed-byte Jenkins one-at-a-time checksum matching EXE 0x04dd1900/0x04dd1920."""
    h = seed & 0xFFFFFFFF
    for b in data:
        sb = b - 256 if b >= 128 else b
        h = (h + sb) & 0xFFFFFFFF
        h = (h + (h << 10)) & 0xFFFFFFFF
        h ^= h >> 6
    h = (h + (h << 3)) & 0xFFFFFFFF
    h ^= h >> 11
    h = (h + (h << 15)) & 0xFFFFFFFF
    return h


def deobf_string(buf: bytes, offset: int) -> Optional[str]:
    """Decode length-prefixed rolling-XOR string matching EXE 0x01a41050."""
    if offset < 0 or offset >= len(buf):
        return None
    length = buf[offset]
    if offset + 1 + length > len(buf):
        return None
    out = bytearray(length)
    key = 0x9E
    for i in range(length):
        out[i] = buf[offset + 1 + i] ^ key
        key = (key + 0x9E) & 0xFF
    if out and out[-1] == 0:
        out = out[:-1]
    try:
        return out.decode("ascii")
    except UnicodeDecodeError:
        return out.decode("latin1")


# ---------------------------------------------------------------------------
# ParMemberType table (0..40) verified against EXE 0x066de9d0
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class ParTypeSpec:
    type_id: int
    name: str
    fixed_size: int     # byte 0 of 0x066de9d0 (0 => subtype-dependent)
    fixed_align: int    # byte 1 of 0x066de9d0 (0 => subtype-dependent)
    class_kind: int     # byte 2 of 0x066de9d0 (0..10)


CLASS_KIND_NAMES: Dict[int, str] = {
    0: "parMemberSimple",
    1: "parMemberVector",
    2: "parMemberString",
    3: "parMemberStruct",
    4: "parMemberArray",
    5: "parMemberEnum",
    6: "parMemberBitset",
    7: "parMemberMap",
    8: "parMemberMatrix",
    9: "parMemberGuid",
    10: "parMemberSet",
}

PAR_MEMBER_TYPES: Dict[int, ParTypeSpec] = {
    0:  ParTypeSpec(0,  "BOOL",       1,  1,  0),
    1:  ParTypeSpec(1,  "CHAR",       1,  1,  0),
    2:  ParTypeSpec(2,  "UCHAR",      1,  1,  0),
    3:  ParTypeSpec(3,  "SHORT",      2,  2,  0),
    4:  ParTypeSpec(4,  "USHORT",     2,  2,  0),
    5:  ParTypeSpec(5,  "INT",        4,  4,  0),
    6:  ParTypeSpec(6,  "UINT",       4,  4,  0),
    7:  ParTypeSpec(7,  "FLOAT",      4,  4,  0),
    8:  ParTypeSpec(8,  "VECTOR2",    8,  4,  1),
    9:  ParTypeSpec(9,  "VECTOR3",    16, 16, 1),
    10: ParTypeSpec(10, "VECTOR4",    16, 16, 1),
    11: ParTypeSpec(11, "STRING",     0,  0,  2),
    12: ParTypeSpec(12, "STRUCT",     0,  0,  3),
    13: ParTypeSpec(13, "ARRAY",      0,  0,  4),
    14: ParTypeSpec(14, "ENUM",       0,  0,  5),
    15: ParTypeSpec(15, "BITSET",     0,  0,  6),
    16: ParTypeSpec(16, "MAP",        0,  0,  7),
    17: ParTypeSpec(17, "MATRIX34",   64, 16, 8),
    18: ParTypeSpec(18, "MATRIX44",   64, 16, 8),
    19: ParTypeSpec(19, "VEC2V",      16, 16, 1),
    20: ParTypeSpec(20, "VEC3V",      16, 16, 1),
    21: ParTypeSpec(21, "VEC4V",      16, 16, 1),
    22: ParTypeSpec(22, "MAT33V",     48, 16, 8),
    23: ParTypeSpec(23, "MAT34V",     64, 16, 8),
    24: ParTypeSpec(24, "MAT44V",     64, 16, 8),
    25: ParTypeSpec(25, "SCALARV",    16, 16, 0),
    26: ParTypeSpec(26, "BOOLV",      16, 16, 0),
    27: ParTypeSpec(27, "VECBOOLV",   16, 16, 1),
    28: ParTypeSpec(28, "PTRDIFFT",   8,  8,  0),
    29: ParTypeSpec(29, "SIZET",      8,  8,  0),
    30: ParTypeSpec(30, "FLOAT16",    2,  2,  0),
    31: ParTypeSpec(31, "INT64",      8,  8,  0),
    32: ParTypeSpec(32, "UINT64",     8,  8,  0),
    33: ParTypeSpec(33, "DOUBLE",     8,  8,  0),
    34: ParTypeSpec(34, "GUID64",     8,  8,  9),
    35: ParTypeSpec(35, "VEC2F",      8,  4,  1),
    36: ParTypeSpec(36, "QUATV",      16, 16, 1),
    37: ParTypeSpec(37, "VEC4F_SIMD", 16, 16, 1),
    38: ParTypeSpec(38, "SET",        0,  0,  10),
    39: ParTypeSpec(39, "GUID128",    16, 4,  9),
    40: ParTypeSpec(40, "VEC3F",      12, 4,  1),
}

# Verified against EXE 0x0004bc80 (size) & 0x065a1ea0 (align)
STRING_SUBTYPES: Dict[int, Tuple[str, Optional[int], int]] = {
    0:  ("MEMBER",               None, 1),   # char[fixed_len]
    1:  ("POINTER",              8,    8),   # char*
    2:  ("CONST_STRING",         8,    8),   # ConstString
    3:  ("ATSTRING",             16,   8),   # atString
    4:  ("WIDE_MEMBER",          None, 2),   # char16[fixed_len] (size = fixed_len * 2)
    5:  ("WIDE_POINTER",         8,    8),   # char16*
    6:  ("ATWIDESTRING",         16,   8),   # atWideString
    7:  ("ATNONFINALHASHSTRING", 4,    4),   # atHashString (32-bit)
    8:  ("ATFINALHASHSTRING",    4,    4),   # atFinalHashString (32-bit)
    9:  ("ATHASHVALUE",          4,    4),   # atHashValue (32-bit)
    10: ("ATPARTIALHASHVALUE",   4,    4),   # atPartialHashValue (32-bit)
    11: ("ATNSHASHSTRING",       4,    4),   # atNamespacedHashString (32-bit)
    12: ("ATNSHASHVALUE",        4,    4),   # atNamespacedHashValue (32-bit)
    13: ("STRING_SUB13_U16",     2,    2),   # 2-byte string handle/index
    14: ("ATHASHSTRING64",       8,    8),   # 64-bit hash string / resource key
    15: ("ATHASHVALUE64",        8,    8),   # 64-bit hash value
}

# Verified against EXE 0x04e69940 / 0x04e69970
STRUCT_SUBTYPES: Dict[int, str] = {
    0: "STRUCTURE",
    1: "EXTERNAL_NAMED",
    2: "EXTERNAL_NAMED_USERNULL",
    3: "POINTER",
    4: "SIMPLE_POINTER",
    5: "POINTER_WITH_COUNT_OR_POLY",
    6: "SIMPLE_POINTER_SUB6",
}

# Verified against EXE 0x001378a0 / 0x00137840
ARRAY_SUBTYPES: Dict[int, str] = {
    0:  "ATARRAY",
    1:  "ATFIXEDARRAY",
    2:  "ATRANGEARRAY",
    3:  "POINTER",
    4:  "MEMBER",
    5:  "ATARRAY_32BIT_IDX",
    6:  "RAW_POINTER_WITH_COUNT",
    7:  "POINTER_WITH_COUNT_32BIT",
    8:  "POINTER_WITH_COUNT_16BIT",
    9:  "VIRTUAL",
    10: "ATARRAY_SUB10_16B",
    11: "ATFIXEDARRAY_64",
    12: "ATARRAY_SUB12_16B",
}

# Verified against EXE 0x04eed230 / 0x065a1fe0: [8, 4, 2, 1]
ENUM_SUBTYPES: Dict[int, Tuple[str, int]] = {
    0: ("64BIT", 8),
    1: ("32BIT", 4),
    2: ("16BIT", 2),
    3: ("8BIT",  1),
}

# Verified against EXE 0x0067ad40 / 0x04f83350 / 0x065a2018: align [4, 2, 1, 8, 8]
BITSET_SUBTYPES: Dict[int, Tuple[str, Optional[int], int]] = {
    0: ("FIXED32", 32, 4),
    1: ("FIXED16", 16, 2),
    2: ("FIXED8",  8,  1),
    3: ("ATBITSET", None, 8),  # dynamic 16-byte atBitSet
    4: ("FIXED64", 64, 8),
}

# Verified against EXE 0x020ac660 / 0x065a2088: [24, 24, 16, 16] and real PSIN/0DRP layouts
MAP_SUBTYPES: Dict[int, Tuple[str, int, int]] = {
    0: ("ATMAP",              24, 8),
    1: ("ATBINARYMAP",        24, 8),
    2: ("ATHASHMAP_FLAT_16B", 16, 8),   # u32 num_slots, u32 num_used, u64 prd_ref -> Pair[num_slots]
    3: ("ATSWISSMAP_16B",     16, 8),   # u32 num_groups, u32 num_used, u64 prd_ref -> SwissGroup16[num_groups]
}

# Verified against EXE 0x04060910 / 0x05de2190 (size 16, align 8) and data.rpf/e146
SET_SUBTYPES: Dict[int, Tuple[str, int, int]] = {
    0: ("ATHASHSET_FLAT_16B", 16, 8),
    1: ("ATSWISSSET_16B",     16, 8),   # u32 num_groups, u32 num_used, u64 prd_ref -> SwissGroup16[num_groups]
}

SIMPLE_SUBTYPES: Dict[int, str] = {
    0: "DEFAULT",
    1: "COLOR",
    2: "ANGLE",
    3: "SIGNED_CHAR_OR_ALT",
}


def subtype_name(type_id: int, subtype: int) -> str:
    spec = PAR_MEMBER_TYPES.get(type_id)
    if spec is None:
        return f"UNKNOWN_TYPE_{type_id}_SUB_{subtype}"
    ck = spec.class_kind
    if ck == 0:
        return SIMPLE_SUBTYPES.get(subtype, f"SIMPLE_SUB_{subtype}")
    if ck == 1:
        return "COLOR" if subtype == 1 else f"VEC_SUB_{subtype}"
    if ck == 2:
        e = STRING_SUBTYPES.get(subtype)
        return e[0] if e else f"STRING_SUB_{subtype}"
    if ck == 3:
        return STRUCT_SUBTYPES.get(subtype, f"STRUCT_SUB_{subtype}")
    if ck == 4:
        return ARRAY_SUBTYPES.get(subtype, f"ARRAY_SUB_{subtype}")
    if ck == 5:
        e = ENUM_SUBTYPES.get(subtype)
        return e[0] if e else f"ENUM_SUB_{subtype}"
    if ck == 6:
        e = BITSET_SUBTYPES.get(subtype)
        return e[0] if e else f"BITSET_SUB_{subtype}"
    if ck == 7:
        e = MAP_SUBTYPES.get(subtype)
        return e[0] if e else f"MAP_SUB_{subtype}"
    if ck == 8:
        return f"MAT_SUB_{subtype}"
    if ck == 9:
        return f"GUID_SUB_{subtype}"
    if ck == 10:
        e = SET_SUBTYPES.get(subtype)
        return e[0] if e else f"SET_SUB_{subtype}"
    return f"SUB_{subtype}"


def compute_member_size_align(
    type_id: int,
    subtype: int,
    *,
    fixed_len: int = 0,
    struct_size: Optional[int] = None,
    struct_align: Optional[int] = None,
    array_stride: int = 0,
    array_count: int = 0,
    elem_align: int = 1,
    bitset_bits: int = 0,
) -> Tuple[Optional[int], Optional[int]]:
    """Compute in-memory (size, align) matching EXE parMember::GetSize/GetAlign."""
    spec = PAR_MEMBER_TYPES.get(type_id)
    if spec is None:
        return None, None
    ck = spec.class_kind
    if ck in (0, 1, 8, 9):
        return spec.fixed_size, spec.fixed_align
    if ck == 2:  # STRING
        entry = STRING_SUBTYPES.get(subtype)
        if entry is None:
            return None, None
        _, sz, al = entry
        if subtype == 0:
            return fixed_len, al
        if subtype == 4:
            return fixed_len * 2, al
        return sz, al
    if ck == 3:  # STRUCT
        if subtype == 0:
            return struct_size, struct_align
        if 1 <= subtype <= 6:
            return 8, 8
        return None, None
    if ck == 4:  # ARRAY
        if subtype in (0, 5, 10, 12):
            return 16, 8
        if subtype in (2, 4):
            return array_count * array_stride, elem_align
        if subtype in (3, 6, 7, 8):
            return 8, 8
        if subtype == 1:
            al = max(4, elem_align)
            sz = ((array_count * array_stride + 4) + al - 1) & ~(al - 1)
            return sz, al
        if subtype == 11:
            al = max(4, elem_align)
            sz = ((array_count * array_stride + 8) + al - 1) & ~(al - 1)
            return sz, al
        if subtype == 9:
            return 0, 1
        return None, None
    if ck == 5:  # ENUM
        entry = ENUM_SUBTYPES.get(subtype)
        if entry is None:
            return None, None
        return entry[1], entry[1]
    if ck == 6:  # BITSET
        entry = BITSET_SUBTYPES.get(subtype)
        if entry is None:
            return None, None
        if subtype == 3:
            return 16, 8
        bits_per_block = entry[1]
        block_bytes = entry[2]
        assert bits_per_block is not None
        nblocks = (bitset_bits + bits_per_block - 1) // bits_per_block
        return nblocks * block_bytes, block_bytes
    if ck == 7:  # MAP
        entry = MAP_SUBTYPES.get(subtype)
        if entry is None:
            return None, None
        return entry[1], entry[2]
    if ck == 10:  # SET
        entry = SET_SUBTYPES.get(subtype)
        if entry is None:
            return None, None
        return entry[1], entry[2]
    return None, None
