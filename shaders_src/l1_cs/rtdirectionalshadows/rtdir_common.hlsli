#ifndef RTDIR_COMMON_HLSLI
#define RTDIR_COMMON_HLSLI

// ============================================================================
// Clean-Room Shared Library for RAGE Raytraced Directional Shadows (14 CS)
// ============================================================================
// Implements:
//   - Route A bindless resource accessors (zero runtime bridge, zero hooks)
//   - Wave64 / Wave32 / WARP-Wave4 safe 32-lane threadgroup reductions & quad reads
//   - 12-bit octahedral GBuffer normal decoding
//   - Signed R9G9B9E5 velocity decoding
//   - True per-triangle non-opaque candidate evaluation for BOTH:
//       (a) Planar tree cards (mat.w1 & 0x20)
//       (b) Meshlet alpha-cutout geometry (mat.w0 & 0x100, cls=0/3: sign poles,
//           chain-link fences, railings, foliage) via meshlet index decode +
//           vertex UV interpolation (R32G32F / SNORM16x2) + diffuse alpha test
//       (c) Procedural foliage fallback ((mat.w0 & 7) == 3)
//     while rejecting glass / decals / portals / water ((mat.w0 & 0x3CA00) != 0).
// ============================================================================

#include "rage_abi.hlsli"

// --- Typed table-slot resource helpers (all wave-uniform indices) ---

static inline Texture2D<float4> rtdir_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture2D<uint4> rtdir_tex2d_u4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture2D<uint> rtdir_tex2d_u1(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Buffer<uint> rtdir_tbuf_u1(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TYPED_UINT)];
}

static inline RWBuffer<uint> rtdir_rwtbuf_u1(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TYPED_UINT)];
}

