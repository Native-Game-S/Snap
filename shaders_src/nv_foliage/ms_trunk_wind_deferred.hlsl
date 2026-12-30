// ============================================================================
// GTA VI Native PC — Clean-Room Trunk Wind Deferred Mesh Shader (Unit 7)
// ============================================================================
// Parameterized across both Trunk Deferred MS variants (exact 10-elem / 9-vec OSG1
// matching ps_deferred_trunk_wind.hlsl, ZERO leaf flutter, 1D palette LUT COLOR1):
//   - a410298d402051238645e76da533a160 (NV_TRUNK_HAS_SKINNING=0): trunk_wind static (0.597 ms veg)
//   - 728311fabccf6f6b454c72e7d7e08cdd (NV_TRUNK_HAS_SKINNING=1): trunk_wind skinned (0.473 ms veg)
//
// Register-diet design (target <= 65 live SSA registers):
//   - Direct LDS reads from gs_trunkCtx (zero 54-float VGPR struct copy)
//   - Single [loop] for 4-pass wind setup + single [loop] over curr/prev frames
//   - Honors Oracle prev-skip flag (defSkinOffBuf.Load(88u) & 1u) when skinned
//   - Writes color1, uv0, detScale, nrm_w, tan_w, col2, inst_p BEFORE wind!
// ============================================================================

#ifndef NV_TRUNK_HAS_SKINNING
#define NV_TRUNK_HAS_SKINNING 0
#endif

#define NV_TREE_HAS_DYNAMIC_WIND 1
#define NV_TREE_BILLBOARD_MODE   0
#define NV_TREE_HAS_SKINNING     NV_TRUNK_HAS_SKINNING

// Trunk Deferred Table 1 shifts curveTex & camCbv by +32 B vs trees_standard_wind
#if NV_TRUNK_HAS_SKINNING
#define NV_TREE_T1_CURVE_TEX 384u
#define NV_TREE_T1_CAM_CBV   416u
#else
#define NV_TREE_T1_CURVE_TEX 320u
#define NV_TREE_T1_CAM_CBV   352u
#endif

#include "nv_foliage_tree_wind.hlsli"

SamplerState g_s0 : register(s0, space0);

// Exact 10-element / 9-vector OSG1 layout matching a410298d4020 & 728311fabccf:
//   r0.xyzw : SV_Position  (precise float4, noperspective)
//   r1.xyzw : COLOR1       (float4, linear)
//   r2.xy   : TEXCOORD0    (float2, linear)
//   r2.z    : TEXCOORD9    (float,  linear)
//   r3.xyz  : TEXCOORD1    (float3, linear, fp16-rounded)
//   r4.xyzw : TEXCOORD4    (float4, linear, fp16-rounded)
//   r5.xyz  : TEXCOORD3    (float3, linear)
//   r6.xyzw : COLOR2       (float4, linear)
//   r7.xyzw : TEXCOORD10   (float4, linear)
//   r8.xyzw : TEXCOORD17   (nointerpolation float4, constant)
struct TrunkWindVertexOut
{
    precise float4         clipPos  : SV_Position;
    float4                 col1     : COLOR1;
    float2                 uv0      : TEXCOORD0;
    float                  detScale : TEXCOORD9;
    float3                 nrmW     : TEXCOORD1;
    float4                 tanW     : TEXCOORD4;
    float3                 posW     : TEXCOORD3;
    float4                 col2     : COLOR2;
    float4                 prevClip : TEXCOORD10;
    nointerpolation float4 instP    : TEXCOORD17;
};

struct NvTrunkInstanceContext
{
    float3 currRow0;
    float3 currRow1;
    float3 currRow2;
    float3 prevRow0;
    float3 prevRow1;
    float3 prevRow2;
    float3 instCamRel;
    float3 prevInstCamRel;

    float4 col2;
    float4 instP;
    float  detScale;
    uint   lutRowBase;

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
#if NV_TRUNK_HAS_SKINNING
    uint   currSkinBase;
    uint   prevSkinBase;
    uint   computePrev;
#endif
};

groupshared NvTrunkInstanceContext gs_trunkCtx;

inline float nv_trunk_q16(float x)
{
    return f16tof32(f32tof16(x));
}

