#!/usr/bin/env python3
"""Round 67: Pure External Read-Only Live Probe for F-14, F-16, F-17 & F-18.

ZERO code injection, ZERO hooks, ZERO VEH, ZERO page-guard traps, ZERO DLL/EXE edits.
Uses ONLY Win32 ReadProcessMemory + OpenThread/GetThreadTimes/SuspendThread/GetThreadContext
on CPU-active threads from an external Python process to capture:

  1. Timers:
     - fwTimer  (0x0abbef40..0x0abbef54): main_ms, main_seq, dt_game, dt_game_ms, inv_dt
     - sysTimer (0x0a943788..0x0a943794): sys_ms, sys_seq, sys_dt
     - tmTimer  (0x0a958358..0x0a95836c): tm_ms, tm_seq, tm_dt, tm_dt_ms, tm_inv_dt

  2. F-14 (Script VM — scrThread / CTheScripts / Native Table):
     - One-time live RAM dump of [0x098c1810] (op139 DirectNative base) and [0x098c41e0] (102 x 16B
       namespace native pointer tables) + [0x0abc3cb0] descriptors to resolve all 746 Ver-89 scripts.
     - Per-sample active scrThread array [0x09df7858] / count word [0x09df7860] (active ids, states,
       PC/frame depth, active program hashes).

  3. F-16 (Camera Smoothing / Follow / Shake):
     - Rendered camera 3x4 matrix [0x0a02cf40..0x0a02cf7f] (yaw_deg, pitch_deg, world xyz) + FOV [0x0a02cf88].
     - g_GameplayDirector [0x099fece8]: active camBaseCamera* [+0x238] (vtable RVA), active shakes
       count [+0x244] & array [+0x248] (shake amplitude [+0x30], start_ms [+0x28], envelope [+0x20]
       phase [+0x48] & level [+0x58]).
     - Active camera directors count word [0x0a94d9d8].

  4. F-17 (Vehicle Secondary VFX + Weapon Recoil / Reticle):
     - vfx_proj_decal_trail: GPU dt [0x0ab2b928], live_cnt [0x0ab1a924], active_trails [0x0ab1a5fc].
     - VehicleGlass active count word [0x0aaeb7c0] & bgGlass active count u32 [0x0909ead4].
     - Reticle singleton [0x074f8aa8]: screen XY [+0x3c/+0x40], smoothed recenter XY [+0xb8/+0xbc],
       flags [+0xce/+0xcf], dirty mask [+0x14c], accuracy [+0x164], accuracy range [+0x160].
     - peddirt tuning rates [0x07bb9514..0x07bb9528] (one-time snapshot) + player ped pos [0x0ab56e38].

  5. F-18 (Scaleform MovieView::Advance + fwAnimDirector):
     - fwAnimMgr [0x09e482a0]: smoothed frame ms [+0xc8] (vs 34.4828ms 29fps LOD threshold),
       active anim director count [+0x4c].
     - Scaleform active movie advance & HUD spring activity via 100 Hz active-CPU stack sampling.

  6. Active-CPU stack sampler (100 Hz) across all F-14, F-16, F-17 & F-18 functions.
"""
from __future__ import annotations

import argparse
import bisect
from collections import Counter, defaultdict
import ctypes
from ctypes import wintypes
import json
import math
from pathlib import Path
import struct
import time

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

# Verified RVAs in locked assets/gta6pc.exe (R65/R66/R67)
RVA_FWTIMER_MAIN_MS = 0x0ABBEF40
RVA_SYSTIMER_MS = 0x0A943788
RVA_TMTIMER_MS = 0x0A958358

# F-14 Script VM RVAs
RVA_F14_THREAD_ARR = 0x09DF7858       # scrThread**
RVA_F14_THREAD_CNT = 0x09DF7860       # u16
RVA_F14_DIRECT_BASE = 0x098C1810      # u64 base added to op139 off32
RVA_F14_NATIVE_TBL = 0x098C41E0       # 102 x 16B {u32 cap, u32 cnt, u64 ptr}
RVA_F14_NATIVE_DESC = 0x0ABC3CB0      # 102 x 0x88B {..., +0x28: desc_ptr, +0x30: cnt}
F14_NATIVE_NAMESPACES = 0x66          # 0x660 / 0x10 = 102

