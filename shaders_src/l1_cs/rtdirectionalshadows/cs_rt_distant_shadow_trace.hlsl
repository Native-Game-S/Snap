// ============================================================================
// Clean-Room HLSL: RAGE RT Distant Directional Shadows (Group C — 4 Shaders)
// Covers:
//   RTDIR_LEAK_PLUG = 0 | 1 (optional t229 opaque leak-plug ray)
//   RTDIR_TEMP_4X   = 0 (2 TGs/tile, 1/4 RPP half-res)
//                   | 1 (2 tiles/TG, 1/16 RPP 4x temporal upsample)
//
// Root-cause fixes:
//   1. True per-triangle alpha-cutout evaluation on both Near (t227) and Far (t225)
//      TLAS traces (mat.w0 & 0x100 meshlet cutout + planar cards + foliage).
//   2. Physically exact LeakPlug (t229) ray direction (-sun_dir_in) fixing the
//      legacy binary translator's broken single-axis leak-plug vector.
// ============================================================================

#include "rtdir_common.hlsli"

#ifndef RTDIR_LEAK_PLUG
#define RTDIR_LEAK_PLUG 0
#endif

#ifndef RTDIR_TEMP_4X
#define RTDIR_TEMP_4X 0
#endif

// Static samplers (inherited verbatim from Oracle G6DX metadata)
SamplerState g_s0_lin_clamp : register(s0, space0); // Card atlas + Alpha-Cutout diffuse (frac-wrapped)
SamplerState g_s1_pt_clamp  : register(s1, space0); // PrevShadow / PrevDepth GatherRed

// Root SRV TLAS bindings (space1)
RaytracingAccelerationStructure g_tlas_near : register(t227, space1);
RaytracingAccelerationStructure g_tlas_far  : register(t225, space1);
#if RTDIR_LEAK_PLUG
RaytracingAccelerationStructure g_tlas_leak : register(t229, space1);
#endif

// ud1 descriptor table slots for Group C (Distant)
static const uint SLOT_UD1_VIEW_PROJ    = 0u;
static const uint SLOT_UD1_TILE_OFFSETS = 2u;
static const uint SLOT_UD1_VIEW_CB      = 4u;
static const uint SLOT_UD1_PREV_SHADOW  = 6u;
static const uint SLOT_UD1_DEPTH        = 7u;
static const uint SLOT_UD1_PREV_DEPTH   = 8u;
static const uint SLOT_UD1_MOTION_VEC   = 9u;
static const uint SLOT_UD1_UAV_OUT      = 10u;
static const uint SLOT_UD1_TILE_BUCKET  = 11u;
static const uint SLOT_UD1_SUN_CASCADE  = 12u;
static const uint SLOT_UD1_DIST_PARAMS  = 14u;

static const uint2 kTemp4xOffsets[4] =
{
    uint2(0u, 0u), uint2(1u, 1u), uint2(0u, 1u), uint2(1u, 0u)
};

struct DistViewParams
{
    float  tan_x;
    float  z_num;
    float  z_den_p1;
    float3 row_x;
    float3 row_y;
    float3 row_z;
    float4 dims; // full_w, full_h, inv_w, inv_h
    float3 cam_fwd;
};

static inline DistViewParams dist_load_view(uint ud1_bytes)
{
    ByteAddressBuffer view_cb   = rage_raw_srv(ud1_bytes, SLOT_UD1_VIEW_CB);
    ByteAddressBuffer view_proj = rage_raw_srv(ud1_bytes, SLOT_UD1_VIEW_PROJ);

    float4 v4 = asfloat(view_cb.Load4(4u));
    DistViewParams vp;
    vp.tan_x    = v4.x;
    vp.z_num    = v4.y;
    vp.z_den_p1 = v4.z + 1.0f;
    vp.row_x    = asfloat(view_cb.Load3(16u));
    vp.row_y    = asfloat(view_cb.Load3(28u));
    vp.row_z    = asfloat(view_cb.Load3(40u));
    vp.dims     = asfloat(view_cb.Load4(68u));
    vp.cam_fwd  = asfloat(view_proj.Load3(272u));
    return vp;
}

