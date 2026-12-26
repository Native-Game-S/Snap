import os
#!/usr/bin/env python3
"""Round 67 (F-14): Pure Read-Only Offline RPF9 + TFIT2 (CBC + CTR) 746-Script Bytecode Auditor.

Reads ONLY from:
  - <xbox-1.0.2.1-original-dir>/game_scarlett_master.exe (read-only, TFIT2 whitebox tables)
  - D:\\GTA6\\gta6-pc\\assets\\script.rpf (read-only)
  - D:\\GTA6\\gta6-pc\\assets\\pack\\story000\\story000_script.rpf (read-only)
  - D:\\GTA6\\gta6-pc\\assets\\gta6pc.exe (read-only, VM jump table 0x06553900 & 0x03de2550 ISA)
  - Optional: --live-natives <probe_summary.json> (live RAM [0x098c41e0] & [0x098c1810] native RVA table)

ZERO files modified in assets/runtime/pe_relinker/shader_compiler; ZERO decrypted script blobs persisted.
Decrypts all 746 RSC Ver-89 (0x59) compiled scripts in memory (100% TFIT2-CTR), extracts the exact
530-entry operand length table from scrThread::Run (0x03de2550), linearly decodes 100% of all bytecode
instructions across all 746 scripts, and audits:
  - Script & instruction totals, 100% exact decode verification (0 desyncs)
  - Full opcode histogram across 530 VM opcodes
  - Complete op138 (InvokeNative(table_idx, fn_idx)), op139 (DirectNative(rva_off, argc, retc)),
    op135/136/137/399 (method/virtual calls), op367/369 (alloc+native), and backward-branch loop census
  - Cross-reference of native handler RVAs against fwTimer::dt_game / main_ms / main_seq / WAIT/yield
"""
from __future__ import annotations

import argparse
import bisect
from collections import Counter, defaultdict
import json
from pathlib import Path
import re
import struct
import time
import zlib

from capstone import Cs, CS_ARCH_X86, CS_MODE_64

IMAGE_BASE = 0x140000000
INIT_TABLES_RVA = 0x06036F30
ROUND_TABLES_RVA = 0x06037F30
ENC_INIT_TABLES_RVA = 0x06040F30
ENC_ROUND_TABLES_RVA = 0x06041F30
KEY_DIR_RVA = 0x066E5900
IV4_RVA = 0x062FD470
TFIT2_DEC_MAGIC = 0x4E3B9B8E
TFIT2_ENC_MAGIC = 0x2718CE5D

RPF9_MAGIC = b"9FPR"
TBL_ENC = 0x286030A358A789FB
TBL_FILES = 0x33F70DFAF2C50989
TBL_RSC = 0xBA180AFB232D1B4B
TBL_CHUNKS = 0xE0C12D7A5D4884C5

# GTA VI scrThread::Run (0x03de2550) decode constants
VM_RUN_RVA = 0x03DE2550
VM_RUN_SIZE = 0x765B
VM_JTBL_RVA = 0x06553900
VM_OPCODE_MUL = 0x3315
VM_OPERAND_XOR = bytes([0x85, 0x94, 0xA7, 0xB6, 0xC1, 0xD0, 0xE3, 0xF2])
VM_OPERAND_MUL = 0x6D
VM_NUM_OPCODES = 530

# Precompute 8x256 operand-byte decrypt LUT: dec[i] = ((enc[i] ^ xor[i]) * 0x6D) & 0xFF
OPERAND_LUT = [
    bytes(((b ^ VM_OPERAND_XOR[i]) * VM_OPERAND_MUL) & 0xFF for b in range(256))
    for i in range(8)
]

TIMER_RVAS = {
    0x0ABBEF40: "fwTimer::main_ms",
    0x0ABBEF44: "fwTimer::main_seq",
    0x0ABBEF4C: "fwTimer::dt_game",
    0x0ABBEF50: "fwTimer::dt_game_ms",
    0x0ABBEF54: "fwTimer::inv_dt",
    0x0A943788: "sysTimer::ms",
    0x0A94378C: "sysTimer::seq",
    0x0A943794: "sysTimer::dt",
    0x0A958358: "tmTimer::ms",
    0x0A95835C: "tmTimer::seq",
    0x0A958364: "tmTimer::dt",
    0x0A958368: "tmTimer::dt_ms",
}


