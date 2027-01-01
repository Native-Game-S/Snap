#ifndef L1_GFX_MS_COMMON_HLSLI
#define L1_GFX_MS_COMMON_HLSLI

// ============================================================================
// GTA VI Native PC — Clean-Room Geometry Mesh Shader Shared Foundation
// ============================================================================
// Route A native D3D12 SM 6.6 (ms_6_6):
//   - Zero bridges (no t255/t254/u253), zero [WaveSize(N)]
//   - Direct t3, space1 geometry buffer (all MS geometry streams are 0-biased)
//   - Exact IEEE-754 !dx.precise localPos -> worldPos -> clipPos order
//   - Single-handle heap loads + WaveReadLaneFirst scalarization of uniform CBVs
// ============================================================================

#include "rage_abi.hlsli"

static const float MS_PI          = 3.14159274f;
static const float MS_INV_255     = 0.00392156886f;   // 0x3B808081
static const float MS_INV_127     = 0.00787401572f;   // 0x3C010204
static const float MS_INV_32767   = 3.05185094e-5f;   // 0x38000100
static const float MS_INV_1023    = 0.000977517107f;  // 0x3A802008
static const float MS_2_DIV_1023  = 0.00195503421f;   // 0x3B002008
static const float MS_2_DIV_255   = 0.00784313772f;   // 0x3C008081
static const float MS_2_DIV_127   = 0.0157480314f;    // 0x3C810204
static const float MS_ANG_SCALE   = 0.00614192151f;   // 0x3BC9422C (2*PI/1023)

ByteAddressBuffer g_geom : register(t3, space1);

// ----------------------------------------------------------------------------
// 1. Descriptor Heap Helpers (Typed NULL Clamping)
// ----------------------------------------------------------------------------
inline ByteAddressBuffer ms_raw_srv(uint tableBytes, uint byteOff)
{
    uint idx = (tableBytes + byteOff) >> 5;
    return ResourceDescriptorHeap[(idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_SRV_RAW_BUF];
}

inline RageCBV ms_cbv(uint tableBytes, uint byteOff)
{
    RageCBV r;
    uint idx = (tableBytes + byteOff) >> 5;
    r.slot = (idx < RAGE_VIEW_HEAP_LIMIT) ? idx : RAGE_NULL_CBV;
    return r;
}

inline Buffer<float4> ms_bindless_typed_f4(uint rawSlot)
{
    return ResourceDescriptorHeap[(rawSlot == 0u) ? RAGE_NULL_SRV_TYPED_BUF : rawSlot];
}

inline Buffer<float4> ms_bindless_typed_f4_guarded(uint rawSlot)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(rawSlot, RAGE_NULL_SRV_TYPED_BUF)];
}

inline Texture1D<float4> ms_bindless_tex1d(uint rawSlot)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(rawSlot, RAGE_NULL_SRV_TEX1D)];
}

// ----------------------------------------------------------------------------
// 2. Meshlet Decode (Simple, SLOD-Instanced, and Full Packed-Instanced)
// ----------------------------------------------------------------------------
struct MsSimpleMeshlet
{
    uint vertCount;
    uint primCount;
    uint primTableBase;
    uint primStart;
    uint vertByteBase;
    uint instIdx;
};

