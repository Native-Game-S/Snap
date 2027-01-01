// Clean-room native SM 6.6 pixel shader for GTA VI Tiled Weathering (Default Tile Type,
// SpecialFeaturesEnabled):
//   - tiled_weathering:PS_TiledWeathering_SpecialFeaturesEnabled_WEATHERING_TILETYPE_ID_DEFAULT_25664721_Wrapped
//     (6ace235f6d9d38ac0fab204d5326f131)
//
// Root / ABI contract:
//   - UD=4 (g_rage_table_base_bytes.x = ud0, .y = ud1), flags=0x14, static samplers s0, s3.
//   - 0 RTVs + DSV (in-place GBuffer UAV read-modify-write via ResourceDescriptorHeap).
//   - Descriptor layout:
//       ud0+16  (slot  16): raw SRV  wind / world-time cbuffer
//       ud0+22  (slot  22): raw SRV  wetness cbuffer
//       ud0+24  (slot  24): raw SRV  environment / puddle / iridescence cbuffer
//       ud0+110 (slot 110): Tex2D    high-res depth buffer (9-tap cross normal reconstruction)
//       ud0+135 (slot 135): Tex2D    thin-film iridescence LUT (sampled with s0)
//       ud0+137 (slot 137): Tex2DArr puddle/sheen noise array (sampled with s3)
//       ud1+1   (slot   1): raw SRV  camera ray / viewport cbuffer
//       ud1+4   (slot   4): Tex2D    per-pixel weathering flags (.y bitcast uint)
//       ud1+6   (slot   6): Tex2D    primary scene depth (.x)
//       ud1+11  (slot  11): RWTex2D  GBuffer0 (sRGB albedo + material/flags alpha)
//       ud1+13  (slot  13): RWTex2D  GBuffer extra (.y = mirror-puddle mask)
//       ud1+15  (slot  15): RWTex2D  GBuffer specular (encoded F0 + wetness sub-param .a)
//       ud1+16  (slot  16): RWTex2D  GBuffer normal (.x = smoothness, .yzw = 12-bit oct normal)
//       ud1+18  (slot  18): CBV      camera origin at byte offset 192 (regIndex 12)
//
// Architecture & RDNA4 (gfx1201) optimizations:
//   - 2-burst memory latency schedule:
//       * Burst 1 (entry): issues all 5 unconditional GBuffer/flags/extra reads in parallel,
//         overlapped with scalar CBV/raw loads and sRGB->linear decode (0 serial stalls,
//         0 duplicate uav_spec reload at writeback).
//       * Burst 2 (cond_puddle): issues raw_d_main + cam_origin + all 9 depth_hi taps in one
//         burst (`s_clause 0x8`), launches puddle noise SampleLevel as soon as raw_d_main +
//         cam_origin arrive, and overlaps its full latency behind ~175 cycles of branchless
//         normal/view/luma ALU.
//   - Branchless 2nd-order finite-difference depth-normal reconstruction via incremental ray
//     deltas (`dpdx`, `dpdy`, `Ng = normalize(cross(dpdy, dpdx))`).
//   - 32-bit material flag bitmasks replace the 27-block material-ID switch (0 LUT loads).
//   - Path-sensitive DCE removes the dead wetness/rain-occlusion sub-graph and identity
//     normal self-copy proved unreachable/no-op in WEATHERING_TILETYPE_ID_DEFAULT.
//   - Bit-exact redundant-write skip on uav_extra (`asuint(ext.y) != asuint(extra_y)`) avoids
//     full-screen UAV writes when the puddle mask channel is unchanged.

#include "rage_abi.hlsli"

SamplerState g_s0 : register(s0, space0); // thin-film iridescence LUT
SamplerState g_s3 : register(s3, space0); // puddle/sheen noise 2D array

static const uint kMaskIsZero  = 0xc0000001u;
static const uint kMaskBit0    = 0x0003e002u;
static const uint kMaskBit0And = 0x00018000u;
static const uint kMaskCond631 = 0xd03df8ffu;
static const uint kMaskNo144   = 0xf7ffff9fu;
static const uint kMaskBit4    = 0x08000020u;
static const uint kMaskBit3    = 0x001c0080u;
static const uint kMaskNo9344  = 0xdf9fffbfu;

