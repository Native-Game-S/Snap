//! Pure Windows PC Audio Subsystems (linked directly into RAGE at build time via `tools/pe_relinker`):
//! - Native partitioned frequency-domain convolution reverb DSP (`gta6_pc_dsp_*`; `chad.dll` dropped completely)
//! - Native asynchronous Opus stream decoder via pure-Rust `opus-pure` (`gta6_pc_opus_*`;
//!   `xapu.dll` and simulated Xbox APU hardware command/result queues dropped completely)

use opus_pure::OpusDecoder;
use parking_lot::{Condvar, Mutex};
use std::alloc::Layout;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_GUARD,
    PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
use windows_sys::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, GetActiveProcessorCount, GetCurrentProcess,
    GetCurrentThread, GetProcessAffinityMask, SetThreadGroupAffinity, SetThreadPriority,
    SetWaitableTimerEx, Sleep, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_HIGHEST,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};

type HRESULT = i32;
const S_OK: HRESULT = 0;
const E_INVALIDARG: HRESULT = 0x8007_0057_u32 as i32;

// RAGE EXE RVAs (game_scarlett_master.exe v1.0.2.1)
const RVA_DSP_STREAM_COUNTER: usize = 0x09ae_a514;

const RVA_OPUS_STATE_TABLE: usize = 0x09ae_8960;
const RVA_OPUS_FREE_WORK_SLOTS: usize = 0x09ae_8c6c;
const RVA_OPUS_QUEUE_A_COUNT: usize = 0x09ae_8c74;
const RVA_OPUS_QUEUE_A_PTR: usize = 0x09ae_8c78;
const RVA_OPUS_QUEUE_B_COUNT: usize = 0x09ae_8c84;
const RVA_OPUS_QUEUE_B_PTR: usize = 0x09ae_8c88;
const RVA_OPUS_CONNECT_IN: usize = 0x09ae_9890;
const RVA_OPUS_CONNECT_OUT_MEM: usize = 0x09ae_98a8;
const RVA_OPUS_FREE_WORK_SLOT: usize = 0x04e6_4eb0;
const RVA_OPUS_SET_STATE: usize = 0x04ea_a940;
const RVA_OPUS_RELEASE_STREAM: usize = 0x04ea_a970;
const RVA_OPUS_PURGE_QUEUES: usize = 0x04ea_a9b0;
const RAGE_OPUS_STREAMS: usize = 256;
const RAGE_OPUS_WORK_SLOTS: usize = 128;

// RAGE EXE read-only audio diagnostic RVAs (used ONLY when `GTA6_DIAG_AUDIO=1`)
const RVA_AUD_TOTAL_DECODERS: usize = 0x09ae_8930;
const RVA_AUD_GRANULAR_DECODERS: usize = 0x09ae_a530;
const RVA_AUD_XMA2_FREE_FLAGS_PTR: usize = 0x09ae_9930;
const RVA_AUD_XMA2_STATES_PTR: usize = 0x09ae_9938;
const RVA_AUD_XMA2_CUR_COUNT: usize = 0x09ae_9940;
const RAGE_XMA2_SLOTS: usize = 0x15e; // 350 SHAPE XMA2 contexts

const OPT_DEINTERLEAVED: u32 = 4;
const MAX_OPUS_FRAMES: usize = 5760;

// Partitioned frequency-domain convolution constants (verified against RAGE `0x0003b770` & `0x043b2a40`
// and live GTA VI IR dumps: 1024-sample blocks, 2048-point FFT sliding-overlap partitions
// `H_p = DFT_2048([h_{p-1}, h_p])` with `h_{-1} = 0` and trailing `0xFFFF_ACE1` sentinel).
const DSP_KIND_CONVOLUTION: u32 = 1;
const DSP_OPT_STEREO_IR: u32 = 8;
const DSP_BLOCK_FRAMES: usize = 1024;
const DSP_FFT_N: usize = 2048;
const DSP_HALF_BINS: usize = 1024;
const DSP_FFT_STAGES: usize = 11;
const DSP_IR_SENTINEL_BITS: u32 = 0xFFFF_ACE1;
const DSP_IFFT_NORM: f32 = 1.0 / (DSP_FFT_N as f32);

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

// =============================================================================
// Clean-Room Precomputed 2048-Point Radix-2 Cooley-Tukey SoA FFT & Complex MAC
// (Zero `f32::mul_add` / `ucrtbase!fmaf` external calls; runtime AVX2+FMA SIMD
// with numerically equivalent plain scalar fallback.)
// =============================================================================

#[inline(always)]
fn have_avx2_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        static DETECTED: OnceLock<bool> = OnceLock::new();
        *DETECTED.get_or_init(|| {
            std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
        })
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

struct FftPlan2048 {
    swap_pairs: Vec<(u16, u16)>,
    fwd_wr: Vec<f32>,
    fwd_wi: Vec<f32>,
    inv_wr: Vec<f32>,
    inv_wi: Vec<f32>,
}

static FFT_PLAN_2048: OnceLock<FftPlan2048> = OnceLock::new();

fn fft_plan_2048() -> &'static FftPlan2048 {
    FFT_PLAN_2048.get_or_init(|| {
        let mut swap_pairs = Vec::with_capacity(DSP_FFT_N / 2);
        for i in 0..DSP_FFT_N {
            let j = ((i as u16).reverse_bits() >> (16 - DSP_FFT_STAGES)) as usize;
            if i < j {
                swap_pairs.push((i as u16, j as u16));
            }
        }
        let mut fwd_wr = Vec::with_capacity(DSP_FFT_N - 1);
        let mut fwd_wi = Vec::with_capacity(DSP_FFT_N - 1);
        let mut inv_wr = Vec::with_capacity(DSP_FFT_N - 1);
        let mut inv_wi = Vec::with_capacity(DSP_FFT_N - 1);
        for st in 0..DSP_FFT_STAGES {
            let half = 1usize << st;
            let step = (half << 1) as f64;
            for k in 0..half {
                let theta = 2.0 * std::f64::consts::PI * (k as f64) / step;
                let (s, c) = theta.sin_cos();
                fwd_wr.push(c as f32);
                fwd_wi.push((-s) as f32);
                inv_wr.push(c as f32);
                inv_wi.push(s as f32);
            }
        }
        FftPlan2048 {
            swap_pairs,
            fwd_wr,
            fwd_wi,
            inv_wr,
            inv_wi,
        }
    })
}

#[inline]
fn fft_2048_soa_stage01(re: &mut [f32; DSP_FFT_N], im: &mut [f32; DSP_FFT_N], inverse: bool) {
    // Stage 0: half = 1, w = (1, 0) (no multiplications).
    let mut base = 0usize;
    while base < DSP_FFT_N {
        let ar = re[base];
        let ai = im[base];
        let br = re[base + 1];
        let bi = im[base + 1];
        re[base] = ar + br;
        im[base] = ai + bi;
        re[base + 1] = ar - br;
        im[base + 1] = ai - bi;
        base += 2;
    }
    // Stage 1: half = 2, w[0] = (1, 0), w[1] = (0, -1) fwd / (0, +1) inv (no multiplications).
    base = 0;
    if inverse {
        while base < DSP_FFT_N {
            let a0r = re[base];
            let a0i = im[base];
            let b0r = re[base + 2];
            let b0i = im[base + 2];
            re[base] = a0r + b0r;
            im[base] = a0i + b0i;
            re[base + 2] = a0r - b0r;
            im[base + 2] = a0i - b0i;

            let a1r = re[base + 1];
            let a1i = im[base + 1];
            let tr = -im[base + 3];
            let ti = re[base + 3];
            re[base + 1] = a1r + tr;
            im[base + 1] = a1i + ti;
            re[base + 3] = a1r - tr;
            im[base + 3] = a1i - ti;
            base += 4;
        }
    } else {
        while base < DSP_FFT_N {
            let a0r = re[base];
            let a0i = im[base];
            let b0r = re[base + 2];
            let b0i = im[base + 2];
            re[base] = a0r + b0r;
            im[base] = a0i + b0i;
            re[base + 2] = a0r - b0r;
            im[base + 2] = a0i - b0i;

            let a1r = re[base + 1];
            let a1i = im[base + 1];
            let tr = im[base + 3];
            let ti = -re[base + 3];
            re[base + 1] = a1r + tr;
            im[base + 1] = a1i + ti;
            re[base + 3] = a1r - tr;
            im[base + 3] = a1i - ti;
            base += 4;
        }
    }
}

