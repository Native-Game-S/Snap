// ============================================================================
// GTA VI Native PC — Clean-Room Register-Diet Tree Hierarchical Wind Mesh Shader
// ============================================================================
// Parameterized across the 6-key 3RTV hierarchical tree wind family (Units 3 & 4):
//   - NV_TREE_HAS_DYNAMIC_WIND (1 = 5-layer dynamic wind + static s0, 0 = static matCbv wind, 0 static samplers)
//   - NV_TREE_BILLBOARD_MODE   (0 = standard mesh, 1 = cylindrical leaf-cards, 2 = spherical leaf-cards)
//   - NV_TREE_HAS_SKINNING     (0 = culled MS_ dispatch, 1 = MSNC no-cull dispatch + 4-bone LBS skinning)
//
// Covered keys:
//   - Unit 3: fea815e9d5c0 (#1 3RTV hotspot), 2683a6cf7947 (static), 41a8ec10e19f (cyl), a680ea5a7776 (sph)
//   - Unit 4: 472dc0d47412 (#3 3RTV hotspot, SKIN=1, BB=0), 4c03ec808f09 (SKIN=1, BB=2)
// ============================================================================

#include "nv_foliage_tree_wind.hlsli"

#if NV_TREE_HAS_DYNAMIC_WIND
SamplerState g_s0 : register(s0, space0);
#endif

// Exact OSG1 register layout matching Oracle DXIL (11 elements / 10 vectors):
//   r0: SV_Position (xyzw, noperspective)
//   r1: TEXCOORD0 (xyzw, linear)
//   r2: TEXCOORD1 (xyz, linear) + COLOR3 (w, linear)
//   r3: TEXCOORD11 (xyz, linear)
//   r4: TEXCOORD2 (xyz, linear)
//   r5: TEXCOORD3 (xyz, linear)
//   r6: TEXCOORD4 (xyz, linear)
//   r7: TEXCOORD5 (x, nointerpolation uint)
//   r8: COLOR1 (xyzw, linear)
//   r9: TEXCOORD6 (xyzw, linear)
struct TreeWindVertexOut
{
    precise float4 clipPos      : SV_Position;
    float4         uv0          : TEXCOORD0;
    float3         worldNormal  : TEXCOORD1;
    float          instFade     : COLOR3;
    float3         viewPos      : TEXCOORD11;
    float3         worldTangent : TEXCOORD2;
    float3         worldBitan   : TEXCOORD3;
    float3         worldPos     : TEXCOORD4;
    nointerpolation uint branchAndInst : TEXCOORD5;
    float4         color1       : COLOR1;
    float4         prevClipMV   : TEXCOORD6;
};

// Compact threadgroup-uniform instance cache (216-224 B LDS) read directly in-place
// without copying 54 floats into per-thread VGPRs.
groupshared NvTreeInstanceContext gs_treeCtx;

