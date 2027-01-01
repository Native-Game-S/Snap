#ifndef NV_FOLIAGE_GRASS_HLSLI
#define NV_FOLIAGE_GRASS_HLSLI

// ============================================================================
// GTA VI Native PC — Clean-Room Grass Batch Mesh Shader Kernel (Unit 5)
// ============================================================================
// Shared across all 5 Grass Batch MS variants (identical 9-elem / 7-vec OSG1):
//   - 0a2843cebe7e (WIND=0, TRAMPLE=0, FLUTTER=0, 0 static samplers)
//   - 068d14cfd88b (WIND=1 static+gust, TRAMPLE=1, FLUTTER=1, 0 static samplers)
//   - 09a644b69369 (WIND=3 full 5-layer+gust, TRAMPLE=0, FLUTTER=0, 1 static sampler s0, #5 S06)
//   - 0a3418f14723 (WIND=2 light 5-layer+proc sine, TRAMPLE=1, FLUTTER=0, 1 static sampler s0)
//   - 25631bb47653 (WIND=3 full 5-layer+gust, TRAMPLE=1, FLUTTER=1, 1 static sampler s0, #1 S05 / #2 S02)
//
// Zero bridges, wave-agnostic (no [WaveSize(N)]), deduplicated descriptor handles,
// native integer umod/bit-extract, and shared curr/prev 24-bit PCG4D hashes.
// ============================================================================

#include "nv_foliage_wind.hlsli"

#ifndef NV_GRASS_WIND_MODE
#define NV_GRASS_WIND_MODE 0
#endif

#ifndef NV_GRASS_HAS_TRAMPLE
#define NV_GRASS_HAS_TRAMPLE 0
#endif

#ifndef NV_GRASS_HAS_FLUTTER
#define NV_GRASS_HAS_FLUTTER 0
#endif

// ----------------------------------------------------------------------------
// 1. Exact Per-Variant table1 & matCbv Byte Offset Tables
// ----------------------------------------------------------------------------
static const uint NV_GRASS_T1_BATCH    = 32u;
static const uint NV_GRASS_T1_INST     = 64u;
static const uint NV_GRASS_T1_MESHLET  = 96u;
static const uint NV_GRASS_T1_MV       = 128u;

#if NV_GRASS_HAS_TRAMPLE
static const uint NV_GRASS_T1_PIVOT    = 160u;
static const uint NV_GRASS_T1_VIS_IDX  = 192u;
static const uint NV_GRASS_T1_CHUNKMAT = 224u;
static const uint NV_GRASS_T1_FLATMASK = 256u;
#if (NV_GRASS_WIND_MODE == 1) || (NV_GRASS_WIND_MODE == 3)
static const uint NV_GRASS_T1_CURVETEX = 288u;
static const uint NV_GRASS_T1_CAMCBV   = 320u;
#else
static const uint NV_GRASS_T1_CAMCBV   = 288u;
#endif
#else
static const uint NV_GRASS_T1_VIS_IDX  = 160u;
static const uint NV_GRASS_T1_CHUNKMAT = 192u;
static const uint NV_GRASS_T1_FLATMASK = 224u;
#if (NV_GRASS_WIND_MODE == 1) || (NV_GRASS_WIND_MODE == 3)
static const uint NV_GRASS_T1_CURVETEX = 256u;
static const uint NV_GRASS_T1_CAMCBV   = 288u;
#else
static const uint NV_GRASS_T1_CAMCBV   = 256u;
#endif
#endif

// ----------------------------------------------------------------------------
// 2. Safe Vector & 24-bit PCG3D / PCG4D Hash Helpers
// ----------------------------------------------------------------------------
inline float3 nv_grass_safe_normalize3(float3 v)
{
    float invLen = rsqrt(dot(v, v));
    return float3(
        nv_fol_safe_mul(v.x, invLen),
        nv_fol_safe_mul(v.y, invLen),
        nv_fol_safe_mul(v.z, invLen));
}

inline float2 nv_grass_safe_normalize2(float2 v)
{
    float invLen = rsqrt(dot(v, v));
    return float2(nv_fol_safe_mul(v.x, invLen), nv_fol_safe_mul(v.y, invLen));
}

