#ifndef NV_FOLIAGE_COMMON_HLSLI
#define NV_FOLIAGE_COMMON_HLSLI

// ============================================================================
// GTA VI Native PC — Clean-Room Foliage Mesh Shader Shared Foundation
// ============================================================================
// Route A native D3D12 SM 6.6 (ms_6_6) ABI:
//   - b0, space0: RageRootConstants (ud[0..3] descriptor table bases, ud[22] draw/meshlet flags)
//   - t3, space1: Root SRV ByteAddressBuffer (geometry stream header + vertex buffers)
//   - s0, space0: Static sampler (inherited from Oracle G6DX metadata when used)
//   - ResourceDescriptorHeap / SamplerDescriptorHeap: zero bridge slots (no t255/t254/u253)
//   - Zero [WaveSize(N)]: wave-agnostic across w64 and w32 (PC contract)
//
// Performance design (strictly semantics-preserving):
//   - Eliminates redundant per-load descriptor handle creation (1 handle per unique table slot)
//   - Replaces 30-instruction software reciprocal divides with native unsigned integer div/mod
//   - Hoists threadgroup-uniform meshlet/instance/terrain/wind-forcefield work to lane 0 + LDS
//     when pack_shift == 0 (1 instance per 128-thread meshlet), with exact multi-instance fallback
//     when pack_shift > 0. Zero geometry, wind, LOD, culling, or precision reduction.
// ============================================================================

#define RAGE_USE_ROOT_SRV_T3
#include "rage_abi.hlsli"

static const float NV_FOL_PI      = 3.14159274f;
static const float NV_FOL_TWO_PI  = 6.28318548f;
static const float NV_FOL_INV_2PI = 0.159154937f;
static const float NV_FOL_EPS     = 1.1920929e-07f;