fn fft_2048_soa_scalar(re: &mut [f32; DSP_FFT_N], im: &mut [f32; DSP_FFT_N], inverse: bool) {
    let plan = fft_plan_2048();
    for &(i, j) in &plan.swap_pairs {
        re.swap(i as usize, j as usize);
        im.swap(i as usize, j as usize);
    }
    fft_2048_soa_stage01(re, im, inverse);
    let (tw_all_r, tw_all_i) = if inverse {
        (&plan.inv_wr[..], &plan.inv_wi[..])
    } else {
        (&plan.fwd_wr[..], &plan.fwd_wi[..])
    };
    for st in 2..DSP_FFT_STAGES {
        let half = 1usize << st;
        let span = half << 1;
        let tw_r = &tw_all_r[(half - 1)..(half - 1 + half)];
        let tw_i = &tw_all_i[(half - 1)..(half - 1 + half)];
        for base in (0..DSP_FFT_N).step_by(span) {
            for k in 0..half {
                let ar = re[base + k];
                let ai = im[base + k];
                let br = re[base + k + half];
                let bi = im[base + k + half];
                let wr = tw_r[k];
                let wi = tw_i[k];
                let tr = br * wr - bi * wi;
                let ti = br * wi + bi * wr;
                re[base + k] = ar + tr;
                im[base + k] = ai + ti;
                re[base + k + half] = ar - tr;
                im[base + k + half] = ai - ti;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn fft_2048_soa_avx2_fma(
    re: &mut [f32; DSP_FFT_N],
    im: &mut [f32; DSP_FFT_N],
    inverse: bool,
) {
    use std::arch::x86_64::*;

    let plan = fft_plan_2048();
    for &(i, j) in &plan.swap_pairs {
        re.swap(i as usize, j as usize);
        im.swap(i as usize, j as usize);
    }
    fft_2048_soa_stage01(re, im, inverse);

    let (tw_all_r, tw_all_i) = if inverse {
        (&plan.inv_wr[..], &plan.inv_wi[..])
    } else {
        (&plan.fwd_wr[..], &plan.fwd_wi[..])
    };

    // Stage 2: half = 4, span = 8 (4-wide SSE/FMA with twiddles pinned in XMM regs).
    unsafe {
        let wr4 = _mm_loadu_ps(tw_all_r.as_ptr().add(3));
        let wi4 = _mm_loadu_ps(tw_all_i.as_ptr().add(3));
        let r_ptr = re.as_mut_ptr();
        let i_ptr = im.as_mut_ptr();
        let mut base = 0usize;
        while base < DSP_FFT_N {
            let ar = _mm_loadu_ps(r_ptr.add(base));
            let ai = _mm_loadu_ps(i_ptr.add(base));
            let br = _mm_loadu_ps(r_ptr.add(base + 4));
            let bi = _mm_loadu_ps(i_ptr.add(base + 4));
            let tr = _mm_fnmadd_ps(bi, wi4, _mm_mul_ps(br, wr4));
            let ti = _mm_fmadd_ps(br, wi4, _mm_mul_ps(bi, wr4));
            _mm_storeu_ps(r_ptr.add(base), _mm_add_ps(ar, tr));
            _mm_storeu_ps(i_ptr.add(base), _mm_add_ps(ai, ti));
            _mm_storeu_ps(r_ptr.add(base + 4), _mm_sub_ps(ar, tr));
            _mm_storeu_ps(i_ptr.add(base + 4), _mm_sub_ps(ai, ti));
            base += 8;
        }
    }

    // Stages 3..11: half = 8..1024 (all exact multiples of 8 -> 8-wide AVX2+FMA).
    unsafe {
        let r_ptr = re.as_mut_ptr();
        let i_ptr = im.as_mut_ptr();
        for st in 3..DSP_FFT_STAGES {
            let half = 1usize << st;
            let span = half << 1;
            let tw_r = tw_all_r.as_ptr().add(half - 1);
            let tw_i = tw_all_i.as_ptr().add(half - 1);
            let mut base = 0usize;
            while base < DSP_FFT_N {
                let mut k = 0usize;
                while k < half {
                    let ar = _mm256_loadu_ps(r_ptr.add(base + k));
                    let ai = _mm256_loadu_ps(i_ptr.add(base + k));
                    let br = _mm256_loadu_ps(r_ptr.add(base + k + half));
                    let bi = _mm256_loadu_ps(i_ptr.add(base + k + half));
                    let wr = _mm256_loadu_ps(tw_r.add(k));
                    let wi = _mm256_loadu_ps(tw_i.add(k));
                    let tr = _mm256_fnmadd_ps(bi, wi, _mm256_mul_ps(br, wr));
                    let ti = _mm256_fmadd_ps(br, wi, _mm256_mul_ps(bi, wr));
                    _mm256_storeu_ps(r_ptr.add(base + k), _mm256_add_ps(ar, tr));
                    _mm256_storeu_ps(i_ptr.add(base + k), _mm256_add_ps(ai, ti));
                    _mm256_storeu_ps(r_ptr.add(base + k + half), _mm256_sub_ps(ar, tr));
                    _mm256_storeu_ps(i_ptr.add(base + k + half), _mm256_sub_ps(ai, ti));
                    k += 8;
                }
                base += span;
            }
        }
    }
}

#[inline]
fn fft_2048_soa(re: &mut [f32; DSP_FFT_N], im: &mut [f32; DSP_FFT_N], inverse: bool) {
    #[cfg(target_arch = "x86_64")]
    if have_avx2_fma() {
        unsafe { fft_2048_soa_avx2_fma(re, im, inverse) };
        return;
    }
    fft_2048_soa_scalar(re, im, inverse);
}

#[inline]
fn cmac_accum_scalar(
    acc_r: &mut [f32],
    acc_i: &mut [f32],
    xr: &[f32],
    xi: &[f32],
    hr: &[f32],
    hi: &[f32],
) {
    for b in 0..DSP_HALF_BINS {
        let a = xr[b];
        let c = xi[b];
        let d = hr[b];
        let e = hi[b];
        acc_r[b] += a * d - c * e;
        acc_i[b] += a * e + c * d;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn cmac_accum_avx2_fma(
    acc_r: &mut [f32],
    acc_i: &mut [f32],
    xr: &[f32],
    xi: &[f32],
    hr: &[f32],
    hi: &[f32],
) {
    use std::arch::x86_64::*;

    unsafe {
        let ar_p = acc_r.as_mut_ptr();
        let ai_p = acc_i.as_mut_ptr();
        let xr_p = xr.as_ptr();
        let xi_p = xi.as_ptr();
        let hr_p = hr.as_ptr();
        let hi_p = hi.as_ptr();
        let mut b = 0usize;
        while b < DSP_HALF_BINS {
            let mut ar0 = _mm256_loadu_ps(ar_p.add(b));
            let mut ai0 = _mm256_loadu_ps(ai_p.add(b));
            let xr0 = _mm256_loadu_ps(xr_p.add(b));
            let xi0 = _mm256_loadu_ps(xi_p.add(b));
            let hr0 = _mm256_loadu_ps(hr_p.add(b));
            let hi0 = _mm256_loadu_ps(hi_p.add(b));
            ar0 = _mm256_fmadd_ps(xr0, hr0, ar0);
            ar0 = _mm256_fnmadd_ps(xi0, hi0, ar0);
            ai0 = _mm256_fmadd_ps(xr0, hi0, ai0);
            ai0 = _mm256_fmadd_ps(xi0, hr0, ai0);
            _mm256_storeu_ps(ar_p.add(b), ar0);
            _mm256_storeu_ps(ai_p.add(b), ai0);

            let b1 = b + 8;
            let mut ar1 = _mm256_loadu_ps(ar_p.add(b1));
            let mut ai1 = _mm256_loadu_ps(ai_p.add(b1));
            let xr1 = _mm256_loadu_ps(xr_p.add(b1));
            let xi1 = _mm256_loadu_ps(xi_p.add(b1));
            let hr1 = _mm256_loadu_ps(hr_p.add(b1));
            let hi1 = _mm256_loadu_ps(hi_p.add(b1));
            ar1 = _mm256_fmadd_ps(xr1, hr1, ar1);
            ar1 = _mm256_fnmadd_ps(xi1, hi1, ar1);
            ai1 = _mm256_fmadd_ps(xr1, hi1, ai1);
            ai1 = _mm256_fmadd_ps(xi1, hr1, ai1);
            _mm256_storeu_ps(ar_p.add(b1), ar1);
            _mm256_storeu_ps(ai_p.add(b1), ai1);

            b += 16;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn cmac_accum2_avx2_fma(
    acc_r: &mut [f32],
    acc_i: &mut [f32],
    xr0: &[f32],
    xi0: &[f32],
    hr0: &[f32],
    hi0: &[f32],
    xr1: &[f32],
    xi1: &[f32],
    hr1: &[f32],
    hi1: &[f32],
) {
    use std::arch::x86_64::*;

    unsafe {
        let ar_p = acc_r.as_mut_ptr();
        let ai_p = acc_i.as_mut_ptr();
        let xr0_p = xr0.as_ptr();
        let xi0_p = xi0.as_ptr();
        let hr0_p = hr0.as_ptr();
        let hi0_p = hi0.as_ptr();
        let xr1_p = xr1.as_ptr();
        let xi1_p = xi1.as_ptr();
        let hr1_p = hr1.as_ptr();
        let hi1_p = hi1.as_ptr();
        let mut b = 0usize;
        while b < DSP_HALF_BINS {
            let mut ar = _mm256_loadu_ps(ar_p.add(b));
            let mut ai = _mm256_loadu_ps(ai_p.add(b));

            let x0r = _mm256_loadu_ps(xr0_p.add(b));
            let x0i = _mm256_loadu_ps(xi0_p.add(b));
            let h0r = _mm256_loadu_ps(hr0_p.add(b));
            let h0i = _mm256_loadu_ps(hi0_p.add(b));
            ar = _mm256_fmadd_ps(x0r, h0r, ar);
            ar = _mm256_fnmadd_ps(x0i, h0i, ar);
            ai = _mm256_fmadd_ps(x0r, h0i, ai);
            ai = _mm256_fmadd_ps(x0i, h0r, ai);

            let x1r = _mm256_loadu_ps(xr1_p.add(b));
            let x1i = _mm256_loadu_ps(xi1_p.add(b));
            let h1r = _mm256_loadu_ps(hr1_p.add(b));
            let h1i = _mm256_loadu_ps(hi1_p.add(b));
            ar = _mm256_fmadd_ps(x1r, h1r, ar);
            ar = _mm256_fnmadd_ps(x1i, h1i, ar);
            ai = _mm256_fmadd_ps(x1r, h1i, ai);
            ai = _mm256_fmadd_ps(x1i, h1r, ai);

            _mm256_storeu_ps(ar_p.add(b), ar);
            _mm256_storeu_ps(ai_p.add(b), ai);
            b += 8;
        }
    }
}

/// Per-channel partitioned frequency-domain convolver (SoA layout).
///
/// RAGE/Xbox pre-FFT'd convolution IR partitions store 50%-overlapped sliding pairs:
/// `H_p = DFT_2048([h_{p-1}[0..1024], h_p[0..1024]])` with `h_{-1} = 0` and a trailing overlap
/// partition `H_M = DFT_2048([h_{M-1}, 0])` (verified on live GTA VI phone & reverb IR dumps to
/// `< 2.4e-6` f32 precision). Feeding zero-padded input `X_t = DFT_2048([x_t[0..1024], 0..0])`,
/// accumulating `sum_p X_{t-p} * H_p`, and reading the second half `[1024..2048]` of the 2048-pt
/// inverse FFT yields exact alias-free linear convolution across all partition boundaries with
/// zero double-counting and exact `1/2048` unity normalization.
struct PartConvChannel {
    ir_r: Vec<f32>,
    ir_i: Vec<f32>,
    num_parts: usize,
    spec_r: Vec<f32>,
    spec_i: Vec<f32>,
    ring_pos: usize,
    scratch_r: Box<[f32; DSP_FFT_N]>,
    scratch_i: Box<[f32; DSP_FFT_N]>,
}

impl PartConvChannel {
    fn from_ir_slice(raw_ir: &[f32]) -> Option<Self> {
        let mut num_parts = raw_ir.len() / DSP_FFT_N;
        if num_parts == 0 {
            return None;
        }
        if raw_ir[(num_parts - 1) * DSP_FFT_N].to_bits() == DSP_IR_SENTINEL_BITS {
            num_parts -= 1;
        }
        // Trim trailing all-zero partitions (e.g. phone earpiece IRs have 2 active partitions out
        // of 19 padded slots), preserving bit-exact output while skipping zero-multiply work.
        while num_parts > 0 {
            let chunk = &raw_ir[(num_parts - 1) * DSP_FFT_N..num_parts * DSP_FFT_N];
            if chunk.iter().any(|&v| v.is_finite() && v != 0.0) {
                break;
            }
            num_parts -= 1;
        }
        if num_parts == 0 {
            return None;
        }
        let total = num_parts * DSP_HALF_BINS;
        let mut ir_r = Vec::with_capacity(total);
        let mut ir_i = Vec::with_capacity(total);
        for p in 0..num_parts {
            let chunk = &raw_ir[p * DSP_FFT_N..(p + 1) * DSP_FFT_N];
            for b in 0..DSP_HALF_BINS {
                let re = chunk[2 * b];
                let im = chunk[2 * b + 1];
                ir_r.push(if re.is_finite() { re } else { 0.0 });
                ir_i.push(if im.is_finite() { im } else { 0.0 });
            }
        }
        Some(Self {
            ir_r,
            ir_i,
            num_parts,
            spec_r: vec![0.0; total],
            spec_i: vec![0.0; total],
            ring_pos: 0,
            scratch_r: Box::new([0.0; DSP_FFT_N]),
            scratch_i: Box::new([0.0; DSP_FFT_N]),
        })
    }

    fn process_block_impl(&mut self, input: &[f32], output: &mut [f32], gains: [f32; 2], use_avx2: bool) {
        for i in 0..DSP_BLOCK_FRAMES {
            let s = input[i];
            self.scratch_r[i] = if s.is_finite() { s } else { 0.0 };
        }
        self.scratch_r[DSP_BLOCK_FRAMES..].fill(0.0);
        self.scratch_i.fill(0.0);

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            unsafe { fft_2048_soa_avx2_fma(&mut self.scratch_r, &mut self.scratch_i, false) };
        } else {
            fft_2048_soa_scalar(&mut self.scratch_r, &mut self.scratch_i, false);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = use_avx2;
            fft_2048_soa_scalar(&mut self.scratch_r, &mut self.scratch_i, false);
        }

        let dst_off = self.ring_pos * DSP_HALF_BINS;
        self.spec_r[dst_off..dst_off + DSP_HALF_BINS]
            .copy_from_slice(&self.scratch_r[..DSP_HALF_BINS]);
        self.spec_i[dst_off..dst_off + DSP_HALF_BINS]
            .copy_from_slice(&self.scratch_i[..DSP_HALF_BINS]);

        self.scratch_r[..DSP_HALF_BINS].fill(0.0);
        self.scratch_i[..DSP_HALF_BINS].fill(0.0);

        let n = self.num_parts;
        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            let mut p = 0usize;
            while p + 1 < n {
                let idx0 = (self.ring_pos + n - p) % n;
                let idx1 = (self.ring_pos + n - (p + 1)) % n;
                let x0 = idx0 * DSP_HALF_BINS;
                let x1 = idx1 * DSP_HALF_BINS;
                let h0 = p * DSP_HALF_BINS;
                let h1 = (p + 1) * DSP_HALF_BINS;
                unsafe {
                    cmac_accum2_avx2_fma(
                        &mut self.scratch_r[..DSP_HALF_BINS],
                        &mut self.scratch_i[..DSP_HALF_BINS],
                        &self.spec_r[x0..x0 + DSP_HALF_BINS],
                        &self.spec_i[x0..x0 + DSP_HALF_BINS],
                        &self.ir_r[h0..h0 + DSP_HALF_BINS],
                        &self.ir_i[h0..h0 + DSP_HALF_BINS],
                        &self.spec_r[x1..x1 + DSP_HALF_BINS],
                        &self.spec_i[x1..x1 + DSP_HALF_BINS],
                        &self.ir_r[h1..h1 + DSP_HALF_BINS],
                        &self.ir_i[h1..h1 + DSP_HALF_BINS],
                    );
                }
                p += 2;
            }
            if p < n {
                let idx = (self.ring_pos + n - p) % n;
                let xo = idx * DSP_HALF_BINS;
                let ho = p * DSP_HALF_BINS;
                unsafe {
                    cmac_accum_avx2_fma(
                        &mut self.scratch_r[..DSP_HALF_BINS],
                        &mut self.scratch_i[..DSP_HALF_BINS],
                        &self.spec_r[xo..xo + DSP_HALF_BINS],
                        &self.spec_i[xo..xo + DSP_HALF_BINS],
                        &self.ir_r[ho..ho + DSP_HALF_BINS],
                        &self.ir_i[ho..ho + DSP_HALF_BINS],
                    );
                }
            }
        } else {
            for p in 0..n {
                let idx = (self.ring_pos + n - p) % n;
                let xo = idx * DSP_HALF_BINS;
                let ho = p * DSP_HALF_BINS;
                cmac_accum_scalar(
                    &mut self.scratch_r[..DSP_HALF_BINS],
                    &mut self.scratch_i[..DSP_HALF_BINS],
                    &self.spec_r[xo..xo + DSP_HALF_BINS],
                    &self.spec_i[xo..xo + DSP_HALF_BINS],
                    &self.ir_r[ho..ho + DSP_HALF_BINS],
                    &self.ir_i[ho..ho + DSP_HALF_BINS],
                );
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            for p in 0..n {
                let idx = (self.ring_pos + n - p) % n;
                let xo = idx * DSP_HALF_BINS;
                let ho = p * DSP_HALF_BINS;
                cmac_accum_scalar(
                    &mut self.scratch_r[..DSP_HALF_BINS],
                    &mut self.scratch_i[..DSP_HALF_BINS],
                    &self.spec_r[xo..xo + DSP_HALF_BINS],
                    &self.spec_i[xo..xo + DSP_HALF_BINS],
                    &self.ir_r[ho..ho + DSP_HALF_BINS],
                    &self.ir_i[ho..ho + DSP_HALF_BINS],
                );
            }
        }
        self.ring_pos = (self.ring_pos + 1) % n;

        // Reconstruct Hermitian symmetric spectrum for real-valued inverse FFT.
        self.scratch_r[DSP_HALF_BINS] = 0.0;
        self.scratch_i[DSP_HALF_BINS] = 0.0;
        for b in 1..DSP_HALF_BINS {
            self.scratch_r[DSP_FFT_N - b] = self.scratch_r[b];
            self.scratch_i[DSP_FFT_N - b] = -self.scratch_i[b];
        }

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            unsafe { fft_2048_soa_avx2_fma(&mut self.scratch_r, &mut self.scratch_i, true) };
        } else {
            fft_2048_soa_scalar(&mut self.scratch_r, &mut self.scratch_i, true);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            fft_2048_soa_scalar(&mut self.scratch_r, &mut self.scratch_i, true);
        }

        let g0 = if gains[0].is_finite() { gains[0] } else { 0.0 };
        let g1 = if gains[1].is_finite() { gains[1] } else { g0 };
        let s0 = g0 * DSP_IFFT_NORM;
        let ds = (g1 - g0) * (DSP_IFFT_NORM / (DSP_BLOCK_FRAMES as f32));
        for i in 0..DSP_BLOCK_FRAMES {
            output[i] = self.scratch_r[DSP_BLOCK_FRAMES + i] * (s0 + ds * (i as f32));
        }
    }

    #[inline]
    fn process_block(&mut self, input: &[f32], output: &mut [f32], gains: [f32; 2]) {
        self.process_block_impl(input, output, gains, have_avx2_fma());
    }
}

// =============================================================================
// Default-OFF Audio Diagnostic (`GTA6_DIAG_AUDIO=1`)
// Zero allocations, zero locks, zero overhead when OFF (single OnceLock load).
// =============================================================================

struct DiagRtAtomics {
    mix_ticks: AtomicU64,
    mix_skips: AtomicU64,
    mix_work_us_sum: AtomicU64,
    mix_work_us_max: AtomicU64,
    mix_per_us_sum: AtomicU64,
    mix_per_us_max: AtomicU64,
    mix_clamps: AtomicU64,
    mix_hr_timer: AtomicBool,
    spatial_fills: AtomicU64,
    spatial_skips: AtomicU64,
    spatial_margin_min_b: AtomicU64,
    spatial_margin_sum_b: AtomicU64,
    spatial_p2_fills: AtomicU64,
    spatial_p2_skips: AtomicU64,
    spatial_p2_margin_min_b: AtomicU64,
    spatial_p2_margin_sum_b: AtomicU64,
    dsp_q_max: AtomicU64,
    opus_q_max: AtomicU64,
    opus_retire_async: AtomicU64,
    opus_open_reclaimed_slot: AtomicU64,
    opus_drop_no_inst: AtomicU64,
}

static DIAG_RT: DiagRtAtomics = DiagRtAtomics {
    mix_ticks: AtomicU64::new(0),
    mix_skips: AtomicU64::new(0),
    mix_work_us_sum: AtomicU64::new(0),
    mix_work_us_max: AtomicU64::new(0),
    mix_per_us_sum: AtomicU64::new(0),
    mix_per_us_max: AtomicU64::new(0),
    mix_clamps: AtomicU64::new(0),
    mix_hr_timer: AtomicBool::new(false),
    spatial_fills: AtomicU64::new(0),
    spatial_skips: AtomicU64::new(0),
    spatial_margin_min_b: AtomicU64::new(u64::MAX),
    spatial_margin_sum_b: AtomicU64::new(0),
    spatial_p2_fills: AtomicU64::new(0),
    spatial_p2_skips: AtomicU64::new(0),
    spatial_p2_margin_min_b: AtomicU64::new(u64::MAX),
    spatial_p2_margin_sum_b: AtomicU64::new(0),
    dsp_q_max: AtomicU64::new(0),
    opus_q_max: AtomicU64::new(0),
    opus_retire_async: AtomicU64::new(0),
    opus_open_reclaimed_slot: AtomicU64::new(0),
    opus_drop_no_inst: AtomicU64::new(0),
};

static DIAG_OPUS_STREAM_DECS: [AtomicU64; RAGE_OPUS_STREAMS] =
    [const { AtomicU64::new(0) }; RAGE_OPUS_STREAMS];

static DIAG_LOGGER_STARTED: OnceLock<()> = OnceLock::new();

#[inline]
fn diag_audio_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| std::env::var("GTA6_DIAG_AUDIO").is_ok_and(|v| v.trim() == "1"));
    if on {
        DIAG_LOGGER_STARTED.get_or_init(|| {
            let _ = std::thread::Builder::new()
                .name("gta6_pc_audio_diag".to_string())
                .stack_size(128 * 1024)
                .spawn(|| {
                    unsafe {
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    let _ = diag_audio_state();
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        diag_audio_emit_heartbeat();
                    }
                });
        });
    }
    on
}

struct DiagAudioState {
    last_log: Instant,
    dsp_act_logged: u32,
    dsp_k1_sub: u64,
    dsp_k2_sub: u64,
    dsp_k1_act: i64,
    dsp_k2_act: i64,
    dsp_ch1_sub: u64,
    dsp_ch2_sub: u64,
    dsp_last_gains: [f32; 2],
    dsp_in_e: f64,
    dsp_in_de: f64,
    dsp_in_n: u64,
    dsp_out_e: f64,
    dsp_out_de: f64,
    dsp_out_n: u64,
    dsp_async_jobs: u64,
    dsp_work_us_sum: u64,
    dsp_work_us_max: u64,
    dsp_lat_us_sum: u64,
    dsp_lat_us_max: u64,
    dsp_late_20ms: u64,
    opus_act: i64,
    opus_open: u64,
    opus_close: u64,
    opus_reset: u64,
    opus_dec: u64,
    opus_err: u64,
    opus_ch1: u64,
    opus_ch2: u64,
    opus_first_gt0: u64,
    opus_f_min: u32,
    opus_f_max: u32,
    opus_out_e: f64,
    opus_out_de: f64,
    opus_out_n: u64,
    opus_async_jobs: u64,
    opus_work_us_sum: u64,
    opus_work_us_max: u64,
    opus_lat_us_sum: u64,
    opus_lat_us_max: u64,
    opus_late_5ms: u64,
    opus_prev_work_slot: [i32; RAGE_OPUS_STREAMS],
    opus_prev_dec_seq: [u64; RAGE_OPUS_STREAMS],
    opus_prev_qa_head: i32,
    opus_prev_qb_head: i32,
}

static DIAG_AUDIO_STATE: OnceLock<Mutex<DiagAudioState>> = OnceLock::new();

fn diag_audio_state() -> &'static Mutex<DiagAudioState> {
    DIAG_AUDIO_STATE.get_or_init(|| {
        Mutex::new(DiagAudioState {
            last_log: Instant::now(),
            dsp_act_logged: 0,
            dsp_k1_sub: 0,
            dsp_k2_sub: 0,
            dsp_k1_act: 0,
            dsp_k2_act: 0,
            dsp_ch1_sub: 0,
            dsp_ch2_sub: 0,
            dsp_last_gains: [0.0, 0.0],
            dsp_in_e: 0.0,
            dsp_in_de: 0.0,
            dsp_in_n: 0,
            dsp_out_e: 0.0,
            dsp_out_de: 0.0,
            dsp_out_n: 0,
            dsp_async_jobs: 0,
            dsp_work_us_sum: 0,
            dsp_work_us_max: 0,
            dsp_lat_us_sum: 0,
            dsp_lat_us_max: 0,
            dsp_late_20ms: 0,
            opus_act: 0,
            opus_open: 0,
            opus_close: 0,
            opus_reset: 0,
            opus_dec: 0,
            opus_err: 0,
            opus_ch1: 0,
            opus_ch2: 0,
            opus_first_gt0: 0,
            opus_f_min: u32::MAX,
            opus_f_max: 0,
            opus_out_e: 0.0,
            opus_out_de: 0.0,
            opus_out_n: 0,
            opus_async_jobs: 0,
            opus_work_us_sum: 0,
            opus_work_us_max: 0,
            opus_lat_us_sum: 0,
            opus_lat_us_max: 0,
            opus_late_5ms: 0,
            opus_prev_work_slot: [-1; RAGE_OPUS_STREAMS],
            opus_prev_dec_seq: [0; RAGE_OPUS_STREAMS],
            opus_prev_qa_head: -1,
            opus_prev_qb_head: -1,
        })
    })
}

fn diag_ptr_readable(addr: usize, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if ok == 0 || mbi.State != MEM_COMMIT {
        return false;
    }
    if (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
        return false;
    }
    let prot = mbi.Protect & 0xFF;
    let readable = matches!(
        prot,
        PAGE_READONLY | PAGE_READWRITE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE
    );
    if !readable {
        return false;
    }
    let region_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
    addr.saturating_add(len) <= region_end
}

fn diag_read_rage_bss_counts() -> (u32, u32, u32, u32, u32) {
    let base = exe_base();
    if base == 0 {
        return (0, 0, 0, 0, 0);
    }
    let tot_dec = if diag_ptr_readable(base + RVA_AUD_TOTAL_DECODERS, 4) {
        unsafe { *((base + RVA_AUD_TOTAL_DECODERS) as *const u32) }
    } else {
        0
    };
    let gran_dec = if diag_ptr_readable(base + RVA_AUD_GRANULAR_DECODERS, 4) {
        unsafe { *((base + RVA_AUD_GRANULAR_DECODERS) as *const u32) }
    } else {
        0
    };
    let xma_cur = if diag_ptr_readable(base + RVA_AUD_XMA2_CUR_COUNT, 4) {
        unsafe { *((base + RVA_AUD_XMA2_CUR_COUNT) as *const u32) }
    } else {
        0
    };
    let mut xma_in_use = 0u32;
    if diag_ptr_readable(base + RVA_AUD_XMA2_FREE_FLAGS_PTR, 8) {
        let p = unsafe { *((base + RVA_AUD_XMA2_FREE_FLAGS_PTR) as *const usize) };
        if diag_ptr_readable(p, RAGE_XMA2_SLOTS) {
            let flags = unsafe { std::slice::from_raw_parts(p as *const u8, RAGE_XMA2_SLOTS) };
            xma_in_use = flags.iter().filter(|&&b| b == 0).count() as u32;
        }
    }
    let mut xma_enabled = 0u32;
    if diag_ptr_readable(base + RVA_AUD_XMA2_STATES_PTR, 8) {
        let p = unsafe { *((base + RVA_AUD_XMA2_STATES_PTR) as *const usize) };
        if diag_ptr_readable(p, RAGE_XMA2_SLOTS * 32) {
            for i in 0..RAGE_XMA2_SLOTS {
                let st = unsafe { *((p + i * 32 + 0x10) as *const u32) };
                if st == 2 {
                    xma_enabled += 1;
                }
            }
        }
    }
    (tot_dec, gran_dec, xma_in_use, xma_enabled, xma_cur)
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct OpusBssHealth {
    /// True remaining slots in RAGE's 128-entry LIFO work-slot stack (`128 - busy_slots`).
    free_work_slots: u32,
    /// Raw RAGE counter `*(u32*)(base + 0x09ae8c6c)` (initialized to `0x100 = 256` at `0x05a87a4d`,
    /// decremented in `AllocWorkSlot 0x04f20aa6`, incremented in `FreeWorkSlot 0x04e64ef4`).
    bss_free_cnt: u32,
    qa_len: u32,
    qb_len: u32,
    qa_head: i32,
    qb_head: i32,
    qa_head_stuck: bool,
    qb_head_stuck: bool,
    busy_slots: u32,
    orphan_slots: u32,
    stuck_slots: u32,
}

fn diag_eval_opus_bss_health(
    bss_free_cnt: u32,
    qa_len: u32,
    qb_len: u32,
    qa_head: i32,
    qb_head: i32,
    states: &[u32; RAGE_OPUS_STREAMS],
    work_slots: &[i32; RAGE_OPUS_STREAMS],
    dec_seqs: &[u64; RAGE_OPUS_STREAMS],
    prev_work_slot: &mut [i32; RAGE_OPUS_STREAMS],
    prev_dec_seq: &mut [u64; RAGE_OPUS_STREAMS],
    prev_qa_head: &mut i32,
    prev_qb_head: &mut i32,
) -> OpusBssHealth {
    let mut busy_slots = 0u32;
    let mut orphan_slots = 0u32;
    let mut stuck_slots = 0u32;
    for i in 0..RAGE_OPUS_STREAMS {
        let ws = work_slots[i];
        let st = states[i];
        let seq = dec_seqs[i];
        if ws >= 0 {
            busy_slots += 1;
            if st != 4 && st != 5 {
                orphan_slots += 1;
            }
            if prev_work_slot[i] == ws && prev_dec_seq[i] == seq {
                stuck_slots += 1;
            }
        }
        prev_work_slot[i] = ws;
        prev_dec_seq[i] = seq;
    }
    let qa_head_stuck = qa_len > 0 && qa_head >= 0 && *prev_qa_head == qa_head;
    let qb_head_stuck = qb_len > 0 && qb_head >= 0 && *prev_qb_head == qb_head;
    *prev_qa_head = if qa_len > 0 { qa_head } else { -1 };
    *prev_qb_head = if qb_len > 0 { qb_head } else { -1 };
    let free_work_slots = (RAGE_OPUS_WORK_SLOTS as u32).saturating_sub(busy_slots);
    OpusBssHealth {
        free_work_slots,
        bss_free_cnt,
        qa_len,
        qb_len,
        qa_head,
        qb_head,
        qa_head_stuck,
        qb_head_stuck,
        busy_slots,
        orphan_slots,
        stuck_slots,
    }
}

fn diag_read_opus_bss_health(
    prev_work_slot: &mut [i32; RAGE_OPUS_STREAMS],
    prev_dec_seq: &mut [u64; RAGE_OPUS_STREAMS],
    prev_qa_head: &mut i32,
    prev_qb_head: &mut i32,
) -> OpusBssHealth {
    let base = exe_base();
    if base == 0 {
        return OpusBssHealth::default();
    }
    let free_work_slots = if diag_ptr_readable(base + RVA_OPUS_FREE_WORK_SLOTS, 4) {
        unsafe { *((base + RVA_OPUS_FREE_WORK_SLOTS) as *const u32) }
    } else {
        0
    };
    let qa_len = if diag_ptr_readable(base + RVA_OPUS_QUEUE_A_COUNT, 4) {
        unsafe { *((base + RVA_OPUS_QUEUE_A_COUNT) as *const u32) }
    } else {
        0
    };
    let qb_len = if diag_ptr_readable(base + RVA_OPUS_QUEUE_B_COUNT, 4) {
        unsafe { *((base + RVA_OPUS_QUEUE_B_COUNT) as *const u32) }
    } else {
        0
    };
    let mut qa_head = -1i32;
    if qa_len > 0 && diag_ptr_readable(base + RVA_OPUS_QUEUE_A_PTR, 8) {
        let ptr = unsafe { *((base + RVA_OPUS_QUEUE_A_PTR) as *const usize) };
        if diag_ptr_readable(ptr + 0x14, 4) {
            qa_head = unsafe { *((ptr + 0x14) as *const i32) };
        }
    }
    let mut qb_head = -1i32;
    if qb_len > 0 && diag_ptr_readable(base + RVA_OPUS_QUEUE_B_PTR, 8) {
        let ptr = unsafe { *((base + RVA_OPUS_QUEUE_B_PTR) as *const usize) };
        if diag_ptr_readable(ptr + 0x14, 4) {
            qb_head = unsafe { *((ptr + 0x14) as *const i32) };
        }
    }
    let mut states = [0u32; RAGE_OPUS_STREAMS];
    let mut work_slots = [-1i32; RAGE_OPUS_STREAMS];
    let mut dec_seqs = [0u64; RAGE_OPUS_STREAMS];
    let table_addr = base + RVA_OPUS_STATE_TABLE + 0x330;
    if diag_ptr_readable(table_addr, RAGE_OPUS_STREAMS * 12) {
        for i in 0..RAGE_OPUS_STREAMS {
            let entry = table_addr + i * 12;
            states[i] = unsafe { *(entry as *const u32) };
            work_slots[i] = unsafe { *((entry + 8) as *const i32) };
            dec_seqs[i] = DIAG_OPUS_STREAM_DECS[i].load(Ordering::Relaxed);
        }
    }
    diag_eval_opus_bss_health(
        free_work_slots,
        qa_len,
        qb_len,
        qa_head,
        qb_head,
        &states,
        &work_slots,
        &dec_seqs,
        prev_work_slot,
        prev_dec_seq,
        prev_qa_head,
        prev_qb_head,
    )
}

#[inline]
fn diag_accum_signal(samples: &[f32], energy: &mut f64, diff_energy: &mut f64, count: &mut u64) {
    let mut prev = 0.0f64;
    for (i, &s) in samples.iter().enumerate() {
        let v = if s.is_finite() { s as f64 } else { 0.0 };
        *energy += v * v;
        if i > 0 {
            let d = v - prev;
            *diff_energy += d * d;
        }
        prev = v;
    }
    *count += samples.len() as u64;
}

/// Evaluates partition-0 half-block time-domain energy via 2048-pt Hermitian IFFT
/// (diagnostic-only, called once per `dsp_activate` when `GTA6_DIAG_AUDIO=1`).
fn diag_probe_ir_p0(ir_slice: &[f32]) -> (f32, f32, usize, f32) {
    if ir_slice.len() < DSP_FFT_N {
        return (0.0, 0.0, 0, 0.0);
    }
    let mut re = [0.0f32; DSP_FFT_N];
    let mut im = [0.0f32; DSP_FFT_N];
    for b in 0..DSP_HALF_BINS {
        re[b] = ir_slice[2 * b];
        im[b] = ir_slice[2 * b + 1];
    }
    for b in 1..DSP_HALF_BINS {
        re[DSP_FFT_N - b] = re[b];
        im[DSP_FFT_N - b] = -im[b];
    }
    fft_2048_soa(&mut re, &mut im, true);
    let mut e0 = 0.0f64;
    let mut e1 = 0.0f64;
    let mut peak_idx = 0usize;
    let mut peak_val = 0.0f32;
    for (i, &vr) in re.iter().enumerate() {
        let v = vr * DSP_IFFT_NORM;
        if v.abs() > peak_val.abs() {
            peak_val = v;
            peak_idx = i;
        }
        if i < DSP_BLOCK_FRAMES {
            e0 += (v as f64) * (v as f64);
        } else {
            e1 += (v as f64) * (v as f64);
        }
    }
    ((e0 / 1024.0).sqrt() as f32, (e1 / 1024.0).sqrt() as f32, peak_idx, peak_val)
}

fn diag_audio_emit_heartbeat() {
    let mix_ticks = DIAG_RT.mix_ticks.swap(0, Ordering::Relaxed);
    let mix_skips = DIAG_RT.mix_skips.swap(0, Ordering::Relaxed);
    let mix_work_us_sum = DIAG_RT.mix_work_us_sum.swap(0, Ordering::Relaxed);
    let mix_work_us_max = DIAG_RT.mix_work_us_max.swap(0, Ordering::Relaxed);
    let mix_per_us_sum = DIAG_RT.mix_per_us_sum.swap(0, Ordering::Relaxed);
    let mix_per_us_max = DIAG_RT.mix_per_us_max.swap(0, Ordering::Relaxed);
    let mix_clamps = DIAG_RT.mix_clamps.swap(0, Ordering::Relaxed);
    let mix_hr_timer = DIAG_RT.mix_hr_timer.load(Ordering::Relaxed);
    let spatial_p1_fills = DIAG_RT.spatial_fills.swap(0, Ordering::Relaxed);
    let spatial_p1_skips = DIAG_RT.spatial_skips.swap(0, Ordering::Relaxed);
    let spatial_p1_margin_min_b = DIAG_RT.spatial_margin_min_b.swap(u64::MAX, Ordering::Relaxed);
    let spatial_p1_margin_sum_b = DIAG_RT.spatial_margin_sum_b.swap(0, Ordering::Relaxed);
    let spatial_p2_fills = DIAG_RT.spatial_p2_fills.swap(0, Ordering::Relaxed);
    let spatial_p2_skips = DIAG_RT.spatial_p2_skips.swap(0, Ordering::Relaxed);
    let spatial_p2_margin_min_b = DIAG_RT
        .spatial_p2_margin_min_b
        .swap(u64::MAX, Ordering::Relaxed);
    let spatial_p2_margin_sum_b = DIAG_RT.spatial_p2_margin_sum_b.swap(0, Ordering::Relaxed);
    let spatial_fills = spatial_p1_fills + spatial_p2_fills;
    let spatial_skips = spatial_p1_skips + spatial_p2_skips;
    let spatial_margin_min_b = spatial_p1_margin_min_b.min(spatial_p2_margin_min_b);
    let spatial_margin_sum_b = spatial_p1_margin_sum_b + spatial_p2_margin_sum_b;
    let dsp_q_max = DIAG_RT.dsp_q_max.swap(0, Ordering::Relaxed);
    let opus_q_max = DIAG_RT.opus_q_max.swap(0, Ordering::Relaxed);
    let opus_retire_async = DIAG_RT.opus_retire_async.swap(0, Ordering::Relaxed);
    let opus_open_reclaimed = DIAG_RT.opus_open_reclaimed_slot.load(Ordering::Relaxed);
    let opus_drop_no_inst = DIAG_RT.opus_drop_no_inst.load(Ordering::Relaxed);

    let mut st = diag_audio_state().lock();
    let elapsed_ms = st.last_log.elapsed().as_millis();
    if elapsed_ms < 500 || (mix_ticks == 0 && spatial_fills == 0 && st.dsp_async_jobs == 0 && st.opus_async_jobs == 0) {
        return;
    }
    let elapsed_s = (elapsed_ms as f64) / 1000.0;
    st.last_log = Instant::now();
    let dsp_in_rms = if st.dsp_in_n > 0 {
        (st.dsp_in_e / st.dsp_in_n as f64).sqrt()
    } else {
        0.0
    };
    let dsp_out_rms = if st.dsp_out_n > 0 {
        (st.dsp_out_e / st.dsp_out_n as f64).sqrt()
    } else {
        0.0
    };
    let dsp_in_hf = if st.dsp_in_e > 1e-12 {
        st.dsp_in_de / (2.0 * st.dsp_in_e)
    } else {
        0.0
    };
    let dsp_out_hf = if st.dsp_out_e > 1e-12 {
        st.dsp_out_de / (2.0 * st.dsp_out_e)
    } else {
        0.0
    };
    let op_rms = if st.opus_out_n > 0 {
        (st.opus_out_e / st.opus_out_n as f64).sqrt()
    } else {
        0.0
    };
    let op_hf = if st.opus_out_e > 1e-12 {
        st.opus_out_de / (2.0 * st.opus_out_e)
    } else {
        0.0
    };
    let dsp_work_avg = if st.dsp_async_jobs > 0 {
        st.dsp_work_us_sum / st.dsp_async_jobs
    } else {
        0
    };
    let dsp_lat_avg = if st.dsp_async_jobs > 0 {
        st.dsp_lat_us_sum / st.dsp_async_jobs
    } else {
        0
    };
    let mix_rate = if elapsed_s > 0.0 {
        (mix_ticks as f64 / elapsed_s) / 187.5
    } else {
        0.0
    };
    let mix_work_avg = if mix_ticks > 0 {
        mix_work_us_sum / mix_ticks
    } else {
        0
    };
    let mix_per_avg = if mix_ticks > 0 {
        mix_per_us_sum / mix_ticks
    } else {
        0
    };
    let mix_cpu_pct = if elapsed_s > 0.0 {
        (mix_work_us_sum as f64) / (elapsed_s * 10_000.0)
    } else {
        0.0
    };
    let sp_margin_min = if spatial_margin_min_b == u64::MAX {
        0
    } else {
        spatial_margin_min_b
    };
    let sp_p1_min = if spatial_p1_margin_min_b == u64::MAX {
        0
    } else {
        spatial_p1_margin_min_b
    };
    let sp_p2_min = if spatial_p2_margin_min_b == u64::MAX {
        0
    } else {
        spatial_p2_margin_min_b
    };
    let sp_margin_avg = if spatial_fills > 0 {
        spatial_margin_sum_b / spatial_fills
    } else {
        0
    };
    let op_work_avg = if st.opus_async_jobs > 0 {
        st.opus_work_us_sum / st.opus_async_jobs
    } else {
        0
    };
    let op_lat_avg = if st.opus_async_jobs > 0 {
        st.opus_lat_us_sum / st.opus_async_jobs
    } else {
        0
    };
    let fmin = if st.opus_f_min == u32::MAX { 0 } else { st.opus_f_min };
    let msg = format!(
        "[DIAG_AUDIO] mix=(ticks={} skip={} rate={:.4}x cpu={:.1}% work_us={}/{} per_us={}/{} clamps={} hr={}) spatial=(fills={} skips={} margin_min_b={} margin_avg_b={} p1=({}/{}/{}) p2=({}/{}/{})) dsp=(k1_sub={} k2_sub={} act=({}/{}) ch=({}/{}) last_g=[{:.3},{:.3}] in_rms={:.4} out_rms={:.4} in_hf={:.3} out_hf={:.3} async=(jobs={} work_us={}/{} lat_us={}/{} q_max={} late20ms={} avx2={})) opus=(act={} open={} close={} reset={} dec={} err={} ch=({}/{}) first_gt0={} f=[{}..{}] rms={:.4} hf={:.3} async=(jobs={} work_us={}/{} lat_us={}/{} q_max={} late5ms={} retire_async={}))",
        mix_ticks,
        mix_skips,
        mix_rate,
        mix_cpu_pct,
        mix_work_avg,
        mix_work_us_max,
        mix_per_avg,
        mix_per_us_max,
        mix_clamps,
        u8::from(mix_hr_timer),
        spatial_fills,
        spatial_skips,
        sp_margin_min,
        sp_margin_avg,
        spatial_p1_fills,
        spatial_p1_skips,
        sp_p1_min,
        spatial_p2_fills,
        spatial_p2_skips,
        sp_p2_min,
        st.dsp_k1_sub,
        st.dsp_k2_sub,
        st.dsp_k1_act,
        st.dsp_k2_act,
        st.dsp_ch1_sub,
        st.dsp_ch2_sub,
        st.dsp_last_gains[0],
        st.dsp_last_gains[1],
        dsp_in_rms,
        dsp_out_rms,
        dsp_in_hf,
        dsp_out_hf,
        st.dsp_async_jobs,
        dsp_work_avg,
        st.dsp_work_us_max,
        dsp_lat_avg,
        st.dsp_lat_us_max,
        dsp_q_max,
        st.dsp_late_20ms,
        u8::from(have_avx2_fma()),
        st.opus_act,
        st.opus_open,
        st.opus_close,
        st.opus_reset,
        st.opus_dec,
        st.opus_err,
        st.opus_ch1,
        st.opus_ch2,
        st.opus_first_gt0,
        fmin,
        st.opus_f_max,
        op_rms,
        op_hf,
        st.opus_async_jobs,
        op_work_avg,
        st.opus_work_us_max,
        op_lat_avg,
        st.opus_lat_us_max,
        opus_q_max,
        st.opus_late_5ms,
        opus_retire_async,
    );
    st.dsp_in_e = 0.0;
    st.dsp_in_de = 0.0;
    st.dsp_in_n = 0;
    st.dsp_out_e = 0.0;
    st.dsp_out_de = 0.0;
    st.dsp_out_n = 0;
    st.dsp_async_jobs = 0;
    st.dsp_work_us_sum = 0;
    st.dsp_work_us_max = 0;
    st.dsp_lat_us_sum = 0;
    st.dsp_lat_us_max = 0;
    st.opus_out_e = 0.0;
    st.opus_out_de = 0.0;
    st.opus_out_n = 0;
    st.opus_async_jobs = 0;
    st.opus_work_us_sum = 0;
    st.opus_work_us_max = 0;
    st.opus_lat_us_sum = 0;
    st.opus_lat_us_max = 0;
    let opus_bss = {
        let s: &mut DiagAudioState = &mut *st;
        diag_read_opus_bss_health(
            &mut s.opus_prev_work_slot,
            &mut s.opus_prev_dec_seq,
            &mut s.opus_prev_qa_head,
            &mut s.opus_prev_qb_head,
        )
    };
    drop(st);
    let (tot_dec, gran_dec, xma_in_use, xma_en, xma_cur) = diag_read_rage_bss_counts();
    let xma2_diag = crate::pc_xma2::diag_xma2_summary();
    crate::pc_platform::log_line(&format!(
        "{msg} opus_bss=(free_ws={}/{RAGE_OPUS_WORK_SLOTS} bss_cnt={} busy_ws={} qa={} qb={} qa_h={} qb_h={} stuck_ws={} orphan_ws={} q_stuck=({}/{}) open_reclaim={} drop_no_inst={}) rage_bss=(tot_dec={tot_dec} gran_dec={gran_dec} xma_in_use={xma_in_use}/{RAGE_XMA2_SLOTS} xma_en={xma_en}/{RAGE_XMA2_SLOTS} xma_cur={xma_cur}) {xma2_diag}",
        opus_bss.free_work_slots,
        opus_bss.bss_free_cnt,
        opus_bss.busy_slots,
        opus_bss.qa_len,
        opus_bss.qb_len,
        opus_bss.qa_head,
        opus_bss.qb_head,
        opus_bss.stuck_slots,
        opus_bss.orphan_slots,
        u8::from(opus_bss.qa_head_stuck),
        u8::from(opus_bss.qb_head_stuck),
        opus_open_reclaimed,
        opus_drop_no_inst,
    ));
}

// =============================================================================
// 1. Native PC Partitioned Frequency-Domain Convolution Reverb (`gta6_pc_dsp_*`)
// =============================================================================

pub struct PcDspEngine {
    max_streams: u32,
    active: AtomicU32,
}

#[repr(C, packed)]
struct DspStreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

#[repr(C)]
pub struct PcDspStatus {
    submitted: AtomicU32,
    completed: AtomicU32,
    reserved: AtomicU32,
    result: AtomicI32,
}

struct DspJob {
    input: Vec<f32>,
    output_ptr: usize,
    gains: [f32; 2],
    ticket: u32,
    has_input: bool,
    submit_t: Option<Instant>,
}

struct DspStreamQueue {
    jobs: VecDeque<DspJob>,
    free_bufs: Vec<Vec<f32>>,
    queued_or_running: bool,
    closing: bool,
}

pub struct PcDspStream {
    engine: *mut PcDspEngine,
    kind: u32,
    frames: usize,
    channels: usize,
    conv: Mutex<[Option<PartConvChannel>; 2]>,
    queue: Mutex<DspStreamQueue>,
    status: Box<PcDspStatus>,
}

#[repr(C)]
struct DspCommand {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    _reserved: u64,
}

const DSP_WORKER_THREADS: usize = 2;

struct DspWorkerPool {
    ready_streams: Mutex<VecDeque<usize>>,
    work_cv: Condvar,
    drain_cv: Condvar,
    /// Number of DSP workers currently blocked in `work_cv.wait` (guarded by `ready_streams`).
    sleeping_workers: AtomicU32,
    /// Number of callers currently blocked in `drain_cv.wait` (guarded by `ready_streams`).
    drain_waiters: AtomicU32,
}

static DSP_WORKER_POOL: OnceLock<DspWorkerPool> = OnceLock::new();

fn dsp_worker_pool() -> &'static DspWorkerPool {
    DSP_WORKER_POOL.get_or_init(|| {
        let pool = DspWorkerPool {
            ready_streams: Mutex::new(VecDeque::with_capacity(64)),
            work_cv: Condvar::new(),
            drain_cv: Condvar::new(),
            sleeping_workers: AtomicU32::new(0),
            drain_waiters: AtomicU32::new(0),
        };
        for idx in 0..DSP_WORKER_THREADS {
            let _ = std::thread::Builder::new()
                .name(format!("gta6_pc_dsp_w{idx}"))
                .stack_size(256 * 1024)
                .spawn(dsp_worker_loop);
        }
        pool
    })
}

fn dsp_execute_job(s: &PcDspStream, job: &DspJob) {
    let diag = diag_audio_enabled();
    let t0 = if diag { Some(Instant::now()) } else { None };
    let n_frames = s.frames;
    let ch = s.channels;
    let total_samples = n_frames * ch;

    if job.output_ptr != 0 && total_samples > 0 {
        let out = unsafe { std::slice::from_raw_parts_mut(job.output_ptr as *mut f32, total_samples) };
        if !job.has_input || n_frames != DSP_BLOCK_FRAMES || job.input.len() < total_samples {
            out.fill(0.0);
        } else {
            let mut conv = s.conv.lock();
            // RAGE stereo DSP buffers (`0x043b2a40`) are planar: [L0..L1023, R0..R1023].
            for c in 0..ch {
                let in_c = &job.input[c * n_frames..(c + 1) * n_frames];
                let out_c = &mut out[c * n_frames..(c + 1) * n_frames];
                if let Some(ref mut ch_conv) = conv[c] {
                    ch_conv.process_block(in_c, out_c, job.gains);
                } else {
                    out_c.fill(0.0);
                }
            }
        }
        if diag {
            let work_us = t0.map(|t| t.elapsed().as_micros() as u64).unwrap_or(0);
            let lat_us = job.submit_t.map(|t| t.elapsed().as_micros() as u64).unwrap_or(work_us);
            let (mut in_e, mut in_de, mut in_n) = (0.0f64, 0.0f64, 0u64);
            if job.has_input && job.input.len() >= total_samples {
                diag_accum_signal(&job.input[..total_samples], &mut in_e, &mut in_de, &mut in_n);
            }
            let (mut out_e, mut out_de, mut out_n) = (0.0f64, 0.0f64, 0u64);
            diag_accum_signal(out, &mut out_e, &mut out_de, &mut out_n);

            let mut st = diag_audio_state().lock();
            if s.kind == DSP_KIND_CONVOLUTION {
                st.dsp_k1_sub += 1;
            } else {
                st.dsp_k2_sub += 1;
            }
            if ch == 1 {
                st.dsp_ch1_sub += 1;
            } else {
                st.dsp_ch2_sub += 1;
            }
            st.dsp_last_gains = job.gains;
            st.dsp_async_jobs += 1;
            st.dsp_work_us_sum += work_us;
            if work_us > st.dsp_work_us_max {
                st.dsp_work_us_max = work_us;
            }
            st.dsp_lat_us_sum += lat_us;
            if lat_us > st.dsp_lat_us_max {
                st.dsp_lat_us_max = lat_us;
            }
            if lat_us > 20_000 {
                st.dsp_late_20ms += 1;
            }
            st.dsp_in_e += in_e;
            st.dsp_in_de += in_de;
            st.dsp_in_n += in_n;
            st.dsp_out_e += out_e;
            st.dsp_out_de += out_de;
            st.dsp_out_n += out_n;
        }
    }

    s.status.result.store(S_OK, Ordering::Relaxed);
    s.status.completed.store(job.ticket, Ordering::Release);
}

fn try_pop_ready_dsp_job(
    pool: &DspWorkerPool,
    ready: &mut VecDeque<usize>,
    notify_drain: &mut bool,
) -> Option<(usize, DspJob)> {
    while let Some(sp) = ready.pop_front() {
        let s = unsafe { &*(sp as *const PcDspStream) };
        let mut q = s.queue.lock();
        if q.closing {
            q.jobs.clear();
            q.queued_or_running = false;
            if pool.drain_waiters.load(Ordering::Relaxed) > 0 {
                *notify_drain = true;
            }
            continue;
        }
        if let Some(job) = q.jobs.pop_front() {
            return Some((sp, job));
        }
        q.queued_or_running = false;
    }
    None
}

fn dsp_worker_loop() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let _ = apply_bg_worker_affinity();
    let pool = dsp_worker_pool();
    let mut next_work: Option<(usize, DspJob)> = None;
    loop {
        // Lock ordering is strictly `ready_streams` -> `stream.queue` everywhere (deadlock-free).
        let (stream_ptr, job) = match next_work.take() {
            Some(w) => w,
            None => {
                let mut ready = pool.ready_streams.lock();
                loop {
                    let mut notify_drain = false;
                    if let Some(w) = try_pop_ready_dsp_job(pool, &mut ready, &mut notify_drain) {
                        drop(ready);
                        if notify_drain {
                            pool.drain_cv.notify_all();
                        }
                        break w;
                    }
                    if notify_drain {
                        drop(ready);
                        pool.drain_cv.notify_all();
                        ready = pool.ready_streams.lock();
                        continue;
                    }
                    pool.sleeping_workers.fetch_add(1, Ordering::Relaxed);
                    pool.work_cv.wait(&mut ready);
                    pool.sleeping_workers.fetch_sub(1, Ordering::Relaxed);
                }
            }
        };

        let s = unsafe { &*(stream_ptr as *const PcDspStream) };
        dsp_execute_job(s, &job);

        let mut notify_drain = false;
        let mut notify_work = false;
        {
            let mut ready = pool.ready_streams.lock();
            {
                let mut q = s.queue.lock();
                if !q.closing && !job.input.is_empty() && q.free_bufs.len() < 8 {
                    q.free_bufs.push(job.input);
                }
                if q.closing {
                    q.jobs.clear();
                    q.queued_or_running = false;
                    if pool.drain_waiters.load(Ordering::Relaxed) > 0 {
                        notify_drain = true;
                    }
                } else if q.jobs.is_empty() {
                    q.queued_or_running = false;
                } else if ready.is_empty() {
                    // Direct same-stream continuation avoids queue push + wake ping-pong.
                    next_work = q.jobs.pop_front().map(|j| (stream_ptr, j));
                    if next_work.is_none() {
                        q.queued_or_running = false;
                    }
                } else {
                    // Round-robin re-enqueue keeps strict per-stream FIFO while sharing workers fairly.
                    ready.push_back(stream_ptr);
                    if pool.sleeping_workers.load(Ordering::Relaxed) > 0 {
                        notify_work = true;
                    }
                }
            }
            if next_work.is_none() {
                next_work = try_pop_ready_dsp_job(pool, &mut ready, &mut notify_drain);
            }
        }
        if notify_drain {
            pool.drain_cv.notify_all();
        }
        if notify_work {
            pool.work_cv.notify_one();
        }
    }
}

/// Replaces `0x05b52600` (`audConvolutionDsp::Init(this, ir_seconds) -> bool`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_dsp_init(this: *mut u8, ir_seconds: u32) -> u8 {
    if this.is_null() {
        return 0;
    }
    let base_ptr = unsafe { *(this.add(0x490) as *const *mut c_void) };
    let base_len = unsafe { *(this.add(0x498) as *const u32) };
    if base_ptr.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_len)
        || ir_seconds > 0x80
    {
        return 0;
    }
    let _ = fft_plan_2048();
    let _ = dsp_worker_pool();
    let eng = Box::new(PcDspEngine {
        max_streams: 0x80,
        active: AtomicU32::new(0),
    });
    if diag_audio_enabled() {
        crate::pc_platform::log_line(&format!(
            "[DIAG_AUDIO] dsp_init ir_seconds={ir_seconds} base_len={base_len:#x} avx2_fma={} workers={DSP_WORKER_THREADS}",
            have_avx2_fma(),
        ));
    }
    unsafe { *(this.add(0x488) as *mut *mut PcDspEngine) = Box::into_raw(eng) };
    1
}

/// Replaces `0x043aea00` (`audConvolutionDsp::Shutdown(dsp) -> HRESULT`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_dsp_shutdown(dsp: *mut PcDspEngine) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn build_conv_channels(
    kind: u32,
    options: u32,
    frames: usize,
    channels: usize,
    ir_floats: usize,
    ir: *const f32,
) -> [Option<PartConvChannel>; 2] {
    if kind != DSP_KIND_CONVOLUTION
        || frames != DSP_BLOCK_FRAMES
        || !(1..=2).contains(&channels)
        || ir.is_null()
        || ir_floats < DSP_FFT_N
    {
        return [None, None];
    }
    let raw_ir = unsafe { std::slice::from_raw_parts(ir, ir_floats) };
    if channels == 1 {
        return [PartConvChannel::from_ir_slice(raw_ir), None];
    }
    // Stereo (`0x0003b94d..0x0003b95f`): `options & 8` indicates a two-channel IR buffer
    // laid out as two contiguous channel halves; otherwise apply the mono IR to both channels.
    if (options & DSP_OPT_STEREO_IR) != 0 && ir_floats >= DSP_FFT_N * 2 {
        let half = (ir_floats / 2) & !(DSP_FFT_N - 1);
        let c0 = PartConvChannel::from_ir_slice(&raw_ir[..half]);
        let c1 = PartConvChannel::from_ir_slice(&raw_ir[half..half * 2]);
        [c0, c1]
    } else {
        [
            PartConvChannel::from_ir_slice(raw_ir),
            PartConvChannel::from_ir_slice(raw_ir),
        ]
    }
}

