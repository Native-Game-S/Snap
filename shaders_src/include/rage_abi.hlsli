#ifndef RAGE_ABI_HLSLI
#define RAGE_ABI_HLSLI

// ============================================================================
// Route A: Zero runtime changes, matching rpf9_cooker::Rts0Pool (PC_ROOT_WORDS = 36),
// runtime/native/src/{cmdlist.rs, descriptors.rs:1145-1191}, and
// gfx10_dxil/src/emit/shader.rs:16-42, 486-540 binding & Typed NULL contracts.
// ============================================================================

#define RAGE_VIEW_HEAP_LIMIT         997920u
#define RAGE_TYPED_NULL_BASE         997920u
#define RAGE_SAMPLER_HEAP_MAX        2047u

// 32 Typed NULL descriptor slots (SRV: +0..+15, UAV: +16..+31)
#define RAGE_NULL_SRV_TYPED_UINT     (RAGE_TYPED_NULL_BASE + 0u)   // TypedBuffer<UINT> (R32G32B32A32_UINT)
#define RAGE_NULL_SRV_TEX1D          (RAGE_TYPED_NULL_BASE + 1u)
#define RAGE_NULL_SRV_TEX2D          (RAGE_TYPED_NULL_BASE + 2u)
#define RAGE_NULL_SRV_TEX2DMS        (RAGE_TYPED_NULL_BASE + 3u)
#define RAGE_NULL_SRV_TEX3D          (RAGE_TYPED_NULL_BASE + 4u)
#define RAGE_NULL_SRV_TEXCUBE        (RAGE_TYPED_NULL_BASE + 5u)
#define RAGE_NULL_SRV_TEX1D_ARR      (RAGE_TYPED_NULL_BASE + 6u)
#define RAGE_NULL_SRV_TEX2D_ARR      (RAGE_TYPED_NULL_BASE + 7u)
#define RAGE_NULL_SRV_TEX2DMS_ARR    (RAGE_TYPED_NULL_BASE + 8u)
#define RAGE_NULL_SRV_TEXCUBE_ARR    (RAGE_TYPED_NULL_BASE + 9u)
#define RAGE_NULL_SRV_TYPED_BUF      (RAGE_TYPED_NULL_BASE + 10u)  // TypedBuffer<float4>
#define RAGE_NULL_SRV_RAW_BUF        (RAGE_TYPED_NULL_BASE + 11u)  // DXIL ResourceKind::RawBuffer = 11 (997931)
#define RAGE_NULL_CBV                (RAGE_TYPED_NULL_BASE + 13u)  // DXIL ResourceKind::CBuffer = 13 (997933)
#define RAGE_NULL_SRV_RTAS           (RAGE_TYPED_NULL_BASE + 15u)  // RaytracingAccelerationStructure
#define RAGE_NULL_UAV_TYPED_UINT     (RAGE_TYPED_NULL_BASE + 16u)  // RWTypedBuffer<UINT>
#define RAGE_NULL_UAV_TEX1D          (RAGE_TYPED_NULL_BASE + 17u)
#define RAGE_NULL_UAV_TEX2D          (RAGE_TYPED_NULL_BASE + 18u)
#define RAGE_NULL_UAV_TEX3D          (RAGE_TYPED_NULL_BASE + 20u)
#define RAGE_NULL_UAV_TEX1D_ARR      (RAGE_TYPED_NULL_BASE + 22u)
#define RAGE_NULL_UAV_TEX2D_ARR      (RAGE_TYPED_NULL_BASE + 23u)
#define RAGE_NULL_UAV_TYPED_BUF      (RAGE_TYPED_NULL_BASE + 26u)  // RWTypedBuffer<float4>
#define RAGE_NULL_UAV_RAW_BUF        (RAGE_TYPED_NULL_BASE + 27u)  // 16 + 11 = 27 (997947)

