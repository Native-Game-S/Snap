"""Exhaustive RIP-relative reference scanner for the 8 RT budget globals.

Scans all executable sections of the read-only Xbox executable
(`<xbox-orig-dir>/game_scarlett_master.exe`), confirms every
candidate instruction via `.pdata` linear disassembly (and backward `CC CC`
alignment scan for leaf functions outside `.pdata`), writes
`docs/native/RT_BUDGET_REFS.tsv`, and prints mandatory self-checks.

Usage:
    python tools/bench/scan_rt_budget_refs.py [exe_path] [out_tsv]
"""

import bisect
import csv
import os
import sys

import capstone
from capstone import CS_AC_READ, CS_AC_WRITE
from capstone.x86 import X86_OP_MEM, X86_REG_RIP
import numpy as np
import pefile

DEFAULT_EXE = r"<xbox-orig-dir>/game_scarlett_master.exe"
DEFAULT_OUT = os.path.join(
    os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
    "docs",
    "native",
    "RT_BUDGET_REFS.tsv",
)

TARGETS = {
    0x084207E0: "配置",
    0x084207F0: "池长",
    0x08420800: "已用",
    0x08420808: "池指针",
    0x0840DB10: "待记",
    0x0840DB20: "失败计数 0",
    0x0840DB28: "失败计数 1",
    0x0840A4F4: "在途计数",
}

EXPECTED_COUNTS = {
    "待记": 23,
    "在途计数": 16,
    "失败计数 0": 11,
    "已用": 11,
    "池指针": 11,
    "池长": 10,
    "配置": 4,
    "失败计数 1": 1,
}

REQUIRED_ADDRS = [
    0x00291FE0,
    0x00293850,
    0x04EE1536,
    0x0503C7CB,
    0x04EE28EF,
    0x00292024,
    0x002191C0,
    0x00BFAFBD,
    0x00BFAFD9,
    0x016F223B,
    0x04EE290D,
    0x02483969,
    0x00BFB0CC,
    0x00BFB481,
]

IMAGE_SCN_MEM_EXECUTE = 0x20000000
IMM_TAIL_KS = (0, 1, 2, 4)


def load_pdata(pe):
    """Parse raw .pdata (Exception Directory) entries as sorted (begin, end) arrays."""
    exc_dir = pe.OPTIONAL_HEADER.DATA_DIRECTORY[3]
    raw = pe.get_data(exc_dir.VirtualAddress, exc_dir.Size)
    count = len(raw) // 12
    arr = np.frombuffer(raw[: count * 12], dtype="<u4").reshape(count, 3)
    begins = arr[:, 0].tolist()
    ends = arr[:, 1].tolist()
    # Ensure sorted by begin address (PE spec guarantees it, sort if not)
    if any(begins[i] > begins[i + 1] for i in range(len(begins) - 1)):
        pairs = sorted(zip(begins, ends))
        begins = [a for a, _ in pairs]
        ends = [b for _, b in pairs]
    return begins, ends


def find_pdata_entry(begins, ends, rva):
    """Return (begin, end) covering rva, or None if outside .pdata."""
    idx = bisect.bisect_right(begins, rva) - 1
    if idx >= 0 and begins[idx] <= rva < ends[idx]:
        return begins[idx], ends[idx]
    return None


