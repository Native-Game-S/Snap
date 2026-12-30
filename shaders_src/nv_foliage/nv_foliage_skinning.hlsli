#ifndef NV_FOLIAGE_SKINNING_HLSLI
#define NV_FOLIAGE_SKINNING_HLSLI

// ============================================================================
// GTA VI Native PC — Clean-Room 4-Bone Linear Blend Skinning Helpers
// ============================================================================
// Shared across Unit 4 skinned foliage Mesh Shaders:
//   - 472dc0d47412d41188a464ae19f6b7a1 (#3 3RTV hotspot: MSNC tree-wind + skinning)
//   - 4c03ec808f0973066b7a2f23f4d0f29d (MSNC spherical leaf-cards + tree-wind + skinning)
//   - 623534af5b462cab53723bfbcba36814 (MSNC prop foliage sway + skinning)
//
// Exact RAGE vertex skinning ABI:
//   - t3 + 24: bone weights stream desc -> 1 uint unpacked as 4 x UNORM8 (/ 255.0f)
//   - t3 + 32: bone indices stream desc -> (desc & 15) == 5 ? 4 x u8 in 1 uint : uint4
//   - table0 + 160: global bone palette ByteAddressBuffer (stride 48 B = 3 x float4 rows)
//   - Instance base bone indices: raw == 0xFFFFFFFF ? defaultSkinOffsetBuf.Load2(48) : raw
// ============================================================================

#include "nv_foliage_common.hlsli"

struct NvSkinMat3x4
{
    float4 r0;
    float4 r1;
    float4 r2;
};

inline void nv_skin_load_base_indices(
    uint table1Bytes,
    uint defaultOffBytes,
    uint currIdxOffBytes,
    uint prevIdxOffBytes,
    uint matIdx,
    out uint outCurrSkinBase,
    out uint outPrevSkinBase)
{
    ByteAddressBuffer defBuf  = nv_fol_raw_srv_byteoff(table1Bytes, defaultOffBytes);
    ByteAddressBuffer currBuf = nv_fol_raw_srv_byteoff(table1Bytes, currIdxOffBytes);
    ByteAddressBuffer prevBuf = nv_fol_raw_srv_byteoff(table1Bytes, prevIdxOffBytes);

    uint2 defBase = defBuf.Load2(48u);
    uint  rawCurr = currBuf.Load(matIdx << 2);
    uint  rawPrev = prevBuf.Load(matIdx << 2);

    outCurrSkinBase = (rawCurr == 0xFFFFFFFFu) ? defBase.x : rawCurr;
    outPrevSkinBase = (rawPrev == 0xFFFFFFFFu) ? defBase.y : rawPrev;
}

inline void nv_skin_load_vertex_weights_indices(
    uint vIdx,
    out float4 outWeights,
    out uint4  outBones)
{
    uint wDesc   = rage_load_t3<uint>(24u);
    uint iDesc   = rage_load_t3<uint>(32u);
    uint wAddr   = ((wDesc >> 7) & 0x1FFFFFCu) + ((wDesc >> 3) & 60u) * vIdx;
    uint iAddr   = ((iDesc >> 7) & 0x1FFFFFCu) + ((iDesc >> 3) & 60u) * vIdx;

    uint wPacked = rage_load_t3<uint>(wAddr);
    outWeights = float4(
        (float)(wPacked & 255u),
        (float)((wPacked >> 8) & 255u),
        (float)((wPacked >> 16) & 255u),
        (float)(wPacked >> 24)) / 255.0f;

    if ((iDesc & 15u) == 5u)
    {
        uint bPacked = rage_load_t3<uint>(iAddr);
        outBones = uint4(
            bPacked & 255u,
            (bPacked >> 8) & 255u,
            (bPacked >> 16) & 255u,
            bPacked >> 24);
    }
    else
    {
        outBones = rage_load_t3<uint4>(iAddr) & 4095u;
    }
}

