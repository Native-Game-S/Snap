// Clean-room HLSL implementation of postfx:PS_CompositeNMB
// Key: 348a8c9ed159... (PS_CompositeNMB_97148495_Wrapped)
//
// Full-screen final compositing & color-grading pixel shader (1 draw/frame, 0 loops):
//   1. Composite premultiplied UI/HUD/FX overlay over scene color.
//   2. Apply adaptive vertical & horizontal 3-stop artistic screen gradients.
//   3. Optional soft-elliptical radial blur/transition blend.
//   4. Apply scene exposure scale & optional local auto-exposure adaptation (manual or curve LUT).
//   5. Optional inner elliptical radial tint vignette.
//   6. Tone-mapping path:
//      - Legacy rational filmic curve (Hable/Uncharted2) + OETF when LUT pipeline disabled, OR
//      - Bilateral-grid local tone mapping + blue-noise jittered bloom + optional power shaper
//        + optional 1D curve shaper + Base 3D LUT + depth-masked Dual Grading 3D LUTs + Final 3D LUT.
//   7. Optional outer elliptical vignette (linear or Reinhard-compressed blend).
//   8. Scotopic/low-light chromatic tint + optional lens dirt overlay.
//   9. Blue-noise dithering (uniform or triangular PDF) + luma packed in alpha.

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0);
SamplerState g_samp1 : register(s1, space0);
SamplerState g_samp2 : register(s2, space0);

static inline Texture1D<float4> rage_tex1d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX1D)];
}

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture3D<float4> rage_tex3d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX3D)];
}

static inline Texture2DArray<float4> rage_tex2darr_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D_ARR)];
}

static inline Buffer<float4> rage_tbuf_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TYPED_BUF)];
}

static inline float eval_soft_ellipse_mask(ByteAddressBuffer cb_postfx, float2 uv)
{
    float4 e0 = cb_postfx.Load<float4>(592u);
    float4 e1 = cb_postfx.Load<float4>(624u);
    float4 e2 = cb_postfx.Load<float4>(640u);

    float2 d = uv - e0.xy;
    float2 p = float2(dot(d, e1.xy), dot(d, e1.zw)) * e0.zw;
    float t = max(0.0f, (dot(p, p) - e2.x) * e2.w);
    if (t < 1.0f)
        return 1.0f - exp2(-10.0f * t);

    float tail = (t - 1.0f > 0.0f) ? exp2(10.0f * (t - 2.0f)) : 0.0f;
    return 0.9980499744415283f + tail;
}

static inline float eval_auto_ev(
    ByteAddressBuffer cb_postfx,
    Texture1D<float4> ev_curve_tex,
    float lum_val,
    bool use_auto_ev_buf,
    float4 ev_lut_p,
    float4 ev_clamp_bias)
{
    float ev;
    if (!use_auto_ev_buf)
    {
        float4 ev_c = cb_postfx.Load<float4>(900u);
        ev = ev_c.x * (0.6931471824645996f * log2(lum_val + ev_c.z))
           + (ev_c.y + (ev_c.w * lum_val - 10.0f));
    }
    else
    {
        float target_key = cb_postfx.Load<float>(1024u);
        ev = log2(target_key * rcp(max(9.999999974752427e-07f, lum_val)));
        float curve_val;
        if (cb_postfx.Load<uint>(1036u) != 0u)
        {
            curve_val = cb_postfx.Load<float>(1032u);
        }
        else
        {
            float clamped_ev = clamp(ev, ev_lut_p.x, ev_lut_p.y);
            float diff = clamped_ev - ev_lut_p.x;
            float u = (diff == 0.0f) ? 0.0f : (diff * rcp(ev_lut_p.y - ev_lut_p.x));
            curve_val = clamp(ev_curve_tex.SampleLevel(g_samp1, u, 0.0f).x, ev_lut_p.z, ev_lut_p.w);
        }
        ev = cb_postfx.Load<float>(1028u) * curve_val + ev;
    }

    ev = clamp(ev, ev_clamp_bias.x, ev_clamp_bias.y);
    float sgn = (ev > 0.0f) ? 1.0f : ((ev < 0.0f) ? -1.0f : 0.0f);
    ev = clamp(ev_clamp_bias.z + (ev_clamp_bias.w * abs(ev) * sgn + ev), ev_clamp_bias.x, ev_clamp_bias.y);
    return ev;
}

