//! FIPS 180-4 SHA-256 implementation with runtime-dispatched x86 SHA-NI acceleration
//! and pure-Rust scalar fallback (zero external crate dependencies).

use std::sync::atomic::{AtomicU8, Ordering};

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Cached SHA-NI availability: 0 = uninitialized, 1 = scalar, 2 = x86 SHA-NI.
static SHA_NI_MODE: AtomicU8 = AtomicU8::new(0);

#[inline]
pub fn has_sha_ni() -> bool {
    match SHA_NI_MODE.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            let avail = std::arch::is_x86_feature_detected!("sha")
                && std::arch::is_x86_feature_detected!("sse4.1")
                && std::arch::is_x86_feature_detected!("ssse3");
            #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
            let avail = false;
            SHA_NI_MODE.store(if avail { 2 } else { 1 }, Ordering::Relaxed);
            avail
        }
    }
}

pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    #[inline]
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    #[inline]
    pub fn digest(data: &[u8]) -> [u8; 32] {
        let mut h = Self::new();
        h.update(data);
        h.finalize()
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes += data.len() as u64;
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let blk = self.buf;
            compress_blocks(&mut self.state, &blk);
            self.buf_len = 0;
            data = &data[need..];
        }
        let full_len = data.len() & !63;
        if full_len > 0 {
            compress_blocks(&mut self.state, &data[..full_len]);
            data = &data[full_len..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let blk = self.buf;
            compress_blocks(&mut self.state, &blk);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.buf;
        compress_blocks(&mut self.state, &blk);

        let mut out = [0u8; 32];
        for (i, &w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

#[inline]
fn compress_blocks(state: &mut [u32; 8], blocks: &[u8]) {
    debug_assert!(blocks.len() % 64 == 0);
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if has_sha_ni() {
        // SAFETY: `has_sha_ni()` verified `sha`, `sse4.1`, and `ssse3` CPUID flags.
        unsafe {
            compress_blocks_sha_ni(state, blocks);
        }
        return;
    }
    for chunk in blocks.chunks_exact(64) {
        let blk: &[u8; 64] = chunk.try_into().unwrap();
        compress_block_scalar(state, blk);
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "sha,sse4.1,ssse3")]
unsafe fn compress_blocks_sha_ni(state: &mut [u32; 8], blocks: &[u8]) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    unsafe {
        // Load [A, B, C, D] and [E, F, G, H]
        let s0 = _mm_loadu_si128(state.as_ptr() as *const __m128i);
        let s1 = _mm_loadu_si128(state.as_ptr().add(4) as *const __m128i);
        // Reverse lanes: [D, C, B, A] and [H, G, F, E]
        let t0 = _mm_shuffle_epi32(s0, 0x1B);
        let t1 = _mm_shuffle_epi32(s1, 0x1B);
        // state0 (abef) = [F, E, B, A], state1 (cdgh) = [H, G, D, C]
        let mut state0 = _mm_unpackhi_epi64(t1, t0);
        let mut state1 = _mm_unpacklo_epi64(t1, t0);

        let shuf_mask = _mm_set_epi64x(0x0c0d_0e0f_0809_0a0bu64 as i64, 0x0405_0607_0001_0203u64 as i64);

        let mut ptr = blocks.as_ptr();
        let end = ptr.add(blocks.len());
        while ptr < end {
            let abef_save = state0;
            let cdgh_save = state1;

            let mut msg0 = _mm_shuffle_epi8(_mm_loadu_si128(ptr as *const __m128i), shuf_mask);
            let mut msg1 = _mm_shuffle_epi8(_mm_loadu_si128(ptr.add(16) as *const __m128i), shuf_mask);
            let mut msg2 = _mm_shuffle_epi8(_mm_loadu_si128(ptr.add(32) as *const __m128i), shuf_mask);
            let mut msg3 = _mm_shuffle_epi8(_mm_loadu_si128(ptr.add(48) as *const __m128i), shuf_mask);

            macro_rules! rounds4 {
                ($msg:expr, $k_off:expr) => {{
                    let k = _mm_loadu_si128(K256.as_ptr().add($k_off) as *const __m128i);
                    let wk = _mm_add_epi32($msg, k);
                    state1 = _mm_sha256rnds2_epu32(state1, state0, wk);
                    let wk_hi = _mm_shuffle_epi32(wk, 0x0E);
                    state0 = _mm_sha256rnds2_epu32(state0, state1, wk_hi);
                }};
            }

            macro_rules! schedule_next {
                ($m0:expr, $m1:expr, $m2:expr, $m3:expr) => {{
                    let tmp = _mm_sha256msg1_epu32($m0, $m1);
                    let tmp = _mm_add_epi32(tmp, _mm_alignr_epi8($m3, $m2, 4));
                    $m0 = _mm_sha256msg2_epu32(tmp, $m3);
                }};
            }

            // Rounds 0..16
            rounds4!(msg0, 0);
            rounds4!(msg1, 4);
            rounds4!(msg2, 8);
            rounds4!(msg3, 12);

            // Rounds 16..32
            schedule_next!(msg0, msg1, msg2, msg3);
            rounds4!(msg0, 16);
            schedule_next!(msg1, msg2, msg3, msg0);
            rounds4!(msg1, 20);
            schedule_next!(msg2, msg3, msg0, msg1);
            rounds4!(msg2, 24);
            schedule_next!(msg3, msg0, msg1, msg2);
            rounds4!(msg3, 28);

            // Rounds 32..48
            schedule_next!(msg0, msg1, msg2, msg3);
            rounds4!(msg0, 32);
            schedule_next!(msg1, msg2, msg3, msg0);
            rounds4!(msg1, 36);
            schedule_next!(msg2, msg3, msg0, msg1);
            rounds4!(msg2, 40);
            schedule_next!(msg3, msg0, msg1, msg2);
            rounds4!(msg3, 44);

            // Rounds 48..64
            schedule_next!(msg0, msg1, msg2, msg3);
            rounds4!(msg0, 48);
            schedule_next!(msg1, msg2, msg3, msg0);
            rounds4!(msg1, 52);
            schedule_next!(msg2, msg3, msg0, msg1);
            rounds4!(msg2, 56);
            schedule_next!(msg3, msg0, msg1, msg2);
            rounds4!(msg3, 60);

            state0 = _mm_add_epi32(state0, abef_save);
            state1 = _mm_add_epi32(state1, cdgh_save);
            ptr = ptr.add(64);
        }

        // Unpack back to [A, B, C, D] and [E, F, G, H]
        let out0 = _mm_shuffle_epi32(_mm_unpackhi_epi64(state1, state0), 0x1B);
        let out1 = _mm_shuffle_epi32(_mm_unpacklo_epi64(state1, state0), 0x1B);
        _mm_storeu_si128(state.as_mut_ptr() as *mut __m128i, out0);
        _mm_storeu_si128(state.as_mut_ptr().add(4) as *mut __m128i, out1);
    }
}

#[inline]
fn compress_block_scalar(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K256[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

fn sha256_scalar_reference(data: &[u8]) -> [u8; 32] {
    let mut state = [
        0x6a09e667u32, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let full = data.len() & !63;
    for ch in data[..full].chunks_exact(64) {
        compress_block_scalar(&mut state, ch.try_into().unwrap());
    }
    let rem = &data[full..];
    let mut blk = [0u8; 64];
    blk[..rem.len()].copy_from_slice(rem);
    blk[rem.len()] = 0x80;
    if rem.len() + 1 > 56 {
        compress_block_scalar(&mut state, &blk);
        blk = [0u8; 64];
    }
    blk[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_block_scalar(&mut state, &blk);
    let mut out = [0u8; 32];
    for (i, &w) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
    }
    out
}

pub fn hex_encode_32(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = Vec::with_capacity(64);
    for &b in digest {
        s.push(HEX[(b >> 4) as usize]);
        s.push(HEX[(b & 0xF) as usize]);
    }
    String::from_utf8(s).unwrap()
}

pub fn verify_self_test() {
    assert_eq!(
        hex_encode_32(&Sha256::digest(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "SHA-256 empty self-test failed"
    );
    assert_eq!(
        hex_encode_32(&Sha256::digest(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        "SHA-256 FIPS 180-4 self-test failed"
    );
    let v2 = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    assert_eq!(
        hex_encode_32(&Sha256::digest(v2)),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        "SHA-256 2-block self-test failed"
    );
    // Cross-check multi-block active implementation against scalar reference
    let mut sample = [0u8; 519];
    for (i, b) in sample.iter_mut().enumerate() {
        *b = ((i * 131 + 17) & 0xFF) as u8;
    }
    assert_eq!(
        Sha256::digest(&sample),
        sha256_scalar_reference(&sample),
        "SHA-256 SHA-NI vs scalar mismatch"
    );
}
