// Clean-room HLSL implementation of TL_PS_{NoDir_,}PBR_MATERIAL_SKIN_42ad1e50_Wrapped
// Unit 5 (TL_HAS_DIR_LIGHT=0, SKIN): d1b5278b156b117e718b22ffe5001875
// Unit 6 (TL_HAS_DIR_LIGHT=1, SKIN): 3e306d5d31cecf91769f11b37db23480
//
// Skin material specifics vs STANDARD:
//   - Subsurface profile table Raw[T(ud0,45)] (48B stride: MFP in mm, split mode,
//     thickness curve exp/min/max) + per-pixel 1-bit mask TBuf[T(ud0,13)].
//   - Secondary specular lobe (oil/sweat) with tangent-space octahedral secondary
//     normal N_sec (Duff/Frisvad ONB around N), oil_ao modulation on IBL, and
//     sweat weight lookup Raw[42]@+28 -> Raw[2]@+356 -> Raw[15]@+52.
//   - Dual-lobe GGX specular + Kulla-Conty MS + Lambertian diffuse + Henyey-Greenstein
//     (g=0.5) thin-slab subsurface back-face transmission.
//   - Split-albedo diffuse output to MRT1 (with bit 0 = is_sss_split flag) for the
//     downstream screen-space Separable SSS blur pass; RT0 receives spec-only when split.
//   - Note: Oracle contains a provably-dead 8-tap Tex2DArr[137] albedo-blur loop guarded
//     by exp2(0.2 * log2(0.0)) > 0.0 (always false for all inputs), cleanly omitted here.

#include "tl_common.hlsli"

#ifndef TL_HAS_DIR_LIGHT
#define TL_HAS_DIR_LIGHT 0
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

// ---- Single-lobe GGX + Height-Correlated Smith + Area Norm + Kulla-Conty MS ----
static inline void tl_eval_ggx_lobe(
    float alpha,
    float v_smith,
    float NdotV,
    float NdotL,
    float NdotH,
    float LdotH,
    float area_norm_param,
    float3 f0,
    float3 f0_diff,
    out float3 out_spec,
    out float  out_lh5,
    out float3 out_one_m_F)
{
    float a2 = alpha * alpha;
    float one_m_a2 = mad(-alpha, alpha, 1.0f);
    float nh_a = NdotH * alpha;
    float one_m_nh2 = mad(-NdotH, NdotH, 1.0f);
    float ndf_den = mad(nh_a, nh_a, one_m_nh2);
    float ndf_q = (alpha == 0.0f) ? 0.0f : (alpha * rcp(ndf_den));
    float ndf_term = (ndf_q * ndf_q) * (NdotL * asfloat(0x3ea2f983u));

    float l_smith = sqrt(mad(NdotL * NdotL, one_m_a2, a2));
    float vis_den = mad(l_smith, NdotV, NdotL * v_smith);
    float vis_half = 0.5f * rcp(vis_den);
    float spec_core = (ndf_term == 0.0f) ? 0.0f : (ndf_term * vis_half);

    float lh_eps = LdotH + asfloat(0x3a83126fu);
    float an_num = lh_eps * a2;
    float an_den = mad(0.25f * area_norm_param, mad(3.0f, alpha, area_norm_param), an_num);
    float area_norm = (an_num == 0.0f) ? 0.0f : (an_num * rcp(an_den));
    float spec_scalar = (spec_core == 0.0f) ? 0.0f : (spec_core * area_norm);

    float one_m_lh = 1.0f - LdotH;
    float lh2 = one_m_lh * one_m_lh;
    out_lh5 = (lh2 * lh2) * one_m_lh;
    float3 F = mad(out_lh5, f0_diff, f0);
    out_one_m_F = 1.0f - F;

    float pa = mad(alpha, asfloat(0x3f3bc212u), asfloat(0xc02784cbu));
    pa = mad(pa, alpha, asfloat(0x403168f1u));
    pa = mad(pa, alpha, asfloat(0xbe4fa051u));
    float pn = mad(NdotL, asfloat(0x4090924fu), asfloat(0xc15b4140u));
    pn = mad(pn, NdotL, asfloat(0x417e370du));
    pn = mad(pn, NdotL, asfloat(0xc111d1a2u));
    pn = mad(pn, NdotL, asfloat(0x404615a0u));
    float E_val = mad((asfloat(0xbfbacd9fu) * alpha * pa) * NdotL, pn, 1.0f);
    float ms_k = rcp(E_val) - 1.0f;
    float3 ms_comp = mad(ms_k, f0, 1.0f);

    float3 spec_f = F * spec_scalar;
    out_spec = float3(
        (spec_f.x == 0.0f) ? 0.0f : (spec_f.x * ms_comp.x),
        (spec_f.y == 0.0f) ? 0.0f : (spec_f.y * ms_comp.y),
        (spec_f.z == 0.0f) ? 0.0f : (spec_f.z * ms_comp.z));
}

