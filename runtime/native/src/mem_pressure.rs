//! Pure-Native Live VRAM & System RAM Pressure Monitor and Pool/Cache Trim Coordinator.
//!
//! Reads real DXGI `IDXGIAdapter3::QueryVideoMemoryInfo` (`LOCAL` & `NON_LOCAL`) and Windows
//! `GlobalMemoryStatusEx` periodically (~every 30 frames from `present.rs`, zero hot-path overhead)
//! and publishes a lock-free `PressureLevel` used solely to shrink native idle pools & caches
//! (placed/tile heaps, buffer slabs, RTAS slabs/standby LRU, PSO LRU, `vmem` warm cache,
//! command allocators) — NEVER downgrading rendering quality, resolution, mip bias, or RT features.
//!
//! Default-OFF diagnostic switch:
//!   `GTA6_DIAG_PRESSURE_BUDGET_MB=<MiB>` — narrows ONLY the effective VRAM budget threshold used
//!   by `classify_pressure` so low-VRAM pool-shrinking behavior (e.g. 8 GiB budget pressure) can
//!   be verified on higher-VRAM GPUs without forging DXGI query values or changing visual quality.

use std::fmt::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

use crate::{big0, buffer, cmdlist, device, dxr, dxr_geom_sidecar, image, pipeline, safety, tex_cooked, vmem};

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum PressureLevel {
    Normal = 0,
    Moderate = 1,
    High = 2,
    Critical = 3,
}

impl PressureLevel {
    #[inline]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Normal,
            1 => Self::Moderate,
            2 => Self::High,
            _ => Self::Critical,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Moderate => "MODERATE",
            Self::High => "HIGH",
            Self::Critical => "CRITICAL",
        }
    }
}

static CURRENT_LEVEL: AtomicU8 = AtomicU8::new(0);
static DOWNGRADE_STREAK: AtomicU8 = AtomicU8::new(0);
static UPGRADE_MODERATE_STREAK: AtomicU8 = AtomicU8::new(0);
static LAST_LOCAL_USAGE: AtomicU64 = AtomicU64::new(0);
static LAST_LOCAL_BUDGET: AtomicU64 = AtomicU64::new(0);
static LAST_NONLOCAL_USAGE: AtomicU64 = AtomicU64::new(0);
static LAST_NONLOCAL_BUDGET: AtomicU64 = AtomicU64::new(0);
static LAST_AVAIL_PHYS: AtomicU64 = AtomicU64::new(0);
static LAST_TOTAL_PHYS: AtomicU64 = AtomicU64::new(0);
static LAST_POLL_FRAME: AtomicU64 = AtomicU64::new(0);
static TRIM_EVENTS_TOTAL: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn level() -> PressureLevel {
    PressureLevel::from_u8(CURRENT_LEVEL.load(Ordering::Acquire))
}

#[inline]
fn effective_vram_budget(local_budget: u64, diag_budget_cap: u64) -> u64 {
    if diag_budget_cap > 0 && local_budget > 0 {
        local_budget.min(diag_budget_cap)
    } else if diag_budget_cap > 0 {
        diag_budget_cap
    } else {
        local_budget
    }
}

/// Returns `true` when local DXGI VRAM usage is >= 75% of the effective budget (respecting
/// `GTA6_DIAG_PRESSURE_BUDGET_MB`). Used to distinguish real VRAM tightness from soft RAM-only
/// `Moderate` dips so 16+ GiB GPUs with 6+ GiB free VRAM do not nuke spare/idle VRAM heaps.
#[inline]
pub fn is_local_vram_tight() -> bool {
    let usage = LAST_LOCAL_USAGE.load(Ordering::Relaxed);
    let budget = effective_vram_budget(
        LAST_LOCAL_BUDGET.load(Ordering::Relaxed),
        diag_pressure_budget_bytes(),
    );
    budget > 0 && usage.saturating_mul(100) / budget >= 75
}

/// Default PC Mip-stream record retention floor (ms) when `PressureLevel::Normal`.
/// Vanilla Xbox uses `0x1f4` (500 ms) in `tex_stream_records_expire_q` (`0x04e463f0`) and
/// Map 3 (`0x021f9640`), causing 360-degree fast camera turns to thrash 1024/512 mips even
/// with >7 GiB free VRAM. Reverts immediately to vanilla `timeout_ms` under any non-Normal
/// pressure level (zero quality/mip downgrade).
pub const DEFAULT_TEX_STREAM_RETAIN_MS: u32 = 6_000;
pub const MAX_TEX_STREAM_RETAIN_MS: u32 = 30_000;

/// Configured PC Mip-stream retention floor (ms) when `PressureLevel::Normal`.
/// Optional diagnostic override: `GTA6_DIAG_TEX_RETAIN_MS` (`0` = vanilla 500 ms, `1..=30000` ms).
#[inline]
pub fn configured_tex_stream_retain_ms() -> u32 {
    static RETAIN_MS: OnceLock<u32> = OnceLock::new();
    *RETAIN_MS.get_or_init(|| match std::env::var("GTA6_DIAG_TEX_RETAIN_MS") {
        Ok(val) => {
            let parsed = val
                .trim()
                .parse::<u32>()
                .unwrap_or(DEFAULT_TEX_STREAM_RETAIN_MS)
                .min(MAX_TEX_STREAM_RETAIN_MS);
            safety::log_line(&format!(
                "MEM_PRESSURE: diagnostic GTA6_DIAG_TEX_RETAIN_MS={parsed} ms (normal-pressure mip stream retention floor)"
            ));
            parsed
        }
        Err(_) => DEFAULT_TEX_STREAM_RETAIN_MS,
    })
}

/// Active PC Mip-stream retention floor (ms): returns configured retention when VRAM/RAM pressure
/// is `Normal`, and `0` (vanilla Xbox timeout immediately) under `Moderate`/`High`/`Critical`.
#[inline]
pub fn tex_stream_retain_floor_ms() -> u32 {
    if CURRENT_LEVEL.load(Ordering::Relaxed) == PressureLevel::Normal as u8 {
        configured_tex_stream_retain_ms()
    } else {
        0
    }
}

/// Pure evaluator for `tex_stream_records_expire_q` (`0x04e467d0`): preserves immediate expiry
/// (`timeout_ms == 0`) and vanilla timeouts larger than `retain_floor_ms`, while lifting short
/// out-of-frustum timeouts (e.g. 500 ms) to `retain_floor_ms` when memory pressure is `Normal`.
#[inline]
pub const fn tex_stream_is_expired_eval(age_ms: u16, timeout_ms: u16, retain_floor_ms: u32) -> bool {
    if timeout_ms == 0 {
        return true;
    }
    let floor = if retain_floor_ms > MAX_TEX_STREAM_RETAIN_MS {
        MAX_TEX_STREAM_RETAIN_MS
    } else {
        retain_floor_ms
    };
    let t = timeout_ms as u32;
    let eff = if t >= floor { t } else { floor };
    (age_ms as u32) >= eff
}

