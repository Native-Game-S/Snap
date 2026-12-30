// ============================================================================
// Clean-Room HLSL: RAGE RT Directional Shadows — Near + Far HQ / TemporalHQ
// Covers 10 variants (Groups A & B):
//   RTDIR_TILED    = 1 (_Tiled, Near=t227) | 0 (_0c84, Near=t226)
//   RTDIR_TEMPORAL = 1 (TemporalHQ)        | 0 (HQ)
//   RTDIR_RPP_DIV  = 1 | 2 | 4 | 8
//
// Root-cause fix: replaces Xbox binary shaders that ignored non-opaque meshlet
// alpha-cutout candidates (mat.w0 & 0x100, cls=0: sign poles, fences, railings)
// with true per-triangle barycentric UV + diffuse alpha-cutout evaluation.
// ============================================================================

#include "rtdir_common.hlsli"

#ifndef RTDIR_TILED
#define RTDIR_TILED 1
#endif

#ifndef RTDIR_TEMPORAL
#define RTDIR_TEMPORAL 1
#endif

#ifndef RTDIR_RPP_DIV
#define RTDIR_RPP_DIV 4
#endif

// Static samplers (inherited verbatim from Oracle G6DX metadata)
SamplerState g_s0_pt_clamp     : register(s0, space0); // PrevShadow / PrevDepth GatherRed & SampleLevel
SamplerState g_s1_lin_mp_clamp : register(s1, space0); // CloudShadow SampleLevel(lod=1)
SamplerState g_s2_lin_wrap     : register(s2, space0); // DetailNormal + Alpha-Cutout Diffuse
SamplerState g_s3_lin_clamp    : register(s3, space0); // Planar Tree Card Atlas

// Root SRV TLAS bindings (space1)
#if RTDIR_TILED
RaytracingAccelerationStructure g_tlas_near : register(t227, space1);
#else
RaytracingAccelerationStructure g_tlas_near : register(t226, space1);
#endif
RaytracingAccelerationStructure g_tlas_far  : register(t225, space1);

// ud1 descriptor table slot mapping (_Tiled vs _0c84)
#if RTDIR_TILED
static const uint SLOT_UD1_VIEW_PROJ     = 0u;
static const uint SLOT_UD1_TILE_OFFSETS  = 2u;
static const uint SLOT_UD1_VIEW_CB       = 4u;
static const uint SLOT_UD1_PREV_SHADOW   = 6u;
static const uint SLOT_UD1_DEPTH         = 7u;
static const uint SLOT_UD1_PREV_DEPTH    = 8u;
static const uint SLOT_UD1_MOTION_VEC    = 9u;
static const uint SLOT_UD1_UAV_RADIUS    = 10u;
static const uint SLOT_UD1_UAV_TILEFLAGS = 11u;
static const uint SLOT_UD1_UAV_SHADOWOUT = 12u;
static const uint SLOT_UD1_TILE_BUCKET   = 14u;
static const uint SLOT_UD1_SUN_CLOUD     = 15u;
static const uint SLOT_UD1_SUN_BASIS     = 17u;
#else
static const uint SLOT_UD1_VIEW_PROJ     = 0u;
static const uint SLOT_UD1_VIEW_CB       = 3u;
static const uint SLOT_UD1_PREV_SHADOW   = 5u;
static const uint SLOT_UD1_DEPTH         = 6u;
static const uint SLOT_UD1_PREV_DEPTH    = 7u;
static const uint SLOT_UD1_MOTION_VEC    = 8u;
static const uint SLOT_UD1_UAV_RADIUS    = 9u;
static const uint SLOT_UD1_UAV_TILEFLAGS = 10u;
static const uint SLOT_UD1_UAV_SHADOWOUT = 11u;
static const uint SLOT_UD1_SUN_CLOUD     = 13u;
static const uint SLOT_UD1_SUN_BASIS     = 15u;
#endif

// 29-entry GBuffer material ID -> feature flags LUT (ud0[30].a * 255 & 31)
static const uint kMatFlagsLut[32] =
{
    0u, 1u, 4u, 2u, 64u, 16u, 128u, 8u,
    4096u, 512u, 16384u, 32768u, 98304u, 5u, 32769u, 98305u,
    3u, 4097u, 12u, 44u, 10u, 1058u, 1570u, 576u,
    32832u, 33280u, 135168u, 135184u, 262144u, 8224u, 0u, 0u
};

// Subpixel traversal offsets inside each thread's block
#if RTDIR_RPP_DIV == 2
static const uint2 kSubOffsets2[2] = { uint2(0u, 0u), uint2(0u, 1u) };
#elif RTDIR_RPP_DIV == 4
static const uint2 kSubOffsets4[4] = { uint2(0u, 0u), uint2(1u, 1u), uint2(0u, 1u), uint2(1u, 0u) };
#elif RTDIR_RPP_DIV == 8
static const uint2 kSubOffsets8[8] =
{
    uint2(0u, 0u), uint2(0u, 2u), uint2(1u, 1u), uint2(1u, 3u),
    uint2(0u, 1u), uint2(0u, 3u), uint2(1u, 0u), uint2(1u, 2u)
};
#endif

struct ViewParams
{
    float  tan_x;
    float  z_num;
    float  z_den_p1;
    float3 row_x;
    float3 row_y;
    float3 row_z;
    float4 dims; // width, height, inv_w, inv_h
    float3 cam_fwd;
};

static inline ViewParams rtdir_load_view_params(uint ud1_bytes)
{
    ByteAddressBuffer view_cb   = rage_raw_srv(ud1_bytes, SLOT_UD1_VIEW_CB);
    ByteAddressBuffer view_proj = rage_raw_srv(ud1_bytes, SLOT_UD1_VIEW_PROJ);

    float4 v4  = asfloat(view_cb.Load4(4u));   // tanX, zNum, zDen, ...
    float3 rx  = asfloat(view_cb.Load3(16u));
    float3 ry  = asfloat(view_cb.Load3(28u));
    float3 rz  = asfloat(view_cb.Load3(40u));
    float4 dim = asfloat(view_cb.Load4(68u));

    ViewParams vp;
    vp.tan_x    = v4.x;
    vp.z_num    = v4.y;
    vp.z_den_p1 = v4.z + 1.0f;
    vp.row_x    = rx;
    vp.row_y    = ry;
    vp.row_z    = rz;
    vp.dims     = dim;
    vp.cam_fwd  = asfloat(view_proj.Load3(272u));
    return vp;
}

static inline float3 rtdir_frustum_dir(ViewParams vp, float2 uv)
{
    float ndc_x = mad(uv.x, 2.0f, -1.0f);
    float ndc_y = mad(uv.y, -2.0f, 1.0f);
    return float3(
        mad(vp.row_x.x, ndc_x, mad(vp.row_x.y, ndc_y, vp.row_x.z)),
        mad(vp.row_y.x, ndc_x, mad(vp.row_y.y, ndc_y, vp.row_y.z)),
        mad(vp.row_z.x, ndc_x, mad(vp.row_z.y, ndc_y, vp.row_z.z)));
}

struct TraceResult
{
    float vis;
    float hit_t;
    float blocker_speed;
    bool  is_foliage_hit;
};

