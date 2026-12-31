// Clean-room HLSL rewrite of scattering_transmittance_system:CS_Gather_Classified_{0,2,3,18,19}_255b235d_Wrapped
// Keys:
//   - b5c2446f9cb3135c1f04c42ac6ce8a36 (Class  0: SCAT_TILE_CLASS=0,  SCAT_HAS_VOL_CLOUDS=0)
//   - d9c4384c7b90a0169e02c303d0a6bd90 (Class  2: SCAT_TILE_CLASS=2,  SCAT_HAS_VOL_CLOUDS=1)
//   - a2f46f589a59a357c0d61159bbb973e0 (Class  3: SCAT_TILE_CLASS=3,  SCAT_HAS_VOL_CLOUDS=1, SCAT_HAS_LOCAL_FOG=1)
//   - a7f1dfbcb6da569deab3643417f22c27 (Class 18: SCAT_TILE_CLASS=18, SCAT_HAS_VOL_CLOUDS=1)
//   - 601bf49777b5f7e48b0a31d8eb096bdf (Class 19: SCAT_TILE_CLASS=19, SCAT_HAS_VOL_CLOUDS=1, SCAT_HAS_LOCAL_FOG=1)
// Route A ABI: b0 (4 dwords), static samplers s0..s6 (Class 0) or s0..s7 (Class 2/3/18/19), 0 bridge slots.
// PC Semantic Contract: scattering_9bit_tiley_consumer (rage_scat_unpack_tile_y_9bit).

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

#ifndef SCAT_TILE_CLASS
#define SCAT_TILE_CLASS 0u
#endif

#ifndef SCAT_HAS_VOL_CLOUDS
#define SCAT_HAS_VOL_CLOUDS 0
#endif

#ifndef SCAT_HAS_LOCAL_FOG
#define SCAT_HAS_LOCAL_FOG 0
#endif

SamplerState           g_samp0 : register(s0, space0);
SamplerState           g_samp1 : register(s1, space0);
SamplerState           g_samp2 : register(s2, space0);
SamplerState           g_samp3 : register(s3, space0);
SamplerState           g_samp4 : register(s4, space0);
SamplerState           g_samp5 : register(s5, space0);
#if SCAT_HAS_VOL_CLOUDS
SamplerState           g_samp6 : register(s6, space0);
SamplerComparisonState g_samp7 : register(s7, space0);
#define SMP_WEATHER    g_samp2
#define SMP_WIND       g_samp3
#define SMP_NOISE      g_samp4
#define SMP_CLOUD2D    g_samp5
#define SMP_CSM_PT     g_samp6
#define SMP_CSM_CMP    g_samp7
#else
SamplerComparisonState g_samp6 : register(s6, space0);
#define SMP_WIND       g_samp2
#define SMP_CLOUD2D    g_samp3
#define SMP_NOISE      g_samp4
#define SMP_CSM_PT     g_samp5
#define SMP_CSM_CMP    g_samp6
#endif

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
    RageCBV csm_cb,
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

#if SCAT_HAS_VOL_CLOUDS
// Unified volumetric cloud layer density evaluator (shared across 4 layers in main raymarch + shadow march)
// Eliminates 8x duplicated Oracle blocks while staying 100% bit-exact.
inline float eval_vol_cloud_layer(
    RageCBV scat_cb,
    uint    base_byte_off,
    float4  lyr_edge,
    float   cov,
    float   alt_norm,
    float2  n0,
    float2  n1,
    float2  n2,
    bool    use_n2,
    float   sh_mul)
{
    float4 r0 = scat_cb.Load<float4>(base_byte_off +  0u);
    float4 r1 = scat_cb.Load<float4>(base_byte_off + 16u);
    float4 r2 = scat_cb.Load<float4>(base_byte_off + 32u);
    float4 r3 = scat_cb.Load<float4>(base_byte_off + 48u);
    float4 r4 = scat_cb.Load<float4>(base_byte_off + 64u);

    float h_t = saturate(mad(alt_norm, r2.w, r2.z));
    float w0  = mad(r1.x - r0.x, h_t, r0.x);
    float w1  = mad(r1.y - r0.y, h_t, r0.y);
    float w3  = mad(r1.w - r0.w, h_t, r0.w);

    float c0 = mad(r4.x, n0.y, r3.x * n0.x);
    float c1 = mad(r4.y, n1.y, r3.y * n1.x);
    float n_sum = mad(c0, w0, c1 * w1);
    if (use_n2)
    {
        float w2 = mad(r1.z - r0.z, h_t, r0.z);
        float c2 = mad(r4.z, n2.y, r3.z * n2.x);
        n_sum = mad(c2, w2, n_sum);
    }

    float base_v = mad(r4.w - r3.w, cov, r3.w);
    float d_raw  = max(0.0f, (w3 * saturate(r2.x * cov)) * (base_v + n_sum));
    float d_sc   = d_raw * sh_mul;
    float edge_t = saturate(mad(abs(cov - d_sc), lyr_edge.y, lyr_edge.x));
    float edge_m = mad(lyr_edge.w - lyr_edge.z, edge_t, lyr_edge.z);
    return d_sc * edge_m;
}