/// Pure evaluator for Map 3 streaming record expiry (`0x021f9640`, vanilla hardcoded `0x1f4` = 500 ms).
#[inline]
pub const fn tex_stream_map3_is_expired_eval(age_ms: u32, retain_floor_ms: u32) -> bool {
    let floor = if retain_floor_ms > MAX_TEX_STREAM_RETAIN_MS {
        MAX_TEX_STREAM_RETAIN_MS
    } else {
        retain_floor_ms
    };
    let eff = if floor > 500 { floor } else { 500 };
    age_ms >= eff
}

/// Native replacement for `0x04e467d0` (`is_expired(cx=age_ms, dx=timeout_ms) -> al`).
#[inline]
pub fn tex_stream_is_expired(age_ms: u16, timeout_ms: u16) -> u8 {
    u8::from(tex_stream_is_expired_eval(
        age_ms,
        timeout_ms,
        tex_stream_retain_floor_ms(),
    ))
}

/// Native replacement for `0x021f9640` (`map3_is_expired(ecx=age_ms) -> al`).
#[inline]
pub fn tex_stream_map3_is_expired(age_ms: u32) -> u8 {
    u8::from(tex_stream_map3_is_expired_eval(
        age_ms,
        tex_stream_retain_floor_ms(),
    ))
}

const RVA_TEX_MIP_DESC_TABLE: usize = 0x09c3_e1d0;
const RVA_TEX_SLOT_TABLE_PTR: usize = 0x09c3_e108;
const RVA_TEX_BATCH_LIM_90: usize = 0x09c3_e1c0;
const RVA_TEX_BATCH_LIM_70: usize = 0x09c3_e1c4;
const RVA_TEX_BATCH_LIM_74: usize = 0x09c3_e1c8;
const RVA_TEX_POOL1_LIMIT: usize = 0x09c3_e060;
const RVA_TEX_POOL1_USED: usize = 0x098d_26d8;
const RVA_TEX_ENTRY_POOL_PTR: usize = 0x098d_26a0;
const TEX_POOL1_MIN_FREE_BYTES: u64 = 768 * MIB;
const TEX_DEMOTE_GAP_RESET_MS: u32 = 500;

fn slot_demote_track() -> &'static [AtomicU64] {
    static TRACK: OnceLock<Box<[AtomicU64]>> = OnceLock::new();
    TRACK.get_or_init(|| {
        let mut v = Vec::with_capacity(65_536);
        for _ in 0..65_536 {
            v.push(AtomicU64::new(0));
        }
        v.into_boxed_slice()
    })
}

#[inline]
fn monotonic_ms_nonzero() -> u32 {
    static FREQ_U64: OnceLock<u64> = OnceLock::new();
    let freq = *FREQ_U64.get_or_init(|| (crate::present::qpc_freq_hz() as u64).max(1));
    let raw = crate::present::qpc_now_raw() as u128;
    let ms = ((raw * 1000) / (freq as u128)) as u32;
    if ms == 0 { 1 } else { ms }
}

/// Pure hysteresis state machine for List 2 (DEMOTE) / List 3 (EVICT) deferral in `0x000fcf00`.
/// Tracks `(first_seen_ms, last_seen_ms)` packed in `u64`. A gap > 500 ms means the texture left
/// List 2/3 (re-promoted or freshly loaded), starting a fresh retention window on the next demote.
/// Returns `(defer, new_packed)`.
#[inline]
pub const fn tex_stream_demote_defer_eval(
    prev_packed: u64,
    now_ms: u32,
    retain_floor_ms: u32,
) -> (bool, u64) {
    if retain_floor_ms == 0 {
        return (false, 0);
    }
    let floor = if retain_floor_ms > MAX_TEX_STREAM_RETAIN_MS {
        MAX_TEX_STREAM_RETAIN_MS
    } else {
        retain_floor_ms
    };
    let first = (prev_packed >> 32) as u32;
    let last = (prev_packed & 0xFFFF_FFFF) as u32;
    let ts = if now_ms == 0 { 1 } else { now_ms };
    if last == 0 || ts.wrapping_sub(last) > TEX_DEMOTE_GAP_RESET_MS {
        let packed = ((ts as u64) << 32) | (ts as u64);
        return (true, packed);
    }
    if ts.wrapping_sub(first) < floor {
        let packed = ((first as u64) << 32) | (ts as u64);
        (true, packed)
    } else {
        (false, 0)
    }
}

/// Exact vanilla `0x000fcf00` residency-request eligibility check (pure helper for unit testing).
#[inline]
pub const fn tex_stream_can_process_vanilla_eval(
    desc_dword0: u32,
    desc_dword4: u32,
    slot_in_flight: u16,
    slot_cur_band: u8,
    batch_90: u32,
    lim_90: u32,
    batch_70: u32,
    lim_70: u32,
    batch_74: u32,
    lim_74: u32,
    target_band: u8,
    flush: u8,
) -> bool {
    let esi = (desc_dword4 >> 24) & 7;
    if flush == 0 {
        if (slot_cur_band == 0 || esi >= target_band as u32) && batch_90 >= lim_90 {
            return false;
        }
        if batch_70 >= lim_70 {
            return false;
        }
        if batch_74 > lim_74 {
            return false;
        }
    }
    if slot_in_flight == 0 || esi == 0 {
        return true;
    }
    if esi != 1 {
        return false;
    }
    // Matches `and ecx, 7; cmp dword ptr [r10], 0x10000000; sbb ecx, -1; cmp ecx, 1`:
    // CF = (desc_dword0 < 0x1000_0000), ecx = (desc_dword4 & 7) + 1 - CF.
    let mut c = desc_dword4 & 7;
    if desc_dword0 >= 0x1000_0000 {
        c += 1;
    }
    c == 1
}