inline Texture1D<float4> nv_trunk_get_palette_tex(uint table0Bytes)
{
    ByteAddressBuffer matDescBuf = nv_fol_raw_srv_byteoff(table0Bytes, 2752u);
    uint rawSlot = matDescBuf.Load(g_rage_inline_4.w + 8u) & 0x07FFFFFFu;
    uint idx = rage_bindless_view_slot(rawSlot, RAGE_NULL_SRV_TEX1D);
    return ResourceDescriptorHeap[idx];
}

inline void nv_trunk_decode_palette_row(
    Texture1D<float4> palTex,
    uint   tintPacked,
    out uint  outLutRowBase,
    out float outCol2W)
{
    uint palW, palLevels;
    palTex.GetDimensions(0u, palW, palLevels);
    uint n         = ((palW - 1u) & 0xFFFFu) + 1u;
    uint logStride = n & 7u;
    uint rowStride = 256u >> logStride;
    uint numRows   = n >> ((8u - logStride) & 31u);

    uint tintTop = tintPacked >> 24;
    uint lutRow;
    if ((tintTop & 128u) == 0u)
    {
        lutRow   = min(tintTop, numRows - 1u);
        outCol2W = 1.0f;
    }
    else
    {
        lutRow   = 0u;
        outCol2W = (float)(tintTop & 127u) * 0.00787401572f;
    }
    outLutRowBase = lutRow * rowStride;
}

inline void nv_trunk_populate_gs_ctx(
    uint instIdx,
    uint table0Bytes,
    uint table1Bytes,
    uint table2Bytes)
{
    ByteAddressBuffer instIdxBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
    ByteAddressBuffer cullMaskBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CULL_MASK);

    uint rawInst  = instIdxBuf.Load(instIdx << 2);
    uint matIdx   = rawInst & 0xFFFFu;
    uint cullWord = cullMaskBuf.Load((matIdx >> 5) << 2);
    uint isCulled = ((cullWord & (1u << (rawInst & 31u))) != 0u) ? 1u : 0u;
    gs_trunkCtx.isCulled = isCulled;
    if (isCulled != 0u)
    {
        return;
    }

#if NV_TRUNK_HAS_SKINNING
    uint cSkinBase, pSkinBase;
    nv_skin_load_base_indices(
        table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
        matIdx, cSkinBase, pSkinBase);
    gs_trunkCtx.currSkinBase = cSkinBase;
    gs_trunkCtx.prevSkinBase = pSkinBase;
    ByteAddressBuffer defSkinBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DEF_SKIN_OFF);
    uint computePrev = defSkinBuf.Load(88u) & 1u;
    gs_trunkCtx.computePrev = computePrev;
#else
    uint computePrev = 1u;
