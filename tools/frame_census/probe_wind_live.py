#!/usr/bin/env python3
"""Round 64: Pure External Read-Only WindNew Live Memory Probe (ReadProcessMemory ONLY).

ZERO code injection, ZERO hooks, ZERO edits to gta6_native.dll, gta6_platform.dll, or gta6pc.exe.
Samples live CPU state & GPU-readback 3D wind fields of WindNew (F-03):
  - fwTimer (0x0abbef40..0x0abbef58): main_ms, main_seq, dt_game, inv_dt
  - WindNew globals:
      * 0x09ff00e8 (alt_toggle u8), 0x09ff00ea (wind_mode u8), 0x09ff00ec (u32)
      * 0x09feffc0..+0x0f (ambient wind xyz + scale)
      * 0x0999f0c0 (type-2 wake scale -> WindGlobalCB+0x90)
  - WindNew Grid 0 (0x09ff00f0) & Grid 1 (*0x09ff82c0):
      * flags (+0x00), dx (+0x14), dims nx/ny/nz (+0x18..+0x20), maxWind (+0x24)
      * origin (+0x30), damp0/1 (+0x50/+0x54), pInit0/1 (+0x5c/+0x60), projIters (+0x70)
      * dt_prev (+0x1f0), dt_this (+0x1f4), cur_buf (+0x1f8), num_wakes (+0x220), disabled (+0x8198)
      * CS_ApplyAeroWakesToWindField PcProgram.constants ([first, words]) via [grid+0xc8]
      * CPU-readable 3D wind field buffer [grid+0x240] (populated by CS_CopyWindFieldToCpuReadableResource):
        half-res (nx/2, ny/2, nz/2) u32 packed octahedral dir + speed byte (mag/256 * maxWind) + occ byte.
        Computes per-frame wind speed percentiles (p50/p95/p99/max), wake excess energy above p50,
        and 3D discrete central-difference divergence residual RMS/max directly from the GPU wind field!
  - Global AeroWake pool (0x0999f02c count, 0x0999f030 array of wake pointers).
"""
from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
import json
import math
import struct
import time
from pathlib import Path
import numpy as np

PROCESS_VM_READ = 0x0010
PROCESS_QUERY_INFORMATION = 0x0400
TH32CS_SNAPPROCESS = 0x00000002
TH32CS_SNAPMODULE = 0x00000008
TH32CS_SNAPMODULE32 = 0x00000010

# Verified RVAs in locked assets/gta6pc.exe
RVA_FWTIMER_MAIN_MS = 0x0ABBEF40
RVA_FWTIMER_MAIN_SEQ = 0x0ABBEF44
RVA_FWTIMER_DT_GAME = 0x0ABBEF4C
RVA_FWTIMER_INV_DT = 0x0ABBEF54

RVA_WIND_AMBIENT_VEC = 0x09FEFFC0   # float4 (dir_x, dir_y, dir_z, scale)
RVA_WIND_ALT_TOGGLE = 0x09FF00E8    # u8
RVA_WIND_MODE = 0x09FF00EA          # u8
RVA_WIND_EC = 0x09FF00EC            # u32
RVA_WIND_GRID0 = 0x09FF00F0         # CWindField inline struct (0x81d0 B)
RVA_WIND_GRID1_PTR = 0x09FF82C0     # CWindField*
RVA_AEROWAKE_CNT = 0x0999F02C       # u32
RVA_AEROWAKE_PTR = 0x0999F030       # AeroWake**
RVA_AEROWAKE_TYPE2_SCALE = 0x0999F0C0  # f32
RVA_LOCAL_PLAYER_PED_PTR = 0x0AB56E38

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


kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
kernel32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32FirstW.restype = wintypes.BOOL
kernel32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(PROCESSENTRY32W)]
kernel32.Process32NextW.restype = wintypes.BOOL
kernel32.Module32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(MODULEENTRY32W)]
kernel32.Module32FirstW.restype = wintypes.BOOL
kernel32.Module32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(MODULEENTRY32W)]
kernel32.Module32NextW.restype = wintypes.BOOL
kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
kernel32.OpenProcess.restype = wintypes.HANDLE
kernel32.ReadProcessMemory.argtypes = [
    wintypes.HANDLE, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_size_t)
]
kernel32.ReadProcessMemory.restype = wintypes.BOOL
kernel32.GetExitCodeProcess.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
kernel32.GetExitCodeProcess.restype = wintypes.BOOL
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CloseHandle.restype = wintypes.BOOL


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