/// Native replacement for `0x000fcf00` (`tex_stream_can_process`, single caller `0x04f9a4c8` inside
/// `drain_list 0x04f9a3d0`). Defers List 2 (DEMOTE) and List 3 (EVICT) drains for
/// `tex_stream_retain_floor_ms()` under `PressureLevel::Normal` whenever Pool1 has >= 768 MiB
/// headroom, the `TexStreamEntry` pool is < 75% full, and `flush == 0`. Uses RAGE's native
/// defer-to-tail return-0 path so textures remain 100% resident in Pool1 & VRAM and resurrect
/// instantaneously via `0x00018760` / `0x04dabda0` if the camera turns back.
pub unsafe fn tex_stream_can_process(
    tex_hdr: u32,
    slot_idx: u16,
    req_batch: *const u8,
    target_band: u8,
    flush: u8,
) -> u8 {
    let base = crate::big0::exe_base();
    if base == 0 || req_batch.is_null() {
        return 0;
    }
    let slot_table = unsafe { *((base + RVA_TEX_SLOT_TABLE_PTR) as *const *const u8) };
    if slot_table.is_null() {
        return 0;
    }
    let slot = unsafe { slot_table.add((slot_idx as usize) * 16) };
    let slot_in_flight = unsafe { *(slot.add(0x0a) as *const u16) };
    let slot_cur_band = unsafe { *slot.add(0x0c) };
    let slot_submitted_band = unsafe { *slot.add(0x0d) };

    let track = slot_demote_track();
    let slot_track = &track[slot_idx as usize];

    if target_band < slot_submitted_band {
        // List 2 (DEMOTE) or List 3 (EVICT): check all immediate-drain safety bypasses first.
        let mut floor_ms = if flush != 0 {
            0
        } else {
            tex_stream_retain_floor_ms()
        };
        if floor_ms > 0 {
            let pool1_limit = unsafe { *((base + RVA_TEX_POOL1_LIMIT) as *const u64) };
            let pool1_used = unsafe { *((base + RVA_TEX_POOL1_USED) as *const u64) };
            if pool1_limit > 0 && pool1_limit.saturating_sub(pool1_used) < TEX_POOL1_MIN_FREE_BYTES
            {
                floor_ms = 0;
            }
        }
        if floor_ms > 0 {
            let entry_pool = unsafe { *((base + RVA_TEX_ENTRY_POOL_PTR) as *const *const u8) };
            if !entry_pool.is_null() {
                let cap = unsafe { *(entry_pool.add(0x0c) as *const u32) } as u64;
                let live = unsafe { *(entry_pool.add(0x10) as *const u32) } as u64;
                if cap > 0 && live.saturating_mul(4) >= cap.saturating_mul(3) {
                    floor_ms = 0;
                }
            }
        }
        let prev = slot_track.load(Ordering::Relaxed);
        let (defer, next) = tex_stream_demote_defer_eval(prev, monotonic_ms_nonzero(), floor_ms);
        if next != prev {
            slot_track.store(next, Ordering::Relaxed);
        }
        if defer {
            return 0;
        }
    } else if slot_track.load(Ordering::Relaxed) != 0 {
        // List 0 (INIT) or List 1 (PROMOTE): clear any prior demote timestamp immediately.
        slot_track.store(0, Ordering::Relaxed);
    }

    let mip_desc = (base + RVA_TEX_MIP_DESC_TABLE + ((tex_hdr & 0xfff) as usize) * 0x38) as *const u8;
    let desc_dword0 = unsafe { *(mip_desc as *const u32) };
    let desc_dword4 = unsafe { *(mip_desc.add(4) as *const u32) };
    let batch_90 = unsafe { *(req_batch.add(0x90) as *const u32) };
    let batch_70 = unsafe { *(req_batch.add(0x70) as *const u32) };
    let batch_74 = unsafe { *(req_batch.add(0x74) as *const u32) };
    let lim_90 = unsafe { *((base + RVA_TEX_BATCH_LIM_90) as *const u32) };
    let lim_70 = unsafe { *((base + RVA_TEX_BATCH_LIM_70) as *const u32) };
    let lim_74 = unsafe { *((base + RVA_TEX_BATCH_LIM_74) as *const u32) };

    u8::from(tex_stream_can_process_vanilla_eval(
        desc_dword0,
        desc_dword4,
        slot_in_flight,
        slot_cur_band,
        batch_90,
        lim_90,
        batch_70,
        lim_70,
        batch_74,
        lim_74,
        target_band,
        flush,
    ))
}

/// Optional default-OFF diagnostic pressure cap (`GTA6_DIAG_PRESSURE_BUDGET_MB`, in bytes).
/// Only narrows the pool-shrinking trigger threshold; never alters DXGI returns or visual quality.
#[inline]
pub fn diag_pressure_budget_bytes() -> u64 {
    static CAP: OnceLock<u64> = OnceLock::new();
    *CAP.get_or_init(|| {
        let mb = std::env::var("GTA6_DIAG_PRESSURE_BUDGET_MB")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&v| v >= 2048)
            .unwrap_or(0);
        if mb > 0 {
            safety::log_line(&format!(
                "MEM_PRESSURE: diagnostic pool-trim budget threshold active: {mb} MiB (zero quality/DXGI changes)"
            ));
        }
        mb.saturating_mul(MIB)
    })
}

/// Pure pressure classification with hysteresis thresholds (percent of effective VRAM budget,
/// available physical RAM, and DXGI NonLocal SysRAM).
pub fn classify_pressure(
    local_usage: u64,
    local_budget: u64,
    nonlocal_usage: u64,
    avail_phys: u64,
    diag_budget_cap: u64,
    prev: PressureLevel,
) -> PressureLevel {
    let eff_budget = effective_vram_budget(local_budget, diag_budget_cap);
    let vram_pct = if eff_budget > 0 {
        local_usage.saturating_mul(100) / eff_budget
    } else {
        0
    };

    // Upgrade thresholds:
    //   Critical: VRAM >= 97% OR avail_phys < 1024 MiB
    //   High:     VRAM >= 90% OR avail_phys < 1800 MiB
    //             OR (VRAM >= 82% AND nonlocal >= 2048 MiB)
    //             OR (avail_phys < 4096 MiB AND nonlocal >= 2816 MiB)
    //             OR nonlocal >= 5120 MiB
    //   Moderate: VRAM >= 80% OR avail_phys < 3072 MiB
    //             OR (VRAM >= 75% AND nonlocal >= 1600 MiB)
    //             OR (avail_phys < 4608 MiB AND nonlocal >= 2560 MiB)
    //             OR nonlocal >= 4096 MiB
    // Gating normal NonLocal spillover (1.4-3.5 GiB) by local VRAM % (>= 75%/82%) or genuinely
    // tight system RAM (< 4.5/4.0 GiB free) preserves full protection on 8/12 GiB GPUs and
    // 16 GiB RAM PCs while preventing false-positive NORMAL -> MODERATE heap-wipe flapping on
    // 32 GiB RAM + 16 GiB VRAM PCs during heavy city streaming (~5.8 GiB free RAM, ~60% VRAM,
    // ~2.26 GiB NonLocal).
    let raw = if vram_pct >= 97 || (avail_phys > 0 && avail_phys < 1024 * MIB) {
        PressureLevel::Critical
    } else if vram_pct >= 90
        || (avail_phys > 0 && avail_phys < 1800 * MIB)
        || (vram_pct >= 82 && nonlocal_usage >= 2048 * MIB)
        || (avail_phys > 0 && avail_phys < 4096 * MIB && nonlocal_usage >= 2816 * MIB)
        || nonlocal_usage >= 5120 * MIB
    {
        PressureLevel::High
    } else if vram_pct >= 80
        || (avail_phys > 0 && avail_phys < 3072 * MIB)
        || (vram_pct >= 75 && nonlocal_usage >= 1600 * MIB)
        || (avail_phys > 0 && avail_phys < 4608 * MIB && nonlocal_usage >= 2560 * MIB)
        || nonlocal_usage >= 4096 * MIB
    {
        PressureLevel::Moderate
    } else {
        PressureLevel::Normal
    };

    if raw >= prev {
        return raw;
    }

    // Hysteresis band (-4% VRAM / +256..512 MiB RAM / -256..512 MiB NonLocal) prevents border thrash.
    let hold_critical = vram_pct >= 93 || (avail_phys > 0 && avail_phys < 1280 * MIB);
    let hold_high = vram_pct >= 86
        || (avail_phys > 0 && avail_phys < 2048 * MIB)
        || (vram_pct >= 78 && nonlocal_usage >= 1792 * MIB)
        || (avail_phys > 0 && avail_phys < 4608 * MIB && nonlocal_usage >= 2560 * MIB)
        || nonlocal_usage >= 4608 * MIB;
    let hold_moderate = vram_pct >= 76
        || (avail_phys > 0 && avail_phys < 3328 * MIB)
        || (vram_pct >= 71 && nonlocal_usage >= 1344 * MIB)
        || (avail_phys > 0 && avail_phys < 5120 * MIB && nonlocal_usage >= 2304 * MIB)
        || nonlocal_usage >= 3584 * MIB;

    match prev {
        PressureLevel::Critical if hold_critical => PressureLevel::Critical,
        PressureLevel::Critical | PressureLevel::High if hold_high => PressureLevel::High,
        PressureLevel::Critical | PressureLevel::High | PressureLevel::Moderate
            if hold_moderate =>
        {
            PressureLevel::Moderate
        }
        _ => raw,
    }
}

