//! Default-OFF Fixed-World Test Harness Layers 1 & 2 (`docs/native/TEST_HARNESS.md`).
//!
//! Only called by the separate `--test-harness` EXE (`pe_relinker --test-harness`). Default release
//! EXE builds omit all `TEST_HARNESS_PATCHES` and never import any `gta6_pc_th_*` symbol.
//!
//! Inside the `--test-harness` EXE, every control is strictly opt-in via environment variables
//! (default OFF: trampolines forward directly to the original RAGE / Win32 / CRT functions):
//!
//! Layer 1 (World Freeze):
//! - `GTA6_FREEZE_WORLD=1`       : Engage Rockstar's native pause (`PauseA` 0x02226a50, or
//!                                 `PauseB` 0x02226a70 with `GTA6_FREEZE_MODE=b`) on the main
//!                                 `CApp::RunUpdate` boundary while keeping the entire render
//!                                 pipeline (`0x023cb230 -> 0x023cf6a0 -> RenderThread -> Present`)
//!                                 executing normally every frame.
//!                                 When `GTA6_TELEPORT` is also set, waits automatically until
//!                                 `diag_teleport` reaches `Settled` (+3 settle frames) so warp
//!                                 and DirectStorage streaming complete before locking camera.
//! - `GTA6_FREEZE_MODE=a|b`      : Select native `PauseA` (default) or `PauseB`.
//! - `GTA6_FREEZE_AFTER_MS=<ms>` : Delay after 3D anchor before engaging freeze when
//!                                 `GTA6_TELEPORT` is unset (default `18000` ms).
//! - `GTA6_FREEZE_ALLOW_CAM=1`   : Set engine camera-pause-override byte `[0x098c14e6] = 1`
//!                                 (default `0` locks gameplay camera against drift).
//!
//! Layer 2 (Population Density & Deterministic RNG Seed):
//! - `GTA6_PED_DENSITY=<0..1>`   : Override `CPedPopulation` primary/secondary budget
//!                                 (`0x06d31b54`, `0x06d31b58`), all 7 ped categories
//!                                 (`0x09274020..38`), and road/spawner density slots
//!                                 (`0x06dd5880/84/88/8c/94`).
//! - `GTA6_VEH_DENSITY=<0..1>`   : Override `CVehiclePopulation` driving/random/parked
//!                                 `ThisFrame` multipliers (`0x0a4a7d14/18/20`) and persistent
//!                                 caps (`0x0a4a7d1c/24`) immediately after per-frame reset.
//! - `GTA6_FIXED_SEED=<u64>`     : Replace non-crypto entropy seed sources (RAGE `mthRandom`,
//!                                 CRT `srand`, `std::mt19937` `_Random_device`, xorshift32
//!                                 `GetTickCount64`) with deterministic SplitMix64-derived seeds.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::diag_teleport;
use crate::pc_input::native_anchor_elapsed_ms;
use crate::pc_log;

// Verified RAGE v1.0.2.1 RVAs (relative to `gta6pc.exe` module base):
const RVA_PRE_FRAME_UPDATE: usize = 0x0224_6930;
const RVA_VEH_DENSITY_RESET: usize = 0x0095_c700;

// Layer 1: Native pause requests & latched flags + camera pause-override + timer domains
const RVA_PAUSE_A_REQUEST: usize = 0x0222_6a50;
const RVA_UNPAUSE_A_REQUEST: usize = 0x0222_6a60;
const RVA_PAUSE_B_REQUEST: usize = 0x0222_6a70;
const RVA_UNPAUSE_B_REQUEST: usize = 0x0222_6a80;
const RVA_PAUSED_A_FLAG: usize = 0x0abb_e2e0;
const RVA_PAUSED_B_FLAG: usize = 0x0abb_e2e1;
const RVA_PAUSE_MENU_PTR: usize = 0x0a02_d000; // qword ptr; `0x02361910` checks `dword ptr [[0x0a02d000]] == 1`
const RVA_CAM_PAUSE_OVERRIDE: usize = 0x098c_14e6;
const RVA_CAM_PAUSED_BITS: usize = 0x0a02_cf1d;
const RVA_GAME_TIMER_MS: usize = 0x0abb_ef40; // main game simulation domain: +00 ms, +04 gen
const RVA_GAME_TIMER_GEN: usize = 0x0abb_ef44;
const RVA_RT_TIMER_MS: usize = 0x0a94_3788; // real-time domain: +00 ms (continues while paused)