class Tfit2Context:
    def __init__(self, exe_path: Path):
        with open(exe_path, "rb") as f:
            dos = f.read(0x40)
            assert dos[:2] == b"MZ"
            pe_off = struct.unpack_from("<I", dos, 0x3C)[0]
            f.seek(pe_off)
            coff = f.read(24)
            assert coff[:4] == b"PE\0\0"
            num_sec = struct.unpack_from("<H", coff, 6)[0]
            opt_sz = struct.unpack_from("<H", coff, 20)[0]
            f.seek(pe_off + 24 + opt_sz)
            sections = []
            for _ in range(num_sec):
                sh = f.read(40)
                vsz, va, rsz, rptr = struct.unpack_from("<IIII", sh, 8)
                sections.append((va, vsz, rptr, rsz))

            def read_rva(rva: int, n: int) -> bytes:
                for va, vsz, rptr, rsz in sections:
                    if va <= rva < va + max(vsz, rsz):
                        delta = rva - va
                        if delta + n <= rsz:
                            f.seek(rptr + delta)
                            return f.read(n)
                raise ValueError(f"RVA 0x{rva:x} not mapped")

            init_raw = read_rva(INIT_TABLES_RVA, 16 * 256)
            self.it = [list(init_raw[i * 256 : (i + 1) * 256]) for i in range(16)]
            round_raw = read_rva(ROUND_TABLES_RVA, 16 * 256 * 4)
            self.rt = [list(struct.unpack_from("<256I", round_raw, i * 256 * 4)) for i in range(16)]

            einit_raw = read_rva(ENC_INIT_TABLES_RVA, 16 * 256)
            self.eit = [list(einit_raw[i * 256 : (i + 1) * 256]) for i in range(16)]
            eround_raw = read_rva(ENC_ROUND_TABLES_RVA, 16 * 256 * 4)
            self.ert = [list(struct.unpack_from("<256I", eround_raw, i * 256 * 4)) for i in range(16)]

            self.iv4 = read_rva(IV4_RVA, 16)

            dir_raw = read_rva(KEY_DIR_RVA, 64 * 24)
            self.keys: dict[int, tuple[list[int], list[list[int]]]] = {}
            self.enc_keys: dict[int, tuple[list[int], list[list[int]]]] = {}
            for i in range(64):
                a, va, sz = struct.unpack_from("<QQQ", dir_raw, i * 24)
                if a == 0 and va == 0 and sz == 0:
                    break
                key_id = (a >> 32) & 0xFFFFFFFF
                mode_tag = (a >> 24) & 0xFF
                if mode_tag == 2 and sz == 0x10F4 and va > IMAGE_BASE:
                    kb = read_rva(va - IMAGE_BASE, 0x10F4)
                    mag = struct.unpack_from("<I", kb, 0)[0]
                    rk = list(struct.unpack_from("<60I", kb, 4))
                    et = [list(kb[4 + 0xF0 + t * 256 : 4 + 0xF0 + (t + 1) * 256]) for t in range(16)]
                    if mag == TFIT2_DEC_MAGIC:
                        self.keys[key_id] = (rk, et)
                    elif mag == TFIT2_ENC_MAGIC:
                        self.enc_keys[key_id] = (rk, et)
            assert 0x10000001 in self.keys, "Header key missing"

    def cbc_decrypt_in_place(self, buf: bytearray, start: int, end: int, key_id: int, iv: bytes) -> bytes:
        rk, et = self.keys[key_id]
        it0, it1, it2, it3, it4, it5, it6, it7, it8, it9, it10, it11, it12, it13, it14, it15 = self.it
        rt0, rt1, rt2, rt3, rt4, rt5, rt6, rt7, rt8, rt9, rt10, rt11, rt12, rt13, rt14, rt15 = self.rt
        et0, et1, et2, et3, et4, et5, et6, et7, et8, et9, et10, et11, et12, et13, et14, et15 = et
        rk0, rk1, rk2, rk3 = rk[0], rk[1], rk[2], rk[3]
        prev = bytearray(iv)
        blocks = (end - start) // 16
        for blk in range(blocks):
            o = start + blk * 16
            ct0, ct1, ct2, ct3 = buf[o], buf[o+1], buf[o+2], buf[o+3]
            ct4, ct5, ct6, ct7 = buf[o+4], buf[o+5], buf[o+6], buf[o+7]
            ct8, ct9, ct10, ct11 = buf[o+8], buf[o+9], buf[o+10], buf[o+11]
            ct12, ct13, ct14, ct15 = buf[o+12], buf[o+13], buf[o+14], buf[o+15]
            a = (it0[ct0] << 24) ^ (it1[ct1] << 16) ^ (it2[ct2] << 8) ^ it3[ct3] ^ rk0
            b = (it4[ct4] << 24) ^ (it5[ct5] << 16) ^ (it6[ct6] << 8) ^ it7[ct7] ^ rk1
            c = (it8[ct8] << 24) ^ (it9[ct9] << 16) ^ (it10[ct10] << 8) ^ it11[ct11] ^ rk2
            d = (it12[ct12] << 24) ^ (it13[ct13] << 16) ^ (it14[ct14] << 8) ^ it15[ct15] ^ rk3
            for k in range(4, 56, 4):
                na = rt0[(a >> 24) & 0xFF] ^ rt7[b & 0xFF] ^ rt10[(c >> 8) & 0xFF] ^ rt13[(d >> 16) & 0xFF] ^ rk[k]
                nb = rt1[(a >> 16) & 0xFF] ^ rt4[(b >> 24) & 0xFF] ^ rt11[c & 0xFF] ^ rt14[(d >> 8) & 0xFF] ^ rk[k + 1]
                nc = rt2[(a >> 8) & 0xFF] ^ rt5[(b >> 16) & 0xFF] ^ rt8[(c >> 24) & 0xFF] ^ rt15[d & 0xFF] ^ rk[k + 2]
                nd = rt3[a & 0xFF] ^ rt6[(b >> 8) & 0xFF] ^ rt9[(c >> 16) & 0xFF] ^ rt12[(d >> 24) & 0xFF] ^ rk[k + 3]
                a, b, c, d = na, nb, nc, nd
            buf[o]    = et0[(a >> 24) & 0xFF] ^ prev[0]
            buf[o+1]  = et1[(d >> 16) & 0xFF] ^ prev[1]
            buf[o+2]  = et2[(c >> 8) & 0xFF]  ^ prev[2]
            buf[o+3]  = et3[b & 0xFF]         ^ prev[3]
            buf[o+4]  = et4[(b >> 24) & 0xFF] ^ prev[4]
            buf[o+5]  = et5[(a >> 16) & 0xFF] ^ prev[5]
            buf[o+6]  = et6[(d >> 8) & 0xFF]  ^ prev[6]
            buf[o+7]  = et7[c & 0xFF]         ^ prev[7]
            buf[o+8]  = et8[(c >> 24) & 0xFF] ^ prev[8]
            buf[o+9]  = et9[(b >> 16) & 0xFF] ^ prev[9]
            buf[o+10] = et10[(a >> 8) & 0xFF] ^ prev[10]
            buf[o+11] = et11[d & 0xFF]        ^ prev[11]
            buf[o+12] = et12[(d >> 24) & 0xFF] ^ prev[12]
            buf[o+13] = et13[(c >> 16) & 0xFF] ^ prev[13]
            buf[o+14] = et14[(b >> 8) & 0xFF]  ^ prev[14]
            buf[o+15] = et15[a & 0xFF]         ^ prev[15]
            prev[:] = (ct0, ct1, ct2, ct3, ct4, ct5, ct6, ct7, ct8, ct9, ct10, ct11, ct12, ct13, ct14, ct15)
        return bytes(prev)

    def ctr_crypt_range(self, buf: bytearray, start: int, length: int, block_idx0: int, key_id: int, iv: bytes) -> None:
        rk, et = self.enc_keys[key_id]
        ei0, ei1, ei2, ei3, ei4, ei5, ei6, ei7, ei8, ei9, ei10, ei11, ei12, ei13, ei14, ei15 = self.eit
        er0, er1, er2, er3, er4, er5, er6, er7, er8, er9, er10, er11, er12, er13, er14, er15 = self.ert
        et0, et1, et2, et3, et4, et5, et6, et7, et8, et9, et10, et11, et12, et13, et14, et15 = et
        rk0, rk1, rk2, rk3 = rk[0], rk[1], rk[2], rk[3]
        iv_int = int.from_bytes(iv, "big")
        n_blocks = (length + 15) // 16
        end = start + length
        mask128 = (1 << 128) - 1
        for blk in range(n_blocks):
            ctr = ((iv_int + block_idx0 + blk) & mask128).to_bytes(16, "big")
            a = (ei0[ctr[0]] << 24) ^ (ei1[ctr[1]] << 16) ^ (ei2[ctr[2]] << 8) ^ ei3[ctr[3]] ^ rk0
            b = (ei4[ctr[4]] << 24) ^ (ei5[ctr[5]] << 16) ^ (ei6[ctr[6]] << 8) ^ ei7[ctr[7]] ^ rk1
            c = (ei8[ctr[8]] << 24) ^ (ei9[ctr[9]] << 16) ^ (ei10[ctr[10]] << 8) ^ ei11[ctr[11]] ^ rk2
            d = (ei12[ctr[12]] << 24) ^ (ei13[ctr[13]] << 16) ^ (ei14[ctr[14]] << 8) ^ ei15[ctr[15]] ^ rk3
            for k in range(4, 56, 4):
                na = er0[(a >> 24) & 0xFF] ^ er5[(b >> 16) & 0xFF] ^ er10[(c >> 8) & 0xFF] ^ er15[d & 0xFF] ^ rk[k]
                nb = er4[(b >> 24) & 0xFF] ^ er9[(c >> 16) & 0xFF] ^ er14[(d >> 8) & 0xFF] ^ er3[a & 0xFF] ^ rk[k + 1]
                nc = er8[(c >> 24) & 0xFF] ^ er13[(d >> 16) & 0xFF] ^ er2[(a >> 8) & 0xFF] ^ er7[b & 0xFF] ^ rk[k + 2]
                nd = er12[(d >> 24) & 0xFF] ^ er1[(a >> 16) & 0xFF] ^ er6[(b >> 8) & 0xFF] ^ er11[c & 0xFF] ^ rk[k + 3]
                a, b, c, d = na, nb, nc, nd
            ks = (
                et0[(a >> 24) & 0xFF], et1[(b >> 16) & 0xFF], et2[(c >> 8) & 0xFF], et3[d & 0xFF],
                et4[(b >> 24) & 0xFF], et5[(c >> 16) & 0xFF], et6[(d >> 8) & 0xFF], et7[a & 0xFF],
                et8[(c >> 24) & 0xFF], et9[(d >> 16) & 0xFF], et10[(a >> 8) & 0xFF], et11[b & 0xFF],
                et12[(d >> 24) & 0xFF], et13[(a >> 16) & 0xFF], et14[(b >> 8) & 0xFF], et15[c & 0xFF],
            )
            o = start + blk * 16
            lim = min(16, end - o)
            for j in range(lim):
                buf[o + j] ^= ks[j]

    def decrypt_tbl_enc_payload(self, data: bytes, enc_row: bytes) -> bytearray:
        alg, mode = struct.unpack_from("<IH", enc_row, 0)
        iv = enc_row[6:22]
        head_cfg, blk_len, skip_len, tail_cfg, _flags = struct.unpack_from("<QQQQQ", enc_row, 0x18)
        assert mode == 0x11 and alg in self.enc_keys, f"unsupported enc mode=0x{mode:x} alg=0x{alg:x}"
        buf = bytearray(data)
        total = len(buf)
        head_end = min(head_cfg, total)
        tail_start = max(head_end, total - tail_cfg) if total >= tail_cfg else head_end
        if head_end > 0:
            self.ctr_crypt_range(buf, 0, head_end, 0, alg, iv)
        pos = head_end
        if blk_len > 0 and pos < tail_start:
            stride = blk_len + skip_len
            while pos < tail_start:
                off_in = (pos - head_end) % stride
                if off_in < blk_len:
                    n = min(blk_len - off_in, tail_start - pos)
                    self.ctr_crypt_range(buf, pos, n, pos >> 4, alg, iv)
                    pos += n
                else:
                    pos += min(stride - off_in, tail_start - pos)
        if tail_start < total:
            self.ctr_crypt_range(buf, tail_start, total - tail_start, tail_start >> 4, alg, iv)
        return buf


