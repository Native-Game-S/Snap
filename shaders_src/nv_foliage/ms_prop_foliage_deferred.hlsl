// ============================================================================
// GTA VI Native PC — Clean-Room Foliage Mesh Shader: MS_VS_PropFoliageDeferred
// ============================================================================
// Parameterized across PropFoliageDeferred variants (Unit 1 + Unit 4 skinned):
//   - NV_FOLIAGE_HAS_TANGENT   (1 = emit TEXCOORD2/3 worldT/worldB, 0 = normal-only)
//   - NV_FOLIAGE_HAS_TEXCOORD5 (1 = emit nointerpolation uint TEXCOORD5, 0 = omit)
//   - NV_FOLIAGE_HAS_SKINNING  (0 = culled MS_ dispatch, 1 = MSNC no-cull + 4-bone LBS + prev wind)
//
// Covered keys:
//   - Unit 1: f3736f057033 (HOT), b1ef3d9cc32a (+ alias bc54e20034ab), a1354373e8ed
//   - Unit 4: 623534af5b462cab53723bfbcba36814 (SKIN=1, HAS_TANGENT=1, HAS_TEXCOORD5=1)
// ============================================================================

#include "nv_foliage_common.hlsli"

#ifndef NV_FOLIAGE_HAS_TANGENT
#define NV_FOLIAGE_HAS_TANGENT 1
#endif

#ifndef NV_FOLIAGE_HAS_TEXCOORD5
#define NV_FOLIAGE_HAS_TEXCOORD5 1
#endif

#ifndef NV_FOLIAGE_HAS_SKINNING
#define NV_FOLIAGE_HAS_SKINNING 0
#endif

#if NV_FOLIAGE_HAS_SKINNING
#include "nv_foliage_skinning.hlsli"
static const uint NV_PROP_T1_DEF_SKIN_OFF  = 0u;
static const uint NV_PROP_T1_PREV_MAT      = 32u;
static const uint NV_PROP_T1_ANIM_OVR      = 64u;
static const uint NV_PROP_T1_PREV_SKIN_IDX = 96u;
static const uint NV_PROP_T1_CURR_MAT      = 128u;
static const uint NV_PROP_T1_MESHLET       = 160u;
static const uint NV_PROP_T1_MV_SCALE      = 192u;
static const uint NV_PROP_T1_CURR_SKIN_IDX = 224u;
static const uint NV_PROP_T1_INST_IDX      = 256u;
static const uint NV_PROP_T1_CULL_MASK     = 288u;
static const uint NV_PROP_T1_CAM_CBV       = 320u;

struct NvFolSkinInstanceContext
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
    uint   isCulled;

    float3 currWindDamped;
    float  currWindMag;
    float  currInstPhaseBase;
    float3 prevWindDamped;
    float  prevWindMag;
    float  prevInstPhaseBase;

    uint   currSkinBase;
    uint   prevSkinBase;
};

