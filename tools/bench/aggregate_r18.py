#!/usr/bin/env python3
"""Aggregate Round 18 multi-scene, multi-resolution performance & memory data.

Reads build/runs/r18/* outputs:
  - Clean runs (ProfileOn=0): frame_times_3d.tsv (t_settle 2..32s or driving t_anc 78..108s)
  - Lite runs (ProfileOn=lite): profile_report.txt, vram_ledger.tsv, gpu_telemetry.tsv, gta6_native.log (MEM_BREAKDOWN, PSO misses)
  - Full runs (ProfileOn=1): profile_report.txt (GPU Top-30 passes, full AGENTS §4 descriptors/streaming), vram_ledger.tsv, gta6_native.log
"""
import argparse
import csv
import glob
import math
import os
import re
import sys
from pathlib import Path
import numpy as np
from PIL import Image, ImageDraw

REPO = Path(__file__).resolve().parents[2]
R18_ROOT = REPO / "build" / "runs" / "r18"


def load_frame_times(run_dir: Path, mode: str = "settle", w0: float = 2.0, w1: float = 32.0):
    """Return unclipped frame_ms array in the requested 30s steady window."""
    tsv = run_dir / "frame_times_3d.tsv"
    if not tsv.exists():
        return np.array([], dtype=np.float64)
    vals = []
    with tsv.open(encoding="utf-8", newline="") as f:
        rdr = csv.DictReader(f, delimiter="\t")
        for r in rdr:
            try:
                t_val = float(r["t_settle_sec"]) if mode == "settle" and "t_settle_sec" in r else float(r.get("t_anc_sec", r.get("t_anc", "-1")))
                fm = float(r.get("frame_ms", r.get("ms", "0")))
            except (ValueError, KeyError):
                continue
            if w0 <= t_val <= w1 and fm > 0:
                vals.append(fm)
    return np.asarray(vals, dtype=np.float64)


def frame_stats(arr: np.ndarray):
    if len(arr) == 0:
        return None
    s = np.sort(arr)
    n1 = max(1, int(round(len(arr) * 0.01)))
    avg = float(np.mean(arr))
    return {
        "n": int(len(arr)),
        "avg": avg,
        "fps": 1000.0 / avg,
        "med": float(np.median(arr)),
        "p90": float(np.percentile(arr, 90)),
        "p99": float(np.percentile(arr, 99)),
        "low1": float(np.mean(s[-n1:])),
        "max": float(np.max(arr)),
        "gt33": int(np.sum(arr > 33.333)),
        "gt50": int(np.sum(arr > 50.0)),
    }


def parse_gpu_telemetry(run_dir: Path, t_lo_rel: float = None, t_hi_rel: float = None):
    """Parse external gpu_telemetry.tsv during the 3D steady window."""
    tel = run_dir / "gpu_telemetry.tsv"
    if not tel.exists():
        return None
    # Align wall time with PROFILE window via gta6_native.log timestamps
    logp = run_dir / "gta6_native.log"
    w_lo, w_hi = 0.0, 1e9
    if logp.exists():
        txt = logp.read_text(encoding="utf-8", errors="replace")
        m0 = re.search(r"\[\s*([\d\.]+)s\] \[native\] PROFILE: Entered 3D steady-state window", txt)
        m1 = re.search(r"\[\s*([\d\.]+)s\] \[native\] PROFILE: Completed 3D steady-state window", txt)
        if m0 and m1:
            w_lo, w_hi = float(m0.group(1)), float(m1.group(1))
    if t_lo_rel is not None:
        w_lo = t_lo_rel
    if t_hi_rel is not None:
        w_hi = t_hi_rel

    rows = []
    with tel.open(encoding="utf-8", newline="") as f:
        rdr = csv.DictReader(f, delimiter="\t")
        for r in rdr:
            t = float(r["t_sec"])
            if w_lo <= t <= w_hi:
                rows.append({k: float(v) for k, v in r.items()})
    if not rows:
        return None

    def med_pos(key):
        vs = [r[key] for r in rows if r[key] >= 0]
        return float(np.mean(vs)) if vs else -1.0

    def p50_pos(key):
        vs = [r[key] for r in rows if r[key] >= 0]
        return float(np.median(vs)) if vs else -1.0

    return {
        "n": len(rows),
        "pdh_3d_avg": med_pos("pdh_3d_pct"),
        "pdh_comp_avg": med_pos("pdh_comp_pct"),
        "gfx_clk_avg": med_pos("gfx_clk_mhz"),
        "gfx_clk_med": p50_pos("gfx_clk_mhz"),
        "mem_clk_avg": med_pos("mem_clk_mhz"),
        "gfx_act_avg": med_pos("gfx_act_pct"),
        "mem_act_avg": med_pos("mem_act_pct"),
        "temp_edge_avg": med_pos("temp_edge_c"),
        "power_w_avg": med_pos("power_w"),
        "commit_max_mb": max(r["commit_mb"] for r in rows),
        "ws_max_mb": max(r["ws_mb"] for r in rows),
        "peak_ws_mb": max(r["peak_ws_mb"] for r in rows),
    }


