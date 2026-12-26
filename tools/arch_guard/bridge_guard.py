#!/usr/bin/env python3
"""Architecture metric (non-blocking): tracks the size of the legacy Xbox->PC bridge (runtime/gta6_win), target = 0.

Usage:
  python tools/arch_guard/bridge_guard.py --init [--force]   # record baseline from HEAD
  python tools/arch_guard/bridge_guard.py --check-staged     # git pre-commit: warn only, never blocks
  python tools/arch_guard/bridge_guard.py --tighten          # git post-commit: record history, move baseline to HEAD
  python tools/arch_guard/bridge_guard.py --report           # working tree vs baseline

Baseline lives in .git/arch_guard_baseline.json (not tracked). Enforced only on master/main.
"""
import json
from collections import Counter
import pathlib
import re
import subprocess
import sys

REPO = pathlib.Path(__file__).resolve().parents[2]
PREFIX = "runtime/gta6_win/"
ENFORCED_BRANCHES = {"master", "main"}


def git(*args):
    return subprocess.run(
        ["git", "-C", str(REPO), *args],
        capture_output=True, text=True, encoding="utf-8", errors="replace",
    )


def git_common_dir():
    r = git("rev-parse", "--git-common-dir")
    if r.returncode == 0 and r.stdout.strip():
        p = pathlib.Path(r.stdout.strip())
        return p if p.is_absolute() else (REPO / p).resolve()
    return REPO / ".git"


GIT_COMMON_DIR = git_common_dir()
BASELINE = GIT_COMMON_DIR / "arch_guard_baseline.json"


def is_bridge(path):
    return path.startswith(PREFIX) and (path.endswith(".rs") or path.endswith(".def"))


def count_lines(text):
    return len(text.splitlines())


def snapshot(source):
    """source: 'HEAD' (commit), 'INDEX' (staged), 'WORK' (working tree)."""
    out = {}
    if source == "HEAD":
        files = git("ls-tree", "-r", "--name-only", "HEAD", PREFIX).stdout.split()
    else:
        files = git("ls-files", PREFIX).stdout.split()
        if source == "WORK":
            files += git("ls-files", "--others", "--exclude-standard", PREFIX).stdout.split()
    for f in sorted(set(files)):
        if not is_bridge(f):
            continue
        if source == "WORK":
            p = REPO / f
            if p.exists():
                out[f] = count_lines(p.read_text(encoding="utf-8", errors="replace"))
        else:
            spec = f"HEAD:{f}" if source == "HEAD" else f":{f}"
            r = git("show", spec)
            if r.returncode == 0:
                out[f] = count_lines(r.stdout)
    return out


def abi_exports(def_text):
    n, in_exports = 0, False
    for line in def_text.splitlines():
        s = line.strip()
        if not s or s.startswith(";"):
            continue
        if s.upper().startswith("EXPORTS"):
            in_exports = True
            continue
        if in_exports:
            n += 1
    return n


def load_baseline():
    if not BASELINE.exists():
        return None
    return json.loads(BASELINE.read_text(encoding="utf-8"))


def save_baseline(files):
    data = {"files": files, "total": sum(files.values())}
    BASELINE.write_text(json.dumps(data, indent=2, ensure_ascii=False), encoding="utf-8")
    return data


def branch():
    return git("rev-parse", "--abbrev-ref", "HEAD").stdout.strip()


def compare(current, base):
    problems = []
    for f, n in current.items():
        if f not in base["files"]:
            problems.append(f"新增桥文件（禁止）: {f} ({n} 行)")
        elif n > base["files"][f]:
            problems.append(f"桥文件变大（禁止）: {f} {base['files'][f]} -> {n} (+{n - base['files'][f]})")
    total = sum(current.values())
    if total > base["total"]:
        problems.append(f"桥总行数变大（禁止）: {base['total']} -> {total}")
    return problems, total


