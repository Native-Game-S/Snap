"""Cross-validation & byte-exact round-trip audit for RAGE 9 ParCodeGen reflection.

Validates the EXE-extracted `reflection_catalog.json` against real read-only game
archives across all three target data formats:
  1. v73 `CMapData` (YMAP) in `levels.rpf` (cross-checked vs `INTERIORS.tsv` & `INTERIORS_ENTRANCES.tsv`)
  2. v74 `CMapTypes` (YTYP) in `levels.rpf` (cross-checked vs `INTERIORS.tsv`)
  3. PSIN (PSO2/PSO1) across 100% of `script.rpf`, `pack/story000/story000_script.rpf`
     (cross-checked vs `INTERIORS_STORY.tsv`), and `data.rpf` (all top-level + nested,
     plus `0x519011b6` `startsLocked` check in `data.rpf/e620`).

Also executes:
  - Embedded `LSCH`/`p28` schema vs EXE reflection parity audit across every scanned file
  - Live JSON field-edit mutation round-trip tests on real v73, v74, and PSIN files

Strictly read-only on all original archives and git branches (uses `git show` for
reference TSVs). Never launches the game or GPU.
"""
from __future__ import annotations

import argparse
import copy
import csv
import io
import json
import math
import struct
import subprocess
import time
from collections import Counter
from pathlib import Path
from typing import Any, Dict, List, Optional, Set, Tuple

from .codec import (
    ContainerView,
    ReflectionDecoder,
    ReflectionEncoder,
    ReflectionIndex,
    parse_container,
    roundtrip_verify,
)
from .par_types import chks_hash
from .rpf9_reader import Rpf9Entry, Tfit2Context, iter_rpf9_entries


# ---------------------------------------------------------------------------
# Helpers for reference TSV loading (read-only via `git show`)
# ---------------------------------------------------------------------------

def load_git_tsv(repo_root: Path, git_spec: str) -> List[Dict[str, str]]:
    res = subprocess.run(
        ["git", "-C", str(repo_root), "show", git_spec],
        capture_output=True,
        check=True,
    )
    text = res.stdout.decode("utf-8")
    return list(csv.DictReader(io.StringIO(text), delimiter="\t"))


def parse_rpf_loc(loc: str) -> Optional[Tuple[str, int, int]]:
    """Parse 'levels.rpf:523/e2745+4c0' -> ('levels.rpf:523', 2745, 0x4c0)."""
    if not loc or loc == "-" or "/e" not in loc:
        return None
    arch, rest = loc.split("/e", 1)
    if "+" in rest:
        ei_s, off_s = rest.split("+", 1)
        return arch, int(ei_s), int(off_s, 16)
    return arch, int(rest), 0


def parse_xyz(s: str) -> Optional[Tuple[float, float, float]]:
    if not s or s == "-":
        return None
    parts = s.split(",")
    if len(parts) != 3:
        return None
    return float(parts[0]), float(parts[1]), float(parts[2])


def xyz_close(a: Tuple[float, float, float], b: Tuple[float, float, float], tol: float = 2e-3) -> bool:
    return all(abs(a[i] - b[i]) <= tol for i in range(3))


def hex_u64_norm(s: str) -> str:
    return f"{int(s, 16):016x}"


def hex_u32_norm(s: str) -> str:
    return f"{int(s, 16):08x}"


# ---------------------------------------------------------------------------
# Schema parity auditor (EXE reflection vs on-disk LSCH/p28)
# ---------------------------------------------------------------------------

class SchemaAuditor:
    """Compares embedded LSCH/p28 schemas against EXE `ReflectionIndex`."""

    def __init__(self, ridx: ReflectionIndex):
        self.ridx = ridx
        self.checked_structs: Set[int] = set()
        self.synthetic_ids: Set[int] = set()
        self.missing_in_exe: Dict[int, List[str]] = {}
        self.size_mismatches: List[Dict[str, Any]] = []
        self.offset_mismatches: List[Dict[str, Any]] = []
        self.extra_disk_members: List[Dict[str, Any]] = []
        self.extra_exe_members: List[Dict[str, Any]] = []
        self.files_audited = 0

    def audit_view(self, view: ContainerView, loc: str) -> None:
        if view.kind == "PSIN_PSO1_LEGACY":
            return
        self.files_audited += 1
        for sh, emb in view.embedded_struct_schemas.items():
            if sh < 0x1000:
                self.synthetic_ids.add(sh)
                continue
            if sh not in self.ridx.structs:
                lst = self.missing_in_exe.setdefault(sh, [])
                if len(lst) < 5:
                    lst.append(loc)
                continue
            if sh in self.checked_structs:
                continue
            self.checked_structs.add(sh)
            exe_st = self.ridx.structs[sh]
            if emb["size"] != exe_st["size"]:
                self.size_mismatches.append({
                    "struct": f"0x{sh:08x}",
                    "disk_size": emb["size"],
                    "exe_size": exe_st["size"],
                    "loc": loc,
                })
            exe_map: Dict[int, Set[int]] = {}
            for m in self.ridx.flattened_members(sh):
                exe_map.setdefault(m["hash_u32"], set()).add(m["offset"])
            disk_hashes: Set[int] = set()
            for w0, w1, _w2, _w3 in emb["members"]:
                if w0 == 0x100:  # PSO2 anonymous array/map element descriptor
                    continue
                disk_off = w1 & 0xFFFFFF
                disk_hashes.add(w0)
                if w0 not in exe_map:
                    self.extra_disk_members.append({
                        "struct": f"0x{sh:08x}",
                        "member": f"0x{w0:08x}",
                        "disk_off": disk_off,
                        "loc": loc,
                    })
                elif disk_off not in exe_map[w0]:
                    self.offset_mismatches.append({
                        "struct": f"0x{sh:08x}",
                        "member": f"0x{w0:08x}",
                        "disk_off": disk_off,
                        "exe_offs": sorted(exe_map[w0]),
                        "loc": loc,
                    })
            for eh in exe_map:
                if eh not in disk_hashes:
                    self.extra_exe_members.append({
                        "struct": f"0x{sh:08x}",
                        "member": f"0x{eh:08x}",
                        "loc": loc,
                    })

    def summary(self) -> Dict[str, Any]:
        return {
            "files_audited": self.files_audited,
            "unique_non_synthetic_structs_on_disk": len(self.checked_structs) + len(self.missing_in_exe),
            "matched_in_exe": len(self.checked_structs),
            "missing_in_exe_count": len(self.missing_in_exe),
            "missing_in_exe": {f"0x{k:08x}": v for k, v in sorted(self.missing_in_exe.items())},
            "synthetic_container_ids_count": len(self.synthetic_ids),
            "size_mismatch_count": len(self.size_mismatches),
            "size_mismatches": self.size_mismatches[:20],
            "offset_mismatch_count": len(self.offset_mismatches),
            "offset_mismatches": self.offset_mismatches[:20],
            "extra_disk_member_count": len(self.extra_disk_members),
            "extra_exe_member_count": len(self.extra_exe_members),
        }


