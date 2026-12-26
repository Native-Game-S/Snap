#!/usr/bin/env python3
"""Round 60 Step 0 / Verification: Read-Only External phVerletCloth / ropeInstance Memory Probe.

Reads ONLY from the running gta6pc.exe process via ReadProcessMemory (ZERO code injection,
ZERO hooks, ZERO edits to gta6_native.dll or gta6pc.exe). Works identically on both locked
BEFORE gta6pc.exe and patched AFTER gta6pc.exe.

Inspects:
  - fwTimer: main_ms (0x0abbef40), main_seq (0x0abbef44), dt_game (0x0abbef4c)
  - phVerlet_pool (*[exe+0x09e44ec8]): count (+0x04), arr (+0x08), dt_step (+0x10), dt_game (+0x14)
  - ropeManager   (*[exe+0x092d7da8]): count (+0x1c), arr (+0x20)
  - Each active phVerletCloth / ropeInstance: vtable, n_verts, vertex 3D positions (stride 0x50),
    m_PrevTimeStep (+0xdc), sleep_cnt (+0xec), wind_drag (+0xc0), grav_scale (+0xc8),
    d_air (+0xcc), buoy (+0xd0), aabb (+0xf0/+0x100), flags (+0x1b8/+0x1bc), edge stiffnesses.
"""
from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
import json
import math
import struct
import sys
import time
from pathlib import Path

PROCESS_VM_READ = 0x0010
PROCESS_QUERY_INFORMATION = 0x0400
TH32CS_SNAPPROCESS = 0x00000002
TH32CS_SNAPMODULE = 0x00000008
TH32CS_SNAPMODULE32 = 0x00000010

RVA_FWTIMER_MAIN_MS = 0x0ABBEF40
RVA_FWTIMER_MAIN_SEQ = 0x0ABBEF44
RVA_FWTIMER_DT_GAME = 0x0ABBEF4C
RVA_PHVERLET_POOL = 0x09E44EC8
RVA_ROPE_MGR = 0x092D7DA8
RVA_VT_PHVERLET = 0x06674940
RVA_VT_ROPEINST = 0x0638D570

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


