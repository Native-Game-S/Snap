// ============================================================================
// GTA VI Native PC — Clean-Room MS_VS_OctaSLOD* (4 ALL-HOT Imposter Variants)
// ============================================================================
// Parameterized single-source clean-room replacement for ALL 4 OctaSLOD MS keys:
//   - 2398d65169826b853492ab7c8a876bce : MS_VS_OctaSLOD_5fd19871_Wrapped
//       (NV_OCTA_HAS_WIND=0, NV_OCTA_HAS_FIRE=0)
//   - 91814e4f837d2f64e4c5d5fbb9840d7f : MS_VS_OctaSLODWind_5fd19871_Wrapped (#4 S05)
//       (NV_OCTA_HAS_WIND=1, NV_OCTA_HAS_FIRE=0)
//   - 062541d10b7ef6deea9b9739ec4ec12d : MS_VS_OctaSLODFire_5fd19871_Wrapped
//       (NV_OCTA_HAS_WIND=0, NV_OCTA_HAS_FIRE=1)
//   - d3cbf6e04c982ccedf5952b9baecb30f : MS_VS_OctaSLODWindFire_5fd19871_Wrapped
//       (NV_OCTA_HAS_WIND=1, NV_OCTA_HAS_FIRE=1)
//
// Key NV performance fixes (100% semantics-preserving):
//   1. Eliminates all 3 x 54-way waveReadLaneFirst self-loop waterfall switches
//      (345 DXIL instructions from RDNA2 s_set_gpr_idx emulation) -> 3-way basis select.
//   2. Eliminates 33-inst software IEEE-754 reciprocal Newton-Raphson loop + 60-inst
//      software unsigned integer division -> native HW fdiv / udiv.
//   3. Deduplicates all descriptor heap handle creations (incl. 10x bindless wind
//      profile handles -> 1 handle).
//   4. Preserves exact binary OSG1, PSV0, SFI0, InterpMode, Resource Bindings,
//      StaticSamplers, 32 m sector precision, and zero-bridge Route A SM 6.6 ABI.
// ============================================================================

#ifndef NV_OCTA_HAS_WIND
#define NV_OCTA_HAS_WIND 0
#endif

#ifndef NV_OCTA_HAS_FIRE
#define NV_OCTA_HAS_FIRE 0
#endif

#include "nv_foliage_wind.hlsli"

#if NV_OCTA_HAS_WIND
SamplerState g_windGustSampler : register(s0, space0);
#endif

struct NvOctaVertexOut
{
    float4 svPos : SV_Position;
    float4 tc1   : TEXCOORD1;
    float4 col1  : COLOR1;
    float4 tc2   : TEXCOORD2;
    float4 tc3   : TEXCOORD3;
    float4 tc4   : TEXCOORD4;
    float4 tc5   : TEXCOORD5;
    float3 tc6   : TEXCOORD6;
#if NV_OCTA_HAS_FIRE
    float  tc10  : TEXCOORD10;
#endif
    nointerpolation float4 tc7  : TEXCOORD7;
    nointerpolation uint3  tc8  : TEXCOORD8;
#if NV_OCTA_HAS_FIRE
    nointerpolation float  tc11 : TEXCOORD11;
#endif
    nointerpolation float4 tc9  : TEXCOORD9;
};

// ----------------------------------------------------------------------------
// OctaSLOD Meshlet Dispatch (table1+96 meshlet buf, table1+32 batch -> chunk)
// ----------------------------------------------------------------------------
struct NvOctaDispatch
{
    uint instIdx;
    uint chunkIdx;
    uint localVertIdx;
    uint localPrimIdx;
    uint primVertOffset;
    uint primTableBase;
    uint vertByteBase;
    uint primStart;
    uint groupVertCount;
    uint groupPrimCount;
    bool validCounts;
};