def find_module_base(pid: int, mod_name: str) -> int | None:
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
                return int(me.modBaseAddr)
            if not kernel32.Module32NextW(snap, ctypes.byref(me)):
                break
    finally:
        kernel32.CloseHandle(snap)
    return None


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


def inspect_apply_wake_program_constants(hproc: int, grid_addr: int) -> dict | None:
    """Follow [grid+0xc8] -> pass -> prog_ptr+0xe8+0x24 to read PcProgram.constants [first, words]."""
    eff = rpm_u64(hproc, grid_addr + 0xC8)
    tech_idx = rpm_u8(hproc, grid_addr + 0x1E0)
    if not eff or tech_idx is None or tech_idx == 0xFF:
        return None
    t_c60 = rpm_u64(hproc, eff + 0xC60)
    t_c68 = rpm_u64(hproc, eff + 0xC68)
    t_c70 = rpm_u64(hproc, eff + 0xC70)
    if not (t_c60 and t_c68 and t_c70):
        return None
    raw_idx = rpm_u32(hproc, t_c68 + tech_idx * 4)
    if raw_idx is None:
        return None
    # bextr(val, 0x90f) -> start=15, len=9
    pass_idx = (raw_idx >> 15) & 0x1FF
    prog_idx = rpm_u8(hproc, t_c70 + pass_idx * 24 + 0x1D)
    if prog_idx is None:
        return None
    prog_ptr = rpm_u64(hproc, t_c60 + prog_idx * 8)
    if not prog_ptr:
        return None
    pc_prog = rpm_bytes(hproc, prog_ptr + 0xE8, 48)
    if not pc_prog:
        return None
    table_words = list(pc_prog[32:36])
    const_first, const_words = pc_prog[36], pc_prog[37]
    views = [[pc_prog[38], pc_prog[39]], [pc_prog[40], pc_prog[41]]]
    prog_hash = rpm_u64(hproc, prog_ptr + 0x68)
    return {
        "prog_ptr": hex(prog_ptr),
        "prog_hash": f"{prog_hash:016x}" if prog_hash is not None else None,
        "table_words": table_words,
        "constants_first": const_first,
        "constants_words": const_words,
        "views": views,
    }


