#ifndef CLOUD_DENSITY_COMMON_HLSLI
#define CLOUD_DENSITY_COMMON_HLSLI

#include "rage_abi.hlsli"

// IEEE-754 finite check via integer bit inspection (immune to DXC -O3 fast-math folding).
static inline bool is_finite_f32(float x)
{
    return (asuint(x) & 0x7F800000u) != 0x7F800000u;
}

static inline Texture1D<float4> rage_tex1d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX1D)];
}

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture2DArray<float4> rage_tex2darray_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D_ARR)];
}

static inline Texture3D<float4> rage_tex3d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX3D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline RWTexture2DArray<float4> rage_rwtex2darray_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D_ARR)];
}

// IEEE-exact R9G9B9E5 shared-exponent packing matching hardware R9G9B9E5_SHAREDEXP.
static inline uint pack_r9g9b9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float max_c = max(max(asfloat(0x37800000u), c.r), max(c.g, c.b));
    uint exp_bits = (asuint(max_c) + 0x07804000u) & 0x7F800000u;
    float bias_f = asfloat(exp_bits);
    uint r9 = asuint(bias_f + c.r) & 0x1FFu;
    uint g9 = asuint(bias_f + c.g);
    uint b9 = asuint(bias_f + c.b);
    return ((exp_bits << 4) + 0x10000000u) | (b9 << 18) | (g9 << 9) | r9;
}

static inline float2 solve_sphere_roots(float a, float b, float c, float miss_val)
{
    float disc = mad(b, b, -(4.0f * a * c));
    if (a == 0.0f || disc < 0.0f)
        return float2(miss_val, miss_val);
    float sd = sqrt(disc);
    // Keep 1/(a+a) as a single fast reciprocal (v_rcp_f32) rather than DXC folding to 0.5/a
    // and LLPC promoting (-b - sd) * (0.5 / a) to full IEEE division.
    float inv_2a = max(rcp(max(a + a, 0.0f)), 0.0f);
    return float2((-b - sd) * inv_2a, (sd - b) * inv_2a);
}

static inline float eval_cloud_layer_density(
    RageCBV cb_cloud,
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

    float h_t    = saturate(mad(alt_norm, p2.w, p2.z));
    float f0     = mad(p4.x, n0_snorm.y, p3.x * n0_snorm.x);
    float f1     = mad(p4.y, n1_snorm.y, p3.y * n1_snorm.x);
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
    RageCBV cb_cloud,
    Texture3D<float4> cloud_map_3d,
    SamplerState samp_map,
    Texture3D<float4> cloud_noise_3d,
    SamplerState samp_noise,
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
    float4 cov_raw = cloud_map_3d.SampleLevel(samp_map, map_uvw, 0.0f);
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

    float2 n0 = mad(cloud_noise_3d.SampleLevel(samp_noise, uvw0, noise_lod).rg, 2.0f, -1.0f);
    float2 n1 = mad(cloud_noise_3d.SampleLevel(samp_noise, uvw1, noise_lod).rg, 2.0f, -1.0f);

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

#endif // CLOUD_DENSITY_COMMON_HLSLI
