#!/usr/bin/env python3
"""Round 65: Pure External Read-Only Stack Sampler & Live Telemetry Probe.

ZERO code injection, ZERO hooks, ZERO VEH, ZERO page-guard traps, ZERO DLL/EXE edits.
Uses ONLY Win32 ReadProcessMemory + OpenThread/GetThreadTimes/SuspendThread/GetThreadContext
from an external Python process to collect:
  1. Per-thread CPU stack samples (active-CPU threads only via GetThreadTimes delta;
     unwound via PE .pdata RUNTIME_FUNCTION table + stack scan CALL validation) across
     all F-05 / F-06 / F-07 / F-09 / P2-F04 / P2-F08 target RVAs and their caller trees.
  2. Live 60 Hz ReadProcessMemory telemetry of all R65 target state:
     - fwTimer (main_ms, main_seq, dt_game, dt_game_ms, inv_dt, sys_ms, sys_seq)
     - F-07 globals: [0x07649c4c] smoothed_dt, [0x068afbb8] scale, [0x06c6fa48..50] preset bounds
     - F-06 ECS comp3 ([0x0abbeee8]+0x30/0x38): active ped dt (+0x54) histogram & <1/60 clamp rate
     - F-09a ECS comp2c ([0x0abbeee8]+0x2c0/0x2c8): [+0x14], [+0x40], [+0x44], [+0x48] & Δseq
     - F-09c SwissTable (0x0a04ec30 + 0x10e090): cap [0x0a15ccb0], count [0x0a15ccb4], Δseq histogram
     - F-09d lock-free ring (0x07c2e010..28, cnt 0x07c2e45c) & ECS comp2 [+0x27c+0x10]: depth & max Δseq
     - F-09e pool ([0x092dcda8]) & [0x06c291a4] next_ms: active count & real poll cadence
"""
from __future__ import annotations

import argparse
import bisect
from collections import Counter, defaultdict
import ctypes
from ctypes import wintypes
import json
import math
import struct
import time
from pathlib import Path

PROCESS_VM_READ = 0x0010
PROCESS_QUERY_INFORMATION = 0x0400
THREAD_SUSPEND_RESUME = 0x0002
THREAD_GET_CONTEXT = 0x0008
THREAD_QUERY_INFORMATION = 0x0040
TH32CS_SNAPPROCESS = 0x00000002
TH32CS_SNAPTHREAD = 0x00000004
TH32CS_SNAPMODULE = 0x00000008
TH32CS_SNAPMODULE32 = 0x00000010
CONTEXT_AMD64 = 0x00100000
CONTEXT_CONTROL = CONTEXT_AMD64 | 0x0001
CONTEXT_INTEGER = CONTEXT_AMD64 | 0x0002
STILL_ACTIVE = 259

# Verified RVAs in locked assets/gta6pc.exe
RVA_FWTIMER_MAIN_MS = 0x0ABBEF40
RVA_FWTIMER_MAIN_SEQ = 0x0ABBEF44
RVA_FWTIMER_DT_GAME = 0x0ABBEF4C
RVA_FWTIMER_DT_GAME_MS = 0x0ABBEF50
RVA_FWTIMER_INV_DT = 0x0ABBEF54
RVA_FWTIMER_SYS_MS = 0x0A943788
RVA_FWTIMER_SYS_SEQ = 0x0A94378C

RVA_F07_SMOOTHED_DT = 0x07649C4C
RVA_F07_SCALE = 0x068AFBB8
RVA_F07_LO_DT = 0x06C6FA48
RVA_F07_HI_DT = 0x06C6FA4C
RVA_F07_HI_SCALE = 0x06C6FA50

RVA_ECS_STRIDE = 0x0ABBEECC      # u32 components per entity
RVA_ECS_INDICES = 0x0ABBEED8     # u16*
RVA_ECS_MGR = 0x0ABBEEE8         # ptr to table of (base_ptr, elem_size) pairs
RVA_PED_POOL = 0x0ABB6918        # fwPool*

RVA_F09C_BASE = 0x0A04EC30       # SwissTable at +0x10e090
RVA_F09C_CAP = 0x0A15CCB0        # u32 group count
RVA_F09C_CNT = 0x0A15CCB4        # u32 active entries
RVA_F09C_LAST_SEQ = 0x0A15DFE8   # u32

RVA_F09D_CAP = 0x07C2E010        # u32
RVA_F09D_RD = 0x07C2E014         # u32
RVA_F09D_WR = 0x07C2E018         # u32
RVA_F09D_ENQ_TOT = 0x07C2E45C    # u32

RVA_F09E_POOL_PTR = 0x092DCDA8   # fwPool*
RVA_F09E_NEXT_MS = 0x06C291A4    # u32
RVA_F09E_INTERVAL_MS = 0x092DCDF0

