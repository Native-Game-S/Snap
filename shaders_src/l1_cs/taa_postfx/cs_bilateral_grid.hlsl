// Clean-room HLSL rewrite of BilateralGrid:CS_ComputeLuminanceBilateralGrid (aeafbb31c67774f6624689cd4d4fc337)
// Route A ABI: b0 (4 dwords), static sampler s0 (MIN_MAG_LINEAR_MIP_POINT, CLAMP), 0 bridge slots.
// Wave-agnostic: zero wave intrinsics, pure groupshared + GroupMemoryBarrierWithGroupSync (runs on Wave4 WARP, Wave32, Wave64).

#include "rage_abi.hlsli"

SamplerState g_linear_clamp : register(s0, space0);

// 64 threads x 32 bins = exact 8192 B (8 TGs/CU on RDNA4); XOR swizzle (b ^ (tid & 31)) eliminates all LDS bank conflicts
groupshared uint s_bins[64][32];

[numthreads(8, 8, 1)]
void CS_ComputeLuminanceBilateralGrid(
    uint3 gid  : SV_GroupID,
    uint3 gtid : SV_GroupThreadID,
    uint  gidx : SV_GroupIndex)
{
    const uint tid = gtid.x * 8u + gtid.y;

    // Zero thread-private 32-bin histogram
    [loop]
    for (uint b = 0u; b < 32u; ++b)
    {
        s_bins[tid][b] = 0u;
    }

    // Bind table resources (ud[0] slot 4 = exposure CBV; ud[1] slots 0..4 = adapt/scene/blend/out/params)
    ByteAddressBuffer exposure_cb = rage_raw_srv(g_rage_table_base_bytes.x, 4u);
    Texture2D<float4> adapt_tex   = ResourceDescriptorHeap[rage_table_view_slot(g_rage_table_base_bytes.y, 0u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> scene_tex   = ResourceDescriptorHeap[rage_table_view_slot(g_rage_table_base_bytes.y, 1u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> blend_tex   = ResourceDescriptorHeap[rage_table_view_slot(g_rage_table_base_bytes.y, 2u, RAGE_NULL_SRV_TEX2D)];
    RWTexture3D<float4> out_grid  = ResourceDescriptorHeap[rage_table_view_slot(g_rage_table_base_bytes.y, 3u, RAGE_NULL_UAV_TEX3D)];
    ByteAddressBuffer params_cb   = rage_raw_srv(g_rage_table_base_bytes.y, 4u);

    // Load loop-invariant adaptation bounds & parameters once per thread
    const float4 adapt4  = adapt_tex.Load(int3(4, 0, 0));
    const float  min_lum = adapt4.y;
    const float  max_lum = adapt4.z;
    const float3 adapt_v = adapt_tex.Load(int3(2, 0, 0)).xyz;
    const float3 adapt_h = adapt_tex.Load(int3(3, 0, 0)).xyz;
    const float  exposure = exposure_cb.Load<float>(0);

    const uint2  p0_raw      = params_cb.Load2(0);
    const float  blend_base  = asfloat(p0_raw.x);
    const float  blend_scale = asfloat(p0_raw.y);
    const bool   blend_en    = (p0_raw.x != 0u);

    const float4 p16   = params_cb.Load<float4>(16);
    const uint   p44_u = params_cb.Load(44);
    const float  vig_weight = asfloat(p44_u);
    const bool   vig_en = (p44_u != 0u);
    const float4 p48   = params_cb.Load<float4>(48);
    const float4 p64   = params_cb.Load<float4>(64);
    const float4 p80   = params_cb.Load<float4>(80);
    const float4 p96   = params_cb.Load<float4>(96);
    const float4 p112  = params_cb.Load<float4>(112);
    const float4 p128  = params_cb.Load<float4>(128);
    const float4 p144  = params_cb.Load<float4>(144);
    const float4 p160  = params_cb.Load<float4>(160);
    const float4 p176  = params_cb.Load<float4>(176);
    const float4 p192  = params_cb.Load<float4>(192);
    const float4 p208  = params_cb.Load<float4>(208);
    const float  min_w = params_cb.Load<float>(224);
    const uint4  p240_u = params_cb.Load4(240);
    const float2 inv_size = float2(asfloat(p240_u.x), asfloat(p240_u.y));
    const uint2  img_size = uint2(p240_u.z, p240_u.w);

    // Precompute loop-invariant vertical & horizontal 3-stop gradient endpoints (exact FMad order)
    const float3 v0     = max(min_w, mad(p128.z, adapt_v.x, p80.xyz));
    const float3 v1_raw = max(min_w, mad(p128.w, adapt_v.y, p96.xyz));
    const float3 v2     = max(min_w, mad(p144.x, adapt_v.z, p112.xyz));
    const float3 v1     = mad(p208.z, mad(v2 + v0, 0.5f, -v1_raw), v1_raw);

    const float3 h0     = max(min_w, mad(p192.w, adapt_h.x, p144.yzw));
    const float3 h1_raw = max(min_w, mad(p208.x, adapt_h.y, p160.yzw));
    const float3 h2     = max(min_w, mad(p208.y, adapt_h.z, p176.yzw));
    const float3 h1     = mad(p208.w, mad(h2 + h0, 0.5f, -h1_raw), h1_raw);

    const float eps       = 1e-8f;
    const float log_min   = log2(min_lum + eps);
    const float log_max   = log2(max_lum + eps);
    const float log_range = max(eps, log_max - log_min);
    const float inv_range = rcp(log_range);

    const uint base_x = (gid.x << 6) + gtid.x;
    const uint base_y = (gid.y << 6) + gtid.y;

    const uint max_oy = (base_y < img_size.y) ? min(64u, img_size.y - base_y) : 0u;
    const uint max_ox = (base_x < img_size.x) ? min(64u, img_size.x - base_x) : 0u;

    // Accumulate 64x64 tile (8x8 stride per thread; dynamic bounds eliminate inner checks & 64x backend unroll)
    [loop]
    for (uint oy = 0u; oy < max_oy; oy += 8u)
    {
        const uint py = base_y + oy;
        const float  py_c   = float(py) + 0.5f;
        const float  uv_y   = py_c * inv_size.y;
        const float  t_v_lo = saturate(saturate(p128.y * uv_y) + p80.w);
        const float  t_v_hi = saturate(saturate(p128.x * saturate(mad(inv_size.y, py_c, -p96.w))) - p112.w);
        const float3 v_lo   = lerp(v0, v1, t_v_lo);
        const float3 v_hi   = max(min_w, lerp(v1, v2, t_v_hi));
        const float3 v_col  = lerp(v_lo, v_hi, uv_y);
        const float  dy_vig = mad(inv_size.y, py_c, -p16.y);

        [loop]
        for (uint ox = 0u; ox < max_ox; ox += 8u)
        {
            const uint px = base_x + ox;
            const float  px_c   = float(px) + 0.5f;
            const float  uv_x   = px_c * inv_size.x;
            const float  t_h_lo = saturate(saturate(p192.z * uv_x) + p160.x);
            const float  t_h_hi = saturate(saturate(p192.y * saturate(mad(inv_size.x, px_c, -p176.x))) - p192.x);
            const float3 h_lo   = lerp(h0, h1, t_h_lo);
            const float3 h_hi   = max(min_w, lerp(h1, h2, t_h_hi));
            const float3 h_col  = lerp(h_lo, h_hi, uv_x);

            const float3 scene_col = scene_tex.SampleLevel(g_linear_clamp, float2(uv_x, uv_y), 0.0f).rgb;
            const float3 col_v = float3(
                (scene_col.r == 0.0f) ? 0.0f : (v_col.r * scene_col.r),
                (scene_col.g == 0.0f) ? 0.0f : (v_col.g * scene_col.g),
                (scene_col.b == 0.0f) ? 0.0f : (v_col.b * scene_col.b)
            );
            float3 col = col_v * h_col;

            if (blend_en)
            {
                float vig = 0.0f;
                if (vig_en)
                {
                    const float dx_vig = uv_x - p16.x;
                    const float rx = mad(p48.y, dy_vig, p48.x * dx_vig) * p16.z;
                    const float ry = mad(p48.w, dy_vig, p48.z * dx_vig) * p16.w;
                    const float r2 = max(0.0f, p64.w * mad(rx, rx, mad(ry, ry, -p64.x)));
                    float w_curve;
                    if (r2 < 1.0f)
                    {
                        w_curve = 1.0f - exp2(-10.0f * r2);
                    }
                    else
                    {
                        w_curve = asfloat(0x3F7F8034u) + ((r2 > 1.0f) ? exp2(10.0f * (r2 - 2.0f)) : 0.0f);
                    }
                    vig = vig_weight * w_curve;
                }
                const float  alpha = saturate(mad(saturate(vig), blend_scale, blend_base));
                const float3 bcol  = blend_tex.SampleLevel(g_linear_clamp, float2(uv_x, uv_y), 0.0f).rgb;
                col = lerp(col, bcol, alpha);
            }

            const float3 col_exp = float3(
                col.r * exposure,
                (col.g == 0.0f) ? 0.0f : (col.g * exposure),
                col.b * exposure
            );
            const float  lum     = mad(0.0721f, col_exp.b, mad(0.2125f, col_exp.r, 0.7154f * col_exp.g));
            const float lum_c = min(max(lum, min_lum), max_lum);
            const float t     = (inv_range == 0.0f) ? 0.0f : (log2(lum_c + eps) - log_min) * inv_range;
            const float fbin  = saturate(t) * 31.0f;
            const uint  b0    = min(31u, (uint)fbin);
            const uint  b1    = min(31u, b0 + 1u);
            const float f1    = frac(fbin);
            const float f0    = 1.0f - f1;
            const float t512  = t * 512.0f;

            const uint w0   = ((uint)(f0 * 512.0f)) & 0xFFFFu;
            const uint v0_q = (uint)(t512 * f0);
            const uint w1   = ((uint)(f1 * 512.0f)) & 0xFFFFu;
            const uint v1_q = (uint)(t512 * f1);

            const uint swz = tid & 31u;
            s_bins[tid][b0 ^ swz] += (v0_q << 16) | w0;
            s_bins[tid][b1 ^ swz] += (v1_q << 16) | w1;
        }
    }

    // Wave32/Wave64/WARP-safe threadgroup sync before 64-thread bin reduction
    GroupMemoryBarrierWithGroupSync();

    // First 32 threads reduce the 32 luminance bins across all 64 thread histograms
    // Single compact loop matching exact Oracle (s + k) traversal & rcp(inv_range) scaling
    if (gidx < 32u)
    {
        // Zero-LDS opaque fence preserving exact rcp(inv_range) without DXC algebraic cancellation
        const float range_r = rcp(asfloat(asuint(inv_range) | ((gid.x == 0xFFFFFFFFu) ? 1u : 0u)));
        float sum_w_q = 0.0f;
        float sum_log_scaled = 0.0f;
        [loop]
        for (uint i = 0u; i < 64u; ++i)
        {
            const uint  t      = ((i & 7u) << 3) | (i >> 3);
            const uint  packed = s_bins[t][gidx ^ (t & 31u)];
            const float w_q    = float(packed & 0xFFFFu);
            const float v_q    = float(packed >> 16);
            const float w_t    = w_q * (1.0f / 512.0f);
            const float v_t    = v_q * (1.0f / 512.0f);
            const float wl     = (w_t == 0.0f) ? 0.0f : (w_t * log_min);
            const float term   = mad(wl, inv_range, v_t);
            sum_w_q            += w_q;
            sum_log_scaled     += (packed != 0u) ? term : 0.0f;
        }
        const float sum_w       = sum_w_q * (1.0f / 512.0f);
        const float sum_log_lum = sum_log_scaled * range_r;
        out_grid[uint3(gid.x, gid.y, gidx)] = float4(sum_log_lum, sum_w, sum_log_lum, sum_log_lum);
    }
}