// World-ready checks (shared with `diag_teleport`)
const RVA_LOCAL_PLAYER_PED_PTR: usize = 0x0ab5_6e38;
const RVA_IS_PLAYER_SWITCH_ACTIVE: usize = 0x051e_d070;
const RVA_WARP_MGR_GET_STATE: usize = 0x04f8_62e0;
const RVA_LOAD_SCENE_ACTIVE_BYTE: usize = 0x09dd_7d4d;

// Layer 2: `CPedPopulation` density multipliers
const RVA_PED_DENSITY_PRIMARY: usize = 0x06d3_1b54;
const RVA_PED_DENSITY_SECONDARY: usize = 0x06d3_1b58;
const RVA_PED_CAT_COUNT: usize = 0x0927_401c;
const RVA_PED_CAT_BASE: usize = 0x0927_4020; // 7 f32 slots: 0..=6
const RVA_POP_ROAD_SLOT_0: usize = 0x06dd_5880; // consumed by 0x04ed4f00 -> 0x04ed4d10 & 0x04ea8400
const RVA_POP_ROAD_SLOT_1: usize = 0x06dd_5884; // consumed by 0x000e9f30 -> 0x03b70b50
const RVA_POP_ROAD_SLOT_2: usize = 0x06dd_5888; // consumed by 0x04ea85a0 -> 0x04ea8400
const RVA_POP_ROAD_SLOT_3: usize = 0x06dd_588c; // written by 0x03b6d520 (0 direct reads verified)
const RVA_POP_ROAD_SLOT_5: usize = 0x06dd_5894; // consumed directly by 0x04ea8400

// Layer 2: `CVehiclePopulation` density multipliers (`0x0a4a7d14..24`)
const RVA_VEH_DENSITY_THIS_FRAME: usize = 0x0a4a_7d14;
const RVA_VEH_RANDOM_THIS_FRAME: usize = 0x0a4a_7d18;
const RVA_VEH_AMBIENT_CAP: usize = 0x0a4a_7d1c;
const RVA_VEH_PARKED_THIS_FRAME: usize = 0x0a4a_7d20;
const RVA_VEH_PARKED_CAP: usize = 0x0a4a_7d24;

// Layer 2: Original RNG entropy source & reset RVAs (used untouched when `GTA6_FIXED_SEED` is unset)
const RVA_IAT_QPC: usize = 0x0679_3550;
const RVA_IAT_CRT_TIME64: usize = 0x0679_45b8;
const RVA_MTH_RANDOM_RESET: usize = 0x04e5_2400;
const RVA_SYSTIMER_MS: usize = 0x04e4_ba80;
const RVA_SYSTIMER_TICKS: usize = 0x04e4_bad0;
const RVA_STD_RANDOM_DEVICE_THUNK: usize = 0x05f3_fdc0;
const RVA_TICK_COUNT64_WRAPPER: usize = 0x0172_6330;

// Distinct domain salts for SplitMix64 seed derivation (prevent cross-generator correlation)
const SALT_QPC_MASTER: u64 = 0x243f_6a88_85a3_08d3;
const SALT_MTH_RESEED: u64 = 0xf3c6_ef37_2fe9_4f82;
const SALT_QPC_LOCAL: u64 = 0x1319_8a2e_0370_7344;
const SALT_SYSTIME_MS: u64 = 0xa409_3822_299f_31d0;
const SALT_SYSTIME_TICKS: u64 = 0x082e_fa98_ec4e_6c89;
const SALT_CRT_TIME64: u64 = 0x4528_21e6_38d0_1377;
const SALT_STD_RD: u64 = 0xbe54_66cf_34e9_0c6c;
const SALT_TICK64: u64 = 0xc0ac_29b7_c97c_50dd;

