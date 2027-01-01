// Clean-room SM 6.6 Native Ray Regeneration / Ray Reconstruction Guide Packer & AFRR Writeback.
//
// Two entry points (compiled offline via dxc.exe -T cs_6_6 -O3 into runtime/native/src/internal_shaders.rs):
// 1. CS_RR_PackGuides:
//    Reads RAGE9's native GBuffer / Depth / Motion Vectors / Raw SR Radiance / Ray Hit Distance /
//    Ray Flags / Current Exposure directly from RAGE's bound shader-visible VIEW_HEAP via
//    ResourceDescriptorHeap[], and writes Legacy-isolated guide textures conforming verbatim to
//    AMD FSR Ray Regeneration v1.2.1 (`denoising.md`) and ready for Phase 2 NVIDIA DLSS-RR:
//      - linear_depth    (R32_FLOAT):           signed view-space +Z depth (sky = far * 2.0 -> passthrough)
//      - motion_vectors  (R16G16B16A16_FLOAT):  RG = PreviousUV - CurrentUV, B = PrevLinZ - CurLinZ
//      - normals         (R16G16B16A16_FLOAT):  RG = AMD Octahedron UV [0,1] world normal, B = linear roughness, A = 0
//      - specular_albedo (R11G11B10_FLOAT):     sqrt(ApproximateBRDF(F0, roughness^2, NoV))
//      - indirect_spec   (R16G16B16A16_FLOAT):  RGB = raw_rad * exp_mul, A = hit_dist_m (65504.0 on miss/sky)
// 2. CS_RR_AfrrWriteback:
//    Reads AFRR's denoised exposed indirect specular output, performs 1:1 copy (gi=3) or
//    depth+normal+roughness-aware 2x2 joint-bilateral upsample (gi=1/2), divides out exposure
//    via exp_inv, packs with exact R9G9B9E5_SHAREDEXP bit encoding, and writes directly to
//    RAGE9's Opaque SR final target (`0x0876e8f0[0][pp]`).

#ifndef ENTRY_WRITEBACK
cbuffer RrPackParams : register(b0)
{
    // Descriptor slots inside RAGE's bound ResourceDescriptorHeap[] (13 dwords)
    uint depth_srv;
    uint norm_rough_srv;
    uint gb3_srv;
    uint mv_srv;
    uint rt_rad_srv;
    uint ray_hit_srv;
    uint rt_flags_srv;
    uint exp_raw_srv;
    uint out_lin_depth_uav;
    uint out_mv_uav;
    uint out_norm_rough_uav;
    uint out_spec_albedo_uav;
    uint out_spec_in_uav;

    // Dimensions & feature flags (5 dwords)
    uint out_w;
    uint out_h;
    uint full_w;
    uint full_h;
    // bit 0: half_res_sr (full_w > out_w)
    // bit 1: has_gb3
    // bit 2: has_exp_cb
    // bit 3: has_rt_flags
    // bit 4: rad_is_full_res
    // bit 5: hit_is_full_res
    uint flags;

    // Analytical camera basis & depth/reprojection scalars (28 dwords -> total 46 dwords < 64 limit)
    float3 cam_pos;
    float  cam_near;
    float3 cam_right_scaled; // right * tan(fov_y/2) * aspect
    float  cam_far;
    float3 cam_up_scaled;    // up * tan(fov_y/2)
    float  inv_full_w;
    float3 cam_fwd;          // unit forward (+Z into screen)
    float  inv_full_h;
    float3 prev_cam_pos;
    float  jitter_x;         // subpixel jitter X (px)
    float3 prev_cam_fwd;     // previous frame unit forward
    float  jitter_y;         // subpixel jitter Y (px)
    float2 mv_scale_xy;
    float2 _pad0;
};
#else
cbuffer RrWritebackParams : register(b0)
{
    uint wb_afrr_out_srv;
    uint wb_sr_depth_srv;
    uint wb_sr_norm_srv;
    uint wb_full_depth_srv;
    uint wb_full_norm_srv;
    uint wb_exp_raw_srv;
    uint wb_dst_r9_uav;
    uint wb_full_w;
    uint wb_full_h;
    uint wb_sr_w;
    uint wb_sr_h;
    uint wb_flags; // bit 0: upscale_2x, bit 1: has_exp_cb
    float wb_cam_near;
    float wb_cam_far;
    float wb_pad0;
    float wb_pad1;
};
#endif