inline NvSkinMat3x4 nv_skin_blend_matrix(
    ByteAddressBuffer boneBuf,
    uint   baseBoneIdx,
    float4 w,
    uint4  b)
{
    NvSkinMat3x4 m;
    uint off0 = (baseBoneIdx + (b.x & 4095u)) * 48u;
    m.r0 = boneBuf.Load<float4>(off0 + 0u)  * w.x;
    m.r1 = boneBuf.Load<float4>(off0 + 16u) * w.x;
    m.r2 = boneBuf.Load<float4>(off0 + 32u) * w.x;

    if (w.y != 0.0f)
    {
        uint off1 = (baseBoneIdx + (b.y & 4095u)) * 48u;
        m.r0 += boneBuf.Load<float4>(off1 + 0u)  * w.y;
        m.r1 += boneBuf.Load<float4>(off1 + 16u) * w.y;
        m.r2 += boneBuf.Load<float4>(off1 + 32u) * w.y;

        if (w.z != 0.0f)
        {
            uint off2 = (baseBoneIdx + (b.z & 4095u)) * 48u;
            m.r0 += boneBuf.Load<float4>(off2 + 0u)  * w.z;
            m.r1 += boneBuf.Load<float4>(off2 + 16u) * w.z;
            m.r2 += boneBuf.Load<float4>(off2 + 32u) * w.z;

            if (w.w != 0.0f)
            {
                uint off3 = (baseBoneIdx + (b.w & 4095u)) * 48u;
                m.r0 += boneBuf.Load<float4>(off3 + 0u)  * w.w;
                m.r1 += boneBuf.Load<float4>(off3 + 16u) * w.w;
                m.r2 += boneBuf.Load<float4>(off3 + 32u) * w.w;
            }
        }
    }

    return m;
}

inline float3 nv_skin_transform_pos(NvSkinMat3x4 m, float3 p)
{
    return float3(
        dot(m.r0.xyz, p) + m.r0.w,
        dot(m.r1.xyz, p) + m.r1.w,
        dot(m.r2.xyz, p) + m.r2.w);
}

inline float3 nv_skin_transform_vec(NvSkinMat3x4 m, float3 v)
{
    return float3(
        dot(m.r0.xyz, v),
        dot(m.r1.xyz, v),
        dot(m.r2.xyz, v));
}

inline float3 nv_skin_transform_vec_transpose(NvSkinMat3x4 m, float3 v)
{
    return float3(
        nv_fol_safe_mul(v.x, m.r0.x) + v.y * m.r1.x + v.z * m.r2.x,
        nv_fol_safe_mul(v.x, m.r0.y) + v.y * m.r1.y + v.z * m.r2.y,
        nv_fol_safe_mul(v.x, m.r0.z) + v.y * m.r1.z + v.z * m.r2.z);
}

inline float3 nv_skin_transform_dir_norm(NvSkinMat3x4 m, float3 d)
{
    float3 v = nv_skin_transform_vec(m, d);
    float invLen = rsqrt(dot(v, v));
    return float3(
        nv_fol_safe_mul(v.x, invLen),
        nv_fol_safe_mul(v.y, invLen),
        nv_fol_safe_mul(v.z, invLen));
}

// Composite 3x3 world basis for skinned prop foliage wind projection (623534af5b46):
// row_i = dot(m.r_i, float4(instRow0.c, instRow1.c, instRow2.c, instCamRel.c))
inline void nv_skin_compose_inst_basis(
    NvSkinMat3x4 m,
    float3 instRow0,
    float3 instRow1,
    float3 instRow2,
    float3 instCamRel,
    out float3 outComp0,
    out float3 outComp1,
    out float3 outComp2,
    out float3 outCompInvLen)
{
    float4 colX = float4(instRow0.x, instRow1.x, instRow2.x, instCamRel.x);
    float4 colY = float4(instRow0.y, instRow1.y, instRow2.y, instCamRel.y);
    float4 colZ = float4(instRow0.z, instRow1.z, instRow2.z, instCamRel.z);

    outComp0 = float3(dot(m.r0, colX), dot(m.r0, colY), dot(m.r0, colZ));
    outComp1 = float3(dot(m.r1, colX), dot(m.r1, colY), dot(m.r1, colZ));
    outComp2 = float3(dot(m.r2, colX), dot(m.r2, colY), dot(m.r2, colZ));

    float l0 = dot(outComp0, outComp0);
    float l1 = dot(outComp1, outComp1);
    float l2 = dot(outComp2, outComp2);
    outCompInvLen = float3(
        (l0 > 0.0f) ? rsqrt(l0) : 0.0f,
        (l1 > 0.0f) ? rsqrt(l1) : 0.0f,
        (l2 > 0.0f) ? rsqrt(l2) : 0.0f);
}

#endif // NV_FOLIAGE_SKINNING_HLSLI
