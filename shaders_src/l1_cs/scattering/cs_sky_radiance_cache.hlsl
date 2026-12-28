// Clean-room HLSL implementation of scattering_transmittance_system:CS_SkyRadianceCache
// Key: 669bbf774efa... (scattering_transmittance_system:CS_SkyRadianceCache_6349d88b_Wrapped)
//
// Updates the 2D octahedral sky radiance probe cache via volumetric raymarching through
// atmosphere (Rayleigh + Mie + Ozone with LUT transmittance/multi-scattering) and a
// 4-layer procedural volumetric cloud volume (including secondary sun shadow marching,
// cloud shadow map modulation, skybox background fallback, and temporal blending).
//
// Wave policy: "no_wave_define" ([numthreads(8, 8, 1)], zero LDS, zero wave ops).
// Eliminates the Wave32 offline translator's (32,1,1) 2x loop folding (+93.0% DXIL bloat),
// hoists the loop-invariant 24-bit ray jitter hash out of the raymarch loop, and collapses
// 8x duplicated cloud-layer evaluations and software 64-bit div/mod sequences into clean HLSL.

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0); // linear clamp (atmosphere LUTs)
SamplerState g_samp1 : register(s1, space0); // linear wrap XY, border Z (cloud 3D volumes)
SamplerState g_samp2 : register(s2, space0); // linear wrap XYZ (detail noise & skybox)
SamplerState g_samp3 : register(s3, space0); // linear clamp (cloud shadow 2D & solar ramp 1D)

static inline Texture1D<float4> rage_tex1d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX1D)];
}

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture3D<float4> rage_tex3d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX3D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline float ray_jitter_24bit(float3 dir)
{
    uint hx = (asuint(dir.x) & 0x00FFFFFFu) * 12616645u + 1013904223u;
    uint hy = (asuint(dir.y) & 0x00FFFFFFu) * 12616645u + 1013904223u;
    uint hz = (asuint(dir.z) & 0x00FFFFFFu) * 12616645u + 1013904223u;

    uint x24 = hx & 0x00FFFFFFu;
    uint z24 = hz & 0x00FFFFFFu;
    hy += x24 * z24;
    uint y24 = hy & 0x00FFFFFFu;
    hx += y24 * z24;
    x24 = hx & 0x00FFFFFFu;
    hz += y24 * x24;

    hy ^= (hy >> 12);
    hx ^= (hx >> 12);
    hz ^= (hz >> 12);

    hy += (hx & 0x00FFFFFFu) * (hz & 0x00FFFFFFu);
    return float(hy & 0x00FFFFFFu) * (1.0f / 16777216.0f);
}

static inline float eval_cloud_layer_density(
    ByteAddressBuffer cb_cloud,
    uint base_off,
    float cov,
    float alt_norm,
    float2 n0_snorm,
    float2 n1_snorm,
    float4 edge_params,
    bool is_shadow)
{
    float4 p0 = cb_cloud.Load<float4>(base_off + 0u);
    float4 p1 = cb_cloud.Load<float4>(base_off + 16u);
    float4 p2 = cb_cloud.Load<float4>(base_off + 32u);
    float4 p3 = cb_cloud.Load<float4>(base_off + 48u);
    float4 p4 = cb_cloud.Load<float4>(base_off + 64u);

    float h_t   = saturate(mad(alt_norm, p2.w, p2.z));
    float f0    = mad(p4.x, n0_snorm.y, p3.x * n0_snorm.x);
    float f1    = mad(p4.y, n1_snorm.y, p3.y * n1_snorm.x);
    float d_base = mad(p4.w - p3.w, cov, p3.w);

    float w0    = mad(p1.x - p0.x, h_t, p0.x);
    float w1    = mad(p1.y - p0.y, h_t, p0.y);
    float w_amp = mad(p1.w - p0.w, h_t, p0.w) * saturate(p2.x * cov);

    float raw_d = max(0.0f, w_amp * mad(f0, w0, mad(f1, w1, d_base)));
    float scaled_d = raw_d;
    float edge_diff;
    if (is_shadow)
    {
        float shadow_s = cb_cloud.Load<float>(base_off + 96u);
        edge_diff = abs(mad(-raw_d, shadow_s, cov));
        scaled_d = shadow_s * raw_d;
    }
    else
    {
        edge_diff = abs(cov - raw_d);
    }

    float edge_t = saturate(mad(edge_diff, edge_params.y, edge_params.x));
    float edge_w = mad(edge_params.w - edge_params.z, edge_t, edge_params.z);
    return max(0.0f, edge_w * scaled_d);
}

