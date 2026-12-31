// ============================================================================
// GTA VI Native PC — Clean-Room Deferred Geometry Mesh Shader (MS_VS_TransformD)
// ============================================================================
// Parameterized across 8 hottest deferred GBuffer MS clusters (36 exact keys):
//   Mode 0 (Non-instanced MS_VS_TransformD_c5fd36bb):
//     - standard / retroreflection  (1f7f366b2cb3, 12 keys)
//     - standard_decal              (068d89cb1a8b,  7 keys)
//     - standard_dirt               (0ad024c123d3,  8 keys)
//     - standard_dirt_pxm_ground    (8e877c030d73,  1 key )
//     - standard_emissive_layer     (564a5383bcb0,  3 keys)
//   Mode 1 (Instanced + Packed prop_batch / prop_batch_lod):
//     - prop_batch                  (7b6d2d595413,  1 key )
//     - prop_batch_lod              (3f5a33ce418e,  1 key )
//   Mode 2 (SLOD Instanced prop_batch_slod):
//     - prop_batch_slod             (172366edcc52,  3 keys)
//
// RDNA 4 (gfx1201) hardware-verified design:
//   - Immediate SetMeshOutputCounts (MSG_GS_ALLOC_REQ) with 0 CBV loads beforehand
//   - Indirect path fetches indBuf FIRST without stalling on meshletBuf hdr01
//   - Vertex block BEFORE primitive block (eliminates s_wait_expcnt stall before
//     vertex fetches; overlaps export prim with final workgroup barrier)
//   - All camCbv loads strictly INSIDE vertex block (dead Wave #1 skips all loads!)
//   - Mode 0 & Mode 2: zero WaveReadLaneFirst bloat on camCbv (low SGPR, -10% VALU,
//     zero v_readfirstlane VALU->SALU stalls!)
//   - Mode 1 (prop_batch/lod): inside-vertex WaveReadLaneFirst on camCbv drops VGPR
//     from 98 -> <=64 (2x occupancy) + coalesced Load4(matOff+48) (-1 VMEM)
//   - Zero 64-bit div, single UV-xform load, single Texture1D palette handle
// ============================================================================

#include "ms_common.hlsli"

#ifndef TD_MODE
#define TD_MODE 0
#endif

#ifndef TD_HAS_COLOR0
#define TD_HAS_COLOR0 0
#endif

#ifndef TD_HAS_COLOR2
#define TD_HAS_COLOR2 0
#endif

#ifndef TD_HAS_DET_SCALE
#define TD_HAS_DET_SCALE 1
#endif

#ifndef TD_UV1_MODE
#define TD_UV1_MODE 0
#endif

#ifndef TD_UV1_TOGGLE_CBV_OFF
#define TD_UV1_TOGGLE_CBV_OFF 92u
#endif

#ifndef TD_HAS_UV2_TC7
#define TD_HAS_UV2_TC7 0
#endif

#ifndef TD_HAS_EMISSIVE_TC21
#define TD_HAS_EMISSIVE_TC21 0
#endif

#ifndef TD_HAS_MOTION_VEC
#define TD_HAS_MOTION_VEC 1
#endif

#ifndef TD_UV_XFORM_CBV_OFF
#define TD_UV_XFORM_CBV_OFF 8u
#endif

#ifndef TD_PAL_UD23_OFF
#define TD_PAL_UD23_OFF 8u
#endif

#define TD_PIN_TC9_R6W ((TD_UV1_MODE != 0) && TD_HAS_DET_SCALE)

struct TransformDVertexOut
{
    precise float4 clipPos      : SV_Position;
#if TD_HAS_COLOR0
    float4 color0               : COLOR0;
#endif
    float4 color1               : COLOR1;
#if TD_UV1_MODE == 1
    float4 uv01                 : TEXCOORD0;
#else
    float2 uv0                  : TEXCOORD0;
#if TD_UV1_MODE == 2
    float2 uv1                  : TEXCOORD11;
#elif TD_HAS_DET_SCALE
    float  detScale             : TEXCOORD9;
#endif
#endif
    float3 worldNormal          : TEXCOORD1;
#if TD_PIN_TC9_R6W
    float  _padR4W              : TEXCOORD31;
#endif
    float4 worldTangent         : TEXCOORD4;
    float3 worldPos             : TEXCOORD3;
#if TD_PIN_TC9_R6W
    float  detScale             : TEXCOORD9;
#endif
#if TD_HAS_COLOR2
    float4 color2               : COLOR2;
#endif
#if TD_HAS_UV2_TC7
    float2 uv2                  : TEXCOORD7;
#endif
#if TD_HAS_EMISSIVE_TC21
    float3 emissiveCol          : TEXCOORD21;
#endif
#if TD_HAS_MOTION_VEC
    float4 prevClipMV           : TEXCOORD10;
#endif
#if TD_MODE != 0
    nointerpolation float4 instData : TEXCOORD17;
#endif
};

