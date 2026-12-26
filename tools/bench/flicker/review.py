"""Inspect a contiguous readback or Game DVR scan; indices refer to the raw stream."""
import argparse
from pathlib import Path
import numpy as np
from PIL import Image, ImageDraw


def triplet(out, raw, frames, k):
    tri = Image.new('RGB', (1920, 380))
    for j in range(3):
        idx = k + j - 1
        frame, t, seconds, _ = frames[idx]
        rgba = np.memmap(raw / f'f{int(frame)}.rgba', 'u1', 'r').reshape(1440, 2560, 4) if isinstance(raw, Path) else raw[idx]
        img = Image.fromarray(rgba).convert('RGB')
        img.save(out / f'f{int(frame)}.png', compress_level=1)
        tri.paste(img.resize((640, 360)), (640 * j, 20))
        ImageDraw.Draw(tri).text((640 * j + 5, 2), f'#{int(frame)}    {seconds:.4f} s   anchor {t:.4f}')
    tri.save(out / f'tri_{int(frames[k,0])}.png')


def review(path, out, indices, limit):
    blocks = np.memmap(path / 'blocks.rgba', 'u1', 'r').reshape(-1, 90, 160, 4)
    hits = np.loadtxt(path / 'hits.tsv', skiprows=1, dtype=int)
    assert len(blocks) == len(hits) + 2
    valid = np.ones(len(blocks), bool)
    if (path / 'frames.tsv').exists():
        f = np.loadtxt(path / 'frames.tsv')
        raw = np.memmap(path / 'full.rgba', 'u1', 'r').reshape(-1, 1440, 2560, 4) if (path / 'full.rgba').exists() else path
        assert len(blocks) == len(f) and np.all(np.diff(f[:,0]) == 1)
        lo, hi = (0, 70) if 'drive' in path.name else (2, 32)
        valid = (f[:,2] >= lo) & (f[:,2] < hi)
        print(path.name, len(f), 'window', valid.sum(), f[valid][[0,-1],0])
        for k in indices:
            triplet(out, raw, f, k)
    order = [k for k in hits[:,0] if valid[k]]
    order.sort(key=lambda k: hits[k-1,1], reverse=True)
    picked = []
    for k in order:
        if hits[k-1,1] < 100 or len(picked) >= limit:
            break
        if all(abs(k-j) > 3 for j in picked):
            picked.append(k)
    canvas = Image.new('RGB', (1440, 106 * max(1, (len(picked)+2)//3)))
    draw = ImageDraw.Draw(canvas)
    for i, k in enumerate(picked):
        x, y = i % 3 * 480, i // 3 * 106
        row = blocks[k-1:k+2].transpose(1,0,2,3).reshape(90,480,4)
        canvas.paste(Image.fromarray(row), (x,y))
        draw.text((x,y+90), str(hits[k-1].tolist()))
    canvas.save(out / 'contact.png')


if __name__ == '__main__':
    cli = argparse.ArgumentParser()
    cli.add_argument('path', type=Path)
    cli.add_argument('indices', nargs='*', type=int)
    cli.add_argument('--limit', type=int, default=18)
    args = cli.parse_args()
    out = Path('build/runs/r10') / args.path.name
    out.mkdir(exist_ok=True)
    review(args.path, out, args.indices, args.limit)