static inline RWTexture2D<uint> rtdir_rwtex2d_u1(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline RWTexture2D<float4> rtdir_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

// --- Wave64 / Wave32 / WARP-Wave4 safe 32-lane TG helpers ---
// Contract: Caller threadgroup is [numthreads(8, 4, 1)] (32 threads).
//           No lane may return early before the last rtdir_tg_* call.

groupshared uint gs_rtdir_u32[32];

static inline uint rtdir_tg_countbits(bool cond, uint tid)
{
    if (WaveGetLaneCount() >= 32u)
    {
        return WaveActiveCountBits(cond);
    }
    gs_rtdir_u32[tid] = cond ? 1u : 0u;
    GroupMemoryBarrierWithGroupSync();
    uint sum = 0u;
    [unroll]
    for (uint i = 0u; i < 32u; ++i)
    {
        sum += gs_rtdir_u32[i];
    }
    GroupMemoryBarrierWithGroupSync();
    return sum;
}

static inline bool rtdir_tg_any(bool cond, uint tid)
{
    if (WaveGetLaneCount() >= 32u)
    {
        return WaveActiveAnyTrue(cond);
    }
    return rtdir_tg_countbits(cond, tid) != 0u;
}

static inline float rtdir_tg_sum_f32(float val, uint tid)
{
    if (WaveGetLaneCount() >= 32u)
    {
        return WaveActiveSum(val);
    }
    gs_rtdir_u32[tid] = asuint(val);
    GroupMemoryBarrierWithGroupSync();
    float sum = 0.0f;
    [unroll]
    for (uint i = 0u; i < 32u; ++i)
    {
        sum += asfloat(gs_rtdir_u32[i]);
    }
    GroupMemoryBarrierWithGroupSync();
    return sum;
}

static inline uint rtdir_tg_read_first_active_u32(uint val, bool active_lane, uint tid)
{
    if (WaveGetLaneCount() >= 32u)
    {
        uint mask = WaveActiveBallot(active_lane).x;
        uint first_lane = (mask != 0u) ? firstbitlow(mask) : 0u;
        return WaveReadLaneAt(val, first_lane);
    }
    gs_rtdir_u32[tid] = active_lane ? (tid + 1u) : 64u;
    GroupMemoryBarrierWithGroupSync();
    uint first_p1 = 64u;
    [unroll]
    for (uint i = 0u; i < 32u; ++i)
    {
        first_p1 = min(first_p1, gs_rtdir_u32[i]);
    }
    GroupMemoryBarrierWithGroupSync();
    gs_rtdir_u32[tid] = val;
    GroupMemoryBarrierWithGroupSync();
    uint first_lane = (first_p1 <= 32u) ? (first_p1 - 1u) : 0u;
    uint out_v = gs_rtdir_u32[first_lane];
    GroupMemoryBarrierWithGroupSync();
    return out_v;
}

// Reads all 4 lanes in the 4-lane horizontal quad (tid & ~3) + {0, 1, 2, 3}.
// Even on WARP Wave4, all 4 lanes lie in one wave, and WaveGetLaneCount() >= 4u always holds,
// so WaveReadLaneAt on (lane & ~3) | k is valid; we use groupshared fallback if < 4u.
static inline uint4 rtdir_quad_gather_u32(uint val, uint tid)
{
    if (WaveGetLaneCount() >= 4u)
    {
        uint lane = WaveGetLaneIndex();
        uint qbase = lane & ~3u;
        return uint4(
            WaveReadLaneAt(val, qbase + 0u),
            WaveReadLaneAt(val, qbase + 1u),
            WaveReadLaneAt(val, qbase + 2u),
            WaveReadLaneAt(val, qbase + 3u));
    }
    gs_rtdir_u32[tid] = val;
    GroupMemoryBarrierWithGroupSync();
    uint qbase = tid & ~3u;
    uint4 r = uint4(
        gs_rtdir_u32[qbase + 0u],
        gs_rtdir_u32[qbase + 1u],
        gs_rtdir_u32[qbase + 2u],
        gs_rtdir_u32[qbase + 3u]);
    GroupMemoryBarrierWithGroupSync();
    return r;
}

// --- Math / Packing Utilities ---

// Decode 24-bit (12+12) octahedral normal stored across 3 UNORM8 channels.
static inline float3 rtdir_decode_oct12(float3 rgb_unorm)
{
    uint b0 = uint(rgb_unorm.x * 255.0f);
    uint b1 = uint(rgb_unorm.y * 255.0f);
    uint b2 = uint(rgb_unorm.z * 255.0f);
    uint packed = b0 | (b1 << 8) | (b2 << 16);
    float ox = mad(0.00048840052f, float(packed & 4095u), -1.0f);
    float oy = mad(0.00048840052f, float((packed >> 12) & 4095u), -1.0f);
    float oz = 1.0f - abs(ox) - abs(oy);
    float t  = saturate(-oz);
    ox += (ox >= 0.0f) ? -t : t;
    oy += (oy >= 0.0f) ? -t : t;
    return normalize(float3(ox, oy, oz));
}

// Decode signed R9G9B9E5 (1 sign bit + 8-bit mantissa shifted by 1 per component, 5-bit shared exp bias 24).
static inline float3 rtdir_decode_srgb9e5(uint packed)
{
    int exp_i = int(packed >> 27) - 24;
    float scale = exp2(float(exp_i));

    uint c0 = packed;
    uint c1 = packed >> 9;
    uint c2 = packed >> 18;

    float sx = ((c0 & 1u) != 0u) ? -1.0f : 1.0f;
    float sy = ((c1 & 1u) != 0u) ? -1.0f : 1.0f;
    float sz = ((c2 & 1u) != 0u) ? -1.0f : 1.0f;

    float mx = float(c0 & 510u);
    float my = float(c1 & 510u);
    float mz = float(c2 & 510u);

    return float3(sx * mx, sy * my, sz * mz) * scale;
}

// Pack R16_UINT shadow output: bits [7:0] = sqrt(vis)*255, bits [11:8] = min(count, 15).
static inline uint rtdir_pack_shadow_u16(float vis, float sample_count, bool write_count)
{
    uint v8 = uint(mad(255.0f, sqrt(saturate(vis)), 0.5f));
    if (!write_count)
    {
        return v8;
    }
    uint c4 = min(uint(sample_count + 0.5f), 15u);
    return (c4 << 8) | v8;
}

// Linearize reverse-Z depth with stencil sign convention:
// Negative linZ marks special surfaces (stencil&3 == 1, stencil&7 == 2, or (stencil>>6)&1 == 1).
static inline float rtdir_linearize_depth_signed(float raw_depth, uint stencil, float z_num, float z_den_p1)
{
    float z = z_num * rcp(z_den_p1 - raw_depth);
    bool is_neg = ((stencil & 3u) == 1u) || ((stencil & 7u) == 2u) || (((stencil >> 6) & 1u) != 0u);
    return is_neg ? -z : z;
}

// Decode 3 triangle vertex indices from a RAGE meshlet raw buffer.
static inline uint3 rtdir_decode_meshlet_tri(ByteAddressBuffer mesh_buf, uint prim_idx)
{
    uint2 mhdr = mesh_buf.Load2(0u);
    uint tri_table_off = ((mhdr.x << 4) & 0x1FFFF0u) | 12u;
    uint tri_word      = mesh_buf.Load(tri_table_off + (prim_idx << 2));
    uint mlet_off      = ((tri_word >> 17) & 0x7FF0u) + 12u;
    uint2 mlet_desc    = mesh_buf.Load2(mlet_off);
    uint vbase         = ((mlet_desc.x << 2) & 0x10000u) | (mlet_desc.y & 0xFFFFu);
    uint idx_base      = tri_table_off + (mhdr.y << 2) + (vbase << 1);

    uint b0 = idx_base + ((tri_word << 1) & 0xFEu);
    uint b1 = idx_base + ((tri_word >> 6) & 0xFEu);
    uint b2 = idx_base + ((tri_word >> 13) & 0xFEu);

    uint w0 = mesh_buf.Load(b0 & ~3u);
    uint w1 = mesh_buf.Load(b1 & ~3u);
    uint w2 = mesh_buf.Load(b2 & ~3u);

    uint i0 = (w0 >> (((b0 >> 1) & 1u) * 16u)) & 0xFFFFu;
    uint i1 = (w1 >> (((b1 >> 1) & 1u) * 16u)) & 0xFFFFu;
    uint i2 = (w2 >> (((b2 >> 1) & 1u) * 16u)) & 0xFFFFu;
    return uint3(i0, i1, i2);
}

// Decode a single vertex UV from a RAGE RT vertex buffer (header +12 descriptor, +124 SNORM scale).
static inline float2 rtdir_load_vertex_uv(ByteAddressBuffer vb_buf, uint uv_fmt, uint uv_stride, uint uv_base, float snorm_scale, uint vi)
{
    uint off = uv_base + vi * uv_stride;
    if (uv_fmt == 2u)
    {
        return asfloat(vb_buf.Load2(off));
    }
    uint p = vb_buf.Load(off);
    int su = int(p << 16) >> 16;
    int sv = int(p) >> 16;
    float u = max(float(su) * (1.0f / 32767.0f), -1.0f);
    float v = max(float(sv) * (1.0f / 32767.0f), -1.0f);
    return float2(u, v) * snorm_scale;
}

// ============================================================================
// Non-Opaque Candidate Evaluation (Core Root-Cause Fix for All 14 Shaders)
// ============================================================================
// Evaluates whether a non-opaque TLAS triangle candidate blocks direct sunlight:
//   1. Planar tree card (w1 & 0x20): world-space plane projection -> card atlas .g >= athr.
//   2. Meshlet alpha-cutout (w0 & 0x100, excluding glass/decal/water/portal 0x3CA00):
//      decodes meshlet triangle indices (with w1 & 0x40 winding swap), fetches vertex UVs,
//      barycentrically interpolates + applies material uvSO, samples diffuse .a >= athr.
//   3. Procedural foliage ((w0 & 7) == 3) without meshlet cutout: solid blocker.
//   4. All other non-opaque classes (glass, decals, portals, water): transparent (returns false).
static inline bool rtdir_eval_non_opaque_candidate(
    uint ud0_bytes,
    uint inst_contrib,
    uint geom_idx,
    uint prim_idx,
    float3 hit_pos,
    float2 bary,
    SamplerState s_card_clamp,
    SamplerState s_cutout,
    bool wrap_cutout_uv,
    inout uint cutout_misses)
{
    ByteAddressBuffer mat_buf = rage_raw_srv(ud0_bytes, 8u);
    uint mat_idx = (inst_contrib & 0x3FFFu) + (geom_idx & 0xFFFFFFu);
    uint mat_off = mat_idx * 116u;

    uint2 w01 = mat_buf.Load2(mat_off);
    uint w0 = w01.x;
    uint w1 = w01.y;

    // 1) Planar tree cards (foliage billboards)
    if ((w1 & 0x20u) != 0u)
    {
        float athr = asfloat(mat_buf.Load(mat_off + 84u));
        uint card_local = prim_idx & 1023u;
        uint card_inst  = (prim_idx >> 10) & 8191u;

        ByteAddressBuffer card_inst_buf   = rage_raw_srv(ud0_bytes, 1u);
        ByteAddressBuffer card_planes_buf = rage_raw_srv(ud0_bytes, 21u);

        uint atlas_slot = card_inst_buf.Load(card_inst * 68u + 48u) & 0x07FFFFFFu;
        uint plane_base = card_inst_buf.Load(card_inst * 68u + 60u) >> 16;
        uint plane_off  = (plane_base + card_local) << 5;

        float4 pU = asfloat(card_planes_buf.Load4(plane_off));
        float4 pV = asfloat(card_planes_buf.Load4(plane_off + 16u));

        float u = dot(pU.xyz, hit_pos) + pU.w;
        float v = dot(pV.xyz, hit_pos) + pV.w;

        Texture2D<float4> atlas_tex = ResourceDescriptorHeap[NonUniformResourceIndex(
            rage_bindless_view_slot(atlas_slot, RAGE_NULL_SRV_TEX2D))];
        float g_val = f16tof32(f32tof16(atlas_tex.SampleLevel(s_card_clamp, float2(u, v), 0.0f).g));
        return (g_val >= athr);
    }

    // 2) Meshlet alpha-cutout geometry (sign poles, fences, railings, alpha-tested props & leaves)
    //    Exclude translucent glass / decal / water / portal flags (0x200 | 0x800 | 0x3C000 = 0x3CA00).
    if (((w0 & 0x100u) != 0u) && ((w0 & 0x3CA00u) == 0u))
    {
        uint2 srv_pair = mat_buf.Load2(mat_off + 12u);
        uint mesh_srv  = srv_pair.x & 0x07FFFFFFu;
        uint vb_srv    = srv_pair.y & 0x07FFFFFFu;
        uint flags18   = mat_buf.Load(mat_off + 24u);
        uint diff_srv  = mat_buf.Load(mat_off + 52u) & 0x07FFFFFFu;

        if (((flags18 & 0x80000000u) != 0u) && (mesh_srv != 0u) && (vb_srv != 0u) && (diff_srv != 0u))
        {
            if (cutout_misses >= 16u)
            {
                return false;
            }

            ByteAddressBuffer mesh_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
                rage_bindless_view_slot(mesh_srv, RAGE_NULL_SRV_RAW_BUF))];
            ByteAddressBuffer vb_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
                rage_bindless_view_slot(vb_srv, RAGE_NULL_SRV_RAW_BUF))];

            uint uv_desc = vb_buf.Load(12u);
            uint uv_stride = (uv_desc >> 3) & 60u;
            if (uv_stride == 0u)
            {
                return ((w0 & 7u) == 3u);
            }
            uint uv_fmt  = uv_desc & 15u;
            uint uv_base = (uv_desc >> 7) & 0x1FFFFFCu;
            float snorm_scale = (uv_fmt == 2u) ? 1.0f : asfloat(vb_buf.Load(124u));

            uint3 tri = rtdir_decode_meshlet_tri(mesh_buf, prim_idx);
            if ((w1 & 0x40u) != 0u)
            {
                uint tmp = tri.x;
                tri.x = tri.z;
                tri.z = tmp;
            }

            float2 uv0 = rtdir_load_vertex_uv(vb_buf, uv_fmt, uv_stride, uv_base, snorm_scale, tri.x);
            float2 uv1 = rtdir_load_vertex_uv(vb_buf, uv_fmt, uv_stride, uv_base, snorm_scale, tri.y);
            float2 uv2 = rtdir_load_vertex_uv(vb_buf, uv_fmt, uv_stride, uv_base, snorm_scale, tri.z);

            float w_bary0 = 1.0f - bary.x - bary.y;
            float2 uv = w_bary0 * uv0 + bary.x * uv1 + bary.y * uv2;

            float4 uv_so = asfloat(mat_buf.Load4(mat_off + 68u));
            float  athr  = asfloat(mat_buf.Load(mat_off + 84u));
            uv = mad(uv, uv_so.xy, uv_so.zw);
            if (wrap_cutout_uv)
            {
                uv = frac(uv);
            }

            Texture2D<float4> diff_tex = ResourceDescriptorHeap[NonUniformResourceIndex(
                rage_bindless_view_slot(diff_srv, RAGE_NULL_SRV_TEX2D))];
            float alpha = diff_tex.SampleLevel(s_cutout, uv, 0.0f).a;
            if (alpha >= athr)
            {
                return true;
            }
            cutout_misses += 1u;
            return false;
        }

        // Procedural foliage without meshlet cutout metadata (e.g., w1=0x10 cards/branches)
        if ((w0 & 7u) == 3u)
        {
            return true;
        }
        return false;
    }

    // 3) Non-cutout procedural foliage fallback
    return ((w0 & 7u) == 3u);
}