// Exact RAGE9 12+12 bit UNORM8x3 octahedral world-normal decoder
// (matches shaders_src/l1_cs/sr_denoising/cs_temporal_resolve2_opaque_frame_stats.hlsl).
static float3 decode_rage_oct12(float3 enc_rgb)
{
    const uint r = uint(saturate(enc_rgb.x) * 255.0f + 0.5f);
    const uint g = uint(saturate(enc_rgb.y) * 255.0f + 0.5f);
    const uint b = uint(saturate(enc_rgb.z) * 255.0f + 0.5f);
    const uint packed = (b << 16) | (g << 8) | r;
    const float qx = float(packed & 4095u);
    const float qy = float((packed >> 12) & 4095u);
    const float2 oct = mad(float2(qx, qy), 2.0f / 4095.0f, -1.0f);
    const float nz = (1.0f - abs(oct.x)) - abs(oct.y);
    const float t  = saturate(-nz);
    const float nx = oct.x + ((oct.x >= 0.0f) ? -t : t);
    const float ny = oct.y + ((oct.y >= 0.0f) ? -t : t);
    const float len2 = dot(float3(nx, ny, nz), float3(nx, ny, nz));
    return (len2 > 1e-12f) ? (float3(nx, ny, nz) * rsqrt(len2)) : float3(0.0f, 0.0f, 1.0f);
}

// Official AMD FSR Ray Regeneration NormalToOctahedronUv ([0, 1] range, denoising.md).
static float2 encode_amd_oct_uv(float3 n)
{
    const float l1 = abs(n.x) + abs(n.y) + abs(n.z);
    float3 p = (l1 > 1e-6f) ? (n / l1) : float3(0.0f, 0.0f, 1.0f);
    float2 oct = (p.z >= 0.0f)
        ? p.xy
        : ((1.0f - abs(p.yx)) * float2((p.x >= 0.0f) ? 1.0f : -1.0f, (p.y >= 0.0f) ? 1.0f : -1.0f));
    return saturate(oct * 0.5f + 0.5f);
}

static float3 decode_amd_oct_uv(float2 uv)
{
    float2 oct = uv * 2.0f - 1.0f;
    float3 n = float3(oct.x, oct.y, 1.0f - abs(oct.x) - abs(oct.y));
    float t = saturate(-n.z);
    n.x += (n.x >= 0.0f) ? -t : t;
    n.y += (n.y >= 0.0f) ? -t : t;
    return normalize(n);
}

// RAGE9 dual-sqrt F0 decoder (matches shaders_src/nv_lighting/tl_common.hlsli).
static float3 decode_rage_f0(float3 c)
{
    float3 c2 = c * c;
    return saturate(c2 * (2.0f - c2));
}

// Pre-integrated GGX Environment BRDF approximation (Ray Tracing Gems Ch.32 / AMD denoising.md).
static float3 approximate_specular_brdf(float3 f0, float alpha, float nov)
{
    const float4 x = float4(1.0f, nov, nov * nov, nov * nov * nov);
    const float4 y = float4(1.0f, alpha, alpha * alpha, alpha * alpha * alpha);
    const float2x2 m1 = float2x2(0.99044f, -1.28514f, 1.29678f, -0.755907f);
    const float3x3 m2 = float3x3(
        1.0f, 2.92338f, 59.4188f,
        20.3225f, -27.0302f, 222.592f,
        121.563f, 626.13f, 316.627f);
    const float2x2 m3 = float2x2(0.0365463f, 3.32707f, 9.0632f, -9.04756f);
    const float3x3 m4 = float3x3(
        1.0f, 3.59685f, -1.36772f,
        9.04401f, -16.3174f, 9.22949f,
        5.56589f, 19.7886f, -20.2123f);

    const float bias_num = dot(mul(m1, x.xy), y.xy);
    const float bias_den = max(dot(mul(m2, x.xyw), y.xyw), 1e-4f);
    float bias = saturate(bias_num / bias_den);
    bias *= saturate(f0.g * 50.0f);

    const float scale_num = dot(mul(m3, x.xy), y.xy);
    const float scale_den = max(dot(mul(m4, x.xzw), y.xyw), 1e-4f);
    const float scale = saturate(scale_num / scale_den);

    return saturate(f0 * scale + bias);
}