// ---- Skin Dual-Lobe Specular + Lambertian Diffuse + HG(g=0.5) SSS Transmission ----
static inline void tl_eval_brdf_skin(
    inout TlBrdfAccum acc,
    float3 sss_trans_rgb,
    bool   sss_trans_active,
    float  lobe2_w,
    float  alpha1,
    float  v_smith1,
    float  NdotV1,
    float  alpha2,
    float  v_smith2,
    float  NdotV2,
    float3 f0,
    float  f0_lum,
    float3 diff_lut_inv_pi,
    float  NdotL1,
    float  NdotH1,
    float  LdotH1,
    float  NdotL2,
    float  NdotH2,
    float  LdotH2,
    float  VdotL_back,
    float  area_norm_param,
    float  atten_diff_vis,
    float  atten_back_sc,
    float  atten_spec,
    float  aux_scale,
    float3 light_col_diff,
    float3 light_col_spec)
{
    float3 trans_brdf = float3(0.0f, 0.0f, 0.0f);
    if (sss_trans_active && (sss_trans_rgb.x > 0.0f || sss_trans_rgb.y > 0.0f || sss_trans_rgb.z > 0.0f))
    {
        float hg_den = exp2(1.5f * log2(1.25f + VdotL_back));
        float hg_phase = mad(asfloat(0x3f3fffffu), rcp(hg_den), 2.0f);
        float3 t_pre = asfloat(0x3e2ff19au) * sss_trans_rgb;
        trans_brdf = float3(
            tl_mul_z(t_pre.x, hg_phase),
            tl_mul_z(t_pre.y, hg_phase),
            tl_mul_z(t_pre.z, hg_phase));
    }

    float3 f0_diff = f0_lum - f0;
    float3 spec_eff;
    float  lh5_1;
    float3 one_m_F_eff;
    tl_eval_ggx_lobe(
        alpha1, v_smith1, NdotV1, NdotL1, NdotH1, LdotH1,
        area_norm_param, f0, f0_diff,
        spec_eff, lh5_1, one_m_F_eff);

    if (lobe2_w != 0.0f)
    {
        float3 spec2;
        float  lh5_2;
        float3 one_m_F2;
        tl_eval_ggx_lobe(
            alpha2, v_smith2, NdotV2, NdotL2, NdotH2, LdotH2,
            area_norm_param, f0, f0_diff,
            spec2, lh5_2, one_m_F2);

        spec_eff    = mad(spec2 - spec_eff, lobe2_w, spec_eff);
        one_m_F_eff = mad(f0_diff * (lh5_1 - lh5_2), lobe2_w, one_m_F_eff);
    }

    float3 diff_comb = mad(asfloat(0x3ea2f983u) * one_m_F_eff, atten_diff_vis, trans_brdf * atten_back_sc);
    acc.diff     = mad(diff_comb, light_col_diff, acc.diff);
    acc.aux_diff = mad(diff_lut_inv_pi * one_m_F_eff, aux_scale, acc.aux_diff);
    acc.spec     = mad(light_col_spec * spec_eff, atten_spec, acc.spec);
}

