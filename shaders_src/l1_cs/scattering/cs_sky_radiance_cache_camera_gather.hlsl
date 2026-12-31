// Clean-room HLSL implementation of scattering_transmittance_system:CS_SkyRadianceCache_Camera_Gather
// Key: 13b910963264f58ace836be3422ad61c (CS_SkyRadianceCache_Camera_Gather_8421f5b6_Wrapped)
//
// Raymarches per-slice camera sky frustum radiance + transmittance through atmosphere
// (Rayleigh + Mie + Ozone + ambient sky LUT blend) and 4-layer volumetric clouds with
// secondary sun-shadow marching and optional R9G9B9E5 packed radiance output.
//
// Root-cause fixes vs offline-translated Wave32 DXIL:
//  1. Eliminates FP32 raymarch stagnation when t_cur >= 262,144m (dt clamped to 0.01f < 0.5*ULP)
//     or grazing/clipped t_start == t_max (dt = 1e-6f) via strict IEEE-754 progress guard.
//  2. Eliminates Wave32 (32,1,1) 2x loop folding bloat and 33-inst software rcp refinement.
//  3. Replaces -O3 fast-math-UB isinf() with branchless finite/nonzero denominator check.

#include "cloud_density_common.hlsli"

SamplerState g_samp0 : register(s0, space0); // linear clamp (atmosphere LUTs)
SamplerState g_samp1 : register(s1, space0); // linear wrap XY, border Z (cloud 3D volumes)
SamplerState g_samp2 : register(s2, space0); // linear wrap XYZ (detail noise)
SamplerState g_samp3 : register(s3, space0); // linear clamp (cloud shadow 2D, ambient sky, solar ramp 1D)

static inline float camera_jitter_24bit(uint gx, uint gy, uint slice, uint seed)
{
    uint h0 = (gx & 0x00FFFFFFu) * 12616645u + 1013904223u;
    uint h1 = (gy & 0x00FFFFFFu) * 12616645u + 1013904223u;
    uint h2 = (slice & 0x00FFFFFFu) * 12616645u + 1013904223u;
    uint h3 = (seed & 0x00FFFFFFu) * 12616645u + 1013904223u;

    h0 += (h1 & 0x00FFFFFFu) * (h3 & 0x00FFFFFFu);
    h1 += (h0 & 0x00FFFFFFu) * (h2 & 0x00FFFFFFu);
    h2 += (h0 & 0x00FFFFFFu) * (h1 & 0x00FFFFFFu);
    h3 += (h1 & 0x00FFFFFFu) * (h2 & 0x00FFFFFFu);

    h0 ^= (h0 >> 12);
    h1 ^= (h1 >> 12);
    h3 ^= (h3 >> 12);

    h0 += (h1 & 0x00FFFFFFu) * (h3 & 0x00FFFFFFu);
    return float(h0 & 0x00FFFFFFu) * (1.0f / 16777216.0f);
}

