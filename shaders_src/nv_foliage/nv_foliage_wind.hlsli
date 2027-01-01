#ifndef NV_FOLIAGE_WIND_HLSLI
#define NV_FOLIAGE_WIND_HLSLI

// ============================================================================
// GTA VI Native PC — Clean-Room Shared Species Wind Profile & Bend Kernel
// ============================================================================
// Shared across:
//   - MS_VS_OctaSLODWind / MS_VS_OctaSLODWindFire (4-key OctaSLOD family)
//   - MS_VS_PropFoliageDeferred (fea815e9d5c0 full hierarchical wind family)
//   - MSNC_VS_PropFoliageSkinDeferred (472dc0d47412 skinned wind family)
//
// Zero bridges, wave-agnostic, clean deduplicated bindless descriptor handle.
// ============================================================================

#include "nv_foliage_common.hlsli"

// 4x8 cantilever beam bend polynomial LUT:
//   d(h)  = c0 * h^2 + c1 * h^4
//   d'(h) = c2 * h   + c3 * h^3
// Stored with exact IEEE-754 bit patterns for bit-accurate curve parity.
static const float NV_WIND_BEND_C0[8] = {
    0.221874997f, 0.332599998f, 0.374570996f, 0.36481601f,
    0.300000012f, 0.219999999f, 0.119999997f, 0.0f
};
static const float NV_WIND_BEND_C1[8] = {
    0.754028976f, 0.398923993f, 0.129427999f, 0.0245769992f,
    0.0f, -0.00999999978f, -0.0199999996f, 0.0f
};
static const float NV_WIND_BEND_C2[8] = {
    0.443749994f, 0.665199995f, 0.749141991f, 0.72963202f,
    0.600000024f, 0.439999998f, 0.239999995f, 0.0f
};
static const float NV_WIND_BEND_C3[8] = {
    3.0161159f, 1.59569597f, 0.517711997f, 0.098307997f,
    0.0f, -0.0399999991f, 0.0799999982f, 0.0f
};

inline ByteAddressBuffer nv_fol_bindless_raw_srv_nu(uint raw_slot_masked)
{
    uint idx = rage_bindless_view_slot(raw_slot_masked, RAGE_NULL_SRV_RAW_BUF);
    return ResourceDescriptorHeap[NonUniformResourceIndex(idx)];
}

// ----------------------------------------------------------------------------
// 1. 24-bit LCG & Position Hash Helpers
// ----------------------------------------------------------------------------
inline uint nv_wind_hash_pos_seed(float3 pos)
{
    uint hx = (uint)(int)(pos.y * 10.0f) * 2438952949u + 1013904223u;
    uint hy = (uint)(int)(pos.z * 10.0f) * 2438952949u + 1013904223u;
    uint hz = (uint)(int)(pos.x * 10.0f) * 2438952949u + 1013904223u;
    uint h0 = hx * hy + hz;
    uint h1 = h0 * hy + hx;
    uint h2 = h0 * h1 + hy;
    return (h0 ^ (h0 >> 16)) + (h1 ^ (h1 >> 16)) * (h2 ^ (h2 >> 16));
}