# F-16 Camera RVAs
RVA_F16_RENDERED_MAT = 0x0A02CF40     # 4 x vec4 (right, fwd, up, packed_pos)
RVA_F16_CACHED_FOV = 0x0A02CF88       # f32
RVA_F16_DIR_ARR = 0x0A94D9D0          # ptr
RVA_F16_DIR_CNT = 0x0A94D9D8          # u16
RVA_F16_GAMEPLAY_DIR = 0x099FECE8     # camGameplayDirector*

# F-17 Vehicle VFX & Weapon Recoil / Reticle RVAs
RVA_F17_DECAL_GPU_DT = 0x0AB2B928     # f32
RVA_F17_DECAL_LIVE_CNT = 0x0AB1A924   # u32
RVA_F17_DECAL_TRAILS = 0x0AB1A5FC     # u32
RVA_F17_VEHGLASS_CNT = 0x0AAEB7C0     # u16
RVA_F17_BGGLASS_CNT = 0x0909EAD4      # u32
RVA_F17_RETICLE_PTR = 0x074F8AA8      # ptr
RVA_F17_PEDDIRT_RATES = 0x07BB9514    # 6 x f32
RVA_F17_PEDDIRT_POOL = 0x099AB130     # PedDirt pool: +0 base, +8 stride, +0xc cap, +0x28 flags, +0x30 mask
RVA_PLAYER_PED_PTR = 0x0AB56E38       # CPed*

# F-18 fwAnimDirector & Scaleform RVAs
RVA_F18_ANIM_MGR = 0x09E482A0         # +0x4c u32 active_cnt, +0xc8 f32 smoothed_ms

WATCH_FUNCS: dict[int, str] = {
    # F-14 Script VM
    0x029D1780: "F14_CTheScriptsProcess_0x029d1780",
    0x03DE1000: "F14_scrProcess_0x03de1000",
    0x00B7B6B0: "F14_scrRootTreeTick_0x00b7b6b0",
    0x03DEB730: "F14_scrEvtQueueDrain_0x03deb730",
    0x03DE05B0: "F14_scrEvtDispatch_0x03de05b0",
    0x020992B0: "F14_scrEvtInvoke_0x020992b0",
    0x03DE1F10: "F14_scrThreadExecute_0x03de1f10",
    0x03DE2550: "F14_scrThreadRun_0x03de2550",
    0x03DE2250: "F14_InvokeNative_0x03de2250",
    0x03DE0E20: "F14_scrThreadLoop_0x03de0e20",
    # F-16 Camera
    0x0073CD40: "F16_camMgrUpdate_0x0073cd40",
    0x0073CE00: "F16_camDirUpdate_0x0073ce00",
    0x0073D1A0: "F16_camPostUpdate_0x0073d1a0",
    0x04A1FF10: "F16_camSpring3Axis_0x04a1ff10",
    0x04A200E0: "F16_camDampedSpring_0x04a200e0",
    0x04A29090: "F16_camPowfDamp_0x04a29090",
    0x0322C740: "F16_camLookInput_0x0322c740",
    0x00A05460: "F16_camSlewRate_0x00a05460",
    0x00357920: "F16_camEnvelopeUpdate_0x00357920",
    0x04A1DB40: "F16_camEnvTick_0x04a1db40",
    0x0417C860: "F16_camFollow_0x0417c860",
    0x0417ECA0: "F16_camFollow_0x0417eca0",
    0x04182720: "F16_camFollow_0x04182720",
    # F-17 Vehicle VFX & Weapon Recoil/Reticle
    0x039E8D70: "F17_ProjDecalTrailDispatch_0x039e8d70",
    0x0501EA50: "F17_ProjDecalTrailCopyDt_0x0501ea50",
    0x02969620: "F17_PedDirtUpdate_0x02969620",
    0x004E1EC0: "F17_PedDirtLerp_0x004e1ec0",
    0x01FB78F0: "F17_PedDirtWetDry_0x01fb78f0",
    0x03F906E0: "F17_DirtBucketDispatch_0x03f906e0",
    0x03F90970: "F17_DirtBucketSched_0x03f90970",
    0x03F90D20: "F17_DirtBucketStep_0x03f90d20",
    0x00EE11A0: "F17_VehGlassMgr_0x00ee11a0",
    0x054BE170: "F17_bgGlassUpdate_0x054be170",
    0x04BAB2F0: "F17_bgGlassShard_0x04bab2f0",
    0x00B19050: "F17_ReticleUpdate_0x00b19050",
    0x00B19260: "F17_ReticleCompute_0x00b19260",
    0x01F69F10: "F17_sfSetReticleAccuracy_0x01f69f10",
    0x00B1F800: "F17_WpnSpring_0x00b1f800",
    0x035219A0: "F17_WpnFireUpdate_0x035219a0",
    # F-18 Scaleform & fwAnimDirector
    0x00590C90: "F18_GFxMovieAdvance_0x00590c90",
    0x0530D870: "F18_SFMovieAdvanceWrap_0x0530d870",
    0x0530D380: "F18_SFAdvanceLoop_0x0530d380",
    0x02A81170: "F18_SFUpdateMovies_0x02a81170",
    0x00CAB3B0: "F18_SFSubmitAdvance_0x00cab3b0",
    0x00CAB0F0: "F18_SFMgrUpdate_0x00cab0f0",
    0x00CA7280: "F18_SFHudSpring1_0x00ca7280",
    0x00CA7490: "F18_SFHudSpring2_0x00ca7490",
    0x00DE2460: "F18_fwAnimMgrUpdate_0x00de2460",
    0x00DE2490: "F18_fwAnimSmoothMs_0x00de2490",
    0x00DE2780: "F18_fwAnimDispatch_0x00de2780",
    0x004B07D0: "F18_fwAnimLodCheck_0x004b07d0",
    0x052B9690: "F18_fwAnimDirUpdate_0x052b9690",
    0x052BA880: "F18_fwAnimDirSub_0x052ba880",
    0x004B1080: "F18_fwAnimDirLeaf_0x004b1080",
    0x02BE2530: "F18_fwAnimWorker_0x02be2530",
}

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)


class PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD), ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD), ("th32DefaultHeapID", ctypes.POINTER(ctypes.c_ulong)),
        ("th32ModuleID", wintypes.DWORD), ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD), ("pcPriClassBase", wintypes.LONG),
        ("dwFlags", wintypes.DWORD), ("szExeFile", wintypes.WCHAR * 260),
    ]


class THREADENTRY32(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD), ("cntUsage", wintypes.DWORD),
        ("th32ThreadID", wintypes.DWORD), ("th32OwnerProcessID", wintypes.DWORD),
        ("tpBasePri", wintypes.LONG), ("tpDeltaPri", wintypes.LONG), ("dwFlags", wintypes.DWORD),
    ]


class MODULEENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD), ("th32ModuleID", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD), ("GlblcntUsage", wintypes.DWORD),
        ("ProccntUsage", wintypes.DWORD), ("modBaseAddr", ctypes.c_void_p),
        ("modBaseSize", wintypes.DWORD), ("hModule", wintypes.HMODULE),
        ("szModule", wintypes.WCHAR * 256), ("szExePath", wintypes.WCHAR * 260),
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
            text_va, text_end = va, va + vsize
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


def rpm_u16(hproc: int, addr: int) -> int | None:
    b = rpm_bytes(hproc, addr, 2)
    return struct.unpack("<H", b)[0] if b else None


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


def unpack_rage_pos(vec4_bytes: bytes) -> tuple[float, float, float]:
    """Decode GTA VI packed world position: x, y, z float + 2x i16 sector * 32.0 in w."""
    fx, fy, fz = struct.unpack_from("<fff", vec4_bytes, 0)
    sx, sy = struct.unpack_from("<hh", vec4_bytes, 12)
    return fx + sx * 32.0, fy + sy * 32.0, fz