inline void nv_tree_populate_gs_ctx(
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
    gs_treeCtx.isCulled = isCulled;
    if (isCulled != 0u)
    {
        return;
    }

    gs_treeCtx.matIdx   = matIdx;
    gs_treeCtx.instFade = (float)((rawInst >> 16) & 255u) * 0.00392156886f;

#if NV_TREE_HAS_SKINNING
    uint cSkinBase, pSkinBase;
    nv_skin_load_base_indices(
        table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
        matIdx, cSkinBase, pSkinBase);
    gs_treeCtx.currSkinBase = cSkinBase;
    gs_treeCtx.prevSkinBase = pSkinBase;
#endif

    RageCBV camCbv = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
    float3 camOriginFrac = camCbv.Load<float3>(192u);
    float4 camSec4       = camCbv.Load<float4>(208u);
    float3 camSecOrigin  = camSec4.xyz;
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

    gs_treeCtx.currRow0 = cR0.xyz;
    gs_treeCtx.currRow1 = cR1.xyz;
    gs_treeCtx.currRow2 = cR2.xyz;
    gs_treeCtx.prevRow0 = pR0.xyz;
    gs_treeCtx.prevRow1 = pR1.xyz;
    gs_treeCtx.prevRow2 = pR2.xyz;

    gs_treeCtx.color1Rgb = float3(
        (float)(tintPacked & 255u) * 0.00392156886f,
        (float)((tintPacked >> 8) & 255u) * 0.00392156886f,
        (float)((tintPacked >> 16) & 255u) * 0.00392156886f);
    gs_treeCtx.instAlpha = ((tintPacked >> 31) != 0u)
        ? ((float)((tintPacked >> 24) & 127u) * 0.00787401572f)
        : 1.0f;

    float3 cTrans = float3(cR0.w, cR1.w, cR2.w);
    float3 pTrans = float3(pR0.w, pR1.w, pR2.w);
    bool sameTrans = (cTrans.x == pTrans.x) && (cTrans.y == pTrans.y) && (cTrans.z == pTrans.z);
    bool sameRot   = all(cR0.xyz == pR0.xyz) && all(cR1.xyz == pR1.xyz) && all(cR2.xyz == pR2.xyz);

    float3 instCamRel = nv_fol_sector_cam_rel(cTrans, camSecOrigin, secXY);
    gs_treeCtx.instCamRel     = instCamRel;
    gs_treeCtx.prevInstCamRel = sameTrans ? instCamRel : nv_fol_sector_cam_rel(pTrans, camSecOrigin, secXY);

    ByteAddressBuffer drawBatchBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DRAW_BATCH);
    ByteAddressBuffer speciesIdxTbl = nv_fol_raw_srv_byteoff(table0Bytes, 2848u);
    ByteAddressBuffer speciesLodTbl = nv_fol_raw_srv_byteoff(table0Bytes, 800u);

    float disableFlag    = drawBatchBuf.Load<float>(0u);
    uint  speciesTblIdx  = drawBatchBuf.Load(20u);
    uint  useMatSeedFlag = drawBatchBuf.Load(36u);
    uint  speciesIdx     = speciesIdxTbl.Load(speciesTblIdx * 48u + 36u) & 0xFFFFu;
    uint  speciesOff     = speciesIdx * 76u;

    float instWindByte = (float)((instMeta >> 16) & 255u) * 0.00392156886f;
    bool  skipWind = (disableFlag != 0.0f) || ((instWindByte != 0.0f) && (useMatSeedFlag != 0u));
    if (!skipWind)
    {
        skipWind = ((speciesLodTbl.Load(speciesOff + 72u) & 1u) != 0u);
    }
    gs_treeCtx.skipWind = skipWind ? 1u : 0u;
    if (skipWind)
    {
        return;
    }

    uint  instSeed = nv_tree_compute_inst_seed(drawBatchBuf, useMatSeedFlag, instMeta, cTrans);
    uint3 rng      = nv_wind_lcg_mix3(instSeed);
    gs_treeCtx.rng0f = (float)rng.x;
    gs_treeCtx.rng1f = (float)rng.y;
    gs_treeCtx.rng2f = (float)rng.z * 5.96046448e-08f;

    ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
    uint branchBufBytes;
    branchBuf.GetDimensions(branchBufBytes);
    uint trunkIdx = (branchBufBytes / 80u) - 1u;
    gs_treeCtx.trunkIdx = trunkIdx;

    ByteAddressBuffer globalTbl  = nv_fol_raw_srv_byteoff(table0Bytes, 1600u);
    ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
    Texture1D<float4> curveTex   = nv_fol_tex1d_byteoff(table1Bytes, NV_TREE_T1_CURVE_TEX);

    float  lodDistScale = globalTbl.Load<float>(2032u);
    float  lodStart     = lodDistScale * speciesLodTbl.Load<float>(speciesOff + 52u);
    float  lodInvRange  = speciesLodTbl.Load<float>(speciesOff + 60u);
    float3 camRefPos    = mvScaleBuf.Load<float3>(84u);

    float cShelter = nv_tree_eval_shelter_scale(gs_treeCtx.instCamRel.xy, camOriginFrac.xy, table0Bytes);
    float cLodW    = nv_tree_eval_lod_weight(gs_treeCtx.instCamRel, camRefPos, lodStart, lodInvRange, curveTex);
    gs_treeCtx.currShelter = cShelter;
    gs_treeCtx.currLodW    = cLodW;
    gs_treeCtx.prevShelter = sameTrans ? cShelter : nv_tree_eval_shelter_scale(gs_treeCtx.prevInstCamRel.xy, camOriginFrac.xy, table0Bytes);
    gs_treeCtx.prevLodW    = sameTrans ? cLodW    : nv_tree_eval_lod_weight(gs_treeCtx.prevInstCamRel, camRefPos, lodStart, lodInvRange, curveTex);

    gs_treeCtx.currLocalWind10 = float3(0.0f, 0.0f, 0.0f);
    gs_treeCtx.prevLocalWind10 = float3(0.0f, 0.0f, 0.0f);

    RageCBV matCbv = nv_fol_cbv_byteoff(table2Bytes, 0u);