# ---------------------------------------------------------------------------
# Generic batch accumulator
# ---------------------------------------------------------------------------

class FormatStats:
    def __init__(self, label: str):
        self.label = label
        self.total = 0
        self.supported = 0
        self.legacy_pso1 = 0
        self.exceptions: List[Dict[str, Any]] = []
        self.strict_exact = 0
        self.full_exact = 0
        self.strict_diff_covered = 0
        self.strict_diff_pad_only = 0
        self.strict_diff_other = 0
        self.missing_struct_files = 0
        self.unsupported_member_files = 0
        self.root_types: Counter[str] = Counter()
        self.total_block_bytes = 0
        self.total_covered_bytes = 0
        self.total_uncovered_nonzero = 0
        self.total_instances = 0
        self.total_fields = 0
        self.non_strict_examples: List[Dict[str, Any]] = []

    def record(self, loc: str, res: Dict[str, Any]) -> None:
        self.total += 1
        if not res.get("supported"):
            if res.get("kind") == "PSIN_PSO1_LEGACY":
                self.legacy_pso1 += 1
            return
        self.supported += 1
        self.root_types[res["root_type"]] += 1
        cov = res["coverage"]
        self.total_block_bytes += cov["block_bytes_total"]
        self.total_covered_bytes += cov["covered_bytes"]
        self.total_uncovered_nonzero += cov["uncovered_nonzero_bytes"]
        self.total_instances += cov["decoded_instances"]
        self.total_fields += cov["decoded_fields"]
        if cov["missing_structs"]:
            self.missing_struct_files += 1
        if cov["unsupported_members_count"] > 0:
            self.unsupported_member_files += 1
        if res["strict_zero_init_exact"]:
            self.strict_exact += 1
        else:
            if res["diff_covered_bytes"] > 0:
                self.strict_diff_covered += 1
            elif res["diff_uncovered_pad_bytes"] > 0 and res["diff_outside_blocks_bytes"] == 0:
                self.strict_diff_pad_only += 1
            else:
                self.strict_diff_other += 1
            if len(self.non_strict_examples) < 12:
                self.non_strict_examples.append({
                    "loc": loc,
                    "root_type": res["root_type"],
                    "byte_len": res["byte_len"],
                    "diff_covered": res["diff_covered_bytes"],
                    "diff_pad": res["diff_uncovered_pad_bytes"],
                    "diff_outside": res["diff_outside_blocks_bytes"],
                    "missing_structs": cov["missing_structs"],
                    "unsupported_members": cov["unsupported_members_count"],
                    "first_diffs": res["first_diffs"][:4],
                })
        if res["full_preserve_pad_exact"]:
            self.full_exact += 1

    def to_dict(self) -> Dict[str, Any]:
        sup = max(1, self.supported)
        return {
            "label": self.label,
            "files_total": self.total,
            "files_supported_pso2_or_0drp": self.supported,
            "files_legacy_pso1": self.legacy_pso1,
            "exceptions_count": len(self.exceptions),
            "exceptions": self.exceptions[:10],
            "strict_zero_init_exact": self.strict_exact,
            "strict_zero_init_pct": round(100.0 * self.strict_exact / sup, 3),
            "full_preserve_pad_exact": self.full_exact,
            "full_preserve_pad_pct": round(100.0 * self.full_exact / sup, 3),
            "strict_diff_covered_files": self.strict_diff_covered,
            "strict_diff_pad_only_files": self.strict_diff_pad_only,
            "strict_diff_other_files": self.strict_diff_other,
            "files_with_missing_exe_structs": self.missing_struct_files,
            "files_with_unsupported_members": self.unsupported_member_files,
            "distinct_root_types": len(self.root_types),
            "top_root_types": dict(self.root_types.most_common(15)),
            "total_block_bytes": self.total_block_bytes,
            "total_covered_bytes": self.total_covered_bytes,
            "weighted_coverage_pct": round(100.0 * self.total_covered_bytes / max(1, self.total_block_bytes), 3),
            "total_uncovered_nonzero_bytes": self.total_uncovered_nonzero,
            "total_decoded_instances": self.total_instances,
            "total_decoded_fields": self.total_fields,
            "non_strict_examples": self.non_strict_examples,
        }


# ---------------------------------------------------------------------------
# Cross-validation extractors (strictly reading ReflectionDecoder JSON!)
# ---------------------------------------------------------------------------

def _iter_ptr_structs(arr_val: Any) -> List[Dict[str, Any]]:
    if not isinstance(arr_val, dict):
        return []
    items = arr_val.get("$arr") or arr_val.get("$arr10") or []
    out = []
    for it in items:
        if isinstance(it, dict) and isinstance(it.get("value"), dict):
            out.append(it["value"])
    return out


def _extract_door_ext(ent_obj: Dict[str, Any]) -> Optional[Dict[str, Any]]:
    f = ent_obj.get("fields", {})
    for ext in _iter_ptr_structs(f.get("0xf17e7f28")):
        if ext.get("$type") == "0x752dc011":
            tuning = ext["fields"].get("0x687eaee1", {}).get("fields", {})
            locked = tuning.get("0x33290396")
            frozen = tuning.get("0xdf7f7bb5")
            ratio = tuning.get("0x347bf0f8")
            return {
                "locked": 1 if locked else 0,
                "frozen": 1 if frozen else 0,
                "ratio": float(ratio) if isinstance(ratio, (int, float)) else 0.0,
                "door_ext": ext,
            }
    return None