inline float3 eval_vol_cloud_shadow_ext(
    RageCBV scat_cb,
    Texture3D<float4> weather_tex,
    Texture3D<float4> noise_tex,
    float3 sp,
    float  sp_alt,
    float  weather_xy_scale,
    float2 noise_freq_xy,
    float3 n_off0,
    float3 n_off1,
    float4 lyr_edge,
    float4 sh_lyr_mul,
    float3 vc_ex)
{
    float4 cov = weather_tex.SampleLevel(
        SMP_WEATHER,
        float3(mad(weather_xy_scale, sp.x, 0.5f), mad(weather_xy_scale, sp.y, 0.5f), sp_alt),
        0.0f
    );
    if (!(cov.x > 0.0f || cov.y > 0.0f || cov.z > 0.0f || cov.w > 0.0f))
    {
        return float3(0.0f, 0.0f, 0.0f);
    }

    float2 n0 = mad(noise_tex.SampleLevel(SMP_NOISE, mad(noise_freq_xy.x, sp, n_off0), 2.0f).xy, 2.0f, -1.0f);
    float2 n1 = mad(noise_tex.SampleLevel(SMP_NOISE, mad(noise_freq_xy.y, sp, n_off1), 2.0f).xy, 2.0f, -1.0f);
    float4 cov_s = cov * saturate(32.0f * sp_alt);

    float d_max = 0.0f;
    if (cov_s.x > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 2976u, lyr_edge, cov_s.x, sp_alt, n0, n1, float2(0.0f, 0.0f), false, sh_lyr_mul.x));
    if (cov_s.y > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 3088u, lyr_edge, cov_s.y, sp_alt, n0, n1, float2(0.0f, 0.0f), false, sh_lyr_mul.y));
    if (cov_s.z > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 3200u, lyr_edge, cov_s.z, sp_alt, n0, n1, float2(0.0f, 0.0f), false, sh_lyr_mul.z));
    if (cov_s.w > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 3312u, lyr_edge, cov_s.w, sp_alt, n0, n1, float2(0.0f, 0.0f), false, sh_lyr_mul.w));

    return vc_ex * saturate(d_max);
}
#endif

// ---------------------------------------------------------------------------
// Main Compute Kernel (8x4 = 32 threads = 1 native Wave32)
// ---------------------------------------------------------------------------

[numthreads(8, 4, 1)]
void CS_Gather_Classified_0(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    RageCBV scat_cb = rage_cbv(t0, 101u);
    ByteAddressBuffer env_cb  = rage_raw_srv(t0, 9u);
    ByteAddressBuffer view_cb = rage_raw_srv(t1, 2u);

    Buffer<uint> tile_list = ResourceDescriptorHeap[rage_table_view_slot(t1, 1u, RAGE_NULL_SRV_TYPED_BUF)];
#if SCAT_TILE_CLASS != 0u
    uint2 tile_grid = scat_cb.Load2(2416u);
    uint  tile_idx  = (tile_grid.x * tile_grid.y) * SCAT_TILE_CLASS + gid.x;
    uint  tile_packed = WaveReadLaneFirst(tile_list[tile_idx]);
#else
    uint  tile_packed = WaveReadLaneFirst(tile_list[gid.x]);
#endif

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
    RageCBV cam_cb   = rage_cbv(t1, 20u);
    ByteAddressBuffer frox_cb  = rage_raw_srv(t0, 8u);
    RageCBV atmo_cb  = rage_cbv(t0, 99u);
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
    RageCBV tex_dim_cb = rage_cbv(t0, 100u);
    float2 dim100 = tex_dim_cb.Load<float2>(8u);
    uint2 lf_tile = uint2(uint(dim100.x * uv.x), uint(dim100.y * uv.y));
    Texture2D<float4> depth_lim_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_SRV_TEX2D)];
    float density_depth_lim = depth_lim_tex.Load(int3(lf_tile, 0)).x;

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
#if SCAT_HAS_VOL_CLOUDS
    float3 vel_acc     = float3(0.0f, 0.0f, 0.0f);
    float  vel_w_sum   = 0.0f;
#endif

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

#if SCAT_HAS_VOL_CLOUDS
        // Pre-loop Draine + Henyey-Greenstein dual-lobe cloud phase function (Oracle L707-L845)
        float4 cb126 = scat_cb.Load<float4>(2016u);
        float  d_cloud = cb126.w;
        float  cloud_alt_cap = scat_cb.Load<float>(2848u);
        float  g_hg  = exp2(-0.142908603f * rcp(d_cloud - 1.67154002f));
        float  alpha = exp2(5.22961092f - 11.96409702f * rcp(d_cloud + 5.52825022f));
        float  w_dr  = exp2(-0.960673332f - 0.864296913f * rcp(d_cloud - 0.641583025f));
        float  g_dr  = exp2(-0.618820965f - 3.18372488f * rcp(d_cloud + 3.91029000f));

        float  g_hg2 = g_hg * g_hg;
        float  hg_num_c = 0.0795774683f * (1.0f - g_hg2);
        float  hg_den_c = exp2(1.5f * log2(mad(neg_2c, g_hg, 1.0f + g_hg2)));
        float  hg_p = (hg_num_c == 0.0f) ? 0.0f : (hg_num_c * rcp(hg_den_c));

        float  g_dr2 = g_dr * g_dr;
        float  dr_num_c = 0.0795774683f * (1.0f - g_dr2);
        float  dr_den_c = exp2(1.5f * log2(mad(neg_2c, g_dr, 1.0f + g_dr2)));
        float  dr_base  = (dr_num_c == 0.0f) ? 0.0f : (dr_num_c * rcp(dr_den_c));
        float  dr_aniso = mad(cos_t * cos_t, alpha, 1.0f);
        float  dr_n = (dr_base == 0.0f || dr_aniso == 0.0f) ? 0.0f : (dr_base * dr_aniso);
        float  dr_dt = 1.0f + (g_dr2 + g_dr2);
        float  dr_d = 1.0f + ((dr_dt == 0.0f) ? 0.0f : (dr_dt * (0.333333343f * alpha)));
        float  vol_cloud_phase = mad(w_dr, mad(dr_n, rcp(dr_d), -hg_p), hg_p);