#endif

    RageCBV camCbv = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
    float3 camOriginFrac = camCbv.Load<float3>(192u);
    float4 camSec4       = camCbv.Load<float4>(208u);
    uint   packedSec     = asuint(camSec4.w);
    float2 secXY         = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));

    ByteAddressBuffer currMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
    ByteAddressBuffer prevMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_PREV_MAT);
    uint matOff = matIdx << 6;

    float4 cR0        = currMatBuf.Load<float4>(matOff + 0u);
    float4 cR1        = currMatBuf.Load<float4>(matOff + 16u);
    float4 cR2        = currMatBuf.Load<float4>(matOff + 32u);
    uint   tintPacked = currMatBuf.Load(matOff + 52u);
    uint   instMeta   = currMatBuf.Load(matOff + 60u);

    float4 pR0        = prevMatBuf.Load<float4>(matOff + 0u);
    float4 pR1        = prevMatBuf.Load<float4>(matOff + 16u);
    float4 pR2        = prevMatBuf.Load<float4>(matOff + 32u);

    gs_trunkCtx.currRow0 = cR0.xyz;
    gs_trunkCtx.currRow1 = cR1.xyz;
    gs_trunkCtx.currRow2 = cR2.xyz;
    gs_trunkCtx.prevRow0 = pR0.xyz;
    gs_trunkCtx.prevRow1 = pR1.xyz;
    gs_trunkCtx.prevRow2 = pR2.xyz;
    gs_trunkCtx.detScale = sqrt(dot(cR0.xyz, cR0.xyz));

    Texture1D<float4> palTex = nv_trunk_get_palette_tex(table0Bytes);
    uint  lutRowBase;
    float col2W;
    nv_trunk_decode_palette_row(palTex, tintPacked, lutRowBase, col2W);
    gs_trunkCtx.lutRowBase = lutRowBase;
    gs_trunkCtx.col2 = float4(
        (float)(tintPacked & 255u) * 0.00392156886f,
        (float)((tintPacked >> 8) & 255u) * 0.00392156886f,
        (float)((tintPacked >> 16) & 255u) * 0.00392156886f,
        col2W);
    gs_trunkCtx.instP = float4(
        (float)((rawInst >> 16) & 255u) * 0.00392156886f,
        (float)matIdx,
        (float)((instMeta >> 16) & 255u) * 0.00392156886f,
        (float)(instMeta >> 24) * 0.00392156886f);

    float3 cTrans    = float3(cR0.w, cR1.w, cR2.w);
    float3 pTrans    = float3(pR0.w, pR1.w, pR2.w);
    bool   sameTrans = (cTrans.x == pTrans.x) && (cTrans.y == pTrans.y) && (cTrans.z == pTrans.z);
    bool   sameRot   = all(cR0.xyz == pR0.xyz) && all(cR1.xyz == pR1.xyz) && all(cR2.xyz == pR2.xyz);

    float3 instCamRel = nv_fol_sector_cam_rel(cTrans, camSec4.xyz, secXY);
    gs_trunkCtx.instCamRel     = instCamRel;
    gs_trunkCtx.prevInstCamRel = sameTrans ? instCamRel : nv_fol_sector_cam_rel(pTrans, camSec4.xyz, secXY);

    ByteAddressBuffer drawBatchBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DRAW_BATCH);
    ByteAddressBuffer speciesIdxTbl = nv_fol_raw_srv_byteoff(table0Bytes, 2848u);
    ByteAddressBuffer speciesLodTbl = nv_fol_raw_srv_byteoff(table0Bytes, 800u);

    float disableFlag    = drawBatchBuf.Load<float>(0u);
    uint  speciesTblIdx  = drawBatchBuf.Load(20u);
    uint  useMatSeedFlag = drawBatchBuf.Load(36u);
    uint  speciesIdx     = speciesIdxTbl.Load(speciesTblIdx * 48u + 36u) & 0xFFFFu;
    uint  speciesOff     = speciesIdx * 76u;

    float instWindByte = gs_trunkCtx.instP.z;
    bool  skipWind = (disableFlag != 0.0f) || ((instWindByte != 0.0f) && (useMatSeedFlag != 0u));
    if (!skipWind)
    {
        skipWind = ((speciesLodTbl.Load(speciesOff + 72u) & 1u) != 0u);
    }
    gs_trunkCtx.skipWind = skipWind ? 1u : 0u;
    if (skipWind)
    {
        return;
    }

    uint  instSeed = nv_tree_compute_inst_seed(drawBatchBuf, useMatSeedFlag, instMeta, cTrans);
    uint3 rng      = nv_wind_lcg_mix3(instSeed);
    gs_trunkCtx.rng0f = (float)rng.x;
    gs_trunkCtx.rng1f = (float)rng.y;
    gs_trunkCtx.rng2f = (float)rng.z * 5.96046448e-08f;

    ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
    uint branchBufBytes;
    branchBuf.GetDimensions(branchBufBytes);
    uint trunkIdx = (branchBufBytes / 80u) - 1u;
    gs_trunkCtx.trunkIdx = trunkIdx;

    ByteAddressBuffer globalTbl  = nv_fol_raw_srv_byteoff(table0Bytes, 1600u);
    ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
    Texture1D<float4> curveTex   = nv_fol_tex1d_byteoff(table1Bytes, NV_TREE_T1_CURVE_TEX);

    float  lodStart    = globalTbl.Load<float>(2032u) * speciesLodTbl.Load<float>(speciesOff + 52u);
    float  lodInvRange = speciesLodTbl.Load<float>(speciesOff + 60u);
    float3 camRefPos   = mvScaleBuf.Load<float3>(84u);

    float cShelter = nv_tree_eval_shelter_scale(gs_trunkCtx.instCamRel.xy, camOriginFrac.xy, table0Bytes);
    float cLodW    = nv_tree_eval_lod_weight(gs_trunkCtx.instCamRel, camRefPos, lodStart, lodInvRange, curveTex);
    gs_trunkCtx.currShelter = cShelter;
    gs_trunkCtx.currLodW    = cLodW;
    if (computePrev != 0u)
    {
        gs_trunkCtx.prevShelter = sameTrans ? cShelter : nv_tree_eval_shelter_scale(gs_trunkCtx.prevInstCamRel.xy, camOriginFrac.xy, table0Bytes);
        gs_trunkCtx.prevLodW    = sameTrans ? cLodW    : nv_tree_eval_lod_weight(gs_trunkCtx.prevInstCamRel, camRefPos, lodStart, lodInvRange, curveTex);
    }

    gs_trunkCtx.currLocalWind10 = float3(0.0f, 0.0f, 0.0f);
    gs_trunkCtx.prevLocalWind10 = float3(0.0f, 0.0f, 0.0f);

    RageCBV matCbv = nv_fol_cbv_byteoff(table2Bytes, 0u);
    float fluidAlphaScale = matCbv.Load<float>(72u);
    float trunkLen = f16tof32(branchBuf.Load(trunkIdx * 80u) >> 16);

    uint numPasses = (computePrev != 0u) ? 4u : 2u;
    [loop]
    for (uint wPass = 0u; wPass < numPasses; ++wPass)
    {
        if (wPass == 1u && gs_trunkCtx.currLodW >= 1.0f)
            continue;
        if (wPass == 3u)
        {
            if (gs_trunkCtx.prevLodW >= 1.0f)
                continue;
            if (sameTrans && sameRot)
            {
                gs_trunkCtx.prevLocalWind10 = gs_trunkCtx.currLocalWind10;
                continue;
            }
        }

        bool   isPrevPose = (wPass >= 2u);
        bool   isPrevData = (wPass == 2u);
        float  hScale     = ((wPass & 1u) == 0u) ? 0.800000012f : 1.0f;
        float3 basePos    = isPrevPose ? gs_trunkCtx.prevInstCamRel : gs_trunkCtx.instCamRel;
        float3 r2         = isPrevPose ? gs_trunkCtx.prevRow2       : gs_trunkCtx.currRow2;
        float3 sampleP    = (basePos + (hScale * trunkLen) * r2) - camOriginFrac;

        float3 wVec = nv_fol_eval_dynamic_wind_field(
            sampleP, table0Bytes, fluidAlphaScale, isPrevData, g_s0, true);
        float3 r0   = isPrevPose ? gs_trunkCtx.prevRow0 : gs_trunkCtx.currRow0;
        float3 r1   = isPrevPose ? gs_trunkCtx.prevRow1 : gs_trunkCtx.currRow1;
        float3 locW = nv_tree_project_local_wind_rows(wVec, r0, r1, r2);

        if (wPass == 0u)      gs_trunkCtx.currLocalWind08 = locW;
        else if (wPass == 1u) gs_trunkCtx.currLocalWind10 = locW;
        else if (wPass == 2u) gs_trunkCtx.prevLocalWind08 = locW;
        else                  gs_trunkCtx.prevLocalWind10 = locW;
    }
}