/// Replaces `0x011d4750` (`audConvolutionDsp::Activate(dsp, desc, out_stream, out_status) -> i32`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_dsp_activate(
    dsp: *mut PcDspEngine,
    desc: *const c_void,
    out_stream: *mut *mut PcDspStream,
    out_status: *mut *const PcDspStatus,
) -> i32 {
    if dsp.is_null() || desc.is_null() || out_stream.is_null() || out_status.is_null() {
        return -1;
    }
    let d = unsafe { desc.cast::<DspStreamDesc>().read_unaligned() };
    let kind = d.kind;
    let options = d.options;
    let frames = d.frames as usize;
    let channels = (d.channels as usize).clamp(1, 2);
    let eng = unsafe { &*dsp };
    if eng
        .active
        .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |cur| {
            (cur < eng.max_streams).then_some(cur + 1)
        })
        .is_err()
    {
        return -1;
    }

    if diag_audio_enabled() {
        let mut st = diag_audio_state().lock();
        if kind == DSP_KIND_CONVOLUTION {
            st.dsp_k1_act += 1;
        } else {
            st.dsp_k2_act += 1;
        }
        let log_n = if st.dsp_act_logged < 64 {
            st.dsp_act_logged += 1;
            Some(st.dsp_act_logged)
        } else {
            None
        };
        drop(st);
        if let Some(n) = log_n {
            let ir_n = d.ir_floats as usize;
            let (sentinel, ir0_7, ir_max, p0_probe) = if !d.ir.is_null() && ir_n > 0 {
                let s = unsafe { std::slice::from_raw_parts(d.ir, ir_n) };
                let parts = ir_n / DSP_FFT_N;
                let has_sent =
                    parts > 0 && s[(parts - 1) * DSP_FFT_N].to_bits() == DSP_IR_SENTINEL_BITS;
                let mut f8 = [0.0f32; 8];
                for i in 0..8.min(ir_n) {
                    f8[i] = s[i];
                }
                let mut mx = 0.0f32;
                for &v in s.iter().take(ir_n.min(4096)) {
                    if v.is_finite() && v.abs() > mx {
                        mx = v.abs();
                    }
                }
                let probe = diag_probe_ir_p0(s);
                (has_sent, f8, mx, probe)
            } else {
                (false, [0.0; 8], 0.0, (0.0, 0.0, 0, 0.0))
            };
            crate::pc_platform::log_line(&format!(
                "[DIAG_AUDIO] dsp_activate #{n} kind={kind} opt={options:#x} frames={frames} ch={channels} ir_floats={ir_n} sentinel={sentinel} ir_max={ir_max:.4} ir0_7=[{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3}] ifft_p0=(h0_rms={:.5},h1_rms={:.5},peak_idx={},peak_val={:.5})",
                ir0_7[0], ir0_7[1], ir0_7[2], ir0_7[3], ir0_7[4], ir0_7[5], ir0_7[6], ir0_7[7],
                p0_probe.0, p0_probe.1, p0_probe.2, p0_probe.3,
            ));
        }
    }

    let conv = build_conv_channels(kind, options, frames, channels, d.ir_floats as usize, d.ir);
    let _ = dsp_worker_pool();
    let s = Box::new(PcDspStream {
        engine: dsp,
        kind,
        frames,
        channels,
        conv: Mutex::new(conv),
        queue: Mutex::new(DspStreamQueue {
            jobs: VecDeque::with_capacity(4),
            free_bufs: Vec::with_capacity(4),
            queued_or_running: false,
            closing: false,
        }),
        status: Box::new(PcDspStatus {
            submitted: AtomicU32::new(0),
            completed: AtomicU32::new(0),
            reserved: AtomicU32::new(0),
            result: AtomicI32::new(S_OK),
        }),
    });
    unsafe {
        out_status.write(&*s.status);
        out_stream.write(Box::into_raw(s));
        let cnt_ptr = (exe_base() + RVA_DSP_STREAM_COUNTER) as *mut i32;
        let id = *cnt_ptr;
        *cnt_ptr = id.wrapping_add(1);
        id
    }
}