def decode_cpu_wind_field(raw: bytes, nx: int, ny: int, nz: int, dx: float, max_wind: float) -> dict | None:
    """Decode CS_CopyWindFieldToCpuReadableResource packed u32 volume (nx/2, ny/2, nz/2).

    Exact inverse of WindNew_CS_CopyWindFieldToCpuReadableResource_be8a4ad2_Wrapped:
      - Indexing: idx = x + (nx/2)*y + (nx/2)*(ny/2)*z
      - Byte 0: oct_x = clamp(127.5 * ox + 128, 0, 255)
      - Byte 1: oct_y = clamp(127.5 * oy + 128, 0, 255)
      - Byte 2: mag_b = clamp(256 * saturate(|v| / max_wind), 0, 255)
      - Byte 3: occ_b (nonzero if any of 2x2x2 sub-voxels has boundary bits)
    """
    hx, hy, hz = nx >> 1, ny >> 1, nz >> 1
    expected = hx * hy * hz
    if expected <= 0 or len(raw) != expected * 4:
        return None
    arr = np.frombuffer(raw, dtype=np.uint32).reshape((hz, hy, hx))
    bx = (arr & 0xFF).astype(np.float32)
    by = ((arr >> 8) & 0xFF).astype(np.float32)
    bm = ((arr >> 16) & 0xFF).astype(np.float32)
    occ = (arr >> 24) & 0xFF

    speed = (bm / 256.0) * float(max_wind)
    free_mask = occ == 0
    free_spd = speed[free_mask] if np.any(free_mask) else speed.ravel()
    if free_spd.size == 0:
        return None

    p50 = float(np.median(free_spd))
    p95 = float(np.percentile(free_spd, 95))
    p99 = float(np.percentile(free_spd, 99))
    vmax = float(np.max(free_spd))
    vmean = float(np.mean(free_spd))
    excess = np.maximum(0.0, free_spd - p50)
    excess_mean = float(np.mean(excess))
    excess_rms = float(np.sqrt(np.mean(excess * excess)))
    hot_frac_2ms = float(np.mean(excess > 2.0))
    hot_frac_5ms = float(np.mean(excess > 5.0))

    # Octahedral decode back to 3D velocity vector (ux, uy, uz) for discrete divergence
    ox = (bx - 128.0) / 127.5
    oy = (by - 128.0) / 127.5
    oz = 1.0 - np.abs(ox) - np.abs(oy)
    neg = oz < 0.0
    if np.any(neg):
        sx = np.where(ox >= 0.0, 1.0, -1.0)
        sy = np.where(oy >= 0.0, 1.0, -1.0)
        ox_new = (1.0 - np.abs(oy)) * sx
        oy_new = (1.0 - np.abs(ox)) * sy
        ox = np.where(neg, ox_new, ox)
        oy = np.where(neg, oy_new, oy)
    nrm = np.sqrt(ox * ox + oy * oy + oz * oz)
    inv_nrm = np.where(nrm > 1e-6, 1.0 / np.maximum(nrm, 1e-6), 0.0)
    vx = ox * inv_nrm * speed
    vy = oy * inv_nrm * speed
    vz = oz * inv_nrm * speed

    # Central-difference 3D divergence on interior free cells (2*dx spacing in half-res volume)
    div_rms = 0.0
    div_max = 0.0
    if hx >= 3 and hy >= 3 and hz >= 3 and dx > 1e-4:
        step2 = 4.0 * float(dx)  # 2 * (2 * dx)
        dvx = (vx[1:-1, 1:-1, 2:] - vx[1:-1, 1:-1, :-2]) / step2
        dvy = (vy[1:-1, 2:, 1:-1] - vy[1:-1, :-2, 1:-1]) / step2
        dvz = (vz[2:, 1:-1, 1:-1] - vz[:-2, 1:-1, 1:-1]) / step2
        div = dvx + dvy + dvz
        # Only count cells whose 7-point stencil is completely unoccluded
        m_int = (
            (occ[1:-1, 1:-1, 1:-1] == 0)
            & (occ[1:-1, 1:-1, 2:] == 0) & (occ[1:-1, 1:-1, :-2] == 0)
            & (occ[1:-1, 2:, 1:-1] == 0) & (occ[1:-1, :-2, 1:-1] == 0)
            & (occ[2:, 1:-1, 1:-1] == 0) & (occ[:-2, 1:-1, 1:-1] == 0)
        )
        if np.any(m_int):
            dvals = div[m_int]
            div_rms = float(np.sqrt(np.mean(dvals * dvals)))
            div_max = float(np.max(np.abs(dvals)))

    return {
        "n_free": int(free_spd.size),
        "p50": round(p50, 4),
        "mean": round(vmean, 4),
        "p95": round(p95, 4),
        "p99": round(p99, 4),
        "max": round(vmax, 4),
        "exc_max": round(vmax - p50, 4),
        "exc_p99": round(p99 - p50, 4),
        "exc_mean": round(excess_mean, 4),
        "exc_rms": round(excess_rms, 4),
        "hot2": round(hot_frac_2ms, 5),
        "hot5": round(hot_frac_5ms, 5),
        "div_rms": round(div_rms, 5),
        "div_max": round(div_max, 4),
    }


