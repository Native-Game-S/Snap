// ============================================================================
// GTA VI Native PC — Clean-Room Trunk Wind Deferred Mesh Shader (Unit 7)
// ============================================================================
// Parameterized across both Trunk Deferred MS variants (exact 10-elem / 9-vec OSG1
// matching ps_deferred_trunk_wind.hlsl, ZERO leaf flutter, 1D palette LUT COLOR1):
//   - a410298d402051238645e76da533a160 (NV_TRUNK_HAS_SKINNING=0): trunk_wind static (0.597 ms veg)
//   - 728311fabccf6f6b454c72e7d7e08cdd (NV_TRUNK_HAS_SKINNING=1): trunk_wind skinned (0.473 ms veg)
//
// Register-diet & NVIDIA-safe design (F19):
//   - Zero pre-barrier gs_trunkCtx (minimal 16B gs_trunkHdr + 2KB gs_trunkSub dispatch only)
//   - Single unified post-barrier path + late SetMeshOutputCounts at shader end (svoBB=1, eiBB=1)
//   - Honors Oracle prev-skip flag (defSkinOffBuf.Load(88u) & 1u) when skinned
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

groupshared uint4 gs_trunkHdr;
groupshared uint4 gs_trunkSub[128];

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
#if NV_TRUNK_HAS_SKINNING
            uint4 d0 = nv_fol_decode_meshlet_uniform_nocull_lane0(
                meshletBuf, gid.x, numMeshlets, vertIndexTableBase);
#else
            uint4 d0 = nv_fol_decode_meshlet_uniform_lane0(
                meshletBuf, gid.x, table0Bytes, drawFlags, numMeshlets, vertIndexTableBase);
#endif
            gs_trunkSub[0] = d0;
            gs_trunkHdr = uint4(d0.w & 0xFFFFu, d0.w >> 16, 0u, 0u);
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
#if NV_TRUNK_HAS_SKINNING
            uint4 subDisp = nv_fol_decode_meshlet_packed_nocull_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, 2752u, totalBatchedCount);
#else
            uint4 subDisp = nv_fol_decode_meshlet_packed_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, totalBatchedCount);
#endif
            gs_trunkSub[gtid] = subDisp;
            if (gtid == 0u)
            {
                uint endBatch = baseInstMeshletIdx + (1u << packShift);
                uint activeBatch = ((endBatch < totalBatchedCount) ? endBatch : totalBatchedCount) - baseInstMeshletIdx;
                gs_trunkHdr = uint4(activeBatch * (subDisp.w & 0xFFFFu), activeBatch * (subDisp.w >> 16), v0, p0);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();

    uint4 bcastHdr = gs_trunkHdr;
    bool groupActive = (bcastHdr.x != 0u) && (bcastHdr.y != 0u) &&
                       (bcastHdr.x <= 128u) && (bcastHdr.y <= 128u);
    uint emitV = groupActive ? bcastHdr.x : 0u;
    uint emitP = groupActive ? bcastHdr.y : 0u;

    NvFolMeshletDispatch disp = (NvFolMeshletDispatch)0;
    if (groupActive)
    {
        if (packShift == 0u)
        {
            disp = nv_fol_unpack_uniform_disp(gs_trunkSub[0], gtid, primTableBase);
        }
        else
        {
            uint localSubIdxV = gtid / bcastHdr.z;
            uint localSubIdxP = gtid / bcastHdr.w;
            disp = nv_fol_unpack_packed_sub(
                gs_trunkSub[localSubIdxV], gs_trunkSub[localSubIdxP], gtid, emitV, emitP, localSubIdxV, localSubIdxP, primTableBase);
        }
    }

    TrunkWindVertexOut vOut = (TrunkWindVertexOut)0;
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
    uint   branchIdx, palColIdx;
    {
        NvFolGeomHeader geomHdr = nv_fol_load_geom_header();
        localPos = nv_fol_decode_quantized_pos(geomHdr, vIdx);
        float3 vCol = nv_fol_decode_vertex_color(geomHdr, vIdx);
        branchIdx   = (uint)(vCol.r * 255.0f + 0.5f);
        palColIdx   = (uint)(vCol.b * 255.0f + 0.5f);
    }

    // 2. Curr skinning + compact fp16-packed world normal/tangent (only 4 VGPRs across wind loop!)
    uint4 packedNT = uint4(0u, 0u, 0u, 0u);
#if NV_TRUNK_HAS_SKINNING
    uint currSkinBase, prevSkinBase;
    nv_skin_load_base_indices(
        table1Bytes, NV_TREE_T1_DEF_SKIN_OFF, NV_TREE_T1_CURR_SKIN_IDX, NV_TREE_T1_PREV_SKIN_IDX,
        matIdx, currSkinBase, prevSkinBase);
    float3 currSkinnedPos;
    {
        ByteAddressBuffer currMatBufSk = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
        float3 currR0 = currMatBufSk.Load<float3>(matOff + 0u);
        float3 currR1 = currMatBufSk.Load<float3>(matOff + 16u);
        float3 currR2 = currMatBufSk.Load<float3>(matOff + 32u);
        NvFolGeomHeader geomHdrSk = nv_fol_load_geom_header();
        float3 localN, localT;
        float  bitanSign;
        nv_fol_decode_tangent_frame(geomHdrSk, vIdx, true, localN, localT, bitanSign);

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
        packedNT = uint4(
            f32tof16(wN.x) | (f32tof16(wN.y) << 16),
            f32tof16(wN.z) | (f32tof16(wT.x) << 16),
            f32tof16(wT.y) | (f32tof16(wT.z) << 16),
            f32tof16(bitanSign));
    }
#endif

    // 3. Determine if prev frame is needed (skinned honors defSkinOffBuf.Load(88u) & 1u)
#if NV_TRUNK_HAS_SKINNING
    bool computePrev = ((nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_DEF_SKIN_OFF).Load(88u) & 1u) != 0u);
