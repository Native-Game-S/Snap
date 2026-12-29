// Clean-room HLSL rewrite of scattering_transmittance_system:CS_Gather_Classified_0_255b235d_Wrapped
// Key: b5c2446f9cb3135c1f04c42ac6ce8a36
// Route A ABI: b0 (4 dwords), static samplers s0..s5 (SamplerState) & s6 (SamplerComparisonState), 0 bridge slots.
// PC Semantic Contract: scattering_9bit_tiley_consumer (rage_scat_unpack_tile_y_9bit).

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState           g_samp0 : register(s0, space0);
SamplerState           g_samp1 : register(s1, space0);
SamplerState           g_samp2 : register(s2, space0);
SamplerState           g_samp3 : register(s3, space0);
SamplerState           g_samp4 : register(s4, space0);
SamplerState           g_samp5 : register(s5, space0);
SamplerComparisonState g_samp6 : register(s6, space0);

// Exact bit-math helpers matching Oracle @code (frame mod-4 Bayer order + 8-corner 3D noise phase offsets)
// Eliminates .rodata constant tables & SGPR base-address overhead.
inline float3 noise_phase_corner(uint k)
{
    return float3(
        (((0x0B2u >> k) & 1u) != 0u) ? 0.5f : 0.0f,
        (((0x0D4u >> k) & 1u) != 0u) ? 0.5f : 0.0f,
        (((0x0E8u >> k) & 1u) != 0u) ? 0.5f : 0.0f
    );
}

inline float3 safe_mul_f3(float3 v, float s)
{
    return float3(
        (v.x == 0.0f) ? 0.0f : (v.x * s),
        (v.y == 0.0f) ? 0.0f : (v.y * s),
        (v.z == 0.0f) ? 0.0f : (v.z * s)
    );
}

inline float eval_csm_cascade_bound(float3 coord, bool use_z_fade)
{
    float m = max(abs(coord.x), abs(coord.y));
    if (use_z_fade)
    {
        float zf = max(0.0f, abs(coord.z - 0.5f) - 0.400000006f) * 5.00000048f;
        m = max(zf, m);
    }
    return m;
}

struct CsmSamplePt
{
    uint   cascade;
    float2 uv;
    float  depth;
    float  bound;
};

// Unified 4-cascade CSM selector (eliminates 4x Oracle duplication in multi-sample + single-sample paths)
inline CsmSamplePt select_csm_cascade(
    ByteAddressBuffer csm_cb,
    ByteAddressBuffer env_cb,
    float3 ls_pos,
    float half_guard,
    bool use_z_fade)
{
    float3 s0 = csm_cb.Load<float3>(144u);
    float3 b0 = csm_cb.Load<float3>(208u);
    float3 c0 = mad(s0, ls_pos, b0);
    float m0 = eval_csm_cascade_bound(c0, use_z_fade);

    uint mask = 8u;
    if (m0 < half_guard)
    {
        uint en0 = env_cb.Load(1324u);
        mask = (en0 == 0x3F800000u) ? 9u : 8u;
    }

    float3 s1 = csm_cb.Load<float3>(160u);
    float3 b1 = csm_cb.Load<float3>(224u);
    float3 c1 = mad(s1, ls_pos, b1);
    float m1 = eval_csm_cascade_bound(c1, use_z_fade);
    if (m1 < half_guard) mask |= 2u;

    float3 s2 = csm_cb.Load<float3>(176u);
    float3 b2 = csm_cb.Load<float3>(240u);
    float3 c2 = mad(s2, ls_pos, b2);
    float m2 = eval_csm_cascade_bound(c2, use_z_fade);
    if (m2 < half_guard) mask |= 4u;

    float3 s3 = csm_cb.Load<float3>(192u);
    float3 b3 = csm_cb.Load<float3>(256u);
    float3 c3 = mad(s3, ls_pos, b3);
    float m3 = eval_csm_cascade_bound(c3, use_z_fade);

    uint cas = firstbitlow(mask);
    float3 chosen = c0;
    float  chosen_m = m0;
    if (cas == 1u)      { chosen = c1; chosen_m = m1; }
    else if (cas == 2u) { chosen = c2; chosen_m = m2; }
    else if (cas == 3u) { chosen = c3; chosen_m = m3; }

    CsmSamplePt res;
    res.cascade = cas;
    res.uv = float2(chosen.x + 0.5f, (float(int(cas)) + 0.5f + chosen.y) * 0.25f);
    res.depth = chosen.z;
    res.bound = chosen_m;
    return res;
}

inline int dist_to_froxel_slice(float dist, float inv_max_d, float frox_scale, float frox_bias)
{
    float nd = saturate((dist == 0.0f) ? 0.0f : (dist * inv_max_d));
    float lg = log2(mad(nd, frox_bias, 1.0f));
    float k  = 68.0f * frox_scale;
    float sf = (k == 0.0f) ? 0.0f : (k * lg);
    return int(sf);
}

inline Texture2D<float4> scat_t2d(uint tbl, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(tbl, slot, RAGE_NULL_SRV_TEX2D)];
}
inline Texture3D<float4> scat_t3d(uint tbl, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(tbl, slot, RAGE_NULL_SRV_TEX3D)];
}
inline Texture2DArray<float4> scat_t2da(uint tbl, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(tbl, slot, RAGE_NULL_SRV_TEX2D_ARR)];
}
inline Texture1D<float4> scat_t1d(uint tbl, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(tbl, slot, RAGE_NULL_SRV_TEX1D)];
}

// ---------------------------------------------------------------------------
// Main Compute Kernel (8x4 = 32 threads = 1 native Wave32)
// ---------------------------------------------------------------------------