def _extract_v73_cmapdata_facts(doc: Dict[str, Any]) -> Dict[str, Any]:
    root = doc["root"]
    rf = root.get("fields", {})
    mlos: Dict[str, Dict[str, Any]] = {}
    doors: Dict[str, Dict[str, Any]] = {}
    for ent in _iter_ptr_structs(rf.get("0xccab9307")):
        ef = ent.get("fields", {})
        guid_raw = ef.get("id") or ef.get("0x1b60404d")
        if not isinstance(guid_raw, str):
            continue
        guid = hex_u64_norm(guid_raw)
        if ent.get("$type") == "0x09cc28be":
            def_sets_obj = ef.get("0x53df8649", {})
            def_sets = [hex_u32_norm(h) for h in (def_sets_obj.get("$arr") or []) if isinstance(h, str)]
            mlos[guid] = {
                "guid": guid,
                "archetype": hex_u64_norm(ef["0xc8a7b90a"]),
                "xyz": tuple(float(x) for x in ef["0x01166164"][:3]),
                "name_hash": hex_u32_norm(ef["0xa023a02c"]),
                "exterior_portals": int(ef["0x1f837fb7"]),
                "default_sets": sorted(def_sets),
            }
        dinfo = _extract_door_ext(ent)
        if dinfo is not None:
            doors[guid] = {
                "guid": guid,
                "xyz": tuple(float(x) for x in ef["0x01166164"][:3]),
                "locked": dinfo["locked"],
                "frozen": dinfo["frozen"],
                "ratio": dinfo["ratio"],
            }
    return {
        "flags": int(rf["flags"]) if "flags" in rf else int(rf["0x67d26872"]),
        "content_flags": int(rf["0x6a675035"]),
        "stream_min": tuple(float(x) for x in rf["0xdd22821f"][:3]),
        "stream_max": tuple(float(x) for x in rf["0xa22ea335"][:3]),
        "mlos": mlos,
        "doors": doors,
    }


def _extract_v74_cmaptypes_facts(doc: Dict[str, Any]) -> Dict[str, Dict[str, Any]]:
    root = doc["root"]
    rf = root.get("fields", {})
    archs: Dict[str, Dict[str, Any]] = {}
    for arch in _iter_ptr_structs(rf.get("0x018a3b1b")):
        if arch.get("$type") != "0x10506455":
            continue
        af = arch["fields"]
        akey = hex_u64_norm(af["0x8bfb6095"])
        rooms_arr = (af.get("0xcd20d7a8") or {}).get("$arr") or []
        portals_arr = (af.get("0x89f7e992") or {}).get("$arr") or []
        esets_arr = (af.get("0x45bcb930") or {}).get("$arr") or []
        room0_name = None
        if rooms_arr:
            r0f = rooms_arr[0].get("fields", {})
            if isinstance(r0f.get("0xe6e17f14"), str):
                room0_name = hex_u32_norm(r0f["0xe6e17f14"])
        # Inner doors in base entities and entity sets
        base_doors: Set[str] = set()
        for ent in _iter_ptr_structs(af.get("0xccab9307")):
            if _extract_door_ext(ent) is not None:
                g = ent["fields"].get("id") or ent["fields"].get("0x1b60404d")
                if isinstance(g, str):
                    base_doors.add(hex_u64_norm(g))
        set_doors: Dict[str, Set[str]] = {}
        for es in esets_arr:
            esf = es.get("fields", {})
            sname = hex_u32_norm(esf["0xe6e17f14"]) if isinstance(esf.get("0xe6e17f14"), str) else ""
            sdoors: Set[str] = set()
            for ent in _iter_ptr_structs(esf.get("0xccab9307")):
                if _extract_door_ext(ent) is not None:
                    g = ent["fields"].get("id") or ent["fields"].get("0x1b60404d")
                    if isinstance(g, str):
                        sdoors.add(hex_u64_norm(g))
            set_doors[sname] = sdoors
        archs[akey] = {
            "archetype": akey,
            "name_hash": hex_u32_norm(af["0xe6e17f14"]),
            "rooms_total": len(rooms_arr),
            "rooms_non_limbo": max(0, len(rooms_arr) - (1 if room0_name == "e69e4c84" else 0)),
            "room0_name_hash": room0_name,
            "portals_total": len(portals_arr),
            "entity_sets": sorted(set_doors.keys()),
            "base_doors": sorted(base_doors),
            "set_doors": {k: sorted(v) for k, v in set_doors.items()},
        }
    return archs


def _extract_story_psin_facts(doc: Dict[str, Any]) -> Dict[str, Any]:
    """Walk reflection-decoded 0xf4fc446b document to collect root name_hash & all 0x153359ed doors by dict_key."""
    root = doc["root"]
    rf = root.get("fields", {})
    name_hash = hex_u32_norm(rf["0xacec22be"]) if isinstance(rf.get("0xacec22be"), str) else None
    doors_by_dict_key: Dict[str, Set[str]] = {}

    def walk(node: Any, cur_key: Optional[str]) -> None:
        if isinstance(node, dict):
            if node.get("$type") == "0x153359ed":
                g128_hex = node.get("fields", {}).get("0xd8cbe729")
                if isinstance(g128_hex, str) and len(g128_hex) == 32:
                    guid64 = struct.unpack("<Q", bytes.fromhex(g128_hex)[:8])[0]
                    if cur_key is not None:
                        doors_by_dict_key.setdefault(cur_key, set()).add(f"{guid64:016x}")
                return
            if "$map24" in node:
                for ent in node["$map24"]:
                    k = ent.get("key")
                    kn = hex_u32_norm(k) if isinstance(k, str) and k.startswith("0x") else cur_key
                    walk(ent.get("value"), kn)
                return
            if "$map_flat16" in node:
                for ent in node["$map_flat16"]:
                    k = ent.get("key")
                    kn = hex_u32_norm(k) if isinstance(k, str) and k.startswith("0x") else cur_key
                    walk(ent.get("value"), kn)
                return
            if "$swiss_map" in node:
                for grp in node["$swiss_map"]:
                    for ent in grp["slots"].values():
                        k = ent.get("key")
                        kn = hex_u32_norm(k) if isinstance(k, str) and k.startswith("0x") else cur_key
                        walk(ent.get("value"), kn)
                return
            for v in node.values():
                walk(v, cur_key)
        elif isinstance(node, list):
            for x in node:
                walk(x, cur_key)

    walk(root, None)
    return {"name_hash": name_hash, "doors_by_dict_key": doors_by_dict_key}


def _contains_u64_hex(node: Any, needle_hex16: str) -> bool:
    """Recursively check if a decoded JSON tree contains a 64-bit hash/GUID/int matching needle_hex16."""
    want_str = "0x" + needle_hex16.lower()
    want_int = int(needle_hex16, 16)
    if isinstance(node, str):
        return node.lower() == want_str
    if isinstance(node, int) and not isinstance(node, bool):
        return node == want_int
    if isinstance(node, dict):
        return any(_contains_u64_hex(v, needle_hex16) for v in node.values())
    if isinstance(node, list):
        return any(_contains_u64_hex(x, needle_hex16) for x in node)
    return False


# ---------------------------------------------------------------------------
# Mutation round-trip tests
# ---------------------------------------------------------------------------

