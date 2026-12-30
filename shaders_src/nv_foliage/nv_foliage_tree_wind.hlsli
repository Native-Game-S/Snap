#ifndef NV_FOLIAGE_TREE_WIND_HLSLI
#define NV_FOLIAGE_TREE_WIND_HLSLI

// ============================================================================
// GTA VI Native PC — Clean-Room Register-Diet Hierarchical Tree Wind Kernel
// ============================================================================
// Shared across:
//   - Unit 3 (4 keys): fea815e9d5c0, 2683a6cf7947, 41a8ec10e19f, a680ea5a7776
//   - Unit 4 (skinned tree wind): 472dc0d47412, 4c03ec808f09
//   - Unit 6 (CascadeShadows MSNC): 839a4b0e8e4c, 54b302b5bfc3
//   - Unit 7 (Trunk Deferred MS/MSNC): a410298d4020, 728311fabccf
//
// Register-diet design (targets Ada <= 65-75 live SSA registers, zero spills):
//   - Single [loop] for 5-layer dynamic wind setup writing directly into LDS
//   - Single merged [loop] for ancestor + self branch chain (eliminates 3x inline bloat)
//   - Strictly sequential curr -> early outVerts write -> prev -> prevClipMV
//   - Zero-VGPR exact skips: early single-inst cull, samePos/sameRot dedup,
//     lodW == 0 branch skip, vCol.b == 0 leaf flutter skip, lodW == 0 s1 skip
// ============================================================================

#include "nv_foliage_wind.hlsli"

#ifndef NV_TREE_HAS_DYNAMIC_WIND
#define NV_TREE_HAS_DYNAMIC_WIND 1
#endif

#ifndef NV_TREE_BILLBOARD_MODE
#define NV_TREE_BILLBOARD_MODE 0
#endif

#ifndef NV_TREE_HAS_SKINNING
#define NV_TREE_HAS_SKINNING 0
#endif

#if NV_TREE_HAS_SKINNING
#include "nv_foliage_skinning.hlsli"
#ifndef NV_TREE_T1_DEF_SKIN_OFF
static const uint NV_TREE_T1_DEF_SKIN_OFF  = 32u;
#endif
#ifndef NV_TREE_T1_PREV_MAT
static const uint NV_TREE_T1_PREV_MAT      = 64u;
#endif
#ifndef NV_TREE_T1_DRAW_BATCH
static const uint NV_TREE_T1_DRAW_BATCH    = 96u;
#endif
#ifndef NV_TREE_T1_PREV_SKIN_IDX
static const uint NV_TREE_T1_PREV_SKIN_IDX = 128u;
#endif
#ifndef NV_TREE_T1_CURR_MAT
static const uint NV_TREE_T1_CURR_MAT      = 160u;
#endif
#ifndef NV_TREE_T1_MESHLET
static const uint NV_TREE_T1_MESHLET       = 192u;
#endif
#ifndef NV_TREE_T1_MV_SCALE
static const uint NV_TREE_T1_MV_SCALE      = 224u;
#endif
#ifndef NV_TREE_T1_CURR_SKIN_IDX
static const uint NV_TREE_T1_CURR_SKIN_IDX = 256u;
#endif
#ifndef NV_TREE_T1_INST_IDX
static const uint NV_TREE_T1_INST_IDX      = 288u;
#endif
#ifndef NV_TREE_T1_CULL_MASK
static const uint NV_TREE_T1_CULL_MASK     = 320u;
#endif
#ifndef NV_TREE_T1_CURVE_TEX
static const uint NV_TREE_T1_CURVE_TEX     = 352u;
#endif
#ifndef NV_TREE_T1_CAM_CBV
static const uint NV_TREE_T1_CAM_CBV       = 384u;
#endif
#else
#ifndef NV_TREE_T1_PREV_MAT
static const uint NV_TREE_T1_PREV_MAT      = 64u;
#endif
#ifndef NV_TREE_T1_DRAW_BATCH
static const uint NV_TREE_T1_DRAW_BATCH    = 96u;
#endif
#ifndef NV_TREE_T1_CURR_MAT
static const uint NV_TREE_T1_CURR_MAT      = 128u;
#endif
#ifndef NV_TREE_T1_MESHLET
static const uint NV_TREE_T1_MESHLET       = 160u;
#endif
#ifndef NV_TREE_T1_MV_SCALE
static const uint NV_TREE_T1_MV_SCALE      = 192u;
#endif
#ifndef NV_TREE_T1_INST_IDX
static const uint NV_TREE_T1_INST_IDX      = 224u;
#endif
#ifndef NV_TREE_T1_CULL_MASK
static const uint NV_TREE_T1_CULL_MASK     = 256u;
#endif
#ifndef NV_TREE_T1_CURVE_TEX
static const uint NV_TREE_T1_CURVE_TEX     = 288u;
#endif
#ifndef NV_TREE_T1_CAM_CBV
static const uint NV_TREE_T1_CAM_CBV       = 320u;
#endif
#endif