static inline bool w_mat_bit(uint mask, uint mat_id)
{
    return ((mask >> mat_id) & 1u) != 0u;
}

static inline Texture2D<float4> w_tex2d(uint base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture2DArray<float4> w_tex2d_arr(uint base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(base_bytes, slot, RAGE_NULL_SRV_TEX2D_ARR)];
}

static inline RWTexture2D<float4> w_uav2d(uint base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline float w_rcp_posinf(float x)
{
    float r = rcp(x);
    uint u = asuint(r);
    uint au = u & 0x7FFFFFFFu;
    return asfloat((au == 0x7F800000u) ? au : u);
}

static inline float w_mul_z(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline float3 w_normalize_safe(float3 v)
{
    float rlen = rsqrt(dot(v, v));
    return float3(w_mul_z(v.x, rlen), w_mul_z(v.y, rlen), w_mul_z(v.z, rlen));
}

static inline float3 w_srgb_to_linear(float3 c)
{
    float3 lin_lo = c * asfloat(0x3d9e8391u);
    float3 lin_hi = exp2(log2((c + asfloat(0x3d6147aeu)) * asfloat(0x3f72a76fu)) * asfloat(0x4019999au));
    return float3(
        (c.x > asfloat(0x3d25aee6u)) ? lin_hi.x : lin_lo.x,
        (c.y > asfloat(0x3d25aee6u)) ? lin_hi.y : lin_lo.y,
        (c.z > asfloat(0x3d25aee6u)) ? lin_hi.z : lin_lo.z);
}

static inline float3 w_linear_to_srgb(float3 c)
{
    float3 s_lo = c * asfloat(0x414eb852u);
    float3 s_hi = mad(exp2(log2(c) * asfloat(0x3ed55555u)), asfloat(0x3f870a3du), asfloat(0xbd6147aeu));
    return float3(
        (c.x > asfloat(0x3b4d2e1cu)) ? s_hi.x : s_lo.x,
        (c.y > asfloat(0x3b4d2e1cu)) ? s_hi.y : s_lo.y,
        (c.z > asfloat(0x3b4d2e1cu)) ? s_hi.z : s_lo.z);
}

static inline float3 w_decode_oct12(float3 gba)
{
    uint b0 = uint(gba.x * 255.0f);
    uint b1 = uint(gba.y * 255.0f);
    uint b2 = uint(gba.z * 255.0f);
    uint packed = b0 | (b1 << 8) | (b2 << 16);
    uint qx = packed & 4095u;
    uint qy = (packed >> 12) & 4095u;

    const float kInv4095 = asfloat(0x39800801u);
    float ox = mad(float(qx) * kInv4095, 2.0f, -1.0f);
    float oy = mad(float(qy) * kInv4095, 2.0f, -1.0f);
    float nz = (1.0f - abs(ox)) - abs(oy);
    float t  = saturate(-nz);
    float nx = ox + ((ox >= 0.0f) ? -t : t);
    float ny = oy + ((oy >= 0.0f) ? -t : t);
    float rlen = rsqrt(mad(nz, nz, mad(nx, nx, ny * ny)));
    return float3(nx * rlen, ny * rlen, nz * rlen);
}

static inline float3 w_encode_oct12(float3 n)
{
    float inv_l1 = rcp(abs(n.x) + abs(n.y) + abs(n.z));
    float ex0 = w_mul_z(n.x, inv_l1);
    float ey0 = w_mul_z(n.y, inv_l1);
    float t   = saturate(w_mul_z(n.z, -inv_l1));
    float ex  = mad(n.x, inv_l1, (ex0 >= 0.0f) ? t : -t);
    float ey  = mad(n.y, inv_l1, (ey0 >= 0.0f) ? t : -t);
    uint  qx  = uint(mad(2047.5f, ex, 2047.5f));
    uint  qy  = uint(mad(2047.5f, ey, 2047.5f));
    uint  pk  = qx | (qy << 12);
    const float kInv255 = asfloat(0x3b808081u);
    return float3(
        float(qx & 255u) * kInv255,
        float((pk >> 8) & 255u) * kInv255,
        float((pk >> 16) & 255u) * kInv255);
}

static inline float w_decode_f0_ch(float v)
{
    return (v * v) * mad(-v, v, 2.0f);
}

static inline float w_encode_f0_ch(float v)
{
    return sqrt(1.0f - sqrt(1.0f - v));
}

static inline float w_airy_ch(float f0_c, float omc5, float r12, float om_r12, float om_r12_sq, float s_lo, float s_hi)
{
    float r23 = mad(1.0f - f0_c, omc5, f0_c);
    float inv_den = rcp(mad(-r12, r23, 1.0f));
    float t_num = r23 * om_r12_sq;
    float sq = sqrt(r12 * r23);
    float c0 = mad(t_num, inv_den, r12);
    float c1 = sq * mad(t_num, inv_den, -om_r12);
    return mad(sq * c1, s_hi, mad(c1, s_lo, c0));
}

static inline float3 w_pixel_ray(float2 pix_f, float4 c8, float4 c24, float3 c40, float2 inv_vp)
{
    float ndc_x = mad((pix_f.x + 0.5f) * inv_vp.x, 2.0f, -1.0f);
    float ndc_y = mad((pix_f.y + 0.5f) * inv_vp.y, -2.0f, 1.0f);
    return float3(
        mad(c8.z, ndc_x, mad(c8.w, ndc_y, c24.x)),
        mad(c24.y, ndc_x, mad(c24.z, ndc_y, c24.w)),
        mad(c40.x, ndc_x, mad(c40.y, ndc_y, c40.z)));
}

[earlydepthstencil]
void PS_TiledWeathering_Default(float4 sv_pos : SV_Position)
{
    const uint ud0 = g_rage_table_base_bytes.x;
    const uint ud1 = g_rage_table_base_bytes.y;
    const uint2 pix = uint2(sv_pos.xy);
    const int2  pix_i = int2(pix);

    // 1. Descriptor handles
    RWTexture2D<float4> uav_gbuf0 = w_uav2d(ud1, 11u); // ud1 + 352
    RWTexture2D<float4> uav_extra = w_uav2d(ud1, 13u); // ud1 + 416
    RWTexture2D<float4> uav_spec  = w_uav2d(ud1, 15u); // ud1 + 480
    RWTexture2D<float4> uav_norm  = w_uav2d(ud1, 16u); // ud1 + 512

    ByteAddressBuffer cb_cam = rage_raw_srv(ud1, 1u);  // ud1 + 32
    ByteAddressBuffer cb_wet = rage_raw_srv(ud0, 22u); // ud0 + 704
    ByteAddressBuffer cb_env = rage_raw_srv(ud0, 24u); // ud0 + 768

    // 2. Burst 1: all 5 primary GBuffer/flags/extra pixel loads issued in parallel
    const float4 gb0      = uav_gbuf0[pix];
    const uint   flags    = asuint(w_tex2d(ud1, 4u).Load(int3(pix_i, 0)).y); // ud1 + 128
    const float4 spec_raw = uav_spec[pix];
    const float4 gb_norm  = uav_norm[pix];
    const float4 ext      = uav_extra[pix];

    // Scalar constant loads (SMEM, overlapped with Burst 1 VMEM)
    const float4 c8  = asfloat(cb_cam.Load4(8u));
    const float4 c24 = asfloat(cb_cam.Load4(24u));
    const float3 c40 = asfloat(cb_cam.Load3(40u));
    const float4 vp  = asfloat(cb_cam.Load4(68u));

    const float2 env1208 = asfloat(cb_env.Load2(1208u));
    const uint   w376_u  = cb_wet.Load(376u);
    const uint   w504_u  = cb_wet.Load(504u);
    const float  e304_x  = asfloat(cb_env.Load(304u));

    const uint   f_lo2 = flags & 3u;
    const uint   f_lo3 = flags & 7u;
    const float4 env_tint = asfloat(cb_env.Load4(1080u + (f_lo3 << 4)));

    const bool do_weather = ((flags & 136u) == 0u) && (f_lo2 != 1u) && (f_lo3 != 3u);
    const bool has_metal_override = (env1208.x > 0.0f);
    const bool has_irid = (env1208.y > 0.0f);

    uint mat_a_u8 = uint(gb0.a * 255.0f);
    const uint mat_id_orig = mat_a_u8 & 31u;
    const bool is_mat44 = (mat_id_orig == 19u);

    // 3. Branchless spec/F0 decode + albedo sRGB->linear (overlaps with env_tint / spec_raw / gb_norm)
    const bool load_spec = (do_weather || has_metal_override);
    const float4 spec_cur = load_spec ? spec_raw : float4(0.0f, 0.0f, 0.0f, 0.0f);
    const float  spec_a   = spec_cur.a;
    const float  f0_r     = w_decode_f0_ch(spec_cur.r);
    float3 f0 = is_mat44
        ? float3(f0_r, f0_r, f0_r)
        : float3(f0_r, w_decode_f0_ch(spec_cur.g), w_decode_f0_ch(spec_cur.b));

    float3 albedo = w_srgb_to_linear(gb0.rgb);
    albedo = mad(env_tint.a, env_tint.rgb - albedo, albedo);
    bool albedo_dirty = (env_tint.a > 0.0f);

    if (has_metal_override)
    {
        float3 sum_c = saturate(albedo + f0);
        albedo = sum_c * saturate(1.0f - env1208.x);
        f0 = sum_c * env1208.x;
        albedo_dirty = true;
    }

    // 4. Global wetness ramp (wave-uniform)
    const float w376_lo = f16tof32(w376_u & 0xFFFFu);
    const float w504_hi = f16tof32(w504_u >> 16);
    const float wet_inv_span = w_rcp_posinf(asfloat(0xbca3d70au) + (asfloat(0x3f010101u) - w504_hi));
    const float wet_global = saturate(asfloat(0xbca3d70au) * wet_inv_span);
    const float wet_eff = saturate(wet_global * ((e304_x != 0.0f) ? 1.0f : w376_lo));

    // 5. Thin-film iridescence (uniformly gated by cb_env[1208].y > 0)
    if (has_irid)
    {
        const float3 N_irid = w_decode_oct12(gb_norm.yzw);
        const float3 ray_irid = w_pixel_ray(float2(pix), c8, c24, c40, vp.zw);
        const float3 view_dir = ray_irid * (-rsqrt(dot(ray_irid, ray_irid)));

        const float rough = saturate(1.0f - gb_norm.x);
        const float ndv = saturate(dot(N_irid, view_dir));
        const float cos_t = sqrt(max(0.0f, mad(asfloat(0xbf5391fbu), mad(-ndv, ndv, 1.0f), 1.0f)));
        const float e1216 = asfloat(cb_env.Load(1216u));
        const float opd_base = mad(2.25f, rough, 2.25f * e1216);
        const float lut_u = (opd_base * cos_t) * asfloat(0x3eaaaaabu);

        Texture2D<float4> tex_irid = w_tex2d(ud0, 135u);
        const float3 s_lo = mad(tex_irid.SampleLevel(g_s0, float2(lut_u, 0.0f), 0.0f).rgb, 2.0f, -1.0f) * 2.0f;
        const float3 s_hi = mad(tex_irid.SampleLevel(g_s0, float2(lut_u, 1.0f), 0.0f).rgb, 2.0f, -1.0f) * 2.0f;
        const float w324 = asfloat(cb_wet.Load(324u));

        const float omv = 1.0f - ndv;
        const float omv2 = omv * omv;
        const float r12 = mad(asfloat(0x3b149b98u), mad(-omv, omv2 * omv2, 1.0f), omv * (omv2 * omv2));
        const float om_r12 = 1.0f - r12;
        const float om_r12_sq = om_r12 * om_r12;

        const float omc = 1.0f - cos_t;
        const float omc2 = omc * omc;
        const float omc5 = omc * (omc2 * omc2);

        const float ar = w_airy_ch(f0.r, omc5, r12, om_r12, om_r12_sq, s_lo.r, s_hi.r);
        const float ag = w_airy_ch(f0.g, omc5, r12, om_r12, om_r12_sq, s_lo.g, s_hi.g);
        const float ab = w_airy_ch(f0.b, omc5, r12, om_r12, om_r12_sq, s_lo.b, s_hi.b);

        const float t_opd = saturate((opd_base * asfloat(0x3eaaaaabu)) * rcp(w324));
        const float w_irid = env1208.y * (t_opd * t_opd * mad(-2.0f, t_opd, 3.0f));

        const float3 irid_rgb = saturate(float3(
            mad(asfloat(0xbef0f6eau), ab, mad(asfloat(0xbf66690eu), ag, asfloat(0x4017b921u) * ar)),
            mad(asfloat(0x3db56a2au), ab, mad(asfloat(0x3fb67059u), ag, asfloat(0xbf038df8u) * ar)),
            mad(asfloat(0x3f8133eau), ab, mad(asfloat(0xbc70c2e1u), ag, asfloat(0x3bad9c86u) * ar))));
        f0 = mad(irid_rgb - f0, w_irid, f0);
    }

    const bool spec_dirty_uniform = has_metal_override || has_irid;

    // 6. Material wetness sub-parameter decode
    float mat_param_a = 0.0f;
    float mat_param_b = 0.0f;
    float mat_por_bias = 0.0f;
    bool  mat_bit4 = w_mat_bit(kMaskBit4, mat_id_orig);
    if (do_weather)
    {
        if (w_mat_bit(kMaskIsZero, mat_id_orig))
        {
            mat_por_bias = mad(spec_a, 2.0f, -1.0f);
        }
        else if (w_mat_bit(kMaskBit0, mat_id_orig))
        {
            if (w_mat_bit(kMaskBit0And, mat_id_orig))
            {
                uint lo4 = uint(spec_a * 255.0f) & 15u;
                mat_param_b = float(lo4) * asfloat(0x3d888889u);
            }
            else
            {
                mat_param_b = spec_a;
            }
        }
        else if (mat_id_orig == 27u)
        {
            uint hi4 = (uint(spec_a * 255.0f) >> 4) & 15u;
            mat_param_a = float(hi4) * asfloat(0x3d888889u);
        }
        else if (w_mat_bit(kMaskCond631, mat_id_orig))
        {
            if (w_mat_bit(kMaskNo144, mat_id_orig))
            {
                if (spec_a > 0.0f)
                {
                    mat_bit4 = true;
                }
                mat_param_a = max(0.0f, spec_a);
            }
            else
            {
                mat_param_a = spec_a;
            }
        }
    }

    // 7. Wetness albedo darkening
    if (wet_eff > asfloat(0x3ca3d70au))
    {
        albedo_dirty = true;
        if (f_lo3 != 2u && f_lo2 != 1u && w_mat_bit(kMaskNo9344, mat_id_orig))
        {
            const uint3 w432 = cb_wet.Load3(432u);
            const float w432_x = asfloat(w432.x);
            const float w432_y = asfloat(w432.y);
            const float w432_z_lo = f16tof32(w432.z & 0xFFFFu);
            const float w432_z_hi = f16tof32(w432.z >> 16);

            const float f0_max = max(max(f0.r, f0.g), f0.b);
            const float inv_f0 = w_rcp_posinf(mad(asfloat(0x3d23d70au), w432_z_lo, asfloat(0xbd23d70au)));
            const float inv_rg = w_rcp_posinf(w432_x - w432_y);
            const float non_metal = 1.0f - saturate((f0_max + asfloat(0xbd23d70au)) * inv_f0);
            const float rough_w = saturate(((1.0f - gb_norm.x) - w432_y) * inv_rg);
            float base_por = non_metal * rough_w;

            if (mat_bit4 && ((f_lo3 - 3u) < 2u))
            {
                base_por = mad(saturate(mat_param_a + mat_param_a), -base_por, base_por);
            }
            if (w_mat_bit(kMaskBit0, mat_id_orig) && (mat_param_b > 0.0f))
            {
                base_por = 0.0f;
            }
            if (w_mat_bit(kMaskBit3, mat_id_orig))
            {
                base_por = 1.0f;
            }
            const float porosity = saturate(mat_por_bias + base_por);

            const float wet_thresh = f16tof32(cb_wet.Load(476u) >> 16);
            if ((porosity >= wet_thresh) || ((f_lo3 - 3u) < 2u) || ((flags & 72u) != 0u))
            {
                const float2 w416 = asfloat(cb_wet.Load2(416u));
                const uint   w444_u = cb_wet.Load(444u);
                const float  w444_lo = f16tof32(w444_u & 0xFFFFu);
                const float  w444_hi = f16tof32(w444_u >> 16);
                const float  inv_w444 = w_rcp_posinf(w444_hi - w444_lo);

                const float luma = mad(asfloat(0x3d93a92au), albedo.b,
                                       mad(asfloat(0x3e59999au), albedo.r, asfloat(0x3f372474u) * albedo.g));
                const float dark_lo = w432_z_hi - 1.0f;
                const float dark_span = mad(luma, w416.x - w416.y, w416.y - w432_z_hi);
                const float dark_coef = mad(dark_span, porosity, dark_lo);
                const float wet_t = saturate((wet_eff - w444_lo) * inv_w444);
                albedo *= mad(wet_t, dark_coef, 1.0f);
            }
        }
    }

    // 8. 9-tap cross depth-normal reconstruction + mirror-puddle / sheen override
    //    Exact mathematical pre-filter: since base_w in [0,1] and saturate(Ng.z) in [0,1],
    //      thresh_g = saturate(((e1684.z * base_w) * saturate(Ng.z)) * e1684.x)
    //               <= saturate(max(0, e1684.z * e1684.x)) = max_tg,
    //      thresh_n = saturate(e1684.y * thresh_g)
    //               <= saturate(max(0, e1684.y) * max_tg) = max_tn.
    //    Because n_dot_v depends only on gb_norm (already loaded in Burst 1) and pixel ray,
    //    any pixel with n_dot_v > max_tn_safe cannot satisfy (n_dot_v <= thresh_n) and skips
    //    all 12 depth/cam/noise memory loads + 9-tap normal reconstruction with 100% exactness!
    bool  norm_dirty = false;
    float extra_y = 0.0f;
    const bool cond_puddle = do_weather
        && ((f_lo3 != 4u) || (mat_param_a <= 0.0f))
        && (((mat_id_orig | f_lo3) != 0u) || ((mat_a_u8 & 128u) == 0u));

    if (cond_puddle)
    {
        const float4 e1684 = asfloat(cb_env.Load4(1684u));
        const float  max_tg = saturate(max(0.0f, e1684.z * e1684.x));
        const float  max_tn = saturate(max(0.0f, e1684.y) * max_tg);
        const float  max_tn_safe = (max_tn == 0.0f) ? 0.0f : (max_tn * 1.0001f + 1e-6f);

        const float3 ray_p    = w_pixel_ray(float2(pix), c8, c24, c40, vp.zw);
        const float3 N_surf   = w_decode_oct12(gb_norm.yzw);
        const float3 view_dir = ray_p * (-rsqrt(dot(ray_p, ray_p)));
        const float  n_dot_v  = saturate(mad(N_surf.z, view_dir.z, mad(N_surf.x, view_dir.x, w_mul_z(N_surf.y, view_dir.y))));

        if (n_dot_v <= max_tn_safe)
        {
            // Burst 2: raw_d_main + cam_origin first in VMEM FIFO, followed immediately by all 9 depth_hi taps
            const float  raw_d_main = w_tex2d(ud1, 6u).Load(int3(pix_i, 0)).x; // ud1 + 192
            const float3 cam_origin = rage_cbv(ud1, 18u).Load<float3>(192u);

            Texture2D<float4> tex_dhi = w_tex2d(ud0, 110u);
            const int2 max_xy = int2(vp.xy - 1.0f);
            const int x_m2 = clamp(pix_i.x - 2, 0, max_xy.x);
            const int x_m1 = clamp(pix_i.x - 1, 0, max_xy.x);
            const int x_0  = clamp(pix_i.x,     0, max_xy.x);
            const int x_p1 = clamp(pix_i.x + 1, 0, max_xy.x);
            const int x_p2 = clamp(pix_i.x + 2, 0, max_xy.x);
            const int y_m2 = clamp(pix_i.y - 2, 0, max_xy.y);
            const int y_m1 = clamp(pix_i.y - 1, 0, max_xy.y);
            const int y_0  = clamp(pix_i.y,     0, max_xy.y);
            const int y_p1 = clamp(pix_i.y + 1, 0, max_xy.y);
            const int y_p2 = clamp(pix_i.y + 2, 0, max_xy.y);

            const float d_c  = tex_dhi.Load(int3(pix_i, 0)).x;
            const float d_l2 = tex_dhi.Load(int3(x_m2, y_0, 0)).x;
            const float d_l1 = tex_dhi.Load(int3(x_m1, y_0, 0)).x;
            const float d_r1 = tex_dhi.Load(int3(x_p1, y_0, 0)).x;
            const float d_r2 = tex_dhi.Load(int3(x_p2, y_0, 0)).x;
            const float d_u2 = tex_dhi.Load(int3(x_0, y_m2, 0)).x;
            const float d_u1 = tex_dhi.Load(int3(x_0, y_m1, 0)).x;
            const float d_d1 = tex_dhi.Load(int3(x_0, y_p1, 0)).x;
            const float d_d2 = tex_dhi.Load(int3(x_0, y_p2, 0)).x;

            // Launch noise_s as soon as raw_d_main + cam_origin return (before waiting on depth_hi)
            const float  pz1_p1 = c8.y + 1.0f;
            const float  lin_d_main = c8.x * rcp(pz1_p1 - raw_d_main);
            const float3 world_pos  = mad(ray_p, lin_d_main, -cam_origin);

            ByteAddressBuffer cb_w512 = rage_raw_srv(ud0, 16u);
            const float2 w160  = asfloat(cb_w512.Load2(160u));
            const float3 w172  = asfloat(cb_w512.Load3(172u));
            const float  e1544 = asfloat(cb_env.Load(1544u));
            const float4 e1700 = asfloat(cb_env.Load4(1700u));
            const float2 e1716 = asfloat(cb_env.Load2(1716u));

            const float wind_s = mad(w172.z - w172.y, saturate(w_mul_z(w172.x, world_pos.z)), w172.y);
            const float2 noise_uv = float2(
                e1716.x * mad(-(e1544 * (w160.x * wind_s)), e1700.w, world_pos.x),
                e1716.x * mad(-(e1544 * (w160.y * wind_s)), e1700.w, world_pos.y));
            const float noise_s = w_tex2d_arr(ud0, 137u).SampleLevel(g_s3, float3(noise_uv, 0.0f), 0.0f).x;

            // Branchless 2nd-order finite-difference depth-normal reconstruction via incremental ray deltas
            const float err_l = abs(mad(d_l2 * d_l1, rcp(mad(d_l2, 2.0f, -d_l1)), -d_c));
            const float err_r = abs(mad(d_r1 * d_r2, rcp(mad(d_r2, 2.0f, -d_r1)), -d_c));
            const float err_u = abs(mad(d_u2 * d_u1, rcp(mad(d_u2, 2.0f, -d_u1)), -d_c));
            const float err_d = abs(mad(d_d1 * d_d2, rcp(mad(d_d2, 2.0f, -d_d1)), -d_c));

            const float sx = (err_l < err_r) ? -1.0f : 1.0f;
            const float dx_d = (err_l < err_r) ? d_l1 : d_r1;
            const float sy = (err_u < err_d) ? -1.0f : 1.0f;
            const float dy_d = (err_u < err_d) ? d_u1 : d_d1;

            const float lin_dc = w_mul_z(c8.x, rcp(pz1_p1 - d_c));
            const float lin_dx = w_mul_z(c8.x, rcp(pz1_p1 - dx_d));
            const float lin_dy = w_mul_z(c8.x, rcp(pz1_p1 - dy_d));

            const float3 p_c = ray_p * lin_dc;
            const float3 ray_x = mad(sx * (2.0f * vp.z), float3(c8.z, c24.y, c40.x), ray_p);
            const float3 ray_y = mad(-sy * (2.0f * vp.w), float3(c8.w, c24.z, c40.y), ray_p);
            const float3 dpdx = (ray_x * lin_dx - p_c) * sx;
            const float3 dpdy = (ray_y * lin_dy - p_c) * sy;

            const float3 Ng = w_normalize_safe(cross(dpdy, dpdx));

            const float luma = mad(asfloat(0x3d93a92au), albedo.b,
                                   mad(asfloat(0x3e59999au), albedo.r, asfloat(0x3f372474u) * albedo.g));
            const float max_f0 = max(max(f0.r, f0.g), f0.b);
            const float t_luma = saturate((luma - e1700.y) * w_rcp_posinf(e1700.z - e1700.y));
            const float m_luma = mad(e1700.x - 1.0f, t_luma, 1.0f);
            const float t_f0   = saturate((max_f0 + asfloat(0xbda3d70au)) * asfloat(0x402cf915u));
            const float m_f0   = mad(1.0f - e1684.w, t_f0, e1684.w);
            const float base_w = saturate(mad(e1716.y, mad(noise_s, 2.0f, -1.0f), m_luma * m_f0));

            const float ng_dot_v = saturate(mad(Ng.z, view_dir.z, mad(Ng.x, view_dir.x, w_mul_z(Ng.y, view_dir.y))));
            const float thresh_g = saturate(((e1684.z * base_w) * saturate(Ng.z)) * e1684.x);
            const float thresh_n = saturate(e1684.y * thresh_g);

            if ((ng_dot_v <= thresh_g) && (n_dot_v <= thresh_n))
            {
                const float e1724 = asfloat(cb_env.Load(1724u));
                const float3 n_puddle = w_normalize_safe(mad(e1724 * (noise_s * noise_s), view_dir - Ng, Ng));
                uav_norm[pix] = float4(1.0f, w_encode_oct12(n_puddle));
                albedo = float3(0.0f, 0.0f, 0.0f);
                f0 = float3(1.0f, 1.0f, 1.0f);
                mat_a_u8 &= 224u;
                albedo_dirty = true;
                norm_dirty = true;
                extra_y = 1.0f;
            }
        }
    }

    // 9. Write back modified GBuffer UAVs (0 duplicate uav_spec reload; bit-exact no-op skip on uav_extra)
    if (albedo_dirty)
    {
        const float3 srgb_out = w_linear_to_srgb(albedo);
        uav_gbuf0[pix] = float4(srgb_out, float(mat_a_u8 & 255u) * asfloat(0x3b808081u));
    }

    if ((spec_dirty_uniform || norm_dirty) && w_mat_bit(kMaskNo9344, mat_id_orig))
    {
        const float enc_r = w_encode_f0_ch(f0.r);
        if (is_mat44)
        {
            uav_spec[pix] = float4(enc_r, spec_cur.g, spec_cur.b, spec_cur.a);
        }
        else
        {
            uav_spec[pix] = float4(enc_r, w_encode_f0_ch(f0.g), w_encode_f0_ch(f0.b), spec_cur.a);
        }
    }

    if (asuint(ext.y) != asuint(extra_y))
    {
        uav_extra[pix] = float4(ext.x, extra_y, ext.z, ext.w);
    }
}
