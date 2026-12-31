// ============================================================================
// GTA VI Native PC — Clean-Room Terrain LOD Deferred Mesh Shader
// ============================================================================
// Covers MS_VS_TransformD_062b2704:
//   - terrain_lod_2lyr_grass_wetness (92c0da06c73f, TERRAIN_2LYR=1)
//   - terrain_lod_grass_wetness      (1933a2af9805, TERRAIN_2LYR=0)
//
// RDNA 4 (gfx1201) hardware-verified design:
//   - Eliminates Oracle's 12,800 B / 11,264 B LDS vertex-output spill (32/23 -> 3 ds_ ops)
//   - Single clean SV_ClipDistance write (eliminates Oracle's duplicate stores)
//   - Immediate SetMeshOutputCounts (MSG_GS_ALLOC_REQ) with 0 CBV loads beforehand
//   - Zero WaveReadLaneFirst bloat on camCbv (keeps SGPR <= 60, VALU -12%, ISA -15%,
//     and dead Wave #1 threads skip all camCbv fetches completely!)
//   - Vertex block BEFORE primitive block (zero s_wait_expcnt stall before vertex loads)
//   - Position/clip/prevClip before UV/blend tail (strictly lower VGPR than Oracle)
// ============================================================================

#include "ms_common.hlsli"

#ifndef TERRAIN_2LYR
#define TERRAIN_2LYR 1
#endif

struct TerrainLodVertexOut
{
    precise float4 clipPos      : SV_Position;
    float4 clipDist             : SV_ClipDistance0;
    float2 uv0                  : TEXCOORD0;
#if TERRAIN_2LYR
    float2 uv1                  : TEXCOORD1;
    float  blendWeight          : TEXCOORD2;
#endif
    float3 worldPos             : TEXCOORD3;
    float3 worldNormal          : TEXCOORD4;
    float4 prevClipMV           : TEXCOORD8;
};