// ----------------------------------------------------------------------------
// 1. Safe Vector & Projection Helpers
// ----------------------------------------------------------------------------
inline float3 nv_tree_safe_normalize(float3 v)
{
    float invLen = rsqrt(dot(v, v));
    return float3(
        nv_fol_safe_mul(v.x, invLen),
        nv_fol_safe_mul(v.y, invLen),
        nv_fol_safe_mul(v.z, invLen));
}

inline float3 nv_tree_project_local_wind_rows(
    float3 worldWind,
    float3 row0, float3 row1, float3 row2)
{
    float l0 = dot(row0, row0);
    float l1 = dot(row1, row1);
    float l2 = dot(row2, row2);
    return float3(
        (l0 > 0.0f) ? nv_fol_safe_mul(dot(worldWind, row0), rsqrt(l0)) : 0.0f,
        (l1 > 0.0f) ? nv_fol_safe_mul(dot(worldWind, row1), rsqrt(l1)) : 0.0f,
        (l2 > 0.0f) ? nv_fol_safe_mul(dot(worldWind, row2), rsqrt(l2)) : 0.0f);
}

// ----------------------------------------------------------------------------
// 2. 2x2 Wind Shelter Map, Species LOD Fade, and Instance Wind RNG Seed
// ----------------------------------------------------------------------------
inline float nv_tree_eval_shelter_scale_ex(
    float2 instCamRelXY,
    float2 camOriginFracXY,
    uint   table0Bytes,
    uint   shelterTableByteOff)
{
    ByteAddressBuffer shelterTbl = nv_fol_raw_srv_byteoff(table0Bytes, shelterTableByteOff);
    float2 mapOrigin = shelterTbl.Load<float2>(0u);
    float2 relXY     = ((instCamRelXY - camOriginFracXY) - mapOrigin) * 0.001953125f;

    float shelterG = 0.0f;
    if (relXY.x >= 0.0f && relXY.y >= 0.0f && relXY.x < 2.0f && relXY.y < 2.0f)
    {
        uint tx = (uint)relXY.x;
        uint ty = (uint)relXY.y;
        uint rawSlot = shelterTbl.Load(8u + (((ty << 1) + tx) << 2)) & 0x07FFFFFFu;
        uint idx = rage_bindless_view_slot(rawSlot, RAGE_NULL_SRV_TEX2D);
        Texture2D<float4> tileTex = ResourceDescriptorHeap[NonUniformResourceIndex(idx)];
        SamplerState samp65 = SamplerDescriptorHeap[65];

        float u = nv_fol_frac_clamped(relXY.x);
        float v = 1.0f - nv_fol_frac_clamped(relXY.y);
        shelterG = tileTex.SampleLevel(samp65, float2(u, v), 0.0f).y;
    }
    return 1.0f - shelterG;
}

inline float nv_tree_eval_shelter_scale(float2 instCamRelXY, float2 camOriginFracXY, uint table0Bytes)
{
    return nv_tree_eval_shelter_scale_ex(instCamRelXY, camOriginFracXY, table0Bytes, 2368u);
}

inline float nv_tree_eval_lod_weight(
    float3 instCamRel,
    float3 camRefPos,
    float  lodStart,
    float  lodInvRange,
    Texture1D<float4> curveTex)
{
    if (lodStart <= 0.0f)
    {
        return 1.0f;
    }
    float3 d = instCamRel - camRefPos;
    float  dist = sqrt(dot(d, d));
    float  u = saturate(1.0f - (dist - lodStart) * lodInvRange);
    SamplerState samp65 = SamplerDescriptorHeap[65];
    return 1.0f - curveTex.SampleLevel(samp65, u, 0.0f).z;
}

