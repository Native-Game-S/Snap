// Clean-room HLSL rewrite (v6) of scattering_transmittance_system:CS_GeneratePrecisionVolume_d875b50a_Wrapped
// Key: 9c4131ec6bcfdb53357c68585a6b4429
// Route A ABI: b0 (4 dwords), static samplers s0..s4, 0 bridge slots, wave-agnostic.
// Key v6 optimizations over Oracle (96 VGPR / 92 SGPR / 512 B LDS / 83,748 B ISA / 15,000 inst):
//   - Mathematically-exact 8-corner bounding fast path: computes 2 sqrts (alt_min/alt_max), 1 height-fog eval,
//     4 ground-fog evals (at min(p0.z, p1.z)), and skips cloud-coverage sampling completely when slice is outside
//     the cloud altitude shell (eliminating 8x sqrt + 8x height-fog + 8x cloud branches for >95% of ground slices)
//   - Per-lane firstbitlow local-fog iteration across [2,2,8] (parallel across all 8 Z slices, zero cross-Z
//     WaveActiveBitOr serialization) + z0>=eff_far early-out + prev_z_cell caching (cuts redundant 3D mask loads)
//   - Hoists tile-Z, clustered-light, local-fog, and precipitation CBV/texture invariants out of sub=0..3 (-4x tex_tz)
//   - Zero-precipitation scalar fast-skip (skips 4x tex_precip samples/thread in dry scenes)
//   - Recurrence exp2 for sub=0..3 (3 exp2/thread vs 12) + 16 B LDS / 1 barrier (vs Oracle 512 B / 3 barriers)

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0); // 3D cloud-warp noise + 2D precip map
SamplerState g_samp1 : register(s1, space0); // 3D cloud coverage map
SamplerState g_samp2 : register(s2, space0); // 2D ground-fog height/density map
SamplerState g_samp3 : register(s3, space0); // 3D cloud detail noise
SamplerState g_samp4 : register(s4, space0); // 2D terrain height map

groupshared float gs_tile_depth[4];