def read_mem(hproc: int, addr: int, size: int) -> bytes | None:
    if addr < 0x10000 or addr > 0x7FFFFFFFFFFF or size <= 0:
        return None
    buf = ctypes.create_string_buffer(size)
    nread = ctypes.c_size_t(0)
    ok = kernel32.ReadProcessMemory(hproc, ctypes.c_void_p(addr), buf, size, ctypes.byref(nread))
    if not ok or nread.value != size:
        return None
    return buf.raw


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, help="Output TSV path for time-series samples")
    ap.add_argument("--summary", required=True, help="Output JSON summary path")
    ap.add_argument("--wait-sec", type=float, default=120.0, help="Max wait for gta6pc.exe")
    ap.add_argument("--duration", type=float, default=180.0, help="Max sampling seconds after attach")
    ap.add_argument("--hz", type=float, default=60.0, help="Polling rate in Hz")
    ap.add_argument("--dump-verts", action="store_true", help="Also log tip/mid vertex xyz per sample")
    args = ap.parse_args()

    out_path = Path(args.out)
    sum_path = Path(args.summary)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    sum_path.parent.mkdir(parents=True, exist_ok=True)

    t0_wait = time.perf_counter()
    pid = None
    while time.perf_counter() - t0_wait < args.wait_sec:
        pid = find_pid("gta6pc.exe")
        if pid is not None:
            break
        time.sleep(0.1)
    if pid is None:
        sum_path.write_text(json.dumps({"error": "gta6pc.exe not found"}, indent=2), encoding="utf-8")
        return 1

    base = None
    while time.perf_counter() - t0_wait < args.wait_sec:
        base = get_module_base(pid, "gta6pc.exe")
        if base is not None:
            break
        time.sleep(0.05)
    if base is None:
        sum_path.write_text(json.dumps({"error": "module base not found", "pid": pid}, indent=2), encoding="utf-8")
        return 1

    hproc = kernel32.OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, False, pid)
    if not hproc:
        sum_path.write_text(json.dumps({"error": f"OpenProcess failed err={ctypes.get_last_error()}"}, indent=2), encoding="utf-8")
        return 1

    t_start = time.perf_counter()
    interval = 1.0 / max(args.hz, 1.0)
    last_seq = -1
    seen_instances: dict[int, dict] = {}
    max_pool_cnt = 0
    max_mgr_cnt = 0
    samples_logged = 0

    try:
        with out_path.open("w", encoding="utf-8") as fh:
            fh.write(
                "wall_s\tmain_ms\tmain_seq\tdt_game\tpool_cnt\tmgr_cnt\tpool_dt_step\tpool_dt_game\t"
                "inst_ptr\tvt_rva\tn_verts\tn_edges\tn_chains\tn_attach\tprev_dt\tsleep_ec\t"
                "wind_c0\tgrav_c8\td_air_cc\tbuoy_d0\tb1b8\tb1bc\t"
                "v0_x\tv0_y\tv0_z\tvq1_x\tvq1_y\tvq1_z\tvmid_x\tvmid_y\tvmid_z\tvq3_x\tvq3_y\tvq3_z\tvtip_x\tvtip_y\tvtip_z\t"
                "aabb_min_z\tedge0_kc\tedge0_ks\n"
            )
            while time.perf_counter() - t_start < args.duration:
                t_loop = time.perf_counter()
                fw = read_mem(hproc, base + RVA_FWTIMER_MAIN_MS, 16)
                if fw is None:
                    break  # process exited
                main_ms, main_seq, _, dt_game = struct.unpack("<IIIf", fw)
                if main_seq == last_seq:
                    rem = interval - (time.perf_counter() - t_loop)
                    if rem > 0.001:
                        time.sleep(rem)
                    continue
                last_seq = main_seq
                wall_s = time.perf_counter() - t_start

                pool_ptr_b = read_mem(hproc, base + RVA_PHVERLET_POOL, 8)
                mgr_ptr_b = read_mem(hproc, base + RVA_ROPE_MGR, 8)
                pool_ptr = struct.unpack("<Q", pool_ptr_b)[0] if pool_ptr_b else 0
                mgr_ptr = struct.unpack("<Q", mgr_ptr_b)[0] if mgr_ptr_b else 0

                pool_cnt = 0
                pool_arr = 0
                pool_dt_step = 0.0
                pool_dt_game = 0.0
                if pool_ptr:
                    pb = read_mem(hproc, pool_ptr, 0x20)
                    if pb:
                        _, pool_cnt, pool_arr, pool_dt_step, pool_dt_game = struct.unpack("<IIQff", pb[:0x18])
                        if pool_cnt > 4096:
                            pool_cnt = 0

                mgr_cnt = 0
                if mgr_ptr:
                    mb = read_mem(hproc, mgr_ptr, 0x38)
                    if mb:
                        mgr_cnt = struct.unpack("<I", mb[0x1C:0x20])[0]
                        if mgr_cnt > 4096:
                            mgr_cnt = 0

                if pool_cnt > max_pool_cnt:
                    max_pool_cnt = pool_cnt
                if mgr_cnt > max_mgr_cnt:
                    max_mgr_cnt = mgr_cnt

                if pool_cnt == 0 or not pool_arr:
                    if samples_logged % 30 == 0:
                        fh.write(
                            f"{wall_s:.4f}\t{main_ms}\t{main_seq}\t{dt_game:.6f}\t{pool_cnt}\t{mgr_cnt}\t"
                            f"{pool_dt_step:.6f}\t{pool_dt_game:.6f}\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t"
                            f"0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\t0\n"
                        )
                    samples_logged += 1
                else:
                    n_read = min(pool_cnt, 64)
                    ptrs_b = read_mem(hproc, pool_arr, n_read * 8)
                    if ptrs_b:
                        ptrs = struct.unpack(f"<{n_read}Q", ptrs_b)
                        for idx, cptr in enumerate(ptrs):
                            cb = read_mem(hproc, cptr, 0x1D0)
                            if not cb:
                                continue
                            vt = struct.unpack("<Q", cb[0:8])[0]
                            vt_rva = (vt - base) if vt >= base else vt
                            n_verts = struct.unpack("<I", cb[0x14:0x18])[0] & 0xFF
                            verts_ptr = struct.unpack("<Q", cb[0x18:0x20])[0]
                            n_edges = struct.unpack("<I", cb[0x24:0x28])[0]
                            edges_ptr = struct.unpack("<Q", cb[0x28:0x30])[0]
                            n_attach = struct.unpack("<I", cb[0x44:0x48])[0] & 0xFF
                            n_chains = struct.unpack("<I", cb[0x54:0x58])[0]
                            wind_c0, _, grav_c8, d_air_cc, buoy_d0 = struct.unpack("<5f", cb[0xC0:0xD4])
                            prev_dt = struct.unpack("<f", cb[0xDC:0xE0])[0]
                            sleep_ec = struct.unpack("<I", cb[0xEC:0xF0])[0]
                            aabb_min = struct.unpack("<3f", cb[0xF0:0xFC])
                            aabb_max = struct.unpack("<3f", cb[0x100:0x10C])
                            b1b8 = cb[0x1B8]
                            b1bc = cb[0x1BC]

                            v0 = vq1 = vmid = vq3 = vtip = (0.0, 0.0, 0.0)
                            all_v = []
                            if n_verts > 0 and verts_ptr:
                                vb = read_mem(hproc, verts_ptr, n_verts * 0x50)
                                if vb:
                                    for vi in range(n_verts):
                                        all_v.append(struct.unpack("<3f", vb[vi * 0x50 : vi * 0x50 + 12]))
                                    v0 = all_v[0]
                                    vq1 = all_v[n_verts // 4]
                                    vmid = all_v[n_verts // 2]
                                    vq3 = all_v[(3 * n_verts) // 4]
                                    vtip = all_v[n_verts - 1]
                            e0_kc = e0_ks = 0.0
                            if n_edges > 0 and edges_ptr:
                                eb = read_mem(hproc, edges_ptr, 16)
                                if eb:
                                    e0_kc, e0_ks = struct.unpack("<2f", eb[8:16])

                            rec = seen_instances.get(cptr)
                            if rec is None:
                                rec = {
                                    "ptr": hex(cptr),
                                    "vt_rva": hex(vt_rva),
                                    "first_wall_s": round(wall_s, 3),
                                    "last_wall_s": round(wall_s, 3),
                                    "first_seq": main_seq,
                                    "last_seq": main_seq,
                                    "samples": 0,
                                    "n_verts": n_verts,
                                    "n_edges": n_edges,
                                    "n_chains": n_chains,
                                    "n_attach": n_attach,
                                    "d_air_cc": round(d_air_cc, 6),
                                    "wind_c0": round(wind_c0, 6),
                                    "grav_c8": round(grav_c8, 6),
                                    "buoy_d0": round(buoy_d0, 6),
                                    "edge0_kc": round(e0_kc, 6),
                                    "edge0_ks": round(e0_ks, 6),
                                    "min_sleep_ec": sleep_ec,
                                    "max_sleep_ec": sleep_ec,
                                    "v0": [round(x, 3) for x in v0],
                                    "vtip_first": [round(x, 3) for x in vtip],
                                    "vtip_min": list(vtip),
                                    "vtip_max": list(vtip),
                                    "vq1_min": list(vq1),
                                    "vq1_max": list(vq1),
                                    "vmid_min": list(vmid),
                                    "vmid_max": list(vmid),
                                    "vq3_min": list(vq3),
                                    "vq3_max": list(vq3),
                                    "aabb_min": [round(x, 3) for x in aabb_min],
                                    "aabb_max": [round(x, 3) for x in aabb_max],
                                    "b1bc": hex(b1bc),
                                }
                                seen_instances[cptr] = rec
                            rec["last_wall_s"] = round(wall_s, 3)
                            rec["last_seq"] = main_seq
                            rec["samples"] += 1
                            rec["min_sleep_ec"] = min(rec["min_sleep_ec"], sleep_ec)
                            rec["max_sleep_ec"] = max(rec["max_sleep_ec"], sleep_ec)
                            for k in range(3):
                                rec["vtip_min"][k] = min(rec["vtip_min"][k], vtip[k])
                                rec["vtip_max"][k] = max(rec["vtip_max"][k], vtip[k])
                                rec["vq1_min"][k] = min(rec["vq1_min"][k], vq1[k])
                                rec["vq1_max"][k] = max(rec["vq1_max"][k], vq1[k])
                                rec["vmid_min"][k] = min(rec["vmid_min"][k], vmid[k])
                                rec["vmid_max"][k] = max(rec["vmid_max"][k], vmid[k])
                                rec["vq3_min"][k] = min(rec["vq3_min"][k], vq3[k])
                                rec["vq3_max"][k] = max(rec["vq3_max"][k], vq3[k])

                            if args.dump_verts or idx < 8:
                                fh.write(
                                    f"{wall_s:.4f}\t{main_ms}\t{main_seq}\t{dt_game:.6f}\t{pool_cnt}\t{mgr_cnt}\t"
                                    f"{pool_dt_step:.6f}\t{pool_dt_game:.6f}\t{cptr:#x}\t{vt_rva:#x}\t"
                                    f"{n_verts}\t{n_edges}\t{n_chains}\t{n_attach}\t{prev_dt:.6f}\t{sleep_ec}\t"
                                    f"{wind_c0:.5f}\t{grav_c8:.5f}\t{d_air_cc:.5f}\t{buoy_d0:.5f}\t{b1b8}\t{b1bc:#x}\t"
                                    f"{v0[0]:.4f}\t{v0[1]:.4f}\t{v0[2]:.4f}\t"
                                    f"{vq1[0]:.4f}\t{vq1[1]:.4f}\t{vq1[2]:.4f}\t"
                                    f"{vmid[0]:.4f}\t{vmid[1]:.4f}\t{vmid[2]:.4f}\t"
                                    f"{vq3[0]:.4f}\t{vq3[1]:.4f}\t{vq3[2]:.4f}\t"
                                    f"{vtip[0]:.4f}\t{vtip[1]:.4f}\t{vtip[2]:.4f}\t"
                                    f"{aabb_min[2]:.4f}\t{e0_kc:.5f}\t{e0_ks:.5f}\n"
                                )
                    samples_logged += 1

                rem = interval - (time.perf_counter() - t_loop)
                if rem > 0.001:
                    time.sleep(rem)
    finally:
        kernel32.CloseHandle(hproc)

    for rec in seen_instances.values():
        for tag in ("vq1", "vmid", "vq3", "vtip"):
            disp = [round(rec[f"{tag}_max"][k] - rec[f"{tag}_min"][k], 4) for k in range(3)]
            rec[f"{tag}_disp_m"] = disp
            rec[f"{tag}_disp_norm_m"] = round(math.sqrt(sum(d * d for d in disp)), 4)
            rec[f"{tag}_min"] = [round(x, 3) for x in rec[f"{tag}_min"]]
            rec[f"{tag}_max"] = [round(x, 3) for x in rec[f"{tag}_max"]]
        rec["max_probe_disp_norm_m"] = max(rec["vq1_disp_norm_m"], rec["vmid_disp_norm_m"], rec["vq3_disp_norm_m"], rec["vtip_disp_norm_m"])

    summary = {
        "pid": pid,
        "exe_base": hex(base),
        "samples_logged": samples_logged,
        "max_pool_cnt": max_pool_cnt,
        "max_mgr_cnt": max_mgr_cnt,
        "unique_instances": len(seen_instances),
        "instances": sorted(seen_instances.values(), key=lambda r: -r["max_probe_disp_norm_m"]),
    }
    sum_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(
        f"PROBE_DONE pid={pid} samples={samples_logged} max_pool={max_pool_cnt} "
        f"max_mgr={max_mgr_cnt} unique_insts={len(seen_instances)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