/// Replaces `0x01166020` (`audConvolutionDsp::Deactivate(stream) -> HRESULT`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_dsp_deactivate(stream: *mut PcDspStream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // Drain any queued/in-flight async convolution job before freeing `PcDspStream` (0 UAF).
    let pool = dsp_worker_pool();
    {
        let s_ref = unsafe { &*stream };
        let mut ready = pool.ready_streams.lock();
        loop {
            let mut q = s_ref.queue.lock();
            q.closing = true;
            q.jobs.clear();
            if !q.queued_or_running {
                break;
            }
            drop(q);
            pool.drain_waiters.fetch_add(1, Ordering::Relaxed);
            pool.drain_cv.wait(&mut ready);
            pool.drain_waiters.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let s = unsafe { Box::from_raw(stream) };
    if diag_audio_enabled() {
        let mut st = diag_audio_state().lock();
        if s.kind == DSP_KIND_CONVOLUTION {
            st.dsp_k1_act -= 1;
        } else {
            st.dsp_k2_act -= 1;
        }
    }
    if !s.engine.is_null() {
        let eng = unsafe { &*s.engine };
        let _ = eng
            .active
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
    }
    S_OK
}

/// Replaces `0x04e5b200` (`audConvolutionDsp::Submit(cmd, stream, ticket) -> bool`).
///
/// Uses RAGE's native `ticket / status.completed` asynchronous protocol: copies the small
/// `<= 8 KiB` input block into a recycled per-stream buffer and dispatches the multi-partition
/// FFT convolution to `DSP_WORKER_POOL` with strict per-stream FIFO ordering, returning
/// immediately so the `TIME_CRITICAL` mixer thread never blocks on convolution.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_dsp_submit(
    command: *const c_void,
    stream: *mut PcDspStream,
    ticket: *mut u32,
) -> u8 {
    if stream.is_null() || command.is_null() {
        return 0;
    }
    let s = unsafe { &*stream };
    let cmd = unsafe { &*(command.cast::<DspCommand>()) };
    let total_samples = s.frames * s.channels;
    let has_input = !cmd.input.is_null() && s.frames == DSP_BLOCK_FRAMES && total_samples > 0;

    let pool = dsp_worker_pool();
    let mut in_buf = {
        let mut q = s.queue.lock();
        if q.closing {
            return 0;
        }
        q.free_bufs.pop().unwrap_or_default()
    };

    if has_input {
        let inp = unsafe { std::slice::from_raw_parts(cmd.input, total_samples) };
        in_buf.resize(total_samples, 0.0);
        in_buf.copy_from_slice(inp);
    } else {
        in_buf.clear();
    }

    let submit_t = if diag_audio_enabled() {
        Some(Instant::now())
    } else {
        None
    };

    let next;
    let q_depth;
    let mut wake_worker = false;
    {
        let mut ready = pool.ready_streams.lock();
        let mut q = s.queue.lock();
        if q.closing {
            return 0;
        }
        next = s.status.submitted.load(Ordering::Relaxed).wrapping_add(1);
        s.status.submitted.store(next, Ordering::Release);
        q.jobs.push_back(DspJob {
            input: in_buf,
            output_ptr: cmd.output as usize,
            gains: cmd.gains,
            ticket: next,
            has_input,
            submit_t,
        });
        if !q.queued_or_running {
            q.queued_or_running = true;
            ready.push_back(stream as usize);
            wake_worker = pool.sleeping_workers.load(Ordering::Relaxed) > 0;
        }
        q_depth = ready.len();
    }
    if wake_worker {
        pool.work_cv.notify_one();
    }

    if submit_t.is_some() {
        DIAG_RT.dsp_q_max.fetch_max(q_depth as u64, Ordering::Relaxed);
    }

    if !ticket.is_null() {
        unsafe { ticket.write(next) };
    }
    1
}

// =============================================================================
// 2. Native Asynchronous PC Opus Stream Decoder (`gta6_pc_opus_*` via `opus-pure`)
//    Uses RAGE's native `state 4 -> 5` completion protocol (`0x04e644c0`/`0x04e64b10`):
//    `DecodePacket` copies the small packet (~80-250 B) into a recycled buffer and
//    dispatches onto a dedicated 2-thread native PC worker pool, so `MixBuffers` never
//    blocks on decoding 150+ Opus voices while preserving bit-exact `opus-pure` PCM.
// =============================================================================

#[repr(C)]
struct RageOpusInitParams {
    process: u32,
    streams: u32,
    _commands_per_stream: u32,
    memory: u32,
    _frames_per_output: u32,
    options: u32,
}

const MAX_OPUS_STREAMS: usize = 512;
const OPUS_WORKER_THREADS: usize = 2;

struct PcOpusMem {
    mem_ptr: usize,
    mem_layout: Option<Layout>,
}

const OPUS_INLINE_PKT_CAP: usize = 512;

enum OpusPktBuf {
    Inline { len: u16, buf: [u8; OPUS_INLINE_PKT_CAP] },
    Heap(Vec<u8>),
}