const FREEZE_POST_SETTLE_FRAMES: u32 = 3;
const DEFAULT_FREEZE_AFTER_MS: u64 = 18_000;

#[derive(Clone, Copy, Debug)]
struct HarnessConfig {
    freeze_world: bool,
    freeze_use_b: bool,
    freeze_allow_cam: bool,
    freeze_after_ms: u64,
    ped_density: Option<f32>,
    veh_density: Option<f32>,
    fixed_seed: Option<u64>,
    any_frame_control: bool,
}

static CONFIG: OnceLock<HarnessConfig> = OnceLock::new();
static EXE_BASE_CACHE: AtomicU64 = AtomicU64::new(0);

// Per-domain monotonic counters for multi-call seed sites
static SEQ_MTH_RESEED: AtomicU64 = AtomicU64::new(0);
static SEQ_QPC_LOCAL: AtomicU64 = AtomicU64::new(0);
static SEQ_SYSTIME_MS: AtomicU64 = AtomicU64::new(0);
static SEQ_SYSTIME_TICKS: AtomicU64 = AtomicU64::new(0);
static SEQ_TICK64: AtomicU64 = AtomicU64::new(0);

// Layer 1 freeze state machine & periodic diagnostic telemetry (main thread only)
static FREEZE_ENGAGED: AtomicBool = AtomicBool::new(false);
static FREEZE_SETTLE_FRAMES: AtomicU32 = AtomicU32::new(0);
static FRAME_TICKS: AtomicU64 = AtomicU64::new(0);
static LAST_STATUS_ANC_MS: AtomicU64 = AtomicU64::new(0);
static DENSITY_LOGGED: AtomicBool = AtomicBool::new(false);

fn parse_env_bool(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        let s = v.trim();
        s == "1" || s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("yes")
    })
}

fn parse_env_density(name: &str) -> Option<f32> {
    let raw = std::env::var(name).ok()?;
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    match s.parse::<f32>() {
        Ok(v) if v.is_finite() => Some(v.clamp(0.0, 1.0)),
        _ => {
            pc_log!("[TEST_HARNESS] ignoring invalid {name}='{s}'");
            None
        }
    }
}

fn parse_env_u64(name: &str) -> Option<u64> {
    let raw = std::env::var(name).ok()?;
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let parsed = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
    } else {
        s.parse::<u64>()
    };
    match parsed {
        Ok(v) => Some(v),
        Err(_) => {
            pc_log!("[TEST_HARNESS] ignoring invalid {name}='{s}'");
            None
        }
    }
}

fn config() -> &'static HarnessConfig {
    CONFIG.get_or_init(|| {
        let freeze_world = parse_env_bool("GTA6_FREEZE_WORLD");
        let freeze_use_b = std::env::var("GTA6_FREEZE_MODE")
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("b"));
        let freeze_allow_cam = parse_env_bool("GTA6_FREEZE_ALLOW_CAM");
        let freeze_after_ms =
            parse_env_u64("GTA6_FREEZE_AFTER_MS").unwrap_or(DEFAULT_FREEZE_AFTER_MS);
        let ped_density = parse_env_density("GTA6_PED_DENSITY");
        let veh_density = parse_env_density("GTA6_VEH_DENSITY");
        let fixed_seed = parse_env_u64("GTA6_FIXED_SEED");
        let any_frame_control = freeze_world || ped_density.is_some() || veh_density.is_some();

        if any_frame_control || fixed_seed.is_some() {
            pc_log!(
                "[TEST_HARNESS_INIT] freeze_world={} (mode={}, allow_cam={}, after_ms={}) ped_density={:?} veh_density={:?} fixed_seed={:?}",
                freeze_world,
                if freeze_use_b { "B" } else { "A" },
                freeze_allow_cam,
                freeze_after_ms,
                ped_density,
                veh_density,
                fixed_seed,
            );
        }

        HarnessConfig {
            freeze_world,
            freeze_use_b,
            freeze_allow_cam,
            freeze_after_ms,
            ped_density,
            veh_density,
            fixed_seed,
            any_frame_control,
        }
    })
}

