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

// Compact threadgroup-uniform dispatch broadcast (16B hdr + 2KB sub-meshlet table; ZERO pre-barrier ctx/tex!)
groupshared uint4 gs_treeHdr;
groupshared uint4 gs_treeSub[128];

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

    ByteAddressBuffer meshletBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MESHLET);
    uint2 hdr01 = meshletBuf.Load2(0u);
    uint hdr0 = hdr01.x;
    uint hdr1 = hdr01.y;
    uint numMeshlets = hdr0 & 0x1FFFFu;
    uint primTableBase = ((hdr0 << 4) & 0x1FFFF0u) | 12u;
    uint vertIndexTableBase = primTableBase + (hdr1 << 2);

    uint packShift = drawFlags >> 29;
    if (packShift == 0u)
    {
        if (gtid == 0u)
        {
#if NV_TREE_HAS_SKINNING
            uint4 d0 = nv_fol_decode_meshlet_uniform_nocull_lane0(
                meshletBuf, gid.x, numMeshlets, vertIndexTableBase);
#else
            uint4 d0 = nv_fol_decode_meshlet_uniform_lane0(
                meshletBuf, gid.x, table0Bytes, drawFlags, numMeshlets, vertIndexTableBase);
#endif
            gs_treeSub[0] = d0;
            gs_treeHdr = uint4(d0.w & 0xFFFFu, d0.w >> 16, 0u, 0u);
        }
    }
    else
    {
        uint packed0 = meshletBuf.Load(12u);
        uint v0 = (packed0 & 127u) + 1u;
        uint p0 = ((packed0 >> 7) & 127u) + 1u;
        if (gtid * v0 < 128u)
        {
            uint baseInstMeshletIdx = gid.x << packShift;
            uint totalBatchedCount = 0u;
#if NV_TREE_HAS_SKINNING
            uint4 subDisp = nv_fol_decode_meshlet_packed_nocull_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, 2752u, totalBatchedCount);
#else
            uint4 subDisp = nv_fol_decode_meshlet_packed_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, totalBatchedCount);
#endif
            gs_treeSub[gtid] = subDisp;
            if (gtid == 0u)
            {
                uint endBatch = baseInstMeshletIdx + (1u << packShift);
                uint activeBatch = ((endBatch < totalBatchedCount) ? endBatch : totalBatchedCount) - baseInstMeshletIdx;
                gs_treeHdr = uint4(activeBatch * (subDisp.w & 0xFFFFu), activeBatch * (subDisp.w >> 16), v0, p0);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();

    uint4 bcastHdr = gs_treeHdr;
    bool groupActive = (bcastHdr.x != 0u) && (bcastHdr.y != 0u) &&
                       (bcastHdr.x <= 128u) && (bcastHdr.y <= 128u);
    uint emitV = groupActive ? bcastHdr.x : 0u;
    uint emitP = groupActive ? bcastHdr.y : 0u;

    NvFolMeshletDispatch disp = (NvFolMeshletDispatch)0;
    if (groupActive)
    {
        if (packShift == 0u)
        {
            disp = nv_fol_unpack_uniform_disp(gs_treeSub[0], gtid, primTableBase);
        }
        else
        {
            uint localSubIdxV = gtid / bcastHdr.z;
            uint localSubIdxP = gtid / bcastHdr.w;
            disp = nv_fol_unpack_packed_sub(
                gs_treeSub[localSubIdxV], gs_treeSub[localSubIdxP], gtid, emitV, emitP, localSubIdxV, localSubIdxP, primTableBase);
        }
    }

    TreeWindVertexOut vOut = (TreeWindVertexOut)0;
    if (gtid < emitV)
    {
    ByteAddressBuffer instIdxBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_INST_IDX);
    ByteAddressBuffer cullMaskBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CULL_MASK);
    uint rawInst  = instIdxBuf.Load(disp.instIdx << 2);
    uint matIdx   = rawInst & 0xFFFFu;
    uint cullWord = cullMaskBuf.Load((matIdx >> 5) << 2);
    if ((cullWord & (1u << (rawInst & 31u))) != 0u)
    {
        vOut.clipPos = float4(0.0f, 0.0f, 0.0f, 1.0f);
    }
    else
    {
    uint matOff = matIdx << 6;

    // 1. Vertex fetch (scoped so geomHdr dies before wind loop -> minimal VGPRs!)
    uint vIdx = nv_fol_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);
    float3 localPos;
    float3 localN, localT;
    float  bitanSign;
    uint   branchIdx;
    float  vColG, vColB;
    {
        NvFolGeomHeader geomHdr = nv_fol_load_geom_header();
        localPos = nv_fol_decode_quantized_pos(geomHdr, vIdx);
        nv_fol_decode_tangent_frame(geomHdr, vIdx, true, localN, localT, bitanSign);
        float3 vCol = nv_fol_decode_vertex_color(geomHdr, vIdx);
        branchIdx   = (uint)(vCol.r * 255.0f + 0.5f);
        vColG       = vCol.g;
        vColB       = vCol.b;
    }

    // 2. Curr-frame skinning (drop currSkinM + boneWeights/Indices immediately after!)
    float3 effN = localN;
    float3 effT = localT;