# Tracked function table (name -> start_rva)
WATCH_FUNCS: dict[int, str] = {
    # F-05
    0x002D1A50: "F05_target_0x002d1a50",
    0x002D0B80: "F05_caller_turret_0x002d0b80",
    0x002D5460: "F05_caller_part_0x002d5460",
    0x002D5B00: "F05_sibling_prismatic_0x002d5b00",
    0x0250BA20: "F05_caller_sync_0x0250ba20",
    # F-06
    0x00B74DD0: "F06_target_0x00b74dd0",
    0x00B74AE0: "F06_hub_0x00b74ae0",
    0x00B74BE0: "F06_sub_0x00b74be0",
    0x00B74C70: "F06_sub_timer_0x00b74c70",
    0x00B75570: "F06_sub_0x00b75570",
    0x00B76020: "F06_sub_0x00b76020",
    0x00B77200: "F06_sub_0x00b77200",
    0x00B78390: "F06_sub_0x00b78390",
    0x0547E340: "F06_top_0x0547e340",
    0x0547DC20: "F06_top2_0x0547dc20",
    0x00C29630: "F06_top3_0x00c29630",
    0x00C29200: "F06_top4_0x00c29200",
    0x03C9AB60: "F06_vtable_0x03c9ab60",
    0x00485C60: "F06_vtable_0x00485c60",
    # F-07
    0x0257F820: "F07_target_0x0257f820",
    0x0500F790: "F07_reader_timeslice_0x0500f790",
    0x007CE7D0: "F07_caller_0x007ce7d0",
    0x021E5160: "F07_fg_0x021e5160",
    # F-09a
    0x05902910: "F09a_target_0x05902910",
    0x059028D0: "F09a_sibling_0x059028d0",
    0x01C18960: "F09a_caller_0x01c18960",
    0x009E51B0: "F09a_parent_0x009e51b0",
    0x009E4C70: "F09a_vtable_0x009e4c70",
    0x056C5250: "F09a_other_reader_0x056c5250",
    # F-09b
    0x031B23C0: "F09b_target_0x031b23c0",
    0x031B24B0: "F09b_timeout_0x031b24b0",
    0x031B2600: "F09b_sibling_0x031b2600",
    0x03C83540: "F09b_caller_0x03c83540",
    # F-09c
    0x04A71E70: "F09c_target_0x04a71e70",
    0x04A73730: "F09c_evict_0x04a73730",
    0x02139FE0: "F09c_insert_0x02139fe0",
    0x04A6D7E0: "F09c_update_0x04a6d7e0",
    # F-09d
    0x013070E0: "F09d_target_0x013070e0",
    0x01306B90: "F09d_dispatch_0x01306b90",
    0x01306FE0: "F09d_consume_0x01306fe0",
    0x0054B070: "F09d_work_0x0054b070",
    0x01544CE0: "F09d_enq_0x01544ce0",
    0x01544D60: "F09d_ring_push_0x01544d60",
    # F-09e
    0x01636520: "F09e_target_0x01636520",
    0x01636760: "F09e_item_0x01636760",
    0x01636BB0: "F09e_sub_0x01636bb0",
    0x01637160: "F09e_sub2_0x01637160",
    # P2 F-04 / F-08
    0x01FE49B0: "P2_F04_target_0x01fe49b0",
    0x008D0E60: "P2_F04_caller_0x008d0e60",
    0x0380C710: "P2_F08_target_0x0380c710",
    0x01ABA480: "P2_F08_caller_0x01aba480",
}

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.POINTER(ctypes.c_ulong)),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", wintypes.LONG),
        ("dwFlags", wintypes.DWORD),
        ("szExeFile", wintypes.WCHAR * 260),
    ]


class THREADENTRY32(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ThreadID", wintypes.DWORD),
        ("th32OwnerProcessID", wintypes.DWORD),
        ("tpBasePri", wintypes.LONG),
        ("tpDeltaPri", wintypes.LONG),
        ("dwFlags", wintypes.DWORD),
    ]


class MODULEENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("th32ModuleID", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("GlblcntUsage", wintypes.DWORD),
        ("ProccntUsage", wintypes.DWORD),
        ("modBaseAddr", ctypes.c_void_p),
        ("modBaseSize", wintypes.DWORD),
        ("hModule", wintypes.HMODULE),
        ("szModule", wintypes.WCHAR * 256),
        ("szExePath", wintypes.WCHAR * 260),
    ]


class FILETIME(ctypes.Structure):
    _fields_ = [("dwLowDateTime", wintypes.DWORD), ("dwHighDateTime", wintypes.DWORD)]