// Param 0: 36 x 32-bit root constants (b0, space0)
cbuffer RageRootConstants : register(b0, space0)
{
    uint4 g_rage_table_base_bytes; // ud[0..3]: View table slot*32, Sampler table slot*16
    uint4 g_rage_inline_0;         // ud[4..7]
    uint4 g_rage_inline_1;         // ud[8..11]
    uint4 g_rage_inline_2;         // ud[12..15]
    uint4 g_rage_inline_3;         // ud[16..19]
    uint4 g_rage_inline_4;         // ud[20..23]
    uint4 g_rage_inline_5;         // ud[24..27]
    uint4 g_rage_root_srv_bias;    // ud[28..31]: t0..t3 raw GPU VA (va & 15) byte bias
    uint4 g_rage_reserved;         // ud[32..35]
};

// 1) Descriptor-table base indexing: permits valid POOL0 slot 0, clamps >= RAGE_VIEW_HEAP_LIMIT
inline uint rage_table_view_slot(uint table_base_bytes, uint slot_in_table, uint null_slot)
{
    uint idx = (table_base_bytes >> 5) + slot_in_table;
    return (idx < RAGE_VIEW_HEAP_LIMIT) ? idx : null_slot;
}

// 2) Bindless dynamic handle indexing: guard_zero (0 and >= limit both clamp to Typed NULL)
inline uint rage_bindless_view_slot(uint raw_slot, uint null_slot)
{
    return ((raw_slot - 1u) < (RAGE_VIEW_HEAP_LIMIT - 1u)) ? raw_slot : null_slot;
}

// 3) Sampler heap indexing: clamps to max 2047
inline uint rage_sampler_slot(uint table_base_bytes, uint slot_in_table)
{
    return min((table_base_bytes >> 4) + slot_in_table, RAGE_SAMPLER_HEAP_MAX);
}

inline uint rage_bindless_sampler_slot(uint raw_slot)
{
    return min(raw_slot, RAGE_SAMPLER_HEAP_MAX);
}

// Route A core: native D3D12 CBVs (`ConstantBuffer<RageCBData>` -> cbufferLoadLegacy / LDC)
// and RAW ByteAddressBuffer SRVs/UAVs.
struct RageCBData { uint4 d[4096]; };

struct RageCBV
{
    uint slot;

    uint Load(uint off)
    {
        ConstantBuffer<RageCBData> cb = ResourceDescriptorHeap[slot];
        return cb.d[off >> 4][(off >> 2) & 3u];
    }

    uint2 Load2(uint off)
    {
        ConstantBuffer<RageCBData> cb = ResourceDescriptorHeap[slot];
        uint r = off >> 4;
        uint c = (off >> 2) & 3u;
        if (c == 0u) return cb.d[r].xy;
        if (c == 1u) return cb.d[r].yz;
        if (c == 2u) return cb.d[r].zw;
        return uint2(cb.d[r].w, cb.d[r + 1u].x);
    }

    uint3 Load3(uint off)
    {
        ConstantBuffer<RageCBData> cb = ResourceDescriptorHeap[slot];
        uint r = off >> 4;
        uint c = (off >> 2) & 3u;
        if (c == 0u) return cb.d[r].xyz;
        if (c == 1u) return cb.d[r].yzw;
        if (c == 2u) return uint3(cb.d[r].zw, cb.d[r + 1u].x);
        return uint3(cb.d[r].w, cb.d[r + 1u].xy);
    }

    uint4 Load4(uint off)
    {
        ConstantBuffer<RageCBData> cb = ResourceDescriptorHeap[slot];
        uint r = off >> 4;
        uint c = (off >> 2) & 3u;
        if (c == 0u) return cb.d[r];
        if (c == 1u) return uint4(cb.d[r].yzw, cb.d[r + 1u].x);
        if (c == 2u) return uint4(cb.d[r].zw, cb.d[r + 1u].xy);
        return uint4(cb.d[r].w, cb.d[r + 1u].xyz);
    }

    template<typename T> T Load(uint off);
};