def parse_vram_ledger(run_dir: Path, t_anc_lo: float = None, t_anc_hi: float = None):
    p = run_dir / "vram_ledger.tsv"
    if not p.exists():
        return None
    logp = run_dir / "gta6_native.log"
    if t_anc_lo is None and logp.exists():
        txt = logp.read_text(encoding="utf-8", errors="replace")
        m0 = re.search(r"PROFILE: Entered 3D steady-state window.*?t_anc=([\d\.]+)s", txt)
        m1 = re.search(r"PROFILE: Completed 3D steady-state window.*?t_anc=([\d\.]+)s", txt)
        if m0 and m1:
            t_anc_lo, t_anc_hi = float(m0.group(1)), float(m1.group(1))
    rows = []
    all_rows = []
    with p.open(encoding="utf-8", newline="") as f:
        rdr = csv.DictReader(f, delimiter="\t")
        for r in rdr:
            try:
                d = {k: float(v) for k, v in r.items()}
            except ValueError:
                continue
            all_rows.append(d)
            if t_anc_lo is not None and t_anc_hi is not None:
                if t_anc_lo <= d.get("t_anc", -1) <= t_anc_hi:
                    rows.append(d)
    use = rows if rows else all_rows[-10:]
    if not use:
        return None

    def mean_c(k):
        return float(np.mean([r.get(k, 0.0) for r in use]))

    peak_local = max(r.get("dxgi_local_mb", 0.0) for r in all_rows)
    return {
        "samples": len(use),
        "dxgi_local_avg": mean_c("dxgi_local_mb"),
        "dxgi_local_peak": peak_local,
        "dxgi_budget_avg": mean_c("dxgi_budget_mb"),
        "dxgi_nonlocal_avg": mean_c("dxgi_nonlocal_mb"),
        "dxgi_nonlocal_peak": max(r.get("dxgi_nonlocal_mb", 0.0) for r in all_rows),
        "tex_total": mean_c("tex_placed_heap_local_mb") + mean_c("tex_tile_heap_local_mb") + mean_c("tex_committed_local_mb"),
        "tex_placed": mean_c("tex_placed_heap_local_mb"),
        "tex_tile": mean_c("tex_tile_heap_local_mb"),
        "tex_committed": mean_c("tex_committed_local_mb"),
        "rt_ds_uav": mean_c("img_rt_ds_uav_local_mb") + mean_c("img_default_local_mb") + mean_c("img_companion_local_mb") + mean_c("swapchain_local_mb"),
        "img_rt_ds_uav": mean_c("img_rt_ds_uav_local_mb"),
        "img_default": mean_c("img_default_local_mb"),
        "img_companion": mean_c("img_companion_local_mb"),
        "swapchain": mean_c("swapchain_local_mb"),
        "buffers": mean_c("big0_buf_local_mb") + mean_c("big0_heap_local_mb") + mean_c("buf_slab_local_mb") + mean_c("buf_ded_local_mb") + mean_c("memsup_buf_local_mb"),
        "big0": mean_c("big0_buf_local_mb") + mean_c("big0_heap_local_mb"),
        "buf_slab_ded": mean_c("buf_slab_local_mb") + mean_c("buf_ded_local_mb"),
        "rtas": mean_c("dxr_rtas_local_mb"),
        "desc_heap": mean_c("desc_heap_local_mb") + mean_c("desc_null_backing_local_mb"),
        "pso": mean_c("pso_local_mb"),
        "upload": mean_c("tex_upload_local_mb") + mean_c("img_init_local_mb") + mean_c("img_readback_local_mb"),
        "ledger_local": mean_c("ledger_local_mb"),
        "unattributed": mean_c("unattributed_local_mb"),
    }