inline NvOctaDispatch nv_octa_decode_dispatch(
    uint gtid,
    uint groupIdX,
    uint table0Bytes,
    uint table1Bytes,
    uint drawFlags,
    ByteAddressBuffer meshletBuf,
    ByteAddressBuffer drawBatchBuf)
{
    NvOctaDispatch d;
    ByteAddressBuffer chunkMetaBuf = nv_fol_raw_srv_byteoff(table0Bytes, 2848u);

    uint2 hdr01       = meshletBuf.Load2(0u);
    uint  hdr0        = hdr01.x;
    uint  hdr1        = hdr01.y;
    uint  numMeshlets = hdr0 & 0x1FFFFu;

    uint batchIdx = drawBatchBuf.Load(20u);
    d.chunkIdx    = chunkMetaBuf.Load((batchIdx * 48u) | 8u) >> 16;

    uint packShift          = drawFlags >> 29;
    uint baseInstMeshletIdx = groupIdX;
    uint instMeshletIdx     = groupIdX;
    uint localSubIdxV       = 0u;
    uint localSubIdxP       = 0u;

    if (packShift != 0u)
    {
        uint packed0 = meshletBuf.Load(12u);
        uint v0      = (packed0 & 127u) + 1u;
        uint p0      = ((packed0 >> 7) & 127u) + 1u;
        baseInstMeshletIdx = groupIdX << packShift;
        localSubIdxV       = gtid / v0;
        localSubIdxP       = gtid / p0;
        instMeshletIdx     = baseInstMeshletIdx + localSubIdxV;
    }

    d.instIdx       = instMeshletIdx / numMeshlets;
    uint meshletIdx = instMeshletIdx - d.instIdx * numMeshlets;

    uint totalBatchedCount = 0u;
    if (packShift != 0u && ((drawFlags & 0x08000000u) != 0u))
    {
        ByteAddressBuffer batchBuf = nv_fol_raw_srv_byteoff(table0Bytes, 2752u);
        totalBatchedCount = batchBuf.Load((drawFlags << 2) & 0x1FFFFFFCu) >> 15;
    }

    uint2 ml01 = meshletBuf.Load2(12u + (meshletIdx << 4));
    uint  ml0  = ml01.x;
    uint  ml1  = ml01.y;

    d.primTableBase         = ((hdr0 << 4) & 0x1FFFF0u) | 12u;
    uint vertIndexTableBase = d.primTableBase + (hdr1 << 2);

    uint vertCount = (ml0 & 127u) + 1u;
    uint primCount = ((ml0 >> 7) & 127u) + 1u;
    uint vertStart = (ml1 & 0xFFFFu) | ((ml0 << 2) & 0x10000u);
    d.primStart    = (ml1 >> 16) | ((ml0 << 1) & 0x10000u);
    d.vertByteBase = vertIndexTableBase + (vertStart << 1);

    uint outVertCount, outPrimCount;
    if (packShift != 0u)
    {
        uint endBatch    = baseInstMeshletIdx + (1u << packShift);
        uint activeBatch = ((endBatch < totalBatchedCount) ? endBatch : totalBatchedCount) - baseInstMeshletIdx;
        outVertCount     = activeBatch * vertCount;
        outPrimCount     = activeBatch * primCount;
        d.localVertIdx   = gtid - localSubIdxV * vertCount;
        d.localPrimIdx   = gtid - localSubIdxP * primCount;
        d.primVertOffset = localSubIdxP * vertCount;
    }
    else
    {
        outVertCount     = vertCount;
        outPrimCount     = primCount;
        d.localVertIdx   = gtid;
        d.localPrimIdx   = gtid;
        d.primVertOffset = 0u;
    }

    d.groupVertCount = WaveReadLaneFirst(outVertCount);
    d.groupPrimCount = WaveReadLaneFirst(outPrimCount);
    bool invalid = (d.groupVertCount == 0u) || (d.groupPrimCount == 0u) ||
                   (d.groupVertCount > 128u) || (d.groupPrimCount > 128u);
    d.validCounts = (WaveReadLaneFirst(invalid ? 1u : 0u) == 0u);
    return d;
}

// ----------------------------------------------------------------------------
// Octahedral View Direction & 3-Corner Imposter Helpers
// ----------------------------------------------------------------------------
inline float3 nv_octa_hemi_grid_to_world(
    float2 gridUV,
    float3 col0,
    float3 col1,
    float3 col2)
{
    float ox = (gridUV.x - gridUV.y) * 0.142857149f;
    float oy = (gridUV.x + gridUV.y) * 0.142857149f - 1.0f;
    float oz = (1.0f - abs(ox) - abs(oy)) * 1.14285719f - 0.142857149f;
    float invL = rsqrt(ox * ox + oy * oy + oz * oz);
    float3 ld = float3(
        nv_fol_safe_mul(ox, invL),
        nv_fol_safe_mul(oy, invL),
        nv_fol_safe_mul(oz, invL));
    return ld.x * col0 + ld.y * col1 + ld.z * col2;
}

inline void nv_octa_project_view(
    float3 viewDirW,
    float3 upRef,
    float3 quadPos,
    float3 rayToQuad,
    float3 instWorldPlusCamFrac,
    float  quadDist,
    float  effRadius,
    float  invW,
    float  invH,
    out float4 outUvFrontBack,
    out float  outDepth)
{
    float3 rawR = cross(upRef, viewDirW);
    float  invR = rsqrt(dot(rawR, rawR));
    float3 fRight = float3(
        nv_fol_safe_mul(rawR.x, invR),
        nv_fol_safe_mul(rawR.y, invR),
        nv_fol_safe_mul(rawR.z, invR));
    float3 fUp = cross(fRight, viewDirW);

    float denom = dot(rayToQuad, viewDirW);
    float num   = dot(quadPos, viewDirW);
    float invD  = 1.0f / denom;

    float tFront = nv_fol_safe_mul(num, invD);
    float tBack  = tFront - effRadius;

    float dNum = nv_fol_safe_mul(quadDist - tFront, denom);
    outDepth   = nv_fol_safe_mul(dNum, 1.0f / (effRadius + effRadius));

    float3 hitF = tFront * rayToQuad - instWorldPlusCamFrac;
    float3 hitB = tBack * rayToQuad - instWorldPlusCamFrac;

    outUvFrontBack = float4(
        dot(hitF, fRight) * invW + 0.5f,
        dot(hitF, fUp) * invH + 0.5f,
        dot(hitB, fRight) * invW + 0.5f,
        dot(hitB, fUp) * invH + 0.5f);
}

