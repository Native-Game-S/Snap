// Clean-room HLSL implementation of scattering_transmittance_system:CS_DensityShadowMap family
// Keys:
//   DSM_MODE=0 (Full):          3d552943ae06458a9245ac2bffd52d16 (CS_DensityShadowMap_7a7c304b_Wrapped)
//   DSM_MODE=1 (Checkerboard):  d10b930cff6771acd27c1b7f6018ccf4 (CS_DensityShadowMapCheckerboard_7a7c304b_Wrapped)
//   DSM_MODE=2 (TimeSlice2x2):  4aac12dfe93f199d5ecb2cfb778e7114 (CS_DensityShadowMapTimeSlice2x2_7a7c304b_Wrapped)
//   DSM_MODE=3 (TimeSlice4x4):  9492dd362cec1532b7f0867d6d730292 (CS_DensityShadowMapTimeSlice4x4_7a7c304b_Wrapped)
//
// Raymarches the 4-layer volumetric cloud density field from the sun to build the 2D linear
// deep shadow map (first_hit_t * avg_sigma, avg_sigma, end_march_t * end_sigma).
//
// Root-cause fixes vs offline-translated Wave32 DXIL:
//  1. Replaces the unbounded FP32 `+= 1.0f` loop induction variable with a bounded integer
//     loop + IEEE-754 finite guard (eliminates infinite loop on NaN/huge march distance).
//  2. Eliminates three 33-instruction software mantissa-refinement rcp chains (99 insts -> 3
//     native FP32 divisions) and Wave32 (32,1,1) 2x loop bloat.

#include "cloud_density_common.hlsli"

#ifndef DSM_MODE
#define DSM_MODE 0
#endif

SamplerState g_samp0 : register(s0, space0); // cloud 3D map sampler
SamplerState g_samp1 : register(s1, space0); // cloud 3D detail noise sampler

#if DSM_MODE == 1
groupshared float3 g_cb_tile[64];
#endif

