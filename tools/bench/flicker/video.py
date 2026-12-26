"""CPU-only, preserve Game DVR presentation timestamps and variable frame rate."""
import argparse
import csv
from pathlib import Path

import av
from PIL import Image, ImageDraw


def scan(video, out):
    with av.open(str(video)) as src, (out / 'pts.tsv').open('w', newline='') as pts, \
            (out / 'blocks.rgba').open('wb') as raw:
        stream = src.streams.video[0]
        stream.thread_type = 'AUTO'
        writer = csv.writer(pts, delimiter='\t')
        writer.writerow(('frame', 'pts', 'seconds'))
        for i, f in enumerate(src.decode(stream)):
            small = f.reformat(160, 90, 'rgba', interpolation='AREA')
            raw.write(small.to_ndarray().tobytes())
            writer.writerow((i, f.pts, f'{f.time:.6f}'))
            if i % 2000 == 0:
                print(i, f.time, flush=True)
        print(i + 1, f.time)


def extract(video, out, frames):
    with (out / 'pts.tsv').open() as pts:
        times = list(csv.DictReader(pts, delimiter='\t'))
    with av.open(str(video)) as src:
        stream = src.streams.video[0]
        stream.thread_type = 'AUTO'
        for i in frames:
            wanted = {int(times[k]['pts']): k for k in range(i-1, i+2)}
            src.seek(min(wanted), stream=stream)
            tri = Image.new('RGB', (1920, 380))
            for f in src.decode(stream):
                if f.pts not in wanted:
                    if f.pts > max(wanted):
                        raise ValueError((i, wanted))
                    continue
                k = wanted.pop(f.pts)
                img = f.to_image()
                img.save(out / f'{k:05}.png', compress_level=1)
                x = (k - i + 1) * 640
                tri.paste(img.resize((640, 360)), (x, 20))
                ImageDraw.Draw(tri).text((x + 5, 2), f'#{k}    {f.time:.3f} s')
                if not wanted:
                    break
            assert not wanted, wanted
            tri.save(out / f'tri_{i:05}.png')


if __name__ == '__main__':
    p = argparse.ArgumentParser()
    p.add_argument('video', type=Path)
    p.add_argument('out', type=Path)
    p.add_argument('frames', nargs='*', type=int)
    a = p.parse_args()
    a.out.mkdir(parents=True, exist_ok=True)
    if a.frames:
        extract(a.video, a.out, a.frames)
    else:
        scan(a.video, a.out)
