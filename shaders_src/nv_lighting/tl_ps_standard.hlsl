// Clean-room HLSL implementation of TL_PS_{NoDir_,}PBR_MATERIAL_* (42ad1e50 & eeda3dd7)
// Existing 6 keys (42ad1e50):
//   STANDARD     : 8a7ac03824fea3eca7a6075a6cc7afd8 (NoDir), 4cdfe4d8b7fbfa8763f9ebd254c6045e (Dir)
//   TRANSLUCENCY : ba5177c1a4edfd2313ff83276481ec7e (NoDir), 8b8fe737a0b80301d05272cccfe41988 (Dir)
//   SHEEN        : fbe15c1c5c2f0e0630fcb3297c92303f (NoDir), 7ce3524abd22c102b9147ab009f49867 (Dir)
// Priority 1D 12 keys:
//   TERRAIN_GLINTS (42ad1e50)               : ee15312d.. (NoDir), 4ac5b01e.. (Dir)
//   TERRAIN_GLINTS_TRANSLUCENCY (42ad1e50)  : 1ecd6e67.. (NoDir), 7c6ec147.. (Dir)
//   STANDARD_WETNESS (eeda3dd7)             : a196ed80.. (NoDir), 64006a17.. (Dir)
//   TRANSLUCENCY_WETNESS (eeda3dd7)         : 9bbcd98f.. (NoDir), f6d575ee.. (Dir)
//   TERRAIN_GLINTS_WETNESS (eeda3dd7)       : a610b494.. (NoDir), 29a0d70a.. (Dir)
//   TERRAIN_GLINTS_TRANSLUCENCY_WETNESS     : 6d2e2262.. (NoDir), fc48732e.. (Dir)

#include "tl_common.hlsli"

#ifndef TL_HAS_DIR_LIGHT
#define TL_HAS_DIR_LIGHT 0
#endif
#ifndef TL_MAT_TRANSLUCENCY
#define TL_MAT_TRANSLUCENCY 0
#endif
#ifndef TL_MAT_SHEEN
#define TL_MAT_SHEEN 0
#endif
#ifndef TL_MAT_TERRAIN_GLINTS
#define TL_MAT_TERRAIN_GLINTS 0
#endif
#ifndef TL_HAS_WETNESS
#define TL_HAS_WETNESS 0
#endif

#if TL_MAT_TERRAIN_GLINTS
#include "tl_glints.hlsli"
#endif
#if TL_HAS_WETNESS
#include "tl_wetness.hlsli"
#endif

#define TL_HAS_BACK_TRANS (TL_MAT_TRANSLUCENCY || TL_MAT_SHEEN)
#define TL_USE_P1D_BRDF   (TL_MAT_TERRAIN_GLINTS || TL_HAS_WETNESS)

#if TL_HAS_WETNESS
static inline float3 tl_dir_karis_l_spec_wet(float3 L_sun, float3 R_v, float2 dir_ang)
{
    float RdotL = saturate(mad(L_sun.z, R_v.z, mad(L_sun.x, R_v.x, tl_mul_z(L_sun.y, R_v.y))));
    float3 L_s = R_v;
    if (RdotL < dir_ang.y)
    {
        float3 perp = mad(L_sun, -RdotL, R_v);
        float  p_rlen = rsqrt(dot(perp, perp));
        float3 scaled_p = float3(
            tl_mul_z(dir_ang.x, perp.x),
            tl_mul_z(dir_ang.x, perp.y),
            tl_mul_z(dir_ang.x, perp.z));
        L_s = tl_normalize_safe_both(mad(scaled_p, p_rlen, L_sun));
    }
    return L_s;
}
#endif

#if TL_USE_P1D_BRDF
// Unified BRDF for Priority 1D variants (orthogonal Translucency + Terrain Glints + Wetness Clearcoat)
static inline void tl_eval_brdf_p1d(
    inout TlBrdfAccum acc,
#if TL_MAT_TRANSLUCENCY
    TlTransParams tp,
    float VdotL_back,
    float atten_back_scaled,
#endif
#if TL_MAT_TERRAIN_GLINTS
    TlGlintState gs,
    float2 H_spec_xy,
    float glint_fade,
#endif
#if TL_HAS_WETNESS
    float wet_amt,
    float wet_alpha,
    float NdotV_wet,
    float NdotL_wet,
    float NdotH_wet,
    float LdotH_wet,
#if TL_MAT_TERRAIN_GLINTS
    float2 H_wet_xy,
#endif
    float3 light_col_spec_wet,
#endif
    float alpha,
    float v_smith,
    float NdotV,
    float3 f0,
    float f0_lum,
    float3 diff_lut_inv_pi,
    float NdotL_diff,
    float NdotL_spec,
    float LdotH_diff,
    float NdotH_spec,
    float LdotH_spec,
    float area_norm_param,
    float atten_diff_vis,
    float atten_spec,
    float aux_scale,
    float3 light_col_diff,
    float3 light_col_spec)
{
    // 1. Base & Wet-Coat GGX NDF + SINGLE unified Terrain Glints NDF call (mode 1 and 2 are mutually exclusive!)
    // Running glints FIRST minimizes live VGPRs (diffuse, translucency, Fresnel & Kulla-Conty are not yet live).
    float a2 = alpha * alpha;
    float one_m_a2 = mad(-alpha, alpha, 1.0f);
    float nh_a = NdotH_spec * alpha;
    float one_m_nh2 = mad(-NdotH_spec, NdotH_spec, 1.0f);
    float ndf_den = mad(nh_a, nh_a, one_m_nh2);
    float ndf_q = (alpha == 0.0f) ? 0.0f : (alpha * rcp(ndf_den));
    float ndf_val = (ndf_q * ndf_q) * asfloat(0x3ea2f983u);

#if TL_HAS_WETNESS
    float w_ndf = 0.0f;
    if (wet_amt > 0.0f)
    {
        float nh_w = NdotH_wet * wet_alpha;
        float one_m_nhw2 = mad(-NdotH_wet, NdotH_wet, 1.0f);
        float w_ndf_q = tl_mul_z(wet_alpha, rcp(mad(nh_w, nh_w, one_m_nhw2)));
        w_ndf = (w_ndf_q * w_ndf_q) * asfloat(0x3ea2f983u);
    }
#endif

#if TL_MAT_TERRAIN_GLINTS
    uint gm = tl_glint_mode(gs);
  #if TL_HAS_WETNESS
    bool do_wet_g = (gm == 2u && wet_amt > 0.0f);
    if (gm == 1u || do_wet_g)
    {
        float2 g_H   = do_wet_g ? H_wet_xy  : H_spec_xy;
        float  g_alp = do_wet_g ? wet_alpha : alpha;
        float  g_ndf = do_wet_g ? w_ndf     : ndf_val;
        float  g_out = tl_eval_glint_ndf(gs, g_H, g_alp, g_ndf, glint_fade);
        if (do_wet_g) w_ndf   = g_out;
        else          ndf_val = g_out;
    }
  #else
    if (gm == 1u)
    {
        ndf_val = tl_eval_glint_ndf(gs, H_spec_xy, alpha, ndf_val, glint_fade);
    }
  #endif
#endif

    // 2. Disney/Burley diffuse (+ optional Henyey-Greenstein thin-slab translucency)
    float one_m_nv = 1.0f - NdotV;
    float one_m_nl = 1.0f - NdotL_diff;
    float nv2 = one_m_nv * one_m_nv;
    float nl2 = one_m_nl * one_m_nl;
    float nv5 = (nv2 * nv2) * one_m_nv;
    float nl5 = (nl2 * nl2) * one_m_nl;

    float two_a = alpha + alpha;
    float lh2 = LdotH_diff * LdotH_diff;
#if TL_MAT_TRANSLUCENCY
    float fd90_m1 = (tp.trans_coeff == 0.0f) ? mad(alpha, 0.5f, -1.0f) : -0.5f;
#else
    float fd90_m1 = mad(alpha, 0.5f, -1.0f);
#endif
    float f_base = mad(nl5, fd90_m1, 1.0f) * mad(fd90_m1, nv5, 1.0f);
    float retro_k = mad(lh2, two_a, -1.0f);
    float retro_sum = mad(retro_k * nv5, nl5, nl5 + nv5);
    float diff_raw = mad(retro_sum, lh2 * two_a, f_base);
    float diff_brdf = mad(asfloat(0xbeaced5au), alpha, 1.0f) * diff_raw * asfloat(0x3ea2f983u);

    float3 diff_lut_eff = diff_lut_inv_pi;
#if TL_MAT_TRANSLUCENCY
    float trans_brdf = 0.0f;
    if (tp.trans_coeff > 0.0f)
    {
        diff_brdf *= tp.diff_scale;
        diff_lut_eff = diff_lut_inv_pi * tp.diff_scale;

        float g2_p1 = mad(tp.hg_g, tp.hg_g, 1.0f);
        float two_g = asfloat(0x3fe66666u) * tp.hg_t;
        float hg_den = exp2(1.5f * log2(mad(two_g, VdotL_back, g2_p1)));
        float hg_phase = mad(mad(-tp.hg_g, tp.hg_g, 1.0f), rcp(hg_den), 2.0f);
        float t_pre = ((asfloat(0x3ea2f983u) * tp.trans_coeff) * mad(asfloat(0xbf5410bbu), tp.hg_t, 1.0f)) * f_base;
        trans_brdf = (t_pre == 0.0f) ? 0.0f : (t_pre * hg_phase);
    }
#endif

    // 3. Smith GGX Visibility, Area-Light Normalization, Schlick Fresnel & Kulla-Conty Multi-Scattering
    float l_smith = sqrt(mad(NdotL_spec * NdotL_spec, one_m_a2, a2));
    float vis_den = mad(l_smith, NdotV, NdotL_spec * v_smith);
    float vis_half = 0.5f * rcp(vis_den);
    float spec_core = tl_mul_z(vis_half, NdotL_spec) * ndf_val;

    float lh_eps = LdotH_spec + asfloat(0x3a83126fu);
    float an_num = lh_eps * a2;
    float an_den = mad(0.25f * area_norm_param, mad(3.0f, alpha, area_norm_param), an_num);
    float area_norm = (an_num == 0.0f) ? 0.0f : (an_num * rcp(an_den));
    float spec_scalar = (spec_core == 0.0f) ? 0.0f : (spec_core * area_norm);

    float one_m_lh = 1.0f - LdotH_spec;
    float lh_s2 = one_m_lh * one_m_lh;
    float lh_s5 = (lh_s2 * lh_s2) * one_m_lh;
    float3 F = mad(lh_s5, f0_lum - f0, f0);

    float pa = mad(alpha, asfloat(0x3f3bc212u), asfloat(0xc02784cbu));
    pa = mad(pa, alpha, asfloat(0x403168f1u));
    pa = mad(pa, alpha, asfloat(0xbe4fa051u));
    float pn = mad(NdotL_spec, asfloat(0x4090924fu), asfloat(0xc15b4140u));
    pn = mad(pn, NdotL_spec, asfloat(0x417e370du));
    pn = mad(pn, NdotL_spec, asfloat(0xc111d1a2u));
    pn = mad(pn, NdotL_spec, asfloat(0x404615a0u));
    float E_val = mad((asfloat(0xbfbacd9fu) * alpha * pa) * NdotL_spec, pn, 1.0f);
    float ms_k = rcp(E_val) - 1.0f;
    float3 ms_comp = mad(ms_k, f0, 1.0f);

    float3 spec_f = F * spec_scalar;
    float3 spec_brdf = float3(
        (spec_f.x == 0.0f) ? 0.0f : (spec_f.x * ms_comp.x),
        (spec_f.y == 0.0f) ? 0.0f : (spec_f.y * ms_comp.y),
        (spec_f.z == 0.0f) ? 0.0f : (spec_f.z * ms_comp.z));

    float3 one_m_F = 1.0f - F;
    float3 diff_term = (one_m_F * diff_brdf);
    float3 aux_term  = (diff_lut_eff * one_m_F);
    float3 spec_term = (light_col_spec * spec_brdf);

    // 4. Optional Wetness Dielectric Clearcoat Layer
#if TL_HAS_WETNESS
    if (wet_amt > 0.0f)
    {
        float2 w_coat = tl_eval_wet_coat_scalar(
            wet_amt, wet_alpha, NdotV_wet, NdotL_wet, LdotH_wet, w_ndf, area_norm_param);
        float wF = w_coat.x;
        float wet_trans = 1.0f - wF;
        diff_term *= wet_trans;
        aux_term  *= wet_trans;
        spec_term  = mad(light_col_spec_wet * wF, w_coat.y, spec_term * wet_trans);
    }
#endif

#if TL_MAT_TRANSLUCENCY
    float3 diff_comb = mad(diff_term, atten_diff_vis, trans_brdf * atten_back_scaled);
    acc.diff = mad(diff_comb, light_col_diff, acc.diff);
#else
    acc.diff = mad(light_col_diff * atten_diff_vis, diff_term, acc.diff);
#endif
    acc.aux_diff = mad(aux_term, aux_scale, acc.aux_diff);
    acc.spec     = mad(spec_term, atten_spec, acc.spec);
}
#endif

struct PSInput
{
    float4 sv_pos : SV_Position;
};

struct PSOutput
{
    float4 rt0 : SV_Target0;
    uint   rt1 : SV_Target1;
};