#else
    bool computePrev = true;
#endif

    uint numFrames = computePrev ? 2u : 1u;

    // 4. Strictly sequential 1-or-2 frame [loop] (unified single path, zero gs_trunkCtx!)
    float3 currWorldPos = float3(0.0f, 0.0f, 0.0f);
    float4 prevClipOut  = float4(0.0f, 0.0f, 0.0f, 0.0f);
    [loop]
    for (uint frame = 0u; frame < numFrames; ++frame)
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

            float  shelter, lodW, dummyMag;
            float3 localWind08, localWind10;
            nv_tree_eval_single_frame_wind(
                isPrev, instCamRelW, fR0.xyz, fR1.xyz, fR2.xyz,
                camOriginFrac, camRefPos, lodStart, lodInvRange, trunkIdx,
                table0Bytes, table1Bytes, table2Bytes, g_s0,
                shelter, lodW, localWind08, localWind10, dummyMag);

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

        // Load transform AFTER wind so row0..2/instCamRel stay off VGPRs during wind!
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
            prevClipOut = float4(
                prevClip.x * 0.5f * mvScale.x,
                prevClip.y * -0.5f * mvScale.y,
                prevClip.z,
                prevClip.w);
        }
    }

    // 5. Assemble full vertex output AFTER wind loop (0 vertex-LDS spill, 1 tight emit BB!)
    {
        RageCBV camCbvOut = nv_fol_cbv_byteoff(table1Bytes, NV_TREE_T1_CAM_CBV);
        precise float4 rawClip = currWorldPos.x * camCbvOut.Load<float4>(352u)
                               + currWorldPos.y * camCbvOut.Load<float4>(368u)
                               + currWorldPos.z * camCbvOut.Load<float4>(384u)
                               + camCbvOut.Load<float4>(400u);
        vOut.posW    = currWorldPos;
        vOut.clipPos = rawClip;

        if (!computePrev)
        {
            ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_MV_SCALE);
            float2 mvScale = mvScaleBuf.Load<float2>(68u);
            prevClipOut = float4(
                rawClip.x * 0.5f * mvScale.x,
                rawClip.y * -0.5f * mvScale.y,
                rawClip.z,
                rawClip.w);
        }
        vOut.prevClip = prevClipOut;
        NvFolGeomHeader geomHdrOut = nv_fol_load_geom_header();
        vOut.uv0      = nv_fol_decode_uv0(geomHdrOut, vIdx);

        Texture1D<float4> palTex = nv_trunk_get_palette_tex(table0Bytes);
        ByteAddressBuffer currMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_TREE_T1_CURR_MAT);
        float3 currR0 = currMatBuf.Load<float3>(matOff + 0u);
        float3 currR1 = currMatBuf.Load<float3>(matOff + 16u);
        float3 currR2 = currMatBuf.Load<float3>(matOff + 32u);
        uint tintPacked = currMatBuf.Load(matOff + 52u);
        uint instMeta   = currMatBuf.Load(matOff + 60u);

        uint lutRowBase;
        float col2W;
        nv_trunk_decode_palette_row(palTex, tintPacked, lutRowBase, col2W);
        vOut.col2 = float4(
            (float)(tintPacked & 255u) * 0.00392156886f,
            (float)((tintPacked >> 8) & 255u) * 0.00392156886f,
            (float)((tintPacked >> 16) & 255u) * 0.00392156886f,
            col2W);
        vOut.instP = float4(
            (float)((rawInst >> 16) & 255u) * 0.00392156886f,
            (float)matIdx,
            (float)((instMeta >> 16) & 255u) * 0.00392156886f,
            (float)(instMeta >> 24) * 0.00392156886f);
        vOut.detScale = sqrt(dot(currR0, currR0));
        vOut.col1 = palTex.Load(int2((int)(lutRowBase + palColIdx), 0));

#if NV_TRUNK_HAS_SKINNING
        vOut.nrmW = float3(
            f16tof32(packedNT.x & 0xFFFFu),
            f16tof32(packedNT.x >> 16),
            f16tof32(packedNT.y & 0xFFFFu));
        vOut.tanW = float4(
            f16tof32(packedNT.y >> 16),
            f16tof32(packedNT.z & 0xFFFFu),
            f16tof32(packedNT.z >> 16),
            f16tof32(packedNT.w));
#else
        (void)packedNT;
        float3 localN, localT;
        float  bitanSign;
        nv_fol_decode_tangent_frame(geomHdrOut, vIdx, true, localN, localT, bitanSign);
        float3 nIn = (dot(localN, localN) < 0.100000001f) ? float3(0.0f, 0.0f, 1.0f) : localN;
        float3 wN  = nIn.x * currR0 + nIn.y * currR1 + nIn.z * currR2;
        wN *= rsqrt(dot(wN, wN));
        float3 wT  = localT.x * currR0 + localT.y * currR1 + localT.z * currR2;
        vOut.nrmW = float3(nv_trunk_q16(wN.x), nv_trunk_q16(wN.y), nv_trunk_q16(wN.z));
        vOut.tanW = float4(nv_trunk_q16(wT.x), nv_trunk_q16(wT.y), nv_trunk_q16(wT.z), nv_trunk_q16(bitanSign));
#endif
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