def decode_chunk_entry(val: int, cver: int):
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
        comp_aligned = comp_exact + pad
        uncomp = 0x10000 - (lo & 0xFFFF)
        codec = (val >> 60) & 0x3
        return uncomp, comp_aligned, comp_exact, codec
    if cver == 4:
        uncomp = val & 0x0FFFFFFF
        comp_aligned = ((val >> 24) & 0xFFFFFFFF) & 0x0FFFFFF0
        pad = (val >> 52) & 0xF
        codec = (val >> 56) & 0x3
        return uncomp, comp_aligned, comp_aligned - pad, codec
    return None


def parse_rpf9_toc(src: memoryview, tfit: Tfit2Context):
    if len(src) < 0x40 or src[:4].tobytes() != RPF9_MAGIC:
        raise ValueError("not RPF9")
    sz1, sz2 = struct.unpack_from("<II", src, 4)
    toc = bytearray(src[:sz1])
    r11b = toc[0x2D] & 1
    r8d = struct.unpack_from("<H", toc, 0x1A)[0]
    r9d = struct.unpack_from("<I", toc, 0x1C)[0]
    r10d = struct.unpack_from("<H", toc, 0x20)[0]
    cnt_b = struct.unpack_from("<H", toc, 0x22)[0]
    f24 = struct.unpack_from("<I", toc, 0x24)[0]
    f2c = toc[0x2C]
    enc = toc[0x2E]
    f30 = struct.unpack_from("<I", toc, 0x30)[0]

    sec1 = ((0x40 + 0xF) & ~0xF) if r11b else ((0x40 + 3) & ~3)
    align_mask = ~0xF if r11b else ~7
    pad = r11b * 8 + 7
    sec2 = (sec1 + r8d * 8 + pad) & align_mask
    sec3 = (sec2 + r9d + pad) & align_mask
    sec4 = (sec3 + r10d * 24 + f2c - 1) & ~(f2c - 1)
    num_cols = max(0, r10d - cnt_b)
    sec5 = (sec4 + num_cols * f24 * f2c + 7) & ~7

    if enc == 0x09:
        r1_len = (r8d * 8 + 0xF) & ~0xF
        r2_len = r9d - f30
        next_iv = tfit.cbc_decrypt_in_place(toc, sec1, sec1 + r1_len, 0x10000001, tfit.iv4)
        tfit.cbc_decrypt_in_place(toc, sec2, sec2 + r2_len, 0x10000001, next_iv)
        tag1 = None
        for ti in range(r8d):
            tag, toff = struct.unpack_from("<II", toc, sec1 + ti * 8)
            if (tag & 0xFFFF) == 1:
                alg = struct.unpack_from("<I", toc, sec2 + toff)[0]
                iv = bytes(toc[sec2 + toff + 6 : sec2 + toff + 22])
                tag1 = (alg, iv)
                break
        if tag1:
            alg, iv = tag1
            s2_off = sec2 + r2_len
            tfit.cbc_decrypt_in_place(toc, s2_off, sz2, alg, iv)
            tfit.cbc_decrypt_in_place(toc, sz2, sz1, alg, iv)

    tables = {}
    for i in range(r10d):
        tid, count, offset, stride = struct.unpack_from("<QIII", toc, sec3 + i * 24)
        tables[tid] = (i, count, offset, stride)

    def cell(entry_idx: int, col_idx: int):
        off = sec4 + (entry_idx * num_cols + col_idx) * f2c
        if f2c == 1:
            v = toc[off]
            return None if v == 0xFF else v
        if f2c == 2:
            v = struct.unpack_from("<H", toc, off)[0]
            return None if v == 0xFFFF else v
        if f2c == 4:
            v = struct.unpack_from("<I", toc, off)[0]
            return None if v == 0xFFFFFFFF else v
        return None

    return toc, sec5, f24, tables, cell