// Trace a single directional shadow ray through Near (with backface self-shadow
// pass-through re-trace) and Far TLASes, with full alpha-cutout evaluation.
static inline TraceResult rtdir_trace_sun_ray(
    uint   ud0_bytes,
    float3 origin,
    float3 ray_dir,
    float  t_min,
    float  far_t_min)
{
    TraceResult res;
    res.vis            = 1.0f;
    res.hit_t          = -1.0f;
    res.blocker_speed  = 0.0f;
    res.is_foliage_hit = false;

    float safe_tmin = max(t_min, 0.0f);
    if (!(safe_tmin <= 4096.0f))
    {
        return res;
    }

    bool   hit_any   = false;
    float  hit_t     = 4096.0f;
    float2 hit_bary  = float2(0.0f, 0.0f);
    uint   hit_mat   = 0u;
    uint   hit_prim  = 0u;
    bool   hit_front = true;

    // 1) Primary Near TLAS trace (mask 229 = 0xE5, non-opaque evaluated)
    RayDesc ray;
    ray.Origin    = origin;
    ray.Direction = ray_dir;
    ray.TMin      = safe_tmin;
    ray.TMax      = 4096.0f;

    RayQuery<RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> rq_near;
    rq_near.TraceRayInline(g_tlas_near, RAY_FLAG_NONE, 229u, ray);
    uint cutout_misses = 0u;
    uint iter = 0u;
    while (rq_near.Proceed())
    {
        if (iter >= 128u)
        {
            rq_near.Abort();
            break;
        }
        iter += 1u;
        float cand_t = rq_near.CandidateTriangleRayT();
        float3 hit_p = mad(cand_t, ray_dir, origin);
        if (rtdir_eval_non_opaque_candidate(
                ud0_bytes,
                rq_near.CandidateInstanceContributionToHitGroupIndex(),
                rq_near.CandidateGeometryIndex(),
                rq_near.CandidatePrimitiveIndex(),
                hit_p,
                rq_near.CandidateTriangleBarycentrics(),
                g_s3_lin_clamp,
                g_s2_lin_wrap,
                false,
                cutout_misses))
        {
            rq_near.CommitNonOpaqueTriangleHit();
        }
    }

    if (rq_near.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
    {
        hit_any   = true;
        hit_t     = rq_near.CommittedRayT();
        hit_bary  = rq_near.CommittedTriangleBarycentrics();
        hit_front = rq_near.CommittedTriangleFrontFace();
        hit_mat   = (rq_near.CommittedInstanceContributionToHitGroupIndex() & 0x3FFFu)
                  + (rq_near.CommittedGeometryIndex() & 0xFFFFFFu);
        hit_prim  = rq_near.CommittedPrimitiveIndex();

        // 2) Back-face self-shadow pass-through re-trace when hit_t < 0.4m & (mat.w0 & 0x2000)
        if (!hit_front && (hit_t < 0.4f))
        {
            ByteAddressBuffer mat_buf = rage_raw_srv(ud0_bytes, 8u);
            uint w0 = mat_buf.Load(hit_mat * 116u);
            if (((w0 >> 13) & 1u) != 0u)
            {
                float3 origin2 = mad(hit_t + 0.001f, ray_dir, origin);
                RayDesc ray2;
                ray2.Origin    = origin2;
                ray2.Direction = ray_dir;
                ray2.TMin      = safe_tmin;
                ray2.TMax      = 4096.0f;

                RayQuery<RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES> rq_near2;
                rq_near2.TraceRayInline(g_tlas_near, RAY_FLAG_NONE, 229u, ray2);
                uint cutout_misses2 = 0u;
                uint iter2 = 0u;
                while (rq_near2.Proceed())
                {
                    if (iter2 >= 128u)
                    {
                        rq_near2.Abort();
                        break;
                    }
                    iter2 += 1u;
                    float cand_t2 = rq_near2.CandidateTriangleRayT();
                    float3 hit_p2 = mad(cand_t2, ray_dir, origin2);
                    if (rtdir_eval_non_opaque_candidate(
                            ud0_bytes,
                            rq_near2.CandidateInstanceContributionToHitGroupIndex(),
                            rq_near2.CandidateGeometryIndex(),
                            rq_near2.CandidatePrimitiveIndex(),
                            hit_p2,
                            rq_near2.CandidateTriangleBarycentrics(),
                            g_s3_lin_clamp,
                            g_s2_lin_wrap,
                            false,
                            cutout_misses2))
                    {
                        rq_near2.CommitNonOpaqueTriangleHit();
                    }
                }

                if (rq_near2.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
                {
                    hit_any  = true;
                    hit_t    = rq_near2.CommittedRayT();
                    hit_bary = rq_near2.CommittedTriangleBarycentrics();
                    hit_mat  = (rq_near2.CommittedInstanceContributionToHitGroupIndex() & 0x3FFFu)
                             + (rq_near2.CommittedGeometryIndex() & 0xFFFFFFu);
                    hit_prim = rq_near2.CommittedPrimitiveIndex();
                }
                else
                {
                    hit_any = false;
                }
            }
        }
    }

    // 3) Far TLAS opaque trace (mask 160 = 0xA0, CULL_NON_OPAQUE) if Near missed
    if (!hit_any)
    {
        float safe_far_tmin = max(far_t_min, 0.0f);
        if (safe_far_tmin <= 4096.0f)
        {
            RayDesc ray_far;
            ray_far.Origin    = origin;
            ray_far.Direction = ray_dir;
            ray_far.TMin      = safe_far_tmin;
            ray_far.TMax      = 4096.0f;

            RayQuery<RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES | RAY_FLAG_CULL_NON_OPAQUE> rq_far;
            rq_far.TraceRayInline(g_tlas_far, RAY_FLAG_NONE, 160u, ray_far);
            rq_far.Proceed();
            if (rq_far.CommittedStatus() == COMMITTED_TRIANGLE_HIT)
            {
                hit_any  = true;
                hit_t    = rq_far.CommittedRayT();
                hit_bary = rq_far.CommittedTriangleBarycentrics();
                hit_mat  = (rq_far.CommittedInstanceContributionToHitGroupIndex() & 0x3FFFu)
                         + (rq_far.CommittedGeometryIndex() & 0xFFFFFFu);
                hit_prim = rq_far.CommittedPrimitiveIndex();
            }
        }
    }

    if (hit_any)
    {
        res.vis   = 0.0f;
        res.hit_t = hit_t;
        rtdir_eval_hit_blocker_motion(ud0_bytes, hit_mat, hit_prim, hit_bary, res.blocker_speed, res.is_foliage_hit);
    }
    return res;
}

// Evaluate cloud shadow attenuation at world-relative position P.
static inline float rtdir_eval_cloud_shadow(uint ud0_bytes, uint ud1_bytes, float3 pos_rel)
{
    ByteAddressBuffer sun_cloud  = rage_raw_srv(ud1_bytes, SLOT_UD1_SUN_CLOUD);
    ByteAddressBuffer cloud_edge = rage_raw_srv(ud0_bytes, 9u);

    float4 m0 = asfloat(sun_cloud.Load4(528u));
    float4 m1 = asfloat(sun_cloud.Load4(544u));
    float4 m2 = asfloat(sun_cloud.Load4(560u));

    float u = dot(m0.xyz, pos_rel) + m0.w;
    float v = dot(m1.xyz, pos_rel) + m1.w;
    float z = dot(m2.xyz, pos_rel) + m2.w;

    float2 edge_params = asfloat(cloud_edge.Load2(580u)); // x = outside_val, y = min_transmittance
    float2 ndc = mad(float2(u, v), 2.0f, -1.0f);
    float  c0 = 0.0f, c1 = 0.0f, c2 = 0.0f;
    float  edge_fade = 1.0f;

    if (abs(ndc.x) <= 1.0f && abs(ndc.y) <= 1.0f)
    {
        Texture2D<float4> cloud_tex = rtdir_tex2d_f4(ud0_bytes, 39u);
        float4 c = cloud_tex.SampleLevel(g_s1_lin_mp_clamp, float2(u, v), 1.0f);
        c0 = c.x;
        c1 = c.y;
        c2 = c.z;
        edge_fade = saturate((max(abs(ndc.x), abs(ndc.y)) - 0.9f) * 10.0f);
    }

    float tau = min(c2, max(0.0f, mad(c1, z, -c0)));
    float tr  = saturate(exp2(-1.442695f * tau) + edge_params.y);
    return lerp(tr, edge_params.x, edge_fade);
}

// Compute pixel shading normal (with detail normal & clearcoat normal blending),
// SSS amount, SSS profile index, material flags, and geometric normal from ud0[42].
static inline void rtdir_decode_surface(
    uint ud0_bytes,
    ViewParams vp,
    uint2 pix,
    float2 uv,
    float3 fdir,
    float3 base_n,
    out float3 out_shad_n,
    out float3 out_geom_n,
    out uint   out_mat_flags,
    out float  out_sss_amount,
    out uint   out_sss_prof,
    out uint   out_entity_id)
{
    Texture2D<float4> gbuf0    = rtdir_tex2d_f4(ud0_bytes, 30u);
    Texture2D<float4> gbuf_off = rtdir_tex2d_f4(ud0_bytes, 43u);
    Texture2D<float4> gbuf_gz  = rtdir_tex2d_f4(ud0_bytes, 42u);
    Texture2D<float4> gbuf_sp  = rtdir_tex2d_f4(ud0_bytes, 34u);
    Texture2D<float4> gbuf_cn  = rtdir_tex2d_f4(ud0_bytes, 36u);

    float  mat_w   = gbuf0.Load(int3(pix, 0)).w;
    float4 off_v   = gbuf_off.Load(int3(pix, 0));
    float  gz_raw  = abs(gbuf_gz.Load(int3(pix, 0)).x);
    float4 sp_v    = gbuf_sp.Load(int3(pix, 0));
    float4 cn_v    = gbuf_cn.Load(int3(pix, 0));

    uint mat_id = uint(mat_w * 255.0f) & 31u;
    uint mflags = kMatFlagsLut[mat_id];
    out_entity_id = uint(off_v.z * 255.0f) | (uint(off_v.w * 255.0f) << 8);

    // Geometric normal from finite-difference depth (ud0[42])
    float gz_lin = vp.z_num * rcp(vp.z_den_p1 - gz_raw);
    float3 p0 = fdir * gz_lin;

    int max_x = int(vp.dims.x) - 1;
    int max_y = int(vp.dims.y) - 1;
    int dx = (int(pix.x) == max_x) ? -1 : 1;
    int dy = (int(pix.y) == max_y) ? -1 : 1;

    int2 px_x = int2(clamp(int(pix.x) + dx, 0, max_x), clamp(int(pix.y), 0, max_y));
    int2 px_y = int2(clamp(int(pix.x), 0, max_x), clamp(int(pix.y) + dy, 0, max_y));

    float gx_lin = vp.z_num * rcp(vp.z_den_p1 - abs(gbuf_gz.Load(int3(px_x, 0)).x));
    float gy_lin = vp.z_num * rcp(vp.z_den_p1 - abs(gbuf_gz.Load(int3(px_y, 0)).x));

    float2 uv_x = float2((float(pix.x) + 0.5f + float(dx)) * vp.dims.z, uv.y);
    float2 uv_y = float2(uv.x, (float(pix.y) + 0.5f + float(dy)) * vp.dims.w);

    float3 dp_x = rtdir_frustum_dir(vp, uv_x) * gx_lin - p0;
    float3 dp_y = rtdir_frustum_dir(vp, uv_y) * gy_lin - p0;
    float3 gn   = cross(dp_y, dp_x) * ((dx != dy) ? -1.0f : 1.0f);
    float gn_sq = dot(gn, gn);
    out_geom_n  = (gn_sq > 0.0f) ? (gn * rsqrt(gn_sq)) : base_n;

    float3 coat_n  = rtdir_decode_oct12(cn_v.xyz);
    float  coat_w  = 1.0f - cn_v.w;

    float3 shad_n  = base_n;
    float  sss_amt = sp_v.w;
    uint   sss_prf = 0u;

    if ((mflags & 128u) == 0u)
    {
        Texture2D<float4> gbuf_det = rtdir_tex2d_f4(ud0_bytes, 58u);
        float4 det_v = gbuf_det.Load(int3(pix, 0));

        if ((mflags & 9216u) == 0u)
        {
            if ((mflags & 5u) == 5u)
            {
                sss_amt = 0.0f;
            }
            else if ((mflags & 32769u) == 32769u || (mflags & 3u) == 3u || (mflags & 4097u) == 4097u)
            {
                sss_amt = 0.0f;
            }
            else if ((mflags & 12u) == 12u)
            {
                if (((mflags >> 5) & 1u) != 0u)
                {
                    uint det_u16 = uint(det_v.z * 255.0f) + (uint(det_v.w * 255.0f) << 8);
                    ByteAddressBuffer global_cb = rage_raw_srv(ud0_bytes, 10u);
                    sss_prf = global_cb.Load((det_u16 > 32767u) ? 1504u : 1508u);
                }
                if (sp_v.w > 0.0f)
                {
                    mflags |= 16u;
                }
                sss_amt = sp_v.w;
            }
            else if ((mflags & 10u) == 10u)
            {
                if (sp_v.w > 0.0f)
                {
                    mflags |= 16u;
                }
                sss_amt = sp_v.w;
            }
            else if ((mflags & 32832u) == 32832u)
            {
                sss_amt = 0.0f;
            }
            else if ((mflags & 4096u) != 0u)
            {
                sss_amt = ((mflags & 131088u) == 131088u) ? (float((uint(sp_v.w * 255.0f) >> 4) & 15u) * (1.0f / 15.0f)) : 0.0f;
            }
            else if ((mflags & 16u) != 0u)
            {
                sss_amt = (mat_id == 27u) ? (float((uint(sp_v.w * 255.0f) >> 4) & 15u) * (1.0f / 15.0f)) : sp_v.w;
            }
            else if ((mflags & 16897u) == 0u && mflags != 0u && sp_v.w > 0.0f)
            {
                mflags |= 16u;
                sss_amt = sp_v.w;
            }
            else
            {
                sss_amt = 0.0f;
            }
        }
        else
        {
            // Detail / clearcoat / wet surface normal blending
            Buffer<uint> coat_mask_buf = rtdir_tbuf_u1(ud0_bytes, 5u);
            uint lin_idx = uint(mad(vp.dims.x, float(pix.y), float(pix.x)));
            bool has_coat_bit = ((coat_mask_buf.Load(lin_idx >> 5) >> (lin_idx & 31u)) & 1u) != 0u;

            float3 cur_n   = base_n;
            float3 blend_n = coat_n;
            float  blend_w = 0.0f;
            uint   use_blend = 0u;

            if ((mflags & 8192u) == 0u)
            {
                if (((mflags >> 10) & 1u) != 0u)
                {
                    uint det0 = uint(det_v.x * 255.0f);
                    uint det1 = uint(det_v.y * 255.0f);
                    uint frame_slot = det0 | ((det1 & 7u) << 8);
                    use_blend = (uint(off_v.x * 255.0f) >> 6) & 1u;

                    ByteAddressBuffer global_cb = rage_raw_srv(ud0_bytes, 10u);
                    sss_prf = global_cb.Load(1500u);
                    sss_amt = 0.0f;

                    float3 t_axis = float3(1.0f, 0.0f, 0.0f);
                    float3 b_axis = float3(0.0f, 1.0f, 0.0f);
                    float3 n_axis = float3(0.0f, 0.0f, 1.0f);
                    float3 work_n = base_n;

                    if (frame_slot != 2047u)
                    {
                        ByteAddressBuffer frame_buf = rage_raw_srv(ud0_bytes, 15u);
                        float3 f_t = asfloat(frame_buf.Load3(frame_slot << 5));
                        float3 f_n = asfloat(frame_buf.Load3((frame_slot << 5) + 12u));
                        t_axis = normalize(f_t - f_n * dot(f_t, f_n));
                        b_axis = normalize(cross(f_n, f_t));
                        n_axis = f_n;

                        if (det_v.z < 1.0f)
                        {
                            ByteAddressBuffer det_cb = rage_raw_srv(ud0_bytes, 66u);
                            float2 det_p = asfloat(det_cb.Load2(56u));
                            Texture2D<float4> det_tex = rtdir_tex2d_f4(ud0_bytes, 22u);
                            float2 dn = mad(det_tex.SampleLevel(g_s2_lin_wrap, sp_v.yz * det_p.y, 0.0f).xy, 2.0f, -1.0f) * det_p.x;
                            work_n = normalize(mad(t_axis * dn.x + b_axis * dn.y, 1.0f - det_v.z, base_n));
                        }
                    }

                    blend_n = normalize(lerp(work_n, coat_n, coat_w));
                    blend_w = coat_w;
                    mflags |= 1u;

                    float extra_w = ((det1 & 8u) == 0u) ? det_v.z : 0.0f;
                    if (frame_slot != 2047u && extra_w > 0.019607844f)
                    {
                        ByteAddressBuffer det_cb = rage_raw_srv(ud0_bytes, 66u);
                        float3 cparams = asfloat(det_cb.Load3(80u));
                        float2 dir2 = mad(sp_v.yz, 2.0f, -1.0f);
                        float3 tang_dir = normalize(t_axis * dir2.x + b_axis * dir2.y);
                        float k = pow(saturate(cparams.x * length(dir2)), cparams.z);
                        float3 tilted = normalize(lerp(n_axis, -tang_dir, cparams.y * (1.0f - k)));
                        cur_n = normalize(lerp(base_n, tilted, extra_w));
                        mflags |= 2053u;
                    }
                }
            }
            else
            {
                uint det_u8 = uint(det_v.x * 255.0f);
                mflags |= 16u;
                sss_amt = det_v.w;
                sss_prf = det_u8 & 127u;
                use_blend = (((det_u8 & 128u) != 0u) || has_coat_bit) ? ((uint(off_v.x * 255.0f) >> 6) & 1u) : 0u;
                if (has_coat_bit)
                {
                    blend_n = normalize(lerp(base_n, coat_n, coat_w));
                    blend_w = coat_w;
                }
            }

            if (use_blend != 0u && (((mflags & 1024u) != 0u) || has_coat_bit))
            {
                shad_n = normalize(lerp(cur_n, blend_n, blend_w));
            }
            else
            {
                shad_n = cur_n;
            }
        }
    }

    out_shad_n     = shad_n;
    out_mat_flags  = mflags;
    out_sss_amount = sss_amt;
    out_sss_prof   = sss_prf;
}

// Compute ray origin (with normal offset and optional SSS push-in) and tMin / farTMin.
static inline void rtdir_build_ray_origin_and_tmins(
    uint   ud0_bytes,
    float3 pos_rel,
    float3 base_n,
    float3 shad_n,
    float3 geom_n,
    float3 ray_dir,
    float  abs_lin_z,
    float  slope_bias,
    float  texel_bias_2z,
    float  bn_jitter,
    uint   stencil,
    uint   mat_flags,
    float  sss_amount,
    uint   sss_prof,
    uint   entity_id,
    out float3 out_origin,
    out float  out_t_min,
    out float  out_far_t_min)
{
    uint st7 = stencil & 7u;
    uint st3 = stencil & 3u;
    bool sss_on = (sss_amount > 0.0f) && (st7 != 5u);

    float ndot_gs = dot(geom_n, shad_n);
    float curve   = saturate(1.0f - (ndot_gs * ndot_gs) * (ndot_gs * ndot_gs));
    float base_off = (sss_on && ((mat_flags & 3104u) == 0u)) ? 0.005f : 0.001f;
    float min_off  = (st3 == 1u) ? 0.0f : (0.0025f * abs_lin_z);
    float n_off    = max(mad(bn_jitter, base_off, base_off) * curve, min_off);

    float3 origin = mad(n_off, base_n, pos_rel);
    float  ndotl  = dot(base_n, ray_dir);

    if (sss_on && (ndotl < 0.0f))
    {
        bool block_push = false;
        if (st7 == 0u)
        {
            ByteAddressBuffer ent_buf  = rage_raw_srv(ud0_bytes, 19u);
            ByteAddressBuffer draw_buf = rage_raw_srv(ud0_bytes, 3u);
            uint draw_idx = ent_buf.Load(entity_id * 48u + 12u) >> 16;
            uint dflags   = draw_buf.Load((draw_idx << 5) + 24u);
            block_push = (((dflags >> 20) & 1u) != 0u);
        }
        if (!block_push)
        {
            float push = (st3 == 1u) ? 0.03f : 0.1f;
            if (sss_prof != 0u)
            {
                ByteAddressBuffer sss_buf = rage_raw_srv(ud0_bytes, 20u);
                uint po = sss_prof * 48u;
                float s_pow = asfloat(sss_buf.Load(po + 36u));
                float s_min = asfloat(sss_buf.Load(po + 40u));
                float s_max = asfloat(sss_buf.Load(po + 44u));
                float t_s   = (s_pow == 0.0f) ? 1.0f : pow(max(1.0f - sss_amount, 0.0f), s_pow);
                push = lerp(s_min, s_max, t_s);
            }
            origin = mad(-push, base_n, pos_rel);
        }
    }

    float t_min = max(0.001f, slope_bias + texel_bias_2z);
    float s_fade = smoothstep(140.0f, 200.0f, abs_lin_z);
    float far_t_min = t_min + 8.5f + slope_bias + (0.2f * rcp(max(0.1f, abs(ndotl)))) - 5.0f * s_fade;

    out_origin    = origin;
    out_t_min     = t_min;
    out_far_t_min = far_t_min;
}

// Compute jittered sun ray direction from blue noise table ud0[18] + ud1[SUN_BASIS].
static inline float3 rtdir_sample_sun_ray(
    uint   ud0_bytes,
    uint   ud1_bytes,
    uint2  pix,
    uint   bn_slice_sh14,
    float  cos_sun_angle,
    out float out_bn_z)
{
    Buffer<uint> bn_buf = rtdir_tbuf_u1(ud0_bytes, 18u);
    uint bn_idx = bn_slice_sh14 | ((pix.y & 127u) << 7) | (pix.x & 127u);
    uint bn_raw = bn_buf.Load(bn_idx);

    float b0 = float(bn_raw & 255u) + 0.5f;
    float b1 = float((bn_raw >> 8) & 255u) + 0.5f;
    float b2 = float((bn_raw >> 16) & 255u) + 0.5f;

    float sx = mad(0.0078125f, b0, -1.0f);
    float sy = mad(0.0078125f, b1, -1.0f);
    out_bn_z = 0.00390625f * b2;

    // Shirley-Chiu concentric square-to-disk mapping
    float r, theta;
    if (abs(sx) > abs(sy))
    {
        r     = sx;
        theta = 0.78539819f * (sy * rcp(sx));
    }
    else
    {
        r     = sy;
        theta = (sy != 0.0f) ? mad(-0.78539819f, sx * rcp(sy), 1.5707964f) : 0.0f;
    }

    float sin_angle = sqrt(max(0.0f, 1.0f - cos_sun_angle * cos_sun_angle));
    float disk_r    = r * sin_angle;
    float dx        = disk_r * cos(theta);
    float dy        = disk_r * sin(theta);
    float dz        = sqrt(max(0.0f, 1.0f - dx * dx - dy * dy));

    ByteAddressBuffer sun_cloud = rage_raw_srv(ud1_bytes, SLOT_UD1_SUN_CLOUD);
    ByteAddressBuffer sun_basis = rage_raw_srv(ud1_bytes, SLOT_UD1_SUN_BASIS);

    float3 sun_dir_in = float3(
        asfloat(sun_cloud.Load(8u)),
        asfloat(sun_cloud.Load(24u)),
        asfloat(sun_cloud.Load(40u)));
    float3 sun_t = asfloat(sun_basis.Load3(208u));
    float3 sun_b = asfloat(sun_basis.Load3(224u));

    return mad(sun_b, dy, mad(sun_t, dx, -sun_dir_in * dz));
}

// Reproject pixel into previous frame PrevShadow (ud1[PREV_SHADOW]) using PrevDepth (ud1[PREV_DEPTH]).
static inline bool rtdir_reproject_history(
    uint       ud0_bytes,
    uint       ud1_bytes,
    ViewParams vp,
    uint2      pix,
    float      signed_lin_z,
    float      z_scale,
    out float  out_hist_vis,
    out float  out_hist_cnt)
{
    out_hist_vis = 0.0f;
    out_hist_cnt = 0.0f;

    Texture2D<float4> mv_tex = rtdir_tex2d_f4(ud1_bytes, SLOT_UD1_MOTION_VEC);
    float2 mv = mv_tex.Load(int3(pix, 0)).xy;

    float2 cur_px  = float2(pix) + 0.5f;
    float2 prev_px = cur_px + mv;
    float2 prev_uv = prev_px * vp.dims.zw;
    float2 prev_ndc = mad(prev_uv, 2.0f, -1.0f);

    if (!(abs(prev_ndc.x) < 1.0f && abs(prev_ndc.y) < 1.0f))
    {
        return false;
    }

    float2 g_coord = mad(vp.dims.xy, prev_uv, -0.5f);
    float2 g_floor = floor(g_coord);
    float2 g_frac  = frac(g_coord);
    float2 g_uv    = (g_floor + 1.0f) * vp.dims.zw;

    Texture2D<uint>   prev_sh_tex = rtdir_tex2d_u1(ud1_bytes, SLOT_UD1_PREV_SHADOW);
    Texture2D<float4> prev_dp_tex = rtdir_tex2d_f4(ud1_bytes, SLOT_UD1_PREV_DEPTH);

    uint4  ps_raw = prev_sh_tex.GatherRed(g_s0_pt_clamp, g_uv);
    float4 pd_raw = prev_dp_tex.GatherRed(g_s0_pt_clamp, g_uv);

    // GatherRed order: .x=(0,1) BL, .y=(1,1) BR, .z=(1,0) TR, .w=(0,0) TL
    float4 bw = float4(
        (1.0f - g_frac.x) * g_frac.y,
        g_frac.x          * g_frac.y,
        g_frac.x          * (1.0f - g_frac.y),
        (1.0f - g_frac.x) * (1.0f - g_frac.y));

    uint4  cnt_u = (ps_raw >> 8) & 15u;
    float4 vis_s = float4(ps_raw & 255u) * (1.0f / 255.0f);
    float4 vis_l = vis_s * vis_s;

    // Perpendicular world-space reprojection error against previous frame camera basis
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

    float3 cur_pos = rtdir_frustum_dir(vp, cur_px * vp.dims.zw) * abs(signed_lin_z);

    float mult = (signed_lin_z < 0.0f) ? 3.0f : 18.0f;
    float err_thresh = max(1.0f, z_scale) * mult * (2.0f * vp.tan_x * abs(signed_lin_z) * vp.dims.w);

    float4 w_valid = float4(0.0f, 0.0f, 0.0f, 0.0f);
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
                w_valid[k] = bw[k];
            }
        }
    }

    float w_sum = w_valid.x + w_valid.y + w_valid.z + w_valid.w;
    if (w_sum <= 1e-4f)
    {
        return false;
    }

    float4 wn = w_valid * rcp(w_sum);
    out_hist_vis = dot(vis_l, wn);
    out_hist_cnt = dot(float4(cnt_u), wn);
    return true;
}