def run_v73_mutation_test(ridx: ReflectionIndex, ent: Rpf9Entry, doc: Dict[str, Any]) -> Optional[Dict[str, Any]]:
    """Flip InitialLockedState and change InitialOpenRatio on first CExtensionDefDoor, verify exact 5B diff."""
    view = parse_container(ent.data, ent.sys_size)
    mut_doc = copy.deepcopy(doc)
    for e_obj in _iter_ptr_structs(mut_doc["root"]["fields"].get("0xccab9307")):
        dinfo = _extract_door_ext(e_obj)
        if dinfo is None:
            continue
        tuning = dinfo["door_ext"]["fields"]["0x687eaee1"]["fields"]
        orig_locked = bool(tuning["0x33290396"])
        orig_ratio = float(tuning["0x347bf0f8"])
        new_locked = not orig_locked
        new_ratio = 0.5 if abs(orig_ratio - 0.5) > 1e-4 else 0.25
        tuning["0x33290396"] = new_locked
        tuning["0x347bf0f8"] = new_ratio
        enc = ReflectionEncoder(ridx, view, zero_init_blocks=False)
        mut_raw = enc.encode_root(mut_doc)
        diffs = [i for i in range(len(ent.data)) if mut_raw[i] != ent.data[i]]
        # Re-decode mutated bytes purely via reflection!
        mut_view = parse_container(mut_raw, ent.sys_size)
        re_doc = ReflectionDecoder(ridx, mut_view).decode_root()
        re_door = None
        target_guid = e_obj["fields"].get("id")
        for re_e in _iter_ptr_structs(re_doc["root"]["fields"].get("0xccab9307")):
            if re_e["fields"].get("id") == target_guid:
                re_door = _extract_door_ext(re_e)
                break
        # Expect 1 byte changed for bool + up to 4 bytes changed for f32 (at least 2 bytes total, max 5)
        passed = (
            re_door is not None
            and bool(re_door["locked"]) == new_locked
            and abs(re_door["ratio"] - new_ratio) < 1e-6
            and 2 <= len(diffs) <= 5
            and len(mut_raw) == len(ent.data)
        )
        return {
            "target": f"{ent.archive_path}/e{ent.entry_index}",
            "door_guid": target_guid,
            "orig_locked": orig_locked,
            "new_locked": new_locked,
            "orig_ratio": orig_ratio,
            "new_ratio": new_ratio,
            "changed_byte_count": len(diffs),
            "changed_offsets": [f"0x{i:x}" for i in diffs],
            "redecode_verified": passed,
        }
    return None


def run_v74_mutation_test(ridx: ReflectionIndex, ent: Rpf9Entry, doc: Dict[str, Any]) -> Optional[Dict[str, Any]]:
    """Mutate CMloArchetypeDef float lodDist (0xbf74dfa7) and verify exact <=4B diff + re-decode."""
    view = parse_container(ent.data, ent.sys_size)
    mut_doc = copy.deepcopy(doc)
    for arch in _iter_ptr_structs(mut_doc["root"]["fields"].get("0x018a3b1b")):
        if arch.get("$type") != "0x10506455":
            continue
        af = arch["fields"]
        orig_val = float(af["0xbf74dfa7"])
        new_val = orig_val + 12.25
        af["0xbf74dfa7"] = new_val
        enc = ReflectionEncoder(ridx, view, zero_init_blocks=False)
        mut_raw = enc.encode_root(mut_doc)
        diffs = [i for i in range(len(ent.data)) if mut_raw[i] != ent.data[i]]
        mut_view = parse_container(mut_raw, ent.sys_size)
        re_doc = ReflectionDecoder(ridx, mut_view).decode_root()
        target_key = af["0x8bfb6095"]
        re_val = None
        for ra in _iter_ptr_structs(re_doc["root"]["fields"].get("0x018a3b1b")):
            if ra.get("$type") == "0x10506455" and ra["fields"].get("0x8bfb6095") == target_key:
                re_val = float(ra["fields"]["0xbf74dfa7"])
                break
        passed = (
            re_val is not None
            and abs(re_val - new_val) < 1e-4
            and 1 <= len(diffs) <= 4
            and len(mut_raw) == len(ent.data)
        )
        return {
            "target": f"{ent.archive_path}/e{ent.entry_index}",
            "archetype": target_key,
            "orig_lodDist": orig_val,
            "new_lodDist": new_val,
            "changed_byte_count": len(diffs),
            "changed_offsets": [f"0x{i:x}" for i in diffs],
            "redecode_verified": passed,
        }
    return None


def run_psin_mutation_test(ridx: ReflectionIndex, ent: Rpf9Entry, doc: Dict[str, Any]) -> Dict[str, Any]:
    """Mutate a bool + int in 0xf4fc446b PSIN, verify payload diff + recomputed CHKS checksum + re-decode."""
    view = parse_container(ent.data, ent.sys_size)
    mut_doc = copy.deepcopy(doc)
    rf = mut_doc["root"]["fields"]
    orig_bool = bool(rf["0x68c71137"])
    orig_int = int(rf["0x53149a19"])
    new_bool = not orig_bool
    new_int = orig_int ^ 0x12345678
    rf["0x68c71137"] = new_bool
    rf["0x53149a19"] = new_int
    enc = ReflectionEncoder(ridx, view, zero_init_blocks=False)
    mut_raw = enc.encode_root(mut_doc)
    diffs = [i for i in range(len(ent.data)) if mut_raw[i] != ent.data[i]]
    cs, _cl = view.sections["CHKS"]
    payload_diffs = [i for i in diffs if i < cs]
    chks_diffs = [i for i in diffs if i >= cs]
    # Verify recomputed CHKS independently
    buf = bytearray(mut_raw)
    stored_len, stored_hash = struct.unpack_from(">II", buf, cs + 8)
    buf[cs + 8 : cs + 16] = b"\x00" * 8
    calc_hash = chks_hash(bytes(buf))
    # Re-decode mutated PSIN
    mut_view = parse_container(mut_raw, ent.sys_size)
    re_doc = ReflectionDecoder(ridx, mut_view).decode_root()
    re_rf = re_doc["root"]["fields"]
    passed = (
        bool(re_rf["0x68c71137"]) == new_bool
        and int(re_rf["0x53149a19"]) == new_int
        and stored_len == len(mut_raw)
        and stored_hash == calc_hash
        and len(payload_diffs) == 5  # 1B bool + 4B int (all 4 bytes flipped by 0x12345678)
        and 1 <= len(chks_diffs) <= 4
        and all(cs + 12 <= i < cs + 16 for i in chks_diffs)
    )
    return {
        "target": f"{ent.archive_path}/e{ent.entry_index}",
        "orig_bool": orig_bool,
        "new_bool": new_bool,
        "orig_int": orig_int,
        "new_int": new_int,
        "payload_changed_bytes": len(payload_diffs),
        "chks_changed_bytes": len(chks_diffs),
        "chks_hash_verified": (stored_hash == calc_hash and stored_len == len(mut_raw)),
        "redecode_verified": passed,
    }