#[inline]
fn exe_base() -> usize {
    let cached = EXE_BASE_CACHE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached as usize;
    }
    let b = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
    if b != 0 {
        EXE_BASE_CACHE.store(b as u64, Ordering::Relaxed);
    }
    b
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Produce a deterministic non-zero u32 from `(seed, salt, seq)`.
#[inline]
fn derive_nonzero_u32(seed: u64, salt: u64, seq: u64) -> u32 {
    let mixed = splitmix64(seed ^ salt ^ splitmix64(seq));
    let v = (mixed as u32) ^ ((mixed >> 32) as u32);
    if v == 0 { 1 } else { v }
}

/// Produce a valid deterministic 64-bit value suitable both for 32-bit `mthRandom::Reset(lo32)`
/// callers and 64-bit `mthRandom::SetFullSeed(u64)` (`0x04ea3f00`) callers.
#[inline]
fn derive_mth_qpc_u64(seed: u64, salt: u64, seq: u64) -> u64 {
    let s = derive_nonzero_u32(seed, salt, seq);
    let hi = s ^ s.rotate_right(16);
    let state = (s as u64).wrapping_mul(0x5cdc_faa7).wrapping_add(hi as u64);
    let lo32 = (state as u32) | 1;
    let hi32 = ((state >> 32) as u32) | 1;
    ((hi32 as u64) << 32) | (lo32 as u64)
}

#[inline]
unsafe fn apply_ped_density(base: usize, v: f32) {
    unsafe {
        *((base + RVA_PED_DENSITY_PRIMARY) as *mut f32) = v;
        *((base + RVA_PED_DENSITY_SECONDARY) as *mut f32) = v;
        let cat_count = *((base + RVA_PED_CAT_COUNT) as *const u32);
        if cat_count >= 7 {
            let cats = (base + RVA_PED_CAT_BASE) as *mut f32;
            for i in 0..7usize {
                *cats.add(i) = v;
            }
        }
        *((base + RVA_POP_ROAD_SLOT_0) as *mut f32) = v;
        *((base + RVA_POP_ROAD_SLOT_1) as *mut f32) = v;
        *((base + RVA_POP_ROAD_SLOT_2) as *mut f32) = v;
        *((base + RVA_POP_ROAD_SLOT_3) as *mut f32) = v;
        *((base + RVA_POP_ROAD_SLOT_5) as *mut f32) = v;
    }
}

#[inline]
unsafe fn apply_veh_density(base: usize, v: f32) {
    unsafe {
        *((base + RVA_VEH_DENSITY_THIS_FRAME) as *mut f32) = v;
        *((base + RVA_VEH_RANDOM_THIS_FRAME) as *mut f32) = v;
        *((base + RVA_VEH_AMBIENT_CAP) as *mut f32) = v;
        *((base + RVA_VEH_PARKED_THIS_FRAME) as *mut f32) = v;
        *((base + RVA_VEH_PARKED_CAP) as *mut f32) = v;
    }
}

unsafe fn is_world_ready_for_freeze(base: usize, cfg: &HarnessConfig) -> bool {
    if diag_teleport::is_teleport_configured() {
        return diag_teleport::is_teleport_settled();
    }
    let anc_ms = native_anchor_elapsed_ms();
    if anc_ms < 0 || (anc_ms as u64) < cfg.freeze_after_ms {
        return false;
    }
    unsafe {
        let ped = *((base + RVA_LOCAL_PLAYER_PED_PTR) as *const usize);
        if ped < 0x10000 {
            return false;
        }
        let is_switch: unsafe extern "C" fn() -> u8 =
            std::mem::transmute(base + RVA_IS_PLAYER_SWITCH_ACTIVE);
        let get_warp: unsafe extern "C" fn() -> u8 =
            std::mem::transmute(base + RVA_WARP_MGR_GET_STATE);
        let load_scene = *((base + RVA_LOAD_SCENE_ACTIVE_BYTE) as *const u8);
        is_switch() == 0 && get_warp() == 0 && load_scene == 0
    }
}