#if TL_HAS_DIR_LIGHT
PSOutput TL_PS_PBR_MATERIAL_SKIN(PSInput inp)
#else
PSOutput TL_PS_NoDir_PBR_MATERIAL_SKIN(PSInput inp)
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
    ByteAddressBuffer cb_12     = rage_raw_srv(ud1, 12u);
    ByteAddressBuffer cb_gi     = rage_raw_srv(ud0, 177u);
    ByteAddressBuffer cb_def    = rage_raw_srv(ud0, 178u);
    ByteAddressBuffer buf_ent   = rage_raw_srv(ud0, 42u);
    ByteAddressBuffer buf_room  = rage_raw_srv(ud0, 7u);
    ByteAddressBuffer buf_lgt   = rage_raw_srv(ud0, 27u);
    ByteAddressBuffer buf_sss   = rage_raw_srv(ud0, 45u);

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

    uint2  w_coord = uint2(min(px.x, g_dims.x - 1u), min(px.y >> 4, g_dims.y - 1u));
    uint   w_bits  = asuint(tl_tex2d(ud0, 61u).Load(int3(int2(w_coord), 0)).x);
    bool   is_water_masked = ((w_bits & (1u << (px.y & 15u))) != 0u);

    uint   raw_d_u = asuint(tl_tex2d(ud0, 124u).Load(int3(px_i, 0)).x);
    float  raw_d   = asfloat(raw_d_u & 0x7FFFFFFFu);
    float4 gb_158  = tl_tex2d(ud0, 158u).Load(int3(px_i, 0));
    float4 gb_73   = tl_tex2d(ud0, 73u).Load(int3(px_i, 0));

    float4 v16 = asfloat(cb_view.Load4(16u));
    float4 v28 = asfloat(cb_view.Load4(28u));
    float4 v44 = asfloat(cb_view.Load4(44u));

    float3 N = tl_decode_oct12_normal(gb_norm.yzw);
    float  rough = 1.0f - gb_norm.x; // SKIN uses raw base roughness (no cb_global@1588 remap)
    float  sec_rough = gb_158.y;
    float  sss_thick_inv = gb_158.w;

    uint   id16 = uint(gb_125.z * 255.0f) | (uint(gb_125.w * 255.0f) << 8);
    float3 f0_lin = tl_decode_f0_quad(gb_f0);
    float  ped_ao_floor = (((mat_flg >> 3) & 1u) == 1u) ? 1.0f : 0.0f;

    float ndc_x = mad(px_center.x + px_center.x, v68.z, -1.0f);
    float ndc_y = mad(-(px_center.y + px_center.y), v68.w, 1.0f);
    float3 ray_dir = float3(
        mad(v16.x, ndc_x, mad(ndc_y, v16.y, v16.z)),
        mad(v28.x, ndc_x, mad(v28.y, ndc_y, v28.z)),
        mad(v28.w, ndc_x, mad(v44.x, ndc_y, v44.y)));

    // Pre-resolve interior room_id, room_flags & def492 ONCE whenever id16 != 65535
    bool  has_valid_id = (id16 != 65535u);
    uint  cached_room_id = 0u;
    uint  cached_room_flags = 0u;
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
    bool  no_int_fade = ((g_flags & 0x200000u) == 0u);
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
    // 5. Skin SSS profile, per-pixel mask, secondary normal N_sec & oil/sweat
    // ------------------------------------------------------------------------
    uint p_lin = uint(mad(v68.x, px_f.y, px_f.x));
    uint sss_mask_bit = asuint(tl_tbuf_f4(ud0, 13u).Load(p_lin >> 5).x) & (1u << (p_lin & 31u));

    uint p_byte = uint(gb_158.x * 255.0f);
    uint sss_profile_id = p_byte & 127u;
    uint bit7 = p_byte & 128u;
    uint prof_off = sss_profile_id * 48u;
    float3 mfp = asfloat(buf_sss.Load3(prof_off + 16u)) * asfloat(0x3a83126fu);

    uint   gb125_x_u = uint(gb_125.x * 255.0f);
    float3 N_sec = N;
    float  oil_ao = 1.0f;
    uint   alt_norm_flag = 0u;
    if ((bit7 | sss_mask_bit) == 0u)
    {
        if ((gb125_x_u & 128u) == 0u)
        {
            uint  gb125_y_u = uint(gb_125.y * 255.0f);
            float u0 = mad(asfloat(0x3c810204u), float(gb125_x_u), -1.0f);
            float v0 = mad(asfloat(0x3c810204u), float(gb125_y_u), -1.0f);
            float lx = (u0 + v0) * 0.5f;
            float ly = (u0 - v0) * 0.5f;
            float lz = (1.0f - abs(lx)) - abs(ly);
            float3 n_ts = tl_normalize_safe(float3(lx, ly, lz));

            // Duff/Frisvad branchless ONB around N
            float s = (N.z >= 0.0f) ? 1.0f : -1.0f;
            float inv = rcp(s + N.z);
            float s_nx = tl_mul_z(s, N.x);
            float ny_inv = tl_mul_zz(inv, N.y);
            float b1_x = mad(tl_mul_z(s_nx, N.x), inv, -1.0f);
            float b2_x = tl_mul_zz(ny_inv, N.x);
            float b2_y = mad(ny_inv, N.y, -s);

            N_sec = float3(
                mad(b1_x, n_ts.x, mad(b2_x, n_ts.y, tl_mul_zz(n_ts.z, N.x))),
                mad(tl_mul_z(s, n_ts.x), b2_x, mad(b2_y, n_ts.y, tl_mul_zz(n_ts.z, N.y))),
                mad(n_ts.z, N.z, mad(n_ts.x, s_nx, tl_mul_zz(n_ts.y, N.y))));
        }
    }
    else
    {
        oil_ao = float(gb125_x_u & 63u) * asfloat(0x3c820821u);
        alt_norm_flag = (gb125_x_u >> 6) & 1u;
    }

    float sweat_w = 0.0f;
    if (has_valid_id && ((mat_flg & 3u) == 1u))
    {
        uint idx1 = buf_ent.Load(id16 * 48u + 28u) >> 16;
        uint idx2 = rage_raw_srv(ud0, 2u).Load(idx1 * 416u + 356u);
        sweat_w = asfloat(rage_raw_srv(ud0, 15u).Load(idx2 * 60u + 52u));
    }

    float2 c174 = asfloat(rage_raw_srv(ud0, 174u).Load2(20u));
    float  ibl_rough = mad(sweat_w, sec_rough - rough, rough);
    float  env_mip_scale = mad(c174.y - c174.x, rough, c174.x);
    float  lobe2_w = (is_water_masked ? 0.0f : sweat_w) * (1.0f - gb_94.w);

    if (sss_mask_bit != 0u && alt_norm_flag != 0u)
    {
        float r_n = rsqrt(dot(N, N));
        N = (r_n == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (N * r_n);
    }

    // ------------------------------------------------------------------------
    // 6. Region underwater extinction & world-space coordinates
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
        ByteAddressBuffer cb_180 = rage_raw_srv(ud0, 180u);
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
    // 7. View/reflection vectors, SSS transmittance, dual-lobe alpha & F0
    // ------------------------------------------------------------------------
    ByteAddressBuffer cb_22  = rage_raw_srv(ud0, 22u);
    Texture2D<float4> t_dfg_lut = tl_tex2d(ud0, 132u);

    float  ray_rlen = rsqrt(dot(ray_dir, ray_dir));
    float3 V_in = float3(
        (ray_dir.x == 0.0f) ? 0.0f : (ray_dir.x * ray_rlen),
        (ray_dir.y == 0.0f) ? 0.0f : (ray_dir.y * ray_rlen),
        (ray_dir.z == 0.0f) ? 0.0f : (ray_dir.z * ray_rlen));
    float  VdotN     = dot(V_in, N);
    float  NdotV     = max(asfloat(0x38d1b717u), abs(-VdotN));
    float  two_VdotN = VdotN * 2.0f;
    float  VdotN_sec     = dot(V_in, N_sec);
    float  NdotV_sec     = clamp(abs(-VdotN_sec), asfloat(0x38d1b717u), 1.0f);
    float  two_VdotN_sec = VdotN_sec * 2.0f;

#if TL_OPT_SAFE_MATH
    float3 R_vec = mad(-two_VdotN, N, V_in);
    float3 R_sec = mad(-two_VdotN_sec, N_sec, V_in);
#else
    float3 R_vec = float3(
        mad(ray_rlen, ray_dir.x, -tl_mul_z(two_VdotN, N.x)),
        mad(ray_rlen, ray_dir.y, -tl_mul_z(two_VdotN, N.y)),
        mad(ray_rlen, ray_dir.z, -tl_mul_z(two_VdotN, N.z)));
    float3 R_sec = float3(
        mad(ray_rlen, ray_dir.x, -tl_mul_z(two_VdotN_sec, N_sec.x)),
        mad(ray_rlen, ray_dir.y, -tl_mul_z(two_VdotN_sec, N_sec.y)),
        mad(ray_rlen, ray_dir.z, -tl_mul_z(two_VdotN_sec, N_sec.z)));
#endif

    // Kubelka-Munk subsurface transmission curve from SSS profile
    float3 sss_trans_rgb = float3(0.0f, 0.0f, 0.0f);
    if (mfp.x > 0.0f || mfp.y > 0.0f || mfp.z > 0.0f)
    {
#if TL_OPT_DEDUP_LOADS
        float3 th_p = asfloat(buf_sss.Load3(prof_off + 36u));
        float thick_exp = th_p.x;
        float thick_min = th_p.y;
        float thick_max = th_p.z;
#else
        float thick_exp = asfloat(buf_sss.Load(prof_off + 36u));
        float thick_min = asfloat(buf_sss.Load(prof_off + 40u));
        float thick_max = asfloat(buf_sss.Load(prof_off + 44u));
#endif
        float d_sss = mad(thick_max - thick_min, exp2(tl_mul_z(thick_exp, log2(1.0f - sss_thick_inv))), thick_min);
        float3 inv_mfp = rcp(max(asfloat(0x38d1b717u), mfp));
        float k_d = asfloat(0xbef6384fu) * d_sss;
        float3 e_rgb = exp2(float3(
            tl_mul_z(inv_mfp.x, k_d),
            tl_mul_z(inv_mfp.y, k_d),
            tl_mul_z(inv_mfp.z, k_d)));
        float3 q_rgb = 0.25f * e_rgb;
        float3 p_rgb = mad(e_rgb, e_rgb, 3.0f);
        sss_trans_rgb = float3(
            tl_mul_zz(q_rgb.x, p_rgb.x),
            tl_mul_zz(q_rgb.y, p_rgb.y),
            tl_mul_zz(q_rgb.z, p_rgb.z));
    }

    float alpha1   = max(asfloat(0x3a83126fu), rough * rough);
    float alpha2   = max(asfloat(0x3a83126fu), sec_rough * sec_rough);
    float v_smith1 = sqrt(mad(NdotV * NdotV, mad(-alpha1, alpha1, 1.0f), alpha1 * alpha1));
    float v_smith2 = sqrt(mad(NdotV_sec * NdotV_sec, mad(-alpha2, alpha2, 1.0f), alpha2 * alpha2));

    float3 diff_lut_inv_pi = tl_sample_albedo_lut16(tl_tex2d(ud0, 93u), gb_73.xyz);
    float  f0_lum = saturate(16.5f * (f0_lin.x + f0_lin.y + f0_lin.z));
    float3 f0 = (water_depth > 0.0f) ? tl_underwater_f0_adjust(f0_lin) : f0_lin;

    // ------------------------------------------------------------------------
    // 8. Interior desaturation, split-albedo SSS mode, directional & caustics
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

    Texture2D<float4> t_half_depth = tl_tex2d(ud0, 110u);
    Texture2D<float4> t_sphere_lut = tl_tex2d(ud0, 100u);
    ByteAddressBuffer cb_sun = rage_raw_srv(ud1, 0u);

#if TL_HAS_DIR_LIGHT
    float dir_vis = tl_eval_dir_shadow_vis(ud0, cb_def, t_half_depth, px, px_i, v68.xy, raw_d);
    float cloud_trans = tl_eval_dir_cloud_trans(ud0, ud1, cb_22, P_rel);
#endif

    float ped_mask = max(ped_ao_floor, tl_tex2d(ud0, 160u).Load(int3(px_i, 0)).x);

    float3 split_albedo = float3(1.0f, 1.0f, 1.0f);
    bool   is_sss_split = false;
    if (sss_profile_id != 0u)
    {
        is_sss_split = true;
        uint split_mode = buf_sss.Load(prof_off + 32u);
        if (split_mode == 2u)
        {
            split_albedo = sqrt(gb_73.rgb);
        }
        else if (split_mode != 1u)
        {
            split_albedo = gb_73.rgb;
        }
    }

    float2 caustic_strength = asfloat(cb_def.Load2(472u));
    float2 caustic_out = float2(0.0f, 0.0f);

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

    if (dir_vis > 0.0f)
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

        // Karis sun-disk representative direction for secondary lobe R_sec
        float R2dotL = saturate(mad(dli.L_sun.z, R_sec.z, mad(dli.L_sun.x, R_sec.x, tl_mul_z(dli.L_sun.y, R_sec.y))));
        float3 L_spec2 = R_sec;
        if (R2dotL < dli.cos_sun_r)
        {
            float3 perp2 = mad(dli.L_sun, -R2dotL, R_sec);
            float  p2_rlen = rsqrt(dot(perp2, perp2));
            float3 scaled_p2 = float3(
                tl_mul_z(dli.tan_sun_r, perp2.x),
                tl_mul_z(dli.tan_sun_r, perp2.y),
                tl_mul_z(dli.tan_sun_r, perp2.z));
            L_spec2 = tl_normalize_safe_both(mad(scaled_p2, p2_rlen, dli.L_sun));
        }

        float d_alpha1   = alpha1;
        float d_v_smith1 = v_smith1;
        float d_alpha2   = alpha2;
        float d_v_smith2 = v_smith2;
        if (dli.rough_boost > 0.0f)
        {
            float dr1 = mad(dli.rough_boost, 1.0f - rough, rough);
            float dr2 = mad(dli.rough_boost, 1.0f - sec_rough, sec_rough);
            d_alpha1 = max(asfloat(0x3a83126fu), dr1 * dr1);
            d_alpha2 = max(asfloat(0x3a83126fu), dr2 * dr2);
            d_v_smith1 = sqrt(mad(NdotV * NdotV, mad(-d_alpha1, d_alpha1, 1.0f), d_alpha1 * d_alpha1));
            d_v_smith2 = sqrt(mad(NdotV_sec * NdotV_sec, mad(-d_alpha2, d_alpha2, 1.0f), d_alpha2 * d_alpha2));
        }

        float3 H1 = tl_normalize_safe(dli.L_spec - V_in);
        float3 H2 = tl_normalize_safe(L_spec2    - V_in);
        float NdotL1 = saturate(dot(N, dli.L_spec));
        float NdotH1 = saturate(dot(N, H1));
        float LdotH1 = saturate(dot(dli.L_spec, H1));
        float NdotL2 = saturate(dot(N_sec, L_spec2));
        float NdotH2 = saturate(dot(N_sec, H2));
        float LdotH2 = saturate(dot(L_spec2, H2));
        float VdotL_back = dot(-V_in, dli.L_sun);

        tl_eval_brdf_skin(
            acc, sss_trans_rgb, true, lobe2_w,
            d_alpha1, d_v_smith1, NdotV,
            d_alpha2, d_v_smith2, NdotV_sec,
            f0, f0_lum, diff_lut_inv_pi,
            NdotL1, NdotH1, LdotH1,
            NdotL2, NdotH2, LdotH2,
            VdotL_back, dli.tan_sun_r,
            dli.dir_horizon_vis.x, dli.dir_horizon_vis.y, 1.0f, 0.0f,
            dli.col_diff, dli.col_spec);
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
    // 9. Tiled Local Light Loop (Tex3D[T(ud1,10)], 8x8 tiles, wave-scalarized)
    // ------------------------------------------------------------------------
    Texture3D<float4> t_tile_grid = tl_tex3d(ud1, 10u);
    uint2 tile_xy = uint2(px_center * 0.125f);
    uint tile_hdr = asuint(t_tile_grid.Load(int4(int2(tile_xy), 0, 0)).x);

    if (tile_hdr != 0xFFFFFFFFu)
    {
        uint min_word = WaveActiveMin(tile_hdr & 0xFFFFu);
        uint max_word = WaveActiveMax(tile_hdr >> 16);

        ByteAddressBuffer buf_spot_near = rage_raw_srv(ud0, 10u);
        ByteAddressBuffer buf_light_col = rage_raw_srv(ud0, 30u);
        ByteAddressBuffer buf_sh_off    = rage_raw_srv(ud1, 3u);
        ByteAddressBuffer buf_sh_meta   = rage_raw_srv(ud0, 0u);
        Texture2D<float4> t_sh_coarse   = tl_tex2d(ud0, 121u);
        Texture2D<float4> t_sh_fine     = tl_tex2d(ud0, 145u);
#if TL_OPT_DEDUP_LOADS
        uint sh_pack_flag_inv = cb_def.Load(136u);
        uint sh_stride_inv    = cb_def.Load(80u);
#endif

        bool is_ped_mat  = ((mat_flg & 3u) == 1u);
        bool is_char_sh  = (((mat_flg >> 6) & 1u) == 1u);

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

                uint4 l_hdr64 = buf_lgt.Load4(lb + 64u);
                float l_rough_boost = float(l_hdr64.w >> 24) * asfloat(0x3b808081u);

                float l_rough    = rough;
                float l_alpha1   = alpha1;
                float l_v_smith1 = v_smith1;
                float l_alpha2   = alpha2;
                float l_v_smith2 = v_smith2;
                if (l_rough_boost > 0.0f)
                {
                    l_rough = mad(l_rough_boost, 1.0f - rough, rough);
                    float l_r2 = mad(l_rough_boost, 1.0f - sec_rough, sec_rough);
                    l_alpha1 = max(asfloat(0x3a83126fu), l_rough * l_rough);
                    l_alpha2 = max(asfloat(0x3a83126fu), l_r2 * l_r2);
                    l_v_smith1 = sqrt(mad(NdotV * NdotV, mad(-l_alpha1, l_alpha1, 1.0f), l_alpha1 * l_alpha1));
                    l_v_smith2 = sqrt(mad(NdotV_sec * NdotV_sec, mad(-l_alpha2, l_alpha2, 1.0f), l_alpha2 * l_alpha2));
                }

                uint4 l_pos_u = buf_lgt.Load4(lb + 0u);
                uint4 l_d16   = buf_lgt.Load4(lb + 16u);
                uint4 l_d32   = buf_lgt.Load4(lb + 32u);

                float3 l_pos = asfloat(l_pos_u.xyz);
                float  l_inv_r2_f16 = f16tof32(l_pos_u.w);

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

                if (vis == 0.0f)
                    continue;

                // ---- Shadow mask & per-light SSS transmission gate ----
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
                uint  hair_sh_idx = (l_d16.x >> 9) & 511u;
                bool  sss_trans_active = false;
                if (hair_sh_idx != 511u)
                {
                    uint sh_tr_flag = 1u;
                    if (is_char_sh)
                    {
                        sh_tr_flag = (buf_sh_meta.Load(hair_sh_idx * 136u) >> 3) & 1u;
                    }
                    sss_trans_active = (sh_str >= 0.5f) && (sh_tr_flag != 0u);
                }

                float vis_sh = mad(sh_val - 1.0f, sh_str, 1.0f) * vis;
                if (vis_sh == 0.0f)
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

                // SKIN uses env_mip_scale directly (no Spot cb_global@2044 adjustment)
                float env_mip_spec = max_mip * env_mip_scale;
                float NdotL_center = dot(N, L_center);

                float  out_dist2 = dist2;
                float3 L_spec1 = L_center;
                float3 L_spec2 = L_center;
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

                    // Representative point on disk for primary specular (R_vec)
                    float  RdotD1 = saturate(dot(l_dir, R_vec));
                    float3 R_adj1 = R_vec - l_dir * (RdotD1 + asfloat(0x3a83126fu));
                    float  t_pl1 = (d_along_off == 0.0f) ? 0.0f : (d_along_off * rcp(dot(l_dir, R_adj1)));
                    float3 p_hit1 = mad(R_adj1, t_pl1, -to_l_off);
                    float  dk1 = saturate((l_radius == 0.0f) ? 0.0f : (l_radius * rsqrt(dot(p_hit1, p_hit1))));
                    float3 rep_v1 = mad(dk1, p_hit1, to_l_off);
                    float  rep_inv1 = rsqrt(dot(rep_v1, rep_v1) + asfloat(0x358637bdu));

                    // Representative point on disk for secondary specular (R_sec)
                    float  RdotD2 = saturate(dot(l_dir, R_sec));
                    float3 R_adj2 = R_sec - l_dir * (RdotD2 + asfloat(0x3a83126fu));
                    float  t_pl2 = (d_along_off == 0.0f) ? 0.0f : (d_along_off * rcp(dot(l_dir, R_adj2)));
                    float3 p_hit2 = mad(R_adj2, t_pl2, -to_l_off);
                    float  dk2 = saturate((l_radius == 0.0f) ? 0.0f : (l_radius * rsqrt(dot(p_hit2, p_hit2))));
                    float3 rep_v2 = mad(dk2, p_hit2, to_l_off);
                    float  rep_inv2 = rsqrt(dot(rep_v2, rep_v2) + asfloat(0x358637bdu));

                    // Back-face transmission representative point on disk
                    float  dz_off = neg_dot_dir - spot_off;
                    float  VdotD_sp = saturate(mad(dot(l_dir, V_in), asfloat(0x3f8ccccdu), asfloat(0x3e4ccccdu)));
                    float3 V_adj_sp = V_in - l_dir * (VdotD_sp + asfloat(0x3a83126fu));
                    float  t_pl_t = tl_mul_z(dz_off, rcp(dot(l_dir, V_adj_sp)));
                    float3 p_hit_t = mad(V_adj_sp, t_pl_t, -to_l_off);
                    float  dk_t = saturate(tl_mul_z(l_radius, rsqrt(dot(p_hit_t, p_hit_t))));
                    float3 rep_t = mad(dk_t, p_hit_t, to_l_off);
                    float  rep_t_d2 = dot(rep_t, rep_t);

                    float  w_rng = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                    float  w_df  = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                    float  cos_a = saturate(dot(-l_dir, L_center));
                    float  c_t = saturate(mad(cos_a, cone_s, cone_b));
                    float  c_t2 = c_t * c_t;
                    float  cone_w = c_t * mad(c_t2 * c_t2, mad(-c_t, c_t, mad(-c_t, c_t, 3.0f)), mad(c_t, -c_t, c_t));

                    float  v_t = saturate(max(0.0f, neg_dot_dir - vol_b) * vol_s);
                    float  pen_w = mad((sin_max - sin_min) * (v_t * v_t), mad(v_t, -2.0f, 3.0f), sin_min);
                    float  p_t = saturate(pen_w * perp_len);
                    float  pen_atten = mad(-(p_t * p_t), mad(p_t, -2.0f, 3.0f), 1.0f);

                    float  a_base = (((w_rng * w_rng) * (near_pass * vis_sh)) * w_df) * cone_w * pen_atten;
                    atten_diff = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                    atten_diff_vis = atten_diff * h_vis.x;
                    atten_back     = atten_diff * h_vis.y;
                    atten_spec = (rep_inv1 * rep_inv1) * a_base;
                    inv_spec_dist = rep_inv1;
                    L_spec1 = rep_v1 * rep_inv1;
                    L_spec2 = rep_v2 * rep_inv2;
                    L_trans = (rep_t_d2 > asfloat(0x38d1b717u)) ? (rep_t * rsqrt(rep_t_d2)) : L_center;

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
                        float  inv_z1 = rcp(1.0f + dz_off);
                        float  emip_d = max_mip * saturate(dz_off * rect_inv_sz.x);
                        float2 e_uv_d = float2(
                            mad(dot(-to_l_off, l_bitan) * env_uv_scale.x, inv_z1, env_uv_bias.x),
                            mad(-dot(-to_l_off, l_tan)  * env_uv_scale.y, inv_z1, env_uv_bias.y));
                        float2 e_uv_s = float2(
                            mad(dot(p_hit1, l_bitan), env_uv_scale.x, env_uv_bias.x),
                            mad(-dot(p_hit1, l_tan),  env_uv_scale.y, env_uv_bias.y));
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

                    // Closest point on sphere to R_vec, R_sec, and -V_in
                    float3 c_ray1 = mad(dot(to_light, R_vec), R_vec, -to_light);
                    float  sp_k1 = saturate((l_radius == 0.0f) ? 0.0f : (rsqrt(dot(c_ray1, c_ray1)) * l_radius));
                    float3 rep_v1 = mad(sp_k1, c_ray1, to_light);
                    float  rep_inv1 = rsqrt(dot(rep_v1, rep_v1));

                    float3 c_ray2 = mad(dot(to_light, R_sec), R_sec, -to_light);
                    float  sp_k2 = saturate((l_radius == 0.0f) ? 0.0f : (rsqrt(dot(c_ray2, c_ray2)) * l_radius));
                    float3 rep_v2 = mad(sp_k2, c_ray2, to_light);

                    float3 V_cam = -V_in;
                    float3 c_ray_t = mad(dot(to_light, V_cam), V_cam, -to_light);
                    float  sp_kt = saturate((l_radius == 0.0f) ? 0.0f : (rsqrt(dot(c_ray_t, c_ray_t)) * l_radius));

                    float w_rng = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                    float w_df  = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                    float a_base = ((w_rng * w_rng) * vis_sh) * w_df;
                    atten_diff = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                    atten_diff_vis = atten_diff * h_vis.x;
                    atten_back     = atten_diff * h_vis.y;
                    atten_spec = (a_base == 0.0f) ? 0.0f : ((rep_inv1 * rep_inv1) * a_base);
                    inv_spec_dist = rep_inv1;
                    L_spec1 = float3(
                        (rep_v1.x == 0.0f) ? 0.0f : (rep_v1.x * rep_inv1),
                        (rep_v1.y == 0.0f) ? 0.0f : (rep_v1.y * rep_inv1),
                        (rep_v1.z == 0.0f) ? 0.0f : (rep_v1.z * rep_inv1));
                    L_spec2 = tl_normalize_safe(rep_v2);
                    L_trans = tl_normalize_safe(mad(sp_kt, c_ray_t, to_light));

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
                        float3 d_blend = lerp(L_spec1, L_center, l_rough);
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

                    float3 p0_rel = p0 - P_rel;
                    float  len2 = l_length * l_length;
                    float  SdP = dot(seg_vec, p0_rel);

                    // Primary specular representative point (R_vec, l_alpha1^2)
                    float3 R_cap1 = lerp(R_vec, L_cap, l_alpha1 * l_alpha1);
                    float  SdR1 = dot(seg_vec, R_cap1);
                    float  t_spec1 = saturate(tl_mul_z(mad(SdR1, dot(R_cap1, p0_rel), -SdP), rcp(mad(-SdR1, SdR1, len2))));
                    float3 p_seg1 = mad(seg_vec, t_spec1, p0_rel);
                    float3 c_ray1 = mad(dot(p_seg1, R_cap1), R_cap1, -p_seg1);
                    float  sp_k1 = saturate(rsqrt(dot(c_ray1, c_ray1) + asfloat(0x38d1b717u)) * l_radius);
                    float3 sp_off1 = sp_k1 * c_ray1;
                    float3 rep_v1 = p_seg1 + sp_off1;
                    float  rep_inv1 = rsqrt(dot(rep_v1, rep_v1) + asfloat(0x38d1b717u));

                    // Secondary specular representative point (R_sec, l_alpha2^2)
                    float3 R_cap2 = lerp(R_sec, L_cap, l_alpha2 * l_alpha2);
                    float  SdR2 = dot(seg_vec, R_cap2);
                    float  t_spec2 = saturate(tl_mul_z(mad(SdR2, dot(R_cap2, p0_rel), -SdP), rcp(mad(-SdR2, SdR2, len2))));
                    float3 p_seg2 = mad(seg_vec, t_spec2, p0_rel);
                    float3 c_ray2 = mad(dot(p_seg2, R_cap2), R_cap2, -p_seg2);
                    float  sp_k2 = saturate(rsqrt(dot(c_ray2, c_ray2) + asfloat(0x38d1b717u)) * l_radius);
                    float3 rep_v2 = mad(sp_k2, c_ray2, p_seg2);
                    float  rep_inv2 = rsqrt(dot(rep_v2, rep_v2) + asfloat(0x38d1b717u));

                    // Back-face transmission representative point (-V_in)
                    float3 V_cam_c = -V_in;
                    float  SdV = dot(seg_vec, V_cam_c);
                    float  t_tr = saturate(tl_mul_z(mad(SdV, dot(V_cam_c, p0_rel), -SdP), rcp(mad(-SdV, SdV, len2))));
                    float3 p_seg_t = mad(seg_vec, t_tr, p0_rel);
                    float3 c_ray_t = mad(dot(p_seg_t, V_cam_c), V_cam_c, -p_seg_t);
                    float  sp_kt = saturate(tl_mul_z(l_radius, rsqrt(dot(c_ray_t, c_ray_t))));

                    float w_rng = saturate(mad(-l_inv_r2_f16 * d2_c, l_inv_r2_f16 * d2_c, 1.0f));
                    float w_df  = saturate(mad(dist_fade_slope, d2_c, dist_fade_bias));
                    float a_base = ((w_rng * w_rng) * vis_sh) * w_df;
                    atten_diff = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                    atten_diff_vis = atten_diff * h_vis.x;
                    atten_back     = atten_diff * h_vis.y;
                    atten_spec = (rep_inv1 * rep_inv1) * a_base;
                    inv_spec_dist = rep_inv1;
                    out_dist2 = d2_c;
                    L_spec1 = rep_v1 * rep_inv1;
                    L_spec2 = rep_v2 * rep_inv2;
                    L_trans = tl_normalize_safe(mad(sp_kt, c_ray_t, p_seg_t));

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
                        float3 d_blend = mad(-sp_off1, l_rough, rep_v1) * rep_inv1;
                        float  b_dot = dot(d_blend, p_seg1);
                        float  t_sph = b_dot - sqrt(mad(b_dot, b_dot, l_rad2 - dot(p_seg1, p_seg1)));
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
                        float ndl_back_sum =
                            saturate(-dot(N, c0)) + saturate(-dot(N, c1)) + saturate(-dot(N, c2)) + saturate(-dot(N, c3));
                        atten_diff     = (l_intensity * a_base) * omega;
                        atten_diff_vis = (atten_diff * asfloat(0x3d22f983u)) * ndl_avg;
                        atten_back     = (atten_diff * asfloat(0x3da2f983u)) * ndl_back_sum;

                        // Primary specular representative point (R_vec)
                        float  RdotD1 = saturate(dot(l_dir, R_vec));
                        float3 R_adj1 = R_vec - l_dir * (RdotD1 + asfloat(0x3a83126fu));
                        float3 p_hit1 = mad(R_adj1, dot_to_dir * rcp(dot(l_dir, R_adj1)), p_from_l);
                        float  hx1_raw = dot(p_hit1, l_tan);
                        float  hy1_raw = dot(p_hit1, l_bitan);
                        float  hx1 = clamp(hx1_raw, -l_radius, l_radius);
                        float  hy1 = clamp(hy1_raw, -l_length, l_length);
                        float3 rep_v1 = mad(l_bitan, hy1, mad(l_tan, hx1, to_light));
                        float  rep_inv1 = rsqrt(dot(rep_v1, rep_v1) + asfloat(0x358637bdu));
                        L_spec1 = rep_v1 * rep_inv1;
                        inv_spec_dist = rep_inv1;
                        atten_spec = ((rep_inv1 * rep_inv1) * a_base) * saturate(-dot(l_dir, L_spec1));

                        // Secondary specular representative point (R_sec)
                        float  RdotD2 = saturate(dot(l_dir, R_sec));
                        float3 R_adj2 = R_sec - l_dir * (RdotD2 + asfloat(0x3a83126fu));
                        float3 p_hit2 = mad(R_adj2, dot_to_dir * rcp(dot(l_dir, R_adj2)), p_from_l);
                        float  hx2 = clamp(dot(p_hit2, l_tan),   -l_radius, l_radius);
                        float  hy2 = clamp(dot(p_hit2, l_bitan), -l_length, l_length);
                        float3 rep_v2 = mad(l_bitan, hy2, mad(l_tan, hx2, to_light));
                        L_spec2 = rep_v2 * rsqrt(dot(rep_v2, rep_v2) + asfloat(0x358637bdu));

                        // Back-face transmission representative point (V_in)
                        float  VdotD_r = saturate(mad(dot(l_dir, V_in), asfloat(0x3f8ccccdu), asfloat(0x3e4ccccdu)));
                        float3 V_adj_r = V_in - l_dir * (VdotD_r + asfloat(0x3a83126fu));
                        float3 p_hit_t = mad(V_adj_r, dot_to_dir * rcp(dot(l_dir, V_adj_r)), p_from_l);
                        float  hxt = clamp(dot(p_hit_t, l_tan),   -l_radius, l_radius);
                        float  hyt = clamp(dot(p_hit_t, l_bitan), -l_length, l_length);
                        L_trans = tl_normalize_safe(mad(l_bitan, hyt, mad(l_tan, hxt, to_light)));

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
                            float2 e_uv_s = float2(
                                mad(hy1_raw, env_uv_scale.x, env_uv_bias.x),
                                mad(-hx1_raw, env_uv_scale.y, env_uv_bias.y));
                            uint eh = WaveReadLaneFirst(env_handle);
                            Texture2D<float4> t_env = tl_bindless_tex2d(eh);
                            env_diff_col = t_env.SampleLevel(g_tl_s1, e_uv_d, emip_d).rgb;
                            env_spec_col = t_env.SampleLevel(g_tl_s1, e_uv_s, env_mip_spec).rgb;
                        }
                    }
                }

                // ============================================================
                // Light Color, Tint, Underwater Extinction, Env Mod & Skin BRDF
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

                if ((l_flags & 0x40000u) != 0u)
                {
                    float3 ext_tr = exp2((asfloat(0xbfb8aa3bu) * ext_rgb) * dist);
                    float up = max(0.0f, -L_center.z);
                    float up3 = (up * up) * up;
                    l_col *= (ext_tr * up3);
                }

                float3 l_col_diff = l_col;
                float3 l_col_spec = l_col;
                if (has_env)
                {
                    float env_blend = float((l_d80.y >> 9) & 255u) * asfloat(0x3b808081u);
                    l_col_diff = l_col * lerp(float3(1.0f, 1.0f, 1.0f), env_diff_col, env_blend);
                    l_col_spec = l_col * env_spec_col;
                }

                const float3 kLuma = float3(asfloat(0x3e59999au), asfloat(0x3f372474u), asfloat(0x3d93a92au));
                float ls_luma = dot(kLuma, l_col_spec);
                l_col_spec = lerp(l_col_spec, ls_luma.xxx, desat_factor);

                if (atten_diff > 0.0f)
                {
                    float3 H1 = tl_normalize_safe(L_spec1 - V_in);
                    float3 H2 = tl_normalize_safe(L_spec2 - V_in);
                    float NdotL1 = saturate(dot(N, L_spec1));
                    float NdotH1 = saturate(dot(N, H1));
                    float LdotH1 = saturate(dot(L_spec1, H1));
                    float NdotL2 = saturate(dot(N_sec, L_spec2));
                    float NdotH2 = saturate(dot(N_sec, H2));
                    float LdotH2 = saturate(dot(L_spec2, H2));
                    float VdotL_back = dot(-V_in, L_trans);
                    float atten_back_sc = (atten_back * asfloat(0x3b808081u)) * float((l_d48.w >> 16) & 255u);
                    float aux_sc  = (lc_raw.a * atten_diff_vis) * ind_scale;
                    float area_p  = area_norm_base * inv_spec_dist;

                    tl_eval_brdf_skin(
                        acc, sss_trans_rgb, sss_trans_active, lobe2_w,
                        l_alpha1, l_v_smith1, NdotV,
                        l_alpha2, l_v_smith2, NdotV_sec,
                        f0, f0_lum, diff_lut_inv_pi,
                        NdotL1, NdotH1, LdotH1,
                        NdotL2, NdotH2, LdotH2,
                        VdotL_back, area_p,
                        atten_diff_vis, atten_back_sc, atten_spec, aux_sc,
                        l_col_diff, l_col_spec);
                }
            }
        }
    }

    // ------------------------------------------------------------------------
    // 10. Post-Light-Loop Indirect IBL (DFG LUT with ibl_rough, no dfg.z)
    // ------------------------------------------------------------------------
    float2 exp_pair = asfloat(rage_raw_srv(ud0, 21u).Load2(0u));