inline NvFolSkinInstanceContext nv_fol_eval_skin_instance_context(
    uint instIdx,
    uint table0Bytes,
    uint table1Bytes,
    SamplerState terrainSampler)
{
    NvFolSkinInstanceContext ctx;

    ByteAddressBuffer prevMatBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_PREV_MAT);
    ByteAddressBuffer animOvrBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_ANIM_OVR);
    ByteAddressBuffer currMatBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_CURR_MAT);
    ByteAddressBuffer instIdxBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_INST_IDX);
    ByteAddressBuffer cullMaskBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_CULL_MASK);
    RageCBV camCbv      = nv_fol_cbv_byteoff(table1Bytes, NV_PROP_T1_CAM_CBV);

    uint rawInst = instIdxBuf.Load(instIdx << 2);
    uint matIdx  = rawInst & 0xFFFFu;
    uint matOff  = matIdx << 6;
    ctx.instFade = (float)((rawInst >> 16) & 255u) * 0.00392156886f;

    uint cullWord = cullMaskBuf.Load((matIdx >> 5) << 2);
    ctx.isCulled  = ((cullWord & (1u << (rawInst & 31u))) != 0u) ? 1u : 0u;

    nv_skin_load_base_indices(
        table1Bytes, NV_PROP_T1_DEF_SKIN_OFF, NV_PROP_T1_CURR_SKIN_IDX, NV_PROP_T1_PREV_SKIN_IDX,
        matIdx, ctx.currSkinBase, ctx.prevSkinBase);

    float3 camOriginFrac = camCbv.Load<float3>(192u);
    float4 camSec4       = camCbv.Load<float4>(208u);
    float3 camSecOrigin  = camSec4.xyz;
    uint   packedSec     = asuint(camSec4.w);
    float2 secXY         = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));

    float4 cR0 = currMatBuf.Load<float4>(matOff + 0u);
    float4 cR1 = currMatBuf.Load<float4>(matOff + 16u);
    float4 cR2 = currMatBuf.Load<float4>(matOff + 32u);
    uint   tintPacked = currMatBuf.Load(matOff + 52u);

    float4 pR0 = prevMatBuf.Load<float4>(matOff + 0u);
    float4 pR1 = prevMatBuf.Load<float4>(matOff + 16u);
    float4 pR2 = prevMatBuf.Load<float4>(matOff + 32u);

    ctx.currRow0 = cR0.xyz;
    ctx.currRow1 = cR1.xyz;
    ctx.currRow2 = cR2.xyz;
    ctx.prevRow0 = pR0.xyz;
    ctx.prevRow1 = pR1.xyz;
    ctx.prevRow2 = pR2.xyz;

    ctx.color1Rgb = float3(
        (float)(tintPacked & 255u) * 0.00392156886f,
        (float)((tintPacked >> 8) & 255u) * 0.00392156886f,
        (float)((tintPacked >> 16) & 255u) * 0.00392156886f);
    ctx.instAlpha = ((tintPacked >> 31) != 0u)
        ? ((float)((tintPacked >> 24) & 127u) * 0.00787401572f)
        : 1.0f;

    ctx.instCamRel     = nv_fol_sector_cam_rel(float3(cR0.w, cR1.w, cR2.w), camSecOrigin, secXY);
    ctx.prevInstCamRel = nv_fol_sector_cam_rel(float3(pR0.w, pR1.w, pR2.w), camSecOrigin, secXY);

    float damp = saturate(1.0f - animOvrBuf.Load<float>(0u));
    nv_fol_eval_terrain_wind_field(
        ctx.instCamRel - camOriginFrac, table0Bytes, false, terrainSampler, damp,
        ctx.currWindDamped, ctx.currWindMag, ctx.currInstPhaseBase);
    nv_fol_eval_terrain_wind_field(
        ctx.prevInstCamRel - camOriginFrac, table0Bytes, true, terrainSampler, damp,
        ctx.prevWindDamped, ctx.prevWindMag, ctx.prevInstPhaseBase);

    return ctx;
}
#else
static const uint NV_PROP_T1_MESHLET  = 128u;
static const uint NV_PROP_T1_MV_SCALE = 160u;
static const uint NV_PROP_T1_CAM_CBV  = 256u;
#endif

SamplerState g_s0 : register(s0, space0);

// Exact OSG1 register layout matching Oracle DXIL:
//   r0: SV_Position (xyzw, noperspective)
//   r1: TEXCOORD0 (xyzw, linear)
//   r2: TEXCOORD1 (xyz, linear) + COLOR3 (w, linear)
//   r3: TEXCOORD11 (xyz, linear)
//   [if HAS_TANGENT] r4: TEXCOORD2 (xyz), r5: TEXCOORD3 (xyz)
//   r6/r4: TEXCOORD4 (xyz, linear)
//   [if HAS_TEXCOORD5] r7: TEXCOORD5 (x, nointerpolation uint)
//   r8/r7/r5: COLOR1 (xyzw, linear)
//   r9/r8/r6: TEXCOORD6 (xyzw, linear)
struct PropFoliageVertexOut
{
    float4 clipPos      : SV_Position;
    float4 uv0          : TEXCOORD0;
    float3 worldNormal  : TEXCOORD1;
    float  instFade     : COLOR3;
    float3 viewPos      : TEXCOORD11;
#if NV_FOLIAGE_HAS_TANGENT
    float3 worldTangent : TEXCOORD2;
    float3 worldBitan   : TEXCOORD3;
#endif
    float3 worldPos     : TEXCOORD4;
#if NV_FOLIAGE_HAS_TEXCOORD5
    nointerpolation uint entityFlags : TEXCOORD5;
#endif
    float4 color1       : COLOR1;
    float4 prevClipMV   : TEXCOORD6;
};

