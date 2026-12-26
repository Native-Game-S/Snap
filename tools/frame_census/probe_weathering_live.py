#!/usr/bin/env python3
"""Round 63: Pure External Read-Only Weathering Live Memory Probe (ReadProcessMemory ONLY).

ZERO code injection, ZERO hooks, ZERO edits to gta6_native.dll, gta6_platform.dll, or gta6pc.exe.
Samples live CPU state of:
  - fwTimer (0x0abbef40..0x0abbef58): main_ms, main_seq, dt_game, inv_dt
  - g_weather (0x0ab45eb8 weather table dump once on attach; 0x0ab46190 prev/next/interp;
    0x0ab46204 rain, 0x0ab46208 snow, 0x0ab49fb0, 0x0ab4b670)
  - Weathering CPU state & CB source globals:
      * 0x0876f800 (tick_3hz), 0x0876f804 (tick_4hz -> CB+28)
      * 0x0876f8c8 (enabled), 0x0876f8cc, 0x0876f8d0 (rate_3hz)
      * 0x0876f8dc (CB+152 decay_B, default 0.80)
      * 0x0876f8e0 (globalCB+492 threshold)
      * 0x0876f8e4 (CB+48 decay_A, default 0.97)
      * 0x0876f8e8 (CB+52 drop_thresh, default 0.65)
      * 0x0876f8ec (rate_4hz, default 4.0)
      * 0x0876f91c (rain_thresh), 0x0876f92c (wet_up_rate), 0x0876f930 (wet_down_rate)
      * 0x0876f934 (wet_thresh1 -> globalCB+520.lo), 0x0876f938 (wet_thresh2 -> globalCB+520.hi)
      * 0x0876f93c (reset_countdown -> CB+44), 0x0876f940 (cs_dispatched_flag)
      * 0x0876f944 (wetness_fade -> globalCB+0x7c), 0x0876f948 (tick_3hz_copy -> CB+56)
      * 0x0876f94c..f951 (pause, shelter, veh, flags -> CB+0, CB+4)
      * 0x0876f954..f958 (wet_fade_vec -> CB+160..164)
      * 0x06b4e100..06b4e110 (wetness fade up/down rates)
      * 0x0876f2a0 (grcBuffer CB header & live GPU/CPU backing pointer if mapped)
"""
from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
import json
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
RVA_FWTIMER_INV_DT = 0x0ABBEF54

RVA_WEATHER_TYPES_CAP = 0x0AB45EB0
RVA_WEATHER_TYPES_CNT = 0x0AB45EB4
RVA_WEATHER_TYPES_PTR = 0x0AB45EB8
RVA_WEATHER_PREV_IDX = 0x0AB46190
RVA_WEATHER_NEXT_IDX = 0x0AB46194
RVA_WEATHER_INTERP = 0x0AB46198
RVA_WEATHER_RAIN = 0x0AB46204
RVA_WEATHER_SNOW = 0x0AB46208
RVA_WEATHER_SNOW_A = 0x0AB49FB0
RVA_WEATHER_SNOW_B = 0x0AB4B670

RVA_W_CB_OBJ = 0x0876F2A0
RVA_W_TICK_3HZ = 0x0876F800
RVA_W_TICK_4HZ = 0x0876F804
RVA_W_STATE_BASE = 0x0876F8C8  # read 0x98 bytes (0x0876f8c8..0x0876f95f)
RVA_W_RATES_6B4 = 0x06B4E100   # 4 floats: fade_up, ?, fade_down, ?

KNOWN_WEATHER_NAMES = [
    "EXTRASUNNY", "CLEAR", "CLOUDS", "SMOG", "FOGGY", "OVERCAST", "RAIN",
    "THUNDER", "CLEARING", "NEUTRAL", "SNOW", "BLIZZARD", "SNOWLIGHT", "XMAS",
    "HALLOWEEN", "HURRICANE", "STORM", "DRIZZLE", "SHOWER", "SUNNY",
    "MISTY", "HAZY", "WINDY", "TROPICAL_STORM", "HEAVY_RAIN", "LIGHT_RAIN",
    "PARTLY_CLOUDY", "MOSTLY_CLOUDY", "THUNDERSTORM", "CLEAR_SKY",
    "SUNNY_WARM", "RAIN_LIGHT", "RAIN_HEAVY", "STORM_HEAVY", "SQUALL",
    "DOWNPOUR", "MONSOON", "SPRINKLE", "HUMID", "DRY", "BREEZY", "GALE",
]


def joaat(s: str) -> int:
    h = 0
    for b in s.lower().encode("ascii"):
        h = (h + b) & 0xFFFFFFFF
        h = (h + (h << 10)) & 0xFFFFFFFF
        h ^= (h >> 6)
    h = (h + (h << 3)) & 0xFFFFFFFF
    h ^= (h >> 11)
    h = (h + (h << 15)) & 0xFFFFFFFF
    return h