// Evaluate one traced pixel completely: slope bias, cloud shadow, normal/SSS, ray trace.
struct PixelEval
{
    bool  valid_geom;
    float signed_lin_z;
    float texel_bias_2z;
    float sun_angle_rad;
    float3 base_n;
    float3 fdir;
    uint   stencil;
    TraceResult tr;
};

static inline PixelEval rtdir_eval_traced_pixel(
    uint       ud0_bytes,
    uint       ud1_bytes,
    ViewParams vp,
    uint2      pix,
    uint       tile_info,
    uint       bn_slice_sh14,
    uint       tid)
{
    PixelEval ev;
    ev.valid_geom    = false;
    ev.signed_lin_z  = 0.0f;
    ev.texel_bias_2z = 0.0f;
    ev.sun_angle_rad = 0.0f;
    ev.base_n        = float3(0.0f, 0.0f, 1.0f);
    ev.fdir          = float3(0.0f, 0.0f, 1.0f);
    ev.stencil       = 0u;
    ev.tr.vis        = 1.0f;
    ev.tr.hit_t      = -1.0f;
    ev.tr.blocker_speed  = 0.0f;
    ev.tr.is_foliage_hit = false;

    Texture2D<float4> depth_tex   = rtdir_tex2d_f4(ud1_bytes, SLOT_UD1_DEPTH);
    Texture2D<uint4>  stencil_tex = rtdir_tex2d_u4(ud0_bytes, 25u);

    float raw_d = depth_tex.Load(int3(pix, 0)).x;
    uint2 trace_pix = pix;

    // Sky 2x2 fallback: if chosen pixel is sky, scan 2x2 cell for nearest non-sky pixel
    if (raw_d == 0.0f)
    {
        uint bx = pix.x & ~1u;
        uint by = pix.y & ~1u;
        float d00 = depth_tex.Load(int3(bx,      by,      0)).x;
        float d10 = depth_tex.Load(int3(bx | 1u, by,      0)).x;
        float d01 = depth_tex.Load(int3(bx,      by | 1u, 0)).x;
        float d11 = depth_tex.Load(int3(bx | 1u, by | 1u, 0)).x;

        float best_d = d00;
        uint  best_i = 0u;
        if (d10 > best_d) { best_d = d10; best_i = 1u; }
        if (d01 > best_d) { best_d = d01; best_i = 2u; }
        if (d11 > best_d) { best_d = d11; best_i = 3u; }

        raw_d = best_d;
        trace_pix = uint2(bx | (best_i & 1u), by | (best_i >> 1));
    }

    bool has_geom = (raw_d != 0.0f) && (float(trace_pix.x) < vp.dims.x) && (float(trace_pix.y) < vp.dims.y);

    float signed_z = 0.0f;
    uint  stencil  = 0u;
    bool  is_sec_depth = false;
    float2 uv = (float2(trace_pix) + 0.5f) * vp.dims.zw;

    if (has_geom)
    {
        stencil  = stencil_tex.Load(int3(trace_pix, 0)).y;
        signed_z = rtdir_linearize_depth_signed(raw_d, stencil, vp.z_num, vp.z_den_p1);

#if RTDIR_TILED
        if ((tile_info & 128u) != 0u)
        {
            Texture2D<float4> sec_depth = rtdir_tex2d_f4(ud0_bytes, 45u);
            float sd = sec_depth.Load(int3(trace_pix, 0)).x;
            is_sec_depth = (abs(raw_d - sd) < 1e-5f);
        }
#endif
    }

    float abs_z = abs(signed_z);
    ByteAddressBuffer rt_cb = rage_raw_srv(ud0_bytes, 70u);
    float texel_bias_2z = asfloat(rt_cb.Load(208u)) * (2.0f * abs_z);

    float3 fdir   = rtdir_frustum_dir(vp, uv);
    float3 pos_rel = fdir * abs_z;

    float3 base_n = float3(0.0f, 0.0f, 1.0f);
    float  slope_bias = 0.0f;
    float  cloud_sh   = 1.0f;
    float  sss_mask   = 0.0f;
    float  cos_sun    = 1.0f;
    float  sun_angle  = 0.0f;
    float3 ray_dir    = float3(0.0f, 0.0f, 1.0f);
    float  bn_z       = 0.0f;

    float3 shad_n   = base_n;
    float3 geom_n   = base_n;
    uint   mflags   = 0u;
    float  sss_amt  = 0.0f;
    uint   sss_prf  = 0u;
    uint   ent_id   = 0u;

    if (has_geom)
    {
        Texture2D<float4> gbuf_n = rtdir_tex2d_f4(ud0_bytes, 52u);
        base_n = rtdir_decode_oct12(gbuf_n.Load(int3(trace_pix, 0)).yzw);

        // Slope-based ray offset bias from ud0[43].r & ud0[10][308]
        if (!is_sec_depth && !(signed_z < 0.0f))
        {
            Texture2D<float4> gbuf_off = rtdir_tex2d_f4(ud0_bytes, 43u);
            ByteAddressBuffer global_cb = rage_raw_srv(ud0_bytes, 10u);
            float scale_cb = asfloat(global_cb.Load(308u));
            float s = mad(gbuf_off.Load(int3(trace_pix, 0)).x, 2.0f, -1.0f);
            float d = 2.8795209f * abs(s) * s * scale_cb;
            float half_s = 0.5f * scale_cb;
            float proj = clamp(dot(-base_n, fdir) * d, -half_s, half_s);
            slope_bias = mad(0.5f, min(abs(d), half_s), 1.5f * abs(proj));
        }

        // Cloud shadow attenuation
#if RTDIR_TILED
        if ((tile_info & 8u) != 0u)
#endif
        {
            cloud_sh = rtdir_eval_cloud_shadow(ud0_bytes, ud1_bytes, pos_rel);
        }

        // SSS / soft penumbra mask from stencil bit 3 and ud0[59].r
        Texture2D<float4> sss_tex = rtdir_tex2d_f4(ud0_bytes, 59u);
        float st_sss = (((stencil >> 3) & 1u) != 0u) ? 1.0f : 0.0f;
        sss_mask = max(st_sss, sss_tex.Load(int3(trace_pix, 0)).x);

        if (!is_sec_depth)
        {
            float2 c_ang = asfloat(rt_cb.Load2(184u)); // x = clear, y = cloudy
            cos_sun = lerp(c_ang.y, c_ang.x, cloud_sh);
        }
        if (sss_mask > 0.0f)
        {
            float2 s_ang = asfloat(rt_cb.Load2(200u));
            float  sss_cos = lerp(s_ang.y, s_ang.x, cloud_sh);
            cos_sun = lerp(cos_sun, sss_cos, sss_mask);
        }

        ray_dir = rtdir_sample_sun_ray(ud0_bytes, ud1_bytes, trace_pix, bn_slice_sh14, cos_sun, bn_z);

        rtdir_decode_surface(
            ud0_bytes, vp, trace_pix, uv, fdir, base_n,
            shad_n, geom_n, mflags, sss_amt, sss_prf, ent_id);

        float2 r_ang = asfloat(rt_cb.Load2(176u));
        sun_angle = lerp(r_ang.y, r_ang.x, cloud_sh);
        if (sss_mask > 0.0f)
        {
            float2 rs_ang = asfloat(rt_cb.Load2(192u));
            float  sss_rad = lerp(rs_ang.y, rs_ang.x, cloud_sh);
            sun_angle = lerp(sun_angle, sss_rad, sss_mask);
        }
    }

    // Wave-coherent front-facing check (skip ray query if whole TG is back-facing without SSS)
    bool want_trace = has_geom && (is_sec_depth || (sss_amt > 0.0f) || (dot(base_n, ray_dir) > 0.0f));
    bool any_trace  = rtdir_tg_any(want_trace, tid);

    TraceResult tr;
    tr.vis            = has_geom ? 0.0f : 1.0f;
    tr.hit_t          = -1.0f;
    tr.blocker_speed  = 0.0f;
    tr.is_foliage_hit = false;

    if (any_trace && want_trace)
    {
        float3 origin;
        float  t_min, far_t_min;
        rtdir_build_ray_origin_and_tmins(
            ud0_bytes, pos_rel, base_n, shad_n, geom_n, ray_dir,
            abs_z, slope_bias, texel_bias_2z, bn_z,
            stencil, mflags, sss_amt, sss_prf, ent_id,
            origin, t_min, far_t_min);

        tr = rtdir_trace_sun_ray(ud0_bytes, origin, ray_dir, t_min, far_t_min);
    }

    ev.valid_geom    = has_geom;
    ev.signed_lin_z  = signed_z;
    ev.texel_bias_2z = texel_bias_2z;
    ev.sun_angle_rad = sun_angle;
    ev.base_n        = base_n;
    ev.fdir          = fdir;
    ev.stencil       = stencil;
    ev.tr            = tr;
    return ev;
}