# Minimal 16-byte aligned AMD64 CONTEXT (size 1232 bytes)
class CONTEXT64(ctypes.Structure):
    _fields_ = [
        ("P1Home", ctypes.c_uint64), ("P2Home", ctypes.c_uint64),
        ("P3Home", ctypes.c_uint64), ("P4Home", ctypes.c_uint64),
        ("P5Home", ctypes.c_uint64), ("P6Home", ctypes.c_uint64),
        ("ContextFlags", ctypes.c_uint32), ("MxCsr", ctypes.c_uint32),
        ("SegCs", ctypes.c_uint16), ("SegDs", ctypes.c_uint16),
        ("SegEs", ctypes.c_uint16), ("SegFs", ctypes.c_uint16),
        ("SegGs", ctypes.c_uint16), ("SegSs", ctypes.c_uint16),
        ("EFlags", ctypes.c_uint32),
        ("Dr0", ctypes.c_uint64), ("Dr1", ctypes.c_uint64),
        ("Dr2", ctypes.c_uint64), ("Dr3", ctypes.c_uint64),
        ("Dr6", ctypes.c_uint64), ("Dr7", ctypes.c_uint64),
        ("Rax", ctypes.c_uint64), ("Rcx", ctypes.c_uint64),
        ("Rdx", ctypes.c_uint64), ("Rbx", ctypes.c_uint64),
        ("Rsp", ctypes.c_uint64), ("Rbp", ctypes.c_uint64),
        ("Rsi", ctypes.c_uint64), ("Rdi", ctypes.c_uint64),
        ("R8", ctypes.c_uint64), ("R9", ctypes.c_uint64),
        ("R10", ctypes.c_uint64), ("R11", ctypes.c_uint64),
        ("R12", ctypes.c_uint64), ("R13", ctypes.c_uint64),
        ("R14", ctypes.c_uint64), ("R15", ctypes.c_uint64),
        ("Rip", ctypes.c_uint64),
        ("_rest", ctypes.c_uint8 * (1232 - 0x100)),
    ]


kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
kernel32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32FirstW.restype = wintypes.BOOL
kernel32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32NextW.restype = wintypes.BOOL
kernel32.Thread32First.argtypes = [wintypes.HANDLE, ctypes.POINTER(THREADENTRY32)]
kernel32.Thread32First.restype = wintypes.BOOL
kernel32.Thread32Next.argtypes = [wintypes.HANDLE, ctypes.POINTER(THREADENTRY32)]
kernel32.Thread32Next.restype = wintypes.BOOL
kernel32.Module32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(MODULEENTRY32W)]
kernel32.Module32FirstW.restype = wintypes.BOOL
kernel32.Module32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(MODULEENTRY32W)]
kernel32.Module32NextW.restype = wintypes.BOOL
kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.OpenProcess.restype = wintypes.HANDLE
kernel32.OpenThread.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.OpenThread.restype = wintypes.HANDLE
kernel32.SuspendThread.argtypes = [wintypes.HANDLE]
kernel32.SuspendThread.restype = wintypes.DWORD
kernel32.ResumeThread.argtypes = [wintypes.HANDLE]
kernel32.ResumeThread.restype = wintypes.DWORD
kernel32.GetThreadContext.argtypes = [wintypes.HANDLE, ctypes.c_void_p]
kernel32.GetThreadContext.restype = wintypes.BOOL
kernel32.GetThreadTimes.argtypes = [
    wintypes.HANDLE,
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME),
]
kernel32.GetThreadTimes.restype = wintypes.BOOL
kernel32.ReadProcessMemory.argtypes = [
    wintypes.HANDLE, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_size_t)
]
kernel32.ReadProcessMemory.restype = wintypes.BOOL
kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
kernel32.GetExitCodeProcess.restype = wintypes.BOOL
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CloseHandle.restype = wintypes.BOOL


def load_pe_pdata(exe_path: Path):
    """Parse .text bounds + .pdata RUNTIME_FUNCTION table from PE file for fast RVA->func lookup."""
    data = exe_path.read_bytes()
    pe_off = struct.unpack_from("<I", data, 0x3C)[0]
    nsec = struct.unpack_from("<H", data, pe_off + 6)[0]
    opt_sz = struct.unpack_from("<H", data, pe_off + 20)[0]
    sec_off = pe_off + 24 + opt_sz
    text_va = text_end = 0
    text_raw = b""
    pdata_raw = b""
    for i in range(nsec):
        o = sec_off + i * 40
        name = data[o : o + 8].rstrip(b"\x00").decode("ascii", "ignore")
        vsize, va, rsize, rptr = struct.unpack_from("<IIII", data, o + 8)
        if name == ".text":
            text_va = va
            text_end = va + vsize
            text_raw = data[rptr : rptr + rsize]
        elif name == ".pdata":
            pdata_raw = data[rptr : rptr + min(rsize, vsize)]
    fn_starts: list[int] = []
    fn_ends: list[int] = []
    for i in range(0, len(pdata_raw) - 11, 12):
        b_va, e_va, _ = struct.unpack_from("<III", pdata_raw, i)
        if b_va and e_va > b_va:
            fn_starts.append(b_va)
            fn_ends.append(e_va)
    return text_va, text_end, text_raw, fn_starts, fn_ends


def is_call_return_site(text_va: int, text_raw: bytes, ret_rva: int) -> bool:
    """Fast heuristic check: verify bytes right before ret_rva match an x86-64 CALL instruction."""
    off = ret_rva - text_va
    if off < 7 or off >= len(text_raw):
        return False
    # rel32 call: E8 xx xx xx xx (5 bytes)
    if text_raw[off - 5] == 0xE8:
        return True
    # indirect call FF /2 (2..7 bytes)
    for back in (2, 3, 4, 5, 6, 7):
        if text_raw[off - back] == 0xFF and ((text_raw[off - back + 1] >> 3) & 7) == 2:
            return True
    return False