/// Target PSO LRU cap scaled solely by live pressure when `GTA6_PSO_LRU_CAP` is not user-pinned.
#[inline]
pub fn pso_lru_effective_cap(base_cap: usize, user_overridden: bool) -> usize {
    if base_cap == 0 || user_overridden {
        return base_cap;
    }
    match level() {
        PressureLevel::Normal => base_cap,
        PressureLevel::Moderate => base_cap.min(2048),
        PressureLevel::High => base_cap.min(1280),
        PressureLevel::Critical => base_cap.min(1024),
    }
}

#[inline]
fn query_os_phys_mem() -> (u64, u64) {
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        (ms.ullAvailPhys, ms.ullTotalPhys)
    } else {
        (0, 0)
    }
}

/// Pure state-transition filter for `poll_and_trim`:
/// - Hard escalations (`High`/`Critical`, or `Moderate` when local VRAM is already >= 75%)
///   apply immediately on poll 1.
/// - Soft `Normal -> Moderate` escalations when local VRAM < 75% (e.g. transient OS RAM dip
///   during a streaming burst) require 2 consecutive polls (60 frames) before triggering trims.
/// - Downgrades require 4 consecutive polls (120 frames).
pub(crate) fn step_pressure_transition(
    prev: PressureLevel,
    cand: PressureLevel,
    local_vram_tight: bool,
    up_streak: &mut u8,
    down_streak: &mut u8,
) -> PressureLevel {
    if cand > prev {
        *down_streak = 0;
        if prev == PressureLevel::Normal && cand == PressureLevel::Moderate && !local_vram_tight {
            *up_streak = up_streak.saturating_add(1);
            if *up_streak >= 2 {
                *up_streak = 0;
                cand
            } else {
                prev
            }
        } else {
            *up_streak = 0;
            cand
        }
    } else if cand < prev {
        *up_streak = 0;
        *down_streak = down_streak.saturating_add(1);
        if *down_streak >= 4 {
            *down_streak = 0;
            cand
        } else {
            prev
        }
    } else {
        *up_streak = 0;
        *down_streak = 0;
        prev
    }
}

/// Polled periodically from `present.rs` (~every 30 frames). Updates live pressure level and
/// runs non-blocking pool/cache trimming across all native subsystems.
pub fn poll_and_trim(frame: u64) {
    if safety::is_submission_frozen() {
        return;
    }
    let prev_f = LAST_POLL_FRAME.load(Ordering::Relaxed);
    if frame > 1 && frame.saturating_sub(prev_f) < 30 {
        return;
    }
    LAST_POLL_FRAME.store(frame, Ordering::Relaxed);

    let (mut loc_usage, mut loc_budget, mut nl_usage, mut nl_budget) = (0u64, 0u64, 0u64, 0u64);
    if let Some(g) = device::try_gpu() {
        let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
        }
        .is_ok()
        {
            loc_usage = loc.CurrentUsage;
            loc_budget = loc.Budget;
            LAST_LOCAL_USAGE.store(loc_usage, Ordering::Relaxed);
            LAST_LOCAL_BUDGET.store(loc_budget, Ordering::Relaxed);
        }
        let mut nl = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nl)
        }
        .is_ok()
        {
            nl_usage = nl.CurrentUsage;
            nl_budget = nl.Budget;
            LAST_NONLOCAL_USAGE.store(nl_usage, Ordering::Relaxed);
            LAST_NONLOCAL_BUDGET.store(nl_budget, Ordering::Relaxed);
        }
    }
    let (avail_phys, total_phys) = query_os_phys_mem();
    if total_phys > 0 {
        LAST_AVAIL_PHYS.store(avail_phys, Ordering::Relaxed);
        LAST_TOTAL_PHYS.store(total_phys, Ordering::Relaxed);
    }

    let prev = level();
    let diag_cap = diag_pressure_budget_bytes();
    let cand = classify_pressure(loc_usage, loc_budget, nl_usage, avail_phys, diag_cap, prev);
    let eff_b = effective_vram_budget(loc_budget, diag_cap);
    let vram_tight = eff_b > 0 && loc_usage.saturating_mul(100) / eff_b >= 75;
    let mut up_s = UPGRADE_MODERATE_STREAK.load(Ordering::Relaxed);
    let mut dn_s = DOWNGRADE_STREAK.load(Ordering::Relaxed);
    let next = step_pressure_transition(prev, cand, vram_tight, &mut up_s, &mut dn_s);
    UPGRADE_MODERATE_STREAK.store(up_s, Ordering::Relaxed);
    DOWNGRADE_STREAK.store(dn_s, Ordering::Relaxed);

    if next != prev {
        CURRENT_LEVEL.store(next as u8, Ordering::Release);
        safety::log_line(&format!(
            "MEM_PRESSURE transition: {} -> {} at frame #{frame} | vram_local={:.1}/{:.1}MiB (eff_budget={:.1}MiB) nonlocal={:.1}MiB avail_ram={:.1}/{:.1}MiB",
            prev.as_str(),
            next.as_str(),
            loc_usage as f64 / MIB as f64,
            loc_budget as f64 / MIB as f64,
            eff_b as f64 / MIB as f64,
            nl_usage as f64 / MIB as f64,
            avail_phys as f64 / MIB as f64,
            total_phys as f64 / MIB as f64,
        ));
    }

    // Update DXR pressure flags (strictly using real DXGI over-budget for RTAS soft-cap guard,
    // NEVER lowering RTAS build caps on `diag_cap`!) and run non-blocking idle/cache trims.
    let real_dxgi_over = loc_budget > 0 && loc_usage > loc_budget;
    dxr::sync_pressure_state(next, real_dxgi_over);
    vmem::set_warm_cache_for_pressure(next);
    if next >= PressureLevel::Moderate || prev != next {
        TRIM_EVENTS_TOTAL.fetch_add(1, Ordering::Relaxed);
        tex_cooked::trim_idle_heaps_for_pressure(next);
        buffer::trim_idle_pools_for_pressure(next);
        dxr::trim_for_pressure(next);
        crate::dxr_geom_sidecar::trim_for_pressure(next);
        cmdlist::trim_idle_allocators_for_pressure(next);
    }
}