#endif

        // Bind CBs used inside the raymarch loop; bind textures at point-of-use to minimize SGPR pressure
        RageCBV csm_cb   = rage_cbv(t1, 19u);
        ByteAddressBuffer light_cb = rage_raw_srv(t1, 0u);
        ByteAddressBuffer sun_cb   = rage_raw_srv(t0, 11u);
#if SCAT_HAS_LOCAL_FOG
        float  lf_tile_z = scat_t2d(t0, 54u).Load(int3(lf_tile, 0)).y;
        float2 lf_z_rng  = tex_dim_cb.Load<float2>(16u);
        float  lf_vfar   = view_cb.Load<float>(52u);
        float  lf_mn01   = min(lf_tile_z, lf_vfar);
        float  lf_mx01   = max(lf_tile_z, lf_vfar);
        float  lf_z_end  = max(lf_mn01, min(lf_mx01, lf_z_rng.y));
        float  lf_inv_sp = rcp(lf_z_end - lf_z_rng.x);
        Texture3D<float4> lf_grid_tex = scat_t3d(t0, 58u);
        Buffer<float4>    lf_col_buf  = ResourceDescriptorHeap[rage_table_view_slot(t0, 5u, RAGE_NULL_SRV_TYPED_BUF)];
#endif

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

            float3 cloud_phase_w = float3(0.0f, 0.0f, 0.0f);
#if SCAT_HAS_VOL_CLOUDS
            // Volumetric 3D cloud layer density & velocity (Oracle L1166-L1895)
            float  vol_dens = 0.0f;
            float3 vol_scat = float3(0.0f, 0.0f, 0.0f);
            float  vol_ext_max = 0.0f;
            float  vol_vel_len = 0.0f;
            float3 vol_vel_w = float3(0.0f, 0.0f, 0.0f);
            float  weather_xy_scale = scat_cb.Load<float>(1008u);

            if (alt_norm > 0.0f && alt_norm < cloud_alt_cap)
            {
                Texture3D<float4> weather_tex = scat_t3d(t0, 26u);
                float4 cov = weather_tex.SampleLevel(
                    SMP_WEATHER,
                    float3(mad(weather_xy_scale, pos_w.x, 0.5f), mad(weather_xy_scale, pos_w.y, 0.5f), alt_norm),
                    0.0f
                );
                float d_max = 0.0f;
                if (cov.x > 0.0f || cov.y > 0.0f || cov.z > 0.0f || cov.w > 0.0f)
                {
                    float3 cam_rel_c = pos_w + cam_neg_off;
                    float  cam_dist_c = sqrt(mad(cam_rel_c.z, cam_rel_c.z, mad(cam_rel_c.x, cam_rel_c.x, cam_rel_c.y * cam_rel_c.y)));
                    float4 cov_s = cov * saturate(32.0f * alt_norm);

                    float3 wcurl_p = scat_cb.Load<float3>(2624u);
                    float  wcurl_t = saturate(mad(cam_dist_c, wcurl_p.x, wcurl_p.y));
                    Texture3D<float4> noise_tex = scat_t3d(t0, 24u);
                    float2 wc_off = float2(0.0f, 0.0f);
                    if (wcurl_t > 0.0f)
                    {
                        float2 wn = noise_tex.SampleLevel(SMP_WIND, mad(wcurl_p.z, pos_w, cb126.xyz), 0.0f).xy;
                        float4 w_mul = scat_cb.Load<float4>(2608u);
                        float  cov_sum = (cov_s.x + cov_s.y) + (cov_s.z + cov_s.w);
                        float  w_dot = mad(w_mul.z, cov_s.z, mad(w_mul.w, cov_s.w, mad(w_mul.x, cov_s.x, w_mul.y * cov_s.y)));
                        float  w_avg = (w_dot == 0.0f) ? 0.0f : (w_dot * rcp(cov_sum));
                        float  w_sc  = (wcurl_t == 0.0f) ? 0.0f : (w_avg * wcurl_t);
                        wc_off = (wn - 0.5f) * w_sc;
                    }
                    float3 p_c = float3(pos_w.x + wc_off.x, pos_w.y + wc_off.y, pos_w.z + wc_off.x);

                    float3 n_freq = scat_cb.Load<float3>(2400u);
                    float3 n_off0 = scat_cb.Load<float3>(1968u);
                    float3 n_off1 = scat_cb.Load<float3>(1984u);
                    float2 n0 = mad(noise_tex.SampleLevel(SMP_NOISE, mad(n_freq.x, p_c, n_off0), 0.0f).xy, 2.0f, -1.0f);
                    float2 n1 = mad(noise_tex.SampleLevel(SMP_NOISE, mad(n_freq.y, p_c, n_off1), 0.0f).xy, 2.0f, -1.0f);
                    bool   use_n2 = (cam_dist_c < abs(scat_cb.Load<float>(2052u)));
                    float2 n2 = float2(0.0f, 0.0f);
                    if (use_n2)
                    {
                        float3 n_off2 = scat_cb.Load<float3>(2000u);
                        n2 = mad(noise_tex.SampleLevel(SMP_NOISE, mad(n_freq.z, p_c, n_off2), 0.0f).xy, 2.0f, -1.0f);
                    }

                    float4 lyr_edge = scat_cb.Load<float4>(2384u);
                    if (cov_s.x > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 2976u, lyr_edge, cov_s.x, alt_norm, n0, n1, n2, use_n2, 1.0f));
                    if (cov_s.y > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 3088u, lyr_edge, cov_s.y, alt_norm, n0, n1, n2, use_n2, 1.0f));
                    if (cov_s.z > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 3200u, lyr_edge, cov_s.z, alt_norm, n0, n1, n2, use_n2, 1.0f));
                    if (cov_s.w > 0.0f) d_max = max(d_max, eval_vol_cloud_layer(scat_cb, 3312u, lyr_edge, cov_s.w, alt_norm, n0, n1, n2, use_n2, 1.0f));
                }

                vol_dens = saturate(d_max);
                float3 vc_sc = scat_cb.Load<float3>(848u);
                float3 vc_ex = scat_cb.Load<float3>(944u);
                vol_scat = vc_sc * vol_dens;
                ext_tot  = mad(vc_ex, vol_dens, ext_tot);
                vol_ext_max = max(max(vol_scat.x, vol_scat.y), vol_scat.z);
                cloud_phase_w = scat_cb.Load<float3>(656u) * vol_ext_max;
                base_ext_max += vol_ext_max;

                float3 vv = vc_ex * vol_ext_max;
                vol_vel_len = sqrt(mad(vv.z, vv.z, mad(vv.x, vv.x, vv.y * vv.y)));
                vol_vel_w   = (-scat_cb.Load<float3>(1952u)) * vol_vel_len;
            }