def main():
    args = set(sys.argv[1:])
    if '--check-inventory' in args:
        check_inventory()
        return 0
    if "--init" in args:
        if BASELINE.exists() and "--force" not in args:
            print(f"baseline already exists: {BASELINE}")
            return 0
        data = save_baseline(snapshot("HEAD"))
        print(f"baseline recorded from HEAD: {len(data['files'])} files, {data['total']} lines")
        return 0

    base = load_baseline()
    if base is None:
        print("arch_guard: no baseline; run --init first", file=sys.stderr)
        return 1

    if "--check-staged" in args:
        if branch() not in ENFORCED_BRANCHES:
            return 0
        problems, total = compare(snapshot("INDEX"), base)
        if problems:
            print("arch_guard 提示（不阻止提交）：本次提交让遗留桥变大了。终态目标是桥为 0；", file=sys.stderr)
            print("如果这是迁移期必需的衔接代码，请记入 docs/native/BRIDGE_DEBT.md 并安排删除。", file=sys.stderr)
            for p in problems:
                print("  - " + p, file=sys.stderr)
        return 0

    if "--tighten" in args:
        if branch() not in ENFORCED_BRANCHES:
            return 0
        head = snapshot("HEAD")
        data = save_baseline(head)
        sha = git("rev-parse", "--short", "HEAD").stdout.strip()
        m = runtime_metrics()
        hist = GIT_COMMON_DIR / "arch_guard_history.csv"
        header = "commit,runtime_lines,bridge_markers," + ",".join(MARKERS) + "\n"
        if not hist.exists() or hist.read_text(encoding="utf-8").splitlines()[:1] != [header.rstrip("\n")]:
            old = hist.read_text(encoding="utf-8") if hist.exists() else ""
            hist.write_text(header + "".join("# " + l + "\n" for l in old.splitlines()), encoding="utf-8")
        with hist.open("a", encoding="utf-8") as fh:
            fh.write(f"{sha},{m['lines']},{m['markers_total']}," + ",".join(str(m['markers'][k]) for k in MARKERS) + "\n")
        print(f"arch_guard: runtime 总行数 {m['lines']}，桥特征标记 {m['markers_total']}（目标持续下降）")
        return 0

    if "--report" in args:
        m = runtime_metrics()
        p = relinker_metrics()
        s = subst_bridge_metrics()
        r2_rem = inventory_r2_remaining()
        print(f"runtime/ 总行数: {m['lines']}（按 crate: " + ", ".join(f"{k}={v}" for k, v in m['crates'].items()) + "）")
        print(f"桥特征标记总数: {m['markers_total']}")
        for k in MARKERS:
            if m['markers'][k]:
                print(f"  {k}: {m['markers'][k]}")
        print(f"虚拟盘符桥（scripts/tools 中 subst G:/T:）: {s['count']}（文件数={len(s['files'])}）" +
              (" -> " + ", ".join(s['files']) if s['files'] else ""))
        xbox = m['xbox_exports']
        print(f"Xbox 风格导出项（.def 中含 Xbox/X/_x 后缀 API）: {len(xbox)}" + (" -> " + ", ".join(xbox[:20]) if xbox else ""))
        print(
            f"EXE 补丁（main.rs={p['main_rs']}, r2_03_patches.rs={p['r2_03_rs']}, r2_04_patches.rs={p['r2_04_rs']}, r2_08_patches.rs={p['r2_08_rs']}, r2_10_patches.rs={p['r2_10_rs']}, 合计={p['total']}）: "
            f"改调导出数={p['call_export']}, 返回常量数={p['return_const']}, RawBytes/EmitStub={p['raw_or_stub']}"
        )
        print(f"离线禁用（计入返回常量，不计原生）: {len(p['offline'])}"
              f"（hc_*={sum(k.startswith('hc_') for k in p['offline'])}, xgr_net_p_*={sum(k.startswith('xgr_net_p_') for k in p['offline'])}）"
              f"（0x800704CF={p['unreachable']}, NULL={p['null_handle']}, InlineRet={p['void']}）")
        print(f"R2 剩余数（BRIDGE_INVENTORY.md §1 R2-01..R2-11 非原生项）: {r2_rem['count']}" +
              (" -> " + ", ".join(r2_rem['items']) if r2_rem['items'] else ""))
        return 0

    print(__doc__)
    return 0