static inline float eval_clouds_4layers(
    ByteAddressBuffer cb_cloud,
    Texture3D<float4> cloud_map_3d,
    Texture3D<float4> cloud_noise_3d,
    float px_a,
    float py_b,
    float dz_off,
    float alt_norm,
    float uv_scale,
    float2 noise_scales,
    float4 edge_params,
    float noise_lod,
    bool is_shadow)
{
    float3 map_uvw = float3(mad(uv_scale, py_b, 0.5f), mad(uv_scale, px_a, 0.5f), alt_norm);
    float4 cov_raw = cloud_map_3d.SampleLevel(g_samp1, map_uvw, 0.0f);
    if (!any(cov_raw > 0.0f))
        return 0.0f;

    float3 off0 = cb_cloud.Load<float3>(1968u);
    float3 off1 = cb_cloud.Load<float3>(1984u);

    float3 uvw0 = float3(
        mad(noise_scales.x, py_b, off0.x),
        mad(noise_scales.x, px_a, off0.y),
        mad(noise_scales.x, dz_off, off0.z));
    float3 uvw1 = float3(
        mad(noise_scales.y, py_b, off1.x),
        mad(noise_scales.y, px_a, off1.y),
        mad(noise_scales.y, dz_off, off1.z));

    float2 n0 = mad(cloud_noise_3d.SampleLevel(g_samp2, uvw0, noise_lod).rg, 2.0f, -1.0f);
    float2 n1 = mad(cloud_noise_3d.SampleLevel(g_samp2, uvw1, noise_lod).rg, 2.0f, -1.0f);

    float4 cov = saturate(32.0f * alt_norm) * cov_raw;
    float max_d = 0.0f;
    if (cov.x > 0.0f)
        max_d = max(max_d, eval_cloud_layer_density(cb_cloud, 2976u, cov.x, alt_norm, n0, n1, edge_params, is_shadow));
    if (cov.y > 0.0f)
        max_d = max(max_d, eval_cloud_layer_density(cb_cloud, 3088u, cov.y, alt_norm, n0, n1, edge_params, is_shadow));
    if (cov.z > 0.0f)
        max_d = max(max_d, eval_cloud_layer_density(cb_cloud, 3200u, cov.z, alt_norm, n0, n1, edge_params, is_shadow));
    if (cov.w > 0.0f)
        max_d = max(max_d, eval_cloud_layer_density(cb_cloud, 3312u, cov.w, alt_norm, n0, n1, edge_params, is_shadow));
    return saturate(max_d);
}

static inline float2 solve_sphere_roots(float a, float b, float c, float miss_val)
{
    float disc = mad(b, b, -(4.0f * a * c));
    if (a == 0.0f || disc < 0.0f)
        return float2(miss_val, miss_val);
    float sd = sqrt(disc);
    float inv_2a = rcp(a + a);
    return float2((-b - sd) * inv_2a, (sd - b) * inv_2a);
}

