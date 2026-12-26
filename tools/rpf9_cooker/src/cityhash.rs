//! Exact replica of RAGE's CityHash64 (`0x04db9200`), `HashWithSeed` (`0x04db9180`),
//! and `GraphicsProgram+0x68` / `ComputeProgram+0x18` key mixing (`0x01d65750`, `0x00b5a5d0`).
//! Shared between `tools/rpf9_cooker` and `tools/pso_prewarm`.

pub const K0: u64 = 0xc3a5_c85c_97cb_3127;
pub const K1: u64 = 0xb492_b66f_be98_f273;
pub const K2: u64 = 0x9ae1_6a3b_2f90_404f;
pub const K_MUL: u64 = 0x9ddf_ea08_eb38_2d69;
pub const K_SEED_OFF: u64 = 0x651e_95c4_d06f_bfb1;

#[inline]
fn fetch64(s: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(s[off..off + 8].try_into().unwrap())
}

#[inline]
fn fetch32(s: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(s[off..off + 4].try_into().unwrap())
}

#[inline]
fn shift_mix(val: u64) -> u64 {
    val ^ (val >> 47)
}

#[inline]
pub fn hash_len16_mul(u: u64, v: u64, mul: u64) -> u64 {
    let mut a = (u ^ v).wrapping_mul(mul);
    a ^= a >> 47;
    let mut b = (v ^ a).wrapping_mul(mul);
    b ^= b >> 47;
    b = b.wrapping_mul(mul);
    b
}

#[inline]
fn hash_len16(u: u64, v: u64) -> u64 {
    hash_len16_mul(u, v, K_MUL)
}

#[inline]
fn weak_hash_len32_with_seeds(
    w: u64,
    x: u64,
    y: u64,
    z: u64,
    mut a: u64,
    mut b: u64,
) -> (u64, u64) {
    a = a.wrapping_add(w);
    b = b.wrapping_add(a).wrapping_add(z).rotate_right(21);
    let c = a;
    a = a.wrapping_add(x).wrapping_add(y);
    b = b.wrapping_add(a.rotate_right(44));
    (a.wrapping_add(z), b.wrapping_add(c))
}

#[inline]
fn weak_hash_len32_at(s: &[u8], off: usize, a: u64, b: u64) -> (u64, u64) {
    weak_hash_len32_with_seeds(
        fetch64(s, off),
        fetch64(s, off + 8),
        fetch64(s, off + 16),
        fetch64(s, off + 24),
        a,
        b,
    )
}

fn hash_len_0_to_16(s: &[u8]) -> u64 {
    let len = s.len();
    if len >= 8 {
        let mul = K2.wrapping_add((len as u64) * 2);
        let a = fetch64(s, 0).wrapping_add(K2);
        let b = fetch64(s, len - 8);
        let c = b.rotate_right(37).wrapping_mul(mul).wrapping_add(a);
        let d = a.rotate_right(25).wrapping_add(b).wrapping_mul(mul);
        hash_len16_mul(c, d, mul)
    } else if len >= 4 {
        let mul = K2.wrapping_add((len as u64) * 2);
        let a = fetch32(s, 0) as u64;
        hash_len16_mul((len as u64).wrapping_add(a << 3), fetch32(s, len - 4) as u64, mul)
    } else if len > 0 {
        let a = s[0] as u32;
        let b = s[len >> 1] as u32;
        let c = s[len - 1] as u32;
        let y = a.wrapping_add(b << 8);
        let z = (len as u32).wrapping_add(c << 2);
        shift_mix((y as u64).wrapping_mul(K2) ^ (z as u64).wrapping_mul(K0)).wrapping_mul(K2)
    } else {
        K2
    }
}

fn hash_len_17_to_32(s: &[u8]) -> u64 {
    let len = s.len();
    let mul = K2.wrapping_add((len as u64) * 2);
    let a = fetch64(s, 0).wrapping_mul(K1);
    let b = fetch64(s, 8);
    let c = fetch64(s, len - 8).wrapping_mul(mul);
    let d = fetch64(s, len - 16).wrapping_mul(K2);
    hash_len16_mul(
        a.wrapping_add(b).rotate_right(43).wrapping_add(c.rotate_right(30)).wrapping_add(d),
        a.wrapping_add(b.wrapping_add(K2).rotate_right(18)).wrapping_add(c),
        mul,
    )
}

fn hash_len_33_to_64(s: &[u8]) -> u64 {
    let len = s.len();
    let mul = K2.wrapping_add((len as u64) * 2);
    let a = fetch64(s, 0).wrapping_mul(K2);
    let b = fetch64(s, 8);
    let c = fetch64(s, len - 24);
    let d = fetch64(s, len - 32);
    let e = fetch64(s, 16).wrapping_mul(K2);
    let f = fetch64(s, 24).wrapping_mul(9);
    let g = fetch64(s, len - 8);
    let h = fetch64(s, len - 16).wrapping_mul(mul);
    let u = a.wrapping_add(g).rotate_right(43).wrapping_add(b.rotate_right(30).wrapping_add(c).wrapping_mul(9));
    let v = ((a.wrapping_add(g)) ^ d).wrapping_add(f).wrapping_add(1);
    let w = (u.wrapping_add(v).wrapping_mul(mul)).swap_bytes().wrapping_add(h);
    let x = e.wrapping_add(f).rotate_right(42).wrapping_add(c);
    let y = ((v.wrapping_add(w).wrapping_mul(mul)).swap_bytes().wrapping_add(g)).wrapping_mul(mul);
    let z = e.wrapping_add(f).wrapping_add(c);
    let a2 = x.wrapping_add(z).wrapping_mul(mul).wrapping_add(y).swap_bytes().wrapping_add(b);
    let b2 = shift_mix(z.wrapping_add(a2).wrapping_mul(mul).wrapping_add(d).wrapping_add(h)).wrapping_mul(mul);
    b2.wrapping_add(x)
}