// ============================================================================
// Main Compute Entry Point
// ============================================================================
[numthreads(8, 4, 1)]
void CS_RTShadowTraceHQ(
    uint3 gid  : SV_GroupID,
    uint  tid  : SV_GroupIndex)
{
    const uint ud0 = g_rage_table_base_bytes.x;
    const uint ud1 = g_rage_table_base_bytes.y;

    const uint lx = tid & 7u;
    const uint ly = (tid >> 3) & 3u;

    ViewParams vp = rtdir_load_view_params(ud1);

    // 1) Resolve block origin (base_x, base_y) and tile_info
    uint base_x = 0u;
    uint base_y = 0u;
    uint tile_info = 8u; // _0c84 always evaluates cloud shadow

#if RTDIR_TILED
    uint packed_tile = 0u;
    if (tid == 0u)
    {
        ByteAddressBuffer bucket_cb = rage_raw_srv(ud1, SLOT_UD1_TILE_BUCKET);
        ByteAddressBuffer off_cb    = rage_raw_srv(ud1, SLOT_UD1_TILE_OFFSETS);
        RWBuffer<uint>    tile_list = rtdir_rwtbuf_u1(ud0, 60u);

        uint bucket = bucket_cb.Load(0u) & 31u;
        uint t_off  = off_cb.Load(bucket << 3);
#if RTDIR_RPP_DIV == 1
        uint t_idx  = gid.x >> 3;
#elif RTDIR_RPP_DIV == 2
        uint t_idx  = gid.x >> 2;
#elif RTDIR_RPP_DIV == 4
        uint t_idx  = gid.x >> 1;
#else
        uint t_idx  = gid.x;
#endif
        packed_tile = tile_list.Load(t_off + t_idx);
    }
    packed_tile = rtdir_tg_read_first_active_u32(packed_tile, (tid == 0u), tid);

    uint tile_px_x = (packed_tile & 255u) << 4;
    uint tile_px_y = ((packed_tile >> 8) & 255u) << 4;
    tile_info      = packed_tile >> 16;

#if RTDIR_RPP_DIV == 1
    base_x = tile_px_x + ((gid.x << 3) & 8u) + lx;
    base_y = tile_px_y + ((gid.x << 1) & 12u) + ly;
#elif RTDIR_RPP_DIV == 2
    base_x = tile_px_x + ((gid.x << 3) & 8u) + lx;
    base_y = tile_px_y + ((gid.x << 2) & 8u) + (ly << 1);
#elif RTDIR_RPP_DIV == 4
    base_x = tile_px_x + (lx << 1);
    base_y = tile_px_y + ((gid.x << 3) & 8u) + (ly << 1);
#else
    base_x = tile_px_x + (lx << 1);
    base_y = tile_px_y + (ly << 2);
#endif

#else // !_Tiled (_0c84)
#if RTDIR_RPP_DIV == 1
    base_x = (gid.x << 3) + lx;
    base_y = (gid.y << 2) + ly;
#elif RTDIR_RPP_DIV == 2
    base_x = (gid.x << 3) + lx;
    base_y = ((gid.y << 2) + ly) << 1;
#elif RTDIR_RPP_DIV == 4
    base_x = ((gid.x << 3) + lx) << 1;
    base_y = ((gid.y << 2) + ly) << 1;
#else
    base_x = ((gid.x << 3) + lx) << 1;
    base_y = ((gid.y << 2) + ly) << 2;
#endif
#endif

    bool in_bounds = (float(base_x) < vp.dims.x) && (float(base_y) < vp.dims.y);
    uint2 tile8 = uint2(base_x >> 3, base_y >> 3);

    RWTexture2D<uint>   uav_flags  = rtdir_rwtex2d_u1(ud1, SLOT_UD1_UAV_TILEFLAGS);
    RWTexture2D<float4> uav_radius = rtdir_rwtex2d_f4(ud1, SLOT_UD1_UAV_RADIUS);
    RWTexture2D<uint>   uav_shadow = rtdir_rwtex2d_u1(ud1, SLOT_UD1_UAV_SHADOWOUT);

    ByteAddressBuffer rt_cb = rage_raw_srv(ud0, 70u);
    uint frame_cnt = rt_cb.Load(220u);

    uint prev_tflags = in_bounds ? uav_flags[tile8] : 0u;
    bool prev_reset  = ((prev_tflags & 2u) != 0u);
    uint eff_frame   = prev_reset ? 0u : frame_cnt;

    // Determine primary traced pixel & blue noise slice
    uint phase = eff_frame + tid;
#if RTDIR_RPP_DIV == 1
    uint2 pix0 = uint2(base_x, base_y);
    uint  bn_slice_sh14 = (eff_frame & 7u) << 14;
#elif RTDIR_RPP_DIV == 2
    uint2 off0 = kSubOffsets2[phase & 1u];
    uint2 pix0 = uint2(base_x + off0.x, base_y + off0.y);
    uint  bn_slice_sh14 = ((eff_frame >> 1) & 7u) << 14;
#elif RTDIR_RPP_DIV == 4
    uint2 off0 = kSubOffsets4[phase & 3u];
    uint2 pix0 = uint2(base_x + off0.x, base_y + off0.y);
    uint  bn_slice_sh14 = ((eff_frame >> 2) & 7u) << 14;
#else
    uint2 off0 = kSubOffsets8[phase & 7u];
    uint2 pix0 = uint2(base_x + off0.x, base_y + off0.y);
    uint  bn_slice_sh14 = ((eff_frame >> 3) & 7u) << 14;
#endif

    bool lane_active = in_bounds && (float(pix0.x) < vp.dims.x) && (float(pix0.y) < vp.dims.y);

    // 2) Evaluate primary pixel ray trace
    PixelEval ev0;
    if (lane_active)
    {
        ev0 = rtdir_eval_traced_pixel(ud0, ud1, vp, pix0, tile_info, bn_slice_sh14, tid);
    }
    else
    {
        // Keep all 32 lanes synchronized through rtdir_tg_any inside rtdir_eval_traced_pixel
        rtdir_tg_any(false, tid);
        ev0.valid_geom    = false;
        ev0.signed_lin_z  = 0.0f;
        ev0.texel_bias_2z = 0.0f;
        ev0.sun_angle_rad = 0.0f;
        ev0.base_n        = float3(0.0f, 0.0f, 1.0f);
        ev0.fdir          = float3(0.0f, 0.0f, 1.0f);
        ev0.stencil       = 0u;
        ev0.tr.vis        = 1.0f;
        ev0.tr.hit_t      = -1.0f;
        ev0.tr.blocker_speed  = 0.0f;
        ev0.tr.is_foliage_hit = false;
    }

    bool active_geom = lane_active && ev0.valid_geom;
    bool any_geom    = rtdir_tg_any(active_geom, tid);

    // If entire tile is pure sky, clear tile flags & return (safe: all 32 lanes agree on any_geom!)
    if (!any_geom)
    {
        if (in_bounds && ((tid & 3u) == 0u))
        {
            uav_flags[tile8] = 0u;
        }
        return;
    }

    // 3) Moving-blocker reset test & per-tile harmonic filter radius
    float penumbra_w = (ev0.tr.hit_t >= 0.0f) ? (tan(ev0.sun_angle_rad) * ev0.tr.hit_t) : 0.0f;
    float pen_thresh = max(0.05f, penumbra_w);
    bool  force_reset = (rt_cb.Load(212u) != 0u);
    bool  reset_hist  = force_reset || (ev0.tr.blocker_speed > pen_thresh);

    bool  has_hit   = active_geom && (ev0.tr.hit_t >= 0.0f);
    uint  hit_cnt   = rtdir_tg_countbits(has_hit, tid);
    float inv_px_r  = 0.0f;
    if (has_hit && (penumbra_w > 0.0f) && (ev0.texel_bias_2z > 0.0f))
    {
        float px_r = penumbra_w * rcp(ev0.texel_bias_2z);
        inv_px_r = (px_r > 0.0f) ? rcp(px_r) : 0.0f;
    }
    float sum_inv_r = rtdir_tg_sum_f32(inv_px_r, tid);
    float tile_radius_px = (hit_cnt > 0u && sum_inv_r > 0.0f) ? (float(hit_cnt) * rcp(sum_inv_r)) : 0.0f;

    // Grazing-angle sensitivity for reprojection tolerance
    float ndotv_abs = abs(dot(ev0.fdir, ev0.base_n));
    float graze_sq  = (1.0f - ndotv_abs) * (1.0f - ndotv_abs);
    bool  is_st3    = ((ev0.stencil & 7u) == 3u);
    float depth_tol = is_st3 ? 0.035f : mad(graze_sq, 0.015f, 0.02f);
    float z_scale   = is_st3 ? 10.0f  : mad(5.0f, graze_sq, 1.0f);

    // 4) Temporal blend for traced pixel pix0
    float out_vis0 = ev0.tr.vis;
    float out_cnt0 = reset_hist ? 0.0f : 1.0f;

#if RTDIR_TEMPORAL
    if (active_geom && !reset_hist)
    {
        float max_samples = ((ev0.signed_lin_z < 0.0f) || ev0.tr.is_foliage_hit) ? 1.0f : 4.0f;
        float h_vis, h_cnt;
        if (rtdir_reproject_history(ud0, ud1, vp, pix0, ev0.signed_lin_z, z_scale, h_vis, h_cnt))
        {
            float new_cnt = min(h_cnt + 1.0f, max_samples);
            float blend_a = rcp(max(1.0f, new_cnt));
            out_vis0 = lerp(h_vis, ev0.tr.vis, blend_a);
            out_cnt0 = new_cnt;
        }
        else
        {
            out_vis0 = ev0.tr.vis;
            out_cnt0 = 1.0f;
        }
    }
#endif

    if (out_vis0 < 0.00024414062f)
    {
        out_vis0 = 0.0f;
    }

    // Store traced pixel pix0
    if (active_geom)
    {
        uav_shadow[pix0] = rtdir_pack_shadow_u16(out_vis0, out_cnt0, (RTDIR_TEMPORAL != 0));
    }

    // Track uniformity across all written pixels in this 32-lane TG
    uint  first_v_u32 = rtdir_tg_read_first_active_u32(asuint(out_vis0), active_geom, tid);
    float first_v     = asfloat(first_v_u32);
    bool  tile_uniform = !rtdir_tg_any(active_geom && (out_vis0 != first_v), tid);
    bool  all_zero     = tile_uniform && (first_v == 0.0f);
    bool  all_one      = tile_uniform && (first_v == 1.0f);

    // 5) Subpixel reconstruction for RPP_DIV > 1 (1/2, 1/4, 1/8 RPP)
#if RTDIR_RPP_DIV > 1
    // Share traced pixel (signed_lin_z, tr.vis, valid_weight) across 4-lane horizontal quad
    uint4 q_z_u32 = rtdir_quad_gather_u32(asuint(ev0.signed_lin_z), tid);
    uint4 q_v_u32 = rtdir_quad_gather_u32(asuint(ev0.tr.vis), tid);
    uint4 q_c_u32 = rtdir_quad_gather_u32(asuint(reset_hist ? 0.0f : 1.0f), tid);

    float4 q_z = float4(asfloat(q_z_u32.x), asfloat(q_z_u32.y), asfloat(q_z_u32.z), asfloat(q_z_u32.w));
    float4 q_v = float4(asfloat(q_v_u32.x), asfloat(q_v_u32.y), asfloat(q_v_u32.z), asfloat(q_v_u32.w));
    float4 q_c = float4(asfloat(q_c_u32.x), asfloat(q_c_u32.y), asfloat(q_c_u32.z), asfloat(q_c_u32.w));

    Texture2D<float4> depth_tex   = rtdir_tex2d_f4(ud1, SLOT_UD1_DEPTH);
    Texture2D<uint4>  stencil_tex = rtdir_tex2d_u4(ud0, 25u);

    [unroll]
    for (uint s = 1u; s < uint(RTDIR_RPP_DIV); ++s)
    {
#if RTDIR_RPP_DIV == 2
        uint2 s_off = kSubOffsets2[(phase + s) & 1u];
#elif RTDIR_RPP_DIV == 4
        uint2 s_off = kSubOffsets4[(phase + s) & 3u];
#else
        uint2 s_off = kSubOffsets8[(phase + s) & 7u];
#endif
        uint2 spix = uint2(base_x + s_off.x, base_y + s_off.y);
        bool  spix_in = in_bounds && (float(spix.x) < vp.dims.x) && (float(spix.y) < vp.dims.y);

        float s_vis = out_vis0;
        float s_cnt = out_cnt0;
        bool  s_valid = false;

        if (spix_in)
        {
            float s_raw_d = depth_tex.Load(int3(spix, 0)).x;
            if (s_raw_d != 0.0f)
            {
                s_valid = true;
                uint  s_st   = stencil_tex.Load(int3(spix, 0)).y;
                float s_linz = rtdir_linearize_depth_signed(s_raw_d, s_st, vp.z_num, vp.z_den_p1);

                bool need_quad_fallback = false;
                if (reset_hist)
                {
                    float rel_d = (ev0.signed_lin_z != 0.0f) ? abs(1.0f - abs(ev0.signed_lin_z) * rcp(max(abs(s_linz), 1e-6f))) : 1.0f;
                    bool  same_sign = ((s_linz < 0.0f) == (ev0.signed_lin_z < 0.0f));
                    if (rel_d < 0.02f && same_sign)
                    {
                        s_vis = ev0.tr.vis;
                        s_cnt = 0.0f;
                    }
                    else
                    {
                        need_quad_fallback = true;
                    }
                }
                else
                {
                    float h_vis, h_cnt;
                    if (rtdir_reproject_history(ud0, ud1, vp, spix, s_linz, z_scale, h_vis, h_cnt))
                    {
                        s_vis = h_vis;
                        s_cnt = h_cnt;
                    }
                    else
                    {
                        float rel_d = (ev0.signed_lin_z != 0.0f) ? abs(1.0f - abs(ev0.signed_lin_z) * rcp(max(abs(s_linz), 1e-6f))) : 1.0f;
                        if (rel_d >= depth_tol)
                        {
                            need_quad_fallback = true;
                        }
                        else
                        {
                            s_vis = ev0.tr.vis;
                            s_cnt = 1.0f;
                        }
                    }
                }

                if (need_quad_fallback)
                {
                    float4 qw = float4(0.0f, 0.0f, 0.0f, 0.0f);
                    float abs_sz = abs(s_linz);
                    [unroll]
                    for (uint q = 0u; q < 4u; ++q)
                    {
                        float qaz = abs(q_z[q]);
                        if (qaz > 0.0f && abs(1.0f - abs_sz * rcp(qaz)) < 0.025f)
                        {
                            qw[q] = 1.0f;
                        }
                    }
                    float qw_sum = qw.x + qw.y + qw.z + qw.w;
                    if (qw_sum > 0.0f)
                    {
                        float4 qn = qw * rcp(qw_sum);
                        s_vis = dot(q_v, qn);
                        s_cnt = dot(q_c, qn);
                    }
                    else
                    {
                        s_vis = 0.25f * (q_v.x + q_v.y + q_v.z + q_v.w);
                        s_cnt = 0.0f;
                    }
                }

                if (s_vis < 0.00024414062f)
                {
                    s_vis = 0.0f;
                }
                uav_shadow[spix] = rtdir_pack_shadow_u16(s_vis, s_cnt, (RTDIR_TEMPORAL != 0));
            }
        }

        uint  sv_first_u32 = rtdir_tg_read_first_active_u32(asuint(s_vis), s_valid, tid);
        float sv_first     = asfloat(sv_first_u32);
        bool  s_unif       = !rtdir_tg_any(s_valid && (s_vis != sv_first), tid);
        tile_uniform = tile_uniform && s_unif;
        all_zero     = all_zero && s_unif && (sv_first == 0.0f);
        all_one      = all_one  && s_unif && (sv_first == 1.0f);
    }
#endif

    // 6) Tile flags & filter radius UAV outputs (8x8 tile granularity)
    bool any_hit_non_fol = rtdir_tg_any(has_hit && !ev0.tr.is_foliage_hit, tid);
    bool all_hits_fol    = (!reset_hist) && (hit_cnt > 0u) && (!any_hit_non_fol);
    bool any_reset       = rtdir_tg_any(active_geom && reset_hist, tid);

    uint out_flags = (any_reset ? 2u : 0u)
                   | (all_hits_fol ? 16u : 0u)
                   | (all_one ? 32u : 0u)
                   | (all_zero ? 128u : 0u);

    float out_r = tile_uniform ? 0.0f : (tile_radius_px * (1.0f / 48.0f));
    float out_v = tile_uniform ? 0.0f : 1.0f;

    if (in_bounds)
    {
        uav_flags[tile8]  = out_flags;
        uav_radius[tile8] = float4(out_r, out_v, out_r, out_r);
    }
}