#if NV_TREE_HAS_DYNAMIC_WIND
    float fluidAlphaScale = matCbv.Load<float>(72u);
    float trunkLen = f16tof32(branchBuf.Load(trunkIdx * 80u) >> 16);

    // Single [loop] across all 4 wind slots: eliminates 4x 5-layer wind inlining & holds 0 matrix VGPRs live!
    [loop]
    for (uint wPass = 0u; wPass < 4u; ++wPass)
    {
        if (wPass == 1u && gs_treeCtx.currLodW >= 1.0f)
            continue;
        if (wPass == 3u)
        {
            if (gs_treeCtx.prevLodW >= 1.0f)
                continue;
            if (sameTrans && sameRot)
            {
                gs_treeCtx.prevLocalWind10 = gs_treeCtx.currLocalWind10;
                continue;
            }
        }

        bool   isPrevPose = (wPass >= 2u);
        bool   isPrevData = (wPass == 2u); // Oracle parity: wPass==3 queries curr wind tables at prev pos10
        float  hScale     = ((wPass & 1u) == 0u) ? 0.800000012f : 1.0f;
        float3 basePos    = isPrevPose ? gs_treeCtx.prevInstCamRel : gs_treeCtx.instCamRel;
        float3 r2         = isPrevPose ? gs_treeCtx.prevRow2       : gs_treeCtx.currRow2;
        float3 sampleP    = (basePos + (hScale * trunkLen) * r2) - camOriginFrac;

        float3 wVec = nv_fol_eval_dynamic_wind_field(
            sampleP, table0Bytes, fluidAlphaScale, isPrevData, g_s0, true);
        float3 r0   = isPrevPose ? gs_treeCtx.prevRow0 : gs_treeCtx.currRow0;
        float3 r1   = isPrevPose ? gs_treeCtx.prevRow1 : gs_treeCtx.currRow1;
        float3 locW = nv_tree_project_local_wind_rows(wVec, r0, r1, r2);

        if (wPass == 0u)
        {
            gs_treeCtx.currWorldWind08Mag = sqrt(dot(wVec, wVec));
            gs_treeCtx.currLocalWind08    = locW;
        }
        else if (wPass == 1u)
        {
            gs_treeCtx.currLocalWind10 = locW;
        }
        else if (wPass == 2u)
        {
            gs_treeCtx.prevWorldWind08Mag = sqrt(dot(wVec, wVec));
            gs_treeCtx.prevLocalWind08    = locW;
        }
        else
        {
            gs_treeCtx.prevLocalWind10 = locW;
        }
    }
#else
    float3 staticWind = matCbv.Load<float3>(48u);
    float  staticMag  = sqrt(dot(staticWind, staticWind));
    float3 cLocW = nv_tree_project_local_wind_rows(staticWind, gs_treeCtx.currRow0, gs_treeCtx.currRow1, gs_treeCtx.currRow2);
    float3 pLocW = sameRot ? cLocW : nv_tree_project_local_wind_rows(staticWind, gs_treeCtx.prevRow0, gs_treeCtx.prevRow1, gs_treeCtx.prevRow2);
    gs_treeCtx.currWorldWind08Mag = staticMag;
    gs_treeCtx.prevWorldWind08Mag = staticMag;
    gs_treeCtx.currLocalWind08    = cLocW;
    gs_treeCtx.currLocalWind10    = cLocW;
    gs_treeCtx.prevLocalWind08    = pLocW;
    gs_treeCtx.prevLocalWind10    = pLocW;