[numthreads(8, 4, 1)]
void CS_Gather_Classified_0(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    ByteAddressBuffer scat_cb = rage_raw_srv(t0, 101u);
    ByteAddressBuffer env_cb  = rage_raw_srv(t0, 9u);
    ByteAddressBuffer view_cb = rage_raw_srv(t1, 2u);

    Buffer<uint> tile_list = ResourceDescriptorHeap[rage_table_view_slot(t1, 1u, RAGE_NULL_SRV_TYPED_BUF)];
    uint tile_packed = WaveReadLaneFirst(tile_list[gid.x]);

    // PC Semantic Contract: 9-bit tileY unpack for 4K scattering
    uint px = ((tile_packed & 255u) << 3) + gtid.x;
    uint py = (rage_scat_unpack_tile_y_9bit(tile_packed) << 2) + gtid.y;

    // Load half-res depth/sub-pixel layout and check if this pixel holds the 3x3 block max depth
    Texture2D<float4> depth_meta_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_SRV_TEX2D)];
    float4 meta_c = depth_meta_tex.Load(int3(px, py, 0));
    uint  sub_idx   = uint(meta_c.x);
    float max_ray_t = meta_c.y;

    uint bx = px / 3u;
    uint by = py / 3u;
    uint bx3 = bx * 3u;
    uint by3 = by * 3u;
    float max_d9 = 0.0f;
    [unroll]
    for (uint dy = 0u; dy < 3u; ++dy)
    {
        [unroll]
        for (uint dx = 0u; dx < 3u; ++dx)
        {
            max_d9 = max(max_d9, depth_meta_tex.Load(int3(bx3 + dx, by3 + dy, 0)).y);
        }
    }
    const bool is_froxel_writer = (max_ray_t == max_d9);

    uint full_x = ((sub_idx == 1u) || (sub_idx == 2u)) ? ((px << 1) | 1u) : (px << 1);
    uint full_y = ((sub_idx == 2u) || (sub_idx == 3u)) ? ((py << 1) | 1u) : (py << 1);

    float2 inv_full = scat_cb.Load<float2>(432u);
    float2 uv = (float2(full_x, full_y) + 0.5f) * inv_full;

    float2 full_dims = view_cb.Load<float2>(68u);
    float3 vc16 = view_cb.Load<float3>(16u);
    float3 vc28 = view_cb.Load<float3>(28u);
    float3 vc40 = view_cb.Load<float3>(40u);

    float ndc_x = mad(uv.x,  2.0f, -1.0f);
    float ndc_y = mad(uv.y, -2.0f,  1.0f);
    float3 ray_unnorm = float3(
        mad(vc16.x, ndc_x, mad(ndc_y, vc16.y, vc16.z)),
        mad(vc28.x, ndc_x, mad(ndc_y, vc28.y, vc28.z)),
        mad(vc40.x, ndc_x, mad(ndc_y, vc40.y, vc40.z))
    );

    // Optional near-surface clip mask (t0[71] + t1[4])
    uint2 mask_dims = env_cb.Load2(900u);
    uint mx = min(uint(full_dims.x * uv.x), mask_dims.x - 1u);
    uint my_raw = uint(full_dims.y * uv.y);
    uint my = min(my_raw >> 4, mask_dims.y - 1u);
    Texture2D<uint> near_mask_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 71u, RAGE_NULL_SRV_TEX2D)];
    uint near_bits = near_mask_tex.Load(int3(mx, my, 0));

    float t_start = 0.0f;
    if ((near_bits & (1u << (my_raw & 15u))) != 0u)
    {
        Texture2D<float4> near_depth_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_SRV_TEX2D)];
        float4 gd = near_depth_tex.Gather(g_samp0, uv);
        float min_d = min(min(gd.x, gd.y), min(gd.z, gd.w));
        if (min_d > 0.0f)
        {
            float2 proj_p = view_cb.Load<float2>(8u);
            float inv_pd = rcp((proj_p.y + 1.0f) - min_d);
            t_start = max(0.0f, (proj_p.x == 0.0f) ? 0.0f : (proj_p.x * inv_pd));
        }
    }

    // Ray-sphere intersections with cloud top shell & planet ground horizon
    ByteAddressBuffer cam_cb   = rage_raw_srv(t1, 20u);
    ByteAddressBuffer frox_cb  = rage_raw_srv(t0, 8u);
    ByteAddressBuffer atmo_cb  = rage_raw_srv(t0, 99u);
    ByteAddressBuffer sky_cb   = rage_raw_srv(t0, 6u);

    float3 cam_neg_off = cam_cb.Load<float3>(192u);
    float3 cam_w = float3(
        WaveReadLaneFirst(-cam_neg_off.x),
        WaveReadLaneFirst(-cam_neg_off.y),
        WaveReadLaneFirst(-cam_neg_off.z)
    );

    float4 frox_p = frox_cb.Load<float4>(592u); // (frox_scale, frox_bias, planet_off_x, planet_off_y)
    float3 cloud_alt = scat_cb.Load<float3>(992u);  // (h_min, h_max, inv_thick)
    float3 planet_p  = scat_cb.Load<float3>(2324u); // (step_budget_init, planet_r_m, far_thresh)

    float ray_len2 = mad(ray_unnorm.z, ray_unnorm.z, mad(ray_unnorm.x, ray_unnorm.x, ray_unnorm.y * ray_unnorm.y));
    float four_a   = 4.0f * ray_len2;
    float inv_2a   = rcp(ray_len2 + ray_len2);
    bool  ray_zero = (ray_len2 == 0.0f);

    // Sphere 1: Cloud top shell (meters)
    float3 oc1 = float3(-cam_neg_off.x - frox_p.z, -cam_neg_off.y - frox_p.w, planet_p.y - cam_neg_off.z);
    float  r1  = cloud_alt.y + planet_p.y;
    float  b1_q = 2.0f * mad(oc1.z, ray_unnorm.z, mad(oc1.x, ray_unnorm.x, oc1.y * ray_unnorm.y));
    float  c1_q = (oc1.x * oc1.x + oc1.y * oc1.y + oc1.z * oc1.z) - r1 * r1;
    float  disc1 = mad(b1_q, b1_q, -(c1_q * four_a));
    bool   hit1  = (!ray_zero) && (disc1 >= 0.0f);
    float  sq1   = sqrt(disc1);
    float  t1_lo = hit1 ? ((-b1_q - sq1) * inv_2a) : -1.0f;
    float  t1_hi = hit1 ? (( sq1 - b1_q) * inv_2a) : -1.0f;

    // Sphere 2: Planet surface horizon (kilometers)
    float4 atmo_sph = atmo_cb.Load<float4>(32u); // (r_km, off_x, off_y, off_z)
    float3 oc2 = float3(
        cam_w.x * 0.00100000005f - atmo_sph.y,
        cam_w.y * 0.00100000005f - atmo_sph.z,
        (cam_w.z * 0.00100000005f - atmo_sph.w) + atmo_sph.x
    );
    float b2_q = 2.0f * mad(oc2.z, ray_unnorm.z, mad(oc2.x, ray_unnorm.x, oc2.y * ray_unnorm.y));
    float c2_q = (oc2.x * oc2.x + oc2.y * oc2.y + oc2.z * oc2.z) - atmo_sph.x * atmo_sph.x;
    float disc2 = mad(b2_q, b2_q, -(c2_q * four_a));
    bool  hit2  = (!ray_zero) && (disc2 >= 0.0f);
    float sq2   = sqrt(disc2);
    float t2_lo = hit2 ? (1000.0f * ((-b2_q - sq2) * inv_2a)) : -1000.0f;
    float t2_hi = hit2 ? (1000.0f * (( sq2 - b2_q) * inv_2a)) : -1000.0f;

    float t_end = 0.0f;
    bool  horizon_hit = false;
    if (t2_lo > 0.0f && t2_hi > 0.0f)
    {
        float view_far = view_cb.Load<float>(56u);
        if (max_ray_t > view_far)
        {
            t_end = min(min(max_ray_t, t2_lo), t2_hi);
            horizon_hit = true;
        }
    }
    if (!horizon_hit)
    {
        if (t1_lo > 0.0f || t1_hi > 0.0f)
        {
            t_end = min(max_ray_t, max(t1_lo, t1_hi));
        }
    }

    float2 range_cfg = scat_cb.Load<float2>(2056u); // (max_t_cap, inv_frox_dist_sq)
    t_end = min(range_cfg.x, t_end);

    // Blue noise temporal jitter
    ByteAddressBuffer tex_dim_cb = rage_raw_srv(t0, 100u);
    float2 dim100 = tex_dim_cb.Load<float2>(8u);
    Texture2D<float4> depth_lim_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_SRV_TEX2D)];
    float density_depth_lim = depth_lim_tex.Load(int3(uint(dim100.x * uv.x), uint(dim100.y * uv.y), 0)).x;

    Texture2DArray<float4> bn_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 75u, RAGE_NULL_SRV_TEX2D_ARR)];
    float bn_val = bn_tex.Load(int4(full_x & 63u, full_y & 63u, 0, 0)).x;
    uint frame_i = uint(WaveReadLaneFirst(int(scat_cb.Load<float>(1200u))));
    float bayer_f = float(((frame_i & 1u) << 1) | ((frame_i >> 1) & 1u));
    float jitter = frac(bn_val + 0.25f * bayer_f);

    // Optional transparent depth split (t1[8])
    uint scat_flags = scat_cb.Load(2412u);
    bool has_split = (((scat_flags >> 9) & 1u) != 0u);
    float split_t = asfloat(0x7FC00000u); // NaN when unused
    if (has_split)
    {
        Texture2D<float4> split_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 8u, RAGE_NULL_SRV_TEX2D)];
        split_t = split_tex.Load(int3(px, py, 0)).x;
        if (asuint(split_t) == 0xFFFFFFFFu)
        {
            has_split = false;
        }
    }

    float2 trans_cfg = scat_cb.Load<float2>(1048u); // (trans_thresh, near_fade_len)
    float trans_thresh = trans_cfg.x;
    float near_fade_len = trans_cfg.y;

    // Loop output state
    float3 inscatter   = float3(0.0f, 0.0f, 0.0f);
    float3 trans       = float3(1.0f, 1.0f, 1.0f);
    float3 split_scat  = float3(0.0f, 0.0f, 0.0f);
    float3 split_trans = float3(1.0f, 1.0f, 1.0f);
    bool   did_split   = false;
    bool   hit_ground  = false;
    float  max_ext     = 0.0f;
    float  w_sum       = 0.0f;
    float  wt_sum      = 0.0f;
    float  mean_t      = t_start;
    float  t_final     = t_start;
    float  t_prev_frox = 0.0f;
    float  step_count_f = 0.0f;

    if (t_start <= t_end && trans_thresh < 1.0f)
    {
        float ray_rsq = rsqrt(ray_len2);
        float3 rd = safe_mul_f3(ray_unnorm, ray_rsq);

        float2 glory_scale = scat_cb.Load<float2>(1136u);
        float3 sun_dir     = scat_cb.Load<float3>(1168u);
        float3 step_ctrl   = scat_cb.Load<float3>(2448u); // (step_max, step_dist_scale, step_dense_mul)
        float4 phase_cfg   = scat_cb.Load<float4>(2560u); // (hg_g, hg_weight, csm_max_t, shadow_lerp)
        float  mie_g       = atmo_cb.Load<float>(108u);

        float cos_t = clamp(mad(sun_dir.z, rd.z, mad(sun_dir.x, rd.x, (sun_dir.y == 0.0f) ? 0.0f : (sun_dir.y * rd.y))), -1.0f, 1.0f);
        float abs_c = abs(cos_t);
        float p_ac  = mad(abs_c, mad(abs_c, mad(abs_c, -0.0187292993f, 0.0742610022f), -0.212114394f), 1.57072878f);
        float sq_ac = sqrt(1.0f - abs_c);
        float ac_abs = sq_ac * p_ac;
        float ac_neg = mad(-sq_ac, p_ac, 3.14159274f);
        float angle_anti = (cos_t > 0.0f) ? ac_neg : ac_abs;
        float lut_u = (cos_t > 0.0f) ? 0.4375f : 0.5625f;
        float lut_v = saturate(2.86478901f * ac_abs);
        float rainbow_v = saturate(1.9098593f * (angle_anti - 0.52359879f));

        Texture2D<float4> phase_lut_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 34u, RAGE_NULL_SRV_TEX2D)];
        float3 glory_rgb = phase_lut_tex.SampleLevel(g_samp0, float2(lut_u, lut_v), 0.0f).xyz
                         * ((cos_t > 0.0f) ? glory_scale.x : glory_scale.y);

        float neg_2c = -(cos_t + cos_t);
        float hg_g2  = phase_cfg.x * phase_cfg.x;
        float hg_den = exp2(1.5f * log2(mad(phase_cfg.x, neg_2c, 1.0f + hg_g2)));
        float hg_num = 1.0f - hg_g2;
        float hg_val = phase_cfg.y * (0.0795774683f * ((hg_num == 0.0f) ? 0.0f : (hg_num * rcp(hg_den))));

        float cs_g2  = mie_g * mie_g;
        float cs_den = exp2(1.5f * log2(mad(neg_2c, mie_g, 1.0f + cs_g2)));
        float cs_num = (0.119366206f * (1.0f - cs_g2) * rcp(2.0f + cs_g2)) * mad(cos_t, cos_t, 1.0f);
        float cs_phase = (cs_num == 0.0f) ? 0.0f : (cs_num * rcp(cs_den));
        float rayleigh_phase = 0.0596831031f * mad(cos_t, cos_t, 1.0f);

        // Bind CBs used inside the raymarch loop; bind textures at point-of-use to minimize SGPR pressure
        ByteAddressBuffer csm_cb   = rage_raw_srv(t1, 19u);
        ByteAddressBuffer light_cb = rage_raw_srv(t1, 0u);
        ByteAddressBuffer sun_cb   = rage_raw_srv(t0, 11u);

        float t_cur = t_start;
        float step_dt_next = 0.100000001f;
        float step_budget  = planet_p.x;
        float inv_near_fade = rcp(near_fade_len);

        [loop]
        for (int iter = 0; iter < 10000; ++iter)
        {
            float dt = min(step_dt_next, max(0.00999999978f, t_end - t_cur));
            float t_jit = mad(dt, jitter, t_cur);
            float t_s   = min(t_jit, t_end);
            float3 pos_w = mad(t_s, ray_unnorm, cam_w);

            // Altitude relative to curved planet & atmosphere km coordinates
            float3 p_rel = float3(pos_w.x - frox_p.z, pos_w.y - frox_p.w, pos_w.z + planet_p.y);
            float  p_rad = sqrt(mad(p_rel.z, p_rel.z, mad(p_rel.x, p_rel.x, p_rel.y * p_rel.y)));
            float  alt_norm = saturate(((p_rad - planet_p.y) - cloud_alt.x) * cloud_alt.z);

            float3 pos_km = float3(pos_w.x * 0.00100000005f, pos_w.y * 0.00100000005f, mad(0.00100000005f, pos_w.z, atmo_sph.x));
            float  r_km   = sqrt(mad(pos_km.z, pos_km.z, mad(pos_km.x, pos_km.x, pos_km.y * pos_km.y)));
            if (r_km <= (atmo_sph.x + 0.0500000007f))
            {
                float r_top = atmo_cb.Load<float>(80u);
                float h_clamped = clamp(r_km - atmo_sph.x, 0.0500000007f, r_top - atmo_sph.x);
                float inv_rk = rcp(r_km);
                float r_new  = atmo_sph.x + h_clamped;
                float3 dir_km = safe_mul_f3(pos_km, inv_rk);
                pos_km = (r_new == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (dir_km * r_new);
            }

            // Sample 5 3D atmosphere/froxel lookup volumes
            float vol_w = sqrt(range_cfg.y * t_s);
            float3 s_rayl = scat_t3d(t0, 87u).SampleLevel(g_samp1, float3(uv, vol_w), 0.0f).xyz;
            float3 s_mie  = scat_t3d(t0, 40u).SampleLevel(g_samp1, float3(uv, vol_w), 0.0f).xyz;
            float3 s_ext  = scat_t3d(t0, 80u).SampleLevel(g_samp1, float3(uv, vol_w), 0.0f).xyz;
            float3 s_abs  = scat_t3d(t0, 92u).SampleLevel(g_samp1, float3(uv, vol_w), 0.0f).xyz;
            float3 s_amb  = scat_t3d(t0, 83u).SampleLevel(g_samp1, float3(uv, vol_w), 0.0f).xyz;

            // Planet shadow mask (analytic ray-planet horizon occlusion)
            float p_dot_s = mad(sun_dir.z, pos_km.z, mad(sun_dir.x, pos_km.x, sun_dir.y * pos_km.y));
            float3 perp_p = mad(-p_dot_s, sun_dir, pos_km);
            float  perp_r = sqrt(mad(perp_p.z, perp_p.z, mad(perp_p.x, perp_p.x, perp_p.y * perp_p.y)));
            float  planet_lit = max((p_dot_s > 0.0f) ? 1.0f : 0.0f, saturate((1.0f - atmo_sph.x) + perp_r));

            // Distance & altitude density modulation (L682-L852)
            float3 atmo_d180 = atmo_cb.Load<float3>(180u);
            float3 atmo_d224 = atmo_cb.Load<float3>(224u);
            float2 atmo_d192 = atmo_cb.Load<float2>(192u);

            float d_t = saturate(atmo_d224.x * t_s);
            float curve_t;
            if (d_t < atmo_d180.y)
            {
                float denom = mad(atmo_d180.z, atmo_d180.y - d_t, d_t);
                curve_t = (atmo_d180.y * d_t) * rcp(denom);
            }
            else
            {
                float denom = (1.00000095f - d_t) - (atmo_d180.z * (atmo_d180.y - d_t));
                curve_t = mad((1.0f - atmo_d180.y) * (d_t - 1.0f), rcp(denom), 1.0f);
            }
            float alt_w = saturate(mad(p_rad, atmo_d224.y, atmo_d224.z));
            float d_scale = (9.99999975e-05f * mad(atmo_d180.x - 1.0f, saturate(curve_t), 1.0f))
                          * mad(atmo_d192.y - atmo_d192.x, alt_w, atmo_d192.x);

            float3 phase_atmo = mad(
                float3(
                    s_rayl.x * rayleigh_phase + ((s_mie.x == 0.0f) ? 0.0f : (s_mie.x * cs_phase)),
                    s_rayl.y * rayleigh_phase + ((s_mie.y == 0.0f) ? 0.0f : (s_mie.y * cs_phase)),
                    s_rayl.z * rayleigh_phase + ((s_mie.z == 0.0f) ? 0.0f : (s_mie.z * cs_phase))
                ),
                planet_lit,
                s_amb
            );

            float2 g_weights = scat_cb.Load<float2>(1152u);
            float4 color_mul = scat_cb.Load<float4>(2592u);
            float3 base_scat = (phase_atmo * color_mul.xyz) * d_scale;
            float3 base_ext  = s_ext * d_scale;
            float3 ext_tot   = s_abs * d_scale;
            float  base_ext_max = max(max(base_ext.x, base_ext.y), base_ext.z);
            float  g_acc_num = g_weights.x * base_ext_max;

            // Optional 2D cloud map + 3D wind curl (L853-L991)
            float3 cloud_scat = float3(0.0f, 0.0f, 0.0f);
            float3 cloud_phase_w = float3(0.0f, 0.0f, 0.0f);
            float2 erode_p = float2(0.0f, 0.0f);
            float  cloud_ext_max = 0.0f;
            float  sky_vis = 1.0f;

            float cloud_z_ceil = env_cb.Load<float>(1756u);
            if (pos_w.z < cloud_z_ceil)
            {
                float  wind_amp = scat_cb.Load<float>(1980u);
                float2 wind_f   = scat_cb.Load<float2>(2624u);
                float  wind_w   = wind_amp * saturate(mad(t_s, wind_f.x, wind_f.y));
                float2 wind_off = float2(0.0f, 0.0f);
                if (wind_w > 0.0f)
                {
                    float3 wind_bias = scat_cb.Load<float3>(2032u);
                    float  wind_freq = scat_cb.Load<float>(2648u);
                    float2 wn = scat_t3d(t0, 24u).SampleLevel(g_samp2, mad(wind_freq, pos_w, wind_bias), 0.0f).xy;
                    wind_off = (wn - 0.5f) * wind_w;
                }
                float3 wp = float3(pos_w.x + wind_off.x, pos_w.y + wind_off.y, pos_w.z + wind_off.x);

                float2 c_scale = scat_cb.Load<float2>(528u);
                float2 c_bias  = scat_cb.Load<float2>(544u);
                float  c_fall  = scat_cb.Load<float>(2684u);
                float  c_gnd   = scat_cb.Load<float>(2864u);
                float  v_far   = view_cb.Load<float>(56u);

                float2 c_uv = float2(mad(c_scale.x, wp.x, c_bias.x), mad(wp.y, -c_scale.y, 1.0f - c_bias.y));
                float3 c_s  = scat_t2d(t0, 25u).SampleLevel(g_samp3, c_uv, 0.0f).xyz;

                if (t_cur > v_far)
                {
                    hit_ground = (c_s.y > 0.0f && wp.z < c_s.y);
                }
                sky_vis = (pos_w.z < (c_s.y - c_gnd)) ? 0.0f : 1.0f;

                float cz_num = c_s.x - wp.z;
                float cz_f   = saturate((cz_num == 0.0f) ? 0.0f : (cz_num * rcp(c_fall + 1.00000001e-07f))) * c_s.z;
                if (cz_f > 0.0f)
                {
                    float3 c_ph  = scat_cb.Load<float3>(624u);
                    float2 c_er  = scat_cb.Load<float2>(720u);
                    float3 c_sc  = scat_cb.Load<float3>(816u);
                    float3 c_ex  = scat_cb.Load<float3>(912u);

                    cloud_scat = c_sc * cz_f;
                    ext_tot    = mad(c_ex, cz_f, ext_tot);
                    cloud_ext_max = max(max(cloud_scat.x, cloud_scat.y), cloud_scat.z);
                    cloud_phase_w = c_ph * cloud_ext_max;
                    erode_p = c_er * cloud_ext_max;
                }
            }

            float ext_sum = cloud_ext_max + base_ext_max;
            float g_mix_num = mad(g_weights.y, cloud_ext_max, g_acc_num);
            float detail_scale_w = scat_cb.Load<float>(524u); // 512 + 12 (.w)
            float det_num = detail_scale_w * cloud_ext_max;

            float g_eff, shadow_wt, det_w;
            float2 erode_eff;
            float3 ph_eff;
            if (ext_sum > 0.0f)
            {
                float inv_es = rcp(ext_sum);
                g_eff     = g_mix_num * inv_es;
                shadow_wt = ext_sum * inv_es;
                det_w     = det_num * inv_es;
                erode_eff = erode_p * inv_es;
                ph_eff    = cloud_phase_w * inv_es;
            }
            else
            {
                g_eff     = g_mix_num;
                shadow_wt = 1.0f;
                det_w     = det_num;
                erode_eff = erode_p;
                ph_eff    = cloud_phase_w;
            }

            // Optional 3D detail noise erosion (L947-L1249)
            float2 det_fade_p = scat_cb.Load<float2>(496u);
            float  det_fade   = saturate(mad(det_fade_p.x, t_cur, det_fade_p.y));
            if (det_fade < 1.0f && erode_eff.x != 0.0f && erode_eff.y != 0.0f)
            {
                float2 d_freq  = scat_cb.Load<float2>(488u);
                uint   oct_idx = scat_cb.Load(504u);
                float  oct_f   = scat_cb.Load<float>(508u);
                float3 wind_v  = scat_cb.Load<float3>(512u) * det_w;

                uint o_idx = min(oct_idx, 7u);
                float3 p_a = noise_phase_corner(o_idx);
                float3 p_b = noise_phase_corner(o_idx + 1u);

                float3 base_n = float3(d_freq.x * pos_w.x, d_freq.x * pos_w.y, d_freq.y * pos_w.z) * 4.0f;
                float3 uv_na = mad(p_a, det_w, base_n - wind_v * oct_f);
                float3 uv_nb = mad(p_b, det_w, base_n - wind_v * (oct_f - 1.0f));

                Texture3D<float4> detail_tex = scat_t3d(t0, 43u);
                float n_a = detail_tex.SampleLevel(g_samp4, uv_na, 0.0f).x;
                float n_b = detail_tex.SampleLevel(g_samp4, uv_nb, 0.0f).x;
                float n_diff = mad(oct_f, n_b - n_a, n_a - erode_eff.x);
                float n_t = saturate((n_diff == 0.0f) ? 0.0f : (n_diff * rcp(erode_eff.y)));
                float n_ss = (n_t * n_t) * mad(-2.0f, n_t, 3.0f);
                float n_mod = mad(1.0f - n_ss, det_fade, n_ss);

                cloud_scat *= n_mod;
                ext_tot    *= n_mod;
            }

            // 2D Cloud shadow map + 4-cascade CSM shadow (L1249-L2346)
            float3 pos_cam_rel = pos_w + cam_neg_off;
            float4 cs_r0 = csm_cb.Load<float4>(528u);
            float4 cs_r1 = csm_cb.Load<float4>(544u);
            float4 cs_r2 = csm_cb.Load<float4>(560u);
            float3 csh_p = float3(
                mad(cs_r0.z, pos_cam_rel.z, mad(cs_r0.y, pos_cam_rel.y, cs_r0.x * pos_cam_rel.x)) + cs_r0.w,
                mad(cs_r1.z, pos_cam_rel.z, mad(cs_r1.y, pos_cam_rel.y, cs_r1.x * pos_cam_rel.x)) + cs_r1.w,
                mad(cs_r2.z, pos_cam_rel.z, mad(cs_r2.y, pos_cam_rel.y, cs_r2.x * pos_cam_rel.x)) + cs_r2.w
            );

            float2 csh_ndc = mad(csh_p.xy, 2.0f, -1.0f);
            float  csh_edge = 1.0f;
            float3 csh_sample = float3(0.0f, 0.0f, 0.0f);
            if (abs(csh_ndc.x) <= 1.0f && abs(csh_ndc.y) <= 1.0f)
            {
                csh_sample = scat_t2d(t0, 64u).SampleLevel(g_samp0, csh_p.xy, 1.0f).xyz;
                csh_edge = saturate(10.0f * (max(abs(csh_ndc.x), abs(csh_ndc.y)) - 0.899999976f));
            }
            float csh_od = min(csh_sample.z, max(0.0f, mad(csh_sample.y, csh_p.z, -csh_sample.x)));
            float2 csh_clamp = scat_cb.Load<float2>(1092u);
            float  csh_vis = saturate(exp2(-1.44269502f * csh_od) + csh_clamp.x);
            float  cloud_vis = mad(csh_clamp.y - csh_vis, csh_edge, csh_vis);

            float2 sh_fade_p = scat_cb.Load<float2>(2968u);
            float  sh_fade   = saturate(mad(t_cur, sh_fade_p.x, sh_fade_p.y)) * shadow_wt;
            uint   csm_en    = csm_cb.Load(60u);

            float3 csm_vis = float3(sh_fade, sh_fade, sh_fade);
            if (csm_en != 0u)
            {
                csm_vis = float3(shadow_wt, shadow_wt, shadow_wt);
                if (t_jit < phase_cfg.z)
                {
                    float3 l_dir = light_cb.Load<float3>(272u);
                    float  csm_n_max = scat_cb.Load<float>(2852u);
                    float  ld_dot = mad(rd.z, -l_dir.z, mad(rd.x, -l_dir.x, (-l_dir.y == 0.0f) ? 0.0f : (rd.y * -l_dir.y)));
                    float  ang_p  = mad(mad(ld_dot * ld_dot, -0.698131025f, -0.872663975f), ld_dot, 1.57079637f);
                    float  ang_t  = saturate(mad(0.318309873f, -ang_p, 1.0f));
                    float  dist_t = saturate(0.0714285746f * (t_cur - 16.0f));
                    float  n_base = mad(ang_t, csm_n_max - 2.0f, 2.0f);
                    float  n_samp = max(1.0f, round(mad(mad(-ang_t, csm_n_max - 2.0f, -1.0f), dist_t, n_base)));

                    float3 ls_r0 = csm_cb.Load<float3>(0u);
                    float3 ls_r1 = csm_cb.Load<float3>(16u);
                    float3 ls_r2 = csm_cb.Load<float3>(32u);
                    float  guard_f = csm_cb.Load<float>(376u);
                    float  half_guard = WaveReadLaneFirst(0.5f - (guard_f + guard_f));
                    bool   use_z_fade = (csm_cb.Load(452u) != 0u);

                    float3 ls_mid = float3(
                        mad(ls_r2.x, pos_cam_rel.z, mad(ls_r1.x, pos_cam_rel.y, ls_r0.x * pos_cam_rel.x)),
                        mad(ls_r2.y, pos_cam_rel.z, mad(ls_r1.y, pos_cam_rel.y, ls_r0.y * pos_cam_rel.x)),
                        mad(ls_r2.z, pos_cam_rel.z, mad(ls_r1.z, pos_cam_rel.y, ls_r0.z * pos_cam_rel.x))
                    );
                    CsmSamplePt mid_pt = select_csm_cascade(csm_cb, env_cb, ls_mid, half_guard, use_z_fade);

                    if (n_samp > 1.0f)
                    {
                        float3 p_st = mad(t_cur,      ray_unnorm, cam_w) + cam_neg_off;
                        float3 p_en = mad(t_cur + dt, ray_unnorm, cam_w) + cam_neg_off;
                        float3 ls_st = float3(
                            mad(ls_r2.x, p_st.z, mad(ls_r1.x, p_st.y, ls_r0.x * p_st.x)),
                            mad(ls_r2.y, p_st.z, mad(ls_r1.y, p_st.y, ls_r0.y * p_st.x)),
                            mad(ls_r2.z, p_st.z, mad(ls_r1.z, p_st.y, ls_r0.z * p_st.x))
                        );
                        float3 ls_en = float3(
                            mad(ls_r2.x, p_en.z, mad(ls_r1.x, p_en.y, ls_r0.x * p_en.x)),
                            mad(ls_r2.y, p_en.z, mad(ls_r1.y, p_en.y, ls_r0.y * p_en.x)),
                            mad(ls_r2.z, p_en.z, mad(ls_r1.z, p_en.y, ls_r0.z * p_en.x))
                        );
                        float3 ls_dl = ls_en - ls_st;
                        float  inv_n = rcp(n_samp);
                        float3 ls_p0 = mad(jitter * inv_n, ls_dl, ls_st);
                        float3 ls_p1 = mad((jitter + n_samp - 1.0f) * inv_n, ls_dl, ls_st);

                        CsmSamplePt pt0 = select_csm_cascade(csm_cb, env_cb, ls_p0, half_guard, use_z_fade);
                        CsmSamplePt pt1 = select_csm_cascade(csm_cb, env_cb, ls_p1, half_guard, use_z_fade);

                        if (pt0.depth >= 0.0f && pt0.depth <= 1.0f && abs(pt0.bound) <= 0.5f)
                        {
                            float3 tint = float3(1.0f, 1.0f, 1.0f);
                            if (scat_t2d(t0, 50u).SampleLevel(g_samp5, mid_pt.uv, 0.0f).x < mid_pt.depth)
                            {
                                tint = scat_t2d(t0, 42u).SampleLevel(g_samp0, mid_pt.uv, 0.0f).xyz;
                            }

                            Texture2D<float4> csm_tex = scat_t2d(t0, 20u);
                            float n_m1 = n_samp - 1.0f;
                            float sh_sum = csm_tex.SampleCmpLevelZero(g_samp6, pt0.uv, pt0.depth);
                            if (pt0.cascade == pt1.cascade)
                            {
                                float inv_nm1 = rcp(n_m1);
                                float2 uv_dl = pt1.uv - pt0.uv;
                                float  z_dl  = pt1.depth - pt0.depth;
                                [loop]
                                for (float k = 1.0f; k < n_m1; k += 1.0f)
                                {
                                    float f = k * inv_nm1;
                                    sh_sum += csm_tex.SampleCmpLevelZero(g_samp6, mad(f, uv_dl, pt0.uv), mad(f, z_dl, pt0.depth));
                                }
                                sh_sum += csm_tex.SampleCmpLevelZero(g_samp6, pt1.uv, pt1.depth);
                            }
                            else
                            {
                                float inv_nm1 = rcp(n_m1);
                                float3 ls_span = ls_dl * (n_m1 * inv_n);
                                [loop]
                                for (float k = 1.0f; k < n_m1; k += 1.0f)
                                {
                                    float3 ls_k = mad(k * inv_nm1, ls_span, ls_p0);
                                    CsmSamplePt ptk = select_csm_cascade(csm_cb, env_cb, ls_k, half_guard, use_z_fade);
                                    sh_sum += csm_tex.SampleCmpLevelZero(g_samp6, ptk.uv, ptk.depth);
                                }
                                sh_sum += csm_tex.SampleCmpLevelZero(g_samp6, pt1.uv, pt1.depth);
                            }
                            csm_vis = tint * (sh_sum * inv_n);
                        }
                    }
                    else
                    {
                        if (mid_pt.depth >= 0.0f && mid_pt.depth <= 1.0f && abs(mid_pt.bound) <= 0.5f)
                        {
                            float2 mm = scat_t2d(t0, 67u).SampleLevel(g_samp5, mid_pt.uv, 0.0f).xy;
                            if (mid_pt.depth <= mm.y)
                            {
                                float3 tint = float3(1.0f, 1.0f, 1.0f);
                                if (scat_t2d(t0, 50u).SampleLevel(g_samp5, mid_pt.uv, 0.0f).x < mid_pt.depth)
                                {
                                    tint = scat_t2d(t0, 42u).SampleLevel(g_samp0, mid_pt.uv, 0.0f).xyz;
                                }
                                if (mid_pt.depth >= mm.x)
                                {
                                    tint *= scat_t2d(t0, 20u).SampleCmpLevelZero(g_samp6, mid_pt.uv, mid_pt.depth);
                                }
                                csm_vis = tint;
                            }
                            else
                            {
                                csm_vis = float3(0.0f, 0.0f, 0.0f);
                            }
                        }
                    }
                }
            }

            // Ambient sky SH + optional 3D GI volume + sun LUT + ground bounce (L2346-L2726)
            float3 sun_vis = mad(phase_cfg.w, csm_vis - sh_fade, sh_fade);
            float2 gi_z_p  = frox_cb.Load<float2>(1024u);
            float  gi_z    = (gi_z_p.x == 0.0f) ? 0.0f : (gi_z_p.x * log2(mad(gi_z_p.y, t_jit, 1.0f)));
            float  sky_exp = sky_cb.Load<float>(8u);
            float3 sh_xform = frox_cb.Load<float3>(1996u);
            float2 sh_uv   = mad(sh_xform.z, pos_cam_rel.xy, sh_xform.xy);

            float3 sh_hi = scat_t2da(t0, 31u).SampleLevel(g_samp0, float3(sh_uv, 0.0f), 0.0f).xyz;
            float3 sh_lo = scat_t2da(t0, 36u).SampleLevel(g_samp0, float3(sh_uv, 0.0f), 0.0f).xyz;
            float  sh_alt_s = scat_cb.Load<float>(2156u);
            float  sh_alt_t = saturate(sh_alt_s * pos_w.z);

            float3 sky_amb_base = lerp(sh_lo, sh_hi, sh_alt_t) * (0.886227548f * sky_exp);
            float3 sky_amb = sky_amb_base * shadow_wt;
            float  sky_amb_len = sqrt(mad(sky_amb.z, sky_amb.z, mad(sky_amb.x, sky_amb.x, sky_amb.y * sky_amb.y)));

            if (gi_z < 1.0f)
            {
                float  gi_exp = sky_cb.Load<float>(0u);
                uint   gi_d   = frox_cb.Load(1012u);
                float  gi_w   = max(0.0f, gi_z - rcp(float(gi_d)));
                float  gi_edg = saturate(19.9999962f * (gi_z - 0.949999988f));
                float3 gi_s   = max(0.0f, scat_t3d(t0, 79u).SampleLevel(g_samp0, float3(uv, gi_w), 0.0f).xyz * 0.886227548f);
                sky_amb = lerp(gi_s * gi_exp, sky_amb_base, gi_edg) * shadow_wt;
            }

            float sun_lut_u = exp2(0.25f * log2(0.000125000006f * pos_w.z));
            float3 sun_trans = scat_t1d(t0, 89u).SampleLevel(g_samp0, sun_lut_u, 0.0f).xyz;
            float3 sun_col   = sun_cb.Load<float3>(144u);
            float  sun_int   = sun_cb.Load<float>(240u);

            // Cloud Mie/HG + rainbow + glory phase evaluation (L2402-L2665)
            float  c_max = max(max(cloud_scat.x, cloud_scat.y), cloud_scat.z);
            float3 sun_c_mul = scat_cb.Load<float3>(1104u);
            float2 c_ph_p    = scat_cb.Load<float2>(2376u);
            float  c_amb_mul = scat_cb.Load<float>(2584u);

            float g_damped = g_eff * saturate(-2.0f * mad(c_ph_p.x, c_max, -1.0f));
            float gd2 = g_damped * g_damped;
            float gd_den = exp2(1.5f * log2(mad(neg_2c, g_damped, 1.0f + gd2)));
            float gd_num = 1.0f - gd2;
            float cloud_hg = 0.0795774683f * ((gd_num == 0.0f) ? 0.0f : (gd_num * rcp(gd_den)));

            float3 lut_ph = float3(0.0f, 0.0f, 0.0f);
            if (ph_eff.x > 0.0f)
            {
                lut_ph = phase_lut_tex.SampleLevel(g_samp0, float2(0.3125f * ph_eff.y, rainbow_v), 0.0f).xyz * ph_eff.x;
            }
            if (ph_eff.z > 0.0f)
            {
                lut_ph = mad(glory_rgb * ph_eff.z, saturate(1.25f * alt_norm), lut_ph);
            }

            float csh_2 = saturate(2.0f * (cloud_vis - 0.5f));
            float3 cloud_ph = mad(csh_2, lut_ph, cloud_hg);
            float3 direct_sun = ((sun_c_mul * cloud_vis) * sun_trans) * sun_int;
            float3 bounce_sun = sun_col * ((mad(0.5f, 1.0f - cloud_vis, cloud_vis) * hg_val) * sky_amb_len);
            float3 cloud_direct = mad(direct_sun, cloud_ph, bounce_sun);

            // Ground ambient bounce (L2592-L2726)
            float3 gnd_col  = scat_cb.Load<float3>(2176u);
            float3 gnd_alt  = scat_cb.Load<float3>(2196u);
            float  gnd_div  = scat_cb.Load<float>(2216u);
            float4 gnd_uv_p = scat_cb.Load<float4>(2224u);
            float4 gnd_f_p  = scat_cb.Load<float4>(2240u);
            float4 gnd_rad  = scat_cb.Load<float4>(2256u);
            float3 gnd_add  = scat_cb.Load<float3>(2884u);

            float  cam_dist = sqrt(mad(pos_cam_rel.z, pos_cam_rel.z, mad(pos_cam_rel.x, pos_cam_rel.x, pos_cam_rel.y * pos_cam_rel.y)));
            float  gnd_t    = saturate(mad(cam_dist, gnd_f_p.x, gnd_f_p.y));
            float  gnd_mip  = max(0.0f, c_ph_p.y + (1.0f + log2((pos_w.z == 0.0f) ? 0.0f : (pos_w.z * rcp(gnd_div)))));
            float3 gnd_s    = scat_t2d(t0, 66u).SampleLevel(g_samp3, mad(gnd_uv_p.zw, pos_w.xy, gnd_uv_p.xy), gnd_mip).xyz;
            float  gnd_az   = saturate(1.0f - mad(gnd_alt.y, pos_w.z, gnd_alt.x));
            float  gnd_at   = exp2((gnd_alt.z == 0.0f) ? 0.0f : (gnd_alt.z * log2(gnd_az)));
            float  gnd_w    = mad(gnd_f_p.w - gnd_f_p.z, gnd_t, gnd_f_p.z);
            float3 gnd_lit  = mad(gnd_col, gnd_s, gnd_add);
            gnd_lit = safe_mul_f3(safe_mul_f3(gnd_lit, gnd_at), gnd_w);

            float gnd_mask = 1.0f;
            if (gnd_rad.z != -1.0f)
            {
                float2 gr_d = pos_w.xy - gnd_rad.xy;
                float  gr_n = mad(gnd_rad.z, sqrt(mad(gr_d.x, gr_d.x, gr_d.y * gr_d.y)), -gnd_rad.w);
                float  gr_t = saturate((gr_n == 0.0f) ? 0.0f : (gr_n * rcp(1.0f - gnd_rad.w)));
                gnd_mask = mad(gr_t * gr_t, mad(-2.0f, gr_t, 3.0f), 9.99999975e-05f);
            }
            gnd_lit *= gnd_mask;

            // Combine total in-scattering S (L2726-L2816)
            float  amb_vis  = (csm_en == 0u) ? shadow_wt : 1.0f;
            float3 amb_term = sky_amb * (c_amb_mul * sky_vis);
            float3 gnd_amb  = mad(gnd_lit * sky_vis, amb_vis, amb_term * color_mul.w);
            float3 c_tot    = mad(mad(cloud_direct, sun_vis, gnd_lit * amb_vis), sky_vis, amb_term);
            float  atmo_sh_w = saturate(1.33333337f * (cloud_vis - 0.25f));
            float  rad_cap   = env_cb.Load<float>(1224u);
            float3 atmo_sun  = clamp((base_scat * sun_vis) * atmo_sh_w, 0.0f, rad_cap);

            float3 step_S = mad(atmo_sun * sky_vis, amb_vis, mad(c_tot, cloud_scat, gnd_amb * base_ext));
            float3 tot_ext_vec = cloud_scat + base_ext;
            float  step_max_ext = max(max(tot_ext_vec.x, tot_ext_vec.y), tot_ext_vec.z);
            float3 safe_ext = max(9.99999997e-07f, ext_tot);

            float t_next = t_cur + dt;

            // Optional mid-step snapshot at split_t (L2826-L2871)
            if (t_cur < split_t && split_t < t_next)
            {
                float dt_s = split_t - t_cur;
                float3 tr_s = exp2((-1.44269502f * dt_s) * ext_tot);
                float3 sc_s = safe_mul_f3(step_S, 1.0f) * (1.0f - tr_s) * rcp(safe_ext);
                split_scat  = mad(sc_s, trans, inscatter);
                split_trans = float3(
                    (trans.x == 0.0f) ? 0.0f : (tr_s.x * trans.x),
                    (trans.y == 0.0f) ? 0.0f : (tr_s.y * trans.y),
                    (trans.z == 0.0f) ? 0.0f : (tr_s.z * trans.z)
                );
                did_split = true;
            }

            // Full step transmittance & in-scattering integration (L2871-L2941)
            float3 tr_step = exp2((-1.44269502f * dt) * ext_tot);
            float3 inv_ext = float3(rcp(safe_ext.x), rcp(safe_ext.y), rcp(safe_ext.z));
            float3 sc_step = float3(
                (step_S.x == 0.0f) ? 0.0f : ((1.0f - tr_step.x) * step_S.x) * inv_ext.x,
                (step_S.y == 0.0f) ? 0.0f : ((1.0f - tr_step.y) * step_S.y) * inv_ext.y,
                (step_S.z == 0.0f) ? 0.0f : ((1.0f - tr_step.z) * step_S.z) * inv_ext.z
            );
            inscatter = mad(sc_step, trans, inscatter);
            trans = float3(
                (trans.x == 0.0f) ? 0.0f : (tr_step.x * trans.x),
                (trans.y == 0.0f) ? 0.0f : (tr_step.y * trans.y),
                (trans.z == 0.0f) ? 0.0f : (tr_step.z * trans.z)
            );

            step_count_f = WaveReadLaneFirst(step_count_f + 1.0f);

            float step_w = max(9.99999996e-13f, max(max(sc_step.x, sc_step.y), sc_step.z));
            wt_sum = mad(step_w, t_cur, wt_sum);
            w_sum += step_w;
            float tr_pow4 = (trans.x * trans.x) * (trans.x * trans.x);
            mean_t = mad(tr_pow4, t_cur - mean_t, mean_t);

            // Adaptive step size via 3D occupancy & empty-space SDF (L2942-L3045)
            float near_t = saturate((t_next == 0.0f) ? 0.0f : (t_next * inv_near_fade));
            float dt_prop = dt;
            if (near_t < 1.0f)
            {
                float4 sdf_p   = scat_cb.Load<float4>(2464u);
                uint3  sdf_dim = scat_cb.Load3(2480u);
                float  sdf_z0  = scat_cb.Load<float>(2492u);
                float  sdf_z1  = scat_cb.Load<float>(2504u);
                float  sdf_z2  = scat_cb.Load<float>(2512u);

                float sdf_w = (sdf_p.w == 0.0f) ? 0.0f : (sdf_p.w * log2(mad(sdf_p.z, t_next, 1.0f)));
                int sx = int(min(float(sdf_dim.x) - 1.0f, floor(float(sdf_dim.x) * uv.x)));
                int sy = int(min(float(sdf_dim.y) - 1.0f, floor(float(sdf_dim.y) * uv.y)));
                int sz = int(min(float(sdf_dim.z) - 1.0f, floor((float(sdf_dim.z) == 0.0f) ? 0.0f : (float(sdf_dim.z) * sdf_w))));

                float occ_s = scat_t3d(t0, 35u).SampleLevel(g_samp0, float3(uv, sdf_w), 0.0f).x;
                float sdf_d = scat_t3d(t0, 53u).Load(int4(sx, sy, sz, 0)).x;

                float exp_r = exp2(sdf_p.x * t_next) - 1.0f;
                float ramp  = saturate((sdf_p.y == 0.0f) ? 0.0f : (sdf_p.y * exp_r));
                float dt_base = mad(ramp, mad(mad(near_t, step_ctrl.y - 1.0f, 1.0f), step_ctrl.x, -0.100000001f), 0.100000001f);

                float occ_eff = saturate(mad(-saturate(1.0f - step_budget), near_t, occ_s));
                step_budget = max(0.0f, step_budget - occ_eff);
                float dt_occ = dt_base * mad(step_ctrl.z - 1.0f, occ_eff, 1.0f);

                float slice_d = max(0.0f, mad(-sdf_z2, exp2(sdf_z0 * (sdf_z1 * float(sz))) - 1.0f, t_next));
                float tr_max  = max(max(trans.x, trans.y), trans.z);
                float dt_sdf  = (sdf_d - slice_d) * mad(0.100000001f, 1.0f - tr_max, 1.0f);
                dt_prop = min(dt_occ, dt_sdf);
            }
            step_dt_next = max(0.100000001f, dt_prop);

            // Write 3D froxel slices crossed during this step (L3046-L3087)
            if (is_froxel_writer)
            {
                float inv_fmax = rcp(frox_cb.Load<float>(576u));
                int s0 = dist_to_froxel_slice(t_prev_frox, inv_fmax, frox_p.x, frox_p.y);
                int s1 = dist_to_froxel_slice(t_next,      inv_fmax, frox_p.x, frox_p.y);
                if (s0 < s1)
                {
                    RWTexture3D<float4> out_frox_sc = ResourceDescriptorHeap[rage_table_view_slot(t1, 12u, RAGE_NULL_UAV_TEX3D)];
                    RWTexture3D<float4> out_frox_tr = ResourceDescriptorHeap[rage_table_view_slot(t1, 11u, RAGE_NULL_UAV_TEX3D)];
                    [loop]
                    for (int sl = s0; sl < s1; ++sl)
                    {
                        out_frox_sc[uint3(bx, by, uint(sl))] = float4(inscatter, 0.0f);
                        out_frox_tr[uint3(bx, by, uint(sl))] = float4(trans, 1.0f);
                    }
                }
            }

            if (t_next <= density_depth_lim)
            {
                max_ext = max(max_ext, step_max_ext);
            }

            t_prev_frox = t_next;
            t_cur   = t_next;
            t_final = t_next;

            bool opaque_done = (trans.x <= trans_thresh && trans.y <= trans_thresh && trans.z <= trans_thresh);
            if (opaque_done || (t_next > t_end) || hit_ground)
            {
                break;
            }
        }
    }

    // Tail froxel fill through slice 67 (L3132-L3180)
    if (is_froxel_writer)
    {
        float inv_fmax = rcp(frox_cb.Load<float>(576u));
        int s_from = dist_to_froxel_slice(t_prev_frox, inv_fmax, frox_p.x, frox_p.y);
        if (s_from < 68)
        {
            int s_end = dist_to_froxel_slice(t_end, inv_fmax, frox_p.x, frox_p.y);
            RWTexture3D<float4> out_frox_sc = ResourceDescriptorHeap[rage_table_view_slot(t1, 12u, RAGE_NULL_UAV_TEX3D)];
            RWTexture3D<float4> out_frox_tr = ResourceDescriptorHeap[rage_table_view_slot(t1, 11u, RAGE_NULL_UAV_TEX3D)];
            [loop]
            for (int sl = s_from; sl < 68; ++sl)
            {
                out_frox_sc[uint3(bx, by, uint(sl))] = float4(inscatter, 0.0f);
                out_frox_tr[uint3(bx, by, uint(sl))] = float4(trans, (sl > s_end) ? 0.0f : 1.0f);
            }
        }
    }

    // Normalize transmittance against threshold & blend ground hit if ray struck horizon terrain (L3181-L3290)
    float inv_1mt = WaveReadLaneFirst(rcp(1.0f - trans_thresh));
    if ((asuint(inv_1mt) & 0x7FFFFFFFu) == 0x7F800000u)
    {
        inv_1mt = asfloat(asuint(inv_1mt) & 0x7FFFFFFFu);
    }
    float3 trans_n       = saturate((trans       - trans_thresh) * inv_1mt);
    float3 split_trans_n = saturate((split_trans - trans_thresh) * inv_1mt);

    float3 out_trans = trans_n;
    float  out_mean_t = mean_t;

    float view_far_post = view_cb.Load<float>(56u);
    if (hit_ground && t_final > view_far_post)
    {
        float2 g_xy = mad(t_final, ray_unnorm.xy, cam_w.xy);
        float2 g_bias  = env_cb.Load<float2>(1772u);
        float2 g_scale = env_cb.Load<float2>(1760u);
        Texture2D<float4> terr_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 19u, RAGE_NULL_SRV_TEX2D)];
        float3 terr_c = terr_tex.SampleLevel(g_samp0, mad(g_scale, g_xy, g_bias), 0.0f).xyz;

        float2 fade_p = scat_cb.Load<float2>(2576u);
        float  fade_v = max(0.0500000007f, saturate(mad(t_final, fade_p.x, fade_p.y)));
        float  g_exp  = sky_cb.Load<float>(8u);
        float3 terr_lit = terr_c * g_exp;
        inscatter = mad(terr_lit * trans_n, fade_v, inscatter);
        float terr_m = max(max(terr_lit.x, terr_lit.y), terr_lit.z);
        wt_sum = mad(terr_m, t_final, wt_sum);
        w_sum += terr_m;
        out_trans = float3(0.0f, 0.0f, 0.0f);
        out_mean_t = t_final;
    }

    // Select front-layer split output vs full-ray output (L3291-L3335)
    bool use_split_out = (!has_split) || did_split;
    float3 front_trans = use_split_out ? split_trans_n : out_trans;
    float3 front_scat  = use_split_out ? split_scat    : inscatter;

    float reproj_t = (out_mean_t > t_start) ? min(out_mean_t, max_ray_t) : max_ray_t;
    if (max_ray_t < (planet_p.z + planet_p.z))
    {
        float2 fade_p = scat_cb.Load<float2>(2576u);
        float  fade_v = max(0.0500000007f, saturate(mad(max_ray_t, fade_p.x, fade_p.y)));
        out_trans *= fade_v;
    }

    // Reproject weighted mean depth into previous frame screen UV (L3335-L3472)
    float w_mean_t = (w_sum > 0.0f) ? ((wt_sum == 0.0f) ? 0.0f : (wt_sum * rcp(w_sum))) : wt_sum;
    float final_t  = (w_sum != 0.0f) ? w_mean_t : reproj_t;

    float3 rep_p = mad(final_t, ray_unnorm, cam_w) + cam_neg_off;
    float4 prev_r0 = cam_cb.Load<float4>(416u);
    float4 prev_r1 = cam_cb.Load<float4>(432u);
    float4 prev_r2 = cam_cb.Load<float4>(448u);
    float4 prev_r3 = cam_cb.Load<float4>(464u);

    float clip_x = mad(prev_r2.x, rep_p.z, mad(prev_r1.x, rep_p.y, prev_r0.x * rep_p.x)) + prev_r3.x;
    float clip_y = mad(prev_r2.y, rep_p.z, mad(prev_r1.y, rep_p.y, prev_r0.y * rep_p.x)) + prev_r3.y;
    float clip_w = mad(prev_r2.w, rep_p.z, mad(prev_r1.w, rep_p.y, prev_r0.w * rep_p.x)) + prev_r3.w;
    float inv_cw = rcp(clip_w);
    float ndc_px = (clip_x == 0.0f) ? 0.0f : (clip_x * inv_cw);
    float ndc_py = (clip_y == 0.0f) ? 0.0f : (clip_y * inv_cw);

    float2 mv = float2(mad(0.5f, ndc_px, 0.5f - uv.x), mad(-0.5f, ndc_py, 0.5f - uv.y));
    float avg_w = w_sum * rcp(max(1.0f, step_count_f));

    // Scale exposure & write 8 output UAV textures (L3472-L3505)
    float out_exp = sky_cb.Load<float>(4u);
    float3 sc_out    = inscatter  * out_exp;
    float3 fsc_out   = front_scat * out_exp;

    float2 split_fp = scat_cb.Load<float2>(2576u);
    float  split_fv = max(0.0500000007f, saturate(mad(split_t, split_fp.x, split_fp.y)));
    float3 ftr_out  = front_trans * split_fv;

    RWTexture2D<float4> uav16 = ResourceDescriptorHeap[rage_table_view_slot(t1, 16u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav14 = ResourceDescriptorHeap[rage_table_view_slot(t1, 14u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav10 = ResourceDescriptorHeap[rage_table_view_slot(t1, 10u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav9  = ResourceDescriptorHeap[rage_table_view_slot(t1,  9u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav15 = ResourceDescriptorHeap[rage_table_view_slot(t1, 15u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav18 = ResourceDescriptorHeap[rage_table_view_slot(t1, 18u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav13 = ResourceDescriptorHeap[rage_table_view_slot(t1, 13u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav17 = ResourceDescriptorHeap[rage_table_view_slot(t1, 17u, RAGE_NULL_UAV_TEX2D)];

    uint2 out_xy = uint2(px, py);
    uav16[out_xy] = float4(sc_out,    0.0f);
    uav14[out_xy] = float4(fsc_out,   0.0f);
    uav10[out_xy] = float4(out_trans, 0.0f);
    uav9[out_xy]  = float4(ftr_out,   0.0f);
    uav15[out_xy] = float4(mv.x, mv.y, w_mean_t, avg_w);

    float4 prev18 = uav18[out_xy];
    uav18[out_xy] = float4(max(9.99999997e-07f, max_ext), prev18.yzw);

    float4 prev13 = uav13[out_xy];
    float tr_m = max(max(out_trans.x, out_trans.y), out_trans.z);
    float sc_lum = mad(0.0720999986f, sc_out.z, mad(0.212500006f, sc_out.x, 0.715399981f * sc_out.y));
    uav13[out_xy] = float4(mad(prev13.x, tr_m, sc_lum), prev13.yzw);

    uav17[out_xy] = float4(0.0f, 0.0f, 0.0f, 0.0f);
}