unsafe fn update_world_freeze(base: usize, cfg: &HarnessConfig) {
    let ready = unsafe { is_world_ready_for_freeze(base, cfg) };
    let latched = unsafe {
        *((base
            + if cfg.freeze_use_b {
                RVA_PAUSED_B_FLAG
            } else {
                RVA_PAUSED_A_FLAG
            }) as *const u8)
    };
    if !ready {
        FREEZE_SETTLE_FRAMES.store(0, Ordering::Relaxed);
        // If `@seq:` teleport advanced to a new stop, unfreeze cleanly so warp can run.
        if FREEZE_ENGAGED.swap(false, Ordering::Relaxed) || latched != 0 {
            unsafe {
                let unpause_fn: unsafe extern "C" fn() = std::mem::transmute(
                    base + if cfg.freeze_use_b {
                        RVA_UNPAUSE_B_REQUEST
                    } else {
                        RVA_UNPAUSE_A_REQUEST
                    },
                );
                unpause_fn();
                if cfg.freeze_allow_cam {
                    *((base + RVA_CAM_PAUSE_OVERRIDE) as *mut u8) = 0;
                }
            }
            pc_log!("[TEST_HARNESS_UNFREEZE] world resumed for teleport transition");
        }
        return;
    }

    let settled_frames = FREEZE_SETTLE_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    if settled_frames < FREEZE_POST_SETTLE_FRAMES {
        return;
    }

    unsafe {
        if cfg.freeze_allow_cam {
            *((base + RVA_CAM_PAUSE_OVERRIDE) as *mut u8) = 1;
        }
        if latched == 0 {
            let pause_fn: unsafe extern "C" fn() = std::mem::transmute(
                base + if cfg.freeze_use_b {
                    RVA_PAUSE_B_REQUEST
                } else {
                    RVA_PAUSE_A_REQUEST
                },
            );
            pause_fn();
            // Wait until `fwTimer::Update` latches `[0x0abbe2e0/e1] == 1` on the next tick
            // so `[TEST_HARNESS_FROZEN]` logs the exact post-latch frozen `game_ms`/`game_gen`.
            return;
        }
    }

    let anc_ms = native_anchor_elapsed_ms();
    let (pa, pb, pmenu, cam_p, game_ms, game_gen, rt_ms) = unsafe {
        let menu_ptr = *((base + RVA_PAUSE_MENU_PTR) as *const usize);
        let menu_state = if menu_ptr >= 0x10000 {
            *(menu_ptr as *const u32)
        } else {
            0
        };
        (
            *((base + RVA_PAUSED_A_FLAG) as *const u8),
            *((base + RVA_PAUSED_B_FLAG) as *const u8),
            menu_state,
            *((base + RVA_CAM_PAUSED_BITS) as *const u8) & 1,
            *((base + RVA_GAME_TIMER_MS) as *const u32),
            *((base + RVA_GAME_TIMER_GEN) as *const u32),
            *((base + RVA_RT_TIMER_MS) as *const u32),
        )
    };
    let ticks = FRAME_TICKS.load(Ordering::Relaxed);

    if !FREEZE_ENGAGED.swap(true, Ordering::Relaxed) {
        LAST_STATUS_ANC_MS.store(anc_ms.max(0) as u64, Ordering::Relaxed);
        pc_log!(
            "[TEST_HARNESS_FROZEN] mode={} allow_cam={} t_anc={:.2}s teleport_cfg={} frame_ticks={} paused=(a={},b={},menu={},cam={}) game_ms={} game_gen={} rt_ms={}",
            if cfg.freeze_use_b { "PauseB" } else { "PauseA" },
            cfg.freeze_allow_cam,
            (anc_ms as f64) / 1000.0,
            diag_teleport::is_teleport_configured(),
            ticks,
            pa,
            pb,
            pmenu,
            cam_p,
            game_ms,
            game_gen,
            rt_ms,
        );
    } else if anc_ms >= 0 {
        let cur = anc_ms as u64;
        let prev = LAST_STATUS_ANC_MS.load(Ordering::Relaxed);
        if cur.saturating_sub(prev) >= 5_000 {
            LAST_STATUS_ANC_MS.store(cur, Ordering::Relaxed);
            pc_log!(
                "[TEST_HARNESS_STATUS] t_anc={:.2}s frame_ticks={} paused=(a={},b={},menu={},cam={}) game_ms={} game_gen={} rt_ms={}",
                (cur as f64) / 1000.0,
                ticks,
                pa,
                pb,
                pmenu,
                cam_p,
                game_ms,
                game_gen,
                rt_ms,
            );
        }
    }
}