[NumThreads(128, 1, 1)]
[OutputTopology("triangle")]
void MS_VS_TrunkWindDeferred(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices TrunkWindVertexOut outVerts[128],
    out indices uint3 outTris[128])
{
    uint table0Bytes = g_rage_table_base_bytes.x;
    uint table1Bytes = g_rage_table_base_bytes.y;
    uint table2Bytes = g_rage_table_base_bytes.z;
    uint drawFlags   = g_rage_inline_4.z;

#if NV_TRUNK_HAS_SKINNING
    NvFolMeshletDispatch disp = nv_fol_decode_meshlet_dispatch_nocull(
        gtid, gid.x, table0Bytes, table1Bytes, drawFlags, NV_TREE_T1_MESHLET);
#else
    NvFolMeshletDispatch disp = nv_fol_decode_meshlet_dispatch_ex(
        gtid, gid.x, table0Bytes, table1Bytes, drawFlags, NV_TREE_T1_MESHLET);
#endif

    bool singleInstanceGroup = ((drawFlags >> 29) == 0u);
    bool groupActive = disp.validCounts;
    if (singleInstanceGroup && groupActive)
    {
        if (gtid == 0u)
        {
            nv_trunk_populate_gs_ctx(disp.instIdx, table0Bytes, table1Bytes, table2Bytes);
        }
        GroupMemoryBarrierWithGroupSync();
        if (gs_trunkCtx.isCulled != 0u)
        {
            groupActive = false;
        }
    }

    uint emitV = groupActive ? disp.groupVertCount : 0u;
    uint emitP = groupActive ? disp.groupPrimCount : 0u;
    SetMeshOutputCounts(emitV, emitP);

    if (!groupActive)
    {
        return;
    }

    ByteAddressBuffer meshletBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MESHLET);

    if (gtid < emitP)
    {
        outTris[gtid] = nv_fol_load_triangle_indices(
            meshletBuf, disp.primTableBase, disp.primStart,
            disp.localPrimIdx, disp.primVertOffset, emitV);
    }

    if (gtid >= emitV)
    {
        return;
    }

    // 1. Vertex fetch & immediate emission of uv0, col1 (1D palette LUT), col2, instP, detScale, nrmW, tanW
    NvFolGeomHeader geomHdr = nv_fol_load_geom_header();
    uint vIdx = nv_fol_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);

    outVerts[gtid].uv0 = nv_fol_decode_uv0(geomHdr, vIdx);

    float3 localPos = nv_fol_decode_quantized_pos(geomHdr, vIdx);
    float3 localN, localT;
    float  bitanSign;
    nv_fol_decode_tangent_frame(geomHdr, vIdx, true, localN, localT, bitanSign);

    float3 vCol      = nv_fol_decode_vertex_color(geomHdr, vIdx);
    uint   branchIdx = (uint)(vCol.r * 255.0f + 0.5f);
    uint   palColIdx = (uint)(vCol.b * 255.0f + 0.5f);

    float3 currR0, currR1, currR2;