inline uint nv_tree_compute_inst_seed(
    ByteAddressBuffer drawBatchBuf,
    uint   useMatSeedFlag,
    uint   instMeta,
    float3 currMatTrans)
{
    if (useMatSeedFlag != 0u)
    {
        float sVal = (float)(instMeta >> 24) * 0.00392156886f;
        return asuint(sVal);
    }
    uint2 seedPair = drawBatchBuf.Load2(40u);
    if ((seedPair.x & 1u) != 0u)
    {
        return seedPair.y;
    }
    return nv_wind_hash_pos_seed(currMatTrans);
}

// ----------------------------------------------------------------------------
// 3. Compact Threadgroup Instance Cache (216-224 B LDS for packShift == 0)
// ----------------------------------------------------------------------------
struct NvTreeInstanceContext
{
    float3 currRow0;
    float3 currRow1;
    float3 currRow2;
    float3 prevRow0;
    float3 prevRow1;
    float3 prevRow2;
    float3 instCamRel;
    float3 prevInstCamRel;
    float3 color1Rgb;
    float  instAlpha;
    float  instFade;

    uint   matIdx;
    uint   isCulled;
    uint   skipWind;
    uint   trunkIdx;

    float  rng0f;
    float  rng1f;
    float  rng2f;

    float  currShelter;
    float  prevShelter;
    float  currLodW;
    float  prevLodW;

    float3 currLocalWind08;
    float3 currLocalWind10;
    float3 prevLocalWind08;
    float3 prevLocalWind10;
    float  currWorldWind08Mag;
    float  prevWorldWind08Mag;
#if NV_TREE_HAS_SKINNING
    uint   currSkinBase;
    uint   prevSkinBase;
#endif
};