#if TL_OPT_DEDUP_LOADS
    float2 inv_wh = v68.zw;
#else
    float2 inv_wh = asfloat(rage_raw_srv(ud1, 4u).Load2(76u));
#endif
    float2 scr_uv = px_center * inv_wh;

    float2 dfg = t_dfg_lut.SampleLevel(g_tl_s1, float2(NdotV, ibl_rough), 0.0f).xy;
    float3 ssr = tl_tex2d(ud0, 57u ).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb * exp_pair.x;
    float3 gi  = tl_tex2d(ud0, 126u).SampleLevel(g_tl_s0, scr_uv, 0.0f).rgb;

    const float3 kLuma = float3(asfloat(0x3e59999au), asfloat(0x3f372474u), asfloat(0x3d93a92au));
    float  dfg_ms = rcp(dfg.y) - 1.0f;
    float3 dfg_f_diff = mad(-dfg.x, f0_lum - f0, mad(-dfg.y, f0, 1.0f));
    float3 dfg_f_spec = mad(dfg.x, f0_lum - f0, dfg.y * f0);
    float3 dfg_comp   = mad(dfg_ms, f0, 1.0f);
    float3 ibl_spec_w = float3(
        (dfg_f_spec.x == 0.0f) ? 0.0f : (dfg_f_spec.x * dfg_comp.x),
        (dfg_f_spec.y == 0.0f) ? 0.0f : (dfg_f_spec.y * dfg_comp.y),
        (dfg_f_spec.z == 0.0f) ? 0.0f : (dfg_f_spec.z * dfg_comp.z));

    float  ssr_luma = dot(kLuma, ssr);
    float3 ssr_desat = lerp(ssr, ssr_luma.xxx, desat_factor);
    float3 ibl_diff = (dfg_f_diff * gi) * exp_pair.x;
    float3 ibl_spec = ibl_spec_w * ssr_desat;

    // ------------------------------------------------------------------------
    // 11. Optional Ped / Interior Rim Boost & oil_ao IBL modulation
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

    float3 ibl_diff_ao = ibl_diff * oil_ao;
    float3 total_diff  = mad(ibl_diff_ao, caustic_out.y, ibl_diff_ao + acc.diff);
    float  oil_ao_spec = exp2(0.25f * log2(oil_ao));
    float3 total_spec  = mad(oil_ao_spec, ibl_spec, acc.spec);

    // ------------------------------------------------------------------------
    // 12. Bent-Normal Specular Micro-Occlusion (Jimenez cone-intersection)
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
            if ((asuint(inv_span) & 0x7FFFFFFFu) == 0x7F800000u)
                inv_span = asfloat(0x7F800000u);
            float  occ_remap = saturate((occ_raw - bn_p.y) * inv_span);
            float  w_bn = max(0.0f, mad(-bn_p.x, rough, bn_strength));
            total_spec *= mad(w_bn, occ_remap - 1.0f, 1.0f);
        }
    }

    float3 final_spec = total_spec + acc.aux_diff;

    // ------------------------------------------------------------------------
    // 13. Optional Interior Pulsing Highlight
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
            float cyc = arg * asfloat(0x3e22f983u);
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
    // 14. Split-Albedo Composite & MRT0 + MRT1 (FP10 RGB + is_sss_split bit 0)
    // ------------------------------------------------------------------------
    float3 diff_split = total_diff * split_albedo;
    float  diff_luma = dot(kLuma, diff_split);
    float  luma_diff_scale = asfloat(cb_def.Load(64u));
    float3 diff_out = lerp(diff_split, diff_luma.xxx, desat_factor) * exp_pair.y;
    float3 spec_out = final_spec * exp_pair.y;

    PSOutput o;
    o.rt0.rgb = is_sss_split ? spec_out : mad(diff_out, gb_73.rgb, spec_out);
    o.rt0.a   = dot(kLuma, mad(luma_diff_scale, diff_out, spec_out));

    float3 clamped_d = min(float3(65504.0f, 65504.0f, 65504.0f), diff_out);
    uint r16 = f32tof16(clamped_d.r);
    uint g16 = f32tof16(clamped_d.g);
    uint b16 = f32tof16(clamped_d.b);
    o.rt1 = ((r16 << 17) & 0xFFC00000u)
          | ((g16 << 7)  & 0x003FF000u)
          | ((b16 >> 3)  & 0x00000FFCu)
          | (is_sss_split ? 1u : 0u);
    return o;
}