# Patterns that indicate runtime forwarding / translation / UMA emulation. Counted across all of runtime/.
MARKERS = [
    "resolve_gpu_va", "resolve_va", "resolve_res", "resolve_res_aligned",
    "va_to_cpu", "lookup_alias", "lookup_fast_slab_va", "lookup_fast_slab_res",
    "resolve_any_native_res", "resolve_any_native_res_aligned", "resolve_direct_ia_va",
    "dummy_zero_gpu_va", "SLOT_MEMORY", "STRIDES_BUF", "upload_ring", "UploadRing",
    "WRITE_WATCH", "shadow", "VTABLE", "AddVectoredExceptionHandler", "copy_cpu_to",
    # Round 2: runtime Xbox->PC barrier/layout/state translation & by_res lookup
    "by_res", "sanitize_pc_state", "legacy_state_to_barrier_layout",
    "barrier_layout_to_legacy_state", "enhanced_layout_to_legacy_state",
    "normalize_pc_tex_layout", "sanitize_barrier_sync", "sanitize_tex_sync_access",
    "sanitize_global_or_buf_sync_access", "plan_enhanced_texture_barrier", "transition_state",
    # Round 2: runtime Xbox->PC resource desc & format translation
    "XboxResourceDesc", "XboxAllocInfo", "XboxHeapProperties",
    "to_native_tex_desc", "pc_resource_format", "pc_dxgi_format", "compute_footprint",
    # Round 2: runtime cooked-texture Xbox hash & RDNA2 mip-offset fallback
    "compute_xbox_tex_fast_key", "stage_linear_fallback",
    # Round 2: runtime command-list / descriptor / queue Xbox->PC semantic translation
    "lookup_table_view_xbox_va", "wv_get_or_create_fence", "split_compute_cl_for_wait",
    "run_cs211_guard", "translate_tex_copy_loc",
    "XboxPresentPlane", "XboxListDescX", "XboxQueueDesc",
    # Round 3: runtime GPU->CPU reverse lookup & TLAS instance-buffer scan/rewrite
    "mapped_cpu_for_gpu_va_range", "gpu_va_to_cpu",
    "scrub_tlas_instances", "rewrite_tlas_instances",
    "RTAS_UNBUILT_INST_SCRUBBED", "inst_cpu",
    # Round 4: skip-Wait semantic rewrite, pixel-content guessing, DXR runtime fixups & console setting overrides
    "skipped wait", "rec_sig", "has_nonzero_src",
    "is_valid_gpu_va_range", "lookup_swapped_ib", "ib_norm_to_swap",
    "built_as", "sanitize_blas_geoms",
    "gta6_native_has_valid_tlas_gi", "raytracing_enabled", "rt_build_only",
    # Round 5: newly uncovered / Round-4-added runtime bridges & shadow states
    "big0_cpu_to_gpu_va", "gta6_native_big0_gpu_va",
    "vb_views", "ib_view",
    "cl_flush_alias_rage", "emit_rtas_global_barrier",
    "RageBatchedRtasDesc2", "NativeRtasBuilderObj",
    "DEFRAG_XFORM_MIRROR", "FRAME_XFORM_BUMP", "HEAP_XFORM_BLOCKS",
    "CpuTexLinearBuf", "DepthUavBlitter",
    "XgLayoutOut", "TEX_MAPPER_META",
    "sys_raw_srv_for_pc_buffer_va", "gpu_va_for_cpu_upload_ptr",
    "record_write64", "do_copy_mem", "resolve_cbv_base_off",
    # Round 22: Xbox G:/T: drive-letter runtime path translation (eliminated via pe_relinker + direct PC roots)
    "resolve_asset_path",
]
WHOLE_WORD_MARKERS = {
    "resolve_va", "resolve_res", "resolve_res_aligned",
    "va_to_cpu", "lookup_alias", "lookup_fast_slab_va", "lookup_fast_slab_res",
    "resolve_any_native_res", "resolve_any_native_res_aligned", "resolve_direct_ia_va",
    "dummy_zero_gpu_va",
    "by_res", "sanitize_pc_state", "legacy_state_to_barrier_layout",
    "barrier_layout_to_legacy_state", "enhanced_layout_to_legacy_state",
    "normalize_pc_tex_layout", "sanitize_barrier_sync", "sanitize_tex_sync_access",
    "sanitize_global_or_buf_sync_access", "plan_enhanced_texture_barrier", "transition_state",
    "XboxResourceDesc", "XboxAllocInfo", "XboxHeapProperties",
    "to_native_tex_desc", "pc_resource_format", "pc_dxgi_format", "compute_footprint",
    "compute_xbox_tex_fast_key", "stage_linear_fallback",
    "lookup_table_view_xbox_va", "wv_get_or_create_fence", "split_compute_cl_for_wait",
    "run_cs211_guard", "translate_tex_copy_loc",
    "XboxPresentPlane", "XboxListDescX", "XboxQueueDesc",
    "mapped_cpu_for_gpu_va_range", "gpu_va_to_cpu",
    "scrub_tlas_instances", "rewrite_tlas_instances",
    "RTAS_UNBUILT_INST_SCRUBBED", "inst_cpu",
    "rec_sig", "has_nonzero_src",
    "is_valid_gpu_va_range", "lookup_swapped_ib", "ib_norm_to_swap",
    "built_as", "sanitize_blas_geoms",
    "gta6_native_has_valid_tlas_gi", "raytracing_enabled", "rt_build_only",
    "big0_cpu_to_gpu_va", "gta6_native_big0_gpu_va",
    "vb_views", "ib_view",
    "cl_flush_alias_rage", "emit_rtas_global_barrier",
    "RageBatchedRtasDesc2", "NativeRtasBuilderObj",
    "DEFRAG_XFORM_MIRROR", "FRAME_XFORM_BUMP", "HEAP_XFORM_BLOCKS",
    "CpuTexLinearBuf", "DepthUavBlitter",
    "XgLayoutOut", "TEX_MAPPER_META",
    "sys_raw_srv_for_pc_buffer_va", "gpu_va_for_cpu_upload_ptr",
    "record_write64", "do_copy_mem", "resolve_cbv_base_off",
    "resolve_asset_path",
}
WHOLE_WORD_RE = {k: re.compile(rf"\b{re.escape(k)}\b") for k in WHOLE_WORD_MARKERS}
XBOX_EXPORT_HINTS = ("Xbox", "XMem", "XGame", "XApu", "XUser", "XTask", "XAsync", "D3D12X", "Bink", "XG")