static inline float3 dist_frustum_dir(DistViewParams vp, float2 uv)
{
    float ndc_x = mad(uv.x, 2.0f, -1.0f);
    float ndc_y = mad(uv.y, -2.0f, 1.0f);
    return float3(
        mad(vp.row_x.x, ndc_x, mad(vp.row_x.y, ndc_y, vp.row_x.z)),
        mad(vp.row_y.x, ndc_x, mad(vp.row_y.y, ndc_y, vp.row_y.z)),
        mad(vp.row_z.x, ndc_x, mad(vp.row_z.y, ndc_y, vp.row_z.z)));
}

// Test whether world-relative position P lies outside the 3 CSM shadow cascades.
static inline bool dist_needs_trace(uint ud1_bytes, uint tile_info, float3 pos_rel)
{
    if ((tile_info & 6u) != 6u)
    {
        return (((tile_info >> 2) & 1u) != 0u);
    }

    ByteAddressBuffer csm_cb = rage_raw_srv(ud1_bytes, SLOT_UD1_SUN_CASCADE);
    float2 m0 = asfloat(csm_cb.Load2(0u));
    float2 m1 = asfloat(csm_cb.Load2(16u));
    float2 m2 = asfloat(csm_cb.Load2(32u));

    float2 lp = float2(
        m0.x * pos_rel.x + m1.x * pos_rel.y + m2.x * pos_rel.z,
        m0.y * pos_rel.x + m1.y * pos_rel.y + m2.y * pos_rel.z);

    float2 s0 = asfloat(csm_cb.Load2(144u));
    float2 s1 = asfloat(csm_cb.Load2(160u));
    float2 s2 = asfloat(csm_cb.Load2(176u));
    float2 b0 = asfloat(csm_cb.Load2(208u));
    float2 b1 = asfloat(csm_cb.Load2(224u));
    float2 b2 = asfloat(csm_cb.Load2(240u));

    float2 c0 = abs(mad(lp, s0, b0));
    float2 c1 = abs(mad(lp, s1, b1));
    float2 c2 = abs(mad(lp, s2, b2));

    float m_dist = min(max(c0.x, c0.y), min(max(c1.x, c1.y), max(c2.x, c2.y)));
    return (mad(m_dist, 16.666668f, -7.0f) > -1.0f);
}

// Select representative pixel inside a 2x2 full-res cell (alternating min/max depth).
static inline bool dist_pick_2x2_pixel(
    Texture2D<float4> depth_tex,
    uint2  cell_base,
    uint   parity,
    out uint2 out_pix,
    out float out_raw_d)
{
    uint x0 = cell_base.x;
    uint y0 = cell_base.y;
    float d00 = depth_tex.Load(int3(x0,      y0,      0)).x;
    float d10 = depth_tex.Load(int3(x0 + 1u, y0,      0)).x;
    float d01 = depth_tex.Load(int3(x0,      y0 + 1u, 0)).x;
    float d11 = depth_tex.Load(int3(x0 + 1u, y0 + 1u, 0)).x;

    float d_max = max(max(d00, d10), max(d01, d11));
    if (d_max == 0.0f)
    {
        out_pix   = cell_base;
        out_raw_d = 0.0f;
        return false;
    }

    float best_d = d00;
    uint  best_i = 0u;
    if (parity != 0u)
    {
        // Pick maximum raw depth (closest surface)
        if (d10 > best_d) { best_d = d10; best_i = 1u; }
        if (d01 > best_d) { best_d = d01; best_i = 2u; }
        if (d11 > best_d) { best_d = d11; best_i = 3u; }
    }
    else
    {
        // Pick minimum non-zero raw depth (farthest non-sky surface)
        best_d = (d00 > 0.0f) ? d00 : 1e30f;
        if (d10 > 0.0f && d10 < best_d) { best_d = d10; best_i = 1u; }
        if (d01 > 0.0f && d01 < best_d) { best_d = d01; best_i = 2u; }
        if (d11 > 0.0f && d11 < best_d) { best_d = d11; best_i = 3u; }
        if (best_d > 1e20f) { best_d = d_max; best_i = 0u; }
    }

    out_pix   = uint2(x0 + (best_i & 1u), y0 + (best_i >> 1));
    out_raw_d = best_d;
    return true;
}

