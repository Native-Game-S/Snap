// Clean-room HLSL implementation of alphaResolve:CS_AlphTransmissionPrefilterMip
// Key: b5b838548eaa... (alphaResolve:CS_AlphTransmissionPrefilterMip_610a2fad_Wrapped)
//
// Algorithm:
//   Single-pass 6-level (Mip 0..5) Karis-weighted & depth-thresholded mip pyramid generator
//   for alpha transmission prefiltering. 256 threads in 16x16 Morton order process a 32x32
//   full-resolution tile:
//     - Mip 0 (32x32): Direct 2x2 gather copy to t1[5].
//     - Mip 1 (16x16): Exposure-scaled Karis & depth-gated 2x2 reduction -> t1[6].
//     - Mip 2 (8x8):   2x2 quad reduction -> t1[4].
//     - Mip 3 (4x4):   2x2 block reduction -> t1[8].
//     - Mip 4 (2x2):   2x2 block reduction -> t1[3] + LDS handoff.
//     - Mip 5 (1x1):   2x2 cross-quadrant reduction -> t1[7].
//
//   In w64 ([WaveSize(64)]), Mip 2..4 use zero-barrier wave shuffles matching hardware Wave64.
//   In w32 (wave-agnostic, no [WaveSize]), Mip 2..5 use compact 1 KB groupshared reductions,
//   eliminating Wave32 +77.7% DXIL lane_pairs bloat while remaining WARP Wave4 compatible.
//
// Descriptor layout:
//   t0[38]  : ByteAddressBuffer  cb_exposure      (+0: exp_scale, +4: inv_exp_scale)
//   t0[159] : Texture2D<float4>  luma_exp_tex     ((0,0).x when cb_params[+56] != 0)
//   t1[0]   : Texture2D<float4>  depth_thresh_tex (SampleLevel s0 at LOD 0..4)
//   t1[1]   : Texture2D<float4>  src_color_tex    (Gather R/G/B via s0)
//   t1[2]   : Texture2D<float4>  src_depth_tex    (Gather R via s1)
//   t1[3]   : RWTexture2D<float4> out_mip4
//   t1[4]   : RWTexture2D<float4> out_mip2
//   t1[5]   : RWTexture2D<float4> out_mip0
//   t1[6]   : RWTexture2D<float4> out_mip1
//   t1[7]   : RWTexture2D<float4> out_mip5
//   t1[8]   : RWTexture2D<float4> out_mip3
//   t1[9]   : ByteAddressBuffer  cb_params        (+0: uint2 mip1_dims, +24: float2 inv_full_dims, +56: uint use_exp_tex)

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_samp0 : register(s0, space0);
SamplerState g_samp1 : register(s1, space0);

static const float3 kKarisLuma = float3(0.21250000596046448f, 0.715399980545044f, 0.07209999859333038f);
static const float  kWeightEps = 9.999999747378752e-05f;

#if defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64)
groupshared float4 gs_mip4[4]; // .xyz = color, .w = weighted max depth (64 B)
#else
// Compact 320 B LDS (<= Oracle 512 B, unlocks max CU occupancy on Wave32 & WARP Wave4)
groupshared float4 gs_red[16];
groupshared float  gs_dep[16];
#endif

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline float eval_karis_weight(
    float3 col,
    float depth,
    float depth_thresh,
    bool in_bounds,
    float luma_exp_scale)
{
    bool depth_ok = (depth_thresh == 0.0f) || (depth < depth_thresh);
    bool nonzero  = (col.x != 0.0f) || (col.y != 0.0f) || (col.z != 0.0f);
    float mask = (in_bounds && depth_ok && nonzero) ? 1.0f : 0.0f;
    float luma = mad(kKarisLuma.z, col.z, mad(kKarisLuma.x, col.x, kKarisLuma.y * col.y));
    float inv_k = rcp(mad(luma, luma_exp_scale, 1.0f));
    return (mask == 0.0f) ? 0.0f : inv_k;
}

static inline float3 zmul3(float w, float3 v)
{
    return float3(
        (v.x == 0.0f) ? 0.0f : (w * v.x),
        (v.y == 0.0f) ? 0.0f : (w * v.y),
        (v.z == 0.0f) ? 0.0f : (w * v.z));
}