#endif
}

[NumThreads(128, 1, 1)]
[OutputTopology("triangle")]
void MS_VS_TreeWindDeferred(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices TreeWindVertexOut outVerts[128],
    out indices uint3 outTris[128])
{
    uint table0Bytes = g_rage_table_base_bytes.x;
    uint table1Bytes = g_rage_table_base_bytes.y;
    uint table2Bytes = g_rage_table_base_bytes.z;
    uint drawFlags   = g_rage_inline_4.z;

#if NV_TREE_HAS_SKINNING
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
            nv_tree_populate_gs_ctx(disp.instIdx, table0Bytes, table1Bytes, table2Bytes);
        }
        GroupMemoryBarrierWithGroupSync();
        if (gs_treeCtx.isCulled != 0u)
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

    // Emit triangle indices first so primitive dispatch temps die before vertex stage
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

    // 1. Vertex fetch & immediate emission of wind-independent attributes
    NvFolGeomHeader geomHdr = nv_fol_load_geom_header();
    uint vIdx = nv_fol_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);

    float3 localPos = nv_fol_decode_quantized_pos(geomHdr, vIdx);
    float3 localN, localT;
    float  bitanSign;
    nv_fol_decode_tangent_frame(geomHdr, vIdx, true, localN, localT, bitanSign);

    float3 vCol      = nv_fol_decode_vertex_color(geomHdr, vIdx);
    uint   branchIdx = (uint)(vCol.r * 255.0f + 0.5f);
    float  vColG     = vCol.g;
    float  vColB     = vCol.b;

    {
        float2 uv0       = nv_fol_decode_uv0(geomHdr, vIdx);
        float  col2Alpha = nv_fol_decode_col2_alpha(geomHdr, vIdx);
        outVerts[gtid].uv0 = float4(uv0.x, uv0.y, 1.0f, 1.0f);

        if (singleInstanceGroup)
        {
            outVerts[gtid].instFade      = gs_treeCtx.instFade;
            outVerts[gtid].branchAndInst = ((branchIdx << 16) & 0xFF0000u) | gs_treeCtx.matIdx;
            outVerts[gtid].color1        = float4(gs_treeCtx.color1Rgb, gs_treeCtx.instAlpha * col2Alpha);
        }
        else
        {
            ByteAddressBuffer instIdxBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
            ByteAddressBuffer currMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
            uint rawInst = instIdxBuf.Load(disp.instIdx << 2);
            uint matIdx  = rawInst & 0xFFFFu;
            uint tintPacked = currMatBuf.Load((matIdx << 6) + 52u);
            float3 col1Rgb = float3(
                (float)(tintPacked & 255u) * 0.00392156886f,
                (float)((tintPacked >> 8) & 255u) * 0.00392156886f,
                (float)((tintPacked >> 16) & 255u) * 0.00392156886f);
            float instAlpha = ((tintPacked >> 31) != 0u)
                ? ((float)((tintPacked >> 24) & 127u) * 0.00787401572f)
                : 1.0f;
            outVerts[gtid].instFade      = (float)((rawInst >> 16) & 255u) * 0.00392156886f;
            outVerts[gtid].branchAndInst = ((branchIdx << 16) & 0xFF0000u) | matIdx;
            outVerts[gtid].color1        = float4(col1Rgb, instAlpha * col2Alpha);
        }
    }

    // 2. Curr-frame skinning (drop currSkinM + boneWeights/Indices immediately after!)
    float3 effN = localN;
    float3 effT = localT;