// Decodes non-packed meshlet dispatch (Mode 0 / Mode 2 / Terrain / CSM) strictly on gtid == 0u
// into (vertByteBase, primStart, primTableBase, vertCount | (primCount << 16)) + outInstIdx
// for 16-20 byte groupshared broadcast + unconditional GroupMemoryBarrierWithGroupSync() before
// SetMeshOutputCounts. Eliminates 4x-128x redundant indirect/header loads and removes all
// pre-SMOC WaveReadLaneFirst(indBuf.Load) across all 207 clean-room Mesh Shaders.
inline uint4 ms_decode_meshlet_simple_lane0(
    ByteAddressBuffer meshletBuf,
    uint gidX,
    uint drawFlags,
    bool hasInstancing,
    out uint outInstIdx)
{
    uint2 hdr01 = meshletBuf.Load2(0u);
    uint numMeshlets = hdr01.x & 0x1FFFFu;

    uint meshletIdx;
    outInstIdx = 0u;
    if ((drawFlags & 0x10000000u) != 0u)
    {
        uint rawSlot = drawFlags & 1023u;
        Buffer<float4> indBuf = ms_bindless_typed_f4(rawSlot);
        uint elemIdx = ((drawFlags >> 6) & 0x1FFFF0u) + gidX;
        uint packed = asuint(indBuf.Load(elemIdx).x);
        meshletIdx = packed & 0xFFFFu;
        if (hasInstancing)
        {
            outInstIdx = packed >> 16;
        }
    }
    else
    {
        if (hasInstancing)
        {
            outInstIdx = gidX / numMeshlets;
            meshletIdx = gidX - outInstIdx * numMeshlets;
        }
        else
        {
            meshletIdx = (gidX < numMeshlets) ? gidX : 0u;
        }
    }

    uint2 ml01 = meshletBuf.Load2((meshletIdx << 4) | 12u);
    uint vertCount = (ml01.x & 127u) + 1u;
    uint primCount = ((ml01.x >> 7) & 127u) + 1u;
    uint primTableBase = ((hdr01.x << 4) & 0x1FFFF0u) | 12u;
    uint vertStart = (ml01.y & 0xFFFFu) | ((ml01.x << 2) & 0x10000u);
    uint primStart = (ml01.y >> 16) | ((ml01.x << 1) & 0x10000u);
    uint vertByteBase = primTableBase + (hdr01.y << 2) + (vertStart << 1);
    return uint4(vertByteBase, primStart, primTableBase, vertCount | (primCount << 16));
}

struct MsInstancedMeshlet
{
    uint meshletIdx;
    uint instIdx;
    uint groupVertCount;
    uint groupPrimCount;
    uint localVertIdx;
    uint localPrimIdx;
    uint primVertOffset;
    uint primTableBase;
    uint primStart;
    uint vertByteBase;
    bool validCounts;
};