/// Zero-idle-overhead live memory & VRAM ledger snapshot captured on demand (e.g. F9 mark).
#[derive(Clone, Copy, Default)]
pub struct LiveMemLedgerSnapshot {
    pub pressure_level: u8,
    pub diag_pressure_budget_mb: f64,
    pub dxgi_local_mb: f64,
    pub dxgi_local_budget_mb: f64,
    pub dxgi_nonlocal_mb: f64,
    pub dxgi_nonlocal_budget_mb: f64,
    pub ws_mb: f64,
    pub peak_ws_mb: f64,
    pub commit_mb: f64,
    pub peak_commit_mb: f64,
    pub avail_phys_mb: f64,
    pub total_phys_mb: f64,
    pub pool1_live_mb: f64,
    pub pool1_warm_mb: f64,
    pub pool1_r6_saved_mb: f64,
    pub pool1_r6_released_pages: u64,
    pub big0_mb: f64,
    pub tex_placed_alloc_mb: f64,
    pub tex_placed_live_mb: f64,
    pub tex_placed_idle_mb: f64,
    pub tex_small_alloc_mb: f64,
    pub tex_small_live_mb: f64,
    pub tex_tile_alloc_mb: f64,
    pub tex_tile_live_mb: f64,
    pub tex_tile_idle_mb: f64,
    pub tex_committed_mb: f64,
    pub tex_spare_mb: f64,
    pub buf_default_slab_alloc_mb: f64,
    pub buf_default_slab_used_mb: f64,
    pub buf_placed_alloc_mb: f64,
    pub buf_placed_idle_mb: f64,
    pub buf_upload_slab_alloc_mb: f64,
    pub buf_upload_slab_used_mb: f64,
    pub buf_default_ded_mb: f64,
    pub buf_readback_ded_mb: f64,
    pub img_default_rt_ds_uav_mb: f64,
    pub rtas_slab_alloc_mb: f64,
    pub rtas_slab_used_mb: f64,
    pub rtas_slab_free_mb: f64,
    pub rtas_standby_mb: f64,
    pub sidecar_live_count: u64,
    pub sidecar_uploaded_mb: f64,
    pub sidecar_evicted_count: u64,
    pub pso_lru_live: u64,
    pub trim_events_total: u64,
}

pub fn live_snapshot() -> LiveMemLedgerSnapshot {
    let mb = |b: u64| b as f64 / MIB as f64;
    let (mut loc_u, mut loc_b, mut nl_u, mut nl_b) = (
        LAST_LOCAL_USAGE.load(Ordering::Relaxed),
        LAST_LOCAL_BUDGET.load(Ordering::Relaxed),
        LAST_NONLOCAL_USAGE.load(Ordering::Relaxed),
        LAST_NONLOCAL_BUDGET.load(Ordering::Relaxed),
    );
    if let Some(g) = device::try_gpu() {
        let mut loc = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut loc)
        }
        .is_ok()
        {
            loc_u = loc.CurrentUsage;
            loc_b = loc.Budget;
        }
        let mut nl = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        if unsafe {
            g.adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut nl)
        }
        .is_ok()
        {
            nl_u = nl.CurrentUsage;
            nl_b = nl.Budget;
        }
    }
    let (avail_p, total_p) = query_os_phys_mem();
    let (ws_mb, peak_ws_mb, commit_mb, peak_commit_mb) = safety::process_memory_mib();

    let mut vm_st = vmem::NativeVmemStats::default();
    vmem::fill_stats(&mut vm_st);
    let (r6_saved_b, r6_pages) = vmem::r6_stats();
    let tb = tex_cooked::mem_breakdown();
    let bb = buffer::mem_breakdown();
    let (img_vram, _) = image::mem_breakdown();
    let (big0_sz, _, _) = big0::mem_info();
    let (_, rtas_alloc, rtas_free, rtas_used, _) = dxr::rtas_pool_stats();
    let rtas_standby = dxr::static_blas_standby_bytes();
    let (sc_live, sc_bytes, sc_evicted) = dxr_geom_sidecar::sidecar_mem_stats();
    let pso_live = pipeline::od_pso_lru_live();

    LiveMemLedgerSnapshot {
        pressure_level: level() as u8,
        diag_pressure_budget_mb: mb(diag_pressure_budget_bytes()),
        dxgi_local_mb: mb(loc_u),
        dxgi_local_budget_mb: mb(loc_b),
        dxgi_nonlocal_mb: mb(nl_u),
        dxgi_nonlocal_budget_mb: mb(nl_b),
        ws_mb,
        peak_ws_mb,
        commit_mb,
        peak_commit_mb,
        avail_phys_mb: mb(avail_p),
        total_phys_mb: mb(total_p),
        pool1_live_mb: mb(vm_st.live_pages.saturating_mul(65536)),
        pool1_warm_mb: mb(vmem::warm_cache_bytes()),
        pool1_r6_saved_mb: mb(r6_saved_b),
        pool1_r6_released_pages: r6_pages,
        big0_mb: mb(big0_sz),
        tex_placed_alloc_mb: mb(tb.placed_pool_heap_bytes),
        tex_placed_live_mb: mb(tb.placed_vram_live_bytes),
        tex_placed_idle_mb: mb(tb.placed_pool_idle_heap_bytes),
        tex_small_alloc_mb: mb(tb.small_pool_heap_bytes),
        tex_small_live_mb: mb(tb.small_vram_live_bytes),
        tex_tile_alloc_mb: mb(tb.tile_pool_heap_bytes),
        tex_tile_live_mb: mb(tb.sparse_tiles_live_bytes),
        tex_tile_idle_mb: mb(tb.tile_pool_idle_heap_bytes),
        tex_committed_mb: mb(tb.committed_vram_live_bytes),
        tex_spare_mb: mb(tb.spare_tex_heap_bytes + tb.spare_tile_heap_bytes),
        buf_default_slab_alloc_mb: mb(bb.default_slab_total_bytes),
        buf_default_slab_used_mb: mb(bb.default_slab_used_bytes),
        buf_placed_alloc_mb: mb(bb.placed_buf_heap_bytes),
        buf_placed_idle_mb: mb(bb.placed_buf_idle_heap_bytes),
        buf_upload_slab_alloc_mb: mb(bb.upload_slab_total_bytes),
        buf_upload_slab_used_mb: mb(bb.upload_slab_used_bytes),
        buf_default_ded_mb: mb(bb.default_ded_bytes),
        buf_readback_ded_mb: mb(bb.readback_ded_bytes),
        img_default_rt_ds_uav_mb: mb(img_vram),
        rtas_slab_alloc_mb: mb(rtas_alloc),
        rtas_slab_used_mb: mb(rtas_used),
        rtas_slab_free_mb: mb(rtas_free),
        rtas_standby_mb: mb(rtas_standby),
        sidecar_live_count: sc_live,
        sidecar_uploaded_mb: mb(sc_bytes),
        sidecar_evicted_count: sc_evicted,
        pso_lru_live: pso_live,
        trim_events_total: TRIM_EVENTS_TOTAL.load(Ordering::Relaxed),
    }
}