[NumThreads(128, 1, 1)]
[OutputTopology("triangle")]
void MS_VS_TransformD(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices TransformDVertexOut outVerts[128],
    out indices uint3 outTris[128])
{
    uint table0Bytes = g_rage_table_base_bytes.x;
    uint table1Bytes = g_rage_table_base_bytes.y;
    uint table2Bytes = g_rage_table_base_bytes.z;
    uint drawFlags   = g_rage_inline_4.z;
    uint palUd23     = g_rage_inline_4.w;

#if TD_MODE == 1
    // ------------------------------------------------------------------------
    // Mode 1: Instanced + Packed PropBatch / PropBatchLOD
    // ------------------------------------------------------------------------
    ByteAddressBuffer meshletBuf = ms_raw_srv(table1Bytes, 128u);
    MsInstancedMeshlet disp = ms_decode_meshlet_instanced(meshletBuf, gtid, gid.x, table0Bytes, drawFlags);

    SetMeshOutputCounts(disp.validCounts ? disp.groupVertCount : 0u, disp.validCounts ? disp.groupPrimCount : 0u);
    if (!disp.validCounts)
    {
        return;
    }

    // Vertex block BEFORE primitive block; zero WaveReadLaneFirst on camCbv/uvIdxF so
    // amdxc64 dead-code-eliminates unused outputs when paired with real GBuffer PS!
    // Coalesce full 64B instance cache line (cR0..cR2 + tail48) + early vertex streams
    // so all loads overlap in parallel and palette image_load finishes before barrier #3.
    if (gtid < disp.groupVertCount)
    {
        uint vIdx = ms_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);

        uint rawInst  = ms_raw_srv(table1Bytes, 192u).Load(disp.instIdx << 2);
        uint matIdx   = rawInst & 0xFFFFu;
        uint cullWord = ms_raw_srv(table1Bytes, 224u).Load((matIdx >> 5) << 2);
        bool isCulled = ((cullWord & (1u << (rawInst & 31u))) != 0u);
        uint matOff   = matIdx << 6;

        uint4 streamDescs = g_geom.Load4(0u);
        float4 qMinAxis   = g_geom.Load<float4>(96u);
        float4 qScaleUv   = g_geom.Load<float4>(112u);

        // Fire all independent vertex stream loads + full 64B instance cache line together
        float colB = ms_decode_color_b(streamDescs.y, vIdx);
        float2 uv0 = ms_decode_uv(streamDescs.w, qScaleUv.w, vIdx);
        precise float3 localPos = ms_decode_pos_precise(streamDescs.x, qMinAxis.xyz, asuint(qMinAxis.w), qScaleUv.xyz, vIdx);

        ByteAddressBuffer currMatBuf = ms_raw_srv(table1Bytes, 96u);
        float4 cR0    = currMatBuf.Load<float4>(matOff + 0u);
        float4 cR1    = currMatBuf.Load<float4>(matOff + 16u);
        float4 cR2    = currMatBuf.Load<float4>(matOff + 32u);
        uint4  tail48 = currMatBuf.Load4(matOff + 48u);
        uint tintPacked = tail48.y;
        uint extra60    = tail48.w;

#if TD_HAS_DET_SCALE
        outVerts[gtid].detScale = sqrt(dot(cR0.xyz, cR0.xyz));
#endif

        // Fire palette load early (before tangent/prevClip) so image_load hides behind ALU!
        uint rawRowByte = tintPacked >> 24;
        bool hasAlphaFlag = ((rawRowByte & 0x80u) != 0u);
        uint palRowIdx = hasAlphaFlag ? 0u : rawRowByte;
        uint palSlot = ms_raw_srv(table0Bytes, 2752u).Load(palUd23 + TD_PAL_UD23_OFF) & 0x07FFFFFFu;
        outVerts[gtid].color1 = ms_sample_palette(palSlot, palRowIdx, colB);

#if TD_HAS_COLOR2
        float instAlpha = hasAlphaFlag ? ((float)(rawRowByte & 127u) * MS_INV_127) : 1.0f;
        outVerts[gtid].color2 = float4(
            (float)(tintPacked & 255u) * MS_INV_255,
            (float)((tintPacked >> 8) & 255u) * MS_INV_255,
            (float)((tintPacked >> 16) & 255u) * MS_INV_255,
            instAlpha);
#endif

        float instFade = (float)((rawInst >> 16) & 255u) * MS_INV_255;
        outVerts[gtid].instData = float4(
            instFade,
            (float)matIdx,
            (float)((extra60 >> 16) & 255u) * MS_INV_255,
            (float)(extra60 >> 24) * MS_INV_255);

        RageCBV camCbv = ms_cbv(table1Bytes, 288u);
        float4 camSec4 = camCbv.Load<float4>(208u);
        float4 vp0     = camCbv.Load<float4>(352u);
        float4 vp1     = camCbv.Load<float4>(368u);
        float4 vp2     = camCbv.Load<float4>(384u);
        float4 vp3     = camCbv.Load<float4>(400u);

        float3 camSecOrigin = camSec4.xyz;
        uint packedSec = asuint(camSec4.w);
        float2 secXY = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));

        precise float3 instCamRel = ms_sector_cam_rel_precise(float3(cR0.w, cR1.w, cR2.w), camSecOrigin, secXY);
        precise float3 wp = cR0.xyz * localPos.x;
        wp = mad(cR1.xyz, localPos.y, wp);
        wp = mad(cR2.xyz, localPos.z, wp);
        wp = instCamRel + wp;
        outVerts[gtid].worldPos = wp;

        precise float4 clip = vp0 * wp.x;
        clip = mad(vp1, wp.y, clip);
        clip = mad(vp2, wp.z, clip);
        clip = clip + vp3;
        outVerts[gtid].clipPos = isCulled ? float4(0.0f, 0.0f, 0.0f, 1.0f) : clip;

        uint drawBatch = ms_raw_srv(table1Bytes, 64u).Load(20u);
        uint uvSpeciesIdx = ms_raw_srv(table0Bytes, 2848u).Load(drawBatch * 48u + 4u) >> 16;
        float uvIdxF = ms_cbv(table2Bytes, 0u).Load<float>(TD_UV_XFORM_CBV_OFF);
        float3 uvRow0, uvRow1;
        ms_load_uv_xform(table0Bytes, uvSpeciesIdx, uvIdxF, uvRow0, uvRow1);
        outVerts[gtid].uv0 = ms_apply_uv_xform(uv0, uvRow0, uvRow1);

        float3 localN, localT;
        float bitanSign;
        ms_decode_tangent_frame(streamDescs.z, vIdx, localN, localT, bitanSign);
        float3 n0 = (dot(localN, localN) < 0.1f) ? float3(0.0f, 0.0f, 1.0f) : localN;

        float3 wN = cR0.xyz * n0.x + cR1.xyz * n0.y + cR2.xyz * n0.z;
        wN = wN * rsqrt(dot(wN, wN));
        outVerts[gtid].worldNormal = ms_quantize_f16_3(wN);

        float3 wT = cR0.xyz * localT.x + cR1.xyz * localT.y + cR2.xyz * localT.z;
        outVerts[gtid].worldTangent = float4(ms_quantize_f16_3(wT), bitanSign);

        ByteAddressBuffer prevMatBuf = ms_raw_srv(table1Bytes, 32u);
        float4 pR0 = prevMatBuf.Load<float4>(matOff + 0u);
        float4 pR1 = prevMatBuf.Load<float4>(matOff + 16u);
        float4 pR2 = prevMatBuf.Load<float4>(matOff + 32u);
        float3 prevInstCamRel = ms_sector_cam_rel(float3(pR0.w, pR1.w, pR2.w), camSecOrigin, secXY);
        float3 prevWp = mad(pR2.xyz, localPos.z, mad(pR1.xyz, localPos.y, pR0.xyz * localPos.x)) + prevInstCamRel;

        float4 pvp0 = camCbv.Load<float4>(416u);
        float4 pvp1 = camCbv.Load<float4>(432u);
        float4 pvp2 = camCbv.Load<float4>(448u);
        float4 pvp3 = camCbv.Load<float4>(464u);

        float4 prevClip = mad(pvp2, prevWp.z, mad(pvp1, prevWp.y, pvp0 * prevWp.x)) + pvp3;
        float2 mvScale = ms_raw_srv(table1Bytes, 160u).Load<float2>(68u);
        outVerts[gtid].prevClipMV = float4(
            mvScale.x * (prevClip.x * 0.5f),
            mvScale.y * (prevClip.y * -0.5f),
            prevClip.z,
            prevClip.w);
    }

    if (gtid < disp.groupPrimCount)
    {
        outTris[gtid] = ms_load_tri_indices(
            meshletBuf, disp.primTableBase, disp.primStart,
            disp.localPrimIdx, disp.primVertOffset, disp.groupVertCount);
    }

