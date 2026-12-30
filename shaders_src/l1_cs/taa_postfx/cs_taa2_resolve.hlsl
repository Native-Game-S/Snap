// Clean-room HLSL implementation of TAA2:CS_TAA2_Resolve
// Key: 189706aae8c1... (TAA2:CS_TAA2_Resolve_dcad0c81_Wrapped)
//
// Full-resolution Temporal Anti-Aliasing (TAA2) resolve compute shader (8x8 tile + 1-px halo):
//   1. Cooperatively prefetches a 10x10 neighborhood of current HDR color & depth into LDS,
//      converting each pixel to tone-mapped YCoCg and Helmholtz-Kohlrausch CIE LCH luma.
//   2. Computes 3x3 closest-depth velocity dilation, 3x3 weighted spatial filter, and
//      3x3 YCoCg mean/stddev/min/max variance envelope.
//   3. Evaluates 5-tap Catmull-Rom bicubic history reconstruction, velocity/disocclusion/
//      camera-reprojection adaptive clipping box, and wave-guarded 3x3 thin-feature flicker
//      stabilization.
//   4. Resolves optional auxiliary 4-channel (t1[15]) and 2-channel (t1[16]) temporal masks
//      via 5-tap cross AABB clamping, inverse tone-maps YCoCg -> HDR RGB, and writes resolved
//      output (t1[20]), flicker mask (t1[18]), and either FP16 (t1[17]) or R9G9B9E5 (t1[19]) history.
//
// Wave policy: "no_wave_define" ([numthreads(8, 8, 1)], WARP Wave4 safe; RDNA2/4 selects Wave32
// automatically for this VGPR footprint, matching Oracle's 32-lane WaveActiveAnyTrue scope).

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0); // linear clamp (history / reactive / disocc / flicker)
SamplerState g_samp1 : register(s1, space0); // point clamp (aux4 / aux2 5-tap cross)

groupshared float  gs_depth[10][10];
groupshared float4 gs_ycocg_a[10][10];
groupshared float  gs_luma[10][10];

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

// IEEE-exact R9G9B9E5 shared-exponent packing matching hardware R9G9B9E5_SHAREDEXP
static inline uint pack_r9g9b9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float m = max(max(1.52587890625e-5f, c.r), max(c.g, c.b));
    uint exp_bits = (asuint(m) + 0x07804000u) & 0x7F800000u;
    float bias_f = asfloat(exp_bits);
    uint rb = asuint(bias_f + c.r) & 0x1FFu;
    uint gb = asuint(bias_f + c.g);
    uint bb = asuint(bias_f + c.b);
    return ((exp_bits << 4) + 0x10000000u) | (bb << 18) | (gb << 9) | rb;
}

// Fast polynomial atan2 matching RAGE CIE Lab hue calculation
static inline float fast_atan2_lab(float y, float x)
{
    float ratio = (y == 0.0f) ? 0.0f : (y * rcp(x));
    float ar = abs(ratio);
    bool gt1 = (ar > 1.0f);
    float t = gt1 ? rcp(ar) : ar;
    float t2 = t * t;
    float p = mad(mad(mad(mad(t2, 0.0208350997f, -0.0851330012f), t2, 0.1801410019f), t2, -0.3302994967f), t2, 0.9998660088f);
    float a = gt1 ? mad(-t, p, 1.57079637f) : (t * p);
    if (ratio < 0.0f)
        a = -a;
    if (x < 0.0f)
        a = (y >= 0.0f) ? (a + 3.14159274f) : (a - 3.14159274f);
    else if (x == 0.0f)
        a = (y >= 0.0f) ? 1.57079637f : ((y < 0.0f) ? -1.57079637f : a);
    return a;
}