pub fn format_ledger_text(s: &LiveMemLedgerSnapshot) -> String {
    let mut out = String::with_capacity(1024);
    let pl = PressureLevel::from_u8(s.pressure_level).as_str();
    let _ = writeln!(out, "=== Native Memory & VRAM Ledger Snapshot ===");
    let _ = writeln!(
        out,
        "Pressure: {} (diag_budget_cap={:.0} MiB, trim_events={})",
        pl, s.diag_pressure_budget_mb, s.trim_events_total
    );
    let _ = writeln!(
        out,
        "DXGI Local VRAM:   {:.1} / {:.1} MiB | DXGI NonLocal SysRAM: {:.1} / {:.1} MiB",
        s.dxgi_local_mb, s.dxgi_local_budget_mb, s.dxgi_nonlocal_mb, s.dxgi_nonlocal_budget_mb
    );
    let _ = writeln!(
        out,
        "Process RAM:       WorkingSet={:.1} MiB (peak={:.1}) | PrivateCommit={:.1} MiB (peak={:.1}) | OS AvailPhys={:.1}/{:.1} MiB",
        s.ws_mb, s.peak_ws_mb, s.commit_mb, s.peak_commit_mb, s.avail_phys_mb, s.total_phys_mb
    );
    let _ = writeln!(
        out,
        "NativeVmem Pool1:  logical_live={:.1} MiB | warm_cache={:.1} MiB | R6_live_saved={:.1} MiB (cum_pages={})",
        s.pool1_live_mb, s.pool1_warm_mb, s.pool1_r6_saved_mb, s.pool1_r6_released_pages
    );
    let _ = writeln!(
        out,
        "CookedTex VRAM:    Placed16M={:.1}M (live={:.1}M, idle={:.1}M) | Small4K={:.1}M (live={:.1}M) | Tile8M={:.1}M (live={:.1}M, idle={:.1}M) | Committed={:.1}M | Spare={:.1}M",
        s.tex_placed_alloc_mb,
        s.tex_placed_live_mb,
        s.tex_placed_idle_mb,
        s.tex_small_alloc_mb,
        s.tex_small_live_mb,
        s.tex_tile_alloc_mb,
        s.tex_tile_live_mb,
        s.tex_tile_idle_mb,
        s.tex_committed_mb,
        s.tex_spare_mb
    );
    let _ = writeln!(
        out,
        "NativeBuf VRAM:    DefaultSlab16M={:.1}M (used={:.1}M) | PlacedBuf16M={:.1}M (idle={:.1}M) | UploadSlab32M={:.1}M (used={:.1}M) | DefaultDed={:.1}M | ReadbackDed={:.1}M | BIG0={:.1}M",
        s.buf_default_slab_alloc_mb,
        s.buf_default_slab_used_mb,
        s.buf_placed_alloc_mb,
        s.buf_placed_idle_mb,
        s.buf_upload_slab_alloc_mb,
        s.buf_upload_slab_used_mb,
        s.buf_default_ded_mb,
        s.buf_readback_ded_mb,
        s.big0_mb
    );
    let _ = writeln!(
        out,
        "DXR / RT / PSO:    RtasSlab16M={:.1}M (used={:.1}M, free={:.1}M, standby={:.1}M) | GeomSidecar=(live={}, {:.1}M, evicted={}) | ImgRT_DS_UAV={:.1}M | PsoLruLive={}",
        s.rtas_slab_alloc_mb,
        s.rtas_slab_used_mb,
        s.rtas_slab_free_mb,
        s.rtas_standby_mb,
        s.sidecar_live_count,
        s.sidecar_uploaded_mb,
        s.sidecar_evicted_count,
        s.img_default_rt_ds_uav_mb,
        s.pso_lru_live
    );
    out
}