HASH_TO_WEATHER = {joaat(w): w for w in KNOWN_WEATHER_NAMES}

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


def dump_weather_table(hproc: int, base: int) -> list[dict]:
    hdr = rpm(hproc, base + RVA_WEATHER_TYPES_CAP, 16)
    if not hdr:
        return []
    cap, cnt, ptr = struct.unpack_from("<IIQ", hdr, 0)
    if ptr < 0x10000 or cnt == 0 or cnt > 256:
        return []
    raw = rpm(hproc, ptr, cnt * 0x38)
    if not raw:
        return []
    out = []
    for i in range(cnt):
        o = i * 0x38
        h = struct.unpack_from("<I", raw, o)[0]
        cfg_ptr = struct.unpack_from("<Q", raw, o + 0x28)[0]
        rain_cfg = None
        if cfg_ptr > 0x10000:
            cb = rpm(hproc, cfg_ptr, 0x120)
            if cb:
                # +0x10 and +0x14 seen at 0x01d90749 / 0x01d90787; +0xa0 seen at 0x00ce91c9
                f10, f14, f18, f1c = struct.unpack_from("<4f", cb, 0x10)
                fa0 = struct.unpack_from("<8f", cb, 0xA0)
                rain_cfg = {
                    "f10_1c": [round(x, 4) if abs(x) < 1e6 else None for x in (f10, f14, f18, f1c)],
                    "fa0_bc": [round(x, 4) if abs(x) < 1e6 else None for x in fa0],
                }
        out.append({
            "idx": i,
            "hash": f"0x{h:08x}",
            "name": HASH_TO_WEATHER.get(h, ""),
            "cfg": rain_cfg,
        })
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, help="Output JSONL path")
    ap.add_argument("--summary", required=True, help="Output summary JSON path")
    ap.add_argument("--hz", type=float, default=120.0)
    ap.add_argument("--wait-sec", type=float, default=90.0)
    ap.add_argument("--max-sec", type=float, default=160.0)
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
    last_seq = None
    weather_table = []

    cb48_vals = set()
    cb152_vals = set()
    cb52_vals = set()
    rain_min, rain_max = 1e9, -1e9
    wet_fade_min, wet_fade_max = 1e9, -1e9
    wet_t1_min, wet_t1_max = 1e9, -1e9
    wet_t2_min, wet_t2_max = 1e9, -1e9
    dispatched_true = 0
    is_raining_true = 0
    rates_snapshot = None
    cb_hdr_hex = None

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

                w_idx_b = rpm(hproc, base + RVA_WEATHER_PREV_IDX, 12)
                w_rain_b = rpm(hproc, base + RVA_WEATHER_RAIN, 8)
                w_snow_a_b = rpm(hproc, base + RVA_WEATHER_SNOW_A, 4)
                w_snow_b_b = rpm(hproc, base + RVA_WEATHER_SNOW_B, 4)
                ticks_b = rpm(hproc, base + RVA_W_TICK_3HZ, 8)
                st_b = rpm(hproc, base + RVA_W_STATE_BASE, 0x98)
                r6b4_b = rpm(hproc, base + RVA_W_RATES_6B4, 16)
                if not (w_idx_b and w_rain_b and ticks_b and st_b and r6b4_b):
                    break

                w_prev, w_next, w_interp = struct.unpack_from("<iif", w_idx_b, 0)
                rain, snow = struct.unpack_from("<ff", w_rain_b, 0)
                snow_a = struct.unpack_from("<f", w_snow_a_b, 0)[0] if w_snow_a_b else 0.0
                snow_b = struct.unpack_from("<f", w_snow_b_b, 0)[0] if w_snow_b_b else 0.0
                tick_3hz, tick_4hz = struct.unpack_from("<II", ticks_b, 0)

                # Offsets relative to RVA_W_STATE_BASE = 0x0876F8C8:
                enabled = st_b[0x00]
                f8cc, rate_3hz = struct.unpack_from("<ff", st_b, 0x04)         # 0x876f8cc, 0x876f8d0
                cb152_decay_b, f8e0_thresh, cb48_decay_a, cb52_thresh, rate_4hz = struct.unpack_from("<5f", st_b, 0x14)
                rain_thresh = struct.unpack_from("<f", st_b, 0x54)[0]          # 0x876f91c
                wet_up_rate, wet_down_rate, wet_t1, wet_t2 = struct.unpack_from("<4f", st_b, 0x64)
                reset_cnt = struct.unpack_from("<i", st_b, 0x74)[0]            # 0x876f93c
                cs_disp_flag = st_b[0x78]                                      # 0x876f940
                wet_fade = struct.unpack_from("<f", st_b, 0x7C)[0]             # 0x876f944
                cb56_tick3 = struct.unpack_from("<I", st_b, 0x80)[0]           # 0x876f948
                b_pause, b_shelter, b_veh, b_f94f, b_f950, b_f951 = struct.unpack_from("<6B", st_b, 0x84)
                cb160_a, cb160_b = struct.unpack_from("<ff", st_b, 0x8C)       # 0x876f954..58
                r6b4 = struct.unpack_from("<4f", r6b4_b, 0)

                if not weather_table and cs_disp_flag == 1:
                    weather_table = dump_weather_table(hproc, base)
                if cb_hdr_hex is None and cs_disp_flag == 1:
                    cb_b = rpm(hproc, base + RVA_W_CB_OBJ, 0x40)
                    if cb_b:
                        cb_hdr_hex = cb_b.hex()

                is_rain = (rain >= rain_thresh) and (snow_a == 0.0 or snow_b == 0.0)
                if cs_disp_flag == 1:
                    dispatched_true += 1
                if is_rain:
                    is_raining_true += 1

                cb48_vals.add(round(cb48_decay_a, 7))
                cb152_vals.add(round(cb152_decay_b, 7))
                cb52_vals.add(round(cb52_thresh, 7))
                rain_min, rain_max = min(rain_min, rain), max(rain_max, rain)
                wet_fade_min, wet_fade_max = min(wet_fade_min, wet_fade), max(wet_fade_max, wet_fade)
                wet_t1_min, wet_t1_max = min(wet_t1_min, wet_t1), max(wet_t1_max, wet_t1)
                wet_t2_min, wet_t2_max = min(wet_t2_min, wet_t2), max(wet_t2_max, wet_t2)
                rates_snapshot = {
                    "rate_3hz": round(rate_3hz, 6),
                    "rate_4hz": round(rate_4hz, 6),
                    "rain_thresh": round(rain_thresh, 6),
                    "f8e0_thresh": round(f8e0_thresh, 6),
                    "wet_up_rate_f92c": round(wet_up_rate, 6),
                    "wet_down_rate_f930": round(wet_down_rate, 6),
                    "fade_up_6b4e100": round(r6b4[0], 6),
                    "f_6b4e104": round(r6b4[1], 6),
                    "fade_down_6b4e108": round(r6b4[2], 6),
                    "f_6b4e10c": round(r6b4[3], 6),
                }

                rec = {
                    "t": round(t_now, 5),
                    "ms": main_ms,
                    "seq": main_seq,
                    "dt": round(dt_game, 6),
                    "w": [w_prev, w_next, round(w_interp, 4)],
                    "rain": round(rain, 5),
                    "snow": round(snow, 5),
                    "is_rain": int(is_rain),
                    "en": enabled,
                    "disp": cs_disp_flag,
                    "cb48": round(cb48_decay_a, 7),
                    "cb152": round(cb152_decay_b, 7),
                    "cb52": round(cb52_thresh, 6),
                    "cb28": tick_4hz,
                    "cb56": cb56_tick3,
                    "cb44_cnt": reset_cnt,
                    "cb0_veh": b_veh,
                    "cb4_sh": b_shelter,
                    "pause": b_pause,
                    "cb160": [round(cb160_a, 5), round(cb160_b, 5)],
                    "wet_fade": round(wet_fade, 5),
                    "wet_t1": round(wet_t1, 5),
                    "wet_t2": round(wet_t2, 5),
                }
                fout.write(json.dumps(rec) + "\n")
                samples += 1
                time.sleep(interval * 0.5)
    finally:
        kernel32.CloseHandle(hproc)

    out_sum = {
        "pid": pid,
        "base": hex(base),
        "samples": samples,
        "dispatched_true": dispatched_true,
        "is_raining_true": is_raining_true,
        "cb48_unique_values": sorted(cb48_vals)[:20],
        "cb152_unique_values": sorted(cb152_vals)[:20],
        "cb52_unique_values": sorted(cb52_vals)[:20],
        "rain_range": [round(rain_min, 5), round(rain_max, 5)] if samples else None,
        "wet_fade_range": [round(wet_fade_min, 5), round(wet_fade_max, 5)] if samples else None,
        "wet_t1_range": [round(wet_t1_min, 5), round(wet_t1_max, 5)] if samples else None,
        "wet_t2_range": [round(wet_t2_min, 5), round(wet_t2_max, 5)] if samples else None,
        "rates_snapshot": rates_snapshot,
        "cb_obj_hdr_hex": cb_hdr_hex,
        "weather_table_count": len(weather_table),
        "weather_table": weather_table,
    }
    Path(args.summary).write_text(json.dumps(out_sum, indent=2), encoding="utf-8")
    print(json.dumps({k: v for k, v in out_sum.items() if k != "weather_table"}, indent=2))
    if weather_table:
        named = [w for w in weather_table if w["name"]]
        print(f"Weather table ({len(weather_table)} entries, {len(named)} known names):")
        for w in weather_table:
            if w["name"] or w["idx"] < 20:
                f10 = w["cfg"]["f10_1c"] if w["cfg"] else None
                print(f"  [{w['idx']:2d}] {w['hash']} {w['name']:15s} f10={f10}")


if __name__ == "__main__":
    main()