inline uint3 nv_wind_lcg_mix3(uint seed)
{
    uint s0    = (seed & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint s1Mul = (s0 & 0xFFFFFFu) * 12616645u;
    uint s1    = s1Mul + 1013904223u;
    uint s2    = ((s1Mul + 1289706101u) & 0xFFFFFFu) * 12616645u + 1013904223u;

    uint a0 = (s1 & 0xFFFFFFu) * (s2 & 0xFFFFFFu) + s0;
    uint a1 = (a0 & 0xFFFFFFu) * (s2 & 0xFFFFFFu) + s1;
    uint a2 = (a0 & 0xFFFFFFu) * (a1 & 0xFFFFFFu) + s2;

    uint b0 = a0 ^ (a0 >> 12);
    uint b1 = a1 ^ (a1 >> 12);
    uint b2 = a2 ^ (a2 >> 12);

    uint c0 = (b1 & 0xFFFFFFu) * (b2 & 0xFFFFFFu) + b0;
    uint c1 = (c0 & 0xFFFFFFu) * (b2 & 0xFFFFFFu) + b1;
    uint c2 = (c0 & 0xFFFFFFu) * (c1 & 0xFFFFFFu) + b2;

    return uint3(c0 & 0xFFFFFFu, c1 & 0xFFFFFFu, c2 & 0xFFFFFFu);
}

inline uint2 nv_wind_lcg_pair(uint seed)
{
    uint p0  = (seed & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint p1  = (p0 & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint q0  = (p1 & 0xFFFFFFu) * 12616645u + p0;
    uint q1  = (q0 & 0xFFFFFFu) * 12616645u + p1;
    uint q0x = q0 ^ (q0 >> 12);
    uint q1x = q1 ^ (q1 >> 12);
    uint t0  = (q1x & 0xFFFFFFu) * 12616645u + q0x;
    uint t1  = (t0 & 0xFFFFFFu) * 12616645u + q1x;
    return uint2(t0, t1);
}

inline float nv_wind_fire_rand(uint instSeed)
{
    uint r0 = (instSeed & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint r1 = ((r0 ^ (r0 >> 12)) & 0xFFFFFFu) * 12616645u + 1289706101u;
    uint r2 = ((r1 ^ (r1 >> 12)) & 0xFFFFFFu) * 12616645u + 1640531513u;
    uint r2x = (r2 & 0xFFFFFFu) ^ (r2 >> 12);
    return (float)r2x * 5.96046448e-08f;
}

// ----------------------------------------------------------------------------
// 2. 80-Byte Species Wind Profile Loader (1 Deduplicated Bindless Handle)
// ----------------------------------------------------------------------------
struct NvWindSpeciesProfile
{
    uint   curveIdx;
    float  bendScale;
    float  gustWeightScale;
    float  windMin;
    float  windMax;
    float  freq0;
    float  freq1;
    float  gustAmpMin;
    float  gustAmpMax;
    float  steadyLeanScale;
    float3 bendAxis0;
    float3 bendAxis1;
    float3 heightPivot;
    float3 heightNorm;
};

inline NvWindSpeciesProfile nv_wind_load_species_profile(uint profBufSlot, uint profEntryIdx)
{
    NvWindSpeciesProfile p;
    ByteAddressBuffer profBuf = nv_fol_bindless_raw_srv_nu(profBufSlot);
    uint base = profEntryIdx * 80u;

    uint  w0 = profBuf.Load(base + 0u);
    uint4 w3456 = profBuf.Load4(base + 12u);
    p.steadyLeanScale = profBuf.Load<float>(base + 28u);
    p.bendAxis0       = profBuf.Load<float3>(base + 32u);
    p.bendAxis1       = profBuf.Load<float3>(base + 44u);
    p.heightPivot     = profBuf.Load<float3>(base + 56u);
    p.heightNorm      = profBuf.Load<float3>(base + 68u);

    p.curveIdx        = (w0 >> 8) & 7u;
    p.bendScale       = max(9.99999975e-05f, f16tof32(w0 >> 16));
    p.gustWeightScale = f16tof32(w3456.x >> 16);
    p.windMin         = f16tof32(w3456.y & 0xFFFFu);
    p.windMax         = f16tof32(w3456.y >> 16);
    p.freq0           = f16tof32(w3456.z & 0xFFFFu) * 0.00999999978f;
    p.freq1           = f16tof32(w3456.z >> 16) * 0.00999999978f;
    p.gustAmpMin      = f16tof32(w3456.w & 0xFFFFu);
    p.gustAmpMax      = f16tof32(w3456.w >> 16);
    return p;
}

// ----------------------------------------------------------------------------
// 3. Cantilever Beam 2-Axis Wind Bend Displacement (Local Space)
// ----------------------------------------------------------------------------
inline float3 nv_wind_eval_beam_bend(
    NvWindSpeciesProfile prof,
    uint instSeed,
    uint profEntryIdx,
    float3 localWind,
    float3 sampleLocalPos,
    float gTime,
    Texture2D<float4> gustTex,
    SamplerState gustSampler)
{
    uint3 rng = nv_wind_lcg_mix3(instSeed);
    float r2f = (float)rng.z * 5.96046448e-08f;

    uint seed2 = asuint(r2f) + profEntryIdx;
    uint2 t01  = nv_wind_lcg_pair(seed2);
    uint t0x   = t01.x ^ (t01.x >> 12);

    float uOff = ((float)(t0x & 0xFFFFFFu) + (float)rng.x) * 5.96046448e-08f;
    float vOff = ((float)((t01.y & 0xFFFFFFu) ^ (t01.y >> 12)) + (float)rng.y) * 5.96046448e-08f;

    uint2 f01 = nv_wind_lcg_pair(t0x);
    float rx  = (float)((f01.x & 0xFFFFFFu) ^ (f01.x >> 12)) * 1.1920929e-07f - 1.0f;
    float ry  = (float)((f01.y & 0xFFFFFFu) ^ (f01.y >> 12)) * 1.1920929e-07f - 1.0f;
    float invR = rsqrt(rx * rx + ry * ry);
    float2 gustDir = float2(nv_fol_safe_mul(rx, invR), nv_fol_safe_mul(ry, invR));

    float timeTurns = gTime * NV_FOL_INV_2PI;
    float2 uv0 = gustDir * (prof.freq0 * timeTurns) + float2(uOff, vOff);
    float2 uv1 = gustDir * (prof.freq1 * timeTurns) + float2(uOff, vOff);

    float2 g1 = gustTex.SampleLevel(gustSampler, uv1, 0.0f).xy;
    float2 g0 = gustTex.SampleLevel(gustSampler, uv0, 0.0f).xy;

    float windLenSq = dot(localWind, localWind);
    float windLen   = sqrt(windLenSq);
    float invWLen   = rsqrt(windLenSq);
    float3 windDir  = (windLen > 9.99999975e-05f)
        ? float3(
            nv_fol_safe_mul(localWind.x, invWLen),
            nv_fol_safe_mul(localWind.y, invWLen),
            nv_fol_safe_mul(localWind.z, invWLen))
        : float3(0.0f, 0.0f, 0.0f);

    float windDenom = prof.windMax - prof.windMin;
    float windNum   = windLen - prof.windMin;
    float windT     = saturate((windNum == 0.0f || windDenom == 0.0f) ? 0.0f : (windNum / windDenom));
    float windW     = windT * prof.gustWeightScale;
    float gustAmp   = lerp(prof.gustAmpMin, prof.gustAmpMax, windW);

    float2 gust2D   = lerp(g0 * 2.0f - 1.0f, g1 * 2.0f - 1.0f, windW) * gustAmp;
    float steadyAmp = windW * prof.steadyLeanScale;
    float force0    = dot(prof.bendAxis0, windDir) * steadyAmp + gust2D.x;
    float force1    = dot(prof.bendAxis1, windDir) * steadyAmp + gust2D.y;

    float h  = saturate(dot(sampleLocalPos - prof.heightPivot, prof.heightNorm));
    float h2 = h * h;
    float c0 = NV_WIND_BEND_C0[prof.curveIdx];
    float c1 = NV_WIND_BEND_C1[prof.curveIdx];
    float c2 = NV_WIND_BEND_C2[prof.curveIdx];
    float c3 = NV_WIND_BEND_C3[prof.curveIdx];

    float slopeScale = ((c3 * h2 + c2) * h) / prof.bendScale;
    float dispScale  = (c1 * (h2 * h2)) + (c0 * h2);

    float slope0 = slopeScale * force0;
    float slope1 = slopeScale * force1;
    float disp0  = dispScale * force0;
    float disp1  = dispScale * force1;

    float s0Sq1 = slope0 * slope0 + 1.0f;
    float s1Sq1 = slope1 * slope1 + 1.0f;
    float k0 = (abs(slope0) > 0.00100000005f)
        ? nv_fol_safe_mul(nv_fol_safe_mul(disp0, 1.0f / slope0), sqrt(s0Sq1) - 1.0f)
        : 0.0f;
    float k1 = (abs(slope1) > 0.00100000005f)
        ? nv_fol_safe_mul(nv_fol_safe_mul(disp1, 1.0f / slope1), sqrt(s1Sq1) - 1.0f)
        : 0.0f;

    float3 bendCross = cross(prof.bendAxis0, prof.bendAxis1);
    float3 delta0 = (k0 * bendCross - disp0 * prof.bendAxis0) * rsqrt(s0Sq1);
    float3 delta1 = (k1 * bendCross - disp1 * prof.bendAxis1) * rsqrt(s1Sq1);
    return -(delta0 + delta1);
}

// ----------------------------------------------------------------------------
// 5. Shared 5-Layer Dynamic Wind Field Evaluator
//    (VolA/VolB + Wake + Sec + 2D Emitters + Terrain Heightfield & ForceFields)
// ----------------------------------------------------------------------------
// Shared by:
//   - Unit 3/4 Tree Wind Deferred & Trunk Deferred (NV_WIND_T0_DEFERRED)
//   - Unit 5 Grass Batch 09a6 / 2563 / 0a34 (NV_WIND_T0_DEFERRED)
//   - Unit 6 Tree/Trunk CascadeShadows 839a / 54b3 (NV_WIND_T0_CASCADE_SHADOWS)
struct NvWindTable0Offsets
{
    uint windCbv;
    uint volACurr;
    uint volAPrev;
    uint densTex;
    uint volBCurr;
    uint volBPrev;
    uint wakeCurr;
    uint wakePrev;
    uint secCurr;
    uint secPrev;
    uint maskTex;
    uint dirTex;
    uint emitCurr;
    uint emitPrev;
    uint spriteTex;
    uint terrainTex;
    uint ffBuf;
};

static const NvWindTable0Offsets NV_WIND_T0_DEFERRED = {
    896u,  3936u, 4320u, 3456u, 5888u, 4000u, 5312u, 5632u,
    4960u, 3104u, 5856u, 4896u, 1024u, 1984u, 5792u, 4704u, 2656u
};

static const NvWindTable0Offsets NV_WIND_T0_CASCADE_SHADOWS = {
    544u,  2496u, 2496u, 2272u, 3776u, 3776u, 3360u, 3360u,
    3136u, 3136u, 3744u, 3104u, 640u,  640u,  3680u, 3008u, 1760u
};

inline float3 nv_fol_eval_dynamic_wind_field_ex(
    float3 worldPos,
    uint table0Bytes,
    float fluidAlphaScale,
    bool isPrevData,
    SamplerState terrainSampler,
    bool allowVolBAndWake,
    NvWindTable0Offsets t0)
{
    uint cbvOff = isPrevData ? 680u : 0u;
    ByteAddressBuffer windCbv = nv_fol_raw_srv_byteoff(table0Bytes, t0.windCbv);
    SamplerState samp64 = SamplerDescriptorHeap[64];

    float fAlphaBase = allowVolBAndWake ? (windCbv.Load<float>(cbvOff + 92u) * fluidAlphaScale) : 0.0f;
    uint  windFlags  = allowVolBAndWake ? windCbv.Load(cbvOff + 140u) : 0u;
    bool  useVolB    = allowVolBAndWake && (((windFlags >> 2) & 1u) != 0u);
    bool  skipDens   = ((windFlags >> 1) & 1u) != 0u;

    float3 vel        = float3(0.0f, 0.0f, 0.0f);
    float  fluidAlpha = 0.0f;
    float  edgeFade   = 0.0f;

    // Layer 1: Primary 3D Fluid Velocity Volume (VolA or VolB)
    if (!useVolB)
    {
        float3 orig    = windCbv.Load<float3>(cbvOff + 296u);
        float3 invSize = windCbv.Load<float3>(cbvOff + 332u);
        float  scale   = windCbv.Load<float>(cbvOff + 348u);
        float3 uvw     = (worldPos - orig) * invSize * scale;
        float3 c       = abs(uvw - 0.5f);
        if (c.x <= 0.5f && c.y <= 0.5f && c.z <= 0.5f)
        {
            edgeFade = saturate(-5.0f * (max(max(c.x, c.y), c.z) - 0.5f));
            Texture3D<float4> volA = nv_fol_tex3d_byteoff(table0Bytes, isPrevData ? t0.volAPrev : t0.volACurr);
            vel = volA.SampleLevel(samp64, uvw, 0.0f).xyz;

            if (allowVolBAndWake && fAlphaBase > 0.0f && !skipDens)
            {
                Texture3D<float4> densTex = nv_fol_tex3d_byteoff(table0Bytes, t0.densTex);
                float dens = densTex.SampleLevel(samp64, uvw, 0.0f).x;
                float p96  = windCbv.Load<float>(cbvOff + 96u);
                float p372 = windCbv.Load<float>(cbvOff + 372u);
                float vLen = sqrt(dot(vel, vel));
                float d    = clamp((2.0f - p96) - vLen * (1.0f / p372), 0.00100000005f, 1.0f);
                float invD = 1.0f / d;
                float expT = exp2((invD == 0.0f) ? 0.0f : (log2(1.0f - dens) * invD));
                fluidAlpha = saturate(nv_fol_safe_mul(fAlphaBase, 1.0f - expT));
            }
        }
    }
    else
    {
        float3 orig    = windCbv.Load<float3>(cbvOff + 488u);
        float3 invSize = windCbv.Load<float3>(cbvOff + 524u);
        float  scale   = windCbv.Load<float>(cbvOff + 540u);
        float3 uvw     = (worldPos - orig) * invSize * scale;
        float3 c       = abs(uvw - 0.5f);
        if (c.x <= 0.5f && c.y <= 0.5f && c.z <= 0.5f)
        {
            edgeFade = saturate(-10.0f * (max(max(c.x, c.y), c.z) - 0.5f));
            Texture3D<float4> volB = nv_fol_tex3d_byteoff(table0Bytes, isPrevData ? t0.volBPrev : t0.volBCurr);
            float4 s4 = volB.SampleLevel(samp64, uvw, 0.0f);
            vel = s4.xyz;
            fluidAlpha = saturate(s4.w * fAlphaBase);
        }
    }

    // Layer 2: Wake / Downwash 3D Volume
    if (allowVolBAndWake && fluidAlpha > 0.0f)
    {
        Texture3D<float4> wakeTex = nv_fol_tex3d_byteoff(table0Bytes, isPrevData ? t0.wakePrev : t0.wakeCurr);
        float  wakeScale = windCbv.Load<float>(cbvOff + 292u);
        float3 wOrig     = windCbv.Load<float3>(cbvOff + 584u);
        float3 wInvSize  = windCbv.Load<float3>(cbvOff + 620u);
        float  wScale    = windCbv.Load<float>(cbvOff + 636u);
        float3 wUvw      = (worldPos - wOrig) * wInvSize * wScale;
        float3 wakeVel   = wakeTex.SampleLevel(samp64, wUvw, 0.0f).xyz * wakeScale;
        vel = lerp(vel, wakeVel, fluidAlpha);
        edgeFade = 1.0f;
    }

    // Layer 3: Secondary Coarse 3D Volume
    if (edgeFade < 1.0f)
    {
        float3 sOrig    = windCbv.Load<float3>(cbvOff + 392u);
        float  sScale   = windCbv.Load<float>(cbvOff + 444u);
        float3 sInvSize = windCbv.Load<float3>(cbvOff + 428u);
        float3 sUvw     = ((worldPos - sOrig) * sScale) * sInvSize;
        float3 sc       = abs(sUvw - 0.5f);
        if (sc.x <= 0.5f && sc.y <= 0.5f && sc.z <= 0.5f)
        {
            Texture3D<float4> secTex = nv_fol_tex3d_byteoff(table0Bytes, isPrevData ? t0.secPrev : t0.secCurr);
            float3 secVel   = secTex.SampleLevel(samp64, sUvw, 0.0f).xyz;
            float4 gWind4   = windCbv.Load<float4>(cbvOff + 160u);
            float2 gStrMM   = windCbv.Load<float2>(cbvOff + 176u);
            float  secBlend = windCbv.Load<float>(cbvOff + 288u);
            float3 gWind    = gWind4.xyz * lerp(gStrMM.x, gStrMM.y, saturate(worldPos.z * gWind4.w));
            float3 secMix   = lerp(gWind, secVel, secBlend);
            vel = lerp(secMix, vel, edgeFade);
            edgeFade = saturate(-10.0f * (max(max(sc.x, sc.y), sc.z) - 0.5f));
        }
    }

    // Layer 4 & Layer 5: 2D Directional Wind Emitters + Terrain Heightfield / ForceFields
    if (fluidAlpha == 0.0f)
    {
        if (!(useVolB && edgeFade >= 1.0f))
        {
            uint numEmit = windCbv.Load(cbvOff + 284u);
            if (numEmit != 0u)
            {
                SamplerState samp66 = SamplerDescriptorHeap[66];
                float3 p184 = windCbv.Load<float3>(cbvOff + 184u);
                float3 p200 = windCbv.Load<float3>(cbvOff + 200u);
                float2 maskUV = (worldPos.xy - p200.xy) * p200.z;
                float2 dirUV  = (worldPos.xy - p184.xy) * p184.z;

                Texture2D<float4> maskTex = nv_fol_tex2d_byteoff(table0Bytes, t0.maskTex);
                float3 mask2d = maskTex.SampleLevel(samp66, maskUV, 0.0f).xyz * windCbv.Load<float3>(cbvOff + 212u);

                Texture2D<float4> dirTex = nv_fol_tex2d_byteoff(table0Bytes, t0.dirTex);
                float  jitterScale = windCbv.Load<float>(cbvOff + 196u);
                float3 dSample     = dirTex.SampleLevel(samp66, dirUV, 0.0f).xyz;
                float2 jitterXY    = (dSample.xy * 2.0f - 1.0f) * jitterScale;
                float  dLenSq      = dot(dSample, dSample);
                float3 normDir     = (dLenSq > 0.00100000005f) ? (dSample * rsqrt(dLenSq)) : float3(0.0f, 0.0f, 0.0f);

                ByteAddressBuffer emitBuf   = nv_fol_raw_srv_byteoff(table0Bytes, isPrevData ? t0.emitPrev : t0.emitCurr);
                Texture2D<float4> spriteTex = nv_fol_tex2d_byteoff(table0Bytes, t0.spriteTex);

                float3 maxContrib = float3(0.0f, 0.0f, 0.0f);
                float3 bestVec    = float3(0.0f, 0.0f, 0.0f);

                [loop]
                for (uint ei = 0u; ei < numEmit; ++ei)
                {
                    uint eb = ei * 60u;
                    float3 eOrig  = emitBuf.Load<float3>(eb + 0u);
                    float3 eAxisY = emitBuf.Load<float3>(eb + 12u);
                    float3 eVec   = emitBuf.Load<float3>(eb + 24u);
                    float3 eAxisX = emitBuf.Load<float3>(eb + 36u);
                    float2 eScAmp = emitBuf.Load<float2>(eb + 52u);

                    float3 dPos = float3(
                        worldPos.x - eOrig.x + jitterXY.x,
                        worldPos.y - eOrig.y + jitterXY.y,
                        worldPos.z - eOrig.z);
                    float2 eUV = float2(dot(eAxisX, dPos), -dot(eAxisY, dPos)) * eScAmp.x;
                    float3 sp  = spriteTex.SampleLevel(samp66, eUV, 0.0f).xyz;
                    float3 contrib = (mask2d * eScAmp.y) * sp * normDir;

                    maxContrib = max(maxContrib, contrib);
                    if (abs(eVec.x) > abs(bestVec.x)) bestVec.x = eVec.x;
                    if (abs(eVec.y) > abs(bestVec.y)) bestVec.y = eVec.y;
                    if (abs(eVec.z) > abs(bestVec.z)) bestVec.z = eVec.z;
                }
                vel += bestVec * (maxContrib.x + maxContrib.y + maxContrib.z);
            }
        }

        if (edgeFade < 1.0f)
        {
            Texture2D<float4> terrainTex = nv_fol_tex2d_byteoff(table0Bytes, t0.terrainTex);
            uint texW, texH;
            terrainTex.GetDimensions(texW, texH);

            float2 windStrMinMax = windCbv.Load<float2>(cbvOff + 176u);
            float3 terrainOrigin = windCbv.Load<float3>(cbvOff + 236u);
            float3 terrainScale  = windCbv.Load<float3>(cbvOff + 256u);
            float3 terrainCell   = windCbv.Load<float3>(cbvOff + 268u);

            float2 terrainUV = float2(
                (worldPos.x - terrainOrigin.x) * terrainScale.y,
                -(worldPos.y - terrainOrigin.y) * terrainScale.z + 1.0f);
            float4 g = terrainTex.GatherRed(terrainSampler, terrainUV);

            float fx = nv_fol_frac_clamped((float)texW * terrainUV.x - 0.5f);
            float fy = nv_fol_frac_clamped((float)texH * terrainUV.y - 0.5f);

            float d0 = g.y - g.z;
            float d1 = g.x - g.w;
            float d2 = g.z - g.w;

            float hTop = d2 * fx + g.w;
            float hBot = (g.y - g.x) * fx + g.x;
            float hBil = (hBot - hTop) * fy + hTop;
            float terrainZ = terrainScale.x * hBil + terrainOrigin.z;

            float zRange = terrainCell.z;
            float dhDy = (zRange * (d0 - d1)) * fx + (zRange * d1);
            float dhDxSlope = zRange * g.y + (-zRange * d2 - zRange * g.x);
            float dhDx = dhDxSlope * fy + (zRange * d2);

            float twoCellX = terrainCell.x + terrainCell.x;
            float twoCellY = terrainCell.y + terrainCell.y;
            float nRawX = twoCellY * dhDx;
            float nRawY = (-2.0f * terrainCell.x) * dhDy;
            float nRawZ = -(twoCellY * twoCellX);
            float nInvLen = rsqrt(nRawX * nRawX + nRawY * nRawY + nRawZ * nRawZ);
            float3 terrainN = float3(
                nv_fol_safe_mul(nRawX, nInvLen),
                nv_fol_safe_mul(nRawY, nInvLen),
                nv_fol_safe_mul(nRawZ, nInvLen));

            uint   numFF       = windCbv.Load(cbvOff + 0u);
            float4 globalWind4 = windCbv.Load<float4>(cbvOff + 160u);
            float  windStr     = lerp(windStrMinMax.x, windStrMinMax.y, saturate(worldPos.z * globalWind4.w));
            float3 windW       = globalWind4.xyz * windStr;
            float  dhBelow     = terrainZ - worldPos.z;

            uint ffStart = isPrevData ? numFF : 0u;
            uint ffEnd   = isPrevData ? (numFF << 1) : numFF;
            if (ffStart < ffEnd)
            {
                ByteAddressBuffer ffBuf = nv_fol_raw_srv_byteoff(table0Bytes, t0.ffBuf);
                float3 accWind = float3(0.0f, 0.0f, 0.0f);

                [loop]
                for (uint i = ffStart; i < ffEnd; ++i)
                {
                    uint base = i * 144u;
                    float4 hdr128 = ffBuf.Load<float4>(base + 128u);
                    float  weight   = hdr128.x;
                    float  lodScale = hdr128.y;
                    uint   normMode = asuint(hdr128.z);
                    uint   texSlot  = asuint(hdr128.w) & 0x07FFFFFFu;

                    float3 fOrig    = ffBuf.Load<float3>(base + 0u);
                    float2 fInvSize = ffBuf.Load<float2>(base + 24u);

                    float2 fUV = float2(
                        (worldPos.x - fOrig.x) * fInvSize.x,
                        -(worldPos.y - fOrig.y) * fInvSize.y + 1.0f);
                    float fLOD = (worldPos.z - fOrig.z) * lodScale;

                    Texture2D<float4> fTex = nv_fol_bindless_tex2d_nu(texSlot);
                    float3 s = fTex.SampleLevel(samp64, fUV, fLOD).xyz;

                    // Stage 1: remap sample before loading height-attenuation params (cuts peak live VGPRs)
                    float3 v = saturate((s - ffBuf.Load<float3>(base + 64u)) * ffBuf.Load<float3>(base + 80u));
                    v = v * ffBuf.Load<float3>(base + 112u) + ffBuf.Load<float3>(base + 96u);
                    if (normMode == 1u)
                    {
                        float l2 = v.x * v.x + v.y * v.y;
                        float inv = (l2 > 9.99999975e-05f) ? rsqrt(l2) : 0.0f;
                        v.xy *= inv;
                    }
                    else if (normMode == 2u)
                    {
                        float l2 = dot(v, v);
                        float inv = (l2 > 9.99999975e-05f) ? rsqrt(l2) : 0.0f;
                        v *= inv;
                    }

                    // Stage 2: height attenuation & accumulation
                    float4 p36 = ffBuf.Load<float4>(base + 36u);
                    float3 p52 = ffBuf.Load<float3>(base + 52u);
                    float tAbove = saturate((-dhBelow - p52.y) * p52.z);
                    float tBelow = saturate((dhBelow + p36.w) * p52.x);
                    float xyAmp  = (tAbove > 0.0f) ? (p36.y * tAbove) : (p36.x * tBelow);
                    float zAmp   = (1.0f - max(tAbove, tBelow)) * (p36.z * v.z);
                    float wEff   = (tAbove < 1.0f) ? weight : 0.0f;

                    accWind.x += (xyAmp * v.x) * wEff;
                    accWind.y += (xyAmp * v.y) * wEff;
                    accWind.z += zAmp * wEff;
                }
                windW += accWind;
            }

            float  dWN       = dot(windW, terrainN);
            float3 proj      = windW - terrainN * dWN;
            float  projLenSq = dot(proj, proj);
            float3 windProj  = (projLenSq > 0.00100000005f)
                ? (proj * (rsqrt(projLenSq) * sqrt(dot(windW, windW))))
                : float3(0.0f, 0.0f, 0.0f);

            float3 terrProjParams = windCbv.Load<float3>(cbvOff + 224u);
            float  terrFactor     = saturate((dhBelow + terrProjParams.x) * terrProjParams.y) * terrProjParams.z;
            float3 windBlended    = lerp(windW, windProj, terrFactor);
            vel = lerp(windBlended, vel, edgeFade);
        }
    }

    return vel * windCbv.Load<float>(cbvOff + 280u);
}

inline float3 nv_fol_eval_dynamic_wind_field(
    float3 worldPos,
    uint table0Bytes,
    float fluidAlphaScale,
    bool isPrevData,
    SamplerState terrainSampler,
    bool allowVolBAndWake)
{
    return nv_fol_eval_dynamic_wind_field_ex(
        worldPos, table0Bytes, fluidAlphaScale, isPrevData, terrainSampler, allowVolBAndWake, NV_WIND_T0_DEFERRED);
}

#endif // NV_FOLIAGE_WIND_HLSLI
