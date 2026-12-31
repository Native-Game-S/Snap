// Clean-room HLSL implementation of scattering_transmittance_system:CS_DensityShadowBlur_{H,V}
// Keys:
//   BLUR_VERTICAL=0: b52b4f9452184b3bf83c99fe63a6e2f7 (CS_DensityShadowBlur_H_12dd9302_Wrapped)
//   BLUR_VERTICAL=1: 6744b93724f2023a866065d6a20363cf (CS_DensityShadowBlur_V_12dd9302_Wrapped)
//
// 1D separable tent blur (weight = radius - |x|) for the volumetric cloud density shadow map.
//
// Root-cause fix vs offline-translated DXIL:
//   The original console loop checked `!(radius < -radius)` on entry and `!(radius < x)` on
//   back-edge with `x += 1.0f`. When `radius` is NaN (both ordered comparisons false) or
//   >= 2^24 (x + 1.0f == x), the loop spun forever and caused Windows TDR. Using an explicit
//   IEEE-754 finite check + bounded integer step count eliminates the infinite loop completely
//   while remaining 0-ULP identical for all valid blur radii.

#include "cloud_density_common.hlsli"

#ifndef BLUR_VERTICAL
#define BLUR_VERTICAL 0
#endif

SamplerState g_samp0 : register(s0, space0);

[numthreads(8, 8, 1)]
void CS_DensityShadowBlur(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint px = (gid.x << 3) + gtid.x;
    const uint py = (gid.y << 3) + gtid.y;

    RWTexture2D<float4> out_tex = rage_rwtex2d_f4(t1, 1u);
    RageCBV cb_cloud = rage_cbv(t0, 101u);

    const float radius = cb_cloud.Load<float>(1084u);

    float  sum_w   = 0.0f;
    float3 sum_rgb = float3(0.0f, 0.0f, 0.0f);

    // D3D12 max 2D texture dimension is 16384; reject NaN/Inf/negative/out-of-domain radii.
    if (is_finite_f32(radius) && radius >= 0.0f && radius < 16384.0f)
    {
        const float inv_dim = cb_cloud.Load<float>(1088u);
        Texture2D<float4> src_tex = rage_tex2d_f4(t1, 0u);

        const float fx = float(int(px)) + 0.5f;
        const float fy = float(int(py)) + 0.5f;

#if BLUR_VERTICAL
        const float fixed_u = (fx * inv_dim) * 2.0f;
#else
        const float fixed_v = (fy * inv_dim) * 2.0f;
#endif

        const int max_steps = int(floor(2.0f * radius)) + 2;
        float x = -radius;
        for (int i = 0; i < max_steps; ++i)
        {
#if BLUR_VERTICAL
            const float2 uv = float2(fixed_u, ((fy + x) * inv_dim) * 2.0f);
#else
            const float2 uv = float2(((fx + x) * inv_dim) * 2.0f, fixed_v);
#endif
            float3 s = src_tex.SampleLevel(g_samp0, uv, 0.0f).rgb;
            float  w = radius - abs(x);
            sum_w   += w;
            sum_rgb  = mad(w, s, sum_rgb);

            x += 1.0f;
            if (x > radius)
                break;
        }
    }

    float3 out_rgb = sum_rgb;
    if (sum_w > 0.0f)
        out_rgb = sum_rgb * rcp(sum_w);

    out_tex[uint2(px, py)] = float4(out_rgb, 0.0f);
}