#endif

            // Optional 2D cloud map + 3D wind curl (L853-L991)
            float3 cloud_scat = float3(0.0f, 0.0f, 0.0f);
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
                    float2 wn = scat_t3d(t0, 24u).SampleLevel(SMP_WIND, mad(wind_freq, pos_w, wind_bias), 0.0f).xy;
                    wind_off = (wn - 0.5f) * wind_w;
                }
                float3 wp = float3(pos_w.x + wind_off.x, pos_w.y + wind_off.y, pos_w.z + wind_off.x);

                float2 c_scale = scat_cb.Load<float2>(528u);
                float2 c_bias  = scat_cb.Load<float2>(544u);
                float  c_fall  = scat_cb.Load<float>(2684u);
                float  c_gnd   = scat_cb.Load<float>(2864u);
                float  v_far   = view_cb.Load<float>(56u);

                float2 c_uv = float2(mad(c_scale.x, wp.x, c_bias.x), mad(wp.y, -c_scale.y, 1.0f - c_bias.y));
                float3 c_s  = scat_t2d(t0, 25u).SampleLevel(SMP_CLOUD2D, c_uv, 0.0f).xyz;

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
                    cloud_phase_w = mad(c_ph, cloud_ext_max, cloud_phase_w);
                    erode_p = c_er * cloud_ext_max;
                }
            }

            float ext_sum = cloud_ext_max + base_ext_max;
            float g_mix_num = mad(g_weights.y, cloud_ext_max, g_acc_num);
            float detail_scale_w = scat_cb.Load<float>(524u); // 512 + 12 (.w)
            float det_num = detail_scale_w * cloud_ext_max;