def find_process(exe_name: str) -> int | None:
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap in (0, wintypes.HANDLE(-1).value, -1):
        return None
    try:
        pe = PROCESSENTRY32W()
        pe.dwSize = ctypes.sizeof(PROCESSENTRY32W)
        if not kernel32.Process32FirstW(snap, ctypes.byref(pe)):
            return None
        target = exe_name.lower()
        while True:
            if pe.szExeFile.lower() == target:
                return int(pe.th32ProcessID)
            if not kernel32.Process32NextW(snap, ctypes.byref(pe)):
                break
    finally:
        kernel32.CloseHandle(snap)
    return None


def find_module_base(pid: int, mod_name: str) -> tuple[int, int] | None:
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
    if snap in (0, wintypes.HANDLE(-1).value, -1):
        return None
    try:
        me = MODULEENTRY32W()
        me.dwSize = ctypes.sizeof(MODULEENTRY32W)
        if not kernel32.Module32FirstW(snap, ctypes.byref(me)):
            return None
        target = mod_name.lower()
        while True:
            if me.szModule.lower() == target:
                return int(me.modBaseAddr), int(me.modBaseSize)
            if not kernel32.Module32NextW(snap, ctypes.byref(me)):
                break
    finally:
        kernel32.CloseHandle(snap)
    return None


def enum_process_threads(pid: int) -> list[int]:
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)
    if snap in (0, wintypes.HANDLE(-1).value, -1):
        return []
    tids: list[int] = []
    try:
        te = THREADENTRY32()
        te.dwSize = ctypes.sizeof(THREADENTRY32)
        if kernel32.Thread32First(snap, ctypes.byref(te)):
            while True:
                if te.th32OwnerProcessID == pid:
                    tids.append(int(te.th32ThreadID))
                if not kernel32.Thread32Next(snap, ctypes.byref(te)):
                    break
    finally:
        kernel32.CloseHandle(snap)
    return tids


def rpm_bytes(hproc: int, addr: int, size: int) -> bytes | None:
    if addr < 0x10000 or size <= 0:
        return None
    buf = ctypes.create_string_buffer(size)
    nread = ctypes.c_size_t(0)
    ok = kernel32.ReadProcessMemory(hproc, ctypes.c_void_p(addr), buf, size, ctypes.byref(nread))
    if not ok or nread.value != size:
        return None
    return buf.raw


def rpm_u32(hproc: int, addr: int) -> int | None:
    b = rpm_bytes(hproc, addr, 4)
    return struct.unpack("<I", b)[0] if b else None


def rpm_u64(hproc: int, addr: int) -> int | None:
    b = rpm_bytes(hproc, addr, 8)
    return struct.unpack("<Q", b)[0] if b else None


def rpm_f32(hproc: int, addr: int) -> float | None:
    b = rpm_bytes(hproc, addr, 4)
    return struct.unpack("<f", b)[0] if b else None


