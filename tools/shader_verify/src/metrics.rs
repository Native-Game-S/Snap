//! §7.4 Format-layered equivalence precision gates + EV+4 / EV+6 sRGB & amplified diff renderers.

use anyhow::{Result, bail, ensure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricDomain {
    R32Float { channels: usize },
    R16Float { channels: usize },
    R11G11B10Float,
    R9G9B9E5SharedExp,
    Unorm8 { channels: usize },
    Unorm10A2,
    Unorm16 { channels: usize },
    Snorm8 { channels: usize },
    Snorm16 { channels: usize },
    IntegerBits,
}

/// Maps DXGI_FORMAT numeric value to §7.4 precision gate domain.
pub fn classify_dxgi_format(fmt: u32) -> MetricDomain {
    match fmt {
        // R32F family
        2 | 3 => MetricDomain::R32Float { channels: 4 },       // R32G32B32A32_FLOAT / TYPELESS
        6 => MetricDomain::R32Float { channels: 3 },           // R32G32B32_FLOAT
        16 => MetricDomain::R32Float { channels: 2 },          // R32G32_FLOAT
        41 | 40 => MetricDomain::R32Float { channels: 1 },     // R32_FLOAT / D32_FLOAT
        // R16F family
        10 => MetricDomain::R16Float { channels: 4 },          // R16G16B16A16_FLOAT
        34 => MetricDomain::R16Float { channels: 2 },          // R16G16_FLOAT
        54 => MetricDomain::R16Float { channels: 1 },          // R16_FLOAT
        // R11G11B10F
        26 => MetricDomain::R11G11B10Float,
        // R9G9B9E5_SHAREDEXP
        67 => MetricDomain::R9G9B9E5SharedExp,
        // UNORM8 / sRGB
        28 | 29 | 87 | 91 => MetricDomain::Unorm8 { channels: 4 }, // R8G8B8A8 / B8G8R8A8 UNORM
        49 => MetricDomain::Unorm8 { channels: 2 },            // R8G8_UNORM
        61 => MetricDomain::Unorm8 { channels: 1 },            // R8_UNORM
        // UNORM10
        24 => MetricDomain::Unorm10A2,                         // R10G10B10A2_UNORM
        // UNORM16
        11 => MetricDomain::Unorm16 { channels: 4 },           // R16G16B16A16_UNORM
        35 => MetricDomain::Unorm16 { channels: 2 },           // R16G16_UNORM
        56 => MetricDomain::Unorm16 { channels: 1 },           // R16_UNORM
        // SNORM
        31 => MetricDomain::Snorm8 { channels: 4 },            // R8G8B8A8_SNORM
        51 => MetricDomain::Snorm8 { channels: 2 },            // R8G8_SNORM
        63 => MetricDomain::Snorm8 { channels: 1 },            // R8_SNORM
        13 => MetricDomain::Snorm16 { channels: 4 },           // R16G16B16A16_SNORM
        37 => MetricDomain::Snorm16 { channels: 2 },           // R16G16_SNORM
        58 => MetricDomain::Snorm16 { channels: 1 },           // R16_SNORM
        _ => MetricDomain::IntegerBits,
    }
}

pub fn dxgi_format_bpp(fmt: u32) -> usize {
    match fmt {
        2 | 3 | 4 => 16,
        6 => 12,
        10 | 11 | 12 | 13 | 14 | 16 | 17 | 18 => 8,
        24 | 25 | 26 | 28 | 29 | 30 | 31 | 32 | 34 | 35 | 36 | 37 | 38 | 39 | 40 | 41 | 42 | 43 | 67 | 87 | 91 => 4,
        49 | 50 | 51 | 52 | 53 | 54 | 55 | 56 | 57 | 58 | 59 => 2,
        60 | 61 | 62 | 63 | 64 => 1,
        _ => 4,
    }
}

#[inline]
pub fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from((h >> 15) & 1) << 31;
    let exp = u32::from((h >> 10) & 0x1F);
    let mant = u32::from(h & 0x3FF);
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 127i32 - 14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3FF;
            sign | ((e as u32) << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | (0xFF << 23) | (mant << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

#[inline]
fn f16_ordered_int(h: u16) -> i32 {
    if (h & 0x8000) != 0 {
        -((h & 0x7FFF) as i32)
    } else {
        (h & 0x7FFF) as i32
    }
}

#[inline]
pub fn f16_ulp_dist(a: u16, b: u16) -> u32 {
    // Handle +/-0 as 0 ULP
    if (a & 0x7FFF) == 0 && (b & 0x7FFF) == 0 {
        return 0;
    }
    f16_ordered_int(a).abs_diff(f16_ordered_int(b))
}

#[inline]
fn mini_ufloat_to_f32(bits: u32, mant_bits: u32) -> f32 {
    let exp = (bits >> mant_bits) & 0x1F;
    let mant = bits & ((1u32 << mant_bits) - 1);
    let fbits = if exp == 0 {
        if mant == 0 {
            0u32
        } else {
            let mut m = mant;
            let mut e = 127i32 - 14;
            let top = 1u32 << mant_bits;
            while (m & top) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= top - 1;
            ((e as u32) << 23) | (m << (23 - mant_bits))
        }
    } else if exp == 31 {
        (0xFF << 23) | (mant << (23 - mant_bits))
    } else {
        ((exp + 127 - 15) << 23) | (mant << (23 - mant_bits))
    };
    f32::from_bits(fbits)
}

#[inline]
pub fn unpack_r11g11b10f(v: u32) -> ([u32; 3], [f32; 3]) {
    let r = v & 0x7FF;
    let g = (v >> 11) & 0x7FF;
    let b = (v >> 22) & 0x3FF;
    (
        [r, g, b],
        [
            mini_ufloat_to_f32(r, 6),
            mini_ufloat_to_f32(g, 6),
            mini_ufloat_to_f32(b, 5),
        ],
    )
}

#[inline]
pub fn unpack_r9g9b9e5(v: u32) -> ([u32; 4], [f32; 3]) {
    let r = v & 0x1FF;
    let g = (v >> 9) & 0x1FF;
    let b = (v >> 18) & 0x1FF;
    let e = (v >> 27) & 0x1F;
    let scale = 2.0f32.powi((e as i32) - 24);
    ([r, g, b, e], [(r as f32) * scale, (g as f32) * scale, (b as f32) * scale])
}

#[inline]
fn r9g9b9e5_channel_ulp(om: i32, oe: i32, cm: i32, ce: i32) -> (u32, i32) {
    if oe == ce {
        let d = cm - om;
        (d.unsigned_abs(), d)
    } else if ce > oe {
        let sh = ((ce - oe) as u32).min(12);
        let d = (cm << sh) - om;
        (d.unsigned_abs(), d)
    } else {
        let sh = ((oe - ce) as u32).min(12);
        let d = cm - (om << sh);
        (d.unsigned_abs(), d)
    }
}

#[inline]
fn tonemap_ev_srgb(v: f32, ev_scale: f32) -> f32 {
    let x = (v.max(0.0)) * ev_scale;
    // Smooth Reinhard HDR tone curve -> sRGB OETF
    let tm = x / (1.0 + x);
    if tm <= 0.003_130_8 {
        tm * 12.92
    } else {
        1.055 * tm.powf(1.0 / 2.4) - 0.055
    }
}

fn srgb_to_lab(rgb: [f32; 3]) -> [f32; 3] {
    let to_lin = |c: f32| {
        let c = c.clamp(0.0, 1.0);
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let r = to_lin(rgb[0]);
    let g = to_lin(rgb[1]);
    let b = to_lin(rgb[2]);
    let x = (0.412_456_4 * r + 0.357_576_1 * g + 0.180_437_5 * b) / 0.950_47;
    let y = 0.212_672_9 * r + 0.715_152_2 * g + 0.072_175_0 * b;
    let z = (0.019_333_9 * r + 0.119_192_0 * g + 0.950_304_1 * b) / 1.088_83;
    let f = |t: f32| {
        if t > 0.008_856 {
            t.cbrt()
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let fx = f(x);
    let fy = f(y);
    let fz = f(z);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

fn delta_e_76(a: [f32; 3], b: [f32; 3]) -> f32 {
    let la = srgb_to_lab(a);
    let lb = srgb_to_lab(b);
    let dl = la[0] - lb[0];
    let da = la[1] - lb[1];
    let db = la[2] - lb[2];
    (dl * dl + da * da + db * db).sqrt()
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DiffSample {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub score: f64,
    pub detail: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct EvalReport {
    pub domain: String,
    pub passed: bool,
    pub fail_reasons: Vec<String>,
    pub total_elements: usize,
    pub total_channels: usize,
    pub nan_inf_count: usize,
    pub preexisting_nan_inf_count: usize,
    pub dark_black_dots: usize,
    pub mae: f64,
    pub signed_me: f64,
    pub max_abs_err: f64,
    pub max_rel_err_gt1: f64,
    pub dark_smape_p999: f64,
    pub dark_smape_max: f64,
    pub ulp_p999: u32,
    pub ulp_max: u32,
    pub ulp_zero_pct: f64,
    pub ulp_gt1_pct: f64,
    pub mean_ulp_signed: f64,
    pub psnr_db: f64,
    pub ev4_psnr_db: f64,
    pub ev6_psnr_db: f64,
    pub ev4_max_de: f64,
    pub ev6_max_de: f64,
    pub bit_mismatches: usize,
    pub top_diffs: Vec<DiffSample>,
}

#[derive(Debug, Clone)]
pub struct DiffImages {
    pub width: u32,
    pub height: u32,
    pub amp_diff_rgb: Vec<u8>,
    pub ev4_diff_rgb: Vec<u8>,
}

/// Per-UAV unordered atomic-append sorted-set comparison mode.
/// Only applied to UAVs explicitly declared unordered; all other UAVs remain strictly ordered.
/// No precision or exactness threshold is relaxed: sorted records must match bit-for-bit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnorderedMode {
    Ordered,
    /// Whole-buffer fixed-stride sorted multiset (`len % stride == 0`, 0 bit mismatches).
    SortedMultiset { stride: usize },
    /// Counter-bounded sorted multiset over `[base_byte_offset .. base_byte_offset + count * stride)`
    /// with strict `oracle_count == cand_count` and strict ordered byte-exact checks on both prefix and tail.
    CounterBounded {
        stride: usize,
        oracle_count: usize,
        cand_count: usize,
        base_byte_offset: usize,
    },
    /// Per-bucket fixed-stride sorted multiset: each contiguous bucket of `bucket_elems * stride` bytes
    /// is sorted independently and compared bit-for-bit (cross-bucket element movement FAILS).
    BucketedMultiset { stride: usize, bucket_elems: usize },
    /// Cross-threadgroup atomic group-prefix allocator (`u32` offsets per element, grouped by `group_elems`):
    /// verifies bit-exact intra-group prefix deltas (`off[g*G+l] - off[g*G]`), exact `oracle_total == cand_total`,
    /// zero overlap/gap partition of `[0, total)`, and bit-exact sorted multiset of non-empty group spans.
    GroupPrefixAlloc {
        group_elems: usize,
        oracle_total: usize,
        cand_total: usize,
    },
}

fn format_record_hex(rec: &[u8]) -> String {
    if rec.len() % 4 == 0 && rec.len() <= 16 {
        rec.chunks_exact(4)
            .map(|c| format!("0x{:08X}", u32::from_le_bytes(c.try_into().unwrap())))
            .collect::<Vec<_>>()
            .join(",")
    } else {
        rec.iter()
            .take(16)
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join("")
    }
}

fn evaluate_unordered_bytes(
    oracle: &[u8],
    cand: &[u8],
    dxgi_fmt: u32,
    mode: &UnorderedMode,
) -> Result<EvalReport> {
    let mut fail_reasons = Vec::new();
    let mut mismatches = 0usize;
    let mut top_diffs: Vec<DiffSample> = Vec::new();
    let (domain_label, total_elements) = match *mode {
        UnorderedMode::Ordered => bail!("evaluate_unordered_bytes called with Ordered"),
        UnorderedMode::SortedMultiset { stride } => {
            ensure!(stride >= 1, "unordered stride must be >= 1");
            ensure!(
                oracle.len() % stride == 0,
                "UAV byte length {} is not a multiple of unordered stride {}",
                oracle.len(),
                stride
            );
            let n = oracle.len() / stride;
            let mut oa: Vec<&[u8]> = oracle.chunks_exact(stride).collect();
            let mut ca: Vec<&[u8]> = cand.chunks_exact(stride).collect();
            oa.sort_unstable();
            ca.sort_unstable();
            for (i, (x, y)) in oa.iter().zip(ca.iter()).enumerate() {
                if x != y {
                    mismatches += 1;
                    if top_diffs.len() < 16 {
                        top_diffs.push(DiffSample {
                            x: i as u32,
                            y: 0,
                            z: 0,
                            score: 1.0,
                            detail: format!(
                                "sorted_idx={} ora=[{}] cand=[{}]",
                                i,
                                format_record_hex(x),
                                format_record_hex(y)
                            ),
                        });
                    }
                }
            }
            if mismatches != 0 {
                fail_reasons.push(format!(
                    "unordered_sorted_set(stride={stride}) bit_mismatches={mismatches} (must be 0)"
                ));
            }
            (
                format!("UnorderedSortedSet(fmt={dxgi_fmt},stride={stride},elems={n})"),
                n,
            )
        }
        UnorderedMode::CounterBounded {
            stride,
            oracle_count,
            cand_count,
            base_byte_offset,
        } => {
            ensure!(stride >= 1, "unordered stride must be >= 1");
            ensure!(
                base_byte_offset <= oracle.len(),
                "base_byte_offset {} exceeds UAV len {}",
                base_byte_offset,
                oracle.len()
            );
            if oracle_count != cand_count {
                fail_reasons.push(format!(
                    "unordered_counter_bounded(stride={stride}) active_count mismatch: oracle={oracle_count} cand={cand_count}"
                ));
            }
            let active_count = oracle_count.min(cand_count);
            let active_bytes = active_count.saturating_mul(stride);
            let active_end = base_byte_offset.saturating_add(active_bytes);
            if active_end > oracle.len() {
                fail_reasons.push(format!(
                    "unordered_counter_bounded(stride={stride}) active range [{base_byte_offset}..{active_end}) exceeds UAV len {}",
                    oracle.len()
                ));
            } else {
                // 1. Strict ordered check on prefix [0..base_byte_offset)
                let mut prefix_mm = 0usize;
                for i in 0..base_byte_offset {
                    if oracle[i] != cand[i] {
                        prefix_mm += 1;
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: i as u32,
                                y: 0,
                                z: 0,
                                score: 1.0,
                                detail: format!(
                                    "prefix_byte={} ora=0x{:02X} cand=0x{:02X}",
                                    i, oracle[i], cand[i]
                                ),
                            });
                        }
                    }
                }
                if prefix_mm != 0 {
                    mismatches += prefix_mm;
                    fail_reasons.push(format!(
                        "unordered_counter_bounded prefix_ordered_mismatches={prefix_mm} (must be 0)"
                    ));
                }

                // 2. Sorted multiset bit-exact check on active [base_byte_offset..active_end)
                let mut oa: Vec<&[u8]> = oracle[base_byte_offset..active_end]
                    .chunks_exact(stride)
                    .collect();
                let mut ca: Vec<&[u8]> = cand[base_byte_offset..active_end]
                    .chunks_exact(stride)
                    .collect();
                oa.sort_unstable();
                ca.sort_unstable();
                let mut active_mm = 0usize;
                for (i, (x, y)) in oa.iter().zip(ca.iter()).enumerate() {
                    if x != y {
                        active_mm += 1;
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: i as u32,
                                y: 1,
                                z: 0,
                                score: 1.0,
                                detail: format!(
                                    "active_sorted_idx={} ora=[{}] cand=[{}]",
                                    i,
                                    format_record_hex(x),
                                    format_record_hex(y)
                                ),
                            });
                        }
                    }
                }
                if active_mm != 0 {
                    mismatches += active_mm;
                    fail_reasons.push(format!(
                        "unordered_counter_bounded(stride={stride},active={active_count}) active_bit_mismatches={active_mm} (must be 0)"
                    ));
                }

                // 3. Strict ordered check on untouched tail [active_end..len)
                if oracle_count == cand_count {
                    let mut tail_mm = 0usize;
                    for i in active_end..oracle.len() {
                        if oracle[i] != cand[i] {
                            tail_mm += 1;
                            if top_diffs.len() < 16 {
                                top_diffs.push(DiffSample {
                                    x: i as u32,
                                    y: 2,
                                    z: 0,
                                    score: 1.0,
                                    detail: format!(
                                        "tail_byte={} ora=0x{:02X} cand=0x{:02X}",
                                        i, oracle[i], cand[i]
                                    ),
                                });
                            }
                        }
                    }
                    if tail_mm != 0 {
                        mismatches += tail_mm;
                        fail_reasons.push(format!(
                            "unordered_counter_bounded tail_ordered_mismatches={tail_mm} (must be 0)"
                        ));
                    }
                }
            }
            (
                format!(
                    "UnorderedCounterBounded(fmt={dxgi_fmt},stride={stride},active={oracle_count}/{cand_count},base={base_byte_offset})"
                ),
                active_count,
            )
        }
        UnorderedMode::BucketedMultiset {
            stride,
            bucket_elems,
        } => {
            ensure!(stride >= 1 && bucket_elems >= 1, "stride and bucket_elems must be >= 1");
            ensure!(
                oracle.len() % stride == 0,
                "UAV byte length {} is not a multiple of unordered stride {}",
                oracle.len(),
                stride
            );
            let bucket_bytes = stride.checked_mul(bucket_elems).ok_or_else(|| anyhow::anyhow!("bucket_bytes overflow"))?;
            let mut off = 0usize;
            let mut bidx = 0usize;
            while off < oracle.len() {
                let end = (off + bucket_bytes).min(oracle.len());
                let mut oa: Vec<&[u8]> = oracle[off..end].chunks_exact(stride).collect();
                let mut ca: Vec<&[u8]> = cand[off..end].chunks_exact(stride).collect();
                oa.sort_unstable();
                ca.sort_unstable();
                for (i, (x, y)) in oa.iter().zip(ca.iter()).enumerate() {
                    if x != y {
                        mismatches += 1;
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: i as u32,
                                y: bidx as u32,
                                z: 0,
                                score: 1.0,
                                detail: format!(
                                    "bucket={} sorted_idx={} ora=[{}] cand=[{}]",
                                    bidx,
                                    i,
                                    format_record_hex(x),
                                    format_record_hex(y)
                                ),
                            });
                        }
                    }
                }
                off = end;
                bidx += 1;
            }
            if mismatches != 0 {
                fail_reasons.push(format!(
                    "unordered_bucketed(stride={stride},bucket_elems={bucket_elems},buckets={bidx}) bit_mismatches={mismatches} (must be 0)"
                ));
            }
            (
                format!(
                    "UnorderedBucketedSet(fmt={dxgi_fmt},stride={stride},bucket_elems={bucket_elems},buckets={bidx})"
                ),
                oracle.len() / stride,
            )
        }
        UnorderedMode::GroupPrefixAlloc {
            group_elems,
            oracle_total,
            cand_total,
        } => {
            ensure!(group_elems >= 1, "group_elems must be >= 1");
            ensure!(
                oracle.len() % 4 == 0,
                "UAV byte length {} is not a multiple of 4 for GroupPrefixAlloc",
                oracle.len()
            );
            let n = oracle.len() / 4;
            let ora: Vec<u32> = oracle
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                .collect();
            let cnd: Vec<u32> = cand
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                .collect();
            if oracle_total != cand_total {
                mismatches += 1;
                fail_reasons.push(format!(
                    "group_prefix_alloc(G={group_elems}) total mismatch: oracle={oracle_total} cand={cand_total}"
                ));
            }
            let num_groups = n.div_ceil(group_elems);
            let mut ora_bases: Vec<u32> = Vec::with_capacity(num_groups + 1);
            let mut cand_bases: Vec<u32> = Vec::with_capacity(num_groups + 1);
            let mut max_deltas: Vec<u32> = Vec::with_capacity(num_groups);
            let mut delta_mm = 0usize;
            for g in 0..num_groups {
                let start = g * group_elems;
                let end = (start + group_elems).min(n);
                let ob = ora[start];
                let cb = cnd[start];
                ora_bases.push(ob);
                cand_bases.push(cb);
                let mut g_max_d = 0u32;
                for idx in start..end {
                    let od = ora[idx].wrapping_sub(ob);
                    let cd = cnd[idx].wrapping_sub(cb);
                    if od > g_max_d {
                        g_max_d = od;
                    }
                    if od != cd {
                        delta_mm += 1;
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: idx as u32,
                                y: g as u32,
                                z: 0,
                                score: 1.0,
                                detail: format!(
                                    "group={} lane={} ora_delta={} cand_delta={}",
                                    g,
                                    idx - start,
                                    od,
                                    cd
                                ),
                            });
                        }
                    }
                }
                max_deltas.push(g_max_d);
            }
            if delta_mm != 0 {
                mismatches += delta_mm;
                fail_reasons.push(format!(
                    "group_prefix_alloc(G={group_elems}) intra_group_delta_mismatches={delta_mm} (must be 0)"
                ));
            }
            let ot32 = u32::try_from(oracle_total).unwrap_or(u32::MAX);
            let ct32 = u32::try_from(cand_total).unwrap_or(u32::MAX);
            // Check base bounds and non-overlapping non-empty intervals for Candidate
            let mut cand_sorted_unique = cand_bases.clone();
            cand_sorted_unique.push(ct32);
            cand_sorted_unique.sort_unstable();
            cand_sorted_unique.dedup();
            let mut non_empty_base_seen = std::collections::BTreeSet::new();
            let mut range_mm = 0usize;
            if cand_total > 0 && cand_sorted_unique.first().copied().unwrap_or(u32::MAX) != 0 {
                range_mm += 1;
                fail_reasons.push(format!(
                    "group_prefix_alloc(G={group_elems}) cand min_base={} != 0 (gap at start)",
                    cand_sorted_unique.first().copied().unwrap_or(u32::MAX)
                ));
            }
            for g in 0..num_groups {
                let cb = cand_bases[g];
                let md = max_deltas[g];
                if cb > ct32 || cb.saturating_add(md) > ct32 {
                    range_mm += 1;
                    if top_diffs.len() < 16 {
                        top_diffs.push(DiffSample {
                            x: g as u32,
                            y: 1,
                            z: 0,
                            score: 1.0,
                            detail: format!(
                                "group={} cand_base={} max_delta={} exceeds total={}",
                                g, cb, md, ct32
                            ),
                        });
                    }
                    continue;
                }
                if md > 0 {
                    if !non_empty_base_seen.insert(cb) {
                        range_mm += 1;
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: g as u32,
                                y: 2,
                                z: 0,
                                score: 1.0,
                                detail: format!("group={} duplicate non-empty cand_base={}", g, cb),
                            });
                        }
                    }
                    let pos = cand_sorted_unique.binary_search(&cb).unwrap();
                    let next_b = cand_sorted_unique.get(pos + 1).copied().unwrap_or(ct32);
                    if cb.saturating_add(md) > next_b {
                        range_mm += 1;
                        if top_diffs.len() < 16 {
                            top_diffs.push(DiffSample {
                                x: g as u32,
                                y: 3,
                                z: 0,
                                score: 1.0,
                                detail: format!(
                                    "group={} overlap: cand_base={} + max_delta={} > next_base={}",
                                    g, cb, md, next_b
                                ),
                            });
                        }
                    }
                }
            }
            if range_mm != 0 {
                mismatches += range_mm;
                fail_reasons.push(format!(
                    "group_prefix_alloc(G={group_elems}) range_overlap_or_oob={range_mm} (must be 0)"
                ));
            }
            // Compare sorted multiset of positive group spans between Oracle and Candidate
            let collect_spans = |mut bases: Vec<u32>, total: u32| -> (Vec<u32>, bool) {
                let mut oob = false;
                for &b in &bases {
                    if b > total {
                        oob = true;
                    }
                }
                bases.push(total);
                bases.sort_unstable();
                let mut spans = Vec::new();
                for w in bases.windows(2) {
                    if w[1] > w[0] {
                        spans.push(w[1] - w[0]);
                    }
                }
                spans.sort_unstable();
                (spans, oob)
            };
            let (ora_spans, ora_oob) = collect_spans(ora_bases, ot32);
            let (cand_spans, cand_oob) = collect_spans(cand_bases, ct32);
            if ora_oob || cand_oob || ora_spans != cand_spans {
                let sm = ora_spans.len().abs_diff(cand_spans.len())
                    + ora_spans
                        .iter()
                        .zip(cand_spans.iter())
                        .filter(|(a, b)| a != b)
                        .count()
                    + usize::from(ora_oob || cand_oob);
                mismatches += sm.max(1);
                fail_reasons.push(format!(
                    "group_prefix_alloc(G={group_elems}) span_multiset_mismatch: ora_spans={:?} cand_spans={:?}",
                    &ora_spans[..ora_spans.len().min(8)],
                    &cand_spans[..cand_spans.len().min(8)]
                ));
            }
            (
                format!(
                    "UnorderedGroupPrefixAlloc(fmt={dxgi_fmt},G={group_elems},groups={num_groups},total={oracle_total}/{cand_total},non_empty={})",
                    ora_spans.len()
                ),
                n,
            )
        }
    };

    Ok(EvalReport {
        domain: domain_label,
        passed: fail_reasons.is_empty(),
        fail_reasons,
        total_elements,
        total_channels: total_elements,
        nan_inf_count: 0,
        preexisting_nan_inf_count: 0,
        dark_black_dots: 0,
        mae: if mismatches == 0 { 0.0 } else { 1.0 },
        signed_me: 0.0,
        max_abs_err: if mismatches == 0 { 0.0 } else { 1.0 },
        max_rel_err_gt1: 0.0,
        dark_smape_p999: 0.0,
        dark_smape_max: 0.0,
        ulp_p999: 0,
        ulp_max: if mismatches == 0 { 0 } else { 1 },
        ulp_zero_pct: if mismatches == 0 { 100.0 } else { 0.0 },
        ulp_gt1_pct: 0.0,
        mean_ulp_signed: 0.0,
        psnr_db: if mismatches == 0 { 999.0 } else { 0.0 },
        ev4_psnr_db: if mismatches == 0 { 999.0 } else { 0.0 },
        ev6_psnr_db: if mismatches == 0 { 999.0 } else { 0.0 },
        ev4_max_de: 0.0,
        ev6_max_de: 0.0,
        bit_mismatches: mismatches,
        top_diffs,
    })
}