// Linear HDR RGB -> Helmholtz-Kohlrausch CIE LCH perceived lightness (* 0.01)
static inline float compute_hk_luma(float3 rgb, float tm_scale)
{
    float3 c = rgb * tm_scale;
    float X = mad(0.1804375052f, c.b, mad(0.3575761020f, c.g, 0.4124563932f * c.r));
    float Y = mad(0.0721750036f, c.b, mad(0.7151522040f, c.g, 0.2126729041f * c.r));
    float Z = mad(0.9503040910f, c.b, mad(0.1191919968f, c.g, 0.0193339009f * c.r));

    float Xn = 1.0521885157f * X;
    float Zn = 0.9184423685f * Z;

    float fX = (Xn > 0.0088560004f) ? exp2((1.0f / 3.0f) * log2(abs(Xn))) : mad(8.1933917999f, X, 0.1379310340f);
    float fY = (Y  > 0.0088560004f) ? exp2((1.0f / 3.0f) * log2(abs(Y)))  : mad(7.7870001793f, Y, 0.1379310340f);
    float fZ = (Zn > 0.0088560004f) ? exp2((1.0f / 3.0f) * log2(abs(Zn))) : mad(7.1519107819f, Z, 0.1379310340f);

    float a_star = 500.0f * (fX - fY);
    float b_star = 200.0f * (fY - fZ);
    float C_star = sqrt(mad(b_star, b_star, a_star * a_star));
    float h_rad  = fast_atan2_lab(b_star, a_star);
    float h_deg  = (h_rad >= 0.0f) ? (57.29577637f * h_rad) : mad(h_rad, 57.29577637f, 360.0f);

    float L_star = mad(fY, 116.0f, -16.0f);
    float hk_k   = max(0.0f, mad(fY, -2.90000010f, 2.90000010f)) * C_star;
    float s_hue  = abs(sin((h_deg - 90.0f) * (0.0013888888f * 6.28318548f)));
    return 0.01f * mad(hk_k, mad(s_hue, 0.1159999967f, 0.0850000009f), L_star);
}

static inline float3 rgb_to_ycocg_tm(float3 rgb, float tm_scale)
{
    float Y  = mad(0.25f, rgb.b + rgb.r, 0.5f * rgb.g);
    float Co = 0.5f * (rgb.r - rgb.b);
    float Cg = mad(-0.25f, rgb.b, mad(0.5f, rgb.g, -(0.25f * rgb.r)));
    float inv_tm = rcp(mad(Y, tm_scale, 1.0f));
    return float3(Y, Co, Cg) * inv_tm;
}

static inline float3 ycocg_tm_to_rgb(float3 ycocg_tm, float tm_scale, float out_exp, uint z_op)
{
    float inv_untm = rcp(mad(-ycocg_tm.x, tm_scale, 1.0f));
    float r = ((ycocg_tm.x + ycocg_tm.y) - ycocg_tm.z) * inv_untm;
    float g = (ycocg_tm.x + ycocg_tm.z) * inv_untm;
    float b = ((ycocg_tm.x - ycocg_tm.y) - ycocg_tm.z) * inv_untm;
    return asfloat(asuint(float3(r, g, b)) | z_op) * out_exp;
}

static inline float4 sample_history_bicubic(Texture2D<float4> hist_tex, float2 uv, float2 out_wh, float2 inv_out_wh)
{
    float2 sample_pos = mad(out_wh, uv, -0.5f);
    float2 tc_f       = floor(sample_pos);
    float2 tc1        = tc_f + 0.5f;
    float2 f          = mad(out_wh, uv, -tc1);
    float2 f2         = f * f;
    float2 f3         = f2 * f;

    float2 w0 = mad(f, f, -(0.5f * mad(f, f2, f)));
    // Preserve exact fused mad(1.5, f^3, -2.5*f^2) + 1.0 ordering (prevents DXC -O3 Horner
    // reassociation across 0.5/256 hardware bilinear subpixel quantization boundaries).
    uint   z_op  = (out_wh.x == 0.0f) ? 1u : 0u;
    float2 f3_op = asfloat(asuint(f3) | z_op);
    float2 w1_t  = mad(1.5f, f3_op, -(2.5f * f2));
    float2 w1    = asfloat(asuint(asfloat(asuint(w1_t) | z_op) + 1.0f) | z_op);
    float2 f2mf  = mad(f, f, -f);
    float2 w3    = (0.5f * f) * f2mf;
    float2 w12   = asfloat(asuint(mad(-0.5f * f, f2mf, 1.0f) - w0) | z_op);

    float2 tc0  = (tc_f - 0.5f) * inv_out_wh;
    float2 tc3  = (tc_f + 2.5f) * inv_out_wh;
    float2 tc12 = mad(w12 - w1, rcp(w12), tc1) * inv_out_wh;

    float kw0 = w12.x * w0.y;
    float kw1 = w0.x  * w12.y;
    float kw2 = w12.x * w12.y;
    float kw3 = w3.x  * w12.y;
    float kw4 = w12.x * w3.y;

    float4 s = hist_tex.SampleLevel(g_samp0, float2(tc12.x, tc0.y),  0.0f) * kw0;
    s = mad(hist_tex.SampleLevel(g_samp0, float2(tc0.x,  tc12.y), 0.0f), kw1, s);
    s = mad(hist_tex.SampleLevel(g_samp0, float2(tc12.x, tc12.y), 0.0f), kw2, s);
    s = mad(hist_tex.SampleLevel(g_samp0, float2(tc3.x,  tc12.y), 0.0f), kw3, s);
    s = mad(hist_tex.SampleLevel(g_samp0, float2(tc12.x, tc3.y),  0.0f), kw4, s);

    float inv_wsum = rcp(mad(w12.y, w3.x, mad(w12.y, w12.x, mad(w12.x, w0.y + w3.y, kw1))));
    return max(0.0f, s * inv_wsum);
}

