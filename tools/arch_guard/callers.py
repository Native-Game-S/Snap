"""Read-only direct-call audit of the original image. Requires pefile and capstone."""
import argparse
import bisect
import collections
import pathlib
import re
import struct

import capstone
import pefile

from bridge_guard import REPO, relinker_metrics


def original_image():
    source = (REPO / 'tools/pe_relinker/src/main.rs').read_text(encoding='utf-8')
    return pathlib.Path(re.search(r'default_value = r"([^"]+\.exe\.bak)"', source)[1])


class Image:
    def __init__(self, path):
        self.pe = pefile.PE(str(path), fast_load=True)
        self.md = capstone.Cs(capstone.CS_ARCH_X86, capstone.CS_MODE_64)
        directory = self.pe.OPTIONAL_HEADER.DATA_DIRECTORY[3]
        self.functions = list(struct.iter_unpack('<III', self.pe.get_data(directory.VirtualAddress, directory.Size)))
        self.starts = [entry[0] for entry in self.functions]

    def owner(self, addr):
        start, end, _ = self.functions[bisect.bisect_right(self.starts, addr) - 1]
        return start if start <= addr < end else None

    def direct(self, targets):
        section = next(s for s in self.pe.sections if s.Name.rstrip(b'\0') == b'.text')
        code = section.get_data()
        result = collections.defaultdict(list)
        for match in re.finditer(rb'[\xe8\xe9]', code[:-4]):
            pos = match.start()
            addr = section.VirtualAddress + pos
            dest = addr + 5 + struct.unpack_from('<i', code, pos + 1)[0]
            if dest in targets:
                result[dest].append(addr)
        return result

    def disasm(self, addr, length):
        return self.md.disasm_lite(self.pe.get_data(addr, length), addr)

    def rip_refs(self, targets):
        section = next(s for s in self.pe.sections if s.Name.rstrip(b'\0') == b'.text')
        code = section.get_data()
        # RIP-relative addressing has mod=00 and r/m=101. Verify candidates
        # against the instruction stream from the enclosing unwind entry.
        for match in re.finditer(rb'[\x05\x0d\x15\x1d\x25\x2d\x35\x3d]', code[:-4]):
            pos = match.start() + 1
            end = section.VirtualAddress + pos + 4
            base = end + struct.unpack_from('<i', code, pos)[0]
            if not any(base + n in targets for n in (0, 1, 2, 4)):
                continue
            start = self.owner(end - 1)
            if start is None:
                continue
            for a, size, mn, op in self.disasm(start, end + 4 - start):
                if a < end <= a + size and 'rip' in op and base + a + size - end in targets:
                    yield base+a+size-end, start, a, mn, op


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('rva', nargs='*', type=lambda s: int(s, 16))
    cli.add_argument('--exe', type=pathlib.Path, default=original_image())
    cli.add_argument('--hc', action='store_true')
    cli.add_argument('--rip', action='store_true', help='find RIP-relative references in unwind-covered code')
    cli.add_argument('--before', type=int, default=0)
    cli.add_argument('--after', type=int, default=0)
    cli.add_argument('--dump', type=int, help='disassemble this many bytes at each RVA instead')
    opts = cli.parse_args()
    image = Image(opts.exe)
    if opts.dump:
        for addr in opts.rva:
            for a, _, mn, op in image.disasm(addr, opts.dump):
                print(f'{a:08x} {mn} {op}')
        return
    targets = set(opts.rva)
    if opts.rip:
        for target, owner, site, mn, op in image.rip_refs(targets):
            print(f'{target:08x} {owner:08x} / {site:08x} {mn} {op}')
        return
    if opts.hc:
        metrics = relinker_metrics()
        targets.update(addr for name, addr, *_ in metrics['patches'] if name.startswith('hc_'))
    refs = image.direct(targets)
    for target in sorted(targets):
        print(f'{target:08x}: {len(refs[target])} direct references')
        for site in refs[target]:
            start = image.owner(site)
            owner = f'{start:08x}' if start is not None else 'no-pdata'
            print(f'  {owner} / {site:08x}', end=' ')
            if opts.before and start:
                lines = list(image.disasm(start, site - start))
                if not lines or sum(lines[-1][:2]) != site:
                    raise ValueError(f'check instruction boundary at {site:x}')
                print('; '.join(f'{m} {o}' for _, _, m, o in lines[-opts.before:]), end=' -> ')
            tail = list(image.disasm(site, 5 + 15 * opts.after))[:opts.after + 1]
            print('; '.join(f'{m} {o}'.strip() for _, _, m, o in tail))


if __name__ == '__main__':
    main()