// Compact threadgroup-uniform dispatch broadcast (16B hdr + 2KB sub-meshlet table; ZERO pre-barrier ctx/tex!)
groupshared uint4 gs_propHdr;
groupshared uint4 gs_propSub[128];

[NumThreads(128, 1, 1)]
[OutputTopology("triangle")]
void MS_VS_PropFoliageDeferred(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices PropFoliageVertexOut outVerts[128],
    out indices uint3 outTris[128])
{
    uint table0Bytes = g_rage_table_base_bytes.x;
    uint table1Bytes = g_rage_table_base_bytes.y;
    uint table2Bytes = g_rage_table_base_bytes.z;
    uint drawFlags   = g_rage_inline_4.z;

    ByteAddressBuffer meshletBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_MESHLET);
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
#if NV_FOLIAGE_HAS_SKINNING
            uint4 d0 = nv_fol_decode_meshlet_uniform_nocull_lane0(
                meshletBuf, gid.x, numMeshlets, vertIndexTableBase);
#else
            uint4 d0 = nv_fol_decode_meshlet_uniform_lane0(
                meshletBuf, gid.x, table0Bytes, drawFlags, numMeshlets, vertIndexTableBase);
#endif
            gs_propSub[0] = d0;
            gs_propHdr = uint4(d0.w & 0xFFFFu, d0.w >> 16, 0u, 0u);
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
#if NV_FOLIAGE_HAS_SKINNING
            uint4 subDisp = nv_fol_decode_meshlet_packed_nocull_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, 2752u, totalBatchedCount);
#else
            uint4 subDisp = nv_fol_decode_meshlet_packed_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, totalBatchedCount);
#endif
            gs_propSub[gtid] = subDisp;
            if (gtid == 0u)
            {
                uint endBatch = baseInstMeshletIdx + (1u << packShift);
                uint activeBatch = ((endBatch < totalBatchedCount) ? endBatch : totalBatchedCount) - baseInstMeshletIdx;
                gs_propHdr = uint4(activeBatch * (subDisp.w & 0xFFFFu), activeBatch * (subDisp.w >> 16), v0, p0);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();

    uint4 bcastHdr = gs_propHdr;
    bool groupActive = (bcastHdr.x != 0u) && (bcastHdr.y != 0u) &&
                       (bcastHdr.x <= 128u) && (bcastHdr.y <= 128u);
    uint emitV = groupActive ? bcastHdr.x : 0u;
    uint emitP = groupActive ? bcastHdr.y : 0u;

    NvFolMeshletDispatch disp = (NvFolMeshletDispatch)0;
    if (groupActive)
    {
        if (packShift == 0u)
        {
            disp = nv_fol_unpack_uniform_disp(gs_propSub[0], gtid, primTableBase);
        }
        else
        {
            uint localSubIdxV = gtid / bcastHdr.z;
            uint localSubIdxP = gtid / bcastHdr.w;
            disp = nv_fol_unpack_packed_sub(
                gs_propSub[localSubIdxV], gs_propSub[localSubIdxP], gtid, emitV, emitP, localSubIdxV, localSubIdxP, primTableBase);
        }
    }

    // Unified vertex path (0 pre-barrier ctx/tex, early cull skip, 0 early return, 1 tight emit BB)
    PropFoliageVertexOut v = (PropFoliageVertexOut)0;
    if (gtid < emitV)
    {
#if NV_FOLIAGE_HAS_SKINNING
        ByteAddressBuffer instIdxBuf  = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_INST_IDX);
        ByteAddressBuffer cullMaskBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_CULL_MASK);