CALL_EXPORT_ACTIONS = {
    "CallExport", "JumpToExport", "LeaRegExport", "TailJumpExport",
    "CallExportTrampPrefix", "CallExportJmpBack",
}
RETURN_CONST_ACTIONS = {"ReturnConstU32", "InlineRet"}


def relinker_metrics():
    """Scan tools/pe_relinker/src/{main.rs, r2_03_patches.rs, r2_04_patches.rs, r2_08_patches.rs, r2_10_patches.rs} for FnPatchSpec counts."""
    counts = {"main_rs": 0, "r2_03_rs": 0, "r2_04_rs": 0, "r2_08_rs": 0, "r2_10_rs": 0, "total": 0, "call_export": 0, "return_const": 0,
              "raw_or_stub": 0, "offline": {}, "unreachable": 0, "null_handle": 0, "void": 0,
              "patches": []}
    spec_re = re.compile(r"FnPatchSpec\s*\{")
    action_re = re.compile(r"action\s*:\s*PatchAction::([A-Za-z0-9_]+)")
    for key, rel in (
        ("main_rs", "tools/pe_relinker/src/main.rs"),
        ("r2_03_rs", "tools/pe_relinker/src/r2_03_patches.rs"),
        ("r2_04_rs", "tools/pe_relinker/src/r2_04_patches.rs"),
        ("r2_08_rs", "tools/pe_relinker/src/r2_08_patches.rs"),
        ("r2_10_rs", "tools/pe_relinker/src/r2_10_patches.rs"),
    ):
        p = REPO / rel
        if not p.exists():
            continue
        text = p.read_text(encoding="utf-8", errors="replace")
        pos = 0
        while True:
            m = spec_re.search(text, pos)
            if not m:
                break
            # Find balanced closing brace of FnPatchSpec { ... }
            depth = 0
            end = m.start()
            for i in range(m.end() - 1, len(text)):
                ch = text[i]
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        end = i + 1
                        break
            block = text[m.start():end]
            pos = end
            am = action_re.search(block)
            if not am:
                continue
            act = am.group(1)
            label = re.search(r'label\s*:\s*"([^"]+)"', block)[1]
            rva = re.search(r'rva\s*:\s*(0x[\da-fA-F_]+)', block)[1]
            counts['patches'].append((label, int(rva, 0), rel, text.count('\n', 0, m.start()) + 1, act))
            counts[key] += 1
            counts["total"] += 1
            if act in CALL_EXPORT_ACTIONS:
                counts["call_export"] += 1
            elif act in RETURN_CONST_ACTIONS:
                counts["return_const"] += 1
                label = re.search(r'label\s*:\s*"((?:hc_|xgr_net_p_s(?:10|14)_)[^"]+)"', block)
                if label:
                    name = label[1]
                    if act == 'InlineRet':
                        kind = 'void'
                    else:
                        value = int(re.search(r'ReturnConstU32\(\s*([\dxA-Fa-f_]+)', block)[1], 0)
                        if value == 0x800704cf:
                            kind = 'unreachable'
                        elif value == 0 and name.startswith('hc_dup_handle_'):
                            kind = 'null_handle'
                        else:
                            raise ValueError(f'{name}: review HTTP return value {value:#x}')
                    counts[kind] += 1
                    counts['offline'][name] = kind
            else:
                counts["raw_or_stub"] += 1
    return counts