static inline float zmul1(float w, float v)
{
    return (v == 0.0f) ? 0.0f : (w * v);
}

static inline void wave_reduce_2x2_xor(
    uint lane,
    uint xor0,
    uint xor1,
    float w,
    float3 c,
    float d,
    out float3 out_col,
    out float out_depth)
{
    float3 wc = zmul3(w, c);
    float  wd = max(0.0f, zmul1(w, d));

    uint p0 = lane ^ xor0;
    float  w01  = WaveReadLaneAt(w, p0) + w;
    float3 wc01 = mad(w, c, float3(WaveReadLaneAt(wc.x, p0), WaveReadLaneAt(wc.y, p0), WaveReadLaneAt(wc.z, p0)));
    float  wd01 = max(wd, WaveReadLaneAt(wd, p0));

    uint p1 = lane ^ xor1;
    float  w_sum  = WaveReadLaneAt(w01, p1) + w01;
    float3 wc_sum = float3(WaveReadLaneAt(wc01.x, p1), WaveReadLaneAt(wc01.y, p1), WaveReadLaneAt(wc01.z, p1)) + wc01;
    out_depth = max(wd01, WaveReadLaneAt(wd01, p1));

    float inv_w = rcp(max(kWeightEps, w_sum));
    out_col = wc_sum * inv_w;
}

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(256, 1, 1)]
void CS_AlphTransmissionPrefilterMip(
    uint3 gid : SV_GroupID,
    uint  flat_tid : SV_GroupIndex)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    ByteAddressBuffer cb_params = rage_raw_srv(t1, 9u);
    float luma_exp_scale = 0.0f;
    if (cb_params.Load<uint>(56u) != 0u)
    {
        luma_exp_scale = rage_tex2d_f4(t0, 159u).Load(int3(0, 0, 0)).x;
    }

    // 16x16 Morton decode from flat_tid (0..255)
    uint lx = ((flat_tid & 1u)      ) | ((flat_tid & 4u) >> 1) | ((flat_tid & 16u) >> 2) | ((flat_tid & 64u) >> 3);
    uint ly = ((flat_tid & 2u) >> 1 ) | ((flat_tid & 8u) >> 2) | ((flat_tid & 32u) >> 3) | ((flat_tid & 128u) >> 4);

    uint2 mip1_dims = cb_params.Load<uint2>(0u);
    uint tx = (gid.x << 4) + lx;
    uint ty = (gid.y << 4) + ly;
    bool in_bounds = (tx < mip1_dims.x) && (ty < mip1_dims.y);

    float2 exp_pair = rage_raw_srv(t0, 38u).Load<float2>(0u);
    float exp_scale = exp_pair.x;
    float inv_exp_scale = exp_pair.y;
    float2 inv_full_dims = cb_params.Load<float2>(24u);

    uint fx = tx << 1;
    uint fy = ty << 1;
    float2 uv = (float2(fx, fy) + 1.0f) * inv_full_dims;

    Texture2D<float4> depth_thresh_tex = rage_tex2d_f4(t1, 0u);
    float3 c_mip1 = float3(0.0f, 0.0f, 0.0f);
    float  d_mip1 = 0.0f;

    if (in_bounds)
    {
        Texture2D<float4> src_color_tex = rage_tex2d_f4(t1, 1u);
        Texture2D<float4> src_depth_tex = rage_tex2d_f4(t1, 2u);

        float4 gr = src_color_tex.GatherRed(g_samp0, uv);
        float4 gg = src_color_tex.GatherGreen(g_samp0, uv);
        float4 gb = src_color_tex.GatherBlue(g_samp0, uv);

        // Mip 0: copy 2x2 quad directly
        RWTexture2D<float4> out_mip0 = rage_rwtex2d_f4(t1, 5u);
        out_mip0[uint2(fx,      fy     )] = float4(gr.w, gg.w, gb.w, 1.0f);
        out_mip0[uint2(fx | 1u, fy     )] = float4(gr.z, gg.z, gb.z, 1.0f);
        out_mip0[uint2(fx,      fy | 1u)] = float4(gr.x, gg.x, gb.x, 1.0f);
        out_mip0[uint2(fx | 1u, fy | 1u)] = float4(gr.y, gg.y, gb.y, 1.0f);

        // Mip 1: Karis + depth-thresholded 2x2 downsample
        float dt0 = depth_thresh_tex.SampleLevel(g_samp0, uv, 0.0f).x;
        float4 gd = src_depth_tex.GatherRed(g_samp1, uv);

        float3 c0 = exp_scale * float3(gr.w, gg.w, gb.w);
        float3 c1 = exp_scale * float3(gr.z, gg.z, gb.z);
        float3 c2 = exp_scale * float3(gr.x, gg.x, gb.x);
        float3 c3 = exp_scale * float3(gr.y, gg.y, gb.y);

        float w0 = eval_karis_weight(c0, gd.w, dt0, true, luma_exp_scale);
        float w1 = eval_karis_weight(c1, gd.z, dt0, true, luma_exp_scale);
        float w2 = eval_karis_weight(c2, gd.x, dt0, true, luma_exp_scale);
        float w3 = eval_karis_weight(c3, gd.y, dt0, true, luma_exp_scale);

        float  w_sum  = ((w0 + w1) + w2) + w3;
        float3 wc_sum = mad(w3, c3, mad(w2, c2, mad(w1, c1, zmul3(w0, c0))));
        d_mip1 = max(max(max(max(0.0f, zmul1(w0, gd.w)), zmul1(w1, gd.z)), zmul1(w2, gd.x)), zmul1(w3, gd.y));

        float inv_w1 = rcp(max(kWeightEps, w_sum));
        c_mip1 = wc_sum * inv_w1;

        rage_rwtex2d_f4(t1, 6u)[uint2(tx, ty)] = float4(inv_exp_scale * c_mip1, 1.0f);
    }