def extract_ver89_scripts(src: memoryview, tfit: Tfit2Context, prefix: str, out_scripts: list):
    toc, sec5, num_entries, tables, cell = parse_rpf9_toc(src, tfit)
    files_t = tables.get(TBL_FILES)
    rsc_t = tables.get(TBL_RSC)
    ch_t = tables.get(TBL_CHUNKS)
    enc_t = tables.get(TBL_ENC)

    file_enc = [None] * (files_t[1] if files_t else 0)
    rsc_enc = [None] * (rsc_t[1] if rsc_t else 0)
    if enc_t:
        ec, ecnt, eoff, estride = enc_t
        for e in range(num_entries):
            ei = cell(e, ec)
            if ei is not None and ei < ecnt:
                erow = bytes(toc[sec5 + eoff + ei * estride : sec5 + eoff + (ei + 1) * estride])
                if files_t:
                    fi = cell(e, files_t[0])
                    if fi is not None and fi < len(file_enc): file_enc[fi] = erow
                if rsc_t:
                    ri = cell(e, rsc_t[0])
                    if ri is not None and ri < len(rsc_enc): rsc_enc[ri] = erow

    rsc_to_ch = [None] * (rsc_t[1] if rsc_t else 0)
    if rsc_t and ch_t:
        for e in range(num_entries):
            ri = cell(e, rsc_t[0])
            ci = cell(e, ch_t[0])
            if ri is not None and ci is not None and ri < len(rsc_to_ch):
                rsc_to_ch[ri] = ci

    if files_t:
        _, fcnt, foff, fstride = files_t
        for fi in range(fcnt):
            fo = sec5 + foff + fi * fstride
            q0, q1, _q2 = struct.unpack_from("<QQQ", toc, fo)
            flags = q0 >> 40
            orig_off = (q0 & 0x00FFFFFFFFFF) * 16
            orig_len = min(q1 * 16, len(src) - orig_off)
            if file_enc[fi] is None and flags == 0 and orig_len >= 0x40 and src[orig_off : orig_off + 4].tobytes() == RPF9_MAGIC:
                extract_ver89_scripts(src[orig_off : orig_off + orig_len], tfit, f"{prefix}@0x{orig_off:x}", out_scripts)

    if rsc_t and ch_t:
        _, rcnt, roff, rstride = rsc_t
        _, ccnt, coff, cstride = ch_t
        for ri in range(rcnt):
            ro = sec5 + roff + ri * rstride
            sys_word, _gfx_word, ondisk16, r_off16, rsc_ver = struct.unpack_from("<IIIII", toc, ro)
            if rsc_ver != 89:
                continue
            ci = rsc_to_ch[ri]
            if ci is None:
                out_scripts.append((f"{prefix}#r{ri}", None, "ci=None"))
                continue
            sys_bytes = sys_word & ~0xF
            disk_start = r_off16 * 16
            disk_len = ondisk16 * 16
            co = sec5 + coff + ci * cstride
            c_rel, n_ch, c_unk = struct.unpack_from("<IHH", toc, co)
            cver = (c_unk >> 8) & 0xFF
            erow = rsc_enc[ri]
            if erow is not None:
                enc_slice = src[disk_start + 0x10 : disk_start + disk_len].tobytes()
                payload_buf = tfit.decrypt_tbl_enc_payload(enc_slice, erow)
            else:
                payload_buf = src[disk_start + 0x10 : disk_start + disk_len]
            raw = bytearray()
            cur_pos = 0
            ok = True
            for k in range(n_ch):
                if len(raw) >= sys_bytes:
                    break
                val = struct.unpack_from("<Q", toc, co + c_rel + k * 8)[0]
                dc = decode_chunk_entry(val, cver)
                if dc is None:
                    ok = False; break
                _uncomp, comp_aligned, comp_exact, codec = dc
                sl = bytes(payload_buf[cur_pos : cur_pos + comp_exact])
                if codec == 0:
                    raw.extend(sl)
                elif codec == 3:
                    try:
                        raw.extend(zlib.decompress(sl))
                    except Exception:
                        ok = False; break
                else:
                    ok = False; break
                cur_pos += comp_aligned
            out_scripts.append((f"{prefix}#r{ri}", bytes(raw[:sys_bytes]) if ok else None, f"sys={sys_bytes} cver={cver} n_ch={n_ch} enc={erow is not None}"))


