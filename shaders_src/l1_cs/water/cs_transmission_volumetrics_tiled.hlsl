// Clean-room HLSL rewrite of water_shading:CS_TransmissionVolumetrics_Tiled_ff333313_Wrapped
// Key: 24126c14dc7619b082ef571296038890
// Route A ABI: b0 (12 dwords: ud[0..11], uses ud[10] = g_rage_inline_1.z),
//              static samplers s0..s3 & s5 (SamplerState), s4 (SamplerComparisonState), 0 bridge slots.
//
// Eliminates:
//  1) +89.6% Wave32 lane_pairs bloat (40 waveActiveOp + 126 waveReadLaneAt + 87 makeDouble f64->f32 blocks)
//     by replacing double-precision lane counts with native integer WaveActiveCountBits (w64) and
//     wave-size-agnostic 64-thread groupshared reductions (w32, safe on Wave32/Wave16/WARP Wave4).
//  2) Unconditional threadgroup-uniform control flow around all GroupMemoryBarrierWithGroupSync calls.
//  3) Provably-dead 8-tap heightmap raymarch block (Oracle L1887-L2296 feeds saturate(avg^2 + 1.0) == 1.0f).

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState           g_samp0 : register(s0, space0);
SamplerState           g_samp1 : register(s1, space0);
SamplerState           g_samp2 : register(s2, space0);
SamplerState           g_samp3 : register(s3, space0);
SamplerComparisonState g_samp4 : register(s4, space0);
SamplerState           g_samp5 : register(s5, space0);

// Packed min/max tile depths (hi16 = f16 depth, mid8 = gtid.y, lo8 = gtid.x)
groupshared uint s_min_depth_pack;
groupshared uint s_max_depth_pack;

#if RAGE_HOST_WAVE != 64
// Wave-size-agnostic 64-thread group reduction scratch (up to 16 waves for WARP Wave4 = 448 B LDS)
groupshared float3 s_red_s[16];
groupshared float3 s_red_t[16];
groupshared uint   s_red_c[16];
#endif

// ---------------------------------------------------------------------------
// Exact RAGE helpers
// ---------------------------------------------------------------------------

struct Group64Avg
{
    float3 scatter;
    float3 trans;
};

// Must be called in threadgroup-uniform control flow by all 64 threads of the 8x8 tile.
inline Group64Avg group64_avg_scatter_trans(uint gidx, bool active, float3 scat, float3 tr)
{
    float3 s_in = active ? scat : float3(0.0f, 0.0f, 0.0f);
    float3 t_in = active ? tr   : float3(0.0f, 0.0f, 0.0f);

    float3 s_sum;
    float3 t_sum;
    uint   cnt_sum;

#if RAGE_HOST_WAVE == 64
    s_sum   = WaveActiveSum(s_in);
    t_sum   = WaveActiveSum(t_in);
    cnt_sum = WaveActiveCountBits(active);
#else
    uint lane_cnt  = WaveGetLaneCount();
    uint num_waves = max(1u, 64u / lane_cnt);
    uint wave_id   = gidx / lane_cnt;
    float3 ws = WaveActiveSum(s_in);
    float3 wt = WaveActiveSum(t_in);
    uint   wc = WaveActiveCountBits(active);
    if (WaveIsFirstLane())
    {
        s_red_s[wave_id] = ws;
        s_red_t[wave_id] = wt;
        s_red_c[wave_id] = wc;
    }
    GroupMemoryBarrierWithGroupSync();

    s_sum   = float3(0.0f, 0.0f, 0.0f);
    t_sum   = float3(0.0f, 0.0f, 0.0f);
    cnt_sum = 0u;
    [loop]
    for (uint wi = 0u; wi < num_waves; ++wi)
    {
        s_sum   += s_red_s[wi];
        t_sum   += s_red_t[wi];
        cnt_sum += s_red_c[wi];
    }
    GroupMemoryBarrierWithGroupSync();
#endif

    float inv_cnt = rcp(float(cnt_sum));
    Group64Avg res;
    res.scatter = float3(
        (s_sum.x == 0.0f) ? 0.0f : (s_sum.x * inv_cnt),
        (s_sum.y == 0.0f) ? 0.0f : (s_sum.y * inv_cnt),
        (s_sum.z == 0.0f) ? 0.0f : (s_sum.z * inv_cnt)
    );
    res.trans = float3(
        (t_sum.x == 0.0f) ? 0.0f : (t_sum.x * inv_cnt),
        (t_sum.y == 0.0f) ? 0.0f : (t_sum.y * inv_cnt),
        (t_sum.z == 0.0f) ? 0.0f : (t_sum.z * inv_cnt)
    );
    return res;
}

inline int water_dist_to_slice(float dist, float inv_max_d, float frox_scale, float frox_bias)
{
    float nd = saturate((dist == 0.0f || inv_max_d == 0.0f) ? 0.0f : (dist * inv_max_d));
    float lg = log2(mad(nd, frox_bias, 1.0f));
    float k  = 68.0f * frox_scale;
    return int((k == 0.0f) ? 0.0f : (k * lg));
}

// 3-octave Henyey-Greenstein phase function (g, 0.5*g, 0.25*g) matching Oracle L1578-L1786
inline float eval_water_hg3(float g, float neg_2cos)
{
    float g0 = g;
    float g1 = 0.5f * g;
    float g2 = 0.25f * g;

    float num0 = mad(-g0, g0, 1.0f);
    float den0 = exp2(1.5f * log2(mad(neg_2cos, g0, mad(g0, g0, 1.0f))));
    float p0 = (num0 == 0.0f) ? 0.0f : (num0 * rcp(den0));

    float num1 = mad(-g1, g1, 1.0f);
    float den1 = exp2(1.5f * log2(mad(neg_2cos, g1, mad(g1, g1, 1.0f))));
    float p1 = (num1 == 0.0f) ? 0.0f : (num1 * rcp(den1));

    float num2 = mad(-g2, g2, 1.0f);
    float den2 = exp2(1.5f * log2(mad(neg_2cos, g2, mad(g2, g2, 1.0f))));
    float p2 = (num2 == 0.0f) ? 0.0f : (num2 * rcp(den2));

    return mad(0.0198943671f, p2, mad(0.0397887342f, p1, 0.0795774683f * p0));
}

// Exact 24-bit paired LCG/xorshift caustic scroll hash matching Oracle L1708-L1796
inline float2 water_caustic_hash2(uint s)
{
    uint a  = (s & 16777215u) * 12616645u + 1013904223u;
    uint b  = (a & 16777215u) * 12616645u + 1013904223u;
    uint c  = (b & 16777215u) * 12616645u + a;
    uint d  = (c & 16777215u) * 12616645u + b;
    uint c2 = c ^ (c >> 12);
    uint d2 = d ^ (d >> 12);
    uint e  = (d2 & 16777215u) * 12616645u + c2;
    uint f  = (e  & 16777215u) * 12616645u + d2;
    uint r0 = (e & 16777215u) ^ (e >> 12);
    uint r1 = (f & 16777215u) ^ (f >> 12);
    return float2(float(r0), float(r1)) * 5.96046448e-08f;
}