#else
        ByteAddressBuffer instIdxBuf  = nv_fol_raw_srv_byteoff(table1Bytes, 192u);
        ByteAddressBuffer cullMaskBuf = nv_fol_raw_srv_byteoff(table1Bytes, 224u);
#endif
        uint rawInst  = instIdxBuf.Load(disp.instIdx << 2);
        uint matIdx   = rawInst & 0xFFFFu;
        uint cullWord = cullMaskBuf.Load((matIdx >> 5) << 2);
        if ((cullWord & (1u << (rawInst & 31u))) != 0u)
        {
            v.clipPos = float4(0.0f, 0.0f, 0.0f, 1.0f);
        }
        else
        {
#if NV_FOLIAGE_HAS_SKINNING
        NvFolSkinInstanceContext ctx = nv_fol_eval_skin_instance_context(disp.instIdx, table0Bytes, table1Bytes, g_s0);
#else
        NvFolInstanceContext ctx = nv_fol_eval_instance_context(disp.instIdx, table0Bytes, table1Bytes, g_s0);
#endif
        NvFolGeomHeader   geomHdr = nv_fol_load_geom_header();
        NvFolDrawMaterial mat     = nv_fol_load_draw_material(table0Bytes, table2Bytes);
        uint vIdx = nv_fol_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);

        float3 localPos = nv_fol_decode_quantized_pos(geomHdr, vIdx);
        float3 localN, localT;
        float  bitanSign;
        nv_fol_decode_tangent_frame(geomHdr, vIdx, (NV_FOLIAGE_HAS_TANGENT != 0), localN, localT, bitanSign);

        float3 vCol      = nv_fol_decode_vertex_color(geomHdr, vIdx);
        float  col2Alpha = nv_fol_decode_col2_alpha(geomHdr, vIdx);
        float2 uv0       = nv_fol_decode_uv0(geomHdr, vIdx);

#if NV_FOLIAGE_HAS_SKINNING
        float4 boneWeights;
        uint4  boneIndices;
        nv_skin_load_vertex_weights_indices(vIdx, boneWeights, boneIndices);
        ByteAddressBuffer boneBuf = nv_fol_raw_srv_byteoff(table0Bytes, 160u);
        NvSkinMat3x4 currSkinM = nv_skin_blend_matrix(boneBuf, ctx.currSkinBase, boneWeights, boneIndices);
        NvSkinMat3x4 prevSkinM = nv_skin_blend_matrix(boneBuf, ctx.prevSkinBase, boneWeights, boneIndices);

        float3 currSkinnedPos = nv_skin_transform_pos(currSkinM, localPos);
        float3 prevSkinnedPos = nv_skin_transform_pos(prevSkinM, localPos);
        float3 outLocalN      = nv_skin_transform_dir_norm(currSkinM, localN);
        float3 outLocalT      = nv_skin_transform_dir_norm(currSkinM, localT);

        float3 currComp0, currComp1, currComp2, currCompInvLen;
        nv_skin_compose_inst_basis(
            currSkinM, ctx.currRow0, ctx.currRow1, ctx.currRow2, ctx.instCamRel,
            currComp0, currComp1, currComp2, currCompInvLen);
        float3 currPosBent;
        float  currFlutter;
        nv_fol_eval_prop_sway_core(
            localPos, vCol,
            ctx.currWindDamped, ctx.currWindMag, ctx.currInstPhaseBase, mat.gTime,
            currComp0, currComp1, currComp2, currCompInvLen,
            mat, currPosBent, currFlutter);

        float3 prevComp0, prevComp1, prevComp2, prevCompInvLen;
        nv_skin_compose_inst_basis(
            prevSkinM, ctx.prevRow0, ctx.prevRow1, ctx.prevRow2, ctx.prevInstCamRel,
            prevComp0, prevComp1, prevComp2, prevCompInvLen);
        float3 prevPosBent;
        float  prevFlutter;
        nv_fol_eval_prop_sway_core(
            localPos, vCol,
            ctx.prevWindDamped, ctx.prevWindMag, ctx.prevInstPhaseBase, mat.prevTime,
            prevComp0, prevComp1, prevComp2, prevCompInvLen,
            mat, prevPosBent, prevFlutter);

        float3 flutterAxis = float3(0.25f * localN.x * vCol.r, 0.25f * localN.y * vCol.r, 0.25f * localN.z * vCol.b);
        float3 currFinalLocal = currSkinnedPos + nv_skin_transform_vec_transpose(currSkinM, currPosBent - localPos) + flutterAxis * currFlutter;
        float3 prevFinalLocal = prevSkinnedPos + nv_skin_transform_vec_transpose(prevSkinM, prevPosBent - localPos) + flutterAxis * prevFlutter;