def resolve_rsc_ptr(ptr64: int, sys_len: int) -> int | None:
    if ptr64 == 0:
        return None
    if (ptr64 >> 28) == 5 and (ptr64 >> 32) == 0:
        off = ptr64 & 0x0FFFFFFF
        if off < sys_len:
            return off
    return None


def decrypt_operands(code: bytes, off: int, n: int) -> bytes:
    return bytes(OPERAND_LUT[i][code[off + i]] for i in range(n))


def extract_vm_opcode_lengths(pc_exe: Path) -> tuple[list[int], bytes, list[tuple[int, int, int, int]], list[tuple[int, int]]]:
    data = pc_exe.read_bytes()
    pe_off = struct.unpack_from("<I", data, 0x3C)[0]
    num_sec = struct.unpack_from("<H", data, pe_off + 6)[0]
    opt_sz = struct.unpack_from("<H", data, pe_off + 20)[0]
    sec_off = pe_off + 24 + opt_sz
    sections = []
    pdata = b""
    for i in range(num_sec):
        s = sec_off + i * 40
        name = data[s : s + 8].rstrip(b"\x00")
        vsz, va, rsz, rptr = struct.unpack_from("<IIII", data, s + 8)
        sections.append((va, vsz, rptr, rsz))
        if name == b".pdata":
            pdata = data[rptr : rptr + rsz]

    def read_rva(rva: int, n: int) -> bytes | None:
        for va, vsz, rptr, rsz in sections:
            if va <= rva < va + max(vsz, rsz):
                return data[rptr + (rva - va) : rptr + (rva - va) + n]
        return None

    funcs = []
    for i in range(0, len(pdata) - 11, 12):
        b, e, _ = struct.unpack_from("<III", pdata, i)
        if b == 0 and e == 0:
            break
        funcs.append((b, e))

    md = Cs(CS_ARCH_X86, CS_MODE_64)
    targets = [struct.unpack("<Q", read_rva(VM_JTBL_RVA + i * 8, 8))[0] - IMAGE_BASE for i in range(VM_NUM_OPCODES)]
    insns = list(md.disasm(read_rva(VM_RUN_RVA, VM_RUN_SIZE), VM_RUN_RVA))
    addr_to_i = {ins.address: i for i, ins in enumerate(insns)}

    def get_op_len(op_id: int) -> int:
        cur = targets[op_id]
        visited = set()
        rsi_delta = 0
        max_rsp = 0
        reg_imm = {}
        for _ in range(300):
            if cur in visited or cur not in addr_to_i:
                break
            visited.add(cur)
            ins = insns[addr_to_i[cur]]
            mn, op = ins.mnemonic, ins.op_str
            if ", " in op:
                lhs, rhs = op.split(", ", 1)
                m_rsp = re.search(r"(byte|word|dword|qword) ptr \[rsp \+ (0x3[0-7])\]", rhs)
                if m_rsp:
                    sz = {"byte": 1, "word": 2, "dword": 4, "qword": 8}[m_rsp.group(1)]
                    max_rsp = max(max_rsp, int(m_rsp.group(2), 16) - 0x30 + sz)
                if mn in ("vmovsd", "vmovq") and lhs == "xmm0" and "[rsi" in rhs:
                    is_hi8 = any(
                        "[rsp + 0x38]" in insns[addr_to_i[cur] + k].op_str
                        for k in range(1, 9)
                        if addr_to_i[cur] + k < len(insns)
                    )
                    if is_hi8:
                        max_rsp = max(max_rsp, 16)
                    else:
                        m_k = re.search(r"\[rsi \+ (0x[0-9a-f]+|\d+)\]", rhs)
                        if m_k:
                            return rsi_delta + int(m_k.group(1), 0) - 2
                        if "[rsi]" in rhs:
                            return rsi_delta - 2
            if cur in (0x03DE2653, 0x03DE267A):
                return rsi_delta
            if mn == "inc" and op == "rsi":
                rsi_delta += 1
            elif mn == "add" and op.startswith("rsi, "):
                rhs = op.split(", ")[1]
                if rhs.startswith("0x") or rhs.isdigit() or rhs.startswith("-"):
                    rsi_delta += int(rhs, 0)
                elif rhs in reg_imm:
                    rsi_delta += reg_imm[rhs]
                else:
                    return max_rsp
            elif mn == "lea" and op.startswith("rsi, [rsi"):
                m = re.search(r"\[rsi ([+-]) (0x[0-9a-f]+|\d+)\]", op)
                if m:
                    d = int(m.group(2), 0)
                    rsi_delta += d if m.group(1) == "+" else -d
            elif mn == "mov" and ", " in op:
                lhs, rhs = op.split(", ", 1)
                if lhs in ("eax", "ecx", "edx", "r14d", "rax", "rcx", "rdx", "r14") and (rhs.startswith("0x") or rhs.isdigit()):
                    v = int(rhs, 0)
                    reg_imm[lhs] = v
                    if lhs.startswith("e"):
                        reg_imm["r" + lhs[1:]] = v
                    if lhs == "r14d":
                        reg_imm["r14"] = v
                elif lhs == "rsi" and rhs != "r15":
                    return max(rsi_delta, max_rsp)
            elif mn == "jmp":
                if op.startswith("0x"):
                    cur = int(op, 16)
                    continue
                if "r12 + rbx*8" in op:
                    return rsi_delta
                return max(rsi_delta, max_rsp)
            elif mn.startswith("j") and op.startswith("0x"):
                tgt = int(op, 16)
                prev = insns[addr_to_i[cur] - 1] if addr_to_i[cur] > 0 else None
                if prev and prev.mnemonic == "cmp" and (prev.op_str.startswith("ebx, ") or prev.op_str.startswith("rbx, ")):
                    imm = int(prev.op_str.split(", ")[1], 0)
                    take = (
                        (mn == "je" and op_id == imm)
                        or (mn == "jne" and op_id != imm)
                        or (mn == "ja" and op_id > imm)
                        or (mn == "jae" and op_id >= imm)
                        or (mn == "jb" and op_id < imm)
                        or (mn == "jbe" and op_id <= imm)
                    )
                    if take:
                        cur = tgt
                        continue
            cur = ins.address + ins.size
        return max(rsi_delta, max_rsp)

    op_len = [get_op_len(i) for i in range(VM_NUM_OPCODES)]
    # Verified multi-opcode / saved-rsi / 12B-Vec3 / 16B-imm overrides from 0x03de2550 disassembly
    op_len[50] = 16
    op_len[127] = 5
    op_len[130] = 1
    op_len[236] = 16
    op_len[378] = 2
    op_len[400] = 6
    op_len[459] = 7
    op_len[467] = 0
    op_len[489] = 12
    return op_len, data, sections, funcs