// ----------------------------------------------------------------------------
// 4. Hierarchical Branch Chain + Rotation Frame M + Trunk Fallback
// ----------------------------------------------------------------------------
inline float3 nv_tree_eval_node_bend(
    ByteAddressBuffer branchBuf,
    Texture1D<float4> curveTex,
    Texture2D<float4> gustTex,
    uint   nodeIdx,
    float  hParam,
    float3 col0, float3 col1, float3 col2,
    float3 windDir,
    float  windLen,
    float  lodWeight,
    bool   useCurveTex,
    float  timeTurns,
    float  rng0f,
    float  rng1f,
    inout uint curSeed,
    out float outSlope0,
    out float outSlope1,
    out float3 outTAxis0,
    out float3 outTAxis1,
    out float3 outTCross)
{
    uint  base   = nodeIdx * 80u;
    uint  w0     = branchBuf.Load(base + 0u);
    uint4 w3456  = branchBuf.Load4(base + 12u);
    float steadyLeanScale = branchBuf.Load<float>(base + 28u);
    float3 bendAxis0      = branchBuf.Load<float3>(base + 32u);
    float3 bendAxis1      = branchBuf.Load<float3>(base + 44u);

    uint  curveIdx        = (w0 >> 8) & 7u;
    float bendScale       = max(9.99999975e-05f, f16tof32(w0 >> 16));
    float gustWeightScale = f16tof32(w3456.x >> 16);
    float windMin         = f16tof32(w3456.y & 0xFFFFu);
    float windMax         = f16tof32(w3456.y >> 16);
    float freq0           = f16tof32(w3456.z & 0xFFFFu) * 0.00999999978f;
    float freq1           = f16tof32(w3456.z >> 16) * 0.00999999978f;
    float gustAmpMin      = f16tof32(w3456.w & 0xFFFFu);
    float gustAmpMax      = f16tof32(w3456.w >> 16);

    // Chained 24-bit LCG RNG (exact Oracle sequence)
    uint  seed2 = curSeed + nodeIdx;
    uint2 t01   = nv_wind_lcg_pair(seed2);
    uint  t0x   = t01.x ^ (t01.x >> 12);
    uint  t1x   = (t01.y & 0xFFFFFFu) ^ (t01.y >> 12);

    float uOff  = ((float)(t0x & 0xFFFFFFu) + rng0f) * 5.96046448e-08f;
    float vOff  = ((float)t1x + rng1f) * 5.96046448e-08f;

    uint2 f01   = nv_wind_lcg_pair(t0x);
    uint  f0x   = f01.x ^ (f01.x >> 12);
    uint  f1x   = (f01.y & 0xFFFFFFu) ^ (f01.y >> 12);
    curSeed     = f0x;

    float rx = (float)(f0x & 0xFFFFFFu) * 1.1920929e-07f - 1.0f;
    float ry = (float)f1x * 1.1920929e-07f - 1.0f;
    float invR = rsqrt(rx * rx + ry * ry);
    float2 gustDir = float2(nv_fol_safe_mul(rx, invR), nv_fol_safe_mul(ry, invR));

    float2 uv0 = gustDir * (freq0 * timeTurns) + float2(uOff, vOff);
    float2 uv1 = gustDir * (freq1 * timeTurns) + float2(uOff, vOff);

    SamplerState samp67 = SamplerDescriptorHeap[67];
    float2 g0 = gustTex.SampleLevel(samp67, uv0, 0.0f).xy;
    float2 g1 = gustTex.SampleLevel(samp67, uv1, 0.0f).xy;

    float windNum = windLen - windMin;
    float invSpan = 1.0f / (windMax - windMin);
    float windT   = saturate((windNum == 0.0f || invSpan == 0.0f) ? 0.0f : (windNum * invSpan));

    float windW;
    if (useCurveTex)
    {
        SamplerState samp65 = SamplerDescriptorHeap[65];
        float curveR = curveTex.SampleLevel(samp65, windT, 0.0f).x;
        windW = (gustWeightScale * lodWeight) * curveR;
    }
    else
    {
        windW = gustWeightScale * windT;
    }

    // Transform bend axes through accumulated parent rotation frame M
    outTAxis0 = bendAxis0.x * col0 + bendAxis0.y * col1 + bendAxis0.z * col2;
    outTAxis1 = bendAxis1.x * col0 + bendAxis1.y * col1 + bendAxis1.z * col2;
    outTCross = cross(outTAxis0, outTAxis1);

    float  gustAmp   = lerp(gustAmpMin, gustAmpMax, windW);
    float2 gust2D    = lerp(g0 * 2.0f - 1.0f, g1 * 2.0f - 1.0f, windW) * gustAmp;
    float  steadyAmp = windW * steadyLeanScale;
    float  force0    = dot(outTAxis0, windDir) * steadyAmp + gust2D.x;
    float  force1    = dot(outTAxis1, windDir) * steadyAmp + gust2D.y;

    float h2 = hParam * hParam;
    float c0 = NV_WIND_BEND_C0[curveIdx];
    float c1 = NV_WIND_BEND_C1[curveIdx];
    float c2 = NV_WIND_BEND_C2[curveIdx];
    float c3 = NV_WIND_BEND_C3[curveIdx];

    float slopeScale = ((c3 * h2 + c2) * hParam) * (1.0f / bendScale);
    float dispScale  = (c1 * (h2 * h2)) + (c0 * h2);

    outSlope0 = slopeScale * force0;
    outSlope1 = slopeScale * force1;
    float disp0 = dispScale * force0;
    float disp1 = dispScale * force1;

    float s0Sq1 = outSlope0 * outSlope0 + 1.0f;
    float s1Sq1 = outSlope1 * outSlope1 + 1.0f;
    float k0 = (abs(outSlope0) > 0.00100000005f)
        ? nv_fol_safe_mul(nv_fol_safe_mul(disp0, 1.0f / outSlope0), sqrt(s0Sq1) - 1.0f)
        : 0.0f;
    float k1 = (abs(outSlope1) > 0.00100000005f)
        ? nv_fol_safe_mul(nv_fol_safe_mul(disp1, 1.0f / outSlope1), sqrt(s1Sq1) - 1.0f)
        : 0.0f;

    float3 delta0 = (k0 * outTCross - disp0 * outTAxis0) * rsqrt(s0Sq1);
    float3 delta1 = (k1 * outTCross - disp1 * outTAxis1) * rsqrt(s1Sq1);
    return -(delta0 + delta1);
}

