#!/usr/bin/env python3
"""Round 61: Pure External Read-Only SecMotion Live Memory Probe (ReadProcessMemory ONLY).

ZERO code injection, ZERO hooks, ZERO edits to gta6_native.dll, gta6_platform.dll, or gta6pc.exe.
Samples live internal state of BOTH:
  1) Outer SecMotion lifecycle wrapper (0x0522de10 / [0x08d7aa50] / [0x078a9984])
     - fade_ema ([0x078a9984]), fade_dur ([0x06911660])
     - active ped slots, fade_alpha ([+0x38]) transitions, 3-frame keepalive countdowns ([+0x3a3], [+0x3a4])
  2) Inner SecMotionSim pool ([0x09fe6528]) -> SimWorld::StepXPBD ([+0x128]) -> ParticleSets
     - step_mode ([+0x14]), h ([+0x18]), min/max_iters ([+0x1c/+0x20]), last_dt ([+0x48])
     - double-precision target_time ([+0x50]) & sim_time ([+0x58])
     - smoothed_h ([+0x1e4]), prev_raw_dt ([+0x1e8]), smoothed_dt ([+0x1ec]), cam_dist ([+0x1f8])
     - real 3D dynamic cloth/garment particles (inv_mass > 0): relative displacement from pinned
       centroid, free-particle velocity RMS/max, and representative free particle (tip) 3D trajectory
  3) Adaptive budget telemetry (0x09a9d480..0x09a9d5f8) & GPU DQ ring counter ([0x07be0370])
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

# Verified RVAs in locked assets/gta6pc.exe
RVA_FWTIMER_MAIN_MS = 0x0ABBEF40
RVA_FWTIMER_MAIN_SEQ = 0x0ABBEF44
RVA_FWTIMER_DT_GAME = 0x0ABBEF4C
RVA_FWTIMER_DT_REAL = 0x0A943774
RVA_FWTIMER_SYS_SEQ = 0x0A94378C
RVA_FWTIMER_SYS_DT = 0x0A943794

RVA_FADE_EMA = 0x078A9984
RVA_FADE_DUR = 0x06911660
RVA_OUTER_POOL_PTR = 0x08D7AA50

RVA_DQ_RING_FLUSH = 0x07BE0370
RVA_BUDGET_DIST_THRESH = 0x09A9D480  # 4 floats
RVA_BUDGET_HI_MS = 0x09A9D49C
RVA_BUDGET_LO_MS = 0x09A9D4A0
RVA_BUDGET_MEAN_MS = 0x09A9D5EC
RVA_BUDGET_THROTTLE = 0x09A9D5F4

RVA_INNER_SIM_POOL = 0x09FE6528
RVA_VT_SECMO_NODE = 0x06678BD0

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


def is_valid_ptr(p: int) -> bool:
    return 0x10000 <= p <= 0x7FFFFFFFFFFF


def read_mem(hproc: int, addr: int, size: int) -> bytes | None:
    if not is_valid_ptr(addr) or size <= 0 or size > 64 * 1024 * 1024:
        return None
    buf = ctypes.create_string_buffer(size)
    nread = ctypes.c_size_t(0)
    ok = kernel32.ReadProcessMemory(hproc, ctypes.c_void_p(addr), buf, size, ctypes.byref(nread))
    if not ok or nread.value != size:
        return None
    return buf.raw


def sample_particle_sets(hproc: int, n_psets: int, psets_arr: int) -> dict:
    """Inspect all ParticleSets of a SimWorld; separate pinned (w==0) vs free (w>0) vertices."""
    res = {
        "n_psets_read": 0,
        "n_total": 0,
        "n_free": 0,
        "n_pinned": 0,
        "vel_rms": 0.0,
        "vel_max": 0.0,
        "rel_disp_rms": 0.0,
        "tip_rx": 0.0,
        "tip_ry": 0.0,
        "tip_rz": 0.0,
        "tip_vx": 0.0,
        "tip_vy": 0.0,
        "tip_vz": 0.0,
    }
    if n_psets <= 0 or not is_valid_ptr(psets_arr):
        return res
    cap = min(n_psets, 16)
    ptrs_b = read_mem(hproc, psets_arr, cap * 8)
    if not ptrs_b:
        return res
    ptrs = struct.unpack(f"<{cap}Q", ptrs_b)

    sum_v2 = 0.0
    max_v = 0.0
    sum_rel2 = 0.0
    free_cnt_all = 0
    best_tip_dist = -1.0
    best_tip_rel = (0.0, 0.0, 0.0)
    best_tip_vel = (0.0, 0.0, 0.0)

    for pset in ptrs:
        if not is_valid_ptr(pset):
            continue
        ps_b = read_mem(hproc, pset, 0x70)
        if not ps_b:
            continue
        n_p = struct.unpack_from("<i", ps_b, 0x24)[0]
        if n_p <= 0 or n_p > 8192:
            continue
        pos_curr_p = struct.unpack_from("<Q", ps_b, 0x48)[0]
        vel_p = struct.unpack_from("<Q", ps_b, 0x50)[0]
        invm_p = struct.unpack_from("<Q", ps_b, 0x60)[0]
        if not (is_valid_ptr(pos_curr_p) and is_valid_ptr(vel_p) and is_valid_ptr(invm_p)):
            continue
        pos_b = read_mem(hproc, pos_curr_p, n_p * 16)
        vel_b = read_mem(hproc, vel_p, n_p * 16)
        invm_b = read_mem(hproc, invm_p, n_p * 4)
        if not (pos_b and vel_b and invm_b):
            continue

        res["n_psets_read"] += 1
        res["n_total"] += n_p
        invms = struct.unpack(f"<{n_p}f", invm_b)

        # Compute pinned centroid (fallback to all-vertex centroid if no pinned vertices).
        px_sum = py_sum = pz_sum = 0.0
        pin_n = 0
        for i in range(n_p):
            w = invms[i]
            if w == 0.0:
                x, y, z = struct.unpack_from("<3f", pos_b, i * 16)
                if math.isfinite(x) and math.isfinite(y) and math.isfinite(z):
                    px_sum += x
                    py_sum += y
                    pz_sum += z
                    pin_n += 1
        res["n_pinned"] += pin_n
        if pin_n > 0:
            cx, cy, cz = px_sum / pin_n, py_sum / pin_n, pz_sum / pin_n
        else:
            ax = ay = az = 0.0
            an = 0
            for i in range(n_p):
                x, y, z = struct.unpack_from("<3f", pos_b, i * 16)
                if math.isfinite(x) and math.isfinite(y) and math.isfinite(z):
                    ax += x; ay += y; az += z; an += 1
            cx, cy, cz = (ax / an, ay / an, az / an) if an else (0.0, 0.0, 0.0)

        for i in range(n_p):
            w = invms[i]
            if w > 0.0 and math.isfinite(w):
                x, y, z = struct.unpack_from("<3f", pos_b, i * 16)
                vx, vy, vz = struct.unpack_from("<3f", vel_b, i * 16)
                if not (math.isfinite(x) and math.isfinite(y) and math.isfinite(z) and
                        math.isfinite(vx) and math.isfinite(vy) and math.isfinite(vz)):
                    continue
                rx, ry, rz = x - cx, y - cy, z - cz
                r2 = rx * rx + ry * ry + rz * rz
                v2 = vx * vx + vy * vy + vz * vz
                v = math.sqrt(v2)
                sum_rel2 += r2
                sum_v2 += v2
                if v > max_v:
                    max_v = v
                # Pick farthest free particle from pinned centroid (hem / necklace tip) deterministically
                if r2 > best_tip_dist:
                    best_tip_dist = r2
                    best_tip_rel = (rx, ry, rz)
                    best_tip_vel = (vx, vy, vz)
                free_cnt_all += 1

    res["n_free"] = free_cnt_all
    if free_cnt_all > 0:
        res["vel_rms"] = math.sqrt(sum_v2 / free_cnt_all)
        res["vel_max"] = max_v
        res["rel_disp_rms"] = math.sqrt(sum_rel2 / free_cnt_all)
        res["tip_rx"], res["tip_ry"], res["tip_rz"] = best_tip_rel
        res["tip_vx"], res["tip_vy"], res["tip_vz"] = best_tip_vel
    return res


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out-frame", required=True, help="Per-frame global & outer-wrapper TSV")
    ap.add_argument("--out-sim", required=True, help="Per-frame active SimWorld & particle telemetry TSV")
    ap.add_argument("--summary", required=True, help="JSON summary output path")
    ap.add_argument("--wait-sec", type=float, default=120.0)
    ap.add_argument("--duration", type=float, default=180.0)
    ap.add_argument("--hz", type=float, default=120.0)
    ap.add_argument("--max-sims-log", type=int, default=8, help="Max nearest active SimWorlds logged per frame")
    args = ap.parse_args()

    out_frame = Path(args.out_frame)
    out_sim = Path(args.out_sim)
    sum_path = Path(args.summary)
    for p in (out_frame, out_sim, sum_path):
        p.parent.mkdir(parents=True, exist_ok=True)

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

    vt_expected = base + RVA_VT_SECMO_NODE
    t_start = time.perf_counter()
    interval = 1.0 / max(args.hz, 1.0)
    last_seq = -1

    # Aggregates for JSON summary
    frames_sampled = 0
    max_outer_active = 0
    max_inner_active = 0
    max_inner_with_sim = 0
    step_modes_seen: dict[int, int] = {}
    iters_seen: dict[str, int] = {}
    h_histogram: dict[str, int] = {}
    outer_ka3_events: list[dict] = []
    outer_ka4_events: list[dict] = []
    outer_fade_events: list[dict] = []
    prev_outer_state: dict[int, tuple[int, int, float, int, int]] = {}
    throttle_min = 1e9
    throttle_max = -1e9
    budget_mean_min = 1e9
    budget_mean_max = -1e9
    dist_thresh_snapshot: list[float] = []
    budget_hi_lo_snapshot: list[float] = []
    inner_pool_meta: dict = {}
    outer_pool_meta: dict = {}
    seen_sims: dict[str, dict] = {}

    try:
        with out_frame.open("w", encoding="utf-8") as ff, out_sim.open("w", encoding="utf-8") as fs:
            ff.write(
                "wall_s\tmain_ms\tmain_seq\tdt_game\tsys_seq\tsys_dt\tdt_real\t"
                "fade_ema\tfade_dur\touter_active\touter_fading\touter_ka3_lt3\touter_ka4_lt3\t"
                "dq_ring_flush\tbudget_mean_ms\tbudget_throttle\t"
                "inner_active\tinner_with_sim\tinner_total_free_p\n"
            )
            fs.write(
                "wall_s\tmain_ms\tmain_seq\tdt_game\tslot_idx\tslot_addr\tsim_addr\t"
                "cam_dist\tparent_dt\tsmoothed_h\tprev_raw_dt\tsmoothed_dt\t"
                "n_sec_objs\tn_cloths\tn_sub\tstep_mode\th\tmin_it\tmax_it\tlast_dt\t"
                "target_time\tsim_time\tacc_rem\tmax_vel\tn_psets\tn_total\tn_pinned\tn_free\t"
                "vel_rms\tvel_max\trel_disp_rms\ttip_rx\ttip_ry\ttip_rz\ttip_vx\ttip_vy\ttip_vz\n"
            )

            while time.perf_counter() - t_start < args.duration:
                t_loop = time.perf_counter()
                fw = read_mem(hproc, base + RVA_FWTIMER_MAIN_MS, 16)
                if fw is None:
                    break
                main_ms, main_seq, _, dt_game = struct.unpack("<IIIf", fw)
                if main_seq == last_seq:
                    rem = interval - (time.perf_counter() - t_loop)
                    if rem > 0.0008:
                        time.sleep(rem)
                    continue
                last_seq = main_seq
                wall_s = time.perf_counter() - t_start
                frames_sampled += 1

                # Secondary timers (sys_seq, sys_dt, dt_real)
                st_b = read_mem(hproc, base + RVA_FWTIMER_DT_REAL, 0x24)
                if st_b:
                    dt_real = struct.unpack_from("<f", st_b, 0x00)[0]
                    sys_seq = struct.unpack_from("<I", st_b, 0x18)[0]
                    sys_dt = struct.unpack_from("<f", st_b, 0x20)[0]
                else:
                    dt_real = sys_dt = 0.0
                    sys_seq = 0

                # Outer EMA + fade_dur + DQ ring flush + adaptive budget
                ema_b = read_mem(hproc, base + RVA_FADE_EMA, 4)
                dur_b = read_mem(hproc, base + RVA_FADE_DUR, 4)
                dqf_b = read_mem(hproc, base + RVA_DQ_RING_FLUSH, 4)
                bdt_b = read_mem(hproc, base + RVA_BUDGET_DIST_THRESH, 0x24)
                bms_b = read_mem(hproc, base + RVA_BUDGET_MEAN_MS, 0x0C)

                fade_ema = struct.unpack("<f", ema_b)[0] if ema_b else 0.0
                fade_dur = struct.unpack("<f", dur_b)[0] if dur_b else 0.0
                dq_ring_flush = struct.unpack("<I", dqf_b)[0] if dqf_b else 0
                if bdt_b and not dist_thresh_snapshot:
                    dist_thresh_snapshot = list(struct.unpack_from("<4f", bdt_b, 0))
                    budget_hi_lo_snapshot = list(struct.unpack_from("<2f", bdt_b, 0x1C))
                if bms_b:
                    budget_mean_ms, _, budget_throttle = struct.unpack("<fIf", bms_b)
                    if math.isfinite(budget_throttle):
                        throttle_min = min(throttle_min, budget_throttle)
                        throttle_max = max(throttle_max, budget_throttle)
                    if math.isfinite(budget_mean_ms):
                        budget_mean_min = min(budget_mean_min, budget_mean_ms)
                        budget_mean_max = max(budget_mean_max, budget_mean_ms)
                else:
                    budget_mean_ms = budget_throttle = 0.0

                # Outer pool [0x08d7aa50]
                outer_active = outer_fading = outer_ka3_lt3 = outer_ka4_lt3 = 0
                op_ptr_b = read_mem(hproc, base + RVA_OUTER_POOL_PTR, 8)
                op_ptr = struct.unpack("<Q", op_ptr_b)[0] if op_ptr_b else 0
                if is_valid_ptr(op_ptr):
                    op_hdr = read_mem(hproc, op_ptr, 0x38)
                    if op_hdr:
                        o_base = struct.unpack_from("<Q", op_hdr, 0x00)[0]
                        o_stride = struct.unpack_from("<I", op_hdr, 0x08)[0]
                        o_cap = struct.unpack_from("<I", op_hdr, 0x0C)[0]
                        o_flags_p = struct.unpack_from("<Q", op_hdr, 0x28)[0]
                        o_mask = struct.unpack_from("<I", op_hdr, 0x30)[0]
                        if not outer_pool_meta and o_cap > 0:
                            outer_pool_meta = {
                                "pool_ptr": hex(op_ptr), "base": hex(o_base),
                                "stride": o_stride, "cap": o_cap, "mask": hex(o_mask),
                            }
                        if is_valid_ptr(o_base) and is_valid_ptr(o_flags_p) and 0 < o_cap <= 2048 and 0x3A8 <= o_stride <= 0x1000:
                            flags_b = read_mem(hproc, o_flags_p, o_cap * 4)
                            if flags_b:
                                fl = struct.unpack(f"<{o_cap}I", flags_b)
                                active_idxs = [i for i in range(o_cap) if ((~fl[i]) & o_mask) == 0]
                                outer_active = len(active_idxs)
                                for idx in active_idxs:
                                    s_addr = o_base + idx * o_stride
                                    # Read [0..0x40] and [0x3a0..0x3a8]
                                    h1 = read_mem(hproc, s_addr, 0x40)
                                    h2 = read_mem(hproc, s_addr + 0x3A0, 8)
                                    if not (h1 and h2):
                                        continue
                                    refc = struct.unpack_from("<i", h1, 0x00)[0]
                                    fade_a = struct.unpack_from("<f", h1, 0x38)[0]
                                    tgt_lod, cur_lod, ka3, ka4 = struct.unpack_from("<BBBB", h2, 1)
                                    if 0.0 < fade_a < 1.0:
                                        outer_fading += 1
                                    if ka3 < 3:
                                        outer_ka3_lt3 += 1
                                    if ka4 < 3:
                                        outer_ka4_lt3 += 1
                                    prev = prev_outer_state.get(idx)
                                    cur = (ka3, ka4, round(fade_a, 4), tgt_lod, cur_lod)
                                    if prev is not None and prev != cur and wall_s >= 45.0:
                                        if prev[0] != ka3 and len(outer_ka3_events) < 2000:
                                            outer_ka3_events.append({
                                                "wall_s": round(wall_s, 4), "main_seq": main_seq, "slot": idx,
                                                "ka3": [prev[0], ka3], "tgt_lod": tgt_lod, "cur_lod": cur_lod,
                                            })
                                        if prev[1] != ka4 and len(outer_ka4_events) < 2000:
                                            outer_ka4_events.append({
                                                "wall_s": round(wall_s, 4), "main_seq": main_seq, "slot": idx,
                                                "ka4": [prev[1], ka4], "refc": refc,
                                            })
                                        if abs(prev[2] - fade_a) > 1e-4 and len(outer_fade_events) < 2000:
                                            outer_fade_events.append({
                                                "wall_s": round(wall_s, 4), "main_seq": main_seq, "slot": idx,
                                                "fade": [prev[2], round(fade_a, 5)], "ema": round(fade_ema, 6),
                                            })
                                    prev_outer_state[idx] = cur

                if outer_active > max_outer_active:
                    max_outer_active = outer_active

                # Inner SecMotionSim pool [0x09fe6528]
                inner_active = 0
                inner_with_sim = 0
                inner_total_free_p = 0
                active_sim_rows: list[tuple] = []

                ip_hdr = read_mem(hproc, base + RVA_INNER_SIM_POOL, 0x18)
                if ip_hdr:
                    _, ip_base, ip_cap, ip_stride = struct.unpack("<QQII", ip_hdr)
                    if not inner_pool_meta and ip_cap > 0:
                        inner_pool_meta = {
                            "base": hex(ip_base), "cap": ip_cap, "stride": ip_stride,
                        }
                    if is_valid_ptr(ip_base) and 0 < ip_cap <= 8192 and ip_stride == 0x210:
                        bulk = read_mem(hproc, ip_base, ip_cap * ip_stride)
                        if bulk:
                            for idx in range(ip_cap):
                                off = idx * ip_stride
                                parent_p = struct.unpack_from("<Q", bulk, off + 0x108)[0]
                                if not is_valid_ptr(parent_p):
                                    continue
                                slot_addr = ip_base + off
                                par_b = read_mem(hproc, parent_p, 0x58)
                                if not par_b:
                                    continue
                                vt_p = struct.unpack_from("<Q", par_b, 0x00)[0]
                                back_slot = struct.unpack_from("<Q", par_b, 0x40)[0]
                                if vt_p != vt_expected or back_slot != slot_addr:
                                    continue

                                inner_active += 1
                                parent_dt = struct.unpack_from("<f", par_b, 0x50)[0]
                                n_sec_objs = struct.unpack_from("<I", bulk, off + 0x8C)[0]
                                n_cloths = struct.unpack_from("<I", bulk, off + 0x9C)[0]
                                n_sub = struct.unpack_from("<I", bulk, off + 0xAC)[0]
                                sim_p = struct.unpack_from("<Q", bulk, off + 0x128)[0]
                                smoothed_h = struct.unpack_from("<f", bulk, off + 0x1E4)[0]
                                prev_raw_dt = struct.unpack_from("<f", bulk, off + 0x1E8)[0]
                                smoothed_dt = struct.unpack_from("<f", bulk, off + 0x1EC)[0]
                                cam_dist = struct.unpack_from("<f", bulk, off + 0x1F8)[0]

                                if not is_valid_ptr(sim_p):
                                    continue
                                sim_b = read_mem(hproc, sim_p, 0x350)
                                if not sim_b:
                                    continue
                                inner_with_sim += 1
                                step_mode = struct.unpack_from("<I", sim_b, 0x14)[0]
                                h_val = struct.unpack_from("<f", sim_b, 0x18)[0]
                                min_it = struct.unpack_from("<I", sim_b, 0x1C)[0]
                                max_it = struct.unpack_from("<I", sim_b, 0x20)[0]
                                last_dt = struct.unpack_from("<f", sim_b, 0x48)[0]
                                target_time = struct.unpack_from("<d", sim_b, 0x50)[0]
                                sim_time = struct.unpack_from("<d", sim_b, 0x58)[0]
                                n_psets = struct.unpack_from("<I", sim_b, 0x104)[0]
                                psets_arr = struct.unpack_from("<Q", sim_b, 0x108)[0]
                                max_vel = struct.unpack_from("<f", sim_b, 0x340)[0]

                                step_modes_seen[step_mode] = step_modes_seen.get(step_mode, 0) + 1
                                it_key = f"{min_it}/{max_it}"
                                iters_seen[it_key] = iters_seen.get(it_key, 0) + 1
                                if math.isfinite(h_val) and 0.0 < h_val < 1.0:
                                    hk = f"{h_val:.6f}"
                                    h_histogram[hk] = h_histogram.get(hk, 0) + 1

                                ps = sample_particle_sets(hproc, n_psets, psets_arr)
                                inner_total_free_p += ps["n_free"]

                                skey = hex(sim_p)
                                if skey not in seen_sims:
                                    seen_sims[skey] = {
                                        "slot_idx": idx,
                                        "slot_addr": hex(slot_addr),
                                        "n_sec_objs": n_sec_objs,
                                        "n_cloths": n_cloths,
                                        "n_sub": n_sub,
                                        "n_psets": n_psets,
                                        "n_total": ps["n_total"],
                                        "n_pinned": ps["n_pinned"],
                                        "n_free": ps["n_free"],
                                        "first_wall_s": round(wall_s, 4),
                                        "first_sim_time": sim_time,
                                        "first_target_time": target_time,
                                        "first_cam_dist": round(cam_dist, 3) if math.isfinite(cam_dist) else -1.0,
                                        "samples": 0,
                                    }
                                rec = seen_sims[skey]
                                rec["last_wall_s"] = round(wall_s, 4)
                                rec["last_sim_time"] = sim_time
                                rec["last_target_time"] = target_time
                                rec["last_h"] = round(h_val, 6) if math.isfinite(h_val) else -1.0
                                rec["last_cam_dist"] = round(cam_dist, 3) if math.isfinite(cam_dist) else -1.0
                                rec["samples"] += 1
                                if ps["n_free"] > rec["n_free"]:
                                    rec["n_free"] = ps["n_free"]
                                    rec["n_total"] = ps["n_total"]

                                active_sim_rows.append((
                                    cam_dist if math.isfinite(cam_dist) else 9999.0,
                                    -ps["n_free"],
                                    idx, slot_addr, sim_p, cam_dist, parent_dt,
                                    smoothed_h, prev_raw_dt, smoothed_dt,
                                    n_sec_objs, n_cloths, n_sub,
                                    step_mode, h_val, min_it, max_it, last_dt,
                                    target_time, sim_time, target_time - sim_time, max_vel,
                                    n_psets, ps,
                                ))

                if inner_active > max_inner_active:
                    max_inner_active = inner_active
                if inner_with_sim > max_inner_with_sim:
                    max_inner_with_sim = inner_with_sim

                ff.write(
                    f"{wall_s:.4f}\t{main_ms}\t{main_seq}\t{dt_game:.6f}\t{sys_seq}\t{sys_dt:.6f}\t{dt_real:.6f}\t"
                    f"{fade_ema:.6f}\t{fade_dur:.6f}\t{outer_active}\t{outer_fading}\t{outer_ka3_lt3}\t{outer_ka4_lt3}\t"
                    f"{dq_ring_flush}\t{budget_mean_ms:.4f}\t{budget_throttle:.4f}\t"
                    f"{inner_active}\t{inner_with_sim}\t{inner_total_free_p}\n"
                )

                # Log nearest / highest-free-particle SimWorlds
                active_sim_rows.sort(key=lambda r: (r[0], r[1]))
                for row in active_sim_rows[: args.max_sims_log]:
                    (
                        _, _, idx, slot_addr, sim_p, cam_dist, parent_dt,
                        smoothed_h, prev_raw_dt, smoothed_dt,
                        n_sec_objs, n_cloths, n_sub,
                        step_mode, h_val, min_it, max_it, last_dt,
                        target_time, sim_time, acc_rem, max_vel,
                        n_psets, ps,
                    ) = row
                    fs.write(
                        f"{wall_s:.4f}\t{main_ms}\t{main_seq}\t{dt_game:.6f}\t{idx}\t0x{slot_addr:x}\t0x{sim_p:x}\t"
                        f"{cam_dist:.4f}\t{parent_dt:.6f}\t{smoothed_h:.6f}\t{prev_raw_dt:.6f}\t{smoothed_dt:.6f}\t"
                        f"{n_sec_objs}\t{n_cloths}\t{n_sub}\t{step_mode}\t{h_val:.6f}\t{min_it}\t{max_it}\t{last_dt:.6f}\t"
                        f"{target_time:.6f}\t{sim_time:.6f}\t{acc_rem:.6f}\t{max_vel:.3f}\t{n_psets}\t"
                        f"{ps['n_total']}\t{ps['n_pinned']}\t{ps['n_free']}\t"
                        f"{ps['vel_rms']:.5f}\t{ps['vel_max']:.5f}\t{ps['rel_disp_rms']:.5f}\t"
                        f"{ps['tip_rx']:.5f}\t{ps['tip_ry']:.5f}\t{ps['tip_rz']:.5f}\t"
                        f"{ps['tip_vx']:.5f}\t{ps['tip_vy']:.5f}\t{ps['tip_vz']:.5f}\n"
                    )

                rem = interval - (time.perf_counter() - t_loop)
                if rem > 0.0008:
                    time.sleep(rem)
    finally:
        kernel32.CloseHandle(hproc)

    summary = {
        "pid": pid,
        "module_base": hex(base),
        "frames_sampled": frames_sampled,
        "elapsed_s": round(time.perf_counter() - t_start, 3),
        "outer_pool_meta": outer_pool_meta,
        "inner_pool_meta": inner_pool_meta,
        "max_outer_active": max_outer_active,
        "max_inner_active": max_inner_active,
        "max_inner_with_sim": max_inner_with_sim,
        "step_modes_seen": step_modes_seen,
        "iters_seen": iters_seen,
        "h_histogram_top15": sorted(h_histogram.items(), key=lambda kv: -kv[1])[:15],
        "budget_dist_thresh": dist_thresh_snapshot,
        "budget_hi_lo_ms": budget_hi_lo_snapshot,
        "budget_mean_ms_range": [budget_mean_min, budget_mean_max] if budget_mean_max >= budget_mean_min else None,
        "budget_throttle_range": [throttle_min, throttle_max] if throttle_max >= throttle_min else None,
        "outer_ka3_event_count": len(outer_ka3_events),
        "outer_ka4_event_count": len(outer_ka4_events),
        "outer_fade_event_count": len(outer_fade_events),
        "outer_ka3_events_sample": outer_ka3_events[:120],
        "outer_ka4_events_sample": outer_ka4_events[:120],
        "outer_fade_events_sample": outer_fade_events[:120],
        "unique_sims_seen": len(seen_sims),
        "top_sims": sorted(seen_sims.values(), key=lambda x: (-x["samples"], -x["n_free"]))[:20],
    }
    sum_path.write_text(json.dumps(summary, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