template<> float  RageCBV::Load<float>(uint off)  { return asfloat(Load(off)); }
template<> int    RageCBV::Load<int>(uint off)    { return asint(Load(off)); }
template<> uint   RageCBV::Load<uint>(uint off)   { return Load(off); }
template<> float2 RageCBV::Load<float2>(uint off) { return asfloat(Load2(off)); }
template<> int2   RageCBV::Load<int2>(uint off)   { return asint(Load2(off)); }
template<> uint2  RageCBV::Load<uint2>(uint off)  { return Load2(off); }
template<> float3 RageCBV::Load<float3>(uint off) { return asfloat(Load3(off)); }
template<> int3   RageCBV::Load<int3>(uint off)   { return asint(Load3(off)); }
template<> uint3  RageCBV::Load<uint3>(uint off)  { return Load3(off); }
template<> float4 RageCBV::Load<float4>(uint off) { return asfloat(Load4(off)); }
template<> int4   RageCBV::Load<int4>(uint off)   { return asint(Load4(off)); }
template<> uint4  RageCBV::Load<uint4>(uint off)  { return Load4(off); }

inline RageCBV rage_cbv(uint table_base_bytes, uint slot_in_table)
{
    RageCBV r;
    r.slot = rage_table_view_slot(table_base_bytes, slot_in_table, RAGE_NULL_CBV);
    return r;
}

inline ByteAddressBuffer rage_raw_srv(uint table_base_bytes, uint slot_in_table)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot_in_table, RAGE_NULL_SRV_RAW_BUF)];
}

inline RWByteAddressBuffer rage_raw_uav(uint table_base_bytes, uint slot_in_table)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot_in_table, RAGE_NULL_UAV_RAW_BUF)];
}

template<typename T>
inline T rage_load_cbv(ByteAddressBuffer buf, uint byte_offset)
{
    return buf.Load<T>(byte_offset);
}

template<typename T>
inline T rage_load_cbv(RageCBV buf, uint byte_offset)
{
    return buf.Load<T>(byte_offset);
}

template<typename T>
inline T rage_load_struct(ByteAddressBuffer buf, uint elem_index, uint elem_stride_bytes)
{
    return buf.Load<T>(elem_index * elem_stride_bytes);
}

#ifdef RAGE_USE_ROOT_SRV_T3
ByteAddressBuffer g_rage_root_t3 : register(t3, space1);
template<typename T>
inline T rage_load_t3(uint byte_offset)
{
    return g_rage_root_t3.Load<T>(byte_offset + g_rage_root_srv_bias.w);
}
#endif

// Unfold 2D-folded 1D GroupId (used by both t244 EI consumers and 4 ConsumerDirectFoldX4 shaders without t244)
inline uint rage_unfold_1d_gid(uint3 gid)
{
    return (gid.x << 2) | gid.y;
}

// R2-04 2D-folded EI consumer tail-group early exit via Root SRV t244, space1 (cmdlist.rs:3401-3411)
#ifdef RAGE_USE_EI_ARGS_T244
ByteAddressBuffer g_rage_ei_args : register(t244, space1);
inline bool rage_ei_tail_should_exit(uint linear_gid, uint n_byte_off)
{
    return linear_gid >= g_rage_ei_args.Load(n_byte_off); // Mode A: 0u, Mode B: 12u
}
#endif

// R2-04 Mode A producer helpers: keep +0 untouched, maintain folded slot at +16
inline void rage_ei_mode_a_clear_slot(RWByteAddressBuffer args_uav, uint base_off)
{
    args_uav.Store3(base_off, uint3(0u, 1u, 1u));
    args_uav.Store3(base_off + 16u, uint3(0u, 4u, 1u));
}

inline uint rage_ei_mode_a_atomic_add(RWByteAddressBuffer args_uav, uint base_off, uint delta)
{
    uint prev = 0u, dummy = 0u;
    args_uav.InterlockedAdd(base_off, delta, prev);
    args_uav.InterlockedMax(base_off + 16u, (prev + delta + 3u) >> 2, dummy);
    return prev;
}

// 4K Scattering 9-bit tileY unpack (shared by all 64 CS_Gather*_Classified* shaders)
inline uint rage_scat_unpack_tile_y_9bit(uint packed)
{
    return (packed >> 8) & 0x1FFu;
}

#ifdef RAGE_USE_RTAS_T224
RaytracingAccelerationStructure g_rage_tlas_main : register(t224, space1);
#endif

#endif // RAGE_ABI_HLSLI