impl OpusPktBuf {
    #[inline]
    fn from_slice(src: &[u8]) -> Self {
        if src.len() <= OPUS_INLINE_PKT_CAP {
            let mut buf = [0u8; OPUS_INLINE_PKT_CAP];
            buf[..src.len()].copy_from_slice(src);
            Self::Inline {
                len: src.len() as u16,
                buf,
            }
        } else {
            Self::Heap(src.to_vec())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..(*len as usize)],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

struct OpusJob {
    pkt: OpusPktBuf,
    entry_base: usize,
    out_ptr: usize,
    first_frame: usize,
    max_out_bytes: usize,
    deinterleaved: bool,
    epoch: u64,
    submit_t: Option<Instant>,
}

struct OpusStreamInst {
    dec: Mutex<OpusDecoder>,
    channels: u32,
    cancelled: AtomicBool,
}

impl OpusStreamInst {
    fn new(channels: u32) -> Option<Arc<Self>> {
        let ch = channels.clamp(1, 2);
        OpusDecoder::new(48_000, ch as usize).ok().map(|dec| {
            Arc::new(Self {
                dec: Mutex::new(dec),
                channels: ch,
                cancelled: AtomicBool::new(false),
            })
        })
    }
}

struct OpusSlotCtrl {
    inst: Option<Arc<OpusStreamInst>>,
    pending: Option<OpusJob>,
    /// Whether the *current* `epoch` already has a queued or actively running worker entry.
    current_active: bool,
    /// Total active worker executions across current + retired detached epochs (for `shutdown`).
    total_active: u32,
    epoch: u64,
}

struct OpusSlot {
    ctrl: Mutex<OpusSlotCtrl>,
}

struct OpusWorkerPool {
    /// Ready queue entries carry `(stream_idx, epoch)` so stale entries from retired epochs are
    /// skipped cleanly without perturbing a reopened stream's `current_active` state.
    ready: Mutex<VecDeque<(usize, u64)>>,
    work_cv: Condvar,
    drain_cv: Condvar,
    /// Number of Opus workers currently blocked in `work_cv.wait` (guarded by `ready`).
    sleeping_workers: AtomicU32,
    /// Number of callers currently blocked in `drain_cv.wait` (guarded by `ready`).
    drain_waiters: AtomicU32,
}

static PC_OPUS_MEM: OnceLock<Mutex<PcOpusMem>> = OnceLock::new();
static PC_OPUS_DEINTERLEAVED: AtomicBool = AtomicBool::new(true);
static PC_OPUS_STREAMS: OnceLock<Box<[OpusSlot]>> = OnceLock::new();
static OPUS_WORKER_POOL: OnceLock<OpusWorkerPool> = OnceLock::new();

fn opus_mem() -> &'static Mutex<PcOpusMem> {
    PC_OPUS_MEM.get_or_init(|| {
        Mutex::new(PcOpusMem {
            mem_ptr: 0,
            mem_layout: None,
        })
    })
}

#[inline]
fn opus_streams() -> &'static [OpusSlot] {
    PC_OPUS_STREAMS.get_or_init(|| {
        (0..MAX_OPUS_STREAMS)
            .map(|_| OpusSlot {
                ctrl: Mutex::new(OpusSlotCtrl {
                    inst: None,
                    pending: None,
                    current_active: false,
                    total_active: 0,
                    epoch: 0,
                }),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
    })
}

fn opus_worker_pool() -> &'static OpusWorkerPool {
    OPUS_WORKER_POOL.get_or_init(|| {
        let pool = OpusWorkerPool {
            ready: Mutex::new(VecDeque::with_capacity(128)),
            work_cv: Condvar::new(),
            drain_cv: Condvar::new(),
            sleeping_workers: AtomicU32::new(0),
            drain_waiters: AtomicU32::new(0),
        };
        for idx in 0..OPUS_WORKER_THREADS {
            let _ = std::thread::Builder::new()
                .name(format!("gta6_pc_opus_w{idx}"))
                .stack_size(256 * 1024)
                .spawn(opus_worker_loop);
        }
        pool
    })
}

/// Non-blocking stream retirement for `open`/`reset`/`close` on the `TIME_CRITICAL` mixer thread.
/// Bumps `epoch`, marks any previous `OpusStreamInst` cancelled and detaches it (so an in-flight
/// worker drops the old decoder off-thread and never writes `out_ptr` or `state 4->5`), discards
/// any unstarted pending job, installs `new_inst`, and returns immediately without waiting.
/// Returns `true` if a previous active stream instance existed.
fn retire_opus_slot(sidx: usize, new_inst: Option<Arc<OpusStreamInst>>) -> bool {
    let Some(slot) = opus_streams().get(sidx) else {
        return false;
    };
    let (old_inst, had_inflight) = {
        let mut ctrl = slot.ctrl.lock();
        ctrl.epoch = ctrl.epoch.wrapping_add(1);
        ctrl.current_active = false;
        let _ = ctrl.pending.take();
        let old = std::mem::replace(&mut ctrl.inst, new_inst);
        if let Some(ref o) = old {
            o.cancelled.store(true, Ordering::Release);
        }
        (old, ctrl.total_active > 0)
    };
    if had_inflight && diag_audio_enabled() {
        DIAG_RT.opus_retire_async.fetch_add(1, Ordering::Relaxed);
    }
    let had_old = old_inst.is_some();
    drop(old_inst);
    had_old
}

/// Full blocking drain used ONLY during `gta6_pc_opus_init` / `gta6_pc_opus_shutdown` before
/// freeing `mem_ptr` so zero workers remain in flight across memory deallocation.
fn drain_opus_slot_blocking(sidx: usize) {
    let Some(slot) = opus_streams().get(sidx) else {
        return;
    };
    let pool = opus_worker_pool();
    let mut ready = pool.ready.lock();
    loop {
        let old_inst = {
            let mut ctrl = slot.ctrl.lock();
            ctrl.epoch = ctrl.epoch.wrapping_add(1);
            ctrl.current_active = false;
            let _ = ctrl.pending.take();
            let old = ctrl.inst.take();
            if let Some(ref o) = old {
                o.cancelled.store(true, Ordering::Release);
            }
            if ctrl.total_active == 0 {
                drop(ctrl);
                drop(old);
                break;
            }
            old
        };
        drop(old_inst);
        pool.drain_waiters.fetch_add(1, Ordering::Relaxed);
        pool.drain_cv.wait(&mut ready);
        pool.drain_waiters.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Decodes `job.pkt` using `inst` strictly into worker-local `pcm` scratch (never touching
/// `job.out_ptr` or `job.entry_base`). Returns `Some((frames, ch, work_us, lat_us))` on success.
fn opus_decode_to_scratch(
    inst: &OpusStreamInst,
    job: &OpusJob,
    pcm: &mut [f32],
) -> Option<(usize, usize, u64, u64)> {
    if inst.cancelled.load(Ordering::Acquire) {
        return None;
    }
    let diag = diag_audio_enabled();
    let t0 = if diag { Some(Instant::now()) } else { None };
    let ch = (inst.channels as usize).clamp(1, 2);
    let mut dec = inst.dec.lock();
    match dec.decode(job.pkt.as_slice(), MAX_OPUS_FRAMES, &mut pcm[..MAX_OPUS_FRAMES * ch]) {
        Ok(frames) => {
            let work_us = t0.map(|t| t.elapsed().as_micros() as u64).unwrap_or(0);
            let lat_us = job
                .submit_t
                .map(|t| t.elapsed().as_micros() as u64)
                .unwrap_or(work_us);
            Some((frames, ch, work_us, lat_us))
        }
        Err(_) => {
            if diag {
                diag_audio_state().lock().opus_err += 1;
            }
            None
        }
    }
}

fn try_pop_ready_opus_job(
    streams: &[OpusSlot],
    ready: &mut VecDeque<(usize, u64)>,
) -> Option<(usize, OpusJob, Arc<OpusStreamInst>)> {
    while let Some((idx, req_epoch)) = ready.pop_front() {
        let slot = &streams[idx];
        let mut ctrl = slot.ctrl.lock();
        if req_epoch != ctrl.epoch {
            // Stale queue entry from an already-retired stream epoch.
            continue;
        }
        if let Some(job) = ctrl.pending.take() {
            if job.epoch == ctrl.epoch {
                if let Some(inst) = ctrl.inst.clone() {
                    ctrl.total_active = ctrl.total_active.saturating_add(1);
                    return Some((idx, job, inst));
                } else if diag_audio_enabled() {
                    DIAG_RT.opus_drop_no_inst.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        ctrl.current_active = false;
    }
    None
}

fn opus_worker_loop() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let _ = apply_bg_worker_affinity();
    let pool = opus_worker_pool();
    let streams = opus_streams();
    thread_local! {
        static TL_PCM: RefCell<Vec<f32>> = RefCell::new(vec![0.0f32; MAX_OPUS_FRAMES * 2]);
    }
    let mut next_work: Option<(usize, OpusJob, Arc<OpusStreamInst>)> = None;
    loop {
        // Strict lock order: `pool.ready` -> `slot.ctrl` everywhere (deadlock-free).
        let (sidx, job, inst) = match next_work.take() {
            Some(w) => w,
            None => {
                let mut ready = pool.ready.lock();
                loop {
                    if let Some(w) = try_pop_ready_opus_job(streams, &mut ready) {
                        break w;
                    }
                    pool.sleeping_workers.fetch_add(1, Ordering::Relaxed);
                    pool.work_cv.wait(&mut ready);
                    pool.sleeping_workers.fetch_sub(1, Ordering::Relaxed);
                }
            }
        };

        let slot = &streams[sidx];
        TL_PCM.with(|buf| {
            let mut pcm = buf.borrow_mut();
            let decoded = opus_decode_to_scratch(&inst, &job, &mut pcm);

            let mut diag_sample: Option<(usize, usize, usize, u64, u64, f64, f64, u64)> = None;
            let mut notify_drain = false;
            {
                let mut ready = pool.ready.lock();
                let mut continued_same = false;
                {
                    let mut ctrl = slot.ctrl.lock();
                    ctrl.total_active = ctrl.total_active.saturating_sub(1);

                    // Write `job.out_ptr` and publish state 4 -> 5 ONLY while holding `slot.ctrl`
                    // and ONLY if this stream was not reset/closed/shutdown mid-decode. Because
                    // `retire_opus_slot` bumps `ctrl.epoch` under `slot.ctrl` BEFORE RAGE frees the
                    // work slot or stream, retired workers can never touch reused `out_ptr` memory.
                    if job.epoch == ctrl.epoch && !inst.cancelled.load(Ordering::Acquire) {
                        let mut out_bytes = 0u32;
                        if let Some((frames, ch, work_us, lat_us)) = decoded {
                            let first = job.first_frame.min(frames);
                            let want = 0x3C0usize.min(frames - first);
                            let max_out_frames = job.max_out_bytes / (4 * ch);
                            let copy_frames = want.min(max_out_frames);
                            if copy_frames > 0 && job.out_ptr != 0 {
                                let out_f32 = unsafe {
                                    std::slice::from_raw_parts_mut(
                                        (job.out_ptr as *mut u8).cast::<f32>(),
                                        copy_frames * ch,
                                    )
                                };
                                if job.deinterleaved && ch == 2 {
                                    for i in 0..copy_frames {
                                        out_f32[i] = pcm[(first + i) * 2];
                                        out_f32[copy_frames + i] = pcm[(first + i) * 2 + 1];
                                    }
                                } else {
                                    out_f32.copy_from_slice(
                                        &pcm[first * ch..(first + copy_frames) * ch],
                                    );
                                }
                                out_bytes = (copy_frames * ch * 4) as u32;
                                if diag_audio_enabled() {
                                    let (mut oe, mut ode, mut on) = (0.0f64, 0.0f64, 0u64);
                                    diag_accum_signal(out_f32, &mut oe, &mut ode, &mut on);
                                    diag_sample = Some((frames, ch, first, work_us, lat_us, oe, ode, on));
                                }
                            }
                        }
                        if job.entry_base != 0 {
                            unsafe {
                                let state_atom = &*(job.entry_base as *const AtomicU32);
                                if state_atom.load(Ordering::Acquire) == 4 {
                                    *((job.entry_base + 4) as *mut u32) = out_bytes;
                                    let _ = state_atom.compare_exchange(
                                        4,
                                        5,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    );
                                }
                            }
                        }
                        if diag_audio_enabled() && sidx < RAGE_OPUS_STREAMS {
                            DIAG_OPUS_STREAM_DECS[sidx].fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(pending_job) = ctrl.pending.take() {
                            if pending_job.epoch == ctrl.epoch {
                                if let Some(next_inst) = ctrl.inst.clone() {
                                    ctrl.total_active = ctrl.total_active.saturating_add(1);
                                    next_work = Some((sidx, pending_job, next_inst));
                                    continued_same = true;
                                } else {
                                    if diag_audio_enabled() {
                                        DIAG_RT.opus_drop_no_inst.fetch_add(1, Ordering::Relaxed);
                                    }
                                    ctrl.current_active = false;
                                }
                            } else {
                                ctrl.current_active = false;
                            }
                        } else {
                            ctrl.current_active = false;
                        }
                    }

                    if ctrl.total_active == 0 && pool.drain_waiters.load(Ordering::Relaxed) > 0 {
                        notify_drain = true;
                    }
                }
                if !continued_same && !notify_drain {
                    next_work = try_pop_ready_opus_job(streams, &mut ready);
                }
            }

            if notify_drain {
                pool.drain_cv.notify_all();
            }
            if let Some((frames, ch, first, work_us, lat_us, oe, ode, on)) = diag_sample {
                let f32u = frames as u32;
                let mut st = diag_audio_state().lock();
                st.opus_dec += 1;
                st.opus_async_jobs += 1;
                st.opus_work_us_sum += work_us;
                if work_us > st.opus_work_us_max {
                    st.opus_work_us_max = work_us;
                }
                st.opus_lat_us_sum += lat_us;
                if lat_us > st.opus_lat_us_max {
                    st.opus_lat_us_max = lat_us;
                }
                if lat_us > 5_000 {
                    st.opus_late_5ms += 1;
                }
                if ch == 1 {
                    st.opus_ch1 += 1;
                } else {
                    st.opus_ch2 += 1;
                }
                if first > 0 {
                    st.opus_first_gt0 += 1;
                }
                if f32u < st.opus_f_min {
                    st.opus_f_min = f32u;
                }
                if f32u > st.opus_f_max {
                    st.opus_f_max = f32u;
                }
                st.opus_out_e += oe;
                st.opus_out_de += ode;
                st.opus_out_n += on;
            }
        });
        drop(inst);
    }
}

/// Replaces `0x043aee50` (`audOpusHw::Init() -> bool`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_opus_init() -> u8 {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    let inp = unsafe { &*((base + RVA_OPUS_CONNECT_IN) as *const RageOpusInitParams) };
    if inp.process != 1 || !(1..=MAX_OPUS_STREAMS as u32).contains(&inp.streams) || inp.memory == 0 {
        return 0;
    }
    let Ok(layout) = Layout::from_size_align(inp.memory as usize, 16) else {
        return 0;
    };
    let mem = unsafe { std::alloc::alloc_zeroed(layout) };
    if mem.is_null() {
        return 0;
    }
    let _ = opus_worker_pool();
    for sidx in 0..MAX_OPUS_STREAMS {
        drain_opus_slot_blocking(sidx);
    }
    {
        let mut eng = opus_mem().lock();
        if eng.mem_ptr != 0 {
            if let Some(old_lay) = eng.mem_layout.take() {
                unsafe { std::alloc::dealloc(eng.mem_ptr as *mut u8, old_lay) };
            }
        }
        eng.mem_ptr = mem as usize;
        eng.mem_layout = Some(layout);
    }
    PC_OPUS_DEINTERLEAVED.store((inp.options & OPT_DEINTERLEAVED) != 0, Ordering::Release);
    unsafe {
        *((base + RVA_OPUS_CONNECT_OUT_MEM) as *mut *mut u8) = mem;
        *((base + RVA_OPUS_CONNECT_OUT_MEM + 8) as *mut usize) = 0;
        *((base + RVA_OPUS_STATE_TABLE) as *mut usize) = 1;
    }
    1
}

/// Replaces `0x043ae920` (`audOpusHw::Shutdown()`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_opus_shutdown() {
    let base = exe_base();
    for sidx in 0..MAX_OPUS_STREAMS {
        drain_opus_slot_blocking(sidx);
    }
    {
        let mut eng = opus_mem().lock();
        if eng.mem_ptr != 0 {
            if let Some(lay) = eng.mem_layout.take() {
                unsafe { std::alloc::dealloc(eng.mem_ptr as *mut u8, lay) };
            }
            eng.mem_ptr = 0;
        }
    }
    if base != 0 {
        unsafe {
            *((base + RVA_OPUS_CONNECT_OUT_MEM) as *mut usize) = 0;
            *((base + RVA_OPUS_STATE_TABLE) as *mut usize) = 0;
        }
    }
}

/// RAGE state-table lifecycle helper for `open_stream`:
/// 1) Defensively reclaims any residual `work_slot >= 0` (`0x04e64eb0`) and purges any stale
///    pending requests for `stream_idx` in Queue A/B (`0x04eaa9b0`) before activating the slot.
/// 2) Transitions `state 1 -> 4` via `SetState` (`0x04eaa940`), matching `PollOpus` (`0x04eaa906`).
#[inline]
unsafe fn opus_open_rage_state(
    stream_idx: i32,
    state_ptr: *const u32,
    work_slot_ptr: *const i32,
    free_slot: unsafe extern "C" fn(i32),
    purge_queues: unsafe extern "C" fn(i32),
    set_state: unsafe extern "C" fn(i32, u32),
) -> bool {
    let mut reclaimed = false;
    if unsafe { *work_slot_ptr } >= 0 {
        unsafe { free_slot(stream_idx) };
        reclaimed = true;
    }
    unsafe { purge_queues(stream_idx) };
    if unsafe { *state_ptr } == 1 {
        unsafe { set_state(stream_idx, 4) };
    }
    reclaimed
}

/// RAGE state-table lifecycle helper for `reset_stream`:
/// Matches original `ResetStream (0x00048390)` + `PollOpus cmd=5 (0x04eaa91e..0x04eaa92f)`:
/// `SetState(sidx, 2)` (sets state=2 and tail-calls `0x04eaa9b0` to purge Queue A/B) ->
/// `FreeWorkSlot(sidx)` (`0x04e64eb0`) -> `SetState(sidx, 4)` (`0x04eaa940`).
#[inline]
unsafe fn opus_reset_rage_state(
    stream_idx: i32,
    set_state: unsafe extern "C" fn(i32, u32),
    free_slot: unsafe extern "C" fn(i32),
) {
    unsafe {
        set_state(stream_idx, 2);
        free_slot(stream_idx);
        set_state(stream_idx, 4);
    }
}

/// RAGE state-table lifecycle helper for `close_stream`:
/// Matches original `CloseStream (0x04f20900)` + `PollOpus cmd=2 (0x04eaa8f8..0x04eaa904)`:
/// `SetState(sidx, 3)` (sets state=3 and tail-calls `0x04eaa9b0` to purge Queue A/B) BEFORE
/// `ReleaseStream(sidx)` (`0x04eaa970`, which calls `FreeWorkSlot`, `SetState(0)`, and pushes
/// `sidx` onto the LIFO stream free list).
#[inline]
unsafe fn opus_close_rage_state(
    stream_idx: i32,
    set_state: unsafe extern "C" fn(i32, u32),
    rel_stream: unsafe extern "C" fn(i32),
) {
    unsafe {
        set_state(stream_idx, 3);
        rel_stream(stream_idx);
    }
}

/// Replaces `0x04ee9945..0x04ee997d` (`audOpusStream::Open` stream activation).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_opus_open_stream(stream_idx: i32, channels: u32) {
    if stream_idx < 0 {
        return;
    }
    let sidx = stream_idx as usize;
    let ch = channels.clamp(1, 2);
    if sidx < MAX_OPUS_STREAMS {
        let new_inst = OpusStreamInst::new(ch);
        let ok = new_inst.is_some();
        let _ = retire_opus_slot(sidx, new_inst);
        if ok && diag_audio_enabled() {
            let mut st = diag_audio_state().lock();
            st.opus_open += 1;
            st.opus_act += 1;
        }
    }
    let base = exe_base();
    if base != 0 && sidx < RAGE_OPUS_STREAMS {
        unsafe {
            let entry_base = base + RVA_OPUS_STATE_TABLE + 0x330 + sidx * 12;
            let state_ptr = entry_base as *const u32;
            let work_slot_ptr = (entry_base + 8) as *const i32;
            let free_slot: unsafe extern "C" fn(i32) =
                std::mem::transmute(base + RVA_OPUS_FREE_WORK_SLOT);
            let purge_queues: unsafe extern "C" fn(i32) =
                std::mem::transmute(base + RVA_OPUS_PURGE_QUEUES);
            let set_state: unsafe extern "C" fn(i32, u32) =
                std::mem::transmute(base + RVA_OPUS_SET_STATE);
            let reclaimed = opus_open_rage_state(
                stream_idx,
                state_ptr,
                work_slot_ptr,
                free_slot,
                purge_queues,
                set_state,
            );
            if reclaimed && diag_audio_enabled() {
                DIAG_RT
                    .opus_open_reclaimed_slot
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Replaces `0x00048390` (`audOpusStream::Reset(stream_obj)`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_opus_reset_stream(stream_obj: *const u8) {
    if stream_obj.is_null() {
        return;
    }
    let stream_idx = unsafe { *(stream_obj.add(0x5b58) as *const i32) };
    if stream_idx < 0 {
        return;
    }
    let sidx = stream_idx as usize;
    if sidx < MAX_OPUS_STREAMS {
        let prev_ch = opus_streams()[sidx]
            .ctrl
            .lock()
            .inst
            .as_ref()
            .map(|i| i.channels);
        let new_inst = prev_ch.and_then(OpusStreamInst::new);
        let _ = retire_opus_slot(sidx, new_inst);
    }
    if diag_audio_enabled() {
        diag_audio_state().lock().opus_reset += 1;
    }
    let base = exe_base();
    if base != 0 && sidx < RAGE_OPUS_STREAMS {
        unsafe {
            let free_slot: unsafe extern "C" fn(i32) =
                std::mem::transmute(base + RVA_OPUS_FREE_WORK_SLOT);
            let set_state: unsafe extern "C" fn(i32, u32) =
                std::mem::transmute(base + RVA_OPUS_SET_STATE);
            opus_reset_rage_state(stream_idx, set_state, free_slot);
        }
    }
}

/// Replaces `0x04f20900` (`audOpusStream::Close(stream_obj)`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_opus_close_stream(stream_obj: *const u8) {
    if stream_obj.is_null() {
        return;
    }
    let stream_idx = unsafe { *(stream_obj.add(0x5b58) as *const i32) };
    if stream_idx < 0 {
        return;
    }
    let sidx = stream_idx as usize;
    if sidx < MAX_OPUS_STREAMS {
        let was_some = retire_opus_slot(sidx, None);
        if was_some && diag_audio_enabled() {
            let mut st = diag_audio_state().lock();
            st.opus_close += 1;
            st.opus_act -= 1;
        }
    }
    let base = exe_base();
    if base != 0 && sidx < RAGE_OPUS_STREAMS {
        unsafe {
            let set_state: unsafe extern "C" fn(i32, u32) =
                std::mem::transmute(base + RVA_OPUS_SET_STATE);
            let rel_stream: unsafe extern "C" fn(i32) =
                std::mem::transmute(base + RVA_OPUS_RELEASE_STREAM);
            opus_close_rage_state(stream_idx, set_state, rel_stream);
        }
    }
}

/// Replaces `0x04f20ad0` (`audOpusStream::DecodePacket(req)`), dispatching onto a native
/// 2-thread PC Opus worker pool using RAGE's native `state 4 -> 5` completion protocol.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_opus_decode_packet(req: *const u8) {
    if req.is_null() {
        return;
    }
    let base = exe_base();
    if base == 0 {
        return;
    }
    let stream_idx = unsafe { *(req.add(0x14) as *const i32) };
    if stream_idx < 0 {
        return;
    }
    let sidx = stream_idx as usize;
    let Some(slot) = opus_streams().get(sidx) else {
        return;
    };
    let entry_base = base + RVA_OPUS_STATE_TABLE + 0x330 + sidx * 12;
    let work_slot = unsafe { *((entry_base + 8) as *const i32) };
    if work_slot < 0 {
        return;
    }
    let mem_base = unsafe { *((base + RVA_OPUS_CONNECT_OUT_MEM) as *const *mut u8) };
    if mem_base.is_null() {
        return;
    }

    let pkt_raw = unsafe { *(req as *const *const u8) };
    let pkt_total = unsafe { *(req.add(0x08) as *const usize) };
    let first_frame = unsafe { *(req.add(0x20) as *const u32) as usize };
    let req_ch = (unsafe { *(req.add(0x24)) } as usize).clamp(1, 2);
    let max_out_bytes = req_ch * 0xF00;
    let out_ptr = unsafe { mem_base.add(0x14000 + (work_slot as usize) * 0x1E00) } as usize;

    let pkt_slice: &[u8] = if pkt_raw.is_null() || pkt_total <= 2 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(pkt_raw.add(2), pkt_total - 2) }
    };

    let deinterleaved = PC_OPUS_DEINTERLEAVED.load(Ordering::Acquire);
    let submit_t = if diag_audio_enabled() {
        Some(Instant::now())
    } else {
        None
    };

    let pool = opus_worker_pool();
    let pkt_buf = OpusPktBuf::from_slice(pkt_slice);

    let (q_depth, wake_worker) = {
        let mut ready = pool.ready.lock();
        let mut ctrl = slot.ctrl.lock();
        let epoch = ctrl.epoch;
        ctrl.pending = Some(OpusJob {
            pkt: pkt_buf,
            entry_base,
            out_ptr,
            first_frame,
            max_out_bytes,
            deinterleaved,
            epoch,
            submit_t,
        });
        let mut wake = false;
        if !ctrl.current_active {
            ctrl.current_active = true;
            ready.push_back((sidx, epoch));
            wake = pool.sleeping_workers.load(Ordering::Relaxed) > 0;
        }
        (ready.len(), wake)
    };
    if wake_worker {
        pool.work_cv.notify_one();
    }

    if submit_t.is_some() {
        DIAG_RT.opus_q_max.fetch_max(q_depth as u64, Ordering::Relaxed);
    }
}

// =============================================================================
// 3. Native PC Audio Mixer High-Resolution Deadline Pacer, Affinity Clamping,
//    and Spatial Output Fill Diagnostic (`P0-2`)
// =============================================================================

// Nominal mixer cadence is 256 samples @ 48,000 Hz = 5.333333 ms (187.5 Hz).
// Using +500 ppm (48,024 denominator -> 5.33067 ms = 187.59375 Hz) absorbs real-world
// QPC vs audio DAC crystal skew (±200 ppm) so the spatial ring stays topped up without
// cumulative underrun, while RAGE's ring-full check (`0x05594650`) naturally locks the
// long-term playback rate to the exact hardware DAC 48,000 Hz (1.0000x).
const AUDIO_PACE_NUM: i64 = 256;
const AUDIO_PACE_DEN: i64 = 48_024;
const AUDIO_PACE_MAX_LAG_TICKS: i64 = 6; // 32 ms catch-up cap

#[inline]
fn qpc_now() -> i64 {
    let mut v = 0i64;
    unsafe { QueryPerformanceCounter(&mut v) };
    v
}

struct MixerPacer {
    qpc_freq: i64,
    step_qpc: i64,
    rem_inc: i64,
    rem_acc: i64,
    max_lag_qpc: i64,
    next_deadline: i64,
    timer: usize,
    timer_high_res: bool,
    last_tick_qpc: i64,
}

impl MixerPacer {
    fn new(qpc_freq: i64, timer: HANDLE, timer_high_res: bool) -> Self {
        let freq = qpc_freq.max(1);
        let prod = (AUDIO_PACE_NUM as i128) * (freq as i128);
        let step_qpc = (prod / (AUDIO_PACE_DEN as i128)) as i64;
        let rem_inc = (prod % (AUDIO_PACE_DEN as i128)) as i64;
        Self {
            qpc_freq: freq,
            step_qpc,
            rem_inc,
            rem_acc: 0,
            max_lag_qpc: step_qpc.saturating_mul(AUDIO_PACE_MAX_LAG_TICKS),
            next_deadline: 0,
            timer: timer as usize,
            timer_high_res,
            last_tick_qpc: 0,
        }
    }

    fn init_os() -> Self {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateWaitableTimerExW(
                lp_timer_attributes: *const c_void,
                lp_timer_name: *const u16,
                dw_flags: u32,
                dw_desired_access: u32,
            ) -> HANDLE;
        }
        let mut freq = 0i64;
        unsafe { QueryPerformanceFrequency(&mut freq) };
        let mut hr = true;
        let mut timer = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        if timer.is_null() {
            hr = false;
            timer = unsafe {
                CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0, TIMER_ALL_ACCESS)
            };
        }
        Self::new(freq, timer, hr)
    }

    /// Advances the exact rational Bresenham deadline and computes the wait duration
    /// in 100ns units (`0` if already at or past deadline) plus whether catch-up lag clamped.
    fn compute_wait_100ns(&mut self, did_tick: bool, tick_start_qpc: i64, now_qpc: i64) -> (i64, bool) {
        if !did_tick {
            self.next_deadline = 0;
            self.rem_acc = 0;
            return (5_000, false); // 0.5 ms ring-full backoff
        }
        let mut step = self.step_qpc;
        self.rem_acc += self.rem_inc;
        if self.rem_acc >= AUDIO_PACE_DEN {
            self.rem_acc -= AUDIO_PACE_DEN;
            step += 1;
        }
        if self.next_deadline == 0 {
            self.next_deadline = tick_start_qpc.saturating_add(step);
        } else {
            self.next_deadline = self.next_deadline.saturating_add(step);
        }
        let rem_qpc = self.next_deadline.saturating_sub(now_qpc);
        if rem_qpc > 0 {
            let wait_100ns = ((rem_qpc as i128) * 10_000_000 / (self.qpc_freq as i128)) as i64;
            (wait_100ns, false)
        } else {
            let lag = now_qpc.saturating_sub(self.next_deadline);
            if lag > self.max_lag_qpc {
                self.next_deadline = now_qpc;
                self.rem_acc = 0;
                (0, true)
            } else {
                (0, false)
            }
        }
    }

    fn sleep_timer_100ns(timer: usize, wait_100ns: i64) {
        if wait_100ns < 2_500 {
            return;
        }
        if timer != 0 {
            let due: i64 = -wait_100ns;
            let h = timer as HANDLE;
            let ok = unsafe {
                SetWaitableTimerEx(h, &due, 0, None, std::ptr::null(), std::ptr::null(), 0)
            };
            if ok != 0 {
                let _ = unsafe { WaitForSingleObject(h, 50) == WAIT_OBJECT_0 };
                return;
            }
        }
        let ms = ((wait_100ns + 5_000) / 10_000).clamp(1, 10) as u32;
        unsafe { Sleep(ms) };
    }
}

static MIXER_PACER: OnceLock<Mutex<MixerPacer>> = OnceLock::new();

fn mixer_pacer() -> &'static Mutex<MixerPacer> {
    MIXER_PACER.get_or_init(|| Mutex::new(MixerPacer::init_os()))
}

/// Replaces `audMixerThreadLoop` Mode 1 `Sleep(trunc(clamp(4.333 - elapsed, 0, 5.333)))`
/// (`0x01e951a9..0x01e951bb`) with a native PC high-resolution deadline catch-up pacer.
/// Returns current QPC for `r13`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_audio_mixer_pace(did_tick: u32, tick_start_qpc: i64) -> i64 {
    let now_before_sleep = qpc_now();
    let (wait_100ns, clamped, hr_timer, qpc_freq, prev_tick, timer) = {
        let mut p = mixer_pacer().lock();
        let prev = p.last_tick_qpc;
        if did_tick != 0 {
            p.last_tick_qpc = tick_start_qpc;
        }
        let (w, c) = p.compute_wait_100ns(did_tick != 0, tick_start_qpc, now_before_sleep);
        (w, c, p.timer_high_res, p.qpc_freq, prev, p.timer)
    };

    if diag_audio_enabled() {
        DIAG_RT.mix_hr_timer.store(hr_timer, Ordering::Relaxed);
        if did_tick != 0 {
            DIAG_RT.mix_ticks.fetch_add(1, Ordering::Relaxed);
            let work_us = ((now_before_sleep.saturating_sub(tick_start_qpc).max(0) as i128)
                * 1_000_000
                / (qpc_freq as i128)) as u64;
            DIAG_RT.mix_work_us_sum.fetch_add(work_us, Ordering::Relaxed);
            DIAG_RT.mix_work_us_max.fetch_max(work_us, Ordering::Relaxed);
            if prev_tick > 0 && tick_start_qpc > prev_tick {
                let per_us = (((tick_start_qpc - prev_tick) as i128) * 1_000_000
                    / (qpc_freq as i128)) as u64;
                DIAG_RT.mix_per_us_sum.fetch_add(per_us, Ordering::Relaxed);
                DIAG_RT.mix_per_us_max.fetch_max(per_us, Ordering::Relaxed);
            }
            if clamped {
                DIAG_RT.mix_clamps.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            DIAG_RT.mix_skips.fetch_add(1, Ordering::Relaxed);
        }
    }

    if wait_100ns >= 2_500 {
        MixerPacer::sleep_timer_100ns(timer, wait_100ns);
    }
    qpc_now()
}

/// Returns the exact single logical CPU bit occupied by RAGE's `TIME_CRITICAL` audio mixer
/// (`0x2000` when present in `available`, else the highest available logical CPU bit).
#[inline]
pub(crate) fn audio_reserved_affinity_bit(available: usize) -> usize {
    if available == 0 {
        return 0;
    }
    if (available & 0x2000) != 0 {
        0x2000
    } else {
        1usize << (usize::BITS - 1 - available.leading_zeros())
    }
}

/// Computes the background worker affinity mask for pure-Windows streaming/prezero threads:
/// excludes physical Core 0's SMT pair (`0x0003`, Main Thread) and the `TIME_CRITICAL` audio
/// mixer CPU on >= 8-thread CPUs (and the audio CPU on 4..8-thread CPUs) so bursty `zlib-rs`
/// inflation never preempts or pollutes L1/L2 caches of the Main Thread or Audio Mixer.
#[inline]
pub(crate) fn bg_worker_affinity_mask(available: usize) -> usize {
    if available == 0 {
        return 0;
    }
    let avail_cnt = available.count_ones();
    if avail_cnt >= 8 {
        let excluded = audio_reserved_affinity_bit(available) | (available & 0x0003);
        let trimmed = available & !excluded;
        if trimmed != 0 {
            return trimmed;
        }
    } else if avail_cnt >= 4 {
        let trimmed = available & !audio_reserved_affinity_bit(available);
        if trimmed != 0 {
            return trimmed;
        }
    }
    available
}

/// Applies `bg_worker_affinity_mask` to the calling background worker thread (Group 0).
/// Returns the applied mask (`0` if affinity could not be queried).
pub(crate) fn apply_bg_worker_affinity() -> usize {
    let mut proc_mask = 0usize;
    let mut sys_mask = 0usize;
    if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask) } == 0
        || proc_mask == 0
    {
        return 0;
    }
    let mask = bg_worker_affinity_mask(proc_mask);
    if mask != 0 && mask != proc_mask {
        let ga = GROUP_AFFINITY {
            Mask: mask,
            Group: 0,
            Reserved: [0; 3],
        };
        let _ = unsafe { SetThreadGroupAffinity(GetCurrentThread(), &ga, std::ptr::null_mut()) };
    }
    mask
}