inline void apply_profile_overrides(
    ByteAddressBuffer water_glob_cb,
    uint flags796,
    float3 base_scat,
    float3 base_ext,
    inout float3 scat,
    inout float3 ext)
{
    if ((flags796 & 40u) == 40u)
    {
        scat *= base_scat;
        ext  *= base_ext;
    }
    if ((flags796 & 16u) != 0u)
    {
        float4 ov0 = water_glob_cb.Load<float4>(1792u);
        float3 ov1 = water_glob_cb.Load<float3>(1808u);
        scat = mad(ov0.w, ov0.xyz - scat, scat);
        ext  = mad(ov0.w, ov1     - ext,  ext);
    }
    ext = max(ext, scat);
}

inline float eval_csm_bound(float3 c, bool use_z_fade)
{
    float m = max(abs(c.x), abs(c.y));
    if (use_z_fade)
    {
        m = max(max(0.0f, abs(c.z - 0.5f) - 0.400000006f) * 5.00000048f, m);
    }
    return m;
}

// ---------------------------------------------------------------------------
// Main Compute Kernel (8x8 = 64 threads)
// ---------------------------------------------------------------------------

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(8, 8, 1)]
void CS_TransmissionVolumetrics_Tiled(uint3 gid : SV_GroupID, uint gidx : SV_GroupIndex)
{
    const uint lx = gidx & 7u;
    const uint ly = (gidx >> 3) & 7u;
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const bool mode_zero = (g_rage_inline_1.z == 0u);

    Buffer<uint> tile_list = ResourceDescriptorHeap[rage_table_view_slot(t1, 2u, RAGE_NULL_SRV_TYPED_BUF)];
    uint tile_packed = WaveReadLaneFirst(tile_list[gid.x]);

    ByteAddressBuffer water_cb = rage_raw_srv(t1, 23u);
    float4 rt_dims = water_cb.Load<float4>(16u); // (w, h, inv_w, inv_h)
    uint rt_w = uint(rt_dims.x);
    uint rt_h = uint(rt_dims.y);

    const uint px = (tile_packed & 65535u) + lx;
    const uint py = (tile_packed >> 16) + ly;
    const bool in_bounds = (px < rt_w) && (py < rt_h);

    float2 uv = (float2(px, py) + 0.5f) * rt_dims.zw;

    // Gather water surface depth (t1[12]) & scene/underwater depth (t1[9])
    bool   mode_pass = false;
    bool   any_nz    = false;
    bool   flag94    = false;
    float4 g12       = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float4 g_sel     = float4(0.0f, 0.0f, 0.0f, 0.0f);

    if (in_bounds)
    {
        Texture2D<float4> tex12 = ResourceDescriptorHeap[rage_table_view_slot(t1, 12u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex9  = ResourceDescriptorHeap[rage_table_view_slot(t1,  9u, RAGE_NULL_SRV_TEX2D)];
        g12 = tex12.Gather(g_samp0, uv);
        float4 g9 = tex9.Gather(g_samp0, uv);

        float max12 = max(max(g12.x, g12.y), max(g12.z, g12.w));
        float max9  = max(max(g9.x,  g9.y),  max(g9.z,  g9.w));
        flag94 = (max12 > max9);
        mode_pass = mode_zero ? flag94 : (!flag94);

        if (mode_pass)
        {
            g_sel = flag94 ? g12 : g9;
            any_nz = (g_sel.x != 0.0f) || (g_sel.y != 0.0f) || (g_sel.z != 0.0f) || (g_sel.w != 0.0f);
            if (!any_nz)
            {
                RWTexture2D<float4> out20 = ResourceDescriptorHeap[rage_table_view_slot(t1, 20u, RAGE_NULL_UAV_TEX2D)];
                RWTexture2D<float4> out19 = ResourceDescriptorHeap[rage_table_view_slot(t1, 19u, RAGE_NULL_UAV_TEX2D)];
                RWTexture2D<float4> out15 = ResourceDescriptorHeap[rage_table_view_slot(t1, 15u, RAGE_NULL_UAV_TEX2D)];
                out20[uint2(px, py)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
                out19[uint2(px, py)] = float4(1.0f, 1.0f, 1.0f, 0.0f);
                out15[uint2(px, py)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
            }
        }
    }

    const bool lane_alive = in_bounds && mode_pass && any_nz;

    // Initialize LDS min/max unconditionally in uniform control flow
    if (gidx == 0u)
    {
        s_max_depth_pack = 0u;
        s_min_depth_pack = 0xFFFFFFFFu;
    }
    GroupMemoryBarrierWithGroupSync();

    // Per-pixel front/back depth decode + LDS min/max tile range
    ByteAddressBuffer view_cb       = rage_raw_srv(t1, 3u);
    ByteAddressBuffer frox_cb       = rage_raw_srv(t0, 12u);
    ByteAddressBuffer water_glob_cb = rage_raw_srv(t0, 76u);

    float2 uv_sub     = uv;
    float  front_z    = 0.0f;
    float  back_z     = 0.0f;
    float  back_d_raw = 0.0f;
    float  s4_x       = 0.0f;
    bool   water_ok   = false;
    uint   pack_xy    = (ly << 8) | lx;

    if (lane_alive)
    {
        float4 gs_nz = float4(
            (g_sel.x == 0.0f) ? 1.0f : g_sel.x,
            (g_sel.y == 0.0f) ? 1.0f : g_sel.y,
            (g_sel.z == 0.0f) ? 1.0f : g_sel.z,
            (g_sel.w == 0.0f) ? 1.0f : g_sel.w
        );
        float min_d = min(min(gs_nz.x, gs_nz.y), min(gs_nz.z, gs_nz.w));

        // Exact sub-pixel tap offset with Oracle L202-L248 tie-breaking order
        float ox = 0.0f;
        float oy = 0.0f;
        if (gs_nz.x == min_d)                      ox = -0.5f;
        if (gs_nz.x == min_d || gs_nz.y == min_d)  oy =  0.5f;
        if (gs_nz.y == min_d || gs_nz.z == min_d)  ox =  0.5f;
        if (gs_nz.z == min_d || gs_nz.w == min_d)  oy = -0.5f;
        if (gs_nz.w == min_d)                      ox = -0.5f;

        float2 inv_view = view_cb.Load<float2>(76u);
        uv_sub = mad(inv_view, float2(ox, oy), uv);

        float alt_d = 0.0f;
        if (mode_zero)
        {
            Texture2D<float4> mask_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_SRV_TEX2D)];
            uint flag_u = uint(255.0f * mask_tex.SampleLevel(g_samp0, uv_sub, 0.0f).w);
            water_ok = (((flag_u >> 7) & 1u) != 0u);
        }
        else
        {
            water_ok = true;
            float max12 = max(max(g12.x, g12.y), max(g12.z, g12.w));
            if (max12 != 0.0f)
            {
                float4 g12_nz = float4(
                    (g12.x == 0.0f) ? 1.0f : g12.x,
                    (g12.y == 0.0f) ? 1.0f : g12.y,
                    (g12.z == 0.0f) ? 1.0f : g12.z,
                    (g12.w == 0.0f) ? 1.0f : g12.w
                );
                alt_d = min(min(g12_nz.x, g12_nz.y), min(g12_nz.z, g12_nz.w));
            }
        }

        Texture2D<float4> tex8 = ResourceDescriptorHeap[rage_table_view_slot(t1, 8u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex4 = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_SRV_TEX2D)];
        float s8_y = tex8.SampleLevel(g_samp0, uv,     0.0f).y;
        s4_x       = tex4.SampleLevel(g_samp0, uv_sub, 0.0f).x;
        back_d_raw = max(alt_d, s8_y);

        float2 proj = view_cb.Load<float2>(8u);
        float  p1   = proj.y + 1.0f;
        front_z = (proj.x == 0.0f) ? 0.0f : (proj.x * rcp(p1 - min_d));
        float bz0 = (proj.x == 0.0f) ? 0.0f : (proj.x * rcp(p1 - s4_x));
        float bz1 = (proj.x == 0.0f) ? 0.0f : (proj.x * rcp(p1 - back_d_raw));
        back_z = (back_d_raw != 0.0f && back_d_raw <= min_d) ? min(bz0, bz1) : bz0;

        uint dummy;
        InterlockedMin(s_min_depth_pack, (f32tof16(front_z) << 16) | pack_xy, dummy);
        InterlockedMax(s_max_depth_pack, (f32tof16(back_z)  << 16) | pack_xy, dummy);
    }

    GroupMemoryBarrierWithGroupSync();

    const uint min_pack = s_min_depth_pack;
    const uint max_pack = s_max_depth_pack;
    const bool is_min_writer = lane_alive && water_ok && (lx == (min_pack & 255u)) && (ly == ((min_pack >> 8) & 255u));
    const bool is_max_writer = lane_alive && water_ok && (lx == (max_pack & 255u)) && (ly == ((max_pack >> 8) & 255u));
    const bool vol_active    = lane_alive && water_ok;

    // Froxel output grid coordinate (shared across all 3D froxel writes)
    float2 frox_grid_dims = water_glob_cb.Load<float2>(464u);
    uint frox_x = uint(frox_grid_dims.x * uv.x);
    uint frox_y = uint(frox_grid_dims.y * uv.y);

    float  frox_max_d = frox_cb.Load<float>(576u);
    float2 frox_sb    = frox_cb.Load<float2>(592u);
    float  inv_fmax_d = rcp(frox_max_d);

    RWTexture3D<float4> out_frox_sc = ResourceDescriptorHeap[rage_table_view_slot(t1, 16u, RAGE_NULL_UAV_TEX3D)];
    RWTexture3D<float4> out_frox_tr = ResourceDescriptorHeap[rage_table_view_slot(t1, 17u, RAGE_NULL_UAV_TEX3D)];

    // Reduction 1 (L468-L645): Clear froxel slices [0 .. z_front] ahead of water surface
    Group64Avg avg0 = group64_avg_scatter_trans(gidx, vol_active, float3(0.0f, 0.0f, 0.0f), float3(1.0f, 1.0f, 1.0f));
    if (is_min_writer)
    {
        int z_front = min(67, water_dist_to_slice(front_z, inv_fmax_d, frox_sb.x, frox_sb.y) + 1);
        if (z_front >= 0)
        {
            [loop]
            for (int z = 0; z <= z_front; ++z)
            {
                out_frox_sc[uint3(frox_x, frox_y, uint(z))] = float4(avg0.scatter, 0.0f);
                out_frox_tr[uint3(frox_x, frox_y, uint(z))] = float4(avg0.trans,   0.0f);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Volumetric Water Setup (only for vol_active lanes)
    // -----------------------------------------------------------------------
    float  ray_thick    = 0.0f;
    float  jitter       = 0.0f;
    float3 surf_pos     = float3(0.0f, 0.0f, 0.0f);
    float3 ray_dir      = float3(0.0f, 0.0f, 0.0f);
    float  water_plane_z = 0.0f;
    float  cam_dist_0   = 0.0f;
    float  cam_proj_d   = 0.0f;
    float3 cam_pos_rel  = float3(0.0f, 0.0f, 0.0f);

    float3 scat_base    = float3(0.0f, 0.0f, 0.0f);
    float3 ext_base     = float3(0.0f, 0.0f, 0.0f);
    float3 scat_foam    = float3(0.0f, 0.0f, 0.0f);
    float3 ext_foam     = float3(0.0f, 0.0f, 0.0f);
    float  foam_blend   = 0.0f;
    float  foam_sq      = 0.0f;

    float3 sun_dir_c    = float3(0.0f, 0.0f, 0.0f);
    float  sun_z_clamp  = 1.0f;
    float3 sun_light    = float3(0.0f, 0.0f, 0.0f);
    float  hg_iso_val   = 0.0f;
    float3 hg3_rgb      = float3(0.0f, 0.0f, 0.0f);
    float  ss_shadow    = 1.0f;
    float  caustic_w    = 0.0f;
    float  caustic_jit  = 0.0f;
    float  caustic_f    = 0.0f;
    float2 caust_uv_a   = float2(0.0f, 0.0f);
    float2 caust_uv_b   = float2(0.0f, 0.0f);
    float4 water_1888   = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float  w_1884       = 0.0f;
    float  w_1912       = 0.0f;
    float  w_1940       = 0.0f;
    float  w_2744_x     = 0.0f;
    float  w_2744_y     = 0.0f;
    float  depth_atten_en = 0.0f;
    float3 depth_atten_p  = float3(0.0f, 0.0f, 1.0f);
    float  amb_scale_2397 = 0.0f;
    float3 ripple_p       = float3(0.0f, 0.0f, 0.0f);
    bool   csm_en         = false;
    bool   csm_z_fade     = false;
    bool   csm_far_blend  = false;
    bool   csm_use_3cas   = false;
    float  csm_half_guard = 0.5f;

    ByteAddressBuffer cam_cb   = rage_raw_srv(t1, 22u);
    ByteAddressBuffer csm_cb   = rage_raw_srv(t1, 21u);
    ByteAddressBuffer env_cb   = rage_raw_srv(t0, 15u);
    ByteAddressBuffer sky_cb   = rage_raw_srv(t0, 9u);

    if (vol_active)
    {
        uint frame_i = water_cb.Load(0u) & 63u;
        Texture2DArray<float4> bn_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 60u, RAGE_NULL_SRV_TEX2D_ARR)];
        float bn1 = bn_tex.Load(int4(px & 63u, py & 63u, 1, 0)).x;
        jitter = frac(mad(0.618034005f, float(frame_i), bn1));

        float3 vc16 = view_cb.Load<float3>(16u);
        float3 vc28 = view_cb.Load<float3>(28u);
        float3 vc40 = view_cb.Load<float3>(40u);
        float ndc_x = mad(uv.x, 2.0f, -1.0f);
        float ndc_y = mad(1.0f - uv.y, 2.0f, -1.0f);
        float3 raw_ray = float3(
            mad(vc16.x, ndc_x, mad(ndc_y, vc16.y, vc16.z)),
            mad(vc28.x, ndc_x, mad(ndc_y, vc28.y, vc28.z)),
            mad(vc40.x, ndc_x, mad(ndc_y, vc40.y, vc40.z))
        );
        cam_pos_rel = float3(
            (raw_ray.x == 0.0f) ? 0.0f : (raw_ray.x * front_z),
            (raw_ray.y == 0.0f) ? 0.0f : (raw_ray.y * front_z),
            (raw_ray.z == 0.0f) ? 0.0f : (raw_ray.z * front_z)
        );
        float r_rsq = rsqrt(mad(raw_ray.z, raw_ray.z, mad(raw_ray.x, raw_ray.x, raw_ray.y * raw_ray.y)));
        ray_dir = float3(
            (raw_ray.x == 0.0f) ? 0.0f : (raw_ray.x * r_rsq),
            (raw_ray.y == 0.0f) ? 0.0f : (raw_ray.y * r_rsq),
            (raw_ray.z == 0.0f) ? 0.0f : (raw_ray.z * r_rsq)
        );
        ray_thick = max(0.0f, back_z - front_z);

        float3 cam_neg_off = cam_cb.Load<float3>(192u);
        surf_pos = cam_pos_rel - cam_neg_off;
        water_plane_z = mode_zero ? surf_pos.z : water_cb.Load<float>(216u);

        // Decode water material ID & foam factor (L668-L725)
        float mat_s;
        if (mode_zero)
        {
            Texture2D<float4> t14 = ResourceDescriptorHeap[rage_table_view_slot(t1, 14u, RAGE_NULL_SRV_TEX2D)];
            mat_s = t14.SampleLevel(g_samp0, uv_sub, 0.0f).y;
        }
        else
        {
            Texture2D<float4> t5 = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_SRV_TEX2D)];
            mat_s = t5.SampleLevel(g_samp0, uv_sub, 0.0f).x;
        }
        uint mat_u = uint(255.0f * mat_s);
        bool is_ocean_path = ((mat_u & 64u) == 0u);
        int  mat_idx = is_ocean_path ? -1 : int(mat_u & 63u);
        if (is_ocean_path)
        {
            float ft = saturate(float(mat_u & 63u) * 0.0158730168f);
            foam_sq = ft * ft;
        }

        // Sun light & optical constants (L709-L847)
        float3 cam_fwd = cam_cb.Load<float3>(160u);
        cam_proj_d = mad(-cam_pos_rel.z, cam_fwd.z, mad(cam_pos_rel.x, -cam_fwd.x, -(cam_fwd.y * cam_pos_rel.y)));
        cam_dist_0 = sqrt(mad(cam_pos_rel.z, cam_pos_rel.z, mad(cam_pos_rel.x, cam_pos_rel.x, cam_pos_rel.y * cam_pos_rel.y)));

        ByteAddressBuffer light_cb = rage_raw_srv(t1, 0u);
        float3 sun_col0 = light_cb.Load<float3>(300u);
        float4 w_196    = water_cb.Load<float4>(196u);
        depth_atten_en  = float(asuint(w_196.x) != 0u ? 1 : 0);
        depth_atten_p   = w_196.yzw;
        float sun_scale = water_cb.Load<float>(232u);

        sun_dir_c   = frox_cb.Load<float3>(236u);
        sun_z_clamp = clamp(sun_dir_c.z, 9.99999975e-05f, 1.0f);

        float rd_rsq = rsqrt(mad(ray_dir.z, ray_dir.z, mad(ray_dir.x, ray_dir.x, ray_dir.y * ray_dir.y)));
        float3 rd_n = float3(
            (ray_dir.x == 0.0f) ? 0.0f : (ray_dir.x * rd_rsq),
            (ray_dir.y == 0.0f) ? 0.0f : (ray_dir.y * rd_rsq),
            (ray_dir.z == 0.0f) ? 0.0f : (ray_dir.z * rd_rsq)
        );
        float cos_sd = mad(sun_dir_c.z, rd_n.z, mad(sun_dir_c.x, rd_n.x, (sun_dir_c.y == 0.0f) ? 0.0f : (sun_dir_c.y * rd_n.y)));
        float neg_2cos = -(cos_sd + cos_sd);

        float om_sz = 1.0f - sun_z_clamp;
        float om2 = om_sz * om_sz;
        float fres_sun = mad(-(om2 * om2), 0.980000019f * om_sz, 0.980000019f);

        ByteAddressBuffer sun_int_cb = rage_raw_srv(t0, 17u);
        float sun_int_84 = sun_int_cb.Load<float>(84u);
        Texture1D<float4> sun_lut = ResourceDescriptorHeap[rage_table_view_slot(t0, 68u, RAGE_NULL_SRV_TEX1D)];
        float3 sun_tr = sun_lut.SampleLevel(g_samp1, exp2(0.25f * log2(-0.000125000006f * cam_neg_off.z)), 0.0f).xyz;

        float3 sun_l_raw = ((sun_col0 * fres_sun) * sun_int_84) * sun_tr * sun_scale;
        sun_light = float3(
            WaveReadLaneFirst(sun_l_raw.x),
            WaveReadLaneFirst(sun_l_raw.y),
            WaveReadLaneFirst(sun_l_raw.z)
        );

        // Water optical scattering/extinction profile (L848-L1556)
        float3 def_scat = water_glob_cb.Load<float3>(1840u);
        uint   flags796 = water_glob_cb.Load(1852u);
        float3 def_ext  = water_glob_cb.Load<float3>(1856u);
        bool   use_prof = ((flags796 & 8u) != 0u);
        float3 hg_g_vec = water_glob_cb.Load<float3>(1872u);

        if (mat_idx >= 0)
        {
            float3 s0 = def_scat, e0 = def_ext;
            float3 s1 = def_scat, e1 = def_ext;
            if (use_prof)
            {
                ByteAddressBuffer mat_buf = rage_raw_srv(t0, 1u);
                uint m_off = uint(mat_idx) << 6;
                uint m_flg = mat_buf.Load(m_off + 24u);
                if (m_flg != 0u)
                {
                    s0 = mat_buf.Load<float3>(m_off + 0u);
                    e0 = mat_buf.Load<float3>(m_off + 12u);
                    if (((m_flg >> 1) & 1u) != 0u)
                    {
                        foam_blend = mat_buf.Load<float>(m_off + 28u);
                        s1 = mat_buf.Load<float3>(m_off + 32u);
                        e1 = mat_buf.Load<float3>(m_off + 44u);
                    }
                    else
                    {
                        s1 = s0;
                        e1 = e0;
                    }
                }
                else
                {
                    s0 = float3(0.0f, 0.0f, 0.0f); e0 = float3(0.0f, 0.0f, 0.0f);
                    s1 = float3(0.0f, 0.0f, 0.0f); e1 = float3(0.0f, 0.0f, 0.0f);
                }
            }
            apply_profile_overrides(water_glob_cb, flags796, def_scat, def_ext, s0, e0);
            apply_profile_overrides(water_glob_cb, flags796, def_scat, def_ext, s1, e1);
            scat_base = s0; ext_base = e0;
            scat_foam = s1; ext_foam = e1;
        }
        else
        {
            float3 s0 = def_scat, e0 = def_ext;
            if (use_prof)
            {
                float2 full_dims = view_cb.Load<float2>(68u);
                int2 bxy = int2(int(full_dims.x * uv.x) & 63, int(full_dims.y * uv.y) & 63);
                float bn2 = bn_tex.Load(int4(bxy, 2, 0)).x;
                float bn3 = bn_tex.Load(int4(bxy, 1, 0)).x;
                float f_t = float(env_cb.Load(1520u) & 63u);
                float2 j2 = mad(float2(frac(mad(0.618034005f, f_t, bn2)), frac(mad(0.618034005f, f_t, bn3))), 2.0f, -1.0f);

                float2 j_cfg = water_cb.Load<float2>(152u);
                float inv_jc = rcp(j_cfg.y) * 4.0f;
                if ((asuint(inv_jc) & 0x7FFFFFFFu) == 0x7F800000u) inv_jc = asfloat(asuint(inv_jc) & 0x7FFFFFFFu);
                float j_amp = j_cfg.x * saturate((cam_dist_0 - j_cfg.y) * inv_jc);
                float2 wxy = mad(j_amp, j2.yx, surf_pos.xy);

                ByteAddressBuffer map_cb = rage_raw_srv(t0, 78u);
                float4 m0 = map_cb.Load<float4>(0u);
                float4 m1 = map_cb.Load<float4>(16u);
                float2 uv0 = float2(
                    (wxy.x - m0.x == 0.0f) ? 0.0f : ((wxy.x - m0.x) * rcp(m0.z)),
                    mad(-(wxy.y - m0.y), rcp(m0.w), 1.0f)
                );
                float2 uv1 = float2(
                    (wxy.x - m1.x == 0.0f) ? 0.0f : ((wxy.x - m1.x) * rcp(m1.z)),
                    mad(-(wxy.y - m1.y), rcp(m1.w), 1.0f)
                );

                Texture2D<float4> t34 = ResourceDescriptorHeap[rage_table_view_slot(t0, 34u, RAGE_NULL_SRV_TEX2D)];
                Texture2D<float4> t51 = ResourceDescriptorHeap[rage_table_view_slot(t0, 51u, RAGE_NULL_SRV_TEX2D)];
                Texture2D<float4> t31 = ResourceDescriptorHeap[rage_table_view_slot(t0, 31u, RAGE_NULL_SRV_TEX2D)];
                Texture2D<float4> t72 = ResourceDescriptorHeap[rage_table_view_slot(t0, 72u, RAGE_NULL_SRV_TEX2D)];
                float4 sc_out_s = t34.SampleLevel(g_samp1, uv0, 0.0f);
                float4 sc_in_s  = t51.SampleLevel(g_samp1, uv1, 0.0f);
                float4 ex_out_s = t31.SampleLevel(g_samp1, uv0, 0.0f);
                float4 ex_in_s  = t72.SampleLevel(g_samp1, uv1, 0.0f);

                float2 d_in = abs(mad(m1.zw, -0.5f, wxy) - m1.xy);
                float2 d_in_n = float2(
                    (d_in.x == 0.0f) ? 0.0f : (d_in.x * rcp(m1.z * 0.5f)),
                    (d_in.y == 0.0f) ? 0.0f : (d_in.y * rcp(m1.w * 0.5f))
                );
                float bt = saturate(5.00000048f * (max(saturate(d_in_n.x), saturate(d_in_n.y)) - 0.800000012f));
                float bs = (bt * bt) * mad(-2.0f, bt, 3.0f);

                float4 sc_m = lerp(sc_in_s, sc_out_s, bs);
                float4 ex_m = lerp(ex_in_s, ex_out_s, bs);
                s0 = sc_m.xyz * sc_m.w;
                e0 = ex_m.xyz * ex_m.w;
            }
            apply_profile_overrides(water_glob_cb, flags796, def_scat, def_ext, s0, e0);

            ByteAddressBuffer murk_cb = rage_raw_srv(t0, 77u);
            float4 mk_uv_p = murk_cb.Load<float4>(400u);
            float2 mk_p    = water_cb.Load<float2>(384u);
            Texture2D<float4> murk_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 73u, RAGE_NULL_SRV_TEX2D)];
            float mk_z = murk_tex.SampleLevel(g_samp0, saturate(mad(surf_pos.xy, mk_uv_p.xy, mk_uv_p.zw)), 0.0f).z;
            float mk_add = (5.9765625f * mk_p.x) * mk_z;
            float3 s_over_e = float3(
                saturate((s0.x == 0.0f) ? 0.0f : (s0.x * rcp(e0.x))),
                saturate((s0.y == 0.0f) ? 0.0f : (s0.y * rcp(e0.y))),
                saturate((s0.z == 0.0f) ? 0.0f : (s0.z * rcp(e0.z)))
            );
            float3 s1 = mad(s_over_e, mk_add, s0);
            float3 e1 = mad(saturate(1.0f - mk_p.y), e0 - s0, s1);

            scat_base = s0; ext_base = e0;
            scat_foam = s1; ext_foam = e1;
            foam_blend = 1.0f;
        }

        // Optional 2D water flow velocity map (t0[56], L1556-L1642)
        float3 flow_box = env_cb.Load<float3>(836u);
        float4 w_2744   = water_glob_cb.Load<float4>(2744u);
        w_2744_x = w_2744.x;
        w_2744_y = w_2744.y;
        float2 flow_v = w_2744.zw * 0.100000001f;
        float  flow_s = 0.5f;

        float inv_fb = rcp(flow_box.z - flow_box.x);
        float fx_u = (surf_pos.x - flow_box.x == 0.0f) ? 0.0f : ((surf_pos.x - flow_box.x) * inv_fb);
        float fy_u = (surf_pos.y - flow_box.y == 0.0f) ? 0.0f : ((surf_pos.y - flow_box.y) * inv_fb);
        if (fx_u == saturate(fx_u) && fy_u == saturate(fy_u))
        {
            Texture2D<float4> flow_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 56u, RAGE_NULL_SRV_TEX2D)];
            float3 fs = flow_tex.SampleLevel(g_samp1, float2(fx_u, fy_u), 0.0f).xyz;
            float  fe = saturate(5.0f * (1.0f - max(abs(mad(fx_u, 2.0f, -1.0f)), abs(mad(fy_u, 2.0f, -1.0f)))));
            flow_v = mad(mad(2.0f, fs.xy, -1.0f - flow_v), fe, flow_v);
            flow_s = mad(fs.z - 0.5f, fe, 0.5f);
        }

        // 3-octave HG phase functions + caustic timing/scrolling hash (L1642-L1886)
        hg3_rgb = float3(
            eval_water_hg3(hg_g_vec.x, neg_2cos),
            eval_water_hg3(hg_g_vec.y, neg_2cos),
            eval_water_hg3(hg_g_vec.z, neg_2cos)
        );
        hg_iso_val = 0.13926056f * water_glob_cb.Load<float>(1836u);

        float time_s = env_cb.Load<float>(1544u);
        water_1888   = water_glob_cb.Load<float4>(1888u);
        Texture2D<float4> noise37 = ResourceDescriptorHeap[rage_table_view_slot(t0, 37u, RAGE_NULL_SRV_TEX2D)];
        float n37_y = noise37.SampleLevel(g_samp2, mad(0.0994718373f, time_s, surf_pos.xy) * 0.0133333337f, 0.0f).y;

        float phase_t = mad(time_s, 0.159154937f, mad(n37_y, 2.0f, -1.0f));
        uint  seed0   = uint(phase_t);
        caustic_f     = frac(phase_t);
        float2 rnd_a  = water_caustic_hash2(seed0);
        float2 rnd_b  = water_caustic_hash2(seed0 + 1u);
        float2 f_scaled = water_1888.y * flow_v;
        caust_uv_a = mad(-caustic_f, f_scaled, rnd_a);
        caust_uv_b = mad(-(caustic_f - 1.0f), f_scaled, rnd_b);
        caustic_w   = saturate(water_1888.x * flow_s);
        caustic_jit = mad(n37_y, 0.600000024f, -0.300000012f);

        // NOTE: Oracle L1887-L2296 heightmap raymarch yields saturate(avg^2 + 1.0f) == 1.0f unconditionally.

        // Optional screen-space shadow mask (t0[79]@228 + t0[69], L2306-L2345)
        ByteAddressBuffer ss_cb = rage_raw_srv(t0, 79u);
        uint ss_flg = ss_cb.Load(228u);
        if ((ss_flg & 1u) != 0u)
        {
            uint sh_shift = (~(ss_flg >> 2)) & 1u;
            float2 full_dims = view_cb.Load<float2>(68u);
            uint sx = uint(full_dims.x * uv.x) >> sh_shift;
            uint sy = uint(full_dims.y * uv.y) >> sh_shift;
            Texture2D<uint> ss_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 69u, RAGE_NULL_SRV_TEX2D)];
            float sv = float(ss_tex.Load(int3(sx, sy, 0)) & 255u) * 0.00392156886f;
            ss_shadow = sv * sv;
        }

        // CSM & caustic CB constants (L2364-L2467)
        csm_en        = (csm_cb.Load(60u) != 0u);
        float2 csm136 = csm_cb.Load<float2>(136u);
        uint2  csm452 = csm_cb.Load2(452u);
        float  guard  = csm_cb.Load<float>(344u);
        csm_half_guard = WaveReadLaneFirst(0.5f - guard);
        bool csm_has_flag2 = ((csm452.y & 2u) == 0u);
        csm_z_fade    = (WaveReadLaneFirst(csm_has_flag2 ? (csm452.x != 0u ? 1u : 0u) : 0u) != 0u);
        csm_far_blend = (WaveReadLaneFirst(csm_has_flag2 ? (asuint(csm136.x) != 0u ? 1u : 0u) : 1u) != 0u);
        bool is_3_f   = (csm_cb.Load<float>(60u) == 3.0f);
        bool is_3_i   = (WaveReadLaneFirst(int(csm136.y)) == 3);
        csm_use_3cas  = (WaveReadLaneFirst(csm_has_flag2 ? 1u : 0u) == 0u) ? is_3_f : is_3_i;

        amb_scale_2397 = water_cb.Load<float>(140u);
        ripple_p       = water_cb.Load<float3>(368u);
        w_1884         = water_glob_cb.Load<float>(1884u);
        w_1912         = water_glob_cb.Load<float>(1912u);
        w_1940         = water_glob_cb.Load<float>(1940u);
    }

    // Pre-bind loop textures
    Texture2D<float4>      ripple_tex  = ResourceDescriptorHeap[rage_table_view_slot(t1, 11u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      cshad_tex   = ResourceDescriptorHeap[rage_table_view_slot(t0, 52u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      csm_tex     = ResourceDescriptorHeap[rage_table_view_slot(t1,  6u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      caustic_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 71u, RAGE_NULL_SRV_TEX2D)];
    Texture3D<float4>      gi_vol      = ResourceDescriptorHeap[rage_table_view_slot(t0, 64u, RAGE_NULL_SRV_TEX3D)];
    Texture2DArray<float4> sky_sh_tex  = ResourceDescriptorHeap[rage_table_view_slot(t0, 39u, RAGE_NULL_SRV_TEX2D_ARR)];

    // -----------------------------------------------------------------------
    // 6-Step Exponential Volumetric Raymarch Loop (uniform across all 64 threads)
    // -----------------------------------------------------------------------
    float3 inscatter = float3(0.0f, 0.0f, 0.0f);
    float3 trans     = float3(1.0f, 1.0f, 1.0f);
    float  mean_t    = front_z;

    bool  running      = vol_active;
    bool  exited_early = false;
    float exit_t0      = 0.0f;
    float exit_t1      = 0.0f;

    // Opaque scalar trip bound (always 6; table_base_bytes = slot*32 is never 0xFFFFFFFFu)
    // prevents amdxc64 from ignoring [loop] and 6x-unrolling the volumetric raymarch body.
    const int step_count = (g_rage_table_base_bytes.x == 0xFFFFFFFFu) ? 0 : 6;
    [loop]
    for (int step = 0; step < step_count; ++step)
    {
        float t_s0_raw = WaveReadLaneFirst(0.242499992f * (exp2(1.66666675f * float(step))     - 1.0f));
        float t_s1_raw = WaveReadLaneFirst(0.242499992f * (exp2(1.66666675f * float(step + 1)) - 1.0f));
        float t_s1     = (step == 5) ? ray_thick : min(t_s1_raw, ray_thick);
        float dt_step  = mad(-0.242499992f, exp2(1.66666675f * float(step)) - 1.0f, t_s1);
        float t_samp   = mad(dt_step, jitter, t_s0_raw);

        if (running)
        {
            bool done_tr = (trans.x == 0.0f && trans.y == 0.0f && trans.z == 0.0f);
            if (t_samp > ray_thick || done_tr)
            {
                running      = false;
                exited_early = true;
                exit_t0      = t_s0_raw;
                exit_t1      = t_s1_raw;
            }
        }

        if (running)
        {
            float3 pos_w = mad(t_samp, ray_dir, surf_pos);
            float  depth_below = max(0.0f, water_plane_z - pos_w.z);

            float d_atten = 1.0f;
            if (depth_atten_en != 0.0f)
            {
                d_atten = mad(min(1.0f, depth_atten_p.x * depth_below), depth_atten_p.y, 1.0f);
            }
            float d_mul = depth_atten_p.z * d_atten;

            float3 s0_step = scat_base * d_mul;
            float3 e0_step = ext_base  * d_mul;

            // Ripple / foam modulation (t1[11], L2539-L2630)
            float2 rip_uv = (pos_w.xy - ripple_p.xy) * ripple_p.z;
            float2 rip_ndc = mad(rip_uv, 2.0f, -1.0f);
            float  rip_edge = saturate(4.0f * min(1.0f - abs(rip_ndc.x), 1.0f - abs(rip_ndc.y)));
            float  rip_a = 0.0f, rip_h = 0.0f;
            if (rip_edge > 0.0f)
            {
                float2 rs = ripple_tex.SampleLevel(g_samp3, rip_uv, 0.0f).xy;
                rip_a = rs.x * rip_edge;
                rip_h = (3.1875f * rip_edge) * rs.y;
            }
            float rip_dn = depth_below - rip_h;
            float rip_t  = saturate(1.5f * ((rip_dn == 0.0f) ? 0.0f : (rip_dn * rcp(rip_h))));
            float foam_t = saturate((mad(-rip_t, rip_a, rip_a) + saturate(1.0f - depth_below) * foam_sq) * foam_blend);

            float3 s_step = lerp(s0_step, scat_foam, foam_t);
            float3 e_step = lerp(e0_step, ext_foam,  foam_t);
            float  s_max  = max(max(s_step.x, s_step.y), s_step.z);
            float  iso_t  = saturate(w_2744_x * s_max);
            float3 ph_mix = mad(iso_t * iso_t, hg_iso_val - hg3_rgb, hg3_rgb);

            // Cloud shadow + 4-cascade CSM shadow (L2639-L3028)
            float shadow_vis = 0.0f;
            if (csm_en)
            {
                float4 cs_r0 = csm_cb.Load<float4>(528u);
                float4 cs_r1 = csm_cb.Load<float4>(544u);
                float4 cs_r2 = csm_cb.Load<float4>(560u);
                float4 cam_tile = cam_cb.Load<float4>(208u);
                int c_tx = (int(asuint(cam_tile.w)) << 16) >> 16;
                int c_ty = int(asuint(cam_tile.w)) >> 16;
                float p_tx = trunc(pos_w.x * 0.03125f);
                float p_ty = trunc(pos_w.y * 0.03125f);
                float3 pos_rel = float3(
                    mad(32.0f, p_tx - float(c_tx), mad(-32.0f, p_tx, pos_w.x - cam_tile.x)),
                    mad(32.0f, p_ty - float(c_ty), mad(-32.0f, p_ty, pos_w.y - cam_tile.y)),
                    pos_w.z - cam_tile.z
                );

                float3 csh_p = float3(
                    mad(cs_r0.z, pos_rel.z, mad(cs_r0.y, pos_rel.y, cs_r0.x * pos_rel.x)) + cs_r0.w,
                    mad(cs_r1.z, pos_rel.z, mad(cs_r1.y, pos_rel.y, cs_r1.x * pos_rel.x)) + cs_r1.w,
                    mad(cs_r2.z, pos_rel.z, mad(cs_r2.y, pos_rel.y, cs_r2.x * pos_rel.x)) + cs_r2.w
                );
                float2 csh_ndc = mad(csh_p.xy, 2.0f, -1.0f);
                float3 csh_s = float3(0.0f, 0.0f, 0.0f);
                float  csh_e = 1.0f;
                if (abs(csh_ndc.x) <= 1.0f && abs(csh_ndc.y) <= 1.0f)
                {
                    csh_s = cshad_tex.SampleLevel(g_samp1, csh_p.xy, 1.0f).xyz;
                    csh_e = saturate(10.0f * (max(abs(csh_ndc.x), abs(csh_ndc.y)) - 0.899999976f));
                }
                float2 csh_lim = frox_cb.Load<float2>(580u);
                float  csh_od  = min(csh_s.z, max(0.0f, mad(csh_s.y, csh_p.z, -csh_s.x)));
                float  csh_v0  = saturate(exp2(-1.44269502f * csh_od) + csh_lim.y);
                float  cloud_v = mad(csh_lim.x - csh_v0, csh_e, csh_v0);

                float3 ls_r0 = csm_cb.Load<float3>(0u);
                float3 ls_r1 = csm_cb.Load<float3>(16u);
                float3 ls_r2 = csm_cb.Load<float3>(32u);
                float3 ls_p = float3(
                    mad(ls_r2.x, pos_rel.z, mad(ls_r1.x, pos_rel.y, ls_r0.x * pos_rel.x)),
                    mad(ls_r2.y, pos_rel.z, mad(ls_r1.y, pos_rel.y, ls_r0.y * pos_rel.x)),
                    mad(ls_r2.z, pos_rel.z, mad(ls_r1.z, pos_rel.y, ls_r0.z * pos_rel.x))
                );

                float3 c0 = mad(csm_cb.Load<float3>(144u), ls_p, csm_cb.Load<float3>(208u));
                float  m0 = eval_csm_bound(c0, csm_z_fade);
                uint   cmask = 8u;
                if (m0 < csm_half_guard)
                {
                    cmask = (env_cb.Load(1324u) == 0x3F800000u) ? 9u : 8u;
                }
                float3 c1 = mad(csm_cb.Load<float3>(160u), ls_p, csm_cb.Load<float3>(224u));
                float  m1 = eval_csm_bound(c1, csm_z_fade);
                if (m1 < csm_half_guard) cmask |= 2u;

                float3 c2 = mad(csm_cb.Load<float3>(176u), ls_p, csm_cb.Load<float3>(240u));
                float  m2 = eval_csm_bound(c2, csm_z_fade);
                if (m2 < csm_half_guard) cmask |= 4u;

                float3 c3 = mad(csm_cb.Load<float3>(192u), ls_p, csm_cb.Load<float3>(256u));
                float  m3 = eval_csm_bound(c3, csm_z_fade);

                uint cas = firstbitlow(cmask);
                float3 ch = c0;
                if (cas == 1u)      ch = c1;
                else if (cas == 2u) ch = c2;
                else if (cas == 3u) ch = c3;

                float2 csm_uv = float2(ch.x + 0.5f, (float(int(cas)) + 0.5f + ch.y) * 0.25f);
                float  far_fade = 0.0f;
                if (csm_far_blend)
                {
                    float m_min = min(1.0f, min(min(m0, m1), m2));
                    float m_eff = csm_use_3cas ? m_min : min(m_min, m3);
                    float ft_c  = saturate(mad(m_eff, 16.6666679f, -7.0f));
                    far_fade = ft_c * ft_c;
                }

                float csm_s = 1.0f;
                if (far_fade < 1.0f)
                {
                    float cas_f = float(int(cas));
                    float bias_k = (depth_below < (0.100000001f * cas_f)) ? (0.0500000007f * cas_f) : 0.0f;
                    float bias_s = csm_cb.Load<float>(((cas + 9u) << 4) + 8u);
                    csm_s = csm_tex.SampleCmpLevelZero(g_samp4, csm_uv, mad(-bias_k, bias_s, ch.z));
                }
                shadow_vis = cloud_v * mad(ss_shadow - csm_s, far_fade, csm_s);
            }

            // Underwater caustics (t0[71], L3028-L3132)
            float sun_path_d = depth_below * rcp(sun_z_clamp);
            float tot_dist   = cam_dist_0 + t_samp;
            float caust_fade = max(saturate(0.0399999991f * (tot_dist - 25.0f)), saturate(w_2744_y * s_max));
            float3 caustic_rgb = float3(1.0f, 1.0f, 1.0f);
            if (caust_fade < 1.0f)
            {
                float c_str = water_1888.z * sun_path_d;
                if (w_1912 > 0.0f)
                {
                    c_str += rcp(max(9.99999975e-05f, w_1912 * sun_path_d));
                }
                float c_mod = mad(caustic_w, c_str - 1.0f, 1.0f);
                if (c_mod > 0.0f)
                {
                    float2 c_xy  = pos_w.xy + caustic_jit + sun_dir_c.xy * sun_path_d;
                    float  c_mip = max(
                        log2(float(int(w_1940 * tot_dist) + 1)),
                        log2(mad(mad(500.0f, saturate(w_2744_y * s_max), 1.0f) * sun_path_d, water_1888.w, 1.0f))
                    );
                    float3 c_a = caustic_tex.SampleLevel(g_samp2, mad(water_1888.y, c_xy, caust_uv_a), c_mip).xyz;
                    float3 c_b = caustic_tex.SampleLevel(g_samp2, mad(water_1888.y, c_xy, caust_uv_b), c_mip).xyz;
                    float3 c_lerp = mad(c_b - c_a, caustic_f, c_a);
                    float  c_sat  = saturate(mad(caustic_w, caustic_w * (c_str - 1.0f), 1.0f));
                    float3 c_base = mad(-w_1884, c_lerp, 1.0f);
                    float3 c_val  = mad(c_base, c_sat, w_1884 * c_lerp);
                    caustic_rgb   = mad(mad(-c_base, c_sat, c_base), caust_fade, c_val);
                }
            }

            // Direct sun in-scattering attenuated by overhead water column (L3132-L3179)
            float3 sun_att = exp2((-1.44269502f * sun_path_d) * e_step);
            float3 direct_sc = ((sun_light * ph_mix) * shadow_vis) * caustic_rgb;
            direct_sc = float3(
                (direct_sc.x == 0.0f) ? 0.0f : (direct_sc.x * sun_att.x),
                (direct_sc.y == 0.0f) ? 0.0f : (direct_sc.y * sun_att.y),
                (direct_sc.z == 0.0f) ? 0.0f : (direct_sc.z * sun_att.z)
            );

            // Indirect ambient: 3D GI volume (near) + Sky SH (far) (L3180-L3293)
            float gi_d = t_samp + cam_proj_d;
            float gi_t = saturate(2.0f * (saturate(0.00390625f * gi_d) - 0.5f));
            float gi_ss = (gi_t * gi_t) * mad(-2.0f, gi_t, 3.0f);
            float3 amb_rad = float3(0.0f, 0.0f, 0.0f);

            if (gi_ss < 1.0f)
            {
                float  gi_exp = sky_cb.Load<float>(0u);
                float2 gi_zp  = frox_cb.Load<float2>(1024u);
                float  gi_w   = max(0.0f, (gi_zp.x == 0.0f) ? 0.0f : (gi_zp.x * log2(mad(gi_zp.y, gi_d, 1.0f))));
                float3 gi_s   = max(0.0f, gi_vol.SampleLevel(g_samp1, float3(uv, gi_w), 0.0f).xyz * 0.886227548f);
                amb_rad = (gi_s * (1.0f - gi_ss)) * gi_exp;
            }
            if (gi_ss > 0.0f && surf_pos.z >= water_plane_z)
            {
                float  sh_exp = sky_cb.Load<float>(8u);
                float3 sh_xf  = frox_cb.Load<float3>(1996u);
                float3 sh_s   = sky_sh_tex.SampleLevel(g_samp1, float3(mad(sh_xf.z, cam_pos_rel.xy, sh_xf.xy), 0.0f), 0.0f).xyz;
                float3 sh_att = exp2((-1.44269502f * depth_below) * e_step);
                amb_rad = mad((sh_s * (0.886227548f * gi_ss)) * sh_exp, sh_att, amb_rad);
            }

            // Integrate Beer-Lambert step (L3293-L3363)
            float3 total_L = mad(amb_scale_2397, amb_rad * 0.318309873f, direct_sc);
            float3 step_tr = exp2((-1.44269502f * dt_step) * e_step);
            float3 safe_e  = max(9.99999997e-07f, e_step);
            float3 step_sc = float3(
                (s_step.x == 0.0f) ? 0.0f : (((s_step.x * (1.0f - step_tr.x)) * total_L.x) * rcp(safe_e.x)),
                ((s_step.y * total_L.y) == 0.0f) ? 0.0f : (((s_step.y * total_L.y) * (1.0f - step_tr.y)) * rcp(safe_e.y)),
                ((s_step.z * total_L.z) == 0.0f) ? 0.0f : (((s_step.z * total_L.z) * (1.0f - step_tr.z)) * rcp(safe_e.z))
            );

            inscatter = mad(step_sc, trans, inscatter);
            trans = float3(
                (trans.x == 0.0f) ? 0.0f : (step_tr.x * trans.x),
                (trans.y == 0.0f) ? 0.0f : (step_tr.y * trans.y),
                (trans.z == 0.0f) ? 0.0f : (step_tr.z * trans.z)
            );
            float tr_pow4 = (trans.x * trans.x) * (trans.x * trans.x);
            mean_t = mad(tr_pow4, t_samp - mean_t, mean_t);
        }

        // Reduction 2 (L3364-L3524): Write froxel slices for active step
        Group64Avg step_avg = group64_avg_scatter_trans(gidx, running, inscatter, trans);
        if (running && is_max_writer)
        {
            int sl_lo = WaveReadLaneFirst(water_dist_to_slice(t_s0_raw, inv_fmax_d, frox_sb.x, frox_sb.y));
            int sl_hi = min(67, WaveReadLaneFirst(water_dist_to_slice(t_s1_raw, inv_fmax_d, frox_sb.x, frox_sb.y)) + 1);
            if (sl_lo <= sl_hi)
            {
                [loop]
                for (int sl = sl_lo; sl <= sl_hi; ++sl)
                {
                    out_frox_sc[uint3(frox_x, frox_y, uint(sl))] = float4(step_avg.scatter, 0.0f);
                    out_frox_tr[uint3(frox_x, frox_y, uint(sl))] = float4(step_avg.trans,   0.0f);
                }
            }
        }
    }

    // Reduction 3 (L3544-L3727): Write froxel slices for lanes that broke out early
    Group64Avg early_avg = group64_avg_scatter_trans(gidx, exited_early, inscatter, trans);
    if (exited_early && is_max_writer)
    {
        int sl_lo = water_dist_to_slice(exit_t0, inv_fmax_d, frox_sb.x, frox_sb.y);
        int sl_hi = min(67, water_dist_to_slice(exit_t1, inv_fmax_d, frox_sb.x, frox_sb.y) + 1);
        if (sl_lo <= sl_hi)
        {
            [loop]
            for (int sl = sl_lo; sl <= sl_hi; ++sl)
            {
                out_frox_sc[uint3(frox_x, frox_y, uint(sl))] = float4(early_avg.scatter, 0.0f);
                out_frox_tr[uint3(frox_x, frox_y, uint(sl))] = float4(early_avg.trans,   0.0f);
            }
        }
    }

    // Add pre-integrated water contribution (t1[10], s5) (L3728-L3768)
    if (vol_active)
    {
        Texture2D<float4> add_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 10u, RAGE_NULL_SRV_TEX2D)];
        float3 add_c = add_tex.SampleLevel(g_samp5, uv, 0.0f).xyz;
        float  sky_exp0 = sky_cb.Load<float>(0u);
        inscatter = mad(sky_exp0, add_c, inscatter);
    }

    // Reduction 4 (L3769-L3945): Fill froxel tail from back_z to tile HiZ depth (t1[13])
    Group64Avg tail_avg = group64_avg_scatter_trans(gidx, vol_active, inscatter, trans);
    if (is_max_writer)
    {
        Texture2D<float4> hiz_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 13u, RAGE_NULL_SRV_TEX2D)];
        float hiz_d = hiz_tex.Load(int3(px >> 3, py >> 3, 0)).x;
        int sl_lo = water_dist_to_slice(back_z, inv_fmax_d, frox_sb.x, frox_sb.y);
        int sl_hi = min(67, water_dist_to_slice(hiz_d, inv_fmax_d, frox_sb.x, frox_sb.y) + 1);
        if (sl_lo <= sl_hi)
        {
            [loop]
            for (int sl = sl_lo; sl <= sl_hi; ++sl)
            {
                out_frox_sc[uint3(frox_x, frox_y, uint(sl))] = float4(tail_avg.scatter, 0.0f);
                out_frox_tr[uint3(frox_x, frox_y, uint(sl))] = float4(tail_avg.trans,   0.0f);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Final 4 Output UAV Writes (t1[20], t1[19], t1[15], t1[18], L3945-L4005)
    // -----------------------------------------------------------------------
    if (lane_alive)
    {
        float3 out_sc = vol_active ? inscatter : float3(0.0f, 0.0f, 0.0f);
        float3 out_tr = vol_active ? trans     : float3(1.0f, 1.0f, 1.0f);
        float  out_mt = vol_active ? mean_t    : front_z;

        if (max(s4_x, back_d_raw) == 0.0f)
        {
            out_tr = float3(0.0f, 0.0f, 0.0f);
        }

        float exp_out = sky_cb.Load<float>(4u);
        RWTexture2D<float4> uav20 = ResourceDescriptorHeap[rage_table_view_slot(t1, 20u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<float4> uav19 = ResourceDescriptorHeap[rage_table_view_slot(t1, 19u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<float4> uav15 = ResourceDescriptorHeap[rage_table_view_slot(t1, 15u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<float4> uav18 = ResourceDescriptorHeap[rage_table_view_slot(t1, 18u, RAGE_NULL_UAV_TEX2D)];

        uav20[uint2(px, py)] = float4(out_sc * exp_out, 0.0f);
        uav19[uint2(px, py)] = float4(out_tr, 1.0f);
        uav15[uint2(px, py)] = float4(out_mt, 0.0f, 0.0f, 0.0f);
        uav18[uint2(px, py)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
    }
}