inline float3 nv_octa_safe_normalize(float3 v)
{
    float invL = rsqrt(dot(v, v));
    return float3(
        nv_fol_safe_mul(v.x, invL),
        nv_fol_safe_mul(v.y, invL),
        nv_fol_safe_mul(v.z, invL));
}

inline float3 nv_octa_neg_cam_minus_rel(
    float3 camOriginFrac,
    float3 camSecOrigin,
    float2 secXY,
    float3 instCamRel,
    float  negCamMinusWorldZ)
{
    float tX = trunc(-camOriginFrac.x * 0.03125f);
    float tY = trunc(-camOriginFrac.y * 0.03125f);
    float rX = ((-instCamRel.x - camOriginFrac.x) - camSecOrigin.x) - 32.0f * tX;
    float rY = ((-instCamRel.y - camOriginFrac.y) - camSecOrigin.y) - 32.0f * tY;
    return float3(
        (tX - secXY.x) * 32.0f + rX,
        (tY - secXY.y) * 32.0f + rY,
        negCamMinusWorldZ);
}

#if NV_OCTA_HAS_FIRE
inline float nv_octa_eval_fire_volume(
    float3 fireTestPos,
    float3 camFwdRaw,
    float4 vp0, float4 vp1, float4 vp2, float4 vp3,
    uint table0Bytes)
{
    ByteAddressBuffer fireGridCbv  = nv_fol_raw_srv_byteoff(table0Bytes, 1952u);
    ByteAddressBuffer fireParamBuf = nv_fol_raw_srv_byteoff(table0Bytes, 352u);
    Texture3D<float4> fireGridTex  = nv_fol_tex3d_byteoff(table0Bytes, 3776u);
    ByteAddressBuffer fireIndexBuf = nv_fol_raw_srv_byteoff(table0Bytes, 2944u);
    ByteAddressBuffer fireVolBuf   = nv_fol_raw_srv_byteoff(table0Bytes, 672u);

    float4 gridScale  = fireGridCbv.Load<float4>(40u);
    float3 depthClamp = fireGridCbv.Load<float3>(56u);
    float  logScale   = fireGridCbv.Load<float>(72u);
    uint   fireIdx    = fireGridCbv.Load(128u);

    float fireBiasHalf = fireParamBuf.Load<float>(fireIdx * 72u + 20u) * 0.5f;

    float clipX = fireTestPos.x * vp0.x + fireTestPos.y * vp1.x + fireTestPos.z * vp2.x + vp3.x;
    float clipY = fireTestPos.x * vp0.y + fireTestPos.y * vp1.y + fireTestPos.z * vp2.y + vp3.y;
    float clipW = fireTestPos.x * vp0.w + fireTestPos.y * vp1.w + fireTestPos.z * vp2.w + vp3.w;
    float invW  = 1.0f / clipW;
    float ndcX  = nv_fol_safe_mul(clipX, invW);
    float ndcY  = nv_fol_safe_mul(clipY, invW);

    float u = saturate(ndcX * 0.5f + 0.5f);
    float v = saturate(ndcY * -0.5f + 0.5f);
    int gx  = (int)((u * gridScale.x) * gridScale.z);
    int gy  = (int)((v * gridScale.y) * gridScale.w);

    float viewDepth = dot(-fireTestPos, camFwdRaw);
    float logD      = log2(max(depthClamp.x, viewDepth)) * logScale - depthClamp.y;
    int   gz        = (int)clamp(logD, 0.0f, depthClamp.z);

    uint cellKey = ((uint)gx & 1023u) | (((uint)gy & 1023u) << 10) | (((uint)gz & 1023u) << 20);
    uint firstKey = WaveReadLaneFirst(cellKey);
    bool uniformCell = WaveActiveAllTrue(cellKey == firstKey);

    float maxFire = 0.0f;
    if (uniformCell)
    {
        uint packed = WaveReadLaneFirst(asuint(fireGridTex.Load(int4(firstKey & 1023u, (firstKey >> 10) & 1023u, (firstKey >> 20) & 1023u, 0)).x));
        uint startIdx = packed & 0xFFFFFu;
        uint count    = packed >> 20;
        for (uint i = 0u; i < count; ++i)
        {
            uint volIdx = fireIndexBuf.Load((startIdx + i) << 2);
            uint base   = volIdx * 48u;
            uint4 d03   = fireVolBuf.Load4(base + 0u);
            uint3 d46   = fireVolBuf.Load3(base + 16u);

            float3 c = float3(f16tof32(d03.x & 0xFFFFu), f16tof32(d03.x >> 16), f16tof32(d03.y & 0xFFFFu));
            float3 d = fireTestPos - c;
            float3 s = float3(
                (d.x < 0.0f) ? f16tof32(d03.w >> 16) : f16tof32(d03.w & 0xFFFFu),
                (d.y < 0.0f) ? f16tof32(d46.x >> 16) : f16tof32(d46.x & 0xFFFFu),
                (d.z < 0.0f) ? f16tof32(d46.y >> 16) : f16tof32(d46.y & 0xFFFFu));
            float invRadScale = f16tof32(d03.z & 0xFFFFu) * 100.0f;
            float radBias     = f16tof32(d46.z & 0xFFFFu);

            float val = invRadScale * ((length(d * s) + fireBiasHalf) - radBias);
            maxFire = max(maxFire, val);
            if (maxFire >= 1.0f) break;
        }
    }
    else
    {
        uint packed = asuint(fireGridTex.Load(int4((uint)gx & 1023u, (uint)gy & 1023u, (uint)gz & 1023u, 0)).x);
        uint startIdx = packed & 0xFFFFFu;
        uint count    = packed >> 20;
        for (uint i = 0u; i < count; ++i)
        {
            uint volIdx = fireIndexBuf.Load((startIdx + i) << 2);
            uint base   = volIdx * 48u;
            uint4 d03   = fireVolBuf.Load4(base + 0u);
            uint3 d46   = fireVolBuf.Load3(base + 16u);

            float3 c = float3(f16tof32(d03.x & 0xFFFFu), f16tof32(d03.x >> 16), f16tof32(d03.y & 0xFFFFu));
            float3 d = fireTestPos - c;
            float3 s = float3(
                (d.x < 0.0f) ? f16tof32(d03.w >> 16) : f16tof32(d03.w & 0xFFFFu),
                (d.y < 0.0f) ? f16tof32(d46.x >> 16) : f16tof32(d46.x & 0xFFFFu),
                (d.z < 0.0f) ? f16tof32(d46.y >> 16) : f16tof32(d46.y & 0xFFFFu));
            float invRadScale = f16tof32(d03.z & 0xFFFFu) * 100.0f;
            float radBias     = f16tof32(d46.z & 0xFFFFu);

            float val = invRadScale * ((length(d * s) + fireBiasHalf) - radBias);
            maxFire = max(maxFire, val);
            if (maxFire >= 1.0f) break;
        }
    }
    return saturate(maxFire);
}
#endif // NV_OCTA_HAS_FIRE