inline float safe_mul_zero(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

inline float med3_nan_safe(float a, float b, float c)
{
    float mn  = min(a, b);
    float mx  = max(a, b);
    float mid = max(mn, min(mx, c));
    float low = min(mn, c);
    bool any_nan = ((asuint(a) & 0x7FFFFFFFu) > 0x7F800000u) ||
                   ((asuint(b) & 0x7FFFFFFFu) > 0x7F800000u) ||
                   ((asuint(c) & 0x7FFFFFFFu) > 0x7F800000u);
    return any_nan ? low : mid;
}

inline float3 eval_frustum_ray(float3 vx, float3 vy, float3 vz, float nx, float ny)
{
    return float3(
        mad(vx.x, nx, vx.y * ny) + vx.z,
        mad(vy.x, nx, vy.y * ny) + vy.z,
        mad(vz.x, nx, vz.y * ny) + vz.z
    );
}

inline float eval_height_fog_density(float alt, float3 hf0, float3 hf1)
{
    float t0 = saturate(mad(-(alt - hf0.x), hf0.y, 1.0f));
    float t1 = saturate(mad(-(alt - hf1.x), hf1.y, 1.0f));
    return mad(hf1.z, (t1 * t1) * t1, hf0.z * ((t0 * t0) * t0));
}

inline float eval_cloud_layer_prec(
    RageCBV scat_cb,
    uint    base_reg,
    float4  lyr_edge,
    float   cov,
    float   cloud_z_mid,
    float2  n0,
    float2  n1)
{
    const uint base_off = base_reg * 16u;
    float4 r0  = scat_cb.Load<float4>(base_off +  0u);
    float4 r1  = scat_cb.Load<float4>(base_off + 16u);
    float4 r2  = scat_cb.Load<float4>(base_off + 32u);
    float4 r3  = scat_cb.Load<float4>(base_off + 48u);
    float4 r4  = scat_cb.Load<float4>(base_off + 64u);
    float  r6x = scat_cb.Load<float> (base_off + 96u);

    float h_t    = saturate(mad(cloud_z_mid, r2.w, r2.z));
    float w0     = mad(r1.x - r0.x, h_t, r0.x);
    float w1     = mad(r1.y - r0.y, h_t, r0.y);
    float w3     = mad(r1.w - r0.w, h_t, r0.w);
    float c0     = mad(r4.x, n0.y, r3.x * n0.x);
    float c1     = mad(r4.y, n1.y, r3.y * n1.x);
    float base_v = mad(r4.w - r3.w, cov, r3.w);
    float n_sum  = mad(c0, w0, mad(c1, w1, base_v));
    float d_raw  = max(0.0f, (w3 * saturate(r2.x * cov)) * n_sum);
    float d_sc   = r6x * d_raw;
    float edge_t = saturate(mad(abs(mad(-d_raw, r6x, cov)), lyr_edge.y, lyr_edge.x));
    float edge_m = mad(lyr_edge.w - lyr_edge.z, edge_t, lyr_edge.z);
    return max(0.0f, edge_m * d_sc);
}

inline float eval_local_fog_point(
    float3 lp,
    float4 taper,
    float  k_safe,
    float  inv_2k,
    bool   is_box,
    float3 falloff,
    float3 exp_pow,
    float  dens_scale,
    float3 vol_col)
{
    float b    = mad(-taper.z, lp.y, mad(taper.y, lp.z, 1.0f));
    float disc = sqrt(mad(4.0f * lp.y, k_safe, b * b));
    float num  = disc - b;
    float uy   = (num == 0.0f || inv_2k == 0.0f) ? 0.0f : (num * inv_2k);

    float uz_d = rcp(mad(uy, taper.z, 1.0f));
    float uz   = safe_mul_zero(lp.z, uz_d);

    float ux_d = rcp(mad(uz, taper.x, mad(uy, taper.w, 1.0f)));
    float ux   = safe_mul_zero(lp.x, ux_d);

    float3 u;
    if (is_box)
    {
        u = abs(float3(ux, uy, uz));
    }
    else
    {
        float len_u = sqrt(mad(ux, ux, mad(uz, uz, uy * uy)));
        u = float3(len_u, len_u, len_u);
    }

    float3 t = saturate(mad(falloff, -u, falloff));
    float3 f = saturate(exp2(log2(t) * exp_pow));
    float atten = (((0.00392156886f * f.x) * f.y) * f.z) * dens_scale;
    float3 rgb  = atten * vol_col;
    return max(max(rgb.x, rgb.y), rgb.z);
}

inline float2 intersect_planet_sphere(float3 rd, float3 oc, float c)
{
    float a = dot(rd, rd);
    float b = 2.0f * dot(oc, rd);
    float disc = mad(b, b, -(4.0f * a * c));
    if (a != 0.0f && !(0.0f > disc))
    {
        float s = sqrt(disc);
        float inv2a = rcp(a + a);
        return float2((-b - s) * inv2a, (s - b) * inv2a);
    }
    return float2(-1.0f, -1.0f);
}

[numthreads(2, 2, 8)]
void CS_GeneratePrecisionVolume(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint px = (gid.x << 1) + gtid.x;
    const uint py = (gid.y << 1) + gtid.y;
    const uint slice_base = ((gid.z << 3) + gtid.z) << 2;
    const uint lds_idx = (gtid.x << 1) | gtid.y;

    if (gtid.z == 0u)
    {
        Texture2D<float4> depth_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 1u, RAGE_NULL_SRV_TEX2D)];
        gs_tile_depth[lds_idx] = depth_tex.Load(int3(px, py, 0)).x;
    }
    GroupMemoryBarrierWithGroupSync();
    const float max_depth = gs_tile_depth[lds_idx];

    ByteAddressBuffer view_cb  = rage_raw_srv(t1, 0u);
    ByteAddressBuffer world_cb = rage_raw_srv(t0, 8u);
    RageCBV           scat_cb  = rage_cbv(t0, 101u);
    RageCBV           cam_cb   = rage_cbv(t1, 7u);

    const float3 vx        = view_cb.Load<float3>(16u);
    const float3 vy        = view_cb.Load<float3>(28u);
    const float3 vz        = view_cb.Load<float3>(40u);
    const float  cam_far   = view_cb.Load<float>(52u);
    const float2 full_dim  = view_cb.Load<float2>(68u);
    const float3 cam_pos   = -cam_cb.Load<float3>(12u * 16u);
    const float2 planet_xy = world_cb.Load<float2>(600u);

    const float3 cb156       = scat_cb.Load<float3>(156u * 16u);
    const float2 inv_res     = cb156.xy;
    const float  slice_exp_k = scat_cb.Load<float>(155u * 16u + 12u) * cb156.z;
    const uint2  cb157_u     = scat_cb.Load2(157u * 16u);
    const float  slice_scale = asfloat(cb157_u.x);
    const uint   feat_flags  = cb157_u.y;
    const float  r_planet    = scat_cb.Load<float>(145u * 16u + 8u);
    const float3 cb62        = scat_cb.Load<float3>(62u * 16u);

    const float3 d_ray_x  = float3(vx.x, vy.x, vz.x) * (2.0f * inv_res.x);
    const float3 d_ray_y  = float3(vx.y, vy.y, vz.y) * (-2.0f * inv_res.y);
    const float3 d_ray_xy = d_ray_x + d_ray_y;
    const float3 d_ray_hc = 0.5f * d_ray_xy;

    const float2 uv_c   = (float2(float(px), float(py)) + 0.5f) * inv_res;
    const float3 ray_00 = eval_frustum_ray(
        vx, vy, vz,
        mad(float(px) * 2.0f, inv_res.x, -1.0f),
        mad(-(float(py) * 2.0f), inv_res.y, 1.0f)
    );
    const float3 ray_11 = ray_00 + d_ray_xy;
    const float3 ray_c  = ray_00 + d_ray_hc;

    // Runtime-invariant loop limits prevent AMD LLVM from blowing ISA to 85 KB.
    const bool  rt_true   = (t0 != 0xFFFFFFFFu);
    const uint  sub_limit = rt_true ? 4u : 0u;
    const float fog_slim  = rt_true ? 1.0f : -1.0f;
    const uint  box_n8    = rt_true ? 8u : 0u;
    const uint  ray_n4    = rt_true ? 4u : 0u;

    RWTexture3D<float4> uav_prec_vol = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TEX3D)];

    // Fast path: if even slice_base is strictly beyond max_depth for all lanes in the wave, write 4 zeros and exit.
    const float e_step = exp2(slice_exp_k);
    const float e_half = exp2(0.5f * slice_exp_k);
    float e_pow = exp2(slice_exp_k * float(slice_base));
    if (WaveActiveAllTrue(safe_mul_zero(slice_scale, e_pow - 1.0f) > max_depth))
    {
        [unroll]
        for (uint z = 0u; z < 4u; ++z)
            uav_prec_vol[uint3(px, py, slice_base + z)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
        return;
    }

    // Hoist sub-loop invariants (4x fewer CBV/tile-Z loads per thread)
    const float2 cb33         = scat_cb.Load<float2>(33u * 16u);
    const float2 cb34         = scat_cb.Load<float2>(34u * 16u);
    const float  cb63x        = scat_cb.Load<float>(63u * 16u);
    const float  inv_gnd_fall = rcp(scat_cb.Load<float>(167u * 16u + 12u) + 1.0e-7f);
    const float3 cb66         = scat_cb.Load<float3>(66u * 16u);
    const float3 cb67         = scat_cb.Load<float3>(67u * 16u);
    const float4 cb123        = scat_cb.Load<float4>(123u * 16u);
    const float2 cb164        = scat_cb.Load<float2>(164u * 16u);
    const float  p_mul_s      = scat_cb.Load<float>(169u * 16u + 12u);

    const bool fast_mono = (cb66.y >= 0.0f && cb67.y >= 0.0f && cb66.z >= 0.0f && cb67.z >= 0.0f) &&
                           (inv_gnd_fall >= 0.0f) && (cb62.z > 0.0f);

    // Clustered light per-pixel invariants (hoisted out of sub=0..3)
    float max_lz     = 0.0f;
    float inv_max_lz = 0.0f;
    float inv_eff_lz = 0.0f;
    uint  cl_z_cnt   = 0u;
    uint  cl_cell_xy = 0u;
    uint  cl_tx      = 0xFFFFFFFFu;
    uint  cl_ty      = 0xFFFFFFFFu;
    float cl_tile_z  = 0.0f;
    if ((feat_flags & 1u) != 0u)
    {
        Buffer<float4>    buf_slice = ResourceDescriptorHeap[rage_table_view_slot(t0, 3u, RAGE_NULL_SRV_TYPED_BUF)];
        ByteAddressBuffer env_cb    = rage_raw_srv(t0, 9u);
        Texture2D<float4> tex_tz    = ResourceDescriptorHeap[rage_table_view_slot(t0, 54u, RAGE_NULL_SRV_TEX2D)];

        max_lz     = f16tof32(asuint(buf_slice[1024].x));
        inv_max_lz = rcp(max_lz);
        uint3 cl_cfg = env_cb.Load3(1296u);
        cl_tx      = uint(full_dim.x * uv_c.x) / cl_cfg.z;
        cl_ty      = uint(full_dim.y * uv_c.y) / cl_cfg.z;
        cl_tile_z  = tex_tz.Load(int3(cl_tx, cl_ty, 0)).y;
        float eff_lz = med3_nan_safe(cl_tile_z, cam_far, max_lz);
        inv_eff_lz = rcp(eff_lz);
        cl_z_cnt   = cl_cfg.y;
        cl_cell_xy = (cl_tx * cl_cfg.y * cl_cfg.x) + (cl_ty * cl_cfg.y);
    }

    // Local fog per-pixel invariants (hoisted out of sub=0..3)
    uint  fog_fx  = 0u;
    uint  fog_fy  = 0u;
    float fog_z0  = 0.0f;
    float eff_far = 0.0f;
    float inv_fsp = 0.0f;
    if ((feat_flags & 2u) != 0u)
    {
        RageCBV fog_cb = rage_cbv(t0, 100u);
        float2 f_scale = fog_cb.Load<float2>(8u);
        float2 f_zrng  = fog_cb.Load<float2>(16u);
        fog_fx  = uint(f_scale.x * uv_c.x);
        fog_fy  = uint(f_scale.y * uv_c.y);
        fog_z0  = f_zrng.x;
        float tile_z_f;
        if (fog_fx == cl_tx && fog_fy == cl_ty)
        {
            tile_z_f = cl_tile_z;
        }
        else
        {
            Texture2D<float4> tex_tz = ResourceDescriptorHeap[rage_table_view_slot(t0, 54u, RAGE_NULL_SRV_TEX2D)];
            tile_z_f = tex_tz.Load(int3(fog_fx, fog_fy, 0)).y;
        }
        eff_far = med3_nan_safe(tile_z_f, cam_far, f_zrng.y);
        inv_fsp = rcp(eff_far - fog_z0);
    }

    float min_d_gfog   = asfloat(0x7F7FFFFFu);
    float min_d_hfog   = asfloat(0x7F7FFFFFu);
    float min_d_precip = asfloat(0x7F7FFFFFu);
    float min_d_cloud  = asfloat(0x7F7FFFFFu);
    // bit0=any_valid, bit1=has_cloud, bit2=has_precip, bit3=has_hfog, bit4=has_gfog
    uint  hit_flags    = 0u;

    [loop]
    for (uint sub = 0u; sub < sub_limit; ++sub)
    {
        const uint  slice  = slice_base + sub;
        const float e0     = e_pow - 1.0f;
        const float e_mid  = e_pow * e_half - 1.0f;
        const float e_next = e_pow * e_step;
        const float e1     = e_next - 1.0f;
        e_pow = e_next;

        const float z0 = safe_mul_zero(slice_scale, e0);

        float prec_out = 0.0f;

        if (z0 <= max_depth)
        {
            hit_flags |= 1u;

            const float z_mid = safe_mul_zero(slice_scale, e_mid);
            const float z1    = safe_mul_zero(slice_scale, e1);
            const float dz_sl = safe_mul_zero(slice_scale, e1 - e0);

            const float3 p0    = mad(z0,    ray_00, cam_pos);
            const float3 p_mid = mad(z_mid, ray_c,  cam_pos);
            const float3 p1    = mad(z1,    ray_11, cam_pos);

            const float3 pm_rel = float3(p_mid.xy - planet_xy, p_mid.z + r_planet);
            const float  alt_mid = sqrt(dot(pm_rel, pm_rel)) - r_planet;
            const float  cloud_z_mid = saturate((alt_mid - cb62.x) * cb62.z);

            const float warp_amp = cb123.w * saturate(mad(z_mid, cb164.x, cb164.y));
            float2 warp = float2(0.0f, 0.0f);
            if (warp_amp > 0.0f)
            {
                Texture3D<float4> tex_warp = ResourceDescriptorHeap[rage_table_view_slot(t0, 24u, RAGE_NULL_SRV_TEX3D)];
                float3 cb127  = scat_cb.Load<float3>(127u * 16u);
                float  cb165z = scat_cb.Load<float> (165u * 16u + 8u);
                float2 wn = tex_warp.SampleLevel(g_samp0, mad(cb165z, p_mid, cb127), 1.0f).xy;
                warp = (wn - 0.5f) * warp_amp;
            }

            // Issue all 4 XY ground-fog samples in one parallel burst
            Texture2D<float4> tex_gnd_fog = ResourceDescriptorHeap[rage_table_view_slot(t0, 25u, RAGE_NULL_SRV_TEX2D)];
            const float2 g_u = mad(cb33.x, float2(p0.x, p1.x) + warp.x, cb34.x);
            const float2 g_v = mad(float2(p0.y, p1.y) + warp.y, -cb33.y, 1.0f - cb34.y);
            float2 g00 = tex_gnd_fog.SampleLevel(g_samp2, float2(g_u.x, g_v.x), 0.0f).xz;
            float2 g10 = tex_gnd_fog.SampleLevel(g_samp2, float2(g_u.y, g_v.x), 0.0f).xz;
            float2 g01 = tex_gnd_fog.SampleLevel(g_samp2, float2(g_u.x, g_v.y), 0.0f).xz;
            float2 g11 = tex_gnd_fog.SampleLevel(g_samp2, float2(g_u.y, g_v.y), 0.0f).xz;

            // Precompute squared axis deltas (only 2 values each for X, Y, Z)
            const float dx0 = p0.x - planet_xy.x;
            const float dx1 = p1.x - planet_xy.x;
            const float dy0 = p0.y - planet_xy.y;
            const float dy1 = p1.y - planet_xy.y;
            const float dz0 = p0.z + r_planet;
            const float dz1 = p1.z + r_planet;
            const float dx0_2 = dx0 * dx0;
            const float dx1_2 = dx1 * dx1;
            const float dy0_2 = dy0 * dy0;
            const float dy1_2 = dy1 * dy1;
            const float dz0_2 = dz0 * dz0;
            const float dz1_2 = dz1 * dz1;

            float4 cloud_cov = float4(0.0f, 0.0f, 0.0f, 0.0f);
            float  hfog_v    = 0.0f;
            float  gfog_v    = 0.0f;

            if (fast_mono)
            {
                const float alt_min = sqrt(min(dx0_2, dx1_2) + min(dy0_2, dy1_2) + min(dz0_2, dz1_2)) - r_planet;
                const float alt_max = sqrt(max(dx0_2, dx1_2) + max(dy0_2, dy1_2) + max(dz0_2, dz1_2)) - r_planet;

                if (cb66.z > 0.0f || cb67.z > 0.0f)
                {
                    hfog_v = eval_height_fog_density(alt_min, cb66, cb67);
                }

                const float base_gh = -min(p0.z, p1.z) - warp.x;
                float gv00 = saturate(safe_mul_zero(base_gh + g00.x, inv_gnd_fall)) * g00.y;
                float gv10 = saturate(safe_mul_zero(base_gh + g10.x, inv_gnd_fall)) * g10.y;
                float gv01 = saturate(safe_mul_zero(base_gh + g01.x, inv_gnd_fall)) * g01.y;
                float gv11 = saturate(safe_mul_zero(base_gh + g11.x, inv_gnd_fall)) * g11.y;
                gfog_v = max(max(gv00, gv10), max(gv01, gv11));

                // Skip all 8 cloud samples unless slice actually overlaps cloud altitude band
                if (alt_max > cb62.x && (alt_min - cb62.x) * cb62.z < 1.0f)
                {
                    Texture3D<float4> tex_cloud_cov = ResourceDescriptorHeap[rage_table_view_slot(t0, 26u, RAGE_NULL_SRV_TEX3D)];
                    const float2 cu_xy = mad(cb63x, float2(p0.x, p1.x), 0.5f);
                    const float2 cv_xy = mad(cb63x, float2(p0.y, p1.y), 0.5f);
                    [loop]
                    for (uint c = 0u; c < box_n8; ++c)
                    {
                        uint  ix  = c & 1u;
                        uint  iy  = (c >> 1) & 1u;
                        uint  iz  = c >> 2;
                        float r2  = ((ix != 0u) ? dx1_2 : dx0_2) +
                                    ((iy != 0u) ? dy1_2 : dy0_2) +
                                    ((iz != 0u) ? dz1_2 : dz0_2);
                        float cz  = saturate((sqrt(r2) - r_planet - cb62.x) * cb62.z);
                        if (cz > 0.0f && cz < 1.0f)
                        {
                            float cu = (ix != 0u) ? cu_xy.y : cu_xy.x;
                            float cv = (iy != 0u) ? cv_xy.y : cv_xy.x;
                            cloud_cov = max(cloud_cov, tex_cloud_cov.SampleLevel(g_samp1, float3(cu, cv, cz), 0.0f));
                        }
                    }
                }
            }
            else
            {
                Texture3D<float4> tex_cloud_cov = ResourceDescriptorHeap[rage_table_view_slot(t0, 26u, RAGE_NULL_SRV_TEX3D)];
                [loop]
                for (uint c = 0u; c < box_n8; ++c)
                {
                    uint  ix   = c & 1u;
                    uint  iy   = (c >> 1) & 1u;
                    uint  iz   = c >> 2;
                    float cx   = (ix != 0u) ? p1.x : p0.x;
                    float cy   = (iy != 0u) ? p1.y : p0.y;
                    float cz_w = (iz != 0u) ? p1.z : p0.z;
                    float r2   = ((ix != 0u) ? dx1_2 : dx0_2) +
                                 ((iy != 0u) ? dy1_2 : dy0_2) +
                                 ((iz != 0u) ? dz1_2 : dz0_2);
                    float alt  = sqrt(r2) - r_planet;
                    float cz   = saturate((alt - cb62.x) * cb62.z);
                    if (cz > 0.0f && cz < 1.0f)
                    {
                        cloud_cov = max(cloud_cov, tex_cloud_cov.SampleLevel(
                            g_samp1, float3(mad(cb63x, cx, 0.5f), mad(cb63x, cy, 0.5f), cz), 0.0f));
                    }
                    hfog_v = max(hfog_v, eval_height_fog_density(alt, cb66, cb67));
                    float2 gf_s = (iy == 0u) ? ((ix == 0u) ? g00 : g10) : ((ix == 0u) ? g01 : g11);
                    gfog_v = max(gfog_v, saturate(safe_mul_zero((-cz_w - warp.x) + gf_s.x, inv_gnd_fall)) * gf_s.y);
                }
            }

            // 1) Volumetric cloud density (4 layers)
            float cloud_d = 0.0f;
            if (any(cloud_cov > 0.0f))
            {
                Texture3D<float4> tex_detail = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u, RAGE_NULL_SRV_TEX3D)];
                float3 cb124  = scat_cb.Load<float3>(124u * 16u);
                float4 cb149  = scat_cb.Load<float4>(149u * 16u);
                float2 n_freq = scat_cb.Load<float2>(150u * 16u);
                float2 n0 = mad(tex_detail.SampleLevel(g_samp3, mad(n_freq.x, p_mid, cb123.xyz), 0.0f).xy, 2.0f, -1.0f);
                float2 n1 = mad(tex_detail.SampleLevel(g_samp3, mad(n_freq.y, p_mid, cb124),     0.0f).xy, 2.0f, -1.0f);

                if (cloud_cov.x > 0.0f) cloud_d = max(cloud_d, eval_cloud_layer_prec(scat_cb, 186u, cb149, cloud_cov.x, cloud_z_mid, n0, n1));
                if (cloud_cov.y > 0.0f) cloud_d = max(cloud_d, eval_cloud_layer_prec(scat_cb, 193u, cb149, cloud_cov.y, cloud_z_mid, n0, n1));
                if (cloud_cov.z > 0.0f) cloud_d = max(cloud_d, eval_cloud_layer_prec(scat_cb, 200u, cb149, cloud_cov.z, cloud_z_mid, n0, n1));
                if (cloud_cov.w > 0.0f) cloud_d = max(cloud_d, eval_cloud_layer_prec(scat_cb, 207u, cb149, cloud_cov.w, cloud_z_mid, n0, n1));
            }

            if (cloud_d > 0.0f)
            {
                hit_flags  |= 2u;
                min_d_cloud = min(min_d_cloud, z0);
            }
            if ((feat_flags & 4u) != 0u)
            {
                float c_sc = scat_cb.Load<float>(158u * 16u + 4u);
                float c_wt = scat_cb.Load<float>(159u * 16u + 4u);
                prec_out = max(0.0f, c_wt * saturate(c_sc * cloud_d));
            }

            // 2) Height fog
            if (hfog_v > 0.0f)
            {
                hit_flags |= 8u;
                min_d_hfog = min(min_d_hfog, z0);
            }
            if ((feat_flags & 32u) != 0u)
            {
                float3 cb50  = scat_cb.Load<float3>(50u * 16u);
                float  h_sc  = max(max(cb50.x, cb50.y), cb50.z);
                float  z_fd  = saturate(0.005f * z_mid);
                float  h_ef  = mad(h_sc, hfog_v, -(h_sc * hfog_v * z_fd));
                float  w_in  = scat_cb.Load<float>(158u * 16u + 12u);
                float  w_out = scat_cb.Load<float>(159u * 16u + 12u);
                prec_out = max(prec_out, w_out * saturate(h_ef * w_in));
            }

            // 3) Precipitation / weather (scalar fast-skip when p_mul == 0 in dry weather)
            if (p_mul_s != 0.0f)
            {
                Texture2D<float4> tex_precip = ResourceDescriptorHeap[rage_table_view_slot(t0, 32u, RAGE_NULL_SRV_TEX2D)];
                float2 cb132zw = scat_cb.Load<float2>(132u * 16u + 8u);
                float  alt_t   = saturate(((-alt_mid) == 0.0f) ? 1.0f : mad(-alt_mid, rcp(cb62.x), 1.0f));
                float2 p_uv    = mad(mad(cb132zw, alt_t, p_mid.xy), cb63x, 0.5f);
                float  p_raw   = tex_precip.SampleLevel(g_samp0, p_uv, 0.0f).x;

                float precip_v = 0.0f;
                if (p_raw != 0.0f)
                {
                    float p_cut = scat_cb.Load<float>(131u * 16u + 12u) - 0.05f;
                    float p_alt = saturate(mad(20.0f, -(cloud_z_mid - p_cut), 1.0f));
                    precip_v = p_mul_s * (p_alt * p_raw);
                }
                float2 cb171 = scat_cb.Load<float2>(171u * 16u);
                if (cb171.x > 0.0f && precip_v > 0.0f)
                {
                    float2 t_sc = world_cb.Load<float2>(148u);
                    float2 t_bi = world_cb.Load<float2>(160u);
                    float2 t_uv = mad(t_sc, p_mid.xy, t_bi);
                    float  ew   = saturate(-4.0f * (max(abs(t_uv.x - 0.5f), abs(t_uv.y - 0.5f)) - 0.5f));
                    if (ew > 0.0f)
                    {
                        Texture2D<float4> tex_terr = ResourceDescriptorHeap[rage_table_view_slot(t0, 90u, RAGE_NULL_SRV_TEX2D)];
                        float th = tex_terr.SampleLevel(g_samp4, t_uv, 0.0f).x;
                        float dz = -(p_mid.z - th);
                        float hw = saturate((dz == 0.0f) ? 1.0f : mad(dz, rcp(cb171.x), 1.0f));
                        precip_v = mad(cb171.y, (0.25f * precip_v * ew) * hw, precip_v);
                    }
                }
                if (precip_v > 0.0f)
                {
                    hit_flags   |= 4u;
                    min_d_precip = min(min_d_precip, z0);
                    if ((feat_flags & 16u) != 0u)
                    {
                        prec_out = max(prec_out, precip_v);
                    }
                }
            }

            // 4) Ground fog
            if (gfog_v > 0.0f)
            {
                hit_flags |= 16u;
                min_d_gfog = min(min_d_gfog, z0);
            }
            if ((feat_flags & 8u) != 0u)
            {
                float2 cb31 = scat_cb.Load<float2>(31u * 16u);
                float gnd_boost_t = saturate(mad(z_mid, cb31.x, cb31.y));
                float g_mul = (gnd_boost_t > 0.0f) ? 5.0f : 1.0f;
                float g_in  = scat_cb.Load<float>(158u * 16u + 8u);
                float g_out = scat_cb.Load<float>(159u * 16u + 8u);
                prec_out = max(prec_out, g_out * saturate((gfog_v * g_mul) * g_in));
            }

            // 5) Clustered local lights check (invariants hoisted outside sub loop)
            if ((feat_flags & 1u) != 0u)
            {
                Buffer<float4> buf_slice = ResourceDescriptorHeap[rage_table_view_slot(t0, 3u, RAGE_NULL_SRV_TYPED_BUF)];
                uint  s_idx = min(uint(1024.0f * saturate(safe_mul_zero(z_mid, inv_max_lz))), 1023u);
                uint2 w_rng = asuint(buf_slice[s_idx].xy) >> 5;
                bool  has_l = false;
                if (w_rng.x <= w_rng.y)
                {
                    Buffer<float4> buf_lm = ResourceDescriptorHeap[rage_table_view_slot(t0, 14u, RAGE_NULL_SRV_TYPED_BUF)];
                    uint tz       = min(uint(float(cl_z_cnt) * saturate(safe_mul_zero(z_mid, inv_eff_lz))), cl_z_cnt - 1u);
                    uint base_idx = (cl_cell_xy + tz) * 13u + 1u;

                    [loop]
                    for (uint w = w_rng.x; w <= w_rng.y; ++w)
                    {
                        if (asuint(buf_lm[base_idx + w].x) != 0u)
                        {
                            has_l = true;
                            break;
                        }
                    }
                }
                if (has_l)
                {
                    prec_out = saturate(prec_out + saturate(0.02f * z_mid));
                }
            }

            // 6) Local fog volumes: per-lane parallel firstbitlow across [2,2,8] Z slices + z_cell caching
            if ((feat_flags & 2u) != 0u && z0 < eff_far)
            {
                RageCBV           fog_cb       = rage_cbv(t0, 100u);
                Texture3D<float4> tex_fog_mask = ResourceDescriptorHeap[rage_table_view_slot(t0, 58u, RAGE_NULL_SRV_TEX3D)];
                Buffer<float4>    buf_fog_col  = ResourceDescriptorHeap[rage_table_view_slot(t0, 5u,  RAGE_NULL_SRV_TYPED_BUF)];

                float sum_v2 = 0.0f;
                float sum_v3 = 0.0f;
                uint seen0 = 0u, seen1 = 0u, seen2 = 0u, seen3 = 0u, seen4 = 0u;
                uint hit0  = 0u, hit1  = 0u, hit2  = 0u, hit3  = 0u, hit4  = 0u;

                uint  prev_zc = 0xFFFFFFFFu;
                uint  prev_bm = 0u;
                float s_t     = 0.0f;

                [loop]
                do
                {
                    float z_s = mad(s_t, dz_sl, z0);
                    float z_n = saturate(safe_mul_zero(z_s - fog_z0, inv_fsp));
                    if (z_n < 1.0f)
                    {
                        uint z_cell = uint(32.0f * z_n);
                        uint z_base = z_cell * 6u;
                        if (z_cell != prev_zc)
                        {
                            prev_bm = asuint(tex_fog_mask.Load(int4(fog_fx, fog_fy, z_base + 5u, 0)).x);
                            prev_zc = z_cell;
                        }
                        uint b_mask = prev_bm;
                        [loop]
                        while (b_mask != 0u)
                        {
                            uint bu = firstbitlow(b_mask);
                            b_mask ^= (1u << bu);

                            uint vm = asuint(tex_fog_mask.Load(int4(fog_fx, fog_fy, z_base + bu, 0)).x);
                            [loop]
                            while (vm != 0u)
                            {
                                uint bit_i = firstbitlow(vm);
                                uint bit_v = 1u << (bit_i & 31u);
                                vm ^= bit_v;

                                uint vid  = (bu << 5) + bit_i;
                                uint vreg = vid * 9u;

                                uint4  r2_u = fog_cb.Load4((vreg +  2u) * 16u);
                                uint   r3_w = fog_cb.Load ((vreg +  3u) * 16u + 12u);
                                uint   r6_w = fog_cb.Load ((vreg +  6u) * 16u + 12u);
                                float4 r7   = fog_cb.Load<float4>((vreg +  7u) * 16u);
                                float4 r8   = fog_cb.Load<float4>((vreg +  8u) * 16u);
                                float4 r9   = fog_cb.Load<float4>((vreg +  9u) * 16u);
                                float4 r10  = fog_cb.Load<float4>((vreg + 10u) * 16u);
                                float3 vcol = buf_fog_col[vid << 1].xyz;

                                float3 v_ctr   = asfloat(r2_u.xyz);
                                bool   is_box  = ((r3_w >> 2) & 1u) == 1u;
                                float  d_scale = float(r6_w & 255u);
                                float  k_safe  = (r10.z != 0.0f) ? r10.z : asfloat(953267991u);
                                float  inv_2k  = rcp(k_safe + k_safe);
                                float3 falloff = float3(r7.w, r8.w, r9.w);
                                float3 exp_pow = float3(
                                    f16tof32(r2_u.w >> 16),
                                    f16tof32(r2_u.w),
                                    f16tof32(r3_w >> 16)
                                );

                                float dx_0 = mad(ray_00.x, z_s, -v_ctr.x);
                                float dx_1 = mad(ray_11.x, z_s, -v_ctr.x);
                                float dy_0 = mad(ray_00.y, z_s, -v_ctr.y);
                                float dy_1 = mad(ray_11.y, z_s, -v_ctr.y);
                                float dz_0 = mad(ray_00.z, z_s, -v_ctr.z);
                                float3 m_z0  = dz_0 * r9.xyz;
                                float3 m_yz0 = mad(dy_0, r8.xyz, m_z0);
                                float3 m_yz1 = mad(dy_1, r8.xyz, m_z0);

                                float d00 = eval_local_fog_point(mad(dx_0, r7.xyz, m_yz0), r10, k_safe, inv_2k, is_box, falloff, exp_pow, d_scale, vcol);
                                float d10 = eval_local_fog_point(mad(dx_1, r7.xyz, m_yz0), r10, k_safe, inv_2k, is_box, falloff, exp_pow, d_scale, vcol);
                                float d01 = eval_local_fog_point(mad(dx_0, r7.xyz, m_yz1), r10, k_safe, inv_2k, is_box, falloff, exp_pow, d_scale, vcol);
                                float d11 = eval_local_fog_point(mad(dx_1, r7.xyz, m_yz1), r10, k_safe, inv_2k, is_box, falloff, exp_pow, d_scale, vcol);

                                float d00_2 = d00 * d00;
                                float d10_2 = d10 * d10;
                                float d01_2 = d01 * d01;
                                float d11_2 = d11 * d11;
                                sum_v2 += (d00_2 + d10_2) + (d01_2 + d11_2);
                                sum_v3 += mad(d00_2, d00, mad(d10_2, d10, mad(d01_2, d01, d11_2 * d11)));

                                uint hit_bit = (max(max(d00, d10), max(d01, d11)) > 0.0f) ? bit_v : 0u;
                                hit0  |= (bu == 0u) ? hit_bit : 0u;
                                hit1  |= (bu == 1u) ? hit_bit : 0u;
                                hit2  |= (bu == 2u) ? hit_bit : 0u;
                                hit3  |= (bu == 3u) ? hit_bit : 0u;
                                hit4  |= (bu == 4u) ? hit_bit : 0u;
                                seen0 |= (bu == 0u) ? bit_v   : 0u;
                                seen1 |= (bu == 1u) ? bit_v   : 0u;
                                seen2 |= (bu == 2u) ? bit_v   : 0u;
                                seen3 |= (bu == 3u) ? bit_v   : 0u;
                                seen4 |= (bu == 4u) ? bit_v   : 0u;
                            }
                        }
                    }
                    s_t += 0.1f;
                } while (!(fog_slim < s_t));

                if (sum_v2 > 0.0f)
                {
                    float seen_cnt = float(countbits(seen0) & 255u) + float(countbits(seen1) & 255u) +
                                     float(countbits(seen2) & 255u) + float(countbits(seen3) & 255u) +
                                     float(countbits(seen4) & 255u);
                    float hit_cnt  = float(countbits(hit0) & 255u) + float(countbits(hit1) & 255u) +
                                     float(countbits(hit2) & 255u) + float(countbits(hit3) & 255u) +
                                     float(countbits(hit4) & 255u);
                    float f_in  = scat_cb.Load<float>(158u * 16u);
                    float f_out = scat_cb.Load<float>(159u * 16u);
                    float avg_d = safe_mul_zero(hit_cnt * sum_v3, rcp(sum_v2));
                    float scale = max(1.0f, f_in * rcp(max(1.0f, seen_cnt - 5.0f)));
                    prec_out = max(prec_out, f_out * saturate(scale * avg_d));
                }
            }
        }

        uav_prec_vol[uint3(px, py, slice)] = float4(prec_out, prec_out, prec_out, prec_out);
    }

    // Post-loop planetary cloud-sphere fallback intersection if no slice hit clouds
    bool has_cloud_hit = false;
    if ((hit_flags & 1u) != 0u)
    {
        has_cloud_hit = (hit_flags & 2u) != 0u;
        if (!has_cloud_hit)
        {
            const float3 oc     = float3(cam_pos.x - planet_xy.x, cam_pos.y - planet_xy.y, cam_pos.z + r_planet);
            const float  oc_sq  = dot(oc, oc);
            const float  r_bot  = cb62.x + r_planet;
            const float  r_top  = cb62.y + r_planet;
            const float  c_bot  = mad(r_bot, -r_bot, oc_sq);
            const float  c_top  = mad(-r_top, r_top, oc_sq);

            float t_bot_min = asfloat(0x7F7FFFFFu);
            float t_bot_max = asfloat(0xFF7FFFFFu);
            float t_top_min = asfloat(0x7F7FFFFFu);
            float t_top_max = asfloat(0xFF7FFFFFu);

            [loop]
            for (uint r = 0u; r < ray_n4; ++r)
            {
                float3 rd = ray_00 + (((r & 1u) != 0u) ? d_ray_x : float3(0.0f, 0.0f, 0.0f))
                                   + (((r & 2u) != 0u) ? d_ray_y : float3(0.0f, 0.0f, 0.0f));
                float2 tb = intersect_planet_sphere(rd, oc, c_bot);
                if (tb.x != -1.0f || tb.y != -1.0f)
                {
                    t_bot_min = min(t_bot_min, tb.x);
                    t_bot_max = max(t_bot_max, tb.y);
                }
                float2 tt = intersect_planet_sphere(rd, oc, c_top);
                if (tt.x != -1.0f || tt.y != -1.0f)
                {
                    t_top_min = min(t_top_min, tt.x);
                    t_top_max = max(t_top_max, tt.y);
                }
            }

            float t_lo = (t_bot_min < t_bot_max) ? min(t_bot_min, t_top_min) : t_top_min;
            float t_hi = (t_bot_min < t_bot_max) ? max(t_bot_min, t_top_min) : t_top_max;
            if (t_lo < t_hi)
            {
                bool hit = false;
                if (t_lo <= max_depth)
                {
                    float min_thresh = scat_cb.Load<float>(65u * 16u + 12u);
                    hit = (min_thresh <= t_lo) || (min_thresh <= t_hi);
                }
                if (hit)
                {
                    has_cloud_hit = true;
                    min_d_cloud = (0.0f <= t_lo) ? t_lo : t_hi;
                }
            }
        }
    }

    // Atomic min-distance tile updates
    if (has_cloud_hit)
    {
        RWTexture2D<uint> uav_c = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_UAV_TEX2D)];
        InterlockedMin(uav_c[uint2(px, py)], asuint(min_d_cloud));
    }
    if ((hit_flags & 4u) != 0u)
    {
        RWTexture2D<uint> uav_p = ResourceDescriptorHeap[rage_table_view_slot(t1, 3u, RAGE_NULL_UAV_TEX2D)];
        InterlockedMin(uav_p[uint2(px, py)], asuint(min_d_precip));
    }
    if ((hit_flags & 8u) != 0u)
    {
        RWTexture2D<uint> uav_h = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_UAV_TEX2D)];
        InterlockedMin(uav_h[uint2(px, py)], asuint(min_d_hfog));
    }
    if ((hit_flags & 16u) != 0u)
    {
        RWTexture2D<uint> uav_g = ResourceDescriptorHeap[rage_table_view_slot(t1, 2u, RAGE_NULL_UAV_TEX2D)];
        InterlockedMin(uav_g[uint2(px, py)], asuint(min_d_gfog));
    }
}