// Evaluates hierarchical branch chain + trunk fallback ONLY (no leaf flutter).
// Merged single [loop] for ancestor + self minimizes code size and VGPR pressure.
inline float3 nv_tree_eval_branch_displacement(
    ByteAddressBuffer branchBuf,
    Texture1D<float4> curveTex,
    Texture2D<float4> gustTex,
    float3 localPos,
    uint   branchIdx,
    uint   trunkIdx,
    float  rng0f,
    float  rng1f,
    float  rng2f,
    float3 localWind08,
    float3 localWind10,
    float  shelterScale,
    float  lodW,
    float  mainTime,
    float  trunkTime)
{
    float3 dispAcc = float3(0.0f, 0.0f, 0.0f);

    // Exact skip when lodW == 0: lerp(trunkDisp, dispAcc, 0.0f) discards branch chain completely.
    if (lodW > 0.0f)
    {
        float windLen08Sq = dot(localWind08, localWind08);
        float windLen08   = sqrt(windLen08Sq);
        float invW08      = rsqrt(windLen08Sq);
        float3 windDir08  = (windLen08 > 9.99999975e-05f)
            ? float3(
                nv_fol_safe_mul(localWind08.x, invW08),
                nv_fol_safe_mul(localWind08.y, invW08),
                nv_fol_safe_mul(localWind08.z, invW08))
            : float3(0.0f, 0.0f, 0.0f);

        uint   selfBase       = branchIdx * 80u;
        uint   selfW0         = branchBuf.Load(selfBase + 0u);
        uint   parentChainLen = selfW0 & 0xFFu;
        float  hAttachSelf    = f16tof32(branchBuf.Load(selfBase + 12u) & 0xFFFFu);
        float3 selfPivot      = branchBuf.Load<float3>(selfBase + 56u);
        float3 selfHNorm      = branchBuf.Load<float3>(selfBase + 68u);
        float  hSelf          = saturate(dot(localPos - selfPivot, selfHNorm));

        float  mainTurns = mainTime * NV_FOL_INV_2PI;
        float3 col0 = float3(1.0f, 0.0f, 0.0f);
        float3 col1 = float3(0.0f, 1.0f, 0.0f);
        float3 col2 = float3(0.0f, 0.0f, 1.0f);
        uint   curSeed = asuint(rng2f);

        uint2 chain01 = (parentChainLen != 0u) ? branchBuf.Load2(selfBase + 4u) : uint2(0u, 0u);
        uint  packed  = chain01.x;

        [loop]
        for (uint i = 0u; i <= parentChainLen; ++i)
        {
            uint  nodeIdx = branchIdx;
            float hParam  = hSelf;
            if (i < parentChainLen)
            {
                nodeIdx = packed & 0xFFu;
                uint nextI = i + 1u;
                hParam = hAttachSelf;
                if (nextI < parentChainLen)
                {
                    packed = (nextI == 4u) ? chain01.y : (packed >> 8);
                    uint nextChild = packed & 0xFFu;
                    hParam = f16tof32(branchBuf.Load(nextChild * 80u + 12u) & 0xFFFFu);
                }
            }

            float  slope0, slope1;
            float3 tAxis0, tAxis1, tCross;
            float3 nodeDisp = nv_tree_eval_node_bend(
                branchBuf, curveTex, gustTex,
                nodeIdx, hParam, col0, col1, col2,
                windDir08, windLen08, lodW, true,
                mainTurns, rng0f, rng1f, curSeed,
                slope0, slope1, tAxis0, tAxis1, tCross);

            float wS = (i == 0u) ? shelterScale : 1.0f;
            dispAcc += wS * nodeDisp;

            if (i < parentChainLen)
            {
                col0 = nv_tree_safe_normalize(tAxis0 - slope0 * tCross);
                col1 = nv_tree_safe_normalize(tAxis1 - slope1 * tCross);
                col2 = nv_tree_safe_normalize(tCross + slope0 * tAxis0 + slope1 * tAxis1);
            }
        }
    }

    // Trunk fallback blend when wind LOD < 1.0 (no Texture1D.r curve sample, initial rng2f seed)
    if (lodW < 1.0f)
    {
        float windLen10Sq = dot(localWind10, localWind10);
        float windLen10   = sqrt(windLen10Sq);
        float invW10      = rsqrt(windLen10Sq);
        float3 windDir10  = (windLen10 > 9.99999975e-05f)
            ? float3(
                nv_fol_safe_mul(localWind10.x, invW10),
                nv_fol_safe_mul(localWind10.y, invW10),
                nv_fol_safe_mul(localWind10.z, invW10))
            : float3(0.0f, 0.0f, 0.0f);

        uint   trunkBase  = trunkIdx * 80u;
        float3 trunkPivot = branchBuf.Load<float3>(trunkBase + 56u);
        float3 trunkHNorm = branchBuf.Load<float3>(trunkBase + 68u);
        float  hTrunk     = saturate(dot(localPos - trunkPivot, trunkHNorm));

        uint   trunkSeed = asuint(rng2f);
        float  slope0, slope1;
        float3 tAxis0, tAxis1, tCross;
        float3 trunkDisp = nv_tree_eval_node_bend(
            branchBuf, curveTex, gustTex,
            trunkIdx, hTrunk,
            float3(1.0f, 0.0f, 0.0f), float3(0.0f, 1.0f, 0.0f), float3(0.0f, 0.0f, 1.0f),
            windDir10, windLen10, 1.0f, false,
            trunkTime * NV_FOL_INV_2PI, rng0f, rng1f, trunkSeed,
            slope0, slope1, tAxis0, tAxis1, tCross);

        dispAcc = (lodW > 0.0f) ? lerp(trunkDisp, dispAcc, lodW) : trunkDisp;
    }

    return dispAcc;
}