[outputtopology("triangle")]
[numthreads(128, 1, 1)]
void MS_VS_OctaSLOD(
    uint gtid : SV_GroupIndex,
    uint3 groupId : SV_GroupID,
    out vertices NvOctaVertexOut outVerts[128],
    out indices uint3 outTris[128])
{
    uint table0Bytes = g_rage_table_base_bytes.x;
    uint table1Bytes = g_rage_table_base_bytes.y;
    uint drawFlags   = g_rage_inline_4.z;

    ByteAddressBuffer meshletBuf   = nv_fol_raw_srv_byteoff(table1Bytes, 96u);
    ByteAddressBuffer drawBatchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 32u);

    NvOctaDispatch disp = nv_octa_decode_dispatch(
        gtid, groupId.x, table0Bytes, table1Bytes, drawFlags, meshletBuf, drawBatchBuf);

    uint emitV = disp.validCounts ? disp.groupVertCount : 0u;
    uint emitP = disp.validCounts ? disp.groupPrimCount : 0u;
    SetMeshOutputCounts(emitV, emitP);

    if (!disp.validCounts)
        return;

    if (gtid < disp.groupPrimCount)
    {
        outTris[gtid] = nv_fol_load_triangle_indices(
            meshletBuf, disp.primTableBase, disp.primStart,
            disp.localPrimIdx, disp.primVertOffset, disp.groupVertCount);
    }

    if (gtid >= disp.groupVertCount)
        return;

    // 1. Load quad corner & visibility slot
    uint vIdx    = nv_fol_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);
    uint posDesc = rage_load_t3<uint>(0u);
    uint posStride = (posDesc >> 3) & 60u;
    uint posBase   = (posDesc >> 7) & 0x1FFFFFCu;
    float2 quadCorner = rage_load_t3<float2>(posBase + posStride * vIdx + 4u);

    ByteAddressBuffer visBuf = nv_fol_raw_srv_byteoff(table1Bytes, 160u);
    uint visBytes;
    visBuf.GetDimensions(visBytes);
    uint visLen = visBytes >> 2;

    uint baseElem = disp.instIdx << 4;
    uint vElem    = baseElem + (vIdx >> 2);
    bool isVisible = (vElem < visLen) && (visBuf.Load(vElem << 2) != 13500415u);

    uint rawVis      = visBuf.Load((isVisible ? vElem : baseElem) << 2);
    uint instDataIdx = rawVis & 0xFFFFu;
    float instFade   = (float)((rawVis >> 16) & 255u) * 0.00392156886f;

    // 2. Unpack per-quad packed instance record
    ByteAddressBuffer chunkBuf    = nv_fol_raw_srv_byteoff(table0Bytes, 928u);
    ByteAddressBuffer instDataBuf = nv_fol_raw_srv_byteoff(table1Bytes, 64u);
    ByteAddressBuffer speciesBuf  = nv_fol_raw_srv_byteoff(table0Bytes, 0u);
    ByteAddressBuffer yawDirBuf   = nv_fol_raw_srv_byteoff(table0Bytes, 256u);
    RageCBV camCbv      = nv_fol_cbv_byteoff(table1Bytes, 224u);

    uint chunkOff = disp.chunkIdx << 6;
    float3 chunkMin    = chunkBuf.Load<float3>(chunkOff + 0u);
    float3 chunkScale  = chunkBuf.Load<float3>(chunkOff + 12u);
    float2 scaleMinMax = chunkBuf.Load<float2>(chunkOff + 28u);

    uint4 instRec = instDataBuf.Load4(instDataIdx << 4);
    uint w0 = instRec.x;
    uint w1 = instRec.y;
    uint w2 = instRec.z;
    uint w3 = instRec.w;

    float3 basePos = float3(
        (float)(w0 & 0xFFFFu) * 1.52590219e-05f * chunkScale.x + chunkMin.x,
        (float)(w0 >> 16) * 1.52590219e-05f * chunkScale.y + chunkMin.y,
        (float)(w1 & 0xFFFFu) * 1.52590219e-05f * chunkScale.z + chunkMin.z);

    float4 col1 = float4(
        (float)(w2 & 255u) * 0.00392156886f,
        (float)((w2 >> 8) & 255u) * 0.00392156886f,
        (float)((w2 >> 16) & 255u) * 0.00392156886f,
        instFade);

    NvOctaVertexOut o = (NvOctaVertexOut)0;
    o.col1 = col1;

    if (!isVisible)
    {
        outVerts[gtid] = o;
        return;
    }

    float scaleRange = scaleMinMax.y - scaleMinMax.x;
    float scaleZ     = ((float)(w3 & 255u) * 0.00392156886f) * scaleRange + scaleMinMax.x;
    float scaleXY    = ((float)(w2 >> 24) * 0.00392156886f) * scaleRange + scaleMinMax.x;
    uint  yawIdx     = ((w3 >> 8) & 255u) % 72u;
    uint  speciesIdx = w3 >> 16;

    // Reconstruct initial local-to-world basis (rows = fwd0, right0, up0)
    float2 octUp  = float2((float)((w1 >> 16) & 255u), (float)(w1 >> 24)) * 0.00784313772f - 1.0f;
    float3 up0    = nv_fol_oct_decode(octUp);
    float3 dirVec = yawDirBuf.Load<float3>(yawIdx * 48u);
    float3 right0 = nv_octa_safe_normalize(cross(up0, dirVec));
    float3 fwd0   = cross(right0, up0);

    // Local X, Y, Z axes in world space (columns of [fwd0; right0; up0])
    float3 col0 = float3(fwd0.x, right0.x, up0.x);
    float3 col1Axis = float3(fwd0.y, right0.y, up0.y);
    float3 col2 = float3(fwd0.z, right0.z, up0.z);

    uint speciesOff = speciesIdx << 6;
    float3 speciesPivot = speciesBuf.Load<float3>(speciesOff + 0u);
    float  speciesRadius = speciesBuf.Load<float>(speciesOff + 12u);
    uint   speciesFlags  = speciesBuf.Load(speciesOff + 24u);
    float2 speciesAspect = speciesBuf.Load<float2>(speciesOff + 28u);
    float  speciesParallax = speciesBuf.Load<float>(speciesOff + 56u);

    float3 camOriginFrac = camCbv.Load<float3>(192u);
    float4 camSec4       = camCbv.Load<float4>(208u);
    float3 camSecOrigin  = camSec4.xyz;
    uint   packedSec     = asuint(camSec4.w);
    float2 secXY         = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));

    float3 worldPos0 = basePos + float3(
        dot(speciesPivot, fwd0) * scaleXY,
        dot(speciesPivot, right0) * scaleXY,
        dot(speciesPivot, up0) * scaleZ);
    float3 camRel0 = nv_fol_sector_cam_rel(worldPos0, camSecOrigin, secXY);

    RageCBV octaCbv = nv_fol_cbv_byteoff(table0Bytes, 6080u);