// Trace distant directional shadow ray (with optional LeakPlug + Near/Far alpha-cutout).
static inline float dist_trace_pixel(
    uint           ud0_bytes,
    uint           ud1_bytes,
    DistViewParams vp,
    uint2          pix,
    float          raw_d,
    uint           tile_info,
    out float      out_signed_lin_z,
    out bool       out_moving)
{
    Texture2D<uint4>  stencil_tex = rtdir_tex2d_u4(ud0_bytes, 25u);
    Texture2D<float4> gbuf_n      = rtdir_tex2d_f4(ud0_bytes, 52u);
    Texture2D<float4> gbuf0       = rtdir_tex2d_f4(ud0_bytes, 30u);

    uint  stencil  = stencil_tex.Load(int3(pix, 0)).y;
    float signed_z = rtdir_linearize_depth_signed(raw_d, stencil, vp.z_num, vp.z_den_p1);
    float abs_z    = abs(signed_z);
    out_signed_lin_z = signed_z;
    out_moving       = false;

    float2 uv      = (float2(pix) + 0.5f) * vp.dims.zw;
    float3 pos_rel = dist_frustum_dir(vp, uv) * abs_z;

    if (!dist_needs_trace(ud1_bytes, tile_info, pos_rel))
    {
        return 1.0f;
    }

    ByteAddressBuffer csm_cb = rage_raw_srv(ud1_bytes, SLOT_UD1_SUN_CASCADE);
    float3 sun_dir_in = float3(
        asfloat(csm_cb.Load(8u)),
        asfloat(csm_cb.Load(24u)),
        asfloat(csm_cb.Load(40u)));

    float3 n_dir = rtdir_decode_oct12(gbuf_n.Load(int3(pix, 0)).yzw);
    uint   mat_id = uint(gbuf0.Load(int3(pix, 0)).w * 255.0f) & 31u;
    uint   st7    = stencil & 7u;
    uint   st3    = stencil & 3u;

    bool flipped_n = false;
    if (mat_id == 5u && st3 != 1u && uint(st7 - 3u) > 1u && dot(-sun_dir_in, n_dir) < 0.0f)
    {
        n_dir = -n_dir;
        flipped_n = true;
    }

    float ndotl = dot(-sun_dir_in, n_dir);
    if (ndotl <= 0.0f)
    {
        return 0.0f;
    }

    ByteAddressBuffer rt_cb = rage_raw_srv(ud0_bytes, 70u);
    float texel_scale = max(1e-4f, 8.0f * asfloat(rt_cb.Load(208u)) * abs_z);

#if RTDIR_LEAK_PLUG
    // Optional opaque leak-plug ray (t229, mask 16) toward sun (-sun_dir_in)
    if ((((tile_info >> 13) & 1u) != 0u) && (st7 != 3u)
        && ((mat_id != 5u) || (st3 != 1u && uint(st7 - 3u) > 1u)))
    {
        float  off_scale   = flipped_n ? 0.1f : (0.03125f * texel_scale);
        float3 p_off       = mad(off_scale, n_dir, pos_rel);
        float  jitter      = float((pix.x + pix.y) & 3u) + 0.5f;
        float  pull        = abs_z * 0.00125f * mad(0.25f, jitter, 1.0f);
        float3 leak_origin = mad(-pull, normalize(p_off), p_off);

        RayDesc lray;
        lray.Origin    = leak_origin;
        lray.Direction = -sun_dir_in;
        lray.TMin      = 0.0f;
        lray.TMax      = 20.0f;

        RayQuery<RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES | RAY_FLAG_CULL_NON_OPAQUE> rq_leak;
        rq_leak.TraceRayInline(g_tlas_leak, RAY_FLAG_NONE, 16u, lray);
        rq_leak.Proceed();
        if (rq_leak.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
        {
            return 0.0f;
        }
    }
#endif

    // Sun trace from sun back toward surface (origin = P + bias*N - 4096*sun_dir_in, dir = sun_dir_in)
    float  bias   = 0.25f * texel_scale;
    float3 origin = mad(-4096.0f, sun_dir_in, mad(bias, n_dir, pos_rel));

    float near_tmin = max(bias, 0.0f);
    float near_tmax = 4096.0f - bias;

    bool   hit_any  = false;
    uint   hit_mat  = 0u;
    uint   hit_prim = 0u;
    float2 hit_bary = float2(0.0f, 0.0f);

    if (near_tmin <= near_tmax)
    {
        RayDesc r_near;
        r_near.Origin    = origin;
        r_near.Direction = sun_dir_in;
        r_near.TMin      = near_tmin;
        r_near.TMax      = near_tmax;

        RayQuery<RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES | RAY_FLAG_CULL_BACK_FACING_TRIANGLES> rq_n;
        rq_n.TraceRayInline(g_tlas_near, RAY_FLAG_NONE, 160u, r_near);
        uint cm = 0u;
        uint it = 0u;
        while (rq_n.Proceed())
        {
            if (it >= 128u) { rq_n.Abort(); break; }
            it += 1u;
            float3 hp = mad(rq_n.CandidateTriangleRayT(), sun_dir_in, origin);
            if (rtdir_eval_non_opaque_candidate(
                    ud0_bytes,
                    rq_n.CandidateInstanceContributionToHitGroupIndex(),
                    rq_n.CandidateGeometryIndex(),
                    rq_n.CandidatePrimitiveIndex(),
                    hp,
                    rq_n.CandidateTriangleBarycentrics(),
                    g_s0_lin_clamp,
                    g_s0_lin_clamp,
                    true,
                    cm))
            {
                rq_n.CommitNonOpaqueTriangleHit();
            }
        }
        if (rq_n.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
        {
            hit_any  = true;
            hit_mat  = (rq_n.CommittedInstanceContributionToHitGroupIndex() & 0x3FFFu)
                     + (rq_n.CommittedGeometryIndex() & 0xFFFFFFu);
            hit_prim = rq_n.CommittedPrimitiveIndex();
            hit_bary = rq_n.CommittedTriangleBarycentrics();
        }
    }

    if (!hit_any)
    {
        float s_fade  = smoothstep(140.0f, 200.0f, abs_z);
        float far_off = bias + (0.2f * rcp(max(0.1f, abs(ndotl)))) + 8.5f - 5.0f * s_fade;
        float far_tmin = max(far_off, 0.0f);
        float far_tmax = 4096.0f - far_off;

        if (far_tmin <= far_tmax)
        {
            RayDesc r_far;
            r_far.Origin    = origin;
            r_far.Direction = sun_dir_in;
            r_far.TMin      = far_tmin;
            r_far.TMax      = far_tmax;

            RayQuery<RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES | RAY_FLAG_CULL_BACK_FACING_TRIANGLES> rq_f;
            rq_f.TraceRayInline(g_tlas_far, RAY_FLAG_NONE, 160u, r_far);
            uint cm = 0u;
            uint it = 0u;
            while (rq_f.Proceed())
            {
                if (it >= 128u) { rq_f.Abort(); break; }
                it += 1u;
                float3 hp = mad(rq_f.CandidateTriangleRayT(), sun_dir_in, origin);
                if (rtdir_eval_non_opaque_candidate(
                        ud0_bytes,
                        rq_f.CandidateInstanceContributionToHitGroupIndex(),
                        rq_f.CandidateGeometryIndex(),
                        rq_f.CandidatePrimitiveIndex(),
                        hp,
                        rq_f.CandidateTriangleBarycentrics(),
                        g_s0_lin_clamp,
                        g_s0_lin_clamp,
                        true,
                        cm))
                {
                    rq_f.CommitNonOpaqueTriangleHit();
                }
            }
            if (rq_f.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
            {
                hit_any  = true;
                hit_mat  = (rq_f.CommittedInstanceContributionToHitGroupIndex() & 0x3FFFu)
                         + (rq_f.CommittedGeometryIndex() & 0xFFFFFFu);
                hit_prim = rq_f.CommittedPrimitiveIndex();
                hit_bary = rq_f.CommittedTriangleBarycentrics();
            }
        }
    }

    if (hit_any)
    {
        float spd;
        bool  fol;
        rtdir_eval_hit_blocker_motion(ud0_bytes, hit_mat, hit_prim, hit_bary, spd, fol);
        out_moving = (spd > 0.05f);
        return 0.0f;
    }
    return 1.0f;
}

// Reproject half-res distant shadow history (PrevShadow at half-res, PrevDepth at full-res).
static inline bool dist_reproject_history(
    uint           ud0_bytes,
    uint           ud1_bytes,
    DistViewParams vp,
    uint2          full_pix,
    float          signed_lin_z,
    out float      out_hvis,
    out float      out_hcnt)
{
    out_hvis = 0.0f;
    out_hcnt = 0.0f;

    Texture2D<float4> mv_tex = rtdir_tex2d_f4(ud1_bytes, SLOT_UD1_MOTION_VEC);
    float2 mv = mv_tex.Load(int3(full_pix, 0)).xy;

    float2 cur_px  = float2(full_pix) + 0.5f;
    float2 prev_uv = (cur_px + mv) * vp.dims.zw;
    float2 prev_ndc = mad(prev_uv, 2.0f, -1.0f);

    if (!(abs(prev_ndc.x) < 1.0f && abs(prev_ndc.y) < 1.0f))
    {
        return false;
    }

    float2 half_res = vp.dims.xy * 0.5f;
    float2 inv_half = vp.dims.zw * 2.0f;

    float2 h_coord = mad(half_res, prev_uv, -0.25f);
    float2 h_uv    = (floor(h_coord) + 1.0f) * inv_half;
    float2 h_frac  = frac(h_coord);

    float2 f_coord = mad(vp.dims.xy, prev_uv, -0.5f);
    float2 f_uv    = (floor(f_coord) + 1.0f) * vp.dims.zw;

    Texture2D<uint>   prev_sh = rtdir_tex2d_u1(ud1_bytes, SLOT_UD1_PREV_SHADOW);
    Texture2D<float4> prev_dp = rtdir_tex2d_f4(ud1_bytes, SLOT_UD1_PREV_DEPTH);

    uint4  ps_raw = prev_sh.GatherRed(g_s1_pt_clamp, h_uv);
    float4 pd_raw = prev_dp.GatherRed(g_s1_pt_clamp, f_uv);

    float4 bw = float4(
        (1.0f - h_frac.x) * h_frac.y,
        h_frac.x          * h_frac.y,
        h_frac.x          * (1.0f - h_frac.y),
        (1.0f - h_frac.x) * (1.0f - h_frac.y));

    uint4  cnt_u = (ps_raw >> 8) & 15u;
    float4 vis_s = float4(ps_raw & 255u) * (1.0f / 255.0f);
    float4 vis_l = vis_s * vis_s;

    ByteAddressBuffer rt_cb = rage_raw_srv(ud0_bytes, 70u);
    float3 pm0 = asfloat(rt_cb.Load3(0u));
    float3 pm1 = asfloat(rt_cb.Load3(16u));
    float3 pm2 = asfloat(rt_cb.Load3(32u));
    float3 cam_delta = asfloat(rt_cb.Load3(48u));

    float prev_ndc_y = 1.0f - 2.0f * prev_uv.y;
    float3 prev_dir = float3(
        mad(pm0.x, prev_ndc.x, mad(pm0.y, prev_ndc_y, pm0.z)),
        mad(pm1.x, prev_ndc.x, mad(pm1.y, prev_ndc_y, pm1.z)),
        mad(pm2.x, prev_ndc.x, mad(pm2.y, prev_ndc_y, pm2.z)));

    float3 cur_pos = dist_frustum_dir(vp, cur_px * vp.dims.zw) * abs(signed_lin_z);
    float  err_thresh = 18.0f * (2.0f * vp.tan_x * abs(signed_lin_z) * vp.dims.w);

    float4 wv = float4(0.0f, 0.0f, 0.0f, 0.0f);
    [unroll]
    for (uint k = 0u; k < 4u; ++k)
    {
        if (cnt_u[k] != 0u)
        {
            float3 diff = (cur_pos - prev_dir * abs(pd_raw[k])) + cam_delta;
            float  proj = dot(diff, -vp.cam_fwd);
            float  perp_sq = max(0.0f, dot(diff, diff) - proj * proj);
            if (sqrt(perp_sq) < err_thresh)
            {
                wv[k] = bw[k];
            }
        }
    }

    float w_sum = wv.x + wv.y + wv.z + wv.w;
    if (w_sum <= 1e-4f)
    {
        return false;
    }

    float4 wn = wv * rcp(w_sum);
    out_hvis = dot(vis_l, wn);
    out_hcnt = dot(float4(cnt_u), wn);
    return true;
}

// ============================================================================
// Main Compute Entry Point
// ============================================================================
[numthreads(8, 4, 1)]
void CS_RTDistantShadowTrace(
    uint3 gid : SV_GroupID,
    uint  tid : SV_GroupIndex)
{
    const uint ud0 = g_rage_table_base_bytes.x;
    const uint ud1 = g_rage_table_base_bytes.y;

    DistViewParams vp = dist_load_view(ud1);

    ByteAddressBuffer bucket_cb = rage_raw_srv(ud1, SLOT_UD1_TILE_BUCKET);
    ByteAddressBuffer off_cb    = rage_raw_srv(ud1, SLOT_UD1_TILE_OFFSETS);
    RWBuffer<uint>    tile_list = rtdir_rwtbuf_u1(ud0, 60u);
    Texture2D<float4> depth_tex = rtdir_tex2d_f4(ud1, SLOT_UD1_DEPTH);
    RWTexture2D<uint> uav_out   = rtdir_rwtex2d_u1(ud1, SLOT_UD1_UAV_OUT);
    ByteAddressBuffer global_cb = rage_raw_srv(ud0, 10u);
    ByteAddressBuffer rt_cb     = rage_raw_srv(ud0, 70u);
    ByteAddressBuffer dist_cb   = rage_raw_srv(ud1, SLOT_UD1_DIST_PARAMS);

    uint  bucket      = bucket_cb.Load(0u) & 31u;
    uint2 bucket_info = off_cb.Load2(bucket << 3); // x = base_off, y = tile_count
    uint  frame_seed  = global_cb.Load(1520u);
    float2 z_ramp     = asfloat(dist_cb.Load2(256u)); // x = z_near, y = z_far
    float inv_z_span  = rcp(max(z_ramp.y - z_ramp.x, 1e-4f));

#if RTDIR_TEMP_4X == 0
    // 2 TGs per 16x16 full-res tile -> each lane handles one 2x2 full-res cell (= 1 half-res pixel)
    uint tile_idx = gid.x >> 1;
    uint packed_tile = 0u;
    if (tid == 0u)
    {
        packed_tile = tile_list.Load(bucket_info.x + tile_idx);
    }
    packed_tile = rtdir_tg_read_first_active_u32(packed_tile, (tid == 0u), tid);

    uint tile_x    = (packed_tile & 255u) << 4;
    uint tile_y    = ((packed_tile >> 8) & 255u) << 4;
    uint tile_info = packed_tile >> 16;

    uint lx = tid & 7u;
    uint ly = (tid >> 3) & 3u;
    uint base_x = tile_x + (lx << 1);
    uint base_y = tile_y + ((gid.x & 1u) << 3) + (ly << 1);
    uint2 half_pix = uint2(base_x >> 1, base_y >> 1);

    bool in_bounds = (float(base_x) < vp.dims.x) && (float(base_y) < vp.dims.y);
    uint parity = (frame_seed ^ half_pix.x ^ half_pix.y) & 1u;

    uint2 pick_pix = uint2(base_x, base_y);
    float pick_raw_d = 0.0f;
    bool  has_geom = in_bounds && dist_pick_2x2_pixel(depth_tex, uint2(base_x, base_y), parity, pick_pix, pick_raw_d);

    float signed_z = 0.0f;
    bool  moving   = false;
    float vis      = 1.0f;

    if (has_geom)
    {
        vis = dist_trace_pixel(ud0, ud1, vp, pick_pix, pick_raw_d, tile_info, signed_z, moving);
    }

    // Adaptive 2nd pixel inside 2x2 cell when tile is non-uniform & (moving || force_reset || cfg bit 4)
    uint  first_v_u32 = rtdir_tg_read_first_active_u32(asuint(vis), has_geom, tid);
    bool  all_same    = !rtdir_tg_any(has_geom && (vis != asfloat(first_v_u32)), tid);
    bool  force_reset = (rt_cb.Load(212u) != 0u);
    bool  extra_2nd   = ((rt_cb.Load(228u) & 16u) != 0u);
    bool  any_moving  = rtdir_tg_any(has_geom && moving, tid);

    if (has_geom && !all_same && (any_moving || force_reset || extra_2nd))
    {
        uint2 alt_pix = uint2(pick_pix.x ^ 1u, pick_pix.y ^ 1u);
        float alt_d   = depth_tex.Load(int3(alt_pix, 0)).x;
        if (alt_d > 0.0f)
        {
            float alt_z;
            bool  alt_m;
            float vis1 = dist_trace_pixel(ud0, ud1, vp, alt_pix, alt_d, tile_info, alt_z, alt_m);
            vis = 0.5f * (vis + vis1);
            moving = moving || alt_m;
        }
    }

    if (has_geom)
    {
        float max_samples = float(int(4.0f + 12.0f * saturate((abs(signed_z) - z_ramp.x) * inv_z_span)));
        float out_vis = vis;
        float out_cnt = (force_reset || moving) ? 1.0f : 1.0f;

        if (!force_reset && !moving)
        {
            float h_vis, h_cnt;
            if (dist_reproject_history(ud0, ud1, vp, pick_pix, signed_z, h_vis, h_cnt))
            {
                out_cnt = min(h_cnt + 1.0f, max_samples);
                out_vis = lerp(h_vis, vis, rcp(max(1.0f, out_cnt)));
            }
        }
        uav_out[half_pix] = rtdir_pack_shadow_u16(out_vis, out_cnt, true);
    }

#else // RTDIR_TEMP_4X == 1
    // 2 tiles per TG (16 lanes per tile); each lane owns a 4x4 full-res block (= 2x2 half-res pixels)
    uint half_tg  = (tid >> 4) & 1u;
    uint tile_idx = (gid.x << 1) | half_tg;
    bool tile_ok  = (tile_idx < bucket_info.y);

    uint packed_tile = tile_ok ? tile_list.Load(bucket_info.x + tile_idx) : 0u;
    uint tile_x    = (packed_tile & 255u) << 4;
    uint tile_y    = ((packed_tile >> 8) & 255u) << 4;
    uint tile_info = packed_tile >> 16;

    // 2x2 Z-order layout of 4x4 blocks inside the 16x16 tile (16 lanes)
    uint local_bx = ((tid & 1u) | ((tid >> 2) & 2u)) << 2;
    uint local_by = ((tid >> 1) & 3u) << 2;

    uint block_x = tile_x + local_bx;
    uint block_y = tile_y + local_by;
    bool block_in = tile_ok && (float(block_x) < vp.dims.x) && (float(block_y) < vp.dims.y);

    uint phase = (rt_cb.Load(220u) + tid) & 3u;
    uint2 h_off0 = kTemp4xOffsets[phase];
    uint2 cell0  = uint2(block_x + (h_off0.x << 1), block_y + (h_off0.y << 1));
    uint2 hpix0  = cell0 >> 1;

    uint parity0 = (frame_seed ^ hpix0.x ^ hpix0.y) & 1u;
    uint2 pix0 = cell0;
    float d0 = 0.0f;
    bool  valid0 = block_in && (float(cell0.x) < vp.dims.x) && (float(cell0.y) < vp.dims.y)
                && dist_pick_2x2_pixel(depth_tex, cell0, parity0, pix0, d0);

    float z0 = 0.0f;
    bool  m0 = false;
    float v0 = 1.0f;
    if (valid0)
    {
        v0 = dist_trace_pixel(ud0, ud1, vp, pix0, d0, tile_info, z0, m0);
    }

    bool force_reset = (rt_cb.Load(212u) != 0u);
    float out_v0 = v0;
    float out_c0 = 1.0f;
    if (valid0)
    {
        float max_s0 = float(int(4.0f + 12.0f * saturate((abs(z0) - z_ramp.x) * inv_z_span)));
        if (!force_reset && !m0)
        {
            float hv, hc;
            if (dist_reproject_history(ud0, ud1, vp, pix0, z0, hv, hc))
            {
                out_c0 = min(hc + 1.0f, max_s0);
                out_v0 = lerp(hv, v0, rcp(max(1.0f, out_c0)));
            }
        }
        uav_out[hpix0] = rtdir_pack_shadow_u16(out_v0, out_c0, true);
    }

    // Share traced (z0, v0) across 4-lane quad for disocclusion fallback
    uint4 qz_u = rtdir_quad_gather_u32(asuint(abs(z0)), tid);
    uint4 qv_u = rtdir_quad_gather_u32(asuint(v0), tid);
    float4 qz = float4(asfloat(qz_u.x), asfloat(qz_u.y), asfloat(qz_u.z), asfloat(qz_u.w));
    float4 qv = float4(asfloat(qv_u.x), asfloat(qv_u.y), asfloat(qv_u.z), asfloat(qv_u.w));

    // Reconstruct the other 3 half-res pixels in this 2x2 half-res block
    [unroll]
    for (uint s = 1u; s < 4u; ++s)
    {
        uint2 h_off = kTemp4xOffsets[(phase + s) & 3u];
        uint2 cell  = uint2(block_x + (h_off.x << 1), block_y + (h_off.y << 1));
        uint2 hpix  = cell >> 1;

        if (block_in && (float(cell.x) < vp.dims.x) && (float(cell.y) < vp.dims.y))
        {
            uint parity = (frame_seed ^ hpix.x ^ hpix.y) & 1u;
            uint2 spix;
            float sd;
            if (dist_pick_2x2_pixel(depth_tex, cell, parity, spix, sd))
            {
                Texture2D<uint4> stencil_tex = rtdir_tex2d_u4(ud0, 25u);
                uint  sst  = stencil_tex.Load(int3(spix, 0)).y;
                float slz  = rtdir_linearize_depth_signed(sd, sst, vp.z_num, vp.z_den_p1);
                float aslz = abs(slz);

                float sv = v0;
                float sc = 1.0f;
                bool  got_hist = false;
                if (!force_reset && !m0)
                {
                    float hv, hc;
                    if (dist_reproject_history(ud0, ud1, vp, spix, slz, hv, hc))
                    {
                        sv = hv;
                        sc = hc;
                        got_hist = true;
                    }
                }
                if (!got_hist)
                {
                    // Pick closest-depth neighbor inside the 4-lane quad
                    float best_err = 1e30f;
                    float best_v   = v0;
                    [unroll]
                    for (uint q = 0u; q < 4u; ++q)
                    {
                        if (qz[q] > 0.0f)
                        {
                            float e = abs(aslz - qz[q]);
                            if (e < best_err)
                            {
                                best_err = e;
                                best_v   = qv[q];
                            }
                        }
                    }
                    sv = best_v;
                    sc = (best_err < 0.025f * max(aslz, 1.0f)) ? 1.0f : saturate(aslz * 0.001953125f);
                }
                uav_out[hpix] = rtdir_pack_shadow_u16(sv, sc, true);
            }
        }
    }
#endif
}