pub fn format_ledger_json_object(s: &LiveMemLedgerSnapshot) -> String {
    let pl = PressureLevel::from_u8(s.pressure_level).as_str();
    format!(
        "{{\n    \"pressure_level\": \"{pl}\",\n    \"diag_pressure_budget_mb\": {:.1},\n    \"dxgi_local_mb\": {:.1},\n    \"dxgi_local_budget_mb\": {:.1},\n    \"dxgi_nonlocal_mb\": {:.1},\n    \"dxgi_nonlocal_budget_mb\": {:.1},\n    \"ws_mb\": {:.1},\n    \"peak_ws_mb\": {:.1},\n    \"commit_mb\": {:.1},\n    \"peak_commit_mb\": {:.1},\n    \"avail_phys_mb\": {:.1},\n    \"total_phys_mb\": {:.1},\n    \"pool1_live_mb\": {:.1},\n    \"pool1_warm_mb\": {:.1},\n    \"pool1_r6_saved_mb\": {:.1},\n    \"pool1_r6_released_pages\": {},\n    \"tex_placed_alloc_mb\": {:.1},\n    \"tex_placed_live_mb\": {:.1},\n    \"tex_placed_idle_mb\": {:.1},\n    \"tex_small_alloc_mb\": {:.1},\n    \"tex_small_live_mb\": {:.1},\n    \"tex_tile_alloc_mb\": {:.1},\n    \"tex_tile_live_mb\": {:.1},\n    \"tex_tile_idle_mb\": {:.1},\n    \"tex_committed_mb\": {:.1},\n    \"tex_spare_mb\": {:.1},\n    \"buf_default_slab_alloc_mb\": {:.1},\n    \"buf_default_slab_used_mb\": {:.1},\n    \"buf_placed_alloc_mb\": {:.1},\n    \"buf_placed_idle_mb\": {:.1},\n    \"buf_upload_slab_alloc_mb\": {:.1},\n    \"buf_upload_slab_used_mb\": {:.1},\n    \"buf_default_ded_mb\": {:.1},\n    \"buf_readback_ded_mb\": {:.1},\n    \"img_default_rt_ds_uav_mb\": {:.1},\n    \"rtas_slab_alloc_mb\": {:.1},\n    \"rtas_slab_used_mb\": {:.1},\n    \"rtas_slab_free_mb\": {:.1},\n    \"rtas_standby_mb\": {:.1},\n    \"sidecar_live_count\": {},\n    \"sidecar_uploaded_mb\": {:.1},\n    \"sidecar_evicted_count\": {},\n    \"pso_lru_live\": {},\n    \"trim_events_total\": {}\n  }}",
        s.diag_pressure_budget_mb,
        s.dxgi_local_mb,
        s.dxgi_local_budget_mb,
        s.dxgi_nonlocal_mb,
        s.dxgi_nonlocal_budget_mb,
        s.ws_mb,
        s.peak_ws_mb,
        s.commit_mb,
        s.peak_commit_mb,
        s.avail_phys_mb,
        s.total_phys_mb,
        s.pool1_live_mb,
        s.pool1_warm_mb,
        s.pool1_r6_saved_mb,
        s.pool1_r6_released_pages,
        s.tex_placed_alloc_mb,
        s.tex_placed_live_mb,
        s.tex_placed_idle_mb,
        s.tex_small_alloc_mb,
        s.tex_small_live_mb,
        s.tex_tile_alloc_mb,
        s.tex_tile_live_mb,
        s.tex_tile_idle_mb,
        s.tex_committed_mb,
        s.tex_spare_mb,
        s.buf_default_slab_alloc_mb,
        s.buf_default_slab_used_mb,
        s.buf_placed_alloc_mb,
        s.buf_placed_idle_mb,
        s.buf_upload_slab_alloc_mb,
        s.buf_upload_slab_used_mb,
        s.buf_default_ded_mb,
        s.buf_readback_ded_mb,
        s.img_default_rt_ds_uav_mb,
        s.rtas_slab_alloc_mb,
        s.rtas_slab_used_mb,
        s.rtas_slab_free_mb,
        s.rtas_standby_mb,
        s.sidecar_live_count,
        s.sidecar_uploaded_mb,
        s.sidecar_evicted_count,
        s.pso_lru_live,
        s.trim_events_total,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_thresholds_and_hysteresis_and_diag_cap() {
        let b16 = 15_000 * MIB;
        let ok_ram = 16_000 * MIB;
        // Normal under 80%
        assert_eq!(
            classify_pressure(9_000 * MIB, b16, 600 * MIB, ok_ram, 0, PressureLevel::Normal),
            PressureLevel::Normal
        );
        // Moderate at >=80% VRAM
        assert_eq!(
            classify_pressure(12_100 * MIB, b16, 600 * MIB, ok_ram, 0, PressureLevel::Normal),
            PressureLevel::Moderate
        );
        // High at >=90% VRAM
        assert_eq!(
            classify_pressure(13_600 * MIB, b16, 600 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::High
        );
        // Critical at >=97% VRAM
        assert_eq!(
            classify_pressure(14_600 * MIB, b16, 600 * MIB, ok_ram, 0, PressureLevel::High),
            PressureLevel::Critical
        );
        // Hysteresis: at 78% VRAM, stays Moderate if prev was Moderate
        assert_eq!(
            classify_pressure(11_700 * MIB, b16, 600 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::Moderate
        );
        // Drops to Normal below 76%
        assert_eq!(
            classify_pressure(11_000 * MIB, b16, 600 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::Normal
        );
        // Low available system RAM triggers Moderate/High/Critical independently
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 400 * MIB, 2_500 * MIB, 0, PressureLevel::Normal),
            PressureLevel::Moderate
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 400 * MIB, 1_500 * MIB, 0, PressureLevel::Normal),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 400 * MIB, 900 * MIB, 0, PressureLevel::Normal),
            PressureLevel::Critical
        );
        // Diagnostic 7168 MiB budget cap triggers Critical on 7.5 GiB usage even on 16 GiB GPU
        assert_eq!(
            classify_pressure(
                7_500 * MIB,
                b16,
                600 * MIB,
                ok_ram,
                7_168 * MIB,
                PressureLevel::Normal
            ),
            PressureLevel::Critical
        );
        // Roomy 16 GiB GPU (55% VRAM, 15.5 GiB free RAM) with 2.2-3.5 GiB NonLocal stays Normal
        // (regression test for session_20261224_223231 151-transition flapping at 2,203 MiB NonLocal).
        assert_eq!(
            classify_pressure(8_500 * MIB, b16, 2_250 * MIB, ok_ram, 0, PressureLevel::Normal),
            PressureLevel::Normal
        );
        assert_eq!(
            classify_pressure(10_500 * MIB, b16, 3_200 * MIB, ok_ram, 0, PressureLevel::Normal),
            PressureLevel::Normal
        );
        // Low-VRAM GPU (e.g. 8 GiB / 7.2 GiB budget) with >=75%/82% VRAM + NonLocal spillover
        // enters Moderate / High cleanly to shrink idle pools before VRAM exhaustion.
        let b8 = 7_200 * MIB;
        assert_eq!(
            classify_pressure(5_450 * MIB, b8, 1_650 * MIB, ok_ram, 0, PressureLevel::Normal),
            PressureLevel::Moderate
        );
        // Hysteresis holds Moderate at 72% VRAM + 1,400 MiB NonLocal, drops below 71% or 1,344 MiB.
        assert_eq!(
            classify_pressure(5_200 * MIB, b8, 1_400 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::Moderate
        );
        assert_eq!(
            classify_pressure(5_000 * MIB, b8, 1_400 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::Normal
        );
        assert_eq!(
            classify_pressure(5_950 * MIB, b8, 2_100 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure(5_650 * MIB, b8, 1_850 * MIB, ok_ram, 0, PressureLevel::High),
            PressureLevel::High
        );
        // BUG #13 exact player snapshot (32 GiB RAM, RX 9070 XT 16 GiB): 60.2% VRAM,
        // 2,260 MiB NonLocal, 5,858 MiB free RAM MUST stay Normal (no false MODERATE heap wipe).
        assert_eq!(
            classify_pressure(
                9_277 * MIB,
                15_419 * MIB,
                2_260 * MIB,
                5_858 * MIB,
                0,
                PressureLevel::Normal
            ),
            PressureLevel::Normal
        );
        // Tight system RAM (<4.5 GiB / <4.0 GiB free) + elevated NonLocal still triggers Moderate/High.
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 2_600 * MIB, 4_200 * MIB, 0, PressureLevel::Normal),
            PressureLevel::Moderate
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 2_400 * MIB, 4_800 * MIB, 0, PressureLevel::Moderate),
            PressureLevel::Moderate
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 2_200 * MIB, 5_300 * MIB, 0, PressureLevel::Moderate),
            PressureLevel::Normal
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 2_900 * MIB, 3_500 * MIB, 0, PressureLevel::Moderate),
            PressureLevel::High
        );
        // Soft Normal -> Moderate confirmation streak requires 2 polls when local VRAM < 75%,
        // whereas VRAM-tight Moderate or High escalates immediately on poll 1.
        let (mut up_s, mut dn_s) = (0u8, 0u8);
        assert_eq!(
            step_pressure_transition(PressureLevel::Normal, PressureLevel::Moderate, false, &mut up_s, &mut dn_s),
            PressureLevel::Normal
        );
        assert_eq!(up_s, 1);
        assert_eq!(
            step_pressure_transition(PressureLevel::Normal, PressureLevel::Moderate, false, &mut up_s, &mut dn_s),
            PressureLevel::Moderate
        );
        assert_eq!(up_s, 0);
        // Immediate escalation when local VRAM is tight (>= 75%) or High.
        assert_eq!(
            step_pressure_transition(PressureLevel::Normal, PressureLevel::Moderate, true, &mut up_s, &mut dn_s),
            PressureLevel::Moderate
        );
        assert_eq!(
            step_pressure_transition(PressureLevel::Normal, PressureLevel::High, false, &mut up_s, &mut dn_s),
            PressureLevel::High
        );
        // Unconditional extreme NonLocal backstop (4 GiB / 5 GiB) with wide 512 MiB hysteresis.
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 4_100 * MIB, ok_ram, 0, PressureLevel::Normal),
            PressureLevel::Moderate
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 3_700 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::Moderate
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 3_400 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::Normal
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 5_200 * MIB, ok_ram, 0, PressureLevel::Moderate),
            PressureLevel::High
        );
        assert_eq!(
            classify_pressure(4_000 * MIB, b16, 4_700 * MIB, ok_ram, 0, PressureLevel::High),
            PressureLevel::High
        );
    }

    #[test]
    fn tex_stream_expiry_respects_pressure_and_zero_timeout() {
        // Under Normal pressure (6000 ms floor), 500 ms Xbox records stay resident until 6000 ms.
        assert!(!tex_stream_is_expired_eval(500, 500, 6_000));
        assert!(!tex_stream_is_expired_eval(5_999, 500, 6_000));
        assert!(tex_stream_is_expired_eval(6_000, 500, 6_000));
        // Immediate 0-ms expiry is never delayed.
        assert!(tex_stream_is_expired_eval(0, 0, 6_000));
        // Records with natively longer timeouts (>6000 ms) keep their longer timeout.
        assert!(!tex_stream_is_expired_eval(6_000, 10_000, 6_000));
        assert!(tex_stream_is_expired_eval(10_000, 10_000, 6_000));
        // Under Moderate/High/Critical pressure (floor = 0), exact vanilla timeout applies immediately.
        assert!(!tex_stream_is_expired_eval(499, 500, 0));
        assert!(tex_stream_is_expired_eval(500, 500, 0));
        // Floor is capped at MAX_TEX_STREAM_RETAIN_MS (30000 ms) so u16 age never saturates before expiry.
        assert!(!tex_stream_is_expired_eval(29_999, 500, 99_999));
        assert!(tex_stream_is_expired_eval(30_000, 500, 99_999));
        // Map 3 (vanilla 500 ms) follows the same Normal vs pressured floor.
        assert!(!tex_stream_map3_is_expired_eval(500, 6_000));
        assert!(tex_stream_map3_is_expired_eval(6_000, 6_000));
        assert!(!tex_stream_map3_is_expired_eval(499, 0));
        assert!(tex_stream_map3_is_expired_eval(500, 0));
    }

    #[test]
    fn tex_stream_demote_defer_and_vanilla_eval() {
        // First demote starts timer and defers.
        let (defer, p1) = tex_stream_demote_defer_eval(0, 10_000, 6_000);
        assert!(defer);
        assert_eq!(p1 >> 32, 10_000);
        assert_eq!(p1 & 0xFFFF_FFFF, 10_000);
        // Continuous ticks within 6000 ms keep deferring while updating last_seen.
        let (defer, p2) = tex_stream_demote_defer_eval(p1, 10_016, 6_000);
        assert!(defer);
        assert_eq!(p2 >> 32, 10_000);
        assert_eq!(p2 & 0xFFFF_FFFF, 10_016);
        let (defer, p3) = tex_stream_demote_defer_eval(p2, 15_999, 6_000);
        // Gap > 500 ms resets timer to fresh 6000 ms window (entry left List 2/3 and returned).
        assert!(defer);
        assert_eq!(p3 >> 32, 15_999);
        // Simulate steady 100 ms ticks reaching 6000 ms continuous residence in List 2/3.
        let mut p = p3;
        for step in 1..60 {
            let (d, np) = tex_stream_demote_defer_eval(p, 15_999 + step * 100, 6_000);
            assert!(d);
            p = np;
        }
        let (defer, cleared) = tex_stream_demote_defer_eval(p, 15_999 + 6_000, 6_000);
        assert!(!defer);
        assert_eq!(cleared, 0);
        // Elevated pressure (floor = 0) drains immediately and clears state.
        let (defer, cleared) = tex_stream_demote_defer_eval(p2, 10_032, 0);
        assert!(!defer);
        assert_eq!(cleared, 0);

        // Vanilla 0x000fcf00 logic: idle slot under limits passes.
        assert!(tex_stream_can_process_vanilla_eval(0, 2 << 24, 0, 2, 0, 10, 0, 10, 0, 10, 1, 0));
        // Batch limit 0x74 uses strict `>` (`jbe` passes on equality).
        assert!(tex_stream_can_process_vanilla_eval(0, 2 << 24, 0, 2, 0, 10, 0, 10, 10, 10, 1, 0));
        assert!(!tex_stream_can_process_vanilla_eval(0, 2 << 24, 0, 2, 0, 10, 0, 10, 11, 10, 1, 0));
        // Flush skips batch limits.
        assert!(tex_stream_can_process_vanilla_eval(0, 2 << 24, 0, 2, 99, 10, 99, 10, 99, 10, 1, 1));
        // In-flight slot with esi == 1 checks `(desc_dword4 & 7) + (desc_dword0 >= 0x1000_0000) == 1`.
        assert!(tex_stream_can_process_vanilla_eval(0x0fff_ffff, (1 << 24) | 1, 1, 2, 0, 10, 0, 10, 0, 10, 1, 1));
        assert!(!tex_stream_can_process_vanilla_eval(0x1000_0000, (1 << 24) | 1, 1, 2, 0, 10, 0, 10, 0, 10, 1, 1));
        assert!(tex_stream_can_process_vanilla_eval(0x1000_0000, 1 << 24, 1, 2, 0, 10, 0, 10, 0, 10, 1, 1));
    }
}