#if NV_OCTA_HAS_WIND || NV_OCTA_HAS_FIRE
    uint2 drawSeed = drawBatchBuf.Load2(40u);
    uint  instSeed = ((drawSeed.x & 1u) != 0u) ? drawSeed.y : nv_wind_hash_pos_seed(basePos);
#endif

#if NV_OCTA_HAS_WIND
    // 3. Wind-tilted local basis (shared species wind kernel)
    ByteAddressBuffer speciesWindTbl = nv_fol_raw_srv_byteoff(table0Bytes, 480u);
    ByteAddressBuffer windCbv        = nv_fol_raw_srv_byteoff(table0Bytes, 896u);
    ByteAddressBuffer timeCbv        = nv_fol_raw_srv_byteoff(table0Bytes, 1760u);
    Texture2D<float4> gustTex        = nv_fol_tex2d_byteoff(table0Bytes, 3840u);

    uint windProfPacked = speciesWindTbl.Load((speciesIdx * 5u + 3u) << 2);
    uint profBufSlot    = windProfPacked & 0xFFFFFu;
    uint profEntryIdx   = (windProfPacked >> 20) - 1u;

    NvWindSpeciesProfile windProf = nv_wind_load_species_profile(profBufSlot, profEntryIdx);

    float4 globalWind4   = windCbv.Load<float4>(160u);
    float2 windStrMinMax = windCbv.Load<float2>(176u);
    float  instWorldZ    = camRel0.z - camOriginFrac.z;
    float  windStr       = lerp(windStrMinMax.x, windStrMinMax.y, saturate(instWorldZ * globalWind4.w));
    float3 windW         = globalWind4.xyz * windStr;

    float lenSq0 = dot(col0, col0);
    float lenSq1 = dot(col1Axis, col1Axis);
    float lenSq2 = dot(col2, col2);
    float3 localWind = float3(
        (lenSq0 > 0.0f) ? nv_fol_safe_mul(dot(windW, col0), rsqrt(lenSq0)) : 0.0f,
        (lenSq1 > 0.0f) ? nv_fol_safe_mul(dot(windW, col1Axis), rsqrt(lenSq1)) : 0.0f,
        (lenSq2 > 0.0f) ? nv_fol_safe_mul(dot(windW, col2), rsqrt(lenSq2)) : 0.0f);

    float  gTime = timeCbv.Load<float>(1544u);
    float3 bendLocal = nv_wind_eval_beam_bend(
        windProf, instSeed, profEntryIdx, localWind,
        float3(0.0f, 0.0f, speciesRadius + speciesRadius),
        gTime, gustTex, g_windGustSampler);

    float  windFadeAmp  = octaCbv.Load<float>(12u);
    float2 windFadeDist = octaCbv.Load<float2>(56u);
    float  camDist0     = length(camRel0);
    float  windFade     = windFadeAmp * (1.0f - saturate((camDist0 - windFadeDist.x) * windFadeDist.y));

    float3 localTop = float3(
        bendLocal.x * windFade,
        bendLocal.y * windFade,
        bendLocal.z * windFade + (speciesRadius + speciesRadius));

    float3 newUp    = nv_octa_safe_normalize(localTop.x * col0 + localTop.y * col1Axis + localTop.z * col2);
    float3 newRight = nv_octa_safe_normalize(cross(newUp, col0));
    float3 newFwd   = cross(newRight, newUp);

    col0     = newFwd;
    col1Axis = newRight;
    col2     = newUp;

    float3 worldPos = basePos + float3(
        (speciesPivot.x * col0.x + speciesPivot.y * col1Axis.x + speciesPivot.z * col2.x) * scaleXY,
        (speciesPivot.x * col0.y + speciesPivot.y * col1Axis.y + speciesPivot.z * col2.y) * scaleXY,
        (speciesPivot.x * col0.z + speciesPivot.y * col1Axis.z + speciesPivot.z * col2.z) * scaleZ);
    float3 instCamRel = nv_fol_sector_cam_rel(worldPos, camSecOrigin, secXY);