/// Evaluates candidate output bytes against oracle output bytes using §7.4 format-layered gates.
#[allow(dead_code)]
pub fn evaluate_uav_slice(
    oracle: &[u8],
    cand: &[u8],
    dxgi_fmt: u32,
    width: u32,
    height: u32,
    row_pitch: u32,
    slices: u32,
    unordered_u32: bool,
) -> Result<(EvalReport, Option<DiffImages>)> {
    let mode = if unordered_u32 && matches!(classify_dxgi_format(dxgi_fmt), MetricDomain::IntegerBits) && oracle.len() % 4 == 0 {
        UnorderedMode::SortedMultiset { stride: 4 }
    } else {
        UnorderedMode::Ordered
    };
    evaluate_uav_slice_with_mode(oracle, cand, dxgi_fmt, width, height, row_pitch, slices, &mode)
}

/// Evaluates candidate output bytes against oracle output bytes using §7.4 format-layered gates,
/// with an optional per-UAV [`UnorderedMode`] for cross-threadgroup atomic-append buffers.
pub fn evaluate_uav_slice_with_mode(
    oracle: &[u8],
    cand: &[u8],
    dxgi_fmt: u32,
    width: u32,
    height: u32,
    row_pitch: u32,
    slices: u32,
    unordered_mode: &UnorderedMode,
) -> Result<(EvalReport, Option<DiffImages>)> {
    ensure!(
        oracle.len() == cand.len(),
        "UAV byte length mismatch: oracle={} cand={}",
        oracle.len(),
        cand.len()
    );
    if !matches!(unordered_mode, UnorderedMode::Ordered) {
        let rep = evaluate_unordered_bytes(oracle, cand, dxgi_fmt, unordered_mode)?;
        return Ok((rep, None));
    }
    let domain = classify_dxgi_format(dxgi_fmt);
    let bpp = dxgi_format_bpp(dxgi_fmt);
    let effective_w = width.max(1) as usize;
    let effective_h = height.max(1) as usize;
    let effective_slices = slices.max(1) as usize;
    let pitch = if row_pitch as usize >= effective_w * bpp {
        row_pitch as usize
    } else {
        effective_w * bpp
    };
    let slice_pitch = pitch * effective_h;

    if matches!(domain, MetricDomain::IntegerBits) {
        let mut mismatches = 0usize;
        let mut top_diffs: Vec<DiffSample> = Vec::new();
        let mut total = oracle.len() / bpp.max(1);
        let use_pitched_tex = dxgi_fmt != 0
            && (effective_h > 1 || effective_slices > 1 || bpp < 4)
            && effective_w * bpp <= oracle.len()
            && pitch >= effective_w * bpp;
        if use_pitched_tex {
            total = 0;
            for s in 0..effective_slices {
                let s_off = s * slice_pitch;
                if s_off + bpp > oracle.len() { break; }
                for y in 0..effective_h {
                    let r_off = s_off + y * pitch;
                    if r_off + effective_w * bpp > oracle.len() { break; }
                    for x in 0..effective_w {
                        total += 1;
                        let o = r_off + x * bpp;
                        if oracle[o..o + bpp] != cand[o..o + bpp] {
                            mismatches += 1;
                            if top_diffs.len() < 16 {
                                let ov = match bpp {
                                    1 => u32::from(oracle[o]),
                                    2 => u32::from(u16::from_le_bytes(oracle[o..o + 2].try_into().unwrap())),
                                    _ => u32::from_le_bytes(oracle[o..o + 4].try_into().unwrap()),
                                };
                                let cv = match bpp {
                                    1 => u32::from(cand[o]),
                                    2 => u32::from(u16::from_le_bytes(cand[o..o + 2].try_into().unwrap())),
                                    _ => u32::from_le_bytes(cand[o..o + 4].try_into().unwrap()),
                                };
                                top_diffs.push(DiffSample {
                                    x: x as u32,
                                    y: y as u32,
                                    z: s as u32,
                                    score: (ov ^ cv) as f64,
                                    detail: format!("ora=0x{ov:08X} cand=0x{cv:08X} xor=0x{:08X}", ov ^ cv),
                                });
                            }
                        }
                    }
                }
            }
        } else {
            let mut o_chunks = oracle.chunks_exact(4);
            let mut c_chunks = cand.chunks_exact(4);
            for (i, (x, y)) in (&mut o_chunks).zip(&mut c_chunks).enumerate() {
                if x != y {
                    mismatches += 1;
                    if top_diffs.len() < 16 {
                        let ov = u32::from_le_bytes(x.try_into().unwrap());
                        let cv = u32::from_le_bytes(y.try_into().unwrap());
                        top_diffs.push(DiffSample {
                            x: i as u32,
                            y: 0,
                            z: 0,
                            score: 1.0,
                            detail: format!("ora=0x{ov:08X} cand=0x{cv:08X}"),
                        });
                    }
                }
            }
            let o_rem = o_chunks.remainder();
            let c_rem = c_chunks.remainder();
            if !o_rem.is_empty() {
                total += 1;
                if o_rem != c_rem {
                    mismatches += 1;
                    if top_diffs.len() < 16 {
                        top_diffs.push(DiffSample {
                            x: (oracle.len() / 4) as u32,
                            y: 0,
                            z: 0,
                            score: 1.0,
                            detail: format!("tail ora={:02X?} cand={:02X?}", o_rem, c_rem),
                        });
                    }
                }
            }
        }
        let mut fail_reasons = Vec::new();
        if mismatches != 0 {
            fail_reasons.push(format!("integer bit_mismatches={} (must be 0)", mismatches));
        }
        return Ok((
            EvalReport {
                domain: format!("IntegerBits(fmt={dxgi_fmt})"),
                passed: fail_reasons.is_empty(),
                fail_reasons,
                total_elements: total,
                total_channels: total,
                nan_inf_count: 0,
                preexisting_nan_inf_count: 0,
                dark_black_dots: 0,
                mae: 0.0,
                signed_me: 0.0,
                max_abs_err: mismatches as f64,
                max_rel_err_gt1: 0.0,
                dark_smape_p999: 0.0,
                dark_smape_max: 0.0,
                ulp_p999: 0,
                ulp_max: 0,
                ulp_zero_pct: if total > 0 { 100.0 * (total - mismatches) as f64 / total as f64 } else { 100.0 },
                ulp_gt1_pct: 0.0,
                mean_ulp_signed: 0.0,
                psnr_db: if mismatches == 0 { 999.0 } else { 0.0 },
                ev4_psnr_db: 999.0,
                ev6_psnr_db: 999.0,
                ev4_max_de: 0.0,
                ev6_max_de: 0.0,
                bit_mismatches: mismatches,
                top_diffs,
            },
            None,
        ));
    }

    // Float / Unorm / Snorm evaluation over every valid texel (skipping row-pitch padding)
    let mut sum_abs = 0.0f64;
    let mut sum_signed = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut max_abs = 0.0f64;
    let mut max_abs_le1 = 0.0f64;
    let mut max_rel_gt1 = 0.0f64;
    let mut nan_inf = 0usize;
    let mut preexisting_nan_inf = 0usize;
    let mut finite_ch = 0usize;
    let mut black_dots = 0usize;
    let mut total_elems = 0usize;
    let mut total_ch = 0usize;

    let mut dark_smapes: Vec<f32> = Vec::new();
    let mut ulps: Vec<u32> = Vec::new();
    let mut ulp_zero_cnt = 0usize;
    let mut ulp_gt1_cnt = 0usize;
    let mut sum_signed_ulp = 0.0f64;
    let mut top_diffs: Vec<DiffSample> = Vec::new();

    let mut ev4_sq_sum = 0.0f64;
    let mut ev6_sq_sum = 0.0f64;
    let mut ev_rgb_ch = 0usize;
    let mut ev4_max_de = 0.0f64;
    let mut ev6_max_de = 0.0f64;

    let gen_img = effective_w <= 4096 && effective_h <= 4096 && effective_w * effective_h > 1;
    let mut amp_rgb = if gen_img { vec![0u8; effective_w * effective_h * 3] } else { Vec::new() };
    let mut ev4_rgb = if gen_img { vec![0u8; effective_w * effective_h * 3] } else { Vec::new() };

    let decode_elem = |bytes: &[u8], out_f: &mut [f32; 4], out_raw: &mut [i32; 4]| -> usize {
        match domain {
            MetricDomain::R32Float { channels } => {
                for c in 0..channels {
                    out_f[c] = f32::from_le_bytes(bytes[c * 4..c * 4 + 4].try_into().unwrap());
                }
                channels
            }
            MetricDomain::R16Float { channels } => {
                for c in 0..channels {
                    let h = u16::from_le_bytes(bytes[c * 2..c * 2 + 2].try_into().unwrap());
                    out_raw[c] = h as i32;
                    out_f[c] = f16_to_f32(h);
                }
                channels
            }
            MetricDomain::R11G11B10Float => {
                let v = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                let (r3, f3) = unpack_r11g11b10f(v);
                for c in 0..3 {
                    out_raw[c] = r3[c] as i32;
                    out_f[c] = f3[c];
                }
                3
            }
            MetricDomain::R9G9B9E5SharedExp => {
                let v = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                let (r4, f3) = unpack_r9g9b9e5(v);
                for c in 0..4 {
                    out_raw[c] = r4[c] as i32;
                }
                for c in 0..3 {
                    out_f[c] = f3[c];
                }
                3
            }
            MetricDomain::Unorm8 { channels } => {
                for c in 0..channels {
                    out_raw[c] = bytes[c] as i32;
                    out_f[c] = (bytes[c] as f32) / 255.0;
                }
                channels
            }
            MetricDomain::Unorm10A2 => {
                let v = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                let vals = [v & 0x3FF, (v >> 10) & 0x3FF, (v >> 20) & 0x3FF, (v >> 30) & 0x3];
                for c in 0..3 {
                    out_raw[c] = vals[c] as i32;
                    out_f[c] = (vals[c] as f32) / 1023.0;
                }
                out_raw[3] = vals[3] as i32;
                out_f[3] = (vals[3] as f32) / 3.0;
                4
            }
            MetricDomain::Unorm16 { channels } => {
                for c in 0..channels {
                    let u = u16::from_le_bytes(bytes[c * 2..c * 2 + 2].try_into().unwrap());
                    out_raw[c] = u as i32;
                    out_f[c] = (u as f32) / 65535.0;
                }
                channels
            }
            MetricDomain::Snorm8 { channels } => {
                for c in 0..channels {
                    let s = bytes[c] as i8 as i32;
                    out_raw[c] = s;
                    out_f[c] = (s as f32 / 127.0).clamp(-1.0, 1.0);
                }
                channels
            }
            MetricDomain::Snorm16 { channels } => {
                for c in 0..channels {
                    let s = i16::from_le_bytes(bytes[c * 2..c * 2 + 2].try_into().unwrap()) as i32;
                    out_raw[c] = s;
                    out_f[c] = (s as f32 / 32767.0).clamp(-1.0, 1.0);
                }
                channels
            }
            MetricDomain::IntegerBits => 0,
        }
    };

    for s in 0..effective_slices {
        let s_off = s * slice_pitch;
        if s_off + bpp > oracle.len() {
            break;
        }
        for y in 0..effective_h {
            let r_off = s_off + y * pitch;
            if r_off + effective_w * bpp > oracle.len() {
                break;
            }
            for x in 0..effective_w {
                let o = r_off + x * bpp;
                let mut of = [0.0f32; 4];
                let mut cf = [0.0f32; 4];
                let mut oraw = [0i32; 4];
                let mut craw = [0i32; 4];
                let ch = decode_elem(&oracle[o..o + bpp], &mut of, &mut oraw);
                let _ = decode_elem(&cand[o..o + bpp], &mut cf, &mut craw);
                total_elems += 1;

                let mut px_max_err = 0.0f32;
                let mut px_max_ulp = 0u32;
                let mut px_has_nonfinite = false;
                for c in 0..ch {
                    total_ch += 1;
                    let a = of[c];
                    let b = cf[c];
                    if !a.is_finite() || !b.is_finite() {
                        px_has_nonfinite = true;
                        let same_bits = match domain {
                            MetricDomain::R32Float { .. } => a.to_bits() == b.to_bits(),
                            MetricDomain::R16Float { .. } | MetricDomain::R11G11B10Float => {
                                oraw[c] == craw[c]
                            }
                            _ => false,
                        };
                        if !a.is_finite() && !b.is_finite() && same_bits {
                            // Untouched RenderGraph heap-aliased NaN/Inf identical in both Oracle & Candidate
                            preexisting_nan_inf += 1;
                        } else {
                            // New or divergent NaN/Inf in Candidate (or cleared differently from Oracle) => HARD FAIL
                            nan_inf += 1;
                        }
                        continue;
                    }
                    finite_ch += 1;
                    let diff = (b as f64) - (a as f64);
                    let ad = diff.abs();
                    sum_abs += ad;
                    sum_signed += diff;
                    sum_sq += diff * diff;
                    if ad > max_abs {
                        max_abs = ad;
                    }
                    if ad as f32 > px_max_err {
                        px_max_err = ad as f32;
                    }

                    match domain {
                        MetricDomain::R32Float { .. } => {
                            let mag = (a.abs().max(b.abs())) as f64;
                            if mag > 1.0 {
                                let rel = ad / mag;
                                if rel > max_rel_gt1 {
                                    max_rel_gt1 = rel;
                                }
                            } else if ad > max_abs_le1 {
                                max_abs_le1 = ad;
                            }
                            if a.abs() >= 1e-5 && a.abs() <= 1.0 {
                                let smape = (ad / (a.abs().max(b.abs()).max(1e-5) as f64)) as f32;
                                dark_smapes.push(smape);
                            }
                            if a > 1e-5 && b == 0.0 {
                                black_dots += 1;
                            }
                        }
                        MetricDomain::R16Float { .. } => {
                            let u = f16_ulp_dist(oraw[c] as u16, craw[c] as u16);
                            if u > px_max_ulp { px_max_ulp = u; }
                            ulps.push(u);
                            if u == 0 { ulp_zero_cnt += 1; }
                            if u > 1 { ulp_gt1_cnt += 1; }
                            sum_signed_ulp += (f16_ordered_int(craw[c] as u16) - f16_ordered_int(oraw[c] as u16)) as f64;
                            if a > 1e-4 && b == 0.0 {
                                black_dots += 1;
                            }
                        }
                        MetricDomain::R11G11B10Float => {
                            let u = (craw[c] - oraw[c]).unsigned_abs();
                            if u > px_max_ulp { px_max_ulp = u; }
                            ulps.push(u);
                            if u == 0 { ulp_zero_cnt += 1; }
                            if u > 1 { ulp_gt1_cnt += 1; }
                            sum_signed_ulp += (craw[c] - oraw[c]) as f64;
                            if a > 1e-4 && b == 0.0 {
                                black_dots += 1;
                            }
                        }
                        MetricDomain::R9G9B9E5SharedExp => {
                            let (u, sd) = r9g9b9e5_channel_ulp(oraw[c], oraw[3], craw[c], craw[3]);
                            if u > px_max_ulp { px_max_ulp = u; }
                            ulps.push(u);
                            if u == 0 { ulp_zero_cnt += 1; }
                            if u > 1 { ulp_gt1_cnt += 1; }
                            sum_signed_ulp += sd as f64;
                            if a > 1e-4 && b == 0.0 {
                                black_dots += 1;
                            }
                        }
                        MetricDomain::Unorm8 { .. }
                        | MetricDomain::Unorm10A2
                        | MetricDomain::Unorm16 { .. }
                        | MetricDomain::Snorm8 { .. }
                        | MetricDomain::Snorm16 { .. } => {
                            let u = (craw[c] - oraw[c]).unsigned_abs();
                            ulps.push(u);
                            if u == 0 { ulp_zero_cnt += 1; }
                            if u > 1 { ulp_gt1_cnt += 1; }
                            sum_signed_ulp += (craw[c] - oraw[c]) as f64;
                        }
                        MetricDomain::IntegerBits => {}
                    }
                    if px_max_ulp > 1 || (matches!(domain, MetricDomain::R32Float { .. }) && px_max_err > 1e-4) {
                        let sc = if px_max_ulp > 0 { px_max_ulp as f64 } else { px_max_err as f64 };
                        if top_diffs.len() < 16 || sc > top_diffs.last().unwrap().score {
                            let detail = format!(
                                "ulp={} ora=({:.5},{:.5},{:.5}) cand=({:.5},{:.5},{:.5})",
                                px_max_ulp, of[0], of[1], of[2], cf[0], cf[1], cf[2]
                            );
                            top_diffs.push(DiffSample {
                                x: x as u32,
                                y: y as u32,
                                z: s as u32,
                                score: sc,
                                detail,
                            });
                            top_diffs.sort_by(|a, b| b.score.total_cmp(&a.score));
                            top_diffs.truncate(16);
                        }
                    }
                }

                // EV+4 & EV+6 tonemapped sRGB metrics for HDR float domains (skip pixels containing non-finite channels so untouched RenderGraph NaNs don't poison MSE with NaN)
                if !px_has_nonfinite
                    && matches!(
                        domain,
                        MetricDomain::R32Float { .. }
                            | MetricDomain::R16Float { .. }
                            | MetricDomain::R11G11B10Float
                            | MetricDomain::R9G9B9E5SharedExp
                    )
                {
                    let o_rgb = [
                        of[0],
                        if ch >= 2 { of[1] } else { of[0] },
                        if ch >= 3 { of[2] } else { of[0] },
                    ];
                    let c_rgb = [
                        cf[0],
                        if ch >= 2 { cf[1] } else { cf[0] },
                        if ch >= 3 { cf[2] } else { cf[0] },
                    ];
                    let o4 = [
                        tonemap_ev_srgb(o_rgb[0], 16.0),
                        tonemap_ev_srgb(o_rgb[1], 16.0),
                        tonemap_ev_srgb(o_rgb[2], 16.0),
                    ];
                    let c4 = [
                        tonemap_ev_srgb(c_rgb[0], 16.0),
                        tonemap_ev_srgb(c_rgb[1], 16.0),
                        tonemap_ev_srgb(c_rgb[2], 16.0),
                    ];
                    let o6 = [
                        tonemap_ev_srgb(o_rgb[0], 64.0),
                        tonemap_ev_srgb(o_rgb[1], 64.0),
                        tonemap_ev_srgb(o_rgb[2], 64.0),
                    ];
                    let c6 = [
                        tonemap_ev_srgb(c_rgb[0], 64.0),
                        tonemap_ev_srgb(c_rgb[1], 64.0),
                        tonemap_ev_srgb(c_rgb[2], 64.0),
                    ];
                    for k in 0..3 {
                        let d4 = (c4[k] - o4[k]) as f64;
                        let d6 = (c6[k] - o6[k]) as f64;
                        ev4_sq_sum += d4 * d4;
                        ev6_sq_sum += d6 * d6;
                    }
                    ev_rgb_ch += 3;
                    let de4 = delta_e_76(o4, c4) as f64;
                    let de6 = delta_e_76(o6, c6) as f64;
                    if de4 > ev4_max_de { ev4_max_de = de4; }
                    if de6 > ev6_max_de { ev6_max_de = de6; }

                    if gen_img && s == 0 {
                        let pi = (y * effective_w + x) * 3;
                        let amp = (px_max_err * 64.0).clamp(0.0, 1.0);
                        amp_rgb[pi] = (amp * 255.0) as u8;
                        amp_rgb[pi + 1] = ((amp * 0.5).min(1.0) * 255.0) as u8;
                        amp_rgb[pi + 2] = 0;

                        ev4_rgb[pi] = (((c4[0] - o4[0]).abs() * 16.0).clamp(0.0, 1.0) * 255.0) as u8;
                        ev4_rgb[pi + 1] = (((c4[1] - o4[1]).abs() * 16.0).clamp(0.0, 1.0) * 255.0) as u8;
                        ev4_rgb[pi + 2] = (((c4[2] - o4[2]).abs() * 16.0).clamp(0.0, 1.0) * 255.0) as u8;
                    }
                } else if gen_img && s == 0 {
                    let pi = (y * effective_w + x) * 3;
                    let amp = (px_max_err * 64.0).clamp(0.0, 1.0);
                    amp_rgb[pi] = (amp * 255.0) as u8;
                    amp_rgb[pi + 1] = ((amp * 0.5).min(1.0) * 255.0) as u8;
                    amp_rgb[pi + 2] = 0;
                    ev4_rgb[pi] = amp_rgb[pi];
                    ev4_rgb[pi + 1] = amp_rgb[pi + 1];
                    ev4_rgb[pi + 2] = amp_rgb[pi + 2];
                }
            }
        }
    }

    let n_ch = finite_ch.max(1) as f64;
    let mae = sum_abs / n_ch;
    let signed_me = sum_signed / n_ch;
    let mse = sum_sq / n_ch;
    let psnr_db = if mse <= 1e-20 { 999.0 } else { -10.0 * mse.log10() };
    let ev_n = ev_rgb_ch.max(1) as f64;
    let ev4_mse = ev4_sq_sum / ev_n;
    let ev6_mse = ev6_sq_sum / ev_n;
    let ev4_psnr_db = if ev4_mse <= 1e-20 { 999.0 } else { -10.0 * ev4_mse.log10() };
    let ev6_psnr_db = if ev6_mse <= 1e-20 { 999.0 } else { -10.0 * ev6_mse.log10() };

    dark_smapes.sort_by(|a, b| a.total_cmp(b));
    let dark_smape_p999 = if dark_smapes.is_empty() {
        0.0
    } else {
        let idx = ((dark_smapes.len() - 1) * 999) / 1000;
        dark_smapes[idx] as f64
    };
    let dark_smape_max = dark_smapes.last().copied().unwrap_or(0.0) as f64;

    ulps.sort_unstable();
    let ulp_p999 = if ulps.is_empty() {
        0
    } else {
        ulps[((ulps.len() - 1) * 999) / 1000]
    };
    let ulp_max = ulps.last().copied().unwrap_or(0);
    let ulp_n = ulps.len().max(1) as f64;
    let ulp_zero_pct = 100.0 * (ulp_zero_cnt as f64) / ulp_n;
    let ulp_gt1_pct = 100.0 * (ulp_gt1_cnt as f64) / ulp_n;
    let mean_ulp_signed = sum_signed_ulp / ulp_n;

    // Evaluate §7.4 hard thresholds
    let mut fail = Vec::new();
    if nan_inf > 0 {
        fail.push(format!("nan_inf_count={} (must be 0)", nan_inf));
    }
    if black_dots > 0 {
        fail.push(format!("dark_black_dots={} (must be 0)", black_dots));
    }

    match domain {
        MetricDomain::R32Float { .. } => {
            if mae >= 1e-4 {
                fail.push(format!("R32F MAE={mae:.3e} >= 1e-4"));
            }
            if max_abs_le1 >= 1e-3 || max_rel_gt1 >= 1e-3 {
                fail.push(format!(
                    "R32F max_abs_le1={max_abs_le1:.3e} / max_rel_gt1={max_rel_gt1:.3e} >= 1e-3"
                ));
            }
            if dark_smape_p999 >= 0.01 {
                fail.push(format!("R32F dark_smape_p999={:.4}% >= 1%", dark_smape_p999 * 100.0));
            }
            if dark_smape_max >= 0.05 {
                fail.push(format!("R32F dark_smape_max={:.4}% >= 5%", dark_smape_max * 100.0));
            }
            if signed_me.abs() >= 1e-5 {
                fail.push(format!("R32F |ME|={:.3e} >= 1e-5", signed_me.abs()));
            }
            if ev4_psnr_db < 50.0 {
                fail.push(format!("R32F EV+4 PSNR={ev4_psnr_db:.2} dB < 50 dB"));
            }
            if ev6_psnr_db < 50.0 {
                fail.push(format!("R32F EV+6 PSNR={ev6_psnr_db:.2} dB < 50 dB"));
            }
            if ev4_max_de >= 2.0 || ev6_max_de >= 2.0 {
                fail.push(format!("R32F EV+4/6 max_deltaE=({ev4_max_de:.2}, {ev6_max_de:.2}) >= 2.0"));
            }
        }
        MetricDomain::R16Float { .. } => {
            if ulp_p999 > 1 {
                fail.push(format!("R16F p99.9 ULP={ulp_p999} > 1"));
            }
            if ulp_max > 2 {
                fail.push(format!("R16F max ULP={ulp_max} > 2"));
            }
            if signed_me.abs() >= 1e-4 {
                fail.push(format!("R16F |ME|={:.3e} >= 1e-4", signed_me.abs()));
            }
            if ev4_psnr_db < 50.0 || ev6_psnr_db < 50.0 {
                fail.push(format!("R16F EV+4/6 PSNR=({ev4_psnr_db:.2}, {ev6_psnr_db:.2}) < 50 dB"));
            }
        }
        MetricDomain::R11G11B10Float | MetricDomain::R9G9B9E5SharedExp => {
            if ulp_zero_pct < 99.5 {
                fail.push(format!("{:?} 0-ULP={ulp_zero_pct:.3}% < 99.5%", domain));
            }
            if ulp_max > 2 || (ulp_max == 2 && ulp_gt1_pct > 0.01) {
                fail.push(format!("{:?} max_ulp={ulp_max} (>1 ULP pct={ulp_gt1_pct:.4}%)", domain));
            }
            if mean_ulp_signed.abs() >= 0.05 {
                fail.push(format!("{:?} |ME_ulp|={:.4} >= 0.05 ULP", domain, mean_ulp_signed.abs()));
            }
            if ev4_psnr_db < 48.0 || ev6_psnr_db < 48.0 {
                fail.push(format!("{:?} EV+4/6 PSNR=({ev4_psnr_db:.2}, {ev6_psnr_db:.2}) < 48 dB", domain));
            }
        }
        MetricDomain::Unorm8 { .. } | MetricDomain::Snorm8 { .. } => {
            if ulp_zero_pct < 99.5 {
                fail.push(format!("UNORM8 0-LSB={ulp_zero_pct:.3}% < 99.5%"));
            }
            if ulp_max > 1 {
                fail.push(format!("UNORM8 max_lsb={ulp_max} > 1"));
            }
            if psnr_db < 54.0 {
                fail.push(format!("UNORM8 PSNR={psnr_db:.2} dB < 54 dB"));
            }
            if mean_ulp_signed.abs() >= 0.02 {
                fail.push(format!("UNORM8 |ME_lsb|={:.4} >= 0.02 LSB", mean_ulp_signed.abs()));
            }
        }
        MetricDomain::Unorm10A2
        | MetricDomain::Unorm16 { .. }
        | MetricDomain::Snorm16 { .. } => {
            if ulp_p999 > 1 {
                fail.push(format!("UNORM10/16 p99.9 LSB={ulp_p999} > 1"));
            }
            if psnr_db < 60.0 {
                fail.push(format!("UNORM10/16 PSNR={psnr_db:.2} dB < 60 dB"));
            }
            if mean_ulp_signed.abs() >= 0.02 {
                fail.push(format!("UNORM10/16 |ME_lsb|={:.4} >= 0.02 LSB", mean_ulp_signed.abs()));
            }
        }
        MetricDomain::IntegerBits => bail!("unreachable"),
    }

    let imgs = gen_img.then_some(DiffImages {
        width: effective_w as u32,
        height: effective_h as u32,
        amp_diff_rgb: amp_rgb,
        ev4_diff_rgb: ev4_rgb,
    });

    Ok((
        EvalReport {
            domain: format!("{:?}(fmt={dxgi_fmt})", domain),
            passed: fail.is_empty(),
            fail_reasons: fail,
            total_elements: total_elems,
            total_channels: total_ch,
            nan_inf_count: nan_inf,
            preexisting_nan_inf_count: preexisting_nan_inf,
            dark_black_dots: black_dots,
            mae,
            signed_me,
            max_abs_err: max_abs,
            max_rel_err_gt1: max_rel_gt1,
            dark_smape_p999,
            dark_smape_max,
            ulp_p999,
            ulp_max,
            ulp_zero_pct,
            ulp_gt1_pct,
            mean_ulp_signed,
            psnr_db,
            ev4_psnr_db,
            ev6_psnr_db,
            ev4_max_de,
            ev6_max_de,
            bit_mismatches: 0,
            top_diffs,
        },
        imgs,
    ))
}