def inspect_native_handler_timers(
    rva: int,
    exe_data: bytes,
    sections: list[tuple[int, int, int, int]],
    funcs: list[tuple[int, int]],
    fstarts: list[int],
    md: Cs,
) -> dict:
    """Inspect a C++ native handler (and 1-hop direct callees) for timer reads & scrThread state writes."""
    def read_rva(a: int, n: int) -> bytes | None:
        for va, vsz, rptr, rsz in sections:
            if va <= a < va + max(vsz, rsz):
                return exe_data[rptr + (a - va) : rptr + (a - va) + n]
        return None

    def scan_fn(fn_rva: int, depth: int, seen: set[int]) -> tuple[set[str], bool, bool]:
        if fn_rva in seen or depth > 2:
            return set(), False, False
        seen.add(fn_rva)
        idx = bisect.bisect_right(fstarts, fn_rva) - 1
        if idx < 0 or not (funcs[idx][0] <= fn_rva < funcs[idx][1]):
            b, e = fn_rva, fn_rva + 0x100
        else:
            b, e = funcs[idx]
        raw = read_rva(b, min(e - b, 0x1200))
        if not raw:
            return set(), False, False
        timers: set[str] = set()
        touches_tls1478 = False
        writes_state10 = False
        callees: list[int] = []
        for ins in md.disasm(raw, b):
            if ins.address >= e:
                break
            if "0x1478]" in ins.op_str:
                touches_tls1478 = True
            if ins.mnemonic == "mov" and "byte ptr [" in ins.op_str and "+ 0x10]," in ins.op_str:
                writes_state10 = True
            m = re.search(r"\[rip ([+-]) (0x[0-9a-f]+)\]", ins.op_str)
            if m:
                tgt = ins.address + ins.size + (1 if m.group(1) == "+" else -1) * int(m.group(2), 16)
                if tgt in TIMER_RVAS:
                    timers.add(TIMER_RVAS[tgt])
            if ins.mnemonic in ("call", "jmp") and ins.op_str.startswith("0x") and depth < 2:
                try:
                    callees.append(int(ins.op_str, 16))
                except ValueError:
                    pass
        for c in callees[:10]:
            st, tl, ws = scan_fn(c, depth + 1, seen)
            timers |= st
            touches_tls1478 |= tl
            writes_state10 |= ws
        return timers, touches_tls1478, writes_state10

    tset, tls, ws = scan_fn(rva, 0, set())
    return {
        "rva": f"0x{rva:08x}",
        "timers": sorted(tset),
        "touches_scrThread_tls1478": tls,
        "writes_state_off10": ws,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--xbox-exe", default=os.environ.get("GTA6_XBOX_ORIG_EXE", "game_scarlett_master.exe"))
    ap.add_argument("--pc-exe", default=r"assets\doomsday.exe")
    ap.add_argument("--live-natives", default=None, help="Optional probe_r67_all4_live.py summary JSON with live native RVA table")
    ap.add_argument("--out-json", default=r"<repo>\build\runs\r67_f14_f16_f17_f18\analysis\r67_scripts_inventory.json")
    args = ap.parse_args()

    t0 = time.perf_counter()
    tfit = Tfit2Context(Path(args.xbox_exe))
    op_len, exe_data, sections, funcs = extract_vm_opcode_lengths(Path(args.pc_exe))
    fstarts = [b for b, _ in funcs]
    md = Cs(CS_ARCH_X86, CS_MODE_64)

    rpfs = [
        ("script.rpf", Path(r"<repo>\assets\script.rpf")),
        ("story000_script.rpf", Path(r"<repo>\assets\pack\story000\story000_script.rpf")),
    ]
    scripts = []
    for label, p in rpfs:
        raw = p.read_bytes()
        extract_ver89_scripts(memoryview(raw), tfit, label, scripts)

    t_dec = time.perf_counter()
    ok_extract = sum(1 for _, b, _ in scripts if b is not None)
    ok_decode = 0
    decode_failures = []
    total_code_bytes = 0
    total_insns = 0
    op_hist: Counter[int] = Counter()
    op138_calls: Counter[tuple[int, int]] = Counter()
    op138_scripts: dict[tuple[int, int], set[int]] = defaultdict(set)
    op139_calls: Counter[tuple[int, int, int]] = Counter()
    op139_scripts: dict[int, set[int]] = defaultdict(set)
    op367_calls: Counter[tuple[int, int]] = Counter()
    op369_calls: Counter[tuple[int, int]] = Counter()
    back_jumps_total = 0
    back_jumps_with_native = 0
    scripts_with_back_jumps = 0
    script_sizes: list[int] = []
    script_insns: list[int] = []
    enter_total = 0
    leave_total = 0

    # Branch opcodes with signed 4-byte or 1-byte relative offset in [rsp+0x30]:
    # op156: J s32, op157: J s8, op159..196: conditional Jcc s32/s8
    J_S32_OPS = {156, 159, 161, 162, 165, 169, 173, 174, 179, 180, 185, 186, 191, 192}
    J_S8_OPS = {157, 160}

    for sidx, (loc, blob, meta) in enumerate(scripts):
        if blob is None:
            decode_failures.append({"loc": loc, "reason": "extract_failed"})
            continue
        code_ptr = resolve_rsc_ptr(struct.unpack_from("<Q", blob, 0xE8)[0], len(blob))
        code_sz = struct.unpack_from("<I", blob, 0xF8)[0]
        if code_ptr is None or code_ptr + code_sz > len(blob):
            decode_failures.append({"loc": loc, "reason": "bad_code_ptr"})
            continue
        total_code_bytes += code_sz
        script_sizes.append(code_sz)
        code = blob[code_ptr : code_ptr + code_sz]
        pc = 0
        s_insns = 0
        s_back = 0
        bad = False
        # Track recent native call offsets to detect tight back-jump loops containing native calls
        recent_native_pcs: list[int] = []
        while pc + 2 <= code_sz:
            w = struct.unpack_from("<H", code, pc)[0]
            op = (w * VM_OPCODE_MUL) & 0xFFFF
            if op >= VM_NUM_OPCODES:
                decode_failures.append({"loc": loc, "pc": pc, "bad_op": op})
                bad = True
                break
            olen = op_len[op]
            op_hist[op] += 1
            s_insns += 1
            if op == 131 or op == 132:
                enter_total += 1
            elif op in (144, 145, 146):
                leave_total += 1
            elif op == 138 and pc + 4 <= code_sz:
                d = decrypt_operands(code, pc + 2, 2)
                key = (d[1], d[0])  # (table_idx = hi byte, fn_idx = lo byte)
                op138_calls[key] += 1
                op138_scripts[key].add(sidx)
                recent_native_pcs.append(pc)
            elif op == 139 and pc + 8 <= code_sz:
                d = decrypt_operands(code, pc + 2, 6)
                off32 = struct.unpack_from("<I", d, 0)[0]
                argc, retc = d[4], d[5]
                op139_calls[(off32, argc, retc)] += 1
                op139_scripts[off32].add(sidx)
                recent_native_pcs.append(pc)
            elif op == 367 and pc + 4 <= code_sz:
                d = decrypt_operands(code, pc + 2, 2)
                op367_calls[(d[1], d[0])] += 1
            elif op == 369 and pc + 4 <= code_sz:
                d = decrypt_operands(code, pc + 2, 2)
                op369_calls[(d[1], d[0])] += 1
            elif op in J_S32_OPS and pc + 6 <= code_sz:
                d = decrypt_operands(code, pc + 2, 4)
                rel = struct.unpack_from("<i", d, 0)[0]
                if rel < 0:
                    s_back += 1
                    tgt = pc + 2 + rel
                    if recent_native_pcs and recent_native_pcs[-1] >= tgt:
                        back_jumps_with_native += 1
            elif op in J_S8_OPS and pc + 3 <= code_sz:
                d = decrypt_operands(code, pc + 2, 1)
                rel = struct.unpack_from("<b", d, 0)[0]
                if rel < 0:
                    s_back += 1
                    tgt = pc + 2 + rel
                    if recent_native_pcs and recent_native_pcs[-1] >= tgt:
                        back_jumps_with_native += 1
            pc += 2 + olen
        if not bad and pc == code_sz:
            ok_decode += 1
        elif not bad:
            decode_failures.append({"loc": loc, "pc": pc, "code_sz": code_sz, "reason": "tail_mismatch"})
        total_insns += s_insns
        script_insns.append(s_insns)
        back_jumps_total += s_back
        if s_back > 0:
            scripts_with_back_jumps += 1

    # Optionally resolve op138 & op139 native handlers using live RAM dump from probe_r67_all4_live.py
    live_native_analysis = None
    if args.live_natives and Path(args.live_natives).exists():
        ljson = json.loads(Path(args.live_natives).read_text(encoding="utf-8"))
        nt = ljson.get("f14_native_table") or {}
        base_1810 = int(nt.get("direct_base_0x098c1810_rva", "0x0"), 16)
        tbl_map = nt.get("table_handlers", {})  # "t:f" -> "0x..."
        timer_natives = []
        yield_natives = []
        # Check all called op138 (table, fn)
        for (ti, fi), cnt in op138_calls.most_common():
            rva_s = tbl_map.get(f"{ti}:{fi}")
            if not rva_s:
                continue
            rva = int(rva_s, 16)
            info = inspect_native_handler_timers(rva, exe_data, sections, funcs, fstarts, md)
            if info["timers"] or info["writes_state_off10"]:
                rec = {
                    "kind": "op138",
                    "table_idx": ti,
                    "fn_idx": fi,
                    "call_sites": cnt,
                    "scripts": len(op138_scripts[(ti, fi)]),
                    **info,
                }
                if info["timers"]:
                    timer_natives.append(rec)
                if info["writes_state_off10"]:
                    yield_natives.append(rec)
        # Check all called op139 (off32)
        op139_by_off = Counter()
        for (off32, _a, _r), cnt in op139_calls.items():
            op139_by_off[off32] += cnt
        for off32, cnt in op139_by_off.most_common():
            rva = (base_1810 + off32) & 0xFFFFFFFF
            if rva < 0x1000 or rva >= 0x06000000:
                continue
            info = inspect_native_handler_timers(rva, exe_data, sections, funcs, fstarts, md)
            if info["timers"] or info["writes_state_off10"]:
                rec = {
                    "kind": "op139",
                    "off32": f"0x{off32:08x}",
                    "call_sites": cnt,
                    "scripts": len(op139_scripts[off32]),
                    **info,
                }
                if info["timers"]:
                    timer_natives.append(rec)
                if info["writes_state_off10"]:
                    yield_natives.append(rec)
        live_native_analysis = {
            "direct_base_rva": f"0x{base_1810:08x}",
            "live_table_entries_loaded": len(tbl_map),
            "timer_natives_found": len(timer_natives),
            "yield_state_writers_found": len(yield_natives),
            "timer_natives": timer_natives,
            "yield_natives": yield_natives,
        }

    # Also check op139 directly assuming base_1810 == 0 (i.e. off32 is already an RVA!)
    op139_by_off = Counter()
    for (off32, _a, _r), cnt in op139_calls.items():
        op139_by_off[off32] += cnt
    op139_rva_matches_pdata = 0
    for off32 in op139_by_off:
        idx = bisect.bisect_right(fstarts, off32) - 1
        if idx >= 0 and funcs[idx][0] == off32:
            op139_rva_matches_pdata += 1

    # If op139 off32 directly matches .pdata function starts, inspect ALL unique op139 targets offline right now!
    offline_op139_timers = []
    offline_op139_yields = []
    if op139_by_off and op139_rva_matches_pdata >= max(1, int(0.5 * len(op139_by_off))):
        for off32, cnt in op139_by_off.most_common():
            info = inspect_native_handler_timers(off32, exe_data, sections, funcs, fstarts, md)
            if info["timers"]:
                offline_op139_timers.append({
                    "off32": f"0x{off32:08x}",
                    "call_sites": cnt,
                    "scripts": len(op139_scripts[off32]),
                    **info,
                })
            if info["writes_state_off10"]:
                offline_op139_yields.append({
                    "off32": f"0x{off32:08x}",
                    "call_sites": cnt,
                    "scripts": len(op139_scripts[off32]),
                    **info,
                })

    summary = {
        "elapsed_sec": round(time.perf_counter() - t0, 3),
        "decrypt_sec": round(t_dec - t0, 3),
        "scripts_total": len(scripts),
        "scripts_extracted": ok_extract,
        "scripts_decoded_exact": ok_decode,
        "decode_failures": decode_failures[:20],
        "total_code_bytes": total_code_bytes,
        "total_instructions": total_insns,
        "enter_functions_total": enter_total,
        "leave_returns_total": leave_total,
        "unique_opcodes_used": len(op_hist),
        "vm_total_opcodes": VM_NUM_OPCODES,
        "script_code_bytes_min_med_max": [
            min(script_sizes) if script_sizes else 0,
            sorted(script_sizes)[len(script_sizes) // 2] if script_sizes else 0,
            max(script_sizes) if script_sizes else 0,
        ],
        "op138_invoke_native_total_sites": sum(op138_calls.values()),
        "op138_unique_targets": len(op138_calls),
        "op138_top30": [
            {"table": t, "fn": f, "sites": c, "scripts": len(op138_scripts[(t, f)])}
            for (t, f), c in op138_calls.most_common(30)
        ],
        "op139_direct_native_total_sites": sum(op139_calls.values()),
        "op139_unique_offsets": len(op139_by_off),
        "op139_exact_pdata_start_matches": op139_rva_matches_pdata,
        "op139_top30": [
            {"off32": f"0x{o:08x}", "sites": c, "scripts": len(op139_scripts[o])}
            for o, c in op139_by_off.most_common(30)
        ],
        "op367_total_sites": sum(op367_calls.values()),
        "op369_total_sites": sum(op369_calls.values()),
        "backward_jumps_total": back_jumps_total,
        "backward_jumps_with_native": back_jumps_with_native,
        "scripts_with_backward_jumps": scripts_with_back_jumps,
        "top25_opcodes": [{"op": op, "count": c} for op, c in op_hist.most_common(25)],
        "offline_op139_timer_natives": offline_op139_timers,
        "offline_op139_yield_natives": offline_op139_yields,
        "live_native_analysis": live_native_analysis,
    }

    out_p = Path(args.out_json)
    out_p.parent.mkdir(parents=True, exist_ok=True)
    out_p.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(
        f"[audit_r67_scripts] {ok_decode}/{len(scripts)} scripts decoded EXACTLY "
        f"({total_code_bytes:,} B, {total_insns:,} insns, {enter_total:,} funcs) in {summary['elapsed_sec']}s; "
        f"op138={summary['op138_invoke_native_total_sites']:,} ({summary['op138_unique_targets']} uniq), "
        f"op139={summary['op139_direct_native_total_sites']:,} ({summary['op139_unique_offsets']} uniq, pdata_match={op139_rva_matches_pdata}); "
        f"offline_op139_timers={len(offline_op139_timers)}, offline_op139_yields={len(offline_op139_yields)} -> {out_p}"
    )
    return 0 if ok_decode == len(scripts) else 1


if __name__ == "__main__":
    raise SystemExit(main())