#if SCAT_HAS_LOCAL_FOG
            float shadow_wt_num = ext_sum;
            float lf_sun_tint_w = 0.0f;
            float lf_dt = t_s - lf_z_rng.x;
            float lf_t  = saturate((lf_dt == 0.0f) ? 0.0f : (lf_dt * lf_inv_sp));
            if (lf_t < asfloat(0x3F800001u))
            {
                uint lf_slice  = uint(32.0f * lf_t);
                uint lf_base_z = lf_slice * 6u;
                uint grp_mask  = WaveActiveBitOr(asuint(lf_grid_tex.Load(int4(lf_tile, lf_base_z + 5u, 0)).x));
                if (grp_mask != 0u)
                {
                    float3 lf_pos_rel = pos_w + cam_neg_off;
                    uint w_lo = firstbitlow(grp_mask);
                    uint w_hi = firstbithigh(grp_mask);
                    [loop]
                    for (uint w = w_lo; w <= w_hi; ++w)
                    {
                        uint w_u = WaveReadLaneFirst(w);
                        uint bit_mask = WaveActiveBitOr(asuint(lf_grid_tex.Load(int4(lf_tile, lf_base_z + w_u, 0)).x));
                        [loop]
                        while (bit_mask != 0u)
                        {
                            uint bm_u = WaveReadLaneFirst(bit_mask);
                            uint bit  = firstbitlow(bm_u);
                            bit_mask  = bm_u ^ (1u << (bit & 31u));

                            uint vol_id = (w_u << 5) + bit;
                            float3 fv_scat_base = lf_col_buf[vol_id * 2u].xyz;
                            float3 fv_ext_base  = lf_col_buf[vol_id * 2u + 1u].xyz;

                            uint fv_off = vol_id * 144u;
                            uint4 fv_c2 = tex_dim_cb.Load4(fv_off + 32u);
                            uint4 fv_c3 = tex_dim_cb.Load4(fv_off + 48u);
                            float4 fv_m0 = asfloat(tex_dim_cb.Load4(fv_off + 112u));
                            float4 fv_m1 = asfloat(tex_dim_cb.Load4(fv_off + 128u));
                            float4 fv_m2 = asfloat(tex_dim_cb.Load4(fv_off + 144u));
                            float4 fv_m3 = asfloat(tex_dim_cb.Load4(fv_off + 160u));

                            float3 fv_d = lf_pos_rel - asfloat(fv_c2.xyz);
                            float3 fv_lp = float3(
                                mad(fv_m2.x, fv_d.z, mad(fv_m1.x, fv_d.y, fv_m0.x * fv_d.x)),
                                mad(fv_m2.y, fv_d.z, mad(fv_m1.y, fv_d.y, fv_m0.y * fv_d.x)),
                                mad(fv_m2.z, fv_d.z, mad(fv_m1.z, fv_d.y, fv_m0.z * fv_d.x))
                            );

                            float tap_z = (fv_m3.z != 0.0f) ? fv_m3.z : 9.99999975e-05f;
                            float q_b = mad(-fv_m3.z, fv_lp.y, mad(fv_m3.y, fv_lp.z, 1.0f));
                            float q_num = sqrt(mad(tap_z, 4.0f * fv_lp.y, q_b * q_b)) - q_b;
                            float q_inv2a = rcp(tap_z + tap_z);
                            float u_y = (q_num == 0.0f || q_inv2a == 0.0f) ? 0.0f : (q_num * q_inv2a);
                            float u_z = (fv_lp.z == 0.0f) ? 0.0f : (fv_lp.z * rcp(mad(u_y, fv_m3.z, 1.0f)));
                            float u_x = (fv_lp.x == 0.0f) ? 0.0f : (fv_lp.x * rcp(mad(fv_m3.x, u_z, mad(u_y, fv_m3.w, 1.0f))));

                            bool is_box = (((fv_c3.w >> 2) & 1u) != 0u);
                            float3 u_abs;
                            if (is_box)
                            {
                                u_abs = abs(float3(u_x, u_y, u_z));
                            }
                            else
                            {
                                float r_ell = sqrt(mad(u_x, u_x, mad(u_z, u_z, u_y * u_y)));
                                u_abs = float3(r_ell, r_ell, r_ell);
                            }

                            float fx_s = saturate(mad(fv_m0.w, -u_abs.x, fv_m0.w));
                            float fy_s = saturate(mad(fv_m1.w, -u_abs.y, fv_m1.w));
                            float fz_s = saturate(mad(fv_m2.w, -u_abs.z, fv_m2.w));
                            float px_f = f16tof32(fv_c2.w >> 16);
                            float py_f = f16tof32(fv_c2.w);
                            float pz_f = f16tof32(fv_c3.w >> 16);
                            float fx_p = saturate(exp2((px_f == 0.0f) ? 0.0f : (px_f * log2(fx_s))));
                            float fy_p = saturate(exp2((py_f == 0.0f) ? 0.0f : (py_f * log2(fy_s))));
                            float fz_p = saturate(exp2((pz_f == 0.0f) ? 0.0f : (pz_f * log2(fz_s))));

                            float fv_dens = float(tex_dim_cb.Load(fv_off + 108u) & 255u) * 0.00392156886f;
                            float w_fall  = fv_dens * ((fx_p * fy_p) * fz_p);
                            float w_eff   = w_fall;

                            float n_bias  = f16tof32(fv_c3.y);
                            float n_scale = f16tof32(fv_c3.y >> 16);
                            if (n_bias != 0.0f && n_scale < 10000.0f)
                            {
                                uint4 fv_c4 = tex_dim_cb.Load4(fv_off + 64u);
                                float3 nuv = float3(
                                    mad(f16tof32(fv_c4.x >> 16), u_x, f16tof32(fv_c4.x)),
                                    mad(f16tof32(fv_c4.w >> 16), u_y, f16tof32(fv_c4.y >> 16)),
                                    mad(f16tof32(fv_c4.w),       u_z, f16tof32(fv_c4.y))
                                );
                                float n_s = scat_t3d(t0, 43u).SampleLevel(SMP_NOISE, nuv, 0.0f).x;
                                float n_rem = saturate(mad(n_s, n_scale, n_bias));
                                float inv_nr = rcp(n_rem);
                                if ((asuint(inv_nr) & 0x7FFFFFFFu) == 0x7F800000u) inv_nr = asfloat(0x7F800000u);
                                w_eff = saturate(((w_fall - 1.0f) + n_rem) * inv_nr);
                            }

                            float3 fv_sc = fv_scat_base * w_eff;
                            float3 fv_ex = fv_ext_base  * w_eff;
                            float  fv_mx = max(max(fv_sc.x, fv_sc.y), fv_sc.z);

                            float fv_sh_w  = f16tof32(fv_c3.x) * fv_mx;
                            float fv_g_w   = f16tof32(fv_c3.z >> 16) * fv_mx;
                            float fv_ph_x  = (float(fv_c3.z & 255u) * 0.00392156886f) * fv_mx;
                            float fv_ph_y  = (float((fv_c3.z >> 8) & 255u) * 0.00392156886f) * fv_mx;
                            uint  fv_er_u  = tex_dim_cb.Load(fv_off + 92u);
                            float fv_er_x  = f16tof32(fv_er_u >> 16) * fv_mx;
                            float fv_er_y  = f16tof32(fv_er_u) * fv_mx;
                            float fv_det_w = f16tof32(tex_dim_cb.Load(fv_off + 72u)) * fv_mx;

                            float t1 = float((fv_c3.w >> 3) & 31u) * 0.0322580636f;
                            float t2 = float((fv_c3.w >> 8) & 31u) * 0.0322580636f;
                            lf_sun_tint_w = mad(mad(t2, lf_sun_tint_w - t1, t1 - lf_sun_tint_w), w_fall, lf_sun_tint_w);

                            if ((fv_c3.w & 3u) == 0u)
                            {
                                cloud_scat    += fv_sc;
                                ext_tot       += fv_ex;
                                shadow_wt_num += fv_sh_w;
                                g_mix_num     += fv_g_w;
                                cloud_phase_w.x += fv_ph_x;
                                cloud_phase_w.y += fv_ph_y;
                                erode_p.x     += fv_er_x;
                                erode_p.y     += fv_er_y;
                                det_num       += fv_det_w;
                                ext_sum       += fv_mx;
                            }
                            else
                            {
                                float omw = 1.0f - w_fall;
                                base_ext        *= omw;
                                vol_scat        *= omw;
                                cloud_phase_w.z *= omw;
                                cloud_scat      = mad(fv_sc   - cloud_scat,      w_fall, cloud_scat);
                                ext_tot         = mad(fv_ex   - ext_tot,         w_fall, ext_tot);
                                shadow_wt_num   = mad(fv_sh_w - shadow_wt_num,   w_fall, shadow_wt_num);
                                g_mix_num       = mad(fv_g_w  - g_mix_num,       w_fall, g_mix_num);
                                cloud_phase_w.x = mad(fv_ph_x - cloud_phase_w.x, w_fall, cloud_phase_w.x);
                                cloud_phase_w.y = mad(fv_ph_y - cloud_phase_w.y, w_fall, cloud_phase_w.y);
                                erode_p.x       = mad(fv_er_x - erode_p.x,       w_fall, erode_p.x);
                                erode_p.y       = mad(fv_er_y - erode_p.y,       w_fall, erode_p.y);
                                det_num         = mad(fv_det_w - det_num,        w_fall, det_num);
                                ext_sum         = mad(fv_mx   - ext_sum,         w_fall, ext_sum);
                            }
                        }
                    }
                }
            }