/// Maps RAGE's Xbox Series X 7-core (`0x3fff`) thread affinity masks onto native PC multi-core
/// scheduling:
/// - Single-bit pins (`requested.count_ones() == 1`, e.g. `TIME_CRITICAL` audio mixer `0x2000`)
///   stay pinned to one logical CPU (unchanged if in `available`, else clamped to the highest
///   available logical CPU so low main/render cores stay clear).
/// - Multi-thread pool masks (`requested.count_ones() >= 2`, e.g. Xbox `0x1f00` 5-thread pool,
///   `0x00ff` 8-thread pool, `0x3f00` 6-thread pool, `0x3fff` 14-thread mask) expand across PC
///   cores while excluding the single logical CPU reserved for the `TIME_CRITICAL` audio mixer
///   (on CPUs with >= 4 logical threads), eliminating same-core L1/L2 cache & preemption jitter
///   without shrinking worker pools back to 5 threads.
/// - Diagnostic override `GTA6_XBOX_AFFINITY=1` (default OFF) preserves legacy Xbox clamping for
///   controlled A/B measurements.
fn clamp_affinity_mask_impl(requested: usize, available: usize, legacy_xbox: bool) -> usize {
    if available == 0 {
        return requested;
    }
    if requested == 0 {
        return available;
    }
    if !legacy_xbox && requested.count_ones() >= 2 && requested != 0x0003 {
        let avail_cnt = available.count_ones();
        if avail_cnt >= 14 {
            // Reserve TIME_CRITICAL audio + Core 0 SMT (`0x0003`) on >=14T CPUs (e.g. 8C/16T);
            // on 4..=13T (6C/12T), Main Thread is <2% CPU so reserve only audio (reclaim Core 0)
            // rather than starving the 19 render+job workers across 16.7% fewer physical cores.
            let excluded = audio_reserved_affinity_bit(available) | (available & 0x0003);
            let trimmed = available & !excluded;
            if trimmed != 0 {
                return trimmed;
            }
        } else if avail_cnt >= 4 {
            let trimmed = available & !audio_reserved_affinity_bit(available);
            if trimmed != 0 {
                return trimmed;
            }
        }
        return available;
    }
    if (requested & available) == requested {
        return requested;
    }
    let want = requested.count_ones();
    let avail_cnt = available.count_ones();
    if avail_cnt <= want {
        return available;
    }
    // Select the highest `want` set bits in `available`, keeping low cores (main/render) clear.
    let mut out = 0usize;
    let mut picked = 0u32;
    let mut bit = usize::BITS;
    while bit > 0 && picked < want {
        bit -= 1;
        let m = 1usize << bit;
        if (available & m) != 0 {
            out |= m;
            picked += 1;
        }
    }
    if out == 0 { available } else { out }
}

fn clamp_affinity_mask(requested: usize, available: usize) -> usize {
    static LEGACY_XBOX_AFFINITY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let legacy = *LEGACY_XBOX_AFFINITY.get_or_init(|| {
        std::env::var("GTA6_XBOX_AFFINITY")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    });
    clamp_affinity_mask_impl(requested, available, legacy)
}

static AFFINITY_CLAMP_LOGS: AtomicU32 = AtomicU32::new(0);

/// Replaces the 2 `SetThreadGroupAffinity` call sites (`0x019afcea` and `0x01ad10ef`) so
/// out-of-range Xbox 14-thread affinity masks (`0x3f00`/`0x1f00`) never fail on <14-thread CPUs.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_set_thread_group_affinity(
    h_thread: HANDLE,
    group_affinity: *const GROUP_AFFINITY,
    prev_group_affinity: *mut GROUP_AFFINITY,
) -> i32 {
    if group_affinity.is_null() {
        return unsafe { SetThreadGroupAffinity(h_thread, group_affinity, prev_group_affinity) };
    }
    let orig = unsafe { *group_affinity };
    let mut adj = orig;
    let mut avail = 0usize;
    if adj.Group == 0 {
        let mut proc_mask = 0usize;
        let mut sys_mask = 0usize;
        if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask) } != 0
        {
            avail = proc_mask;
        }
    }
    if avail == 0 {
        let cnt = unsafe { GetActiveProcessorCount(adj.Group) };
        if cnt == 0 && adj.Group != 0 {
            adj.Group = 0;
            let mut proc_mask = 0usize;
            let mut sys_mask = 0usize;
            if unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask) }
                != 0
            {
                avail = proc_mask;
            }
        } else if cnt > 0 {
            avail = if cnt >= usize::BITS {
                usize::MAX
            } else {
                (1usize << cnt) - 1
            };
        }
    }
    if avail != 0 {
        adj.Mask = clamp_affinity_mask(orig.Mask, avail);
    }
    let ok = unsafe { SetThreadGroupAffinity(h_thread, &adj, prev_group_affinity) };
    static PROF_AFFINITY_LOG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let prof_log = *PROF_AFFINITY_LOG.get_or_init(|| {
        std::env::var("GTA6_PROFILE")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    });
    if (diag_audio_enabled() && (adj.Mask != orig.Mask || adj.Group != orig.Group || ok == 0))
        || prof_log
    {
        if AFFINITY_CLAMP_LOGS.fetch_add(1, Ordering::Relaxed) < 64 {
            crate::pc_platform::log_line(&format!(
                "[DIAG_AFFINITY] tid_h={:p} grp=({}->{}) req={:#x} avail={:#x} -> set={:#x} ok={ok}",
                h_thread, orig.Group, adj.Group, orig.Mask, avail, adj.Mask
            ));
        }
    }
    ok
}

/// Default-OFF diagnostic tap at `audSpatialFill` path 1 (`0x043ae04b..0x043ae056`, dedicated
/// spatial render thread). Returns `1` when `req_frames * 4 >= avail_bytes` (underrun skip), `0` otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_diag_spatial_fill(req_frames: u32, avail_bytes: u32) -> u32 {
    let req_bytes = (req_frames as u64) * 4;
    let avail = avail_bytes as u64;
    let skip = req_bytes >= avail;
    if diag_audio_enabled() {
        if skip {
            DIAG_RT.spatial_skips.fetch_add(1, Ordering::Relaxed);
            DIAG_RT.spatial_margin_min_b.store(0, Ordering::Relaxed);
        } else {
            DIAG_RT.spatial_fills.fetch_add(1, Ordering::Relaxed);
            let margin = avail - req_bytes;
            DIAG_RT.spatial_margin_min_b.fetch_min(margin, Ordering::Relaxed);
            DIAG_RT.spatial_margin_sum_b.fetch_add(margin, Ordering::Relaxed);
        }
    }
    u32::from(skip)
}