#else
    float3 worldPos   = worldPos0;
    float3 instCamRel = camRel0;
#endif

    // Yaw of local X axis in world XY plane (matches Oracle atan2(col0.y, col0.x))
    float yawAngle = atan2(col0.y, col0.x);

    // 4. Hemispherical 8x8 Octahedral View Lookup + 3-View Barycentric Blend
    float3 negCamMinusWorld = -camOriginFrac - worldPos;
    float  camDist          = length(negCamMinusWorld);
    float3 viewDir          = nv_octa_safe_normalize(negCamMinusWorld);

    float3 localView = float3(
        dot(viewDir, col0),
        dot(viewDir, col1Axis),
        dot(viewDir, col2));

    float lz = saturate((localView.z + 0.0714285746f) * 0.933333337f);
    float invLV = rsqrt(localView.x * localView.x + localView.y * localView.y + lz * lz);
    float lvx = nv_fol_safe_mul(localView.x, invLV);
    float lvy = nv_fol_safe_mul(localView.y, invLV);
    float lvz = lz * invLV;

    float invL1 = 1.0f / (abs(lvx) + abs(lvy) + lvz);
    float octU  = saturate(((lvx * invL1 + 1.0f) + lvy * invL1) * 0.5f);
    float octV  = saturate(((1.0f - lvx * invL1) + lvy * invL1) * 0.5f);

    float gu  = 7.0f * octU;
    float gv  = 7.0f * octV;
    float iu  = floor(gu);
    float iv  = floor(gv);
    float iu1 = iu + 1.0f;
    float iv1 = iv + 1.0f;
    float fu  = gu - iu;
    float fv  = gv - iv;

    float cu = iu + 0.5f;
    float cv = iv + 0.5f;
    float diag = -0.5f * ((gv - cv) + (gu - cu));
    bool  upperTri = (diag >= 0.0f);

    float2 pA = float2(iu, iv1);
    float2 pB = float2(iu1, iv);
    float2 pC = upperTri ? float2(iu, iv) : float2(iu1, iv1);

    float wA = upperTri ? fv : (1.0f - fu);
    float wB = upperTri ? fu : (1.0f - fv);
    float wC = (1.0f - wA) - wB;

    // Exact 3-element descending sort by weight: (p0, wMax) >= (p1, wMid) >= (p2, wMin)
    bool   bLessA   = (wB < wA);
    float  maxAB    = max(wB, wA);
    float  minAB    = min(wB, wA);
    float2 pMaxAB   = bLessA ? pA : pB;
    float2 pMinAB   = bLessA ? pB : pA;

    bool   abLessC  = (maxAB < wC);
    float  wMax     = max(maxAB, wC);
    float  minMaxC  = min(maxAB, wC);
    float2 p0       = abLessC ? pC : pMaxAB;
    float2 pSecond  = abLessC ? pMaxAB : pC;

    bool   minLessM = (minAB < minMaxC);
    float  wMid     = max(minAB, minMaxC);
    float2 p1       = minLessM ? pSecond : pMinAB;
    float2 p2       = minLessM ? pMinAB : pSecond;

    float4 blendParams = octaCbv.Load<float4>(16u);
    float  distT       = saturate(camDist * blendParams.x + blendParams.y);
    float  sharp       = lerp(blendParams.z, blendParams.w, distT);
    float  edgeDist    = max(abs(gu - 3.5f), abs(gv - 3.5f));
    float  delta       = ((sharp * 0.285714298f) * (wMax - 0.333333343f)) * edgeDist;

    float w0Raw = wMax + delta;
    float w0Out = saturate(w0Raw);
    float w1Out = saturate(wMid - 0.5f * delta);
    float w2Out = saturate(saturate(1.0f - w0Raw) - w1Out);

    float3 viewDirW0 = nv_octa_hemi_grid_to_world(p0, col0, col1Axis, col2);
    float3 viewDirW1 = nv_octa_hemi_grid_to_world(p1, col0, col1Axis, col2);
    float3 viewDirW2 = nv_octa_hemi_grid_to_world(p2, col0, col1Axis, col2);

    // 5. Basis axis select (replaces 3 x 54-way waveReadLaneFirst waterfall switches!)
    uint   axis  = (speciesFlags >> 16) & 255u;
    float3 upRef = (axis == 0u) ? col0 : ((axis == 1u) ? col1Axis : col2);

    // 6. Camera-facing billboard quad + bounding-sphere depth push
    float3 bbDir   = nv_octa_neg_cam_minus_rel(camOriginFrac, camSecOrigin, secXY, instCamRel, negCamMinusWorld.z);
    float3 bbFwd   = nv_octa_safe_normalize(bbDir);
    float3 bbRight = nv_octa_safe_normalize(cross(bbFwd, upRef));
    float3 bbUp    = cross(bbRight, bbFwd);

    float radXY = speciesRadius * scaleXY;
    float radZ  = speciesRadius * scaleZ;
    float quadU = (quadCorner.y * (speciesAspect.x + speciesAspect.x)) * radXY;
    float quadV = ((-2.0f * quadCorner.x) * speciesAspect.y) * radZ;

    float3 quadPos = instCamRel + bbRight * quadU + bbUp * quadV;

    float4 vp0 = camCbv.Load<float4>(352u);
    float4 vp1 = camCbv.Load<float4>(368u);
    float4 vp2 = camCbv.Load<float4>(384u);
    float4 vp3 = camCbv.Load<float4>(400u);

    float3 camFwdRaw = camCbv.Load<float3>(160u);