#if defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64)
    // Mip 2: 2x2 within quad (inline WaveGetLaneIndex() ^ 1, ^ 2 -> DPP quad_perm)
    float dt1 = depth_thresh_tex.SampleLevel(g_samp0, uv, 1.0f).x;
    float w_m2 = eval_karis_weight(c_mip1, d_mip1, dt1, in_bounds, luma_exp_scale);
    float3 c_mip2;
    float  d_mip2;
    wave_reduce_2x2_xor(WaveGetLaneIndex(), 1u, 2u, w_m2, c_mip1, d_mip1, c_mip2, d_mip2);
    if (in_bounds && ((flat_tid & 3u) == 0u))
    {
        rage_rwtex2d_f4(t1, 4u)[uint2(tx >> 1, ty >> 1)] = float4(inv_exp_scale * c_mip2, 1.0f);
    }

    // Mip 3: 2x2 across quads (inline WaveGetLaneIndex() ^ 4, ^ 8 -> DPP row_xmask/row_ror)
    float dt2 = depth_thresh_tex.SampleLevel(g_samp0, uv, 2.0f).x;
    float w_m3 = eval_karis_weight(c_mip2, d_mip2, dt2, in_bounds, luma_exp_scale);
    float3 c_mip3;
    float  d_mip3;
    wave_reduce_2x2_xor(WaveGetLaneIndex(), 4u, 8u, w_m3, c_mip2, d_mip2, c_mip3, d_mip3);
    if (in_bounds && ((flat_tid & 15u) == 0u))
    {
        rage_rwtex2d_f4(t1, 8u)[uint2(tx >> 2, ty >> 2)] = float4(inv_exp_scale * c_mip3, 1.0f);
    }

    // Mip 4: 2x2 across 16-lane blocks (inline WaveGetLaneIndex() ^ 16 -> v_permlanex16_b32, 0 ds_bpermute)
    float dt3 = depth_thresh_tex.SampleLevel(g_samp0, uv, 3.0f).x;
    float w_m4 = eval_karis_weight(c_mip3, d_mip3, dt3, in_bounds, luma_exp_scale);
    float3 wc_m4 = zmul3(w_m4, c_mip3);
    float  wd_m4 = max(0.0f, zmul1(w_m4, d_mip3));

    uint p16 = WaveGetLaneIndex() ^ 16u;
    float  w_h  = WaveReadLaneAt(w_m4, p16) + w_m4;
    float3 wc_h = mad(w_m4, c_mip3, float3(WaveReadLaneAt(wc_m4.x, p16), WaveReadLaneAt(wc_m4.y, p16), WaveReadLaneAt(wc_m4.z, p16)));
    float  wd_h = max(wd_m4, WaveReadLaneAt(wd_m4, p16));

    float  w_s32  = WaveReadLaneAt(w_h, 32u);
    float3 wc_s32 = float3(WaveReadLaneAt(wc_h.x, 32u), WaveReadLaneAt(wc_h.y, 32u), WaveReadLaneAt(wc_h.z, 32u));
    float  wd_s32 = WaveReadLaneAt(wd_h, 32u);

    if ((flat_tid & 63u) == 0u)
    {
        float  w_sum4  = w_s32 + w_h;
        float3 wc_sum4 = wc_s32 + wc_h;
        float  d_mip4  = max(wd_s32, wd_h);
        float  inv_w4  = rcp(max(kWeightEps, w_sum4));
        float3 c_mip4  = wc_sum4 * inv_w4;
        uint q_slot = (lx >> 3) + ((ly >> 3) << 1);
        gs_mip4[q_slot] = float4(c_mip4, d_mip4);
        if (in_bounds)
        {
            rage_rwtex2d_f4(t1, 3u)[uint2(tx >> 3, ty >> 3)] = float4(inv_exp_scale * c_mip4, 1.0f);
        }
    }
    GroupMemoryBarrierWithGroupSync();

    // Mip 5: first 4 lanes (lx, ly in {0,1}x{0,1}) reduce the 4 Mip 4 quadrants
    if (flat_tid < 4u)
    {
        uint q_slot = lx + (ly << 1);
        float4 m4 = gs_mip4[q_slot];
        float dt4 = depth_thresh_tex.SampleLevel(g_samp0, uv, 4.0f).x;
        float w_m5 = eval_karis_weight(m4.xyz, m4.w, dt4, in_bounds, luma_exp_scale);
        float3 c_mip5;
        float  d_mip5;
        wave_reduce_2x2_xor(WaveGetLaneIndex(), 1u, 2u, w_m5, m4.xyz, m4.w, c_mip5, d_mip5);
        if (flat_tid == 0u && in_bounds)
        {
            rage_rwtex2d_f4(t1, 7u)[uint2(tx >> 4, ty >> 4)] = float4(inv_exp_scale * c_mip5, 1.0f);
        }
    }