#if NV_TREE_HAS_SKINNING
    float3 currSkinnedPos;
    {
        uint currSkinBase;
        if (singleInstanceGroup)
        {
            currSkinBase = gs_treeCtx.currSkinBase;
        }
        else
        {
            ByteAddressBuffer instIdxBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
            uint matIdx = instIdxBuf.Load(disp.instIdx << 2) & 0xFFFFu;
            uint dummyPrev;
            nv_skin_load_base_indices(
                table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
                matIdx, currSkinBase, dummyPrev);
        }
        float4 bw;
        uint4  bi;
        nv_skin_load_vertex_weights_indices(vIdx, bw, bi);
        ByteAddressBuffer boneBuf = nv_fol_raw_srv_byteoff(table0Bytes, 160u);
        NvSkinMat3x4 currSkinM = nv_skin_blend_matrix(boneBuf, currSkinBase, bw, bi);
        currSkinnedPos = nv_skin_transform_pos(currSkinM, localPos);
        effN = nv_skin_transform_dir_norm(currSkinM, localN);
        effT = nv_skin_transform_dir_norm(currSkinM, localT);
    }
#endif

    // 3. Emit worldNormal/worldTangent/worldBitan BEFORE wind when non-billboard (frees 9+ VGPRs!)
#if NV_TREE_BILLBOARD_MODE == 0
    {
        float3 cR0, cR1, cR2;
        if (singleInstanceGroup)
        {
            cR0 = gs_treeCtx.currRow0;
            cR1 = gs_treeCtx.currRow1;
            cR2 = gs_treeCtx.currRow2;
        }
        else
        {
            ByteAddressBuffer instIdxBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
            ByteAddressBuffer currMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
            uint matOff = (instIdxBuf.Load(disp.instIdx << 2) & 0xFFFFu) << 6;
            cR0 = currMatBuf.Load<float3>(matOff + 0u);
            cR1 = currMatBuf.Load<float3>(matOff + 16u);
            cR2 = currMatBuf.Load<float3>(matOff + 32u);
        }
        float3 worldN = effN.x * cR0 + effN.y * cR1 + effN.z * cR2;
        float3 worldT = effT.x * cR0 + effT.y * cR1 + effT.z * cR2;
        outVerts[gtid].worldNormal  = worldN;
        outVerts[gtid].worldTangent = worldT;
        outVerts[gtid].worldBitan   = cross(worldT, worldN) * bitanSign;
    }