// Compute blocker velocity speed and foliage flag from a committed TLAS triangle hit.
static inline void rtdir_eval_hit_blocker_motion(
    uint ud0_bytes,
    uint mat_idx,
    uint prim_idx,
    float2 bary,
    out float out_speed,
    out bool out_is_foliage)
{
    ByteAddressBuffer mat_buf    = rage_raw_srv(ud0_bytes, 8u);
    ByteAddressBuffer global_cb  = rage_raw_srv(ud0_bytes, 10u);

    uint mat_off = mat_idx * 116u;
    uint w0 = mat_buf.Load(mat_off + 0u);
    uint w2 = mat_buf.Load(mat_off + 8u);
    uint curr_frame_tag = global_cb.Load(1808u);

    float speed = 0.0f;
    if (w2 == curr_frame_tag)
    {
        uint w1 = mat_buf.Load(mat_off + 4u);
        if ((w1 & 8u) != 0u)
        {
            speed = 1.0f;
        }
        else
        {
            uint vel_srv = mat_buf.Load(mat_off + 20u) & 0x07FFFFFFu;
            if (vel_srv == 0u)
            {
                uint rigid_packed = mat_buf.Load(mat_off + 88u);
                speed = saturate(length(rtdir_decode_srgb9e5(rigid_packed)));
            }
            else
            {
                uint mesh_srv = mat_buf.Load(mat_off + 12u) & 0x07FFFFFFu;
                uint flags18  = mat_buf.Load(mat_off + 24u);
                uint3 tri;
                if ((flags18 & 0x80000000u) != 0u)
                {
                    ByteAddressBuffer mesh_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
                        rage_bindless_view_slot(mesh_srv, RAGE_NULL_SRV_RAW_BUF))];
                    tri = rtdir_decode_meshlet_tri(mesh_buf, prim_idx);
                }
                else
                {
                    Buffer<uint> ib_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
                        rage_bindless_view_slot(mesh_srv, RAGE_NULL_SRV_TYPED_UINT))];
                    uint ib_base = (flags18 & 0x7FFFFFFFu) + prim_idx * 3u;
                    tri = uint3(ib_buf.Load(ib_base), ib_buf.Load(ib_base + 1u), ib_buf.Load(ib_base + 2u));
                }

                uint2 vinfo = mat_buf.Load2(mat_off + 28u);
                uint vtx_off    = vinfo.x;
                uint vtx_stride = vinfo.y;

                Buffer<uint> vel_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
                    rage_bindless_view_slot(vel_srv, RAGE_NULL_SRV_TYPED_UINT))];

                float3 v0 = rtdir_decode_srgb9e5(vel_buf.Load((tri.x + vtx_off) * vtx_stride + 1u));
                float3 v1 = rtdir_decode_srgb9e5(vel_buf.Load((tri.y + vtx_off) * vtx_stride + 1u));
                float3 v2 = rtdir_decode_srgb9e5(vel_buf.Load((tri.z + vtx_off) * vtx_stride + 1u));

                float wb0 = 1.0f - bary.x - bary.y;
                float3 vel = (wb0 * v0 + bary.x * v1 + bary.y * v2) * 20.0f;
                speed = saturate(length(vel));
            }
        }
    }

    bool is_fol = ((w0 & 23u) == 3u);
    out_is_foliage = is_fol;
    out_speed      = is_fol ? 0.0f : speed;
}

#endif // RTDIR_COMMON_HLSLI