def read_grid_state(hproc: int, addr: int, read_vol: bool = True) -> dict | None:
    if not addr or addr < 0x10000:
        return None
    hdr = rpm_bytes(hproc, addr, 0x80)
    mid = rpm_bytes(hproc, addr + 0x1E8, 0x68)  # 0x1e8..0x24f
    dis = rpm_u8(hproc, addr + 0x8198)
    if not hdr or not mid or dis is None:
        return None
    flags = struct.unpack_from("<I", hdr, 0x00)[0]
    dx = struct.unpack_from("<f", hdr, 0x14)[0]
    nx, ny, nz = struct.unpack_from("<III", hdr, 0x18)
    max_wind = struct.unpack_from("<f", hdr, 0x24)[0]
    ox, oy, oz = struct.unpack_from("<fff", hdr, 0x30)
    damp0, damp1 = struct.unpack_from("<ff", hdr, 0x50)
    pinit0, pinit1 = struct.unpack_from("<ff", hdr, 0x5C)
    proj_iters = struct.unpack_from("<I", hdr, 0x70)[0]

    dt_prev = struct.unpack_from("<f", mid, 0x1F0 - 0x1E8)[0]
    dt_this = struct.unpack_from("<f", mid, 0x1F4 - 0x1E8)[0]
    cur_buf = mid[0x1F8 - 0x1E8]
    num_wakes = struct.unpack_from("<I", mid, 0x220 - 0x1E8)[0]
    cpu_buf_ptr = struct.unpack_from("<Q", mid, 0x240 - 0x1E8)[0]

    out = {
        "flags": flags,
        "dis": int(dis),
        "dx": round(dx, 4) if math.isfinite(dx) else None,
        "dims": [nx, ny, nz],
        "maxW": round(max_wind, 3) if math.isfinite(max_wind) else None,
        "orig": [round(ox, 2), round(oy, 2), round(oz, 2)],
        "damp": [round(damp0, 4), round(damp1, 4)],
        "pInit": [round(pinit0, 4), round(pinit1, 4)],
        "projIters": proj_iters,
        "dt_prev": round(dt_prev, 6) if math.isfinite(dt_prev) else None,
        "dt_this": round(dt_this, 6) if math.isfinite(dt_this) else None,
        "cur_buf": int(cur_buf),
        "wakes": num_wakes,
        "cpu_buf": hex(cpu_buf_ptr) if cpu_buf_ptr else None,
    }
    if read_vol and cpu_buf_ptr and 4 <= nx <= 256 and 4 <= ny <= 256 and 4 <= nz <= 128 and max_wind > 0:
        nwords = (nx >> 1) * (ny >> 1) * (nz >> 1)
        if 0 < nwords <= 262144:
            vol = rpm_bytes(hproc, cpu_buf_ptr, nwords * 4)
            if vol:
                out["field"] = decode_cpu_wind_field(vol, nx, ny, nz, dx, max_wind)
    return out


