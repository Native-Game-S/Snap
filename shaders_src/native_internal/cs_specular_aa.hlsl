// Offline-precompiled native PC Deferred Geometric Specular Anti-Aliasing (Tokuyoshi & Kaplanyan 2019/2021).
// Compiled offline with Windows SDK `dxc.exe -T cs_6_6 -O3` and embedded into `runtime/native/src/internal_shaders.rs`.
//
// Two-pass race-free design executed right after `deferred_to_gbuffer_fill:CS_2GBufFixupAndClearTemp`:
//   Pass 1 (`CS_SpecularAA_Compute`): reads full-res `t_depth` (SRV) and `u_gb2` (read-only UAV load;
//     R = smoothness [0..1], GBA = 12+12 bit octahedral world normal), measures same-surface
//     (|d_n - d_c| < 5% * d_c) 4-neighbor normal curvature |dN|^2, applies a deadzone + Tokuyoshi-Kaplanyan
//     roughness-variance filter, and writes the target smoothness to an R8_UNORM scratch UAV.
//   Pass 2 (`CS_SpecularAA_Apply`): merges reduced smoothness back into `u_gb2.x` in-place (leaving
//     `u_gb2.yzw` bit-exact and skipping untouched pixels).
//
// Wave policy: `[numthreads(8, 8, 1)]` with zero wave ops -> 100% deterministic across WARP Wave4,
// NVIDIA Wave32, and AMD Wave32/Wave64.

cbuffer SpecularAaParams : register(b0, space0)
{
    uint  g_depth_slot;   // VIEW_HEAP slot of t_depth (SRV, Texture2D<float4>)
    uint  g_gb2_slot;     // VIEW_HEAP slot of u_gb2   (UAV, RWTexture2D<float4>, R8G8B8A8_UNORM)
    uint  g_scratch_slot; // VIEW_HEAP slot of scratch (UAV, RWTexture2D<unorm float>, R8_UNORM)
    uint  g_flags;        // bit 0: active (reserved)
    float g_deadzone;     // normal curvature |dN|^2 deadzone (default 0.10, ~18.2 deg/px)
    float g_strength;     // roughness variance scale (default 2.80)
    float g_max_var;      // maximum added perceptual roughness^2 variance (default 0.55)
    float g_min_smooth;   // smoothness skip threshold (default 0.12)
};

static inline float3 decode_oct_12bit(float3 rgb_unorm)
{
    uint3 b = uint3(mad(rgb_unorm, 255.0f, 0.5f));
    uint packed24 = b.x | (b.y << 8) | (b.z << 16);
    float2 oct = float2(packed24 & 4095u, (packed24 >> 12) & 4095u) * (2.0f / 4095.0f) - 1.0f;
    float z = 1.0f - abs(oct.x) - abs(oct.y);
    float t = saturate(-z);
    float2 xy = oct + float2((oct.x >= 0.0f) ? -t : t, (oct.y >= 0.0f) ? -t : t);
    float inv_l = rsqrt(max(1e-12f, mad(z, z, mad(xy.x, xy.x, xy.y * xy.y))));
    return float3(xy.x * inv_l, xy.y * inv_l, z * inv_l);
}

[numthreads(8, 8, 1)]
void CS_SpecularAA_Compute(uint3 dtid : SV_DispatchThreadID)
{
    Texture2D<float4>       t_depth   = ResourceDescriptorHeap[g_depth_slot];
    RWTexture2D<float4>     u_gb2     = ResourceDescriptorHeap[g_gb2_slot];
    RWTexture2D<unorm float> u_scratch = ResourceDescriptorHeap[g_scratch_slot];

    uint gb_w, gb_h, sc_w, sc_h;
    u_gb2.GetDimensions(gb_w, gb_h);
    u_scratch.GetDimensions(sc_w, sc_h);
    const uint w = min(gb_w, sc_w);
    const uint h = min(gb_h, sc_h);
    if (dtid.x >= w || dtid.y >= h)
    {
        return;
    }

    const uint2  px    = dtid.xy;
    const float4 gb2_c = u_gb2[px];
    const float  s_old = gb2_c.x;
    const float  d_c   = t_depth.Load(int3(px, 0)).x;

    // Skip sky (reverse-Z depth == 0) and already-matte surfaces.
    if (d_c <= 1e-7f || s_old <= g_min_smooth)
    {
        u_scratch[px] = s_old;
        return;
    }

    const float  d_thr = 0.05f * d_c;
    const float3 n_c   = decode_oct_12bit(gb2_c.yzw);
    const int    ix    = int(px.x);
    const int    iy    = int(px.y);
    const int    max_x = int(w) - 1;
    const int    max_y = int(h) - 1;

    float dn2_x = 0.0f;
    float dn2_y = 0.0f;

    const int2 px_l = int2(max(ix - 1, 0), iy);
    if (abs(t_depth.Load(int3(px_l, 0)).x - d_c) < d_thr)
    {
        float3 dd = decode_oct_12bit(u_gb2[uint2(px_l)].yzw) - n_c;
        dn2_x = max(dn2_x, dot(dd, dd));
    }

    const int2 px_r = int2(min(ix + 1, max_x), iy);
    if (abs(t_depth.Load(int3(px_r, 0)).x - d_c) < d_thr)
    {
        float3 dd = decode_oct_12bit(u_gb2[uint2(px_r)].yzw) - n_c;
        dn2_x = max(dn2_x, dot(dd, dd));
    }

    const int2 px_u = int2(ix, max(iy - 1, 0));
    if (abs(t_depth.Load(int3(px_u, 0)).x - d_c) < d_thr)
    {
        float3 dd = decode_oct_12bit(u_gb2[uint2(px_u)].yzw) - n_c;
        dn2_y = max(dn2_y, dot(dd, dd));
    }

    const int2 px_d = int2(ix, min(iy + 1, max_y));
    if (abs(t_depth.Load(int3(px_d, 0)).x - d_c) < d_thr)
    {
        float3 dd = decode_oct_12bit(u_gb2[uint2(px_d)].yzw) - n_c;
        dn2_y = max(dn2_y, dot(dd, dd));
    }

    const float dn2     = dn2_x + dn2_y;
    const float dn2_eff = max(0.0f, dn2 - g_deadzone);
    float s_new = s_old;
    if (dn2_eff > 0.0f)
    {
        const float kernel_var = min(g_max_var, g_strength * dn2_eff);
        const float r          = 1.0f - s_old;
        const float r2_new     = min(1.0f, mad(r, r, kernel_var));
        s_new                  = saturate(1.0f - sqrt(r2_new));
    }

    u_scratch[px] = s_new;
}

[numthreads(8, 8, 1)]
void CS_SpecularAA_Apply(uint3 dtid : SV_DispatchThreadID)
{
    RWTexture2D<float4>      u_gb2     = ResourceDescriptorHeap[g_gb2_slot];
    RWTexture2D<unorm float> u_scratch = ResourceDescriptorHeap[g_scratch_slot];

    uint gb_w, gb_h, sc_w, sc_h;
    u_gb2.GetDimensions(gb_w, gb_h);
    u_scratch.GetDimensions(sc_w, sc_h);
    const uint w = min(gb_w, sc_w);
    const uint h = min(gb_h, sc_h);
    if (dtid.x >= w || dtid.y >= h)
    {
        return;
    }

    const uint2  px    = dtid.xy;
    const float  s_new = u_scratch[px];
    const float4 gb2   = u_gb2[px];
    if (s_new < gb2.x - (0.5f / 255.0f))
    {
        u_gb2[px] = float4(s_new, gb2.y, gb2.z, gb2.w);
    }
}
