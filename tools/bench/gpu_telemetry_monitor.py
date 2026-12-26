#!/usr/bin/env python3
"""External vendor-neutral Windows PDH + optional read-only ADL2 GPU telemetry monitor.

Samples target PID at 5 Hz (200 ms) without touching the game runtime:
  - Windows GetProcessMemoryInfo (PrivateUsage / WorkingSetSize / PeakWorkingSetSize)
  - Windows PDH GPU Engine Utilization (3D & Compute engines for target PID)
  - Optional external read-only ADL2 PMLogData (GFX clock, Mem clock, HW GFX/Mem activity %,
    edge/hotspot temperature, board power) when atiadlxx.dll is present on the host.
"""
import argparse
import ctypes as ct
import os
import sys
import time
from ctypes import byref, c_char, c_double, c_int, c_long, c_size_t, c_uint32, c_ulong, c_void_p, c_wchar_p, CFUNCTYPE, Structure

kernel32 = ct.WinDLL("kernel32", use_last_error=True)
psapi = ct.WinDLL("psapi", use_last_error=True)
pdh = ct.WinDLL("pdh", use_last_error=True)

PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
STILL_ACTIVE = 259
PDH_FMT_DOUBLE = 0x00000200


class PROCESS_MEMORY_COUNTERS_EX(Structure):
    _fields_ = [
        ("cb", c_ulong),
        ("PageFaultCount", c_ulong),
        ("PeakWorkingSetSize", c_size_t),
        ("WorkingSetSize", c_size_t),
        ("QuotaPeakPagedPoolUsage", c_size_t),
        ("QuotaPagedPoolUsage", c_size_t),
        ("QuotaPeakNonPagedPoolUsage", c_size_t),
        ("QuotaNonPagedPoolUsage", c_size_t),
        ("PagefileUsage", c_size_t),
        ("PeakPagefileUsage", c_size_t),
        ("PrivateUsage", c_size_t),
    ]


class PDH_FMT_COUNTERVALUE(Structure):
    _fields_ = [("CStatus", c_ulong), ("doubleValue", c_double)]


class PDH_FMT_COUNTERVALUE_ITEM_W(Structure):
    _fields_ = [("szName", c_wchar_p), ("FmtValue", PDH_FMT_COUNTERVALUE)]


kernel32.OpenProcess.argtypes = [c_ulong, c_int, c_ulong]
kernel32.OpenProcess.restype = c_void_p
kernel32.CloseHandle.argtypes = [c_void_p]
kernel32.GetExitCodeProcess.argtypes = [c_void_p, ct.POINTER(c_ulong)]
psapi.GetProcessMemoryInfo.argtypes = [c_void_p, ct.POINTER(PROCESS_MEMORY_COUNTERS_EX), c_ulong]

pdh.PdhOpenQueryW.argtypes = [c_wchar_p, c_void_p, ct.POINTER(c_void_p)]
pdh.PdhAddEnglishCounterW.argtypes = [c_void_p, c_wchar_p, c_void_p, ct.POINTER(c_void_p)]
pdh.PdhCollectQueryData.argtypes = [c_void_p]
pdh.PdhGetFormattedCounterArrayW.argtypes = [
    c_void_p, c_ulong, ct.POINTER(c_ulong), ct.POINTER(c_ulong), c_void_p
]
pdh.PdhCloseQuery.argtypes = [c_void_p]


class AdlSampler:
    """Optional external read-only ADL2 PMLogData reader (never loaded inside game process)."""

    def __init__(self):
        self.adl = None
        self.ctx = c_void_p()
        self.adapter_idx = -1
        self.adapter_name = ""
        try:
            self.adl = ct.WinDLL("atiadlxx.dll")
            msvcrt = ct.cdll.msvcrt
            msvcrt.malloc.restype = c_void_p
            msvcrt.malloc.argtypes = [c_size_t]
            self._alloc_cb = CFUNCTYPE(c_void_p, c_int)(lambda sz: msvcrt.malloc(sz))
            if self.adl.ADL2_Main_Control_Create(self._alloc_cb, 1, byref(self.ctx)) != 0:
                self.adl = None
                return

            class AdapterInfo(Structure):
                _fields_ = [
                    ("iSize", c_int), ("iAdapterIndex", c_int), ("strUDID", c_char * 256),
                    ("iBusNumber", c_int), ("iDeviceNumber", c_int), ("iFunctionNumber", c_int),
                    ("iVendorID", c_int), ("strAdapterName", c_char * 256), ("strDisplayName", c_char * 256),
                    ("iPresent", c_int), ("iExist", c_int), ("strDriverPath", c_char * 256),
                    ("strDriverPathExt", c_char * 256), ("strPNPString", c_char * 256),
                    ("iOSDisplayIndex", c_int),
                ]

            n = c_int(0)
            self.adl.ADL2_Adapter_NumberOfAdapters_Get(self.ctx, byref(n))
            arr = (AdapterInfo * n.value)()
            for i in range(n.value):
                arr[i].iSize = ct.sizeof(AdapterInfo)
            self.adl.ADL2_Adapter_AdapterInfo_Get(self.ctx, arr, ct.sizeof(arr))
            # Prefer discrete GPU (e.g. RX 9070, non-iGPU)
            best = None
            seen = set()
            for a in arr:
                k = (a.iBusNumber, a.iDeviceNumber)
                if k in seen:
                    continue
                seen.add(k)
                nm = a.strAdapterName.decode("ascii", "ignore")
                if "RX " in nm or "Radeon RX" in nm or "PRO " in nm:
                    best = (a.iAdapterIndex, nm)
                    break
                if best is None:
                    best = (a.iAdapterIndex, nm)
            if best is not None:
                self.adapter_idx, self.adapter_name = best
        except Exception:
            self.adl = None

    def read(self):
        if self.adl is None or self.adapter_idx < 0:
            return (-1, -1, -1, -1, -1, -1, -1)

        class ADLSingleSensorData(Structure):
            _fields_ = [("supported", c_int), ("value", c_int)]

        class ADLPMLogDataOutput(Structure):
            _fields_ = [("size", c_int), ("sensors", ADLSingleSensorData * 256)]

        pm = ADLPMLogDataOutput()
        pm.size = ct.sizeof(pm)
        if self.adl.ADL2_New_QueryPMLogData_Get(self.ctx, self.adapter_idx, byref(pm)) != 0:
            return (-1, -1, -1, -1, -1, -1, -1)

        def s(idx):
            return pm.sensors[idx].value if pm.sensors[idx].supported else -1

        # ADL_PMLOG_SENSORS: 1=CLK_GFXCLK, 2=CLK_MEMCLK, 8=TEMP_EDGE, 19=ACT_GFX, 20=ACT_MEM,
        # 27=TEMP_HOTSPOT (or 9=TEMP_MEM), 73=BOARD_POWER (fallback 58/38 if 73 unsupported)
        pwr = s(73)
        if pwr < 0:
            pwr = s(58)
        if pwr < 0:
            pwr = s(38)
        return (s(1), s(2), s(19), s(20), s(8), s(27), pwr)

    def close(self):
        if self.adl is not None and self.ctx:
            try:
                self.adl.ADL2_Main_Control_Destroy(self.ctx)
            except Exception:
                pass


