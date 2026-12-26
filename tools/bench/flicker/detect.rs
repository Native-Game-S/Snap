// Same packed RGB block means from Game DVR and Present. Row index is zero-based.
use std::io::{Read, BufReader};
const W: usize = 160;
const H: usize = 90;
const N: usize = W * H;
pub type Grid = [u8; N * 4];

fn dist(a: &[u8], b: &[u8]) -> u32 {
    (u32::from(a[0].abs_diff(b[0])) + u32::from(a[1].abs_diff(b[1])) + u32::from(a[2].abs_diff(b[2]))) / 3
}

pub fn compare(a: &Grid, b: &Grid, c: &Grid) -> (u32, usize, usize, u32, usize, u32, u32, u32, usize) {
    let mut mask = [0u8; N];
    let mut motion = 0;
    let mut total = 0;
    let (mut tint, mut novel, mut center) = (0,0,0);
    for i in 0..N {
        let p = i * 4;
        let mid = &b[p..];
        let ac = dist(&a[p..], &c[p..]);
        motion += ac;
        let d = dist(&a[p..], mid).min(dist(&c[p..], mid));
        if ac > 20 || d < 22 || ac * 3 > d { continue; }
        let chroma = |p: &[u8]| p[2] as i32 - p[0] as i32;
        let hue = chroma(mid) - chroma(&a[p..]).max(chroma(&c[p..]));
        if hue >= 50 && chroma(mid) >= 28 {
            tint += 1;
            center = i;
        }
        if d < 32 { continue; }
        // Reject a moving edge if the middle color already exists one block away.
        let mut nearby = d;
        for y in (i/W).saturating_sub(1)..=(i/W+1).min(H-1) {
            for x in (i%W).saturating_sub(1)..=(i%W+1).min(W-1) {
                let k = (y*W+x)*4;
                nearby = nearby.min(dist(&a[k..], mid)).min(dist(&c[k..], mid));
            }
        }
        if nearby >= 18 {
            let mut far = nearby;
            for y in (i/W).saturating_sub(4)..=(i/W+4).min(H-1) {
                for x in (i%W).saturating_sub(4)..=(i%W+4).min(W-1) {
                    let k = (y*W+x)*4;
                    far = far.min(dist(&a[k..], mid)).min(dist(&c[k..], mid));
                }
            }
            if far >= 24 { novel += 1; }
            mask[i] = d as u8;
            total += 1;
        }
    }
    let mut best = (0,0,0,0);
    let mut todo = Vec::new();
    for i in 0..N {
        if mask[i] == 0 { continue; }
        let (mut sum, mut count, mut peak, mut at) = (0,0,0,0);
        todo.push(i);
        while let Some(j) = todo.pop() {
            let v = std::mem::take(&mut mask[j]) as u32;
            if v == 0 { continue; }
            count += 1;
            sum += v;
            if v > peak { peak = v; at = j; }
            for y in (j/W).saturating_sub(1)..=(j/W+1).min(H-1) {
                for x in (j%W).saturating_sub(1)..=(j%W+1).min(W-1) {
                    if mask[y*W+x] != 0 { todo.push(y*W+x); }
                }
            }
        }
        if sum > best.0 { best = (sum,count,at,peak); }
    }
    (best.0, best.1, best.2, best.3, total, motion / N as u32,tint,novel,center)
}

#[allow(dead_code)]
fn main() {
    let file = std::fs::File::open(std::env::args_os().nth(1).unwrap()).unwrap();
    let bytes = file.metadata().unwrap().len() as usize;
    assert_eq!(bytes % (N*4), 0);
    let mut src = BufReader::new(file);
    let mut grids = [[0; N*4]; 3];
    println!("index\tscore\tcount\tx\ty\tpeak\ttotal\tmotion\ttint\tnovel\ttx\tty");
    for k in 0..bytes / (N*4) {
        src.read_exact(&mut grids[k%3]).unwrap();
        if k < 2 { continue; }
        let (s,n,p,v,t,m,h,f,j) = compare(&grids[(k-2)%3], &grids[(k-1)%3], &grids[k%3]);
        println!("{}\t{s}\t{n}\t{}\t{}\t{v}\t{t}\t{m}\t{h}\t{f}\t{}\t{}", k-1, p%W, p/W,j%W,j/W);
    }
}