def ft_to_u64(ft: FILETIME) -> int:
    return (int(ft.dwHighDateTime) << 32) | int(ft.dwLowDateTime)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", default=r"assets\doomsday.exe")
    ap.add_argument("--out", required=True)
    ap.add_argument("--summary", required=True)
    ap.add_argument("--wait-sec", type=float, default=120.0)
    ap.add_argument("--max-sec", type=float, default=240.0)
    ap.add_argument("--hz", type=float, default=60.0)
    ap.add_argument("--stack-hz", type=float, default=100.0)
    args = ap.parse_args()

    text_va, text_end, text_raw, fn_starts, fn_ends = load_pe_pdata(Path(args.exe))

    def rva_to_func(rva: int) -> int:
        i = bisect.bisect_right(fn_starts, rva) - 1
        if 0 <= i < len(fn_starts) and fn_starts[i] <= rva < fn_ends[i]:
            return fn_starts[i]
        # Leaf function fallback (exact match against known leaf targets)
        for ws in WATCH_FUNCS:
            if ws <= rva < ws + 0x100:
                return ws
        return rva & ~0xF

    # Wait for gta6pc.exe
    t_wait0 = time.perf_counter()
    pid = None
    mod_info = None
    while time.perf_counter() - t_wait0 < args.wait_sec:
        pid = find_process("gta6pc.exe")
        if pid is not None:
            mod_info = find_module_base(pid, "gta6pc.exe")
            if mod_info is not None:
                break
        time.sleep(0.1)
    if pid is None or mod_info is None:
        print("[probe_r65_live] gta6pc.exe not found before wait timeout")
        return 1

    base, mod_sz = mod_info
    hproc = kernel32.OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, False, pid)
    if not hproc:
        print(f"[probe_r65_live] OpenProcess failed pid={pid}")
        return 1

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    sum_path = Path(args.summary)
    sum_path.parent.mkdir(parents=True, exist_ok=True)

    # Pre-allocated 16-byte aligned CONTEXT64 buffer
    raw_ctx = ctypes.create_string_buffer(ctypes.sizeof(CONTEXT64) + 32)
    ctx_addr = (ctypes.addressof(raw_ctx) + 15) & ~15
    ctx = CONTEXT64.from_address(ctx_addr)

    thread_handles: dict[int, int] = {}
    prev_cpu: dict[int, int] = {}
    last_tid_refresh = 0.0

    # Stack sample counters
    total_stack_ticks = 0
    total_active_thread_samples = 0
    leaf_func_hits: Counter[int] = Counter()
    incl_func_hits: Counter[int] = Counter()
    watch_stacks: dict[str, Counter[str]] = defaultdict(Counter)
    watch_hits_leaf: Counter[str] = Counter()
    watch_hits_incl: Counter[str] = Counter()

    # Live telemetry accumulators
    t_start = time.perf_counter()
    first_3d_t: float | None = None
    first_3d_seq: int | None = None
    first_3d_ms: int | None = None
    last_seq: int | None = None
    last_ms: int | None = None
    last_t: float = t_start

    f06_dt_samples: list[float] = []
    f06_lt_1_60 = 0
    f06_total_ped_reads = 0
    f06_zero_dt = 0
    f07_smoothed_vals: list[float] = []
    f07_scale_vals: list[float] = []
    f07_bounds: tuple[float, float, float] | None = None

    f09a_flag40_cnt = 0
    f09a_lt300_cnt = 0
    f09a_dseq_vals: list[int] = []

    f09c_active_max = 0
    f09c_active_samples: list[int] = []
    f09c_dseq_max = 0

    f09d_enq_first: int | None = None
    f09d_enq_last: int | None = None
    f09d_depth_max = 0
    f09d_dseq_max = 0
    f09d_ge32_hits = 0
    f09d_nonzero_27c = 0

    f09e_next_ms_changes = 0
    f09e_prev_next_ms: int | None = None
    f09e_active_max = 0
    f09e_interval_ms: int | None = None

    mem_dt = 1.0 / max(args.hz, 1.0)
    stk_dt = 1.0 / max(args.stack_hz, 1.0)
    next_mem_t = t_start
    next_stk_t = t_start
    mem_samples = 0

    try:
        with out_path.open("w", encoding="utf-8") as fout:
            while True:
                now = time.perf_counter()
                if now - t_start >= args.max_sec:
                    break
                ec = wintypes.DWORD(0)
                if not kernel32.GetExitCodeProcess(hproc, ctypes.byref(ec)) or ec.value != STILL_ACTIVE:
                    break

                # Refresh thread list every 1.0s
                if now - last_tid_refresh >= 1.0:
                    last_tid_refresh = now
                    cur_tids = set(enum_process_threads(pid))
                    for tid in list(thread_handles.keys()):
                        if tid not in cur_tids:
                            kernel32.CloseHandle(thread_handles.pop(tid))
                            prev_cpu.pop(tid, None)
                    for tid in cur_tids:
                        if tid not in thread_handles:
                            ht = kernel32.OpenThread(
                                THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                                False,
                                tid,
                            )
                            if ht:
                                thread_handles[tid] = ht

                # A) Stack sampling on CPU-active threads only (zero-perturbation)
                if now >= next_stk_t:
                    next_stk_t = now + stk_dt
                    total_stack_ticks += 1
                    ft_c, ft_e, ft_k, ft_u = FILETIME(), FILETIME(), FILETIME(), FILETIME()
                    for tid, ht in list(thread_handles.items()):
                        if not kernel32.GetThreadTimes(
                            ht, ctypes.byref(ft_c), ctypes.byref(ft_e), ctypes.byref(ft_k), ctypes.byref(ft_u)
                        ):
                            continue
                        cpu_tot = ft_to_u64(ft_k) + ft_to_u64(ft_u)
                        old = prev_cpu.get(tid)
                        prev_cpu[tid] = cpu_tot
                        if old is None or cpu_tot <= old:
                            continue  # Thread did 0 CPU work since last tick -> do NOT suspend!

                        susp = kernel32.SuspendThread(ht)
                        if susp == 0xFFFFFFFF:
                            continue
                        rip = rsp = 0
                        stk_raw = None
                        try:
                            ctx.ContextFlags = CONTEXT_CONTROL
                            if kernel32.GetThreadContext(ht, ctypes.c_void_p(ctx_addr)):
                                rip = int(ctx.Rip)
                                rsp = int(ctx.Rsp)
                                if rsp >= 0x10000:
                                    stk_raw = rpm_bytes(hproc, rsp, 1536)
                        finally:
                            kernel32.ResumeThread(ht)

                        if rip == 0:
                            continue
                        total_active_thread_samples += 1
                        frames: list[int] = []
                        if base + text_va <= rip < base + text_end:
                            f0 = rva_to_func(rip - base)
                            frames.append(f0)
                            leaf_func_hits[f0] += 1
                        if stk_raw:
                            n8 = len(stk_raw) // 8
                            vals = struct.unpack_from(f"<{n8}Q", stk_raw, 0)
                            for v in vals:
                                if base + text_va <= v < base + text_end:
                                    rva = int(v - base)
                                    if is_call_return_site(text_va, text_raw, rva):
                                        ff = rva_to_func(rva - 1)
                                        if not frames or frames[-1] != ff:
                                            frames.append(ff)
                                            if len(frames) >= 8:
                                                break
                        if not frames:
                            continue
                        seen_in_stack = set()
                        for idx, ff in enumerate(frames):
                            if ff not in seen_in_stack:
                                seen_in_stack.add(ff)
                                incl_func_hits[ff] += 1
                                wname = WATCH_FUNCS.get(ff)
                                if wname is not None:
                                    if idx == 0:
                                        watch_hits_leaf[wname] += 1
                                    watch_hits_incl[wname] += 1
                                    top_chain = " <- ".join(
                                        f"0x{x:08x}" for x in frames[idx : idx + 4]
                                    )
                                    watch_stacks[wname][top_chain] += 1

                # B) 60 Hz ReadProcessMemory telemetry snapshot
                if now >= next_mem_t:
                    next_mem_t = now + mem_dt
                    ft_raw = rpm_bytes(hproc, base + RVA_FWTIMER_MAIN_MS, 24)
                    if not ft_raw:
                        time.sleep(0.005)
                        continue
                    main_ms, main_seq, _unk, dt_game, dt_game_ms, inv_dt = struct.unpack("<III f I f", ft_raw)
                    if main_seq == 0 or not math.isfinite(dt_game) or dt_game <= 0.0:
                        continue
                    if first_3d_t is None and main_seq > 10:
                        first_3d_t = now
                        first_3d_seq = main_seq
                        first_3d_ms = main_ms
                    last_seq = main_seq
                    last_ms = main_ms
                    last_t = now
                    mem_samples += 1

                    # F-07
                    f07_sm = rpm_f32(hproc, base + RVA_F07_SMOOTHED_DT)
                    f07_sc = rpm_f32(hproc, base + RVA_F07_SCALE)
                    if f07_sm is not None and math.isfinite(f07_sm):
                        f07_smoothed_vals.append(f07_sm)
                    if f07_sc is not None and math.isfinite(f07_sc):
                        f07_scale_vals.append(f07_sc)
                    if f07_bounds is None:
                        b_raw = rpm_bytes(hproc, base + RVA_F07_LO_DT, 12)
                        if b_raw:
                            f07_bounds = struct.unpack("<fff", b_raw)

                    # F-09c
                    c_cap = rpm_u32(hproc, base + RVA_F09C_CAP) or 0
                    c_cnt = rpm_u32(hproc, base + RVA_F09C_CNT) or 0
                    if c_cnt > f09c_active_max:
                        f09c_active_max = c_cnt
                    f09c_active_samples.append(c_cnt)
                    if mem_samples % 15 == 1 and 0 < c_cap <= 64 and c_cnt > 0:
                        # Sample SwissTable groups (stride 0x90 each: 16 ctrl bytes + 16*(key,seq))
                        graw = rpm_bytes(hproc, base + RVA_F09C_BASE + 0x10E090, c_cap * 0x90)
                        if graw:
                            for g in range(c_cap):
                                goff = g * 0x90
                                for s in range(16):
                                    if (graw[goff + s] & 0x80) == 0:
                                        eseq = struct.unpack_from("<I", graw, goff + 0x10 + s * 8 + 4)[0]
                                        if eseq <= main_seq:
                                            d = main_seq - eseq
                                            if d > f09c_dseq_max:
                                                f09c_dseq_max = d

                    # F-09d
                    d_raw = rpm_bytes(hproc, base + RVA_F09D_CAP, 12)
                    d_enq = rpm_u32(hproc, base + RVA_F09D_ENQ_TOT)
                    d_depth = 0
                    if d_raw:
                        d_cap, d_rd, d_wr = struct.unpack("<III", d_raw)
                        d_depth = (d_wr - d_rd) & 0xFFFFFFFF
                        if d_depth < 100000 and d_depth > f09d_depth_max:
                            f09d_depth_max = d_depth
                    if d_enq is not None:
                        if f09d_enq_first is None:
                            f09d_enq_first = d_enq
                        f09d_enq_last = d_enq

                    # F-09e
                    e_next = rpm_u32(hproc, base + RVA_F09E_NEXT_MS)
                    if e_next is not None:
                        if f09e_prev_next_ms is not None and e_next != f09e_prev_next_ms:
                            f09e_next_ms_changes += 1
                        f09e_prev_next_ms = e_next
                    if f09e_interval_ms is None:
                        f09e_interval_ms = rpm_u32(hproc, base + RVA_F09E_INTERVAL_MS)
                    e_pool = rpm_u64(hproc, base + RVA_F09E_POOL_PTR)
                    e_act = 0
                    if e_pool:
                        e_act = rpm_u32(hproc, e_pool + 0x10) or 0
                        if e_act > f09e_active_max:
                            f09e_active_max = e_act

                    # ECS comp3 (F-06), comp2 (F-09d), comp2c (F-09a) every 6th sample (~10 Hz)
                    ped_f06_lt60 = 0
                    ped_f06_cnt = 0
                    ped_f06_min = None
                    if mem_samples % 6 == 1:
                        ecs_mgr = rpm_u64(hproc, base + RVA_ECS_MGR)
                        if ecs_mgr:
                            # Read table entries for comp 2 (+0x20), comp 3 (+0x30), comp 0x2c (+0x2c0)
                            c23 = rpm_bytes(hproc, ecs_mgr + 0x20, 32)
                            c2c = rpm_bytes(hproc, ecs_mgr + 0x2C0, 16)
                            if c23:
                                c2_base, c2_stride, c3_base, c3_stride = struct.unpack("<QQQQ", c23)
                                # Scan first 128 comp3 slots for F-06 [+0x54]
                                if c3_base and 0x58 <= c3_stride <= 0x2000:
                                    n_scan = 128
                                    buf3 = rpm_bytes(hproc, c3_base, n_scan * c3_stride)
                                    if buf3:
                                        for k in range(n_scan):
                                            v = struct.unpack_from("<f", buf3, k * c3_stride + 0x54)[0]
                                            if not math.isfinite(v):
                                                continue
                                            if v == 0.0:
                                                f06_zero_dt += 1
                                            elif 0.0001 <= v <= 1.0:
                                                ped_f06_cnt += 1
                                                f06_total_ped_reads += 1
                                                if len(f06_dt_samples) < 50000:
                                                    f06_dt_samples.append(v)
                                                if ped_f06_min is None or v < ped_f06_min:
                                                    ped_f06_min = v
                                                if v < (1.0 / 60.0) - 1e-6:
                                                    ped_f06_lt60 += 1
                                                    f06_lt_1_60 += 1
                                # Scan first 128 comp2 slots for F-09d [+0x10 + 0x27c = +0x28c]
                                if c2_base and 0x2A0 <= c2_stride <= 0x4000:
                                    n_scan2 = 128
                                    buf2 = rpm_bytes(hproc, c2_base, n_scan2 * c2_stride)
                                    if buf2:
                                        for k in range(n_scan2):
                                            ts = struct.unpack_from("<I", buf2, k * c2_stride + 0x28C)[0]
                                            if ts != 0 and ts <= main_seq:
                                                f09d_nonzero_27c += 1
                                                d = main_seq - ts
                                                if d > f09d_dseq_max:
                                                    f09d_dseq_max = d
                                                if d >= 32:
                                                    f09d_ge32_hits += 1
                            if c2c:
                                c2c_base, c2c_stride = struct.unpack("<QQ", c2c)
                                if c2c_base and 0x50 <= c2c_stride <= 0x8000:
                                    n_scan2c = 64
                                    buf2c = rpm_bytes(hproc, c2c_base, n_scan2c * c2c_stride)
                                    if buf2c:
                                        for k in range(n_scan2c):
                                            offk = k * c2c_stride
                                            f14 = struct.unpack_from("<I", buf2c, offk + 0x14)[0]
                                            f18 = struct.unpack_from("<I", buf2c, offk + 0x18)[0]
                                            f40 = buf2c[offk + 0x40]
                                            f48 = struct.unpack_from("<I", buf2c, offk + 0x48)[0]
                                            if f14 == 1 and f18 == 0 and f40 == 1 and f48 > 0 and f48 <= main_seq:
                                                f09a_flag40_cnt += 1
                                                d = main_seq - f48
                                                if len(f09a_dseq_vals) < 10000:
                                                    f09a_dseq_vals.append(d)
                                                if d < 300:
                                                    f09a_lt300_cnt += 1

                    # Compact JSONL row every 6th sample (~10 Hz)
                    if mem_samples % 6 == 1:
                        rec = {
                            "t": round(now - t_start, 3),
                            "main_ms": main_ms,
                            "main_seq": main_seq,
                            "dt_game": round(dt_game, 6),
                            "f07_sm": round(f07_sm, 6) if f07_sm is not None else None,
                            "f07_sc": round(f07_sc, 6) if f07_sc is not None else None,
                            "f06_peds": ped_f06_cnt,
                            "f06_lt60": ped_f06_lt60,
                            "f06_min": round(ped_f06_min, 6) if ped_f06_min is not None else None,
                            "f09c_cnt": c_cnt,
                            "f09d_depth": d_depth,
                            "f09d_enq": d_enq,
                            "f09e_act": e_act,
                            "f09e_next_ms": e_next,
                        }
                        fout.write(json.dumps(rec) + "\n")

                # Sleep lightly until next event
                nxt = min(next_mem_t, next_stk_t)
                rem = nxt - time.perf_counter()
                if rem > 0.0005:
                    time.sleep(min(rem, 0.005))
    finally:
        for ht in thread_handles.values():
            kernel32.CloseHandle(ht)
        kernel32.CloseHandle(hproc)

    wall_3d = max((last_t - first_3d_t) if first_3d_t else (last_t - t_start), 1e-6)
    d_seq_tot = (last_seq - first_3d_seq) if (first_3d_seq is not None and last_seq is not None) else 0
    d_ms_tot = (last_ms - first_3d_ms) if (first_3d_ms is not None and last_ms is not None) else 0

    def pct(arr: list[float], p: float) -> float | None:
        if not arr:
            return None
        s = sorted(arr)
        idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
        return float(s[idx])

    watch_report = {}
    for wname in sorted(set(WATCH_FUNCS.values())):
        lh = int(watch_hits_leaf.get(wname, 0))
        ih = int(watch_hits_incl.get(wname, 0))
        if lh or ih:
            watch_report[wname] = {
                "leaf_hits": lh,
                "incl_hits": ih,
                "incl_hits_per_sec": round(ih / wall_3d, 3),
                "top_stacks": watch_stacks[wname].most_common(5),
            }

    summary = {
        "pid": pid,
        "base": hex(base),
        "wall_3d_sec": round(wall_3d, 3),
        "frames_3d": d_seq_tot,
        "game_ms_3d": d_ms_tot,
        "avg_fps_3d": round(d_seq_tot / wall_3d, 2) if d_seq_tot > 0 else 0.0,
        "mem_samples": mem_samples,
        "stack_sampling": {
            "total_ticks": total_stack_ticks,
            "active_thread_samples": total_active_thread_samples,
            "unique_leaf_funcs": len(leaf_func_hits),
            "unique_incl_funcs": len(incl_func_hits),
            "top20_incl_funcs": [(f"0x{k:08x}", v) for k, v in incl_func_hits.most_common(20)],
            "watched_hits": watch_report,
        },
        "f06_comp3_dt": {
            "total_ped_reads": f06_total_ped_reads,
            "zero_dt_reads": f06_zero_dt,
            "lt_1_60_reads": f06_lt_1_60,
            "lt_1_60_frac": round(f06_lt_1_60 / f06_total_ped_reads, 4) if f06_total_ped_reads else 0.0,
            "min": round(min(f06_dt_samples), 6) if f06_dt_samples else None,
            "p10": round(pct(f06_dt_samples, 10), 6) if f06_dt_samples else None,
            "p50": round(pct(f06_dt_samples, 50), 6) if f06_dt_samples else None,
            "p90": round(pct(f06_dt_samples, 90), 6) if f06_dt_samples else None,
            "max": round(max(f06_dt_samples), 6) if f06_dt_samples else None,
        },
        "f07_degrader": {
            "preset_bounds_lo_hi_scale": [round(x, 6) for x in f07_bounds] if f07_bounds else None,
            "smoothed_dt_min": round(min(f07_smoothed_vals), 6) if f07_smoothed_vals else None,
            "smoothed_dt_p50": round(pct(f07_smoothed_vals, 50), 6) if f07_smoothed_vals else None,
            "smoothed_dt_max": round(max(f07_smoothed_vals), 6) if f07_smoothed_vals else None,
            "scale_min": round(min(f07_scale_vals), 6) if f07_scale_vals else None,
            "scale_p50": round(pct(f07_scale_vals, 50), 6) if f07_scale_vals else None,
            "scale_max": round(max(f07_scale_vals), 6) if f07_scale_vals else None,
        },
        "f09a_comp2c": {
            "flag40_active_reads": f09a_flag40_cnt,
            "lt_300f_reads": f09a_lt300_cnt,
            "dseq_min": min(f09a_dseq_vals) if f09a_dseq_vals else None,
            "dseq_max": max(f09a_dseq_vals) if f09a_dseq_vals else None,
        },
        "f09c_swisstable": {
            "active_max": f09c_active_max,
            "active_p50": pct([float(x) for x in f09c_active_samples], 50),
            "entry_dseq_max": f09c_dseq_max,
        },
        "f09d_ring": {
            "enq_first": f09d_enq_first,
            "enq_last": f09d_enq_last,
            "enq_delta": (f09d_enq_last - f09d_enq_first) if (f09d_enq_first is not None and f09d_enq_last is not None) else 0,
            "enq_per_sec": round(((f09d_enq_last - f09d_enq_first) / wall_3d), 2) if (f09d_enq_first is not None and f09d_enq_last is not None) else 0.0,
            "depth_max": f09d_depth_max,
            "nonzero_27c_reads": f09d_nonzero_27c,
            "dseq_max": f09d_dseq_max,
            "dseq_ge32_hits": f09d_ge32_hits,
        },
        "f09e_pool": {
            "active_max": f09e_active_max,
            "interval_ms": f09e_interval_ms,
            "next_ms_updates": f09e_next_ms_changes,
            "updates_per_sec": round(f09e_next_ms_changes / wall_3d, 2),
        },
    }
    sum_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(f"[probe_r65_live] Done: wall_3d={wall_3d:.2f}s frames={d_seq_tot} ({summary['avg_fps_3d']} fps) stk_smp={total_active_thread_samples} watched={len(watch_report)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