// 32-lane sub-wave reduction: exact match to 32-lane WaveActiveAnyTrue on both Wave32 (b.x)
// and Wave64 (lanes 0..31 -> b.x, lanes 32..63 -> b.y) while remaining WARP Wave4 safe.
static inline bool wave32_half_any(bool cond)
{
    uint4 b = WaveActiveBallot(cond);
    return ((WaveGetLaneIndex() >= 32u) ? b.y : b.x) != 0u;
}

[numthreads(8, 8, 1)]
void CS_TAA2_Resolve(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID, uint flat_tid : SV_GroupIndex)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint lx = gtid.x;
    const uint ly = gtid.y;
    const uint px = (gid.x << 3) + lx;
    const uint py = (gid.y << 3) + ly;

    ByteAddressBuffer cb_taa = rage_raw_srv(t1, 22u);
    const float auto_exp = rage_tex2d_f4(t1, 9u).Load(int3(0, 0, 0)).x;
    const float3 exp_p   = cb_taa.Load<float3>(176u); // .x = reactive_max, .y = exp_mul, .z = exp_add
    const float tm_scale = mad(exp_p.y, auto_exp, exp_p.z);

    // 1. Cooperative 10x10 neighborhood prefetch into LDS
    {
        Texture2D<float4> curr_tex  = rage_tex2d_f4(t1, 7u);
        Texture2D<float4> depth_tex = rage_tex2d_f4(t1, 4u);
        const float inv_exp = rage_raw_srv(t0, 4u).Load<float>(0u);
        const int base_x = int(gid.x << 3) - 1;
        const int base_y = int(gid.y << 3) - 1;

        for (uint idx = flat_tid; idx < 100u; idx += 64u)
        {
            uint ty = idx / 10u;
            uint tx = idx - ty * 10u;
            int2 sc = int2(base_x + int(tx), base_y + int(ty));

            float4 c_raw = max(0.0f, curr_tex.Load(int3(sc, 0)) * inv_exp);
            float  d_raw = depth_tex.Load(int3(sc, 0)).x;

            float3 ycocg_tm = rgb_to_ycocg_tm(c_raw.rgb, tm_scale);
            float  hk_luma  = compute_hk_luma(c_raw.rgb, tm_scale);

            gs_depth[tx][ty]   = d_raw;
            gs_ycocg_a[tx][ty] = float4(ycocg_tm, c_raw.a);
            gs_luma[tx][ty]    = hk_luma;
        }
    }
    GroupMemoryBarrierWithGroupSync();

    // 2. Load parameters & evaluate 3x3 depth dilation, variance, min/max, and weighted filter
    const float4 in_dim   = cb_taa.Load<float4>(0u);   // in_w, in_h, inv_in_w, inv_in_h
    const float4 out_dim  = cb_taa.Load<float4>(32u);  // out_w, out_h, inv_out_w, inv_out_h
    const float4 cam_pos  = cb_taa.Load<float4>(48u);
    const uint4  flags80  = cb_taa.Load<uint4>(80u);   // .x = aux2_nibble, .w = taa_flags
    const float  w0       = cb_taa.Load<float>(108u);
    const float4 w14      = cb_taa.Load<float4>(112u);
    const float4 w58      = cb_taa.Load<float4>(128u);
    const float4 clip_p   = cb_taa.Load<float4>(144u); // blend_min, blend_max, var_gamma, base_blend
    const float  vel_thr  = cb_taa.Load<float>(160u);
    const uint   flick_en = cb_taa.Load<uint>(164u);

    const uint   z_op_linz = (out_dim.x == 0.0f) ? 1u : 0u;
    const float2 curr_uv = asfloat(asuint(float2(float(px) + 0.5f, float(py) + 0.5f) * out_dim.zw) | z_op_linz);
    const float2 in_pos  = curr_uv * in_dim.xy;
    const int2   in_ci   = int2(floor(in_pos));
    const int2   in_max  = int2(int(in_dim.x - 1.0f), int(in_dim.y - 1.0f));

    const float weights[9] = { w0, w14.x, w14.y, w14.z, w14.w, w58.x, w58.y, w58.z, w58.w };

    float best_d = -3.40282347e+38f;
    int2  best_c = int2(0, 0);
    float3 m1 = float3(0.0f, 0.0f, 0.0f);
    float3 m2 = float3(0.0f, 0.0f, 0.0f);
    float3 c_min = float3( 3.40282347e+38f,  3.40282347e+38f,  3.40282347e+38f);
    float3 c_max = float3(-3.40282347e+38f, -3.40282347e+38f, -3.40282347e+38f);
    float4 w_sum_c = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float  w_tot   = 0.0f;

    [unroll]
    for (int dx = 0; dx < 3; ++dx)
    {
        int cx = clamp(in_ci.x + (dx - 1), 0, in_max.x);
        [unroll]
        for (int dy = 0; dy < 3; ++dy)
        {
            int cy = clamp(in_ci.y + (dy - 1), 0, in_max.y);
            int k = dx * 3 + dy;

            float  d = gs_depth[lx + uint(dx)][ly + uint(dy)];
            float4 c = gs_ycocg_a[lx + uint(dx)][ly + uint(dy)];

            if (d > best_d)
            {
                best_d = d;
                best_c = int2(cx, cy);
            }

            m1 += c.xyz;
            m2 = mad(c.xyz, c.xyz, m2);
            c_min = min(c_min, c.xyz);
            c_max = max(c_max, c.xyz);
            w_sum_c = mad(weights[k], c, w_sum_c);
            w_tot += weights[k];
        }
    }

    const float  center_d  = gs_depth[lx + 1u][ly + 1u];
    const float3 mean_c    = m1 * (1.0f / 9.0f);
    const float3 sigma_c   = sqrt(abs(mad(1.0f / 9.0f, m2, -(mean_c * mean_c))));
    const float  inv_wtot  = rcp(max(1.0f, w_tot));
    const float3 filt_c    = clamp(w_sum_c.xyz * inv_wtot, c_min, c_max);
    const float  filt_a    = w_sum_c.w * inv_wtot;

    // 3. Dilated vs center motion vector & reactive/history-weight lookup
    const float4 reactive_s = rage_tex2d_f4(t1, 5u).SampleLevel(g_samp0, curr_uv, 0.0f);
    const bool   is_react3  = (reactive_s.w > 0.0f);

    Texture2D<float4> mv_tex = rage_tex2d_f4(t1, 10u);
    float2 mv_dil_raw = mv_tex.Load(int3(best_c, 0)).xy;
    float2 mv_dil = (abs(mv_dil_raw.x) > 0.01f || abs(mv_dil_raw.y) > 0.01f) ? mv_dil_raw : float2(0.0f, 0.0f);
    float2 mv_ctr_raw = mv_tex.Load(int3(in_ci, 0)).xy;
    float2 mv_ctr = (abs(mv_ctr_raw.x) > 0.01f || abs(mv_ctr_raw.y) > 0.01f) ? mv_ctr_raw : float2(0.0f, 0.0f);

    float mv_dil_uv_len = length(mv_dil * in_dim.zw);
    bool use_center_mv  = is_react3 || (mv_dil_uv_len > abs(vel_thr));
    int2   chosen_c  = use_center_mv ? in_ci : best_c;
    float  chosen_d  = use_center_mv ? center_d : best_d;
    float2 chosen_mv = use_center_mv ? mv_ctr : mv_dil;

    float2 hist_uv = asfloat(asuint(mad(in_dim.zw, chosen_mv, curr_uv)) | z_op_linz);
    float  hist_w_tex = rage_tex2d_f4(t1, 13u).SampleLevel(g_samp0, float2(chosen_c) * in_dim.zw, 0.0f).x;

    // 4. 5-tap Catmull-Rom bicubic history lookup + YCoCg tone-map
    float4 hist_raw = sample_history_bicubic(rage_tex2d_f4(t1, 14u), hist_uv, out_dim.xy, rcp(out_dim.xy));
    float  hist_exp = rage_raw_srv(t0, 7u).Load<float>(0u);
    float3 hist_ycocg = rgb_to_ycocg_tm(hist_raw.rgb * hist_exp, tm_scale);

    // 5. Disocclusion, camera-vs-object motion, and adaptive variance clipping box
    float3 diff_ch = abs(hist_ycocg - filt_c) * auto_exp;
    float  color_diff_t = saturate(4.0f * length(diff_ch));
    float  disocc_base  = mad(-(0.5f * reactive_s.x), color_diff_t, 1.0f);
    float  hist_conf    = disocc_base * hist_w_tex;

    ByteAddressBuffer cb_reproj = rage_raw_srv(t1, 0u);
    float4 rp0 = cb_reproj.Load<float4>(8u);  // z_num, z_den_m1, m00, m01
    float4 rp1 = cb_reproj.Load<float4>(24u); // m02, m10, m11, m12
    float3 rp2 = cb_reproj.Load<float3>(40u); // m20, m21, m22

    // Prevent DXC -O3 fast-math reassociation of (rp0.y + 1.0) - chosen_d into (1.0 - chosen_d) + rp0.y:
    // rp0.y is ~ -1.000015 (reversed-Z), so adding 1.0 first avoids catastrophic cancellation at far depths.
    float rp0_y_p1  = asfloat(asuint(rp0.y + 1.0f) | z_op_linz);
    float inv_den   = asfloat(asuint(rcp(rp0_y_p1 - chosen_d)) | z_op_linz);
    float lin_z     = rp0.x * inv_den;
    float2 ndc  = float2((curr_uv.x - 0.5f) * 2.0f, (0.5f - curr_uv.y) * 2.0f);
    float3 ray  = float3(
        mad(rp0.z, ndc.x, mad(rp0.w, ndc.y, rp1.x)),
        mad(rp1.y, ndc.x, mad(rp1.z, ndc.y, rp1.w)),
        mad(rp2.x, ndc.x, mad(rp2.y, ndc.y, rp2.z)));
    float3 rel_pos = asfloat(asuint(ray * lin_z) | z_op_linz);
    float3 w_pos   = mad(ray, lin_z, cam_pos.xyz);

    ByteAddressBuffer cb_pvp = rage_raw_srv(t1, 21u);
    float4 svp0 = cb_pvp.Load<float4>(416u);
    float4 svp1 = cb_pvp.Load<float4>(432u);
    float4 svp2 = cb_pvp.Load<float4>(448u);
    float4 svp3 = cb_pvp.Load<float4>(464u);
    float3 s_clip_3 = mad(rel_pos.z, float3(svp2.x, svp2.y, svp2.w),
                      mad(rel_pos.y, float3(svp1.x, svp1.y, svp1.w),
                          rel_pos.x * float3(svp0.x, svp0.y, svp0.w)));
    float3 s_clip   = asfloat(asuint(s_clip_3) | z_op_linz) + float3(svp3.x, svp3.y, svp3.w);
    float  s_inv_w  = asfloat(asuint(rcp(s_clip.z)) | z_op_linz);
    float2 s_ndc    = asfloat(asuint(s_clip.xy * s_inv_w) | z_op_linz);
    float2 static_uv = float2(mad(s_ndc.x, 0.5f, 0.5f), mad(s_ndc.y, -0.5f, 0.5f));

    float4 pvp0 = cb_pvp.Load<float4>(352u);
    float4 pvp1 = cb_pvp.Load<float4>(368u);
    float4 pvp2 = cb_pvp.Load<float4>(384u);
    float4 pvp3 = cb_pvp.Load<float4>(400u);
    float3 w_clip = mad(w_pos.z, float3(pvp2.x, pvp2.y, pvp2.w),
                    mad(w_pos.y, float3(pvp1.x, pvp1.y, pvp1.w),
                        w_pos.x * float3(pvp0.x, pvp0.y, pvp0.w))) + float3(pvp3.x, pvp3.y, pvp3.w);
    float w_inv_w = rcp(w_clip.z);
    float2 cam_mv_uv = float2(
        mad(-0.5f, w_clip.x * w_inv_w, mad(out_dim.z, float(px) + 0.5f, -0.5f)),
        mad( 0.5f, w_clip.y * w_inv_w, mad(out_dim.w, float(py) + 0.5f, -0.5f)));

    float2 obj_mv_px = asfloat(asuint((hist_uv - static_uv) * in_dim.xy) | z_op_linz);
    float  obj_mv_len = max(1e-6f, length(asfloat(asuint(obj_mv_px * float2(2560.0f, 1440.0f)) | z_op_linz) * in_dim.zw));
    float2 cam_mv_px = cam_mv_uv * in_dim.xy;
    float  cam_mv_len = max(1e-6f, length(cam_mv_px * float2(2560.0f, 1440.0f) * in_dim.zw));

    int2 in_trunc = int2(in_pos);
    uint mat_flag = asuint(rage_tex2d_f4(t0, 11u).Load(int3(in_trunc, 0)).y);
    float obj_denom = asfloat(asuint(((mat_flag & 23u) == 16u) ? 0.1f : 5.0f) | z_op_linz);
    float mot_t = max(saturate(obj_mv_len * rcp(obj_denom)), saturate(0.05f * cam_mv_len));

    float box_lo = is_react3 ? 1.0f : ((((flags80.w >> 2) & 1u) == 1u) ? 2.5f : 2.0f);
    float box_hi = is_react3 ? 0.5f : 1.0f;
    float box_s  = mad(mot_t, box_hi - box_lo, box_lo);

    float4 dg4 = rage_tex2d_f4(t1, 11u).GatherRed(g_samp0, curr_uv);
    float  disocc_m = saturate(10.0f * max(max(dg4.x, dg4.y), max(dg4.z, dg4.w)));
    box_s = mad(disocc_m, 0.5f - box_s, box_s);
    box_s = mad(min(exp_p.x, box_s) - box_s, reactive_s.z, box_s);
    box_s = mad(0.25f - box_s, saturate(length(cam_mv_px) * (is_react3 ? 1.0f : 0.0f)), box_s);

    float  eff_conf = mad(min(clip_p.x, hist_conf) - hist_conf, is_react3 ? 1.0f : 0.0f, hist_conf);
    float  vel_len_chosen = max(1e-6f, length(chosen_mv * float2(2560.0f, 1440.0f) * in_dim.zw));
    float  near_fac = saturate(mad(1.0f / 15.0f, -lin_z, 1.0f));
    box_s = mad(saturate(0.01f * vel_len_chosen) * (0.25f - box_s), near_fac, box_s);

    float3 half_ext = mad(clip_p.z * sigma_c, box_s, 1e-8f);
    float3 h_off = hist_ycocg - mean_c;
    float3 abs_r = abs(h_off) * rcp(half_ext);
    float  max_r = max(max(abs_r.x, abs_r.y), abs_r.z);
    float3 clipped_hist = (max_r > 1.0f) ? mad(h_off, rcp(max_r), mean_c) : hist_ycocg;

    // 6. Wave-guarded 3x3 thin-feature / flicker detector
    const uint4 reset_pack  = cb_taa.Load<uint4>(96u); // .x = reset_flag, .z = pack_r9g9b9e5
    const bool  is_sky      = (center_d == 0.0f);
    const float react_z10   = saturate(10.0f * reactive_s.z);
    const float vel_raw_px  = max(1e-6f, length(mv_ctr * float2(2560.0f, 1440.0f) * in_dim.zw));
    const float vel_ctr_len = saturate(vel_raw_px);
    const float reset_f     = max(0.0f, float(reset_pack.x));

    // Native PC live toggle (`g_rage_reserved.x & 1`, 0 = 0-ULP Xbox Oracle exact path):
    // Strict distant static non-disoccluded thin-line gate (zero ghosting on moving objects/near-field).
    const bool  pc_thin_aa      = (g_rage_reserved.x & 1u) != 0u;
    const bool  is_static_clean = pc_thin_aa
        && !is_sky
        && !is_react3
        && (disocc_m <= 0.0f)
        && (reactive_s.x <= 0.0f)
        && (obj_mv_len < 0.15f)
        && (hist_w_tex > 0.9f)
        && (lin_z > 20.0f);
    const float vel_eff       = is_static_clean ? saturate(vel_raw_px * (1.0f / 3.0f)) : vel_ctr_len;
    const float react_z10_eff = is_static_clean ? min(react_z10, 0.35f) : react_z10;

    float flicker_out  = 0.0f;
    float hist_alpha   = 0.0f;
    float hist_lerp_w  = reset_f;
    float flicker_hit  = 0.0f;

    bool run_flicker = (flick_en != 0u) && wave32_half_any(vel_eff < 1.0f) && wave32_half_any(!is_sky);
    if (run_flicker)
    {
        float2 mv_ctr_uv = mad(in_dim.zw, mv_ctr, curr_uv);
        float prev_flick = rage_tex2d_f4(t1, 3u).SampleLevel(g_samp0, mv_ctr_uv, 0.0f).x;

        float l[9];
        float l_min =  3.40282347e+38f;
        float l_max = -3.40282347e+38f;
        float l_sum = 0.0f;
        float l_sq  = 0.0f;

        [unroll]
        for (uint dx = 0u; dx < 3u; ++dx)
        {
            [unroll]
            for (uint dy = 0u; dy < 3u; ++dy)
            {
                float lv = gs_luma[lx + dx][ly + dy];
                l[dx * 3u + dy] = lv;
                l_min = min(l_min, lv);
                l_max = max(l_max, lv);
                l_sum += lv;
                l_sq  = mad(lv, lv, l_sq);
            }
        }

        float inv_lr = rcp(l_max - l_min);
        float l_ctr  = l[4];
        uint  sim_mask = 16u;
        [unroll]
        for (uint k = 0u; k < 9u; ++k)
        {
            if (k != 4u)
            {
                float rel = abs(l[k] - l_ctr) * inv_lr;
                if (!(rel > 0.75f))
                    sim_mask |= (1u << k);
            }
        }

        bool is_thin = !is_react3
            && (sim_mask != 16u)
            && ((sim_mask & 54u)  != 54u)
            && ((sim_mask & 27u)  != 27u)
            && ((sim_mask & 216u) != 216u)
            && ((sim_mask & 432u) != 432u)
            && ((sim_mask & 495u) != 495u);

        float l_mean = l_sum * (1.0f / 9.0f);
        float l_std  = sqrt(abs(mad(1.0f / 9.0f, l_sq, -(l_mean * l_mean))));
        float cur_fl = saturate(saturate(3.0f * l_std) * (is_thin ? 1.0f : 0.0f));
        float fl_blend = clamp(eff_conf, 0.0f, 0.95f);
        float fl_accum = mad(fl_blend, prev_flick - cur_fl, cur_fl);

        bool cam_moved = (abs(cam_pos.x) > 0.0f) || (abs(cam_pos.y) > 0.0f) || (abs(cam_pos.z) > 0.0f) || (abs(cam_pos.w) > 0.0f);
        float sky_sup  = (is_sky && cam_moved) ? 1.0f : 0.0f;
        float suppress = max(max(max(0.1f * (is_thin ? 1.0f : 0.0f), react_z10_eff), (disocc_m > 0.0f) ? 1.0f : 0.0f),
                             max(max(vel_eff, sky_sup), (reactive_s.x > 0.0f) ? 1.0f : 0.0f));

        hist_alpha  = (1.0f - suppress) * (hist_raw.a + (1.0f / 3.0f));
        flicker_out = saturate(hist_alpha) * fl_accum;
        flicker_hit = (flicker_out > 0.1f) ? 1.0f : 0.0f;
        hist_lerp_w = max(reset_f, flicker_hit);
    }

    // 7. Temporal blend in tone-mapped YCoCg -> inverse tone-map to HDR RGB
    float3 resolved_ycocg = mean_c;
    if (hist_uv.x >= 0.0f && hist_uv.x <= 1.0f && hist_uv.y >= 0.0f && hist_uv.y <= 1.0f)
    {
        float depth_fade = saturate(mad(499.999969f, -chosen_d, 1.0f));
        float vel_fade   = saturate(mad(10.0f, -vel_len_chosen, 1.0f));
        float max_b = mad(vel_fade * depth_fade, clip_p.y - clip_p.x, clip_p.x);
        float cur_b = clip_p.w * eff_conf;
        float b_cap = mad(mad(0.98f, cur_b, -max_b), flicker_hit, max_b);
        if (is_static_clean && vel_raw_px > 0.05f)
        {
            b_cap = min(b_cap, 0.94f);
        }
        float blend_w = clamp(cur_b, 0.0f, b_cap);

        float3 curr_blend = mad(cur_b, filt_c - mean_c, mean_c);
        float  h_unclip_w = (hist_lerp_w * eff_conf) * saturate(mad(obj_mv_len, -2.0f, 1.0f));
        if (is_static_clean && vel_raw_px > 0.05f)
        {
            h_unclip_w = min(h_unclip_w, 0.65f * (1.0f - vel_eff));
        }
        float3 hist_final = mad(h_unclip_w, hist_ycocg - clipped_hist, clipped_hist);
        resolved_ycocg = mad(blend_w, hist_final - curr_blend, curr_blend);
    }

    const float  out_exp = rage_raw_srv(t0, 4u).Load<float>(4u);
    const float3 out_rgb = ycocg_tm_to_rgb(resolved_ycocg, tm_scale, out_exp, z_op_linz);

    // 8. Optional auxiliary 4-channel & 2-channel temporal masks
    float4 out_aux4 = float4(0.0f, 0.0f, 0.0f, 0.0f);
    float2 out_aux2 = float2(0.0f, 0.0f);
    const uint2 aux_en_cfg = cb_taa.Load<uint2>(72u);
    if (aux_en_cfg.x != 0u)
    {
        Texture2D<float4> aux_flg_tex = rage_tex2d_f4(t1, 1u);
        uint aux_flg = asuint(aux_flg_tex.Load(int3(in_trunc, 0)).y);
        float2 aux_uv = (((aux_flg >> 7) & 1u) == 1u) ? curr_uv : hist_uv;
        int2   aux_ic = int2(aux_uv * in_dim.xy);

        uint raw4 = asuint(rage_tex2d_f4(t1, 2u).Load(int3(aux_ic, 0)).x);
        if (int(aux_en_cfg.y) < 0)
        {
            out_aux4 = saturate(float4(
                float(raw4 & 15u),
                float((raw4 >> 4) & 15u),
                float((raw4 >> 8) & 15u),
                float((raw4 >> 12) & 15u)) * (1.0f / 15.0f));
        }
        else
        {
            float v = saturate(float(raw4 & 255u) * (1.0f / 255.0f));
            out_aux4 = float4(v, v, v, v);
        }

        if (reset_pack.x == 0u)
        {
            Texture2D<float4> a4_tex = rage_tex2d_f4(t1, 12u);
            float4 c0 = a4_tex.SampleLevel(g_samp1, curr_uv, 0.0f);
            float4 c1 = a4_tex.SampleLevel(g_samp1, float2(curr_uv.x, curr_uv.y - in_dim.w), 0.0f);
            float4 c2 = a4_tex.SampleLevel(g_samp1, float2(curr_uv.x - in_dim.z, curr_uv.y), 0.0f);
            float4 c3 = a4_tex.SampleLevel(g_samp1, float2(curr_uv.x + in_dim.z, curr_uv.y), 0.0f);
            float4 c4 = a4_tex.SampleLevel(g_samp1, float2(curr_uv.x, curr_uv.y + in_dim.w), 0.0f);
            float4 mn4 = min(min(min(c0, c1), c2), min(c3, c4));
            float4 mx4 = max(max(max(c0, c1), c2), max(c3, c4));
            float  b4  = cb_taa.Load<float>(84u);
            out_aux4 = mad(b4, clamp(out_aux4, mn4, mx4) - c0, c0);
        }

        uint raw2 = asuint(rage_tex2d_f4(t1, 8u).Load(int3(aux_ic, 0)).x);
        if (int(flags80.x) < 0)
        {
            out_aux2 = saturate(float2(float(raw2 & 15u), float((raw2 >> 4) & 15u)) * (1.0f / 15.0f));
        }
        else
        {
            float v = saturate(float(raw2 & 255u) * (1.0f / 255.0f));
            out_aux2 = float2(v, v);
        }

        if (reset_pack.x == 0u)
        {
            Texture2D<float4> a2_tex = rage_tex2d_f4(t1, 6u);
            float2 c0 = a2_tex.SampleLevel(g_samp1, curr_uv, 0.0f).xy;
            float2 c1 = a2_tex.SampleLevel(g_samp1, float2(curr_uv.x, curr_uv.y - in_dim.w), 0.0f).xy;
            float2 c2 = a2_tex.SampleLevel(g_samp1, float2(curr_uv.x - in_dim.z, curr_uv.y), 0.0f).xy;
            float2 c3 = a2_tex.SampleLevel(g_samp1, float2(curr_uv.x + in_dim.z, curr_uv.y), 0.0f).xy;
            float2 c4 = a2_tex.SampleLevel(g_samp1, float2(curr_uv.x, curr_uv.y + in_dim.w), 0.0f).xy;
            float2 mn2 = min(min(min(c0, c1), c2), min(c3, c4));
            float2 mx2 = max(max(max(c0, c1), c2), max(c3, c4));
            float  b2  = cb_taa.Load<float>(88u);
            out_aux2 = mad(b2, clamp(out_aux2, mn2, mx2) - c0, c0);
        }
    }

    // 9. Store outputs
    const uint2 out_px = uint2(px, py);
    rage_rwtex2d_f4(t1, 20u)[out_px] = float4(out_rgb, filt_a);

    if (flick_en != 0u)
        rage_rwtex2d_f4(t1, 18u)[out_px] = float4(flicker_out, flicker_out, flicker_out, flicker_out);

    if (reset_pack.z != 0u)
    {
        float p_f = asfloat(pack_r9g9b9e5(out_rgb));
        rage_rwtex2d_f4(t1, 19u)[out_px] = float4(p_f, p_f, p_f, p_f);
    }
    else
    {
        rage_rwtex2d_f4(t1, 17u)[out_px] = float4(out_rgb, hist_alpha);
    }

    rage_rwtex2d_f4(t1, 15u)[out_px] = out_aux4;
    rage_rwtex2d_f4(t1, 16u)[out_px] = float4(out_aux2.x, out_aux2.y, out_aux2.x, out_aux2.x);
}
