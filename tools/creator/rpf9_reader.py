"""Clean-room read-only RPF9 archive and TFIT2-CBC TOC reader.

Strictly read-only (`rb`). Zero third-party GPL code; implements only the
RPF9 TOC container structure and TFIT2 whitebox table lookup read from the
user's read-only original executable.
"""
from __future__ import annotations

import struct
import zlib
from dataclasses import dataclass
from pathlib import Path
from typing import BinaryIO, Dict, Iterator, Optional, Set, Tuple

IMAGE_BASE = 0x140000000
INIT_TABLES_RVA = 0x06036F30
ROUND_TABLES_RVA = 0x06037F30
KEY_DIR_RVA = 0x066E5900
IV4_RVA = 0x062FD470
TFIT2_DEC_MAGIC = 0x4E3B9B8E

RPF9_MAGIC = b"9FPR"
TBL_ENC = 0x286030A358A789FB
TBL_FILES = 0x33F70DFAF2C50989
TBL_RSC = 0xBA180AFB232D1B4B
TBL_CHUNKS = 0xE0C12D7A5D4884C5
TBL_KEY = 0x73BCB72DCE74F11F


class Tfit2Context:
    """Read-only TFIT2 CBC decryption context loaded from original game EXE."""

    def __init__(self, exe_path: Path):
        with open(exe_path, "rb") as f:
            dos = f.read(0x40)
            if dos[:2] != b"MZ":
                raise ValueError(f"Not a PE executable: {exe_path}")
            pe_off = struct.unpack_from("<I", dos, 0x3C)[0]
            f.seek(pe_off)
            coff = f.read(24)
            if coff[:4] != b"PE\0\0":
                raise ValueError(f"Invalid PE header: {exe_path}")
            num_sec = struct.unpack_from("<H", coff, 6)[0]
            opt_sz = struct.unpack_from("<H", coff, 20)[0]
            f.seek(pe_off + 24 + opt_sz)
            secs = [struct.unpack_from("<IIII", f.read(40), 8) for _ in range(num_sec)]

            def read_rva(rva: int, n: int) -> bytes:
                for _vsz, va, rsz, rptr in secs:
                    if va <= rva < va + rsz:
                        f.seek(rptr + (rva - va))
                        return f.read(n)
                raise ValueError(f"RVA 0x{rva:08x} not mapped in raw sections")

            it_raw = read_rva(INIT_TABLES_RVA, 16 * 256)
            self.it = [list(it_raw[i * 256 : (i + 1) * 256]) for i in range(16)]
            rt_raw = read_rva(ROUND_TABLES_RVA, 16 * 256 * 4)
            self.rt = [list(struct.unpack_from("<256I", rt_raw, i * 1024)) for i in range(16)]
            self.iv4 = read_rva(IV4_RVA, 16)

            dir_raw = read_rva(KEY_DIR_RVA, 64 * 24)
            self.keys: Dict[int, Tuple[list[int], list[list[int]]]] = {}
            for i in range(64):
                a, va, sz = struct.unpack_from("<QQQ", dir_raw, i * 24)
                if a == 0 and va == 0 and sz == 0:
                    break
                kid = (a >> 32) & 0xFFFFFFFF
                if ((a >> 24) & 0xFF) == 2 and sz == 0x10F4 and va > IMAGE_BASE:
                    kb = read_rva(va - IMAGE_BASE, 0x10F4)
                    if struct.unpack_from("<I", kb, 0)[0] == TFIT2_DEC_MAGIC:
                        rk = list(struct.unpack_from("<60I", kb, 4))
                        et = [list(kb[4 + 0xF0 + t * 256 : 4 + 0xF0 + (t + 1) * 256]) for t in range(16)]
                        self.keys[kid] = (rk, et)

    def cbc_decrypt_in_place(
        self, buf: bytearray, start: int, end: int, key_id: int, iv: bytes
    ) -> bytes:
        rk, et = self.keys[key_id]
        it0, it1, it2, it3, it4, it5, it6, it7, it8, it9, it10, it11, it12, it13, it14, it15 = self.it
        rt0, rt1, rt2, rt3, rt4, rt5, rt6, rt7, rt8, rt9, rt10, rt11, rt12, rt13, rt14, rt15 = self.rt
        et0, et1, et2, et3, et4, et5, et6, et7, et8, et9, et10, et11, et12, et13, et14, et15 = et
        rk0, rk1, rk2, rk3 = rk[0], rk[1], rk[2], rk[3]
        prev = bytearray(iv)
        for blk in range((end - start) // 16):
            o = start + blk * 16
            c0, c1, c2, c3, c4, c5, c6, c7, c8, c9, c10, c11, c12, c13, c14, c15 = buf[o : o + 16]
            a = (it0[c0] << 24) ^ (it1[c1] << 16) ^ (it2[c2] << 8) ^ it3[c3] ^ rk0
            b = (it4[c4] << 24) ^ (it5[c5] << 16) ^ (it6[c6] << 8) ^ it7[c7] ^ rk1
            c = (it8[c8] << 24) ^ (it9[c9] << 16) ^ (it10[c10] << 8) ^ it11[c11] ^ rk2
            d = (it12[c12] << 24) ^ (it13[c13] << 16) ^ (it14[c14] << 8) ^ it15[c15] ^ rk3
            for k in range(4, 56, 4):
                na = rt0[(a >> 24) & 255] ^ rt7[b & 255] ^ rt10[(c >> 8) & 255] ^ rt13[(d >> 16) & 255] ^ rk[k]
                nb = rt1[(a >> 16) & 255] ^ rt4[(b >> 24) & 255] ^ rt11[c & 255] ^ rt14[(d >> 8) & 255] ^ rk[k + 1]
                nc = rt2[(a >> 8) & 255] ^ rt5[(b >> 16) & 255] ^ rt8[(c >> 24) & 255] ^ rt15[d & 255] ^ rk[k + 2]
                nd = rt3[a & 255] ^ rt6[(b >> 8) & 255] ^ rt9[(c >> 16) & 255] ^ rt12[(d >> 24) & 255] ^ rk[k + 3]
                a, b, c, d = na, nb, nc, nd
            buf[o] = et0[(a >> 24) & 255] ^ prev[0]
            buf[o + 1] = et1[(d >> 16) & 255] ^ prev[1]
            buf[o + 2] = et2[(c >> 8) & 255] ^ prev[2]
            buf[o + 3] = et3[b & 255] ^ prev[3]
            buf[o + 4] = et4[(b >> 24) & 255] ^ prev[4]
            buf[o + 5] = et5[(a >> 16) & 255] ^ prev[5]
            buf[o + 6] = et6[(d >> 8) & 255] ^ prev[6]
            buf[o + 7] = et7[c & 255] ^ prev[7]
            buf[o + 8] = et8[(c >> 24) & 255] ^ prev[8]
            buf[o + 9] = et9[(b >> 16) & 255] ^ prev[9]
            buf[o + 10] = et10[(a >> 8) & 255] ^ prev[10]
            buf[o + 11] = et11[d & 255] ^ prev[11]
            buf[o + 12] = et12[(d >> 24) & 255] ^ prev[12]
            buf[o + 13] = et13[(c >> 16) & 255] ^ prev[13]
            buf[o + 14] = et14[(b >> 8) & 255] ^ prev[14]
            buf[o + 15] = et15[a & 255] ^ prev[15]
            prev[:] = (c0, c1, c2, c3, c4, c5, c6, c7, c8, c9, c10, c11, c12, c13, c14, c15)
        return bytes(prev)


def decode_chunk_entry(val: int, cver: int) -> Optional[Tuple[int, int, int, int]]:
    if cver == 2:
        uncomp = ((val & 0xFFFFFFFF) << 4) & 0x0FFFFFF0
        comp_aligned = ((val >> 28) & 0xFFFFFFFF) & 0x0FFFFFF0
        pad = (val >> 58) & 0xF
        codec = (val >> 62) & 0x3
        return uncomp, comp_aligned, comp_aligned - pad, codec
    if cver == 3:
        lo = val & 0xFFFFFFFF
        comp_exact = 0x10000 - (lo >> 16)
        pad = (lo >> 16) & 0xF
        uncomp = 0x10000 - (lo & 0xFFFF)
        codec = (val >> 60) & 0x3
        return uncomp, comp_exact + pad, comp_exact, codec
    if cver == 4:
        uncomp = val & 0x0FFFFFFF
        comp_exact = (val >> 28) & 0x0FFFFFFF
        codec = (val >> 62) & 0x3
        comp_aligned = (comp_exact + 15) & ~15
        return uncomp, comp_aligned, comp_exact, codec
    return None


@dataclass
class Rpf9Entry:
    archive_path: str
    entry_index: int
    version: int        # RSC version (e.g. 73, 74) or 999 for plain file
    key_u64: int
    data: bytes
    sys_size: int = 0   # System segment length for RSC entries (0x5xxxxxxx); total len for files
    gfx_size: int = 0   # Graphics segment length for RSC entries (0x6xxxxxxx); 0 for files


def parse_rpf9_toc(raw: bytes, tfit: Optional[Tfit2Context]) -> Tuple[bytearray, int, int, int, int, int, Dict[int, Tuple[int, int, int, int]]]:
    toc = bytearray(raw)
    sz1, sz2 = struct.unpack_from("<II", toc, 4)
    r11b = toc[0x2D] & 1
    r8d = struct.unpack_from("<H", toc, 0x1A)[0]
    r9d = struct.unpack_from("<I", toc, 0x1C)[0]
    r10d = struct.unpack_from("<H", toc, 0x20)[0]
    cnt_b = struct.unpack_from("<H", toc, 0x22)[0]
    f24 = struct.unpack_from("<I", toc, 0x24)[0]
    f2c = toc[0x2C]
    enc = toc[0x2E]
    f30 = struct.unpack_from("<I", toc, 0x30)[0]
    sec1 = (0x40 + 0xF) & ~0xF if r11b else (0x40 + 3) & ~3
    am = ~0xF if r11b else ~7
    pad = r11b * 8 + 7
    sec2 = (sec1 + r8d * 8 + pad) & am
    sec3 = (sec2 + r9d + pad) & am
    sec4 = (sec3 + r10d * 24 + f2c - 1) & ~(f2c - 1)
    num_cols = max(0, r10d - cnt_b)
    sec5 = (sec4 + num_cols * f24 * f2c + 7) & ~7

    if enc == 0x09:
        if tfit is None:
            raise ValueError("Encrypted RPF9 TOC requires Tfit2Context")
        r1_len = (r8d * 8 + 0xF) & ~0xF
        r2_len = r9d - f30
        niv = tfit.cbc_decrypt_in_place(toc, sec1, sec1 + r1_len, 0x10000001, tfit.iv4)
        tfit.cbc_decrypt_in_place(toc, sec2, sec2 + r2_len, 0x10000001, niv)
        tag1 = None
        for ti in range(r8d):
            tag, toff = struct.unpack_from("<II", toc, sec1 + ti * 8)
            if (tag & 0xFFFF) == 1:
                alg = struct.unpack_from("<I", toc, sec2 + toff)[0]
                iv = bytes(toc[sec2 + toff + 6 : sec2 + toff + 22])
                tag1 = (alg, iv)
                break
        if tag1 is not None:
            tfit.cbc_decrypt_in_place(toc, sec2 + r2_len, sz2, tag1[0], tag1[1])
            tfit.cbc_decrypt_in_place(toc, sz2, sz1, tag1[0], tag1[1])

    tables: Dict[int, Tuple[int, int, int, int]] = {}
    for i in range(r10d):
        tid, cnt, off, stride = struct.unpack_from("<QIII", toc, sec3 + i * 24)
        tables[tid] = (i, cnt, off, stride)
    return toc, sec4, sec5, f24, f2c, num_cols, tables


def iter_rpf9_entries(
    f: BinaryIO,
    base_pos: int,
    name: str,
    tfit: Optional[Tfit2Context],
    want_versions: Set[int],
    *,
    max_nested: Optional[int] = None,
    only_nested_indices: Optional[Set[int]] = None,
    psin_only: bool = False,
) -> Iterator[Rpf9Entry]:
    """Recursively yield unencrypted entries matching `want_versions` (e.g. {73, 74} or {999})."""
    f.seek(base_pos)
    h = f.read(64)
    if len(h) < 64 or h[:4] != RPF9_MAGIC:
        return
    sz1 = struct.unpack_from("<I", h, 4)[0]
    f.seek(base_pos)
    toc, sec4, sec5, nent, idx_w, num_cols, tables = parse_rpf9_toc(f.read(sz1), tfit)

    def cell(e: int, tid: int) -> Optional[int]:
        t = tables.get(tid)
        if t is None:
            return None
        col, cnt, off, stride = t
        pos = sec4 + (e * num_cols + col) * idx_w
        if idx_w == 1:
            v = toc[pos]
            sent = 0xFF
        elif idx_w == 2:
            v = struct.unpack_from("<H", toc, pos)[0]
            sent = 0xFFFF
        else:
            v = struct.unpack_from("<I", toc, pos)[0]
            sent = 0xFFFFFFFF
        if v == sent or v >= cnt:
            return None
        return sec5 + off + v * stride

    def file_col_idx(e: int) -> Optional[int]:
        t = tables.get(TBL_FILES)
        if t is None:
            return None
        col, cnt, _, _ = t
        pos = sec4 + (e * num_cols + col) * idx_w
        if idx_w == 1:
            v = toc[pos]
            return None if v == 0xFF or v >= cnt else v
        if idx_w == 2:
            v = struct.unpack_from("<H", toc, pos)[0]
            return None if v == 0xFFFF or v >= cnt else v
        v = struct.unpack_from("<I", toc, pos)[0]
        return None if v == 0xFFFFFFFF or v >= cnt else v

    nested_seen = 0
    for e in range(nent):
        enc = cell(e, TBL_ENC) is not None
        r = cell(e, TBL_RSC)
        if r is not None:
            v = struct.unpack_from("<I", toc, r + 16)[0]
            sys_sz = struct.unpack_from("<I", toc, r)[0] & ~15
            gfx_sz = struct.unpack_from("<I", toc, r + 4)[0] & ~15
            total_sz = sys_sz + gfx_sz
            start = base_pos + 16 * struct.unpack_from("<I", toc, r + 12)[0] + 16
        else:
            r = cell(e, TBL_FILES)
            if r is None:
                continue
            hdr, sz16, sys_sz = struct.unpack_from("<QQI", toc, r)
            gfx_sz = 0
            total_sz = sys_sz
            pos = base_pos + (hdr & 0xFFFFFFFFFF) * 16
            if not enc and (hdr >> 40) == 0 and sz16 * 16 >= 64:
                f.seek(pos)
                if f.read(4) == RPF9_MAGIC:
                    fi = file_col_idx(e)
                    if only_nested_indices is not None and fi not in only_nested_indices:
                        continue
                    if max_nested is not None and nested_seen >= max_nested:
                        continue
                    nested_seen += 1
                    yield from iter_rpf9_entries(
                        f, pos, f"{name}:{fi}", tfit, want_versions,
                        max_nested=max_nested, psin_only=psin_only,
                    )
                    continue
            v = 999
            start = pos

        if v not in want_versions or enc:
            continue

        k = cell(e, TBL_KEY)
        key = struct.unpack_from("<Q", toc, k)[0] if k is not None else 0
        raw = bytearray()
        c = cell(e, TBL_CHUNKS)
        if c is not None:
            at = start
            nc = struct.unpack_from("<I", toc, c + 4)[0] & 0xFFFF
            coff = struct.unpack_from("<I", toc, c)[0]
            cver = toc[c + 7]
            for j in range(nc):
                ch = decode_chunk_entry(struct.unpack_from("<Q", toc, c + coff + j * 8)[0], cver)
                if ch is None:
                    break
                _uncomp, comp_a, comp_e, codec = ch
                f.seek(at)
                src = f.read(comp_e)
                at += comp_a
                if codec == 0:
                    raw.extend(src)
                elif codec == 3:
                    raw.extend(zlib.decompress(src))
                else:
                    break
                if len(raw) >= total_sz:
                    break
            raw = raw[:total_sz]
        else:
            f.seek(start)
            raw = bytearray(f.read(total_sz))

        if psin_only and not raw.startswith(b"PSIN"):
            continue
        yield Rpf9Entry(name, e, v, key, bytes(raw), sys_sz, gfx_sz)
