#!/usr/bin/env python3
"""Burndown dashboard for GTA VI Native PC clean-room shader source migration.

Reads shaders_src/manifest.toml, assets/shaders.names.tsv, Oracle & src G6DX v2 packs,
optional [3C] GPU profile TSV, and verify_reports/*.json, then outputs migration coverage,
w64/w32 DXIL byte deltas, verify pass rates, and per-family status.
"""

import argparse
import json
import pathlib
import struct
import sys

try:
    import tomllib
except ImportError:
    tomllib = None


def load_toml_fallback(path: pathlib.Path):
    text = path.read_text(encoding="utf-8")
    if tomllib is not None:
        return tomllib.loads(text)
    raise RuntimeError("Python 3.11+ with tomllib is required")


def read_g6dx_sizes(path: pathlib.Path):
    if not path or not path.is_file():
        return {}
    data = path.read_bytes()
    if len(data) < 32 or data[:4] != b"G6DX":
        return {}
    ver, count = struct.unpack_from("<II", data, 4)
    if ver != 2:
        return {}
    out = {}
    for i in range(count):
        o = 32 + i * 32
        key = data[o : o + 16].hex()
        off, length, stage, flags, ud = struct.unpack_from("<QIBBH", data, o + 16)
        dxil_len = struct.unpack_from("<I", data, off + 8)[0]
        out[key] = {"dxil_len": dxil_len, "stage": stage, "flags": flags, "ud": ud}
    return out


def main():
    ap = argparse.ArgumentParser(description="Shader source rewrite burndown panel")
    ap.add_argument("--manifest", default="shaders_src/manifest.toml")
    ap.add_argument("--names-tsv", default="assets/shaders.names.tsv")
    ap.add_argument("--oracle-w64", default="assets/shaders.w64.dxil.pak")
    ap.add_argument("--oracle-w32", default="assets/shaders.w32.dxil.pak")
    ap.add_argument("--src-w64", default="assets/shaders.w64.src.pak")
    ap.add_argument("--src-w32", default="assets/shaders.w32.src.pak")
    ap.add_argument("--verify-dir", default="docs/native/verify_reports")
    ap.add_argument("--json-out", default=None)
    args = ap.parse_args()

    manifest = load_toml_fallback(pathlib.Path(args.manifest))
    families = manifest.get("families", {})
    shaders = manifest.get("shaders", [])

    ora64 = read_g6dx_sizes(pathlib.Path(args.oracle_w64))
    fallback_assets = pathlib.Path(__file__).resolve().parents[3] / "gta6-pc" / "assets"
    if not ora64 and args.oracle_w64 == "assets/shaders.w64.dxil.pak":
        ora64 = read_g6dx_sizes(fallback_assets / "shaders.w64.dxil.pak")
    ora32 = read_g6dx_sizes(pathlib.Path(args.oracle_w32))
    if not ora32 and args.oracle_w32 == "assets/shaders.w32.dxil.pak":
        ora32 = read_g6dx_sizes(fallback_assets / "shaders.w32.dxil.pak")
    src64 = read_g6dx_sizes(pathlib.Path(args.src_w64))
    src32 = read_g6dx_sizes(pathlib.Path(args.src_w32))

    # Canonical full shader corpus is 25,905 (includes 6 unnamed shaders absent from shaders.names.tsv).
    total_corpus = len(ora64) if ora64 else 25905

    active_shaders = []
    disabled_shaders = []
    for s in shaders:
        fam_ok = families.get(s.get("family", ""), {}).get("enabled", True)
        if s.get("enabled", True) and fam_ok:
            active_shaders.append(s)
        else:
            disabled_shaders.append(s)

    verify_dir = pathlib.Path(args.verify_dir)
    verify_passed = 0
    verify_total = 0
    rows = []
    for s in active_shaders:
        k = s["key"].lower()
        o64 = ora64.get(k, {}).get("dxil_len")
        o32 = ora32.get(k, {}).get("dxil_len")
        c64 = src64.get(k, {}).get("dxil_len")
        c32 = src32.get(k, {}).get("dxil_len")
        v_status = s.get("verify_gate", "pending")
        v_path = s.get("verify_report")
        if v_path and pathlib.Path(v_path).is_file():
            try:
                j = json.loads(pathlib.Path(v_path).read_text(encoding="utf-8"))
                v_status = "passed" if j.get("overall_pass") else "failed"
            except Exception:
                pass
        elif (verify_dir / f"{k[:12]}.json").is_file():
            try:
                j = json.loads((verify_dir / f"{k[:12]}.json").read_text(encoding="utf-8"))
                v_status = "passed" if j.get("overall_pass") else "failed"
            except Exception:
                pass
        verify_total += 1
        if v_status == "passed":
            verify_passed += 1
        rows.append(
            {
                "key": k,
                "name": s.get("name", ""),
                "family": s.get("family", ""),
                "tier": families.get(s.get("family", ""), {}).get("tier", "?"),
                "stage": s.get("stage", "?"),
                "oracle_w64": o64,
                "src_w64": c64,
                "oracle_w32": o32,
                "src_w32": c32,
                "verify": v_status,
            }
        )

    pct = (len(active_shaders) / total_corpus * 100.0) if total_corpus else 0.0
    print("# Shader Source Rewrite Burndown")
    print(f"- Active source-compiled shaders: {len(active_shaders)} / {total_corpus} ({pct:.4f}%)")
    print(f"- Declared but disabled (rolled back): {len(disabled_shaders)}")
    print(f"- Verify gate passed: {verify_passed} / {verify_total}")
    if rows:
        print("\n| Key | Name | Tier | Family | w64 DXIL (Ora -> Src) | w32 DXIL (Ora -> Src) | Verify |")
        print("| :--- | :--- | :---: | :--- | ---: | ---: | :---: |")
        for r in rows:
            d64 = f"{r['oracle_w64'] or '-'} -> {r['src_w64'] or '-'}"
            d32 = f"{r['oracle_w32'] or '-'} -> {r['src_w32'] or '-'}"
            print(f"| `{r['key'][:12]}` | `{r['name']}` | {r['tier']} | `{r['family']}` | {d64} | {d32} | {r['verify']} |")

    if args.json_out:
        summary = {
            "total_corpus": total_corpus,
            "active_count": len(active_shaders),
            "disabled_count": len(disabled_shaders),
            "active_pct": pct,
            "verify_passed": verify_passed,
            "verify_total": verify_total,
            "shaders": rows,
        }
        pathlib.Path(args.json_out).write_text(json.dumps(summary, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