#endif

    // 4. Strictly sequential 2-frame [loop] (frame 0 = curr -> write clipPos/viewPos/worldPos;
    //    frame 1 = prev -> write prevClipMV). Single copy of branch+flutter, zero curr/prev overlap!
    [loop]
    for (uint frame = 0u; frame < 2u; ++frame)
    {
        bool isPrev = (frame != 0u);

        uint   skipWind = 1u;
        uint   trunkIdx = 0u;
        uint   matIdx   = 0u;
        uint   rawInst  = 0u;
        float  rng0f = 0.0f, rng1f = 0.0f, rng2f = 0.0f;
        float  shelter = 1.0f, lodW = 1.0f, worldWind08Mag = 0.0f;
        float3 localWind08 = float3(0.0f, 0.0f, 0.0f);
        float3 localWind10 = float3(0.0f, 0.0f, 0.0f);

        if (singleInstanceGroup)
        {
            skipWind = gs_treeCtx.skipWind;
            if (skipWind == 0u)
            {
                trunkIdx       = gs_treeCtx.trunkIdx;
                rng0f          = gs_treeCtx.rng0f;
                rng1f          = gs_treeCtx.rng1f;
                rng2f          = gs_treeCtx.rng2f;
                shelter        = isPrev ? gs_treeCtx.prevShelter        : gs_treeCtx.currShelter;
                lodW           = isPrev ? gs_treeCtx.prevLodW           : gs_treeCtx.currLodW;
                worldWind08Mag = isPrev ? gs_treeCtx.prevWorldWind08Mag : gs_treeCtx.currWorldWind08Mag;
                localWind08    = isPrev ? gs_treeCtx.prevLocalWind08    : gs_treeCtx.currLocalWind08;
                localWind10    = isPrev ? gs_treeCtx.prevLocalWind10    : gs_treeCtx.currLocalWind10;
            }
        }
        else
        {
            ByteAddressBuffer instIdxBuf   = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
            ByteAddressBuffer currMatBuf   = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
            ByteAddressBuffer frameMatBuf  = nv_fol_raw_srv_byteoff(table1Bytes, isPrev ? NV_TREE_T1_PREV_MAT : NV_TREE_T1_CURR_MAT);
            RageCBV camCbvTmp              = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);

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

                nv_tree_eval_single_frame_wind(
                    isPrev, instCamRelW, fR0.xyz, fR1.xyz, fR2.xyz,
                    camOriginFrac, camRefPos, lodStart, lodInvRange, trunkIdx,
                    table0Bytes, table1Bytes, table2Bytes,
#if NV_TREE_HAS_DYNAMIC_WIND
                    g_s0,
#endif
                    shelter, lodW, localWind08, localWind10, worldWind08Mag);
            }
        }

        // Branch hierarchy + leaf flutter for this single frame
        float3 windDisp = float3(0.0f, 0.0f, 0.0f);
        if (skipWind == 0u)
        {
            ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
            Texture1D<float4> curveTex  = nv_fol_tex1d_byteoff(table1Bytes, NV_TREE_T1_CURVE_TEX);
            ByteAddressBuffer timeCbv   = nv_fol_raw_srv_byteoff(table0Bytes, 1760u);
            Texture2D<float4> gustTex   = nv_fol_tex2d_byteoff(table0Bytes, 3840u);

            float currTime  = timeCbv.Load<float>(1544u);
            float mainTime  = isPrev ? timeCbv.Load<float>(1548u) : currTime;

            windDisp = nv_tree_eval_branch_displacement(
                branchBuf, curveTex, gustTex,
                localPos, branchIdx, trunkIdx,
                rng0f, rng1f, rng2f,
                localWind08, localWind10,
                shelter, lodW,
                mainTime, currTime);

            if (vColB != 0.0f)
            {
                RageCBV matCbv = nv_fol_cbv_byteoff(table2Bytes, 0u);
#if NV_TREE_HAS_DYNAMIC_WIND
                float4 leafWindParams = matCbv.Load<float4>(80u);
                float4 leafTBAmps     = matCbv.Load<float4>(96u);
                float3 leafNParams    = matCbv.Load<float3>(112u);
#else
                float4 leafWindParams = matCbv.Load<float4>(96u);
                float4 leafTBAmps     = matCbv.Load<float4>(112u);
                float3 leafNParams    = matCbv.Load<float3>(128u);
#endif
                windDisp += nv_tree_eval_leaf_flutter(
                    curveTex, gustTex,
                    rng0f, rng1f, vColG, vColB,
                    effN, effT, bitanSign,
                    worldWind08Mag, lodW, mainTime * NV_FOL_INV_2PI,
                    leafWindParams, leafTBAmps, leafNParams);
            }
        }

        // Load instance transform/cull/skin AFTER wind so row0..2/instCamRel stay off VGPRs during wind!
        RageCBV camCbv = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
        float3 row0, row1, row2, instCamRel;
        uint   isCulled = 0u;
#if NV_TREE_HAS_SKINNING
        uint   currSkinBase = 0u, prevSkinBase = 0u;
#endif
#if NV_TREE_BILLBOARD_MODE != 0
        float3 currRow0ForBB, currRow1ForBB, currRow2ForBB;
#endif
        if (singleInstanceGroup)
        {
            row0       = isPrev ? gs_treeCtx.prevRow0       : gs_treeCtx.currRow0;
            row1       = isPrev ? gs_treeCtx.prevRow1       : gs_treeCtx.currRow1;
            row2       = isPrev ? gs_treeCtx.prevRow2       : gs_treeCtx.currRow2;
            instCamRel = isPrev ? gs_treeCtx.prevInstCamRel : gs_treeCtx.instCamRel;
#if NV_TREE_HAS_SKINNING
            currSkinBase = gs_treeCtx.currSkinBase;
            prevSkinBase = gs_treeCtx.prevSkinBase;
#endif
#if NV_TREE_BILLBOARD_MODE != 0
            currRow0ForBB = gs_treeCtx.currRow0;
            currRow1ForBB = gs_treeCtx.currRow1;
            currRow2ForBB = gs_treeCtx.currRow2;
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
#if NV_TREE_HAS_SKINNING
            nv_skin_load_base_indices(
                table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
                matIdx, currSkinBase, prevSkinBase);
#endif
#if NV_TREE_BILLBOARD_MODE != 0
            ByteAddressBuffer currMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
            currRow0ForBB = currMatBuf.Load<float3>(matOff + 0u);
            currRow1ForBB = currMatBuf.Load<float3>(matOff + 16u);
            currRow2ForBB = currMatBuf.Load<float3>(matOff + 32u);
#endif
        }

        // Compose final local pos (skinning + optional billboard)
        float3 finalLocal;