// Reversed-Z hardware depth -> positive linear view-space Z.
static float reversed_z_to_linear(float raw_d, float cam_near, float cam_far)
{
    const float denom = max(cam_near + raw_d * (cam_far - cam_near), 1e-6f);
    return (cam_far * cam_near) / denom;
}

// Exact DXGI_FORMAT_R9G9B9E5_SHAREDEXP encoder
// (matches shaders_src/l1_cs/sr_denoising/cs_temporal_resolve2_opaque_frame_stats.hlsl).
static uint pack_r9g9b9e5(float3 rgb)
{
    const float3 c = clamp(rgb, 0.0f, 65408.0f);
    const float max_c = max(max(c.x, c.y), max(c.z, asfloat(0x37800000u)));
    const uint exp_bits = (asuint(max_c) + 125845504u) & 0x7F800000u;
    const float bias = asfloat(exp_bits);
    const uint mr = asuint(c.x + bias) & 511u;
    const uint mg = asuint(c.y + bias) & 511u;
    const uint mb = asuint(c.z + bias) & 511u;
    return ((exp_bits << 4) + 268435456u) | (mb << 18) | (mg << 9) | mr;
}

static float3 sanitize_nonneg_fp16(float3 v)
{
    float3 r = float3(
        (isfinite(v.x) && v.x > 0.0f) ? min(v.x, 65504.0f) : 0.0f,
        (isfinite(v.y) && v.y > 0.0f) ? min(v.y, 65504.0f) : 0.0f,
        (isfinite(v.z) && v.z > 0.0f) ? min(v.z, 65504.0f) : 0.0f);
    return r;
}