/// Default-OFF diagnostic tap at `audSpatialFill` path 2 (`0x043ae49d..0x043ae4a8`, single-thread
/// spatial output path). Returns `1` when `req_frames * 4 >= avail_bytes` (underrun skip), `0` otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_diag_spatial_fill_p2(req_frames: u32, avail_bytes: u32) -> u32 {
    let req_bytes = (req_frames as u64) * 4;
    let avail = avail_bytes as u64;
    let skip = req_bytes >= avail;
    if diag_audio_enabled() {
        if skip {
            DIAG_RT.spatial_p2_skips.fetch_add(1, Ordering::Relaxed);
            DIAG_RT.spatial_p2_margin_min_b.store(0, Ordering::Relaxed);
        } else {
            DIAG_RT.spatial_p2_fills.fetch_add(1, Ordering::Relaxed);
            let margin = avail - req_bytes;
            DIAG_RT
                .spatial_p2_margin_min_b
                .fetch_min(margin, Ordering::Relaxed);
            DIAG_RT
                .spatial_p2_margin_sum_b
                .fetch_add(margin, Ordering::Relaxed);
        }
    }
    u32::from(skip)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes a single 2048-sample sliding IR partition `DFT_2048([prev_half, cur_half])`
    /// packed as `[re_0, im_0, ..., re_1023, im_1023]` matching RAGE/Xbox pre-FFT'd IR layout.
    fn encode_ir_pair(prev: &[f32; DSP_BLOCK_FRAMES], cur: &[f32; DSP_BLOCK_FRAMES]) -> Vec<f32> {
        let mut re = [0.0f32; DSP_FFT_N];
        let mut im = [0.0f32; DSP_FFT_N];
        re[..DSP_BLOCK_FRAMES].copy_from_slice(prev);
        re[DSP_BLOCK_FRAMES..].copy_from_slice(cur);
        fft_2048_soa(&mut re, &mut im, false);
        let mut out = vec![0.0f32; DSP_FFT_N];
        for b in 0..DSP_HALF_BINS {
            out[2 * b] = re[b];
            out[2 * b + 1] = im[b];
        }
        out
    }

    /// Encodes a full time-domain IR split into `M` 1024-sample chunks into RAGE's `(M + 1)`
    /// 50%-overlapped sliding-pair partitions:
    /// `H_0 = DFT([0, h_0]), H_1 = DFT([h_0, h_1]), ..., H_M = DFT([h_{M-1}, 0])`.
    fn encode_sliding_ir(chunks: &[[f32; DSP_BLOCK_FRAMES]]) -> Vec<f32> {
        let z = [0.0f32; DSP_BLOCK_FRAMES];
        let mut out = Vec::with_capacity((chunks.len() + 1) * DSP_FFT_N);
        for p in 0..=chunks.len() {
            let prev = if p == 0 { &z } else { &chunks[p - 1] };
            let cur = if p < chunks.len() { &chunks[p] } else { &z };
            out.extend_from_slice(&encode_ir_pair(prev, cur));
        }
        out
    }

    #[test]
    fn fft_roundtrip_exact() {
        let mut re = [0.0f32; DSP_FFT_N];
        let mut im = [0.0f32; DSP_FFT_N];
        for i in 0..DSP_FFT_N {
            re[i] = ((i as f32) * 0.071).sin() + 0.5 * ((i as f32) * 0.31).cos();
        }
        let orig = re;
        fft_2048_soa(&mut re, &mut im, false);
        fft_2048_soa(&mut re, &mut im, true);
        for i in 0..DSP_FFT_N {
            let err = (re[i] * DSP_IFFT_NORM - orig[i]).abs();
            assert!(err < 1e-4, "bin {i}: err={err}");
        }
    }

    #[test]
    fn fft_and_64part_conv_scalar_vs_avx2_fma_equivalent() {
        let mut re_s = [0.0f32; DSP_FFT_N];
        let mut im_s = [0.0f32; DSP_FFT_N];
        for i in 0..DSP_FFT_N {
            re_s[i] = ((i as f32) * 0.037).sin() - 0.35 * ((i as f32) * 0.19).cos();
            im_s[i] = 0.25 * ((i as f32) * 0.11).sin();
        }
        let mut re_v = re_s;
        let mut im_v = im_s;
        fft_2048_soa_scalar(&mut re_s, &mut im_s, false);
        fft_2048_soa(&mut re_v, &mut im_v, false);
        let mut max_fft_err = 0.0f32;
        for i in 0..DSP_FFT_N {
            max_fft_err = max_fft_err
                .max((re_s[i] - re_v[i]).abs())
                .max((im_s[i] - im_v[i]).abs());
        }
        assert!(max_fft_err < 1e-3, "FFT scalar vs SIMD max_err={max_fft_err}");

        // 64-partition (1.36s @ 48 kHz) realistic decaying reverb IR comparison.
        let mut chunks = Vec::with_capacity(63);
        for p in 0..63usize {
            let mut chunk = [0.0f32; DSP_BLOCK_FRAMES];
            let decay = (-0.06f32 * (p as f32)).exp();
            for i in 0..DSP_BLOCK_FRAMES {
                let x = ((p * 1024 + i) as f32) * 0.12345;
                chunk[i] = decay * (x.sin() * 0.015 + (x * 1.7).cos() * 0.008);
            }
            chunks.push(chunk);
        }
        let ir = encode_sliding_ir(&chunks);
        let mut conv_s = PartConvChannel::from_ir_slice(&ir).unwrap();
        let mut conv_v = PartConvChannel::from_ir_slice(&ir).unwrap();
        let mut max_conv_err = 0.0f32;
        for blk in 0..8usize {
            let mut inp = [0.0f32; DSP_BLOCK_FRAMES];
            for i in 0..DSP_BLOCK_FRAMES {
                inp[i] = (((blk * 1024 + i) as f32) * 0.091).sin() * 0.6;
            }
            let mut out_s = [0.0f32; DSP_BLOCK_FRAMES];
            let mut out_v = [0.0f32; DSP_BLOCK_FRAMES];
            conv_s.process_block_impl(&inp, &mut out_s, [0.4, 0.8], false);
            conv_v.process_block_impl(&inp, &mut out_v, [0.4, 0.8], have_avx2_fma());
            for i in 0..DSP_BLOCK_FRAMES {
                max_conv_err = max_conv_err.max((out_s[i] - out_v[i]).abs());
            }
        }
        assert!(
            max_conv_err < 1e-4,
            "64-part conv scalar vs SIMD max_err={max_conv_err}"
        );
    }

    #[test]
    fn async_dsp_pool_fifo_and_deactivate_drain() {
        let mut h = [0.0f32; DSP_BLOCK_FRAMES];
        h[0] = 0.5;
        h[1] = 0.5;
        let ir = encode_sliding_ir(&[h]);

        // Create 4 concurrent streams directly (bypassing RAGE global counter write).
        let mut streams = Vec::new();
        for _ in 0..4 {
            let conv = build_conv_channels(
                DSP_KIND_CONVOLUTION,
                0,
                DSP_BLOCK_FRAMES,
                2,
                ir.len(),
                ir.as_ptr(),
            );
            let s = Box::into_raw(Box::new(PcDspStream {
                engine: std::ptr::null_mut(),
                kind: DSP_KIND_CONVOLUTION,
                frames: DSP_BLOCK_FRAMES,
                channels: 2,
                conv: Mutex::new(conv),
                queue: Mutex::new(DspStreamQueue {
                    jobs: VecDeque::with_capacity(8),
                    free_bufs: Vec::with_capacity(8),
                    queued_or_running: false,
                    closing: false,
                }),
                status: Box::new(PcDspStatus {
                    submitted: AtomicU32::new(0),
                    completed: AtomicU32::new(0),
                    reserved: AtomicU32::new(0),
                    result: AtomicI32::new(S_OK),
                }),
            }));
            streams.push(s);
        }

        // Submit 6 consecutive blocks to each stream concurrently (like RAGE 0x043b3a20),
        // keeping distinct output slots per block until the final ticket completes.
        let mut outputs: Vec<Vec<Vec<f32>>> = (0..4)
            .map(|_| (0..6).map(|_| vec![0.0f32; DSP_BLOCK_FRAMES * 2]).collect())
            .collect();
        let mut last_tickets = [0u32; 4];

        for b in 0..6usize {
            let mut inp = vec![0.0f32; DSP_BLOCK_FRAMES * 2];
            inp[16 + b] = 1.0;
            inp[DSP_BLOCK_FRAMES + 32 + b] = -1.0;
            for (si, &sp) in streams.iter().enumerate() {
                let cmd = DspCommand {
                    gains: [1.0, 1.0],
                    input: inp.as_ptr(),
                    output: outputs[si][b].as_mut_ptr(),
                    _reserved: 0,
                };
                let mut t = 0u32;
                let ok = unsafe {
                    gta6_pc_dsp_submit((&cmd as *const DspCommand).cast(), sp, &mut t)
                };
                assert_eq!(ok, 1);
                assert_eq!(t, (b + 1) as u32);
                last_tickets[si] = t;
            }
        }

        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        for (si, &sp) in streams.iter().enumerate() {
            let st = unsafe { &*(*sp).status };
            while st.completed.load(Ordering::Acquire) != last_tickets[si] {
                assert!(Instant::now() < deadline, "stream {si} async DSP timeout");
                std::thread::yield_now();
            }
            assert_eq!(st.result.load(Ordering::Relaxed), S_OK);
            for b in 0..6usize {
                let out = &outputs[si][b];
                assert!(
                    (out[16 + b] - 0.5).abs() < 1e-4 && (out[17 + b] - 0.5).abs() < 1e-4,
                    "stream {si} block {b} L mismatch"
                );
                assert!(
                    (out[DSP_BLOCK_FRAMES + 32 + b] + 0.5).abs() < 1e-4,
                    "stream {si} block {b} R mismatch"
                );
            }
        }

        // Submit extra in-flight work then immediately deactivate -> must drain cleanly without UAF.
        let inp = vec![0.25f32; DSP_BLOCK_FRAMES * 2];
        let mut scratch_out = vec![0.0f32; DSP_BLOCK_FRAMES * 2];
        for &sp in &streams {
            let cmd = DspCommand {
                gains: [1.0, 1.0],
                input: inp.as_ptr(),
                output: scratch_out.as_mut_ptr(),
                _reserved: 0,
            };
            let mut t = 0u32;
            let _ = unsafe { gta6_pc_dsp_submit((&cmd as *const DspCommand).cast(), sp, &mut t) };
            let hr = unsafe { gta6_pc_dsp_deactivate(sp) };
            assert_eq!(hr, S_OK);
        }
    }

    #[test]
    fn convolution_unit_impulse_exact_across_block_boundary() {
        // Nyquist-free 2-tap pulses: h[0..2] = [0.5, 0.5], h[18..20] = [-0.25, -0.25].
        // (1024-bin packed spectra omit bin 1024 = 24 kHz Nyquist, which is 0 for audio signals.)
        let mut h = [0.0f32; DSP_BLOCK_FRAMES];
        h[0] = 0.5;
        h[1] = 0.5;
        h[18] = -0.25;
        h[19] = -0.25;
        let ir = encode_sliding_ir(&[h]);
        let mut conv = PartConvChannel::from_ir_slice(&ir).expect("valid 2-part sliding IR");
        assert_eq!(conv.num_parts, 2);

        // Impulse at end of block 0 (index 1020) so tap +18..+19 lands in block 1 at indices 14..15.
        let mut blk0 = [0.0f32; DSP_BLOCK_FRAMES];
        blk0[1020] = 1.0;
        let blk1 = [0.0f32; DSP_BLOCK_FRAMES];
        let mut out0 = [0.0f32; DSP_BLOCK_FRAMES];
        let mut out1 = [0.0f32; DSP_BLOCK_FRAMES];

        conv.process_block(&blk0, &mut out0, [1.0, 1.0]);
        conv.process_block(&blk1, &mut out1, [1.0, 1.0]);

        for i in 0..DSP_BLOCK_FRAMES {
            let exp0 = if i == 1020 || i == 1021 { 0.5 } else { 0.0 };
            assert!(
                (out0[i] - exp0).abs() < 1e-4,
                "blk0[{i}]: got {} expected {exp0}",
                out0[i]
            );
            let exp1 = if i == 14 || i == 15 { -0.25 } else { 0.0 };
            assert!(
                (out1[i] - exp1).abs() < 1e-4,
                "blk1[{i}]: got {} expected {exp1}",
                out1[i]
            );
        }
    }

    #[test]
    fn convolution_multi_partition_and_sentinel() {
        let z = [0.0f32; DSP_BLOCK_FRAMES];
        let mut h1 = [0.0f32; DSP_BLOCK_FRAMES];
        h1[7] = 0.375; // Nyquist-free pair delayed by 1024 + 7..8 samples
        h1[8] = 0.375;
        let mut ir = encode_sliding_ir(&[z, h1]);
        let mut sentinel_part = vec![0.0f32; DSP_FFT_N];
        sentinel_part[0] = f32::from_bits(DSP_IR_SENTINEL_BITS);
        ir.extend_from_slice(&sentinel_part);

        let mut conv = PartConvChannel::from_ir_slice(&ir).expect("3 sliding parts + sentinel");
        assert_eq!(conv.num_parts, 3);

        let mut imp = [0.0f32; DSP_BLOCK_FRAMES];
        imp[10] = 1.0;
        let mut out0 = [0.0f32; DSP_BLOCK_FRAMES];
        let mut out1 = [0.0f32; DSP_BLOCK_FRAMES];
        conv.process_block(&imp, &mut out0, [1.0, 1.0]);
        conv.process_block(&z, &mut out1, [1.0, 1.0]);

        assert!(out0.iter().all(|&v| v.abs() < 1e-4));
        for i in 0..DSP_BLOCK_FRAMES {
            let exp = if i == 17 || i == 18 { 0.375 } else { 0.0 };
            assert!(
                (out1[i] - exp).abs() < 1e-4,
                "blk1[{i}]: got {} expected {exp}",
                out1[i]
            );
        }
    }

    #[test]
    fn convolution_gain_ramp_and_planar_stereo() {
        let mut h_l = [0.0f32; DSP_BLOCK_FRAMES];
        let mut h_r = [0.0f32; DSP_BLOCK_FRAMES];
        h_l[0] = 1.0;
        h_r[0] = 0.5;
        let mut ir = encode_sliding_ir(&[h_l]);
        ir.extend_from_slice(&encode_sliding_ir(&[h_r]));

        let mut convs = build_conv_channels(
            DSP_KIND_CONVOLUTION,
            2 | DSP_OPT_STEREO_IR,
            DSP_BLOCK_FRAMES,
            2,
            ir.len(),
            ir.as_ptr(),
        );
        let inp_l = [1.0f32; DSP_BLOCK_FRAMES];
        let inp_r = [1.0f32; DSP_BLOCK_FRAMES];
        let mut out_l = [0.0f32; DSP_BLOCK_FRAMES];
        let mut out_r = [0.0f32; DSP_BLOCK_FRAMES];

        convs[0].as_mut().unwrap().process_block(&inp_l, &mut out_l, [0.0, 1.0]);
        convs[1].as_mut().unwrap().process_block(&inp_r, &mut out_r, [0.0, 1.0]);

        // Linear ramp from 0.0 to 1.0 across 1024 samples; right IR has 0.5 amplitude.
        assert!((out_l[0] - 0.0).abs() < 1e-4);
        assert!((out_l[512] - 0.5).abs() < 1e-3);
        assert!((out_r[512] - 0.25).abs() < 1e-3);
    }

    #[test]
    fn unsupported_kind_returns_none_and_outputs_silence() {
        let convs = build_conv_channels(2, 0, DSP_BLOCK_FRAMES, 1, 0, std::ptr::null());
        assert!(convs[0].is_none() && convs[1].is_none());
    }

    #[test]
    fn convolution_sliding_ir_phone_earpiece_exact_and_zero_boundary_step() {
        // BUG #22 regression: live phone earpiece IR (`ir_s30_n40960`, 594-sample impulse with
        // peak +0.93 at tap 31, encoded as 2 active sliding partitions `[0, h0]` & `[h0, 0]` +
        // 17 trailing zero partitions + `0xFFFF_ACE1` sentinel).
        let mut h0 = [0.0f32; DSP_BLOCK_FRAMES];
        for i in 0..594usize {
            let d = (i as f32) - 31.0;
            let env = if i < 31 {
                ((i as f32) / 31.0).powi(3) * 0.25
            } else {
                (-d / 48.0).exp() * (d * 0.27).cos()
            };
            h0[i] = env * 0.93;
        }
        // Smooth high-frequency rolloff so 24 kHz Nyquist bin is ~0 (matching real 48 kHz audio).
        for i in (1..594).rev() {
            h0[i] = 0.5 * (h0[i] + h0[i - 1]);
        }
        let mut ir = encode_sliding_ir(&[h0]);
        ir.resize(19 * DSP_FFT_N, 0.0);
        let mut sentinel_part = vec![0.0f32; DSP_FFT_N];
        sentinel_part[0] = f32::from_bits(DSP_IR_SENTINEL_BITS);
        ir.extend_from_slice(&sentinel_part);
        assert_eq!(ir.len(), 40_960);

        let mut conv = PartConvChannel::from_ir_slice(&ir).expect("valid phone IR");
        // Trailing all-zero partitions 2..19 must be trimmed while preserving exact output.
        assert_eq!(conv.num_parts, 2);

        const BLOCKS: usize = 16;
        let total = BLOCKS * DSP_BLOCK_FRAMES;
        let mut x = vec![0.0f32; total];
        for n in 0..total {
            let t = (n as f32) / 48_000.0;
            let env = 0.5 + 0.5 * (2.0 * std::f32::consts::PI * 3.5 * t).sin();
            x[n] = env
                * (0.45 * (2.0 * std::f32::consts::PI * 180.0 * t).sin()
                    + 0.30 * (2.0 * std::f32::consts::PI * 620.0 * t).sin()
                    + 0.15 * (2.0 * std::f32::consts::PI * 1450.0 * t).cos());
        }

        let mut y = vec![0.0f32; total];
        for b in 0..BLOCKS {
            let s = b * DSP_BLOCK_FRAMES;
            conv.process_block(
                &x[s..s + DSP_BLOCK_FRAMES],
                &mut y[s..s + DSP_BLOCK_FRAMES],
                [1.0, 1.0],
            );
        }

        // Exact direct time-domain linear convolution check across all 16,384 samples.
        let mut max_err = 0.0f32;
        for n in 0..total {
            let mut acc = 0.0f64;
            let m_end = (n + 1).min(594);
            for m in 0..m_end {
                acc += (x[n - m] as f64) * (h0[m] as f64);
            }
            let err = (y[n] - acc as f32).abs();
            if err > max_err {
                max_err = err;
            }
        }
        assert!(
            max_err < 5e-4,
            "phone earpiece sliding-partition conv drifted from linear conv: max_err={max_err}"
        );

        // Verify zero 1024-sample block-boundary step discontinuity (old buggy code gave ~5.3x).
        let mut b_jump = 0.0f64;
        for b in 1..BLOCKS {
            let i = b * DSP_BLOCK_FRAMES;
            b_jump += (y[i] - y[i - 1]).abs() as f64;
        }
        b_jump /= (BLOCKS - 1) as f64;
        let mut int_diff = 0.0f64;
        let mut int_n = 0usize;
        for b in 1..BLOCKS {
            let base = b * DSP_BLOCK_FRAMES;
            for k in 1..DSP_BLOCK_FRAMES {
                int_diff += (y[base + k] - y[base + k - 1]).abs() as f64;
                int_n += 1;
            }
        }
        int_diff /= int_n as f64;
        let ratio = b_jump / int_diff;
        assert!(
            ratio < 1.35,
            "1024-sample boundary jump ratio too high: {ratio:.2}x (b_jump={b_jump:.6}, int_diff={int_diff:.6})"
        );
    }

    #[test]
    fn convolution_sliding_ir_multi_partition_matches_time_domain() {
        // 5-chunk (5120-sample) multi-partition IR like `ir_s18`/`ir_s19` -> 6 sliding pairs.
        let mut chunks = [[0.0f32; DSP_BLOCK_FRAMES]; 5];
        let mut h_full = vec![0.0f32; 5 * DSP_BLOCK_FRAMES];
        for p in 0..5usize {
            let decay = (-0.8f32 * (p as f32)).exp();
            for i in 0..DSP_BLOCK_FRAMES {
                let idx = p * DSP_BLOCK_FRAMES + i;
                let v = decay * 0.04 * ((idx as f32) * 0.053).sin();
                chunks[p][i] = v;
                h_full[idx] = v;
            }
        }
        // Smooth adjacent pairs to keep 24 kHz Nyquist near zero.
        for i in (1..h_full.len()).rev() {
            let avg = 0.5 * (h_full[i] + h_full[i - 1]);
            h_full[i] = avg;
            chunks[i / DSP_BLOCK_FRAMES][i % DSP_BLOCK_FRAMES] = avg;
        }
        let ir = encode_sliding_ir(&chunks);
        let mut conv = PartConvChannel::from_ir_slice(&ir).expect("valid 6-part sliding IR");
        assert_eq!(conv.num_parts, 6);

        const BLOCKS: usize = 10;
        let total = BLOCKS * DSP_BLOCK_FRAMES;
        let mut x = vec![0.0f32; total];
        for n in 0..total {
            x[n] = 0.5 * ((n as f32) * 0.041).sin() + 0.3 * ((n as f32) * 0.113).cos();
        }
        let mut y = vec![0.0f32; total];
        for b in 0..BLOCKS {
            let s = b * DSP_BLOCK_FRAMES;
            conv.process_block(
                &x[s..s + DSP_BLOCK_FRAMES],
                &mut y[s..s + DSP_BLOCK_FRAMES],
                [1.0, 1.0],
            );
        }
        let mut max_err = 0.0f32;
        for n in 0..total {
            let mut acc = 0.0f64;
            let m_end = (n + 1).min(h_full.len());
            for m in 0..m_end {
                acc += (x[n - m] as f64) * (h_full[m] as f64);
            }
            max_err = max_err.max((y[n] - acc as f32).abs());
        }
        assert!(
            max_err < 5e-4,
            "6-part sliding-partition conv drifted from linear conv: max_err={max_err}"
        );
    }

    #[test]
    fn affinity_mask_clamping_preserves_breadth_on_all_cpu_counts() {
        // Default PC mode: multi-thread Xbox pool masks expand across PC cores EXCEPT:
        // - the single logical CPU reserved for the `TIME_CRITICAL` audio mixer (`0x2000` on >=14T,
        //   highest bit on 4..13T), AND
        // - physical Core 0 SMT pair (`0x0003`, Main Thread) on >= 14T CPUs (unless explicitly 0x0003).
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x0fff, false), 0x07ff); // 12T: audio only (reclaim Core 0)
        assert_eq!(clamp_affinity_mask_impl(0x1f00, 0x0fff, false), 0x07ff);
        assert_eq!(clamp_affinity_mask_impl(0x00ff, 0x0fff, false), 0x07ff);
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0xffff, false), 0xdffc); // 16T: audio + Core 0 reserved
        assert_eq!(clamp_affinity_mask_impl(0x1f00, 0xffff, false), 0xdffc);
        assert_eq!(clamp_affinity_mask_impl(0x00ff, 0xffff, false), 0xdffc);
        assert_eq!(clamp_affinity_mask_impl(0x3fff, 0xffff, false), 0xdffc);
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x00ff, false), 0x007f); // 8T: audio only
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x003f, false), 0x001f); // 6T: audio only
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x000f, false), 0x0007); // 4T: audio only
        assert_eq!(clamp_affinity_mask_impl(0x0003, 0xffff, false), 0x0003); // explicit Core 0 pair preserved
        assert_eq!(clamp_affinity_mask_impl(0x0003, 0x0003, false), 0x0003); // <4 threads untouched
        // Audio mixer pin never overlaps worker pools; Core 0 reserved on >=14T.
        let audio_16t = clamp_affinity_mask_impl(0x2000, 0xffff, false);
        assert_eq!(audio_16t, 0x2000);
        assert_eq!(audio_16t & clamp_affinity_mask_impl(0x3fff, 0xffff, false), 0);
        assert_eq!(0x0003 & clamp_affinity_mask_impl(0x3fff, 0xffff, false), 0);
        let audio_12t = clamp_affinity_mask_impl(0x2000, 0x0fff, false);
        assert_eq!(audio_12t, 0x0800);
        assert_eq!(audio_12t & clamp_affinity_mask_impl(0x3f00, 0x0fff, false), 0);
        assert_eq!(clamp_affinity_mask_impl(0x0001, 0x00ff, false), 0x0001);
        // Legacy Xbox clamp diagnostic mode (`GTA6_XBOX_AFFINITY=1`):
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x0fff, true), 0x0fc0);
        assert_eq!(clamp_affinity_mask_impl(0x1f00, 0x0fff, true), 0x0f80);
        assert_eq!(clamp_affinity_mask_impl(0x00ff, 0x0fff, true), 0x00ff);
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x00ff, true), 0x00fc);
        assert_eq!(clamp_affinity_mask_impl(0x1f00, 0x00ff, true), 0x00f8);
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x003f, true), 0x003f);
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0x000f, true), 0x000f);
        assert_eq!(clamp_affinity_mask_impl(0x3f00, 0xffff, true), 0x3f00);
        assert_eq!(clamp_affinity_mask_impl(0x1f00, 0xff_ffff, true), 0x1f00);
    }

    #[test]
    fn mixer_pacer_bresenham_cadence_and_catchup_cap() {
        // Simulate 10 MHz QPC with +0.5 ms random timer overshoot per tick over 1875 ticks (10s).
        let freq = 10_000_000i64;
        let mut p = MixerPacer::new(freq, std::ptr::null_mut(), true);
        let mut sim_qpc = 100_000_000i64;
        let t0 = sim_qpc;
        for i in 0..1875u64 {
            let start = sim_qpc;
            let work = 12_000 + ((i % 7) as i64) * 2_000; // 1.2..2.4 ms work
            let after_work = start + work;
            let (wait_100ns, clamped) = p.compute_wait_100ns(true, start, after_work);
            assert!(!clamped);
            let overshoot = if wait_100ns >= 2_500 {
                wait_100ns + 5_000 // +0.5 ms OS timer overshoot
            } else {
                0
            };
            sim_qpc = after_work + overshoot;
        }
        let elapsed_s = ((sim_qpc - t0) as f64) / (freq as f64);
        let rate = (1875.0 / elapsed_s) / 187.5;
        assert!(
            (rate - 1.0005).abs() < 0.002,
            "expected ~1.0005x cadence despite +0.5ms timer jitter, got {rate:.5}x"
        );

        // Verify catch-up lag cap after a 200 ms pause (must clamp once and not burst 37 ticks).
        let pause_start = sim_qpc + 2_000_000; // +200 ms stall
        let (wait_after_stall, clamped) = p.compute_wait_100ns(true, pause_start, pause_start + 10_000);
        assert_eq!(wait_after_stall, 0);
        assert!(clamped, "200ms stall should clamp catch-up lag");

        // Verify ring-full (`did_tick == false`) resets deadline cleanly.
        let (backoff, c2) = p.compute_wait_100ns(false, pause_start + 20_000, pause_start + 20_000);
        assert_eq!(backoff, 5_000);
        assert!(!c2);
        assert_eq!(p.next_deadline, 0);
    }

    #[test]
    fn async_opus_pool_state_4_to_5_and_nonblocking_retire() {
        let sidx = 511usize;
        drain_opus_slot_blocking(sidx);
        let _ = retire_opus_slot(sidx, OpusStreamInst::new(1));

        // Simulate RAGE 12-byte entry: [state=4, out_bytes=0, work_slot=0]
        #[repr(C)]
        struct FakeEntry {
            state: AtomicU32,
            out_bytes: u32,
            work_slot: i32,
        }
        let mut entry = FakeEntry {
            state: AtomicU32::new(4),
            out_bytes: 0,
            work_slot: 0,
        };
        let mut out_buf = vec![0.0f32; 960];
        let pool = opus_worker_pool();
        let slot = &opus_streams()[sidx];
        {
            let mut ready = pool.ready.lock();
            let mut ctrl = slot.ctrl.lock();
            let epoch = ctrl.epoch;
            ctrl.pending = Some(OpusJob {
                pkt: OpusPktBuf::from_slice(&[0xFC, 0xFF, 0xFE]), // minimal valid Opus CELT 20ms silent packet
                entry_base: (&mut entry as *mut FakeEntry) as usize,
                out_ptr: out_buf.as_mut_ptr() as usize,
                first_frame: 0,
                max_out_bytes: 0xF00,
                deinterleaved: true,
                epoch,
                submit_t: None,
            });
            ctrl.current_active = true;
            ready.push_back((sidx, epoch));
            pool.work_cv.notify_one();
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while entry.state.load(Ordering::Acquire) != 5 {
            assert!(Instant::now() < deadline, "async Opus worker timeout");
            std::thread::yield_now();
        }
        assert!(entry.out_bytes > 0, "expected decoded Opus PCM bytes > 0");

        // Non-blocking retirement test: hold the old decoder lock so the worker is guaranteed
        // in-flight mid-decode, retire + reopen the slot immediately (must not block!), and
        // verify the stale job NEVER writes to `stale_out` or transitions `stale_entry` 4 -> 5,
        // while a new job on the reopened slot completes cleanly.
        let old_inst = slot.ctrl.lock().inst.clone().unwrap();
        let hold_dec = old_inst.dec.lock();
        let mut stale_entry = FakeEntry {
            state: AtomicU32::new(4),
            out_bytes: 0xDEAD_BEEF,
            work_slot: 0,
        };
        let mut stale_out = vec![42.0f32; 960];
        {
            let mut ready = pool.ready.lock();
            let mut ctrl = slot.ctrl.lock();
            let epoch = ctrl.epoch;
            ctrl.pending = Some(OpusJob {
                pkt: OpusPktBuf::from_slice(&[0xFC, 0xFF, 0xFE]),
                entry_base: (&mut stale_entry as *mut FakeEntry) as usize,
                out_ptr: stale_out.as_mut_ptr() as usize,
                first_frame: 0,
                max_out_bytes: 0xF00,
                deinterleaved: true,
                epoch,
                submit_t: None,
            });
            ctrl.current_active = true;
            ready.push_back((sidx, epoch));
            pool.work_cv.notify_one();
        }
        // Wait until worker has popped the stale job (`total_active == 1`) and is blocked on `hold_dec`.
        let pop_deadline = Instant::now() + std::time::Duration::from_secs(2);
        while slot.ctrl.lock().total_active == 0 {
            assert!(Instant::now() < pop_deadline, "worker did not pick up stale job");
            std::thread::yield_now();
        }
        // Retire & reopen slot non-blockingly while `hold_dec` is STILL HELD!
        let t_retire = Instant::now();
        assert!(retire_opus_slot(sidx, OpusStreamInst::new(1)));
        assert!(
            t_retire.elapsed() < std::time::Duration::from_millis(50),
            "retire_opus_slot must not block on in-flight decoder"
        );
        // Submit a fresh job on the reopened stream while the old job is STILL held!
        let mut fresh_entry = FakeEntry {
            state: AtomicU32::new(4),
            out_bytes: 0,
            work_slot: 1,
        };
        let mut fresh_out = vec![-1.0f32; 960];
        {
            let mut ready = pool.ready.lock();
            let mut ctrl = slot.ctrl.lock();
            let epoch = ctrl.epoch;
            ctrl.pending = Some(OpusJob {
                pkt: OpusPktBuf::from_slice(&[0xFC, 0xFF, 0xFE]),
                entry_base: (&mut fresh_entry as *mut FakeEntry) as usize,
                out_ptr: fresh_out.as_mut_ptr() as usize,
                first_frame: 0,
                max_out_bytes: 0xF00,
                deinterleaved: true,
                epoch,
                submit_t: None,
            });
            ctrl.current_active = true;
            ready.push_back((sidx, epoch));
            pool.work_cv.notify_one();
        }
        let fresh_deadline = Instant::now() + std::time::Duration::from_secs(2);
        while fresh_entry.state.load(Ordering::Acquire) != 5 {
            assert!(Instant::now() < fresh_deadline, "reopened Opus stream timeout");
            std::thread::yield_now();
        }
        assert!(fresh_entry.out_bytes > 0);
        // Now release old decoder and drain; stale entry & stale buffer must remain untouched.
        drop(hold_dec);
        drop(old_inst);
        drain_opus_slot_blocking(sidx);
        assert_eq!(stale_entry.state.load(Ordering::Acquire), 4);
        assert_eq!(stale_entry.out_bytes, 0xDEAD_BEEF);
        assert!(stale_out.iter().all(|&v| v == 42.0));
    }

    #[test]
    fn spatial_fill_p1_and_p2_decision_matches_rage_jae() {
        unsafe {
            assert_eq!(gta6_pc_diag_spatial_fill(480, 1920), 1); // 1920 >= 1920 -> skip
            assert_eq!(gta6_pc_diag_spatial_fill(480, 1924), 0); // 1920 < 1924 -> fill
            assert_eq!(gta6_pc_diag_spatial_fill(480, 12288), 0);
            assert_eq!(gta6_pc_diag_spatial_fill_p2(480, 1920), 1);
            assert_eq!(gta6_pc_diag_spatial_fill_p2(480, 1924), 0);
            assert_eq!(gta6_pc_diag_spatial_fill_p2(480, 12288), 0);
        }
    }

    /// Faithful in-memory model of RAGE's `OpusManager` (`0x09ae8960`) matching the disassembled
    /// `SetState (0x04eaa940)`, `PurgeQueues (0x04eaa9b0)`, `ReleaseStream (0x04eaa970)`,
    /// `FreeWorkSlot (0x04e64eb0)`, `AllocStreamIdx (0x04ee9990)`, `AllocWorkSlot (0x04f20a60)`,
    /// and `PumpQueue (0x04f20990)` semantics.
    struct SimRageOpus {
        stream_free_stack: Vec<i32>,
        work_slot_free_stack: Vec<i32>,
        free_work_slots: u32,
        queue_a: Vec<i32>,
        queue_b: Vec<i32>,
        state: [u32; RAGE_OPUS_STREAMS],
        work_slot: [i32; RAGE_OPUS_STREAMS],
        trace: Vec<(&'static str, i32, u32)>,
    }

    static SIM_RAGE_OPUS: Mutex<Option<SimRageOpus>> = Mutex::new(None);
    static SIM_TEST_LOCK: Mutex<()> = Mutex::new(());

    impl SimRageOpus {
        fn new() -> Self {
            Self {
                stream_free_stack: (0..RAGE_OPUS_STREAMS as i32).rev().collect(),
                work_slot_free_stack: (0..RAGE_OPUS_WORK_SLOTS as i32).rev().collect(),
                free_work_slots: RAGE_OPUS_WORK_SLOTS as u32,
                queue_a: Vec::new(),
                queue_b: Vec::new(),
                state: [0; RAGE_OPUS_STREAMS],
                work_slot: [-1; RAGE_OPUS_STREAMS],
                trace: Vec::new(),
            }
        }

        fn alloc_stream_idx(&mut self) -> i32 {
            // Mirrors `0x04ee9990`: pops LIFO stream_idx, sets state=1, does NOT reset work_slot!
            let Some(sidx) = self.stream_free_stack.pop() else {
                return -1;
            };
            self.set_state(sidx, 1);
            sidx
        }

        fn purge_queues(&mut self, sidx: i32) {
            self.trace.push(("purge", sidx, 0));
            self.queue_a.retain(|&x| x != sidx);
            self.queue_b.retain(|&x| x != sidx);
        }

        fn set_state(&mut self, sidx: i32, new_state: u32) {
            self.trace.push(("set_state", sidx, new_state));
            self.state[sidx as usize] = new_state;
            if (new_state & !1) == 2 {
                self.purge_queues(sidx);
            }
        }

        fn free_work_slot(&mut self, sidx: i32) {
            self.trace.push(("free_ws", sidx, 0));
            if sidx < 0 {
                return;
            }
            let ws = self.work_slot[sidx as usize];
            if ws >= 0 {
                self.work_slot_free_stack.push(ws);
                self.work_slot[sidx as usize] = -1;
                self.free_work_slots += 1;
            }
        }

        fn release_stream(&mut self, sidx: i32) {
            self.trace.push(("rel_stream", sidx, 0));
            if sidx < 0 {
                return;
            }
            self.free_work_slot(sidx);
            self.set_state(sidx, 0);
            self.stream_free_stack.push(sidx);
        }

        fn alloc_work_slot(&mut self, sidx: i32) -> bool {
            // Mirrors `0x04f20a60`: does NOT check `state`! Only checks `work_slot == -1`.
            let i = sidx as usize;
            if self.work_slot[i] != -1 {
                return false;
            }
            let Some(ws) = self.work_slot_free_stack.pop() else {
                self.work_slot[i] = -1;
                return false;
            };
            self.work_slot[i] = ws;
            if self.free_work_slots > 0 {
                self.free_work_slots -= 1;
            }
            true
        }

        /// Mirrors `0x04f20990`: pumps head-to-tail, immediately stops on first `alloc_work_slot` failure.
        /// Returns list of pumped `stream_idx` values.
        fn pump_queue(q: &mut Vec<i32>, sim: &mut Self) -> Vec<i32> {
            let mut pumped = Vec::new();
            let mut idx = 0usize;
            while idx < q.len() {
                let sidx = q[idx];
                if !sim.alloc_work_slot(sidx) {
                    break;
                }
                pumped.push(sidx);
                idx += 1;
            }
            q.drain(0..idx);
            pumped
        }

        /// Simulates worker completion + `ConsumeDecodedOpus (0x04e64b10)`:
        /// Only streams with `state == 4` (active) transition 4->5 and free their work_slot;
        /// closed streams (`state == 0`) drop silently and leak their work_slot (BUG #6).
        fn simulate_decode_and_consume(&mut self, sidx: i32) {
            let i = sidx as usize;
            if self.state[i] == 4 {
                self.state[i] = 5;
                // ConsumeDecodedOpus: SetState(4), FreeWorkSlot
                self.set_state(sidx, 4);
                self.free_work_slot(sidx);
            }
        }
    }

    unsafe extern "C" fn sim_set_state(sidx: i32, st: u32) {
        SIM_RAGE_OPUS.lock().as_mut().unwrap().set_state(sidx, st);
    }
    unsafe extern "C" fn sim_free_slot(sidx: i32) {
        SIM_RAGE_OPUS.lock().as_mut().unwrap().free_work_slot(sidx);
    }
    unsafe extern "C" fn sim_rel_stream(sidx: i32) {
        SIM_RAGE_OPUS.lock().as_mut().unwrap().release_stream(sidx);
    }
    unsafe extern "C" fn sim_purge_queues(sidx: i32) {
        SIM_RAGE_OPUS.lock().as_mut().unwrap().purge_queues(sidx);
    }

    #[test]
    fn opus_close_reset_open_prevent_bug6_queue_head_deadlock() {
        let _guard = SIM_TEST_LOCK.lock();

        // 1. Reproduce pre-fix BUG #6: closing without `SetState(sidx, 3)` leaves stale req in Queue A,
        //    which leaks a work_slot onto closed slot S and permanently deadlocks Queue A on reuse.
        {
            let mut sim = SimRageOpus::new();
            let s = sim.alloc_stream_idx();
            sim.set_state(s, 4);
            sim.queue_a.push(s);
            // Pre-fix bug: call `release_stream` directly without `set_state(s, 3)`.
            sim.release_stream(s);
            assert_eq!(sim.queue_a, vec![s], "stale request remained in Queue A");
            // Next mixer tick pumps stale request -> allocates real work_slot to closed stream S!
            let mut qa = std::mem::take(&mut sim.queue_a);
            let pumped = SimRageOpus::pump_queue(&mut qa, &mut sim);
            sim.queue_a = qa;
            assert_eq!(pumped, vec![s]);
            sim.simulate_decode_and_consume(s); // dropped because state==0 -> work_slot leaked!
            assert!(sim.work_slot[s as usize] >= 0, "work_slot leaked on closed S");
            assert_eq!(sim.free_work_slots, 127);
            // New sound immediately reuses S from LIFO stack (`0x04ee9990` doesn't clear work_slot).
            let s_new = sim.alloc_stream_idx();
            assert_eq!(s_new, s);
            sim.set_state(s_new, 4);
            let s_other = sim.alloc_stream_idx();
            sim.set_state(s_other, 4);
            sim.queue_a.push(s_new);
            sim.queue_a.push(s_other);
            let mut qa = std::mem::take(&mut sim.queue_a);
            let pumped2 = SimRageOpus::pump_queue(&mut qa, &mut sim);
            sim.queue_a = qa;
            assert!(pumped2.is_empty(), "Queue A head-of-line deadlocked!");
            assert_eq!(sim.queue_a, vec![s_new, s_other]);
        }

        // 2. Verify exact call ordering of `opus_close_rage_state` and `opus_reset_rage_state`.
        {
            *SIM_RAGE_OPUS.lock() = Some(SimRageOpus::new());
            let s = SIM_RAGE_OPUS.lock().as_mut().unwrap().alloc_stream_idx();
            SIM_RAGE_OPUS.lock().as_mut().unwrap().set_state(s, 4);
            SIM_RAGE_OPUS.lock().as_mut().unwrap().queue_a.push(s);
            SIM_RAGE_OPUS.lock().as_mut().unwrap().queue_b.push(s);
            assert!(SIM_RAGE_OPUS.lock().as_mut().unwrap().alloc_work_slot(s));
            SIM_RAGE_OPUS.lock().as_mut().unwrap().trace.clear();

            unsafe { opus_reset_rage_state(s, sim_set_state, sim_free_slot) };
            {
                let sim = SIM_RAGE_OPUS.lock();
                let sim = sim.as_ref().unwrap();
                assert_eq!(
                    sim.trace,
                    vec![
                        ("set_state", s, 2),
                        ("purge", s, 0),
                        ("free_ws", s, 0),
                        ("set_state", s, 4),
                    ]
                );
                assert_eq!(sim.state[s as usize], 4);
                assert_eq!(sim.work_slot[s as usize], -1);
                assert!(sim.queue_a.is_empty() && sim.queue_b.is_empty());
                assert_eq!(sim.free_work_slots, RAGE_OPUS_WORK_SLOTS as u32);
            }

            // Now enqueue in both queues and close via `opus_close_rage_state`.
            {
                let mut sim = SIM_RAGE_OPUS.lock();
                let sim = sim.as_mut().unwrap();
                sim.queue_a.push(s);
                sim.queue_b.push(s);
                assert!(sim.alloc_work_slot(s));
                sim.trace.clear();
            }
            unsafe { opus_close_rage_state(s, sim_set_state, sim_rel_stream) };
            {
                let sim = SIM_RAGE_OPUS.lock();
                let sim = sim.as_ref().unwrap();
                assert_eq!(
                    sim.trace,
                    vec![
                        ("set_state", s, 3),
                        ("purge", s, 0),
                        ("rel_stream", s, 0),
                        ("free_ws", s, 0),
                        ("set_state", s, 0),
                    ]
                );
                assert_eq!(sim.state[s as usize], 0);
                assert_eq!(sim.work_slot[s as usize], -1);
                assert!(sim.queue_a.is_empty() && sim.queue_b.is_empty());
                assert_eq!(sim.free_work_slots, RAGE_OPUS_WORK_SLOTS as u32);
            }
        }

        // 3. Verify `opus_open_rage_state` defensively reclaims a residual `work_slot >= 0` & stale queue entries.
        {
            let mut sim = SimRageOpus::new();
            let s = sim.alloc_stream_idx();
            // Inject residual leaked work_slot and stale queue entry on newly allocated stream `s`.
            assert!(sim.alloc_work_slot(s));
            sim.queue_a.push(s);
            sim.queue_b.push(s);
            let st_val = sim.state[s as usize];
            let ws_val = sim.work_slot[s as usize];
            *SIM_RAGE_OPUS.lock() = Some(sim);
            let reclaimed = unsafe {
                opus_open_rage_state(
                    s,
                    &st_val as *const u32,
                    &ws_val as *const i32,
                    sim_free_slot,
                    sim_purge_queues,
                    sim_set_state,
                )
            };
            assert!(reclaimed, "open_stream must detect & reclaim leaked work_slot");
            let sim = SIM_RAGE_OPUS.lock();
            let sim = sim.as_ref().unwrap();
            assert_eq!(sim.state[s as usize], 4);
            assert_eq!(sim.work_slot[s as usize], -1);
            assert!(sim.queue_a.is_empty() && sim.queue_b.is_empty());
            assert_eq!(sim.free_work_slots, RAGE_OPUS_WORK_SLOTS as u32);
        }

        // 4. Stress test: 500 high-frequency open/enqueue/reset/close/pump cycles across Queue A & B.
        {
            *SIM_RAGE_OPUS.lock() = Some(SimRageOpus::new());
            let mut active = Vec::<i32>::new();
            for step in 0..500u32 {
                // Open up to 16 concurrent streams
                if active.len() < 16 {
                    let (s, st_val, ws_val) = {
                        let mut g = SIM_RAGE_OPUS.lock();
                        let sim = g.as_mut().unwrap();
                        let s = sim.alloc_stream_idx();
                        (s, sim.state[s as usize], sim.work_slot[s as usize])
                    };
                    assert!(s >= 0);
                    let reclaimed = unsafe {
                        opus_open_rage_state(
                            s,
                            &st_val,
                            &ws_val,
                            sim_free_slot,
                            sim_purge_queues,
                            sim_set_state,
                        )
                    };
                    assert!(!reclaimed);
                    active.push(s);
                }
                // Enqueue requests into both Queue A and Queue B
                {
                    let mut g = SIM_RAGE_OPUS.lock();
                    let sim = g.as_mut().unwrap();
                    for (i, &s) in active.iter().enumerate() {
                        if (step as usize + i) % 2 == 0 {
                            sim.queue_a.push(s);
                        } else {
                            sim.queue_b.push(s);
                        }
                    }
                }
                // Reset one stream and close another BEFORE pumping (exact BUG #6 race window!)
                if active.len() >= 2 {
                    let s_rst = active[0];
                    unsafe { opus_reset_rage_state(s_rst, sim_set_state, sim_free_slot) };
                    let s_cls = active.remove(1);
                    unsafe { opus_close_rage_state(s_cls, sim_set_state, sim_rel_stream) };
                }
                // Pump Queue A & Queue B and consume all pumped decodes
                let mut g = SIM_RAGE_OPUS.lock();
                let sim = g.as_mut().unwrap();
                let mut qa = std::mem::take(&mut sim.queue_a);
                let pa = SimRageOpus::pump_queue(&mut qa, sim);
                sim.queue_a = qa;
                let mut qb = std::mem::take(&mut sim.queue_b);
                let pb = SimRageOpus::pump_queue(&mut qb, sim);
                sim.queue_b = qb;
                for s in pa.into_iter().chain(pb.into_iter()) {
                    assert_eq!(sim.state[s as usize], 4, "closed stream leaked into pump!");
                    sim.simulate_decode_and_consume(s);
                }
            }
            // Close remaining active streams and verify zero leaks / zero queue residue.
            for s in active {
                unsafe { opus_close_rage_state(s, sim_set_state, sim_rel_stream) };
            }
            let sim = SIM_RAGE_OPUS.lock();
            let sim = sim.as_ref().unwrap();
            assert_eq!(sim.free_work_slots, RAGE_OPUS_WORK_SLOTS as u32);
            assert!(sim.queue_a.is_empty() && sim.queue_b.is_empty());
            assert!(sim.work_slot.iter().all(|&ws| ws == -1));
            assert!(sim.state.iter().all(|&st| st == 0));
        }

        *SIM_RAGE_OPUS.lock() = None;
    }

    #[test]
    fn diag_opus_bss_health_detects_orphan_and_stuck_slots() {
        let mut states = [0u32; RAGE_OPUS_STREAMS];
        let mut work_slots = [-1i32; RAGE_OPUS_STREAMS];
        let mut dec_seqs = [0u64; RAGE_OPUS_STREAMS];
        let mut prev_ws = [-1i32; RAGE_OPUS_STREAMS];
        let mut prev_seq = [0u64; RAGE_OPUS_STREAMS];
        let mut prev_qa = -1i32;
        let mut prev_qb = -1i32;

        // Tick 1: stream 7 is closed (state=0) yet holds work_slot=3 (orphan);
        // stream 9 is active (state=4) holding work_slot=5; Queue A head is stream 9.
        states[7] = 0;
        work_slots[7] = 3;
        states[9] = 4;
        work_slots[9] = 5;
        let h1 = diag_eval_opus_bss_health(
            254,
            2,
            0,
            9,
            -1,
            &states,
            &work_slots,
            &dec_seqs,
            &mut prev_ws,
            &mut prev_seq,
            &mut prev_qa,
            &mut prev_qb,
        );
        assert_eq!(h1.free_work_slots, 126);
        assert_eq!(h1.bss_free_cnt, 254);
        assert_eq!(h1.busy_slots, 2);
        assert_eq!(h1.orphan_slots, 1);
        assert_eq!(h1.stuck_slots, 0);
        assert!(!h1.qa_head_stuck);

        // Tick 2: no progress on stream 7 or 9 and Queue A head is still 9 -> both stuck!
        let h2 = diag_eval_opus_bss_health(
            126,
            2,
            0,
            9,
            -1,
            &states,
            &work_slots,
            &dec_seqs,
            &mut prev_ws,
            &mut prev_seq,
            &mut prev_qa,
            &mut prev_qb,
        );
        assert_eq!(h2.orphan_slots, 1);
        assert_eq!(h2.stuck_slots, 2);
        assert!(h2.qa_head_stuck);
        assert!(!h2.qb_head_stuck);

        // Tick 3: stream 9 completes a decode (dec_seq advances) and Queue A drains.
        dec_seqs[9] = 1;
        work_slots[7] = -1;
        let h3 = diag_eval_opus_bss_health(
            127,
            0,
            0,
            -1,
            -1,
            &states,
            &work_slots,
            &dec_seqs,
            &mut prev_ws,
            &mut prev_seq,
            &mut prev_qa,
            &mut prev_qb,
        );
        assert_eq!(h3.orphan_slots, 0);
        assert_eq!(h3.stuck_slots, 0);
        assert!(!h3.qa_head_stuck);
    }
}