/// Patched at `CApp::RunUpdate` (`0x0081267b`, replacing `call 0x02246930`).
/// Applies Layer 1 freeze and Layer 2 density overrides before `fwTimer::Update` & `CGame::Process`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_frame_tick() {
    let base = exe_base();
    if base != 0 {
        let cfg = config();
        if cfg.any_frame_control {
            FRAME_TICKS.fetch_add(1, Ordering::Relaxed);
            if let Some(v) = cfg.ped_density {
                unsafe { apply_ped_density(base, v) };
            }
            if let Some(v) = cfg.veh_density {
                unsafe { apply_veh_density(base, v) };
            }
            if (cfg.ped_density.is_some() || cfg.veh_density.is_some())
                && !DENSITY_LOGGED.swap(true, Ordering::Relaxed)
            {
                pc_log!(
                    "[TEST_HARNESS_DENSITY] active ped={:?} veh={:?}",
                    cfg.ped_density,
                    cfg.veh_density,
                );
            }
            if cfg.freeze_world {
                unsafe { update_world_freeze(base, cfg) };
            }
        }
        let orig: unsafe extern "C" fn() = unsafe { std::mem::transmute(base + RVA_PRE_FRAME_UPDATE) };
        unsafe { orig() };
    }
}

/// Patched at `0x0095c69a` (replacing `call 0x0095c700` inside `CVehiclePopulation` per-frame reset).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_veh_density_reset() {
    let base = exe_base();
    if base != 0 {
        let orig: unsafe extern "C" fn() = unsafe { std::mem::transmute(base + RVA_VEH_DENSITY_RESET) };
        unsafe { orig() };
        if let Some(v) = config().veh_density {
            unsafe { apply_veh_density(base, v) };
        }
    }
}

/// Patched at `CGame::Init` (`0x021b76a3`, replacing `call [QueryPerformanceCounter]`).
/// Isolated from worker-thread counters so `0x06df5b88` & `0x098f8270` get an invariant seed.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_qpc_master(out: *mut i64) -> i32 {
    if let Some(seed) = config().fixed_seed {
        let val = derive_mth_qpc_u64(seed, SALT_QPC_MASTER, 0);
        if !out.is_null() {
            unsafe { *out = val as i64 };
        }
        pc_log!(
            "[TEST_HARNESS_SEED] CGame::Init master mthRandom (06df5b88/098f8270) seeded from GTA6_FIXED_SEED={seed} -> lo32={:#010x}",
            val as u32,
        );
        return 1;
    }
    let base = exe_base();
    let orig: unsafe extern "system" fn(*mut i64) -> i32 =
        unsafe { *((base + RVA_IAT_QPC) as *const _) };
    unsafe { orig(out) }
}

/// Patched at `0x036e91d5` (`0x036e91c0`) and `0x036f4002` (`0x036f3fc0`), where the game
/// reseeds master `mthRandom` (`0x06df5b88`) from variable-dt game ms `[0x0abbef40]` without
/// restoring prior state. Replaces `orig_seed` with a deterministic derived seed when
/// `GTA6_FIXED_SEED` is set; forwards untouched otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_mth_reset_reseed(rng: *mut u64, orig_seed: u32) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    let seed_to_use = if let Some(seed) = config().fixed_seed {
        let seq = SEQ_MTH_RESEED.fetch_add(1, Ordering::Relaxed);
        derive_nonzero_u32(seed, SALT_MTH_RESEED, seq)
    } else {
        orig_seed
    };
    let orig: unsafe extern "C" fn(*mut u64, u32) =
        unsafe { std::mem::transmute(base + RVA_MTH_RANDOM_RESET) };
    unsafe { orig(rng, seed_to_use) };
}