#if NV_TREE_BILLBOARD_MODE != 0
        float3 pivotLocal = nv_tree_load_card_pivot(vIdx);
        float3 pivotBase  = pivotLocal;
        float3 cardDelta  = localPos - pivotLocal;
#if NV_TREE_HAS_SKINNING
        {
            uint skinBase = isPrev ? prevSkinBase : currSkinBase;
            float4 bw;
            uint4  bi;
            nv_skin_load_vertex_weights_indices(vIdx, bw, bi);
            ByteAddressBuffer boneBuf = nv_fol_raw_srv_byteoff(table0Bytes, 160u);
            NvSkinMat3x4 skinM = nv_skin_blend_matrix(boneBuf, skinBase, bw, bi);
            pivotBase = nv_skin_transform_pos(skinM, pivotLocal);
            cardDelta = nv_skin_transform_vec(skinM, cardDelta);
        }
#endif
        float3 outLocalN, outLocalT;
        nv_tree_eval_billboard_frame(
            !isPrev, cardDelta, pivotBase + windDisp,
            effN, effT,
            currRow0ForBB, currRow1ForBB, currRow2ForBB,
            camCbv,
            finalLocal, outLocalN, outLocalT);
        if (!isPrev)
        {
            float3 worldN = outLocalN.x * row0 + outLocalN.y * row1 + outLocalN.z * row2;
            float3 worldT = outLocalT.x * row0 + outLocalT.y * row1 + outLocalT.z * row2;
            outVerts[gtid].worldNormal  = worldN;
            outVerts[gtid].worldTangent = worldT;
            outVerts[gtid].worldBitan   = cross(worldT, worldN) * bitanSign;
        }
#else
#if NV_TREE_HAS_SKINNING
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
#endif

        float3 worldPos = finalLocal.x * row0 + finalLocal.y * row1 + finalLocal.z * row2 + instCamRel;

        if (!isPrev)
        {
            // Preserve exact !dx.precise constraint on SV_Position
            precise float4 clipPos = worldPos.x * camCbv.Load<float4>(352u)
                                   + worldPos.y * camCbv.Load<float4>(368u)
                                   + worldPos.z * camCbv.Load<float4>(384u)
                                   + camCbv.Load<float4>(400u);
            if (isCulled != 0u)
            {
                clipPos = float4(0.0f, 0.0f, 0.0f, 1.0f);
            }
            float3 viewPos = worldPos.x * camCbv.Load<float3>(0u)
                           + worldPos.y * camCbv.Load<float3>(16u)
                           + worldPos.z * camCbv.Load<float3>(32u)
                           + camCbv.Load<float3>(48u);

            outVerts[gtid].clipPos  = clipPos;
            outVerts[gtid].viewPos  = viewPos;
            outVerts[gtid].worldPos = worldPos;
        }
        else
        {
            float4 prevClip = worldPos.x * camCbv.Load<float4>(416u)
                            + worldPos.y * camCbv.Load<float4>(432u)
                            + worldPos.z * camCbv.Load<float4>(448u)
                            + camCbv.Load<float4>(464u);
            ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
            float2 mvScale = mvScaleBuf.Load<float2>(68u);
            outVerts[gtid].prevClipMV = float4(
                prevClip.x * 0.5f * mvScale.x,
                prevClip.y * -0.5f * mvScale.y,
                prevClip.z,
                prevClip.w);
        }
    }
}