#if NV_TRUNK_HAS_SKINNING
    uint currSkinBase;
#endif
    {
        Texture1D<float4> palTex = nv_trunk_get_palette_tex(table0Bytes);
        uint lutRowBase;
        if (singleInstanceGroup)
        {
            lutRowBase = gs_trunkCtx.lutRowBase;
            outVerts[gtid].col2     = gs_trunkCtx.col2;
            outVerts[gtid].instP    = gs_trunkCtx.instP;
            outVerts[gtid].detScale = gs_trunkCtx.detScale;
            currR0 = gs_trunkCtx.currRow0;
            currR1 = gs_trunkCtx.currRow1;
            currR2 = gs_trunkCtx.currRow2;
#if NV_TRUNK_HAS_SKINNING
            currSkinBase = gs_trunkCtx.currSkinBase;
#endif
        }
        else
        {
            ByteAddressBuffer instIdxBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
            ByteAddressBuffer currMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
            uint rawInst = instIdxBuf.Load(disp.instIdx << 2);
            uint matIdx  = rawInst & 0xFFFFu;
            uint matOff  = matIdx << 6;
            currR0 = currMatBuf.Load<float3>(matOff + 0u);
            currR1 = currMatBuf.Load<float3>(matOff + 16u);
            currR2 = currMatBuf.Load<float3>(matOff + 32u);
            uint tintPacked = currMatBuf.Load(matOff + 52u);
            uint instMeta   = currMatBuf.Load(matOff + 60u);

            float col2W;
            nv_trunk_decode_palette_row(palTex, tintPacked, lutRowBase, col2W);
            outVerts[gtid].col2 = float4(
                (float)(tintPacked & 255u) * 0.00392156886f,
                (float)((tintPacked >> 8) & 255u) * 0.00392156886f,
                (float)((tintPacked >> 16) & 255u) * 0.00392156886f,
                col2W);
            outVerts[gtid].instP = float4(
                (float)((rawInst >> 16) & 255u) * 0.00392156886f,
                (float)matIdx,
                (float)((instMeta >> 16) & 255u) * 0.00392156886f,
                (float)(instMeta >> 24) * 0.00392156886f);
            outVerts[gtid].detScale = sqrt(dot(currR0, currR0));
#if NV_TRUNK_HAS_SKINNING
            uint dummyPrev;
            nv_skin_load_base_indices(
                table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
                matIdx, currSkinBase, dummyPrev);
#endif
        }
        outVerts[gtid].col1 = palTex.Load(int2((int)(lutRowBase + palColIdx), 0));
    }

    // 2. Curr skinning + immediate emission of fp16-quantized nrmW & tanW (drops ALL normal/tangent VGPRs!)
