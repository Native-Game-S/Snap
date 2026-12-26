"""Cross-reference a compiler failure TSV against PSO stage keys and run evidence."""
import argparse
import collections
import csv
import pathlib
import re


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('failures', type=pathlib.Path)
    cli.add_argument('manifest', type=pathlib.Path)
    cli.add_argument('runs', type=pathlib.Path)
    cli.add_argument('output', type=pathlib.Path)
    cli.add_argument('--remaining', type=pathlib.Path, help='failure TSV from the follow-up full build')
    args = cli.parse_args()
    with args.failures.open(encoding='utf-8', newline='') as src:
        rows = list(csv.DictReader(src, delimiter='\t'))
    keys = {r['digest'] for r in rows}
    if len(keys) != len(rows) or any(not re.fullmatch('[a-f0-9]{32}', k) for k in keys):
        raise ValueError('duplicate or invalid failure digest')
    remaining = None
    if args.remaining:
        with args.remaining.open(encoding='utf-8', newline='') as src:
            followup = list(csv.DictReader(src, delimiter='\t'))
        remaining = {r['digest']: r['error'] for r in followup}
        if len(remaining) != len(followup) or not remaining.keys() <= keys:
            raise ValueError('follow-up has duplicate or new failures; review both sets')
    users = collections.defaultdict(set)
    stages = collections.defaultdict(set)
    logs = collections.defaultdict(set)
    known = set()
    for file in [args.manifest, *sorted(args.runs.glob('*/gfx_pso_manifest.tsv'))]:
        extra = set()
        with file.open(encoding='utf-8', newline='') as src:
            for n, row in enumerate(csv.reader(src, delimiter='\t'), 1):
                if row and row[0].startswith('#'):
                    continue
                if len(row) != 14:
                    raise ValueError(f'{file}:{n}: malformed PSO')
                if row[0] not in known:
                    extra.add(row[0])
                for part in row[1].split(','):
                    stage, key = part.split(':')
                    stages[stage].add(key)
                    if key in keys:
                        users[key].add(f'{stage}:{row[0]}')
        print(file, 'new:', len(extra), sorted(extra) if len(extra) < 32 else '')
        known.update(extra)
    for path in sorted(args.runs.glob('*/*.log')):
        for key in set(re.findall(r'(?i)\b[0-9a-f]{32}\b', path.read_text(encoding='utf-8', errors='replace'))):
            if key.lower() in keys:
                logs[key.lower()].add(f'{path.parent.name}/{path.name}')
    with args.output.open('w', encoding='utf-8', newline='') as dst:
        out = csv.writer(dst, delimiter='\t', lineterminator='\n')
        header = ['digest', 'name', 'error', 'native_stages', 'stage:pso', 'log_mentions']
        if remaining is not None:
            header.append('followup')
        out.writerow(header)
        for r in rows:
            k = r['digest']
            fields = [k, r['name'], r['error'], r['native_stages'], ','.join(sorted(users[k])), ','.join(sorted(logs[k]))]
            if remaining is not None:
                fields.append(remaining.get(k, 'validated'))
            out.writerow(fields)
    print('unique PSOs:', len(known), 'unique keys by stage:', {s: len(v) for s, v in stages.items()})
    print('failed:', len(rows), 'PSO matches:', sum(map(bool, users.values())),
          'log mentions:', sum(map(bool, logs.values())))


if __name__ == '__main__':
    main()