// ----------------------------------------------------------------------------
// 1. Descriptor Table Helpers (Route A Typed NULL Clamping)
// ----------------------------------------------------------------------------
inline ByteAddressBuffer nv_fol_raw_srv_byteoff(uint table_base_bytes, uint byte_off)
{
    uint idx = (table_base_bytes + byte_off) >> 5;
    return ResourceDescriptorHeap[(idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_SRV_RAW_BUF];
}

inline RageCBV nv_fol_cbv_byteoff(uint table_base_bytes, uint byte_off)
{
    RageCBV r;
    uint idx = (table_base_bytes + byte_off) >> 5;
    r.slot = (idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_CBV;
    return r;
}

inline Texture1D<float4> nv_fol_tex1d_byteoff(uint table_base_bytes, uint byte_off)
{
    uint idx = (table_base_bytes + byte_off) >> 5;
    return ResourceDescriptorHeap[(idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_SRV_TEX1D];
}

inline Texture2D<float4> nv_fol_tex2d_byteoff(uint table_base_bytes, uint byte_off)
{
    uint idx = (table_base_bytes + byte_off) >> 5;
    return ResourceDescriptorHeap[(idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_SRV_TEX2D];
}

inline Texture3D<float4> nv_fol_tex3d_byteoff(uint table_base_bytes, uint byte_off)
{
    uint idx = (table_base_bytes + byte_off) >> 5;
    return ResourceDescriptorHeap[(idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_SRV_TEX3D];
}

inline Buffer<float4> nv_fol_typed_f4_byteoff(uint table_base_bytes, uint byte_off)
{
    uint idx = (table_base_bytes + byte_off) >> 5;
    return ResourceDescriptorHeap[(idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_SRV_TYPED_BUF];
}

inline Texture2D<float4> nv_fol_bindless_tex2d(uint raw_slot_masked)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(raw_slot_masked, RAGE_NULL_SRV_TEX2D)];
}

inline Texture2D<float4> nv_fol_bindless_tex2d_nu(uint raw_slot_masked)
{
    uint idx = rage_bindless_view_slot(raw_slot_masked, RAGE_NULL_SRV_TEX2D);
    return ResourceDescriptorHeap[NonUniformResourceIndex(idx)];
}

inline Buffer<float4> nv_fol_bindless_typed_f4(uint raw_slot_masked)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(raw_slot_masked, RAGE_NULL_SRV_TYPED_BUF)];
}

inline float nv_fol_frac_clamped(float x)
{
    float f = frac(x);
    return (f >= 1.0f) ? 0.99999994f : f;
}

inline float nv_fol_safe_mul(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

// ----------------------------------------------------------------------------
// 2. RAGE Meshlet Amplification + Indirection + Unpack
// ----------------------------------------------------------------------------
struct NvFolMeshletDispatch
{
    uint meshletIdx;
    uint instIdx;
    uint outVertCount;
    uint outPrimCount;
    uint localVertIdx;
    uint localPrimIdx;
    uint primVertOffset;
    uint primTableBase;
    uint vertByteBase;
    uint primStart;
    uint groupVertCount;
    uint groupPrimCount;
    bool validCounts;
};

inline uint4 nv_fol_decode_meshlet_uniform_lane0(
    ByteAddressBuffer meshletBuf,
    uint groupIdX,
    uint table0Bytes,
    uint drawFlags,
    uint numMeshlets,
    uint vertIndexTableBase)
{
    uint packedMeshInst = 0xFFFFFFFFu;
    if ((drawFlags & 0x10000000u) != 0u)
    {
        uint rawSlot = 0u;
        uint elemIdx = 0u;
        bool doIndLoad = true;
        if ((drawFlags & 0x08000000u) != 0u)
        {
            ByteAddressBuffer batchBuf = nv_fol_raw_srv_byteoff(table0Bytes, 2752u);
            uint batchInfo = batchBuf.Load((drawFlags << 2) & 0x1FFFFFFCu);
            uint pageIdx = batchInfo & 0x7FFFu;
            if (pageIdx != 0x7FFFu)
            {
                ByteAddressBuffer indTableBuf = nv_fol_raw_srv_byteoff(table0Bytes, 1600u);
                rawSlot = indTableBuf.Load(2040u) & 0x07FFFFFFu;
                elemIdx = (pageIdx << 4) + groupIdX;
            }
            else
            {
                doIndLoad = false;
            }
        }
        else
        {
            rawSlot = drawFlags & 0x3FFu;
            elemIdx = ((drawFlags >> 6) & 0x1FFFF0u) + groupIdX;
        }
        if (doIndLoad)
        {
            Buffer<float4> indBuf = nv_fol_bindless_typed_f4(rawSlot);
            packedMeshInst = asuint(indBuf.Load(elemIdx).x);
        }
    }

    uint meshletIdx;
    uint instIdx;
    if ((int)packedMeshInst >= 0)
    {
        meshletIdx = packedMeshInst & 0xFFFFu;
        instIdx = packedMeshInst >> 16;
    }
    else
    {
        instIdx = groupIdX / numMeshlets;
        meshletIdx = groupIdX - instIdx * numMeshlets;
    }

    uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
    uint ml0 = ml01.x;
    uint ml1 = ml01.y;
    uint vertCount = (ml0 & 127u) + 1u;
    uint primCount = ((ml0 >> 7) & 127u) + 1u;
    uint vertStart = (ml1 & 0xFFFFu) | ((ml0 << 2) & 0x10000u);
    uint primStart = (ml1 >> 16) | ((ml0 << 1) & 0x10000u);
    uint vertByteBase = vertIndexTableBase + (vertStart << 1);
    return uint4(instIdx, vertByteBase, primStart, vertCount | (primCount << 16));
}

inline uint4 nv_fol_decode_meshlet_uniform_nocull_lane0(
    ByteAddressBuffer meshletBuf,
    uint groupIdX,
    uint numMeshlets,
    uint vertIndexTableBase)
{
    uint instIdx = groupIdX / numMeshlets;
    uint meshletIdx = groupIdX - instIdx * numMeshlets;

    uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
    uint ml0 = ml01.x;
    uint ml1 = ml01.y;
    uint vertCount = (ml0 & 127u) + 1u;
    uint primCount = ((ml0 >> 7) & 127u) + 1u;
    uint vertStart = (ml1 & 0xFFFFu) | ((ml0 << 2) & 0x10000u);
    uint primStart = (ml1 >> 16) | ((ml0 << 1) & 0x10000u);
    uint vertByteBase = vertIndexTableBase + (vertStart << 1);
    return uint4(instIdx, vertByteBase, primStart, vertCount | (primCount << 16));
}

inline NvFolMeshletDispatch nv_fol_unpack_uniform_disp(
    uint4 bcast,
    uint gtid,
    uint primTableBase)
{
    NvFolMeshletDispatch d;
    d.meshletIdx = 0u;
    d.instIdx = bcast.x;
    d.vertByteBase = bcast.y;
    d.primStart = bcast.z;
    d.groupVertCount = bcast.w & 0xFFFFu;
    d.groupPrimCount = bcast.w >> 16;
    d.outVertCount = d.groupVertCount;
    d.outPrimCount = d.groupPrimCount;
    d.localVertIdx = gtid;
    d.localPrimIdx = gtid;
    d.primVertOffset = 0u;
    d.primTableBase = primTableBase;
    bool invalid = (d.groupVertCount == 0u) || (d.groupPrimCount == 0u) ||
                   (d.groupVertCount > 128u) || (d.groupPrimCount > 128u);
    d.validCounts = !invalid;
    return d;
}

inline uint4 nv_fol_decode_meshlet_packed_sub(
    ByteAddressBuffer meshletBuf,
    uint instMeshletIdx,
    uint table0Bytes,
    uint drawFlags,
    uint numMeshlets,
    uint vertIndexTableBase,
    out uint outTotalBatchedCount)
{
    outTotalBatchedCount = 0u;
    uint packedMeshInst = 0xFFFFFFFFu;
    if ((drawFlags & 0x10000000u) != 0u)
    {
        uint rawSlot = 0u;
        uint elemIdx = 0u;
        bool doIndLoad = true;
        if ((drawFlags & 0x08000000u) != 0u)
        {
            ByteAddressBuffer batchBuf = nv_fol_raw_srv_byteoff(table0Bytes, 2752u);
            uint batchInfo = batchBuf.Load((drawFlags << 2) & 0x1FFFFFFCu);
            uint totalBatchedCount = batchInfo >> 15;
            outTotalBatchedCount = totalBatchedCount;
            uint maxIdx = totalBatchedCount - 1u;
            uint clampedIdx = (maxIdx < instMeshletIdx) ? maxIdx : instMeshletIdx;
            uint pageIdx = batchInfo & 0x7FFFu;
            if (pageIdx != 0x7FFFu)
            {
                ByteAddressBuffer indTableBuf = nv_fol_raw_srv_byteoff(table0Bytes, 1600u);
                rawSlot = indTableBuf.Load(2040u) & 0x07FFFFFFu;
                elemIdx = (pageIdx << 4) + clampedIdx;
            }
            else
            {
                doIndLoad = false;
            }
        }
        else
        {
            rawSlot = drawFlags & 0x3FFu;
            elemIdx = ((drawFlags >> 6) & 0x1FFFF0u) + instMeshletIdx;
        }
        if (doIndLoad)
        {
            Buffer<float4> indBuf = nv_fol_bindless_typed_f4(rawSlot);
            packedMeshInst = asuint(indBuf.Load(elemIdx).x);
        }
    }

    uint meshletIdx;
    uint instIdx;
    if ((int)packedMeshInst >= 0)
    {
        meshletIdx = packedMeshInst & 0xFFFFu;
        instIdx = packedMeshInst >> 16;
    }
    else
    {
        instIdx = instMeshletIdx / numMeshlets;
        meshletIdx = instMeshletIdx - instIdx * numMeshlets;
    }

    uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
    uint ml0 = ml01.x;
    uint ml1 = ml01.y;
    uint vertCount = (ml0 & 127u) + 1u;
    uint primCount = ((ml0 >> 7) & 127u) + 1u;
    uint vertStart = (ml1 & 0xFFFFu) | ((ml0 << 2) & 0x10000u);
    uint primStart = (ml1 >> 16) | ((ml0 << 1) & 0x10000u);
    uint vertByteBase = vertIndexTableBase + (vertStart << 1);
    return uint4(instIdx, vertByteBase, primStart, vertCount | (primCount << 16));
}

inline uint4 nv_fol_decode_meshlet_packed_nocull_sub(
    ByteAddressBuffer meshletBuf,
    uint instMeshletIdx,
    uint table0Bytes,
    uint drawFlags,
    uint numMeshlets,
    uint vertIndexTableBase,
    uint batchBufByteOff,
    out uint outTotalBatchedCount)
{
    uint instIdx = instMeshletIdx / numMeshlets;
    uint meshletIdx = instMeshletIdx - instIdx * numMeshlets;

    outTotalBatchedCount = 0u;
    if ((drawFlags & 0x08000000u) != 0u)
    {
        ByteAddressBuffer batchBuf = nv_fol_raw_srv_byteoff(table0Bytes, batchBufByteOff);
        outTotalBatchedCount = batchBuf.Load((drawFlags << 2) & 0x1FFFFFFCu) >> 15;
    }

    uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
    uint ml0 = ml01.x;
    uint ml1 = ml01.y;
    uint vertCount = (ml0 & 127u) + 1u;
    uint primCount = ((ml0 >> 7) & 127u) + 1u;
    uint vertStart = (ml1 & 0xFFFFu) | ((ml0 << 2) & 0x10000u);
    uint primStart = (ml1 >> 16) | ((ml0 << 1) & 0x10000u);
    uint vertByteBase = vertIndexTableBase + (vertStart << 1);
    return uint4(instIdx, vertByteBase, primStart, vertCount | (primCount << 16));
}

inline NvFolMeshletDispatch nv_fol_unpack_packed_sub(
    uint4 bcastSubV,
    uint4 bcastSubP,
    uint gtid,
    uint groupVertCount,
    uint groupPrimCount,
    uint localSubIdxV,
    uint localSubIdxP,
    uint primTableBase)
{
    NvFolMeshletDispatch d;
    d.meshletIdx     = 0u;
    d.instIdx        = bcastSubV.x;
    d.vertByteBase   = bcastSubV.y;
    d.primStart      = bcastSubP.z;
    uint subVCV      = bcastSubV.w & 0xFFFFu;
    uint subVCP      = bcastSubP.w & 0xFFFFu;
    uint subPCP      = bcastSubP.w >> 16;
    d.groupVertCount = groupVertCount;
    d.groupPrimCount = groupPrimCount;
    d.outVertCount   = groupVertCount;
    d.outPrimCount   = groupPrimCount;
    d.localVertIdx   = gtid - localSubIdxV * subVCV;
    d.localPrimIdx   = gtid - localSubIdxP * subPCP;
    d.primVertOffset = localSubIdxP * subVCP;
    d.primTableBase  = primTableBase;
    d.validCounts    = true;
    return d;
}

inline uint nv_fol_load_vertex_index(ByteAddressBuffer meshletBuf, uint vertByteBase, uint localVertIdx)
{
    uint byteAddr = vertByteBase + (localVertIdx << 1);
    uint word = meshletBuf.Load(byteAddr & 0x7FFFFFFCu);
    return ((byteAddr & 2u) != 0u) ? (word >> 16) : (word & 0xFFFFu);
}

inline uint3 nv_fol_load_triangle_indices(
    ByteAddressBuffer meshletBuf,
    uint primTableBase,
    uint primStart,
    uint localPrimIdx,
    uint primVertOffset,
    uint groupVertCount)
{
    uint primAddr = primTableBase + ((primStart + localPrimIdx) << 2);
    uint packed = meshletBuf.Load(primAddr);
    uint i0 = (packed & 127u) + primVertOffset;
    uint i1 = ((packed >> 7) & 127u) + primVertOffset;
    uint i2 = ((packed >> 14) & 127u) + primVertOffset;
    bool oob = (i0 >= groupVertCount) || (i1 >= groupVertCount) || (i2 >= groupVertCount);
    return oob ? uint3(0u, 0u, 0u) : uint3(i0, i1, i2);
}

// ----------------------------------------------------------------------------
// 3. t3 Geometry Vertex Stream Decoders (24:24:16 Pos, Oct Normal/Tangent, Color, UV)
// ----------------------------------------------------------------------------
struct NvFolGeomHeader
{
    uint4 streamDescs;     // t3+0: x=pos, y=col, z=tan, w=uv0
    uint  col2Desc;        // t3+48: secondary color/alpha stream
    float3 qMin;           // t3+96.xyz
    uint   qAxis;          // t3+96.w (asuint)
    float4 qScaleAndUv;    // t3+112 (xyz=posScale, w=uvScale)
};

inline NvFolGeomHeader nv_fol_load_geom_header()
{
    NvFolGeomHeader g;
    g.streamDescs = rage_load_t3<uint4>(0u);
    g.col2Desc    = rage_load_t3<uint>(48u);
    float4 q0     = rage_load_t3<float4>(96u);
    g.qMin        = q0.xyz;
    g.qAxis       = asuint(q0.w);
    g.qScaleAndUv = rage_load_t3<float4>(112u);
    return g;
}

inline float3 nv_fol_decode_quantized_pos(NvFolGeomHeader g, uint vIdx)
{
    uint posBase   = (g.streamDescs.x >> 7) & 0x1FFFFFCu;
    uint posStride = (g.streamDescs.x >> 3) & 60u;
    uint2 raw      = rage_load_t3<uint2>(posBase + posStride * vIdx);

    uint uA = raw.x >> 8;
    uint uB = (raw.x & 0xFFu) | ((raw.y & 0xFFFFu) << 8);
    uint uC = raw.y >> 16;

    float vA = (float)uA * g.qScaleAndUv.x + g.qMin.x;
    float vB = (float)uB * g.qScaleAndUv.y + g.qMin.y;
    float vC = (float)uC * g.qScaleAndUv.z + g.qMin.z;

    // Exact axis permutation matching Oracle f3736f057033 L478-490:
    //   qAxis == 0 -> (vC, vB, vA)
    //   qAxis == 1 -> (vB, vC, vA)
    //   qAxis >= 2 -> (vA, vB, vC)
    if (g.qAxis == 0u)      return float3(vC, vB, vA);
    else if (g.qAxis == 1u) return float3(vB, vC, vA);
    else                    return float3(vA, vB, vC);
}

inline float3 nv_fol_oct_decode(float2 oct)
{
    float z = 1.0f - abs(oct.x) - abs(oct.y);
    float t = saturate(-z);
    float x = oct.x + ((oct.x >= 0.0f) ? -t : t);
    float y = oct.y + ((oct.y >= 0.0f) ? -t : t);
    float invLen = rsqrt(x * x + y * y + z * z);
    return float3(
        (x == 0.0f) ? 0.0f : (x * invLen),
        (y == 0.0f) ? 0.0f : (y * invLen),
        (z == 0.0f) ? 0.0f : (z * invLen));
}

inline void nv_fol_decode_tangent_frame(
    NvFolGeomHeader g,
    uint vIdx,
    bool decodeTangent,
    out float3 outNormal,
    out float3 outTangent,
    out float outBitangentSign)
{
    uint tanBase   = (g.streamDescs.z >> 7) & 0x1FFFFFCu;
    uint tanStride = (g.streamDescs.z >> 3) & 60u;
    uint packed    = rage_load_t3<uint>(tanBase + tanStride * vIdx);

    outBitangentSign = (((packed >> 30) & 1u) != 0u) ? -1.0f : 1.0f;
    outTangent = float3(0.0f, 0.0f, 0.0f);

    if ((int)packed < 0)
    {
        // Mode 1 (bit 31 = 1): 10-bit + 10-bit octahedral normal, 10-bit tangent angle
        float2 nOct = float2((float)(packed & 1023u), (float)((packed >> 10) & 1023u)) * (2.0f / 1023.0f) - 1.0f;
        outNormal = nv_fol_oct_decode(nOct);

        if (decodeTangent)
        {
            float ang = (float)((packed >> 20) & 1023u) * 0.00614192151f - NV_FOL_PI;
            float s = (outNormal.z >= 0.0f) ? 1.0f : -1.0f;
            float invA = 1.0f / (s + outNormal.z);
            float sx = s * outNormal.x;
            float nyInv = (outNormal.y == 0.0f || invA == 0.0f) ? 0.0f : (outNormal.y * invA);
            float nxInv = (outNormal.x == 0.0f || invA == 0.0f) ? 0.0f : (outNormal.x * invA);
            float nxnyInv = (nyInv == 0.0f || outNormal.x == 0.0f) ? 0.0f : (nyInv * outNormal.x);

            float3 b1 = float3(nxInv * sx - 1.0f, s * nxnyInv, sx);
            float3 b2 = float3(nxnyInv, nyInv * outNormal.y - s, outNormal.y);

            float sAng, cAng;
            sincos(ang, sAng, cAng);
            outTangent = b1 * cAng - b2 * sAng;
        }
    }
    else
    {
        // Mode 0 (bit 31 = 0): 8:8 octahedral normal + 7:7 octahedral tangent
        float2 nOct = float2((float)(packed & 255u), (float)((packed >> 8) & 255u)) * (2.0f / 255.0f) - 1.0f;
        outNormal = nv_fol_oct_decode(nOct);

        if (decodeTangent)
        {
            float2 tOct = float2((float)((packed >> 16) & 127u), (float)((packed >> 23) & 127u)) * (2.0f / 127.0f) - 1.0f;
            outTangent = nv_fol_oct_decode(tOct);
        }
    }
}

inline float3 nv_fol_decode_vertex_color(NvFolGeomHeader g, uint vIdx)
{
    uint colBase   = (g.streamDescs.y >> 7) & 0x1FFFFFCu;
    uint colStride = (g.streamDescs.y >> 3) & 60u;
    uint colAddr   = colBase + colStride * vIdx;
    if ((g.streamDescs.y & 15u) == 6u)
    {
        uint c = rage_load_t3<uint>(colAddr);
        return float3((float)(c & 255u), (float)((c >> 8) & 255u), (float)((c >> 16) & 255u)) / 255.0f;
    }
    return rage_load_t3<float3>(colAddr);
}

inline float4 nv_fol_decode_vertex_color4(NvFolGeomHeader g, uint vIdx)
{
    uint colBase   = (g.streamDescs.y >> 7) & 0x1FFFFFCu;
    uint colStride = (g.streamDescs.y >> 3) & 60u;
    uint colAddr   = colBase + colStride * vIdx;
    if ((g.streamDescs.y & 15u) == 6u)
    {
        uint c = rage_load_t3<uint>(colAddr);
        return float4(
            (float)(c & 255u),
            (float)((c >> 8) & 255u),
            (float)((c >> 16) & 255u),
            (float)(c >> 24)) / 255.0f;
    }
    return rage_load_t3<float4>(colAddr);
}

inline float nv_fol_decode_col2_alpha(NvFolGeomHeader g, uint vIdx)
{
    uint c2Base   = (g.col2Desc >> 7) & 0x1FFFFFCu;
    uint c2Stride = (g.col2Desc >> 3) & 60u;
    uint w        = rage_load_t3<uint>(c2Base + c2Stride * vIdx);
    return (float)(w >> 24) / 255.0f;
}

inline float2 nv_fol_decode_uv0(NvFolGeomHeader g, uint vIdx)
{
    uint uvBase   = (g.streamDescs.w >> 7) & 0x1FFFFFCu;
    uint uvStride = (g.streamDescs.w >> 3) & 60u;
    uint uvAddr   = uvBase + uvStride * vIdx;
    if ((g.streamDescs.w & 15u) == 2u)
    {
        return rage_load_t3<float2>(uvAddr);
    }
    uint packed = rage_load_t3<uint>(uvAddr);
    int sx = (int)(packed << 16) >> 16;
    int sy = (int)packed >> 16;
    float u = max((float)sx / 32767.0f, -1.0f) * g.qScaleAndUv.w;
    float v = max((float)sy / 32767.0f, -1.0f) * g.qScaleAndUv.w;
    return float2(u, v);
}

// ----------------------------------------------------------------------------
// 4. Per-Instance Transform, Terrain Heightfield & Wind ForceField Evaluation
// ----------------------------------------------------------------------------
// Kept compact (37 dwords = 148 B) for low-latency LDS broadcast when packShift == 0.
// Draw-uniform CBVs (CameraGlobals, FoliageMaterial, GeomHeader, MVScale) are read
// directly from L0/constant cache at point of use to avoid live-range register bloat.
struct NvFolInstanceContext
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

    float3 windDamped;
    float  windMag;
    float  instPhaseBase;
    float3 rowInvLen;    // rsqrt(|currRow_i|^2) or 0 if degenerate
};

struct NvFolDrawMaterial
{
    float  gTime;
    float  prevTime;
    float  pivotZ;
    float2 branchBiasScale;
    float3 trunkBiasScaleZ;
    float4 leafParams;   // windMin, windMax, freq0, freq1
    float2 leafAmp;      // amp0, amp1
};

inline NvFolDrawMaterial nv_fol_load_draw_material(uint table0Bytes, uint table2Bytes)
{
    NvFolDrawMaterial m;
    ByteAddressBuffer timeCbv = nv_fol_raw_srv_byteoff(table0Bytes, 1760u);
    RageCBV matCbv  = nv_fol_cbv_byteoff(table2Bytes, 0u);
    float2 times      = timeCbv.Load<float2>(1544u);
    m.gTime           = times.x;
    m.prevTime        = times.y;
    m.pivotZ          = matCbv.Load<float>(48u);
    m.branchBiasScale = matCbv.Load<float2>(68u);
    m.trunkBiasScaleZ = matCbv.Load<float3>(80u);
    m.leafParams      = matCbv.Load<float4>(96u);
    m.leafAmp         = matCbv.Load<float2>(128u);
    return m;
}

inline float3 nv_fol_sector_cam_rel(
    float3 matTrans,
    float3 camSecOrigin,
    float2 secXY)
{
    float tX = trunc(matTrans.x * 0.03125f);
    float tY = trunc(matTrans.y * 0.03125f);
    float remX = (matTrans.x - camSecOrigin.x) - 32.0f * tX;
    float remY = (matTrans.y - camSecOrigin.y) - 32.0f * tY;
    return float3(
        (tX - secXY.x) * 32.0f + remX,
        (tY - secXY.y) * 32.0f + remY,
        matTrans.z - camSecOrigin.z);
}

inline void nv_fol_eval_terrain_wind_field(
    float3 worldPos,
    uint   table0Bytes,
    bool   isPrevData,
    SamplerState terrainSampler,
    float  damp,
    out float3 outWindDamped,
    out float  outWindMag,
    out float  outInstPhaseBase)
{
    uint cbvOff = isPrevData ? 680u : 0u;
    ByteAddressBuffer windCbv    = nv_fol_raw_srv_byteoff(table0Bytes, 896u);
    Texture2D<float4> terrainTex = nv_fol_tex2d_byteoff(table0Bytes, 4704u);

    uint texW, texH;
    terrainTex.GetDimensions(texW, texH);

    float2 windStrMinMax = windCbv.Load<float2>(cbvOff + 176u);
    float3 terrainOrigin = windCbv.Load<float3>(cbvOff + 236u);
    float3 terrainScale  = windCbv.Load<float3>(cbvOff + 256u);
    float4 terrainCell   = windCbv.Load<float4>(cbvOff + 268u);

    float2 terrainUV = float2(
        (worldPos.x - terrainOrigin.x) * terrainScale.y,
        -(worldPos.y - terrainOrigin.y) * terrainScale.z + 1.0f);
    float4 g = terrainTex.GatherRed(terrainSampler, terrainUV);

    float fx = nv_fol_frac_clamped((float)texW * terrainUV.x - 0.5f);
    float fy = nv_fol_frac_clamped((float)texH * terrainUV.y - 0.5f);

    float d0 = g.y - g.z;
    float d1 = g.x - g.w;
    float d2 = g.z - g.w;

    float hTop = d2 * fx + g.w;
    float hBot = (g.y - g.x) * fx + g.x;
    float hBil = (hBot - hTop) * fy + hTop;
    float terrainZ = terrainScale.x * hBil + terrainOrigin.z;

    float zRange = terrainCell.z;
    float dhDy = (zRange * (d0 - d1)) * fx + (zRange * d1);
    float dhDxSlope = zRange * g.y + (-zRange * d2 - zRange * g.x);
    float dhDx = dhDxSlope * fy + (zRange * d2);

    float twoCellX = terrainCell.x + terrainCell.x;
    float twoCellY = terrainCell.y + terrainCell.y;
    float nRawX = twoCellY * dhDx;
    float nRawY = (-2.0f * terrainCell.x) * dhDy;
    float nRawZ = -(twoCellY * twoCellX);
    float nInvLen = rsqrt(nRawX * nRawX + nRawY * nRawY + nRawZ * nRawZ);
    float3 terrainN = float3(
        nv_fol_safe_mul(nRawX, nInvLen),
        nv_fol_safe_mul(nRawY, nInvLen),
        nv_fol_safe_mul(nRawZ, nInvLen));

    uint   numWindFields = windCbv.Load(cbvOff + 0u);
    float4 globalWind4   = windCbv.Load<float4>(cbvOff + 160u);
    float  windStr       = lerp(windStrMinMax.x, windStrMinMax.y, saturate(worldPos.z * globalWind4.w));
    float3 windW         = globalWind4.xyz * windStr;

    uint ffStart = isPrevData ? numWindFields : 0u;
    uint ffEnd   = isPrevData ? (numWindFields << 1) : numWindFields;
    if (ffStart < ffEnd)
    {
        ByteAddressBuffer ffBuf = nv_fol_raw_srv_byteoff(table0Bytes, 2656u);
        SamplerState samp64 = SamplerDescriptorHeap[64];
        float dhBelow = terrainZ - worldPos.z;
        float dhAbove = worldPos.z - terrainZ;
        float3 accWind = float3(0.0f, 0.0f, 0.0f);

        for (uint i = ffStart; i < ffEnd; ++i)
        {
            uint base = i * 144u;
            float4 hdr128 = ffBuf.Load<float4>(base + 128u);
            float  weight = hdr128.x;
            float  lodScale = hdr128.y;
            uint   normMode = asuint(hdr128.z);
            uint   texSlot  = asuint(hdr128.w) & 0x07FFFFFFu;

            float3 fOrig    = ffBuf.Load<float3>(base + 0u);
            float2 fInvSize = ffBuf.Load<float2>(base + 24u);

            float2 fUV = float2(
                (worldPos.x - fOrig.x) * fInvSize.x,
                -(worldPos.y - fOrig.y) * fInvSize.y + 1.0f);
            float fLOD = (worldPos.z - fOrig.z) * lodScale;

            Texture2D<float4> fTex = nv_fol_bindless_tex2d_nu(texSlot);
            float3 s = fTex.SampleLevel(samp64, fUV, fLOD).xyz;

            float3 p64  = ffBuf.Load<float3>(base + 64u);
            float3 p80  = ffBuf.Load<float3>(base + 80u);
            float3 p96  = ffBuf.Load<float3>(base + 96u);
            float3 p112 = ffBuf.Load<float3>(base + 112u);
            float4 p36  = ffBuf.Load<float4>(base + 36u);
            float3 p52  = ffBuf.Load<float3>(base + 52u);

            float3 v = saturate((s - p64) * p80) * p112 + p96;
            if (normMode == 1u)
            {
                float l2 = v.x * v.x + v.y * v.y;
                float inv = (l2 > 9.99999975e-05f) ? rsqrt(l2) : 0.0f;
                v.xy *= inv;
            }
            else if (normMode == 2u)
            {
                float l2 = dot(v, v);
                float inv = (l2 > 9.99999975e-05f) ? rsqrt(l2) : 0.0f;
                v *= inv;
            }

            float tAbove = saturate((dhAbove - p52.y) * p52.z);
            float tBelow = saturate((dhBelow + p36.w) * p52.x);
            float xyAmp  = (tAbove > 0.0f) ? (p36.y * tAbove) : (p36.x * tBelow);
            float zAmp   = (1.0f - max(tAbove, tBelow)) * (p36.z * v.z);
            float wEff   = (tAbove < 1.0f) ? weight : 0.0f;

            accWind.x += (xyAmp * v.x) * wEff;
            accWind.y += (xyAmp * v.y) * wEff;
            accWind.z += zAmp * wEff;
        }
        windW += accWind;
    }

    float dWN = dot(windW, terrainN);
    float3 proj = windW - terrainN * dWN;
    float projLenSq = dot(proj, proj);
    float3 windProj = (projLenSq > 0.00100000005f)
        ? (proj * (rsqrt(projLenSq) * sqrt(dot(windW, windW))))
        : float3(0.0f, 0.0f, 0.0f);

    float3 terrProjParams = windCbv.Load<float3>(cbvOff + 224u);
    float  terrFactor = saturate((terrainZ - worldPos.z + terrProjParams.x) * terrProjParams.y) * terrProjParams.z;
    float3 windBlended = lerp(windW, windProj, terrFactor);

    outWindDamped = (windBlended * terrainCell.w) * damp;
    outWindMag = sqrt(dot(outWindDamped, outWindDamped));
    outInstPhaseBase = NV_FOL_PI * nv_fol_frac_clamped(worldPos.x * 0.100000001f)
                     + NV_FOL_PI * nv_fol_frac_clamped(worldPos.y * 0.100000001f);
}

inline NvFolInstanceContext nv_fol_eval_instance_context(
    uint instIdx,
    uint table0Bytes,
    uint table1Bytes,
    SamplerState terrainSampler)
{
    NvFolInstanceContext ctx;

    // Bind each uniform buffer handle ONCE
    ByteAddressBuffer prevMatBuf   = nv_fol_raw_srv_byteoff(table1Bytes, 32u);
    ByteAddressBuffer animOvrBuf   = nv_fol_raw_srv_byteoff(table1Bytes, 64u);
    ByteAddressBuffer currMatBuf   = nv_fol_raw_srv_byteoff(table1Bytes, 96u);
    ByteAddressBuffer instIdxBuf   = nv_fol_raw_srv_byteoff(table1Bytes, 192u);
    ByteAddressBuffer cullMaskBuf  = nv_fol_raw_srv_byteoff(table1Bytes, 224u);
    RageCBV camCbv       = nv_fol_cbv_byteoff(table1Bytes, 256u);

    // Instance index, matrix slot, visibility cull bit
    uint rawInst = instIdxBuf.Load(instIdx << 2);
    uint matIdx  = rawInst & 0xFFFFu;
    uint matOff  = matIdx << 6;
    ctx.instFade = (float)((rawInst >> 16) & 255u) * 0.00392156886f;

    uint cullWord = cullMaskBuf.Load((matIdx >> 5) << 2);
    ctx.isCulled  = ((cullWord & (1u << (rawInst & 31u))) != 0u) ? 1u : 0u;

    // Camera origin & sector coords
    float3 camOriginFrac = camCbv.Load<float3>(192u);
    float4 camSec4       = camCbv.Load<float4>(208u);
    float3 camSecOrigin  = camSec4.xyz;
    uint   packedSec     = asuint(camSec4.w);
    float2 secXY         = float2((float)((int)(packedSec << 16) >> 16), (float)((int)packedSec >> 16));

    // Instance matrices (curr + prev) and packed tint/alpha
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

    float3 instWorld = ctx.instCamRel - camOriginFrac;
    float  damp = saturate(1.0f - animOvrBuf.Load<float>(0u));
    nv_fol_eval_terrain_wind_field(
        instWorld, table0Bytes, false, terrainSampler, damp,
        ctx.windDamped, ctx.windMag, ctx.instPhaseBase);

    float lenSq0 = dot(ctx.currRow0, ctx.currRow0);
    float lenSq1 = dot(ctx.currRow1, ctx.currRow1);
    float lenSq2 = dot(ctx.currRow2, ctx.currRow2);
    ctx.rowInvLen = float3(
        (lenSq0 > 0.0f) ? rsqrt(lenSq0) : 0.0f,
        (lenSq1 > 0.0f) ? rsqrt(lenSq1) : 0.0f,
        (lenSq2 > 0.0f) ? rsqrt(lenSq2) : 0.0f);

    return ctx;
}

// ----------------------------------------------------------------------------
// 5. PropFoliageDeferred Trunk + Branch + 6-Wave Leaf Flutter Math
// ----------------------------------------------------------------------------
inline float nv_fol_smooth_tri(float phase, float amp)
{
    float a = abs(nv_fol_frac_clamped(phase) - 0.5f);
    // Exact expansion of amp * (1 - 2a)^2 * (1 + 4a):
    return ((amp * (-2.0f * a + 1.0f)) * (-2.0f * a + 1.0f)) * (4.0f * a + 1.0f);
}

inline void nv_fol_eval_prop_sway_core(
    float3 pos,
    float3 vCol,
    float3 windDamped,
    float  windMag,
    float  instPhaseBase,
    float  evalTime,
    float3 axis0,
    float3 axis1,
    float3 axis2,
    float3 axisInvLen,
    NvFolDrawMaterial mat,
    out float3 outPosBent,
    out float  outFlutter)
{
    float radialSq = pos.x * pos.x + pos.y * pos.y;
    float radialXY = sqrt(radialSq);
    float radialWeight = (radialXY != 0.0f) ? 1.0f : 0.0f;

    float branchDenom = max(0.00999999978f, lerp(mat.branchBiasScale.x, 1.0f, radialWeight));
    float branchScale = mat.branchBiasScale.y * (radialWeight / branchDenom);
    float gustWeight  = saturate(branchScale);

    float angXY = (pos.x == 0.0f && pos.y == 0.0f) ? 0.0f : atan2(pos.y, pos.x);
    float gustPhase = (instPhaseBase + 0.349999994f * evalTime)
                    + (0.785398185f * gustWeight) * (angXY + sin(pos.z * NV_FOL_PI));
    float gustWave = sin(gustPhase);
    float3 windGust = windDamped * (1.0f + 0.25f * gustWave);

    // Project world windGust onto local/composite axes (normalized by each row length)
    float localWindX = nv_fol_safe_mul(dot(axis0, windGust), axisInvLen.x);
    float localWindY = nv_fol_safe_mul(dot(axis1, windGust), axisInvLen.y);
    float localWindZ = nv_fol_safe_mul(dot(axis2, windGust), axisInvLen.z);

    // Trunk bend around pivotZ
    float pivotRelZ = pos.z - mat.pivotZ;
    float zTerm = mat.trunkBiasScaleZ.z * pivotRelZ;
    float tZ = saturate((zTerm == 0.0f) ? 0.0f : (zTerm / (-mat.pivotZ)));
    float trunkDenom = max(0.00999999978f, lerp(mat.trunkBiasScaleZ.x, 1.0f, tZ));
    float trunkWeight = mat.trunkBiasScaleZ.y * (tZ / trunkDenom);

    float bendX = localWindX * trunkWeight;
    float bendY = localWindY * trunkWeight;
    float bendXY2 = bendX * bendX + bendY * bendY;

    float3 branchVec = float3(pos.x, pos.y, 0.0f);
    float3 trunkOffset = float3(0.0f, 0.0f, pivotRelZ);
    float  branchXY2 = radialSq;

    if (bendXY2 > 0.0f)
    {
        float invTrunk = rsqrt(max(NV_FOL_EPS, bendXY2 + pivotRelZ * pivotRelZ));
        float3 trunkDir = float3(bendX, bendY, pivotRelZ) * invTrunk;
        float absRelZ = abs(pivotRelZ);
        trunkOffset = trunkDir * absRelZ;

        float s = (trunkOffset.z >= 0.0f) ? 1.0f : -1.0f;
        float3 d = trunkDir * s;
        float dXY2 = d.x * d.x + d.y * d.y;
        float sinT = sqrt(dXY2);
        float invSin = rsqrt(dXY2);
        float2 axis2D = (sinT > 0.0f)
            ? float2(nv_fol_safe_mul(-d.y, invSin), nv_fol_safe_mul(d.x, invSin))
            : float2(0.0f, 0.0f);

        float dotA = axis2D.x * pos.x + axis2D.y * pos.y;
        float rotX = (pos.x - axis2D.x * dotA) * d.z + axis2D.x * dotA;
        float rotY = (pos.y - axis2D.y * dotA) * d.z + axis2D.y * dotA;
        float rotZ = -(d.x * pos.x + d.y * pos.y);
        branchVec = float3(rotX, rotY, rotZ);
        branchXY2 = rotX * rotX + rotY * rotY;
    }

    // Branch bend preserving branch vector length
    float branchLenSq = branchXY2 + branchVec.z * branchVec.z;
    float branchLen   = sqrt(branchLenSq);
    float3 branchDir  = branchVec * rsqrt(max(NV_FOL_EPS, branchLenSq));

    float3 localWind = float3(localWindX, localWindY, localWindZ);
    float3 localWindDir = localWind * rsqrt(max(NV_FOL_EPS, dot(localWind, localWind)));
    float alignFactor = saturate(dot(branchDir, localWindDir) + 1.5f);

    float3 bentBranch = branchVec + localWind * (branchScale * alignFactor);
    float3 bentBranchDir = bentBranch * rsqrt(max(NV_FOL_EPS, dot(bentBranch, bentBranch)));
    outPosBent = float3(trunkOffset.x, trunkOffset.y, mat.pivotZ + trunkOffset.z)
               + bentBranchDir * branchLen;

    // 6-wave smoothstep leaf flutter
    float basePh = NV_FOL_TWO_PI * (instPhaseBase + vCol.g);
    float t0 = mat.leafParams.z * evalTime;
    float t1 = mat.leafParams.w * evalTime;

    float fLo = nv_fol_smooth_tri(0.333008826f * t0 + basePh, 0.0399999991f)
              + nv_fol_smooth_tri(0.289026529f * t0 + basePh, 0.0379999988f)
              + nv_fol_smooth_tri(0.496371686f * t0 + basePh, 0.0240000002f)
              - 0.050999999f;

    float fHi = nv_fol_smooth_tri(0.270176977f * t1 + basePh, 0.219999999f)
              + nv_fol_smooth_tri(0.175929204f * t1 + basePh, 0.0960000008f)
              + nv_fol_smooth_tri(0.0628318563f * t1 + basePh, 0.0579999983f)
              - 0.186999992f;

    float windDenom = mat.leafParams.y - mat.leafParams.x;
    float windNum   = windMag - mat.leafParams.x;
    float windT     = saturate((windNum == 0.0f) ? 0.0f : (windNum / windDenom));
    outFlutter      = lerp(mat.leafAmp.x * fLo, mat.leafAmp.y * fHi, windT);
}

inline float3 nv_fol_apply_prop_foliage_sway(
    float3 pos,
    float3 normal,
    float3 vCol,
    NvFolInstanceContext ctx,
    NvFolDrawMaterial mat)
{
    float3 posBent;
    float  flutter;
    nv_fol_eval_prop_sway_core(
        pos, vCol,
        ctx.windDamped, ctx.windMag, ctx.instPhaseBase, mat.gTime,
        ctx.currRow0, ctx.currRow1, ctx.currRow2, ctx.rowInvLen,
        mat, posBent, flutter);

    float3 finalLocal;
    finalLocal.x = posBent.x + (0.25f * normal.x * vCol.r) * flutter;
    finalLocal.y = posBent.y + (0.25f * normal.y * vCol.r) * flutter;
    finalLocal.z = posBent.z + (0.25f * normal.z * vCol.b) * flutter;
    return finalLocal;
}

#endif // NV_FOLIAGE_COMMON_HLSLI