#if NV_TRUNK_HAS_SKINNING
    float3 currSkinnedPos;
    {
        float4 bw;
        uint4  bi;
        nv_skin_load_vertex_weights_indices(vIdx, bw, bi);
        ByteAddressBuffer boneBuf = nv_fol_raw_srv_byteoff(table0Bytes, 160u);
        NvSkinMat3x4 currSkinM = nv_skin_blend_matrix(boneBuf, currSkinBase, bw, bi);
        currSkinnedPos = nv_skin_transform_pos(currSkinM, localPos);

        // Exact Oracle parity (728311fa:1181-1245): unnormalized skinned N & T -> world -> fp16
        float3 skN = nv_skin_transform_vec(currSkinM, localN);
        float3 skT = nv_skin_transform_vec(currSkinM, localT);
        float3 wN  = skN.x * currR0 + skN.y * currR1 + skN.z * currR2;
        float3 wT  = skT.x * currR0 + skT.y * currR1 + skT.z * currR2;
        outVerts[gtid].nrmW = float3(nv_trunk_q16(wN.x), nv_trunk_q16(wN.y), nv_trunk_q16(wN.z));
        outVerts[gtid].tanW = float4(nv_trunk_q16(wT.x), nv_trunk_q16(wT.y), nv_trunk_q16(wT.z), nv_trunk_q16(bitanSign));
    }
#else
    {
        // Exact Oracle parity (a410298d:8796-9013): degenerate-N guard + normalize wN; unnormalized wT -> fp16
        float3 nIn = (dot(localN, localN) < 0.100000001f) ? float3(0.0f, 0.0f, 1.0f) : localN;
        float3 wN  = nIn.x * currR0 + nIn.y * currR1 + nIn.z * currR2;
        wN *= rsqrt(dot(wN, wN));
        float3 wT  = localT.x * currR0 + localT.y * currR1 + localT.z * currR2;
        outVerts[gtid].nrmW = float3(nv_trunk_q16(wN.x), nv_trunk_q16(wN.y), nv_trunk_q16(wN.z));
        outVerts[gtid].tanW = float4(nv_trunk_q16(wT.x), nv_trunk_q16(wT.y), nv_trunk_q16(wT.z), nv_trunk_q16(bitanSign));
    }
#endif

    // 3. Determine if prev frame is needed (skinned honors defSkinOffBuf.Load(88u) & 1u)
#if NV_TRUNK_HAS_SKINNING
    bool computePrev = singleInstanceGroup
        ? (gs_trunkCtx.computePrev != 0u)
        : ((nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DEF_SKIN_OFF).Load(88u) & 1u) != 0u);
#else
    bool computePrev = true;