#if TL_MAT_TERRAIN_GLINTS && TL_MAT_TRANSLUCENCY && TL_HAS_WETNESS
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_TERRAIN_GLINTS_TRANSLUCENCY_WETNESS(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_TERRAIN_GLINTS_TRANSLUCENCY_WETNESS(PSInput inp)
  #endif
#elif TL_MAT_TERRAIN_GLINTS && TL_MAT_TRANSLUCENCY
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_TERRAIN_GLINTS_TRANSLUCENCY(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_TERRAIN_GLINTS_TRANSLUCENCY(PSInput inp)
  #endif
#elif TL_MAT_TERRAIN_GLINTS && TL_HAS_WETNESS
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_TERRAIN_GLINTS_WETNESS(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_TERRAIN_GLINTS_WETNESS(PSInput inp)
  #endif
#elif TL_MAT_TERRAIN_GLINTS
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_TERRAIN_GLINTS(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_TERRAIN_GLINTS(PSInput inp)
  #endif
#elif TL_MAT_TRANSLUCENCY && TL_HAS_WETNESS
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_TRANSLUCENCY_WETNESS(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_TRANSLUCENCY_WETNESS(PSInput inp)
  #endif
#elif TL_HAS_WETNESS
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_STANDARD_WETNESS(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_STANDARD_WETNESS(PSInput inp)
  #endif
#elif TL_MAT_SHEEN
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_SHEEN(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_SHEEN(PSInput inp)
  #endif
#elif TL_MAT_TRANSLUCENCY
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_TRANSLUCENCY(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_TRANSLUCENCY(PSInput inp)
  #endif
#else
  #if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_STANDARD(PSInput inp)
  #else
PSOutput TL_PS_NoDir_PBR_MATERIAL_STANDARD(PSInput inp)
  #endif
#endif
{
    const uint ud0 = g_rage_table_base_bytes.x;
    const uint ud1 = g_rage_table_base_bytes.y;
    const uint2 px = uint2(inp.sv_pos.xy);
    const int2  px_i = int2(px);
    const float2 px_f = float2(px);
    const float2 px_center = px_f + 0.5f;

    // ------------------------------------------------------------------------
    // 1. Descriptor handles (deduplicated when TL_OPT_DEDUP_HANDLES=1)
    // ------------------------------------------------------------------------
    ByteAddressBuffer cb_view   = rage_raw_srv(ud1, 4u);
    ByteAddressBuffer cb_global = rage_raw_srv(ud0, 24u);
    RageCBV cb_12     = rage_cbv(ud1, 12u);
    RageCBV cb_gi     = rage_cbv(ud0, 177u);
    RageCBV cb_def    = rage_cbv(ud0, 178u);
    ByteAddressBuffer buf_ent   = rage_raw_srv(ud0, 42u);
    ByteAddressBuffer buf_room  = rage_raw_srv(ud0, 7u);
    ByteAddressBuffer buf_lgt   = rage_raw_srv(ud0, 27u);

    // ------------------------------------------------------------------------
    // 2. G-Buffer fetch, octahedral normal decode & camera-relative position
    // ------------------------------------------------------------------------
    float4 gb_norm = tl_tex2d(ud0, 146u).Load(int3(px_i, 0));
    float4 v68     = asfloat(cb_view.Load4(68u)); // (w, h, inv_w, inv_h)
    uint2  g_dims  = cb_global.Load2(900u);
    uint   g_flags = cb_global.Load(1804u);

    float4 gb_125  = tl_tex2d(ud0, 125u).Load(int3(px_i, 0));
    uint   mat_flg = asuint(tl_tex2d(ud0, 54u).Load(int3(px_i, 0)).y);
    float4 gb_94   = tl_tex2d(ud0, 94u).Load(int3(px_i, 0));
    float3 gb_f0   = gb_94.rgb;
#if TL_MAT_SHEEN
    float4 gb_158  = tl_tex2d(ud0, 158u).Load(int3(px_i, 0));
#endif

    uint2  w_coord = uint2(min(px.x, g_dims.x - 1u), min(px.y >> 4, g_dims.y - 1u));
    uint   w_bits  = asuint(tl_tex2d(ud0, 61u).Load(int3(int2(w_coord), 0)).x);
    bool   is_water_masked = ((w_bits & (1u << (px.y & 15u))) != 0u);

    uint   raw_d_u = asuint(tl_tex2d(ud0, 124u).Load(int3(px_i, 0)).x);
    float  raw_d   = asfloat(raw_d_u & 0x7FFFFFFFu);
    float4 gb_73   = tl_tex2d(ud0, 73u).Load(int3(px_i, 0));

    float4 v16 = asfloat(cb_view.Load4(16u));
    float4 v28 = asfloat(cb_view.Load4(28u));
    float4 v44 = asfloat(cb_view.Load4(44u));

    float3 N = tl_decode_oct12_normal(gb_norm.yzw);
    float  base_rough = 1.0f - gb_norm.x;
    uint   id16 = uint(gb_125.z * 255.0f) | (uint(gb_125.w * 255.0f) << 8);
    float3 f0_lin = tl_decode_f0_quad(gb_f0);
    float  ped_ao_floor = (((mat_flg >> 3) & 1u) == 1u) ? 1.0f : 0.0f;

#if TL_MAT_TERRAIN_GLINTS
    float2 taa_jit = asfloat(cb_12.Load2(96u));
    float ndc_x = mad(px_center.x + px_center.x, v68.z, -1.0f - taa_jit.x);
    float ndc_y = mad(-(px_center.y + px_center.y), v68.w, 1.0f) - taa_jit.y;
#else
    float ndc_x = mad(px_center.x + px_center.x, v68.z, -1.0f);
    float ndc_y = mad(-(px_center.y + px_center.y), v68.w, 1.0f);
#endif
    float3 ray_dir = float3(
        mad(v16.x, ndc_x, mad(ndc_y, v16.y, v16.z)),
        mad(v28.x, ndc_x, mad(v28.y, ndc_y, v28.z)),
        mad(v28.w, ndc_x, mad(v44.x, ndc_y, v44.y)));

    // Pre-resolve interior room_id, room_flags & def492 ONCE whenever id16 != 65535
    bool has_valid_id = (id16 != 65535u);
    uint cached_room_id = 0u;
    uint cached_room_flags = 0u;
    float cached_def492 = 0.0f;
#if TL_OPT_DEDUP_LOADS
    if (has_valid_id)
    {
        cached_room_id = tl_lookup_room_id(buf_ent, id16);
        cached_room_flags = buf_room.Load((cached_room_id << 5) + 4u);
        cached_def492 = asfloat(cb_def.Load(492u));
    }
#endif

    // ------------------------------------------------------------------------
    // 3. Optional interior fade factor (g_flags & 0x200000)
    // ------------------------------------------------------------------------
    bool no_int_fade = ((g_flags & 0x200000u) == 0u);
    float int_fade = 0.0f;
    if (!no_int_fade)
    {
        uint mt3 = mat_flg & 7u;
        if (mt3 == 2u)
        {
            int_fade = float((uint(gb_73.w * 255.0f) >> 7) & 1u);
        }
        else if (mt3 == 0u || (mat_flg & 3u) == 1u)
        {
#if TL_OPT_DEDUP_LOADS
            uint rid = has_valid_id ? cached_room_id : tl_lookup_room_id(buf_ent, id16);
#else
            uint rid = tl_lookup_room_id(buf_ent, id16);
#endif
            uint b = buf_room.Load((rid << 5) + 24u) & 255u;
            int_fade = float(b) * asfloat(0x3b808081u);
        }
    }

    // Reconstruct camera-relative world position P_rel
#if TL_OPT_DEDUP_LOADS
    float near_p = v44.z;
    float far_p  = v44.w;
#else
    float4 v44_b = asfloat(rage_raw_srv(ud1, 4u).Load4(44u));
    float near_p = v44_b.z;
    float far_p  = v44_b.w;
#endif
    float far_minus_near = far_p - near_p;
    float near_times_far = far_p * near_p;
    float lin_z = tl_linearize_depth(raw_d, near_p, far_p);
    float3 P_rel = float3(
        (ray_dir.x == 0.0f) ? 0.0f : (lin_z * ray_dir.x),
        (ray_dir.y == 0.0f) ? 0.0f : (lin_z * ray_dir.y),
        (ray_dir.z == 0.0f) ? 0.0f : (lin_z * ray_dir.z));

    // ------------------------------------------------------------------------
    // 4. Water surface depth / underwater thickness
    // ------------------------------------------------------------------------
    float water_depth = 0.0f;
    if (is_water_masked)
    {
        float w_ref_z = asfloat(cb_12.Load(200u));
        float w_fallback = asfloat(cb_gi.Load(2352u));
        if (w_fallback == -1.0f)
        {
            w_fallback = asfloat(cb_gi.Load(1868u));
        }

        float wd_front = tl_tex2d(ud0, 164u).Load(int3(px_i, 0)).x;
        float wd_back  = tl_tex2d(ud0, 83u).Load(int3(px_i, 0)).x;
        float w_z = -1000.0f;
        if (wd_front > 0.0f || wd_back > 0.0f)
        {
            if (wd_back > wd_front)
            {
                w_z = asfloat(cb_global.Load(880u));
            }
            else
            {
#if TL_OPT_DEDUP_LOADS
                float np_w = near_p;
#else
                float np_w = asfloat(rage_raw_srv(ud1, 4u).Load4(44u)).z;
#endif
                float lz_f = tl_linearize_depth(wd_front, np_w, far_p);
                w_z = mad(lz_f, ray_dir.z, -w_ref_z);
            }
        }
        float chosen_z = (w_z != -1000.0f) ? w_z : w_fallback;
        water_depth = max(asfloat(0x38d1b717u), (w_ref_z - P_rel.z) + chosen_z);
    }

    // ------------------------------------------------------------------------
    // 5. Region underwater extinction & world-space coordinates
    // ------------------------------------------------------------------------
    float3 cam_origin = asfloat(cb_12.Load4(192u)).xyz;
    float3 P_world = P_rel - cam_origin;

    float3 ext_a = asfloat(cb_gi.Load4(1840u)).xyz;
    uint   ext_flags = cb_gi.Load(1852u);
    float3 ext_b = asfloat(cb_gi.Load4(1856u)).xyz;

    float3 ext_cur_a = ext_a;
    float3 ext_cur_b = ext_b;
    if ((ext_flags & 8u) != 0u)
    {
        RageCBV cb_180 = rage_cbv(ud0, 180u);
        float4 b_outer = asfloat(cb_180.Load4(0u));
        float4 b_inner = asfloat(cb_180.Load4(16u));

        float2 d_in  = P_world.xy - b_inner.xy;
        float2 d_out = P_world.xy - b_outer.xy;
        float2 inv_in  = rcp(b_inner.zw);
        float2 inv_out = rcp(b_outer.zw);
        float2 uv_in  = float2((d_in.x == 0.0f) ? 0.0f : (d_in.x * inv_in.x), mad(-d_in.y, inv_in.y, 1.0f));
        float2 uv_out = float2((d_out.x == 0.0f) ? 0.0f : (d_out.x * inv_out.x), mad(-d_out.y, inv_out.y, 1.0f));

        float4 s_a_in  = tl_tex2d(ud0, 116u).SampleLevel(g_tl_s0, uv_in,  0.0f);
        float4 s_a_out = tl_tex2d(ud0, 67u ).SampleLevel(g_tl_s0, uv_out, 0.0f);
        float4 s_b_in  = tl_tex2d(ud0, 156u).SampleLevel(g_tl_s0, uv_in,  0.0f);
        float4 s_b_out = tl_tex2d(ud0, 55u ).SampleLevel(g_tl_s0, uv_out, 0.0f);

        float2 half_in = b_inner.zw * 0.5f;
        float2 edge_d = abs(P_world.xy - half_in - b_inner.xy);
        float ex = saturate((edge_d.x == 0.0f) ? 0.0f : (edge_d.x * rcp(half_in.x)));
        float ey = saturate((edge_d.y == 0.0f) ? 0.0f : (edge_d.y * rcp(half_in.y)));
        float t = saturate((max(ex, ey) + asfloat(0xbf4ccccdu)) * asfloat(0x40a00001u));
        float sm = (t * t) * mad(-2.0f, t, 3.0f);

        float4 ma = lerp(s_a_in, s_a_out, sm);
        float4 mb = lerp(s_b_in, s_b_out, sm);
        ext_cur_a = ma.rgb * ma.a;
        ext_cur_b = mb.rgb * mb.a;
    }
    if ((ext_flags & 40u) == 40u)
    {
        ext_cur_a *= ext_a;
        ext_cur_b *= ext_b;
    }
    if ((ext_flags & 16u) != 0u)
    {
        float4 ov_a = asfloat(cb_gi.Load4(1792u));
        float3 ov_b = asfloat(cb_gi.Load4(1808u)).xyz;
        ext_cur_a = lerp(ext_cur_a, ov_a.xyz, ov_a.w);
        ext_cur_b = lerp(ext_cur_b, ov_b.xyz, ov_a.w);
    }
    float3 ext_rgb = max(ext_cur_b, ext_cur_a);

    // ------------------------------------------------------------------------
    // 6. View vector, reflection vector, roughness, F0 & albedo LUT
    // ------------------------------------------------------------------------
    ByteAddressBuffer cb_22  = rage_raw_srv(ud0, 22u);
    Texture2D<float4> t_dfg_lut = tl_tex2d(ud0, 132u);

    float  ray_rlen = rsqrt(dot(ray_dir, ray_dir));
    float3 V_in = float3(
        (ray_dir.x == 0.0f) ? 0.0f : (ray_dir.x * ray_rlen),
        (ray_dir.y == 0.0f) ? 0.0f : (ray_dir.y * ray_rlen),
        (ray_dir.z == 0.0f) ? 0.0f : (ray_dir.z * ray_rlen));
    float  VdotN = dot(V_in, N);
    float  NdotV = max(asfloat(0x38d1b717u), abs(-VdotN));
    float  two_VdotN = VdotN * 2.0f;
#if TL_OPT_SAFE_MATH
    float3 R_vec = mad(-two_VdotN, N, V_in);
#else
    float3 R_vec = float3(
        mad(ray_rlen, ray_dir.x, -tl_mul_z(two_VdotN, N.x)),
        mad(ray_rlen, ray_dir.y, -tl_mul_z(two_VdotN, N.y)),
        mad(ray_rlen, ray_dir.z, -tl_mul_z(two_VdotN, N.z)));
#endif

#if TL_MAT_SHEEN
    float  inv_thick_sh = 1.0f - gb_125.y;
    float3 sheen_col    = gb_158.rgb * inv_thick_sh;
    bool   has_sheen    = (sheen_col.x > 0.0f || sheen_col.y > 0.0f || sheen_col.z > 0.0f);
    bool   sheen_has_tr = (gb_94.w > 0.0f);
    TlTransParams tp    = tl_decode_sheen_trans(gb_94.w, inv_thick_sh);

    float sub_rough = gb_158.w;
    if (water_depth <= 0.0f)
    {
        uint  p448 = cb_22.Load(448u);
        float r_min = f16tof32(p448);
        float r_max = f16tof32(p448 >> 16);
        float inv_sp = rcp(r_max - r_min);
        if ((asuint(inv_sp) & 0x7FFFFFFFu) == 0x7F800000u)
            inv_sp = asfloat(0x7F800000u);
        float w428 = asfloat(cb_22.Load(428u));
        float wet_t = saturate(-(inv_sp * r_min));
        sub_rough = 1.0f - min(asfloat(0x3f666666u), (1.0f - gb_158.w) + w428 * wet_t);
    }
    float rough = mad(sub_rough - base_rough, inv_thick_sh, base_rough);
    float alpha = max(asfloat(0x3a83126fu), rough * rough);
    float sheen_alpha    = max(asfloat(0x3a83126fu), base_rough * base_rough);
    float sheen_lambda_v = tl_charlie_lambda(NdotV, sheen_alpha);
    float sheen_dfg_w    = t_dfg_lut.SampleLevel(g_tl_s1, float2(NdotV, base_rough), 0.0f).w;
#else
    float3 r_params = asfloat(cb_global.Load4(1588u)).xyz;
    float  r_clamped = saturate(base_rough + r_params.x);
    float  rough = mad(r_params.z, r_params.y - r_clamped, r_clamped);
    float  alpha = max(asfloat(0x3a83126fu), rough * rough);
#endif
    float  rough_mip = saturate((rough + asfloat(0xbda3d70au)) * asfloat(0x3f8b2164u));
    float  v_smith = sqrt(mad(NdotV * NdotV, mad(-alpha, alpha, 1.0f), alpha * alpha));

    float3 diff_lut_inv_pi = tl_sample_albedo_lut16(tl_tex2d(ud0, 93u), gb_73.xyz);
    float  f0_lum = saturate(16.5f * (f0_lin.x + f0_lin.y + f0_lin.z));
#if TL_HAS_WETNESS
    TlWetState ws = tl_init_wetness(
        ud0, cb_global, cb_22, px_i, px_f, mat_flg, rough,
        (TL_MAT_TERRAIN_GLINTS != 0));
    float3 f0 = f0_lin;
    if (ws.wet_amt > 0.0f)
    {
        f0 = lerp(f0, tl_underwater_f0_adjust(f0), ws.wet_amt);
    }
    if (water_depth > 0.0f)
    {
        f0 = tl_underwater_f0_adjust(f0);
    }
#else
    float3 f0 = (water_depth > 0.0f) ? tl_underwater_f0_adjust(f0_lin) : f0_lin;
#endif
#if TL_MAT_TRANSLUCENCY
  #if TL_MAT_TERRAIN_GLINTS
    // Combined TERRAIN_GLINTS + TRANSLUCENCY: only sub_id == 27 carries translucency (hi4/15) + glints (lo4)
    uint tg_sub = uint(gb_73.w * 255.0f) & 31u;
    float tg_trans_raw = (tg_sub == 27u)
        ? (float((uint(gb_94.w * 255.0f) >> 4) & 15u) * asfloat(0x3d888889u))
        : 0.0f;
    TlTransParams tp = tl_decode_translucency(0.0f, tg_trans_raw, gb_125.y);
  #else
    TlTransParams tp = tl_decode_translucency(gb_73.w, gb_94.w, gb_125.y);
  #endif
#endif
    Texture2D<float4> t_half_depth = tl_tex2d(ud0, 110u);
#if TL_MAT_TERRAIN_GLINTS
    TlGlintState gs = tl_precompute_glints(
        ud0, cb_global, cb_22, t_half_depth,
        px, px_center, v68.zw, taa_jit, ndc_x, ray_dir, cam_origin,
        near_p, far_minus_near, near_times_far,
        gb_73, gb_94.w, gb_125.y, rough,
#if TL_HAS_WETNESS
        ws.wet_amt, ws.wet_rough
#else
        0.0f, 0.0f
#endif
    );
#endif

    // ------------------------------------------------------------------------
    // 7. Interior desaturation override, directional shadow/cloud & caustics
    // ------------------------------------------------------------------------
    float desat_factor = 0.0f;
    if (has_valid_id)
    {
#if TL_OPT_DEDUP_LOADS
        if (((cached_room_flags >> 2) & 1u) == 1u)
        {
            desat_factor = cached_def492;
        }
#else
        uint rid = tl_lookup_room_id(rage_raw_srv(ud0, 42u), id16);
        uint rf = buf_room.Load((rid << 5) + 4u);
        if (((rf >> 2) & 1u) == 1u)
        {
            desat_factor = asfloat(cb_def.Load(492u));
        }
#endif
    }

    Texture2D<float4> t_sphere_lut = tl_tex2d(ud0, 100u);
    ByteAddressBuffer cb_sun = rage_raw_srv(ud1, 0u);

#if TL_HAS_DIR_LIGHT
    float dir_vis = tl_eval_dir_shadow_vis(ud0, cb_def, t_half_depth, px, px_i, v68.xy, raw_d);
    float cloud_trans = tl_eval_dir_cloud_trans(ud0, ud1, cb_22, P_rel);
#endif

    float ped_mask = max(ped_ao_floor, tl_tex2d(ud0, 160u).Load(int3(px_i, 0)).x);
    float2 caustic_strength = asfloat(cb_def.Load2(472u));
    float2 caustic_out = float2(0.0f, 0.0f); // (.x = c0_sun, .y = c1_indirect_boost)

    if (caustic_strength.x > 0.0f || caustic_strength.y > 0.0f)
    {
        float2 gather_uv = (px_f + 1.0f) * v68.zw;
        float4 g_f = tl_tex2d(ud1, 9u).GatherRed(g_tl_s0, gather_uv);
        uint4 g_u = asuint(g_f);
        const float kInv31 = asfloat(0x3d042108u);
        float4 mA = saturate(float4((g_u >> 6) & 31u) * kInv31);
        float4 mB = saturate(float4((g_u >> 11) & 31u) * kInv31);

        bool any_A = (mA.x > 0.0f || mA.y > 0.0f || mA.z > 0.0f || mA.w > 0.0f);
        bool any_B = (mB.x > 0.0f || mB.y > 0.0f || mB.z > 0.0f || mB.w > 0.0f);

#if TL_OPT_SAFE_MATH
        // Proven bit-identical merge of Oracle's duplicated bb_908 / bb_1241 caustic branches!
        if (any_A || any_B)
        {
            caustic_out = tl_eval_caustics_channel(
                ud0, cb_def, cb_global, cb_gi, t_half_depth,
                px, px_f, v68.xy, lin_z, near_p, far_minus_near, near_times_far,
                caustic_strength, P_world, N, g_u, mA, mB, true);
        }
#else
        if (any_A)
        {
            caustic_out = tl_eval_caustics_channel(
                ud0, cb_def, cb_global, cb_gi, t_half_depth,
                px, px_f, v68.xy, lin_z, near_p, far_minus_near, near_times_far,
                caustic_strength, P_world, N, g_u, mA, mB, true);
        }
        else if (any_B)
        {
            caustic_out = tl_eval_caustics_channel(
                ud0, cb_def, cb_global, cb_gi, t_half_depth,
                px, px_f, v68.xy, lin_z, near_p, far_minus_near, near_times_far,
                caustic_strength, P_world, N, g_u, mA, mB, true);
        }
#endif
    }

    TlBrdfAccum acc;
    acc.diff = float3(0.0f, 0.0f, 0.0f);
    acc.spec = float3(0.0f, 0.0f, 0.0f);
    acc.aux_diff = float3(0.0f, 0.0f, 0.0f);

#if TL_HAS_DIR_LIGHT
    bool   cached_sun_valid = false;
    float3 cached_sun_dir = float3(0.0f, 0.0f, 0.0f);
    float3 cached_sun_col = float3(0.0f, 0.0f, 0.0f);
    float3 cached_sun_att = float3(0.0f, 0.0f, 0.0f);

#if TL_MAT_TERRAIN_GLINTS
    if (tl_quad_sum_f(dir_vis) > 0.0f)
#else
    if (dir_vis > 0.0f)
#endif
    {
        float2 screen_uv = px_center * v68.zw;
        TlDirLightInfo dli = tl_eval_dir_light_info(
            ud0, ud1, cb_22, cb_sun, t_sphere_lut,
            screen_uv, P_rel, P_world.z, N, R_vec,
            dir_vis, cloud_trans, ped_mask, desat_factor);

        cached_sun_valid = true;
        cached_sun_dir   = dli.sun_dir;
        cached_sun_col   = dli.sun_col_scaled;
        cached_sun_att   = dli.sun_atten;

        float d_alpha   = alpha;
        float d_v_smith = v_smith;
#if TL_HAS_WETNESS
        float d_wet_alpha = tl_wet_alpha(ws.wet_rough);
#endif
#if TL_MAT_SHEEN
        float d_sh_alpha    = sheen_alpha;
        float d_sh_lambda_v = sheen_lambda_v;
        float d_sh_dfg_w    = sheen_dfg_w;
#endif
        if (dli.rough_boost > 0.0f)
        {
            float dr = mad(dli.rough_boost, 1.0f - rough, rough);
            d_alpha = max(asfloat(0x3a83126fu), dr * dr);
            d_v_smith = sqrt(mad(NdotV * NdotV, mad(-d_alpha, d_alpha, 1.0f), d_alpha * d_alpha));
#if TL_HAS_WETNESS
            float dw = mad(dli.rough_boost, 1.0f - ws.wet_rough, ws.wet_rough);
            d_wet_alpha = max(asfloat(0x3a83126fu), dw * dw);
#endif
#if TL_MAT_SHEEN
            float dsr = mad(dli.rough_boost, 1.0f - base_rough, base_rough);
            d_sh_alpha = max(asfloat(0x3a83126fu), dsr * dsr);
            d_sh_lambda_v = tl_charlie_lambda(NdotV, d_sh_alpha);
            d_sh_dfg_w = t_dfg_lut.SampleLevel(g_tl_s1, float2(NdotV, dsr), 0.0f).w;
#endif
        }

        float3 H_spec = tl_normalize_safe(dli.L_spec - V_in);
        float3 H_diff = tl_normalize_safe(dli.L_sun  - V_in);

        float NdotL_diff = saturate(dli.ndl_raw);
        float NdotL_spec = saturate(mad(N.z, dli.L_spec.z, mad(N.x, dli.L_spec.x, tl_mul_z(dli.L_spec.y, N.y))));
        float LdotH_diff = saturate(mad(dli.L_sun.z, H_diff.z, mad(dli.L_sun.x, H_diff.x, tl_mul_z(dli.L_sun.y, H_diff.y))));
        float LdotH_spec = saturate(mad(dli.L_spec.z, H_spec.z, mad(dli.L_spec.x, H_spec.x, tl_mul_z(dli.L_spec.y, H_spec.y))));
        float NdotH_spec = saturate(mad(N.z, H_spec.z, mad(N.x, H_spec.x, tl_mul_zz(N.y, H_spec.y))));

#if TL_USE_P1D_BRDF
  #if TL_MAT_TERRAIN_GLINTS
        float glint_fade_dir = max(asfloat(cb_global.Load(1624u)), tl_glint_cam_fade(cb_global, cb_12, v68.y, lin_z));
  #endif
  #if TL_HAS_WETNESS
        float3 R_wet_d = tl_wet_reflect(V_in, ws.N_wet);
        float3 L_spec_wet = R_wet_d;
        if (ws.wet_amt > 0.0f)
        {
            L_spec_wet = tl_dir_karis_l_spec_wet(dli.L_sun, R_wet_d, float2(dli.tan_sun_r, dli.cos_sun_r));
        }
        float3 H_wet     = tl_normalize_safe(L_spec_wet - V_in);
        float  NdotL_wet = saturate(dot(ws.N_wet, L_spec_wet));
        float  NdotH_wet = saturate(dot(ws.N_wet, H_wet));
        float  LdotH_wet = saturate(dot(L_spec_wet, H_wet));
  #endif
        tl_eval_brdf_p1d(
            acc,
  #if TL_MAT_TRANSLUCENCY
            tp, dot(-V_in, dli.L_sun), dli.dir_horizon_vis.y,
  #endif
  #if TL_MAT_TERRAIN_GLINTS
            gs, H_spec.xy, glint_fade_dir,
  #endif
  #if TL_HAS_WETNESS
            ws.wet_amt, d_wet_alpha, tl_wet_ndotv(V_in, ws.N_wet), NdotL_wet, NdotH_wet, LdotH_wet,
    #if TL_MAT_TERRAIN_GLINTS
            H_wet.xy,
    #endif
            dli.col_spec,
  #endif
            d_alpha, d_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
            NdotL_diff, NdotL_spec, LdotH_diff, NdotH_spec, LdotH_spec,
            dli.tan_sun_r, dli.dir_horizon_vis.x, 1.0f, 0.0f,
            dli.col_diff, dli.col_spec);
#elif TL_MAT_SHEEN
        float VdotL_back = dot(-V_in, dli.L_sun);
        tl_eval_brdf_sheen(
            acc, tp, sheen_has_tr, sheen_col, d_sh_alpha, d_sh_lambda_v, d_sh_dfg_w,
            d_alpha, d_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
            NdotL_diff, NdotL_spec, LdotH_diff, NdotH_spec, LdotH_spec,
            VdotL_back, dli.tan_sun_r, dli.dir_horizon_vis.x, dli.dir_horizon_vis.y,
            1.0f, 0.0f, dli.col_diff, dli.col_spec);
#elif TL_MAT_TRANSLUCENCY
        float VdotL_back = dot(-V_in, dli.L_sun);
        tl_eval_brdf_translucency(
            acc, tp, d_alpha, d_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
            NdotL_diff, NdotL_spec, LdotH_diff, NdotH_spec, LdotH_spec,
            VdotL_back, dli.tan_sun_r, dli.dir_horizon_vis.x, dli.dir_horizon_vis.y,
            1.0f, 0.0f, dli.col_diff, dli.col_spec);
#else
        tl_eval_brdf_standard(
            acc, d_alpha, d_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
            NdotL_diff, NdotL_spec, LdotH_diff, NdotH_spec, LdotH_spec,
            dli.tan_sun_r, dli.dir_horizon_vis.x, 1.0f, 0.0f,
            dli.col_diff, dli.col_spec);
#endif
    }
#endif

    if (caustic_out.x > 0.0f)
    {
        float3 c_lut;
        float3 sun_dir;
        float3 sun_col;
#if TL_HAS_DIR_LIGHT && TL_OPT_DEDUP_LOADS
        if (cached_sun_valid)
        {
            c_lut   = cached_sun_att;
            sun_dir = cached_sun_dir;
            sun_col = cached_sun_col;
        }
        else
#endif
        {
            float c_u = exp2(0.25f * log2(P_world.z * asfloat(0x3903126fu)));
            c_lut = tl_tex1d(ud0, 153u).SampleLevel(g_tl_s0, c_u, 0.0f).rgb;
            float sun_scale = asfloat(rage_raw_srv(ud0, 29u).Load(84u));
            sun_dir = asfloat(cb_sun.Load4(272u)).xyz;
            sun_col = asfloat(cb_sun.Load4(300u)).xyz * sun_scale;
        }

        float sz_flip = -sun_dir.z;
        float ndl = saturate(mad(-sz_flip, N.z, mad(-sun_dir.x, N.x, tl_mul_z(-sun_dir.y, N.y))));
        float omz = 1.0f - abs(sz_flip);
        float omz2 = omz * omz;
        float fres = mad(0.980000019f * omz, omz2 * omz2, 0.0199999996f);
        float c_fac = (caustic_out.x * asfloat(0x3ea2f983u)) * ndl * fres;
        acc.diff = mad(sun_col * c_lut, c_fac, acc.diff);
    }

    // ------------------------------------------------------------------------
    // 8. Tiled Local Light Loop (Tex3D[T(ud1,10)], 8x8 tiles, wave-scalarized)
    // ------------------------------------------------------------------------
    Texture3D<float4> t_tile_grid = tl_tex3d(ud1, 10u);
    uint2 tile_xy = uint2(px_center * 0.125f);
    uint tile_hdr = asuint(t_tile_grid.Load(int4(int2(tile_xy), 0, 0)).x);

    if (tile_hdr != 0xFFFFFFFFu)
    {
        uint min_word = WaveActiveMin(tile_hdr & 0xFFFFu);
        uint max_word = WaveActiveMax(tile_hdr >> 16);

        // Pre-bind loop-invariant descriptors & CBV constants once outside the light loop!
        ByteAddressBuffer buf_spot_near = rage_raw_srv(ud0, 10u);
        ByteAddressBuffer buf_light_col = rage_raw_srv(ud0, 30u);
        ByteAddressBuffer buf_sh_off    = rage_raw_srv(ud1, 3u);
        Texture2D<float4> t_sh_coarse   = tl_tex2d(ud0, 121u);
        Texture2D<float4> t_sh_fine     = tl_tex2d(ud0, 145u);
#if TL_OPT_DEDUP_LOADS
        uint  sh_pack_flag_inv = cb_def.Load(136u);
        uint  sh_stride_inv    = cb_def.Load(80u);
        uint  spot_g2044_inv   = cb_global.Load(2044u);
        float spot_s_bias_inv  = f16tof32(spot_g2044_inv);
        float spot_s_slp_inv   = f16tof32(spot_g2044_inv >> 16);
#endif

        bool is_ped_mat = ((mat_flg & 3u) == 1u);

        for (uint word = min_word; word <= max_word; ++word)
        {
            uint w_uni = WaveReadLaneFirst(word);
            uint tile_mask = asuint(t_tile_grid.Load(int4(int2(tile_xy), int(w_uni + 1u), 0)).x);
            uint wave_mask = WaveActiveBitOr(tile_mask);

            while (wave_mask != 0u)
            {
                uint wm_uni = WaveReadLaneFirst(wave_mask);
                uint bit = firstbitlow(wm_uni);
                uint bit_mask = 1u << (bit & 31u);
                wave_mask = wm_uni ^ bit_mask;

                if ((tile_mask & bit_mask) == 0u)
                    continue;

                uint light_idx = (w_uni << 5) + bit;
                uint lb = light_idx << 9; // 512 bytes per light

                // Load light header once per light (vs 4-5x duplicate loads in Oracle!)
                uint4  l_hdr64 = buf_lgt.Load4(lb + 64u);
                float  l_rough_boost = float(l_hdr64.w >> 24) * asfloat(0x3b808081u);

                float l_rough = rough;
                float l_alpha = alpha;
                float l_v_smith = v_smith;
                float l_rough_mip = rough_mip;
#if TL_HAS_WETNESS
                float l_wet_rough = ws.wet_rough;
                float l_wet_alpha = tl_wet_alpha(ws.wet_rough);
                float l_wet_rough_mip = tl_wet_rough_mip(ws.wet_amt, ws.wet_rough);
#endif
#if TL_MAT_SHEEN
                float l_sh_alpha    = sheen_alpha;
                float l_sh_lambda_v = sheen_lambda_v;
                float l_sh_dfg_w    = sheen_dfg_w;
#endif
                if (l_rough_boost > 0.0f)
                {
                    l_rough = mad(l_rough_boost, 1.0f - rough, rough);
                    l_alpha = max(asfloat(0x3a83126fu), l_rough * l_rough);
                    l_v_smith = sqrt(mad(NdotV * NdotV, mad(-l_alpha, l_alpha, 1.0f), l_alpha * l_alpha));
                    l_rough_mip = saturate((l_rough + asfloat(0xbda3d70au)) * asfloat(0x3f8b2164u));
#if TL_HAS_WETNESS
                    l_wet_rough = mad(l_rough_boost, 1.0f - ws.wet_rough, ws.wet_rough);
                    l_wet_alpha = max(asfloat(0x3a83126fu), l_wet_rough * l_wet_rough);
                    l_wet_rough_mip = (ws.wet_amt > 0.0f) ? saturate((l_wet_rough + asfloat(0xbda3d70au)) * asfloat(0x3f8b2164u)) : 0.0f;
#endif
#if TL_MAT_SHEEN
                    float l_sr = mad(l_rough_boost, 1.0f - base_rough, base_rough);
                    l_sh_alpha = max(asfloat(0x3a83126fu), l_sr * l_sr);
                    l_sh_lambda_v = tl_charlie_lambda(NdotV, l_sh_alpha);
                    l_sh_dfg_w = t_dfg_lut.SampleLevel(g_tl_s1, float2(NdotV, l_sr), 0.0f).w;
#endif
                }

                uint4  l_pos_u = buf_lgt.Load4(lb + 0u);
                uint4  l_d16   = buf_lgt.Load4(lb + 16u);
                uint4  l_d32   = buf_lgt.Load4(lb + 32u);

                float3 l_pos = asfloat(l_pos_u.xyz);
                float  l_inv_r2_f16 = f16tof32(l_pos_u.w);

                // Extract light direction, tangent, bitangent (wave-uniform!)
                float3 raw_dir = float3(f16tof32(l_d16.y), f16tof32(l_d16.y >> 16), f16tof32(l_d16.z));
                float3 raw_tan = float3(f16tof32(l_d32.x), f16tof32(l_d32.x >> 16), f16tof32(l_d32.y));
                float3 l_dir   = tl_normalize_safe(raw_dir);
                float3 l_tan   = tl_normalize_safe(raw_tan);
                float3 l_bitan = cross(l_dir, l_tan);

                float  l_radius = f16tof32(l_d32.w);
                float  l_length = f16tof32(l_d32.w >> 16);
                uint   l_flags  = l_d16.z;
                uint   l_type   = l_flags >> 30;
                bool   flag_no_nonped = ((l_flags & 0x20000u) == 0u);

                float3 to_light = l_pos - P_rel;
                float  dist2 = dot(to_light, to_light);
                float  inv_dist = rsqrt(dist2);
                float  dist = sqrt(dist2);
                float3 L_center = float3(
                    (to_light.x == 0.0f) ? 0.0f : (to_light.x * inv_dist),
                    (to_light.y == 0.0f) ? 0.0f : (to_light.y * inv_dist),
                    (to_light.z == 0.0f) ? 0.0f : (to_light.z * inv_dist));

                // ---- Light visibility / ped-flag / interior-fade / clip-plane gating ----
                // Reuses l_flags loaded at lb+24 (Oracle reloaded lb+24 4 separate times!)
                float vis = 0.0f;
                bool skip_vis = (!is_ped_mat && !flag_no_nonped);
                if (!skip_vis)
                {
#if TL_OPT_LIGHT_CACHE
                    uint lf24 = l_flags;
#else
                    uint lf24 = buf_lgt.Load(lb + 24u);
#endif
                    bool ped_excl = (((lf24 >> 26) & 1u) == 1u);
                    bool culled = is_ped_mat ? ped_excl : (!flag_no_nonped);
                    if (!culled)
                    {
                        vis = 1.0f;
                        if (!no_int_fade)
                        {
#if !TL_OPT_LIGHT_CACHE
                            lf24 = buf_lgt.Load(lb + 24u);
#endif
                            if (((lf24 >> 22) & 1u) == 1u)
                                vis = int_fade;
                            if (((lf24 >> 23) & 1u) == 1u)
                                vis = 1.0f - int_fade;
                        }

#if !TL_OPT_LIGHT_CACHE
                        lf24 = buf_lgt.Load(lb + 24u);
#endif
                        if (((lf24 >> 20) & 1u) == 1u)
                            vis *= ped_mask;
                        if (((lf24 >> 21) & 1u) == 1u)
                            vis *= (1.0f - ped_mask);

                        if ((lf24 & 0x1000000u) != 0u)
                        {
                            uint clip_word = buf_lgt.Load(lb + 60u);
                            uint n_clips = clip_word >> 24;
                            float clip_acc = 1.0f;
                            for (uint ci = 0u; ci < n_clips; ++ci)
                            {
                                float4 pl = asfloat(buf_lgt.Load4(lb + 160u + (ci << 5)));
                                float d_pl = saturate(dot(-to_light, pl.xyz) + pl.w);
                                clip_acc *= (d_pl * d_pl);
                            }
#if !TL_OPT_LIGHT_CACHE
                            lf24 = buf_lgt.Load(lb + 24u);
#endif
                            if (((lf24 >> 27) & 1u) == 1u)
                                clip_acc = 1.0f - clip_acc;
                            vis *= clip_acc;
                        }
                    }
                }

#if TL_MAT_TERRAIN_GLINTS
                if (tl_quad_sum_f(vis) == 0.0f)
#else
                if (vis == 0.0f)
#endif
                    continue;

                // ---- Shadow mask evaluation ----
                uint4 l_d80 = buf_lgt.Load4(lb + 80u);
                uint  sh_slot = l_d80.y & 511u;
                float sh_val = 1.0f;
                if (sh_slot != 511u)
                {
#if TL_OPT_DEDUP_LOADS
                    sh_val = tl_eval_shadow_mask(cb_def, buf_sh_off, t_sh_coarse, t_sh_fine,
                                                 sh_slot, px_i, sh_pack_flag_inv, sh_stride_inv);
#else
                    uint pf = cb_def.Load(136u);
                    sh_val = tl_eval_shadow_mask(cb_def, buf_sh_off, t_sh_coarse, t_sh_fine,
                                                 sh_slot, px_i, pf, 0u);
#endif
                }

                uint2 l_d96 = buf_lgt.Load2(lb + 96u);
                float sh_str = float(l_d96.x >> 24) * asfloat(0x3b808081u);
                float vis_sh = mad((sh_val - 1.0f) * asfloat(0x3b808081u), float(l_d96.x >> 24), 1.0f) * vis;
#if TL_MAT_TERRAIN_GLINTS
                if (tl_quad_sum_f(vis_sh) == 0.0f)
#else
                if (vis_sh == 0.0f)
#endif
                    continue;

                // ---- Fetch remaining light parameters ----
                uint4 l_d48  = buf_lgt.Load4(lb + 48u);
                uint4 l_d112 = buf_lgt.Load4(lb + 112u);

                float  l_rad2 = l_radius * l_radius;
                float  dot_to_dir = dot(to_light, l_dir);
                float2 rect_inv_sz = float2(f16tof32(l_d80.x), f16tof32(l_d80.x >> 16));
                float  l_intensity = asfloat(l_d80.z);

                uint proj_handle = l_d48.x & 0xFFFFFFu;
                uint env_handle  = l_hdr64.w & 0xFFFFFFu;
                bool has_proj = (proj_handle != 0u);
                bool has_env  = (env_handle != 0u);

                float dist_fade_bias  = asfloat(l_d48.z);
                float dist_fade_slope = f16tof32(l_d48.w);

                float max_mip = float((l_d16.x >> 18) & 15u);
                float2 env_uv_scale = float2(f16tof32(l_d112.y), f16tof32(l_d112.y >> 16));
                float2 env_uv_bias  = float2(f16tof32(l_d112.z), f16tof32(l_d112.z >> 16));

                // Spot-only roughness mip adjustment
                if (l_type == 1u)
                {
#if TL_OPT_DEDUP_LOADS
                    float s_bias = spot_s_bias_inv;
                    float s_slp  = spot_s_slp_inv;
#else
                    uint g2044 = cb_global.Load(2044u);
                    float s_bias = f16tof32(g2044);
                    float s_slp  = f16tof32(g2044 >> 16);
#endif
                    float f_r = saturate(s_bias + l_radius * s_slp);
                    float sr = sqrt(l_rough_mip);
                    l_rough_mip = mad(f_r, l_rough_mip - sr, sr);
#if TL_HAS_WETNESS
                    float sr_w = sqrt(l_wet_rough_mip);
                    l_wet_rough_mip = mad(f_r, l_wet_rough_mip - sr_w, sr_w);
#endif
                }

#if TL_HAS_WETNESS
                bool  use_wet_lobe = (ws.ssr_lobe_sel == 3u);
                float env_mip_spec = max_mip * (use_wet_lobe ? l_wet_rough_mip : l_rough_mip);
#else
                float env_mip_spec = max_mip * l_rough_mip;
#endif
                float NdotL_center = dot(N, L_center);

                // Outputs from light-type branch
                float  out_dist2 = dist2;
                float3 L_diff = L_center;
                float3 L_spec = L_center;
#if TL_HAS_WETNESS
                float3 L_spec_wet = L_center;
#endif
                float3 L_trans = L_center;
                float  inv_spec_dist = 1.0f;
                float  atten_diff = 0.0f;
                float  atten_diff_vis = 0.0f;
                float  atten_back = 0.0f;
                float  atten_spec = 0.0f;
                float3 proj_col = float3(1.0f, 1.0f, 1.0f);
                float3 env_spec_col = float3(1.0f, 1.0f, 1.0f);
                float3 env_diff_col = float3(1.0f, 1.0f, 1.0f);

                // ============================================================
                // Light Type Dispatch: 0=Sphere, 1=Spot, 2=Capsule, 3=Rect
                // ============================================================
                if (l_type == 1u)
                {
                    // ---- TYPE 1: SPOT / DISK LIGHT ----
                    float spot_off = float(l_hdr64.x >> 24) * asfloat(0x3b808081u);
                    float3 pos_off = l_pos + l_dir * spot_off;
                    float3 to_l_off = pos_off - P_rel;
                    float  d2_off = dot(to_l_off, to_l_off);
                    float  inv_d_off = rsqrt(d2_off);
                    float  d_along_off = dot(l_dir, to_l_off);
                    float  neg_dot_dir = -dot_to_dir;

                    float  near_clip = asfloat(buf_spot_near.Load(light_idx << 3));
                    float  near_pass = (neg_dot_dir <= near_clip) ? 1.0f : 0.0f;

                    float3 perp_vec = mad(-l_dir, neg_dot_dir, -to_light);
                    float  perp_len = sqrt(dot(perp_vec, perp_vec));

                    float  sin_max = f16tof32(l_hdr64.y);
                    float  sin_min = f16tof32(l_hdr64.y >> 16);
                    float  vol_s = f16tof32(l_d80.w);
                    float  vol_b = f16tof32(l_d80.w >> 16);
                    float  cone_s = f16tof32(l_d16.w);
                    float  cone_b = f16tof32(l_d16.w >> 16);

                    float  r_ratio = (l_rad2 == 0.0f) ? 0.0f : (l_rad2 * rcp(l_rad2 + d2_off));
                    float  lut_v = sqrt(saturate(mad(rsqrt(r_ratio), asfloat(0x3c257eb5u), asfloat(0xbc257eb5u))));
                    float  sq_ndl = sqrt(abs(NdotL_center));
                    float  lut_u = mad((NdotL_center < 0.0f) ? -sq_ndl : sq_ndl, 0.5f, 0.5f);
                    float2 h_vis = t_sphere_lut.SampleLevel(g_tl_s0, float2(lut_u, lut_v), 0.0f).xy;
                    float  horizon_vis = h_vis.x;

                    // Representative point on disk for specular
                    float  RdotD = saturate(dot(l_dir, R_vec));
                    float3 R_adj = R_vec - l_dir * (RdotD + asfloat(0x3a83126fu));
                    float  denom_p = dot(l_dir, R_adj);
                    float  t_plane = (d_along_off == 0.0f) ? 0.0f : (d_along_off * rcp(denom_p));
                    float3 p_hit = mad(R_adj, t_plane, -to_l_off);
                    float  hit_r_inv = rsqrt(dot(p_hit, p_hit));
                    float  disk_k = saturate((l_radius == 0.0f) ? 0.0f : (l_radius * hit_r_inv));
                    float3 rep_v = mad(disk_k, p_hit, to_l_off);
                    float  rep_inv = rsqrt(dot(rep_v, rep_v) + asfloat(0x358637bdu));

                    // Range, distance fade, cone & penumbra attenuation
                    float  w_rng = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                    float  w_df  = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                    float  cos_a = saturate(dot(-l_dir, L_center));
                    float  c_t = saturate(mad(cos_a, cone_s, cone_b));
                    // Quintic-ish smooth cone profile: c_t * (c_t^4 * (3 - 2*c_t^2) + c_t*(1 - c_t))
                    float  c_t2 = c_t * c_t;
                    float  cone_w = c_t * mad(c_t2 * c_t2, mad(-c_t, c_t, mad(-c_t, c_t, 3.0f)), mad(c_t, -c_t, c_t));

                    float  v_t = saturate(max(0.0f, neg_dot_dir - vol_b) * vol_s);
                    float  pen_w = mad((sin_max - sin_min) * (v_t * v_t), mad(v_t, -2.0f, 3.0f), sin_min);
                    float  p_t = saturate(pen_w * perp_len);
                    float  pen_atten = mad(-(p_t * p_t), mad(p_t, -2.0f, 3.0f), 1.0f);

                    float  a_base = (((w_rng * w_rng) * (near_pass * vis_sh)) * w_df) * cone_w * pen_atten;
                    atten_diff = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                    atten_diff_vis = atten_diff * horizon_vis;
                    atten_spec = (rep_inv * rep_inv) * a_base;
                    inv_spec_dist = rep_inv;
                    L_spec = rep_v * rep_inv;
#if TL_HAS_WETNESS
                    float3 p_hit_env = p_hit;
                    if (ws.wet_amt > 0.0f)
                    {
                        float3 R_wet_l = tl_wet_reflect(V_in, ws.N_wet);
                        float  RdotD_w = saturate(dot(l_dir, R_wet_l));
                        float3 R_adj_w = R_wet_l - l_dir * (RdotD_w + asfloat(0x3a83126fu));
                        float  t_pl_w  = (d_along_off == 0.0f) ? 0.0f : (d_along_off * rcp(dot(l_dir, R_adj_w)));
                        float3 p_hit_w = mad(R_adj_w, t_pl_w, -to_l_off);
                        float  dk_w    = saturate(tl_mul_z(l_radius, rsqrt(dot(p_hit_w, p_hit_w))));
                        float3 rep_w   = mad(dk_w, p_hit_w, to_l_off);
                        L_spec_wet = rep_w * rsqrt(dot(rep_w, rep_w) + asfloat(0x358637bdu));
                        if (use_wet_lobe) p_hit_env = p_hit_w;
                    }
#endif
                    L_diff = float3(
                        (to_l_off.x == 0.0f) ? 0.0f : (to_l_off.x * inv_d_off),
                        (to_l_off.y == 0.0f) ? 0.0f : (to_l_off.y * inv_d_off),
                        (to_l_off.z == 0.0f) ? 0.0f : (to_l_off.z * inv_d_off));
#if TL_HAS_BACK_TRANS
                    atten_back = atten_diff * h_vis.y;
                    float  VdotD_sp = saturate(mad(dot(l_dir, V_in), asfloat(0x3f8ccccdu), asfloat(0x3e4ccccdu)));
                    float3 V_adj_sp = V_in - l_dir * (VdotD_sp + asfloat(0x3a83126fu));
                    float  dz_sp_off = neg_dot_dir - spot_off;
                    float  t_pl_t = tl_mul_z(dz_sp_off, rcp(dot(l_dir, V_adj_sp)));
                    float3 p_hit_t = mad(V_adj_sp, t_pl_t, -to_l_off);
                    float  dk_t = saturate(tl_mul_z(l_radius, rsqrt(dot(p_hit_t, p_hit_t))));
                    float3 rep_t = mad(dk_t, p_hit_t, to_l_off);
                    float  rep_t_d2 = dot(rep_t, rep_t);
                    L_trans = (rep_t_d2 > asfloat(0x38d1b717u)) ? (rep_t * rsqrt(rep_t_d2)) : L_center;
#endif

                    if (has_proj)
                    {
                        float2 sp_s = float2(f16tof32(l_d32.z), f16tof32(l_d32.z >> 16));
                        float2 uv_s = float2(f16tof32(l_d112.x), f16tof32(l_d112.x >> 16));
                        float  proj_z = dot(l_dir, L_center) * sp_s.y;
                        float  inv_pz = rcp(proj_z);
                        float  px_u = dot(l_bitan, L_center) * sp_s.x;
                        float  px_v = dot(l_tan,   L_center) * sp_s.x;
                        float2 gobo_uv = float2(
                            mad(0.5f * uv_s.x, (px_u == 0.0f) ? 0.0f : (px_u * inv_pz), 0.5f),
                            mad(-0.5f * uv_s.y, (px_v == 0.0f) ? 0.0f : (px_v * inv_pz), 0.5f));
                        uint ph = WaveReadLaneFirst(proj_handle);
                        proj_col = tl_bindless_tex2d(ph).SampleLevel(g_tl_s3, gobo_uv, 0.0f).rgb;
                    }
                    if (has_env)
                    {
                        float  dz_off = neg_dot_dir - spot_off;
                        float  inv_z1 = rcp(1.0f + dz_off);
                        float  emip_d = max_mip * saturate(dz_off * rect_inv_sz.x);
                        float2 e_uv_d = float2(
                            mad(dot(-to_l_off, l_bitan) * env_uv_scale.x, inv_z1, env_uv_bias.x),
                            mad(-dot(-to_l_off, l_tan)  * env_uv_scale.y, inv_z1, env_uv_bias.y));
#if TL_HAS_WETNESS
                        float2 e_uv_s = float2(
                            mad(dot(p_hit_env, l_bitan), env_uv_scale.x, env_uv_bias.x),
                            mad(-dot(p_hit_env, l_tan),  env_uv_scale.y, env_uv_bias.y));
#else
                        float2 e_uv_s = float2(
                            mad(dot(p_hit, l_bitan), env_uv_scale.x, env_uv_bias.x),
                            mad(-dot(p_hit, l_tan),  env_uv_scale.y, env_uv_bias.y));
#endif
                        uint eh = WaveReadLaneFirst(env_handle);
                        Texture2D<float4> t_env = tl_bindless_tex2d(eh);
                        env_diff_col = t_env.SampleLevel(g_tl_s1, e_uv_d, emip_d).rgb;
                        env_spec_col = t_env.SampleLevel(g_tl_s1, e_uv_s, env_mip_spec).rgb;
                    }
                }
                else if (l_type == 0u)
                {
                    // ---- TYPE 0: SPHERE / POINT LIGHT ----
                    float r_ratio = (l_rad2 == 0.0f) ? 0.0f : (l_rad2 * rcp(dist2));
                    float lut_v = sqrt(saturate(mad(rsqrt(r_ratio), asfloat(0x3c257eb5u), asfloat(0xbc257eb5u))));
                    float sq_ndl = sqrt(abs(NdotL_center));
                    float lut_u = mad((NdotL_center < 0.0f) ? -sq_ndl : sq_ndl, 0.5f, 0.5f);
                    float2 h_vis = t_sphere_lut.SampleLevel(g_tl_s0, float2(lut_u, lut_v), 0.0f).xy;
                    float horizon_vis = h_vis.x;

                    // Closest point on sphere to reflection ray R_vec
                    float  RdotL = dot(to_light, R_vec);
                    float3 c_to_ray = mad(RdotL, R_vec, -to_light);
                    float  c_inv = rsqrt(dot(c_to_ray, c_to_ray));
                    float  sp_k = saturate((l_radius == 0.0f) ? 0.0f : (c_inv * l_radius));
                    float3 rep_v = mad(sp_k, c_to_ray, to_light);
                    float  rep_inv = rsqrt(dot(rep_v, rep_v));

                    float w_rng = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                    float w_df  = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                    float a_base = ((w_rng * w_rng) * vis_sh) * w_df;
                    atten_diff = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                    atten_diff_vis = atten_diff * horizon_vis;
                    atten_spec = (a_base == 0.0f) ? 0.0f : ((rep_inv * rep_inv) * a_base);
                    inv_spec_dist = rep_inv;
                    L_spec = float3(
                        (rep_v.x == 0.0f) ? 0.0f : (rep_v.x * rep_inv),
                        (rep_v.y == 0.0f) ? 0.0f : (rep_v.y * rep_inv),
                        (rep_v.z == 0.0f) ? 0.0f : (rep_v.z * rep_inv));
#if TL_HAS_WETNESS
                    if (ws.wet_amt > 0.0f)
                    {
                        float3 R_wet_l = tl_wet_reflect(V_in, ws.N_wet);
                        float3 c_ray_w = mad(dot(to_light, R_wet_l), R_wet_l, -to_light);
                        float  sp_kw   = saturate(tl_mul_z(l_radius, rsqrt(dot(c_ray_w, c_ray_w))));
                        L_spec_wet = tl_normalize_safe(mad(sp_kw, c_ray_w, to_light));
                    }
#endif
#if TL_HAS_BACK_TRANS
                    atten_back = atten_diff * h_vis.y;
                    float3 V_cam_s = -V_in;
                    float3 c_ray_t = mad(dot(to_light, V_cam_s), V_cam_s, -to_light);
                    float  sp_kt = saturate(tl_mul_z(l_radius, rsqrt(dot(c_ray_t, c_ray_t))));
                    L_trans = tl_normalize_safe(mad(sp_kt, c_ray_t, to_light));
#endif

                    float3 cube_d = float3(dot(l_bitan, L_center), -dot(l_tan, L_center), dot(l_dir, L_center));
                    if (has_proj)
                    {
                        uint ph = WaveReadLaneFirst(proj_handle);
                        proj_col = tl_bindless_texcube(ph).SampleLevel(g_tl_s0, cube_d, 0.0f).rgb;
                    }
                    if (has_env)
                    {
                        uint eh = WaveReadLaneFirst(env_handle);
                        TextureCube<float4> t_ecube = tl_bindless_texcube(eh);
                        env_diff_col = t_ecube.SampleLevel(g_tl_s2, cube_d, 40.0f * l_radius).rgb;
#if TL_HAS_WETNESS
                        float3 d_blend = lerp(use_wet_lobe ? L_spec_wet : L_spec, L_center, use_wet_lobe ? l_wet_rough : l_rough);
#else
                        float3 d_blend = lerp(L_spec, L_center, l_rough);
#endif
                        float  b_dot = dot(d_blend, to_light);
                        float  t_sph = b_dot - sqrt(mad(b_dot, b_dot, l_rad2 - dist2));
                        float3 hit_v = mad(t_sph, d_blend, -to_light);
                        float3 hit_local = float3(-dot(l_bitan, hit_v), dot(l_tan, hit_v), -dot(l_dir, hit_v));
                        float3 re_dir = tl_reproject_cube_dir(hit_local);
                        env_spec_col = t_ecube.SampleLevel(g_tl_s2, re_dir, env_mip_spec).rgb;
                    }
                }
                else if (l_type == 2u)
                {
                    // ---- TYPE 2: CAPSULE / TUBE LIGHT ----
                    float3 seg_vec = l_dir * l_length;
                    float3 p0 = l_pos - seg_vec * 0.5f;
                    float3 p0_to_p = P_rel - p0;
                    float  seg_len2 = dot(seg_vec, seg_vec);
                    float  t_diff = saturate(tl_mul_z(dot(seg_vec, p0_to_p), rcp(seg_len2)));
                    float3 p_closest = mad(t_diff, seg_vec, p0);
                    float3 to_c = p_closest - P_rel;
                    float  d2_c = dot(to_c, to_c);
                    float  inv_dc = rsqrt(d2_c);
                    float3 L_cap = float3(
                        (to_c.x == 0.0f) ? 0.0f : (to_c.x * inv_dc),
                        (to_c.y == 0.0f) ? 0.0f : (to_c.y * inv_dc),
                        (to_c.z == 0.0f) ? 0.0f : (to_c.z * inv_dc));

                    float  r_ratio = (l_rad2 == 0.0f) ? 0.0f : (l_rad2 * rcp(d2_c));
                    float  ndl_c = dot(N, L_cap);
                    float  lut_v = sqrt(saturate(mad(rsqrt(r_ratio), asfloat(0x3c257eb5u), asfloat(0xbc257eb5u))));
                    float  sq_ndl = sqrt(abs(ndl_c));
                    float  lut_u = mad((ndl_c < 0.0f) ? -sq_ndl : sq_ndl, 0.5f, 0.5f);
                    float2 h_vis = t_sphere_lut.SampleLevel(g_tl_s0, float2(lut_u, lut_v), 0.0f).xy;
                    float  horizon_vis = h_vis.x;

                    // Specular representative point on tube segment + sphere radius
                    float3 R_cap = lerp(R_vec, L_cap, l_alpha * l_alpha);
                    float3 p0_rel = p0 - P_rel;
                    float  SdR = dot(seg_vec, R_cap);
                    float  SdP = dot(seg_vec, p0_rel);
                    float  RdP = dot(R_cap, p0_rel);
                    float  t_spec_num = mad(SdR, RdP, -SdP);
                    float  t_spec_den = mad(-SdR, SdR, l_length * l_length);
                    float  t_spec = saturate(tl_mul_z(t_spec_num, rcp(t_spec_den)));
                    float3 p_seg_spec = mad(seg_vec, t_spec, p0_rel);
                    float3 c_to_ray = mad(dot(p_seg_spec, R_cap), R_cap, -p_seg_spec);
                    float  sp_k = saturate(rsqrt(dot(c_to_ray, c_to_ray) + asfloat(0x38d1b717u)) * l_radius);
                    float3 sp_off = sp_k * c_to_ray;
                    float3 rep_v = p_seg_spec + sp_off;
                    float  rep_inv = rsqrt(dot(rep_v, rep_v) + asfloat(0x38d1b717u));

                    float w_rng = saturate(mad(-l_inv_r2_f16 * d2_c, l_inv_r2_f16 * d2_c, 1.0f));
                    float w_df  = saturate(mad(dist_fade_slope, d2_c, dist_fade_bias));
                    float a_base = ((w_rng * w_rng) * vis_sh) * w_df;
                    atten_diff = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                    atten_diff_vis = atten_diff * horizon_vis;
                    atten_spec = (rep_inv * rep_inv) * a_base;
                    inv_spec_dist = rep_inv;
                    out_dist2 = d2_c;
                    L_diff = L_cap;
                    L_spec = rep_v * rep_inv;
#if TL_HAS_WETNESS
                    float3 p_seg_env = p_seg_spec;
                    float3 sp_off_env = sp_off;
                    float3 rep_v_env = rep_v;
                    float  rep_inv_env = rep_inv;
                    if (ws.wet_amt > 0.0f)
                    {
                        float3 R_wet_l = tl_wet_reflect(V_in, ws.N_wet);
                        float3 R_cap_w = lerp(R_wet_l, L_cap, l_wet_alpha * l_wet_alpha);
                        float  SdR_w   = dot(seg_vec, R_cap_w);
                        float  RdP_w   = dot(R_cap_w, p0_rel);
                        float  t_sp_w  = saturate(tl_mul_z(mad(SdR_w, RdP_w, -SdP), rcp(mad(-SdR_w, SdR_w, l_length * l_length))));
                        float3 p_seg_w = mad(seg_vec, t_sp_w, p0_rel);
                        float3 c_ray_w = mad(dot(p_seg_w, R_cap_w), R_cap_w, -p_seg_w);
                        float3 sp_off_w = saturate(rsqrt(dot(c_ray_w, c_ray_w) + asfloat(0x38d1b717u)) * l_radius) * c_ray_w;
                        float3 rep_w   = p_seg_w + sp_off_w;
                        float  rinv_w  = rsqrt(dot(rep_w, rep_w) + asfloat(0x38d1b717u));
                        L_spec_wet = rep_w * rinv_w;
                        if (use_wet_lobe)
                        {
                            p_seg_env = p_seg_w; sp_off_env = sp_off_w;
                            rep_v_env = rep_w;   rep_inv_env = rinv_w;
                        }
                    }
#endif
#if TL_HAS_BACK_TRANS
                    atten_back = atten_diff * h_vis.y;
                    float3 V_cam_c = -V_in;
                    float  SdV = dot(seg_vec, V_cam_c);
                    float  VdP = dot(V_cam_c, p0_rel);
                    float  t_tr = saturate(tl_mul_z(mad(SdV, VdP, -SdP), rcp(mad(-SdV, SdV, l_length * l_length))));
                    float3 p_seg_t = mad(seg_vec, t_tr, p0_rel);
                    float3 c_ray_t = mad(dot(p_seg_t, V_cam_c), V_cam_c, -p_seg_t);
                    float  sp_kt = saturate(tl_mul_z(l_radius, rsqrt(dot(c_ray_t, c_ray_t))));
                    L_trans = tl_normalize_safe(mad(sp_kt, c_ray_t, p_seg_t));
#endif

                    float  cap_bias = float(l_d48.x >> 24) * asfloat(0x3b808081u);
                    float3 cube_v = mad(cap_bias, l_pos - p_closest, to_c);
                    float3 cube_d = float3(dot(l_bitan, cube_v), -dot(l_tan, cube_v), dot(l_dir, cube_v));
                    if (has_proj)
                    {
                        uint ph = WaveReadLaneFirst(proj_handle);
                        proj_col = tl_bindless_texcube(ph).SampleLevel(g_tl_s0, cube_d, 0.0f).rgb;
                    }
                    if (has_env)
                    {
                        uint eh = WaveReadLaneFirst(env_handle);
                        TextureCube<float4> t_ecube = tl_bindless_texcube(eh);
                        env_diff_col = t_ecube.SampleLevel(g_tl_s2, cube_d, 40.0f * l_radius).rgb;
#if TL_HAS_WETNESS
                        float3 d_blend = mad(-sp_off_env, use_wet_lobe ? l_wet_rough : l_rough, rep_v_env) * rep_inv_env;
                        float  b_dot = dot(d_blend, p_seg_env);
                        float  t_sph = b_dot - sqrt(mad(b_dot, b_dot, l_rad2 - dot(p_seg_env, p_seg_env)));
#else
                        float3 d_blend = mad(-sp_off, l_rough, rep_v) * rep_inv;
                        float  b_dot = dot(d_blend, p_seg_spec);
                        float  t_sph = b_dot - sqrt(mad(b_dot, b_dot, l_rad2 - dot(p_seg_spec, p_seg_spec)));
#endif
                        float3 hit_v = mad(t_sph, d_blend, P_rel - l_pos);
                        float3 hit_local = float3(-dot(l_bitan, hit_v), dot(l_tan, hit_v), -dot(l_dir, hit_v));
                        float3 re_dir = tl_reproject_cube_dir(hit_local);
                        env_spec_col = t_ecube.SampleLevel(g_tl_s2, re_dir, env_mip_spec).rgb;
                    }
                }
                else
                {
                    // ---- TYPE 3: RECTANGULAR AREA LIGHT ----
                    if (dot_to_dir < 0.0f)
                    {
                        float3 p_from_l = -to_light;
                        float  lx = dot(p_from_l, l_tan);
                        float  ly = dot(p_from_l, l_bitan);

                        // Edge barn-door falloff along local X and Y axes
                        float  cl_x = (lx >= 0.0f) ? l_radius : -l_radius;
                        float  cl_y = (ly >= 0.0f) ? l_length : -l_length;
                        float3 ex_v = mad(-cl_x, l_tan,   mad(-ly, l_bitan, p_from_l));
                        float3 ey_v = mad(-cl_y, l_bitan, mad(-lx, l_tan,   p_from_l));
                        float3 ex_n = tl_normalize_safe(ex_v);
                        float3 ey_n = tl_normalize_safe(ey_v);
                        float  cos_x = dot(ex_n, l_tan);
                        float  cos_y = dot(ey_n, l_bitan);
                        cos_x = (lx >= 0.0f) ? -cos_x : cos_x;
                        cos_y = (ly >= 0.0f) ? -cos_y : cos_y;

                        float2 bd_x = float2(f16tof32(l_d16.w), f16tof32(l_d16.w >> 16));
                        float2 bd_y = float2(f16tof32(l_d32.z), f16tof32(l_d32.z >> 16));
                        float  tx = saturate(mad(cos_x, bd_x.x, bd_x.y));
                        float  ty = saturate(mad(cos_y, bd_y.x, bd_y.y));
                        float  w_rng = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                        float  w_df  = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                        float  sm_xy = (w_rng * tx * ty) * (w_rng * tx * ty) * mad(-2.0f, tx, 3.0f) * mad(ty, -2.0f, 3.0f);
                        float  a_base = (w_df * vis_sh) * sm_xy;

                        // 4 corners of rectangle -> exact spherical-rectangle solid angle via 4x acos_poly
                        float3 rx_v = l_tan * l_radius;
                        float3 ry_v = l_bitan * l_length;
                        float3 c0 = tl_normalize_safe(to_light + rx_v + ry_v);
                        float3 c1 = tl_normalize_safe(to_light + (rx_v - ry_v));
                        float3 c2 = tl_normalize_safe(to_light - (rx_v - ry_v));
                        float3 c3 = tl_normalize_safe(to_light - rx_v - ry_v);

                        float3 n01 = tl_normalize_safe(cross(c0, c1));
                        float3 n13 = tl_normalize_safe(cross(c1, c3));
                        float3 n32 = tl_normalize_safe(cross(c3, c2));
                        float3 n20 = tl_normalize_safe(cross(c2, c0));

                        float omega = max(0.0f,
                            (tl_acos_poly(dot(n13, n01)) - asfloat(0x40c90fdbu)) +
                            tl_acos_poly(dot(n01, n20)) +
                            tl_acos_poly(dot(n20, n32)) +
                            tl_acos_poly(dot(n32, n13)));

                        float ndl_avg = mad(4.0f, saturate(NdotL_center),
                            saturate(dot(N, c0)) + saturate(dot(N, c1)) + saturate(dot(N, c2)) + saturate(dot(N, c3)));
                        atten_diff = (l_intensity * a_base) * omega;
                        atten_diff_vis = (atten_diff * asfloat(0x3d22f983u)) * ndl_avg; // / (8*PI)
#if TL_HAS_BACK_TRANS
                        float ndl_back_sum =
                            saturate(-dot(N, c0)) + saturate(-dot(N, c1)) + saturate(-dot(N, c2)) + saturate(-dot(N, c3));
                        atten_back = (atten_diff * asfloat(0x3da2f983u)) * ndl_back_sum; // / (4*PI)
#endif

                        // Representative point on rectangle plane clamped to [-radius, +radius] x [-length, +length]
                        float  RdotD = saturate(dot(l_dir, R_vec));
                        float3 R_adj = R_vec - l_dir * (RdotD + asfloat(0x3a83126fu));
                        float  t_pl = dot_to_dir * rcp(dot(l_dir, R_adj));
                        float3 p_hit = mad(R_adj, t_pl, p_from_l);
                        float  hx_raw = dot(p_hit, l_tan);
                        float  hy_raw = dot(p_hit, l_bitan);
                        float  hx = clamp(hx_raw, -l_radius, l_radius);
                        float  hy = clamp(hy_raw, -l_length, l_length);
                        float3 rep_v = mad(l_bitan, hy, mad(l_tan, hx, to_light));
                        float  rep_inv = rsqrt(dot(rep_v, rep_v) + asfloat(0x358637bdu));
                        L_spec = rep_v * rep_inv;
                        inv_spec_dist = rep_inv;
                        atten_spec = ((rep_inv * rep_inv) * a_base) * saturate(-dot(l_dir, L_spec));
#if TL_HAS_WETNESS
                        float hx_env = hx_raw;
                        float hy_env = hy_raw;
                        if (ws.wet_amt > 0.0f)
                        {
                            float3 R_wet_l = tl_wet_reflect(V_in, ws.N_wet);
                            float  RdotD_w = saturate(dot(l_dir, R_wet_l));
                            float3 R_adj_w = R_wet_l - l_dir * (RdotD_w + asfloat(0x3a83126fu));
                            float  t_pl_w  = dot_to_dir * rcp(dot(l_dir, R_adj_w));
                            float3 p_hit_w = mad(R_adj_w, t_pl_w, p_from_l);
                            float  hx_rw   = dot(p_hit_w, l_tan);
                            float  hy_rw   = dot(p_hit_w, l_bitan);
                            float  hx_w    = clamp(hx_rw, -l_radius, l_radius);
                            float  hy_w    = clamp(hy_rw, -l_length, l_length);
                            float3 rep_w   = mad(l_bitan, hy_w, mad(l_tan, hx_w, to_light));
                            L_spec_wet = rep_w * rsqrt(dot(rep_w, rep_w) + asfloat(0x358637bdu));
                            if (use_wet_lobe) { hx_env = hx_rw; hy_env = hy_rw; }
                        }
#endif
#if TL_HAS_BACK_TRANS
                        float  VdotD_r = saturate(mad(dot(l_dir, V_in), asfloat(0x3f8ccccdu), asfloat(0x3e4ccccdu)));
                        float3 V_adj_r = V_in - l_dir * (VdotD_r + asfloat(0x3a83126fu));
                        float  t_pl_t = dot_to_dir * rcp(dot(l_dir, V_adj_r));
                        float3 p_hit_t = mad(V_adj_r, t_pl_t, p_from_l);
                        float  hxt = clamp(dot(p_hit_t, l_tan),   -l_radius, l_radius);
                        float  hyt = clamp(dot(p_hit_t, l_bitan), -l_length, l_length);
                        L_trans = tl_normalize_safe(mad(l_bitan, hyt, mad(l_tan, hxt, to_light)));
#endif

                        if (has_proj)
                        {
                            float2 uv_s = float2(f16tof32(l_d112.x), f16tof32(l_d112.x >> 16));
                            float  inv_1md = 0.5f * rcp(1.0f - dot_to_dir);
                            float2 p_uv = float2(
                                mad(uv_s.x * (rect_inv_sz.y * ly), inv_1md, 0.5f),
                                mad(-(uv_s.y * (rect_inv_sz.x * lx)), inv_1md, 0.5f));
                            uint ph = WaveReadLaneFirst(proj_handle);
                            proj_col = tl_bindless_tex2d(ph).SampleLevel(g_tl_s0, p_uv, 0.0f).rgb;
                        }
                        if (has_env)
                        {
                            float inv_1md = rcp(1.0f - dot_to_dir);
                            float emip_d = max_mip * saturate((-0.5f * dot_to_dir) * (rect_inv_sz.x + rect_inv_sz.y));
                            float2 e_uv_d = float2(
                                mad(env_uv_scale.x * ly, inv_1md, env_uv_bias.x),
                                mad(-(env_uv_scale.y * lx), inv_1md, env_uv_bias.y));
#if TL_HAS_WETNESS
                            float2 e_uv_s = float2(
                                mad(hy_env, env_uv_scale.x, env_uv_bias.x),
                                mad(-hx_env, env_uv_scale.y, env_uv_bias.y));
#elif TL_MAT_TERRAIN_GLINTS
                            float2 e_uv_s = float2(
                                mad(hy_raw, env_uv_scale.x, env_uv_bias.x),
                                mad(-hx_raw, env_uv_scale.y, env_uv_bias.y));
#else
                            float2 e_uv_s = float2(
                                mad(hy, env_uv_scale.x, env_uv_bias.x),
                                mad(-hx, env_uv_scale.y, env_uv_bias.y));
#endif
                            uint eh = WaveReadLaneFirst(env_handle);
                            Texture2D<float4> t_env = tl_bindless_tex2d(eh);
                            env_diff_col = t_env.SampleLevel(g_tl_s1, e_uv_d, emip_d).rgb;
                            env_spec_col = t_env.SampleLevel(g_tl_s1, e_uv_s, env_mip_spec).rgb;
                        }
                    }
                }

                // ============================================================
                // Light Color, Tint, Underwater Extinction, Env Mod & BRDF
                // ============================================================
                uint  col_idx = l_d16.x & 511u;
                float4 lc_raw = asfloat(buf_light_col.Load4(col_idx << 4));
                float3 l_col  = lc_raw.rgb * lc_raw.a;
                float  ind_scale = f16tof32((l_hdr64.z << 5) & 0x7FE0u);
                float  area_norm_base = f16tof32(l_hdr64.z >> 16);

                if (has_proj)
                {
                    uint tint24 = l_hdr64.x & 0xFFFFFFu;
                    float3 pc = proj_col;
                    if (tint24 != 0u)
                    {
                        float3 tint_rgb = float3(
                            float(tint24 & 255u),
                            float((tint24 >> 8) & 255u),
                            float(tint24 >> 16)) * asfloat(0x3b808081u);
                        pc = saturate(tint_rgb + (1.0f - pc.g)) * pc.r;
                    }
                    float fade_t = saturate(mad(f16tof32(l_d48.y), out_dist2, asfloat(l_d96.y)));
                    pc = lerp(pc, float3(1.0f, 1.0f, 1.0f), fade_t);
                    l_col *= pc;
                    ind_scale = (ind_scale * asfloat(0x3eaaaaabu)) * (pc.r + pc.g + pc.b);
                }

                // Optional underwater Beer-Lambert extinction + upward cone (bit 18 of l_flags)
                if ((l_flags & 0x40000u) != 0u)
                {
                    float3 ext_tr = exp2((asfloat(0xbfb8aa3bu) * ext_rgb) * dist);
                    float up = max(0.0f, -L_center.z);
                    float up3 = (up * up) * up;
                    l_col *= (ext_tr * up3);
                }

                float3 l_col_diff = l_col;
                float3 l_col_spec = l_col;
#if TL_HAS_WETNESS
                float3 l_col_spec_wet = l_col;
#endif
                if (has_env)
                {
                    float env_blend = float((l_d80.y >> 9) & 255u) * asfloat(0x3b808081u);
                    l_col_diff = l_col * lerp(float3(1.0f, 1.0f, 1.0f), env_diff_col, env_blend);
#if TL_HAS_WETNESS
                    float chosen_r = use_wet_lobe ? l_wet_rough : l_rough;
                    float w_b = saturate((abs(chosen_r - l_rough)     - asfloat(0x3dcccccdu)) * 10.0f);
                    float w_w = saturate((abs(chosen_r - l_wet_rough) - asfloat(0x3dcccccdu)) * 10.0f);
                    l_col_spec     = l_col * lerp(env_spec_col, float3(1.0f, 1.0f, 1.0f), w_b);
                    l_col_spec_wet = l_col * lerp(env_spec_col, float3(1.0f, 1.0f, 1.0f), w_w);
#else
                    l_col_spec = l_col * env_spec_col;
#endif
                }

                const float3 kLuma = float3(asfloat(0x3e59999au), asfloat(0x3f372474u), asfloat(0x3d93a92au));
                float ls_luma = dot(kLuma, l_col_spec);
                l_col_spec = lerp(l_col_spec, ls_luma.xxx, desat_factor);
#if TL_HAS_WETNESS
                float lsw_luma = dot(kLuma, l_col_spec_wet);
                l_col_spec_wet = lerp(l_col_spec_wet, lsw_luma.xxx, desat_factor);
#endif

#if TL_MAT_TERRAIN_GLINTS
                if (tl_quad_sum_f(atten_diff) > 0.0f)
#else
                if (atten_diff > 0.0f)
#endif
                {
                    float3 H_diff = tl_normalize_safe(L_diff - V_in);
                    float3 H_spec = tl_normalize_safe(L_spec - V_in);
                    float NdotL_d = saturate(dot(N, L_diff));
                    float NdotL_s = saturate(dot(N, L_spec));
                    float LdotH_d = saturate(dot(L_diff, H_diff));
                    float NdotH_s = saturate(dot(N, H_spec));
                    float LdotH_s = saturate(dot(L_spec, H_spec));
                    float aux_sc  = (lc_raw.a * atten_diff_vis) * ind_scale;
                    float area_p  = area_norm_base * inv_spec_dist;

#if TL_USE_P1D_BRDF
  #if TL_MAT_TERRAIN_GLINTS
                    uint hair_sh_idx = (l_d16.x >> 9) & 511u;
                    bool use_1632 = (hair_sh_idx == 511u) || (((rage_raw_srv(ud0, 0u).Load(hair_sh_idx * 136u) >> 5) & 1u) != 0u);
                    float fade_max = asfloat(cb_global.Load(use_1632 ? 1632u : 1628u));
                    float light_fade = 0.0f;
                    if (fade_max < 1.0f)
                    {
                        float lo_f = saturate(fade_max - max(asfloat(0x38d1b717u), asfloat(cb_global.Load(1636u))));
                        light_fade = saturate(mad(out_dist2, l_inv_r2_f16, -lo_f) * tl_fade_rcp_safe(fade_max - lo_f));
                    }
                    float glint_fade_loc = (light_fade < 1.0f)
                        ? max(light_fade, tl_glint_cam_fade(cb_global, cb_12, v68.y, lin_z))
                        : light_fade;
  #endif
  #if TL_HAS_WETNESS
                    float3 H_wet     = tl_normalize_safe(L_spec_wet - V_in);
                    float  NdotL_wet = saturate(dot(ws.N_wet, L_spec_wet));
                    float  NdotH_wet = saturate(dot(ws.N_wet, H_wet));
                    float  LdotH_wet = saturate(dot(L_spec_wet, H_wet));
  #endif
                    tl_eval_brdf_p1d(
                        acc,
  #if TL_MAT_TRANSLUCENCY
                        tp, dot(-V_in, L_trans), (atten_back * asfloat(0x3b808081u)) * float((l_d48.w >> 16) & 255u),
  #endif
  #if TL_MAT_TERRAIN_GLINTS
                        gs, H_spec.xy, glint_fade_loc,
  #endif
  #if TL_HAS_WETNESS
                        ws.wet_amt, l_wet_alpha, tl_wet_ndotv(V_in, ws.N_wet), NdotL_wet, NdotH_wet, LdotH_wet,
    #if TL_MAT_TERRAIN_GLINTS
                        H_wet.xy,
    #endif
                        l_col_spec_wet,
  #endif
                        l_alpha, l_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
                        NdotL_d, NdotL_s, LdotH_d, NdotH_s, LdotH_s,
                        area_p, atten_diff_vis, atten_spec, aux_sc,
                        l_col_diff, l_col_spec);
#elif TL_MAT_SHEEN
                    float atten_back_sc = (atten_back * asfloat(0x3b808081u)) * float((l_d48.w >> 16) & 255u);
                    float VdotL_back = dot(-V_in, L_trans);
                    tl_eval_brdf_sheen(
                        acc, tp, sheen_has_tr, sheen_col, l_sh_alpha, l_sh_lambda_v, l_sh_dfg_w,
                        l_alpha, l_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
                        NdotL_d, NdotL_s, LdotH_d, NdotH_s, LdotH_s,
                        VdotL_back, area_p, atten_diff_vis, atten_back_sc, atten_spec, aux_sc,
                        l_col_diff, l_col_spec);
#elif TL_MAT_TRANSLUCENCY
                    float atten_back_sc = (atten_back * asfloat(0x3b808081u)) * float((l_d48.w >> 16) & 255u);
                    float VdotL_back = dot(-V_in, L_trans);
                    tl_eval_brdf_translucency(
                        acc, tp, l_alpha, l_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
                        NdotL_d, NdotL_s, LdotH_d, NdotH_s, LdotH_s,
                        VdotL_back, area_p, atten_diff_vis, atten_back_sc, atten_spec, aux_sc,
                        l_col_diff, l_col_spec);
#else
                    tl_eval_brdf_standard(
                        acc, l_alpha, l_v_smith, NdotV, f0, f0_lum, diff_lut_inv_pi,
                        NdotL_d, NdotL_s, LdotH_d, NdotH_s, LdotH_s,
                        area_p, atten_diff_vis, atten_spec, aux_sc,
                        l_col_diff, l_col_spec);
#endif
                }
            }
        }
    }

    // ------------------------------------------------------------------------
    // 9. Post-Light-Loop Indirect IBL (DFG LUT + SSR + SSGI)
    // ------------------------------------------------------------------------
    float2 exp_pair = asfloat(rage_raw_srv(ud0, 21u).Load2(0u));
#if TL_OPT_DEDUP_LOADS
    float2 inv_wh = v68.zw;
#else
    float2 inv_wh = asfloat(rage_raw_srv(ud1, 4u).Load2(76u));
#endif
    float2 scr_uv = px_center * inv_wh;

    float3 dfg = t_dfg_lut.SampleLevel(g_tl_s1, float2(NdotV, rough), 0.0f).rgb;
    float3 gi  = tl_tex2d(ud0, 126u).SampleLevel(g_tl_s0, scr_uv, 0.0f).rgb;

    const float3 kLuma = float3(asfloat(0x3e59999au), asfloat(0x3f372474u), asfloat(0x3d93a92au));
    float  dfg_ms = rcp(dfg.y) - 1.0f;
    float3 dfg_f_diff = mad(-dfg.x, f0_lum - f0, mad(-dfg.y, f0, 1.0f)) * dfg.z;
    float3 dfg_f_spec = mad(dfg.x, f0_lum - f0, dfg.y * f0);
    float3 dfg_comp   = mad(dfg_ms, f0, 1.0f);
    float3 ibl_spec_w = float3(
        (dfg_f_spec.x == 0.0f) ? 0.0f : (dfg_f_spec.x * dfg_comp.x),
        (dfg_f_spec.y == 0.0f) ? 0.0f : (dfg_f_spec.y * dfg_comp.y),
        (dfg_f_spec.z == 0.0f) ? 0.0f : (dfg_f_spec.z * dfg_comp.z));

#if TL_MAT_SHEEN
    float3 ssr_base_raw;
    float3 ssr_sheen_raw = float3(0.0f, 0.0f, 0.0f);
    if (has_sheen)
    {
        ssr_base_raw  = tl_tex2d(ud0, 50u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
        ssr_sheen_raw = tl_tex2d(ud0, 57u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
    }
    else
    {
        ssr_base_raw  = tl_tex2d(ud0, 57u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
#if !TL_OPT_SAFE_MATH
        ssr_sheen_raw = tl_tex2d(ud0, 50u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
#endif
    }
    float3 ssr_base  = ssr_base_raw  * exp_pair.x;
    float3 ssr_sheen = ssr_sheen_raw * exp_pair.x;
    float3 ssr_base_desat  = lerp(ssr_base,  dot(kLuma, ssr_base).xxx,  desat_factor);
    float3 ssr_sheen_desat = lerp(ssr_sheen, dot(kLuma, ssr_sheen).xxx, desat_factor);

    float  ibl_sheen_max   = max(sheen_col.r, max(sheen_col.g, sheen_col.b));
    float  ibl_sheen_trans = max(0.0f, mad(-ibl_sheen_max, sheen_dfg_w, 1.0f));
    float3 ibl_diff = ((dfg_f_diff * gi) * exp_pair.x) * ibl_sheen_trans;
    float3 ibl_spec = mad(sheen_dfg_w * sheen_col, ssr_sheen_desat, (ibl_spec_w * ssr_base_desat) * ibl_sheen_trans);
#elif TL_HAS_WETNESS
    float3 ssr_base_raw;
    if (ws.ssr_lobe_sel == 0u)
    {
        ssr_base_raw = tl_tex2d(ud0, 57u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
    }
    else
    {
        ssr_base_raw = tl_tex2d(ud0, 50u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
    }
    float3 ssr_base = ssr_base_raw * exp_pair.x;
    float3 ssr_base_desat = lerp(ssr_base, dot(kLuma, ssr_base).xxx, desat_factor);

    float3 ibl_diff = (dfg_f_diff * gi) * exp_pair.x;
    float3 ibl_spec = ibl_spec_w * ssr_base_desat;

    if (ws.wet_amt > 0.0f)
    {
        float2 dfg_wet = t_dfg_lut.SampleLevel(g_tl_s1, float2(tl_wet_ndotv(V_in, ws.N_wet), ws.wet_rough), 0.0f).xy;
        float  wet_F_ibl = ws.wet_amt * mad(asfloat(0x3f7ae148u), dfg_wet.x, asfloat(0x3ca3d70au) * dfg_wet.y);
        float3 ssr_wet_raw;
        if (ws.ssr_lobe_sel == 3u)
        {
            ssr_wet_raw = tl_tex2d(ud0, 57u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
        }
        else
        {
            ssr_wet_raw = tl_tex2d(ud0, 50u).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb;
        }
        float3 ssr_wet = ssr_wet_raw * exp_pair.x;
        float3 ssr_wet_desat = lerp(ssr_wet, dot(kLuma, ssr_wet).xxx, desat_factor);
        float  wet_trans_ibl = 1.0f - wet_F_ibl;
        ibl_diff *= wet_trans_ibl;
        ibl_spec  = mad(ssr_wet_desat, wet_F_ibl, ibl_spec * wet_trans_ibl);
    }
#else
    float3 ssr = tl_tex2d(ud0, 57u ).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb * exp_pair.x;
    float ssr_luma = dot(kLuma, ssr);
    float3 ssr_desat = lerp(ssr, ssr_luma.xxx, desat_factor);

    float3 ibl_diff = (dfg_f_diff * gi) * exp_pair.x;
    float3 ibl_spec = ibl_spec_w * ssr_desat;
#endif

    // ------------------------------------------------------------------------
    // 10. Optional Ped / Interior Rim Boost
    // ------------------------------------------------------------------------
    uint rim_flag = ((mat_flg & 3u) == 1u) ? 1u : 0u;
    if (has_valid_id)
    {
#if TL_OPT_DEDUP_LOADS
        rim_flag |= ((cached_room_flags >> 1) & 1u);
#else
        uint rid = tl_lookup_room_id(rage_raw_srv(ud0, 42u), id16);
        uint rf = rage_raw_srv(ud0, 7u).Load((rid << 5) + 4u);
        rim_flag |= ((rf >> 1) & 1u);
#endif
    }

    if (rim_flag != 0u)
    {
        ByteAddressBuffer cb_rim = rage_raw_srv(ud0, 44u);
        float4 r144 = asfloat(cb_rim.Load4(144u));
        float3 r164 = asfloat(cb_rim.Load4(164u)).xyz;
        float  r24  = asfloat(cb_rim.Load(24u));
        float3 r0   = asfloat(cb_rim.Load4(0u)).xyz;

        float f_pow = exp2(tl_mul_z(r144.w, log2(saturate(1.0f - NdotV))));
        float d_t   = saturate(tl_mul_zz(lin_z, rcp(r144.x)));
        float d_fac = lerp(r144.y, r144.z, d_t);
        float n_fac = saturate(N.z + r164.z);
        float a_fac = lerp(r164.x, r164.y, f_pow);
        float rim_w = r24 * tl_mul_z(n_fac * d_fac, a_fac);
        float3 rim_c = r0 * rim_w;
        ibl_diff = mad(rim_c, ibl_diff, ibl_diff);
        ibl_spec = mad(rim_c, ibl_spec, ibl_spec);
    }

    float3 total_diff = mad(ibl_diff, caustic_out.y, ibl_diff + acc.diff);
    float3 total_spec = ibl_spec + acc.spec;

    // ------------------------------------------------------------------------
    // 11. Bent-Normal Specular Micro-Occlusion (Jimenez cone-intersection)
    // ------------------------------------------------------------------------
    float bn_strength = asfloat(cb_22.Load(552u));
    if ((mat_flg & 7u) != 6u && bn_strength > 0.0f)
    {
        uint2 bn_dims = cb_def.Load2(528u);
        uint2 bn_px = uint2(float2(bn_dims) * scr_uv);
        float3 bn_raw = tl_tex2d(ud0, 134u).Load(int3(int2(bn_px), 0)).rgb * 2.0f - 1.0f;
        float  bn_len2 = dot(bn_raw, bn_raw);
        float  bn_len = saturate(sqrt(bn_len2));
        if (bn_len < 1.0f)
        {
            float3 bn_n = tl_normalize_safe(bn_raw);
            float3 bn_mix = tl_normalize_safe(lerp(bn_n, N, bn_len));
            float  r_bn = max(asfloat(0x3dcccccd), rough);
            float  inv_len = rcp(max(asfloat(0x38d1b717u), bn_len));
            float  cos_cone = tl_mul_z(dot(bn_mix, R_vec), inv_len);
            float  diff_r = abs(r_bn - bn_len);
            float  sum_r  = r_bn + bn_len;
            float  angle_num = mad(mad(cos_cone * cos_cone, asfloat(0xbf32b8b7u), asfloat(0xbf5f66e8u)),
                                   cos_cone, mad(diff_r, asfloat(0xc0490fdbu), asfloat(0x3fc90fdbu)));
            float  angle_den = mad(asfloat(0x40490fdbu), sum_r, -(asfloat(0x40490fdbu) * diff_r));
            float  occ_raw = saturate((-angle_num == 0.0f) ? 1.0f : mad(-angle_num, rcp(angle_den), 1.0f));

            float3 bn_p = asfloat(cb_def.Load4(68u)).xyz;
            float  inv_span = rcp(bn_p.z - bn_p.y);
            // Preserve Oracle's +Inf clamp on zero span
            if ((asuint(inv_span) & 0x7FFFFFFFu) == 0x7F800000u)
                inv_span = asfloat(0x7F800000u);
            float  occ_remap = saturate((occ_raw - bn_p.y) * inv_span);
            float  w_bn = max(0.0f, mad(-bn_p.x, rough, bn_strength));
            total_spec *= mad(w_bn, occ_remap - 1.0f, 1.0f);
        }
    }

    float3 final_spec = total_spec + acc.aux_diff;

    // ------------------------------------------------------------------------
    // 12. Optional Interior Pulsing Highlight
    // ------------------------------------------------------------------------
    if (has_valid_id)
    {
#if TL_OPT_DEDUP_LOADS
        uint rid = cached_room_id;
        uint rf  = cached_room_flags;
        float def492 = cached_def492;
#else
        uint rid = tl_lookup_room_id(rage_raw_srv(ud0, 42u), id16);
        uint rf  = rage_raw_srv(ud0, 7u).Load((rid << 5) + 4u);
        float def492 = asfloat(cb_def.Load(492u));
#endif
        float pulse_amp = (1.0f - def492) * (float(rf >> 24) * asfloat(0x3b808081u));
        if (asuint(pulse_amp) != 0u)
        {
            float  r_phase = asfloat(buf_room.Load((rid << 5) + 20u));
            uint   pal_off = (14u + ((rf >> 2) & 14u)) << 4;
            float3 pal_col = asfloat(cb_def.Load3(pal_off)) * pulse_amp;
            float  time_s  = asfloat(cb_global.Load(1544u));
            float4 p176    = asfloat(cb_def.Load4(176u));
            float3 p208    = asfloat(cb_def.Load4(208u)).xyz;

            float arg = (p176.x * time_s) + (r_phase + P_world.x);
            float cyc = arg * asfloat(0x3e22f983u); // / (2*PI)
            float f_cyc = mad(arg, asfloat(0x3e22f983u), -trunc(cyc));
            float r_cyc = (f_cyc == 0.0f) ? f_cyc : (f_cyc - round(f_cyc));
            float s_abs = (abs(r_cyc) == 0.5f) ? 0.0f : abs(sin(r_cyc * asfloat(0x40c90fdbu)));
            float wave = s_abs * rcp(max(asfloat(0x3c23d70au), mad(s_abs, 1.0f - p208.z, p208.z)));

            float dt = mad(p208.x, lin_z, p208.y);
            float dist_env = saturate((dt * dt) * mad(-2.0f, dt, 3.0f));
            float lum_env = max(asfloat(0x3e4ccccdu), dot(kLuma, total_diff));
            final_spec = mad((pal_col * (wave * dist_env)) * p176.w, lum_env, final_spec);
        }
    }

    // ------------------------------------------------------------------------
    // 13. Final Composite & MRT0 (RGBA16F/R11G11B10) + MRT1 (packed 10-10-10 FP10)
    // ------------------------------------------------------------------------
    float  diff_luma = dot(kLuma, total_diff);
    float  luma_diff_scale = asfloat(cb_def.Load(64u));
    float3 diff_out = lerp(total_diff, diff_luma.xxx, desat_factor) * exp_pair.y;
    float3 spec_out = final_spec * exp_pair.y;

    PSOutput o;
    o.rt0.rgb = mad(diff_out, gb_73.rgb, spec_out);
    o.rt0.a   = dot(kLuma, mad(luma_diff_scale, diff_out, spec_out));

    float3 clamped_d = min(float3(65504.0f, 65504.0f, 65504.0f), diff_out);
    uint r16 = f32tof16(clamped_d.r);
    uint g16 = f32tof16(clamped_d.g);
    uint b16 = f32tof16(clamped_d.b);
    o.rt1 = ((r16 << 17) & 0xFFC00000u) | ((g16 << 7) & 0x003FF000u) | ((b16 >> 3) & 0x00000FFCu);
    return o;
}