// Decodes single-meshlet (packShift == 0u) instanced dispatch state on lane gtid == 0u,
// packing (instIdx, vertByteBase, primStart, vertCount | (primCount << 16)) into a uint4
// for 16-byte groupshared broadcast + GroupMemoryBarrierWithGroupSync().
//
// Root cause proven by 32 controlled RTX 4060 Ti runs (drivers 560.94 & 621.47; F8/F9/F10/F11/F12):
//   1. Without a top-level draw-uniform `if (packShift == 0u)` split, NVIDIA nvwgf2umx.dll
//      miscompiles the interleaved 4-diamond packShift CFG over indirect bufferLoad even on
//      lane 0 (causing 18+ intact rigid prop teleportations per replay in F11).
//   2. Without 16-byte groupshared + GroupMemoryBarrierWithGroupSync() broadcast from gtid == 0,
//      nvwgf2umx.dll diverges `disp` across the 4 Wave32 warps of the 128-thread workgroup
//      (causing stretched-triangle explosions in v0.1.8/F2/F5A/F7A/F7B/F8/F9/F10).
//   3. Performing indirect/header loads on gtid == 0 only + 16B LDS broadcast eliminates both
//      failure modes deterministically across all NVIDIA drivers, cuts redundant indirect loads
//      on packShift == 0 by 4x-128x, and preserves identical VGPR (91/86), LDS=1024 B, and
//      0 spills on AMD RDNA 4 (gfx1201).
inline uint4 ms_decode_meshlet_instanced_uniform_lane0(
    ByteAddressBuffer meshletBuf,
    uint gidX,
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
            ByteAddressBuffer batchBuf = ms_raw_srv(table0Bytes, 2752u);
            uint batchInfo = batchBuf.Load((drawFlags << 2) & 0x1FFFFFFCu);
            uint pageIdx = batchInfo & 0x7FFFu;
            if (pageIdx != 0x7FFFu)
            {
                ByteAddressBuffer indTableBuf = ms_raw_srv(table0Bytes, 1600u);
                rawSlot = indTableBuf.Load(2040u) & 0x07FFFFFFu;
                elemIdx = (pageIdx << 4) + gidX;
            }
            else
            {
                doIndLoad = false;
            }
        }
        else
        {
            rawSlot = drawFlags & 0x3FFu;
            elemIdx = ((drawFlags >> 6) & 0x1FFFF0u) + gidX;
        }
        if (doIndLoad)
        {
            Buffer<float4> indBuf = ms_bindless_typed_f4_guarded(rawSlot);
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
        instIdx = gidX / numMeshlets;
        meshletIdx = gidX - instIdx * numMeshlets;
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

// Decodes one packed sub-meshlet slot (instMeshletIdx = baseInstMeshletIdx + subIdx) into
// (instIdx, vertByteBase, primStart, vertCount | (primCount << 16)) for groupshared broadcast
// BEFORE the unconditional pre-SetMeshOutputCounts GroupMemoryBarrierWithGroupSync().
// Keeping all indirect bufferLoad / udiv dispatch work strictly before an unconditional
// workgroup barrier eliminates both Wave32 cross-warp SetMeshOutputCounts divergence and
// NVIDIA nvwgf2umx.dll barrier-free indirect-load miscompilation on packShift != 0 draws.
inline uint4 ms_decode_meshlet_instanced_packed_sub(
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
            ByteAddressBuffer batchBuf = ms_raw_srv(table0Bytes, 2752u);
            uint batchInfo = batchBuf.Load((drawFlags << 2) & 0x1FFFFFFCu);
            uint totalBatchedCount = batchInfo >> 15;
            outTotalBatchedCount = totalBatchedCount;
            uint maxIdx = totalBatchedCount - 1u;
            uint clampedIdx = (maxIdx < instMeshletIdx) ? maxIdx : instMeshletIdx;
            uint pageIdx = batchInfo & 0x7FFFu;
            if (pageIdx != 0x7FFFu)
            {
                ByteAddressBuffer indTableBuf = ms_raw_srv(table0Bytes, 1600u);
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
            Buffer<float4> indBuf = ms_bindless_typed_f4_guarded(rawSlot);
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

inline uint ms_load_vertex_index(ByteAddressBuffer meshletBuf, uint vertByteBase, uint localVertIdx)
{
    uint byteAddr = vertByteBase + (localVertIdx << 1);
    uint word = meshletBuf.Load(byteAddr & 0x7FFFFFFCu);
    return ((byteAddr & 2u) != 0u) ? (word >> 16) : (word & 0xFFFFu);
}

inline uint3 ms_load_tri_indices(
    ByteAddressBuffer meshletBuf,
    uint primTableBase,
    uint primStart,
    uint localPrimIdx,
    uint primVertOffset,
    uint groupVertCount)
{
    uint packed = meshletBuf.Load(primTableBase + ((primStart + localPrimIdx) << 2));
    uint i0 = (packed & 127u) + primVertOffset;
    uint i1 = ((packed >> 7) & 127u) + primVertOffset;
    uint i2 = ((packed >> 14) & 127u) + primVertOffset;
    bool oob = (i0 >= groupVertCount) || (i1 >= groupVertCount) || (i2 >= groupVertCount);
    return oob ? uint3(0u, 0u, 0u) : uint3(i0, i1, i2);
}

// ----------------------------------------------------------------------------
// 3. Vertex Stream Decoders (Direct t3, space1)
// ----------------------------------------------------------------------------
inline precise float3 ms_decode_pos_precise(uint posDesc, float3 qMin, uint qAxis, float3 qScale, uint vIdx)
{
    uint posBase   = (posDesc >> 7) & 0x1FFFFFCu;
    uint posStride = (posDesc >> 3) & 60u;
    uint2 raw      = g_geom.Load2(posBase + posStride * vIdx);

    uint uA = raw.x >> 8;
    uint uB = (raw.x & 0xFFu) | ((raw.y & 0xFFFFu) << 8);
    uint uC = raw.y >> 16;

    precise float vA = mad((float)uA, qScale.x, qMin.x);
    precise float vB = mad((float)uB, qScale.y, qMin.y);
    precise float vC = mad((float)uC, qScale.z, qMin.z);

    if (qAxis == 0u)      return float3(vC, vB, vA);
    else if (qAxis == 1u) return float3(vB, vC, vA);
    else                  return float3(vA, vB, vC);
}

inline float2 ms_decode_uv(uint uvDesc, float uvScale, uint vIdx)
{
    uint uvBase   = (uvDesc >> 7) & 0x1FFFFFCu;
    uint uvStride = (uvDesc >> 3) & 60u;
    uint uvAddr   = uvBase + uvStride * vIdx;
    if ((uvDesc & 15u) == 2u)
    {
        return g_geom.Load<float2>(uvAddr);
    }
    uint packed = g_geom.Load(uvAddr);
    int sx = (int)(packed << 16) >> 16;
    int sy = (int)packed >> 16;
    float u = max((float)sx * MS_INV_32767, -1.0f) * uvScale;
    float v = max((float)sy * MS_INV_32767, -1.0f) * uvScale;
    return float2(u, v);
}

inline float4 ms_decode_color4(uint colDesc, uint vIdx)
{
    uint colBase   = (colDesc >> 7) & 0x1FFFFFCu;
    uint colStride = (colDesc >> 3) & 60u;
    uint colAddr   = colBase + colStride * vIdx;
    if ((colDesc & 15u) == 6u)
    {
        uint c = g_geom.Load(colAddr);
        return float4(
            (float)(c & 255u),
            (float)((c >> 8) & 255u),
            (float)((c >> 16) & 255u),
            (float)(c >> 24)) * MS_INV_255;
    }
    return g_geom.Load<float4>(colAddr);
}

inline float ms_decode_color_b(uint colDesc, uint vIdx)
{
    uint colBase   = (colDesc >> 7) & 0x1FFFFFCu;
    uint colStride = (colDesc >> 3) & 60u;
    uint colAddr   = colBase + colStride * vIdx;
    if ((colDesc & 15u) == 6u)
    {
        uint c = g_geom.Load(colAddr);
        return (float)((c >> 16) & 255u) * MS_INV_255;
    }
    return g_geom.Load<float>(colAddr + 8u);
}

inline float3 ms_oct_decode(float2 oct)
{
    float z = 1.0f - abs(oct.x) - abs(oct.y);
    float t = saturate(-z);
    float x = oct.x + ((oct.x >= 0.0f) ? -t : t);
    float y = oct.y + ((oct.y >= 0.0f) ? -t : t);
    float invLen = rsqrt(x * x + y * y + z * z);
    return float3(x, y, z) * invLen;
}

inline void ms_decode_tangent_frame(
    uint tanDesc,
    uint vIdx,
    out float3 outNormal,
    out float3 outTangent,
    out float outBitanSign)
{
    uint tanBase   = (tanDesc >> 7) & 0x1FFFFFCu;
    uint tanStride = (tanDesc >> 3) & 60u;
    uint packed    = g_geom.Load(tanBase + tanStride * vIdx);

    outBitanSign = (((packed >> 30) & 1u) != 0u) ? -1.0f : 1.0f;

    if ((int)packed < 0)
    {
        float2 nOct = mad(float2((float)(packed & 1023u), (float)((packed >> 10) & 1023u)), MS_2_DIV_1023, -1.0f);
        outNormal = ms_oct_decode(nOct);

        float ang = mad((float)((packed >> 20) & 1023u), MS_ANG_SCALE, -MS_PI);
        float s = (outNormal.z >= 0.0f) ? 1.0f : -1.0f;
        float invA = 1.0f / (s + outNormal.z);
        float sx = s * outNormal.x;
        float nxInv = outNormal.x * invA;
        float nyInv = outNormal.y * invA;
        float nxnyInv = nyInv * outNormal.x;

        float3 b1 = float3(nxInv * sx - 1.0f, s * nxnyInv, sx);
        float3 b2 = float3(nxnyInv, nyInv * outNormal.y - s, outNormal.y);

        float sAng, cAng;
        sincos(ang, sAng, cAng);
        outTangent = b1 * cAng - b2 * sAng;
    }
    else
    {
        float2 nOct = mad(float2((float)(packed & 255u), (float)((packed >> 8) & 255u)), MS_2_DIV_255, -1.0f);
        outNormal = ms_oct_decode(nOct);

        float2 tOct = mad(float2((float)((packed >> 16) & 127u), (float)((packed >> 23) & 127u)), MS_2_DIV_127, -1.0f);
        outTangent = ms_oct_decode(tOct);
    }
}

// ----------------------------------------------------------------------------
// 4. Palette LUT, UV Transform, Sector Cam-Rel, and F16 Quantization Helpers
// ----------------------------------------------------------------------------
inline float4 ms_sample_palette(uint palSlot, uint rowIdx, float colB)
{
    Texture1D<float4> palTex = ms_bindless_tex1d(palSlot);
    uint texW;
    palTex.GetDimensions(texW);
    uint wMasked   = ((texW - 1u) & 0xFFFFu) + 1u;
    uint low3      = wMasked & 7u;
    uint colStride = 256u >> low3;
    uint numRows   = wMasked >> ((8u - low3) & 31u);
    uint clampedR  = (rowIdx >= numRows) ? (numRows - 1u) : rowIdx;
    uint colIdx    = (uint)mad(255.0f, colB, 0.5f);
    return palTex.Load(int2((int)(clampedR * colStride + colIdx), 0));
}

inline void ms_load_uv_xform(
    uint table0Bytes,
    uint uvSpeciesIdx,
    float uvIdxF,
    out float3 row0,
    out float3 row1)
{
    if (uvIdxF >= 0.0f)
    {
        uint uvIdx = (uint)uvIdxF;
        uint base = uvSpeciesIdx * 96u + uvIdx * 12u;
        ByteAddressBuffer uvBuf = ms_raw_srv(table0Bytes, 1536u);
        row0 = uvBuf.Load<float3>(base);
        row1 = uvBuf.Load<float3>(base + 48u);
    }
    else
    {
        row0 = float3(1.0f, 0.0f, 0.0f);
        row1 = float3(0.0f, 1.0f, 0.0f);
    }
}

inline float2 ms_apply_uv_xform(float2 uv, float3 row0, float3 row1)
{
    return float2(
        mad(row0.x, uv.x, mad(row0.y, uv.y, row0.z)),
        mad(row1.x, uv.x, mad(row1.y, uv.y, row1.z)));
}

inline precise float3 ms_sector_cam_rel_precise(float3 matTrans, float3 camSecOrigin, float2 secXY)
{
    precise float tX = trunc(matTrans.x * 0.03125f);
    precise float tY = trunc(matTrans.y * 0.03125f);
    precise float remX = mad(-32.0f, tX, matTrans.x - camSecOrigin.x);
    precise float remY = mad(-32.0f, tY, matTrans.y - camSecOrigin.y);
    return float3(
        mad(32.0f, tX - secXY.x, remX),
        mad(32.0f, tY - secXY.y, remY),
        matTrans.z - camSecOrigin.z);
}

inline float3 ms_sector_cam_rel(float3 matTrans, float3 camSecOrigin, float2 secXY)
{
    float tX = trunc(matTrans.x * 0.03125f);
    float tY = trunc(matTrans.y * 0.03125f);
    float remX = mad(-32.0f, tX, matTrans.x - camSecOrigin.x);
    float remY = mad(-32.0f, tY, matTrans.y - camSecOrigin.y);
    return float3(
        mad(32.0f, tX - secXY.x, remX),
        mad(32.0f, tY - secXY.y, remY),
        matTrans.z - camSecOrigin.z);
}

inline float3 ms_quantize_f16_3(float3 v)
{
    return float3(
        f16tof32(f32tof16(v.x)),
        f16tof32(f32tof16(v.y)),
        f16tof32(f32tof16(v.z)));
}

#endif // L1_GFX_MS_COMMON_HLSLI
