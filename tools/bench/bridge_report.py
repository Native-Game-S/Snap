"""Read-only summary of queued bridge runs and untrimmed settled city frames."""
import argparse
import csv
import math
import pathlib
import re
from itertools import pairwise

import numpy as np


def city_frames(path):
    with (path / 'frame_times_3d.tsv').open(encoding='utf-8', newline='') as src:
        rows = [r for r in csv.DictReader(src, delimiter='\t') if 2 <= float(r['t_settle_sec']) <= 32]
    if not rows or float(rows[-1]['t_settle_sec']) - float(rows[0]['t_settle_sec']) < 29.5:
        raise ValueError(f'{path.name}: incomplete 30s window')
    return np.array([float(r['frame_ms']) for r in rows])


def metrics(name, frames):
    n = len(frames)
    slow = np.sort(frames)[::-1]
    floor = slow[:max(1, n // 100)].mean()
    ceil = slow[:math.ceil(n / 100)].mean()
    median, p99 = np.percentile(frames, [50, 99])
    over = int((frames > 33.3).sum())
    print(f'| {name} | {n} | {frames.mean():.2f} / {1000 / frames.mean():.2f} | {median:.2f} | '
          f'{p99:.2f} | {floor:.2f} / {ceil:.2f} | {frames.max():.2f} | {over} ({over * 100 / n:.2f}%) |')


def read_log(path):
    data = path.read_bytes()
    return data.decode('utf-16' if data.startswith(b'\xff\xfe') else 'utf-8-sig', errors='replace')


def menu_returns(folder, native):
    settled = re.search(r'\[TELEPORT_SETTLED\].*?timeout=false t_anc=([\d.]+)s', read_log(folder / 'gta6pc.log'))
    if not settled:
        raise ValueError(f'{folder}: missing menu settle')
    samples = [int(n) for t, n in re.findall(r'Frame #\d+: t_anc=([\d.]+)s .*?mesh_per_frame=(\d+)', native)
               if float(t) >= float(settled[1])]
    returns = sum(before < 100 and after >= 200 for before, after in pairwise(samples))
    return f'{folder.name}: menu samples={len(samples)} returns={returns} last_mesh={samples[-1]}'


def vram_summary(folder):
    with (folder / 'vram_ledger.tsv').open(encoding='utf-8', newline='') as src:
        rows = [(float(r['dxgi_local_mb']), float(r['dxgi_budget_mb']))
                for r in csv.DictReader(src, delimiter='\t') if r['t_anc'] and float(r['t_anc']) >= 0]
    usage, budget = np.array(rows).T
    return (f'{folder.name}: n={len(rows)} local median/peak={np.median(usage):.1f}/{usage.max():.1f} '
            f'budget min={budget.min():.1f} min margin={(budget - usage).min():.1f} MiB')


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('runs', type=pathlib.Path)
    cli.add_argument('--queue', type=pathlib.Path, default=pathlib.Path('build/gpu_queue_log.txt'))
    cli.add_argument('--reference', nargs='*', type=pathlib.Path, default=[])
    args = cli.parse_args()
    prefix = re.escape(args.runs.name)
    pattern = re.compile(rf'^(\d+-\d+-\d+ \d+:\d+:\d+)\s+(TAKE|GIVE) native-port: ({prefix}_\d{{2}}_\w+)\b')
    starts = {}
    cities = []
    other = []
    print('| 运行 | 队列行 | TAKE (+08) | GIVE | 体检 ms 前/后 | 退出/锚点 | 前台新建 G/M/C |')
    print('|---|---|---|---|---|---|---|')
    for line, entry in enumerate(read_log(args.queue).splitlines(), 1):
        m = pattern.match(entry)
        if not m:
            continue
        time, event, name = m.groups()
        if event == 'TAKE':
            starts[name] = line, time
            continue
        start_line, start_time = starts.pop(name)
        folder = args.runs / name
        console = args.runs / (name + '.console.txt')
        if not console.exists():
            console = args.runs.parents[1] / console.name
        text = read_log(console)
        checks = re.findall(r'GPU_HEALTHCHECK PASS: .*?submit_wait=([\d.]+)ms', text)
        if len(checks) != 2 or 'FAILED' in text:
            raise ValueError(f'{console}: check PRE/POST: {checks}')
        if '_pso_' in name:
            outcome = 'PSO' if 'failed=0' in text or text.count('_PSO_CHECK PASS:') == 2 else '核查'
            fresh = '-'
        else:
            native = read_log(folder / 'gta6_native.log')
            anchor = re.search(r'WORLD_ANCHOR: first 3D frame .*?Frame #(\d+)', native)
            code = re.search(r'ExitCode: (0x[\dA-Fa-f]+)', text)
            if not anchor or not code or int(code[1], 16) or re.search(r'd3d12_errors=[1-9]|WATCHDOG TRIPPED|DeviceRemoved|PANIC', native):
                raise ValueError(f'{folder}: inspect native log')
            outcome = f'{int(code[1], 16)} / #{anchor[1]}'
            counts = re.findall(r'fg_fresh_pso=\(gfx=(\d+)/\S+ mesh=(\d+)/\S+ comp=(\d+)/', native)
            fresh = '/'.join(counts[-1])
            if 'city' in name:
                cities.append(folder)
            if '_menu' in name:
                other.append(menu_returns(folder, native))
            if (folder / 'vram_ledger.tsv').exists():
                other.append(vram_summary(folder))
        print(f'| {name} | {start_line}/{line} | {start_time[5:]} | {time[11:]} | {"/".join(checks)} | {outcome} | {fresh} |')
    if starts:
        print('Pending:', ', '.join(starts))
    print('\n| 运行 | 帧 | 平均 ms / fps | 中位 | p99 | 最慢 1% floor / ceil | 最大 | >33.3 ms |')
    print('|---|---:|---:|---:|---:|---:|---:|---:|')
    pool = []
    for folder in args.reference + cities:
        frames = city_frames(folder)
        metrics(folder.name, frames)
        batch = re.search(r'_(\d+)_city([123])$', folder.name)
        if folder in cities and batch:
            if int(batch[2]) != len(pool) + 1:
                raise ValueError(f'{folder}: incomplete or out-of-order batch')
            pool.append(frames)
            if len(pool) == 3:
                metrics(f'#{int(batch[1])-2}..{batch[1]} 逐帧合并', np.concatenate(pool))
                pool.clear()
    print('', *other, sep='\n')


if __name__ == '__main__':
    main()