#else
        float3 currFinalLocal = nv_fol_apply_prop_foliage_sway(localPos, localN, vCol, ctx, mat);
        float3 prevFinalLocal = currFinalLocal;
        float3 outLocalN      = localN;
        float3 outLocalT      = localT;
#endif

        float3 currWorld = currFinalLocal.x * ctx.currRow0
                         + currFinalLocal.y * ctx.currRow1
                         + currFinalLocal.z * ctx.currRow2
                         + ctx.instCamRel;
        float3 prevWorld = prevFinalLocal.x * ctx.prevRow0
                         + prevFinalLocal.y * ctx.prevRow1
                         + prevFinalLocal.z * ctx.prevRow2
                         + ctx.prevInstCamRel;

        // Read draw-uniform camera & MV-scale CBVs at point of use (zero live-range bloat)
        RageCBV camCbv     = nv_fol_cbv_byteoff(table1Bytes, NV_PROP_T1_CAM_CBV);
        ByteAddressBuffer mvScaleBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_PROP_T1_MV_SCALE);

        // Preserve exact !dx.precise constraint on SV_Position (disproven route forbids stripping it)
        precise float4 clipPos = currWorld.x * camCbv.Load<float4>(352u)
                               + currWorld.y * camCbv.Load<float4>(368u)
                               + currWorld.z * camCbv.Load<float4>(384u)
                               + camCbv.Load<float4>(400u);
        if (ctx.isCulled != 0u)
        {
            clipPos = float4(0.0f, 0.0f, 0.0f, 1.0f);
        }

        float4 prevClip = prevWorld.x * camCbv.Load<float4>(416u)
                        + prevWorld.y * camCbv.Load<float4>(432u)
                        + prevWorld.z * camCbv.Load<float4>(448u)
                        + camCbv.Load<float4>(464u);

        float3 viewPos = currWorld.x * camCbv.Load<float3>(0u)
                       + currWorld.y * camCbv.Load<float3>(16u)
                       + currWorld.z * camCbv.Load<float3>(32u)
                       + camCbv.Load<float3>(48u);

        float2 mvScale = mvScaleBuf.Load<float2>(68u);

        float3 worldN = outLocalN.x * ctx.currRow0
                      + outLocalN.y * ctx.currRow1
                      + outLocalN.z * ctx.currRow2;

        v.clipPos     = clipPos;
        v.uv0         = float4(uv0.x, uv0.y, 1.0f, 1.0f);
        v.worldNormal = worldN;
        v.instFade    = ctx.instFade;
        v.viewPos     = viewPos;
#if NV_FOLIAGE_HAS_TANGENT
        float3 worldT = outLocalT.x * ctx.currRow0
                      + outLocalT.y * ctx.currRow1
                      + outLocalT.z * ctx.currRow2;
        v.worldTangent = worldT;
        v.worldBitan   = cross(worldT, worldN) * bitanSign;
#endif
        v.worldPos    = currWorld;
#if NV_FOLIAGE_HAS_TEXCOORD5
        v.entityFlags = 0u;
#endif
        v.color1      = float4(ctx.color1Rgb, ctx.instAlpha * col2Alpha);
        v.prevClipMV  = float4(
            prevClip.x * 0.5f * mvScale.x,
            prevClip.y * -0.5f * mvScale.y,
            prevClip.z,
            prevClip.w);
        } // not culled
    }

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
        outVerts[gtid] = v;
    }
}