# ---------------------------------------------------------------------------
# Main campaign
# ---------------------------------------------------------------------------

def main() -> int:
    ap = argparse.ArgumentParser(description="Validate EXE ParCodeGen reflection against v73, v74, and PSIN archives.")
    ap.add_argument("--exe", type=Path, required=True)
    ap.add_argument("--xbox-root", type=Path, required=True)
    ap.add_argument("--catalog", type=Path, required=True)
    ap.add_argument("--out-dir", type=Path, required=True)
    ap.add_argument("--git-repo", type=Path, default=Path("."))
    ap.add_argument("--levels-stride", type=int, default=150, help="Stride across 2050 nested levels.rpf sub-archives")
    args = ap.parse_args()

    t0 = time.perf_counter()
    args.out_dir.mkdir(parents=True, exist_ok=True)
    cat = json.loads(args.catalog.read_text(encoding="utf-8"))
    ridx = ReflectionIndex(cat)
    tfit = Tfit2Context(args.exe)
    auditor = SchemaAuditor(ridx)
    aud_by_fmt = {
        "v73_cmapdata": SchemaAuditor(ridx),
        "v74_cmaptypes": SchemaAuditor(ridx),
        "psin_script": SchemaAuditor(ridx),
        "psin_story": SchemaAuditor(ridx),
        "psin_data_top": SchemaAuditor(ridx),
        "psin_data_nested": SchemaAuditor(ridx),
    }

    # Load ground-truth TSVs from features/interiors strictly via read-only `git show`
    interiors_rows = load_git_tsv(args.git_repo, "features/interiors:docs/native/INTERIORS.tsv")
    entrances_rows = load_git_tsv(args.git_repo, "features/interiors:docs/native/INTERIORS_ENTRANCES.tsv")
    story_rows = load_git_tsv(args.git_repo, "features/interiors:docs/native/INTERIORS_STORY.tsv")

    # Targeted levels.rpf nested indices (rich mix of MLOs, default sets, exterior/inner doors, locked/unfrozen)
    targeted_levels = {
        350, 424, 478, 523, 617, 647, 757,
        1871, 1874, 1947, 1950, 1957, 1961, 1964, 1971, 1978,
    }
    stratified_levels = set(range(0, 2050, max(1, args.levels_stride)))
    selected_levels = targeted_levels | stratified_levels

    # Index INTERIORS.tsv placements & prototypes by (archive_path, entry_index)
    v73_targets: Dict[Tuple[str, int], List[Dict[str, str]]] = {}
    v74_targets: Dict[Tuple[str, int], List[Dict[str, str]]] = {}
    for row in interiors_rows:
        pl = parse_rpf_loc(row.get("placement", ""))
        if pl is not None:
            v73_targets.setdefault((pl[0], pl[1]), []).append(row)
        pr = parse_rpf_loc(row.get("prototype", ""))
        if pr is not None:
            v74_targets.setdefault((pr[0], pr[1]), []).append(row)

    # Index INTERIORS_ENTRANCES.tsv map doors by door_guid
    entrance_doors_by_guid: Dict[str, List[Dict[str, str]]] = {}
    for row in entrances_rows:
        dg = row.get("door_guid", "")
        if row.get("side") == "map" and dg and dg != "-":
            entrance_doors_by_guid.setdefault(dg.lower(), []).append(row)

    # -----------------------------------------------------------------------
    # 1 & 2. levels.rpf: v73 (CMapData) & v74 (CMapTypes)
    # -----------------------------------------------------------------------
    t_lvl = time.perf_counter()
    v73_stats = FormatStats("v73_CMapData")
    v74_stats = FormatStats("v74_CMapTypes")
    v73_xval = {
        "placements_checked": 0,
        "placements_all_fields_exact": 0,
        "field_checks": Counter(),
        "field_mismatches": [],
        "map_doors_checked": 0,
        "map_doors_exact": 0,
        "entrance_doors_checked": 0,
        "entrance_doors_exact": 0,
    }
    v74_xval = {
        "prototypes_checked": 0,
        "prototypes_all_fields_exact": 0,
        "field_checks": Counter(),
        "field_mismatches": [],
        "inner_doors_checked": 0,
        "inner_doors_exact": 0,
    }
    v73_sample_saved = False
    v74_sample_saved = False
    v73_mutation_res = None
    v74_mutation_res = None

    with open(args.xbox_root / "levels.rpf", "rb") as f:
        for ent in iter_rpf9_entries(
            f, 0, "levels.rpf", tfit, {73, 74}, only_nested_indices=selected_levels
        ):
            loc = f"{ent.archive_path}/e{ent.entry_index}"
            stats = v73_stats if ent.version == 73 else v74_stats
            try:
                view = parse_container(ent.data, ent.sys_size)
                auditor.audit_view(view, loc)
                aud_by_fmt["v73_cmapdata" if ent.version == 73 else "v74_cmaptypes"].audit_view(view, loc)
                res = roundtrip_verify(ridx, ent.data, ent.sys_size)
                stats.record(loc, res)
            except Exception as exc:
                stats.total += 1
                stats.exceptions.append({"loc": loc, "err": f"{type(exc).__name__}: {exc}"})
                continue

            if not res.get("supported"):
                continue
            doc = res["doc"]

            if ent.version == 73 and res["root_type"] == "0xd3593fa6":
                facts = _extract_v73_cmapdata_facts(doc)
                # Cross-validate against INTERIORS.tsv
                rows = v73_targets.get((ent.archive_path, ent.entry_index))
                if rows:
                    for row in rows:
                        v73_xval["placements_checked"] += 1
                        g = row["guid"].lower()
                        mlo = facts["mlos"].get(g)
                        ok = mlo is not None
                        if mlo is not None:
                            # Compare all 8 fields!
                            checks = [
                                ("archetype", mlo["archetype"] == row["archetype"].lower()),
                                ("name_hash", mlo["name_hash"] == row["name_hash"].lower()),
                                ("xyz", xyz_close(mlo["xyz"], parse_xyz(row["xyz"]) or (0, 0, 0))),
                                ("exterior_portals", mlo["exterior_portals"] == int(row["exterior_portals"])),
                                ("map_flags", facts["flags"] == int(row["map_flags"])),
                                ("content_flags", facts["content_flags"] == int(row["content_flags"])),
                            ]
                            sb = row["stream_bounds"].split(";")
                            smin = parse_xyz(sb[0])
                            smax = parse_xyz(sb[1]) if len(sb) == 2 else None
                            if smin and smax:
                                checks.append(("stream_bounds", xyz_close(facts["stream_min"], smin) and xyz_close(facts["stream_max"], smax)))
                            tsv_sets = [] if row["default_sets"] in ("", "-") else sorted(s.lower() for s in row["default_sets"].split(";"))
                            checks.append(("default_sets", mlo["default_sets"] == tsv_sets))
                            for cname, passed in checks:
                                v73_xval["field_checks"][f"{cname}_{'pass' if passed else 'fail'}"] += 1
                                if not passed:
                                    ok = False
                                    if len(v73_xval["field_mismatches"]) < 10:
                                        v73_xval["field_mismatches"].append({"loc": loc, "guid": g, "field": cname})
                            # Also check map_door_states (guid:locked,frozen,ratio)
                            mds = row.get("map_door_states", "")
                            if mds and mds != "-":
                                for item in mds.split(";"):
                                    dg, st_str = item.split(":")
                                    dl, df, dr = st_str.split(",")
                                    drec = facts["doors"].get(dg.lower())
                                    if drec is not None:
                                        v73_xval["map_doors_checked"] += 1
                                        if drec["locked"] == int(dl) and drec["frozen"] == int(df) and abs(drec["ratio"] - float(dr)) < 1e-3:
                                            v73_xval["map_doors_exact"] += 1
                        if ok:
                            v73_xval["placements_all_fields_exact"] += 1

                    if not v73_sample_saved and facts["mlos"] and facts["doors"]:
                        (args.out_dir / "sample_v73_cmapdata.json").write_text(
                            json.dumps({"source": loc, "key": f"{ent.key_u64:016x}", "document": doc}, indent=2),
                            encoding="utf-8",
                        )
                        v73_sample_saved = True

                # Cross-validate all doors found in this v73 against INTERIORS_ENTRANCES.tsv
                for dg, drec in facts["doors"].items():
                    erows = entrance_doors_by_guid.get(dg)
                    if erows:
                        for er in erows:
                            v73_xval["entrance_doors_checked"] += 1
                            hxyz = parse_xyz(er["hinge_xyz"])
                            if (
                                drec["locked"] == int(er["locked"])
                                and drec["frozen"] == int(er["frozen"])
                                and abs(drec["ratio"] - float(er["ratio"])) < 1e-3
                                and (hxyz is None or xyz_close(drec["xyz"], hxyz, tol=5e-3))
                            ):
                                v73_xval["entrance_doors_exact"] += 1

                if v73_mutation_res is None and facts["doors"]:
                    v73_mutation_res = run_v73_mutation_test(ridx, ent, doc)

            elif ent.version == 74 and res["root_type"] == "0xd98bb561":
                archs = _extract_v74_cmaptypes_facts(doc)
                rows = v74_targets.get((ent.archive_path, ent.entry_index))
                if rows:
                    for row in rows:
                        v74_xval["prototypes_checked"] += 1
                        ak = row["archetype"].lower()
                        arec = archs.get(ak)
                        ok = arec is not None
                        if arec is not None:
                            checks = [
                                ("name_hash", arec["name_hash"] == row["name_hash"].lower()),
                                ("rooms", arec["rooms_non_limbo"] == int(row["rooms"])),
                                ("room0_limbo", arec["room0_name_hash"] == "e69e4c84"),
                                ("portals", arec["portals_total"] == int(row["portals"])),
                            ]
                            for cname, passed in checks:
                                v74_xval["field_checks"][f"{cname}_{'pass' if passed else 'fail'}"] += 1
                                if not passed:
                                    ok = False
                                    if len(v74_xval["field_mismatches"]) < 10:
                                        v74_xval["field_mismatches"].append({"loc": loc, "archetype": ak, "field": cname})
                            # Inner doors check (base_doors union default_sets doors)
                            tsv_inner = [] if row["inner_doors"] in ("", "-") else sorted(s.lower() for s in row["inner_doors"].split(";"))
                            if tsv_inner:
                                tsv_sets = [] if row["default_sets"] in ("", "-") else [s.lower() for s in row["default_sets"].split(";")]
                                got_inner = set(arec["base_doors"])
                                for sn in tsv_sets:
                                    got_inner.update(arec["set_doors"].get(sn, []))
                                v74_xval["inner_doors_checked"] += 1
                                if sorted(got_inner) == tsv_inner:
                                    v74_xval["inner_doors_exact"] += 1
                        if ok:
                            v74_xval["prototypes_all_fields_exact"] += 1

                    if not v74_sample_saved and archs:
                        (args.out_dir / "sample_v74_cmaptypes.json").write_text(
                            json.dumps({"source": loc, "key": f"{ent.key_u64:016x}", "document": doc}, indent=2),
                            encoding="utf-8",
                        )
                        v74_sample_saved = True

                if v74_mutation_res is None and archs:
                    v74_mutation_res = run_v74_mutation_test(ridx, ent, doc)

    t_lvl_s = round(time.perf_counter() - t_lvl, 2)
    print(f"[validate] levels.rpf done in {t_lvl_s:.2f}s: v73={v73_stats.total} (strict={v73_stats.strict_exact}), v74={v74_stats.total} (strict={v74_stats.strict_exact})", flush=True)

    # -----------------------------------------------------------------------
    # 3A. script.rpf — EXHAUSTIVE 100% (all 1,012 PSINs)
    # -----------------------------------------------------------------------
    t_scr = time.perf_counter()
    script_stats = FormatStats("PSIN_script.rpf")
    script_sample_saved = False
    script_e514_xval: Dict[str, Any] = {"found": False, "archetype_00a7f6cf8aa0049e_found": False}
    with open(args.xbox_root / "script.rpf", "rb") as f:
        for ent in iter_rpf9_entries(f, 0, "script.rpf", tfit, {999}, psin_only=True):
            loc = f"{ent.archive_path}/e{ent.entry_index}"
            try:
                view = parse_container(ent.data, ent.sys_size)
                auditor.audit_view(view, loc)
                aud_by_fmt["psin_script"].audit_view(view, loc)
                res = roundtrip_verify(ridx, ent.data, ent.sys_size)
                script_stats.record(loc, res)
            except Exception as exc:
                script_stats.total += 1
                script_stats.exceptions.append({"loc": loc, "err": f"{type(exc).__name__}: {exc}"})
                continue
            if not res.get("supported"):
                continue
            if ent.archive_path == "script.rpf:1" and ent.entry_index == 514:
                script_e514_xval["found"] = True
                script_e514_xval["key"] = f"{ent.key_u64:016x}"
                script_e514_xval["archetype_00a7f6cf8aa0049e_found"] = _contains_u64_hex(res["doc"], "00a7f6cf8aa0049e")
            if not script_sample_saved and res["coverage"]["decoded_instances"] >= 3:
                (args.out_dir / "sample_psin_script.json").write_text(
                    json.dumps({"source": loc, "key": f"{ent.key_u64:016x}", "document": res["doc"]}, indent=2),
                    encoding="utf-8",
                )
                script_sample_saved = True
    t_scr_s = round(time.perf_counter() - t_scr, 2)
    print(f"[validate] script.rpf done in {t_scr_s:.2f}s: n={script_stats.total} (strict={script_stats.strict_exact})", flush=True)

    # -----------------------------------------------------------------------
    # 3B. pack/story000/story000_script.rpf — EXHAUSTIVE 100% (all 2,309 PSINs)
    # -----------------------------------------------------------------------
    t_sto = time.perf_counter()
    story_stats = FormatStats("PSIN_story000_script.rpf")
    story_rows_by_entry: Dict[int, List[Dict[str, str]]] = {}
    for row in story_rows:
        story_rows_by_entry.setdefault(int(row["psin_entry"]), []).append(row)
    story_xval = {
        "tsv_rows_total": len(story_rows),
        "rows_checked": 0,
        "psin_key_exact": 0,
        "name_hash_exact": 0,
        "dict_key_and_door_guid_exact": 0,
        "mismatches": [],
    }
    story_sample_saved = False
    psin_mutation_res = None

    with open(args.xbox_root / "pack" / "story000" / "story000_script.rpf", "rb") as f:
        for ent in iter_rpf9_entries(f, 0, "story000_script.rpf", tfit, {999}, psin_only=True):
            loc = f"{ent.archive_path}/e{ent.entry_index}"
            try:
                view = parse_container(ent.data, ent.sys_size)
                auditor.audit_view(view, loc)
                aud_by_fmt["psin_story"].audit_view(view, loc)
                res = roundtrip_verify(ridx, ent.data, ent.sys_size)
                story_stats.record(loc, res)
            except Exception as exc:
                story_stats.total += 1
                story_stats.exceptions.append({"loc": loc, "err": f"{type(exc).__name__}: {exc}"})
                continue
            if not res.get("supported"):
                continue
            doc = res["doc"]
            srows = story_rows_by_entry.get(ent.entry_index)
            if srows:
                facts = _extract_story_psin_facts(doc)
                for sr in srows:
                    story_xval["rows_checked"] += 1
                    k_ok = f"{ent.key_u64:016x}" == sr["psin_key"].lower()
                    n_ok = facts["name_hash"] == sr["name_hash"].lower()
                    dk = sr["dict_key"].lower()
                    dg = sr["door_guid"].lower()
                    d_ok = dg in facts["doors_by_dict_key"].get(dk, set())
                    if k_ok:
                        story_xval["psin_key_exact"] += 1
                    if n_ok:
                        story_xval["name_hash_exact"] += 1
                    if d_ok:
                        story_xval["dict_key_and_door_guid_exact"] += 1
                    if not (k_ok and n_ok and d_ok) and len(story_xval["mismatches"]) < 10:
                        story_xval["mismatches"].append({
                            "entry": ent.entry_index, "k_ok": k_ok, "n_ok": n_ok, "d_ok": d_ok,
                            "got_name": facts["name_hash"], "want_name": sr["name_hash"],
                        })
                if not story_sample_saved and ent.entry_index == 1122:
                    (args.out_dir / "sample_psin_story.json").write_text(
                        json.dumps({"source": loc, "key": f"{ent.key_u64:016x}", "document": doc}, indent=2),
                        encoding="utf-8",
                    )
                    story_sample_saved = True
            if psin_mutation_res is None and res["root_type"] == "0xf4fc446b":
                psin_mutation_res = run_psin_mutation_test(ridx, ent, doc)
    t_sto_s = round(time.perf_counter() - t_sto, 2)
    print(f"[validate] story000_script.rpf done in {t_sto_s:.2f}s: n={story_stats.total} (strict={story_stats.strict_exact})", flush=True)

    # -----------------------------------------------------------------------
    # 3C. data.rpf — EXHAUSTIVE 100% (all 375 top-level + 1,906 nested = 2,281 PSINs)
    # -----------------------------------------------------------------------
    t_dat = time.perf_counter()
    data_top_stats = FormatStats("PSIN_data.rpf_top_level")
    data_nested_stats = FormatStats("PSIN_data.rpf_nested")
    data_sample_saved = False
    e620_door_cfg_check: Dict[str, Any] = {"found": False}

    with open(args.xbox_root / "data.rpf", "rb") as f:
        for ent in iter_rpf9_entries(f, 0, "data.rpf", tfit, {999}, psin_only=True):
            loc = f"{ent.archive_path}/e{ent.entry_index}"
            is_top = (ent.archive_path == "data.rpf")
            stats = data_top_stats if is_top else data_nested_stats
            try:
                view = parse_container(ent.data, ent.sys_size)
                auditor.audit_view(view, loc)
                aud_by_fmt["psin_data_top" if is_top else "psin_data_nested"].audit_view(view, loc)
                res = roundtrip_verify(ridx, ent.data, ent.sys_size)
                stats.record(loc, res)
            except Exception as exc:
                stats.total += 1
                stats.exceptions.append({"loc": loc, "err": f"{type(exc).__name__}: {exc}"})
                continue

            if is_top and ent.entry_index == 620 and ent.key_u64 == 0x35E90613CCDB62F1:
                # Explicitly audit inner 0x519011b6 structs using EXE reflection directly on blocks 3 & 5!
                # Outer wrapper 0x8fb9ae81/0x879ce76c/0x243b5e8b are absent from retail EXE reflection.
                dec_e620 = ReflectionDecoder(ridx, view)
                id_blk = view.blocks[2]      # slot 3: 0x879ce76c[371], stride 0x190, embedded 0x519011b6 at +0x10
                preset_blk = view.blocks[4]  # slot 5: 0x243b5e8b[21], stride 0x190, embedded 0x519011b6 at +0x10
                id_cnt = id_blk.size // 0x190
                preset_cnt = preset_blk.size // 0x190
                id_locked = 0
                preset_locked = 0
                for i in range(id_cnt):
                    obj = dec_e620._decode_struct(0x519011B6, id_blk.slot, i * 0x190 + 0x10)
                    if obj["fields"].get("0xbf01e4bb"):
                        id_locked += 1
                for i in range(preset_cnt):
                    obj = dec_e620._decode_struct(0x519011B6, preset_blk.slot, i * 0x190 + 0x10)
                    if obj["fields"].get("0xbf01e4bb"):
                        preset_locked += 1
                e620_door_cfg_check = {
                    "found": True,
                    "key": f"{ent.key_u64:016x}",
                    "outer_root_type": "0x8fb9ae81",
                    "outer_root_in_exe_reflection": False,
                    "inner_type_0x519011b6_in_exe_reflection": True,
                    "id_entries_decoded_via_reflection": id_cnt,
                    "id_startsLocked_true_count": id_locked,
                    "preset_entries_decoded_via_reflection": preset_cnt,
                    "preset_startsLocked_true_count": preset_locked,
                    "matches_interiors_md": (id_cnt == 371 and preset_cnt == 21 and id_locked == 0 and preset_locked == 0),
                }

            if (
                not data_sample_saved
                and is_top
                and res.get("supported")
                and res["strict_zero_init_exact"]
                and not res["coverage"]["missing_structs"]
                and 5 <= res["coverage"]["decoded_instances"] <= 40
            ):
                (args.out_dir / "sample_psin_data.json").write_text(
                    json.dumps({"source": loc, "key": f"{ent.key_u64:016x}", "document": res["doc"]}, indent=2),
                    encoding="utf-8",
                )
                data_sample_saved = True
    t_dat_s = round(time.perf_counter() - t_dat, 2)
    print(f"[validate] data.rpf done in {t_dat_s:.2f}s: top={data_top_stats.total} (pso2={data_top_stats.supported}, strict={data_top_stats.strict_exact}), nested={data_nested_stats.total} (strict={data_nested_stats.strict_exact})", flush=True)

    # Assemble final summary JSON
    summary = {
        "meta": {
            "catalog_path": str(args.catalog),
            "catalog_structs": len(cat["structs"]),
            "catalog_enums": len(cat["enums"]),
            "levels_nested_selected": len(selected_levels),
            "levels_nested_targeted": len(targeted_levels),
            "levels_stride": args.levels_stride,
            "elapsed_seconds": {
                "levels_v73_v74": t_lvl_s,
                "script_rpf_psin": t_scr_s,
                "story000_script_rpf_psin": t_sto_s,
                "data_rpf_psin": t_dat_s,
                "total": round(time.perf_counter() - t0, 2),
            },
        },
        "schema_parity_exe_vs_disk": auditor.summary(),
        "schema_parity_by_format": {k: v.summary() for k, v in aud_by_fmt.items()},
        "v73_cmapdata": {
            "roundtrip": v73_stats.to_dict(),
            "cross_validation_vs_interiors_tsv": {
                **v73_xval,
                "field_checks": dict(v73_xval["field_checks"]),
            },
            "mutation_test": v73_mutation_res,
        },
        "v74_cmaptypes": {
            "roundtrip": v74_stats.to_dict(),
            "cross_validation_vs_interiors_tsv": {
                **v74_xval,
                "field_checks": dict(v74_xval["field_checks"]),
            },
            "mutation_test": v74_mutation_res,
        },
        "psin_script_rpf": {
            "roundtrip": script_stats.to_dict(),
            "cross_validation_e514": script_e514_xval,
        },
        "psin_story000_script_rpf": {
            "roundtrip": story_stats.to_dict(),
            "cross_validation_vs_interiors_story_tsv": story_xval,
            "mutation_test": psin_mutation_res,
        },
        "psin_data_rpf": {
            "top_level_roundtrip": data_top_stats.to_dict(),
            "nested_roundtrip": data_nested_stats.to_dict(),
            "e620_startsLocked_check": e620_door_cfg_check,
        },
    }

    out_path = args.out_dir / "validation_summary.json"
    out_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")
    print(f"Wrote {out_path} in {summary['meta']['elapsed_seconds']['total']:.2f}s")
    print(json.dumps({
        "elapsed": summary["meta"]["elapsed_seconds"],
        "schema_parity": {
            k: summary["schema_parity_exe_vs_disk"][k]
            for k in ("files_audited", "unique_non_synthetic_structs_on_disk", "matched_in_exe", "missing_in_exe_count", "size_mismatch_count", "offset_mismatch_count", "extra_disk_member_count", "extra_exe_member_count")
        },
        "v73": {k: summary["v73_cmapdata"]["roundtrip"][k] for k in ("files_total", "strict_zero_init_exact", "full_preserve_pad_exact", "strict_diff_covered_files", "strict_diff_pad_only_files", "weighted_coverage_pct")},
        "v73_xval": {k: summary["v73_cmapdata"]["cross_validation_vs_interiors_tsv"][k] for k in ("placements_checked", "placements_all_fields_exact", "map_doors_checked", "map_doors_exact", "entrance_doors_checked", "entrance_doors_exact")},
        "v73_mut": v73_mutation_res["redecode_verified"] if v73_mutation_res else None,
        "v74": {k: summary["v74_cmaptypes"]["roundtrip"][k] for k in ("files_total", "strict_zero_init_exact", "full_preserve_pad_exact", "strict_diff_covered_files", "strict_diff_pad_only_files", "weighted_coverage_pct")},
        "v74_xval": {k: summary["v74_cmaptypes"]["cross_validation_vs_interiors_tsv"][k] for k in ("prototypes_checked", "prototypes_all_fields_exact", "inner_doors_checked", "inner_doors_exact")},
        "v74_mut": v74_mutation_res["redecode_verified"] if v74_mutation_res else None,
        "script_psin": {k: summary["psin_script_rpf"]["roundtrip"][k] for k in ("files_total", "strict_zero_init_exact", "full_preserve_pad_exact", "strict_diff_covered_files", "weighted_coverage_pct")},
        "story_psin": {k: summary["psin_story000_script_rpf"]["roundtrip"][k] for k in ("files_total", "strict_zero_init_exact", "full_preserve_pad_exact", "strict_diff_covered_files", "weighted_coverage_pct")},
        "story_xval": story_xval,
        "psin_mut": psin_mutation_res["redecode_verified"] if psin_mutation_res else None,
        "data_top": {k: summary["psin_data_rpf"]["top_level_roundtrip"][k] for k in ("files_total", "files_supported_pso2_or_0drp", "files_legacy_pso1", "strict_zero_init_exact", "full_preserve_pad_exact", "files_with_missing_exe_structs", "distinct_root_types", "weighted_coverage_pct")},
        "data_nested": {k: summary["psin_data_rpf"]["nested_roundtrip"][k] for k in ("files_total", "files_supported_pso2_or_0drp", "strict_zero_init_exact", "full_preserve_pad_exact", "files_with_missing_exe_structs", "distinct_root_types", "weighted_coverage_pct")},
        "e620": e620_door_cfg_check,
    }, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