[numthreads(8, 8, 1)]
void CS_SkyRadianceCache(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint px = (gid.x << 3) + gtid.x;
    const uint py = (gid.y << 3) + gtid.y;

    ByteAddressBuffer cb_cam   = rage_raw_srv(t0, 8u);
    ByteAddressBuffer cb_atmo  = rage_raw_srv(t0, 99u);
    ByteAddressBuffer cb_cloud = rage_raw_srv(t0, 101u);

    float2 cam_yx = cb_cam.Load<float2>(600u); // .x subtracted from pos_b, .y subtracted from pos_a

    uint4  grid_u  = cb_cloud.Load<uint4>(2768u); // off_x, off_y, stride, grid_dim
    uint   oct_res = cb_cloud.Load<uint>(2832u);
    float  world_ext = cb_cloud.Load<float>(2784u);
    int    origin_cx = cb_cloud.Load<int>(2788u);
    int    origin_cy = cb_cloud.Load<int>(2792u);

    float3 cloud_alt = cb_cloud.Load<float3>(992u);  // min_alt, max_alt, inv_thick
    float2 planet_m  = cb_cloud.Load<float2>(2328u); // planet_r_m, max_ray_half_dist

    // 1. Decode octahedral hemisphere direction & probe world position
    const uint gx = grid_u.x + grid_u.z * px;
    const uint gy = grid_u.y + grid_u.z * py;
    const uint cell_x = gx / oct_res;
    const uint sub_x  = gx % oct_res;
    const uint cell_y = gy / oct_res;
    const uint sub_y  = gy % oct_res;

    const int wcell_x = origin_cx + int(cell_x);
    const int wcell_y = origin_cy + int(cell_y);

    const float inv_oct  = rcp(float(oct_res));
    const float inv_grid = rcp(float(grid_u.w));

    float u_oct = mad((float(sub_x) + 0.5f) * inv_oct, 2.0f, -1.0f);
    float v_oct = mad((float(sub_y) + 0.5f) * inv_oct, 2.0f, -1.0f);
    float dx_raw = 0.5f * (u_oct - v_oct);
    float dy_raw = 0.5f * (u_oct + v_oct);
    float dz_raw = (1.0f - abs(dy_raw)) - abs(dx_raw);
    float inv_dlen = rsqrt(mad(dz_raw, dz_raw, mad(dy_raw, dy_raw, dx_raw * dx_raw)));
    float3 dir = float3(dx_raw, dy_raw, dz_raw) * inv_dlen;

    float pos_a = mad(world_ext, (float(wcell_y) + 0.5f) * inv_grid, -world_ext);
    float pos_b = mad(world_ext, (float(wcell_x) + 0.5f) * inv_grid, -world_ext);

    // 2. Ray-sphere bounds (cloud bottom/top spheres + planet surface clip)
    float rel_a = pos_a - cam_yx.y;
    float rel_b = pos_b - cam_yx.x;
    float rel_z = planet_m.x;

    float ray_a  = mad(dir.z, dir.z, mad(dir.y, dir.y, dir.x * dir.x));
    float ray_b  = 2.0f * mad(rel_z, dir.z, mad(rel_b, dir.y, rel_a * dir.x));
    float rel_sq = mad(rel_z, rel_z, mad(rel_b, rel_b, rel_a * rel_a));

    float r_bot = cloud_alt.x + planet_m.x;
    float2 roots_bot = solve_sphere_roots(ray_a, ray_b, mad(r_bot, -r_bot, rel_sq), -1.0f);
    float t_start = max(max(0.0f, roots_bot.x), roots_bot.y);

    float r_top = cloud_alt.y + planet_m.x;
    float2 roots_top = solve_sphere_roots(ray_a, ray_b, mad(r_top, -r_top, rel_sq), -1.0f);

    float max_ray_dist = planet_m.y + planet_m.y;
    float step_scale   = 200.0f * (2.0f - saturate(2.0f * (dir.z - 0.25f)));

    // Planet sphere intersection in km
    float4 planet_km = cb_atmo.Load<float4>(32u); // R_planet_km, cy_km, cx_km, cam_alt_km
    float p_rx = mad(0.001f, pos_a, -planet_km.z);
    float p_ry = mad(0.001f, pos_b, -planet_km.y);
    float p_rz = planet_km.x - planet_km.w;
    float p_b  = 2.0f * mad(p_rz, dir.z, mad(p_ry, dir.y, p_rx * dir.x));
    float p_c  = mad(-planet_km.x, planet_km.x, mad(p_rz, p_rz, mad(p_ry, p_ry, p_rx * p_rx)));
    float2 roots_p = solve_sphere_roots(ray_a, p_b, p_c, -1.0f);
    float2 roots_p_m = (roots_p.x == -1.0f && roots_p.y == -1.0f) ? float2(-1000.0f, -1000.0f) : (roots_p * 1000.0f);

    float t_end = 0.0f;
    bool hit_planet = false;
    if (roots_p_m.x > 0.0f && roots_p_m.y > 0.0f)
    {
        float clip_thresh = rage_raw_srv(t1, 2u).Load<float>(56u);
        if (clip_thresh < max_ray_dist)
        {
            t_end = min(min(max_ray_dist, roots_p_m.x), roots_p_m.y);
            hit_planet = true;
        }
    }
    if (!hit_planet)
    {
        if (roots_top.x > 0.0f || roots_top.y > 0.0f)
            t_end = min(max_ray_dist, max(roots_top.x, roots_top.y));
    }

    const float min_trans   = cb_cloud.Load<float>(1048u);
    const float max_march_d = cb_cloud.Load<float>(2056u);
    const float t_max       = min(max_march_d, t_end);

    float3 accum_L = float3(0.0f, 0.0f, 0.0f);
    float3 accum_T = float3(1.0f, 1.0f, 1.0f);

    if (min_trans < 1.0f && t_start <= t_max)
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
        const float4 edge_params  = cb_cloud.Load<float4>(2384u);
        const float3 sun_dir_c    = cb_cloud.Load<float3>(1168u); // .x->y, .y->x, .z->z
        const float3 shadow_sun_c = cb_cloud.Load<float3>(1184u);
        const float4 sun_col_ms   = cb_cloud.Load<float4>(1104u); // .rgb = sun_col, .w = ms_flag
        const float3 atmo_inscat  = cb_cloud.Load<float3>(2592u);
        const float  cloud_uv_s   = cb_cloud.Load<float>(1008u);
        const float2 noise_scales = cb_cloud.Load<float2>(2400u);
        const float3 cloud_ext    = cb_cloud.Load<float3>(944u);
        const float3 cloud_alb    = cb_cloud.Load<float3>(848u);
        const float2 shadow_rng   = cb_cloud.Load<float2>(1092u);
        const float3 phase_w_s    = cb_cloud.Load<float3>(2080u);
        const float3 phase_w_b    = cb_cloud.Load<float3>(2096u);

        ByteAddressBuffer cb_t1_4 = rage_raw_srv(t1, 4u);
        const uint   atmo_w_flag = cb_t1_4.Load<uint>(60u);
        const float4 shad_m0     = cb_t1_4.Load<float4>(528u);
        const float4 shad_m1     = cb_t1_4.Load<float4>(544u);
        const float4 shad_m2     = cb_t1_4.Load<float4>(560u);
        const float3 world_off   = rage_raw_srv(t1, 5u).Load<float3>(192u);
        const float  sun_scale   = rage_raw_srv(t0, 11u).Load<float>(156u);
        const float  max_inscat  = rage_raw_srv(t0, 9u).Load<float>(1224u);
        const float  amb_scale   = rage_raw_srv(t0, 6u).Load<float>(8u);

        Texture2D<float4> trans_lut     = rage_tex2d_f4(t0, 41u);
        Texture2D<float4> multiscat_lut = rage_tex2d_f4(t0, 56u);
        Texture3D<float4> cloud_map_3d  = rage_tex3d_f4(t0, 26u);
        Texture3D<float4> cloud_noise3d = rage_tex3d_f4(t0, 24u);
        Texture2D<float4> cloud_shad_2d = rage_tex2d_f4(t0, 64u);
        Texture1D<float4> sun_ramp_1d   = rage_tex1d_f4(t0, 89u);
        Texture3D<float4> cloud_amb_3d  = rage_tex3d_f4(t0, 81u);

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

        const float atmo_thick_km = atmo_top_km - planet_km.x;
        const float inv_atmo_thick = rcp(atmo_thick_km);
        const float inv_rayleigh_h = rcp(-rayleigh_p.x);
        const float inv_mie_h      = rcp(-mie_p.x);
        const float3 mie_ext_base  = mie_abs_g.rgb + mie_p.yzw;
        const float H_atmo_sq      = max(0.0f, mad(atmo_top_km, atmo_top_km, -(planet_km.x * planet_km.x)));
        const float H_atmo         = sqrt(H_atmo_sq);
        const float inv_H_atmo     = rsqrt(H_atmo_sq);

        // Hoist loop-invariant ray jitter hash (identical every iteration)
        const float jitter = ray_jitter_24bit(dir);

        const float march_len = t_max - t_start;
        float dt = max(1e-6f, march_len * rcp(max(8.0f, round(march_len * rcp(step_scale)))));
        float t_cur = t_start;
        int step_idx = 0;

        while (true)
        {
            dt = min(dt, max(0.01f, t_max - t_cur));
            float t_sample_raw = mad(dt, jitter, t_cur);
            float t_sample = min(t_sample_raw, t_max);

            float sp_a = mad(t_sample, dir.x, pos_a);
            float sp_b = mad(t_sample, dir.y, pos_b);
            float sp_z = mad(t_sample, dir.z, planet_m.x);
            float dz_s = t_sample * dir.z;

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
                sp_km_clamped = up_km * (planet_km.x + 0.05f);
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
            float3 atmo_S = atmo_inscat * mad(atmo_single, earth_vis, atmo_multi) * fog_scale;
            float3 total_ext = atmo_ext_m * fog_scale;
            float3 cloud_S_coeff = float3(0.0f, 0.0f, 0.0f);
            float  cloud_d = 0.0f;
            float  max_scat_c = max(max(atmo_scat_m.r, atmo_scat_m.g), atmo_scat_m.b) * fog_scale;

            // 4-layer volumetric cloud sampling
            if (alt_norm > 0.0f && alt_norm < 1.0f)
            {
                cloud_d = eval_clouds_4layers(
                    cb_cloud, cloud_map_3d, cloud_noise3d,
                    sp_a, sp_b, dz_s, alt_norm,
                    cloud_uv_s, noise_scales, edge_params, 0.0f, false);
                total_ext     = mad(cloud_ext, cloud_d, total_ext);
                cloud_S_coeff = cloud_alb * cloud_d;
                max_scat_c   += max(max(cloud_S_coeff.r, cloud_S_coeff.g), cloud_S_coeff.b);
            }

            // Cloud shadow map + 1D solar ramp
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
            float shad_tau = min(shad_sample.z, max(0.0f, mad(shad_sample.y, sz, -shad_sample.x)));
            float shad_raw = shadow_rng.x + exp2(-1.44269504f * shad_tau);
            float shad_t   = saturate(shad_raw);
            float shad_in  = mad(saturate(1.0f - shad_raw), shad_edge, shad_t);
            float shad_atmo = saturate(1.33333337f * (mad(shadow_rng.y - shad_t, shad_edge, shad_t) - 0.25f));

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
                            cb_cloud, cloud_map_3d, cloud_noise3d,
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

            // Analytical scattering integration across segment dt
            float3 step_T = exp2((-1.44269504f * dt) * total_ext);
            float3 safe_ext = max(1e-6f, total_ext);
            float3 atmo_clamped = clamp(atmo_S * shad_atmo, 0.0f, max_inscat);
            float  atmo_w = (atmo_w_flag == 0u && max_scat_c > 0.0f) ? (rcp(max_scat_c) * max_scat_c) : 1.0f;
            float3 S_tot = mad(atmo_w, atmo_clamped, cloud_L * cloud_S_coeff);

            float3 dL = (S_tot * (1.0f - step_T)) * rcp(safe_ext);
            accum_L = mad(dL, accum_T, accum_L);
            accum_T *= step_T;

            t_cur += dt;
            step_idx += 1;
            if (t_cur > t_max || step_idx > 9999)
                break;
            if (accum_T.r <= min_trans && accum_T.g <= min_trans && accum_T.b <= min_trans)
                break;
        }
    }

    // 3. Skybox background fallback when transmittance remains
    float inv_T_range = rcp(1.0f - min_trans);
    if (isinf(inv_T_range))
        inv_T_range = abs(inv_T_range);
    float3 T_rem = saturate((accum_T - min_trans) * inv_T_range);
    if (any(T_rem > 0.0f))
    {
        float az = abs(dir.z);
        float inv_len = rsqrt(mad(az, az, mad(dir.y, dir.y, dir.x * dir.x)));
        float dp_scale = inv_len * rcp(mad(az, inv_len, 1.0f));
        float2 sky_uv = mad(float2(dir.y, dir.x) * dp_scale, 0.5f, 0.5f);
        float3 sky_col = rage_tex2d_f4(t0, 39u).SampleLevel(g_samp2, sky_uv, 0.0f).rgb;
        float  sky_exp = rage_raw_srv(t0, 6u).Load<float>(8u);
        accum_L = mad(sky_exp, sky_col * T_rem, accum_L);
    }

    // 4. Write output (with optional temporal blend when stride >= 2)
    const uint out_x = (uint(wcell_x) % grid_u.w) * oct_res + sub_x;
    const uint out_y = (uint(wcell_y) % grid_u.w) * oct_res + sub_y;
    RWTexture2D<float4> out_cache = rage_rwtex2d_f4(t1, 3u);

    if (grid_u.z >= 2u)
    {
        float blend_a = cb_cloud.Load<float>(2044u);
        if (blend_a > 0.0f)
        {
            float3 prev = out_cache[uint2(out_x, out_y)].rgb;
            float  prev_exp = rage_raw_srv(t0, 6u).Load<float>(8u);
            accum_L = mad(blend_a, mad(prev_exp, prev, -accum_L), accum_L);
        }
    }

    float out_exp = rage_raw_srv(t0, 6u).Load<float>(12u);
    out_cache[uint2(out_x, out_y)] = float4(accum_L * out_exp, 1.0f);
}
