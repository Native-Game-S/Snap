// ============================================================================
// GTA VI Native PC — Clean-Room Tree/Trunk CascadeShadows Mesh Shader (Unit 6)
// ============================================================================
// Single-frame (curr-only) skinned hierarchical tree/trunk shadow MSNC:
//   - 839a4b0e8e4cbe0582eb32e1c44b6cf8 (NV_TREE_CS_HAS_FLUTTER=1): trees_standard*_wind (0.572 ms veg)
//   - 54b302b5bfc3967f63a62f97455a7280 (NV_TREE_CS_HAS_FLUTTER=0): trunk*_wind (0.226 ms veg)
//
// Zero bridges, wave-agnostic, !dx.precise preserved on SV_Position,
// compact 3-vector OSG1, lane-0 LDS wind cache, low VGPR (target <= 55).
// ============================================================================

#ifndef NV_TREE_CS_HAS_FLUTTER
#define NV_TREE_CS_HAS_FLUTTER 1
#endif

#define NV_TREE_HAS_DYNAMIC_WIND 1
#define NV_TREE_BILLBOARD_MODE   0
#define NV_TREE_HAS_SKINNING     1

// CascadeShadows Table 1 byte offsets (verified against 839a4b0e8e4c.ll & 54b302b5bfc3.ll)
#define NV_TREE_T1_DEF_SKIN_OFF  32u
#define NV_TREE_T1_DRAW_BATCH    64u
#define NV_TREE_T1_CURR_MAT      96u
#define NV_TREE_T1_MESHLET       128u
#define NV_TREE_T1_MV_SCALE      160u
#define NV_TREE_T1_CURR_SKIN_IDX 192u
#define NV_TREE_T1_INST_IDX      224u
#define NV_TREE_T1_CULL_MASK     256u
#define NV_TREE_T1_CURVE_TEX     288u
#define NV_TREE_T1_CAM_CBV       320u

#include "nv_foliage_tree_wind.hlsli"

// CascadeShadows Table 0 non-wind descriptor byte offsets
static const uint NV_CS_T0_BONE_BUF    = 64u;
static const uint NV_CS_T0_SPECIES_LOD = 480u;
static const uint NV_CS_T0_GLOBAL_TBL  = 1024u;
static const uint NV_CS_T0_TIME_CBV    = 1152u;
static const uint NV_CS_T0_SHELTER_TBL = 1536u;
static const uint NV_CS_T0_BATCH_BUF   = 1856u;
static const uint NV_CS_T0_SPECIES_IDX = 1888u;
static const uint NV_CS_T0_GUST_TEX    = 2432u;

SamplerState g_s0 : register(s0, space0);

// Exact 3-element / 3-vector OSG1 layout matching 839a4b0e8e4c & 54b302b5bfc3:
//   r0: SV_Position (xyzw, noperspective)
//   r1: TEXCOORD0   (xy,   linear)
//   r2: COLOR0      (xyzw, linear)
struct TreeCSVertexOut
{
    precise float4 clipPos : SV_Position;
    float2         uv0     : TEXCOORD0;
    float4         col0    : COLOR0;
};

groupshared uint4 gs_csHdr;
groupshared uint4 gs_csSub[128];

inline uint nv_cs_load_curr_skin_base(uint table1Bytes, uint matIdx)
{
    ByteAddressBuffer defBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DEF_SKIN_OFF);
    ByteAddressBuffer currBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_SKIN_IDX);
    uint defBase = defBuf.Load(48u);
    uint rawCurr = currBuf.Load(matIdx << 2);
    return (rawCurr == 0xFFFFFFFFu) ? defBase : rawCurr;
}

[NumThreads(128, 1, 1)]
[OutputTopology("triangle")]
void MS_VS_TreeWindCascadeShadows(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices TreeCSVertexOut outVerts[128],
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
            uint4 d0 = nv_fol_decode_meshlet_uniform_nocull_lane0(
                meshletBuf, gid.x, numMeshlets, vertIndexTableBase);
            gs_csSub[0] = d0;
            gs_csHdr = uint4(d0.w & 0xFFFFu, d0.w >> 16, 0u, 0u);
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
            uint4 subDisp = nv_fol_decode_meshlet_packed_nocull_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, NV_CS_T0_BATCH_BUF, totalBatchedCount);
            gs_csSub[gtid] = subDisp;
            if (gtid == 0u)
            {
                uint endBatch = baseInstMeshletIdx + (1u << packShift);
                uint activeBatch = ((endBatch < totalBatchedCount) ? endBatch : totalBatchedCount) - baseInstMeshletIdx;
                gs_csHdr = uint4(activeBatch * (subDisp.w & 0xFFFFu), activeBatch * (subDisp.w >> 16), v0, p0);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();

    uint4 bcastHdr = gs_csHdr;
    bool groupActive = (bcastHdr.x != 0u) && (bcastHdr.y != 0u) &&
                       (bcastHdr.x <= 128u) && (bcastHdr.y <= 128u);
    uint emitV = groupActive ? bcastHdr.x : 0u;
    uint emitP = groupActive ? bcastHdr.y : 0u;

    NvFolMeshletDispatch disp = (NvFolMeshletDispatch)0;
    if (groupActive)
    {
        if (packShift == 0u)
        {
            disp = nv_fol_unpack_uniform_disp(gs_csSub[0], gtid, primTableBase);
        }
        else
        {
            uint localSubIdxV = gtid / bcastHdr.z;
            uint localSubIdxP = gtid / bcastHdr.w;
            disp = nv_fol_unpack_packed_sub(
                gs_csSub[localSubIdxV], gs_csSub[localSubIdxP], gtid, emitV, emitP, localSubIdxV, localSubIdxP, primTableBase);
        }
    }

    TreeCSVertexOut vOut = (TreeCSVertexOut)0;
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

    // 1. Vertex fetch (deferred uv0/col0 emission until after wind for minimal live VGPRs)
    NvFolGeomHeader geomHdr = nv_fol_load_geom_header();
    uint vIdx = nv_fol_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);

    float3 localPos = nv_fol_decode_quantized_pos(geomHdr, vIdx);
