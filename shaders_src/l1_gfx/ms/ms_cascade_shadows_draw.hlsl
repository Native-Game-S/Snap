// ============================================================================
// GTA VI Native PC — Clean-Room Cascade Shadow Map Mesh Shader
// ============================================================================
// Covers all 4 exact clusters of MS_VS_CascadeShadows_draw (145 exact keys):
//   - CSM_USE_T3=0, CSM_T1_BASE_OFF=0u  (53fdcf33980f,  4 keys, ud=20, srvs=[2])
//   - CSM_USE_T3=1, CSM_T1_BASE_OFF=0u  (0b372dc18d6f, 16 keys, ud=24, srvs=[3])
//   - CSM_USE_T3=0, CSM_T1_BASE_OFF=32u (003efe0c4983, 70 keys, ud=20, srvs=[2])
//   - CSM_USE_T3=1, CSM_T1_BASE_OFF=32u (05e5b6fe49b2, 55 keys, ud=24, srvs=[3])
//
// RDNA 4 (gfx1201) hardware-verified design:
//   - Indirect dispatch fetches indBuf FIRST without stalling on meshletBuf hdr01
//   - SetMeshOutputCounts (MSG_GS_ALLOC_REQ) fires immediately after meshlet header
//   - Vertex block runs BEFORE primitive block (eliminates s_wait_expcnt stall
//     before vertex/CBV fetches; overlaps export prim with final barrier!)
//   - Direct root SRV t2/t3, space1, zero WaveReadLaneFirst bloat, exact !dx.precise
// ============================================================================

#include "rage_abi.hlsli"

#ifndef CSM_USE_T3
#define CSM_USE_T3 0
#endif

#ifndef CSM_T1_BASE_OFF
#define CSM_T1_BASE_OFF 0u
#endif

#if CSM_USE_T3
ByteAddressBuffer g_geom : register(t3, space1);
#else
ByteAddressBuffer g_geom : register(t2, space1);
#endif