[numthreads(8, 8, 1)]
void CS_SkyRadianceCache_Camera_Gather(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint px    = (gid.x << 3) + gtid.x;
    const uint py    = (gid.y << 3) + gtid.y;
    const uint slice = gid.z;

    ByteAddressBuffer cb_cam = rage_raw_srv(t0, 8u);
    RageCBV cb_atmo          = rage_cbv(t0, 99u);
    RageCBV cb_cloud         = rage_cbv(t0, 101u);

    float2 cam_yx    = cb_cam.Load<float2>(600u);
    float3 cloud_alt = cb_cloud.Load<float3>(992u);  // min_alt, max_alt, inv_thick
    float2 planet_m  = cb_cloud.Load<float2>(2328u); // planet_r_m, max_ray_half_dist

    uint4  frust_u  = cb_cloud.Load<uint4>(2800u);   // res, stride, off_x, off_y
    float3 cam_pos  = cb_cloud.Load<float3>(2816u);  // .x = pos_b, .y = pos_a, .z = pos_z
    uint   jit_seed = cb_cloud.Load<uint>(2828u);

    float3 basis_x = cb_cloud.Load<float3>((slice + 3u) << 4);
    float3 basis_y = cb_cloud.Load<float3>((slice + 9u) << 4);
    float3 basis_z = cb_cloud.Load<float3>((slice + 15u) << 4);

    // 1. Reconstruct normalized view ray direction for frustum slice
    const uint gx = frust_u.z + frust_u.y * px;
    const uint gy = frust_u.w + frust_u.y * py;
    const float inv_res = rcp(float(frust_u.x));
    const float ndc_x   = mad((float(gx) + 0.5f) * inv_res, 2.0f, -1.0f);
    const float ndc_y   = mad((float(gy) + 0.5f) * inv_res, -2.0f, 1.0f);

    float dx_raw = mad(basis_y.x, ndc_x, mad(basis_y.y, ndc_y, basis_y.z));
    float dy_raw = mad(basis_x.x, ndc_x, mad(basis_x.y, ndc_y, basis_x.z));
    float dz_raw = mad(basis_z.x, ndc_x, mad(basis_z.y, ndc_y, basis_z.z));
    float inv_dlen = rsqrt(mad(dz_raw, dz_raw, mad(dy_raw, dy_raw, dx_raw * dx_raw)));
    float3 dir = float3(dx_raw, dy_raw, dz_raw) * inv_dlen;

    const float pos_a = cam_pos.y;
    const float pos_b = cam_pos.x;
    const float pos_z = cam_pos.z;

    // 2. Ray-sphere bounds (cloud bottom/top spheres + planet surface clip)
    float rel_a = pos_a - cam_yx.y;
    float rel_b = pos_b - cam_yx.x;
    float rel_z = planet_m.x + pos_z;

    float ray_a  = mad(dir.z, dir.z, mad(dir.y, dir.y, dir.x * dir.x));
    float ray_b  = 2.0f * mad(rel_z, dir.z, mad(rel_b, dir.y, rel_a * dir.x));
    float rel_sq = mad(rel_z, rel_z, mad(rel_b, rel_b, rel_a * rel_a));

    float cam_alt_norm = saturate(((sqrt(rel_sq) - planet_m.x) - cloud_alt.x) * cloud_alt.z);

    float r_bot = cloud_alt.x + planet_m.x;
    float2 roots_bot = solve_sphere_roots(ray_a, ray_b, mad(r_bot, -r_bot, rel_sq), -1.0f);
    float t_bot_min = min(roots_bot.x, roots_bot.y);
    float t_bot_max = max(roots_bot.x, roots_bot.y);

    float min_start_d = cb_cloud.Load<float>(2160u);
    float t_start = max(min_start_d, (cam_alt_norm > 0.0f) ? 0.0f : t_bot_max);

    float max_ray_dist = planet_m.y + planet_m.y;
    float t_clip_base = (cam_alt_norm > 0.0f && t_bot_min > 0.0f) ? t_bot_min : max_ray_dist;

    float step_scale = (frust_u.y != 1u)
        ? (150.0f * (2.0f - saturate(2.0f * (dir.z - 0.25f))))
        : 50.0f;

    float r_top = cloud_alt.y + planet_m.x;
    float2 roots_top = solve_sphere_roots(ray_a, ray_b, mad(r_top, -r_top, rel_sq), -1.0f);

    // Planet sphere intersection in km
    float4 planet_km = cb_atmo.Load<float4>(32u); // R_planet_km, cy_km, cx_km, cam_alt_km
    float p_rx = mad(0.001f, pos_a, -planet_km.z);
    float p_ry = mad(0.001f, pos_b, -planet_km.y);
    float p_rz = planet_km.x + mad(0.001f, pos_z, -planet_km.w);
    float p_b  = 2.0f * mad(p_rz, dir.z, mad(p_ry, dir.y, p_rx * dir.x));
    float p_c  = mad(-planet_km.x, planet_km.x, mad(p_rz, p_rz, mad(p_ry, p_ry, p_rx * p_rx)));
    float2 roots_p = solve_sphere_roots(ray_a, p_b, p_c, -1.0f);
    float2 roots_p_m = (roots_p.x == -1.0f && roots_p.y == -1.0f)
        ? float2(-1000.0f, -1000.0f)
        : (roots_p * 1000.0f);

    float t_end = 0.0f;
    bool hit_planet = false;
    if (roots_p_m.x > 0.0f && roots_p_m.y > 0.0f)
    {
        float clip_thresh = rage_raw_srv(t1, 2u).Load<float>(56u);
        if (clip_thresh < t_clip_base)
        {
            t_end = min(min(t_clip_base, roots_p_m.x), roots_p_m.y);
            hit_planet = true;
        }
    }
    if (!hit_planet)
    {
        if (roots_top.x > 0.0f || roots_top.y > 0.0f)
            t_end = min(t_clip_base, max(roots_top.x, roots_top.y));
    }

    const float2 min_t_ramp = cb_cloud.Load<float2>(1048u); // .x = min_trans, .y = dt_ramp_dist
    const float  min_trans  = min_t_ramp.x;
    const float  max_march_d = cb_cloud.Load<float>(2056u);
    const float  t_max       = min(max_march_d, t_end);

    float3 accum_L = float3(0.0f, 0.0f, 0.0f);
    float3 accum_T = float3(1.0f, 1.0f, 1.0f);

    if (min_trans < 1.0f && is_finite_f32(t_start) && is_finite_f32(t_max) && t_start <= t_max)
    {
        // Precompute loop-invariant atmosphere & cloud phase parameters
        const float atmo_top_km = cb_atmo.Load<float>(80u);
        const float4 mie_abs_g  = cb_atmo.Load<float4>(96u);
        const float4 rayleigh_p = cb_atmo.Load<float4>(48u);  // h_km, scat.rgb
        const float4 mie_p      = cb_atmo.Load<float4>(64u);  // h_km, scat.rgb
        const float4 ozone_lo   = cb_atmo.Load<float4>(112u); // peak_h, lo_b, lo_a, hi_b
        const float4 ozone_hi   = cb_atmo.Load<float4>(128u); // hi_a, ext.rgb
        const float4 ms_weights = cb_atmo.Load<float4>(4u);   // .x = ms_scale, .z = ms2_scale
        const float  ms_u_bias  = cb_atmo.Load<float>(16u);
        const float3 fog_curve  = cb_atmo.Load<float3>(180u); // scale_max, knee, slope
        const float2 hfog_ab    = cb_atmo.Load<float2>(192u);
        const float3 fog_dist   = cb_atmo.Load<float3>(224u); // dist_scale, r_scale, r_bias

        const float  phase_param  = cb_cloud.Load<float>(2028u);
        const float  h_blend_s    = cb_cloud.Load<float>(2156u);
        const float4 edge_params  = cb_cloud.Load<float4>(2384u);
        const float3 sun_dir_c    = cb_cloud.Load<float3>(1168u);
        const float3 shadow_sun_c = cb_cloud.Load<float3>(1184u);
        const float4 sun_col_ms   = cb_cloud.Load<float4>(1104u);
        const float2 shadow_rng   = cb_cloud.Load<float2>(1092u);
        const float  amb_mul_1    = cb_cloud.Load<float>(2584u);
        const float4 atmo_in_amb2 = cb_cloud.Load<float4>(2592u); // .rgb = atmo_inscat, .w = amb_mul_2
        const float  cloud_uv_s   = cb_cloud.Load<float>(1008u);
        const float2 noise_scales = cb_cloud.Load<float2>(2400u);
        const float3 cloud_ext    = cb_cloud.Load<float3>(944u);
        const float3 cloud_alb    = cb_cloud.Load<float3>(848u);
        const float3 phase_w_s    = cb_cloud.Load<float3>(2080u);
        const float3 phase_w_b    = cb_cloud.Load<float3>(2096u);

        RageCBV cb_t1_6 = rage_cbv(t1, 6u);
        const uint   atmo_w_flag = cb_t1_6.Load<uint>(60u);
        const float4 shad_m0     = cb_t1_6.Load<float4>(528u);
        const float4 shad_m1     = cb_t1_6.Load<float4>(544u);
        const float4 shad_m2     = cb_t1_6.Load<float4>(560u);
        const float3 world_off   = rage_cbv(t1, 7u).Load<float3>(192u);

        const float3 map_uv_bs   = cb_cam.Load<float3>(1996u);
        const float  sun_scale   = rage_raw_srv(t0, 11u).Load<float>(156u);
        const float  max_inscat  = rage_raw_srv(t0, 9u).Load<float>(1224u);
        const float  amb_scale   = rage_raw_srv(t0, 6u).Load<float>(8u);

        Texture2D<float4>      trans_lut     = rage_tex2d_f4(t0, 41u);
        Texture2D<float4>      multiscat_lut = rage_tex2d_f4(t0, 56u);
        Texture3D<float4>      cloud_map_3d  = rage_tex3d_f4(t0, 26u);
        Texture3D<float4>      cloud_noise3d = rage_tex3d_f4(t0, 24u);
        Texture2D<float4>      cloud_shad_2d = rage_tex2d_f4(t0, 64u);
        Texture2DArray<float4> amb_sky_lo    = rage_tex2darray_f4(t0, 36u);
        Texture2DArray<float4> amb_sky_hi    = rage_tex2darray_f4(t0, 31u);
        Texture1D<float4>      sun_ramp_1d   = rage_tex1d_f4(t0, 89u);
        Texture3D<float4>      cloud_amb_3d  = rage_tex3d_f4(t0, 81u);

        const float inv_dir_len = rsqrt(ray_a);
        const float3 dir_n = dir * inv_dir_len;
        const float cos_theta = clamp(
            mad(sun_dir_c.z, dir_n.z, mad(sun_dir_c.x, dir_n.y, sun_dir_c.y * dir_n.x)),
            -1.0f, 1.0f);

        // Dual-lobe cloud phase function (loop-invariant)
        const float g1 = exp2(mad(rcp(phase_param + 3.91029000f), -3.18372488f, -0.61882097f));
        const float g2 = exp2(-0.14290860f * rcp(phase_param - 1.67154002f));
        const float alpha_p = exp2(mad(rcp(phase_param + 5.52825022f), -11.96409702f, 5.22961092f));
        const float blend_p = exp2(mad(rcp(phase_param - 0.64158303f), -0.86429691f, -0.96067333f));

        const float cos2    = cos_theta * cos_theta;
        const float two_cos = cos_theta + cos_theta;
        const float hg1_den = exp2(1.5f * log2(mad(-two_cos, g1, mad(g1, g1, 1.0f))));
        const float hg2_den = exp2(1.5f * log2(mad(-two_cos, g2, mad(g2, g2, 1.0f))));
        const float p_hg1 = ((1.0f / (4.0f * 3.14159265f)) * mad(-g1, g1, 1.0f)) * rcp(hg1_den);
        const float p_hg2 = ((1.0f / (4.0f * 3.14159265f)) * mad(-g2, g2, 1.0f)) * rcp(hg2_den);
        const float p_cs_num = mad(cos2, alpha_p, 1.0f);
        const float p_cs_den = mad((1.0f / 3.0f) * alpha_p, mad(g1 * g1, 2.0f, 1.0f), 1.0f);
        const float cloud_phase = mad(p_hg1 * p_cs_num * rcp(p_cs_den) - p_hg2, blend_p, p_hg2);

        // Atmosphere Rayleigh & Mie phase functions (loop-invariant)
        const float cos2_p1 = cos2 + 1.0f;
        const float rayleigh_phase = (3.0f / (16.0f * 3.14159265f)) * cos2_p1;
        const float mg = mie_abs_g.w;
        const float mie_den = exp2(1.5f * log2(mad(-two_cos, mg, mad(mg, mg, 1.0f))));
        const float mie_phase = ((3.0f / (8.0f * 3.14159265f)) * mad(-mg, mg, 1.0f) * rcp(mad(mg, mg, 2.0f)) * cos2_p1) * rcp(mie_den);

        const float atmo_thick_km  = atmo_top_km - planet_km.x;
        const float inv_atmo_thick = rcp(atmo_thick_km);
        const float inv_rayleigh_h = rcp(-rayleigh_p.x);
        const float inv_mie_h      = rcp(-mie_p.x);
        const float3 mie_ext_base  = mie_abs_g.rgb + mie_p.yzw;
        const float H_atmo_sq      = max(0.0f, mad(atmo_top_km, atmo_top_km, -(planet_km.x * planet_km.x)));
        const float H_atmo         = sqrt(H_atmo_sq);
        const float inv_H_atmo     = rsqrt(H_atmo_sq);
        const float inv_dt_ramp    = rcp(min_t_ramp.y);

        const float jitter = camera_jitter_24bit(gx, gy, slice, jit_seed);

        const float march_len = t_max - t_start;
        float dt = max(1e-6f, march_len * rcp(max(8.0f, round(march_len / step_scale))));
        float t_cur = t_start;
        int step_idx = 0;

        while (true)
        {
            const float step_dt = min(dt, max(0.01f, t_max - t_cur));
            float t_sample_raw = mad(step_dt, jitter, t_cur);
            float t_sample = min(t_sample_raw, t_max);

            float sp_a = mad(t_sample, dir.x, pos_a);
            float sp_b = mad(t_sample, dir.y, pos_b);
            float dz_s = mad(t_sample, dir.z, pos_z);
            float sp_z = planet_m.x + dz_s;

            float sr_a = sp_a - cam_yx.y;
            float sr_b = sp_b - cam_yx.x;
            float r_m  = sqrt(mad(sp_z, sp_z, mad(sr_b, sr_b, sr_a * sr_a)));
            float alt_norm = saturate(((r_m - planet_m.x) - cloud_alt.x) * cloud_alt.z);

            // Sample position in planet-centered km (clamped >= R_planet + 0.05 km)
            float3 sp_km = float3(0.001f * sp_a, 0.001f * sp_b, mad(0.001f, dz_s, planet_km.x));
            float sp_km_sq = dot(sp_km, sp_km);
            float r_km = sqrt(sp_km_sq);
            float r_km_inv = rsqrt(sp_km_sq);
            float3 up_km = sp_km * r_km_inv;

            float h_km = clamp(r_km - planet_km.x, 0.05f, atmo_thick_km);
            float3 sp_km_clamped = sp_km;
            float r_clamped = r_km;
            if (r_km <= planet_km.x + 0.05f)
            {
                sp_km_clamped = up_km * (planet_km.x + h_km);
                r_clamped = length(sp_km_clamped);
            }

            // Atmosphere LUT coordinates
            float h_clamped = max(0.0f, r_clamped - planet_km.x);
            float lut_v = (saturate(h_clamped * inv_atmo_thick) + 0.015625f) * (32.0f / 33.0f);
            float3 sp_c_dir = normalize(sp_km_clamped);
            float sun_cos_up = mad(sun_dir_c.z, up_km.z, mad(sun_dir_c.x, up_km.y, sun_dir_c.y * up_km.x));
            float ms_u = (saturate(mad(sun_cos_up, 0.5f, 0.5f)) + 0.015625f) * (32.0f / 33.0f);

            float sun_cos_c = mad(sun_dir_c.z, sp_c_dir.z, mad(sun_dir_c.x, sp_c_dir.y, sun_dir_c.y * sp_c_dir.x));
            float r_c_sq = dot(sp_km_clamped, sp_km_clamped);
            float r_c = sqrt(r_c_sq);
            float d_top_sq = mad(r_c_sq, mad(sun_cos_c, sun_cos_c, -1.0f), atmo_top_km * atmo_top_km);
            float d_top = max(0.0f, mad(-sun_cos_c, r_c, sqrt(d_top_sq)));
            float d_min = atmo_top_km - r_c;
            float rho   = sqrt(max(0.0f, r_c_sq - planet_km.x * planet_km.x));
            float trans_u = (d_top - d_min) * rcp((H_atmo - d_min) + rho);
            float trans_v = rho * inv_H_atmo;

            float3 sun_trans = trans_lut.SampleLevel(g_samp0, float2(trans_u, trans_v), 0.0f).rgb;
            float3 ms_irr    = multiscat_lut.SampleLevel(g_samp0, float2(ms_u, lut_v), 0.0f).rgb;
            if (sun_col_ms.w > 0.0f)
            {
                float3 ms2 = multiscat_lut.SampleLevel(g_samp0, float2(saturate(ms_u + ms_u_bias), lut_v), 0.0f).rgb;
                ms_irr = mad(ms_weights.z, ms2, ms_irr);
            }

            // Rayleigh, Mie & Ozone densities at h_km
            float h_log2e = h_km * 1.44269504f;
            float d_ray = exp2(h_log2e * inv_rayleigh_h);
            float d_mie = exp2(h_log2e * inv_mie_h);
            float d_oz  = saturate((h_km < ozone_lo.x)
                ? mad(ozone_lo.z, h_km, ozone_lo.y)
                : mad(ozone_hi.x, h_km, ozone_lo.w));

            float3 ray_scat = rayleigh_p.yzw * d_ray;
            float3 mie_scat = mie_p.yzw * d_mie;
            float3 atmo_ext_km = mad(ozone_hi.yzw, d_oz, mad(mie_ext_base, d_mie, ray_scat));
            float3 atmo_ext_m  = 0.001f * atmo_ext_km;
            float3 atmo_scat_m = 0.001f * (ray_scat + mie_scat);

            // Distance & height fog scale
            float dist_t = saturate(fog_dist.x * t_sample);
            float dist_gain;
            if (dist_t < fog_curve.y)
                dist_gain = (fog_curve.y * dist_t) * rcp(mad(fog_curve.z, fog_curve.y - dist_t, dist_t));
            else
                dist_gain = mad((dist_t - 1.0f) * (1.0f - fog_curve.y), rcp((1.000001f - dist_t) - fog_curve.z * (fog_curve.y - dist_t)), 1.0f);
            float fog_scale = mad(fog_curve.x - 1.0f, saturate(dist_gain), 1.0f)
                            * mad(hfog_ab.y - hfog_ab.x, saturate(mad(r_m, fog_dist.y, fog_dist.z)), hfog_ab.x);

            // Earth shadow horizon factor
            float p_dot_sun = mad(sun_dir_c.z, sp_km_clamped.z, mad(sun_dir_c.x, sp_km_clamped.y, sun_dir_c.y * sp_km_clamped.x));
            float3 perp_sun = sp_km_clamped - p_dot_sun * float3(sun_dir_c.y, sun_dir_c.x, sun_dir_c.z);
            float earth_vis = max((p_dot_sun > 0.0f) ? 1.0f : 0.0f, saturate(length(perp_sun) + (1.0f - planet_km.x)));

            float3 atmo_single = 0.001f * mad(mie_scat, mie_phase, ray_scat * rayleigh_phase) * sun_trans;
            float3 atmo_multi  = ms_weights.x * (atmo_scat_m * ms_irr);
            float3 atmo_S = atmo_in_amb2.rgb * mad(atmo_single, earth_vis, atmo_multi) * fog_scale;
            float3 total_ext = atmo_ext_m * fog_scale;
            float3 atmo_scat_f = atmo_scat_m * fog_scale;
            float3 cloud_S_coeff = float3(0.0f, 0.0f, 0.0f);
            float  cloud_d = 0.0f;
            float  max_scat_c = max(max(atmo_scat_f.r, atmo_scat_f.g), atmo_scat_f.b);

            // 4-layer volumetric cloud sampling
            if (alt_norm > 0.0f && alt_norm < 1.0f)
            {
                cloud_d = eval_clouds_4layers(
                    cb_cloud, cloud_map_3d, g_samp1, cloud_noise3d, g_samp2,
                    sp_a, sp_b, dz_s, alt_norm,
                    cloud_uv_s, noise_scales, edge_params, 0.0f, false);
                total_ext     = mad(cloud_ext, cloud_d, total_ext);
                cloud_S_coeff = cloud_alb * cloud_d;
                max_scat_c   += max(max(cloud_S_coeff.r, cloud_S_coeff.g), cloud_S_coeff.b);
            }

            // Cloud shadow map + ambient sky LUTs + 1D solar ramp
            float3 wp = float3(world_off.x + sp_b, world_off.y + sp_a, world_off.z + dz_s);
            float su = dot(shad_m0.xyz, wp) + shad_m0.w;
            float sv = dot(shad_m1.xyz, wp) + shad_m1.w;
            float sz = dot(shad_m2.xyz, wp) + shad_m2.w;

            float2 s_ndc = mad(float2(su, sv), 2.0f, -1.0f);
            float3 shad_sample = float3(0.0f, 0.0f, 0.0f);
            float  shad_edge = 1.0f;
            if (abs(s_ndc.x) <= 1.0f && abs(s_ndc.y) <= 1.0f)
            {
                shad_sample = cloud_shad_2d.SampleLevel(g_samp3, float2(su, sv), 1.0f).rgb;
                shad_edge = saturate(10.0f * (max(abs(s_ndc.x), abs(s_ndc.y)) - 0.9f));
            }
            float shad_tau  = min(shad_sample.z, max(0.0f, mad(shad_sample.y, sz, -shad_sample.x)));
            float shad_raw  = shadow_rng.x + exp2(-1.44269504f * shad_tau);
            float shad_t    = saturate(shad_raw);
            float shad_in   = mad(saturate(1.0f - shad_raw), shad_edge, shad_t);
            float shad_atmo = saturate(1.33333337f * (mad(shadow_rng.y - shad_t, shad_edge, shad_t) - 0.25f));

            float2 amb_uv = mad(map_uv_bs.z, wp.xy, map_uv_bs.xy);
            float  h_blend = saturate(h_blend_s * dz_s);
            float3 sky_lo = amb_sky_lo.SampleLevel(g_samp3, float3(amb_uv, 0.0f), 0.0f).rgb;
            float3 sky_hi = amb_sky_hi.SampleLevel(g_samp3, float3(amb_uv, 0.0f), 0.0f).rgb;
            float3 sky_amb_rgb = mad(
                (amb_scale * 0.886226952f) * (sky_hi - sky_lo),
                h_blend,
                (amb_scale * 0.886226952f) * sky_lo);

            float ramp_u = exp2(0.25f * log2(0.000125f * dz_s));
            float3 sun_light = sun_scale * (sun_col_ms.rgb * sun_ramp_1d.SampleLevel(g_samp3, ramp_u, 0.0f).rgb);

            // Cloud ambient + secondary shadow raymarch
            float3 cloud_L = float3(0.0f, 0.0f, 0.0f);
            if (cloud_d > 0.0f)
            {
                float3 amb_uvw = float3(mad(cloud_uv_s, sp_b, 0.5f), mad(cloud_uv_s, sp_a, 0.5f), alt_norm);
                float3 cloud_amb = amb_scale * cloud_amb_3d.SampleLevel(g_samp1, amb_uvw, 0.0f).rgb;

                float max_T = max(max(accum_T.r, accum_T.g), accum_T.b);
                int sh_steps = int(max(4.0f, 4.0f * saturate(mad(0.0002f, -t_sample_raw, 1.0f)) * sqrt(max_T)));
                float3 sh_T = float3(1.0f, 1.0f, 1.0f);
                float sh_prev_s = 0.0f;
                for (int si = 0; si < sh_steps; ++si)
                {
                    float u_sh = (float(si) + 0.5f) * rcp(float(sh_steps));
                    float sh_s = 500.0f * (u_sh * u_sh);
                    float qa = mad(shadow_sun_c.y, sh_s, sp_a);
                    float qb = mad(shadow_sun_c.x, sh_s, sp_b);
                    float qz = mad(shadow_sun_c.z, sh_s, dz_s);

                    float qr_a = qa - cam_yx.y;
                    float qr_b = qb - cam_yx.x;
                    float qr_z = planet_m.x + qz;
                    float q_alt = saturate(((sqrt(mad(qr_z, qr_z, mad(qr_b, qr_b, qr_a * qr_a))) - planet_m.x) - cloud_alt.x) * cloud_alt.z);

                    float3 sh_ext = float3(0.0f, 0.0f, 0.0f);
                    if (q_alt > 0.0f && q_alt < 1.0f)
                    {
                        float sh_cd = eval_clouds_4layers(
                            cb_cloud, cloud_map_3d, g_samp1, cloud_noise3d, g_samp2,
                            qa, qb, qz, q_alt,
                            cloud_uv_s, noise_scales, edge_params, 2.0f, true);
                        sh_ext = cloud_ext * sh_cd;
                    }
                    sh_T *= exp2((-1.44269504f * (sh_s - sh_prev_s)) * sh_ext);
                    sh_prev_s = sh_s;
                    if (sh_T.r == 0.0f || sh_T.g == 0.0f || sh_T.b == 0.0f)
                        break;
                }

                float3 sh_T_n = saturate((sh_T - 0.01f) * 1.01010096f);
                float  c_max  = max(max(cloud_S_coeff.r, cloud_S_coeff.g), cloud_S_coeff.b);
                float  sh_vis = saturate(1.11111116f * (shad_in - 0.1f));
                float3 pw     = saturate(mad(c_max, phase_w_s, phase_w_b));
                float  ph_mix = mad(1.0f / 3.14159265f, pw.g, pw.r * cloud_phase);
                float  amb_k  = mad(abs(sun_col_ms.w), sh_vis - 1.0f, 1.0f);
                float3 amb_w  = mad(0.75f, mad(-amb_k, sh_T_n, 1.0f), amb_k * sh_T_n);
                cloud_L = mad(pw.b * cloud_amb, amb_w, (sun_light * sh_T_n) * (ph_mix * sh_vis));
            }

            // Analytical scattering integration across segment step_dt
            float  scat_norm = (max_scat_c > 0.0f) ? (rcp(max_scat_c) * max_scat_c) : 1.0f;
            float  atmo_w    = (atmo_w_flag == 0u) ? scat_norm : 1.0f;
            float3 extra_amb = atmo_in_amb2.w * ((amb_mul_1 * (scat_norm * atmo_scat_f)) * sky_amb_rgb);
            float3 atmo_clamped = clamp(atmo_S * shad_atmo, 0.0f, max_inscat);
            float3 S_tot = mad(atmo_w, atmo_clamped, mad(cloud_L, cloud_S_coeff, extra_amb));

            float3 step_T   = exp2((-1.44269504f * step_dt) * total_ext);
            float3 safe_ext = max(1e-6f, total_ext);
            float3 dL       = (S_tot * (1.0f - step_T)) * rcp(safe_ext);
            accum_L = mad(dL, accum_T, accum_L);
            accum_T *= step_T;

            const float t_next = t_cur + step_dt;
            step_idx += 1;
            float ramp_t = saturate(t_next * inv_dt_ramp);
            dt = max(0.1f, (ramp_t < 1.0f) ? (mad(3.0f, ramp_t, 1.0f) * step_scale) : step_dt);

            if (!is_finite_f32(t_next) || asuint(t_next) == asuint(t_cur) || t_next > t_max || step_idx > 9999)
                break;
            t_cur = t_next;
            if (accum_T.r <= min_trans && accum_T.g <= min_trans && accum_T.b <= min_trans)
                break;
        }
    }

    // 3. Remaining transmittance + planet-hit mask + optional R9G9B9E5 output
    float T_denom = 1.0f - min_trans;
    float3 T_rem = (T_denom != 0.0f)
        ? saturate((accum_T - min_trans) * rcp(T_denom))
        : float3(0.0f, 0.0f, 0.0f);

    float p2_rz = (planet_km.x - planet_km.w) + (0.001f * pos_z);
    float p2_b  = 2.0f * mad(p2_rz, dir.z, mad(p_ry, dir.y, p_rx * dir.x));
    float p2_c  = mad(p2_rz, p2_rz, mad(p_ry, p_ry, p_rx * p_rx)) - (planet_km.x * planet_km.x);
    float2 roots_p2 = solve_sphere_roots(ray_a, p2_b, p2_c, -1.0f);

    float t_hit_p2 = -1.0f;
    if (roots_p2.x >= 0.0f || roots_p2.y >= 0.0f)
    {
        if (roots_p2.x < 0.0f)
            t_hit_p2 = max(0.0f, roots_p2.y);
        else if (roots_p2.y < 0.0f)
            t_hit_p2 = max(0.0f, roots_p2.x);
        else
            t_hit_p2 = max(0.0f, min(roots_p2.x, roots_p2.y));
    }
    const float hit_flag = (t_hit_p2 > 0.0f) ? 1.0f : 0.0f;

    const float out_exp = rage_raw_srv(t0, 6u).Load<float>(12u);
    const uint  pack_flags = cb_cloud.Load<uint>(2412u);
    const float3 out_L = accum_L * out_exp;

    const uint3 out_coord = uint3(px, py, slice);
    if ((pack_flags & 32u) != 0u)
    {
        float packed_f = asfloat(pack_r9g9b9e5(out_L));
        rage_rwtex2darray_f4(t1, 3u)[out_coord] = float4(packed_f, 0.0f, packed_f, packed_f);
    }
    else
    {
        rage_rwtex2darray_f4(t1, 4u)[out_coord] = float4(out_L, 0.0f);
    }
    rage_rwtex2darray_f4(t1, 5u)[out_coord] = float4(T_rem, hit_flag);
}