#if NV_TREE_CS_HAS_FLUTTER
    float3 localN, localT;
    float  bitanSign;
    nv_fol_decode_tangent_frame(geomHdr, vIdx, true, localN, localT, bitanSign);

    float3 vCol      = nv_fol_decode_vertex_color(geomHdr, vIdx);
    uint   branchIdx = (uint)(vCol.r * 255.0f + 0.5f);
    float  vColG     = vCol.g;
    float  vColB     = vCol.b;
#else
    float4 vCol4     = nv_fol_decode_vertex_color4(geomHdr, vIdx);
    uint   branchIdx = (uint)(vCol4.r * 255.0f + 0.5f);
#endif

    // 2. Single-frame 4-bone LBS skinning (drop skinM immediately after!)
    uint currSkinBase = nv_cs_load_curr_skin_base(table1Bytes, matIdx);
    float3 skinnedPos;
#if NV_TREE_CS_HAS_FLUTTER
    float3 effN, effT;
#endif
    {
        float4 bw;
        uint4  bi;
        nv_skin_load_vertex_weights_indices(vIdx, bw, bi);
        ByteAddressBuffer boneBuf = nv_fol_raw_srv_byteoff(table0Bytes, NV_CS_T0_BONE_BUF);
        NvSkinMat3x4 skinM = nv_skin_blend_matrix(boneBuf, currSkinBase, bw, bi);
        skinnedPos = nv_skin_transform_pos(skinM, localPos);
#if NV_TREE_CS_HAS_FLUTTER
        // Exact Oracle parity (839a4b0e.ll:1069-1105): unnormalized skinned tangent frame
        effN = nv_skin_transform_vec(skinM, localN);
        effT = nv_skin_transform_vec(skinM, localT);
#endif
    }

    // 3. Single-frame wind displacement (unified path, zero gs_csCtx!)
    ByteAddressBuffer currMatBuf    = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
    ByteAddressBuffer drawBatchBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DRAW_BATCH);
    ByteAddressBuffer speciesIdxTbl = nv_fol_raw_srv_byteoff(table0Bytes, NV_CS_T0_SPECIES_IDX);
    ByteAddressBuffer speciesLodTbl = nv_fol_raw_srv_byteoff(table0Bytes, NV_CS_T0_SPECIES_LOD);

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

    float3 windDisp = float3(0.0f, 0.0f, 0.0f);
    if (!skipWind)
    {
        RageCBV camCbvTmp = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
        float4 cR0 = currMatBuf.Load<float4>(matOff + 0u);
        float4 cR1 = currMatBuf.Load<float4>(matOff + 16u);
        float4 cR2 = currMatBuf.Load<float4>(matOff + 32u);

        float3 camOriginFrac = camCbvTmp.Load<float3>(192u);
        float4 camSec4       = camCbvTmp.Load<float4>(208u);
        uint   packedSec     = asuint(camSec4.w);
        float2 secXY         = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));
        float3 cTrans        = float3(cR0.w, cR1.w, cR2.w);
        float3 instCamRelW   = nv_fol_sector_cam_rel(cTrans, camSec4.xyz, secXY);

        uint  instSeed = nv_tree_compute_inst_seed(drawBatchBuf, useMatSeedFlag, instMeta, cTrans);
        uint3 rng      = nv_wind_lcg_mix3(instSeed);
        float rng0f = (float)rng.x;
        float rng1f = (float)rng.y;
        float rng2f = (float)rng.z * 5.96046448e-08f;

        ByteAddressBuffer branchBuf = nv_fol_raw_srv_byteoff(table1Bytes, 0u);
        uint branchBufBytes;
        branchBuf.GetDimensions(branchBufBytes);
        uint trunkIdx = (branchBufBytes / 80u) - 1u;

        ByteAddressBuffer globalTbl  = nv_fol_raw_srv_byteoff(table0Bytes, NV_CS_T0_GLOBAL_TBL);
        ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
        Texture1D<float4> curveTex   = nv_fol_tex1d_byteoff(table1Bytes, NV_TREE_T1_CURVE_TEX);
        float  lodStart    = globalTbl.Load<float>(2032u) * speciesLodTbl.Load<float>(speciesOff + 52u);
        float  lodInvRange = speciesLodTbl.Load<float>(speciesOff + 60u);
        float3 camRefPos   = mvScaleBuf.Load<float3>(84u);

        float shelter = nv_tree_eval_shelter_scale_ex(instCamRelW.xy, camOriginFrac.xy, table0Bytes, NV_CS_T0_SHELTER_TBL);
        float lodW    = nv_tree_eval_lod_weight(instCamRelW, camRefPos, lodStart, lodInvRange, curveTex);

        RageCBV matCbv = nv_fol_cbv_byteoff(table2Bytes, 0u);
        float fluidAlphaScale = matCbv.Load<float>(72u);
        float trunkLen = f16tof32(branchBuf.Load(trunkIdx * 80u) >> 16);

        float  worldWind08Mag = 0.0f;
        float3 localWind08    = float3(0.0f, 0.0f, 0.0f);
        float3 localWind10    = float3(0.0f, 0.0f, 0.0f);
        uint maxPass = (lodW < 1.0f) ? 2u : 1u;
        [loop]
        for (uint p = 0u; p < maxPass; ++p)
        {
            float  hScale  = (p == 0u) ? 0.800000012f : 1.0f;
            float3 sampleP = (instCamRelW + (hScale * trunkLen) * cR2.xyz) - camOriginFrac;
            float3 wVec    = nv_fol_eval_dynamic_wind_field_ex(
                sampleP, table0Bytes, fluidAlphaScale, false, g_s0, true, NV_WIND_T0_CASCADE_SHADOWS);
            float3 locW    = nv_tree_project_local_wind_rows(wVec, cR0.xyz, cR1.xyz, cR2.xyz);
            if (p == 0u)
            {
                worldWind08Mag = sqrt(dot(wVec, wVec));
                localWind08    = locW;
            }
            else
            {
                localWind10 = locW;
            }
        }

        ByteAddressBuffer timeCbv = nv_fol_raw_srv_byteoff(table0Bytes, NV_CS_T0_TIME_CBV);
        Texture2D<float4> gustTex = nv_fol_tex2d_byteoff(table0Bytes, NV_CS_T0_GUST_TEX);
        float currTime = timeCbv.Load<float>(1544u);

        windDisp = nv_tree_eval_branch_displacement(
            branchBuf, curveTex, gustTex,
            localPos, branchIdx, trunkIdx,
            rng0f, rng1f, rng2f,
            localWind08, localWind10,
            shelter, lodW,
            currTime, currTime);