def export_locations():
    import pefile
    for path in sorted((REPO / 'runtime').glob('*/*.def')):
        lib_name = path.stem
        for raw in path.read_text(encoding='utf-8').splitlines():
            s = raw.partition(';')[0].strip()
            if s.upper().startswith('LIBRARY '):
                lib_name = s.split()[1].strip('"')
                break
        dll = REPO / 'assets' / f'{lib_name}.dll'
        if not dll.exists():
            for cand in (REPO / 'target' / 'release' / f'{lib_name}.dll', REPO / 'build' / f'{lib_name}.dll'):
                if cand.exists():
                    dll = cand
                    break
        with pefile.PE(str(dll), fast_load=True) as pe:
            pe.parse_data_directories(directories=[pefile.DIRECTORY_ENTRY['IMAGE_DIRECTORY_ENTRY_EXPORT']])
            names = {e.name.decode('ascii') for e in pe.DIRECTORY_ENTRY_EXPORT.symbols}
        declarations = {}
        for i, line in enumerate(path.read_text(encoding='utf-8').splitlines(), 1):
            name = line.partition(';')[0].strip()
            if name and not name.startswith(('LIBRARY', 'EXPORTS')):
                declarations[name.split()[0].split('=')[0]] = i
        missing = declarations.keys() - names
        if missing:
            raise ValueError(f'{dll} missing exports: {missing}')
        implementations = {}
        for src in path.parent.rglob('*.rs'):
            for line, code in enumerate(src.read_text(encoding='utf-8').splitlines(), 1):
                m = re.search(r'\bfn\s+(gta6_\w+)\s*\(', code)
                if m and m[1] in names and 'extern' in code and 'pub' in code:
                    implementations[m[1]] = f'{src.relative_to(REPO).as_posix()}:{line}'
        for name in [*declarations, *sorted(names - declarations.keys())]:
            location = f'.def:{declarations[name]}' if name in declarations else 'PE-only'
            yield path.parent.name, name, location, implementations[name]