/// Standard Google CityHash64 (exact match to `game_scarlett_master.exe` `0x04db9200`).
pub fn cityhash64(s: &[u8]) -> u64 {
    let mut len = s.len();
    if len <= 16 {
        return hash_len_0_to_16(s);
    } else if len <= 32 {
        return hash_len_17_to_32(s);
    } else if len <= 64 {
        return hash_len_33_to_64(s);
    }

    let mut x = fetch64(s, len - 40);
    let mut y = fetch64(s, len - 16).wrapping_add(fetch64(s, len - 56));
    let mut z = hash_len16(
        fetch64(s, len - 48).wrapping_add(len as u64),
        fetch64(s, len - 24),
    );
    let mut v = weak_hash_len32_at(s, len - 64, len as u64, z);
    let mut w = weak_hash_len32_at(s, len - 32, y.wrapping_add(K1), x);
    x = x.wrapping_mul(K1).wrapping_add(fetch64(s, 0));

    let mut off = 0usize;
    len = (len - 1) & !63;
    loop {
        x = x.wrapping_add(y).wrapping_add(v.0).wrapping_add(fetch64(s, off + 8)).rotate_right(37).wrapping_mul(K1);
        y = y.wrapping_add(v.1).wrapping_add(fetch64(s, off + 48)).rotate_right(42).wrapping_mul(K1);
        x ^= w.1;
        y = y.wrapping_add(v.0).wrapping_add(fetch64(s, off + 40));
        z = z.wrapping_add(w.0).rotate_right(33).wrapping_mul(K1);
        v = weak_hash_len32_at(s, off, v.1.wrapping_mul(K1), x.wrapping_add(w.0));
        w = weak_hash_len32_at(s, off + 32, z.wrapping_add(w.1), y.wrapping_add(fetch64(s, off + 16)));
        std::mem::swap(&mut z, &mut x);
        off += 64;
        len -= 64;
        if len == 0 {
            break;
        }
    }
    hash_len16(
        hash_len16(v.0, w.0).wrapping_add(shift_mix(y).wrapping_mul(K1)).wrapping_add(z),
        hash_len16(v.1, w.1).wrapping_add(x),
    )
}

/// Exact replica of `0x04db9180`: `Hash128to64(CityHash64(data) + K_SEED_OFF, seed)`.
#[inline]
pub fn rage_hash_bytes_seed(data: &[u8], seed: u64) -> u64 {
    hash_len16_mul(cityhash64(data).wrapping_add(K_SEED_OFF), seed, K_MUL)
}

/// Exact replica of `0x0247f78b..0x0247f7d5` (`bpl == 0` embedded shader hash).
#[inline]
pub fn rage_embedded_shader_hash(payload: &[u8], meta_0x90: &[u8], extra: &[u8]) -> u64 {
    let h0 = cityhash64(payload);
    let h1 = rage_hash_bytes_seed(&meta_0x90[0..0x44], h0);
    let h2 = rage_hash_bytes_seed(&meta_0x90[0x48..0x8c], h1);
    rage_hash_bytes_seed(extra, h2)
}

/// Exact replica of `0x01d65750` (`GraphicsProgram+0x68`) over `[VS/MS, PS, GS, HS, DS]`.
#[inline]
pub fn rage_gfx_program_hash(stages: [Option<u64>; 5]) -> u64 {
    let mut h = if stages[3].is_some() && stages[4].is_some() { 0x23u64 } else { 4u64 };
    for sh in stages {
        if let Some(v) = sh {
            h = hash_len16_mul(h.wrapping_add(K_SEED_OFF), v, K_MUL);
        }
    }
    h
}

/// Exact replica of `0x00b5a5d0` (`sga::GraphicsPipelineState` 64-bit PC cache key `[rsi+0x28]`).
/// Caller supplies precomputed `prog_hash`, `vd_hash`, `blend_hash`, `ds_hash` (normalized when
/// `dsv_fmt == 0`), `rs_hash`, `rtv_dsv_9b` (`[RTV0..7, DSV]`), `sample_hash`, `topo_hash`.
#[inline]
pub fn rage_gfx_pso_key_mix(
    prog_hash: u64,
    vd_hash: u64,
    blend_hash: u64,
    ds_hash: u64,
    rs_hash: u64,
    rtv_dsv_9b: &[u8; 9],
    sample_hash: u64,
    topo_hash: u64,
) -> u64 {
    let mut a = hash_len16_mul(sample_hash.wrapping_add(K_SEED_OFF), topo_hash, K_MUL);
    let rtv_h = cityhash64(rtv_dsv_9b).wrapping_add(K_SEED_OFF);
    a = hash_len16_mul(rtv_h, a, K_MUL);
    a = hash_len16_mul(rs_hash.wrapping_add(K_SEED_OFF), a, K_MUL);
    a = hash_len16_mul(ds_hash.wrapping_add(K_SEED_OFF), a, K_MUL);
    a = hash_len16_mul(blend_hash.wrapping_add(K_SEED_OFF), a, K_MUL);
    a = hash_len16_mul(vd_hash, a, K_MUL);
    hash_len16_mul(prog_hash.wrapping_add(K_SEED_OFF), a, K_MUL)
}