def parse_mem_breakdown(run_dir: Path):
    logp = run_dir / "gta6_native.log"
    if not logp.exists():
        return None
    txt = logp.read_text(encoding="utf-8", errors="replace")
    blocks = list(re.finditer(r"MEM_BREAKDOWN \[[^\]]+\].*?(?=\n\[\s*[\d\.]+s\] \[native\] (?!  \[)|\Z)", txt, re.S))
    if not blocks:
        return None
    blk = blocks[-1].group(0)
    out = {"raw": blk}
    def grab(pat, key, idx=1):
        m = re.search(pat, blk)
        if m:
            out[key] = float(m.group(idx))
    grab(r"PrivateUsage=([\d\.]+) MiB", "commit_mb")
    grab(r"peak=([\d\.]+) MiB\) \| WorkingSet=", "peak_commit_mb")
    grab(r"WorkingSet=([\d\.]+) MiB \(peak=([\d\.]+) MiB\)", "ws_mb", 1)
    grab(r"WorkingSet=([\d\.]+) MiB \(peak=([\d\.]+) MiB\)", "peak_ws_mb", 2)
    grab(r"MEM_PRIVATE=([\d\.]+)M", "vq_private_mb")
    grab(r"MEM_IMAGE\(rw_cow=([\d\.]+)M, ro_rx=([\d\.]+)M\)", "vq_img_cow_mb", 1)
    grab(r"MEM_IMAGE\(rw_cow=([\d\.]+)M, ro_rx=([\d\.]+)M\)", "vq_img_ro_mb", 2)
    grab(r"MEM_MAPPED\(ro_files=([\d\.]+)M \[0 commit\], rw_views=([\d\.]+)M\)", "vq_map_ro_mb", 1)
    grab(r"MEM_MAPPED\(ro_files=([\d\.]+)M \[0 commit\], rw_views=([\d\.]+)M\)", "vq_map_rw_mb", 2)
    grab(r"Kernel\+WDDM_Section_Commit=([\d\.]+)M", "kernel_wddm_mb")
    grab(r"NativeVmem_Pool1=([\d\.]+)M", "vmem_pool1_mb")
    grab(r"Game_VirtualArenas\(<128G\)=([\d\.]+)M", "game_arenas_mb")
    grab(r"Game_HeapAlloc\(>=64K_valloc=([\d\.]+)M/\d+blk, <64K_heap=([\d\.]+)M/\d+blk, >=128G_valloc=([\d\.]+)M\)", "game_heap_lg_mb", 1)
    grab(r"Game_HeapAlloc\(>=64K_valloc=([\d\.]+)M/\d+blk, <64K_heap=([\d\.]+)M/\d+blk, >=128G_valloc=([\d\.]+)M\)", "game_heap_sm_mb", 2)
    grab(r"Game_HeapAlloc\(>=64K_valloc=([\d\.]+)M/\d+blk, <64K_heap=([\d\.]+)M/\d+blk, >=128G_valloc=([\d\.]+)M\)", "game_heap_hi_mb", 3)
    grab(r"ShadersPak_Vec=([\d\.]+)M\(mmap_ro=([\d\.]+)M\[0_commit\],idx=([\d\.]+)M,names=([\d\.]+)M\)", "shaders_vec_mb", 1)
    grab(r"ShadersPak_Vec=([\d\.]+)M\(mmap_ro=([\d\.]+)M\[0_commit\],idx=([\d\.]+)M,names=([\d\.]+)M\)", "shaders_mmap_mb", 2)
    grab(r"ShadersPak_Vec=([\d\.]+)M\(mmap_ro=([\d\.]+)M\[0_commit\],idx=([\d\.]+)M,names=([\d\.]+)M\)", "shaders_idx_mb", 3)
    grab(r"ShadersPak_Vec=([\d\.]+)M\(mmap_ro=([\d\.]+)M\[0_commit\],idx=([\d\.]+)M,names=([\d\.]+)M\)", "shaders_names_mb", 4)
    grab(r"PsoCache_Vec=([\d\.]+)M", "pso_cache_mb")
    grab(r"DescMeta=([\d\.]+)M\(mirror=([\d\.]+)M\)", "desc_meta_mb", 1)
    grab(r"DescMeta=([\d\.]+)M\(mirror=([\d\.]+)M\)", "desc_mirror_mb", 2)
    grab(r"TexSidecar_Idx=([\d\.]+)M\(zlib_tls=([\d\.]+)M, pak_mmap_ro=([\d\.]+)M", "sidecar_idx_mb", 1)
    grab(r"TexSidecar_Idx=([\d\.]+)M\(zlib_tls=([\d\.]+)M, pak_mmap_ro=([\d\.]+)M", "zlib_tls_mb", 2)
    grab(r"TexSidecar_Idx=([\d\.]+)M\(zlib_tls=([\d\.]+)M, pak_mmap_ro=([\d\.]+)M", "sidecar_mmap_mb", 3)
    grab(r"DStorage_Scratch=([\d\.]+)M", "ds_scratch_mb")
    grab(r"DefaultHeap_Commit=([\d\.]+)M\(alloc=[\d\.]+M, known_rust=([\d\.]+)M, crt_com_other=([\d\.]+)M\)", "def_heap_mb", 1)
    grab(r"DefaultHeap_Commit=([\d\.]+)M\(alloc=[\d\.]+M, known_rust=([\d\.]+)M, crt_com_other=([\d\.]+)M\)", "known_rust_mb", 2)
    grab(r"SecondaryHeaps_Commit=([\d\.]+)M", "sec_heap_mb")
    grab(r"WddmVidMm_UMD_VAlloc=([\d\.]+)M", "wddm_umd_mb")
    grab(r"ThreadStacks=([\d\.]+)M", "thread_stacks_mb")
    return out