#if NV_OCTA_HAS_FIRE
    float3 fireTestPos = instCamRel + col2 * quadV + col0 * quadU;
    float  fireVal     = nv_octa_eval_fire_volume(fireTestPos, camFwdRaw, vp0, vp1, vp2, vp3, table0Bytes);
#endif

    float3 camFwd    = nv_octa_safe_normalize(camFwdRaw);
    float  quadLenSq = dot(quadPos, quadPos);
    float  quadDist  = sqrt(quadLenSq);
    float3 rayToQuad = nv_octa_safe_normalize(quadPos);

    float effRadius = (camFwdRaw.x * camFwdRaw.x) * radXY
                    + (camFwdRaw.y * camFwdRaw.y) * radXY
                    + (camFwdRaw.z * camFwdRaw.z) * radZ;

    float pushDenom = dot(-rayToQuad, camFwd);
    float pushDist  = nv_fol_safe_mul(effRadius, 1.0f / pushDenom);
    float3 pushedPos = quadPos + ((abs(pushDist) < quadDist) ? (-rayToQuad * pushDist) : float3(0.0f, 0.0f, 0.0f));

    // Clip position (curr & prev for motion vector; preserve !dx.precise on SV_Position)
    precise float4 clipPos;
    clipPos.x = pushedPos.x * vp0.x + pushedPos.y * vp1.x + pushedPos.z * vp2.x + vp3.x;
    clipPos.y = pushedPos.x * vp0.y + pushedPos.y * vp1.y + pushedPos.z * vp2.y + vp3.y;
    clipPos.z = pushedPos.x * vp0.z + pushedPos.y * vp1.z + pushedPos.z * vp2.z + vp3.z;
    clipPos.w = pushedPos.x * vp0.w + pushedPos.y * vp1.w + pushedPos.z * vp2.w + vp3.w;

    float4 pvp0 = camCbv.Load<float4>(416u);
    float4 pvp1 = camCbv.Load<float4>(432u);
    float4 pvp2 = camCbv.Load<float4>(448u);
    float4 pvp3 = camCbv.Load<float4>(464u);

    float4 prevClip;
    prevClip.x = pushedPos.x * pvp0.x + pushedPos.y * pvp1.x + pushedPos.z * pvp2.x + pvp3.x;
    prevClip.y = pushedPos.x * pvp0.y + pushedPos.y * pvp1.y + pushedPos.z * pvp2.y + pvp3.y;
    prevClip.z = pushedPos.x * pvp0.z + pushedPos.y * pvp1.z + pushedPos.z * pvp2.z + pvp3.z;
    prevClip.w = pushedPos.x * pvp0.w + pushedPos.y * pvp1.w + pushedPos.z * pvp2.w + pvp3.w;

    ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, 128u);
    float2 mvScale = mvScaleBuf.Load<float2>(68u);

    // 7. 3-View Ray-Plane Intersections & Parallax UV Offset
    float twoRad = speciesRadius + speciesRadius;
    float invW   = 1.0f / ((speciesAspect.x * scaleXY) * twoRad);
    float invH   = 1.0f / ((speciesAspect.y * scaleZ) * twoRad);
    float3 instWorldPlusCamFrac = worldPos + camOriginFrac;

    float4 uv0, uv1, uv2;
    float  d0, d1, d2;
    nv_octa_project_view(viewDirW0, upRef, quadPos, rayToQuad, instWorldPlusCamFrac, quadDist, effRadius, invW, invH, uv0, d0);
    nv_octa_project_view(viewDirW1, upRef, quadPos, rayToQuad, instWorldPlusCamFrac, quadDist, effRadius, invW, invH, uv1, d1);
    nv_octa_project_view(viewDirW2, upRef, quadPos, rayToQuad, instWorldPlusCamFrac, quadDist, effRadius, invW, invH, uv2, d2);

    float fovScale = camCbv.Load<float>(84u);
    float mipNum   = nv_fol_safe_mul(clipPos.w + clipPos.w, 1.0f / fovScale);
    float mipRatio = nv_fol_safe_mul(mipNum, 1.0f / effRadius);
    uint  mInt     = max(1u, (uint)mipRatio);
    uint  hiBit    = firstbithigh(mInt - 1u);
    float invPow2  = 1.0f / (float)(2u << (hiBit & 31u));

    float2 blendUv = (uv0.xy * w0Out - 0.5f) + uv1.xy * w1Out + uv2.xy * w2Out;
    float  paraAmp = 15.0f * speciesParallax;
    float2 paraUv  = float2(
        nv_fol_safe_mul(nv_fol_safe_mul(blendUv.x, paraAmp), invPow2),
        nv_fol_safe_mul(nv_fol_safe_mul(blendUv.y, paraAmp), invPow2));

    o.svPos = clipPos;
    o.tc1   = float4(prevClip.x * 0.5f * mvScale.x, prevClip.y * -0.5f * mvScale.y, prevClip.z, prevClip.w);
    o.tc2   = float4(clipPos.w, yawAngle, paraUv.x, paraUv.y);
    o.tc3   = uv0;
    o.tc4   = uv1;
    o.tc5   = uv2;
    o.tc6   = float3(d0, d1, d2);
#if NV_OCTA_HAS_FIRE
    o.tc10  = fireVal;
#endif
    o.tc7   = float4(w0Out, w1Out, w2Out, effRadius + effRadius);
    o.tc8   = uint3(
        (uint)(int)(p0.y * 8.0f + p0.x),
        (uint)(int)(p1.y * 8.0f + p1.x),
        (uint)(int)(p2.y * 8.0f + p2.x));
#if NV_OCTA_HAS_FIRE
    o.tc11  = nv_wind_fire_rand(instSeed);
#endif
    o.tc9   = float4((float)speciesIdx, 0.0f, 0.0f, 0.0f);

    outVerts[gtid] = o;
}
