"""Reproduce the 88 reclassifications and compare relocation/call evidence, not reachability."""
import argparse
import csv
import pathlib
import re
import struct
import subprocess

from bridge_guard import REPO, RETURN_CONST_ACTIONS, relinker_metrics
from callers import Image, original_image


def inventory(rev):
    text = subprocess.check_output(['git', 'show', f'{rev}:docs/native/BRIDGE_INVENTORY.md'], cwd=REPO)
    rows = {}
    for line in text.decode().split('\n## 6.', 1)[0].splitlines():
        if not line.startswith('| ') or 'pe_relinker/src/' not in line:
            continue
        fields = line.split(' | ')
        m = re.search(r'`(0x[0-9a-fA-F_]+)` `([^`]+)`', fields[1])
        if m:
            rows[m[2]] = int(m[1], 0), fields[3].strip('*')
    return rows


def code_refs(image, targets):
    refs = image.direct(targets)
    out = {t: [] for t in targets}
    for target, sites in refs.items():
        for site in sites:
            start = image.owner(site)
            if start is not None:
                code = list(image.disasm(start, site + 5 - start))
                if not code or code[-1][0] != site:
                    out[target].append(f'?boundary/{site:08x}')
                    continue
            owner = f'{start:08x}' if start is not None else '?leaf'
            op = next(image.disasm(site, 5))[2]
            out[target].append(f'{owner}/{site:08x}:{op}')
    return out


def absolute_refs(image, targets):
    base = image.pe.OPTIONAL_HEADER.ImageBase
    addresses = {struct.pack('<Q', base + t): t for t in targets}
    pattern = re.compile(b'|'.join(map(re.escape, addresses)))
    out = {t: [] for t in targets}
    for section in image.pe.sections:
        for match in pattern.finditer(section.get_data()):
            out[addresses[match[0]]].append(f'{section.VirtualAddress + match.start():08x}')
    return out


def rip_refs(image, targets):
    out = {t: [] for t in targets}
    for t, owner, site, op, _ in image.rip_refs(targets):
        out[t].append(f'{owner:08x}/{site:08x}:{op}')
    return out


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('output', type=pathlib.Path)
    cli.add_argument('--exe', type=pathlib.Path, default=REPO / 'build/doomsday.exe')
    opts = cli.parse_args()
    old, candidate = inventory('2169cee'), inventory('3575ef7')
    targets = {a: name for name, (a, kind) in candidate.items()
               if kind == '伪造结果' and old.get(name) == (a, '原生')}
    if len(targets) != 88:
        raise ValueError(f'expected 88 unique RVAs, got {len(targets)}')
    current = {a: (name, act) for name, a, _, _, act in relinker_metrics()['patches']}
    before, after = Image(original_image()), Image(opts.exe)
    refs = [code_refs(i, targets) for i in (before, after)]
    addresses = [absolute_refs(i, targets) for i in (before, after)]
    relative = [rip_refs(i, targets) for i in (before, after)]
    with opts.output.open('w', encoding='utf-8', newline='') as dst:
        writer = csv.writer(dst, delimiter='\t', lineterminator='\n')
        writer.writerow(['rva', 'label', 'current', 'original_E8_E9', 'linked_E8_E9',
                         'original_abs64', 'linked_abs64', 'original_rip', 'linked_rip',
                         'original_entry', 'linked_entry'])
        for a, name in sorted(targets.items()):
            status = 'removed'
            if a in current:
                label, status = current[a]
                if label != name or status not in RETURN_CONST_ACTIONS:
                    raise ValueError(f'review changed patch: {name}, {label}, {status}')
            seq = [';'.join(r[a]) or '-' for r in refs + addresses + relative]
            entry = [next(i.disasm(a, 16))[2:] for i in (before, after)]
            writer.writerow([f'{a:08x}', name, status, *seq, *[' '.join(x).strip() for x in entry]])
    print(f'{len(targets)} entries, {len(targets.keys() - current.keys())} removed')


if __name__ == '__main__':
    main()