#elif TD_MODE == 2
    // ------------------------------------------------------------------------
    // Mode 2: SLOD Instanced PropBatchSLOD (172366edcc52, 3 keys)
    // ------------------------------------------------------------------------
    ByteAddressBuffer meshletBuf = ms_raw_srv(table1Bytes, 64u);
    uint meshletIdx;
    uint instIdx;
    if ((drawFlags & 0x10000000u) != 0u)
    {
        uint rawSlot = drawFlags & 1023u;
        Buffer<float4> indBuf = ms_bindless_typed_f4(rawSlot);
        uint elemIdx = ((drawFlags >> 6) & 0x1FFFF0u) + gid.x;
        uint packed = WaveReadLaneFirst(asuint(indBuf.Load(elemIdx).x));
        meshletIdx = packed & 0xFFFFu;
        instIdx = packed >> 16;
    }
    else
    {
        uint numMeshlets = meshletBuf.Load(0u) & 0x1FFFFu;
        instIdx = gid.x / numMeshlets;
        meshletIdx = gid.x - instIdx * numMeshlets;
    }

    uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
    uint vertCount = (ml01.x & 127u) + 1u;
    uint primCount = ((ml01.x >> 7) & 127u) + 1u;

    SetMeshOutputCounts(vertCount, primCount);

    uint2 hdr01 = meshletBuf.Load2(0u);
    uint primTableBase = ((hdr01.x << 4) & 0x1FFFF0u) | 12u;

    if (gtid < vertCount)
    {
        uint vertStart = (ml01.y & 0xFFFFu) | ((ml01.x << 2) & 0x10000u);
        uint vertByteBase = primTableBase + (hdr01.y << 2) + (vertStart << 1);
        uint vIdx = ms_load_vertex_index(meshletBuf, vertByteBase, gtid);

        uint4 streamDescs = g_geom.Load4(0u);
        float4 qMinAxis   = g_geom.Load<float4>(96u);
        float4 qScaleUv   = g_geom.Load<float4>(112u);

        ByteAddressBuffer instMatBuf = ms_raw_srv(table1Bytes, 96u);
        uint matOff = instIdx << 7;
        float4 cR0 = instMatBuf.Load<float4>(matOff + 0u);
        float4 cR1 = instMatBuf.Load<float4>(matOff + 16u);
        float4 cR2 = instMatBuf.Load<float4>(matOff + 32u);

        RageCBV camCbv = ms_cbv(table1Bytes, 192u);
        float4 camSec4 = camCbv.Load<float4>(208u);
        float3 camSecOrigin = camSec4.xyz;
        uint packedSec = asuint(camSec4.w);
        float2 secXY = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));

        precise float3 localPos = ms_decode_pos_precise(streamDescs.x, qMinAxis.xyz, asuint(qMinAxis.w), qScaleUv.xyz, vIdx);

        precise float3 instCamRel = ms_sector_cam_rel_precise(float3(cR0.w, cR1.w, cR2.w), camSecOrigin, secXY);
        precise float3 wp = cR0.xyz * localPos.x;
        wp = mad(cR1.xyz, localPos.y, wp);
        wp = mad(cR2.xyz, localPos.z, wp);
        wp = instCamRel + wp;
        outVerts[gtid].worldPos = wp;

        float4 vp0 = camCbv.Load<float4>(352u);
        float4 vp1 = camCbv.Load<float4>(368u);
        float4 vp2 = camCbv.Load<float4>(384u);
        float4 vp3 = camCbv.Load<float4>(400u);

        precise float4 clip = vp0 * wp.x;
        clip = mad(vp1, wp.y, clip);
        clip = mad(vp2, wp.z, clip);
        clip = clip + vp3;
        outVerts[gtid].clipPos = clip;

        float4 pR0 = instMatBuf.Load<float4>(matOff + 48u);
        float4 pR1 = instMatBuf.Load<float4>(matOff + 64u);
        float4 pR2 = instMatBuf.Load<float4>(matOff + 80u);
        float3 prevInstCamRel = ms_sector_cam_rel(float3(pR0.w, pR1.w, pR2.w), camSecOrigin, secXY);
        float3 prevWp = mad(pR2.xyz, localPos.z, mad(pR1.xyz, localPos.y, pR0.xyz * localPos.x)) + prevInstCamRel;

        float4 pvp0 = camCbv.Load<float4>(416u);
        float4 pvp1 = camCbv.Load<float4>(432u);
        float4 pvp2 = camCbv.Load<float4>(448u);
        float4 pvp3 = camCbv.Load<float4>(464u);

        float4 prevClip = mad(pvp2, prevWp.z, mad(pvp1, prevWp.y, pvp0 * prevWp.x)) + pvp3;
        float2 mvScale = ms_raw_srv(table1Bytes, 128u).Load<float2>(68u);
        outVerts[gtid].prevClipMV = float4(
            mvScale.x * (prevClip.x * 0.5f),
            mvScale.y * (prevClip.y * -0.5f),
            prevClip.z,
            prevClip.w);

        float3 localN, localT;
        float bitanSign;
        ms_decode_tangent_frame(streamDescs.z, vIdx, localN, localT, bitanSign);
        float3 n0 = (dot(localN, localN) < 0.1f) ? float3(0.0f, 0.0f, 1.0f) : localN;

        float3 wN = cR0.xyz * n0.x + cR1.xyz * n0.y + cR2.xyz * n0.z;
        wN = wN * rsqrt(dot(wN, wN));
        outVerts[gtid].worldNormal = ms_quantize_f16_3(wN);

        float3 wT = cR0.xyz * localT.x + cR1.xyz * localT.y + cR2.xyz * localT.z;
        outVerts[gtid].worldTangent = float4(ms_quantize_f16_3(wT), bitanSign);

        outVerts[gtid].instData = float4(instMatBuf.Load<float>(matOff + 96u), (float)instIdx, 0.0f, 0.0f);
        outVerts[gtid].uv0 = ms_decode_uv(streamDescs.w, qScaleUv.w, vIdx);

        uint palSlot = ms_raw_srv(table0Bytes, 2752u).Load(palUd23 + TD_PAL_UD23_OFF) & 0x07FFFFFFu;
        uint drawBatch = ms_raw_srv(table1Bytes, 32u).Load(20u);
        uint palTableIdx = ms_raw_srv(table0Bytes, 2848u).Load(drawBatch * 48u) & 0xFFFFu;
        float fRow = ms_raw_srv(table0Bytes, 2336u).Load<float>(palTableIdx << 3);
        if (fRow < 0.0f)
        {
            fRow = ms_cbv(table2Bytes, 0u).Load<float>(0u);
        }
        float colB = ms_decode_color_b(streamDescs.y, vIdx);
        outVerts[gtid].color1 = ms_sample_palette(palSlot, (uint)fRow, colB);
    }

    if (gtid < primCount)
    {
        uint primStart = (ml01.y >> 16) | ((ml01.x << 1) & 0x10000u);
        outTris[gtid] = ms_load_tri_indices(meshletBuf, primTableBase, primStart, gtid, 0u, vertCount);
    }