def read_global_wakes(hproc: int, base: int) -> dict:
    cnt = rpm_u32(hproc, base + RVA_AEROWAKE_CNT) or 0
    arr_ptr = rpm_u64(hproc, base + RVA_AEROWAKE_PTR) or 0
    by_type: dict[str, int] = {}
    max_str = 0.0
    n_active = 0
    if arr_ptr and 0 < cnt <= 512:
        raw_ptrs = rpm_bytes(hproc, arr_ptr, cnt * 8)
        if raw_ptrs:
            ptrs = struct.unpack(f"<{cnt}Q", raw_ptrs)
            for p in ptrs:
                if not p or p < 0x10000:
                    continue
                n_active += 1
                whead = rpm_bytes(hproc, p, 0x50)
                if whead:
                    wtype = struct.unpack_from("<I", whead, 0x00)[0]
                    wstr = struct.unpack_from("<f", whead, 0x40)[0]
                    k = str(wtype)
                    by_type[k] = by_type.get(k, 0) + 1
                    if math.isfinite(wstr) and abs(wstr) > max_str:
                        max_str = abs(wstr)
    return {"pool_cnt": cnt, "active": n_active, "by_type": by_type, "max_str": round(max_str, 4)}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", default="gta6pc.exe")
    ap.add_argument("--out", required=True)
    ap.add_argument("--summary", required=True)
    ap.add_argument("--wait-sec", type=float, default=120.0)
    ap.add_argument("--max-sec", type=float, default=220.0)
    ap.add_argument("--hz", type=float, default=60.0)
    args = ap.parse_args()

    out_path = Path(args.out)
    sum_path = Path(args.summary)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    sum_path.parent.mkdir(parents=True, exist_ok=True)

    t_wait0 = time.perf_counter()
    pid = None
    while time.perf_counter() - t_wait0 < args.wait_sec:
        pid = find_process(args.exe)
        if pid:
            break
        time.sleep(0.1)
    if not pid:
        sum_path.write_text(json.dumps({"error": "process_not_found"}), encoding="utf-8")
        return 1

    hproc = kernel32.OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, False, pid)
    if not hproc:
        sum_path.write_text(json.dumps({"error": f"OpenProcess failed pid={pid}"}), encoding="utf-8")
        return 1

    base = None
    while time.perf_counter() - t_wait0 < args.wait_sec:
        base = find_module_base(pid, args.exe)
        if base:
            break
        time.sleep(0.1)
    if not base:
        kernel32.CloseHandle(hproc)
        sum_path.write_text(json.dumps({"error": "module_base_not_found"}), encoding="utf-8")
        return 1

    t0 = time.perf_counter()
    period = 1.0 / max(1.0, args.hz)
    last_seq = None
    samples = 0
    prog_info = None
    modes_seen = set()
    proj_iters_seen = {"g0": set(), "g1": set()}
    g0_wakes_max = 0
    g1_wakes_max = 0
    g0_exc_max_peak = 0.0
    g1_exc_max_peak = 0.0

    with out_path.open("w", encoding="utf-8") as fout:
        while time.perf_counter() - t0 < args.max_sec:
            ec = wintypes.DWORD(0)
            if not kernel32.GetExitCodeProcess(hproc, ctypes.byref(ec)) or ec.value != 259:
                break
            tb = rpm_bytes(hproc, base + RVA_FWTIMER_MAIN_MS, 0x18)
            if not tb:
                time.sleep(0.05)
                continue
            main_ms, main_seq, _, dt_game, _, inv_dt = struct.unpack("<IIIfIf", tb)
            if main_seq == 0 or main_seq == last_seq:
                time.sleep(min(0.004, period * 0.4))
                continue
            last_seq = main_seq

            if prog_info is None:
                prog_info = inspect_apply_wake_program_constants(hproc, base + RVA_WIND_GRID0)

            wmode = rpm_u8(hproc, base + RVA_WIND_MODE)
            walt = rpm_u8(hproc, base + RVA_WIND_ALT_TOGGLE)
            wec = rpm_u32(hproc, base + RVA_WIND_EC)
            t2s = rpm_f32(hproc, base + RVA_AEROWAKE_TYPE2_SCALE)
            amb_raw = rpm_bytes(hproc, base + RVA_WIND_AMBIENT_VEC, 16)
            amb = [round(x, 4) for x in struct.unpack("<4f", amb_raw)] if amb_raw else None

            g0 = read_grid_state(hproc, base + RVA_WIND_GRID0, read_vol=True)
            g1_ptr = rpm_u64(hproc, base + RVA_WIND_GRID1_PTR) or 0
            g1 = read_grid_state(hproc, g1_ptr, read_vol=True) if g1_ptr else None
            wakes = read_global_wakes(hproc, base)

            if wmode is not None:
                modes_seen.add(int(wmode))
            if g0:
                proj_iters_seen["g0"].add(int(g0["projIters"]))
                g0_wakes_max = max(g0_wakes_max, int(g0["wakes"]))
                if g0.get("field"):
                    g0_exc_max_peak = max(g0_exc_max_peak, float(g0["field"]["exc_max"]))
            if g1:
                proj_iters_seen["g1"].add(int(g1["projIters"]))
                g1_wakes_max = max(g1_wakes_max, int(g1["wakes"]))
                if g1.get("field"):
                    g1_exc_max_peak = max(g1_exc_max_peak, float(g1["field"]["exc_max"]))

            rec = {
                "t": round(time.perf_counter() - t0, 4),
                "ms": main_ms,
                "seq": main_seq,
                "dt": round(dt_game, 6) if math.isfinite(dt_game) else None,
                "mode": wmode,
                "alt": walt,
                "ec": wec,
                "t2s": round(t2s, 4) if (t2s is not None and math.isfinite(t2s)) else None,
                "amb": amb,
                "wakes": wakes,
                "g0": g0,
                "g1": g1,
            }
            fout.write(json.dumps(rec, separators=(",", ":")) + "\n")
            samples += 1
            if samples % 60 == 0:
                fout.flush()
            time.sleep(period * 0.5)

    kernel32.CloseHandle(hproc)
    summary = {
        "pid": pid,
        "base": hex(base),
        "samples": samples,
        "elapsed_s": round(time.perf_counter() - t0, 2),
        "apply_wake_program": prog_info,
        "modes_seen": sorted(modes_seen),
        "proj_iters_seen": {k: sorted(v) for k, v in proj_iters_seen.items()},
        "g0_wakes_max": g0_wakes_max,
        "g1_wakes_max": g1_wakes_max,
        "g0_exc_max_peak_ms": round(g0_exc_max_peak, 4),
        "g1_exc_max_peak_ms": round(g1_exc_max_peak, 4),
    }
    sum_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