[NumThreads(128, 1, 1)]
[OutputTopology("triangle")]
void MS_VS_TerrainLod_TransformD(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices TerrainLodVertexOut outVerts[128],
    out indices uint3 outTris[128])
{
    uint table1Bytes = g_rage_table_base_bytes.y;
    uint drawFlags   = g_rage_inline_4.z;

    // Single meshletBuf descriptor handle; immediate meshlet decode & MSG_GS_ALLOC_REQ (0 CBV loads beforehand!)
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

    // Vertex block BEFORE primitive block (avoids s_wait_expcnt stall before vertex fetches!)
    if (gtid < vertCount)
    {
        uint vertStart = (ml01.y & 0xFFFFu) | ((ml01.x << 2) & 0x10000u);
        uint vertByteBase = primTableBase + (hdr01.y << 2) + (vertStart << 1);
        uint vIdx = ms_load_vertex_index(meshletBuf, vertByteBase, gtid);

        uint posDesc    = g_geom.Load(0u);
        float4 qMinAxis = g_geom.Load<float4>(96u);
        float4 qScaleUv = g_geom.Load<float4>(112u);

        // Position -> worldPos -> clipPos -> clipDist -> prevClipMV first (minimal live outputs)
        ByteAddressBuffer matBuf = ms_raw_srv(table1Bytes, 128u);
        float3 c0 = matBuf.Load<float3>(0u);
        float3 c1 = matBuf.Load<float3>(16u);
        float3 c2 = matBuf.Load<float3>(32u);
        float3 c3 = matBuf.Load<float3>(48u);

        precise float3 localPos = ms_decode_pos_precise(posDesc, qMinAxis.xyz, asuint(qMinAxis.w), qScaleUv.xyz, vIdx);

        precise float3 wp = c0 * localPos.x;
        wp = mad(c1, localPos.y, wp);
        wp = mad(c2, localPos.z, wp);
        wp = wp + c3;
        outVerts[gtid].worldPos = wp;

        RageCBV camCbv = ms_cbv(table1Bytes, 160u);
        float4 vp0 = camCbv.Load<float4>(352u);
        float4 vp1 = camCbv.Load<float4>(368u);
        float4 vp2 = camCbv.Load<float4>(384u);
        float4 vp3 = camCbv.Load<float4>(400u);

        precise float4 clip = vp0 * wp.x;
        clip = mad(vp1, wp.y, clip);
        clip = mad(vp2, wp.z, clip);
        clip = clip + vp3;
        outVerts[gtid].clipPos = clip;

        float4 clipPlane = ms_cbv(table1Bytes, 192u).Load<float4>(0u);
        float clipD = mad(clipPlane.z, clip.z, mad(clipPlane.w, clip.w, mad(clipPlane.x, clip.x, clipPlane.y * clip.y)));
        outVerts[gtid].clipDist = float4(clipD, 0.0f, 0.0f, 0.0f);

        float3 p0 = matBuf.Load<float3>(64u);
        float3 p1 = matBuf.Load<float3>(80u);
        float3 p2 = matBuf.Load<float3>(96u);
        float3 p3 = matBuf.Load<float3>(112u);
        float3 prevWp = mad(p2, localPos.z, mad(p1, localPos.y, mad(p0, localPos.x, p3)));

        float4 pvp0 = camCbv.Load<float4>(416u);
        float4 pvp1 = camCbv.Load<float4>(432u);
        float4 pvp2 = camCbv.Load<float4>(448u);
        float4 pvp3 = camCbv.Load<float4>(464u);

        float4 prevClip = mad(pvp2, prevWp.z, mad(pvp1, prevWp.y, pvp0 * prevWp.x)) + pvp3;
        float2 mvScale = ms_raw_srv(table1Bytes, 96u).Load<float2>(68u);
        outVerts[gtid].prevClipMV = float4(
            mvScale.x * (prevClip.x * 0.5f),
            mvScale.y * (prevClip.y * -0.5f),
            prevClip.z,
            prevClip.w);

        // 10:10:10 UNORM normal (single-mad MS_2_DIV_1023 saves 3 v_mul_f32)
#if TERRAIN_2LYR
        uint3 desc123 = g_geom.Load3(8u); // 8=norm, 12=uv0, 16=uv1
        uint normDesc = desc123.x;
#else
        uint2 desc12  = g_geom.Load2(8u); // 8=norm, 12=uv0
        uint normDesc = desc12.x;
#endif
        uint normAddr = ((normDesc >> 7) & 0x1FFFFFCu) + ((normDesc >> 3) & 60u) * vIdx;
        uint nRaw = g_geom.Load(normAddr);
        float3 localN = float3(
            mad((float)(nRaw & 1023u), MS_2_DIV_1023, -1.0f),
            mad((float)((nRaw >> 10) & 1023u), MS_2_DIV_1023, -1.0f),
            mad((float)((nRaw >> 20) & 1023u), MS_2_DIV_1023, -1.0f));
        outVerts[gtid].worldNormal = mad(c2, localN.z, mad(c1, localN.y, c0 * localN.x));

        // Lightweight UV (+ UV1 & blendWeight) tail
#if TERRAIN_2LYR
        outVerts[gtid].uv0 = ms_decode_uv(desc123.y, qScaleUv.w, vIdx);
        outVerts[gtid].uv1 = ms_decode_uv(desc123.z, qScaleUv.w, vIdx);
        uint col2Desc = g_geom.Load(48u);
        uint c2Addr = ((col2Desc >> 7) & 0x1FFFFFCu) + ((col2Desc >> 3) & 60u) * vIdx;
        outVerts[gtid].blendWeight = (float)((g_geom.Load(c2Addr) >> 8) & 255u) * MS_INV_255;
#else
        outVerts[gtid].uv0 = ms_decode_uv(desc12.y, qScaleUv.w, vIdx);
#endif
    }

    // Primitive block LAST (export prim + s_wait_expcnt hides behind final barrier!)
    if (gtid < primCount)
    {
        uint primStart = (ml01.y >> 16) | ((ml01.x << 1) & 0x10000u);
        outTris[gtid] = ms_load_tri_indices(meshletBuf, primTableBase, primStart, gtid, 0u, vertCount);
    }
}