[numthreads(8, 8, 1)]
void CS_DensityShadowMap(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint tx = (gid.x << 3) + gtid.x;
    const uint ty = (gid.y << 3) + gtid.y;

    RageCBV           cb_shad  = rage_cbv(t1, 1u);
    ByteAddressBuffer cb_cam   = rage_raw_srv(t0, 8u);
    RageCBV           cb_cloud = rage_cbv(t0, 101u);

#if DSM_MODE == 0
    const uint px = tx;
    const uint py = ty;
#elif DSM_MODE == 1
    const uint parity = ty & 1u;
    const uint px = (tx << 1) | parity;
    const uint py = ty;
#elif DSM_MODE == 2
    const uint slice_idx = cb_cloud.Load<uint>(1036u);
    const uint px = (tx << 1) | (slice_idx & 1u);
    const uint py = (ty << 1) + (slice_idx >> 1);
#elif DSM_MODE == 3
    const uint slice_idx = cb_cloud.Load<uint>(1036u);
    const uint px = (tx << 2) | (slice_idx & 3u);
    const uint py = (ty << 2) + (slice_idx >> 2);
#endif

    const float3 basis_x = cb_shad.Load<float3>(528u);
    const float3 basis_y = cb_shad.Load<float3>(544u);
    const float3 ray_dir = cb_shad.Load<float3>(560u);

    const float2 cam_yx = cb_cam.Load<float2>(600u);

    const float  inv_dim       = cb_cloud.Load<float>(1088u);
    const float  max_march_len = cb_cloud.Load<float>(1100u);
    const float3 grid_origin   = cb_cloud.Load<float3>(1248u);
    const float  planet_r_m    = cb_cloud.Load<float>(2328u);
    const float4 cloud_alt4    = cb_cloud.Load<float4>(992u); // min_alt, _, inv_thick, r_top_sphere

    const float inv_bx_len = rsqrt(mad(basis_x.z, basis_x.z, mad(basis_x.x, basis_x.x, basis_x.y * basis_x.y)));
    const float ndc_x = mad((float(int(px)) + 0.5f) * 2.0f, inv_dim, -1.0f);
    const float ndc_y = mad((float(int(py)) + 0.5f) * 2.0f, inv_dim, -1.0f);

    // Prevent DXC fast-math reassociation of (basis_x * inv_bx_len) * ndc_x -> (ndc_x * inv_bx_len) * basis_x.
    const float3 bx_n = max(basis_x * inv_bx_len, float3(-1e30f, -1e30f, -1e30f));
    const float3 by_n = basis_y * inv_bx_len;

    const float3 off_w = 0.5f * mad(by_n, ndc_y, bx_n * ndc_x);
    const float3 orig  = mad(off_w, inv_bx_len, grid_origin);

    // 1. Intersect sun ray with top cloud shell sphere (radius already includes planet_r_m).
    //    Use explicit (y, x, z) FMA order matching RAGE's sphere math to avoid 1-ULP
    //    catastrophic cancellation on R_planet^2 (~4e13).
    const float3 rel0 = float3(orig.x - cam_yx.x, orig.y - cam_yx.y, planet_r_m + orig.z);
    const float ray_a   = mad(ray_dir.z, ray_dir.z, mad(ray_dir.x, ray_dir.x, ray_dir.y * ray_dir.y));
    const float ray_b   = 2.0f * mad(rel0.z, ray_dir.z, mad(rel0.x, ray_dir.x, rel0.y * ray_dir.y));
    const float rel0_sq = mad(rel0.z, rel0.z, mad(rel0.x, rel0.x, rel0.y * rel0.y));
    const float ray_c   = mad(-cloud_alt4.w, cloud_alt4.w, rel0_sq);

    const float2 roots_top = solve_sphere_roots(ray_a, ray_b, ray_c, -1.0f);
    const float  t_top     = min(roots_top.x, roots_top.y);

    float3 out_rgb = float3(0.0f, 0.0f, 0.0f);

    if (is_finite_f32(t_top) && t_top != -1.0f)
    {
        const float bx_len = max(rcp(inv_bx_len), 0.0f);
        const float3 hit_p = mad(ray_dir, t_top, orig);

        // 2. Blue-noise start jitter in texel-aligned world coordinates
        const float dim = max(rcp(inv_dim), 0.0f);
        const float inv_dim_back = max(rcp(dim), 0.0f);
        const float bn_fx = max(hit_p.x * bx_len, -1e30f) * dim;
        const float bn_fy = max(hit_p.y * bx_len, -1e30f) * dim;
        const float bn_mx = mad(dim, -trunc(bn_fx * inv_dim_back), bn_fx);
        const float bn_my = mad(dim, -trunc(bn_fy * inv_dim_back), bn_fy);
        const int   bn_u  = int(bn_mx) & 63;
        const int   bn_v  = int(bn_my) & 63;

        Texture2DArray<float4> blue_noise_2da = rage_tex2darray_f4(t0, 75u);
        const float bn_raw  = blue_noise_2da.Load(int4(bn_u, bn_v, 0, 0)).x;
        const float bn_frac = min(frac(bn_raw), asfloat(0x3F7FFFFFu));

        const float  step_base = mad(abs(ray_dir.z), -100.0f, 300.0f);
        const float3 p0 = mad(-(0.25f * step_base * ray_dir), bn_frac, hit_p);

        // 3. Cloud bottom sphere & ground plane bounds
        const float r_bot = cloud_alt4.x + planet_r_m;
        const float3 rel_b = float3(p0.x - cam_yx.x, p0.y - cam_yx.y, planet_r_m + p0.z);
        const float rel_b_sq = mad(rel_b.z, rel_b.z, mad(rel_b.x, rel_b.x, rel_b.y * rel_b.y));
        const float2 roots_bot = solve_sphere_roots(
            ray_a,
            2.0f * mad(rel_b.z, ray_dir.z, mad(rel_b.x, ray_dir.x, rel_b.y * ray_dir.y)),
            mad(-r_bot, r_bot, rel_b_sq),
            -1.0f);

        const float ground_z = rage_raw_srv(t0, 9u).Load<float>(1744u);
        if (p0.z >= ground_z)
        {
            const float t_bot = min(roots_bot.x, roots_bot.y);
            const float t_top_far = max(roots_top.x, roots_top.y);
            float t_end = (t_bot == -1.0f) ? t_top_far : t_bot;

            if (ray_dir.z < 0.0f)
            {
                float t_ground = (p0.z - ground_z) * max(rcp(max(1e-6f, -ray_dir.z)), 0.0f);
                t_end = min(t_end, t_ground);
            }

            const float march_dist = min(max_march_len, t_end);
            const float steps_f = march_dist * max(rcp(step_base), 0.0f);
            // Bounded integer loop eliminates FP32 += 1.0f stagnation and fptosi overflow UB.
            const int num_steps = (is_finite_f32(steps_f) && steps_f > 2.0f)
                ? int(min(steps_f, 16384.0f))
                : 2;

            const float  step_len = march_dist * max(rcp(float(num_steps)), 0.0f);
            const float3 step_vec = ray_dir * step_len;
            const float  neg_log2e_step = -1.44269504f * step_len;

            const float  cloud_uv_s   = cb_cloud.Load<float>(1008u);
            const float2 noise_scales = cb_cloud.Load<float2>(2400u);
            const float4 edge_params  = cb_cloud.Load<float4>(2384u);
            const float3 cloud_ext    = cb_cloud.Load<float3>(944u);

            Texture3D<float4> cloud_map_3d  = rage_tex3d_f4(t0, 26u);
            Texture3D<float4> cloud_noise3d = rage_tex3d_f4(t0, 24u);

            float first_hit_t  = -1.0f;
            float hit_count    = 0.0f;
            float sum_sigma    = 0.0f;
            float trans        = 1.0f;
            float last_march_t = 0.0f;
            float last_sigma   = 0.0f;

            for (int i = 0; i < num_steps; ++i)
            {
                const float  fi = float(i);
                const float3 sp = mad(step_vec, fi, p0);

                const float sr_x = sp.x - cam_yx.x;
                const float sr_y = sp.y - cam_yx.y;
                const float sr_z = planet_r_m + sp.z;
                const float r_m  = sqrt(mad(sr_z, sr_z, mad(sr_x, sr_x, sr_y * sr_y)));
                const float alt_norm = saturate(((r_m - planet_r_m) - cloud_alt4.x) * cloud_alt4.z);

                float3 ext = float3(0.0f, 0.0f, 0.0f);
                if (alt_norm > 0.0f && alt_norm < 1.0f)
                {
                    float cd = eval_clouds_4layers(
                        cb_cloud, cloud_map_3d, g_samp0, cloud_noise3d, g_samp1,
                        sp.y, sp.x, sp.z, alt_norm,
                        cloud_uv_s, noise_scales, edge_params, 2.0f, true);
                    ext = cloud_ext * cd;
                }

                float3 seg_T = exp2(neg_log2e_step * ext);
                float max_seg_T = max(max(seg_T.r, seg_T.g), seg_T.b);
                float sigma_avg = mad(0.33f, ext.b, mad(0.33f, ext.r, 0.33f * ext.g));

                float cur_t   = mad(fi, step_len, t_top);
                float march_t = fi * step_len;

                trans *= max_seg_T;
                if (first_hit_t < 0.0f && max_seg_T < 0.99f)
                    first_hit_t = cur_t;

                if (first_hit_t != 0.0f)
                {
                    hit_count += 1.0f;
                    sum_sigma += sigma_avg;
                }

                last_march_t = march_t;
                last_sigma   = sigma_avg;

                if (trans <= 0.01f)
                    break;
            }

            const float avg_sigma = (hit_count > 0.0f) ? (sum_sigma * max(rcp(hit_count), 0.0f)) : sum_sigma;
            out_rgb = float3(avg_sigma * first_hit_t, avg_sigma, last_march_t * last_sigma);
        }
        else
        {
            out_rgb = float3(t_top, 1.0f, 10000.0f);
        }
    }

    RWTexture2D<float4> out_tex = rage_rwtex2d_f4(t1, 0u);
    out_tex[uint2(px, py)] = float4(out_rgb, 0.0f);

#if DSM_MODE == 1
    // Reconstruct the checkerboard-skipped neighbor pixel via 4-tap LDS average
    const uint lds_idx = (gtid.x << 3) + gtid.y;
    g_cb_tile[lds_idx] = out_rgb;
    GroupMemoryBarrierWithGroupSync();

    const int nx    = (parity == 1u) ? max(0, int(gtid.x) - 1) : min(7, int(gtid.x) + 1);
    const int ny_up = max(0, int(gtid.y) - 1);
    const int ny_dn = min(7, int(gtid.y) + 1);

    const float3 n_h = g_cb_tile[(uint(nx) << 3) + gtid.y];
    const float3 n_u = g_cb_tile[(gtid.x << 3) + uint(ny_up)];
    const float3 n_d = g_cb_tile[(gtid.x << 3) + uint(ny_dn)];

    const float3 recon = 0.25f * (((n_h + out_rgb) + n_u) + n_d);
    out_tex[uint2(px ^ 1u, py)] = float4(recon, 0.0f);
#endif
}