#endif

            float g_eff, shadow_wt, det_w;
            float2 erode_eff;
            float3 ph_eff;
            if (ext_sum > 0.0f)
            {
                float inv_es = rcp(ext_sum);
                g_eff     = g_mix_num * inv_es;
#if SCAT_HAS_LOCAL_FOG
                shadow_wt = shadow_wt_num * inv_es;
#else
                shadow_wt = ext_sum * inv_es;
#endif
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
                float n_a = detail_tex.SampleLevel(SMP_NOISE, uv_na, 0.0f).x;
                float n_b = detail_tex.SampleLevel(SMP_NOISE, uv_nb, 0.0f).x;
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
            float  csh_raw = exp2(-1.44269502f * csh_od) + csh_clamp.x;
            float  csh_vis = saturate(csh_raw);
            float  cloud_vis = mad(csh_clamp.y - csh_vis, csh_edge, csh_vis);

            float2 sh_fade_p = scat_cb.Load<float2>(2968u);
            float  sh_fade   = saturate(mad(t_cur, sh_fade_p.x, sh_fade_p.y)) * shadow_wt;
            uint   csm_en    = csm_cb.Load(60u);

            float3 csm_vis = float3(sh_fade, sh_fade, sh_fade);
#if SCAT_HAS_VOL_CLOUDS
            float3 csm_vis_raw = float3(1.0f, 1.0f, 1.0f);
#endif
            if (csm_en != 0u)
            {
                csm_vis = float3(shadow_wt, shadow_wt, shadow_wt);
                if (t_jit < phase_cfg.z)
                {
#if SCAT_HAS_VOL_CLOUDS
                    csm_vis_raw = float3(shadow_wt, shadow_wt, shadow_wt);
#endif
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
                            if (scat_t2d(t0, 50u).SampleLevel(SMP_CSM_PT, mid_pt.uv, 0.0f).x < mid_pt.depth)
                            {
                                tint = scat_t2d(t0, 42u).SampleLevel(g_samp0, mid_pt.uv, 0.0f).xyz;
                            }

                            Texture2D<float4> csm_tex = scat_t2d(t0, 20u);
                            float n_m1 = n_samp - 1.0f;
                            float sh_sum = csm_tex.SampleCmpLevelZero(SMP_CSM_CMP, pt0.uv, pt0.depth);
                            if (pt0.cascade == pt1.cascade)
                            {
                                float inv_nm1 = rcp(n_m1);
                                float2 uv_dl = pt1.uv - pt0.uv;
                                float  z_dl  = pt1.depth - pt0.depth;
                                [loop]
                                for (float k = 1.0f; k < n_m1; k += 1.0f)
                                {
                                    float f = k * inv_nm1;
                                    sh_sum += csm_tex.SampleCmpLevelZero(SMP_CSM_CMP, mad(f, uv_dl, pt0.uv), mad(f, z_dl, pt0.depth));
                                }
                                sh_sum += csm_tex.SampleCmpLevelZero(SMP_CSM_CMP, pt1.uv, pt1.depth);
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
                                    sh_sum += csm_tex.SampleCmpLevelZero(SMP_CSM_CMP, ptk.uv, ptk.depth);
                                }
                                sh_sum += csm_tex.SampleCmpLevelZero(SMP_CSM_CMP, pt1.uv, pt1.depth);
                            }
                            csm_vis = tint * (sh_sum * inv_n);
#if SCAT_HAS_VOL_CLOUDS
                            csm_vis_raw = csm_vis;
#endif
                        }
                    }
                    else
                    {
                        if (mid_pt.depth >= 0.0f && mid_pt.depth <= 1.0f && abs(mid_pt.bound) <= 0.5f)
                        {
                            float2 mm = scat_t2d(t0, 67u).SampleLevel(SMP_CSM_PT, mid_pt.uv, 0.0f).xy;
                            if (mid_pt.depth <= mm.y)
                            {
                                float3 tint = float3(1.0f, 1.0f, 1.0f);
                                if (scat_t2d(t0, 50u).SampleLevel(SMP_CSM_PT, mid_pt.uv, 0.0f).x < mid_pt.depth)
                                {
                                    tint = scat_t2d(t0, 42u).SampleLevel(g_samp0, mid_pt.uv, 0.0f).xyz;
                                }
                                if (mid_pt.depth >= mm.x)
                                {
                                    tint *= scat_t2d(t0, 20u).SampleCmpLevelZero(SMP_CSM_CMP, mid_pt.uv, mid_pt.depth);
                                }
                                csm_vis = tint;
                            }
                            else
                            {
                                csm_vis = float3(0.0f, 0.0f, 0.0f);
                            }
#if SCAT_HAS_VOL_CLOUDS
                            csm_vis_raw = csm_vis;
#endif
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
            float4 sun_col_w = sun_cb.Load<float4>(144u);
            float3 sun_col   = sun_col_w.xyz;
            float  sun_int   = sun_cb.Load<float>(240u);

            // Cloud Mie/HG + rainbow + glory phase evaluation (L2402-L2665)
            float  c_max = max(max(cloud_scat.x, cloud_scat.y), cloud_scat.z);
            float4 sun_c_mul_w = scat_cb.Load<float4>(1104u);
            float3 sun_c_mul   = sun_c_mul_w.xyz;
#if SCAT_HAS_LOCAL_FOG
            sun_c_mul *= mad(light_cb.Load<float3>(328u) - 1.0f, lf_sun_tint_w, 1.0f);
#endif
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

#if SCAT_HAS_VOL_CLOUDS
            // Volumetric cloud multi-scatter + sun shadow raymarch (Oracle L3666-L4492)
            float3 vol_lit = float3(0.0f, 0.0f, 0.0f);
            if (vol_dens > 0.0f)
            {
                float3 ms_rad = scat_t3d(t0, 97u).SampleLevel(
                    SMP_WEATHER,
                    float3(mad(weather_xy_scale, pos_w.x, 0.5f), mad(weather_xy_scale, pos_w.y, 0.5f), alt_norm),
                    0.0f
                ).xyz * sky_exp;

                float tr_max_c = max(max(trans.x, trans.y), trans.z);
                float sh_f = 8.0f * saturate(mad(-t_jit, 0.000200000009f, 1.0f));
                int   n_sh = int(max(4.0f, (sh_f == 0.0f) ? 0.0f : (sh_f * sqrt(tr_max_c))));

                float3 sh_tr = float3(1.0f, 1.0f, 1.0f);
                if (n_sh > 0)
                {
                    float3 sh_sun_dir = scat_cb.Load<float3>(1184u);
                    float4 sh_lyr_mul = float4(
                        scat_cb.Load<float>(3072u),
                        scat_cb.Load<float>(3184u),
                        scat_cb.Load<float>(3296u),
                        scat_cb.Load<float>(3408u)
                    );
                    float2 sh_n_freq = scat_cb.Load<float2>(2400u);
                    float3 sh_n_off0 = scat_cb.Load<float3>(1968u);
                    float3 sh_n_off1 = scat_cb.Load<float3>(1984u);
                    float4 sh_edge   = scat_cb.Load<float4>(2384u);
                    float3 sh_vc_ex  = scat_cb.Load<float3>(944u);
                    Texture3D<float4> weather_tex = scat_t3d(t0, 26u);
                    Texture3D<float4> noise_tex   = scat_t3d(t0, 24u);

                    float inv_nsh = rcp(float(n_sh));
                    float d_prev = 0.0f;
                    [loop]
                    for (int k = 0; k < n_sh; ++k)
                    {
                        float f_num = float(k) + 0.5f;
                        float f = (f_num == 0.0f) ? 0.0f : (f_num * inv_nsh);
                        float d_s = 500.0f * (f * f);
                        float3 sp = mad(d_s, sh_sun_dir, pos_w);
                        float3 sp_rel = float3(sp.x - frox_p.z, sp.y - frox_p.w, sp.z + planet_p.y);
                        float  sp_rad = sqrt(mad(sp_rel.z, sp_rel.z, mad(sp_rel.x, sp_rel.x, sp_rel.y * sp_rel.y)));
                        float  sp_alt = saturate(((sp_rad - planet_p.y) - cloud_alt.x) * cloud_alt.z);

                        float3 sh_ext = float3(0.0f, 0.0f, 0.0f);
                        if (sp_alt > 0.0f && sp_alt < 1.0f)
                        {
                            sh_ext = eval_vol_cloud_shadow_ext(
                                scat_cb, weather_tex, noise_tex,
                                sp, sp_alt, weather_xy_scale,
                                sh_n_freq, sh_n_off0, sh_n_off1,
                                sh_edge, sh_lyr_mul, sh_vc_ex
                            );
                        }
                        float3 sh_att = exp2((-1.44269502f * (d_s - d_prev)) * sh_ext);
                        sh_tr = float3(
                            (sh_tr.x == 0.0f) ? 0.0f : (sh_att.x * sh_tr.x),
                            (sh_tr.y == 0.0f) ? 0.0f : (sh_att.y * sh_tr.y),
                            (sh_tr.z == 0.0f) ? 0.0f : (sh_att.z * sh_tr.z)
                        );
                        d_prev = d_s;
                        if (sh_tr.x == 0.0f || sh_tr.y == 0.0f || sh_tr.z == 0.0f)
                        {
                            break;
                        }
                    }
                }

                float  csh_sh_t  = saturate(1.11111116f * ((csh_vis - 0.100000001f) + saturate(1.0f - csh_raw) * csh_edge));
                float3 sh_tr_n   = saturate(1.01010096f * (sh_tr - 0.00999999978f));
                float3 sh_tr_inv = saturate(mad(0.00999999978f - sh_tr, 1.01010096f, 1.0f));
                float3 sh_bounce = mad(0.5f, sh_tr_inv, sh_tr_n);

                float3 csh_csm   = csh_sh_t * csm_vis_raw;
                float3 csm_blend = mad(abs(sun_c_mul_w.w), csh_csm - 1.0f, 1.0f);
                float3 ms_atten  = mad(0.75f, mad(-csm_blend, sh_tr_n, 1.0f), csm_blend * sh_tr_n);

#if SCAT_HAS_LOCAL_FOG
                float vol_ext_max_ms = max(max(vol_scat.x, vol_scat.y), vol_scat.z);
                float3 ms_p = saturate(mad(vol_ext_max_ms, scat_cb.Load<float3>(2080u), scat_cb.Load<float3>(2096u)));
#else
                float3 ms_p = saturate(mad(vol_ext_max, scat_cb.Load<float3>(2080u), scat_cb.Load<float3>(2096u)));
#endif
                float  ph_base = mad(0.318309873f, ms_p.y, (ms_p.x == 0.0f) ? 0.0f : (ms_p.x * vol_cloud_phase));
                float3 ph_tot  = ph_base + csh_2 * lut_ph;

                float3 vol_direct = (sun_c_mul * sun_trans) * sun_col_w.w;
                float3 vol_bounce_base = sun_col * (sun_vis * ((sky_vis * hg_val) * sky_amb_len));
                vol_lit = mad(ms_p.z * ms_rad, ms_atten, mad((vol_direct * sh_tr_n) * ph_tot, csh_csm, sh_bounce * vol_bounce_base));
            }
#endif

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
            float3 gnd_s    = scat_t2d(t0, 66u).SampleLevel(SMP_CLOUD2D, mad(gnd_uv_p.zw, pos_w.xy, gnd_uv_p.xy), gnd_mip).xyz;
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

#if SCAT_HAS_VOL_CLOUDS
            float3 step_S = mad(atmo_sun * sky_vis, amb_vis, mad(c_tot, cloud_scat, mad(gnd_amb, base_ext, vol_lit * vol_scat)));
            float3 tot_ext_vec = (vol_scat + base_ext) + cloud_scat;
#else
            float3 step_S = mad(atmo_sun * sky_vis, amb_vis, mad(c_tot, cloud_scat, gnd_amb * base_ext));
            float3 tot_ext_vec = cloud_scat + base_ext;
#endif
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
#if SCAT_HAS_VOL_CLOUDS
            float3 step_vel = (vol_vel_len > 0.0f) ? safe_mul_f3(vol_vel_w, rcp(vol_vel_len)) : float3(0.0f, 0.0f, 0.0f);
            vel_acc = mad(step_vel, step_w, vel_acc);
            vel_w_sum += step_w;
#endif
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

#if SCAT_HAS_VOL_CLOUDS
    float3 vel_off = (vel_w_sum > 0.0f) ? safe_mul_f3(vel_acc, rcp(vel_w_sum)) : float3(0.0f, 0.0f, 0.0f);
    float3 rep_p = (mad(final_t, ray_unnorm, cam_w) + vel_off) + cam_neg_off;
#else
    float3 rep_p = mad(final_t, ray_unnorm, cam_w) + cam_neg_off;
#endif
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