inline float2 nv_grass_pcg3_unit_dir(float3 p)
{
    uint x = (asuint(p.x) & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint y = (asuint(p.y) & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint z = (asuint(p.z) & 0xFFFFFFu) * 12616645u + 1013904223u;

    x += (y & 0xFFFFFFu) * (z & 0xFFFFFFu);
    y += (z & 0xFFFFFFu) * (x & 0xFFFFFFu);
    z += (x & 0xFFFFFFu) * (y & 0xFFFFFFu);

    x ^= x >> 12;
    y ^= y >> 12;
    z ^= z >> 12;

    x += (y & 0xFFFFFFu) * (z & 0xFFFFFFu);
    y += (z & 0xFFFFFFu) * (x & 0xFFFFFFu);

    float rx = (float)(x & 0xFFFFFFu) * 1.1920929e-07f - 1.0f;
    float ry = (float)(y & 0xFFFFFFu) * 1.1920929e-07f - 1.0f;
    return nv_grass_safe_normalize2(float2(rx, ry));
}

inline uint4 nv_grass_pcg4_step(uint4 v)
{
    v = (v & 0xFFFFFFu) * 12616645u + 1013904223u;
    v.x += (v.y & 0xFFFFFFu) * (v.w & 0xFFFFFFu);
    v.y += (v.z & 0xFFFFFFu) * (v.x & 0xFFFFFFu);
    v.z += (v.x & 0xFFFFFFu) * (v.y & 0xFFFFFFu);
    v.w += (v.y & 0xFFFFFFu) * (v.z & 0xFFFFFFu);
    v ^= v >> 12;
    v.x += (v.y & 0xFFFFFFu) * (v.w & 0xFFFFFFu);
    v.y += (v.z & 0xFFFFFFu) * (v.x & 0xFFFFFFu);
    v.z += (v.x & 0xFFFFFFu) * (v.y & 0xFFFFFFu);
    v.w += (v.y & 0xFFFFFFu) * (v.z & 0xFFFFFFu);
    return v;
}

// Computes baseUV in [0,1)^2 and normalized random 2D direction once; reused by both curr & prev frames.
inline void nv_grass_pcg4_uv_dir(float3 p, uint attrBits, out float2 baseUV, out float2 unitDir)
{
    uint4 v1 = nv_grass_pcg4_step(uint4(asuint(p.x), asuint(p.y), asuint(p.z), attrBits));
    baseUV = float2((float)(v1.x & 0xFFFFFFu), (float)(v1.y & 0xFFFFFFu)) * 5.96046448e-08f;

    uint4 v2 = nv_grass_pcg4_step(v1);
    float2 d = float2((float)(v2.x & 0xFFFFFFu), (float)(v2.y & 0xFFFFFFu)) * 1.1920929e-07f - 1.0f;
    unitDir = nv_grass_safe_normalize2(d);
}

// ----------------------------------------------------------------------------
// 3. Rodrigues Tilt Matrix Composition: M = Y * R_tilt^T  (row vectors M0, M1, M2)
// ----------------------------------------------------------------------------
inline void nv_grass_build_tilt_matrix(
    float3 instN,
    float3 y0, float3 y1, float3 y2,
    out float3 M0, out float3 M1, out float3 M2)
{
    float xySq = instN.x * instN.x + instN.y * instN.y;
    float sinT = sqrt(xySq);
    float invXY = rsqrt(xySq);
    float ax = nv_fol_safe_mul(-instN.y, invXY);
    float ay = nv_fol_safe_mul(instN.x, invXY);
    float omc = 1.0f - instN.z;
    bool tilted = (instN.z < 1.0f);

    float axSin = nv_fol_safe_mul(sinT, ax);
    float aySin = nv_fol_safe_mul(sinT, ay);
    float axAyOmc = nv_fol_safe_mul(nv_fol_safe_mul(ax, omc), ay);

    float R00 = tilted ? (ax * ax * omc + instN.z) : 1.0f;
    float R01 = tilted ? axAyOmc : 0.0f;
    float R02 = tilted ? aySin : 0.0f;
    float R11 = tilted ? (ay * ay * omc + instN.z) : 1.0f;
    float R12 = tilted ? (-axSin) : 0.0f;
    float R20 = tilted ? (-aySin) : 0.0f;
    float R21 = tilted ? axSin : 0.0f;
    float R22 = min(1.0f, instN.z);

    M0 = float3(
        y0.x * R00 + y0.y * R01 + y0.z * R02,
        y0.x * R01 + y0.y * R11 + y0.z * R12,
        y0.x * R20 + y0.y * R21 + y0.z * R22);
    M1 = float3(
        y1.x * R00 + y1.y * R01 + y1.z * R02,
        y1.x * R01 + y1.y * R11 + y1.z * R12,
        y1.x * R20 + y1.y * R21 + y1.z * R22);
    M2 = float3(
        y2.x * R00 + y2.y * R01 + y2.z * R02,
        y2.x * R01 + y2.y * R11 + y2.z * R12,
        y2.x * R20 + y2.y * R21 + y2.z * R22);
}

// ----------------------------------------------------------------------------
// 4. Flatten / Cut / Burn Mask Evaluation (t1 + NV_GRASS_T1_FLATMASK)
// ----------------------------------------------------------------------------
struct NvGrassFlattenResult
{
    bool   isCulled;
    bool   isBurnNoLift;
    float  strength;
    float2 flatDir;
};

inline NvGrassFlattenResult nv_grass_eval_flatten_mask(
    float3 samplePos,
    float3 instPos,
    float  scaledBladeH,
    uint   table1Bytes,
    ByteAddressBuffer grassGlobalCbv)
{
    NvGrassFlattenResult res;
    res.isCulled     = false;
    res.isBurnNoLift = false;
    res.strength     = 0.0f;
    res.flatDir      = float2(1.0f, 1.0f);

    float  flatRange = grassGlobalCbv.Load<float>(128u);
    float4 flatCenterUv = grassGlobalCbv.Load<float4>(132u);

    float  halfRange = flatRange * 0.5f;
    float  invRange  = 1.0f / flatRange;
    float  invHalf   = 1.0f / halfRange;
    float  border    = 10.0f * invRange;
    float  invBorder = 1.0f / border;

    float2 rel = float2(
        nv_fol_safe_mul(samplePos.x - flatCenterUv.x, invHalf),
        nv_fol_safe_mul(samplePos.y - flatCenterUv.y, invHalf));

    float tx = -(abs(rel.x) + (border - 1.0f));
    float ty = -(abs(rel.y) + (border - 1.0f));
    float fx = saturate((tx == 0.0f) ? 1.0f : (tx * invBorder + 1.0f));
    float fy = saturate((ty == 0.0f) ? 1.0f : (ty * invBorder + 1.0f));
    float edgeFade = min(fx, fy);

    if (edgeFade > 0.0f)
    {
        Texture2D<float4> flatMaskTex = nv_fol_tex2d_byteoff(table1Bytes, NV_GRASS_T1_FLATMASK);
        SamplerState samp66 = SamplerDescriptorHeap[66];
        float2 uv = float2(
            rel.x * 0.5f + (flatCenterUv.z + 0.5f),
            rel.y * -0.5f + (0.5f - flatCenterUv.w));
        float4 s = flatMaskTex.SampleLevel(samp66, uv, 0.0f);

        bool zeroRG_A = (s.r == 0.0f && s.g == 0.0f && s.a == 0.0f);
        bool oneRGB_zeroA = (s.r == 1.0f && s.g == 1.0f && s.b == 1.0f && s.a == 0.0f);

#if NV_GRASS_HAS_TRAMPLE
        res.isCulled = oneRGB_zeroA;
        float2 rawDir = s.rg;
        if (zeroRG_A)
        {
            res.isBurnNoLift = (s.b == 1.0f);
            rawDir = nv_grass_pcg3_unit_dir(instPos);
        }
        float str = saturate((scaledBladeH >= s.a) ? (8.0f * s.b) : 0.0f) * edgeFade;
        res.strength = str;
        if (str != 0.0f)
        {
            res.flatDir = rawDir * 2.0f - 1.0f;
        }
#else
        (void)instPos;
        (void)scaledBladeH;
        res.isCulled = zeroRG_A || oneRGB_zeroA;
#endif
    }

    return res;
}

// ----------------------------------------------------------------------------
// 5. Terrain Normal Tile Loop (t0 + 1920, stride 912 B, hiRes / loRes blend)
// ----------------------------------------------------------------------------
inline float3 nv_grass_eval_terrain_normal(
    float3 samplePos,
    float  viewDist,
    uint   tileTableBaseByte,
    int    numTiles,
    ByteAddressBuffer terrainTileTbl,
    ByteAddressBuffer grassGlobalCbv)
{
    if (numTiles <= 0)
        return float3(0.0f, 0.0f, 1.0f);

    bool   found   = false;
    uint   hiSlot  = 0u;
    uint   loSlot  = 0u;
    float2 foundUV = float2(0.0f, 0.0f);

    uint tileCount = (uint)numTiles;
    [loop]
    for (uint i = 0u; i < tileCount; ++i)
    {
        uint4 entry = terrainTileTbl.Load4(tileTableBaseByte + 140u + (i << 4));
        float tileX = (float)asint(entry.x);
        float tileY = (float)asint(entry.y);
        float dx = samplePos.x - tileX;
        float dy = samplePos.y - tileY;

        if (dx >= 0.0f && dx <= 512.0f && dy >= 0.0f && dy <= 512.0f)
        {
            float uNorm = dx * 0.001953125f;
            float vNorm = 1.0f - dy * 0.001953125f;
            if (saturate(uNorm) == uNorm && saturate(vNorm) == vNorm)
            {
                hiSlot  = entry.z & 0x07FFFFFFu;
                loSlot  = entry.w & 0x07FFFFFFu;
                foundUV = float2(
                    dx * 0.00194549561f + 0.001953125f,
                    -dy * 0.00194549561f + 0.998046875f);
                found = true;
                break;
            }
        }
    }

    if (!found)
        return float3(0.0f, 0.0f, 1.0f);

    bool hasHi = (hiSlot != 0u);
    bool hasLo = (loSlot != 0u);
    if (!hasHi && !hasLo)
        return float3(0.0f, 0.0f, 1.0f);

    // Compute hi/lo blend factor BEFORE sampling so we skip whichever texture has weight 0!
    float blendT = 0.0f;
    if (hasHi && hasLo)
    {
        float fadeSpan = grassGlobalCbv.Load<float>(168u);
        if (fadeSpan > 0.0f)
        {
            float fadeStart = grassGlobalCbv.Load<float>(164u);
            float distRel   = viewDist - fadeStart;
            blendT = saturate((distRel == 0.0f) ? 0.0f : (distRel / fadeSpan));
        }
    }

    SamplerState samp65 = SamplerDescriptorHeap[65];
    float3 nHi = float3(0.0f, 0.0f, 1.0f);
    float3 nLo = float3(0.0f, 0.0f, 1.0f);

    bool needHi = hasHi && (!hasLo || blendT < 1.0f);
    bool needLo = hasLo && (!hasHi || blendT > 0.0f);

    if (needHi)
    {
        Texture2D<float4> hiTex = nv_fol_bindless_tex2d_nu(hiSlot);
        float2 sHi = hiTex.SampleLevel(samp65, foundUV, 0.0f).xy;
        float hx = sHi.x * 2.0f - 1.0f;
        float hy = -2.0f * sHi.y + 1.0f; // hiRes inverted Y sign (exact match to oracle)
        float hz = sqrt(max(9.99999975e-05f, 1.0f - hx * hx - hy * hy));
        nHi = float3(hx, hy, hz);
    }
    if (needLo)
    {
        Texture2D<float4> loTex = nv_fol_bindless_tex2d_nu(loSlot);
        float2 sLo = loTex.SampleLevel(samp65, foundUV, 0.0f).xy;
        float lx = sLo.x * 2.0f - 1.0f;
        float ly = sLo.y * 2.0f - 1.0f; // loRes positive Y sign (exact match to oracle)
        float lz = sqrt(max(9.99999975e-05f, 1.0f - lx * lx - ly * ly));
        nLo = float3(lx, ly, lz);
    }

    if (!needLo)
        return nHi;
    if (!needHi)
        return nLo;
    return lerp(nHi, nLo, blendT);
}

// ----------------------------------------------------------------------------
// 6. Octahedral Normal Encode to [0, 1]^2 (exact match to TEXCOORD0.z)
// ----------------------------------------------------------------------------
inline float2 nv_grass_oct_encode_unorm(float3 n)
{
    float invL1 = 1.0f / (abs(n.x) + abs(n.y) + abs(n.z));
    float ox = nv_fol_safe_mul(n.x, invL1);
    float oy = nv_fol_safe_mul(n.y, invL1);
    float fold = saturate(nv_fol_safe_mul(n.z, -invL1));
    ox += (ox >= 0.0f) ? fold : (-fold);
    oy += (oy >= 0.0f) ? fold : (-fold);
    return float2(ox * 0.5f + 0.5f, oy * 0.5f + 0.5f);
}

// ----------------------------------------------------------------------------
// 7. Gust Wind Kernels (Pass 1 Micro-Flutter & Pass 2 Clump Bend + Wave Map)
// ----------------------------------------------------------------------------
#if NV_GRASS_HAS_FLUTTER
struct NvGrassFlutterParams
{
    float2 spdRange;
    float2 freq;
    float2 ampZ;
    float2 ampX;
    float2 ampY;
    float  phaseScale;
};

inline float3 nv_grass_eval_gust_flutter(
    float  windSpeed,
    float  gTime,
    float  col1R,
    float2 baseUV,
    float2 unitDir,
    float3 M0, float3 M1, float3 M2,
    NvGrassFlutterParams fp,
    Texture2D<float4> gustTex,
    Texture1D<float4> curveTex)
{
    SamplerState samp65 = SamplerDescriptorHeap[65];
    SamplerState samp67 = SamplerDescriptorHeap[67];

    float spdDenom = fp.spdRange.y - fp.spdRange.x;
    float spdNum   = windSpeed - fp.spdRange.x;
    float curveU   = saturate((spdNum == 0.0f) ? 0.0f : (spdNum / spdDenom));
    float curveG   = curveTex.SampleLevel(samp65, curveU, 0.0f).g;

    float timeTurns = gTime * NV_FOL_INV_2PI;
    float f0 = fp.freq.x * 0.00999999978f;
    float f1 = fp.freq.y * 0.00999999978f;
    float ph0 = f0 * timeTurns + fp.phaseScale * (f0 * col1R);
    float ph1 = f1 * timeTurns + fp.phaseScale * (f1 * col1R);

    float3 s0 = gustTex.SampleLevel(samp67, baseUV + unitDir * ph0, 0.0f).rgb;
    float3 s1 = gustTex.SampleLevel(samp67, baseUV + unitDir * ph1, 0.0f).rgb;
    float3 n3 = lerp(s0 * 2.0f - 1.0f, s1 * 2.0f - 1.0f, curveG);

    float wCol = col1R * 0.00999999978f;
    float dx = (wCol * lerp(fp.ampX.x, fp.ampX.y, curveG)) * n3.x;
    float dy = (wCol * lerp(fp.ampY.x, fp.ampY.y, curveG)) * n3.y;
    float dz = (wCol * lerp(fp.ampZ.x, fp.ampZ.y, curveG)) * n3.z;

    return dx * M0 + dy * M1 + dz * M2;
}
#endif // NV_GRASS_HAS_FLUTTER

#if (NV_GRASS_WIND_MODE == 1) || (NV_GRASS_WIND_MODE == 3)
struct NvGrassGustBendParams
{
    float2 spdRange;
    float2 freq;
    float2 amp;
    float  phaseScale;
    float  bendBias;
};

inline void nv_grass_eval_gust_bend(
    float3 windDirIn,
    float  windSpeed,
    float  gTime,
    float  flutterWeight,
    float3 instPos,
    float  localPosZ,
    float  bladeMinH,
    float  bladeMaxH,
    float2 baseUV,
    float2 unitDir,
    uint   grassFlags,
    bool   isPrevFrame,
    uint   table0Bytes,
    ByteAddressBuffer grassGlobalCbv,
    NvGrassGustBendParams gp,
    Texture2D<float4> gustTex,
    Texture1D<float4> curveTex,
    out float  outBend,
    out float3 outDir)
{
    SamplerState samp65 = SamplerDescriptorHeap[65];
    SamplerState samp67 = SamplerDescriptorHeap[67];

    float spdDenom = gp.spdRange.y - gp.spdRange.x;
    float spdNum   = windSpeed - gp.spdRange.x;
    float curveU   = saturate((spdNum == 0.0f) ? 0.0f : (spdNum / spdDenom));
    float curveR   = curveTex.SampleLevel(samp65, curveU, 0.0f).r;

    float timeTurns = gTime * NV_FOL_INV_2PI;
    float invW = 1.0f - flutterWeight;
    float f0 = gp.freq.x * 0.00999999978f;
    float f1 = gp.freq.y * 0.00999999978f;
    float ph0 = f0 * timeTurns + gp.phaseScale * (f0 * invW);
    float ph1 = f1 * timeTurns + gp.phaseScale * (f1 * invW);

    float g0 = gustTex.SampleLevel(samp67, baseUV + unitDir * ph0, 0.0f).b;
    float g1 = gustTex.SampleLevel(samp67, baseUV + unitDir * ph1, 0.0f).b;
    float gustVal = lerp(g0 * gp.amp.x, g1 * gp.amp.y, curveR);

    float num = ((gp.bendBias + 1.0f) * flutterWeight) * gustVal;
    float bend = (num == 0.0f) ? 0.0f : (num / (gp.bendBias + flutterWeight));
    float3 dir = windDirIn;

    if ((grassFlags & 4u) == 0u)
    {
        SamplerState samp66 = SamplerDescriptorHeap[66];
        Texture2D<float4> waveTex = nv_fol_tex2d_byteoff(table0Bytes, 4064u);
        ByteAddressBuffer windCbv = nv_fol_raw_srv_byteoff(table0Bytes, 896u);

        float4 w220 = grassGlobalCbv.Load<float4>(220u);
        float3 w236 = grassGlobalCbv.Load<float3>(236u);
        float3 gWindDir = windCbv.Load<float3>(isPrevFrame ? 840u : 160u);

        float2 waveUV = instPos.xy * w220.y - gWindDir.xy * (w220.z * timeTurns);
        float3 waveRGB = waveTex.SampleLevel(samp66, waveUV, 0.0f).rgb;

        float s01 = sin(timeTurns) * 0.5f + 0.5f;
        float c01 = cos(timeTurns) * 0.5f + 0.5f;
        float waveVal = lerp(waveRGB.r, lerp(waveRGB.g, waveRGB.b, s01), c01);

        float hDenom = bladeMaxH - bladeMinH;
        float hNum   = localPosZ - bladeMinH;
        float hFrac  = saturate((hNum == 0.0f) ? 0.0f : (hNum / hDenom));
        float hExp   = w236.x * waveVal + 1.0f;
        float hPow   = exp2(nv_fol_safe_mul(hExp, log2(hFrac)));

        float spdThresh = lerp(gp.spdRange.x, gp.spdRange.y, w220.x);
        float wSpdDenom = gp.spdRange.y - spdThresh;
        float wSpdNum   = windSpeed - spdThresh;
        float spdFac    = saturate((wSpdNum == 0.0f) ? 0.0f : (wSpdNum / wSpdDenom));

        float waveEff = nv_fol_safe_mul(waveVal * spdFac, hPow);
        float waveBend = nv_fol_safe_mul(w220.w, waveEff);
        bend = lerp(waveBend, bend, w236.z);

        dir = nv_grass_safe_normalize3(lerp(gWindDir, windDirIn, w236.y));
    }

    outBend = bend;
    outDir  = dir;
}
#endif // WIND_MODE 1 or 3

// ----------------------------------------------------------------------------
// 8. Procedural Sine-Oscillation Wind Bend (NV_GRASS_WIND_MODE == 2, 0a3418f14723)
// ----------------------------------------------------------------------------
#if NV_GRASS_WIND_MODE == 2
inline float3 nv_grass_eval_proc_bent_up(
    float3 dynWind,
    float  gTime,
    float  phaseBase,
    float  bendWeight,
    float3 M0,
    float3 M2,
    float4 spdFreq,
    float2 ampMinMax)
{
    float  wLen = sqrt(dot(dynWind, dynWind));
    float  spdDenom = spdFreq.y - spdFreq.x;
    float  spdNum   = wLen - spdFreq.x;
    float  tSpd = saturate((spdNum == 0.0f) ? 0.0f : (spdNum / spdDenom));

    float  osc0 = sin(gTime * spdFreq.z + phaseBase);
    float  osc1 = sin(gTime * spdFreq.w + phaseBase);
    float  osc2 = sin(gTime + phaseBase);
    float  amp  = lerp(ampMinMax.x, ampMinMax.y, tSpd) * 0.5f;

    float3 normM0 = nv_grass_safe_normalize3(M0);
    float3 finalW = dynWind * (1.0f + 0.75f * osc2)
                  + normM0 * (dot(M0, dynWind) * amp * lerp(osc0, osc1, tSpd));

    float3 wScaled = finalW * bendWeight;
    float3 axis = cross(M2, wScaled);
    float  axisLenSq = dot(axis, axis);
    float  bendT = clamp(exp2(0.100000001f * log2(axisLenSq)), 0.0f, 0.800000012f);
    float3 proj = cross(axis, M2);
    return nv_grass_safe_normalize3(lerp(M2, proj, bendT));
}
#endif // NV_GRASS_WIND_MODE == 2

// ----------------------------------------------------------------------------
// 9. Grass Trample Kernel (Loop A Crushers + Loop B Pushers + Crush Blend)
// ----------------------------------------------------------------------------
#if NV_GRASS_HAS_TRAMPLE
inline uint nv_grass_extract_u8(ByteAddressBuffer buf, uint baseByte, uint idx)
{
    uint word = buf.Load(baseByte + (idx & ~3u));
    return (word >> ((idx & 3u) << 3)) & 0xFFu;
}

inline float3 nv_grass_eval_trample_frame(
    float3 posIn,
    float3 instPos,
    float3 clumpPos,
    float3 projOnGround,
    float3 instN,
    float3 localN,
    float  scaledLocalZ,
    float  col2G,
    float  col2B,
    float  tallGrassFactor,
    float  shortGrassFactor,
    float  heightRamp,
    uint   allowStiff,
    float  trampleStiffness,
    float  trampleHeightOvr,
    uint   tileBaseByte,
    uint   colliderBufByteOff,
    uint   loopACountOff,
    uint   loopAIdxOff,
    uint   loopBCountOff,
    uint   loopBIdxOff,
    uint   table0Bytes,
    ByteAddressBuffer terrainTileTbl,
    ByteAddressBuffer grassGlobalCbv)
{
    int countA = asint(terrainTileTbl.Load(tileBaseByte + loopACountOff));
    int countB = asint(terrainTileTbl.Load(tileBaseByte + loopBCountOff));
    if (countA <= 0 && countB <= 0)
        return posIn;

    ByteAddressBuffer colBuf = nv_fol_raw_srv_byteoff(table0Bytes, colliderBufByteOff);
    bool  hasHeightOvr = (trampleHeightOvr != 0.0f);
    float invStiffClamped = clamp(1.0f - trampleStiffness, 0.200000003f, 1.0f);
    float hShrink = 0.100000001f * (1.0f - tallGrassFactor);
    bool  useStiffFalloff = (allowStiff != 0u);

    // Loop A: Capsule / Box Crushers — track max crush factor, direction, and distance
    float  bestDist  = 0.150000006f;
    float  bestCrush = 0.0f;
    float2 bestDir   = float2(1.0f, 1.0f);
    uint   bestOutward = 0u;

    if (countA > 0)
    {
        uint nA = (uint)countA;
        [loop]
        for (uint i = 0u; i < nA; ++i)
        {
            uint ci = nv_grass_extract_u8(terrainTileTbl, tileBaseByte + loopAIdxOff, i);
            uint cb = ci * 60u;
            uint cFlags = colBuf.Load(cb + 56u);
            float3 cCenter = colBuf.Load<float3>(cb + 0u);

            if ((cFlags & 2u) != 0u)
            {
                if (!hasHeightOvr)
                    continue;
                float planeH = dot(cCenter, instN) - dot(projOnGround, instN);
                if (planeH < -0.200000003f)
                    continue;
            }

            float4 cAxisLenRad = colBuf.Load<float4>(cb + 12u);
            float2 cFalloff    = colBuf.Load<float2>(cb + 44u);
            float  cStrength   = colBuf.Load<float>(cb + 28u);

            float2 dXY = cCenter.xy - clumpPos.xy;
            float  dXY2 = dot(dXY, dXY);
            float  invDXY = rsqrt(dXY2);
            float2 dirXY = float2(nv_fol_safe_mul(dXY.x, invDXY), nv_fol_safe_mul(dXY.y, invDXY));

            bool  belowCenter = (cCenter.z > clumpPos.z);
            float dZ = belowCenter ? (cCenter.z - clumpPos.z) : 0.0f;
            float dist3 = sqrt(dXY2 + dZ * dZ);

            float subH = ((cFlags & 8u) == 0u) ? hShrink : 0.0f;
            float effLen = cAxisLenRad.z - subH;
            float rad = cAxisLenRad.w;
            float aspect = saturate(effLen / rad - 1.0f);
            float capHalf = effLen - (0.75f - 0.5f * aspect) * rad;
            float capHalfAbs = abs(capHalf);

            float projAxis = dot(cAxisLenRad.xy, clumpPos.xy - cCenter.xy);
            float clampedAxis = (abs(projAxis) > capHalfAbs)
                ? ((projAxis != 0.0f) ? ((projAxis > 0.0f ? 1.0f : -1.0f) * capHalfAbs) : 0.0f)
                : projAxis;

            float3 toClosest = float3(
                (clumpPos.x - cCenter.x) - clampedAxis * cAxisLenRad.x,
                (clumpPos.y - cCenter.y) - clampedAxis * cAxisLenRad.y,
                belowCenter ? (clumpPos.z - cCenter.z) : 0.0f);
            float closestLen = sqrt(dot(toClosest, toClosest));

            float atten = 1.0f;
            if (closestLen > 0.0f)
            {
                float invCL = 1.0f / closestLen;
                float2 nToC = float2(nv_fol_safe_mul(toClosest.x, invCL), nv_fol_safe_mul(toClosest.y, invCL));
                float alignAxis = abs(dot(cAxisLenRad.xy, nToC));
                float effRad = (1.0f + (-0.25f - 0.5f * aspect) * alignAxis) * rad;
                float span = useStiffFalloff ? cFalloff.y : cFalloff.x;
                float over = closestLen - effRad;
                atten = 1.0f - saturate((over == 0.0f) ? 0.0f : (over / span));
            }

            float cVal = cStrength * atten;
            if ((cFlags & 4u) != 0u)
                cVal = (cVal * cStrength) * invStiffClamped;

            if (cVal >= bestCrush)
            {
                bestCrush   = cVal;
                bestDist    = dist3;
                bestDir     = dirXY;
                bestOutward = ((cFlags & 1u) != 0u) ? 1u : 0u;
            }
        }
    }

    // Loop B: Spherical / Ellipsoid Pushers — bend grass tip outward along ground plane
    float3 pos = posIn;
    if (countB > 0)
    {
        float radTallScale = 1.0f + 0.5f * tallGrassFactor;
        float pushGroundZ  = projOnGround.z + 0.0500000007f;
        float angWeight    = grassGlobalCbv.Load<float>(148u);

        uint nB = (uint)countB;
        [loop]
        for (uint i = 0u; i < nB; ++i)
        {
            uint ci = nv_grass_extract_u8(terrainTileTbl, tileBaseByte + loopBIdxOff, i);
            uint cb = ci * 60u;
            uint cFlags = colBuf.Load(cb + 56u);
            if (!hasHeightOvr && ((cFlags >> 1) & 1u) != 0u)
                continue;

            float4 c0   = colBuf.Load<float4>(cb + 0u);  // xyz=center, w=fwd.x
            float4 c16  = colBuf.Load<float4>(cb + 16u); // x=fwd.y, y=radMax, z=radMin, w=strength
            float2 cVel = colBuf.Load<float2>(cb + 32u);
            float  cHSpan = colBuf.Load<float>(cb + 52u);

            float2 dXY = c0.xy - clumpPos.xy;
            float  dXY2 = dot(dXY, dXY);
            float  distXY = sqrt(dXY2);
            float  invDXY = rsqrt(dXY2);
            float2 toColXY = float2(nv_fol_safe_mul(dXY.x, invDXY), nv_fol_safe_mul(dXY.y, invDXY));

            float rMax = ((cFlags & 8u) == 0u) ? c16.y : (c16.y * radTallScale);
            float rMin = ((cFlags & 8u) == 0u) ? c16.z : (c16.z * radTallScale);

            float fwdDot = c0.w * toColXY.x + c16.x * toColXY.y;
            float ellipRad = rMin + (rMax - rMin) * (fwdDot * fwdDot);
            float radFac = saturate(1.0f - distXY / ellipRad);

            float hDiff = -(c0.z - clumpPos.z);
            float hFac  = saturate((hDiff == 0.0f) ? 1.0f : (1.0f + hDiff / cHSpan));

            float pushW = (radFac * col2B) * abs(c16.w) * hFac;
            if (pushW > 0.0f)
            {
                float2 pushDir = nv_grass_safe_normalize2(cVel - angWeight * toColXY);
                if (c16.w < 0.0f)
                    pushDir = -pushDir;

                float pushAmt = ((cFlags & 4u) == 0u)
                    ? pushW
                    : ((c16.w * pushW) * invStiffClamped);
                pushAmt = saturate(pushAmt);

                float  dN = dot(pushDir, instN.xy);
                float3 tanDir = float3(pushDir - dN * instN.xy, -dN * instN.z);
                float  invTan = rsqrt(dot(tanDir, tanDir));
                float  lenZ   = nv_fol_safe_mul(scaledLocalZ, invTan);
                float  xyScale = 1.0f - 0.5f * saturate(pushW * 1.33333337f);

                float3 delta = float3(
                    (projOnGround.x - pos.x) + nv_fol_safe_mul(tanDir.x, lenZ) * xyScale,
                    (projOnGround.y - pos.y) + nv_fol_safe_mul(tanDir.y, lenZ) * xyScale,
                    (pushGroundZ - pos.z) + nv_fol_safe_mul(-scaledLocalZ * (dN * instN.z), invTan));
                pos += delta * pushAmt;
            }
        }
    }

    // Apply Loop A Crush Deformation (crushDir sin() computed ONLY when crushAmt > 0!)
    float crushAmt = (0.99000001f * heightRamp) * bestCrush;
    if (crushAmt > 0.0f)
    {
        float2 crushDir;
        if (useStiffFalloff)
        {
            float a0 = col2G * 1298.9801f + col2G * (-7823.30029f);
            float a1 = col2G * 78.2330017f - col2G * 12.9898005f;
            crushDir = 0.5f - float2(
                nv_fol_frac_clamped(sin(a0) * 43758.5469f),
                nv_fol_frac_clamped(sin(a1) * 43758.5469f));
        }
        else
        {
            crushDir = (bestOutward != 0u) ? (-bestDir) : localN.xy;
        }

        float  dN = dot(crushDir, instN.xy);
        float3 tanDir = float3(crushDir - dN * instN.xy, -dN * instN.z);
        float  invTan = rsqrt(dot(tanDir, tanDir));

        float3 rel = pos - instPos;
        float  hAlongN = dot(rel, instN);
        float  baseZ = pos.z - hAlongN * instN.z;
        float  minZ = min(instPos.z, baseZ);
        float  xyScale = 1.0f - 0.5f * saturate(crushAmt * 1.33333337f);
        float  lift = 0.0299999993f - 0.00999999978f * shortGrassFactor;

        float3 tanScaled = float3(
            nv_fol_safe_mul(tanDir.x * scaledLocalZ, invTan),
            nv_fol_safe_mul(tanDir.y * scaledLocalZ, invTan),
            nv_fol_safe_mul(tanDir.z * scaledLocalZ, invTan));

        float sinkZ = (pos.z - 1.0f) + saturate(bestDist * 6.66666651f);
        float dZ = ((lift - pos.z + minZ) + tanScaled.z) + (baseZ - minZ) * shortGrassFactor;

        pos.x += (tanScaled.x * xyScale - hAlongN * instN.x) * crushAmt;
        pos.y += (tanScaled.y * xyScale - hAlongN * instN.y) * crushAmt;
        pos.z = sinkZ + dZ * crushAmt;
    }

    return pos;
}

// Post-Trample Flatten Mask Bend (applied identically to currPos and prevPos)
inline float3 nv_grass_apply_flatten_bend(
    float3 pos,
    float3 instPos,
    float3 instN,
    float2 flatDir,
    float  scaledLocalZ,
    float  shortGrassFactor,
    bool   isBurnNoLift,
    float  flattenAmt)
{
    float  dN = dot(flatDir, instN.xy);
    float3 tanDir = float3(flatDir - dN * instN.xy, -dN * instN.z);
    float  invTan = rsqrt(dot(tanDir, tanDir));

    float3 rel = pos - instPos;
    float  hAlongN = dot(rel, instN);
    float  baseZ = pos.z - hAlongN * instN.z;
    float  minZ = min(instPos.z, baseZ);
    float  xyScale = 1.0f - 0.5f * saturate(flattenAmt * 1.33333337f);
    float  lift = isBurnNoLift ? 0.0f : (0.0299999993f - 0.00999999978f * shortGrassFactor);

    float3 tanScaled = float3(
        nv_fol_safe_mul(tanDir.x * scaledLocalZ, invTan),
        nv_fol_safe_mul(tanDir.y * scaledLocalZ, invTan),
        nv_fol_safe_mul(tanDir.z * scaledLocalZ, invTan));

    float dZ = ((lift - pos.z + minZ) + tanScaled.z) + (baseZ - minZ) * shortGrassFactor;
    pos.x += (tanScaled.x * xyScale - hAlongN * instN.x) * flattenAmt;
    pos.y += (tanScaled.y * xyScale - hAlongN * instN.y) * flattenAmt;
    pos.z += dZ * flattenAmt;
    return pos;
}
#endif // NV_GRASS_HAS_TRAMPLE

#endif // NV_FOLIAGE_GRASS_HLSLI