def parse_profile_report(run_dir: Path):
    p = run_dir / "profile_report.txt"
    if not p.exists():
        return None
    txt = p.read_text(encoding="utf-8", errors="replace")
    out = {}
    def grab(pat, key, idx=1):
        m = re.search(pat, txt)
        if m:
            out[key] = float(m.group(idx))
    grab(r"Steady-State 3D:\s*([\d\.]+) ms/frame \(([\d\.]+) fps\)", "prof_avg_ms", 1)
    grab(r"Global GPU Busy Union =\s*([\d\.]+) ms/f \(([\d\.]+)% of frame\) \| GPU Idle =\s*([\d\.]+) ms/f", "gpu_busy_ms", 1)
    grab(r"Global GPU Busy Union =\s*([\d\.]+) ms/f \(([\d\.]+)% of frame\) \| GPU Idle =\s*([\d\.]+) ms/f", "gpu_busy_pct", 2)
    grab(r"Global GPU Busy Union =\s*([\d\.]+) ms/f \(([\d\.]+)% of frame\) \| GPU Idle =\s*([\d\.]+) ms/f", "gpu_idle_ms", 3)
    grab(r"Q_DIRECT_0=([\d\.]+) ms/f \| Q_COMPUTE_0\.\.3=([\d\.]+) ms/f \| Q_UPLOAD=([\d\.]+) ms/f", "q_dir_ms", 1)
    grab(r"Q_DIRECT_0=([\d\.]+) ms/f \| Q_COMPUTE_0\.\.3=([\d\.]+) ms/f \| Q_UPLOAD=([\d\.]+) ms/f", "q_comp_ms", 2)
    grab(r"Q_DIRECT_0=([\d\.]+) ms/f \| Q_COMPUTE_0\.\.3=([\d\.]+) ms/f \| Q_UPLOAD=([\d\.]+) ms/f", "q_up_ms", 3)
    grab(r"Render Thread Active CPU =\s*[\d\.]+ ms/f \([\d\.]+%, \d+ smp, cycle-exact=([\d\.]+) CPU-ms/f\)", "rt_active_cpu_ms", 1)
    grab(r"\[5B\] Render/Present Thread Exact Wait-Site RVA Breakdown \(Total Wait =\s*([\d\.]+) ms/f", "rt_wait_wall_ms", 1)
    grab(r"=== \[6\] WORKER THREADS ACTIVE CPU HOTSPOTS \(total=([\d\.]+) CPU-ms/f across (\d+) threads", "worker_cpu_ms", 1)
    grab(r"=== \[6\] WORKER THREADS ACTIVE CPU HOTSPOTS \(total=([\d\.]+) CPU-ms/f across (\d+) threads", "worker_threads", 2)
    grab(r"New Descriptors Created \(R7 metric\):\s*([\d\.]+)/f .*?persistent=([\d\.]+)/f .*?big0_transient=([\d\.]+)/f .*?inline_r0_views=([\d\.]+)/f", "desc_tot", 1)
    grab(r"New Descriptors Created \(R7 metric\):\s*([\d\.]+)/f .*?persistent=([\d\.]+)/f .*?big0_transient=([\d\.]+)/f .*?inline_r0_views=([\d\.]+)/f", "desc_pers", 2)
    grab(r"New Descriptors Created \(R7 metric\):\s*([\d\.]+)/f .*?persistent=([\d\.]+)/f .*?big0_transient=([\d\.]+)/f .*?inline_r0_views=([\d\.]+)/f", "desc_big0", 3)
    grab(r"New Descriptors Created \(R7 metric\):\s*([\d\.]+)/f .*?persistent=([\d\.]+)/f .*?big0_transient=([\d\.]+)/f .*?inline_r0_views=([\d\.]+)/f", "desc_r0", 4)
    grab(r"New Textures Created\s*:\s*([\d\.]+)/f \(tot=(\d+), ([\d\.]+) ms/f", "new_tex_f", 1)
    grab(r"New Textures Created\s*:\s*([\d\.]+)/f \(tot=(\d+), ([\d\.]+) ms/f", "new_tex_ms_f", 3)
    grab(r"DirectStorage Disk Reads:\s*([\d\.]+)/f .*?Disk Read=([\d\.]+) MiB/f \(tot=([\d\.]+) MiB\)", "ds_reads_f", 1)
    grab(r"DirectStorage Disk Reads:\s*([\d\.]+)/f .*?Disk Read=([\d\.]+) MiB/f \(tot=([\d\.]+) MiB\)", "ds_read_mb_f", 2)
    grab(r"DirectStorage Zlib Decomp:\s*([\d\.]+)/f .*?Decompressed=([\d\.]+) MiB/f .*?Decomp CPU=([\d\.]+) ms/f", "ds_dec_f", 1)
    grab(r"DirectStorage Zlib Decomp:\s*([\d\.]+)/f .*?Decompressed=([\d\.]+) MiB/f .*?Decomp CPU=([\d\.]+) ms/f", "ds_dec_mb_f", 2)
    grab(r"DirectStorage Zlib Decomp:\s*([\d\.]+)/f .*?Decompressed=([\d\.]+) MiB/f .*?Decomp CPU=([\d\.]+) ms/f", "ds_dec_ms_f", 3)
    grab(r"Foreground fresh PSO compiles in 3D window:\s*(\d+) \(.*?total=([\d\.]+) ms", "pso_fresh_win", 1)
    grab(r"Foreground fresh PSO compiles in 3D window:\s*(\d+) \(.*?total=([\d\.]+) ms", "pso_fresh_ms", 2)
    grab(r"PSO Disk-Cache Loads\s*:\s*([\d\.]+)/f \(tot=(\d+), ([\d\.]+) ms/f", "pso_disk_tot", 2)
    grab(r"Runtime CopyBufferRegion B/frame:\s*([\d\.]+) B", "big0_cp_b", 1)
    grab(r"Transient ring bytes & wraps\s*:\s*([\d\.]+) B/f", "upring_b", 1)
    grab(r"Texture re-uploads \(reup\)/frame\s*:\s*([\d\.]+)", "reup_f", 1)
    grab(r"Dynamic CBV \+ BoundedSRV / frame:\s*([\d\.]+)", "dyncbv_f", 1)
    grab(r"Runtime shader compiles / frame\s*:\s*([\d\.]+)", "rt_sh_f", 1)

    # Parse [3B] RTAS/GI mandatory rows
    rtas_rows = []
    m3b = re.search(r"\[3B\] Mandatory Individual RTAS.*?\n.*?\n.*?\n([\s\S]*?)\n\s*\[3C\]", txt)
    if m3b:
        for line in m3b.group(1).splitlines():
            rm = re.match(r"\s*(.+?)\s*\|\s*([\d\.]+)\s*\|\s*([\d\.]+)%\s*\|\s*([\d\.]+)%\s*\|\s*([\d\.]+)", line)
            if rm and not rm.group(1).startswith("---"):
                rtas_rows.append({
                    "name": rm.group(1).strip(),
                    "ms": float(rm.group(2)),
                    "pct_frame": float(rm.group(3)),
                    "pct_gpu": float(rm.group(4)),
                    "count": float(rm.group(5)),
                })
    out["rtas_rows"] = rtas_rows

    # Parse [3C] GPU Top passes
    passes = []
    m3c = re.search(r"\[3C\] Complete Per-Pass.*?\n.*?\n.*?\n([\s\S]*?)\n\s*\[3D\]", txt)
    if m3c:
        for line in m3c.group(1).splitlines():
            pm = re.match(r"\s*(\d+)\s*\|\s*(\S+)\s*\|\s*(.+?)\s*\|\s*([\d\.]+)\s*\|\s*([\d\.]+)%\s*\|\s*([\d\.]+)%\s*\|\s*([\d\.]+)", line)
            if pm:
                passes.append({
                    "rank": int(pm.group(1)),
                    "queue": pm.group(2),
                    "name": pm.group(3).strip(),
                    "ms": float(pm.group(4)),
                    "pct_frame": float(pm.group(5)),
                    "pct_gpu": float(pm.group(6)),
                    "count": float(pm.group(7)),
                })
    out["gpu_passes"] = passes

    # Parse [4] Top-30 all-threads active CPU hotspots
    cpu_top = []
    m4 = re.search(r"=== \[4\] TOP-30 ALL-THREADS ACTIVE CPU HOTSPOTS.*?\n([\s\S]*?)\n\s*\[4B\]", txt)
    if m4:
        for line in m4.group(1).splitlines():
            cm = re.match(r"\s*#\s*(\d+)\s+([\d\.]+)\s+CPU-ms/f\s+\[([^\]]+)\]\s+(.+)", line)
            if cm:
                cpu_top.append({
                    "rank": int(cm.group(1)),
                    "cpu_ms": float(cm.group(2)),
                    "cat": cm.group(3).strip(),
                    "sym": cm.group(4).strip(),
                })
    out["cpu_top"] = cpu_top

    # Parse [5B] Render/Present critical-path waits
    rt_waits = []
    m5b = re.search(r"\[5B\] Render/Present Thread Exact Wait-Site RVA Breakdown.*?\n([\s\S]*?)\n=== \[6\]", txt)
    if m5b:
        for line in m5b.group(1).splitlines():
            wm = re.match(r"\s*Wait #\s*(\d+):\s+([\d\.]+)\s+ms/f\s+\(\s*([\d\.]+)% of frame,\s*(\d+)\s+smp\)\s+(.+)", line)
            if wm:
                rt_waits.append({
                    "rank": int(wm.group(1)),
                    "ms": float(wm.group(2)),
                    "pct": float(wm.group(3)),
                    "smp": int(wm.group(4)),
                    "site": wm.group(5).strip(),
                })
    out["rt_waits"] = rt_waits

    # Parse [6B] Per-thread active CPU breakdown
    threads = []
    m6b = re.search(r"\[6B\] PER-THREAD ACTIVE CPU BREAKDOWN.*?\n([\s\S]*?)\n=== \[7\]", txt)
    if m6b:
        for line in m6b.group(1).splitlines():
            line_s = line.strip()
            if line_s:
                threads.append(line_s)
    out["threads_6b"] = threads

    # Parse [7B] slow frames summary
    m7b = re.search(r"=== \[7B\] SLOW FRAMES \(> 28\.0 ms\).*?count=(\d+)/(\d+),\s*([\d\.]+)%\)", txt)
    if m7b:
        out["slow28_cnt"] = int(m7b.group(1))
        out["slow28_tot"] = int(m7b.group(2))
        out["slow28_pct"] = float(m7b.group(3))
    m7ba = re.search(r"Slow \(>28ms\) Avg:\s*frame=([\d\.]+)ms \| GPU busy=([\d\.]+)ms span=([\d\.]+)ms \(idle=([\d\.]+)ms\) \| Q_DIR=([\d\.]+)ms Q_COMP=([\d\.]+)ms \| GPU-bound=(\d+) CPU-bound=(\d+)", txt)
    if m7ba:
        out["slow28_frame_ms"] = float(m7ba.group(1))
        out["slow28_gpu_ms"] = float(m7ba.group(2))
        out["slow28_idle_ms"] = float(m7ba.group(4))
        out["slow28_gpu_bound"] = int(m7ba.group(7))
        out["slow28_cpu_bound"] = int(m7ba.group(8))

    # Parse [2D] Window Memory
    grab(r"DXGI LOCAL VRAM Usage\s*:\s*min=([\d\.]+) MiB \| max=([\d\.]+) MiB \| end=([\d\.]+) MiB", "w_vram_max", 2)
    grab(r"DXGI LOCAL VRAM Budget\s*:\s*min=([\d\.]+) MiB \| max=([\d\.]+) MiB \| end=([\d\.]+) MiB", "w_vram_budget", 3)
    grab(r"DXGI NON_LOCAL \(Shared\)\s*:\s*min=([\d\.]+) MiB \| max=([\d\.]+) MiB \| end=([\d\.]+) MiB", "w_nonlocal_max", 2)
    grab(r"Process Private Commit\s*:\s*min=([\d\.]+) MiB \| max=([\d\.]+) MiB \| end=([\d\.]+) MiB \(process_peak=([\d\.]+) MiB\)", "w_commit_max", 2)
    grab(r"WorkingSet:\s*min=([\d\.]+) MiB, max=([\d\.]+) MiB, end=([\d\.]+) MiB", "w_ws_max", 2)
    return out


