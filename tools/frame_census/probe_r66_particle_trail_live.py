#!/usr/bin/env python3
"""Round 66: Pure External Read-Only Live Probe for F-13 (GPU Particles) & F-10 (TrailMap).

ZERO code injection, ZERO hooks, ZERO VEH, ZERO page-guard traps, ZERO DLL/EXE edits.
Uses ONLY Win32 ReadProcessMemory + OpenThread/GetThreadTimes/SuspendThread/GetThreadContext
on CPU-active threads from an external Python process to capture:

  1. Timers:
     - fwTimer (0x0abbef40..0x0abbef54): main_ms, main_seq, dt_game, dt_game_ms, inv_dt
     - sysTimer (0x0a943788..0x0a943794): sys_ms, sys_seq, sys_dt
     - trailmap unscaled timer (0x0a958358..0x0a95836c): tm_ms, tm_seq, tm_dt, tm_dt_ms, tm_inv_dt

  2. F-13 (GpuParticleUpdate / GpuParticleEmit / ptxu_Dampening):
     - [0x0a92d650] active_emitter_cnt, [0x0a92d654] max_emitter_cnt_hwm
     - [0x0a92c450] 2 x 512 u32 per-emitter live particle counts (total, nonzero emitters, top emitters)
     - [0x0a92d468] -> 512 x 1420B (0x58c) GPU emitter structs:
         +0x224 (+548) t_accum, +0x228 (+552) dt, +0x244 (+580) seed,
         +0x258 (+600) flags, +0x268 (+616) param, +0x27c..+0x284 (+636..+644) damp.xyz
     - [0x0856f190] global air-resistance density multiplier

  3. F-10 (trailmapCompute — snow / mud / sand / grass indentation fade):
     - [0x0877e010] 16 x 64B (0x400) live GPU material table (mat[+0, +4, +8 decay, +16, +44, +52 scale, +60 blur4])
     - [0x0877e410] fade_step[16], [0x0877e450] fade_rem[16]
     - [0x091884f8]+0x318 -> 16 x 0x90B raw material tuning configs (T_fade=+0x44, fade_en=+0x48, blur4=+0x50, gauss=+0x54, scale=+0x60)
     - TrailMap runtime masks & flags: 0x09588ae0 (active_mat_mask), 0x09588ae8 (fade_mat_mask), 0x09588aec (flags),
       0x09188500/14/18/20 (surface masks), 0x097df834 (pp_idx), 0x097df854 (weather_accum), 0x0877e490/94 (tex_res)

  4. Active-CPU stack sampler (100 Hz) across all F-13 & F-10 functions.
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
STILL_ACTIVE = 259

# Verified RVAs in locked assets/gta6pc.exe (R65/R66)
RVA_FWTIMER_MAIN_MS = 0x0ABBEF40
RVA_FWTIMER_MAIN_SEQ = 0x0ABBEF44
RVA_FWTIMER_DT_GAME = 0x0ABBEF4C
RVA_FWTIMER_DT_GAME_MS = 0x0ABBEF50
RVA_FWTIMER_INV_DT = 0x0ABBEF54

RVA_SYSTIMER_MS = 0x0A943788
RVA_SYSTIMER_SEQ = 0x0A94378C
RVA_SYSTIMER_DT = 0x0A943794

RVA_TMTIMER_MS = 0x0A958358
RVA_TMTIMER_SEQ = 0x0A95835C
RVA_TMTIMER_DT = 0x0A958364
RVA_TMTIMER_DT_MS = 0x0A958368
RVA_TMTIMER_INV_DT = 0x0A95836C

# F-13 GPU Particle RVAs
RVA_F13_PARTICLE_COUNTS = 0x0A92C450   # 2 x 512 u32 (4096 bytes)
RVA_F13_EMITTER_PTR = 0x0A92D468       # ptr -> 512 x 0x58c (1420B) GPU emitter structs
RVA_F13_SLOT_MASK = 0x0A92D500         # 16 x u32 = 512-bit active emitter slot bitmap
RVA_F13_ACTIVE_CNT = 0x0A92D650        # u32 active emitters this frame
RVA_F13_MAX_CNT = 0x0A92D654           # u32 high-water mark
RVA_F13_AIR_DENSITY = 0x0856F190       # f32 global air-resistance density multiplier
EMITTER_STRIDE = 0x58C                 # 1420 bytes

# F-10 TrailMap RVAs
RVA_F10_MAT_BUF = 0x0877E010           # 16 x 64B (0x400) live GPU material table
RVA_F10_FADE_STEP = 0x0877E410         # 16 x f32 quantized fade_step (multiples of 0.0001)
RVA_F10_FADE_REM = 0x0877E450          # 16 x f32 fade remainder (< 0.0001)
RVA_F10_RES_LOW = 0x0877E490           # u32 persistent TrailMap res (2048)
RVA_F10_RES_HIGH = 0x0877E494          # u32 final TrailMap res (4096)
RVA_F10_CFG_MGR = 0x091884F8           # ptr -> +0x318 -> (arr_ptr, u16 count), stride 0x90
RVA_F10_SURF_MASK_0 = 0x09188500       # u32
RVA_F10_SURF_MASK_14 = 0x09188514      # u32
RVA_F10_SURF_MASK_18 = 0x09188518      # u32
RVA_F10_SURF_MASK_20 = 0x09188520      # u32
RVA_F10_ACTIVE_MASK = 0x09588AE0       # u32 bitmask of active materials in world tile
RVA_F10_FADE_MASK = 0x09588AE8         # u32 bitmask of materials with fade/blur active
RVA_F10_FLAGS = 0x09588AEC             # u8
RVA_F10_PP_IDX = 0x097DF834            # u32 ping-pong buffer index
RVA_F10_LAST_MASK = 0x097DF84C         # u32
RVA_F10_WEATHER_ACCUM = 0x097DF854     # f32
RVA_F10_RAIN_RATE = 0x0AB46244         # f32

WATCH_FUNCS: dict[int, str] = {
    # F-13 GPU & CPU Particles
    0x00264220: "F13_GpuEmitterUpdatePack_0x00264220",
    0x00673090: "F13_CpuEmitCountCalc_0x00673090",
    0x0500C5C0: "F13_PackEmitterHead_0x0500c5c0",
    0x04F8F410: "F13_PackEmitterBehaviors_0x04f8f410",
    0x04F8F8A0: "F13_BehaviorPackLoop_0x04f8f8a0",
    0x055A41E0: "F13_ptxuDampening_GpuPack_0x055a41e0",
    0x04F94AD0: "F13_ptxuDampening_CpuUpdate_0x04f94ad0",
    0x04F94970: "F13_ptxuDampening_CpuLoop_0x04f94970",
    0x04E73830: "F13_GpuParticleSubmit_0x04e73830",
    0x04FD7840: "F13_GpuParticleRender_0x04fd7840",
    0x00A8C1E0: "F13_GpuEmitterBeginFrame_0x00a8c1e0",
    0x04ADAD50: "F13_EmitterTickHub_0x04adad50",
    0x05125940: "F13_EmitterTickRun_0x05125940",
    0x0006F5B0: "F13_EmitterTickCaller_0x0006f5b0",
    # F-10 TrailMap
    0x015D6110: "F10_TrailMapMasterCompute_0x015d6110",
    0x015D5FF0: "F10_TrailMapComputeWrap_0x015d5ff0",
    0x035BC4C0: "F10_DepthBlurMasked_0x035bc4c0",
    0x035BD590: "F10_ProcessRendered_0x035bd590",
    0x035C0F10: "F10_BlitBlurCombineFade_0x035c0f10",
    0x035BFD40: "F10_Mipmap4567_0x035bfd40",
    0x035BE430: "F10_DrawDeformers_0x035be430",
    0x02032CA0: "F10_UploadMatBuf_0x02032ca0",
    0x02032DC0: "F10_BindTileTargets_0x02032dc0",
    0x05457090: "F10_UpdateFadeStep_0x05457090",
    0x050ECC40: "F10_BuildMatTable_0x050ecc40",
    0x0544FA40: "F10_UpdateActiveMasks_0x0544fa40",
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
    wintypes.HANDLE, ctypes.POINTER(FILETIME), ctypes.POINTER(FILETIME),
    ctypes.POINTER(FILETIME), ctypes.POINTER(FILETIME),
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
    off = ret_rva - text_va
    if off < 7 or off >= len(text_raw):
        return False
    if text_raw[off - 5] == 0xE8:
        return True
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


def rpm_u8(hproc: int, addr: int) -> int | None:
    b = rpm_bytes(hproc, addr, 1)
    return b[0] if b else None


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


def read_f10_raw_configs(hproc: int, base: int) -> list[dict] | None:
    mgr = rpm_u64(hproc, base + RVA_F10_CFG_MGR)
    if not mgr or mgr < 0x10000:
        return None
    vec_ptr = rpm_u64(hproc, mgr + 0x318)
    if not vec_ptr or vec_ptr < 0x10000:
        return None
    hdr = rpm_bytes(hproc, vec_ptr, 16)
    if not hdr:
        return None
    arr_ptr, cnt = struct.unpack_from("<QH", hdr, 0)
    if not arr_ptr or arr_ptr < 0x10000 or cnt == 0 or cnt > 64:
        return None
    n_read = max(cnt, 16)
    raw = rpm_bytes(hproc, arr_ptr, n_read * 0x90)
    if not raw:
        return None
    cfgs = []
    for i in range(16):
        off = (i if i < cnt else 15) * 0x90
        if off + 0x90 > len(raw):
            break
        t_fade = struct.unpack_from("<f", raw, off + 0x44)[0]
        fade_en = raw[off + 0x48]
        blur_off = struct.unpack_from("<f", raw, off + 0x4C)[0]
        blur4 = struct.unpack_from("<f", raw, off + 0x50)[0]
        gauss = struct.unpack_from("<f", raw, off + 0x54)[0]
        f58 = struct.unpack_from("<f", raw, off + 0x58)[0]
        b5c = raw[off + 0x5C]
        b5d = raw[off + 0x5D]
        scale60 = struct.unpack_from("<f", raw, off + 0x60)[0]
        f78 = struct.unpack_from("<f", raw, off + 0x78)[0]
        f7c = struct.unpack_from("<f", raw, off + 0x7C)[0]
        head_u32 = list(struct.unpack_from("<10I", raw, off))
        head_hex = [f"0x{x:08x}" for x in head_u32]
        # Also try reading potential C-string ptr at +0x00 or +0x08 or +0x10 or inline ASCII
        mat_name = None
        for ptr_off in (0x00, 0x08, 0x10, 0x18, 0x20):
            cand = struct.unpack_from("<Q", raw, off + ptr_off)[0]
            if 0x100000000 <= cand < 0x7FFFFFFFFFFF:
                sb = rpm_bytes(hproc, cand, 48)
                if sb:
                    z = sb.split(b"\x00", 1)[0]
                    if 3 <= len(z) <= 44 and all(32 <= c < 127 for c in z):
                        mat_name = f"@{ptr_off:#x}:{z.decode('ascii')}"
                        break
        cfgs.append({
            "idx": i,
            "cnt_in_table": cnt,
            "head_u32": head_hex,
            "mat_name": mat_name,
            "T_fade_s": round(t_fade, 6) if math.isfinite(t_fade) else None,
            "fade_en": int(fade_en),
            "blur_off_4c": round(blur_off, 6) if math.isfinite(blur_off) else None,
            "blur4_50": round(blur4, 6) if math.isfinite(blur4) else None,
            "gauss_54": round(gauss, 6) if math.isfinite(gauss) else None,
            "f58": round(f58, 6) if math.isfinite(f58) else None,
            "sqrt_flag_5c": int(b5c),
            "flag_5d": int(b5d),
            "scale_60": round(scale60, 6) if math.isfinite(scale60) else None,
            "f78": round(f78, 6) if math.isfinite(f78) else None,
            "f7c": round(f7c, 6) if math.isfinite(f7c) else None,
        })
    return cfgs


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
        for ws in WATCH_FUNCS:
            if ws <= rva < ws + 0x100:
                return ws
        return rva & ~0xF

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
        print("[probe_r66] gta6pc.exe not found before wait timeout")
        return 1

    base, mod_sz = mod_info
    hproc = kernel32.OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, False, pid)
    if not hproc:
        print(f"[probe_r66] OpenProcess failed pid={pid}")
        return 1

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    sum_path = Path(args.summary)
    sum_path.parent.mkdir(parents=True, exist_ok=True)

    raw_ctx = ctypes.create_string_buffer(ctypes.sizeof(CONTEXT64) + 32)
    ctx_addr = (ctypes.addressof(raw_ctx) + 15) & ~15
    ctx = CONTEXT64.from_address(ctx_addr)

    thread_handles: dict[int, int] = {}
    prev_cpu: dict[int, int] = {}
    last_tid_refresh = 0.0

    # Stack sampling stats
    total_stack_ticks = 0
    total_active_thread_samples = 0
    watch_hits_leaf: Counter[str] = Counter()
    watch_hits_incl: Counter[str] = Counter()
    watch_stacks: dict[str, Counter[str]] = defaultdict(Counter)

    # Telemetry stats
    t_start = time.perf_counter()
    mem_dt = 1.0 / max(args.hz, 1.0)
    stk_dt = 1.0 / max(args.stack_hz, 1.0)
    next_mem_t = t_start
    next_stk_t = t_start
    mem_samples = 0

    f10_raw_cfgs_snapshot: list[dict] | None = None
    f10_mat_table_last: list[dict] | None = None
    f10_fade_step_samples: list[list[float]] = [[] for _ in range(16)]
    f10_decay_mult_samples: list[list[float]] = [[] for _ in range(16)]
    f10_active_masks_seen: Counter[int] = Counter()
    f10_fade_masks_seen: Counter[int] = Counter()
    f10_surf_masks: dict[str, int] = {}
    f10_res_pair: tuple[int, int] | None = None
    f10_tm_dt_vals: list[float] = []
    f10_dt_game_vals: list[float] = []
    f10_weather_accum_first: float | None = None
    f10_weather_accum_last: float | None = None

    f13_active_cnt_vals: list[int] = []
    f13_total_particles_b0: list[int] = []
    f13_total_particles_b1: list[int] = []
    f13_valid_particles_b0: list[int] = []
    f13_valid_particles_b1: list[int] = []
    f13_sentinel_slots_b0: list[int] = []
    f13_nonzero_emitters_b0: list[int] = []
    f13_slot_peak_counts: dict[int, int] = {}
    f13_emitter_dt_vals: list[float] = []
    f13_emitter_dt_minus_game: list[float] = []
    f13_damp_nonzero_vals: list[float] = []
    f13_damp_emitter_ratio_vals: list[float] = []
    f13_air_density_vals: list[float] = []
    f13_seed_peak_particles: dict[int, int] = {}
    f13_seed_damp: dict[int, tuple[float, float, float]] = {}
    f13_last_em_ptr = 0
    f13_em_ptr_live_hits = 0
    f13_em_ptr_cached_hits = 0
    f13_slot_mask_popcnt_vals: list[int] = []

    try:
        with out_path.open("w", encoding="utf-8") as fout:
            while True:
                now = time.perf_counter()
                if now - t_start >= args.max_sec:
                    break
                ec = wintypes.DWORD(0)
                if not kernel32.GetExitCodeProcess(hproc, ctypes.byref(ec)) or ec.value != STILL_ACTIVE:
                    break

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

                # A) Active-CPU-only stack sampling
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
                            continue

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
                            frames.append(rva_to_func(rip - base))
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
                                            if len(frames) >= 10:
                                                break
                        if not frames:
                            continue
                        seen = set()
                        for idx, ff in enumerate(frames):
                            if ff not in seen:
                                seen.add(ff)
                                wname = WATCH_FUNCS.get(ff)
                                if wname is not None:
                                    if idx == 0:
                                        watch_hits_leaf[wname] += 1
                                    watch_hits_incl[wname] += 1
                                    top_chain = " <- ".join(f"0x{x:08x}" for x in frames[idx : idx + 5])
                                    watch_stacks[wname][top_chain] += 1

                # B) 60 Hz ReadProcessMemory telemetry for F-13 & F-10
                if now >= next_mem_t:
                    next_mem_t = now + mem_dt
                    mem_samples += 1
                    t_rel = now - t_start

                    fw_raw = rpm_bytes(hproc, base + RVA_FWTIMER_MAIN_MS, 24)
                    if not fw_raw:
                        time.sleep(0.002)
                        continue
                    main_ms, main_seq, _, dt_game, dt_game_ms, inv_dt = struct.unpack("<IIIfIf", fw_raw)
                    tm_raw = rpm_bytes(hproc, base + RVA_TMTIMER_MS, 24)
                    tm_ms, tm_seq, _, tm_dt, tm_dt_ms, tm_inv_dt = (
                        struct.unpack("<IIIfIf", tm_raw) if tm_raw else (0, 0, 0, 0.0, 0, 0.0)
                    )
                    sys_raw = rpm_bytes(hproc, base + RVA_SYSTIMER_MS, 16)
                    sys_ms, sys_seq, _, sys_dt = struct.unpack("<IIIf", sys_raw) if sys_raw else (0, 0, 0, 0.0)

                    if 0.0 < dt_game < 0.25:
                        f10_dt_game_vals.append(dt_game)
                    if 0.0 < tm_dt < 0.25:
                        f10_tm_dt_vals.append(tm_dt)

                    # ---- F-13 GPU Particle telemetry ----
                    act_cnt = rpm_u32(hproc, base + RVA_F13_ACTIVE_CNT) or 0
                    max_cnt = rpm_u32(hproc, base + RVA_F13_MAX_CNT) or 0
                    air_dens = rpm_f32(hproc, base + RVA_F13_AIR_DENSITY)
                    if air_dens is not None and math.isfinite(air_dens):
                        f13_air_density_vals.append(air_dens)

                    pc_raw = rpm_bytes(hproc, base + RVA_F13_PARTICLE_COUNTS, 4096)
                    tot_b0 = tot_b1 = nz_b0 = nz_b1 = 0
                    val_b0 = val_b1 = sent_b0 = b0_slot0 = b0_rest = 0
                    b0_counts = b1_counts = ()
                    if pc_raw:
                        b0_counts = struct.unpack_from("<512I", pc_raw, 0)
                        b1_counts = struct.unpack_from("<512I", pc_raw, 2048)
                        tot_b0 = sum(b0_counts)
                        tot_b1 = sum(b1_counts)
                        # Filter out 0xFFFFFFFF (-1) sentinel slots when computing valid particle sums
                        b0_slot0 = b0_counts[0] if b0_counts[0] < 0x80000000 else 0
                        b0_rest = sum(c for c in b0_counts[1:] if 0 < c < 0x80000000)
                        val_b0 = b0_slot0 + b0_rest
                        val_b1 = sum(c for c in b1_counts if 0 < c < 0x80000000)
                        sent_b0 = sum(1 for c in b0_counts if c >= 0x80000000)
                        nz_b0 = sum(1 for c in b0_counts if 0 < c < 0x80000000)
                        nz_b1 = sum(1 for c in b1_counts if 0 < c < 0x80000000)
                        for si, c in enumerate(b0_counts):
                            if 0 < c < 0x80000000 and c > f13_slot_peak_counts.get(si, 0):
                                f13_slot_peak_counts[si] = c

                    if act_cnt > 0 or val_b0 > 0 or val_b1 > 0:
                        f13_active_cnt_vals.append(act_cnt)
                        f13_total_particles_b0.append(tot_b0)
                        f13_total_particles_b1.append(tot_b1)
                        f13_valid_particles_b0.append(val_b0)
                        f13_valid_particles_b1.append(val_b1)
                        f13_sentinel_slots_b0.append(sent_b0)
                        f13_nonzero_emitters_b0.append(nz_b0)

                    em_ptr_now = rpm_u64(hproc, base + RVA_F13_EMITTER_PTR) or 0
                    if em_ptr_now >= 0x10000:
                        f13_last_em_ptr = em_ptr_now
                        f13_em_ptr_live_hits += 1
                    elif f13_last_em_ptr >= 0x10000:
                        f13_em_ptr_cached_hits += 1
                    em_ptr = em_ptr_now if em_ptr_now >= 0x10000 else f13_last_em_ptr

                    mask_raw = rpm_bytes(hproc, base + RVA_F13_SLOT_MASK, 64)
                    active_slots: list[int] = []
                    if mask_raw:
                        mwords = struct.unpack("<16I", mask_raw)
                        for w_i, mw in enumerate(mwords):
                            if mw:
                                for b_i in range(32):
                                    if (mw >> b_i) & 1:
                                        active_slots.append(w_i * 32 + b_i)
                    f13_slot_mask_popcnt_vals.append(len(active_slots))
                    # Also include any slot with nonzero particle counts in b0/b1
                    slot_set = set(active_slots)
                    for idx in range(512):
                        if (idx < len(b0_counts) and b0_counts[idx] > 0) or (idx < len(b1_counts) and b1_counts[idx] > 0):
                            slot_set.add(idx)

                    em_dt_list: list[float] = []
                    em_damp_nz = 0
                    em_damp_max = 0.0
                    em_scanned = 0
                    if em_ptr >= 0x10000 and slot_set:
                        for idx in sorted(slot_set):
                            # Read bytes [+0x224..+0x288] (100 bytes) of this emitter slot!
                            chunk = rpm_bytes(hproc, em_ptr + idx * EMITTER_STRIDE + 0x224, 0x64)
                            if not chunk:
                                continue
                            t_acc, em_dt = struct.unpack_from("<ff", chunk, 0x00)
                            seed = struct.unpack_from("<I", chunk, 0x20)[0]
                            dx, dy, dz = struct.unpack_from("<fff", chunk, 0x58)
                            c0 = b0_counts[idx] if idx < len(b0_counts) and b0_counts[idx] < 0x80000000 else 0
                            c1 = b1_counts[idx] if idx < len(b1_counts) and b1_counts[idx] < 0x80000000 else 0
                            pcnt = max(c0, c1)
                            if not (math.isfinite(em_dt) and 0.0 <= em_dt < 0.5):
                                continue
                            if em_dt > 0.0 or pcnt > 0:
                                em_scanned += 1
                                if em_dt > 0.0:
                                    em_dt_list.append(em_dt)
                                    f13_emitter_dt_vals.append(em_dt)
                                    if 0.0 < dt_game < 0.25:
                                        f13_emitter_dt_minus_game.append(em_dt - dt_game)
                                if all(math.isfinite(v) for v in (dx, dy, dz)):
                                    dm = max(abs(dx), abs(dy), abs(dz))
                                    if 1e-6 < dm < 1e4:
                                        em_damp_nz += 1
                                        if dm > em_damp_max:
                                            em_damp_max = dm
                                        f13_damp_nonzero_vals.append(dm)
                                        if seed != 0:
                                            f13_seed_damp[seed] = (round(dx, 5), round(dy, 5), round(dz, 5))
                                if seed != 0 and pcnt > f13_seed_peak_particles.get(seed, 0):
                                    f13_seed_peak_particles[seed] = pcnt
                    if em_scanned > 0:
                        f13_damp_emitter_ratio_vals.append(em_damp_nz / em_scanned)

                    # ---- F-10 TrailMap telemetry ----
                    if f10_raw_cfgs_snapshot is None and main_seq > 10:
                        f10_raw_cfgs_snapshot = read_f10_raw_configs(hproc, base)

                    mat_raw = rpm_bytes(hproc, base + RVA_F10_MAT_BUF, 16 * 64)
                    step_raw = rpm_bytes(hproc, base + RVA_F10_FADE_STEP, 64)
                    rem_raw = rpm_bytes(hproc, base + RVA_F10_FADE_REM, 64)
                    tm_act_mask = rpm_u32(hproc, base + RVA_F10_ACTIVE_MASK) or 0
                    tm_fade_mask = rpm_u32(hproc, base + RVA_F10_FADE_MASK) or 0
                    tm_flags = rpm_u8(hproc, base + RVA_F10_FLAGS) or 0
                    tm_pp = rpm_u32(hproc, base + RVA_F10_PP_IDX) or 0
                    tm_wacc = rpm_f32(hproc, base + RVA_F10_WEATHER_ACCUM)
                    if tm_wacc is not None and math.isfinite(tm_wacc):
                        if f10_weather_accum_first is None:
                            f10_weather_accum_first = tm_wacc
                        f10_weather_accum_last = tm_wacc
                    if f10_res_pair is None:
                        rl = rpm_u32(hproc, base + RVA_F10_RES_LOW) or 0
                        rh = rpm_u32(hproc, base + RVA_F10_RES_HIGH) or 0
                        if rl > 0 or rh > 0:
                            f10_res_pair = (rl, rh)
                    if main_seq > 10:
                        sm_now = {
                            "0x09188500": rpm_u32(hproc, base + RVA_F10_SURF_MASK_0) or 0,
                            "0x09188514": rpm_u32(hproc, base + RVA_F10_SURF_MASK_14) or 0,
                            "0x09188518": rpm_u32(hproc, base + RVA_F10_SURF_MASK_18) or 0,
                            "0x09188520": rpm_u32(hproc, base + RVA_F10_SURF_MASK_20) or 0,
                        }
                        if any(v != 0 for v in sm_now.values()) or not f10_surf_masks:
                            f10_surf_masks = sm_now

                    f10_active_masks_seen[tm_act_mask] += 1
                    f10_fade_masks_seen[tm_fade_mask] += 1

                    steps = struct.unpack("<16f", step_raw) if step_raw else (0.0,) * 16
                    rems = struct.unpack("<16f", rem_raw) if rem_raw else (0.0,) * 16
                    decays = []
                    mat_snap = []
                    if mat_raw:
                        for i in range(16):
                            o = i * 64
                            u00 = struct.unpack_from("<I", mat_raw, o + 0x00)[0]
                            f00, f04, f08, f0c = struct.unpack_from("<ffff", mat_raw, o + 0x00)
                            u10 = struct.unpack_from("<I", mat_raw, o + 0x10)[0]
                            f2c = struct.unpack_from("<f", mat_raw, o + 0x2C)[0]
                            f34 = struct.unpack_from("<f", mat_raw, o + 0x34)[0]
                            u38 = struct.unpack_from("<I", mat_raw, o + 0x38)[0]
                            f3c = struct.unpack_from("<f", mat_raw, o + 0x3C)[0]
                            decays.append(f08)
                            if math.isfinite(steps[i]):
                                f10_fade_step_samples[i].append(steps[i])
                            if math.isfinite(f08):
                                f10_decay_mult_samples[i].append(f08)
                            mat_snap.append({
                                "i": i, "u00": f"0x{u00:08x}",
                                "off04_gauss": round(f04, 6) if math.isfinite(f04) else None,
                                "off08_decay": round(f08, 7) if math.isfinite(f08) else None,
                                "off10_sqrt": u10,
                                "off2c_slope": round(f2c, 6) if math.isfinite(f2c) else None,
                                "off34_scale": round(f34, 6) if math.isfinite(f34) else None,
                                "off38_flag": u38,
                                "off3c_blur4": round(f3c, 6) if math.isfinite(f3c) else None,
                            })
                        f10_mat_table_last = mat_snap

                    rec = {
                        "t": round(t_rel, 4),
                        "main_ms": main_ms,
                        "main_seq": main_seq,
                        "dt_game": round(dt_game, 6),
                        "sys_seq": sys_seq,
                        "tm_ms": tm_ms,
                        "tm_seq": tm_seq,
                        "tm_dt": round(tm_dt, 6),
                        "f13": {
                            "act_em": act_cnt,
                            "max_em": max_cnt,
                            "tot_b0": tot_b0,
                            "tot_b1": tot_b1,
                            "val_b0": val_b0,
                            "val_b1": val_b1,
                            "b0_slot0": b0_slot0,
                            "b0_rest": b0_rest,
                            "sent_b0": sent_b0,
                            "nz_b0": nz_b0,
                            "nz_b1": nz_b1,
                            "em_dt_mean": round(sum(em_dt_list) / len(em_dt_list), 6) if em_dt_list else None,
                            "em_damp_nz": em_damp_nz,
                            "em_damp_max": round(em_damp_max, 5),
                            "air_dens": round(air_dens, 5) if air_dens is not None and math.isfinite(air_dens) else None,
                        },
                        "f10": {
                            "act_mask": f"0x{tm_act_mask:08x}",
                            "fade_mask": f"0x{tm_fade_mask:08x}",
                            "flags": tm_flags,
                            "pp": tm_pp,
                            "wacc": round(tm_wacc, 6) if tm_wacc is not None and math.isfinite(tm_wacc) else None,
                            "steps_nz": {i: round(steps[i], 6) for i in range(16) if steps[i] > 0.0},
                            "rems_nz": {i: round(rems[i], 7) for i in range(16) if rems[i] > 0.0},
                            "decays_lt1": {i: round(decays[i], 6) for i in range(len(decays)) if 0.0 < decays[i] < 1.0},
                        },
                    }
                    fout.write(json.dumps(rec) + "\n")

                sleep_t = min(next_mem_t, next_stk_t) - time.perf_counter()
                if sleep_t > 0.001:
                    time.sleep(min(sleep_t, 0.005))
    finally:
        for ht in thread_handles.values():
            kernel32.CloseHandle(ht)
        kernel32.CloseHandle(hproc)

    def summarize_floats(vals: list[float]) -> dict | None:
        if not vals:
            return None
        s = sorted(vals)
        n = len(s)
        return {
            "n": n,
            "mean": round(sum(s) / n, 7),
            "min": round(s[0], 7),
            "p10": round(s[int(0.10 * (n - 1))], 7),
            "p50": round(s[int(0.50 * (n - 1))], 7),
            "p90": round(s[int(0.90 * (n - 1))], 7),
            "max": round(s[-1], 7),
        }

    f10_per_mat = []
    for i in range(16):
        st = f10_fade_step_samples[i]
        dc = f10_decay_mult_samples[i]
        nz_st = [x for x in st if x > 0.0]
        f10_per_mat.append({
            "idx": i,
            "fade_step_all": summarize_floats(st),
            "fade_step_nz_cnt": len(nz_st),
            "fade_step_nz_frac": round(len(nz_st) / len(st), 4) if st else 0.0,
            "fade_step_nz_stats": summarize_floats(nz_st),
            "decay_mult_stats": summarize_floats(dc),
        })

    top_seeds = sorted(f13_seed_peak_particles.items(), key=lambda kv: -kv[1])[:25]
    summary = {
        "pid": pid,
        "base": f"0x{base:x}",
        "elapsed_sec": round(time.perf_counter() - t_start, 3),
        "mem_samples": mem_samples,
        "stack_ticks": total_stack_ticks,
        "active_thread_samples": total_active_thread_samples,
        "timers": {
            "dt_game": summarize_floats(f10_dt_game_vals),
            "tm_dt_0x0a958364": summarize_floats(f10_tm_dt_vals),
        },
        "watch_hits_leaf": dict(watch_hits_leaf),
        "watch_hits_incl": dict(watch_hits_incl),
        "watch_top_stacks": {k: dict(v.most_common(6)) for k, v in watch_stacks.items()},
        "f13": {
            "em_ptr_live_hits": f13_em_ptr_live_hits,
            "em_ptr_cached_hits": f13_em_ptr_cached_hits,
            "slot_mask_popcnt": summarize_floats([float(x) for x in f13_slot_mask_popcnt_vals]),
            "active_emitter_cnt": summarize_floats([float(x) for x in f13_active_cnt_vals]),
            "total_particles_b0": summarize_floats([float(x) for x in f13_total_particles_b0]),
            "total_particles_b1": summarize_floats([float(x) for x in f13_total_particles_b1]),
            "valid_particles_b0": summarize_floats([float(x) for x in f13_valid_particles_b0]),
            "valid_particles_b1": summarize_floats([float(x) for x in f13_valid_particles_b1]),
            "sentinel_slots_b0": summarize_floats([float(x) for x in f13_sentinel_slots_b0]),
            "nonzero_emitters_b0": summarize_floats([float(x) for x in f13_nonzero_emitters_b0]),
            "top_slots_peak": sorted(
                [{"slot": s, "peak_b0": p} for s, p in f13_slot_peak_counts.items()],
                key=lambda d: -d["peak_b0"],
            )[:15],
            "emitter_dt_off552": summarize_floats(f13_emitter_dt_vals),
            "emitter_dt_minus_dt_game": summarize_floats(f13_emitter_dt_minus_game),
            "damp_nonzero_off636": summarize_floats(f13_damp_nonzero_vals),
            "damp_emitter_fraction": summarize_floats(f13_damp_emitter_ratio_vals),
            "air_density_0x0856f190": summarize_floats(f13_air_density_vals),
            "unique_seeds_with_damp": len(f13_seed_damp),
            "top_emitter_seeds": [
                {"seed": f"0x{s:08x}", "peak_particles": pk, "damp_xyz": f13_seed_damp.get(s)}
                for s, pk in top_seeds
            ],
            "sample_damped_seeds": [
                {"seed": f"0x{s:08x}", "damp_xyz": d, "peak_particles": f13_seed_peak_particles.get(s, 0)}
                for s, d in sorted(f13_seed_damp.items(), key=lambda kv: -max(abs(x) for x in kv[1]))[:20]
            ],
        },
        "f10": {
            "res_low_high": f10_res_pair,
            "surf_masks": {k: f"0x{v:08x}" for k, v in f10_surf_masks.items()},
            "active_masks_seen": {f"0x{k:08x}": v for k, v in f10_active_masks_seen.most_common(12)},
            "fade_masks_seen": {f"0x{k:08x}": v for k, v in f10_fade_masks_seen.most_common(12)},
            "weather_accum_first": f10_weather_accum_first,
            "weather_accum_last": f10_weather_accum_last,
            "raw_configs_16": f10_raw_cfgs_snapshot,
            "live_gpu_mat_table_last": f10_mat_table_last,
            "per_mat_fade_stats": f10_per_mat,
        },
    }
    sum_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(f"[probe_r66] Done: mem_samples={mem_samples} stk_samples={total_active_thread_samples} -> {sum_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