#endif

    uint numFrames = computePrev ? 2u : 1u;

    // 4. Strictly sequential 1-or-2 frame [loop] (ZERO leaf flutter; only localPos/branchIdx/vIdx live!)
    [loop]
    for (uint frame = 0u; frame < numFrames; ++frame)
    {
        bool isPrev = (frame != 0u);

        uint   skipWind = 1u;
        uint   trunkIdx = 0u;
        uint   rawInst  = 0u;
        uint   matIdx   = 0u;
        float  rng0f = 0.0f, rng1f = 0.0f, rng2f = 0.0f;
        float  shelter = 1.0f, lodW = 1.0f;
        float3 localWind08 = float3(0.0f, 0.0f, 0.0f);
        float3 localWind10 = float3(0.0f, 0.0f, 0.0f);

        if (singleInstanceGroup)
        {
            skipWind = gs_trunkCtx.skipWind;
            if (skipWind == 0u)
            {
                trunkIdx    = gs_trunkCtx.trunkIdx;
                rng0f       = gs_trunkCtx.rng0f;
                rng1f       = gs_trunkCtx.rng1f;
                rng2f       = gs_trunkCtx.rng2f;
                shelter     = isPrev ? gs_trunkCtx.prevShelter     : gs_trunkCtx.currShelter;
                lodW        = isPrev ? gs_trunkCtx.prevLodW        : gs_trunkCtx.currLodW;
                localWind08 = isPrev ? gs_trunkCtx.prevLocalWind08 : gs_trunkCtx.currLocalWind08;
                localWind10 = isPrev ? gs_trunkCtx.prevLocalWind10 : gs_trunkCtx.currLocalWind10;
            }
        }
        else
        {
            ByteAddressBuffer instIdxBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
            ByteAddressBuffer currMatBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
            ByteAddressBuffer frameMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, isPrev ? NV_TREE_T1_PREV_MAT : NV_TREE_T1_CURR_MAT);
            RageCBV           camCbvTmp   = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);

            rawInst = instIdxBuf.Load(disp.instIdx << 2);
            matIdx  = rawInst & 0xFFFFu;
            uint matOff = matIdx << 6;

            ByteAddressBuffer drawBatchBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DRAW_BATCH);
            ByteAddressBuffer speciesIdxTbl = nv_fol_raw_srv_byteoff(table0Bytes, 2848u);
            ByteAddressBuffer speciesLodTbl = nv_fol_raw_srv_byteoff(table0Bytes, 800u);

            uint  instMeta       = currMatBuf.Load(matOff + 60u);
            float disableFlag    = drawBatchBuf.Load<float>(0u);
            uint  speciesTblIdx  = drawBatchBuf.Load(20u);
            uint  useMatSeedFlag = drawBatchBuf.Load(36u);
            uint  speciesIdx     = speciesIdxTbl.Load(speciesTblIdx * 48u + 36u) & 0xFFFFu;
            uint  speciesOff     = speciesIdx * 76u;

            float instWindByte = (float)((instMeta >> 16) & 255u) * 0.00392156886f;
            bool  sw = (disableFlag != 0.0f) || ((instWindByte != 0.0f) && (useMatSeedFlag != 0u));
            if (!sw)
            {
                sw = ((speciesLodTbl.Load(speciesOff + 72u) & 1u) != 0u);
            }
            skipWind = sw ? 1u : 0u;
            if (!sw)
            {
                float4 fR0 = frameMatBuf.Load<float4>(matOff + 0u);
                float4 fR1 = frameMatBuf.Load<float4>(matOff + 16u);
                float4 fR2 = frameMatBuf.Load<float4>(matOff + 32u);

                float3 camOriginFrac = camCbvTmp.Load<float3>(192u);
                float4 camSec4       = camCbvTmp.Load<float4>(208u);
                uint   packedSec     = asuint(camSec4.w);
                float2 secXY         = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));
                float3 instCamRelW   = nv_fol_sector_cam_rel(float3(fR0.w, fR1.w, fR2.w), camSec4.xyz, secXY);

                float3 cTrans = float3(
                    currMatBuf.Load<float>(matOff + 12u),
                    currMatBuf.Load<float>(matOff + 28u),
                    currMatBuf.Load<float>(matOff + 44u));
                uint  instSeed = nv_tree_compute_inst_seed(drawBatchBuf, useMatSeedFlag, instMeta, cTrans);
                uint3 rng      = nv_wind_lcg_mix3(instSeed);
                rng0f = (float)rng.x;
                rng1f = (float)rng.y;
                rng2f = (float)rng.z * 5.96046448e-08f;

                ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
                uint branchBufBytes;
                branchBuf.GetDimensions(branchBufBytes);
                trunkIdx = (branchBufBytes / 80u) - 1u;

                ByteAddressBuffer globalTbl  = nv_fol_raw_srv_byteoff(table0Bytes, 1600u);
                ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
                float  lodStart    = globalTbl.Load<float>(2032u) * speciesLodTbl.Load<float>(speciesOff + 52u);
                float  lodInvRange = speciesLodTbl.Load<float>(speciesOff + 60u);
                float3 camRefPos   = mvScaleBuf.Load<float3>(84u);

                float dummyMag;
                nv_tree_eval_single_frame_wind(
                    isPrev, instCamRelW, fR0.xyz, fR1.xyz, fR2.xyz,
                    camOriginFrac, camRefPos, lodStart, lodInvRange, trunkIdx,
                    table0Bytes, table1Bytes, table2Bytes, g_s0,
                    shelter, lodW, localWind08, localWind10, dummyMag);
            }
        }

        float3 windDisp = float3(0.0f, 0.0f, 0.0f);
        if (skipWind == 0u)
        {
            ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
            Texture1D<float4> curveTex  = nv_fol_tex1d_byteoff(table1Bytes, NV_TREE_T1_CURVE_TEX);
            ByteAddressBuffer timeCbv   = nv_fol_raw_srv_byteoff(table0Bytes, 1760u);
            Texture2D<float4> gustTex   = nv_fol_tex2d_byteoff(table0Bytes, 3840u);

            float currTime = timeCbv.Load<float>(1544u);
            float mainTime = isPrev ? timeCbv.Load<float>(1548u) : currTime;

            windDisp = nv_tree_eval_branch_displacement(
                branchBuf, curveTex, gustTex,
                localPos, branchIdx, trunkIdx,
                rng0f, rng1f, rng2f,
                localWind08, localWind10,
                shelter, lodW,
                mainTime, currTime);
        }

        // Load transform/cull/skin AFTER wind so row0..2/instCamRel stay off VGPRs during wind!
        RageCBV camCbv = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
        float3 row0, row1, row2, instCamRel;
        uint   isCulled = 0u;