def audit_pso_misses(run_dir: Path):
    logp = run_dir / "gta6_native.log"
    if not logp.exists():
        return []
    txt = logp.read_text(encoding="utf-8", errors="replace")
    return re.findall(r"PSO_DONE[^\n]*PSO_MANIFEST_MISS[^\n]*", txt)


def parse_console_healthcheck(run_name: str):
    cp = R18_ROOT / f"{run_name}.console.txt"
    if not cp.exists():
        return None
    txt = cp.read_text(encoding="utf-8", errors="replace")
    hc = re.findall(r"GPU_HEALTHCHECK PASS:.*?submit_wait=([\d\.]+)ms", txt)
    rc_m = re.findall(r"ExitCode=(-?\d+|0x[0-9a-fA-F]+)", txt)
    pre = hc[0] if len(hc) >= 1 else "?"
    post = hc[1] if len(hc) >= 2 else (hc[0] if len(hc) == 1 else "?")
    rc = rc_m[-1] if rc_m else "?"
    return {"pre_hc": pre, "post_hc": post, "rc": rc}


def dump_json_summary(out_path: str):
    import json
    runs = sorted(p.name for p in R18_ROOT.iterdir() if p.is_dir() and p.name.startswith("r18_"))
    data = {}
    for name in runs:
        rd = R18_ROOT / name
        is_drive = "drive" in name
        arr = load_frame_times(rd, mode="settle", w0=15.0 if is_drive else 2.0, w1=45.0 if is_drive else 32.0)
        st = frame_stats(arr)
        pr = parse_profile_report(rd)
        vr = parse_vram_ledger(rd)
        mb = parse_mem_breakdown(rd)
        if mb and "raw" in mb:
            mb = {k: v for k, v in mb.items() if k != "raw"}
        gt = parse_gpu_telemetry(rd)
        hc = parse_console_healthcheck(name)
        pso = audit_pso_misses(rd)
        logp = rd / "gta6_native.log"
        d3d_err = -1
        if logp.exists():
            ltxt = logp.read_text(encoding="utf-8", errors="replace")
            d3d_err = max((int(x) for x in re.findall(r"d3d12_errors=(\d+)", ltxt)), default=-1)
        data[name] = {
            "frames": st,
            "profile": pr,
            "vram": vr,
            "mem": mb,
            "telemetry": gt,
            "health": hc,
            "pso_misses": pso,
            "d3d12_errors": d3d_err,
        }
    Path(out_path).write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding="utf-8")
    print(f"Wrote full R18 JSON summary ({len(data)} runs) -> {out_path}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--verify-batch", nargs="*", help="List run names to audit quickly")
    ap.add_argument("--contact-out", default="", help="Output PNG for end-of-window captures")
    ap.add_argument("--dump-json", default="", help="Dump complete parsed R18 dataset to JSON")
    args = ap.parse_args()

    if args.dump_json:
        dump_json_summary(args.dump_json)
        return

    runs = args.verify_batch or sorted(p.name for p in R18_ROOT.iterdir() if p.is_dir() and p.name.startswith("r18_"))
    caps = []
    for name in runs:
        rd = R18_ROOT / name
        if not rd.exists():
            continue
        is_drive = "drive" in name
        arr = load_frame_times(rd, mode="settle", w0=15.0 if is_drive else 2.0, w1=45.0 if is_drive else 32.0)
        st = frame_stats(arr)
        logp = rd / "gta6_native.log"
        txt = logp.read_text(encoding="utf-8", errors="replace") if logp.exists() else ""
        errs = max((int(x) for x in re.findall(r"d3d12_errors=(\d+)", txt)), default=-1)
        fg = re.findall(r"fg_fresh_pso=\(gfx=(\d+)/[\d\.]+ms mesh=(\d+)/[\d\.]+ms comp=(\d+)/", txt)
        last_fg = fg[-1] if fg else ("?", "?", "?")
        st_s = f"n={st['n']:4d} avg={st['avg']:5.2f}ms({st['fps']:5.2f}fps) med={st['med']:5.2f} p99={st['p99']:5.2f} 1%l={st['low1']:5.2f} max={st['max']:5.2f} >33={st['gt33']}" if st else "NO_TSV"
        print(f"{name:28s} | {st_s} | err={errs} fg_pso={last_fg}")
        pngs = sorted((rd / "captures").glob("out_*.png"))
        if pngs:
            caps.append((name, pngs[-1]))

    if args.contact_out and caps:
        cols = min(5, len(caps))
        rows = (len(caps) + cols - 1) // cols
        tw, th = 640, 360
        im_out = Image.new("RGB", (cols * tw, rows * th), (0, 0, 0))
        dr = ImageDraw.Draw(im_out)
        for i, (nm, p) in enumerate(caps):
            im = Image.open(p).resize((tw, th), Image.Resampling.LANCZOS)
            r, c = divmod(i, cols)
            im_out.paste(im, (c * tw, r * th))
            dr.rectangle([c * tw, r * th, c * tw + 360, r * th + 22], fill=(0, 0, 0))
            dr.text((c * tw + 4, r * th + 4), f"{nm} ({p.name})", fill=(255, 255, 0))
        outp = Path(args.contact_out)
        outp.parent.mkdir(parents=True, exist_ok=True)
        im_out.save(outp)
        print(f"Saved contact sheet: {outp}")


if __name__ == "__main__":
    main()