/// Patched at secondary global & local `QueryPerformanceCounter` -> `mthRandom` seed sites.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_qpc(out: *mut i64) -> i32 {
    if let Some(seed) = config().fixed_seed {
        let seq = SEQ_QPC_LOCAL.fetch_add(1, Ordering::Relaxed);
        let val = derive_mth_qpc_u64(seed, SALT_QPC_LOCAL, seq);
        if !out.is_null() {
            unsafe { *out = val as i64 };
        }
        return 1;
    }
    let base = exe_base();
    let orig: unsafe extern "system" fn(*mut i64) -> i32 =
        unsafe { *((base + RVA_IAT_QPC) as *const _) };
    unsafe { orig(out) }
}

/// Patched at `0x04e4ba80` (`sysTimer::GetSystemMsTime`) -> `mthRandom` seed sites (`0x0ab7ef38` etc.).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_systime_ms() -> u32 {
    if let Some(seed) = config().fixed_seed {
        let seq = SEQ_SYSTIME_MS.fetch_add(1, Ordering::Relaxed);
        return derive_nonzero_u32(seed, SALT_SYSTIME_MS, seq);
    }
    let base = exe_base();
    let orig: unsafe extern "C" fn() -> u32 = unsafe { std::mem::transmute(base + RVA_SYSTIMER_MS) };
    unsafe { orig() }
}

/// Patched at `0x05c8f59d` (`sysTimer::GetTicks` -> `0x071b6388` `mthRandom::Reset`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_systime_ticks() -> u64 {
    if let Some(seed) = config().fixed_seed {
        let seq = SEQ_SYSTIME_TICKS.fetch_add(1, Ordering::Relaxed);
        return derive_nonzero_u32(seed, SALT_SYSTIME_TICKS, seq) as u64;
    }
    let base = exe_base();
    let orig: unsafe extern "C" fn() -> u64 =
        unsafe { std::mem::transmute(base + RVA_SYSTIMER_TICKS) };
    unsafe { orig() }
}

/// Patched at Render Thread `0x023cefba` (`_time64(NULL)` -> CRT `srand`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_crt_time64(timer: *mut i64) -> i64 {
    if let Some(seed) = config().fixed_seed {
        let val = derive_nonzero_u32(seed, SALT_CRT_TIME64, 0) as i64;
        if !timer.is_null() {
            unsafe { *timer = val };
        }
        return val;
    }
    let base = exe_base();
    let orig: unsafe extern "C" fn(*mut i64) -> i64 =
        unsafe { *((base + RVA_IAT_CRT_TIME64) as *const _) };
    unsafe { orig(timer) }
}

/// Patched at `0x0415e794` (`std::_Random_device` -> `0x099fd80c` `std::mt19937`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_std_random_device() -> u32 {
    if let Some(seed) = config().fixed_seed {
        return derive_nonzero_u32(seed, SALT_STD_RD, 0);
    }
    let base = exe_base();
    let orig: unsafe extern "C" fn() -> u32 =
        unsafe { std::mem::transmute(base + RVA_STD_RANDOM_DEVICE_THUNK) };
    unsafe { orig() }
}

/// Patched at `0x05b57a96` (`GetTickCount64` wrapper `0x01726330` -> xorshift32 expand `0x05b57ab0`).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn gta6_pc_th_seed_tick_count64() -> u64 {
    if let Some(seed) = config().fixed_seed {
        let seq = SEQ_TICK64.fetch_add(1, Ordering::Relaxed);
        return derive_nonzero_u32(seed, SALT_TICK64, seq) as u64;
    }
    let base = exe_base();
    let orig: unsafe extern "C" fn() -> u64 =
        unsafe { std::mem::transmute(base + RVA_TICK_COUNT64_WRAPPER) };
    unsafe { orig() }
}