inline ByteAddressBuffer csm_raw_srv(uint tableBytes, uint byteOff)
{
    uint idx = (tableBytes + byteOff) >> 5;
    return ResourceDescriptorHeap[(idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_SRV_RAW_BUF];
}

inline RageCBV csm_cbv(uint tableBytes, uint byteOff)
{
    RageCBV r;
    uint idx = (tableBytes + byteOff) >> 5;
    r.slot = (idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_CBV;
    return r;
}

struct CsmDrawVertexOut
{
    precise float4 clipPos : SV_Position;
};

groupshared uint4 gs_csm_simple;

[NumThreads(128, 1, 1)]
[OutputTopology("triangle")]
void MS_VS_CascadeShadows_draw(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices CsmDrawVertexOut outVerts[128],
    out indices uint3 outTris[128])
{
    uint table1Bytes = g_rage_table_base_bytes.y;
#if CSM_USE_T3
    uint drawFlags = g_rage_inline_4.z;
#else
    uint drawFlags = g_rage_inline_3.x;
#endif

    // Single meshletBuf descriptor handle; lane-0 indirect/header decode + 16B LDS broadcast
    ByteAddressBuffer meshletBuf = csm_raw_srv(table1Bytes, CSM_T1_BASE_OFF + 0u);
    if (gtid == 0u)
    {
        uint2 hdr01 = meshletBuf.Load2(0u);
        uint meshletIdx;
        if ((drawFlags & 0x10000000u) != 0u)
        {
            uint rawSlot = drawFlags & 1023u;
            Buffer<float4> indBuf = ResourceDescriptorHeap[(rawSlot == 0u) ? RAGE_NULL_SRV_TYPED_BUF : rawSlot];
            uint elemIdx = ((drawFlags >> 6) & 0x1FFFF0u) + gid.x;
            meshletIdx = asuint(indBuf.Load(elemIdx).x) & 0xFFFFu;
        }
        else
        {
            uint numMeshlets = hdr01.x & 0x1FFFFu;
            meshletIdx = (gid.x < numMeshlets) ? gid.x : 0u;
        }
        uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
        uint vc = (ml01.x & 127u) + 1u;
        uint pc = ((ml01.x >> 7) & 127u) + 1u;
        uint ptb = ((hdr01.x << 4) & 0x1FFFF0u) | 12u;
        uint vs = (ml01.y & 0xFFFFu) | ((ml01.x << 2) & 0x10000u);
        uint ps = (ml01.y >> 16) | ((ml01.x << 1) & 0x10000u);
        uint vbb = ptb + (hdr01.y << 2) + (vs << 1);
        gs_csm_simple = uint4(vbb, ps, ptb, vc | (pc << 16));
    }
    GroupMemoryBarrierWithGroupSync();

    uint4 bcast = gs_csm_simple;
    uint vertByteBase  = bcast.x;
    uint primStart     = bcast.y;
    uint primTableBase = bcast.z;
    uint vertCount     = bcast.w & 0xFFFFu;
    uint primCount     = bcast.w >> 16;

    // Emit MSG_GS_ALLOC_REQ immediately with 100% uniform counts (0 pre-SMOC WaveReadLaneFirst!)
    SetMeshOutputCounts(vertCount, primCount);

    // Vertex block BEFORE primitive block (avoids s_wait_expcnt stall before vertex fetches!)
    if (gtid < vertCount)
    {
        uint vertByteAddr = vertByteBase + (gtid << 1);
        uint idxWord = meshletBuf.Load(vertByteAddr & 0x7FFFFFFCu);
        uint vIdx = ((vertByteAddr & 2u) != 0u) ? (idxWord >> 16) : (idxWord & 0xFFFFu);

        uint posDesc = g_geom.Load(0u);
        float4 qMinAxis = g_geom.Load<float4>(96u);
        float3 qScale = g_geom.Load<float3>(112u);

        uint posBase = (posDesc >> 7) & 0x1FFFFFCu;
        uint posStride = (posDesc >> 3) & 60u;
        uint2 rawPos = g_geom.Load2(posBase + posStride * vIdx);

        uint uA = rawPos.x >> 8;
        uint uB = (rawPos.x & 0xFFu) | ((rawPos.y & 0xFFFFu) << 8);
        uint uC = rawPos.y >> 16;

        precise float vA = mad((float)uA, qScale.x, qMinAxis.x);
        precise float vB = mad((float)uB, qScale.y, qMinAxis.y);
        precise float vC = mad((float)uC, qScale.z, qMinAxis.z);

        uint qAxis = asuint(qMinAxis.w);
        precise float3 localPos;
        if (qAxis == 0u)      localPos = float3(vC, vB, vA);
        else if (qAxis == 1u) localPos = float3(vB, vC, vA);
        else                  localPos = float3(vA, vB, vC);

        ByteAddressBuffer matBuf = csm_raw_srv(table1Bytes, CSM_T1_BASE_OFF + 32u);
        float3 m0 = matBuf.Load<float3>(0u);
        float3 m1 = matBuf.Load<float3>(16u);
        float3 m2 = matBuf.Load<float3>(32u);
        float3 m3 = matBuf.Load<float3>(48u);

        precise float3 wp = m0 * localPos.x;
        wp = mad(m1, localPos.y, wp);
        wp = mad(m2, localPos.z, wp);
        wp = wp + m3;

        RageCBV camCbv = csm_cbv(table1Bytes, CSM_T1_BASE_OFF + 64u);
        float4 vp0 = camCbv.Load<float4>(352u);
        float4 vp1 = camCbv.Load<float4>(368u);
        float4 vp2 = camCbv.Load<float4>(384u);
        float4 vp3 = camCbv.Load<float4>(400u);

        precise float4 clip = vp0 * wp.x;
        clip = mad(vp1, wp.y, clip);
        clip = mad(vp2, wp.z, clip);
        clip = clip + vp3;

        outVerts[gtid].clipPos = clip;
    }

    // Primitive block LAST (export prim + s_wait_expcnt hides behind final barrier!)
    if (gtid < primCount)
    {
        uint packed = meshletBuf.Load(primTableBase + ((primStart + gtid) << 2));
        uint i0 = packed & 127u;
        uint i1 = (packed >> 7) & 127u;
        uint i2 = (packed >> 14) & 127u;
        bool oob = (i0 >= vertCount) || (i1 >= vertCount) || (i2 >= vertCount);
        outTris[gtid] = oob ? uint3(0u, 0u, 0u) : uint3(i0, i1, i2);
    }
}