def check_inventory():
    """Check current rows, not historical removals. A matching count isn't sufficient."""
    # 2026-12-18: 4B/5B 逐项明细拆到 bridge_inventory_items.md；旧布局（同在 BRIDGE_INVENTORY.md）仍可读。
    items = REPO / 'docs/native/bridge_inventory_items.md'
    text = (items if items.exists() else REPO / 'docs/native/BRIDGE_INVENTORY.md').read_text(encoding='utf-8')
    stats = relinker_metrics()
    expected = {'4B': list(export_locations()), '5B': []}
    for label, addr, path, line, _ in stats['patches']:
        expected['5B'].append((label, addr, path, line))
    for key, source in expected.items():
        m = re.search(r'^## ' + key + r'\.', text, re.M)
        if not m:
            raise ValueError(f'missing section {key} in {items.relative_to(REPO).as_posix()}')
        section = text[m.end():].split('\n## ', 1)[0]
        actual = []
        totals = Counter()
        for row in section.splitlines():
            if not re.match(r'^\| \d+ \|', row):
                continue
            _, location, freq, kind, details = row[2:].split(' | ', 4)
            kind = kind.strip('*')
            if kind not in ('原生', '桥', '伪造结果', '离线禁用') or ' | ' not in details:
                raise ValueError(row)
            fields = re.findall(r'`([^`]+)`', location)
            if key == '4B':
                actual.append(tuple(fields[:4]))
            else:
                path, line = fields[0].split(':')
                actual.append((fields[2], int(fields[1], 0), path, int(line)))
                if (fields[2] in stats['offline']) != (kind == '离线禁用'):
                    raise ValueError(row)
            totals[freq, kind] += 1
        if Counter(actual) != Counter(source):
            for name, diff in [('missing', Counter(source) - Counter(actual)),
                               ('stale', Counter(actual) - Counter(source))]:
                print(key, name, sum(diff.values()), list(diff)[:5])
            raise ValueError('update docs/native/bridge_inventory_items.md')
        print(key, len(actual), dict(sorted(totals.items())))


def inventory_r2_remaining():
    """Count remaining non-native R2-01..R2-11 items in docs/native/BRIDGE_INVENTORY.md §1."""
    inv = REPO / "docs" / "native" / "BRIDGE_INVENTORY.md"
    if not inv.exists():
        return {"count": -1, "items": []}
    items = []
    for line in inv.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.match(r"^\|\s*(R2-\d{2})\s*\|[^|]*\|[^|]*\|\s*\*\*([^*]+)\*\*\s*\|", line)
        if m:
            rid, cls = m.group(1), m.group(2).strip()
            if cls != "原生":
                items.append(f"{rid}({cls})")
    return {"count": len(items), "items": items}


def subst_bridge_metrics():
    """Count remaining `subst` G:/T: virtual-drive bridge invocations in scripts/ and tools/."""
    pat = re.compile(r"(?i)\bsubst(?:\.exe)?\b")
    count, files = 0, []
    for base in ("scripts", "tools"):
        root = REPO / base
        if not root.exists():
            continue
        for f in sorted(root.rglob("*")):
            if not f.is_file() or f.suffix.lower() not in (".ps1", ".cmd", ".bat", ".cs", ".rs"):
                continue
            if "target" in f.parts or "portable-target" in f.parts:
                continue
            hits = 0
            for line in f.read_text(encoding="utf-8", errors="replace").splitlines():
                s = line.strip()
                if s.startswith(("#", "//", "REM ", "::")):
                    continue
                if pat.search(s):
                    hits += 1
            if hits:
                count += hits
                files.append(f"{f.relative_to(REPO).as_posix()}({hits})")
    return {"count": count, "files": files}


def runtime_metrics():
    root = REPO / "runtime"
    crates, lines = {}, 0
    markers = {k: 0 for k in MARKERS}
    xbox_exports = []
    for rs in root.rglob("*.rs"):
        if "target" in rs.parts:
            continue
        text = rs.read_text(encoding="utf-8", errors="replace")
        n = count_lines(text)
        lines += n
        crate = rs.relative_to(root).parts[0]
        crates[crate] = crates.get(crate, 0) + n
        if rs.name == "profile.rs":
            continue
        for k in MARKERS:
            if k in WHOLE_WORD_RE:
                markers[k] += len(WHOLE_WORD_RE[k].findall(text))
            else:
                markers[k] += text.count(k)
    for d in root.rglob("*.def"):
        in_exports = False
        for line in d.read_text(encoding="utf-8", errors="replace").splitlines():
            s = line.strip()
            if not s or s.startswith(";"):
                continue
            if s.upper().startswith("EXPORTS"):
                in_exports = True
                continue
            if in_exports:
                name = s.split()[0].split("=")[0]
                if (
                    name.startswith(XBOX_EXPORT_HINTS)
                    or (name[:1].isupper() and name.endswith("X"))
                    or name.endswith("_x")
                ):
                    xbox_exports.append(name)
    return {"lines": lines, "crates": dict(sorted(crates.items())), "markers": markers,
            "markers_total": sum(markers.values()), "xbox_exports": xbox_exports}


if __name__ == "__main__":
    sys.exit(main())