def dump_f14_native_table(hproc: int, base: int, mod_sz: int) -> dict | None:
    direct_base = rpm_u64(hproc, base + RVA_F14_DIRECT_BASE)
    tbl_raw = rpm_bytes(hproc, base + RVA_F14_NATIVE_TBL, F14_NATIVE_NAMESPACES * 16)
    if not tbl_raw:
        return None
    handlers: dict[str, str] = {}
    ns_counts: dict[int, int] = {}
    for ti in range(F14_NATIVE_NAMESPACES):
        cap, cnt, ptr = struct.unpack_from("<IIQ", tbl_raw, ti * 16)
        n = min(max(cap, cnt), 512)
        if not ptr or ptr < 0x10000 or n == 0:
            continue
        arr = rpm_bytes(hproc, ptr, n * 8)
        if not arr:
            continue
        valid_in_ns = 0
        for fi in range(n):
            fp = struct.unpack_from("<Q", arr, fi * 8)[0]
            if base <= fp < base + mod_sz:
                handlers[f"{ti}:{fi}"] = f"0x{fp - base:08x}"
                valid_in_ns += 1
        if valid_in_ns:
            ns_counts[ti] = valid_in_ns
    if not handlers:
        return None
    db_rva = (direct_base - base) if (direct_base and base <= direct_base < base + mod_sz) else 0
    return {
        "direct_base_raw": f"0x{direct_base or 0:x}",
        "direct_base_0x098c1810_rva": f"0x{db_rva:08x}",
        "namespaces_populated": len(ns_counts),
        "total_handlers": len(handlers),
        "table_handlers": handlers,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", default=r"assets\doomsday.exe")
    ap.add_argument("--out", required=True)
    ap.add_argument("--summary", required=True)
    ap.add_argument("--wait-sec", type=float, default=120.0)
    ap.add_argument("--max-sec", type=float, default=240.0)
    ap.add_argument("--hz", type=float, default=100.0)
    ap.add_argument("--stack-hz", type=float, default=0.0, help="External SuspendThread stack sampling Hz (0=disabled, recommended when ProfileOn=1)")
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
        print("[probe_r67] gta6pc.exe not found before wait timeout")
        return 1

    base, mod_sz = mod_info
    hproc = kernel32.OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, False, pid)
    if not hproc:
        print(f"[probe_r67] OpenProcess failed pid={pid}")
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

    total_stack_ticks = 0
    total_active_thread_samples = 0
    watch_hits_leaf: Counter[str] = Counter()
    watch_hits_incl: Counter[str] = Counter()
    watch_stacks: dict[str, Counter[str]] = defaultdict(Counter)

    t_start = time.perf_counter()
    mem_dt = 1.0 / max(args.hz, 1.0)
    use_stack = args.stack_hz > 0.0
    stk_dt = (1.0 / args.stack_hz) if use_stack else 1e9
    next_mem_t = t_start
    next_stk_t = t_start if use_stack else 1e18
    mem_samples = 0

    # One-time snapshots
    f14_native_table: dict | None = None
    f17_peddirt_rates: list[float] | None = None

    # Accumulators
    dt_game_vals: list[float] = []
    tm_dt_vals: list[float] = []
    sys_dt_vals: list[float] = []

    f14_thr_cnt_vals: list[int] = []
    f14_active_id_cnt_vals: list[int] = []
    f14_states_seen: Counter[int] = Counter()

    f16_fov_vals: list[float] = []
    f16_dir_cnt_vals: list[int] = []
    f16_shake_cnt_vals: list[int] = []
    f16_shake_amp_max_vals: list[float] = []
    f16_active_cam_vtables: Counter[str] = Counter()
    f16_shake_vtables: Counter[str] = Counter()

    f17_decal_dt_vals: list[float] = []
    f17_decal_dt_minus_game: list[float] = []
    f17_decal_live_vals: list[int] = []
    f17_decal_trail_vals: list[int] = []
    f17_vehglass_vals: list[int] = []
    f17_bgglass_vals: list[int] = []
    f17_reticle_acc_vals: list[float] = []
    f17_reticle_rng_vals: list[float] = []
    f17_peddirt_active_vals: list[int] = []
    f17_peddirt_accum_vals: list[float] = []
    f17_peddirt_dirt_vals: list[float] = []
    f17_peddirt_wet_vals: list[float] = []

    f18_anim_smooth_ms_vals: list[float] = []
    f18_anim_gt_34_48_cnt = 0
    f18_anim_dir_cnt_vals: list[int] = []

    try:
        with out_path.open("w", encoding="utf-8") as fout:
            while True:
                now = time.perf_counter()
                if now - t_start >= args.max_sec:
                    break
                ec = wintypes.DWORD(0)
                if not kernel32.GetExitCodeProcess(hproc, ctypes.byref(ec)) or ec.value != STILL_ACTIVE:
                    break

                if use_stack and now - last_tid_refresh >= 1.0:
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

                # A) Optional active-CPU stack sampling (disabled when --stack-hz 0)
                if use_stack and now >= next_stk_t:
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
                                            if len(frames) >= 12:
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

                # B) 100 Hz ReadProcessMemory telemetry across F-14, F-16, F-17, F-18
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
                    tm_ms, tm_seq, _, tm_dt, _tm_dt_ms, _tm_inv = (
                        struct.unpack("<IIIfIf", tm_raw) if tm_raw else (0, 0, 0, 0.0, 0, 0.0)
                    )
                    sys_raw = rpm_bytes(hproc, base + RVA_SYSTIMER_MS, 16)
                    sys_ms, sys_seq, _, sys_dt = struct.unpack("<IIIf", sys_raw) if sys_raw else (0, 0, 0, 0.0)

                    if 0.0 < dt_game < 0.25:
                        dt_game_vals.append(dt_game)
                    if 0.0 < tm_dt < 0.25:
                        tm_dt_vals.append(tm_dt)
                    if 0.0 < sys_dt < 0.25:
                        sys_dt_vals.append(sys_dt)

                    # One-time dumps once game is running
                    if f14_native_table is None and main_seq > 50:
                        f14_native_table = dump_f14_native_table(hproc, base, mod_sz)
                    if f17_peddirt_rates is None and main_seq > 50:
                        pr = rpm_bytes(hproc, base + RVA_F17_PEDDIRT_RATES, 24)
                        if pr:
                            vals = list(struct.unpack("<6f", pr))
                            if any(v != 0.0 for v in vals):
                                f17_peddirt_rates = [round(v, 6) if math.isfinite(v) else None for v in vals]

                    # ---- F-14 Script Threads ----
                    thr_cnt = rpm_u16(hproc, base + RVA_F14_THREAD_CNT) or 0
                    thr_arr = rpm_u64(hproc, base + RVA_F14_THREAD_ARR) or 0
                    f14_thr_cnt_vals.append(thr_cnt)
                    act_ids = 0
                    if thr_arr >= 0x10000 and 0 < thr_cnt <= 256:
                        ptrs_raw = rpm_bytes(hproc, thr_arr, thr_cnt * 8)
                        if ptrs_raw:
                            ptrs = struct.unpack(f"<{thr_cnt}Q", ptrs_raw)
                            for tp in ptrs:
                                if tp < 0x10000:
                                    continue
                                tid_val = rpm_u32(hproc, tp + 0x348)
                                if tid_val and tid_val != 0:
                                    act_ids += 1
                                    st_b = rpm_bytes(hproc, tp + 0x10, 1)
                                    if st_b:
                                        f14_states_seen[st_b[0]] += 1
                    f14_active_id_cnt_vals.append(act_ids)

                    # ---- F-16 Camera Rendered Frame + GameplayDirector + Shakes ----
                    mat_raw = rpm_bytes(hproc, base + RVA_F16_RENDERED_MAT, 64)
                    cam_fov = rpm_f32(hproc, base + RVA_F16_CACHED_FOV)
                    dir_cnt = rpm_u16(hproc, base + RVA_F16_DIR_CNT) or 0
                    f16_dir_cnt_vals.append(dir_cnt)
                    yaw_deg = pitch_deg = None
                    cam_xyz = None
                    if mat_raw:
                        fx, fy, fz = struct.unpack_from("<fff", mat_raw, 16)
                        if all(math.isfinite(v) for v in (fx, fy, fz)):
                            yaw_deg = round(math.degrees(math.atan2(-fx, fy)), 4)
                            pitch_deg = round(math.degrees(math.asin(max(-1.0, min(1.0, fz)))), 4)
                        px, py, pz = unpack_rage_pos(mat_raw[48:64])
                        if all(math.isfinite(v) for v in (px, py, pz)):
                            cam_xyz = [round(px, 4), round(py, 4), round(pz, 4)]
                    if cam_fov is not None and math.isfinite(cam_fov) and 0.05 < cam_fov < 179.0:
                        f16_fov_vals.append(cam_fov)

                    gp_dir = rpm_u64(hproc, base + RVA_F16_GAMEPLAY_DIR) or 0
                    shake_cnt = 0
                    shake_amp_max = 0.0
                    shake_env_lvl = None
                    cam_vt = None
                    if gp_dir >= 0x10000:
                        act_cam = rpm_u64(hproc, gp_dir + 0x238) or 0
                        if act_cam >= 0x10000:
                            vt = rpm_u64(hproc, act_cam) or 0
                            if base <= vt < base + mod_sz:
                                cam_vt = f"0x{vt - base:08x}"
                                f16_active_cam_vtables[cam_vt] += 1
                        sc_raw = rpm_bytes(hproc, gp_dir + 0x244, 12)
                        if sc_raw:
                            shake_cnt, shake_arr = struct.unpack("<IQ", sc_raw)
                            if shake_cnt > 32:
                                shake_cnt = 0
                            if shake_cnt > 0 and shake_arr >= 0x10000:
                                sp_raw = rpm_bytes(hproc, shake_arr, shake_cnt * 8)
                                if sp_raw:
                                    for sp in struct.unpack(f"<{shake_cnt}Q", sp_raw):
                                        if sp < 0x10000:
                                            continue
                                        sh_hdr = rpm_bytes(hproc, sp, 0x38)
                                        if not sh_hdr:
                                            continue
                                        svt = struct.unpack_from("<Q", sh_hdr, 0)[0]
                                        if base <= svt < base + mod_sz:
                                            f16_shake_vtables[f"0x{svt - base:08x}"] += 1
                                        env_ptr = struct.unpack_from("<Q", sh_hdr, 0x20)[0]
                                        amp = struct.unpack_from("<f", sh_hdr, 0x30)[0]
                                        if math.isfinite(amp) and abs(amp) > shake_amp_max:
                                            shake_amp_max = abs(amp)
                                        if env_ptr >= 0x10000:
                                            el = rpm_f32(hproc, env_ptr + 0x58)
                                            if el is not None and math.isfinite(el):
                                                shake_env_lvl = round(el, 5)
                    f16_shake_cnt_vals.append(shake_cnt)
                    if shake_cnt > 0:
                        f16_shake_amp_max_vals.append(shake_amp_max)

                    # ---- F-17 Vehicle VFX & Weapon Reticle ----
                    decal_dt = rpm_f32(hproc, base + RVA_F17_DECAL_GPU_DT)
                    decal_live = rpm_u32(hproc, base + RVA_F17_DECAL_LIVE_CNT) or 0
                    decal_trails = rpm_u32(hproc, base + RVA_F17_DECAL_TRAILS) or 0
                    veh_glass = rpm_u16(hproc, base + RVA_F17_VEHGLASS_CNT) or 0
                    bg_glass = rpm_u32(hproc, base + RVA_F17_BGGLASS_CNT) or 0

                    if decal_dt is not None and math.isfinite(decal_dt) and 0.0 < decal_dt < 0.25:
                        f17_decal_dt_vals.append(decal_dt)
                        if 0.0 < dt_game < 0.25:
                            f17_decal_dt_minus_game.append(decal_dt - dt_game)
                    f17_decal_live_vals.append(decal_live)
                    f17_decal_trail_vals.append(decal_trails)
                    f17_vehglass_vals.append(veh_glass)
                    f17_bgglass_vals.append(bg_glass)

                    ret_ptr = rpm_u64(hproc, base + RVA_F17_RETICLE_PTR) or 0
                    ret_xy = None
                    ret_acc = ret_rng = None
                    if ret_ptr >= 0x10000:
                        rblk = rpm_bytes(hproc, ret_ptr, 0x170)
                        if rblk:
                            rx, ry = struct.unpack_from("<ff", rblk, 0xB8)
                            rrng, racc = struct.unpack_from("<ff", rblk, 0x160)
                            if math.isfinite(rx) and math.isfinite(ry):
                                ret_xy = [round(rx, 5), round(ry, 5)]
                            if math.isfinite(racc):
                                ret_acc = round(racc, 5)
                                f17_reticle_acc_vals.append(racc)
                            if math.isfinite(rrng):
                                ret_rng = round(rrng, 5)
                                f17_reticle_rng_vals.append(rrng)

                    # Player ped position + PedDirt pool active entry (+0x3c0 accum, +0xd8 dirt, +0xc4 wet)
                    ped_xyz = None
                    ped_ptr = rpm_u64(hproc, base + RVA_PLAYER_PED_PTR) or 0
                    if ped_ptr >= 0x10000:
                        praw = rpm_bytes(hproc, ped_ptr + 0x70, 16)
                        if praw:
                            px, py, pz = unpack_rage_pos(praw)
                            if all(math.isfinite(v) for v in (px, py, pz)):
                                ped_xyz = [round(px, 3), round(py, 3), round(pz, 3)]

                    pd_act = 0
                    pd_accum = pd_dirt = pd_wet = None
                    pd_pool = rpm_u64(hproc, base + RVA_F17_PEDDIRT_POOL) or 0
                    if pd_pool >= 0x10000:
                        phdr = rpm_bytes(hproc, pd_pool, 0x38)
                        if phdr:
                            p_base, p_stride, p_cap = struct.unpack_from("<QII", phdr, 0)
                            p_flags, p_mask = struct.unpack_from("<QI", phdr, 0x28)
                            if p_base >= 0x10000 and 0x3C4 <= p_stride <= 0x2000 and 0 < p_cap <= 4096 and p_flags >= 0x10000:
                                fraw = rpm_bytes(hproc, p_flags, min(p_cap, 256) * 4)
                                if fraw:
                                    fvals = struct.unpack(f"<{len(fraw)//4}I", fraw)
                                    first_idx = -1
                                    player_idx = -1
                                    for ii, fv in enumerate(fvals):
                                        if ((~fv) & p_mask) == 0:
                                            pd_act += 1
                                            if first_idx < 0:
                                                first_idx = ii
                                            if player_idx < 0 and ped_ptr >= 0x10000 and pd_act <= 64:
                                                ow = rpm_u64(hproc, p_base + ii * p_stride + 8) or 0
                                                if (ow & ~0xF) == ped_ptr:
                                                    player_idx = ii
                                    use_idx = player_idx if player_idx >= 0 else first_idx
                                    if use_idx >= 0:
                                        ebase = p_base + use_idx * p_stride
                                        a_v = rpm_f32(hproc, ebase + 0x3C0)
                                        d_v = rpm_f32(hproc, ebase + 0xD8)
                                        w_v = rpm_f32(hproc, ebase + 0xC4)
                                        if a_v is not None and math.isfinite(a_v):
                                            pd_accum = round(a_v, 5)
                                            f17_peddirt_accum_vals.append(a_v)
                                        if d_v is not None and math.isfinite(d_v):
                                            pd_dirt = round(d_v, 5)
                                            f17_peddirt_dirt_vals.append(d_v)
                                        if w_v is not None and math.isfinite(w_v):
                                            pd_wet = round(w_v, 5)
                                            f17_peddirt_wet_vals.append(w_v)
                    f17_peddirt_active_vals.append(pd_act)

                    # ---- F-18 fwAnimMgr (0x09E482A0 is fwAnimMgr* pointer!) ----
                    anim_cnt = 0
                    anim_ms = None
                    anim_mgr = rpm_u64(hproc, base + RVA_F18_ANIM_MGR) or 0
                    if anim_mgr >= 0x10000:
                        anim_cnt = rpm_u32(hproc, anim_mgr + 0x4C) or 0
                        anim_ms = rpm_f32(hproc, anim_mgr + 0xC8)
                    f18_anim_dir_cnt_vals.append(anim_cnt)
                    if anim_ms is not None and math.isfinite(anim_ms) and 0.0 < anim_ms < 500.0:
                        f18_anim_smooth_ms_vals.append(anim_ms)
                        if anim_ms > 34.4828:
                            f18_anim_gt_34_48_cnt += 1

                    rec = {
                        "t": round(t_rel, 4),
                        "main_ms": main_ms,
                        "main_seq": main_seq,
                        "dt_game": round(dt_game, 6),
                        "tm_ms": tm_ms,
                        "tm_dt": round(tm_dt, 6),
                        "sys_dt": round(sys_dt, 6),
                        "ped_xyz": ped_xyz,
                        "f14": {"thr_cnt": thr_cnt, "act_ids": act_ids},
                        "f16": {
                            "yaw": yaw_deg, "pitch": pitch_deg, "xyz": cam_xyz,
                            "fov": round(cam_fov, 4) if cam_fov is not None and math.isfinite(cam_fov) else None,
                            "dir_cnt": dir_cnt, "cam_vt": cam_vt,
                            "shk_cnt": shake_cnt, "shk_amp": round(shake_amp_max, 5), "shk_env": shake_env_lvl,
                        },
                        "f17": {
                            "decal_dt": round(decal_dt, 6) if decal_dt is not None and math.isfinite(decal_dt) else None,
                            "decal_live": decal_live, "decal_trails": decal_trails,
                            "veh_glass": veh_glass, "bg_glass": bg_glass,
                            "ret_xy": ret_xy, "ret_acc": ret_acc, "ret_rng": ret_rng,
                            "pd_act": pd_act, "pd_accum": pd_accum, "pd_dirt": pd_dirt, "pd_wet": pd_wet,
                        },
                        "f18": {
                            "anim_cnt": anim_cnt,
                            "anim_ms": round(anim_ms, 4) if anim_ms is not None and math.isfinite(anim_ms) else None,
                        },
                    }
                    fout.write(json.dumps(rec) + "\n")

                sleep_t = (min(next_mem_t, next_stk_t) if use_stack else next_mem_t) - time.perf_counter()
                if sleep_t > 0.001:
                    time.sleep(min(sleep_t, 0.004))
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

    summary = {
        "pid": pid,
        "base": f"0x{base:x}",
        "elapsed_sec": round(time.perf_counter() - t_start, 3),
        "mem_samples": mem_samples,
        "stack_ticks": total_stack_ticks,
        "active_thread_samples": total_active_thread_samples,
        "timers": {
            "dt_game": summarize_floats(dt_game_vals),
            "tm_dt_0x0a958364": summarize_floats(tm_dt_vals),
            "sys_dt_0x0a943794": summarize_floats(sys_dt_vals),
        },
        "watch_hits_leaf": dict(watch_hits_leaf),
        "watch_hits_incl": dict(watch_hits_incl),
        "watch_top_stacks": {k: dict(v.most_common(6)) for k, v in watch_stacks.items()},
        "f14": {
            "thr_cnt": summarize_floats([float(x) for x in f14_thr_cnt_vals]),
            "act_id_cnt": summarize_floats([float(x) for x in f14_active_id_cnt_vals]),
            "states_seen": {str(k): v for k, v in f14_states_seen.most_common()},
        },
        "f14_native_table": f14_native_table,
        "f16": {
            "fov": summarize_floats(f16_fov_vals),
            "dir_cnt": summarize_floats([float(x) for x in f16_dir_cnt_vals]),
            "shake_cnt": summarize_floats([float(x) for x in f16_shake_cnt_vals]),
            "shake_amp_max_when_active": summarize_floats(f16_shake_amp_max_vals),
            "active_cam_vtables": dict(f16_active_cam_vtables.most_common(12)),
            "shake_vtables": dict(f16_shake_vtables.most_common(12)),
        },
        "f17": {
            "decal_gpu_dt": summarize_floats(f17_decal_dt_vals),
            "decal_dt_minus_game": summarize_floats(f17_decal_dt_minus_game),
            "decal_live_cnt": summarize_floats([float(x) for x in f17_decal_live_vals]),
            "decal_active_trails": summarize_floats([float(x) for x in f17_decal_trail_vals]),
            "veh_glass_cnt": summarize_floats([float(x) for x in f17_vehglass_vals]),
            "bg_glass_cnt": summarize_floats([float(x) for x in f17_bgglass_vals]),
            "reticle_acc": summarize_floats(f17_reticle_acc_vals),
            "reticle_rng": summarize_floats(f17_reticle_rng_vals),
            "peddirt_rates_6f": f17_peddirt_rates,
            "peddirt_active_cnt": summarize_floats([float(x) for x in f17_peddirt_active_vals]),
            "peddirt_accum_0x3c0": summarize_floats(f17_peddirt_accum_vals),
            "peddirt_dirt_0xd8": summarize_floats(f17_peddirt_dirt_vals),
            "peddirt_wet_0xc4": summarize_floats(f17_peddirt_wet_vals),
        },
        "f18": {
            "anim_dir_cnt": summarize_floats([float(x) for x in f18_anim_dir_cnt_vals]),
            "anim_smooth_ms": summarize_floats(f18_anim_smooth_ms_vals),
            "anim_gt_34_4828ms_samples": f18_anim_gt_34_48_cnt,
        },
    }
    sum_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(f"[probe_r67] Done: mem_samples={mem_samples} stk_samples={total_active_thread_samples} -> {sum_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
