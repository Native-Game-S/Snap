#ifndef RAGE_WAVE_HLSLI
#define RAGE_WAVE_HLSLI

// ============================================================================
// Wave-agnostic header (single HLSL source -> w64 & w32 packs, zero vendor branches).
// Contracts:
// 1) For RAGE_WAVE64_*, pass g64 = group_index >> 6, lane64 = group_index & 63u
//    (use SV_GroupIndex so 64-lane logical blocks align with hardware Wave32 halves).
// 2) Wave32 path executes GroupMemoryBarrierWithGroupSync(); call only from
//    threadgroup-uniform control flow.
// ============================================================================

#ifndef RAGE_HOST_WAVE
#define RAGE_HOST_WAVE 64
#endif

// Compute shaders only (PS/MS cannot declare [WaveSize(N)] per DXIL/DXC spec)
#if RAGE_HOST_WAVE == 32
#define RAGE_CS_WAVESIZE [WaveSize(32)]
#else
#define RAGE_CS_WAVESIZE [WaveSize(64)]
#endif

// For 8x8 (64-thread) compute shaders built with wave_policy = "wave64_explicit_w32_agnostic":
// Emit [WaveSize(64)] only in the w64 pack so AMD RDNA2/3/4 compiles 8x8 into 1 Wave64
// and eliminates cross-wave s_barrier stalls; leave w32 wave-agnostic (avoids WARP Wave4 OI-004).
#if defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64)
#define RAGE_CS_WAVESIZE_64_ONLY [WaveSize(64)]
#else
#define RAGE_CS_WAVESIZE_64_ONLY
#endif

#if RAGE_HOST_WAVE == 64

#define RAGE_DECLARE_WAVE64_SCRATCH(name, max_groups64) \
    static const uint _rage_w64_unused_##name = 0u

#define RAGE_WAVE64_BALLOT(out_u2, scratch, cond, g64, lane64) \
    do { (out_u2) = WaveActiveBallot(cond).xy; } while (false)

#define RAGE_WAVE64_BITOR(out_u, scratch, val, g64, lane64) \
    do { (out_u) = WaveActiveBitOr(val); } while (false)

#define RAGE_WAVE64_BITAND(out_u, scratch, val, g64, lane64) \
    do { (out_u) = WaveActiveBitAnd(val); } while (false)

#define RAGE_WAVE64_SUM_U32(out_u, scratch, val, g64, lane64) \
    do { (out_u) = WaveActiveSum(val); } while (false)

#else // RAGE_HOST_WAVE == 32

// Directly indexes global groupshared (address_space(3)); avoids illegal groupshared inout args.
#define RAGE_DECLARE_WAVE64_SCRATCH(name, max_groups64) \
    groupshared uint name[(max_groups64) * 2u]

#define RAGE_WAVE64_BALLOT(out_u2, scratch, cond, g64, lane64) \
    do { \
        uint _rw_half_mask = WaveActiveBallot(cond).x; \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_half_mask; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u2) = uint2((scratch)[_rw_base], (scratch)[_rw_base + 1u]); \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#define RAGE_WAVE64_BITOR(out_u, scratch, val, g64, lane64) \
    do { \
        uint _rw_v = WaveActiveBitOr(val); \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_v; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u) = (scratch)[_rw_base] | (scratch)[_rw_base + 1u]; \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#define RAGE_WAVE64_BITAND(out_u, scratch, val, g64, lane64) \
    do { \
        uint _rw_v = WaveActiveBitAnd(val); \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_v; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u) = (scratch)[_rw_base] & (scratch)[_rw_base + 1u]; \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#define RAGE_WAVE64_SUM_U32(out_u, scratch, val, g64, lane64) \
    do { \
        uint _rw_v = WaveActiveSum(val); \
        uint _rw_base = (g64) * 2u; \
        uint _rw_half = ((lane64) >> 5) & 1u; \
        if (WaveIsFirstLane()) { (scratch)[_rw_base + _rw_half] = _rw_v; } \
        GroupMemoryBarrierWithGroupSync(); \
        (out_u) = (scratch)[_rw_base] + (scratch)[_rw_base + 1u]; \
        GroupMemoryBarrierWithGroupSync(); \
    } while (false)

#endif // RAGE_HOST_WAVE
#endif // RAGE_WAVE_HLSLI
