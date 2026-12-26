#!/usr/bin/env python3
"""Round 62: Pure External Read-Only ShallowWaterSim Live Memory Probe (ReadProcessMemory ONLY).

ZERO code injection, ZERO hooks, ZERO edits to gta6_native.dll, gta6_platform.dll, or gta6pc.exe.
Samples live CPU state of g_ShallowWaterSim (near @ 0x0a4dc080, far @ 0x0a6fc7e0, stride 0x220760),
fwTimer (0x0abbef40..0x0abbef58), WaterSim render-frame skip flag [0x076b8a10 + idx*0x1e0 + 0x24],
30 Hz accumulators ([+0x2d2c0] SWE, [+0x2d240] SurfaceWaveSim), active grid mask ([+0x4416a8]),
and live disturber records ([+0xb1a0], stride 0x70 = 112 B).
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

PROCESS_VM_READ = 0x0010
PROCESS_QUERY_INFORMATION = 0x0400
TH32CS_SNAPPROCESS = 0x00000002
TH32CS_SNAPMODULE = 0x00000008
TH32CS_SNAPMODULE32 = 0x00000010

# Verified RVAs in locked assets/gta6pc.exe (41A97486...2FBC6254)
RVA_FWTIMER_MAIN_MS = 0x0ABBEF40
RVA_FWTIMER_MAIN_SEQ = 0x0ABBEF44
RVA_FWTIMER_DT_GAME = 0x0ABBEF4C
RVA_FWTIMER_INV_DT = 0x0ABBEF54

RVA_WATER_NEAR = 0x0A4DC080
RVA_WATER_FAR = 0x0A6FC7E0
WATER_GRID_STRIDE = 0x220760
RVA_ACTIVE_GRID_MASK = RVA_WATER_NEAR + 0x4416A8  # [0x0a4dc080 + 0x4416a8]

RVA_WATER_FRAME_BUF = 0x076B8A10  # stride 0x1e0, +0x24 = skip_sim_flag (bpl in 0x02625d90)
RVA_WATER_SKIP_LAST = 0x076B8E48
RVA_WATER_MAX_SUBSTEPS = 0x07C82270
RVA_WATER_PAUSE_FLAG = 0x07C82268  # [0x07c82268..0x07c8226c] used in 0x00a33350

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
kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
kernel32.CloseHandle.restype = wintypes.BOOL


def find_pid(exe_name: str = "gta6pc.exe") -> int | None:
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == wintypes.HANDLE(-1).value:
        return None
    try:
        pe = PROCESSENTRY32W()
        pe.dwSize = ctypes.sizeof(pe)
        if not kernel32.Process32FirstW(snap, ctypes.byref(pe)):
            return None
        while True:
            if pe.szExeFile.lower() == exe_name.lower():
                return int(pe.th32ProcessID)
            if not kernel32.Process32NextW(snap, ctypes.byref(pe)):
                break
    finally:
        kernel32.CloseHandle(snap)
    return None


def get_module_base(pid: int, mod_name: str = "gta6pc.exe") -> int | None:
    snap = kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)
    if snap == wintypes.HANDLE(-1).value:
        return None
    try:
        me = MODULEENTRY32W()
        me.dwSize = ctypes.sizeof(me)
        if not kernel32.Module32FirstW(snap, ctypes.byref(me)):
            return None
        while True:
            if me.szModule.lower() == mod_name.lower():
                return int(me.modBaseAddr)
            if not kernel32.Module32NextW(snap, ctypes.byref(me)):
                break
    finally:
        kernel32.CloseHandle(snap)
    return None


def rpm(hproc: int, addr: int, size: int) -> bytes | None:
    buf = ctypes.create_string_buffer(size)
    nread = ctypes.c_size_t(0)
    ok = kernel32.ReadProcessMemory(hproc, ctypes.c_void_p(addr), buf, size, ctypes.byref(nread))
    if not ok or nread.value < size:
        return None
    return buf.raw


def sample_grid(hproc: int, grid_base: int) -> dict | None:
    hdr = rpm(hproc, grid_base, 0x40)
    if not hdr:
        return None
    grid_w, grid_h, dx, dy = struct.unpack_from("<IIff", hdr, 0x00)
    base_wl, f1c, ox, oy, oz = struct.unpack_from("<fffff", hdr, 0x18)
    b30, b31, b32, enable_foam, b34 = struct.unpack_from("<BBBBB", hdr, 0x30)
    tile_sz = struct.unpack_from("<I", hdr, 0x38)[0]

    # Wave & accumulators region: +0x2d1c0 .. +0x2d2f8
    tail = rpm(hproc, grid_base + 0x2D1C0, 0x140)
    if not tail:
        return None
    init_flag = tail[0]
    wave_w, wave_h, wave_dx, wave_dy = struct.unpack_from("<IIff", tail, 0x0C)
    accum_wave = struct.unpack_from("<f", tail, 0x88)[0]      # +0x2d248
    wave_ring_idx = struct.unpack_from("<I", tail, 0x90)[0]   # +0x2d250
    wave_orig = struct.unpack_from("<6f", tail, 0x94)         # +0x2d254..+0x2d26b
    swe_orig4 = struct.unpack_from("<4f", tail, 0xE0)         # +0x2d2a0..+0x2d2af
    accum_swe = struct.unpack_from("<f", tail, 0x108)[0]      # +0x2d2c8
    swe_pingpong = struct.unpack_from("<I", tail, 0x120)[0]   # +0x2d2e0
    swe_30hz_seq = struct.unpack_from("<I", tail, 0x124)[0]   # +0x2d2e4
    dist_cnt0 = struct.unpack_from("<I", tail, 0x134)[0]      # +0x2d2f4

    # Disturber ring buffer slot 1 count (+0x2d2f4 + 0x38010) and active slot index (+0x9d310)
    d1_b = rpm(hproc, grid_base + 0x2D2F4 + 0x38010, 4)
    dist_cnt1 = struct.unpack("<I", d1_b)[0] if d1_b else 0
    dslot_b = rpm(hproc, grid_base + 0x9D310, 0x18)
    dist_slot_idx = 0
    quad_cnt = 0
    if dslot_b:
        dist_slot_idx = struct.unpack_from("<I", dslot_b, 0)[0]
        qptr = struct.unpack_from("<Q", dslot_b, 8)[0]
        if qptr > 0x10000:
            qb = rpm(hproc, qptr, 8)
            if qb:
                quad_cnt = struct.unpack_from("<I", qb, 4)[0]

    # Sample first up to 6 packed GPU disturber structs at +0xb1a0 (stride 0x70 = 112 B)
    dist_n = max(dist_cnt0, dist_cnt1)
    dist_samples = []
    if dist_n > 0:
        n_read = min(dist_n, 8)
        db = rpm(hproc, grid_base + 0xB1A0, n_read * 0x70)
        if db:
            for i in range(n_read):
                o = i * 0x70
                vx, vy, vz = struct.unpack_from("<3f", db, o + 0)
                px, py = struct.unpack_from("<2f", db, o + 16)
                cx, cy = struct.unpack_from("<2f", db, o + 24)
                dtype = struct.unpack_from("<I", db, o + 40)[0]
                rad = struct.unpack_from("<f", db, o + 56)[0]
                dist_xy = math.hypot(cx - px, cy - py)
                spd_xyz = math.sqrt(vx * vx + vy * vy + vz * vz)
                dist_samples.append({
                    "i": i, "type": dtype, "rad": round(rad, 4),
                    "prev": [round(px, 4), round(py, 4)],
                    "curr": [round(cx, 4), round(cy, 4)],
                    "dxy": round(dist_xy, 5),
                    "vel_xyz": [round(vx, 3), round(vy, 3), round(vz, 3)],
                    "spd_xyz": round(spd_xyz, 4),
                })

    return {
        "grid": [grid_w, grid_h], "dx": [round(dx, 4), round(dy, 4)],
        "tile": tile_sz, "enable_foam": enable_foam, "b30_34": [b30, b31, b32, enable_foam, b34],
        "wave_grid": [wave_w, wave_h], "wave_dx": [round(wave_dx, 4), round(wave_dy, 4)],
        "accum_wave": round(accum_wave, 6), "wave_ring_idx": wave_ring_idx,
        "accum_swe": round(accum_swe, 6), "swe_pingpong": swe_pingpong, "swe_30hz_seq": swe_30hz_seq,
        "dist_cnt": [dist_cnt0, dist_cnt1], "dist_slot": dist_slot_idx, "quad_cnt": quad_cnt,
        "wave_orig": [round(v, 3) for v in wave_orig],
        "disturbers": dist_samples,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, help="Output JSONL path")
    ap.add_argument("--summary", required=True, help="Output summary JSON path")
    ap.add_argument("--hz", type=float, default=120.0)
    ap.add_argument("--wait-sec", type=float, default=90.0)
    ap.add_argument("--max-sec", type=float, default=120.0)
    args = ap.parse_args()

    t_wait0 = time.perf_counter()
    pid = None
    while time.perf_counter() - t_wait0 < args.wait_sec:
        pid = find_pid("gta6pc.exe")
        if pid:
            break
        time.sleep(0.1)
    if not pid:
        raise SystemExit("ERROR: gta6pc.exe not found within wait-sec")

    base = None
    while time.perf_counter() - t_wait0 < args.wait_sec:
        base = get_module_base(pid, "gta6pc.exe")
        if base:
            break
        time.sleep(0.1)
    if not base:
        raise SystemExit("ERROR: gta6pc.exe module base not found")

    hproc = kernel32.OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, False, pid)
    if not hproc:
        raise SystemExit(f"ERROR: OpenProcess failed err={ctypes.get_last_error()}")

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    interval = 1.0 / max(args.hz, 1.0)
    t0 = time.perf_counter()
    samples = 0
    unique_frames = 0
    last_seq = None

    # Track transitions per frame
    prev_near = None
    prev_far = None
    stats = {
        "pid": pid, "base": hex(base),
        "near_swe_pingpong_deltas": [],
        "near_swe_30hz_ticks": 0,
        "near_wave_ring_ticks": 0,
        "far_swe_pingpong_deltas": [],
        "far_swe_30hz_ticks": 0,
        "far_wave_ring_ticks": 0,
        "skip_flag_nonzero": 0,
        "active_mask_hist": {},
        "near_dist_max": 0,
        "far_dist_max": 0,
        "first_active_seq": None,
        "last_active_seq": None,
        "first_active_ms": None,
        "last_active_ms": None,
        "first_active_t": None,
        "last_active_t": None,
        "near_swe_pp_first": None,
        "near_swe_pp_last": None,
        "near_swe_30hz_first": None,
        "near_swe_30hz_last": None,
        "far_swe_pp_first": None,
        "far_swe_pp_last": None,
        "far_swe_30hz_first": None,
        "far_swe_30hz_last": None,
    }

    try:
        with out_path.open("w", encoding="utf-8") as fout:
            while time.perf_counter() - t0 < args.max_sec:
                t_now = time.perf_counter() - t0
                tb = rpm(hproc, base + RVA_FWTIMER_MAIN_MS, 0x18)
                if not tb:
                    break
                main_ms, main_seq, _u8, dt_game, _u10, inv_dt = struct.unpack_from("<IIIfff", tb, 0)
                if main_seq == last_seq:
                    time.sleep(interval * 0.5)
                    continue
                last_seq = main_seq
                unique_frames += 1

                mb = rpm(hproc, base + RVA_ACTIVE_GRID_MASK, 4)
                active_mask = struct.unpack("<I", mb)[0] if mb else 0
                sk0 = rpm(hproc, base + RVA_WATER_FRAME_BUF + 0x24, 1)
                sk1 = rpm(hproc, base + RVA_WATER_FRAME_BUF + 0x1E0 + 0x24, 1)
                sk_last = rpm(hproc, base + RVA_WATER_SKIP_LAST, 1)
                max_sub_b = rpm(hproc, base + RVA_WATER_MAX_SUBSTEPS, 4)
                pause_b = rpm(hproc, base + RVA_WATER_PAUSE_FLAG, 8)
                skip0 = sk0[0] if sk0 else -1
                skip1 = sk1[0] if sk1 else -1
                skip_l = sk_last[0] if sk_last else -1
                max_sub = struct.unpack("<I", max_sub_b)[0] if max_sub_b else -1
                pause_flags = list(pause_b[:4]) if pause_b else []

                near = sample_grid(hproc, base + RVA_WATER_NEAR)
                far = sample_grid(hproc, base + RVA_WATER_FAR)
                if not near or not far:
                    break

                rec = {
                    "t": round(t_now, 5),
                    "main_ms": main_ms,
                    "main_seq": main_seq,
                    "dt_game": round(dt_game, 6),
                    "inv_dt": round(inv_dt, 3),
                    "active_mask": active_mask,
                    "skip_flags": [skip0, skip1, skip_l],
                    "max_sub": max_sub,
                    "pause_flags": pause_flags,
                    "near": near,
                    "far": far,
                }
                fout.write(json.dumps(rec) + "\n")
                samples += 1

                mk = hex(active_mask)
                stats["active_mask_hist"][mk] = stats["active_mask_hist"].get(mk, 0) + 1
                if skip_l != 0:
                    stats["skip_flag_nonzero"] += 1
                stats["near_dist_max"] = max(stats["near_dist_max"], max(near["dist_cnt"]))
                stats["far_dist_max"] = max(stats["far_dist_max"], max(far["dist_cnt"]))

                if active_mask != 0 and near["swe_pingpong"] > 0:
                    if stats["first_active_seq"] is None:
                        stats["first_active_seq"] = main_seq
                        stats["first_active_ms"] = main_ms
                        stats["first_active_t"] = t_now
                        stats["near_swe_pp_first"] = near["swe_pingpong"]
                        stats["near_swe_30hz_first"] = near["swe_30hz_seq"]
                        stats["far_swe_pp_first"] = far["swe_pingpong"]
                        stats["far_swe_30hz_first"] = far["swe_30hz_seq"]
                    stats["last_active_seq"] = main_seq
                    stats["last_active_ms"] = main_ms
                    stats["last_active_t"] = t_now
                    stats["near_swe_pp_last"] = near["swe_pingpong"]
                    stats["near_swe_30hz_last"] = near["swe_30hz_seq"]
                    stats["far_swe_pp_last"] = far["swe_pingpong"]
                    stats["far_swe_30hz_last"] = far["swe_30hz_seq"]

                if prev_near is not None:
                    dpp = near["swe_pingpong"] - prev_near["swe_pingpong"]
                    if dpp >= 0:
                        stats["near_swe_pingpong_deltas"].append(dpp)
                    if near["swe_30hz_seq"] != prev_near["swe_30hz_seq"]:
                        stats["near_swe_30hz_ticks"] += max(1, near["swe_30hz_seq"] - prev_near["swe_30hz_seq"])
                    if near["wave_ring_idx"] != prev_near["wave_ring_idx"]:
                        stats["near_wave_ring_ticks"] += (prev_near["wave_ring_idx"] - near["wave_ring_idx"]) % 3
                if prev_far is not None:
                    dpp = far["swe_pingpong"] - prev_far["swe_pingpong"]
                    if dpp >= 0:
                        stats["far_swe_pingpong_deltas"].append(dpp)
                    if far["swe_30hz_seq"] != prev_far["swe_30hz_seq"]:
                        stats["far_swe_30hz_ticks"] += max(1, far["swe_30hz_seq"] - prev_far["swe_30hz_seq"])
                    if far["wave_ring_idx"] != prev_far["wave_ring_idx"]:
                        stats["far_wave_ring_ticks"] += (prev_far["wave_ring_idx"] - far["wave_ring_idx"]) % 3
                prev_near = near
                prev_far = far

                time.sleep(interval * 0.5)
    finally:
        kernel32.CloseHandle(hproc)

    # Summarize pingpong delta histograms
    def hist(arr):
        h = {}
        for x in arr:
            h[str(x)] = h.get(str(x), 0) + 1
        return h

    out_sum = {k: v for k, v in stats.items() if not k.endswith("_deltas")}
    out_sum["samples"] = samples
    out_sum["unique_frames"] = unique_frames
    out_sum["near_swe_pp_delta_hist"] = hist(stats["near_swe_pingpong_deltas"])
    out_sum["far_swe_pp_delta_hist"] = hist(stats["far_swe_pingpong_deltas"])
    if stats["first_active_ms"] is not None and stats["last_active_ms"] > stats["first_active_ms"]:
        dt_s = (stats["last_active_ms"] - stats["first_active_ms"]) / 1000.0
        dseq = stats["last_active_seq"] - stats["first_active_seq"]
        out_sum["active_dur_s"] = round(dt_s, 3)
        out_sum["active_fps"] = round(dseq / dt_s, 3)
        out_sum["near_swe_pp_per_frame"] = round((stats["near_swe_pp_last"] - stats["near_swe_pp_first"]) / max(dseq, 1), 3)
        out_sum["near_swe_30hz_per_sec"] = round((stats["near_swe_30hz_last"] - stats["near_swe_30hz_first"]) / dt_s, 3)
        out_sum["near_wave_ring_ticks_per_sec"] = round(stats["near_wave_ring_ticks"] / dt_s, 3)
        out_sum["far_swe_pp_per_frame"] = round((stats["far_swe_pp_last"] - stats["far_swe_pp_first"]) / max(dseq, 1), 3)
        out_sum["far_swe_30hz_per_sec"] = round((stats["far_swe_30hz_last"] - stats["far_swe_30hz_first"]) / dt_s, 3)
        out_sum["far_wave_ring_ticks_per_sec"] = round(stats["far_wave_ring_ticks"] / dt_s, 3)

    Path(args.summary).write_text(json.dumps(out_sum, indent=2), encoding="utf-8")
    print(json.dumps(out_sum, indent=2))


if __name__ == "__main__":
    main()