static inline float eval_1d_shaper(
    Texture1D<float4> shaper_tex,
    float val,
    float4 bounds,
    float2 uv_xform,
    float2 slopes)
{
    if (val < bounds.x)
        return slopes.x * (val - bounds.x) + bounds.z;
    if (val > bounds.y)
        return slopes.y * (val - bounds.y) + bounds.w;
    return shaper_tex.SampleLevel(g_samp1, uv_xform.x * val + uv_xform.y, 0.0f).x;
}

struct PSInput
{
    float4 sv_pos : SV_Position;
    float4 tc0    : TEXCOORD0;
    float  tc1    : TEXCOORD1;
};

float4 PS_CompositeNMB(PSInput inp) : SV_Target0
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const float2 uv = inp.tc0.xy;
    const float  base_exposure = inp.tc0.z;
    const float  base_ev = inp.tc1;
    const float3 kLuma = float3(0.21250000596046448f, 0.715399980545044f, 0.07209999859333038f);

    ByteAddressBuffer cb_postfx = rage_raw_srv(t1, 42u);
    uint use_lut_pipeline = cb_postfx.Load<uint>(1300u);
    bool use_1d_shaper = (use_lut_pipeline != 0u) && (cb_postfx.Load<uint>(1280u) != 0u);
    bool use_auto_ev_buf = (cb_postfx.Load<uint>(1040u) != 0u);

    // Linearize scene depth (used by depth-masked 3D LUT grading)
    float4 p784 = cb_postfx.Load<float4>(784u);
    float2 depth_proj = cb_postfx.Load<float2>(8u);
    float raw_depth = rage_tex2d_f4(t1, 32u).SampleLevel(g_samp0, uv, 0.0f).x;
    float lin_z = (depth_proj.x == 0.0f) ? 0.0f : (depth_proj.x * rcp((depth_proj.y + 1.0f) - raw_depth));

    // Stage 1: Base scene color + premultiplied overlay
    float3 scene = rage_tex2d_f4(t1, 38u).Sample(g_samp1, uv).rgb;
    float4 ovl   = rage_tex2d_f4(t1, 10u).SampleLevel(g_samp0, uv, 0.0f);
    float3 col   = (1.0f - ovl.a) * scene + ovl.rgb;

    // Stage 2: Adaptive vertical & horizontal 3-stop screen gradients
    float4 g0 = cb_postfx.Load<float4>(656u);
    float4 g1 = cb_postfx.Load<float4>(672u);
    float4 g2 = cb_postfx.Load<float4>(688u);
    float4 g3 = cb_postfx.Load<float4>(704u);
    float4 g4 = cb_postfx.Load<float4>(720u);
    float4 g5 = cb_postfx.Load<float4>(736u);
    float4 g6 = cb_postfx.Load<float4>(752u);
    float4 g7 = cb_postfx.Load<float4>(768u);
    float grad_min = cb_postfx.Load<float>(800u);

    Texture2D<float4> grad_adapt_tex = rage_tex2d_f4(t1, 4u);
    float3 ga_v = grad_adapt_tex.Load(int3(2, 0, 0)).xyz;
    float tv_top = saturate(g0.w + saturate(g3.y * uv.y));
    float tv_bot = saturate(saturate(g3.x * saturate(uv.y - g1.w)) - g2.w);
    float3 vc0 = max(grad_min, g3.z * ga_v.x + g0.xyz);
    float3 vc1 = max(grad_min, g3.w * ga_v.y + g1.xyz);
    float3 vc2 = max(grad_min, g4.x * ga_v.z + g2.xyz);
    float3 vmid = lerp(vc1, 0.5f * (vc0 + vc2), p784.z);
    float3 v_grad = lerp(lerp(vc0, vmid, tv_top), lerp(vmid, vc2, tv_bot), uv.y);

    float3 ga_h = grad_adapt_tex.Load(int3(3, 0, 0)).xyz;
    float th_left  = saturate(g5.x + saturate(g7.z * uv.x));
    float th_right = saturate(saturate(g7.y * saturate(uv.x - g6.x)) - g7.x);
    float3 hc0 = max(grad_min, g7.w   * ga_h.x + g4.yzw);
    float3 hc1 = max(grad_min, p784.x * ga_h.y + g5.yzw);
    float3 hc2 = max(grad_min, p784.y * ga_h.z + g6.yzw);
    float3 hmid = lerp(hc1, 0.5f * (hc0 + hc2), p784.w);
    float3 h_grad = lerp(lerp(hc0, hmid, th_left), lerp(hmid, hc2, th_right), uv.x);

    col = (col * v_grad) * h_grad;

    // Stage 3: Optional elliptical radial blur/blend overlay
    float2 blur_p = cb_postfx.Load<float2>(80u);
    if (asuint(blur_p.x) != 0u)
    {
        float radial_w = cb_postfx.Load<float>(620u);
        float radial_m = (asuint(radial_w) != 0u) ? (radial_w * eval_soft_ellipse_mask(cb_postfx, uv)) : 0.0f;
        float blend = saturate(saturate(radial_m) * blur_p.y + blur_p.x);
        float3 blur_c = rage_tex2d_f4(t1, 36u).Sample(g_samp1, uv).rgb;
        col = lerp(col, blur_c, blend);
    }

    // Stage 4: Scene exposure scaling & local auto-exposure adaptation
    float scene_scale = rage_raw_srv(t0, 4u).Load<float>(0u);
    col *= scene_scale;

    float lum = dot(col, kLuma);
    float lum_inv_factor = 0.03999999910593033f * rcp(lum + 0.03999999910593033f);

    float2 exp_w;
    if (use_auto_ev_buf)
        exp_w = saturate(rage_tbuf_f4(t1, 0u).Load(0).xy);
    else
        exp_w = saturate(cb_postfx.Load<float2>(1000u));

    float exposure = base_exposure;
    if ((asuint(exp_w.x) | asuint(exp_w.y)) != 0u)
    {
        float3 adapt_rgb = rage_tex2d_f4(t1, 8u).Sample(g_samp1, uv).rgb * scene_scale;
        float2 adapt_clamp = cb_postfx.Load<float2>(1076u);
        float adapt_lum = clamp(dot(adapt_rgb, kLuma), adapt_clamp.x, adapt_clamp.y);

        float4 ev_lut_p      = cb_postfx.Load<float4>(1008u);
        float4 ev_clamp_bias = cb_postfx.Load<float4>(1056u);
        Texture1D<float4> ev_curve_tex = rage_tex1d_f4(t1, 14u);

        float ev1 = lerp(base_ev, eval_auto_ev(cb_postfx, ev_curve_tex, adapt_lum, use_auto_ev_buf, ev_lut_p, ev_clamp_bias), exp_w.x);
        float ev2 = lerp(ev1,     eval_auto_ev(cb_postfx, ev_curve_tex, lum,       use_auto_ev_buf, ev_lut_p, ev_clamp_bias), exp_w.y);
        exposure = exp2(ev2);
    }

    // Stage 5: Optional inner elliptical radial tint
    float4 v_in = cb_postfx.Load<float4>(608u);
    if (asuint(v_in.w) != 0u)
    {
        float w = v_in.w * eval_soft_ellipse_mask(cb_postfx, uv);
        col = lerp(col, col * v_in.xyz, w);
    }

    // Stage 6: Filmic tonemap vs Bilateral-grid + Bloom + 3D LUT pipeline
    if (use_lut_pipeline == 0u)
    {
        Buffer<float4> filmic_buf = rage_tbuf_f4(t1, 1u);
        float3 fp0 = filmic_buf.Load(0).xyz;
        float4 fp1 = filmic_buf.Load(1);
        float3 x = max(0.0f, col * exposure);
        float3 num = (x * fp0.x + fp1.x) * x + fp1.y;
        float3 den = (x * fp0.x + fp0.y) * x + fp1.z;
        float3 ratio = num * rcp(den) - fp1.w;
        col = saturate((fp0.z == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (ratio * fp0.z));
    }
    else
    {
        // 6.1 Optional bilateral-grid local tone mapping
        float local_scale = 1.0f;
        if (cb_postfx.Load<uint>(960u) != 0u)
        {
            float2 l_minmax = grad_adapt_tex.Load(int3(4, 0, 0)).yz;
            float4 bg_p = cb_postfx.Load<float4>(964u);
            float log_exp = log2(base_exposure);
            float log_lum = log2(lum + 9.99999993922529e-09f);
            float log_min = log2(l_minmax.x + 9.99999993922529e-09f);
            float log_max = log2(l_minmax.y + 9.99999993922529e-09f);
            float z_coord = (0.96875f * (log_lum - log_min)) * rcp(max(9.99999993922529e-09f, log_max - log_min)) + 0.015625f;

            float2 bg = rage_tex3d_f4(t1, 37u).Sample(g_samp1, float3(uv, z_coord)).xy;
            float avg_l = rage_tex2d_f4(t1, 29u).Sample(g_samp1, uv).x;
            float base_l = (bg.y < 0.0010000000474974513f) ? avg_l : ((bg.x == 0.0f) ? 0.0f : (bg.x * rcp(bg.y)));
            float base_shifted = bg_p.w * (avg_l - base_l) + (base_l + log_exp);
            float log_ev_lum = log_exp + log_lum;
            float diff_mid = base_shifted + 2.473931074142456f;
            float slope = (diff_mid > 0.0f) ? bg_p.y : bg_p.x;
            local_scale = exp2(slope * diff_mid + (bg_p.z * (log_ev_lum - base_shifted) + (-2.473931074142456f - log_ev_lum)));
        }

        // 6.2 Blue-noise jittered bloom + exposure
        uint frame_idx = rage_raw_srv(t0, 6u).Load<uint>(1520u);
        int2 ipos = int2(int(inp.sv_pos.x), int(inp.sv_pos.y));
        float2 bloom_p = cb_postfx.Load<float2>(64u);
        uint pow_enable = cb_postfx.Load<uint>(1316u);
        float lut_size = cb_postfx.Load<float>(1320u);
        float2 inv_res = rage_raw_srv(t1, 41u).Load<float2>(64u);

        Texture2DArray<float4> bn_tex = rage_tex2darr_f4(t0, 21u);
        int bn_slice = int(frame_idx & 31u);
        float bn0 = bn_tex.Load(int4(ipos.x & 63, ipos.y & 63, bn_slice, 0)).x;
        float bn1 = bn_tex.Load(int4(ipos.y & 63, ipos.x & 63, bn_slice, 0)).x;
        float2 bloom_uv = (inv_res * bloom_p.y) * (float2(bn0, bn1) * 2.0f - 1.0f) + uv;
        float3 bloom = rage_tex2d_f4(t1, 39u).Sample(g_samp2, bloom_uv).rgb * scene_scale;

        float3 hdr = max(0.0f, (bloom_p.x * bloom + local_scale * col) * base_exposure);

        // 6.3 Optional power-law contrast curve
        if (pow_enable != 0u)
        {
            float2 pc = cb_postfx.Load<float2>(1308u);
            float inv_piv = rcp(pc.y);
            float3 norm_c = float3(
                (hdr.x == 0.0f) ? 0.0f : (hdr.x * inv_piv),
                (hdr.y == 0.0f) ? 0.0f : (hdr.y * inv_piv),
                (hdr.z == 0.0f) ? 0.0f : (hdr.z * inv_piv));
            float3 p_exp = (pc.x == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (pc.x * log2(norm_c));
            float3 curved = exp2(p_exp);
            hdr = (pc.y == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (pc.y * curved);
        }

        // 6.4 Optional 1D piecewise-linear + LUT shaper
        if (use_1d_shaper)
        {
            float4 sh_bounds = cb_postfx.Load<float4>(1328u);
            float2 sh_uv     = cb_postfx.Load<float2>(1284u);
            float2 sh_slopes = cb_postfx.Load<float2>(1344u);
            Texture1D<float4> shaper_tex = rage_tex1d_f4(t1, 22u);
            hdr.x = eval_1d_shaper(shaper_tex, hdr.x, sh_bounds, sh_uv, sh_slopes);
            hdr.y = eval_1d_shaper(shaper_tex, hdr.y, sh_bounds, sh_uv, sh_slopes);
            hdr.z = eval_1d_shaper(shaper_tex, hdr.z, sh_bounds, sh_uv, sh_slopes);
        }

        // 6.5 Base 3D LUT + optional depth-masked dual grading 3D LUTs + Final 3D LUT
        float3 base_lut_uv = 0.06926407665014267f * log2(hdr + 0.00310505204834044f) + 0.592205286026001f;
        float3 graded = rage_tex3d_f4(t1, 18u).SampleLevel(g_samp1, base_lut_uv, 0.0f).rgb;

        ByteAddressBuffer cb_grading = rage_raw_srv(t1, 3u);
        if (cb_grading.Load<int>(0u) >= 1)
        {
            float4 d0 = cb_grading.Load<float4>(16u);
            float4 d1 = cb_grading.Load<float4>(32u);
            float2 d2 = cb_grading.Load<float2>(48u);

            float3 g1_uv = 0.9696969985961914f * graded + 0.01515151560306549f;
            float3 g1_col = rage_tex3d_f4(t1, 24u).SampleLevel(g_samp1, g1_uv, 0.0f).rgb;
            float w1 = (lin_z < d0.z) ? saturate((lin_z - d0.x) * d0.y) : saturate(1.0f - (lin_z - d0.z) * d0.w);
            w1 = saturate(w1 + d1.x);
            graded = lerp(graded, g1_col, w1);

            float3 g2_uv = 0.9696969985961914f * graded + 0.01515151560306549f;
            float3 g2_col = rage_tex3d_f4(t1, 6u).SampleLevel(g_samp1, g2_uv, 0.0f).rgb;
            float w2 = (lin_z < d1.w) ? saturate((lin_z - d1.y) * d1.z) : saturate(1.0f - (lin_z - d1.w) * d2.x);
            w2 = saturate(w2 + d2.y);

            float3 mask_rgb = rage_tex2d_f4(t1, 35u).Sample(g_samp1, uv).rgb;
            float mask_luma = dot(mask_rgb, float3(0.2125999927520752f, 0.7152000069618225f, 0.0722000002861023f));
            graded = ((g2_col - graded) * w2) * mask_luma + graded;
        }

        float3 lin_g = 0.18000000715255737f * exp2(14.0f * (graded + (-0.4183773100376129f))) + 1.0000000116860974e-07f;
        float3 final_u = 0.0714285746216774f * log2(lin_g) + 0.5950866937637329f;
        float inv_sz = rcp(lut_size);
        float sz_m1 = lut_size - 1.0f;
        float s_f = (sz_m1 == 0.0f) ? 0.0f : (sz_m1 * inv_sz);
        col = rage_tex3d_f4(t1, 31u).SampleLevel(g_samp1, final_u * s_f + 0.5f * inv_sz, 0.0f).rgb;
    }

    // Stage 7: Optional outer elliptical vignette
    float4 v_out = cb_postfx.Load<float4>(544u);
    if (asuint(v_out.w) != 0u)
    {
        float4 p528 = cb_postfx.Load<float4>(528u);
        float4 p560 = cb_postfx.Load<float4>(560u);
        float4 p576 = cb_postfx.Load<float4>(576u);

        float2 dv = uv - p528.xy;
        float2 pv = float2(dot(dv, p560.xy), dot(dv, p560.zw)) * p528.zw;
        float t_v = saturate((dot(pv, pv) - p576.x) * p576.w);
        float vw = v_out.w * rage_tex1d_f4(t1, 5u).Sample(g_samp1, t_v).w;

        if (p576.z > 1.0f)
        {
            float3 c_comp = float3(
                (col.x == 0.0f) ? 0.0f : (col.x * rcp(col.x + p576.z)),
                (col.y == 0.0f) ? 0.0f : (col.y * rcp(col.y + p576.z)),
                (col.z == 0.0f) ? 0.0f : (col.z * rcp(col.z + p576.z)));
            float3 vc = clamp(v_out.xyz, 0.0f, 0.5f);
            float3 bl = lerp(c_comp, vc, vw);
            col = (p576.z * bl) * rcp(max(9.999999974752427e-07f, 1.0f - bl));
        }
        else
        {
            col = lerp(col, v_out.xyz, vw);
        }
    }

    // Stage 8: OETF (only for legacy filmic path)
    ByteAddressBuffer cb_oetf = rage_raw_srv(t1, 40u);
    if (use_lut_pipeline == 0u)
    {
        float lin_slope = cb_oetf.Load<float>(44u);
        float3 oetf = cb_oetf.Load<float3>(48u);
        float3 pow_c = exp2((oetf.x == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (oetf.x * log2(col))) * oetf.y - oetf.z;
        col = float3(
            (col.x < 0.0031308000907301903f) ? (lin_slope * col.x) : pow_c.x,
            (col.y < 0.0031308000907301903f) ? (lin_slope * col.y) : pow_c.y,
            (col.z < 0.0031308000907301903f) ? (lin_slope * col.z) : pow_c.z);
    }

    // Stage 9: Scotopic/night chromatic tint + optional lens dirt overlay
    float4 tint_c = cb_postfx.Load<float4>(1104u);
    float2 tint_l = cb_postfx.Load<float2>(1120u);
    float4 dirt_p = cb_postfx.Load<float4>(1152u);

    float X = max(0.009999999776482582f, 0.5149000287055969f * col.r + 0.32440000772476196f * col.g + 0.1606999933719635f * col.b);
    float Y = max(0.0f,                  0.2653999924659729f * col.r + 0.6704000234603882f  * col.g + 0.06419999897480011f * col.b);
    float Z = max(0.0f,                  0.024800000712275505f * col.r + 0.12479999661445618f * col.g + 0.8503999710083008f * col.b);
    float scot = Y * (1.3300000429153442f * (1.0f + (Y + Z) * rcp(X)) - 1.6799999475479126f);
    float tw = saturate(lum_inv_factor * tint_l.x + tint_l.y);
    col = lerp(col, (tint_c.w * scot) * tint_c.xyz, tw);

    if (asuint(dirt_p.w) != 0u)
    {
        float4 dbox = cb_postfx.Load<float4>(1168u);
        float sx = lerp(dbox.x, dbox.y, uv.x);
        float sy = lerp(dbox.w, dbox.z, uv.y);
        float2 duv = float2(
            (dirt_p.z * (uv.x - 0.5f)) * rcp(sy) + (0.5f - dirt_p.x),
            (dirt_p.z * (uv.y - 0.5f)) * rcp(sx) + (0.5f - dirt_p.y));
        float3 dirt_c = rage_tex2d_f4(t1, 33u).Sample(g_samp1, duv).rgb;
        col = lerp(col, dirt_c, dirt_p.w);
    }

    // Stage 10: Blue-noise dithering & luma alpha output
    uint frame_idx2 = rage_raw_srv(t0, 6u).Load<uint>(1520u);
    uint2 upos = uint2(uint(inp.sv_pos.x), uint(inp.sv_pos.y));
    uint dither_mode = cb_oetf.Load<uint>(12u);
    float3 dither_amp = cb_postfx.Load<float3>(384u);
    float bn = rage_tex2darr_f4(t0, 21u).Load(int4(int(upos.x & 63u), int(upos.y & 63u), int(frame_idx2 & 31u), 0)).x;

    float out_alpha = dot(col, kLuma);
    float d_val = bn * 2.0f - 1.0f;
    if (dither_mode != 0u)
    {
        float sgn = (d_val > 0.0f) ? 1.0f : ((d_val < 0.0f) ? -1.0f : 0.0f);
        d_val = (sgn == 0.0f) ? 0.0f : ((1.0f - sqrt(1.0f - abs(d_val))) * sgn);
    }

    float3 out_rgb = dither_amp * d_val + col;
    if (dither_mode == 0u)
    {
        out_rgb = saturate(out_rgb);
        out_alpha = saturate(out_alpha);
    }
    return float4(out_rgb, out_alpha);
}