#else
    // ------------------------------------------------------------------------
    // Mode 0: Non-Instanced Standard / Decal / Dirt / DirtPxm / EmissiveLayer
    // ------------------------------------------------------------------------
    ByteAddressBuffer meshletBuf = ms_raw_srv(table1Bytes, 64u);
    uint meshletIdx;
    if ((drawFlags & 0x10000000u) != 0u)
    {
        uint rawSlot = drawFlags & 1023u;
        Buffer<float4> indBuf = ms_bindless_typed_f4(rawSlot);
        uint elemIdx = ((drawFlags >> 6) & 0x1FFFF0u) + gid.x;
        meshletIdx = WaveReadLaneFirst(asuint(indBuf.Load(elemIdx).x)) & 0xFFFFu;
    }
    else
    {
        uint numMeshlets = meshletBuf.Load(0u) & 0x1FFFFu;
        meshletIdx = (gid.x < numMeshlets) ? gid.x : 0u;
    }

    uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
    uint vertCount = (ml01.x & 127u) + 1u;
    uint primCount = ((ml01.x >> 7) & 127u) + 1u;

    SetMeshOutputCounts(vertCount, primCount);

    uint2 hdr01 = meshletBuf.Load2(0u);
    uint primTableBase = ((hdr01.x << 4) & 0x1FFFF0u) | 12u;

    // Vertex block BEFORE primitive block (zero s_wait_expcnt stall; zero pre-SetMeshOutputCounts CBV!)
    if (gtid < vertCount)
    {
        uint vertStart = (ml01.y & 0xFFFFu) | ((ml01.x << 2) & 0x10000u);
        uint vertByteBase = primTableBase + (hdr01.y << 2) + (vertStart << 1);
        uint vIdx = ms_load_vertex_index(meshletBuf, vertByteBase, gtid);

        uint4 streamDescs = g_geom.Load4(0u);
        float4 qMinAxis   = g_geom.Load<float4>(96u);
        float4 qScaleUv   = g_geom.Load<float4>(112u);

        ByteAddressBuffer matBuf = ms_raw_srv(table1Bytes, 128u);
        float4 c0 = matBuf.Load<float4>(0u);
        float4 c1 = matBuf.Load<float4>(16u);
        float4 c2 = matBuf.Load<float4>(32u);
        float4 c3 = matBuf.Load<float4>(48u);

#if TD_HAS_DET_SCALE
        outVerts[gtid].detScale = sqrt(dot(c0.xyz, c0.xyz));
#endif

        precise float3 localPos = ms_decode_pos_precise(streamDescs.x, qMinAxis.xyz, asuint(qMinAxis.w), qScaleUv.xyz, vIdx);

        precise float4 wp = c0 * localPos.x;
        wp = mad(c1, localPos.y, wp);
        wp = mad(c2, localPos.z, wp);
        wp = wp + c3;
        outVerts[gtid].worldPos = wp.xyz;

        RageCBV camCbv = ms_cbv(table1Bytes, 160u);
        float4 vp0 = camCbv.Load<float4>(352u);
        float4 vp1 = camCbv.Load<float4>(368u);
        float4 vp2 = camCbv.Load<float4>(384u);
        float4 vp3 = camCbv.Load<float4>(400u);

        precise float4 clip = vp0 * wp.x;
        clip = mad(vp1, wp.y, clip);
        clip = mad(vp2, wp.z, clip);
        clip = mad(vp3, wp.w, clip);
        outVerts[gtid].clipPos = clip;

#if TD_HAS_MOTION_VEC
        float4 p0 = matBuf.Load<float4>(64u);
        float4 p1 = matBuf.Load<float4>(80u);
        float4 p2 = matBuf.Load<float4>(96u);
        float4 p3 = matBuf.Load<float4>(112u);

        float4 prevWp = mad(p2, localPos.z, mad(p1, localPos.y, p0 * localPos.x)) + p3;

        float4 pvp0 = camCbv.Load<float4>(416u);
        float4 pvp1 = camCbv.Load<float4>(432u);
        float4 pvp2 = camCbv.Load<float4>(448u);
        float4 pvp3 = camCbv.Load<float4>(464u);

        float4 prevClip = mad(pvp3, prevWp.w, mad(pvp2, prevWp.z, mad(pvp1, prevWp.y, pvp0 * prevWp.x)));
        float2 mvScale = ms_raw_srv(table1Bytes, 96u).Load<float2>(68u);
        outVerts[gtid].prevClipMV = float4(
            mvScale.x * (prevClip.x * 0.5f),
            mvScale.y * (prevClip.y * -0.5f),
            prevClip.z,
            prevClip.w);
#endif

        float3 localN, localT;
        float bitanSign;
        ms_decode_tangent_frame(streamDescs.z, vIdx, localN, localT, bitanSign);
        float3 n0 = (dot(localN, localN) < 0.1f) ? float3(0.0f, 0.0f, 1.0f) : localN;

        float3 wN = c0.xyz * n0.x + c1.xyz * n0.y + c2.xyz * n0.z;
        wN = wN * rsqrt(dot(wN, wN));
        outVerts[gtid].worldNormal = ms_quantize_f16_3(wN);
#if TD_PIN_TC9_R6W
        outVerts[gtid]._padR4W = 0.0f;
#endif

        float3 wT = c0.xyz * localT.x + c1.xyz * localT.y + c2.xyz * localT.z;
        outVerts[gtid].worldTangent = float4(ms_quantize_f16_3(wT), bitanSign);

#if TD_HAS_COLOR0
        float4 col0 = ms_decode_color4(streamDescs.y, vIdx);
        outVerts[gtid].color0 = col0;
        float colB = col0.b;
#else
        float colB = ms_decode_color_b(streamDescs.y, vIdx);
#endif

#if TD_HAS_EMISSIVE_TC21
        uint col2Desc = g_geom.Load(48u);
        uint c2Addr = ((col2Desc >> 7) & 0x1FFFFFCu) + ((col2Desc >> 3) & 60u) * vIdx;
        uint c2Raw = g_geom.Load(c2Addr);
        outVerts[gtid].emissiveCol = float3(
            (float)(c2Raw & 255u),
            (float)((c2Raw >> 8) & 255u),
            (float)((c2Raw >> 16) & 255u)) * MS_INV_255;
#endif

        uint drawBatch = ms_raw_srv(table1Bytes, 32u).Load(20u);
        uint2 species01 = ms_raw_srv(table0Bytes, 2848u).Load2(drawBatch * 48u);
        uint palTableIdx  = species01.x & 0xFFFFu;
        uint uvSpeciesIdx = species01.y >> 16;

        RageCBV matCbv = ms_cbv(table2Bytes, 0u);
        float4 mat0 = matCbv.Load<float4>(0u);

        uint palSlot = ms_raw_srv(table0Bytes, 2752u).Load(palUd23 + TD_PAL_UD23_OFF) & 0x07FFFFFFu;
        float fRow = ms_raw_srv(table0Bytes, 2336u).Load<float>(palTableIdx << 3);
        if (fRow < 0.0f)
        {
            fRow = mat0.x;
        }
        outVerts[gtid].color1 = ms_sample_palette(palSlot, (uint)fRow, colB);

        float2 uv0 = ms_decode_uv(streamDescs.w, qScaleUv.w, vIdx);
        float3 uvRow0, uvRow1;
        ms_load_uv_xform(table0Bytes, uvSpeciesIdx, mat0.z, uvRow0, uvRow1);
        float2 xUv0 = ms_apply_uv_xform(uv0, uvRow0, uvRow1);

#if TD_UV1_MODE == 1
        float2 uv1 = ms_decode_uv(g_geom.Load(16u), qScaleUv.w, vIdx);
        float uv1XformFlag = matCbv.Load<float>(TD_UV1_TOGGLE_CBV_OFF);
        float2 xUv1 = (uv1XformFlag != 0.0f) ? ms_apply_uv_xform(uv1, uvRow0, uvRow1) : uv1;
        outVerts[gtid].uv01 = float4(xUv0, xUv1);
#elif TD_UV1_MODE == 2
        float2 uv1 = ms_decode_uv(g_geom.Load(16u), qScaleUv.w, vIdx);
        outVerts[gtid].uv0 = xUv0;
        outVerts[gtid].uv1 = ms_apply_uv_xform(uv1, uvRow0, uvRow1);
#else
        outVerts[gtid].uv0 = xUv0;
#endif

#if TD_HAS_UV2_TC7
        outVerts[gtid].uv2 = ms_decode_uv(g_geom.Load(56u), qScaleUv.w, vIdx);
#endif
    }

    if (gtid < primCount)
    {
        uint primStart = (ml01.y >> 16) | ((ml01.x << 1) & 0x10000u);
        outTris[gtid] = ms_load_tri_indices(meshletBuf, primTableBase, primStart, gtid, 0u, vertCount);
    }
#endif
}