#if NV_TREE_CS_HAS_FLUTTER
        if (vColB != 0.0f)
        {
            float4 leafWindParams = matCbv.Load<float4>(80u);
            float4 leafTBAmps     = matCbv.Load<float4>(96u);
            float3 leafNParams    = matCbv.Load<float3>(112u);

            windDisp += nv_tree_eval_leaf_flutter(
                curveTex, gustTex,
                rng0f, rng1f, vColG, vColB,
                effN, effT, bitanSign,
                worldWind08Mag, lodW, currTime * NV_FOL_INV_2PI,
                leafWindParams, leafTBAmps, leafNParams);
        }
#else
        (void)worldWind08Mag;
#endif
    }

    // 4. Load instance transform & shadow-cascade clip-space projection (!dx.precise preserved)
    RageCBV camCbv = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
    float4 cR0 = currMatBuf.Load<float4>(matOff + 0u);
    float4 cR1 = currMatBuf.Load<float4>(matOff + 16u);
    float4 cR2 = currMatBuf.Load<float4>(matOff + 32u);
    float4 camSec4   = camCbv.Load<float4>(208u);
    uint   packedSec = asuint(camSec4.w);
    float2 secXY     = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));
    float3 instCamRel = nv_fol_sector_cam_rel(float3(cR0.w, cR1.w, cR2.w), camSec4.xyz, secXY);

    float3 finalLocal = skinnedPos + windDisp;
    float3 worldPos   = finalLocal.x * cR0.xyz + finalLocal.y * cR1.xyz + finalLocal.z * cR2.xyz + instCamRel;

    precise float4 clipPos = worldPos.x * camCbv.Load<float4>(352u)
                           + worldPos.y * camCbv.Load<float4>(368u)
                           + worldPos.z * camCbv.Load<float4>(384u)
                           + camCbv.Load<float4>(400u);
    vOut.clipPos = clipPos;
    vOut.uv0     = nv_fol_decode_uv0(geomHdr, vIdx);
#if NV_TREE_CS_HAS_FLUTTER
    float instFadeOut = (float)((rawInst >> 16) & 255u) * 0.00392156886f;
    vOut.col0 = float4(nv_fol_decode_vertex_color(geomHdr, vIdx), instFadeOut);
#else
    vOut.col0 = nv_fol_decode_vertex_color4(geomHdr, vIdx);
#endif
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