#if NV_TREE_HAS_SKINNING
    uint currSkinBase, prevSkinBase;
    nv_skin_load_base_indices(
        table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
        matIdx, currSkinBase, prevSkinBase);
    float3 currSkinnedPos;
    {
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

    // 3. Strictly sequential 2-frame [loop] (unified single path, zero gs_treeCtx!)
    float3 currWorldPos  = float3(0.0f, 0.0f, 0.0f);
    float4 prevClipMVOut = float4(0.0f, 0.0f, 0.0f, 0.0f);
#if NV_TREE_BILLBOARD_MODE != 0
    float3 bbWorldN = float3(0.0f, 0.0f, 1.0f);
    float3 bbWorldT = float3(1.0f, 0.0f, 0.0f);
#endif
    [loop]
    for (uint frame = 0u; frame < 2u; ++frame)
    {
        bool isPrev = (frame != 0u);

        ByteAddressBuffer currMatBuf    = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
        ByteAddressBuffer frameMatBuf   = nv_fol_raw_srv_byteoff(table1Bytes, isPrev ? NV_TREE_T1_PREV_MAT : NV_TREE_T1_CURR_MAT);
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
        bool  skipWind = (disableFlag != 0.0f) || ((instWindByte != 0.0f) && (useMatSeedFlag != 0u));
        if (!skipWind)
        {
            skipWind = ((speciesLodTbl.Load(speciesOff + 72u) & 1u) != 0u);
        }

        // Branch hierarchy + leaf flutter for this single frame
        float3 windDisp = float3(0.0f, 0.0f, 0.0f);
        if (!skipWind)
        {
            RageCBV camCbvTmp = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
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
            float rng0f = (float)rng.x;
            float rng1f = (float)rng.y;
            float rng2f = (float)rng.z * 5.96046448e-08f;

            ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
            uint branchBufBytes;
            branchBuf.GetDimensions(branchBufBytes);
            uint trunkIdx = (branchBufBytes / 80u) - 1u;

            ByteAddressBuffer globalTbl  = nv_fol_raw_srv_byteoff(table0Bytes, 1600u);
            ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
            float  lodStart    = globalTbl.Load<float>(2032u) * speciesLodTbl.Load<float>(speciesOff + 52u);
            float  lodInvRange = speciesLodTbl.Load<float>(speciesOff + 60u);
            float3 camRefPos   = mvScaleBuf.Load<float3>(84u);

            float  shelter, lodW, worldWind08Mag;
            float3 localWind08, localWind10;
            nv_tree_eval_single_frame_wind(
                isPrev, instCamRelW, fR0.xyz, fR1.xyz, fR2.xyz,
                camOriginFrac, camRefPos, lodStart, lodInvRange, trunkIdx,
                table0Bytes, table1Bytes, table2Bytes,
#if NV_TREE_HAS_DYNAMIC_WIND
                g_s0,
#endif
                shelter, lodW, localWind08, localWind10, worldWind08Mag);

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

        // Load instance transform AFTER wind so row0..2/instCamRel stay off VGPRs during wind!
        RageCBV camCbv = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
        float4 fR0 = frameMatBuf.Load<float4>(matOff + 0u);
        float4 fR1 = frameMatBuf.Load<float4>(matOff + 16u);
        float4 fR2 = frameMatBuf.Load<float4>(matOff + 32u);
        float3 row0 = fR0.xyz;
        float3 row1 = fR1.xyz;
        float3 row2 = fR2.xyz;

        float4 camSec4   = camCbv.Load<float4>(208u);
        uint   packedSec = asuint(camSec4.w);
        float2 secXY     = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));
        float3 instCamRel = nv_fol_sector_cam_rel(float3(fR0.w, fR1.w, fR2.w), camSec4.xyz, secXY);
#if NV_TREE_BILLBOARD_MODE != 0
        float3 currRow0ForBB = currMatBuf.Load<float3>(matOff + 0u);
        float3 currRow1ForBB = currMatBuf.Load<float3>(matOff + 16u);
        float3 currRow2ForBB = currMatBuf.Load<float3>(matOff + 32u);
#endif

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
            bbWorldN = outLocalN.x * row0 + outLocalN.y * row1 + outLocalN.z * row2;
            bbWorldT = outLocalT.x * row0 + outLocalT.y * row1 + outLocalT.z * row2;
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
            currWorldPos = worldPos;
        }
        else
        {
            float4 prevClip = worldPos.x * camCbv.Load<float4>(416u)
                            + worldPos.y * camCbv.Load<float4>(432u)
                            + worldPos.z * camCbv.Load<float4>(448u)
                            + camCbv.Load<float4>(464u);
            ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
            float2 mvScale = mvScaleBuf.Load<float2>(68u);
            prevClipMVOut = float4(
                prevClip.x * 0.5f * mvScale.x,
                prevClip.y * -0.5f * mvScale.y,
                prevClip.z,
                prevClip.w);
        }
    }

    // 4. Assemble full vertex output AFTER wind loop (0 vertex-output LDS spill, 1 tight emit BB!)
    {
        RageCBV camCbvOut = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
        precise float4 clipPos = currWorldPos.x * camCbvOut.Load<float4>(352u)
                               + currWorldPos.y * camCbvOut.Load<float4>(368u)
                               + currWorldPos.z * camCbvOut.Load<float4>(384u)
                               + camCbvOut.Load<float4>(400u);
        float3 viewPos = currWorldPos.x * camCbvOut.Load<float3>(0u)
                       + currWorldPos.y * camCbvOut.Load<float3>(16u)
                       + currWorldPos.z * camCbvOut.Load<float3>(32u)
                       + camCbvOut.Load<float3>(48u);

        NvFolGeomHeader geomHdrOut = nv_fol_load_geom_header();
        float2 uv0       = nv_fol_decode_uv0(geomHdrOut, vIdx);
        float  col2Alpha = nv_fol_decode_col2_alpha(geomHdrOut, vIdx);

        ByteAddressBuffer currMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
        uint tintPacked = currMatBuf.Load(matOff + 52u);
        float3 col1Rgb = float3(
            (float)(tintPacked & 255u) * 0.00392156886f,
            (float)((tintPacked >> 8) & 255u) * 0.00392156886f,
            (float)((tintPacked >> 16) & 255u) * 0.00392156886f);
        float instAlpha = ((tintPacked >> 31) != 0u)
            ? ((float)((tintPacked >> 24) & 127u) * 0.00787401572f)
            : 1.0f;
        vOut.instFade      = (float)((rawInst >> 16) & 255u) * 0.00392156886f;
        vOut.branchAndInst = ((branchIdx << 16) & 0xFF0000u) | matIdx;
        vOut.color1        = float4(col1Rgb, instAlpha * col2Alpha);

        float3 worldN, worldT;
#if NV_TREE_BILLBOARD_MODE == 0
        float3 cR0 = currMatBuf.Load<float3>(matOff + 0u);
        float3 cR1 = currMatBuf.Load<float3>(matOff + 16u);
        float3 cR2 = currMatBuf.Load<float3>(matOff + 32u);
        worldN = effN.x * cR0 + effN.y * cR1 + effN.z * cR2;
        worldT = effT.x * cR0 + effT.y * cR1 + effT.z * cR2;
#else
        worldN = bbWorldN;
        worldT = bbWorldT;
#endif

        vOut.clipPos      = clipPos;
        vOut.uv0          = float4(uv0.x, uv0.y, 1.0f, 1.0f);
        vOut.worldNormal  = worldN;
        vOut.viewPos      = viewPos;
        vOut.worldTangent = worldT;
        vOut.worldBitan   = cross(worldT, worldN) * bitanSign;
        vOut.worldPos     = currWorldPos;
        vOut.prevClipMV   = prevClipMVOut;
    }
    } // not culled
    } // gtid < emitV

    uint3 triOut = uint3(0u, 0u, 0u);
    if (gtid < emitP)
    {
        triOut = nv_fol_load_triangle_indices(
            meshletBuf, disp.primTableBase, disp.primStart,
            disp.localPrimIdx, disp.primVertOffset, emitV);
    }

    SetMeshOutputCounts(emitV, emitP);
    if (gtid < emitP)
    {
        outTris[gtid] = triOut;
    }
    if (gtid < emitV)
    {
        outVerts[gtid] = vOut;
    }
}