#ifndef ENTRY_WRITEBACK
[numthreads(8, 8, 1)]
void CS_RR_PackGuides(uint3 dtid : SV_DispatchThreadID)
{
    if (dtid.x >= out_w || dtid.y >= out_h)
    {
        return;
    }

    const int2 out_px = int2(dtid.xy);
    const bool half_res = (flags & 1u) != 0u;
    const bool has_gb3 = (flags & 2u) != 0u;
    const bool has_exp_cb = (flags & 4u) != 0u;
    const bool has_rt_flags = (flags & 8u) != 0u;
    const bool rad_is_full = (flags & 16u) != 0u;
    const bool hit_is_full = (flags & 32u) != 0u;

    uint rt_flag = 0u;
    int2 sub_off = int2(0, 0);
    if (has_rt_flags)
    {
        Texture2D<float4> t_rt_flags = ResourceDescriptorHeap[rt_flags_srv];
        rt_flag = asuint(t_rt_flags.Load(int3(out_px, 0)).x);
        if (rt_flag != 0xFFFFFFFFu && half_res)
        {
            sub_off = int2(int((rt_flag >> 24) & 1u), int((rt_flag >> 25) & 1u));
        }
    }

    int2 full_px = half_res ? (out_px * 2 + sub_off) : out_px;
    full_px = clamp(full_px, int2(0, 0), int2(int(full_w) - 1, int(full_h) - 1));

    Texture2D<float4> t_depth = ResourceDescriptorHeap[depth_srv];
    Texture2D<float4> t_norm  = ResourceDescriptorHeap[norm_rough_srv];
    Texture2D<float4> t_mv    = ResourceDescriptorHeap[mv_srv];
    Texture2D<float4> t_rad   = ResourceDescriptorHeap[rt_rad_srv];
    Texture2D<float4> t_hit   = ResourceDescriptorHeap[ray_hit_srv];

    const float raw_d = t_depth.Load(int3(full_px, 0)).x;
    const bool is_sky = (!isfinite(raw_d)) || (raw_d <= 1e-6f);
    const float lin_z = is_sky ? (cam_far * 2.0f) : reversed_z_to_linear(raw_d, cam_near, cam_far);

    // World-space normal & Specular-AA'd linear roughness from RAGE9 t_cur_norm
    const float4 nr_raw = t_norm.Load(int3(full_px, 0));
    const float3 n_world = decode_rage_oct12(nr_raw.xyz);
    const float roughness = clamp(isfinite(nr_raw.w) ? nr_raw.w : 1.0f, 0.02f, 1.0f);
    const float2 oct_uv = encode_amd_oct_uv(n_world);

    // Reconstruct unjittered world ray direction for view vector & prev-frame linear depth delta
    const float uv_x = (float(full_px.x) + 0.5f) * inv_full_w;
    const float uv_y = (float(full_px.y) + 0.5f) * inv_full_h;
    const float ndc_x = uv_x * 2.0f - 1.0f;
    const float ndc_y = 1.0f - uv_y * 2.0f;
    const float3 view_ray = cam_fwd + cam_right_scaled * ndc_x + cam_up_scaled * ndc_y;
    const float3 V = normalize(-view_ray);
    const float nov = saturate(dot(n_world, V));

    // Specular albedo via pre-integrated GGX BRDF (sqrt-encoded per AMD denoising.md default)
    float3 f0 = float3(0.04f, 0.04f, 0.04f);
    if (has_gb3)
    {
        Texture2D<float4> t_gb3 = ResourceDescriptorHeap[gb3_srv];
        const float4 gb3_val = t_gb3.Load(int3(full_px, 0));
        f0 = max(decode_rage_f0(gb3_val.rgb), float3(0.02f, 0.02f, 0.02f));
    }
    const float3 spec_brdf = approximate_specular_brdf(f0, roughness * roughness, nov);
    const float3 spec_albedo_enc = is_sky ? float3(0.0f, 0.0f, 0.0f) : sqrt(saturate(spec_brdf));

    // 2.5D motion vectors: RG = PreviousUV - CurrentUV, B = PrevLinearDepth - CurLinearDepth
    const float2 mv_px = t_mv.Load(int3(full_px, 0)).xy;
    float2 mv_uv = mv_px * mv_scale_xy;
    if (!isfinite(mv_uv.x) || !isfinite(mv_uv.y) || is_sky)
    {
        mv_uv = float2(0.0f, 0.0f);
    }
    float mv_z = 0.0f;
    if (!is_sky)
    {
        const float3 p_world = cam_pos + view_ray * lin_z;
        const float prev_z = dot(p_world - prev_cam_pos, prev_cam_fwd);
        mv_z = isfinite(prev_z) ? clamp(prev_z - lin_z, -1000.0f, 1000.0f) : 0.0f;
    }

    // Raw pre-exposure indirect specular radiance & hit distance
    float exp_mul = 1.0f;
    if (has_exp_cb)
    {
        ByteAddressBuffer cb_exp = ResourceDescriptorHeap[exp_raw_srv];
        const float e = asfloat(cb_exp.Load(0u));
        if (isfinite(e) && e > 1e-6f && e < 1e6f)
        {
            exp_mul = e;
        }
    }

    const int2 rad_px = rad_is_full ? full_px : out_px;
    const int2 hit_px = hit_is_full ? full_px : out_px;

    float3 raw_rad = is_sky ? float3(0.0f, 0.0f, 0.0f) : t_rad.Load(int3(rad_px, 0)).rgb;
    if (!is_sky && half_res && rad_is_full && (raw_rad.x == 0.0f && raw_rad.y == 0.0f && raw_rad.z == 0.0f))
    {
        // CS_SpatialFilter scatters the SR texel across valid (SR_Mask) pixels of the 2x2 quad;
        // if sub_off landed on a masked subpixel, recover the valid quad pixel so edges never black out.
        const int2 q_base = out_px * 2;
        const int2 q_max = int2(int(full_w) - 1, int(full_h) - 1);
        float3 c0 = t_rad.Load(int3(clamp(q_base + int2(0, 0), int2(0, 0), q_max), 0)).rgb;
        float3 c1 = t_rad.Load(int3(clamp(q_base + int2(1, 0), int2(0, 0), q_max), 0)).rgb;
        float3 c2 = t_rad.Load(int3(clamp(q_base + int2(0, 1), int2(0, 0), q_max), 0)).rgb;
        float3 c3 = t_rad.Load(int3(clamp(q_base + int2(1, 1), int2(0, 0), q_max), 0)).rgb;
        raw_rad = max(max(c0, c1), max(c2, c3));
    }
    const float3 exp_rad = sanitize_nonneg_fp16(raw_rad * exp_mul);

    // Strip RAGE9 sign-bit flag packed into ray_hit.x (cs_temporal_resolve2_opaque_frame_stats.hlsl:412)
    float hit_d = asfloat(asuint(t_hit.Load(int3(hit_px, 0)).x) & 0x7FFFFFFFu);
    if (is_sky || !isfinite(hit_d) || hit_d <= 0.0f || hit_d >= 9999.0f)
    {
        // AMD PathTracing.cs.hlsl:454: sky/miss MUST encode FP16 max (65504.0)
        hit_d = 65504.0f;
    }
    else
    {
        hit_d = clamp(hit_d, 0.001f, 65504.0f);
    }

    RWTexture2D<float>  u_lin_depth   = ResourceDescriptorHeap[out_lin_depth_uav];
    RWTexture2D<float4> u_mv          = ResourceDescriptorHeap[out_mv_uav];
    RWTexture2D<float4> u_norm_rough  = ResourceDescriptorHeap[out_norm_rough_uav];
    RWTexture2D<float4> u_spec_albedo = ResourceDescriptorHeap[out_spec_albedo_uav];
    RWTexture2D<float4> u_spec_in     = ResourceDescriptorHeap[out_spec_in_uav];

    u_lin_depth[out_px]   = lin_z;
    u_mv[out_px]          = float4(mv_uv.x, mv_uv.y, mv_z, 0.0f);
    u_norm_rough[out_px]  = float4(oct_uv.x, oct_uv.y, roughness, 0.0f);
    u_spec_albedo[out_px] = float4(spec_albedo_enc, 1.0f);
    u_spec_in[out_px]     = float4(exp_rad, hit_d);
}
#else
[numthreads(8, 8, 1)]
void CS_RR_AfrrWriteback(uint3 dtid : SV_DispatchThreadID)
{
    if (dtid.x >= wb_full_w || dtid.y >= wb_full_h)
    {
        return;
    }

    const int2 px = int2(dtid.xy);
    const bool upscale_2x = (wb_flags & 1u) != 0u;
    const bool has_exp_cb = (wb_flags & 2u) != 0u;
    const bool dst_is_float4 = (wb_flags & 4u) != 0u;

    Texture2D<float4> t_afrr = ResourceDescriptorHeap[wb_afrr_out_srv];

    float exp_inv = 1.0f;
    if (has_exp_cb)
    {
        ByteAddressBuffer cb_exp = ResourceDescriptorHeap[wb_exp_raw_srv];
        const float ei = asfloat(cb_exp.Load(4u));
        if (isfinite(ei) && ei > 1e-6f && ei < 1e6f)
        {
            exp_inv = ei;
        }
    }

    float3 denoised_exp = float3(0.0f, 0.0f, 0.0f);
    if (!upscale_2x)
    {
        denoised_exp = sanitize_nonneg_fp16(t_afrr.Load(int3(px, 0)).rgb);
    }
    else
    {
        // Depth + Normal + Roughness-aware 2x2 joint bilateral upsample from half-res AFRR grid
        Texture2D<float>  t_sr_z     = ResourceDescriptorHeap[wb_sr_depth_srv];
        Texture2D<float4> t_sr_nr    = ResourceDescriptorHeap[wb_sr_norm_srv];
        Texture2D<float4> t_full_d   = ResourceDescriptorHeap[wb_full_depth_srv];
        Texture2D<float4> t_full_nr  = ResourceDescriptorHeap[wb_full_norm_srv];

        const float raw_d = t_full_d.Load(int3(px, 0)).x;
        const bool is_sky = (!isfinite(raw_d)) || (raw_d <= 1e-6f);
        if (!is_sky)
        {
            const float cur_z = reversed_z_to_linear(raw_d, wb_cam_near, wb_cam_far);
            const float4 cur_nr = t_full_nr.Load(int3(px, 0));
            const float3 cur_n = decode_rage_oct12(cur_nr.xyz);
            const float cur_r = clamp(isfinite(cur_nr.w) ? cur_nr.w : 1.0f, 0.02f, 1.0f);

            const float2 sr_f = (float2(px) + 0.5f) * 0.5f - 0.5f;
            const int2 base_c = int2(floor(sr_f));
            const float2 frac_c = saturate(sr_f - float2(base_c));
            const int2 max_c = int2(int(wb_sr_w) - 1, int(wb_sr_h) - 1);

            float3 acc = float3(0.0f, 0.0f, 0.0f);
            float w_sum = 0.0f;
            float3 best_c = float3(0.0f, 0.0f, 0.0f);
            float best_z_err = 1e30f;

            [unroll]
            for (int oy = 0; oy <= 1; ++oy)
            {
                [unroll]
                for (int ox = 0; ox <= 1; ++ox)
                {
                    const int2 sc = clamp(base_c + int2(ox, oy), int2(0, 0), max_c);
                    const float sz = t_sr_z.Load(int3(sc, 0));
                    const float4 snr = t_sr_nr.Load(int3(sc, 0));
                    const float3 sn = decode_amd_oct_uv(snr.xy);
                    const float sr = snr.z;
                    const float3 col = sanitize_nonneg_fp16(t_afrr.Load(int3(sc, 0)).rgb);

                    const float z_err = abs(sz - cur_z);
                    if (z_err < best_z_err)
                    {
                        best_z_err = z_err;
                        best_c = col;
                    }

                    if (sz < wb_cam_far * 1.5f)
                    {
                        const float wb = ((ox == 0) ? (1.0f - frac_c.x) : frac_c.x)
                                       * ((oy == 0) ? (1.0f - frac_c.y) : frac_c.y);
                        const float wz = exp(-z_err / max(cur_z * 0.05f, 0.02f));
                        const float wn = pow(saturate(dot(cur_n, sn)), 8.0f);
                        const float wr = exp(-abs(cur_r - sr) * 8.0f);
                        const float w = wb * wz * wn * wr;
                        acc += col * w;
                        w_sum += w;
                    }
                }
            }
            denoised_exp = (w_sum > 1e-5f) ? (acc / w_sum) : best_c;
        }
    }

    const float3 rgb_lin = sanitize_nonneg_fp16(denoised_exp * exp_inv);
    if (dst_is_float4)
    {
        RWTexture2D<float4> u_dst_f4 = ResourceDescriptorHeap[wb_dst_r9_uav];
        u_dst_f4[px] = float4(rgb_lin, 0.0f);
    }
    else
    {
        RWTexture2D<uint> u_dst_r9 = ResourceDescriptorHeap[wb_dst_r9_uav];
        u_dst_r9[px] = pack_r9g9b9e5(rgb_lin);
    }
}
#endif