def find_candidates_in_section(sec_va, sec_bytes, target_set):
    """Scan every byte offset p in an executable section for signed int32 d
    with p + 4 + k + d in target_set for k in (0, 1, 2, 4)."""
    n = len(sec_bytes)
    target_arr = np.array(sorted(target_set), dtype=np.int64)
    cands = set()
    for off in range(4):
        usable = ((n - off) // 4) * 4
        if usable <= 0:
            continue
        disp = np.frombuffer(sec_bytes[off : off + usable], dtype="<i4").astype(np.int64)
        p = sec_va + off + 4 * np.arange(len(disp), dtype=np.int64)
        base = p + 4 + disp
        for k in IMM_TAIL_KS:
            mask = np.isin(base + k, target_arr)
            if np.any(mask):
                for pos in p[mask].tolist():
                    cands.add(int(pos))
    return sorted(cands)


def classify_access(insn, mem_op):
    """Classify memory operand access into 读 / 写 / 读改写."""
    if insn.mnemonic == "lea":
        # Address load (no memory read/write itself; used to obtain base pointer)
        return "读"
    acc = mem_op.access
    if (acc & CS_AC_READ) and (acc & CS_AC_WRITE):
        return "读改写"
    if acc & CS_AC_WRITE:
        return "写"
    if acc & CS_AC_READ:
        return "读"
    # Fallback by mnemonic if capstone detail access is 0
    mnem = insn.mnemonic.lower()
    if mnem.startswith(("add", "sub", "inc", "dec", "or", "and", "xor", "xchg", "lock")):
        return "读改写"
    if mnem.startswith("mov") and insn.operands and insn.operands[0].type == X86_OP_MEM:
        return "写"
    return "读"


def check_rip_target(insn, target_set):
    """If insn has a RIP-relative memory operand targeting target_set, return (target, mem_op)."""
    for op in insn.operands:
        if op.type == X86_OP_MEM and op.mem.base == X86_REG_RIP:
            target = insn.address + insn.size + op.mem.disp
            if target in target_set:
                return target, op
    return None, None


def disassemble_until_cover(md, code_bytes, start_rva, cand_rva):
    """Linearly disassemble from start_rva and return the instruction covering cand_rva."""
    for insn in md.disasm(code_bytes, start_rva):
        if insn.address <= cand_rva < insn.address + insn.size:
            return insn
        if insn.address > cand_rva:
            break
    return None


def find_leaf_start(sec_va, sec_bytes, cand_rva):
    """Scan backward from cand_rva for CC CC padding and return first byte after it."""
    rel = cand_rva - sec_va
    i = rel
    while i >= 2:
        if sec_bytes[i - 1] == 0xCC and sec_bytes[i - 2] == 0xCC:
            return sec_va + i
        i -= 1
    return sec_va


def format_insn_text(insn):
    return f"{insn.mnemonic} {insn.op_str}".strip()


def scan(exe_path, out_tsv):
    pe = pefile.PE(exe_path, fast_load=True)
    begins, ends = load_pdata(pe)
    md = capstone.Cs(capstone.CS_ARCH_X86, capstone.CS_MODE_64)
    md.detail = True

    exec_secs = []
    for sec in pe.sections:
        if sec.Characteristics & IMAGE_SCN_MEM_EXECUTE:
            vsize = min(sec.Misc_VirtualSize, sec.SizeOfRawData)
            data = sec.get_data()[:vsize]
            exec_secs.append((sec.VirtualAddress, data))

    target_set = set(TARGETS.keys())
    all_candidates = []
    for sec_va, sec_bytes in exec_secs:
        for p in find_candidates_in_section(sec_va, sec_bytes, target_set):
            all_candidates.append((sec_va, sec_bytes, p))

    pdata_confirmed = []
    outside_pdata_records = []
    confirmed_by_addr = {}

    for sec_va, sec_bytes, p in all_candidates:
        entry = find_pdata_entry(begins, ends, p)
        if entry is not None:
            fn_start, fn_end = entry
            off0 = fn_start - sec_va
            off1 = min(len(sec_bytes), fn_end - sec_va)
            insn = disassemble_until_cover(md, sec_bytes[off0:off1], fn_start, p)
            if insn is not None:
                target, mem_op = check_rip_target(insn, target_set)
                if target is not None:
                    rec = {
                        "addr": insn.address,
                        "fn_start": fn_start,
                        "target": target,
                        "target_name": TARGETS[target],
                        "rw": classify_access(insn, mem_op),
                        "text": format_insn_text(insn),
                        "in_pdata": True,
                    }
                    if insn.address not in confirmed_by_addr:
                        confirmed_by_addr[insn.address] = rec
                        pdata_confirmed.append(rec)
        else:
            leaf_start = find_leaf_start(sec_va, sec_bytes, p)
            off0 = leaf_start - sec_va
            off1 = min(len(sec_bytes), (p - sec_va) + 32)
            insn = disassemble_until_cover(md, sec_bytes[off0:off1], leaf_start, p)
            if insn is not None:
                target, mem_op = check_rip_target(insn, target_set)
                if target is not None:
                    rec = {
                        "addr": insn.address,
                        "fn_start": leaf_start,
                        "target": target,
                        "target_name": TARGETS[target],
                        "rw": classify_access(insn, mem_op),
                        "text": format_insn_text(insn),
                        "in_pdata": False,
                    }
                    if insn.address not in confirmed_by_addr:
                        confirmed_by_addr[insn.address] = rec
                    outside_pdata_records.append((p, True, leaf_start, insn, target))
                else:
                    # Compute actual RIP target if any, for diagnostics
                    actual_rip = None
                    for op in insn.operands:
                        if op.type == X86_OP_MEM and op.mem.base == X86_REG_RIP:
                            actual_rip = insn.address + insn.size + op.mem.disp
                            break
                    outside_pdata_records.append((p, False, leaf_start, insn, actual_rip))
            else:
                outside_pdata_records.append((p, False, leaf_start, None, None))

    rows = sorted(confirmed_by_addr.values(), key=lambda r: r["addr"])

    os.makedirs(os.path.dirname(out_tsv), exist_ok=True)
    with open(out_tsv, "w", encoding="utf-8", newline="") as f:
        w = csv.writer(f, delimiter="\t")
        w.writerow(["地址", "所在函数起始", "目标名", "读/写/读改写", "指令文本"])
        for r in rows:
            w.writerow(
                [
                    f"0x{r['addr']:08X}",
                    f"0x{r['fn_start']:08X}",
                    r["target_name"],
                    r["rw"],
                    r["text"],
                ]
            )

    # Self-checks
    print("=== 光追预算全局变量全量引用扫描自检 ===")
    print(f"输入 EXE：{exe_path}")
    print(f"输出 TSV：{out_tsv}")
    print(f"候选总数：{len(all_candidates)}")

    n_pdata = len(pdata_confirmed)
    n_outside = len(outside_pdata_records)
    n_outside_ok = sum(1 for _, ok, _, _, _ in outside_pdata_records if ok)
    n_total = len(rows)

    ok_sc1 = (n_pdata == 86) and (n_outside == 2) and (n_outside_ok == 1) and (n_total == 87)
    print(
        f"自检1 数量核对：.pdata 内确认 {n_pdata}（应为 86），"
        f".pdata 外候选 {n_outside} 个（真 {n_outside_ok} / 假 {n_outside - n_outside_ok}），"
        f"合计 {n_total}（应为 87） -> {'通过' if ok_sc1 else '不通过'}"
    )
    for p, ok, leaf_start, insn, tgt in outside_pdata_records:
        if insn is not None:
            tgt_str = f"0x{tgt:08X}" if tgt is not None else "无"
            print(
                f"  .pdata 外候选 0x{p:08X}（回溯起点 0x{leaf_start:08X}）："
                f"{'真' if ok else '假'} | 实际指令 0x{insn.address:08X} {format_insn_text(insn)}"
                f" | RIP 目标 {tgt_str}"
            )
        else:
            print(
                f"  .pdata 外候选 0x{p:08X}（回溯起点 0x{leaf_start:08X}）：假 | 无法覆盖反汇编"
            )

    # Self-check 2: counts by target
    counts = {name: 0 for name in EXPECTED_COUNTS}
    for r in rows:
        counts[r["target_name"]] = counts.get(r["target_name"], 0) + 1
    ok_sc2 = all(counts.get(k, 0) == v for k, v in EXPECTED_COUNTS.items())
    print(f"自检2 按目标分条数 -> {'通过' if ok_sc2 else '不通过'}")
    for name, exp in EXPECTED_COUNTS.items():
        got = counts.get(name, 0)
        mark = "通过" if got == exp else "不通过"
        print(f"  {name:<8} 实测 {got:>2} / 预期 {exp:>2} ({mark})")

    # Self-check 3: required addresses
    addr_set = {r["addr"] for r in rows}
    missing = [a for a in REQUIRED_ADDRS if a not in addr_set]
    ok_sc3 = len(missing) == 0
    print(
        f"自检3 必含地址（{len(REQUIRED_ADDRS) - len(missing)}/{len(REQUIRED_ADDRS)}）"
        f" -> {'通过' if ok_sc3 else '不通过'}"
    )
    if missing:
        print("  缺失地址：" + ", ".join(f"0x{a:08X}" for a in missing))

    return 0 if (ok_sc1 and ok_sc2 and ok_sc3) else 1


if __name__ == "__main__":
    exe = sys.argv[1] if len(sys.argv) > 1 else DEFAULT_EXE
    out = sys.argv[2] if len(sys.argv) > 2 else DEFAULT_OUT
    sys.exit(scan(exe, out))