// ----------------------------------------------------------------------------
// 5. Per-Vertex TBN Leaf Flutter (called ONLY when vColB != 0.0f)
// ----------------------------------------------------------------------------
inline float3 nv_tree_eval_leaf_flutter(
    Texture1D<float4> curveTex,
    Texture2D<float4> gustTex,
    float  rng0f,
    float  rng1f,
    float  vColG,
    float  vColB,
    float3 localN,
    float3 localT,
    float  bitanSign,
    float  worldWindMag,
    float  lodW,
    float  timeTurns,
    float4 leafWindParams,
    float4 leafTBAmps,
    float3 leafNParams)
{
    uint r0u = asuint(rng0f * 5.96046448e-08f);
    uint r1u = asuint(rng1f * 5.96046448e-08f);
    uint vgu = asuint(vColG);

    uint a0 = (r0u & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint a1 = (r1u & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint a2 = (vgu & 0xFFFFFFu) * 12616645u + 1013904223u;

    uint b0 = (a1 & 0xFFFFFFu) * (a2 & 0xFFFFFFu) + a0;
    uint b1 = (b0 & 0xFFFFFFu) * (a2 & 0xFFFFFFu) + a1;
    uint b2 = (b0 & 0xFFFFFFu) * (b1 & 0xFFFFFFu) + a2;
    b0 ^= (b0 >> 12);
    b1 ^= (b1 >> 12);
    b2 ^= (b2 >> 12);

    uint c0 = (b1 & 0xFFFFFFu) * (b2 & 0xFFFFFFu) + b0;
    uint c1 = (c0 & 0xFFFFFFu) * (b2 & 0xFFFFFFu) + b1;
    uint c2 = (c0 & 0xFFFFFFu) * (c1 & 0xFFFFFFu) + b2;

    float uOff = (float)(c0 & 0xFFFFFFu) * 5.96046448e-08f;
    float vOff = (float)(c1 & 0xFFFFFFu) * 5.96046448e-08f;

    uint d0 = (c0 & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint d1 = (c1 & 0xFFFFFFu) * 12616645u + 1013904223u;
    uint d2 = (c2 & 0xFFFFFFu) * 12616645u + 1013904223u;

    uint e0 = (d1 & 0xFFFFFFu) * (d2 & 0xFFFFFFu) + d0;
    uint e1 = (e0 & 0xFFFFFFu) * (d2 & 0xFFFFFFu) + d1;
    uint e2 = (e0 & 0xFFFFFFu) * (e1 & 0xFFFFFFu) + d2;
    e0 ^= (e0 >> 12);
    e1 ^= (e1 >> 12);
    e2 ^= (e2 >> 12);

    uint f0 = (e1 & 0xFFFFFFu) * (e2 & 0xFFFFFFu) + e0;
    uint f1 = (f0 & 0xFFFFFFu) * (e2 & 0xFFFFFFu) + e1;

    float dx = (float)(f0 & 0xFFFFFFu) * 1.1920929e-07f - 1.0f;
    float dy = (float)(f1 & 0xFFFFFFu) * 1.1920929e-07f - 1.0f;
    float invD = rsqrt(dx * dx + dy * dy);
    float2 leafDir = float2(nv_fol_safe_mul(dx, invD), nv_fol_safe_mul(dy, invD));

    float leafPhase = timeTurns + leafNParams.z * vColB;
    float fLo = leafWindParams.z * 0.00999999978f * leafPhase;
    float fHi = leafWindParams.w * 0.00999999978f * leafPhase;
    float2 uv0 = leafDir * fLo + float2(uOff, vOff);
    float2 uv1 = leafDir * fHi + float2(uOff, vOff);

    SamplerState samp67 = SamplerDescriptorHeap[67];
    float3 s0 = gustTex.SampleLevel(samp67, uv0, 0.0f).xyz;

    float leafW = 0.0f;
    if (lodW > 0.0f)
    {
        SamplerState samp65 = SamplerDescriptorHeap[65];
        float wNum = worldWindMag - leafWindParams.x;
        float wInv = 1.0f / (leafWindParams.y - leafWindParams.x);
        float leafT = saturate((wNum == 0.0f) ? 0.0f : (wNum * wInv));
        leafW = saturate(curveTex.SampleLevel(samp65, leafT, 0.0f).y * lodW);
    }

    float3 s1 = (leafW > 0.0f) ? gustTex.SampleLevel(samp67, uv1, 0.0f).xyz : s0;

    float3 flut = lerp(s0 * 2.0f - 1.0f, s1 * 2.0f - 1.0f, leafW) * (0.00999999978f * vColB);
    float  tAmp = flut.x * lerp(leafTBAmps.x, leafTBAmps.y, leafW);
    float  bAmp = flut.y * lerp(leafTBAmps.z, leafTBAmps.w, leafW);
    float  nAmp = flut.z * lerp(leafNParams.x, leafNParams.y, leafW);

    float3 localB = cross(localT, localN) * bitanSign;
    return bAmp * localB + tAmp * localT + nAmp * localN;
}

// ----------------------------------------------------------------------------
// 6. Single-Frame Multi-Instance Wind Evaluator (packShift != 0 fallback)
// ----------------------------------------------------------------------------
inline void nv_tree_eval_single_frame_wind(
    bool   isPrevFrame,
    float3 instCamRel,
    float3 row0, float3 row1, float3 row2,
    float3 camOriginFrac,
    float3 camRefPos,
    float  lodStart,
    float  lodInvRange,
    uint   trunkIdx,
    uint   table0Bytes,
    uint   table1Bytes,
    uint   table2Bytes,
#if NV_TREE_HAS_DYNAMIC_WIND
    SamplerState terrainSampler,
#endif
    out float  outShelter,
    out float  outLodW,
    out float3 outLocalWind08,
    out float3 outLocalWind10,
    out float  outWorldWind08Mag)
{
    Texture1D<float4> curveTex = nv_fol_tex1d_byteoff(table1Bytes, NV_TREE_T1_CURVE_TEX);
    outShelter = nv_tree_eval_shelter_scale(instCamRel.xy, camOriginFrac.xy, table0Bytes);
    outLodW    = nv_tree_eval_lod_weight(instCamRel, camRefPos, lodStart, lodInvRange, curveTex);

    outLocalWind10 = float3(0.0f, 0.0f, 0.0f);
    RageCBV matCbv = nv_fol_cbv_byteoff(table2Bytes, 0u);

#if NV_TREE_HAS_DYNAMIC_WIND
    ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
    float fluidAlphaScale = matCbv.Load<float>(72u);
    float trunkLen = f16tof32(branchBuf.Load(trunkIdx * 80u) >> 16);

    uint maxPass = (outLodW < 1.0f) ? 2u : 1u;
    outLocalWind08    = float3(0.0f, 0.0f, 0.0f);
    outWorldWind08Mag = 0.0f;

    [loop]
    for (uint p = 0u; p < maxPass; ++p)
    {
        float  hScale   = (p == 0u) ? 0.800000012f : 1.0f;
        // Exact Oracle parity: prev trunk fallback (p==1) queries curr wind tables (isPrevData=false)
        bool   prevData = (p == 0u) ? isPrevFrame : false;
        float3 sampleP  = (instCamRel + (hScale * trunkLen) * row2) - camOriginFrac;
        float3 worldW   = nv_fol_eval_dynamic_wind_field(
            sampleP, table0Bytes, fluidAlphaScale, prevData, terrainSampler, true);
        float3 localW   = nv_tree_project_local_wind_rows(worldW, row0, row1, row2);
        if (p == 0u)
        {
            outWorldWind08Mag = sqrt(dot(worldW, worldW));
            outLocalWind08    = localW;
        }
        else
        {
            outLocalWind10 = localW;
        }
    }
#else
    (void)isPrevFrame;
    (void)trunkIdx;
    float3 staticWind = matCbv.Load<float3>(48u);
    outWorldWind08Mag = sqrt(dot(staticWind, staticWind));
    outLocalWind08    = nv_tree_project_local_wind_rows(staticWind, row0, row1, row2);
    outLocalWind10    = outLocalWind08;
#endif
}

// ----------------------------------------------------------------------------
// 7. Leaf-Card Billboard Transform (Split Curr / Prev for Low VGPR)
// ----------------------------------------------------------------------------
#if NV_TREE_BILLBOARD_MODE != 0
inline float3 nv_tree_load_card_pivot(uint vIdx)
{
    uint desc   = rage_load_t3<uint>(72u);
    uint base   = (desc >> 7) & 0x1FFFFFCu;
    uint stride = (desc >> 3) & 60u;
    return rage_load_t3<float3>(base + stride * vIdx);
}

inline void nv_tree_load_billboard_cam_basis(
    RageCBV camCbv,
    out float3 camR,
    out float3 camU,
    out float3 camF)
{
#if NV_TREE_BILLBOARD_MODE == 1
    // Cylindrical camera-facing (41a8ec10e19f)
    float2 rXY = camCbv.Load<float2>(128u);
    float  uZ  = camCbv.Load<float>(152u);
    float2 fXY = camCbv.Load<float2>(160u);
    float  rInv = rsqrt(dot(rXY, rXY));
    float  uInv = rsqrt(uZ * uZ);
    float  fInv = rsqrt(dot(fXY, fXY));
    camR = float3(nv_fol_safe_mul(rXY.x, rInv), nv_fol_safe_mul(rXY.y, rInv), 0.0f);
    camU = float3(0.0f, 0.0f, nv_fol_safe_mul(uZ, uInv));
    camF = float3(nv_fol_safe_mul(fXY.x, fInv), nv_fol_safe_mul(fXY.y, fInv), 0.0f);
#else
    // Spherical camera-facing (a680ea5a7776 / 4c03ec808f09)
    camR = camCbv.Load<float3>(128u);
    camU = camCbv.Load<float3>(144u);
    camF = camCbv.Load<float3>(160u);
#endif
}

inline void nv_tree_eval_billboard_frame(
    bool   computeNT,
    float3 cardDelta,
    float3 pivotDisp,
    float3 localN,
    float3 localT,
    float3 currRow0, float3 currRow1, float3 currRow2,
    RageCBV camCbv,
    out float3 outLocalPos,
    out float3 outLocalN,
    out float3 outLocalT)
{
    float3 cardX = nv_tree_safe_normalize(float3(localN.y, -localN.x, 0.0f));
    float3 cardY = cross(localN, cardX);
    float3 dCard = float3(dot(cardDelta, cardX), dot(cardDelta, cardY), -dot(cardDelta, localN));

    float3 camR, camU, camF;
    nv_tree_load_billboard_cam_basis(camCbv, camR, camU, camF);

    float3 bbW = dCard.x * camR + dCard.y * camU + dCard.z * camF;

    float3 r0 = nv_tree_safe_normalize(currRow0);
    float3 r1 = nv_tree_safe_normalize(currRow1);
    float3 r2 = nv_tree_safe_normalize(currRow2);

    outLocalPos = pivotDisp + float3(dot(bbW, r0), dot(bbW, r1), dot(bbW, r2));

    outLocalN = localN;
    outLocalT = localT;
    if (computeNT)
    {
        float3 tUnit = nv_tree_safe_normalize(localT);
        float3 tCard = float3(dot(tUnit, cardX), dot(tUnit, cardY), -dot(tUnit, localN));
        float3 tW    = tCard.x * camR + tCard.y * camU + tCard.z * camF;
        float3 nW    = -camF;
        outLocalN = float3(dot(nW, r0), dot(nW, r1), dot(nW, r2));
        outLocalT = float3(dot(tW, r0), dot(tW, r1), dot(tW, r2));
    }
}
#endif // NV_TREE_BILLBOARD_MODE != 0

#endif // NV_FOLIAGE_TREE_WIND_HLSLI