#else
    // Compact 320 B LDS path (Wave32 native GPU + WARP Wave4 safe):
    // Mip 2: 256 -> 64 via zero-LDS 4-lane quad shuffle (legal on Wave4/32/64!)
    float dt1 = depth_thresh_tex.SampleLevel(g_samp0, uv, 1.0f).x;
    float w_m2 = eval_karis_weight(c_mip1, d_mip1, dt1, in_bounds, luma_exp_scale);
    float3 c_mip2;
    float  d_mip2;
    wave_reduce_2x2_xor(WaveGetLaneIndex(), 1u, 2u, w_m2, c_mip1, d_mip1, c_mip2, d_mip2);
    if (in_bounds && ((flat_tid & 3u) == 0u))
    {
        rage_rwtex2d_f4(t1, 4u)[uint2(tx >> 1, ty >> 1)] = float4(inv_exp_scale * c_mip2, 1.0f);
    }

    // Mip 3: 64 -> 16
    float dt2 = depth_thresh_tex.SampleLevel(g_samp0, uv, 2.0f).x;
    float w_m3 = eval_karis_weight(c_mip2, d_mip2, dt2, in_bounds, luma_exp_scale);
    float3 c_mip3 = float3(0.0f, 0.0f, 0.0f);
    float  d_mip3 = 0.0f;

    if (WaveGetLaneCount() >= 16u)
    {
        // All real GPUs (Wave32/Wave64): zero-LDS, zero-barrier in-wave reduction!
        wave_reduce_2x2_xor(WaveGetLaneIndex(), 4u, 8u, w_m3, c_mip2, d_mip2, c_mip3, d_mip3);
    }
    else
    {
        // WARP Wave4 fallback: 4 quadrants sharing gs_red[16] / gs_dep[16] (320 B total)
        float4 m3_in = float4(zmul3(w_m3, c_mip2), w_m3);
        float  d3_in = max(0.0f, zmul1(w_m3, d_mip2));
        for (uint qh = 0u; qh < 4u; ++qh)
        {
            if (((flat_tid >> 6) == qh) && ((flat_tid & 3u) == 0u))
            {
                uint slot = (flat_tid >> 2) & 15u;
                gs_red[slot] = m3_in;
                gs_dep[slot] = d3_in;
            }
            GroupMemoryBarrierWithGroupSync();
            if (((flat_tid >> 6) == qh) && ((flat_tid & 15u) == 0u))
            {
                uint b = (flat_tid >> 2) & 15u;
                float4 s = (gs_red[b + 0u] + gs_red[b + 1u]) + (gs_red[b + 2u] + gs_red[b + 3u]);
                d_mip3 = max(max(gs_dep[b + 0u], gs_dep[b + 1u]), max(gs_dep[b + 2u], gs_dep[b + 3u]));
                c_mip3 = s.xyz * rcp(max(kWeightEps, s.w));
            }
            GroupMemoryBarrierWithGroupSync();
        }
    }

    if ((flat_tid & 15u) == 0u)
    {
        if (in_bounds)
        {
            rage_rwtex2d_f4(t1, 8u)[uint2(tx >> 2, ty >> 2)] = float4(inv_exp_scale * c_mip3, 1.0f);
        }
        float dt3 = depth_thresh_tex.SampleLevel(g_samp0, uv, 3.0f).x;
        float w_m4 = eval_karis_weight(c_mip3, d_mip3, dt3, in_bounds, luma_exp_scale);
        uint m4_slot = flat_tid >> 4;
        gs_red[m4_slot] = float4(zmul3(w_m4, c_mip3), w_m4);
        gs_dep[m4_slot] = max(0.0f, zmul1(w_m4, d_mip3));
    }
    GroupMemoryBarrierWithGroupSync();

    // Mip 4: 16 -> 4 (read gs_red[0..15] -> write registers, sync, write gs_red[0..3])
    float3 c_mip4_reg = float3(0.0f, 0.0f, 0.0f);
    float  d_mip4_reg = 0.0f;
    if ((flat_tid & 63u) == 0u)
    {
        uint b = flat_tid >> 4;
        float4 s = (gs_red[b + 0u] + gs_red[b + 1u]) + (gs_red[b + 2u] + gs_red[b + 3u]);
        d_mip4_reg = max(max(gs_dep[b + 0u], gs_dep[b + 1u]), max(gs_dep[b + 2u], gs_dep[b + 3u]));
        c_mip4_reg = s.xyz * rcp(max(kWeightEps, s.w));
        if (in_bounds)
        {
            rage_rwtex2d_f4(t1, 3u)[uint2(tx >> 3, ty >> 3)] = float4(inv_exp_scale * c_mip4_reg, 1.0f);
        }
    }
    GroupMemoryBarrierWithGroupSync();

    if ((flat_tid & 63u) == 0u)
    {
        uint q_slot = (lx >> 3) + ((ly >> 3) << 1);
        gs_red[q_slot] = float4(c_mip4_reg, d_mip4_reg);
    }
    GroupMemoryBarrierWithGroupSync();

    // Mip 5: 4 -> 1 (first 4 lanes reuse zero-LDS 4-lane quad shuffle!)
    if (flat_tid < 4u)
    {
        uint q_slot = lx + (ly << 1);
        float4 m4 = gs_red[q_slot];
        float dt4 = depth_thresh_tex.SampleLevel(g_samp0, uv, 4.0f).x;
        float w_m5 = eval_karis_weight(m4.xyz, m4.w, dt4, in_bounds, luma_exp_scale);
        float3 c_mip5;
        float  d_mip5;
        wave_reduce_2x2_xor(WaveGetLaneIndex(), 1u, 2u, w_m5, m4.xyz, m4.w, c_mip5, d_mip5);
        if (flat_tid == 0u && in_bounds)
        {
            rage_rwtex2d_f4(t1, 7u)[uint2(tx >> 4, ty >> 4)] = float4(inv_exp_scale * c_mip5, 1.0f);
        }
    }
#endif
}