#if NV_TRUNK_HAS_SKINNING
        uint   prevSkinBase = 0u;
#endif
        if (singleInstanceGroup)
        {
            row0       = isPrev ? gs_trunkCtx.prevRow0       : gs_trunkCtx.currRow0;
            row1       = isPrev ? gs_trunkCtx.prevRow1       : gs_trunkCtx.currRow1;
            row2       = isPrev ? gs_trunkCtx.prevRow2       : gs_trunkCtx.currRow2;
            instCamRel = isPrev ? gs_trunkCtx.prevInstCamRel : gs_trunkCtx.instCamRel;
#if NV_TRUNK_HAS_SKINNING
            prevSkinBase = gs_trunkCtx.prevSkinBase;
#endif
        }
        else
        {
            ByteAddressBuffer cullMaskBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CULL_MASK);
            ByteAddressBuffer frameMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, isPrev ? NV_TREE_T1_PREV_MAT : NV_TREE_T1_CURR_MAT);
            uint matOff   = matIdx << 6;
            uint cullWord = cullMaskBuf.Load((matIdx >> 5) << 2);
            isCulled = ((cullWord & (1u << (rawInst & 31u))) != 0u) ? 1u : 0u;

            float4 fR0 = frameMatBuf.Load<float4>(matOff + 0u);
            float4 fR1 = frameMatBuf.Load<float4>(matOff + 16u);
            float4 fR2 = frameMatBuf.Load<float4>(matOff + 32u);
            row0 = fR0.xyz;
            row1 = fR1.xyz;
            row2 = fR2.xyz;

            float4 camSec4   = camCbv.Load<float4>(208u);
            uint   packedSec = asuint(camSec4.w);
            float2 secXY     = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));
            instCamRel = nv_fol_sector_cam_rel(float3(fR0.w, fR1.w, fR2.w), camSec4.xyz, secXY);
#if NV_TRUNK_HAS_SKINNING
            uint dummyCurr;
            nv_skin_load_base_indices(
                table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
                matIdx, dummyCurr, prevSkinBase);
#endif
        }

        float3 finalLocal;
#if NV_TRUNK_HAS_SKINNING
        if (!isPrev || (prevSkinBase == currSkinBase))
        {
            finalLocal = currSkinnedPos + windDisp;
        }
        else
        {
            float4 bw;
            uint4  bi;
            nv_skin_load_vertex_weights_indices(vIdx, bw, bi);
            ByteAddressBuffer boneBuf = nv_fol_raw_srv_byteoff(table0Bytes, 160u);
            NvSkinMat3x4 prevSkinM = nv_skin_blend_matrix(boneBuf, prevSkinBase, bw, bi);
            finalLocal = nv_skin_transform_pos(prevSkinM, localPos) + windDisp;
        }
#else
        finalLocal = localPos + windDisp;
#endif

        float3  worldPos = finalLocal.x * row0 + finalLocal.y * row1 + finalLocal.z * row2 + instCamRel;

        if (!isPrev)
        {
            // Preserve exact !dx.precise constraint on SV_Position
            precise float4 rawClip = worldPos.x * camCbv.Load<float4>(352u)
                                   + worldPos.y * camCbv.Load<float4>(368u)
                                   + worldPos.z * camCbv.Load<float4>(384u)
                                   + camCbv.Load<float4>(400u);
            outVerts[gtid].posW    = worldPos;
            outVerts[gtid].clipPos = (isCulled != 0u) ? float4(0.0f, 0.0f, 0.0f, 1.0f) : rawClip;

            if (!computePrev)
            {
                ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
                float2 mvScale = mvScaleBuf.Load<float2>(68u);
                outVerts[gtid].prevClip = float4(
                    rawClip.x * 0.5f * mvScale.x,
                    rawClip.y * -0.5f * mvScale.y,
                    rawClip.z,
                    rawClip.w);
            }
        }
        else
        {
            float4 prevClip = worldPos.x * camCbv.Load<float4>(416u)
                            + worldPos.y * camCbv.Load<float4>(432u)
                            + worldPos.z * camCbv.Load<float4>(448u)
                            + camCbv.Load<float4>(464u);
            ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
            float2 mvScale = mvScaleBuf.Load<float2>(68u);
            outVerts[gtid].prevClip = float4(
                prevClip.x * 0.5f * mvScale.x,
                prevClip.y * -0.5f * mvScale.y,
                prevClip.z,
                prevClip.w);
        }
    }
}