def pdh_read_pid_engines(counter_handle, pid_prefix):
    buf_sz = c_ulong(0)
    item_cnt = c_ulong(0)
    pdh.PdhGetFormattedCounterArrayW(counter_handle, PDH_FMT_DOUBLE, byref(buf_sz), byref(item_cnt), None)
    if buf_sz.value == 0:
        return 0.0, 0.0, 0.0
    buf = ct.create_string_buffer(buf_sz.value)
    rc = pdh.PdhGetFormattedCounterArrayW(counter_handle, PDH_FMT_DOUBLE, byref(buf_sz), byref(item_cnt), buf)
    if rc != 0:
        return 0.0, 0.0, 0.0
    items = ct.cast(buf, ct.POINTER(PDH_FMT_COUNTERVALUE_ITEM_W))
    u3d = 0.0
    ucomp = 0.0
    ucopy = 0.0
    for i in range(item_cnt.value):
        nm = items[i].szName or ""
        if pid_prefix not in nm:
            continue
        val = items[i].FmtValue.doubleValue
        if val < 0.0 or val > 100.0:
            continue
        low = nm.lower()
        if "engtype_3d" in low:
            u3d += val
        elif "engtype_compute" in low:
            ucomp += val
        elif "engtype_copy" in low:
            ucopy += val
    return min(u3d, 100.0), min(ucomp, 100.0), min(ucopy, 100.0)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--pid", type=int, required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--interval-ms", type=int, default=200)
    ap.add_argument("--max-sec", type=float, default=300.0)
    args = ap.parse_args()

    hproc = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, args.pid)
    if not hproc:
        sys.exit(0)

    q = c_void_p()
    c_eng = c_void_p()
    pdh_ok = False
    if pdh.PdhOpenQueryW(None, None, byref(q)) == 0:
        if pdh.PdhAddEnglishCounterW(q, r"\GPU Engine(*)\Utilization Percentage", None, byref(c_eng)) == 0:
            pdh.PdhCollectQueryData(q)
            pdh_ok = True

    adl = AdlSampler()
    pid_prefix = f"pid_{args.pid}_"
    t0 = time.perf_counter()
    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w", encoding="utf-8", buffering=1) as f:
        f.write(
            "t_sec\tpdh_3d_pct\tpdh_comp_pct\tpdh_copy_pct\t"
            "gfx_clk_mhz\tmem_clk_mhz\tgfx_act_pct\tmem_act_pct\t"
            "temp_edge_c\ttemp_hot_c\tpower_w\tcommit_mb\tws_mb\tpeak_ws_mb\n"
        )
        while True:
            ec = c_ulong(0)
            if not kernel32.GetExitCodeProcess(hproc, byref(ec)) or ec.value != STILL_ACTIVE:
                break
            dt = time.perf_counter() - t0
            if dt > args.max_sec:
                break
            u3d = ucomp = ucopy = -1.0
            if pdh_ok and pdh.PdhCollectQueryData(q) == 0:
                u3d, ucomp, ucopy = pdh_read_pid_engines(c_eng, pid_prefix)
            gclk, mclk, gact, mact, te, th, pwr = adl.read()
            pmc = PROCESS_MEMORY_COUNTERS_EX()
            pmc.cb = ct.sizeof(pmc)
            cm = ws = pws = 0.0
            if psapi.GetProcessMemoryInfo(hproc, byref(pmc), pmc.cb):
                cm = pmc.PrivateUsage / (1024.0 * 1024.0)
                ws = pmc.WorkingSetSize / (1024.0 * 1024.0)
                pws = pmc.PeakWorkingSetSize / (1024.0 * 1024.0)
            f.write(
                f"{dt:.3f}\t{u3d:.2f}\t{ucomp:.2f}\t{ucopy:.2f}\t"
                f"{gclk}\t{mclk}\t{gact}\t{mact}\t{te}\t{th}\t{pwr}\t"
                f"{cm:.1f}\t{ws:.1f}\t{pws:.1f}\n"
            )
            time.sleep(args.interval_ms / 1000.0)

    adl.close()
    if pdh_ok:
        pdh.PdhCloseQuery(q)
    kernel32.CloseHandle(hproc)


if __name__ == "__main__":
    main()
